
use super::{BusEvent, RawEvent};
use crate::kernel::clock_hm;
use crate::registry::Registration;
use fleetd_infra::json::{decode, py_eq_int, py_float};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const LOOP_LEDGER: &str = "loop-outcomes.jsonl";
pub const LOOP_OUTCOMES: &[&str] = &[
    "healed",
    "not-held",
    "paged",
    "unverified",
    "quiet",
    "held",
    "unknown",
];
pub const LOOP_FIRED: &[&str] = &["healed", "not-held", "paged", "unverified"];
pub const LOOP_VERDICTS: &[&str] = &["false", "right"];

pub const LOOP_CATALOGUE: &[&str] = &[
    "autofold",
    "idle-seat",
    "incidents",
    "node-follow",
    "precompute-latch",
    "release-canary",
    "release-follow",
    "seat-health",
    "seat-wake",
    "sensors",
    "stack",
    "trunk-keeper",
];

#[derive(Clone, Debug)]
pub struct LoopsSettings {
    pub short_h: f64,
    pub long_days: f64,
    pub stale_multiple: f64,
    pub hand_join_s: f64,
    pub lock_wait: Duration,
    pub lock_poll: Duration,
}

impl Default for LoopsSettings {
    fn default() -> Self {
        Self {
            short_h: 24.0,
            long_days: 7.0,
            stale_multiple: 3.0,
            hand_join_s: 3600.0,
            lock_wait: crate::settings::OUTCOMES_LOCK_WAIT,
            lock_poll: crate::settings::OUTCOMES_LOCK_POLL,
        }
    }
}

impl LoopsSettings {
    pub fn horizon_s(&self) -> f64 {
        self.long_days * 86_400.0 + 3600.0
    }
}

pub fn kind_of(result: &str, applied: &str) -> &'static str {
    if result.starts_with("remedy failed")
        || result.starts_with("page undelivered")
        || result.starts_with("post undelivered")
        || result.contains("still RED")
    {
        return "not-held";
    }
    if result.starts_with("remedy started") {
        return "unverified";
    }
    if result.starts_with("UNKNOWN") {
        return "unknown";
    }
    if result.starts_with("not paged") || result.starts_with("not ") {
        return "quiet";
    }
    match applied {
        "healed" => "healed",
        "not-held" => "not-held",
        "paged" => "paged",
        "unverified" => "unverified",
        "quiet" => "quiet",
        "held" => "held",
        _ => "unknown",
    }
}

fn seat_episode(rest: &str) -> String {
    if let Some((seat, tail)) = rest.split_once('/') {
        return format!("{seat}|{tail}");
    }
    if let Some((seat, tail)) = rest.split_once('@') {
        return format!("{seat}|@{tail}");
    }
    format!("{rest}|")
}

fn extract_paged(result: &str) -> Vec<String> {
    let mut out = Vec::new();
    for needle in ["paged @", "paged ", "woke @"] {
        let mut s = result;
        while let Some(pos) = s.find(needle) {
            let after = &s[pos + needle.len()..];
            let name: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect();
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
            s = after;
        }
    }
    out
}

fn kernel_remedy_spec(remedy: &str) -> Option<(&'static str, &'static str, bool, &'static str)> {
    match remedy {
        "seat-health-page" => Some(("seat-health", "seat-health/", true, "paged")),
        "idle-seat-wake" => Some(("idle-seat", "idle-seat/", true, "unverified")),
        "stack-wake" => Some(("stack", "stack/", false, "paged")),
        "sensor-page" => Some(("sensors", "sensor/", false, "paged")),
        "incident-resume" => Some(("incidents", "", false, "unverified")),
        "keeper" => Some(("trunk-keeper", "fix-red/", false, "paged")),
        "page" => Some(("trunk-keeper", "attribute-red/", false, "paged")),
        "relaunch" => Some(("precompute-latch", "relaunch/", true, "unverified")),
        _ => None,
    }
}

pub fn decode_ledger_line(line: &str, now: f64, horizon_s: f64) -> Result<Vec<RawEvent>, String> {
    if line.trim().is_empty() {
        return Ok(Vec::new());
    }
    let row: Value = decode(line.as_bytes()).map_err(|e| e.to_string())?;
    let Some(obj) = row.as_object() else {
        return Ok(Vec::new());
    };
    if !py_eq_int(obj.get("v"), 1) {
        return Ok(Vec::new());
    }
    let at = py_float(obj.get("at")).filter(|t| t.is_finite()).ok_or("at: not a number to float()")?;
    if at < now - horizon_s {
        return Ok(Vec::new());
    }
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    let loop_name = obj.get("loop").and_then(Value::as_str).unwrap_or("");
    match kind {
        "outcome" => {
            let outcome = obj.get("outcome").and_then(Value::as_str).unwrap_or("");
            if !LOOP_OUTCOMES.contains(&outcome) {
                return Ok(Vec::new());
            }
            let ep = obj
                .get("episode")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing episode".to_string())?;
            Ok(vec![RawEvent {
                etype: "loop.outcome".into(),
                at,
                key: format!("{loop_name}/{ep}"),
                data: row,
            }])
        }
        "judged" => {
            let verdict = obj.get("verdict").and_then(Value::as_str).unwrap_or("");
            if !LOOP_VERDICTS.contains(&verdict) {
                return Ok(Vec::new());
            }
            let ep = obj
                .get("episode")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing episode".to_string())?;
            Ok(vec![RawEvent {
                etype: "loop.judged".into(),
                at,
                key: format!("{loop_name}/{ep}@{}", at as i64),
                data: row,
            }])
        }
        "hand" => {
            let target = obj.get("target").and_then(Value::as_str).unwrap_or("");
            Ok(vec![RawEvent {
                etype: "loop.hand".into(),
                at,
                key: format!("{loop_name}/{target}@{}", at as i64),
                data: row,
            }])
        }
        _ => Ok(Vec::new()),
    }
}

