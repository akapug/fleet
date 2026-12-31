//! The Health page: live in-memory front gauges judged against configured `ConsoleSettings` bars.
//!
//! EVERY STATUS NAMES ITS REASONS: `reasons` says why the status is what it is. Degraded: each bar a gauge is over.
//! UNKNOWN: each unmeasured gauge, and why. `notes` lists every unmeasured gauge beside any status. A front record
//! failing to write (FrontHealth::faults, the heap census's file) is a degraded reason as an over-bar gauge is.

use crate::backing::{PageData, SourceReport};
use crate::cache::PageMetrics;
use crate::settings::{ConsoleSettings, PageBudgets};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::Path;

/// One call the front left unanswered: what it was (its op, or the phase a connection ended in before it named
/// one), when (unix ms), and why. The health page names each, so a reading explains itself.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UnansweredCall {
    pub ts_ms: u64,
    pub what: String,
    pub why: String,
}

/// Live in-memory gauge snapshot supplied by `fleetd-front`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FrontGaugesSnapshot {
    pub pid: u32,
    pub uptime_s: u64,
    pub total_calls: u64,
    pub refused_calls: u64,
    pub unanswered_calls: u64,
    pub hook_calls: u64,
    pub hook_samples_ms: Vec<f64>,
    /// Seconds since the newest hook sample, in the window or not; None when none since start.
    #[serde(default)]
    pub hook_newest_age_s: Option<f64>,
    /// The unanswered calls in the window, oldest first (at most the front's sample ring).
    #[serde(default)]
    pub unanswered: Vec<UnansweredCall>,
    /// Dials that closed before sending a byte: no request, so no call; shown, never judged.
    #[serde(default)]
    pub silent_dials: u64,
    /// Frames the wire refused (bad length prefix, not one object, pipelined): a refused connection whose bytes were
    /// never a call, so it is shown apart from an unanswered call and never judged as one.
    #[serde(default)]
    pub refused_frames: u64,
    /// The refused frames in the window, oldest first, each naming its peer and the wire's number.
    #[serde(default)]
    pub refused: Vec<UnansweredCall>,
    /// The calls in the window whose caller left before their answer, oldest first: shown apart, never judged.
    #[serde(default)]
    pub left: Vec<UnansweredCall>,
}

/// Trait implemented by `fleetd-front` to expose live in-memory gauges to `fleetd-console`.
pub trait FrontHealth: Send + Sync {
    fn snapshot(&self) -> FrontGaugesSnapshot;
    /// Snapshot filtered to a rolling `window_s` (`0.0` keeps all samples and unanswered events).
    fn snapshot_window(&self, _window_s: f64) -> FrontGaugesSnapshot { self.snapshot() }
    /// The front's own records that are failing to write now (the heap census's file), each one a reason the page is
    /// degraded until it writes again. A failed writer is never only a journal line.
    fn faults(&self) -> Vec<String> { Vec::new() }
}

/// The hook p95 is judged against its bar only once the window holds at least this many calls.
pub(crate) const HOOK_P95_MIN_SAMPLES: usize = 100;

/// Compute percentile `q` in `[0.0, 1.0]` over finite samples (in ms), rounded to 2 decimals.
pub fn percentile_ms(samples: &[f64], q: f64) -> Option<f64> {
    if !(0.0..=1.0).contains(&q) { return None; }
    let mut vals: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    if vals.is_empty() { return None; }
    vals.sort_by(|a, b| a.total_cmp(b));
    let idx = (((vals.len() as f64) * q).ceil() as usize).saturating_sub(1).min(vals.len() - 1);
    let v = vals[idx];
    let scaled = v * 100.0;
    Some(if scaled.is_finite() { scaled.round() / 100.0 } else { v })
}

/// Build `PageData` for `/health` from live in-memory front gauges + console `PageMetrics`.
pub fn read(gauges: Option<&dyn FrontHealth>, metrics: &PageMetrics, settings: &ConsoleSettings) -> PageData {
    read_at(gauges, metrics, settings, crate::cache::now_unix_s())
}

