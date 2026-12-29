//! The followers of the session transcripts: which helpers each parent stopped, which background shells each transcript starts
//! and ends, and what of it a restart of the front takes up again ([`Kept`]).

use crate::agyledger;
use crate::helperdoor::StopSettings;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::transcript::{in_folder, open_own};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

pub(crate) type TranscriptStampKey = (Option<FileStamp>, Option<FileStamp>);

pub(crate) fn transcript_stamps(path: &Path) -> Option<(PathBuf, TranscriptStampKey, bool)> {
    let plain = fleetd_infra::transcript::plain_name(path);
    let mut packed_os = plain.as_os_str().to_os_string();
    packed_os.push(".zst");
    let packed = PathBuf::from(packed_os);
    let stat_one = |p: &Path| -> Result<Option<FileStamp>, ()> {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.file_type().is_file() => Ok(Some(FileStamp::from_meta(&m))),
            Ok(_) => Err(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(()),
        }
    };
    let plain_st = stat_one(&plain).ok()?;
    let packed_st = stat_one(&packed).ok()?;
    if plain_st.is_none() && packed_st.is_none() {
        return None;
    }
    let settled = plain_st.is_none_or(|s| s.settled()) && packed_st.is_none_or(|s| s.settled());
    Some((plain, (plain_st, packed_st), settled))
}

pub(crate) fn blocks(record: &Value) -> Vec<&Value> {
    record.pointer("/message/content").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default()
}

/// The words of a tool's result.
pub(crate) fn answer(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect(),
        _ => String::new(),
    }
}

const PARENT_STOP_CACHE_CAP: usize = 256;
const PARENT_STOP_MAX_ENTRIES: usize = 4096;
const PARENT_STOP_COLD_CHUNK: u64 = 256 << 10;
const PARENT_STOP_APPEND_CHUNK: u64 = 1 << 20;
const PARENT_STOP_PROOF: u64 = 64;
const PARENT_STOP_TS_MARGIN_S: f64 = 120.0;
const LINE_ALIGN_CHUNK: u64 = 4096;
const TS_SAMPLE_MAX: usize = 16;

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else { return true };
    let mut off = 0;
    while off + needle.len() <= haystack.len() {
        let Some(rel) = haystack[off..].iter().position(|&b| b == first) else { return false };
        let at = off + rel;
        if at + needle.len() > haystack.len() {
            return false;
        }
        if &haystack[at + 1..at + needle.len()] == rest {
            return true;
        }
        off = at + 1;
    }
    false
}

/// Fast byte prefilter for a parent transcript line before JSON decoding: skips >99% of unrelated records.
pub fn line_may_hold_parent_stop(line: &[u8], has_pending_task_stops: bool) -> bool {
    contains_subslice(line, b"<task-id>")
        || contains_subslice(line, b"\"TaskStop\"")
        || (contains_subslice(line, b"\"toolUseResult\"")
            && (contains_subslice(line, b"\"task_id\"") || contains_subslice(line, b"\"shell_id\"")))
        || (has_pending_task_stops && contains_subslice(line, b"\"tool_result\""))
}

/// Record any `TaskStop` `tool_use` calls (`tool_use_id -> task_id`) on an assistant record so a matching non-error
/// `tool_result` without `toolUseResult` still proves the stop.
pub fn record_task_stop_calls(rec: &Value, calls: &mut HashMap<String, String>) {
    if rec.get("type").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    for block in blocks(rec) {
        if block.get("type").and_then(Value::as_str) != Some("tool_use")
            || block.get("name").and_then(Value::as_str) != Some("TaskStop")
        {
            continue;
        }
        let Some(call_id) = block.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let Some(tid) = block
            .get("input")
            .and_then(|i| i.get("task_id").or_else(|| i.get("shell_id")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !calls.contains_key(call_id) && calls.len() >= PARENT_STOP_MAX_ENTRIES {
            if let Some(oldest) = calls.keys().next().cloned() {
                calls.remove(&oldest);
            }
        }
        calls.insert(call_id.to_owned(), tid.to_owned());
    }
}

/// Whether `s` is a valid Claude Code background shell / task id (ASCII alphanumeric, `_`, `-`).
pub fn is_shell_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// The background shell id a legacy envelope names: `Command running in background with ID: X.` or `Command did not
/// complete within its Ns timeout and was moved to the background (ID: X).`, optionally `Output is being written to: ...`.
pub fn bg_start(body: &str) -> Option<String> {
    let rest = body.strip_prefix("Command ")?;
    let (id, after) = if let Some(r) = rest.strip_prefix("running in background with ID: ") {
        let end = r.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(r.len());
        (&r[..end], r[end..].strip_prefix('.')?)
    } else {
        let r = rest.strip_prefix("did not complete within its ")?;
        let digits = r.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(r.len());
        let num = &r[..digits];
        let ok_num = !num.is_empty()
            && num.split('.').count() <= 2
            && num.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        if !ok_num {
            return None;
        }
        let r = r[digits..].strip_prefix("s timeout and was moved to the background (ID: ")?;
        let end = r.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(r.len());
        (&r[..end], r[end..].strip_prefix(").")?)
    };
    if !is_shell_id(id) {
        return None;
    }
    let tail_ok = after.is_empty()
        || after
            .strip_prefix(" Output is being written to: ")
            .is_some_and(|p| !p.is_empty() && !p.contains(['\r', '\n']));
    tail_ok.then(|| id.to_owned())
}

pub fn background_starts(rec: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if rec.get("type").and_then(Value::as_str) != Some("user") {
        return out;
    }
    let results: Vec<&Value> = blocks(rec)
        .into_iter()
        .filter(|x| x.get("type").and_then(Value::as_str) == Some("tool_result"))
        .collect();
    if results.is_empty() {
        return out;
    }
    if let Some(result) = rec.get("toolUseResult") {
        if let Some(id) = result.get("backgroundTaskId").and_then(Value::as_str).filter(|s| is_shell_id(s)) {
            out.insert(id.to_owned());
        }
        return out;
    }
    for r in results {
        if let Some(id) = r.get("content").and_then(Value::as_str).and_then(bg_start) {
            out.insert(id);
        }
    }
    out
}

/// Every `<task-id>X</task-id>` in `text` (X of word characters, `/` and `-`).
pub fn task_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("<task-id>") {
        rest = &rest[at + 9..];
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '/' || c == '-')).unwrap_or(rest.len());
        if end > 0 && rest[end..].starts_with("</task-id>") {
            out.push(rest[..end].to_owned());
        }
    }
    out
}

fn xml_first_tag<'a>(text: &'a str, tag: &str, word: bool) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut rest = text;
    while let Some(at) = rest.find(&open) {
        let body = &rest[at + open.len()..];
        let end = body.find(&close)?;
        let inner = &body[..end];
        if !word || (!inner.is_empty() && inner.chars().all(|c| c.is_alphanumeric() || c == '_')) {
            return Some(inner);
        }
        rest = body;
    }
    None
}

