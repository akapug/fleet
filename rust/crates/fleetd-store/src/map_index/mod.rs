//! Holds the exact per-source SQLite FTS5 contentless word index (`Words<K>`) in memory, kept current
//! incrementally by a background refresher (`map-warm` at start, `map-refresh` on staleness past
//! `map.refresh_s`), and serves `query`, `regions`, and `trailhead` natively on a Rust-alone front.
//!
//! The index is split across this module and its children: `words` (the FTS5 index), `markdown` (the doc folds'
//! section parse), `folds` (the five sources' folds), `render` (the output structures), `readers` (the per-source
//! readers), `query` (the public answer half), `keep` (the built index across a restart), `boxmap` (the boxes
//! source), `cli` (the verb's argv), `verbs_rows` and `wordindex` (the word-extraction laws).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use fleetd_infra::text::launder;
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::settings::catalog::Catalog;
use crate::settings::products::Product;
use crate::settings::val;
use crate::store_scope::RegistryLens;

mod boxmap;
pub mod cli;
mod folds;
mod keep;
mod markdown;
mod query;
mod readers;
pub mod render;
#[cfg(test)]
mod tests;
mod verbs_rows;
mod words;
pub mod wordindex;

use folds::{CommitsFold, FilesFold, RoomsFold, TasksFold};
use render::MapHit;
use verbs_rows::verb_rows;
use wordindex::WORD_CHARS;

/// `fleetd-console`'s map page prints each source's header line through the crate root.
pub use render::header;

pub(super) const MAP_CAP_STORE: usize = 5;
pub(super) const MAP_CAP_TASKS: usize = 6;
pub(super) const MAP_CAP_JOURNALS: usize = 5;
pub(super) const MAP_CAP_DOCS: usize = 4;
pub(super) const MAP_CAP_CHAT: usize = 4;
pub(super) const MAP_CAP_CV: usize = 3;
pub(super) const MAP_CAP_VERBS: usize = 4;
pub(super) const MAP_CAP_COMMITS: usize = 4;
const MAP_COMMITS_MAX_INDEX: usize = 20_000;
const MAP_COVERAGE_SLOP: usize = 1;
const MAP_COVERAGE_STRICT_MAX: usize = 2;
pub(super) const MAP_CV_LIMIT: usize = 10;
pub(super) const MAP_CV_MAX_INFLIGHT: usize = 4;
const MAP_GIST_CHARS: usize = 60;
pub(super) const MAP_MD_PARSE_FACTOR: usize = 3;
pub(super) const MAP_TRAILHEAD_EACH: usize = 3;
pub(super) const MAP_TRAILHEAD_LINES: usize = 24;
pub(super) const MAP_PARSE_CAP_BYTES: u64 = 4_194_304;
const MAP_STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "what", "where", "when", "how", "did", "does", "was", "were", "are", "is",
    "of", "to", "in", "on", "we", "our", "it", "this", "that", "a", "an", "or", "be", "do", "have", "has",
    "any", "about", "should", "would", "could", "think", "please", "make", "sure", "just", "like", "want",
    "need", "really", "also", "then", "them", "they", "there", "their", "every", "everything", "something",
    "because", "which", "while", "into", "from", "your", "you", "can", "will", "not", "but", "all", "one",
    "get", "see", "now", "let", "its", "been", "more", "some", "than", "only", "very", "much", "such", "i",
    "me", "my", "us", "so", "if", "as", "at", "by", "up", "out", "no", "yes", "ok",
];

pub(super) fn map_source_cap(source: &str) -> usize {
    match source {
        "store" => MAP_CAP_STORE,
        "tasks" => MAP_CAP_TASKS,
        "journals" => MAP_CAP_JOURNALS,
        "docs" => MAP_CAP_DOCS,
        "chat" => MAP_CAP_CHAT,
        "cv" => MAP_CAP_CV,
        "verbs" => MAP_CAP_VERBS,
        "commits" => MAP_CAP_COMMITS,
        _ => 4,
    }
}

/// A whole task row as the routed union holds it; every field the fold reads is a scalar or an array of objects.
pub(super) type TaskValue = JsonMap<String, JsonValue>;

