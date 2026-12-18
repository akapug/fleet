//! Portions of tool-outcome hint extraction and `[WITHDRAWN]` tombstoning are adapted from
//! `sig-cv` (`obs_mask.rs:181-371`, `session_seed.rs:330-344, 416-460`, `assumptions.rs:8, 139-167`),
//! dual-licensed under MIT OR Apache-2.0:
//!   Copyright (c) 2026 Ember Arlynx, Alif Jakir, and Contributors (MIT / Apache-2.0).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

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
    append_jsonl_line(&path, &line)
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
    append_jsonl_line(&path, &line)
}

/// Applies one JSONL line from a withdrawal sidecar or transcript to `out`.
pub(super) fn apply_withdrawal_line(line: &str, out: &mut BTreeMap<String, Withdrawal>, require_type: bool) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    if require_type && !trimmed.contains("withdrawal") {
        return;
    }
    let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()) else {
        return;
    };
    if require_type {
        if obj.get("isSidechain").is_some_and(truthy) {
            return;
        }
        if !matches!(obj.get("type").and_then(Value::as_str), Some("withdrawal" | "statement_withdrawal")) {
            return;
        }
    }
    let Some(id) = obj.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    match obj.get("act").and_then(Value::as_str) {
        Some("withdraw") => {
            out.insert(
                id.to_owned(),
                Withdrawal {
                    id: id.to_owned(),
                    by: obj.get("by").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                    at: obj.get("at").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                    because: obj.get("because").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                    superseded_by: obj.get("superseded_by").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                },
            );
        }
        Some("restore") => {
            out.remove(id);
        }
        _ => {}
    }
}

fn read_withdrawal_sidecar(path: &Path, out: &mut BTreeMap<String, Withdrawal>) {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(_) => return,
    };
    for line in String::from_utf8_lossy(&bytes).lines() {
        apply_withdrawal_line(line, out, false);
    }
}

fn read_transcript_withdrawals_tail(transcript: &str, scan_bytes: u64, out: &mut BTreeMap<String, Withdrawal>) {
    if transcript.is_empty() || scan_bytes == 0 {
        return;
    }
    let mut fh = match super::attach::open_transcript(transcript) {
        Ok(f) => f,
        Err(_) => return,
    };
    let size = match fh.seek(SeekFrom::End(0)) {
        Ok(s) => s,
        Err(_) => return,
    };
    let start = size.saturating_sub(scan_bytes);
    let mut raw = Vec::new();
    if fh.seek(SeekFrom::Start(start)).is_err() || fh.take(scan_bytes).read_to_end(&mut raw).is_err() {
        return;
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.split('\n');
    if start > 0 {
        let _ = lines.next();
    }
    for line in lines {
        apply_withdrawal_line(line, out, true);
    }
}

/// Durably mirrors any non-sidechain `"type": "withdrawal"` / `"statement_withdrawal"` events from `transcript`
/// into `<global>/.state/powercompact/<session>.withdrawn.jsonl`, idempotently (only appending events that change the
/// current active state in the session log). This preserves withdrawals across later compactions even after the
/// transcript grows past [`TRANSCRIPT_WITHDRAW_SCAN_BYTES`].
pub fn sync_transcript_withdrawals(global_dir: &Path, session: &str, transcript: &str) {
    sync_transcript_withdrawals_bounded(global_dir, session, transcript, TRANSCRIPT_WITHDRAW_SCAN_BYTES);
}

/// Like [`sync_transcript_withdrawals`], bounding the trailing transcript scan to `scan_bytes`.
pub(super) fn sync_transcript_withdrawals_bounded(
    global_dir: &Path,
    session: &str,
    transcript: &str,
    scan_bytes: u64,
) {
    if session.is_empty() || transcript.is_empty() || scan_bytes == 0 {
        return;
    }
    let mut existing = BTreeMap::new();
    read_withdrawal_sidecar(&session_withdrawn_path(global_dir, session), &mut existing);
    let mut fh = match super::attach::open_transcript(transcript) {
        Ok(f) => f,
        Err(_) => return,
    };
    let size = match fh.seek(SeekFrom::End(0)) {
        Ok(s) => s,
        Err(_) => return,
    };
    let start = size.saturating_sub(scan_bytes);
    let mut raw = Vec::new();
    if fh.seek(SeekFrom::Start(start)).is_err() || fh.take(scan_bytes).read_to_end(&mut raw).is_err() {
        return;
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.split('\n');
    if start > 0 {
        let _ = lines.next();
    }
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains("withdrawal") {
            continue;
        }
        let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()) else {
            continue;
        };
        if obj.get("isSidechain").is_some_and(truthy)
            || !matches!(obj.get("type").and_then(Value::as_str), Some("withdrawal" | "statement_withdrawal"))
        {
            continue;
        }
        let Some(id) = obj.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let by = obj.get("by").and_then(Value::as_str).unwrap_or("").trim();
        let at = obj.get("at").and_then(Value::as_str).unwrap_or("").trim();
        match obj.get("act").and_then(Value::as_str) {
            Some("withdraw") => {
                let ev = Withdrawal {
                    id: id.to_owned(),
                    by: by.to_owned(),
                    at: at.to_owned(),
                    because: obj.get("because").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                    superseded_by: obj.get("superseded_by").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                };
                if existing.get(id) != Some(&ev) && record_withdrawal(global_dir, session, &ev).is_ok() {
                    existing.insert(id.to_owned(), ev);
                }
            }
            Some("restore") if existing.contains_key(id) && record_restore(global_dir, session, id, by, at).is_ok() => {
                existing.remove(id);
            }
            _ => {}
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
        read_transcript_withdrawals_tail(t, transcript_scan_bytes, &mut out);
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
}