/// The stop index's key for "`id` only paused for work of its own". No id holds a `:` ([`task_ids`]), so none is met by chance.
pub(crate) fn pause_key(id: &str) -> String {
    format!("paused:{id}")
}

/// THE ONE parent-transcript stop proof parser (shared by `helperdoor` and `fleetd-planner::census`):
/// returns subagent IDs proven stopped by `rec`, either by a harness `<task-notification>` (in `user`,
/// `queue-operation`, or `attachment.queued_command`) with a status in `stop_statuses` and without `waiting_marker`,
/// or by a successful (non-`is_error`) `TaskStop` tool result (`toolUseResult.task_id` or paired `TaskStop` call).
/// A notification WITH `waiting_marker` proves a pause, not a stop: its ids come back under [`pause_key`].
pub fn parent_stop_ids(
    rec: &Value,
    stop_statuses: &[String],
    waiting_marker: &str,
    task_stop_calls: &HashMap<String, String>,
) -> Vec<String> {
    let kind = rec.get("type").and_then(Value::as_str);
    let mut out = Vec::new();
    let note_body = match kind {
        Some("queue-operation") => rec.get("content"),
        Some("user") => rec.get("message").and_then(|m| m.get("content")),
        Some("attachment")
            if rec.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command") =>
        {
            rec.pointer("/attachment/prompt")
        }
        _ => None,
    };
    let note_str = match note_body {
        Some(Value::Array(arr)) => arr
            .iter()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str),
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    };
    if let Some(body) = note_str.filter(|s| s.trim_start().starts_with("<task-notification>")) {
        let head = body.split("<result>").next().unwrap_or_default();
        let waiting = !waiting_marker.is_empty()
            && (xml_first_tag(head, "note", false).is_some_and(|n| n.contains(waiting_marker))
                || xml_first_tag(head, "summary", false)
                    .is_some_and(|s| s.contains("waiting on its own background")));
        if let Some(status) = xml_first_tag(head, "status", true) {
            if stop_statuses.iter().any(|s| s == status) {
                let ids = task_ids(head).into_iter();
                if waiting {
                    out.extend(ids.map(|id| pause_key(&id)));
                } else {
                    out.extend(ids);
                }
            }
        }
    }
    if kind == Some("user") {
        let mut any_error = false;
        for block in blocks(rec) {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            if block.get("is_error").and_then(Value::as_bool) == Some(true) {
                any_error = true;
                continue;
            }
            if let Some(tid) = block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .and_then(|cid| task_stop_calls.get(cid))
            {
                let text = answer(block);
                let trimmed = text.trim_start();
                let refused = trimmed.starts_with("Permission denied")
                    || trimmed.starts_with("Error")
                    || trimmed.starts_with("No task found");
                if !refused && !out.iter().any(|existing| existing == tid) {
                    out.push(tid.clone());
                }
            }
        }
        if !any_error {
            if let Some(tur) = rec.get("toolUseResult").and_then(Value::as_object) {
                let tid = tur
                    .get("task_id")
                    .or_else(|| tur.get("shell_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let ok_shape = tur
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.contains("Successfully stopped"))
                    || tur
                        .get("task_type")
                        .and_then(Value::as_str)
                        .is_some_and(|t| !t.is_empty());
                if let Some(tid) = tid.filter(|_| ok_shape) {
                    if !out.iter().any(|existing| existing == tid) {
                        out.push(tid.to_owned());
                    }
                }
            }
        }
    }
    out
}

/// Read `[from, to)` from an open regular file, returning `None` on short read or I/O error.
pub fn read_at(f: &mut std::fs::File, from: u64, to: u64) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0u8; usize::try_from(to.saturating_sub(from)).ok()?];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// A slice of a file from the start of the line holding `from` to `to`, addressed in file offsets.
/// Shared by the parent stop index (`ParentStopStore`) and `fleetd_planner::census` shell-start follower.
pub struct Region {
    pub base: u64,
    pub bytes: Vec<u8>,
}

impl Region {
    pub fn load(f: &mut std::fs::File, from: u64, to: u64) -> Option<Region> {
        // Back to the start of the line holding `from`, so every record a search meets is whole. A cursor sits just past a
        // newline, and one byte proves it, never a page read back.
        let mut base = from;
        let at_line = base == 0 || read_at(f, base - 1, base)?.as_slice() == b"\n";
        while !at_line && base > 0 {
            let step = base.min(LINE_ALIGN_CHUNK);
            let chunk = read_at(f, base - step, base)?;
            if let Some(at) = chunk.iter().rposition(|&b| b == b'\n') {
                base = base - step + at as u64 + 1;
                break;
            }
            base -= step;
        }
        let bytes = read_at(f, base, to)?;
        Some(Region { base, bytes })
    }

    pub fn idx(&self, at: u64) -> usize {
        (at.saturating_sub(self.base) as usize).min(self.bytes.len())
    }

    pub fn rfind(&self, needle: &[u8], low: u64, end: u64) -> Option<u64> {
        let (lo, hi) = (self.idx(low), self.idx(end));
        if hi < lo + needle.len() {
            return None;
        }
        (lo..=hi - needle.len())
            .rev()
            .find(|&i| &self.bytes[i..i + needle.len()] == needle)
            .map(|i| self.base + i as u64)
    }

    pub fn slice(&self, a: u64, b: u64) -> &[u8] {
        &self.bytes[self.idx(a)..self.idx(b)]
    }
}

#[derive(serde::Deserialize)]
struct TsProbe<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    timestamp: Option<std::borrow::Cow<'a, str>>,
}

/// Upper-bound conversational wall-clock timestamp at the start of a scanned chunk: takes the maximum timestamp
/// across up to 16 non-attachment records near the chunk head, ignoring `attachment`/`progress`/
/// `file-history-snapshot`/`system` records whose timestamps can lag wall clock by minutes.
fn chunk_head_ts(bytes: &[u8]) -> Option<f64> {
    let mut max_ts: Option<f64> = None;
    let mut found = 0usize;
    for line in bytes.split(|&b| b == b'\n').take(64) {
        if line.is_empty() {
            continue;
        }
        let Ok(probe) = serde_json::from_slice::<TsProbe<'_>>(line) else {
            continue;
        };
        if matches!(
            probe.kind.as_deref(),
            Some("attachment" | "progress" | "file-history-snapshot" | "system")
        ) {
            continue;
        }
        let Some(ts_str) = probe.timestamp.as_deref() else {
            continue;
        };
        if let Some(ep) = fleetd_infra::time::UtcTimestamp::parse_iso_utc(ts_str).map(|t| t.as_unix_f64()) {
            max_ts = Some(max_ts.map_or(ep, |cur| cur.max(ep)));
            found += 1;
            if found >= TS_SAMPLE_MAX {
                break;
            }
        }
    }
    max_ts
}

