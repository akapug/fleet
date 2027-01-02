
use crate::citenote::CitationNotes;
use crate::names::recipient_matches;
use crate::render::{
    ack_runs, cut_line, empty_room_line, field, fmt, is_row_id, run_line, short_line, whole, Budget, Index, Line, Prefix,
    Row, Verifier, SHORT_CHARS,
};
use crate::rows::{read_checked_render, read_checked_path_render, Checked};
use crate::settings::Settings;
use crate::store::{agent_lane, dm_room, slug, ChatStore, DM_PREFIX};
use fleetd_infra::duty::Refusal;
use serde_json::{json, Map, Value};

fn append_citation_note(line: &mut Line, run: &[(usize, &Row)], cites: &mut CitationNotes) {
    for (_, m) in run {
        let note = cites.note(m);
        if !note.is_empty() {
            line.text.push_str(&note);
            break;
        }
    }
}

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

const DEFAULT_ROOMS_DEADLINE_MS: u64 = 1500;

/// ops.py DM_DEFAULT_LAST and ROOM_DEFAULT_LAST.
const DM_DEFAULT_LAST: usize = 20;
const ROOM_DEFAULT_LAST: usize = 20;
/// ops.py FRAME_MARGIN: room of the reply frame left for its other members.
const FRAME_MARGIN: usize = 1 << 12;

/// Who reads, and over what.
pub struct Reader<'a> {
    pub store: &'a ChatStore,
    pub settings: &'a Settings,
    pub seat: &'a str,
    pub root: &'a Path,
    /// The caller's key only reads ([`fleetd_seats::identity::READS_ONLY`]): the rooms its owner opened are shut to it, and
    /// other agents' private lanes whatever `fleetd.identity_enforcement` says.
    pub only_reads: bool,
}

/// The longest first row [`Reader::his_room`] reads: a longer one does not read, so its room counts as his.
const FIRST_ROW_MOST: u64 = 1 << 20;

impl Reader<'_> {
    /// Whether it is the owner at his terminal who reads, under the administrator's key or a name of his that no agent can carry.
    pub(crate) fn is_owner(&self) -> bool {
        let his = fleetd_infra::owner_wait::owner_names(self.settings.lookup("chat.owner_names").as_ref());
        self.seat.eq_ignore_ascii_case(fleetd_infra::outside::ADMIN_NAME) || fleetd_infra::owner_wait::is_owner_name(&his, self.seat)
    }

    pub(crate) fn verifier(&self) -> Verifier<'_> { Verifier::new(self.store).for_owner(self.is_owner().then_some(crate::render::OwnerAt::Terminal)) }

    /// Whether `room`, whose file is `path`, is shut to this reader because the owner opened it: the first row it holds is
    /// his. One that does not read counts as his; a room without a row, or whose rows name no writer (one shared with
    /// another home), does not. Asked for a key that only reads alone.
    pub(crate) fn his_room(&self, room: &str, path: &Path) -> bool {
        use std::io::{BufRead, BufReader, Read};
        if !self.only_reads || room.starts_with(DM_PREFIX) { return false; }
        let mut line = String::new();
        let read = crate::read::open_room(path).map(|file| file.map_or(Ok(0), |file| BufReader::new(file.take(FIRST_ROW_MOST)).read_line(&mut line)));
        if !matches!(read, Ok(Ok(_))) { return true; }
        let from = |row: Row| row.get("from").and_then(Value::as_str).map(|from| from.trim().to_lowercase());
        !line.is_empty() && serde_json::from_str::<Row>(&line).map_or(true, |row| from(row).is_some_and(|from| crate::needs_act::owner_names(self.settings).contains(&from)))
    }

    /// [`Self::his_room`] of a room by its name alone, for a page that gathers rows out of many.
    pub(crate) fn shut(&self, room: &str) -> bool {
        self.only_reads && self.his_room(&slug(room), &crate::shared_rooms::effective_room_path(self.store, self.settings, &slug(room)))
    }

    /// The gate of one read: what a key that only reads is never shown, and then `fleetd.identity_enforcement`'s own.
    fn gate(&self, allowed: bool, read_any_lane: bool) -> Result<(), Refusal> {
        if self.only_reads && !allowed {
            return Err(Refusal::with("reads_only", fleetd_seats::identity::reads_only_refusal("Reading another agent's private messages, or a room the owner opened,")));
        }
        enforce_lane_gate(self.settings, self.root, allowed, read_any_lane)
    }

    /// [`Self::gate`] with the lane the call tried to read, so a refusal that is not `reads_only` says what it is
    /// and the way on. What a key that only reads is never shown is untouched: it returns before this reaches the
    /// lane gate, exactly as [`Self::gate`] does.
    fn gate_for(&self, allowed: bool, read_any_lane: bool, lane: Option<LaneAsk<'_>>) -> Result<(), Refusal> {
        if self.only_reads && !allowed {
            return Err(Refusal::with("reads_only", fleetd_seats::identity::reads_only_refusal("Reading another agent's private messages, or a room the owner opened,")));
        }
        enforce_lane_gate_for(self.settings, self.root, allowed, read_any_lane, lane)
    }
}

/// ops.py _answer's data.
pub fn answer(lines: Vec<String>, notes: Vec<String>, rc: i64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("lines".into(), json!(lines));
    m.insert("notes".into(), json!(notes));
    m.insert("rc".into(), json!(rc));
    m
}

/// ops.py _refused: a sentence on stderr, exit 2.
pub fn refused(sentence: impl Into<String>) -> Map<String, Value> {
    answer(Vec::new(), vec![sentence.into()], 2)
}

/// ops.py _answer's data for a read that printed nothing it was asked for: one sentence on stderr, exit 0, and the
/// room's count and fault.
fn nothing_printed(sentence: impl Into<String>, total: usize, fault: &Option<String>) -> Map<String, Value> {
    let mut a = answer(Vec::new(), vec![sentence.into()], 0);
    a.insert("total".into(), json!(total));
    a.insert("fault".into(), json!(fault));
    a
}

fn invalid(detail: impl Into<String>) -> Refusal {
    Refusal::with("invalid_request", detail.into())
}

fn present<'r>(req: &'r Map<String, Value>, key: &str) -> Option<&'r Value> {
    req.get(key).filter(|v| !v.is_null())
}

fn text<'r>(req: &'r Map<String, Value>, key: &str) -> Option<&'r str> {
    present(req, key).and_then(Value::as_str)
}

fn flag(req: &Map<String, Value>, key: &str) -> bool {
    crate::render::truthy(req.get(key))
}

/// Python's `int(str)`: surrounding whitespace, one sign, digits with single underscores between them.
pub fn py_int(s: &str) -> Option<i64> {
    let t = s.trim();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let clean: String = digits.chars().filter(|c| *c != '_').collect();
    if !clean.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i64 = clean.parse().ok()?;
    Some(if neg { -n } else { n })
}

/// ops.py _integer: (value, refusal) for an integer flag; fleetc forwards what was typed.
fn integer(req: &Map<String, Value>, name: &str, sentence: &str, floor: i64) -> Result<Option<i64>, Map<String, Value>> {
    let Some(value) = present(req, name) else { return Ok(None) };
    let n = match value {
        Value::String(s) => py_int(s),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.as_i64(),
        _ => None,
    };
    match n {
        Some(n) if n >= floor => Ok(Some(n)),
        _ => Err(refused(sentence)),
    }
}

/// pk.py parse_ts_epoch: a Fleet stamp (full seconds, omitted seconds, or a date alone; a trailing Z) as UTC epoch seconds
/// (`fleetd_infra::time::parse_ts_epoch`, whole seconds).
pub fn parse_ts_epoch(value: &str) -> Option<i64> {
    fleetd_infra::time::parse_ts_epoch(value).map(|e| e as i64)
}

/// pk.py epoch_ts, kept in fleetd-infra time.rs.
pub use fleetd_infra::time::epoch_ts;

pub fn now_epoch() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub use fleetd_infra::time::now_epoch as now_epoch_f64;

/// ops.py since_secs: seconds back a `--recent` names, a duration with units or an ISO UTC instant.
fn since_secs(spec: &str, now: i64) -> Option<f64> {
    if let Some(unit) = spec.chars().last().filter(|c| "smhd".contains(*c)) {
        let num = &spec[..spec.len() - 1];
        let digits_ok = !num.is_empty()
            && num.split('.').count() <= 2
            && num.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        if digits_ok {
            let n: f64 = num.parse().ok()?;
            return Some(n * match unit { 's' => 1.0, 'm' => 60.0, 'h' => 3600.0, _ => 86_400.0 });
        }
    }
    parse_ts_epoch(spec).map(|t| (now - t) as f64)
}

/// The rooms one namespace holds, sorted (paths.py rooms): a file whose name is not its own slug is no room.
pub fn rooms(store: &ChatStore, dm: bool) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    list_rooms_into(store, dm, &mut out)?;
    Ok(out)
}

/// For displays that can mark a partial answer: regular room names and the number of skipped
/// entries (one fault if the namespace itself could not be opened). Never return a linked lane.
pub fn partial_rooms(store: &ChatStore, dm: bool) -> (Vec<String>, usize) {
    let mut names = Vec::new();
    let mut skipped = 0;
    if scan_rooms_into(store, dm, &mut names, &mut skipped).is_err() && skipped == 0 {
        skipped = 1;
    }
    (names, skipped)
}

/// Keep readable siblings for the owed index, but still report an incomplete namespace as an error.
pub(crate) fn list_rooms_into(store: &ChatStore, dm: bool, out: &mut Vec<String>) -> std::io::Result<()> {
    scan_rooms_into(store, dm, out, &mut 0)
}

/// Only an absent name is empty: the chat root can itself be a bus link, but a link inside it is never a lane.
fn scan_rooms_into(store: &ChatStore, dm: bool, out: &mut Vec<String>, skipped: &mut usize) -> std::io::Result<()> {
    let dir = if dm { store.chat_dir.join("dm") } else { store.chat_dir.clone() };
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(m) if dm && !m.is_dir() => return Err(std::io::ErrorKind::NotADirectory.into()),
        Ok(_) => {}
    }
    collect_rooms(std::fs::read_dir(dir)?, dm, out, skipped, std::fs::DirEntry::file_type)
}

fn collect_rooms(entries: std::fs::ReadDir, dm: bool, out: &mut Vec<String>, skipped: &mut usize,
                 file_type: impl Fn(&std::fs::DirEntry) -> std::io::Result<std::fs::FileType>) -> std::io::Result<()> {
    let start = out.len();
    let mut result = Ok(());
    let mut fault = |e| { *skipped += 1; result = Err(e); };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => { fault(e); continue; }
        };
        let Ok(name) = entry.file_name().into_string() else { continue };
        let Some(stem) = name.strip_suffix(".jsonl") else { continue };
        let full = if dm { format!("{DM_PREFIX}{stem}") } else { stem.to_owned() };
        // A plain dm-*.jsonl would resolve to a different path under dm/.
        if slug(&full) != full || full.starts_with(DM_PREFIX) != dm { continue; }
        match file_type(&entry) {
            Ok(t) if t.is_file() => out.push(full),
            Ok(_) => fault(std::io::ErrorKind::InvalidData.into()),
            Err(e) => fault(e),
        }
    }
    out[start..].sort();
    result
}

