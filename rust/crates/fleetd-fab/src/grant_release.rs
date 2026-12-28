//! Elastic grant-release round, count-free `PASSED OVER:` queue reasons, and
//! `hub_port_preview` / `PLACEMENT_UNSATISFIABLE` placement wait handling.

use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

pub const RESERVE_CLASSES: &[&str] = &["land", "keeper", "gate-authority"];
pub const DEFAULT_PUSH_PROOF_CLASS: &str = "push-proof";
pub const DEFAULT_BUSY_WINDOW_S: u64 = 300;
pub const DEFAULT_BUSY_WINDOW_FAB_S: u64 = 60;
pub const DEFAULT_GRANT_RELEASE_INTERVAL_S: u64 = 60;
pub const DEFAULT_GRANT_RELEASE_MARGIN: f64 = 1.25;
pub const DEFAULT_GRANT_RELEASE_FLOOR_CORES: u32 = 1;
pub const DEFAULT_GRANT_RELEASE_GROW_SHARE: f64 = 1.0;
/// A GROW whose post-grow usage stays at or under `from * UNUSED_GROW_TOLERANCE` is treated as unused
/// (matches live fabd census: `used <= pre_grow_claim * 1.1`), capping future GROWs and `owed_least`
/// until a later reading beats that level or a docker CFS-capped job's re-probe backoff elapses.
const UNUSED_GROW_TOLERANCE: f64 = 1.1;
/// Base and maximum exponential backoff (5m -> 10m -> 20m) for a docker CFS-capped job to re-probe
/// after an unused GROW, since it cannot burst past its `--cpus=claim` quota on its own.
const DOCKER_REPROBE_BASE_S: f64 = 300.0;
const DOCKER_REPROBE_MAX_S: f64 = 1200.0;
/// Maximum exponential backoff multiplier (2x -> 4x -> 8x of `grant_release_interval_s`) after
/// consecutive unused elastic GROWs are shrunk back without sustaining use past the prior claim.
const UNUSED_GROW_BACKOFF_MAX_FACTOR: u32 = 8;
/// job.grant_release_grow_min_factor: a GROW gives at least this many times the claim it grows from.
pub const DEFAULT_GRANT_RELEASE_GROW_MIN_FACTOR: f64 = 2.0;
/// The policy key of `GrantReleasePolicy::grant_release_grow_min_factor`.
pub const POLICY_KEY_GRANT_RELEASE_GROW_MIN_FACTOR: &str = "job.grant_release_grow_min_factor";
pub const DEFAULT_GRANT_RELEASE_RESERVE: bool = true;
pub const DEFAULT_LEARNED_CLAIM_FRESH_S: f64 = 900.0;
pub const DEFAULT_HUB_PORT_PLACE_WAIT_S: u64 = 1800;
pub const HUB_PORT_WAIT_DELAYS_S: (u64, u64) = (5, 60);
pub const PASSED_OVER: &str = "PASSED OVER: ";
pub const PLACEMENT_UNKNOWN: &str = "PLACEMENT_UNKNOWN";
pub const PLACEMENT_UNSATISFIABLE: &str = "PLACEMENT_UNSATISFIABLE";
pub const DOOR_SETTING_HUB_PORT_PLACE_WAIT_S: &str = "hub_port_place_wait_s";
pub const POLICY_KEY_HUB_PORT_PLACE_WAIT_S: &str = "client.hub_port_place_wait_s";

/// Policy settings governing elastic grant release and hub-port placement waits.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantReleasePolicy {
    pub busy_window_s: u64, pub busy_window_fab_s: u64, pub grant_release_interval_s: u64,
    pub grant_release_margin: f64, pub grant_release_floor_cores: u32, pub grant_release_grow_share: f64,
    /// job.grant_release_grow_min_factor (1 to 4, default 2): the least jump of a GROW, as a factor of the claim it
    /// grows from. A GROW goes to max(ceil(newest reading x job.grant_release_margin), ceil(claim x this)), then no
    /// further than its ceiling (`grow_ceiling`) and the free cores. 1: no forced jump, the reading alone decides; 2: a
    /// reading at its claim doubles it.
    pub grant_release_grow_min_factor: f64,
    pub grant_release_reserve: bool, pub learned_claim_fresh_s: f64, pub push_proof_class: Option<String>,
    pub cores_min_share: BTreeMap<String, f64>, pub hub_port_place_wait_s: u64, pub gate_keeps_width: bool,
}

impl Default for GrantReleasePolicy {
    fn default() -> Self {
        Self {
            busy_window_s: DEFAULT_BUSY_WINDOW_S, busy_window_fab_s: DEFAULT_BUSY_WINDOW_FAB_S,
            grant_release_interval_s: DEFAULT_GRANT_RELEASE_INTERVAL_S, grant_release_margin: DEFAULT_GRANT_RELEASE_MARGIN,
            grant_release_floor_cores: DEFAULT_GRANT_RELEASE_FLOOR_CORES, grant_release_grow_share: DEFAULT_GRANT_RELEASE_GROW_SHARE,
            grant_release_grow_min_factor: DEFAULT_GRANT_RELEASE_GROW_MIN_FACTOR,
            grant_release_reserve: DEFAULT_GRANT_RELEASE_RESERVE, learned_claim_fresh_s: DEFAULT_LEARNED_CLAIM_FRESH_S,
            push_proof_class: Some(DEFAULT_PUSH_PROOF_CLASS.to_string()),
            cores_min_share: BTreeMap::from([("land".into(), 0.0), ("keeper".into(), 0.0), ("gate-authority".into(), 0.0), ("bulk".into(), 0.25)]),
            hub_port_place_wait_s: DEFAULT_HUB_PORT_PLACE_WAIT_S, gate_keeps_width: true,
        }
    }
}

fn finite_in(v: f64, lo: f64, hi: f64) -> bool { v.is_finite() && (lo..=hi).contains(&v) }

/// The settings `GrantReleasePolicy` holds. Each is read live: a `config.set` of one lays over fabd's policy file
/// at the next read (`effective_policy`), as crate::gate_calm's keys do, so an admin's tweak moves the next grant
/// round with no restart.
pub(crate) fn live_key(k: &str) -> bool {
    matches!(k, "placement.gate_keeps_width" | "job.grant_release_reserve" | "job.busy_window_s" | "job.busy_window_fab_s"
        | "job.grant_release_interval_s" | "job.grant_release_margin" | "job.grant_release_grow_share"
        | POLICY_KEY_GRANT_RELEASE_GROW_MIN_FACTOR | "placement.learned_claim_fresh_s" | POLICY_KEY_HUB_PORT_PLACE_WAIT_S | DOOR_SETTING_HUB_PORT_PLACE_WAIT_S)
}

