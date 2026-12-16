//! `fleet store miss --transcript`: tools invoked just before a sentence in a transcript tail
//! (`fleetd/hooks/store/miss.py`). Skips sidechains, keeps the last `KEPT_TOOLS` calls toward the
//! sentence's final occurrence, and names the path on any unreadable or unmatched transcript.

use crate::settings_ops::SettingsEngine;
use crate::store_act;
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::json;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::Path;

const KEPT_TOOLS: usize = 12;

#[derive(Clone)]
pub(crate) struct Reader {
    pub tool: String,
    pub input: Value,
}

/// Collapse runs of whitespace, `*`, backtick, and `_` to one space, trim, and Unicode-lowercase
/// (`char::to_lowercase`, NOT `to_ascii_lowercase`, so `É` matches `état`).
pub(crate) fn squash(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c.is_whitespace() || matches!(c, '*' | '`' | '_') {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.extend(c.to_lowercase());
        }
    }
    out
}

fn oserror_name(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

/// Tools just before `said` (nearest first), or `(None, reason)` if unreadable or absent in tail.
pub(crate) fn readers_before(path: &Path, said: &str, tail_bytes: u64) -> (Option<Vec<Reader>>, Option<String>) {
    let want = squash(said);
    if want.is_empty() {
        return (None, Some("no sentence to look for".to_string()));
    }
    let (bytes, cut) = match read_no_follow(path, tail_bytes, true) {
        Ok(v) => v,
        Err(err) => {
            return (
                None,
                Some(format!("transcript unreadable ({}: {}) at {}", oserror_name(err.kind()), err, path.display())),
            );
        }
    };
    let mut tools: VecDeque<Reader> = VecDeque::with_capacity(KEPT_TOOLS);
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.split('\n');
    if cut {
        lines.next();
    }
    let mut found: Option<Vec<Reader>> = None;
    for raw in lines {
        if !raw.contains("\"assistant\"") {
            continue;
        }
        let Ok(row) = json::decode::<Value>(raw.as_bytes()) else { continue };
        if row.get("type").and_then(Value::as_str) != Some("assistant")
            || row.get("isSidechain").and_then(Value::as_bool).unwrap_or(false)
        {
            continue;
        }
        let Some(content) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
        for block in content {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    if tools.len() == KEPT_TOOLS {
                        tools.pop_front();
                    }
                    tools.push_back(Reader {
                        tool: block.get("name").and_then(Value::as_str).unwrap_or("?").to_string(),
                        input: block.get("input").cloned().unwrap_or_else(|| json!({})),
                    });
                }
                Some("text") if squash(block.get("text").and_then(Value::as_str).unwrap_or("")).contains(&want) => {
                    found = Some(tools.iter().rev().cloned().collect());
                }
                _ => {}
            }
        }
    }
    match found {
        Some(tools) => (Some(tools), None),
        None => (None, Some(format!("no assistant turn in the last {tail_bytes} bytes carries the sentence: {}", path.display()))),
    }
}

/// Tool name plus its command/file_path (or JSON input), whitespace-collapsed and capped at 100 chars.
pub(crate) fn tool_words(reader: &Reader) -> String {
    let text = ["command", "file_path"]
        .into_iter()
        .find_map(|k| reader.input.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .map(str::to_string)
        .unwrap_or_else(|| pyjson::dumps_spaced(&PyJson::from(&reader.input)));
    let head: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect();
    format!("{} {head}", reader.tool)
}

/// First reader standing in a route cell, nearest first.
pub(crate) fn nearest_cell<'a>(readers: &'a [Reader], settings: &SettingsEngine, now: f64) -> Option<(String, &'a Reader)> {
    readers.iter().find_map(|r| store_act::act_cell(&r.tool, &r.input, settings, now).map(|cell| (cell, r)))
}

/// Capture payload JSON (`sort_keys=True`) replaying the reader's tool call.
pub(crate) fn act_payload(reader: &Reader) -> String {
    pyjson::dumps_value(&json!({ "tool_name": reader.tool, "tool_input": reader.input }), None, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squash_folds_case_past_ascii_like_python_str_lower() {
        assert_eq!(squash("ÉTAT MAJOR"), squash("état major"));
        assert_eq!(squash("ÉTAT"), "état");
    }

    #[test]
    fn squash_collapses_markdown_and_spacing() {
        assert_eq!(squash("**Lead:** _two  meters_ `x`"), "lead: two meters x");
    }

    #[test]
    fn readers_before_keeps_window_and_formats_tool_words_and_payload() {
        let dir = std::env::temp_dir().join(format!("g5-miss-readers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let mut lines: Vec<String> = (0..15)
            .map(|i| json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":format!("cmd-{i}")}}]}}).to_string())
            .collect();
        lines.push(json!({"type":"assistant","isSidechain":true,"message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"side"}}]}}).to_string());
        lines.push(json!({"type":"assistant","message":{"content":[{"type":"text","text":"target phrase"}]}}).to_string());
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let (tools, why) = readers_before(&path, "target phrase", 1 << 20);
        assert!(why.is_none());
        let tools = tools.unwrap();
        assert_eq!(tools.len(), KEPT_TOOLS);
        assert_eq!(tool_words(&tools[0]), "Bash cmd-14");
        assert!(act_payload(&tools[0]).contains("\"tool_name\": \"Bash\""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
