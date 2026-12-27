//! Duty 6 (`HooksDuty`) implementing [`fleetd_infra::duty::Duty`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use fleetd_infra::duty::{Call as DutyCall, Duty, Refusal, Writes, SETTLE, WORDS_OP};
use fleetd_infra::proc::{process_tree_births_in, thread_cpu};
use fleetd_infra::json;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::adapters::{
    adapter_for, extract_hook_event, render_judgment, should_deny_json, main_session_title, with_session_title, AdapterConfig,
    AdapterKind, AdapterRuntime,
};
use crate::afterpool::{AfterLane, AfterPool, AfterPoolConfig};
use crate::apart::ApartStats;
use crate::chains::{ChainConfig, ProductionRuleHost, RungTiming};
use crate::effects::NOT_MOVED_PREFIX;
use crate::hosted::selection::SelectionMode;
use crate::inject::{rerank, round4, score_candidates, scrub_hits, Candidate, InjectConfig};
use crate::settle::Settlement;
use crate::{Call, EvaluationError, Event, Object};

#[derive(Clone, Debug)]
pub struct Observed {
    pub seat: String,
    pub event: String,
    pub payload: crate::payload::Payload,
    pub hook_pid: Option<i32>,
    pub refused: Option<String>,
}

/// Called with each served event of a seat, before the answer is handed back: it must only hand the event over.
pub type Observer = std::sync::Arc<dyn Fn(Observed) + Send + Sync>;

/// Called with every served hook event (whether or not a seat resolved, e.g. subagent `StopFailure`), before the answer
/// is handed back: it must only hand the event over without blocking.
pub type EventObserver = std::sync::Arc<dyn Fn(&str, &Object) + Send + Sync>;

pub type SliceTurn = std::sync::Arc<
    dyn Fn(&Path, &Object, &BTreeMap<String, Value>, f64) -> Result<(), (&'static str, String)> + Send + Sync,
>;

pub type FrictionWake = std::sync::Arc<
    dyn Fn(&Path, &BTreeMap<String, Value>, f64) -> Result<(), (&'static str, String)> + Send + Sync,
>;

/// The `agent_type` a call of a headless helper gets here: a session of its own, unlike a Claude subagent.
pub(crate) const HEADLESS_HELPER: &str = "headless-helper";

/// The agent id a headless helper's start carries in its env (fleetd-seats launch_headless_helper); None for a seat's own call.
fn helper_agent(request: &Object) -> Option<&str> {
    request.get("env")?.get("FLEET_HELPER_AGENT")?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn run_slice_turn(
    producer: Option<&SliceTurn>,
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    s: &Settlement,
) {
    let Some(producer) = producer else { return };
    if s.event != Event::Stop || crate::settle::stop_blocks(&s.action, s.exit) {
        return;
    }
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        producer(global_dir, &s.payload, settings, s.at)
    }));
    let fault = match ran {
        Ok(Ok(())) => return,
        Ok(Err(fault)) => fault,
        Err(_) => ("panic", "the slice producer panicked".to_string()),
    };
    crate::settle::saiddone::swallow(global_dir, "owner_actuator.slice", fault.0, &fault.1);
}

fn denied(action: &str) -> Option<String> {
    if !action.contains("\"deny\"") {
        return None;
    }
    let got: Value = json::decode(action.as_bytes()).ok()?;
    let out = got.get("hookSpecificOutput")?;
    (out.get("permissionDecision").and_then(Value::as_str) == Some("deny")).then(|| match out.get("permissionDecisionReason") {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    })
}

/// The four handler ops Duty 6 owns in `ledger/routes-duty1.jsonl`.
pub const HOOKS_OPS: [&str; 4] = [
    "hook.policy",
    "hook.after",
    "hook.stats",
    "relevance.score",
];

/// Default per-event deadline budget in seconds for an event `fleetd.hook_policy_seconds` names no row for.
pub const DEFAULT_EVENT_DEADLINE_SECS: f64 = 10.0;
pub const POLICY_SECONDS_KEY: &str = "fleetd.hook_policy_seconds";
pub const ANSWER_MARGIN_KEY: &str = "fleetd.hook_answer_margin_ms";
pub const PATIENCE_ENV: &str = "FLEET_HOOK_PATIENCE_MS";
pub const DEFAULT_ANSWER_MARGIN_MS: u64 = 1000;

fn default_answer_margin_ms() -> u64 {
    DEFAULT_ANSWER_MARGIN_MS
}

fn policy_seconds(settings: &BTreeMap<String, Value>) -> BTreeMap<String, f64> {
    let rows = settings.get(POLICY_SECONDS_KEY).and_then(Value::as_array).into_iter().flatten();
    rows.filter_map(|row| {
        let (event, secs) = row.as_str()?.split_once('=')?;
        let secs = secs.trim().parse::<f64>().ok().filter(|s| s.is_finite() && *s > 0.0)?;
        (!event.is_empty()).then(|| (event.to_string(), secs))
    })
    .collect()
}
/// The hook calls the duty admits at once (the shipped Fleet catalog, default 32): past it a call is shed, counted.
pub const MAX_INFLIGHT_KEY: &str = "hooks.max_inflight";

/// `hooks.max_inflight` as `settings` say, else its catalog default.
fn max_inflight(settings: &BTreeMap<String, Value>) -> usize {
    let catalog = || crate::facts::catalog_default(MAX_INFLIGHT_KEY).and_then(Value::as_u64);
    let n = settings.get(MAX_INFLIGHT_KEY).and_then(Value::as_u64).filter(|n| *n >= 1).or_else(catalog);
    n.and_then(|n| usize::try_from(n).ok()).expect("the hooks' catalog carries hooks.max_inflight")
}
pub const POLICY_WORKERS_KEY: &str = "fleetd.hook_policy_workers";
pub const QUEUE_KEY: &str = "fleetd.hook_policy_queue";

fn hook_workers(settings: &BTreeMap<String, Value>) -> usize {
    let n = settings
        .get(POLICY_WORKERS_KEY)
        .and_then(Value::as_u64)
        .filter(|n| *n >= 1)
        .or_else(|| crate::facts::catalog_default(POLICY_WORKERS_KEY).and_then(Value::as_u64).filter(|n| *n >= 1));
    n.and_then(|n| usize::try_from(n).ok()).expect("the hooks' catalog carries fleetd.hook_policy_workers")
}
fn hook_queue(settings: &BTreeMap<String, Value>) -> usize {
    let n = settings
        .get(QUEUE_KEY)
        .and_then(Value::as_u64)
        .or_else(|| crate::facts::catalog_default(QUEUE_KEY).and_then(Value::as_u64));
    n.and_then(|n| usize::try_from(n).ok()).unwrap_or(0)
}

fn default_hook_workers() -> usize {
    hook_workers(&BTreeMap::new())
}

fn default_hook_queue() -> usize {
    hook_queue(&BTreeMap::new())
}
/// Default bounded `call_id` dedup ring capacity for `hook.after`.
pub const DEFAULT_AFTER_SEEN_CAP: usize = 4096;
/// Default bound on answers staged and not yet settled: one the front never wrote (past its deadline) is never settled,
/// so past this the oldest is dropped, counted.
pub const DEFAULT_SETTLE_HELD_CAP: usize = 4096;

fn default_settle_held_cap() -> usize {
    DEFAULT_SETTLE_HELD_CAP
}

fn default_fold_wait() -> Duration {
    crate::powercompact::FOLD_WAIT
}

const AFTERFX_DRAIN_INTERVAL: Duration = Duration::from_secs(2);

/// Per-root drain throttle, compaction watermark, and retry backoff state for `after-effects.jsonl`.
#[derive(Default)]
struct AfterfxWatermark {
    last_drain: Option<Instant>,
    compact: crate::settle::afterfx::CompactWatermark,
    compact_index: crate::settle::afterfx::CompactIndex,
    retry_backoff: Option<Duration>,
    next_retry_at: Option<Instant>,
    tracked_bytes: u64,
    tracked_bytes_init: bool,
    tracked_mtime: Option<SystemTime>,
}

enum AfterOutcome {
    /// Every writer ran (or nothing was asked); the key is done.
    Settled,
    /// Some effects were given up as conflicts; the writers still ran, the key conflicts for good.
    Conflict(String),
    /// A writer's apply failed (transient): the key retries under `fleetd.after_native_attempts`.
    Failed(String),
}

/// Configuration for [`HooksDuty`]. Every limit and deadline is explicit and configurable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HooksDutyConfig {
    pub default_deadline_s: f64,
    /// Each event's body budget in seconds (`fleetd.hook_policy_seconds`).
    pub event_deadlines_s: BTreeMap<String, f64>,
    /// `fleetd.hook_answer_margin_ms`: how far under the caller's patience ([`PATIENCE_ENV`]) the body is held.
    #[serde(default = "default_answer_margin_ms")]
    pub answer_margin_ms: u64,
    pub served_events: BTreeSet<String>,
    pub max_inflight: usize,
    #[serde(default = "default_hook_workers")]
    pub hook_workers: usize,
    #[serde(default = "default_hook_queue")]
    pub hook_queue: usize,
    pub after_seen_cap: usize,
    #[serde(default = "default_settle_held_cap")]
    pub settle_held_cap: usize,
    /// How long `settle_score` polls for a fold's own `compact_boundary` after answering `SessionStart(compact)`
    /// (defaults to [`crate::powercompact::FOLD_WAIT`]).
    #[serde(default = "default_fold_wait")]
    pub fold_wait: Duration,
    pub relevance_scorer_enabled: bool,
    pub adapter: AdapterConfig,
}

impl Default for HooksDutyConfig {
    fn default() -> Self {
        let served_events = Event::ALL
            .iter()
            .map(|e| e.as_str().to_string())
            .collect();
        Self {
            default_deadline_s: DEFAULT_EVENT_DEADLINE_SECS,
            event_deadlines_s: BTreeMap::new(),
            answer_margin_ms: DEFAULT_ANSWER_MARGIN_MS,
            served_events,
            max_inflight: max_inflight(&BTreeMap::new()),
            hook_workers: hook_workers(&BTreeMap::new()),
            hook_queue: hook_queue(&BTreeMap::new()),
            after_seen_cap: DEFAULT_AFTER_SEEN_CAP,
            settle_held_cap: DEFAULT_SETTLE_HELD_CAP,
            fold_wait: crate::powercompact::FOLD_WAIT,
            relevance_scorer_enabled: true,
            adapter: AdapterConfig::default(),
        }
    }
}

impl HooksDutyConfig {
    /// The defaults, with what the fleet's settings say of them: `hooks.max_inflight`, `fleetd.hook_policy_workers`,
    /// `fleetd.hook_policy_queue`, `fleetd.hook_policy_seconds` and `fleetd.hook_answer_margin_ms`.
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        Self {
            max_inflight: max_inflight(settings),
            hook_workers: hook_workers(settings),
            hook_queue: hook_queue(settings),
            event_deadlines_s: policy_seconds(settings),
            answer_margin_ms: settings.get(ANSWER_MARGIN_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_ANSWER_MARGIN_MS),
            ..Self::default()
        }
    }

    pub fn budget_for(&self, event: Event, caller_env: Option<&Map<String, Value>>) -> Duration {
        let policy = self.deadline_for(event);
        let patience = caller_env
            .and_then(|env| env.get(PATIENCE_ENV))
            .and_then(Value::as_str)
            .and_then(|ms| ms.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0);
        match patience {
            Some(ms) => policy.min(Duration::from_millis(ms.saturating_sub(self.answer_margin_ms))),
            None => policy,
        }
    }

    /// Resolve the deadline budget for `event`, falling back to `default_deadline_s`.
    pub fn deadline_for(&self, event: Event) -> Duration {
        const MAX_EVENT_DEADLINE_SECS: f64 = 3_153_600_000.0;
        let secs = self
            .event_deadlines_s
            .get(event.as_str())
            .copied()
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or_else(|| {
                if self.default_deadline_s.is_finite() && self.default_deadline_s > 0.0 {
                    self.default_deadline_s
                } else {
                    DEFAULT_EVENT_DEADLINE_SECS
                }
            })
            .min(MAX_EVENT_DEADLINE_SECS);
        Duration::try_from_secs_f64(secs)
            .unwrap_or_else(|_| Duration::from_secs_f64(DEFAULT_EVENT_DEADLINE_SECS)) // duration-secs-f64-allow: compile-time constant DEFAULT_EVENT_DEADLINE_SECS
    }
}

#[derive(Default)]
struct EventStats {
    calls: u64,
    wall_ms: f64,
    cpu_ms: f64,
    tokens: u64,
    read_bytes: u64,
    over_budget: u64,
    /// Answers whose notes ran past what the harness hands the model (`hooks.answer_max_chars`, crate::answer_limit).
    over_limit: u64,
}

pub const TOKEN_BUDGET_KEY: &str = "fleetd.hook_token_budget";
pub const TOKEN_CHARS_KEY: &str = "fleetd.hook_token_chars_per_token";

pub const CLIENT_MAX_BIRTHS_KEY: &str = "hooks.client_max_births_per_call";
/// Default shipped bound for [`CLIENT_MAX_BIRTHS_KEY`] (matches `shipped_fleet.json`).
pub const DEFAULT_CLIENT_MAX_BIRTHS: u64 = 4;

fn client_max_births_per_call(settings: &BTreeMap<String, Value>) -> u64 {
    settings.get(CLIENT_MAX_BIRTHS_KEY).and_then(Value::as_u64).filter(|&n| n >= 1).unwrap_or(DEFAULT_CLIENT_MAX_BIRTHS)
}

#[derive(Clone, Debug, Serialize)]
struct ClientBirthReading {
    pid: u32,
    processes: u64,
    threads: u64,
    total: u64,
    bound: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Default)]
struct ClientBirthStats {
    measured: u64,
    over_bound: u64,
    max_births: u64,
    last: Option<ClientBirthReading>,
}

impl ClientBirthReading {
    /// Read the client's tree from `proc_root`: a /proc walk, so it runs with no lock held (the stats lock is every hook
    /// call's; I/O under it made each concurrent call wait for this one's walk).
    fn read(proc_root: &Path, pid: u32, bound: u64) -> Self {
        match process_tree_births_in(proc_root, pid) {
            Some(tree) => {
                let total = tree.total();
                let ok = total <= bound;
                let error = (!ok).then(|| format!("hook client pid {pid} birthed {total} tasks (processes={} threads={}), over {CLIENT_MAX_BIRTHS_KEY}={bound}", tree.processes, tree.threads));
                ClientBirthReading { pid, processes: tree.processes, threads: tree.threads, total, bound, ok, error }
            }
            None => {
                let error = Some(format!("hook client pid {pid} births unreadable from /proc ({CLIENT_MAX_BIRTHS_KEY}={bound})"));
                ClientBirthReading { pid, processes: 0, threads: 0, total: 0, bound, ok: false, error }
            }
        }
    }
}

impl ClientBirthStats {
    /// Count one reading already taken ([`ClientBirthReading::read`]): memory only, as everything under the stats lock is.
    fn note(&mut self, reading: ClientBirthReading) {
        self.measured += 1;
        self.max_births = self.max_births.max(reading.total);
        if !reading.ok {
            self.over_bound += 1;
        }
        self.last = Some(reading);
    }

    fn snapshot(&self, bound: u64) -> Value {
        let mut v = json!({"bound": bound, "measured": self.measured, "over_bound": self.over_bound, "max_births": self.max_births});
        if let (Some(last), Some(obj)) = (&self.last, v.as_object_mut()) {
            obj.insert("last".into(), json!(last));
        }
        v
    }
}

fn estimate_tokens(text: &str, chars_per_token: i64) -> u64 {
    let per = if chars_per_token > 0 { chars_per_token as u64 } else { 4 };
    (text.chars().count() as u64).div_ceil(per)
}

fn answer_tokens(stdout: &str, stderr: &str, chars_per_token: i64) -> u64 {
    estimate_tokens(stdout, chars_per_token) + estimate_tokens(stderr, chars_per_token)
}

pub(crate) fn token_budget(rows: Option<&Value>, event: &str) -> Option<i64> {
    rows.and_then(Value::as_array)?
        .iter()
        .filter_map(|row| {
            let text = match row {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let (name, rest) = text.split_once('=')?;
            (!name.is_empty() && name == event).then(|| rest.trim().parse::<i64>().ok()).flatten()
        })
        .next_back()
}

#[derive(Default)]
struct RungStats {
    calls: u64,
    wall_ms: f64,
    max_ms: f64,
    read_bytes: u64,
    max_read_bytes: u64,
}

impl RungStats {
    fn add(&mut self, wall_ms: f64, read_bytes: u64) {
        self.calls += 1;
        self.wall_ms += wall_ms;
        if wall_ms > self.max_ms {
            self.max_ms = wall_ms;
        }
        self.read_bytes += read_bytes;
        if read_bytes > self.max_read_bytes {
            self.max_read_bytes = read_bytes;
        }
    }
}

#[derive(Default)]
struct StatsInner {
    served: u64,
    denied: u64,
    unavailable: u64,
    deadline: u64,
    failed: u64,
    inflight_full: u64,
    queue_full: u64,
    after_only: u64,
    after_only_duplicate: u64,
    after_only_failed: u64,
    after_only_invalid: u64,
    /// Answers settled once written, dropped because the write failed, and dropped unsettled past the bound.
    settled: u64,
    settle_dropped: u64,
    settle_evicted: u64,
    /// Written answers of a call already settled (a redial of one attempt, both written): settled once.
    settle_repeat: u64,
    after_failed: u64,
    /// Slow-lane pieces discarded because the slow queue was saturated (`after_busy`).
    after_busy: u64,
    over_token_budget: u64,
    devin_claude_copy: u64,
    /// Spells of unplaced Devin calls that outlasted `hooks.devin_unplaced_max_s` (`HooksDuty::devin_spell_over`).
    devin_unplaced: u64,
    adapter_here: BTreeMap<String, u64>,
    adapter_adapted: BTreeMap<String, u64>,
    adapter_context_dropped: BTreeMap<String, u64>,
    /// Calls of a tool the CLI has and its adapter has never heard of, by `<cli>:<tool>`.
    adapter_unknown_tool: BTreeMap<String, u64>,
    /// Calls whose program cannot say whether a helper or the main session made them, by program ([`crate::helper`]).
    helper_untold: BTreeMap<&'static str, u64>,
    not_moved: BTreeMap<String, u64>,
    /// Each rule's deferrals (`not_moved:`), refused or skipped, by rule id ([`crate::deferral`]).
    not_moved_rules: BTreeMap<String, u64>,
    events: BTreeMap<String, EventStats>,
    rungs: BTreeMap<String, RungStats>,
    client_births: ClientBirthStats,
    recent: VecDeque<(f64, f64, f64)>,
}

pub const RECENT_WALLS: usize = 512;

impl StatsInner {
    fn note_event(&mut self, event: Event, wall_ms: f64, cpu_ms: f64, tokens: u64, budget: Option<i64>, read_bytes: u64) {
        let entry = self.events.entry(event.as_str().to_string()).or_default();
        entry.calls += 1;
        entry.wall_ms += wall_ms;
        entry.cpu_ms += cpu_ms;
        entry.tokens += tokens;
        entry.read_bytes += read_bytes;
        if budget.is_some_and(|budget| i128::from(tokens) > i128::from(budget)) {
            entry.over_budget += 1;
            self.over_token_budget += 1;
        }
    }

    fn note_wall(&mut self, age_s: f64, wall_ms: f64, cpu_ms: f64) {
        if self.recent.len() >= RECENT_WALLS {
            self.recent.pop_front();
        }
        self.recent.push_back((age_s, wall_ms, cpu_ms));
    }

    fn note_rungs(&mut self, timings: &[RungTiming]) {
        for t in timings {
            // A known rung is found by reference: no allocation per rung per call under the lock.
            match self.rungs.get_mut(&t.id) {
                Some(entry) => entry.add(t.wall_ms, t.read_bytes),
                None => self.rungs.entry(t.id.clone()).or_default().add(t.wall_ms, t.read_bytes),
            }
        }
    }

    fn note_not_moved(&mut self, detail: &str) {
        let reason = detail
            .split_once(NOT_MOVED_PREFIX)
            .map(|(_, rest)| rest.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        *self.not_moved.entry(reason.to_string()).or_insert(0) += 1;
    }

    /// One rule's deferral of an answered call: counted by its cause, as a whole-call one is, and by the rule.
    fn note_deferral(&mut self, deferral: &crate::deferral::Deferral) {
        *self.not_moved.entry(deferral.cause.clone()).or_insert(0) += 1;
        *self.not_moved_rules.entry(deferral.rule.clone()).or_insert(0) += 1;
    }

    fn snapshot(&self, inflight: usize, apart: &ApartStats, started: Option<f64>, client_births_bound: u64) -> Value {
        let events: Map<String, Value> = self
            .events
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    json!({
                        "calls": v.calls,
                        "wall_ms": round4(v.wall_ms),
                        "cpu_ms": round4(v.cpu_ms),
                        "tokens": v.tokens,
                        "read_bytes": v.read_bytes,
                        "over_budget": v.over_budget,
                        "over_limit": v.over_limit,
                    }),
                )
            })
            .collect();
        let rungs: Map<String, Value> = self
            .rungs
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    json!({
                        "calls": v.calls,
                        "wall_ms": round4(v.wall_ms),
                        "max_ms": round4(v.max_ms),
                        "read_bytes": v.read_bytes,
                        "max_read_bytes": v.max_read_bytes,
                    }),
                )
            })
            .collect();
        json!({
            "served": self.served,
            "denied": self.denied,
            "unavailable": self.unavailable,
            "deadline": self.deadline,
            "failed": self.failed,
            "inflight": inflight,
            "inflight_full": self.inflight_full,
            "queue_full": self.queue_full,
            "abandoned": apart.abandoned_total,
            "abandoned_running": apart.abandoned_running,
            "abandoned_rejected": apart.rejected_total,
            "apart_threads_made": apart.threads_made,
            "apart_settling": apart.settling,
            "apart_reclaimed": apart.reclaimed_total,
            // A chain's wait for a rule lane (hooks.rulehost.pool_size): in its event's wall, in no rung's.
            "lane_wait": {
                "asks": apart.lane_asks,
                "waited": apart.lane_waited,
                "total_ms": round4(apart.lane_wait_us as f64 / 1000.0),
                "max_ms": round4(apart.lane_wait_max_us as f64 / 1000.0),
            },
            "after_only": self.after_only,
            "after_only_duplicate": self.after_only_duplicate,
            "after_only_failed": self.after_only_failed,
            "after_only_invalid": self.after_only_invalid,
            "settled": self.settled,
            "settle_dropped": self.settle_dropped,
            "settle_evicted": self.settle_evicted,
            "settle_repeat": self.settle_repeat,
            "after_failed": self.after_failed,
            "after_busy": self.after_busy,
            "over_token_budget": self.over_token_budget,
            "devin_claude_copy": self.devin_claude_copy,
            "devin_unplaced": self.devin_unplaced,
            "adapter_here": self.adapter_here,
            "adapter_adapted": self.adapter_adapted,
            "adapter_context_dropped": self.adapter_context_dropped,
            "adapter_unknown_tool": self.adapter_unknown_tool,
            "helper_untold": self.helper_untold,
            "not_moved": self.not_moved,
            "not_moved_rules": self.not_moved_rules,
            "events": Value::Object(events),
            "rungs": Value::Object(rungs),
            "client_births": self.client_births.snapshot(client_births_bound),
            "pid": std::process::id(),
            "at": UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0),
            "started": started,
        })
    }
}

struct InflightGuard<'a>(&'a AtomicUsize);

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn interpreter() -> Value {
    let executable = fleetd_infra::proc::own_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    json!({"version": "rust", "free_threaded": false, "gil": false, "threads_inherit_context": false, "ok": true,
           "executable": executable, "line": format!("rust fleetd-hooks {}", env!("CARGO_PKG_VERSION"))})
}

/// One staged answer: its settle token, the settlement, the seat/refusal its live delivery notes, and
/// the after-work journal key its `pending` row was marked under (`Some` only while `afterfx_staged`
/// holds the answer — the drain leaves those keys alone until `settled` says delivered or not).
type StagedEntry = (String, Settlement, Option<String>, Option<String>, Option<String>, Option<crate::settle::prompt::HintReservation>);

/// One after-work key's apply slot (`afterfx_inflight`'s value): a second settle of the same key waits on `finished`/`cv` rather than running beside the holder.
#[derive(Default)]
struct AfterfxApply {
    finished: Mutex<bool>,
    cv: Condvar,
}

