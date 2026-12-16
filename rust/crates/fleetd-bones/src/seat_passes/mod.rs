//! Gen5 Duty 5 (`fleetd-bones`) Slice C2 — Seat health, wake, memory, capacity, value, idle, rest & wall-park passes.
//!
//! Ported from Gen3 `fleetd/bones/{seathealth,seathealthread,seatwake,seatmem,seatcapacity,seatvalue,idleseat,idleseatread,restlive,reservepark,wallpark}.py`.
//! All thresholds and windows are carried in typed config structs with named defaults (DECISIONS.md in the plan home: no hardcodes).

#![forbid(unsafe_code)]

pub mod health;
pub mod lifecycle;

pub use health::*;
pub use lifecycle::*;

use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::json;
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ============================================================================
// Shared time, formatting, and atomic state helpers
// ============================================================================

/// Format unix epoch seconds as `HH:MMZ`, matching Gen3 `pk.clock_hm`.
pub fn clock_hm(at: f64) -> String {
    if !at.is_finite() || at < 0.0 {
        return "?".to_string();
    }
    UtcTimestamp::from_unix_parts(at.floor() as i64, 0)
        .map_or_else(|| "?".to_string(), |ts| format!("{}Z", &ts.format_utc_seconds()[11..16]))
}

/// Format unix epoch seconds as `MM-DD HH:MMZ`, matching Gen3 `pk.clock_day_hm`.
pub fn clock_day_hm(at: f64) -> String {
    if !at.is_finite() || at < 0.0 {
        return "?".to_string();
    }
    UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map_or_else(
        || "?".to_string(),
        |ts| {
            let s = ts.format_utc_seconds();
            format!("{} {}Z", &s[5..10], &s[11..16])
        },
    )
}

pub fn format_span(secs: f64) -> String {
    if !secs.is_finite() {
        return "?".to_string();
    }
    let s = secs.max(0.0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m == 0 { format!("{h}h") } else { format!("{h}h{m}m") }
    } else {
        let d = s / 86_400;
        let h = (s % 86_400) / 3600;
        if h == 0 { format!("{d}d") } else { format!("{d}d{h}h") }
    }
}

/// Parse a numeric or ISO-8601 timestamp into unix epoch seconds.
pub fn parse_ts_epoch(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => UtcTimestamp::parse_iso_utc(s).map(UtcTimestamp::as_unix_f64),
        _ => None,
    }
}

/// Collapse internal whitespace and truncate to at most `max_chars` characters.
pub fn compact_text(text: &str, max_chars: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(max_chars).collect()
}

/// Acquire an exclusive lock on `<path>.lock` and atomically write JSON with mode 0600.
pub(crate) fn locked_write_json(path: &Path, doc: &Value, lock_wait: Duration) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    }
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let now = Instant::now();
    let deadline = now
        .checked_add(lock_wait)
        .or_else(|| now.checked_add(Duration::from_secs(86_400 * 365)))
        .unwrap_or(now);
    let _guard = LockGuard::exclusive_until(
        &PathBuf::from(lock_os),
        deadline,
        Duration::from_millis(10),
    )
    .map_err(|e| format!("lock {}: {e}", path.display()))?;
    let mut bytes = json::encode(doc).map_err(|e| format!("encode json: {e}"))?;
    bytes.push(b'\n');
    replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("atomic write {}: {e}", path.display()))
}

fn is_placeholder_owner(s: &str) -> bool {
    let t = s.trim();
    t.is_empty()
        || matches!(
            t.to_ascii_lowercase().as_str(),
            "unowned" | "none" | "null" | "unassigned" | "-" | "?"
        )
}

pub(crate) fn row_owner_str(s: &str) -> Option<String> {
    let t = s.trim();
    (!is_placeholder_owner(t)).then(|| t.to_string())
}

/// Canonical owner of a task row (matching `taskrows.owner_of`).
pub(crate) fn row_owner(row: &Value) -> Option<String> {
    row_owner_str(row.get("owner")?.as_str()?)
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn locked_write_json_does_not_panic_on_duration_max() {
        let dir = std::env::temp_dir().join(format!("g5-seat-lock-max-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let res = locked_write_json(&path, &json!({"ok": true}), Duration::MAX);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_ok(), "locked_write_json with Duration::MAX failed: {res:?}");
    }
}

