//! Land effect cell and refusal classifier (`land.run.effect_cell`, `land.run.effect_infra_retries`):
//! gen3 b5cd29299dbf + 21cbf372c949. An infra refusal (export check NO_VERDICT, rung admission, transport no-answer,
//! unreadable gate policy, gate not composed/run) leaves the binding retryable up to `land.run.effect_infra_retries`
//! (default 2, 0 off), then DECLINED; any test red or mix stays MERITS (terminal immediately).

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const KEY: &str = "land.run.effect_cell";
pub(super) const KEEP_KEY: &str = "land.run.effect_keep_days";
pub(super) const INFRA_KEY: &str = "land.run.effect_infra_retries";
const DOMAIN: &str = "fleet-land-effect/1";
const RUNG_REFUSED: &str = "[fab push-tests] REFUSED: ";
const EXPORT_NO_VERDICT: &str = "[fleet pre-push] REFUSED: the export check's graph half (the reach and import checks) gave no verdict on a node for ";
const EXPORT_NO_VERDICT_SHORT: &str = "[fleet pre-push] REFUSED: the export check's graph half gave no verdict on a node for ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RefusalKind {
    Merits,
    Precondition,
    Infra,
}

fn is_precondition(line: &str) -> bool {
    let Some(rest) = line.strip_prefix(RUNG_REFUSED) else { return false };
    let Some(tail) = rest.strip_prefix("declared gate ") else { return false };
    if tail.starts_with("checkout does not resolve") {
        return true;
    }
    if tail.starts_with("receipt:") || tail.starts_with("receipt UNKNOWN:") {
        return !tail.contains(" is red");
    }
    false
}

fn is_infra(line: &str) -> bool {
    if line.starts_with(EXPORT_NO_VERDICT) || line.starts_with(EXPORT_NO_VERDICT_SHORT) {
        return true;
    }
    let Some(rest) = line.strip_prefix(RUNG_REFUSED) else { return false };
    rest.starts_with("rung admission timed out")
        || rest.starts_with("rung admission could not acquire a usable lock")
        || rest.starts_with("the Fab test result is UNKNOWN after a transport no-answer")
        || rest.starts_with("GATE POLICY UNREADABLE: ")
        || rest.starts_with("GATE NOT COMPOSED: ")
        || rest.starts_with("GATE NOT RUN: ")
}

/// Classify a push refusal from its output lines (gen3 land/lander.py `refusal_kind`):
/// INFRA only when every REFUSED line is an export NO_VERDICT or rung INFRA_LINE; any red or mix stays MERITS.
pub(super) fn refusal_kind(lines: &[String]) -> RefusalKind {
    let refused: Vec<&str> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| l.starts_with(RUNG_REFUSED) || l.starts_with("[fleet pre-push] REFUSED:"))
        .collect();
    if refused.is_empty() {
        return RefusalKind::Merits;
    }
    if refused.iter().all(|l| is_precondition(l)) {
        return RefusalKind::Precondition;
    }
    if refused.iter().all(|l| is_infra(l)) {
        return RefusalKind::Infra;
    }
    RefusalKind::Merits
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    pub dest: String,
    pub target_ref: String,
    pub lane: String,
    pub old: String,
    pub new: String,
}

impl Binding {
    fn id(&self) -> String {
        sha256_hex(format!("{DOMAIN}\0{}\0{}\0{}", self.target_ref, self.lane, self.new).as_bytes())
    }

    fn to_json(&self) -> Value {
        json!({
            "dest": self.dest,
            "ref": self.target_ref,
            "lane": self.lane,
            "old": self.old,
            "new": self.new,
        })
    }
}

fn day_stamp(offset_days: i64) -> String {
    let now_s = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let secs = now_s.saturating_sub(offset_days.saturating_mul(86_400));
    UtcTimestamp::from_unix_parts(secs, 0)
        .map(|t| t.format_utc_date())
        .unwrap_or_else(|| "1970-01-01".into())
}

fn record_path(state_dir: &Path, day: &str, id: &str) -> PathBuf {
    state_dir.join("effects").join(day).join(format!("{id}.json"))
}

fn lookup(state_dir: &Path, keep_days: i64, binding: &Binding) -> Option<Value> {
    let id = binding.id();
    let want = binding.to_json();
    for d in 0..=keep_days.max(1) {
        let path = record_path(state_dir, &day_stamp(d), &id);
        // fail-open-allow: a missing day folder or unreadable effect receipt falls through to pushing normally
        let Ok(raw) = read_regular(&path) else { continue };
        let Ok(doc) = serde_json::from_slice::<Value>(&raw) else { continue };
        if doc.get("binding") == Some(&want) {
            return Some(doc);
        }
    }
    None
}