/// A section candidate's rank tuple: (exact?, score), start line, head, body line numbers.
pub(super) type SectionBest = ((bool, usize), usize, String, Vec<usize>);

/// `json.loads` for the estate's JSON documents (registry, settings pieces, cv output).
pub(super) fn jparse(s: &str) -> Result<JsonValue, serde_json::Error> {
    serde_json::from_str(s)
}

/// `JsonValue::Int`.
pub(super) fn jint(v: i64) -> JsonValue {
    JsonValue::from(v)
}

pub(super) fn jfloat(v: f64) -> JsonValue {
    serde_json::Number::from_f64(v)
        .map(JsonValue::Number)
        .unwrap_or(JsonValue::Null)
}

/// `JsonValue::to_canonical_string`: sort_keys, compact separators, UTF-8 preserved — serde_json's
/// `to_string` over its sorted `Map` is the same document.
pub(super) fn canon(v: &JsonValue) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
}

pub struct MapTaskRow {
    pub rid: String,
    /// The row's JSON object: full for open rows, hot headers for cold-slimmed closed rows (never copied).
    pub whole: Arc<JsonMap<String, JsonValue>>,
    /// On-disk `(ledger_path, byte_offset, byte_len)` when `whole` is cold-slimmed; read on demand when indexing new/changed rows.
    pub cold: Option<(Arc<PathBuf>, u64, u32)>,
}

pub struct TaskUnion {
    pub rows: Vec<MapTaskRow>,
    by_rid: HashMap<String, usize>,
}

impl TaskUnion {
    pub fn new(rows: Vec<MapTaskRow>) -> Self {
        let mut by_rid = HashMap::with_capacity(rows.len());
        for (i, r) in rows.iter().enumerate() {
            by_rid.insert(r.rid.clone(), i);
        }
        Self { rows, by_rid }
    }

    pub fn get(&self, rid: &str) -> Option<&MapTaskRow> {
        self.by_rid.get(rid).map(|&i| &self.rows[i])
    }
}

/// `fleetd-bin`'s `TaskMount::map_union_snapshot`, as a seam: fleetd-store cannot depend on
/// fleetd-tasks (fleetd-tasks depends on fleetd-store), so whoever binds the index hands the fold a
/// snapshot provider instead. `None` is "no task fold is bound to this fleetd".
pub trait MapTasks: Send + Sync {
    fn map_union_snapshot(&self) -> Result<Option<Arc<TaskUnion>>, String>;
}

pub(super) fn entry_typed_id(e: &crate::store_model::StoreEntry) -> String {
    format!("{}:{}", e.entry_type, e.id)
}

/// `cli_cmd::seat_claude_roots`: every seat family's claude transcript roots under
/// `<fleet global>/seats`, canonicalized and deduped.
pub(super) fn seat_claude_roots(global: &Path) -> Vec<String> {
    let root = global.join("seats");
    let mut out = std::collections::BTreeSet::new();
    let Ok(families) = fs::read_dir(&root) else {
        return Vec::new();
    };
    for family in families.filter_map(Result::ok) {
        let fam = family.path();
        let mut found = vec![fam.join("claude").join("projects")];
        if let Ok(instances) = fs::read_dir(fam.join("instances")) {
            for name in instances.filter_map(Result::ok) {
                found.push(fam.join("instances").join(name.file_name()).join("claude").join("projects"));
            }
        }
        for path in found {
            if path.is_dir() {
                if let Ok(real) = fs::canonicalize(&path) {
                    out.insert(real.to_string_lossy().into_owned());
                }
            }
        }
    }
    out.into_iter().collect()
}

pub const SCHEMA: i64 = 1;
pub const SOURCES: [&str; 8] = [
    "store", "tasks", "journals", "docs", "commits", "chat", "cv", "verbs",
];
pub(super) const FOLDED: [&str; 5] = ["tasks", "journals", "docs", "commits", "chat"];
pub(super) const REGION_KINDS: [&str; 2] = ["project", "lanes"];

pub const STATE_BUILDING: &str = "building";
pub const STATE_TIMED_OUT: &str = "timed out";
pub const STATE_UNREADABLE: &str = "unreadable";
/// A source nobody has pointed fleet at: said as that, never as one that did not read.
pub const STATE_NOT_SET_UP: &str = "not set up";
pub const BUILDING: &str = "index building";

