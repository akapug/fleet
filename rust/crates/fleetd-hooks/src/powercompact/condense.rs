//! Portions of tool-outcome hint extraction and `[WITHDRAWN]` tombstoning are adapted from
//! `sig-cv` (`obs_mask.rs:181-371`, `session_seed.rs:330-344, 416-460`, `assumptions.rs:8, 139-167`),
//! and the structural observation trim of Part 3 is adapted from `sig-cv` (`obs_trim.rs:1-520`),
//! dual-licensed under MIT OR Apache-2.0:
//!   Copyright (c) 2026 Ember Arlynx, Alif Jakir, and Contributors (MIT / Apache-2.0).

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{open_no_follow, read_regular};
use serde_json::{json, Map, Value};

use super::owners::{py_str, OwnerWord};
use super::{safe_name, store_dir};
use crate::facts::truthy;

/// Maximum length in chars for a sanitized single-line tool outcome hint (`sig-cv obs_mask.rs`).
pub const MAX_OUTCOME_HINT_CHARS: usize = 72;
/// Maximum length in chars for a condensed single-line command label.
pub const MAX_COMMAND_CHARS: usize = 120;
/// Maximum length in chars for a withdrawal reason in a `[WITHDRAWN]` tombstone.
const MAX_WITHDRAW_REASON_CHARS: usize = 120;
/// Minimum number of most-recent tool calls preserved even if their timestamps fall outside `tail_window_s`.
pub const MIN_KEEP_COMMANDS: usize = 5;
/// Maximum trailing transcript bytes scanned for transcript-embedded withdrawal events.
const TRANSCRIPT_WITHDRAW_SCAN_BYTES: u64 = 16 * 1024 * 1024;
/// Streaming read buffer size for transcript withdrawal scans (avoids multi-MiB Vec doubling).
const WITHDRAWAL_SCAN_BUF_BYTES: usize = 64 << 10;
/// Anchor length hashed at head and before `complete_end` to verify append-only transcript integrity.
const WITHDRAWAL_ANCHOR_BYTES: u64 = 256;
/// Maximum cached transcripts in the bounded LRU withdrawal scanner.
const WITHDRAWAL_CACHE_MAX_ENTRIES: usize = 64;
/// Maximum cached withdrawal sidecars in the bounded LRU sidecar cache.
const WITHDRAWAL_SIDECAR_CACHE_MAX_ENTRIES: usize = 64;
/// Same-second racy-mtime window before trusting a stat stamp without probing bytes.
const WITHDRAWAL_RACY_S: f64 = 2.0;
/// Canonical tombstone prefix for withdrawn statements (`sig-cv assumptions.rs`).
pub const WITHDRAWN_TOMBSTONE_PREFIX: &str = "[WITHDRAWN]";

// --- Part 1: Command + Outcome Condensation -------------------------------------------------------------------------

/// Sanitizes an arbitrary string into a single-line, control-free, delimiter-safe hint of at most `max_chars`.
fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars.saturating_add(16)));
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !cleaned.is_empty();
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        match ch {
            '·' => cleaned.push('-'),
            other => cleaned.push(other),
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out = out.trim_end().to_owned();
    out.push('…');
    out
}

/// Sanitizes an arbitrary string into a single-line, control-free, delimiter-safe outcome hint (`<= 72` chars).
pub fn sanitize_outcome_hint(raw: &str) -> String {
    sanitize_single_line(raw, MAX_OUTCOME_HINT_CHARS)
}

fn parse_leading_int(rest: &str) -> Option<i64> {
    let unsigned = rest.strip_prefix('-').unwrap_or(rest);
    let digits = unsigned.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let len = rest.len() - unsigned.len() + digits;
    rest[..len].parse::<i64>().ok()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TestSummaryCounts {
    passed: u64,
    failed: u64,
}

/// Reads a test runner's summary line: outcome words carrying a count (`3 passed`, `1 failed`, `2 failures`),
/// or a `test result:` verdict line.
fn test_summary_counts(lower_line: &str) -> Option<TestSummaryCounts> {
    let mut counts = TestSummaryCounts::default();
    let mut counted = false;
    let mut pending: Option<u64> = None;
    for token in lower_line.split(|c: char| !c.is_ascii_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        if let Ok(n) = token.parse::<u64>() {
            pending = Some(n);
            continue;
        }
        if let Some(n) = pending.take() {
            match token {
                "passed" | "passing" => {
                    counts.passed = counts.passed.saturating_add(n);
                    counted = true;
                }
                "failed" | "failing" | "failure" | "failures" => {
                    counts.failed = counts.failed.saturating_add(n);
                    counted = true;
                }
                _ => {}
            }
        }
    }
    if counted {
        return Some(counts);
    }
    lower_line.strip_prefix("test result:").map(|rest| TestSummaryCounts {
        passed: 0,
        failed: u64::from(rest.trim_start().starts_with("failed")),
    })
}

/// Extracts a compact sanitized 1-line tool outcome summary (exit code / counted test line / first error line,
/// capped to `<= 72` chars) from raw tool output (`sig-cv obs_mask.rs:273-350`), folding in optional harness metadata
/// (`explicit_exit` from `toolUseResult`, `is_error` from `tool_result`).
pub fn extract_tool_outcome_hint_with_meta(raw_output: &str, explicit_exit: Option<i64>, is_error: bool) -> String {
    let mut detected_exit: Option<i64> = None;
    let mut summary_line: Option<&str> = None;
    let mut summary_has_failures = false;
    let mut error_line: Option<&str> = None;
    let mut first_line: Option<&str> = None;

    for raw_line in raw_output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("Created At: ") || line.starts_with("Completed At: ") {
            continue;
        }
        if first_line.is_none() {
            first_line = Some(line);
        }
        for prefix in [
            "Process exited with code ",
            "Command exited with code ",
            "Command failed with exit code ",
            "Error: Exit code ",
            "Exit code ",
            "exit code ",
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                if let Some(code) = parse_leading_int(rest) {
                    detected_exit = Some(code);
                }
            }
        }
        let lower = line.to_ascii_lowercase();
        let summary = test_summary_counts(&lower);
        if let Some(counts) = summary {
            if !summary_has_failures {
                summary_line = Some(line);
                summary_has_failures = counts.failed > 0;
            }
        }
        let passing_summary = summary.is_some_and(|c| c.failed == 0);
        if error_line.is_none()
            && !passing_summary
            && (lower.contains("error")
                || lower.contains("failed")
                || lower.contains("panic")
                || lower.contains("fatal")
                || lower.contains("denied")
                || lower.starts_with("--- fail:")
                || lower.starts_with("fail\t"))
        {
            error_line = Some(line);
        }
    }

    let exit_code = detected_exit.or(explicit_exit);
    let failed = exit_code.is_some_and(|c| c != 0) || is_error;
    let detail = if failed {
        error_line.or(summary_line).or(first_line)
    } else {
        summary_line.or(first_line)
    };

    let raw_hint = match (exit_code, detail) {
        (Some(code), Some(d)) => {
            let d_clean = sanitize_outcome_hint(d);
            let d_lower = d_clean.to_ascii_lowercase();
            if d_lower.starts_with("exit ")
                || d_lower.starts_with("process exited")
                || d_lower.starts_with("command exited")
            {
                format!("exit {code}")
            } else {
                format!("exit {code}: {d_clean}")
            }
        }
        (Some(code), None) => format!("exit {code}"),
        (None, Some(d)) => {
            let d_clean = sanitize_outcome_hint(d);
            let d_lower = d_clean.to_ascii_lowercase();
            if is_error {
                if !d_lower.starts_with("error")
                    && !d_lower.starts_with("failed")
                    && !d_lower.starts_with("exit ")
                {
                    format!("failed: {d_clean}")
                } else {
                    d_clean
                }
            } else if d_lower.starts_with("ok")
                || d_lower.starts_with("passed")
                || d_lower.starts_with("test result:")
                || d_lower.starts_with("exit ")
            {
                d_clean
            } else {
                format!("ok: {d_clean}")
            }
        }
        (None, None) => {
            if is_error {
                "failed".to_owned()
            } else {
                "ok".to_owned()
            }
        }
    };

    let sanitized = sanitize_outcome_hint(&raw_hint);
    if sanitized.is_empty() {
        if is_error { "failed".to_owned() } else { "ok".to_owned() }
    } else {
        sanitized
    }
}

