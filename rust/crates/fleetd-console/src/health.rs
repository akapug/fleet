//! The Health page: live in-memory front gauges judged against configured `ConsoleSettings` bars.
//!
//! EVERY STATUS NAMES ITS REASONS: `reasons` says why the status is what it is. Degraded: each bar a gauge is over.
//! UNKNOWN: each unmeasured gauge, and why. `notes` lists every unmeasured gauge beside any status. A front record
//! failing to write (FrontHealth::faults, the heap census's file) is a degraded reason as an over-bar gauge is.

use crate::backing::{PageData, SourceReport};
use crate::cache::PageMetrics;
use crate::render::esc;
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
        Some(p95) if hook_bar_ms.is_finite() && p95 > hook_bar_ms => reasons.push(format!("hook p95 {p95:.2} ms exceeds console.health_hook_p95_ms ({hook_bar_ms:.2} ms)")),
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
        "refused_frames": snap.refused_frames, "refused": snap.refused,
        "hook_calls": snap.hook_calls, "hook_samples": snap.hook_samples_ms.len(), "hook_p50_ms": hook_p50, "hook_p95_ms": hook_p95,
        "hook_newest_age_s": snap.hook_newest_age_s.map(round_s),
        "chat_page_samples": chat_samples.len(), "chat_page_p50_ms": chat_p50, "chat_page_p95_ms": chat_p95,
        "chat_page_newest_age_s": chat_win.newest_age_s.map(round_s),
        "chat_page_cold_ms": chat_win.cold_ms, "chat_page_warmup_samples": chat_win.warmup, "chat_page_stale_samples": chat_win.stale,
    }));
    facts.insert("console".into(), json!({"draws": metrics.total_draws(), "median_build_ms": metrics.median_ms(), "bind": settings.bind_host, "port": settings.port, "listener_refusals": metrics.listener_refusals()}));
    PageData { state: status.into(), sources: vec![SourceReport::ready("front in-memory gauges", Path::new("<in-memory>"), true, 0)], facts }
}

/// Attach the old-Orca-daemon seat sensor report (`fleetd_seats::versionlag::read_old_daemon_seats`)
/// onto a `/health` [`PageData`]. Overdue seats (>= `seats.version_lag_days`, default 1 day) degrade Health
/// with an explicit reason; younger mixed seats appear as a note; 0 seats keeps Health clean.
pub fn attach_old_orca_daemons(data: &mut PageData, report: Value) {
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
        let mut reasons = data
            .facts
            .get("reasons")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if data.state == "UNKNOWN" {
            reasons.clear();
        }
        reasons.push(Value::String(line));
        data.facts.insert("reasons".into(), Value::Array(reasons));
        data.facts.insert("degraded".into(), json!(true));
        data.facts.insert("status".into(), json!("degraded"));
        data.state = "degraded".into();
    } else if count > 0 {
        let mut notes = data
            .facts
            .get("notes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        notes.push(Value::String(line));
        data.facts.insert("notes".into(), Value::Array(notes));
    }
}


fn round_s(s: f64) -> f64 { (s * 10.0).round() / 10.0 }

/// The note for a gauge with no sample in its window: the window and the newest sample's age, never its number.
fn no_sample(gauge: &str, window_s: f64, newest_age_s: Option<f64>, held: String) -> String {
    let span = if window_s > 0.0 { format!("in the last {window_s:.0} s (console.page_window_s)") } else { "since start".to_string() };
    let newest = newest_age_s.map_or_else(|| "none since start".to_string(), |age| format!("newest {age:.0} s ago"));
    format!("{gauge} has no sample {span}: {newest}{held}")
}

/// How many unanswered calls a degraded reason names, newest first.
const UNANSWERED_NAMED: usize = 5;

/// `what at HH:MM:SSZ (why)` for one unanswered call.
fn name_call(c: &UnansweredCall) -> String {
    format!("{} at {} ({})", c.what, utc_clock(c.ts_ms), c.why)
}

/// A unix-ms instant as its UTC time of day, `HH:MM:SSZ`.
fn utc_clock(ts_ms: u64) -> String {
    let s = (ts_ms / 1000) % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, (s / 60) % 60, s % 60)
}

fn fmt_ms(v: &Value) -> String { v.as_f64().map_or_else(|| "none".into(), |ms| format!("{ms:.2} ms")) }

