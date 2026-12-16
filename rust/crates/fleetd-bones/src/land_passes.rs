//! Gen5 Duty 5 (`fleetd-bones`) Slice C3: land, landfact, landphases, pushes, and receipts passes.

use crate::clock::{Body, Ctx, Input, Mount, Outcome};
use crate::kernel::secs;
use crate::work_passes::{clock_day_hm, format_span};
use crate::Bones;
use fleetd_infra::json::{decode, py_eq_int, py_float};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Duty 4's measured checkout as duty 5's self-healing reads it (gen3 fleetd/bones/live.py `healing`): the keeper's judge
/// logs (`keeper-logs`), the land ledger (`land-cost`), the code that runs (`presence`, read through `git` at
/// `present_ref`). Duty 4 resolves it (fleetd-gates watch.rs `measured`); the front binds it here (`Bones::bind_measured`).
#[derive(Clone)]
pub struct Checkout {
    pub repo: PathBuf,
    pub trunk_ref: String,
    /// The commit whose code runs: this release's own sha, else `trunk_ref`.
    pub present_ref: String,
    /// `<repo state>/.state/trunk-keeper`: one `<sha12>-<at>.log` per judge pass.
    pub keeper_logs: PathBuf,
    /// `<repo state>/.state/landfast/lands.jsonl`: one row per land, its `cost`.
    pub land_ledger: PathBuf,
    /// git in `repo` under `bones.read_timeout_s`: the answer (exit code, stdout, stderr), or why it could not run.
    pub git: GitRun,
}

