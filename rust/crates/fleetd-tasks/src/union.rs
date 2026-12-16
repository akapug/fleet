//! The routed task union: gen3's canonical task fold (fleetd/taskstate.py Owner, strict, over fleetd/taskroutes.py's route
//! index and union, as fleetd/cliverb.py bind_tasks composes it) and the merged view fleetd/queue_pull.py `_read_tasks`
//! answers over it with the native record (`current_tasks`). The fleet ledger, the route index and each routed project's
//! own ledger are read from the paths the settings name (`tasks.fab_home`, `tasks.union_ledger`, `tasks.union_routes`;
//! crate::settings), and every member must live under the fab home.
//!
//! One reader, kept in the resident: a member is read through the ledger module (`ledger`: its chain verified cold when
//! first opened or when its file was replaced or shortened, then only the lines appended since), the route index is
//! parsed again only when its file identity moved, and the union is rebuilt only when a member or the index changed.
//! A read with nothing moved costs one stat per file and returns the published union itself.
//!
//! UNKNOWN is never empty (gen3's rule): a routed ledger that is absent, a ledger that is not an owned private regular
//! file, a chain that does not verify, a corrupt line (the strict grammar: valid UTF-8 JSON, an object with a non-empty
//! id, shorter than `ledger.max_row_bytes`), a route index that does not read or contradicts itself, a member outside the
//! fab home, a row in two own ledgers and an alias whose row its ledger lacks each answer Err naming what, and where a
//! file is at fault, its path. A torn last line waits for its newline. With no route index the fleet ledger may be
//! absent (a healthy empty union); a published route makes it and every own ledger required.
//!
//! Not built here: the union's side tables (gen3 TaskRows episodes, cursors, close_times, claim_times, evidence masks;
//! their readers are `fab task priorities` and `--evidence`), the cold-row offsets (gen3 keeps an ended row's prose on
//! its ledger line; gen5 keeps rows whole).
//!
//! The fold checkpoint IS built (`fleetd_infra::checkpoint`, gen3 fleetd/foldcheckpoint.py + taskstate Owner.checkpoint/resume):
//! [`Union::save_checkpoint`] writes each member's cursor and folded rows atomically, and
//! [`Union::load_checkpoint`] installs them so the next read proves each resumed prefix from the cold
//! verification's own collected bytes (`Ledger::resume`) and parses only the tail — the ledger is read
//! once, never a second pass over the prefix (gen3 2f130bd5725e). The residents read through
//! [`Union::read_kept`] (gen3 workread_live.warm_tasks/save_tasks).

use crate::ledger::{Bounds, Fault, Ledger, Row};
use crate::record::{s, Record};
use crate::settings::Settings;
use fleetd_infra::checkpoint::{self, Cursor};
use fleetd_infra::json::truthy;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// gen3 taskroutes SCHEMA and KIND: the only route index document read.
const SCHEMA: u64 = 1;
const KIND: &str = "fab-ledger-routes";
/// gen3 taskroutes RESERVED: a prefix no project may route (the fleet ledger's own).
const RESERVED: [&str; 1] = ["task"];
/// gen3 taskroutes ROUTE_FIELDS: exactly these, no more and no fewer.
const ROUTE_FIELDS: [&str; 8] = ["prefix", "keep_numbers", "org", "ledger", "aliases", "archive", "switched", "proof"];
/// gen3 taskrows CONTINUED_AS.
const CONTINUED_AS: &str = "continued_as";

/// Where the union reads: the fab home and, beneath it, the fleet ledger and the route index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub fab_home: PathBuf,
    pub ledger: PathBuf,
    pub routes: PathBuf,
}

impl Paths {
    /// The paths the settings name. An empty `tasks.fab_home` is the process's fab home (fleetd_infra::fabhome).
    pub fn of(st: &Settings) -> Result<Paths, String> {
        let fab_home = if let Some(rest) = st.union_fab_home.strip_prefix("~/") {
            std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(rest))
        } else if !st.union_fab_home.is_empty() {
            Some(PathBuf::from(&st.union_fab_home))
        } else {
            fleetd_infra::fabhome::fab_home()
        }
        .ok_or("tasks.fab_home is empty and neither FAB_HOME nor HOME names a fab home")?;
        Ok(Paths { ledger: fab_home.join(&st.union_ledger), routes: fab_home.join(&st.union_routes), fab_home })
    }
}

/// Where a resident keeps its union's checkpoint: `<tasks root>/.state/folds/task-union-<12 hex of the fleet ledger's
/// path>.ckpt` (gen3 workread_live.checkpoint_path's naming). gen5's payload is its own (each member's rows whole; gen3
/// writes ColdRow parts under `{"strict", "ledgers"}`), so it is named apart from gen3's `tasks-<hex>.ckpt`, which
/// gen5 can neither read nor may overwrite for a rollback.
pub fn checkpoint_path(root: &Path, paths: &Paths) -> PathBuf {
    let digest = fleetd_infra::crypto::sha256_hex(paths.ledger.to_string_lossy().as_bytes());
    root.join(".state/folds").join(format!("task-union-{}.ckpt", &digest[..12]))
}

/// One project's published route (gen3 taskroutes _check_route).
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub prefix: String,
    pub keep_numbers: bool,
    pub org: String,
    pub ledger: PathBuf,
    pub aliases: BTreeMap<String, String>,
}

/// The task rows a reader gets: id to row. A row is shared (`Arc`) with the member fold it was read into and the
/// published union it came through: a row nothing changed is one allocation however many views hold it (12-07: three
/// deep copies of every row, 433 MB of the live front's heap for 50 MB of latest-row JSON).
pub type View = BTreeMap<String, Arc<Row>>;

/// The published union: the latest row of every id, each migrated id's current one, and each own-ledger row's project.
#[derive(Debug, Default)]
pub struct Rows {
    pub rows: BTreeMap<String, Arc<Row>>,
    pub aliases: BTreeMap<String, String>,
    pub homes: BTreeMap<String, String>,
    pub routes: BTreeMap<String, Route>,
    /// Whether the fab home holds a task fold on disk (route index or fleet ledger open).
    pub bound: bool,
}

