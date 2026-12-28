//! Production `RuleHost` and all 12 canonical event chains.
//!
//! Wires together:
//! - Embedded [`QuickJsEngine`] + [`HostedHost`] + [`BoundHostedHost`] (trusted server selection)
//! - [`crate::facts::CallFactHost`] with configurable [`FactCaps`] and [`DoorStoreService`] warm cache
//! - Direct [`EffectExecutor`] + [`FleetEffectSink`] (`Phase::Claim` via CAS before publish, `Phase::After` via `settle::afterfx`)
//! - Whole-or-nothing [`crate::pinned`] delivery + the JIT lane, both from fleetd-store's scoped snapshot + `SubagentStart` guide

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use fleetd_infra::time::UtcTimestamp;
use fleetd_seats::seathooks::DEVIN_SPAWN;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::apart::{
    ApartEngine, ApartLimits, ApartStats, ApartTracker, DEFAULT_POOL_SIZE, POOL_SIZE_KEY,
};
use crate::door_store::{DoorStoreConfig, DoorStoreWarmService};
use crate::duty::POLICY_WORKERS_KEY;
use fleetd_store::settings::products::{Layer, Resolved};
use crate::effects::sinks::FleetEffectSink;
use crate::effects::{batch_of, EffectExecutor, EffectsConfig, Phase, Ran, ValidatedEffect};
use crate::facts::{FactCaps, Scalars};
use crate::host::{
    content_digest, Descriptor, FactHost, Fault, HostedHost, PinnedManifest, PinnedRule, RuleAnswer,
    RuleVerdict,
};
use crate::hosted::selection::{
    AuthenticatedHook, Dispatch, On, SelectionDescriptor, SelectionError, SelectionMode,
    ServerSelection, UnknownSelection,
};
use crate::hosted::{
    compose_answers, BoundHostedHost, ComposeOptions, DEFAULT_BYPASS_PREFIX,
    DEFAULT_REFUSAL_MAX_CHARS,
};
use crate::inject::{
    budget_marker, compose_turn_budget, jit_alarm, render_subagent_start, BudgetLane, InjectConfig,
    RankedItem, SubagentStartRequest,
};
use crate::pinned::{
    pinned_admission, render_pinned, PinnedEntry, PlanKind,
};
use crate::pinnedlane::PinnedSource;
use crate::quickjs::{QuickJsConfig, QuickJsEngine};
use crate::{Call, EvaluationError, Event, Judgment, RuleHost, Verdict};

/// Default maximum shell command length in characters before `max-command-chars` refuses.
pub const DEFAULT_MAX_COMMAND_CHARS: usize = 32_768;
/// Default summary character cap for rewritten shell commands (`hub_cost.summary_chars`).
pub const DEFAULT_SUMMARY_CHARS: usize = 200;
/// Engine identity pinned into `SnapshotId`.
pub const QUICKJS_ENGINE_ID: &str = "quickjs";
pub(crate) type WakePinned = (String, crate::pinned::PinnedAdmission, usize, Option<String>);

/// Server configuration state for [`ServerSelection`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigState {
    Configured,
    Absent,
    Unreadable,
}

/// Owned equivalent of [`crate::hosted::selection::On`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedOn {
    Event(Event),
    Tool(Event, String),
}

/// Owned server-side policy descriptor for [`ServerSelection::Configured`].
#[derive(Clone)]
pub struct OwnedSelectionDescriptor {
    pub id: String,
    pub on: Vec<OwnedOn>,
    pub dispatch: Dispatch,
}

