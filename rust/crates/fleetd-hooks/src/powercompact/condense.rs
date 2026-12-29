//! Portions of `[WITHDRAWN]` tombstoning are adapted from
//! `sig-cv` (`session_seed.rs:416-460`, `assumptions.rs:8, 139-167`),
//! and the structural observation trim of Part 3 is adapted from `sig-cv` (`obs_trim.rs:1-520`),
//! dual-licensed under MIT OR Apache-2.0:
//!   Copyright (c) 2026 Ember Arlynx, Alif Jakir, and Contributors (MIT / Apache-2.0).

use fleetd_infra::filecache::FileStamp;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_infra::fs::read_regular;
use serde_json::{Map, Value};

use super::owners::{py_str, OwnerWord};
#[cfg(test)]
use serde_json::json;

pub use fleetd_infra::toolhint::{
    extract_exit_code, extract_tool_outcome_hint_with_meta, format_condensed_tool_call, is_shell_command,
    sanitize_outcome_hint, sanitize_single_line, summarize_tool_use, tool_result_fallback_output,
    tool_result_interrupted, MAX_COMMAND_CHARS, MAX_OUTCOME_HINT_CHARS,
};

/// Maximum length in chars for a withdrawal reason in a `[WITHDRAWN]` tombstone.
const MAX_WITHDRAW_REASON_CHARS: usize = 120;
/// Minimum number of most-recent tool calls preserved even if their timestamps fall outside `tail_window_s`.
pub const MIN_KEEP_COMMANDS: usize = 5;
/// Maximum cached withdrawal sidecars in the bounded LRU sidecar cache.
const WITHDRAWAL_SIDECAR_CACHE_MAX_ENTRIES: usize = 64;
/// Same-second racy-mtime window before trusting a stat stamp without probing bytes.
const WITHDRAWAL_RACY_S: f64 = 2.0;
/// Canonical tombstone prefix for withdrawn statements (`sig-cv assumptions.rs`).
pub const WITHDRAWN_TOMBSTONE_PREFIX: &str = "[WITHDRAWN]";

// --- Part 1b: Superseded reads (sig-cv `turns.rs` `NormalizedSession::superseded_read_turns`) -------------------------
//
// A read of a file that was later read or written again is superseded: only the latest view of each file needs to
// survive a compaction, so the earlier read drops out of the working tail entirely. Adapted from sig-cv
// `turns.rs:60-95` (MIT OR Apache-2.0, Copyright (c) 2026 Ember Arlynx, Alif Jakir, and Contributors); fleet
// adaptation: the tail carries condensed one-line commands rather than typed turns, so the touch is parsed back
// out of the `Read <path>` / `Edit <path>` command shape [`summarize_tool_use`] writes.

/// The `(is_read, path)` a condensed file-tool command touches, or None when the command is not a file tool.
/// Read-class tools (`Read`, `read_file`) mark the touch a read; write-class tools (`Edit`, `Write`, `MultiEdit`,
/// `NotebookEdit`, `edit_file`, `write_file`) a write. The path is the whole remainder of the command line, since
/// [`summarize_tool_use`] renders `{tool} {path}` and paths may carry spaces.
pub fn file_tool_touch(command: &str) -> Option<(bool, &str)> {
    let (tool, path) = command.split_once(' ')?;
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    match tool {
        "Read" | "read_file" => Some((true, path)),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "edit_file" | "write_file" => Some((false, path)),
        _ => None,
    }
}

/// Drops every `tool_result` tail item whose condensed command is a read of a file a later item reads or writes
/// again (sig-cv `superseded_read_turns`): the latest view of each file is what a successor needs, the superseded
/// read is noise. Non-read commands, reads of files never touched again, and items without a command survive
/// untouched. Order of the survivors is preserved.
pub fn drop_superseded_reads(items: &mut Vec<Value>) {
    use std::collections::HashMap;
    // The last tail position that touches each path, any touch class.
    let mut last_touch: HashMap<String, usize> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        let Some(command) = item.get("command").and_then(Value::as_str) else { continue };
        if let Some((_, path)) = file_tool_touch(command) {
            last_touch.insert(path.to_owned(), idx);
        }
    }
    let mut idx = 0usize;
    items.retain(|item| {
        let keep = match item.get("command").and_then(Value::as_str).and_then(|c| file_tool_touch(c)) {
            Some((true, path)) => last_touch.get(path).is_some_and(|&last| last == idx),
            _ => true,
        };
        idx += 1;
        keep
    });
}
// A large tool result keeps its SHAPE instead of collapsing to the 72-char hint alone: every top-level key, every
// error field and the first+last items of each array survive while bulk is replaced by `[... N items elided...]`
// markers; JSON Lines are treated as an array of records; other text keeps its head, tail and failure lines. Fleet
// adaptation: sig-v2's markers point at a CAS digest (`-> sig blob get <blake3>`); fleetd-hooks has no retrievable
// blob store, so the markers carry no blob-get suffix. Trimming is a pure function of the observation and the
// configuration, so the same output always renders to the same bytes.