#[test]
fn a_room_type_error_is_not_an_empty_entry_and_keeps_readable_siblings() {
    use std::fs;
    use std::io::ErrorKind;
    let dir = std::env::temp_dir().join(format!("fleetd-chat-room-type-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    for file in ["bad.jsonl", "main.jsonl", ".roster.json"] { fs::write(dir.join(file), b"").unwrap(); }
    // Most filesystems cache d_type in readdir; deleting a file does not reliably make file_type fail.
    let mut names = Vec::new();
    let mut skipped = 0;
    let error = collect_rooms(fs::read_dir(&dir).unwrap(), false, &mut names, &mut skipped, |entry| {
        if entry.file_name() == "main.jsonl" { entry.file_type() } else { Err(ErrorKind::PermissionDenied.into()) }
    }).unwrap_err();
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(skipped, 1);
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    assert_eq!(names, ["main"]);
}

pub(crate) fn rooms_deadline(rpc_deadline: Instant) -> Instant {
    let ms = std::env::var("FLEETD_CHAT_ROOMS_DEADLINE_MS").ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(DEFAULT_ROOMS_DEADLINE_MS);
    (Instant::now() + fleetd_infra::time::safe_duration_secs(ms as f64 / 1000.0)).min(rpc_deadline)
}

pub fn rooms_answer(r: &Reader, show_last: bool, deadline: Option<Instant>) -> Map<String, Value> {
    let deadline = {
        let mut env = std::collections::BTreeMap::new();
        fleetd_infra::scoped_env::apply(&r.store.global_dir, &mut env);
        match env.get("FLEETD_CHAT_ROOMS_DEADLINE_MS").and_then(|s| s.parse::<u64>().ok()) {
            Some(ms) => {
                let scoped = Instant::now() + fleetd_infra::time::safe_duration_secs(ms as f64 / 1000.0);
                Some(deadline.map_or(scoped, |dl| dl.min(scoped)))
            }
            None => deadline,
        }
    };
    let names = match rooms(r.store, false) {
        Ok(n) => n,
        Err(e) => {
            return answer(Vec::new(), vec![format!("fleet chat: the rooms could not be listed ({})", py_exc_name(&e))], 1)
        }
    };
    let v = r.verifier();
    let for_later = crate::look::ForLater::of(r.store, r.settings, r.seat);
    let mut lines = Vec::new();
    let shared_home = crate::shared_rooms::SharedRooms::open_with_settings(r.store, r.settings);
    let shared_names: Vec<(String, String)> = match &shared_home {
        Some(home) => {
            let _ = home.change();
            home.projects()
                .into_iter()
                .flat_map(|p| home.rooms_of(&p).into_iter().map(move |rm| (p.clone(), rm)))
                .collect()
        }
        None => Vec::new(),
    };
    if names.is_empty() && shared_names.is_empty() {
        lines.push("fleet chat: no rooms yet \u{2014} fleet chat post <text> starts main".into());
    }
    for (idx, name) in names.iter().enumerate() {
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return answer(Vec::new(), vec![format!("fleet chat: UNKNOWN \u{2014} room index warming ({idx}/{} rooms indexed; retry shortly)", names.len())], 1);
        }
        if r.shut(name) { continue; }
        // The room's held summary, never its rows (crate::rows::summary): O(what was appended).
        let src = crate::rows::summary(r.store, name);
        let marker = r.store.chat_dir.join(format!("{}.owner-unread", slug(name)));
        let unread = if marker.exists() { " [owner-unread]" } else { "" };
        let tail = match &src.last {
            Some(last) if show_last && for_later.as_ref().is_some_and(|kept| kept.keeps(last)) => format!("  last: {}", for_later.as_ref().map_or("", |kept| kept.said_last())),
            Some(last) if show_last => format!("  last: {}", fmt(last, &v, None, None)),
            _ => String::new(),
        };
        let n = src.total;
        let name = crate::roomname::shown(r.settings, name);
        lines.push(format!("  {name}  {n} msg{}{unread}{tail}", if n == 1 { "" } else { "s" }));
    }
    if let Some(home) = &shared_home {
        for (project, name) in shared_names.iter().filter(|(_, name)| !r.shut(name)) {
            if let Some(why) = home.shut(project) {
                lines.push(format!("  {}  {why}", crate::roomname::shown(r.settings, name)));
                continue;
            }
            let checked = home.read_checked_room(project, name);
            let n = checked.total();
            let tail = match checked.rows.last() {
                Some(last) if show_last && for_later.as_ref().is_some_and(|kept| !kept.moves() && kept.keeps(last)) => format!("  last: {}", for_later.as_ref().map_or("", |kept| kept.said_last())),
                Some(last) if show_last => format!("  last: {}", fmt(last, &v, None, None)),
                _ => String::new(),
            };
            lines.push(format!("  {name}  {n} msg{} [shared:{project}]{tail}", if n == 1 { "" } else { "s" }));
        }
    }
    let mut notes = Vec::new();
    if rooms(r.store, true).is_ok_and(|d| !d.is_empty()) {
        notes.push("fleet chat: DM lanes are keyed by seat identity and never listed: read yours with `fleet chat read --dm`, or a seat's with `fleet chat dm <seat> --read`".into());
    }
    answer(lines, notes, 0)
}

pub fn py_exc_name(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => "FileNotFoundError",
        PermissionDenied => "PermissionError",
        AlreadyExists => "FileExistsError",
        IsADirectory => "IsADirectoryError",
        NotADirectory => "NotADirectoryError",
        TimedOut => "TimeoutError",
        _ => "OSError",
    }
}

/// parts/home.py room_of: the project room of a working directory, or None when it is no checkout.
/// A checkout marker that does not read is Err, never a guessed room; callers outside this crate keep
/// the proven-answer-or-None contract and go through [`room_of`].
fn room_of_inner(root: &Path, cwd: &str) -> Result<Option<String>, String> {
    let Some(real) = git_root(cwd)? else {
        return Ok(None);
    };
    let real = real.to_string_lossy().trim_end_matches('/').to_string();
    let minted = minted_projects(root);
    let project = minted.get(&real).cloned().unwrap_or_else(|| {
        let base = Path::new(&real).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        fingerprinted(&base, &real)
    });
    Ok(room_from_project(&project).map(|room| crate::roomname::key_at(root, &room)))
}

/// parts/home.py room_of for callers that cannot carry a fault: Err folds to None, the old answer.
pub fn room_of(root: &Path, cwd: &str) -> Option<String> {
    room_of_inner(root, cwd).ok().flatten()
}

fn room_label(project: &str) -> String {
    let room = slug(project);
    if room.starts_with(DM_PREFIX) { slug(&format!("room-{room}")) } else { room }
}

fn room_from_project(project: &str) -> Option<String> {
    (!project.is_empty() && slug(project) != "main").then(|| room_label(project))
}

fn fingerprinted(label: &str, real: &str) -> String {
    let stamp = fleetd_infra::crypto::blake2b_hex(real.as_bytes(), 8);
    let keep: String = slug(label).chars().take(60 - stamp.len() - 1).collect();
    format!("{keep}-{stamp}")
}

/// own-stamp: fold: the minted cache folds the identity inside its reader
/// parts/home.py _minted: {real path: project} from the registry beside the store.
/// Cached per state root (max 32 roots, 30s TTL) while both the link (`lstat`) and target (`stat`)
/// of `<root>/registry.json` stand at settled stamps, avoiding 84 KB JSON parses and ~290 `canonicalize`
/// syscalls on every deferred `chat-delivery` boundary pass.
fn minted_projects(root: &Path) -> std::sync::Arc<std::collections::HashMap<String, String>> {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    const MINTED_CACHE_MAX: usize = 32;
    const MINTED_TTL: Duration = Duration::from_secs(30);
    const RACY_NS: i64 = 2_000_000_000;
    const ABSENT: crate::statkey::Stamp = (0, 0, 0, 0, 0);

    type DualStamp = (crate::statkey::Stamp, crate::statkey::Stamp);
    type MintedMap = Arc<HashMap<String, String>>;
    struct MintedEntry {
        tick: u64,
        stamp: DualStamp,
        at: Instant,
        map: MintedMap,
    }
    struct Cache {
        tick: u64,
        entries: HashMap<std::path::PathBuf, MintedEntry>,
    }
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(Cache { tick: 0, entries: HashMap::new() }));

    let settled_of = |meta: &std::fs::Metadata| -> Option<crate::statkey::Stamp> {
        let mtime_ns = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
        let ctime_ns = meta.ctime() * 1_000_000_000 + meta.ctime_nsec();
        let now = fleetd_infra::time::unix_now_ns()?;
        (now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(RACY_NS))
            .then_some((meta.dev(), meta.ino(), meta.size(), mtime_ns, ctime_ns))
    };
    let dual_stamp = |p: &Path| -> Option<DualStamp> {
        let l = match std::fs::symlink_metadata(p) {
            Ok(m) => settled_of(&m)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some((ABSENT, ABSENT)),
            Err(_) => return None,
        };
        let t = match std::fs::metadata(p) {
            Ok(m) if m.file_type().is_file() => settled_of(&m)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ABSENT,
            _ => return None,
        };
        Some((l, t))
    };

    let reg_path = root.join("registry.json");
    let pre_stamp = dual_stamp(&reg_path);
    if let Some(stamp) = pre_stamp {
        if let Ok(mut guard) = cache.lock() {
            let hit = guard
                .entries
                .get(&reg_path)
                .filter(|e| e.stamp == stamp && e.at.elapsed() < MINTED_TTL)
                .map(|e| Arc::clone(&e.map));
            if let Some(map) = hit {
                guard.tick = guard.tick.wrapping_add(1);
                let tick = guard.tick;
                if let Some(entry) = guard.entries.get_mut(&reg_path) {
                    entry.tick = tick;
                }
                return map;
            }
        }
    }

    let mut out = HashMap::new();
    let parsed = std::fs::read(&reg_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if let Some(projects) = parsed.as_ref().and_then(|d| d.get("projects")).and_then(Value::as_object) {
        let mut named = Vec::new();
        for (name, row) in projects {
            if let Some(path) = row.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                let real = std::fs::canonicalize(path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| path.to_string());
                named.push((name.clone(), real));
            }
        }
        let mut by_room: HashMap<String, std::collections::HashSet<String>> = Default::default();
        for (name, path) in &named {
            by_room.entry(room_label(name)).or_default().insert(path.clone());
        }
        for (name, path) in named {
            let identity = if by_room[&room_label(&name)].len() > 1 { fingerprinted(&name, &path) } else { name };
            out.insert(path, identity);
        }
    }
    let out = Arc::new(out);
    if let Some(stamp) = dual_stamp(&reg_path).filter(|s| Some(*s) == pre_stamp) {
        if let Ok(mut guard) = cache.lock() {
            if !guard.entries.contains_key(&reg_path) && guard.entries.len() >= MINTED_CACHE_MAX {
                if let Some(oldest) = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.tick)
                    .map(|(k, _)| k.clone())
                {
                    guard.entries.remove(&oldest);
                }
            }
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            guard.entries.insert(reg_path, MintedEntry { tick, stamp, at: Instant::now(), map: Arc::clone(&out) });
        }
    }
    out
}

/// parts/home.py git_root: the checkout root above `cwd`, or None when it is no checkout. Err names a
/// `.git` pointer or its admin `gitdir` that did not read: UNKNOWN, never a guessed root.
fn git_root(cwd: &str) -> Result<Option<std::path::PathBuf>, String> {
    if cwd.is_empty() || !Path::new(cwd).is_dir() {
        return Ok(None);
    }
    let mut path = match std::fs::canonicalize(cwd) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    if format!("{}/", path.display()).contains("/.git/") {
        return Ok(None);
    }
    for _ in 0..128 {
        let dot = path.join(".git");
        if dot.is_dir() {
            return Ok(Some(path));
        }
        if dot.is_file() {
            return Ok(Some(worktree_checkout(&dot)?.unwrap_or(path)));
        }
        let Some(parent) = path.parent() else {
            return Ok(None);
        };
        path = parent.to_path_buf();
    }
    Ok(None)
}

fn read_shared_file(path: &Path) -> std::io::Result<Vec<u8>> {
    fleetd_infra::fs::read_regular(&fleetd_infra::fs::shared_target(path)?)
}