/// Configuration for [`ProductionRuleHost`]. Every bound is explicit; no default identity is invented.
#[derive(Clone)]
pub struct ChainConfig {
    pub state_root: PathBuf,
    /// The front's bound state root, set once by `HooksDuty::at_state_root` after open: where the fold fallback's
    /// `hook-carry/` lives ([`crate::powercompact::fallback`]). Unset: no fallback folder exists and no fold owes one.
    pub fallback_root: Arc<OnceLock<PathBuf>>,
    /// Duty 8's shared resident task fold, set once by `HooksDuty::with_friction_tasks`: avoids opening a second cold
    /// `Record` over `follow.jsonl` from `state_claim` and `refocus_goal` live fact readers.
    pub tasks: Arc<OnceLock<Arc<fleetd_tasks::Tasks>>>,
    pub global_dir: PathBuf,
    pub rules_dir: Option<PathBuf>,
    pub store_dir: Option<PathBuf>,
    pub release_root: Option<PathBuf>,
    pub config_state: ConfigState,
    pub rungs: Vec<String>,
    pub descriptors: Vec<OwnedSelectionDescriptor>,
    pub max_command_chars: usize,
    pub summary_chars: usize,
    pub rulehost_pool_size: usize,
    pub cheap_mode: bool,
    pub fact_caps: FactCaps,
    pub effects_config: EffectsConfig,
    pub inject_config: InjectConfig,
    pub door_store_config: DoorStoreConfig,
    pub quickjs_config: QuickJsConfig,
    pub pinned_entries: Vec<PinnedEntry>,
    pub settings: BTreeMap<String, Value>,
    /// The front's own HOME and PATH (`HooksDuty::open_composed`): what `~/` in a setting or fab's profile means. A
    /// caller's HOME is its call's (`Call::peer_environ`), never this.
    pub environ: BTreeMap<String, String>,
    pub subagent_guidance: Option<String>,
    pub subagent_helper_lines: Vec<String>,
    pub subagent_spawn_steers: Vec<String>,
    /// The chat duty's tool-boundary delivery, which answers `chat_delivery.ts`'s deferrals ([`crate::chatdelivery`]);
    /// none: they stay deferrals.
    pub chat: Option<crate::chatdelivery::ChatSeam>,
    /// The front's SessionStart seam (`crate::sessionstart`): the enrolled identity store and the native join. None: every
    /// SessionStart answers the unenrolled banner and joins nothing.
    pub session_start: Option<crate::sessionstart::SessionStartSeams>,
    /// Facts other duties answer (`crate::facts::ExternalFact`), by name, registered over this crate's readers.
    pub external_facts: Vec<(String, crate::facts::ExternalFact)>,
    /// Optional fsync hook for `after-effects.jsonl` background group-commit durability (default: `sync_all`).
    pub afterfx_sync_hook: Option<crate::settle::afterfx::SyncHook>,
    /// Only `from_parts` fixtures share their Apart clock with the duty and chain. `open` always uses real time.
    pub fixture_clock: Option<Arc<dyn crate::apart::CpuClock>>,
    /// Optional git binary override for in-process callers (`None` runs `git` on PATH).
    pub git_bin: Option<PathBuf>,
}

/// The rulehost lane pool's size, from the resolved settings layers.
///
/// The layers matter because a value-only read cannot tell an override from the catalog's default: the engine answers
/// an unset key with its catalog default as a present `Default` layer, so reading the value alone would size the pool
/// from the catalog default (8) even when a host overrode the legacy key, and would never see the override at all.
/// `Default` (the catalog default, incl. any `defaults.d` extension) is not a supplied value; Culture/Host/Project is.
fn rulehost_pool_size_from(resolved: &BTreeMap<String, Resolved>) -> usize {
    let supplied = |key: &str| {
        resolved
            .get(key)
            .filter(|r| r.layer != Layer::Default)
            .and_then(|r| r.value.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n >= 1))
    };
    supplied(POOL_SIZE_KEY).or_else(|| supplied(POLICY_WORKERS_KEY)).unwrap_or(DEFAULT_POOL_SIZE)
}

impl ChainConfig {
    /// The front's state root once the hooks duty binds it (`fallback_root`), else this engine's own: the seat register
    /// lives under the front's (facts::LiveFactContext::front_state_root, the same answer for a fact reader).
    pub(crate) fn front_state_root(&self) -> &Path {
        self.fallback_root.get().map(PathBuf::as_path).unwrap_or(&self.state_root)
    }

