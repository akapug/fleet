
use crate::backing::read_cached_append_tail_bytes;
use crate::seat_card::{badge, badge_standing, read_file_bounded, read_json_doc, regular_file_present, str_opt};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const CARRY_WINDOW_S: f64 = 24.0 * 3600.0;
const CARRY_SCORES_TAIL_BYTES: usize = 4 << 20;

#[derive(Clone, Debug)]
struct CarryScore {
    scored_at: f64,
    status: String,
    reason: String,
    owner_kept: u64,
    owner_total: u64,
    owner_drop: bool,
    safety_bad: bool,
    /// The row holds both owner-word counts: without them 0/0 is no reading.
    counted: bool,
}

/// Shared read-only snapshot of `_global/.state/powercompact` and `scores.jsonl`, loaded ONCE per
/// `read_seats_with_walk` pass so 43+ agents never re-parse `optin-seats.json` or `scores.jsonl`.
#[derive(Clone, Debug, Default)]
pub(crate) struct CarrySnapshot {
    pub(crate) pc_dir: PathBuf,
    pub(crate) store_present: bool,
    /// The opt-in file's entries by current name, false/null kept (the one rule reads them); absent file: None.
    pub(crate) optin: Option<Result<BTreeMap<String, Value>, String>>,
    scores_by_seat: HashMap<String, CarryScore>,
    scores_by_session: HashMap<String, CarryScore>,
    pub(crate) now: f64,
}

impl CarrySnapshot {
    pub(crate) fn load(state_root: &Path, global_dir: &Path, max_bytes: usize, now: f64) -> Self {
        let pc_dir = global_dir.join(".state/powercompact");
        let store_present = fs::symlink_metadata(&pc_dir).is_ok_and(|m| m.is_dir());
        let optin_path = pc_dir.join("optin-seats.json");
        let optin = match read_file_bounded(&optin_path, max_bytes) {
            Ok(Some(bytes)) => Some(match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(_) | Value::Array(_)) => fleetd_seats::carryoptin::optin_entries(global_dir, &bytes)
                    .map_err(|e| format!("{}: {e}", optin_path.display())),
                Ok(_) => Err(format!("{} is not a JSON object or array", optin_path.display())),
                Err(e) => Err(format!("{} invalid JSON: {e}", optin_path.display())),
            }),
            Ok(None) => None,
            Err(why) => Some(Err(why)),
        };

        let mut scores_by_seat: HashMap<String, CarryScore> = HashMap::new();
        let mut scores_by_session: HashMap<String, CarryScore> = HashMap::new();
        let since = now - CARRY_WINDOW_S;
        let candidates = [
            state_root.join(".state/powercompact/scores.jsonl"),
            global_dir.join("fleetd-front/.state/powercompact/scores.jsonl"),
            pc_dir.join("scores.jsonl"),
        ];
        for path in candidates {
            let Ok((raw, start)) = read_cached_append_tail_bytes(&path, CARRY_SCORES_TAIL_BYTES) else { continue };
            let slice: &[u8] = if start > 0 {
                match raw.iter().position(|&b| b == b'\n') {
                    Some(nl) => &raw[nl + 1..],
                    None => &[],
                }
            } else {
                &raw
            };
            for line in slice.split(|&b| b == b'\n') {
                if line.is_empty() { continue; }
                let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else { continue };
                let Some(scored_at) = obj.get("scored_at").and_then(Value::as_f64).filter(|t| t.is_finite() && *t >= since) else { continue };
                let fid = obj.get("fidelity").and_then(Value::as_object);
                let owner_kept = fid.and_then(|f| f.get("owner_words_kept")).and_then(Value::as_u64).unwrap_or(0);
                let owner_total = fid.and_then(|f| f.get("owner_words_total")).and_then(Value::as_u64).unwrap_or(0);
                let safety = obj.get("safety").and_then(Value::as_object);
                let over_budget = safety.and_then(|s| s.get("over_budget")).and_then(Value::as_bool).unwrap_or(false);
                let witness_ok = safety.and_then(|s| s.get("witness_verified")).and_then(Value::as_bool).unwrap_or(true);
                let score = CarryScore {
                    scored_at,
                    status: obj.get("status").and_then(Value::as_str).unwrap_or("").to_owned(),
                    reason: obj.get("reason").and_then(Value::as_str).unwrap_or("").to_owned(),
                    owner_kept,
                    owner_total,
                    owner_drop: owner_kept < owner_total,
                    safety_bad: over_budget || !witness_ok,
                    counted: ["owner_words_kept", "owner_words_total"].iter().all(|k| fid.and_then(|f| f.get(*k)).is_some_and(Value::is_u64)),
                };
                if let Some(seat) = str_opt(&obj, "seat") {
                    if scores_by_seat.get(seat).is_none_or(|prev| score.scored_at > prev.scored_at) {
                        scores_by_seat.insert(seat.to_owned(), score.clone());
                    }
                }
                if let Some(sid) = str_opt(&obj, "session_id") {
                    if scores_by_session.get(sid).is_none_or(|prev| score.scored_at > prev.scored_at) {
                        scores_by_session.insert(sid.to_owned(), score);
                    }
                }
            }
            if !scores_by_seat.is_empty() || !scores_by_session.is_empty() {
                break;
            }
        }

        Self { pc_dir, store_present, optin, scores_by_seat, scores_by_session, now }
    }
}

