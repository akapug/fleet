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

/// Settings the one resize round replaced, ignored in a policy file and refused by `config.set`:
/// `job.idle_claim_window_s` (a waiting job's own reclaim: the round's contested shrink reads
/// job.busy_window_fab_s), `job.grow_past_placed` (asks are ceilings: an elastic GROW always may reach its ask, a
/// strict one its placed grant), `placement.exact_p0_yield_after_s` (an exact p0 ask reclaims as every outranking
/// waiter does) and `node.pinned_drain_patience_s` (one pin patience, node.pin_patience_s).
pub fn retired(key: &str) -> bool {
    matches!(key, "job.idle_claim_window_s" | "job.grow_past_placed" | "placement.exact_p0_yield_after_s" | "node.pinned_drain_patience_s")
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
        | "job.grant_release_interval_s" | "job.grant_release_margin" | "job.grant_release_floor_cores" | "job.grant_release_grow_share"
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
        "job.grant_release_floor_cores" => policy.grant_release_floor_cores = whole(v).and_then(|n| u32::try_from(n).ok()).filter(|n| *n >= 1).ok_or_else(|| format!("policy.{k} must be a whole number of cores >= 1"))?,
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
    pub fn validate(&self) -> Result<(), String> {
        let rules = [
            (self.busy_window_s >= 1, "policy.job.busy_window_s must be at least 1"),
            (self.busy_window_fab_s >= 1, "policy.job.busy_window_fab_s must be at least 1"),
            (self.grant_release_floor_cores >= 1, "policy.job.grant_release_floor_cores must be at least 1"),
            (finite_in(self.grant_release_margin, 1.0, 4.0), "policy.job.grant_release_margin must be a number from 1 to 4"),
            (self.grant_release_grow_share.is_finite() && self.grant_release_grow_share > 0.0 && self.grant_release_grow_share <= 4.0, "policy.job.grant_release_grow_share must be above 0 and at most 4"),
            (valid_grow_min_factor(self.grant_release_grow_min_factor), GROW_MIN_FACTOR_RULE),
            (self.learned_claim_fresh_s.is_finite() && self.learned_claim_fresh_s >= 0.0, "policy.placement.learned_claim_fresh_s must be >= 0"),
            (self.cores_min_share.contains_key("bulk") && self.cores_min_share.values().all(|&v| finite_in(v, 0.0, 1.0)), "policy.fab.cores_min_share must map classes to 0..=1 and name bulk"),
        ];
        for (ok, msg) in rules { if !ok { return Err(msg.to_string()); } }
        Ok(())
    }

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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuSample { pub when_s: f64, pub cpu_usec: u64 }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantDirection { Grow, Shrink }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantMove { pub cores: u32, pub direction: GrantDirection, pub why: String }

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LastGrantMove { pub at_mono_s: f64, pub ok: bool, pub grew_mono_s: Option<f64> }

#[derive(Debug, Clone, PartialEq)]
pub struct RunningJobGrantState {
    pub ask: CoreAsk, pub granted: Option<u32>, pub claim_placed: Option<u32>, pub claim_ceiling: Option<u32>,
    pub claim_core_s: Option<f64>, pub claim_since_s: Option<f64>, pub running_since_s: Option<f64>,
    pub grant_by: Option<String>, pub unmetered: Vec<String>, pub docker_metered: bool,
    /// Filled on the planning copy from the current job priority and placement.gate_min_cores.
    /// Only sampled idle release uses it, not admission or the return of borrowed cores.
    pub p0_idle_floor: u32,
}

/// Stateful per-attempt memory across `grant_round` passes.
#[derive(Debug, Clone, Default)]
pub struct GrantRoundTracker { pub memory: BTreeMap<String, LastGrantMove> }

impl GrantRoundTracker {
    pub fn new() -> Self { Self::default() }

    /// One round over the running jobs: each `(key, state, samples, contested)`, where `contested` names the job waiting
    /// for cores on its node that is no less urgent than it (`grant_move`), if any.
    pub fn run_round<F>(&mut self, jobs: &mut [(&str, &mut RunningJobGrantState, &[CpuSample], Option<&str>)], moment_s: f64, now_mono_s: f64, policy: &GrantReleasePolicy, mut resize_fn: F) -> Vec<(String, GrantMove, bool)>
    where F: FnMut(&str, &mut GrantMove) -> bool {
        if policy.grant_release_interval_s == 0 { return Vec::new(); }
        let (mut live, mut applied) = (BTreeSet::new(), Vec::new());
        for (key, state, samples, contested) in jobs.iter_mut() {
            live.insert((*key).to_string());
            let prev = self.memory.get(*key).copied();
            let Some(mut mv) = grant_move(state, samples, moment_s, now_mono_s, prev, policy, *contested) else { continue };
            // The resize may take less than the move asked (a GROW clamped to its node's claim room) and says so in mv.
            let ok = resize_fn(key, &mut mv);
            if ok { move_claim(state, mv.cores, moment_s); }
            let grew_mono_s = if mv.direction == GrantDirection::Grow && ok { Some(now_mono_s) } else { prev.and_then(|p| p.grew_mono_s) };
            self.memory.insert((*key).to_string(), LastGrantMove { at_mono_s: now_mono_s, ok, grew_mono_s });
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

pub fn latest_rate(samples: &[CpuSample]) -> Option<f64> {
    (samples.len() >= 2).then(|| pair_rate(samples[samples.len() - 2], samples[samples.len() - 1])).flatten()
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
    if state.grant_by.is_some() || !(seat || policy.grant_release_reserve) || state.unmetered.iter().any(|m| !(m == "docker" && state.docker_metered)) { return None; }
    let least = if seat && !state.ask.strict { 0 } else { span.0 };
    Some(least.max(protected_width(state, policy)).max(state.p0_idle_floor))
}

/// A running job holding cores it does not use, as a job waiting on its node's claims reads it (`idle_claim`): what the
/// round's contested shrink takes (`grant_move`) and capacity.read names.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IdleClaim {
    /// The cores it holds now.
    pub held: u32,
    /// The grant its use asks: its use at job.grant_release_margin, never under its least (`movable_least`) or
    /// job.grant_release_floor_cores.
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
    if samples.len() < 2 { return None; }
    let least = movable_least(state, policy)?;
    let (first, last, fresh) = (samples[0], samples[samples.len() - 1], policy.learned_claim_fresh_s);
    let window_s = last.when_s - first.when_s;
    let least_window = policy.busy_window_fab_s.min(policy.busy_window_s) as f64;
    if !window_s.is_finite() || window_s < least_window || !finite_in(now_s - last.when_s, 0.0, fresh) { return None; }
    if samples.windows(2).any(|w| { let g = w[1].when_s - w[0].when_s; !g.is_finite() || g > fresh }) { return None; }
    let used = window_rate(samples)?.max(latest_rate(samples).unwrap_or(0.0));
    let held = held_cores(state);
    let target = ceil_cores(used * policy.grant_release_margin, policy.grant_release_floor_cores.max(least)).min(held);
    (target < held).then_some(IdleClaim { held, target, used, window_s })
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
        None if !state.ask.strict => ask,
        None => placed_cores(state).min(ask),
    }
}

pub fn grant_move(state: &RunningJobGrantState, samples: &[CpuSample], moment_s: f64, now_mono_s: f64, last: Option<LastGrantMove>, policy: &GrantReleasePolicy, contested: Option<&str>) -> Option<GrantMove> {
    let (seat, least) = (seat_ask(&state.ask, policy), movable_least(state, policy)?);
    let (margin, interval) = (policy.grant_release_margin, policy.grant_release_interval_s as f64);
    let (claim, window) = (held_cores(state), if seat { policy.busy_window_s } else { policy.busy_window_fab_s.min(policy.busy_window_s) });
    let ceiling = grow_ceiling(state);
    if last.is_some_and(|p| !p.ok && (now_mono_s - p.at_mono_s) < interval) { return None; }
    if let Some(rate) = (claim < ceiling).then(|| latest_rate(samples)).flatten().filter(|&r| r >= policy.grant_release_grow_share * claim as f64) {
        let least_jump = ceil_cores(f64::from(claim) * policy.grant_release_grow_min_factor, 0);
        let cores = ((rate * margin).ceil() as u32).max(least_jump).min(ceiling);
        // At factor 1 the reading can already fit. A no-op would restart the post-grow shrink window.
        if cores > claim {
            return Some(GrantMove { cores, direction: GrantDirection::Grow, why: format!("used {rate:.2} of its {claim}-core claim in its last reading") });
        }
    }
    if let Some(waiter) = contested {
        if let Some(ic) = idle_claim(state, samples, moment_s, policy) {
            return Some(GrantMove { cores: ic.target, direction: GrantDirection::Shrink, why: format!(
                "used {:.2} of its {}-core claim over its last {:.0}s, margin {margin}; for {waiter}", ic.used, ic.held, ic.window_s) });
        }
    }
    if moment_s - state.running_since_s? < window as f64 || last.is_some_and(|p| (now_mono_s - p.at_mono_s) < interval || p.grew_mono_s.is_some_and(|g| (now_mono_s - g) < window as f64)) { return None; }
    let (p90, floor) = (sampled_p90(samples, now_mono_s, policy, Some(window))?, policy.grant_release_floor_cores.max(least));
    let cores = ceil_cores(p90 * margin, floor);
    if cores >= claim { return None; }
    let suffix = if least == 0 { String::new() } else if state.p0_idle_floor == floor { " (p0 idle floor)".to_owned() }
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