    /// Build a default configuration rooted at `global_dir` (state root = `global_dir/.state/hooks`).
    pub fn for_global(global_dir: impl Into<PathBuf>) -> Self {
        let global_dir = global_dir.into();
        let state_root = crate::hubcost::trap_root(&global_dir);
        let store_dir = Some(global_dir.clone());
        let resolved = crate::facts::load_effective_settings_resolved(&global_dir);
        let settings: BTreeMap<String, Value> =
            resolved.iter().map(|(k, r)| (k.clone(), r.value.clone())).collect();
        let rulehost_pool_size = rulehost_pool_size_from(&resolved);
        let effects_config = EffectsConfig::default();
        let inject_config = InjectConfig::default().with_settings(&|key| settings.get(key).cloned());
        Self {
            state_root,
            fallback_root: Arc::new(OnceLock::new()),
            tasks: Arc::new(OnceLock::new()),
            global_dir,
            rules_dir: None,
            store_dir,
            release_root: None,
            config_state: ConfigState::Configured,
            rungs: Vec::new(),
            descriptors: Vec::new(),
            max_command_chars: DEFAULT_MAX_COMMAND_CHARS,
            summary_chars: DEFAULT_SUMMARY_CHARS,
            rulehost_pool_size,
            cheap_mode: false,
            fact_caps: FactCaps::default(),
            effects_config,
            inject_config,
            door_store_config: DoorStoreConfig::default(),
            quickjs_config: QuickJsConfig::default(),
            pinned_entries: Vec::new(),
            settings,
            environ: BTreeMap::new(),
            subagent_guidance: None,
            subagent_helper_lines: crate::inject::subagent_helper_lines(),
            subagent_spawn_steers: Vec::new(),
            chat: None,
            session_start: None,
            external_facts: Vec::new(),
            afterfx_sync_hook: None,
            fixture_clock: None,
            git_bin: None,
        }
    }

    /// Bind an explicit running release root, refreshing culture-layered settings against it.
    pub fn with_release_root(mut self, release_root: Option<&Path>) -> Self {
        self.release_root = release_root.map(Path::to_path_buf);
        if release_root.is_some() {
            let resolved =
                crate::facts::load_effective_settings_resolved_in_release(&self.global_dir, release_root);
            self.rulehost_pool_size = rulehost_pool_size_from(&resolved);
            self.settings = resolved.iter().map(|(k, r)| (k.clone(), r.value.clone())).collect();
            self.effects_config = EffectsConfig::default();
            self.inject_config = InjectConfig::default().with_settings(&|key| self.settings.get(key).cloned());
        }
        self
    }

    fn setting_usize(&self, key: &str, default: usize) -> usize {
        self.settings
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(default)
    }

    pub fn effective_max_command_chars(&self) -> usize {
        if self.max_command_chars != DEFAULT_MAX_COMMAND_CHARS {
            self.max_command_chars
        } else {
            self.setting_usize("judge.max_command_chars", self.max_command_chars)
        }
    }

    pub fn effective_summary_chars(&self) -> usize {
        if self.summary_chars != DEFAULT_SUMMARY_CHARS {
            self.summary_chars
        } else {
            self.setting_usize("hub_cost.summary_chars", self.summary_chars)
        }
    }

    pub fn effective_refusal_max_chars(&self) -> usize {
        self.setting_usize("judge.refusal_max_chars", DEFAULT_REFUSAL_MAX_CHARS)
    }

    pub fn effective_capacity_rungs(&self) -> Vec<String> {
        self.deferral_policy().capacity
    }

    /// What a rule's `not_moved:` deferral means for the call, from the settings ([`crate::deferral`]).
    pub fn deferral_policy(&self) -> crate::deferral::DeferralPolicy {
        crate::deferral::DeferralPolicy::from_settings(&self.settings)
    }

    /// `classbrief.mode=refuse`: a host that chose to hold a brief over its lines ([`ComposeOptions::brief_lines_hold`]).
    pub fn brief_lines_hold(&self) -> bool {
        self.settings.get("classbrief.mode").and_then(Value::as_str) == Some("refuse")
    }

    /// The sweep a brief-lines refusal names beside a missing PRIOR-ART line.
    pub fn effective_prior_art_sweep(&self) -> String {
        crate::hosted::DEFAULT_PRIOR_ART_SWEEP.to_string()
    }