/// The checkout a `.git` file's `gitdir:` pointer proves (a linked worktree's common dir), or None when it
/// proves none. Err when the pointer or the admin `gitdir` does not read.
fn worktree_checkout(dot: &Path) -> Result<Option<std::path::PathBuf>, String> {
    let bytes = match read_shared_file(dot) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} does not read ({e})", dot.display())),
    };
    let said = String::from_utf8_lossy(&bytes);
    let Some(rest) = said.trim().strip_prefix("gitdir: ") else {
        return Ok(None);
    };
    let Some(dir) = dot.parent() else {
        return Ok(None);
    };
    let Ok(admin) = std::fs::canonicalize(dir.join(rest)) else {
        return Ok(None);
    };
    let gitdir = admin.join("gitdir");
    let back_bytes = match read_shared_file(&gitdir) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} does not read ({e})", gitdir.display())),
    };
    let back = String::from_utf8_lossy(&back_bytes);
    let (Some(worktrees), Some(common)) = (admin.parent(), admin.parent().and_then(Path::parent)) else {
        return Ok(None);
    };
    let (Ok(back_real), Ok(dot_real)) =
        (std::fs::canonicalize(back.trim()), std::fs::canonicalize(dot))
    else {
        return Ok(None);
    };
    let same = back_real == dot_real;
    let proven = matches!(worktrees.file_name().and_then(|n| n.to_str()), Some("worktrees"))
        && matches!(common.file_name().and_then(|n| n.to_str()), Some(".git"))
        && same;
    Ok(proven.then(|| common.parent().map(Path::to_path_buf)).flatten())
}

/// The calling client's working directory (`client.cwd`), the same field [`home_room`] rooms by.
fn client_cwd(req: &Map<String, Value>) -> Option<&str> {
    req.get("client").and_then(|c| c.get("cwd")).and_then(Value::as_str).filter(|c| !c.is_empty())
}

fn cite_root(r: &Reader, req: &Map<String, Value>, room: &str) -> Option<std::path::PathBuf> {
    if let Some(cwd) = client_cwd(req) {
        if let Ok(Some(root)) = git_root(cwd) {
            return Some(root);
        }
    }
    for (real, project) in minted_projects(r.root).iter() {
        if room_from_project(project).as_deref() == Some(room) {
            if let Ok(Some(root)) = git_root(real) {
                return Some(root);
            }
        }
    }
    std::env::current_dir().ok()
}

/// ops.py _home_room: the room a caller gets when it names none. Err names a checkout marker that
/// did not read: UNKNOWN, never a guessed home room.
pub fn home_room(r: &Reader, client: Option<&Value>) -> Result<String, String> {
    if let Some(cwd) = client.and_then(|c| c.get("cwd")).and_then(Value::as_str).filter(|c| !c.is_empty()) {
        return Ok(room_of_inner(r.root, cwd)?.unwrap_or_else(|| "main".into()));
    }
    let roster = crate::roster::load_roster_shared(r.store);
    Ok(roster
        .iter()
        .find(|(k, _)| recipient_matches(k, r.seat))
        .and_then(|(_, row)| row.get("home_room").and_then(Value::as_str).filter(|h| !h.is_empty()).map(str::to_string))
        .unwrap_or_else(|| "main".into()))
}

/// ops.py _lane_of: (room, own lane?) when this read names a DM lane.
fn lane_of(seat: &str, req: &Map<String, Value>) -> Option<(String, bool)> {
    if flag(req, "dm") || present(req, "seat").is_some() {
        let owner = text(req, "seat").filter(|s| !s.is_empty()).unwrap_or(seat);
        return Some((dm_room(owner), recipient_matches(owner, seat)));
    }
    if let (Some(named), None) = (text(req, "positional"), present(req, "room")) {
        return Some((dm_room(named), recipient_matches(named, seat)));
    }
    if let Some(room) = text(req, "room") {
        let target = slug(room);
        if target.starts_with(DM_PREFIX) {
            let own = crate::store::is_lane_of(&target, seat);
            return Some((target, own));
        }
    }
    None
}

fn tell(r: &Reader, told: &crate::ownerread::Told, room: &str, row: &Row, text: &mut String) {
    if slug(room) != dm_room(r.seat) || crate::render::truthy(row.get("react")) { return; }
    let said = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("").trim();
    let to = said("dm").trim_start_matches('@').to_lowercase();
    if !recipient_matches(said("from"), r.seat) || !crate::needs_act::owner_names(r.settings).contains(&to) { return; }
    let word = format!(" {}", told.word(said("id"), said("ts")));
    let ts = said("ts");
    let stamp = crate::ownerclock::OwnerClock::of(r.settings).stamp(ts).unwrap_or_else(|| crate::render::day_stamp(ts));
    // The name stands right after the stamp; with no stamp to find, the head of the line is the only place left.
    let at = text.find(stamp.as_str()).map_or(0, |at| at + stamp.len());
    text.insert_str(at, &word);
}

/// delivery.py receipt: what a read's printed rows can later claim.
pub(crate) fn receipt(printed: &[(usize, &Row, Option<Line>)]) -> Value {
    let had = !printed.is_empty();
    let first = printed.first().and_then(|p| p.2.clone());
    let texts: Vec<Option<&str>> = printed.iter().map(|p| p.2.as_ref().map(|l| l.text.as_str())).collect();
    let n = whole(&texts);
    let mut part = false;
    let mut keep = Vec::new();
    for (i, row, line) in &printed[..n] {
        if let Some(line) = line {
            part = line.partial;
        }
        if !part {
            keep.push(json!({"i": i, "id": row.get("id").cloned().unwrap_or(Value::Null)}));
        }
    }
    let fits = n == printed.len() && keep.len() == n;
    let never = keep.is_empty()
        && !first.as_ref().is_some_and(|l| l.partial)
        && whole(&[first.as_ref().map(|l| l.text.as_str())]) == 0;
    json!({"rows": keep, "had": had, "fits": fits, "never": never})
}

/// delivery.py remember: the [n] -> row id pairs one read printed, for the seat it ran as. Never fails the read.
fn remember(r: &Reader, room: &str, prefix: &Prefix, printed: &[(usize, &Row, Option<Line>)], session: Option<&str>) {
    crate::delivery::hand_outside(r.store, r.settings, r.seat, room, printed.iter().map(|p| p.1), false, false);
    let mut ords = std::collections::BTreeMap::new();
    let mut items = Vec::new();
    for (i, m, line) in printed {
        let (Some(line), Some(n)) = (line, prefix.ordinal(*i)) else { continue };
        let id = field(m, "id", "");
        if is_row_id(&id) {
            ords.insert(*i, n.to_string());
            items.push(crate::delivery::Printed {
                index: *i,
                id: Some(id),
                text: Some(line.text.clone()),
                partial: line.partial,
            });
        }
    }
    crate::delivery::remember(r.store, r.settings, room, &ords, &items, r.seat, session);
}

/// A room authorized for reading, with its canonical storage target and exact path pinned at
/// authorization time so downstream readers never re-resolve `.dm-redirect`.
#[derive(Debug, Clone)]
pub(crate) struct AuthorizedRoom {
    pub requested: String,
    pub target: String,
    pub path: std::path::PathBuf,
    pub own_lane: bool,
}

/// Authorized identity scope for `chat.pending` projection and diagnostics.
#[derive(Debug, Clone)]
pub(crate) struct AuthorizedSeat {
    pub seat: String,
    pub aliases: std::collections::BTreeSet<String>,
    pub dm_lanes: std::collections::BTreeSet<String>,
    pub read_any_lane: bool,
}

impl AuthorizedSeat {
    pub(crate) fn for_seat(store: &ChatStore, seat: &str, read_any_lane: bool) -> Self {
        let aliases = crate::roster::aliases_for(store, seat);
        let dm_lanes = aliases.iter().map(|n| dm_room(n)).collect();
        Self { seat: seat.to_string(), aliases, dm_lanes, read_any_lane }
    }
}

/// All DM lane slugs (`dm-*`) belonging to `seat` via its own name and historical rename/alias lineage.
pub fn own_dm_lanes(store: &ChatStore, seat: &str) -> std::collections::BTreeSet<String> {
    crate::roster::aliases_for(store, seat)
        .into_iter()
        .map(|name| dm_room(&name))
        .collect()
}

/// Resolve a room's `.dm-redirect` target ONCE and compute whether it belongs to `my_lanes`,
/// pinning `target` and `path` so downstream readers never re-resolve.
pub(crate) fn resolve_room_auth(
    store: &ChatStore,
    my_lanes: &std::collections::BTreeSet<String>,
    room: &str,
) -> Result<AuthorizedRoom, crate::error::ChatError> {
    let requested = slug(room);
    if !requested.starts_with(DM_PREFIX) {
        let path = crate::shared_rooms::effective_room_path(store, &store.settings(), &requested);
        return Ok(AuthorizedRoom { requested: requested.clone(), target: requested, path, own_lane: true });
    }
    let target = store.resolve_dm_target(&requested)?;
    // A lane an agent keeps with one person is its own as much as the one it has with the owner.
    let own_lane = my_lanes.contains(agent_lane(&requested)) && my_lanes.contains(agent_lane(&target));
    let path = store.room_key_path(&target);
    Ok(AuthorizedRoom { requested, target, path, own_lane })
}

/// Whether `room` (and its `.dm-redirect` canonical target) is permitted for `my_lanes`.
/// Non-DM rooms always return `true`. A DM room returns `true` only when BOTH `slug(room)` AND its
/// `resolve_dm_target` canonical target belong to `my_lanes` (failing closed on redirect errors).
pub(crate) fn dm_lane_allowed_for(
    store: &ChatStore,
    my_lanes: &std::collections::BTreeSet<String>,
    room: &str,
) -> bool {
    resolve_room_auth(store, my_lanes, room).is_ok_and(|a| a.own_lane)
}

/// Whether `row` is authored by a seat whose historical alias set is `aliases`.
pub(crate) fn is_dm_sender(aliases: &std::collections::BTreeSet<String>, row: &Row) -> bool {
    let Some(from) = row.get("from").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    aliases.iter().any(|a| recipient_matches(from, a))
}

/// A DM row's `to` is the recipient list the writer stamped (post.rs `dm` puts the recipient there even
/// when the text only `@`-mentions them). A bones seat-health page is delivered to the project LEAD's lane
/// (fleetd-seats `healthtick.rs` `deliver_key` pages the rescuer/lead, not the broken seat), so the row
/// carries `to:["<broken seat>"]` while sitting in a third lane with no `dm` routing field. The owed-asks
/// scanner files such a row as owed to the named seat (its lead names the seat), but `ack_many` admitted a
/// DM row only when it was in the acker's own lane or the acker authored it — so the named addressee could
/// never ack the very row its notice named. This is the addressee half of the DM gate: the row's `to`
/// naming the acker makes the acker a party to the row, exactly as authoring it does.
pub(crate) fn is_dm_recipient(aliases: &std::collections::BTreeSet<String>, row: &Row) -> bool {
    let Some(Value::Array(to)) = row.get("to") else {
        return false;
    };
    to.iter().filter_map(Value::as_str).any(|t| aliases.iter().any(|a| recipient_matches(t, a)))
}

/// Whether a caller with authorized DM lanes `my_lanes` (and optional sender `aliases`)
/// is a verified party to a row stored in `room`. Public rooms always return `true`.
pub(crate) fn dm_row_party_allowed(
    store: &ChatStore,
    my_lanes: &std::collections::BTreeSet<String>,
    sender_aliases: Option<&std::collections::BTreeSet<String>>,
    room: &str,
    row: &Row,
    read_any_lane: bool,
) -> bool {
    let s = slug(room);
    if !s.starts_with(DM_PREFIX) || read_any_lane {
        return true;
    }
    if dm_lane_allowed_for(store, my_lanes, &s) {
        return true;
    }
    sender_aliases.is_some_and(|aliases| is_dm_sender(aliases, row))
}

/// Record and enforce the `fleetd.identity_enforcement` lane gate once per call.
pub(crate) fn enforce_lane_gate(
    settings: &Settings,
    root: &Path,
    allowed: bool,
    read_any_lane: bool,
) -> Result<(), Refusal> {
    enforce_lane_gate_for(settings, root, allowed, read_any_lane, None)
}

/// Which `dm-` lane a refused call stood on, and whether the caller typed its name.
pub(crate) enum LaneAsk<'a> {
    /// The caller typed this `dm-` room name (`--room dm-…`, `--dm --seat …`): the sentence may name whose
    /// messages they are, because the caller already knows the name.
    Typed(&'a str),
    /// The lane was found from an id the caller typed, not named by them (`--id`, `chat.redact`): the sentence
    /// says what it is and the way on WITHOUT a name, so a refusal never discloses a seat the caller never named.
    Found,
}

