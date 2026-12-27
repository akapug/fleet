//! One reader, kept in the resident: a member is read through the ledger module (`ledger`: its chain verified cold when
//! first opened or when its file was replaced or shortened, then only the lines appended since), the route index is
//! parsed again only when its file identity moved, and the union is rebuilt only when a member or the index changed.
//! A read with nothing moved costs one stat per file and returns the published union itself.

use crate::ledger::{Bounds, Fault, Ledger, Row, Stand, Whole};
use crate::legacy;
use crate::record::{s, Record};
use crate::settings::Settings;
use fleetd_infra::checkpoint::{self, Cursor};
use fleetd_infra::crypto::Sha256Running;
use fleetd_infra::filecache::{AppendProbe, FileStamp};
use fleetd_infra::json::truthy;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const SCHEMA: u64 = 1;
const KIND: &str = "fab-ledger-routes";
const RESERVED: [&str; 1] = ["task"];
const ROUTE_FIELDS: [&str; 8] = ["prefix", "keep_numbers", "org", "ledger", "aliases", "archive", "switched", "proof"];
const CONTINUED_AS: &str = "continued_as";
/// The rows a start folds past which what they leave behind is worth the second that [`Union::take_up_again`] costs.
const HOLES_ROWS: u64 = 10_000;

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

pub fn checkpoint_path(root: &Path, paths: &Paths) -> PathBuf {
    let digest = fleetd_infra::crypto::sha256_hex(paths.ledger.to_string_lossy().as_bytes());
    root.join(".state/folds").join(format!("task-union-{}.ckpt", &digest[..12]))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub prefix: String,
    pub keep_numbers: bool,
    pub org: String,
    pub ledger: PathBuf,
    pub aliases: BTreeMap<String, String>,
}

/// The task rows a reader gets: id to row. A row is shared (`Arc`) with the member fold it was read into and the
/// published union it came through: a row nothing changed is one allocation however many views hold it.
pub type View = BTreeMap<String, Arc<Row>>;

/// On-disk byte slice of a cold-slimmed closed row in its ledger file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ColdLoc {
    pub offset: u64,
    pub len: u32,
}

impl fleetd_infra::heap::HeapSize for ColdLoc {
    fn heap_bytes(&self) -> usize { 0 }
}

/// Fields kept hot in RAM for an ended (closed/done/archived/abandoned/dropped/cancelled) row: everything bulk scans
/// (`fab task list`, `priorities`, `legacy::pick`, `relinked`, `current`, `map_index` rev & hit rendering) read without
/// touching disk. Heavy prose (`comments`, `note`, `closed_reason`, `observed`, `refs`, etc.) stays on its ledger line
/// and rehydrates via [`Rows::full`] or [`Union::amend`].
const CLOSED_HOT_FIELDS: &[&str] = &[
    "id", "status", "state", "title", "subject", "ask",
    "owner", "by", "project", "about", "priority", "kind", "intent",
    "last_updated", "ts", "at", "created", "closed_at", "closed_by", "closed",
    "continued_as", "continues", "order", "labels", "close_proposal",
];

fn row_id(row: &Row) -> Option<String> {
    match row.get("id") {
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => Some(n.to_string()),
        _ => None,
    }
}

fn is_ended_row(row: &Row) -> bool {
    let st = s(row, "status");
    let st = if st.is_empty() { s(row, "state") } else { st };
    matches!(st, "closed" | "done" | "archived" | "abandoned" | "dropped" | "cancelled" | "canceled")
}

const COLD_ROW_CACHE_MAX_FILES: usize = 32;
const COLD_ROW_CACHE_MAX_BYTES: usize = 96 << 20;

type ColdKey = (u64, u32);
type ColdSlice = (ColdKey, Arc<[u8]>);
type ColdHit<'a> = (usize, ColdLoc, &'a str, Arc<[u8]>);

struct ColdFileEntry {
    tick: u64,
    probe: AppendProbe,
    rows: HashMap<ColdKey, Arc<[u8]>>,
    bytes: usize,
}

#[derive(Default)]
struct ColdRowCache {
    tick: u64,
    total_bytes: usize,
    files: HashMap<PathBuf, ColdFileEntry>,
}

impl ColdRowCache {
    fn row_cost(len: usize) -> usize {
        len.saturating_add(48)
    }

    fn remove(&mut self, path: &Path) {
        if let Some(old) = self.files.remove(path) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
    }

    fn evict_other_for(&mut self, keep: &Path, need_bytes: usize, need_slot: bool) {
        while (need_slot && self.files.len() >= COLD_ROW_CACHE_MAX_FILES)
            || self.total_bytes.saturating_add(need_bytes) > COLD_ROW_CACHE_MAX_BYTES
        {
            let Some(oldest) = self
                .files
                .iter()
                .filter(|(k, _)| k.as_path() != keep)
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }

    fn put_or_merge(&mut self, path: PathBuf, probe: AppendProbe, fresh: Vec<ColdSlice>, replace: bool) {
        if replace {
            self.remove(&path);
        }
        let add_bytes: usize = fresh
            .iter()
            .filter(|(k, _)| self.files.get(&path).is_none_or(|e| !e.rows.contains_key(k)))
            .map(|(_, b)| Self::row_cost(b.len()))
            .sum();
        let need_slot = !self.files.contains_key(&path);
        let budget_want = add_bytes.min(COLD_ROW_CACHE_MAX_BYTES);
        self.evict_other_for(&path, budget_want, need_slot);
        if need_slot && self.files.len() >= COLD_ROW_CACHE_MAX_FILES {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.files.entry(path).or_insert_with(|| ColdFileEntry {
            tick,
            probe: probe.clone(),
            rows: HashMap::new(),
            bytes: 0,
        });
        entry.tick = tick;
        entry.probe = probe;
        for (k, v) in fresh {
            let cost = Self::row_cost(v.len());
            if let Some(prev) = entry.rows.get(&k) {
                let old_cost = Self::row_cost(prev.len());
                if self.total_bytes.saturating_sub(old_cost).saturating_add(cost) > COLD_ROW_CACHE_MAX_BYTES {
                    continue;
                }
                entry.rows.insert(k, v);
                entry.bytes = entry.bytes.saturating_sub(old_cost).saturating_add(cost);
                self.total_bytes = self.total_bytes.saturating_sub(old_cost).saturating_add(cost);
            } else {
                if self.total_bytes.saturating_add(cost) > COLD_ROW_CACHE_MAX_BYTES {
                    continue;
                }
                entry.rows.insert(k, v);
                entry.bytes = entry.bytes.saturating_add(cost);
                self.total_bytes = self.total_bytes.saturating_add(cost);
            }
        }
    }
}

static COLD_ROW_CACHE: OnceLock<Mutex<ColdRowCache>> = OnceLock::new();

fn cold_row_cache() -> &'static Mutex<ColdRowCache> {
    COLD_ROW_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![cold_row_cache_census()]));
        Mutex::new(ColdRowCache::default())
    })
}

