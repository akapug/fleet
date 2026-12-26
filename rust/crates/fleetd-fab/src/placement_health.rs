//! Replaces the manual hourly fab-health loop with five settings-driven checks:
//! `threads_over`, `runaway`, `duplicate`, `stuck`,
//! and `hold_without_work`. Each newly-latched finding emits one fab event
//! (`events.jsonl`) and one owner-kind row (`owner_rows.jsonl`) via `event_ledger`,
//! and executes reversible cures when enabled (`placement_health.cure_enabled`).

use crate::engine::JobEngine;
use crate::event_ledger::{append_checked, AppendOptions};
use crate::node_lifecycle::{MAINT_HOLD_PREFIX, POWER_HOLD_PREFIX};
use crate::programs::Programs;
use crate::store::{AttemptRecord, BookingState, JobRecord, JobState, NodeBooking, NodeHold, NodeRecord, NodeStatus, StoreSnapshot};
use crate::FabError;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

pub const DEFAULT_EVENTS_FILE_NAME: &str = "events.jsonl";
pub const DEFAULT_OWNER_ROWS_FILE_NAME: &str = "owner_rows.jsonl";

const STUCK_UNKNOWN_REASON: &str = "stuck_no_live_process";
/// `placement_health.hold_without_work_warn_s`'s shipped default: a booking warned at grace is released no sooner than this.
pub const DEFAULT_HOLD_WITHOUT_WORK_WARN_S: u64 = 900;
/// The booking's warning record (`extra`): when hold_without_work warned it, when it may release it, whom it told, and
/// the notice's delivery state (`pending` until engine::booking_notice delivers it).
pub const IDLE_WARNED_KEY: &str = "idle_warned";
/// A yielded booking's record (`extra`): what it gave back, when, by whom and why; when the sweep yielded it, whom it told
/// and the notice's delivery state, as `IDLE_WARNED_KEY`'s.
pub const YIELDED_KEY: &str = "yielded";
/// The seat and session whose client made a booking (`extra`), as it says of itself (NodeBooking::made_from).
pub const BOOKED_FROM_KEY: &str = "booked_from";
/// Who made a booking (`extra`): the caller of `fab book ... set`, which differs from the holder under `--holder`.
pub const BOOKED_BY_KEY: &str = "booked_by";
/// `placement_health.runaway_min_s`'s shipped default: ten minutes, under which a submitter still watches the job itself.
const DEFAULT_RUNAWAY_MIN_S: u64 = 600;
/// A running job's notice that it is far past its family's time (`extra`): when, whom it told, its words and its delivery
/// state, as `IDLE_WARNED_KEY`'s. A job that has one is never judged again.
pub const SLOW_TOLD_KEY: &str = "slow_told";
/// `booking.ci_backlog_yield_s`'s shipped default: a booking yields once fab work it could make room for has queued this long.
pub const DEFAULT_CI_BACKLOG_YIELD_S: u64 = 300;
/// `booking.ci_backlog_check_s`'s shipped default: how often the backlog is read between full sweeps.
pub const DEFAULT_CI_BACKLOG_CHECK_S: u64 = 60;
const CI_BACKLOG_SENSOR: &str = "ci_backlog_yield";
const RUNAWAY_SENSOR: &str = "runaway";
/// `booking.ci_backlog_new`'s values; `yield` is the shipped default.
pub const CI_BACKLOG_NEW_YIELD: &str = "yield";
pub const CI_BACKLOG_NEW_ASK: &str = "ask";
/// A booking made under `booking.ci_backlog_new=ask` (`extra`): the queue it was told of, when it yields unless its holder
/// acts first, whom it told and the notice's delivery state, as `IDLE_WARNED_KEY`'s.
pub const CI_BACKLOG_ASK_KEY: &str = "ci_backlog_ask";
const P90_QUANTILE: f64 = 0.9;

/// A running job to its programs, the wall nine of ten of their finished runs kept within (ms), and how many those are.
type UsualWalls = BTreeMap<String, Option<Usual>>;

/// What nine of ten finished runs on a job's own node took: of its very command (`own`), else of its programs (`family`).
#[derive(Debug, Clone)]
struct Usual { own: bool, family: String, p90_ms: u64, runs: usize }
/// The cores a running job uses less than when it does next to nothing.
const QUIET_CORES: f64 = 0.1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PlacementHealthConfig {
    pub enabled: bool, pub interval_s: u64, pub cure_enabled: bool,
    /// Under this load past fab's own jobs a held node's holder counts as doing nothing on it (hold_has_backing).
    pub idle_fast_max_load_pct: f64,
    pub threads_over_pct: f64, pub runaway_p90_mult: f64, pub runaway_min_samples: usize,
    /// `placement_health.runaway_min_s`: a job is never called past its family's time before it ran this long.
    pub runaway_min_s: u64,
    pub duplicate_enabled: bool, pub stuck_enabled: bool,
    pub hold_without_work_enabled: bool, pub hold_without_work_grace_s: u64, pub hold_without_work_warn_s: u64,
    /// `booking.ci_backlog_yield_*`: a live booking yields its cores and memory once fab work has queued past the window.
    pub ci_backlog_yield_enabled: bool, pub ci_backlog_yield_s: u64, pub ci_backlog_check_s: u64,
    /// `booking.ci_backlog_new`: a booking made while such work waits starts yielded (`yield`) or asks its holder (`ask`),
    /// who then has `booking.ci_backlog_yield_s` to answer before it yields.
    pub ci_backlog_new: String,
    /// `booking.ci_backlog_keep`: booking ids the owner keeps whole through a backlog (config.set is an admin's).
    pub ci_backlog_keep: Vec<String>,
    /// `booking.cards_hold_cpu` (default false): a booking whose purpose names its cards and asks no cores or memory
    /// holds its cards only, and its node's CPU is fab's from its start. True restores the refusal that made a cards
    /// booking name cores it did not use.
    pub cards_hold_cpu: bool,
}

impl Default for PlacementHealthConfig {
    fn default() -> Self {
        Self {
            enabled: true, interval_s: 3600, cure_enabled: true,
            idle_fast_max_load_pct: 10.0,
            threads_over_pct: 100.0, runaway_p90_mult: 2.0, runaway_min_samples: 3, runaway_min_s: DEFAULT_RUNAWAY_MIN_S,
            duplicate_enabled: true, stuck_enabled: true,
            hold_without_work_enabled: true, hold_without_work_grace_s: 300,
            hold_without_work_warn_s: DEFAULT_HOLD_WITHOUT_WORK_WARN_S,
            ci_backlog_yield_enabled: true, ci_backlog_yield_s: DEFAULT_CI_BACKLOG_YIELD_S, ci_backlog_check_s: DEFAULT_CI_BACKLOG_CHECK_S,
            ci_backlog_new: CI_BACKLOG_NEW_YIELD.to_owned(), ci_backlog_keep: Vec::new(), cards_hold_cpu: false,
        }
    }
}