/// Upper-bound conversational wall-clock timestamp near the end of a scanned chunk (mirror of [`chunk_head_ts`],
/// scanning backward from the chunk's tail). Used to verify that a transcript's JSON timestamps are calibrated to
/// filesystem `mtime` before pruning backward scans by timestamp.
fn chunk_tail_ts(bytes: &[u8]) -> Option<f64> {
    let mut max_ts: Option<f64> = None;
    let mut found = 0usize;
    for line in bytes.rsplit(|&b| b == b'\n').take(64) {
        if line.is_empty() {
            continue;
        }
        let Ok(probe) = serde_json::from_slice::<TsProbe<'_>>(line) else {
            continue;
        };
        if matches!(
            probe.kind.as_deref(),
            Some("attachment" | "progress" | "file-history-snapshot" | "system")
        ) {
            continue;
        }
        let Some(ts_str) = probe.timestamp.as_deref() else {
            continue;
        };
        if let Some(ep) = fleetd_infra::time::UtcTimestamp::parse_iso_utc(ts_str).map(|t| t.as_unix_f64()) {
            max_ts = Some(max_ts.map_or(ep, |cur| cur.max(ep)));
            found += 1;
            if found >= TS_SAMPLE_MAX {
                break;
            }
        }
    }
    max_ts
}

const BG_START_CACHE_CAP: usize = 512;
const BG_START_MAX_IDS: usize = 4096;
const BG_START_COLD_CHUNK: u64 = 256 << 10;
const BG_START_APPEND_CHUNK: u64 = 1 << 20;
const BG_START_PROOF: u64 = 64;
const BG_START_MARKS: [&[u8]; 3] = [
    b"backgroundTaskId",
    b"running in background with ID: ",
    b"moved to the background (ID: ",
];
const BG_NOTE_MARK: &[u8] = b"<task-notification>";

fn insert_bounded(set: &mut HashSet<String>, id: String) {
    if set.contains(&id) {
        return;
    }
    if set.len() >= BG_START_MAX_IDS {
        if let Some(oldest) = set.iter().next().cloned() {
            set.remove(&oldest);
        }
    }
    set.insert(id);
}

fn contains_subslice_at(haystack: &[u8], needle: &[u8], anchor: usize) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let anchor_byte = needle[anchor];
    let tail_len = needle.len() - anchor;
    let mut pos = anchor;
    while pos + tail_len <= haystack.len() {
        let Some(rel) = haystack[pos..=haystack.len() - tail_len]
            .iter()
            .position(|&b| b == anchor_byte)
        else {
            return false;
        };
        let at = pos + rel;
        let start = at - anchor;
        if &haystack[start..start + needle.len()] == needle {
            return true;
        }
        pos = at + 1;
    }
    false
}

/// Scan complete JSONL lines in `bytes` for background shell starts (`background_starts`) and `<task-notification>`
/// completions (`task_ids`).
fn scan_bg_bytes(bytes: &[u8], starts: &mut HashSet<String>, done: &mut HashSet<String>) {
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        // All three `BG_START_MARKS` contain `b"background"`; anchor on rare byte `b'k'` (index 3) so >99% of lines
        // skip the three separate `'b'`/`'r'`/`'m'` scans.
        if contains_subslice_at(line, b"background", 3)
            && BG_START_MARKS.iter().any(|m| contains_subslice(line, m))
        {
            if let Ok(rec) = serde_json::from_slice::<Value>(line) {
                for id in background_starts(&rec) {
                    insert_bounded(starts, id);
                }
            }
        }
        if contains_subslice(line, BG_NOTE_MARK) {
            if let Ok(text) = std::str::from_utf8(line) {
                for id in task_ids(text) {
                    insert_bounded(done, id);
                }
            }
        }
    }
}

fn meta_mtime_f64(st: &std::fs::Metadata) -> Option<f64> {
    st.modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

/// Outcome of querying [`BgStartStore::shell_started`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BgStartLookup {
    Found(bool),
    TimedOut,
    Unread,
}

/// Outcome of querying [`BgStartStore::open_bg_shells`] / [`open_bg_shells_with`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenBgLookup {
    Open(Vec<String>),
    TimedOut,
    Unread,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BgStartEntry {
    stamp: TranscriptStampKey,
    floor: u64,
    floor_ts: Option<f64>,
    cursor: u64,
    tail_complete: bool,
    proof: Vec<u8>,
    starts: HashSet<String>,
    done: HashSet<String>,
    tick: u64,
}

impl BgStartEntry {
    fn open_shells(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .starts
            .iter()
            .filter(|id| !self.done.contains(*id))
            .cloned()
            .collect();
        out.sort();
        out
    }
}

enum BgAdvance {
    Ready(PathBuf),
    TimedOut,
    Unread,
}

pub struct BgStartStore {
    cap: usize,
    tick: u64,
    /// Transcript bytes scanned so far: what [`Kept::due`] weighs a save by.
    scanned: u64,
    entries: HashMap<PathBuf, BgStartEntry>,
}

impl Default for BgStartStore {
    fn default() -> Self {
        Self::new(BG_START_MAX_IDS)
    }
}

/// The start index a `fleetd_planner::census::Census` finds a shell's owner in. Every census of the process holds
/// this one ([`Default`]): each kept its own before, and the second one read every helper transcript again.
#[derive(Clone)]
pub struct ShellStarts(Arc<Mutex<BgStartStore>>);

impl Default for ShellStarts {
    fn default() -> Self {
        static SHARED: OnceLock<ShellStarts> = OnceLock::new();
        SHARED.get_or_init(ShellStarts::apart).clone()
    }
}