pub fn decode_kernel_line(line: &str, now: f64, horizon_s: f64) -> Result<Vec<RawEvent>, String> {
    if !line.contains("\"done\"") {
        return Ok(Vec::new());
    }
    let row: Value = decode(line.as_bytes()).map_err(|e| e.to_string())?;
    let Some(obj) = row.as_object() else {
        return Ok(Vec::new());
    };
    if obj.get("phase").and_then(Value::as_str) != Some("done") {
        return Ok(Vec::new());
    }
    let remedy = obj.get("remedy").and_then(Value::as_str).unwrap_or("");
    let Some((loop_name, prefix, is_seat, applied)) = kernel_remedy_spec(remedy) else {
        return Ok(Vec::new());
    };
    let oid = obj.get("id").and_then(Value::as_str).unwrap_or("");
    if !prefix.is_empty() && !oid.starts_with(prefix) {
        return Ok(Vec::new());
    }
    let at = py_float(obj.get("at")).filter(|t| t.is_finite()).ok_or("at: not a number to float()")?;
    if at < now - horizon_s {
        return Ok(Vec::new());
    }
    let result = obj.get("result").and_then(Value::as_str).unwrap_or("");
    let rest = &oid[prefix.len()..];
    let episode = if is_seat {
        seat_episode(rest)
    } else {
        rest.to_string()
    };
    let outcome = kind_of(result, applied);
    let short_res: String = result.chars().take(300).collect();
    let paged = extract_paged(result);
    Ok(vec![RawEvent {
        etype: "loop.outcome".into(),
        at,
        key: format!("{loop_name}/{episode}"),
        data: json!({
            "loop": loop_name,
            "episode": episode,
            "at": at,
            "outcome": outcome,
            "read": {"condition": oid},
            "did": format!("{remedy}: {short_res}"),
            "reread": Value::Null,
            "paged": paged,
            "from": "bones-outcomes.jsonl",
        }),
    }])
}

pub fn decode_decisions_line(
    line: &str,
    now: f64,
    horizon_s: f64,
) -> Result<Vec<RawEvent>, String> {
    let row: Value = decode(line.as_bytes()).map_err(|e| e.to_string())?;
    let Some(obj) = row.as_object() else {
        return Ok(Vec::new());
    };
    if obj.get("kind").and_then(Value::as_str) != Some("canary-rollback") {
        return Ok(Vec::new());
    }
    let Some(cand) = obj
        .get("candidate_sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(Vec::new());
    };
    let at = py_float(obj.get("epoch")).filter(|t| t.is_finite()).ok_or("epoch: not a number to float()")?;
    if at < now - horizon_s {
        return Ok(Vec::new());
    }
    let prev = obj
        .get("previous_sha")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let cand12: String = cand.chars().take(12).collect();
    let prev12: String = prev.chars().take(12).collect();
    Ok(vec![RawEvent {
        etype: "loop.outcome".into(),
        at,
        key: format!("release-canary/{cand}"),
        data: json!({
            "loop": "release-canary",
            "episode": cand,
            "at": at,
            "outcome": "healed",
            "read": {"condition": obj.get("why").cloned().unwrap_or(Value::Null)},
            "did": format!("rolled back {cand12} to {prev12}"),
            "reread": format!("the front selects {prev12}"),
            "paged": [],
            "from": "release-follow decisions.jsonl",
        }),
    }])
}