    /// `judge.pa_equivalents`, `judge.pa_equivalent_rules` and `classbrief.pa_angle`: the configured pa call a refusal
    /// names, `hub_cost.rewrite_grep_to_pa`: whether a heavy `git grep` runs through the assistant grep, and
    /// `assistant.command`: that call's words (`crate::pa_hint`); an absent key reads its shipped default.
    pub fn effective_pa_hints(&self) -> crate::pa_hint::PaHints {
        let words = |key: &str| -> Option<Vec<String>> {
            self.settings.get(key)?.as_array()?.iter().map(|w| w.as_str().map(str::to_owned)).collect()
        };
        let rows = words("judge.pa_equivalents").unwrap_or_else(crate::pa_hint::default_equivalents);
        let rules: Vec<String> = crate::pa_hint::DEFAULT_RULES.iter().map(|s| s.to_string()).collect();
        let angle = self.settings.get("classbrief.pa_angle").and_then(Value::as_str).unwrap_or(crate::pa_hint::DEFAULT_ANGLE);
        let mut hints = crate::pa_hint::PaHints::from_parts(&rows, &rules, angle);
        hints.rewrite_grep = self
            .settings
            .get("hub_cost.rewrite_grep_to_pa")
            .and_then(Value::as_bool)
            .unwrap_or(crate::pa_hint::DEFAULT_REWRITE_GREP);
        hints.assistant = words("assistant.command").unwrap_or_default();
        hints.grep_hint_seats = words("pa_hint.grep_hint_seats").unwrap_or_else(crate::pa_hint::default_grep_hint_seats);
        hints.grep_hint_every_s = self
            .settings
            .get("pa_hint.grep_hint_every_s")
            .and_then(Value::as_u64)
            .unwrap_or(crate::pa_hint::DEFAULT_GREP_HINT_EVERY_S);
        hints
    }

    pub fn effective_bypass_prefix(&self) -> String {
        self.settings
            .get("friction.bypass_prefix")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| DEFAULT_BYPASS_PREFIX.to_string())
    }
}

/// Per-rung wall-time measurement recorded for `hook.stats`.
#[derive(Clone, Debug, PartialEq)]
pub struct RungTiming {
    pub id: String,
    pub wall_ms: f64,
    pub read_bytes: u64,
}

/// A call whose deadline came before its answer could be committed: no claim is committed and the call answers
/// `hook_deadline`. Prefer the first explicit worker stop (`<rule>: <why>`). Otherwise name the checkpoint
/// that observed expiry, not a rule inferred from the configured order or blamed for answering last.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Late {
    pub stopped: Option<String>,
}

impl Late {
    fn at(stage: &str) -> Self {
        Self { stopped: Some(format!("{} {stage}", crate::apart::LATE)) }
    }

    fn before_commit(answers: &[RuleAnswer]) -> Self {
        match answers.last() {
            Some(last) => Self::at(&format!("before commit; last hosted answer: {}", last.id)),
            None => Self::at("before commit; no hosted answers"),
        }
    }
}

/// Full outcome of evaluating one canonical hook call.
#[derive(Debug)]
pub struct EvaluatedCall {
    pub judgment: Judgment,
    pub call_id: String,
    /// The `Phase::Claim` effects committed to the journal before the answer.
    pub effects_committed: usize,
    /// The call's whole effect batch, staged with the answer: its `Phase::After` effects are applied, under their batch
    /// index, only once the answer has left (crate::settle); its claims were committed above and are skipped there.
    pub after: Vec<ValidatedEffect>,
    pub rung_timings: Vec<RungTiming>,
    /// What the friction ledger counts of the rules' answers, written with the answer (crate::settle::friction).
    pub friction: crate::settle::friction::Tally,
    /// The rules that deferred (`not_moved:`), each refusing or skipped ([`crate::deferral`]): counted in `hook.stats`.
    pub deferred: Vec<crate::deferral::Deferral>,
    pub(crate) hint: Option<crate::settle::prompt::HintReservation>,
    /// Planned multi-answer notes (helper compaction carry) fitted after `judgment.notes` inside `hooks.answer_max_chars`,
    /// with any remainder staged in `answer_limit`'s carry file without counting as unexpected `over-limit` friction.
    pub(crate) staged_notes: Vec<String>,
    pub(crate) stop_halt: Option<String>,
}