/// One git call's answer: exit code (-1 when git did not run or ran past its bound), stdout and stderr — gen3's
/// `subprocess.run` result the heal readers treat as `CalledProcessError.returncode` on a nonzero exit.
#[derive(Clone, Debug)]
pub struct GitAnswer {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// git in a repo: its answer, or why it could not run at all.
pub type GitRun = Arc<dyn Fn(&[&str]) -> Result<GitAnswer, String> + Send + Sync>;

/// The measured checkout read at each call: Err says why it has not resolved (yet).
pub type Measured = Arc<dyn Fn() -> Result<Checkout, String> + Send + Sync>;

const DAY_S: f64 = 86_400.0;

fn valid_timestamp(v: f64) -> bool { v.is_finite() && v > 0.0 }

fn is_hex_str(s: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn is_sha40(s: &str) -> bool { is_hex_str(s, 40, 40) }
pub(crate) fn is_sha64(s: &str) -> bool { is_hex_str(s, 64, 64) }

fn flag_f64(args: &[String], name: &str, default: f64) -> f64 {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|s| s.parse::<f64>().ok()).unwrap_or(default)
}

fn format_compact_f64(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 { format!("{}", v.round() as i64) } else { format!("{v}") }
}

// 1. land (fleetd/bones/land.py)
/// Extract `(?:into |branch ')((?:wt|lane)/[A-Za-z0-9._/-]+)` from a commit subject.
pub fn lane_in(subject: &str) -> Option<String> {
    for prefix in ["into ", "branch '"] {
        let mut rest = subject;
        while let Some(pos) = rest.find(prefix) {
            let after = &rest[pos + prefix.len()..];
            if after.starts_with("wt/") || after.starts_with("lane/") {
                let end = after.bytes().take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-')).count();
                if end > 3 { return Some(after[..end].to_string()); }
            }
            rest = &rest[pos + prefix.len()..];
        }
    }
    None
}

pub fn lane_of(subjects: &[String]) -> Option<String> { subjects.iter().find_map(|s| lane_in(s)) }

pub fn pct(xs: &[f64], q: f64) -> Option<f64> {
    if xs.is_empty() { return None; }
    let mut s = xs.to_vec();
    s.sort_by(f64::total_cmp);
    let idx = ((s.len() - 1) as f64 * q).round() as usize;
    s.get(idx.min(s.len() - 1)).copied()
}

pub fn median(xs: &[f64]) -> Option<f64> {
    if xs.is_empty() { return None; }
    let mut s = xs.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    Some(if n % 2 == 1 { s[n / 2] } else { (s[n / 2 - 1] + s[n / 2]) / 2.0 })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LandCommit {
    pub sha: String, pub author_at: Option<f64>, pub session: Option<String>,
    #[serde(default)] pub sessions: Vec<String>, pub model: Option<String>,
    #[serde(default)] pub models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LandRow {
    pub at: f64, #[serde(default)] pub landed_at: f64, pub old: Option<String>, pub new: String, pub kind: String, pub n: usize,
    pub ref_name: Option<String>, pub forward: Option<bool>, pub lane: Option<String>,
    pub latency_s: Option<f64>, pub call_s: Option<f64>, pub call_at: Option<f64>, pub first_at: Option<f64>,
    pub commits: Vec<LandCommit>, pub session: Option<String>, pub sessions: Vec<String>,
    pub model: Option<String>, pub models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReleaseFlip { pub commit: String, pub at: f64, pub last: f64, pub action: Option<String> }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReleaseBehind { pub commit: String, pub n: Option<usize>, pub since: Option<f64> }

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LandsState {
    pub lands: Vec<LandRow>, pub seen: BTreeMap<String, f64>, pub release: Option<ReleaseFlip>,
    pub flip: Option<ReleaseFlip>, pub arrived: BTreeMap<String, f64>, pub arrived_ref: Option<String>,
    pub behind: Option<ReleaseBehind>, pub called: BTreeMap<String, f64>,
    #[serde(default)] pub pushed: BTreeMap<String, f64>,
}

pub enum LandEvent {
    Called { tip: String, started: f64, pushed_at: Option<f64> },
    ReleaseFlipped { commit: String, at: f64, action: Option<String> },
    Pushed {
        key: String, at: f64, observed_at: Option<f64>, old: Option<String>, new: String, kind: String,
        ref_name: Option<String>, forward: Option<bool>, lane: Option<String>, commits: Vec<LandCommit>,
    },
}

/// gen3 fleetd/landmeter.py `landed_at`: when a move of main landed. A `push` line of the measured clone's reflog is
/// the push itself; a non-`push` line (e.g. `fetch` from another clone) is an upper bound, so substitute the run
/// record's `pushed_ts` when valid and `<= seen` (ignoring `pushed > seen`).
pub fn landed_at(kind: &str, seen: f64, pushed: Option<f64>) -> f64 {
    if kind != "push" {
        if let Some(p) = pushed.filter(|&p| valid_timestamp(p) && valid_timestamp(seen) && p <= seen) {
            return p;
        }
    }
    seen
}

fn call_s(at: f64, started: Option<f64>) -> Option<f64> {
    let st = started?;
    (valid_timestamp(at) && at >= st).then_some(at - st)
}

/// gen3 fleetd/bones/land.py `_time_land`: set a land row's `landed_at` and its two latencies from it, keeping `at` as
/// the reflog line's own observation time for release and keeper duties.
fn time_land(row: &mut LandRow, pushed: Option<f64>, started: Option<f64>) {
    row.landed_at = landed_at(&row.kind, row.at, pushed);
    row.latency_s = row.first_at.map(|f| row.landed_at - f);
    row.call_s = call_s(row.landed_at, started);
    row.call_at = row.call_s.and(started);
}

fn land_attribution(commits: &[LandCommit]) -> (Option<String>, Vec<String>, Option<String>, Vec<String>) {
    let compute = |get_one: fn(&LandCommit) -> Option<&str>, get_many: fn(&LandCommit) -> &[String]| {
        let (mut vals, mut unknown) = (BTreeSet::new(), false);
        for c in commits {
            let mut found: Vec<&str> = get_many(c).iter().map(String::as_str).collect();
            if let Some(one) = get_one(c) { found.push(one); }
            if found.is_empty() || found.contains(&"UNKNOWN") { unknown = true; }
            for v in found { if v != "UNKNOWN" { vals.insert(v.to_string()); } }
        }
        let mut all: Vec<String> = vals.into_iter().collect();
        let single = (all.len() == 1 && !unknown).then(|| all[0].clone());
        if unknown { all.push("UNKNOWN".into()); }
        (single, all)
    };
    let (session, sessions) = compute(|c| c.session.as_deref(), |c| &c.sessions);
    let (model, models) = compute(|c| c.model.as_deref(), |c| &c.models);
    (session, sessions, model, models)
}

fn row_carries(row: &LandRow, commit: &str) -> bool {
    row.new == commit || row.commits.iter().any(|c| c.sha == commit)
}

fn recompute_behind(state: &mut LandsState, commit: &str) {
    let mut later: Option<&[LandRow]> = None;
    for i in (0..state.lands.len()).rev() {
        let row = &state.lands[i];
        if row.ref_name != state.arrived_ref { break; }
        if row_carries(row, commit) { later = Some(&state.lands[i + 1..]); break; }
        if row.old.as_deref() == Some(commit) && row.forward == Some(true) { later = Some(&state.lands[i..]); break; }
    }
    let n = later.map(|slice| slice.iter().map(|r| r.n).sum());
    let since = later.and_then(|slice| slice.iter().find(|r| r.n > 0).and_then(|r| valid_timestamp(r.at).then_some(r.at)));
    state.behind = Some(ReleaseBehind { commit: commit.to_string(), n, since });
}

pub fn lands_apply(state: &mut LandsState, ev: LandEvent) -> bool {
    match ev {
        LandEvent::Called { tip, started, pushed_at } => {
            let mut took = false;
            if let Some(p) = pushed_at.filter(|&p| valid_timestamp(p)) {
                if state.pushed.get(&tip).is_none_or(|prev| p < *prev) {
                    state.pushed.insert(tip.clone(), p);
                    took = true;
                }
            }
            if state.called.get(&tip).is_none_or(|prev| started < *prev) {
                state.called.insert(tip.clone(), started);
                took = true;
            }
            if !took {
                return false;
            }
            let pushed = state.pushed.get(&tip).copied();
            let call_start = state.called.get(&tip).copied();
            for row in state.lands.iter_mut().rev().filter(|r| r.new == tip) {
                time_land(row, pushed, call_start);
            }
            true
        }
        LandEvent::ReleaseFlipped { commit, at, action } => {
            let mut took = false;
            if state.flip.as_ref().is_none_or(|f| at >= f.last) {
                let first_at = state.flip.as_ref().filter(|p| p.commit == commit).map_or(at, |p| p.at);
                state.flip = Some(ReleaseFlip { commit: commit.clone(), at: first_at, last: at, action: action.clone() });
                took = true;
            }
            if action.as_deref() != Some("flip-intent") && state.release.as_ref().is_none_or(|r| at >= r.at) {
                state.release = Some(ReleaseFlip { commit: commit.clone(), at, last: at, action });
                recompute_behind(state, &commit);
                took = true;
            }
            took
        }
        LandEvent::Pushed { key, at, observed_at, old, new, kind, ref_name, forward, lane, commits } => {
            if state.seen.contains_key(&key) { return false; }
            state.seen.insert(key, at);
            let first_at = commits.iter().filter_map(|c| c.author_at).reduce(f64::min);
            let (session, sessions, model, models) = land_attribution(&commits);
            let started = state.called.get(&new).copied();
            let pushed = state.pushed.get(&new).copied();
            let n = commits.len();
            let mut row = LandRow {
                at, landed_at: at, old: old.clone(), new: new.clone(), kind, n, ref_name: ref_name.clone(), forward, lane,
                latency_s: None, call_s: None, call_at: None, first_at,
                commits: commits.clone(), session, sessions, model, models,
            };
            time_land(&mut row, pushed, started);
            state.lands.push(row);
            if ref_name != state.arrived_ref { state.arrived.clear(); state.arrived_ref = ref_name; }
            for c in &commits { state.arrived.insert(c.sha.clone(), at); }
            state.arrived.insert(new, at);
            if let Some(mut behind) = state.behind.clone() {
                if let Some(prev_n) = behind.n {
                    if prev_n == 0 && n > 0 { behind.since = valid_timestamp(at).then_some(at); }
                    behind.n = Some(prev_n + n);
                    state.behind = Some(behind);
                } else if state.arrived.contains_key(&behind.commit)
                    || (old.as_deref() == Some(behind.commit.as_str()) && forward == Some(true))
                {
                    recompute_behind(state, &behind.commit);
                }
            }
            if valid_timestamp(at) {
                let cut = at.min(observed_at.unwrap_or(at)) - 30.0 * DAY_S;
                state.lands.retain(|r| r.at >= cut);
                state.seen.retain(|_, v| *v >= cut);
                state.arrived.retain(|_, v| *v >= cut);
                state.called.retain(|_, v| *v >= cut);
                state.pushed.retain(|_, v| *v >= cut);
            }
            true
        }
    }
}

pub fn release_behind(state: &LandsState) -> Option<(String, Option<usize>, Option<f64>)> {
    state.behind.as_ref().map(|b| (b.commit.clone(), b.n, b.since))
}

pub fn p50_since(state: &LandsState, start: f64) -> (Option<f64>, usize) {
    let rows: Vec<&LandRow> = state.lands.iter().filter(|r| r.at >= start).collect();
    let mins: Vec<f64> = rows.iter().filter_map(|r| r.call_s.map(|s| s / 60.0)).collect();
    (pct(&mins, 0.5), rows.len())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JudgedRow {
    pub at: f64, pub published_at: Option<f64>, pub tip: Option<String>, pub main_tip: Option<String>,
    pub colour: String, pub provenance: Option<String>, pub modules: Option<u64>, pub red: u64, pub unread: u64,
    #[serde(default)] pub stale: bool,
    #[serde(default)] pub gap: bool,
    pub why: Option<String>, pub run_since: Option<f64>, pub run_tip: Option<String>,
    /// The verdict's red set as `view` names it (gen3 `reds`): what `fleet q main`'s red head names.
    #[serde(default)] pub reds: Vec<String>,
    /// (red, unread) the publication itself charges (gen3 land/mainstate.py `charge`, folded as the row's `charge`):
    /// the minutes `fleet q main`'s spans fold, never the masked current-fact counts. None: a row folded with no charge,
    /// which charges its own counts (gen3 `charged`).
    #[serde(default)] pub charge: Option<(u64, u64)>,
}

impl JudgedRow {
    /// gen3 land/mainstate.py `charged`: (red, unread) this row charges.
    pub fn charged(&self) -> (u64, u64) { self.charge.unwrap_or((self.red, self.unread)) }
}

#[derive(Clone, Debug, Default)]
pub struct MainState {
    pub published: Vec<JudgedRow>,
    pub transitions: Vec<f64>,
    pub history: Vec<JudgedRow>,
    /// Quiet-main liveness heartbeat `(judged_sha, checked_at)` recorded when the keeper confirms main has not moved
    /// past the judged tip. Stored beside `published`/`history` so heartbeat ticks do not append synthetic transitions.
    pub checked_at: Option<(String, f64)>,
}

impl MainState {
    /// Return the keeper's quiet-main heartbeat timestamp when it matches `tip`, else `None`.
    pub fn checked_for(&self, tip: Option<&str>) -> Option<f64> {
        let tip = tip?;
        self.checked_at.as_ref().and_then(|(sha, at)| (sha == tip).then_some(*at))
    }
}

pub fn main_apply(state: &mut MainState, ev_at: f64, retain_s: f64, row: JudgedRow) {
    if state.transitions.len() != state.published.len() {
        state.transitions = state.published.iter().map(|v| v.at).collect();
    }
    if state.published.last() != Some(&row) {
        let t = match state.transitions.last().copied() {
            Some(prev) if row.at <= prev => ev_at.max(prev),
            _ => row.at,
        };
        state.transitions.push(t);
        state.published.push(row);
    }
    let cut = ev_at - retain_s;
    while state.published.len() > 1 && state.transitions[1] < cut {
        state.published.remove(0);
        state.transitions.remove(0);
    }
    state.history = state.published.iter().zip(state.transitions.iter()).map(|(v, &at)| {
        if (at - v.at).abs() < f64::EPSILON { v.clone() }
        else { let mut copy = v.clone(); copy.at = at; copy }
    }).collect();
}

pub fn main_green(state: &MainState) -> Option<&JudgedRow> {
    state.published.last().filter(|l| !l.gap && l.red == 0 && l.unread == 0 && l.provenance.as_deref() != Some("incremental"))
}

pub fn main_unknown_run(state: &MainState) -> Option<(f64, Option<String>, Option<String>)> {
    let mut run: Option<(f64, Option<String>, Option<String>)> = None;
    for row in state.published.iter().rev() {
        if row.stale { continue; }
        if row.colour != "UNKNOWN" { break; }
        let at = row.published_at.filter(|t| valid_timestamp(*t)).unwrap_or(row.at);
        run = Some(match run {
            Some((_, tip, why)) => (at, tip, why),
            None => (at, row.tip.clone(), row.why.clone()),
        });
    }
    run
}

pub fn main_red_run(state: &MainState) -> Option<(f64, Option<String>)> {
    let last = state.published.last().filter(|l| l.red != 0)?;
    Some((last.run_since.unwrap_or(last.at), last.run_tip.clone().or_else(|| last.tip.clone())))
}

pub fn lands_past(lands: Option<&LandsState>, row: &JudgedRow) -> Result<usize, String> {
    let Some(tip) = row.tip.as_deref().filter(|s| !s.is_empty()) else { return Err("the verdict names no tip".into()) };
    let Some(arrived_at) = lands.and_then(|l| l.arrived.get(tip).copied()) else {
        if !row.stale { return Ok(0); }
        if lands.is_none() { return Err("no lands projection is read".into()); }
        let short: String = tip.chars().take(12).collect();
        return Err(format!("the lands fold never saw main take {short}"));
    };
    Ok(lands.map_or(0, |l| l.lands.iter().rev().take_while(|lr| lr.at > arrived_at).count()))
}

pub fn verdict_age(state: &MainState, lands: Option<&LandsState>, now: f64) -> Option<String> {
    let last = state.published.last()?;
    let at = last.tip.as_deref().and_then(|t| lands.and_then(|l| l.arrived.get(t).copied()));
    Some(match (at, lands_past(lands, last).ok()) {
        (Some(arr), Some(n)) => format!("judged tip {} old, {n} land(s) since", format_span(now - arr)),
        _ => format!("verdict {} old", format_span(now - last.at)),
    })
}

// 2. landfact (fleetd/bones/landfact.py)
fn xml_escape_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

fn render_fact_tag(attrs: &[(&str, String)]) -> String {
    let inner = attrs.iter().map(|(k, v)| format!("{k}=\"{}\"", xml_escape_attr(v))).collect::<Vec<_>>().join(" ");
    format!("<fact {inner}/>")
}

fn tag_stamp(at: f64) -> String {
    UtcTimestamp::from_unix_parts(at as i64, 0).map_or_else(|| "?".into(), UtcTimestamp::format_utc_seconds)
}

pub fn landed_fact(land: &LandRow, trunk_ref: Option<&str>) -> Option<String> {
    let (old, new) = (land.old.as_deref()?, land.new.as_str());
    if !is_hex_str(old, 7, 40) || !is_hex_str(new, 7, 40) { return None; }
    let lane_tail = land.lane.as_deref().map_or(String::new(), |l| format!(", lane {l}"));
    let covers = format!(
        "the move of {} from {} to {} in its reflog: {} commit(s){lane_tail}; ancestry on the trunk only, no test verdict",
        trunk_ref.unwrap_or("main"), &old[..old.len().min(12)], &new[..new.len().min(12)], land.n
    );
    Some(render_fact_tag(&[
        ("kind", "landed".into()), ("about", format!("tip:{new}")), ("by", "bones".into()),
        ("at", tag_stamp(land.at)), ("covers", covers), ("rests-on", format!("main:{old}")),
    ]))
}

pub fn judged_key(row: &JudgedRow) -> String {
    if let Some(tip) = row.tip.as_deref().filter(|t| is_hex_str(t, 7, 40)) {
        row.published_at.map_or_else(|| format!("{tip}@unclocked"), |pa| format!("{tip}@{pa:.1}"))
    } else {
        format!("unreadable@{}", row.main_tip.as_deref().filter(|t| is_hex_str(t, 7, 40)).unwrap_or("?"))
    }
}

pub fn judged_fact(row: &JudgedRow, repo: Option<&str>, trunk_ref: Option<&str>) -> (Option<String>, String) {
    let key = judged_key(row);
    let repo_name = repo.filter(|s| !s.is_empty()).unwrap_or("the measured checkout");
    let ref_name = trunk_ref.filter(|s| !s.is_empty()).unwrap_or("main");
    let hexed = row.tip.as_deref().is_some_and(|t| is_hex_str(t, 7, 40));
    let (about_tip, is_val, covers) = if row.stale || !hexed {
        let Some(main_tip) = row.main_tip.as_deref().filter(|t| is_hex_str(t, 7, 40)) else { return (None, key) };
        let moved = if row.stale && hexed {
            let tip = row.tip.as_deref().unwrap_or("");
            format!(
                "main moved past the keeper's publication of {} ({}); no verdict stands on {}",
                &tip[..tip.len().min(12)], row.why.as_deref().unwrap_or("stale"), &main_tip[..main_tip.len().min(12)]
            )
        } else {
            format!("the keeper's record does not read: {}", row.why.as_deref().unwrap_or("incomplete keeper publication"))
        };
        (main_tip, "unknown".to_string(), format!("{repo_name} {ref_name}: {moved}"))
    } else {
        let tip = row.tip.as_deref().unwrap_or("");
        let colour = row.colour.to_lowercase();
        let mods = row.modules.map_or_else(|| "?".to_string(), |m| m.to_string());
        let body = if colour == "unknown" {
            format!("nothing it can stand on: {}", row.why.as_deref().unwrap_or("the record does not read"))
        } else {
            match row.provenance.as_deref() {
                Some("whole") => format!("the whole suite: {mods} module(s)"),
                Some("incremental") => format!("incremental: {mods} module(s) re-run over an earlier whole-suite verdict; not the whole suite at this tip"),
                Some("focused") => format!("a selection of {mods} module(s); not the whole suite"),
                _ => format!("an unnamed part of the suite: {mods} module(s); not the whole suite"),
            }
        };
        (tip, colour, format!("{repo_name} {ref_name}: {body}"))
    };
    let text = render_fact_tag(&[
        ("kind", "judged".into()), ("about", format!("main:{about_tip}")), ("is", is_val),
        ("by", "bones".into()), ("at", tag_stamp(row.at)), ("covers", covers), ("rests-on", format!("keeper-record:{key}")),
    ]);
    (Some(text), key)
}

// 3. landphases (fleetd/bones/landphases.py)
pub const CALL_PHASES: [&str; 7] = ["proof", "reproof", "queue", "ride", "drive", "push", "other"];

pub fn union_s(intervals: &[(f64, f64)]) -> f64 {
    let mut sorted = intervals.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (a, b) in sorted {
        if b <= a { continue; }
        if let Some(last) = merged.last_mut().filter(|l| a <= l.1) { last.1 = last.1.max(b); continue; }
        merged.push((a, b));
    }
    merged.into_iter().map(|(a, b)| b - a).sum()
}

#[derive(Clone, Debug, PartialEq)]
pub struct BuildJobParts {
    pub build: Option<f64>, pub fab_job_time_inside_build: Option<f64>,
    pub rest_of_build: Option<f64>, pub review_wait: Option<f64>, pub why: Option<String>,
}

pub fn build_job_parts(start: f64, end: f64, jobs: &[Value], why: Option<&str>) -> BuildJobParts {
    let build = (start.is_finite() && end.is_finite() && end >= start).then_some(end - start);
    let mut out = BuildJobParts { build, fab_job_time_inside_build: None, rest_of_build: None, review_wait: None, why: why.map(str::to_owned) };
    let Some(bval) = build else { out.why = Some("BUILD endpoints are UNKNOWN or reversed".into()); return out };
    if why.is_some() || jobs.is_empty() { out.why = Some(why.unwrap_or("no attributed proof jobs").into()); return out; }
    let mut intervals = Vec::new();
    for j in jobs {
        let (a, b) = (j.get("created").and_then(Value::as_f64), j.get("finished").and_then(Value::as_f64));
        if a.is_some_and(|av| av.is_finite() && av >= end) { continue; }
        let observed = j.get("fin_src").and_then(Value::as_str) == Some("observed");
        let (Some(av), Some(bv)) = (a.filter(|v| v.is_finite()), b.filter(|v| v.is_finite())) else {
            out.why = Some("a proof job's recorded submit/finish is UNKNOWN or reversed".into());
            return out;
        };
        if bv < av || observed {
            out.why = Some("a proof job's recorded submit/finish is UNKNOWN or reversed".into());
            return out;
        }
        if bv > start { intervals.push((start.max(av), end.min(bv))); }
    }
    let fab = union_s(&intervals);
    out.fab_job_time_inside_build = Some(fab);
    out.rest_of_build = Some(bval - fab);
    out
}

pub fn review_wait(start: f64, end: f64, reviews: &[Value], why: Option<&str>) -> (Option<f64>, Option<String>) {
    if let Some(w) = why { return (None, Some(w.to_string())); }
    if !start.is_finite() || !end.is_finite() || end < start { return (None, Some("BUILD endpoints are UNKNOWN or reversed".into())); }
    let mut intervals = Vec::new();
    let bad_stamps = "a review's recorded send/end stamps are UNKNOWN or reversed";
    for r in reviews {
        let (a, b) = (r.get("start").and_then(Value::as_f64), r.get("end").and_then(Value::as_f64));
        if a.is_some_and(|av| av.is_finite() && av >= end) { continue; }
        if let Some(w) = r.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()) { return (None, Some(w.to_string())); }
        let Some(av) = a.filter(|v| v.is_finite()) else { return (None, Some(bad_stamps.into())) };
        let bv = match b {
            None => end,
            Some(v) if v.is_finite() && v >= av => v,
            Some(_) => return (None, Some(bad_stamps.into())),
        };
        intervals.push((start.max(av), end.min(bv)));
    }
    if intervals.is_empty() { (None, Some("no recorded review of this land's commits before its land call".into())) }
    else { (Some(union_s(&intervals)), None) }
}

pub fn rung_spans(jobs: &[Value]) -> (Option<f64>, Option<f64>) {
    let (mut run, mut queued) = (Vec::new(), Vec::new());
    for j in jobs {
        if let (Some(a), Some(b)) = (j.get("started").and_then(Value::as_f64), j.get("finished").and_then(Value::as_f64)) {
            if b >= a { run.push((a, b)); }
        }
        if let (Some(a), Some(b)) = (j.get("created").and_then(Value::as_f64), j.get("started").and_then(Value::as_f64)) {
            if b >= a { queued.push((a, b)); }
        }
    }
    let rung_run = (!run.is_empty()).then(|| union_s(&run));
    let node_wait = (!queued.is_empty()).then(|| { queued.extend_from_slice(&run); union_s(&queued) - union_s(&run) });
    (node_wait, rung_run)
}

#[derive(Clone, Debug, PartialEq)]
pub struct PhaseStat { pub p50: Option<f64>, pub p90: Option<f64>, pub sum: f64 }

#[derive(Clone, Debug, PartialEq)]
pub struct CallPhasesSummary { pub calls: usize, pub split: usize, pub phases: BTreeMap<String, PhaseStat> }

fn in_land_window(r: &Value, start: f64, end: Option<f64>) -> bool {
    r.get("outcome").and_then(Value::as_str) == Some("landed")
        && r.get("kind").and_then(Value::as_str).unwrap_or("land") == "land"
        && r.get("ts").and_then(Value::as_f64).is_some_and(|ts| ts >= start && !end.is_some_and(|e| ts > e))
}

pub fn call_phases(runs: &[Value], start: f64, end: Option<f64>) -> CallPhasesSummary {
    let (mut calls, mut rows) = (0usize, Vec::<BTreeMap<&str, f64>>::new());
    let sub = ["proof", "reproof", "queue", "ride", "drive"];
    for r in runs.iter().filter(|r| in_land_window(r, start, end)) {
        if r.get("train").and_then(|t| t.get("role")).and_then(Value::as_str) == Some("train") { continue; }
        calls += 1;
        // A row with no phases at all is a call whose writer kept no clock (a gen5 driver row before scripts/land's ticket
        // clock): no split, never a split of all `other`.
        let Some(pm) = r.get("phases").and_then(Value::as_object) else { continue };
        let phases = Some(pm);
        if pm.contains_key("train") && !sub.iter().any(|n| pm.contains_key(&format!("train_{n}"))) { continue; }
        let get_p = |k: &str| phases.and_then(|pm| pm.get(k)).and_then(Value::as_f64).unwrap_or(0.0);
        let mut row: BTreeMap<&str, f64> = sub.into_iter().map(|n| (n, get_p(&format!("train_{n}")))).collect();
        row.insert("push", get_p("push") + get_p("requalify"));
        let known_sum: f64 = row.values().sum();
        let wall = r.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0);
        row.insert("other", (wall - known_sum).max(0.0));
        rows.push(row);
    }
    let phases = CALL_PHASES.into_iter().map(|name| {
        let xs: Vec<f64> = rows.iter().map(|r| r[name]).collect();
        (name.to_string(), PhaseStat { p50: median(&xs), p90: pct(&xs, 0.9), sum: xs.iter().sum() })
    }).collect();
    CallPhasesSummary { calls, split: rows.len(), phases }
}

pub fn call_phases_line(got: &CallPhasesSummary) -> String {
    if got.calls == 0 { return "  land call phases UNKNOWN (no landed land call in the window)".into(); }
    if got.split == 0 {
        return format!("  land call phases UNKNOWN ({} land calls, none with a recorded train split)", got.calls);
    }
    let total: f64 = got.phases.values().map(|v| v.sum).sum();
    let denom = if total == 0.0 { 1.0 } else { total };
    let parts: Vec<String> = CALL_PHASES.iter().map(|name| {
        let v = &got.phases[*name];
        format!("{name} {:.1}/{:.1}m {}%", v.p50.unwrap_or(0.0) / 60.0, v.p90.unwrap_or(0.0) / 60.0, (100.0 * v.sum / denom).round_ties_even() as i64)
    }).collect();
    format!("  land call phases {}  (p50/p90, share of wall; {} of {} land calls split)", parts.join("; "), got.split, got.calls)
}

pub fn rung_queue_line(runs: &[Value], start: f64, end: Option<f64>) -> String {
    let (mut waits, mut seen) = (Vec::new(), 0usize);
    for r in runs.iter().filter(|r| in_land_window(r, start, end)) {
        seen += 1;
        if let Some(q) = r.get("rung_queue_s").and_then(Value::as_f64) { waits.push(q); }
    }
    if waits.is_empty() {
        return format!("  rung queue UNKNOWN (none of {seen} land calls in the window recorded a rung wait)");
    }
    format!(
        "  rung queue p50 {:.1}m p90 {:.1}m over {} of {seen} land calls (wait for a node slot, not test time)",
        median(&waits).unwrap_or(0.0) / 60.0, pct(&waits, 0.9).unwrap_or(0.0) / 60.0, waits.len()
    )
}

// 4. pushes (fleetd/bones/pushes.py)
pub const PUSH_CLOCK_WRITER: &str = "goal-steps";

#[derive(Clone, Debug)]
pub struct PushRecord {
    pub id: String, pub first: f64, pub at: f64, pub kind: Option<String>, pub source: Option<String>,
    pub ref_id: Option<String>, pub title: Option<String>, pub why: Option<String>, pub rule: Option<String>,
    pub phase: Option<String>, pub accepted: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct PushesState {
    pub pushes: BTreeMap<String, PushRecord>, pub acts: BTreeMap<String, Vec<f64>>, pub verdicts: BTreeMap<String, Vec<f64>>,
}

pub fn apply_push_line(state: &mut PushesState, line: &str, now: f64, horizon_s: f64) -> bool {
    let Ok(row) = decode::<Value>(line.as_bytes()) else { return false };
    let Some(obj) = row.as_object() else { return false };
    // pushes.py push_decoder: `row.get("v") != 1` and `float(row["at"])`, Python's equality and float().
    if !py_eq_int(obj.get("v"), 1) { return false; }
    let (Some(id), Some(at)) = (
        obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
        py_float(obj.get("at")).filter(|t| t.is_finite()),
    ) else { return false };
    if at < now - horizon_s { return false; }
    let phase = obj.get("phase").and_then(Value::as_str).map(str::to_owned);
    if let Some(existing) = state.pushes.get(id) {
        if phase.as_deref() == Some("intent") && matches!(existing.phase.as_deref(), Some("outcome" | "suppressed")) { return false; }
    }
    let first = state.pushes.get(id).map_or(at, |p| p.first.min(at));
    let str_f = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
    state.pushes.insert(id.to_string(), PushRecord {
        id: id.to_string(), first, at, kind: str_f("kind"), source: str_f("source"), ref_id: str_f("ref"),
        title: str_f("title"), why: str_f("why"), rule: str_f("rule"), phase, accepted: obj.get("accepted").and_then(Value::as_bool),
    });
    if state.pushes.len() > 5000 { let cut = at - horizon_s; state.pushes.retain(|_, p| p.at >= cut); }
    true
}

pub fn apply_card_line(state: &mut PushesState, line: &str, now: f64, horizon_s: f64) -> bool {
    if !line.contains("\"verdict\"") { return false; }
    let Ok(row) = decode::<Value>(line.as_bytes()) else { return false };
    let (Some(id), Some(verdict)) = (
        row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
        row.get("verdict").and_then(Value::as_object),
    ) else { return false };
    let at = match verdict.get("ts") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s).map(UtcTimestamp::as_unix_f64),
        _ => None,
    };
    let Some(ts) = at.filter(|&ts| ts >= now - horizon_s) else { return false };
    state.verdicts.entry(id.to_string()).or_default().push(ts);
    true
}

pub fn apply_follow_act(state: &mut PushesState, id: &str, by: Option<&str>, at: f64) {
    if by.is_some_and(|w| !w.is_empty() && w != PUSH_CLOCK_WRITER) {
        let acts = state.acts.entry(id.to_string()).or_default();
        if acts.last().copied() != Some(at) { acts.push(at); }
    }
}

pub fn push_acted(state: &PushesState, push: &PushRecord, within_s: f64) -> Option<bool> {
    let ref_str = push.ref_id.as_deref().unwrap_or("");
    let (times, known): (Vec<f64>, bool) = if push.kind.as_deref() == Some("decision") {
        let mut t = Vec::new();
        for cid in ref_str.split(',').filter(|c| !c.is_empty()) {
            if let Some(vs) = state.verdicts.get(cid) { t.extend_from_slice(vs); }
        }
        (t, !ref_str.is_empty())
    } else {
        (state.acts.get(ref_str).cloned().unwrap_or_default(), ref_str.contains('/'))
    };
    known.then(|| times.iter().any(|&t| t >= push.first && t <= push.first + within_s))
}

fn push_status(p: &PushRecord) -> &'static str {
    match p.phase.as_deref() {
        Some("suppressed") => "held",
        Some("intent") => "no outcome",
        _ => if p.accepted == Some(true) { "sent" } else { "unsent" },
    }
}