fn parse_u64_bound(k: &str, v: &Value, min: u64, max: u64) -> Result<u64, String> {
    let n = v.as_u64().ok_or_else(|| format!("policy.{k} must be an integer in {min}..={max}"))?;
    if !(min..=max).contains(&n) { return Err(format!("policy.{k} out of bounds ({min}..={max})")); }
    Ok(n)
}

fn parse_f64_bound(k: &str, v: &Value, min: f64, max: f64) -> Result<f64, String> {
    let f = v.as_f64().filter(|f| f.is_finite()).ok_or_else(|| format!("policy.{k} must be a finite number in {min}..={max}"))?;
    if !(min..=max).contains(&f) { return Err(format!("policy.{k} out of bounds ({min}..={max})")); }
    Ok(f)
}

fn parse_bool(k: &str, v: &Value) -> Result<bool, String> {
    v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))
}

/// Apply one `placement_health.*` policy setting; returns `Ok(true)` when handled.
pub fn apply_policy_entry(cfg: &mut PlacementHealthConfig, k: &str, v: &Value) -> Result<bool, String> {
    match k {
        "placement_health.enabled" => cfg.enabled = parse_bool(k, v)?,
        "placement_health.interval_s" => cfg.interval_s = parse_u64_bound(k, v, 0, 86_400)?,
        "placement_health.cure_enabled" => cfg.cure_enabled = parse_bool(k, v)?,
        "placement_health.idle_fast_max_load_pct" => cfg.idle_fast_max_load_pct = parse_f64_bound(k, v, 0.0, 100.0)?,
        "placement_health.threads_over_pct" => cfg.threads_over_pct = parse_f64_bound(k, v, 0.0, 1_000.0)?,
        "placement_health.runaway_p90_mult" => cfg.runaway_p90_mult = parse_f64_bound(k, v, 0.0, 100.0)?,
        "placement_health.runaway_min_s" => cfg.runaway_min_s = parse_u64_bound(k, v, 0, 86_400)?,
        "placement_health.runaway_min_samples" => cfg.runaway_min_samples = parse_u64_bound(k, v, 1, 1_000)? as usize,
        "placement_health.duplicate_enabled" => cfg.duplicate_enabled = parse_bool(k, v)?,
        "placement_health.stuck_enabled" => cfg.stuck_enabled = parse_bool(k, v)?,
        "placement_health.hold_without_work_enabled" => cfg.hold_without_work_enabled = parse_bool(k, v)?,
        "placement_health.hold_without_work_grace_s" => cfg.hold_without_work_grace_s = parse_u64_bound(k, v, 0, 86_400)?,
        "placement_health.hold_without_work_warn_s" => cfg.hold_without_work_warn_s = parse_u64_bound(k, v, 0, 86_400)?,
        "booking.ci_backlog_yield_enabled" => cfg.ci_backlog_yield_enabled = parse_bool(k, v)?,
        "booking.ci_backlog_yield_s" => cfg.ci_backlog_yield_s = parse_u64_bound(k, v, 0, 86_400)?,
        "booking.ci_backlog_check_s" => cfg.ci_backlog_check_s = parse_u64_bound(k, v, 1, 86_400)?,
        "booking.cards_hold_cpu" => cfg.cards_hold_cpu = parse_bool(k, v)?,
        "booking.ci_backlog_new" => cfg.ci_backlog_new = v.as_str().filter(|s| [CI_BACKLOG_NEW_YIELD, CI_BACKLOG_NEW_ASK].contains(s))
            .ok_or_else(|| format!("policy.{k} must be {CI_BACKLOG_NEW_YIELD} or {CI_BACKLOG_NEW_ASK}"))?.to_owned(),
        "booking.ci_backlog_keep" => cfg.ci_backlog_keep = v.as_array().and_then(|a| a.iter().map(|id| id.as_str().filter(|s| !s.is_empty()).map(str::to_owned)).collect())
            .ok_or_else(|| format!("policy.{k} must be a list of booking ids"))?,
        _ => return Ok(false),
    }
    Ok(true)
}

pub(crate) fn effective_config(base: &PlacementHealthConfig, runtime: &BTreeMap<String, Value>) -> PlacementHealthConfig {
    let mut cfg = base.clone();
    for (k, v) in runtime.iter().filter(|(k, _)| live_key(k)) { let _ = apply_policy_entry(&mut cfg, k, v); }
    cfg
}

/// Whether a key is one `apply_policy_entry` reads, so a live `config.set` of it reaches the sweep (and is judged there).
pub fn live_key(k: &str) -> bool { k.starts_with("placement_health.") || k.starts_with("booking.ci_backlog_") || k == "booking.cards_hold_cpu" }

#[derive(Debug, Clone)]
pub struct PlacementHealthState {
    last_scheduled_ms: u64, last_backlog_ms: u64, active_latches: BTreeSet<String>,
    /// What the work of each long-running job usually takes (usual_walls).
    usual: UsualWalls,
}

/// What one sweep reads: every check (the scheduled and the asked-for sweep), or only the CI backlog and the jobs past
/// their time, which run between full sweeps every `booking.ci_backlog_check_s`: a booking yields and a submitter hears
/// within minutes, not at the next hourly sweep.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SweepScope { Full, Backlog }