pub(crate) fn enforce_lane_gate_for(
    settings: &Settings,
    root: &Path,
    allowed: bool,
    read_any_lane: bool,
    lane: Option<LaneAsk<'_>>,
) -> Result<(), Refusal> {
    let mode = fleetd_seats::identity::enforcement_mode(&fleetd_seats::identity::SettingRead::Value(
        Value::String(settings.text("fleetd.identity_enforcement")),
    ));
    if mode == "off" {
        return Ok(());
    }
    let why = (!allowed && !read_any_lane).then_some("not_your_lane");
    match fleetd_seats::identity::store::shared::record_gate_at(root, mode, why) {
        Some(reason) => Err(match lane {
            Some(LaneAsk::Typed(l)) if !l.starts_with(DM_PREFIX) => Refusal::new(reason),
            Some(LaneAsk::Typed(l)) => Refusal::with(
                reason,
                format!(
                    "these are the private messages of {}; ask {}, or read a room both stand in",
                    dm_seat_name(l),
                    dm_seat_name(l)
                ),
            ),
            Some(LaneAsk::Found) => Refusal::with(
                reason,
                "these are somebody's private messages: ask them, or read a room both stand in",
            ),
            None => Refusal::new(reason),
        }),
        None => Ok(()),
    }
}

/// The seat name a `dm-<name>-<hash>` lane slug names, for the sentence a refused private read prints. The tail is
/// cut only when it is the 8 hex digits [`crate::store::seat_key`] appends; a lane named by hand (`dm-fleet-demoxb-claude`)
/// keeps its whole name, so the sentence never calls it `fleet`.
fn dm_seat_name(lane: &str) -> String {
    let stem = lane.strip_prefix(DM_PREFIX).unwrap_or(lane);
    let (name, tail) = match stem.rfind('-') {
        Some(at) if at > 0 => (&stem[..at], &stem[at + 1..]),
        _ => return stem.to_owned(),
    };
    if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_hexdigit()) {
        name.to_owned()
    } else {
        stem.to_owned()
    }
}

/// Shared canonical-room authorization helper returning a pinned [`AuthorizedRoom`].
pub(crate) fn authorize_room_read(
    r: &Reader,
    room: &str,
    read_any_lane: bool,
) -> Result<AuthorizedRoom, Refusal> {
    let my_lanes = own_dm_lanes(r.store, r.seat);
    authorize_room_read_with(r, &my_lanes, room, read_any_lane)
}

fn authorize_room_read_with(
    r: &Reader,
    my_lanes: &std::collections::BTreeSet<String>,
    room: &str,
    read_any_lane: bool,
) -> Result<AuthorizedRoom, Refusal> {
    match resolve_room_auth(r.store, my_lanes, room) {
        Ok(auth) => {
            // The room resolves, but a seat with no lane over it is still refused. The caller TYPED this room name,
            // so the sentence may say whose messages it is.
            r.gate_for(auth.own_lane && !r.his_room(&auth.target, &auth.path), read_any_lane, Some(LaneAsk::Typed(room)))?;
            Ok(auth)
        }
        Err(err) => {
            // The room the call tried to read, and the one it named: the sentence says whose messages they are.
            r.gate_for(false, read_any_lane, Some(LaneAsk::Typed(room)))?;
            Err(crate::duty::map_err(err))
        }
    }
}