fn cold_row_cache_census() -> fleetd_infra::heap::Reading {
    fleetd_infra::heap::Reading::new(
        "tasks.cold_rows",
        "union.rs:COLD_ROW_CACHE",
        "COLD_ROW_CACHE_MAX_FILES (32) / COLD_ROW_CACHE_MAX_BYTES (96 MiB)",
    )
    .bound(COLD_ROW_CACHE_MAX_FILES)
    .bound_bytes(COLD_ROW_CACHE_MAX_BYTES as u64)
    .read(cold_row_cache(), |r, held| {
        let rows: usize = held.files.values().map(|e| e.rows.len()).sum();
        r.entries(rows).bytes(held.total_bytes as u64)
    })
}

fn decode_cold_row(path: &Path, loc: ColdLoc, expected_id: &str, raw: &[u8]) -> Result<Row, String> {
    let row: Row = fleetd_infra::json::decode(raw)
        .map_err(|e| format!("cold row {expected_id} in {} at {}+{} does not decode: {e}", path.display(), loc.offset, loc.len))?;
    if row_id(&row).as_deref() != Some(expected_id) {
        return Err(format!("cold row {expected_id} moved in {} at {}+{}", path.display(), loc.offset, loc.len));
    }
    Ok(row)
}

/// Rehydrate one cold-slimmed row from its exact ledger byte slice and verify its id still matches.
pub(crate) fn read_cold_row(path: &Path, loc: ColdLoc, expected_id: &str) -> Result<Row, String> {
    let mut rows = read_cold_rows_from_file(path, &[(0, loc, expected_id)])?;
    Ok(rows.pop().expect("single cold loc returns one row").1)
}

/// Rehydrate a batch of cold-slimmed rows from one ledger file, reusing append-verified cached slices
/// (`COLD_ROW_CACHE`) so settled or append-only `task.list --all --json` calls avoid re-reading 15 MiB.
pub(crate) fn read_cold_rows_from_file(path: &Path, locs: &[(usize, ColdLoc, &str)]) -> Result<Vec<(usize, Row)>, String> {
    use std::io::{Read, Seek, SeekFrom};
    if locs.is_empty() {
        return Ok(Vec::new());
    }
    // Fast settled path: 0 file opens and 0 read bytes when file stamp is settled and all locs are cached.
    if let Some(stamp) = FileStamp::of_file(path).filter(FileStamp::settled) {
        let cached: Option<Vec<ColdHit<'_>>> = {
            let mut guard = cold_row_cache().lock().unwrap_or_else(|e| e.into_inner());
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            guard.files.get_mut(path).and_then(|entry| {
                if entry.probe.stamp != stamp {
                    return None;
                }
                entry.tick = tick;
                let mut hits = Vec::with_capacity(locs.len());
                for &(idx, loc, expected_id) in locs {
                    let raw = entry.rows.get(&(loc.offset, loc.len))?;
                    hits.push((idx, loc, expected_id, Arc::clone(raw)));
                }
                Some(hits)
            })
        };
        if let Some(hits) = cached {
            let mut out = Vec::with_capacity(hits.len());
            for (idx, loc, expected_id, raw) in hits {
                out.push((idx, decode_cold_row(path, loc, expected_id, &raw)?));
            }
            return Ok(out);
        }
    }

    let mut ordered: Vec<(usize, ColdLoc, &str)> = locs.to_vec();
    ordered.sort_by_key(|&(_, loc, _)| loc.offset);
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| format!("cold rows unreadable in {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cold rows unreadable in {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("cold rows unreadable in {}: not a regular file", path.display()));
    }
    let post_stamp = FileStamp::from_meta(&meta);

    let cached_probe = cold_row_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .files
        .get(path)
        .map(|e| e.probe.clone());
    let prefix_ok = cached_probe
        .as_ref()
        .is_some_and(|probe| probe.prefix_matches(&mut file, post_stamp));

    let mut raw_hits: Vec<ColdHit<'_>> = Vec::with_capacity(ordered.len());
    let mut missing: Vec<(usize, ColdLoc, &str)> = Vec::new();
    if prefix_ok {
        let mut guard = cold_row_cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        if let Some(entry) = guard.files.get_mut(path) {
            entry.tick = tick;
            let safe_end = entry.probe.read_to;
            for &(idx, loc, expected_id) in &ordered {
                let end = loc.offset.saturating_add(u64::from(loc.len));
                if end <= safe_end {
                    if let Some(raw) = entry.rows.get(&(loc.offset, loc.len)) {
                        raw_hits.push((idx, loc, expected_id, Arc::clone(raw)));
                        continue;
                    }
                }
                missing.push((idx, loc, expected_id));
            }
        } else {
            missing = ordered;
        }
    } else {
        missing = ordered;
    }

    let mut freshly_read: Vec<ColdSlice> = Vec::with_capacity(missing.len());
    for (idx, loc, expected_id) in missing {
        let why = |e: std::io::Error| format!("cold row {expected_id} unreadable in {} at {}+{}: {e}", path.display(), loc.offset, loc.len);
        file.seek(SeekFrom::Start(loc.offset)).map_err(why)?;
        let mut buf = vec![0u8; loc.len as usize];
        file.read_exact(&mut buf).map_err(why)?;
        let raw: Arc<[u8]> = Arc::from(buf);
        freshly_read.push(((loc.offset, loc.len), Arc::clone(&raw)));
        raw_hits.push((idx, loc, expected_id, raw));
    }

    let needs_cache_update = !prefix_ok
        || !freshly_read.is_empty()
        || cached_probe.as_ref().is_none_or(|p| p.stamp != post_stamp);
    if needs_cache_update && post_stamp.len > 0 {
        let end_stamp = file.metadata().ok().map(|m| FileStamp::from_meta(&m));
        let end_ok = end_stamp.is_some_and(|s| {
            s == post_stamp
                || (s.dev == post_stamp.dev && s.ino == post_stamp.ino && s.len > post_stamp.len)
        });
        if let (true, Some(end_s)) = (end_ok, end_stamp) {
            let still_valid = !prefix_ok
                || cached_probe.as_ref().is_none_or(|p| p.prefix_matches(&mut file, end_s));
            if still_valid {
                if let Ok(probe) = AppendProbe::capture(&mut file, end_s, post_stamp.len) {
                    cold_row_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .put_or_merge(path.to_path_buf(), probe, freshly_read, !prefix_ok);
                }
            } else {
                cold_row_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(path);
            }
        } else if !prefix_ok {
            cold_row_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        }
    } else if !prefix_ok {
        cold_row_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(path);
    }

    let mut out = Vec::with_capacity(raw_hits.len());
    for (idx, loc, expected_id, raw) in raw_hits {
        out.push((idx, decode_cold_row(path, loc, expected_id, &raw)?));
    }
    Ok(out)
}

