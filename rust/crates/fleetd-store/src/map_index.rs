//! Native Rust `fleet map` in-memory word index and resident refresher (gen3 `fleetd/agentmap.py`,
//! ported from gen4 `rust/crates/fleetd-bin/src/map_index.rs` into duty 11's fleetd-store).
//!
//! Holds the exact per-source SQLite FTS5 contentless word index (`Words<K>`) in memory, kept current
//! incrementally by a background refresher (`map-warm` at start, `map-refresh` on staleness past
//! `map.refresh_s`), and serves `query`, `regions`, and `trailhead` natively on a Rust-alone front.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fleetd_infra::text::{dsan, launder};
use fleetd_infra::crypto::sha256;
use serde_json::{Map as JsonMap, Value as JsonValue};
use rusqlite::{params, Connection};

use crate::settings::catalog::Catalog;
use crate::settings::products::Product;
use crate::settings::val;
use crate::store_model::{load_all_rows, StoreEntry};
use crate::store_scope::RegistryLens;

mod boxmap;
pub mod cli;
mod keep;
mod verbs_rows;
pub mod wordindex;

use verbs_rows::verb_rows;
use wordindex::{parse_ts_epoch_str, row_words, words_blob_bytes, words_blob_str, Row as ChatWordRow, WORD_CHARS};

/// `fleetd_tasks::json::Value` -> serde_json::Value: the routed union hands whole task rows as
/// JSON; every field the fold reads is a scalar or an array of objects either way (module doc).
type TaskValue = JsonValue;

/// A section candidate's rank tuple: (exact?, score), start line, head, body line numbers.
type SectionBest = ((bool, usize), usize, String, Vec<usize>);

/// `json.loads` for the estate's JSON documents (registry, settings pieces, cv output).
fn jparse(s: &str) -> Result<JsonValue, serde_json::Error> {
    serde_json::from_str(s)
}

/// `JsonValue::Int`.
fn jint(v: i64) -> JsonValue {
    JsonValue::from(v)
}

/// `JsonValue::Float`: serde_json cannot hold NaN/inf; a non-finite score or stamp serializes
/// null, which gen4's canonical writer refused anyway.
fn jfloat(v: f64) -> JsonValue {
    serde_json::Number::from_f64(v)
        .map(JsonValue::Number)
        .unwrap_or(JsonValue::Null)
}

/// `JsonValue::to_canonical_string`: sort_keys, compact separators, UTF-8 preserved — serde_json's
/// `to_string` over its sorted `Map` is the same document.
fn canon(v: &JsonValue) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
}

/// One routed task row: gen4 `fleetd_tasks::union::UnionRow`'s `rid` + `whole`.
pub struct MapTaskRow {
    pub rid: String,
    /// The row's whole JSON object.
    pub whole: TaskValue,
}

/// The slice of gen4 `fleetd_tasks::union::Union` the fold reads: `rows` in union order, `get(rid)`.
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

/// gen4 `StoreEntry::typed_id` (`"{entry_type}:{id}"`); gen5's StoreEntry has no method.
fn entry_typed_id(e: &StoreEntry) -> String {
    format!("{}:{}", e.entry_type, e.id)
}

/// `cli_cmd::seat_claude_roots`: every seat family's claude transcript roots under
/// `<fleet global>/seats`, canonicalized and deduped.
fn seat_claude_roots(global: &Path) -> Vec<String> {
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
const FOLDED: [&str; 5] = ["tasks", "journals", "docs", "commits", "chat"];
const REGION_KINDS: [&str; 2] = ["project", "lanes"];

pub const STATE_BUILDING: &str = "building";
pub const STATE_TIMED_OUT: &str = "timed out";
pub const STATE_UNREADABLE: &str = "unreadable";
pub const BUILDING: &str = "index building";

const CV_CLAUSE: &str = "cv is not installed — it installs from github.com/emberian/cv";
const TERM_PUNCT: &str = "_./#:@+-";
const BATCH_ROWS: usize = 512;
const CHAT_TRIES: usize = 4;
const GIT_TIMEOUT_S: f64 = 30.0;
const TRUNKS: [&str; 5] = [
    "refs/remotes/origin/HEAD",
    "refs/remotes/origin/main",
    "refs/remotes/origin/master",
    "refs/heads/main",
    "refs/heads/master",
];
const REF_FILES: [&str; 6] = [
    "packed-refs",
    "refs/heads/main",
    "refs/heads/master",
    "refs/remotes/origin/HEAD",
    "refs/remotes/origin/main",
    "refs/remotes/origin/master",
];
const OPEN_STATUSES: [&str; 3] = ["open", "in_progress", "blocked"];
/// Upper bound on a single file read during indexing or markdown parsing (64 MiB).
const MAX_FILE_READ_BYTES: u64 = 64 * 1024 * 1024;
/// Upper bound on subprocess stdout/stderr capture (32 MiB).
const MAX_PROC_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

fn relock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn kind_of(source: &str) -> &'static str {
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

fn now_epoch_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn home_dir() -> Option<String> {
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

fn is_term_byte(b: u8) -> bool {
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

/// `pk.slug(s)`: lowercase ASCII alphanumerics + `-` collapsed.
fn pk_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Read at most `max_bytes` from `path`.
fn read_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    // fail-open-allow: the caller's io::Result carries the failure; an unreadable source reads as UNKNOWN, never a panic
    let f = File::open(path)?;
    let mut out = Vec::new();
    f.take(max_bytes).read_to_end(&mut out)?;
    Ok(out)
}

/// Wall-clock nanoseconds since the epoch (the clock a file's mtime and ctime are stamped from).
fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// A source file's full stat signature (dev, inode, size, mtime ns, ctime ns), the one the kept stop cursors stand on
/// (subagent_cap_facts.rs, 12-02): any write, rename-over, truncate or chmod moves at least one of these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatSig {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

impl StatSig {
    fn of(meta: &fs::Metadata) -> Self {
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

// ---------------------------------------------------------------- SQLite FTS5 Word Index

/// The one word table each fold's index holds (a kept index is held to this exact text, map_index/keep.rs).
const WORDS_TABLE: &str = "CREATE VIRTUAL TABLE words USING fts5(w, content='', contentless_delete=1, detail=none, tokenize=\"ascii tokenchars '_./#:@+-'\");";

struct WordsInner<K> {
    conn: Option<Connection>,
    closed: bool,
    keys: Vec<K>,
    alive: Vec<bool>,
    live: usize,
    pending: usize,
    /// Bumped by every add and drop: a kept copy taken at one generation is current while it holds.
    generation: u64,
}

impl<K> WordsInner<K> {
    fn new() -> Self {
        Self {
            conn: None,
            closed: false,
            keys: Vec::new(),
            alive: Vec::new(),
            live: 0,
            pending: 0,
            generation: 0,
        }
    }

    fn ensure_conn(&mut self) -> Result<&Connection, String> {
        if self.conn.is_none() {
            if self.closed {
                return Err("the word index is closed with its resident".to_string());
            }
            let conn = Connection::open_in_memory()
                .map_err(|e| format!("sqlite open_in_memory failed: {e}"))?;
            conn.execute_batch(&format!("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; {WORDS_TABLE}"))
                .map_err(|e| format!("sqlite fts5 init failed: {e}"))?;
            self.conn = Some(conn);
        }
        self.conn
            .as_ref()
            .ok_or_else(|| "word index connection missing".to_string())
    }
}

pub struct Words<K> {
    inner: Mutex<WordsInner<K>>,
}

impl<K: Clone + Eq + std::hash::Hash> Default for Words<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Clone + Eq + std::hash::Hash> Words<K> {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(WordsInner::new()),
        }
    }

    pub fn add(&self, key: K, word_blob: &[u8]) -> Result<usize, String> {
        let mut guard = relock(&self.inner);
        let slot = guard.keys.len();
        let pending = guard.pending;
        let text = std::str::from_utf8(word_blob).unwrap_or("");
        {
            let conn = guard.ensure_conn()?;
            if pending == 0 {
                conn.execute_batch("BEGIN")
                    .map_err(|e| format!("sqlite BEGIN failed: {e}"))?;
            }
            conn.execute(
                "INSERT INTO words(rowid, w) VALUES (?1, ?2)",
                params![slot as i64, text],
            )
            .map_err(|e| format!("sqlite INSERT failed: {e}"))?;
        }
        guard.keys.push(key);
        guard.alive.push(true);
        guard.live += 1;
        guard.pending += 1;
        guard.generation += 1;
        if guard.pending >= BATCH_ROWS {
            if let Some(conn) = guard.conn.as_ref() {
                conn.execute_batch("COMMIT")
                    .map_err(|e| format!("sqlite COMMIT failed: {e}"))?;
            }
            guard.pending = 0;
        }
        Ok(slot)
    }

    pub fn drop_slot(&self, slot: Option<usize>) {
        let Some(s) = slot else {
            return;
        };
        let mut guard = relock(&self.inner);
        if s >= guard.alive.len() || !guard.alive[s] {
            return;
        }
        let need_begin = guard.pending == 0;
        if let Ok(conn) = guard.ensure_conn() {
            if need_begin {
                let _ = conn.execute_batch("BEGIN");
            }
            let _ = conn.execute("DELETE FROM words WHERE rowid = ?1", params![s as i64]);
        }
        if need_begin {
            guard.pending = 1;
        }
        guard.alive[s] = false;
        guard.live = guard.live.saturating_sub(1);
        guard.generation += 1;
    }

    pub fn publish(&self) {
        let mut guard = relock(&self.inner);
        if guard.pending > 0 {
            if let Some(conn) = guard.conn.as_ref() {
                let _ = conn.execute_batch("COMMIT");
            }
            guard.pending = 0;
        }
    }

    pub fn having(&self, key_ascii: &str) -> HashSet<usize> {
        let mut guard = relock(&self.inner);
        if guard.conn.is_none() || guard.live == 0 {
            return HashSet::new();
        }
        let query = format!("\"{key_ascii}\"*");
        let mut out = HashSet::new();
        let rows: Vec<i64> = {
            let Some(conn) = guard.conn.as_ref() else {
                return out;
            };
            let Ok(mut stmt) = conn.prepare_cached("SELECT rowid FROM words WHERE words MATCH ?1")
            else {
                return out;
            };
            let Ok(iter) = stmt.query_map(params![query], |row| row.get::<_, i64>(0)) else {
                return out;
            };
            iter.filter_map(Result::ok).collect()
        };
        for r in rows {
            if r >= 0 {
                let idx = r as usize;
                if idx < guard.alive.len() && guard.alive[idx] {
                    out.insert(idx);
                }
            }
        }
        // Keep compiler happy about mutability on guard.
        let _ = &mut guard;
        out
    }

    pub fn counted(&self, terms: &[String]) -> (Option<HashMap<usize, usize>>, bool) {
        let mut tally: HashMap<usize, usize> = HashMap::new();
        let mut exact = true;
        for t in terms {
            let Some((key, whole)) = term_key(t) else {
                return (None, false);
            };
            exact = exact && whole;
            for slot in self.having(&key) {
                *tally.entry(slot).or_insert(0) += 1;
            }
        }
        (Some(tally), exact)
    }

    pub fn slots(&self, terms: &[String], floor: usize) -> (Option<HashSet<usize>>, bool) {
        let (counts, exact) = self.counted(terms);
        match counts {
            None => (None, exact),
            Some(c) => (
                Some(c.into_iter().filter(|(_, n)| *n >= floor).map(|(s, _)| s).collect()),
                exact,
            ),
        }
    }

    pub fn match_keys(&self, terms: &[String], floor: usize) -> (Option<HashSet<K>>, bool) {
        let (slots, exact) = self.slots(terms, floor);
        let Some(slots) = slots else {
            return (None, exact);
        };
        let guard = relock(&self.inner);
        let mut out = HashSet::with_capacity(slots.len());
        for s in slots {
            if let Some(k) = guard.keys.get(s) {
                out.insert(k.clone());
            }
        }
        (Some(out), exact)
    }

    pub fn live_slots(&self) -> Vec<usize> {
        let guard = relock(&self.inner);
        guard
            .alive
            .iter()
            .enumerate()
            .filter_map(|(i, &live)| if live { Some(i) } else { None })
            .collect()
    }

    pub fn get_key(&self, slot: usize) -> Option<K> {
        let guard = relock(&self.inner);
        if slot < guard.alive.len() && guard.alive[slot] {
            guard.keys.get(slot).cloned()
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------- Markdown Parsing

fn match_heading(line: &str) -> Option<&str> {
    let b = line.as_bytes();
    let mut hashes = 0usize;
    while hashes < b.len() && hashes < 6 && b[hashes] == b'#' {
        hashes += 1;
    }
    if hashes == 0 || hashes >= b.len() {
        return None;
    }
    let rest = &line[hashes..];
    let first = rest.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    Some(rest.trim())
}

pub fn md_title(path: &Path) -> (usize, String) {
    // fail-open-allow: a doc that does not open has no title; the source reads as empty, as gen3's does
    let Ok(f) = File::open(path) else {
        return (1, String::new());
    };
    let reader = BufReader::new(f);
    let mut first: Option<(usize, String)> = None;
    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = idx + 1;
        if line_no > 40 {
            break;
        }
        let Ok(line) = line_res else {
            break;
        };
        if let Some(head) = match_heading(&line) {
            return (line_no, head.to_string());
        }
        let t = line.trim();
        let head_prefix: String = t.chars().take(20).collect();
        if first.is_none() && !t.is_empty() && t != "---" && !head_prefix.contains(':') {
            first = Some((line_no, t.to_string()));
        }
    }
    first.unwrap_or((1, String::new()))
}

struct BestSection {
    line: usize,
    head: String,
    text: String,
    whole: bool,
    occ: usize,
}

fn best_section(path: &Path, terms: &[String], until: Instant) -> Result<BestSection, &'static str> {
    if Instant::now() > until {
        return Err("timeout");
    }
    let raw = read_bounded(path, MAX_FILE_READ_BYTES).map_err(|_| "io")?;
    if Instant::now() > until {
        return Err("timeout");
    }
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().collect();
    let lows: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    if Instant::now() > until {
        return Err("timeout");
    }
    let joined_all = lows.join("\n");
    if !has_all(&joined_all, terms) {
        return Ok(BestSection {
            line: 1,
            head: String::new(),
            text: String::new(),
            whole: false,
            occ: 0,
        });
    }
    // Split into sections at headings.
    let mut secs: Vec<(usize, String, Vec<usize>)> = Vec::new();
    let mut cur: (usize, String, Vec<usize>) = (1, String::new(), Vec::new());
    for (i, line) in lines.iter().enumerate() {
        let line_no = i + 1;
        if line_no % 4096 == 0 && Instant::now() > until {
            return Err("timeout");
        }
        if let Some(h) = match_heading(line) {
            secs.push(cur);
            cur = (line_no, h.to_string(), Vec::new());
        }
        cur.2.push(line_no);
    }
    secs.push(cur);

    let mut best: Option<SectionBest> = None;
    for (idx, (start, head, body)) in secs.into_iter().enumerate() {
        if idx % 16 == 0 && Instant::now() > until {
            return Err("timeout");
        }
        let sec_low = body
            .iter()
            .filter_map(|&ln| lows.get(ln.saturating_sub(1)).map(String::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        let n_all = has_all(&sec_low, terms);
        let occ: usize = terms.iter().map(|t| wcount(&sec_low, t, false)).sum();
        if occ > 0 {
            let key = (n_all, occ);
            let replace = match &best {
                None => true,
                Some((bk, _, _, _)) => key > *bk,
            };
            if replace {
                best = Some((key, start, head, body));
            }
        }
    }

    let Some(((whole, occ), start, head, body)) = best else {
        return Ok(BestSection {
            line: 1,
            head: String::new(),
            text: String::new(),
            whole: false,
            occ: 0,
        });
    };
    let top_ln = body
        .iter()
        .copied()
        .max_by_key(|&ln| {
            let l = lows.get(ln.saturating_sub(1)).map(String::as_str).unwrap_or("");
            terms.iter().map(|t| wcount(l, t, true)).sum::<usize>()
        })
        .unwrap_or(start);
    let top_text = lines
        .get(top_ln.saturating_sub(1))
        .copied()
        .unwrap_or("")
        .to_string();
    Ok(BestSection {
        line: start,
        head,
        text: top_text,
        whole,
        occ,
    })
}

// ---------------------------------------------------------------- Fold 1 & 2: Files (journals & docs)

#[derive(Clone)]
struct FileMeta {
    sig: StatSig,
    /// When this process (or the one that kept it) read the body, for [`StatSig::racy`].
    seen_ns: i64,
    slot: usize,
}

impl FileMeta {
    fn mtime_ns(&self) -> i128 {
        i128::from(self.sig.mtime_ns)
    }
}

struct FilesState {
    docs: HashMap<String, FileMeta>,
    pos: HashMap<String, usize>,
    order: Vec<String>,
    missing: Vec<String>,
}

struct FilesFold {
    depth1: bool,
    words: Words<String>,
    state: Mutex<FilesState>,
    /// Source bodies this fold has read since it was made (the restart bench's count).
    reads: AtomicU64,
}

impl FilesFold {
    fn new(depth1: bool) -> Self {
        Self {
            depth1,
            words: Words::new(),
            state: Mutex::new(FilesState {
                docs: HashMap::new(),
                pos: HashMap::new(),
                order: Vec::new(),
                missing: Vec::new(),
            }),
            reads: AtomicU64::new(0),
        }
    }

    fn walk(&self, root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        if self.depth1 {
            if let Ok(entries) = fs::read_dir(root) {
                let mut names: Vec<String> = entries
                    .filter_map(Result::ok)
                    .filter_map(|e| {
                        // The entry's own type (never a link's target): a link named *.md is no journal file.
                        if !e.file_type().ok()?.is_file() {
                            return None;
                        }
                        let name = e.file_name().to_str()?.to_string();
                        if name.ends_with(".md") {
                            Some(root.join(name).to_string_lossy().into_owned())
                        } else {
                            None
                        }
                    })
                    .collect();
                names.sort();
                out.extend(names);
            }
            return out;
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut subdirs = Vec::new();
            let mut files = Vec::new();
            for entry in entries.filter_map(Result::ok) {
                let p = entry.path();
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        subdirs.push(p);
                    } else if ft.is_file()
                        && p.extension().and_then(|s| s.to_str()) == Some("md")
                    {
                        files.push(p.to_string_lossy().into_owned());
                    }
                }
            }
            files.sort();
            subdirs.sort();
            out.extend(files);
            for d in subdirs.into_iter().rev() {
                stack.push(d);
            }
        }
        out
    }

    fn refresh(&self, roots: &[String]) -> Result<(), String> {
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        let mut order = Vec::new();

        // Snapshot existing doc metadata so we don't hold state lock during disk I/O.
        let existing: HashMap<String, FileMeta> = relock(&self.state).docs.clone();
        let mut updated: HashMap<String, FileMeta> = existing.clone();

        for root in roots {
            let rpath = Path::new(root);
            if !rpath.is_dir() {
                missing.push(root.clone());
                continue;
            }
            for path in self.walk(rpath) {
                // No-follow: a file replaced by a link since the walk is skipped, never read through.
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.file_type().is_file() {
                    continue;
                }
                let sig = StatSig::of(&meta);
                seen.insert(path.clone());
                order.push(path.clone());
                if updated.get(&path).is_some_and(|held| held.sig == sig) {
                    continue;
                }
                let seen_ns = now_ns();
                self.reads.fetch_add(1, Ordering::Relaxed);
                let Ok(data) = read_bounded(Path::new(&path), MAX_FILE_READ_BYTES) else {
                    continue;
                };
                let blob = words_blob_bytes(&data);
                let old_slot = updated.get(&path).map(|m| m.slot);
                let slot = self.words.add(path.clone(), &blob)?;
                self.words.drop_slot(old_slot);
                updated.insert(path, FileMeta { sig, seen_ns, slot });
            }
        }

        let gone: Vec<String> = updated
            .keys()
            .filter(|k| !seen.contains(*k))
            .cloned()
            .collect();
        for g in gone {
            if let Some(m) = updated.remove(&g) {
                self.words.drop_slot(Some(m.slot));
            }
        }
        self.words.publish();

        let pos: HashMap<String, usize> = order
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), i))
            .collect();
        let mut guard = relock(&self.state);
        guard.docs = updated;
        guard.pos = pos;
        guard.order = order;
        guard.missing = missing;
        Ok(())
    }
}