/// Raw outputs at or under this size keep only the 72-char hint path; larger ones are structurally trimmed.
pub const STRUCT_TRIM_MIN_RAW_BYTES: usize = 6 * 1024;
/// Default size a large observation is trimmed towards inside a condensed tail item.
pub const DEFAULT_STRUCT_TRIM_TARGET_BYTES: usize = 2 * 1024;

/// Array items kept under an error field, front and back (`sig-cv obs_trim.rs:21-22`).
const ERROR_KEEP_HEAD_ITEMS: usize = 8;
const ERROR_KEEP_TAIL_ITEMS: usize = 4;
/// Longest log line kept whole.
const MAX_LOG_LINE_BYTES: usize = 400;

/// Configuration for the structural trim (`sig-cv obs_trim.rs:28-44`), sized for a condensed carry tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObsTrimConfig {
    /// Observations at or under this size are left alone; larger ones are trimmed towards it.
    pub target_bytes: usize,
    /// Leading items kept from each array.
    pub keep_head_items: usize,
    /// Trailing items kept from each array.
    pub keep_tail_items: usize,
    /// Longest string value kept whole.
    pub max_string_bytes: usize,
    /// Longest string kept whole under an error field.
    pub max_error_string_bytes: usize,
    /// Leading and trailing lines kept from a plain-text log.
    pub keep_head_lines: usize,
    pub keep_tail_lines: usize,
    /// Failure-reporting lines kept from the middle of a log.
    pub keep_signal_lines: usize,
}

impl Default for ObsTrimConfig {
    fn default() -> Self {
        Self {
            target_bytes: DEFAULT_STRUCT_TRIM_TARGET_BYTES,
            keep_head_items: 2,
            keep_tail_items: 1,
            max_string_bytes: 512,
            max_error_string_bytes: 2_048,
            keep_head_lines: 12,
            keep_tail_lines: 20,
            keep_signal_lines: 24,
        }
    }
}

/// Which shape one trimmed observation had (`sig-cv obs_trim.rs:61-67`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObsTrimFormat {
    Json,
    JsonLines,
    Log,
}

/// A trimmed observation and what was removed from it (`sig-cv obs_trim.rs:69-83`, without the CAS digest).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrimmedObservation {
    pub text: String,
    pub format: ObsTrimFormat,
    pub raw_bytes: u64,
    pub trimmed_bytes: u64,
    pub elided_array_items: u64,
    /// Objects and arrays replaced whole because they sat too deep.
    pub elided_containers: u64,
    pub elided_string_bytes: u64,
    pub elided_lines: u64,
}

/// Keys whose values explain a failure and are kept as intact as possible (`sig-cv obs_trim.rs:86-109`).
fn is_error_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "error"
            | "errors"
            | "err"
            | "message"
            | "msg"
            | "stderr"
            | "reason"
            | "detail"
            | "details"
            | "code"
            | "status"
            | "exit_code"
            | "exitcode"
            | "failure"
            | "failures"
            | "panic"
            | "traceback"
            | "stack"
            | "diagnostics"
    )
}


#[derive(Clone, Copy)]
struct TrimLevel {
    head: usize,
    tail: usize,
    max_string: usize,
    /// Containers at this depth or deeper are replaced by a one-line marker.
    max_depth: usize,
}

#[derive(Default)]
struct Elided {
    items: u64,
    containers: u64,
    string_bytes: u64,
}

struct Trimmer {
    level: TrimLevel,
    max_error_string: usize,
    elided: Elided,
}

impl Trimmer {
    fn items_marker(count: usize) -> Value {
        Value::String(format!("[... {count} items elided ...]"))
    }

    fn string(&mut self, text: &str, in_error: bool) -> String {
        let limit = if in_error { self.max_error_string.max(self.level.max_string) } else { self.level.max_string };
        if text.len() <= limit {
            return text.to_owned();
        }
        let head_end = text.floor_char_boundary(limit - limit / 3);
        let tail_start = text.ceil_char_boundary(text.len() - limit / 3);
        let dropped = tail_start.saturating_sub(head_end);
        self.elided.string_bytes += dropped as u64;
        format!("{}[... {dropped} bytes elided ...]{}", &text[..head_end], &text[tail_start.max(head_end)..])
    }

    /// Keep the paths to diagnostics even inside a record that would otherwise disappear.
    fn diagnostics(&mut self, value: &Value) -> Option<Value> {
        match value {
            Value::Object(fields) => {
                let mut kept = Map::new();
                for (key, child) in fields {
                    let diagnostic = if is_error_key(key) {
                        self.value(child, 0, true)
                    } else {
                        match self.diagnostics(child) {
                            Some(d) => d,
                            None => continue,
                        }
                    };
                    kept.insert(key.clone(), diagnostic);
                }
                (!kept.is_empty()).then_some(Value::Object(kept))
            }
            Value::Array(items) => {
                let kept: Vec<Value> = items.iter().filter_map(|item| self.diagnostics(item)).collect();
                (!kept.is_empty()).then_some(Value::Array(kept))
            }
            _ => None,
        }
    }