/// The daily compaction check's record (fleetd-hooks powercompact/check.rs) as the Agents page shows it: its state, time,
/// line of counts and the agents that lost something. No record, or one that does not read, is unknown.
pub(crate) fn daily_check(state_root: &Path, max_bytes: usize) -> Value {
    match read_json_doc(&state_root.join(".state/powercompact/check.json"), max_bytes) {
        Ok(Some(doc)) => {
            let hurt: std::collections::BTreeSet<&str> = doc
                .get("findings")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|f| f["state"] == "bad" || f["tell"] == true)
                .filter_map(|f| f["seat"].as_str())
                .collect();
            json!({"state": doc.get("state"), "at": doc.get("at"), "late_after": doc.get("late_after"), "line": doc.get("line"), "agents": hurt})
        }
        Ok(None) => json!({"state": "unknown", "line": "it has not run yet"}),
        Err(why) => json!({"state": "unknown", "line": format!("its record does not read: {why}")}),
    }
}

fn badge_aged_status(color: &str, detail: impl Into<String>, status: impl Into<String>, age_s: Option<u64>) -> Value {
    match age_s {
        Some(a) => json!({"color": color, "detail": detail.into(), "status": status.into(), "age_s": a}),
        None => json!({"color": color, "detail": detail.into(), "status": status.into()}),
    }
}

fn badge_aged(color: &str, detail: impl Into<String>, age_s: Option<u64>) -> Value {
    match age_s {
        Some(a) => json!({"color": color, "detail": detail.into(), "age_s": a}),
        None => badge(color, detail),
    }
}