// ---------------------------------------------------------------- Fold 3: Rooms (chat)

/// Where a held entry's words came from: read in this process, or read back from the keep and not yet held to its
/// proof (a racy one never stands on its signature alone).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    No,
    Clean,
    Racy,
}

#[derive(Clone)]
struct RoomHeld {
    /// The room's stat signature when its rows were last read (`size` below is what was read: whole rows only).
    sig: StatSig,
    seen_ns: i64,
    kept: Kept,
    size: u64,
    rows: usize,
    last: Vec<u8>,
    slots: Vec<usize>,
}

impl RoomHeld {
    fn empty(sig: StatSig) -> Self {
        Self {
            sig,
            seen_ns: 0,
            kept: Kept::No,
            size: 0,
            rows: 0,
            last: Vec::new(),
            slots: Vec::new(),
        }
    }
}

/// What a room read back from the keep may stand on.
#[derive(PartialEq, Eq)]
enum RoomProof {
    /// Its full signature is the one kept, and it was not racy: every held row stands.
    Unchanged,
    /// Same file, grown since, and the held last row still ends where the kept size says: the chat writer's append
    /// (a rewrite renames over, a new inode). Only the new rows are read.
    Appended,
    /// Anything else, a same-size rewrite included: the room is read whole again.
    Unproven,
}

fn kept_room_proof(held: &RoomHeld, sig: &StatSig, path: &Path) -> RoomProof {
    if held.kept == Kept::Clean && held.sig == *sig {
        return RoomProof::Unchanged;
    }
    if (sig.dev, sig.ino) != (held.sig.dev, held.sig.ino) || sig.size <= held.sig.size || held.size > sig.size {
        return RoomProof::Unproven;
    }
    if held.size == 0 {
        return RoomProof::Appended;
    }
    let want_len = held.last.len() as u64 + 1;
    if want_len > held.size {
        return RoomProof::Unproven;
    }
    // fail-open-allow: a room file that cannot be opened or seeked is Unproven, and the fold re-reads it whole
    let tail = File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(held.size - want_len))?;
        let mut buf = vec![0u8; want_len as usize];
        f.read_exact(&mut buf)?;
        Ok(buf)
    });
    match tail {
        Ok(buf) if buf.ends_with(b"\n") && buf[..buf.len() - 1] == held.last[..] => RoomProof::Appended,
        _ => RoomProof::Unproven,
    }
}

struct RoomsState {
    rooms: BTreeMap<String, RoomHeld>,
    ids: HashMap<String, usize>,
    room_names: Vec<String>,
    offset: Vec<u64>,
    length: Vec<u32>,
    ts: Vec<f64>,
}

struct RoomsFold {
    words: Words<usize>,
    state: Mutex<RoomsState>,
    /// Room bodies this fold has read since it was made (whole or from a held size on).
    reads: AtomicU64,
}

impl RoomsFold {
    fn new() -> Self {
        Self {
            words: Words::new(),
            state: Mutex::new(RoomsState {
                rooms: BTreeMap::new(),
                ids: HashMap::new(),
                room_names: Vec::new(),
                offset: Vec::new(),
                length: Vec::new(),
                ts: Vec::new(),
            }),
            reads: AtomicU64::new(0),
        }
    }

    fn list_rooms(chat_dir: &Path) -> Result<Vec<String>, String> {
        let entries = match fs::read_dir(chat_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("unreadable chat dir: {e}")),
        };
        let mut out = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if let Some(stem) = name.strip_suffix(".jsonl") {
                if pk_slug(stem) == stem {
                    out.push(stem.to_string());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn refresh(&self, chat_dir: &Path) -> Result<(), String> {
        let names = Self::list_rooms(chat_dir)?;
        let name_set: HashSet<&str> = names.iter().map(String::as_str).collect();
        let mut state = relock(&self.state);
        let gone: Vec<String> = state
            .rooms
            .keys()
            .filter(|k| !name_set.contains(k.as_str()))
            .cloned()
            .collect();
        for g in gone {
            if let Some(h) = state.rooms.remove(&g) {
                for slot in h.slots {
                    self.words.drop_slot(Some(slot));
                }
            }
        }
        for room in names {
            let path = chat_dir.join(format!("{room}.jsonl"));
            // No-follow: a room log behind a link is no room (chat's own reads refuse it, 57d84decbe).
            let Ok(meta) = fs::symlink_metadata(&path).and_then(|m| {
                if m.file_type().is_file() { Ok(m) } else { Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)) }
            }) else {
                if let Some(h) = state.rooms.remove(&room) {
                    for slot in h.slots {
                        self.words.drop_slot(Some(slot));
                    }
                }
                continue;
            };
            let sig = StatSig::of(&meta);
            let (ino, size) = (sig.ino, sig.size);
            // A room read back from the keep stands on its proof first, never on the in-process rule below.
            let proof = state
                .rooms
                .get(&room)
                .filter(|h| h.kept != Kept::No)
                .map(|h| kept_room_proof(h, &sig, &path));
            match proof {
                Some(RoomProof::Unchanged) => {
                    if let Some(h) = state.rooms.get_mut(&room) {
                        h.kept = Kept::No;
                    }
                    continue;
                }
                Some(RoomProof::Appended) => {
                    if let Some(h) = state.rooms.get_mut(&room) {
                        h.kept = Kept::No;
                    }
                }
                Some(RoomProof::Unproven) => {
                    if let Some(h) = state.rooms.remove(&room) {
                        for slot in h.slots {
                            self.words.drop_slot(Some(slot));
                        }
                    }
                }
                None => {}
            }
            let unchanged = state
                .rooms
                .get(&room)
                .map(|h| h.sig.ino == ino && h.size == size)
                .unwrap_or(false);
            if unchanged {
                continue;
            }
            let replaced = state
                .rooms
                .get(&room)
                .map(|h| h.sig.ino != ino || size < h.size)
                .unwrap_or(true);
            let old = if replaced {
                state.rooms.remove(&room)
            } else {
                None
            };
            let mut held = if replaced {
                RoomHeld::empty(sig)
            } else {
                state
                    .rooms
                    .get(&room)
                    .cloned()
                    .unwrap_or_else(|| RoomHeld::empty(sig))
            };
            held.sig = sig;
            held.seen_ns = now_ns();
            let rid = if let Some(&id) = state.ids.get(&room) {
                id
            } else {
                let id = state.room_names.len();
                state.ids.insert(room.clone(), id);
                state.room_names.push(room.clone());
                id
            };
            let first_slot = held.slots.len();
            let mut at = held.size;
            self.reads.fetch_add(1, Ordering::Relaxed);
            let grow_res: Result<(), String> = (|| {
                // fail-open-allow: the closure's Result names the failure to the caller, which reads the room as unreadable
                let mut f = File::open(&path).map_err(|e| format!("open room {room}: {e}"))?;
                f.seek(SeekFrom::Start(at))
                    .map_err(|e| format!("seek room {room}: {e}"))?;
                let mut reader = BufReader::new(f);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    let n = reader
                        .read_until(b'\n', &mut buf)
                        .map_err(|e| format!("read room {room}: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    if !buf.ends_with(b"\n") {
                        break;
                    }
                    let raw = buf.strip_suffix(b"\n").unwrap_or(&buf);
                    let row_offset = at;
                    at += n as u64;
                    held.rows += 1;
                    held.last = raw.to_vec();
                    let parsed = match row_words(raw) {
                        ChatWordRow::NotRow => None,
                        ChatWordRow::Ok { ts, blob } => Some((ts.map(|v| v as f64), blob)),
                        ChatWordRow::Fallback => {
                            let blob = words_blob_bytes(raw);
                            Some((None, blob))
                        }
                    };
                    if let Some((ts_opt, blob)) = parsed {
                        let slot = self.words.add(rid, &blob)?;
                        // Ensure span arrays stay aligned with slot indices.
                        while state.offset.len() < slot {
                            state.offset.push(0);
                            state.length.push(0);
                            state.ts.push(f64::NAN);
                        }
                        if state.offset.len() == slot {
                            state.offset.push(row_offset);
                            state.length.push(raw.len() as u32);
                            state.ts.push(ts_opt.unwrap_or(f64::NAN));
                        } else {
                            state.offset[slot] = row_offset;
                            state.length[slot] = raw.len() as u32;
                            state.ts[slot] = ts_opt.unwrap_or(f64::NAN);
                        }
                        held.slots.push(slot);
                    }
                }
                Ok(())
            })();
            if let Err(e) = grow_res {
                for &slot in &held.slots[first_slot..] {
                    self.words.drop_slot(Some(slot));
                }
                held.slots.truncate(first_slot);
                return Err(e);
            }
            held.size = at;
            if let Some(old_h) = old {
                for slot in old_h.slots {
                    self.words.drop_slot(Some(slot));
                }
            }
            state.rooms.insert(room, held);
        }
        self.words.publish();
        Ok(())
    }
}

// ---------------------------------------------------------------- Fold 4: Tasks

#[derive(Clone, PartialEq)]
struct TaskRev {
    status: String,
    last_updated: String,
    ts: String,
}

#[derive(Clone)]
struct TaskDoc {
    rev: TaskRev,
    slot: usize,
    is_open: bool,
    stamp: Option<f64>,
    title_low: String,
    project: Option<String>,
    /// SHA-256 of the indexed text: a doc read back from the keep stands only while the row still makes these words.
    text_sha: [u8; 32],
    kept: bool,
}

impl TaskDoc {
    /// Everything but the slot: what a kept doc is held to.
    fn same_words(&self, other: &TaskDoc) -> bool {
        self.rev == other.rev
            && self.text_sha == other.text_sha
            && self.is_open == other.is_open
            && self.stamp.map(f64::to_bits) == other.stamp.map(f64::to_bits)
            && self.title_low == other.title_low
            && self.project == other.project
    }
}

struct TasksState {
    docs: HashMap<String, TaskDoc>,
    pos: HashMap<String, usize>,
    union: Option<Arc<TaskUnion>>,
    why: Option<String>,
    as_of: Option<f64>,
}

struct TasksFold {
    words: Words<String>,
    state: Mutex<TasksState>,
    /// Task rows this fold has (re)indexed since it was made.
    reads: AtomicU64,
}

fn task_val_str(v: Option<&TaskValue>) -> String {
    match v {
        None | Some(JsonValue::Null) => String::new(),
        Some(JsonValue::String(s)) => s.clone(),
        Some(JsonValue::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                n.as_f64().map(|f| f.to_string()).unwrap_or_default()
            }
        }
        Some(JsonValue::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        _ => String::new(),
    }
}