/// Authorize and pin every actual room a `chat.search` call will open before any file is opened.
pub(crate) fn authorize_search_rooms(
    r: &Reader,
    room: Option<&str>,
    seat: Option<&str>,
    read_any_lane: bool,
) -> Result<Vec<AuthorizedRoom>, Refusal> {
    let my_lanes = own_dm_lanes(r.store, r.seat);
    let dedup = |rooms: Vec<AuthorizedRoom>| -> Vec<AuthorizedRoom> {
        let mut seen = std::collections::BTreeSet::new();
        rooms.into_iter().filter(|a| seen.insert(a.path.clone())).collect()
    };
    let Some(raw) = room.filter(|s| !s.is_empty()) else {
        r.gate(true, read_any_lane)?;
        let mut allowed = Vec::new();
        let mut candidates = crate::search::search_rooms(r.store, None);
        // A seat can also have spoken in shared rooms, whose logs aren't in the local namespace.
        if seat.is_some() {
            if let Some(home) = crate::shared_rooms::SharedRooms::open_with_settings(r.store, r.settings) {
                for project in home.projects() {
                    candidates.extend(home.rooms_of(&project));
                }
            }
        }
        for cand in candidates {
            if let Ok(auth) = resolve_room_auth(r.store, &my_lanes, &cand) {
                if (!auth.requested.starts_with(DM_PREFIX) || auth.own_lane) && !r.his_room(&auth.target, &auth.path) {
                    allowed.push(auth);
                }
            }
        }
        return Ok(dedup(allowed));
    };
    let s = slug(raw);
    if !s.starts_with(DM_PREFIX) {
        return Ok(vec![authorize_room_read_with(r, &my_lanes, &s, read_any_lane)?]);
    }
    let keyed = dm_room(&s[DM_PREFIX.len()..]);
    let candidates = if keyed == s { vec![s.clone()] } else { vec![s.clone(), keyed] };
    let (mut own_rooms, mut other_rooms, mut first_err) = (Vec::new(), Vec::new(), None);
    for cand in candidates {
        match resolve_room_auth(r.store, &my_lanes, &cand) {
            Ok(auth) if auth.own_lane => own_rooms.push(auth),
            Ok(auth) => other_rooms.push(auth),
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if !own_rooms.is_empty() {
        r.gate(true, read_any_lane)?;
        return Ok(dedup(own_rooms));
    }
    r.gate_for(false, read_any_lane, Some(LaneAsk::Typed(s.as_str())))?;
    if other_rooms.is_empty() {
        if let Some(err) = first_err {
            return Err(crate::duty::map_err(err));
        }
    }
    Ok(dedup(other_rooms))
}

/// Authorize a `chat.pending` query and return the full authorized alias set for projection & diagnostics.
pub(crate) fn authorize_pending_seat(
    r: &Reader,
    target_seat: &str,
    read_any_lane: bool,
) -> Result<AuthorizedSeat, Refusal> {
    let caller_aliases = crate::roster::aliases_for(r.store, r.seat);
    if caller_aliases.iter().any(|a| recipient_matches(target_seat, a)) {
        let dm_lanes = caller_aliases.iter().map(|n| dm_room(n)).collect();
        return Ok(AuthorizedSeat {
            seat: target_seat.to_string(),
            aliases: caller_aliases,
            dm_lanes,
            read_any_lane,
        });
    }
    r.gate_for(false, read_any_lane, Some(LaneAsk::Typed(&dm_room(target_seat))))?;
    Ok(AuthorizedSeat::for_seat(r.store, target_seat, read_any_lane))
}

/// Filter DM-lane faults from projection diagnostics so unauthorized foreign DM lanes never leak
/// while own/aliased DM lanes, touched outbound DM rooms, and public rooms stay visible.
pub(crate) fn filter_dm_faults(
    store: &ChatStore,
    faults: &mut Vec<crate::pending::Fault>,
    authorized_dm_lanes: &std::collections::BTreeSet<String>,
    touched_rooms: &std::collections::BTreeSet<String>,
    read_any_lane: bool,
) {
    if read_any_lane {
        return;
    }
    faults.retain(|f| {
        let s = slug(&f.r#where);
        if !s.starts_with(DM_PREFIX) {
            return true;
        }
        touched_rooms.contains(&s) || dm_lane_allowed_for(store, authorized_dm_lanes, &s)
    });
}

/// ops.py read_op's field check, then _read_answer, then _fit, enforcing DM lane authorization at the read boundary.
pub fn read_op(
    r: &Reader,
    req: &Map<String, Value>,
    read_any_lane: bool,
) -> Result<Map<String, Value>, Refusal> {
    for name in ["room", "after", "recent", "id", "seat", "session", "positional"] {
        if let Some(v) = present(req, name) {
            if !v.as_str().is_some_and(|s| !s.is_empty()) {
                return Err(invalid(format!("chat.read {name} must be a non-empty string")));
            }
        }
    }
    let mut data = read_answer(r, req, read_any_lane)?;
    if !data.contains_key("room") {
        data.insert("room".into(), req.get("room").cloned().unwrap_or(Value::Null));
    }
    let lines: Vec<String> =
        data["lines"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let budget = (16usize << 20).saturating_sub(FRAME_MARGIN);
    let (kept, omitted) = fit(lines, budget);
    // A frame cut can remove bodies from any of the per-room receipts. The
    // client cannot reconstruct those boundaries; never claim the original page.
    if omitted > 0 { data.insert("receipts".into(), json!([])); }
    data.insert("lines".into(), json!(kept));
    data.insert("omitted".into(), json!(omitted));
    Ok(data)
}

/// The length of Python's `json.dumps(s)` for a string: serde's encoding, whose escapes below 0x80 are Python's, with
/// each non-ASCII character as Python's ensure_ascii writes it (\uXXXX, or a surrogate pair past the BMP).
pub fn py_json_len(s: &str) -> usize {
    let wide: usize = s.chars().filter(|c| !c.is_ascii()).map(|c| if (c as u32) < 0x10000 { 6 } else { 12 } - c.len_utf8()).sum();
    serde_json::to_string(s).map_or(0, |e| e.len()) + wide
}

/// ops.py _fit: the newest lines whose encoding fits `budget` bytes, and how many older ones were left off.
pub fn fit(lines: Vec<String>, budget: usize) -> (Vec<String>, usize) {
    let (mut used, mut keep) = (0, lines.len());
    while keep > 0 {
        used += py_json_len(&lines[keep - 1]) + 1;
        if used > budget {
            break;
        }
        keep -= 1;
    }
    (lines[keep..].to_vec(), keep)
}

/// What a leg of [`read_answer`] hands the next, or the answer the read ends with when the leg refuses.
enum Leg<T> {
    Next(T),
    End(Map<String, Value>),
}

/// What a read asked, past every refusal that reads no row: the locals ops.py `_read_answer` shared, handed leg to leg.
struct Asked<'a> {
    room: String,
    /// The room's file, pinned at authorization so no later read resolves `.dm-redirect` again.
    room_path: PathBuf,
    /// The name the room is shown under, or `dm` for a lane.
    label: String,
    /// The read is the reader's own (a room, or an own lane): only then does it move the cursor or write receipts.
    own: bool,
    session: Option<&'a str>,
    ref_id: Option<&'a str>,
    /// The lane read (`--dm`, `--seat`, a positional seat or `--room dm-*`) and whether it is the reader's own.
    lane: Option<(String, bool)>,
    /// The room as authorized: every read but `--id` pins one.
    pinned_auth: Option<AuthorizedRoom>,
    /// The lane gate already ran: `--id` into a lane that is not the reader's own.
    already_gated: bool,
    after: Option<&'a str>,
    /// `--recent` as the instant the rows must be at or past, and as the continuation spell names it.
    recent: Option<f64>,
    recent_spec: Option<String>,
    offset: Option<i64>,
    /// The project whose shared room this is.
    shared_project: Option<String>,
    /// The rows that are not for the reader's running turn; None when nothing waits.
    for_later: Option<crate::look::ForLater<'a>>,
}

/// The rows a page read chose and what it left out: the third leg's answer to the fourth and the fifth.
struct Chosen {
    total: usize,
    /// The fault of reading the room, said in the answer: never a failed read.
    fault: Option<String>,
    /// The page is the room's newest rows, fitted from the tail: no window was asked and the cursor gave no start.
    tail_fit: bool,
    /// Rows of the asked range a `--limit`/`--last` left out before the page.
    omitted: usize,
    /// Rows the asked range held, before the page cut and before the rows kept for a move.
    selected_total: usize,
    /// The chosen rows as positions into [`Source`], the rows kept for a move left out.
    selected: Vec<usize>,
    /// Chosen rows that wait for the reader's move and are not printed here.
    waiting: usize,
    /// `--limit`/`--last` as typed, and whether `--since` was typed: the inbox page asks by them.
    asked: Option<i64>,
    had_since: bool,
    prefix: Prefix,
    notes: Vec<String>,
    source: Source,
}

/// Where a page's chosen rows live: the span index's window of the room, or the whole room read and checked.
enum Source {
    Span { rows: Vec<(usize, Row)>, parents: HashMap<String, Row>, reply_counts: HashMap<String, usize> },
    Read(std::sync::Arc<Checked>),
}

impl Source {
    fn row(&self, pos: usize) -> (usize, &Row) {
        match self {
            Source::Span { rows, .. } => (rows[pos].0, &rows[pos].1),
            Source::Read(src) => (pos, &src.rows[pos]),
        }
    }
}

/// The page as the fourth leg printed it, for the fifth to answer from.
struct Shown<'a> {
    lines: Vec<String>,
    /// Each printed row with its room index and, on the first row of its run, the line it printed as.
    printed: Vec<(usize, &'a Row, Option<Line>)>,
    /// The room index the page stopped short at: the room's total when it printed all it chose.
    stop: usize,
    /// The read that continues a page that stopped short.
    next_page: String,
    notes: Vec<String>,
}

/// ops.py _read_answer: the read leg, past its argv.
pub fn read_answer(
    r: &Reader,
    req: &Map<String, Value>,
    read_any_lane: bool,
) -> Result<Map<String, Value>, Refusal> {
    let asked = match what_was_asked(r, req, read_any_lane)? {
        Leg::End(a) => return Ok(a),
        Leg::Next(asked) => asked,
    };
    if let Some(a) = one_row(r, req, &asked, read_any_lane)? {
        return Ok(a);
    }
    let chosen = match which_rows(r, req, &asked)? {
        Leg::End(a) => return Ok(a),
        Leg::Next(chosen) => chosen,
    };
    let shown = print_page(r, req, &asked, &chosen);
    Ok(the_answer(r, req, &asked, &chosen, shown))
}

/// First leg: what was asked and every refusal that reads no row, the room authorized at the read boundary.
fn what_was_asked<'a>(r: &Reader<'a>, req: &'a Map<String, Value>, read_any_lane: bool) -> Result<Leg<Asked<'a>>, Refusal> {
    let now = now_epoch();
    let room_given = present(req, "room").is_some();
    let mut room = match text(req, "room") {
        Some(room) if room_given => room.to_string(),
        _ => home_room(r, req.get("client")).map_err(|why| Refusal::with("internal_error", format!("fleet chat: the caller's checkout does not read ({why})")))?,
    };
    if flag(req, "short") && flag(req, "full") {
        return Ok(Leg::End(refused("fleet chat read: --short and --full contradict each other; pass one")));
    }
    let ref_id = text(req, "id");
    if ref_id.is_some() && (flag(req, "short") || present(req, "since").is_some() || present(req, "limit").is_some()) {
        return Ok(Leg::End(refused("fleet chat read: --id prints whole rows, so it takes no --since, --limit, --follow or --short")));
    }
    let mut label = crate::roomname::shown(r.settings, &room);
    let mut own = true;
    let session = text(req, "session");
    let named = text(req, "positional");
    let wants_lane = flag(req, "dm") || present(req, "seat").is_some();
    if room_given && wants_lane {
        return Ok(Leg::End(refused("fleet chat read: --room and --dm/--seat do not compose \u{2014} read the room without them (`--room R`), or the lane with `--dm [--seat S]`")));
    }
    if room_given && named.is_some() {
        return Ok(Leg::End(refused("fleet chat read: --room and a seat name do not compose \u{2014} read the room without it (`--room R`), or the lane with `--dm [--seat S]`")));
    }
    let lane = lane_of(r.seat, req);
    let my_lanes = own_dm_lanes(r.store, r.seat);
    let mut pinned_auth: Option<AuthorizedRoom> = None;
    let mut already_gated = false;
    if ref_id.is_none() {
        let effective = lane.as_ref().map(|l| l.0.as_str()).unwrap_or(&room);
        let auth = authorize_room_read_with(r, &my_lanes, effective, read_any_lane)?;
        if lane.is_some() {
            room = auth.target.clone();
            own = auth.own_lane;
            label = "dm".into();
        } else if auth.requested.starts_with(DM_PREFIX) {
            room = auth.target.clone();
            own = auth.own_lane;
        }
        pinned_auth = Some(auth);
    } else if let Some((lane_room, lane_own)) = &lane {
        let auth = resolve_room_auth(r.store, &my_lanes, lane_room);
        let allowed = auth.as_ref().is_ok_and(|a| a.own_lane);
        if !allowed {
            r.gate_for(false, read_any_lane, Some(LaneAsk::Typed(lane_room)))?;
            already_gated = true;
        }
        room = auth.map(|a| a.target).unwrap_or_else(|_| lane_room.clone());
        own = *lane_own || allowed;
        label = "dm".into();
    }
    if let (Some(named), false) = (named, wants_lane) {
        let lane_room = lane.as_ref().map(|l| l.0.clone()).unwrap_or_default();
        let lane_path = pinned_auth.as_ref().map(|a| a.path.clone()).unwrap_or_else(|| r.store.room_path(&lane_room));
        if !lane_path.exists() {
            let is_room = r.store.room_path(named).exists() && slug(named) == named;
            let tail = if is_room {
                format!(", and {named} is a room: fleet chat read --room {named}")
            } else {
                "; for a room: fleet chat read --room ROOM (fleet chat rooms lists them)".into()
            };
            return Ok(Leg::End(refused(format!("fleet chat read: unknown arg {named}; a positional names a seat holding a DM lane{tail}"))));
        }
    }
    let (after, recent_arg) = (text(req, "after"), text(req, "recent"));
    if after.is_some() && (present(req, "since").is_some() || ref_id.is_some()) {
        return Ok(Leg::End(refused("fleet chat: --after cannot combine with --since, --id or --follow")));
    }
    let mut recent: Option<f64> = None;
    let mut recent_spec: Option<String> = None;
    if let Some(spec) = recent_arg {
        if ref_id.is_some() {
            return Ok(Leg::End(refused("fleet chat: --recent cannot combine with --id or --follow")));
        }
        match since_secs(spec, now).map(|s| now as f64 - s).filter(|v| v.is_finite()) {
            Some(at) => {
                recent = Some(at);
                recent_spec = Some(epoch_ts(at.floor() as i64));
            }
            None => {
                return Ok(Leg::End(refused("fleet chat: --recent wants a duration with units (30m, 2h, 7d) or an ISO UTC instant; --since N is a zero-based room-row offset")));
            }
        }
    }
    let offset = match integer(req, "offset", "fleet chat: --offset wants a nonnegative integer byte offset", 0) { Ok(v) => v, Err(a) => return Ok(Leg::End(a)) };
    let recovering = offset.is_some() || present(req, "artifact").is_some() || present(req, "reviewed-tip").is_some();
    let artifact_refused = |s: &str| {
        let mut a = refused(s);
        a.insert("receipts".into(), json!([]));
        Leg::End(a)
    };
    if recovering && (ref_id.is_none() || !flag(req, "full")) {
        return Ok(artifact_refused("fleet chat: --offset/--artifact/--reviewed-tip require --id and --full"));
    }
    if present(req, "reviewed-tip").is_some() && present(req, "artifact").is_none() {
        return Ok(artifact_refused("fleet chat: --reviewed-tip verifies --artifact; it is not a search"));
    }
    if present(req, "output").is_some_and(|v| !v.is_string()) {
        return Err(invalid("output must be a path string"));
    }
    if present(req, "artifact").is_some() && present(req, "output").is_none() {
        return Ok(artifact_refused("fleet chat: --artifact exact reads name --output PATH; verification exports the row once it matches"));
    }
    if present(req, "output").is_some() && present(req, "artifact").is_none() {
        return Ok(artifact_refused("fleet chat: --output requires --artifact and a verified exact row"));
    }
    let shared_project = (!room.starts_with(DM_PREFIX)).then(|| crate::shared_rooms::project_for(r.settings, &room)).flatten();
    if let Some(why) = shared_project.as_deref().and_then(|project| crate::shared_rooms::SharedRooms::for_store(r.store).shut(project)) {
        return Ok(Leg::End(refused(format!("fleet chat: {why}"))));
    }
    let for_later = crate::look::ForLater::of(r.store, r.settings, r.seat);
    let room_path = pinned_auth.as_ref().map(|a| a.path.clone()).unwrap_or_else(|| r.store.room_path(&room));
    if text(req, "seq").is_some() && ref_id.is_some() {
        return Ok(Leg::End(refused("fleet chat read: --seq prints one row by its printed number, so it takes no --id, --since, --limit, --last, --after, --recent, --follow or --short")));
    }
    Ok(Leg::Next(Asked { room, room_path, label, own, session, ref_id, lane, pinned_auth, already_gated, after, recent, recent_spec, offset, shared_project, for_later }))
}

fn one_row(r: &Reader, req: &Map<String, Value>, ask: &Asked, read_any_lane: bool) -> Result<Option<Map<String, Value>>, Refusal> {
    if let Some(id) = ask.ref_id {
        return read_row(r, id, flag(req, "full"), ask.own, ask.offset, present(req, "artifact").is_some(), read_any_lane, ask.already_gated, flag(req, "json")).map(Some);
    }
    let Asked { room, label, own, pinned_auth, shared_project, for_later, .. } = ask;
    let own = *own;
    let Some(spec) = text(req, "seq") else { return Ok(None) };
    if flag(req, "short") || present(req, "since").is_some() || present(req, "limit").is_some() || present(req, "last").is_some() || present(req, "after").is_some() || present(req, "recent").is_some() {
        return Ok(Some(refused("fleet chat read: --seq prints one row by its printed number, so it takes no --id, --since, --limit, --last, --after, --recent, --follow or --short")));
    }
    let n = match py_int(spec) {
        Some(n) if n >= 1 => n as usize,
        _ => return Ok(Some(refused(format!("fleet chat read: --seq wants a positive integer — the row number `fleet chat read` prints beside the row (`--since N` is the zero-based offset instead); got {spec:?}")))),
    };
    let src = match (shared_project, pinned_auth) {
        (Some(project), _) => crate::shared_rooms::SharedRooms::for_store(r.store).read_checked_room(project, &room),
        (None, Some(auth)) => read_checked_path_render(r.store, &auth.path),
        (None, None) => read_checked_render(r.store, &room),
    };
    let total = src.total();
    if n > total {
        return Ok(Some(refused(format!(
            "fleet chat read: --seq {n} is past {label}'s last row ({total}); the rows run 1..={total} — replay deliberately with --since 0 or inspect the newest with --last N"
        ))));
    }
    let i = n - 1;
    let here = &src.rows[i];
    if let Some(said) = for_later.as_ref().filter(|kept| !kept.moves() && kept.keeps(here)).map(|kept| kept.said_first()) {
        return Ok(Some(if flag(req, "json") { answer(Vec::new(), vec![said], 0) } else { answer(vec![said], Vec::new(), 0) }));
    }
    let refs = src.refs();
    let idx = Index::of(&refs);
    let use_idx = if own { idx.for_read(here, for_later.as_ref()) } else { None };
    let prefix = Prefix::of(&refs);
    let v = r.verifier();
    let run = [(i, here)];
    let line = cut_line(&run, &prefix, use_idx, run_line(&run, &prefix, use_idx, &v), flag(req, "full"), r.settings, &v);
    let shown = if room.starts_with(DM_PREFIX) { "dm".to_string() } else { crate::roomname::shown(r.settings, room.as_str()) };
    let mut out = format!("fleet chat [{shown}] {}", line.text);
    const FULL_WRAP_COLS: usize = 160;
    if flag(req, "full") && !line.partial {
        out = crate::render::wrap(&out, FULL_WRAP_COLS);
    }
    let printed = vec![(i, here, Some(Line { text: out.clone(), partial: line.partial }))];
    // Read by its number it is shown, but not handed over: after the move it comes as if never read.
    let first = for_later.as_ref().filter(|kept| kept.keeps(here)).map(|kept| kept.said_first());
    let receipts = if own && first.is_none() {
        vec![json!({"room": room, "receipt": receipt(&printed), "whole_ids": vec![here.get("id").cloned().unwrap_or(Value::Null)]})]
    } else {
        Vec::new()
    };
    let (lines, notes) = if flag(req, "json") {
        (vec![json_row(&room, here).to_string()], first.into_iter().collect())
    } else {
        (first.into_iter().chain([out]).collect(), Vec::new())
    };
    let mut a = answer(lines, notes, 0);
    a.insert("receipts".into(), Value::Array(receipts));
    Ok(Some(a))
}

/// Third leg: which rows a page prints and what it leaves out. The window asked, the cursor read, the one read of
/// the room (the span index's window, else the whole file), and the notes on what is not printed.
fn which_rows(r: &Reader, req: &Map<String, Value>, ask: &Asked) -> Result<Leg<Chosen>, Refusal> {
    let Asked { room, own, session, lane, pinned_auth, after, recent, room_path, shared_project, for_later, .. } = ask;
    let (own, session, after, recent) = (*own, *session, *after, *recent);
    let since = match integer(req, "since", "fleet chat: --since wants a nonnegative integer room-row offset, not minutes; use --recent 30m for time or catchup for unread delivery", 0) { Ok(v) => v, Err(a) => return Ok(Leg::End(a)) };
    let mut limit: Option<i64> = None;
    for name in ["limit", "last"] {
        let sentence = format!("fleet chat: --{name} wants a positive integer (the NEWEST N rows; for everything since an offset, --since N is the route)");
        let got = match integer(req, name, &sentence, 1) { Ok(v) => v, Err(a) => return Ok(Leg::End(a)) };
        let Some(got) = got else { continue };
        if let Some(had) = limit.filter(|had| *had != got) {
            return Ok(Leg::End(refused(format!("fleet chat: --limit and --last disagree ({had} vs {got})"))));
        }
        limit = Some(got);
    }
    let asked = limit;
    let mut limit = limit.map(|l| l as usize);
    if lane.is_some() && limit.is_none() && since.is_none() && after.is_none() && recent.is_none() {
        limit = Some(DM_DEFAULT_LAST);
    }
    let had_since = since.is_some();
    let mut since = since.unwrap_or(0) as usize;
    let need_cursor = lane.is_none() && limit.is_none() && !had_since && after.is_none() && recent.is_none();
    // cursor.py _cursor_checked: the row, proven absence, or the fault — an unreadable cursor is
    // UNKNOWN (check_no_cursor stays false and the fault rides the answer), never "no cursor".
    let (cursor_row, cursor_fault) = if need_cursor { cursor_checked(r, room, session) } else { (None, None) };
    let anchor_opt = if need_cursor && own { cursor_row.as_ref().and_then(cursor_anchor) } else { None };
    let check_no_cursor = need_cursor && !r.settings.flag("chat.lean") && cursor_row.is_none() && cursor_fault.is_none();
    let span_view = shared_project.is_none().then(|| {
        crate::span_index::read_window_for_display_path(room_path, &crate::span_index::WindowQuery {
            after, since, had_since, limit, recent, is_dm_lane: lane.is_some(), cursor_anchor: anchor_opt.as_deref(),
            check_no_cursor, room_default_last: ROOM_DEFAULT_LAST, max_forward_rows: crate::render::FULL_LINES + 1,
        })
    }).and_then(|read| read.ok().flatten());
    let mut chosen = if let Some(view) = span_view {
        if let Some(reason) = view.after_error {
            return Ok(Leg::End(refused(format!("fleet chat: --after continuation unavailable ({reason}); reset required, nothing printed or consumed. Read the room deliberately with --since 0 (budgeted pages), or inspect only its newest rows with --limit N; that is not a complete unread recovery."))));
        }
        if view.since_past_total {
            return Ok(Leg::End(nothing_printed(format!("fleet chat: --since {} is past room {room}'s last row ({}); reset required, nothing printed or consumed. Replay deliberately with --since 0 (budgeted pages), or inspect only the newest rows with --last N (omit --since; --limit N is equivalent). A retained exact row id continues with --after ID.", view.since, view.total), view.total, &view.fault)));
        }
        if view.no_cursor_refusal {
            return Ok(Leg::End(nothing_printed(format!("fleet chat: room {room} holds no delivery cursor for this reader, and this read cannot tell a lost cursor from a first read; nothing printed. Replay it deliberately: `--since 0` prints the room from the top, or `--last N` the newest N rows."), view.total, &view.fault)));
        }
        Chosen { total: view.total, fault: view.fault, tail_fit: view.tail_fit, omitted: view.omitted, selected_total: view.selected_total, selected: (0..view.selected.len()).collect(),
                 waiting: 0, asked, had_since, prefix: view.prefix, notes: Vec::new(), source: Source::Span { rows: view.selected, parents: view.parents, reply_counts: view.reply_counts } }
    } else {
        let src = match (shared_project, pinned_auth) {
            (Some(project), _) => crate::shared_rooms::SharedRooms::for_store(r.store).read_checked_room(project, &room),
            (None, Some(auth)) => crate::rows::read_checked_path_render(r.store, &auth.path),
            (None, None) => read_checked_render(r.store, &room),
        };
        let total = src.total();
        let fault = src.fault.clone();
        if let Some(anchor) = after {
            // The printed short id is a prefix: exact matches win, else a unique prefix of 4+ chars.
            let exact = src.matching(anchor);
            let matches = if exact.is_empty() { src.matching_prefix(anchor) } else { exact };
            if fault.is_some() || matches.len() != 1 {
                let reason = fault.clone().unwrap_or_else(|| if matches.is_empty() { "anchor absent".into() } else { "anchor ambiguous".into() });
                return Ok(Leg::End(refused(format!("fleet chat: --after continuation unavailable ({reason}); reset required, nothing printed or consumed. Read the room deliberately with --since 0 (budgeted pages), or inspect only its newest rows with --limit N; that is not a complete unread recovery."))));
            }
            since = matches[0] + 1;
        }
        if since > total {
            return Ok(Leg::End(nothing_printed(format!("fleet chat: --since {since} is past room {room}'s last row ({total}); reset required, nothing printed or consumed. Replay deliberately with --since 0 (budgeted pages), or inspect only the newest rows with --last N (omit --since; --limit N is equivalent). A retained exact row id continues with --after ID."), total, &fault)));
        }
        let mut tail_fit = false;
        if need_cursor && total > 0 {
            let cursor_since = anchor_opt.and_then(|a| { let m = src.matching(&a); (m.len() == 1).then(|| m[0] + 1) });
            match cursor_since {
                Some(at) if at < total => since = at,
                _ if check_no_cursor && ack_runs(&src.rows.iter().enumerate().collect::<Vec<_>>()).len() > crate::render::FULL_LINES => {
                    return Ok(Leg::End(nothing_printed(format!("fleet chat: room {room} holds no delivery cursor for this reader, and this read cannot tell a lost cursor from a first read; nothing printed. Replay it deliberately: `--since 0` prints the room from the top, or `--last N` the newest N rows."), total, &fault)));
                }
                _ => { limit = Some(ROOM_DEFAULT_LAST); tail_fit = true; }
            }
        }
        // read.py Whole.window
        let mut sel: Vec<usize> = (since.min(total)..total).collect();
        if let Some(at) = recent {
            sel.retain(|&i| src.rows[i].get("ts").and_then(Value::as_str).and_then(parse_ts_epoch).is_some_and(|t| t as f64 >= at));
        }
        let omitted = limit.map_or(0, |l| sel.len().saturating_sub(l));
        if let Some(l) = limit {
            let cut = sel.len().saturating_sub(l);
            sel.drain(..cut);
        }
        let refs = src.refs();
        Chosen { total, fault, tail_fit, omitted, selected_total: sel.len(), selected: sel, waiting: 0, asked, had_since, prefix: Prefix::of(&refs), notes: Vec::new(), source: Source::Read(src) }
    };
    chosen.waiting = chosen.selected.len();
    if let Some(kept) = for_later {
        chosen.selected.retain(|&pos| !kept.keeps(chosen.source.row(pos).1));
    }
    chosen.waiting -= chosen.selected.len();
    if let Some(f) = &cursor_fault {
        let said = format!("cursor-{}", f.reason);
        chosen.fault = Some(chosen.fault.map_or_else(|| said.clone(), |had| format!("{had}; {said}")));
        chosen.notes.push(format!(
            "fleet chat: this reader's delivery cursor does not read ({}); the page below cannot prove what was already seen",
            f.reason
        ));
    }
    if after.is_some() && chosen.omitted > 0 {
        let flags: Vec<String> = ["limit", "last"].iter().filter(|f| present(req, f).is_some()).map(|f| format!("--{f}")).collect();
        let flags = flags.join(" and ");
        chosen.notes.push(format!("fleet chat: rows after the anchor omitted by {flags}: {}; this is newest-only inspection, not complete continuation. To continue without that gap, omit {flags}.", chosen.omitted));
    }
    Ok(Leg::Next(chosen))
}

/// Fourth leg: the chosen rows as the page prints them, each run rendered, told and cut to the budget; the rows it
/// printed, which the cursor and the receipts are made of; and for an own read the delivery cursor moved past them
/// ([`remember`]). Where the page stopped short, the read that continues it.
fn print_page<'a>(r: &Reader, req: &Map<String, Value>, ask: &Asked, chosen: &'a Chosen) -> Shown<'a> {
    let Asked { room, room_path, own, session, recent_spec, for_later, .. } = ask;
    let (own, session) = (*own, *session);
    let total = chosen.total;
    let mut notes: Vec<String> = Vec::new();
    let selected: Vec<(usize, &Row)> = chosen.selected.iter().map(|&pos| chosen.source.row(pos)).collect();
    let idx = match &chosen.source {
        Source::Span { parents, reply_counts, .. } => Index::sparse(parents.iter().map(|(k, v)| (k.clone(), v)).collect(), reply_counts.clone()),
        Source::Read(src) => Index::of(&src.refs()),
    };
    let prefix = &chosen.prefix;
    let v = r.verifier();
    let mut page = Budget::new(r.settings);
    let mut lines: Vec<String> = Vec::new();
    let mut printed: Vec<(usize, &Row, Option<Line>)> = Vec::new();
    let full = flag(req, "full");
    let mut stop = total;
    let mut next_page = String::new();
    let runs = ack_runs(&selected);
    let told = crate::ownerread::Told::of(r.store);
    let cite_at = cite_root(r, req, room);
    let mut cites = CitationNotes::new(cite_at.as_deref());
    let owed = reads_short(r, req).then(|| Owed::of(r, room, room_path, session));
    let shortened = std::cell::RefCell::new(BTreeSet::new());
    let render = |run: &[(usize, &Row)]| {
        let use_idx = idx.for_read(run[0].1, for_later.as_ref());
        if let Some(mut line) = owed.as_ref().filter(|o| !o.keeps(run[0].1)).and_then(|_| short_line(run, &prefix, use_idx, &v)) {
            shortened.borrow_mut().insert(run[0].0);
            if let [(_, row)] = run { tell(r, &told, room, row, &mut line.text); }
            return line;
        }
        let rendered = run_line(run, &prefix, use_idx, &v);
        let mut line = cut_line(run, &prefix, use_idx, rendered, full, r.settings, &v);
        if let [(_, row)] = run { tell(r, &told, room, row, &mut line.text); }
        line
    };
    if chosen.tail_fit {
        let mut kept = Vec::new();
        for run in runs.iter().rev() {
            let mut line = render(run);
            append_citation_note(&mut line, run, &mut cites);
            if !page.admit(&line.text) {
                break;
            }
            kept.push((run, line));
        }
        for (run, line) in kept.into_iter().rev() {
            lines.push(line.text.clone());
            for (k, (i, m)) in run.iter().enumerate() {
                printed.push((*i, *m, (k == 0).then(|| line.clone())));
            }
        }
        if printed.len() < total {
            notes.push(format!("fleet chat: showing newest {} of {total} rows in {room} (--since 0 replays, --last N shows N)", printed.len()));
        }
    } else {
        for run in &runs {
            let mut line = render(run);
            append_citation_note(&mut line, run, &mut cites);
            if !page.admit(&line.text) {
                stop = run[0].0;
                break;
            }
            lines.push(line.text.clone());
            for (k, (i, m)) in run.iter().enumerate() {
                printed.push((*i, *m, (k == 0).then(|| line.clone())));
            }
        }
    }
    // After the page is chosen, for a tail is chosen from its end.
    let mut said: HashMap<String, String> = HashMap::new();
    for (line, (_, row, shown)) in lines.iter_mut().zip(printed.iter_mut().filter(|p| p.2.is_some())) {
        let Some(shown) = shown.as_mut().filter(|l| !l.partial) else { continue };
        let Some((paragraph, short)) = crate::render::said_above(r.settings, row) else { continue };
        if let Some(first) = said.get(&paragraph) {
            shown.text = shown.text.replacen(&crate::render::shown(r.settings, row), &short(first), 1);
            line.clone_from(&shown.text);
        } else if let Some(id) = Some(field(row, "id", "")).filter(|id| is_row_id(id)) {
            said.insert(paragraph, id.chars().take(crate::render::ID_SHOWN).collect());
        }
    }
    if own {
        remember(r, room, prefix, &printed, session);
    }
    if stop < total {
        let previous = printed.last().map(|p| field(p.1, "id", "")).filter(|p| is_row_id(p));
        let continuation = match previous { Some(id) => vec!["--after".to_string(), id], None => vec!["--since".to_string(), stop.to_string()] };
        let dm_seat = text(req, "seat").or(text(req, "positional"));
        let mut spell: Vec<String> = vec!["fleet".into(), "chat".into(), "read".into()];
        if room.starts_with(DM_PREFIX) && (own || dm_seat.is_some()) {
            spell.push("--dm".into());
            if let Some(s) = dm_seat {
                spell.extend(["--seat".into(), s.to_string()]);
            }
        } else {
            spell.extend(["--room".into(), room.clone()]);
        }
        if full {
            spell.push("--full".into());
        }
        spell.extend(continuation);
        if let Some(spec) = &recent_spec {
            spell.extend(["--recent".into(), spec.clone()]);
        }
        let left = chosen.selected_total.saturating_sub(printed.len() + chosen.waiting);
        next_page = spell.join(" ");
        lines.push(page.more(left, "row", &next_page));
    }
    let cut = printed.iter().filter(|(i, _, line)| line.is_some() && shortened.borrow().contains(i)).count();
    if cut > 0 {
        lines.push(format!(
            "fleet chat: {cut} row{} cut at {SHORT_CHARS} characters (\u{2026} [+K chars]); fleet chat read --id <id> --full prints one whole",
            if cut == 1 { "" } else { "s" }
        ));
    }
    Shown { lines, printed, stop, next_page, notes }
}

fn the_answer(r: &Reader, req: &Map<String, Value>, ask: &Asked, chosen: &Chosen, page: Shown<'_>) -> Map<String, Value> {
    let (room, own, label, lane, after, recent) = (&ask.room, ask.own, &ask.label, &ask.lane, ask.after, ask.recent);
    let Shown { mut lines, printed, stop, next_page, notes: page_notes } = page;
    let (total, selected_total, waiting) = (chosen.total, chosen.selected_total, chosen.waiting);
    let mut notes = chosen.notes.clone();
    notes.extend(page_notes);
    let with = |mut a: Map<String, Value>, extra: &[(&str, Value)]| {
        for (k, v) in extra {
            a.insert((*k).into(), v.clone());
        }
        a
    };
    // ops.py _read_answer: your own lane, read with no page, is your inbox (inbox.rs).
    if lane.is_some() && own && !chosen.had_since && after.is_none() && recent.is_none() {
        let mut spell = "fleet chat read --dm".to_string();
        if let Some(s) = text(req, "seat") {
            spell = format!("{spell} --seat {}", crate::locate::py_quote(s));
        }
        let shown: std::collections::BTreeMap<String, Line> = printed.iter().filter_map(|(_, m, line)| line.clone().map(|l| (field(m, "id", ""), l))).collect();
        let view = crate::pending::Pending { store: r.store, settings: r.settings };
        let (mut lines, mut whole) = view.inbox_shown(r.seat, &shown, flag(req, "full"), chosen.asked, &spell, ask.for_later.as_ref(), &|room| r.shut(room));
        let as_json = flag(req, "json");
        if as_json {
            lines = printed.iter().map(|(_, m, _)| json_row(room, m).to_string()).collect();
            notes.extend(ask.for_later.as_ref().and_then(|kept| kept.said(waiting)));
        }
        // Keep the cursor receipt separate from what the inbox actually displayed.
        let mut lane = receipt(&printed);
        lane["inbox"] = json!(true);
        let mut receipts = vec![json!({"room":room, "receipt":lane, "whole_ids":whole.remove(room).unwrap_or_default()})];
        if !as_json {
            receipts.extend(whole.into_iter().map(|(room, ids)| {
                let mut receipt = crate::delivery::exact_receipt(true);
                receipt.insert("inbox".into(), json!(true));
                json!({"room":room, "receipt":receipt, "whole_ids":ids})
            }));
        }
        let receipts = Value::Array(receipts);
        return with(answer(lines, notes, 0), &[("total", json!(total)), ("fault", json!(chosen.fault)), ("room", json!(room)), ("receipts", receipts)]);
    }
    if chosen.selected.is_empty() && waiting == 0 {
        lines.push(if ask.shared_project.is_some() && chosen.fault.is_none() {
            format!("fleet chat [{label}]: nobody has written here yet \u{2014} post one: fleet chat post --room {room} <text>")
        } else {
            empty_room_line(r.store, room, label, total > 0)
        });
    }
    if flag(req, "json") {
        let mut rows: Vec<Value> = printed.iter().map(|(_, m, _)| json_row(room, m)).collect();
        if stop < total {
            let left = selected_total.saturating_sub(printed.len() + waiting);
            rows.push(json!({"unprinted": left, "next": next_page}));
        }
        lines = rows.into_iter().map(|o| o.to_string()).collect();
    }
    if let Some(said) = ask.for_later.as_ref().and_then(|kept| kept.said(waiting)) {
        if flag(req, "json") { notes.push(said) } else { lines.insert(0, said) }
    }
    let receipts = if own { json!([{"room": room, "receipt": receipt(&printed)}]) } else { json!([]) };
    with(answer(lines, notes, 0), &[("total", json!(total)), ("fault", json!(chosen.fault)), ("room", json!(room)), ("receipts", receipts)])
}

/// One row as `fleet chat read --json` answers it: its id, the room, who said it, when, its words, what it replies to and
/// whom its lead acts on. The row's own fields, nothing inferred from how they render.
fn json_row(room: &str, m: &Row) -> Value {
    let text = field(m, "text", "");
    let (act, fyi) = crate::address::lead_act_fyi(fleetd_infra::chat_lead::heard(m).unwrap_or_default());
    json!({"id": field(m, "id", ""), "room": room, "from": field(m, "from", ""), "at": field(m, "ts", ""),
           "text": text, "reply-to": m.get("reply_to").cloned().unwrap_or(Value::Null), "acts": {"act": act, "fyi": fyi}})
}

/// parts/short.py mode: `--short` asks, `--full` refuses, and with neither an agent of a family chat.short_read_families names
/// reads short, `*` naming every one. The client sends the family its launch stamped; a person at a terminal has none. `--json`
/// is a program's and is never shortened by itself. It chooses a rendering and authorizes nothing.
fn reads_short(r: &Reader, req: &Map<String, Value>) -> bool {
    if flag(req, "short") || flag(req, "full") { return flag(req, "short"); }
    let family = req.get("client").and_then(|c| c.get("family")).and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    let named = r.settings.words("chat.short_read_families");
    !family.is_empty() && !flag(req, "json") && named.iter().any(|w| w == "*" || *w == family)
}

/// parts/short.py keeper: which rows a short read still prints whole. A row owed to the reader, an owner's row and a row the
/// wake cursor holds are never cut, and an input that does not read keeps every row.
struct Owed<'a> {
    r: &'a Reader<'a>,
    room: &'a str,
    scope: crate::deliverable::Scope,
    /// The ids of the held rows, or None when every row is kept: a DM lane, or a cursor or hold that does not read.
    held: Option<BTreeSet<String>>,
}