pub fn decode_journal_line(
    line: &str,
    now: f64,
    horizon_s: f64,
    machine: &str,
) -> Result<Vec<RawEvent>, String> {
    if !line.contains("\"flip-intent\"") {
        return Ok(Vec::new());
    }
    let row: Value = decode(line.as_bytes()).map_err(|e| e.to_string())?;
    let Some(obj) = row.as_object() else {
        return Ok(Vec::new());
    };
    if obj.get("action").and_then(Value::as_str) != Some("flip-intent") {
        return Ok(Vec::new());
    }
    if obj
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("production")
        != "production"
    {
        return Ok(Vec::new());
    }
    let Some(actor) = obj
        .get("actor")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty() && *a != machine)
    else {
        return Ok(Vec::new());
    };
    let ts_str = obj
        .get("ts")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing ts".to_string())?;
    let ts = UtcTimestamp::parse_iso_utc(ts_str).ok_or_else(|| format!("bad ts: {ts_str}"))?;
    let at = ts.as_unix_f64();
    if at < now - horizon_s {
        return Ok(Vec::new());
    }
    let verb = obj.get("verb").and_then(Value::as_str).unwrap_or("deploy");
    let loop_name = if verb == "rollback" {
        "release-canary"
    } else {
        "release-follow"
    };
    let commit = obj.get("commit").and_then(Value::as_str).unwrap_or("");
    let target: String = commit.chars().take(12).collect();
    Ok(vec![RawEvent {
        etype: "loop.hand".into(),
        at,
        key: format!("{loop_name}/{commit}@{}", at as i64),
        data: json!({
            "loop": loop_name,
            "act": format!("hand {verb}"),
            "target": target,
            "by": actor,
            "at": at,
        }),
    }])
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoopEpisode {
    pub first: f64,
    pub at: f64,
    pub outcome: String,
    pub read: Option<Value>,
    pub did: Option<String>,
    pub reread: Option<String>,
    pub paged: Vec<String>,
    pub from: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoopJudged {
    pub verdict: String,
    pub by: String,
    pub why: String,
    pub at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoopHand {
    pub at: f64,
    pub act: String,
    pub target: String,
    pub by: String,
    pub loop_name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopCounts {
    pub fired: usize,
    pub healed: usize,
    pub not_held: usize,
    pub paged: usize,
    pub unverified: usize,
    pub false_fires: usize,
    pub quiet: usize,
    pub held: usize,
    pub unknown: usize,
    pub hand: usize,
    pub episodes: usize,
}

#[derive(Clone, Debug, Default)]
pub struct LoopState {
    pub episodes: BTreeMap<String, BTreeMap<String, LoopEpisode>>,
    pub judged: BTreeMap<String, BTreeMap<String, LoopJudged>>,
    pub hands: BTreeMap<String, Vec<LoopHand>>,
    pub last: BTreeMap<String, f64>,
    pub pruned: f64,
}

impl LoopState {
    pub fn apply(&mut self, ev: &BusEvent, horizon_s: f64) {
        let Some(d) = ev.data.as_object() else {
            return;
        };
        let loop_name = d
            .get("loop")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match ev.etype.as_str() {
            "loop.outcome" => {
                let Some(ep_id) = d.get("episode").and_then(Value::as_str) else {
                    return;
                };
                let eps = self.episodes.entry(loop_name.clone()).or_default();
                let replace = eps.get(ep_id).is_none_or(|prev| ev.at >= prev.at);
                if replace {
                    let first = eps.get(ep_id).map_or(ev.at, |p| p.first);
                    let paged = d
                        .get("paged")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    eps.insert(
                        ep_id.to_string(),
                        LoopEpisode {
                            first,
                            at: ev.at,
                            outcome: d
                                .get("outcome")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_string(),
                            read: d.get("read").cloned(),
                            did: d.get("did").and_then(Value::as_str).map(str::to_owned),
                            reread: d.get("reread").and_then(Value::as_str).map(str::to_owned),
                            paged,
                            from: d
                                .get("from")
                                .and_then(Value::as_str)
                                .unwrap_or("loop")
                                .to_string(),
                        },
                    );
                } else if let Some(prev) = eps.get_mut(ep_id) {
                    prev.first = prev.first.min(ev.at);
                }
                let entry = self.last.entry(loop_name).or_insert(0.0);
                if ev.at > *entry {
                    *entry = ev.at;
                }
            }
            "loop.judged" => {
                let Some(ep_id) = d.get("episode").and_then(Value::as_str) else {
                    return;
                };
                let verdict = d
                    .get("verdict")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.judged.entry(loop_name).or_default().insert(
                    ep_id.to_string(),
                    LoopJudged {
                        verdict,
                        by: d
                            .get("by")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        why: d
                            .get("why")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        at: ev.at,
                    },
                );
            }
            "loop.hand" => {
                let act = d
                    .get("act")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let target = d
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let by = d
                    .get("by")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let seen = self.hands.entry(loop_name.clone()).or_default();
                let key_ms = (ev.at * 1000.0).round() as i64;
                let tail_start = seen.len().saturating_sub(50);
                let dup = seen[tail_start..].iter().any(|h| {
                    (h.at * 1000.0).round() as i64 == key_ms && h.act == act && h.target == target
                });
                if !dup {
                    seen.push(LoopHand {
                        at: ev.at,
                        act,
                        target,
                        by,
                        loop_name,
                    });
                }
            }
            _ => {}
        }
        if ev.at - self.pruned > 3600.0 {
            self.pruned = ev.at;
            let cut = ev.at - horizon_s;
            for eps in self.episodes.values_mut() {
                eps.retain(|_, ep| ep.at >= cut);
            }
            for hs in self.hands.values_mut() {
                hs.retain(|h| h.at >= cut);
            }
        }
    }

    pub fn verdict(&self, loop_name: &str, episode: &str) -> Option<&LoopJudged> {
        let judged = self.judged.get(loop_name)?;
        if let Some(j) = judged.get(episode) {
            return Some(j);
        }
        for (name, j) in judged {
            if name.len() >= 7 && episode.starts_with(name.as_str()) {
                return Some(j);
            }
        }
        None
    }

    pub fn hand_owner<'a>(&'a self, h: &'a LoopHand, join_s: f64) -> &'a str {
        let prefix = format!("{}|", h.target);
        let mut best: Option<(f64, &str)> = None;
        for (loop_name, eps) in &self.episodes {
            for (name, ep) in eps {
                if name.starts_with(&prefix)
                    && h.at - join_s <= ep.first
                    && ep.first <= h.at
                    && best.is_none_or(|(t, _)| ep.first > t)
                {
                    best = Some((ep.first, loop_name.as_str()));
                }
            }
        }
        best.map_or(h.loop_name.as_str(), |(_, l)| l)
    }

    pub fn counts(&self, loop_name: &str, since: f64, join_s: f64) -> LoopCounts {
        let mut out = LoopCounts::default();
        if let Some(eps) = self.episodes.get(loop_name) {
            for (name, ep) in eps {
                if ep.at < since {
                    continue;
                }
                out.episodes += 1;
                let verdict = self.verdict(loop_name, name);
                if LOOP_FIRED.contains(&ep.outcome.as_str()) {
                    out.fired += 1;
                    if verdict.is_some_and(|v| v.verdict == "false") {
                        out.false_fires += 1;
                    } else {
                        match ep.outcome.as_str() {
                            "healed" => out.healed += 1,
                            "not-held" => out.not_held += 1,
                            "paged" => out.paged += 1,
                            "unverified" => out.unverified += 1,
                            _ => {}
                        }
                    }
                } else {
                    match ep.outcome.as_str() {
                        "quiet" => out.quiet += 1,
                        "held" => out.held += 1,
                        "unknown" => out.unknown += 1,
                        _ => {}
                    }
                }
            }
        }
        out.hand = self
            .hands
            .values()
            .flatten()
            .filter(|h| h.at >= since && self.hand_owner(h, join_s) == loop_name)
            .count();
        out
    }
}

fn valid_loop_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_episode_id(s: &str) -> bool {
    (3..=200).contains(&s.len())
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b'|' | b':' | b'@' | b'/' | b'-')
        })
}