/// What [`HooksDuty::claim_afterfx`] answered: the slot this caller now holds (its guard's drop
/// signals waiters and frees the key), or that another apply held it and has finished — the caller
/// re-reads the once-gates before claiming again.
enum AfterfxClaim<'a> {
    Held(AfterfxHeld<'a>),
    Waited,
}

/// A held after-work slot: dropping it marks the apply finished — waking same-key waiters — and
/// frees the key for the next claim. Drop runs even on a panic inside the apply, so a waiter never
/// sleeps on a dead holder.
struct AfterfxHeld<'a> {
    duty: &'a HooksDuty,
    key: String,
    apply: Arc<AfterfxApply>,
}

impl Drop for AfterfxHeld<'_> {
    fn drop(&mut self) {
        *self.apply.finished.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.apply.cv.notify_all();
        self.duty
            .afterfx_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

/// Bounded FIFO-evicting key set with O(1) lookup, insert, and eviction.
/// Keeps `HooksDuty::after_seen` and `HooksDuty::after_done` lock holds O(1) on every post-answer
/// `settled()` call instead of scanning `after_seen_cap` (4096) heap strings linearly under a
/// global mutex while `handle_policy()` continues admitting new connections.
#[derive(Default)]
struct RingSet {
    order: VecDeque<Arc<str>>,
    index: HashSet<Arc<str>>,
}

impl RingSet {
    fn contains(&self, key: &str) -> bool {
        self.index.contains(key)
    }

    fn insert(&mut self, key: &str, cap: usize) -> bool {
        if self.index.contains(key) {
            return false;
        }
        let arc: Arc<str> = Arc::from(key);
        self.index.insert(Arc::clone(&arc));
        self.order.push_back(arc);
        let cap = cap.max(1);
        while self.order.len() > cap {
            if let Some(old) = self.order.pop_front() {
                self.index.remove(&old);
            }
        }
        true
    }

    fn len(&self) -> usize {
        self.order.len()
    }

    fn heap_bytes(&self) -> u64 {
        let slots = self
            .order
            .capacity()
            .saturating_add(self.index.capacity())
            .saturating_mul(std::mem::size_of::<Arc<str>>());
        let strings: usize = self
            .order
            .iter()
            .map(|s| s.len().saturating_add(2 * std::mem::size_of::<usize>()))
            .sum();
        slots.saturating_add(strings) as u64
    }
}

/// Duty 6 production server seam plugged into `fleetd-front`.
pub struct HooksDuty {
    host: ProductionRuleHost,
    adapters: AdapterRuntime,
    config: HooksDutyConfig,
    inject_config: InjectConfig,
    stats: Mutex<StatsInner>,
    after_seen: Mutex<RingSet>,
    /// Answers staged until the front has tried to write them (`Duty::settled`), oldest first, under their tokens.
    staged: Mutex<VecDeque<StagedEntry>>,
    inflight: AtomicUsize,
    /// The front's state root, where the client keeps its NO ANSWER rows (`fleet hooks unanswered`); the global dir
    /// until the composition names it.
    state_root: Option<std::path::PathBuf>,
    holds: Option<crate::holds::Publisher>,
    mcp_use: Option<Mutex<fleetd_seats::mcpuse::Usage>>,
    /// Who learns each seat's served events (duty 10's memo writer), bound by the front's composition.
    observer: Option<Observer>,
    started: Instant,
    tail: Mutex<crate::tailmeter::FrontTail>,
    /// Who learns every served hook event (duty 10's refusal-kick door), bound by the front's composition.
    event_observer: Option<EventObserver>,
    /// Resident rulehost publisher, sealed at front close and drained under the stop budget.
    snapshot_clock: crate::facts::capacity_hubcost::SnapshotClock,
    /// Where a hook client's births are read: `/proc` (a test points it at a tree whose reads it controls).
    proc_root: std::path::PathBuf,
    after_pool: AfterPool,
    friction_tick_report: Mutex<Vec<String>>,
    /// The Stop's slice-calibration producer (duty 14's writer), bound by the front's composition.
    slice_turn: Option<SliceTurn>,
    /// The aftlog's different-family judge (crate::aftlog), bound by the front's composition; none: no reading is made.
    aftlog_judge: Option<crate::aftlog::AftlogJudge>,
    /// Optional structured v2 step-in judge (crate::secondtime) for `seat:`/`router:` alignment routes through the seat proxy.
    alignment_judge: Option<crate::secondtime::AlignmentJudge>,
    /// Sessions whose aftlog reading is on the slow lane now: one reading per session at a time.
    aftlog_flight: Arc<Mutex<BTreeSet<String>>>,
    /// Devin sessions with a call no agent was found for since the main agent's last placed one: when that spell began, and
    /// whether its end was said.
    devin_spells: Mutex<BTreeMap<String, (Instant, bool)>>,
    friction_wake: Option<FrictionWake>,
    /// Duty 8's shared Follow fold, never a second reader over its ledger.
    friction_tasks: Option<Arc<fleetd_tasks::Tasks>>,
    /// Native task-verb and room-post seams for `fleet friction autopilot`, bound by the front composition.
    friction_seams: Option<crate::friction::FrictionSeams>,
    after_done: Mutex<RingSet>,
    /// Serializes journal drains against each other. Live settles never take it: a live settle and a drain exclude
    /// each other per key through `afterfx_inflight`, so one slow after-work never queues every other call's
    /// settlement behind it (each call holds its admission slot until its settlement ends: a global lock here
    /// filled fleetd.max_connections under steady hook load, gap_front_memory_holds_flat_rss_anon_floor_under_steady_hook_load).
    afterfx_apply: Mutex<()>,
    /// Keys whose after-work runs right now (a live settle or a drain): one key never applies twice at once.
    afterfx_inflight: Mutex<BTreeMap<String, Arc<AfterfxApply>>>,
    /// After-work keys this process has staged an answer for but not yet settled (`Duty::settled` has not said delivered or not), counted per key.
    afterfx_staged: Mutex<BTreeMap<String, usize>>,
    /// Journaled `fail` rows this process left open for a retry. A live settle's throttled drain scans the journal
    /// only while one is owed: a scan per interval under steady hook load re-read the whole growing journal and
    /// lifted the front's RssAnon floor 35 MiB in 12000 calls (gap_front_memory_holds_flat_rss_anon_floor_under_steady_hook_load).
    /// A dead process's rows are the open drain's (`at_state_root`), never a live settle's.
    afterfx_retry_owed: AtomicUsize,
    /// Live journal appends (a staged settlement, a live settle's terminal mark) share it; a compaction, which rewrites
    /// the file, takes it alone, so no append lands between its read and its replace. Appends never wait on each other.
    afterfx_journal: std::sync::RwLock<()>,
    /// Brief lock serializing ONLY the page-cache `O_APPEND` write + `CompactIndex::note_append`
    /// update (never JSON serialization or fsync) so `(dev, ino, disk_len, tail_probe)` stays
    /// strictly ordered with `after-effects.jsonl` on disk.
    afterfx_write_mu: Mutex<()>,
    afterfx_last: Mutex<BTreeMap<PathBuf, AfterfxWatermark>>,
    /// Cached attempt counts for currently open failing keys, seeded by `drain_after_work` (or
    /// first live failure) so `settle_delivered` does not re-scan the entire journal per failure.
    afterfx_open_attempts: Mutex<Option<HashMap<String, u64>>>,
    /// In-flight self-append counter so `maybe_drain_afterfx` detects external journal appends
    /// without false positives from concurrent live hook appends.
    afterfx_pending_appends: AtomicUsize,
    /// Number of full `afterfx::scan` passes performed by `drain_after_work`.
    afterfx_scans: AtomicU64,
    /// Number of `afterfx::compact_with_stats` passes that rewrote `after-effects.jsonl`.
    afterfx_compacts: AtomicU64,
    /// Coalesced fsync coordinator for `after-effects.jsonl` appends (moves `sync_all` off the hook reply path).
    afterfx_syncer: Arc<crate::settle::afterfx::Syncer>,
    /// Bounded slow-lane observer for delivered contextual (JIT/reflex) notes (`relevance.observe_fires`).
    fire_observer: Arc<crate::fireobserve::FireObserver>,
}

impl HooksDuty {
    /// The front's state root (the client's `hooks-unanswered.jsonl` beside its socket), which `fleet hooks` reads.
    pub fn at_state_root(mut self, state_root: &Path) -> Self {
        self.state_root = Some(state_root.to_path_buf());
        // The chain reads the same root for the fold fallback's answer-path publish (crate::powercompact::fallback).
        let _ = self.host.config().fallback_root.set(state_root.to_path_buf());
        // The always-hold denials the client applies on a NO ANSWER, published at the start (crate::holds).
        let holds = crate::holds::Publisher::at(state_root);
        let cfg = self.host.config();
        holds.refresh(true, &cfg.settings);
        self.holds = Some(holds);
        let (root, global, settings) = (state_root.to_path_buf(), cfg.global_dir.clone(), cfg.settings.clone());
        let _ = std::thread::Builder::new()
            .name("hook-carry-seed".into())
            .spawn(move || fleetd_infra::dutyio::fold("hook-carry-seed", || crate::powercompact::fallback::seed(&root, &global, &settings)));
        self.drain_after_work();
        self
    }

    pub fn with_mcp_use(mut self, usage: fleetd_seats::mcpuse::Usage) -> Self {
        self.mcp_use = Some(Mutex::new(usage));
        self
    }

    pub fn with_observer(mut self, observer: Observer) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Hand every served hook event to `observer` (non-blocking; e.g. duty 10's autoswitch refusal kick).
    pub fn with_event_observer(mut self, observer: EventObserver) -> Self {
        self.event_observer = Some(observer);
        self
    }

    pub fn with_slice_turn(mut self, slice_turn: SliceTurn) -> Self {
        self.slice_turn = Some(slice_turn);
        self
    }

    /// Hand each due Stop's aftlog reading to `judge`, a model of another family than the seat (crate::aftlog).
    pub fn with_aftlog_judge(mut self, judge: crate::aftlog::AftlogJudge) -> Self {
        self.aftlog_judge = Some(judge);
        self
    }

    /// Hand each due Stop's structured v2 alignment reading (`repeat.alignment_model`) on `seat:`/`router:` routes to
    /// `judge`, preserving separate `system`/`user`, `temperature: 0`, `max_tokens: 80`, thinking-off knobs, and usage.
    pub fn with_alignment_judge(mut self, judge: crate::secondtime::AlignmentJudge) -> Self {
        self.alignment_judge = Some(judge);
        self
    }

    /// The aftlog after a Stop that ended a main thread's turn (crate::aftlog): count it, and on every
    /// `inject.aftlog_every_turns`-th put one reading on the slow after-work lane, off every answer's path. The line it
    /// leaves is delivered by the session's next prompt (chains.rs, the whisper lane).
    fn aftlog_stop(&self, s: &Settlement, seat: Option<&str>) {
        let Some(judge) = self.aftlog_judge.clone() else { return };
        if s.event != Event::Stop
            || crate::settle::stop_blocks(&s.action, s.exit)
            || s.payload.get("agent_id").is_some_and(crate::facts::truthy)
        {
            return;
        }
        let text = |k: &str| s.payload.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
        let (Some(session), Some(transcript)) = (text("session_id"), text("transcript_path")) else { return };
        let config = self.host.config();
        // Live settings, so the rollback (`inject.aftlog_every_turns` 0) takes hold at the next Stop.
        let settings = self.host.live_settings();
        let knobs = crate::aftlog::Knobs::from_settings(&settings);
        // Injection off, or no reader opted in: no reading, so no owner word reaches any model.
        if !crate::aftlog::active(&settings) {
            return;
        }
        if !crate::aftlog::count_stop(&config.global_dir, &session, knobs.every) {
            return;
        }
        if !self.aftlog_flight.lock().unwrap_or_else(|e| e.into_inner()).insert(session.clone()) {
            return;
        }
        let global_dir = config.global_dir.clone();
        let now = UtcTimestamp::now().map_or(s.at, UtcTimestamp::as_unix_f64);
        let seat = seat.map(str::to_string);
        // A seat only a local model may read: every hosted route is skipped by name, whatever the route list says.
        let judge = crate::localread::LocalRead::read(&settings, config.front_state_root()).judge(seat.as_deref(), judge);
        let asks = crate::aftlog::open_asks(&global_dir, &settings, now, seat.as_deref(), Some(&session));
        let flight = Arc::clone(&self.aftlog_flight);
        let job_session = session.clone();
        // What a reading asks before it names a slip: the seat's own checkout for main, and the chat store for melds.
        let cwd = text("cwd").map(std::path::PathBuf::from).filter(|p| p.is_dir());
        let chat_dir = config.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf());
        let tasks = self.friction_tasks.clone();
        let submitted = self.after_pool.try_submit(AfterLane::Slow, move || {
            let at = crate::settle::prompt::now_iso();
            let ask = crate::aftlog::Ask {
                global_dir: &global_dir,
                session: &job_session,
                seat: seat.as_deref(),
                cwd: cwd.as_deref(),
                chat_dir: chat_dir.as_deref(),
                tasks: tasks.as_deref(),
                transcript: Path::new(&transcript),
                asks: &asks,
                knobs: &knobs,
                at: &at,
            };
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::aftlog::produce(&ask, &*judge)));
            if ran.is_err() {
                crate::settle::saiddone::swallow(&global_dir, "aftlog.produce", "panic", "the aftlog reading panicked");
            }
            flight.lock().unwrap_or_else(|e| e.into_inner()).remove(&job_session);
        });
        if submitted.is_err() {
            self.aftlog_flight.lock().unwrap_or_else(|e| e.into_inner()).remove(&session);
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_busy += 1;
        }
    }

    /// The second-time reader after a Stop (crate::secondtime): when the owner's record holds words no model has read, one
    /// pass goes to the slow after-work lane, on the aftlog's own judge. One pass at a time, whichever seat's Stop it was.
    fn second_time_stop(&self, s: &Settlement) {
        /// The flight set's key for this pass: a NUL is in no session id.
        const FLIGHT: &str = "\0second-time";
        let (Some(judge), Some(tasks)) = (self.aftlog_judge.clone(), self.friction_tasks.clone()) else { return };
        if s.event != Event::Stop {
            return;
        }
        let global_dir = self.host.config().global_dir.clone();
        let settings = self.host.live_settings();
        let now = UtcTimestamp::now().map_or(s.at, UtcTimestamp::as_unix_f64);
        let raw = settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str);
        let record = fleetd_infra::ownerwords::record_path(&global_dir, raw, None);
        if !crate::secondtime::active(&settings) || !crate::secondtime::due(&global_dir, &record, now) {
            return;
        }
        if !self.aftlog_flight.lock().unwrap_or_else(|e| e.into_inner()).insert(FLIGHT.to_owned()) {
            return;
        }
        let rules: Vec<String> = self.host.config().descriptors.iter().map(|d| d.id.clone()).collect();
        let local = crate::localread::LocalRead::read(&settings, self.host.config().front_state_root());
        let alignment_judge = self.alignment_judge.clone();
        let flight = Arc::clone(&self.aftlog_flight);
        let submitted = self.after_pool.try_submit(AfterLane::Slow, move || {
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::secondtime::Reader {
                global_dir: &global_dir, record: &record, now, settings: &settings, rules: &rules, judge: &*judge, local: &local, rows: &*tasks,
            }.pass_with_alignment(alignment_judge.as_deref())));
            match ran {
                Ok(Ok(_)) => {}
                Ok(Err(why)) => crate::settle::saiddone::swallow(&global_dir, "secondtime.pass", "unread", &why),
                Err(_) => crate::settle::saiddone::swallow(&global_dir, "secondtime.pass", "panic", "the second-time pass panicked"),
            }
            flight.lock().unwrap_or_else(|e| e.into_inner()).remove(FLIGHT);
        });
        if submitted.is_err() {
            self.aftlog_flight.lock().unwrap_or_else(|e| e.into_inner()).remove(FLIGHT);
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_busy += 1;
        }
    }

    pub fn with_friction_tasks(mut self, tasks: Arc<fleetd_tasks::Tasks>) -> Self {
        let _ = self.host.config().tasks.set(Arc::clone(&tasks));
        self.friction_tasks = Some(tasks);
        self
    }

    /// Bind the native task-verb and room-post seams for `fleet friction autopilot`.
    pub fn with_friction_seams(mut self, seams: crate::friction::FrictionSeams) -> Self {
        self.friction_seams = Some(seams);
        self
    }

    pub fn with_friction_wake(mut self, friction_wake: FrictionWake) -> Self {
        self.friction_wake = Some(friction_wake);
        self
    }

    /// Catch the durable friction log up after a refusal. Fail open: the refusal is already recorded,
    /// so a fault here becomes one breadcrumb and never changes what the caller was told.
    fn friction_wake(&self) {
        let Some(wake) = self.friction_wake.as_ref() else { return };
        let config = self.host.config();
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let _ = wake(&config.global_dir, &config.settings, now);
    }

    fn slice_turn(&self, s: &Settlement) {
        let config = self.host.config();
        run_slice_turn(self.slice_turn.as_ref(), &config.global_dir, &config.settings, s);
    }

    /// The seat a served call speaks for: the seat its key proves, else its session's roster binding, the environment's
    /// declaration, or its session record (facts::seat::seat_of).
    fn resolve_seat(&self, call: &DutyCall<'_>, payload: &Object, seat: Option<&str>) -> Option<String> {
        let cfg = self.host.config();
        let environ = call.request.get("env").and_then(Value::as_object)
            .map(|env| env.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect())
            .unwrap_or_else(|| cfg.environ.clone());
        let chat_dir = environ.get("FLEET_CHAT_DIR").filter(|s| !s.is_empty()).map(std::path::PathBuf::from)
            .or_else(|| cfg.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()))
            .unwrap_or_else(|| fleetd_chat::store::resolve_store_paths(&cfg.global_dir, None).0);
        let session = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        crate::facts::seat::seat_of(seat, &environ, session, &cfg.state_root, &chat_dir, &cfg.global_dir, cfg.front_state_root())
    }

    /// The name a Claude call's main session is owed ([`main_session_title`]): the one a start gives its seat, when the title
    /// it reads now is fleet's carry text or a former name of the seat (duty 2's rule, with its `seats.session_rename`). The
    /// seat is resolved, and its record read, only for such a title; the rename lineage is one stat per call.
    fn owed_title(&self, call: &DutyCall<'_>, event: Event, payload: &Object, proved: Option<&str>) -> Option<String> {
        let (title, by_carry) = main_session_title(event, payload)?;
        let global_dir = &self.host.config().global_dir;
        let state_root = self.state_root.as_deref().unwrap_or(global_dir);
        fleetd_seats::duty::owed_session_title(global_dir, state_root, title, by_carry, || self.resolve_seat(call, payload, proved))
            .unwrap_or_else(|why| {
                eprintln!("fleetd-hooks: the session titled {title:?} keeps its title: {why}");
                None
            })
    }

    fn observe(&self, observer: &Observer, call: &DutyCall<'_>, event: Event, payload: &crate::payload::Payload, seat: Option<&str>,
               refused: Option<String>) {
        let Some(seat) = seat.filter(|s| !s.is_empty()).map(str::to_owned) else { return };
        let hook_pid = call.request.get("pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok());
        let mut payload = payload.clone();
        // A headless helper's own children carry their own agent_id, so the start's word alone says whose session it is.
        if let Some(agent) = helper_agent(call.request) {
            payload.insert("_fleet_helper".into(), Value::String(agent.to_owned()));
        }
        observer(Observed { seat, event: event.as_str().to_owned(), payload, hook_pid, refused });
    }

    fn journal_root(&self) -> PathBuf {
        self.host.config().state_root.clone()
    }

    fn journal_on(&self) -> bool {
        crate::settle::afterfx::owns(&self.host.live_settings())
    }

    fn after_done(&self, key: &str) -> bool {
        self.after_done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }

    fn note_after_done(&self, key: &str) {
        let mut done = self.after_done.lock().unwrap_or_else(|e| e.into_inner());
        done.insert(key, self.config.after_seen_cap);
    }

    /// One staged answer's hold on its after-work key ends — `settled` found its entry, or the staging
    /// bound evicted it. While the hold stands the journal's `pending` row is in flight to the front
    /// and a drain leaves it alone; once it lifts the row is the drain's to judge — a delivered settle
    /// claims `afterfx_inflight` itself, an undelivered one marks `drop` before the hold lifts.
    fn unstage_afterfx(&self, key: &str) {
        let mut staged = self.afterfx_staged.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = staged.get_mut(key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                staged.remove(key);
            }
        }
    }

    fn claim_afterfx(&self, key: &str) -> AfterfxClaim<'_> {
        let apply = {
            let mut inflight = self.afterfx_inflight.lock().unwrap_or_else(|e| e.into_inner());
            match inflight.get(key) {
                Some(apply) => apply.clone(),
                None => {
                    let apply = Arc::new(AfterfxApply::default());
                    inflight.insert(key.to_string(), apply.clone());
                    return AfterfxClaim::Held(AfterfxHeld {
                        duty: self,
                        key: key.to_string(),
                        apply,
                    });
                }
            }
        };
        // Another apply holds the key: wait on its finish signal, never run beside it.
        let mut finished = apply.finished.lock().unwrap_or_else(|e| e.into_inner());
        while !*finished {
            finished = apply.cv.wait(finished).unwrap_or_else(|e| e.into_inner());
        }
        AfterfxClaim::Waited
    }

    fn note_afterfx_self_append_row(
        &self,
        root: &Path,
        op: &str,
        key: &str,
        rec: &crate::settle::afterfx::AppendedRow,
    ) {
        let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(wm) = last.get_mut(root) {
            if wm.tracked_bytes_init {
                wm.tracked_bytes = wm.tracked_bytes.saturating_add(rec.bytes);
            }
            wm.compact_index.note_append(op, key, rec);
        }
    }

    fn journal_afterfx(&self, root: &Path, key: &str, token: &str, s: &Settlement) -> bool {
        self.afterfx_pending_appends.fetch_add(1, Ordering::AcqRel);
        let written = crate::settle::afterfx::journal_queued_indexed(
            root,
            key,
            token,
            s,
            &self.afterfx_syncer,
            &self.afterfx_write_mu,
            |rec| self.note_afterfx_self_append_row(root, "pending", key, rec),
        );
        self.afterfx_pending_appends.fetch_sub(1, Ordering::Release);
        written.is_some()
    }

    fn mark_afterfx(&self, root: &Path, key: &str, token: &str, op: &str, why: Option<&str>) -> bool {
        self.afterfx_pending_appends.fetch_add(1, Ordering::AcqRel);
        let written = crate::settle::afterfx::mark_queued_indexed(
            root,
            key,
            token,
            op,
            why,
            &self.afterfx_syncer,
            &self.afterfx_write_mu,
            |rec| self.note_afterfx_self_append_row(root, op, key, rec),
        );
        self.afterfx_pending_appends.fetch_sub(1, Ordering::Release);
        written.is_some()
    }

    fn fail_afterfx(&self, root: &Path, key: &str, token: &str, n: u64, why: &str, s: &Settlement) -> bool {
        self.afterfx_pending_appends.fetch_add(1, Ordering::AcqRel);
        let written = crate::settle::afterfx::fail_queued_indexed(
            root,
            key,
            token,
            n,
            why,
            s,
            &self.afterfx_syncer,
            &self.afterfx_write_mu,
            |rec| self.note_afterfx_self_append_row(root, "fail", key, rec),
        );
        self.afterfx_pending_appends.fetch_sub(1, Ordering::Release);
        written.is_some()
    }

    pub fn drain_after_work(&self) {
        let now_instant = Instant::now();
        let now_epoch = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        self.drain_after_work_at(now_instant, now_epoch);
    }

    fn drain_after_work_at(&self, now_instant: Instant, now_epoch: f64) {
        let root = self.journal_root();
        if !self.journal_on() {
            return;
        }
        let pre_meta = std::fs::metadata(crate::settle::afterfx::path(&root)).ok();
        let scan = crate::settle::afterfx::scan(&root);
        self.afterfx_scans.fetch_add(1, Ordering::Relaxed);
        if scan.open.is_empty() && scan.keys.values().all(|st| st.terminal.is_none()) {
            *self.afterfx_open_attempts.lock().unwrap_or_else(|e| e.into_inner()) = Some(HashMap::new());
            let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
            let wm = last.entry(root).or_default();
            wm.retry_backoff = None;
            wm.next_retry_at = None;
            if let Some(meta) = pre_meta {
                wm.tracked_bytes = wm.tracked_bytes.max(meta.len());
                wm.tracked_bytes_init = true;
                wm.tracked_mtime = meta.modified().ok();
            }
            return;
        }
        for (key, st) in &scan.keys {
            if matches!(st.terminal.as_deref(), Some("done") | Some("conflict")) {
                let _ = self.first_after(key);
            }
        }
        let settings = self.host.live_settings();
        let cap = crate::settle::afterfx::attempts_cap(&settings);
        let _apply = self.afterfx_apply.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(meta) = &pre_meta {
            let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
            let wm = last.entry(root.clone()).or_default();
            wm.tracked_bytes = wm.tracked_bytes.max(meta.len());
            wm.tracked_bytes_init = true;
            wm.tracked_mtime = meta.modified().ok();
        }
        // This scan answers every retry owed so far; a fail it leaves open owes the next.
        self.afterfx_retry_owed.store(0, Ordering::Relaxed);
        let mut open_attempts: HashMap<String, u64> = HashMap::new();
        for key in &scan.open {
            let st = &scan.keys[key];
            let token = st.token.clone().unwrap_or_default();
            if self.after_done(key) {
                // This process completed it but the terminal row never landed (a crash between
                // apply and mark): heal the journal, run nothing.
                let _ = self.mark_afterfx(&root, key, &token, "done", Some("already settled"));
                continue;
            }
            if self
                .afterfx_staged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(key)
            {
                continue;
            }
            if st.attempts >= cap {
                let _ = self.mark_afterfx(&root, key, &token, "conflict", Some("attempts exhausted"));
                continue;
            }
            let Some(wire) = &st.wire else {
                let _ = self.mark_afterfx(&root, key, &token, "conflict", Some("journal row carries no settlement"));
                continue;
            };
            let Some(settlement) = crate::settle::afterfx::from_wire(wire) else {
                let _ = self.mark_afterfx(&root, key, &token, "conflict", Some("unreadable settlement"));
                continue;
            };
            let held = {
                let mut inflight = self.afterfx_inflight.lock().unwrap_or_else(|e| e.into_inner());
                if inflight.contains_key(key) {
                    None
                } else {
                    let apply = Arc::new(AfterfxApply::default());
                    inflight.insert(key.clone(), apply.clone());
                    Some(AfterfxHeld {
                        duty: self,
                        key: key.clone(),
                        apply,
                    })
                }
            };
            let Some(_held) = held else {
                // A live settle runs this key now; it marks the journal itself.
                if st.attempts > 0 {
                    open_attempts.insert(key.clone(), st.attempts);
                }
                continue;
            };
            // The answer was delivered once — the front wrote it before the process died, or the
            // journaled row is all that remains of it; only the after-work is owed.
            crate::settle::answered(&self.record_env(), &settlement, true, self.config.fold_wait);
            let outcome = self.run_after_work(&settlement, None);
            match outcome {
                AfterOutcome::Settled => {
                    self.note_after_done(key);
                    let _ = self.mark_afterfx(&root, key, &token, "done", None);
                    self.stats.lock().unwrap_or_else(|e| e.into_inner()).settled += 1;
                }
                AfterOutcome::Conflict(why) => {
                    self.note_after_done(key);
                    let _ = self.mark_afterfx(&root, key, &token, "conflict", Some(&why));
                    let mut stt = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                    stt.settled += 1;
                    stt.after_failed += 1;
                }
                AfterOutcome::Failed(why) => {
                    let n = st.attempts + 1;
                    if n >= cap {
                        let _ = self.mark_afterfx(&root, key, &token, "conflict", Some(&why));
                    } else {
                        let _ = self.fail_afterfx(&root, key, &token, n, &why, &settlement);
                        open_attempts.insert(key.clone(), n);
                        self.afterfx_retry_owed.fetch_add(1, Ordering::Relaxed);
                    }
                    let mut stt = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                    stt.settled += 1;
                    stt.after_failed += 1;
                }
            }
        }
        *self.afterfx_open_attempts.lock().unwrap_or_else(|e| e.into_inner()) = Some(open_attempts);
        self.maybe_compact_afterfx_locked_at(&root, now_instant, now_epoch);
        let remaining_owed = self.afterfx_retry_owed.load(Ordering::Relaxed);
        let retry_policy = crate::settle::afterfx::RetryBackoffPolicy::from_settings(&self.host.live_settings());
        let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
        let wm = last.entry(root).or_default();
        if remaining_owed > 0 {
            let next = retry_policy.next_backoff(wm.retry_backoff);
            wm.retry_backoff = Some(next);
            wm.next_retry_at = Some(now_instant + next);
        } else {
            wm.retry_backoff = None;
            wm.next_retry_at = None;
        }
    }

    /// Compact `root`'s after-effects journal under `afterfx_apply` when `compact_due_with_policy`
    /// sees enough newly appended/droppable bytes or expired retained rows under the live
    /// `hooks.afterfx_compact_*` settings, then record the post-compaction watermark (even on a
    /// zero-drop skip so it does not re-check on the next 2 s tick).
    fn maybe_compact_afterfx_locked_at(&self, root: &Path, now_instant: Instant, now_epoch: f64) {
        let settings = self.host.live_settings();
        let retain = crate::settle::afterfx::retention_s(&settings);
        let policy = crate::settle::afterfx::CompactPolicy::from_settings(&settings);
        let compact_wm = {
            let last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
            last.get(root).map(|wm| wm.compact.clone()).unwrap_or_default()
        };
        if !crate::settle::afterfx::compact_due_with_policy(
            root,
            &compact_wm,
            retain,
            &policy,
            now_instant,
            now_epoch,
        ) {
            return;
        }
        let _alone = self.afterfx_journal.write().unwrap_or_else(|e| e.into_inner());
        let _write_alone = self.afterfx_write_mu.lock().unwrap_or_else(|e| e.into_inner());
        let mut index = {
            let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
            last.get_mut(root)
                .map(|wm| std::mem::take(&mut wm.compact_index))
                .unwrap_or_default()
        };
        let res = crate::settle::afterfx::compact_with_index(root, retain, now_epoch, &mut index);
        let mtime = res
            .as_ref()
            .and_then(|_| std::fs::metadata(crate::settle::afterfx::path(root)).ok())
            .and_then(|m| m.modified().ok());
        if let Some(res) = res {
            if res.rewrote {
                self.afterfx_compacts.fetch_add(1, Ordering::Relaxed);
            }
            let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
            let wm = last.entry(root.to_path_buf()).or_default();
            wm.compact.record(&res, now_instant, now_epoch, mtime);
            wm.compact_index = index;
            // Under `afterfx_journal.write()` + `afterfx_write_mu` no live appends are in flight,
            // so `res.after_bytes` is the exact file size on disk.
            wm.tracked_bytes = res.after_bytes;
            wm.tracked_bytes_init = true;
            wm.tracked_mtime = mtime;
        } else {
            let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(wm) = last.get_mut(root) {
                wm.compact_index.invalidate();
            }
        }
        drop(_write_alone);
        drop(_alone);
    }

    fn maybe_drain_afterfx(&self) {
        let now_instant = Instant::now();
        let now_epoch = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        self.maybe_drain_afterfx_at(now_instant, now_epoch);
    }

    fn maybe_drain_afterfx_at(&self, now_instant: Instant, now_epoch: f64) {
        let root = self.journal_root();
        let meta = std::fs::metadata(crate::settle::afterfx::path(&root)).ok();
        let disk_len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let disk_mtime = meta.as_ref().and_then(|m| m.modified().ok());

        let (compact_wm, retry_due, external_growth) = {
            let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
            let wm = last.entry(root.clone()).or_default();
            if wm
                .last_drain
                .is_some_and(|t| now_instant.saturating_duration_since(t) < AFTERFX_DRAIN_INTERVAL)
            {
                return;
            }
            wm.last_drain = Some(now_instant);
            if wm.compact.compacted_at.is_some() && disk_len < wm.compact.compacted_bytes {
                wm.compact.compacted_bytes = disk_len;
            }
            let no_self_inflight = self.afterfx_pending_appends.load(Ordering::Acquire) == 0;
            if !wm.tracked_bytes_init && no_self_inflight {
                wm.tracked_bytes = disk_len;
                wm.tracked_bytes_init = true;
                wm.tracked_mtime = disk_mtime;
            }
            let retry_due = wm.next_retry_at.is_none_or(|due| now_instant >= due);
            let external_growth = no_self_inflight && wm.tracked_bytes_init && disk_len > wm.tracked_bytes;
            (wm.compact.clone(), retry_due, external_growth)
        };

        let retry_owed = self.afterfx_retry_owed.load(Ordering::Relaxed) > 0;
        if external_growth || (retry_owed && retry_due) {
            self.drain_after_work_at(now_instant, now_epoch);
            return;
        }
        // No drain owed (or failing retries are in backoff with no external appends): skip full
        // journal scan, and compact only when droppable growth or expired rows warrant it.
        let settings = self.host.live_settings();
        let retain = crate::settle::afterfx::retention_s(&settings);
        let policy = crate::settle::afterfx::CompactPolicy::from_settings(&settings);
        if crate::settle::afterfx::owns(&settings)
            && crate::settle::afterfx::compact_due_with_policy(
                &root,
                &compact_wm,
                retain,
                &policy,
                now_instant,
                now_epoch,
            )
        {
            let _apply = self.afterfx_apply.lock().unwrap_or_else(|e| e.into_inner());
            self.maybe_compact_afterfx_locked_at(&root, now_instant, now_epoch);
        }
    }

    /// `settled`'s token found no staged answer: the entry was evicted past `settle_held_cap` or belonged to another process.
    fn settle_journaled(&self, token: &str, delivered: bool) {
        let root = self.journal_root();
        if !self.journal_on() {
            return;
        }
        let scan = crate::settle::afterfx::scan(&root);
        let found = scan.open.iter().find_map(|key| {
            (scan.keys[key].token.as_deref() == Some(token)).then(|| (key.clone(), scan.keys[key].wire.clone()))
        });
        let Some((key, wire)) = found else { return };
        let Some(wire) = wire else {
            let _ = self.mark_afterfx(&root, &key, token, "conflict", Some("journal row carries no settlement"));
            return;
        };
        let Some(settlement) = crate::settle::afterfx::from_wire(&wire) else {
            let _ = self.mark_afterfx(&root, &key, token, "conflict", Some("unreadable settlement"));
            return;
        };
        crate::settle::answered(&self.record_env(), &settlement, delivered, self.config.fold_wait);
        if delivered {
            self.settle_delivered(&settlement, token, None, None);
        } else {
            let _ = self.mark_afterfx(&root, &key, token, "drop", None);
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_dropped += 1;
        }
    }

    /// Open `HooksDuty` without a running release (e.g. a test or build-tree binary).
    pub fn open(global_dir: &Path) -> Result<Self, String> {
        Self::open_in_release(global_dir, None)
    }

    /// Open against the running fleetd release, not the mutable current-release pointer.
    pub fn open_in_release(global_dir: &Path, release_root: Option<&Path>) -> Result<Self, String> {
        Self::open_composed(global_dir, release_root, None, None, Vec::new())
    }

    /// [`Self::open_in_release`] as the front composes it: the chat duty's tool-boundary delivery
    /// (`crate::chatdelivery`), the front's SessionStart seam (`crate::sessionstart`), and facts other duties answer (duty 10's capacity facts), registered over this crate's
    /// readers of the same names.
    pub fn open_composed(
        global_dir: &Path,
        release_root: Option<&Path>,
        chat: Option<crate::chatdelivery::ChatSeam>,
        session_start: Option<crate::sessionstart::SessionStartSeams>,
        facts: Vec<(String, crate::facts::ExternalFact)>,
    ) -> Result<Self, String> {
        let mut chain_cfg = ChainConfig::for_global(global_dir).with_release_root(release_root);
        chain_cfg.rules_dir = resolve_rules_dir(global_dir, &chain_cfg.settings, release_root);
        chain_cfg.chat = chat;
        chain_cfg.session_start = session_start;
        chain_cfg.external_facts = facts;
        chain_cfg.environ = own_environ(&fleetd_infra::fabhome::process_env);
        let duty_cfg = HooksDutyConfig::from_settings(&chain_cfg.settings);
        Self::with_config(chain_cfg, duty_cfg)
    }

    /// Open `HooksDuty` with explicit [`ChainConfig`] and [`HooksDutyConfig`].
    pub fn with_config(
        chain_cfg: ChainConfig,
        duty_cfg: HooksDutyConfig,
    ) -> Result<Self, String> {
        let inject_config = chain_cfg.inject_config.clone();
        let host = ProductionRuleHost::open(chain_cfg)?;
        host.resolve_open_claims()?;
        Ok(Self::from_host(host, duty_cfg, inject_config))
    }

    /// Wrap an already-constructed [`ProductionRuleHost`] in a [`HooksDuty`].
    pub fn from_host(
        host: ProductionRuleHost,
        duty_cfg: HooksDutyConfig,
        inject_config: InjectConfig,
    ) -> Self {
        let adapters = AdapterRuntime::new(duty_cfg.adapter.clone());
        let snapshot_clock = crate::facts::capacity_hubcost::SnapshotClock::start_with_root(
            host.config().global_dir.clone(),
            host.config().state_root.clone(),
            host.live_settings_handle(),
        );
        let after_pool = AfterPool::new(AfterPoolConfig::from_settings(&host.config().settings));
        let mut usage = fleetd_seats::mcpuse::Usage::new(&host.config().global_dir);
        usage.gap();
        let tail = crate::tailmeter::FrontTail::with_settings(crate::tailmeter::TailSettings::from_settings(&host.config().settings));
        let afterfx_syncer = Arc::new(match host.config().afterfx_sync_hook.clone() {
            Some(hook) => crate::settle::afterfx::Syncer::with_sync_hook(hook),
            None => crate::settle::afterfx::Syncer::new(),
        });
        let fire_observer = Arc::new(crate::fireobserve::FireObserver::from_settings(
            &host.config().global_dir,
            &host.config().settings,
            inject_config.clone(),
        ));
        Self {
            host,
            adapters,
            config: duty_cfg,
            inject_config,
            stats: Mutex::new(StatsInner::default()),
            after_seen: Mutex::new(RingSet::default()),
            staged: Mutex::new(VecDeque::new()),
            inflight: AtomicUsize::new(0),
            state_root: None,
            holds: None,
            mcp_use: Some(Mutex::new(usage)),
            observer: None,
            started: Instant::now(),
            tail: Mutex::new(tail),
            event_observer: None,
            snapshot_clock,
            proc_root: std::path::PathBuf::from("/proc"),
            after_pool,
            friction_tick_report: Mutex::new(Vec::new()),
            slice_turn: None,
            aftlog_judge: None,
            alignment_judge: None,
            aftlog_flight: Arc::new(Mutex::new(BTreeSet::new())),
            devin_spells: Mutex::new(BTreeMap::new()),
            friction_wake: None,
            friction_tasks: None,
            friction_seams: None,
            after_done: Mutex::new(RingSet::default()),
            afterfx_apply: Mutex::new(()),
            afterfx_inflight: Mutex::new(BTreeMap::new()),
            afterfx_staged: Mutex::new(BTreeMap::new()),
            afterfx_retry_owed: AtomicUsize::new(0),
            afterfx_journal: std::sync::RwLock::new(()),
            afterfx_write_mu: Mutex::new(()),
            afterfx_last: Mutex::new(BTreeMap::new()),
            afterfx_open_attempts: Mutex::new(None),
            afterfx_pending_appends: AtomicUsize::new(0),
            afterfx_scans: AtomicU64::new(0),
            afterfx_compacts: AtomicU64::new(0),
            afterfx_syncer,
            fire_observer,
        }
    }

    /// Access the dual-lane (short + slow) after-work pool.
    pub fn after_pool(&self) -> &AfterPool {
        &self.after_pool
    }

    /// Run the resident friction ledger rotation tick at `now`, keeping the report lines for `hook.stats`.
    pub fn friction_tick(&self, now: f64) -> Vec<String> {
        let cfg = self.host.config();
        let keep_days = cfg
            .settings
            .get("friction.retain_days")
            .and_then(Value::as_i64)
            .unwrap_or(crate::settle::friction::DEFAULT_RETAIN_DAYS);
        let base = cfg.global_dir.join(".state").join("friction.jsonl");
        let lines = crate::settle::friction::tick_rotate(&base, now, keep_days);
        let _gens = crate::settle::friction::generations(&base, None, now, keep_days);
        if !lines.is_empty() {
            *self.friction_tick_report.lock().unwrap_or_else(|e| e.into_inner()) = lines.clone();
        }
        lines
    }

    fn agy_peer_env_and_seat(
        &self,
        payload: &Object,
        call: &DutyCall<'_>,
        session: Option<&str>,
    ) -> (BTreeMap<String, String>, Option<String>) {
        let cfg = self.host.config();
        let peer_env: BTreeMap<String, String> = call
            .request
            .get("env")
            .and_then(Value::as_object)
            .map(|e| e.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
            .unwrap_or_else(|| cfg.environ.clone());
        let chat_dir = peer_env
            .get("FLEET_CHAT_DIR")
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| cfg.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()));
        let conv = session.or_else(|| {
            payload
                .get("conversationId")
                .or_else(|| payload.get("session_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
        let seat = crate::facts::seat::chat_name(&peer_env, &cfg.global_dir, cfg.front_state_root())
            .or_else(|| call.seat().filter(|s| !s.is_empty()).map(str::to_string))
            .or_else(|| {
                conv.zip(chat_dir)
                    .and_then(|(sid, dir)| crate::facts::seat::roster_seat(&dir, sid))
            });
        (peer_env, seat)
    }

    /// What an agy helper is told after its own CHECKPOINT ([`crate::powercompact::agy_helper_carry`]); None for the seat.
    fn agy_helper_carry(&self, spoken: &str, payload: &Object, call: &DutyCall<'_>, cached_checkpoint: &mut Option<Option<crate::adapters::AgyTranscriptCheckpoint>>) -> Option<String> {
        // One that is named a helper's already is another program's shape, and no transcript is read for it.
        if spoken != "agy:PreInvocation" || ["agent_id", "agentId", "isSidechain"].iter().any(|k| payload.get(*k).is_some_and(crate::facts::truthy)) {
            return None;
        }
        let (_, seat) = self.agy_peer_env_and_seat(payload, call, None);
        let checkpoint = *cached_checkpoint.get_or_insert_with(|| crate::adapters::agy_transcript_checkpoint(payload));
        let live = self.host.live_settings();
        crate::powercompact::agy_helper_carry(&self.host.config().global_dir, payload, checkpoint, |key| {
            crate::chains::carry_chars(&live, &self.host.config().global_dir, seat.as_deref(), key)
        })
    }

    fn agy_wake_checkpoint_carry(
        &self,
        kind: crate::adapters::AdapterKind,
        spoken: &str,
        payload: &Object,
        call: &DutyCall<'_>,
        cached_checkpoint: &mut Option<Option<crate::adapters::AgyTranscriptCheckpoint>>,
    ) -> Option<(String, usize)> {
        if !matches!(kind, crate::adapters::AdapterKind::Agy) || spoken != "agy:PreInvocation" {
            return None;
        }
        // Subagents/sidechains never carry powercompact checkpoints; skip before any transcript read.
        if ["agent_id", "agentId", "isSidechain"]
            .iter()
            .any(|k| payload.get(*k).is_some_and(crate::facts::truthy))
        {
            return None;
        }
        let conv = payload
            .get("conversationId")
            .or_else(|| payload.get("session_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        if call.seat().is_some()
            && call
                .session_id()
                .filter(|s| !s.is_empty())
                .is_some_and(|s| s != conv)
        {
            return None;
        }
        let (peer_env, seat) = self.agy_peer_env_and_seat(payload, call, Some(conv));
        let cfg = self.host.config();
        let live = self.host.live_settings();
        let knobs = crate::powercompact::Knobs::new(&cfg.global_dir, &live)
            .with_state_root(cfg.front_state_root());
        if !knobs.enabled(&peer_env, seat.as_deref()) {
            return None;
        }
        let checkpoint = *cached_checkpoint
            .get_or_insert_with(|| crate::adapters::agy_transcript_checkpoint(payload));
        let inline_max = knobs.inline_max_bytes(seat.as_deref());
        // Owner words always get the full `inline_max` budget untouched (beside = 0); pinned rules yield behind them.
        crate::powercompact::agy_checkpoint_carry(
            &cfg.global_dir,
            Some(cfg.front_state_root()),
            &live,
            &peer_env,
            payload,
            seat.as_deref(),
            checkpoint,
            0,
        )
        .map(|block| (block, inline_max))
    }

    fn agy_wake_pinned(
        &self,
        kind: crate::adapters::AdapterKind,
        spoken: &str,
        payload: &Object,
        call: &DutyCall<'_>,
        max_alongside: Option<usize>,
        cached_checkpoint: &mut Option<Option<crate::adapters::AgyTranscriptCheckpoint>>,
    ) -> String {
        if !matches!(kind, crate::adapters::AdapterKind::Agy) || spoken != "agy:PreInvocation" { return String::new(); }
        let Some(conv) = payload
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return String::new();
        };
        let cfg = self.host.config();
        let sb = |k: &str, d: bool| cfg.settings.get(k).and_then(Value::as_bool).unwrap_or(d);
        if !sb("hooks.agy_wake_pinned", true) || !sb("inject.enabled", false) { return String::new(); }
        let cap = cfg.settings.get("inject.max_bytes").and_then(Value::as_u64).unwrap_or(200) as usize;
        let home = cfg.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&cfg.global_dir, &cfg.settings, home);
        let checkpoint = *cached_checkpoint
            .get_or_insert_with(|| crate::adapters::agy_transcript_checkpoint(payload));
        let heard = crate::settle::prompt::heard_pinned(&seen_dir, conv);
        let checkpoint_pending = matches!(
            checkpoint,
            Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                latest_checkpoint: Some(cp),
                ..
            }) if cp > 0
                && !matches!(
                    heard,
                    Ok(Some(ref prior)) if prior.pinned_checkpoint_covered(cp)
                )
        );
        let opened = self.adapters.agy_invocation(payload);
        let marked = if checkpoint_pending {
            self.adapters.agy_forget_conversation(conv);
            opened.as_ref().is_some_and(|o| self.adapters.agy_mark_woken(o))
        } else {
            let Some(ref o) = opened else { return String::new(); };
            if !self.adapters.agy_mark_woken(o) { return String::new(); }
            true
        };
        let began = Instant::now();
        let cwd = payload.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| {
            payload.get("workspacePaths").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).filter(|s| !s.is_empty())
        });
        let req_env: BTreeMap<String, String> = call
            .request
            .get("env")
            .and_then(Value::as_object)
            .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
            .unwrap_or_else(|| cfg.environ.clone());
        let seat = call.seat().map(str::to_owned).or_else(|| {
            crate::facts::seat::chat_name(&req_env, &cfg.global_dir, cfg.front_state_root())
        });
        let post_compact = checkpoint_pending
            || matches!(checkpoint, Some(crate::adapters::AgyTranscriptCheckpoint::Unread));
        let Ok(Some((wake, static_quieted))) =
            self.host.render_agy_wake_pinned(cwd, seat.as_deref(), &req_env, post_compact)
        else {
            if marked {
                if let Some(ref o) = opened {
                    self.adapters.agy_unmark_woken(o);
                }
            }
            return String::new();
        };
        if wake.0.is_empty() && !static_quieted.is_empty() {
            let rec = crate::settle::prompt::AgyWakeRecord {
                global_dir: &cfg.global_dir,
                settings: &cfg.settings,
                home,
                session: conv,
                wake: &wake,
                began,
            };
            crate::settle::prompt::record_agy_wake_static_quieted(&rec, &static_quieted);
            return String::new();
        }
        if wake.0.is_empty()
            || wake.0.len() + 1 > cap
            || max_alongside.is_some_and(|room| wake.0.len() > room)
        {
            if marked {
                if let Some(ref o) = opened {
                    self.adapters.agy_unmark_woken(o);
                }
            }
            return String::new();
        }
        let digest = crate::settle::prompt::pinned_digest(&wake.0);
        let (once_per_context, cadence) = self.host.pinned_delivery_policy();
        let rec = crate::settle::prompt::AgyWakeRecord {
            global_dir: &cfg.global_dir,
            settings: &cfg.settings,
            home,
            session: conv,
            wake: &wake,
            began,
        };
        let mut reset_seen = false;
        if once_per_context {
            if let Ok(Some(ref prior)) = heard {
                if prior.checkpoint_crossed(checkpoint) {
                    let _removed_seen = crate::sessionstart::forget_seen_only(
                        &cfg.global_dir,
                        &cfg.settings,
                        home,
                        conv,
                    );
                    reset_seen = true;
                } else if prior.is_fresh(&digest, cadence, false) {
                    crate::settle::prompt::record_agy_wake_suppressed(
                        &rec,
                        cadence.turns > 0,
                    );
                    return String::new();
                }
            }
        }
        crate::settle::prompt::record_agy_wake(&rec, &digest, checkpoint, reset_seen);
        wake.0
    }

    /// Access the underlying [`ProductionRuleHost`] (for inspection in tests & diagnostics).
    pub fn host(&self) -> &ProductionRuleHost {
        &self.host
    }

    /// The seat a Devin call is of: the one its key proves, else the chat name its program was started with.
    fn devin_seat(&self, call: &DutyCall<'_>) -> Option<String> {
        let env: BTreeMap<String, String> = call.request.get("env").and_then(Value::as_object)?
            .iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect();
        let cfg = self.host.config();
        call.seat().map(str::to_string).or_else(|| crate::facts::seat::chat_name(&env, &cfg.global_dir, cfg.front_state_root()))
    }

    /// The Devin subagent this tool call is, as the seat's own session store places it. None for the main agent's call and
    /// where nothing can place it (no seat, no record, a store that does not read): it is judged as the seat's, as before.
    fn devin_subagent(&self, call: &DutyCall<'_>, payload: &Object) -> Option<String> {
        let text = |key: &str| payload.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        // A call that names no id is an unplaced one, not the main agent's.
        let (session, id) = (text("session_id")?, text("tool_use_id").unwrap_or_default());
        let cfg = self.host.config();
        let seat = self.devin_seat(call)?;
        let register = fleetd_seats::record::Register::new(cfg.front_state_root().join("seats"), cfg.global_dir.join("seats"))
            .with_global_dir(&cfg.global_dir);
        let record = register.peek_map(&seat).ok().flatten()?;
        let agent = fleetd_seats::devinstore::subagent_of_call(&record, session, id).ok()?;
        let unplaced = agent.as_deref() == Some(fleetd_seats::devinstore::UNNAMED);
        if agent.is_none() {
            self.devin_spells.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        }
        agent.filter(|_| !unplaced || !self.devin_spell_over(&seat, session))
    }

    /// Whether this session's unplaced calls have gone on past `hooks.devin_unplaced_max_s` with none placed as the main
    /// agent's: they are the seat's again, as before its store was read, for a store or an id that changed shape must not
    /// leave the seat deaf. A named subagent's call ends no spell. Said once a spell, and counted in `hook.stats`.
    fn devin_spell_over(&self, seat: &str, session: &str) -> bool {
        const SPELLS_KEPT: usize = 256;
        let max_s = self.host.live_settings().get("hooks.devin_unplaced_max_s").and_then(Value::as_u64).unwrap_or(600);
        let mut spells = self.devin_spells.lock().unwrap_or_else(|e| e.into_inner());
        if spells.len() >= SPELLS_KEPT && !spells.contains_key(session) {
            if let Some(oldest) = spells.iter().min_by_key(|(_, (began, _))| *began).map(|(s, _)| s.clone()) {
                spells.remove(&oldest);
            }
        }
        let (began, said) = spells.entry(session.to_owned()).or_insert_with(|| (Instant::now(), false));
        if began.elapsed() < Duration::from_secs(max_s) {
            return false;
        }
        if !std::mem::replace(said, true) {
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).devin_unplaced += 1;
            eprintln!("fleetd-hooks: no tool call of Devin seat {seat} (session {session}) was placed as its main agent's for {max_s}s: its unplaced calls take its chat rows again");
        }
        true
    }

    fn handle_policy(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        let began = self.host.deadline_now();
        let asked_at = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64);
        let cpu_began = thread_cpu();
        // What the rule workers ran before this call is not this call's.
        let _ = crate::apart::take_worker_cpu();
        let spoken = extract_hook_event(call.request).ok_or_else(|| {
            self.record_unavailable(None);
            Refusal::with("hook_unavailable", "None is not served")
        })?;
        let none = Map::new();
        let raw_payload: &Object = match call.request.get("payload") {
            None | Some(Value::Null) => &none,
            Some(Value::Object(map)) => map,
            Some(_) => {
                self.record_unavailable(None);
                return Err(Refusal::with(
                    "invalid_request",
                    "hook.policy payload must be an object",
                ));
            }
        };

        // Vendor adapter normalization & dynamic `agy:PreInvocation` routing.
        let adapter = adapter_for(spoken, raw_payload);
        let mut routed = false;
        let mut helper_told = None;
        let (canonical_event, mut norm_payload) = if let Some(kind) = adapter {
            if kind.is_answered_here(spoken) {
                let mut cached_checkpoint = None;
                if kind == crate::adapters::AdapterKind::Agy {
                    helper_told = self.agy_helper_carry(spoken, raw_payload, call, &mut cached_checkpoint);
                }
                if let Some((ev, mapped)) = self.adapters.route(kind, spoken, raw_payload) {
                    routed = true;
                    (ev, mapped)
                } else {
                    let carry = helper_told.take().map(|told| (told, 0)).or_else(|| self.agy_wake_checkpoint_carry(
                        kind,
                        spoken,
                        raw_payload,
                        call,
                        &mut cached_checkpoint,
                    ));
                    let max_alongside = carry.as_ref().and_then(|(c, inline_max)| {
                        (*inline_max > 0).then(|| inline_max.saturating_sub(c.len().saturating_add(2)))
                    });
                    let wake = self.agy_wake_pinned(
                        kind,
                        spoken,
                        raw_payload,
                        call,
                        max_alongside,
                        &mut cached_checkpoint,
                    );
                    let combined = match (carry.map(|(c, _)| c), wake.is_empty()) {
                        (Some(c), true) => c,
                        (Some(c), false) => format!("{c}\n\n{wake}"),
                        (None, true) => String::new(),
                        (None, false) => wake,
                    };
                    let action = if combined.is_empty() {
                        self.adapters.answer_here(kind, spoken, raw_payload)
                    } else {
                        self.adapters.answer_here_with_wake(kind, spoken, raw_payload, combined)
                    };
                    let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                    *st.adapter_here.entry(kind.name().to_string()).or_insert(0) += 1;
                    st.served += 1;
                    return Ok(json!({ "action": action }));
                }
            } else {
                match self.adapters.normalize_request(kind, spoken, raw_payload) {
                    Ok(pair) => pair,
                    Err(why) => {
                        self.record_unavailable(None);
                        return Err(Refusal::with(
                            "hook_unavailable",
                            format!("{spoken}: {why}"),
                        ));
                    }
                }
            }
        } else {
            let ev = spoken.parse::<Event>().map_err(|_| {
                self.record_unavailable(None);
                Refusal::with("hook_unavailable", format!("{spoken} is not served"))
            })?;
            let harness = call.request.get("env").and_then(Value::as_object)
                .and_then(|e| e.get("FLEET_AGENT_HARNESS")).and_then(Value::as_str);
            if ev == Event::UserPromptSubmit
                && harness.is_some_and(|h| AdapterKind::importing_claude_hooks(h).is_some())
            {
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).devin_claude_copy += 1;
                return Ok(json!({ "action": "" }));
            }
            (ev, raw_payload.clone())
        };

        if !self.config.served_events.contains(canonical_event.as_str()) {
            self.record_unavailable(None);
            return Err(Refusal::with(
                "hook_unavailable",
                format!("{} is not served", canonical_event.as_str()),
            ));
        }

        if canonical_event == Event::PreToolUse {
            if let Some(holds) = &self.holds {
                let cfg = self.host.config();
                holds.refresh(false, &cfg.settings);
            }
        }

        let prev = self.inflight.fetch_add(1, Ordering::SeqCst);
        if prev >= self.config.max_inflight {
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.unavailable += 1;
            st.inflight_full += 1;
            return Err(Refusal::with("hook_unavailable", "over the in-flight limit"));
        }
        if prev >= self.config.hook_workers + self.config.hook_queue {
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.unavailable += 1;
            st.queue_full += 1;
            return Err(Refusal::with("hook_unavailable", "the hook queue is full"));
        }
        let _inflight_guard = InflightGuard(&self.inflight);

        if let Some(peer_pid) = call.request.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) {
            let bound = client_max_births_per_call(&self.host.config().settings);
            let reading = ClientBirthReading::read(&self.proc_root, peer_pid, bound);
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).client_births.note(reading);
        }

        // Per-event deadline budget, under the caller's own patience, clamped to the front's call deadline.
        let event_budget = self.config.budget_for(canonical_event, call.request.get("env").and_then(Value::as_object));
        let left = self.host.config().fixture_clock.as_ref().map_or_else(
            || call.left(),
            |clock| call.deadline.saturating_duration_since(clock.wall_now()),
        );
        let effective_budget = event_budget.min(left);
        if effective_budget.is_zero() {
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.deadline += 1;
            return Err(Refusal::with(
                "hook_deadline",
                format!("{}: {} before evaluation (no budget left)", canonical_event.as_str(), crate::apart::LATE),
            ));
        }

        // The internal front supplies peer cwd separately. Keep a valid tool cwd:
        // it can name a tool workspace other than the client's process cwd.
        let tool_cwd = norm_payload.get("cwd").and_then(Value::as_str);
        if !tool_cwd.is_some_and(|s| s.starts_with('/')) {
            let peer_cwd = call.request.get("cwd").and_then(Value::as_str);
            if let Some(cwd) = peer_cwd.filter(|s| s.starts_with('/')) {
                norm_payload.insert("cwd".into(), Value::String(cwd.to_owned()));
            }
        }
        // A headless helper's start carries FLEET_HELPER_AGENT (fleetd-seats launch_headless_helper): promote it to the
        // payload fields a Claude subagent's own hook call carries (agent_id, agent_type), so every rule and fact treats
        // the helper as a child agent of its seat, never as the seat's main process (beacon, mood, stop holds, carry).
        if !norm_payload.get("agent_id").is_some_and(json::truthy) {
            if let Some(agent) = helper_agent(call.request) {
                norm_payload.insert("agent_id".into(), Value::String(agent.to_owned()));
                if !norm_payload.get("agent_type").is_some_and(json::truthy) {
                    norm_payload.insert("agent_type".into(), Value::String(HEADLESS_HELPER.into()));
                }
            }
        }
        // agy starts a subagent with the same event and environment as its seat, and names no parent. Its own record of the
        // child, written before the child's first hook, tells them apart.
        if canonical_event == Event::SessionStart && adapter == Some(AdapterKind::Agy) && !norm_payload.get("agent_id").is_some_and(json::truthy) {
            let child = norm_payload.get("transcript_path").or_else(|| norm_payload.get("transcriptPath")).and_then(Value::as_str)
                .and_then(|p| fleetd_seats::census::agy_child(std::path::Path::new(fleetd_tasks::lane_census::normalize_agy_transcript_path(p).as_ref())));
            if let Some(id) = child {
                norm_payload.insert("agent_id".into(), Value::String(id));
                norm_payload.insert("agent_type".into(), Value::String("agy-subagent".into()));
            }
        }
        // A Devin subagent's call reaches its hook as the seat's own: same session, no agent named. Its store names the
        // agent, so the seat's chat rows wait for the main agent (chat_delivery.ts, `boundary::pass_on`). Devin runs the
        // hooks of ~/.claude/settings.json beside its own, so each call comes a second time with a Claude event name and
        // no adapter: it is placed the same way.
        let imported = call.request.get("env").and_then(Value::as_object).and_then(|e| e.get("FLEET_AGENT_HARNESS")).and_then(Value::as_str)
            .and_then(AdapterKind::importing_claude_hooks);
        let spawns = canonical_event == Event::PreToolUse
            && norm_payload.get("tool_name").and_then(Value::as_str) == Some(fleetd_seats::seathooks::DEVIN_SPAWN);
        if adapter.or(imported) == Some(AdapterKind::Devin)
            && (spawns || matches!(canonical_event, Event::PostToolUse | Event::PostToolUseFailure))
            && !norm_payload.get("agent_id").is_some_and(json::truthy)
        {
            // The count of its running helpers is read by the seat's record, so the call names the seat
            // (and any raw caller-supplied "seat" is cleared when devin_seat resolves none).
            if spawns {
                match self.devin_seat(call) {
                    Some(seat) => { norm_payload.insert("seat".into(), Value::String(seat)); }
                    None => { norm_payload.remove("seat"); }
                }
            }
            // A spawn its store cannot place yet stays the seat's, under the seat's cap: a guess must not refuse the main agent.
            let placed = self.devin_subagent(call, &norm_payload);
            if let Some(agent) = placed.filter(|agent| !spawns || agent != fleetd_seats::devinstore::UNNAMED) {
                norm_payload.insert("agent_id".into(), Value::String(agent));
            }
        }
        // agy names no agent on any call, and agy's own records say which conversation is a helper's (helper.rs). Its id
        // goes into the payload, so the native chat pass and settlement leave the seat's rows and records to the seat, not
        // the hosted rules alone. PreToolUse stays as sent: the nested-spawn guard would look for this id in Claude's
        // files and refuse every spawn of the helper's.
        let caller = crate::helper::of(adapter, &norm_payload, &self.host.config().external_facts);
        if let (Some(AdapterKind::Agy), crate::helper::Caller::Helper(id)) = (adapter, &caller) {
            if canonical_event != Event::PreToolUse {
                norm_payload.insert("agent_id".into(), Value::String(id.clone()));
            }
        }
        let mut norm_payload = crate::payload::Payload::from(norm_payload);
        let hook_call = Call::new(canonical_event, norm_payload.clone()).map_err(|e| {
            self.record_unavailable(None);
            Refusal::with("hook_unavailable", format!("decode call: {e:?}"))
        })?;
        let hook_call = match call.request.get("env").and_then(Value::as_object) {
            Some(peer_environ) => hook_call.with_peer_environ(peer_environ),
            None => hook_call,
        };
        let hook_call = match caller {
            crate::helper::Caller::Helper(id) => hook_call.with_helper(id),
            crate::helper::Caller::Main => hook_call,
            crate::helper::Caller::Untold(_) => {
                let program = adapter.map_or("claude", |kind| kind.name());
                *self.stats.lock().unwrap_or_else(|e| e.into_inner()).helper_untold.entry(program).or_insert(0) += 1;
                hook_call
            }
        };
        let hook_call = match adapter {
            Some(kind) => hook_call.with_adapter(kind.name()),
            None => hook_call.with_surface("claude"),
        };
        // The front's key proof, read once: the seat's name and the session its identity is enrolled under. Everything
        // downstream reads the proved seat from this binding (Call::bound), never from the caller row again.
        let proved = call.seat();
        let hook_call = hook_call.with_bound(proved.map(|seat| {
            crate::Bound {
                seat: seat.to_string(),
                session: call.session_id().filter(|s| !s.is_empty()).map(str::to_string),
            }
        }));
        // The front's peer-credential pid: the root of the caller's pid tree (`caller.lineage`).
        let hook_call = hook_call
            .with_caller_pid(call.request.get("pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok()))
            .with_asked_at(asked_at);
        // SessionStart's caller is read here, natively, from the whole peer environment: its key file never reaches
        // hosted code, only the typed seat it proves (crate::sessionstart).
        let hook_call = if canonical_event == Event::SessionStart {
            let config = self.host.config();
            let env: BTreeMap<String, String> = call
                .request
                .get("env")
                .and_then(Value::as_object)
                .map(|e| e.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
                .unwrap_or_default();
            let key_dir = crate::sessionstart::key_dir(&config.global_dir, &config.settings);
            let mut caller = crate::sessionstart::Caller::read(&env, &crate::sessionstart::Reading {
                key_dir: key_dir.as_deref(),
                fleet_home: config.global_dir.parent(),
                seam: config.session_start.as_ref(),
                authenticated: proved,
            });
            caller.program = adapter.map(|kind| kind.name());
            hook_call.with_session_caller(caller)
        } else {
            hook_call
        };

        // A live Stop records what it read while the Stop reads ledger is on (crate::settle::stopreads).
        let reads = (canonical_event == Event::Stop)
            .then(|| crate::settle::stopreads::ReadsRec::begin(&self.host.config().settings))
            .flatten();
        let hook_call = match &reads {
            Some(rec) => hook_call.with_stop_reads(Arc::clone(rec)),
            None => hook_call,
        };

        let chat_name = {
            let config = self.host.config();
            hook_call.peer_environ().and_then(|env| crate::facts::seat::chat_name(env, &config.global_dir, config.front_state_root()))
        };
        let chat_dir = {
            let config = self.host.config();
            crate::facts::call_chat_dir(
                hook_call.peer_environ().unwrap_or(&config.environ),
                config.chat.as_ref().map(|seam| seam.0.chat_dir()),
                &config.settings,
                &config.global_dir,
            )
        };
        let attempt = call.request.get("attempt").and_then(Value::as_str);
        let call_id = crate::settle::call_id(canonical_event, attempt, &norm_payload, || self.host.next_call_id());

        if matches!(canonical_event, Event::PreToolUse) {
            if let Some(usage) = &self.mcp_use {
                let seat = chat_name.as_deref().or(proved).unwrap_or("");
                let tool = norm_payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
                if let Ok(mut usage) = usage.lock() {
                    usage.note(seat, tool, None);
                }
            }
        }
        let deadline = began + effective_budget;
        let mode = if self.host.config().cheap_mode {
            SelectionMode::Cheap
        } else {
            SelectionMode::Full
        };
        let evaluated = self.host.evaluate_call_before_deadline(
            &hook_call,
            &call_id,
            mode,
            deadline,
        );

        let elapsed = self.host.deadline_now().saturating_duration_since(began);
        let mut evaluated = match evaluated {
            Ok(Ok(ev)) => ev,
            Ok(Err(late)) => {
                let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                st.deadline += 1;
                let stopped = late.stopped.as_deref().unwrap_or(crate::apart::LATE);
                let cmp = if elapsed > effective_budget { ">" } else { "of" };
                return Err(Refusal::with(
                    "hook_deadline",
                    format!(
                        "{} exceeded budget ({:.1}ms {cmp} {:.1}ms); {stopped}",
                        canonical_event.as_str(),
                        elapsed.as_secs_f64() * 1000.0,
                        effective_budget.as_secs_f64() * 1000.0
                    ),
                ));
            }
            Err(err) => {
                let detail = format_eval_error(&err);
                if detail.contains(NOT_MOVED_PREFIX) {
                    self.note_tail(elapsed.as_secs_f64() * 1000.0, true);
                }
                self.record_unavailable(Some(&detail));
                return Err(Refusal::with("hook_unavailable", detail));
            }
        };

        let mut render_cfg = self.adapters.config().clone();
        if !render_cfg.json_deny_pretool {
            let mut env = self.host.config().environ.clone();
            if let Some(req_env) = call.request.get("env").and_then(Value::as_object) {
                for (k, v) in req_env {
                    if let Some(s) = v.as_str() {
                        env.insert(k.clone(), s.to_string());
                    }
                }
            }
            if should_deny_json(&env, &self.host.config().settings) {
                render_cfg.json_deny_pretool = true;
            }
        }
        if canonical_event == Event::PreToolUse && hook_call.helper().is_none() {
            if let Some(session) = norm_payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let config = self.host.config();
                let settings = self.host.live_settings();
                let seat = || self.resolve_seat(call, &norm_payload, proved);
                let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                if let Some(line) = crate::watchrenew::note(&config.global_dir, config.front_state_root(), session, &settings, now, &seat) {
                    evaluated.judgment.notes.push(line);
                }
            }
        }
        // Every lane has spoken: the answer is held to what its harness hands the model (crate::answer_limit).
        let harness = adapter.map_or(crate::answer_limit::CLAUDE, |kind| kind.name());
        let mut staged = std::mem::take(&mut evaluated.staged_notes);
        staged.extend(helper_told);
        if let Some(limit) = crate::answer_limit::limit(&self.host.live_settings(), harness) {
            // The carry a session's notes wait in lives under the chain's front state root, which `at_state_root`
            // names; the config's own fallback root stays unset until then.
            let bound = self
                .host
                .config()
                .fallback_root
                .get()
                .or(self.state_root.as_ref())
                .map(std::path::PathBuf::as_path);
            let (past, held) = crate::answer_limit::fit(bound, canonical_event, &norm_payload, &mut evaluated.judgment, staged, limit);
            evaluated.after.extend(held);
            if past > 0 {
                evaluated.after.extend(crate::answer_limit::counted(canonical_event, &norm_payload));
                if evaluated.friction.seat.is_none() {
                    evaluated.friction.seat = chat_name.clone().or_else(|| proved.map(str::to_owned));
                }
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).events.entry(canonical_event.as_str().to_string()).or_default().over_limit += 1;
            }
        } else {
            evaluated.judgment.notes.extend(staged);
        }
        let mut rendered = render_judgment(canonical_event, &evaluated.judgment, &render_cfg);
        if canonical_event == Event::Stop && !rendered.denied {
            if let Some(reason) = evaluated.stop_halt.as_deref() {
                rendered.action = serde_json::to_string(&json!({
                    "continue": false,
                    "stopReason": reason,
                }))
                .unwrap_or_default();
                rendered.stderr.clear();
                rendered.exit = 0;
            }
        }
        let settings = &self.host.config().settings;
        let chars_per_token = settings.get(TOKEN_CHARS_KEY).and_then(Value::as_i64).unwrap_or(0);
        let tokens = answer_tokens(&rendered.action, &rendered.stderr, chars_per_token);
        let budget = token_budget(settings.get(TOKEN_BUDGET_KEY), canonical_event.as_str());
        let (action, stderr, exit) = if let Some(kind) = adapter {
            let adapted = self.adapters.translate_answer(
                kind,
                canonical_event,
                &rendered,
                Some(&*norm_payload),
            );
            if routed {
                self.adapters.settle(kind, spoken, &norm_payload);
            }
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            *st.adapter_adapted
                .entry(kind.name().to_string())
                .or_insert(0) += 1;
            if let Some(tool) = crate::adapters::unknown_tool(&norm_payload) {
                let seen = st.adapter_unknown_tool.entry(tool.to_string()).or_insert(0);
                *seen += 1;
                if *seen == 1 {
                    eprintln!("fleetd-hooks: {tool} is a tool no rule knows: it ran, and hook.stats counts it under adapter_unknown_tool");
                }
            }
            if adapted.context_dropped {
                *st.adapter_context_dropped
                    .entry(kind.name().to_string())
                    .or_insert(0) += 1;
            }
            (adapted.action, adapted.stderr, adapted.exit)
        } else {
            let action = match self.owed_title(call, canonical_event, &norm_payload, proved).filter(|_| !rendered.denied) {
                Some(title) => with_session_title(canonical_event, rendered.action, &title),
                None => rendered.action,
            };
            (action, rendered.stderr, rendered.exit)
        };

        {
            // The CPU read is /proc/thread-self/schedstat: taken before the lock, which holds memory updates only.
            let workers = crate::apart::take_worker_cpu();
            let read_bytes = crate::apart::take_worker_read_bytes();
            let cpu_ms = match (cpu_began, thread_cpu()) {
                (Some(a), Some(b)) => (b.saturating_sub(a) + workers).as_secs_f64() * 1000.0,
                _ => workers.as_secs_f64() * 1000.0,
            };
            // The tail meter has its own lock, taken before the counters' (never both at once).
            self.note_tail(elapsed.as_secs_f64() * 1000.0, false);
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.note_event(canonical_event, elapsed.as_secs_f64() * 1000.0, cpu_ms, tokens, budget, read_bytes);
            st.note_wall(self.started.elapsed().as_secs_f64(), elapsed.as_secs_f64() * 1000.0, cpu_ms);
            st.note_rungs(&evaluated.rung_timings);
            for deferral in &evaluated.deferred {
                st.note_deferral(deferral);
            }
            if rendered.denied {
                st.denied += 1;
            } else {
                st.served += 1;
            }
        }

        if matches!(canonical_event, Event::PreCompact | Event::PostCompact) && !norm_payload.contains_key("family") && !norm_payload.contains_key("harness") {
            let harness = adapter.map(|k| k.name().to_string()).or_else(|| {
                call.request.get("env").and_then(|e| e.get("FLEET_AGENT_HARNESS")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
            });
            if let Some(h) = harness { norm_payload.insert("_fleet_harness".into(), Value::String(h)); }
        }
        let mut after = evaluated.after;
        let turn_door_allowed = match canonical_event {
            Event::PreToolUse => {
                let tool = norm_payload
                    .get("tool_name")
                    .or_else(|| norm_payload.get("tool"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                exit == 0
                    && !rendered.denied
                    && !crate::settle::blocks(&action, exit)
                    && crate::settle::GUARDED.contains(&tool)
            }
            Event::Stop => !crate::settle::stop_blocks(&action, exit),
            _ => false,
        };
        let turn_door_enabled = self
            .host
            .config()
            .settings
            .get("judge.native_turn_door")
            .or_else(|| crate::facts::catalog_default("judge.native_turn_door"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if turn_door_allowed && turn_door_enabled {
            let config = self.host.config();
            let environ = hook_call.peer_environ().unwrap_or(&config.environ);
            if let Some(eff) =
                crate::settle::turn_door::effect(&config.global_dir, &norm_payload, &chat_dir, environ, &config.settings)
            {
                after.push(eff);
            }
        }
        let held_notes = if canonical_event == Event::Stop && !rendered.denied && exit != 2 {
            evaluated
                .judgment
                .notes
                .iter()
                .filter(|n| !n.is_empty())
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let token = self.commit_policy(
            call,
            canonical_event,
            norm_payload,
            proved,
            evaluated.call_id.clone(),
            &action,
            &stderr,
            exit,
            rendered.denied,
            after,
            evaluated.friction,
            Carried { reads, chat_name, chat_dir: Some(chat_dir), hint: evaluated.hint, held_notes },
        );

        let mut out = Map::new();
        out.insert("action".to_string(), Value::String(action));
        if !stderr.is_empty() {
            out.insert("stderr".to_string(), Value::String(stderr));
        }
        if exit != 0 {
            out.insert("exit".to_string(), Value::from(exit));
        }
        out.insert("call_id".to_string(), Value::String(evaluated.call_id));
        if let Some(token) = token {
            out.insert(SETTLE.to_string(), Value::String(token));
        }
        Ok(Value::Object(out))
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_policy(
        &self,
        call: &DutyCall<'_>,
        canonical_event: Event,
        norm_payload: crate::payload::Payload,
        proved: Option<&str>,
        call_id: String,
        action: &str,
        stderr: &str,
        exit: i64,
        denied_flag: bool,
        after: Vec<crate::effects::ValidatedEffect>,
        friction: crate::settle::friction::Tally,
        carried: Carried,
    ) -> Option<String> {
        // The answer-commit records are written now; the after-work is staged, never run here: the front settles it once
        // it has written this answer, and drops it when the write fails (Duty::settled). A body that ends past its
        // deadline was already answered hook_deadline, so it commits, observes, and stages nothing.
        (!call.left().is_zero()).then(|| {
            let refused = if exit == 2 { Some(stderr.to_string()) } else { denied(action) };
            let seat = self.resolve_seat(call, &norm_payload, proved);
            // The seat's event goes to its observer (a hand-over: the memo writer runs on its own thread, after this answer).
            if let Some(observer) = &self.observer {
                self.observe(observer, call, canonical_event, &norm_payload, seat.as_deref(), refused.clone());
            }
            if let Some(on_event) = &self.event_observer {
                on_event(canonical_event.as_str(), &norm_payload);
            }
            let at = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            let settlement = Settlement {
                call_id,
                event: canonical_event,
                payload: norm_payload,
                action: action.to_string(),
                stderr: stderr.to_string(),
                exit,
                denied: denied_flag,
                at,
                after,
                friction,
                reads: carried.reads,
                chat_name: carried.chat_name,
                chat_dir: carried.chat_dir,
                canonical: crate::settle::runtime_session::canonical_of(call.caller),
                held_notes: carried.held_notes,
            };
            crate::settle::committed(&self.record_env(), &settlement);
            self.stage(settlement, seat, refused, carried.hint)
        })
    }

    /// Hold one answer's settlement until the front has tried to write it; the token goes in the answer.
    fn stage(
        &self, settlement: Settlement, seat: Option<String>, refused: Option<String>,
        hint: Option<crate::settle::prompt::HintReservation>,
    ) -> String {
        let token = self.host.next_call_id();
        let mut afterfx_key = None;
        if self.journal_on() {
            let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
            *self
                .afterfx_staged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(key.clone())
                .or_insert(0) += 1;
            afterfx_key = Some(key.clone());
            let _append = self.afterfx_journal.read().unwrap_or_else(|e| e.into_inner());
            let _ = self.journal_afterfx(&self.journal_root(), &key, &token, &settlement);
        }
        let mut held = self.staged.lock().unwrap_or_else(|e| e.into_inner());
        held.push_back((token.clone(), settlement, seat, refused, afterfx_key, hint));
        let cap = self.config.settle_held_cap.max(1);
        let mut evicted = 0;
        let mut evicted_keys = Vec::new();
        while held.len() > cap {
            let (_, _, _, _, afterfx_key, _) = held.pop_front().expect("len checked");
            if let Some(key) = afterfx_key {
                evicted_keys.push(key);
            }
            evicted += 1;
        }
        drop(held);
        // An evicted entry's journal row stays open for the drain (settle_journaled is the
        // token-known path): its staged hold lifts with the entry.
        for key in evicted_keys {
            self.unstage_afterfx(&key);
        }
        if evicted > 0 {
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_evicted += evicted;
        }
        token
    }

    fn settle_delivered(&self, settlement: &Settlement, token: &str, seat: Option<&str>, refused: Option<&str>) {
        let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
        let root = self.journal_root();
        let journaled = self.journal_on();
        // `after_done` first: a drain replay can complete this key without ever claiming
        // `after_seen` (its done row seeds the ring only at the next scan) — completed work is a
        // repeat, never a second apply.
        if self.after_done(&key) || !self.first_after(&key) {
            // Already attempted or completed this process: a completed key whose terminal row
            // never landed (crash between apply and mark) is healed; an open key belongs to its
            // pending/fail rows and the next drain.
            if journaled && self.after_done(&key) {
                let _ = self.mark_afterfx(&root, &key, token, "done", Some("already settled"));
            }
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_repeat += 1;
            return;
        }
        let held = loop {
            match self.claim_afterfx(&key) {
                AfterfxClaim::Held(held) => break held,
                AfterfxClaim::Waited => {
                    if self.after_done(&key) {
                        if journaled {
                            let _ = self.mark_afterfx(&root, &key, token, "done", Some("already settled"));
                        }
                        self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_repeat += 1;
                        return;
                    }
                }
            }
        };
        let outcome = self.run_after_work(settlement, seat);
        let marking = fleetd_infra::time::thread_cpu();
        // The terminal mark is a shared journal append: a compaction (exclusive) never drops it between its read and its
        // replace, and marks of other calls never wait on this one.
        let apply = self.afterfx_journal.read().unwrap_or_else(|e| e.into_inner());
        match outcome {
            AfterOutcome::Settled => {
                self.note_after_done(&key);
                if journaled {
                    let _ = self.mark_afterfx(&root, &key, token, "done", None);
                }
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).settled += 1;
            }
            AfterOutcome::Conflict(why) => {
                self.note_after_done(&key);
                if journaled {
                    let _ = self.mark_afterfx(&root, &key, token, "conflict", Some(&why));
                }
                let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                st.settled += 1;
                st.after_failed += 1;
            }
            AfterOutcome::Failed(why) => {
                if journaled {
                    let settings = self.host.live_settings();
                    let cap = crate::settle::afterfx::attempts_cap(&settings);
                    let prev_attempts = {
                        let mut map_opt = self.afterfx_open_attempts.lock().unwrap_or_else(|e| e.into_inner());
                        if map_opt.is_none() {
                            let sc = crate::settle::afterfx::scan(&root);
                            let mut m = HashMap::new();
                            for k in &sc.open {
                                if let Some(st) = sc.keys.get(k) {
                                    if st.attempts > 0 {
                                        m.insert(k.clone(), st.attempts);
                                    }
                                }
                            }
                            *map_opt = Some(m);
                        }
                        map_opt.as_ref().and_then(|m| m.get(&key).copied()).unwrap_or(0)
                    };
                    let attempts = prev_attempts + 1;
                    if attempts >= cap {
                        let _ = self.mark_afterfx(&root, &key, token, "conflict", Some(&why));
                        if let Some(m) = self.afterfx_open_attempts.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                            m.remove(&key);
                        }
                    } else {
                        let _ = self.fail_afterfx(&root, &key, token, attempts, &why, settlement);
                        if let Some(m) = self.afterfx_open_attempts.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                            m.insert(key.clone(), attempts);
                        }
                        self.afterfx_retry_owed.fetch_add(1, Ordering::Relaxed);
                        // Arm retry backoff if not already armed so `maybe_drain_afterfx` does not
                        // immediately re-scan the entire journal 2 s later for a row that just failed.
                        let now_i = Instant::now();
                        let retry_policy = crate::settle::afterfx::RetryBackoffPolicy::from_settings(&settings);
                        let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
                        let wm = last.entry(root.clone()).or_default();
                        if wm.next_retry_at.is_none() {
                            let backoff = retry_policy.arm_backoff(wm.retry_backoff);
                            wm.retry_backoff = Some(backoff);
                            wm.next_retry_at = Some(now_i + backoff);
                        }
                        if !wm.tracked_bytes_init {
                            if let Ok(meta) = std::fs::metadata(crate::settle::afterfx::path(&root)) {
                                wm.tracked_bytes = meta.len();
                                wm.tracked_bytes_init = true;
                                wm.tracked_mtime = meta.modified().ok();
                            }
                        }
                    }
                }
                let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                st.settled += 1;
                st.after_failed += 1;
            }
        }
        drop(apply);
        // The slot frees only now — after the terminal mark — so a same-key waiter wakes to the
        // finished outcome, never a half-settled key.
        drop(held);
        // The seat's measured mood is noted once per delivered answer, whatever the after-work's
        // outcome or retry — it is the answer's own fact, not the journaled work's (a drain replay
        // carries no seat and notes none).
        fleetd_infra::dutyio::book("settle:mark", None, marking);
        if let Some(seat) = seat {
            let env = self.record_env();
            let _mood = fleetd_infra::dutyio::Part::new("settle:mood");
            crate::facts::mood::note_measured_mood(env.global_dir, env.settings, seat, settlement.event.as_str(), refused, &settlement.call_id, settlement.at);
        }
    }

    fn run_after_work(&self, settlement: &Settlement, seat: Option<&str>) -> AfterOutcome {
        let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
        let mut conflicts = 0u64;
        if !settlement.after.is_empty() {
            match fleetd_infra::dutyio::spent("settle:effects", || self.host.apply_after(&key, &settlement.after, &crate::settle::owns)) {
                Err(why) => return AfterOutcome::Failed(why),
                Ok(ran) => {
                    if ran.failed > 0 {
                        return AfterOutcome::Failed(format!("{} after-effect(s) failed", ran.failed));
                    }
                    conflicts = ran.conflicts;
                }
            }
            if !settlement.denied {
                if let Some(seat) = seat {
                    let global_dir = &self.host.config().global_dir;
                    for eff in &settlement.after {
                        if eff.op == "mark_scope_note" {
                            if let Some(steer) = eff.args.get("steer").and_then(Value::as_str) {
                                crate::facts::lane_stop::mark_seat_heard(global_dir, seat, steer, settlement.at);
                            }
                        }
                    }
                }
            }
        }
        let part = fleetd_infra::dutyio::Part::new("settle:turn");
        self.slice_turn(settlement);
        self.aftlog_stop(settlement, seat);
        self.second_time_stop(settlement);
        drop(part);
        // The live settings, not the start's: a key set while the front runs reaches the records of the next call.
        let live_settings = self.host.live_settings();
        let env = crate::settle::record::Env { settings: &live_settings, ..self.record_env() };
        let part = fleetd_infra::dutyio::Part::new("settle:after");
        crate::settle::after(&env, settlement);
        drop(part);
        crate::settle::notary::record(env.global_dir, &live_settings, settlement, seat);
        let part = fleetd_infra::dutyio::Part::new("settle:record");
        let record = crate::settle::record::with_git_bin(
            self.host.config().git_bin.as_deref(),
            || {
                if settlement.event == Event::UserPromptSubmit {
                    let ticket = crate::settle::rung_writes_prompt_observed(
                        &env,
                        &live_settings,
                        settlement,
                        Some(&self.fire_observer),
                    );
                    if let Some(ticket) = ticket {
                        let live_handle = self.host.live_settings_handle();
                        if self
                            .after_pool
                            .try_submit(AfterLane::Slow, move || {
                                ticket.run(|| crate::fireobserve::observe_enabled(&live_handle.current()));
                            })
                            .is_err()
                        {
                            self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_busy += 1;
                        }
                    }
                    Ok(())
                } else {
                    crate::settle::rung_writes(&env, settlement, Some(&key))
                }
            },
        );
        drop(part);
        let reset_conv = match settlement.event {
            Event::SessionStart if settlement.after.iter().any(|e| e.op == "sessionstart_boundary") => true,
            Event::PostCompact | Event::PreCompact => !crate::settle::blocks(&settlement.action, settlement.exit),
            _ => false,
        };
        if reset_conv && !settlement.payload.get("agent_id").is_some_and(crate::facts::truthy) {
            if let Some(session) = settlement.payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.adapters.agy_forget_conversation(session);
            }
        }
        if settlement.event == Event::SessionStart
            && settlement.after.iter().any(|e| e.op == "sessionstart_boundary")
        {
            let plan = crate::sessionstart::plan_boundary_work(
                &settlement.payload,
                &self.host.config().settings,
            );
            if let Some(transcript) = plan.trim_slow {
                if self
                    .after_pool
                    .try_submit(AfterLane::Slow, move || {
                        let _ = std::fs::symlink_metadata(&transcript);
                    })
                    .is_err()
                {
                    self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_busy += 1;
                }
            }
        }
        if let Err(why) = record {
            AfterOutcome::Conflict(format!("the settlement's record did not commit: {why}"))
        } else if conflicts > 0 {
            AfterOutcome::Conflict(format!("{conflicts} after-effect(s) conflicted"))
        } else {
            AfterOutcome::Settled
        }
    }

    /// What a settlement's records read besides the call: the global dir, the effective settings, the host's home.
    fn record_env(&self) -> crate::settle::record::Env<'_> {
        let config = self.host.config();
        crate::settle::record::Env {
            global_dir: &config.global_dir,
            state_root: self.state_root.as_deref().unwrap_or(&config.global_dir),
            settings: &config.settings,
            home: config.environ.get("HOME").map(String::as_str),
        }
    }

    /// Whether this call's after-work has not run yet, marking it run: one invocation settles once, whether its answer
    /// was written here twice (a redial of one attempt) or made elsewhere (`hook.after`). Keyed by [`crate::settle::settle_key`]
    /// (the claims call id and its payload's digest), so two distinct calls that share a turn-constant call id settle
    /// twice while a true retry settles once. Bounded by `after_seen_cap`; the after-work keeps no receipt of its own.
    fn first_after(&self, call_id: &str) -> bool {
        let mut seen = self.after_seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.insert(call_id, self.config.after_seen_cap)
    }

    fn handle_after(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        let req = call.request;
        let invalid = || {
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_only_invalid += 1;
            Refusal::with("invalid_request", "hook.after requires event, payload, env, answer, at, call_id")
        };
        let event = req.get("event").and_then(Value::as_str);
        let payload = req.get("payload").and_then(Value::as_object);
        let answer = req.get("answer").and_then(Value::as_object);
        let at = req.get("at").filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|f| f.is_finite());
        let call_id = req.get("call_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let env_ok = req.get("env").is_some_and(Value::is_object);
        let cwd_ok = req.get("cwd").is_none_or(|v| v.is_null() || v.is_string());
        let (Some(event), Some(payload), Some(answer), Some(at), Some(call_id)) = (event, payload, answer, at, call_id)
        else {
            return Err(invalid());
        };
        if !(env_ok && cwd_ok) {
            return Err(invalid());
        }
        let Some(event) = event.parse::<Event>().ok().filter(|e| crate::settle::EVENTS.contains(e)) else {
            return Err(Refusal::with("not_settled", event.to_string()));
        };
        let action = answer.get("action").and_then(Value::as_str).unwrap_or("").to_string();
        let exit = answer.get("exit").and_then(Value::as_i64).unwrap_or(0);
        let mut payload = crate::payload::Payload::from(payload.clone());
        payload.entry("hook_event_name").or_insert_with(|| Value::String(event.as_str().to_string()));
        let settlement = Settlement {
            call_id: call_id.to_string(),
            event,
            payload,
            stderr: answer.get("stderr").and_then(Value::as_str).unwrap_or("").to_string(),
            action,
            exit,
            denied: false,
            at,
            after: Vec::new(),
            friction: Default::default(),
            reads: None,
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };
        let global_dir = self.host.config().global_dir.clone();
        let state_root = self.state_root.clone().unwrap_or_else(|| global_dir.clone());
        let settings = self.host.config().settings.clone();
        let home = self.host.config().environ.get("HOME").cloned();
        // Same key as `settle`: an answer made elsewhere settles by its call id and payload digest (crate::settle::settle_key).
        let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
        let mut seen = self.after_seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.contains(&key) {
            drop(seen);
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_only_duplicate += 1;
            return Ok(json!({"duplicate": true}));
        }
        let on_event = self.event_observer.clone();
        let slice_turn = self.slice_turn.clone();
        if self
            .after_pool
            .try_submit(AfterLane::Short, move || {
                run_slice_turn(slice_turn.as_ref(), &global_dir, &settings, &settlement);
                let env = crate::settle::record::Env {
                    global_dir: &global_dir,
                    state_root: &state_root,
                    settings: &settings,
                    home: home.as_deref(),
                };
                crate::settle::records(&env, &settlement);
                if let Some(on_event) = on_event {
                    on_event(event.as_str(), &settlement.payload);
                }
            })
            .is_err()
        {
            return Err(Refusal::with("work_saturated", "hook after short queue is saturated"));
        }
        seen.insert(&key, self.config.after_seen_cap);
        drop(seen);
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_only += 1;
        Ok(json!({}))
    }

    fn handle_stats(&self) -> Result<Value, Refusal> {
        Ok(self.stats())
    }

    pub fn stats(&self) -> Value {
        let inflight = self.inflight.load(Ordering::SeqCst);
        let apart = self.host.apart_stats();
        let bound = client_max_births_per_call(&self.host.config().settings);
        let after_waiting = self.after_pool().short_snapshot();
        let after_slow_waiting = self.after_pool().slow_snapshot();
        let rungs_table = self.host.rungs_table_json();
        let friction_tick = self
            .friction_tick_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // process_started queries the OS process clock before taking the lock every hook call takes.
        let started = process_started();
        let mut stats = {
            let st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.snapshot(inflight, &apart, started, bound)
        };
        if let Some(out) = stats.as_object_mut() {
            out.insert("rules".into(), fleetd_store::store_jit::owner_stats(&self.host.config().global_dir));
            out.insert("interpreter".into(), interpreter());
            out.insert("after_waiting".into(), after_waiting);
            out.insert("after_slow_waiting".into(), after_slow_waiting);
            out.insert("fire_observation".into(), self.fire_observer.stats());
            out.insert(
                "afterfx_inflight".into(),
                json!(self.afterfx_inflight.lock().unwrap_or_else(|e| e.into_inner()).len()),
            );
            out.insert("rungs_table".into(), rungs_table);
            out.insert("friction_tick".into(), json!(friction_tick));
            let tail = self.tail_summary();
            out.insert("tail_fronts".into(), tail);
            let made = self.host.engine_counts();
            out.insert("rulehost_made".into(), json!({"runtimes": made.runtimes, "worlds": made.worlds, "modules": made.modules, "fact_hosts": made.fact_hosts}));
            out.insert("heap_census".into(), crate::quickjs::hooks_heap_census(self.host.engine_heap_census()));
            out.insert("synced_replaces".into(), json!(fleetd_infra::fs::synced_replaces()));
            out.insert("memory_duplicates_cache".into(), crate::facts::memory::cache_stats());
            let (bodies, bytes) = fleetd_store::settings::products::settings_doc_read_stats();
            let (global_bodies, global_bytes) =
                fleetd_store::settings::products::settings_doc_read_stats_for(&self.host.config().global_dir);
            out.insert(
                "settings_doc_reads".into(),
                json!({"bodies": bodies, "bytes": bytes, "global_bodies": global_bodies, "global_bytes": global_bytes}),
            );
        }
        stats
    }

    /// Whether door notes still reach seats (`door_index::health`), for duty 5's `door notes` row.
    pub fn door_notes(&self) -> fleetd_bones::stack_pass::hub::DoorNotes {
        crate::door_index::health(&self.host.config().global_dir, &self.host.live_settings(), crate::tailmeter::epoch_now())
    }

    /// The front's tail meter summary (`hook.stats` `tail_fronts`), read by duty 5's `hook steady-state p99` bar.
    pub fn tail_summary(&self) -> Value {
        self.tail.lock().unwrap_or_else(|e| e.into_inner()).summary(crate::tailmeter::epoch_now())
    }

    pub fn recent_calls(&self) -> (f64, Vec<(f64, f64, f64)>) {
        let st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        (self.started.elapsed().as_secs_f64(), st.recent.iter().copied().collect())
    }

    /// `fleet hooks ...` (crate::verbs) and `fleet friction ...` (crate::friction), the words after the verb.
    fn handle_words(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        let words = call.words();
        match words.first().map(String::as_str) {
            Some("hooks") => self.handle_hooks_words(&words),
            Some("friction") => {
                let cfg = self.host.config();
                let map = crate::facts::load_effective_settings_in_release(
                    &cfg.global_dir,
                    cfg.release_root.as_deref(),
                );
                // A window this verb cannot date is not a window. The failed read must reach the caller as a refusal,
                // never as 0.0 (1970), which would put every ledger row outside the window and print an empty census
                // as a measured zero; `friction::serve` refuses a nonpositive `now` too, as a second belt.
                let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).ok_or_else(|| {
                    Refusal::with(crate::friction::CLOCK_UNAVAILABLE, "fleet friction: the clock did not read; nothing was measured")
                })?;
                if words.get(1).map(String::as_str) == Some("record") && !crate::verbs::asks_help(&words[1..]) {
                    // The git hooks' counter: it writes the caller's row and latch, from the caller's session and cwd.
                    let text = |k: &str| call.request.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
                    let wired = cfg.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf());
                    let chat_dir = crate::facts::call_chat_dir(&BTreeMap::new(), wired.as_deref(), &map, &cfg.global_dir);
                    let record = crate::friction_record::Call {
                        global_dir: &cfg.global_dir,
                        chat_dir: &chat_dir,
                        settings: &map,
                        name: call.seat(),
                        session: text("session").or_else(|| call.session_id()),
                        agent: helper_agent(call.request),
                        cwd: text("cwd"),
                        now,
                    };
                    let served = crate::friction_record::serve(&record, &words[2..]);
                    // The refusal is on disk now; this wake is the hint that drains it into the digest.
                    self.friction_wake();
                    return Ok(served.to_value());
                }
                let state_root = self.state_root.as_deref().unwrap_or(&cfg.global_dir);
                let answer = crate::friction::serve_with(
                    &cfg.global_dir,
                    state_root,
                    &map,
                    &words[1..],
                    now,
                    self.friction_tasks.as_deref(),
                    call.seat(),
                    self.friction_seams.as_ref(),
                )?;
                Ok(as_help(&words, answer).to_value())
            }
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    fn handle_hooks_words(&self, words: &[String]) -> Result<Value, Refusal> {
        let config = self.host.config();
        let global_dir = config.global_dir.clone();
        let places = crate::verbs::Places {
            state_root: self.state_root.clone().unwrap_or_else(|| global_dir.clone()),
            artifacts: crate::verbs::artifact_root(
                &global_dir,
                config.settings.get(crate::verbs::ARTIFACT_ROOT_KEY).and_then(Value::as_str),
            ),
            global_dir,
        };
        let front = || crate::verbs::Front {
            stats: self.stats(),
            served: Event::ALL
                .iter()
                .map(|e| e.as_str())
                .filter(|e| self.config.served_events.contains(*e))
                .map(str::to_owned)
                .collect(),
        };
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let answer = crate::verbs::serve(&places, &front, &words[1..], now);
        Ok(as_help(words, answer).to_value())
    }

    fn handle_relevance_score(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        let text = call
            .request
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score text must be a non-empty string",
                )
            })?;
        let raw_cands = call
            .request
            .get("candidates")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score candidates must be a non-empty list",
                )
            })?;
        if raw_cands.len() > self.inject_config.max_candidates {
            return Err(Refusal::with(
                "invalid_request",
                format!(
                    "relevance.score candidates over {}",
                    self.inject_config.max_candidates
                ),
            ));
        }

        let mut candidates = Vec::with_capacity(raw_cands.len());
        let mut scrub_inputs: Vec<&str> = Vec::with_capacity(raw_cands.len() + 1);
        scrub_inputs.push(text);
        for item in raw_cands {
            let obj = item.as_object().ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score candidate needs string id and note",
                )
            })?;
            let id = obj.get("id").and_then(Value::as_str).ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score candidate needs string id and note",
                )
            })?;
            let note = obj.get("note").and_then(Value::as_str).ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score candidate needs string id and note",
                )
            })?;
            let keywords = obj
                .get("keywords")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            scrub_inputs.push(note);
            candidates.push(Candidate {
                id: id.to_string(),
                note: note.to_string(),
                keywords,
            });
        }

        if !self.config.relevance_scorer_enabled {
            return Err(Refusal::with(
                "scorer_unconfigured",
                "no relevance scorer is configured (relevance.scorer_url)",
            ));
        }

        let result = score_candidates(text, &candidates, None, &self.inject_config);
        let ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
        let keep = rerank(
            &ids,
            &result.scores,
            self.inject_config.relevance_threshold,
            self.inject_config.default_candidates,
        );
        let kept_set: BTreeSet<&str> = keep.iter().map(String::as_str).collect();
        let drop: Vec<String> = ids
            .into_iter()
            .filter(|id| !kept_set.contains(id.as_str()))
            .collect();
        let scrub = scrub_hits(&scrub_inputs);

        Ok(json!({
            "scores": result.scores,
            "keep": keep,
            "drop": drop,
            "threshold": self.inject_config.relevance_threshold,
            "model": "tfidf-keyword",
            "scrub": scrub,
        }))
    }

    fn note_tail(&self, wall_ms: f64, handed_back: bool) {
        let age_s = self.started.elapsed().as_secs_f64();
        self.tail.lock().unwrap_or_else(|e| e.into_inner()).note(crate::tailmeter::epoch_now(), age_s, wall_ms, handed_back);
    }

    fn record_unavailable(&self, detail: Option<&str>) {
        let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        st.unavailable += 1;
        if let Some(d) = detail {
            if d.contains(NOT_MOVED_PREFIX) {
                st.note_not_moved(d);
            }
        }
    }
}