impl<'a> Owed<'a> {
    fn of(r: &'a Reader<'a>, room: &'a str, path: &Path, session: Option<&str>) -> Self {
        let held = if room.starts_with(DM_PREFIX) { None } else {
            match crate::cursor::checked(r.store, room, r.seat, session, true) {
                (_, Some(_)) => None,
                (wake, None) => held_ids(path, wake.as_ref()).ok(),
            }
        };
        Self { r, room, scope: crate::delivery::seat_scope(r.store, r.seat), held }
    }

    fn keeps(&self, m: &Row) -> bool {
        let Some(held) = &self.held else { return true };
        crate::render::truthy(m.get("dm"))
            || m.get("origin").and_then(Value::as_str).is_some_and(|o| crate::owneraway::OWNER_RAILS.contains(&o))
            || held.contains(&field(m, "id", ""))
            || crate::deliverable::deliverable(self.r.settings, m, self.r.seat, self.room, &self.scope, true, false)
    }
}

/// The ids of the rows a wake cursor holds, read at their offsets in the room's file. A hold that names no row there (the
/// file was replaced, or the offset is inside a row) is an error, never an absent hold.
fn held_ids(path: &Path, wake: Option<&Value>) -> std::io::Result<BTreeSet<String>> {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let Some(held) = wake.and_then(|w| w.get("held")).and_then(Value::as_array).filter(|h| !h.is_empty()) else {
        return Ok(BTreeSet::new());
    };
    let unknown = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
    let at = file.metadata()?;
    let mut file = BufReader::new(file);
    held.iter().map(|token| {
        let (dev, ino, start) = token.as_str().and_then(crate::cursor::occurrence_parts).ok_or_else(unknown)?;
        if (dev, ino) != (at.dev(), at.ino()) { return Err(unknown()); }
        file.seek(SeekFrom::Start(start))?;
        let mut line = Vec::new();
        file.read_until(b'\n', &mut line)?;
        let row: Row = serde_json::from_slice(&line)?;
        Ok(field(&row, "id", ""))
    }).collect()
}