/// Append one JSON row to `<global_dir>/.state/loop-outcomes.jsonl` via the single kernel outcome writer.
pub fn append_loop_row(
    global_dir: &Path,
    row: &Value,
    settings: &LoopsSettings,
) -> Result<(), String> {
    let path = global_dir.join(".state").join(LOOP_LEDGER);
    crate::kernel::append(&path, row, (settings.lock_wait, settings.lock_poll))
        .map_err(|e| e.to_string())
}

pub fn serve_judge(
    global_dir: &Path,
    by: Option<&str>,
    args: &[String],
    at: f64,
    settings: &LoopsSettings,
) -> (Vec<String>, i32) {
    let usage = "usage: fleet heal judge LOOP EPISODE false|right --why TEXT\n  Mark one loop episode as a false fire (the loop acted on a healthy system) or as right. EPISODE is the id `fleet q loops --episodes` prints (a commit may be named by 7+ leading characters).";
    let (head, why) = match args.iter().position(|a| a == "--why") {
        Some(i) => (&args[..i], args[i + 1..].join(" ").trim().to_string()),
        None => (args, String::new()),
    };
    if head.len() != 4
        || head[0] != "judge"
        || why.is_empty()
        || !LOOP_VERDICTS.contains(&head[3].as_str())
        || !valid_loop_name(&head[1])
        || !valid_episode_id(&head[2])
    {
        return (vec![usage.to_string()], 2);
    }
    let by = by.filter(|s| !s.is_empty());
    let why_capped: String = why.chars().take(600).collect();
    let row = json!({
        "v": 1,
        "kind": "judged",
        "loop": head[1],
        "episode": head[2],
        "at": at,
        "verdict": head[3],
        "by": by.unwrap_or(""),
        "why": why_capped,
    });
    if append_loop_row(global_dir, &row, settings).is_err() {
        return (
            vec!["fleet heal judge: NOT RECORDED (see the resident's log); nothing was marked".into()],
            1,
        );
    }
    (
        vec![format!(
            "fleet heal judge: {} {} marked {} by {}: {}",
            head[1],
            head[2],
            head[3],
            by.unwrap_or("?"),
            why
        )],
        0,
    )
}

#[derive(Clone, Debug, Default)]
pub struct ProbeReading {
    pub last_at: Option<f64>,
    pub every_s: Option<f64>,
    pub why: Option<String>,
    pub has_spec: bool,
    /// The registry drop answer (`Registration::dropped`: divergence and the owner's words) when the owner dropped this
    /// loop's pass; its silence is the owner's decision, never "PROBE NOT RUNNING".
    pub dropped: Option<String>,
}

/// Whole seconds under two minutes, else the largest whole unit ([`fleetd_infra::time::ago_words`]).
fn format_ago(now: f64, at: f64) -> String {
    let diff = (now - at).max(0.0);
    if diff < 120.0 {
        format!("{}s", diff as u64)
    } else {
        fleetd_infra::time::ago_words(diff)
    }
}

fn format_loop_row(loop_name: &str, window: &str, c: &LoopCounts, clock: &str) -> String {
    if c.episodes == 0 && c.hand == 0 {
        format!(
            "  {:<16} {:<6} {:>6} {:>6} {:>8} {:>5} {:>10} {:>5} {:>5} {:>5} {:>7}  {}",
            loop_name, window, "UNREAD", "-", "-", "-", "-", "-", "-", "-", "-", clock
        )
    } else {
        format!(
            "  {:<16} {:<6} {:>6} {:>6} {:>8} {:>5} {:>10} {:>5} {:>5} {:>5} {:>7}  {}",
            loop_name,
            window,
            c.fired,
            c.healed,
            c.not_held,
            c.paged,
            c.unverified,
            c.false_fires,
            c.quiet,
            c.held,
            c.hand,
            clock
        )
    }
}