fn carry_safe_session(sid: &str) -> bool {
    (1..=128).contains(&sid.len())
        && sid != "."
        && sid != ".."
        && sid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn file_age_s(path: &Path, now: f64) -> Option<u64> {
    let mt = fs::symlink_metadata(path).ok()?.modified().ok()?;
    let at = mt.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
    (now.is_finite() && at.is_finite()).then(|| (now - at).max(0.0) as u64)
}

fn state_is_down_intent(state: &str) -> bool {
    ["asleep", "paused", "unattended", "parked", "saved only", "retired", "archived", "gone"]
        .iter()
        .any(|s| state.trim().eq_ignore_ascii_case(s))
}

/// Real Memory carry verdict:
/// - red: last compaction missed (or owner words dropped / unsafe), corrupt/symlinked carry file,
///   or a Claude harness seat not opted in to power-compaction;
/// - yellow (amber): degraded (one path only — hook delivered while carry plugin missed), or
///   opted in with no carry file written for this live session yet;
/// - green: last compaction delivered, or opted in with a live carry file for this session;
/// - unknown (faint): harness has no power-compaction mechanism, or powercompact store not read.
pub(crate) fn eval_carry(
    seat: &str,
    rec: &Map<String, Value>,
    state: &str,
    snap: &CarrySnapshot,
    max_bytes: usize,
) -> Value {
    let sid = str_opt(rec, "session").filter(|s| carry_safe_session(s));
    let optin_state = match &snap.optin {
        Some(Ok(map)) => Ok(Some(map)),
        Some(Err(why)) => Err(why.clone()),
        None => Ok(None),
    };
    if let Err(why) = optin_state {
        return badge("red", format!("memory carry opt-in unreadable: {why}"));
    }
    let optin_map = optin_state.unwrap_or(None);

    let mut plugin_miss: Option<(String, Option<u64>, Option<f64>)> = None;
    let mut carry_file_age: Option<u64> = None;
    let mut consumed_age: Option<u64> = None;
    if let Some(sid) = sid {
        let plugin_path = snap.pc_dir.join(format!("{sid}.carry.plugin.json"));
        match read_json_doc(&plugin_path, max_bytes) {
            Ok(Some(doc)) => {
                let miss = str_opt(&doc, "miss").unwrap_or("");
                let at_s = doc.get("at").and_then(Value::as_f64).map(|ms| if ms >= 1e12 { ms / 1000.0 } else { ms });
                let age = at_s.map(|t| (snap.now - t).max(0.0) as u64);
                let fresh = age.is_none_or(|a| (a as f64) <= CARRY_WINDOW_S);
                if fresh && !miss.is_empty() {
                    plugin_miss = Some((miss.chars().take(120).collect(), age, at_s));
                }
            }
            Ok(None) => {}
            Err(why) => return badge("red", format!("memory carry plugin unreadable: {why}")),
        }
        let full_path = snap.pc_dir.join(format!("{sid}.fallback.carry.full.txt"));
        match regular_file_present(&full_path) {
            Ok(true) => {
                if fs::symlink_metadata(&full_path).is_ok_and(|m| m.len() > 0) {
                    carry_file_age = file_age_s(&full_path, snap.now);
                }
            }
            Ok(false) => {}
            Err(why) => return badge("red", format!("memory carry file unreadable: {why}")),
        }
        let manifest_path = snap.pc_dir.join(format!("{sid}.manifest.json"));
        match read_json_doc(&manifest_path, max_bytes) {
            Ok(Some(_)) => {
                if carry_file_age.is_none() {
                    carry_file_age = file_age_s(&manifest_path, snap.now);
                }
            }
            Ok(None) => {}
            Err(why) => return badge("red", format!("memory carry manifest unreadable: {why}")),
        }
        let consumed_path = snap.pc_dir.join(format!("{sid}.consumed.json"));
        match read_json_doc(&consumed_path, max_bytes) {
            Ok(Some(doc)) => {
                if doc.get("seen").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
                    consumed_age = file_age_s(&consumed_path, snap.now);
                }
            }
            Ok(None) => {}
            Err(why) => return badge("red", format!("memory carry consumed unreadable: {why}")),
        }
    }

    let score = snap
        .scores_by_seat
        .get(seat)
        .or_else(|| sid.and_then(|s| snap.scores_by_session.get(s)));
    if let Some(sc) = score {
        let age = Some((snap.now - sc.scored_at).max(0.0) as u64);
        let status_ok = matches!(sc.status.as_str(), "ok" | "stale");
        if !status_ok || sc.owner_drop || sc.safety_bad {
            return badge_aged(
                "red",
                format!(
                    "last compaction missed: score {} ({}), owner words {}/{}",
                    if sc.status.is_empty() { "unknown" } else { &sc.status },
                    if sc.reason.is_empty() { "dropped" } else { &sc.reason },
                    sc.owner_kept,
                    sc.owner_total,
                ),
                age,
            );
        }
        if let Some((miss, _, miss_at)) = plugin_miss {
            if miss_at.is_none_or(|t| t + 60.0 >= sc.scored_at) {
                return badge_aged(
                    "yellow",
                    format!(
                        "one path only: hook delivered ({}/{} owner words), plugin missed ({miss})",
                        sc.owner_kept, sc.owner_total,
                    ),
                    age,
                );
            }
        }
        if !sc.counted {
            return badge_aged("unknown", "last compaction's score holds no count of the owner's messages", age);
        }
        return badge_aged_status(
            "green",
            format!(
                "last compaction delivered ({}, owner words {}/{})",
                sc.status, sc.owner_kept, sc.owner_total,
            ),
            format!("{} of {} kept", sc.owner_kept, sc.owner_total),
            age,
        );
    }

    if let Some((miss, age, _)) = plugin_miss {
        return badge_aged("yellow", format!("carry plugin missed ({miss})"), age);
    }

    // THE ONE RULE (fleetd_seats::carryoptin::power_compact): a Claude-harness seat carries by default; the opt-in
    // file's entry only overrides (false/null opts out; any other entry opts in; a non-Claude harness by entry only).
    let optin = optin_map.map(|map| (fleetd_seats::carryoptin::entry_for(map, seat), fleetd_seats::carryoptin::harness_of(rec)));
    if let Some((entry, harness)) = optin {
        // An explicit opt-out reads "opted out" (yellow), never red, whatever the seat's state.
        if fleetd_seats::carryoptin::entry_override(entry) == Some(false) {
            return badge_standing("opted out of memory carry (optin-seats.json)");
        }
        if fleetd_seats::carryoptin::power_compact(entry, harness.as_deref()) {
            if let Some(age) = carry_file_age {
                return badge_aged_status("green", "opted in; carry file ready for this session", "carry file ready", Some(age));
            }
            if let Some(age) = consumed_age {
                return badge_aged_status("green", "opted in; session carry consumed", "carry consumed", Some(age));
            }
            if state_is_down_intent(state) {
                return badge("unknown", "opted in; no active session carry file");
            }
            return badge_standing("opted in; no carry file written for this session yet");
        }
        return badge("unknown", "harness has no memory carry mechanism");
    }

    if let Some(age) = carry_file_age {
        return badge_aged_status("green", "carry file ready for this session", "carry file ready", Some(age));
    }
    if let Some(age) = consumed_age {
        return badge_aged_status("green", "session carry consumed", "carry consumed", Some(age));
    }

    match rec.get("carry") {
        Some(Value::Bool(true)) => return badge("green", "memory carry enabled"),
        Some(Value::Bool(false)) => return badge("red", "memory carry disabled"),
        Some(Value::Object(m)) if !m.is_empty() => return badge("green", "memory carry present"),
        Some(Value::String(s)) => {
            let low = s.trim().to_ascii_lowercase();
            if low.is_empty() || matches!(low.as_str(), "missing" | "missed" | "broken" | "error") {
                return badge("red", format!("memory carry {low}"));
            }
            if low == "degraded" {
                return badge("yellow", "memory carry degraded");
            }
            return badge("green", s.trim());
        }
        _ => {}
    }

    let default_carries = fleetd_seats::carryoptin::power_compact(None, fleetd_seats::carryoptin::harness_of(rec).as_deref());
    if snap.store_present {
        // No opt-in file written: the one rule still applies (a Claude-harness seat carries by default).
        if default_carries {
            if state_is_down_intent(state) {
                badge("unknown", "opted in; no active session carry file")
            } else {
                badge_standing("opted in; no carry file written for this session yet")
            }
        } else {
            badge("unknown", "harness has no memory carry mechanism")
        }
    } else if !default_carries && str_opt(rec, "harness").is_some() {
        badge("unknown", "harness has no memory carry mechanism")
    } else {
        badge("unknown", "not read: power-compact store absent")
    }
}