/// Deterministic timestamped variant of [`read`] using `now_s` for window expiry.
pub(crate) fn read_at(gauges: Option<&dyn FrontHealth>, metrics: &PageMetrics, settings: &ConsoleSettings, now_s: f64) -> PageData {
    let Some(source) = gauges else {
        return PageData::unknown(SourceReport::unknown("front in-memory gauges", Path::new("<in-memory>"), true, "front gauges are not bound to this console"));
    };
    let window_s = if settings.page_window_s.is_finite() { settings.page_window_s.max(0.0) } else { 0.0 };
    let snap = source.snapshot_window(window_s);
    let (hook_p50, hook_p95) = (percentile_ms(&snap.hook_samples_ms, 0.50), percentile_ms(&snap.hook_samples_ms, 0.95));
    let chat_win = metrics.warm_samples_at("chat", settings, now_s);
    let chat_samples = chat_win.warm_ms;
    let (chat_p50, chat_p95) = (percentile_ms(&chat_samples, 0.50), percentile_ms(&chat_samples, 0.95));
    let hook_bar_ms = settings.health_hook_p95_ms;
    let chat_bar_ms = PageBudgets::budget_f64(&settings.budgets.p95_ms, "chat").unwrap_or(hook_bar_ms);
    let unanswered_max = settings.health_unanswered_max;
    let (mut reasons, mut notes) = (Vec::new(), Vec::new());
    if !hook_bar_ms.is_finite() {
        reasons.push("console.health_hook_p95_ms is non-finite".to_string());
    }
    match hook_p95 {
        Some(p95) if hook_bar_ms.is_finite() && p95 > hook_bar_ms && snap.hook_samples_ms.len() >= HOOK_P95_MIN_SAMPLES => {
            reasons.push(format!("hook p95 {p95:.2} ms exceeds console.health_hook_p95_ms ({hook_bar_ms:.2} ms)"))
        }
        None => notes.push(no_sample("hook latency", window_s, snap.hook_newest_age_s, String::new())),
        _ => {}
    }
    if !chat_bar_ms.is_finite() {
        reasons.push("console.budgets.p95_ms for chat is non-finite".to_string());
    }
    match chat_p95 {
        Some(p95) if chat_bar_ms.is_finite() && p95 > chat_bar_ms => reasons.push(format!("chat page p95 {p95:.2} ms exceeds console.budgets.p95_ms ({chat_bar_ms:.2} ms)")),
        None => {
            let mut held = Vec::new();
            if chat_win.stale > 0 { held.push(format!("{} expired", chat_win.stale)); }
            if chat_win.warmup > 0 { held.push(format!("{} in start grace", chat_win.warmup)); }
            if chat_win.cold_fills > 0 { held.push(format!("{} cold-fill", chat_win.cold_fills)); }
            if let Some(cold) = chat_win.cold_ms { held.push(format!("cold {cold:.2} ms")); }
            let held = if held.is_empty() { String::new() } else { format!(" ({})", held.join(", ")) };
            notes.push(no_sample("chat page latency", window_s, chat_win.newest_age_s, held));
        }
        _ => {}
    }
    if snap.unanswered_calls > unanswered_max {
        let named: Vec<String> = snap.unanswered.iter().rev().take(UNANSWERED_NAMED).map(name_call).collect();
        let more = snap.unanswered.len().saturating_sub(UNANSWERED_NAMED);
        let tail = if more > 0 { format!("; {more} more") } else { String::new() };
        reasons.push(format!(
            "unanswered calls {} exceeds console.health_unanswered_max ({unanswered_max}): {}{tail}",
            snap.unanswered_calls,
            if named.is_empty() { "none named".to_string() } else { named.join("; ") }
        ));
    }
    reasons.extend(source.faults());
    let degraded = !reasons.is_empty();
    let measured = hook_p95.is_some() || chat_p95.is_some();
    let status = if degraded { "degraded" } else if measured { "ok" } else { "UNKNOWN" };
    if status == "UNKNOWN" {
        reasons = notes.iter().map(|m| format!("UNKNOWN: {m}")).collect();
    }
    let mut facts = Map::new();
    facts.insert("status".into(), json!(status));
    facts.insert("degraded".into(), json!(degraded));
    facts.insert("reasons".into(), json!(reasons));
    facts.insert("notes".into(), json!(notes));
    facts.insert("bars".into(), json!({"hook_p95_ms": hook_bar_ms, "chat_p95_ms": chat_bar_ms, "unanswered_max": unanswered_max}));
    facts.insert("gauges".into(), json!({
        "pid": snap.pid, "uptime_s": snap.uptime_s, "window_s": window_s,
        "total_calls": snap.total_calls, "refused_calls": snap.refused_calls, "unanswered_calls": snap.unanswered_calls,
        "unanswered": snap.unanswered, "silent_dials": snap.silent_dials,
        "refused_frames": snap.refused_frames, "refused": snap.refused, "left": snap.left,
        "hook_calls": snap.hook_calls, "hook_samples": snap.hook_samples_ms.len(), "hook_p50_ms": hook_p50, "hook_p95_ms": hook_p95,
        "hook_newest_age_s": snap.hook_newest_age_s.map(round_s),
        "chat_page_samples": chat_samples.len(), "chat_page_p50_ms": chat_p50, "chat_page_p95_ms": chat_p95,
        "chat_page_newest_age_s": chat_win.newest_age_s.map(round_s),
        "chat_page_cold_ms": chat_win.cold_ms, "chat_page_warmup_samples": chat_win.warmup, "chat_page_stale_samples": chat_win.stale,
    }));
    facts.insert("console".into(), json!({"draws": metrics.total_draws(), "median_build_ms": metrics.median_ms(), "bind": settings.bind_host, "port": settings.port, "listener_refusals": metrics.listener_refusals()}));
    PageData { state: status.into(), sources: vec![SourceReport::ready("front in-memory gauges", Path::new("<in-memory>"), true, 0)], facts }
}