impl Rows {
    /// The id `id` names now: a migrated id's current one, else itself (gen3 TaskRows.resolve_id).
    pub fn resolve<'a>(&'a self, id: &'a str) -> &'a str { self.aliases.get(id).map_or(id, String::as_str) }

    /// The row `id` names, through a migration (gen3 TaskRows.get).
    pub fn get(&self, id: &str) -> Option<&Row> { self.rows.get(self.resolve(id)).map(|r| &**r) }
}

/// What the reader has done, for its own accounting: a read with nothing moved moves none of these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Ledger rows folded, over every member.
    pub rows_folded: u64,
    /// Route index documents parsed.
    pub routes_parsed: u64,
    /// Unions built from the members' folds.
    pub unions_built: u64,
    /// Ledger bytes read, over every member: the cold chain verification's and the fold's own tail past each cursor
    /// (gen3 `Ledger.verified_bytes` + `Ledger.bytes_read`, summed by workread_live.py `resume_line`).
    pub bytes_read: u64,
    /// The resumed prefixes those reads proved (gen3 `Ledger.prefix_bytes`).
    pub prefix_bytes: u64,
}

/// gen3 taskstate.identity: a file is unchanged while all of these are.
type Ident = (u64, u64, u64, i64, i64, i64, i64, u32, u64);

fn ident(m: &std::fs::Metadata) -> Ident {
    (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.mode(), m.nlink())
}

/// gen3 taskstate.identity as the checkpoint's JSON list of ints.
fn ident_vec(s: &Ident) -> Vec<i64> {
    vec![s.0 as i64, s.1 as i64, s.2 as i64, s.3, s.4, s.5, s.6, s.7 as i64, s.8 as i64]
}

fn private(m: &std::fs::Metadata) -> bool { m.is_file() && m.nlink() == 1 && m.uid() == fleetd_infra::peer::effective_uid() }

#[derive(Default)]
struct RouteIndex {
    key: Option<Ident>,
    read: bool,
    routes: BTreeMap<String, Route>,
}

impl RouteIndex {
    /// The routes, parsed again only when the file's identity moved; Ok(true) when they changed.
    fn read(&mut self, path: &Path, stats: &mut Stats) -> Result<bool, String> {
        let unreadable = |e: std::io::Error| format!("route index unreadable: {}: {e}", path.display());
        let not_priv = || format!("route index is not an owned private regular file: {}", path.display());
        let meta = match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let changed = !self.read || self.key.is_some();
                (self.key, self.read, self.routes) = (None, true, BTreeMap::new());
                return Ok(changed);
            }
            Err(e) => return Err(unreadable(e)),
            Ok(m) => m,
        };
        if !private(&meta) { return Err(not_priv()); }
        let meta_id = ident(&meta);
        if self.read && self.key == Some(meta_id) { return Ok(false); }
        self.read = false;
        let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(unreadable)?;
        let opened = file.metadata().map_err(unreadable)?;
        if !private(&opened) { return Err(not_priv()); }
        let mut bytes = Vec::with_capacity(opened.len() as usize);
        std::io::Read::read_to_end(&mut file, &mut bytes).map_err(unreadable)?;
        let after = file.metadata().map_err(unreadable)?;
        if ident(&opened) != meta_id || ident(&after) != meta_id || std::fs::symlink_metadata(path).map(|m| ident(&m)).ok() != Some(meta_id) {
            return Err(format!("route index changed during read: {}", path.display()));
        }
        let doc: Value = fleetd_infra::json::decode(&bytes)
            .map_err(|e| format!("the ledger route index {} does not read: {e}", path.display()))?;
        stats.routes_parsed += 1;
        self.routes = parse_routes(&doc, &path.display().to_string())?;
        (self.key, self.read) = (Some(meta_id), true);
        Ok(true)
    }
}

/// gen3 taskroutes PREFIX: a letter or digit, then up to 63 of letters, digits, `.`, `_` and `-`.
fn valid_prefix(p: &str) -> bool {
    let mut chars = p.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && p.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !RESERVED.contains(&p.to_ascii_lowercase().as_str())
}

fn check_route(project: &str, r: &Value) -> Result<Route, String> {
    let Some(m) = r.as_object().filter(|m| m.len() == ROUTE_FIELDS.len() && ROUTE_FIELDS.iter().all(|f| m.contains_key(*f))) else {
        return Err(format!("route for {project} does not carry exactly {}", ROUTE_FIELDS.join(", ")));
    };
    let Some(prefix) = m["prefix"].as_str().filter(|p| valid_prefix(p)) else {
        return Err(format!("route for {project} names no valid prefix"));
    };
    let (Some(keep_numbers), Some(org)) = (m["keep_numbers"].as_bool(), m["org"].as_str().filter(|o| !o.is_empty())) else {
        return Err(format!("route for {project} has a malformed keep_numbers or org"));
    };
    let Some(ledger) = m["ledger"].as_str().filter(|l| l.starts_with('/')) else {
        return Err(format!("route for {project} names no absolute ledger path"));
    };
    let Some(aliases) = m["aliases"].as_object()
        .and_then(|a| a.iter().map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned()))).collect::<Option<BTreeMap<_, _>>>())
    else { return Err(format!("route for {project} has a malformed alias map")); };
    let mut targets: Vec<&String> = aliases.values().collect();
    targets.sort();
    targets.dedup();
    if targets.len() != aliases.len() { return Err(format!("route for {project} maps two old ids to one row")); }
    Ok(Route { prefix: prefix.to_owned(), keep_numbers, org: org.to_owned(), ledger: PathBuf::from(ledger), aliases })
}