/// The published union: the latest row of every id, each migrated id's current one, and each own-ledger row's project.
#[derive(Debug, Default)]
pub struct Rows {
    pub rows: BTreeMap<String, Arc<Row>>,
    pub aliases: BTreeMap<String, String>,
    pub homes: BTreeMap<String, String>,
    pub routes: BTreeMap<String, Route>,
    /// On-disk `(ledger_path, offset, len)` for cold-slimmed closed rows; empty for open or un-slimmed rows.
    pub cold: HashMap<String, (Arc<PathBuf>, ColdLoc)>,
    /// Whether the fab home holds a task fold on disk (route index or fleet ledger open).
    pub bound: bool,
}

impl Rows {
    pub fn resolve<'a>(&'a self, id: &'a str) -> &'a str { self.aliases.get(id).map_or(id, String::as_str) }

    pub fn get(&self, id: &str) -> Option<&Row> { self.rows.get(self.resolve(id)).map(|r| &**r) }

    /// The complete row `id` names, rehydrating a cold-slimmed closed row from its ledger line on demand.
    pub fn full(&self, id: &str) -> Result<Option<Row>, String> {
        let key = self.resolve(id);
        let Some(slim) = self.rows.get(key) else { return Ok(None); };
        if let Some((path, loc)) = self.cold.get(key) {
            let full = read_cold_row(path, *loc, key)?;
            let row = if self.aliases.is_empty() { full } else { (*relinked(&Arc::new(full), &self.aliases)).clone() };
            return Ok(Some(row));
        }
        Ok(Some((**slim).clone()))
    }

    /// Rehydrate a batch of rows, opening each backing ledger file once in offset order.
    pub(crate) fn full_batch(&self, ids: &[&str]) -> Result<Vec<Option<Row>>, String> {
        let mut out: Vec<Option<Row>> = vec![None; ids.len()];
        let mut by_file: BTreeMap<&Path, Vec<(usize, ColdLoc, &str)>> = BTreeMap::new();
        for (idx, &id) in ids.iter().enumerate() {
            let key = self.resolve(id);
            let Some(slim) = self.rows.get(key) else { continue };
            if let Some((path, loc)) = self.cold.get(key) {
                by_file.entry(path.as_path()).or_default().push((idx, *loc, key));
            } else {
                out[idx] = Some((**slim).clone());
            }
        }
        for (path, locs) in by_file {
            for (idx, full) in read_cold_rows_from_file(path, &locs)? {
                let row = if self.aliases.is_empty() { full } else { (*relinked(&Arc::new(full), &self.aliases)).clone() };
                out[idx] = Some(row);
            }
        }
        Ok(out)
    }

    /// On-disk cold-row location for `id`, if slimmed (for `map_index` cold indexing without holding closed prose in RAM).
    pub fn cold_loc(&self, id: &str) -> Option<(Arc<PathBuf>, u64, u32)> {
        let key = self.resolve(id);
        self.cold.get(key).map(|(path, loc)| (Arc::clone(path), loc.offset, loc.len))
    }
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
    pub bytes_read: u64,
    pub prefix_bytes: u64,
    /// The members a start took up where they stood, their ledgers not read again.
    pub stood: u64,
    /// What reading those whole took, when they last were.
    pub whole_ms: u64,
}

type Ident = (u64, u64, u64, i64, i64, i64, i64, u32, u64);

fn ident(m: &std::fs::Metadata) -> Ident {
    (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.mode(), m.nlink())
}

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

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Generation {
    pub key: Vec<i64>,
    pub offset: u64,
    pub lines: u64,
    pub digest: String,
    pub observation: String,
    pub rows: BTreeMap<String, Arc<Row>>,
    /// Cold-row byte slices for ended rows slimmed in `rows`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cold: BTreeMap<String, ColdLoc>,
    /// The digest of the program text that folded the rows ([`member_code`]): another program folds them itself.
    #[serde(default)]
    pub code: String,
    /// Where the fold stands in its ledger, for a start that need not read it again.
    #[serde(default)]
    pub stand: Option<Stand>,
}

/// The digest of the text that makes a member's rows. A reader of a row it does not name shows at the next [`Proof`].
fn member_code() -> &'static str {
    static CODE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        fleetd_infra::crypto::digest_of_each([include_str!("union.rs"), include_str!("../../fleetd-infra/src/json.rs")])
    });
    &CODE
}

struct PendingEntry {
    project: Option<String>,
    path: String,
    cursor_path: Option<String>,
    generation: Generation,
}

/// One checkpointed member as the payload carries it: which ledger, its generation, its rows.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct MemberEntry {
    project: Option<String>,
    path: String,
    generation: Generation,
}

/// One ledger to read and fold whole again beside its reader: where it is, and how far and over which bytes that reader stood.
/// The fold is what finds one another program made: no list of the texts a fold rests on is ever whole.
pub(crate) struct Proof {
    pub path: PathBuf,
    pub offset: u64,
    pub digest: String,
    pub key: (u64, u64),
}

impl Proof {
    pub(crate) fn of(ledger: &Ledger, limit: std::time::Duration) -> Option<Proof> {
        let key = ledger.key().filter(|_| ledger.whole().is_some_and(|w| !w.within(limit)))?;
        Some(Proof { path: ledger.path().to_path_buf(), offset: ledger.offset(), digest: ledger.digest_hex(), key })
    }

    /// Both reads, with no lock held: the ledger against its chain, then its rows into `take`. None: it is to be let go, and
    /// why. `Err` is a file that moved meanwhile, for the next round to ask again.
    pub(crate) fn again(&self, bounds: Bounds, take: impl FnMut(Option<Row>, u64, usize)) -> Result<Option<(Whole, Sha256Running)>, String> {
        let Some(whole) = Ledger::prove_again(&self.path, bounds, self.offset, &self.digest, self.key).map_err(|f| fault(&self.path, f))? else {
            self.say("does not prove the bytes that were read from it");
            return Ok(None);
        };
        let mut run = Sha256Running::new();
        Ledger::each_row(&self.path, 0, self.offset, &mut run, take).map_err(|f| fault(&self.path, f))?;
        if run.hexdigest() != self.digest { return Err(format!("{} moved while it was folded", self.path.display())); }
        Ok(Some((whole, run)))
    }

    /// Whether `ledger` still reads this file, with the rows it took since in `take` too: then the two folds must be one.
    pub(crate) fn caught_up(&self, ledger: &Ledger, run: &mut Sha256Running, take: impl FnMut(Option<Row>, u64, usize)) -> bool {
        ledger.key() == Some(self.key)
            && Ledger::each_row(&self.path, self.offset, ledger.offset(), run, take).is_ok()
            && run.hexdigest() == ledger.digest_hex()
    }

    pub(crate) fn say(&self, why: &str) {
        eprintln!("fleetd: {} {why}; it is read whole again", self.path.display());
    }
}

/// What the folds of a ledger that another program's kept fold differs from are told by.
pub(crate) const OTHER_FOLD: &str = "folds to other rows than the fold that was kept of it";