/// Put one line among the reasons and turn the page to "degraded" (the UNKNOWN clears the reasons first).
fn add_reason_and_degrade(data: &mut PageData, line: String) {
    let mut reasons = data.facts.get("reasons").and_then(Value::as_array).cloned().unwrap_or_default();
    if data.state == "UNKNOWN" {
        reasons.clear();
    }
    reasons.push(Value::String(line));
    data.facts.insert("reasons".into(), Value::Array(reasons));
    data.facts.insert("degraded".into(), json!(true));
    data.facts.insert("status".into(), json!("degraded"));
    data.state = "degraded".into();
}

/// Put one line among the notes, beside any status.
fn add_note(data: &mut PageData, line: String) {
    let mut notes = data.facts.get("notes").and_then(Value::as_array).cloned().unwrap_or_default();
    notes.push(Value::String(line));
    data.facts.insert("notes".into(), Value::Array(notes));
}

/// Attach the old-Orca-daemon seat sensor report (`fleetd_seats::versionlag::read_old_daemon_seats`)
/// onto a `/health` [`PageData`]. Overdue seats (>= `seats.version_lag_days`, default 7 days) degrade Health
/// with an explicit reason; younger mixed seats appear as a note; 0 seats keeps Health clean.
pub fn attach_old_orca_daemons(data: &mut PageData, report: Value) {
    let status = report.get("status").and_then(Value::as_str).unwrap_or("ok").to_owned();
    let count = report.get("count").and_then(Value::as_u64).unwrap_or(0);
    let overdue_count = report.get("overdue_count").and_then(Value::as_u64).unwrap_or(0);
    let drifted_count = report.get("drifted_count").and_then(Value::as_u64).unwrap_or(0);
    let line = report
        .get("line")
        .and_then(Value::as_str)
        .unwrap_or("0 seats on an old Orca daemon")
        .to_owned();
    data.facts.insert("old_orca_daemons".into(), report);
    if overdue_count > 0 || drifted_count > 0 {
        add_reason_and_degrade(data, line);
    } else if count > 0 || status == "unread" {
        add_note(data, line);
    }
}