/// gen3 taskroutes.parse_routes: one index document checked whole. One bad route makes the whole index UNKNOWN, because
/// the union could not be told apart from a backlog that lost a project.
pub fn parse_routes(doc: &Value, place: &str) -> Result<BTreeMap<String, Route>, String> {
    let projects = doc.as_object()
        .filter(|d| d.get("schema").and_then(Value::as_u64) == Some(SCHEMA) && d.get("kind").and_then(Value::as_str) == Some(KIND))
        .and_then(|d| d.get("projects")).and_then(Value::as_object)
        .ok_or_else(|| format!("the ledger route index {place} is not a schema-{SCHEMA} {KIND} document"))?;
    let (mut out, mut prefixes, mut legacy) = (BTreeMap::new(), HashMap::<String, (String, bool)>::new(), HashMap::<String, String>::new());
    for (project, r) in projects {
        let route = check_route(project, r)?;
        if let Some((other, kept)) = prefixes.get(&route.prefix) {
            if !(route.keep_numbers && *kept) {
                return Err(format!("the prefix {} is routed to both {other} and {project}", route.prefix));
            }
        }
        prefixes.insert(route.prefix.clone(), (project.clone(), route.keep_numbers));
        for old in route.aliases.keys() {
            if let Some(first) = legacy.get(old) { return Err(format!("the old id {old} is aliased by both {first} and {project}")); }
            legacy.insert(old.clone(), project.clone());
        }
        out.insert(project.clone(), route);
    }
    Ok(out)
}

/// gen3 taskstate.Generation as plain checkpoint data: the file identity the fold stood on, the
/// byte cursor and its sha256, the line count, the latest-row fold, and how the last fold went.
/// `key` is the union's [`Ident`] spelled as ints (gen3's 7-field taskstate identity is the same
/// idea); an empty key is gen3's absent-ledger generation.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Generation {
    pub key: Vec<i64>,
    pub offset: u64,
    pub lines: u64,
    pub digest: String,
    pub observation: String,
    pub rows: BTreeMap<String, Arc<Row>>,
}

/// One checkpoint entry waiting for its ledger's path — gen3 `Owner.resume`'s
/// `(project, path, generation)` plus the cursor path `resume_fold` also judges ("the checkpoint
/// is another ledger's" refuses on either).
struct PendingEntry {
    project: Option<String>,
    path: String,
    cursor_path: Option<String>,
    generation: Generation,
}

/// One checkpointed member as the payload carries it: which ledger, its generation, its rows.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct MemberEntry {
    /// The routed project, or null for the fleet ledger (gen3 Owner.checkpoint's "" slot).
    project: Option<String>,
    path: String,
    generation: Generation,
}

/// What [`Union::save_checkpoint`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    /// The checkpoint was written; the count is the bytes.
    Written(usize),
    /// gen3 save_fold's "unchanged": the fold read less than `tail_bytes` since the checkpoint on
    /// disk this process wrote or resumed, so the state on disk already names it.
    Unchanged,
    /// gen3 save_fold's "not folded": no member holds a folded file, so there is nothing to name.
    NotFolded,
}

/// One member ledger's fold: the latest row of each id, read on from where the last read stopped. A file whose whole
/// identity (gen3 taskstate.identity) is unchanged is not read at all; one that moved is read on only when the append
/// protocol's chain witnesses that every byte past the proven prefix was appended (`Ledger::witness`, gen3
/// `ledgerfile.sealed`), else it is proved cold and folded from its start, so a rewrite in place is never served stale.
struct Member {
    path: PathBuf,
    ledger: Option<Ledger>,
    rows: HashMap<String, Arc<Row>>,
    lines: u64,
    seen: Option<Ident>,
    /// How the last completed fold went (gen3 Generation.observation): "initial", "appended",
    /// "resumed", "rewritten", "truncated", "partial" or "absent".
    observation: String,
    /// A checkpointed generation installed by [`Union::load_checkpoint`], consumed by the next
    /// fold's cold open — only before the first read, as gen3 `Fold.resume` demands.
    pending: Option<Generation>,
}

impl Member {
    fn new(path: PathBuf) -> Member {
        Member { path, ledger: None, rows: HashMap::new(), lines: 0, seen: None, observation: "initial".into(), pending: None }
    }

    fn forget(&mut self) -> bool {
        let had = self.ledger.is_some() || !self.rows.is_empty();
        (self.ledger, self.lines, self.seen, self.pending, self.rows) = (None, 0, None, None, HashMap::new());
        had
    }

    /// Fold what was appended since the last read; Ok(true) when the fold changed. A fault forgets the fold, so the
    /// next read starts cold.
    fn read(&mut self, required: bool, bounds: Bounds, stats: &mut Stats) -> Result<bool, String> {
        let got = self.fold(required, bounds, stats);
        if got.is_err() { self.forget(); }
        got
    }