impl ShellStarts {
    /// One of its own, for a test that counts its rows.
    pub fn apart() -> Self {
        Self(Arc::default())
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, BgStartStore> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl BgStartStore {
    pub(crate) fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), tick: 0, scanned: 0, entries: HashMap::new() }
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn store_entry(&mut self, key: PathBuf, mut ix: BgStartEntry, max_entries: usize) {
        let bound = max_entries.max(1);
        while self.entries.len() >= bound && !self.entries.contains_key(&key) {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        ix.tick = self.tick;
        self.entries.insert(key.clone(), ix);
        while self.entries.len() > bound {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(k, _)| *k != &key)
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_and_scan(
        &mut self,
        path: &Path,
        window: u64,
        target_shell: Option<&str>,
        started: Option<f64>,
        slack_s: f64,
        max_entries: usize,
        deadline: Option<Instant>,
    ) -> BgAdvance {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return BgAdvance::TimedOut;
        }
        let Some((plain, stamp_key, settled)) = transcript_stamps(path) else {
            return BgAdvance::Unread;
        };

        // Packed .jsonl.zst fallback: stream/unpack once per settled stamp.
        if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
            if settled {
                let tick = self.tick.wrapping_add(1);
                let hit = self
                    .entries
                    .get_mut(&plain)
                    .filter(|e| e.tail_complete && e.stamp == stamp_key)
                    .is_some_and(|e| {
                        let covered = target_shell.is_some_and(|s| e.starts.contains(s))
                            || e.floor == 0
                            || started.zip(e.floor_ts).is_some_and(|(se, ft)| ft + slack_s < se);
                        if covered {
                            e.tick = tick;
                            true
                        } else {
                            false
                        }
                    });
                if hit {
                    self.tick = tick;
                    return BgAdvance::Ready(plain);
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return BgAdvance::TimedOut;
            }
            let Ok(mut f) = open_own(path) else { return BgAdvance::Unread };
            let Ok(st) = f.metadata() else { return BgAdvance::Unread };
            let end = st.len();
            let window_floor = end.saturating_sub(window);
            let (mut starts, mut done) = (HashSet::new(), HashSet::new());
            let mut floor = 0;
            let mut floor_ts = None;
            let mut cursor = 0;
            let mut timed_out = false;
            if end > 0 {
                let first_want = if started.is_some() || deadline.is_some() {
                    end.saturating_sub(BG_START_COLD_CHUNK).max(window_floor)
                } else {
                    window_floor
                };
                let Some(region) = Region::load(&mut f, first_want, end) else { return BgAdvance::Unread };
                let whole = region.rfind(b"\n", region.base, end).map_or(region.base, |at| at + 1);
                let slice = region.slice(region.base, whole);
                scan_bg_bytes(slice, &mut starts, &mut done);
                let calibrated = meta_mtime_f64(&st)
                    .zip(chunk_tail_ts(slice))
                    .is_some_and(|(mt, tt)| (mt - tt).abs() <= slack_s);
                floor = region.base;
                floor_ts = calibrated.then(|| chunk_head_ts(slice)).flatten();
                cursor = whole;
                let mut chunk_size = BG_START_COLD_CHUNK.saturating_mul(4);
                while floor > window_floor {
                    if target_shell.is_some_and(|s| starts.contains(s)) {
                        break;
                    }
                    if started.zip(floor_ts).is_some_and(|(se, ft)| ft + slack_s < se) {
                        break;
                    }
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        timed_out = true;
                        break;
                    }
                    let old_floor = floor;
                    let want = old_floor.saturating_sub(chunk_size).max(window_floor);
                    let Some(region) = Region::load(&mut f, want, old_floor) else { return BgAdvance::Unread };
                    scan_bg_bytes(&region.bytes, &mut starts, &mut done);
                    floor = region.base;
                    floor_ts = calibrated.then(|| chunk_head_ts(&region.bytes)).flatten();
                    if floor >= old_floor {
                        break;
                    }
                    chunk_size = chunk_size.saturating_mul(4);
                }
            }
            let found_target = target_shell.is_some_and(|s| starts.contains(s));
            self.store_entry(
                plain.clone(),
                BgStartEntry {
                    stamp: stamp_key,
                    floor,
                    floor_ts,
                    cursor,
                    tail_complete: !timed_out,
                    proof: Vec::new(),
                    starts,
                    done,
                    tick: 0,
                },
                max_entries,
            );
            return if timed_out && !found_target { BgAdvance::TimedOut } else { BgAdvance::Ready(plain) };
        }

        // Fast path: settled unchanged plain file whose cached floor already covers this query needs no open().
        if settled {
            let tick = self.tick.wrapping_add(1);
            let window_floor = stamp_key.0.map_or(0, |s| s.len.saturating_sub(window));
            let hit = self
                .entries
                .get_mut(&plain)
                .filter(|e| e.tail_complete && e.stamp == stamp_key)
                .is_some_and(|e| {
                    let covered = target_shell.is_some_and(|s| e.starts.contains(s))
                        || e.floor <= window_floor
                        || started.zip(e.floor_ts).is_some_and(|(se, ft)| ft + slack_s < se);
                    if covered {
                        e.tick = tick;
                        true
                    } else {
                        false
                    }
                });
            if hit {
                self.tick = tick;
                return BgAdvance::Ready(plain);
            }
        }

        if deadline.is_some_and(|d| Instant::now() >= d) {
            return BgAdvance::TimedOut;
        }
        let mut f = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(_) => return BgAdvance::Unread,
        };
        let Ok(st) = f.metadata() else { return BgAdvance::Unread };
        if !st.file_type().is_file() {
            return BgAdvance::Unread;
        }
        let fstamp = FileStamp::from_meta(&st);
        let end = st.len();
        let window_floor = end.saturating_sub(window);
        let cur_key = (Some(fstamp), stamp_key.1);

        let prev = self.entries.remove(&plain);
        let kept = prev.filter(|ix| {
            let same_ino = ix.stamp.0.is_some_and(|p| (p.dev, p.ino) == (fstamp.dev, fstamp.ino));
            let within_window = window == u64::MAX || end.saturating_sub(ix.cursor) <= window;
            same_ino
                && ix.cursor <= end
                && within_window
                && ((ix.stamp == cur_key && fstamp.settled())
                    || ((end > ix.stamp.0.map_or(0, |p| p.len) || ix.stamp == cur_key)
                        && read_at(&mut f, ix.cursor.saturating_sub(BG_START_PROOF), ix.cursor).as_deref()
                            == Some(ix.proof.as_slice())))
        });