/// One setting of `live_key` into `policy`, judged as fabd's policy file and a live `config.set` both are: a value the
/// round cannot use is refused, never kept and dropped at each read. Ok(false): not a grant setting.
pub fn apply_policy_entry(policy: &mut GrantReleasePolicy, k: &str, v: &Value) -> Result<bool, String> {
    // Accept 2.0 like 2, but never truncate (0.5 would disable rounds) or saturate at 2^64.
    let whole = |v: &Value| v.as_u64().or_else(|| v.as_f64()
        .filter(|f| (0.0..u64::MAX as f64).contains(f) && f.fract() == 0.0).map(|f| f as u64));
    let flag = |v: &Value| v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"));
    match k {
        "placement.gate_keeps_width" => policy.gate_keeps_width = flag(v)?,
        "job.grant_release_reserve" => policy.grant_release_reserve = flag(v)?,
        "job.busy_window_s" => policy.busy_window_s = whole(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number of seconds >= 1"))?,
        "job.busy_window_fab_s" => policy.busy_window_fab_s = whole(v).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number of seconds >= 1"))?,
        "job.grant_release_interval_s" => policy.grant_release_interval_s = whole(v).ok_or_else(|| format!("policy.{k} must be a whole number of seconds (0: no grant round)"))?,
        "job.grant_release_margin" => policy.grant_release_margin = v.as_f64().filter(|f| finite_in(*f, 1.0, 4.0)).ok_or_else(|| format!("policy.{k} must be a number from 1 to 4"))?,
        "job.grant_release_grow_share" => policy.grant_release_grow_share = v.as_f64().filter(|f| f.is_finite() && *f > 0.0 && *f <= 4.0).ok_or_else(|| format!("policy.{k} must be above 0 and at most 4"))?,
        POLICY_KEY_GRANT_RELEASE_GROW_MIN_FACTOR => policy.grant_release_grow_min_factor = v.as_f64().filter(|f| valid_grow_min_factor(*f)).ok_or_else(|| GROW_MIN_FACTOR_RULE.to_owned())?,
        "placement.learned_claim_fresh_s" => policy.learned_claim_fresh_s = v.as_f64().filter(|f| f.is_finite() && *f >= 1.0).ok_or_else(|| format!("policy.{k} must be at least 1"))?,
        POLICY_KEY_HUB_PORT_PLACE_WAIT_S | DOOR_SETTING_HUB_PORT_PLACE_WAIT_S => policy.hub_port_place_wait_s = whole(v).ok_or_else(|| format!("policy.{k} must be a whole number of seconds"))?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// fabd's policy file (`base`) with each live `config.set` of a `live_key` laid over it: what every reader of the grant
/// policy reads (JobEngine::grant_policy). Borrowed when no grant setting was set live.
pub fn effective_policy<'a>(base: &'a GrantReleasePolicy, settings: &BTreeMap<String, Value>) -> Cow<'a, GrantReleasePolicy> {
    let mut live = settings.iter().filter(|(k, _)| live_key(k)).peekable();
    if live.peek().is_none() { return Cow::Borrowed(base); }
    let mut policy = base.clone();
    // config.set refused every value apply_policy_entry refuses, so none is dropped here.
    for (k, v) in live { let _ = apply_policy_entry(&mut policy, k, v); }
    Cow::Owned(policy)
}
/// What a policy file or a live `config.set` of job.grant_release_grow_min_factor must hold.
pub const GROW_MIN_FACTOR_RULE: &str = "policy.job.grant_release_grow_min_factor must be a number from 1 to 4";
pub fn valid_grow_min_factor(v: f64) -> bool { finite_in(v, 1.0, 4.0) }
fn ask_cores(ask: &CoreAsk) -> u32 { (ask.cpu_millicores / 1000).max(1) as u32 }
fn held_cores(state: &RunningJobGrantState) -> u32 { state.granted.unwrap_or_else(|| ask_cores(&state.ask)) }
fn ceil_cores(v: f64, floor: u32) -> u32 { ((v - 1e-9).ceil() as i64).max(i64::from(floor)) as u32 }

impl GrantReleasePolicy {
    pub fn is_reserve_class(&self, cls: &str) -> bool {
        RESERVE_CLASSES.contains(&cls) || self.push_proof_class.as_deref() == Some(cls)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreAsk {
    pub cpu_millicores: u64, pub cpu_min_millicores: Option<u64>, pub cores_exact: Option<String>,
    pub is_gate: bool, pub job_class: String,
    /// The submit held its placement hard (`--strict WHY`): its least is a need it declared, so no move takes it under that.
    pub strict: bool,
}

/// One reading of a running job's CPU counter (its scope's cpu.stat usage_usec, which counts the run's whole life).
/// `launch` marks the reading the engine puts at the job's launch (its counter's zero, `JobEngine::sample_busy`) when its
/// first real reading comes with no earlier one kept (a fabd restart wipes them): the pair from it to that reading is the
/// run's exact mean, not a gap in the readings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuSample { pub when_s: f64, pub cpu_usec: u64, pub launch: bool }

impl CpuSample {
    /// A reading the node made.
    pub fn read(when_s: f64, cpu_usec: u64) -> Self { Self { when_s, cpu_usec, launch: false } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantDirection { Grow, Shrink }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantMove { pub cores: u32, pub direction: GrantDirection, pub why: String }

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LastGrantMove { pub at_mono_s: f64, pub ok: bool, pub grew_mono_s: Option<f64>, pub shrunk: bool, pub grew_sample: Option<(f64, u64)> }

/// An in-flight elastic GROW (`from` -> `to` at `at_s`) awaiting post-grow samples to prove the job
/// uses more than its pre-grow claim.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingGrow { from: u32, to: u32, at_s: f64 }

/// Active cap recorded after a GROW went unused and was shrunk back for idleness.
#[derive(Debug, Clone, Copy, PartialEq)]
struct UnusedGrowCap {
    cap_cores: u32,
    from_cores: u32,
    observed_use: f64,
    capped_at_s: f64,
    backoff_until_s: f64,
    rounds: u32,
}

/// Per-job memory of unused elastic GROWs so single-threaded work cannot loop 1->6->1->6,
/// wavy jobs back off exponentially (`2x -> 4x -> 8x` of `grant_release_interval_s`) across
/// consecutive unused grows, and phantom `owed_least` debt is not held during backoff.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UnusedGrowState {
    pending: Option<PendingGrow>,
    cap: Option<UnusedGrowCap>,
    unused_rounds: u32,
    last_unused_shrink_s: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunningJobGrantState {
    pub ask: CoreAsk, pub granted: Option<u32>, pub claim_placed: Option<u32>, pub claim_ceiling: Option<u32>,
    pub claim_core_s: Option<f64>, pub claim_since_s: Option<f64>, pub running_since_s: Option<f64>,
    pub grant_by: Option<String>, pub unmetered: Vec<String>, pub docker_metered: bool, pub docker_grow: bool,
    /// Filled on the planning copy from the job's kind, its priority and placement.gate_min_cores (JobEngine::idle_floor).
    /// Only sampled idle release uses it, not admission or the return of borrowed cores.
    pub idle_floor: u32,
    /// Tracks whether a recent GROW was actually used; caps futile re-grows and phantom `owed_least` debt.
    pub unused_grow: UnusedGrowState,
    /// Sticky across daemon restarts (`job.extra["grant_shrunk"]` / `grant_min_seen < placed`): once shrunk,
    /// a metered docker job never re-enters blind ceiling growth even if adopted back at `placed_cores`.
    pub ever_shrunk: bool,
}

/// Stateful per-attempt memory across `grant_round` passes.
#[derive(Debug, Clone, Default)]
pub struct GrantRoundTracker { pub memory: BTreeMap<String, LastGrantMove> }

impl GrantRoundTracker {
    pub fn new() -> Self { Self::default() }

    /// One round over the running jobs: each `(key, state, samples, contested)`, where `contested` names the job waiting
    /// for cores on its node that is no less urgent than it (`grant_move`), if any.
    /// Look up placement history only for an eligible, contested grant missing a window. The
    /// estimate is never a CPU sample and goes through the same resize acknowledgement and backoff.
    pub fn run_round(&mut self, jobs: &mut [(&str, &mut RunningJobGrantState, &[CpuSample], Option<&str>)], moment_s: f64, now_mono_s: f64, policy: &GrantReleasePolicy,
        mut prior: impl FnMut(&str) -> Option<(u32, String)>, mut resize_fn: impl FnMut(&str, &mut GrantMove) -> bool,
    ) -> Vec<(String, GrantMove, bool)> {
        if policy.grant_release_interval_s == 0 { return Vec::new(); }
        let (mut live, mut applied) = (BTreeSet::new(), Vec::new());
        for (key, state, samples, contested) in jobs.iter_mut() {
            live.insert((*key).to_string());
            observe_samples(state, samples, policy);
            let prev = self.memory.get(*key).copied();
            let (mut mv, from_prior) = match grant_move(state, samples, moment_s, now_mono_s, prev, policy, *contested) {
                Some(mv) => (mv, false),
                None => {
                    let Some(waiter) = *contested else { continue };
                    if prev.is_some_and(|p| now_mono_s - p.at_mono_s < policy.grant_release_interval_s as f64) { continue; }
                    let Some(mv) = prior_shrink(state, samples, moment_s, policy, waiter, || prior(key)) else { continue };
                    (mv, true)
                }
            };
            let from = held_cores(state);
            // The resize may take less than the move asked (a GROW clamped to its node's claim room) and says so in mv.
            let ok = resize_fn(key, &mut mv);
            if ok {
                move_claim(state, mv.cores, moment_s);
                if mv.direction == GrantDirection::Grow {
                    record_grow(state, from, mv.cores, now_mono_s);
                } else if !from_prior {
                    record_idle_shrink(state, samples, mv.cores, now_mono_s, policy);
                } else {
                    record_forced_shrink(state, mv.cores);
                }
            }
            let grew_mono_s = if mv.direction == GrantDirection::Grow && ok { Some(now_mono_s) } else { prev.and_then(|p| p.grew_mono_s) };
            let grew_sample = if mv.direction == GrantDirection::Grow && ok {
                samples.last().map(|s| (s.when_s, s.cpu_usec))
            } else {
                prev.and_then(|p| p.grew_sample)
            };
            let shrunk = prev.is_some_and(|p| p.shrunk) || from < placed_cores(state) || (mv.direction == GrantDirection::Shrink && ok);
            self.memory.insert((*key).to_string(), LastGrantMove { at_mono_s: now_mono_s, ok, grew_mono_s, shrunk, grew_sample });
            applied.push(((*key).to_string(), mv, ok));
        }
        self.memory.retain(|k, _| live.contains(k));
        applied
    }
}

pub fn seat_ask(ask: &CoreAsk, policy: &GrantReleasePolicy) -> bool { !policy.is_reserve_class(&ask.job_class) && !ask.is_gate }

pub fn stated_least(ask: &CoreAsk, policy: &GrantReleasePolicy) -> Option<u32> {
    let least = ask.cpu_min_millicores.filter(|&m| m > 0)?.div_ceil(1000) as u32;
    (least < ask_cores(ask) || !seat_ask(ask, policy)).then_some(least)
}

pub fn core_range(ask: &CoreAsk, policy: &GrantReleasePolicy) -> Option<(u32, u32)> {
    if ask.cores_exact.is_some() || !ask.cpu_millicores.is_multiple_of(1000) { return None; }
    let most = ask_cores(ask);
    let least = stated_least(ask, policy).unwrap_or_else(|| {
        let cls = if policy.push_proof_class.as_deref() == Some(ask.job_class.as_str()) { "bulk" } else { ask.job_class.as_str() };
        let share = policy.cores_min_share.get(cls).or_else(|| policy.cores_min_share.get("bulk")).copied().unwrap_or(0.0);
        ceil_cores(most as f64 * share, 1)
    }).min(most);
    (least < most).then_some((least, most))
}

fn pair_rate(a: CpuSample, b: CpuSample) -> Option<f64> {
    if !a.when_s.is_finite() || !b.when_s.is_finite() || a.when_s < 0.0 || b.when_s <= a.when_s || b.cpu_usec < a.cpu_usec { return None; }
    Some((b.cpu_usec - a.cpu_usec) as f64 / 1e6 / (b.when_s - a.when_s))
}

/// Cores used over the whole of `samples` (their first reading to their last), or None before two readings.
pub fn window_rate(samples: &[CpuSample]) -> Option<f64> {
    pair_rate(*samples.first()?, *samples.last()?)
}

/// Cores used over the newest interval the node itself read, or None before one: a pair from a launch reading is the
/// run's whole-life mean, not its present use.
pub fn latest_rate(samples: &[CpuSample]) -> Option<f64> {
    read_interval(samples).then(|| pair_rate(samples[samples.len() - 2], samples[samples.len() - 1])).flatten()
}

/// Whether the newest pair of readings is one the node made both of: a launch reading and one read are a window for
/// the meter (`claim_decision`), never grounds for moving a grant (the process-tree fallback counter loses exited
/// children, and a whole-life mean hides the job's present bursts).
fn read_interval(samples: &[CpuSample]) -> bool {
    samples.len() >= 2 && !samples[samples.len() - 2].launch
}

/// The readings the node made: a leading launch reading dropped.
pub(crate) fn node_readings(samples: &[CpuSample]) -> &[CpuSample] {
    match samples.first() { Some(s) if s.launch => &samples[1..], _ => samples }
}

/// The most cores any one interval the node read shows `samples`' job using, or None before one.
pub(crate) fn peak_rate(samples: &[CpuSample]) -> Option<f64> {
    node_readings(samples).windows(2).filter_map(|p| pair_rate(p[0], p[1])).reduce(f64::max)
}

pub fn window_p90(samples: &[CpuSample], window_s: f64) -> Option<f64> {
    if samples.len() < 2 || !window_s.is_finite() || window_s <= 0.0 { return None; }
    let (first, last) = (samples[0], samples[samples.len() - 1]);
    if !first.when_s.is_finite() || !last.when_s.is_finite() || last.when_s - first.when_s < window_s { return None; }
    let mut rates: Vec<f64> = samples.windows(2).map(|p| pair_rate(p[0], p[1])).collect::<Option<_>>()?;
    rates.sort_by(f64::total_cmp);
    rates.get(((0.9 * rates.len() as f64).ceil() as usize).saturating_sub(1)).copied()
}

pub fn sampled_p90(samples: &[CpuSample], now_mono_s: f64, policy: &GrantReleasePolicy, window_override_s: Option<u64>) -> Option<f64> {
    let fresh = policy.learned_claim_fresh_s;
    if !fresh.is_finite() || fresh < 0.0 || !now_mono_s.is_finite() || samples.is_empty() { return None; }
    if !finite_in(now_mono_s - samples[samples.len() - 1].when_s, 0.0, fresh) { return None; }
    // A percentile window is the node's own readings: the launch pair's mean says nothing of a burst inside it.
    let samples = node_readings(samples);
    if samples.windows(2).any(|w| { let g = w[1].when_s - w[0].when_s; !g.is_finite() || g > fresh }) { return None; }
    window_p90(samples, window_override_s.unwrap_or(policy.busy_window_s) as f64)
}

pub fn move_claim(state: &mut RunningJobGrantState, cores: u32, moment_s: f64) -> bool {
    let held = held_cores(state);
    if cores < 1 || cores == held { return false; }
    state.claim_placed.get_or_insert(held);
    if let Some(since) = state.claim_since_s.or(state.running_since_s) {
        state.claim_core_s = Some(state.claim_core_s.unwrap_or(0.0) + held as f64 * (moment_s - since).max(0.0));
        state.claim_since_s = Some(moment_s);
    }
    state.granted = Some(cores);
    true
}

pub fn release_claim(state: &mut RunningJobGrantState, release: u32, moment_s: f64) -> bool {
    if release < 1 { return false; }
    let held = held_cores(state);
    // With growth past placement enabled, placement is no longer a ceiling. An explicit
    // release back to that size still has to record the cap or the next round can take it back.
    let lowered = release < state.claim_ceiling.unwrap_or_else(|| ask_cores(&state.ask));
    if lowered { state.claim_ceiling = Some(release); }
    if release >= held { return lowered; }
    move_claim(state, release, moment_s);
    true
}

pub fn claimed_cores(state: &RunningJobGrantState, moment_s: f64) -> f64 {
    let held = held_cores(state);
    match (state.claim_core_s, state.claim_since_s, state.running_since_s) {
        (Some(core_s), Some(since), Some(start)) if moment_s > start => (core_s + held as f64 * (moment_s - since).max(0.0)) / (moment_s - start),
        _ => held as f64,
    }
}

pub fn movable_least(state: &RunningJobGrantState, policy: &GrantReleasePolicy) -> Option<u32> {
    let (span, seat) = (core_range(&state.ask, policy)?, seat_ask(&state.ask, policy));
    if state.grant_by.is_some() || !(seat || policy.grant_release_reserve) || !metered(state) { return None; }
    let least = if seat && !state.ask.strict { 0 } else { span.0 };
    Some(least.max(protected_width(state, policy)).max(state.idle_floor))
}

/// A running job holding cores it does not use, as a job waiting on its node's claims reads it (`idle_claim`): what the
/// round's contested shrink takes (`grant_move`) and capacity.read names.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IdleClaim {
    /// The cores it holds now.
    pub held: u32,
    /// The grant its use asks: its use at job.grant_release_margin, never under its least (`movable_least`) or
    /// the release floor (grant_release_floor_cores).
    pub target: u32,
    /// The cores it used: the busiest of its window's whole-span rate and its newest reading, so a burst counts at once.
    pub used: f64,
    /// The seconds its readings span.
    pub window_s: f64,
}

impl IdleClaim {
    /// The cores a waiting job may take from it now.
    pub fn idle(&self) -> u32 { self.held.saturating_sub(self.target) }
}

pub fn idle_claim(state: &RunningJobGrantState, samples: &[CpuSample], now_s: f64, policy: &GrantReleasePolicy) -> Option<IdleClaim> {
    claim_decision(state, samples, now_s, policy).idle
}

/// Disjoint parts of the current grant. Only the idle remainder is reclaimable.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClaimDecision {
    pub(crate) held: u32,
    pub(crate) held_back: u32,
    pub(crate) sample_unavailable: u32,
    /// A job running less than its window (`MeterRejection::Young`): its window is not due yet, which is no fault, so it
    /// is kept apart from sample_unavailable (the claims alarm's unread leg).
    pub(crate) young: u32,
    pub(crate) use_and_margin: u32,
    /// Only the extra width the minimum protects above use and margin.
    pub(crate) protected_width: u32,
    pub idle: Option<IdleClaim>,
    /// Window mean for capacity.read. Not a claim component or a reclaim recommendation.
    pub(crate) meter_cores: Option<f64>,
    pub(crate) meter_rejection: Option<MeterRejection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MeterRejection {
    /// The grant ledger and the job's cores disagree (a resize in flight).
    GrantMismatch,
    /// A docker launch the meter cannot see: kept, marked, never read as use.
    Unmetered,
    /// Fewer than two CPU readings: no window to read.
    TooFewPoints,
    /// The readings span less than the effective minimum window.
    ShortSpan,
    /// The newest reading is older than the freshness bound: stale.
    StaleNewest,
    /// A gap between readings wider than the freshness bound.
    Gap,
    /// The job is too young for a window (running less than the window), not a short span.
    Young,
    /// The readings cannot form a window at all: a nonfinite span, or a rate the window could not
    /// compute. Invalid input, distinct from a real gap between readings.
    Invalid,
}

pub(crate) fn metered(state: &RunningJobGrantState) -> bool {
    state.unmetered.iter().all(|m| m == "docker" && state.docker_metered)
}

/// Whether a docker job that named cores may grow toward its ceiling when its node has room:
/// elastic ask, no explicit resize (`grant_by`), reserve-eligible if reserve class, and no non-docker unmetered mark.
pub(crate) fn can_grow_docker(state: &RunningJobGrantState, policy: &GrantReleasePolicy) -> bool {
    state.docker_grow
        && state.grant_by.is_none()
        && core_range(&state.ask, policy).is_some()
        && (seat_ask(&state.ask, policy) || policy.grant_release_reserve)
        && state.unmetered.iter().all(|m| m == "docker")
}

pub(crate) fn claim_decision(state: &RunningJobGrantState, samples: &[CpuSample], now_s: f64, policy: &GrantReleasePolicy) -> ClaimDecision {
    let held = held_cores(state);
    let window = claim_usage(state, samples, now_s, policy);
    // The exclusive reason, in the order the decision meets them. A docker launch the meter cannot
    // see wins first (it filters meter_cores to None even with valid readings); otherwise the sample
    // read's Err. A job that metered cleanly has no reason.
    let meter_rejection = if !metered(state) {
        Some(MeterRejection::Unmetered)
    } else {
        window.as_ref().err().copied()
    };
    let meter_cores = window.as_ref().ok()
        .map(|(mean, ..)| *mean)
        .filter(|mean| mean.is_finite() && metered(state));
    let Some(least) = movable_least(state, policy) else {
        return ClaimDecision { held, held_back: held, meter_cores, meter_rejection, ..Default::default() };
    };
    let Ok((mean, tail_mean, window_s)) = window else {
        return if meter_rejection == Some(MeterRejection::Young) {
            ClaimDecision { held, young: held, meter_cores, meter_rejection, ..Default::default() }
        } else {
            ClaimDecision { held, sample_unavailable: held, meter_cores, meter_rejection, ..Default::default() }
        };
    };
    // A launch reading and one read meter the job, but no move may take its cores before an interval the node read
    // (`grant_move`), so none are reported reclaimable: they are held back until then.
    if !read_interval(samples) {
        return ClaimDecision { held, held_back: held, meter_cores, meter_rejection, ..Default::default() };
    }
    let used = mean.max(tail_mean).max(latest_rate(samples).unwrap_or(0.0));
    let need = used * policy.grant_release_margin;
    let target = ceil_cores(need, policy.grant_release_floor_cores.max(least)).min(held);
    let use_and_margin = ceil_cores(need, 0).min(held);
    ClaimDecision {
        held, meter_cores, use_and_margin, protected_width: target - use_and_margin,
        idle: (target < held).then_some(IdleClaim { held, target, used, window_s }),
        ..Default::default()
    }
}

/// Mean CPU rate over the trailing `window_s` seconds of gap-trimmed node readings, so 4-minute-old
/// pre-grow idle readings in the 300s buffer do not drag down a job that grew and ran busy for 60s.
fn trailing_window_rate(samples: &[CpuSample], window_s: f64) -> Option<f64> {
    let reads = node_readings(samples);
    if reads.len() < 2 || !window_s.is_finite() || window_s <= 0.0 { return None; }
    let last = *reads.last()?;
    let idx = reads.iter().rposition(|s| last.when_s - s.when_s >= window_s)?;
    pair_rate(reads[idx], last)
}

fn claim_usage(state: &RunningJobGrantState, samples: &[CpuSample], now_s: f64, policy: &GrantReleasePolicy) -> Result<(f64, f64, f64), MeterRejection> {
    let least_window = policy.busy_window_fab_s.min(policy.busy_window_s) as f64;
    // Youth is told apart from a short span only on the two paths that are already rejected (too few
    // points, a span under the minimum window), and only when the known age is finite in [0, min):
    // an age exactly at the minimum window is not young. A valid full window is never rejected for
    // age alone: a short span never proves youth.
    let young = state
        .running_since_s
        .is_some_and(|since| (now_s - since).is_finite() && (0.0..least_window).contains(&(now_s - since)));
    if samples.len() < 2 {
        return Err(if young { MeterRejection::Young } else { MeterRejection::TooFewPoints });
    }
    let (last, fresh) = (samples[samples.len() - 1], policy.learned_claim_fresh_s);
    if !(last.when_s - samples[0].when_s).is_finite() { return Err(MeterRejection::Invalid); }
    if !finite_in(now_s - last.when_s, 0.0, fresh) { return Err(MeterRejection::StaleNewest); }
    // The seat buffer can outlive the shorter contested window. Never average across a hole, but
    // once a whole window follows the last hole it stands on its own. Launch to first scope read
    // is covered by the whole-life counter, not a missing observation.
    let mut start = 0;
    for (i, pair) in samples.windows(2).enumerate() {
        let gap = pair[1].when_s - pair[0].when_s;
        if !gap.is_finite() { return Err(MeterRejection::Invalid); }
        if !pair[0].launch && gap > fresh { start = i + 1; }
    }
    let samples = &samples[start..];
    let window_s = last.when_s - samples[0].when_s;
    if window_s < least_window {
        if start > 0 { return Err(MeterRejection::Gap); }
        return Err(if young { MeterRejection::Young } else { MeterRejection::ShortSpan });
    }
    // A rate the window could not compute is invalid input, distinct from a gap.
    let whole = window_rate(samples).ok_or(MeterRejection::Invalid)?;
    let tail = trailing_window_rate(samples, least_window).unwrap_or(whole);
    Ok((whole, tail, window_s))
}

/// A missing window is not evidence of idle cores. Under contention only, offer the same
/// width this mature elastic job would start on now, never less than observed demand.
fn prior_shrink(state: &RunningJobGrantState, samples: &[CpuSample], now: f64, policy: &GrantReleasePolicy,
    waiter: &str, prior: impl FnOnce() -> Option<(u32, String)>,
) -> Option<GrantMove> {
    let least = movable_least(state, policy)?;
    let age = now - state.running_since_s?;
    if !age.is_finite() || age < policy.busy_window_fab_s.min(policy.busy_window_s) as f64
        || state.ask.strict || !seat_ask(&state.ask, policy) || state.idle_floor > 0 { return None; }
    let reason = claim_usage(state, samples, now, policy).err()?;
    if matches!(reason, MeterRejection::Invalid | MeterRejection::Young) { return None; }
    // A launch mean alone is never grounds to resize; a partial node interval may raise the
    // estimate, not lower it. Discard neither a burst nor a higher mean in the short window.
    let reads = node_readings(samples);
    if reads.len() < 2 && reads.len() != samples.len() { return None; }
    let mut floor = least.max(policy.grant_release_floor_cores);
    if reads.len() >= 2 {
        let used = window_rate(reads)?.max(latest_rate(reads)?);
        floor = ceil_cores(used * policy.grant_release_margin, floor);
    }
    let held = held_cores(state);
    if floor >= held { return None; }
    let (width, why) = prior()?;
    let cores = width.max(floor);
    (cores < held).then(|| GrantMove { cores, direction: GrantDirection::Shrink,
        why: format!("no measured window ({reason:?}); learned width {width}, floor {floor}: {why}; for {waiter}") })
}

/// An automatic resize may return a later growth, not the width a gate started with.
/// The p0 room maker also uses this floor, independently of sampled idle reclaim.
pub fn protected_width(state: &RunningJobGrantState, policy: &GrantReleasePolicy) -> u32 {
    if policy.gate_keeps_width && !seat_ask(&state.ask, policy) { placed_cores(state) } else { 0 }
}

/// The grant placed with a running job: what it started on, never moved after (`move_claim`).
pub fn placed_cores(state: &RunningJobGrantState) -> u32 { state.claim_placed.unwrap_or_else(|| held_cores(state)) }

/// The most a GROW gives a running job.
pub fn grow_ceiling(state: &RunningJobGrantState) -> u32 {
    let ask = ask_cores(&state.ask);
    match state.claim_ceiling {
        Some(released) => released.min(ask),
        None => ask,
    }
}

/// Whether the job runs behind a hard docker CFS quota (`--cpus=claim`), so it cannot burst past its claim on its own.
fn docker_capped(state: &RunningJobGrantState) -> bool { state.docker_metered || state.docker_grow }

/// Exponential re-probe backoff for a docker CFS-capped job after `rounds` consecutive unused GROWs (5m -> 10m -> 20m).
fn docker_reprobe_backoff_s(rounds: u32) -> f64 {
    let shift = rounds.saturating_sub(1).min(4);
    (DOCKER_REPROBE_BASE_S * f64::from(1u32 << shift)).min(DOCKER_REPROBE_MAX_S)
}

/// Exponential grow backoff (`2x -> 4x -> 8x` of `policy.grant_release_interval_s`) after
/// `rounds` consecutive unused GROWs (0s when `rounds == 0`, so genuine risers never wait).
pub(crate) fn unused_grow_backoff_s(rounds: u32, policy: &GrantReleasePolicy) -> f64 {
    if rounds == 0 || policy.grant_release_interval_s == 0 { return 0.0; }
    let factor = (1u32 << rounds.min(4)).min(UNUSED_GROW_BACKOFF_MAX_FACTOR);
    policy.grant_release_interval_s as f64 * f64::from(factor)
}

/// Whether a job is still inside its exponential grow backoff after consecutive unused GROWs.
pub(crate) fn in_unused_grow_backoff(state: &RunningJobGrantState, now_s: f64, policy: &GrantReleasePolicy) -> bool {
    if state.unused_grow.pending.is_some() || state.unused_grow.unused_rounds == 0 { return false; }
    let Some(since_s) = state.unused_grow.last_unused_shrink_s else { return false };
    if !now_s.is_finite() || !since_s.is_finite() { return false; }
    (now_s - since_s) < unused_grow_backoff_s(state.unused_grow.unused_rounds, policy)
}

/// Minimum post-grow window that must sustain use above `pending.from * UNUSED_GROW_TOLERANCE`
/// before clearing `pending` and resetting exponential unused-grow backoff.
fn post_grow_settle_s(policy: &GrantReleasePolicy) -> f64 {
    policy.busy_window_fab_s.min(policy.busy_window_s) as f64
}

/// Node-read samples strictly at or after `since_s` (excluding straddling pre-grow intervals).
fn post_grow_readings(samples: &[CpuSample], since_s: f64) -> &[CpuSample] {
    let reads = node_readings(samples);
    reads.iter().position(|s| s.when_s >= since_s).map_or(&[][..], |i| &reads[i..])
}

/// Sustained post-grow CPU rate across at least `settle_s` seconds of strictly post-grow samples:
/// the higher of the whole post-grow span and its trailing `>= settle_s` sub-window, so a single
/// 15-20s waning crest tail cannot clear `pending`, while genuine sustained use over a full window
/// (whether immediate or after an uncontested quiet pause) clears it cleanly.
fn post_grow_sustained_rate(samples: &[CpuSample], since_s: f64, settle_s: f64) -> Option<f64> {
    if !settle_s.is_finite() || settle_s <= 0.0 { return None; }
    let post = post_grow_readings(samples, since_s);
    if post.len() < 2 { return None; }
    let last = *post.last()?;
    if last.when_s - post[0].when_s < settle_s { return None; }
    let whole = window_rate(post);
    let tail = post.iter().rposition(|s| last.when_s - s.when_s >= settle_s)
        .and_then(|i| pair_rate(post[i], last));
    match (whole, tail) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

fn cap_lifted_by_burst(state: &RunningJobGrantState, cap: UnusedGrowCap, samples: &[CpuSample], policy: &GrantReleasePolicy) -> bool {
    let ready_at = cap.capped_at_s + unused_grow_backoff_s(state.unused_grow.unused_rounds, policy);
    let beat = f64::from(cap.from_cores).max(cap.observed_use) * UNUSED_GROW_TOLERANCE;
    let newest_after = samples.last().is_some_and(|s| s.when_s > cap.capped_at_s && s.when_s >= ready_at);
    if !newest_after { return false; }
    latest_rate(samples).is_some_and(|r| r > beat)
        || node_readings(samples).windows(2)
            .filter(|p| p[1].when_s > cap.capped_at_s && p[1].when_s >= ready_at)
            .filter_map(|p| pair_rate(p[0], p[1]))
            .any(|r| r > beat)
}

/// Update `unused_grow` across a slice of CPU samples (used by both `JobEngine::sample_busy` and
/// `GrantRoundTracker::run_round`): resets backoff and cap only once a sustained post-grow window
/// (`>= busy_window_fab_s`) beats `from * 1.1` AND justifies `pending.to` at `grant_release_margin`
/// (so overshoot grows like 4->8 using 4.5 cores do not wipe `pending` before `record_idle_shrink`),
/// or clears `cap` once a post-backoff reading beats the proven ceiling.
pub(crate) fn observe_samples(state: &mut RunningJobGrantState, samples: &[CpuSample], policy: &GrantReleasePolicy) {
    if let Some(pending) = state.unused_grow.pending {
        let beat = f64::from(pending.from) * UNUSED_GROW_TOLERANCE;
        if post_grow_sustained_rate(samples, pending.at_s, post_grow_settle_s(policy))
            .is_some_and(|r| r > beat && ceil_cores(r * policy.grant_release_margin, 1) >= pending.to)
        {
            state.unused_grow = UnusedGrowState::default();
            return;
        }
    }
    if let Some(cap) = state.unused_grow.cap {
        if state.unused_grow.pending.is_none() && cap_lifted_by_burst(state, cap, samples, policy) {
            state.unused_grow.cap = None;
        }
    }
}

/// Record a confirmed elastic GROW (`from` -> `to` at `at_s`). Preserves any prior unused-GROW round
/// count in `unused_rounds` and `cap` so a repeat unused grow escalates its backoff (`rounds += 1`),
/// while a sustained used one resets `UnusedGrowState::default()` in `observe_samples`.
pub(crate) fn record_grow(state: &mut RunningJobGrantState, from: u32, to: u32, at_s: f64) {
    if to <= from { return; }
    let from = state.unused_grow.pending.map_or(from, |p| p.from.min(from));
    state.unused_grow.pending = Some(PendingGrow { from, to, at_s });
}

/// Record a confirmed idle SHRINK (`grant_move`, not a forced reserve/outranked yield or `prior_shrink`).
/// If a pending GROW's sustained post-grow usage neither beat `from * UNUSED_GROW_TOLERANCE` nor justified
/// `pending.to` (catching both unused grows and overshoot grows like 4->8->6), escalate exponential grow
/// backoff (`unused_rounds += 1`) and cap future GROWs and `owed_least` at `ceil(observed * margin)`
/// (bounded below `pending.to`) until backoff elapses and demand rises (or docker re-probe elapses).
pub(crate) fn record_idle_shrink(
    state: &mut RunningJobGrantState,
    samples: &[CpuSample],
    shrink_to: u32,
    at_s: f64,
    policy: &GrantReleasePolicy,
) {
    state.ever_shrunk = true;
    observe_samples(state, samples, policy);
    let Some(pending) = state.unused_grow.pending.take() else { return };
    if shrink_to >= pending.to { return; }
    let settle_s = post_grow_settle_s(policy);
    let Some(observed) = post_grow_sustained_rate(samples, pending.at_s, settle_s)
        .or_else(|| window_rate(post_grow_readings(samples, pending.at_s)))
        .or_else(|| latest_rate(samples))
    else { return };
    if !observed.is_finite() { return; }
    let beat_from = observed > f64::from(pending.from) * UNUSED_GROW_TOLERANCE;
    if beat_from && ceil_cores(observed * policy.grant_release_margin, 1) >= pending.to {
        state.unused_grow = UnusedGrowState::default();
        return;
    }
    let proven = ceil_cores(observed * policy.grant_release_margin, 1)
        .max(shrink_to)
        .min(pending.to.saturating_sub(1).max(1));
    let from_cores = if beat_from { shrink_to } else { pending.from };
    let rounds = state.unused_grow.unused_rounds.saturating_add(1);
    let backoff_until_s = at_s + unused_grow_backoff_s(rounds, policy);
    state.unused_grow.unused_rounds = rounds;
    state.unused_grow.last_unused_shrink_s = Some(at_s);
    state.unused_grow.cap = Some(UnusedGrowCap {
        cap_cores: proven,
        from_cores,
        observed_use: observed,
        capped_at_s: at_s,
        backoff_until_s,
        rounds,
    });
}

/// Record a forced (reserve, outranked waiter, or unmeasured `prior_shrink`) shrink: if it cut the job
/// back to or below its pending GROW's origin, clear `pending` without penalizing the job with a cap.
pub(crate) fn record_forced_shrink(state: &mut RunningJobGrantState, applied: u32) {
    state.ever_shrunk = true;
    if state.unused_grow.pending.is_some_and(|p| applied <= p.from) {
        state.unused_grow.pending = None;
    }
}

/// Active core cap from a prior unused GROW, or `None` when uncapped (no cap, an in-flight re-probe GROW,
/// a post-backoff reading that beat the proven ceiling, or a docker CFS-capped job whose backoff has elapsed).
pub(crate) fn effective_grow_cap(state: &RunningJobGrantState, samples: &[CpuSample], now_s: f64, policy: &GrantReleasePolicy) -> Option<u32> {
    let cap = state.unused_grow.cap?;
    if state.unused_grow.pending.is_some() { return None; }
    if cap_lifted_by_burst(state, cap, samples, policy) {
        return None;
    }
    if docker_capped(state) && now_s.is_finite()
        && (now_s - cap.capped_at_s) >= docker_reprobe_backoff_s(cap.rounds)
    {
        return None;
    }
    Some(cap.cap_cores)
}

/// The fraction of its held claim a running job must use in its latest reading to trigger a GROW or
/// keep its owed least: docker containers face a hard CFS quota (`--cpus=claim`), so 0.8 already pegs them.
pub(crate) fn grow_share(state: &RunningJobGrantState, policy: &GrantReleasePolicy) -> f64 {
    if docker_capped(state) {
        policy.grant_release_grow_share.min(0.8)
    } else {
        policy.grant_release_grow_share
    }
}

/// Why a job below its ask that uses what it holds is never grown: somebody's own word set its size.
pub(crate) fn sized_by_hand(state: &RunningJobGrantState, samples: &[CpuSample], policy: &GrantReleasePolicy) -> Option<&'static str> {
    let held = held_cores(state);
    if held >= ask_cores(&state.ask) || latest_rate(samples)? < grow_share(state, policy) * f64::from(held) { return None; }
    if state.grant_by.is_some() { return Some("resized by hand"); }
    (held >= grow_ceiling(state)).then_some("gave cores back itself")
}

pub fn grant_move(state: &RunningJobGrantState, samples: &[CpuSample], moment_s: f64, now_mono_s: f64, last: Option<LastGrantMove>, policy: &GrantReleasePolicy, contested: Option<&str>) -> Option<GrantMove> {
    let (margin, interval) = (policy.grant_release_margin, policy.grant_release_interval_s as f64);
    if last.is_some_and(|p| !p.ok && (now_mono_s - p.at_mono_s) < interval) { return None; }
    let (claim, ceiling) = (held_cores(state), grow_ceiling(state));
    let effective_ceiling = effective_grow_cap(state, samples, now_mono_s, policy).map_or(ceiling, |c| ceiling.min(c));
    let grow_backed_off = in_unused_grow_backoff(state, now_mono_s, policy);
    // A docker job that named cores and started short of its ceiling cannot signal demand when unmetered
    // (or before its first node CPU reading arrives). Once metered CPU readings exist (or after any shrink,
    // including across daemon restarts via `ever_shrunk`), actual CPU readings (`grow_share = 0.8`) govern.
    let never_shrunk = !state.ever_shrunk && claim >= placed_cores(state) && last.is_none_or(|p| !p.shrunk);
    if !grow_backed_off
        && claim < effective_ceiling
        && contested.is_none()
        && can_grow_docker(state, policy)
        && (!metered(state) || (!read_interval(samples) && never_shrunk))
    {
        return Some(GrantMove { cores: effective_ceiling, direction: GrantDirection::Grow, why: format!("docker job held {claim} of its {effective_ceiling}-core ceiling with room on its node") });
    }
    // No move before an interval the node itself read (`read_interval`): a launch reading's mean is no present use.
    if !read_interval(samples) { return None; }
    let (seat, least) = (seat_ask(&state.ask, policy), movable_least(state, policy)?);
    let window = if seat { policy.busy_window_s } else { policy.busy_window_fab_s.min(policy.busy_window_s) };
    let grow_share = grow_share(state, policy);
    // Reclaiming an asked least (`claim < owed_floor`) triggers on a single busy reading and continues
    // immediately as room frees up; speculative growth at or above the asked least requires a fresh
    // post-grow reading and two consecutive busy intervals once >= 2 node intervals exist.
    let owed_floor = core_range(&state.ask, policy).map_or(0, |(lo, _)| lo).min(placed_cores(state));
    let speculative = claim >= owed_floor;
    let stale_after_grow = speculative
        && last.and_then(|p| p.grew_sample).is_some_and(|gs| samples.last().map(|s| (s.when_s, s.cpu_usec)) == Some(gs));
    let reads = node_readings(samples);
    let prev_busy = if !speculative || reads.len() < 3 {
        true
    } else {
        let prev_floor = state.unused_grow.pending.map_or(claim, |p| p.from.min(claim));
        pair_rate(reads[reads.len() - 3], reads[reads.len() - 2])
            .is_some_and(|r| r >= grow_share * f64::from(prev_floor))
    };
    if !grow_backed_off && !stale_after_grow && prev_busy {
        if let Some(rate) = (claim < effective_ceiling).then(|| latest_rate(samples)).flatten().filter(|&r| r >= grow_share * claim as f64) {
            let least_jump = ceil_cores(f64::from(claim) * policy.grant_release_grow_min_factor, 0);
            let cores = ((rate * margin).ceil() as u32).max(least_jump).min(effective_ceiling);
            // At factor 1 the reading can already fit. A no-op would restart the post-grow shrink window.
            if cores > claim {
                return Some(GrantMove { cores, direction: GrantDirection::Grow, why: format!("used {rate:.2} of its {claim}-core claim in its last reading") });
            }
        }
    }
    if let Some(waiter) = contested {
        let settle = policy.busy_window_fab_s.min(policy.busy_window_s) as f64;
        if !last.is_some_and(|p| p.grew_mono_s.is_some_and(|g| (now_mono_s - g) < settle)) {
            if let Some(ic) = idle_claim(state, samples, moment_s, policy) {
                return Some(GrantMove { cores: ic.target, direction: GrantDirection::Shrink, why: format!(
                    "used {:.2} of its {}-core claim over its last {:.0}s, margin {margin}; for {waiter}", ic.used, ic.held, ic.window_s) });
            }
        }
    }
    if moment_s - state.running_since_s? < window as f64 || last.is_some_and(|p| (now_mono_s - p.at_mono_s) < interval || p.grew_mono_s.is_some_and(|g| (now_mono_s - g) < window as f64)) { return None; }
    let (p90, floor) = (sampled_p90(samples, now_mono_s, policy, Some(window))?, policy.grant_release_floor_cores.max(least));
    let cores = ceil_cores(p90 * margin, floor);
    if cores >= claim { return None; }
    let suffix = if least == 0 { String::new() } else if state.idle_floor == floor { " (p0 idle floor)".to_owned() }
        else if seat { " (its --strict least)".to_owned() } else if protected_width(state, policy) == floor { " (its initial gate grant)".to_owned() }
        else { format!(" (its own --cores least, a {} job)", state.ask.job_class) };
    Some(GrantMove { cores, direction: GrantDirection::Shrink, why: format!("p90 {p90:.2} cores over its last {window}s, margin {margin}, floor {floor}{suffix}") })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassOverCause {
    MaxInflight { limit: usize }, MaxInflightPerProject { limit: usize },
    MaxInflightPerCaller { seat: String, limit: usize }, LaunchWorkersBusy { launch_workers: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchCaps { pub max_inflight: usize, pub max_inflight_per_project: usize, pub max_inflight_per_caller: usize, pub launch_workers: usize }

pub fn classify_pass_over(total_inflight: usize, project_inflight: usize, caller_capped: bool, seat: &str, launching_count: usize, caps: DispatchCaps) -> Option<PassOverCause> {
    if total_inflight >= caps.max_inflight { Some(PassOverCause::MaxInflight { limit: caps.max_inflight }) }
    else if project_inflight >= caps.max_inflight_per_project { Some(PassOverCause::MaxInflightPerProject { limit: caps.max_inflight_per_project }) }
    else if caller_capped { Some(PassOverCause::MaxInflightPerCaller { seat: seat.to_string(), limit: caps.max_inflight_per_caller }) }
    else if launching_count >= caps.launch_workers.saturating_mul(2) { Some(PassOverCause::LaunchWorkersBusy { launch_workers: caps.launch_workers }) }
    else { None }
}

pub fn pass_over_reason(cause: &PassOverCause) -> String {
    match cause {
        PassOverCause::MaxInflight { limit } => format!("{PASSED_OVER}the pool is at dispatch.max_inflight {limit}"),
        PassOverCause::MaxInflightPerProject { limit } => format!("{PASSED_OVER}its project is at dispatch.max_inflight_per_project {limit}"),
        PassOverCause::MaxInflightPerCaller { seat, limit } => format!("{PASSED_OVER}its seat {seat} is at dispatch.max_inflight_per_caller {limit}"),
        PassOverCause::LaunchWorkersBusy { launch_workers } => format!("{PASSED_OVER}not tried: the launch workers were all still placing rows ahead of it (dispatch.launch_workers {launch_workers})"),
    }
}

pub fn should_write_pass_over(existing_last_reason: Option<&str>, new_reason: &str) -> bool {
    existing_last_reason.is_none_or(|existing| existing.starts_with(PASSED_OVER) && existing != new_reason)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewPlaceError { Unsatisfiable(String), NoNodeNow(String), NodeUnreachable(String) }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRefusal { pub error: String, pub detail: String }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewAnswer { pub transport_host: String }

pub fn classify_preview_place_error(err: &PreviewPlaceError) -> PreviewRefusal {
    match err {
        PreviewPlaceError::Unsatisfiable(d) => PreviewRefusal { error: PLACEMENT_UNSATISFIABLE.into(), detail: d.clone() },
        PreviewPlaceError::NoNodeNow(d) | PreviewPlaceError::NodeUnreachable(d) => PreviewRefusal { error: PLACEMENT_UNKNOWN.into(), detail: d.clone() },
    }
}

pub fn door_hub_port_place_wait_s(gateway: &BTreeMap<String, u64>) -> u64 {
    gateway.get(DOOR_SETTING_HUB_PORT_PLACE_WAIT_S).copied().unwrap_or(DEFAULT_HUB_PORT_PLACE_WAIT_S)
}

pub fn hub_port_preview<FProbe, FNow, FSleep, FErr>(gateway: &BTreeMap<String, u64>, wall_ms: Option<u64>, quiet: bool, mut probe: FProbe, mut now_mono_s: FNow, mut sleep_s: FSleep, mut on_err: FErr) -> Result<PreviewAnswer, PreviewRefusal>
where FProbe: FnMut() -> Result<PreviewAnswer, PreviewRefusal>, FNow: FnMut() -> f64, FSleep: FnMut(u64), FErr: FnMut(&str) {
    let (bound_s, named) = match wall_ms.filter(|&ms| ms > 0) {
        Some(ms) => (ms as f64 / 1000.0, "its --wall"),
        None => (door_hub_port_place_wait_s(gateway) as f64, POLICY_KEY_HUB_PORT_PLACE_WAIT_S),
    };
    let (began, mut delay, mut said) = (now_mono_s(), HUB_PORT_WAIT_DELAYS_S.0, false);
    loop {
        match probe() {
            Ok(answer) => return Ok(answer),
            Err(refusal) => {
                if refusal.error != PLACEMENT_UNKNOWN { return Err(refusal); }
                let waited = (now_mono_s() - began).max(0.0);
                if waited + delay as f64 > bound_s {
                    on_err(&format!("no node could take this hub-port job in {} s of waiting ({named} {bound_s} s); nothing was submitted", waited as u64));
                    return Err(refusal);
                }
                if !(quiet && said) {
                    said = true;
                    on_err(&format!("no node can take this hub-port job now; asking again in {delay} s, up to {bound_s} s ({named}): {}", refusal.detail));
                }
                sleep_s(delay);
                delay = delay.saturating_mul(2).min(HUB_PORT_WAIT_DELAYS_S.1);
            }
        }
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;

    fn grant() -> RunningJobGrantState {
        RunningJobGrantState {
            ask: CoreAsk { cpu_millicores: 16_000, cpu_min_millicores: None, cores_exact: None,
                is_gate: false, job_class: "bulk".into(), strict: false },
            granted: Some(8), claim_placed: None, claim_ceiling: None, claim_core_s: None,
            claim_since_s: None, running_since_s: None, grant_by: None, unmetered: vec![],
            docker_metered: false, docker_grow: false, idle_floor: 0, unused_grow: UnusedGrowState::default(),
            ever_shrunk: false,
        }
    }

    fn sample(when_s: f64, cpu_usec: u64) -> CpuSample { CpuSample::read(when_s, cpu_usec) }

    fn parts(state: &RunningJobGrantState, samples: &[CpuSample], policy: &GrantReleasePolicy) -> [u32; 5] {
        let d = claim_decision(state, samples, 60.0, policy);
        let parts = [d.held_back, d.sample_unavailable, d.use_and_margin, d.protected_width, d.idle.map_or(0, |ic| ic.idle())];
        assert_eq!(d.held, 8);
        assert_eq!(parts.iter().sum::<u32>() + d.young, d.held);
        assert_eq!(d.idle, idle_claim(state, samples, 60.0, policy));
        parts
    }

    #[test]
    fn claim_decision_counts_only_extra_protected_width() {
        let mut state = grant();
        let policy = GrantReleasePolicy { grant_release_floor_cores: 3, ..Default::default() };
        let burst = [sample(0.0, 0), sample(50.0, 0), sample(60.0, 16_000_000)];
        // Newest rate 1.6 x 1.25 lands exactly on two cores.
        assert_eq!(parts(&state, &burst, &policy), [0, 0, 2, 1, 5]);
        state.idle_floor = 6;
        assert_eq!(parts(&state, &burst, &policy), [0, 0, 2, 4, 2]);
        state.idle_floor = 12;
        assert_eq!(parts(&state, &burst, &policy), [0, 0, 2, 6, 0]);
        assert_eq!(parts(&state, &[sample(0.0, 0), sample(60.0, 600_000_000)], &policy), [0, 0, 8, 0, 0]);
    }

    #[test]
    fn live_meter_reads_the_window_not_the_resize_peak_or_a_missing_sample() {
        let mut state = grant();
        let policy = GrantReleasePolicy { learned_claim_fresh_s: 30.0, ..Default::default() };
        let burst = [sample(0.0, 0), sample(30.0, 0), sample(60.0, 60_000_000)];
        let read = |s: &RunningJobGrantState, now| claim_decision(s, &burst, now, &policy).meter_cores;
        assert_eq!(read(&state, 60.0), Some(1.0));
        assert_eq!(read(&state, 91.0), None);
        state.grant_by = Some("operator".into());
        assert_eq!(read(&state, 60.0), Some(1.0));
        state.unmetered.push("docker".into());
        assert_eq!(read(&state, 60.0), None);
    }

    #[test]
    fn a_full_fresh_window_after_a_gap_can_serve_a_waiter() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };
        let mut state = grant();
        state.running_since_s = Some(0.0);
        // The 300 s buffer still includes a hole. Only the last 60 s are contiguous, at one core.
        let s = [sample(0.0, 0), sample(90.0, 720_000_000), sample(120.0, 750_000_000), sample(150.0, 780_000_000)];
        assert_eq!(claim_decision(&state, &s[..3], 120.0, &policy).meter_rejection, Some(MeterRejection::Gap));
        let d = claim_decision(&state, &s, 150.0, &policy);
        assert_eq!(d.meter_cores, Some(1.0));
        assert_eq!(d.idle.unwrap().window_s, 60.0);
        let mv = grant_move(&state, &s, 150.0, 150.0, None, &policy, Some("waiting")).unwrap();
        assert_eq!((mv.direction, mv.cores), (GrantDirection::Shrink, 2));
        assert!(grant_move(&state, &s, 150.0, 150.0, None, &policy, None).is_none());
        assert_eq!(claim_decision(&state, &s, 181.0, &policy).meter_rejection, Some(MeterRejection::StaleNewest));
    }

    #[test]
    fn a_prior_never_overrides_measured_use_or_a_launch_only_window() {
        let policy = GrantReleasePolicy::default();
        let mut state = grant();
        state.running_since_s = Some(0.0);
        let plan = |s: &[CpuSample]| prior_shrink(&state, s, 90.0, &policy, "waiting", || Some((2, "history".into())));
        let launch = CpuSample { when_s: 0.0, cpu_usec: 0, launch: true };
        assert!(plan(&[launch, sample(50.0, 0)]).is_none());
        assert!(plan(&[sample(30.0, 0), sample(90.0, 0)]).is_none(), "a complete window takes precedence");
        assert!(plan(&[sample(75.0, 0), sample(90.0, 120_000_000)]).is_none(), "busy now");
        let burst = [sample(60.0, 0), sample(75.0, 0), sample(90.0, 60_000_000)];
        assert_eq!(plan(&burst).unwrap().cores, 5, "four cores in the newest interval plus margin");
        assert_eq!(claim_decision(&state, &burst, 90.0, &policy).meter_rejection, Some(MeterRejection::ShortSpan));
    }

    #[test]
    fn claim_decision_distinguishes_missing_evidence_from_immovable_grants() {
        let mut state = grant();
        let policy = GrantReleasePolicy { learned_claim_fresh_s: 30.0, ..Default::default() };
        let gap = [sample(0.0, 0), sample(60.0, 0)];
        assert_eq!(parts(&state, &[], &policy), [0, 8, 0, 0, 0]);
        assert_eq!(parts(&state, &gap, &policy), [0, 8, 0, 0, 0]);
        let full = [gap[0], sample(30.0, 0), gap[1]];
        assert_eq!(parts(&state, &full, &policy), [0, 0, 0, 1, 7]);
        state.grant_by = Some("operator".into());
        assert_eq!(parts(&state, &[], &policy), [8, 0, 0, 0, 0]);
        assert_eq!(parts(&state, &full, &policy), [8, 0, 0, 0, 0]);
    }

    #[test]
    fn a_young_jobs_claim_is_not_sample_unavailable() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };
        let mut young = grant();
        young.running_since_s = Some(100.0);
        let d = claim_decision(&young, &[sample(100.0, 0), sample(120.0, 20_000_000)], 120.0, &policy);
        assert_eq!(d.meter_rejection, Some(MeterRejection::Young));
        assert_eq!(d.sample_unavailable, 0, "a young job's window is not due yet, not unavailable");
        assert_eq!(d.young, 8);
    }

    #[test]
    fn a_launch_mean_is_not_a_seats_recent_use() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };
        let mut state = grant();
        state.running_since_s = Some(0.0);
        // Ten minutes at eight cores after 70 quiet minutes: the first reading after adoption
        // averages one core, even though all eight were busy throughout the last 300 s.
        let samples = [CpuSample { when_s: 0.0, cpu_usec: 0, launch: true }, sample(4800.0, 4_800_000_000), sample(4810.0, 4_880_000_000)];
        let plan = |s: &[CpuSample], waiter| {
            let now = s.last().unwrap().when_s;
            grant_move(&state, s, now, now, None, &policy, waiter)
        };
        assert_eq!(claim_decision(&state, &samples[..2], 4800.0, &policy).meter_cores, Some(1.0));
        assert!(plan(&samples[..2], None).is_none(), "a lifetime mean is not a seat p90");
        assert!(plan(&samples[..2], Some("waiting")).is_none(), "no observed interval yet");
        assert!(!matches!(plan(&samples, Some("waiting")), Some(m) if m.direction == GrantDirection::Shrink));
        let mut quiet = samples;
        quiet[2].cpu_usec = quiet[1].cpu_usec;
        assert!(plan(&quiet, None).is_none(), "ten quiet seconds are not a seat window");
        assert!(matches!(plan(&quiet, Some("waiting")), Some(m) if m.direction == GrantDirection::Shrink));
    }

    /// A launch reading and one real one are a window for the meter, never for a move: no grow, contested shrink or
    /// unopposed shrink before an interval the node itself read.
    #[test]
    fn a_launch_reading_alone_moves_no_grant() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };
        let mut state = grant();
        state.running_since_s = Some(0.0);
        let seeded = [CpuSample { when_s: 0.0, cpu_usec: 0, launch: true }, sample(600.0, 600_000_000)];
        assert_eq!(latest_rate(&seeded), None);
        assert_eq!(grant_move(&state, &seeded, 600.0, 600.0, None, &policy, Some("waiter")), None);
        assert_eq!(grant_move(&state, &seeded, 600.0, 600.0, None, &policy, None), None);
        let hot = [seeded[0], sample(600.0, 4_800_000_000)];
        assert_eq!(grant_move(&state, &hot, 600.0, 600.0, None, &policy, None), None, "nor a grow on the mean");
        // One interval the node read moves it.
        let read = [seeded[0], seeded[1], sample(615.0, 615_000_000)];
        assert!(grant_move(&state, &read, 615.0, 615.0, None, &policy, Some("waiter")).is_some());
    }

    /// The launch reading a restart puts before a job's first real one: its pair is the run's mean, never a gap, so the
    /// job is judged at once; a gap between two real readings still rejects.
    #[test]
    fn a_launch_reading_is_a_window_not_a_gap() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };
        let mut state = grant();
        state.running_since_s = Some(0.0);
        let launch = CpuSample { when_s: 0.0, cpu_usec: 0, launch: true };
        let seeded = [launch, sample(600.0, 600_000_000)];
        let d = claim_decision(&state, &seeded, 600.0, &policy);
        assert_eq!((d.meter_rejection, d.meter_cores), (None, Some(1.0)));
        // Metered, but held back until an interval the node read: no move could take its cores yet.
        assert_eq!((d.held_back, d.sample_unavailable, d.idle), (8, 0, None));
        assert_eq!(sampled_p90(&seeded, 600.0, &policy, Some(300)), None, "a percentile is the node's own readings");
        let read = [launch, seeded[1], sample(615.0, 615_000_000)];
        let d = claim_decision(&state, &read, 615.0, &policy);
        assert_eq!(d.idle.map(|ic| (ic.held, ic.target, ic.window_s)), Some((8, 2, 615.0)));
        let real = [sample(0.0, 0), sample(600.0, 600_000_000)];
        assert_eq!(claim_decision(&state, &real, 600.0, &policy).meter_rejection, Some(MeterRejection::Gap));
        assert_eq!(sampled_p90(&real, 600.0, &policy, Some(300)), None);
    }

    #[test]
    fn meter_rejection_is_exclusive_and_distinguishes_the_bar_cases() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };
        let now = 120.0;
        let reason = |s: &RunningJobGrantState, samples: &[CpuSample]| claim_decision(s, samples, now, &policy).meter_rejection;
        // A job that metered cleanly: no reason. A clean read: the span (60..120) is at least the
        // 60 s least window, every gap (30 s) is within the 30 s freshness bound, the newest is fresh.
        let mut ok = grant();
        ok.running_since_s = Some(0.0);
        let clean = [sample(60.0, 0), sample(90.0, 0), sample(120.0, 60_000_000)];
        assert_eq!(reason(&ok, &clean), None);
        // Unmetered: a docker launch the meter cannot see, even with valid readings (meter_cores is
        // filtered to None, and the reason is still Unmetered).
        let mut unmetered = grant();
        unmetered.unmetered.push("docker".into());
        let d = claim_decision(&unmetered, &clean, now, &policy);
        assert_eq!(d.meter_rejection, Some(MeterRejection::Unmetered));
        assert_eq!(d.meter_cores, None, "an unmetered launch never enters the meter");
        // Fewer than two points: no window to read.
        assert_eq!(reason(&ok, &[sample(0.0, 0)]), Some(MeterRejection::TooFewPoints));
        assert_eq!(reason(&ok, &[]), Some(MeterRejection::TooFewPoints));
        // Stale newest: the last reading is older than the freshness bound.
        let stale = [sample(0.0, 0), sample(10.0, 60_000_000)];
        assert_eq!(reason(&ok, &stale), Some(MeterRejection::StaleNewest));
        // Gap: a gap between readings wider than the freshness bound.
        let gapped = [sample(0.0, 0), sample(20.0, 0), sample(100.0, 60_000_000)];
        assert_eq!(reason(&ok, &gapped), Some(MeterRejection::Gap));
        // Short span: the readings span less than the effective minimum window, and the job is NOT young.
        ok.running_since_s = Some(0.0); // running since 0, now 120: older than the 60 s window
        let short = [sample(100.0, 0), sample(120.0, 60_000_000)];
        assert_eq!(reason(&ok, &short), Some(MeterRejection::ShortSpan));
        // Young: a short span AND a job running less than the window — young, not a short span.
        let mut young = grant();
        young.running_since_s = Some(100.0); // running since 100, now 120: under the 60 s window
        assert_eq!(reason(&young, &short), Some(MeterRejection::Young));
        // Exact boundary: a span exactly at the least window (60 s) is not short (the least is the
        // floor), with every gap within the freshness bound and the newest fresh.
        let at_boundary = [sample(60.0, 0), sample(90.0, 0), sample(120.0, 60_000_000)];
        let mut banded = grant();
        banded.running_since_s = Some(0.0);
        assert_eq!(reason(&banded, &at_boundary), None);
        // Known age at zero and one samples: a job running less than the window is Young whether or
        // not it has two readings yet — age is checked before the sample count, never inferred from
        // a short span alone.
        let mut just_started = grant();
        just_started.running_since_s = Some(100.0); // running since 100, now 120: under the 60 s window
        assert_eq!(reason(&just_started, &[]), Some(MeterRejection::Young));
        assert_eq!(reason(&just_started, &[sample(100.0, 0)]), Some(MeterRejection::Young));
        // Unknown age at zero and one samples: with no running_since_s, age is unknown, so a job with
        // too few readings is TooFewPoints, never Young.
        assert_eq!(reason(&ok, &[]), Some(MeterRejection::TooFewPoints));
        assert_eq!(reason(&ok, &[sample(0.0, 0)]), Some(MeterRejection::TooFewPoints));
        // Age exactly at the minimum window is NOT young: the youth bound is [0, min), exclusive.
        // running since 60, now 120: age 60 == least_window 60, so a short span is ShortSpan. Two
        // readings span 110..120 (span 10 < least 60) so the span path — not the too-few-points path
        // — decides, and the age at the minimum makes it a short span, not youth.
        let mut exact_age = grant();
        exact_age.running_since_s = Some(60.0);
        let short_two = [sample(110.0, 0), sample(120.0, 60_000_000)]; // span 10 < least 60
        assert_eq!(reason(&exact_age, &short_two), Some(MeterRejection::ShortSpan));
        // Age just under the minimum window IS young.
        let mut under_age = grant();
        under_age.running_since_s = Some(61.0); // age 59 < 60
        assert_eq!(reason(&under_age, &short_two), Some(MeterRejection::Young));
        // Invalid vs a real gap: a nonfinite span (a NaN timestamp) is invalid input; a span between
        // two finite readings wider than the freshness bound is a real Gap.
        let nan_span = [sample(f64::NAN, 0), sample(120.0, 60_000_000)];
        assert_eq!(reason(&ok, &nan_span), Some(MeterRejection::Invalid));
        let real_gap = [sample(0.0, 0), sample(20.0, 0), sample(100.0, 60_000_000)];
        assert_eq!(reason(&ok, &real_gap), Some(MeterRejection::Gap));
        // An internal gap the endpoints hide: [0, NaN, 120] has finite endpoints and a finite full
        // span, but the middle reading is nonfinite. The window rate checks only the endpoints, so
        // the internal gap must be caught: a nonfinite gap is invalid input, not a real gap.
        let nan_internal = [sample(0.0, 0), sample(f64::NAN, 0), sample(120.0, 60_000_000)];
        assert_eq!(reason(&ok, &nan_internal), Some(MeterRejection::Invalid));
        // A valid full window is never rejected for age alone: a job with a full window but an
        // inconsistent (young) stamp still metered — youth is told apart only on the two already-
        // rejected paths, never over a valid window.
        let mut inconsistent = grant();
        inconsistent.running_since_s = Some(100.0); // young stamp, but the window below is full
        let full_window = [sample(0.0, 0), sample(30.0, 0), sample(60.0, 60_000_000), sample(90.0, 0), sample(120.0, 60_000_000)];
        assert_eq!(reason(&inconsistent, &full_window), None);
    }

    // danger: stuck: without post-grow settle and docker grow_share, restored jobs get chopped back down in 0.3s.
    #[test]
    fn contested_shrink_waits_for_post_grow_window_then_lends_if_still_idle() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };
        let mut state = grant();
        assert_eq!(grow_share(&state, &policy), 1.0);
        state.docker_grow = true;
        assert_eq!(grow_share(&state, &policy), 0.8);
        state.docker_grow = false;
        state.docker_metered = true;
        assert_eq!(grow_share(&state, &policy), 0.8);
        state.docker_metered = false;
        state.ask.cpu_millicores = 8_000;
        state.ask.cpu_min_millicores = Some(6_000);
        state.granted = Some(6);
        state.claim_placed = Some(6);
        state.running_since_s = Some(0.0);
        let grew = Some(LastGrantMove { at_mono_s: 1000.0, ok: true, grew_mono_s: Some(1000.0), shrunk: false, grew_sample: None });
        // Contiguous 30s readings (within learned_claim_fresh_s = 30s) at 1.0 core from when it was capped at 1 core.
        let stale = [sample(940.0, 0), sample(970.0, 30_000_000), sample(1000.0, 60_000_000)];
        assert!(idle_claim(&state, &stale, 1000.3, &policy).is_some(), "control: readings alone look idle on 6 cores");
        assert_eq!(grant_move(&state, &stale, 1000.3, 1000.3, grew, &policy, Some("waiter")), None, "must not shrink 0.3s after GROW");
        let early = [sample(999.0, 0), sample(1029.0, 15_000_000), sample(1059.0, 30_000_000)];
        assert_eq!(grant_move(&state, &early, 1059.0, 1059.0, grew, &policy, Some("waiter")), None, "still inside 60s post-grow settle window");
        let still_idle = [sample(1000.0, 0), sample(1030.0, 15_000_000), sample(1060.0, 30_000_000)];
        let mv = grant_move(&state, &still_idle, 1060.0, 1060.0, grew, &policy, Some("waiter")).expect("still-idle job lends again after settle");
        assert_eq!((mv.direction, mv.cores), (GrantDirection::Shrink, 1));
        // Trailing 60s window prevents 4m-old pre-grow idle samples from over-shrinking a newly busy job (job_e79882ea/job_5e3797a1).
        state.granted = Some(8);
        let mut s: Vec<CpuSample> = (0..=16).map(|i| sample(i as f64 * 15.0, i * 7_500_000)).collect(); // 0..240s @ 0.5
        s.extend([sample(255.0, 210_000_000), sample(270.0, 300_000_000), sample(285.0, 390_000_000), sample(300.0, 427_500_000)]); // 45s @ 6.0 + 15s @ 2.5 -> 60s tail 5.125
        assert_eq!(idle_claim(&state, &s, 300.0, &policy).unwrap().target, 7, "60s tail 5.125 must not over-shrink to 4");
    }

    // danger: stuck: without an unused-GROW cap, single-threaded work loops 1->6->1->6 and holds phantom debt.
    #[test]
    fn unused_grow_cap_stops_single_threaded_thrash_lifts_on_burst_and_backs_off_docker() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };

        // 1. Non-docker job: grows 1 -> 6, stays at 0.80 for 60s, shrunk 6 -> 1 -> capped at 1 even on 1.00
        //    ten minutes later; bursting past its claim (1.50 cores) lifts the cap immediately.
        let mut non_docker = grant();
        non_docker.ask.cpu_millicores = 8_000;
        non_docker.ask.cpu_min_millicores = Some(6_000);
        non_docker.granted = Some(1);
        non_docker.claim_placed = Some(6);
        non_docker.running_since_s = Some(0.0);
        let mut tracker = GrantRoundTracker::new();
        let trigger = [sample(990.0, 0), sample(1000.0, 10_000_000)]; // 1.0 core -> GROW
        let grew = tracker.run_round(&mut [("nd", &mut non_docker, &trigger, None)], 1000.0, 1000.0, &policy, |_| None, |_, mv| { mv.cores = 6; true });
        assert_eq!((grew.len(), non_docker.granted), (1, Some(6)));
        assert_eq!(non_docker.unused_grow.pending, Some(PendingGrow { from: 1, to: 6, at_s: 1000.0 }));

        let idle_post = [sample(1000.0, 10_000_000), sample(1030.0, 34_000_000), sample(1060.0, 58_000_000)]; // 0.80 cores
        let shrunk = tracker.run_round(&mut [("nd", &mut non_docker, &idle_post, Some("waiter"))], 1060.0, 1060.0, &policy, |_| None, |_, _| true);
        assert_eq!((shrunk[0].1.direction, shrunk[0].1.cores, non_docker.granted), (GrantDirection::Shrink, 1, Some(1)));
        assert_eq!(non_docker.unused_grow.cap.map(|c| (c.cap_cores, c.rounds)), Some((1, 1)));

        // Still single-threaded (1.00 core) 10 minutes later: non-docker stays capped at 1 (no GROW!).
        let still_1 = [sample(1650.0, 0), sample(1660.0, 10_000_000)];
        assert_eq!(effective_grow_cap(&non_docker, &still_1, 1660.0, &policy), Some(1));
        assert!(tracker.run_round(&mut [("nd", &mut non_docker, &still_1, None)], 1660.0, 1660.0, &policy, |_| None, |_, _| true).is_empty());

        // Bursts past its 1-core soft claim (1.50 cores): cap clears immediately and job GROWs.
        let burst = [sample(1660.0, 10_000_000), sample(1670.0, 25_000_000)];
        assert_eq!(effective_grow_cap(&non_docker, &burst, 1670.0, &policy), None);
        let regrew = tracker.run_round(&mut [("nd", &mut non_docker, &burst, None)], 1670.0, 1670.0, &policy, |_| None, |_, _| true);
        assert_eq!(regrew.len(), 1);
        assert_eq!(regrew[0].1.direction, GrantDirection::Grow);
        assert_eq!(non_docker.unused_grow.cap, None);

        // 2. Docker job at CFS cap: exponential re-probe backoff (300s -> 600s -> 1200s); using 5.5 cores clears cap.
        let mut docker = grant();
        docker.ask.cpu_millicores = 8_000;
        docker.ask.cpu_min_millicores = Some(6_000);
        docker.docker_metered = true;
        docker.docker_grow = true;
        docker.granted = Some(1);
        docker.claim_placed = Some(6);
        docker.running_since_s = Some(0.0);
        let mut dtracker = GrantRoundTracker::new();
        // Mark as previously shrunk once so `never_shrunk` is false and the metered GROW path governs.
        dtracker.memory.insert("dk".into(), LastGrantMove { at_mono_s: 900.0, ok: true, grew_mono_s: None, shrunk: true, grew_sample: None });
        let d_trig = [sample(990.0, 0), sample(1000.0, 9_000_000)]; // 0.90 >= 0.80 docker share
        let d_grew = dtracker.run_round(&mut [("dk", &mut docker, &d_trig, None)], 1000.0, 1000.0, &policy, |_| None, |_, mv| { mv.cores = 6; true });
        assert_eq!((d_grew[0].1.direction, docker.granted), (GrantDirection::Grow, Some(6)));
        let d_idle = [sample(1000.0, 9_000_000), sample(1030.0, 33_000_000), sample(1060.0, 57_000_000)]; // 0.80
        let d_shrank = dtracker.run_round(&mut [("dk", &mut docker, &d_idle, Some("waiter"))], 1060.0, 1060.0, &policy, |_| None, |_, _| true);
        assert_eq!((d_shrank[0].1.direction, docker.granted), (GrantDirection::Shrink, Some(1)));
        assert_eq!(docker.unused_grow.cap.map(|c| (c.cap_cores, c.rounds)), Some((1, 1)));

        // At +299s: still capped (5m backoff not yet elapsed).
        let d_299 = [sample(1349.0, 0), sample(1359.0, 9_000_000)];
        assert_eq!(effective_grow_cap(&docker, &d_299, 1359.0, &policy), Some(1));
        assert!(dtracker.run_round(&mut [("dk", &mut docker, &d_299, None)], 1359.0, 1359.0, &policy, |_| None, |_, _| true).is_empty());

        // At +300s: one re-probe allowed; if STILL unused (0.80), rounds escalates to 2 (600s backoff).
        let d_300 = [sample(1350.0, 0), sample(1360.0, 9_000_000)];
        assert_eq!(effective_grow_cap(&docker, &d_300, 1360.0, &policy), None);
        let probe1 = dtracker.run_round(&mut [("dk", &mut docker, &d_300, None)], 1360.0, 1360.0, &policy, |_| None, |_, mv| { mv.cores = 6; true });
        assert_eq!((probe1[0].1.direction, docker.granted), (GrantDirection::Grow, Some(6)));
        let d_idle2 = [sample(1360.0, 9_000_000), sample(1390.0, 33_000_000), sample(1420.0, 57_000_000)];
        let d_shrank2 = dtracker.run_round(&mut [("dk", &mut docker, &d_idle2, Some("waiter"))], 1420.0, 1420.0, &policy, |_| None, |_, _| true);
        assert_eq!((d_shrank2[0].1.direction, docker.granted), (GrantDirection::Shrink, Some(1)));
        assert_eq!(docker.unused_grow.cap.map(|c| (c.cap_cores, c.rounds)), Some((1, 2)));
        assert_eq!(docker_reprobe_backoff_s(1), 300.0);
        assert_eq!(docker_reprobe_backoff_s(2), 600.0);
        assert_eq!(docker_reprobe_backoff_s(3), 1200.0);
        assert_eq!(docker_reprobe_backoff_s(4), 1200.0);

        // At +599s (2019s): still capped; at +600s (2020s): re-probe #2, and this time it uses 5.5 cores -> cap clears completely!
        let d_599 = [sample(2009.0, 0), sample(2019.0, 9_000_000)];
        assert_eq!(effective_grow_cap(&docker, &d_599, 2019.0, &policy), Some(1));
        let d_600 = [sample(2010.0, 0), sample(2020.0, 9_000_000)];
        let probe2 = dtracker.run_round(&mut [("dk", &mut docker, &d_600, None)], 2020.0, 2020.0, &policy, |_| None, |_, mv| { mv.cores = 6; true });
        assert_eq!((probe2[0].1.direction, docker.granted), (GrantDirection::Grow, Some(6)));
        let parallel_used = [sample(2020.0, 9_000_000), sample(2050.0, 174_000_000), sample(2080.0, 339_000_000)]; // 5.5 cores sustained over 60s!
        observe_samples(&mut docker, &parallel_used, &policy);
        assert_eq!(docker.unused_grow, UnusedGrowState::default(), "using grown cores clears both pending and cap");

        // 3. Uncontested (idle-box, 300s window) shrink after unused GROW also sets the cap, stopping 15-round thrash.
        let mut idle_box = grant();
        idle_box.ask.cpu_millicores = 8_000;
        idle_box.granted = Some(1);
        idle_box.claim_placed = Some(6);
        idle_box.running_since_s = Some(0.0);
        let mut itracker = GrantRoundTracker::new();
        let igrew = itracker.run_round(&mut [("ib", &mut idle_box, &trigger, None)], 1000.0, 1000.0, &policy, |_| None, |_, mv| { mv.cores = 6; true });
        assert_eq!((igrew[0].1.direction, idle_box.granted), (GrantDirection::Grow, Some(6)));
        let long_idle: Vec<CpuSample> = (0..=15).map(|i| sample(1000.0 + i as f64 * 20.0, i * 16_000_000)).collect(); // 0.80 cores over 300s
        let ishrank = itracker.run_round(&mut [("ib", &mut idle_box, &long_idle, None)], 1300.0, 1300.0, &policy, |_| None, |_, _| true);
        assert_eq!((ishrank[0].1.direction, ishrank[0].1.cores, idle_box.granted), (GrantDirection::Shrink, 1, Some(1)));
        assert_eq!(idle_box.unused_grow.cap.map(|c| (c.cap_cores, c.rounds)), Some((1, 1)));

        // 4. Forced shrink clears pending without recording a cap.
        let mut forced = grant();
        forced.granted = Some(1);
        record_grow(&mut forced, 1, 6, 1000.0);
        record_forced_shrink(&mut forced, 1);
        assert_eq!(forced.unused_grow, UnusedGrowState::default());
    }

    // danger: stuck: a shrunk metered docker job re-entering blind ceiling grow loops and starves peers.
    #[test]
    fn metered_docker_job_never_reenters_blind_ceiling_grow_after_shrink() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };

        // 1. Initial boost works once; after an idle shrink and a later metered GROW (2 -> 8),
        //    the next uncontested round must NOT blindly jump 8 -> 16.
        let mut dk = grant();
        dk.ask.cpu_millicores = 16_000;
        dk.ask.cpu_min_millicores = Some(8_000);
        dk.granted = Some(8);
        dk.claim_placed = Some(8);
        dk.running_since_s = Some(0.0);
        dk.docker_metered = true;
        dk.docker_grow = true;
        let mut tracker = GrantRoundTracker::new();

        // Initial boost before any shrink: 8 -> 16 (control).
        let init = tracker.run_round(&mut [("dk", &mut dk, &[], None)], 10.0, 10.0, &policy, |_| None, |_, _| true);
        assert_eq!((init.len(), dk.granted), (1, Some(16)));

        // Idle for 60s under contention: shrinks 16 -> 2.
        let idle = [sample(10.0, 0), sample(40.0, 39_000_000), sample(70.0, 78_000_000)]; // 1.30 cores
        let shrank = tracker.run_round(&mut [("dk", &mut dk, &idle, Some("waiter"))], 70.0, 70.0, &policy, |_| None, |_, _| true);
        assert_eq!((shrank[0].1.direction, dk.granted), (GrantDirection::Shrink, Some(2)));

        // Bursts past its 2-core claim (1.95 cores) after backoff -> metered GROW 2 -> 8 (owed least).
        let burst = [sample(360.0, 0), sample(370.0, 19_500_000)]; // 1.95 cores >= 0.8 * 2
        let regrew = tracker.run_round(&mut [("dk", &mut dk, &burst, None)], 370.0, 370.0, &policy, |_| None, |_, mv| { mv.cores = 8; true });
        assert_eq!((regrew[0].1.direction, dk.granted), (GrantDirection::Grow, Some(8)));

        // One second later, still uncontested and using 1.95 (< 0.8 * 8): must NOT blindly jump 8 -> 16!
        let next = tracker.run_round(&mut [("dk", &mut dk, &burst, None)], 371.0, 371.0, &policy, |_| None, |_, _| true);
        assert!(next.is_empty(), "post-shrink metered GROW must not re-arm blind docker ceiling jump: {next:?}");

        // 2. Clamped/failed GROW (ok = false) after a shrink must NOT re-arm blind ceiling jump.
        let mut clamped = grant();
        clamped.ask.cpu_millicores = 8_000;
        clamped.ask.cpu_min_millicores = Some(4_000);
        clamped.granted = Some(8);
        clamped.claim_placed = Some(8);
        clamped.running_since_s = Some(0.0);
        clamped.docker_metered = true;
        clamped.docker_grow = true;
        let mut ctracker = GrantRoundTracker::new();
        let c_idle = [sample(0.0, 0), sample(30.0, 36_000_000), sample(60.0, 72_000_000)]; // 1.20 -> shrink to 2
        let c_shrank = ctracker.run_round(&mut [("cl", &mut clamped, &c_idle, Some("waiter"))], 60.0, 60.0, &policy, |_| None, |_, _| true);
        assert_eq!((c_shrank[0].1.direction, clamped.granted), (GrantDirection::Shrink, Some(2)));
        // Metered GROW attempt fails/clamps (ok = false).
        let c_busy = [sample(60.0, 72_000_000), sample(70.0, 90_000_000)]; // 1.80 >= 0.8 * 2
        let c_fail = ctracker.run_round(&mut [("cl", &mut clamped, &c_busy, None)], 70.0, 70.0, &policy, |_| None, |_, _| false);
        assert_eq!((c_fail[0].1.direction, c_fail[0].2), (GrantDirection::Grow, false));
        // After backoff elapses while idle (0.99 cores < 0.8 * 2): must NOT blindly jump 2 -> 8!
        let c_quiet = [sample(120.0, 0), sample(135.0, 14_850_000)]; // 0.99 cores
        let c_next = ctracker.run_round(&mut [("cl", &mut clamped, &c_quiet, None)], 135.0, 135.0, &policy, |_| None, |_, _| true);
        assert!(c_next.is_empty(), "failed GROW after shrink must not re-arm blind docker ceiling jump: {c_next:?}");

        // 3. Adopted after daemon restart while already shrunk (granted = 1 < claim_placed = 8, empty tracker):
        //    must NOT blindly jump 1 -> 16, and even after a metered GROW back to 8 == claim_placed must NOT jump 8 -> 16.
        let mut adopted = grant();
        adopted.ask.cpu_millicores = 16_000;
        adopted.ask.cpu_min_millicores = Some(8_000);
        adopted.granted = Some(1);
        adopted.claim_placed = Some(8);
        adopted.running_since_s = Some(0.0);
        adopted.docker_metered = true;
        adopted.docker_grow = true;
        let mut atracker = GrantRoundTracker::new();
        let a_quiet = [sample(10.0, 0), sample(25.0, 1_800_000)]; // 0.12 cores
        assert!(atracker.run_round(&mut [("ad", &mut adopted, &a_quiet, None)], 25.0, 25.0, &policy, |_| None, |_, _| true).is_empty(),
            "adopted job already below claim_placed must not blindly jump to ceiling");
        let a_busy = [sample(25.0, 1_800_000), sample(40.0, 27_600_000)]; // 1.72 cores >= 0.8 * 1
        let a_grow = atracker.run_round(&mut [("ad", &mut adopted, &a_busy, None)], 40.0, 40.0, &policy, |_| None, |_, mv| { mv.cores = 8; true });
        assert_eq!((a_grow[0].1.direction, adopted.granted), (GrantDirection::Grow, Some(8)));
        let a_next = atracker.run_round(&mut [("ad", &mut adopted, &a_busy, None)], 41.0, 41.0, &policy, |_| None, |_, _| true);
        assert!(a_next.is_empty(), "adopted shrunk job restored to claim_placed must not blindly jump to ceiling: {a_next:?}");

        // 4. Controls: unshrunk metered docker job with NO node readings yet retries after backoff,
        //    but once CPU readings show low use (1.09 of 12, job_ce6a721c) it must NOT blind-jump; unmetered still grows.
        let mut fresh = grant();
        (fresh.ask.cpu_millicores, fresh.ask.cpu_min_millicores) = (16_000, Some(8_000));
        (fresh.granted, fresh.claim_placed, fresh.docker_metered, fresh.docker_grow) = (Some(8), Some(8), true, true);
        let mut ftracker = GrantRoundTracker::new();
        let f_fail = ftracker.run_round(&mut [("fr", &mut fresh, &[], None)], 10.0, 10.0, &policy, |_| None, |_, _| false);
        assert_eq!((f_fail[0].1.direction, f_fail[0].2), (GrantDirection::Grow, false));
        assert!(ftracker.run_round(&mut [("fr", &mut fresh, &[sample(60.0, 0), sample(75.0, 16_350_000)], None)], 75.0, 75.0, &policy, |_| None, |_, _| true).is_empty(),
            "metered docker with low reading must not blind-jump");
        fresh.ever_shrunk = true;
        assert!(ftracker.run_round(&mut [("fr", &mut fresh, &[], None)], 75.5, 75.5, &policy, |_| None, |_, _| true).is_empty(),
            "adopted job with ever_shrunk must not blind-jump even at granted == placed");
        fresh.ever_shrunk = false;
        let f_ok = ftracker.run_round(&mut [("fr", &mut fresh, &[], None)], 76.0, 76.0, &policy, |_| None, |_, _| true);
        assert_eq!((f_ok[0].1.direction, fresh.granted), (GrantDirection::Grow, Some(16)));

        let mut unmet = grant();
        (unmet.ask.cpu_millicores, unmet.ask.cpu_min_millicores) = (16_000, Some(8_000));
        (unmet.granted, unmet.claim_placed, unmet.unmetered, unmet.docker_metered, unmet.docker_grow) = (Some(2), Some(8), vec!["docker".into()], false, true);
        let mut utracker = GrantRoundTracker::new();
        let u_ok = utracker.run_round(&mut [("um", &mut unmet, &[], None)], 10.0, 10.0, &policy, |_| None, |_, _| true);
        assert_eq!((u_ok[0].1.direction, unmet.granted), (GrantDirection::Grow, Some(16)));
    }

    // danger: stuck: without exponential backoff after unused grows, wavy jobs swing 2->7->2 every minute and starve queued work.
    #[test]
    fn unused_grow_exponential_backoff_stops_crest_chasing_and_resets_when_used() {
        let policy = GrantReleasePolicy { busy_window_fab_s: 60, busy_window_s: 300, learned_claim_fresh_s: 30.0, ..Default::default() };
        let burst = |t: f64, cores: f64| [sample(t - 15.0, 0), sample(t, (cores * 15e6) as u64)];
        let idle = |t0: f64| [sample(t0, 0), sample(t0 + 30.0, 18_600_000), sample(t0 + 60.0, 37_200_000)];

        // (a) Oscillating non-docker job (modeled on job_5159afc56af4): 2x -> 4x -> 8x cap (120s -> 240s -> 480s).
        let mut wavy = grant();
        (wavy.ask.cpu_millicores, wavy.ask.cpu_min_millicores, wavy.ask.strict) = (8_000, Some(2_000), true);
        (wavy.granted, wavy.claim_placed, wavy.running_since_s) = (Some(2), Some(2), Some(0.0));
        let mut tr = GrantRoundTracker::new();
        let step = |tr: &mut GrantRoundTracker, st: &mut RunningJobGrantState, s: &[CpuSample], t: f64, w: Option<&str>| {
            tr.run_round(&mut [("wv", st, s, w)], t, t, &policy, |_| None, |_, _| true)
        };

        assert_eq!(step(&mut tr, &mut wavy, &burst(1000.0, 5.38), 1000.0, None)[0].1.direction, GrantDirection::Grow);
        assert_eq!(wavy.granted, Some(7));
        // Neither a straddling pre-grow crest nor a brief 20s post-grow crest tail (3.5 cores then idle -> 60s mean 1.30 <= 2.2) clears pending.
        observe_samples(&mut wavy, &[sample(995.0, 0), sample(1005.0, 40_000_000)], &policy);
        let tail_then_idle = [sample(1000.0, 0), sample(1020.0, 70_000_000), sample(1040.0, 74_000_000), sample(1060.0, 78_000_000)];
        observe_samples(&mut wavy, &tail_then_idle[..2], &policy);
        assert!(wavy.unused_grow.pending.is_some(), "single 20s post-grow crest tail must not wipe pending");
        assert_eq!((step(&mut tr, &mut wavy, &tail_then_idle, 1060.0, Some("p0"))[0].1.direction, wavy.granted), (GrantDirection::Shrink, Some(2)));

        let mut shrink_at = 1060.0;
        for wait in [120.0, 240.0, 480.0, 480.0] {
            assert!(step(&mut tr, &mut wavy, &burst(shrink_at + wait - 1.0, 5.0), shrink_at + wait - 1.0, None).is_empty(), "held inside {wait}s backoff");
            let grow_at = shrink_at + wait;
            assert_eq!(step(&mut tr, &mut wavy, &burst(grow_at, 5.0), grow_at, None)[0].1.direction, GrantDirection::Grow, "grows at +{wait}s");
            if wait < 480.0 || shrink_at < 2000.0 {
                assert_eq!((step(&mut tr, &mut wavy, &idle(grow_at), grow_at + 60.0, Some("p0"))[0].1.direction, wavy.granted), (GrantDirection::Shrink, Some(2)));
                shrink_at = grow_at + 60.0;
            }
        }
        // (c) Real sustained post-grow use (5.5 cores across full 60s window) resets backoff so a later quiet->shrink->wake grows immediately.
        observe_samples(&mut wavy, &[sample(2560.0, 0), sample(2590.0, 165_000_000), sample(2620.0, 330_000_000)], &policy);
        assert_eq!(wavy.unused_grow, UnusedGrowState::default());
        assert_eq!((step(&mut tr, &mut wavy, &idle(2620.0), 2680.0, Some("p0"))[0].1.direction, wavy.granted), (GrantDirection::Shrink, Some(2)));
        assert_eq!(step(&mut tr, &mut wavy, &burst(2690.0, 3.5), 2690.0, None)[0].1.direction, GrantDirection::Grow);

        // (b) Genuine sustained riser grows 2 -> 4 -> 8 -> 16 across consecutive 15s readings with zero backoff.
        let mut riser = grant();
        (riser.granted, riser.claim_placed, riser.running_since_s) = (Some(2), Some(2), Some(0.0));
        let mut rt = GrantRoundTracker::new();
        for (t, rate, want) in [(100.0, 2.5, 4), (115.0, 4.2, 8), (130.0, 8.5, 16)] {
            let mv = rt.run_round(&mut [("rs", &mut riser, &burst(t, rate), None)], t, t, &policy, |_| None, |_, _| true);
            assert_eq!((mv[0].1.direction, riser.granted), (GrantDirection::Grow, Some(want)));
        }
        // (d) Overshoot grow (4->8, 4.5 cores -> shrunk 8->6, job_5e3797a1) backs off 120s instead of bouncing 3s later.
        let mut os = grant();
        (os.ask.cpu_millicores, os.ask.cpu_min_millicores) = (8_000, Some(4_000));
        (os.granted, os.claim_placed, os.running_since_s) = (Some(4), Some(4), Some(0.0));
        let mut otr = GrantRoundTracker::new();
        assert_eq!(otr.run_round(&mut [("os", &mut os, &burst(1000.0, 5.9), None)], 1000.0, 1000.0, &policy, |_| None, |_, _| true)[0].1.cores, 8);
        let partial = [sample(1000.0, 0), sample(1030.0, 150_000_000), sample(1060.0, 270_000_000)]; // 4.50 mean < 8
        observe_samples(&mut os, &partial, &policy);
        assert!(os.unused_grow.pending.is_some(), "4.5 cores on 4->8 must not clear pending");
        assert_eq!(otr.run_round(&mut [("os", &mut os, &partial, Some("p0"))], 1060.0, 1060.0, &policy, |_| None, |_, _| true)[0].1.cores, 6);
        assert!(otr.run_round(&mut [("os", &mut os, &burst(1063.0, 6.48), None)], 1063.0, 1063.0, &policy, |_| None, |_, _| true).is_empty(), "overshoot shrink must block 3s bounce");
        // (e) No chained speculative grow on the same stale reading (job_23575272), and single 15s spike from idle waits for 2nd busy reading while owed (< min) grows on 1st.
        let mut sp = grant();
        (sp.ask.cpu_millicores, sp.ask.cpu_min_millicores) = (16_000, Some(8_000));
        (sp.granted, sp.claim_placed, sp.running_since_s) = (Some(12), Some(12), Some(0.0));
        let one_spike = [sample(70.0, 0), sample(85.0, 30_000_000), sample(100.0, 240_000_000)]; // 2.0 then 14.0
        assert_eq!(grant_move(&sp, &one_spike, 100.0, 100.0, None, &policy, None), None, "15s spike from idle holds");
        let two_busy = [sample(70.0, 0), sample(85.0, 30_000_000), sample(100.0, 240_000_000), sample(115.0, 450_000_000)];
        let mut str = GrantRoundTracker::new();
        assert_eq!(str.run_round(&mut [("sp", &mut sp, &two_busy, None)], 115.0, 115.0, &policy, |_| None, |_, mv| { mv.cores = 13; true })[0].1.cores, 13);
        assert!(str.run_round(&mut [("sp", &mut sp, &two_busy, None)], 115.5, 115.5, &policy, |_| None, |_, _| true).is_empty(), "no chained speculative grow on same reading");
        (sp.granted, sp.claim_placed) = (Some(2), Some(8));
        assert_eq!(grant_move(&sp, &one_spike, 100.0, 100.0, None, &policy, None).map(|m| m.direction), Some(GrantDirection::Grow), "owed (< min) still grows on 1st spike");
    }
}