fn cursor_checked(r: &Reader, room: &str, session: Option<&str>) -> (Option<Map<String, Value>>, Option<crate::cursor::Fault>) {
    let (row, fault) = crate::cursor::checked(r.store, room, r.seat, session, false);
    (row.and_then(|v| v.as_object().cloned()), fault)
}

/// The row id this reader's delivery cursor stands after (ops.py: `cursor.cursor_row(cur)[1] or cur.get("rid")`).
fn cursor_anchor(cur: &Map<String, Value>) -> Option<String> {
    let row = cur.get("row").and_then(Value::as_str).filter(|s| !s.is_empty());
    row.or_else(|| cur.get("rid").and_then(Value::as_str).filter(|s| !s.is_empty())).map(str::to_string)
}

/// ops.py read_row: one or more canonical rows by id (`fleet chat read --id`).
/// Authorizes every located DM row once here (eliminating double `locate_rows`), permitting own/aliased
/// lanes and the caller's own sent DM rows, and enforcing `chat.read_any_lane` under `identity_enforcement`.
#[allow(clippy::too_many_arguments)]
fn read_row(
    r: &Reader,
    refs: &str,
    full: bool,
    own: bool,
    offset: Option<i64>,
    artifact: bool,
    read_any_lane: bool,
    already_gated: bool,
    as_json: bool,
) -> Result<Map<String, Value>, Refusal> {
    let ids: Vec<String> = refs.split(',').map(str::to_string).collect();
    if (offset.is_some() || artifact) && ids.len() != 1 {
        return Ok(refused("fleet chat: exact recovery reads one row; pass a single --id"));
    }
    let (mut lines, mut notes, mut rc) = (Vec::new(), Vec::new(), 0);
    let mut full = full;
    if full && ids.len() > 1 { notes.push(format!("fleet chat read: --full prints ONE row whole; a list of {} ids prints each row cut at {} chars", ids.len(), crate::render::READ_ROW_CHARS)); full = false; }
    let located = crate::locate::locate_rows_for_seat(r.store, &ids, "read --id", r.seat);
    let mut found: Vec<(String, String)> = Vec::new();
    for got in located {
        match got {
            Err(why) => {
                notes.push(format!("fleet chat: {why}"));
                rc = 1;
            }
            Ok((id, room)) => found.push((id, room)),
        }
    }
    let aliases = crate::roster::aliases_for(r.store, r.seat);
    let my_lanes: std::collections::BTreeSet<String> = aliases.iter().map(|n| dm_room(n)).collect();
    // The lanes whose rows this reader may read: his private words are shown to nobody else.
    let may = |room: &str| read_any_lane || dm_lane_allowed_for(r.store, &my_lanes, room);
    let located = resolve_rows(r, &found, &aliases, &my_lanes);
    if !already_gated {
        let his = located.items.iter().any(|(_, room, path, _)| r.his_room(room, path));
        let foreign = located.items.iter().any(|item| !item.3);
        r.gate_for(!located.any_foreign && !his, read_any_lane, if foreign { Some(LaneAsk::Found) } else { None })?;
    }
    let v = r.verifier();
    let for_later = crate::look::ForLater::of(r.store, r.settings, r.seat);
    let mut page = Budget::new(r.settings);
    let mut printed: Vec<(String, usize, Row, Line, bool)> = Vec::new();
    let mut left: Vec<String> = Vec::new();
    let not_served = || {
        let mut a = refused("fleet chat: exact artifact recovery is not served by this resident yet; read the row with --full");
        a.insert("receipts".into(), json!([]));
        a
    };
    for (k, (id, room, path, own_room)) in located.items.iter().enumerate() {
        let key = (path.clone(), id.clone());
        let (i, here, line) = if let Some(view) = located.span_views.get(&key) {
            let mut parent_refs: HashMap<String, &Row> = HashMap::new();
            if let Some((pid, prow)) = &view.parent { parent_refs.insert(pid.clone(), prow); }
            let mut reply_counts = HashMap::new();
            if view.reply_count > 0 { reply_counts.insert(id.clone(), view.reply_count); }
            let idx = Index::sparse(parent_refs, reply_counts);
            let here = &view.row;
            let use_idx = if *own_room { idx.for_read(here, for_later.as_ref()) } else { None };
            let line = match row_line(r, &v, full, offset, view.index, id, here, &view.prefix, use_idx) { Ok(line) => line, Err(a) => return Ok(a) };
            (view.index, here.clone(), line)
        } else {
            let Some(src) = located.reads.get(path) else { notes.push(format!("fleet chat: row {id} left {room} between two reads; run it again")); rc = 1; continue; };
            let Some(i) = src.rows.iter().position(|m| m.get("id").and_then(Value::as_str) == Some(id.as_str())) else { notes.push(format!("fleet chat: row {id} left {room} between two reads; run it again")); rc = 1; continue; };
            if artifact {
                return Ok(not_served());
            }
            let refs = src.refs();
            let idx = Index::of(&refs);
            let prefix = Prefix::of(&refs);
            let here = &src.rows[i];
            let use_idx = if *own_room { idx.for_read(here, for_later.as_ref()) } else { None };
            let line = match row_line(r, &v, full, offset, i, id, here, &prefix, use_idx) { Ok(line) => line, Err(a) => return Ok(a) };
            (i, here.clone(), line)
        };
        if artifact {
            return Ok(not_served());
        }
        let kept = for_later.as_ref().filter(|kept| kept.keeps(&here));
        if let Some(kept) = kept.filter(|kept| !kept.moves()) {
            if as_json { notes.push(kept.said_first()) } else { lines.push(kept.said_first()) }
            continue;
        }
        let shown = if room.starts_with(DM_PREFIX) { "dm".to_string() } else { crate::roomname::shown(r.settings, room.as_str()) };
        let mut out = format!("fleet chat [{shown}] {}", line.text);
        tell(r, &crate::ownerread::Told::of(r.store), room, &here, &mut out);
        const FULL_WRAP_COLS: usize = 160;
        if full && !line.partial {
            out = crate::render::wrap(&out, FULL_WRAP_COLS);
        }
        if !page.admit(&out) {
            left = located.items[k..].iter().map(|(id, _, _, _)| id.clone()).collect();
            break;
        }
        if as_json {
            notes.extend(kept.map(|kept| kept.said_first()));
            lines.push(json_row(room, &here).to_string());
        } else {
            lines.extend(kept.map(|kept| kept.said_first()));
            lines.push(out.clone());
        }
        // The proof brings the owner's words from where he said them, which a key that only reads is not shown.
        if let Some(proof) = (offset.is_none() && !r.only_reads).then(|| crate::ownerproof::shown(r.store, r.settings, &here, &may)).flatten() {
            let proof = if full { crate::render::wrap(&proof, FULL_WRAP_COLS) } else { proof };
            // One row's proof is always printed; in a list it takes its place in the page as a row does.
            if located.items.len() == 1 || page.admit(&proof) {
                if as_json { notes.push(proof) } else { lines.push(proof) }
            } else {
                notes.push(format!("fleet chat: {id} quotes the owner; fleet chat read --id {id} prints the proof"));
            }
        }
        printed.push((room.clone(), i, here.clone(), Line { text: out, partial: line.partial }, *own_room && kept.is_none()));
    }
    if !left.is_empty() {
        let next = format!("fleet chat read --id {}", left.join(","));
        lines.push(if as_json { json!({"unprinted": left.len(), "next": format!("{next} --json")}).to_string() } else { page.more(left.len(), "row", &next) });
    }
    let texts: Vec<Option<&str>> = printed.iter().map(|p| Some(p.3.text.as_str())).collect();
    let shown = &printed[..whole(&texts)];
    let mut receipts = Vec::new();
    if own {
        for p in shown { crate::delivery::hand_outside(r.store, r.settings, r.seat, &p.0, [&p.2], false, false); }
        let mut rooms: Vec<&String> = printed.iter().filter(|p| p.4).map(|p| &p.0).collect();
        rooms.sort();
        rooms.dedup();
        for room in rooms {
            let here: Vec<(usize, &Row, Option<Line>)> =
                shown.iter().filter(|p| p.4 && &p.0 == room).map(|p| (p.1, &p.2, Some(p.3.clone()))).collect();
            let whole_ids: Vec<Value> = shown
                .iter()
                .filter(|p| p.4 && &p.0 == room && !p.3.partial)
                .map(|p| p.2.get("id").cloned().unwrap_or(Value::Null))
                .collect();
            receipts.push(json!({"room": room, "receipt": receipt(&here), "whole_ids": whole_ids}));
        }
    }
    let mut a = answer(lines, notes, rc);
    a.insert("receipts".into(), Value::Array(receipts));
    Ok(a)
}