/// The front's own words its hooks read, by name: its environment can hold keys, so the rest is never handed on. They
/// answer where a setting or a record means the host's home; what a call says of its caller comes with the call
/// (`Call::with_peer_environ`). A name that is missing is said here, once a start.
fn own_environ(env: &dyn Fn(&str) -> Option<String>) -> BTreeMap<String, String> {
    ["HOME", "PATH"]
        .into_iter()
        .filter_map(|name| {
            let value = env(name).filter(|v| !v.is_empty());
            if value.is_none() {
                eprintln!("fleetd: the hooks have no {name}: this process was started without one, and what they read by it stays silent");
            }
            Some((name.to_owned(), value?))
        })
        .collect()
}

fn resolve_rules_dir(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    release_root: Option<&Path>,
) -> Option<std::path::PathBuf> {
    if let Some(configured) = settings
        .get("hooks.rules_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let p = std::path::PathBuf::from(configured);
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Ok(env_dir) = std::env::var("FLEET_RULES_DIR") {
        let p = std::path::PathBuf::from(env_dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    let local = global_dir.join("rules");
    if release_root.is_none() && local.is_dir() {
        return Some(local);
    }
    if let Some(configured_release) = std::env::var_os("FLEET_RELEASE_ROOT") {
        let p = std::path::PathBuf::from(configured_release).join("rules");
        if p.is_dir() {
            return complete_release_rules(p);
        }
    }
    if let Some(release_root) = release_root {
        // A damaged running release is unavailable, not an invitation to load another release's policy.
        return complete_release_rules(release_root.join("rules"));
    }
    for rel in ["release/current/rules", "current/rules"] {
        let p = global_dir.join(rel);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

fn complete_release_rules(dir: std::path::PathBuf) -> Option<std::path::PathBuf> {
    const FILES: &str = include_str!("../../../../rules/files.txt");
    if !std::fs::symlink_metadata(&dir).ok()?.is_dir() {
        return None;
    }
    let mut files = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).ok()? {
        let entry = entry.ok()?;
        if entry.path().extension().is_some_and(|ext| ext == "ts") {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            files.insert(entry.file_name().into_string().ok()?);
        }
    }
    files.iter().map(String::as_str).eq(FILES.lines()).then_some(dir)
}

fn writes_hook_after(_request: &Map<String, Value>) -> bool {
    true
}

fn writes_hook_policy(request: &Map<String, Value>) -> bool {
    request.get("attempt").and_then(Value::as_str).is_some()
}

fn format_eval_error(err: &EvaluationError) -> String {
    match err {
        EvaluationError::Missing(detail)
        | EvaluationError::Uncertain(detail)
        | EvaluationError::Failed(detail) => detail.clone(),
        EvaluationError::Selection(sel) => format!("selection:{sel:?}"),
    }
}

impl Duty for HooksDuty {
    /// Duty 6's resident memory: the after-seen ring (after_seen_cap), the staged settlements, the counters, the agy
    /// adapter's memory, the pinned rows, the warm door-store cache, QuickJS runtimes/modules, and measured mood seats.
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{bytes_of, over_budget, shallow_tree, Reading, Skip};
        let mut out = self.host.census();
        out.push(self.adapters.census());
        out.push(
            Reading::new("hooks.after_seen", "duty.rs:HooksDuty::after_seen", "hooks.after_seen_cap")
                .bound(self.config.after_seen_cap)
                .read(&self.after_seen, |r, seen| r.entries(seen.len()).bytes(seen.heap_bytes())),
        );
        out.push(
            Reading::new("hooks.after_done", "duty.rs:HooksDuty::after_done", "hooks.after_seen_cap")
                .bound(self.config.after_seen_cap)
                .read(&self.after_done, |r, done| r.entries(done.len()).bytes(done.heap_bytes())),
        );
        out.push(Reading::new("hooks.staged", "duty.rs:HooksDuty::staged", "settled or evicted per answer").read(&self.staged, |r, staged| {
            r.entries(staged.len()).bytes((staged.capacity() * std::mem::size_of::<StagedEntry>()) as u64)
        }));
        out.extend(crate::tailmeter::FrontTail::census(&self.tail));
        out.push(Reading::new("hooks.afterfx.inflight", "duty.rs:HooksDuty::afterfx_inflight", "concurrent in-flight after-work keys").read(&self.afterfx_inflight, |r, m| {
            let slots = m.len().saturating_mul(2 * std::mem::size_of::<usize>() + std::mem::size_of::<AfterfxApply>());
            r.entries(m.len()).bytes(shallow_tree(m).saturating_add(slots) as u64)
        }));
        out.push(Reading::new("hooks.afterfx.staged", "duty.rs:HooksDuty::afterfx_staged", "unsettled staged after-work keys").read(&self.afterfx_staged, |r, m| {
            r.of(m.len(), m)
        }));
        out.push(Reading::new("hooks.afterfx.open_attempts", "duty.rs:HooksDuty::afterfx_open_attempts", "open failing after-work keys").read(&self.afterfx_open_attempts, |r, opt| {
            match opt {
                Some(m) => r.of(m.len(), m),
                None => r.entries(0).bytes(0),
            }
        }));
        out.push(Reading::new("hooks.aftlog_flight", "duty.rs:HooksDuty::aftlog_flight", "in-flight aftlog sessions").read(&self.aftlog_flight, |r, s| {
            r.of(s.len(), s)
        }));
        out.push(Reading::new("hooks.devin_spells", "duty.rs:HooksDuty::devin_spells", "active devin sessions").read(&self.devin_spells, |r, m| {
            r.of(m.len(), m)
        }));
        out.push(Reading::new("hooks.friction_tick_report", "duty.rs:HooksDuty::friction_tick_report", "last friction tick lines").read(&self.friction_tick_report, |r, v| {
            r.of(v.len(), v)
        }));
        out.push(Reading::new("hooks.stats", "duty.rs:HooksDuty::stats", "counter names").read(&self.stats, |r, s| {
            let keys = s.adapter_here.len() + s.adapter_adapted.len() + s.adapter_context_dropped.len() + s.adapter_unknown_tool.len() + s.not_moved.len() + s.not_moved_rules.len() + s.events.len() + s.rungs.len();
            let bytes = bytes_of(&s.adapter_here) + bytes_of(&s.adapter_adapted) + bytes_of(&s.adapter_context_dropped) + bytes_of(&s.adapter_unknown_tool) + bytes_of(&s.not_moved) + bytes_of(&s.not_moved_rules) + (shallow_tree(&s.events) + shallow_tree(&s.rungs)) as u64;
            r.entries(keys).bytes(bytes)
        }));
        let qjs_rt = Reading::new("hooks.quickjs.runtimes", "quickjs.rs:LIVE", "hooks.rulehost.memory_bytes");
        let qjs_mod = Reading::new("hooks.quickjs.modules", "quickjs.rs:QuickJsEngine::modules", "rules/*.ts compiled modules");
        if over_budget() {
            out.push(qjs_rt.skipped(Skip::OverBudget));
            out.push(qjs_mod.skipped(Skip::OverBudget));
        } else {
            let qjs = self.host.engine_heap_census();
            if qjs.skipped {
                out.push(qjs_rt.skipped(Skip::Busy));
                out.push(qjs_mod.skipped(Skip::Busy));
            } else {
                let mut rt = qjs_rt.entries(qjs.runtimes).bytes(qjs.total_bytes);
                if qjs.bound_bytes > 0 {
                    rt = rt.bound_bytes(qjs.bound_bytes);
                }
                out.push(rt);
                out.push(qjs_mod.entries(qjs.modules).bytes(qjs.module_bytes));
            }
        }
        out.push(
            Reading::new(
                "hooks.afterfx.compact_index",
                "duty.rs:HooksDuty::afterfx_last",
                "COMPACT_INDEX_MAX_BYTES (16 MiB) write-through after-effects.jsonl compaction index",
            )
            .bound(crate::settle::afterfx::COMPACT_INDEX_MAX_ENTRIES)
            .bound_bytes(crate::settle::afterfx::COMPACT_INDEX_MAX_BYTES as u64)
            .read(&self.afterfx_last, |r, map| {
                let entries: usize = map.values().map(|wm| wm.compact_index.entry_count()).sum();
                let bytes: usize = map.values().map(|wm| wm.compact_index.approx_bytes()).sum();
                r.entries(entries).bytes(bytes as u64)
            }),
        );
        out.push(crate::facts::mood::seats_census_reading());
        out
    }

    fn number(&self) -> u8 {
        6
    }

    fn ops(&self) -> &[&'static str] {
        &HOOKS_OPS
    }

    fn verbs(&self) -> &[&'static str] {
        &crate::verbs::VERBS
    }

    /// `fleet friction record` reads the ONE caller-env name that can name an agent inside the caller's session: `FLEET_HELPER_AGENT`, the mark a headless helper's own start carries (fleetd-seats launch_headless_helper; the hooks duty already promotes it to `agent_id` on hook calls).
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] {
        let words = fleetd_infra::duty::words(request).unwrap_or_default();
        match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
            (Some("friction"), Some("record")) => &["FLEET_HELPER_AGENT"],
            _ => &[],
        }
    }

    fn call(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        match call.op {
            "hook.policy" => self.handle_policy(call),
            "hook.after" => self.handle_after(call),
            "hook.stats" => self.handle_stats(),
            "relevance.score" => self.handle_relevance_score(call),
            WORDS_OP => self.handle_words(call),
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    fn settled(&self, token: &str, delivered: bool) {
        let staged = {
            let mut held = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            held.iter().position(|entry| entry.0 == token).and_then(|at| held.remove(at))
        };
        let Some((_, settlement, seat, refused, afterfx_key, hint)) = staged else {
            self.settle_journaled(token, delivered);
            self.maybe_drain_afterfx();
            return;
        };
        // What one response holds is settled by that response, before the logical call's once-only after-work.
        crate::settle::answered(&self.record_env(), &settlement, delivered, self.config.fold_wait);
        drop(hint); // The ledger is visible before another answer can reserve this hint.
        if delivered {
            // Delivery is known: the journal row is now the drain's to judge alongside this settle —
            // `settle_delivered` claims the key's apply slot or waits out a drain already holding it.
            if let Some(key) = &afterfx_key {
                self.unstage_afterfx(key);
            }
            self.settle_delivered(&settlement, token, seat.as_deref(), refused.as_deref());
        } else {
            // KNOWN-undelivered: terminal `drop`, never replayed — only a crash's unknown delivery replays. The `drop` mark
            // lands BEFORE the staged hold lifts, so a drain never sees the row open and unmarked.
            let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
            if self.journal_on() {
                let _ = self.mark_afterfx(&self.journal_root(), &key, token, "drop", Some("answer never written"));
            }
            if let Some(key) = &afterfx_key {
                self.unstage_afterfx(key);
            }
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_dropped += 1;
        }
        self.maybe_drain_afterfx();
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        match op {
            "hook.after" => Some(writes_hook_after),
            "hook.policy" => Some(writes_hook_policy),
            // `fleet hooks` only reads (status, latency, unanswered); `fleet friction record` counts.
            WORDS_OP => Some(words_write),
            _ => None,
        }
    }

    fn closing(&self, deadline: Instant) {
        self.snapshot_clock.seal(deadline);
    }

    fn stop(&self) {
        let verdict = self.snapshot_clock.drain();
        if verdict != "drained" {
            let alive = self.snapshot_clock.alive();
            eprintln!(
                "fleetd: stop: rulehost publisher {verdict} at close (still running: {}); quiescence not certified",
                if alive.is_empty() { "none".to_owned() } else { alive.join(", ") }
            );
        }
        self.after_pool.shutdown();
        self.afterfx_syncer.shutdown(Duration::from_secs(5));
    }

    fn warm(&self) -> bool {
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let _ = self.friction_tick(now);
        // The hub-cost trap folder lives under the hook chain's state root (`hubcost.trap_env` hands the rule
        // `ChainConfig::state_root`, `<global>/.state/hooks` by default; the trap effect writes
        // `<that>/.state/hub-cost/scripts/<id>.sh`). The front's own state root (`fleetd-front`) is a different folder:
        // pruning it left the live trap folder untouched. Both bounds are settings; one pass is bounded
        // (hubcost::PRUNE_BATCH).
        let trap_root = &self.host.config().state_root;
        let settings = self.host.live_settings();
        let _ = crate::hubcost::sweep_with_settings(trap_root, &settings);
        let _ = crate::hubcost::prune_scripts_with_settings(trap_root, &settings, now);
        if let Some(extra) = self.state_root.as_deref() {
            if extra != trap_root {
                let _ = crate::hubcost::sweep_with_settings(extra, &settings);
                let _ = crate::hubcost::prune_scripts_with_settings(extra, &settings, now);
            }
        }
        true
    }
}

/// `cli.run`'s classifier for this duty's verbs: `fleet friction record` writes the caller's ledger row and latch; `fleet
/// hooks` and the friction census write nothing.
fn words_write(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    words.first().map(String::as_str) == Some("friction")
        && words.get(1).map(String::as_str) == Some("record")
        && !crate::verbs::asks_help(&words[1..])
}

fn as_help(words: &[String], answer: fleetd_infra::duty::CliAnswer) -> fleetd_infra::duty::CliAnswer {
    answer.as_help(words)
}

fn process_started() -> Option<f64> {
    fleetd_infra::proc::process_started_epoch()
}

pub(crate) fn process_age_s() -> Option<f64> {
    fleetd_infra::proc::process_age_secs()
}

/// What a policy call carries to its settlement besides the answer: the Stop's reads record, the caller's declared seat
/// and the chat store its facts read ([`Settlement`]).
#[derive(Default)]
pub(crate) struct Carried {
    hint: Option<crate::settle::prompt::HintReservation>,
    reads: Option<Arc<crate::settle::stopreads::ReadsRec>>,
    chat_name: Option<String>,
    chat_dir: Option<std::path::PathBuf>,
    /// A Stop's rule notes held for the seat's next answer that carries notes (crate::turnnote); empty elsewhere.
    held_notes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::duty::Roster;
    use std::sync::Arc;

    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    #[test]
    fn commit_policy_skips_observer_when_call_deadline_is_zero() {
        let root = std::env::temp_dir().join(format!("g5-observe-deadline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_obs = Arc::clone(&hits);
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default())
            .unwrap()
            .with_observer(Arc::new(move |_| {
                hits_obs.fetch_add(1, Ordering::SeqCst);
            }));

        let mut req = Map::new();
        req.insert("event".into(), json!("PreToolUse"));
        req.insert("env".into(), json!({"FLEET_CHAT_NAME": "seat-a"}));
        let expired = DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() - Duration::from_secs(1),
        };
        let token = duty.commit_policy(
            &expired,
            Event::PreToolUse,
            Object::new().into(),
            Some("seat-a"),
            "call-expired".into(),
            "",
            "",
            0,
            false,
            Vec::new(),
            crate::settle::friction::Tally::default(),
            Carried::default(),
        );
        assert!(token.is_none(), "expired call stages no settlement");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "expired call must not invoke observer");

        // Also check end-to-end call with an already-expired deadline returns hook_deadline and does not observe.
        let err = duty.call(&expired).unwrap_err();
        assert_eq!(err.reason, "hook_deadline");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Live deadline DOES observe and stage.
        let live = DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let token = duty.commit_policy(
            &live,
            Event::PreToolUse,
            Object::new().into(),
            Some("seat-a"),
            "call-live".into(),
            "",
            "",
            0,
            false,
            Vec::new(),
            crate::settle::friction::Tally::default(),
            Carried::default(),
        );
        assert!(token.is_some(), "live call stages settlement");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "live call invokes observer once");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hook_stats_exposes_exact_non_null_heap_census_for_quickjs_and_caches() {
        let root = std::env::temp_dir().join(format!("g5-hooks-heap-census-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::create_dir_all(root.join("state/.state")).unwrap();
        std::fs::create_dir_all(root.join("release/rules")).unwrap();
        std::fs::create_dir_all(root.join("release/fleetd")).unwrap();
        std::fs::write(
            root.join("rules/alloc_census.ts"),
            r#"
export const descriptor = {
  id: "alloc-census",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: [],
  effects: [],
};
const retained: string[] = [];
export function judge(_call: any, _host: any) {
  retained.push("x".repeat(262144));
  return { kind: "abstain" };
}
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("state/.state/owner-decisions.jsonl"),
            "{\"id\":\"card1\",\"kind\":\"decision\",\"status\":\"open\",\"asker\":\"lead\",\"title\":\"decide cache bound?\",\"context\":\"heap census accounting\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/.state/owner-words.jsonl"),
            "{\"id\":\"w1\",\"text\":\"keep every cache bounded and censused with exact bytes\"}\n",
        )
        .unwrap();
        for catalog in ["defaults.json", "fab-defaults.json"] {
            std::fs::write(root.join("release/fleetd").join(catalog), "{\"keys\":{\"synthetic.census_key\":{}}}").unwrap();
        }

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["alloc-census".into()];
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let req: Map<String, Value> = json!({
            "event": "PreToolUse",
            "payload": {
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "cwd": "/",
                "tool_input": { "command": "echo hi" }
            },
            "env": { "FLEET_CHAT_NAME": "seat-a" }
        })
        .as_object()
        .unwrap()
        .clone();
        let run_policy = |duty: &HooksDuty| {
            let call = DutyCall {
                op: "hook.policy",
                request: &req,
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            };
            duty.call(&call).unwrap()
        };
        let _ = run_policy(&duty);

        // Populate disjoint caches: ownerask folds+index, mood, fallback, state_claim.
        let mut oa_settings = std::collections::BTreeMap::new();
        oa_settings.insert("owner_asks.enabled".into(), json!(true));
        oa_settings.insert("owner_asks.ask_pattern".into(), json!(r"\?"));
        oa_settings.insert("owner_asks.stale_days".into(), json!(7.0));
        oa_settings.insert("owner_asks.match_min_idf".into(), json!(0.1));
        oa_settings.insert("owner_asks.match_min_shared".into(), json!(1));
        oa_settings.insert(
            "quote_check.record_file".into(),
            json!(root.join("state/.state/owner-words.jsonl").to_string_lossy()),
        );
        let _ = crate::settle::ownerask::build_ownerask_doc(
            &root.join("state/.state"),
            &oa_settings,
            "lead",
            1_700_000_000.0,
            None,
            None,
        );
        let _ = crate::settle::ownerask::oa_index(&oa_settings, &root.join("state/.state"), None);
        crate::facts::mood::note_measured_mood(
            &root,
            &std::collections::BTreeMap::new(),
            "seat-census-1",
            "PreToolUse",
            Some("[fleet test-guard] refused"),
            "call-census-1",
            1_700_000_000.0,
        );
        let _ = crate::powercompact::fallback::publish_pointer(
            &root.join("carry"),
            "sess-census-1",
            "rules body",
            crate::powercompact::fallback::rules_generation(),
        );
        let mut env_sc = std::collections::BTreeMap::new();
        env_sc.insert(
            "FLEET_RELEASE_ROOT".into(),
            root.join("release").to_string_lossy().into_owned(),
        );
        let sc_payload = Map::new();
        let sc_scalars = crate::facts::Scalars::from_payload_with_seat(Event::PreToolUse, &sc_payload, sc_payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        let sc_ctx = crate::facts::LiveFactContext::new(
            root.clone(),
            root.join("state"),
            sc_scalars,
            sc_payload,
            env_sc,
            std::collections::BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );
        let _ = (crate::facts::state_claim::READERS[0].1)(
            &sc_ctx,
            &json!({"read": "exists", "subject": "synthetic.census_key"}),
        );

        let stats_call = DutyCall {
            op: "hook.stats",
            request: &Map::new(),
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        // Retry briefly if a sibling parallel test holds a process-global cache lock (`skipped: true`).
        let settled_stats = |required: &[&str]| -> Value {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut spins = 0u32;
            loop {
                let s = duty.call(&stats_call).unwrap();
                let any_skipped = s.get("heap_census").and_then(Value::as_object).is_none_or(|c| {
                    required
                        .iter()
                        .any(|o| c.get(*o).and_then(|v| v.get("skipped")).and_then(Value::as_bool) == Some(true))
                });
                if !any_skipped {
                    return s;
                }
                assert!(
                    Instant::now() < deadline,
                    "hook.stats heap_census stayed skipped for {required:?}: {s}"
                );
                spins += 1;
                if spins < 8 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        };
        let stats1 = settled_stats(&["hooks.quickjs.runtimes"]);
        let census1 = stats1
            .get("heap_census")
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("hook.stats must expose heap_census object: {stats1}"));

        let qjs1 = census1
            .get("hooks.quickjs.runtimes")
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("missing hooks.quickjs.runtimes: {census1:?}"));
        let bytes1 = qjs1
            .get("bytes")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("hooks.quickjs.runtimes bytes must be non-null u64: {qjs1:?}"));
        let malloc1 = qjs1
            .get("malloc_size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        assert!(qjs1.get("entries").and_then(Value::as_u64).unwrap_or(0) >= 1, "{qjs1:?}");
        assert!(malloc1 >= 262_144, "QuickJS malloc_size must reflect 256 KiB retained allocation: {qjs1:?}");
        assert!(bytes1 >= malloc1, "{qjs1:?}");
        assert!(qjs1.get("bound_bytes").and_then(Value::as_u64).unwrap_or(0) >= (16 << 20), "{qjs1:?}");

        // Second call retains another 256 KiB in the kept QuickJS world -> census must grow accordingly.
        let _ = run_policy(&duty);
        let owners = [
            "hooks.quickjs.modules",
            "hooks.ownerask.folds",
            "hooks.ownerask.index",
            "hooks.mood.seats",
            "hooks.fallback.rules_written",
            "hooks.state_claim.release_names",
        ];
        let mut required2 = vec!["hooks.quickjs.runtimes"];
        required2.extend_from_slice(&owners);
        let stats2 = settled_stats(&required2);
        let census2 = stats2["heap_census"].as_object().unwrap();
        let malloc2 = census2["hooks.quickjs.runtimes"]["malloc_size"].as_u64().unwrap();
        assert!(
            malloc2 >= malloc1 + 262_144,
            "QuickJS malloc_size must track live heap growth: before={malloc1} after={malloc2}"
        );

        for owner in owners {
            let row = census2
                .get(owner)
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("missing {owner} in heap_census: {census2:?}"));
            let b = row
                .get("bytes")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| panic!("{owner} must report non-null bytes: {row:?}"));
            assert!(b > 0, "{owner} must report bytes > 0 after population: {row:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A hook client's births read is I/O on /proc, and every hook call shares the duty's stats lock: a slow read held
    /// under that lock makes every concurrent call (and hook.stats) wait behind it. Here the client's stat is a FIFO, so
    /// its read blocks until the test writes it; a concurrent call with no pid, and hook.stats, must answer meanwhile.
    #[test]
    fn a_slow_births_read_never_delays_a_concurrent_hook_answer() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(target_os = "macos")]
        const O_NONBLOCK: i32 = 0x0004;
        let root = std::env::temp_dir().join(format!("g5-births-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let proc = root.join("proc");
        std::fs::create_dir_all(proc.join("4242")).unwrap();
        let fifo = proc.join("4242").join("stat");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success(), "mkfifo");
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let mut duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();
        duty.proc_root = proc.clone();
        let duty = Arc::new(duty);
        let request = |pid: Option<u32>| {
            let mut req = Map::new();
            req.insert("event".into(), json!("PreToolUse"));
            req.insert("payload".into(), json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "cwd": "/tmp"}));
            req.insert("env".into(), json!({"FLEET_CHAT_NAME": "seat-a"}));
            if let Some(pid) = pid { req.insert("pid".into(), json!(pid)); }
            req
        };
        let answer = |duty: &HooksDuty, req: &Map<String, Value>| {
            duty.call(&DutyCall { op: "hook.policy", request: req, caller: None, roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(30) })
        };

        // Call A: its client's births read blocks on the FIFO.
        let slow = {
            let duty = Arc::clone(&duty);
            let req = request(Some(4242));
            std::thread::spawn(move || answer(&duty, &req).err().map(|r| r.reason))
        };
        // A is inside the read once the FIFO has a reader: until then a non-blocking writer open fails (ENXIO).
        let began = Instant::now();
        let mut writer = loop {
            match std::fs::OpenOptions::new().write(true).custom_flags(O_NONBLOCK).open(&fifo) {
                Ok(w) => break w,
                Err(_) if began.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!("the slow call never reached its births read: {e}"),
            }
        };

        // Call B (no pid) and hook.stats, while A's read is blocked.
        let (tx, rx) = std::sync::mpsc::channel();
        let quick = {
            let duty = Arc::clone(&duty);
            let req = request(None);
            std::thread::spawn(move || {
                let at = Instant::now();
                // An empty rules dir answers hook_unavailable: what is timed is that it answers, not what.
                let answered = answer(&duty, &req).err().map(|r| r.reason);
                let stats = duty.stats();
                let _ = tx.send((answered, at.elapsed(), stats["client_births"]["measured"].as_u64()));
            })
        };
        // Under the 30 s deadline of its own call, at which a B that waited would answer too.
        let waited = rx.recv_timeout(Duration::from_secs(20));
        // Release A whatever happened, so the test always ends.
        let stat = "4242 (fleetc) S 1 4242 4242 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
        writer.write_all(stat.as_bytes()).unwrap();
        drop(writer);
        let slow_answer = slow.join().unwrap();
        quick.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let (quick_answer, took, measured_meanwhile) = waited.expect("a concurrent hook call and hook.stats waited behind a slow births read");
        assert_eq!(quick_answer, slow_answer, "both calls answer alike; only the births read differs");
        assert!(took < Duration::from_secs(20), "the concurrent call took {took:?}");
        assert_eq!(measured_meanwhile, Some(0), "the slow call's reading is not in yet while its read blocks");
        assert_eq!(duty.stats()["client_births"]["measured"].as_u64(), Some(1), "the slow call's reading counts once it is read");
    }

    #[test]
    fn deadline_for_caps_huge_finite_floats_without_panicking() {
        let mut cfg = HooksDutyConfig {
            default_deadline_s: f64::MAX,
            ..HooksDutyConfig::default()
        };
        assert_eq!(cfg.deadline_for(Event::PreToolUse), Duration::from_secs(3_153_600_000));
        cfg.event_deadlines_s.insert("PreToolUse".to_owned(), 1e30);
        assert_eq!(cfg.deadline_for(Event::PreToolUse), Duration::from_secs(3_153_600_000));
        cfg.event_deadlines_s.insert("PreToolUse".to_owned(), f64::NAN);
        cfg.default_deadline_s = -5.0;
        assert_eq!(
            cfg.deadline_for(Event::PreToolUse),
            Duration::from_secs_f64(DEFAULT_EVENT_DEADLINE_SECS) // duration-secs-f64-allow: compile-time constant DEFAULT_EVENT_DEADLINE_SECS
        );
    }

    #[test]
    fn duty_and_crate_heap_census_wire_quickjs_mood_ownerask_refocus_and_ownerwords() {
        use fleetd_infra::duty::Duty;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "g5-hooks-g2-p7f-census-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::create_dir_all(root.join("state/.state")).unwrap();

        std::fs::write(
            root.join("rules/census_wire.ts"),
            r#"
export const descriptor = {
  id: "census-wire",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: [],
  effects: [],
};
const retained: string[] = [];
export function judge(_call: any, _host: any) {
  retained.push("q".repeat(131072));
  return { kind: "abstain" };
}
"#,
        )
        .unwrap();
        let words_path = root.join("state/.state/owner-words.jsonl");
        std::fs::write(
            &words_path,
            "{\"id\":\"ow-p7f-1\",\"at\":\"2026-12-14T00:00:00Z\",\"seat\":\"seat-a\",\"session\":\"sess-a\",\"text\":\"keep every long lived cache measured in the process heap census with bounded bytes\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/.state/owner-words.directives.jsonl"),
            "{\"act\":\"bind\",\"session\":\"sess-a\",\"seat\":\"seat-a\"}\n{\"act\":\"slug\",\"id\":\"ow-p7f-1\",\"slug\":\"census-wire\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/.state/owner-decisions.jsonl"),
            "{\"id\":\"card-p7f\",\"kind\":\"decision\",\"status\":\"open\",\"asker\":\"lead\",\"title\":\"wire census bytes?\",\"context\":\"heap census visibility\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("follow.jsonl"),
            "{\"id\":\"task/p7f-1\",\"kind\":\"task\",\"state\":\"in_progress\",\"owner\":\"seat-a\",\"priority\":\"P0\",\"title\":\"wire heap census caches\",\"ts\":\"2026-12-14T00:00:00Z\",\"at\":1765670400.0,\"created\":1765670400.0,\"ev\":\"add\",\"by\":\"tester\"}\n",
        )
        .unwrap();

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["census-wire".into()];
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let req: Map<String, Value> = json!({
            "event": "PreToolUse",
            "payload": {
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "cwd": "/",
                "tool_input": { "command": "echo census" }
            },
            "env": { "FLEET_CHAT_NAME": "seat-a" }
        })
        .as_object()
        .unwrap()
        .clone();
        let policy_call = DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let _ = duty.call(&policy_call).unwrap();

        // Populate ownerask folds + index.
        let mut oa_settings = std::collections::BTreeMap::new();
        oa_settings.insert("owner_asks.enabled".into(), json!(true));
        oa_settings.insert("owner_asks.ask_pattern".into(), json!(r"\?"));
        oa_settings.insert("owner_asks.stale_days".into(), json!(7.0));
        oa_settings.insert("owner_asks.match_min_idf".into(), json!(0.1));
        oa_settings.insert("owner_asks.match_min_shared".into(), json!(1));
        oa_settings.insert(
            "quote_check.record_file".into(),
            json!(words_path.to_string_lossy()),
        );
        let _ = crate::settle::ownerask::build_ownerask_doc(
            &root.join("state/.state"),
            &oa_settings,
            "lead",
            1_700_000_000.0,
            None,
            None,
        );
        let _ = crate::settle::ownerask::oa_index(&oa_settings, &root.join("state/.state"), None);

        // Populate mood seats cache.
        crate::facts::mood::note_measured_mood(
            &root,
            &std::collections::BTreeMap::new(),
            "seat-p7f-1",
            "PreToolUse",
            Some("[fleet test-guard] refused"),
            "call-p7f-1",
            1_700_000_000.0,
        );

        // Populate refocus_goal record cache and ownerwords index + acts caches via their live readers.
        let mut settings_map = std::collections::BTreeMap::new();
        settings_map.insert(
            "quote_check.record_file".into(),
            json!(words_path.to_string_lossy()),
        );
        settings_map.insert("refocus.every_turns".into(), json!(1));
        let mut fact_payload = Map::new();
        fact_payload.insert("session_id".into(), json!("sess-a"));
        let mut fact_env = std::collections::BTreeMap::new();
        fact_env.insert("FLEET_CHAT_NAME".into(), "seat-a".into());
        let scalars = crate::facts::Scalars::from_payload_with_seat(
            Event::UserPromptSubmit,
            &fact_payload,
            Some("seat-a"),
        );
        let ctx = crate::facts::LiveFactContext::new(
            root.clone(),
            root.join("state"),
            scalars,
            fact_payload,
            fact_env,
            settings_map,
            crate::facts::FactCaps::default(),
            None,
        );
        let refocus_reader = crate::facts::seat::READERS
            .iter()
            .find(|(name, _)| *name == "refocus.turn")
            .expect("refocus.turn reader")
            .1;
        let _ = refocus_reader(&ctx, &json!([]));
        let _ = crate::facts::ownerwords::directives_prompt_lines(&ctx, Some("seat-a"));

        fn find<'a>(list: &'a [fleetd_infra::heap::Reading], owner: &str) -> &'a fleetd_infra::heap::Reading {
            list.iter()
                .find(|r| r.owner == owner)
                .unwrap_or_else(|| panic!("missing {owner} in census: {list:?}"))
        }

        // Retry briefly if a sibling test briefly holds a process-wide cache lock.
        let deadline = Instant::now() + Duration::from_secs(5);
        let (duty_readings, crate_readings) = loop {
            let d = duty.census();
            let c = crate::heap_census();
            let busy = d.iter().chain(c.iter()).any(|r| r.skipped.is_some());
            if !busy || Instant::now() >= deadline {
                break (d, c);
            }
            std::thread::sleep(Duration::from_millis(2));
        };

        for owner in [
            "hooks.quickjs.runtimes",
            "hooks.quickjs.modules",
            "hooks.mood.seats",
        ] {
            let r = find(&duty_readings, owner);
            assert!(
                r.bytes.is_some_and(|b| b > 0),
                "{owner} in HooksDuty::census must report bytes > 0: {r:?}"
            );
            assert!(
                r.entries >= 1,
                "{owner} in HooksDuty::census must report entries >= 1: {r:?}"
            );
        }
        assert!(
            find(&duty_readings, "hooks.quickjs.runtimes").bound_bytes.is_some_and(|b| b >= (16 << 20)),
            "hooks.quickjs.runtimes must report bound_bytes: {:?}",
            find(&duty_readings, "hooks.quickjs.runtimes")
        );
        assert_eq!(find(&duty_readings, "hooks.mood.seats").bound, Some(512));

        for (owner, min_bound) in [
            ("hooks.ownerask.folds", Some(16)),
            ("hooks.ownerask.index", Some(1)),
            ("hooks.refocus_goal.records", Some(8)),
            ("hooks.ownerwords.index", Some(16)),
            ("hooks.ownerwords.acts", Some(16)),
        ] {
            let r = find(&crate_readings, owner);
            assert!(
                r.bytes.is_some_and(|b| b > 0),
                "{owner} in fleetd_hooks::heap_census must report bytes > 0: {r:?}"
            );
            assert!(
                r.entries >= 1,
                "{owner} in fleetd_hooks::heap_census must report entries >= 1: {r:?}"
            );
            assert_eq!(r.bound, min_bound, "{owner} bound mismatch: {r:?}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_retained_journal_above_min_bytes_skips_zero_drop_rewrite_and_does_not_recompact_every_2s() {
        use std::os::unix::fs::MetadataExt as _;

        let root = std::env::temp_dir().join(format!("g5-afterfx-tooth1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let journal_root = duty.journal_root();
        let file = crate::settle::afterfx::path(&journal_root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let t0 = Instant::now();
        let e0 = 50_000.0;
        let mut buf = String::new();
        let mut idx = 0usize;
        let pad_why = "r".repeat(80);
        while buf.len() < (crate::settle::afterfx::COMPACT_MIN_BYTES as usize + 48 * 1024) {
            let at = e0 - 600.0 + (idx as f64) * 0.01;
            let row = json!({
                "op": "done",
                "k": format!("tooth1_{idx:05}"),
                "t": format!("t{idx}"),
                "why": pad_why,
                "at": at,
            });
            buf.push_str(&row.to_string());
            buf.push('\n');
            idx += 1;
        }
        std::fs::write(&file, &buf).unwrap();
        let ino_before = std::fs::metadata(&file).unwrap().ino();
        let len_before = std::fs::metadata(&file).unwrap().len();

        // First tick: inspects once, finds 0 droppable rows, skips replace_atomic, seeds watermark.
        duty.maybe_drain_afterfx_at(t0, e0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0, "0 droppable rows must write 0 bytes");
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), 0, "no retry owed -> no scan");
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), ino_before);
        assert_eq!(std::fs::metadata(&file).unwrap().len(), len_before);

        // Subsequent 2s ticks and even 60s/300s ticks: still 0 rewrites and 0 scans.
        for secs in [2u64, 4, 6, 8, 60, 300] {
            duty.maybe_drain_afterfx_at(t0 + Duration::from_secs(secs), e0 + secs as f64);
        }
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), 0);
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), ino_before);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_compacts_after_new_bytes_past_interval_and_reaps_expired_rows_on_sweep() {
        let root = std::env::temp_dir().join(format!("g5-afterfx-tooth2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let journal_root = duty.journal_root();
        let file = crate::settle::afterfx::path(&journal_root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let t0 = Instant::now();
        let e0 = 60_000.0;
        let mut buf = String::new();
        let mut initial_rows = 0usize;
        let pad_old = "o".repeat(80);
        while buf.len() < (crate::settle::afterfx::COMPACT_MIN_BYTES as usize + 32 * 1024) {
            let at = e0 - 1200.0 + (initial_rows as f64) * 0.01;
            let row = json!({
                "op": "done",
                "k": format!("old_{initial_rows:05}"),
                "t": format!("t{initial_rows}"),
                "why": pad_old,
                "at": at,
            });
            buf.push_str(&row.to_string());
            buf.push('\n');
            initial_rows += 1;
        }
        std::fs::write(&file, &buf).unwrap();

        // Seed watermark at t0 (zero-drop skip).
        duty.maybe_drain_afterfx_at(t0, e0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0);

        // Append >= COMPACT_MIN_BYTES of superseded pending+done rows.
        let mut extra = String::new();
        let mut dup = 0usize;
        let pad_churn = "p".repeat(120);
        while extra.len() < (crate::settle::afterfx::COMPACT_MIN_BYTES as usize + 16 * 1024) {
            let at = e0 + 10.0;
            let k = format!("churn_{dup:05}");
            let t = format!("tc{dup}");
            let p_row = json!({"op": "pending", "k": k, "t": t, "pad": pad_churn, "at": at});
            let d_row = json!({"op": "done", "k": k, "t": t, "at": at});
            extra.push_str(&p_row.to_string());
            extra.push('\n');
            extra.push_str(&d_row.to_string());
            extra.push('\n');
            dup += 1;
        }
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(extra.as_bytes()).unwrap();
        }
        let grown_len = std::fs::metadata(&file).unwrap().len();

        // Inside COMPACT_MIN_INTERVAL (+10s): must NOT compact yet.
        // Note: simulate self-tracked bytes so external_growth does not trigger a scan here;
        // we are specifically testing compaction cadence.
        {
            let mut last = duty.afterfx_last.lock().unwrap();
            let wm = last.get_mut(&journal_root).unwrap();
            wm.tracked_bytes = grown_len;
        }
        duty.maybe_drain_afterfx_at(t0 + Duration::from_secs(10), e0 + 10.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0, "must wait for COMPACT_MIN_INTERVAL");

        // Once COMPACT_MIN_INTERVAL (+60s) elapses: compaction runs and drops superseded pending rows.
        let t1 = t0 + crate::settle::afterfx::COMPACT_MIN_INTERVAL;
        let e1 = e0 + 60.0;
        duty.maybe_drain_afterfx_at(t1, e1);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 1, "growth past interval must compact");
        let after_growth_len = std::fs::metadata(&file).unwrap().len();
        assert!(after_growth_len < grown_len, "compaction must shrink superseded pending bytes");

        // 2s later: must NOT re-compact.
        duty.maybe_drain_afterfx_at(t1 + Duration::from_secs(2), e1 + 2.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 1);

        // Periodic retention sweep with 0 new bytes once initial rows age past retain_s (3600s)
        // and COMPACT_MAX_INTERVAL (300s) elapses: compaction runs and reaps expired >1h rows.
        let wait_expire = Duration::from_secs(2500); // e0-1200 -> age at e1+2500 is 3760 > 3600
        let t2 = t1 + wait_expire;
        let e2 = e1 + wait_expire.as_secs_f64();
        duty.maybe_drain_afterfx_at(t2, e2);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 2, "expiry sweep must run");
        let sc = crate::settle::afterfx::scan(&journal_root);
        assert!(!sc.keys.contains_key("old_00000"), "expired >1h rows must be reaped");
        assert!(sc.keys.contains_key("churn_00000"), "non-expired churn rows must survive");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_failing_retry_backs_off_without_2s_scans_while_new_pending_drains_promptly() {
        let root = std::env::temp_dir().join(format!("g5-afterfx-tooth3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        // Rule that emits a `probe.fx` after-effect on `PostToolUse` (targets hook-events.jsonl);
        // `PreToolUse` calls abstain with no failing effect and settle cleanly via self-appends.
        std::fs::write(
            root.join("rules/fxprobe.ts"),
            r#"
export const descriptor = {
  id: "fxprobe",
  phase: "judge",
  cost: "cheap",
  events: ["PostToolUse"],
  facts: [],
  effects: ["record_event"],
};
export function judge(_facts: any, _host: any) {
  return { kind: "abstain", effects: [{ op: "record_event", args: { name: "probe.fx" } }] };
}
"#,
        )
        .unwrap();

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["fxprobe".into()];
        chain.environ.insert("HOME".into(), root.to_string_lossy().into_owned());
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        // Block `<state>/.state/hook-events.jsonl` by making it a directory so `probe.fx` fails Transient.
        let blocker = duty.journal_root().join(".state/hook-events.jsonl");
        std::fs::create_dir_all(&blocker).unwrap();

        let run_event = |event: &str, tool_use_id: &str| {
            let mut req = Map::new();
            req.insert("event".into(), json!(event));
            req.insert(
                "payload".into(),
                json!({
                    "hook_event_name": event,
                    "session_id": "sess-tooth3",
                    "prompt_id": "turn-1",
                    "tool_use_id": tool_use_id,
                    "tool_name": "Read",
                    "tool_input": {"file_path": "/tmp/t3.txt"},
                    "tool_response": {"type": "text"},
                    "cwd": "/tmp"
                }),
            );
            let ans = duty
                .call(&DutyCall {
                    op: "hook.policy",
                    request: &req,
                    caller: None,
                    roster: &NoRoster,
                    deadline: Instant::now() + Duration::from_secs(10),
                })
                .unwrap();
            let token = ans[SETTLE].as_str().unwrap().to_string();
            duty.settled(&token, true);
        };

        // Trigger 1 failing settle: arms retry_owed == 1 and retry backoff (15s).
        run_event("PostToolUse", "fail-one");
        assert_eq!(duty.afterfx_retry_owed.load(Ordering::Relaxed), 1);
        let scans_after_fail = duty.afterfx_scans.load(Ordering::Relaxed);
        let base_t = Instant::now();
        let base_e = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(100_000.0);

        // Advance in 2s ticks inside backoff (+2s .. +10s): ZERO full-journal scans!
        for secs in [2u64, 4, 6, 8, 10] {
            duty.maybe_drain_afterfx_at(base_t + Duration::from_secs(secs), base_e + secs as f64);
        }
        assert_eq!(
            duty.afterfx_scans.load(Ordering::Relaxed),
            scans_after_fail,
            "failing retry in backoff must NOT re-scan journal every 2s"
        );

        // Normal succeeding live calls append pending+done via duty itself: still must NOT trigger scans!
        run_event("PreToolUse", "ok-normal-1");
        duty.maybe_drain_afterfx_at(base_t + Duration::from_secs(12), base_e + 12.0);
        assert_eq!(
            duty.afterfx_scans.load(Ordering::Relaxed),
            scans_after_fail,
            "normal live self-appends must NOT break retry backoff"
        );

        // Append a brand-new external pending settlement directly to after-effects.jsonl while
        // the failing row is still in backoff: must drain promptly on the next tick!
        let ext_settlement = Settlement {
            call_id: "PostToolUse:sess-tooth3:ext".into(),
            event: Event::PostToolUse,
            payload: Map::new().into(),
            action: String::new(),
            stderr: String::new(),
            exit: 0,
            denied: false,
            at: base_e + 14.0,
            after: Vec::new(),
            friction: Default::default(),
            reads: None,
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };
        assert!(crate::settle::afterfx::journal(
            &duty.journal_root(),
            "k_external_pending",
            "tok_ext",
            &ext_settlement
        ));
        // Still inside backoff if we re-check at +14s -> tick at +16s? Let's ensure next_retry_at is
        // still in the future (+10s from now) so ONLY external_growth can fire the drain!
        let drain_t = base_t + Duration::from_secs(14);
        {
            let mut last = duty.afterfx_last.lock().unwrap();
            let wm = last.get_mut(&duty.journal_root()).unwrap();
            wm.last_drain = Some(drain_t - AFTERFX_DRAIN_INTERVAL);
            wm.next_retry_at = Some(drain_t + Duration::from_secs(60));
        }
        duty.maybe_drain_afterfx_at(drain_t, base_e + 14.0);
        assert_eq!(
            duty.afterfx_scans.load(Ordering::Relaxed),
            scans_after_fail + 1,
            "newly appended external pending row must trigger prompt drain"
        );
        let sc = crate::settle::afterfx::scan(&duty.journal_root());
        assert_eq!(
            sc.keys.get("k_external_pending").and_then(|s| s.terminal.as_deref()),
            Some("done"),
            "external pending row must be settled promptly"
        );

        // Lift the blocker and advance past retry backoff: failing row retries, succeeds, clears owed.
        std::fs::remove_dir(&blocker).unwrap();
        let retry_t = drain_t + crate::settle::afterfx::RETRY_MAX_BACKOFF + Duration::from_secs(1);
        duty.maybe_drain_afterfx_at(retry_t, base_e + 100.0);
        assert_eq!(duty.afterfx_retry_owed.load(Ordering::Relaxed), 0, "retry must succeed after backoff");
        assert!(blocker.is_file(), "hook-events.jsonl must receive the retried after-effect");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_compaction_settings_steer_hooks_duty_live() {
        let root = std::env::temp_dir().join(format!("g5-afterfx-settings-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let write_settings = |min_bytes: u64, min_interval_s: u64, burst_bytes: u64, max_interval_s: u64| {
            let tmp_path = root.join("settings.json.tmp");
            std::fs::write(
                &tmp_path,
                json!({
                    crate::settle::afterfx::COMPACT_MIN_BYTES_KEY: min_bytes,
                    crate::settle::afterfx::COMPACT_MIN_INTERVAL_KEY: min_interval_s,
                    crate::settle::afterfx::COMPACT_BURST_BYTES_KEY: burst_bytes,
                    crate::settle::afterfx::COMPACT_MAX_INTERVAL_KEY: max_interval_s,
                })
                .to_string(),
            )
            .unwrap();
            std::fs::rename(&tmp_path, root.join("settings.json")).unwrap();
        };
        // Custom small thresholds: 8 KiB min_bytes, 10 s min_interval, 32 KiB burst, 20 s max_interval.
        write_settings(8 * 1024, 10, 32 * 1024, 20);

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let journal_root = duty.journal_root();
        let file = crate::settle::afterfx::path(&journal_root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let t0 = Instant::now();
        let e0 = 80_000.0;
        let pad_init = "i".repeat(80);
        let mut buf = String::new();
        let mut idx = 0usize;
        // ~10 KiB initial journal: well under 256 KiB default, above custom 8 KiB min_bytes.
        while buf.len() < 10 * 1024 {
            let at = e0 - 3550.0 + (idx as f64) * 0.01;
            let row = json!({"op": "done", "k": format!("init_{idx:04}"), "t": format!("t{idx}"), "why": pad_init, "at": at});
            buf.push_str(&row.to_string());
            buf.push('\n');
            idx += 1;
        }
        std::fs::write(&file, &buf).unwrap();

        // Seed watermark at t0 (0 droppable -> zero-drop skip).
        duty.maybe_drain_afterfx_at(t0, e0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0);

        // Append ~9 KiB of superseded pending+done rows (> custom 8 KiB min_bytes, < 256 KiB default).
        let append_superseded = |prefix: &str, target_bytes: usize, at: f64| {
            let mut extra = String::new();
            let mut n = 0usize;
            let pad = "c".repeat(120);
            while extra.len() < target_bytes {
                let k = format!("{prefix}_{n:05}");
                let t = format!("t_{prefix}_{n}");
                extra.push_str(&json!({"op": "pending", "k": k, "t": t, "pad": pad, "at": at}).to_string());
                extra.push('\n');
                extra.push_str(&json!({"op": "done", "k": k, "t": t, "at": at}).to_string());
                extra.push('\n');
                n += 1;
            }
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(extra.as_bytes()).unwrap();
            let new_len = std::fs::metadata(&file).unwrap().len();
            let mut last = duty.afterfx_last.lock().unwrap();
            last.get_mut(&journal_root).unwrap().tracked_bytes = new_len;
        };

        append_superseded("g1", 9 * 1024, e0 + 5.0);
        // At +5 s (< custom 10 s min_interval): holds off.
        duty.maybe_drain_afterfx_at(t0 + Duration::from_secs(5), e0 + 5.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0, "must honor hooks.afterfx_compact_min_interval_s");
        // At +10 s (>= custom 10 s min_interval, well inside 60 s default): compacts!
        let t1 = t0 + Duration::from_secs(10);
        let e1 = e0 + 10.0;
        duty.maybe_drain_afterfx_at(t1, e1);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 1, "custom min_bytes + min_interval_s must compact at +10s");

        // Live-update settings.json: raise min_interval_s to 120 s, keep burst_bytes at 32 KiB.
        write_settings(8 * 1024, 120, 32 * 1024, 20);
        append_superseded("g2", 9 * 1024, e1 + 30.0);
        // At +30 s (< live 120 s min_interval): holds off!
        duty.maybe_drain_afterfx_at(t1 + Duration::from_secs(30), e1 + 30.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 1, "live-raised min_interval_s=120 must suppress compaction at +30s");

        // Append another ~36 KiB burst (> custom 32 KiB burst_bytes, far below 8 MiB default):
        // triggers early inside the 120 s min_interval!
        append_superseded("burst", 36 * 1024, e1 + 35.0);
        let t2 = t1 + Duration::from_secs(35);
        let e2 = e1 + 35.0;
        duty.maybe_drain_afterfx_at(t2, e2);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 2, "custom hooks.afterfx_compact_burst_bytes must trigger early inside min_interval");

        // Live-update max_interval_s=20, min_interval_s=10; initial rows were at e0-3550 so at
        // e2+20 = e0+65 they are 3615 s old (> 3600 s retain_s). Sweep fires at +20 s (not 300 s)!
        write_settings(8 * 1024, 10, 32 * 1024, 20);
        duty.maybe_drain_afterfx_at(t2 + Duration::from_secs(15), e2 + 15.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 2, "must wait for custom max_interval_s=20");
        duty.maybe_drain_afterfx_at(t2 + Duration::from_secs(20), e2 + 20.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 3, "custom hooks.afterfx_compact_max_interval_s=20 must reap expired rows");
        let sc = crate::settle::afterfx::scan(&journal_root);
        assert!(!sc.keys.contains_key("init_0000"), "expired initial rows must be reaped");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_retry_backoff_settings_steer_hooks_duty_live() {
        let root = std::env::temp_dir().join(format!("g5-afterfx-settings-backoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::write(
            root.join("rules/fxprobe.ts"),
            r#"
export const descriptor = {
  id: "fxprobe",
  phase: "judge",
  cost: "cheap",
  events: ["PostToolUse"],
  facts: [],
  effects: ["record_event"],
};
export function judge(_facts: any, _host: any) {
  return { kind: "abstain", effects: [{ op: "record_event", args: { name: "probe.fx" } }] };
}
"#,
        )
        .unwrap();
        let write_settings = |base_s: u64, max_s: u64| {
            let tmp_path = root.join("settings.json.tmp");
            std::fs::write(
                &tmp_path,
                json!({
                    crate::settle::afterfx::ATTEMPTS_KEY: 10,
                    crate::settle::afterfx::RETRY_BASE_BACKOFF_KEY: base_s,
                    crate::settle::afterfx::RETRY_MAX_BACKOFF_KEY: max_s,
                })
                .to_string(),
            )
            .unwrap();
            std::fs::rename(&tmp_path, root.join("settings.json")).unwrap();
        };
        // Short custom backoff: 4 s base, 8 s max (far below 15 s / 60 s defaults).
        write_settings(4, 8);

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["fxprobe".into()];
        chain.environ.insert("HOME".into(), root.to_string_lossy().into_owned());
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let blocker = duty.journal_root().join(".state/hook-events.jsonl");
        std::fs::create_dir_all(&blocker).unwrap();

        let mut req = Map::new();
        req.insert("event".into(), json!("PostToolUse"));
        req.insert(
            "payload".into(),
            json!({
                "hook_event_name": "PostToolUse",
                "session_id": "sess-backoff-setting",
                "prompt_id": "turn-1",
                "tool_use_id": "fail-b1",
                "tool_name": "Read",
                "tool_input": {"file_path": "/tmp/b1.txt"},
                "tool_response": {"type": "text"},
                "cwd": "/tmp"
            }),
        );
        let ans = duty
            .call(&DutyCall {
                op: "hook.policy",
                request: &req,
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            })
            .unwrap();
        duty.settled(ans[SETTLE].as_str().unwrap(), true);
        assert_eq!(duty.afterfx_retry_owed.load(Ordering::Relaxed), 1);

        let scans0 = duty.afterfx_scans.load(Ordering::Relaxed);
        let t0 = Instant::now();
        let e0 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(100_000.0);

        // At +2 s (< 4 s custom base): no scan.
        duty.maybe_drain_afterfx_at(t0 + Duration::from_secs(2), e0 + 2.0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0, "must wait for custom base backoff (4 s)");

        // At +5 s (>= 4 s custom base, well inside 15 s default): scans and doubles backoff to 8 s!
        let t1 = t0 + Duration::from_secs(5);
        let e1 = e0 + 5.0;
        duty.maybe_drain_afterfx_at(t1, e1);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 1, "custom 4 s base backoff must fire at +5 s");

        // At t1 + 6 s (< 8 s doubled backoff): no scan.
        duty.maybe_drain_afterfx_at(t1 + Duration::from_secs(6), e1 + 6.0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 1, "must hold during 8 s doubled backoff");

        // At t1 + 8 s (>= 8 s custom max, well inside 30 s default): scans and stays capped at 8 s!
        let t2 = t1 + Duration::from_secs(8);
        let e2 = e1 + 8.0;
        duty.maybe_drain_afterfx_at(t2, e2);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 2, "custom 8 s max backoff must cap doubling");

        // Live-update settings.json with inverted bounds (base=25 s, max=10 s -> clamped to 25 s):
        // next drain at t2 + 8 s picks up the live policy and schedules +25 s backoff!
        write_settings(25, 10);
        let t3 = t2 + Duration::from_secs(8);
        let e3 = e2 + 8.0;
        duty.maybe_drain_afterfx_at(t3, e3);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 3);

        // At t3 + 12 s (< live 25 s clamped backoff): no scan.
        duty.maybe_drain_afterfx_at(t3 + Duration::from_secs(12), e3 + 12.0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 3, "live-raised base=25 (clamped max>=base) must hold at +12 s");

        // Lift blocker and advance to t3 + 25 s: scans and settles!
        std::fs::remove_dir(&blocker).unwrap();
        duty.maybe_drain_afterfx_at(t3 + Duration::from_secs(25), e3 + 25.0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 4);
        assert_eq!(duty.afterfx_retry_owed.load(Ordering::Relaxed), 0);
        assert!(blocker.is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn process_started_and_age_read_via_infra() {
        let age = process_age_s().expect("process_age_s reads");
        assert!(age.is_finite() && (0.0..86_400.0).contains(&age), "unexpected age: {age}");
        let started = process_started().expect("process_started reads");
        let now = UtcTimestamp::now().expect("now").as_unix_f64();
        assert!(
            started.is_finite() && started > 1_700_000_000.0 && started <= now + 1.0,
            "unexpected started: {started} vs now {now}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn afterfx_steady_state_compaction_rchar_stays_bounded_with_parity_and_invalidation() {
        fn thread_rchar() -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|line| line.strip_prefix("rchar:"))
                .and_then(|v| v.trim().parse().ok())
                .expect("rchar field")
        }

        let root = std::env::temp_dir().join(format!(
            "g5-afterfx-compaction-rchar-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({
                crate::settle::afterfx::COMPACT_MIN_BYTES_KEY: 16 * 1024,
                crate::settle::afterfx::COMPACT_MIN_INTERVAL_KEY: 60,
                crate::settle::afterfx::COMPACT_BURST_BYTES_KEY: 512 * 1024,
                crate::settle::afterfx::COMPACT_MAX_INTERVAL_KEY: 300,
            })
            .to_string(),
        )
        .unwrap();

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let journal_root = duty.journal_root();
        let file = crate::settle::afterfx::path(&journal_root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let now_epoch = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(1_800_000_000.0);
        let t0 = Instant::now();
        let pad_why = "w".repeat(120);
        let mut seed = String::with_capacity(3 * 1024 * 1024 + 65536);
        let mut idx = 0usize;
        while seed.len() < 3 * 1024 * 1024 {
            let at = now_epoch - 600.0 + (idx as f64) * 0.001;
            seed.push_str(
                &json!({
                    "op": "done",
                    "k": format!("seed_{idx:05}"),
                    "t": format!("t_seed_{idx:05}"),
                    "why": pad_why,
                    "at": at
                })
                .to_string(),
            );
            seed.push('\n');
            idx += 1;
        }
        std::fs::write(&file, &seed).unwrap();

        // Cold pass: seeds watermark (and compaction index once cured).
        duty.maybe_drain_afterfx_at(t0, now_epoch);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0);

        let make_settlement = |cid: &str, payload_blob: &str, at: f64| crate::settle::Settlement {
            call_id: cid.to_string(),
            event: Event::PostToolUse,
            payload: serde_json::json!({
                "tool_name": "Bash",
                "tool_response": payload_blob,
            })
            .as_object()
            .cloned()
            .unwrap()
            .into(),
            action: String::new(),
            stderr: String::new(),
            exit: 0,
            denied: false,
            at,
            after: Vec::new(),
            friction: Default::default(),
            reads: None,
            chat_name: Some("seat-rchar".into()),
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };

        let small_blob = "x".repeat(4096);
        let burst_blob = "B".repeat(700 * 1024);

        let r0 = thread_rchar();
        let mut t = t0;
        let mut ep = now_epoch;
        for cycle in 0..6usize {
            if cycle == 2 {
                // Burst cycle: one huge >64 KiB pending payload followed immediately by done,
                // triggering burst_cap compaction inside min_interval_s.
                t += Duration::from_secs(5);
                ep += 5.0;
                for j in 0..10usize {
                    let k = format!("burst_{cycle}_{j}");
                    let tok = format!("tok_{k}");
                    let s = make_settlement(&k, &burst_blob, ep);
                    assert!(duty.journal_afterfx(&journal_root, &k, &tok, &s));
                    assert!(duty.mark_afterfx(&journal_root, &k, &tok, "done", None));
                }
            } else {
                // Periodic growth cycle: >50% of 3 MiB retained baseline (capped at 512 KiB burst_bytes).
                t += Duration::from_secs(65);
                ep += 65.0;
                for j in 0..140usize {
                    let k = format!("steady_{cycle}_{j}");
                    let tok = format!("tok_{k}");
                    let s = make_settlement(&k, &small_blob, ep);
                    assert!(duty.journal_afterfx(&journal_root, &k, &tok, &s));
                    assert!(duty.mark_afterfx(&journal_root, &k, &tok, "done", None));
                }
            }
            duty.maybe_drain_afterfx_at(t, ep);
        }
        let warm_rchar = thread_rchar().saturating_sub(r0);
        assert_eq!(
            duty.afterfx_compacts.load(Ordering::Relaxed),
            6,
            "all 6 cycles must compact after-effects.jsonl"
        );
        assert!(
            warm_rchar < 64 * 1024,
            "6 warm steady+burst after-effects.jsonl compactions over 3 MiB retained journal read {warm_rchar} B (expected < 64 KiB)"
        );

        // Verify parity: all seeded + steady + burst keys survived as terminal `done` and zero remain open.
        let sc = crate::settle::afterfx::scan(&journal_root);
        assert!(sc.open.is_empty(), "expected 0 open keys after compaction: {:?}", sc.open);
        assert_eq!(sc.keys.get("seed_00000").and_then(|s| s.terminal.as_deref()), Some("done"));
        assert_eq!(sc.keys.get("burst_2_9").and_then(|s| s.terminal.as_deref()), Some("done"));
        assert_eq!(sc.keys.get("steady_5_139").and_then(|s| s.terminal.as_deref()), Some("done"));

        // External append must be preserved on next compaction (invalidates/tails index safely).
        let ext_k = "external_done_key";
        assert!(crate::settle::afterfx::mark(&journal_root, ext_k, "tok_ext", "done", None));
        t += Duration::from_secs(65);
        ep += 65.0;
        for j in 0..140usize {
            let k = format!("post_ext_{j}");
            let tok = format!("tok_{k}");
            let s = make_settlement(&k, &small_blob, ep);
            assert!(duty.journal_afterfx(&journal_root, &k, &tok, &s));
            assert!(duty.mark_afterfx(&journal_root, &k, &tok, "done", None));
        }
        duty.maybe_drain_afterfx_at(t, ep);
        let sc_ext = crate::settle::afterfx::scan(&journal_root);
        assert_eq!(
            sc_ext.keys.get(ext_k).and_then(|s| s.terminal.as_deref()),
            Some("done"),
            "external append must survive compaction without loss"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn after_done_and_after_seen_rings_are_idempotent_and_fifo_bounded() {
        let root = std::env::temp_dir().join(format!(
            "hooks-ringset-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut duty = crate::rulewall::open(&root).expect("open HooksDuty");
        duty.config.after_seen_cap = 4;

        // Idempotent note_after_done must not push duplicate entries that evict earlier distinct keys.
        duty.note_after_done("k0");
        for _ in 0..8 {
            duty.note_after_done("k1");
        }
        assert!(
            duty.after_done("k0"),
            "repeated note_after_done for k1 must not evict distinct key k0"
        );
        assert!(duty.after_done("k1"));

        // Distinct keys past cap=4 evict strictly FIFO.
        duty.note_after_done("k2");
        duty.note_after_done("k3");
        assert!(duty.after_done("k0"), "cap=4 holds k0..k3");
        duty.note_after_done("k4");
        assert!(!duty.after_done("k0"), "k4 must evict oldest key k0");
        assert!(duty.after_done("k1") && duty.after_done("k4"));

        // first_after tracks uniqueness and FIFO eviction at cap=4.
        assert!(duty.first_after("s0"));
        assert!(!duty.first_after("s0"), "duplicate first_after must return false");
        assert!(duty.first_after("s1"));
        assert!(duty.first_after("s2"));
        assert!(duty.first_after("s3"));
        assert!(!duty.first_after("s0"), "s0 still in cap=4 ring");
        assert!(duty.first_after("s4"), "s4 evicts s0");
        assert!(duty.first_after("s0"), "evicted s0 can be inserted again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn helper_agent_env_promotes_agent_id_and_replaces_falsy_agent_type() {
        let root = std::env::temp_dir().join(format!("g5-hooks-helper-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::write(
            root.join("rules/echo_agent.ts"),
            r#"
export const descriptor = {
  id: "echo-agent",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: ["payload:agent_id", "payload:agent_type"],
  effects: [],
};
export function judge(_facts: any, host: any) {
  return {
    kind: "refuse",
    reason: `id=${String(host.fact("payload", "agent_id"))} type=${String(host.fact("payload", "agent_type"))}`,
  };
}
"#,
        )
        .unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["echo-agent".into()];
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let call_with = |payload: Value| {
            let req: Map<String, Value> = json!({
                "event": "PreToolUse",
                "payload": payload,
                "env": { "FLEET_CHAT_NAME": "seat-a", "FLEET_HELPER_AGENT": "helper-seat-a-task-1" }
            })
            .as_object()
            .unwrap()
            .clone();
            let call = DutyCall {
                op: "hook.policy",
                request: &req,
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            };
            duty.call(&call).unwrap()
        };

        let null_fields = call_with(json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": "/",
            "tool_input": { "command": "echo hi" },
            "agent_id": null,
            "agent_type": null
        }));
        let stderr = null_fields.get("stderr").and_then(Value::as_str).unwrap_or("");
        assert!(
            stderr.contains("id=helper-seat-a-task-1 type=headless-helper"),
            "falsy agent_id/agent_type must both be promoted from FLEET_HELPER_AGENT; got: {null_fields}"
        );

        let existing = call_with(json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": "/",
            "tool_input": { "command": "echo hi" },
            "agent_id": "sub-99",
            "agent_type": "Explore"
        }));
        let existing_stderr = existing.get("stderr").and_then(Value::as_str).unwrap_or("");
        assert!(
            existing_stderr.contains("id=sub-99 type=Explore"),
            "explicit subagent agent_id/agent_type must not be overwritten; got: {existing}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: secret: the peer env read must stay narrowed to the one name the verb needs, never wider.
    #[test]
    fn friction_record_is_the_one_verb_reading_the_helper_agent_mark() {
        let root = std::env::temp_dir().join(format!("g5-hooks-caller-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let duty = crate::rulewall::open(&root).expect("open HooksDuty");
        let request = |doc: Value| doc.as_object().unwrap().clone();
        assert_eq!(
            duty.caller_env(&request(json!({"words": ["friction", "record", "edit-checks"]}))),
            &["FLEET_HELPER_AGENT"]
        );
        for words in [
            json!(["friction"]),
            json!(["friction", "dial"]),
            json!(["friction", "autopilot"]),
            json!(["hooks", "status"]),
        ] {
            assert!(
                duty.caller_env(&request(json!({"words": words}))).is_empty(),
                "{words} reads no caller env"
            );
        }
        // A hook op's request carries no `words`: the mark admission is cli.run's alone (hook calls
        // already read the peer env whole, bind_hook_caller).
        assert!(duty.caller_env(&request(json!({"event": "PreToolUse", "payload": {}}))).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: a helper's first refusal counted as the session's fifth stops it before it ever retried.
    #[test]
    fn a_friction_record_call_counts_the_helper_agent_mark_apart_from_the_session() {
        let root = std::env::temp_dir().join(format!("g5-hooks-friction-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let duty = crate::rulewall::open(&root).expect("open HooksDuty");
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        let cwd = tree.to_string_lossy().into_owned();
        let record = |env: Option<&str>| {
            std::fs::write(tree.join(".git").join("FAB_REFUSAL_WHY"), b"edit-checks\tsome reason\n").unwrap();
            let mut req = json!({
                "words": ["friction", "record", "edit-checks", "--reason", "pre-commit"],
                "session": "sess-9",
                "cwd": cwd,
            });
            if let Some(agent) = env {
                req["env"] = json!({"FLEET_HELPER_AGENT": agent});
            }
            let req = req.as_object().unwrap().clone();
            duty.call(&DutyCall {
                op: WORDS_OP,
                request: &req,
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            })
            .unwrap()
        };
        let lines = |answer: &Value| {
            answer["lines"].as_array().unwrap().iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()
        };

        // helper-x's own three tries stop it under ITS name.
        for _ in 0..2 {
            assert!(lines(&record(Some("helper-x"))).is_empty());
        }
        let said = lines(&record(Some("helper-x")));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("helper-x") && said[0].contains("3 times"), "{said:?}");

        // helper-y's first try in the same session is a first try, not helper-x's fourth.
        assert!(lines(&record(Some("helper-y"))).is_empty());

        // No mark: the session's own count, and its STOP line names the helpers it includes.
        assert!(lines(&record(None)).is_empty());
        assert!(lines(&record(None)).is_empty());
        let said = lines(&record(None));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("this session, its helpers included"), "{said:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: stuck: missing census coverage hides ~1.5 MiB steady heap owners during memory alarms.
    #[test]
    fn hooks_duty_census_reports_after_done_tail_and_retained_maps() {
        let root = std::env::temp_dir().join(format!(
            "g5-hooks-census-coverage-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let duty = crate::rulewall::open(&root).expect("open HooksDuty");

        for i in 0..500 {
            duty.note_after_done(&format!("done-key-{i:04}"));
        }
        {
            let mut tail = duty.tail.lock().unwrap();
            tail.note(100.0, 10.0, 25.0, false);
            for i in 0..2000 {
                tail.note(1000.0 + i as f64 * 0.05, 500.0, 12.0, false);
            }
        }
        duty.afterfx_inflight.lock().unwrap().insert("k-in".into(), Arc::new(AfterfxApply::default()));
        duty.afterfx_staged.lock().unwrap().insert("k-st".into(), 1);
        *duty.afterfx_open_attempts.lock().unwrap() = Some(HashMap::from([("k-op".into(), 2)]));
        duty.aftlog_flight.lock().unwrap().insert("sess-aft".into());
        duty.devin_spells.lock().unwrap().insert("sess-dev".into(), (Instant::now(), false));
        duty.friction_tick_report.lock().unwrap().push("rotated 1 line".into());

        let find = |owner: &str| crate::census_row::of(owner, || duty.census());

        let done = find("hooks.after_done");
        assert_eq!(done.entries, 500);
        assert_eq!(done.bound, Some(duty.config.after_seen_cap));
        assert!(done.bytes.unwrap_or(0) > 0);

        let recent = find("hooks.tail.recent");
        assert_eq!(recent.entries, 2000);
        assert_eq!(recent.bound, Some(65536));
        assert!(
            recent.bytes.unwrap_or(0) >= (2000 * std::mem::size_of::<(f64, u32, bool)>()) as u64,
            "recent bytes too small: {recent:?}"
        );

        let minutes = find("hooks.tail.minutes");
        assert!(minutes.entries >= 2, "{minutes:?}");
        assert!(minutes.bytes.unwrap_or(0) > 0, "{minutes:?}");

        for (owner, want_entries) in [
            ("hooks.afterfx.inflight", 1usize),
            ("hooks.afterfx.staged", 1),
            ("hooks.afterfx.open_attempts", 1),
            ("hooks.aftlog_flight", 1),
            ("hooks.devin_spells", 1),
            ("hooks.friction_tick_report", 1),
        ] {
            let r = find(owner);
            assert_eq!(r.entries, want_entries, "{owner}: {r:?}");
            assert!(r.bytes.unwrap_or(0) > 0, "{owner}: {r:?}");
            assert!(!r.source_field.is_empty() && !r.bound_kind.is_empty(), "{owner}: {r:?}");
        }

        for owner in ["hooks.history.callers", "hooks.pending_hints", "hooks.grep_hints"] {
            let r = find(owner);
            assert!(!r.source_field.is_empty() && !r.bound_kind.is_empty(), "{owner}: {r:?}");
        }

        let said = crate::census_row::of("hooks.watchrenew.said", crate::heap_census);
        assert_eq!(said.bound, Some(4096));

        let _ = std::fs::remove_dir_all(&root);
    }
}