/// What [`Union::save_checkpoint`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    /// The checkpoint was written; the count is the bytes.
    Written(usize),
    Unchanged,
    NotFolded,
}

/// One member ledger's fold: the latest row of each id, read on from where the last read stopped.
struct Member {
    path: PathBuf,
    ledger: Option<Ledger>,
    rows: HashMap<String, Arc<Row>>,
    cold: HashMap<String, ColdLoc>,
    lines: u64,
    seen: Option<Ident>,
    observation: String,
    pending: Option<Generation>,
}

/// The one fold of a member's row: the latest of its id. Ended rows with prose beyond `CLOSED_HOT_FIELDS` keep only
/// their hot header fields in RAM and record `(offset, size)` in `cold` for on-demand rehydration. False for no id.
fn fold_row(
    rows: &mut HashMap<String, Arc<Row>>,
    cold: &mut HashMap<String, ColdLoc>,
    row: Row,
    offset: u64,
    size: usize,
) -> bool {
    let Some(id) = row_id(&row) else { return false };
    let cold_len = if is_ended_row(&row) && size > 0 && row.keys().any(|k| !CLOSED_HOT_FIELDS.contains(&k.as_str())) {
        u32::try_from(size).ok()
    } else {
        None
    };
    if let Some(len) = cold_len {
        let mut slim = Row::new();
        for (k, v) in row {
            if CLOSED_HOT_FIELDS.contains(&k.as_str()) {
                slim.insert(k, v);
            }
        }
        rows.insert(id.clone(), Arc::new(slim));
        cold.insert(id, ColdLoc { offset, len });
    } else {
        cold.remove(&id);
        rows.insert(id, Arc::new(row));
    }
    true
}

impl Member {
    fn new(path: PathBuf) -> Member {
        Member {
            path, ledger: None, rows: HashMap::new(), cold: HashMap::new(),
            lines: 0, seen: None, observation: "initial".into(), pending: None,
        }
    }

    fn forget(&mut self) -> bool {
        let had = self.ledger.is_some() || !self.rows.is_empty();
        (self.ledger, self.lines, self.seen, self.pending, self.rows, self.cold) =
            (None, 0, None, None, HashMap::new(), HashMap::new());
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
        let (mut changed, mut how) = (false, "initial");
        loop {
            let opened = self.ledger.is_none();
            if opened {
                let pending = self.pending.take();
                let had = self.forget();
                changed |= had;
                let diagnosed = matches!(how, "rewritten" | "rotated" | "truncated");
                let ledger = if let Some(g) = pending {
                    let stood = g.stand.filter(|_| g.code == member_code())
                        .and_then(|stand| Ledger::open_standing(path.clone(), bounds, stand).ok())
                        .filter(|l| l.offset() == g.offset && l.digest_hex() == g.digest);
                    let stands = stood.is_some();
                    let (ledger, resumed) = if let Some(ledger) = stood {
                        (ledger, true)
                    } else if g.key.len() >= 2 && g.code == member_code() {
                        Ledger::open_resuming(path.clone(), bounds, g.offset, &g.digest, g.key[0] as u64, g.key[1] as u64)
                            .map_err(|f| fault(&path, f))?
                    } else {
                        (Ledger::open(path.clone(), bounds).map_err(|f| fault(&path, f))?, false)
                    };
                    stats.bytes_read += ledger.verified_bytes();
                    if resumed {
                        if stands {
                            stats.stood += 1;
                            stats.whole_ms += ledger.whole().map_or(0, |w| (w.took_s * 1e3) as u64);
                        } else {
                            stats.prefix_bytes += g.offset;
                        }
                        (self.rows, self.cold, self.lines) =
                            (g.rows.into_iter().collect(), g.cold.into_iter().collect(), g.lines);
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
            for (i, ((row, size), offset)) in tail.rows.into_iter().zip(tail.sizes).zip(tail.offsets).enumerate() {
                if blanks.peek().is_some_and(|b| **b == i) {
                    return Err(format!("corrupt ledger line {} is not valid UTF-8 JSON", self.lines + 1));
                }
                self.lines += 1;
                let line = self.lines;
                if size >= bounds.max_row_bytes { return Err(format!("corrupt ledger line {line} exceeds {} bytes", bounds.max_row_bytes)); }
                let row = row.ok_or_else(|| format!("corrupt ledger line {line} is not valid UTF-8 JSON"))?;
                if !fold_row(&mut self.rows, &mut self.cold, row, offset, size) {
                    return Err(format!("corrupt ledger line {line} is not an object with a non-empty id"));
                }
                stats.rows_folded += 1;
                changed = true;
            }
            if blanks.next().is_some() { return Err(format!("corrupt ledger line {} is not valid UTF-8 JSON", self.lines + 1)); }
            break;
        }
        (self.seen, self.observation) = (Some(seen), how.to_owned());
        Ok(changed)
    }

    fn generation(&mut self) -> Option<Generation> {
        let ledger = self.ledger.as_mut()?;
        Some(Generation {
            code: member_code().into(), stand: ledger.stand(), key: ident_vec(&self.seen?), offset: ledger.offset(), lines: self.lines, digest: ledger.digest_hex(),
            observation: self.observation.clone(),
            rows: self.rows.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect(),
            cold: self.cold.iter().map(|(k, v)| (k.clone(), *v)).collect(),
        })
    }

    fn cursor(&self) -> Option<Cursor> {
        let ledger = self.ledger.as_ref()?;
        Some(Cursor { path: self.path.to_string_lossy().into_owned(), identity: ident_vec(&self.seen?), offset: ledger.offset(), sha256: Some(ledger.digest_hex()) })
    }
}

fn member_checkpoint(project: Option<&str>, m: &mut Member, cursors: &mut Vec<Cursor>, entries: &mut Vec<MemberEntry>) {
    if let (Some(c), Some(g)) = (m.cursor(), m.generation()) {
        cursors.push(c);
        entries.push(MemberEntry { project: project.map(str::to_owned), path: m.path.to_string_lossy().into_owned(), generation: g });
    }
}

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

fn mark(path: &Path) -> Option<(u64, u64, u64)> {
    let m = std::fs::symlink_metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.len()))
}

fn still_written(path: &Path, written: Option<(u64, u64, u64)>) -> bool { written.is_some_and(|w| mark(path) == Some(w)) }

fn fault(path: &Path, f: Fault) -> String {
    match f {
        Fault::NotPrivate => format!("ledger is not an owned private regular file: {}", path.display()),
        Fault::Read(why) => format!("ledger unreadable: {}: {why}", path.display()),
        other => format!("ledger unreadable: {}: {other:?}", path.display()),
    }
}

fn bound(home: &Path, path: &Path) -> Result<PathBuf, String> {
    let outside = || format!("canonical source is outside the explicit state root: {}", path.display());
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) || !path.starts_with(home) { return Err(outside()); }
    if let (Ok(real), Ok(root)) = (std::fs::canonicalize(path), std::fs::canonicalize(home)) {
        if !real.starts_with(root) { return Err(outside()); }
    }
    Ok(path.to_path_buf())
}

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