    fn fold(&mut self, required: bool, bounds: Bounds, stats: &mut Stats) -> Result<bool, String> {
        let path = self.path.clone();
        let seen = match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if required { return Err(format!("required ledger is absent: {}", path.display())); }
                let had = self.forget();
                self.observation = "absent".into();
                return Ok(had);
            }
            Err(e) => return Err(format!("ledger unreadable: {}: {e}", path.display())),
            Ok(meta) => ident(&meta),
        };
        if self.ledger.is_some() && self.seen == Some(seen) { return Ok(false); }
        // gen3 taskstate's observation for this fold; a diagnosed rewrite survives the reopen it causes.
        let (mut changed, mut how) = (false, "initial");
        loop {
            let opened = self.ledger.is_none();
            if opened {
                // gen3 Fold.resume: a checkpointed generation installs only before the first read,
                // and only when the cold verification's own bytes prove its prefix.
                let pending = self.pending.take();
                let had = self.forget();
                changed |= had;
                let diagnosed = matches!(how, "rewritten" | "rotated" | "truncated");
                let ledger = if let Some(g) = pending {
                    let (ledger, resumed) = if g.key.len() >= 2 {
                        Ledger::open_resuming(path.clone(), bounds, g.offset, &g.digest, g.key[0] as u64, g.key[1] as u64)
                            .map_err(|f| fault(&path, f))?
                    } else {
                        (Ledger::open(path.clone(), bounds).map_err(|f| fault(&path, f))?, false)
                    };
                    stats.bytes_read += ledger.verified_bytes();
                    if resumed {
                        stats.prefix_bytes += g.offset;
                        (self.rows, self.lines) = (g.rows.into_iter().collect(), g.lines);
                    }
                    if !diagnosed { how = if resumed { "resumed" } else { "rewritten" }; }
                    ledger
                } else {
                    let ledger = Ledger::open(path.clone(), bounds).map_err(|f| fault(&path, f))?;
                    stats.bytes_read += ledger.verified_bytes();
                    if !diagnosed { how = if had { "rewritten" } else { "initial" }; }
                    ledger
                };
                self.ledger = Some(ledger);
            } else {
                let was = self.seen.expect("a held ledger was folded");
                let witnessed = seen.2 > was.2 && self.ledger.as_mut().expect("held").witness().map_err(|f| fault(&path, f))?;
                if !witnessed {
                    // Moved without growing, or grew past what the chain witnesses (rewritten in place,
                    // replaced, shortened, never sealed): proved cold again and folded from its start.
                    how = if (seen.0, seen.1) != (was.0, was.1) { "rotated" } else if seen.2 < was.2 { "truncated" } else { "rewritten" };
                    self.ledger = None;
                    continue;
                }
                how = "appended";
            }
            let tail = self.ledger.as_mut().expect("opened above").read().map_err(|f| fault(&path, f))?;
            stats.bytes_read += tail.file_bytes;
            if tail.reset && (!opened || how == "resumed") {
                // The file moved under the fold: a resumed member's installed rows are the old
                // file's, so they go with the ledger and the fold starts whole.
                self.forget();
                how = "rewritten";
                continue;
            }
            let mut blanks = tail.blanks.iter().peekable();
            for (i, (row, size)) in tail.rows.into_iter().zip(tail.sizes).enumerate() {
                if blanks.peek().is_some_and(|b| **b == i) {
                    // gen3 _row_verdict: an empty line is no JSON, so a strict reader refuses it.
                    return Err(format!("corrupt ledger line {} is not valid UTF-8 JSON", self.lines + 1));
                }
                self.lines += 1;
                let line = self.lines;
                if size >= bounds.max_row_bytes { return Err(format!("corrupt ledger line {line} exceeds {} bytes", bounds.max_row_bytes)); }
                let row = row.ok_or_else(|| format!("corrupt ledger line {line} is not valid UTF-8 JSON"))?;
                let id = match row.get("id") {
                    Some(Value::String(id)) if !id.is_empty() => id.clone(),
                    Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
                    _ => return Err(format!("corrupt ledger line {line} is not an object with a non-empty id")),
                };
                stats.rows_folded += 1;
                self.rows.insert(id, Arc::new(row));
                changed = true;
            }
            if blanks.next().is_some() { return Err(format!("corrupt ledger line {} is not valid UTF-8 JSON", self.lines + 1)); }
            break;
        }
        (self.seen, self.observation) = (Some(seen), how.to_owned());
        Ok(changed)
    }

    /// gen3 taskstate.Generation for the checkpoint payload: the file identity, the byte cursor and
    /// its running sha256, the line count, the latest-row fold and how the fold went. `None` before
    /// the member ever folded a file (gen3 skips a generation whose key is None).
    fn generation(&self) -> Option<Generation> {
        let ledger = self.ledger.as_ref()?;
        Some(Generation {
            key: ident_vec(&self.seen?), offset: ledger.offset(), lines: self.lines, digest: ledger.digest_hex(),
            observation: self.observation.clone(), rows: self.rows.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect(),
        })
    }

    /// gen3 foldcheckpoint.cursor for this member's fold.
    fn cursor(&self) -> Option<Cursor> {
        let ledger = self.ledger.as_ref()?;
        Some(Cursor { path: self.path.to_string_lossy().into_owned(), identity: ident_vec(&self.seen?), offset: ledger.offset(), sha256: Some(ledger.digest_hex()) })
    }
}

/// One member's cursor and payload entry, when it has folded a file — gen3 `Owner.checkpoint`
/// skips a generation whose key is None.
fn member_checkpoint(project: Option<&str>, m: &Member, cursors: &mut Vec<Cursor>, entries: &mut Vec<MemberEntry>) {
    if let (Some(c), Some(g)) = (m.cursor(), m.generation()) {
        cursors.push(c);
        entries.push(MemberEntry { project: project.map(str::to_owned), path: m.path.to_string_lossy().into_owned(), generation: g });
    }
}

/// gen3 foldcheckpoint.within_tail, the union's unchanged-save skip: whether folds at cursors `now` may stand on the
/// checkpoint written at cursors `written`: the same ledgers, each on the same file (device and inode) and not behind it,
/// and fewer than `tail_bytes` read past it in all. With `tail_bytes` 0 only the very cursors written stand.
fn within_tail(written: &[Cursor], now: &[Cursor], tail_bytes: u64) -> bool {
    if tail_bytes == 0 { return written == now; }
    if written.len() != now.len() { return false; }
    let mut gained = 0u64;
    for (old, new) in written.iter().zip(now) {
        if old.path != new.path || old.identity.len() < 2 || new.identity.len() < 2 || old.identity[..2] != new.identity[..2] || new.offset < old.offset {
            return false;
        }
        gained = gained.saturating_add(new.offset - old.offset);
    }
    gained < tail_bytes
}

/// gen3 foldcheckpoint.mark: the checkpoint file's (dev, ino, size), for [`still_written`].
fn mark(path: &Path) -> Option<(u64, u64, u64)> {
    let m = std::fs::symlink_metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.len()))
}

/// gen3 foldcheckpoint.still_written: whether the checkpoint at `path` is still the file this process wrote.
fn still_written(path: &Path, written: Option<(u64, u64, u64)>) -> bool { written.is_some_and(|w| mark(path) == Some(w)) }

fn fault(path: &Path, f: Fault) -> String {
    match f {
        Fault::NotPrivate => format!("ledger is not an owned private regular file: {}", path.display()),
        Fault::Read(why) => format!("ledger unreadable: {}: {why}", path.display()),
        other => format!("ledger unreadable: {}: {other:?}", path.display()),
    }
}

/// gen3 Owner._bound: a member lives under the fab home, by its words and, where it exists, by where it resolves.
fn bound(home: &Path, path: &Path) -> Result<PathBuf, String> {
    let outside = || format!("canonical source is outside the explicit state root: {}", path.display());
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) || !path.starts_with(home) { return Err(outside()); }
    if let (Ok(real), Ok(root)) = (std::fs::canonicalize(path), std::fs::canonicalize(home)) {
        if !real.starts_with(root) { return Err(outside()); }
    }
    Ok(path.to_path_buf())
}