/// Production Duty 6 [`RuleHost`] combining QuickJS hosted rules, [`BoundHostedHost`],
/// [`crate::facts::CallFactHost`], [`DoorStoreService`], [`EffectExecutor`], pinned lane, and JIT lane.
pub struct ProductionRuleHost {
    hosted: Option<HostedHost>,
    manifest: Option<PinnedManifest>,
    apart_tracker: Option<Arc<ApartTracker>>,
    expected_engine: String,
    executor: EffectExecutor,
    door_store: Arc<DoorStoreWarmService>,
    config: ChainConfig,
    live_settings: Arc<crate::facts::LiveSettings>,
    call_seq: AtomicU64,
    pending_hints: crate::settle::prompt::PendingHints,
    /// When each seat `pa_hint.grep_hint_seats` names was last shown a grep hint (crate::pa_hint).
    grep_hints: crate::pa_hint::GrepHintClock,
    /// What earlier sessions did on the work each caller starts (crate::history).
    history: crate::history::History,
    idle_answers: crate::idle_answers::IdleAnswers,
    /// The store-backed pinned lane every consumer shares (crate::pinnedlane): the per-turn injection and the
    /// power-compact rules restore read the same fenced rows.
    lane: Arc<PinnedSource>,
}

impl ProductionRuleHost {
    /// Open a production rule host from `config`, compiling any `.ts` rules under `config.rules_dir`.
    pub fn open(mut config: ChainConfig) -> Result<Self, String> {
        config.fixture_clock = None;
        let door_store = Arc::new(
            DoorStoreWarmService::start(config.door_store_config)
                .map_err(|e| format!("door_store start: {e}"))?,
        );
        let live_settings = Arc::new(crate::facts::LiveSettings::new(
            config.global_dir.clone(),
            config.release_root.clone(),
            config.settings.clone(),
        ));
        // The global scope is warm before the front listens; a project's own scope fills at its first call.
        door_store.warm_scope(&crate::door_index::scope_dir(&config.global_dir, &live_settings.current(), None));
        let sink = Arc::new(
            FleetEffectSink::new(&config.state_root, config.effects_config.clone())
                .with_notes_root(&config.global_dir)
                .with_chat(config.chat.clone())
                .with_live_settings(Arc::clone(&live_settings))
                .with_session_start(
                    config.session_start.clone(),
                    &config.global_dir,
                    &config.settings,
                    config.environ.get("HOME").map(String::as_str),
                ),
        );
        let executor = EffectExecutor::new(sink);

        let settings = live_settings.current();
        let lane = Arc::new(PinnedSource::new(
            config.pinned_entries.clone(),
            config.store_dir.clone(),
            config.release_root.clone(),
            Arc::clone(&settings),
            config.inject_config.pinned.clone(),
        ));
        let (hosted, manifest, apart_tracker) = if let Some(ref rules_dir) = config.rules_dir {
            let loaded = load_rules_dir(
                rules_dir,
                &config,
                Arc::clone(&door_store),
                &live_settings,
                &lane,
            )?;
            if let Some((host, manifest, tracker)) = loaded {
                if config.descriptors.is_empty() {
                    config.descriptors = descriptors_from_host(&host, &manifest);
                }
                if config.rungs.is_empty() {
                    config.rungs = resolved_chain(&config.settings, &config.descriptors);
                }
                (Some(host), Some(manifest), Some(tracker))
            } else {
                config.config_state = ConfigState::Absent;
                (None, None, None)
            }
        } else {
            config.config_state = ConfigState::Absent;
            (None, None, None)
        };

        let host = Self {
            hosted,
            manifest,
            apart_tracker,
            expected_engine: QUICKJS_ENGINE_ID.to_string(),
            executor,
            door_store,
            config,
            live_settings,
            call_seq: AtomicU64::new(1),
            pending_hints: Default::default(),
            grep_hints: Default::default(),
            history: Default::default(),
            idle_answers: Default::default(),
            lane,
        };
        if let Some(ref store_dir) = host.config.store_dir {
            if let Some(now) = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64) {
                fleetd_store::store_jit::warm_discovered(store_dir, now);
            }
            let _ = host.lane.cached_lane(None);
        }
        Ok(host)
    }

    /// Construct a host from pre-built components (for integration & integrity tests).
    pub fn from_parts(
        config: ChainConfig,
        hosted: Option<HostedHost>,
        manifest: Option<PinnedManifest>,
        expected_engine: impl Into<String>,
    ) -> Result<Self, String> {
        let door_store = Arc::new(
            DoorStoreWarmService::start(config.door_store_config)
                .map_err(|e| format!("door_store start: {e}"))?,
        );
        let live_settings = Arc::new(crate::facts::LiveSettings::new(
            config.global_dir.clone(),
            config.release_root.clone(),
            config.settings.clone(),
        ));
        // The global scope is warm before the front listens; a project's own scope fills at its first call.
        door_store.warm_scope(&crate::door_index::scope_dir(&config.global_dir, &live_settings.current(), None));
        let sink = Arc::new(
            FleetEffectSink::new(&config.state_root, config.effects_config.clone())
                .with_notes_root(&config.global_dir)
                .with_chat(config.chat.clone())
                .with_live_settings(Arc::clone(&live_settings))
                .with_session_start(
                    config.session_start.clone(),
                    &config.global_dir,
                    &config.settings,
                    config.environ.get("HOME").map(String::as_str),
                ),
        );
        let executor = EffectExecutor::new(sink);
        let lane = Arc::new(PinnedSource::new(
            config.pinned_entries.clone(),
            config.store_dir.clone(),
            config.release_root.clone(),
            live_settings.current(),
            config.inject_config.pinned.clone(),
        ));
        Ok(Self {
            hosted,
            manifest,
            apart_tracker: None,
            expected_engine: expected_engine.into(),
            executor,
            door_store,
            config,
            live_settings,
            call_seq: AtomicU64::new(1),
            pending_hints: Default::default(),
            grep_hints: Default::default(),
            history: Default::default(),
            idle_answers: Default::default(),
            lane,
        })
    }

    /// What the rule engine has made while serving: a runtime and a world per serving thread, never per call.
    pub fn engine_counts(&self) -> crate::quickjs::EngineCounts {
        self.hosted.as_ref().map(HostedHost::engine_counts).unwrap_or_default()
    }

    /// Live heap census of the rule engine's runtimes and compiled bytecode.
    pub fn engine_heap_census(&self) -> crate::quickjs::QuickJsHeapCensus {
        self.hosted.as_ref().map(HostedHost::engine_heap_census).unwrap_or_else(crate::quickjs::runtime_heap_census)
    }

    /// The fact host one hook call reads ([`HostedHost::call_facts`]); none with no hosted rules loaded.
    pub fn call_facts(&self, call: &Call) -> Option<Box<dyn FactHost>> {
        self.hosted.as_ref().map(|hosted| hosted.call_facts(call))
    }

    pub fn apart_stats(&self) -> ApartStats {
        self.apart_tracker
            .as_ref()
            .map(|tracker| tracker.stats())
            .unwrap_or_default()
    }

    pub fn config(&self) -> &ChainConfig {
        &self.config
    }

    pub(crate) fn deadline_now(&self) -> Instant {
        self.config.fixture_clock.as_ref().map_or_else(Instant::now, |clock| clock.wall_now())
    }

    /// Current effective settings for this host, live-invalidated when `<global_dir>/settings.json`
    /// changes or a timed override expires (falls back to the initial `ChainConfig.settings` when
    /// no `settings.json` exists on disk).
    pub fn live_settings(&self) -> Arc<BTreeMap<String, Value>> {
        self.live_settings.current()
    }

    /// Shared live-invalidating settings handle for slow-lane after-work closures.
    pub(crate) fn live_settings_handle(&self) -> Arc<crate::facts::LiveSettings> {
        Arc::clone(&self.live_settings)
    }

    /// `(once_per_context, its cadence)` under the live settings
    /// (`inject.pinned_once_per_context`, `inject.pinned_redeliver_every_turns`, `inject.pinned_redeliver_every_notices`),
    /// so `fleet settings set` flips any of them without a restart: the prompt chain and the agy wake both ask
    /// here before holding back a pinned lane already heard.
    pub(crate) fn pinned_delivery_policy(&self) -> (bool, crate::settle::prompt::Cadence) {
        let live = self.live_settings.current();
        let cfg = self.config.inject_config.clone().with_settings(&|key| live.get(key).cloned());
        let cadence = crate::settle::prompt::Cadence { turns: cfg.pinned_redeliver_every_turns, notices: cfg.pinned_redeliver_every_notices };
        (cfg.pinned_once_per_context, cadence)
    }

    pub fn door_store(&self) -> &DoorStoreWarmService {
        &self.door_store
    }

    /// Loaded rung metadata table, each rung's skipped-deferral spots marked `advisory` ([`crate::deferral`]).
    pub fn rungs_table_json(&self) -> Value {
        crate::deferral::rungs_table_json(&self.config.descriptors, &self.config.deferral_policy())
    }

    /// Mint a unique in-process call ID when the caller did not supply one.
    pub fn next_call_id(&self) -> String {
        let n = self.call_seq.fetch_add(1, Ordering::Relaxed);
        let now_ms = UtcTimestamp::now()
            .map(|t| (t.as_unix_f64() * 1000.0) as u64)
            .unwrap_or(0);
        format!("hook-{now_ms}-{n}")
    }

    /// Apply one answered call's `Phase::After` effects, once its answer has left (crate::settle).
    pub fn apply_after(
        &self,
        call_id: &str,
        after: &[ValidatedEffect],
        skip: &dyn Fn(&ValidatedEffect) -> bool,
    ) -> Result<Ran, String> {
        self.executor.apply_after(call_id, after, skip)
    }

    /// Evaluate one canonical hook call across all 12 event chains with `Phase::Claim` commitment.
    pub fn evaluate_call(
        &self,
        call: &Call,
        call_id: &str,
        mode: SelectionMode,
    ) -> Result<EvaluatedCall, EvaluationError> {
        match self.evaluate_call_inner(call, call_id, mode, None)? {
            Ok(evaluated) => Ok(evaluated),
            Err(_) => unreachable!("unbounded evaluation never expires a deadline"),
        }
    }

    /// Evaluate one canonical hook call with an explicit `deadline`, every wait of its chain bounded by it, returning
    /// [`Late`] without committing `Phase::Claim` effects if the deadline expires before commit.
    pub fn evaluate_call_before_deadline(
        &self,
        call: &Call,
        call_id: &str,
        mode: SelectionMode,
        deadline: Instant,
    ) -> Result<Result<EvaluatedCall, Late>, EvaluationError> {
        self.evaluate_call_inner(call, call_id, mode, Some(deadline))
    }

}