    fn value(&mut self, value: &Value, depth: usize, in_error: bool) -> Value {
        match value {
            Value::String(text) => Value::String(self.string(text, in_error)),
            Value::Array(items) => {
                if !in_error && depth >= self.level.max_depth && !items.is_empty() {
                    self.elided.containers += 1;
                    if let Some(diagnostics) = self.diagnostics(value) {
                        return diagnostics;
                    }
                    self.elided.items += items.len() as u64;
                    return Self::items_marker(items.len());
                }
                let (head, tail) =
                    if in_error { (ERROR_KEEP_HEAD_ITEMS, ERROR_KEEP_TAIL_ITEMS) } else { (self.level.head, self.level.tail) };
                if items.len() <= head.saturating_add(tail).saturating_add(1) {
                    return Value::Array(items.iter().map(|item| self.value(item, depth + 1, in_error)).collect());
                }
                let mut kept = Vec::with_capacity(head + tail + 1);
                for item in &items[..head] {
                    kept.push(self.value(item, depth + 1, in_error));
                }
                let mut dropped = 0;
                for item in &items[head..items.len() - tail] {
                    if let Some(diagnostic) = self.diagnostics(item) {
                        if dropped > 0 {
                            kept.push(Self::items_marker(dropped));
                            dropped = 0;
                        }
                        kept.push(diagnostic);
                    } else {
                        dropped += 1;
                        self.elided.items += 1;
                    }
                }
                if dropped > 0 {
                    kept.push(Self::items_marker(dropped));
                }
                for item in &items[items.len() - tail..] {
                    kept.push(self.value(item, depth + 1, in_error));
                }
                Value::Array(kept)
            }
            Value::Object(fields) => {
                if !in_error && depth >= self.level.max_depth && !fields.is_empty() {
                    self.elided.containers += 1;
                    if let Some(diagnostics) = self.diagnostics(value) {
                        return diagnostics;
                    }
                    return Value::String(format!("[object with {} keys elided ...]", fields.len()));
                }
                let mut kept = Map::new();
                for (key, child) in fields {
                    let child_in_error = in_error || is_error_key(key);
                    kept.insert(key.clone(), self.value(child, depth + 1, child_in_error));
                }
                Value::Object(kept)
            }
            scalar => scalar.clone(),
        }
    }
}

/// Successively harder settings; the first whose output fits the target is used (`sig-cv obs_trim.rs:282-322`).
fn trim_levels(cfg: &ObsTrimConfig) -> [TrimLevel; 6] {
    let string = cfg.max_string_bytes.max(64);
    [
        TrimLevel { head: cfg.keep_head_items, tail: cfg.keep_tail_items, max_string: string, max_depth: usize::MAX },
        TrimLevel { head: 1, tail: 1, max_string: (string / 2).max(64), max_depth: usize::MAX },
        TrimLevel { head: 1, tail: 0, max_string: (string / 4).max(64), max_depth: usize::MAX },
        TrimLevel { head: 1, tail: 0, max_string: (string / 4).max(64), max_depth: 4 },
        TrimLevel { head: 1, tail: 0, max_string: 64, max_depth: 2 },
        TrimLevel { head: 1, tail: 0, max_string: 64, max_depth: 1 },
    ]
}

fn trim_values(values: &[Value], as_lines: bool, raw: &str, cfg: &ObsTrimConfig) -> TrimmedObservation {
    let mut best: Option<(String, Elided)> = None;
    for level in trim_levels(cfg) {
        let mut trimmer = Trimmer { level, max_error_string: cfg.max_error_string_bytes, elided: Elided::default() };
        let text = if as_lines {
            let records = Value::Array(values.to_vec());
            match trimmer.value(&records, 0, false) {
                Value::Array(lines) => lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n"),
                other => other.to_string(),
            }
        } else {
            trimmer.value(&values[0], 0, false).to_string()
        };
        let fits = text.len() <= cfg.target_bytes;
        best = Some((text, trimmer.elided));
        if fits {
            break;
        }
    }
    let (text, elided) = best.unwrap_or_default();
    TrimmedObservation {
        trimmed_bytes: text.len() as u64,
        text,
        format: if as_lines { ObsTrimFormat::JsonLines } else { ObsTrimFormat::Json },
        raw_bytes: raw.len() as u64,
        elided_array_items: elided.items,
        elided_containers: elided.containers,
        elided_string_bytes: elided.string_bytes,
        elided_lines: 0,
    }
}