        let mut timed_out = false;
        let mut ix = match kept {
            Some(mut ix) => {
                if ix.cursor < end {
                    let mut append_chunk = BG_START_APPEND_CHUNK;
                    ix.tail_complete = false;
                    while ix.cursor < end {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            timed_out = true;
                            break;
                        }
                        let chunk_end = end.min(ix.cursor.saturating_add(append_chunk));
                        let Some(region) = Region::load(&mut f, ix.cursor, chunk_end) else {
                            return BgAdvance::Unread;
                        };
                        self.scanned += chunk_end - ix.cursor;
                        let whole = region.rfind(b"\n", region.base, chunk_end).map_or(region.base, |at| at + 1);
                        if whole > ix.cursor {
                            scan_bg_bytes(region.slice(region.base, whole), &mut ix.starts, &mut ix.done);
                            ix.cursor = whole;
                            ix.proof = read_at(&mut f, whole.saturating_sub(BG_START_PROOF), whole).unwrap_or_default();
                            append_chunk = BG_START_APPEND_CHUNK;
                            if chunk_end == end {
                                ix.tail_complete = true;
                                break;
                            }
                        } else if chunk_end == end {
                            ix.tail_complete = true;
                            break;
                        } else {
                            append_chunk = append_chunk.saturating_mul(4);
                        }
                    }
                } else {
                    ix.tail_complete = true;
                }
                ix
            }
            None => {
                let (mut starts, mut done) = (HashSet::new(), HashSet::new());
                if end == 0 {
                    BgStartEntry {
                        stamp: cur_key,
                        floor: 0,
                        floor_ts: None,
                        cursor: 0,
                        tail_complete: true,
                        proof: Vec::new(),
                        starts,
                        done,
                        tick: 0,
                    }
                } else {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return BgAdvance::TimedOut;
                    }
                    let first_want = if started.is_some() || deadline.is_some() {
                        end.saturating_sub(BG_START_COLD_CHUNK).max(window_floor)
                    } else {
                        window_floor
                    };
                    let Some(region) = Region::load(&mut f, first_want, end) else {
                        return BgAdvance::Unread;
                    };
                    self.scanned += end - first_want;
                    let whole = region.rfind(b"\n", region.base, end).map_or(region.base, |at| at + 1);
                    let slice = region.slice(region.base, whole);
                    scan_bg_bytes(slice, &mut starts, &mut done);
                    let calibrated = meta_mtime_f64(&st)
                        .zip(chunk_tail_ts(slice))
                        .is_some_and(|(mt, tt)| (mt - tt).abs() <= slack_s);
                    let floor_ts = calibrated.then(|| chunk_head_ts(slice)).flatten();
                    let proof = read_at(&mut f, whole.saturating_sub(BG_START_PROOF), whole).unwrap_or_default();
                    BgStartEntry {
                        stamp: cur_key,
                        floor: region.base,
                        floor_ts,
                        cursor: whole,
                        tail_complete: true,
                        proof,
                        starts,
                        done,
                        tick: 0,
                    }
                }
            }
        };

        let calibrated = ix.floor_ts.is_some();
        let mut chunk_size = BG_START_COLD_CHUNK.saturating_mul(4);
        while !timed_out && ix.floor > window_floor {
            if target_shell.is_some_and(|s| ix.starts.contains(s)) {
                break;
            }
            if started.zip(ix.floor_ts).is_some_and(|(se, ft)| ft + slack_s < se) {
                break;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                break;
            }
            let old_floor = ix.floor;
            let want = old_floor.saturating_sub(chunk_size).max(window_floor);
            let Some(region) = Region::load(&mut f, want, old_floor) else {
                return BgAdvance::Unread;
            };
            self.scanned += old_floor - want;
            scan_bg_bytes(&region.bytes, &mut ix.starts, &mut ix.done);
            ix.floor = region.base;
            ix.floor_ts = calibrated.then(|| chunk_head_ts(&region.bytes)).flatten();
            if ix.floor >= old_floor {
                break;
            }
            chunk_size = chunk_size.saturating_mul(4);
        }

        let found_target = target_shell.is_some_and(|s| ix.starts.contains(s));
        ix.stamp = cur_key;
        self.store_entry(plain.clone(), ix, max_entries);
        if timed_out && !found_target {
            BgAdvance::TimedOut
        } else {
            BgAdvance::Ready(plain)
        }
    }

    /// Did `path` start background shell `shell` within `window` bytes (optionally pruned backward by `started`
    /// epoch within `slack_s`), respecting `max_entries` and `deadline`?
    #[allow(clippy::too_many_arguments)]
    pub fn shell_started(
        &mut self,
        path: &Path,
        window: u64,
        shell: &str,
        started: Option<f64>,
        slack_s: f64,
        max_entries: usize,
        deadline: Option<Instant>,
    ) -> BgStartLookup {
        match self.advance_and_scan(path, window, Some(shell), started, slack_s, max_entries, deadline) {
            BgAdvance::Ready(plain) => {
                BgStartLookup::Found(self.entries.get(&plain).is_some_and(|e| e.starts.contains(shell)))
            }
            BgAdvance::TimedOut => BgStartLookup::TimedOut,
            BgAdvance::Unread => BgStartLookup::Unread,
        }
    }

    /// All open background shell IDs in `path` (started anywhere in the transcript without a matching
    /// `<task-notification>` completion), incrementally following appends from the cached cursor and failing safe
    /// (`TimedOut` / `Unread`) on deadline expiry or unreadable files.
    pub fn open_bg_shells(&mut self, path: &Path, deadline: Option<Instant>) -> OpenBgLookup {
        let cap = self.cap;
        match self.advance_and_scan(path, u64::MAX, None, None, 0.0, cap, deadline) {
            BgAdvance::Ready(plain) => match self.entries.get(&plain) {
                Some(entry) => OpenBgLookup::Open(entry.open_shells()),
                None => OpenBgLookup::Unread,
            },
            BgAdvance::TimedOut => OpenBgLookup::TimedOut,
            BgAdvance::Unread => OpenBgLookup::Unread,
        }
    }

    /// Open background shell IDs across one or more transcript parts (oldest first, e.g. across a fold in place):
    /// unions starts and completions across parts so a background start before a fold completed after it settles cleanly.
    fn open_bg_shells_parts(&mut self, paths: &[PathBuf], deadline: Option<Instant>) -> OpenBgLookup {
        match paths {
            [] => OpenBgLookup::Open(Vec::new()),
            [single] => self.open_bg_shells(single, deadline),
            many => {
                let cap = self.cap;
                let mut keys = Vec::with_capacity(many.len());
                for p in many {
                    match self.advance_and_scan(p, u64::MAX, None, None, 0.0, cap, deadline) {
                        BgAdvance::Ready(plain) => keys.push(plain),
                        BgAdvance::TimedOut => return OpenBgLookup::TimedOut,
                        BgAdvance::Unread => return OpenBgLookup::Unread,
                    }
                }
                let mut starts = BTreeSet::new();
                let mut done = BTreeSet::new();
                for key in keys {
                    let Some(entry) = self.entries.get(&key) else { return OpenBgLookup::Unread };
                    starts.extend(entry.starts.iter().cloned());
                    done.extend(entry.done.iter().cloned());
                }
                OpenBgLookup::Open(starts.difference(&done).cloned().collect())
            }
        }
    }
}

fn bg_start_cache() -> &'static Mutex<BgStartStore> {
    static CACHE: OnceLock<Mutex<BgStartStore>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(BgStartStore::new(BG_START_CACHE_CAP))
    })
}

pub(crate) fn open_bg_shells_parts_with(parts: &[PathBuf], deadline: Option<Instant>) -> OpenBgLookup {
    bg_start_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .open_bg_shells_parts(parts, deadline)
}

/// Shared process-wide [`BgStartStore::open_bg_shells`] lookup backed by `BG_START_CACHE`,
/// so `fleetd-planner::census::Census` and `helperdoor` share one warm index per helper transcript.
pub fn open_bg_shells_cached(path: &Path, deadline: Option<Instant>) -> OpenBgLookup {
    bg_start_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .open_bg_shells(path, deadline)
}

/// Lower bound for a parent-transcript stop lookup.
#[derive(Clone, Copy, Debug)]
pub enum StopSince<'a> {
    /// Scan the full window and return the newest stop timestamp (census `stop_ts`).
    Any,
    /// Stop at or after this RFC3339 timestamp string (census `notified`).
    Timestamp(&'a str),
    /// Stop at or after this Unix epoch in seconds (`helperdoor::parent_stopped_at`).
    Epoch(f64),
}

impl<'a> StopSince<'a> {
    fn epoch(&self) -> Option<f64> {
        match *self {
            StopSince::Any => None,
            StopSince::Timestamp(s) => fleetd_infra::time::UtcTimestamp::parse_iso_utc(s).map(|t| t.as_unix_f64()),
            StopSince::Epoch(e) => Some(e),
        }
    }

    fn matches(&self, entry: &(Option<f64>, String)) -> bool {
        match *self {
            StopSince::Any => true,
            StopSince::Timestamp(s) => entry.1.as_str() >= s,
            StopSince::Epoch(se) => entry.0.is_some_and(|at| at >= se),
        }
    }
}