pub fn read_chat_key_audit(state_root: &Path, now_s: f64) -> Value {
    let path = state_root.join(fleetd_chat::keyaudit::STATE_REL);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let has_keys = match std::fs::read_dir(state_root.join("chat-post-keys")) {
                Ok(rd) => rd
                    .flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "json")),
                Err(de) if de.kind() == std::io::ErrorKind::NotFound => false,
                Err(de) => {
                    return json!({
                        "status": "unread",
                        "line": format!("daily keyed-post audit did not read chat-post-keys: {de}"),
                    });
                }
            };
            if has_keys {
                return json!({
                    "status": "pending",
                    "line": "daily keyed-post audit has not run yet",
                });
            }
            return json!({
                "status": "none_yet",
                "line": "no daily keyed-post audit yet (no keyed posts recorded)",
            });
        }
        Err(e) => {
            return json!({
                "status": "unread",
                "line": format!("daily keyed-post audit did not read: {e}"),
            });
        }
    };
    let doc: fleetd_chat::keyaudit::KeyAuditReport = match serde_json::from_slice(&bytes) {
        Ok(d) => d,
        Err(e) => {
            return json!({
                "status": "unread",
                "line": format!("daily keyed-post audit malformed: {e}"),
            });
        }
    };
    let age_s = (now_s - doc.at).max(0.0);
    let stale = age_s > fleetd_chat::keyaudit::STALE_AFTER_S;
    let status = if doc.missing_recent > 0 || doc.unreadable > 0 {
        "degraded"
    } else if stale {
        "stale"
    } else {
        "ok"
    };
    json!({
        "status": status,
        "at": doc.at,
        "window_s": doc.window_s,
        "age_s": round_s(age_s),
        "stale": stale,
        "checked_total": doc.checked_total,
        "checked_recent": doc.checked_recent,
        "uncommitted": doc.uncommitted,
        "unreadable": doc.unreadable,
        "missing_recent": doc.missing_recent,
        "missing_older": doc.missing_older,
        "missing_total": doc.missing_total,
        "missing_samples": doc.missing_samples,
        "line": doc.line,
    })
}

/// Attach the daily keyed-post durability audit onto a `/health` [`PageData`]. Any missing new
/// keyed post (`missing_recent > 0`) or unreadable key file degrades Health with an explicit
/// reason; stale/unread/pending states appear as notes; 0 new missing keeps Health clean.
pub fn attach_chat_key_audit(data: &mut PageData, report: Value) {
    let status = report.get("status").and_then(Value::as_str).unwrap_or("unread").to_owned();
    let line = report
        .get("line")
        .and_then(Value::as_str)
        .unwrap_or("daily keyed-post audit did not read")
        .to_owned();
    data.facts.insert("chat_key_audit".into(), report);
    if status == "degraded" {
        add_reason_and_degrade(data, line);
    } else if matches!(status.as_str(), "unread" | "stale" | "pending") {
        add_note(data, line);
    }
}


fn round_s(s: f64) -> f64 { (s * 10.0).round() / 10.0 }

/// The note for a gauge with no sample in its window: the window and the newest sample's age, never its number.
fn no_sample(gauge: &str, window_s: f64, newest_age_s: Option<f64>, held: String) -> String {
    let Some(age) = newest_age_s else { return format!("{gauge}: nothing yet{held}") };
    let span = if window_s > 0.0 { format!("in the last {window_s:.0} s") } else { "since start".to_string() };
    format!("{gauge} has no sample {span}: newest {age:.0} s ago{held}")
}

/// How many unanswered calls a degraded reason names, newest first.
const UNANSWERED_NAMED: usize = 5;

/// `what at HH:MM:SSZ (why)` for one unanswered call.
pub(crate) fn name_call(c: &UnansweredCall) -> String {
    format!("{} at {} ({})", c.what, utc_clock(c.ts_ms), c.why)
}