/// gen3 taskroutes.relinked: a row's story links (`continues`, `order`) naming each migrated id by its current one. A row
/// whose links name no migrated id is the same row, shared, never a copy.
fn relinked(row: &Arc<Row>, aliases: &BTreeMap<String, String>) -> Arc<Row> {
    let names = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|id| aliases.contains_key(id));
    if !names(row.get("continues")) && !row.get("order").and_then(Value::as_array).is_some_and(|o| o.iter().any(|x| names(Some(x)))) {
        return Arc::clone(row);
    }
    let mut row = (**row).clone();
    if let Some(now) = row.get("continues").and_then(Value::as_str).and_then(|p| aliases.get(p)).cloned() {
        row.insert("continues".into(), Value::String(now));
    }
    for o in row.get_mut("order").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(now) = o.as_str().and_then(|id| aliases.get(id)).cloned() { *o = Value::String(now); }
    }
    Arc::new(row)
}

/// gen3 taskroutes.union, pure: the fleet ledger's fold and each routed project's own fold made one population. A row in
/// two own ledgers, or an alias whose row its project's ledger does not hold, is UNKNOWN.
pub fn union(
    fleet: &HashMap<String, Arc<Row>>,
    projects: &BTreeMap<String, &HashMap<String, Arc<Row>>>,
    routes: &BTreeMap<String, Route>,
) -> Result<Rows, String> {
    let (mut latest, mut homes, mut aliases) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    for (project, rows) in projects {
        let mut ids: Vec<&String> = rows.keys().collect();
        ids.sort();
        for rid in ids {
            if let Some(first) = homes.get(rid) { return Err(format!("{rid} is in both {first}'s and {project}'s own ledgers")); }
            latest.insert(rid.clone(), &rows[rid]);
            homes.insert(rid.clone(), project.clone());
        }
    }
    for (project, route) in routes {
        for (old, target) in &route.aliases {
            if !projects.get(project).is_some_and(|rows| rows.contains_key(target)) {
                return Err(format!("{old} was migrated to {target}, which its project's own ledger does not hold"));
            }
        }
        aliases.extend(route.aliases.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let mut out = BTreeMap::new();
    let mut ids: Vec<&String> = fleet.keys().collect();
    ids.sort();
    for old in ids {
        let target = aliases.get(old).unwrap_or(old);
        if let Some(row) = latest.remove(target) { out.insert(target.clone(), Arc::clone(row)); }
        else if aliases.contains_key(old) { return Err(format!("{old} was migrated to {target}, which its project's own ledger does not hold")); }
        else { out.insert(old.clone(), Arc::clone(&fleet[old])); }
    }
    out.extend(latest.into_iter().map(|(k, v)| (k, Arc::clone(v))));
    if !aliases.is_empty() { out = out.into_iter().map(|(k, row)| (k, relinked(&row, &aliases))).collect(); }
    Ok(Rows { rows: out, aliases, homes, routes: routes.clone(), bound: false })
}

/// gen3 follow.Follow.task_row: a native record as the task row the union's readers know (`status` from its state, done
/// closed and abandoned archived; `last_updated` its `ts`; a goal's criteria as `goal`; `native_revision` the sha256 of
/// the record's compact key-sorted JSON, the change key a reader compares).
pub fn task_row(record: &Row) -> Row {
    let mut row = record.clone();
    row.insert("last_updated".into(), record.get("ts").cloned().unwrap_or(Value::Null));
    let text = fleetd_infra::json::encode_compact_sorted(&Value::Object(record.clone())).unwrap_or_default();
    row.insert("native_revision".into(), Value::String(fleetd_infra::crypto::sha256_hex(text.as_bytes())));
    let status = match s(record, "state") {
        "open" | "orphaned" => "open",
        "active" | "late" | "met" => "in_progress",
        "done" => "closed",
        "abandoned" => "archived",
        other => other,
    };
    row.insert("status".into(), Value::String(status.into()));
    if let Some(goal) = record.get("criteria_goal").filter(|g| truthy(g)) {
        row.insert("goal".into(), goal.clone());
    } else if s(record, "kind") == "goal" {
        let criteria = record.get("criteria").filter(|c| truthy(c)).cloned().unwrap_or(Value::Array(Vec::new()));
        row.insert("goal".into(), serde_json::json!({"criteria": criteria}));
    }
    row
}

/// Python truth of a JSON value.
/// gen3 queue_pull.current_tasks: the union with each row a native record continues replaced by that record's row laid
/// over it (same id, or its `continued_as`), and a row continued elsewhere with no native successor dropped. `native`
/// is each native record by id, made a task row (`task_row`) only where one is laid: a row laid over is the one new
/// allocation, every other row is the union's own, shared.
pub fn current(rows: &Rows, native: &HashMap<&str, &Row>) -> View {
    let mut merged = BTreeMap::new();
    for (key, row) in &rows.rows {
        let onward = row.get(CONTINUED_AS).and_then(Value::as_str);
        let (successor, link) = match native.get(key.as_str()) {
            Some(n) => (Some(n), key.as_str()),
            None => (onward.and_then(|c| native.get(c)), onward.unwrap_or(key)),
        };
        if let Some(successor) = successor.filter(|n| n.get("state").is_some_and(|v| !v.is_null())) {
            let mut laid = (**row).clone();
            laid.extend(task_row(successor));
            merged.insert(rows.resolve(link).to_owned(), Arc::new(laid));
        } else if row.get("state").is_some_and(|v| !v.is_null()) || !row.get(CONTINUED_AS).is_some_and(truthy) {
            merged.insert(key.clone(), Arc::clone(row));
        }
    }
    merged
}

/// The resident's union reader: the members, the route index and the published union, each kept across reads.
#[derive(Default)]
pub struct Union {
    paths: Option<Paths>,
    routes: RouteIndex,
    fleet: Option<Member>,
    projects: BTreeMap<String, Member>,
    published: Option<Arc<Rows>>,
    /// The merged view, kept against the union it was laid over and the native record's generation.
    merged: Option<(Arc<Rows>, u64, Arc<View>)>,
    /// Checkpoint entries [`Union::load_checkpoint`] took, installed into a member when its ledger's
    /// path comes up in a gather — gen3 `Owner.resume`'s `[(project, path, generation)]`.
    pending: Vec<PendingEntry>,
    /// The checkpoint this process last wrote or resumed from: its path, the cursors it named and
    /// the file's mark — gen3 `Fold._checkpointed`, for save_fold's unchanged skip.
    checkpointed: Option<Checkpointed>,
    /// [`Union::read_kept`]'s resume, tried once before the first read: how many entries it installed, or why none.
    resumed: Option<Result<usize, String>>,
    /// When [`Union::read_kept`] last tried a save (gen3 LiveWork's checkpoint cadence).
    saved_at: Option<std::time::Instant>,
    /// What the saves said (crate::warmup): a failure once per change, the first round once.
    latch: crate::warmup::SaveLatch,
    pub stats: Stats,
}

/// The checkpoint's path, the cursors it named and the file's mark (gen3 `Fold._checkpointed`).
type Checkpointed = (PathBuf, Vec<Cursor>, Option<(u64, u64, u64)>);

impl Union {
    /// The member ledgers this union reads: the fleet ledger and each routed project's (gen3 workread_live.py
    /// `resume_line`'s `[owner.ledger] + owner.projects`).
    pub fn ledgers(&self) -> usize {
        usize::from(self.fleet.is_some()) + self.projects.len()
    }

    /// Whether this union has read nothing yet, so a checkpoint may still install (gen3 `owner.ledger.generation is None`).
    pub fn unread(&self) -> bool {
        self.fleet.is_none() && self.projects.is_empty() && self.published.is_none()
    }

    /// The union now. Err is UNKNOWN, naming why; never an empty union in its place.
    pub fn read(&mut self, paths: &Paths, bounds: Bounds) -> Result<Arc<Rows>, String> {
        if self.paths.as_ref() != Some(paths) {
            // The paths' first arrival resets the union — but a checkpoint loaded before the first
            // read (gen3 Owner.resume) survives it: its entries install into the members this read
            // creates, and its receipt is what save_fold's unchanged skip judges.
            let (stats, pending, checkpointed, resumed, saved_at, latch) = (
                self.stats, std::mem::take(&mut self.pending), self.checkpointed.take(), self.resumed.take(), self.saved_at,
                std::mem::take(&mut self.latch),
            );
            *self = Union { paths: Some(paths.clone()), pending, checkpointed, resumed, saved_at, latch, stats, ..Union::default() };
        }
        let got = self.gather(paths, bounds);
        if got.is_err() { self.published = None; }
        got
    }

    /// A resident's read (gen3 workread_live.warm_tasks then save_tasks): before the first read the checkpoint at
    /// [`checkpoint_path`] is installed, so each ledger's cold open proves its resumed prefix and only the tail is
    /// parsed; one that does not stand is a whole fold, as before. The saving reader writes one right after its first
    /// read, so the next start resumes, then at most every `tasks.fold_checkpoint_s`, and only once the ledgers gained
    /// `tasks.fold_checkpoint_tail_bytes` past the one on disk (`save_checkpoint`'s unchanged skip).
    pub fn read_kept(&mut self, root: &Path, st: &Settings, paths: &Paths, save: bool) -> Result<Arc<Rows>, String> {
        let (ckpt, first, began) = (checkpoint_path(root, paths), self.resumed.is_none(), std::time::Instant::now());
        if first { self.resumed = Some(self.load_checkpoint(&ckpt)); }
        let rows = match self.read(paths, st.ledger) {
            Ok(rows) => rows,
            Err(why) => {
                if first { eprintln!("fleetd: task fold: not folded ({why})"); }
                return Err(why);
            }
        };
        if first {
            // gen3 warm_tasks SAYS WHICH (5775741eaab3): one line per start, so a start's own log tells a resume from a refold.
            let age = std::fs::metadata(&ckpt)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| std::time::SystemTime::now().duration_since(m).ok())
                .map_or_else(|| "absent".to_owned(), |d| crate::warmup::span(d.as_secs_f64()));
            let resumed = self.resumed.clone().unwrap_or_else(|| Err("not tried".into()));
            let s = self.stats;
            eprintln!("{}", crate::warmup::resume_line(&resumed, &age, began.elapsed().as_secs_f64(), self.ledgers(), s.bytes_read, s.prefix_bytes, s.rows_folded));
        }
        let every = std::time::Duration::from_secs(st.union_checkpoint_s);
        if save && self.saved_at.is_none_or(|at| at.elapsed() >= every) {
            self.saved_at = Some(std::time::Instant::now());
            self.save_said(&ckpt, st, paths);
            if let Some(line) = self.latch.round_done() { eprintln!("{line}"); }
        }
        Ok(rows)
    }

    /// The last save, at the duty's stop (gen3 `server.on_close(warmup.stop)`), so a restart folds only what the ledgers
    /// gained. A union that never read keeps the checkpoint it has.
    pub fn save_at_stop(&mut self, root: &Path, st: &Settings, paths: &Paths) {
        if self.resumed.is_some() {
            self.save_said(&checkpoint_path(root, paths), st, paths);
        }
    }

    /// One save of the one checkpoint, its failure said once per change (crate::warmup::SaveLatch).
    fn save_said(&mut self, ckpt: &Path, st: &Settings, paths: &Paths) {
        use crate::warmup::Saved;
        let got = self.save_checkpoint(ckpt, paths, st.ledger, st.union_checkpoint_tail_bytes).map(|out| match out {
            SaveOutcome::Written(n) => Saved::Bytes(n),
            SaveOutcome::Unchanged => Saved::Word("unchanged".into()),
            SaveOutcome::NotFolded => Saved::Word("not folded".into()),
        });
        if let Some(line) = self.latch.record("tasks", got) { eprintln!("{line}"); }
    }

    fn gather(&mut self, paths: &Paths, bounds: Bounds) -> Result<Arc<Rows>, String> {
        let routes = bound(&paths.fab_home, &paths.routes)?;
        let mut moved = self.routes.read(&routes, &mut self.stats).map_err(|e| format!("ledger routing UNKNOWN: {e}"))?;
        let ledger = bound(&paths.fab_home, &paths.ledger)?;
        let required = !self.routes.routes.is_empty();
        let fleet = self.fleet.get_or_insert_with(|| Member::new(ledger.clone()));
        if fleet.ledger.is_none() && fleet.pending.is_none() { fleet.pending = Self::take_pending(&mut self.pending, None, &ledger); }
        moved |= fleet.read(required, bounds, &mut self.stats)?;
        let mut kept = BTreeMap::new();
        for (project, route) in &self.routes.routes {
            let path = bound(&paths.fab_home, &route.ledger)?;
            let mut member = match self.projects.remove(project) {
                Some(m) if m.path == path => m,
                _ => { moved = true; Member::new(path.clone()) }
            };
            if member.ledger.is_none() && member.pending.is_none() { member.pending = Self::take_pending(&mut self.pending, Some(project), &path); }
            let read = member.read(true, bounds, &mut self.stats);
            kept.insert(project.clone(), member);
            match read {
                Ok(changed) => moved |= changed,
                Err(why) => {
                    // The members already read stay kept: one failing ledger never costs its peers their folds.
                    self.projects.append(&mut kept);
                    return Err(why);
                }
            }
        }
        moved |= !self.projects.is_empty();
        self.projects = kept;
        let bound = self.routes.key.is_some() || self.fleet.as_ref().is_some_and(|m| m.ledger.is_some());
        if let (false, Some(published)) = (moved, &self.published) {
            if published.bound == bound {
                return Ok(Arc::clone(published));
            }
        }
        let folds = self.projects.iter().map(|(p, m)| (p.clone(), &m.rows)).collect();
        let mut rows = union(&self.fleet.as_ref().expect("read above").rows, &folds, &self.routes.routes)?;
        rows.bound = bound;
        let rows = Arc::new(rows);
        self.stats.unions_built += 1;
        self.published = Some(Arc::clone(&rows));
        Ok(rows)
    }

    /// gen3 tasklegacy.amend through this reader: under `ledger`'s own writer lock (`<ledger>.lock`, the one gen3's writers
    /// take), the union is read on, so `change` is handed the row `id` holds in THAT ledger as it stands now, never the
    /// published projection; the whole row it answers is appended there and sealed in the ledger's chain. Ok(false) is a
    /// change that wrote nothing. A ledger that holds no such row, a lock not had, an unread union and a row past the line
    /// cap each refuse by name.
    pub fn amend(
        &mut self, paths: &Paths, bounds: Bounds, ledger: &Path, id: &str,
        change: impl FnOnce(&Row) -> Result<Option<Row>, String>,
    ) -> Result<bool, String> {
        let absent = || format!("{id} is not in {}", ledger.display());
        self.read(paths, bounds)?;
        let _held = self.member(ledger).and_then(|m| m.ledger.as_ref()).ok_or_else(absent)?
            .lock().map_err(|_| format!("{} is locked by another writer", ledger.display()))?;
        self.read(paths, bounds)?;
        let member = self.member(ledger).ok_or_else(absent)?;
        let prev = member.rows.get(id).ok_or_else(absent)?;
        let Some(row) = change(prev)? else { return Ok(false) };
        member.ledger.as_mut().ok_or_else(absent)?.append(&row).map_err(|f| match f {
            Fault::TooBig(cap) => format!("{id} would not append to {} (over {cap} bytes, tasks.archive_trigger_pct, or a short write)", ledger.display()),
            other => fault(ledger, other),
        })?;
        Ok(true)
    }

    /// gen3 `Owner.resume`'s per-ledger install: the checkpoint entry naming this project (None
    /// for the fleet ledger) and this path — on BOTH the payload's path and its cursor's, as
    /// gen3's resume_fold refuses "another ledger's" on the cursor — taken once.
    fn take_pending(pending: &mut Vec<PendingEntry>, project: Option<&str>, path: &Path) -> Option<Generation> {
        let at = pending.iter().position(|e| {
            e.project.as_deref() == project && Path::new(e.path.as_str()) == path
                && e.cursor_path.as_deref().is_none_or(|cp| Path::new(cp) == path)
        })?;
        Some(pending.remove(at).generation)
    }

    /// gen3 foldcheckpoint.resume_fold + taskstate.Owner.resume over the union: take a checkpoint's
    /// generations before the first read. -> how many entries the checkpoint carried; the next
    /// [`Union::read`] installs each into the member folding its ledger, whose cold open proves the
    /// prefix from the verification's own bytes and parses only the tail — the ledger is read once.
    /// A checkpoint that does not read, or whose payload is another shape, is Err and the union
    /// folds whole, never a state.
    pub fn load_checkpoint(&mut self, path: &Path) -> Result<usize, String> {
        let cp = checkpoint::load(path)?;
        let entries: Vec<MemberEntry> = serde_json::from_slice(&cp.payload)
            .map_err(|e| format!("the checkpoint holds another state shape: {e}"))?;
        // gen3 Owner.resume installs only into an owner that has not read.
        if self.fleet.is_some() || !self.projects.is_empty() || self.published.is_some() { return Ok(0); }
        let count = entries.len();
        // The checkpoint resumed is the one on disk, so a save inside its tail writes nothing.
        self.checkpointed = Some((path.to_path_buf(), cp.cursors.clone(), mark(path)));
        self.pending = entries.into_iter().enumerate().map(|(i, e)| PendingEntry {
            cursor_path: cp.cursors.get(i).map(|c| c.path.clone()), project: e.project, path: e.path, generation: e.generation,
        }).collect();
        Ok(count)
    }

    /// gen3 foldcheckpoint.save_fold over the union: fold first, then write each member's cursor
    /// and folded rows atomically. -> the outcome; a checkpoint on disk this process wrote or
    /// resumed already names a fold within `tail_bytes`, so the save is "unchanged" and writes
    /// nothing (gen3's idle-ledger skip).
    pub fn save_checkpoint(&mut self, checkpoint: &Path, paths: &Paths, bounds: Bounds, tail_bytes: u64) -> Result<SaveOutcome, String> {
        self.read(paths, bounds)?;
        let (mut cursors, mut entries) = (Vec::new(), Vec::new());
        if let Some(m) = &self.fleet { member_checkpoint(None, m, &mut cursors, &mut entries); }
        for (project, m) in &self.projects { member_checkpoint(Some(project), m, &mut cursors, &mut entries); }
        if cursors.is_empty() { return Ok(SaveOutcome::NotFolded); }
        if self.checkpointed.as_ref().is_some_and(|(p, held, written)| {
            p == checkpoint && still_written(checkpoint, *written) && within_tail(held, &cursors, tail_bytes)
        }) {
            return Ok(SaveOutcome::Unchanged);
        }
        let payload = serde_json::to_vec(&entries).map_err(|e| format!("the checkpoint payload does not encode: {e}"))?;
        let written = checkpoint::save(checkpoint, "fleetd-tasks", &cursors, &payload)?;
        self.checkpointed = Some((checkpoint.to_path_buf(), cursors, mark(checkpoint)));
        Ok(SaveOutcome::Written(written))
    }

    /// The member reading `ledger`: the fleet ledger or a routed project's own.
    fn member(&mut self, ledger: &Path) -> Option<&mut Member> {
        self.fleet.as_mut().filter(|m| m.path == ledger).or_else(|| self.projects.values_mut().find(|m| m.path == ledger))
    }

    /// gen3 queue_pull `_read_tasks`: the union with the native record's rows laid over the rows they continue, kept
    /// until the union or the record moves.
    pub fn current(&mut self, rows: &Arc<Rows>, record: &Record) -> Arc<View> {
        if let Some((laid_on, generation, view)) = &self.merged {
            if Arc::ptr_eq(laid_on, rows) && *generation == record.generation() { return Arc::clone(view); }
        }
        let native: HashMap<&str, &Row> = record.records().map(|r| (s(r, "id"), r)).collect();
        let view = Arc::new(current(rows, &native));
        self.merged = Some((Arc::clone(rows), record.generation(), Arc::clone(&view)));
        view
    }
}

fleetd_infra::heap_size!(Route; prefix, org, ledger, aliases);
fleetd_infra::heap_size!(Member; path, rows, observation);

/// What bounds the union's census reading: the tasks that exist (latest row per id), not their history.
pub const CENSUS_BOUND: &str = "tasks (latest row per id)";

/// The allocation an `Arc<T>` adds beside the heap its value owns: the two counts and the value.
fn arc_cell<T>() -> usize {
    2 * std::mem::size_of::<usize>() + std::mem::size_of::<T>()
}

impl Union {
    /// The routed task union under `owner`: its entries the member folds' latest rows, its bytes each allocation once. A
    /// row is one `Arc<Row>` shared by its member fold, the published union and the merged view (edeae756a), so the members
    /// own the rows, and the published union and the view add their own trees and only the rows no member holds (a
    /// relinked row, a row a native record was laid over). A view laid on a union since replaced keeps that union alive
    /// and is counted the same way. Counting each holder whole read every row three times (12-08: the N9 census on hot25).
    pub fn census(&self, owner: &str, source: &str) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::bytes_of;
        let entries = self.members().map(|m| m.rows.len()).sum();
        let mut bytes = bytes_of(&self.fleet) + bytes_of(&self.projects);
        let published = self.published.as_ref();
        if let Some(rows) = published {
            bytes += self.rows_beyond(rows);
        }
        if let Some((laid_on, _, view)) = &self.merged {
            if !published.is_some_and(|p| Arc::ptr_eq(p, laid_on)) {
                bytes += self.rows_beyond(laid_on);
            }
            bytes += view_beyond(view, laid_on);
        }
        fleetd_infra::heap::Reading::new(owner, source, CENSUS_BOUND).entries(entries).bytes(bytes)
    }

    /// The heap a reader's `(view, rows)` snapshot keeps alive past this union: none while they are the union's own
    /// published rows and merged view; for a snapshot of a union since replaced, its trees and the rows no member holds.
    pub fn census_beyond(&self, view: &Arc<View>, rows: &Arc<Rows>) -> u64 {
        let held_rows = self.published.iter().chain(self.merged.iter().map(|(r, _, _)| r)).any(|r| Arc::ptr_eq(r, rows));
        let held_view = self.merged.as_ref().is_some_and(|(_, _, v)| Arc::ptr_eq(v, view));
        (if held_rows { 0 } else { self.rows_beyond(rows) }) + if held_view { 0 } else { view_beyond(view, rows) }
    }

    fn members(&self) -> impl Iterator<Item = &Member> {
        self.fleet.iter().chain(self.projects.values())
    }

    /// One published union's allocation: its `Arc`, its trees and side tables, and each row no member fold holds.
    fn rows_beyond(&self, rows: &Arc<Rows>) -> u64 {
        use fleetd_infra::heap::{sampled, shallow_tree, HeapSize};
        let own = arc_cell::<Rows>() + shallow_tree(&rows.rows) + rows.aliases.heap_bytes() + rows.homes.heap_bytes() + rows.routes.heap_bytes();
        let unshared = sampled(rows.rows.len(), rows.rows.iter(), |(id, row)| {
            let held = self.members().any(|m| m.rows.get(id).is_some_and(|kept| Arc::ptr_eq(kept, row)));
            if held { 0 } else { row.heap_bytes() }
        });
        (own + unshared) as u64
    }
}

/// One merged view's allocation: its `Arc`, its tree, and each row the union `on` does not hold (a laid row).
fn view_beyond(view: &Arc<View>, on: &Rows) -> u64 {
    use fleetd_infra::heap::{sampled, shallow_tree, HeapSize};
    let unshared = sampled(view.len(), view.iter(), |(id, row)| {
        if on.rows.get(id).is_some_and(|kept| Arc::ptr_eq(kept, row)) { 0 } else { row.heap_bytes() }
    });
    (arc_cell::<View>() + shallow_tree(&**view) + unshared) as u64
}
