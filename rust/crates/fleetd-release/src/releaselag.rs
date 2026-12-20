
use crate::follow::FollowSettings;
use fleetd_infra::fs::read_regular;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const PASS_WALLS: usize = 8;
pub const FOLLOW_ENABLED_KEY: &str = "release.follow_enabled";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LagSettings {
    pub lag_page_after_secs: u64, pub lag_keeper_pass_secs: u64,
    pub min_interval_secs: u64, pub follower_tick_secs: u64,
    /// The count backstop (`release.lag_page_after_commits`): live more than this many commits behind main breaches like the time backstop, whatever the oldest arrival's age.
    #[serde(default)] pub lag_page_after_commits: u64,
}

impl LagSettings {
    pub const DEFAULT_LAG_PAGE_AFTER_SECS: u64 = 1200;
    pub const DEFAULT_LAG_KEEPER_PASS_SECS: u64 = 1500;
    pub const DEFAULT_MIN_INTERVAL_SECS: u64 = FollowSettings::DEFAULT_MIN_INTERVAL_SECS;
    pub const DEFAULT_FOLLOWER_TICK_SECS: u64 = 60;
    pub const DEFAULT_LAG_PAGE_AFTER_COMMITS: u64 = 0;
    pub fn stuck_after_secs(&self) -> u64 { self.min_interval_secs.saturating_add(self.follower_tick_secs) }
    pub fn page_after_secs(&self) -> u64 { self.lag_page_after_secs }
}