/// What [`resolve_rows`] hands read_row: each located id with its room, its file and whether its lane is the reader's
/// own, the span views and the whole reads opened on the way, and whether any row sits in a foreign lane (the gate hears).
struct Located {
    items: Vec<(String, String, std::path::PathBuf, bool)>,
    any_foreign: bool,
    span_views: std::collections::BTreeMap<(std::path::PathBuf, String), crate::span_index::SingleRowView>,
    reads: std::collections::BTreeMap<std::path::PathBuf, std::sync::Arc<Checked>>,
}

/// read_row's resolution of the located ids: the row's file, one span view or one whole read per file, and whether
/// a DM row outside the reader's own lanes was written by the reader (else it is the foreign lane the gate refuses).
fn resolve_rows(
    r: &Reader,
    found: &[(String, String)],
    aliases: &std::collections::BTreeSet<String>,
    my_lanes: &std::collections::BTreeSet<String>,
) -> Located {
    let mut span_views: std::collections::BTreeMap<(std::path::PathBuf, String), crate::span_index::SingleRowView> = Default::default();
    let mut span_missing: std::collections::BTreeSet<(std::path::PathBuf, String)> = Default::default();
    let mut reads: std::collections::BTreeMap<std::path::PathBuf, std::sync::Arc<Checked>> = Default::default();
    let mut any_foreign = false;
    let mut resolved_items: Vec<(String, String, std::path::PathBuf, bool)> = Vec::with_capacity(found.len());
    for (id, room) in found {
        let located_slug = slug(room);
        let located_path = r.store.room_key_path(&located_slug);
        let key = (located_path.clone(), id.clone());
        let span_res = if !reads.contains_key(&located_path) && !span_views.contains_key(&key) && !span_missing.contains(&key) {
            crate::span_index::read_single_row_for_display_path(&located_path, id).ok().flatten()
        } else { None };
        if let Some(opt_view) = span_res {
            match opt_view {
                Some(view) => {
                    span_views.insert(key.clone(), view);
                }
                None => {
                    span_missing.insert(key.clone());
                }
            }
        }
        if located_slug.starts_with(DM_PREFIX) {
            let lane_ok = resolve_room_auth(r.store, my_lanes, &located_slug).is_ok_and(|a| a.own_lane);
            if let Some(view) = span_views.get(&key) {
                if !lane_ok && !is_dm_sender(aliases, &view.row) {
                    any_foreign = true;
                }
            } else if span_missing.contains(&key) {
                if !lane_ok {
                    any_foreign = true;
                }
            } else {
                let src = reads.entry(located_path.clone()).or_insert_with(|| crate::rows::read_checked_path_render(r.store, &located_path));
                if !lane_ok {
                    let sender_ok = src.rows.iter()
                        .find(|m| m.get("id").and_then(Value::as_str) == Some(id.as_str()))
                        .is_some_and(|m| is_dm_sender(aliases, m));
                    if !sender_ok {
                        any_foreign = true;
                    }
                }
            }
            resolved_items.push((id.clone(), located_slug, located_path, lane_ok));
        } else {
            if !span_views.contains_key(&key) && !span_missing.contains(&key) {
                reads.entry(located_path.clone()).or_insert_with(|| crate::rows::read_checked_path_render(r.store, &located_path));
            }
            resolved_items.push((id.clone(), located_slug, located_path, true));
        }
    }
    Located { items: resolved_items, any_foreign, span_views, reads }
}

/// One located row as `--id` prints it: from `offset`, a byte slice with the row's digest; else the row rendered and
/// cut as a run of one. The sentence on a bad offset is the same from either way of locating the row.
fn row_line(
    r: &Reader,
    v: &Verifier,
    full: bool,
    offset: Option<i64>,
    i: usize,
    id: &str,
    here: &Row,
    prefix: &Prefix,
    use_idx: Option<&Index>,
) -> Result<Line, Map<String, Value>> {
    let Some(offset) = offset else {
        let run = [(i, here)];
        return Ok(cut_line(&run, prefix, use_idx, run_line(&run, prefix, use_idx, v), full, r.settings, v));
    };
    let canonical = field(here, "text", "");
    let raw = canonical.as_bytes();
    let off = offset as usize;
    if off > raw.len() || (off < raw.len() && raw[off] & 0xc0 == 0x80) {
        return Err(refused(format!("fleet chat: --offset {offset} is past {id} or not a UTF-8 byte boundary; use the printed boundary")));
    }
    /// Preview byte cap for a single full-row read slice.
    const READ_FULL_ROW_PREVIEW_BYTES: usize = 4096;
    let (body, dropped, _) = crate::render::clip(&canonical[off..], None, Some(READ_FULL_ROW_PREVIEW_BYTES));
    let tail = if dropped > 0 {
        crate::render::cut_tail(id, dropped, "bytes", true, None)
    } else {
        format!("\n\u{2026} [sha256={}, {} bytes total]", fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::sha256(&[raw])), raw.len())
    };
    Ok(Line { text: prefix.tag(i) + &fmt(here, v, use_idx, Some(&(body + &tail))), partial: dropped > 0 || off > 0 })
}
