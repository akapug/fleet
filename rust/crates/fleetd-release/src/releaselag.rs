//! The follower's clock counts from the last release that stood its watch, never the commits live is behind: on a main that
//! lands every minute any count is reached in the normal state. The count is said, it pages nobody.
//!
//! The trunk keeper's pass is no input here. This follower flips onto main's newest quiet or built commit and never waits on
//! the keeper, so the keeper's work would only mute a real stall. What it does wait for (its build, its trial, the watch) is
//! what the bar is made of.

use crate::follow::FollowSettings;
use fleetd_infra::fs::read_regular;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

pub const FOLLOW_ENABLED_KEY: &str = "release.follow_enabled";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LagSettings {
    pub lag_page_after_secs: u64,
    pub min_interval_secs: u64, pub follower_tick_secs: u64,
}

impl LagSettings {
    pub const DEFAULT_LAG_PAGE_AFTER_SECS: u64 = 1200;
    pub const DEFAULT_MIN_INTERVAL_SECS: u64 = FollowSettings::DEFAULT_MIN_INTERVAL_SECS;
    pub const DEFAULT_FOLLOWER_TICK_SECS: u64 = 60;
    pub fn stuck_after_secs(&self) -> u64 { self.min_interval_secs.saturating_add(self.follower_tick_secs) }
    pub fn page_after_secs(&self) -> u64 { self.lag_page_after_secs }
}