/// A unix-ms instant as its UTC time of day, `HH:MM:SSZ`.
fn utc_clock(ts_ms: u64) -> String {
    let s = (ts_ms / 1000) % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, (s / 60) % 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: lost-data: /health must show 0 for clean daily keyed-post audits and degrade loudly when any new keyed post is lost
    #[test]
    fn chat_key_audit_reads_zero_for_new_and_degrades_on_missing_new() {
        let dir = std::env::temp_dir().join(format!("fleetd-console-keyaudit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_798_156_800.0;

        // Fresh home with no keys and no audit file -> none_yet, does not degrade Health.
        let fresh = read_chat_key_audit(&dir, now);
        assert_eq!(fresh["status"], "none_yet", "{fresh}");
        let mut page = read_at(Some(&ok_gauges()), &PageMetrics::new(16), &ConsoleSettings::default(), now);
        attach_chat_key_audit(&mut page, fresh);
        assert_eq!(page.state, "ok");

        let audit_path = dir.join(fleetd_chat::keyaudit::STATE_REL);
        std::fs::create_dir_all(audit_path.parent().unwrap()).unwrap();
        let ok_doc = fleetd_chat::keyaudit::KeyAuditReport {
            at: now - 600.0,
            window_s: fleetd_chat::keyaudit::DEFAULT_WINDOW_S,
            checked_total: 100,
            checked_recent: 25,
            uncommitted: 2,
            unreadable: 0,
            missing_recent: 0,
            missing_older: 1,
            missing_total: 1,
            missing_samples: vec![fleetd_chat::keyaudit::MissingKeySample {
                id: "c7b5066f0a7d".into(),
                room: "ops".into(),
                ts: "2026-12-23T19:11:01Z".into(),
                recent: false,
            }],
            known_missing_ids: vec!["c7b5066f0a7d".into()],
            line: "0 new keyed posts missing (25 new, 100 total checked; 1 historical)".into(),
        };
        std::fs::write(&audit_path, serde_json::to_vec(&ok_doc).unwrap()).unwrap();
        let clean = read_chat_key_audit(&dir, now);
        assert_eq!(clean["status"], "ok", "{clean}");
        assert_eq!(clean["missing_recent"], 0);
        let mut page_ok = read_at(Some(&ok_gauges()), &PageMetrics::new(16), &ConsoleSettings::default(), now);
        attach_chat_key_audit(&mut page_ok, clean);
        assert_eq!(page_ok.state, "ok");
        let html_ok = crate::health_page::draw(&page_ok, &Map::new());
        assert!(!html_ok.contains("Chat posts missing"), "a clean audit draws no tile: {html_ok}");

        // Saved audit reading with 1 new missing -> degrades Health and surfaces reason.
        let mut bad_doc = ok_doc;
        bad_doc.missing_recent = 1;
        bad_doc.missing_total = 2;
        bad_doc.line = "1 new keyed post missing (25 new, 100 total checked; 1 historical): aa0000000099".into();
        std::fs::write(&audit_path, serde_json::to_vec(&bad_doc).unwrap()).unwrap();
        let bad = read_chat_key_audit(&dir, now);
        assert_eq!(bad["status"], "degraded", "{bad}");
        let mut page_bad = read_at(Some(&ok_gauges()), &PageMetrics::new(16), &ConsoleSettings::default(), now);
        attach_chat_key_audit(&mut page_bad, bad);
        assert_eq!(page_bad.state, "degraded");
        assert!(page_bad.facts["reasons"].to_string().contains("1 new keyed post missing"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: secret: /health data for a visitor without a session must carry counts alone, with zero missing row IDs and zero room/DM names
    #[test]
    fn unsigned_health_hides_missing_row_ids_and_dm_room_names_keeping_counts() {
        let dir = std::env::temp_dir().join(format!("fleetd-console-keyaudit-unsigned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let audit_path = dir.join(fleetd_chat::keyaudit::STATE_REL);
        std::fs::create_dir_all(audit_path.parent().unwrap()).unwrap();
        let now = 1_798_156_800.0;
        let doc = json!({
            "at": now - 600.0,
            "window_s": fleetd_chat::keyaudit::DEFAULT_WINDOW_S,
            "checked_total": 100,
            "checked_recent": 25,
            "uncommitted": 2,
            "unreadable": 0,
            "missing_recent": 1,
            "missing_older": 1,
            "missing_total": 2,
            "missing_samples": [
                {"id": "aa0000000099", "room": "dm-seat-alpha", "ts": "2026-12-24T22:00:00Z", "recent": true},
                {"id": "c7b5066f0a7d", "room": "ops", "ts": "2026-12-22T12:00:00Z", "recent": false}
            ],
            "line": "1 new keyed post missing (25 new, 100 total checked; 1 historical): aa0000000099"
        });
        std::fs::write(&audit_path, serde_json::to_vec(&doc).unwrap()).unwrap();

        let report = read_chat_key_audit(&dir, now);
        let mut signed = read_at(Some(&ok_gauges()), &PageMetrics::new(16), &ConsoleSettings::default(), now);
        attach_chat_key_audit(&mut signed, report);
        assert_eq!(signed.state, "degraded");
        assert_eq!(signed.facts["chat_key_audit"]["missing_samples"][0]["id"], "aa0000000099");
        assert_eq!(signed.facts["chat_key_audit"]["missing_samples"][0]["room"], "dm-seat-alpha");

        // Unsigned visitor path (`signed::hide`): counts stay, missing row IDs and room/DM names are stripped.
        let mut unsigned = signed.clone();
        crate::signed::hide(&mut unsigned);
        let ka = unsigned.facts["chat_key_audit"].as_object().expect("counts stay for tile");
        assert_eq!(ka.get("status"), Some(&json!("degraded")));
        assert_eq!(ka.get("missing_recent"), Some(&json!(1)));
        assert_eq!(ka.get("missing_older"), Some(&json!(1)));
        assert_eq!(ka.get("missing_total"), Some(&json!(2)));
        assert_eq!(ka.get("checked_recent"), Some(&json!(25)));
        assert_eq!(ka.get("checked_total"), Some(&json!(100)));
        assert!(ka.get("missing_samples").is_none(), "unsigned /health data must not carry missing_samples: {ka:?}");
        assert!(ka.get("line").is_none(), "unsigned /health data must not carry line with row IDs: {ka:?}");
        let dumped = serde_json::to_string(&unsigned.facts).unwrap();
        for secret in ["aa0000000099", "c7b5066f0a7d", "dm-seat-alpha", "\"ops\""] {
            assert!(!dumped.contains(secret), "unsigned /health facts leaked {secret}: {dumped}");
        }

        // Tile HTML still renders the count cleanly from the redacted data.
        let html = crate::health_page::draw(&unsigned, &Map::new());
        assert!(html.contains("<span class=\"big\">1</span>"), "{html}");
        assert!(!html.contains("aa0000000099") && !html.contains("dm-seat-alpha"), "{html}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FixedHealth(FrontGaugesSnapshot);
    impl FrontHealth for FixedHealth {
        fn snapshot(&self) -> FrontGaugesSnapshot {
            self.0.clone()
        }
    }

    fn ok_gauges() -> FixedHealth {
        FixedHealth(FrontGaugesSnapshot {
            pid: 1,
            uptime_s: 3600,
            total_calls: 100,
            refused_calls: 0,
            unanswered_calls: 0,
            hook_calls: 5,
            hook_samples_ms: vec![10.0, 20.0],
            ..Default::default()
        })
    }

    #[test]
    fn read_at_expires_stale_warm_chat_samples_and_honors_window_zero() {
        let metrics = PageMetrics::new(32);
        let started = metrics.started_at_s();
        let mut settings = ConsoleSettings {
            page_start_grace_s: 60.0,
            page_window_s: 1800.0,
            ..Default::default()
        };
        let g = ok_gauges();

        // Cold draw (843.8 ms) + warm draw past start grace (843.8 ms at +100 s).
        metrics.note_page_wall_at("chat", 843.8, Some(0.0), false, started, false);
        metrics.note_page_wall_at("chat", 843.8, Some(0.0), false, started + 100.0, false);

        // Inside 1800 s window -> degraded on the warm 843.8 ms sample.
        let inside = read_at(Some(&g), &metrics, &settings, started + 200.0);
        assert_eq!(inside.state, "degraded");
        assert_eq!(inside.facts["gauges"]["chat_page_samples"], 1);
        assert_eq!(inside.facts["gauges"]["chat_page_p95_ms"], 843.8);
        assert_eq!(inside.facts["gauges"]["chat_page_cold_ms"], 843.8);

        // Past 1800 s window -> warm sample expires to stale; the hook samples decide (ok), the chat gauge is a note.
        let expired = read_at(Some(&g), &metrics, &settings, started + 1901.0);
        assert_eq!(expired.state, "ok");
        assert_eq!(expired.facts["degraded"], false);
        assert_eq!(expired.facts["reasons"], json!([]));
        assert_eq!(expired.facts["notes"], json!(["chat page latency has no sample in the last 1800 s: newest 1801 s ago (1 expired, cold 843.80 ms)"]));
        assert_eq!(expired.facts["gauges"]["chat_page_samples"], 0);
        assert_eq!(expired.facts["gauges"]["chat_page_stale_samples"], 1);
        assert_eq!(expired.facts["gauges"]["chat_page_newest_age_s"], json!(1801.0));
        assert!(expired.facts["gauges"]["chat_page_p95_ms"].is_null());

        // window_s = 0 keeps every warm draw (still excludes cold_ms).
        settings.page_window_s = 0.0;
        let unbounded = read_at(Some(&g), &metrics, &settings, started + 9999.0);
        assert_eq!(unbounded.state, "degraded");
        assert_eq!(unbounded.facts["gauges"]["chat_page_samples"], 1);
    }

    #[test]
    fn listener_queue_refusals_show_on_the_health_page() {
        let metrics = PageMetrics::new(32);
        metrics.note_listener_refusal();
        metrics.note_listener_refusal();
        let settings = ConsoleSettings::default();
        let g = ok_gauges();
        let page = read_at(Some(&g), &metrics, &settings, metrics.started_at_s() + 1.0);
        assert_eq!(page.facts["console"]["listener_refusals"], json!(2), "{:?}", page.facts);
        assert!(crate::health_page::draw(&page, &serde_json::from_value(json!({"tab": "speed"})).unwrap()).contains("Listener refusals"), "the count must be drawn, not only in facts");
    }

    /// danger: false-green: a gauge never sampled is not "not known"; one that had a sample and lost it still is.
    #[test]
    fn a_new_front_lists_no_unsampled_gauge_as_not_known() {
        let metrics = PageMetrics::new(32);
        let mut g = ok_gauges();
        (g.0.hook_samples_ms, g.0.total_calls, g.0.hook_calls) = (Vec::new(), 0, 0);
        let mut page = read_at(Some(&g), &metrics, &ConsoleSettings::default(), metrics.started_at_s() + 1.0);
        assert_eq!(page.facts["status"], "UNKNOWN", "{:?}", page.facts);
        // The one line left is the readiness check, which this bare page has not bound.
        assert_eq!(crate::health_page::counts(&page), (0, 1), "{:?}", page.facts);
        assert!(crate::health_page::draw(&page, &Map::new()).contains("none yet</span></small>"));
        // Hooks were called and none was timed: a missing reading, still told.
        let mut deaf = page.clone();
        deaf.facts.insert("gauges".into(), json!({"hook_calls": 3}));
        assert_eq!(crate::health_page::counts(&deaf), (0, 2));
        page.facts.insert("reasons".into(), json!(["hook latency has no sample in the last 1800 s: newest 1801 s ago"]));
        assert_eq!(crate::health_page::counts(&page), (0, 2));
        assert!(!crate::health_page::draw(&page, &Map::new()).contains("none yet</span></small>"));
    }

    #[test]
    fn a_hook_gauge_with_no_sample_names_the_window_and_whether_anything_is_held() {
        let metrics = PageMetrics::new(32);
        let started = metrics.started_at_s();
        let settings = ConsoleSettings { page_window_s: 1800.0, ..Default::default() };
        let mut g = ok_gauges();
        g.0.hook_samples_ms.clear();
        let page = read_at(Some(&g), &metrics, &settings, started + 100.0);
        assert_eq!(
            page.facts["notes"],
            json!([
                "hook latency: nothing yet",
                "chat page latency: nothing yet",
            ]),
            "{:?}",
            page.facts
        );
        assert!(page.facts["gauges"]["hook_newest_age_s"].is_null(), "{:?}", page.facts);
    }

    #[test]
    fn a_hook_p95_over_its_bar_is_a_reason_only_with_enough_calls_behind_it() {
        let metrics = PageMetrics::new(32);
        let started = metrics.started_at_s();
        let settings = ConsoleSettings::default(); // health_hook_p95_ms = 100.0

        // 20 calls whose p95 is 200 ms: under the 100-sample minimum, no reason (healthy).
        let mut few = vec![10.0; 18];
        few.extend([200.0; 2]);
        let g_few = FixedHealth(FrontGaugesSnapshot {
            hook_calls: 20, hook_samples_ms: few, ..Default::default()
        });
        let page_few = read_at(Some(&g_few), &metrics, &settings, started + 100.0);
        assert_eq!(page_few.facts["gauges"]["hook_p95_ms"], json!(200.0), "{:?}", page_few.facts);
        assert_eq!(page_few.facts["reasons"], json!([]), "20 calls with a 200 ms p95 give no reason: {:?}", page_few.facts);
        assert_eq!(page_few.state, "ok", "{:?}", page_few.facts);

        // 200 calls with the same 200 ms p95: over the minimum, the reason of today.
        let mut many = vec![10.0; 189];
        many.extend([200.0; 11]);
        let g_many = FixedHealth(FrontGaugesSnapshot {
            hook_calls: 200, hook_samples_ms: many, ..Default::default()
        });
        let page_many = read_at(Some(&g_many), &metrics, &settings, started + 100.0);
        assert_eq!(page_many.facts["gauges"]["hook_p95_ms"], json!(200.0), "{:?}", page_many.facts);
        assert_eq!(
            page_many.facts["reasons"],
            json!(["hook p95 200.00 ms exceeds console.health_hook_p95_ms (100.00 ms)"]),
            "200 calls with a 200 ms p95 give the reason: {:?}",
            page_many.facts
        );
        assert_eq!(page_many.state, "degraded", "{:?}", page_many.facts);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    struct FixedHealth(FrontGaugesSnapshot);

    impl FrontHealth for FixedHealth {
        fn snapshot(&self) -> FrontGaugesSnapshot {
            self.0.clone()
        }
    }

    #[test]
    fn draw_does_not_panic_when_gauges_or_bars_are_missing() {
        let missing_both = PageData {
            state: "UNKNOWN".into(),
            sources: Vec::new(),
            facts: Map::new(),
        };
        let html = crate::health_page::draw(&missing_both, &Map::new());
        assert!(html.contains(r#"class="pill warn""#), "expected warn pill: {html}");
        assert!(html.contains("Health"), "expected heading: {html}");

        let mut partial_facts = Map::new();
        partial_facts.insert("status".into(), json!("degraded"));
        partial_facts.insert("gauges".into(), json!({"total_calls": 42}));
        let missing_bars = PageData {
            state: "degraded".into(),
            sources: Vec::new(),
            facts: partial_facts,
        };
        let html_partial = crate::health_page::draw(&missing_bars, &Map::new());
        assert!(
            html_partial.contains(r#"class="pill bad""#),
            "expected bad pill: {html_partial}"
        );
        assert!(
            html_partial.contains("42"),
            "expected the calls in partial draw: {html_partial}"
        );
    }

    #[test]
    fn percentile_ms_rejects_invalid_q_and_avoids_f64_overflow() {
        assert_eq!(percentile_ms(&[10.0, 20.0], f64::NAN), None);
        assert_eq!(percentile_ms(&[10.0, 20.0], f64::INFINITY), None);
        assert_eq!(percentile_ms(&[10.0, 20.0], f64::NEG_INFINITY), None);
        assert_eq!(percentile_ms(&[10.0, 20.0], -0.1), None);
        assert_eq!(percentile_ms(&[10.0, 20.0], 1.1), None);

        let huge = percentile_ms(&[1e307], 0.95).expect("finite huge sample must produce Some");
        assert!(
            huge.is_finite(),
            "huge finite sample must not overflow to inf: {huge}"
        );
        assert_eq!(huge, 1e307);

        assert_eq!(percentile_ms(&[1.234, 5.678], 0.50), Some(1.23));
        assert_eq!(percentile_ms(&[1.234, 5.678], 0.95), Some(5.68));
    }

    #[test]
    fn read_at_fails_closed_on_non_finite_bars_and_clamps_infinite_window() {
        let metrics = PageMetrics::new(32);
        let started = metrics.started_at_s();
        let gauges = FixedHealth(FrontGaugesSnapshot {
            pid: 7,
            uptime_s: 60,
            total_calls: 10,
            hook_calls: 2,
            hook_samples_ms: vec![99_999.0],
            ..Default::default()
        });

        let settings_nan_hook = ConsoleSettings {
            page_window_s: f64::INFINITY,
            health_hook_p95_ms: f64::NAN,
            ..Default::default()
        };
        let page = read_at(Some(&gauges), &metrics, &settings_nan_hook, started + 100.0);
        assert_eq!(
            page.state, "degraded",
            "NaN hook bar must fail closed, not ok: {:?}",
            page.facts
        );
        assert_eq!(page.facts["degraded"], true);
        assert_eq!(page.facts["gauges"]["window_s"], json!(0.0));

        let mut settings_nan_chat = ConsoleSettings {
            page_start_grace_s: 10.0,
            page_window_s: 600.0,
            health_hook_p95_ms: 500_000.0,
            ..Default::default()
        };
        settings_nan_chat.budgets.p95_ms.insert("chat".into(), f64::NAN);
        metrics.note_page_wall_at("chat", 50_000.0, Some(0.0), false, started, false);
        metrics.note_page_wall_at("chat", 50_000.0, Some(0.0), false, started + 20.0, false);
        let chat_page = read_at(Some(&gauges), &metrics, &settings_nan_chat, started + 30.0);
        assert_eq!(
            chat_page.state, "degraded",
            "NaN chat p95 bar must fail closed: {:?}",
            chat_page.facts
        );
        assert_eq!(chat_page.facts["degraded"], true);
    }
}