pub fn union(
    fleet: &HashMap<String, Arc<Row>>,
    projects: &BTreeMap<String, &HashMap<String, Arc<Row>>>,
    routes: &BTreeMap<String, Route>,
) -> Result<Rows, String> {
    let empty_cold = HashMap::new();
    let empty_path = Arc::new(PathBuf::new());
    let empty_proj: BTreeMap<String, (Arc<PathBuf>, &HashMap<String, ColdLoc>)> = BTreeMap::new();
    union_with_cold(fleet, &empty_path, &empty_cold, projects, &empty_proj, routes)
}

fn union_with_cold(
    fleet: &HashMap<String, Arc<Row>>,
    fleet_path: &Arc<PathBuf>,
    fleet_cold: &HashMap<String, ColdLoc>,
    projects: &BTreeMap<String, &HashMap<String, Arc<Row>>>,
    projects_cold: &BTreeMap<String, (Arc<PathBuf>, &HashMap<String, ColdLoc>)>,
    routes: &BTreeMap<String, Route>,
) -> Result<Rows, String> {
    let (mut latest, mut latest_cold, mut homes, mut aliases) =
        (BTreeMap::new(), HashMap::<String, (Arc<PathBuf>, ColdLoc)>::new(), BTreeMap::new(), BTreeMap::new());
    for (project, rows) in projects {
        let mut ids: Vec<&String> = rows.keys().collect();
        ids.sort();
        let proj_cold = projects_cold.get(project);
        for rid in ids {
            if let Some(first) = homes.get(rid) { return Err(format!("{rid} is in both {first}'s and {project}'s own ledgers")); }
            latest.insert(rid.clone(), &rows[rid]);
            if let Some((path, cmap)) = proj_cold {
                if let Some(&loc) = cmap.get(rid) {
                    latest_cold.insert(rid.clone(), (Arc::clone(path), loc));
                }
            }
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
    let mut out_cold = HashMap::new();
    let mut ids: Vec<&String> = fleet.keys().collect();
    ids.sort();
    for old in ids {
        let target = aliases.get(old).unwrap_or(old);
        if let Some(row) = latest.remove(target) {
            out.insert(target.clone(), Arc::clone(row));
            if let Some(c) = latest_cold.remove(target) {
                out_cold.insert(target.clone(), c);
            }
        } else if aliases.contains_key(old) {
            return Err(format!("{old} was migrated to {target}, which its project's own ledger does not hold"));
        } else {
            out.insert(old.clone(), Arc::clone(&fleet[old]));
            if let Some(&loc) = fleet_cold.get(old) {
                out_cold.insert(old.clone(), (Arc::clone(fleet_path), loc));
            }
        }
    }
    for (k, v) in latest {
        out.insert(k.clone(), Arc::clone(v));
        if let Some(c) = latest_cold.remove(&k) {
            out_cold.insert(k, c);
        }
    }
    if !aliases.is_empty() { out = out.into_iter().map(|(k, row)| (k, relinked(&row, &aliases))).collect(); }
    Ok(Rows { rows: out, aliases, homes, routes: routes.clone(), cold: out_cold, bound: false })
}

pub fn task_row(record: &Row) -> Row {
    task_row_of(record, revision(record))
}

fn revision(record: &Row) -> String {
    let text = fleetd_infra::json::encode_compact_sorted(&Value::Object(record.clone())).unwrap_or_default();
    fleetd_infra::crypto::sha256_hex(text.as_bytes())
}

fn task_row_of(record: &Row, revision: String) -> Row {
    let mut row = record.clone();
    row.insert("last_updated".into(), record.get("ts").cloned().unwrap_or(Value::Null));
    row.insert("native_revision".into(), Value::String(revision));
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
pub fn current(rows: &Rows, native: &HashMap<&str, &Row>) -> View {
    let mut merged = BTreeMap::new();
    for (key, row) in &rows.rows {
        // A copy the native record's close does not win over stands ([`legacy::pick`]), unless continued elsewhere.
        let own = native.get(key.as_str()).copied();
        if own.is_some() && !row.get(CONTINUED_AS).is_some_and(truthy) && legacy::pick(own, Some(row)) == legacy::Home::Legacy {
            merged.insert(key.clone(), Arc::clone(row));
            continue;
        }
        let onward = row.get(CONTINUED_AS).and_then(Value::as_str);
        let (successor, link) = match native.get(key.as_str()) {
            Some(n) => (Some(n), key.as_str()),
            None => (onward.and_then(|c| native.get(c)), onward.unwrap_or(key)),
        };
        if let Some(successor) = successor.filter(|n| n.get("state").is_some_and(|v| !v.is_null())) {
            let mut laid = rows.cold.get(key)
                .and_then(|(path, loc)| read_cold_row(path, *loc, key).ok())
                .unwrap_or_else(|| (**row).clone());
            laid.extend(task_row(successor));
            merged.insert(rows.resolve(link).to_owned(), Arc::new(laid));
        } else if row.get("state").is_some_and(|v| !v.is_null()) || !row.get(CONTINUED_AS).is_some_and(truthy) {
            merged.insert(key.clone(), Arc::clone(row));
        }
    }
    merged
}

/// The merged task view including native-only records: starts from [`current`] (each union row overlaid by its native
/// successor, same id or `continued_as`, dropping continued-elsewhere rows with no native successor) and adds every
/// remaining native record with a non-null `state` whose resolved id is not already in the view.
/// The rows of the native record alone as a view holds them, by their own id: every write of the record builds the view
/// anew, and a row whose `native_revision` is as it was is the same allocation in the old view and the new.
pub type NativeRows = HashMap<String, Arc<Row>>;

pub fn current_with_native(rows: &Rows, native: &HashMap<&str, &Row>, held: &mut NativeRows) -> View {
    let mut merged = current(rows, native);
    let mut extras: Vec<(&str, &str, &Row)> = native
        .iter()
        .filter_map(|(&id, &record)| {
            if id.is_empty() || !record.get("state").is_some_and(|v| !v.is_null()) {
                return None;
            }
            let resolved = rows.resolve(id);
            (!merged.contains_key(resolved)).then_some((resolved, id, record))
        })
        .collect();
    // Canonical ids (id == resolved) win over aliases; tie-break by id for deterministic order.
    extras.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| (a.1 != a.0).cmp(&(b.1 != b.0))).then_with(|| a.1.cmp(b.1)));
    let mut before = std::mem::take(held);
    for (resolved, id, record) in extras {
        let std::collections::btree_map::Entry::Vacant(place) = merged.entry(resolved.to_owned()) else { continue };
        let revision = revision(record);
        let row = before.remove(id).filter(|row| s(row, "native_revision") == revision).unwrap_or_else(|| {
            let mut row = task_row_of(record, revision);
            by_what_it_is_about(&mut row);
            Arc::new(row)
        });
        held.insert(id.to_owned(), Arc::clone(&row));
        place.insert(row);
    }
    for row in merged.values_mut() {
        if s(row, "project").is_empty() && !s(row, "about").is_empty() {
            by_what_it_is_about(Arc::make_mut(row));
        }
    }
    merged
}

fn by_what_it_is_about(row: &mut Row) {
    let about = s(row, "about").to_owned();
    if s(row, "project").is_empty() && !about.is_empty() {
        row.insert("project".into(), Value::String(about));
    }
}

/// The resident's union reader: the members, the route index and the published union, each kept across reads.
#[derive(Default)]
pub struct Union {
    paths: Option<Paths>,
    routes: RouteIndex,
    fleet: Option<Member>,
    projects: BTreeMap<String, Member>,
    published: Option<Arc<Rows>>,
    /// The merged view, kept against the union it was laid over, the native record's generation, and whether
    /// native-only rows were included.
    merged: Option<(Arc<Rows>, u64, bool, Arc<View>)>,
    native_rows: NativeRows,
    pending: Vec<PendingEntry>,
    checkpointed: Option<Checkpointed>,
    /// [`Union::read_kept`]'s resume, tried once before the first read: how many entries it installed, or why none.
    resumed: Option<Result<usize, String>>,
    /// [`Union::take_up_again`] is done: once a process, at its first save, which need not be its first reader's.
    taken_up: bool,
    saved_at: Option<std::time::Instant>,
    /// What the saves said (crate::warmup): a failure once per change, the first round once.
    latch: crate::warmup::SaveLatch,
    pub stats: Stats,
}

type Checkpointed = (PathBuf, Vec<Cursor>, Option<(u64, u64, u64)>, Vec<Option<u64>>);

fn proofs(entries: &[MemberEntry]) -> Vec<Option<u64>> {
    entries.iter().map(|e| e.generation.stand.as_ref().map(|s| s.whole().at)).collect()
}

impl Union {
    pub fn ledgers(&self) -> usize {
        usize::from(self.fleet.is_some()) + self.projects.len()
    }

    pub fn unread(&self) -> bool {
        self.fleet.is_none() && self.projects.is_empty() && self.published.is_none()
    }

    /// The union now. Err is UNKNOWN, naming why; never an empty union in its place.
    pub fn read(&mut self, paths: &Paths, bounds: Bounds) -> Result<Arc<Rows>, String> {
        if self.paths.as_ref() != Some(paths) {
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
            let saved = self.save_said(&ckpt, st, paths);
            if let Some(line) = self.latch.round_done() { eprintln!("{line}"); }
            if saved && !self.taken_up && self.stats.rows_folded > HOLES_ROWS {
                drop(rows);
                return self.take_up_again(&ckpt, st, paths);
            }
        }
        Ok(rows)
    }

    /// This fold, let go and taken up from the checkpoint it was just written to. Folding row after row leaves the few
    /// that stay strewn among the holes of the many that went, and no purge gives those pages back: 85,421 rows for
    /// 11,641 kept 188 MiB, and 20 after this, in 0.7 s. A checkpoint that does not read folds whole once more, as any
    /// start.
    fn take_up_again(&mut self, ckpt: &Path, st: &Settings, paths: &Paths) -> Result<Arc<Rows>, String> {
        let mut old = std::mem::take(self);
        let (resumed, saved_at, latch, stats) = (old.resumed.take(), old.saved_at, std::mem::take(&mut old.latch), old.stats);
        drop(old);
        fleetd_infra::alloc::trim();
        let took = self.load_checkpoint(ckpt).and_then(|_| self.read(paths, st.ledger));
        // What this start did stays what it says: it folded whole.
        (self.resumed, self.saved_at, self.latch, self.stats, self.taken_up) = (resumed, saved_at, latch, stats, true);
        took.or_else(|_| self.read(paths, st.ledger))
    }

    pub fn save_at_stop(&mut self, root: &Path, st: &Settings, paths: &Paths) {
        if self.resumed.is_some() {
            self.save_said(&checkpoint_path(root, paths), st, paths);
        }
    }

    /// One save of the one checkpoint, its failure said once per change (crate::warmup::SaveLatch).
    /// True when it wrote one.
    fn save_said(&mut self, ckpt: &Path, st: &Settings, paths: &Paths) -> bool {
        use crate::warmup::Saved;
        let got = self.save_checkpoint(ckpt, paths, st.ledger, st.union_checkpoint_tail_bytes).map(|out| match out {
            SaveOutcome::Written(n) => Saved::Bytes(n),
            SaveOutcome::Unchanged => Saved::Word("unchanged".into()),
            SaveOutcome::NotFolded => Saved::Word("not folded".into()),
        });
        let written = matches!(got, Ok(Saved::Bytes(_)));
        if let Some(line) = self.latch.record("tasks", got) { eprintln!("{line}"); }
        written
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
        let fleet = self.fleet.as_ref().expect("read above");
        let fleet_path = Arc::new(fleet.path.clone());
        let folds = self.projects.iter().map(|(p, m)| (p.clone(), &m.rows)).collect();
        let folds_cold = self.projects.iter().map(|(p, m)| (p.clone(), (Arc::new(m.path.clone()), &m.cold))).collect();
        let mut rows = union_with_cold(&fleet.rows, &fleet_path, &fleet.cold, &folds, &folds_cold, &self.routes.routes)?;
        rows.bound = bound;
        let rows = Arc::new(rows);
        self.stats.unions_built += 1;
        self.published = Some(Arc::clone(&rows));
        Ok(rows)
    }

    pub fn amend(
        &mut self, paths: &Paths, bounds: Bounds, ledger: &Path, id: &str,
        change: impl FnOnce(&Row) -> Result<Option<Row>, String>,
    ) -> Result<bool, String> {
        let absent = || format!("{id} is not in {}", ledger.display());
        self.read(paths, bounds)?;
        let _held = self.member(ledger).and_then(|m| m.ledger.as_ref()).ok_or_else(absent)?
            .lock().map_err(|f| match f {
                Fault::Busy => format!("{} is locked by another writer", ledger.display()),
                other => fault(ledger, other),
            })?;
        self.read(paths, bounds)?;
        let member = self.member(ledger).ok_or_else(absent)?;
        let prev_rehydrated;
        let prev = match member.cold.get(id).copied() {
            Some(loc) => {
                prev_rehydrated = read_cold_row(&member.path, loc, id)?;
                &prev_rehydrated
            }
            None => member.rows.get(id).ok_or_else(absent)?.as_ref(),
        };
        let Some(row) = change(prev)? else { return Ok(false) };
        member.ledger.as_mut().ok_or_else(absent)?.append(&row).map_err(|f| match f {
            Fault::TooBig(cap) => format!("{id} would not append to {} (over {cap} bytes, tasks.archive_trigger_pct, or a short write)", ledger.display()),
            other => fault(ledger, other),
        })?;
        Ok(true)
    }

    fn take_pending(pending: &mut Vec<PendingEntry>, project: Option<&str>, path: &Path) -> Option<Generation> {
        let at = pending.iter().position(|e| {
            e.project.as_deref() == project && Path::new(e.path.as_str()) == path
                && e.cursor_path.as_deref().is_none_or(|cp| Path::new(cp) == path)
        })?;
        Some(pending.remove(at).generation)
    }

    pub fn load_checkpoint(&mut self, path: &Path) -> Result<usize, String> {
        let cp = checkpoint::load(path)?;
        let entries: Vec<MemberEntry> = serde_json::from_slice(&cp.payload)
            .map_err(|e| format!("the checkpoint holds another state shape: {e}"))?;
        if self.fleet.is_some() || !self.projects.is_empty() || self.published.is_some() { return Ok(0); }
        let count = entries.len();
        // The checkpoint resumed is the one on disk, so a save inside its tail writes nothing.
        self.checkpointed = Some((path.to_path_buf(), cp.cursors.clone(), mark(path), proofs(&entries)));
        self.pending = entries.into_iter().enumerate().map(|(i, e)| PendingEntry {
            cursor_path: cp.cursors.get(i).map(|c| c.path.clone()), project: e.project, path: e.path, generation: e.generation,
        }).collect();
        Ok(count)
    }

    pub fn save_checkpoint(&mut self, checkpoint: &Path, paths: &Paths, bounds: Bounds, tail_bytes: u64) -> Result<SaveOutcome, String> {
        self.read(paths, bounds)?;
        let (mut cursors, mut entries) = (Vec::new(), Vec::new());
        if let Some(m) = &mut self.fleet { member_checkpoint(None, m, &mut cursors, &mut entries); }
        for (project, m) in &mut self.projects { member_checkpoint(Some(project), m, &mut cursors, &mut entries); }
        if cursors.is_empty() { return Ok(SaveOutcome::NotFolded); }
        if self.checkpointed.as_ref().is_some_and(|(p, held, written, proved)| {
            p == checkpoint && still_written(checkpoint, *written) && within_tail(held, &cursors, tail_bytes) && *proved == proofs(&entries)
        }) {
            return Ok(SaveOutcome::Unchanged);
        }
        let payload = serde_json::to_vec(&entries).map_err(|e| format!("the checkpoint payload does not encode: {e}"))?;
        let written = checkpoint::save(checkpoint, "fleetd-tasks", &cursors, &payload)?;
        self.checkpointed = Some((checkpoint.to_path_buf(), cursors, mark(checkpoint), proofs(&entries)));
        Ok(SaveOutcome::Written(written))
    }

    /// The members whose last whole read is `limit` old: what [`Ledger::prove_again`] asks of each.
    pub(crate) fn aged(&self, limit: std::time::Duration) -> Vec<Proof> {
        self.fleet.iter().chain(self.projects.values()).filter_map(|m| Proof::of(m.ledger.as_ref()?, limit)).collect()
    }

    /// Read and fold one of them whole again with no lock held, then judge the member by it under `union`: its proof is new,
    /// or, for one that does not prove or folds to other rows, it is let go with every view made of it. -> whether it was.
    pub(crate) fn prove(union: &std::sync::Mutex<Union>, proof: &Proof, bounds: Bounds) -> Result<bool, String> {
        let (mut rows, mut cold) = (HashMap::new(), HashMap::new());
        let mut take = |row: Option<Row>, offset, size| { row.map(|row| fold_row(&mut rows, &mut cold, row, offset, size)); };
        let again = proof.again(bounds, &mut take)?;
        let mut held = union.lock().unwrap_or_else(|e| e.into_inner());
        let Some(member) = held.member(&proof.path) else { return Ok(false) };
        let Some(ledger) = member.ledger.as_mut().filter(|l| l.key() == Some(proof.key)) else { return Ok(false) };
        if let Some((whole, mut run)) = again {
            if !proof.caught_up(ledger, &mut run, &mut take) { return Ok(false); }
            if rows == member.rows && cold == member.cold {
                ledger.proved_again(proof.key, whole);
                return Ok(false);
            }
            proof.say(OTHER_FOLD);
        }
        member.forget();
        held.let_views_go();
        Ok(true)
    }

    /// Every view made of a fold that was let go goes with it.
    pub(crate) fn let_views_go(&mut self) {
        (self.published, self.merged) = (None, None);
    }

    /// The member reading `ledger`: the fleet ledger or a routed project's own.
    fn member(&mut self, ledger: &Path) -> Option<&mut Member> {
        self.fleet.as_mut().filter(|m| m.path == ledger).or_else(|| self.projects.values_mut().find(|m| m.path == ledger))
    }

    pub fn current(&mut self, rows: &Arc<Rows>, record: &Record) -> Arc<View> {
        self.current_view(rows, record, false)
    }

    /// The union with native overlays AND native-only records (`current_with_native`), kept until the union or the
    /// native record moves.
    pub fn current_with_native(&mut self, rows: &Arc<Rows>, record: &Record) -> Arc<View> {
        self.current_view(rows, record, true)
    }

    fn current_view(&mut self, rows: &Arc<Rows>, record: &Record, include_native: bool) -> Arc<View> {
        if let Some((laid_on, generation, with_native, view)) = &self.merged {
            if Arc::ptr_eq(laid_on, rows) && *generation == record.generation() && *with_native == include_native {
                return Arc::clone(view);
            }
        }
        let native: HashMap<&str, &Row> = record.records().map(|r| (s(r, "id"), r)).collect();
        let built = if include_native {
            current_with_native(rows, &native, &mut self.native_rows)
        } else {
            current(rows, &native)
        };
        let view = Arc::new(built);
        self.merged = Some((Arc::clone(rows), record.generation(), include_native, Arc::clone(&view)));
        view
    }
}

fleetd_infra::heap_size!(Route; prefix, org, ledger, aliases);
fleetd_infra::heap_size!(Member; path, rows, cold, observation);

/// What bounds the union's census reading: the tasks that exist (latest row per id), not their history.
pub const CENSUS_BOUND: &str = "tasks (latest row per id)";

/// The allocation an `Arc<T>` adds beside the heap its value owns: the two counts and the value.
fn arc_cell<T>() -> usize {
    2 * std::mem::size_of::<usize>() + std::mem::size_of::<T>()
}

impl Union {
    /// The routed task union under `owner`: its entries the member folds' latest rows, its bytes each allocation once.
    pub fn census(&self, owner: &str, source: &str) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::bytes_of;
        let entries = self.members().map(|m| m.rows.len()).sum();
        let mut bytes = bytes_of(&self.fleet) + bytes_of(&self.projects);
        let published = self.published.as_ref();
        if let Some(rows) = published {
            bytes += self.rows_beyond(rows);
        }
        if let Some((laid_on, _, _, view)) = &self.merged {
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
        let held_rows = self.published.iter().chain(self.merged.iter().map(|(r, _, _, _)| r)).any(|r| Arc::ptr_eq(r, rows));
        let held_view = self.merged.as_ref().is_some_and(|(_, _, _, v)| Arc::ptr_eq(v, view));
        (if held_rows { 0 } else { self.rows_beyond(rows) }) + if held_view { 0 } else { view_beyond(view, rows) }
    }

    fn members(&self) -> impl Iterator<Item = &Member> {
        self.fleet.iter().chain(self.projects.values())
    }

    /// One published union's allocation: its `Arc`, its trees and side tables, and each row no member fold holds.
    fn rows_beyond(&self, rows: &Arc<Rows>) -> u64 {
        use fleetd_infra::heap::{sampled, shallow_hash, shallow_tree, HeapSize};
        let own = arc_cell::<Rows>() + shallow_tree(&rows.rows) + shallow_hash(&rows.cold) + rows.aliases.heap_bytes() + rows.homes.heap_bytes() + rows.routes.heap_bytes();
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

#[cfg(test)]
mod cold_row_cache_tests {
    use super::*;
    use std::io::Write;

    /// danger: stuck: task.list --all --json calls read_cold_rows_from_file every 30s and re-reads 15 MiB of immutable historical closed rows from disk on every call even when settled or append-only
    #[test]
    fn read_cold_rows_from_file_caches_settled_and_append_only_prefix() {
        let dir = std::env::temp_dir().join(format!(
            "tasks-cold-cache-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("tasks.jsonl");
        let pad = "n".repeat(1800);
        let mut raw = Vec::new();
        let mut locs: Vec<(usize, ColdLoc, String)> = Vec::new();
        for i in 0..500usize {
            let id = format!("task/{}", 20_000 + i);
            let line = serde_json::to_string(&serde_json::json!({
                "id": id,
                "status": "done",
                "title": format!("row {i}"),
                "note": pad,
            }))
            .unwrap();
            let offset = raw.len() as u64;
            let len = line.len() as u32;
            raw.extend_from_slice(line.as_bytes());
            raw.push(b'\n');
            locs.push((i, ColdLoc { offset, len }, id));
        }
        std::fs::write(&ledger, &raw).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let ask: Vec<(usize, ColdLoc, &str)> = locs.iter().map(|(i, l, id)| (*i, *l, id.as_str())).collect();

        // Cold read warms the cache.
        let first = read_cold_rows_from_file(&ledger, &ask).unwrap();
        assert_eq!(first.len(), 500);

        // Settled repeat must read 0 B (well under 32 KiB) instead of ~1 MiB.
        let m0 = fleetd_infra::proc::thread_read_mark();
        let second = read_cold_rows_from_file(&ledger, &ask).unwrap();
        let delta_settled = fleetd_infra::proc::thread_read_delta(m0).unwrap_or(0);
        assert_eq!(second.len(), 500);
        assert!(
            delta_settled < 32 * 1024,
            "settled read_cold_rows_from_file re-read {delta_settled} B (expected < 32 KiB)"
        );

        // Append one new row at EOF: existing 500 prefix offsets stay cached; only probe + new row read.
        let new_id = "task/29999".to_owned();
        let new_line = serde_json::to_string(&serde_json::json!({
            "id": new_id,
            "status": "done",
            "title": "appended row",
            "note": "fresh",
        }))
        .unwrap();
        let new_loc = ColdLoc { offset: raw.len() as u64, len: new_line.len() as u32 };
        let mut f = std::fs::OpenOptions::new().append(true).open(&ledger).unwrap();
        f.write_all(new_line.as_bytes()).unwrap();
        f.write_all(b"\n").unwrap();
        drop(f);
        locs.push((500, new_loc, new_id));
        let ask2: Vec<(usize, ColdLoc, &str)> = locs.iter().map(|(i, l, id)| (*i, *l, id.as_str())).collect();

        let m1 = fleetd_infra::proc::thread_read_mark();
        let third = read_cold_rows_from_file(&ledger, &ask2).unwrap();
        let delta_append = fleetd_infra::proc::thread_read_delta(m1).unwrap_or(0);
        assert_eq!(third.len(), 501);
        assert!(
            delta_append < 32 * 1024,
            "append-only read_cold_rows_from_file re-read {delta_append} B (expected < 32 KiB)"
        );

        // Rewrite file in-place (replaced inode / changed row content): must invalidate and decode updated note.
        let rewritten = serde_json::to_string(&serde_json::json!({
            "id": "task/20000",
            "status": "done",
            "title": "rewritten",
            "note": "updated",
        }))
        .unwrap();
        let tmp = dir.join("tasks.jsonl.tmp");
        std::fs::write(&tmp, format!("{rewritten}\n")).unwrap();
        std::fs::rename(&tmp, &ledger).unwrap();
        let one = [(0usize, ColdLoc { offset: 0, len: rewritten.len() as u32 }, "task/20000")];
        let got = read_cold_rows_from_file(&ledger, &one).unwrap();
        assert_eq!(got[0].1.get("note").and_then(Value::as_str), Some("updated"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: live `task.list --all --json` re-reads 59.3 MiB of cold rows on every call (0.53 MiB/s) because
    /// COLD_ROW_CACHE_MAX_BYTES (24 MiB) drops any ledger file whose cold rows exceed 24 MiB instead of caching them.
    #[test]
    fn cold_row_cache_holds_large_26_mib_ledger_on_warm_repeats() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-cold-row-big-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("tasks-big.jsonl");
        let pad = "c".repeat(16 * 1024);
        let mut raw = Vec::with_capacity(28 << 20);
        let mut locs: Vec<(usize, ColdLoc, String)> = Vec::with_capacity(1700);
        for i in 0..1700usize {
            let id = format!("task/{}", 50_000 + i);
            let line = serde_json::to_string(&serde_json::json!({
                "id": id,
                "status": "done",
                "title": format!("closed row {i}"),
                "note": pad,
            }))
            .unwrap();
            let offset = raw.len() as u64;
            let len = line.len() as u32;
            raw.extend_from_slice(line.as_bytes());
            raw.push(b'\n');
            locs.push((i, ColdLoc { offset, len }, id));
        }
        assert!(raw.len() > (26 << 20), "fixture must exceed old 24 MiB cap (got {})", raw.len());
        std::fs::write(&ledger, &raw).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let ask: Vec<(usize, ColdLoc, &str)> = locs.iter().map(|(i, l, id)| (*i, *l, id.as_str())).collect();

        let first = read_cold_rows_from_file(&ledger, &ask).unwrap();
        assert_eq!(first.len(), 1700);

        let m0 = fleetd_infra::proc::thread_read_mark();
        let second = read_cold_rows_from_file(&ledger, &ask).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(m0).unwrap_or(0);
        assert_eq!(second.len(), 1700);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            delta < 64 * 1024,
            "warm settled read of 27 MiB cold ledger re-read {delta} B (expected < 64 KiB)"
        );
    }
}