pub(super) const TERM_PUNCT: &str = "_./#:@+-";
pub(super) const BATCH_ROWS: usize = 512;
pub(super) const CHAT_TRIES: usize = 4;
pub(super) const GIT_TIMEOUT_S: f64 = 30.0;
pub(super) const TRUNKS: [&str; 5] = [
    "refs/remotes/origin/HEAD",
    "refs/remotes/origin/main",
    "refs/remotes/origin/master",
    "refs/heads/main",
    "refs/heads/master",
];
pub(super) const REF_FILES: [&str; 6] = [
    "packed-refs",
    "refs/heads/main",
    "refs/heads/master",
    "refs/remotes/origin/HEAD",
    "refs/remotes/origin/main",
    "refs/remotes/origin/master",
];
pub(super) const OPEN_STATUSES: [&str; 3] = ["open", "in_progress", "blocked"];
/// Upper bound on a single file read during indexing or markdown parsing (64 MiB).
pub(super) const MAX_FILE_READ_BYTES: u64 = 64 * 1024 * 1024;
/// Upper bound on subprocess stdout/stderr capture (32 MiB).
pub(super) const MAX_PROC_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

pub(super) fn relock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn kind_of(source: &str) -> &'static str {
    match source {
        "store" => "store",
        "tasks" => "task",
        "journals" => "journal",
        "docs" => "doc",
        "commits" => "commit",
        "chat" => "chat",
        "cv" => "cv",
        "verbs" => "verb",
        _ => "hit",
    }
}

pub(super) use fleetd_infra::time::now_epoch as now_epoch_f64;

pub(super) fn home_dir() -> Option<String> {
    std::env::var("HOME").ok().filter(|s| !s.is_empty())
}

pub fn expanduser(path: &str) -> String {
    if path == "~" {
        return home_dir().unwrap_or_else(|| "~".to_string());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(h) = home_dir() {
            return format!("{}/{}", h.trim_end_matches('/'), rest);
        }
    }
    path.to_string()
}

pub fn short_path(path: &str) -> String {
    if let Some(h) = home_dir() {
        let prefix = format!("{}/", h.trim_end_matches('/'));
        if let Some(rest) = path.strip_prefix(&prefix) {
            return format!("~/{rest}");
        }
    }
    path.to_string()
}

pub(super) fn is_term_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || TERM_PUNCT.as_bytes().contains(&b)
}

/// `agentmap.terms_of(q, stop)`: lowercased words matching `[\w./#:@+-]+`, stripped of `./:-`,
/// length >= 2, stopwords out, deduped in order.
pub fn terms_of(q: &str, stop: &HashSet<String>) -> Vec<String> {
    let lower = q.to_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        if cur.is_empty() {
            return;
        }
        let w = cur.trim_matches(|c| matches!(c, '.' | '/' | ':' | '-'));
        if w.chars().count() >= 2 && !stop.contains(w) && seen.insert(w.to_string()) {
            out.push(w.to_string());
        }
        cur.clear();
    };
    for ch in lower.chars() {
        if ch.is_alphanumeric()
            || ch == '_'
            || matches!(ch, '.' | '/' | '#' | ':' | '@' | '+' | '-')
        {
            cur.push(ch);
        } else {
            flush(&mut cur, &mut out, &mut seen);
        }
    }
    flush(&mut cur, &mut out, &mut seen);
    out
}

/// `agentmap.search_word(term)`.
pub fn search_word(term: &str) -> bool {
    !term.is_empty() && term.chars().any(|c| c.is_alphabetic()) && !term.contains('.')
}

/// `agentmap._wcount(low, t, first)`: word-start matches of `t` in `low`.
pub fn wcount(low: &str, t: &str, first: bool) -> usize {
    if t.is_empty() {
        return 0;
    }
    let bytes = low.as_bytes();
    let mut n = 0usize;
    let mut start = 0usize;
    while let Some(rel) = low[start..].find(t) {
        let idx = start + rel;
        let boundary = if idx == 0 {
            true
        } else {
            let prev = bytes[idx - 1];
            !prev.is_ascii() || !prev.is_ascii_alphanumeric()
        };
        if boundary {
            n += 1;
            if first {
                return n;
            }
        }
        // Advance by one char from idx.
        let step = low[idx..].chars().next().map(char::len_utf8).unwrap_or(1);
        start = idx + step;
        if start >= low.len() {
            break;
        }
    }
    n
}