impl ProductionRuleHost {
    /// The pinned rows held for the pinned lane, the warm door-store cache, and resident host maps.
    pub fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        let mut out = self.door_store.census();
        out.push(self.lane.census());
        out.push(self.history.census());
        out.push(self.idle_answers.census());
        out.push(self.pending_hints.census());
        out.push(self.grep_hints.census());
        out
    }
}


impl RuleHost for ProductionRuleHost {
    fn evaluate(&mut self, call: &Call) -> Result<Judgment, EvaluationError> {
        let call_id = self.next_call_id();
        let mode = if self.config.cheap_mode {
            SelectionMode::Cheap
        } else {
            SelectionMode::Full
        };
        self.evaluate_call(call, &call_id, mode)
            .map(|evaluated| evaluated.judgment)
    }
}

// ---------------------------------------------------------------------------
// Hosted rule loading & descriptor extraction
// ---------------------------------------------------------------------------

mod evaluate;
mod helpers;
mod post_compact;
mod prompt;
mod spawn;

use helpers::*;
use spawn::*;

pub use helpers::{is_listed_rung, JUDGE_RUNGS_KEY};
pub(crate) use helpers::{carry_chars, send_line};
pub use spawn::door_taken;

#[cfg(test)]
#[path = "chains/tests.rs"]
mod failopen_wave4_tests;