#[cfg(test)]
mod carry_default_teeth {
    use super::*;

    #[test]
    fn claude_seat_is_power_compact_by_default_console_badge() {
        let root = std::env::temp_dir().join(format!("g5-console-carry-default-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        fs::create_dir_all(global.join(".state/powercompact")).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        let optin = global.join(".state/powercompact/optin-seats.json");
        let rec = |harness: &str| json!({"harness": harness}).as_object().cloned().unwrap();
        let mut wrong = Vec::new();
        for (label, written) in [("file names others", true), ("file absent", false)] {
            if written { fs::write(&optin, json!({"quill-out": false, "someone-else": true}).to_string()).unwrap(); }
            else { let _ = fs::remove_file(&optin); }
            let snap = CarrySnapshot::load(&state_root, &global, 1 << 20, 1.8e9);
            let read = |seat: &str, harness: &str| {
                let b = eval_carry(seat, &rec(harness), "Working", &snap, 1 << 20);
                (b["color"].as_str().unwrap_or("").to_owned(), b["detail"].as_str().unwrap_or("").to_owned())
            };
            for (seat, harness) in [("quill-native", "claude-native"), ("quill-proxy", "claude-proxy")] {
                let (color, detail) = read(seat, harness);
                if color == "red" || detail.contains("not opted in") || detail.contains("opted out") {
                    wrong.push(format!("{label}: {seat} ({harness}) reads {color} {detail:?}, want power-compact by default"));
                }
            }
            if written {
                let (color, detail) = read("quill-out", "claude-native");
                if color != "yellow" || !detail.contains("opted out") {
                    wrong.push(format!("{label}: quill-out (false) reads {color} {detail:?}, want yellow \"opted out\""));
                }
            }
            let (color, detail) = read("quill-vendor", "vendor-cli");
            if color != "unknown" { wrong.push(format!("{label}: quill-vendor (vendor-cli) reads {color} {detail:?}, want unknown")); }
        }
        let _ = fs::remove_dir_all(&root);
        assert!(wrong.is_empty(), "a Claude seat needs no opt-in; only false opts out: {wrong:#?}");
    }

    #[test]
    fn case_insensitive_opt_out_applies_to_claude_seat_console_badge() {
        let root = std::env::temp_dir().join(format!("g5-console-carry-case-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state_root = global.join("fleetd-front");
        fs::create_dir_all(global.join(".state/powercompact")).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::write(global.join(".state/powercompact/optin-seats.json"), json!({"QUILL-CASE-OUT": false}).to_string()).unwrap();
        let snap = CarrySnapshot::load(&state_root, &global, 1 << 20, 1.8e9);
        let rec = json!({"harness": "claude-native"}).as_object().cloned().unwrap();
        let b = eval_carry("quill-case-out", &rec, "Working", &snap, 1 << 20);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(b["color"], "yellow", "case-insensitive false must opt out: {b}");
        assert!(b["detail"].as_str().unwrap_or("").contains("opted out"), "case-insensitive false must read opted out: {b}");
    }
}