/// Trims a JSON object, array, string, or JSON Lines stream larger than `cfg.target_bytes`
/// (`sig-cv obs_trim.rs:376-401`). Returns `None` when `raw` already fits, or is not JSON of either form. The result
/// is valid JSON (one value per line for JSON Lines) with object keys in sorted order.
pub fn trim_large_json_observation(raw: &str, cfg: &ObsTrimConfig) -> Option<TrimmedObservation> {
    if raw.len() <= cfg.target_bytes {
        return None;
    }
    let trimmed = raw.trim();
    if !trimmed.starts_with(['{', '[', '"']) {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return Some(trim_values(&[value], false, raw, cfg));
    }
    let mut records = Vec::new();
    for line in trimmed.lines().filter(|line| !line.trim().is_empty()) {
        records.push(serde_json::from_str::<Value>(line).ok()?);
    }
    (records.len() >= 2).then(|| trim_values(&records, true, raw, cfg))
}

fn is_signal_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["error", "panic", "fail", "fatal", "exception", "traceback", "denied", "timed out"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn clip_log_line(line: &str) -> &str {
    &line[..line.floor_char_boundary(MAX_LOG_LINE_BYTES)]
}

fn render_log(lines: &[&str], head: usize, tail: usize, signals: usize) -> (String, u64) {
    let tail_start = lines.len().saturating_sub(tail).max(head.min(lines.len()));
    let mut keep = vec![false; lines.len()];
    for flag in keep.iter_mut().take(head) {
        *flag = true;
    }
    for flag in keep.iter_mut().skip(tail_start) {
        *flag = true;
    }
    let mut budget = signals;
    for (index, line) in lines.iter().enumerate() {
        if budget == 0 {
            break;
        }
        if !keep[index] && is_signal_line(line) {
            keep[index] = true;
            budget -= 1;
        }
    }
    let mut out = String::new();
    let (mut gap, mut dropped) = (0u64, 0u64);
    for (index, line) in lines.iter().enumerate() {
        if !keep[index] {
            gap += 1;
            continue;
        }
        if gap > 0 {
            out.push_str(&format!("[... {gap} lines elided ...]\n"));
            dropped += gap;
            gap = 0;
        }
        out.push_str(clip_log_line(line));
        out.push('\n');
    }
    if gap > 0 {
        out.push_str(&format!("[... {gap} lines elided ...]\n"));
        dropped += gap;
    }
    (out, dropped)
}

/// Trims plain text larger than `cfg.target_bytes` as a log: the head, the tail and the lines reporting a failure
/// are kept, each clipped to a fixed width (`sig-cv obs_trim.rs:474-509`).
pub fn trim_large_log_observation(raw: &str, cfg: &ObsTrimConfig) -> Option<TrimmedObservation> {
    if raw.len() <= cfg.target_bytes {
        return None;
    }
    let lines: Vec<&str> = raw.lines().collect();
    let (mut head, mut tail, mut signals) = (cfg.keep_head_lines.max(1), cfg.keep_tail_lines.max(1), cfg.keep_signal_lines);
    loop {
        let (text, elided_lines) = render_log(&lines, head, tail, signals);
        if text.len() <= cfg.target_bytes || (head == 1 && tail == 1 && signals == 0) {
            return Some(TrimmedObservation {
                trimmed_bytes: text.len() as u64,
                text,
                format: ObsTrimFormat::Log,
                raw_bytes: raw.len() as u64,
                elided_array_items: 0,
                elided_containers: 0,
                elided_string_bytes: 0,
                elided_lines,
            });
        }
        head = (head / 2).max(1);
        tail = (tail / 2).max(1);
        signals /= 2;
    }
}

/// Trims an observation larger than `cfg.target_bytes`: as JSON when it is JSON, as a log otherwise
/// (`sig-cv obs_trim.rs:511-520`). Returns `None` when it already fits.
pub fn trim_large_observation(raw: &str, cfg: &ObsTrimConfig) -> Option<TrimmedObservation> {
    trim_large_json_observation(raw, cfg).or_else(|| trim_large_log_observation(raw, cfg))
}

/// The condensation path's structural trim: a raw tool output larger than [`STRUCT_TRIM_MIN_RAW_BYTES`] keeps its
/// shape beside the 72-char outcome hint, trimmed towards [`ObsTrimConfig::default`]; smaller outputs keep only the
/// hint. Returns `None` when the output is small enough that the hint already carries all surviving structure.
pub fn struct_trim_tool_output(raw: &str) -> Option<TrimmedObservation> {
    if raw.len() < STRUCT_TRIM_MIN_RAW_BYTES {
        return None;
    }
    trim_large_observation(raw, &ObsTrimConfig::default())
}

// --- Part 2: Recorded Withdrawn Statements --------------------------------------------------------------------------

/// One recorded statement withdrawal event (unified with `owner-words.withdrawn.jsonl`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Withdrawal {
    pub id: String,
    pub by: String,
    pub at: String,
    pub because: String,
    pub superseded_by: String,
}

use fleetd_infra::time::now_epoch as wall_now_s;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ParsedWithdrawalOp {
    Withdraw(Withdrawal),
    Restore { id: String, by: String, at: String },
}

#[derive(Clone)]
struct SidecarEntry {
    tick: u64,
    stamp: FileStamp,
    events: Vec<ParsedWithdrawalOp>,
}