pub fn has_all(low: &str, terms: &[String]) -> bool {
    terms.iter().all(|t| wcount(low, t, true) > 0)
}

pub fn coverage<'a>(low: &str, terms: &'a [String]) -> Vec<&'a str> {
    terms
        .iter()
        .filter(|t| wcount(low, t, true) > 0)
        .map(String::as_str)
        .collect()
}

/// `agentmap.term_key(term)`: `(key, exact)` or `None` when not ASCII term chars.
pub fn term_key(term: &str) -> Option<(String, bool)> {
    if term.is_empty() || !term.is_ascii() || !term.bytes().all(is_term_byte) {
        return None;
    }
    let exact = term.len() <= WORD_CHARS;
    let end = term.len().min(WORD_CHARS);
    Some((term[..end].to_string(), exact))
}

/// `agentmap.room_project(room, names)`.
pub fn room_project(room: &str, names: &[String]) -> Option<String> {
    let mut best: Option<&str> = None;
    for n in names {
        if (room == n.as_str()
            || (room.starts_with(n.as_str()) && room.as_bytes().get(n.len()) == Some(&b'-')))
            && n.len() > best.map_or(0, str::len)
        {
            best = Some(n.as_str());
        }
    }
    best.map(str::to_string)
}

/// Chat room slug matching `fleetd_chat::store::slug` (lowercase `[a-z0-9_-]`, leading/trailing `-`
/// trimmed, capped at 60 chars) so MapIndex's rooms fold agrees with Home and `/chat`.
pub(super) fn pk_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(60));
    for ch in raw.chars() {
        out.push(if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '-' });
    }
    let out = out.trim_matches('-').to_lowercase();
    out.chars().take(60).collect()
}

/// Read at most `max_bytes` from `path`.
pub(super) fn read_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    // fail-open-allow: the caller's io::Result carries the failure; an unreadable source reads as UNKNOWN, never a panic
    let f = std::fs::File::open(path)?;
    let mut out = Vec::new();
    f.take(max_bytes).read_to_end(&mut out)?;
    Ok(out)
}