impl PlacementHealthState {
    pub fn new(now_ms: u64) -> Self {
        Self { last_scheduled_ms: now_ms, last_backlog_ms: now_ms, active_latches: BTreeSet::new(), usual: BTreeMap::new() }
    }
    pub(crate) fn is_due(&self, now_ms: u64, cfg: &PlacementHealthConfig) -> bool {
        cfg.enabled && cfg.interval_s > 0 && now_ms.saturating_sub(self.last_scheduled_ms) >= cfg.interval_s.saturating_mul(1000)
    }
    pub(crate) fn mark_scheduled(&mut self, now_ms: u64) { self.last_scheduled_ms = now_ms; self.last_backlog_ms = now_ms; }
    fn backlog_due(&self, now_ms: u64, cfg: &PlacementHealthConfig) -> bool {
        cfg.enabled && cfg.ci_backlog_yield_enabled && now_ms.saturating_sub(self.last_backlog_ms) >= cfg.ci_backlog_check_s.saturating_mul(1000)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlacementHealthFinding {
    pub sensor: String, pub cause: String, pub target: String, pub event_id: String,
    pub owner_row_id: String, pub summary: String, pub cured: bool, pub cure: Option<String>, pub details: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlacementHealthReport {
    pub enabled: bool, pub checked_at_ms: u64, pub findings: Vec<PlacementHealthFinding>,
    pub active_latches: Vec<String>, pub events_emitted: usize, pub owner_rows_emitted: usize, pub cures_applied: usize,
}

enum CureAction {
    None, ReleaseGameHold(String),
    ReleaseBooking { host: String, book_id: String },
    WarnBooking { host: String, book_id: String, warning: Value },
    /// `used`: its holder had work on what it gives, and hears that it went.
    YieldBooking { host: String, book_id: String, why: String, to: Vec<String>, used: bool },
    TellSubmitter { job_id: String, told: Value },
    MarkStuckUnknown { job_id: String, attempt_id: Option<String> },
}

struct Candidate { sensor: &'static str, cause: String, target: String, summary: String, details: Value, cure: CureAction }

impl Candidate {
    fn new(sensor: &'static str, target: String, summary: String, details: Value, cure: CureAction) -> Self {
        let cause = format!("placement_health:{sensor}:{target}");
        Self { sensor, cause, target, summary, details, cure }
    }
    fn with_cause(sensor: &'static str, cause: String, target: String, summary: String, details: Value, cure: CureAction) -> Self {
        Self { sensor, cause, target, summary, details, cure }
    }
}

fn extra_u32(extra: &BTreeMap<String, Value>, k: &str) -> Option<u32> {
    extra.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
}
fn extra_pos_u32(extra: &BTreeMap<String, Value>, k: &str) -> Option<u32> { extra_u32(extra, k).filter(|&n| n > 0) }
fn current_attempt<'a>(snap: &'a StoreSnapshot, job: &JobRecord) -> Option<&'a AttemptRecord> {
    job.current_attempt_id.as_deref().and_then(|aid| snap.attempts.get(aid))
}
fn lock_or<'a, T>(m: &'a Arc<Mutex<T>>, what: &str) -> Result<MutexGuard<'a, T>, FabError> {
    m.lock().map_err(|_| FabError::internal(format!("{what} lock poisoned")))
}

fn node_threads(node: &NodeRecord) -> u32 { extra_pos_u32(&node.extra, "threads").unwrap_or(node.total_cores) }

fn node_load_1m(node: &NodeRecord) -> Option<f64> {
    node.measured_load_1m.or_else(|| node.extra.get("load").and_then(Value::as_f64)).filter(|l| l.is_finite() && *l >= 0.0)
}

fn node_load_pct(node: &NodeRecord) -> Option<f64> {
    let threads = node_threads(node);
    node_load_1m(node).filter(|_| threads > 0).map(|l| (l / f64::from(threads)) * 100.0)
        .or_else(|| node.measured_idle_pct.filter(|i| i.is_finite()).map(|i| (100.0 - i).clamp(0.0, 100.0)))
}

/// Runs a job is judged beside, in its project and repo and on its node: those of its own command (true), or those of
/// every program its line runs (false).
type Work<'a> = (&'a str, &'a str, &'a str, bool, String);

/// Every program a job's line runs (crate::programs), not its shell.
fn programs_of(job: &JobRecord) -> Option<String> { Programs::of(&job.command).whole().or_else(|| crate::programs::family(&job.command)) }

fn works_of(job: &JobRecord) -> Vec<Work<'_>> {
    let Some(host) = job.assigned_host.as_deref() else { return Vec::new() };
    let work = |own, name| (job.project.as_str(), job.repo.as_str(), host, own, name);
    std::iter::once(work(true, JobEngine::kind_key(job).kind)).chain(programs_of(job).map(|p| work(false, p))).collect()
}

fn job_tree_key(job: &JobRecord) -> String {
    job.extra.get("tree").and_then(Value::as_str)
        .or_else(|| job.extra.get("tip").and_then(Value::as_str))
        .or(job.workdir.as_deref()).unwrap_or("").to_owned()
}

/// Whether `pid` names a live process (its group answers a signal-0 probe, or /proc holds it).
pub(crate) fn pid_alive(pid: u32) -> bool {
    pid > 0 && (fleetd_infra::isolation::process_group_alive(pid) || Path::new("/proc").join(pid.to_string()).is_dir())
}

fn is_running_job_live(job: &JobRecord, snap: &StoreSnapshot, engine: &JobEngine) -> Option<bool> {
    let att = current_attempt(snap, job);
    if let Some(b) = job.extra.get("process_alive").and_then(Value::as_bool)
        .or_else(|| att.and_then(|a| a.extra.get("process_alive")).and_then(Value::as_bool)) { return Some(b); }
    if let Some(pid) = att.and_then(|a| extra_u32(&a.extra, "pid")).or_else(|| extra_u32(&job.extra, "pid")) {
        return Some(pid_alive(pid));
    }
    job.current_attempt_id.as_deref().and_then(|aid| engine.executor_attempt_alive(aid))
}

fn is_game_mode_hold(hold: &NodeHold) -> bool {
    if hold.reason.starts_with(POWER_HOLD_PREFIX) || hold.reason.starts_with(MAINT_HOLD_PREFIX) { return false; }
    [hold.extra.get("kind").and_then(Value::as_str).unwrap_or(""), &hold.reason, &hold.holder]
        .iter().any(|s| s.to_ascii_lowercase().contains("game"))
}

fn extra_backing_alive(extra: &BTreeMap<String, Value>) -> bool {
    extra.get("work_active").or_else(|| extra.get("game_active")).and_then(Value::as_bool) == Some(true)
        || extra_u32(extra, "pid").is_some_and(pid_alive)
}

pub(crate) fn purpose_names_cards(purpose: &str) -> bool { !crate::store::purpose_cards(purpose).is_empty() }

fn load_pct_outside_fab(snap: &StoreSnapshot, node: &NodeRecord) -> Option<f64> {
    let threads = node_threads(node);
    let fab: u32 = snap.jobs.values()
        .filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running) && j.assigned_host.as_deref() == Some(node.host.as_str()))
        .map(|j| j.allocated_cores).fold(0u32, u32::saturating_add);
    if fab == 0 { return node_load_pct(node); }
    node_load_1m(node).filter(|_| threads > 0).map(|l| ((l - f64::from(fab)).max(0.0) / f64::from(threads)) * 100.0)
}