#[derive(Default)]
struct SidecarCache {
    tick: u64,
    entries: HashMap<PathBuf, SidecarEntry>,
}

impl SidecarCache {
    fn get_matching(&mut self, path: &Path, stamp: FileStamp) -> Option<Vec<ParsedWithdrawalOp>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        entry.tick = tick;
        Some(entry.events.clone())
    }

    fn insert(&mut self, path: PathBuf, stamp: FileStamp, events: Vec<ParsedWithdrawalOp>) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if !self.entries.contains_key(&path) && self.entries.len() >= WITHDRAWAL_SIDECAR_CACHE_MAX_ENTRIES {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.tick)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(path, SidecarEntry { tick, stamp, events });
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }
}

fn sidecar_cache() -> &'static Mutex<SidecarCache> {
    static CACHE: OnceLock<Mutex<SidecarCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn invalidate_sidecar_cache(path: &Path) {
    sidecar_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(path);
}

/// One row of the global owner-words withdrawal sidecar: a `withdraw` that stands, or a `restore` that undid one.
fn parse_withdrawal_line(line: &str) -> Option<ParsedWithdrawalOp> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()) else {
        return None;
    };
    let id = obj.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let by = obj.get("by").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let at = obj.get("at").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    match obj.get("act").and_then(Value::as_str) {
        Some("withdraw") => Some(ParsedWithdrawalOp::Withdraw(Withdrawal {
            id: id.to_owned(),
            by,
            at,
            because: obj.get("because").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
            superseded_by: obj.get("superseded_by").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
        })),
        Some("restore") => Some(ParsedWithdrawalOp::Restore {
            id: id.to_owned(),
            by,
            at,
        }),
        _ => None,
    }
}

fn apply_withdrawal_op(op: &ParsedWithdrawalOp, out: &mut BTreeMap<String, Withdrawal>) {
    match op {
        ParsedWithdrawalOp::Withdraw(ev) => {
            out.insert(ev.id.clone(), ev.clone());
        }
        ParsedWithdrawalOp::Restore { id, .. } => {
            out.remove(id);
        }
    }
}

fn read_withdrawal_sidecar(path: &Path, out: &mut BTreeMap<String, Withdrawal>) {
    let now_wall = wall_now_s();
    let stat = match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {
            let stamp = FileStamp::from_meta(&m);
            Some((stamp, now_wall - stamp.changed_ns() as f64 * 1e-9 >= WITHDRAWAL_RACY_S))
        }
        _ => {
            invalidate_sidecar_cache(path);
            return;
        }
    };
    if let Some((stamp, true)) = stat {
        let hit = sidecar_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_matching(path, stamp);
        if let Some(ops) = hit {
            for op in &ops {
                apply_withdrawal_op(op, out);
            }
            return;
        }
    }
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(_) => {
            invalidate_sidecar_cache(path);
            return;
        }
    };
    let mut ops = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        if let Some(op) = parse_withdrawal_line(line) {
            apply_withdrawal_op(&op, out);
            ops.push(op);
        }
    }
    if let Some((stamp, true)) = stat {
        let still_same = fs::symlink_metadata(path)
            .ok()
            .filter(fs::Metadata::is_file)
            .is_some_and(|m| FileStamp::from_meta(&m) == stamp);
        if still_same {
            sidecar_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path.to_path_buf(), stamp, ops);
        }
    }
}
/// Path to Fleet's global owner-words withdrawal sidecar (`owner-words.withdrawn.jsonl`).
pub(super) fn global_withdrawn_path(global_dir: &Path, settings: &BTreeMap<String, Value>) -> PathBuf {
    let rec_setting = settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str);
    fleetd_infra::ownerwords::withdrawn_path(&fleetd_infra::ownerwords::record_path(
        global_dir,
        rec_setting,
        None,
    ))
}

/// Loads the statement withdrawals that stand right now: the rows of Fleet's global owner-words
/// withdrawal sidecar (`owner-words.withdrawn.jsonl`) that no later `restore` row undid.
pub fn active_withdrawals(global_dir: &Path, settings: &BTreeMap<String, Value>) -> BTreeMap<String, Withdrawal> {
    let mut out = BTreeMap::new();
    read_withdrawal_sidecar(&global_withdrawn_path(global_dir, settings), &mut out);
    out
}

/// `true` when a message body already carries a `[WITHDRAWN]` or `[expunged]` tombstone (`sig-cv assumptions.rs:140`).
pub fn is_withdrawn_body(body: &str) -> bool {
    let trimmed = body.trim();
    trimmed.starts_with(WITHDRAWN_TOMBSTONE_PREFIX) || trimmed.eq_ignore_ascii_case("[expunged]")
}