/// Condenses a Claude Code `tool_use` block (`name`, `input`) into a compact 1-line command description (`<= 120` chars).
pub fn summarize_tool_use(name: &str, input: Option<&Value>) -> String {
    let tool = name.trim();
    let obj = input.and_then(Value::as_object);
    let field = |keys: &[&str]| -> Option<&str> {
        let m = obj?;
        keys.iter()
            .find_map(|k| m.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
    };
    let raw = match tool {
        "Bash" | "shell" | "run_command" => match field(&["command", "CommandLine", "cmd"]) {
            Some(cmd) => format!("$ {cmd}"),
            None => "$ (bash)".to_owned(),
        },
        "Read" | "read_file" | "Edit" | "edit_file" | "Write" | "write_file" | "MultiEdit" | "NotebookEdit" => {
            match field(&["file_path", "path", "Path", "notebook_path"]) {
                Some(p) => format!("{tool} {p}"),
                None => tool.to_owned(),
            }
        }
        "Grep" | "Glob" => match (field(&["pattern", "query"]), field(&["path"])) {
            (Some(pat), Some(p)) => format!("{tool} {pat} in {p}"),
            (Some(pat), None) => format!("{tool} {pat}"),
            _ => tool.to_owned(),
        },
        "REPL" => match field(&["code"]) {
            Some(code) => format!("REPL {code}"),
            None => "REPL".to_owned(),
        },
        "Agent" | "Task" => match field(&["description", "prompt"]) {
            Some(desc) => format!("{tool} {desc}"),
            None => tool.to_owned(),
        },
        other => match field(&["command", "file_path", "path", "pattern", "url", "query", "description", "prompt"]) {
            Some(arg) => format!("{other} {arg}"),
            None => other.to_owned(),
        },
    };
    sanitize_single_line(&raw, MAX_COMMAND_CHARS)
}

/// Extracts an explicit numeric exit code from a Claude transcript record's optional `toolUseResult` metadata.
pub fn extract_exit_code(rec: &Map<String, Value>) -> Option<i64> {
    let tur = rec.get("toolUseResult")?.as_object()?;
    ["exitCode", "exit_code", "code"]
        .iter()
        .find_map(|k| tur.get(*k).filter(|v| !v.is_boolean()).and_then(Value::as_i64))
}

/// Whether `toolUseResult` marks the tool execution as interrupted.
pub fn tool_result_interrupted(rec: &Map<String, Value>) -> bool {
    rec.get("toolUseResult")
        .and_then(Value::as_object)
        .and_then(|m| m.get("interrupted"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Fallback output text from `toolUseResult.stderr` / `toolUseResult.stdout` when `tool_result.content` is empty.
pub fn tool_result_fallback_output(rec: &Map<String, Value>) -> String {
    let Some(tur) = rec.get("toolUseResult").and_then(Value::as_object) else {
        return String::new();
    };
    let parts: Vec<&str> = ["stderr", "stdout"]
        .iter()
        .filter_map(|k| tur.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .collect();
    parts.join("\n")
}

/// Whether a condensed command string produced by [`summarize_tool_use`] represents a shell tool call (`Bash`,
/// `shell`, `run_command`), where Claude Code sets `is_error: false` exclusively on exit code 0 without emitting a
/// `toolUseResult.exitCode` field.
pub fn is_shell_command(command: Option<&str>) -> bool {
    command.is_some_and(|c| c.starts_with("$ "))
}

/// Formats one condensed older tool call: its command paired with its concise outcome hint and raw byte size.
pub fn format_condensed_tool_call(command: Option<&str>, raw_bytes: usize, outcome: &str) -> String {
    let hint = if outcome.trim().is_empty() { "ok" } else { outcome.trim() };
    match command.map(str::trim).filter(|s| !s.is_empty()) {
        Some(cmd) => format!("{cmd} -> {hint} ({raw_bytes}B)"),
        None => format!("[{raw_bytes}B · {hint}]"),
    }
}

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

fn floor_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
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
        let head_end = floor_boundary(text, limit - limit / 3);
        let tail_start = ceil_boundary(text, text.len() - limit / 3);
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
    &line[..floor_boundary(line, MAX_LOG_LINE_BYTES)]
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

/// Per-session withdrawal event log under `<global>/.state/powercompact/<session>.withdrawn.jsonl`.
pub fn session_withdrawn_path(global_dir: &Path, session: &str) -> PathBuf {
    store_dir(global_dir).join(format!("{}.withdrawn.jsonl", safe_name(session)))
}

fn append_jsonl_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    let mut fh = open_no_follow(path, &mut opts, true)?;
    fh.write_all(line.as_bytes())
}

/// Appends one recorded `"withdraw"` event to `<global>/.state/powercompact/<session>.withdrawn.jsonl`.
pub fn record_withdrawal(global_dir: &Path, session: &str, event: &Withdrawal) -> std::io::Result<()> {
    let id = event.id.trim();
    if id.is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "withdrawal id must not be empty"));
    }
    let path = session_withdrawn_path(global_dir, session);
    let mut row = json!({
        "id": id,
        "act": "withdraw",
        "by": event.by.trim(),
        "at": event.at.trim(),
        "because": event.because.trim(),
    });
    if !event.superseded_by.trim().is_empty() {
        row["superseded_by"] = json!(event.superseded_by.trim());
    }
    let line = format!("{}\n", fleetd_infra::pyjson::dumps_value(&row, None, true));
    let res = append_jsonl_line(&path, &line);
    if res.is_ok() {
        invalidate_sidecar_cache(&path);
    }
    res
}

/// Appends one recorded `"restore"` event to `<global>/.state/powercompact/<session>.withdrawn.jsonl`.
pub fn record_restore(global_dir: &Path, session: &str, id: &str, by: &str, at: &str) -> std::io::Result<()> {
    let id = id.trim();
    if id.is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "restore id must not be empty"));
    }
    let path = session_withdrawn_path(global_dir, session);
    let row = json!({
        "id": id,
        "act": "restore",
        "by": by.trim(),
        "at": at.trim(),
    });
    let line = format!("{}\n", fleetd_infra::pyjson::dumps_value(&row, None, true));
    let res = append_jsonl_line(&path, &line);
    if res.is_ok() {
        invalidate_sidecar_cache(&path);
    }
    res
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_meta(m: &fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }

    fn is_settled(self, now_wall: f64) -> bool {
        let mtime_s = self.mtime as f64 + self.mtime_nsec as f64 * 1e-9;
        let ctime_s = self.ctime as f64 + self.ctime_nsec as f64 * 1e-9;
        now_wall - mtime_s.max(ctime_s) >= WITHDRAWAL_RACY_S
    }
}