fn hold_has_backing(snap: &StoreSnapshot, cfg: &PlacementHealthConfig, host: &str, owner: &str, purpose: Option<&str>, extra: &BTreeMap<String, Value>) -> bool {
    let busy = snap.nodes.get(host).and_then(|n| load_pct_outside_fab(snap, n)).is_some_and(|p| p >= cfg.idle_fast_max_load_pct);
    purpose.is_some_and(purpose_names_cards) || has_attributed_job_on_or_pinned(snap, host, owner, booking_key_of(extra)) || extra_backing_alive(extra) || busy
}

/// A booking's id, as its record keeps it.
fn booking_key_of(extra: &BTreeMap<String, Value>) -> Option<&str> {
    extra.get("id").and_then(Value::as_str)
}

fn has_attributed_job_on_or_pinned(snap: &StoreSnapshot, host: &str, owner: &str, book_id: Option<&str>) -> bool {
    snap.jobs.values().any(|j| {
        matches!(j.state, JobState::Accepted | JobState::Dispatched | JobState::Running)
            && j.submitted_by == owner
            && book_id.is_none_or(|id| j.extra.get(crate::engine::BOOKING_KEY).and_then(Value::as_str) == Some(id))
            && (j.assigned_host.as_deref() == Some(host) || j.pin_host.as_deref() == Some(host))
    })
}

fn check_threads_over(snap: &StoreSnapshot, cfg: &PlacementHealthConfig, out: &mut Vec<Candidate>) {
    if cfg.threads_over_pct <= 0.0 { return; }
    for node in snap.nodes.values().filter(|n| n.status == NodeStatus::Online) {
        let (threads, Some(load)) = (node_threads(node), node_load_1m(node)) else { continue; };
        if threads == 0 { continue; }
        let pct = (load / f64::from(threads)) * 100.0;
        if pct > cfg.threads_over_pct {
            out.push(Candidate::new(
                "threads_over", node.host.clone(),
                format!("node {} load {:.2} exceeds {:.0}% of {} threads ({:.1}%)", node.host, load, cfg.threads_over_pct, threads, pct),
                json!({ "host": node.host, "load_1m": load, "threads": threads, "load_pct": pct, "threshold_pct": cfg.threads_over_pct }),
                CureAction::None,
            ));
        }
    }
}

/// How long a job has run in its present attempt.
fn elapsed_ms(snap: &StoreSnapshot, job: &JobRecord, now_ms: u64) -> u64 {
    now_ms.saturating_sub(current_attempt(snap, job).map_or(job.created_ms, |a| a.started_ms))
}

/// What nine of ten finished runs of each long-running job's own command took on its node, or of its programs there
/// when the command has fewer than `runaway_min_samples`; None when both have. Read once a job, when it first
/// passes `runaway_min_s`: `known` has those read. `live` is the sweep's copy, which holds no finished job; `all`
/// is the store itself.
fn usual_walls(live: &StoreSnapshot, all: &StoreSnapshot, cfg: &PlacementHealthConfig, known: &UsualWalls, now_ms: u64) -> UsualWalls {
    if cfg.runaway_p90_mult <= 0.0 { return BTreeMap::new(); }
    let long: Vec<&JobRecord> = live.jobs.values()
        .filter(|j| j.state == JobState::Running && !j.extra.contains_key(SLOW_TOLD_KEY) && elapsed_ms(live, j, now_ms) >= cfg.runaway_min_s.saturating_mul(1000)).collect();
    let unread: Vec<_> = long.iter().filter(|j| !known.contains_key(&j.job_id)).map(|j| (j.job_id.clone(), programs_of(j).unwrap_or_default(), works_of(j))).collect();
    let mut out: UsualWalls = long.iter().filter_map(|j| Some((j.job_id.clone(), known.get(&j.job_id)?.clone()))).collect();
    if unread.is_empty() { return out; }
    let mut walls: BTreeMap<_, Vec<u64>> = unread.iter().flat_map(|(_, _, works)| works).map(|work| (work.clone(), Vec::new())).collect();
    let places: BTreeSet<(&str, &str, &str)> = walls.keys().map(|(project, repo, host, ..)| (*project, *repo, *host)).collect();
    for job in all.jobs.values().filter(|j| j.state == JobState::Succeeded
        && j.assigned_host.as_deref().is_some_and(|h| places.contains(&(j.project.as_str(), j.repo.as_str(), h)))) {
        let wall_ms = current_attempt(all, job).and_then(|a| a.finished_ms.map(|f| f.saturating_sub(a.started_ms)))
            .or_else(|| job.finished_ms.map(|f| f.saturating_sub(job.created_ms))).filter(|&w| w > 0);
        let Some(w) = wall_ms else { continue };
        for work in works_of(job) { if let Some(runs) = walls.get_mut(&work) { runs.push(w); } }
    }
    walls.values_mut().for_each(|runs| runs.sort_unstable());
    out.extend(unread.into_iter().map(|(id, family, works)| {
        let usual = works.iter().find_map(|work| {
            let runs = walls.get(work).filter(|runs| runs.len() >= cfg.runaway_min_samples)?;
            let p90 = runs.get(((runs.len() as f64 * P90_QUANTILE).ceil() as usize).saturating_sub(1))?;
            Some(Usual { own: work.3, family: family.clone(), p90_ms: (*p90).max(1), runs: runs.len() })
        });
        (id, usual)
    }));
    out
}

/// A running job past `runaway_p90_mult` times what nine of ten finished runs of its own command took on its node. Judged
/// by that alone: work that waits by nature (on another machine, a card, a clock) took as long before. A command with too
/// few runs is judged by its programs' runs there, and only while it uses next to nothing: how long those took says little of it. Told to its submitter once, with
/// what fab knows of it, and never stopped.
fn check_runaway(snap: &StoreSnapshot, cfg: &PlacementHealthConfig, engine: &JobEngine, usual: &UsualWalls, now_ms: u64, out: &mut Vec<Candidate>) {
    for (job, usual) in usual.iter().filter_map(|(id, usual)| Some((snap.jobs.get(id)?, usual.as_ref()?))) {
        let Usual { own, family, p90_ms, runs } = usual;
        let elapsed_ms = elapsed_ms(snap, job, now_ms);
        if elapsed_ms as f64 <= *p90_ms as f64 * cfg.runaway_p90_mult { continue; }
        if !own && engine.busy_of(&job.job_id).is_none_or(|cores| cores >= QUIET_CORES) { continue; }
        let to: Vec<&str> = job.extra.get("serves").and_then(|s| s.get("seat")).and_then(Value::as_str).filter(|s| crate::route_read::is_fabd_atom(s)).into_iter().collect();
        let told = json!({ "at": now_ms / 1000, "to": to, "text": slow_words(engine, job, usual, elapsed_ms),
            "notice": if to.is_empty() { "no seat named" } else { "pending" } });
        out.push(Candidate::new(
            RUNAWAY_SENSOR, job.job_id.clone(),
            format!("job {} ({family}) elapsed {elapsed_ms}ms exceeds {:.1}x the p90 of its {} on its node ({p90_ms}ms over {runs} runs)", job.job_id, cfg.runaway_p90_mult, if *own { "command" } else { "programs" }),
            json!({ "job_id": job.job_id, "host": job.assigned_host, "family": family, "elapsed_ms": elapsed_ms, "p90_ms": p90_ms, "samples": runs, "multiplier": cfg.runaway_p90_mult }),
            CureAction::TellSubmitter { job_id: job.job_id.clone(), told },
        ));
    }
}