/// Renders a canonical single-line `[WITHDRAWN]` tombstone replacing a retracted statement's text.
pub fn format_withdrawn_tombstone(id: &str, w: Option<&Withdrawal>) -> String {
    let clean_id = sanitize_single_line(id.trim(), 64);
    let clean_id = if clean_id.is_empty() { "unknown".to_owned() } else { clean_id };
    let Some(w) = w else {
        return format!(
            "{WITHDRAWN_TOMBSTONE_PREFIX} statement {clean_id} was retracted; disregard any prior claims or instructions from it."
        );
    };
    let by = sanitize_single_line(&w.by, 32);
    let by_clause = if by.is_empty() { String::new() } else { format!(" by {by}") };
    let sup = sanitize_single_line(&w.superseded_by, 48);
    let sup_clause = if sup.is_empty() { String::new() } else { format!(" (superseded by {sup})") };
    let reason = sanitize_single_line(&w.because, MAX_WITHDRAW_REASON_CHARS);
    if reason.is_empty() {
        format!(
            "{WITHDRAWN_TOMBSTONE_PREFIX} statement {clean_id} retracted{by_clause}{sup_clause}; disregard it."
        )
    } else {
        format!(
            "{WITHDRAWN_TOMBSTONE_PREFIX} statement {clean_id} retracted{by_clause}{sup_clause}: {reason}; disregard it."
        )
    }
}

/// Substitutes `[WITHDRAWN]` tombstones onto any owner words whose `id` is actively withdrawn (or whose body is
/// already expunged), removing the original text so the seat cannot repeat it; leaves out prompts that are only a
/// login code or key on purpose; and masks embedded secrets in the rest.
pub fn substitute_withdrawn_owner_words(words: &[OwnerWord], withdrawn: &BTreeMap<String, Withdrawal>) -> Vec<OwnerWord> {
    // A key or a sign-in code the owner pasted is used once: no carry says it again for two weeks.
    // A quote of the seat's reply could say again what has since been withdrawn: with any withdrawal standing, none is made.
    let quote = |q: &str| if withdrawn.is_empty() { fleetd_infra::mask::mask_prompt(q) } else { String::new() };
    let words: Vec<OwnerWord> = words
        .iter()
        .filter_map(|w| {
            let masked = fleetd_infra::mask::mask_prompt(&w.text);
            if masked.trim() == fleetd_infra::mask::MASKED && !withdrawn.contains_key(&w.id) && !is_withdrawn_body(&w.text) {
                return None;
            }
            Some(OwnerWord { text: masked, reply: w.reply.clone().quoting(quote), ..w.clone() })
        })
        .collect();
    let words = words.as_slice();
    if withdrawn.is_empty() && !words.iter().any(|w| is_withdrawn_body(&w.text)) {
        return words.to_vec();
    }
    words
        .iter()
        .map(|w| {
            if let Some(ev) = withdrawn.get(&w.id) {
                OwnerWord {
                    id: w.id.clone(),
                    ts: w.ts.clone(),
                    text: format_withdrawn_tombstone(&w.id, Some(ev)),
                    family: w.family.clone(),
                    is_correction: false,
                    reply: w.reply.clone(),
                }
            } else if is_withdrawn_body(&w.text) {
                let text = if w.text.trim().starts_with(WITHDRAWN_TOMBSTONE_PREFIX) {
                    w.text.trim().to_owned()
                } else {
                    format_withdrawn_tombstone(&w.id, None)
                };
                OwnerWord {
                    id: w.id.clone(),
                    ts: w.ts.clone(),
                    text,
                    family: w.family.clone(),
                    is_correction: false,
                    reply: w.reply.clone(),
                }
            } else {
                w.clone()
            }
        })
        .collect()
}

/// Substitutes `[WITHDRAWN]` tombstones onto any `recent_tail` items whose `id` is actively withdrawn (or whose body is
/// already expunged), removing the original text so the seat cannot repeat it.
pub fn substitute_withdrawn_tail(tail: &[Value], withdrawn: &BTreeMap<String, Withdrawal>) -> Vec<Value> {
    if withdrawn.is_empty()
        && !tail.iter().any(|it| it.get("text").and_then(Value::as_str).is_some_and(is_withdrawn_body))
    {
        return tail.to_vec();
    }
    tail.iter()
        .map(|item| {
            let Some(obj) = item.as_object() else {
                return item.clone();
            };
            let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
            let text = py_str(obj.get("text"), "");
            let matched = (!id.is_empty()).then(|| withdrawn.get(id)).flatten();
            if matched.is_none() && !is_withdrawn_body(&text) {
                return item.clone();
            }
            let tombstone = if matched.is_some() {
                format_withdrawn_tombstone(id, matched)
            } else if text.trim().starts_with(WITHDRAWN_TOMBSTONE_PREFIX) {
                text.trim().to_owned()
            } else {
                format_withdrawn_tombstone(id, None)
            };
            let mut next = obj.clone();
            next.insert("text".into(), Value::String(tombstone));
            next.insert("withdrawn".into(), Value::Bool(true));
            Value::Object(next)
        })
        .collect()
}