/// Check whether an existing effect record already DECLINED this exact binding (if so, return the receipt refusal text).
pub(super) fn declined_receipt(state_dir: &Path, keep_days: i64, binding: &Binding) -> Option<String> {
    let rec = lookup(state_dir, keep_days, binding)?;
    if rec.get("outcome").and_then(Value::as_str) != Some("DECLINED") {
        return None;
    }
    let why = rec.get("why").and_then(Value::as_str).unwrap_or("previous refusal");
    Some(format!(
        "REFUSED by receipt ({} over {}): {why}; the same binding is never pushed again",
        super::short(&binding.new),
        super::short(&binding.old),
    ))
}

/// Record a landed outcome (COMPLETED) for `binding`.
pub(super) fn record_completed(state_dir: &Path, binding: &Binding) {
    let day = day_stamp(0);
    let path = record_path(state_dir, &day, &binding.id());
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let doc = json!({
        "binding": binding.to_json(),
        "outcome": "COMPLETED",
        "infra_refusals": 0,
    });
    let bytes = fleetd_infra::pyjson::dumps_value(&doc, None, true);
    let _ = replace_atomic(&path, bytes.as_bytes(), ReplaceOptions { mode: 0o600 });
}

/// Record a push refusal for `binding`. Returns a suffix describing retryability or spent cap.
pub(super) fn record_refusal(
    state_dir: &Path,
    keep_days: i64,
    binding: &Binding,
    kind: RefusalKind,
    infra_retries: u32,
    why: &str,
) -> String {
    let prev = lookup(state_dir, keep_days, binding)
        .and_then(|r| r.get("infra_refusals").and_then(Value::as_u64))
        .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
    let (outcome, count, note) = match kind {
        RefusalKind::Merits => ("DECLINED", prev, String::new()),
        RefusalKind::Precondition => ("REFUSED", prev, "; precondition missing: the same binding goes again".into()),
        RefusalKind::Infra => {
            let next = prev.saturating_add(1);
            if next <= infra_retries {
                (
                    "REFUSED",
                    next,
                    format!("; infra gave no verdict ({next}/{infra_retries}), so the same binding goes again ({INFRA_KEY})"),
                )
            } else {
                (
                    "DECLINED",
                    next,
                    format!("; {INFRA_KEY} ({infra_retries}) is spent for this binding"),
                )
            }
        }
    };
    let day = day_stamp(0);
    let path = record_path(state_dir, &day, &binding.id());
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stored_why = format!("{why}{note}");
    let doc = json!({
        "binding": binding.to_json(),
        "outcome": outcome,
        "infra_refusals": count,
        "why": stored_why,
    });
    let bytes = fleetd_infra::pyjson::dumps_value(&doc, None, true);
    let _ = replace_atomic(&path, bytes.as_bytes(), ReplaceOptions { mode: 0o600 });
    note
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn declined_receipt_handles_non_ascii_crossing_byte_12() {
        let dir = std::env::temp_dir().join(format!("effectcell-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let binding = Binding {
            dest: "origin".into(),
            target_ref: "refs/heads/main".into(),
            lane: "lane/test".into(),
            old: "aaaaaaaaaaaé".into(),
            new: "bbbbbbbbbbbé".into(),
        };
        let _ = record_refusal(&dir, 7, &binding, RefusalKind::Merits, 2, "failed");
        let got = declined_receipt(&dir, 7, &binding).expect("merits refusal declines binding");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.contains("bbbbbbbbbbbé over aaaaaaaaaaaé"), "got {got}");
    }

    #[test]
    fn record_refusal_saturates_large_infra_refusals_instead_of_wrapping() {
        let dir = std::env::temp_dir().join(format!("effectcell-wrap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let binding = Binding {
            dest: "origin".into(),
            target_ref: "refs/heads/main".into(),
            lane: "lane/test".into(),
            old: "a".repeat(40),
            new: "b".repeat(40),
        };
        let path = record_path(&dir, &day_stamp(0), &binding.id());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let doc = json!({
            "binding": binding.to_json(),
            "outcome": "REFUSED",
            "infra_refusals": u64::from(u32::MAX) + 1,
            "why": "prior",
        });
        std::fs::write(&path, doc.to_string()).unwrap();
        let _ = record_refusal(&dir, 7, &binding, RefusalKind::Infra, 2, "timeout");
        let declined = declined_receipt(&dir, 7, &binding);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(declined.is_some(), "wrapping u64->u32 must not reset spent infra retries");
    }
}