/// What a submitter is told of a job past its time: facts fab read, and no cause it did not.
fn slow_words(engine: &JobEngine, job: &JobRecord, Usual { own, family, p90_ms, runs }: &Usual, elapsed_ms: u64) -> String {
    let span = |ms: u64| if ms < 600_000 { format!("{} s", ms.div_ceil(1000)) } else { format!("{} min", ms / 60_000) };
    let used = match engine.busy_of(&job.job_id) {
        Some(cores) if cores >= 0.9 * f64::from(job.allocated_cores) => format!("uses {cores:.2} of its {} cores, all it holds", job.allocated_cores),
        Some(cores) => format!("uses {cores:.2} of its {} cores", job.allocated_cores),
        None => format!("holds {} cores, its use not read", job.allocated_cores),
    };
    let log = crate::job_log::source(engine.config_ref(), job).1.filter(|p| p.exists()).map(|p| crate::engine::read_log_tail(&p.to_string_lossy(), 8192));
    let last = log.as_ref().and_then(|raw| String::from_utf8_lossy(raw).lines().rev().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(200).collect::<String>()));
    let to_file = crate::programs::output_file(&job.command);
    let log = match (log.is_some(), last, to_file) {
        (_, Some(line), file) => format!("The last line of its log: {line:?}{}", file.map_or(String::new(), |f| format!(" (its script also sends output to a file, {f})"))),
        (true, None, Some(file)) => format!("Its log is empty: your script sends its output to a file ({file}), where fab cannot show it"),
        (true, None, None) => "Its log is empty".to_owned(),
        (false, _, _) => "Its log is not read here".to_owned(),
    };
    format!("fab job {} ({family}) has run {} on {}, where 9 of 10 of the {runs} finished runs of {} took at most {}. It {used} (asked {} to {}). {log}. fab does not stop it: `fab job top {}` shows what its processes do now.",
        job.job_id, span(elapsed_ms), job.assigned_host.as_deref().unwrap_or("its node"), if *own { "this command" } else { "the same programs" }, span(*p90_ms), job.min_cores, job.max_cores, job.job_id)
}

type DupGroupKey = (String, String, String, Vec<String>);

fn check_duplicate(snap: &StoreSnapshot, cfg: &PlacementHealthConfig, out: &mut Vec<Candidate>) {
    if !cfg.duplicate_enabled { return; }
    let mut groups: BTreeMap<DupGroupKey, Vec<(u64, String)>> = BTreeMap::new();
    for job in snap.jobs.values().filter(|j| matches!(j.state, JobState::Accepted | JobState::Dispatched | JobState::Running)) {
        groups.entry((job.project.clone(), job.repo.clone(), job_tree_key(job), job.command.clone())).or_default().push((job.created_ms, job.job_id.clone()));
    }
    for ((project, repo, tree, command), mut members) in groups {
        if members.len() < 2 { continue; }
        members.sort();
        let job_ids: Vec<String> = members.into_iter().map(|(_, id)| id).collect();
        let cmd_digest = sha256_hex(command.join("\0").as_bytes());
        let target = format!("{project}/{repo}:{tree}:{}", &cmd_digest[..12.min(cmd_digest.len())]);
        out.push(Candidate::new(
            "duplicate", target,
            format!("{} live jobs on {project}/{repo} tree '{tree}' with identical command: {}", job_ids.len(), job_ids.join(", ")),
            json!({ "project": project, "repo": repo, "tree": tree, "command": command, "job_ids": job_ids }),
            CureAction::None,
        ));
    }
}

/// A RUNNING job no attempt thread will finish and whose process is gone. One whose attempt is in flight (read with the
/// snapshot, under the store lock) is its thread's to end, even when its process has just exited.
fn check_stuck(snap: &StoreSnapshot, cfg: &PlacementHealthConfig, engine: &JobEngine, in_flight: &BTreeSet<String>, out: &mut Vec<Candidate>) {
    if !cfg.stuck_enabled { return; }
    for job in snap.jobs.values().filter(|j| j.state == JobState::Running) {
        if job.current_attempt_id.as_ref().is_some_and(|aid| in_flight.contains(aid)) { continue; }
        if is_running_job_live(job, snap, engine) == Some(false) {
            out.push(Candidate::new(
                "stuck", job.job_id.clone(),
                format!("running job {} on {:?} has no live process", job.job_id, job.assigned_host),
                json!({ "job_id": job.job_id, "attempt_id": job.current_attempt_id, "host": job.assigned_host }),
                CureAction::MarkStuckUnknown { job_id: job.job_id.clone(), attempt_id: job.current_attempt_id.clone() },
            ));
        }
    }
}

/// Who hears about a booking's warning and release: its holder and, when another caller made it (`--holder`), its maker.
pub fn booking_recipients(holder: &str, extra: &BTreeMap<String, Value>) -> Vec<String> {
    let mut to = vec![holder.to_owned()];
    if let Some(by) = extra.get(BOOKED_BY_KEY).and_then(Value::as_str).filter(|b| !b.is_empty() && *b != holder) { to.push(by.to_owned()); }
    to
}