fn task_stamp(row: &TaskValue) -> Option<f64> {
    for key in ["last_updated", "ts"] {
        if let Some(v) = row.get(key) {
            if let Some(n) = v.as_f64() {
                if n.is_finite() {
                    return Some(n);
                }
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.parse::<f64>() {
                    if n.is_finite() {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

fn task_text(rid: &str, row: &TaskValue) -> String {
    let mut parts = vec![
        rid.to_string(),
        task_val_str(row.get("title")),
        task_val_str(row.get("note")),
    ];
    if let Some(JsonValue::Array(comments)) = row.get("comments") {
        for c in comments {
            if let Some(t) = c.get("text") {
                parts.push(task_val_str(Some(t)));
            } else {
                parts.push(task_val_str(Some(c)));
            }
        }
    }
    parts.join(" ")
}

impl TasksFold {
    fn new() -> Self {
        Self {
            words: Words::new(),
            state: Mutex::new(TasksState {
                docs: HashMap::new(),
                pos: HashMap::new(),
                union: None,
                why: None,
                as_of: None,
            }),
            reads: AtomicU64::new(0),
        }
    }

    fn refresh(&self, tasks_mount: Option<&Arc<dyn MapTasks>>) -> Result<(), String> {
        let Some(tm) = tasks_mount else {
            relock(&self.state).why = Some("no task fold is bound to this fleetd".to_string());
            return Ok(());
        };
        let union = match tm.map_union_snapshot() {
            Ok(Some(u)) => u,
            Ok(None) => {
                relock(&self.state).why = Some("no task fold is bound to this fleetd".to_string());
                return Ok(());
            }
            Err(why) => {
                relock(&self.state).why = Some(why);
                return Ok(());
            }
        };
        let existing_docs = relock(&self.state).docs.clone();
        let mut keep: HashMap<String, TaskDoc> = HashMap::with_capacity(union.rows.len());
        let mut pos: HashMap<String, usize> = HashMap::with_capacity(union.rows.len());

        for (idx, urow) in union.rows.iter().enumerate() {
            let rid = urow.rid.clone();
            pos.insert(rid.clone(), idx);
            let row = &urow.whole;
            let status = task_val_str(row.get("status"));
            let rev = TaskRev {
                status: status.clone(),
                last_updated: task_val_str(row.get("last_updated")),
                ts: task_val_str(row.get("ts")),
            };
            if let Some(held) = existing_docs.get(&rid) {
                if held.rev == rev && !held.kept {
                    keep.insert(rid, held.clone());
                    continue;
                }
            }
            let text = task_text(&rid, row);
            let status_cmp = if status.is_empty() { "?" } else { status.as_str() };
            let mut doc = TaskDoc {
                rev,
                slot: 0,
                is_open: OPEN_STATUSES.contains(&status_cmp),
                stamp: task_stamp(row),
                title_low: task_val_str(row.get("title")).to_lowercase(),
                project: row.get("project").and_then(JsonValue::as_str).map(str::to_string),
                text_sha: sha256(&[text.as_bytes()]),
                kept: false,
            };
            // A kept doc whose row still makes the same words keeps its slot: no index write.
            if let Some(held) = existing_docs.get(&rid).filter(|h| h.kept && h.same_words(&doc)) {
                doc.slot = held.slot;
                keep.insert(rid, doc);
                continue;
            }
            self.reads.fetch_add(1, Ordering::Relaxed);
            let blob = words_blob_str(&text);
            let old_slot = existing_docs.get(&rid).map(|d| d.slot);
            doc.slot = self.words.add(rid.clone(), &blob)?;
            self.words.drop_slot(old_slot);
            keep.insert(rid, doc);
        }

        for (old_rid, old_doc) in &existing_docs {
            if !keep.contains_key(old_rid) {
                self.words.drop_slot(Some(old_doc.slot));
            }
        }
        self.words.publish();

        let mut guard = relock(&self.state);
        guard.docs = keep;
        guard.pos = pos;
        guard.union = Some(union);
        guard.why = None;
        guard.as_of = Some(now_epoch_f64());
        Ok(())
    }
}

// ---------------------------------------------------------------- Fold 5: Commits

#[derive(Clone, Eq, PartialEq, Hash)]
struct CommitKey {
    name: String,
    sha: String,
    ts: i64,
    subject: String,
    subject_low: String,
    project: Option<String>,
    path: String,
}

#[derive(Clone, PartialEq)]
struct RefStamp {
    /// Each of [`REF_FILES`]' full stat signature; empty on a repo read back from the keep, which never matches, so its
    /// first refresh asks git for the trunk tip (content-addressed: an equal tip is the same history).
    entries: Vec<Option<StatSig>>,
    days_bits: u64,
    cap: usize,
}

#[derive(Clone)]
struct RepoHeld {
    name: String,
    tip: String,
    stamp: RefStamp,
    window: (u64, usize),
    slots: Vec<(i64, usize)>,
}

struct CommitsState {
    held: HashMap<String, RepoHeld>,
    failed: HashMap<String, (RefStamp, String)>,
    why: BTreeMap<String, String>,
    as_of: Option<f64>,
}

struct CommitsFold {
    words: Words<CommitKey>,
    state: Mutex<CommitsState>,
    /// `git log` reads (commit bodies) this fold has run since it was made.
    reads: AtomicU64,
}

fn git_dirs(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot = path.join(".git");
    if dot.is_dir() {
        return Some((dot.clone(), dot));
    }
    // fail-open-allow: a .git that is not a directory and does not read as a gitdir file means no repo here
    let content = fs::read_to_string(&dot).ok()?;
    let line = content.lines().next()?.trim();
    let rest = line.strip_prefix("gitdir:")?.trim();
    let gitdir = if Path::new(rest).is_absolute() {
        PathBuf::from(rest)
    } else {
        path.join(rest)
    };
    // fail-open-allow: a worktree gitdir with no commondir file is a plain repo dir; unread reads as none
    let common = fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .filter(|s| !s.is_empty())
        .map(|rel| {
            if Path::new(&rel).is_absolute() {
                PathBuf::from(rel)
            } else {
                gitdir.join(rel)
            }
        })
        .unwrap_or_else(|| gitdir.clone());
    Some((gitdir, common))
}

fn ref_stamp(common: &Path, days: f64, cap: usize) -> RefStamp {
    let mut entries = Vec::with_capacity(REF_FILES.len());
    for name in REF_FILES {
        let st = fs::metadata(common.join(name)).ok().map(|m| StatSig::of(&m));
        entries.push(st);
    }
    RefStamp {
        entries,
        days_bits: days.to_bits(),
        cap,
    }
}

/// Run a read-only bounded subprocess with a timeout, reading stdout/stderr concurrently to avoid deadlocks.
fn run_bounded_cmd(
    program: &str,
    args: &[String],
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Result<(i32, Vec<u8>, String), std::io::Error> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = stdout_pipe {
            let _ = p.take(MAX_PROC_OUTPUT_BYTES as u64).read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = stderr_pipe {
            let _ = p.take(1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "subprocess timed out",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let out = out_handle.join().unwrap_or_default();
    let err = err_handle.join().unwrap_or_default();
    let rc = status.code().unwrap_or(-1);
    let err_str = String::from_utf8_lossy(&err).trim().to_string();
    Ok((rc, out, err_str))
}

fn git_run(path: &str, args: &[String]) -> (i32, Vec<u8>, String) {
    let mut full = vec![
        "-C".to_string(),
        path.to_string(),
        "-c".to_string(),
        "log.showSignature=false".to_string(),
        "-c".to_string(),
        "core.pager=cat".to_string(),
    ];
    full.extend_from_slice(args);
    let envs = [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_PAGER", "cat"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ];
    match run_bounded_cmd("git", &full, &envs, Duration::from_secs_f64(GIT_TIMEOUT_S)) { // duration-secs-f64-allow: compile-time constant GIT_TIMEOUT_S
        Ok(res) => res,
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            let sub = args.first().map(String::as_str).unwrap_or("");
            (
                -1,
                Vec::new(),
                format!("git {sub} timed out after {GIT_TIMEOUT_S}s (agentmap.GIT_TIMEOUT_S)"),
            )
        }
        Err(e) => (-1, Vec::new(), format!("OSError: {e}")),
    }
}

/// Format unix seconds as `YYYY-MM-DD` (UTC), through fleetd-infra time.rs's one calendar.
fn format_ymd_utc(ts: i64) -> String {
    let (year, m, d) = fleetd_infra::time::civil_from_days(ts.div_euclid(86_400));
    format!("{year:04}-{m:02}-{d:02}")
}

impl CommitsFold {
    fn new() -> Self {
        Self {
            words: Words::new(),
            state: Mutex::new(CommitsState {
                held: HashMap::new(),
                failed: HashMap::new(),
                why: BTreeMap::new(),
                as_of: None,
            }),
            reads: AtomicU64::new(0),
        }
    }

    fn trim_repo(&self, held: &mut RepoHeld, cutoff: i64, cap: usize) {
        if held.slots.len() <= cap
            && held
                .slots
                .iter()
                .map(|(t, _)| *t)
                .min()
                .is_none_or(|m| m >= cutoff)
        {
            return;
        }
        held.slots.sort_by(|a, b| b.cmp(a));
        let keep: Vec<(i64, usize)> = held
            .slots
            .iter()
            .copied()
            .filter(|(t, _)| *t >= cutoff)
            .take(cap)
            .collect();
        let keep_set: HashSet<usize> = keep.iter().map(|(_, s)| *s).collect();
        for &(_, slot) in &held.slots {
            if !keep_set.contains(&slot) {
                self.words.drop_slot(Some(slot));
            }
        }
        held.slots = keep;
    }

    fn refresh(
        &self,
        repos: &[(Option<String>, String, Option<String>, bool)],
        days: f64,
        cap: usize,
    ) -> Result<(), String> {
        let cutoff = (now_epoch_f64() - days * 86_400.0) as i64;
        let mut chosen: HashMap<String, (String, String, Option<String>)> = HashMap::new();
        let mut why: BTreeMap<String, String> = BTreeMap::new();

        for (name_opt, raw_path, project, explicit) in repos {
            let expanded = expanduser(raw_path);
            let p = Path::new(&expanded);
            let dirs = if p.is_absolute() { git_dirs(p) } else { None };
            let Some((_, common_path)) = dirs else {
                if *explicit {
                    let key = name_opt
                        .clone()
                        .unwrap_or_else(|| expanded.clone());
                    let label = if !expanded.is_empty() {
                        short_path(&expanded)
                    } else {
                        format!("{name_opt:?}")
                    };
                    why.insert(
                        key,
                        format!("{label} is not a git checkout (map.commits_repos)"),
                    );
                }
                continue;
            };
            let common = fs::canonicalize(&common_path)
                .unwrap_or(common_path)
                .to_string_lossy()
                .into_owned();
            let replace = match chosen.get(&common) {
                None => true,
                Some(prior) => prior.2.is_none() && project.is_some(),
            };
            if replace {
                let display_name = name_opt
                    .clone()
                    .or_else(|| project.clone())
                    .unwrap_or_else(|| {
                        Path::new(expanded.trim_end_matches('/'))
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("repo")
                            .to_string()
                    });
                chosen.insert(common, (display_name, expanded, project.clone()));
            }
        }

        let mut held_map = relock(&self.state).held.clone();
        let mut failed_map = relock(&self.state).failed.clone();

        for (common, (name, path, project)) in &chosen {
            let stamp = ref_stamp(Path::new(common), days, cap);
            let fault = if let Some((f_stamp, f_why)) = failed_map.remove(common) {
                if f_stamp == stamp {
                    Some(f_why)
                } else {
                    self.refresh_repo(&mut held_map, common, name, path, project.clone(), cutoff, stamp.clone(), cap)
                }
            } else {
                self.refresh_repo(&mut held_map, common, name, path, project.clone(), cutoff, stamp.clone(), cap)
            };
            if let Some(f) = fault {
                why.insert(name.clone(), f.clone());
                failed_map.insert(common.clone(), (stamp, f));
            }
        }

        let gone: Vec<String> = held_map
            .keys()
            .filter(|k| !chosen.contains_key(*k))
            .cloned()
            .collect();
        for g in gone {
            if let Some(h) = held_map.remove(&g) {
                for (_, slot) in h.slots {
                    self.words.drop_slot(Some(slot));
                }
            }
        }
        self.words.publish();

        let mut guard = relock(&self.state);
        guard.held = held_map;
        guard.failed = failed_map;
        guard.why = why;
        guard.as_of = Some(now_epoch_f64());
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn refresh_repo(
        &self,
        held_map: &mut HashMap<String, RepoHeld>,
        common: &str,
        name: &str,
        path: &str,
        project: Option<String>,
        cutoff: i64,
        stamp: RefStamp,
        cap: usize,
    ) -> Option<String> {
        let window = (stamp.days_bits, stamp.cap);
        if let Some(h) = held_map.get_mut(common) {
            if h.stamp == stamp && h.name == name {
                self.trim_repo(h, cutoff, cap);
                return None;
            }
        }
        let mut fer_args = vec![
            "for-each-ref".to_string(),
            "--format=%(refname)%00%(objectname)%00%(committerdate:unix)".to_string(),
        ];
        fer_args.extend(TRUNKS.iter().map(|s| s.to_string()));
        let (rc, out, err) = git_run(path, &fer_args);
        if rc != 0 {
            let e = if err.is_empty() { "no stderr" } else { &err };
            return Some(format!("git for-each-ref failed (rc {rc}): {e}"));
        }
        let out_str = String::from_utf8_lossy(&out);
        let mut tips: HashMap<String, (String, i64)> = HashMap::new();
        for line in out_str.lines() {
            let parts: Vec<&str> = line.split('\0').collect();
            if parts.len() == 3 && TRUNKS.contains(&parts[0]) {
                let ts = parts[2].parse::<i64>().unwrap_or(0);
                tips.insert(parts[0].to_string(), (parts[1].to_string(), ts));
            }
        }
        if tips.is_empty() {
            return Some(format!("no trunk ref ({})", TRUNKS.join(", ")));
        }
        let best_ref = tips
            .iter()
            .max_by_key(|(r, (_, ts))| {
                let idx = TRUNKS.iter().position(|t| *t == r.as_str()).unwrap_or(TRUNKS.len());
                (*ts, -(idx as isize))
            })
            .map(|(r, (sha, _))| (r.clone(), sha.clone()));
        let Some((chosen_ref, tip)) = best_ref else {
            return Some(format!("no trunk ref ({})", TRUNKS.join(", ")));
        };

        if let Some(h) = held_map.get_mut(common) {
            if h.tip == tip && h.name == name && h.window == window {
                h.stamp = stamp;
                self.trim_repo(h, cutoff, cap);
                return None;
            }
        }

        let prev = held_map.get(common).cloned();
        let grow = match &prev {
            Some(h) if h.name == name && h.window == window => {
                let mb_args = vec![
                    "merge-base".to_string(),
                    "--is-ancestor".to_string(),
                    h.tip.clone(),
                    tip.clone(),
                ];
                git_run(path, &mb_args).0 == 0
            }
            _ => false,
        };
        let rev_spec = match (&prev, grow) {
            (Some(h), true) => format!("{}..{}", h.tip, tip),
            _ => tip.clone(),
        };
        let log_args = vec![
            "log".to_string(),
            "--no-color".to_string(),
            format!("--since={cutoff}"),
            "-n".to_string(),
            cap.to_string(),
            "--format=%H%x00%ct%x00%B%x1e".to_string(),
            rev_spec,
            "--".to_string(),
        ];
        self.reads.fetch_add(1, Ordering::Relaxed);
        let (rc, out, err) = git_run(path, &log_args);
        if rc != 0 {
            let e = if err.is_empty() { "no stderr" } else { &err };
            return Some(format!("git log {chosen_ref} failed (rc {rc}): {e}"));
        }
        let mut fresh = RepoHeld {
            name: name.to_string(),
            tip,
            stamp,
            window,
            slots: match (&prev, grow) {
                (Some(h), true) => h.slots.clone(),
                _ => Vec::new(),
            },
        };
        for rec in out.split(|&b| b == 0x1e) {
            let mut slice = rec;
            while slice.starts_with(b"\n") {
                slice = &slice[1..];
            }
            let mut it = slice.splitn(3, |&b| b == 0);
            let (Some(sha_b), Some(ts_b), Some(msg_b)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let sha = String::from_utf8_lossy(sha_b).into_owned();
            let ts = std::str::from_utf8(ts_b)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let msg = String::from_utf8_lossy(msg_b).into_owned();
            let subject_full = msg.trim().split('\n').next().unwrap_or("").trim();
            let subject: String = subject_full.chars().take(200).collect();
            let subject_low = subject.to_lowercase();
            let key = CommitKey {
                name: name.to_string(),
                sha: sha.clone(),
                ts,
                subject,
                subject_low,
                project: project.clone(),
                path: path.to_string(),
            };
            let blob = words_blob_str(&format!("{sha} {msg}"));
            if let Ok(slot) = self.words.add(key, &blob) {
                fresh.slots.push((ts, slot));
            }
        }
        if !grow {
            if let Some(h) = prev {
                for (_, slot) in h.slots {
                    self.words.drop_slot(Some(slot));
                }
            }
        }
        self.trim_repo(&mut fresh, cutoff, cap);
        held_map.insert(common.to_string(), fresh);
        None
    }
}

// ---------------------------------------------------------------- Output Data Structures

#[derive(Clone)]
pub struct MapHit {
    pub kind: String,
    pub address: String,
    pub gist: String,
    pub source: String,
    pub drill: String,
    pub score: f64,
    pub ts: Option<f64>,
    pub project: Option<String>,
}

impl MapHit {
    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("kind".into(), JsonValue::String(self.kind.clone()));
        m.insert("address".into(), JsonValue::String(self.address.clone()));
        m.insert("gist".into(), JsonValue::String(self.gist.clone()));
        m.insert("source".into(), JsonValue::String(self.source.clone()));
        m.insert("drill".into(), JsonValue::String(self.drill.clone()));
        // Emit integer when score is an exact integer (matching Python's int/float JSON).
        if self.score.fract() == 0.0 && self.score.abs() < (i64::MAX as f64) {
            m.insert("score".into(), jint(self.score as i64));
        } else {
            m.insert("score".into(), jfloat(self.score));
        }
        m.insert(
            "ts".into(),
            match self.ts {
                Some(t) if t.is_finite() => jfloat(t),
                _ => JsonValue::Null,
            },
        );
        m.insert(
            "project".into(),
            match &self.project {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        JsonValue::Object(m)
    }
}

#[derive(Clone)]
pub struct SourceRecord {
    pub source: String,
    pub state: String,
    pub readable: bool,
    pub reason: Option<String>,
    pub count: Option<usize>,
    pub count_exact: bool,
    pub shown: usize,
    pub truncated: bool,
    pub elapsed_ms: i64,
    pub as_of: Option<f64>,
    pub hits: Vec<MapHit>,
    /// A reader's own metadata merged over the record (the box map's freshness and producer health), as gen3's
    /// `a.update(val["metadata"])`.
    pub extra: JsonMap<String, JsonValue>,
}

impl SourceRecord {
    fn ok(
        source: &str,
        count: usize,
        count_exact: bool,
        elapsed_ms: i64,
        as_of: Option<f64>,
        hits: Vec<MapHit>,
        reason: Option<String>,
    ) -> Self {
        Self {
            source: source.to_string(),
            state: "ok".to_string(),
            readable: true,
            reason,
            count: Some(count),
            count_exact,
            shown: 0,
            truncated: false,
            elapsed_ms,
            as_of,
            hits,
            extra: JsonMap::new(),
        }
    }

    fn unknown(source: &str, state: &str, reason: String, elapsed_ms: i64) -> Self {
        Self {
            source: source.to_string(),
            state: state.to_string(),
            readable: false,
            reason: Some(reason),
            count: None,
            count_exact: true,
            shown: 0,
            truncated: false,
            elapsed_ms,
            as_of: None,
            hits: Vec::new(),
            extra: JsonMap::new(),
        }
    }

    fn avail(source: &str, count: usize, elapsed_ms: i64) -> Self {
        Self {
            source: source.to_string(),
            state: "ok".to_string(),
            readable: true,
            reason: None,
            count: Some(count),
            count_exact: true,
            shown: count,
            truncated: false,
            elapsed_ms,
            as_of: None,
            hits: Vec::new(),
            extra: JsonMap::new(),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("source".into(), JsonValue::String(self.source.clone()));
        m.insert("state".into(), JsonValue::String(self.state.clone()));
        m.insert("readable".into(), JsonValue::Bool(self.readable));
        m.insert(
            "reason".into(),
            match &self.reason {
                Some(r) => JsonValue::String(r.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert(
            "count".into(),
            match self.count {
                Some(c) => jint(c as i64),
                None => JsonValue::Null,
            },
        );
        m.insert("count_exact".into(), JsonValue::Bool(self.count_exact));
        m.insert("shown".into(), jint(self.shown as i64));
        m.insert("truncated".into(), JsonValue::Bool(self.truncated));
        m.insert("elapsed_ms".into(), jint(self.elapsed_ms));
        m.insert(
            "as_of".into(),
            match self.as_of {
                Some(t) if t.is_finite() => jfloat(t),
                _ => JsonValue::Null,
            },
        );
        m.insert(
            "hits".into(),
            JsonValue::Array(self.hits.iter().map(MapHit::to_json).collect()),
        );
        m.extend(self.extra.clone());
        JsonValue::Object(m)
    }
}

pub fn header(r: &SourceRecord) -> String {
    if !r.readable {
        if r.state == STATE_BUILDING {
            return format!("{} {}", r.source, r.reason.as_deref().unwrap_or(BUILDING));
        }
        if r.state == STATE_TIMED_OUT {
            return format!(
                "{} did not answer: {}",
                r.source,
                r.reason.as_deref().unwrap_or("out of budget")
            );
        }
        return format!(
            "{} UNKNOWN: {}",
            r.source,
            r.reason.as_deref().unwrap_or("not read")
        );
    }
    let c = r.count.unwrap_or(0);
    let n = format!("{c}{}", if r.count_exact { "" } else { "+" });
    if r.truncated && c > 0 {
        let extra = r
            .reason
            .as_deref()
            .map(|s| format!("; {s}"))
            .unwrap_or_default();
        return format!("{} {} (showing {}{})", r.source, n, r.shown, extra);
    }
    if let Some(reason) = &r.reason {
        return format!("{} {} ({})", r.source, n, reason);
    }
    format!("{} {}", r.source, n)
}

pub struct QueryResult {
    pub query: String,
    pub terms: Vec<String>,
    pub budget: usize,
    pub project: Option<String>,
    pub elapsed_ms: i64,
    pub error: Option<String>,
    pub region: Option<JsonValue>,
    pub sources: Vec<SourceRecord>,
    pub answered: Vec<String>,
    pub unanswered: Vec<(String, String, Option<String>)>,
    pub partial: bool,
}

impl QueryResult {
    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("schema".into(), jint(SCHEMA));
        m.insert("query".into(), JsonValue::String(self.query.clone()));
        m.insert(
            "terms".into(),
            JsonValue::Array(self.terms.iter().cloned().map(JsonValue::String).collect()),
        );
        m.insert("budget".into(), jint(self.budget as i64));
        m.insert(
            "project".into(),
            match &self.project {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert("elapsed_ms".into(), jint(self.elapsed_ms));
        m.insert(
            "error".into(),
            match &self.error {
                Some(e) => JsonValue::String(e.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert(
            "sources".into(),
            JsonValue::Array(self.sources.iter().map(SourceRecord::to_json).collect()),
        );
        m.insert(
            "region".into(),
            self.region.clone().unwrap_or(JsonValue::Null),
        );
        m.insert(
            "answered".into(),
            JsonValue::Array(
                self.answered
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        m.insert(
            "unanswered".into(),
            JsonValue::Array(
                self.unanswered
                    .iter()
                    .map(|(s, st, r)| {
                        let mut um = JsonMap::new();
                        um.insert("source".into(), JsonValue::String(s.clone()));
                        um.insert("state".into(), JsonValue::String(st.clone()));
                        um.insert(
                            "reason".into(),
                            match r {
                                Some(rs) => JsonValue::String(rs.clone()),
                                None => JsonValue::Null,
                            },
                        );
                        JsonValue::Object(um)
                    })
                    .collect(),
            ),
        );
        m.insert("partial".into(), JsonValue::Bool(self.partial));
        JsonValue::Object(m)
    }

    pub fn render(&self) -> Vec<String> {
        if let Some(err) = &self.error {
            return vec![format!("fleet map: {err}")];
        }
        let mut lines = Vec::new();
        if !self.unanswered.is_empty() {
            let detail = self
                .unanswered
                .iter()
                .map(|(s, st, _)| format!("{s} {st}"))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!(
                "partial: {} of {} sources did not answer ({}); the rest follow",
                self.unanswered.len(),
                self.sources.len(),
                detail
            ));
        }
        for r in &self.sources {
            lines.push(header(r));
            for h in &r.hits {
                lines.push(format!("  {} {} {}", h.kind, h.address, h.gist));
            }
        }
        lines
    }
}

pub struct RegionEntry {
    pub kind: String,
    pub name: String,
    pub address: String,
    pub drill: String,
    pub count: Option<usize>,
    pub gist: String,
    pub project: Option<String>,
    pub source: String,
    /// A region's own fields beside the common ones (a box row's `box` document and the map's `freshness`).
    pub extra: JsonMap<String, JsonValue>,
}

impl RegionEntry {
    fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("kind".into(), JsonValue::String(self.kind.clone()));
        m.insert("name".into(), JsonValue::String(self.name.clone()));
        m.insert("address".into(), JsonValue::String(self.address.clone()));
        m.insert("drill".into(), JsonValue::String(self.drill.clone()));
        m.insert(
            "count".into(),
            match self.count {
                Some(c) => jint(c as i64),
                None => JsonValue::Null,
            },
        );
        m.insert("gist".into(), JsonValue::String(self.gist.clone()));
        m.insert(
            "project".into(),
            match &self.project {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert("source".into(), JsonValue::String(self.source.clone()));
        m.extend(self.extra.clone());
        JsonValue::Object(m)
    }
}

pub struct RegionsResult {
    pub project: Option<String>,
    pub regions: Vec<RegionEntry>,
    pub sources: Vec<SourceRecord>,
    pub elapsed_ms: i64,
}

impl RegionsResult {
    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("schema".into(), jint(SCHEMA));
        m.insert(
            "project".into(),
            match &self.project {
                Some(p) => JsonValue::String(p.clone()),
                None => JsonValue::Null,
            },
        );
        m.insert(
            "regions".into(),
            JsonValue::Array(self.regions.iter().map(RegionEntry::to_json).collect()),
        );
        m.insert(
            "sources".into(),
            JsonValue::Array(self.sources.iter().map(SourceRecord::to_json).collect()),
        );
        m.insert("elapsed_ms".into(), jint(self.elapsed_ms));
        JsonValue::Object(m)
    }

    pub fn render(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .sources
            .iter()
            .map(|r| match boxmap::header_note(r) {
                Some(note) => format!("{} ({note})", header(r)),
                None => header(r),
            })
            .collect();
        for r in &self.regions {
            let mut line = format!("  {} {} {}", r.kind, r.address, r.gist);
            if let Some(note) = boxmap::row_note(r) {
                line.push_str(" · ");
                line.push_str(&note);
            }
            lines.push(line);
        }
        lines
    }
}

pub struct TrailheadResult {
    pub project: String,
    pub lines: Vec<String>,
    pub sources: Vec<SourceRecord>,
    pub elapsed_ms: i64,
}

impl TrailheadResult {
    pub fn to_json(&self) -> JsonValue {
        let mut m = JsonMap::new();
        m.insert("schema".into(), jint(SCHEMA));
        m.insert("project".into(), JsonValue::String(self.project.clone()));
        m.insert(
            "lines".into(),
            JsonValue::Array(self.lines.iter().cloned().map(JsonValue::String).collect()),
        );
        m.insert(
            "sources".into(),
            JsonValue::Array(self.sources.iter().map(SourceRecord::to_json).collect()),
        );
        m.insert("elapsed_ms".into(), jint(self.elapsed_ms));
        JsonValue::Object(m)
    }
}

// ---------------------------------------------------------------- The Resident MapIndex

struct RefreshState {
    refreshed: Option<Instant>,
    refreshing: bool,
    faults: HashMap<String, String>,
}

enum ReaderOutcome {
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
            Catalog::shipped_fleet(),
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

    fn int_setting(&self, key: &str, default: usize) -> usize {
        match self.setting(key) {
            Some(JsonValue::Number(n)) => {
                if n.is_f64() {
                    n.as_f64()
                        .filter(|f| f.is_finite() && *f >= 0.0)
                        .map(|f| f as usize)
                        .unwrap_or(default)
                } else {
                    n.as_i64()
                        .filter(|i| *i >= 0)
                        .map(|i| i as usize)
                        .unwrap_or(default)
                }
            }
            _ => default,
        }
    }

    fn float_setting(&self, key: &str, default: f64) -> f64 {
        match self.setting(key) {
            Some(JsonValue::Number(n)) => {
                if n.is_f64() {
                    n.as_f64().filter(|f| f.is_finite()).unwrap_or(default)
                } else {
                    n.as_i64()
                        .map(|i| i as f64)
                        .or_else(|| n.as_u64().map(|u| u as f64))
                        .unwrap_or(default)
                }
            }
            _ => default,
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

    fn str_setting(&self, key: &str, default: &str) -> String {
        self.setting(key)
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| default.to_string())
    }

    fn stopwords(&self) -> HashSet<String> {
        self.words_setting("map.stopwords").into_iter().collect()
    }

    // -- registry & paths ------------------------------------------------

    pub fn projects(&self) -> BTreeMap<String, JsonValue> {
        let reg_path = self.fleet_global.join("registry.json");
        // fail-open-allow: no registry.json reads as no projects, the source's UNKNOWN-with-empty answer
        let Ok(raw) = fs::read_to_string(&reg_path) else {
            return BTreeMap::new();
        };
        let Ok(doc) = jparse(&raw) else {
            return BTreeMap::new();
        };
        match doc.get("projects") {
            Some(JsonValue::Object(map)) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            _ => BTreeMap::new(),
        }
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
        let days = self.float_setting("map.commits_days", 14.0);
        let cap = self.int_setting("map.commits_max_index", 20_000);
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
        let refresh_s = self.float_setting("map.refresh_s", 30.0);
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
            let wait_s = budget_s.unwrap_or_else(|| self.float_setting("map.wall_budget_s", 3.0));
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
                me.refresh();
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
        let n = self.int_setting("map.gist_chars", 60);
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
        let strict = self.int_setting("map.coverage_strict_max", 2);
        let slop = self.int_setting("map.coverage_slop", 1);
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

    // -- per-source readers ----------------------------------------------

    fn read_store(
        &self,
        terms: &[String],
        project: Option<&str>,
        until: Instant,
        region: Option<&str>,
    ) -> ReaderOutcome {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        let floor = self.floor(terms);
        let entries: Vec<StoreEntry> = load_all_rows(&self.fleet_global, region.or(project), crate::time::now());
        let mut hits = Vec::new();
        for e in &entries {
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let low = format!(
                "{} {} {} {} {}",
                e.id, e.statement, e.moves, e.keywords, e.display.domain
            )
            .to_lowercase();
            let matched = coverage(&low, terms);
            if matched.len() < floor {
                continue;
            }
            let owner = e.scope.strip_prefix("project:").map(str::to_string);
            let tid = entry_typed_id(e);
            let id_low = e.id.to_lowercase();
            let id_bonus = terms.iter().filter(|t| id_low.contains(t.as_str())).count();
            let pinned_bonus = if e.load_class == "always" { 1 } else { 0 };
            let score = (10 * matched.len() + 2 * id_bonus + pinned_bonus) as f64;
            let gist_src = if !e.statement.is_empty() {
                e.statement.as_str()
            } else {
                e.id.as_str()
            };
            hits.push(self.hit(
                "store",
                tid.clone(),
                gist_src,
                format!("fleet store get {tid}"),
                score,
                None,
                owner,
            ));
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        let n = hits.len();
        ReaderOutcome::Ok {
            hits,
            count: n,
            exact: true,
            as_of: None,
            reason: None,
        }
    }

    fn read_tasks(
        &self,
        terms: &[String],
        until: Instant,
        region: Option<&str>,
    ) -> ReaderOutcome {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        if let Some((st, why)) = self.not_built("tasks") {
            return ReaderOutcome::Unready { state: st, why };
        }
        let (union, docs, pos, as_of, why) = {
            let g = relock(&self.tasks.state);
            (
                g.union.clone(),
                g.docs.clone(),
                g.pos.clone(),
                g.as_of,
                g.why.clone(),
            )
        };
        if let Some(w) = why {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: w,
            };
        }
        let Some(union) = union else {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: "no task fold is bound to this fleetd".to_string(),
            };
        };
        let floor = self.floor(terms);
        let (counts, exact) = self.tasks.words.counted(terms);
        let cap = self.int_setting("map.cap.tasks", 6);

        if let (Some(counts), true) = (counts, exact) {
            let mut ranked: Vec<(i64, f64, usize, String)> = Vec::new();
            for (slot, n) in counts {
                if n < floor {
                    continue;
                }
                let Some(rid) = self.tasks.words.get_key(slot) else {
                    continue;
                };
                let Some(held) = docs.get(&rid) else {
                    continue;
                };
                if held.slot != slot {
                    continue;
                }
                if let Some(reg) = region {
                    if held.project.as_deref() != Some(reg) {
                        continue;
                    }
                }
                let title_hits = terms
                    .iter()
                    .filter(|t| held.title_low.contains(t.as_str()))
                    .count();
                let score = (10 * n + if held.is_open { 4 } else { 0 } + 2 * title_hits) as i64;
                let p = pos.get(&rid).copied().unwrap_or(usize::MAX);
                ranked.push((score, held.stamp.unwrap_or(0.0), p, rid));
                if ranked.len().is_multiple_of(4096) && Instant::now() > until {
                    return ReaderOutcome::Timeout;
                }
            }
            ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
            let total = ranked.len();
            let mut hits = Vec::new();
            for (score, _, _, rid) in ranked.into_iter().take(cap) {
                let held = docs.get(&rid);
                let urow = union.get(&rid);
                let title = urow
                    .map(|r| task_val_str(r.whole.get("title")))
                    .unwrap_or_default();
                let priority = urow
                    .map(|r| task_val_str(r.whole.get("priority")))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "-".to_string());
                let status = urow
                    .map(|r| task_val_str(r.whole.get("status")))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "?".to_string());
                hits.push(self.hit(
                    "tasks",
                    rid.clone(),
                    &format!("[{priority} {status}] {title}"),
                    format!("fab task show {rid}"),
                    score as f64,
                    held.and_then(|h| h.stamp),
                    held.and_then(|h| h.project.clone()),
                ));
            }
            return ReaderOutcome::Ok {
                hits,
                count: total,
                exact: true,
                as_of,
                reason: None,
            };
        }

        // Non-exact fallback: scan candidate rids.
        let mut hits = Vec::new();
        for urow in &union.rows {
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let row = &urow.whole;
            let proj = row.get("project").and_then(JsonValue::as_str);
            if let Some(reg) = region {
                if proj != Some(reg) {
                    continue;
                }
            }
            let low = task_text(&urow.rid, row).to_lowercase();
            let matched = coverage(&low, terms);
            if matched.len() < floor {
                continue;
            }
            let title = task_val_str(row.get("title"));
            let title_low = title.to_lowercase();
            let status = task_val_str(row.get("status"));
            let status_s = if status.is_empty() { "?" } else { status.as_str() };
            let priority = task_val_str(row.get("priority"));
            let prio_s = if priority.is_empty() { "-" } else { priority.as_str() };
            let score = (10 * matched.len()
                + if OPEN_STATUSES.contains(&status_s) { 4 } else { 0 }
                + 2 * terms.iter().filter(|t| title_low.contains(t.as_str())).count())
                as f64;
            hits.push(self.hit(
                "tasks",
                urow.rid.clone(),
                &format!("[{prio_s} {status_s}] {title}"),
                format!("fab task show {}", urow.rid),
                score,
                task_stamp(row),
                proj.map(str::to_string),
            ));
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.ts.unwrap_or(0.0).total_cmp(&a.ts.unwrap_or(0.0)))
        });
        let total = hits.len();
        ReaderOutcome::Ok {
            hits,
            count: total,
            exact: true,
            as_of,
            reason: None,
        }
    }

    #[allow(clippy::too_many_arguments)] // the source's fold, terms, deadline and its two row filters, as gen4's read_md took them
    fn read_md<F, K>(
        &self,
        source: &str,
        fold: &FilesFold,
        terms: &[String],
        until: Instant,
        recency: bool,
        owner: F,
        keep_root: K,
    ) -> ReaderOutcome
    where
        F: Fn(&str) -> Option<String>,
        K: Fn(&str) -> bool,
    {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        if let Some((st, why)) = self.not_built(source) {
            return ReaderOutcome::Unready { state: st, why };
        }
        let (docs, pos, order, missing) = {
            let g = relock(&fold.state);
            (
                g.docs.clone(),
                g.pos.clone(),
                g.order.clone(),
                g.missing.clone(),
            )
        };
        if !missing.is_empty() {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: format!("root {} is not a directory", missing.join(", ")),
            };
        }
        let (matched_paths, exact) = fold.words.match_keys(terms, terms.len());
        let candidates: Vec<String> = match matched_paths {
            None => order,
            Some(set) => {
                let mut v: Vec<String> = set.into_iter().filter(|p| pos.contains_key(p)).collect();
                v.sort_by_key(|p| pos.get(p).copied().unwrap_or(usize::MAX));
                v
            }
        };

        let mut found: Vec<(String, i128, usize)> = Vec::new();
        for path in candidates {
            let Some(held) = docs.get(&path) else {
                continue;
            };
            if !keep_root(&path) {
                continue;
            }
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            if exact && recency {
                found.push((path, held.mtime_ns(), 0));
                continue;
            }
            let Ok(raw) = read_bounded(Path::new(&path), MAX_FILE_READ_BYTES) else {
                continue;
            };
            let low = String::from_utf8_lossy(&raw).to_lowercase();
            if has_all(&low, terms) {
                let occ: usize = terms.iter().map(|t| wcount(&low, t, false)).sum();
                found.push((path, held.mtime_ns(), occ));
            }
        }

        let named = |path: &str| -> usize {
            let base = Path::new(path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            terms.iter().filter(|t| base.contains(t.as_str())).count()
        };
        found.sort_by(|a, b| {
            let na = named(&a.0);
            let nb = named(&b.0);
            let va: i128 = if recency { a.1 } else { a.2 as i128 };
            let vb: i128 = if recency { b.1 } else { b.2 as i128 };
            nb.cmp(&na).then_with(|| vb.cmp(&va))
        });

        let cap_src = self.int_setting(&format!("map.cap.{source}"), 4);
        let factor = self.int_setting("map.md_parse_factor", 3);
        let takes_len = (cap_src * factor).min(found.len());
        let parse_cap = self.int_setting("map.parse_cap_bytes", 4_194_304) as u64;

        let mut hits = Vec::new();
        let mut cut: Option<String> = None;
        let mut parsed = 0usize;
        let mut capped = 0usize;

        for (path, mtime_ns, _) in &found[..takes_len] {
            if Instant::now() > until {
                cut = Some(format!(
                    "the wall cut the section parse after {parsed} of {takes_len} files"
                ));
                break;
            }
            let file_size = docs.get(path).map(|m| m.sig.size).unwrap_or(0);
            if parse_cap > 0 && file_size > parse_cap {
                let (line, head) = md_title(Path::new(path));
                let gist_s = if head.is_empty() {
                    "(over the parse cap)".to_string()
                } else {
                    head
                };
                hits.push(self.hit(
                    source,
                    format!("{}:{line}", short_path(path)),
                    &gist_s,
                    format!("Read {path} offset {line}"),
                    (4 * named(path) + 2) as f64,
                    Some((*mtime_ns as f64) / 1e9),
                    owner(path),
                ));
                capped += 1;
                continue;
            }
            let sec = match best_section(Path::new(path), terms, until) {
                Ok(s) => s,
                Err("timeout") => {
                    cut = Some(format!(
                        "the wall cut the section parse after {parsed} of {takes_len} files"
                    ));
                    break;
                }
                Err(_) => continue,
            };
            parsed += 1;
            let head_low = sec.head.to_lowercase();
            let gist_raw = if !sec.head.is_empty() && terms.iter().any(|t| head_low.contains(t.as_str())) {
                sec.head.as_str()
            } else {
                let trimmed = sec.text.trim_matches(|c| matches!(c, '#' | '-' | '*' | ' '));
                if !trimmed.is_empty() {
                    trimmed
                } else {
                    sec.head.as_str()
                }
            };
            let score = (4 * named(path) + if sec.whole { 2 } else { 0 }) as f64
                + (sec.occ.min(50) as f64) / 50.0;
            hits.push(self.hit(
                source,
                format!("{}:{}", short_path(path), sec.line),
                gist_raw,
                format!("Read {path} offset {}", sec.line),
                score,
                Some((*mtime_ns as f64) / 1e9),
                owner(path),
            ));
        }

        if capped > 0 {
            let plural = if capped == 1 { "" } else { "s" };
            let over = format!(
                "{capped} file{plural} over the {parse_cap}-byte parse cap (map.parse_cap_bytes) named by title, not read for a section"
            );
            cut = match cut {
                None => Some(over),
                Some(prev) => Some(format!("{prev}; {over}")),
            };
        }

        if recency {
            hits.sort_by(|a, b| {
                let sa = (a.score / 2.0).floor() as i64;
                let sb = (b.score / 2.0).floor() as i64;
                sb.cmp(&sa)
                    .then_with(|| b.ts.unwrap_or(0.0).total_cmp(&a.ts.unwrap_or(0.0)))
            });
        } else {
            hits.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| b.ts.unwrap_or(0.0).total_cmp(&a.ts.unwrap_or(0.0)))
            });
        }

        ReaderOutcome::Ok {
            hits,
            count: found.len(),
            exact: true,
            as_of: None,
            reason: cut,
        }
    }

    fn read_journals(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        let owner = |path: &str| -> Option<String> {
            Path::new(path)
                .parent()
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .map(str::to_string)
        };
        self.read_md("journals", &self.journals, terms, until, true, owner, |p| {
            match region {
                None => true,
                Some(r) => owner(p).as_deref() == Some(r),
            }
        })
    }

    fn read_docs(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        let owned: Vec<(String, Option<String>)> = if region.is_some() {
            self.doc_roots()
                .into_iter()
                .map(|r| {
                    let o = self.project_for_cwd(&r);
                    (r, o)
                })
                .collect()
        } else {
            Vec::new()
        };
        let owner = |path: &str| -> Option<String> {
            for (r, o) in &owned {
                let prefix = format!("{}/", r.trim_end_matches('/'));
                if path.starts_with(&prefix) {
                    return o.clone();
                }
            }
            None
        };
        self.read_md("docs", &self.docs, terms, until, false, owner, |p| {
            match region {
                None => true,
                Some(r) => owner(p).as_deref() == Some(r),
            }
        })
    }

    fn read_commits(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        if let Some((st, why)) = self.not_built("commits") {
            return ReaderOutcome::Unready { state: st, why };
        }
        let (held, why_map, as_of) = {
            let g = relock(&self.commits.state);
            (g.held.clone(), g.why.clone(), g.as_of)
        };
        let failed = why_map
            .iter()
            .map(|(n, w)| format!("repo {n} UNKNOWN: {w}"))
            .collect::<Vec<_>>()
            .join("; ");
        if held.is_empty() {
            if !failed.is_empty() {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: failed,
                };
            }
            return ReaderOutcome::Ok {
                hits: Vec::new(),
                count: 0,
                exact: true,
                as_of,
                reason: None,
            };
        }
        let floor = self.floor(terms);
        let (counts_opt, mut exact) = self.commits.words.counted(terms);
        let counts: HashMap<usize, usize> = match counts_opt {
            Some(c) => c,
            None => {
                exact = false;
                let mut m = HashMap::new();
                for h in held.values() {
                    for &(_, s) in &h.slots {
                        if let Some(k) = self.commits.words.get_key(s) {
                            m.insert(s, coverage(&k.subject_low, terms).len());
                        }
                    }
                }
                m
            }
        };
        let mut ranked: Vec<(i64, i64, usize, CommitKey)> = Vec::new();
        for (idx, (slot, n)) in counts.into_iter().enumerate() {
            if idx % 4096 == 0 && Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            if n < floor {
                continue;
            }
            let Some(k) = self.commits.words.get_key(slot) else {
                continue;
            };
            if let Some(reg) = region {
                if k.project.as_deref() != Some(reg) {
                    continue;
                }
            }
            let subj_bonus = terms
                .iter()
                .filter(|t| k.subject_low.contains(t.as_str()))
                .count();
            let score = (10 * n + 2 * subj_bonus) as i64;
            ranked.push((score, k.ts, slot, k));
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
        let total = ranked.len();
        let cap = self.int_setting("map.cap.commits", 4);
        let mut hits = Vec::new();
        for (score, _, _, k) in ranked.into_iter().take(cap) {
            let short_sha: String = k.sha.chars().take(10).collect();
            let date = format_ymd_utc(k.ts);
            hits.push(self.hit(
                "commits",
                format!("{}:{short_sha}", k.name),
                &format!("{date} {}", k.subject),
                format!("git -C {} show {short_sha}", short_path(&k.path)),
                score as f64,
                Some(k.ts as f64),
                k.project,
            ));
        }
        ReaderOutcome::Ok {
            hits,
            count: total,
            exact,
            as_of,
            reason: if failed.is_empty() { None } else { Some(failed) },
        }
    }

    fn read_chat(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        if let Some((st, why)) = self.not_built("chat") {
            return ReaderOutcome::Unready { state: st, why };
        }
        let Some(chat_dir) = &self.chat_dir else {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: "no chat dir is bound to this fleetd".to_string(),
            };
        };
        let (slots_opt, exact) = self.rooms.words.slots(terms, terms.len());
        let slots: Vec<usize> = match slots_opt {
            Some(s) => s.into_iter().collect(),
            None => self.rooms.words.live_slots(),
        };
        let project_names: Vec<String> = if region.is_some() {
            self.projects().keys().cloned().collect()
        } else {
            Vec::new()
        };
        let cap = self.int_setting("map.cap.chat", 4);

        let (order, room_names, offsets, lengths, stamps) = {
            let g = relock(&self.rooms.state);
            let ord: HashMap<String, usize> = g
                .rooms
                .keys()
                .enumerate()
                .map(|(i, r)| (r.clone(), i))
                .collect();
            (
                ord,
                g.room_names.clone(),
                g.offset.clone(),
                g.length.clone(),
                g.ts.clone(),
            )
        };

        let mut mine: HashMap<String, bool> = HashMap::new();
        let mut matched_rows: Vec<(f64, usize, u64, usize, String)> = Vec::new();
        for (i, s) in slots.into_iter().enumerate() {
            if i % 4096 == 0 && Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let Some(rid) = self.rooms.words.get_key(s) else {
                continue;
            };
            let Some(room) = room_names.get(rid) else {
                continue;
            };
            let Some(&ord) = order.get(room) else {
                continue;
            };
            if let Some(reg) = region {
                let ok = *mine
                    .entry(room.clone())
                    .or_insert_with(|| room_project(room, &project_names).as_deref() == Some(reg));
                if !ok {
                    continue;
                }
            }
            let ts = stamps.get(s).copied().unwrap_or(f64::NAN);
            let ts_key = if ts.is_nan() { 0.0 } else { ts };
            let off = offsets.get(s).copied().unwrap_or(0);
            matched_rows.push((ts_key, ord, off, s, room.clone()));
        }

        let seen_total = matched_rows.len();
        matched_rows.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let take_n = if exact { cap } else { cap.saturating_mul(CHAT_TRIES) };
        let mut count: usize = if exact { seen_total } else { 0 };
        let mut hits = Vec::new();
        let mut handles: HashMap<String, File> = HashMap::new();

        for (_, _, at, s, room) in matched_rows.into_iter().take(take_n) {
            if exact && hits.len() >= cap {
                break;
            }
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let len = lengths.get(s).copied().unwrap_or(0) as usize;
            let file = match handles.entry(room.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    // fail-open-allow: a room file that does not open is skipped; the source names it unread, as gen3 does
                    let Ok(f) = File::open(chat_dir.join(format!("{room}.jsonl"))) else {
                        continue;
                    };
                    v.insert(f)
                }
            };
            if file.seek(SeekFrom::Start(at)).is_err() {
                continue;
            }
            let mut raw = vec![0u8; len];
            if file.read_exact(&mut raw).is_err() {
                continue;
            }
            let raw_str = String::from_utf8_lossy(&raw);
            if !exact && !has_all(&raw_str.to_lowercase(), terms) {
                continue;
            }
            let Ok(JsonValue::Object(obj)) = jparse(&raw_str) else {
                if exact {
                    count = count.saturating_sub(1);
                }
                continue;
            };
            let text = obj
                .get("text")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            if !has_all(&text.to_lowercase(), terms) {
                if exact {
                    count = count.saturating_sub(1);
                }
                continue;
            }
            if !exact {
                count += 1;
            }
            if hits.len() < cap {
                let rid = obj
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("?");
                let from = obj
                    .get("from")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("?");
                // `pk.parse_ts_epoch(m.get("ts"))`: only a string is a timestamp (a number is None, as in Python).
                let ts_val = obj.get("ts").and_then(|v| match v {
                    JsonValue::String(s) => parse_ts_epoch_str(s).map(|n| n as f64),
                    _ => None,
                });
                hits.push(self.hit(
                    "chat",
                    format!("room:{room}:{rid}"),
                    &format!("{}: {text}", dsan(from)),
                    format!("fleet chat read --id {rid} --full"),
                    1.0,
                    ts_val,
                    region.map(str::to_string),
                ));
            }
        }
        ReaderOutcome::Ok {
            hits,
            count,
            exact: true,
            as_of: None,
            reason: None,
        }
    }

    fn read_cv(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        let limit = self.int_setting("map.cv_limit", 10);
        let now = Instant::now();
        if now >= until {
            return ReaderOutcome::Timeout;
        }
        let left = until.saturating_duration_since(now);
        let refused: Vec<&String> = terms.iter().filter(|t| !search_word(t)).collect();
        if !refused.is_empty() || terms.is_empty() {
            let repr = format!(
                "[{}]",
                refused
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: format!(
                    "cv query refused: punctuation fragments or numbers {repr}; no terms were dropped"
                ),
            };
        }
        let ceiling = self.int_setting("map.cv_max_inflight", 4);
        {
            let mut seats = relock(&self.cv_seats);
            if *seats >= ceiling {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: format!(
                        "cv is already running {ceiling} searches (map.cv_max_inflight); this one was refused, not queued"
                    ),
                };
            }
            *seats += 1;
        }
        let exe = self.str_setting("sessions.cv_exe", "cv");
        let query_str = terms.join(" ");
        let args = vec![
            "--frozen".to_string(),
            "search".to_string(),
            "--json".to_string(),
            "--limit".to_string(),
            limit.to_string(),
            "--".to_string(),
            query_str,
        ];
        // catalog.py `cv_env(home)`: the caller's CLUSTERVISION_CLAUDE_ROOTS first, then every seat's transcript root
        // (deduped, first seen), so cv searches the seats' sessions as the Python front's cv leg does; and
        // `with_cv_tmpdir`: `sessions.cv_tmpdir` becomes TMPDIR only when it names a directory here.
        let mut envs: Vec<(&str, String)> = Vec::new();
        let mut roots: Vec<String> = std::env::var("CLUSTERVISION_CLAUDE_ROOTS")
            .unwrap_or_default()
            .split(':')
            .filter(|part| !part.is_empty())
            .map(String::from)
            .collect();
        for seat_root in seat_claude_roots(&self.fleet_global) {
            if !roots.contains(&seat_root) {
                roots.push(seat_root);
            }
        }
        if !roots.is_empty() {
            envs.push(("CLUSTERVISION_CLAUDE_ROOTS", roots.join(":")));
        }
        let tmpdir = self.str_setting("sessions.cv_tmpdir", "").trim().to_string();
        if !tmpdir.is_empty() && Path::new(&tmpdir).is_dir() {
            envs.push(("TMPDIR", tmpdir));
        }
        let env_refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let cmd_res = run_bounded_cmd(&exe, &args, &env_refs, left);
        {
            let mut seats = relock(&self.cv_seats);
            *seats = seats.saturating_sub(1);
        }
        let (rc, out, _err) = match cmd_res {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: CV_CLAUSE.to_string(),
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                return ReaderOutcome::Timeout;
            }
            Err(e) => {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: format!("OSError: {e}"),
                };
            }
        };
        let out_str = String::from_utf8_lossy(&out);
        let trimmed = out_str.trim();
        if rc != 0 || !(trimmed.starts_with('[') || trimmed.starts_with('{')) {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: "cv search answered without its JSON hits".to_string(),
            };
        }
        let Ok(parsed) = jparse(trimmed) else {
            return ReaderOutcome::Unready {
                state: STATE_UNREADABLE,
                why: "cv search answered without its JSON hits".to_string(),
            };
        };
        let (rows, total) = match parsed {
            JsonValue::Array(a) => (a, None),
            JsonValue::Object(m) => {
                let total = match m.get("total") {
                    Some(JsonValue::Number(n)) => n.as_u64().map(|u| u as usize),
                    _ => None,
                };
                match m.get("hits") {
                    Some(JsonValue::Array(a)) => (a.clone(), total),
                    _ => {
                        return ReaderOutcome::Unready {
                            state: STATE_UNREADABLE,
                            why: "cv search answered without its JSON hits".to_string(),
                        };
                    }
                }
            }
            _ => {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: "cv search answered without its JSON hits".to_string(),
                };
            }
        };
        let raw_len = rows.len();
        let mut hits = Vec::new();
        for h in rows {
            let sid = h
                .get("id")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string();
            let owner = if region.is_some() {
                let cwd = h.get("cwd").and_then(JsonValue::as_str).unwrap_or("");
                self.project_for_cwd(cwd)
            } else {
                None
            };
            if let Some(reg) = region {
                if owner.as_deref() != Some(reg) {
                    continue;
                }
            }
            let updated: String = h
                .get("updated_at")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .chars()
                .take(10)
                .collect();
            let title = h
                .get("title")
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| h.get("snippet").and_then(JsonValue::as_str))
                .unwrap_or("");
            let score = match h.get("score") {
                Some(JsonValue::Number(n)) => n.as_f64().unwrap_or(0.0),
                _ => 0.0,
            };
            hits.push(self.hit(
                "cv",
                format!("cv:{sid}"),
                &format!("{updated} {title}"),
                format!("cv show {sid}"),
                score,
                None,
                owner,
            ));
        }
        if region.is_none() {
            if let Some(t) = total {
                return ReaderOutcome::Ok {
                    hits,
                    count: t,
                    exact: true,
                    as_of: None,
                    reason: None,
                };
            }
        }
        let count = hits.len();
        ReaderOutcome::Ok {
            hits,
            count,
            exact: raw_len < limit,
            as_of: None,
            reason: None,
        }
    }

    fn read_verbs(&self, terms: &[String], until: Instant, region: Option<&str>) -> ReaderOutcome {
        if region.is_some() {
            return ReaderOutcome::Ok {
                hits: Vec::new(),
                count: 0,
                exact: true,
                as_of: None,
                reason: None,
            };
        }
        if Instant::now() > until {
            return ReaderOutcome::Timeout;
        }
        let rows = match self.verbs() {
            Ok(r) => r,
            Err(why) => {
                return ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why,
                };
            }
        };
        let mut hits = Vec::new();
        for (name, doc) in rows {
            if Instant::now() > until {
                return ReaderOutcome::Timeout;
            }
            let combined = format!("{name} {doc}").to_lowercase();
            if !has_all(&combined, terms) {
                continue;
            }
            let name_low = name.to_lowercase();
            let name_hits = terms.iter().filter(|t| name_low.contains(t.as_str())).count();
            let score = (3 * name_hits) as f64 + 1.0 / (1.0 + (doc.len() as f64) / 400.0);
            hits.push(self.hit(
                "verbs",
                name.clone(),
                doc,
                format!("{name} --help"),
                score,
                None,
                None,
            ));
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        let count = hits.len();
        ReaderOutcome::Ok {
            hits,
            count,
            exact: true,
            as_of: None,
            reason: None,
        }
    }

    fn run_source(
        &self,
        source: &str,
        terms: &[String],
        project: Option<&str>,
        until: Instant,
        region: Option<&str>,
    ) -> (ReaderOutcome, Instant, Instant) {
        let began = Instant::now();
        let outcome = if began > until {
            ReaderOutcome::Timeout
        } else {
            match source {
                "store" => self.read_store(terms, project, until, region),
                "tasks" => self.read_tasks(terms, until, region),
                "journals" => self.read_journals(terms, until, region),
                "docs" => self.read_docs(terms, until, region),
                "commits" => self.read_commits(terms, until, region),
                "chat" => self.read_chat(terms, until, region),
                "cv" => self.read_cv(terms, until, region),
                "verbs" => self.read_verbs(terms, until, region),
                _ => ReaderOutcome::Unready {
                    state: STATE_UNREADABLE,
                    why: format!("unknown source: {source}"),
                },
            }
        };
        let ended = Instant::now();
        (outcome, began, ended)
    }

    fn allot(&self, recs: &mut [SourceRecord], budget: usize) {
        let mut room = budget.saturating_sub(recs.len());
        let caps: Vec<usize> = recs
            .iter()
            .map(|r| self.int_setting(&format!("map.cap.{}", r.source), 4).min(r.hits.len()))
            .collect();
        let mut take = vec![0usize; recs.len()];
        let mut moved = true;
        while room > 0 && moved {
            moved = false;
            for i in 0..recs.len() {
                if room > 0 && take[i] < caps[i] {
                    take[i] += 1;
                    room -= 1;
                    moved = true;
                }
            }
        }
        for (i, r) in recs.iter_mut().enumerate() {
            r.hits.truncate(take[i]);
            r.shown = r.hits.len();
            if r.readable {
                r.truncated = r.shown < r.count.unwrap_or(0) || !r.count_exact;
            }
        }
    }

    // -- public query / regions / trailhead ------------------------------

    pub fn query(
        self: &Arc<Self>,
        q: &str,
        budget: Option<usize>,
        sources: Option<&[String]>,
        project: Option<&str>,
        deadline_s: Option<f64>,
        region: Option<&str>,
    ) -> QueryResult {
        let t0 = Instant::now();
        let budget = budget.unwrap_or_else(|| self.int_setting("map.budget_lines", 30));
        let key_name = if deadline_s.is_none() {
            "map.wall_budget_s"
        } else {
            "the caller's deadline_s"
        };
        let deadline_s = deadline_s.unwrap_or_else(|| self.float_setting("map.wall_budget_s", 3.0));
        let want: Vec<String> = match sources {
            Some(s) if !s.is_empty() => s.to_vec(),
            _ => SOURCES.iter().map(|s| s.to_string()).collect(),
        };
        let terms = terms_of(q, &self.stopwords());
        let mut out = QueryResult {
            query: q.to_string(),
            terms: terms.clone(),
            budget,
            project: project.map(str::to_string),
            elapsed_ms: 0,
            error: None,
            region: None,
            sources: Vec::new(),
            answered: Vec::new(),
            unanswered: Vec::new(),
            partial: false,
        };
        let bad: Vec<&str> = want
            .iter()
            .map(String::as_str)
            .filter(|s| !SOURCES.contains(s))
            .collect();
        if !bad.is_empty() {
            out.error = Some(format!(
                "unknown source: {} (sources: {})",
                bad.join(", "),
                SOURCES.join(", ")
            ));
            return out;
        }
        if terms.is_empty() {
            out.error = Some(format!("empty query: '{q}' has no searchable words"));
            return out;
        }
        let mut region_name: Option<String> = None;
        if let Some(reg) = region {
            let (kind, name, why) = self.region_project(reg);
            let mut rm = JsonMap::new();
            rm.insert("address".into(), JsonValue::String(reg.to_string()));
            rm.insert("kind".into(), JsonValue::String(kind));
            rm.insert(
                "project".into(),
                match &name {
                    Some(n) => JsonValue::String(n.clone()),
                    None => JsonValue::Null,
                },
            );
            rm.insert("known".into(), JsonValue::Bool(why.is_none()));
            rm.insert(
                "reason".into(),
                match &why {
                    Some(w) => JsonValue::String(w.clone()),
                    None => JsonValue::Null,
                },
            );
            out.region = Some(JsonValue::Object(rm));
            if let Some(w) = why {
                out.error = Some(w.clone());
                out.sources = want
                    .iter()
                    .map(|s| SourceRecord::unknown(s, STATE_UNREADABLE, w.clone(), 0))
                    .collect();
                return out;
            }
            region_name = name;
        }

        let until = t0 + fleetd_infra::time::safe_duration_secs(deadline_s.max(0.0));
        let rem_for_build = until
            .saturating_duration_since(Instant::now())
            .as_secs_f64();
        self.current(true, Some(rem_for_build));

        // Run `cv` in a parallel thread beside the in-memory readers.
        let cv_slot: Arc<Mutex<Option<(ReaderOutcome, Instant, Instant)>>> =
            Arc::new(Mutex::new(None));
        let cv_cv = Arc::new(Condvar::new());
        let has_cv = want.iter().any(|s| s == "cv");
        if has_cv {
            let me = Arc::clone(self);
            let terms_c = terms.clone();
            let proj_c = project.map(str::to_string);
            let reg_c = region_name.clone();
            let slot_c = Arc::clone(&cv_slot);
            let cv_c = Arc::clone(&cv_cv);
            let _ = thread::Builder::new()
                .name("map-cv".to_string())
                .spawn(move || {
                    let res = me.run_source("cv", &terms_c, proj_c.as_deref(), until, reg_c.as_deref());
                    *relock(&slot_c) = Some(res);
                    cv_c.notify_all();
                });
        }

        let mut got: HashMap<String, (ReaderOutcome, Instant, Instant)> = HashMap::new();
        for s in &want {
            if s != "cv" {
                let res = self.run_source(s, &terms, project, until, region_name.as_deref());
                got.insert(s.clone(), res);
            }
        }

        if has_cv {
            let mut guard = relock(&cv_slot);
            while guard.is_none() {
                let now = Instant::now();
                if now >= until {
                    break;
                }
                let rem = until.saturating_duration_since(now);
                let (g, tr) = cv_cv
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
                if tr.timed_out() {
                    break;
                }
            }
            if let Some(res) = guard.take() {
                got.insert("cv".to_string(), res);
            }
        }

        let mut recs = Vec::with_capacity(want.len());
        for s in &want {
            let (outcome, began, ended) = got
                .remove(s)
                .unwrap_or((ReaderOutcome::Timeout, t0, Instant::now()));
            let ms = ended.saturating_duration_since(began).as_millis() as i64;
            match outcome {
                ReaderOutcome::Timeout => {
                    if FOLDED.contains(&s.as_str()) {
                        if let Some((st, why)) = self.not_built(s) {
                            recs.push(SourceRecord::unknown(s, st, why, ms));
                            continue;
                        }
                    }
                    let msg = if began > until {
                        format!(
                            "timed out: the wall was {deadline_s}s ({key_name}) and was spent before this source started"
                        )
                    } else {
                        format!(
                            "timed out: the wall was {deadline_s}s ({key_name}); this source was cut after {ms} ms"
                        )
                    };
                    recs.push(SourceRecord::unknown(s, STATE_TIMED_OUT, msg, ms));
                }
                ReaderOutcome::Unready { state, why } => {
                    recs.push(SourceRecord::unknown(s, state, why, ms));
                }
                ReaderOutcome::Ok {
                    mut hits,
                    mut count,
                    exact,
                    as_of,
                    reason,
                } => {
                    if let Some(ref reg) = region_name {
                        let before = hits.len();
                        hits.retain(|h| h.project.as_deref() == Some(reg.as_str()));
                        count = count.saturating_sub(before - hits.len());
                    }
                    recs.push(SourceRecord::ok(s, count, exact, ms, as_of, hits, reason));
                }
            }
        }

        self.allot(&mut recs, budget);
        out.answered = recs
            .iter()
            .filter(|r| r.readable)
            .map(|r| r.source.clone())
            .collect();
        out.unanswered = recs
            .iter()
            .filter(|r| !r.readable)
            .map(|r| (r.source.clone(), r.state.clone(), r.reason.clone()))
            .collect();
        out.partial = !out.unanswered.is_empty()
            || recs.iter().any(|r| r.readable && r.reason.is_some());
        out.sources = recs;
        out.elapsed_ms = t0.elapsed().as_millis() as i64;
        out
    }

    pub fn regions(&self, project: Option<&str>) -> RegionsResult {
        let t0 = Instant::now();
        let mut regs: Vec<RegionEntry> = Vec::new();
        let mut avail: Vec<SourceRecord> = Vec::new();

        // 1. projects
        {
            let b = Instant::now();
            let mut rows = Vec::new();
            for (n, rec) in self.active_projects(project) {
                let p = rec.get("path").and_then(JsonValue::as_str).unwrap_or("");
                rows.push(RegionEntry {
                    kind: "project".into(),
                    name: n.clone(),
                    address: format!("project:{n}"),
                    drill: format!("fleet map --trailhead {n}"),
                    count: None,
                    gist: self.gist(&short_path(p)),
                    project: Some(n),
                    source: "projects".into(),
                    extra: JsonMap::new(),
                });
            }
            avail.push(SourceRecord::avail("projects", rows.len(), b.elapsed().as_millis() as i64));
            regs.extend(rows);
        }

        // 2. lanes
        {
            let b = Instant::now();
            let mut rows = Vec::new();
            for (n, rec) in self.active_projects(project) {
                let p = rec.get("path").and_then(JsonValue::as_str).unwrap_or("");
                let wt = Path::new(p).join(".git").join("worktrees");
                if let Ok(rd) = fs::read_dir(&wt) {
                    let trees = rd.count();
                    rows.push(RegionEntry {
                        kind: "lanes".into(),
                        name: n.clone(),
                        address: format!("lanes:{n}"),
                        drill: format!("fab work list --json (in {})", short_path(p)),
                        count: Some(trees),
                        gist: self.gist("worktrees"),
                        project: Some(n),
                        source: "lanes".into(),
                        extra: JsonMap::new(),
                    });
                }
            }
            avail.push(SourceRecord::avail("lanes", rows.len(), b.elapsed().as_millis() as i64));
            regs.extend(rows);
        }

        // 3. rooms
        {
            let b = Instant::now();
            match &self.chat_dir {
                None => {
                    avail.push(SourceRecord::unknown(
                        "rooms",
                        STATE_UNREADABLE,
                        "no chat index is bound to this fleetd".to_string(),
                        b.elapsed().as_millis() as i64,
                    ));
                }
                Some(chat_dir) => match RoomsFold::list_rooms(chat_dir) {
                    Err(e) => {
                        avail.push(SourceRecord::unknown(
                            "rooms",
                            STATE_UNREADABLE,
                            launder(&e),
                            b.elapsed().as_millis() as i64,
                        ));
                    }
                    Ok(_) if self.replaying.load(Ordering::Acquire) => {
                        avail.push(SourceRecord::unknown(
                            "rooms",
                            STATE_BUILDING,
                            BUILDING.to_string(),
                            b.elapsed().as_millis() as i64,
                        ));
                    }
                    Ok(all_names) => {
                        let names: Vec<String> = all_names
                            .into_iter()
                            .filter(|n| project.is_none_or(|p| n.starts_with(p)))
                            .collect();
                        let state = relock(&self.rooms.state);
                        let mut rows = Vec::new();
                        for room in names {
                            let (count, last_bytes) = match state.rooms.get(&room) {
                                Some(h) => (Some(h.rows), Some(h.last.as_slice())),
                                None => (None, None),
                            };
                            let gist_raw = last_bytes
                                .and_then(|b| std::str::from_utf8(b).ok())
                                .and_then(|s| jparse(s).ok())
                                .and_then(|v| match v {
                                    JsonValue::Object(m) => {
                                        let from = m.get("from").and_then(JsonValue::as_str).unwrap_or("");
                                        let text = m.get("text").and_then(JsonValue::as_str).unwrap_or("");
                                        Some(format!("{}: {text}", dsan(from)))
                                    }
                                    _ => None,
                                })
                                .unwrap_or_default();
                            rows.push(RegionEntry {
                                kind: "room".into(),
                                name: room.clone(),
                                address: format!("room:{room}"),
                                drill: format!("fleet chat read --room {room}"),
                                count,
                                gist: self.gist(&gist_raw),
                                project: None,
                                source: "rooms".into(),
                                extra: JsonMap::new(),
                            });
                        }
                        avail.push(SourceRecord::avail("rooms", rows.len(), b.elapsed().as_millis() as i64));
                        regs.extend(rows);
                    }
                },
            }
        }

        // 4. store
        {
            let b = Instant::now();
            let entries = load_all_rows(&self.fleet_global, project, crate::time::now());
            let mut by: BTreeMap<String, usize> = BTreeMap::new();
            for e in entries {
                let t = if e.entry_type.is_empty() { "?" } else { e.entry_type.as_str() };
                *by.entry(format!("store:{t}")).or_insert(0) += 1;
                if !e.display.domain.is_empty() {
                    *by.entry(format!("store:domain:{}", e.display.domain)).or_insert(0) += 1;
                }
            }
            let mut rows = Vec::new();
            for (k, c) in by {
                let name = k.strip_prefix("store:").unwrap_or(&k).to_string();
                let drill = if k.matches(':').count() == 1 {
                    format!("fleet store list --type {name}")
                } else {
                    "fleet store list --all".to_string()
                };
                rows.push(RegionEntry {
                    kind: "store-domain".into(),
                    name,
                    address: k,
                    drill,
                    count: Some(c),
                    gist: String::new(),
                    project: project.map(str::to_string),
                    source: "store".into(),
                    extra: JsonMap::new(),
                });
            }
            avail.push(SourceRecord::avail("store", rows.len(), b.elapsed().as_millis() as i64));
            regs.extend(rows);
        }

        // 5. journals
        {
            let b = Instant::now();
            let mut rows = Vec::new();
            for d in self.journal_roots() {
                let name = Path::new(&d)
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(p) = project {
                    if name != p {
                        continue;
                    }
                }
                let files = self.journals.walk(Path::new(&d));
                let newest = files
                    .iter()
                    .filter_map(|p| {
                        let m = fs::metadata(p).ok()?;
                        let ns = (m.mtime() as i128) * 1_000_000_000 + (m.mtime_nsec() as i128);
                        let base = Path::new(p).file_name()?.to_str()?.to_string();
                        Some((ns, base))
                    })
                    .max()
                    .map(|(_, b)| b)
                    .unwrap_or_default();
                rows.push(RegionEntry {
                    kind: "journal".into(),
                    name: name.clone(),
                    address: short_path(&d),
                    drill: format!("ls {d}"),
                    count: Some(files.len()),
                    gist: self.gist(&newest),
                    project: Some(name),
                    source: "journals".into(),
                    extra: JsonMap::new(),
                });
            }
            avail.push(SourceRecord::avail("journals", rows.len(), b.elapsed().as_millis() as i64));
            regs.extend(rows);
        }

        // 6. docs
        {
            let b = Instant::now();
            let roots = self.doc_roots();
            let missing: Vec<&String> = roots.iter().filter(|r| !Path::new(r).is_dir()).collect();
            if !missing.is_empty() {
                let joined = missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
                avail.push(SourceRecord::unknown(
                    "docs",
                    STATE_UNREADABLE,
                    format!("doc root {joined} is not a directory (map.doc_roots)"),
                    b.elapsed().as_millis() as i64,
                ));
            } else {
                let mut rows = Vec::new();
                for r in &roots {
                    let base = Path::new(r)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(r)
                        .to_string();
                    let count = self.docs.walk(Path::new(r)).len();
                    rows.push(RegionEntry {
                        kind: "docs".into(),
                        name: base,
                        address: short_path(r),
                        drill: format!("ls {r}"),
                        count: Some(count),
                        gist: String::new(),
                        project: None,
                        source: "docs".into(),
                        extra: JsonMap::new(),
                    });
                }
                avail.push(SourceRecord::avail("docs", rows.len(), b.elapsed().as_millis() as i64));
                regs.extend(rows);
            }
        }

        // 7. verbs
        {
            let b = Instant::now();
            match self.verbs() {
                Err(why) => {
                    avail.push(SourceRecord::unknown(
                        "verbs",
                        STATE_UNREADABLE,
                        why,
                        b.elapsed().as_millis() as i64,
                    ));
                }
                Ok(vrows) => {
                    let mut rows = Vec::with_capacity(vrows.len());
                    for (n, doc) in vrows {
                        rows.push(RegionEntry {
                            kind: "highway".into(),
                            name: n.clone(),
                            address: n.clone(),
                            drill: format!("{n} --help"),
                            count: None,
                            gist: self.gist(doc),
                            project: None,
                            source: "verbs".into(),
                            extra: JsonMap::new(),
                        });
                    }
                    avail.push(SourceRecord::avail("verbs", rows.len(), b.elapsed().as_millis() as i64));
                    regs.extend(rows);
                }
            }
        }

        // 8. boxes: the producer's v1 box map over HTTP (boxmap.rs, gen3 fleetd/boxmap.py)
        {
            let b = Instant::now();
            let policy = boxmap::Policy {
                url: self.str_setting("map.box_map.url", ""),
                timeout_s: self.float_setting("map.box_map.timeout_s", 2.0),
                max_bytes: self.int_setting("map.box_map.max_bytes", 1_048_576),
                stale_after_s: self.float_setting("map.box_map.stale_after_s", 2100.0),
            };
            match boxmap::read(&policy) {
                Err(why) => avail.push(SourceRecord::unknown(
                    "boxes",
                    STATE_UNREADABLE,
                    why,
                    b.elapsed().as_millis() as i64,
                )),
                Ok(map) => {
                    let rows = map.regions(|g| self.gist(g));
                    let mut rec = SourceRecord::avail("boxes", rows.len(), b.elapsed().as_millis() as i64);
                    rec.as_of = Some(map.as_of);
                    rec.extra = map.meta;
                    avail.push(rec);
                    regs.extend(rows);
                }
            }
        }

        RegionsResult {
            project: project.map(str::to_string),
            regions: regs,
            sources: avail,
            elapsed_ms: t0.elapsed().as_millis() as i64,
        }
    }

    pub fn trailhead(self: &Arc<Self>, project: &str) -> TrailheadResult {
        let t0 = Instant::now();
        let budget = self.int_setting("map.trailhead_lines", 24);
        let each = self.int_setting("map.trailhead_each", 3);
        let rec = self.projects().get(project).cloned();
        let proj_path = rec
            .as_ref()
            .and_then(|r| r.get("path"))
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("UNREGISTERED");
        let mut lines = vec![format!("trailhead {project}: {}", short_path(proj_path))];
        self.current(true, None);
        let mut avail: Vec<SourceRecord> = Vec::new();

        // 1. journals
        if self.replaying.load(Ordering::Acquire) {
            lines.push(format!("journals: {BUILDING}"));
            avail.push(SourceRecord::unknown("journals", STATE_BUILDING, BUILDING.to_string(), 0));
        } else {
            let docs = relock(&self.journals.state).docs.clone();
            let mut files: Vec<(i128, String)> = docs
                .into_iter()
                .filter(|(p, _)| {
                    Path::new(p)
                        .parent()
                        .and_then(Path::parent)
                        .and_then(Path::file_name)
                        .and_then(|s| s.to_str())
                        == Some(project)
                })
                .map(|(p, m)| (m.mtime_ns(), p))
                .collect();
            files.sort_by(|a, b| b.cmp(a));
            let mut out = Vec::new();
            for (_, p) in files.into_iter().take(each) {
                let (line, title) = md_title(Path::new(&p));
                let fallback = Path::new(&p)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&p);
                let g = if title.is_empty() { fallback } else { title.as_str() };
                out.push(format!("  journal {}:{line} {}", short_path(&p), self.gist(g)));
            }
            lines.push(format!("journals {}", out.len()));
            avail.push(SourceRecord::avail("journals", out.len(), 0));
            lines.extend(out);
        }

        // 2. tasks
        {
            let not_built = self.not_built("tasks");
            let (union, why) = {
                let g = relock(&self.tasks.state);
                (g.union.clone(), g.why.clone())
            };
            let err = not_built.or_else(|| why.map(|w| (STATE_UNREADABLE, w)));
            if let Some((state, w)) = err {
                if state == STATE_BUILDING {
                    lines.push(format!("tasks: {w}"));
                } else {
                    lines.push(format!("tasks {}: {w}", state.to_uppercase()));
                }
                avail.push(SourceRecord::unknown("tasks", state, w, 0));
            } else if let Some(union) = union {
                let ranks: Vec<String> = self
                    .setting("tasks.priorities")
                    .and_then(|v| match v {
                        JsonValue::Array(a) => Some(
                            a.into_iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect(),
                        ),
                        _ => None,
                    })
                    .filter(|v: &Vec<String>| !v.is_empty())
                    .unwrap_or_else(|| vec!["P0".into(), "P1".into(), "P2".into(), "P3".into()]);
                let shown: Vec<String> = ranks.into_iter().take(2).collect();
                let mut rows: Vec<(usize, f64, String, String, String)> = Vec::new();
                for urow in &union.rows {
                    let r = &urow.whole;
                    if r.get("project").and_then(JsonValue::as_str) != Some(project) {
                        continue;
                    }
                    let status = task_val_str(r.get("status"));
                    if !OPEN_STATUSES.contains(&status.as_str()) {
                        continue;
                    }
                    let prio = task_val_str(r.get("priority"));
                    let Some(rank_idx) = shown.iter().position(|s| s == &prio) else {
                        continue;
                    };
                    let title = task_val_str(r.get("title"));
                    rows.push((rank_idx, task_stamp(r).unwrap_or(0.0), urow.rid.clone(), prio, title));
                }
                rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.total_cmp(&a.1)));
                let mut out = Vec::new();
                for (_, _, rid, prio, title) in rows.into_iter().take(each) {
                    out.push(format!(
                        "  task {rid} {}",
                        self.gist(&format!("[{prio}] {title}"))
                    ));
                }
                lines.push(format!("tasks {}", out.len()));
                avail.push(SourceRecord::avail("tasks", out.len(), 0));
                lines.extend(out);
            } else {
                let w = "no task fold is bound to this fleetd".to_string();
                lines.push(format!("tasks UNREADABLE: {w}"));
                avail.push(SourceRecord::unknown("tasks", STATE_UNREADABLE, w, 0));
            }
        }

        // 3. store
        {
            let target_scope = format!("project:{project}");
            let es: Vec<StoreEntry> = load_all_rows(&self.fleet_global, Some(project), crate::time::now())
                .into_iter()
                .filter(|e| e.scope == target_scope)
                .collect();
            let pinned = es.iter().filter(|e| e.load_class == "always").count();
            let line = format!(
                "  store fleet store list --project {project} {} project entries, {pinned} pinned",
                es.len()
            );
            lines.push("store 1".to_string());
            lines.push(line);
            avail.push(SourceRecord::avail("store", 1, 0));
        }

        // 4. rooms
        if self.replaying.load(Ordering::Acquire) {
            lines.push(format!("rooms: {BUILDING}"));
            avail.push(SourceRecord::unknown("rooms", STATE_BUILDING, BUILDING.to_string(), 0));
        } else {
            let state = relock(&self.rooms.state);
            let mut rows: Vec<(usize, String)> = state
                .rooms
                .iter()
                .filter(|(n, _)| n.starts_with(project))
                .map(|(n, h)| (h.rows, n.clone()))
                .collect();
            rows.sort_by(|a, b| b.cmp(a));
            let mut out = Vec::new();
            for (c, n) in rows.into_iter().take(each) {
                out.push(format!("  room room:{n} {c} rows"));
            }
            lines.push(format!("rooms {}", out.len()));
            avail.push(SourceRecord::avail("rooms", out.len(), 0));
            lines.extend(out);
        }

        // 5. verbs
        {
            let mut out = Vec::new();
            if let Ok(vrows) = self.verbs() {
                for (n, doc) in vrows.iter().take(each) {
                    out.push(format!("  verb {n} {}", self.gist(doc)));
                }
            }
            lines.push(format!("verbs {}", out.len()));
            avail.push(SourceRecord::avail("verbs", out.len(), 0));
            lines.extend(out);
        }

        lines.truncate(budget);
        TrailheadResult {
            project: project.to_string(),
            lines,
            sources: avail,
            elapsed_ms: t0.elapsed().as_millis() as i64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn words_fts5_prefix_add_drop_and_counted() {
        let w: Words<String> = Words::new();
        let s0 = w
            .add("doc-a".to_string(), &words_blob_str("quasar rig-adapter fts5"))
            .unwrap();
        let _s1 = w
            .add("doc-b".to_string(), &words_blob_str("quasar other"))
            .unwrap();
        w.publish();

        let (matched, exact) = w.match_keys(&["quasar".into()], 1);
        assert!(exact);
        let set = matched.unwrap();
        assert_eq!(
            set.into_iter().collect::<BTreeSet<_>>(),
            ["doc-a".to_string(), "doc-b".to_string()].into_iter().collect()
        );

        let (matched2, exact2) = w.match_keys(&["adapter".into()], 1);
        assert!(exact2);
        assert_eq!(
            matched2.unwrap().into_iter().collect::<Vec<_>>(),
            vec!["doc-a".to_string()]
        );

        w.drop_slot(Some(s0));
        w.publish();
        let (matched3, _) = w.match_keys(&["quasar".into()], 1);
        assert_eq!(
            matched3.unwrap().into_iter().collect::<Vec<_>>(),
            vec!["doc-b".to_string()]
        );
    }

    #[test]
    fn terms_of_and_wcount_match_python_law() {
        let stop: HashSet<String> = ["the", "and", "a"].into_iter().map(String::from).collect();
        assert_eq!(
            terms_of("The Quasar rig-adapter and map.inject!", &stop),
            vec!["quasar", "rig-adapter", "map.inject"]
        );
        assert_eq!(wcount("rig rigs rig-adapter trigger", "rig", false), 3);
        assert_eq!(wcount("trigger", "rig", false), 0);
        assert!(search_word("quasar"));
        assert!(!search_word("i.e"));
        assert!(!search_word("3.14"));
        assert!(!search_word("12345"));
    }

    #[test]
    fn format_ymd_utc_epoch_and_known_date() {
        assert_eq!(format_ymd_utc(0), "1970-01-01");
        assert_eq!(format_ymd_utc(1_700_000_000), "2023-11-14");
    }

    // ---------------------------------------------------------------- kept across a restart (ANDON 12-02)

    /// A small estate of every file-backed source: a journal, a doc, a chat room and (where git runs) a trunk commit.
    struct Estate {
        root: PathBuf,
        git: bool,
    }

    impl Estate {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("map-keep-{tag}-{}-{}", std::process::id(), now_ns()));
            let _ = fs::remove_dir_all(&root);
            for d in ["home/_global", "home/seat-a/journal", "docs", "chat", "repo", "state"] {
                fs::create_dir_all(root.join(d)).unwrap();
            }
            fs::write(root.join("home/seat-a/journal/a.md"), "# Alpha\nzebrafish notes\n").unwrap();
            fs::write(root.join("docs/guide.md"), "# Guide\nquokka here\n").unwrap();
            fs::write(root.join("chat/fleet.jsonl"), Self::row("m1", "narwhal sighting")).unwrap();
            let git = |args: &[&str]| {
                Command::new("git")
                    .arg("-C")
                    .arg(root.join("repo"))
                    .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                    .args(args)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            };
            let git = git(&["init", "-q", "-b", "main"]) && git(&["commit", "-q", "--allow-empty", "-m", "feat: axolotl"]);
            let repos: Vec<String> = if git { vec![root.join("repo").to_string_lossy().into_owned()] } else { Vec::new() };
            let settings = serde_json::json!({
                "map.doc_roots": [root.join("docs").display().to_string()],
                "map.commits_repos": repos,
                "map.commits_days": 3650,
                "map.refresh_s": 3600,
            })
            .to_string();
            fs::write(root.join("home/_global/settings.json"), settings).unwrap();
            Self { root, git }
        }

        fn row(id: &str, text: &str) -> String {
            let mut line = serde_json::json!({
                "id": id, "from": "a", "ts": "2026-12-02T00:00:00Z", "text": text,
            })
            .to_string();
            line.push('\n');
            line
        }

        fn index(&self) -> Arc<MapIndex> {
            Arc::new(MapIndex::new(
                self.root.join("home/_global"),
                Some(self.root.join("chat")),
                None,
                None,
                Some(self.root.join("state/.state/map")),
            ))
        }

        /// Past the racy window, so what the first index read is provably what is on disk.
        fn settle() {
            std::thread::sleep(Duration::from_millis(2_100));
        }
    }

    impl Drop for Estate {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn hits(index: &Arc<MapIndex>, q: &str, source: &str) -> Vec<String> {
        let res = index.query(q, Some(30), Some(&[source.to_string()]), None, Some(10.0), None);
        let rec = res.sources.iter().find(|r| r.source == source).expect("the source's record");
        assert!(rec.readable, "{source} is not readable: {} {:?}", rec.state, rec.reason);
        let mut out: Vec<String> = rec.hits.iter().map(|h| h.address.clone()).collect();
        out.sort();
        out
    }

    fn every_hit(index: &Arc<MapIndex>, git: bool) -> Vec<Vec<String>> {
        let mut out = vec![
            hits(index, "zebrafish", "journals"),
            hits(index, "quokka", "docs"),
            hits(index, "narwhal", "chat"),
        ];
        if git {
            out.push(hits(index, "axolotl", "commits"));
        }
        out
    }

    #[test]
    fn a_restart_over_an_unchanged_estate_reads_no_source_body() {
        // ANDON 12-02: `map-warm` burned 68% of a core for minutes after every restart, re-reading every journal, doc,
        // chat room and trunk log the last process had already indexed. The built index is kept with each source's stat
        // signature; a restart over an estate that did not move reads none of them and answers the same.
        let estate = Estate::new("still");
        Estate::settle();
        let first = estate.index();
        first.warm();
        assert!(first.source_reads() >= 3, "the first build read {} source bodies", first.source_reads());
        let answers = every_hit(&first, estate.git);
        assert!(answers.iter().all(|h| !h.is_empty()), "the first build answered {answers:?}");
        drop(first);

        let again = estate.index();
        again.warm();
        assert_eq!(again.source_reads(), 0, "a restart over an unchanged estate re-read its source bodies");
        assert_eq!(every_hit(&again, estate.git), answers);
    }

    #[test]
    fn a_restart_replays_only_what_moved_and_never_answers_from_the_old_bytes() {
        let estate = Estate::new("moved");
        Estate::settle();
        let first = estate.index();
        first.warm();
        drop(first);
        // A coarse-clock kernel stamps within one tick; step past it so each rewrite's mtime differs.
        std::thread::sleep(Duration::from_millis(20));
        // In place, same length: only the stat signature (mtime, ctime) says it moved.
        let journal = estate.root.join("home/seat-a/journal/a.md");
        let before = fs::metadata(&journal).unwrap().len();
        fs::write(&journal, "# Alpha\npangolins notes\n").unwrap();
        assert_eq!(fs::metadata(&journal).unwrap().len(), before);
        // Renamed over: a new inode.
        let tmp = estate.root.join("docs/guide.md.tmp");
        fs::write(&tmp, "# Guide\nwombat here\n").unwrap();
        fs::rename(&tmp, estate.root.join("docs/guide.md")).unwrap();
        // Appended, as the chat writer does.
        let mut room = fs::OpenOptions::new().append(true).open(estate.root.join("chat/fleet.jsonl")).unwrap();
        std::io::Write::write_all(&mut room, Estate::row("m2", "okapi trail").as_bytes()).unwrap();
        drop(room);

        let again = estate.index();
        again.warm();
        assert!(hits(&again, "zebrafish", "journals").is_empty(), "a journal rewritten in place answered its old words");
        assert_eq!(hits(&again, "pangolins", "journals").len(), 1);
        assert!(hits(&again, "quokka", "docs").is_empty(), "a doc renamed over answered its old words");
        assert_eq!(hits(&again, "wombat", "docs").len(), 1);
        assert_eq!(hits(&again, "narwhal", "chat").len(), 1);
        assert_eq!(hits(&again, "okapi", "chat").len(), 1);
        if estate.git {
            assert_eq!(hits(&again, "axolotl", "commits").len(), 1);
        }
        assert_eq!(again.source_reads(), 3, "only the journal, the doc and the room's new rows are read again");
    }

    /// neon 99b3ea1d P1 (rescue-1210 c): keep.rs wrote the index keep world-readable under the umask, and read_keep and the
    /// depth-1 journal walk followed links. The keep dir is 0700 and every keep 0600; a keep or a journal behind a link
    /// is read as absent, never through the link; a room log behind a link is no room.
    #[test]
    fn the_keep_is_private_and_no_link_is_read_through() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let estate = Estate::new("private-keep");
        Estate::settle();
        let outside = estate.root.join("outside-secret.md");
        fs::write(&outside, "# Secret\nchinchilla outside\n").unwrap();
        symlink(&outside, estate.root.join("home/seat-a/journal/linked.md")).unwrap();
        let first = estate.index();
        first.warm();
        drop(first);
        let dir = estate.root.join("state/.state/map");
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "the keep dir is the owner's alone");
        let kept: Vec<PathBuf> = fs::read_dir(&dir).unwrap().filter_map(Result::ok).map(|e| e.path()).collect();
        assert!(!kept.is_empty(), "a warm build keeps its folds");
        for p in &kept {
            assert_eq!(fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777, 0o600, "{} is private", p.display());
        }
        let again = estate.index();
        again.warm();
        assert!(hits(&again, "chinchilla", "journals").is_empty(), "a journal behind a link was read through it");
        drop(again);
        // A keep replaced by a link to a real keep elsewhere is no keep: read_keep answers None (a rebuild), never the link.
        let fold = kept[0].file_stem().unwrap().to_string_lossy().into_owned();
        let elsewhere = estate.root.join("elsewhere.sqlite");
        fs::rename(&kept[0], &elsewhere).unwrap();
        symlink(&elsewhere, &kept[0]).unwrap();
        assert!(super::keep::read_keep_for_test(&dir, &fold).is_none(), "a keep behind a link was restored through it");
    }

    /// neon 99b3ea1d P1 (rescue-1210 c): MapDuty::warm (the front's /health) called current(), which starts a refresh
    /// thread whenever the index is stale. The duty now reports no warm state (its first build is the first `fleet map`'s),
    /// so nothing the front asks starts a build; after stop() no refresh starts either.
    #[test]
    fn a_new_index_starts_nothing_and_stop_holds_every_thread() {
        let estate = Estate::new("built-read");
        let index = estate.index();
        assert!(!relock(&index.refresh_state).refreshing, "a new index started a build");
        index.stop();
        assert!(!index.current(false, None));
        assert!(!relock(&index.refresh_state).refreshing, "a stopped index started a refresh");
    }

    /// fleet-codex read-after of rescue-1210-c (54b2dbd2a9): a refresh thread that would not spawn left `refreshing`
    /// true with no worker to clear it, so no later `fleet map` ever retried the build. The claim goes back and the
    /// next call builds.
    #[test]
    fn a_refresh_thread_that_will_not_spawn_leaves_the_next_call_free_to_retry() {
        let estate = Estate::new("spawn-fail");
        let index = estate.index();
        index.fail_next_spawn.store(true, Ordering::Relaxed);
        assert!(!index.current(true, Some(0.2)), "no worker ran, so nothing is built");
        assert!(!relock(&index.refresh_state).refreshing, "a refresh claim no thread owns was held");
        assert!(index.current(true, Some(30.0)), "the next map call retried and built");
    }

    #[test]
    fn a_room_rewritten_in_place_or_a_damaged_keep_is_rebuilt() {
        let estate = Estate::new("rewrite");
        Estate::settle();
        let first = estate.index();
        first.warm();
        drop(first);
        std::thread::sleep(Duration::from_millis(20));
        // Same size, other words, the last row untouched: no tail proof can vouch for the rows before it.
        let room = estate.root.join("chat/fleet.jsonl");
        let body = format!("{}{}", Estate::row("m1", "dugongs sighting"), Estate::row("m2", "unchanged tail"));
        fs::write(&room, format!("{}{}", Estate::row("m1", "narwhal sighting"), Estate::row("m2", "unchanged tail"))).unwrap();
        let again = estate.index();
        again.warm();
        drop(again);
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&room, &body).unwrap();
        let third = estate.index();
        third.warm();
        assert!(hits(&third, "narwhal", "chat").is_empty());
        assert_eq!(hits(&third, "dugongs", "chat").len(), 1, "a room rewritten in place kept its old words");
        drop(third);

        // A keep file that is not a database is a rebuild, never a refusal.
        let kept: Vec<PathBuf> = fs::read_dir(estate.root.join("state/.state/map"))
            .map(|d| d.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default();
        for p in &kept {
            fs::write(p, b"not a database").unwrap();
        }
        let fourth = estate.index();
        fourth.warm();
        assert_eq!(hits(&fourth, "dugongs", "chat").len(), 1);
        assert_eq!(hits(&fourth, "zebrafish", "journals").len(), 1);
    }


    #[test]
    fn what_the_keep_read_back_is_not_served_before_its_replay() {
        // Between reading the keep back and replaying what moved, the folds hold the last process's view: regions and
        // trailhead, which read fold state without a built check, say "building" for that window, never the old rows.
        let estate = Estate::new("window");
        Estate::settle();
        let first = estate.index();
        first.warm();
        drop(first);
        let mut room = fs::OpenOptions::new().append(true).open(estate.root.join("chat/fleet.jsonl")).unwrap();
        std::io::Write::write_all(&mut room, Estate::row("m2", "okapi trail").as_bytes()).unwrap();
        drop(room);
        let rooms = |index: &Arc<MapIndex>| {
            let res = index.regions(None);
            let rec = res.sources.iter().find(|r| r.source == "rooms").expect("the rooms record").state.clone();
            let rows = res.regions.iter().find(|r| r.name == "fleet").and_then(|r| r.count);
            (rec, rows)
        };
        let again = estate.index();
        again.keep_load();
        assert_eq!(rooms(&again), (STATE_BUILDING.to_string(), None), "kept rows were served before their replay");
        again.refresh();
        assert_eq!(rooms(&again).1, Some(2));
    }

}