/// Render `/health` HTML from the `PageData` produced by [`read`], including operational
/// Readiness, Orca version, Notary, and Claims moved here from `/seats`.
pub fn draw(data: &PageData) -> String {
    let ops_html = data
        .facts
        .get("ops")
        .and_then(Value::as_object)
        .map(crate::pages_people_trace::draw_health_ops)
        .unwrap_or_default();
    let old_orca_html = match data.facts.get("old_orca_daemons").filter(|v| v.is_object()) {
        Some(old) => {
            let st = old.get("status").and_then(Value::as_str).unwrap_or("ok");
            let (ocls, oword) = match st {
                "overdue" => ("bad", "OVERDUE"),
                "drifted" => ("bad", "STUCK"),
                "stale" => ("warn", "MIXED"),
                _ => ("ok", "CLEAN"),
            };
            let line = old.get("line").and_then(Value::as_str).unwrap_or("0 seats on an old Orca daemon");
            let mut rows_html: String = old
                .get("seats")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|r| {
                    let seat = r.get("seat").and_then(Value::as_str).unwrap_or("?");
                    let dver = r.get("daemon_version").and_then(Value::as_str).unwrap_or("unknown");
                    let dexe = r.get("daemon_exe").and_then(Value::as_str).or_else(|| r.get("host_exe").and_then(Value::as_str)).unwrap_or("unknown");
                    let since_iso = r.get("since_iso").and_then(Value::as_str).unwrap_or("unknown");
                    let age = r
                        .get("age_s")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .map(|s| format!(", age {}", fleetd_infra::time::age_m_dh(s)))
                        .unwrap_or_default();
                    let tag = if r.get("overdue").and_then(Value::as_bool) == Some(true) { " (OVERDUE)" } else { "" };
                    format!("<li>{} — daemon {} ({}), since {}{}{}</li>", esc(seat), esc(dver), crate::pages_b1::code_path(dexe), esc(since_iso), esc(&age), tag)
                })
                .collect();
            for d in old.get("drifted_daemons").and_then(Value::as_array).into_iter().flatten() {
                let ver = d.get("version").and_then(Value::as_str).unwrap_or("unknown");
                let pid = d.get("pid").and_then(Value::as_u64).unwrap_or(0);
                let drift = d.get("drift_ms").and_then(Value::as_u64).unwrap_or(0);
                let limit = d.get("limit_ms").and_then(Value::as_u64).unwrap_or(1500);
                rows_html.push_str(&format!(
                    "<li>daemon {} pid {} — startedAtMs drifted {} ms (limit {} ms, STUCK: cannot hand over)</li>",
                    esc(ver), pid, drift, limit
                ));
            }
            let list = if rows_html.is_empty() { String::new() } else { format!(r#"<ul class="notice note">{rows_html}</ul>"#) };
            format!(
                r#"<div class="node" data-sensor="old-orca-daemons"><h3>Orca daemons <span class="pill {ocls}">{oword}</span></h3><p>{}</p>{list}</div>"#,
                esc(line)
            )
        }
        None => String::new(),
    };
    if data.state == "unknown" {
        let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("front gauges unavailable");
        let old_orca_block = if old_orca_html.is_empty() {
            String::new()
        } else {
            format!(r#"<div class="nodes">{old_orca_html}</div>"#)
        };
        return format!(r#"<h1>Health <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">{}</p>{old_orca_block}{ops_html}"#, esc(why));
    }
    let status = data.facts.get("status").and_then(Value::as_str).unwrap_or(&data.state);
    let pill = match status { "ok" => "ok", "UNKNOWN" => "warn", _ => "bad" };
    let (g, bars) = (
        data.facts.get("gauges").unwrap_or(&Value::Null),
        data.facts.get("bars").unwrap_or(&Value::Null),
    );
    let list_html = |key: &str, cls: &str| {
        let items: String = data.facts.get(key).and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(|r| format!("<li>{}</li>", esc(r))).collect();
        if items.is_empty() { String::new() } else { format!(r#"<ul class="notice {cls}">{items}</ul>"#) }
    };
    // An UNKNOWN status's reasons are its unmeasured gauges, so the notes are drawn only beside an ok or degraded one.
    let notices_html = match status {
        "UNKNOWN" => list_html("reasons", "warn"),
        _ => format!("{}{}", list_html("reasons", "bad"), list_html("notes", "note")),
    };
    let unanswered_html: String = g["unanswered"].as_array().into_iter().flatten()
        .filter_map(|c| serde_json::from_value::<UnansweredCall>(c.clone()).ok())
        .map(|c| format!("<li>{}</li>", esc(&name_call(&c)))).collect();
    let unanswered_html = if unanswered_html.is_empty() { String::new() } else { format!(r#"<ul class="notice note">{unanswered_html}</ul>"#) };
    let con = data.facts.get("console").cloned().unwrap_or(Value::Null);
    let con_bind = con["bind"].as_str().unwrap_or("");
    let mut out = format!(
        r#"<h1>Health <span class="pill {pill}">{}</span> <small><a href="{}">node history</a> · <a href="{}">activity</a></small></h1>{notices_html}<div class="nodes">\
<div class="node"><h3>Front process</h3><dl><dt>PID</dt><dd>{}</dd><dt>Uptime</dt><dd>{}s</dd><dt>Calls</dt><dd>{}</dd><dt>Refused</dt><dd>{}</dd><dt>Unanswered</dt><dd>{} (max {}){unanswered_html}</dd><dt>Silent dials</dt><dd>{}</dd></dl></div>\
<div class="node"><h3>Hook latency</h3><dl><dt>Hook calls</dt><dd>{}</dd><dt>Samples</dt><dd>{}</dd><dt>p50</dt><dd>{}</dd><dt>p95</dt><dd>{}</dd><dt>Bar</dt><dd>{}</dd></dl></div>\
<div class="node"><h3>Chat page</h3><dl><dt>Samples</dt><dd>{}</dd><dt>p50</dt><dd>{}</dd><dt>p95</dt><dd>{}</dd><dt>Bar</dt><dd>{}</dd></dl></div>\
<div class="node"><h3>Console</h3><dl><dt>Draws</dt><dd>{}</dd><dt>Median build</dt><dd>{}</dd><dt>Listener refusals</dt><dd>{}</dd><dt>Bind</dt><dd>{}:{}</dd></dl></div>\
{old_orca_html}</div>"#,
        esc(status), crate::node_history::PATH, crate::activity_page::PATH, g["pid"].as_u64().unwrap_or(0), g["uptime_s"].as_u64().unwrap_or(0),
        g["total_calls"].as_u64().unwrap_or(0), g["refused_calls"].as_u64().unwrap_or(0),
        g["unanswered_calls"].as_u64().unwrap_or(0), bars["unanswered_max"].as_u64().unwrap_or(0),
        g["silent_dials"].as_u64().unwrap_or(0),
        g["hook_calls"].as_u64().unwrap_or(0), g["hook_samples"].as_u64().unwrap_or(0),
        esc(&fmt_ms(&g["hook_p50_ms"])), esc(&fmt_ms(&g["hook_p95_ms"])), esc(&fmt_ms(&bars["hook_p95_ms"])),
        g["chat_page_samples"].as_u64().unwrap_or(0), esc(&fmt_ms(&g["chat_page_p50_ms"])),
        esc(&fmt_ms(&g["chat_page_p95_ms"])), esc(&fmt_ms(&bars["chat_p95_ms"])),
        con["draws"].as_u64().unwrap_or(0), esc(&fmt_ms(&con["median_build_ms"])),
        con["listener_refusals"].as_u64().unwrap_or(0), esc(con_bind), con["port"].as_u64().unwrap_or(0),
    );
    out.push_str(&ops_html);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
        metrics.note_page_wall_at("chat", 843.8, Some(0.0), false, started);
        metrics.note_page_wall_at("chat", 843.8, Some(0.0), false, started + 100.0);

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
        assert_eq!(expired.facts["notes"], json!(["chat page latency has no sample in the last 1800 s (console.page_window_s): newest 1801 s ago (1 expired, cold 843.80 ms)"]));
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
        assert!(draw(&page).contains("Listener refusals"), "the count must be drawn, not only in facts");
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
                "hook latency has no sample in the last 1800 s (console.page_window_s): none since start",
                "chat page latency has no sample in the last 1800 s (console.page_window_s): none since start",
            ]),
            "{:?}",
            page.facts
        );
        assert!(page.facts["gauges"]["hook_newest_age_s"].is_null(), "{:?}", page.facts);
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
        let html = draw(&missing_both);
        assert!(html.contains(r#"class="pill warn""#), "expected warn pill: {html}");
        assert!(html.contains("Health"), "expected heading: {html}");

        let mut partial_facts = Map::new();
        partial_facts.insert("status".into(), json!("degraded"));
        partial_facts.insert("gauges".into(), json!({"pid": 42}));
        let missing_bars = PageData {
            state: "degraded".into(),
            sources: Vec::new(),
            facts: partial_facts,
        };
        let html_partial = draw(&missing_bars);
        assert!(
            html_partial.contains(r#"class="pill bad""#),
            "expected bad pill: {html_partial}"
        );
        assert!(
            html_partial.contains("42"),
            "expected pid in partial draw: {html_partial}"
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
        metrics.note_page_wall_at("chat", 50_000.0, Some(0.0), false, started);
        metrics.note_page_wall_at("chat", 50_000.0, Some(0.0), false, started + 20.0);
        let chat_page = read_at(Some(&gauges), &metrics, &settings_nan_chat, started + 30.0);
        assert_eq!(
            chat_page.state, "degraded",
            "NaN chat p95 bar must fail closed: {:?}",
            chat_page.facts
        );
        assert_eq!(chat_page.facts["degraded"], true);
    }
}