/// A booking that shows no work past grace is warned once, addressed to its holder and its maker, and released only at a sweep `hold_without_work_warn_s` after the warning (0: released at grace, unwarned).
fn check_hold_without_work(snap: &StoreSnapshot, cfg: &PlacementHealthConfig, now_ms: u64, out: &mut Vec<Candidate>, rearm: &mut Vec<(String, String)>) {
    if !cfg.hold_without_work_enabled { return; }
    let grace_ms = cfg.hold_without_work_grace_s.saturating_mul(1000);
    let warn_ms = cfg.hold_without_work_warn_s.saturating_mul(1000);
    for b in snap.bookings.values() {
        let host = &b.host;
        if b.state != BookingState::Active || !b.is_live_at(now_ms) || b.is_yielded() || b.asked_whole() { continue; }
        let age_ms = now_ms.saturating_sub(b.active_since_ms.unwrap_or(b.created_ms));
        let warned_s = b.extra.get(IDLE_WARNED_KEY).and_then(|w| w.get("at")).and_then(Value::as_u64);
        if age_ms < grace_ms { continue; }
        if hold_has_backing(snap, cfg, host, &b.owner, Some(b.purpose()), &b.extra) {
            if warned_s.is_some() { rearm.push((host.clone(), b.key())); }
            continue;
        }
        let book_id = b.key();
        let mut details = json!({ "host": host, "hold_type": "booking", "owner": b.owner, "reason": b.reason, "age_s": age_ms / 1000, "book_id": book_id });
        let release = warn_ms == 0 || warned_s.is_some_and(|at| now_ms >= at.saturating_mul(1000).saturating_add(warn_ms));
        if release {
            out.push(Candidate::with_cause(
                "hold_without_work", format!("placement_health:hold_without_work:booking:{host}:{book_id}"), host.clone(),
                format!("booking on {host} by {} ('{}') has no backing work after {}s", b.owner, b.reason, age_ms / 1000),
                details, CureAction::ReleaseBooking { host: host.clone(), book_id },
            ));
        } else if warned_s.is_none() {
            let (at_s, release_s) = (now_ms / 1000, now_ms.saturating_add(warn_ms) / 1000);
            let to = booking_recipients(&b.owner, &b.extra);
            let warning = json!({ "at": at_s, "release_at": release_s, "to": to, "notice": "pending" });
            if let Some(m) = details.as_object_mut() { m.insert("warning".to_owned(), warning.clone()); }
            out.push(Candidate::with_cause(
                "hold_without_work", format!("placement_health:hold_without_work:booking_warn:{host}:{book_id}"), host.clone(),
                format!("booking {book_id} on {host} by {} ('{}') has no backing work after {}s: warned {}; released at the first sweep from {release_s} unless work loads {host} outside fab or its purpose names its cards (cards=CARD)",
                    b.owner, b.reason, age_ms / 1000, to.join(", ")),
                details, CureAction::WarnBooking { host: host.clone(), book_id, warning },
            ));
        }
    }
    for (host, h) in &snap.node_holds {
        if h.expires_ms.is_none_or(|e| e > now_ms) && is_game_mode_hold(h) && now_ms.saturating_sub(h.created_ms) >= grace_ms
            && !hold_has_backing(snap, cfg, host, &h.holder, None, &h.extra) {
            let age_ms = now_ms.saturating_sub(h.created_ms);
            out.push(Candidate::with_cause(
                "hold_without_work", format!("placement_health:hold_without_work:game_hold:{host}"), host.clone(),
                format!("game-mode hold on {host} by {} ('{}') has no backing work after {}s", h.holder, h.reason, age_ms / 1000),
                json!({ "host": host, "hold_type": "game_mode", "holder": h.holder, "reason": h.reason, "age_s": age_ms / 1000 }),
                CureAction::ReleaseGameHold(host.clone()),
            ));
        }
    }
}

/// Fab work queued past `booking.ci_backlog_yield_s` that a live booking stands in front of: the booking yields its cores and memory (node.book yield), its holder and maker are told which queue took them, and the row names that queue.
pub(crate) fn ci_backlog_queue<'a>(snap: &'a StoreSnapshot, refused: &BTreeSet<String>, host: &str, book_ids: &[&str], now_ms: u64, since_ms: u64, window_ms: u64) -> Vec<(u64, &'a str)> {
    let mut queued: Vec<(u64, &str)> = snap.jobs.values().filter(|j| {
        refused.contains(&j.job_id) && j.state == JobState::Accepted && j.assigned_host.is_none() && j.displaced_by.is_none()
            && !j.extra.get(crate::engine::BOOKING_KEY).and_then(Value::as_str).is_some_and(|id| book_ids.contains(&id))
            && j.pin_host.as_deref().is_none_or(|p| p == host) && !j.exclude_hosts.iter().any(|h| h == host)
    }).filter_map(|j| {
        let queued_at = if j.queued_ms > 0 { j.queued_ms } else { j.created_ms };
        let waited = now_ms.saturating_sub(queued_at.max(since_ms));
        (waited >= window_ms).then_some((waited, j.job_id.as_str()))
    }).collect();
    queued.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    queued
}

/// The queue a yield or an ask names: how many jobs, the longest wait and their ids.
pub(crate) fn ci_backlog_why(cfg: &PlacementHealthConfig, host: &str, queued: &[(u64, &str)]) -> String {
    let oldest_s = queued.first().map_or(0, |q| q.0 / 1000);
    format!("booking.ci_backlog_yield_s={}: {} fab jobs queued for {host} past it (oldest {oldest_s}s): {}",
        cfg.ci_backlog_yield_s, queued.len(), queued.iter().map(|q| q.1).collect::<Vec<_>>().join(", "))
}