pub fn query_loops(
    state: &LoopState,
    probes: &BTreeMap<String, ProbeReading>,
    args: &[String],
    now: f64,
    settings: &LoopsSettings,
) -> Vec<String> {
    let mut names: BTreeSet<String> = LOOP_CATALOGUE.iter().map(|s| (*s).to_string()).collect();
    names.extend(state.episodes.keys().cloned());
    names.extend(state.hands.keys().cloned());

    let mut lead = Vec::new();
    let mut rest = Vec::new();
    let mut silent = Vec::new();
    for loop_name in &names {
        let p = probes.get(loop_name);
        let dropped = p.and_then(|pr| pr.dropped.as_deref());
        let (clock, stale) = match p {
            Some(pr) => match pr.last_at {
                Some(last) => {
                    let every_str = pr
                        .every_s
                        .map(|e| format!(" (every {})", format_ago(e, 0.0)))
                        .unwrap_or_default();
                    let stale = pr
                        .every_s
                        .is_some_and(|e| e > 0.0 && now - last > settings.stale_multiple * e);
                    (format!("{} ago{every_str}", format_ago(now, last)), stale)
                }
                None => (
                    format!(
                        "UNREAD: {}",
                        pr.why
                            .as_deref()
                            .unwrap_or("no probe clock is known for this loop")
                    ),
                    pr.has_spec,
                ),
            },
            None => (
                "UNREAD: no probe clock is known for this loop".to_string(),
                false,
            ),
        };
        if let Some(answer) = dropped {
            // The owner dropped this loop's pass (ledger status drop, Registration::dropped): its silence is his
            // decision, not a stale probe. The registry's drop answer stands in place of PROBE NOT RUNNING; the loop's
            // history and judgments stay in the rows and episodes below.
            lead.push(format!(
                "  PROBE DROPPED: {loop_name}: {answer}; its silence is the owner's decision, not a missing probe"
            ));
            rest.push(format_loop_row(
                loop_name,
                &format!("{}h", settings.short_h),
                &state.counts(loop_name, now - settings.short_h * 3600.0, settings.hand_join_s),
                &format!("dropped: {answer}"),
            ));
            rest.push(format_loop_row(
                "",
                &format!("{}d", settings.long_days),
                &state.counts(loop_name, now - settings.long_days * 86_400.0, settings.hand_join_s),
                "",
            ));
            // A dropped pass is the owner's decision, not a loop "writing no outcome rows yet": it stays out of silent.
            continue;
        }
        if stale {
            lead.push(format!(
                "  PROBE NOT RUNNING: {loop_name}: {clock}; its silence is not health"
            ));
        }
        let short_c =
            state.counts(loop_name, now - settings.short_h * 3600.0, settings.hand_join_s);
        let long_c = state.counts(
            loop_name,
            now - settings.long_days * 86_400.0,
            settings.hand_join_s,
        );
        rest.push(format_loop_row(
            loop_name,
            &format!("{}h", settings.short_h),
            &short_c,
            &clock,
        ));
        rest.push(format_loop_row(
            "",
            &format!("{}d", settings.long_days),
            &long_c,
            "",
        ));
        if LOOP_CATALOGUE.contains(&loop_name.as_str()) && !state.last.contains_key(loop_name) {
            silent.push(loop_name.clone());
        }
    }
    let mut out = vec![
        "loops (each reads a condition, applies its remedy, re-reads, pages when it did not hold; rules and checks are rated above): episodes per window; fired = healed + not held + paged + unverified + false; healed = re-read held, no hand, not judged false; unverified = remedy applied, no re-read recorded; UNREAD = no outcome row, never 0".to_string(),
    ];
    out.extend(lead);
    out.push(format!(
        "  {:<16} {:<6} {:>6} {:>6} {:>8} {:>5} {:>10} {:>5} {:>5} {:>5} {:>7}  {}",
        "loop",
        "window",
        "fired",
        "healed",
        "not held",
        "paged",
        "unverified",
        "false",
        "quiet",
        "held",
        "by hand",
        "last probe"
    ));
    out.extend(rest);
    if !silent.is_empty() {
        out.push(format!("  writing no outcome rows yet: {}", silent.join(", ")));
    }
    if args.iter().any(|a| a == "--episodes") {
        out.push("episodes, newest first:".to_string());
        let cut = now - settings.long_days * 86_400.0;
        let mut rows: Vec<(f64, &str, &str, &LoopEpisode)> = state
            .episodes
            .iter()
            .flat_map(|(l, eps)| {
                eps.iter()
                    .filter(move |(_, ep)| ep.at >= cut)
                    .map(move |(n, ep)| (ep.at, l.as_str(), n.as_str(), ep))
            })
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (at, loop_name, name, ep) in rows.into_iter().take(40) {
            let short_name: String = name.chars().take(40).collect();
            let judged = match state.verdict(loop_name, name) {
                Some(v) => format!(" JUDGED {} by {} ({})", v.verdict, v.by, v.why),
                None => String::new(),
            };
            let cond = ep
                .read
                .as_ref()
                .and_then(|r| {
                    r.get("condition")
                        .or_else(|| r.get("reading"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("?");
            let did = ep.did.as_deref().unwrap_or("-");
            let paged = if ep.paged.is_empty() {
                String::new()
            } else {
                format!("; paged {}", ep.paged.join(", "))
            };
            out.push(format!(
                "  {} {} {} {}{}: {}; {}{}",
                clock_hm(Some(at)),
                loop_name,
                short_name,
                ep.outcome,
                judged,
                cond,
                did,
                paged
            ));
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
enum ProbeSpec {
    Pass(&'static str),
    Tick(&'static str),
    File {
        /// Beside the live release link (the release follower's estate), else under the fab home.
        beside_live: bool,
        path: &'static str,
        field: &'static str,
        every_setting: &'static str,
    },
    Unknown,
}

fn catalogue_probe(name: &str) -> ProbeSpec {
    match name {
        "autofold" => ProbeSpec::Pass("autofold"),
        "release-canary" | "release-follow" => ProbeSpec::File {
            beside_live: true,
            path: fleetd_infra::release_flips::STATE,
            field: "/last/at",
            every_setting: "releasefollow.every",
        },
        "node-follow" => ProbeSpec::File {
            beside_live: false,
            path: ".state/release-follow/nodes.json",
            field: "/epoch",
            every_setting: "releasefollow.every",
        },
        "seat-wake" => ProbeSpec::Tick("seat-wake"),
        "seat-health" => ProbeSpec::Tick("seat-health"),
        "idle-seat" => ProbeSpec::Tick("idle-seat"),
        "stack" => ProbeSpec::Tick("stack-hub"),
        "sensors" => ProbeSpec::Tick("sensors"),
        "incidents" => ProbeSpec::Pass("incidents"),
        "precompute-latch" => ProbeSpec::Tick("latch"),
        _ => ProbeSpec::Unknown,
    }
}

fn parse_setting_secs(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return n.is_finite().then_some(n);
    }
    let s = v.as_str()?.trim();
    if let Some(n) = s.strip_suffix('s') {
        n.trim().parse::<f64>().ok()
    } else if let Some(n) = s.strip_suffix('m') {
        n.trim().parse::<f64>().ok().map(|x| x * 60.0)
    } else if let Some(n) = s.strip_suffix('h') {
        n.trim().parse::<f64>().ok().map(|x| x * 3600.0)
    } else if let Some(n) = s.strip_suffix('d') {
        n.trim().parse::<f64>().ok().map(|x| x * 86_400.0)
    } else {
        s.parse::<f64>().ok()
    }
}

/// Short rating window in hours for `fleet q loops`.
const LOOPS_SHORT_H: f64 = 24.0;
/// Long rating window in days for `fleet q loops`.
const LOOPS_LONG_DAYS: f64 = 7.0;
/// Multiple of loop cadence before a quiet loop reads stale.
const LOOPS_STALE_MULTIPLE: f64 = 3.0;
/// Seconds within which hand-run events join an automated loop run.
const LOOPS_HAND_JOIN_S: f64 = 3600.0;

/// Build loop rating settings with the shipped constants and lock timing.
pub fn settings_from(
    _values: &Map<String, Value>,
    (lock_wait, lock_poll): (Duration, Duration),
) -> LoopsSettings {
    LoopsSettings {
        short_h: LOOPS_SHORT_H,
        long_days: LOOPS_LONG_DAYS,
        stale_multiple: LOOPS_STALE_MULTIPLE,
        hand_join_s: LOOPS_HAND_JOIN_S,
        lock_wait,
        lock_poll,
    }
}

/// Current unix user name from the environment (`USER` / `LOGNAME`).
pub fn machine_user(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    env("USER")
        .or_else(|| env("LOGNAME"))
        .filter(|u| !u.is_empty())
}

/// On-demand `fleet q loops` reader that folds the four loop records on read without waking the clock at rest.
#[derive(Clone, Debug)]
pub struct Loops {
    global: PathBuf,
    fab: Option<PathBuf>,
    /// What the start read, which the loop tails folded under (their horizon is its `long_days`).
    settings: LoopsSettings,
    live: Option<crate::settings::Live>,
    /// The ratings the loop tails fold (`crate::tails`); None while self-healing is not mounted (`heal.enabled`).
    fold: Option<crate::tails::Fold>,
}

impl Loops {
    pub fn new(
        global: PathBuf,
        fab: Option<PathBuf>,
        settings: LoopsSettings,
        fold: Option<crate::tails::Fold>,
    ) -> Self {
        Self {
            global,
            fab,
            settings,
            live: None,
            fold,
        }
    }

    /// Answer under the settings as the file stands at each question.
    pub fn live(mut self, live: crate::settings::Live) -> Self {
        self.live = Some(live);
        self
    }

    pub fn global(&self) -> &Path {
        &self.global
    }

    /// The settings now. `long_days` narrows at once and widens at the next start: the tails read no row further back.
    pub fn settings(&self) -> LoopsSettings {
        let Some(live) = &self.live else { return self.settings.clone() };
        let now = live.now();
        let mut s = settings_from(&now.values, (crate::settings::OUTCOMES_LOCK_WAIT, crate::settings::OUTCOMES_LOCK_POLL));
        s.long_days = s.long_days.min(self.settings.long_days);
        s
    }

    fn read_probe(
        &self,
        spec: ProbeSpec,
        values: &Map<String, Value>,
        ticks: Option<&BTreeMap<String, Option<f64>>>,
        regs: &[Registration],
    ) -> ProbeReading {
        match spec {
            ProbeSpec::Unknown => ProbeReading {
                last_at: None,
                every_s: None,
                why: Some("no probe clock is known for this loop".to_string()),
                has_spec: false,
                dropped: None,
            },
            ProbeSpec::Pass(name) => {
                let id = format!("timer:pass:{name}");
                if let Some(answer) = regs.iter().find(|r| r.id == id).and_then(Registration::dropped) {
                    return ProbeReading {
                        last_at: None,
                        every_s: None,
                        why: None,
                        has_spec: true,
                        dropped: Some(answer),
                    };
                }
                ProbeReading {
                    last_at: None,
                    every_s: None,
                    why: Some(format!("no timed pass {name} is registered in this resident")),
                    has_spec: true,
                    dropped: None,
                }
            }
            ProbeSpec::Tick(name) => {
                let id = format!("timer:kernel:tick:{name}");
                let Some(last) = ticks.and_then(|t| t.get(&id)) else {
                    return ProbeReading {
                        last_at: None,
                        every_s: None,
                        why: Some(format!("no kernel source {name} is mounted")),
                        has_spec: true,
                        dropped: None,
                    };
                };
                let every = regs
                    .iter()
                    .find(|r| r.id == id)
                    .and_then(|r| r.interval_setting.as_deref())
                    .and_then(|key| values.get(key))
                    .and_then(parse_setting_secs);
                match (last, every) {
                    (Some(l), Some(e)) => ProbeReading {
                        last_at: Some(*l),
                        every_s: Some(e),
                        why: None,
                        has_spec: true,
                        dropped: None,
                    },
                    _ => ProbeReading {
                        last_at: None,
                        every_s: every,
                        why: Some("its source has not polled yet".to_string()),
                        has_spec: true,
                        dropped: None,
                    },
                }
            }
            ProbeSpec::File {
                beside_live,
                path,
                field,
                every_setting,
            } => {
                let every = values.get(every_setting).and_then(parse_setting_secs);
                let link = crate::threads::settings_from(values.clone())("bones.threads.release_link");
                let live = link.as_ref().and_then(Value::as_str).map(|raw| crate::threads::expand(raw, &self.global, self.fab.as_deref()));
                let root = if beside_live { live.as_deref().and_then(Path::parent) } else { self.fab.as_deref() };
                let Some(root) = root else {
                    return ProbeReading {
                        last_at: None,
                        every_s: every,
                        why: Some("no home of its record is known".to_string()),
                        has_spec: true,
                        dropped: None,
                    };
                };
                let where_ = root.join(path);
                match fleetd_infra::fs::read_regular(&where_).and_then(|b| {
                    decode::<Value>(&b).map_err(|e| std::io::Error::other(e.to_string()))
                }) {
                    Ok(doc) => match doc.pointer(field).and_then(Value::as_f64) {
                        Some(epoch) => ProbeReading {
                            last_at: Some(epoch),
                            every_s: every,
                            why: None,
                            has_spec: true,
                            dropped: None,
                        },
                        None => ProbeReading {
                            last_at: None,
                            every_s: every,
                            why: Some(format!("{}: no {field}", where_.display())),
                            has_spec: true,
                            dropped: None,
                        },
                    },
                    Err(e) => ProbeReading {
                        last_at: None,
                        every_s: every,
                        why: Some(format!("{} unread: {e}", where_.display())),
                        has_spec: true,
                        dropped: None,
                    },
                }
            }
        }
    }

    pub fn query(
        &self,
        values: &Map<String, Value>,
        ticks: Option<&BTreeMap<String, Option<f64>>>,
        regs: &[Registration],
        args: &[String],
        now: f64,
    ) -> Option<Vec<String>> {
        let fold = self.fold.as_ref()?;
        let mut probes = BTreeMap::new();
        for &name in LOOP_CATALOGUE {
            probes.insert(
                name.to_string(),
                self.read_probe(catalogue_probe(name), values, ticks, regs),
            );
        }
        let state = crate::clock::hold(fold);
        Some(query_loops(&state, &probes, args, now, &self.settings()))
    }
}

impl Loops {
    /// The loop ratings fold the tails keep, when mounted.
    pub fn fold(&self) -> Option<crate::tails::Fold> {
        self.fold.clone()
    }
}

impl LoopState {
    /// Entries and a byte floor for the census: each loop's episodes and judgements (their values by size alone) and hands.
    pub fn census(&self) -> (usize, u64) {
        use fleetd_infra::heap::{shallow_tree, shallow_vec, HeapSize};
        let nested = |m: &BTreeMap<String, BTreeMap<String, LoopEpisode>>| m.iter().map(|(k, v)| k.heap_bytes() + shallow_tree(v)).sum::<usize>();
        let judged: usize = self.judged.iter().map(|(k, v)| k.heap_bytes() + shallow_tree(v)).sum();
        let hands: usize = self.hands.iter().map(|(k, v)| k.heap_bytes() + shallow_vec(v)).sum();
        let entries = self.episodes.values().map(BTreeMap::len).sum::<usize>()
            + self.judged.values().map(BTreeMap::len).sum::<usize>()
            + self.hands.values().map(Vec::len).sum::<usize>();
        (entries, (nested(&self.episodes) + judged + hands + self.last.heap_bytes()) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn read_probe_refuses_symlink_file_and_reads_regular() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!(
            "fleetd-bones-ratings-probe-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let global = tmp.join("global");
        let fab = tmp.join("fab");
        let dir = global.join("estate");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&dir).unwrap();

        let outside = tmp.join("outside.json");
        std::fs::write(&outside, r#"{"last": {"at": 1700000123}}"#).unwrap();

        let probe_file = dir.join("follow-state.json");
        symlink(&outside, &probe_file).unwrap();

        let loops = Loops::new(global, Some(fab), LoopsSettings::default(), None);
        let values = Map::from_iter([("bones.threads.release_link".to_owned(), Value::from("{global}/estate/live"))]);

        // Symlink must be refused (fail closed), never followed to read `outside.json`.
        let sym = loops.read_probe(catalogue_probe("release-follow"), &values, None, &[]);
        assert!(
            sym.last_at.is_none(),
            "symlink probe file must be refused, got {sym:?}"
        );
        assert!(
            sym.why.as_deref().is_some_and(|w| w.contains("unread")),
            "symlink refusal must report unread reason, got {sym:?}"
        );

        // Directory at the probe path must also report unread.
        std::fs::remove_file(&probe_file).unwrap();
        std::fs::create_dir(&probe_file).unwrap();
        let dir_read = loops.read_probe(catalogue_probe("release-follow"), &values, None, &[]);
        assert!(
            dir_read.last_at.is_none(),
            "directory probe path must be refused, got {dir_read:?}"
        );
        assert!(
            dir_read.why.as_deref().is_some_and(|w| w.contains("unread")),
            "directory refusal must report unread reason, got {dir_read:?}"
        );

        // Regular file must succeed.
        std::fs::remove_dir(&probe_file).unwrap();
        std::fs::write(&probe_file, r#"{"last": {"at": 1700000123}}"#).unwrap();
        let ok = loops.read_probe(catalogue_probe("release-follow"), &values, None, &[]);
        assert_eq!(ok.last_at, Some(1700000123.0));
        assert!(ok.why.is_none(), "regular file must have no error: {ok:?}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_probe_pass_uses_the_registry_drop_answer_for_autofold() {
        let regs = crate::registry::registrations().expect("duty5 ledger reads");
        let tmp = std::env::temp_dir().join(format!("fleetd-bones-ratings-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let loops = Loops::new(tmp.clone(), None, LoopsSettings::default(), None);
        let values = Map::new();

        // The owner dropped timer:pass:autofold: the probe carries the registry's drop answer, never a stale clock.
        let dropped = loops.read_probe(catalogue_probe("autofold"), &values, None, &regs);
        assert!(dropped.last_at.is_none());
        let answer = dropped.dropped.as_deref().expect("autofold probe carries the registry drop answer");
        assert!(answer.contains("drop-autofold") && answer.contains("owner 2026-12-05"), "{answer}");

        // query_loops renders that answer in place of PROBE NOT RUNNING while the loop's history stays in the rows.
        let state = LoopState::default();
        let mut probes = BTreeMap::new();
        probes.insert("autofold".to_string(), dropped.clone());
        let lines = query_loops(&state, &probes, &[], 1_700_000_000.0, &LoopsSettings::default());
        assert!(lines.iter().any(|l| l.contains("PROBE DROPPED: autofold: divergence drop-autofold")), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("PROBE NOT RUNNING: autofold")), "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("  autofold ")), "the loop still has its row: {lines:?}");
        // An empty ledger with only the dropped autofold probe prints no "writing no outcome rows yet: autofold" line.
        assert!(
            !lines.iter().any(|l| l.contains("writing no outcome rows yet") && l.contains("autofold")),
            "a dropped pass is not reported as writing no outcome rows: {lines:?}"
        );
        // A mounted, not-dropped loop on the same empty ledger still is.
        let mut with_live = probes.clone();
        with_live.insert(
            "seat-wake".to_string(),
            ProbeReading { last_at: Some(1_700_000_000.0), every_s: Some(60.0), why: None, has_spec: true, dropped: None },
        );
        let lines = query_loops(&state, &with_live, &[], 1_700_000_000.0, &LoopsSettings::default());
        assert!(
            lines.iter().any(|l| l.contains("writing no outcome rows yet:") && l.contains("seat-wake") && !l.contains("autofold")),
            "a non-dropped loop still names itself as writing no outcome rows: {lines:?}"
        );

        // A pass that is not dropped keeps the ordinary probe reading.
        let incidents = loops.read_probe(catalogue_probe("incidents"), &values, None, &regs);
        assert!(incidents.dropped.is_none(), "{incidents:?}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