impl Default for LagSettings {
    fn default() -> Self { Self { lag_page_after_secs: Self::DEFAULT_LAG_PAGE_AFTER_SECS, min_interval_secs: Self::DEFAULT_MIN_INTERVAL_SECS, follower_tick_secs: Self::DEFAULT_FOLLOWER_TICK_SECS } }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum FollowFact {
    Wait { why: Option<String> },
    /// The follower says nothing: it left no record, or no tick of it has ended since `since`. It pages whatever the clock says.
    Silent { since: Option<u64>, why: String },
    Busy { held_s: Option<i64>, why: Option<String> },
    Follow { candidate: Option<String>, result: String, step: Option<String>, reason: Option<String>, why: Option<String> },
    None { candidate: Option<String>, live: Option<String>, why: Option<String> },
    Other { name: String, why: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum LagState { Ok, Held, Stuck, Breach }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredPause { pub seat: String, pub reason: String, pub since: String, #[serde(default)] pub until: Option<i64>, #[serde(default)] pub recheck: Option<i64> }

impl DeclaredPause {
    pub fn is_active(&self, now: i64) -> bool { !self.seat.trim().is_empty() && !self.reason.trim().is_empty() && !self.since.trim().is_empty() && self.until.is_none_or(|u| now < u) && self.recheck.is_none_or(|r| now < r) }
    pub fn held_line(&self) -> String { format!("paused by {} for {}, since {}", self.seat.trim(), self.reason.trim(), self.since.trim()) }
}

fn sat_i64(v: u64) -> i64 { i64::try_from(v).unwrap_or(i64::MAX) }
fn field_str<'a>(row: &'a Value, a: &str, b: &str) -> &'a str { row.get(a).or_else(|| row.get(b)).and_then(Value::as_str).unwrap_or("") }

fn parse_ts_secs(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().filter(|f| (i64::MIN as f64..i64::MAX as f64).contains(f)).map(|f| f as i64))
        .or_else(|| { let s = v.as_str()?.trim(); (!s.is_empty()).then(|| UtcTimestamp::parse_rfc3339(s).or_else(|| UtcTimestamp::parse_iso_utc(s)).map(|t| t.unix_parts().0))? })
}

fn parse_opt_deadline(row: &Value, key: &str) -> Option<Option<i64>> {
    match row.get(key) { None | Some(Value::Null) => Some(None), Some(Value::String(s)) if s.trim().is_empty() => Some(None), Some(v) => parse_ts_secs(v).map(Some) }
}

/// Read the latest declared `release.follow_enabled=false` settings-door ledger row across `ledgers`.
pub fn read_declared_follow_pause(ledgers: &[&Path]) -> Result<Option<DeclaredPause>, String> { read_declared_pause(ledgers, FOLLOW_ENABLED_KEY) }

/// Who turned the switch `key` off, why and since when: its newest settings-door ledger row across `ledgers`, when that sets it off.
pub fn read_declared_pause(ledgers: &[&Path], key: &str) -> Result<Option<DeclaredPause>, String> {
    let mut newest: Option<(i64, Value)> = None;
    for path in ledgers {
        let raw = match read_regular(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        let text = String::from_utf8(raw).map_err(|e| format!("decode {}: {e}", path.display()))?;
        for line in text.lines().filter(|l| l.contains(key)) {
            let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
            if row.get("key").and_then(Value::as_str) != Some(key) { continue; }
            if let Some(at) = row.get("ts").or_else(|| row.get("since")).and_then(parse_ts_secs) {
                if newest.as_ref().is_none_or(|(prev, _)| at >= *prev) { newest = Some((at, row)); }
            }
        }
    }
    let Some((_, row)) = newest else { return Ok(None) };
    if field_str(&row, "op", "action") != "set" || row.get("change").and_then(Value::as_array).and_then(|c| c.get(1)).and_then(Value::as_bool) != Some(false) { return Ok(None); }
    let (seat, reason, since) = (field_str(&row, "who", "seat").trim().to_owned(), field_str(&row, "why", "because").split_whitespace().collect::<Vec<_>>().join(" "), field_str(&row, "ts", "since").trim().to_owned());
    let (Some(until), Some(recheck)) = (parse_opt_deadline(&row, "until"), parse_opt_deadline(&row, "recheck")) else { return Ok(None) };
    if seat.is_empty() || reason.is_empty() || since.is_empty() { return Ok(None); }
    Ok(Some(DeclaredPause { seat, reason, since, until, recheck }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LagInput {
    pub live: String, pub arrival_at: Option<i64>, pub newest_at: Option<i64>, pub now: i64, pub facts: FollowFact,
    /// Commits live runs behind main (`git rev-list --count live..main`), for the page's text; None unread.
    #[serde(default)] pub behind: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LagRecord {
    pub state: LagState, pub release: String, pub arrival_at: Option<i64>, pub age_s: i64, pub newest_age_s: i64, pub stuck_after_s: u64, pub page_after_s: u64,
    #[serde(skip_serializing_if = "Option::is_none")] pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub held_line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub behind: Option<u64>,
    /// Seconds main has waited for a release that stands ([`Waiting`]); the arrival's age where no release is watched.
    #[serde(default)] pub waiting_s: i64,
    /// What one page covers, and the key it is posted under (empty when nothing pages).
    #[serde(default, skip_serializing_if = "String::is_empty")] pub episode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")] pub key: String,
}

/// The follower's time backstop: since when main has waited for a release that stands its watch (None: nothing waits), the
/// release that stood last, and the bar in words.
#[derive(Debug, Clone, Copy)]
pub struct Waiting<'a> { pub since: Option<i64>, pub stood: Option<&'a str>, pub bar: &'a str }

impl LagRecord {
    pub fn should_page(&self) -> bool { matches!(self.state, LagState::Stuck | LagState::Breach) }
}

fn cause(facts: &FollowFact, stuck_after_s: u64) -> Option<String> {
    fn why_or(w: &Option<String>) -> &str { w.as_deref().filter(|s| !s.is_empty()).unwrap_or("no reason given") }
    match facts {
        FollowFact::Busy { held_s: Some(held), .. } if *held > sat_i64(stuck_after_s) => Some(format!("another follow run has held the follow lock {held}s (over {stuck_after_s}s)")),
        FollowFact::Wait { .. } | FollowFact::Busy { .. } => None,
        FollowFact::Follow { candidate, result, step, reason, .. } => {
            if !matches!(result.as_str(), "failed" | "rolled-back" | "unconfirmed" | "timed out") { return None; }
            let raw = candidate.as_deref().filter(|s| !s.is_empty()).unwrap_or("?");
            let short = &raw[..raw.char_indices().nth(12).map_or(raw.len(), |(i, _)| i)];
            Some(format!("the deploy of {short} {result} at step {}: {}", step.as_deref().unwrap_or("None"), reason.as_deref().unwrap_or("")))
        }
        FollowFact::None { candidate, live, why } => (!candidate.as_deref().is_some_and(|c| !c.is_empty() && Some(c) == live.as_deref())).then(|| format!("next is none: {}", why_or(why))),
        FollowFact::Silent { why, .. } => Some(why.clone()),
        FollowFact::Other { name, why } => Some(format!("next is {name}: {}", why_or(why))),
    }
}

pub fn evaluate_lag(input: &LagInput, settings: &LagSettings) -> LagRecord { evaluate_lag_with_pause(input, settings, true, None) }

pub fn evaluate_lag_with_pause(input: &LagInput, settings: &LagSettings, follow_enabled: bool, pause: Option<&DeclaredPause>) -> LagRecord {
    evaluate(input, settings, follow_enabled, pause, None)
}

/// The follower's reading: its time backstop counts from `waiting`, a cause from the land.
pub fn evaluate_lag_waiting(input: &LagInput, settings: &LagSettings, waiting: Waiting<'_>) -> LagRecord { evaluate(input, settings, true, None, Some(waiting)) }

fn evaluate(input: &LagInput, settings: &LagSettings, follow_enabled: bool, pause: Option<&DeclaredPause>, waiting: Option<Waiting<'_>>) -> LagRecord {
    let (stuck_after, page_after) = (settings.stuck_after_secs(), settings.page_after_secs());
    let (stuck_i, page_i) = (sat_i64(stuck_after), sat_i64(page_after));
    let (age, newest_age) = (input.arrival_at.map_or(0, |a| input.now.saturating_sub(a)), input.newest_at.map_or(0, |n| input.now.saturating_sub(n)));
    let since = waiting.map_or(input.arrival_at, |w| w.since);
    let waiting_s = since.map_or(0, |at| input.now.saturating_sub(at));
    let mut out = LagRecord { state: LagState::Ok, release: input.live.clone(), arrival_at: input.arrival_at, age_s: age, newest_age_s: newest_age, stuck_after_s: stuck_after, page_after_s: page_after, reason: None, held_line: None, behind: input.behind, waiting_s, episode: String::new(), key: String::new() };
    if !follow_enabled {
        match pause.filter(|p| p.is_active(input.now)) {
            Some(p) => { let l = p.held_line(); (out.state, out.reason, out.held_line) = (LagState::Held, Some(l.clone()), Some(l)); }
            None => { (out.state, out.reason) = (LagState::Stuck, Some(if pause.is_some() { "release.follow_enabled is off (declared pause expired)" } else { "release.follow_enabled is off" }.to_owned())); }
        }
        return out;
    }
    let silent = matches!(input.facts, FollowFact::Silent { .. });
    let why = cause(&input.facts, stuck_after).filter(|_| silent || age > stuck_i);
    let over = waiting_s > page_i;
    if why.is_none() && !over { return out; }
    out.state = if why.is_some() { LagState::Stuck } else { LagState::Breach };
    let twelve = |sha: &str| sha.get(..12).unwrap_or(sha).to_owned();
    // The time backstop is an episode of its own: a cause told and healed on the way does not use up its page, and a release
    // that goes out and does not stand opens no new one.
    (out.episode, out.key) = if let FollowFact::Silent { since, .. } = &input.facts {
        let since = since.unwrap_or(0);
        (format!("silent@{since}"), format!("release-lag/{}-silent-{since}", twelve(&input.live)))
    } else if over {
        let (stood, since) = (waiting.map_or(Some(input.live.as_str()), |w| w.stood).map_or_else(|| "unproven".to_owned(), twelve), since.unwrap_or(0));
        (format!("{stood}@{since}"), format!("release-lag/{stood}-{since}"))
    } else {
        let arrival = input.arrival_at.unwrap_or(0);
        (format!("cause:{}@{arrival}", input.live), format!("release-lag/{}-{arrival}-cause", twelve(&input.live)))
    };
    out.reason = Some(why.unwrap_or_else(|| match waiting {
        Some(w) => format!("no release has stood its watch for {} min while main waited, over {} min ({})", waiting_s / 60, page_after / 60, w.bar),
        None => format!("over the backstop release.lag_page_after_s={page_after}"),
    }));
    out
}

pub const LAG_PAGE_NAME: &str = "release-lag-page.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageMemory {
    pub state: LagState, pub reason: String, pub release: String, pub at: i64, pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub text: Option<String>,
    /// A record without it was a delivered one.
    #[serde(default = "delivered_default")] pub delivered: bool,
    #[serde(default)] pub episode: Option<String>,
    #[serde(default)] pub escalated: bool,
}

fn delivered_default() -> bool { true }

/// The pager's memory, or None when there is none or it is unread (an unread memory pages again, never silently).
pub fn read_page_memory(path: &Path) -> Option<PageMemory> {
    serde_json::from_slice(&read_regular(path).ok()?).ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageStep {
    /// The lag is OK or HELD: nothing to page.
    Quiet,
    /// release.lag_page_seat names no recipient: the breach is recorded undelivered.
    NoRecipient,
    /// This episode was already paged (and escalated, or its escalation is not due): why.
    Held(String),
    /// Post one page: its key (reused by a retry), its episode, whether it is the episode's one escalation, the first
    /// try's time, and the text a retry replays.
    Send { key: String, episode: String, escalated: bool, first_at: i64, retry_text: Option<String> },
}

/// How long main has waited when one episode is paged a second and last time: release.lag_escalate_x times the time bar.
pub fn escalate_after(page_after_s: u64, escalate_x: f64) -> i64 {
    let x = if escalate_x.is_finite() { escalate_x.max(1.0) } else { 1.0 };
    let v = x * page_after_s as f64;
    if v >= i64::MAX as f64 { i64::MAX } else { v as i64 }
}

/// ONE PAGE AN EPISODE: the time backstop since one standing release, one stuck cause of one live release, or one silence. It
/// is paged once, and once more when main has waited `escalate_after_s`. A page not known delivered is retried under its own
/// key with its first text (the chat post is idempotent on the key, so a delivered page is never delivered twice).
pub fn plan_page(lag: &LagRecord, last: Option<&PageMemory>, now: i64, recipient: &str, escalate_after_s: i64) -> PageStep {
    if !lag.should_page() { return PageStep::Quiet; }
    if recipient.trim().is_empty() { return PageStep::NoRecipient; }
    let episode = lag.episode.clone();
    let mine = last.filter(|l| l.episode.as_deref() == Some(episode.as_str()));
    let (escalated, retry) = match mine {
        Some(l) if l.delivered => {
            if l.escalated || lag.waiting_s < escalate_after_s {
                return PageStep::Held(format!("paged this episode {}s ago; {}", now.saturating_sub(l.at),
                    if l.escalated { "and its one escalation".to_owned() } else {
                        format!("it pages once more when main has waited {escalate_after_s}s (release.lag_escalate_x times {}s)", lag.page_after_s)
                    }));
            }
            (true, None)
        }
        Some(l) => (l.escalated, l.text.clone().filter(|t| !t.is_empty() && !l.key.is_empty()).map(|t| (l.key.clone(), l.at, t))),
        None => (false, None),
    };
    match retry {
        Some((key, at, text)) => PageStep::Send { key, episode, escalated, first_at: at, retry_text: Some(text) },
        None => {
            let key = format!("{}{}", lag.key, if escalated { "-x" } else { "" });
            PageStep::Send { key, episode, escalated, first_at: now, retry_text: None }
        }
    }
}

fn attr_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

pub fn render_page(key: &str, recipient: &str, body: &str) -> String {
    let (k, r) = (attr_escape(key), attr_escape(recipient.trim()));
    format!("<ask id=\"{k}\" of=\"{r}\" wants=\"discharged:obligation:{k}\">{}</ask>", body.replace("</ask>", "&lt;/ask>"))
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn evaluate_lag_non_ascii_candidate_does_not_panic() {
        let fact = FollowFact::Follow {
            candidate: Some("aaaaaaaaaaaé".into()),
            result: "failed".into(),
            step: Some("verify".into()),
            reason: Some("boom".into()),
            why: None,
        };
        let why = cause(&fact, 60).expect("failed deploy has a cause");
        assert!(why.contains("failed"));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn u64_settings_above_i64_max_do_not_wrap_negative() {
        let huge = LagSettings {
            lag_page_after_secs: u64::MAX,
            min_interval_secs: u64::MAX,
            ..LagSettings::default()
        };
        let busy = evaluate_lag(
            &LagInput {
                live: "a".into(),
                arrival_at: Some(1000),
                newest_at: Some(1000),
                now: 1000,
                facts: FollowFact::Busy { held_s: Some(0), why: None },
                behind: None,
            },
            &huge,
        );
        assert_eq!(busy.state, LagState::Ok);

        let caught_up = evaluate_lag(
            &LagInput {
                live: "a".into(),
                arrival_at: Some(1000),
                newest_at: Some(1000),
                now: 1000,
                facts: FollowFact::None {
                    candidate: Some("a".into()),
                    live: Some("a".into()),
                    why: None,
                },
                behind: None,
            },
            &huge,
        );
        assert_eq!(caught_up.state, LagState::Ok);
    }

    #[test]
    fn evaluate_lag_extreme_timestamps_do_not_overflow_or_wrap() {
        let res = evaluate_lag(
            &LagInput {
                live: "a".into(),
                arrival_at: Some(i64::MIN),
                newest_at: Some(i64::MIN),
                now: 100,
                facts: FollowFact::None {
                    candidate: None,
                    live: Some("a".into()),
                    why: Some("no verdict".into()),
                },
                behind: None,
            },
            &LagSettings::default(),
        );
        assert_eq!(res.age_s, i64::MAX);
        assert_eq!(res.newest_age_s, i64::MAX);
        assert_eq!(res.state, LagState::Stuck);
    }

    #[test]
    fn read_declared_follow_pause_fails_closed_on_malformed_or_overflow_deadline() {
        let path = std::env::temp_dir().join(format!(
            "fleetd-releaselag-hardening-{}-{:?}.jsonl",
            std::process::id(),
            std::thread::current().id()
        ));
        let bad_until = json!({
            "ts": "2026-12-07T02:00:00Z",
            "op": "set",
            "key": FOLLOW_ENABLED_KEY,
            "change": [true, false],
            "who": "seat-a",
            "why": "hold",
            "until": "not-a-timestamp"
        });
        std::fs::write(&path, format!("{bad_until}\n")).expect("write bad_until");
        assert!(
            read_declared_follow_pause(&[path.as_path()]).expect("read").is_none(),
            "malformed until must fail closed, never become an unbounded pause"
        );

        let overflow_recheck = json!({
            "ts": "2026-12-07T02:00:00Z",
            "op": "set",
            "key": FOLLOW_ENABLED_KEY,
            "change": [true, false],
            "who": "seat-a",
            "why": "hold",
            "recheck": 1e30
        });
        std::fs::write(&path, format!("{overflow_recheck}\n")).expect("write overflow_recheck");
        assert!(
            read_declared_follow_pause(&[path.as_path()]).expect("read").is_none(),
            "out-of-range float recheck must fail closed, never saturate to i64::MAX"
        );

        let _ = std::fs::remove_file(&path);
    }
}