fn check_ci_backlog(snap: &StoreSnapshot, cfg: &PlacementHealthConfig, engine: &JobEngine, now_ms: u64, out: &mut Vec<Candidate>) {
    if !cfg.ci_backlog_yield_enabled { return; }
    let window_ms = cfg.ci_backlog_yield_s.saturating_mul(1000);
    // Of a node's bookings one yields a sweep, the lowest prio and then the latest made: what it gives back may be enough.
    let mut in_front: Vec<&NodeBooking> = snap.bookings.values().collect();
    in_front.sort_by_key(|b| (&b.host, b.prio(), std::cmp::Reverse(b.created_ms)));
    let mut yields_on = "";
    for b in in_front {
        let host = &b.host;
        if host == yields_on { continue; }
        // A cards-only booking holds no cores or memory: nothing to yield. One asked whole wants the node empty.
        if !b.is_live_at(now_ms) || b.is_yielded() || b.holds_cards_only() || b.is_fixed() || b.asked_whole() { continue; }
        let book_id = b.key();
        // A holder's job that waits for its cores comes before the queue behind them (engine::booking_loan).
        if cfg.ci_backlog_keep.contains(&book_id) || engine.booking_waits(snap, b) > 0 { continue; }
        // From its making, not its drain's end: work that waited behind the drain has waited behind the booking.
        let since_ms = b.created_ms;
        // Refused while this booking stood, so the booking is in front of it.
        let refused = engine.refused_for_booking(host, since_ms);
        let queued = ci_backlog_queue(snap, &refused, host, b.book_id().as_slice(), now_ms, since_ms, window_ms);
        let Some(&(oldest_ms, _)) = queued.first() else { continue; };
        yields_on = host;
        let oldest_s = oldest_ms / 1000;
        let ids: Vec<&str> = queued.iter().map(|(_, id)| *id).collect();
        // The holder alone: the maker under --holder is often a principal or host alias, no seat to tell.
        let to = vec![b.owner.clone()];
        let held = match (b.booked_cores(), b.booked_mem_gb()) {
            (None, None) => "the whole node".to_owned(),
            (c, m) => [c.map(|c| format!("{c} cores")), m.map(|m| format!("{m} GB of memory"))].into_iter().flatten().collect::<Vec<_>>().join(" and "),
        };
        let why = ci_backlog_why(cfg, host, &queued);
        // Idle cores given away are the booking doing its work: its own record says when.
        let used = extra_backing_alive(&b.extra) || snap.nodes.get(host).and_then(|n| load_pct_outside_fab(snap, n)).is_some_and(|p| p >= cfg.idle_fast_max_load_pct);
        out.push(Candidate::with_cause(
            CI_BACKLOG_SENSOR, format!("placement_health:{CI_BACKLOG_SENSOR}:{host}:{book_id}"), host.clone(),
            format!("booking {book_id} on {host} held by {} yields {held} to {} fab jobs queued past {}s (oldest {oldest_s}s): {}; told {}",
                b.owner, ids.len(), cfg.ci_backlog_yield_s, ids.join(", "), if used { to.join(", ") } else { "nobody, it was idle".to_owned() }),
            json!({ "host": host, "book_id": book_id, "holder": b.owner, "to": to, "held": held,
                    "queue": { "jobs": ids.len(), "oldest_s": oldest_s, "window_s": cfg.ci_backlog_yield_s, "job_ids": ids } }),
            CureAction::YieldBooking { host: host.clone(), book_id, why, to, used },
        ));
    }
}

fn commit_store_cure(engine: &JobEngine, mutate: impl FnOnce(&mut StoreSnapshot) -> bool) -> bool {
    engine.store_ref().lock().ok().is_some_and(|mut g| mutate(g.snapshot_mut()) && g.commit().is_ok())
}

fn execute_cure(engine: &JobEngine, action: &CureAction, now_ms: u64, details: &mut Value) -> (bool, Option<String>) {
    match action {
        CureAction::None => (false, None),
        CureAction::ReleaseBooking { host, book_id } => {
            let why = format!("placement_health: hold_without_work after {}s", details.get("age_s").and_then(Value::as_u64).unwrap_or(0));
            if engine.release_booking(host, Some(book_id), "fabd/placement_health", Some(&why), Some("hold_without_work")).ok().and_then(|r| r.get("released").and_then(Value::as_bool)) == Some(true) {
                engine.ring_dispatch();
                return (true, Some("released_booking".to_owned()));
            }
            (false, None)
        }
        CureAction::WarnBooking { host, book_id, warning } => {
            // The warning rides the booking: engine::booking_notice delivers it, never under this sweep's store lock.
            let warned = commit_store_cure(engine, |s| {
                let Some(b) = s.bookings.find_mut(host, book_id).filter(|b| !b.extra.contains_key(IDLE_WARNED_KEY)) else { return false; };
                b.extra.insert(IDLE_WARNED_KEY.to_owned(), warning.clone());
                true
            });
            if warned { engine.ring_dispatch(); (false, Some("warned_booking".to_owned())) } else { (false, None) }
        }
        CureAction::YieldBooking { host, book_id, why, to, used } => {
            let args = json!({ "action": "yield", "id": book_id, "why": why, "by": "fabd/placement_health" });
            if engine.book_node_action(host, "fabd/placement_health", &args).is_err() { return (false, None); }
            // A notice rides the yield record: engine::booking_notice delivers it to the holder, never under this lock.
            commit_store_cure(engine, |s| {
                let Some(y) = s.bookings.find_mut(host, book_id)
                    .and_then(|b| b.extra.get_mut(YIELDED_KEY)).and_then(Value::as_object_mut) else { return false; };
                y.insert("to".to_owned(), json!(to));
                y.insert("notice".to_owned(), json!(if *used { "pending" } else { "none" }));
                true
            });
            engine.ring_dispatch();
            (true, Some("yielded_booking".to_owned()))
        }
        CureAction::TellSubmitter { job_id, told } => {
            // The notice rides the job: engine::booking_notice delivers it, never under this sweep's store lock.
            let told = commit_store_cure(engine, |s| {
                let Some(job) = s.jobs.get_mut(job_id).filter(|j| j.state == JobState::Running && !j.extra.contains_key(SLOW_TOLD_KEY)) else { return false; };
                job.extra.insert(SLOW_TOLD_KEY.to_owned(), told.clone());
                true
            });
            (false, told.then(|| "told_submitter".to_owned()))
        }
        CureAction::ReleaseGameHold(host) => {
            if commit_store_cure(engine, |s| s.node_holds.get(host).is_some_and(is_game_mode_hold) && crate::node_drain::end(s, host, is_game_mode_hold, now_ms).is_some()) {
                engine.ring_dispatch();
                (true, Some("released_game_hold".to_owned()))
            } else { (false, None) }
        }
        CureAction::MarkStuckUnknown { job_id, attempt_id } => {
            let transitioned = commit_store_cure(engine, |s| {
                let Some(job) = s.jobs.get_mut(job_id) else { return false; };
                if job.state != JobState::Running || !job.state.can_transition_to(JobState::Unknown) { return false; }
                job.state = JobState::Unknown; job.assigned_host = None; job.allocated_cores = 0;
                job.updated_ms = now_ms; job.revision = job.revision.saturating_add(1);
                job.extra.insert("last_reason".to_owned(), json!(STUCK_UNKNOWN_REASON));
                if let Some(att) = attempt_id.as_deref().and_then(|aid| s.attempts.get_mut(aid)).filter(|a| a.state.can_transition_to(JobState::Unknown)) {
                    att.state = JobState::Unknown; att.finished_ms = Some(now_ms); att.reason = Some(STUCK_UNKNOWN_REASON.to_owned());
                }
                true
            });
            if transitioned { engine.clear_job_claims(job_id); engine.ring_dispatch(); (true, Some("marked_unknown".to_owned())) }
            else { (false, None) }
        }
    }
}

fn new_event_id() -> String { format!("ph_{}", hex_encode(&random_bytes::<8>().unwrap_or([0u8; 8]))) }

