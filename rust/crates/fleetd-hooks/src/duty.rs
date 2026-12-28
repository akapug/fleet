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
pub const PATIENCE_ENV: &str = "FLEET_HOOK_PATIENCE_MS";
/// How far under the client's own patience the body is held, so its answer reaches a client still waiting.
pub const DEFAULT_ANSWER_MARGIN_MS: u64 = 1000;

fn default_answer_margin_ms() -> u64 { DEFAULT_ANSWER_MARGIN_MS }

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

fn setting_usize_min(settings: &BTreeMap<String, Value>, key: &str, min: u64) -> Option<usize> {
    let read = |v: &Value| v.as_u64().filter(|&n| n >= min);
    settings.get(key).and_then(read)
        .or_else(|| crate::facts::catalog_default(key).and_then(read))
        .and_then(|n| usize::try_from(n).ok())
}

/// `hooks.max_inflight` as `settings` say, else its catalog default.
fn max_inflight(settings: &BTreeMap<String, Value>) -> usize {
    setting_usize_min(settings, MAX_INFLIGHT_KEY, 1).expect("the hooks' catalog carries hooks.max_inflight")
}
pub const POLICY_WORKERS_KEY: &str = "fleetd.hook_policy_workers";
pub const DEFAULT_HOOK_QUEUE: usize = 32;

fn hook_workers(settings: &BTreeMap<String, Value>) -> usize {
    setting_usize_min(settings, POLICY_WORKERS_KEY, 1).expect("the hooks' catalog carries fleetd.hook_policy_workers")
}

fn default_hook_workers() -> usize { hook_workers(&BTreeMap::new()) }
fn default_hook_queue() -> usize { DEFAULT_HOOK_QUEUE }
/// Default bounded `call_id` dedup ring capacity for `hook.after`.
pub const DEFAULT_AFTER_SEEN_CAP: usize = 4096;
/// Default bound on answers staged and not yet settled: one the front never wrote (past its deadline) is never settled,
/// so past this the oldest is dropped, counted.
pub const DEFAULT_SETTLE_HELD_CAP: usize = 4096;
fn default_settle_held_cap() -> usize { DEFAULT_SETTLE_HELD_CAP }
fn default_fold_wait() -> Duration { crate::powercompact::FOLD_WAIT }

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
    /// A writer's apply failed (transient): the key retries up to the apply cap.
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
    /// Compaction policy for `after-effects.jsonl` (shipped constants in production; configurable in tests).
    #[serde(skip)]
    pub afterfx_compact: crate::settle::afterfx::CompactPolicy,
    /// Retry-scan backoff policy for persistent failing rows in `after-effects.jsonl`.
    #[serde(skip)]
    pub afterfx_retry: crate::settle::afterfx::RetryBackoffPolicy,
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
            hook_queue: DEFAULT_HOOK_QUEUE,
            after_seen_cap: DEFAULT_AFTER_SEEN_CAP,
            settle_held_cap: DEFAULT_SETTLE_HELD_CAP,
            fold_wait: crate::powercompact::FOLD_WAIT,
            relevance_scorer_enabled: true,
            adapter: AdapterConfig::default(),
            afterfx_compact: crate::settle::afterfx::CompactPolicy::default(),
            afterfx_retry: crate::settle::afterfx::RetryBackoffPolicy::default(),
        }
    }
}

impl HooksDutyConfig {
    /// The defaults, with what the fleet's settings say of them: `hooks.max_inflight`, `fleetd.hook_policy_workers`,
    /// and `fleetd.hook_policy_seconds`.
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        Self {
            max_inflight: max_inflight(settings),
            hook_workers: hook_workers(settings),
            hook_queue: DEFAULT_HOOK_QUEUE,
            event_deadlines_s: policy_seconds(settings),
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
        let retry_policy = self.config.afterfx_retry;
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
    /// sees enough newly appended/droppable bytes or expired retained rows under the configured
    /// compaction policy, then record the post-compaction watermark (even on a zero-drop skip so
    /// it does not re-check on the next 2 s tick).
    fn maybe_compact_afterfx_locked_at(&self, root: &Path, now_instant: Instant, now_epoch: f64) {
        let settings = self.host.live_settings();
        let retain = crate::settle::afterfx::retention_s(&settings);
        let policy = self.config.afterfx_compact;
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
        let policy = self.config.afterfx_compact;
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

    /// Access the underlying [`ProductionRuleHost`] (for inspection in tests & diagnostics).
    pub fn host(&self) -> &ProductionRuleHost {
        &self.host
    }

}

mod harness;
mod policy;
mod stats;

use harness::*;
use stats::*;

pub(crate) use harness::process_age_s;
pub use stats::{CLIENT_MAX_BIRTHS_KEY, DEFAULT_CLIENT_MAX_BIRTHS, RECENT_WALLS, TOKEN_BUDGET_KEY, TOKEN_CHARS_KEY};
pub(crate) use stats::token_budget;
pub(crate) use harness::Carried;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod afterfx_tests;