pub fn query_pushes(state: &PushesState, args: &[String], now: f64, default_window_h: f64, default_within_h: f64) -> Vec<String> {
    let (hours, within_h, list_all) = (flag_f64(args, "--hours", default_window_h), flag_f64(args, "--within", default_within_h), args.iter().any(|a| a == "--list"));
    let since = now - hours * 3600.0;
    let mut rows: Vec<&PushRecord> = state.pushes.values().filter(|p| p.first >= since).collect();
    rows.sort_by(|a, b| b.first.total_cmp(&a.first));
    if rows.is_empty() {
        return vec![format!(
            "owner pushes, last {}h: none recorded (the record starts when owner notifications first write it; before that, see the review in the journal)",
            format_compact_f64(hours)
        )];
    }
    let mut by: BTreeMap<(String, String), (usize, [usize; 6])> = BTreeMap::new();
    for (idx, p) in rows.iter().enumerate() {
        let key = (p.kind.clone().unwrap_or_else(|| "?".into()), p.source.clone().unwrap_or_else(|| "?".into()));
        let c = &mut by.entry(key).or_insert((idx, [0; 6])).1;
        match push_status(p) { "sent" => c[0] += 1, "unsent" => c[1] += 1, "held" => c[2] += 1, _ => c[3] += 1 }
        if let Some(a) = push_acted(state, p, within_h * 3600.0) { c[5] += 1; if a { c[4] += 1; } }
    }
    let sum_col = |i: usize| -> usize { by.values().map(|(_, c)| c[i]).sum() };
    let (sent, unsent, held, no_out) = (sum_col(0), sum_col(1), sum_col(2), sum_col(3));
    let no_out_tail = if no_out > 0 { format!(", {no_out} with no outcome row") } else { String::new() };
    let mut out = vec![
        format!("owner pushes, last {}h: {} recorded; {sent} reached the phone, {unsent} no transport took, {held} held for the digest{no_out_tail}", format_compact_f64(hours), rows.len()),
        format!("  {:<10} {:<22} {:>5} {:>7} {:>5}  {}", "kind", "source", "sent", "unsent", "held", format!("acted on within {}h", format_compact_f64(within_h))),
    ];
    let mut grouped: Vec<_> = by.into_iter().collect();
    grouped.sort_by(|a, b| (b.1 .1[0] + b.1 .1[1] + b.1 .1[2]).cmp(&(a.1 .1[0] + a.1 .1[1] + a.1 .1[2])).then_with(|| a.1 .0.cmp(&b.1 .0)));
    for ((kind, source), (_, c)) in grouped {
        let src_clip: String = source.chars().take(22).collect();
        let act_col = if c[5] > 0 { format!("{} of {}", c[4], c[5]) } else { "UNKNOWN".into() };
        out.push(format!("  {:<10} {:<22} {:>5} {:>7} {:>5}  {act_col}", kind, src_clip, c[0], c[1], c[2]));
    }
    let shown: Vec<&PushRecord> = if list_all { rows } else { rows.into_iter().filter(|p| push_status(p) == "held").collect() };
    if !shown.is_empty() {
        out.push(if list_all { "every push, newest first:" } else { "held for the digest, newest first:" }.into());
        for p in shown.into_iter().take(80) {
            let act_tag = match push_acted(state, p, within_h * 3600.0) { Some(true) => "  acted", Some(false) => "  not acted", None => "" };
            let ref_tag = p.ref_id.as_deref().filter(|r| !r.is_empty())
                .map_or(String::new(), |r| format!("  [{}]", r.chars().take(40).collect::<String>()));
            let src: String = p.source.as_deref().unwrap_or("?").chars().take(16).collect();
            let title: String = p.title.as_deref().unwrap_or("").chars().take(70).collect();
            out.push(format!("  {} {:<6} {:<9} {:<16} {title}{ref_tag}{act_tag}", clock_day_hm(Some(p.first)), push_status(p), p.kind.as_deref().unwrap_or("None"), src));
        }
    }
    out
}