impl Default for LagSettings {
    fn default() -> Self { Self { lag_page_after_secs: Self::DEFAULT_LAG_PAGE_AFTER_SECS, lag_keeper_pass_secs: Self::DEFAULT_LAG_KEEPER_PASS_SECS, min_interval_secs: Self::DEFAULT_MIN_INTERVAL_SECS, follower_tick_secs: Self::DEFAULT_FOLLOWER_TICK_SECS, lag_page_after_commits: Self::DEFAULT_LAG_PAGE_AFTER_COMMITS } }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperVerdict { #[serde(default)] pub sha: Option<String>, pub at: i64, pub published_at: i64, #[serde(default)] pub whole: bool }

#[derive(Deserialize)]
#[serde(untagged)]
enum VerdictRow { Wrapped { release_verdict: KeeperVerdict }, Direct(KeeperVerdict) }

fn deserialize_whole_green<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<KeeperVerdict>, D::Error> {
    Ok(Vec::<VerdictRow>::deserialize(deserializer)?.into_iter().map(|row| match row { VerdictRow::Wrapped { release_verdict } | VerdictRow::Direct(release_verdict) => release_verdict }).collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperRunning { pub sha: String, pub at: i64 }

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperRecord { #[serde(default, deserialize_with = "deserialize_whole_green")] pub whole_green: Vec<KeeperVerdict>, #[serde(default)] pub judged: Option<KeeperVerdict>, #[serde(default)] pub running: Option<KeeperRunning> }

fn lenient_epoch(v: &Value) -> i64 {
    v.as_f64().filter(|n| n.is_finite()).map(|n| n.floor() as i64).unwrap_or(0)
}

fn lenient_verdict(j: &Value) -> KeeperVerdict {
    KeeperVerdict {
        sha: j.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
        at: j.get("at").map(lenient_epoch).unwrap_or(0),
        published_at: j.get("published_at").map(lenient_epoch).unwrap_or(0),
        whole: j.get("whole").and_then(Value::as_bool).unwrap_or(false),
    }
}

pub fn home_repo(estate_root: &Path, live: &str, door_settings: &crate::door::DoorSettings) -> Option<PathBuf> {
    if live.is_empty() || live == "." || live == ".." || live.contains(['/', '\\', '\0']) { return None; }
    let manifest = crate::door::Channel::Prod.releases_root(estate_root, door_settings)
        .join(live).join(&door_settings.manifest_filename);
    let bytes = read_regular(&manifest).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let repo = doc.get("home_repo").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    Some(PathBuf::from(repo))
}

pub fn repo_state_dir(fab: &Path, root: &Path) -> PathBuf {
    let base = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ident = fleetd_infra::routeread::project_identity(root);
    let keyed = fab.join(format!("{base}-{}", &fleetd_infra::crypto::sha256_hex(ident.as_bytes())[..8]));
    let legacy = fab.join(&base);
    if keyed.is_dir() || !legacy.is_dir() { return keyed; }
    match read_regular(&legacy.join(".repo-id")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => legacy,
        Ok(b) if String::from_utf8_lossy(&b).trim() == ident => legacy,
        _ => keyed,
    }
}

pub fn keeper_record_for(fab_home: Option<&Path>, home: Option<&Path>) -> Option<KeeperRecord> {
    let fab = fab_home.map(Path::to_path_buf).or_else(fleetd_infra::fabhome::fab_home)?;
    read_keeper_record(&repo_state_dir(&fab, home?).join(".state/trunk-keeper.json"))
}

/// The trunk keeper's own record as [`KeeperRecord`], read leniently: the keeper writes its timestamps as floats and carries keys this port does not model, so serde's `i64` fields would not parse the real `trunk-keeper.json`.
pub fn read_keeper_record(path: &Path) -> Option<KeeperRecord> {
    let bytes = read_regular(path).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let judged = doc.get("judged").filter(|j| j.is_object()).map(lenient_verdict);
    let running = doc.get("running").filter(|r| r.is_object()).map(|r| KeeperRunning {
        sha: r.get("sha").and_then(Value::as_str).unwrap_or_default().to_owned(),
        at: r.get("at").map(lenient_epoch).unwrap_or(0),
    });
    // `whole_green` rows arrive wrapped in `{"release_verdict": {...}}` or bare (`deserialize_whole_green`); both feed
    // the keeper-at-work pass walls, so reading them here leniently is the same rule serde's `i64` fields could not do.
    let whole_green = doc.get("whole_green").and_then(Value::as_array).map(|rows| rows.iter().filter_map(|row| {
        let j = row.get("release_verdict").filter(|v| v.is_object()).unwrap_or(row);
        j.is_object().then(|| lenient_verdict(j))
    }).collect()).unwrap_or_default();
    Some(KeeperRecord { whole_green, judged, running })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum FollowFact {
    Wait { wait_left_s: Option<i64>, why: Option<String> },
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
pub fn read_declared_follow_pause(ledgers: &[&Path]) -> Result<Option<DeclaredPause>, String> {
    let mut newest: Option<(i64, Value)> = None;
    for path in ledgers {
        let raw = match read_regular(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        let text = String::from_utf8(raw).map_err(|e| format!("decode {}: {e}", path.display()))?;
        for line in text.lines().filter(|l| l.contains(FOLLOW_ENABLED_KEY)) {
            let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
            if row.get("key").and_then(Value::as_str) != Some(FOLLOW_ENABLED_KEY) { continue; }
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
    pub live: String, pub arrival_at: Option<i64>, pub newest_at: Option<i64>, pub now: i64, pub facts: FollowFact, pub keeper_lock_began: Option<i64>, pub keeper_record: Option<KeeperRecord>,
    #[serde(default)] pub decided_at: Option<i64>,
    /// Commits live runs behind main (`git rev-list --count live..main`), for the count backstop; None unread.
    #[serde(default)] pub behind: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LagRecord {
    pub state: LagState, pub release: String, pub arrival_at: Option<i64>, pub age_s: i64, pub newest_age_s: i64, pub stuck_after_s: u64, pub page_after_s: u64,
    #[serde(skip_serializing_if = "Option::is_none")] pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub held_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub keeper_pass_s: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")] pub keeper_pass_bound_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")] pub keeper_due_s: Option<i64>,
    /// Why the run's cause was not paged: the keeper published a newer verdict after the run decided ([`stale_cause`]).
    #[serde(skip_serializing_if = "Option::is_none")] pub stale_cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub behind: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero")] pub page_after_commits: u64,
}

fn is_zero(v: &u64) -> bool { *v == 0 }

impl LagRecord {
    pub fn should_page(&self) -> bool { matches!(self.state, LagState::Stuck | LagState::Breach) }
}

pub fn keeper_pass_bound(settings: &LagSettings, record: Option<&KeeperRecord>) -> u64 {
    let floor = settings.lag_keeper_pass_secs;
    let Some(record) = record else { return floor };
    if floor == 0 { return 0; }
    let passes: BTreeMap<(i64, Option<&str>), u64> = record.whole_green.iter().chain(record.judged.iter()).filter(|v| v.whole && v.published_at > v.at).map(|v| ((v.at, v.sha.as_deref()), v.published_at.abs_diff(v.at))).collect();
    if passes.is_empty() { return floor; }
    let mut walls: Vec<u64> = passes.values().skip(passes.len().saturating_sub(PASS_WALLS)).copied().collect();
    walls.sort_unstable();
    floor.max(if walls.len() > 1 { walls[walls.len() - 2] } else { walls[0] })
}

pub fn target_start(lock_began: Option<i64>, running: Option<&KeeperRunning>, now: i64) -> Option<i64> {
    let began = lock_began?;
    Some(match running { Some(r) if r.at <= now => began.max(r.at), _ => began })
}

pub fn keeper_wait(arrival: i64, began: i64, pass_bound: u64, tick: u64) -> i64 {
    2i64.saturating_mul(sat_i64(pass_bound)).saturating_add(sat_i64(tick)).saturating_sub(arrival.saturating_sub(began).max(0))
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
        FollowFact::Other { name, why } => Some(format!("next is {name}: {}", why_or(why))),
    }
}

fn is_full_sha(s: &str) -> bool { s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) }

pub fn stale_cause(input: &LagInput) -> Option<String> {
    let decided = input.decided_at?;
    let judged = input.keeper_record.as_ref()?.judged.as_ref()?;
    let sha = judged.sha.as_deref().filter(|s| is_full_sha(s) && *s != input.live)?;
    (judged.published_at > decided).then(|| format!(
        "the keeper published main {} at {}, after this run decided at {} from what it had read; the next run decides from that verdict",
        &sha[..12], fleetd_infra::time::epoch_ts(judged.published_at), fleetd_infra::time::epoch_ts(decided)))
}

pub fn evaluate_lag(input: &LagInput, settings: &LagSettings) -> LagRecord { evaluate_lag_with_pause(input, settings, true, None) }

pub fn evaluate_lag_with_pause(input: &LagInput, settings: &LagSettings, follow_enabled: bool, pause: Option<&DeclaredPause>) -> LagRecord {
    evaluate_lag_after_allowance(input, settings, follow_enabled, pause, None)
}

/// `allowed_at` is when this follower was first allowed to flip (watch end plus one tick). The time
/// backstop counts from the later of the land and that allowance. No unreleased arrival means no
/// time-backstop age, whatever `allowed_at` says: a quiet main is not a stall. A cause still counts
/// from the land, so a failed deploy is not given the watch's wait. None keeps the land clock: no
/// mandatory watch, follow switched off, a future arm, or a build that has already missed its own
/// deadline. An allowance still in the future adds no time-backstop age. The record's `age_s` stays
/// the land's age. The count backstop is separate and still speaks with no arrival.
pub fn evaluate_lag_after_allowance(input: &LagInput, settings: &LagSettings, follow_enabled: bool, pause: Option<&DeclaredPause>, allowed_at: Option<i64>) -> LagRecord {
    let (stuck_after, page_after) = (settings.stuck_after_secs(), settings.page_after_secs());
    let (stuck_i, page_i) = (sat_i64(stuck_after), sat_i64(page_after));
    let (age, newest_age) = (input.arrival_at.map_or(0, |a| input.now.saturating_sub(a)), input.newest_at.map_or(0, |n| input.now.saturating_sub(n)));
    // Not yet allowed: the land can already be older than the bar, and that is the watch, not a stall.
    // Nothing waiting to release is not an age, even after the watch's allowance has passed.
    let backstop_age = match (allowed_at, input.arrival_at) {
        (Some(allowed), _) if allowed > input.now => 0,
        (_, None) => 0,
        (Some(allowed), Some(arrival)) => input.now.saturating_sub(arrival.max(allowed)),
        (None, Some(_)) => age,
    };
    let mut out = LagRecord { state: LagState::Ok, release: input.live.clone(), arrival_at: input.arrival_at, age_s: age, newest_age_s: newest_age, stuck_after_s: stuck_after, page_after_s: page_after, reason: None, held_line: None, keeper_pass_s: None, keeper_pass_bound_s: None, keeper_due_s: None, stale_cause: None, behind: input.behind, page_after_commits: settings.lag_page_after_commits };
    let over_count = settings.lag_page_after_commits > 0 && input.behind.is_some_and(|b| b > settings.lag_page_after_commits);
    let backstop = backstop_age > page_i || over_count;
    if !follow_enabled {
        match pause.filter(|p| p.is_active(input.now)) {
            Some(p) => { let l = p.held_line(); (out.state, out.reason, out.held_line) = (LagState::Held, Some(l.clone()), Some(l)); }
            None => { (out.state, out.reason) = (LagState::Stuck, Some(if pause.is_some() { "release.follow_enabled is off (declared pause expired)" } else { "release.follow_enabled is off" }.to_owned())); }
        }
        return out;
    }
    let mut why = cause(&input.facts, stuck_after);
    if why.is_some() && matches!(input.facts, FollowFact::None { .. }) {
        if let Some(stale) = stale_cause(input) { (why, out.stale_cause) = (None, Some(stale)); }
    }
    let (scheduled, deploying) = (matches!(input.facts, FollowFact::Wait { wait_left_s: Some(left), .. } if (0..=stuck_i).contains(&left)), why.is_none() && matches!(input.facts, FollowFact::Busy { .. } | FollowFact::Follow { .. }));
    let lock_began = if (why.is_some() && age > stuck_i) || backstop { input.keeper_lock_began } else { None };
    let record = lock_began.and(input.keeper_record.as_ref());
    let began = target_start(lock_began, record.and_then(|r| r.running.as_ref()), input.now);
    let (held, pass_bound) = (began.map(|b| input.now.saturating_sub(b)).filter(|&h| h >= 0), keeper_pass_bound(settings, record));
    let due = held.and(input.arrival_at).zip(began).map(|(a, b)| keeper_wait(a, b, pass_bound, settings.follower_tick_secs));
    let covered = pass_bound > 0 && due.is_some_and(|d| age <= d);
    if why.is_some() && matches!(input.facts, FollowFact::None { .. }) && covered { why = None; }
    out.state = if why.is_some() && age > stuck_i { LagState::Stuck } else if backstop && !scheduled && !deploying && !covered { LagState::Breach } else { LagState::Ok };
    if out.state != LagState::Ok {
        out.reason = Some(why.unwrap_or_else(|| if backstop_age > page_i { format!("over the backstop release.lag_page_after_s={page_after}") } else {
            format!("over the backstop release.lag_page_after_commits={}: live is {} commits behind main", settings.lag_page_after_commits, input.behind.unwrap_or(0))
        }));
        if let Some(h) = held { (out.keeper_pass_s, out.keeper_pass_bound_s, out.keeper_due_s) = (Some(h), Some(pass_bound), due); }
    }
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

pub fn escalate_after(page_after_s: u64, escalate_x: f64) -> i64 {
    let x = if escalate_x.is_finite() { escalate_x.max(1.0) } else { 1.0 };
    let v = x * page_after_s as f64;
    if v >= i64::MAX as f64 { i64::MAX } else { v as i64 }
}

pub fn plan_page(lag: &LagRecord, last: Option<&PageMemory>, now: i64, recipient: &str, escalate_after_s: i64) -> PageStep {
    if !lag.should_page() { return PageStep::Quiet; }
    if recipient.trim().is_empty() { return PageStep::NoRecipient; }
    let episode = format!("{}@{}", lag.release, lag.arrival_at.map_or_else(|| "none".to_owned(), |a| a.to_string()));
    let mine = last.filter(|l| l.episode.as_deref() == Some(episode.as_str()));
    let (escalated, retry) = match mine {
        Some(l) if l.delivered => {
            if l.escalated || lag.age_s < escalate_after_s {
                return PageStep::Held(format!("paged this episode {}s ago; {}", now.saturating_sub(l.at),
                    if l.escalated { "and its one escalation".to_owned() } else {
                        format!("it pages once more when the oldest arrival passes {escalate_after_s}s (release.lag_escalate_x times release.lag_page_after_s={})", lag.page_after_s)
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
            let key = format!("release-lag/{}-{}{}", lag.release.get(..12).unwrap_or(&lag.release), lag.arrival_at.unwrap_or(0), if escalated { "-x" } else { "" });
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
    fn read_keeper_record_reads_the_keepers_float_timestamps_and_reads_none_on_nothing_to_read() {
        let dir = std::env::temp_dir().join(format!("g5-353545-read-keeper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("trunk-keeper.json");

        assert!(read_keeper_record(&path).is_none(), "no record reads None");
        std::fs::write(&path, b"{not json").expect("write");
        assert!(read_keeper_record(&path).is_none(), "a malformed record reads None");
        std::fs::write(&path, br#"{"judged": null}"#).expect("write");
        assert!(read_keeper_record(&path).and_then(|r| r.judged).is_none(), "a record with no judged verdict carries no evidence");

        std::fs::write(&path, serde_json::to_vec(&json!({
            "v": 2, "running": {"sha": "aafc1b5375260000000000000000000000000000", "at": 1796900000.5},
            "judged": {"sha": "aafc1b5375260000000000000000000000000000", "at": 1796899700.25, "published_at": 1796900300.75, "whole": true, "stray": "x"},
        })).unwrap()).expect("write");
        let rec = read_keeper_record(&path).expect("the keeper's real shape reads");
        let judged = rec.judged.as_ref().expect("judged");
        assert_eq!(judged.sha.as_deref(), Some("aafc1b5375260000000000000000000000000000"));
        assert_eq!((judged.at, judged.published_at), (1796899700, 1796900300), "float timestamps floor to whole seconds");
        assert!(judged.whole);
        let running = rec.running.as_ref().expect("running");
        assert_eq!(running.at, 1796900000);

        std::fs::write(&path, serde_json::to_vec(&json!({
            "whole_green": [
                {"release_verdict": {"sha": "1".repeat(40), "at": 1000.5, "published_at": 3000.25, "whole": true}},
                {"sha": "2".repeat(40), "at": 2000, "published_at": 4500, "whole": true},
                "not a row",
            ],
        })).unwrap()).expect("write");
        let rec = read_keeper_record(&path).expect("a record of whole_green rows reads");
        assert_eq!(rec.whole_green.len(), 2, "a row that is not an object is dropped");
        assert_eq!(rec.whole_green[0].published_at, 3000, "a wrapped row's floats read whole");
        assert_eq!(rec.whole_green[1].sha.as_deref(), Some("2".repeat(40).as_str()), "a bare row reads");

        // A sha this port cannot use is absent, not empty: `stale_cause` requires a full sha, so a blank one never
        // quiets a page.
        std::fs::write(&path, br#"{"judged": {"sha": "", "published_at": 1796900300}}"#).expect("write");
        let rec = read_keeper_record(&path).expect("a record with a blank sha still reads");
        assert!(rec.judged.as_ref().expect("judged").sha.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeper_pass_bound_large_span_does_not_overflow() {
        let rec = KeeperRecord {
            whole_green: vec![KeeperVerdict {
                sha: None,
                at: i64::MIN,
                published_at: 10,
                whole: true,
            }],
            judged: None,
            running: None,
        };
        assert_eq!(
            keeper_pass_bound(&LagSettings::default(), Some(&rec)),
            10i64.abs_diff(i64::MIN)
        );
    }

    #[test]
    fn u64_settings_above_i64_max_do_not_wrap_negative() {
        assert_eq!(keeper_wait(1000, 1000, u64::MAX, 60), i64::MAX);
        assert_eq!(keeper_wait(1000, 1000, 0, u64::MAX), i64::MAX);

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
                keeper_lock_began: None,
                keeper_record: None, decided_at: None, behind: None,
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
                keeper_lock_began: None,
                keeper_record: None, decided_at: None, behind: None,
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
                keeper_lock_began: Some(i64::MIN),
                keeper_record: None, decided_at: None, behind: None,
            },
            &LagSettings::default(),
        );
        assert_eq!(res.age_s, i64::MAX);
        assert_eq!(res.newest_age_s, i64::MAX);
        assert_eq!(res.state, LagState::Stuck);
        assert_eq!(res.keeper_pass_s, Some(i64::MAX));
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