/// Wall-clock nanoseconds since the epoch (the clock a file's mtime and ctime are stamped from).
pub(super) fn now_ns() -> i64 {
    #[cfg(test)]
    if let Some(ns) = fleetd_infra::time::unix_now_ns() {
        return i64::try_from(ns).unwrap_or(i64::MAX);
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// A source file's full stat signature (dev, inode, size, mtime ns, ctime ns), the one the kept stop cursors stand
/// on: any write, rename-over, truncate or chmod moves at least one of these. Left as its own stamp on purpose:
/// times are ns-only (i128-style `mtime_ns`/`ctime_ns`) and it carries a git-style `racy(seen_ns, racy_ns)` check
/// against a caller-supplied clock, which the canonical `FileStamp`'s internal-clock `settled()` cannot express; it
/// is also serialized into the keep file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatSig {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

impl StatSig {
/// own-stamp: a saturating ns fold of the identity for the map index
    fn of(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        let at = |s: i64, n: i64| s.saturating_mul(1_000_000_000).saturating_add(n);
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            mtime_ns: at(meta.mtime(), meta.mtime_nsec()),
            ctime_ns: at(meta.ctime(), meta.ctime_nsec()),
        }
    }

    /// Racy (git's sense): the file last changed within `racy_ns` of `seen_ns`, when the index read it, so a later
    /// write inside the same clock tick could leave this very signature over other bytes. A racy signature never stands
    /// across a restart.
    fn racy(&self, seen_ns: i64, racy_ns: i64) -> bool {
        self.mtime_ns.max(self.ctime_ns) >= seen_ns.saturating_sub(racy_ns)
    }
}

// ---------------------------------------------------------------- The Resident MapIndex

pub(super) struct RefreshState {
    refreshed: Option<Instant>,
    refreshing: bool,
    faults: HashMap<String, String>,
}

pub(super) enum ReaderOutcome {
    Ok {
        hits: Vec<MapHit>,
        count: usize,
        exact: bool,
        as_of: Option<f64>,
        reason: Option<String>,
    },
    Unready {
        state: &'static str,
        why: String,
    },
    Timeout,
}

pub struct MapIndex {
    fleet_global: PathBuf,
    fleet_home: PathBuf,
    chat_dir: Option<PathBuf>,
    release_root: Option<PathBuf>,
    tasks_mount: Option<Arc<dyn MapTasks>>,
    /// The fleet settings product the `map.*`/`sessions.*` reads resolve through.
    fleet: Product,
    /// The registry lens `project_for_cwd` resolves through.
    registry: RegistryLens,
    /// `<state root>/.state/map`: the built index kept across a restart (map_index/keep.rs); None keeps nothing.
    keep_dir: Option<PathBuf>,
    keep: Mutex<keep::KeepState>,
    /// Set while the folds hold what the keep read back and the first refresh has not yet replayed what moved: the
    /// readers that look at fold state without a built check (regions, trailhead) say "building" meanwhile.
    replaying: AtomicBool,
    journals: FilesFold,
    docs: FilesFold,
    rooms: RoomsFold,
    tasks: TasksFold,
    commits: CommitsFold,
    verb_rows_cache: OnceLock<Result<Vec<(String, String)>, String>>,
    cv_seats: Mutex<usize>,
    refresh_lock: Mutex<()>,
    refresh_state: Mutex<RefreshState>,
    refresh_cv: Condvar,
    stop: Arc<AtomicBool>,
    /// Test seam: the next refresh thread spawn fails, as `thread::Builder::spawn` does when the process is out of threads.
    #[cfg(test)]
    fail_next_spawn: AtomicBool,
}

impl Drop for MapIndex {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl MapIndex {
    /// The index over one estate. `keep_dir` is where the built index is kept across a restart (None: memory only).
    pub fn new(
        fleet_global: PathBuf,
        chat_dir: Option<PathBuf>,
        release_root: Option<PathBuf>,
        tasks_mount: Option<Arc<dyn MapTasks>>,
        keep_dir: Option<PathBuf>,
    ) -> Self {
        let fleet_home = fleet_global
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| fleet_global.clone());
        let fleet = Product::fleet(
            &fleet_global,
            std::env::var_os("FAB_HOME").as_deref().map(Path::new),
            Catalog::shipped_fleet_arc(),
        );
        let registry = RegistryLens::new(&fleet_global);
        Self {
            fleet_global,
            fleet_home,
            chat_dir,
            release_root,
            tasks_mount,
            fleet,
            registry,
            keep_dir,
            keep: Mutex::new(keep::KeepState::default()),
            replaying: AtomicBool::new(false),
            journals: FilesFold::new(true),
            docs: FilesFold::new(false),
            rooms: RoomsFold::new(),
            tasks: TasksFold::new(),
            commits: CommitsFold::new(),
            verb_rows_cache: OnceLock::new(),
            cv_seats: Mutex::new(0),
            refresh_lock: Mutex::new(()),
            refresh_state: Mutex::new(RefreshState {
                refreshed: None,
                refreshing: false,
                faults: HashMap::new(),
            }),
            refresh_cv: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            fail_next_spawn: AtomicBool::new(false),
        }
    }

    // -- settings helpers ------------------------------------------------

    fn setting(&self, key: &str) -> Option<JsonValue> {
        self.fleet
            .lookup(key, None)
            .map(|(v, _)| val::to_serde(&v))
    }

    fn int_setting(&self, key: &str) -> usize {
        let default = || fleetd_infra::settings_read::fleet_default_usize(key);
        match self.setting(key) {
            Some(JsonValue::Number(n)) => {
                if n.is_f64() {
                    n.as_f64()
                        .filter(|f| f.is_finite() && *f >= 0.0)
                        .map(|f| f as usize)
                        .unwrap_or_else(default)
                } else {
                    n.as_i64()
                        .filter(|i| *i >= 0)
                        .map(|i| i as usize)
                        .unwrap_or_else(default)
                }
            }
            _ => default(),
        }
    }

    fn float_setting(&self, key: &str) -> f64 {
        let default = || fleetd_infra::settings_read::fleet_default_f64(key);
        match self.setting(key) {
            Some(JsonValue::Number(n)) => {
                if n.is_f64() {
                    n.as_f64().filter(|f| f.is_finite()).unwrap_or_else(default)
                } else {
                    n.as_i64()
                        .map(|i| i as f64)
                        .or_else(|| n.as_u64().map(|u| u as f64))
                        .unwrap_or_else(default)
                }
            }
            _ => default(),
        }
    }

    fn words_setting(&self, key: &str) -> Vec<String> {
        match self.setting(key) {
            Some(JsonValue::Array(items)) => items
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn str_setting(&self, key: &str) -> String {
        self.setting(key)
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_text(key))
    }

    fn stopwords(&self) -> HashSet<String> {
        MAP_STOPWORDS.iter().map(|s| (*s).to_string()).collect()
    }

    // -- registry & paths ------------------------------------------------

    /// The registry's projects, from `registry.json` beside fleet's settings. The publish tick (`registry_publish`) has
    /// merged the authored layer into that file, so nothing here reads `registry-authored.json` itself.
    pub fn projects(&self) -> BTreeMap<String, JsonValue> {
        // fail-open-allow: no registry.json reads as no projects, the source's UNKNOWN-with-empty answer.
        // The projection read is the one `registry_read::Projection::read` serves (the same stat-keyed
        // snapshot `store_coverage::project_lenses` reads); this door keeps its fail-open answer.
        let Ok(projection) = crate::registry_read::Projection::read(&self.fleet_global) else {
            return BTreeMap::new();
        };
        projection
            .records()
            .into_iter()
            .map(|(name, rec)| (name, crate::registry_read::to_json(&rec)))
            .collect()
    }

    pub fn project_for_cwd(&self, cwd: &str) -> Option<String> {
        self.registry.project_for_cwd(cwd).ok().flatten()
    }

    fn active_projects(&self, project: Option<&str>) -> Vec<(String, JsonValue)> {
        let mut out = Vec::new();
        for (name, rec) in self.projects() {
            if let Some(p) = project {
                if name != p {
                    continue;
                }
            }
            let status = rec.get("status").and_then(JsonValue::as_str);
            if status.is_none() || status == Some("active") {
                out.push((name, rec));
            }
        }
        out
    }

    fn journal_roots(&self) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(&self.fleet_home) else {
            return out;
        };
        for entry in entries.filter_map(Result::ok) {
            let j = entry.path().join("journal");
            if j.is_dir() {
                out.push(j.to_string_lossy().into_owned());
            }
        }
        out.sort();
        out
    }

    fn doc_roots(&self) -> Vec<String> {
        let mut out = Vec::new();
        for r in self.words_setting("map.doc_roots") {
            let exp = expanduser(&r);
            let p = Path::new(&exp);
            if p.is_absolute() {
                out.push(exp);
            } else if let Some(rel) = &self.release_root {
                out.push(rel.join(p).to_string_lossy().into_owned());
            } else {
                out.push(exp);
            }
        }
        out
    }

    fn commit_repos(&self) -> Vec<(Option<String>, String, Option<String>, bool)> {
        let projects = self.projects();
        let mut out = Vec::new();
        for entry in self.words_setting("map.commits_repos") {
            if entry == "@release" {
                if let Some(rel) = &self.release_root {
                    out.push((None, rel.to_string_lossy().into_owned(), None, false));
                }
            } else if entry == "@projects" {
                for (n, rec) in self.active_projects(None) {
                    let path = rec
                        .get("path")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_string();
                    out.push((Some(n.clone()), path, Some(n), false));
                }
            } else if let Some(rec) = projects.get(&entry) {
                let path = rec
                    .get("path")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                out.push((Some(entry.clone()), path, Some(entry), true));
            } else {
                out.push((Some(entry.clone()), entry, None, true));
            }
        }
        out
    }

    fn verbs(&self) -> Result<&[(String, String)], String> {
        let res = self.verb_rows_cache.get_or_init(|| {
            let Some(rel) = self.release_root.as_deref() else {
                return Err("no verb table is bound to this fleetd".to_string());
            };
            verb_rows(rel)
        });
        match res {
            Ok(v) => Ok(v.as_slice()),
            Err(e) => Err(e.clone()),
        }
    }

    // -- refresh & warm loop ---------------------------------------------

    pub fn refresh(&self) {
        let _rguard = relock(&self.refresh_lock);
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        // The first refresh starts from what the last process kept; the folds below then replay only what moved.
        self.keep_load();
        let mut faults: HashMap<String, String> = HashMap::new();

        let jroots = self.journal_roots();
        if let Err(e) = self.journals.refresh(&jroots) {
            faults.insert("journals".to_string(), e);
        }
        let droots = self.doc_roots();
        if let Err(e) = self.docs.refresh(&droots) {
            faults.insert("docs".to_string(), e);
        }
        if let Some(chat_dir) = &self.chat_dir {
            if let Err(e) = self.rooms.refresh(chat_dir) {
                faults.insert("chat".to_string(), e);
            }
        } else {
            faults.insert("chat".to_string(), "no chat dir is bound to this fleetd".to_string());
        }
        if let Err(e) = self.tasks.refresh(self.tasks_mount.as_ref()) {
            faults.insert("tasks".to_string(), e);
        }
        let crepos = self.commit_repos();
        /// Days of git commit history indexed by the map.
        const MAP_COMMITS_DAYS: f64 = 14.0;
        let days = MAP_COMMITS_DAYS;
        let cap = MAP_COMMITS_MAX_INDEX;
        if let Err(e) = self.commits.refresh(&crepos, days, cap) {
            faults.insert("commits".to_string(), e);
        }

        self.replaying.store(false, Ordering::Release);
        {
            let mut st = relock(&self.refresh_state);
            st.faults = faults;
            st.refreshed = Some(Instant::now());
            st.refreshing = false;
            self.refresh_cv.notify_all();
        }
        // Serving already; the copy is taken under the refresh lock, so no fold moves while it is written.
        self.keep_save();
    }

    /// What the index holds for the heap census, one reading a source. Task rows are the task fold's own and counted there.
    pub(crate) fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        let text = String::capacity;
        vec![
            self.journals.words.weigh("store.map.journals", "map_index/folds.rs:FilesFold::words", text),
            self.docs.words.weigh("store.map.docs", "map_index/folds.rs:FilesFold::words", text),
            self.rooms.words.weigh("store.map.rooms", "map_index/folds.rs:RoomsFold::words", |_| 0),
            self.tasks.words.weigh("store.map.tasks", "map_index/folds.rs:TasksFold::words", text),
            self.commits.words.weigh("store.map.commits", "map_index/folds.rs:CommitsFold::words", folds::CommitKey::text_bytes),
        ]
    }

    /// Stops the index: no warm or refresh thread starts after it, and a refresh not yet past its start returns at once.
    /// A waiter on the first build is woken so it answers what is held.
    pub fn stop(&self) {
        // Under the state lock, so a waiter that just read `stop` false is already waiting when the notify comes.
        let _state = relock(&self.refresh_state);
        self.stop.store(true, Ordering::Relaxed);
        self.refresh_cv.notify_all();
    }

    /// The first build, on the caller's thread: what `map-warm` runs.
    pub fn warm(&self) {
        self.refresh();
    }

    /// Source bodies every fold has read since this index was made: journal and doc files, chat rooms (whole or from a
    /// held size on), task rows indexed, and `git log` runs.
    #[cfg(test)]
    pub(crate) fn source_reads(&self) -> u64 {
        [
            &self.journals.reads,
            &self.docs.reads,
            &self.rooms.reads,
            &self.tasks.reads,
            &self.commits.reads,
        ]
        .iter()
        .map(|r| r.load(Ordering::Relaxed))
        .sum()
    }

    /// Trigger a background refresh when stale; wait only on the first build when `wait == true`.
    pub fn current(self: &Arc<Self>, wait: bool, budget_s: Option<f64>) -> bool {
        let refresh_s = 30.0;
        let (built, start_now) = {
            let mut st = relock(&self.refresh_state);
            let stale = match st.refreshed {
                None => true,
                Some(t) => t.elapsed().as_secs_f64() > refresh_s,
            };
            let start_now = stale && !st.refreshing && !self.stop.load(Ordering::Relaxed);
            if start_now {
                st.refreshing = true;
            }
            (st.refreshed.is_some(), start_now)
        };
        if start_now && self.spawn_refresh().is_err() {
            // No worker owns the claim this call took: give it back, so the next call retries the build.
            relock(&self.refresh_state).refreshing = false;
            self.refresh_cv.notify_all();
        }
        if !built && wait {
            let wait_s = budget_s.unwrap_or_else(|| self.float_setting("map.wall_budget_s"));
            if wait_s > 0.0 {
                let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(wait_s);
                let mut st = relock(&self.refresh_state);
                while st.refreshed.is_none() && st.refreshing && !self.stop.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let rem = deadline.saturating_duration_since(now);
                    let (guard, timeout_res) = self
                        .refresh_cv
                        .wait_timeout(st, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    st = guard;
                    if timeout_res.timed_out() {
                        break;
                    }
                }
            }
        }
        relock(&self.refresh_state).refreshed.is_some()
    }

    /// Start the refresh worker that owns the claim `current` just took.
    fn spawn_refresh(self: &Arc<Self>) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_next_spawn.swap(false, Ordering::Relaxed) {
            return Err(std::io::Error::other("injected: no thread for map-refresh"));
        }
        let me = Arc::clone(self);
        thread::Builder::new()
            .name("map-refresh".to_string())
            .spawn(move || {
                fleetd_infra::isolation::background();
                fleetd_infra::dutyio::fold("map-refresh", || me.refresh());
            })
            .map(drop)
    }

    fn not_built(&self, name: &str) -> Option<(&'static str, String)> {
        let st = relock(&self.refresh_state);
        if let Some(f) = st.faults.get(name) {
            return Some((STATE_UNREADABLE, f.clone()));
        }
        if st.refreshed.is_none() {
            return Some((STATE_BUILDING, BUILDING.to_string()));
        }
        None
    }

    // -- hit & gist helpers ----------------------------------------------

    fn gist(&self, text: &str) -> String {
        let n = MAP_GIST_CHARS;
        let cleaned = launder(text);
        let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.chars().count() <= n {
            collapsed
        } else {
            let mut out: String = collapsed.chars().take(n.saturating_sub(1)).collect();
            out.push('…');
            out
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn hit(
        &self,
        source: &str,
        address: String,
        gist_raw: &str,
        drill: String,
        score: f64,
        ts: Option<f64>,
        project: Option<String>,
    ) -> MapHit {
        MapHit {
            kind: kind_of(source).to_string(),
            address,
            gist: self.gist(gist_raw),
            source: source.to_string(),
            drill,
            score,
            ts,
            project,
        }
    }

    fn floor(&self, terms: &[String]) -> usize {
        let strict = MAP_COVERAGE_STRICT_MAX;
        let slop = MAP_COVERAGE_SLOP;
        if terms.len() <= strict {
            terms.len()
        } else {
            terms.len().saturating_sub(slop).max(1)
        }
    }

    pub fn region_project(&self, region: &str) -> (String, Option<String>, Option<String>) {
        let Some((kind, name)) = region.split_once(':') else {
            return (
                region.to_string(),
                None,
                Some(format!(
                    "unknown region '{region}': a query selects a region of kind {}, as `<kind>:<project>`",
                    REGION_KINDS.join(" or ")
                )),
            );
        };
        if !REGION_KINDS.contains(&kind) || name.is_empty() {
            return (
                kind.to_string(),
                None,
                Some(format!(
                    "unknown region '{region}': a query selects a region of kind {}, as `<kind>:<project>`",
                    REGION_KINDS.join(" or ")
                )),
            );
        }
        if !self.projects().contains_key(name) {
            return (
                kind.to_string(),
                None,
                Some(format!(
                    "unknown region '{region}': no registered project '{name}'"
                )),
            );
        }
        (kind.to_string(), Some(name.to_string()), None)
    }
}