fn emit_finding_rows(data_dir: &Path, f: &PlacementHealthFinding, now_ms: u64) -> (bool, bool) {
    let base = json!({ "schema": 1, "event_id": f.event_id, "sensor": f.sensor, "cause": f.cause, "target": f.target, "ts_ms": now_ms, "summary": f.summary, "cured": f.cured, "cure": f.cure, "details": f.details });
    let (mut ev, mut owner) = (base.clone(), base);
    if let Some(m) = ev.as_object_mut() { m.insert("event".into(), json!(format!("placement_health.{}", f.sensor))); }
    if let Some(m) = owner.as_object_mut() {
        m.extend([("id".into(), json!(f.owner_row_id)), ("kind".into(), json!("owner")), ("report_kind".into(), json!("owner")), ("producer".into(), json!("placement-health")), ("title".into(), json!(format!("placement-health {}: {}", f.sensor, f.target)))]);
    }
    let append = |name, row| append_checked(&data_dir.join(name), row, AppendOptions::default(), Some(data_dir)).0;
    (append(DEFAULT_EVENTS_FILE_NAME, &ev), append(DEFAULT_OWNER_ROWS_FILE_NAME, &owner))
}

/// Run one placement-health sweep against `engine` at `now_ms`.
pub(crate) fn run_sweep(engine: &JobEngine, now_ms: u64) -> Result<PlacementHealthReport, FabError> { run_scoped(engine, now_ms, SweepScope::Full) }

fn run_scoped(engine: &JobEngine, now_ms: u64, scope: SweepScope) -> Result<PlacementHealthReport, FabError> {
    let mut known = lock_or(engine.placement_health_state(), "placement_health")?.usual.clone();
    // Work with too few finished runs may have enough by now: read again at each full sweep, not at those between.
    if scope == SweepScope::Full { known.retain(|_, usual| usual.is_some()); }
    let (snap, cfg, in_flight, usual) = {
        let guard = lock_or(engine.store_ref(), "store")?;
        let snap = guard.snapshot().live_work();
        let cfg = effective_config(&engine.config_ref().placement_health, &snap.settings);
        // The one check that reads finished jobs takes its walls from them here; the sweep's copy holds the live work only.
        let usual = if cfg.enabled { usual_walls(&snap, guard.snapshot(), &cfg, &known, now_ms) } else { BTreeMap::new() };
        let in_flight = engine.attempts_in_flight().lock().map(|s| s.clone()).unwrap_or_default();
        (snap, cfg, in_flight, usual)
    };
    if !cfg.enabled {
        return Ok(PlacementHealthReport { enabled: false, checked_at_ms: now_ms, findings: Vec::new(), active_latches: Vec::new(), events_emitted: 0, owner_rows_emitted: 0, cures_applied: 0 });
    }
    let (mut candidates, mut rearm) = (Vec::new(), Vec::new());
    let (newly_latched, active_latches) = {
        let mut st = lock_or(engine.placement_health_state(), "placement_health")?;
        if scope == SweepScope::Full {
            check_threads_over(&snap, &cfg, &mut candidates);
            check_duplicate(&snap, &cfg, &mut candidates);
            check_stuck(&snap, &cfg, engine, &in_flight, &mut candidates);
            check_hold_without_work(&snap, &cfg, now_ms, &mut candidates, &mut rearm);
        }
        check_ci_backlog(&snap, &cfg, engine, now_ms, &mut candidates);
        check_runaway(&snap, &cfg, engine, &usual, now_ms, &mut candidates);
        st.usual = usual;
        let current_causes: BTreeSet<String> = candidates.iter().map(|c| c.cause.clone()).collect();
        // A sweep between full ones judges the backlog and the jobs past their time; other latches wait for the next full one.
        let judged = [CI_BACKLOG_SENSOR, RUNAWAY_SENSOR].map(|s| format!("placement_health:{s}:"));
        st.active_latches.retain(|c| current_causes.contains(c) || (scope == SweepScope::Backlog && !judged.iter().any(|p| c.starts_with(p))));
        let fresh: Vec<Candidate> = candidates.into_iter().filter(|c| st.active_latches.insert(c.cause.clone())).collect();
        (fresh, st.active_latches.iter().cloned().collect::<Vec<_>>())
    };
    if cfg.cure_enabled {
        for (host, key) in &rearm {
            commit_store_cure(engine, |s| s.bookings.find_mut(host, key).is_some_and(|b| b.extra.remove(IDLE_WARNED_KEY).is_some()));
        }
    }
    let data_dir = &engine.config_ref().data_dir;
    let mut findings = Vec::with_capacity(newly_latched.len());
    let (mut events_emitted, mut owner_rows_emitted, mut cures_applied) = (0usize, 0usize, 0usize);
    for mut cand in newly_latched {
        let (cured, cure) = if cfg.cure_enabled { execute_cure(engine, &cand.cure, now_ms, &mut cand.details) } else { (false, None) };
        if cured { cures_applied += 1; }
        let event_id = new_event_id();
        let finding = PlacementHealthFinding {
            sensor: cand.sensor.to_owned(), cause: cand.cause, target: cand.target,
            owner_row_id: format!("owner_{event_id}"), event_id, summary: cand.summary, cured, cure, details: cand.details,
        };
        let (ev_ok, row_ok) = emit_finding_rows(data_dir, &finding, now_ms);
        events_emitted += usize::from(ev_ok);
        owner_rows_emitted += usize::from(row_ok);
        findings.push(finding);
    }
    Ok(PlacementHealthReport { enabled: true, checked_at_ms: now_ms, findings, active_latches, events_emitted, owner_rows_emitted, cures_applied })
}

/// Run a scheduled sweep when `placement_health.interval_s` has elapsed since the previous one.
pub(crate) fn maybe_run_scheduled(engine: &JobEngine, now_ms: u64) -> Result<Option<PlacementHealthReport>, FabError> {
    let cfg = effective_config(&engine.config_ref().placement_health, &lock_or(engine.store_ref(), "store")?.snapshot().settings);
    let scope = {
        let mut st = lock_or(engine.placement_health_state(), "placement_health")?;
        if st.is_due(now_ms, &cfg) { st.mark_scheduled(now_ms); Some(SweepScope::Full) }
        else if st.backlog_due(now_ms, &cfg) { st.last_backlog_ms = now_ms; Some(SweepScope::Backlog) }
        else { None }
    };
    let Some(scope) = scope else { return Ok(None); };
    run_scoped(engine, now_ms, scope).map(Some)
}
