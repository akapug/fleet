//! Moved verbatim from `fleetd-hooks/src/powercompact/condense.rs` Part 1 so both callers share one
//! implementation. The code is adapted from `sig-cv` (`obs_mask.rs:181-371`, `session_seed.rs:330-344`),
//! dual-licensed under MIT OR Apache-2.0:
//!   Copyright (c) 2026 Ember Arlynx, Alif Jakir, and Contributors (MIT / Apache-2.0).

use serde_json::{Map, Value};

/// Maximum length in chars for a sanitized single-line tool outcome hint (`sig-cv obs_mask.rs`).
pub const MAX_OUTCOME_HINT_CHARS: usize = 72;
/// Maximum length in chars for a condensed single-line command label.
pub const MAX_COMMAND_CHARS: usize = 120;

/// Sanitizes an arbitrary string into a single-line, control-free, delimiter-safe hint of at most `max_chars`.
pub fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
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
