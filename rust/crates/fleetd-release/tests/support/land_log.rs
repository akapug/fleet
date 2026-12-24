//! What the landing of a project writes, for the tests of a follower that reads it: its log and the settings file beside it.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The settings file in `t`/land; its log holds these rows, each with its second.
pub fn write(t: &Path, rows: &[(u64, Value)]) -> PathBuf {
    let land = t.join("land");
    std::fs::create_dir_all(&land).expect("land folder");
    let (settings, log) = (land.join("fleet.json"), land.join("fleet.jsonl"));
    let lines: Vec<String> = rows.iter().enumerate().map(|(n, (at, e))| json!({"seq": n + 1, "at_ms": at * 1000, "event": e}).to_string() + "\n").collect();
    std::fs::write(&log, lines.concat()).expect("log");
    let kept = json!({"log": log, "project": {"name": "toy", "url": "", "trunk": "main", "secrets": [], "types": [],
        "test": [], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1}});
    std::fs::write(&settings, kept.to_string()).expect("settings");
    settings
}

fn place(sha: &str) -> Value {
    json!({"commit": sha, "tree": sha, "parent": "f".repeat(40)})
}

fn change(sha: &str) -> String {
    format!("change-{}", &sha[..4])
}

pub fn landed(sha: &str) -> Value {
    json!({"landed": {"change": change(sha), "author": "a", "place": place(sha),
        "touched": {"paths": [], "parts": []}, "chosen": [], "asked_at_ms": 0, "waited": []}})
}