/// Substitutes `[WITHDRAWN]` tombstones onto any `relayed_directives` items whose `source_owner_id` or `reminder_id`
/// is actively withdrawn (or whose `source_text` is already expunged), removing the original text so the seat cannot
/// repeat a retracted relayed statement.
pub(super) fn substitute_withdrawn_relayed(
    relayed: &[Value],
    withdrawn: &BTreeMap<String, Withdrawal>,
) -> Vec<Value> {
    if withdrawn.is_empty()
        && !relayed
            .iter()
            .any(|it| it.get("source_text").and_then(Value::as_str).is_some_and(is_withdrawn_body))
    {
        return relayed.to_vec();
    }
    relayed
        .iter()
        .map(|item| {
            let Some(obj) = item.as_object() else {
                return item.clone();
            };
            let source_id = obj.get("source_owner_id").and_then(Value::as_str).unwrap_or("");
            let reminder_id = obj.get("reminder_id").and_then(Value::as_str).unwrap_or("");
            let text = py_str(obj.get("source_text"), "");
            let matched = (!source_id.is_empty())
                .then(|| withdrawn.get(source_id).map(|ev| (source_id, ev)))
                .flatten()
                .or_else(|| {
                    (!reminder_id.is_empty())
                        .then(|| withdrawn.get(reminder_id).map(|ev| (reminder_id, ev)))
                        .flatten()
                });
            if matched.is_none() && !is_withdrawn_body(&text) {
                return item.clone();
            }
            let tombstone = if let Some((id, ev)) = matched {
                format_withdrawn_tombstone(id, Some(ev))
            } else if text.trim().starts_with(WITHDRAWN_TOMBSTONE_PREFIX) {
                text.trim().to_owned()
            } else {
                let fallback_id = if !source_id.is_empty() { source_id } else { reminder_id };
                format_withdrawn_tombstone(fallback_id, None)
            };
            let mut next = obj.clone();
            next.insert("source_text".into(), Value::String(tombstone));
            next.insert("withdrawn".into(), Value::Bool(true));
            Value::Object(next)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_outcome_prefers_failing_test_summary_and_error_lines() {
        let pass = "Compiling a\nrunning 42 tests\ntest result: ok. 42 passed; 0 failed; 0 ignored\n";
        assert_eq!(
            extract_tool_outcome_hint_with_meta(pass, Some(0), false),
            "exit 0: test result: ok. 42 passed; 0 failed; 0 ignored"
        );

        let multi = "test result: ok. 5 passed; 0 failed\nerror[E0308]: mismatched types\ntest result: FAILED. 3 passed; 1 failed\nProcess exited with code 101\n";
        let got = extract_tool_outcome_hint_with_meta(multi, None, false);
        assert!(got.starts_with("exit 101: error[E0308]: mismatched types"), "{got}");

        assert_eq!(extract_tool_outcome_hint_with_meta("", Some(0), false), "exit 0");
        assert_eq!(extract_tool_outcome_hint_with_meta("", None, true), "failed");
        assert_eq!(extract_tool_outcome_hint_with_meta("", None, false), "ok");
    }

    #[test]
    fn summarize_tool_use_formats_common_tools_compactly() {
        assert_eq!(
            summarize_tool_use("Bash", Some(&json!({"command": "cargo test\n  -p fleetd-hooks"}))),
            "$ cargo test -p fleetd-hooks"
        );
        assert_eq!(
            summarize_tool_use("Edit", Some(&json!({"file_path": "rust/crates/fleetd-hooks/src/lib.rs"}))),
            "Edit rust/crates/fleetd-hooks/src/lib.rs"
        );
        assert_eq!(
            summarize_tool_use("Grep", Some(&json!({"pattern": "recent_tail", "path": "rust/crates/"}))),
            "Grep recent_tail in rust/crates/"
        );
    }

    fn bulky_listing(rows: usize) -> String {
        let results: Vec<Value> = (0..rows)
            .map(|i| {
                json!({
                    "id": i,
                    "path": format!("crates/module_{i}/src/lib.rs"),
                    "snippet": "x".repeat(180),
                    "tags": ["a", "b"],
                })
            })
            .collect();
        json!({
            "ok": false,
            "error": { "code": "partial_failure", "message": "3 partitions timed out", "failures": ["p1", "p2", "p3"] },
            "cursor": "c_42",
            "results": results,
            "stats": { "scanned": rows, "elapsed_ms": 812 },
        })
        .to_string()
    }

    #[test]
    fn large_json_listing_trims_under_target_and_keeps_its_shape() {
        let raw = bulky_listing(200);
        assert!(raw.len() > 40 * 1024, "{}", raw.len());
        let cfg = ObsTrimConfig::default();
        let trimmed = trim_large_json_observation(&raw, &cfg).unwrap();
        assert!(trimmed.text.len() <= cfg.target_bytes, "{}", trimmed.text.len());
        assert_eq!(trimmed.format, ObsTrimFormat::Json);
        assert_eq!(trimmed.raw_bytes, raw.len() as u64);
        assert_eq!(trimmed.trimmed_bytes, trimmed.text.len() as u64);

        let before: Value = serde_json::from_str(&raw).unwrap();
        let after: Value = serde_json::from_str(&trimmed.text).unwrap();
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&after), keys(&before));
        assert_eq!(after["error"], before["error"]);
        assert_eq!(after["stats"], before["stats"]);
        assert_eq!(after["cursor"], "c_42");

        let rows = after["results"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], before["results"][0]);
        assert_eq!(rows[1], before["results"][1]);
        assert_eq!(rows[2], json!(format!("[... {} items elided ...]", before["results"].as_array().unwrap().len() - 3)));
        assert_eq!(rows[3], before["results"][199]);
        // No blob-get suffix: fleet has no retrievable blob store.
        assert!(!trimmed.text.contains("blob get"), "{}", trimmed.text);
    }

    #[test]
    fn trim_is_deterministic_and_skips_what_already_fits() {
        let raw = bulky_listing(200);
        let cfg = ObsTrimConfig::default();
        assert_eq!(trim_large_json_observation(&raw, &cfg), trim_large_json_observation(&raw, &cfg));
        assert!(trim_large_json_observation(&bulky_listing(2), &cfg).is_none());
        assert!(trim_large_observation("plain text", &cfg).is_none());
    }

    #[test]
    fn long_strings_keep_both_ends_and_error_text_stays_whole() {
        let stderr = format!("thread main panicked\n{}", "frame\n".repeat(400));
        let raw = json!({
            "stdout": format!("BEGIN{}END", "é".repeat(30_000)),
            "stderr": stderr.clone(),
            "exit_code": 101,
        })
        .to_string();
        let cfg = ObsTrimConfig::default();
        let trimmed = trim_large_json_observation(&raw, &cfg).unwrap();
        let after: Value = serde_json::from_str(&trimmed.text).unwrap();
        let stdout = after["stdout"].as_str().unwrap();
        assert!(stdout.starts_with("BEGIN") && stdout.ends_with("END"), "{stdout}");
        assert!(stdout.contains("bytes elided"), "{stdout}");
        // stderr is an error key: kept as intact as the error budget allows, never reduced to nothing.
        let kept_err = after["stderr"].as_str().unwrap();
        assert!(kept_err.contains("thread main panicked"), "{kept_err}");
        assert_eq!(after["exit_code"], json!(101));
    }

    #[test]
    fn json_lines_trim_as_a_record_array() {
        let mut lines = String::new();
        for i in 0..120 {
            lines.push_str(&json!({"seq": i, "kind": "note", "text": "y".repeat(120)}).to_string());
            lines.push('\n');
        }
        let cfg = ObsTrimConfig::default();
        let trimmed = trim_large_observation(&lines, &cfg).unwrap();
        assert_eq!(trimmed.format, ObsTrimFormat::JsonLines);
        assert!(trimmed.text.len() <= cfg.target_bytes, "{}", trimmed.text.len());
        let out_lines: Vec<&str> = trimmed.text.lines().collect();
        let first: Value = serde_json::from_str(out_lines[0]).unwrap();
        assert_eq!(first["seq"], json!(0));
        let last = out_lines.last().unwrap();
        let last_rec: Value = serde_json::from_str(last).unwrap();
        assert_eq!(last_rec["seq"], json!(119));
        assert!(trimmed.text.contains("items elided"), "{}", trimmed.text);
    }

    #[test]
    fn plain_log_keeps_head_tail_and_failure_lines() {
        let mut log = String::new();
        for i in 0..400 {
            log.push_str(&format!("info: routine build step {i} done\n"));
            if i == 200 {
                log.push_str("error[E0308]: mismatched types in attach.rs\n");
            }
        }
        let cfg = ObsTrimConfig::default();
        let trimmed = trim_large_log_observation(&log, &cfg).unwrap();
        assert_eq!(trimmed.format, ObsTrimFormat::Log);
        assert!(trimmed.text.len() <= cfg.target_bytes, "{}", trimmed.text.len());
        assert!(trimmed.text.contains("info: routine build step 0 done"), "head missing:\n{}", trimmed.text);
        assert!(trimmed.text.contains("info: routine build step 399 done"), "tail missing:\n{}", trimmed.text);
        assert!(trimmed.text.contains("error[E0308]: mismatched types"), "signal line missing:\n{}", trimmed.text);
        assert!(trimmed.text.contains("lines elided"), "elision marker missing:\n{}", trimmed.text);
        assert!(trimmed.elided_lines > 0);
    }

    #[test]
    fn struct_trim_tool_output_only_fires_on_large_outputs() {
        assert!(struct_trim_tool_output("small output").is_none());
        assert!(struct_trim_tool_output(&"x".repeat(STRUCT_TRIM_MIN_RAW_BYTES - 1)).is_none());
        let big = bulky_listing(100);
        assert!(struct_trim_tool_output(&big).is_some());
    }
}