/// Outcome of one parent-transcript stop lookup.
#[derive(Clone, Debug, PartialEq)]
pub enum StopLookup {
    /// Proven stopped at `(epoch, raw_timestamp)`.
    Stopped(Option<f64>, String),
    /// No stop proven within the window / since `since` (or parent absent/unreadable).
    NotStopped,
    /// Deadline expired before the stop could be proven: fail safe ("holds").
    TimedOut,
}

fn stop_newer(new_ep: Option<f64>, new_ts: &str, old: &(Option<f64>, String)) -> bool {
    match (new_ep, old.0) {
        (Some(a), Some(b)) if a != b => a > b,
        _ => new_ts > old.1.as_str(),
    }
}

fn scan_parent_stop_bytes(
    bytes: &[u8],
    stop_statuses: &[String],
    waiting_marker: &str,
    task_stops: &mut HashMap<String, String>,
    stops: &mut HashMap<String, (Option<f64>, String)>,
) {
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() || !line_may_hold_parent_stop(line, !task_stops.is_empty()) {
            continue;
        }
        let Ok(rec) = serde_json::from_slice::<Value>(line) else { continue };
        record_task_stop_calls(&rec, task_stops);
        let Some(ts) = rec.get("timestamp").and_then(Value::as_str) else { continue };
        let at = fleetd_infra::time::UtcTimestamp::parse_iso_utc(ts).map(|t| t.as_unix_f64());
        for id in parent_stop_ids(&rec, stop_statuses, waiting_marker, task_stops) {
            if let Some(existing) = stops.get_mut(&id) {
                if stop_newer(at, ts, existing) {
                    *existing = (at, ts.to_owned());
                }
            } else {
                if stops.len() >= PARENT_STOP_MAX_ENTRIES {
                    if let Some(oldest) = stops.keys().next().cloned() {
                        stops.remove(&oldest);
                    }
                }
                stops.insert(id, (at, ts.to_owned()));
            }
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ParentStopEntry {
    stamp: TranscriptStampKey,
    stop_statuses: Vec<String>,
    waiting_marker: String,
    floor: u64,
    floor_ts: Option<f64>,
    cursor: u64,
    tail_complete: bool,
    proof: Vec<u8>,
    task_stops: HashMap<String, String>,
    stops: HashMap<String, (Option<f64>, String)>,
    tick: u64,
}

/// THE ONE incremental, bounded, deadline-aware parent-transcript stop index (shared by `helperdoor` and
/// `fleetd_planner::census::Census`). Advances forward from `cursor` on appends (0 B when unchanged and settled;
/// appends larger than `window` are read as cold), expands backward from EOF in 4x chunks on cold starts up to
/// `window`, stops as soon as `id`'s stop at/after `since` is found or `floor_ts + 120s < since`, and respects
/// `deadline` (saving partial progress and returning [`StopLookup::TimedOut`] so callers fail safe as "holds").
pub(crate) struct ParentStopStore {
    cap: usize,
    tick: u64,
    /// As [`BgStartStore`]'s.
    scanned: u64,
    entries: HashMap<PathBuf, ParentStopEntry>,
}

impl Default for ParentStopStore {
    fn default() -> Self {
        Self::new(PARENT_STOP_MAX_ENTRIES)
    }
}

impl ParentStopStore {
    pub(crate) fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), tick: 0, scanned: 0, entries: HashMap::new() }
    }

    fn store_entry(&mut self, key: PathBuf, mut ix: ParentStopEntry) {
        if !self.entries.contains_key(&key) && self.entries.len() >= self.cap {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        ix.tick = self.tick;
        self.entries.insert(key, ix);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lookup_stop(
        &mut self,
        parent_path: &Path,
        id: &str,
        since: StopSince<'_>,
        stop_statuses: &[String],
        waiting_marker: &str,
        window: u64,
        deadline: Option<Instant>,
    ) -> StopLookup {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return StopLookup::TimedOut;
        }
        let Some((plain, stamp_key, settled)) = transcript_stamps(parent_path) else {
            return StopLookup::NotStopped;
        };
        let since_epoch = since.epoch();
        let rules_match = |e: &ParentStopEntry| {
            e.stop_statuses.as_slice() == stop_statuses && e.waiting_marker.as_str() == waiting_marker
        };

        // Packed .jsonl.zst fallback (rare for live sessions): stream tail once per settled stamp.
        if fleetd_infra::transcript::is_packed(parent_path) || fleetd_infra::transcript::partly_packed(parent_path) {
            if settled {
                let tick = self.tick.wrapping_add(1);
                if let Some(found) = self
                    .entries
                    .get_mut(&plain)
                    .filter(|e| e.stamp == stamp_key && rules_match(e))
                    .map(|e| {
                        e.tick = tick;
                        e.stops.get(id).filter(|v| since.matches(v)).cloned()
                    })
                {
                    self.tick = tick;
                    return match found {
                        Some((ep, ts)) => StopLookup::Stopped(ep, ts),
                        None => StopLookup::NotStopped,
                    };
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return StopLookup::TimedOut;
            }
            let Ok((bytes, _)) = fleetd_infra::transcript::tail(parent_path, window.min(PARENT_STOP_COLD_CHUNK * 4)) else {
                return StopLookup::NotStopped;
            };
            let (mut task_stops, mut stops) = (HashMap::new(), HashMap::new());
            scan_parent_stop_bytes(&bytes, stop_statuses, waiting_marker, &mut task_stops, &mut stops);
            let hit = stops.get(id).filter(|v| since.matches(v)).cloned();
            if settled && transcript_stamps(parent_path).is_some_and(|(_, after, ok)| ok && after == stamp_key) {
                self.store_entry(
                    plain,
                    ParentStopEntry {
                        stamp: stamp_key,
                        stop_statuses: stop_statuses.to_vec(),
                        waiting_marker: waiting_marker.to_owned(),
                        floor: 0,
                        floor_ts: None,
                        cursor: 0,
                        tail_complete: true,
                        proof: Vec::new(),
                        task_stops,
                        stops,
                        tick: 0,
                    },
                );
            }
            return match hit {
                Some((ep, ts)) => StopLookup::Stopped(ep, ts),
                None => StopLookup::NotStopped,
            };
        }

        // Fast path: settled unchanged plain parent whose cached floor already covers `since` needs no open().
        if settled {
            let tick = self.tick.wrapping_add(1);
            let window_floor = stamp_key.0.map_or(0, |s| s.len.saturating_sub(window));
            if let Some(hit) = self
                .entries
                .get_mut(&plain)
                .filter(|e| e.tail_complete && e.stamp == stamp_key && rules_match(e))
                .and_then(|e| {
                    let matched = e.stops.get(id).filter(|v| since.matches(v)).cloned();
                    let covered = matched.is_some()
                        || e.floor <= window_floor
                        || since_epoch.zip(e.floor_ts).is_some_and(|(se, ft)| ft + PARENT_STOP_TS_MARGIN_S < se);
                    if covered {
                        e.tick = tick;
                        Some(matched)
                    } else {
                        None
                    }
                })
            {
                self.tick = tick;
                return match hit {
                    Some((ep, ts)) => StopLookup::Stopped(ep, ts),
                    None => StopLookup::NotStopped,
                };
            }
        }

        if deadline.is_some_and(|d| Instant::now() >= d) {
            return StopLookup::TimedOut;
        }
        let mut f = match fleetd_infra::fs::open_no_follow(parent_path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(_) => return StopLookup::NotStopped,
        };
        let Ok(st) = f.metadata() else { return StopLookup::NotStopped };
        if !st.file_type().is_file() {
            return StopLookup::NotStopped;
        }
        let fstamp = FileStamp::from_meta(&st);
        let end = st.len();
        let window_floor = end.saturating_sub(window);
        let cur_key = (Some(fstamp), stamp_key.1);

        let prev = self.entries.remove(&plain);
        let kept = prev.filter(|ix| {
            let same_ino = ix.stamp.0.is_some_and(|p| (p.dev, p.ino) == (fstamp.dev, fstamp.ino));
            // The window bounds an append too: one larger than it is read as cold.
            same_ino
                && rules_match(ix)
                && ix.cursor <= end
                && end - ix.cursor <= window
                && ((ix.stamp == cur_key && fstamp.settled())
                    || ((end > ix.stamp.0.map_or(0, |p| p.len) || ix.stamp == cur_key)
                        && read_at(&mut f, ix.cursor.saturating_sub(PARENT_STOP_PROOF), ix.cursor).as_deref()
                            == Some(ix.proof.as_slice())))
        });

        let mut timed_out = false;
        let mut ix = match kept {
            Some(mut ix) => {
                if ix.cursor < end {
                    let mut append_chunk = PARENT_STOP_APPEND_CHUNK;
                    ix.tail_complete = false;
                    while ix.cursor < end {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            timed_out = true;
                            break;
                        }
                        let chunk_end = end.min(ix.cursor.saturating_add(append_chunk));
                        let Some(region) = Region::load(&mut f, ix.cursor, chunk_end) else {
                            return StopLookup::NotStopped;
                        };
                        self.scanned += chunk_end - ix.cursor;
                        let whole = region.rfind(b"\n", region.base, chunk_end).map_or(region.base, |at| at + 1);
                        if whole > ix.cursor {
                            scan_parent_stop_bytes(
                                region.slice(region.base, whole),
                                stop_statuses,
                                waiting_marker,
                                &mut ix.task_stops,
                                &mut ix.stops,
                            );
                            ix.cursor = whole;
                            ix.proof = read_at(&mut f, whole.saturating_sub(PARENT_STOP_PROOF), whole).unwrap_or_default();
                            append_chunk = PARENT_STOP_APPEND_CHUNK;
                            if chunk_end == end {
                                ix.tail_complete = true;
                                break;
                            }
                        } else if chunk_end == end {
                            ix.tail_complete = true;
                            break;
                        } else {
                            append_chunk = append_chunk.saturating_mul(4);
                        }
                    }
                } else {
                    ix.tail_complete = true;
                }
                ix
            }
            None => {
                let (mut task_stops, mut stops) = (HashMap::new(), HashMap::new());
                if end == 0 {
                    ParentStopEntry {
                        stamp: cur_key,
                        stop_statuses: stop_statuses.to_vec(),
                        waiting_marker: waiting_marker.to_owned(),
                        floor: 0,
                        floor_ts: None,
                        cursor: 0,
                        tail_complete: true,
                        proof: Vec::new(),
                        task_stops,
                        stops,
                        tick: 0,
                    }
                } else {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return StopLookup::TimedOut;
                    }
                    let first_want = if since_epoch.is_some() || deadline.is_some() {
                        end.saturating_sub(PARENT_STOP_COLD_CHUNK).max(window_floor)
                    } else {
                        window_floor
                    };
                    let Some(region) = Region::load(&mut f, first_want, end) else {
                        return StopLookup::NotStopped;
                    };
                    self.scanned += end - first_want;
                    let whole = region.rfind(b"\n", region.base, end).map_or(region.base, |at| at + 1);
                    let slice = region.slice(region.base, whole);
                    scan_parent_stop_bytes(slice, stop_statuses, waiting_marker, &mut task_stops, &mut stops);
                    let floor_ts = chunk_head_ts(slice);
                    let proof = read_at(&mut f, whole.saturating_sub(PARENT_STOP_PROOF), whole).unwrap_or_default();
                    ParentStopEntry {
                        stamp: cur_key,
                        stop_statuses: stop_statuses.to_vec(),
                        waiting_marker: waiting_marker.to_owned(),
                        floor: region.base,
                        floor_ts,
                        cursor: whole,
                        tail_complete: true,
                        proof,
                        task_stops,
                        stops,
                        tick: 0,
                    }
                }
            }
        };

        let mut chunk_size = PARENT_STOP_COLD_CHUNK.saturating_mul(4);
        while !timed_out && ix.floor > window_floor {
            if ix.stops.get(id).is_some_and(|v| since.matches(v)) {
                break;
            }
            if since_epoch.zip(ix.floor_ts).is_some_and(|(se, ft)| ft + PARENT_STOP_TS_MARGIN_S < se) {
                break;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                break;
            }
            let old_floor = ix.floor;
            let want = old_floor.saturating_sub(chunk_size).max(window_floor);
            let Some(region) = Region::load(&mut f, want, old_floor) else { break };
            self.scanned += old_floor - want;
            scan_parent_stop_bytes(&region.bytes, stop_statuses, waiting_marker, &mut ix.task_stops, &mut ix.stops);
            ix.floor = region.base;
            ix.floor_ts = chunk_head_ts(&region.bytes);
            if ix.floor >= old_floor {
                break;
            }
            chunk_size = chunk_size.saturating_mul(4);
        }

        let matched = ix.stops.get(id).filter(|v| since.matches(v)).cloned();
        ix.stamp = cur_key;
        self.store_entry(plain, ix);
        match matched {
            Some((ep, ts)) => StopLookup::Stopped(ep, ts),
            None if timed_out => StopLookup::TimedOut,
            None => StopLookup::NotStopped,
        }
    }
}

