//! Production `RuleHost` and all 12 canonical event chains.
//!
//! Wires together:
//! - Embedded [`QuickJsEngine`] + [`HostedHost`] + [`BoundHostedHost`] (trusted server selection)
//! - [`crate::facts::CallFactHost`] with configurable [`FactCaps`] and [`DoorStoreService`] warm cache
//! - WAL-backed [`EffectExecutor`] + [`FleetEffectSink`] (`Phase::Claim` before publish, `Phase::After` via `call_id`)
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
use crate::{Call, EvaluationError, Event, Judgment, Object, RuleHost, Verdict};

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
        let effects_config = EffectsConfig::default().with_settings(&|key| settings.get(key).cloned());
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
            subagent_guidance: Some(crate::inject::subagent_guidance()),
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
            self.effects_config = EffectsConfig::default().with_settings(&|key| self.settings.get(key).cloned());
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

    /// `classbrief.prior_art_sweep`: the sweep a brief-lines refusal names beside a missing PRIOR-ART line.
    pub fn effective_prior_art_sweep(&self) -> String {
        self.settings
            .get("classbrief.prior_art_sweep")
            .and_then(Value::as_str)
            .map(str::trim)
            .map(str::to_owned)
            .unwrap_or_else(|| crate::hosted::DEFAULT_PRIOR_ART_SWEEP.to_string())
    }

    /// `judge.pa_equivalents`, `judge.pa_equivalent_rules` and `classbrief.pa_angle`: the configured pa call a refusal
    /// names, `hub_cost.rewrite_grep_to_pa`: whether a heavy `git grep` runs through the assistant grep, and
    /// `assistant.command`: that call's words (`crate::pa_hint`); an absent key reads its shipped default.
    pub fn effective_pa_hints(&self) -> crate::pa_hint::PaHints {
        let words = |key: &str| -> Option<Vec<String>> {
            self.settings.get(key)?.as_array()?.iter().map(|w| w.as_str().map(str::to_owned)).collect()
        };
        let rows = words("judge.pa_equivalents").unwrap_or_else(crate::pa_hint::default_equivalents);
        let rules = words("judge.pa_equivalent_rules")
            .unwrap_or_else(|| crate::pa_hint::DEFAULT_RULES.iter().map(|s| s.to_string()).collect());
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
        let journal_path = config
            .state_root
            .join(".state")
            .join("rulehost")
            .join("effects.jsonl");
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
        let executor = EffectExecutor::open(journal_path, sink, config.effects_config.clone());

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
        let journal_path = config
            .state_root
            .join(".state")
            .join("rulehost")
            .join("effects.jsonl");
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
        let executor = EffectExecutor::open(journal_path, sink, config.effects_config.clone());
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

    pub fn executor(&self) -> &EffectExecutor {
        &self.executor
    }

    pub fn door_store(&self) -> &DoorStoreWarmService {
        &self.door_store
    }

    /// The open owner directives go out with a machine notice only when they changed or `inject.directives_every_events`
    /// prompt events have passed since this context heard them (fleet/299: 7 MB a day of the same three lines). Any other
    /// prompt, his own above all, always carries them; so does a fresh context, whose seen file is gone.
    fn hold_heard_directives(&self, call: &Call, prompt: &str, notes: &mut Vec<String>, rendered: &mut crate::settle::prompt::Rendered) {
        let Some((at, (span, said))) = notes.iter().enumerate().find_map(|(i, n)| Some((i, crate::facts::ownerwords::directives_in(n)?))) else { return };
        if crate::settle::owner_provenance::opens_a_machine_envelope(prompt) {
            let home = self.config.environ.get("HOME").map(String::as_str);
            let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
            let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
            let every = self
                .live_settings
                .current()
                .get("inject.directives_every_events")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or_else(|| self.config.setting_usize("inject.directives_every_events", 8));
            if crate::settle::prompt::heard_directives(&seen_dir, session, &said, every) {
                notes[at].replace_range(span, "");
                if notes[at].trim().is_empty() { notes.remove(at); }
                return;
            }
        }
        rendered.directives = Some(crate::settle::prompt::pinned_digest(&said));
    }

    fn filter_posture_notice(
        &self,
        call: &Call,
        prompt: &str,
        notice: crate::prompt_lanes::PostureRender,
        rendered: &mut crate::settle::prompt::Rendered,
    ) -> Option<String> {
        if notice.canonical.contains("[fleet posture] unread:") {
            return Some(notice.block);
        }
        let digest = crate::settle::prompt::pinned_digest(&notice.canonical);
        let (once_per_context, cadence) = self.pinned_delivery_policy();
        let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
        if once_per_context && !session.is_empty() {
            let home = self.config.environ.get("HOME").map(String::as_str);
            let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
            let is_notice = crate::settle::owner_provenance::opens_a_machine_envelope(prompt);
            if crate::settle::prompt::heard_posture_notice(&seen_dir, session, &digest, cadence, is_notice) {
                return None;
            }
        }
        rendered.posture_notice = Some(digest);
        Some(notice.block)
    }

    /// The passive ending's own room (`inject.ending_budget`), beside `inject.posture_budget`'s notice.
    fn ending_budget(&self) -> usize {
        self.config.setting_usize("inject.ending_budget", 2400)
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

    /// At start, settle the claim intents a dead process left (each committed, aborted or left for its call's retry).
    /// Nothing else in the journal runs: an after-effect is applied only for an answer this process saw leave, so a row
    /// an older binary staged for an answer that may never have left is never replayed.
    pub fn resolve_open_claims(&self) -> Result<(), String> {
        if self.executor.path().exists() {
            self.executor.resolve()?;
        }
        Ok(())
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

    fn evaluate_call_inner(
        &self,
        call: &Call,
        call_id: &str,
        mode: SelectionMode,
        deadline: Option<Instant>,
    ) -> Result<Result<EvaluatedCall, Late>, EvaluationError> {
        if deadline.is_some_and(|d| self.deadline_now() >= d) {
            return Ok(Err(Late::at("before chain evaluation")));
        }

        let event = call.event();
        // The spawn door's lane reservation this call took, if any: carried to the answer's settlement so the
        // subagent's own record, not a TTL, frees it (crate::spawnreserve, step 1 below).
        let mut lane_reservation: Option<ValidatedEffect> = None;
        let mut row_note: Option<String> = None;
        // The seat the caller's key proves (crate::Bound, set once by the duty), by name.
        let proved = call.bound().map(|b| b.seat.as_str());
        let scalars = Scalars::of_call(call);
        let normalized_tool = normalized_tool_for(event, call.payload());

        if let Some(tool) = normalized_tool.filter(|t| SPAWN_TOOLS.contains(t)) {
            let sync_done = event == Event::PostToolUse
                && (tool == DEVIN_SPAWN || !is_async_spawn(call.payload()));
            if event == Event::PostToolUseFailure || sync_done {
                if let Some(id) = call.payload().get("tool_use_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    let _ = crate::spawnreserve::release(&self.config.state_root, id);
                }
            }
        }
        // Release an in-flight spawn reservation immediately if evaluation returns early (Err/Late) or ends in a
        // refusal, so a refused spawn never leaves a stale row/lane lock behind even if settled() is not called.
        struct DropTake<'a> {
            root: &'a Path,
            id: Option<String>,
        }
        impl Drop for DropTake<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.id.take() {
                    let _ = crate::spawnreserve::release(self.root, &id);
                }
            }
        }
        let mut drop_take = DropTake { root: &self.config.state_root, id: None };

        if event == Event::PreToolUse {
            let max_chars = self.config.effective_max_command_chars();
            let gate = check_max_command_chars(&scalars, max_chars).map(|r| ("max-command-chars", r)).or_else(|| {
                crate::holds::nested(&self.config.settings, call.payload()).map(|r| ("nested-spawn", r))
            }).or_else(|| {
                let tool = call.payload().get("tool_name").and_then(Value::as_str).filter(|t| fleetd_seats::helperdoor::SPAWNS.contains(t))?;
                let seat = self.judged_seat(call)?;
                let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                let knobs = fleetd_seats::helperdoor::Knobs::of(&|key| self.config.settings.get(key).and_then(Value::as_f64));
                fleetd_seats::helperdoor::refusal(&self.config.front_state_root().join("seats"), &seat, tool, now, knobs)
                    // Nor while a whole-fleet drain's soft phase stands, or the drain runs.
                    .or_else(|| fleetd_seats::fleetdrain::refusal(&self.config.global_dir, &seat, tool, now))
                    .map(|r| ("restart-door", r))
            }).or_else(|| crate::adapters::unread_write(call.payload()).map(|r| ("unread-write", r)));
            if let Some((rung, refusal)) = gate {
                return Ok(Ok(EvaluatedCall {
                    judgment: Judgment {
                        verdict: Verdict::Refuse { reason: refusal },
                        notes: Vec::new(),
                    },
                    call_id: call_id.to_string(),
                    effects_committed: 0,
                    after: Vec::new(),
                    rung_timings: vec![RungTiming {
                        id: rung.to_string(),
                        wall_ms: 0.0,
                        read_bytes: 0,
                    }],
                    friction: crate::settle::friction::Tally {
                        seat: self.friction_seat(call),
                        ..crate::settle::friction::Tally::refused(rung, &self.config.effective_bypass_prefix())
                    },
                    deferred: Vec::new(),
                    hint: None,
                    staged_notes: Vec::new(),
                    stop_halt: None,
                }));
            }
            let spawns = call.payload().get("tool_name").and_then(Value::as_str).is_some_and(crate::plancases::is_spawn_tool);
            if let Some(seat) = spawns.then(|| self.judged_seat(call)).flatten() {
                let bindings = self.resolve_plan_bindings(&seat, call.payload().get("cwd").and_then(Value::as_str));
                if let Some(refusal) = crate::plancases::refusal(call.payload(), &bindings, &self.config.settings) {
                    return Ok(Ok(EvaluatedCall {
                        judgment: Judgment {
                            verdict: Verdict::Refuse { reason: refusal },
                            notes: Vec::new(),
                        },
                        call_id: call_id.to_string(),
                        effects_committed: 0,
                        after: Vec::new(),
                        rung_timings: vec![RungTiming {
                            id: PLAN_CASES.to_string(),
                            wall_ms: 0.0,
                            read_bytes: 0,
                        }],
                        friction: crate::settle::friction::Tally {
                            seat: self.friction_seat(call),
                            ..crate::settle::friction::Tally::refused(PLAN_CASES, &self.config.effective_bypass_prefix())
                        },
                        deferred: Vec::new(),
                        hint: None,
                        staged_notes: Vec::new(),
                        stop_halt: None,
                    }));
                }
            }
            let (spawn_rows, row_refusal, beside) = self.check_spawn_row_guard(call, proved);
            row_note = beside;
            if let Some(refusal) = row_refusal {
                return Ok(Ok(EvaluatedCall {
                    judgment: Judgment {
                        verdict: Verdict::Refuse { reason: refusal },
                        notes: Vec::new(),
                    },
                    call_id: call_id.to_string(),
                    effects_committed: 0,
                    after: Vec::new(),
                    rung_timings: vec![RungTiming {
                        id: ROW_GUARD.to_string(),
                        wall_ms: 0.0,
                        read_bytes: 0,
                    }],
                    friction: crate::settle::friction::Tally {
                        seat: self.friction_seat(call),
                        ..crate::settle::friction::Tally::refused(ROW_GUARD, &self.config.effective_bypass_prefix())
                    },
                    deferred: Vec::new(),
                    hint: None,
                    staged_notes: Vec::new(),
                    stop_halt: None,
                }));
            }
            let (reservation, refusal) = self.reserve_spawn_lane(call, proved, &spawn_rows);
            if let Some(refusal) = refusal {
                return Ok(Ok(EvaluatedCall {
                    judgment: Judgment {
                        verdict: Verdict::Refuse { reason: refusal },
                        notes: Vec::new(),
                    },
                    call_id: call_id.to_string(),
                    effects_committed: 0,
                    // A refused launch's take is dropped too (settle::answered releases on either outcome).
                    after: reservation.into_iter().collect(),
                    rung_timings: vec![RungTiming {
                        id: SPAWN_GUARD.to_string(),
                        wall_ms: 0.0,
                        read_bytes: 0,
                    }],
                    friction: crate::settle::friction::Tally {
                        seat: self.friction_seat(call),
                        ..crate::settle::friction::Tally::refused(SPAWN_GUARD, &self.config.effective_bypass_prefix())
                    },
                    deferred: Vec::new(),
                    hint: None,
                    staged_notes: Vec::new(),
                    stop_halt: None,
                }));
            }
            lane_reservation = reservation;
            drop_take.id = lane_reservation
                .as_ref()
                .and_then(|e| e.args.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        }

        if event == Event::UserPromptSubmit {
            let environ = call.peer_environ().unwrap_or(&self.config.environ);
            let payload = call.payload();
            let session = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
            let chat_dir = self.config.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()).unwrap_or_default();
            let seat = crate::facts::seat::seat_of(scalars.seat.as_deref(), environ, session, &self.config.state_root, &chat_dir, &self.config.global_dir, self.config.front_state_root());
            let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            if let Some(reason) = crate::prompt_hold::refusal(&self.config.global_dir, seat.as_deref(), payload, now) {
                return Ok(Ok(EvaluatedCall {
                    judgment: Judgment { verdict: Verdict::Refuse { reason }, notes: Vec::new() },
                    call_id: call_id.to_string(),
                    effects_committed: 0,
                    after: Vec::new(),
                    rung_timings: vec![RungTiming { id: "prompt-hold".to_string(), wall_ms: 0.0, read_bytes: 0 }],
                    friction: crate::settle::friction::Tally {
                        seat: self.friction_seat(call),
                        ..crate::settle::friction::Tally::refused("prompt-hold", &self.config.effective_bypass_prefix())
                    },
                    deferred: Vec::new(),
                    hint: None,
                    staged_notes: Vec::new(),
                    stop_halt: None,
                }));
            }
        }

        let mut fence_note: Option<String> = None;
        if event == Event::UserPromptSubmit {
            let (note, block) = self.check_identity_fence(call);
            if let Some(reason) = block {
                return Ok(Ok(EvaluatedCall {
                    judgment: Judgment { verdict: Verdict::Refuse { reason }, notes: Vec::new() },
                    call_id: call_id.to_string(),
                    effects_committed: 0,
                    after: Vec::new(),
                    rung_timings: vec![RungTiming { id: "identity-fence".to_string(), wall_ms: 0.0, read_bytes: 0 }],
                    friction: crate::settle::friction::Tally {
                        seat: self.friction_seat(call),
                        ..crate::settle::friction::Tally::refused("identity-fence", &self.config.effective_bypass_prefix())
                    },
                    deferred: Vec::new(),
                    hint: None,
                    staged_notes: Vec::new(),
                    stop_halt: None,
                }));
            }
            fence_note = note;
        }

        // 1.7. Harmless pre-judge rewrites (`pa grep | head` -> `--limit`, supported `git grep | wc -l` -> `pa grep | wc -l`):
        //      rewritten BEFORE the hosted batch so every rung still judges the rewritten command (zero relaxation).
        let pa_hints = self.config.effective_pa_hints();
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let pre_rewrite = if event == Event::PreToolUse
            && normalized_tool == Some("Bash")
            && self.config.rungs.iter().any(|r| pa_hints.rules.contains(r))
        {
            pa_hints.pre_rewrite(call.payload(), environ.get("PATH").map(String::as_str))
        } else {
            None
        };
        let rewritten_call = pre_rewrite.as_ref().map(|rw| call.with_command(rw.command.clone()));
        let eval_base = rewritten_call.as_ref().unwrap_or(call);

        // 2. Run the hosted batch ONCE through `BoundHostedHost::run_for_settlement`.
        // 2. With the chat-delivery deferral the chat duty's boundary pass answers as it arrives: its beat, the entry it
        //    publishes and its cursor moves are After effects, settled with the answer and never for a call left unanswered.
        let payload = eval_base.payload();
        let text = |key: &str| payload.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let seam = self.config.chat.as_ref().filter(|_| matches!(event, Event::PostToolUse | Event::PostToolUseFailure));
        let seat = seam.and_then(|seam| {
            crate::facts::seat::seat_of(scalars.seat.as_deref(), environ, text("session_id"), &self.config.state_root, seam.0.chat_dir(), &self.config.global_dir, self.config.front_state_root())
        });
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let rest = seat.as_deref().map_or(Ok(None), |s| crate::facts::seat::rest_sig_at(&self.config.global_dir, self.config.front_state_root(), s));
        let held = if rest.as_ref().ok().and_then(|o| o.as_ref()).is_some() {
            seat.as_deref().is_some_and(|s| crate::facts::seat::rest_held(&self.config.global_dir, s, now))
        } else {
            false
        };
        let helper_agent = environ
            .get(fleetd_chat::delivery::HELPER_AGENT_ENV)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let boundary = crate::chatdelivery::Boundary {
            seat: seat.as_deref(),
            harness: text("session_id"),
            session: environ.get("FLEET_CHAT_SESSION").map(String::as_str).filter(|s| !s.is_empty()).or(text("session_id")),
            cwd: text("cwd"),
            sidechain: payload.get("agent_id").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()),
            key_file: environ.get("FLEETD_KEY_FILE").map(String::as_str).filter(|s| !s.is_empty()),
            rest,
            tool_use_id: text("tool_use_id"),
            held,
            global_dir: &self.config.global_dir,
            now,
            payload: Some(&**payload),
            helper_agent,
            tasks: self.config.tasks.get(),
        };
        // The host calls this for every answer, even one it then rejects. Capture the first explicit stop
        // before any Stop-specific downgrade; a batch failure or a late commit is not itself a worker stop.
        let mut late = None;
        let advisory = self.config.deferral_policy().advisory;
        let mut native = |row: &mut crate::host::RuleAnswer| {
            if let Some(seam) = seam {
                crate::chatdelivery::answer(seam, &boundary, row);
            }
            if let RuleVerdict::CannotDecide { fault: Fault::Wall, why } = &row.verdict {
                if why.starts_with(crate::apart::LATE) {
                    late.get_or_insert_with(|| Late { stopped: Some(format!("{}: {why}", row.id)) });
                }
            }
            if let RuleVerdict::CannotDecide { fault, why } = &row.verdict {
                let command = payload.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or("");
                if *fault != Fault::Rule
                    && !why.starts_with(crate::apart::LATE)
                    && row.id == crate::deferral::PUBLIC_PUSH
                    && self.config.deferral_policy().refuses_undecided(&row.id, event, normalized_tool)
                    && self.hosted.as_ref().is_some_and(|h| {
                        crate::deferral::push_may_leave(h.call_facts(call).as_mut(), command, &self.config.settings)
                    })
                {
                    row.verdict = RuleVerdict::Refuse { reason: crate::deferral::unjudged_push(*fault), name: None, cell: None };
                    row.effects.clear();
                }
            }
            // A rule whose answer is a note at most (`judge.advisory_rungs`) that ran out of a budget (its CPU wall, steps,
            // memory or stack) leaves the call to the others and says so, as its deferral does (crate::deferral): the call
            // never fails unavailable for it. Stop's state-claim keeps its own words (gap-state-claim-check.json).
            if let RuleVerdict::CannotDecide { fault: fault @ (Fault::Wall | Fault::Steps | Fault::Memory | Fault::Stack), why } = &row.verdict {
                let text = if event == Event::Stop && row.id == STATE_CLAIM && *fault == Fault::Wall {
                    Some("[fleet state-claim] could not check every claim: not read in time.".to_owned())
                } else if advisory.iter().any(|rung| rung == &row.id) {
                    Some(format!("[fleet {}] did not answer this call ({}: {why}); the call goes on without it.", row.id, fault.name()))
                } else {
                    None
                };
                if let Some(text) = text {
                    row.verdict = RuleVerdict::Note { text };
                    row.effects.clear();
                }
            }
        };
        let timed = deadline.map(|d| eval_base.clone().with_deadline(Some(d)));
        let timed_call = timed.as_ref().unwrap_or(eval_base);
        // The call's one fact host, built on the chain's first run and read by its settle packs too.
        let mut facts = None;
        let (answers, mut rung_timings) = match self.run_hosted_batch(timed_call, normalized_tool, mode, &mut native, &mut facts) {
            Ok(pair) => pair,
            Err(err) => {
                if let Some(stop) = late {
                    return Ok(Err(stop));
                }
                if deadline.is_some_and(|d| self.deadline_now() >= d) {
                    return Ok(Err(Late::at("by the time the hosted batch returned an error")));
                }
                return Err(err);
            }
        };
        if let Some(rec) = call.stop_reads() {
            stop_outcome_reads(rec, &answers);
        }
        let mut answers = answers;
        if event == Event::UserPromptSubmit {
            unsaid_on_background(call, &mut answers, !self.is_stamped_machine(call));
        }
        // A seat with an `inject.seat_keeps` word hears no rung's note of a kind the word leaves out.
        let live = self.live_settings();
        if let Some(words) = live.get(fleetd_infra::seatkeeps::KEY).filter(|w| w.as_array().is_some_and(|w| !w.is_empty())) {
            if let Some(kept) = fleetd_infra::seatkeeps::of_value(Some(words), self.call_seat(call).as_deref()) {
                unsaid_for_seat(&kept, &mut answers);
            }
        }
        if matches!(event, Event::PreToolUse | Event::PostToolUse | Event::PostToolUseFailure) {
            self.filter_angle_wait(event, call, &live, &mut answers);
        }

        // 2.5. Check deadline BEFORE committing any `Phase::Claim` effects.
        if deadline.is_some_and(|d| self.deadline_now() >= d) {
            return Ok(Err(late.unwrap_or_else(|| Late::before_commit(&answers))));
        }

        // 3. Validate the effects; commit the claims before publishing the judgment and stage the after-work with it.
        let (effects_committed, mut after) = if !answers.is_empty() {
            self.commit_effects(call_id, event, eval_base, &answers)?
        } else {
            (0, Vec::new())
        };

        // What the fact readers staged for after the answer (a carried power-compact fold's consumption) rides with it.
        after.extend(eval_base.take_staged());
        // The spawn's lane reservation is released once this answer has left, whatever the batch said: it is the
        // run's own take, not a rule's effect (crate::spawnreserve).
        after.extend(lane_reservation);

        // 4. Compose the hosted answers into a whole-hook Judgment via the single composer.
        let compose_opts = ComposeOptions {
            summary_chars: self.config.effective_summary_chars(),
            refusal_max_chars: self.config.effective_refusal_max_chars(),
            capacity_rungs: self.config.effective_capacity_rungs(),
            bypass_prefix: self.config.effective_bypass_prefix(),
            whole_hook_coverage: true,
            apply_capacity_mutating_exceptions: true,
            deferral: self.config.deferral_policy(),
            prior_art_sweep: self.config.effective_prior_art_sweep(),
            brief_lines_hold: self.config.brief_lines_hold(),
            pa: pa_hints,
        };
        let (mut judgment, composer_rewrite) = compose_answers(eval_base, &answers, &compose_opts)?;
        let over_cap_now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        for answer in &answers {
            if let RuleVerdict::CannotDecide { fault: Fault::FactUnresolved, why } = &answer.verdict {
                if let Some((fact_name, bytes, cap)) = crate::facts::parse_exceeds_cap(why) {
                    crate::facts::notify_guard_over_cap(
                        &self.config.global_dir,
                        self.config.front_state_root(),
                        &self.call_chat_dir(environ),
                        &live,
                        over_cap_now,
                        &answer.id,
                        &fact_name,
                        bytes,
                        cap,
                        false,
                    );
                }
            }
        }
        let mut pre_rewrite_rung: Option<&'static str> = None;
        if let Some(rw) = pre_rewrite {
            if let Verdict::Allow { ref mut updated_input } = judgment.verdict {
                if updated_input.is_none() {
                    *updated_input = eval_base.payload().get("tool_input").and_then(Value::as_object).cloned();
                }
                judgment.notes.extend(rw.note.map(str::to_owned));
                pre_rewrite_rung = Some(rw.rung);
            }
        }
        if let Some(note) = row_note.filter(|_| matches!(judgment.verdict, Verdict::Allow { .. })) {
            judgment.notes.push(note);
        }
        let tool_name = eval_base.payload().get("tool_name").and_then(Value::as_str);
        let deferred = crate::deferral::deferrals(&answers, event, tool_name, &compose_opts.deferral);
        // A class-brief answer the composer said as a note refused nothing, so the ledger counts no refusal for it.
        let held = |a: &&RuleAnswer| compose_opts.brief_lines_hold || a.id != crate::hosted::CLASS_BRIEF || !matches!(a.verdict, RuleVerdict::Missing { .. });
        let counted: Vec<RuleAnswer> = answers.iter().filter(held).cloned().collect();
        let mut friction = crate::settle::friction::Tally::of(
            &counted,
            normalized_tool,
            &compose_opts.capacity_rungs,
            &compose_opts.bypass_prefix,
        );
        // The composer's own rewrite (a heavy `git grep` run as the configured assistant grep, crate::pa_hint) is one more counted row.
        friction.rewrites.extend(composer_rewrite.map(str::to_owned));
        if let Some(rung) = pre_rewrite_rung {
            if !friction.rewrites.iter().any(|r| r == rung) {
                friction.rewrites.push(rung.to_owned());
            }
        }
        // A skipped deferral is a step of its own in the table; a refusing one is the refusal the ledger counts when no
        // rule refused before it.
        for d in &deferred {
            if !d.refuses {
                rung_timings.push(RungTiming { id: format!("(advisory-skip)/{}/{}", d.rule, d.cause), wall_ms: 0.0, read_bytes: 0 });
            }
        }
        // A listed collective protection that could not decide (`hooks.refuse_on_cannot_decide`) refused the call: it is
        // the refusing rung when no rule refused before it, and never also a rung the call went through unsettled.
        let undecided = crate::deferral::undecided(&answers, event, tool_name, &compose_opts.deferral);
        if matches!(judgment.verdict, Verdict::Refuse { .. }) {
            if friction.rung.is_none() {
                friction.rung = deferred.iter().find(|d| d.refuses).map(|d| d.rule.clone()).or_else(|| undecided.first().cloned());
            }
            friction.through.retain(|r| !undecided.contains(r));
            friction.through_facts.retain(|r, _| !undecided.contains(r));
        }
        if crate::adapters::unknown_tool(call.payload()).is_some() {
            friction.through.push("unknown-tool".to_string());
        }
        if friction.writes() || after.iter().any(|e| crate::settle::friction::owns(e) || crate::settle::intent::owns(e)) {
            friction.seat = self.friction_seat(call);
        }
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            self.commit_fable_reasoned_pass(call, &mut judgment, &mut after, friction.seat.as_deref(), deadline);
        }
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            for effect in after.iter().filter(|e| e.op == "hubcost_trap") {
                crate::effects::sinks::write_hubcost_trap(effect, self.config.effects_config.script_mode)
                    .map_err(|e| EvaluationError::Uncertain(format!("hubcost_trap failed: {e}")))?;
            }
        }

        // 4.5. A Stop that lets the turn end runs its settle packs (said-done), explicitly, never as a rung: their effects
        //      ride this answer's settlement and are written only once it has left (crate::settle::after).
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            after.extend(self.settle_packs(timed_call, &mut facts));
        } else { after.retain(|e| e.op != "consume_note"); }

        // 5. Event-specific enrichment across all 12 canonical events.
        let mut staged_notes: Vec<String> = Vec::new();
        let mut stop_halt: Option<String> = None;
        match event {
            Event::UserPromptSubmit => {
                crate::editcheck::sweep(&self.config.global_dir, self.config.front_state_root(), &self.live_settings(), environ, call.payload(), false);
                let prompt = call.payload().get("prompt").and_then(Value::as_str).unwrap_or("");
                let bg_held = crate::settle::prompt::bg_result(prompt)
                    && matches!(judgment.verdict, Verdict::Allow { .. })
                    && !after.iter().any(|e| e.op == "consume_note");
                if let Some(note) = fence_note.filter(|_| !crate::settle::prompt::bg_result(prompt)) {
                    judgment.notes.insert(0, note);
                }
                // AGY post-CHECKPOINT power-compaction owner-words carry (routed agy:PreInvocation -> UserPromptSubmit):
                // runs BEFORE prompt enrichment with beside=0 so owner words always win the full inline_max_bytes cap
                // untouched, and pinned rules yield behind them when the remaining room cannot hold them whole.
                let agy_carry = if matches!(judgment.verdict, Verdict::Allow { .. }) {
                    let agy_conv = call
                        .payload()
                        .get("conversationId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let sidechain = ["agent_id", "agentId", "isSidechain"]
                        .iter()
                        .any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy));
                    if agy_conv.is_some()
                        && !call
                            .bound()
                            .and_then(|b| b.session.as_deref())
                            .is_some_and(|s| Some(s) != agy_conv)
                        && !sidechain
                        && !self.is_stamped_machine(call)
                    {
                        let seat = self.call_seat(call);
                        let live = self.live_settings();
                        let knobs = crate::powercompact::Knobs::new(&self.config.global_dir, &live)
                            .with_state_root(self.config.front_state_root());
                        if knobs.enabled(environ, seat.as_deref()) {
                            let checkpoint = crate::adapters::agy_transcript_checkpoint(call.payload());
                            let inline_max = knobs.inline_max_bytes(seat.as_deref());
                            crate::powercompact::agy_checkpoint_carry(
                                &self.config.global_dir,
                                Some(self.config.front_state_root()),
                                &live,
                                environ,
                                call.payload(),
                                seat.as_deref(),
                                checkpoint,
                                0,
                            )
                            .map(|block| (block, inline_max))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                // Devin main-agent post-compaction owner-words carry (Devin fires PreCompact/PostCompact
                // and never SessionStart(compact); delivered once on the first post-compaction prompt or tool call).
                let devin_carry = if matches!(judgment.verdict, Verdict::Allow { .. })
                    && call.adapter() == Some("devin")
                    && !self.is_stamped_machine(call)
                {
                    let devin_sid = call
                        .payload()
                        .get("session_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let bound_mismatch = call
                        .bound()
                        .and_then(|b| b.session.as_deref())
                        .is_some_and(|s| Some(s) != devin_sid);
                    if devin_sid.is_some() && !bound_mismatch {
                        let seat = self.call_seat(call);
                        let live = self.live_settings();
                        let knobs = crate::powercompact::Knobs::new(&self.config.global_dir, &live)
                            .with_state_root(self.config.front_state_root());
                        let inline_max = knobs.inline_max_bytes(seat.as_deref());
                        crate::powercompact::devin_compact_carry(
                            &self.config.global_dir,
                            Some(self.config.front_state_root()),
                            &live,
                            call.payload(),
                            seat.as_deref(),
                            false,
                        )
                        .map(|(block, consume)| (block, consume, inline_max))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let compact_carry_remaining = agy_carry
                    .as_ref()
                    .map(|(c, inline_max)| (c.len(), *inline_max))
                    .or_else(|| devin_carry.as_ref().map(|(c, _, inline_max)| (c.len(), *inline_max)))
                    .and_then(|(len, inline_max)| {
                        (inline_max > 0).then(|| inline_max.saturating_sub(len.saturating_add(2)))
                    });
                // The lanes' sample rides the answer to its settlement, which writes the prompt's ledgers.
                let mut rendered = self.enrich_user_prompt_submit(call, &mut judgment, compact_carry_remaining, deadline)?;
                let rendered_seat = rendered.seat.clone();
                if bg_held {
                    if self.is_stamped_machine(call) {
                        judgment.notes.clear();
                    } else {
                        const BG_DEFAULT: usize = 480;
                        let budget = match self.config.setting_usize("inject.bg_result_budget", BG_DEFAULT) {
                            0 => BG_DEFAULT,
                            n => n,
                        };
                        let chat_dir = self.call_chat_dir(call.peer_environ().unwrap_or(&self.config.environ));
                        // Render whole notice intact; `keep_directives_within` enforces `budget` whole-notes-only so a
                        // tight budget never silently clips `[fleet posture] ` or truncates owner words without a held count.
                        let bg_notice = crate::prompt_lanes::posture_lane_with_canonical(
                            &self.config.global_dir,
                            Some(&chat_dir),
                            usize::MAX,
                        )
                        .and_then(|n| self.filter_posture_notice(call, prompt, n, &mut rendered));
                        if let Some(ref notice) = bg_notice {
                            judgment.notes.insert(0, notice.clone());
                        }
                        // The mood ask is marked said (`unsaid_on_background`), so the budget does not drop it.
                        let ask: Vec<String> = judgment.notes.iter().filter(|n| n.starts_with("MOOD: last check-in: ")).cloned().collect();
                        // The ending rides in its own room, said once per change: this budget must not drop what is remembered.
                        if let Some(ending) = &rendered.ending { judgment.notes.retain(|n| n != ending); }
                        crate::prompt_lanes::keep_directives_within(&mut judgment.notes, budget, "inject.bg_result_budget");
                        // If `keep_directives_within` held the owner notice, do not stamp it heard in `seen.posture_notice`.
                        if let Some(ref line) = bg_notice {
                            if !judgment.notes.iter().any(|n| n == line) {
                                rendered.posture_notice = None;
                            }
                        }
                        if rendered.ending.is_none() && rendered.posture_notice.is_some() {
                            rendered.ending = rendered.ending_short.take();
                        }
                        judgment.notes.extend(ask);
                        judgment.notes.extend(rendered.ending.clone());
                        rendered.posture = judgment
                            .notes
                            .iter()
                            .filter(|n| n.starts_with("[fleet posture] "))
                            .map(String::len)
                            .sum();
                    }
                } else {
                    self.hold_heard_directives(call, prompt, &mut judgment.notes, &mut rendered);
                }
                if let Some(past) = rendered.posture_over_budget {
                    after.extend(crate::hooktext::over_budget_effect(
                        "away",
                        past,
                        crate::hooktext::POSTURE_LINE_KEY,
                    ));
                }
                after.extend(rendered.effect());
                if matches!(judgment.verdict, Verdict::Allow { .. }) {
                    if let Some((carry, _)) = agy_carry {
                        judgment.notes.insert(0, carry);
                    }
                    if let Some((carry, consume, _)) = devin_carry {
                        judgment.notes.insert(0, carry);
                        after.push(consume);
                    }
                    if let Some(whole) = self.monitor_truncated_owner_wake(call, prompt, rendered_seat.as_deref()) {
                        judgment.notes.insert(0, whole);
                    }
                    {
                        let idle_seat = rendered_seat.clone().or_else(|| self.call_seat(call));
                        let idle_chat = self.call_chat_dir(environ);
                        let idle_settings = self.live_settings();
                        let idle_now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                        if let Some(line) = self.idle_answers.on_prompt(
                            &self.config.global_dir,
                            self.config.front_state_root(),
                            &idle_chat,
                            &idle_settings,
                            call.payload(),
                            idle_seat.as_deref(),
                            prompt,
                            idle_now,
                        ) {
                            judgment.notes.push(line);
                        }
                        if !bg_held
                            && !self.is_stamped_machine(call)
                            && crate::prompt_lanes::classify_prompt_arrival(call.payload(), prompt) == "typed"
                            && !crate::settle::owner_provenance::upkeep_prompt(prompt, &idle_settings)
                            && crate::settle::owner_provenance::hook_prompt(
                                call.payload(),
                                prompt,
                                &self.config.global_dir,
                                &idle_settings,
                            ) != crate::settle::owner_provenance::HookPrompt::Other
                        {
                            if let Some(seat) = idle_seat.as_deref() {
                                let ledger = fleetd_infra::stepins::said_done_path(&self.config.global_dir);
                                if let Ok((bytes, start)) = fleetd_infra::filecache::read_tail(
                                    &ledger,
                                    fleetd_infra::stepins::SAID_DONE_MAX_BYTES,
                                ) {
                                    let folded = fleetd_infra::stepins::fold_owner_promises_tail(
                                        &bytes,
                                        start,
                                        Some(seat),
                                        idle_now,
                                    );
                                    if let Some(note) = folded
                                        .get(seat)
                                        .and_then(|list| fleetd_infra::stepins::format_prompt_promises_note(list))
                                    {
                                        judgment.notes.push(note);
                                    }
                                }
                            }
                        }
                    }
                    if !crate::settle::prompt::bg_result(prompt) {
                        let state_dir = self.config.global_dir.join(".state");
                        let stop = fleetd_bones::health_passes::andon::prompt_line(&state_dir, None).and_then(|_| {
                            let seat = rendered_seat.or_else(|| self.call_seat(call));
                            fleetd_bones::health_passes::andon::prompt_line(&state_dir, seat.as_deref())
                        });
                        if let Some(line) = stop {
                            judgment.notes.insert(0, line);
                        }
                    }
                }
            }
            Event::SubagentStart => {
                let _ = self.enrich_subagent_start(call, &mut judgment)?;
                crate::history::History::started(&self.config.global_dir, &self.live_settings(), call.payload(), self.call_seat(call));
            }
            Event::PreCompact | Event::PostCompact => {
                let environ = call.peer_environ().unwrap_or(&self.config.environ);
                let devin_env;
                let pc_environ = if call
                    .harness_words()
                    .get("FLEET_AGENT_HARNESS")
                    .is_some_and(|h| h.trim().eq_ignore_ascii_case("devin"))
                    && !environ.get("FLEET_AGENT_HARNESS").is_some_and(|h| h.trim().eq_ignore_ascii_case("devin"))
                {
                    let mut m = environ.clone();
                    m.insert("FLEET_AGENT_HARNESS".to_string(), "devin".to_string());
                    devin_env = m;
                    &devin_env
                } else {
                    environ
                };
                let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
                let live_settings = self.live_settings();
                if let crate::powercompact::CallerSeat::Seat(seat) =
                    crate::powercompact::caller_seat(call.bound(), session, || self.compact_seat(call, pc_environ))
                {
                    let (hint, mut capture) = crate::powercompact::precompact_in(
                        Some(self.config.front_state_root()),
                        &self.config.global_dir,
                        &live_settings,
                        pc_environ,
                        call.payload(),
                        seat.as_deref(),
                        event == Event::PostCompact,
                    );
                    if let Some(effect) = capture.as_mut() {
                        let (power, folded) = {
                            let cap = effect.args.get("capture").and_then(Value::as_object);
                            (
                                cap.and_then(|c| c.get("power")).and_then(Value::as_bool).unwrap_or(false),
                                cap.and_then(|c| c.get("session")).and_then(Value::as_str).unwrap_or("").to_string(),
                            )
                        };
                        if power {
                            if let Some(root) = self.config.fallback_root.get() {
                                let generation = crate::powercompact::fallback::rules_generation();
                                let laid = fleetd_seats::profiles::laid(&live_settings, Some(self.config.front_state_root()), &self.config.global_dir, seat.as_deref());
                                let no_rules = fleetd_infra::seatkeeps::of_value(live_settings.get(fleetd_infra::seatkeeps::KEY), seat.as_deref())
                                    .is_some_and(|kept| !kept.contains("rules"));
                                let rules = if no_rules { String::new() } else { self.lane.rules_restore(call.payload(), laid.as_ref()).unwrap_or_default() };
                                // A start that gets no answer still prints what the seat measured as its best.
                                let best = self.call_seat(call).map_or_else(String::new, |s| {
                                    crate::powercompact::seat_pages(&self.config.global_dir, Some(self.config.front_state_root()), &live_settings, &s)
                                });
                                let rules = [rules, best].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
                                if let Some(cap) = effect.args.get_mut("capture").and_then(Value::as_object_mut) {
                                    cap.insert("rules".to_string(), json!(rules));
                                    cap.insert("rules_gen".to_string(), json!(generation));
                                }
                                crate::powercompact::fallback::publish_pointer(
                                    &crate::powercompact::fallback::folder(root),
                                    &folded,
                                    &rules,
                                    generation,
                                );
                            }
                        }
                    }
                    judgment.notes.extend(hint);
                    after.extend(capture);
                    if event == Event::PostCompact {
                        self.model_moment(call, environ, seat.clone(), fleetd_seats::duty::model::Moment::Compact);
                    }
                }
                if event == Event::PreCompact {
                    after.extend(crate::sessionstart::precompact_boundary_effect(
                        call,
                        &self.config.environ,
                        &live_settings,
                    ));
                }
            }
            Event::SubagentStop => {
                let chat_dir = self.call_chat_dir(environ);
                let chat_s = chat_dir.to_string_lossy().into_owned();
                if let Some(agent) = payload.get("agent_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    if let Some(sid) = text("session_id") {
                        if let Ok(eff) = ValidatedEffect::from_value(&json!({"op": "subagent_tombstone", "args": {"agent": agent, "chat_dir": chat_s, "session": sid}})) { after.push(eff); }
                    }
                    if let Some(seat) = crate::facts::seat::seat_of(proved, environ, text("session_id"), &self.config.state_root, &chat_dir, &self.config.global_dir, self.config.front_state_root()) {
                        if let Ok(eff) = ValidatedEffect::from_value(&json!({"op": "saecho_sweep", "args": {"agent_id": agent, "chat_dir": chat_s, "session_id": payload.get("session_id").cloned().unwrap_or(Value::Null), "transcript_path": payload.get("transcript_path").and_then(Value::as_str), "agent_transcript_path": payload.get("agent_transcript_path").and_then(Value::as_str), "seat": seat}})) { after.push(eff); }
                    }
                }
            }
            // THE DELEGATE MARK (crate::chatdelivery::mark_delegate): a delegate's chat read, ack, search or wait marks the
            // session it runs as, written here so the mark is on disk before an admitted PreToolUse answer leaves.
            Event::PreToolUse | Event::PostToolUse => {
                self.idle_answers.on_tool(call.payload());
                if event == Event::PreToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) && !judgment.notes.is_empty() {
                    let acts: Vec<String> = self.config.settings.get(SEND_ACTS).and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
                    if let Some(line) = scalars.command.as_deref().and_then(|c| send_line(&acts, c)) {
                        judgment.notes.push(line);
                    }
                }
                if event == Event::PreToolUse {
                    if let Some(reason) = matches!(judgment.verdict, Verdict::Allow { .. })
                        .then(|| {
                            crate::chatdelivery::claims_the_seats_run(payload)
                                .or_else(|| crate::chatdelivery::claims_a_helpers_run(payload))
                        })
                        .flatten()
                    {
                        judgment.notes.clear();
                        judgment.verdict = Verdict::Refuse { reason };
                        friction.rung = Some("chat-own-call".to_string());
                        friction.seat = self.friction_seat(call);
                    }
                    if let Verdict::Allow { updated_input } = &mut judgment.verdict {
                        let own = crate::chatdelivery::own_call(
                            &self.call_chat_dir(environ), &self.config.global_dir, payload, updated_input.is_some())
                            .or_else(|| crate::chatdelivery::helper_call(payload, updated_input.is_some()));
                        let given = payload.get("tool_input").and_then(Value::as_object);
                        if let (Some(own), Some(given)) = (own, given) {
                            let input = updated_input.get_or_insert_with(|| given.clone());
                            if let Some(command) = input.get("command").and_then(Value::as_str).map(|c| crate::hubcost::prefixed(&self.config.state_root, c, &own)) {
                                input.insert("command".into(), Value::String(command));
                            }
                        }
                    }
                }
                if event == Event::PostToolUse || matches!(judgment.verdict, Verdict::Allow { .. }) {
                    crate::chatdelivery::mark_delegate(&self.call_chat_dir(environ), &self.config.global_dir, payload, environ);
                }
                // `edit_check.*`: an edit tool's call records (session, path) for the off-clock checker. The
                // observation is here, not in settlement, because the check must run under the caller's
                // environment — which only the chain holds. On PreToolUse, note any non-passive/non-readonly
                // tool start so an interrupted call still triggers the turn-end sweep.
                if event == Event::PreToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) {
                    crate::editcheck::note_tool_start(&self.config.global_dir, &self.live_settings(), call.payload());
                }
                if event == Event::PostToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) {
                    crate::editcheck::observe(&self.config.global_dir, self.config.front_state_root(), &self.live_settings(), environ, call.payload());
                }
                if event == Event::PostToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) && call.adapter() == Some("devin") {
                    self.enrich_devin_post_tool(call, &mut judgment, &mut after)?;
                }
                if event == Event::PostToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) && !self.is_stamped_machine(call) {
                    self.deliver_post_compact_rules_on_tool(call, &mut judgment, &mut after)?;
                }
                if event == Event::PostToolUse {
                    staged_notes.extend(self.brief_lost(call, event));
                }
            }
            Event::Stop => {
                crate::editcheck::sweep(&self.config.global_dir, self.config.front_state_root(), &self.live_settings(), environ, call.payload(), true);
                let seat = self.call_seat(call);
                let now = UtcTimestamp::now().map_or(0, |t| t.unix_parts().0);
                let settings = self.live_settings();
                let allowed = matches!(judgment.verdict, Verdict::Allow { .. });
                let away_refuse = if allowed {
                    crate::away_ending::stop_ending(
                        &self.config.global_dir,
                        &settings,
                        environ,
                        call.payload(),
                        seat.as_deref(),
                        now,
                    )
                } else {
                    None
                };
                let idle_action = self.idle_answers.on_stop(
                    &self.config.global_dir,
                    self.config.front_state_root(),
                    &self.call_chat_dir(environ),
                    &settings,
                    call.payload(),
                    seat.as_deref(),
                    now as f64,
                    allowed && away_refuse.is_none(),
                );
                if allowed {
                    let stop_refuse = away_refuse.or_else(|| match idle_action {
                        crate::idle_answers::StopAction::Warn(reason) => Some(reason),
                        crate::idle_answers::StopAction::Halt(reason) => {
                            stop_halt = Some(reason);
                            None
                        }
                        crate::idle_answers::StopAction::None => None,
                    });
                    if let Some(reason) = stop_refuse {
                        judgment.verdict = Verdict::Refuse { reason };
                    } else {
                        let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
                        let home = self.config.environ.get("HOME").map(String::as_str);
                        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
                        let heard = || matches!(crate::settle::prompt::heard_ending(&seen_dir, session), Ok(Some(pair)) if pair[0] == "passive");
                        if !self.is_stamped_machine(call)
                            && crate::away_ending::missed_marker(&self.config.global_dir, &settings, call.payload(), seat.as_deref(), now as f64, heard)
                        {
                            crate::settle::prompt::forget_ending(&seen_dir, session);
                        }
                        self.model_moment(call, environ, seat, fleetd_seats::duty::model::Moment::TurnEnd);
                    }
                }
            }
            Event::SessionStart if text("source") == Some("compact") && text("agent_id").is_some_and(|a| !a.trim().is_empty()) => {
                let headless = text("agent_type") == Some(crate::duty::HEADLESS_HELPER);
                if !headless {
                    let mut rules_judgment = Judgment { verdict: Verdict::Allow { updated_input: None }, notes: Vec::new() };
                    let pinned = self.enrich_subagent_start(call, &mut rules_judgment)?;
                    let settings = self.live_settings();
                    let harness = call.adapter().unwrap_or(crate::answer_limit::CLAUDE);
                    let used_utf16 = |notes: &[String]| -> usize { notes.iter().map(|n| n.encode_utf16().count() + 2).sum() };
                    let lead_room = crate::answer_limit::limit(&settings, harness)
                        .map(|lim| lim.saturating_sub(used_utf16(&judgment.notes) + used_utf16(&rules_judgment.notes) + 512));
                    staged_notes.extend(rules_judgment.notes);
                    let told = crate::history::told_again(call.payload(), self.carry_chars(call, crate::history::LEAD_CHARS), self.carry_chars(call, crate::history::BRIEF_CHARS));
                    if let Some(lead) = told.lead {
                        match lead_room {
                            Some(room) if room >= 400 && lead.encode_utf16().count() > room => {
                                let mut used = 0usize;
                                let end = lead.char_indices().find(|(_, c)| { used += c.len_utf16(); used > room }).map_or(lead.len(), |(at, _)| at);
                                let cut = lead[..end].rfind('\n').filter(|&at| at > 0).unwrap_or(end);
                                let head = &lead[..cut];
                                let tail = lead[cut..].strip_prefix('\n').unwrap_or(&lead[cut..]);
                                if !head.is_empty() {
                                    staged_notes.push(head.to_owned());
                                }
                                if !tail.is_empty() {
                                    staged_notes.push(tail.to_owned());
                                }
                            }
                            _ => staged_notes.push(lead),
                        }
                    }
                    if let Some(brief) = told.brief {
                        staged_notes.push(brief);
                    }
                    if text("agent_type") == Some("agy-subagent") {
                        if let (Some(pinned_text), Some(session)) = (pinned, text("session_id").or_else(|| text("conversationId"))) {
                            let digest = crate::settle::prompt::pinned_digest(&pinned_text);
                            after.extend(crate::settle::prompt::session_pinned_effect(session, &digest));
                        }
                    }
                } else {
                    let pinned = self.enrich_subagent_start(call, &mut judgment)?;
                    if let (Some(pinned_text), Some(session)) = (pinned, text("session_id").or_else(|| text("conversationId"))) {
                        let digest = crate::settle::prompt::pinned_digest(&pinned_text);
                        after.extend(crate::settle::prompt::session_pinned_effect(session, &digest));
                    }
                    let said = judgment.notes.iter().map(|n| n.chars().count() + 1).sum();
                    judgment.notes.extend(self.runner_again(call, said));
                }
            }
            // A headless helper or agy subagent never fires SubagentStart and its prompt hooks are silenced by
            // `is_stamped_machine`, so its fresh SessionStart delivers its standing brief and always-on rules once.
            Event::SessionStart
                if matches!(text("source"), None | Some("startup" | "clear" | ""))
                    && text("agent_id").is_some_and(|a| !a.trim().is_empty())
                    && matches!(text("agent_type"), Some(crate::duty::HEADLESS_HELPER | "agy-subagent")) =>
            {
                if let (Some(pinned_text), Some(session)) = (
                    self.enrich_subagent_start(call, &mut judgment)?,
                    text("session_id").or_else(|| text("conversationId")),
                ) {
                    let digest = crate::settle::prompt::pinned_digest(&pinned_text);
                    after.extend(crate::settle::prompt::session_pinned_effect(session, &digest));
                }
                if let (Some(helper_agent), Some(session), Some(seat)) = (
                    helper_agent,
                    text("session_id").or_else(|| text("conversationId")),
                    self.call_seat(call),
                ) {
                    let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                    if let Some(effect) = crate::chatdelivery::seed_helper_row_start(
                        &self.config.global_dir,
                        session,
                        &seat,
                        helper_agent,
                        self.config.tasks.get(),
                        now,
                    ) {
                        if let Ok(valid) = ValidatedEffect::from_host_effect(&effect) {
                            after.push(valid);
                        }
                    }
                }
            }
            Event::PostToolUseFailure => {
                self.idle_answers.on_tool(call.payload());
                crate::editcheck::note_tool_failure(&self.config.global_dir, &self.live_settings(), call.payload());
                staged_notes.extend(self.brief_lost(call, event));
                if matches!(judgment.verdict, Verdict::Allow { .. }) && call.adapter() == Some("devin") {
                    self.enrich_devin_post_tool(call, &mut judgment, &mut after)?;
                }
            }
            Event::SessionStart
            | Event::SessionEnd
            | Event::StopFailure => {}
        }

        // 5.5. A pane send's custody is written now, with every rule heard: a refused call changes no record, and an Enter
        //      whose record another call spent first is refused here, before any answer leaves (crate::panecustody).
        let (mine, rest): (Vec<_>, Vec<_>) = after.into_iter().partition(crate::panecustody::owns);
        after = rest;
        let (typed, custody): (Vec<_>, Vec<_>) = mine.into_iter().partition(|e| e.op == crate::panecustody::TYPED);
        if !custody.is_empty() && matches!(judgment.verdict, Verdict::Allow { .. }) {
            let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            let settings = self.live_settings();
            if let Err(reason) = crate::panecustody::commit(&self.config.global_dir, &settings, &self.config.effects_config, &custody, now) {
                judgment.notes.clear();
                judgment.verdict = Verdict::Refuse { reason };
                friction.rung = Some("pane-typing".to_string());
                friction.seat = self.friction_seat(call);
            }
        }
        // The typed record, once nothing is left that could refuse the send: written now, ahead of the keys.
        if !typed.is_empty() && matches!(judgment.verdict, Verdict::Allow { .. }) {
            let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            for e in crate::panecustody::typed(&self.config.global_dir, &self.live_settings(), &typed, now) {
                crate::settle::saiddone::swallow(&self.config.global_dir, "panetyped.record", &format!("{:?}", e.kind()), &e.to_string());
            }
        }

        let mut hint = None;
        // `edit_check.*` findings ride the soonest answer that can carry notes — the context events whose render
        // puts judgment.notes into additionalContext. A Stop's answer renders none, so a turn-end finding surfaces
        // on the next prompt's first context event instead of being spent unseen.
        if matches!(judgment.verdict, Verdict::Allow { .. })
            && matches!(
                event,
                Event::PreToolUse
                    | Event::PostToolUse
                    | Event::PostToolUseFailure
                    | Event::SubagentStart
                    | Event::SessionStart
                    | Event::UserPromptSubmit
            )
        {
            crate::editcheck::deliver(&self.config.global_dir, call.payload(), &mut judgment.notes, &mut after);
            crate::askedpane::deliver(&self.config.global_dir, &self.config.state_root, call.payload(), &mut judgment.notes, &mut after);
            crate::turnnote::deliver(&self.config.global_dir, &self.config.state_root, call.payload(), &mut judgment.notes, &mut after);
            // A helper of a seat whose restart is due is told once, at its next call, to commit and note where it is.
            if let (Some(agent), true) = (call.payload().get("agent_id").and_then(Value::as_str), matches!(event, Event::PreToolUse | Event::PostToolUse | Event::PostToolUseFailure)) {
                if let Some(seat) = self.judged_seat(call) {
                    let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                    judgment.notes.extend(fleetd_seats::helperdoor::tell(&self.config.front_state_root().join("seats"), &seat, agent, now));
                }
            }
            if event == Event::PreToolUse {
                if let Some(note) = self.grep_hint(call, &compose_opts.pa, composer_rewrite.is_some()) {
                    judgment.notes.push(note);
                }
                // OpenCode has no PostToolUse; its plugin appends PreToolUse additionalContext to the tool answer.
                if call.adapter() == Some("opencode") && helper_agent.is_some() {
                    let oc_seat = self.call_seat(call);
                    let oc_boundary = crate::chatdelivery::Boundary {
                        seat: oc_seat.as_deref(),
                        harness: text("session_id"),
                        session: environ.get("FLEET_CHAT_SESSION").map(String::as_str).filter(|s| !s.is_empty()).or(text("session_id")),
                        cwd: text("cwd"),
                        sidechain: true,
                        key_file: environ.get("FLEETD_KEY_FILE").map(String::as_str).filter(|s| !s.is_empty()),
                        rest: Ok(None),
                        tool_use_id: text("tool_use_id"),
                        held: false,
                        global_dir: &self.config.global_dir,
                        now,
                        payload: Some(&**payload),
                        helper_agent,
                        tasks: self.config.tasks.get(),
                    };
                    if let Some((note, effect)) = crate::chatdelivery::helper_row_comments(&oc_boundary) {
                        if let Some(text) = note {
                            judgment.notes.push(text);
                        }
                        if let Ok(valid) = ValidatedEffect::from_host_effect(&effect) {
                            after.push(valid);
                        }
                    }
                }
            }
            if matches!(event, Event::PostToolUse | Event::PostToolUseFailure) {
                if let Some((note, hold)) = crate::pa_hint::test_failure::note(
                    &self.config, call.peer_environ().unwrap_or(&self.config.environ), &compose_opts.pa.assistant, call.payload(), event == Event::PostToolUseFailure, &self.pending_hints,
                ) {
                    hint = Some(hold);
                    judgment.notes.push(note);
                }
                judgment.notes.extend(crate::pa_hint::test_failure::unparsed(call.payload(), &self.config.state_root).map(str::to_string));
                judgment.notes.extend(self.history.note(
                    &self.config.global_dir, &self.live_settings(), call.payload(), || self.call_seat(call),
                ));
            }
            if matches!(event, Event::UserPromptSubmit | Event::PreToolUse) {
                if let Some(note) = self.history.seat_moment(&self.config.global_dir, &self.live_settings(), call.payload(), event, self.call_seat(call)) {
                    judgment.notes.push(note);
                }
            }
        }

        // Every notice is joined: one that only explains, and this context has heard, is left out (crate::answer_limit).
        crate::answer_limit::explain_once(&self.config.state_root, event, call.payload(), &mut judgment, &mut after);

        // A refused or missing answer renders no door note (adapters.rs drops judgment.notes on PreToolUse deny),
        // so door-note latches must not be spent or stamp `door-last-line` when another rung refused the call.
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            // Keep the reservation alive until delivery settlement / transcript correlation / PostToolUse.
            drop_take.id = None;
        } else {
            after.retain(|e| {
                e.op != "spawn_reservation"
                    && (e.op != "mark_scope_note"
                        || !e.args.get("steer").and_then(Value::as_str).is_some_and(crate::door_index::is_door_steer))
            });
        }

        Ok(Ok(EvaluatedCall {
            judgment,
            call_id: call_id.to_string(),
            effects_committed,
            after,
            rung_timings,
            friction,
            deferred,
            hint,
            staged_notes,
            stop_halt,
        }))
    }

    /// The call's settle packs ([`SETTLE_PACKS`]) run through the bound host with the call's own facts (the caller's environment names the seat, the payload its main-chain transcript).
    fn settle_packs(&self, call: &Call, facts: &mut Option<Box<dyn FactHost>>) -> Vec<ValidatedEffect> {
        let (Some(hosted), Some(manifest)) = (self.hosted.as_ref(), self.manifest.as_ref()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &(id, event, at, op) in SETTLE_PACKS {
            if event != call.event() || manifest.digest(id).is_none() {
                continue;
            }
            let fault = |msg: String| crate::settle::saiddone::swallow_effect(at, "RuleFault", &msg);
            let facts = facts.get_or_insert_with(|| hosted.call_facts(call));
            let answer = BoundHostedHost::bind(hosted, manifest, &self.expected_engine)
                .and_then(|bound| bound.run_settle(call, &[id], facts))
                .ok()
                .and_then(|mut rows| rows.pop());
            let Some(answer) = answer else {
                out.push(fault(format!("{id}.rulehost_no_answer")));
                continue;
            };
            match answer.verdict {
                RuleVerdict::Abstain => {
                    for effect in answer.effects.iter().filter(|e| e.op == op) {
                        match ValidatedEffect::from_host_effect(effect) {
                            Ok(valid) => out.push(valid),
                            Err(e) => out.push(fault(format!("{id}.effect:{e:?}"))),
                        }
                    }
                }
                RuleVerdict::CannotDecide { why, fault: f } => out.push(fault(format!("{}:{why}", f.name()))),
                other => out.push(fault(format!("{id}.unexpected:{}", other.kind()))),
            }
        }
        out
    }

    /// The pa call for an admitted grep of a seat `pa_hint.grep_hint_seats` names, at most once per
    /// `pa_hint.grep_hint_every_s` per seat (crate::pa_hint). The seat is resolved only for a call that has a hint.
    fn grep_hint(&self, call: &Call, pa: &crate::pa_hint::PaHints, rewrote: bool) -> Option<String> {
        if pa.grep_hint_seats.is_empty() {
            return None;
        }
        let note = pa.grep_hint(call.payload(), rewrote)?;
        let seat = self.call_seat(call).filter(|seat| pa.hints_seat(seat))?;
        let every = std::time::Duration::from_secs(pa.grep_hint_every_s);
        self.grep_hints.take(&seat, self.deadline_now(), every).then_some(note)
    }

    /// A headless helper's order and row for its own compaction ([`crate::history::order_again`]). The row is read as it stands,
    /// never from a hook's last copy; that read waits on the record's lock, so it has [`ROW_WAIT`] on a thread of its own.
    fn runner_again(&self, call: &Call, said: usize) -> Option<String> {
        let agent = call.payload().get("agent_id").and_then(Value::as_str)?;
        let id = self.call_seat(call).and_then(|seat| fleetd_seats::duty::helper_row(agent, &seat));
        let row = match (&id, self.config.tasks.get()) {
            (None, _) => Err("its mark names no row of this seat".to_owned()),
            (_, None) => Err("the task record is not open here".to_owned()),
            (Some(id), Some(tasks)) => {
                let (tell, hear) = std::sync::mpsc::channel();
                let (tasks, id) = (Arc::clone(tasks), id.clone());
                std::thread::Builder::new().name("runner-row".into())
                    .spawn(move || fleetd_infra::dutyio::fold("runner-row", || { let _ = tell.send(tasks.row(&id)); }))
                    .map_err(|e| e.to_string())
                    .and_then(|_| hear.recv_timeout(ROW_WAIT).unwrap_or_else(|_| Err(format!("no answer in {} s", ROW_WAIT.as_secs()))))
            }
        };
        crate::history::order_again(call.payload(), id.as_deref(), row, said)
    }

    /// The seat a rule that only refuses or tells judges this call by: the one its key proves, else the one it names. A Claude
    /// seat's hook is unsigned, so a rule that waits for the proof is off for every Claude seat. Whatever grants, spends or
    /// acts as the seat asks [`Call::bound`] and never this.
    fn judged_seat(&self, call: &Call) -> Option<String> {
        call.bound().map(|b| b.seat.clone()).filter(|s| !s.is_empty()).or_else(|| self.call_seat(call))
    }

    /// A `compaction.*_chars` setting as this call's seat has it.
    fn carry_chars(&self, call: &Call, key: &str) -> usize {
        carry_chars(&self.live_settings.current(), &self.config.global_dir, self.call_seat(call).as_deref(), key)
    }

    /// A helper's brief once more, when the answer that told it after its compaction never reached its chat.
    fn brief_lost(&self, call: &Call, event: Event) -> Option<String> {
        let payload = call.payload();
        payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.trim().is_empty())?;
        crate::answer_limit::brief_owed(Some(self.config.front_state_root()), event, payload, |since, at| crate::history::brief_arrived(payload, since, at))
            .then(|| crate::history::told_again(payload, 0, self.carry_chars(call, crate::history::BRIEF_CHARS)).brief)?
    }

    /// Resolve the seat a call speaks for: caller env `FLEET_CHAT_NAME`/`MELD_CHAT_NAME`, else the seat its key proves
    /// (crate::Bound), else chat roster session binding.
    fn call_seat(&self, call: &Call) -> Option<String> {
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let session = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let chat_dir = environ
            .get("FLEET_CHAT_DIR")
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| self.config.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()));
        crate::facts::seat::chat_name(environ, &self.config.global_dir, self.config.front_state_root())
            .or_else(|| call.bound().map(|b| b.seat.clone()).filter(|s| !s.is_empty()))
            .or_else(|| session.zip(chat_dir).and_then(|(sid, dir)| crate::facts::seat::roster_seat(&dir, sid)))
    }

    fn model_moment(&self, call: &Call, environ: &BTreeMap<String, String>, seat: Option<String>, moment: fleetd_seats::duty::model::Moment) {
        use fleetd_seats::duty::model::{apply_pending_at, has_boundary_work};
        if call.payload().get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.trim().is_empty()) { return; }
        let (Some(seat), Some(root)) = (seat, self.config.fallback_root.get().cloned()) else { return };
        if !has_boundary_work(&self.config.global_dir, &root, &seat, moment) { return; }
        let (global, chat) = (self.config.global_dir.clone(), self.call_chat_dir(environ));
        let store = fleetd_chat::store::resolve_chat_store(&global, Some((&chat, &root)));
        let tell = Arc::new(move |to: &str, text: &str, key: &str| {
            let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| format!("the machine key does not read: {e}"))?;
            let lane = store.resolve_dm_target(&fleetd_chat::store::dm_room(to)).map_err(|e| e.to_string())?;
            let addressed = fleetd_chat::store::address_dm_text(to, text);
            fleetd_chat::post::machine_row(&store, &lane, "seat-events", &addressed, seed.as_ref(), Some(key)).map(|_| ()).map_err(|e| e.to_string())
        });
        let _ = std::thread::Builder::new().name("seat-model-boundary".into()).spawn(move || {
            let _ = fleetd_infra::dutyio::fold("seat-model-boundary", || apply_pending_at(&global, &root, Some(chat), tell, &seat, moment));
        });
    }

    /// `friction._seat`: caller seat filtered to valid friction tokens.
    fn friction_seat(&self, call: &Call) -> Option<String> {
        self.call_seat(call).filter(|n| crate::settle::friction::token(n))
    }

    fn compact_seat(&self, call: &Call, environ: &BTreeMap<String, String>) -> Option<String> {
        let session = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let chat_dir = crate::facts::call_chat_dir(
            environ,
            self.config.chat.as_ref().map(|seam| seam.0.chat_dir()),
            &self.config.settings,
            &self.config.global_dir,
        );
        crate::facts::seat::seat_of(None, environ, session, &self.config.global_dir.join(".state").join("hooks"), &chat_dir, &self.config.global_dir, self.config.front_state_root())
    }

    /// The chat folder a call's lifecycle records live under: the caller's FLEET_CHAT_DIR, else the wired chat duty's,
    /// else the front's own placing (crate::facts::call_chat_dir).
    fn call_chat_dir(&self, environ: &BTreeMap<String, String>) -> PathBuf {
        crate::facts::call_chat_dir(
            environ,
            self.config.chat.as_ref().map(|seam| seam.0.chat_dir()),
            &self.config.settings,
            &self.config.global_dir,
        )
    }

    fn run_hosted_batch(
        &self,
        call: &Call,
        normalized_tool: Option<&str>,
        mode: SelectionMode,
        native: &mut dyn FnMut(&mut RuleAnswer),
        facts: &mut Option<Box<dyn FactHost>>,
    ) -> Result<(Vec<RuleAnswer>, Vec<RungTiming>), EvaluationError> {
        let (Some(hosted), Some(manifest)) = (self.hosted.as_ref(), self.manifest.as_ref()) else {
            return match self.config.config_state {
                ConfigState::Absent => Err(EvaluationError::Selection(SelectionError::Unknown(
                    UnknownSelection::ConfigAbsent,
                ))),
                ConfigState::Unreadable => Err(EvaluationError::Selection(
                    SelectionError::Unsettled(
                        crate::hosted::selection::UnsettledSelection::ConfigUnreadable,
                    ),
                )),
                ConfigState::Configured => Ok((Vec::new(), Vec::new())),
            };
        };

        let order_refs: Vec<&str> = self.config.rungs.iter().map(String::as_str).collect();
        let on_storage: Vec<Vec<On<'_>>> = self
            .config
            .descriptors
            .iter()
            .map(|d| {
                d.on.iter()
                    .map(|on| match on {
                        OwnedOn::Event(ev) => On::Event(*ev),
                        OwnedOn::Tool(ev, tool) => On::Tool(*ev, tool.as_str()),
                    })
                    .collect()
            })
            .collect();
        let desc_refs: Vec<SelectionDescriptor<'_>> = self
            .config
            .descriptors
            .iter()
            .zip(on_storage.iter())
            .map(|(d, on)| SelectionDescriptor {
                id: d.id.as_str(),
                on: on.as_slice(),
                dispatch: d.dispatch,
            })
            .collect();

        let selection = match self.config.config_state {
            ConfigState::Absent => ServerSelection::Absent,
            ConfigState::Unreadable => ServerSelection::Unreadable,
            ConfigState::Configured => ServerSelection::Configured {
                order: &order_refs,
                descriptors: &desc_refs,
            },
        };

        let auth_hook = AuthenticatedHook::new(call, normalized_tool, mode);
        let bound = BoundHostedHost::bind(hosted, manifest, &self.expected_engine)?;
        let facts = facts.get_or_insert_with(|| hosted.call_facts(call));
        match bound.run_for_settlement_answering(&auth_hook, &selection, facts, native) {
            Ok((checked, raw_timings)) => {
                let answers = checked.answers().to_vec();
                let timings = raw_timings
                    .into_iter()
                    .map(|(id, wall_ms, read_bytes)| RungTiming { id, wall_ms, read_bytes })
                    .collect();
                Ok((answers, timings))
            }
            Err(EvaluationError::Selection(SelectionError::Unknown(
                UnknownSelection::NoMatchingRules,
            ))) => Ok((Vec::new(), Vec::new())),
            Err(err) => Err(err),
        }
    }

    fn resolve_plan_bindings(
        &self,
        seat: &str,
        cwd: Option<&str>,
    ) -> Result<Vec<fleetd_tasks::PlanAssignment>, String> {
        if let Some(tasks) = self.config.tasks.get() {
            return tasks.active_plan_assignments(seat, cwd);
        }
        fleetd_tasks::Tasks::open(&self.config.global_dir)
            .active_plan_assignments_if_present(seat, cwd)
    }

    /// The seat's cap as `subagent_cap.ts` reads it (measured `subagent_cap.qualification.cap`, else `subagent_cap.limit`):
    /// `None` when it does not read (the rule defers), or when it reads 0 (a walled pool: the rule refuses with its own
    /// words and mood blocker, so this guard takes no lane ahead of it).
    fn spawn_reserve_limit(&self, call: &Call, seat: Option<&str>) -> Option<i64> {
        let seat = seat.filter(|s| !s.is_empty())?;
        let mut host = self.fact_host(call);
        let mut ask = |fact: &str| host.read(fact, &Value::String(seat.to_owned())).ok();
        if let Some(qual) = ask("subagent_cap.qualification") {
            if qual.get("not_moved").is_some() || qual.get("raised").is_some() {
                return None;
            }
            if let Some(cap) = qual.get("cap").and_then(Value::as_i64) {
                return (cap > 0).then_some(cap);
            }
        }
        let limit = ask("subagent_cap.limit")?;
        if limit.get("not_moved").is_some() || limit.get("raised").is_some() {
            return None;
        }
        limit.get("limit").and_then(Value::as_i64).filter(|&cap| cap > 0)
    }

    /// The fact host of this call, as the hosted rules read it: every live reader and every fact another duty serves.
    fn fact_host(&self, call: &Call) -> crate::facts::CallFactHost {
        let ctx = crate::facts::LiveFactContext::new(
            self.config.global_dir.clone(),
            self.config.state_root.clone(),
            Scalars::of_call(call),
            call.payload().clone(),
            call.peer_environ().unwrap_or(&self.config.environ).clone(),
            self.config.settings.clone(),
            Arc::new(self.config.fact_caps.clone()),
            None,
        );
        let ctx = Arc::new(ctx);
        let mut host = crate::facts::CallFactHost::with_live_readers(Arc::clone(&ctx));
        for (name, read) in &self.config.external_facts {
            let (read, ctx) = (Arc::clone(read), Arc::clone(&ctx));
            host.register_reader(name.as_str(), Box::new(move |args: &Value| read(args, ctx.handed_payload())));
        }
        host
    }

    fn check_spawn_row_guard(&self, call: &Call, proved: Option<&str>) -> (Vec<String>, Option<String>, Option<String>) {
        const READ_ONLY: [&str; 5] = ["explore", "explorer", "research", "reviewer", "plan"];
        let payload = call.payload();
        let Some(tool) = payload.get("tool_name").and_then(Value::as_str) else {
            return (Vec::new(), None, None);
        };
        let wakes = tool == DEVIN_SPAWN
            && payload
                .get("tool_input")
                .and_then(|given| given.get("resume"))
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty());
        if !(SPAWN_TOOLS.contains(&tool) || tool == "Workflow") || wakes {
            return (Vec::new(), None, None);
        }
        let Some(ti) = payload.get("tool_input").and_then(Value::as_object) else {
            return (Vec::new(), None, None);
        };
        let kind = ti.get("subagent_type").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !kind.is_empty() && READ_ONLY.iter().any(|ro| ro.eq_ignore_ascii_case(kind)) {
            return (Vec::new(), None, None);
        }
        let desc = ti.get("description").and_then(Value::as_str).unwrap_or("");
        let prompt = ti.get("prompt").and_then(Value::as_str).unwrap_or("");
        let desc_rows = fleetd_tasks::custody::brief_task_ids(desc, "");
        let titled = !desc_rows.is_empty();
        // What follows PRIOR-ART on a line is history, never the row this helper works.
        let said: String = prompt
            .lines()
            .map(|l| l.split("PRIOR-ART").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        let candidates = if titled { desc_rows } else { said_task_ids(&said) };
        if candidates.is_empty() {
            return (Vec::new(), None, None);
        }
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let lift_s = self
            .config
            .settings
            .get("tasks.standdown.principal_lift_max_h")
            .and_then(Value::as_f64)
            .filter(|h| h.is_finite() && *h >= 0.0)
            .unwrap_or(72.0)
            * 3600.0;
        // 1. Refuse when the row this brief WORKS on is closed, or when the row it targets is marked HOLD or DROP
        //    (uses the shared Tasks reader so both native and routed task rows are checked). A closed row is the work
        //    when the description names it (unless KIND is read/sweep/design/last-read), or when the brief states a
        //    working KIND and every row it names outside PRIOR-ART is closed. A helper that only cites a row (on
        //    PRIOR-ART, beside its own row, or with a read-only KIND) takes no reservation on the cited row.
        let kind_of_work = fleetd_infra::helperplaces::stated_kind(prompt);
        let kind_of_work = kind_of_work.as_deref();
        let is_reader = kind_of_work.is_some_and(|k| ["read", "sweep", "design", "last-read"].contains(&k));
        let is_worker = kind_of_work.is_some_and(|k| ["build", "cure", "guard", "path", "login", "deletion", "long-build"].contains(&k));
        let mut fallback_tasks: Option<fleetd_tasks::Tasks> = None;
        let mut read_row = |id: &str| match self.config.tasks.get() {
            Some(t) => t.row_strict(id).ok().flatten(),
            None => {
                let store = fallback_tasks.get_or_insert_with(|| fleetd_tasks::Tasks::open(&self.config.global_dir));
                store.row_strict(id).ok().flatten()
            }
        };
        let loaded: Vec<(String, Option<Map<String, Value>>)> =
            candidates.into_iter().map(|id| { let row = read_row(&id); (id, row) }).collect();
        // A description refuses on any closed row it names; a brief's text only when no row it names is left to work.
        let check_closed = if titled { !is_reader } else { is_worker };
        if check_closed {
            let mut shut: Option<(&str, &Map<String, Value>)> = None;
            for (id, row) in &loaded {
                match row.as_ref().filter(|r| fleetd_tasks::record::closed(r)) {
                    Some(row) => {
                        shut.get_or_insert((id.as_str(), row));
                        if titled {
                            break;
                        }
                    }
                    None if !titled => {
                        shut = None;
                        break;
                    }
                    None => {}
                }
            }
            if let Some((id, row)) = shut {
                let state = fleetd_tasks::record::s(row, "state");
                let closed = row.get("closed").and_then(Value::as_object);
                let by = closed
                    .and_then(|c| c.get("by"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("by").and_then(Value::as_str))
                    .unwrap_or("unknown");
                let why = closed
                    .and_then(|c| c.get("why"))
                    .and_then(Value::as_str)
                    .unwrap_or("no reason recorded");
                return (
                    Vec::new(),
                    Some(format!(
                        "[fleet row-guard] {id} is {state} (by {by}: {why}); do not start a helper on a closed or dropped row. If this helper only reads about {id}, begin the brief with the line `KIND: read`; {}",
                        fleetd_tasks::actuator::NEW_ROW
                    )),
                    None,
                );
            }
        }
        // The row(s) this brief targets: description rows when titled; otherwise open rows outside PRIOR-ART,
        // picking the explicitly worked row when multiple open rows are named so cited rows are never taken or held.
        let open_ids: Vec<String> = loaded
            .iter()
            .filter(|(_, row)| row.as_ref().is_none_or(|r| !fleetd_tasks::record::closed(r)))
            .map(|(id, _)| id.clone())
            .collect();
        let judged_rows: Vec<String> = if titled || open_ids.len() <= 1 {
            open_ids
        } else {
            let chosen = explicit_worked_row(&said, &open_ids).unwrap_or_else(|| open_ids[0].clone());
            vec![chosen]
        };
        let reads_one_commit = is_reader
            && said
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| w.len() == 40 && fleetd_infra::notary_receipt::is_sha(w))
            && !["CURE", "LANE"].iter().any(|label| fleetd_infra::helperplaces::states_line(prompt, label));
        let mut held_note: Option<String> = None;
        for id in &judged_rows {
            let Some(row) = loaded.iter().find(|(k, _)| k == id).and_then(|(_, r)| r.as_ref()) else { continue };
            if let Some(hold) = fleetd_tasks::actuator::row_hold_or_drop(row, now, lift_s) {
                let dropped = fleetd_tasks::actuator::row_drop(row);
                let reads = if dropped.is_none() { "; a read of one commit passes: KIND: read and its full sha" } else { "" };
                // A reader is told of the drop, which no lifted hold takes off; a builder of the first mark, as before.
                let hold = match dropped {
                    None if reads_one_commit => {
                        held_note.get_or_insert_with(|| {
                            format!("[fleet row-guard] {id} is marked hold by {}: {}; this helper reads one commit and takes nothing on it.", hold.by, hold.why)
                        });
                        continue;
                    }
                    Some(dropped) if reads_one_commit => dropped,
                    _ => hold,
                };
                return (
                    Vec::new(),
                    Some(format!(
                        "[fleet row-guard] {id} is marked {} by {}: {}; do not start a helper on a held or dropped row{reads}. {}",
                        hold.kind, hold.by, hold.why, hold.lift
                    )),
                    None,
                );
            }
        }
        // A helper that only reads/cites rows (or targets no open row) takes no reservation and blocks no worker.
        if is_reader || judged_rows.is_empty() {
            return (Vec::new(), None, held_note);
        }
        let part = fleetd_infra::helperplaces::stated_part(prompt);
        let judged_keys: Vec<String> = judged_rows
            .iter()
            .map(|id| fleetd_infra::helperplaces::row_take_key(id, part.as_deref()))
            .collect();
        let mut beside: Option<String> = None;
        let mut tell = |holders: &[(&String, &String)]| {
            let Some(part) = part.as_deref() else { return };
            if let Some((row, who)) = judged_rows.iter().find_map(|id| holders.iter().find(|(held, _)| *held == id)) {
                beside.get_or_insert_with(|| row_beside_note(row, who, part));
            }
        };
        // 2. Refuse when a living headless helper already works any target row.
        if let Ok(headless) = fleetd_seats::duty::headless_helper_owners(
            &self.config.global_dir,
            self.config.front_state_root(),
            None,
        ) {
            tell(&headless.iter().collect::<Vec<_>>());
            for key in &judged_keys {
                if let Some((held, who)) = headless
                    .iter()
                    .find(|(h, _)| fleetd_infra::helperplaces::row_keys_conflict(h, key))
                {
                    return (Vec::new(), Some(row_busy_refusal(held, who) + &self.helper_since(who)), None);
                }
            }
        }
        // 3. Refuse when another living in-agent helper in this session (or on the target row's owner seat when a
        //    different seat tries to work it) already works any target row.
        let seat_owned = proved
            .map(str::to_owned)
            .or_else(|| self.judged_seat(call))
            .unwrap_or_else(|| "seat".to_owned());
        let smap: Map<String, Value> = self.config.settings.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if let Ok(knobs) = fleetd_tasks::lane_census::Knobs::of(&smap) {
            let memo_s = smap
                .get("stopguard.slots_memo_s")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n > 0.0)
                .unwrap_or(300.0);
            let max_bytes = smap
                .get("planner.slots_memo_max_bytes")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n >= 1.0)
                .unwrap_or(65536.0) as u64;
            let has_tx = payload
                .get("transcript_path")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let own_session = if has_tx {
                Some(Value::Object(payload.iter().map(|(k, v)| (k.clone(), v.clone())).collect()))
            } else {
                let memo_path = fleetd_tasks::lane_census::slots_memo_path(&self.config.global_dir, &smap, &seat_owned);
                fleetd_tasks::lane_census::session_from_memo(&memo_path, &seat_owned, now, memo_s, max_bytes)
                    .ok()
                    .flatten()
            };
            let mut extra_seats: Vec<String> = Vec::new();
            for id in &judged_rows {
                let owner = loaded
                    .iter()
                    .find(|(k, _)| k == id)
                    .and_then(|(_, r)| r.as_ref())
                    .and_then(|r| r.get("owner"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|o| !o.is_empty() && !o.eq_ignore_ascii_case(&seat_owned));
                if let Some(owner) = owner {
                    if !extra_seats.iter().any(|s| s.eq_ignore_ascii_case(owner)) {
                        extra_seats.push(owner.to_owned());
                    }
                }
            }
            let mut check_seat = |seat_name: &str, session_val: Option<&Value>| -> Option<String> {
                let in_agent = fleetd_tasks::lane_census::running_helper_rows(
                    session_val,
                    seat_name,
                    now,
                    &knobs,
                    None,
                )
                .ok()?;
                tell(&in_agent.iter().collect::<Vec<_>>());
                for key in &judged_keys {
                    if let Some((held, who)) = in_agent
                        .iter()
                        .find(|(h, _)| fleetd_infra::helperplaces::row_keys_conflict(h, key))
                    {
                        return Some(row_busy_refusal(held, who));
                    }
                }
                None
            };
            if let Some(refusal) = check_seat(&seat_owned, own_session.as_ref()) {
                return (Vec::new(), Some(refusal), None);
            }
            for owner in &extra_seats {
                let memo_path = fleetd_tasks::lane_census::slots_memo_path(&self.config.global_dir, &smap, owner);
                let owner_session = fleetd_tasks::lane_census::session_from_memo(&memo_path, owner, now, memo_s, max_bytes)
                    .ok()
                    .flatten();
                if let Some(refusal) = check_seat(owner, owner_session.as_ref()) {
                    return (Vec::new(), Some(refusal), None);
                }
            }
        }
        let shape_note = (!fleetd_tasks::brief::text_has_same_shape(prompt))
            .then(|| {
                let row = judged_rows
                    .iter()
                    .find_map(|id| loaded.iter().find(|(k, _)| k == id).and_then(|(_, r)| r.as_ref()))?;
                match self.config.tasks.get() {
                    Some(t) => t.same_shape_line_nonblocking(row, 3),
                    None => fallback_tasks.as_ref().and_then(|t| t.same_shape_line(row, 3)),
                }
            })
            .flatten();
        let note = match (beside, shape_note) {
            (Some(b), Some(s)) => Some(format!("{b}\n{s}")),
            (b, s) => b.or(s),
        };
        (judged_keys, None, note)
    }

    /// `` for the headless helper `who` names, by its leader's kernel start; "" when unread.
    fn helper_since(&self, who: &str) -> String {
        let since = || {
            let helpers = fleetd_seats::duty::headless_helpers(&self.config.global_dir, self.config.front_state_root(), None).ok()?;
            let pid = helpers.into_iter().find(|h| h.words() == who)?.pid?;
            let ticks = fleetd_infra::proc::process_starttime(u32::try_from(pid).ok()?)?;
            let stat = std::fs::read_to_string("/proc/stat").ok()?; // fail-open-allow: words only, the clause is left out
            let boot: u64 = stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
            let at = boot + u64::try_from(ticks).ok()? / fleetd_infra::proc::clock_ticks()?;
            Some(format!(" (running since {})", fleetd_bones::health_passes::clock_hm(at as f64)))
        };
        since().unwrap_or_default()
    }

    /// One lane of a spawn, taken before the hosted batch: `(the release owed, the refusal)`.
    ///
    /// No key signs a Claude seat's hook, so its launch is judged by the seat it names ([`Self::judged_seat`]), where its take
    /// ends with its helper's record. For it the door settles the race alone: a seat full by the count is left to
    /// `rules/subagent_cap.ts`, which reads the seat's family too and says what lifts the limit.
    fn reserve_spawn_lane(&self, call: &Call, seat: Option<&str>, rows: &[String]) -> (Option<ValidatedEffect>, Option<String>) {
        let payload = call.payload();
        let Some(tool) = payload.get("tool_name").and_then(Value::as_str) else { return (None, None) };
        // A Devin call that wakes a finished helper is told by the rule and takes no lane, as a SendMessage does.
        let wakes = tool == DEVIN_SPAWN && payload.get("tool_input").and_then(|given| given.get("resume")).and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty());
        if !SPAWN_TOOLS.contains(&tool) || wakes {
            return (None, None);
        }
        let (on, ttl) = crate::spawnreserve::knobs(&self.config.settings);
        if !on {
            return (None, None);
        }
        // Without a key a Devin call is of the seat duty.rs named on it: one message starts several helpers, and the rule
        // alone counts none of them before the first is in the CLI's store.
        let seat = seat.or_else(|| payload.get("seat").and_then(Value::as_str).filter(|_| tool == DEVIN_SPAWN));
        let signed = seat.is_some();
        let judged_seat = seat.map(str::to_owned).or_else(|| self.judged_seat(call));
        let seat = seat.or_else(|| judged_seat.as_deref().filter(|_| crate::spawnreserve::settles_by_record(payload)));
        let cap_opt = self.spawn_reserve_limit(call, seat);
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        // When no numeric cap applies (uncapped, or no seat reads) but the brief targets task row(s), still serialize on `rows`
        // under the reservation lock when the payload carries a correlatable harness `tool_use_id`; calls without a
        // `tool_use_id` (e.g. policy probes) check live takes read-only without writing an un-settleable ghost lock.
        let rows_alone = || {
            if rows.is_empty() {
                return (None, None);
            }
            if !crate::spawnreserve::has_tool_use_id(payload) {
                return match crate::spawnreserve::busy_row(&self.config.state_root, rows, ttl, now) {
                    Ok(Some((row, holder))) => (None, Some(row_busy_refusal(&row, &holder))),
                    Ok(None) | Err(_) => (None, None),
                };
            }
            match crate::spawnreserve::reserve_with_rows(
                &self.config.state_root,
                i64::MAX,
                || Some(0),
                payload,
                judged_seat.as_deref(),
                rows,
                Some("in-agent"),
                ttl,
                now,
            ) {
                Ok(crate::spawnreserve::ReserveRowResult::Reserved(take)) => {
                    let mut args = Map::new();
                    args.insert("id".to_string(), Value::String(take.id));
                    (Some(ValidatedEffect { op: "spawn_reservation".to_string(), args }), None)
                }
                Ok(crate::spawnreserve::ReserveRowResult::RowBusy { row, holder }) => {
                    (None, Some(row_busy_refusal(&row, &holder)))
                }
                Ok(crate::spawnreserve::ReserveRowResult::Held | crate::spawnreserve::ReserveRowResult::Full) | Err(_) => (None, None),
            }
        };
        let Some(cap) = cap_opt else { return rows_alone() };
        // The census is sampled INSIDE the record's lock (the closure below), so the count the decision uses is the
        // one at the decision: a count sampled before the lock can go stale while another launch's record appears.
        let mut sampled: Option<Option<i64>> = None;
        let census = || {
            *sampled.get_or_insert_with(|| self.census_live(call, cap, seat))
        };
        let outcome = crate::spawnreserve::reserve_with_rows(
            &self.config.state_root,
            cap,
            census,
            payload,
            seat,
            rows,
            Some("in-agent"),
            ttl,
            now,
        );
        let live = sampled.flatten().unwrap_or(0).max(0);
        match outcome {
            Ok(crate::spawnreserve::ReserveRowResult::Reserved(take)) => {
                let mut args = Map::new();
                args.insert("id".to_string(), Value::String(take.id));
                let effect = ValidatedEffect { op: "spawn_reservation".to_string(), args };
                (Some(effect), None)
            }
            Ok(crate::spawnreserve::ReserveRowResult::RowBusy { row, holder }) => {
                (None, Some(row_busy_refusal(&row, &holder)))
            }
            Ok(crate::spawnreserve::ReserveRowResult::Held) => (None, None),
            // A census that did not read is the rule's own unread case: it admits with a note, never a refusal here. What
            // the rule admits still holds the rows it works on.
            Ok(crate::spawnreserve::ReserveRowResult::Full) if sampled.flatten().is_none() || (!signed && live >= cap) => rows_alone(),
            Ok(crate::spawnreserve::ReserveRowResult::Full) => {
                let tail = self.xfam_tail(call, seat, cap);
                let reason = if tool == DEVIN_SPAWN {
                    format!(
                        "subagent cap (spawn): seat {} may run {cap} helper(s) at once and {live} run now{}, so this one is not started. {tail}",
                        seat.unwrap_or("?"),
                        if live < cap { ", with the rest of them just starting" } else { "" },
                    )
                } else if live >= cap {
                    format!(
                        "subagent cap (spawn): seat {} has {live} live subagent(s) (subagents on disk and launch reservations), cap {cap}: this spawn would make {}, over the cap [source: subagent_cap.limit]. Drain existing children through land; kill none. {tail}",
                        seat.unwrap_or("?"),
                        live.saturating_add(1),
                    )
                } else {
                    format!(
                        "subagent cap (spawn): seat {} may run {cap} helper(s) at once and {live} run now; starts sent with this one or just before it took the rest [source: subagent_cap.limit], so this one is not started. Start it again when one of them ends, or give its work to one of them. {tail}",
                        seat.unwrap_or("?"),
                    )
                };
                (None, Some(reason))
            }
            // Fail open: a record that does not read or lock admits unreserved, never a refusal.
            Err(_) => (None, None),
        }
    }

    /// The hook fact reads the disk census. The reservation adds this seat's outstanding takes under lock;
    /// the planner's separate free-slots memo uses `Knobs::reserving` to include them itself. What the reservation
    /// judges on is [`door_taken`], the places this seat's helpers take of `cap`: the census's `parts.waiting` names
    /// the ones that only wait, and they fill no lane up to `subagent_cap.waiting_ceiling_x`.
    fn census_live(&self, call: &Call, cap: i64, seat: Option<&str>) -> Option<i64> {
        let got = self.fact_host(call).read("subagents.live", &json!({"enough": cap})).ok()?;
        let live = got.get("live").and_then(Value::as_i64).filter(|n| *n >= 0)?;
        let waiting = got.get("parts").and_then(|p| p.get("waiting")).and_then(Value::as_i64).filter(|n| *n >= 0);
        Some(door_taken(cap, live, waiting, seat, &self.config.settings))
    }

    fn xfam_mates(&self, call: &Call, seat: &str) -> (Vec<String>, Option<String>, bool) {
        let word = |v: &Value| -> Option<String> {
            v.get("family_word")
                .and_then(Value::as_str)
                .or_else(|| v.get("family").and_then(Value::as_str))
                .filter(|f| !f.is_empty())
                .map(str::to_lowercase)
        };
        let mut host = self.fact_host(call);
        let read = host.read("capacity.read", &json!(seat)).unwrap_or(Value::Null);
        let Some(rows) = read
            .get("seats_room")
            .and_then(|room| room.get("seats"))
            .and_then(Value::as_array)
        else {
            return (Vec::new(), Some("the seats' room did not read".to_owned()), false);
        };
        struct Row {
            name: String,
            family: Option<String>,
            room: Option<f64>,
            live: Option<bool>,
        }
        let mut own: Option<String> = None;
        let mut rows_out: Vec<Row> = Vec::new();
        for row in rows {
            let Some(name) = row.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
            let fam = word(row);
            if name == seat {
                own = fam.clone();
            }
            rows_out.push(Row {
                name: name.to_owned(),
                family: fam,
                room: row.get("room").and_then(Value::as_f64),
                live: row.get("live").and_then(Value::as_bool),
            });
        }
        if own.is_none() {
            own = host.read("seat.record", &json!(seat)).ok().and_then(|rec| word(&rec));
        }
        let Some(own) = own else { return (Vec::new(), Some("your family did not read".to_owned()), false) };
        let mut names: Vec<String> = rows_out
            .iter()
            .filter(|row| {
                row.name != seat
                    && row.family.as_deref().is_some_and(|f| f != own)
                    && row.room.is_some_and(|r| r > 0.0)
                    && row.live == Some(true)
            })
            .map(|row| row.name.clone())
            .collect();
        let sendable = host.read("capacity.sendable", &json!({"seat": seat, "names": names})).unwrap_or(Value::Null);
        if let Some(allowed) = sendable.get("names").and_then(Value::as_array) {
            names.retain(|name| allowed.iter().any(|a| a.as_str() == Some(name)));
        }
        names.truncate(2);
        (names, None, sendable.get("cheap").and_then(Value::as_bool) == Some(true))
    }

    fn xfam_tail(&self, call: &Call, seat: Option<&str>, cap: i64) -> String {
        let Some(seat) = seat.filter(|s| !s.is_empty()) else {
            return "the seats' room did not read, so no teammate of another family is named; a strong seat writes the red test, they build, you read the end.".to_owned();
        };
        let (names, why, cheap) = self.xfam_mates(call, seat);
        if cheap && cap > 0 && names.is_empty() && why.is_none() {
            return format!("all {cap} places are taken: this waits for the next one that ends; it stays yours.");
        }
        let room = if !names.is_empty() {
            let named: Vec<String> = names.iter().map(|name| match self.area_named(name) {
                Some(area) => format!("{name} (expert of {area:?})"),
                None => name.clone(),
            }).collect();
            format!(
                "{} of another family {} a free place",
                named.join(" and "),
                if names.len() == 1 { "has" } else { "have" },
            )
        } else if let Some(why) = &why {
            format!("{why}, so no teammate of another family is named")
        } else {
            "no teammate of another family has a free place".to_owned()
        };
        if cheap && why.is_none() {
            return format!("{room}.");
        }
        format!("{room}; a strong seat writes the red test, they build, you read the end.")
    }

    fn area_named(&self, seat: &str) -> Option<String> {
        fleetd_seats::keycheck::recorded_area(&self.config.global_dir, &self.config.state_root, seat).ok().flatten()
    }

    fn commit_effects(
        &self,
        call_id: &str,
        event: Event,
        call: &Call,
        answers: &[RuleAnswer],
    ) -> Result<(usize, Vec<ValidatedEffect>), EvaluationError> {
        let effects = batch_of(answers).map_err(|e| EvaluationError::Failed(format!("effects: {e}")))?;
        // The whole batch goes on to settlement, so an After effect keeps its batch index: its receipt
        // `call_id#index` never meets a claim's (a claim at index 0 would otherwise make the first After effect read as
        // Already and never run).
        let claims: Vec<ValidatedEffect> = effects.iter().filter(|e| e.phase() == Phase::Claim).cloned().collect();
        if claims.is_empty() {
            return Ok((0, effects));
        }
        // One turn's calls share a call id, so the call's own payload is in the key: on the id alone the turn's second claim
        // read as a replay of the first and was never written, while its answer said it was.
        let key = crate::settle::settle_key(call_id, call.payload());
        let answer_marker = json!({
            "event": event.as_str(),
            "call_id": key,
        });
        self.executor
            .commit(&key, &answer_marker, &claims)
            .map_err(|e| EvaluationError::Uncertain(format!("effect commit failed: {e}")))?;
        Ok((claims.len(), effects))
    }

    fn check_identity_fence(&self, call: &Call) -> (Option<String>, Option<String>) {
        const FENCE_HEAD: &str = "fleet: THIS SEAT'S IDENTITY FENCE IS UP (your prompt was kept):";
        let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
        if session.is_empty() {
            return (None, None);
        }
        let chat_dir = call
            .peer_environ()
            .and_then(|e| e.get("FLEET_CHAT_DIR"))
            .or_else(|| self.config.environ.get("FLEET_CHAT_DIR"))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.config.chat.as_ref().map(|s| s.0.chat_dir().to_path_buf()))
            .unwrap_or_else(|| fleetd_chat::store::resolve_store_paths(&self.config.global_dir, None).0);
        let path = chat_dir.join("state").join("join").join(format!("refused.{}", fleetd_chat::store::slug(session)));
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, None),
            Err(e) => {
                return (Some(format!(
                    "{FENCE_HEAD} join admission is UNKNOWN, not refused (rung refusal record: {} unreadable: {e}); the turn is allowed and the roster should be repaired, then `fleet chat join`",
                    path.display()
                )), None);
            }
        };
        let rec: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                return (Some(format!(
                    "{FENCE_HEAD} join admission is UNKNOWN, not refused (rung refusal record: {} unreadable: {e}); the turn is allowed and the roster should be repaired, then `fleet chat join`",
                    path.display()
                )), None);
            }
        };
        if rec.get("session").and_then(Value::as_str) != Some(session) {
            return (Some(format!(
                "{FENCE_HEAD} join admission is UNKNOWN, not refused (rung refusal record: {} is not this session's); the turn is allowed and the roster should be repaired, then `fleet chat join`",
                path.display()
            )), None);
        }
        let refused = "JOIN REFUSED: this session has not rejoined; run `fleet chat join`".to_string();
        let blocks = self.config.settings.get("inject.identity_fence_blocks").and_then(Value::as_bool).unwrap_or(false);
        if blocks { (None, Some(refused)) } else { (Some(format!("{FENCE_HEAD} {refused}")), None) }
    }

    fn filter_angle_wait(
        &self,
        event: Event,
        call: &Call,
        live: &BTreeMap<String, Value>,
        answers: &mut [RuleAnswer],
    ) {
        let now = fleetd_infra::time::now_epoch();
        let window_s = live
            .get("angles.window_s")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(3600.0);
        let tool = call.payload().get("tool_name").and_then(Value::as_str).unwrap_or("");
        let is_shell = matches!(tool, "Bash" | "Monitor");
        let failed_now = event == Event::PostToolUseFailure
            || (event == Event::PostToolUse && is_shell && tool_response_indicates_failure(call.payload()));

        for answer in answers.iter_mut() {
            if answer.id != "angle-wait" {
                continue;
            }
            if failed_now {
                angle_wait_stamp_red(&mut answer.effects, now);
            }
            if !matches!(answer.verdict, RuleVerdict::Note { .. }) {
                continue;
            }
            let target = match &answer.verdict {
                RuleVerdict::Note { text } => angle_wait_note_target(text).map(str::to_owned),
                _ => None,
            };
            let job_id = target.as_deref().filter(|t| is_fab_job_id(t)).map(str::to_owned);
            if let Some(ref jid) = job_id {
                // Read the front's own process environment (never the caller's peer_environ, which holds back
                // FABD_SOCKET and FABD_TOKEN_FILE so callers cannot redirect fabd or expose credential paths).
                match fabd_job_state(&self.config.global_dir, live, &self.config.environ, jid) {
                    FabdJobState::EndedFailed => {
                        angle_wait_stamp_red(&mut answer.effects, now);
                        answer.verdict = RuleVerdict::Abstain;
                        angle_wait_drop_job(&mut answer.effects, jid);
                        continue;
                    }
                    FabdJobState::EndedOther => {
                        answer.verdict = RuleVerdict::Abstain;
                        angle_wait_drop_job(&mut answer.effects, jid);
                        continue;
                    }
                    FabdJobState::Active => {}
                }
            }
            // Comment [4] rule: angles are asked only after a RED job or a failed cure in this hour.
            let red_at = angle_wait_red_at(&answer.effects);
            let recent_red = red_at.is_some_and(|at| (-60.0..=window_s).contains(&(now - at)));
            if !recent_red {
                answer.verdict = RuleVerdict::Abstain;
                if let Some(ref tgt) = target {
                    angle_wait_unsay_job(&mut answer.effects, tgt);
                }
            }
        }
    }

    fn monitor_truncated_owner_wake(&self, call: &Call, prompt: &str, rendered_seat: Option<&str>) -> Option<String> {
        let sidechain = ["agent_id", "agentId", "isSidechain"]
            .iter()
            .any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy));
        if sidechain || !prompt.trim_start().starts_with("<task-notification>") {
            return None;
        }
        let seat = rendered_seat.map(str::to_owned).or_else(|| self.call_seat(call));
        let chat_settings = fleetd_chat::settings::Settings::new(&self.config.global_dir);
        let recover = |line: &str, label: &str| -> Option<String> {
            let chat_at = line.find("[fleet chat").or_else(|| line.find("[fab chat"))?;
            let (_, after_bracket) = line[chat_at..].split_once("] ")?;
            let (_, after_sender) = after_bracket.split_once(": ")?;
            let hdr = fleetd_chat::names::owner_header(after_sender);
            if hdr.is_empty() {
                return None;
            }
            let short_id = hdr.strip_prefix(fleetd_chat::names::OWNER_HEADER)?.strip_suffix(") ")?;
            let seen_prefix = &after_sender[hdr.len()..];
            let (speaker, shown) = fleetd_chat::ownerproof::wake_whole(&chat_settings, short_id, seen_prefix, seat.as_deref())?;
            Some(format!("[fleet chat whole \u{2014} {label}] {speaker}: {hdr}{shown}"))
        };
        let mut recovered = Vec::new();
        let mut blocks = prompt;
        while let Some(start) = blocks.find("<task-notification>") {
            let inner = &blocks[start + "<task-notification>".len()..];
            let (block, next_blocks) = match inner.find("</task-notification>") {
                Some(end) => (&inner[..end], &inner[end + "</task-notification>".len()..]),
                None => (inner, ""),
            };
            blocks = next_blocks;
            let before = recovered.len();
            let mut rest = block;
            while let Some(open) = rest.find("<event") {
                let after_tag = &rest[open + 6..];
                let Some(gt) = after_tag.find('>') else { break };
                let attrs = &after_tag[..gt];
                let body_start = &after_tag[gt + 1..];
                if !attrs.is_empty() && !attrs.starts_with(char::is_whitespace) {
                    rest = body_start;
                    continue;
                }
                let (ev, next) = match body_start.find("</event>") {
                    Some(end) => (&body_start[..end], &body_start[end + 8..]),
                    None => (body_start, ""),
                };
                rest = next;
                for ev_line in ev.lines() {
                    if let Some(trimmed) = ev_line.trim().strip_suffix("...(truncated)") {
                        let decoded = unescape_xml(strip_partial_xml_entity(trimmed));
                        recovered.extend(recover(&decoded, "Monitor cut the event above"));
                    }
                }
            }
            if recovered.len() == before && !block.contains("<result>") {
                let status = block
                    .split_once("<status>")
                    .and_then(|(_, r)| r.split_once("</status>"))
                    .map(|(s, _)| s.trim())
                    .unwrap_or("");
                let summary = block
                    .split_once("<summary>")
                    .and_then(|(_, r)| r.split_once("</summary>"))
                    .map(|(s, _)| s)
                    .unwrap_or("");
                if matches!(status, "" | "completed") && (summary.starts_with("Background command ") || summary.contains("chat wait")) {
                    if let Some(path) = block
                        .split_once("<output-file>")
                        .and_then(|(_, r)| r.split_once("</output-file>"))
                        .map(|(p, _)| p.trim())
                        .filter(|p| !p.is_empty())
                    {
                        let path = unescape_xml(path);
                        if let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(Path::new(&path), 64 * 1024, false) {
                            for line in String::from_utf8_lossy(&bytes).lines() {
                                let trimmed = line.trim();
                                if trimmed.starts_with("[fleet chat ") || trimmed.starts_with("[fab chat ") {
                                    recovered.extend(recover(trimmed, "background wait output"));
                                }
                            }
                        }
                    }
                }
            }
        }
        (!recovered.is_empty()).then(|| recovered.join("\n"))
    }

    /// The line a seat hears when its inbox Monitor timed out after a quiet window (`waiters::Arm::quiet`).
    fn quiet_beacon(&self, prompt: &str, seat: Option<&str>) -> Option<String> {
        let rows = crate::settle::prompt::beacon_timeout_rows(prompt)?;
        let seat = seat?;
        let global = &self.config.global_dir;
        let register = fleetd_seats::record::Register::new(self.config.front_state_root().join("seats"), global.join("seats")).with_global_dir(global.clone());
        let names = fleetd_seats::recipe::arm_names(&register.get_map(seat).ok().flatten()?);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let settings = self.live_settings.current();
        fleetd_seats::wake::waiters::beacon_arm(&names, seat, &|k| settings.get(k).or_else(|| crate::facts::catalog_default(k)).cloned()).quiet(rows)
    }

    fn enrich_user_prompt_submit(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        agy_carry_remaining: Option<usize>,
        deadline: Option<Instant>,
    ) -> Result<crate::settle::prompt::Rendered, EvaluationError> {
        let prompt = call
            .payload()
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("");
        let seat = self.call_seat(call);
        let has_cwd = call
            .payload()
            .get("cwd")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let project = self
            .lane
            .project_of(call.payload())
            .or_else(|| if has_cwd { None } else { seat.as_deref().and_then(|s| self.seat_project(s)) });
        let mut rendered = crate::settle::prompt::Rendered {
            words: call.harness_words().clone(),
            project: project.clone(),
            has_project: true,
            seat,
            ..Default::default()
        };
        // Ahead of the enrichment gate: a timeout that comes in one prompt with a helper's report passes that gate.
        if !self.is_stamped_machine(call) {
            judgment.notes.extend(self.quiet_beacon(prompt, rendered.seat.as_deref()));
        }

        // The seat's own lookup (crate::lookup) runs whatever the gates below say of fleet's prose: it is the seat's.
        let mut looked = self.seat_lookup(call, prompt, rendered.seat.as_deref(), deadline).and_then(|l| {
            rendered.lookup = Some(l.outcome.to_owned());
            l.note
        });

        let inject_enabled = self
            .config
            .settings
            .get("inject.enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !self.prompt_enrichment_allowed(call, prompt, inject_enabled) {
            let no_ending = fleetd_infra::seatkeeps::of_value(self.live_settings().get(fleetd_infra::seatkeeps::KEY), rendered.seat.as_deref())
                .is_some_and(|kept| !kept.contains("posture"));
            if !no_ending && (!self.is_stamped_machine(call) || self.is_helper_prompt(call)) {
                let session = call.payload().get("session_id").and_then(Value::as_str);
                let ending = crate::prompt_lanes::ending_lane(
                    &self.config.global_dir,
                    &self.config.settings,
                    call.peer_environ().unwrap_or(&self.config.environ),
                    rendered.seat.as_deref(),
                    session,
                    || {
                        use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
                        match hook_prompt(call.payload(), prompt, &self.config.global_dir, &self.config.settings) {
                            HookPrompt::Owner => crate::prompt_lanes::Arrival::Present,
                            HookPrompt::Unwritten => crate::prompt_lanes::Arrival::Pending,
                            HookPrompt::Other => crate::prompt_lanes::Arrival::Passive,
                        }
                    },
                    || {
                        let home = self.config.environ.get("HOME").map(String::as_str);
                        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
                        crate::settle::prompt::heard_ending(&seen_dir, session.unwrap_or_default())
                    },
                    || crate::away_ending::owner_quiet(&self.config.global_dir, &self.config.settings, call.payload(), rendered.seat.as_deref(), UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)),
                    self.ending_budget(),
                );
                rendered.posture_ending = ending.memo;
                rendered.posture_over_budget = ending.over_budget;
                rendered.ending_short = ending.short;
                if let Some(lane) = ending.block {
                    rendered.posture = lane.len();
                    rendered.ending = Some(lane.clone());
                    judgment.notes.push(lane);
                }
            }
            if inject_enabled
                && !self.is_stamped_machine(call)
                && !crate::settle::prompt::bg_result(prompt)
            {
                self.deliver_post_compact_rules(
                    call,
                    prompt,
                    project.as_deref(),
                    agy_carry_remaining,
                    true,
                    judgment,
                    &mut rendered,
                )?;
            }
            judgment.notes.extend(looked);
            return Ok(rendered);
        }
        let max_bytes = self.config.setting_usize("inject.max_bytes", 200);
        let reflex_budget = self.config.setting_usize("inject.reflex_budget", 840);
        let posture_budget = self.config.setting_usize("inject.posture_budget", 640);
        let state_budget = self.config.setting_usize("inject.state_budget", 400);
        let mut pinned_cfg = self.effective_pinned_config();
        let jit_budget = self.config.setting_usize("inject.jit_budget", 3200);
        let inject_cfg = &self.config.inject_config;
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let session = call.payload().get("session_id").and_then(Value::as_str);
        let session_str = session.unwrap_or("");
        let home = self.config.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
        let kept = crate::inject_format::keeps(
            &self.config.settings,
            self.live_settings().get(fleetd_infra::seatkeeps::KEY),
            environ,
            home,
            rendered.seat.as_deref(),
        );
        let keep = |kind: &str| kept.keeps(kind);
        let prompt_budget_raw = crate::inject_format::prompt_budget(&self.config.settings);
        let prompt_budget = if prompt_budget_raw > 0
            && !(pinned_cfg.pinned_budget > crate::pinned::DEFAULT_PINNED_BUDGET && prompt_budget_raw == 2400)
        {
            prompt_budget_raw
        } else {
            0
        };

        let cwd = call.payload().get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let is_agy = call
            .payload
            .get("conversationId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let agy_checkpoint = is_agy
            .then(|| crate::adapters::agy_transcript_checkpoint(&call.payload))
            .flatten();
        let heard_state = session
            .filter(|s| !s.is_empty())
            .map(|sid| crate::settle::prompt::heard_pinned(&seen_dir, sid));
        let compact_epoch = session
            .filter(|s| !s.is_empty())
            .is_some_and(|sid| crate::settle::prompt::is_compact_epoch(&seen_dir, sid));
        let compact_pending = compact_epoch && !matches!(heard_state, Some(Ok(Some(_))));
        let agy_checkpoint_pending = match agy_checkpoint {
            Some(crate::adapters::AgyTranscriptCheckpoint::Unread) => true,
            Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                latest_checkpoint: Some(cp),
                ..
            }) if cp > 0 => !matches!(
                heard_state,
                Some(Ok(Some(ref prior))) if prior.pinned_checkpoint_covered(cp)
            ),
            Some(crate::adapters::AgyTranscriptCheckpoint::Read { .. }) => matches!(
                heard_state,
                Some(Ok(Some(ref prior))) if prior.checkpoint_crossed(agy_checkpoint)
            ),
            None => false,
        };
        let post_compact = compact_pending || agy_checkpoint_pending;
        let static_loaded = if !post_compact && keep("store") {
            let live = self.live_settings();
            Some(crate::static_notes::StaticLoaded::load(
                &self.config.global_dir,
                self.config.front_state_root(),
                &live,
                environ,
                rendered.seat.as_deref(),
                cwd,
                is_agy,
            ))
        } else {
            None
        };
        let mut pinned_block: Option<(String, String)> = None;
        let mut pinned_delivered_ids: Vec<String> = Vec::new();
        let mut pinned_in_context = false;
        if keep("store") {
            if let Some(mut lane) = self.lane.build_pinned_lane(project.as_deref()) {
                if let Some(ref loaded) = static_loaded {
                    let mut kept_always = Vec::with_capacity(lane.always.len());
                    for entry in lane.always {
                        if loaded.covers(&entry.id, &entry.gloss, &entry.statement) {
                            rendered.withheld_static.push(format!("{}:{}", entry.etype, entry.id));
                            rendered.in_context = rendered.in_context.saturating_add(1);
                            pinned_in_context = true;
                        } else {
                            kept_always.push(entry);
                        }
                    }
                    lane.always = kept_always;
                }
                if prompt_budget > 0 {
                    crate::pinned::order_by_prompt(&mut lane.always, prompt);
                    pinned_cfg.pinned_budget = crate::inject_format::prompt_pinned_budget(
                        &self.config.settings,
                        prompt_budget,
                        pinned_cfg.pinned_budget,
                    );
                }
                let mut admitted = pinned_admission(&lane, &[], &pinned_cfg)
                    .map_err(|e| EvaluationError::Failed(format!("pinned admission: {e}")))?;
                if prompt_budget > 0 {
                    admitted.by_prompt = true;
                }
                let delivered_ids: Vec<String> = admitted
                    .plan
                    .iter()
                    .filter(|item| {
                        item.delivered && matches!(item.kind, PlanKind::Entry | PlanKind::GateEarned | PlanKind::Gate)
                    })
                    .filter_map(|item| item.typed_id.clone())
                    .collect();
                let lines = render_pinned(&admitted, &pinned_cfg);
                if !lines.is_empty() {
                    let text = lines.join("\n");
                    let deferred_by_carry = agy_carry_remaining.is_some_and(|room| text.len() > room);
                    if !deferred_by_carry {
                        let digest = crate::settle::prompt::pinned_digest(&text);
                        let notice = crate::settle::owner_provenance::opens_a_machine_envelope(prompt);
                        let (once_per_context, cadence) = self.pinned_delivery_policy();
                        let already_heard = once_per_context
                            && session
                                .filter(|s| !s.is_empty())
                                .is_some_and(|sid| {
                                    match heard_state.as_ref() {
                                        Some(Ok(Some(prior))) if prior.checkpoint_crossed(agy_checkpoint) => {
                                            let _removed_seen = crate::sessionstart::forget_seen_only(
                                                &self.config.global_dir,
                                                &self.config.settings,
                                                home,
                                                sid,
                                            );
                                            false
                                        }
                                        Some(Ok(Some(prior))) => prior.is_fresh(&digest, cadence, notice),
                                        _ => false,
                                    }
                                });
                        if already_heard {
                            pinned_in_context = true;
                            rendered.in_context = rendered.in_context.saturating_add(delivered_ids.len());
                        } else {
                            if let Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                                latest_checkpoint,
                                latest_step,
                                ..
                            }) = agy_checkpoint
                            {
                                rendered.pinned_checkpoint = latest_checkpoint.filter(|t| *t > 0);
                                rendered.pinned_step = latest_step.filter(|t| *t >= 0);
                            }
                            rendered.fired.extend(delivered_ids.iter().cloned());
                            pinned_delivered_ids = delivered_ids;
                            pinned_block = Some((text, digest));
                        }
                    }
                }
            }
        }

        let mut jit_block: Option<String> = None;
        let mut jit_bare: Option<String> = None;
        let mut jit_candidate_lines: Vec<(String, String, String)> = Vec::new();
        if keep("store") && !prompt.trim().is_empty() {
            if let (Some(store_dir), Some(now)) = (self.config.store_dir.as_deref(), UtcTimestamp::now()) {
                let store_wall = crate::heldwall::step_wall(
                    &self.config.settings,
                    crate::heldwall::STORE_WALL_KEY,
                    500,
                    call.deadline(),
                );
                let store_dir_owned = store_dir.to_path_buf();
                let prompt_owned = prompt.to_string();
                let proj_owned = project.clone();
                let now_f64 = now.as_unix_f64();
                let (_, fresh_hits) = crate::heldwall::store_step().run(session_str, store_wall, move || {
                    fleetd_store::store_jit::resolve_prompt_scored_at(
                        &store_dir_owned,
                        &prompt_owned,
                        proj_owned.as_deref(),
                        now_f64,
                        fleetd_store::store_jit::resolve_prompt_cap(&store_dir_owned),
                    )
                });
                let mut hits = crate::heldwall::store_step().take_carried(session_str).unwrap_or_default();
                let carried_ids: BTreeSet<(String, String)> = hits
                    .iter()
                    .map(|(e, _)| (e.entry_type.clone(), e.id.clone()))
                    .collect();
                if let Some(fresh) = fresh_hits {
                    for pair in fresh {
                        if !carried_ids.contains(&(pair.0.entry_type.clone(), pair.0.id.clone())) {
                            hits.push(pair);
                        }
                    }
                }
                if !hits.is_empty() {
                    let prior_jit = session
                        .map(|sid| crate::settle::prompt::seen_jit(&seen_dir, sid))
                        .unwrap_or_default();
                    let mut text_by_id: BTreeMap<String, String> = BTreeMap::new();
                    let mut meta_by_id: BTreeMap<String, (String, f64, String)> = BTreeMap::new();
                    let mut jit_items: Vec<RankedItem> = Vec::new();
                    for (entry, score) in &hits {
                        let typed_id = format!("{}:{}", entry.entry_type, entry.id);
                        if static_loaded
                            .as_ref()
                            .is_some_and(|loaded| loaded.covers(&entry.id, &entry.gloss, &entry.statement))
                        {
                            rendered.withheld_static.push(typed_id);
                            continue;
                        }
                        let fp = crate::inject_format::entry_content_fp(entry);
                        let prior = prior_jit.get(&typed_id);
                        let prior_score = prior.map(|(s, _)| *s);
                        let prior_fp = prior.and_then(|(_, f)| f.as_deref());
                        if crate::inject_format::is_cooled(&self.config.settings, prior_score, prior_fp, *score, &fp) {
                            rendered.withheld_cooled.push(typed_id);
                            continue;
                        }
                        let already_in_context = prior_score.is_some()
                            && prior_fp.is_some_and(|f| f == fp.as_str());
                        let text = crate::inject_format::render_jit_entry(
                            entry,
                            &self.config.settings,
                            already_in_context,
                        );
                        let bytes = text.len();
                        text_by_id.insert(entry.id.clone(), text);
                        meta_by_id.insert(entry.id.clone(), (typed_id.clone(), *score, fp));
                        jit_items.push(RankedItem {
                            lane: BudgetLane::Jit,
                            id: entry.id.clone(),
                            typed_id,
                            bytes,
                        });
                    }
                    if !jit_items.is_empty() {
                        let composed = compose_turn_budget(
                            &[],
                            &jit_items,
                            &BTreeSet::new(),
                            inject_cfg,
                        );
                        rendered.withheld_budget.extend(
                            composed
                                .cut
                                .iter()
                                .filter(|c| c.why != "duplicate")
                                .map(|c| match c.lane {
                                    BudgetLane::Reflex => crate::settle::firelog::reflex_id(&c.id),
                                    BudgetLane::Jit => c.typed_id.clone(),
                                }),
                        );
                        let mut jit_lines: Vec<String> = Vec::new();
                        let mut entries = Vec::new();
                        for item in composed.kept {
                            if let Some(line) = text_by_id.remove(&item.id) {
                                jit_lines.push(line);
                                entries.push(item);
                            }
                        }
                        // Fired, cooled and counted: what the lane's own fit says, by the words that go out.
                        let fit = crate::prompt_lanes::join_within_budget_kept(&jit_lines, jit_budget);
                        // A hit the byte budget leaves out is named (jit_alarm), never absent as if it had not matched.
                        // A budget of 0 is the lane switched off, which names nothing.
                        let over: Vec<String> = match &fit {
                            Some((_, kept)) => entries.iter().enumerate().filter(|(at, _)| !kept.iter().any(|(k, _)| k == at)).map(|(_, item)| item.typed_id.clone()).collect(),
                            None => Vec::new(),
                        };
                        rendered.withheld_budget.extend(over.iter().cloned());
                        for (at, said) in fit.into_iter().flat_map(|(_, kept)| kept) {
                            if let Some(item) = entries.get(at) {
                                rendered.fired.push(item.typed_id.clone());
                                rendered.jit_delivered.extend(meta_by_id.remove(&item.id));
                                jit_candidate_lines.push((item.id.clone(), item.typed_id.clone(), said));
                            }
                        }
                        jit_block = crate::prompt_lanes::join_within_budget(&jit_lines, jit_budget);
                        // The lines that say what was left out are not charged to the budget that left it out.
                        let said: Vec<String> = [budget_marker(&composed.cut, inject_cfg), jit_alarm(&over, jit_budget, inject_cfg)].into_iter().flatten().collect();
                        if !said.is_empty() {
                            jit_bare = jit_block.clone();
                            jit_block = Some(jit_block.into_iter().chain(said).collect::<Vec<_>>().join("\n"));
                        }
                    }
                }
            }
        }

        if inject_enabled {
            if let Some((ref p, _)) = pinned_block {
                if p.len() >= max_bytes {
                    pinned_block = None;
                } else if let Some(ref j) = jit_block {
                    // The line naming what was dropped never costs a delivered entry.
                    if p.len() + 1 + j.len() + 1 > max_bytes && jit_bare.as_ref().is_some_and(|b| p.len() + 1 + b.len() < max_bytes) {
                        jit_block = jit_bare.take();
                    } else if p.len() + 1 + j.len() + 1 > max_bytes {
                        pinned_block = None;
                        jit_block = None;
                    }
                }
            }
        }

        let aftlog_on = crate::aftlog::active(&self.live_settings());
        let mut whisper_block = session
            .filter(|s| aftlog_on && keep("aftlog") && !s.is_empty())
            .and_then(|sid| crate::aftlog::pending(&self.config.global_dir, sid));

        // 3. Reflex, owner posture (plus ghost-tip pilot), and bones state pulse lanes (`gap-prompt-lanes-every-harness`).
        let arrival_kind = crate::prompt_lanes::classify_prompt_arrival(call.payload(), prompt);
        // The guard that keeps refusing this seat (crate::refusaltell) leads the lane, inside the lane's own budget.
        let refusal_tell = keep("reflex")
            .then(|| self.refusal_tell(call, project.as_deref(), rendered.seat.as_deref(), session_str))
            .flatten()
            .filter(|t| t.line.len() <= reflex_budget);
        let (mut reflex_block, reflex_candidate_lines) = if keep("reflex") {
            let lead = refusal_tell.as_ref().map(|t| t.line.clone());
            let room = lead.as_ref().map_or(reflex_budget, |l| reflex_budget.saturating_sub(l.len() + 1));
            let (matched, items) = crate::prompt_lanes::reflex_lane_items_for_arrival(
                &self.config.global_dir,
                project.as_deref(),
                prompt,
                Some(arrival_kind),
                room,
            )
            .unzip();
            let block = match (lead, matched) {
                (Some(l), Some(m)) => Some(format!("{l}\n{m}")),
                (l, m) => l.or(m),
            };
            (block, items.unwrap_or_default())
        } else {
            (None, Vec::new())
        };
        let chat_dir = environ
            .get("FLEET_CHAT_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.config.chat.as_ref().map(|s| s.0.chat_dir().to_path_buf()));
        let mut ending_block: Option<String> = None;
        let posture_block = if keep("posture") || kept.by_seat() {
            let notice_block = crate::prompt_lanes::posture_lane_with_canonical(
                &self.config.global_dir,
                chat_dir.as_deref(),
                posture_budget,
            )
            .and_then(|n| self.filter_posture_notice(call, prompt, n, &mut rendered));
            let mut parts: Vec<String> = notice_block.into_iter().collect();
            // The ending and the ghost tip are the `posture` kind; the notice above is the away posture's safety line.
            if keep("posture") {
                let mut resolved_arrival: Option<crate::prompt_lanes::Arrival> = None;
                let ending = crate::prompt_lanes::ending_lane(
                    &self.config.global_dir,
                    &self.config.settings,
                    environ,
                    rendered.seat.as_deref(),
                    session,
                    || {
                        use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
                        let a = match hook_prompt(call.payload(), prompt, &self.config.global_dir, &self.config.settings) {
                            HookPrompt::Owner => crate::prompt_lanes::Arrival::Present,
                            HookPrompt::Unwritten => crate::prompt_lanes::Arrival::Pending,
                            HookPrompt::Other => crate::prompt_lanes::Arrival::Passive,
                        };
                        resolved_arrival = Some(a);
                        a
                    },
                    || crate::settle::prompt::heard_ending(&seen_dir, session_str),
                    || crate::away_ending::owner_quiet(&self.config.global_dir, &self.config.settings, call.payload(), rendered.seat.as_deref(), UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)),
                    self.ending_budget(),
                );
                rendered.posture_ending = ending.memo;
                rendered.posture_over_budget = ending.over_budget;
                ending_block = ending.block.or(ending.short.filter(|_| rendered.posture_notice.is_some()));
                if crate::ghosttip::enabled(&self.config.settings, rendered.seat.as_deref()) {
                    let passive = resolved_arrival.unwrap_or_else(|| {
                        use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
                        match hook_prompt(call.payload(), prompt, &self.config.global_dir, &self.config.settings) {
                            HookPrompt::Owner => crate::prompt_lanes::Arrival::Present,
                            HookPrompt::Unwritten => crate::prompt_lanes::Arrival::Pending,
                            HookPrompt::Other => crate::prompt_lanes::Arrival::Passive,
                        }
                    }) == crate::prompt_lanes::Arrival::Passive;
                    let flag_dir = chat_dir.clone().unwrap_or_else(|| fleetd_chat::store::resolve_store_paths(&self.config.global_dir, None).0);
                    let away_now = matches!(
                        fleetd_chat::owneraway::read(&flag_dir),
                        fleetd_chat::owneraway::Flag::Away { .. }
                    );
                    let now_f64 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                    let (tip_line, tip_after) = crate::ghosttip::turn_line(
                        &self.config.global_dir,
                        &self.config.state_root,
                        home,
                        &self.config.settings,
                        rendered.seat.as_deref(),
                        session,
                        call.payload(),
                        passive,
                        away_now,
                        now_f64,
                        None,
                    );
                    rendered.ghost_tip = tip_after;
                    if let Some(line) = tip_line {
                        parts.push(line);
                    }
                }
            }
            crate::prompt_lanes::join_within_budget(&parts, posture_budget)
        } else {
            None
        };
        let lanes_active = inject_enabled
            || whisper_block.is_some()
            || pinned_block.is_some()
            || pinned_in_context
            || reflex_block.is_some()
            || posture_block.is_some()
            || ending_block.is_some()
            || jit_block.is_some();
        let mut state_lane_out: Option<crate::prompt_lanes::StateLane> = None;
        let mut state_block = if keep("state") && state_budget > 0 {
            let state_wall = crate::heldwall::step_wall(
                &self.config.settings,
                crate::heldwall::STATE_WALL_KEY,
                250,
                call.deadline(),
            );
            let global_owned = self.config.global_dir.clone();
            let chat_owned = self.call_chat_dir(environ);
            let settings_owned = self.config.settings.clone();
            let seat_owned = rendered.seat.clone();
            let seen_dir_owned = seen_dir.clone();
            let session_owned = session_str.to_string();
            let transcript_owned = call.payload().get("transcript_path").and_then(Value::as_str).map(str::to_string);
            let now_f64 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            let (answered, got) = crate::heldwall::state_step().run(session_str, state_wall, move || {
                let owed = match seat_owned.as_deref() {
                    Some(seat) => crate::facts::owed_by::count_for_state(
                        &global_owned,
                        &chat_owned,
                        &settings_owned,
                        seat,
                        now_f64,
                    ),
                    None => 0,
                };
                let fill = crate::prompt_lanes::fill_clause(
                    &global_owned,
                    &settings_owned,
                    seat_owned.as_deref(),
                    transcript_owned.as_deref(),
                );
                let heard = crate::settle::prompt::heard_state_owes(&seen_dir_owned, &session_owned);
                Some(crate::prompt_lanes::state_lane_with_fill(
                    &global_owned,
                    state_budget,
                    lanes_active,
                    owed,
                    fill.as_deref(),
                    seat_owned.as_deref(),
                    heard.as_deref(),
                ))
            });
            let carried = crate::heldwall::state_step().take_carried(session_str).flatten();
            let out = if answered { got.flatten() } else { carried };
            state_lane_out = out.clone();
            out.and_then(|lane| lane.line)
        } else {
            None
        };

        // Bound non-pinned arrival lanes (`state` first, then `reflex`, then `jit`) by `inject.prompt_budget - pinned_bytes`
        // and the seat's own prose budget (`inject.prose_budget_by`, else its `inject.window_cap_ladder` tier); the owner's
        // posture stays outside both. A lane the bound cuts or drops is named in the fire log as `lane:<name>` under
        // `withheld.budget`: a seat at its budget is a finding (bloat), never a silent loss.
        let pinned_bytes = pinned_block.as_ref().map_or(0, |(p, _)| p.len());
        let mut arrival_limit = crate::inject_format::seat_prose_budget(
            &self.config.global_dir,
            &self.config.settings,
            environ,
            rendered.seat.as_deref(),
        );
        if prompt_budget > 0 {
            let rem = prompt_budget.saturating_sub(pinned_bytes);
            arrival_limit = Some(arrival_limit.map_or(rem, |c| c.min(rem)));
        }
        // The lookup is what this prompt asked for: it is kept whole and the other lanes give way to it.
        let looked_bytes = looked.as_ref().map_or(0, String::len);
        arrival_limit = arrival_limit.map(|limit| limit.saturating_sub(looked_bytes));
        if let Some(limit) = arrival_limit {
            let mut used = 0usize;
            for (name, slot) in [("state", &mut state_block), ("reflex", &mut reflex_block), ("jit", &mut jit_block)] {
                if let Some(text) = slot.as_ref() {
                    let room = limit.saturating_sub(used);
                    if text.len() <= room {
                        used += text.len();
                        continue;
                    }
                    rendered.withheld_budget.push(format!("lane:{name}"));
                    if room == 0 {
                        *slot = None;
                    } else {
                        let cut = crate::prompt_lanes::join_within_budget(std::slice::from_ref(text), room);
                        used += cut.as_ref().map_or(0, String::len);
                        *slot = cut;
                    }
                }
            }
        }

        // The aftlog line counts inside inject.max_bytes with every lane this answer delivers beside it, after those lanes'
        // own bounds, and yields to them: a line that does not fit whole is deferred, not marked delivered and named as
        // withheld by budget, and is said once on a later prompt that has the room.
        if inject_enabled {
            if let Some((_, line)) = whisper_block.as_ref() {
                let lane = |n: Option<usize>| n.map_or(0, |n| n + 1);
                let used = lane(looked.as_ref().map(String::len))
                    + lane(pinned_block.as_ref().map(|(p, _)| p.len()))
                    + lane(reflex_block.as_ref().map(String::len))
                    + lane(posture_block.as_ref().map(String::len))
                    + lane(ending_block.as_ref().map(String::len))
                    + lane(state_block.as_ref().map(String::len))
                    + lane(jit_block.as_ref().map(String::len));
                if used + line.len() + 1 > max_bytes {
                    whisper_block = None;
                    rendered.withheld_budget.push(crate::aftlog::FIRED_ID.to_string());
                }
            }
        }

        // The first-turn message after a compaction (crate::powercompact::practices): the practices, and the rules restore
        // when the start's answer had no room for it, staged by SessionStart(compact) so they ride IN ADDITION to the
        // owner words that answer holds. Its own section, each part under its own budget and outside inject.max_bytes;
        // said once: settlement removes it when this answer has left with it. It goes ahead of the pinned lane.
        let mut restored = String::new();
        if inject_enabled && keep("rules") {
            let staged = session
                .filter(|s| !s.is_empty())
                .and_then(|sid| self.config.fallback_root.get().and_then(|root| crate::powercompact::pending_first_turn(root, sid)));
            if let Some((digest, text)) = staged {
                rendered.first_turn = Some(digest);
                restored.clone_from(&text);
                judgment.notes.push(text);
            }
        }
        // The pinned lane, without the rules the restore beside it already says. Beside a first-turn message it goes only
        // where the whole answer still reaches the model (crate::answer_limit); else it is not said, and the next prompt
        // renders it again.
        if let Some((lane, digest)) = pinned_block {
            let lane = if restored.is_empty() { lane } else { crate::answer_limit::unsaid(&lane, &restored) };
            let room = (!restored.is_empty())
                .then(|| crate::answer_limit::limit(&self.live_settings(), call.harness_words().get("FLEET_AGENT_HARNESS").map_or(crate::answer_limit::CLAUDE, |h| h.trim())))
                .flatten();
            let beside = judgment.notes.iter().chain([&reflex_block, &posture_block, &ending_block, &state_block, &jit_block].into_iter().flatten()).chain(whisper_block.as_ref().map(|(_, l)| l));
            let used: usize = beside.chain(looked.as_ref()).map(|n| crate::answer_limit::len(n) + 2).sum();
            if !lane.is_empty() && room.is_some_and(|room| used + crate::answer_limit::len(&lane) > room) {
                rendered.fired.retain(|id| !pinned_delivered_ids.contains(id));
                rendered.withheld_budget.push("lane:pinned".to_string());
            } else {
                rendered.pinned = lane.len();
                rendered.pinned_block = Some(digest);
                rendered.fired_pinned = pinned_delivered_ids;
                if !lane.is_empty() {
                    judgment.notes.push(lane);
                }
            }
        }
        // After the pinned lane, which repeats, and ahead of the lanes that change by the turn: in this prompt's context
        // alone, never an earlier turn's, and past an answer's bound the lanes behind it wait, not it.
        judgment.notes.extend(looked.take());
        if let Some(lane) = reflex_block {
            let delivered_lines: BTreeSet<&str> = lane.lines().collect();
            for (id, line) in &reflex_candidate_lines {
                if delivered_lines.contains(line.as_str()) {
                    rendered.fired_reflex.push(id.clone());
                    rendered
                        .score_candidates
                        .push((format!("reflex:{id}"), crate::fireobserve::note(line)));
                }
            }
            rendered.reflex = lane.len();
            // A line the budget cut is not said: only a whole one ends the seat's wait for it.
            if let Some(tell) = refusal_tell.filter(|t| lane.lines().any(|l| l == t.line)) {
                rendered.fired.push(crate::settle::firelog::reflex_id(&tell.id));
                rendered.refusal_tell = Some(tell.guard);
            }
            judgment.notes.push(lane);
        }
        if let Some(lane) = posture_block {
            rendered.posture = lane.len();
            judgment.notes.push(lane);
        }
        if let Some(lane) = ending_block {
            rendered.posture += lane.len();
            rendered.ending = Some(lane.clone());
            judgment.notes.push(lane);
        }
        if let Some((id, line)) = whisper_block {
            rendered.whisper = line.len();
            rendered.aftlog = Some(id);
            rendered.fired.push(crate::aftlog::FIRED_ID.to_string());
            judgment.notes.push(line);
        }
        if let Some(lane) = state_block {
            rendered.state = lane.len();
            if let Some(out) = state_lane_out.as_ref() {
                rendered.state_owes = if out.clear_owes {
                    Some(String::new())
                } else {
                    match out.clause.as_ref() {
                        Some(clause) if lane.contains(clause.as_str()) => Some(
                            fleetd_infra::crypto::sha256_hex(clause.as_bytes())[..16].to_string(),
                        ),
                        Some(_) => Some(String::new()),
                        None => None,
                    }
                };
            }
            judgment.notes.push(lane);
        }
        let mut delivered_jit_typed_ids: BTreeSet<&str> = BTreeSet::new();
        if let Some(lane) = jit_block {
            let delivered_lines: BTreeSet<&str> = lane.lines().collect();
            let mut jit_scores = Vec::new();
            for (id, typed_id, line) in &jit_candidate_lines {
                if delivered_lines.contains(line.as_str()) {
                    rendered.fired_jit.push(id.clone());
                    delivered_jit_typed_ids.insert(typed_id.as_str());
                    jit_scores.push((id.clone(), crate::fireobserve::note(line)));
                }
            }
            // Place JIT candidates ahead of reflex candidates, preserving delivery order.
            jit_scores.extend(rendered.score_candidates);
            rendered.score_candidates = jit_scores;
            rendered.jit = lane.len();
            judgment.notes.push(lane);
        }
        // Only JIT entries whose rendered line actually went out fired or cooled (covers both `inject.max_bytes`
        // drops and `arrival_limit` drops/truncations in one place).
        if !rendered.jit_delivered.is_empty() {
            rendered.fired.retain(|id| {
                delivered_jit_typed_ids.contains(id.as_str())
                    || rendered.jit_delivered.iter().all(|(jit, _, _)| jit != id)
            });
            rendered.jit_delivered.retain(|(jit, _, _)| delivered_jit_typed_ids.contains(jit.as_str()));
        }
        if keep("state") {
            let aux_budget = if state_budget > 0 { state_budget } else { 512 };
            let transcript_str = call.payload().get("transcript_path").and_then(Value::as_str);
            let now_f64 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            if let Some(lane) = crate::selfsense::sense_turn(
                &self.config.global_dir,
                &self.config.settings,
                rendered.seat.as_deref(),
                session,
                transcript_str,
                now_f64,
                aux_budget,
            ) {
                judgment.notes.push(lane);
            }
        }
        Ok(rendered)
    }

    /// `inject.seat_lookup` (crate::lookup): the seat's program run on this prompt's question. None when the seat has no
    /// word, or the prompt asks nothing.
    fn seat_lookup(&self, call: &Call, prompt: &str, seat: Option<&str>, deadline: Option<Instant>) -> Option<crate::lookup::Looked> {
        let live = self.live_settings();
        let program = crate::lookup::program(live.get(crate::lookup::KEY), seat)?;
        if self.is_stamped_machine(call) {
            return None;
        }
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
        let words = if crate::settle::owner_provenance::opens_a_machine_envelope(prompt) {
            let chat = self.call_chat_dir(environ);
            let root = self.config.front_state_root();
            let store = fleetd_chat::store::resolve_chat_store(&self.config.global_dir, Some((&chat, root)));
            let own_lane = seat.map(fleetd_chat::store::dm_room).unwrap_or_default();
            let asked: Vec<String> = crate::settle::prompt::woken_rows(prompt)
                .into_iter()
                .filter_map(|(author, shown)| {
                    // A cut line names its row: that row is read whole, when it is the sender's own and no other
                    // seat's direct lane.
                    let whole = shown
                        .rsplit_once(" chat read --id ")
                        .and_then(|(_, rest)| rest.strip_suffix(" --full]"))
                        .and_then(|id| fleetd_chat::locate::row_by_id_for_seat(&store, id, seat.unwrap_or_default()))
                        .filter(|(room, row)| {
                            (*room == own_lane || !room.starts_with(fleetd_chat::store::DM_PREFIX))
                                && row.get("from").and_then(Value::as_str) == Some(author.as_str())
                        })
                        .and_then(|(_, row)| row.get("text").and_then(Value::as_str).map(str::to_owned));
                    crate::lookup::row_words(whole.as_deref().unwrap_or(&shown))
                })
                .collect();
            crate::lookup::typed(&asked.join("\n"))
        } else if crate::prompt_hold::fired_by_schedule(call.payload(), now) {
            None
        } else {
            crate::lookup::typed(prompt)
        }?;
        let clock = fleetd_chat::ownerclock::OwnerClock::of(&fleetd_chat::settings::Settings::new(&self.config.global_dir));
        let at = UtcTimestamp::now().map(|t| clock.beside(&t.to_string())).unwrap_or_default();
        let left = deadline.map(|d| d.saturating_duration_since(self.deadline_now()));
        Some(crate::lookup::run(&program, &words, environ, left, at.trim()))
    }

    /// The refusal tell this prompt owes its seat (crate::refusaltell), counted under the state lane's wall; a count past the
    /// wall is said at the session's next prompt. Reads live settings so skip-list or wall changes apply without restart.
    fn refusal_tell(&self, call: &Call, project: Option<&str>, seat: Option<&str>, session: &str) -> Option<crate::refusaltell::Tell> {
        let seat = seat.filter(|s| !s.is_empty())?.to_string();
        let steer = crate::prompt_lanes::refused_steer(&self.config.global_dir, project)?;
        let live = self.live_settings();
        let wall = crate::heldwall::step_wall(&live, crate::heldwall::STATE_WALL_KEY, 250, call.deadline());
        let prefix = live
            .get("friction.bypass_prefix")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| DEFAULT_BYPASS_PREFIX.to_string());
        let (global, front, settings) = (
            self.config.global_dir.clone(),
            self.config.front_state_root().to_path_buf(),
            (*live).clone(),
        );
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64)?;
        let step = crate::heldwall::refusal_step();
        let seat_work = seat.clone();
        let (answered, got) = step.run(session, wall, move || {
            crate::refusaltell::owed(&global, &front, &settings, &prefix, steer, &seat_work, now)
        });
        let carried = step.take_carried(session).flatten();
        if answered {
            got.flatten()
        } else {
            carried.filter(|t| crate::refusaltell::still_owed(&self.config.global_dir, &live, &seat, t))
        }
    }

    fn is_stamped_machine(&self, call: &Call) -> bool {
        crate::history::stamped_machine(call.payload())
    }

    fn is_helper_prompt(&self, call: &Call) -> bool {
        let payload = call.payload();
        crate::MACHINE_ENVELOPE_STAMPS.iter().all(|k| !payload.get(*k).is_some_and(crate::facts::truthy))
            && payload.get("agent_id").and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty())
    }

    fn prompt_enrichment_allowed(&self, call: &Call, prompt: &str, inject_enabled: bool) -> bool {
        if self.is_stamped_machine(call) {
            return false;
        }
        if crate::settle::owner_provenance::opens_a_machine_envelope(prompt)
            || prompt.trim_start().starts_with("[ghost tip]")
        {
            return inject_enabled
                && crate::settle::prompt::is_peer_wake_or_handback(
                    prompt,
                    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64),
                );
        }
        true
    }

    fn seat_project(&self, seat: &str) -> Option<String> {
        let mut roots: Vec<PathBuf> = Vec::with_capacity(3);
        if let Some(fb) = self.config.fallback_root.get() {
            roots.push(fb.clone());
        }
        let front_state = self.config.global_dir.join("fleetd-front");
        if !roots.iter().any(|r| r == &front_state) {
            roots.push(front_state);
        }
        let legacy_state = self.config.global_dir.join("fleetd");
        if !roots.iter().any(|r| r == &legacy_state) {
            roots.push(legacy_state);
        }
        let refs: Vec<&std::path::Path> = roots.iter().map(PathBuf::as_path).collect();
        crate::pinnedlane::seat_project_in(&refs, seat)
    }

    fn effective_pinned_config(&self) -> crate::pinned::PinnedConfig {
        let mut pinned_cfg = self.config.inject_config.pinned.clone();
        let settings = self.live_settings.current();
        if let Some(budget) = settings
            .get("inject.pinned_budget")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
        {
            if pinned_cfg.pinned_budget == crate::pinned::DEFAULT_PINNED_BUDGET
                || self.config.settings.get("inject.pinned_budget").and_then(Value::as_u64) != Some(budget as u64)
            {
                pinned_cfg.pinned_budget = budget;
            }
        }
        pinned_cfg
    }

    fn own_checkout_project(&self, settings: &BTreeMap<String, Value>) -> Option<String> {
        let repo = crate::facts::lane_stop::measured_repo(settings, self.config.release_root.as_deref())?;
        self.lane.project_for_cwd(&repo)
    }

    fn deliver_post_compact_rules_on_tool(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        after: &mut Vec<ValidatedEffect>,
    ) -> Result<(), EvaluationError> {
        if ["agent_id", "agentId", "isSidechain"]
            .iter()
            .any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy))
        {
            return Ok(());
        }
        let Some(sid) = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let home = self.config.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
        if !crate::settle::prompt::is_post_compact_epoch(&seen_dir, sid)
            || matches!(crate::settle::prompt::heard_pinned(&seen_dir, sid), Ok(Some(_)))
            || !self.live_settings.current().get("inject.enabled").and_then(Value::as_bool).unwrap_or(false)
        {
            return Ok(());
        }
        if !crate::settle::prompt::claim_post_compact_tool(&seen_dir, sid) {
            return Ok(());
        }
        let seat = self.call_seat(call);
        let project = self.lane.project_of(call.payload()).or_else(|| seat.as_deref().and_then(|s| self.seat_project(s)));
        let mut rendered = crate::settle::prompt::Rendered { seat, ..Default::default() };
        // The staged first-turn message stays for the next prompt, which alone settles it.
        if let Err(err) = self.deliver_post_compact_rules(call, "", project.as_deref(), None, false, judgment, &mut rendered) {
            crate::settle::prompt::release_post_compact_tool_claim(&seen_dir, sid);
            return Err(err);
        }
        if let Some(digest) = rendered.pinned_block {
            after.extend(crate::settle::prompt::session_pinned_effect(sid, &digest));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_post_compact_rules(
        &self,
        call: &Call,
        prompt: &str,
        project: Option<&str>,
        agy_carry_remaining: Option<usize>,
        with_first_turn: bool,
        judgment: &mut Judgment,
        rendered: &mut crate::settle::prompt::Rendered,
    ) -> Result<(), EvaluationError> {
        let Some(sid) = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let home = self.config.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
        let kept = crate::inject_format::keeps(
            &self.config.settings,
            self.live_settings().get(fleetd_infra::seatkeeps::KEY),
            environ,
            home,
            rendered.seat.as_deref(),
        );
        let staged = if with_first_turn && kept.keeps("rules") {
            self.config
                .fallback_root
                .get()
                .and_then(|root| crate::powercompact::pending_first_turn(root, sid))
        } else {
            None
        };
        let compact_epoch = crate::settle::prompt::is_compact_epoch(&seen_dir, sid);
        let heard_state = crate::settle::prompt::heard_pinned(&seen_dir, sid);
        let compact_pending = compact_epoch && !matches!(heard_state, Ok(Some(_)));
        if staged.is_none() && !compact_pending {
            return Ok(());
        }
        let mut restored = String::new();
        if let Some((digest, text)) = staged {
            rendered.first_turn = Some(digest);
            restored.clone_from(&text);
            judgment.notes.push(text);
        }
        if !kept.keeps("store") {
            return Ok(());
        }
        let mut pinned_cfg = self.effective_pinned_config();
        let prompt_budget_raw = crate::inject_format::prompt_budget(&self.config.settings);
        let prompt_budget = if prompt_budget_raw > 0
            && !(pinned_cfg.pinned_budget > crate::pinned::DEFAULT_PINNED_BUDGET && prompt_budget_raw == 2400)
        {
            prompt_budget_raw
        } else {
            0
        };
        let Some(mut lane) = self.lane.build_pinned_lane(project) else {
            return Ok(());
        };
        if prompt_budget > 0 {
            crate::pinned::order_by_prompt(&mut lane.always, prompt);
            pinned_cfg.pinned_budget = crate::inject_format::prompt_pinned_budget(
                &self.config.settings,
                prompt_budget,
                pinned_cfg.pinned_budget,
            );
        }
        let mut admitted = pinned_admission(&lane, &[], &pinned_cfg)
            .map_err(|e| EvaluationError::Failed(format!("pinned admission: {e}")))?;
        if prompt_budget > 0 {
            admitted.by_prompt = true;
        }
        let delivered_ids: Vec<String> = admitted
            .plan
            .iter()
            .filter(|item| {
                item.delivered && matches!(item.kind, PlanKind::Entry | PlanKind::GateEarned | PlanKind::Gate)
            })
            .filter_map(|item| item.typed_id.clone())
            .collect();
        let lines = render_pinned(&admitted, &pinned_cfg);
        if lines.is_empty() {
            return Ok(());
        }
        let text = lines.join("\n");
        let digest = crate::settle::prompt::pinned_digest(&text);
        // If `first-turn.txt` already delivered every pinned line, stamp `seen.pinned` so later
        // prompts in the same context do not duplicate the 18 standing rules.
        if !restored.is_empty() && crate::answer_limit::unsaid(&text, &restored).is_empty() {
            rendered.pinned = text.len();
            rendered.pinned_block = Some(digest);
            rendered.fired_pinned = delivered_ids.clone();
            rendered.fired.extend(delivered_ids);
            return Ok(());
        }
        if !compact_pending {
            return Ok(());
        }
        let max_bytes = self.config.setting_usize("inject.max_bytes", 200);
        if text.len() >= max_bytes || agy_carry_remaining.is_some_and(|room| text.len() > room) {
            return Ok(());
        }
        let remainder = if restored.is_empty() {
            text
        } else {
            crate::answer_limit::unsaid(&text, &restored)
        };
        rendered.pinned = remainder.len();
        rendered.pinned_block = Some(digest);
        rendered.fired_pinned = delivered_ids.clone();
        rendered.fired.extend(delivered_ids);
        if !remainder.is_empty() {
            judgment.notes.push(remainder);
        }
        Ok(())
    }

    /// PostToolUse/PostToolUseFailure enrichment for Devin (`adapter == "devin"`):
    /// 1. Placed Devin helpers (`agent_id` resolved from `sessions.db`, excluding `UNNAMED`) fire no
    ///    `SubagentStart` or `SessionStart`, so their first `devin:PostToolUse` delivers the helper
    ///    guide and all always-on rules ONCE per helper context (stamped under an isolated seen key).
    /// 2. Main Devin agent after `devin:PostCompact` carries the owner's words + standing grants
    ///    once per compaction generation if a tool call runs before the next prompt.
    fn enrich_devin_post_tool(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        after: &mut Vec<ValidatedEffect>,
    ) -> Result<(), EvaluationError> {
        let text = |k: &str| call.payload().get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let Some(sid) = text("session_id") else {
            return Ok(());
        };
        if let Some(aid) = text("agent_id").map(str::trim).filter(|a| !a.is_empty()) {
            if aid == fleetd_seats::devinstore::UNNAMED {
                return Ok(());
            }
            let settings = self.live_settings.current();
            if !settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false) {
                return Ok(());
            }
            let home = self.config.environ.get("HOME").map(String::as_str);
            let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &settings, home);
            let helper_key = crate::settle::prompt::devin_helper_seen_key(sid, aid);
            let mut probe = Judgment { verdict: Verdict::Allow { updated_input: None }, notes: Vec::new() };
            let pinned = self.enrich_subagent_start(call, &mut probe)?;
            let Some(note) = probe.notes.into_iter().next().filter(|n| !n.is_empty()) else {
                return Ok(());
            };
            let digest_source = pinned.as_deref().unwrap_or(note.as_str());
            let digest = crate::settle::prompt::pinned_digest(digest_source);
            let already_heard = matches!(
                crate::settle::prompt::heard_pinned(&seen_dir, &helper_key),
                Ok(Some(ref prior)) if prior.digest_matches(&digest)
            );
            if !already_heard {
                judgment.notes.push(note);
                after.extend(crate::settle::prompt::session_pinned_effect(&helper_key, &digest));
            }
            return Ok(());
        }
        if !self.is_stamped_machine(call) {
            let seat = self.call_seat(call);
            if let Some((carry, consume)) = crate::powercompact::devin_compact_carry(
                &self.config.global_dir,
                Some(self.config.front_state_root()),
                &self.live_settings(),
                call.payload(),
                seat.as_deref(),
                true,
            ) {
                judgment.notes.insert(0, carry);
                after.push(consume);
            }
        }
        Ok(())
    }

    fn enrich_subagent_start(
        &self,
        call: &Call,
        judgment: &mut Judgment,
    ) -> Result<Option<String>, EvaluationError> {
        let settings = self.live_settings.current();
        if !settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(None);
        }
        let mut inject_cfg = self.config.inject_config.clone().with_settings(&|key| settings.get(key).cloned());
        inject_cfg.subagent_helper_lines = self.config.subagent_helper_lines.clone();
        // A SessionStart (startup or compact) already carries the constitution's line (sessionstart::answer).
        let owed = call.event() != Event::SessionStart;
        if let Some(path) = crate::sessionstart::constitution_path(&self.config.global_dir, &settings).filter(|_| owed) {
            inject_cfg.subagent_helper_lines.push(crate::inject::subagent_constitution_line(&path));
        }
        inject_cfg.pinned = self.effective_pinned_config();
        if let Some(own) = self.own_checkout_project(&settings) {
            if !inject_cfg.own_projects.contains(&own) {
                inject_cfg.own_projects.push(own);
            }
        }
        let has_cwd = call
            .payload()
            .get("cwd")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let project = self
            .lane
            .project_of(call.payload())
            .or_else(|| {
                if has_cwd {
                    None
                } else {
                    self.call_seat(call)
                        .as_deref()
                        .and_then(|s| self.seat_project(s))
                }
            });
        let agent_type = call
            .payload()
            .get("agent_type")
            .or_else(|| call.payload().get("subagent_type"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let req = SubagentStartRequest {
            project: project.clone(),
            agent_type,
            guidance: self.config.subagent_guidance.clone(),
            spawn_steers: self.config.subagent_spawn_steers.clone(),
            pinned_lane: self.lane.build_pinned_lane(project.as_deref()),
        };
        if let Some(guide) = render_subagent_start(&req, &inject_cfg)
            .map_err(|e| EvaluationError::Failed(format!("subagent guide: {e}")))?
        {
            if !guide.additional_context.is_empty() {
                judgment.notes.push(guide.additional_context);
            }
            return Ok(guide.pinned_text);
        }
        Ok(None)
    }

    pub(crate) fn render_agy_wake_pinned(
        &self,
        cwd: Option<&str>,
        seat: Option<&str>,
        environ: &BTreeMap<String, String>,
        post_compact: bool,
    ) -> Result<Option<(WakePinned, Vec<String>)>, String> {
        let project = cwd.and_then(|c| self.lane.project_for_cwd(c));
        let Some(mut lane) = self.lane.build_pinned_lane(project.as_deref()) else {
            return Ok(None);
        };
        let candidates = lane.always.len();
        let mut static_quieted = Vec::new();
        if !post_compact {
            let live = self.live_settings();
            let loaded = crate::static_notes::StaticLoaded::load(
                &self.config.global_dir,
                self.config.front_state_root(),
                &live,
                environ,
                seat,
                cwd,
                true,
            );
            let mut kept = Vec::with_capacity(lane.always.len());
            for entry in lane.always {
                if loaded.covers(&entry.id, &entry.gloss, &entry.statement) {
                    static_quieted.push(format!("{}:{}", entry.etype, entry.id));
                } else {
                    kept.push(entry);
                }
            }
            lane.always = kept;
        }
        let pinned_cfg = self.effective_pinned_config();
        let admitted = pinned_admission(&lane, &[], &pinned_cfg)
            .map_err(|e| format!("pinned admission: {e}"))?;
        let lines = render_pinned(&admitted, &pinned_cfg);
        if lines.is_empty() && static_quieted.is_empty() {
            return Ok(None);
        }
        Ok(Some(((lines.join("\n"), admitted, candidates, project), static_quieted)))
    }

    fn commit_fable_reasoned_pass(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        after: &mut Vec<ValidatedEffect>,
        seat: Option<&str>,
        deadline: Option<Instant>,
    ) {
        let Some(pos) = after.iter().position(|e| e.op == "friction_record" && e.args.get("guard").and_then(Value::as_str) == Some("fable-spawn")) else { return };
        let effect = after.remove(pos);
        let tool = call.payload().get("tool_name").and_then(Value::as_str).unwrap_or("Agent");
        let model = effect.args.get("facts").and_then(|f| f.get("model")).and_then(Value::as_str).unwrap_or("fable");
        let reason = effect.args.get("reason").and_then(Value::as_str).unwrap_or("bypass:fable-reasoned");
        let live_settings = self.live_settings.current();
        let per_day = live_settings.get("capacity.fable_reasoned_spawns_per_day").and_then(Value::as_i64).unwrap_or(3);
        let retain = live_settings.get("friction.retain_days").and_then(Value::as_i64).filter(|d| *d > 0).unwrap_or(29);
        let index_bytes = crate::facts::lane_stop::friction_tail_max_bytes(live_settings.get("friction.tail_max_bytes"));
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let tail = "name opus, or have the owner run `fleet settings set capacity.fable_lanes_allowed true --because <why>`.";
        let unwritten = || format!("this {tool} spawn asks for the Fable model '{model}' with a FABLE: reason, but its pass could not be written to the friction ledger, so the bound capacity.fable_reasoned_spawns_per_day ({per_day}) cannot be held: {tail}");
        let mut fail = |msg: String| { judgment.notes.clear(); judgment.verdict = Verdict::Refuse { reason: msg }; };
        let _ = fs::create_dir_all(self.config.global_dir.join(".state"));
        let five_s = Instant::now() + std::time::Duration::from_secs(5);
        let lock_until = deadline.map_or(five_s, |d| d.min(five_s));
        let Ok(_guard) = fleetd_infra::fs::LockGuard::exclusive_until(&self.config.global_dir.join(".state/friction.jsonl.lock"), lock_until, std::time::Duration::from_millis(5)) else {
            return fail(unwritten());
        };
        match crate::facts::lane_stop::count_friction_passes(&self.config.global_dir, "fable-spawn", reason, 86_400, now, retain, index_bytes) {
            Ok(count) if count >= per_day => return fail(format!("this {tool} spawn asks for the Fable model '{model}' with a FABLE: reason, but {count} reasoned Fable spawns already ran on this host in the last 24 hours, the bound capacity.fable_reasoned_spawns_per_day ({per_day}): {tail}")),
            Err(_) => return fail(unwritten()),
            Ok(_) => {}
        }
        if crate::settle::friction::try_append_effect(&self.config.global_dir, &effect, seat, now).is_err() {
            fail(unwritten());
        }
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

fn load_rules_dir(
    rules_dir: &Path,
    config: &ChainConfig,
    door_store: Arc<DoorStoreWarmService>,
    settings: &Arc<crate::facts::LiveSettings>,
    lane: &Arc<PinnedSource>,
) -> Result<Option<(HostedHost, PinnedManifest, Arc<ApartTracker>)>, String> {
    if !rules_dir.is_dir() {
        return Ok(None);
    }
    let mut files: Vec<PathBuf> = fs::read_dir(rules_dir)
        .map_err(|e| format!("read rules_dir {}: {e}", rules_dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.extension().and_then(|s| s.to_str()) == Some("ts")
                && !path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| name.ends_with(".d.ts"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Ok(None);
    }

    let mut pinned_rules = Vec::with_capacity(files.len());
    for path in files {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("invalid rule filename: {}", path.display()))?;
        let id = stem.replace('_', "-");
        let target = fleetd_infra::fs::shared_target(&path)
            .map_err(|e| format!("read rule {}: {e}", path.display()))?;
        let bytes = fleetd_infra::fs::read_regular(&target)
            .map_err(|e| format!("read rule {}: {e}", path.display()))?;
        pinned_rules.push(PinnedRule {
            id,
            digest: content_digest(&bytes),
        });
    }

    let manifest = PinnedManifest::new(pinned_rules)
        .map_err(|e| format!("pinned manifest: {e:?}"))?;
    // One base for every call's fact host: the settings, caps and other duties' facts are shared, never copied per call.
    let base = crate::facts::FactBase {
        global_dir: config.global_dir.clone(),
        state_root: config.state_root.clone(),
        settings: Arc::clone(settings),
        caps: Arc::new(config.fact_caps.clone()),
        environ: config.environ.clone(),
        chat_dir: config.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()),
        session_start: config.session_start.clone(),
        door_store,
        external: config.external_facts.clone(),
        lane: Some(Arc::clone(lane)),
        fallback_root: Arc::clone(&config.fallback_root),
        tasks: Arc::clone(&config.tasks),
        git_bin: config.git_bin.clone(),
    };
    let provider = Arc::new(move |call: &Call| -> Box<dyn FactHost> { Box::new(base.host_for(call)) });

    let mut qjs_cfg = config.quickjs_config.clone();
    qjs_cfg.limits = qjs_cfg
        .limits
        .with_settings(&|key| config.settings.get(key).cloned());
    let apart_limits = ApartLimits::from(qjs_cfg.limits);
    let qjs = Arc::new(QuickJsEngine::new(qjs_cfg));
    let apart = Arc::new(ApartEngine::with_pool(qjs, apart_limits, Arc::new(ApartTracker::new()), config.rulehost_pool_size).with_fact_provider(provider));
    let tracker = apart.tracker();
    let hosted = HostedHost::load(apart, rules_dir, &manifest)
        .map_err(|e| format!("load hosted rules: {e}"))?;
    Ok(Some((hosted, manifest, tracker)))
}

const SEND_ACTS: &str = "hooks.send_acts";
/// How long a headless helper's compaction waits for its row; the record is folded in memory, so only a held lock takes time.
const ROW_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// A `compaction.*_chars` setting as SEAT has it, by its memory profile or the setting itself.
pub(crate) fn carry_chars(settings: &BTreeMap<String, Value>, global_dir: &Path, seat: Option<&str>, key: &str) -> usize {
    fleetd_seats::profiles::int(settings, None, global_dir, seat, key)
        .or_else(|| settings.get(key).or_else(|| crate::facts::catalog_default(key)).and_then(Value::as_i64))
        .and_then(|n| usize::try_from(n).ok()).unwrap_or(0)
}

pub(crate) fn send_line(acts: &[String], command: &str) -> Option<String> {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`'))
        .filter(|w| !w.is_empty())
        .map(|w| w.rsplit('/').next().unwrap_or(w))
        .collect();
    let ran_act = acts.iter().any(|act| {
        let want: Vec<&str> = act.split_whitespace().collect();
        !want.is_empty() && words.windows(want.len()).any(|w| w == want.as_slice())
    });
    if !ran_act {
        return None;
    }
    if crate::verbs::asks_help(&words) || words.iter().take_while(|w| **w != "--").any(|w| *w == "--dry-run" || *w == "--dry") {
        return None;
    }
    Some(
        "[fleet sent] the note above stops nothing. Read the answer of the command: if it says refused or NOT STORED, nothing went out, and you send it again in the form it names. If not, it went out as written: do not send it again; if the note shows it wrong, send ONE new row that says what it corrects."
            .to_owned(),
    )
}

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let decoded = [("&amp;", '&'), ("&lt;", '<'), ("&gt;", '>'), ("&quot;", '"'), ("&apos;", '\'')]
            .into_iter()
            .find_map(|(ent, ch)| after.strip_prefix(ent).map(|tail| (ch, tail)));
        match decoded {
            Some((ch, tail)) => {
                out.push(ch);
                rest = tail;
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Strip a trailing incomplete XML entity prefix left if Monitor's truncation cut mid-entity before `...(truncated)`.
fn strip_partial_xml_entity(s: &str) -> &str {
    const PREFIXES: [&str; 15] = [
        "&amp", "&am", "&a", "&apos", "&apo", "&ap", "&quot", "&quo", "&qu", "&q", "&lt", "&l", "&gt", "&g", "&",
    ];
    for p in PREFIXES {
        if let Some(head) = s.strip_suffix(p) {
            return head;
        }
    }
    s
}

/// `mood_ask_mark`, refocus's and quote-check's `mark_scope_note`, beacon-stopped's `set_state` stay unwritten and the seat's next prompt that can carry the note says it.
fn unsaid_on_background(call: &Call, answers: &mut [RuleAnswer], ask_said: bool) {
    let prompt = call.payload().get("prompt").and_then(Value::as_str).unwrap_or("");
    if !crate::settle::prompt::bg_result(prompt) || answers.iter().any(|a| a.effects.iter().any(|e| e.op == "consume_note")) {
        return;
    }
    for answer in answers.iter_mut().filter(|a| matches!(a.verdict, RuleVerdict::Note { .. })) {
        answer.effects.retain(|e| ask_said && e.op == "mood_ask_mark");
    }
}

/// The rungs whose note is text of a kind (`inject.seat_keeps`); a rung not named here is a guard or delivers rows, and
/// is never held back. A dropped note leaves its effects unwritten, so no ask or latch is spent on a seat that did not
/// hear it. Refocus says three things in one note: the owner's asks stay, the open directives and the refocus line are
/// kinds of their own, and its counters are written either way.
fn angle_wait_note_target(text: &str) -> Option<&str> {
    let rest = text.split_once(" waiting on ")?.1;
    let target = rest.split_once(',')?.0.trim();
    (!target.is_empty()).then_some(target)
}

fn is_fab_job_id(s: &str) -> bool {
    s.strip_prefix("job_").is_some_and(|hex| hex.len() >= 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn expand_fabd_path(raw: &str, global_dir: &Path, environ: &BTreeMap<String, String>) -> PathBuf {
    let expanded = raw.replace("{global}", &global_dir.to_string_lossy());
    if let Some(rest) = expanded.strip_prefix("~/") {
        if let Some(home) = environ.get("HOME").filter(|h| !h.is_empty()).cloned().or_else(|| std::env::var("HOME").ok()) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(expanded)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FabdJobState {
    Active,
    EndedFailed,
    EndedOther,
}

fn angle_wait_stamp_red(effects: &mut [crate::Effect], now: f64) {
    for eff in effects {
        if eff.op == "set_state" {
            if let Some(val) = eff.args.get_mut("value").and_then(Value::as_object_mut) {
                val.insert("red_at".to_owned(), json!(now));
            }
        }
    }
}

fn angle_wait_red_at(effects: &[crate::Effect]) -> Option<f64> {
    effects.iter().find_map(|eff| {
        if eff.op != "set_state" {
            return None;
        }
        eff.args.get("value")?.get("red_at")?.as_f64().filter(|v| v.is_finite())
    })
}

fn angle_wait_drop_job(effects: &mut [crate::Effect], job_id: &str) {
    for eff in effects {
        if eff.op == "set_state" {
            if let Some(val) = eff.args.get_mut("value").and_then(Value::as_object_mut) {
                if let Some(jobs) = val.get_mut("jobs").and_then(Value::as_object_mut) {
                    jobs.remove(job_id);
                }
                if val.get("current").and_then(Value::as_str) == Some(job_id) {
                    val.insert("current".to_owned(), Value::Null);
                }
                if let Some(said) = val.get_mut("said").and_then(Value::as_array_mut) {
                    said.retain(|v| v.as_str() != Some(job_id));
                }
            }
        }
    }
}

fn angle_wait_unsay_job(effects: &mut [crate::Effect], job_id: &str) {
    for eff in effects {
        if eff.op == "set_state" {
            if let Some(val) = eff.args.get_mut("value").and_then(Value::as_object_mut) {
                if let Some(said) = val.get_mut("said").and_then(Value::as_array_mut) {
                    said.retain(|v| v.as_str() != Some(job_id));
                }
            }
        }
    }
}

fn is_readonly_shell_cmd(cmd: &str) -> bool {
    let first = cmd.split(['|', ';', '&', '\n']).next().unwrap_or("").trim();
    let mut parts = first.split_whitespace();
    let Some(prog) = parts.next() else { return false };
    let prog = prog.rsplit('/').next().unwrap_or(prog);
    if matches!(prog, "rg" | "grep" | "egrep" | "fgrep" | "cat" | "sed" | "head" | "tail" | "less" | "nl" | "bat" | "awk") {
        return true;
    }
    if prog == "git" {
        let mut sub = parts.next();
        while sub == Some("-C") {
            let _ = parts.next();
            sub = parts.next();
        }
        return matches!(sub, Some("grep" | "show" | "log" | "diff" | "blame" | "status"));
    }
    false
}

fn text_indicates_red_or_failure(text: &str) -> bool {
    let clip = if text.len() > 65536 { &text[..text.floor_char_boundary(65536)] } else { text };
    for pat in [
        "test result: FAILED",
        "state=FAILED",
        "status=FAILED",
        "\"state\":\"FAILED\"",
        "\"state\": \"FAILED\"",
        "\"status\":\"FAILED\"",
        "--- FAIL: ",
        "FAILED (",
    ] {
        if clip.contains(pat) {
            return true;
        }
    }
    for line in clip.lines() {
        let t = line.trim_start();
        if t.starts_with("FAILED ") {
            return true;
        }
        for key in ["exit_code=", "exited with code ", "exit status "] {
            if let Some(rest) = line.split_once(key).map(|(_, r)| r) {
                if rest.bytes().next().is_some_and(|b| matches!(b, b'1'..=b'9')) {
                    return true;
                }
            }
        }
    }
    false
}

fn tool_response_indicates_failure(payload: &crate::payload::Payload) -> bool {
    let Some(resp) = payload.get("tool_response") else { return false };
    if let Some(obj) = resp.as_object() {
        if ["is_error", "isError", "interrupted"].iter().any(|k| obj.get(*k).and_then(Value::as_bool) == Some(true)) {
            return true;
        }
        if ["exit_code", "exitCode", "returncode", "code"].iter().any(|k| obj.get(*k).and_then(Value::as_i64).is_some_and(|c| c != 0)) {
            return true;
        }
    }
    let cmd = payload.get("tool_input").and_then(|v| v.get("command")).and_then(Value::as_str).unwrap_or("");
    if is_readonly_shell_cmd(cmd) {
        return false;
    }
    if let Some(s) = resp.as_str() {
        return text_indicates_red_or_failure(s);
    }
    if let Some(obj) = resp.as_object() {
        for k in ["stdout", "stderr"] {
            if obj.get(k).and_then(Value::as_str).is_some_and(text_indicates_red_or_failure) {
                return true;
            }
        }
    }
    false
}

fn fabd_job_state(
    global_dir: &Path,
    live: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    job_id: &str,
) -> FabdJobState {
    let raw_root = live
        .get("fabd_node.root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("{global}/fabd");
    let root = expand_fabd_path(raw_root, global_dir, environ);
    let sock = environ
        .get("FABD_SOCKET")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("state").join("run").join("fabd.sock"));
    let tok_path = environ
        .get("FABD_TOKEN_FILE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let raw_tok = live
                .get("fabd_node.admin_token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("state/credentials/domain-admin.token");
            let p = expand_fabd_path(raw_tok, global_dir, environ);
            if p.is_absolute() { p } else { root.join(p) }
        });
    // fail-open-allow: angle-wait state check is advisory; missing or unreadable fabd token keeps the note.
    let Ok(token) = std::fs::read_to_string(&tok_path) else { return FabdJobState::Active };
    let token = token.trim();
    if token.is_empty() {
        return FabdJobState::Active;
    }
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&sock) else { return FabdJobState::Active };
    let timeout = Some(std::time::Duration::from_millis(200));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let hello = json!({
        "op": "hello",
        "proto": 1u32,
        "client": "angle-wait-check",
        "token": token,
    });
    if fleetd_infra::frame::write_frame(&mut stream, &hello, 1 << 20).is_err() {
        return FabdJobState::Active;
    }
    let Ok(hresp) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { return FabdJobState::Active };
    if hresp.get("ok").and_then(Value::as_bool) != Some(true) {
        return FabdJobState::Active;
    }
    let req = json!({ "op": "job.get", "job": job_id });
    if fleetd_infra::frame::write_frame(&mut stream, &req, 1 << 20).is_err() {
        return FabdJobState::Active;
    }
    let Ok(resp) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { return FabdJobState::Active };
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return FabdJobState::Active;
    }
    let Some(job) = resp.get("job") else { return FabdJobState::Active };
    match job.get("state").and_then(Value::as_str) {
        Some("FAILED") => FabdJobState::EndedFailed,
        Some("SUCCEEDED" | "CANCELLED" | "CANCEL_REQUESTED") => FabdJobState::EndedOther,
        _ if job.get("terminal").and_then(Value::as_bool) == Some(true) => FabdJobState::EndedOther,
        _ => FabdJobState::Active,
    }
}

fn unsaid_for_seat(kept: &BTreeSet<String>, answers: &mut [RuleAnswer]) {
    for answer in answers.iter_mut() {
        let RuleVerdict::Note { text } = &mut answer.verdict else { continue };
        let kind = match answer.id.as_str() {
            "mood-ask" => "mood",
            "lead-hand" => "hand",
            "door-notes" => "store",
            "skill-cue" => "reflex",
            "speaker-line" => "who",
            "width-note" => "state",
            "refocus" => {
                if !kept.contains("refocus") {
                    if let Some(at) = text.find("[fleet refocus]") {
                        text.truncate(at);
                    }
                }
                if !kept.contains("directives") {
                    if let Some((span, _)) = crate::facts::ownerwords::directives_in(text) {
                        text.replace_range(span, "");
                    }
                }
                text.truncate(text.trim_end().len());
                if text.is_empty() {
                    answer.verdict = RuleVerdict::Abstain;
                }
                continue;
            }
            _ => continue,
        };
        if !kept.contains(kind) {
            answer.verdict = RuleVerdict::Abstain;
            answer.effects.clear();
        }
    }
}

fn stop_outcome_reads(rec: &crate::settle::stopreads::ReadsRec, answers: &[RuleAnswer]) {
    let Some(answer) = answers.iter().find(|a| a.id == "stop-clean") else { return };
    match &answer.verdict {
        RuleVerdict::Abstain | RuleVerdict::Note { .. } => rec.raw("phase", Value::Null),
        RuleVerdict::Refuse { reason, .. } => {
            for kind in ["inbox", "beacon"] {
                if rec.held(kind) {
                    rec.flag(
                        &format!("taught.{kind}"),
                        reason.contains(&format!("fleet store get hook:{kind}")),
                    );
                }
            }
            if answer.effects.iter().any(|e| e.op == "stopreply_latch") {
                rec.flag("reply", true);
            }
        }
        _ => {}
    }
}

fn descriptors_from_host(
    hosted: &HostedHost,
    manifest: &PinnedManifest,
) -> Vec<OwnedSelectionDescriptor> {
    let mut out = Vec::new();
    for rule in manifest.rules() {
        let Some(desc) = hosted.descriptor(&rule.id) else {
            continue;
        };
        if !matches!(desc.phase.as_str(), "preflight" | "judge") {
            continue;
        }
        let on = parse_descriptor_on(desc);
        if on.is_empty() {
            continue;
        }
        out.push(OwnedSelectionDescriptor {
            id: desc.id.clone(),
            on,
            dispatch: Dispatch::Hosted {
                costly: desc.cost != "cheap",
            },
        });
    }
    out
}

fn parse_descriptor_on(desc: &Descriptor) -> Vec<OwnedOn> {
    let mut out = Vec::new();
    for entry in &desc.events {
        if let Some((ev_str, tool)) = entry.split_once(':') {
            if let Ok(ev) = ev_str.parse::<Event>() {
                if !tool.is_empty() {
                    out.push(OwnedOn::Tool(ev, tool.to_string()));
                }
            }
        } else if let Ok(ev) = entry.parse::<Event>() {
            out.push(OwnedOn::Event(ev));
        }
    }
    out
}

/// The settle packs a call dispatches explicitly once its answer lets it end, never rungs of the chain: (rule, event, where its fault is filed, the one effect op it hands on).
const SETTLE_PACKS: &[(&str, Event, &str, &str)] =
    &[("said-done", Event::Stop, crate::settle::saiddone::WHERE, crate::settle::saiddone::RECORD)];

fn resolved_chain(settings: &BTreeMap<String, Value>, descriptors: &[OwnedSelectionDescriptor]) -> Vec<String> {
    let listed = settings
        .get(JUDGE_RUNGS_KEY)
        .or_else(|| crate::facts::catalog_default(JUDGE_RUNGS_KEY))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let rungs: BTreeSet<&str> = descriptors.iter().map(|d| d.id.as_str()).collect();
    let mut seen = BTreeSet::new();
    std::iter::once(SPEAKER_LINE)
        .chain(listed.iter().filter_map(Value::as_str))
        .chain(AFTER_THE_LIST)
        .filter(|id| rungs.contains(id) && seen.insert(*id))
        .map(str::to_string)
        .collect()
}

/// Whether `judge.rungs` can take `id` in: a rule this release carries (rules/files.txt, its id the file's name) that runs by
/// the list, not beside it ([`resolved_chain`], [`SETTLE_PACKS`]).
pub fn is_listed_rung(id: &str) -> bool {
    fleetd_store::settings::rungs::has_rule(id)
        && id != SPEAKER_LINE
        && !AFTER_THE_LIST.contains(&id)
        && !SETTLE_PACKS.iter().any(|(rule, ..)| *rule == id)
}

pub const JUDGE_RUNGS_KEY: &str = "judge.rungs";
const AFTER_THE_LIST: [&str; 11] = [WIDTH_NOTE, STATE_CLAIM, HUB_LOAD_GUARD, SPAWN_WIP, LEGACY_FENCE, IMAGE_READ, POST_GUARD, TEAMMATE_NOTE, ORCA_SEND_NOTE, OWING_STOP, CUT_TEXT];
const TEAMMATE_NOTE: &str = "teammate-note";
const ORCA_SEND_NOTE: &str = "orca-send-note";
const OWING_STOP: &str = "owing-stop";
const CUT_TEXT: &str = "cut-text";
const SPEAKER_LINE: &str = "speaker-line";
const WIDTH_NOTE: &str = "width-note";
const STATE_CLAIM: &str = "state-claim";
const HUB_LOAD_GUARD: &str = "hub-load-guard";
/// The last look before a start: the places this seat's helpers take of `cap`, as the board and the hand judge them, never every subagent alive.
pub fn door_taken(cap: i64, live: i64, waiting: Option<i64>, seat: Option<&str>, settings: &BTreeMap<String, Value>) -> i64 {
    let said = |key: &str| settings.get(key).or_else(|| crate::facts::catalog_default(key)).cloned().unwrap_or(Value::Null);
    let holds = said("subagent_cap.waiting_holds_lane").as_bool().unwrap_or(false);
    // A words list stands over the shipped words, as the board reads it: a list that drops `*` keeps the shipped `*=2`.
    let words = |v: &Value| v.as_array()?.iter().map(|w| w.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>();
    let mut raw = said("subagent_cap.waiting_ceiling_x");
    if let (Some(base), Some(over)) = (crate::facts::catalog_default("subagent_cap.waiting_ceiling_x").and_then(words), words(&raw)) {
        raw = fleetd_infra::settings_keyed::merge_words(&base, &over).into();
    }
    let parked_x = fleetd_infra::helperplaces::parked_x(holds, &raw, seat, None, str::to_owned);
    fleetd_infra::helperplaces::taken_of(cap, live, waiting, parked_x)
}

const SPAWN_WIP: &str = "spawn-wip";
/// Retired legacy release door fenced by hand (rules/legacy_fence.ts): native-only, so beside the list.
const LEGACY_FENCE: &str = "legacy-fence";
const IMAGE_READ: &str = "image-read";
const POST_GUARD: &str = "post-guard";
/// The spawn door's lane reservation rung (crate::spawnreserve): the guard's own name in a refusal's friction tally.
const SPAWN_GUARD: &str = "subagent-cap";
const PLAN_CASES: &str = "plan-cases";
const ROW_GUARD: &str = "row-guard";

/// Every distinct task row id named in `text` (after `PRIOR-ART` tails are stripped) in appearance order: explicit
/// task references (`task/N`, `tNNNNN`, ...) and `lane/<name>` tokens (which may hold bare 5-6 digit task numbers).
fn said_task_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_all = |ids: Vec<String>| {
        for id in ids {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    };
    let bytes = text.as_bytes();
    let mut cursor = 0;
    let mut i = 0;
    while i + 5 < bytes.len() {
        let prev = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'/' | b'.' | b'-'));
        if !prev && bytes[i..].starts_with(b"lane/") && bytes[i + 5].is_ascii_alphanumeric() {
            let mut j = i + 6;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'.' | b'_' | b'-')) {
                j += 1;
            }
            push_all(fleetd_tasks::custody::explicit_task_ids(&text[cursor..i]));
            push_all(fleetd_tasks::custody::lane_task_ids(&text[i..j]));
            cursor = j;
            i = j;
            continue;
        }
        i += 1;
    }
    push_all(fleetd_tasks::custody::explicit_task_ids(&text[cursor..]));
    out
}

fn row_busy_refusal(row: &str, holder: &str) -> String {
    let talk = if let Some(rest) = holder.strip_prefix("in-agent helper ") {
        let id = rest.split_whitespace().next().unwrap_or(holder);
        format!("send it to the running helper (`SendMessage` / `send_message` to `{id}`)")
    } else {
        format!("let {holder} finish or send it to its seat")
    };
    if holder.starts_with("headless helper ") {
        let task = row.split('#').next().unwrap_or(row);
        return format!(
            "[fleet row-guard] {row} is already worked by {holder}; do not start a second helper on the same row. Fleet started it itself: write a comment on {task} (`fab task comment {task}`), it is told at its next tool call, and it frees the row when it ends. Or name your own part: a line PART: <word> in your brief."
        );
    }
    format!(
        "[fleet row-guard] {row} is already worked by {holder}; do not start a second helper on the same row. To update it, {talk}, or name your own part: a line PART: <word> in your brief."
    )
}

/// The one note to a helper that takes a part beside `holder`, which holds the whole row.
fn row_beside_note(row: &str, holder: &str, part: &str) -> String {
    let send = holder.strip_prefix("in-agent helper ").and_then(|rest| rest.split_whitespace().next())
        .map_or_else(String::new, |id| format!("send it to `{id}` (`SendMessage` / `send_message`), or "));
    format!("[fleet row-guard] {holder} works the rest of {row}: tell it which part you took: {send}`fab task comment {row} 'PART {part} is taken'`.")
}

/// When an untitled brief names more than one open row outside `PRIOR-ART`, pick the row explicitly designated as
/// this helper's work (`ROW:`/`TASK:` header, or a work-target phrase directly before a task or `lane/` token),
/// returning `None` when none matches so the caller falls back to the first open row.
fn explicit_worked_row(said: &str, open_ids: &[String]) -> Option<String> {
    for line in said.lines() {
        let t = line.trim_start_matches([' ', '\t']);
        let t = t.strip_prefix(['-', '*']).filter(|l| l.starts_with([' ', '\t'])).unwrap_or(t).trim_start_matches([' ', '\t']);
        let t = t.strip_prefix('`').unwrap_or(t);
        let rest = ["ROW", "TASK"].iter().find_map(|h| {
            t.get(..h.len())
                .filter(|p| p.eq_ignore_ascii_case(h))
                .and_then(|_| t[h.len()..].strip_prefix('`').or(Some(&t[h.len()..])))
                .and_then(|r| r.trim_start_matches([' ', '\t']).strip_prefix(':'))
        });
        if let Some(rest) = rest {
            if let Some(id) = said_task_ids(rest).into_iter().find(|id| open_ids.contains(id)) {
                return Some(id);
            }
        }
    }
    const CUES: [&str; 10] = [
        "work on row",
        "work row",
        "work on",
        "work in",
        "work",
        "fix row",
        "fix",
        "finish it on",
        "finish on",
        "finish",
    ];
    let lower = said.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut best: Option<(usize, String)> = None;
    for cue in CUES {
        let mut from = 0;
        while let Some(rel) = lower[from..].find(cue) {
            let pos = from + rel;
            from = pos + cue.len();
            if pos > 0 && bytes[pos - 1].is_ascii_alphanumeric() {
                continue;
            }
            let after = pos + cue.len();
            if !bytes.get(after).is_some_and(|b| matches!(b, b' ' | b'\t')) {
                continue;
            }
            let rest = lower[after..].trim_start_matches([' ', '\t']);
            let tok = rest.split_whitespace().next().unwrap_or("").trim_matches(['`', '\'', '"']);
            let ids = if tok.starts_with("lane/") {
                fleetd_tasks::custody::lane_task_ids(tok)
            } else {
                fleetd_tasks::custody::explicit_task_ids(tok)
            };
            if let Some(id) = ids.into_iter().find(|id| open_ids.contains(id)) {
                if best.as_ref().is_none_or(|(best_pos, _)| pos < *best_pos) {
                    best = Some((pos, id));
                }
            }
        }
    }
    best.map(|(_, id)| id)
}

/// Whether a spawn `PostToolUse` payload launched an asynchronous/background subagent that continues running after
/// the tool returns (Claude `run_in_background` / `async_launched` / `isAsync`, or Antigravity `invoke_subagent` /
/// `conversationId`). A `PostToolUse` carrying a truthy `tool_response.error` failed and is never kept async.
fn is_async_spawn(payload: &Map<String, Value>) -> bool {
    let tr = payload.get("tool_response").and_then(Value::as_object);
    let has_error = tr
        .and_then(|m| m.get("error"))
        .is_some_and(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.trim().is_empty(),
            _ => true,
        });
    if has_error {
        return false;
    }
    let agy_spawn = payload
        .get("toolCall")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        == Some("invoke_subagent");
    if agy_spawn {
        return true;
    }
    let bg_input = payload
        .get("tool_input")
        .and_then(Value::as_object)
        .and_then(|ti| ti.get("run_in_background"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if bg_input {
        return true;
    }
    let Some(tr) = tr else {
        return false;
    };
    tr.get("status").and_then(Value::as_str) == Some("async_launched")
        || tr.get("isAsync").and_then(Value::as_bool) == Some(true)
        || tr.get("conversationId").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
}
/// The tools that start a subagent, the cap's own subject (`rules/subagent_cap.ts`).
const SPAWN_TOOLS: [&str; 3] = ["Agent", "Task", DEVIN_SPAWN];


fn normalized_tool_for(event: Event, payload: &Object) -> Option<&str> {
    let explicit = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if explicit.is_some() {
        return explicit;
    }
    if matches!(
        event,
        Event::PreToolUse | Event::PostToolUse | Event::PostToolUseFailure
    ) {
        return None;
    }
    None
}

fn check_max_command_chars(scalars: &Scalars, limit: usize) -> Option<String> {
    if limit == 0 {
        return None;
    }
    let is_shell = matches!(scalars.tool.as_str(), Some("Bash" | "Monitor"));
    if !is_shell {
        return None;
    }
    let count = scalars.command_chars()?;
    if count > limit {
        Some(format!(
            "command is {count} chars, over judge.max_command_chars ({limit}): split or shorten it."
        ))
    } else {
        None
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

#[cfg(test)]
mod failopen_wave4_tests {
    use super::*;
    use crate::call::Decode as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn scratch_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("failopen-w4-chains-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stop_ending_reads_live_settings_when_idle_act_toggled_off() {
        let dir = scratch_dir("stop-live-settings");
        let session = "sess-stop-live";
        let settings_path = dir.join("settings.json");
        fs::write(&settings_path, json!({ "away.ending_mode": "headline" }).to_string()).unwrap();

        let transcript = dir.join(format!("{session}.jsonl"));
        let wake = json!({
            "type": "user", "sessionId": session, "isSidechain": false, "promptId": "p-wake",
            "origin": {"kind": "task-notification", "producer": "session-task"},
            "timestamp": "2026-12-21T11:26:06Z",
            "message": {"role": "user", "content": "<task-notification>\n<event>[fleet chat #meld-0 → seat-a @2026-12-21T11:26:06Z] dispatches: (a fleet service, not the owner) [ACT] @seat-a review abc123</event>\n</task-notification>"}
        });
        fs::write(&transcript, format!("{wake}\n")).unwrap();

        let mut cfg = crate::rulewall::chain(&dir);
        cfg.settings = BTreeMap::from([("away.ending_mode".to_string(), json!("headline"))]);
        let host = ProductionRuleHost::from_parts(cfg, None, None, "test").expect("host");

        let stop_body = serde_json::to_vec(&json!({
            "session_id": session,
            "transcript_path": transcript.to_string_lossy(),
            "last_assistant_message": "ACL82 // idle headline"
        }))
        .unwrap();
        let call1 = Call::decode(Event::Stop, &stop_body).expect("call1");
        let eval1 = host.evaluate_call(&call1, "stop-live-1", SelectionMode::Full).expect("eval1");
        assert!(
            matches!(&eval1.judgment.verdict, Verdict::Refuse { reason } if reason.starts_with("[fleet stop-guard] AWAY(idleact)")),
            "expected idleact refusal while setting is on, got {:?}",
            eval1.judgment.verdict
        );

        // Live-flip away.ending_refuses_idle_act off via atomic settings.json replacement (new inode).
        let tmp = dir.join("settings.json.tmp");
        fs::write(
            &tmp,
            json!({ "away.ending_mode": "headline", "away.ending_refuses_idle_act": false }).to_string(),
        )
        .unwrap();
        fs::rename(&tmp, &settings_path).unwrap();

        let call2 = Call::decode(Event::Stop, &stop_body).expect("call2");
        let eval2 = host.evaluate_call(&call2, "stop-live-2", SelectionMode::Full).expect("eval2");
        assert!(
            matches!(eval2.judgment.verdict, Verdict::Allow { .. }),
            "turning away.ending_refuses_idle_act off in settings.json must take effect live, got {:?}",
            eval2.judgment.verdict
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn angle_wait_ignores_killed_and_terminal_fab_jobs_14939() {
        use std::os::unix::net::UnixListener;

        let dir = scratch_dir("angle-wait-14939");
        let sock_dir = dir.join("state/run");
        let cred_dir = dir.join("state/credentials");
        fs::create_dir_all(&sock_dir).unwrap();
        fs::create_dir_all(&cred_dir).unwrap();
        let sock_path = sock_dir.join("fabd.sock");
        fs::write(cred_dir.join("domain-admin.token"), "test-tok\n").unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
                let Ok(hello) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { continue };
                let ok_tok = hello.get("token").and_then(Value::as_str) == Some("test-tok");
                let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": ok_tok}), 1 << 20);
                if !ok_tok { continue; }
                let Ok(req) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { continue };
                let jid = req.get("job").and_then(Value::as_str).unwrap_or("");
                let state = match jid {
                    "job_dead00000000000000000001" => "CANCELLED",
                    "job_live00000000000000000002" | "job_c96bf44a7fd65cdaee110ea5" => "RUNNING",
                    _ => "SUCCEEDED",
                };
                let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": true, "job": {"job_id": jid, "state": state}}), 1 << 20);
            }
        });

        let rules_dir = dir.join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        let src_rule = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../rules/angle_wait.ts");
        fs::copy(&src_rule, rules_dir.join("angle_wait.ts")).unwrap();

        let mut cfg = crate::rulewall::chain(&dir);
        let state_root = cfg.state_root.clone();
        cfg.rules_dir = Some(rules_dir);
        cfg.rungs = vec!["angle-wait".to_owned()];
        cfg.descriptors.clear();
        cfg.settings = BTreeMap::from([
            ("angles.wait_s".to_owned(), json!(60)),
            ("angles.window_s".to_owned(), json!(3600)),
            ("angles.min_used".to_owned(), json!(2)),
            ("angles.families".to_owned(), json!(["claude=claude", "gemini=gemini"])),
            ("fabd_node.root".to_owned(), json!(dir.to_string_lossy())),
            ("fabd_node.admin_token".to_owned(), json!("state/credentials/domain-admin.token")),
        ]);
        let host = ProductionRuleHost::open(cfg).expect("host");
        let seed_wait = |session: &str, job: &str, age_s: f64| {
            let now = fleetd_infra::time::now_epoch();
            let p = state_root.join("session-state/angle-wait").join(format!("{session}.json"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let tmp = p.with_extension("json.tmp");
            fs::write(
                &tmp,
                json!({
                    "version": 1,
                    "state": {
                        "seen": {},
                        "asked": {},
                        "jobs": { job: [now - age_s, now - 5.0] },
                        "current": job,
                        "said": [],
                        "started": {},
                        "red_at": now - 30.0
                    }
                })
                .to_string(),
            )
            .unwrap();
            fs::rename(&tmp, &p).unwrap();
        };
        let run_bash = |session: &str, id: &str, cmd: &str| {
            let body = serde_json::to_vec(&json!({
                "session_id": session,
                "tool_name": "Bash",
                "tool_use_id": id,
                "tool_input": {"command": cmd}
            }))
            .unwrap();
            let call = Call::decode(Event::PreToolUse, &body).unwrap();
            let eval = host.evaluate_call(&call, id, SelectionMode::Full).unwrap();
            host.apply_after(&eval.call_id, &eval.after, &|_| false).unwrap();
            eval
        };

        // 0) Sanity: a genuinely RUNNING job in fabd fires the angle-wait note (proves the hosted rule ran).
        seed_wait("sess-live", "job_live00000000000000000002", 18.0 * 60.0);
        let live_eval = run_bash("sess-live", "l2", "sleep 30");
        assert!(
            live_eval.judgment.notes.iter().any(|n| n.contains("[fleet angles]") && n.contains("job_live00000000000000000002")),
            "RUNNING job in fabd must still fire angle-wait note: {:?}",
            live_eval.judgment.notes
        );

        // 1) Local `fab kill` must clear the tracked job in angle_wait.ts even if fabd still says RUNNING,
        // and a chained wait tracks the new job rather than the killed one.
        seed_wait("sess-kill", "job_c96bf44a7fd65cdaee110ea5", 18.0 * 60.0);
        let _ = run_bash("sess-kill", "k2", "fab kill node-a job_c96bf44a7fd65cdaee110ea5");
        let after_kill = run_bash("sess-kill", "k3", "sleep 30");
        assert!(
            after_kill.judgment.notes.is_empty(),
            "killed job must not fire angle-wait note: {:?}",
            after_kill.judgment.notes
        );
        seed_wait("sess-chain", "job_c96bf44a7fd65cdaee110ea5", 18.0 * 60.0);
        let chain_eval = run_bash(
            "sess-chain",
            "c2",
            "fab kill node-a job_c96bf44a7fd65cdaee110ea5 && fab job wait job_5a1e11415f085db3becda7d2",
        );
        assert!(
            chain_eval.judgment.notes.is_empty(),
            "chained kill+wait must not fire for the killed job: {:?}",
            chain_eval.judgment.notes
        );
        let chain_state: Value = serde_json::from_str(
            &fs::read_to_string(state_root.join("session-state/angle-wait/sess-chain.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            chain_state.pointer("/state/current").and_then(Value::as_str),
            Some("job_5a1e11415f085db3becda7d2")
        );
        assert!(chain_state.pointer("/state/jobs/job_c96bf44a7fd65cdaee110ea5").is_none());

        // 2) A job cancelled/finished in fabd (without local `fab kill`) must be read before speaking,
        // suppressed, and cleared from session state.
        seed_wait("sess-dead", "job_dead00000000000000000001", 18.0 * 60.0);
        let dead_eval = run_bash("sess-dead", "d2", "sleep 30");
        assert!(
            dead_eval.judgment.notes.is_empty(),
            "CANCELLED job in fabd must not fire angle-wait note: {:?}",
            dead_eval.judgment.notes
        );
        let dead_state: Value = serde_json::from_str(
            &fs::read_to_string(state_root.join("session-state/angle-wait/sess-dead.json")).unwrap(),
        )
        .unwrap();
        assert!(dead_state.pointer("/state/current").is_some_and(Value::is_null));
        assert!(dead_state.pointer("/state/jobs/job_dead00000000000000000001").is_none());

        for _ in 0..8 {
            if std::os::unix::net::UnixStream::connect(&sock_path).is_err() {
                break;
            }
        }
        let _ = server.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn angle_wait_requires_red_job_or_failed_cure_in_hour_14939() {
        let dir = scratch_dir("angle-wait-red-gate-14939");
        let rules_dir = dir.join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::copy(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../rules/angle_wait.ts"), rules_dir.join("angle_wait.ts")).unwrap();

        let mut cfg = crate::rulewall::chain(&dir);
        let state_root = cfg.state_root.clone();
        cfg.rules_dir = Some(rules_dir);
        cfg.rungs = vec!["angle-wait".to_owned()];
        cfg.descriptors.clear();
        cfg.settings = BTreeMap::from([
            ("angles.wait_s".to_owned(), json!(60)),
            ("angles.window_s".to_owned(), json!(3600)),
            ("angles.min_used".to_owned(), json!(2)),
            ("angles.families".to_owned(), json!(["claude=claude", "gemini=gemini"])),
        ]);
        let host = ProductionRuleHost::open(cfg).expect("host");
        let now = fleetd_infra::time::now_epoch();
        let seed = |sess: &str, job: &str, red_at: Option<f64>| {
            let p = state_root.join("session-state/angle-wait").join(format!("{sess}.json"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let mut st = json!({"seen": {}, "asked": {}, "jobs": { job: [now - 1080.0, now - 5.0] }, "current": job, "said": [], "started": {}});
            if let Some(at) = red_at { st["red_at"] = json!(at); }
            fs::write(&p, json!({"version": 1, "state": st}).to_string()).unwrap();
        };
        let run = |ev: Event, sess: &str, id: &str, cmd: &str, resp: Value| {
            let mut pl = json!({"session_id": sess, "tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": cmd}});
            if !resp.is_null() { pl["tool_response"] = resp; }
            let call = Call::decode(ev, &serde_json::to_vec(&pl).unwrap()).unwrap();
            let out = host.evaluate_call(&call, id, SelectionMode::Full).unwrap();
            host.apply_after(&out.call_id, &out.after, &|_| false).unwrap();
            out.judgment.notes
        };

        // 1) Clean running job & stale (>1h) red stay silent.
        seed("s-clean", "job_111111111111111111111111", None);
        assert!(run(Event::PreToolUse, "s-clean", "c1", "sleep 30", Value::Null).is_empty());
        seed("s-old", "job_222222222222222222222222", Some(now - 7200.0));
        assert!(run(Event::PreToolUse, "s-old", "o1", "sleep 30", Value::Null).is_empty());

        // 2) PostToolUseFailure and RED fab job (state=FAILED) arm angles for this hour.
        seed("s-fail", "job_333333333333333333333333", None);
        let _ = run(Event::PostToolUseFailure, "s-fail", "f1", "cargo test", json!({"exit_code": 1}));
        assert!(run(Event::PreToolUse, "s-fail", "f2", "sleep 30", Value::Null).iter().any(|n| n.contains("[fleet angles]") && n.contains("job_333333333333333333333333")));

        seed("s-fab", "job_444444444444444444444444", None);
        let _ = run(Event::PostToolUse, "s-fab", "r1", "fab job status job_999999999999999999999999", json!({"stdout": "job_999999999999999999999999 state=FAILED exit_code=101\n"}));
        assert!(run(Event::PreToolUse, "s-fab", "r2", "sleep 30", Value::Null).iter().any(|n| n.contains("[fleet angles]") && n.contains("job_444444444444444444444444")));

        // 3) Read-only `git grep FAILED` does not arm angles.
        seed("s-grep", "job_555555555555555555555555", None);
        let _ = run(Event::PostToolUse, "s-grep", "g1", "git grep -n FAILED src/", json!({"stdout": "src/lib.rs:10: state=FAILED\n"}));
        assert!(run(Event::PreToolUse, "s-grep", "g2", "sleep 30", Value::Null).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
