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
use serde_json::{json, Value};

use crate::apart::{
    ApartEngine, ApartLimits, ApartStats, ApartTracker, DEFAULT_POOL_SIZE, POOL_SIZE_KEY,
};
use crate::door_store::{DoorStoreConfig, DoorStoreWarmService};
use crate::duty::POLICY_WORKERS_KEY;
use fleetd_store::settings_ops::{ResolvedSetting, SettingLayer};
use fleetd_store::store_model::StoreEntry;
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
    /// The store's state root: gen3's `_global`, holding `premises/`, `heuristics/`, `registry.json` and
    /// `<fleet home>/<project>/` beside it. Read only through fleetd-store's scoped snapshot (one corpus, one fence).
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
}

/// The rulehost lane pool's size, from the resolved settings layers. gen5's own [`POOL_SIZE_KEY`] sizes it when a
/// layer above the catalog's default supplies it (native precedence); otherwise gen3's [`crate::duty::POLICY_WORKERS_KEY`]
/// sizes it when a layer above the catalog default supplies it — gen3 sized its hook pool with exactly that key
/// (policy.py:175), and a legacy override that never reached the pool would leave the stock [`DEFAULT_POOL_SIZE`]
/// lanes running while the duty shed past a smaller workers bound (codex HOLD a0276e22 on 2a443e33ad). Otherwise the
/// stock pool.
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
    /// Build a default configuration rooted at `global_dir` (state root = `global_dir/.state/hooks`).
    pub fn for_global(global_dir: impl Into<PathBuf>) -> Self {
        let global_dir = global_dir.into();
        let state_root = global_dir.join(".state").join("hooks");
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
            subagent_spawn_steers: Vec::new(),
            chat: None,
            session_start: None,
            external_facts: Vec::new(),
            afterfx_sync_hook: None,
            fixture_clock: None,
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

        // NO RULES LOADED IS UNKNOWN, NEVER AN EMPTY CHAIN (DECISIONS 3:11am PT; docs/duty6-hooks.md "Empty responses
        // ... never supply that coverage"). A front with no rules directory, or one holding no rule, has no
        // configured chain to judge by: the selection is Absent and every call answers hook_unavailable (counted
        // unread by the kept client), never a whole-hook Allow.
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
    /// Nothing else in the journal runs: an after-effect is applied only for an answer this process saw leave, so a
    /// row an older binary staged for an answer that may never have left is never replayed (codex 12-04 00:55Z).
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
        // The seat the caller's key proves (crate::Bound, set once by the duty), by name.
        let proved = call.bound().map(|b| b.seat.as_str());
        let scalars = Scalars::of_call(call);
        let normalized_tool = normalized_tool_for(event, call.payload());

        // 1. PreToolUse gates that run before the hosted batch: the shell length gate (`judge.max_command_chars`), then
        //    the nested-spawn refusal the always-hold document publishes for a dead front (crate::holds, gen3
        //    pretool.body's `nested` ahead of `judge.body`), then a vendor's write whose arguments did not read
        //    (crate::adapters).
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
                    }],
                    friction: crate::settle::friction::Tally {
                        seat: self.friction_seat(call),
                        ..crate::settle::friction::Tally::refused(rung, &self.config.effective_bypass_prefix())
                    },
                    deferred: Vec::new(),
                }));
            }
        }

        // 1.5. A resting seat's own scheduled prompt is refused before the hosted batch and before any model call (gen3
        //      fleetd/hooks/prompt_hold.py, db4ca11da303): positive proof only, the harness's fire record for this text.
        if event == Event::UserPromptSubmit {
            let environ = call.peer_environ().unwrap_or(&self.config.environ);
            let payload = call.payload();
            let session = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
            let chat_dir = self.config.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()).unwrap_or_default();
            let seat = crate::facts::seat::seat_of(scalars.seat.as_deref(), environ, session, &self.config.state_root, &chat_dir, &self.config.global_dir);
            let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            if let Some(reason) = crate::prompt_hold::refusal(&self.config.global_dir, seat.as_deref(), payload, now) {
                return Ok(Ok(EvaluatedCall {
                    judgment: Judgment { verdict: Verdict::Refuse { reason }, notes: Vec::new() },
                    call_id: call_id.to_string(),
                    effects_committed: 0,
                    after: Vec::new(),
                    rung_timings: vec![RungTiming { id: "prompt-hold".to_string(), wall_ms: 0.0 }],
                    friction: crate::settle::friction::Tally {
                        seat: self.friction_seat(call),
                        ..crate::settle::friction::Tally::refused("prompt-hold", &self.config.effective_bypass_prefix())
                    },
                    deferred: Vec::new(),
                }));
            }
        }

        // 1.6. UserPromptSubmit refused-join identity fence (gen3 inject/_cli.py `_identity_fence` / policy.rs:1109).
        let mut fence_note: Option<String> = None;
        if event == Event::UserPromptSubmit {
            let (note, block) = self.check_identity_fence(call);
            if let Some(reason) = block {
                return Ok(Ok(EvaluatedCall {
                    judgment: Judgment { verdict: Verdict::Refuse { reason }, notes: Vec::new() },
                    call_id: call_id.to_string(),
                    effects_committed: 0,
                    after: Vec::new(),
                    rung_timings: vec![RungTiming { id: "identity-fence".to_string(), wall_ms: 0.0 }],
                    friction: crate::settle::friction::Tally {
                        seat: self.friction_seat(call),
                        ..crate::settle::friction::Tally::refused("identity-fence", &self.config.effective_bypass_prefix())
                    },
                    deferred: Vec::new(),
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
            crate::facts::seat::seat_of(scalars.seat.as_deref(), environ, text("session_id"), &self.config.state_root, seam.0.chat_dir(), &self.config.global_dir)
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
        // The call's one fact host, built on the chain's first run and read by its settle packs too (12-06: a Stop built
        // one for its chain and another for said-done).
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
                rung_timings.push(RungTiming { id: format!("(advisory-skip)/{}/{}", d.rule, d.cause), wall_ms: 0.0 });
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
        // 4.2. Reasoned Fable pass (gen3 6fb0688a6854): commit the friction row synchronously under lock before
        //      allowing the spawn, failing closed on write error or if a concurrent spawn took the last slot.
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            self.commit_fable_reasoned_pass(call, &mut judgment, &mut after, friction.seat.as_deref(), deadline);
        }
        // 4.3. Write any `hubcost_trap` wrapper script before returning `updatedInput.command` so the harness
        //      never races `bash <script> ...` against post-send settlement (gen3 policy.rs:2725-2736).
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
                // A background result gets no dynamic prose (gen3 whisper::is_bg_result), but a claimed interrupt note
                // (rest, freeze, escape: fleetd-seats notes.rs) is said exactly once: its consume_note already rides this
                // answer, so clearing its line would eat it unsaid (main 0d465c559f: a rest reads on the next prompt,
                // a harness task check-in included).
                if crate::settle::prompt::bg_result(prompt) {
                    if matches!(judgment.verdict, Verdict::Allow { .. }) && !after.iter().any(|e| e.op == "consume_note") {
                        judgment.notes.clear();
                    }
                } else if let Some(note) = fence_note {
                    judgment.notes.insert(0, note);
                }
                // The lanes' sample rides the answer to its settlement, which writes the prompt's ledgers.
                let rendered = self.enrich_user_prompt_submit(call, &mut judgment)?;
                after.extend(rendered.effect());
            }
            Event::SubagentStart => {
                self.enrich_subagent_start(call, &mut judgment)?;
            }
            Event::PreCompact | Event::PostCompact => {
                // gen3 compactend.run: the resume record and, for a power-compact seat, the summarizer's steering hint and
                // the manifest its settlement writes (crate::powercompact).
                // One proved binding for the capture and the fold alike: a caller whose key proves another session
                // captures nothing (crate::powercompact::caller_seat).
                let environ = call.peer_environ().unwrap_or(&self.config.environ);
                let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
                if let crate::powercompact::CallerSeat::Seat(seat) =
                    crate::powercompact::caller_seat(call.bound(), session, || self.compact_seat(call, environ))
                {
                    let (hint, mut capture) = crate::powercompact::precompact(
                        &self.config.global_dir,
                        &self.config.settings,
                        environ,
                        call.payload(),
                        seat.as_deref(),
                        event == Event::PostCompact,
                    );
                    // gen3 7f8a0dd6fa2a: a native precompact publishes its rules restore before it answers, so a
                    // start that gets no answer prints it at once rather than whatever the last publish left. The
                    // settle's publish stays as the queued writer, generation-ordered so an older one cannot land
                    // over this; a bound root that cannot take the file leaves the settle's retry, never the answer.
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
                                // gen3 f07eab246ed8: the project's rules restore is read BEFORE the pointer is
                                // written, so a start that gets no answer prints fresh rules, never a stale file.
                                // A lane this host cannot read takes gen3's no-front arm (gen5 has no Python front,
                                // crate::deferral): the pointer carries the recovery line alone. The restore and its
                                // generation ride the capture to the settle's queued publish, which writes the same
                                // file generation-ordered behind this one.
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
                    // gen3 compactend.py:210-221: a `fleet seat model` switch deferred to this boundary is applied now, when a
                    // shrink costs no unprecomputed compaction (fleetd_seats::duty::model::apply_pending). It runs off the
                    // answer path on its own thread: the switch waits for the seat's turn end and reads Claude Code's
                    // confirmation dialog, which the harness cannot draw while it waits on this hook. So its line is not
                    // printed into this answer as gen3's was; a switch that cannot be typed stays pending for the next one.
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
                    if let Some(seat) = crate::facts::seat::seat_of(proved, environ, text("session_id"), &self.config.state_root, &chat_dir, &self.config.global_dir) {
                        if let Ok(eff) = ValidatedEffect::from_value(&json!({"op": "saecho_sweep", "args": {"agent_id": agent, "chat_dir": chat_s, "session_id": payload.get("session_id").cloned().unwrap_or(Value::Null), "transcript_path": payload.get("transcript_path").and_then(Value::as_str), "agent_transcript_path": payload.get("agent_transcript_path").and_then(Value::as_str), "seat": seat}})) { after.push(eff); }
                    }
                }
            }
            Event::SessionStart
            | Event::PreToolUse
            | Event::Stop
            | Event::PostToolUse
            | Event::PostToolUseFailure
            | Event::SessionEnd
            | Event::StopFailure => {}
        }

        Ok(Ok(EvaluatedCall {
            judgment,
            call_id: call_id.to_string(),
            effects_committed,
            after,
            rung_timings,
            friction,
            deferred,
        }))
    }

    /// The call's settle packs ([`SETTLE_PACKS`]) run through the bound host with the call's own facts (the caller's
    /// environment names the seat, the payload its main-chain transcript). As gen3's `saiddone::stop_effects`: an
    /// abstaining pack hands on its declared effects; one that could not decide, answered otherwise or did not run leaves
    /// one breadcrumb (`swallow_log`) and nothing else, and the call is answered as if it had not run. The packs read the
    /// call's fact host `facts`, built from `facts_call` here only when the chain built none.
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
        crate::facts::seat::chat_name(environ)
            .or_else(|| call.bound().map(|b| b.seat.clone()).filter(|s| !s.is_empty()))
            .or_else(|| session.zip(chat_dir).and_then(|(sid, dir)| crate::facts::seat::roster_seat(&dir, sid)))
    }

    /// `friction._seat`: caller seat filtered to valid friction tokens.
    fn friction_seat(&self, call: &Call) -> Option<String> {
        self.call_seat(call).filter(|n| crate::settle::friction::token(n))
    }

    /// An unsigned caller's seat, as gen3 compactend reads it (`rungs._seat.of`): the chat roster's binding of its session,
    /// the environment's declaration, or its session record. A signed caller's is its proved binding, never this.
    fn compact_seat(&self, call: &Call, environ: &BTreeMap<String, String>) -> Option<String> {
        let session = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let chat_dir = crate::facts::call_chat_dir(
            environ,
            self.config.chat.as_ref().map(|seam| seam.0.chat_dir()),
            &self.config.settings,
            &self.config.global_dir,
        );
        crate::facts::seat::seat_of(None, environ, session, &self.config.global_dir.join(".state").join("hooks"), &chat_dir, &self.config.global_dir)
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
                    .map(|(id, wall_ms)| RungTiming { id, wall_ms })
                    .collect();
                Ok((answers, timings))
            }
            Err(EvaluationError::Selection(SelectionError::Unknown(
                UnknownSelection::NoMatchingRules,
            ))) => Ok((Vec::new(), Vec::new())),
            Err(err) => Err(err),
        }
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

    fn enrich_user_prompt_submit(
        &self,
        call: &Call,
        judgment: &mut Judgment,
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
            if !self.is_sub32b_or_stamped_machine(call) {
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
        let pinned_cfg = self.effective_pinned_config();
        let jit_budget = self.config.setting_usize("inject.jit_budget", 3200);
        let inject_cfg = &self.config.inject_config;

        // 1. Whole-or-nothing pinned lane delivery (including uncharged omitted-rules alarm).
        let mut pinned_block: Option<(String, String)> = None;
        if let Some(lane) = self.lane.build_pinned_lane(project.as_deref()) {
            let admitted = pinned_admission(&lane, &[], &pinned_cfg)
                .map_err(|e| EvaluationError::Failed(format!("pinned admission: {e}")))?;
            rendered.fired.extend(
                admitted
                    .plan
                    .iter()
                    .filter(|item| {
                        item.delivered && matches!(item.kind, PlanKind::Entry | PlanKind::GateEarned | PlanKind::Gate)
                    })
                    .filter_map(|item| item.typed_id.clone()),
            );
            let lines = render_pinned(&admitted, &pinned_cfg);
            if !lines.is_empty() {
                let text = lines.join("\n");
                let digest = fleetd_infra::crypto::sha256_hex(text.as_bytes())[..16].to_string();
                pinned_block = Some((text, digest));
            }
        }

        // 2. JIT lane: fleetd-store's scoped snapshot (one corpus, the ownership/scope fence, gen3's resolve_prompt
        //    ranking), then the per-turn budget + loud-drop marker. A row another project owns neither ranks nor lands.
        let mut jit_block: Option<String> = None;
        if !prompt.trim().is_empty() {
            if let (Some(store_dir), Some(now)) = (self.config.store_dir.as_deref(), UtcTimestamp::now()) {
                let hits = fleetd_store::store_jit::resolve_prompt_scored_at(
                    store_dir,
                    prompt,
                    project.as_deref(),
                    now.as_unix_f64(),
                    fleetd_store::store_jit::resolve_prompt_cap(store_dir),
                );
                if !hits.is_empty() {
                    let mut text_by_id: BTreeMap<String, String> = BTreeMap::new();
                    let jit_items: Vec<RankedItem> = hits
                        .iter()
                        .map(|(entry, _)| {
                            let text = entry_text(entry);
                            let bytes = text.len();
                            text_by_id.insert(entry.id.clone(), text);
                            RankedItem {
                                lane: BudgetLane::Jit,
                                id: entry.id.clone(),
                                typed_id: format!("{}:{}", entry.entry_type, entry.id),
                                bytes,
                            }
                        })
                        .collect();
                    let composed = compose_turn_budget(
                        &[],
                        &jit_items,
                        &BTreeSet::new(),
                        inject_cfg,
                    );
                    rendered.fired.extend(composed.kept.iter().map(|i| i.typed_id.clone()));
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
                    let mut jit_lines: Vec<String> = composed
                        .kept
                        .into_iter()
                        .filter_map(|i| text_by_id.remove(&i.id))
                        .collect();
                    if let Some(marker) = budget_marker(&composed.cut, inject_cfg) {
                        jit_lines.push(marker);
                    }
                    jit_block = crate::prompt_lanes::join_within_budget(&jit_lines, jit_budget);
                }
            }
        }

        // Shared inject.max_bytes cap over pinned + JIT (gen3 37f01cec984a / 09118b40d33c / c0b7983045b6):
        // protected pinned entries are never truncated, and withholding clears pinned_block so neither
        // seen-state nor ledger claims delivery.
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

        // 3. Reflex, owner posture, and bones state pulse lanes (`gap-prompt-lanes-every-harness`).
        let arrival_kind = crate::prompt_lanes::classify_prompt_arrival(call.payload(), prompt);
        let reflex_block = crate::prompt_lanes::reflex_lane_for_arrival(
            &self.config.global_dir,
            project.as_deref(),
            prompt,
            Some(arrival_kind),
            reflex_budget,
        );
        let chat_dir = call
            .peer_environ()
            .and_then(|e| e.get("FLEET_CHAT_DIR"))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.config.chat.as_ref().map(|s| s.0.chat_dir().to_path_buf()));
        let posture_block = crate::prompt_lanes::posture_lane(
            &self.config.global_dir,
            chat_dir.as_deref(),
            posture_budget,
        );
        // The posture line once per change: this prompt's own record says whether he wrote it, and the session's seen
        // file says what its context last heard; the memo rides the answer to the settlement that writes that file.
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
            // Both posture blocks share a budget, including the newline between them.
            posture_block.as_ref().map_or(posture_budget, |p| posture_budget.saturating_sub(p.len() + 1)),
        );
        rendered.posture_ending = ending.memo;
        let ending_block = ending.block;
        let posture_block = match (posture_block, ending_block) {
            (Some(p), Some(e)) => Some(format!("{p}\n{e}")),
            (p, e) => p.or(e),
        };
        let lanes_active = inject_enabled
            || pinned_block.is_some()
            || reflex_block.is_some()
            || posture_block.is_some()
            || jit_block.is_some();
        // What the prompting seat started or sent that waits on it counts into the state line's obligations (facts/owed_by.rs).
        let owed = match (rendered.seat.as_deref(), state_budget > 0) {
            (Some(seat), true) => {
                let environ = call.peer_environ().unwrap_or(&self.config.environ);
                let chat_dir = self.call_chat_dir(environ);
                let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                crate::facts::owed_by::count_for_state(&self.config.global_dir, &chat_dir, &self.config.settings, environ, seat, now)
            }
            _ => 0,
        };
        let state_block =
            crate::prompt_lanes::state_lane(&self.config.global_dir, state_budget, lanes_active, owed);

        if let Some((lane, digest)) = pinned_block {
            rendered.pinned = lane.len();
            rendered.pinned_block = Some(digest);
            judgment.notes.push(lane);
        }
        if let Some(lane) = reflex_block {
            rendered.reflex = lane.len();
            judgment.notes.push(lane);
        }
        if let Some(lane) = posture_block {
            rendered.posture = lane.len();
            judgment.notes.push(lane);
        }
        if let Some(lane) = state_block {
            rendered.state = lane.len();
            judgment.notes.push(lane);
        }
        if let Some(lane) = jit_block {
            rendered.jit = lane.len();
            judgment.notes.push(lane);
        }
        Ok(rendered)
    }

    /// Gate per-turn prompt enrichment (AGENTS.md + gen3 `prompt.py`, `promptshape.py`, `moments.py`, `seat_identity.py`):
    /// local `<32B` seats, subagent/sidechain stamps, background results, and non-peer machine envelopes get zero prose;
    /// peer chat wakes and subagent handbacks receive dynamic prose only when `inject.enabled` is true.
    fn is_sub32b_or_stamped_machine(&self, call: &Call) -> bool {
        let model = call
            .harness_words()
            .get("FLEET_MODEL_FAMILY")
            .or_else(|| call.peer_environ().unwrap_or(&self.config.environ).get("FLEET_MODEL_FAMILY"))
            .map(String::as_str)
            .unwrap_or("");
        if crate::settle::prompt::local_sub_32b(model) {
            return true;
        }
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
        if self.is_sub32b_or_stamped_machine(call) {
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

    /// Resolve a seat's declared project from its register record when a prompt carries no cwd
    /// (gen3 1d9c736fd9df). Only named resident state folders are consulted; an unread record or
    /// invalid seat name is `None`, never a guess.
    fn seat_project(&self, seat: &str) -> Option<String> {
        let mut roots: Vec<PathBuf> = Vec::with_capacity(3);
        if let Some(fb) = self.config.fallback_root.get() {
            roots.push(fb.clone());
        }
        let gen5_state = self.config.global_dir.join("fleetd-front");
        if !roots.iter().any(|r| r == &gen5_state) {
            roots.push(gen5_state);
        }
        let gen3_state = self.config.global_dir.join("fleetd");
        if !roots.iter().any(|r| r == &gen3_state) {
            roots.push(gen3_state);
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

    /// The project the fleet's own checkout resolves to (gen3 16d735e536 `saguide.own_projects`): `land.meter.repo`, else
    /// `keeper_lag.repo`, else the running release's `home_repo`, through the registry's own match law. The floor
    /// (`InjectConfig::own_projects`, "dev") names the hub's dev tree, while the fleet's own checkout registers as its own
    /// project (`fleet-gen5`), so a reviewer spawned there missed the fence. None on any trouble: the fence stays at its
    /// floor and never widens to another project's.
    fn own_checkout_project(&self, settings: &BTreeMap<String, Value>) -> Option<String> {
        let named = ["land.meter.repo", "keeper_lag.repo"]
            .into_iter()
            .find_map(|k| settings.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string));
        let repo = match named {
            Some(repo) => repo,
            None => {
                let manifest = self.config.release_root.as_ref()?.join("artifact-manifest.json");
                let raw = fleetd_infra::fs::read_regular(&manifest).ok()?;
                serde_json::from_slice::<Value>(&raw).ok()?.get("home_repo")?.as_str()?.to_string()
            }
        };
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

    /// Render the whole pinned lane for an `agy:PreInvocation` wake (gen3 51f01fb836a8), using the same admission
    /// and renderer as `enrich_user_prompt_submit`.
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

    /// Synchronously verify and commit any `fable-spawn` `friction_record` effect under a file lock before the spawn
    /// is allowed (gen3 6fb0688a6854 unwritten-pass refusal + atomic concurrent slot claim).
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

/// The line a JIT hit delivers: its gloss, else its statement.
fn entry_text(entry: &StoreEntry) -> String {
    if entry.gloss.trim().is_empty() {
        entry.statement.clone()
    } else {
        entry.gloss.clone()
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
        let bytes = fs::read(&path).map_err(|e| format!("read rule {}: {e}", path.display()))?;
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

/// A background result reads no rung's note (step 5 clears them, d08b876792), so no rung that said one marks it said: mood-ask's
/// `mood_ask_mark`, refocus's and quote-check's `mark_scope_note`, beacon-stopped's `set_state` stay unwritten and the seat's
/// next prompt that can carry the note says it. Trimmed before the batch is committed, so every effect keeps its batch index.
/// 12-12: 17 of 49 mood asks were marked on a `<task-notification>` the seat never read, so it went unasked another 8 hours
/// (gen3 said rung notes on every prompt, policy.rs `parts.extend(verdict.notes)`). A claimed interrupt note keeps every note
/// (step 5), so then nothing is unsaid.
fn unsaid_on_background(call: &Call, answers: &mut [RuleAnswer]) {
    let prompt = call.payload().get("prompt").and_then(Value::as_str).unwrap_or("");
    if !crate::settle::prompt::bg_result(prompt) || answers.iter().any(|a| a.effects.iter().any(|e| e.op == "consume_note")) {
        return;
    }
    for answer in answers.iter_mut().filter(|a| matches!(a.verdict, RuleVerdict::Note { .. })) {
        answer.effects.clear();
    }
}

/// The Stop reads the guard's outcome adds (gen3 stopguard.rs `eval_hosted_stop_rule`): a Stop it let end read its phase
/// (null: no drain); one it refused records whether each held check's short form was taught, and `reply` when the
/// reply resolve held (its latch effect is emitted exactly then).
fn stop_outcome_reads(rec: &crate::settle::stopreads::ReadsRec, answers: &[RuleAnswer]) {
    let Some(answer) = answers.iter().find(|a| a.id == "stop-clean") else { return };
    match &answer.verdict {
        RuleVerdict::Abstain | RuleVerdict::Note { .. } => rec.raw("phase", Value::Null),
        RuleVerdict::Refuse { .. } => {
            for kind in ["inbox", "beacon"] {
                if rec.held(kind) {
                    rec.flag(&format!("taught.{kind}"), false);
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

/// The settle packs a call dispatches explicitly once its answer lets it end, never rungs of the chain: (rule, event, where
/// its fault is filed, the one effect op it hands on). gen3 policy.rs:2312-2320 runs said-done for a Stop that lets the turn
/// end (`saiddone::stop_effects`).
const SETTLE_PACKS: &[(&str, Event, &str, &str)] =
    &[("said-done", Event::Stop, crate::settle::saiddone::WHERE, crate::settle::saiddone::RECORD)];

/// The chain a call runs when the configuration names none: the resolved `judge.rungs` (gen3 rungs/mod.rs `decide_chain`
/// over `rung_names`: the catalog's 32, a culture's `adds` after them, an override's whole list), in its order, each name
/// a loaded rung (judge.py: a name with no rung passes through). The loaded rules are what is available, never what is
/// enrolled: before 12-04 every loaded rule ran, so a front with `mood_ask.ts` on disk asked for a mood gen3's plain list
/// never runs (fleet-codex's installed replay job_7c265719b2046146dbde3ecc: 198 bytes said where gen3 said nothing).
/// Three rungs run beside the list, never through it: `speaker-line` first (gen3 policy.rs:1265 runs it on every prompt
/// apart from `decide`, its line ahead of the rungs' notes), `width-note` after the list (gen3 `_whisper._state_line`'s
/// width clauses over duty 10's `width.notes` fact, silent when unwired or no clause), and `state-claim` last (gap row
/// blackbox/06-hooks-rulehost/gap-state-claim-check.json, a gen5 rung gen3's list cannot name; `state_claim.enabled` is
/// its switch), then `hub-load-guard`, `spawn-wip` and `gen3-fence` (gen5-only rules, each off by its own settings). A settle pack (said_done.ts) has no selection descriptor, so it is never a rung here.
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

/// The setting naming the chain's rungs, in order (gen3 fleetd/defaults.d/hooks.json).
pub const JUDGE_RUNGS_KEY: &str = "judge.rungs";
const AFTER_THE_LIST: [&str; 5] = [WIDTH_NOTE, STATE_CLAIM, HUB_LOAD_GUARD, SPAWN_WIP, GEN3_FENCE];
const SPEAKER_LINE: &str = "speaker-line";
const WIDTH_NOTE: &str = "width-note";
const STATE_CLAIM: &str = "state-claim";
const HUB_LOAD_GUARD: &str = "hub-load-guard";
/// Work-in-progress admission at the spawn door (rules/spawn_wip.ts, owner 12-09): gen5-only, so beside the list.
const SPAWN_WIP: &str = "spawn-wip";
/// gen3's release door fenced from gen5 (rules/gen3_fence.ts, meld row 0c633c01): gen5-only, so beside the list.
const GEN3_FENCE: &str = "gen3-fence";

// ---------------------------------------------------------------------------
// Whole-hook composition (mirroring `hosted.rs` & Gen3 `rungs/mod.rs`)
// ---------------------------------------------------------------------------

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
    let bytes = fs::read(path).map_err(|e| format!("read pinned file {}: {e}", path.display()))?;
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