fn parent_stop_cache() -> &'static Mutex<ParentStopStore> {
    static CACHE: OnceLock<Mutex<ParentStopStore>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(ParentStopStore::new(PARENT_STOP_CACHE_CAP))
    })
}

/// What the followers of the session transcripts had read, kept on disk for the next start of the front: the stops
/// each parent records, and the background shells each transcript starts. They were held in memory only, so each
/// release (one every 20 to 60 minutes) read up to 64 MiB of every live parent and whole helper transcripts again.
/// A resumed entry is proven as a held one is, by the file's inode and the bytes before its cursor, and read on
/// from there.
pub struct Kept {
    at: PathBuf,
    /// When the last save was, and how many bytes had been scanned by then.
    last: Mutex<(Instant, u64)>,
}

/// A save is due after so many scanned bytes, or after so long with any: a save is one small file, written whole.
const KEPT_BYTES: u64 = 8 << 20;
const KEPT_EVERY: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(serde::Serialize)]
struct KeptOut<'a> {
    stops: Vec<(&'a PathBuf, &'a ParentStopEntry)>,
    starts: Vec<(&'a PathBuf, &'a BgStartEntry)>,
    shells: Vec<(&'a PathBuf, &'a BgStartEntry)>,
    agy: Vec<(&'a PathBuf, &'a agyledger::Entry)>,
}