fn wall_now_s() -> f64 {
    fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ParsedWithdrawalOp {
    Withdraw(Withdrawal),
    Restore { id: String, by: String, at: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexedWithdrawalEvent {
    line_start: u64,
    op: ParsedWithdrawalOp,
}

#[derive(Clone)]
struct TranscriptWithdrawalEntry {
    tick: u64,
    stamp: FileStamp,
    window_start: u64,
    complete_end: u64,
    anchor_head: String,
    anchor_tail: String,
    events: Vec<IndexedWithdrawalEvent>,
    eof_event: Option<IndexedWithdrawalEvent>,
}

#[derive(Default)]
struct TranscriptWithdrawalCache {
    tick: u64,
    entries: HashMap<PathBuf, TranscriptWithdrawalEntry>,
}

impl TranscriptWithdrawalCache {
    fn touch_get(&mut self, path: &Path) -> Option<TranscriptWithdrawalEntry> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(path)?;
        entry.tick = tick;
        Some(entry.clone())
    }

    fn insert(&mut self, path: PathBuf, mut entry: TranscriptWithdrawalEntry) {
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        if !self.entries.contains_key(&path) && self.entries.len() >= WITHDRAWAL_CACHE_MAX_ENTRIES {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.tick)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(path, entry);
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }
}

fn transcript_withdrawal_cache() -> &'static Mutex<TranscriptWithdrawalCache> {
    static CACHE: OnceLock<Mutex<TranscriptWithdrawalCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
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

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if haystack.len() < needle.len() {
        return false;
    }
    let limit = haystack.len() - rest.len();
    let mut i = 0;
    while i < limit {
        if haystack[i] == first && haystack[i + 1..i + 1 + rest.len()] == *rest {
            return true;
        }
        i += 1;
    }
    false
}

fn parse_withdrawal_line(line: &str, require_type: bool) -> Option<ParsedWithdrawalOp> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if require_type && !trimmed.contains("withdrawal") {
        return None;
    }
    let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()) else {
        return None;
    };
    if require_type {
        if obj.get("isSidechain").is_some_and(truthy) {
            return None;
        }
        if !matches!(obj.get("type").and_then(Value::as_str), Some("withdrawal" | "statement_withdrawal")) {
            return None;
        }
    }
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
            Some((stamp, stamp.is_settled(now_wall)))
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
        if let Some(op) = parse_withdrawal_line(line, false) {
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

fn read_anchor_hash(fh: &mut File, offset: u64, len: u64, bytes_read: &mut u64) -> Option<String> {
    if len == 0 {
        return Some(String::new());
    }
    let mut buf = vec![0u8; len as usize];
    fh.seek(SeekFrom::Start(offset)).ok()?;
    fh.read_exact(&mut buf).ok()?;
    *bytes_read = bytes_read.saturating_add(len);
    Some(sha256_hex(&buf))
}

fn compute_anchors(fh: &mut File, complete_end: u64, bytes_read: &mut u64) -> Option<(String, String)> {
    if complete_end == 0 {
        return Some((String::new(), String::new()));
    }
    let head_len = complete_end.min(WITHDRAWAL_ANCHOR_BYTES);
    let head = read_anchor_hash(fh, 0, head_len, bytes_read)?;
    if complete_end <= WITHDRAWAL_ANCHOR_BYTES {
        return Some((head.clone(), head));
    }
    let tail_off = complete_end.saturating_sub(WITHDRAWAL_ANCHOR_BYTES);
    let tail = read_anchor_hash(fh, tail_off, WITHDRAWAL_ANCHOR_BYTES, bytes_read)?;
    Some((head, tail))
}

fn verify_anchors(fh: &mut File, entry: &TranscriptWithdrawalEntry, bytes_read: &mut u64) -> bool {
    if entry.complete_end == 0 {
        return false;
    }
    let head_len = entry.complete_end.min(WITHDRAWAL_ANCHOR_BYTES);
    let Some(head) = read_anchor_hash(fh, 0, head_len, bytes_read) else {
        return false;
    };
    if head != entry.anchor_head {
        return false;
    }
    if entry.complete_end <= WITHDRAWAL_ANCHOR_BYTES {
        return head == entry.anchor_tail;
    }
    let tail_off = entry.complete_end.saturating_sub(WITHDRAWAL_ANCHOR_BYTES);
    let Some(tail) = read_anchor_hash(fh, tail_off, WITHDRAWAL_ANCHOR_BYTES, bytes_read) else {
        return false;
    };
    tail == entry.anchor_tail
}

fn stream_scan_withdrawals(
    fh: &mut File,
    read_from: u64,
    read_end: u64,
    skip_start_offset: Option<u64>,
    bytes_read: &mut u64,
) -> Option<(Vec<IndexedWithdrawalEvent>, Option<IndexedWithdrawalEvent>, Option<u64>)> {
    if read_from >= read_end {
        return Some((Vec::new(), None, None));
    }
    fh.seek(SeekFrom::Start(read_from)).ok()?;
    let to_read = read_end - read_from;
    let mut reader = BufReader::with_capacity(WITHDRAWAL_SCAN_BUF_BYTES, Read::by_ref(fh).take(to_read));
    let mut line_buf = Vec::new();
    let mut cur_offset = read_from;
    let mut complete_end: Option<u64> = None;
    let mut events = Vec::new();
    let mut eof_event = None;
    loop {
        line_buf.clear();
        let n = reader.read_until(b'\n', &mut line_buf).ok()?;
        if n == 0 {
            break;
        }
        *bytes_read = bytes_read.saturating_add(n as u64);
        let line_start = cur_offset;
        cur_offset += n as u64;
        let has_nl = line_buf.ends_with(b"\n");
        if has_nl {
            complete_end = Some(cur_offset);
        }
        if skip_start_offset.is_some_and(|s| line_start <= s) {
            continue;
        }
        if !contains_bytes(&line_buf, b"withdrawal") {
            continue;
        }
        let line = String::from_utf8_lossy(&line_buf);
        let Some(op) = parse_withdrawal_line(&line, true) else {
            continue;
        };
        let indexed = IndexedWithdrawalEvent { line_start, op };
        if has_nl {
            events.push(indexed);
        } else {
            eof_event = Some(indexed);
        }
    }
    Some((events, eof_event, complete_end))
}

fn scan_slice_withdrawals(
    buf: &[u8],
    read_from: u64,
    skip_start_offset: Option<u64>,
) -> (Vec<IndexedWithdrawalEvent>, Option<IndexedWithdrawalEvent>, Option<u64>) {
    if buf.is_empty() {
        return (Vec::new(), None, None);
    }
    let mut cur_offset = read_from;
    let mut complete_end: Option<u64> = None;
    let mut events = Vec::new();
    let mut eof_event = None;
    let mut pos = 0usize;
    while pos < buf.len() {
        let nl_rel = buf[pos..].iter().position(|&b| b == b'\n');
        let (end, has_nl) = match nl_rel {
            Some(rel) => (pos + rel + 1, true),
            None => (buf.len(), false),
        };
        let line_buf = &buf[pos..end];
        let line_start = cur_offset;
        cur_offset += line_buf.len() as u64;
        pos = end;
        if has_nl {
            complete_end = Some(cur_offset);
        }
        if skip_start_offset.is_some_and(|s| line_start <= s) {
            continue;
        }
        if !contains_bytes(line_buf, b"withdrawal") {
            continue;
        }
        let line = String::from_utf8_lossy(line_buf);
        let Some(op) = parse_withdrawal_line(&line, true) else {
            continue;
        };
        let indexed = IndexedWithdrawalEvent { line_start, op };
        if has_nl {
            events.push(indexed);
        } else {
            eof_event = Some(indexed);
        }
    }
    (events, eof_event, complete_end)
}

fn compute_anchors_from_tail(
    tail: &crate::transcript_tail::TailRead,
    complete_end: u64,
) -> Option<(String, String)> {
    if complete_end == 0 {
        return Some((String::new(), String::new()));
    }
    if tail.file_start != 0 || complete_end > tail.size {
        return None;
    }
    let slice = tail.as_slice();
    let head_len = complete_end.min(WITHDRAWAL_ANCHOR_BYTES) as usize;
    if slice.len() < head_len {
        return None;
    }
    let head = sha256_hex(&slice[..head_len]);
    if complete_end <= WITHDRAWAL_ANCHOR_BYTES {
        return Some((head.clone(), head));
    }
    let tail_off = complete_end.saturating_sub(WITHDRAWAL_ANCHOR_BYTES) as usize;
    let tail_end = complete_end as usize;
    if slice.len() < tail_end {
        return None;
    }
    let tail_hash = sha256_hex(&slice[tail_off..tail_end]);
    Some((head, tail_hash))
}

fn filter_window_ops(
    events: &[IndexedWithdrawalEvent],
    eof_event: Option<&IndexedWithdrawalEvent>,
    start: u64,
) -> Vec<ParsedWithdrawalOp> {
    let keep = |ev: &IndexedWithdrawalEvent| start == 0 || ev.line_start > start;
    let mut out = Vec::new();
    for ev in events {
        if keep(ev) {
            out.push(ev.op.clone());
        }
    }
    if let Some(ev) = eof_event.filter(|e| keep(e)) {
        out.push(ev.op.clone());
    }
    out
}

/// Scans `transcript`'s trailing `scan_bytes` for non-sidechain withdrawal/restore events using a
/// bounded incremental LRU cache (stat-validated on unchanged settled files, anchor-validated on
/// appends/racy writes, and 64 KiB streaming on cold misses). Returns `(events, bytes_read)`.
#[cfg(test)]
fn scan_transcript_withdrawals_at(
    transcript: &str,
    scan_bytes: u64,
    now_wall: f64,
) -> (Vec<ParsedWithdrawalOp>, u64) {
    scan_transcript_withdrawals_with_tail(transcript, scan_bytes, now_wall, None)
}

fn lookup_warm_tail(
    path: &Path,
    target: Option<&Path>,
    want: u64,
    settings: &BTreeMap<String, Value>,
) -> Option<crate::transcript_tail::TailRead> {
    if let Some(tail) = crate::transcript_tail::read_tail_if_warm(path, want, settings) {
        return Some(tail);
    }
    target
        .filter(|t| *t != path)
        .and_then(|t| crate::transcript_tail::read_tail_if_warm(t, want, settings))
}

fn lookup_warm_suffix(
    path: &Path,
    target: Option<&Path>,
    settings: &BTreeMap<String, Value>,
) -> Option<crate::transcript_tail::TailRead> {
    if let Some(tail) = crate::transcript_tail::read_warm_suffix(path, settings) {
        return Some(tail);
    }
    target
        .filter(|t| *t != path)
        .and_then(|t| crate::transcript_tail::read_warm_suffix(t, settings))
}

fn scan_transcript_withdrawals_with_tail(
    transcript: &str,
    scan_bytes: u64,
    now_wall: f64,
    settings: Option<&BTreeMap<String, Value>>,
) -> (Vec<ParsedWithdrawalOp>, u64) {
    if transcript.is_empty() || scan_bytes == 0 {
        return (Vec::new(), 0);
    }
    let path = PathBuf::from(transcript);
    let meta = match fs::metadata(&path) {
        Ok(m) if m.is_file() => m,
        _ => {
            transcript_withdrawal_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
            return (Vec::new(), 0);
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    let size = stamp.size;
    let start = size.saturating_sub(scan_bytes);
    let settled = stamp.is_settled(now_wall);

    let cached = transcript_withdrawal_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .touch_get(&path);

    // Fast path 1: settled unchanged file already covered by cached window -> 0 bytes read, 0 opens.
    if let Some(entry) = cached.as_ref().filter(|e| settled && e.stamp == stamp && e.window_start <= start) {
        return (filter_window_ops(&entry.events, entry.eof_event.as_ref(), start), 0);
    }

    let warm_target = settings
        .filter(|s| crate::transcript_tail::hold_bytes(s) > 0)
        .and_then(|_| fleetd_infra::fs::shared_target(&path).ok());

    let mut fh = match fleetd_infra::transcript::open(transcript) {
        Ok(f) => f,
        Err(_) => {
            transcript_withdrawal_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
            return (Vec::new(), 0);
        }
    };
    let fmeta = match fh.metadata() {
        Ok(m) if m.is_file() => m,
        _ => return (Vec::new(), 0),
    };
    let fstamp = FileStamp::from_meta(&fmeta);
    let fsize = fstamp.size;
    let fstart = fsize.saturating_sub(scan_bytes);
    let mut bytes_read = 0u64;

    if let Some(mut entry) = cached {
        let same_file = entry.stamp.dev == fstamp.dev && entry.stamp.ino == fstamp.ino;
        if same_file && entry.window_start <= fstart {
            // Fast path 2: racy unchanged file with no trailing partial line -> verify <=512 B anchors.
            if fsize == entry.stamp.size && entry.complete_end == fsize && entry.eof_event.is_none() {
                if fsize == 0 || verify_anchors(&mut fh, &entry, &mut bytes_read) {
                    entry.stamp = fstamp;
                    let out = filter_window_ops(&entry.events, None, fstart);
                    transcript_withdrawal_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(path, entry);
                    return (out, bytes_read);
                }
            } else if entry.complete_end > 0
                && fsize >= entry.complete_end
                && entry.complete_end >= fstart
                && verify_anchors(&mut fh, &entry, &mut bytes_read)
            {
                // Fast path 3: append-only growth (or trailing partial line refresh) -> prefer
                // already-warm `transcript_tail` bytes in memory, else stream only the delta.
                let warm_tail = settings.and_then(|s| {
                    let want = fsize - entry.complete_end;
                    if want == 0 {
                        return None;
                    }
                    let tail = lookup_warm_tail(&path, warm_target.as_deref(), want, s)?;
                    ((tail.dev, tail.ino) == (fstamp.dev, fstamp.ino)
                        && tail.size == fsize
                        && tail.file_start <= entry.complete_end)
                        .then_some(tail)
                });
                let scanned = if let Some(ref tail) = warm_tail {
                    let slice_off = (entry.complete_end - tail.file_start) as usize;
                    Some(scan_slice_withdrawals(&tail.as_slice()[slice_off..], entry.complete_end, None))
                } else {
                    stream_scan_withdrawals(&mut fh, entry.complete_end, fsize, None, &mut bytes_read)
                };
                if let Some((new_events, new_eof, new_complete)) = scanned {
                    let advanced = new_complete.is_some_and(|c| c > entry.complete_end);
                    let next_complete = new_complete.unwrap_or(entry.complete_end);
                    let next_anchors = if advanced {
                        warm_tail
                            .as_ref()
                            .and_then(|t| compute_anchors_from_tail(t, next_complete))
                            .or_else(|| compute_anchors(&mut fh, next_complete, &mut bytes_read))
                    } else {
                        Some((entry.anchor_head.clone(), entry.anchor_tail.clone()))
                    };
                    if let Some((head, tail)) = next_anchors {
                        entry.events.extend(new_events);
                        // Preserve wider cached windows (e.g. 16 MiB PreCompact) when a narrower caller
                        // (e.g. 1 MiB prompt fallback) advances the file on append-only growth, so the next
                        // wide call never invalidates and re-reads 16 MiB.
                        let keep_start = entry
                            .window_start
                            .max(fsize.saturating_sub(TRANSCRIPT_WITHDRAW_SCAN_BYTES));
                        if keep_start > 0 {
                            entry.events.retain(|ev| ev.line_start > keep_start);
                        }
                        entry.window_start = keep_start;
                        entry.complete_end = next_complete;
                        entry.anchor_head = head;
                        entry.anchor_tail = tail;
                        entry.eof_event = new_eof;
                        entry.stamp = fstamp;
                        let out = filter_window_ops(&entry.events, entry.eof_event.as_ref(), fstart);
                        transcript_withdrawal_cache()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(path, entry);
                        return (out, bytes_read);
                    }
                }
            }
        }
    }

    // Cold path / rewrite / truncation / window widen: prefer already-warm `transcript_tail`
    // covering `[fstart..fsize)` in memory; if a warm suffix covers `[tail.file_start..fsize)`,
    // stream only the uncovered prefix `[fstart..boundary)` and scan the warm suffix from memory;
    // else stream `[fstart..fsize)` in 64 KiB chunks.
    let skip_opt = (fstart > 0).then_some(fstart);
    let warm_cold_tail = settings.and_then(|s| {
        let want = fsize - fstart;
        if want == 0 {
            return None;
        }
        let tail = lookup_warm_tail(&path, warm_target.as_deref(), want, s)?;
        ((tail.dev, tail.ino) == (fstamp.dev, fstamp.ino)
            && tail.size == fsize
            && tail.file_start <= fstart)
            .then_some(tail)
    });
    let warm_partial_tail = if warm_cold_tail.is_none() {
        settings.and_then(|s| {
            let tail = lookup_warm_suffix(&path, warm_target.as_deref(), s)?;
            ((tail.dev, tail.ino) == (fstamp.dev, fstamp.ino)
                && tail.size == fsize
                && tail.file_start > fstart
                && tail.file_start < fsize)
                .then_some(tail)
        })
    } else {
        None
    };
    let Some((events, eof_event, maybe_complete)) = (if let Some(ref tail) = warm_cold_tail {
        let slice_off = (fstart - tail.file_start) as usize;
        Some(scan_slice_withdrawals(&tail.as_slice()[slice_off..], fstart, skip_opt))
    } else if let Some(ref tail) = warm_partial_tail {
        if let Some(rel_nl) = tail.as_slice().iter().position(|&b| b == b'\n') {
            let boundary = tail.file_start.saturating_add(rel_nl as u64).saturating_add(1);
            stream_scan_withdrawals(&mut fh, fstart, boundary, skip_opt, &mut bytes_read).map(
                |(mut pref_events, _pref_eof, pref_complete)| {
                    let (tail_events, tail_eof, tail_complete) =
                        scan_slice_withdrawals(&tail.as_slice()[rel_nl + 1..], boundary, None);
                    pref_events.extend(tail_events);
                    (pref_events, tail_eof, tail_complete.or(pref_complete))
                },
            )
        } else {
            stream_scan_withdrawals(&mut fh, fstart, fsize, skip_opt, &mut bytes_read)
        }
    } else {
        stream_scan_withdrawals(&mut fh, fstart, fsize, skip_opt, &mut bytes_read)
    }) else {
        return (Vec::new(), bytes_read);
    };
    let complete_end = maybe_complete.unwrap_or(0);
    let out = filter_window_ops(&events, eof_event.as_ref(), fstart);
    let anchors = warm_cold_tail
        .as_ref()
        .and_then(|t| compute_anchors_from_tail(t, complete_end))
        .or_else(|| {
            let tail = warm_partial_tail.as_ref()?;
            if complete_end <= WITHDRAWAL_ANCHOR_BYTES || complete_end < tail.file_start + WITHDRAWAL_ANCHOR_BYTES {
                return None;
            }
            let tail_off = (complete_end - WITHDRAWAL_ANCHOR_BYTES - tail.file_start) as usize;
            let tail_end = (complete_end - tail.file_start) as usize;
            let slice = tail.as_slice();
            if slice.len() < tail_end {
                return None;
            }
            let head = read_anchor_hash(&mut fh, 0, WITHDRAWAL_ANCHOR_BYTES, &mut bytes_read)?;
            let tail_hash = sha256_hex(&slice[tail_off..tail_end]);
            Some((head, tail_hash))
        })
        .or_else(|| compute_anchors(&mut fh, complete_end, &mut bytes_read));
    if let Some((anchor_head, anchor_tail)) = anchors {
        let entry = TranscriptWithdrawalEntry {
            tick: 0,
            stamp: fstamp,
            window_start: fstart,
            complete_end,
            anchor_head,
            anchor_tail,
            events,
            eof_event,
        };
        transcript_withdrawal_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path, entry);
    }
    (out, bytes_read)
}

fn read_transcript_withdrawals_tail(
    transcript: &str,
    scan_bytes: u64,
    settings: &BTreeMap<String, Value>,
    out: &mut BTreeMap<String, Withdrawal>,
) {
    let (ops, _) = scan_transcript_withdrawals_with_tail(transcript, scan_bytes, wall_now_s(), Some(settings));
    for op in &ops {
        apply_withdrawal_op(op, out);
    }
}

/// Durably mirrors any non-sidechain `"type": "withdrawal"` / `"statement_withdrawal"` events from `transcript`
/// into `<global>/.state/powercompact/<session>.withdrawn.jsonl`, idempotently (only appending events that change the
/// current active state in the session log). Passes `settings` so the scan reuses an already-warm `transcript_tail`
/// window instead of re-streaming the transcript from disk. This preserves withdrawals across later compactions even
/// after the transcript grows past [`TRANSCRIPT_WITHDRAW_SCAN_BYTES`].
pub fn sync_transcript_withdrawals(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    session: &str,
    transcript: &str,
) {
    sync_transcript_withdrawals_bounded(
        global_dir,
        Some(settings),
        session,
        transcript,
        TRANSCRIPT_WITHDRAW_SCAN_BYTES,
    );
}

/// Like [`sync_transcript_withdrawals`], bounding the trailing transcript scan to `scan_bytes`.
pub(super) fn sync_transcript_withdrawals_bounded(
    global_dir: &Path,
    settings: Option<&BTreeMap<String, Value>>,
    session: &str,
    transcript: &str,
    scan_bytes: u64,
) {
    if session.is_empty() || transcript.is_empty() || scan_bytes == 0 {
        return;
    }
    let (ops, _) = scan_transcript_withdrawals_with_tail(transcript, scan_bytes, wall_now_s(), settings);
    if ops.is_empty() {
        return;
    }
    let mut existing = BTreeMap::new();
    read_withdrawal_sidecar(&session_withdrawn_path(global_dir, session), &mut existing);
    for op in ops {
        match op {
            ParsedWithdrawalOp::Withdraw(ev) => {
                if existing.get(&ev.id) != Some(&ev) && record_withdrawal(global_dir, session, &ev).is_ok() {
                    existing.insert(ev.id.clone(), ev);
                }
            }
            ParsedWithdrawalOp::Restore { id, by, at }
                if existing.contains_key(&id) && record_restore(global_dir, session, &id, &by, &at).is_ok() =>
            {
                existing.remove(&id);
            }
            ParsedWithdrawalOp::Restore { .. } => {}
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

/// Loads all currently active statement withdrawals for `session` across:
/// 1. Fleet's global owner-words withdrawal sidecar (`owner-words.withdrawn.jsonl`),
/// 2. The session's power-compact withdrawal log (`<session>.withdrawn.jsonl`), and
/// 3. Non-sidechain `"type": "withdrawal"` events recorded in `transcript`.
pub fn active_withdrawals(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    session: &str,
    transcript: Option<&str>,
) -> BTreeMap<String, Withdrawal> {
    active_withdrawals_bounded(global_dir, settings, session, transcript, TRANSCRIPT_WITHDRAW_SCAN_BYTES)
}

/// Like [`active_withdrawals`], bounding the optional transcript tail scan to `transcript_scan_bytes`.
pub(super) fn active_withdrawals_bounded(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    session: &str,
    transcript: Option<&str>,
    transcript_scan_bytes: u64,
) -> BTreeMap<String, Withdrawal> {
    let mut out = BTreeMap::new();
    let global_sidecar = global_withdrawn_path(global_dir, settings);
    read_withdrawal_sidecar(&global_sidecar, &mut out);
    if !session.is_empty() {
        read_withdrawal_sidecar(&session_withdrawn_path(global_dir, session), &mut out);
    }
    if let Some(t) = transcript {
        read_transcript_withdrawals_tail(t, transcript_scan_bytes, settings, &mut out);
    }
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
/// already expunged), removing the original text so the seat cannot repeat it.
pub fn substitute_withdrawn_owner_words(words: &[OwnerWord], withdrawn: &BTreeMap<String, Withdrawal>) -> Vec<OwnerWord> {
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
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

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

    #[test]
    fn withdrawal_record_and_restore_round_trip() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-pc-condense-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings = BTreeMap::new();
        record_withdrawal(
            &dir,
            "sess-1",
            &Withdrawal {
                id: "u-1".into(),
                by: "owner".into(),
                at: "2026-12-16T20:00:00Z".into(),
                because: "outdated".into(),
                superseded_by: "u-2".into(),
            },
        )
        .unwrap();
        let active = active_withdrawals(&dir, &settings, "sess-1", None);
        assert!(active.contains_key("u-1"));
        let words = vec![OwnerWord {
            id: "u-1".into(),
            ts: "2026-12-16T19:00:00Z".into(),
            text: "wrong directive".into(),
            family: "claude".into(),
            is_correction: true,
        }];
        let sub = substitute_withdrawn_owner_words(&words, &active);
        assert!(!sub[0].text.contains("wrong directive"));
        assert!(sub[0].text.starts_with(WITHDRAWN_TOMBSTONE_PREFIX));
        assert!(!sub[0].is_correction);

        record_restore(&dir, "sess-1", "u-1", "owner", "2026-12-16T20:01:00Z").unwrap();
        let restored = active_withdrawals(&dir, &settings, "sess-1", None);
        assert!(!restored.contains_key("u-1"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-pc-condense-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn settled_wall_for(path: &Path) -> f64 {
        let m = fs::metadata(path).unwrap();
        let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
            .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
        changed + WITHDRAWAL_RACY_S + 10.0
    }

    #[test]
    fn transcript_withdrawal_cache_avoids_reread_on_settled_and_racy_hits() {
        let dir = test_dir("warm-hits");
        let tp = dir.join("transcript.jsonl");
        let filler = format!("{}\n", serde_json::json!({"type": "assistant", "text": "x".repeat(2048)}));
        let mut body = filler.repeat(64);
        body.push_str("{\"type\":\"withdrawal\",\"act\":\"withdraw\",\"id\":\"w-1\",\"by\":\"owner\",\"at\":\"2026-12-18T09:00:00Z\",\"because\":\"old\"}\n");
        fs::write(&tp, &body).unwrap();
        let tp_str = tp.to_string_lossy().into_owned();
        let size = body.len() as u64;

        // Cold scan reads the file + <=512 B anchors.
        let racy_wall = settled_wall_for(&tp) - WITHDRAWAL_RACY_S - 10.0;
        let (ops1, read1) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, racy_wall);
        assert_eq!(ops1.len(), 1);
        assert!(read1 >= size, "cold scan should read transcript ({read1} vs {size})");

        // Racy repeat hit probes only <=512 B anchors, never re-reading the 130+ KiB file.
        let (ops2, read2) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, racy_wall);
        assert_eq!(ops2, ops1);
        assert!(read2 <= WITHDRAWAL_ANCHOR_BYTES * 2, "racy hit must probe only anchors, read {read2} B");

        // Settled repeat hit reads 0 bytes.
        let settled_wall = settled_wall_for(&tp);
        let (ops3, read3) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, settled_wall);
        assert_eq!(ops3, ops1);
        assert_eq!(read3, 0, "settled hit must read 0 bytes");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_withdrawal_cache_scans_only_appended_delta_on_large_file() {
        let dir = test_dir("append-delta");
        let tp = dir.join("big.jsonl");
        let chunk = format!("{}\n", serde_json::json!({"type": "assistant", "text": "a".repeat(4000)}));
        let mut body = String::with_capacity(chunk.len() * 520);
        for _ in 0..520 {
            body.push_str(&chunk);
        }
        body.push_str("{\"type\":\"withdrawal\",\"act\":\"withdraw\",\"id\":\"w-1\",\"by\":\"owner\",\"at\":\"t1\",\"because\":\"b1\"}\n");
        fs::write(&tp, &body).unwrap();
        let tp_str = tp.to_string_lossy().into_owned();
        let initial_len = body.len() as u64;
        assert!(initial_len > 2_000_000, "fixture should exceed 2 MiB");

        let wall = settled_wall_for(&tp);
        let (ops1, read1) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, wall);
        assert_eq!(ops1.len(), 1);
        assert!(read1 >= initial_len);

        // Append a small delta (restore w-1 + withdraw w-2): warm scan reads only delta + anchors.
        let delta = concat!(
            "{\"type\":\"withdrawal\",\"act\":\"restore\",\"id\":\"w-1\",\"by\":\"owner\",\"at\":\"t2\"}\n",
            "{\"type\":\"statement_withdrawal\",\"act\":\"withdraw\",\"id\":\"w-2\",\"by\":\"owner\",\"at\":\"t3\",\"because\":\"b2\"}\n"
        );
        let mut fh = OpenOptions::new().append(true).open(&tp).unwrap();
        fh.write_all(delta.as_bytes()).unwrap();
        drop(fh);

        let wall2 = settled_wall_for(&tp);
        let (ops2, read2) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, wall2);
        assert_eq!(ops2.len(), 3);
        let max_expected = delta.len() as u64 + WITHDRAWAL_ANCHOR_BYTES * 4;
        assert!(
            read2 <= max_expected,
            "incremental append on 2+ MiB file read {read2} B (expected <= {max_expected} B)"
        );

        let mut active = BTreeMap::new();
        for op in &ops2 {
            apply_withdrawal_op(op, &mut active);
        }
        assert!(!active.contains_key("w-1"));
        assert!(active.contains_key("w-2"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_withdrawal_cache_invalidates_on_rewrite_and_truncation() {
        let dir = test_dir("invalidate");
        let tp = dir.join("rewrite.jsonl");
        let line1 = "{\"type\":\"withdrawal\",\"act\":\"withdraw\",\"id\":\"w-old\",\"by\":\"owner\",\"at\":\"t1\",\"because\":\"old\"}\n";
        let pad = format!("{}\n", serde_json::json!({"type": "assistant", "text": "z".repeat(512)}));
        let v1 = format!("{pad}{line1}");
        fs::write(&tp, &v1).unwrap();
        let tp_str = tp.to_string_lossy().into_owned();

        let racy = settled_wall_for(&tp) - WITHDRAWAL_RACY_S - 10.0;
        let (ops1, _) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, racy);
        assert_eq!(ops1.len(), 1);

        // Same-size in-place rewrite (different head/tail bytes) must invalidate on racy probe.
        let line2 = "{\"type\":\"withdrawal\",\"act\":\"withdraw\",\"id\":\"w-new\",\"by\":\"owner\",\"at\":\"t1\",\"because\":\"new\"}\n";
        assert_eq!(line1.len(), line2.len());
        let v2 = format!("{pad}{line2}");
        fs::write(&tp, &v2).unwrap();
        let (ops2, read2) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, racy);
        assert!(read2 >= v2.len() as u64, "rewrite must trigger full rescan");
        let mut active = BTreeMap::new();
        for op in &ops2 {
            apply_withdrawal_op(op, &mut active);
        }
        assert!(!active.contains_key("w-old"));
        assert!(active.contains_key("w-new"));

        // Truncation must also invalidate cleanly.
        fs::write(&tp, "").unwrap();
        let (ops3, _) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, racy);
        assert!(ops3.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_withdrawal_cache_matches_window_boundary_and_partial_eof_line() {
        let dir = test_dir("boundary-eof");
        let tp = dir.join("boundary.jsonl");
        let w1 = "{\"type\":\"withdrawal\",\"act\":\"withdraw\",\"id\":\"w-early\",\"by\":\"owner\",\"at\":\"t1\",\"because\":\"early\"}\n";
        let w2 = "{\"type\":\"withdrawal\",\"act\":\"withdraw\",\"id\":\"w-late\",\"by\":\"owner\",\"at\":\"t2\",\"because\":\"late\"}";
        let body = format!("{w1}{w2}");
        fs::write(&tp, &body).unwrap();
        let tp_str = tp.to_string_lossy().into_owned();

        // Trailing line without '\n' must still be returned immediately.
        let wall = settled_wall_for(&tp);
        let (ops1, _) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, wall);
        assert_eq!(ops1.len(), 2);

        // Complete the trailing line with '\n' and add a large tail so w-early ages out of a small window.
        let tail = format!("\n{}\n", serde_json::json!({"type": "assistant", "text": "q".repeat(512)}));
        let mut fh = OpenOptions::new().append(true).open(&tp).unwrap();
        fh.write_all(tail.as_bytes()).unwrap();
        drop(fh);

        let total = fs::metadata(&tp).unwrap().len();
        // Window covers w2 + tail (excludes w1 whose line_start == 0 <= start).
        let window = total - (w1.len() as u64 - 1);
        let wall2 = settled_wall_for(&tp);
        let (ops2, _) = scan_transcript_withdrawals_at(&tp_str, window, wall2);
        let mut active = BTreeMap::new();
        for op in &ops2 {
            apply_withdrawal_op(op, &mut active);
        }
        assert!(!active.contains_key("w-early"), "aged-out event must be excluded");
        assert!(active.contains_key("w-late"), "completed EOF event inside window must be preserved");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_and_active_withdrawals_share_warm_cache_and_sidecar_invalidation() {
        let dir = test_dir("sync-active");
        let tp = dir.join("sess.jsonl");
        let w = "{\"type\":\"withdrawal\",\"act\":\"withdraw\",\"id\":\"w-sync\",\"by\":\"owner\",\"at\":\"t1\",\"because\":\"mirrored\"}\n";
        fs::write(&tp, w).unwrap();
        let tp_str = tp.to_string_lossy().into_owned();
        let settings = BTreeMap::new();

        sync_transcript_withdrawals_bounded(&dir, Some(&settings), "s-share", &tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES);
        let active = active_withdrawals_bounded(&dir, &settings, "s-share", Some(&tp_str), TRANSCRIPT_WITHDRAW_SCAN_BYTES);
        assert!(active.contains_key("w-sync"));

        // Restoring through record_restore invalidates the sidecar cache immediately.
        record_restore(&dir, "s-share", "w-sync", "owner", "t2").unwrap();
        let after_restore = active_withdrawals_bounded(&dir, &settings, "s-share", None, TRANSCRIPT_WITHDRAW_SCAN_BYTES);
        assert!(!after_restore.contains_key("w-sync"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn g2_narrow_fallback_scan_preserves_wider_precompact_window_on_append() {
        let dir = test_dir("wide-narrow-preserve");
        let tp = dir.join("sess.jsonl");
        let w_early = "{\"type\":\"withdrawal\",\"act\":\"withdraw\",\"id\":\"w-wide\",\"by\":\"owner\",\"at\":\"t1\",\"because\":\"keep across narrow\"}\n";
        let pad = format!("{}\n", serde_json::json!({"type": "progress", "pad": "z".repeat(4000)}));
        {
            let mut f = File::create(&tp).unwrap();
            f.write_all(w_early.as_bytes()).unwrap();
            for _ in 0..340 {
                f.write_all(pad.as_bytes()).unwrap();
            }
        }
        let tp_str = tp.to_string_lossy().into_owned();
        let file_len = fs::metadata(&tp).unwrap().len();
        let narrow = 1024 * 1024;
        assert!(file_len > narrow + 200_000);

        // 1. Wide PreCompact scan caches [0..file_len).
        let (ops_wide1, bytes_cold) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, settled_wall_for(&tp));
        assert!(bytes_cold >= file_len);
        assert!(ops_wide1.iter().any(|op| matches!(op, ParsedWithdrawalOp::Withdraw(w) if w.id == "w-wide")));

        // 2. Append 1 line, then run narrow 1 MiB fallback scan: must NOT clobber wide window_start!
        {
            let mut f = OpenOptions::new().append(true).open(&tp).unwrap();
            f.write_all(b"{\"type\":\"progress\",\"pad\":\"tiny-1\"}\n").unwrap();
        }
        let (ops_narrow, bytes_narrow) = scan_transcript_withdrawals_at(&tp_str, narrow, settled_wall_for(&tp));
        assert!(ops_narrow.is_empty(), "narrow 1 MiB window must still filter out w-wide");
        assert!(bytes_narrow * 10 < file_len, "narrow append scan must read delta only, got {bytes_narrow} B");

        // 3. Append 1 more line, then run wide PreCompact scan again: must stay incremental (>10x drop) and still see w-wide!
        {
            let mut f = OpenOptions::new().append(true).open(&tp).unwrap();
            f.write_all(b"{\"type\":\"progress\",\"pad\":\"tiny-2\"}\n").unwrap();
        }
        let (ops_wide2, bytes_wide2) = scan_transcript_withdrawals_at(&tp_str, TRANSCRIPT_WITHDRAW_SCAN_BYTES, settled_wall_for(&tp));
        assert!(
            bytes_wide2 * 10 < file_len,
            "second wide scan after narrow fallback must NOT re-read full {file_len} B, read {bytes_wide2} B"
        );
        assert!(
            ops_wide2.iter().any(|op| matches!(op, ParsedWithdrawalOp::Withdraw(w) if w.id == "w-wide")),
            "wide scan must still see w-wide preserved across narrow append"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