pub struct PushesProjection { pub state: PushesState, pub window_h: f64, pub within_h: f64 }

impl Body for PushesProjection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let (now, horizon_s, mut changed) = (secs(ctx.now), self.window_h * 3600.0 + DAY_S, false);
        for (_, delta) in &ctx.deltas {
            for raw in delta.bytes.split(|b| *b == b'\n') {
                if let Ok(line) = std::str::from_utf8(raw) {
                    if apply_push_line(&mut self.state, line, now, horizon_s) || apply_card_line(&mut self.state, line, now, horizon_s) {
                        changed = true;
                    }
                }
            }
        }
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some(query_pushes(&self.state, args, secs(std::time::SystemTime::now()), self.window_h, self.within_h))
    }
}

/// Mount the `pushes` projection on `bones` (gen3 `fleetd/bones/pushes.py:170`): two `Ledger` sources — duty 14's
/// `owner-pushes.jsonl` (the record of what reached the owner's phone) and duty 12's `owner-decisions.jsonl` (his answers
/// to the decision cards) — read once at start so a restart answers from the rows already on disk, then only the bytes
/// appended. `window_h` is the review window (`notify.review_window_h`, the default `--hours`), `within_h` the act
/// attribution window (`notify.acted_within_h`, the default `--within`); the body keeps a row a day past its window
/// (`PushesProjection::run`'s horizon), as gen3 does. This is what makes `fleet q pushes` answer; the projection is duty
/// 5's (its `q pushes` mode row is duty 5's, so the front's `q` verb reaches it), while the two records are duty 14's and
/// duty 12's to write.
pub fn mount_pushes(bones: &Bones, owner_pushes: &Path, owner_decisions: &Path, window_h: f64, within_h: f64) -> Result<(), String> {
    let inputs = vec![Input::Ledger(owner_pushes.to_path_buf()), Input::Ledger(owner_decisions.to_path_buf())];
    let doc = "what reached the owner's phone, what was held for his digest, and whether it was acted on [--hours N] [--within H] [--list]".to_string();
    let body = Box::new(PushesProjection { state: PushesState::default(), window_h, within_h });
    bones.project("pushes", 5, Mount { inputs, due_in: None, at_start: true, doc, body })
}