#[derive(serde::Deserialize)]
struct KeptIn {
    stops: Vec<(PathBuf, ParentStopEntry)>,
    starts: Vec<(PathBuf, BgStartEntry)>,
    shells: Vec<(PathBuf, BgStartEntry)>,
    agy: Vec<(PathBuf, agyledger::Entry)>,
}

/// Names what wrote a kept file: the text of the two files that hold every rule an entry was made by. A release that
/// changes one reads the transcripts anew.
pub(crate) fn kept_stamp() -> &'static str {
    static STAMP: OnceLock<String> = OnceLock::new();
    STAMP.get_or_init(|| format!("transcript-followers {}", fleetd_infra::crypto::sha256_hex(concat!(include_str!("followers.rs"), include_str!("agyledger.rs")).as_bytes())))
}

pub(crate) fn kept_out(stops: &ParentStopStore, starts: &BgStartStore, shells: &BgStartStore, agy: &agyledger::Store) -> Result<Vec<u8>, String> {
    let out = KeptOut { stops: stops.entries.iter().collect(), starts: starts.entries.iter().collect(), shells: shells.entries.iter().collect(), agy: agy.entries.iter().collect() };
    serde_json::to_vec(&out).map_err(|e| e.to_string())
}

/// Entries already held stay: they were read by this process.
pub(crate) fn kept_in(at: &Path, stops: &mut ParentStopStore, starts: &mut BgStartStore, shells: &mut BgStartStore, agy: &mut agyledger::Store) -> Result<(), String> {
    let kept: KeptIn = serde_json::from_slice(&fleetd_infra::checkpoint::load_stamped(at, kept_stamp())?.payload).map_err(|e| e.to_string())?;
    for (path, e) in kept.stops {
        stops.tick = stops.tick.max(e.tick);
        stops.entries.entry(path).or_insert(e);
    }
    for (store, rows) in [(starts, kept.starts), (shells, kept.shells)] {
        for (path, e) in rows {
            store.tick = store.tick.max(e.tick);
            store.entries.entry(path).or_insert(e);
        }
    }
    for (path, e) in kept.agy {
        agy.tick = agy.tick.max(e.tick);
        agy.entries.entry(path).or_insert(e);
    }
    Ok(())
}

impl Kept {
    /// Takes up what `at` holds, into the process's followers. Without a file that proves itself the transcripts are read
    /// anew.
    pub fn resume(at: PathBuf) -> Kept {
        let shells = ShellStarts::default();
        let mut shells = shells.lock();
        let mut stops = parent_stop_cache().lock().unwrap_or_else(|e| e.into_inner());
        let mut starts = bg_start_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Err(why) = kept_in(&at, &mut stops, &mut starts, &mut shells, &mut agyledger::store()) {
            if at.exists() {
                eprintln!("{}: not resumed, the transcripts are read anew: {why}", at.display());
            }
        }
        let scanned = stops.scanned + starts.scanned + shells.scanned + agyledger::store().scanned;
        Kept { at, last: Mutex::new((Instant::now(), scanned)) }
    }

    /// What to save now, when enough was scanned since the last time.
    fn due(&self) -> Option<Result<Vec<u8>, String>> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let shells = ShellStarts::default();
        let shells = shells.lock();
        let stops = parent_stop_cache().lock().unwrap_or_else(|e| e.into_inner());
        let starts = bg_start_cache().lock().unwrap_or_else(|e| e.into_inner());
        let agy = agyledger::store();
        let scanned = stops.scanned + starts.scanned + shells.scanned + agy.scanned;
        let more = scanned.saturating_sub(last.1);
        if more == 0 || more < KEPT_BYTES && last.0.elapsed() < KEPT_EVERY {
            return None;
        }
        *last = (Instant::now(), scanned);
        Some(kept_out(&stops, &starts, &shells, &agy))
    }

    /// Saves when a save is due; the file is written with no follower locked.
    pub fn save(&self) {
        let Some(due) = self.due() else { return };
        if let Err(why) = due.and_then(|p| fleetd_infra::checkpoint::save(&self.at, kept_stamp(), &[], &p)) {
            eprintln!("{}: not saved: {why}", self.at.display());
        }
    }
}

fn parent_transcript_of(subagents_dir: &Path) -> Option<PathBuf> {
    let sub = if subagents_dir.file_name().is_some_and(|n| n == "subagents") {
        subagents_dir
    } else {
        subagents_dir.ancestors().find(|a| a.file_name().is_some_and(|n| n == "subagents"))?
    };
    let session = sub.parent()?;
    let project = session.parent()?;
    let sid = session.file_name()?.to_str()?;
    in_folder(project, sid).map(|(p, _)| p)
}

/// Shared process-wide [`ParentStopStore::lookup_stop`] backed by `PARENT_STOP_CACHE`,
/// so `fleetd-planner::census::Census` (`notified_until` / `stop_ts`), `paused_for_own_work_at`,
/// and fresh `Census::default()` callers (`lane-fill-nudge`, `lane-end`, `helper_census`) share
/// one incremental parent-transcript index instead of double-scanning up to 64 MiB per seat.
#[allow(clippy::too_many_arguments)]
pub fn lookup_parent_stop(
    parent_path: &Path,
    id: &str,
    since: StopSince<'_>,
    stop_statuses: &[String],
    waiting_marker: &str,
    window: u64,
    deadline: Option<Instant>,
) -> StopLookup {
    parent_stop_cache().lock().unwrap_or_else(|e| e.into_inner()).lookup_stop(
        parent_path,
        id,
        since,
        stop_statuses,
        waiting_marker,
        window,
        deadline,
    )
}

/// Look up whether the parent session transcript beside `subagents_dir` proves that helper `id` was stopped at or
/// after `since_epoch`, honoring `settings` (`stop_statuses`, `waiting_marker`, `notify_window_bytes`) and `deadline`
/// (returning [`StopLookup::TimedOut`] so callers fail safe as "holds" when time runs out).
pub fn parent_stopped_at_with(
    subagents_dir: &Path,
    id: &str,
    since_epoch: f64,
    settings: &StopSettings,
    deadline: Option<Instant>,
) -> StopLookup {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return StopLookup::TimedOut;
    }
    let Some(parent_path) = parent_transcript_of(subagents_dir) else {
        return StopLookup::NotStopped;
    };
    parent_stop_cache().lock().unwrap_or_else(|e| e.into_inner()).lookup_stop(
        &parent_path,
        id,
        StopSince::Epoch(since_epoch),
        &settings.stop_statuses,
        &settings.waiting_marker,
        settings.notify_window_bytes,
        deadline,
    )
}
