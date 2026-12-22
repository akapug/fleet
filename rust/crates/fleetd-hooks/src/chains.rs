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

use fleetd_infra::json;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::apart::{
    ApartEngine, ApartLimits, ApartStats, ApartTracker, DEFAULT_POOL_SIZE, POOL_SIZE_KEY,
};
use crate::door_store::{DoorStoreConfig, DoorStoreWarmService};
use crate::duty::POLICY_WORKERS_KEY;
use fleetd_store::settings_ops::{ResolvedSetting, SettingLayer};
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
    budget_marker, compose_turn_budget, render_subagent_start, BudgetLane, InjectConfig,
    RankedItem, SubagentStartRequest,
};
use crate::pinned::{
    pinned_admission, render_pinned, typed_id, PinnedEntry, PlanKind,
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
fn rulehost_pool_size_from(resolved: &BTreeMap<String, ResolvedSetting>) -> usize {
    let supplied = |key: &str| {
        resolved
            .get(key)
            .filter(|r| r.layer != SettingLayer::Default)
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
        // Pre-warm door-index scopes synchronously before returning (and before the front binds its
        // listening socket) so the very first door call answers from the warm cache.
        let door_index = config
            .state_root
            .join(".state")
            .join("rulehost")
            .join("door-index");
        door_store.warm_root(&door_index);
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
        // Pre-warm door-index scopes synchronously before returning (and before the front binds its
        // listening socket) so the very first door call answers from the warm cache.
        let door_index = config
            .state_root
            .join(".state")
            .join("rulehost")
            .join("door-index");
        door_store.warm_root(&door_index);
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

    /// `(once_per_context, inject.pinned_redeliver_every_turns)` for `seat` under the live settings
    /// (`inject.pinned_once_per_context`, `inject.pinned_once_per_context_seats`, `inject.pinned_redeliver_every_turns`),
    /// so `fleet settings set` flips any of them without a restart: the prompt chain and the agy wake both ask
    /// here before holding back a pinned lane already heard.
    pub(crate) fn pinned_delivery_policy_for_seat(&self, seat: Option<&str>) -> (bool, usize) {
        let live = self.live_settings.current();
        let cfg = self.config.inject_config.clone().with_settings(&|key| live.get(key).cloned());
        (cfg.pinned_once_for_seat(seat), cfg.pinned_redeliver_every_turns)
    }

    pub fn executor(&self) -> &EffectExecutor {
        &self.executor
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
        // The seat the caller's key proves (crate::Bound, set once by the duty), by name.
        let proved = call.bound().map(|b| b.seat.as_str());
        let scalars = Scalars::of_call(call);
        let normalized_tool = normalized_tool_for(event, call.payload());

        if event == Event::PreToolUse {
            let max_chars = self.config.effective_max_command_chars();
            let gate = check_max_command_chars(&scalars, max_chars).map(|r| ("max-command-chars", r)).or_else(|| {
                crate::holds::nested(&self.config.settings, call.payload()).map(|r| ("nested-spawn", r))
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
                }));
            }
            let (reservation, refusal) = self.reserve_spawn_lane(call, proved);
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
                }));
            }
            lane_reservation = reservation;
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
                }));
            }
            fence_note = note;
        }

        // 2. Run the hosted batch ONCE through `BoundHostedHost::run_for_settlement`.
        // 2. With the chat-delivery deferral the chat duty's boundary pass answers as it arrives: its beat, the entry it
        //    publishes and its cursor moves are After effects, settled with the answer and never for a call left unanswered.
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let payload = call.payload();
        let text = |key: &str| payload.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let seam = self.config.chat.as_ref().filter(|_| matches!(event, Event::PostToolUse | Event::PostToolUseFailure));
        let seat = seam.and_then(|seam| {
            crate::facts::seat::seat_of(scalars.seat.as_deref(), environ, text("session_id"), &self.config.state_root, seam.0.chat_dir(), &self.config.global_dir, self.config.front_state_root())
        });
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let rest = seat.as_deref().map_or(Ok(None), |s| crate::facts::seat::rest_sig(&self.config.global_dir, s));
        let held = if rest.as_ref().ok().and_then(|o| o.as_ref()).is_some() {
            seat.as_deref().is_some_and(|s| crate::facts::seat::rest_held(&self.config.global_dir, s, now))
        } else {
            false
        };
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
            payload: Some(payload),
        };
        // The host calls this for every answer, even one it then rejects. Capture the first explicit stop
        // before any Stop-specific downgrade; a batch failure or a late commit is not itself a worker stop.
        let mut late = None;
        let mut native = |row: &mut crate::host::RuleAnswer| {
            if let Some(seam) = seam {
                crate::chatdelivery::answer(seam, &boundary, row);
            }
            if let RuleVerdict::CannotDecide { fault: Fault::Wall, why } = &row.verdict {
                if why.starts_with(crate::apart::LATE) {
                    late.get_or_insert_with(|| Late { stopped: Some(format!("{}: {why}", row.id)) });
                }
            }
            // Stop never fails unavailable or blocks waiting on state-claim's wall budget (gap-state-claim-check.json):
            // surface the same honest unchecked note as a spent read budget.
            if event == Event::Stop && row.id == STATE_CLAIM && matches!(row.verdict, RuleVerdict::CannotDecide { fault: Fault::Wall, .. }) {
                row.verdict = RuleVerdict::Note { text: "[fleet state-claim] could not check every claim: not read in time.".into() };
                row.effects.clear();
            }
        };
        let timed = deadline.map(|d| call.clone().with_deadline(Some(d)));
        let timed_call = timed.as_ref().unwrap_or(call);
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
            unsaid_on_background(call, &mut answers);
        }

        // 2.5. Check deadline BEFORE committing any `Phase::Claim` effects.
        if deadline.is_some_and(|d| self.deadline_now() >= d) {
            return Ok(Err(late.unwrap_or_else(|| Late::before_commit(&answers))));
        }

        // 3. Validate the effects; commit the claims before publishing the judgment and stage the after-work with it.
        let (effects_committed, mut after) = if !answers.is_empty() {
            self.commit_effects(call_id, event, &answers)?
        } else {
            (0, Vec::new())
        };

        // What the fact readers staged for after the answer (a carried power-compact fold's consumption) rides with it.
        after.extend(call.take_staged());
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
            pa: self.config.effective_pa_hints(),
        };
        let (mut judgment, composer_rewrite) = compose_answers(call, &answers, &compose_opts)?;
        let tool_name = call.payload().get("tool_name").and_then(Value::as_str);
        let deferred = crate::deferral::deferrals(&answers, event, tool_name, &compose_opts.deferral);
        let mut friction = crate::settle::friction::Tally::of(
            &answers,
            normalized_tool,
            &compose_opts.capacity_rungs,
            &compose_opts.bypass_prefix,
        );
        // The composer's own rewrite (a heavy `git grep` run as the configured assistant grep, crate::pa_hint) is one more counted row.
        friction.rewrites.extend(composer_rewrite.map(str::to_owned));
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
        match event {
            Event::UserPromptSubmit => {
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
                    let bound_mismatch = call
                        .bound()
                        .and_then(|b| b.session.as_deref())
                        .is_some_and(|s| Some(s) != agy_conv);
                    let agy_sidechain = ["agent_id", "agentId", "isSidechain"]
                        .iter()
                        .any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy));
                    if agy_conv.is_some()
                        && !bound_mismatch
                        && !agy_sidechain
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
                let agy_carry_remaining = agy_carry.as_ref().and_then(|(c, inline_max)| {
                    (*inline_max > 0).then(|| inline_max.saturating_sub(c.len().saturating_add(2)))
                });
                // The lanes' sample rides the answer to its settlement, which writes the prompt's ledgers.
                let rendered = self.enrich_user_prompt_submit(call, &mut judgment, agy_carry_remaining)?;
                self.mood_ask_short(&mut judgment, rendered.seat.as_deref());
                if bg_held {
                    const BG_DEFAULT: usize = 480;
                    let budget = match self.config.setting_usize("inject.bg_result_budget", BG_DEFAULT) {
                        0 => BG_DEFAULT,
                        n => n,
                    };
                    let chat_dir = self.call_chat_dir(call.peer_environ().unwrap_or(&self.config.environ));
                    if let Some(notice) = crate::prompt_lanes::posture_lane(&self.config.global_dir, Some(&chat_dir), budget) {
                        judgment.notes.insert(0, notice);
                    }
                    crate::prompt_lanes::keep_directives_within(&mut judgment.notes, budget, "inject.bg_result_budget");
                }
                if let Some(past) = rendered.posture_over_budget {
                    after.extend(crate::hooktext::over_budget_effect(
                        "away",
                        past,
                        crate::hooktext::POSTURE_LINE_KEY,
                    ));
                }
                after.extend(rendered.effect());
                // `end_of_turn.hints`: the Stop's one line rides this prompt as a note, spent by its settlement.
                if matches!(judgment.verdict, Verdict::Allow { .. }) {
                    if let Some((carry, _)) = agy_carry {
                        judgment.notes.insert(0, carry);
                    }
                    crate::settle::endturn::deliver(
                        &self.config.global_dir,
                        &self.config.settings,
                        call.payload(),
                        &mut judgment.notes,
                        &mut after,
                    );
                }
            }
            Event::SubagentStart => {
                self.enrich_subagent_start(call, &mut judgment)?;
            }
            Event::PreCompact | Event::PostCompact => {
                let environ = call.peer_environ().unwrap_or(&self.config.environ);
                let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
                if let crate::powercompact::CallerSeat::Seat(seat) =
                    crate::powercompact::caller_seat(call.bound(), session, || self.compact_seat(call, environ))
                {
                    let (hint, mut capture) = crate::powercompact::precompact_in(
                        Some(self.config.front_state_root()),
                        &self.config.global_dir,
                        &self.config.settings,
                        environ,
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
                                let rules = self.lane.rules_restore(call.payload()).unwrap_or_default();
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
                    let sidechain = call.payload().get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.trim().is_empty());
                    if let (Event::PostCompact, Some(seat), Some(root), false) =
                        (event, seat.clone(), self.config.fallback_root.get().cloned(), sidechain)
                    {
                        if fleetd_seats::duty::model::has_boundary_work(&self.config.global_dir, &root, &seat) {
                            let (global, chat) = (self.config.global_dir.clone(), self.call_chat_dir(environ));
                            let _ = std::thread::Builder::new().name("seat-model-boundary".into()).spawn(move || {
                                let _ = fleetd_seats::duty::model::apply_pending_at(&global, &root, Some(chat), &seat);
                            });
                        }
                    }
                }
                if event == Event::PreCompact {
                    after.extend(crate::sessionstart::precompact_boundary_effect(
                        call,
                        &self.config.environ,
                        &self.config.settings,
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
                if event == Event::PreToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) && !judgment.notes.is_empty() {
                    let acts: Vec<String> = self.config.settings.get(SEND_ACTS).and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
                    if let Some(line) = scalars.command.as_deref().and_then(|c| send_line(&acts, c)) {
                        judgment.notes.push(line);
                    }
                }
                if event == Event::PostToolUse || matches!(judgment.verdict, Verdict::Allow { .. }) {
                    crate::chatdelivery::mark_delegate(&self.call_chat_dir(environ), &self.config.global_dir, payload, environ);
                }
                // `edit_check.*`: an edit tool's call records (session, path) for the off-clock checker. The
                // observation is here, not in settlement, because the check must run under the caller's
                // environment — which only the chain holds.
                if event == Event::PostToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) {
                    crate::editcheck::observe(&self.config.global_dir, self.config.front_state_root(), &self.live_settings(), environ, call.payload());
                }
            }
            Event::Stop => {
                if matches!(judgment.verdict, Verdict::Allow { .. }) {
                    let seat = self.call_seat(call);
                    let now = UtcTimestamp::now().map_or(0, |t| t.unix_parts().0);
                    let settings = self.live_settings();
                    if let Some(reason) = crate::away_ending::stop_ending(
                        &self.config.global_dir,
                        &settings,
                        environ,
                        call.payload(),
                        seat.as_deref(),
                        now,
                    ) {
                        judgment.verdict = Verdict::Refuse { reason };
                    }
                }
            }
            Event::SessionStart
            | Event::PostToolUseFailure
            | Event::SessionEnd
            | Event::StopFailure => {}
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
            if event == Event::PreToolUse {
                if let Some(note) = self.grep_hint(call, &compose_opts.pa, composer_rewrite.is_some()) {
                    judgment.notes.push(note);
                }
            }
            if matches!(event, Event::PostToolUse | Event::PostToolUseFailure) {
                if let Some((note, hold)) = crate::pa_hint::test_failure::note(
                    &self.config, &compose_opts.pa.assistant, call.payload(), event == Event::PostToolUseFailure, &self.pending_hints,
                ) {
                    hint = Some(hold);
                    judgment.notes.push(note);
                }
            }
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

    /// The seat's cap as `subagent_cap.ts` reads it (`subagent_cap.limit`): `None` when it does not read (the rule
    /// defers), or when it reads 0 (a walled pool: the rule refuses with its own words, so this guard takes no lane
    /// ahead of it).
    fn spawn_reserve_limit(&self, call: &Call, seat: Option<&str>) -> Option<i64> {
        let seat = seat.filter(|s| !s.is_empty())?;
        // The takes live under the front's bound state root, the one this guard's census counts from (census_live).
        let reserve_root = self.config.fallback_root.get().cloned();
        let mut host = self.fact_host(call, reserve_root.as_deref());
        let mut ask = |fact: &str| host.read(fact, &Value::String(seat.to_owned())).ok();
        let limit = ask("subagent_cap.limit")?;
        if limit.get("not_moved").is_some() {
            return None;
        }
        let cap = limit.get("limit").and_then(Value::as_i64)?;
        if ask("subagent_cap.qualification").is_some_and(|qual| qual.get("cap").and_then(Value::as_i64) == Some(0)) {
            return None;
        }
        Some(cap)
    }

    /// The fact host of this call, as the hosted rules read it: every live reader and every fact another duty serves.
    fn fact_host(&self, call: &Call, reserve_root: Option<&Path>) -> crate::facts::CallFactHost {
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
        let ctx = match reserve_root {
            Some(root) => ctx.with_reserve_root(root),
            None => ctx,
        };
        let ctx = Arc::new(ctx);
        let mut host = crate::facts::CallFactHost::with_live_readers(ctx);
        let payload = Value::Object(call.payload().clone());
        for (name, read) in &self.config.external_facts {
            let (read, payload) = (Arc::clone(read), payload.clone());
            host.register_reader(name.as_str(), Box::new(move |args: &Value| read(args, &payload)));
        }
        host
    }

    /// One lane of a spawn, taken before the hosted batch: `(the release owed, the refusal)`.
    ///
    /// The take is exclusive under the record's one lock (`spawnreserve::reserve`), so N launches started at once
    /// take N different lanes and the last one past the cap is refused here. `live` is the disk count ONLY: the takes
    /// are what this guard adds to it, and the census a rule reads counts them too (`census::Knobs::reserving`), so
    /// both instruments judge the same number.
    fn reserve_spawn_lane(&self, call: &Call, seat: Option<&str>) -> (Option<ValidatedEffect>, Option<String>) {
        let payload = call.payload();
        let Some(tool) = payload.get("tool_name").and_then(Value::as_str) else { return (None, None) };
        if !SPAWN_TOOLS.contains(&tool) {
            return (None, None);
        }
        let (on, ttl) = crate::spawnreserve::knobs(&self.config.settings);
        if !on {
            return (None, None);
        }
        let Some(cap) = self.spawn_reserve_limit(call, seat) else { return (None, None) };
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        // The census is sampled INSIDE the record's lock (the closure below), so the count the decision uses is the
        // one at the decision: a count sampled before the lock can go stale while another launch's record appears.
        let mut sampled: Option<Option<i64>> = None;
        let census = || {
            *sampled.get_or_insert_with(|| self.census_live(call, cap))
        };
        let outcome = crate::spawnreserve::reserve(&self.config.state_root, cap, census, payload, seat, ttl, now);
        let live = sampled.flatten().unwrap_or(0).max(0);
        match outcome {
            Ok(Some(take)) => {
                let mut args = Map::new();
                args.insert("id".to_string(), Value::String(take.id));
                let effect = ValidatedEffect { op: "spawn_reservation".to_string(), args };
                (Some(effect), None)
            }
            // A census that did not read is the rule's own unread case: it admits with a note, never a refusal here.
            Ok(None) if sampled.flatten().is_none() => (None, None),
            Ok(None) => {
                let reason = if live >= cap {
                    format!(
                        "subagent cap (spawn): seat {} has {live} live subagent(s) (subagents on disk and launch reservations), cap {cap}: this spawn would make {}, over the cap [source: subagent_cap.limit]. Drain existing children through land; kill none.",
                        seat.unwrap_or("?"),
                        live.saturating_add(1),
                    )
                } else {
                    format!(
                        "subagent cap (spawn): seat {} cannot reserve this launch ({live} live on disk): its tool id is already reserved or in-flight launches fill cap {cap} [source: subagent_cap.limit]. Drain existing children through land; kill none.",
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
    /// the planner's separate free-slots memo uses `Knobs::reserving` to include them itself.
    fn census_live(&self, call: &Call, cap: i64) -> Option<i64> {
        self.fact_host(call, None).read("subagents.live", &json!({"enough": cap})).ok()
            .and_then(|v| v.get("live").and_then(Value::as_i64))
            .filter(|n| *n >= 0)
    }

    fn commit_effects(
        &self,
        call_id: &str,
        event: Event,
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
        let answer_marker = json!({
            "event": event.as_str(),
            "call_id": call_id,
        });
        self.executor
            .commit(call_id, &answer_marker, &claims)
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
            .unwrap_or_else(|| self.config.global_dir.join("chat"));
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

    fn repeat_detector_line(&self, call: &Call, prompt: &str, seat: Option<&str>) -> Option<String> {
        let settings = self.live_settings();
        let knob = |key: &str| -> Option<&Value> {
            settings.get(key).or_else(|| crate::facts::catalog_default(key))
        };
        // The kill switch: off is quiet, and nothing below runs (not even the owner gate's transcript read).
        let enabled = knob("repeat.enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| crate::facts::truthy(crate::facts::catalog_default("repeat.enabled").unwrap_or(&Value::Bool(true))));
        if !enabled {
            return None;
        }
        use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
        if hook_prompt(call.payload(), prompt, &self.config.global_dir, &settings) != HookPrompt::Owner {
            return None;
        }
        // The task ledger the duty 8 resident owns (`HooksDuty::with_friction_tasks`); unbound: quiet.
        let tasks = self.config.tasks.get()?;
        tasks.repeat_line(prompt, seat.unwrap_or("owner"), None, &|key| knob(key).cloned())
    }

    fn mood_ask_short(&self, judgment: &mut Judgment, seat: Option<&str>) {
        let Some(seat) = seat else { return };
        let Some(list) = self.config.settings.get("mood.ask_short_seats").and_then(Value::as_array) else { return };
        let name = seat.to_lowercase();
        let on = list.iter().filter_map(Value::as_str).any(|w| !w.is_empty() && name.contains(&w.to_lowercase()));
        if !on {
            return;
        }
        for note in judgment.notes.iter_mut() {
            let Some(rest) = note.strip_prefix("MOOD: last check-in: ") else { continue };
            // Keep the `said` clause (through its first ". "), replace the long tail with the short form.
            let said = rest.split_once(". ").map(|(head, _)| head).unwrap_or(rest);
            *note = format!("MOOD: last check-in: {said}. `fleet seat mood set <word> --rating 1-5` — try happy, ok or stuck.");
        }
    }

    fn enrich_user_prompt_submit(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        agy_carry_remaining: Option<usize>,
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

        let inject_enabled = self
            .config
            .settings
            .get("inject.enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !self.prompt_enrichment_allowed(call, prompt, inject_enabled) {
            if !self.is_stamped_machine(call) {
                let posture_budget = self.config.setting_usize("inject.posture_budget", 200);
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
                    posture_budget,
                );
                rendered.posture_ending = ending.memo;
                rendered.posture_over_budget = ending.over_budget;
                if let Some(lane) = ending.block {
                    rendered.posture = lane.len();
                    judgment.notes.push(lane);
                }
            }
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
        let lean = crate::inject_format::lean_keeps(&self.config.settings, environ, home);
        let keep = |kind: &str| lean.as_ref().is_none_or(|k| k.contains(kind));
        let prompt_budget_raw = crate::inject_format::prompt_budget(&self.config.settings);
        let prompt_budget = if prompt_budget_raw > 0
            && !(pinned_cfg.pinned_budget > crate::pinned::DEFAULT_PINNED_BUDGET && prompt_budget_raw == 2400)
        {
            prompt_budget_raw
        } else {
            0
        };

        let repeat_line = self.repeat_detector_line(call, prompt, rendered.seat.as_deref());

        let mut pinned_block: Option<(String, String)> = None;
        let mut pinned_delivered_ids: Vec<String> = Vec::new();
        let mut pinned_in_context = false;
        if keep("store") {
            if let Some(mut lane) = self.lane.build_pinned_lane(project.as_deref()) {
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
                        let (once_per_context, redeliver_every_turns) =
                            self.pinned_delivery_policy_for_seat(rendered.seat.as_deref());
                        let agy_checkpoint = call
                            .payload
                            .get("conversationId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .and_then(|_| crate::adapters::agy_transcript_checkpoint(&call.payload));
                        let already_heard = once_per_context
                            && session
                                .filter(|s| !s.is_empty())
                                .is_some_and(|sid| {
                                    match crate::settle::prompt::heard_pinned(&seen_dir, sid) {
                                        Ok(Some(ref prior)) if prior.checkpoint_crossed(agy_checkpoint) => {
                                            let _removed_seen = crate::sessionstart::forget_seen_only(
                                                &self.config.global_dir,
                                                &self.config.settings,
                                                home,
                                                sid,
                                            );
                                            false
                                        }
                                        Ok(Some(ref prior)) => prior.is_fresh(&digest, redeliver_every_turns),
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
        let mut jit_candidate_lines: Vec<(String, String)> = Vec::new();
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
                        for item in &composed.kept {
                            rendered.fired.push(item.typed_id.clone());
                            if let Some(meta) = meta_by_id.remove(&item.id) {
                                rendered.jit_delivered.push(meta);
                            }
                        }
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
                        for item in composed.kept {
                            if let Some(line) = text_by_id.remove(&item.id) {
                                jit_candidate_lines.push((item.id, line.clone()));
                                jit_lines.push(line);
                            }
                        }
                        if let Some(marker) = budget_marker(&composed.cut, inject_cfg) {
                            jit_lines.push(marker);
                        }
                        jit_block = crate::prompt_lanes::join_within_budget(&jit_lines, jit_budget);
                    }
                }
            }
        }

        if inject_enabled {
            if let Some((ref p, _)) = pinned_block {
                if p.len() >= max_bytes {
                    pinned_block = None;
                } else if let Some(ref j) = jit_block {
                    if p.len() + 1 + j.len() + 1 > max_bytes {
                        pinned_block = None;
                        jit_block = None;
                    }
                }
            }
        }

        let aftlog_on = crate::aftlog::active(&self.live_settings());
        let mut whisper_block = session
            .filter(|s| aftlog_on && !s.is_empty())
            .and_then(|sid| crate::aftlog::pending(&self.config.global_dir, sid));

        // 3. Reflex, owner posture (plus ghost-tip pilot), and bones state pulse lanes (`gap-prompt-lanes-every-harness`).
        let arrival_kind = crate::prompt_lanes::classify_prompt_arrival(call.payload(), prompt);
        let (mut reflex_block, reflex_candidate_lines) = if keep("reflex") {
            match crate::prompt_lanes::reflex_lane_items_for_arrival(
                &self.config.global_dir,
                project.as_deref(),
                prompt,
                Some(arrival_kind),
                reflex_budget,
            ) {
                Some((block, items)) => (Some(block), items),
                None => (None, Vec::new()),
            }
        } else {
            (None, Vec::new())
        };
        let chat_dir = environ
            .get("FLEET_CHAT_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.config.chat.as_ref().map(|s| s.0.chat_dir().to_path_buf()));
        let posture_block = if keep("posture") {
            let notice_block = crate::prompt_lanes::posture_lane(
                &self.config.global_dir,
                chat_dir.as_deref(),
                posture_budget,
            );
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
                notice_block.as_ref().map_or(posture_budget, |p| posture_budget.saturating_sub(p.len() + 1)),
            );
            rendered.posture_ending = ending.memo;
            rendered.posture_over_budget = ending.over_budget;
            let mut parts: Vec<String> = Vec::new();
            if let Some(p) = notice_block { parts.push(p); }
            if let Some(e) = ending.block { parts.push(e); }
            if crate::ghosttip::enabled(&self.config.settings, rendered.seat.as_deref()) {
                let passive = resolved_arrival.unwrap_or_else(|| {
                    use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
                    match hook_prompt(call.payload(), prompt, &self.config.global_dir, &self.config.settings) {
                        HookPrompt::Owner => crate::prompt_lanes::Arrival::Present,
                        HookPrompt::Unwritten => crate::prompt_lanes::Arrival::Pending,
                        HookPrompt::Other => crate::prompt_lanes::Arrival::Passive,
                    }
                }) == crate::prompt_lanes::Arrival::Passive;
                let flag_dir = chat_dir.clone().unwrap_or_else(|| self.config.global_dir.join("chat"));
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
            || jit_block.is_some();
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
            let environ_owned = environ.clone();
            let seat_owned = rendered.seat.clone();
            let transcript_owned = call.payload().get("transcript_path").and_then(Value::as_str).map(str::to_string);
            let now_f64 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            let (answered, got) = crate::heldwall::state_step().run(session_str, state_wall, move || {
                let owed = match seat_owned.as_deref() {
                    Some(seat) => crate::facts::owed_by::count_for_state(
                        &global_owned,
                        &chat_owned,
                        &settings_owned,
                        &environ_owned,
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
                crate::prompt_lanes::state_lane_with_fill(
                    &global_owned,
                    state_budget,
                    lanes_active,
                    owed,
                    fill.as_deref(),
                )
            });
            let carried = crate::heldwall::state_step().take_carried(session_str).flatten();
            if answered { got.flatten() } else { carried }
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
                let used = lane(pinned_block.as_ref().map(|(p, _)| p.len()))
                    + lane(reflex_block.as_ref().map(String::len))
                    + lane(posture_block.as_ref().map(String::len))
                    + lane(state_block.as_ref().map(String::len))
                    + lane(jit_block.as_ref().map(String::len));
                if used + line.len() + 1 > max_bytes {
                    whisper_block = None;
                    rendered.withheld_budget.push(crate::aftlog::FIRED_ID.to_string());
                }
            }
        }

        // The repeat detector's one line rides first (`repeat.enabled`'s doc: "the first line of the inject's
        // 'you've been here before' block"), after every lane above has been bounded by budget.
        if let Some(line) = repeat_line {
            judgment.notes.push(line);
        }
        if let Some((lane, digest)) = pinned_block {
            rendered.pinned = lane.len();
            rendered.pinned_block = Some(digest);
            rendered.fired_pinned = pinned_delivered_ids;
            judgment.notes.push(lane);
        }
        // The first-turn message after a compaction (crate::powercompact::practices): the practices, and the rules restore
        // when the start's answer had no room for it, staged by SessionStart(compact) so they ride IN ADDITION to the
        // owner words that answer holds. Its own section, each part under its own budget and outside inject.max_bytes;
        // said once: settlement removes it when this answer has left with it.
        if inject_enabled {
            let staged = session
                .filter(|s| !s.is_empty())
                .and_then(|sid| self.config.fallback_root.get().and_then(|root| crate::powercompact::pending_first_turn(root, sid)));
            if let Some((digest, text)) = staged {
                rendered.first_turn = Some(digest);
                judgment.notes.push(text);
            }
        }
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
            judgment.notes.push(lane);
        }
        if let Some(lane) = posture_block {
            rendered.posture = lane.len();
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
            judgment.notes.push(lane);
        }
        if let Some(lane) = jit_block {
            let delivered_lines: BTreeSet<&str> = lane.lines().collect();
            let mut jit_scores = Vec::new();
            for (id, line) in &jit_candidate_lines {
                if delivered_lines.contains(line.as_str()) {
                    rendered.fired_jit.push(id.clone());
                    jit_scores.push((id.clone(), crate::fireobserve::note(line)));
                }
            }
            // Place JIT candidates ahead of reflex candidates, preserving delivery order.
            jit_scores.extend(rendered.score_candidates);
            rendered.score_candidates = jit_scores;
            rendered.jit = lane.len();
            judgment.notes.push(lane);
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

    fn is_stamped_machine(&self, call: &Call) -> bool {
        const MACHINE_STAMPS: [&str; 7] = [
            "agent_id",
            "agentId",
            "agent_type",
            "isSidechain",
            "isMeta",
            "isSynthetic",
            "isCompactSummary",
        ];
        MACHINE_STAMPS
            .iter()
            .any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy))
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

    fn enrich_subagent_start(
        &self,
        call: &Call,
        judgment: &mut Judgment,
    ) -> Result<(), EvaluationError> {
        let settings = self.live_settings.current();
        if !settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(());
        }
        let mut inject_cfg = self.config.inject_config.clone().with_settings(&|key| settings.get(key).cloned());
        inject_cfg.subagent_helper_lines = self.config.subagent_helper_lines.clone();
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
        }
        Ok(())
    }

    pub(crate) fn render_agy_wake_pinned(&self, cwd: Option<&str>) -> Result<Option<WakePinned>, String> {
        let project = cwd.and_then(|c| self.lane.project_for_cwd(c));
        let Some(lane) = self.lane.build_pinned_lane(project.as_deref()) else {
            return Ok(None);
        };
        let candidates = lane.always.len();
        let pinned_cfg = self.effective_pinned_config();
        let admitted = pinned_admission(&lane, &[], &pinned_cfg)
            .map_err(|e| format!("pinned admission: {e}"))?;
        let lines = render_pinned(&admitted, &pinned_cfg);
        if lines.is_empty() {
            return Ok(None);
        }
        Ok(Some((lines.join("\n"), admitted, candidates, project)))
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
        .map_err(|e| format!("load hosted rules: {e:?}"))?;
    Ok(Some((hosted, manifest, tracker)))
}

const SEND_ACTS: &str = "hooks.send_acts";

pub(crate) fn send_line(acts: &[String], command: &str) -> Option<String> {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`'))
        .filter(|w| !w.is_empty())
        .map(|w| w.rsplit('/').next().unwrap_or(w))
        .collect();
    let act = acts.iter().find(|act| {
        let want: Vec<&str> = act.split_whitespace().collect();
        !want.is_empty() && words.windows(want.len()).any(|w| w == want.as_slice())
    })?;
    Some(format!(
        "[fleet sent] the note above stopped nothing: this `{act}` row IS SENT as written (unless fleet's own answer to it refuses it). Do not send it again. If the note shows it wrong, send ONE new row that says what it corrects."
    ))
}

/// `mood_ask_mark`, refocus's and quote-check's `mark_scope_note`, beacon-stopped's `set_state` stay unwritten and the seat's next prompt that can carry the note says it.
fn unsaid_on_background(call: &Call, answers: &mut [RuleAnswer]) {
    let prompt = call.payload().get("prompt").and_then(Value::as_str).unwrap_or("");
    if !crate::settle::prompt::bg_result(prompt) || answers.iter().any(|a| a.effects.iter().any(|e| e.op == "consume_note")) {
        return;
    }
    for answer in answers.iter_mut().filter(|a| matches!(a.verdict, RuleVerdict::Note { .. })) {
        answer.effects.clear();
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
    const FILES: &str = include_str!("../../../../rules/files.txt");
    FILES.lines().filter_map(|f| f.trim().strip_suffix(".ts")).any(|stem| !stem.ends_with(".d") && stem.replace('_', "-") == id)
        && id != SPEAKER_LINE
        && !AFTER_THE_LIST.contains(&id)
        && !SETTLE_PACKS.iter().any(|(rule, ..)| *rule == id)
}

pub const JUDGE_RUNGS_KEY: &str = "judge.rungs";
const AFTER_THE_LIST: [&str; 8] = [WIDTH_NOTE, STATE_CLAIM, HUB_LOAD_GUARD, SPAWN_WIP, LEGACY_FENCE, IMAGE_READ, POST_GUARD, TEAMMATE_NOTE];
const TEAMMATE_NOTE: &str = "teammate-note";
const SPEAKER_LINE: &str = "speaker-line";
const WIDTH_NOTE: &str = "width-note";
const STATE_CLAIM: &str = "state-claim";
const HUB_LOAD_GUARD: &str = "hub-load-guard";
const SPAWN_WIP: &str = "spawn-wip";
/// Retired legacy release door fenced by hand (rules/legacy_fence.ts): native-only, so beside the list.
const LEGACY_FENCE: &str = "legacy-fence";
const IMAGE_READ: &str = "image-read";
const POST_GUARD: &str = "post-guard";
/// The spawn door's lane reservation rung (crate::spawnreserve): the guard's own name in a refusal's friction tally.
const SPAWN_GUARD: &str = "subagent-cap";
/// The tools that start a subagent, the cap's own subject (`rules/subagent_cap.ts`).
const SPAWN_TOOLS: [&str; 2] = ["Agent", "Task"];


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

/// Helper to load `PinnedEntry` rows from a JSON file if present (used by tests & config loaders).
pub fn load_pinned_entries_from_file(path: &Path) -> Result<Vec<PinnedEntry>, String> {
    let bytes = fleetd_infra::fs::read_regular(path)
        .map_err(|e| format!("read pinned file {}: {e}", path.display()))?;
    json::decode::<Vec<PinnedEntry>>(&bytes)
        .map_err(|e| format!("decode pinned file {}: {e}", path.display()))
}

/// Format the typed ID of a pinned entry using `slug_cap` (re-exported for convenience).
pub fn format_pinned_typed_id(entry: &PinnedEntry, slug_cap: usize) -> String {
    typed_id(entry, slug_cap)
}

impl ProductionRuleHost {
    /// The pinned rows held for the pinned lane, and the warm door-store cache.
    pub fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        let mut out = self.door_store.census();
        out.push(self.lane.census());
        out
    }
}

#[cfg(test)]
mod failopen_wave4_tests {
    use super::*;
    use std::os::unix::fs::symlink;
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
    fn load_pinned_entries_refuses_symlink() {
        let dir = scratch_dir("pinned-sym");
        let decoy = dir.join("decoy.json");
        fs::write(&decoy, serde_json::to_vec(&serde_json::json!([])).unwrap()).unwrap();
        let link = dir.join("pinned.json");
        symlink(&decoy, &link).unwrap();

        assert!(
            load_pinned_entries_from_file(&link).is_err(),
            "load_pinned_entries_from_file must refuse symlinked pinned file"
        );
        let _ = fs::remove_dir_all(&dir);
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

        let mut cfg = ChainConfig::for_global(&dir);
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
}