// 5. receipts (fleetd/bones/receipts.py)
pub mod receipts;
pub use receipts::*;

#[cfg(test)]
mod push_clock_tests {
    use super::*;

    #[test]
    fn landed_at_uses_earlier_push_only_for_non_push_moves_within_seen() {
        let seen = 1_765_000_600.0;
        assert_eq!(landed_at("fetch", seen, Some(seen - 100.0)), seen - 100.0);
        assert_eq!(landed_at("fetch", seen, Some(seen)), seen);
        assert_eq!(landed_at("fetch", seen, Some(seen + 50.0)), seen, "must ignore pushed > seen");
        assert_eq!(landed_at("push", seen, Some(seen - 100.0)), seen, "must leave push moves untouched");
        assert_eq!(landed_at("fetch", seen, None), seen);
        assert_eq!(landed_at("fetch", seen, Some(0.0)), seen);
    }

    #[test]
    fn earlier_pushed_at_updates_landed_at_marks_dirty_and_survives_checkpoint() {
        let now = 1_765_001_000.0;
        let tip = "e".repeat(40);
        let old = "f".repeat(40);
        let mut st = LandsState::default();

        assert!(lands_apply(
            &mut st,
            LandEvent::Called { tip: tip.clone(), started: now - 900.0, pushed_at: Some(now - 500.0) },
        ));
        assert!(lands_apply(
            &mut st,
            LandEvent::Pushed {
                key: format!("{tip}@{}", (now - 400.0) as i64),
                at: now - 400.0,
                observed_at: Some(now - 400.0),
                old: Some(old),
                new: tip.clone(),
                kind: "fetch".into(),
                ref_name: Some("refs/remotes/origin/main".into()),
                forward: Some(true),
                lane: Some("lane/x".into()),
                commits: vec![LandCommit {
                    sha: tip.clone(),
                    author_at: Some(now - 1200.0),
                    session: None,
                    sessions: vec![],
                    model: None,
                    models: vec![],
                }],
            },
        ));
        assert_eq!(st.lands[0].at, now - 400.0);
        assert_eq!(st.lands[0].landed_at, now - 500.0);
        assert_eq!(st.lands[0].call_s, Some(400.0));
        assert_eq!(st.lands[0].latency_s, Some(700.0));

        // Checkpoint round-trip 1.
        let mut saved = serde_json::to_string(&st).unwrap();
        let mut reloaded: LandsState = serde_json::from_str(&saved).unwrap();

        // Later started + later pushed_at -> no-op (not dirty).
        assert!(!lands_apply(
            &mut reloaded,
            LandEvent::Called { tip: tip.clone(), started: now - 800.0, pushed_at: Some(now - 450.0) },
        ));

        // Later started (already seen) + EARLIER pushed_at -> marks dirty (took = true) and updates landed_at!
        let dirty = lands_apply(
            &mut reloaded,
            LandEvent::Called { tip: tip.clone(), started: now - 800.0, pushed_at: Some(now - 600.0) },
        );
        assert!(dirty, "earlier pushed_at for known tip must mark state dirty");
        assert_eq!(reloaded.lands[0].landed_at, now - 600.0);
        assert_eq!(reloaded.lands[0].call_at, Some(now - 900.0));
        assert_eq!(reloaded.lands[0].call_s, Some(300.0));
        assert_eq!(reloaded.lands[0].latency_s, Some(600.0));
        if dirty {
            saved = serde_json::to_string(&reloaded).unwrap();
        }

        // Checkpoint round-trip 2: earlier landed_at persisted.
        let after: LandsState = serde_json::from_str(&saved).unwrap();
        assert_eq!(after.lands[0].landed_at, now - 600.0);
        assert_eq!(after.lands[0].call_at, Some(now - 900.0));
        assert_eq!(after.lands[0].call_s, Some(300.0));
        assert_eq!(after.lands[0].latency_s, Some(600.0));
    }
}
