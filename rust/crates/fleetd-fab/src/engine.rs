//! Job state machine, elastic cores, placement with strict `queue.blocker`,
//! overrun re-placement, `Executor` trait + `LocalProcessExecutor`, and node
//! booking / maintenance displacement & restore.

use crate::compiler_use::{
    self, CompilerUse, CompilerUseCatalog, KindKey, Metric, Sample,
    CompilerUseDefault, ScratchBook, ScratchTarget, ShellCompilerUse, WarmNeed,
};
use crate::grant_release::{
    self, CoreAsk, CpuSample, GrantDirection, GrantMove, GrantReleasePolicy, GrantRoundTracker, PreviewAnswer,
    PreviewPlaceError, PreviewRefusal, RunningJobGrantState,
};
use crate::jobmeter::{Pool, PoolConfig};
use crate::job_feed::JobFeed;
use crate::job_kinds::{self, Cores, Stop};
use crate::kind_identity;
use crate::programs::Programs;
use crate::node_runner::{
    self, LookupObservation, MemoryNeedEntry, MemoryPropsDoc, NodeRunnerClaims, TerminalResources,
};
use crate::requirements::{self, Evidence};
use crate::sources::SourceStore;
use crate::start_use::{Rules as StartRules, StartBook};
use crate::store::{
    classify_failure, AttemptRecord, BookingState, FabStore, FailureClass, JobRecord, JobState,
    NodeBooking, NodeRecord, NodeStatus, Receipt, StoreSnapshot, WallSample, FAILURE_CLASS_KEY,
};
use crate::run_history::Runs;
use crate::{now_ms, ErrorCode, FabConfig, FabError, FamilyLean, SchedulerRole};
pub use crate::is_reserve_job;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod admission_terms;
pub(crate) mod booking_notice;
pub mod overtaken;
#[cfg(test)]
mod overtaken_tests;
mod restart_ask;
pub mod round_share;
#[cfg(test)]
mod stale_attempt_tests;
mod unplaced;
pub(crate) use unplaced::provider;
mod log_says;
mod full_disk;
pub use full_disk::{disk_full_line, full_disk_end};
mod spill_target;
mod slot_pick;
pub(crate) use slot_pick::SLOT_PICK_WARM;
pub(crate) use spill_target::SpillTarget;
pub use spill_target::{DEFAULT_SPILL_IDLE_WARM, DEFAULT_SPILL_WARM_WAIT_S, SPILL_FREES_SLOT, SPILL_IDLE_WARM, SPILL_WARM_WAIT_S};

// ---------------------------------------------------------------------------
// Placement & queue.blocker types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitRequest {
    pub project: String,
    pub repo: String,
    #[serde(default, alias = "argv")]
    pub command: Vec<String>,
    #[serde(default)]
    pub tip: Option<String>,
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub min_cores: Option<u32>,
    #[serde(default)]
    pub max_cores: Option<u32>,
    #[serde(default)]
    pub pin_host: Option<String>,
    #[serde(default)]
    pub strict: bool,
    #[serde(default)]
    pub exclude_hosts: Vec<String>,
    #[serde(default)]
    pub land_priority: bool,
    #[serde(default = "default_job_priority")]
    pub priority: String,
    #[serde(default)]
    pub scratch_bytes: u64,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub expected_wall_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub run_now: bool,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub artifacts: Vec<String>,
    #[serde(skip)]
    pub source_bare_dir: Option<PathBuf>,
    #[serde(skip)]
    pub verified_tree: Option<String>,
    /// The idempotency key this submit was sent under and its payload's hash, set by the server: the job's commit keeps the
    /// receipt too (`commit_admitted`).
    #[serde(skip)]
    pub keyed: Option<(String, String)>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

pub(crate) fn commit_admitted(store: &mut dyn FabStore, actor: &str, keyed: Option<&(String, String)>, answer: &Value) -> Result<(), FabError> {
    match keyed {
        Some((key, payload_hash)) => store.record_receipt(actor, "job.submit", key, payload_hash, answer.clone()),
        None => store.commit(),
    }
}

/// A --hub-port ask's place in line. Its sender must know the node before it submits: the port's forward goes there first. So it
/// asks for a node (job.preview), and one no node could take was refused and sent to ask again, while every queued job passed
/// it. Such an ask is now a queued job of its own that never starts: a pass that places it keeps those cores for its sender,
/// whose next ask names the node and whose submit takes the place over. It ends once its sender has not asked for PLACE_ASK_LEASE_KEY.
pub(crate) const PLACE_ASK_KEY: &str = "place_ask";
/// How long, in seconds, a --hub-port ask keeps its place after its sender last asked; 0: it takes none.
pub(crate) const PLACE_ASK_LEASE_KEY: &str = "placement.hub_port_ask_lease_s";
const DEFAULT_PLACE_ASK_LEASE_S: u64 = 180;

/// `of`: which ask it is (`place_ask_of`), the same for the preview, its repeats and the submit.
#[derive(Serialize, Deserialize)]
struct PlaceAsk { of: String, asked_ms: u64 }

impl PlaceAsk {
    fn on(job: &JobRecord) -> Option<Self> { job.extra.get(PLACE_ASK_KEY).and_then(|v| Self::deserialize(v).ok()) }
}

fn place_ask_of(actor: &str, req: &SubmitRequest) -> Option<String> {
    let ports = req.extra.get("hub_ports").filter(|p| p.as_array().is_some_and(|a| !a.is_empty()))?;
    let ask = json!([actor, req.project, req.repo, req.command, ports, req.kind, req.priority, req.min_cores, req.max_cores]);
    Some(sha256_hex(ask.to_string().as_bytes()))
}

/// The first ask's job id on a re-ask that carries its calm wait (reask_carry).
pub const REASK_OF_KEY: &str = "reask_of";
pub const BOOKING_KEY: &str = "booking";

/// Id-less bookings predate explicit attribution and retain the holder exemption.
fn draws_booking(b: &NodeBooking, actor: &str, named: Option<&str>) -> bool {
    b.owner == actor && b.book_id().is_none_or(|id| named == Some(id))
}

fn job_draws_booking(b: &NodeBooking, j: &JobRecord) -> bool {
    draws_booking(b, &j.submitted_by, j.extra.get(BOOKING_KEY).and_then(Value::as_str))
}

/// When a re-asked gate began waiting for a calm node: its first ask's calm_since (reask_carry).
pub const CALM_SINCE_KEY: &str = "calm_since_ms";

/// When a job began waiting for a calm node, the start of placement.timing_patience_s for the runq bar
/// (placement.gate_max_runq_per_core) and the calm hold (placement.gate_calm_hold): its first ask's, carried by a
/// re-ask (CALM_SINCE_KEY), else its own first entry to the queue. The cap is absolute per gate.
fn calm_since(j: &JobRecord) -> u64 {
    j.extra.get(CALM_SINCE_KEY).and_then(Value::as_u64).filter(|&s| s > 0)
        .or(Some(j.created_ms).filter(|&c| c > 0))
        .unwrap_or(j.queued_ms)
}
/// placement.gate_calm_hold's window, in patiences (placement.timing_patience_s): within any two, the queue's gates hold
/// nodes for at most one, so waiting work has the nodes at least half the time however many gates come one after another.
/// Milliseconds in a second: settings name windows in seconds, and the store keeps times in ms.
const MS_PER_S: u64 = 1000;
const CALM_HOLD_WINDOWS: u64 = 2;

/// The WHY the client stamps on `fab NODE VERB` (go/client/cmd/fabc/nodes.go nodeVerbWhy, go/fabclient routeNodePin).
pub const VERB_PIN_WHY: &str = "named node in the verb";
pub const VERB_PIN_IS_PREFERENCE: &str = "placement.verb_pin_is_preference";

/// What makes a wish for a node hold, in the words the client's help and the setting's doc use.
pub fn hold_it_there(pin: &str) -> String { format!("to hold it there: --strict WHY --host {pin}") }

/// Whether a job's pin binds hard: it asked --strict, and its WHY is more than the verb's stamp while `verb_pin_soft`
/// (placement.verb_pin_is_preference). The record keeps strict and its WHY as asked; placement reads them through this.
/// A job that draws on a booking stays hard on its named node even when verb pins are preferences: the booking's
/// cores, memory and cards exist only there (booking_attribution_13579.rs booking_pin_can_drain_into_its_own_memory).
pub fn pin_binds_hard(strict: bool, extra: &BTreeMap<String, Value>, verb_pin_soft: bool) -> bool {
    strict && !(verb_pin_soft && extra.get("strict_reason").and_then(Value::as_str) == Some(VERB_PIN_WHY)
        && extra.get(BOOKING_KEY).and_then(Value::as_str).is_none())
}

/// placement.verb_pin_is_preference as the settings store says, else as `fallback` (the config fabd started with) says, else true.
pub fn verb_pin_soft(settings: &BTreeMap<String, Value>, fallback: Option<&BTreeMap<String, Value>>) -> bool {
    settings.get(VERB_PIN_IS_PREFERENCE).or_else(|| fallback.and_then(|f| f.get(VERB_PIN_IS_PREFERENCE))).and_then(Value::as_bool).unwrap_or(true)
}
/// `[least, most]` cores as submitted, kept on a job a resize moved while it waited in the queue (`JobEngine::asked_cores`).
const ASKED_CORES_KEY: &str = "cores_asked";

/// The record field of the nodes a job would rather not run on (`placement.avoid_hosts`, the clients' FAB_AVOID_HOSTS): a wish
/// that yields after node.pin_patience_s, where `exclude_hosts` binds for the job's whole life.
pub const AVOID_HOSTS_KEY: &str = "avoid_hosts";

fn avoided_hosts(extra: &BTreeMap<String, Value>) -> Vec<String> {
    extra.get(AVOID_HOSTS_KEY).and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

/// How long after a gate's unstarted ask is cancelled the same gate's smaller ask may still carry its calm wait.
const REASK_CARRY_MS: u64 = 60_000;
/// The job record fields a re-ask must match its first ask on, beside its own JobRecord fields: the same question
/// (tip, tree, kind, serves, gate, input) asked of the same places (executor, requires, avoided nodes, speed floor, strict reason).
const REASK_SAME: [&str; 17] = [AVOID_HOSTS_KEY, "tip", "tree", "kind", KIND_ID_KEY, "suite", "serves", "gate", "input", "supersede_key", "executor", "requires",
    "min_core_speed_milli", "floor_hard", "strict_reason", "compiler_use", job_kinds::WORD_KEY];

/// The first ask a land gate's smaller re-ask continues, and the queue time it carries (scripts/land floored_fab: a gate fab has not seated within LAND_GATE_FLOOR_WAIT_S is cancelled and asked again for LAND_GATE_CORES_FALLBACK cores under a fresh key, its last 24 characters new).
fn reask_carry<'a>(snap: &'a StoreSnapshot, actor: &str, req: &SubmitRequest, extra: &BTreeMap<String, Value>, priority: &str, (min_cores, max_cores): (u32, u32), ts: u64) -> Option<&'a JobRecord> {
    const SUFFIX: usize = 24;
    let key = extra.get("idempotency_key").and_then(Value::as_str).filter(|k| k.len() > SUFFIX && k.is_char_boundary(k.len() - SUFFIX))?;
    let (ns, own) = key.split_at(key.len() - SUFFIX);
    if !own.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    snap.jobs.values().filter(|j| j.state == JobState::Cancelled && j.attempt_count == 0 && j.current_attempt_id.is_none()
        && j.finished_ms.is_some_and(|f| f <= ts && ts - f <= REASK_CARRY_MS)
        && j.project == req.project && j.repo == req.repo && j.submitted_by == actor && j.command == req.command
        && j.workdir == req.workdir && j.env == req.env && j.pin_host == req.pin_host && j.strict == req.strict
        && j.exclude_hosts == req.exclude_hosts && j.land_priority == req.land_priority && j.priority == priority
        && min_cores < j.min_cores && max_cores <= j.max_cores
        && j.extra.get("idempotency_key").and_then(Value::as_str).is_some_and(|k| k.len() == key.len() && k != key && k.starts_with(ns)
            && k.as_bytes()[ns.len()..].iter().all(u8::is_ascii_hexdigit))
        && REASK_SAME.iter().all(|f| j.extra.get(*f) == extra.get(*f)))
        .min_by_key(|j| (j.queued_ms, j.job_id.clone()))
}

fn kept_submit_fields(req: &SubmitRequest, extra: &mut BTreeMap<String, Value>) {
    if let Some(tree) = &req.verified_tree {
        extra.insert("tree".to_owned(), json!(tree));
    }
    if let Some(kind) = req.kind.as_deref().filter(|k| !k.is_empty()) {
        extra.insert("kind".to_owned(), json!(kind));
    }
    if let Some(suite) = req.extra.get("suite").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        extra.insert("suite".to_owned(), json!(suite));
    }
    // The scheduler rounds millicores to whole-core bounds. Keep the original ask even when
    // no explicit wall limit causes the rest of the resource map to be retained.
    if let Some(milli) = req.extra.get("resources").and_then(|r| r.get("cpu_millicores")).and_then(Value::as_u64).filter(|&m| m > 0) {
        extra.insert("cpu_millicores_asked".to_owned(), json!(milli));
    }
    for key in ["serves", "gate", "supersede_key", overtaken::LANE_HEAD_KEY, "input", "isolated_home", "executor", "strict_reason", "isolated_network", "unsandboxed", "user_manager", "docker", "hub_ports", "min_core_speed_milli", "floor_hard", PLACE_ASK_KEY, P0_WITHHELD, LAND_KEY_UNPROVEN, LAND_KEY_UNJUDGED, job_kinds::WORD_KEY, crate::node_drain::CANARY_KEY] {
        if let Some(v) = req.extra.get(key).filter(|v| !v.is_null()) {
            extra.insert(key.to_owned(), v.clone());
        }
    }
    if let Some(key) = req
        .extra
        .get("idempotency_key")
        .or_else(|| req.extra.get("key"))
        .and_then(Value::as_str)
    {
        extra.insert("idempotency_key".to_owned(), Value::String(key.to_owned()));
    }
    if req.extra.get("keep_on_loss").and_then(Value::as_bool) == Some(true) {
        extra.insert("keep_on_loss".to_owned(), json!(true));
    }
    if req.extra.get("attached").and_then(Value::as_bool) == Some(true) {
        extra.insert("custody".to_owned(), json!("attached"));
    }
}

fn default_true() -> bool {
    true
}

fn default_job_priority() -> String {
    crate::DEFAULT_JOB_PRIORITY.to_owned()
}

fn deserialize_null_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}

pub fn validate_artifact_selectors(values: &[String]) -> Result<(), FabError> {
    for (idx, value) in values.iter().enumerate() {
        if value.is_empty()
            || value.starts_with('/')
            || value.contains('\0')
            || value.contains('\n')
            || value.contains(['*', '?', '[', ']', '{', '}'])
            || value.split('/').any(|w| w.is_empty() || w == "." || w == "..")
        {
            return Err(FabError::new(
                ErrorCode::Invalid,
                format!("an artifact is a literal relative path: {value:?}"),
            ));
        }
        for (jdx, other) in values.iter().enumerate() {
            if idx == jdx {
                continue;
            }
            if value == other
                || value.starts_with(&format!("{other}/"))
                || other.starts_with(&format!("{value}/"))
            {
                return Err(FabError::new(
                    ErrorCode::Invalid,
                    format!("overlapping artifact paths at {value:?}"),
                ));
            }
        }
    }
    Ok(())
}

/// A node a queued job's free-core count refused: the cores it was short there, and how many of them a reclaim of
/// outranked elastic grants makes admission accept (`QueueBlocker::reclaim`). The reserves take back `cores` (a stop
/// ends a borrower's load as well as its claim); the outranked reclaim asks only `reclaim`. When
/// `reclaim_uncovered_only` is set (reclaiming only to lower `uncovered_cores`), only starts the CPU reading has not
/// seen yet (`JobEngine::uncovered_start`) count toward room or shrink. `run_s`: its learned wall on all it could get there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Short { pub host: String, pub cores: u32, pub reclaim: u32, pub reclaim_uncovered_only: bool, pub run_s: Option<u64> }

/// Whose a shrink is (`JobEngine::shrink_grant`): the grant's own idle, a reserve taking back its loan, or a waiter that
/// outranks it (its return is published to the waiter's `ClaimWait` under the same store lock as the claim).
#[derive(Clone, Copy)]
enum ShrinkFor<'a> { Idle, Reserve(crate::reserves::Kind), Waiter(&'a str) }

/// A queued job its nodes' free-core count refused: its urgency and every node it may use with what it was short there
/// (`QueueBlocker::claims_short`).
#[derive(Debug, Clone, PartialEq)]
struct ClaimWait {
    rank: usize, priority: String, line_since_ms: u64, shorts: Vec<Short>, land: bool, land_reserve: bool, least: u32, project: String,
    /// It asks at a reserve priority (`JobEngine::land_first_job`): cores that come free serve it before land work
    /// below that priority (crate::reserves::LAND_FIRST_KEY).
    land_first: bool,
    reclaim_asks: BTreeMap<String, u32>, asked: BTreeMap<String, u32>,
    /// The cores kept for it on its one node (`JobEngine::core_hold`); None: it holds none.
    hold: Option<HeldCores>,
    /// It has waited past placement.hold_after_wait_s (`JobEngine::waits_long`).
    long: bool,
}

/// The cores one waiting land or p0 job, or one that waited long (`JobEngine::waited_long`), keeps new, less urgent work off on `host`: its least, whether its own admission
/// leaves the idle floor (placement.admit_idle_floor_pct) free beside them, and when the running jobs' expected ends fill it.
#[derive(Debug, Clone, PartialEq)]
struct HeldCores { host: String, cores: u32, past_floor: bool, fill_ms: Option<u64> }

/// The job record's key for its core hold (`CoreHold`).
pub const CORE_HOLD_KEY: &str = "core_hold";
/// What a waiting job's reason says of its core hold, after what refused it.
const CORE_HOLD_NOTE: &str = "; Hold: ";

/// The node a waiting job holds cores on, and since when it has held any: on its own record, so it stays from one
/// pass to the next and over a restart. No `host`: it holds none now, and its time runs on. `beside`: the cores held there for jobs before it when it took the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CoreHold { host: Option<String>, since_ms: u64, beside: u32 }

/// What a job's wait holds after a pass (`JobEngine::core_hold`).
#[derive(Default)]
struct CoreHoldNow { held: Option<HeldCores>, record: Option<CoreHold>, note: Option<String> }

/// What the waiting jobs hold on a node together (`JobEngine::land_hold_on`).
#[derive(Default)]
struct LandHold {
    cores: u32,
    /// Of a job that waited long: kept beside the land reserve, since that job takes none of it.
    long: u32,
    past_floor: bool, fill_ms: Option<u64>,
}

/// The node kept for the oldest land gate waiting for a calm node or its cores (`JobEngine::calm_hold`): the words other
/// work is refused there with, the gate, the node's reading net of what it gets back (`land_gives_back`) and the bar.
/// `measured`: the cores the gate's free-core count found it short there by the reading (its claim wait).
struct CalmKeep { host: String, words: String, gate: String, read: f64, bound: f64, measured: u32 }

/// A job waiting for cores, as the resize round reads it: (rank, job id, priority, the nodes it is short on, the one that holds
/// cores for it).
type CoreWaiter = (usize, String, String, Vec<String>, WaiterHold);

/// What a waiter's cores are kept on, as growth reads it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum WaiterHold { On(String), Nowhere,
    /// It has waited so long (placement.hold_after_wait_s) that it stops growth only on the node it holds, and it holds none now.
    WaitedLong }

/// One measured run of a kind as a node class's expected finish reads it: (the host it ran on, its wall in seconds,
/// the cores it ran on, the cores it used).
type WallRun<'a> = (&'a str, f64, u32, Option<f64>);

impl ClaimWait {
    fn hold_host(&self) -> Option<&Short> {
        let held = self.hold.as_ref().and_then(|h| self.shorts.iter().find(|s| s.host == h.host));
        held.or_else(|| self.least_short())
    }

    fn least_short(&self) -> Option<&Short> {
        self.shorts.iter().min_by(|a, b| a.cores.cmp(&b.cores).then(a.host.cmp(&b.host)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueBlocker {
    pub reason: String, pub host: Option<String>, pub required_cores: u32, pub available_cores: u32,
    pub blocking_jobs: Vec<String>, pub hold_holder: Option<String>, pub booking_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub disk_refusal: Option<Value>,
    /// A refusal for free RAM alone, as `{host, free_bytes, required_bytes}`: kept on the waiting job as `placement_memory`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub memory_refusal: Option<Value>,
    /// Every other node's typed refusal when no node could take the job (disk, memory): the waiting job keeps one record per
    /// node with the lead's (`Self::keep_on`), so node gc reads each refusing node's demand, not the lead node's alone.
    #[serde(skip)] other_refusals: Vec<QueueBlocker>,
    /// The refusal came from the free-core count (claims, load, a core booking or a reserve), not from anything else.
    #[serde(skip)] pub cores_short: bool,
    /// Maximum grant once other jobs leave, after reserves, bookings and this node's ask cap.
    #[serde(skip)] pub finish_capacity: u32,
    /// The cores the node's claims must give back for this job (claims + its least past the claim capacity), the debt the
    /// free count hides when it clamps at zero; 0 when shrinking claims cannot seat it (a load, a want, a reserve).
    #[serde(skip)] pub deficit: u32,
    /// What of the short a reclaim of outranked elastic grants makes admission accept: with every grant counted whole, the
    /// claims `deficit`; admitted by the reading (only when guaranteed room fits), either an exact (whole) ask's load
    /// shortfall when the cores given back for it would seat it within placement.admit_overcommit_max
    /// (`JobEngine::reclaimed_for`), or the part held by unseen starts (`uncovered_cores`, with `reclaim_uncovered_only`).
    /// 0 otherwise: a shrink toward an elastic grant's least never lowers guaranteed claims or a reading that already saw it.
    #[serde(skip)] pub reclaim: u32,
    /// When set, `reclaim` only lowers `uncovered_cores`, so `outranked_room` counts and shrinks only unseen starts.
    #[serde(skip)] pub reclaim_uncovered_only: bool,
    /// Every node the job may use that its free-core count refused, with what it was short there (`Short`): the reserves
    /// take back its cores and the one resize round reclaims its `reclaim` (`JobEngine::run_grant_release_round`).
    #[serde(skip)] pub claims_short: Vec<Short>,
    /// Nodes where the shortfall is a fresh debt against whole grants, not a lagging CPU reading: a wait there carries no
    /// credit from an earlier pass.
    #[serde(skip)] pub grant_debt: BTreeSet<String>,
    /// Every refusal this placement made, as (host, rule key, cores short): what the pass-over table records
    /// (`crate::pass_overs`), apart from the one reason `last_reason` keeps.
    #[serde(skip)] pub pass_overs: Vec<(Option<String>, String, u32)>,
    /// The hold this placement made or keeps (`JobEngine::finish_hold`): the queue writes it on the job.
    #[serde(skip)] finish_hold: Option<FinishHold>,
}

/// Where a queued job stands in a dispatch pass (`JobEngine::dispatch_order`): bulk after the reserve's own, class, priority,
/// blocked wait, queue time, job id.
type DispatchOrder = (bool, usize, usize, u64, u64, String);

/// The job record's key for its one hold (`FinishHold`).
pub const FINISH_HOLD_KEY: &str = "finish_hold";
/// A waiting job's last refusal for free RAM alone (`QueueBlocker::memory_refusal`), as `[{host, free_bytes, required_bytes}]`.
pub const PLACEMENT_MEMORY_KEY: &str = "placement_memory";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FinishHold { host: String, since_ms: u64, until_ms: u64 }

impl FinishHold {
    fn of(job: &JobRecord) -> Option<Self> {
        job.extra.get(FINISH_HOLD_KEY).and_then(|v| Self::deserialize(v).ok())
    }

    /// The job starts: whatever is left of its hold ends now.
    fn spend(job: &mut JobRecord, now: u64) {
        if let Some(hold) = Self::of(job).filter(|h| h.until_ms > now) {
            job.extra.insert(FINISH_HOLD_KEY.to_owned(), json!(Self { until_ms: now, ..hold }));
        }
    }
}

impl QueueBlocker {
    fn for_node(reason: impl Into<String>, host: &str, required_cores: u32, available_cores: u32, blocking_jobs: Vec<String>) -> Self {
        Self { reason: reason.into(), host: Some(host.to_owned()), required_cores, available_cores, blocking_jobs, hold_holder: None, booking_owner: None, disk_refusal: None, memory_refusal: None, cores_short: false, finish_capacity: 0, deficit: 0, reclaim: 0, reclaim_uncovered_only: false, claims_short: Vec::new(), grant_debt: BTreeSet::new(), pass_overs: Vec::new(), finish_hold: None, other_refusals: Vec::new() }
    }
    fn for_want(host: &str, wanted: u32, avail: u32, min: u32, jobs: Vec<String>) -> Self {
        // No cores_short or deficit: outside demand alone must not cause shrink or preemption. The caller adds them when
        // the ask fits beside the want and running grants are what is in its way.
        Self::for_node(format!("{host} fab want {wanted} leaves {avail} free, under ask {min}"), host, min, avail, jobs)
    }
    /// This refusal as the pass-over table keeps it: (host, rule key, cores short).
    fn pass_over(&self) -> (Option<String>, String, u32) {
        let rule = crate::pass_overs::rule_key(&self.reason, self.disk_refusal.is_some(), self.hold_holder.is_some(), self.booking_owner.is_some(), self.cores_short);
        // A `fab want` refusal is a core count too, though one the grant round reclaims only where the ask fits beside the want.
        let short = if self.cores_short || rule == crate::pass_overs::FAB_WANT_RULE { self.required_cores.saturating_sub(self.available_cores) } else { 0 };
        (self.host.clone(), rule, short)
    }
    fn bare(reason: impl Into<String>, host: Option<String>, required_cores: u32) -> Self {
        Self { reason: reason.into(), host, required_cores, available_cores: 0, blocking_jobs: Vec::new(), hold_holder: None, booking_owner: None, disk_refusal: None, memory_refusal: None, cores_short: false, finish_capacity: 0, deficit: 0, reclaim: 0, reclaim_uncovered_only: false, claims_short: Vec::new(), grant_debt: BTreeSet::new(), pass_overs: Vec::new(), finish_hold: None, other_refusals: Vec::new() }
    }
    /// Keep this placement's typed refusals on the waiting job, one record per node, the lead's first: `placement_disk` and
    /// `placement_memory`, read per node by node gc (node_gc.rs waiting_need_mb, waiting_ram_short_mb). None: the key goes.
    fn keep_on(&self, extra: &mut BTreeMap<String, Value>) {
        let all = || std::iter::once(self).chain(&self.other_refusals);
        for (key, records) in [
            ("placement_disk", all().filter_map(|b| b.disk_refusal.as_ref()).collect::<Vec<_>>()),
            (PLACEMENT_MEMORY_KEY, all().filter_map(|b| b.memory_refusal.as_ref()).collect()),
        ] {
            let mut kept: Vec<&Value> = Vec::new();
            for r in records { if !kept.iter().any(|k| k["host"] == r["host"]) { kept.push(r); } }
            if kept.is_empty() { extra.remove(key); } else { extra.insert(key.to_owned(), json!(kept)); }
        }
    }
}

struct PinDrain {
    patience_ms: u64,
    max_s: u64,
}

pub(crate) const PIN_NOTE: &str = "; Pin: ";

impl PinDrain {
    fn ended(&self, waited_ms: u64) -> bool {
        self.max_s != 0 && waited_ms.saturating_sub(self.patience_ms) / 1000 >= self.max_s
    }

    /// What the hold keeps for a pin that starts on `least` cores (`PinHold`), or that its window is over.
    fn words(&self, host: &str, waited_ms: u64, least: u32) -> String {
        if self.ended(waited_ms) {
            return format!("the hold window for {host} expired {} s after patience (node.pinned_drain_max_hold_s, including time offline); the job stays pinned but no longer holds the node", self.max_s);
        }
        let bound = if self.max_s == 0 { "with no bound".to_owned() } else { format!("for up to {} s after patience", self.max_s) };
        format!("{host} is kept for this pinned job's start, its least cores ({least}) and its hot disk, {bound} (node.pinned_drain_max_hold_s)")
    }
}

const FLOOR_UNMET: &str = "relaxed at once (no catalog node outside the exclusions meets the floor)";

/// placement.floor_reads_measured_speed (FabConfig::floor_reads_measured_speed, default true): a speed floor reads
/// each node's measured speed (JobEngine::floor_speeds), the speed the ranking reads; false: its catalog speed
/// alone, the relaxed-floor rank included.
pub(crate) const FLOOR_READS_MEASURED: &str = "placement.floor_reads_measured_speed";

/// A node's speed as a speed floor reads it (JobEngine::floor_speeds), in thousandths: `milli` decides, `catalog` is what
/// the node declares (zero or missing means 1.0), `factor` the measured factor when one decided.
#[derive(Debug, Clone, Copy)]
struct FloorSpeed { milli: u32, catalog: Option<u32>, factor: Option<f64> }

impl FloorSpeed {
    fn new(node: &NodeRecord, factor: Option<f64>) -> Self {
        let declared = node.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000);
        // Keep missing declarations distinct for the relaxed-floor note, but never report a zero multiplier.
        let catalog = node.catalog_speed_milli.map(|_| declared);
        let milli = factor.map_or(declared, |f| (f64::from(declared) * f).round().clamp(1.0, f64::from(u32::MAX)) as u32);
        Self { milli, catalog, factor }
    }

    /// `node`'s floor speed from `speeds`, else its catalog speed (a node no snapshot lists, the synthetic local one).
    fn of(speeds: &BTreeMap<String, FloorSpeed>, node: &NodeRecord) -> Self {
        speeds.get(&node.host).copied().unwrap_or_else(|| Self::new(node, None))
    }

    /// The speed a finish estimate reads beside the floor: the declared speed (1.0 when none) times the measured factor.
    fn wall_speed(&self) -> f64 {
        f64::from(self.catalog.unwrap_or(1000)) / 1000.0 * self.factor.unwrap_or(1.0)
    }

    /// How a refusal or note names it: "0.28", or "0.40 (declared 0.28 x measured 1.42)".
    fn words(&self) -> String {
        match self.factor {
            Some(f) => format!("{} (declared {} x measured {f:.2})", f64::from(self.milli) / 1000.0, f64::from(self.catalog.unwrap_or(1000)) / 1000.0),
            None => format!("{}", f64::from(self.milli) / 1000.0),
        }
    }
}

fn every_node_reason(lead: &str, refusals: &[QueueBlocker]) -> String {
    let mut parts = vec![lead.to_owned()];
    for b in refusals {
        let clause = match b.host.as_deref() {
            Some(h) if !b.reason.contains(h) => format!("{h}: {}", b.reason),
            _ => b.reason.clone(),
        };
        if !parts.iter().any(|p| *p == clause || *p == b.reason) {
            parts.push(clause);
        }
    }
    parts.join("; ")
}

pub fn unplaced_reason(reason: &str, cap: usize) -> (String, Vec<(String, Vec<String>)>) {
    let text = reason.trim();
    if text.is_empty() { return ("no refusal recorded".to_owned(), Vec::new()); }
    let (body, judged) = match text.rfind(" (judged ") {
        Some(i) if text.ends_with(')') && !text[i + 9..text.len() - 1].contains(['(', ')']) => (&text[..i], &text[i..]),
        _ => (text, ""),
    };
    let (prefix, rest) = match body.strip_prefix("placement: ") { Some(r) => ("placement: ", r), None => ("", body) };
    let (mut kept, mut left_out) = (Vec::<&str>::new(), Vec::<&str>::new());
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    for clause in rest.split("; ").filter(|p| !p.is_empty()) {
        if let Some((h, tail)) = clause.split_once(' ') {
            let is_left = ["is excluded", "is not the pinned host", "takes only pinned jobs", "core speed ", "is too small for the ask", "declares no volume", "is held", "is down", "is the box fabd runs on"]
                .iter().any(|p| tail.starts_with(p)) || (tail.starts_with("has the ") && tail.contains(" role and takes only"));
            if is_left { left_out.push(h); continue; }
        }
        kept.push(clause);
        // PIN_NOTE says what the hold keeps ("cores and hot disk"), never what refused the job.
        if clause.starts_with("Pin: ") || clause.starts_with("Hold: ") { continue; }
        let host = clause.split_once(' ').and_then(|(h, t)| ["has ", "claims ", "keeps ", "is ", "load ", "measured "].iter().any(|p| t.starts_with(p)).then_some(h));
        if let Some(kind) = classify_block_kind(clause) {
            let entry = match blocks.iter_mut().find(|(k, _)| k == kind) {
                Some(e) => e,
                None => { blocks.push((kind.to_owned(), Vec::new())); blocks.last_mut().unwrap() }
            };
            if let Some(h) = host { if !entry.1.iter().any(|x| x == h) { entry.1.push(h.to_owned()); } }
        }
    }
    let mut parts: Vec<String> = kept.into_iter().map(str::to_owned).collect();
    if !left_out.is_empty() { parts.push(format!("left out: {}", left_out.join(", "))); }
    let mut quote = format!("{prefix}{}", parts.join("; "));
    if quote.chars().count() > cap {
        let take = cap.saturating_sub(3);
        quote = format!("{}...", quote.chars().take(take).collect::<String>());
    }
    (format!("{quote}{judged}"), blocks)
}

fn classify_block_kind(clause: &str) -> Option<&'static str> {
    if clause.contains("on its hot disk") || clause.contains("MB of job scratch") { return Some("hot disk"); }
    if clause.contains("memory") || clause.contains("MemAvailable") || clause.contains("MB free, under") { return Some("memory"); }
    if clause.contains("core") || clause.contains("claims ") || clause.contains("measured idle") || clause.contains("load") || clause.contains("capacity") || clause.contains("pressure") { return Some("cores"); }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn format_unplaced_escalation(seat: &str, cls: &str, project: &str, job_id: &str, others: usize, batch: &str, cores: f64, waited_s: u64, bound_s: u64, last_reason: &str, cap: usize) -> String {
    let (quote, blocks) = unplaced_reason(last_reason, cap);
    let addr = if seat.is_empty() { String::new() } else { format!("@{seat} ") };
    let more = if others > 0 { format!(" and {others} more of {batch}") } else { String::new() };
    let blocked = if blocks.is_empty() { String::new() } else {
        let items: Vec<String> = blocks.iter().map(|(w, hs)| if hs.is_empty() { w.clone() } else { format!("{w} at {}", hs.join(", ")) }).collect();
        format!(" Blocked on {}.", items.join(" and "))
    };
    let remedies: Vec<String> = blocks.iter().filter(|(_, hs)| !hs.is_empty()).map(|(w, hs)| {
        let joined = hs.join(", ");
        match w.as_str() { "hot disk" => format!("free hot disk on {joined}, or end a job that claims it"), "memory" => format!("free memory on {joined}"), _ => format!("free cores on {joined}") }
    }).collect();
    let remedy = if remedies.is_empty() { "free a node".to_owned() } else { remedies.join("; ") };
    format!("[ACT] {addr}fabd: {cls} job {project}/{job_id}{more} asks {cores} cores and is still unplaced, queued {waited_s}s (dispatch.reserve_unplaced_escalate_s {bound_s}s): {quote}.{blocked} It never starts short of its ask; {remedy}.")
}

pub fn pin_blocker(host: &str, kept_node: &str, owner: &str, reason: Option<&str>) -> Value {
    if kept_node == "booked" {
        if let Some(raw) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            let body = match raw.rfind(" (judged ") { Some(i) if raw.ends_with(')') => &raw[..i], _ => raw };
            let body = body.strip_prefix("placement: ").or_else(|| body.strip_prefix("disk_blocked: ")).unwrap_or(body);
            let hpref = format!("{host} ");
            if let Some(clause) = body.split("; ").find(|c| c.starts_with(&hpref)) {
                if !clause.contains("booked cores") && !clause.contains("memory booking") {
                    let kind = match classify_block_kind(clause) { Some("hot disk") => "disk", Some(k) => k, None => "placement" };
                    let mut doc = json!({ "kind": kind, "host": host, "refused": clause });
                    if let (Some(obj), Some((free_mb, ask_mb, claimed_mb, claims, min_free_gb))) = (doc.as_object_mut(), parse_disk_clause_nums(clause)) {
                        obj.insert("free_mb".into(), json!(free_mb)); obj.insert("ask_mb".into(), json!(ask_mb));
                        obj.insert("claimed_mb".into(), json!(claimed_mb)); obj.insert("claims".into(), json!(claims));
                        obj.insert("min_free_gb".into(), min_free_gb);
                    }
                    return doc;
                }
            }
        }
    }
    json!({ "kind": "pin", "host": host, "node": kept_node, "owner": owner })
}

fn parse_disk_clause_nums(clause: &str) -> Option<(u64, u64, u64, u64, Value)> {
    let (_, after_has) = clause.split_once(" has ")?;
    let free_mb: u64 = after_has.split_once(" MB free on its hot disk, under this job's ")?.0.parse().ok()?;
    let (_, after_job) = clause.split_once("under this job's ")?;
    let ask_mb: u64 = after_job.split_once(" MB ")?.0.parse().ok()?;
    let (_, after_plus) = after_job.split_once(" + ")?;
    let claimed_mb: u64 = after_plus.split_once(" MB claimed by ")?.0.parse().ok()?;
    let (_, after_by) = after_plus.split_once(" MB claimed by ")?;
    let claims: u64 = after_by.split_once(' ')?.0.parse().ok()?;
    let (_, after_floor) = after_by.split_once("node.min_free_gb ")?;
    let tok = after_floor.split(|c: char| !c.is_ascii_digit() && c != '.').next()?;
    let floor = if tok.contains('.') { json!(tok.parse::<f64>().ok()?) } else { json!(tok.parse::<u64>().ok()?) };
    Some((free_mb, ask_mb, claimed_mb, claims, floor))
}

const KEEPER_KEY_PREFIX: &str = "keeper-";
/// On a submit whose own key names land work (JobEngine::key_names_land) and whose principal may not land there, while
/// another may (server.rs judge_land_key): its class is not read from that key, so it takes no land rank, reserve or width.
pub(crate) const LAND_KEY_UNPROVEN: &str = "land_key_unproven";
/// On such a submit where no principal may land at all: nothing can judge the key, so it counts as typed, and says so.
pub(crate) const LAND_KEY_UNJUDGED: &str = "land_key_unjudged";

/// What a waiting submit is told of a land key that did not count: it waits longer than the key's owner expects.
fn land_key_note(extra: &BTreeMap<String, Value>) -> Option<String> {
    extra.contains_key(LAND_KEY_UNPROVEN).then(|| "its key names land work, but its principal holds neither job.land nor land.write in this repo: it waits as ordinary work".to_owned())
}

/// On a job whose p0 did not count (server.rs p0_withheld): the words its submit is told.
pub(crate) const P0_WITHHELD: &str = "p0_withheld";

fn p0_note(extra: &BTreeMap<String, Value>) -> Option<String> { extra.get(P0_WITHHELD).and_then(Value::as_str).map(str::to_owned) }

/// What a submit is told of a least its record does not hold: a seat's `--cores N:N` reads as `--cores N`
/// (submit_core_bounds). Untold, the asker learned it from a job on fewer cores.
fn stated_least_note(req: &SubmitRequest, job: &JobRecord) -> Option<String> {
    let (least, most) = (req.min_cores?, job.max_cores);
    (job.min_cores < least).then(|| format!("--cores {least}:{most} is read as --cores {most}: the job may start on {}. Work that needs all {most} says --cores {most} --exact WHY, and waits until they are free", job.min_cores))
}

/// The key a job's class may be read from.
fn class_key(extra: &BTreeMap<String, Value>) -> Option<&str> {
    if extra.contains_key(LAND_KEY_UNPROVEN) { return None; }
    extra.get("idempotency_key").and_then(Value::as_str)
}
/// placement.io_settle_s: how long a start on a node reading past half its I/O bar keeps further starts off it while
/// another node reads calm (the stall reading's own averaging window); 0 turns the settle off.
const DEFAULT_IO_SETTLE_S: u64 = 60;
/// Under this many cores a ramp counts none (UNSAMPLED_START_DROP_CORES before), so the decay ends: a whole core rounded
/// up from 0.1 left five ramp_s after a start is no ramp.
const START_RAMP_DROP_CORES: f64 = 0.05;
/// The wall a job's caller declared, ms (`fab test --wall-min`, the submit's `wall_ms` or `resources.wall_ms`),
/// kept on the job: the time one run of it may take. What still ends a job moved again and again: at most
/// placement.gate_preempt_max yields (`under_bump_max`; where that is 0, `max_job_attempts`) and `max_job_attempts`
/// runs that ended on a node's fault.
pub const WALL_KEY: &str = "declared_wall_ms";
/// When that verdict is owed, epoch ms: the current run's start + the declared wall (`JobEngine::stamp_wall_by`). Only a
/// placed job has it.
pub const WALL_BY_KEY: &str = "wall_by_ms";

/// The reason a job ends FAILED with when its declared wall cannot hold another attempt (wave 2 E, case 12): its caller
/// gets "no verdict" at once instead of a run its own deadline cancels.
pub const NO_VERDICT: &str = "NO_VERDICT";

/// The wall a submit declared, in ms: its `wall_ms` or `resources.wall_ms` (`fab test --wall-min`).
fn declared_wall_ms(extra: &BTreeMap<String, Value>) -> Option<u64> {
    extra.get("wall_ms").and_then(Value::as_u64).filter(|&ms| ms > 0)
        .or_else(|| extra.get("resources").and_then(|r| r.get("wall_ms")).and_then(Value::as_u64).filter(|&ms| ms > 0))
}

/// node.link_jobs: each node's link budget, `<host>=<n>` words (`*=<n>` for every node not named), the cargo jobs
/// its Rust jobs run at once (JobEngine::link_jobs). None by default: a node whose disk keeps up needs none. Use
/// node.link_slots instead where the links are the harm: this one also cuts the compiles. It is for a node whose
/// disk the compiles themselves overrun; on a node with slots only a word naming that node still applies, never
/// `*`.
pub const LINK_JOBS_SETTING: &str = "node.link_jobs";
pub const DEFAULT_LINK_JOBS: &[&str] = &[];
/// An attempt's cargo job count when node.link_jobs bound it (JobEngine::link_jobs), what its CARGO_BUILD_JOBS was.
const LINK_JOBS_KEY: &str = "link_jobs";
/// node.link_slots: how many links run at once on a node, over every Rust job there, `<host>=<n>` words (`*=<n>` for every
/// node not named). None by default. A job's compiles keep its whole grant: only its cc waits, when it links, for one of
/// the node's slots (node_runner.rs LINK_SLOTS_SH). The setting for a node whose disk a burst of links overruns. A link
/// that waits keeps its cargo job (its rustc's memory is bounded by the grant), so a job compiles less while its links queue.
pub const LINK_SLOTS_SETTING: &str = "node.link_slots";
pub const DEFAULT_LINK_SLOTS: &[&str] = &[];
/// node.link_slot_wait_max_s: how long the node's slots may go with none changing hands before the link at the head
/// of the line runs without one (the job's log says so); the next head then waits as long again, so a stuck holder
/// lets one link past the slots per this long and never stops them. A stall time, never a queue time: a line that
/// moves waits its turn however long it is. A job whose link waits in the line reads to the silence watch
/// (job.silence_s) as waiting.
pub const LINK_SLOT_WAIT_SETTING: &str = "node.link_slot_wait_max_s";
pub const DEFAULT_LINK_SLOT_WAIT_MAX_S: u64 = 600;
/// node.link_slot_poll_ms: how often the one link at the head of the node's line looks for a free slot.
pub const LINK_SLOT_POLL_SETTING: &str = "node.link_slot_poll_ms";
pub const DEFAULT_LINK_SLOT_POLL_MS: u64 = 200;
/// The env pair that hands a job its node's slots, `<slots> <longest wait s> <poll ms>`: the engine's alone, dropped from a
/// submitter's env.
pub const LINK_SLOTS_ENV: &str = "FAB_LINK_SLOTS";

/// How a starting attempt's links are bounded on its node: its CARGO_BUILD_JOBS (node.link_jobs) and its LINK_SLOTS_ENV
/// value (node.link_slots). Neither for one already running, which keeps what it started with.
#[derive(Default)]
struct LinkBounds { jobs: Option<u32>, slots: Option<String> }

/// What a node.link_* setting refuses, as it is loaded (daemon.rs) and as it is set live (server.rs); None: not one of them.
pub(crate) fn validate_link_setting(key: &str, v: &Value) -> Option<Result<(), String>> {
    match key {
        LINK_JOBS_SETTING | LINK_SLOTS_SETTING => Some(crate::daemon::parse_reserve_words::<u32>(key, v).map(|_| ())),
        LINK_SLOT_WAIT_SETTING | LINK_SLOT_POLL_SETTING =>
            Some(v.as_u64().filter(|n| *n >= 1).map(|_| ()).ok_or_else(|| format!("policy.{key} must be a whole number >= 1"))),
        _ => None,
    }
}
/// placement.preempt_max_age_s: a borrower running longer than this is never stopped for a reserve's owner (its progress
/// is worth more than the wait; crate::reserves).
const DEFAULT_PREEMPT_MAX_AGE_S: u64 = 1800;
/// placement.pregate_bump_max_age_s: the train gate (a land job at a reserve priority waiting on the land reserve) may send a normal push-proof pre-gate back to the queue only while that pre-gate's attempt is at most this old; past it the pre-gate gives cores back only by a shrink toward its least (`JobEngine::young_pregate`).
pub const PREGATE_BUMP_MAX_AGE: &str = "placement.pregate_bump_max_age_s";
const DEFAULT_PREGATE_BUMP_MAX_AGE_S: u64 = 120;
/// placement.gate_preempt_max: a job a reserve's owner on one node has sent back to the queue this many times (its
/// record's `SENT_BACK_BY_KEY`) never borrows a reserve for its least on that node again; other nodes still lend to
/// it. A normal pre-gate is sent back this often in all (its preempt_count). Once: a job sent back keeps its place
/// in line, so it is first again at the very cores it was stopped on. 0 is no limit: the job may then take and lose
/// the same cores for ever, but for one with a declared wall (`JobEngine::bump_max`).
const DEFAULT_GATE_PREEMPT_MAX: u64 = 1;
/// How often each node's reserve owners sent the job back to the queue: `{node: times}`.
const SENT_BACK_BY_KEY: &str = "sent_back_by";
/// The mark an attempt carries once its box went away under it (JobEngine::try_lost_node_requeue): `{from, attempt}`.
const LOST_NODE_KEY: &str = "node_lost";
/// placement.refuse_unplaceable (default true): job.submit refuses a strict pin whose least passes its node's threads
/// (JobEngine::unplaceable_cores), or a requirement every node lacks (JobEngine::unplaceable_requires), with
/// PLACEMENT_UNSATISFIABLE, and an ask that waits for a node to come back says which (JobEngine::requires_wait_note); false
/// queues each with no word.
pub const REFUSE_UNPLACEABLE: &str = "placement.refuse_unplaceable";
/// The most cores a job that names none may grow to, read live at submit and preview; p0 and named asks keep the default.
pub const UNASKED_MAX_CORES: &str = "dispatch.unasked_max_cores";
/// The record field holding the ceiling a submit took from UNASKED_MAX_CORES.
const UNASKED_CEILING_KEY: &str = "unasked_max_cores";

/// The cores a job waits to start on, and how long from its queueing (its kind's start_share and start_wait_s, JobEngine::start_width).
#[derive(Clone, Copy)]
struct StartWidth { cores: u32, wait_s: u64, own_least: u32, ask: u32 }

impl StartWidth {
    /// The least a placement asks now: the start width inside the wait, the job's own after it.
    fn least(&self, waited_s: u64) -> u32 { if waited_s < self.wait_s { self.cores } else { self.own_least } }

    /// Says on a placement that the width held the job, or that it started under it.
    fn say(&self, placed: &mut Placement, waited_s: u64) {
        let Self { cores, wait_s, own_least, ask } = *self;
        match &mut placed.decision {
            PlacementDecision::Blocked(b) if waited_s < wait_s => b.reason.push_str(&format!(
                "; its kind starts on at least {cores} of its {ask} cores for {wait_s} s (job.kinds start_share, start_wait_s), then on its own least {own_least}")),
            PlacementDecision::Selected { cores: got, .. } if *got < cores => {
                let said = format!("no node had {cores} of its {ask} cores within {wait_s} s (job.kinds start_share, start_wait_s), so it started on {got}");
                placed.note = Some(placed.note.take().map_or(said.clone(), |n| format!("{n}; {said}")));
            }
            _ => {}
        }
    }
}
/// placement.require_repo_toolchain (default true): a Rust job whose source pins a toolchain (requirements::repo_toolchains)
/// requires `rust_toolchain=CHANNEL` for each, so it places only on a node whose probe measured that toolchain installed; false
/// places it as before.
pub const REQUIRE_REPO_TOOLCHAIN: &str = "placement.require_repo_toolchain";
/// placement.require_test_needs (default true): a job that may run the tests of a package its source's workspace manifest
/// declares needs for (`[workspace.metadata.fab.test_needs]`, requirements::selected_test_needs) requires each, so it places
/// only on a node whose probe measured them; false places it as before.
pub const REQUIRE_TEST_NEEDS: &str = "placement.require_test_needs";
/// job.rustc_ram_temps_min_gb (default 8): a Rust job's debug compiles write their short-lived files (each codegen
/// unit's object, read back once into the rlib or the link and removed seconds later) to the job's RAM tmp, else
/// the sandbox's own RAM /dev/shm, while the node has at least this many GiB of MemAvailable and the job's unit and
/// slice an eighth of their memory bound, both beside 256 MiB for each compile running at once; below it, and with
/// 0 always, they go beside the output in the warm target as rustc puts them. A project turns it off for its own
/// jobs with `ci.rustc_ram_temps` false (project_config::rustc_ram_temps).
pub const RUSTC_RAM_TEMPS: &str = "job.rustc_ram_temps_min_gb";
pub const DEFAULT_RUSTC_RAM_TEMPS_MIN_GB: u64 = 8;
/// The env pair that hands SANDBOX_SH that figure: the engine's alone, dropped from a submitter's env.
pub const RUSTC_RAM_TEMPS_ENV: &str = "FAB_RUSTC_RAM_GB";
fn format_stall_pct(pct: f64) -> String { if pct.fract().abs() < 1e-9 { format!("{pct:.0}%") } else { format!("{pct:.1}%") } }

pub(crate) fn declared_tmp_tmpfs_mb(node: &NodeRecord) -> Option<u64> {
    node.tmp_tmpfs_mb.or_else(|| node.extra.get("capabilities").and_then(|c| c.get("tmp_tmpfs_mb")).and_then(Value::as_u64))
}

pub fn node_stalls(node: &NodeRecord, io_bar: f64, memory_bar: f64) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(io) = node.io_pressure_full_pct.filter(|p| p.is_finite() && *p > io_bar) { out.push(format!("I/O {}", format_stall_pct(io))); }
    if let Some(mem) = node.memory_pressure_full_pct.filter(|p| p.is_finite() && *p > memory_bar) { out.push(format!("memory {}", format_stall_pct(mem))); }
    out
}

/// The bars a stall was judged by, by the settings that hold them: a p0 land gate's own, a kind's that hardly writes, else the shared one.
fn stall_words(io_bar: f64, stall_bar: f64, gate: bool) -> String {
    let own = if gate { "placement.gate_io_pressure_max_pct" } else { crate::write_rate::LIGHT_IO };
    if io_bar == stall_bar && !gate { format!("placement.admit_io_pressure_max_pct {stall_bar}") }
    else { format!("{own} {io_bar} (memory: placement.admit_io_pressure_max_pct {stall_bar})") }
}

/// Joined stall readout for `capacity.read` (e.g. `"I/O 30% and memory 82%"`), or `None` when calm.
pub fn node_stalled_text(node: &NodeRecord, bar: f64) -> Option<String> {
    let stalls = node_stalls(node, bar, bar);
    (!stalls.is_empty()).then(|| stalls.join(" and "))
}

/// The key prefix the release follower gives its build.
pub const RELEASE_BUILD_KEY_PREFIX: &str = "current-follow-";
/// The key prefix a landing gives its own test jobs (fleetd-gates land/next.rs, one key per part of a round).
const LANDING_KEY_PREFIX: &str = "land-";

/// release_follower_build::build submits an ordinary TEST. Its shape is a ranking hint only:
/// neither the caller's key nor its command authorizes a reserve, a stop or a retry.
fn follow_build(kind: Option<&str>, extra: &BTreeMap<String, Value>, artifacts: &[String], command: &[String]) -> bool {
    kind == Some("TEST") && artifacts == ["out"]
        && extra.get("idempotency_key").or_else(|| extra.get("key")).and_then(Value::as_str)
            .is_some_and(|key| key.starts_with(RELEASE_BUILD_KEY_PREFIX))
        && extra.get("compiler_use").and_then(Value::as_str) == Some("rust")
        && kind_identity::family_of(command).as_deref() == Some("cargo build")
}

/// A job's work as its expected finish is learned: its kind (kind_identity::kind_id) and
/// program family (crate::programs::family) within its project and repo (JobEngine::finish_pool reads the kind's walls,
/// else the family's), whether it is a release follow build (`follow_build`, which leans fast), and the wall bound it is
/// cut at (its timeout): a node whose expected finish passes it is no choice while another meets it.
#[derive(Debug, Clone, Copy)]
/// What a job's expected finish is judged against (wave 2 A's wall check): `wall_s` the wall it has left (`JobEngine::wall_left_s`),
/// `bound` when its caller declared that wall (`--wall-min`: a verdict is owed within it of a run's start), `retry` when an
/// attempt of it already ran.
struct FinishOf<'a> { project: &'a str, repo: &'a str, kind: Option<&'a str>, family: Option<&'a str>, tests: Option<&'a str>, follow: bool, wall_s: Option<u64>, bound: bool, retry: bool }

/// What a finish reads of its retained walls (JobEngine::finish_wall_of): JobEngine::median or JobEngine::longest.
type WallOf = fn(Vec<f64>) -> f64;

/// Whose retained walls a job's expected finish reads (JobEngine::finish_pool): its own kind's, or its program family's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WallPool<'a> { Kind(&'a str), Family(&'a str) }

#[derive(Debug, Clone, Copy)]
struct PlacementNeeds<'a> {
    write_bps: Option<u64>,
    /// The I/O stall bar of its own (placement.write_light_io_max_pct), when its kind was measured and hardly writes.
    light_io_bar: Option<f64>,
    scratch_ask: u64, scratch_need: u64, scratch_family: Option<&'a str>,
    /// The scratch need is placement.scratch_unseen_floor's node.expected_disk_gb: the kind has no figure in the book.
    scratch_unseen: bool,
    mem_ask: u64, mem_need: u64, mem_family: Option<&'a str>,
    exclude_key: &'a str, tmp_ask: JobTmpAsk,
    requires: &'a [String], pin_waited_ms: u64,
    /// The nodes the job would rather not run on (`avoid_hosts`, FAB_AVOID_HOSTS): a wish, which yields (place_off_avoided).
    avoid: &'a [String],
    min_core_speed_milli: Option<u32>, floor_hard: bool, waited_s: u64,
    /// How long the job has waited for a calm node (placement.timing_patience_s): since calm_since, never reset by a requeue.
    calm_waited_s: u64,
    /// What its kind needs from a node (crate::job_kinds, `job.kinds`).
    kind: job_kinds::Needs,
    /// Land work (`JobEngine::job_class_of` names a class `fab.land_reserve` keeps cores for): it takes the land reserve,
    /// and its speed floor is the land floor (crate::reserves).
    land_work: bool,
    /// The land reserve is its own (`JobEngine::takes_land_reserve`).
    owns_land: bool,
    /// What its expected finish is learned from (JobEngine::finish_rank); None ranks by the grant's work as before.
    finish: Option<FinishOf<'a>>,
    /// The submit asked a calm node (`placement.quiet`, `fab test --quiet-node`): the calm gate of a land gate
    /// (placement.gate_max_runq_per_core for placement.timing_patience_s) holds for it too, and its outcome is recorded.
    quiet: bool,
    /// Per node, a lease-possible job's scratch need under `scratch_need` (JobEngine::scratch_by_host); a node not in it
    /// pays `scratch_need`.
    scratch_by_host: Option<&'a BTreeMap<String, WarmNeed>>,
    /// Its grant can shrink (`JobEngine::shrinkable`): a reserve may lend it the part above its least.
    elastic: bool,
    /// fab may stop it and requeue it for a reserve's owner (`JobEngine::restartable`): a reserve may lend it its least too.
    restartable: bool,
    /// The nodes that sent it back too often to lend it its least again (`JobEngine::least_not_lent_on`).
    least_not_lent_on: &'a [String],
    /// Explicit job executor (`placement.executor`), if requested by the submitter.
    executor: Option<&'a str>,
    /// The drain generation this job is the return canary of (`fab node return`): only that drain's hold lets it through.
    drain_canary: Option<&'a str>,
    /// Its kind's learned width and why (`JobEngine::learned_width`, placement.learned_claims): an elastic seat ask places
    /// within it (`plan_placement_with_needs_note`); None places within its ask.
    learned: Option<(u32, &'a str)>,
    /// Which side of a strict pin's hold on the node this job is on (`PinSide`), set per node by `place_among`.
    pin: PinSide<'a>,
    /// The job's kind (TEST, BUILD, LAND, ...) and whether it builds Rust: what a light node's profile takes (crate::light_node).
    job_kind: Option<&'a str>,
    rust: bool,
    /// Its ask named no core count, so its most is fab's own default ceiling (`CORES_UNASKED_KEY`): a note never calls that
    /// the job's ask.
    cores_unasked: bool,
    booking: Option<&'a str>,
}

/// What the strict pins waiting past node.pin_patience_s for one node are kept there while they wait: what they START on,
/// their least cores and their hot disk, never their most. `job` and `waited_s` are the first pin's, `pins` how many.
#[derive(Debug)]
struct PinHold { job: String, waited_s: u64, patience_s: u64, pins: u32, cores: u32, disk: u64, asks: Vec<PinAsk> }

/// One held pin's least cores, and what says which reserve of the node it starts on (`PinHold::within`).
#[derive(Debug)]
struct PinAsk { cores: u32, takes_land: bool, takes_booking: bool, project: String }

/// Where a hold's cores sit among what is held on the node already: inside the land reserve, a core booking or a project
/// floor (by its index), and the `rest` beside them all.
#[derive(Default)]
struct PinsWithin { land: u32, booking: u32, floors: Vec<u32>, rest: u32 }

/// The phrase of every refusal a `PinHold` makes (pass_overs::rule_key reads it).
pub(crate) const KEPT_FOR_PIN: &str = "kept for strict pin";

impl PinHold {
    fn for_whom(&self) -> String {
        let more = if self.pins > 1 { format!(" and {} more", self.pins - 1) } else { String::new() };
        format!("{KEPT_FOR_PIN} {}{more}, waiting {} s (node.pin_patience_s {})", self.job, self.waited_s, self.patience_s)
    }
    /// A pin starts on the reserve it owns, so its cores are held there, not a second time beside it: each ask goes to the
    /// one of its reserves with the most left (`land` and `booking` cores held, `floors` by project).
    fn within(&self, land: u32, booking: u32, floors: &[(String, u32)]) -> PinsWithin {
        let mut at = PinsWithin { floors: vec![0; floors.len()], ..PinsWithin::default() };
        for a in &self.asks {
            let mut best: (u32, &mut u32) = (0, &mut at.rest);
            if a.takes_land { let left = land.saturating_sub(at.land); if left > best.0 { best = (left, &mut at.land); } }
            if a.takes_booking {
                let left = booking.saturating_sub(at.booking);
                if left > best.0 { best = (left, &mut at.booking); }
            }
            for ((project, cores), used) in floors.iter().zip(at.floors.iter_mut()) {
                let left = cores.saturating_sub(*used);
                if *project == a.project && left > best.0 { best = (left, used); }
            }
            *best.1 = best.1.saturating_add(a.cores);
        }
        at
    }
    /// The refusal of a job the cores left beside the hold do not fit. No `cores_short`: shrinking running grants for it
    /// would free cores for the pin, not for it.
    fn cores_refusal(&self, host: &str, avail: u32, min: u32, jobs: Vec<String>) -> QueueBlocker {
        QueueBlocker::for_node(format!("{host} has {} cores {}: {avail} free beside them, under ask {min}", self.cores, self.for_whom()), host, min, avail, jobs)
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum PinSide<'a> {
    #[default]
    Neither,
    /// A strict pin past node.pin_patience_s, judged on its own node: work on a reserve's loan there sits in that reserve,
    /// which is already out of its room, so it is not charged for it twice (`JobEngine::on_loan`).
    Aged,
    /// Any job such a pin holds the node from: it starts beside what the hold keeps.
    Beside(&'a PinHold),
}

/// Reserved cores of a node that borrowers hold: their claims, the guaranteed part of those, and what they use of them.
#[derive(Default)]
struct OnLoan { claimed: u32, least: u32, busy: f64 }

impl<'a> PlacementNeeds<'a> {
    fn from_scratch(scratch: u64, elastic: bool) -> Self {
        Self { write_bps: None, light_io_bar: None, scratch_ask: scratch, scratch_need: scratch, scratch_family: None, scratch_unseen: false, mem_ask: 0, mem_need: 0, mem_family: None, exclude_key: "", tmp_ask: JobTmpAsk { scratch_ask_bytes: scratch, ..JobTmpAsk::default() }, min_core_speed_milli: None, floor_hard: false, waited_s: 0, calm_waited_s: 0, requires: &[], avoid: &[], pin_waited_ms: 0, land_work: false, owns_land: false, kind: job_kinds::Needs::OTHER, finish: None, quiet: false, scratch_by_host: None, elastic, restartable: false, least_not_lent_on: &[], executor: None, drain_canary: None, learned: None, pin: PinSide::Neither, job_kind: None, rust: false, cores_unasked: false, booking: None }
    }

    /// The I/O bar above the shared `stall_bar` this work is judged by, if it has one.
    fn light_bar(&self, stall_bar: f64) -> Option<f64> { self.light_io_bar.filter(|b| *b > stall_bar) }

    /// These needs as `host` sees them: the scratch need its warm slot nets (scratch_by_host), else the any-node need.
    fn on_host(self, host: &str) -> Self {
        Self { scratch_need: self.warm_on(host).map_or(self.scratch_need, |w| w.need), ..self }
    }

    /// The warm slot `host`'s need was judged over, None when it pays the any-node figure.
    fn warm_on(&self, host: &str) -> Option<WarmNeed> { self.scratch_by_host?.get(host).copied() }

    /// Whether `host` holds this job to the placement floor (node.min_free_gb + node.expected_disk_gb): only when its
    /// need is the unseen kind's figure and no warm slot measured it there. A measured need is judged by itself, its
    /// keep, the live claims and the land reserve.
    fn meets_floor_on(&self, host: &str) -> bool { self.scratch_unseen && self.warm_on(host).is_none() }
}

// The refusal carries every node's reason and the pass-over rows; a placement is decided once per job per pass.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum PlacementDecision {
    Selected { host: String, cores: u32 },
    Blocked(QueueBlocker),
}

pub(crate) struct GateRoom { pub cores: Option<u32>, pub basis: &'static str, pub busy_per_thread: Option<f64>, pub memory_room_bytes: Option<u64> }

/// CPU admission before any job-specific memory, disk, tmp or write checks.
struct CpuFit {
    free: u32, measured: bool, want_limit: u32, short_reason: Option<String>,
    borrowed: BTreeMap<crate::reserves::Kind, u32>, borrowed_least: bool,
    blocking_jobs: Vec<String>, now: u64, is_reserve: bool,
    booked_mem_gb: u64, booked_mem_resident: u64, booked_mem_owner: Option<String>,
}

/// placement.disk_overflow as fabd ships it: off. A node's overflow volume takes no job until the setting is on, so the
/// first spilled land gate's wall is measured against its timeout before the fleet leans on the slower volume.
pub const DEFAULT_DISK_OVERFLOW: bool = false;
/// The setting a node's overflow volume takes jobs under (fabd.json policy, or a live config.set).
pub const DISK_OVERFLOW: &str = "placement.disk_overflow";
/// The free GiB a node's overflow volume keeps beside the rooms spilled onto it (fabd.json policy, or a live config.set).
pub const DISK_OVERFLOW_KEEP_GB: &str = "placement.disk_overflow_keep_gb";
/// placement.disk_overflow_keep_gb as fabd ships it: the shipped disk policy's alarm_gb for the root and work roles
/// (src/diskdefaults.json), so spilled rooms never fill the volume past the point the node's disk duty alarms. The
/// volume is often a node's root filesystem, which the hot store's own keep (node.min_free_gb) does not size.
pub const DEFAULT_DISK_OVERFLOW_KEEP_GB: u64 = 50;
/// A node's own overflow keep, `<host>=<GiB>` words, over placement.disk_overflow_keep_gb on that node alone; every
/// other node keeps that one.
pub const DISK_OVERFLOW_KEEPS: &str = "placement.disk_overflow_keeps";

/// A job record's mark that its submit named no core count: its `max_cores` is `default_max_cores`, fab's word, not its own.
pub(crate) const CORES_UNASKED_KEY: &str = "cores_unasked";

/// placement.disk_overflow_keeps as it is loaded (daemon.rs) and set live (server.rs). No `*`: that is the default's place.
pub(crate) fn parse_overflow_keeps(v: &Value) -> Result<BTreeMap<String, u64>, String> {
    let words = crate::daemon::parse_reserve_words::<u64>(DISK_OVERFLOW_KEEPS, v)?;
    if words.contains_key(crate::LAND_RESERVE_WILDCARD_HOST) {
        return Err(format!("policy.{DISK_OVERFLOW_KEEPS}: '*' names no node; every node without its own keep keeps {DISK_OVERFLOW_KEEP_GB}"));
    }
    Ok(words)
}

/// What to say of placement.disk_overflow_keeps words whose node this fabd does not have: they would keep nothing. None
/// when each names a node, or `v` is no such list.
pub(crate) fn overflow_keeps_strays<N>(v: &Value, nodes: &BTreeMap<String, N>) -> Option<String> {
    let strays: Vec<String> = parse_overflow_keeps(v).ok()?.into_keys().filter(|h| !nodes.contains_key(h)).collect();
    (!strays.is_empty()).then(|| format!("policy.{DISK_OVERFLOW_KEEPS}: no node is named {} (nodes: {})", strays.join(", "),
        nodes.keys().cloned().collect::<Vec<_>>().join(", ")))
}

/// A node's own idle floor, `<host>=<percent>` words, over placement.admit_idle_floor_pct on that node alone; every other
/// node keeps that one. One node can so be filled further than the rest.
pub const IDLE_FLOOR_PCTS: &str = "placement.admit_idle_floor_pcts";
pub(crate) const IDLE_FLOOR_PCT: &str = "placement.admit_idle_floor_pct";
pub(crate) const OVERCOMMIT_MAX: &str = "placement.admit_overcommit_max";
pub(crate) const PIN_HOLD_OVERCOMMIT: &str = "placement.pin_hold_overcommit";

/// placement.admit_idle_floor_pcts as it is loaded (daemon.rs) and set live (server.rs). No `*`: that is the default's place.
pub(crate) fn parse_idle_floors(v: &Value) -> Result<BTreeMap<String, u32>, String> {
    let words = crate::daemon::parse_reserve_words::<u32>(IDLE_FLOOR_PCTS, v)?;
    if words.contains_key(crate::LAND_RESERVE_WILDCARD_HOST) {
        return Err(format!("policy.{IDLE_FLOOR_PCTS}: '*' names no node; every node without its own floor keeps placement.admit_idle_floor_pct"));
    }
    match words.iter().find(|(_, pct)| **pct > 100) {
        Some((host, pct)) => Err(format!("policy.{IDLE_FLOOR_PCTS}: '{host}={pct}' is no percent from 1 to 100")),
        None => Ok(words),
    }
}

/// placement.overflow_max_fsync_ms: the 4 KiB + fsync p50 over the volume's last OVERFLOW_FSYNC_RECENT samples past which
/// it takes no new room.
pub const OVERFLOW_MAX_FSYNC_MS: &str = "placement.overflow_max_fsync_ms";
pub const DEFAULT_OVERFLOW_MAX_FSYNC_MS: f64 = 20.0;
/// placement.overflow_max_io_full_pct: the node-wide I/O full stall (avg60 %, the probe's io_psi_full_avg60) past which its
/// overflow volume takes no new room. PSI names no device, so this is the node's, read beside the volume's own fsync.
pub const OVERFLOW_MAX_IO_FULL_PCT: &str = "placement.overflow_max_io_full_pct";
pub const DEFAULT_OVERFLOW_MAX_IO_FULL_PCT: f64 = 20.0;
/// Upper bound of the PSI I/O full stall percentage (`0.0..=100.0`).
pub(crate) const MAX_IO_FULL_PCT: f64 = 100.0;
/// placement.overflow_health_file: the disk watch's per-volume 4 KiB + fsync readings, the one meter of that write (fabd
/// adds none): a JSON object keyed `<host>:<mount point>`, each `{"samples": [ms, ...] oldest first, "at": <unix s of
/// the newest>}`. Unset or empty, as shipped: space alone (placement.disk_overflow_keep_gb) admits a spill and no health bar
/// is judged. Set, a file that does not read, or holds no fresh stamped reading of a volume, gives that volume no new room.
pub const OVERFLOW_HEALTH_FILE: &str = "placement.overflow_health_file";
/// placement.overflow_health_max_age_s: a reading older than this is stale, and its volume takes no new room.
pub const OVERFLOW_HEALTH_MAX_AGE_S: &str = "placement.overflow_health_max_age_s";
pub const DEFAULT_OVERFLOW_HEALTH_MAX_AGE_S: u64 = 900;
/// How many of a volume's newest fsync samples its p50 is taken over: one spike on a healthy volume (35-59 ms on a calm
/// root disk) never refuses it, three slow ticks running do.
pub const OVERFLOW_FSYNC_RECENT: usize = 3;

/// The overflow health bars as one placement reads them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OverflowBars { pub fsync_ms: f64, pub io_full_pct: f64, pub file: String, pub max_age_s: u64, pub io_max_age_ms: u64 }

/// The last parsed readings file: its path, its (mtime, length, inode) when read, and what it read as.
type HealthFileCache = Option<(String, Option<(std::time::SystemTime, u64, u64)>, Result<Value, String>)>;
static HEALTH_FILE: Mutex<HealthFileCache> = Mutex::new(None);

/// The readings file at `path`, parsed once per change of its mtime, length, or inode.
fn health_readings(path: &str) -> Result<Value, String> {
    #[cfg(unix)]
    let meta_ino = |m: &std::fs::Metadata| std::os::unix::fs::MetadataExt::ino(m);
    #[cfg(not(unix))]
    let meta_ino = |_m: &std::fs::Metadata| 0u64;
    // fail-open-allow: an unread stamp only skips the cache; the read below carries its own error out, and any error refuses the spill.
    let stamp = std::fs::metadata(path).map_err(|e| e.to_string()).map(|m| (m.modified().ok(), m.len(), meta_ino(&m)));
    let mut cache = HEALTH_FILE.lock().unwrap_or_else(|e| e.into_inner());
    if let (Some((p, Some(seen), doc)), Ok((Some(mtime), len, ino))) = (cache.as_ref(), &stamp) {
        if p == path && *seen == (*mtime, *len, *ino) { return doc.clone(); }
    }
    // fail-open-allow: the error is carried out, and the caller refuses the spill on it.
    let doc = std::fs::read(path).map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string()))
        .and_then(|v| if v.is_object() { Ok(v) } else { Err("not a JSON object".to_owned()) });
    let seen = stamp.ok().and_then(|(m, l, i)| m.map(|m| (m, l, i)));
    *cache = Some((path.to_owned(), seen, doc.clone()));
    doc
}

/// Nearest-rank p50 (the disk watch's own statistic) of finite samples.
fn p50(samples: &[f64]) -> Option<f64> {
    let mut s: Vec<f64> = samples.iter().copied().filter(|x| x.is_finite()).collect();
    if s.is_empty() { return None; }
    s.sort_by(f64::total_cmp);
    Some(s[s.len().div_ceil(2) - 1])
}

/// Whether `host`'s overflow volume (`work`: its WORK_DISK_KEY record) may take a NEW room now: Ok, or why not, naming the
/// reading and the setting. With no readings file set (OVERFLOW_HEALTH_FILE) health is not judged and space alone decides, as
/// the caller already did. With one, the node-wide I/O stall (`host_io`: HOST_IO_FULL_KEY) must be fresh within `io_max_age_ms`
/// (fabd's reading_max_age_ms) and at or under its bar; the volume's 4 KiB + fsync p50 over its newest
/// OVERFLOW_FSYNC_RECENT samples in the readings file, stamped within max_age_s, at or under its. A missing or stale
/// reading of either takes no new room.
pub(crate) fn overflow_health(bars: &OverflowBars, host: &str, work: Option<&Value>, host_io: Option<&Value>, now_ms: u64) -> Result<(), String> {
    if bars.file.is_empty() { return Ok(()); }
    let io_bar = bars.io_full_pct;
    match host_io.and_then(|v| Some((v.get("pct")?.as_f64()?, v.get("at_ms")?.as_u64()?))) {
        None => return Err(format!("its node-wide I/O full stall is unread, so placement.overflow_max_io_full_pct {io_bar} cannot be judged")),
        Some((_, at)) if bars.io_max_age_ms > 0 && now_ms.saturating_sub(at) > bars.io_max_age_ms => return Err(format!(
            "its node-wide I/O full stall reading is stale ({} ms old, past reading_max_age_ms {}), so placement.overflow_max_io_full_pct {io_bar} cannot be judged",
            now_ms.saturating_sub(at), bars.io_max_age_ms)),
        Some((p, _)) if !p.is_finite() || p < 0.0 || p > io_bar => return Err(format!("its node-wide I/O full stall avg60 {p}% is past placement.overflow_max_io_full_pct {io_bar}")),
        Some(_) => {}
    }
    let fsync_bar = bars.fsync_ms;
    let Some(mount) = work.and_then(|w| w.get("mount")).and_then(Value::as_str) else {
        return Err(format!("its mount point is unread, so no 4 KiB + fsync reading in placement.overflow_health_file {} names it", bars.file));
    };
    let key = format!("{host}:{mount}");
    let doc = health_readings(&bars.file).map_err(|e| format!("placement.overflow_health_file {} does not read ({e}), so its 4 KiB + fsync is unread", bars.file))?;
    let Some(entry) = doc.get(&key) else {
        return Err(format!("placement.overflow_health_file {} holds no 4 KiB + fsync reading of {key}", bars.file));
    };
    let now_s = now_ms / 1000;
    let max_age = bars.max_age_s;
    match entry.get("at").and_then(Value::as_u64) {
        None => return Err(format!("its 4 KiB + fsync reading ({key} in {}) says no time it was taken, so it reads stale", bars.file)),
        Some(at) if now_s.saturating_sub(at) > max_age => return Err(format!(
            "its 4 KiB + fsync reading ({key} in {}) is stale: taken {} s ago, past placement.overflow_health_max_age_s {max_age}", bars.file, now_s.saturating_sub(at))),
        Some(_) => {}
    }
    let Some(arr) = entry.get("samples").and_then(Value::as_array) else {
        return Err(format!("its 4 KiB + fsync reading ({key} in {}) holds no samples", bars.file));
    };
    let raw_recent = &arr[arr.len().saturating_sub(OVERFLOW_FSYNC_RECENT)..];
    let mut recent = Vec::with_capacity(raw_recent.len());
    for v in raw_recent {
        let Some(ms) = v.as_f64().filter(|x| x.is_finite() && *x >= 0.0) else {
            return Err(format!("its 4 KiB + fsync reading ({key} in {}) holds an unreadable or negative sample", bars.file));
        };
        recent.push(ms);
    }
    let Some(mid) = p50(&recent) else {
        return Err(format!("its 4 KiB + fsync reading ({key} in {}) holds no samples", bars.file));
    };
    if mid > fsync_bar {
        return Err(format!("its 4 KiB + fsync p50 over its last {} samples ({key}) is {mid} ms, past placement.overflow_max_fsync_ms {fsync_bar}", recent.len()));
    }
    Ok(())
}

/// What config.set holds for `key` now, else what fabd started with (`started`).
fn live_in<'a>(started: &'a BTreeMap<String, Value>, snap: &'a StoreSnapshot, key: &str) -> Option<&'a Value> {
    snap.settings.get(key).or_else(|| started.get(key))
}

/// The overflow health bars as they stand now (live config.set over fabd.json, else as shipped).
fn overflow_bars(started: &BTreeMap<String, Value>, io_max_age_ms: u64, snap: &StoreSnapshot) -> OverflowBars {
    let live = |k: &str| live_in(started, snap, k);
    let f = |k: &str, d: f64| live(k).and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(d);
    OverflowBars {
        fsync_ms: f(OVERFLOW_MAX_FSYNC_MS, DEFAULT_OVERFLOW_MAX_FSYNC_MS),
        io_full_pct: f(OVERFLOW_MAX_IO_FULL_PCT, DEFAULT_OVERFLOW_MAX_IO_FULL_PCT),
        file: live(OVERFLOW_HEALTH_FILE).and_then(Value::as_str).unwrap_or("").to_owned(),
        max_age_s: live(OVERFLOW_HEALTH_MAX_AGE_S).and_then(Value::as_u64).unwrap_or(DEFAULT_OVERFLOW_HEALTH_MAX_AGE_S),
        io_max_age_ms,
    }
}

/// The GiB `host`'s overflow volume keeps free: its own placement.disk_overflow_keeps word, else
/// placement.disk_overflow_keep_gb.
fn overflow_keep_gb(started: &BTreeMap<String, Value>, snap: &StoreSnapshot, host: &str) -> u64 {
    live_in(started, snap, DISK_OVERFLOW_KEEPS).and_then(|v| parse_overflow_keeps(v).ok()).and_then(|keeps| keeps.get(host).copied())
        .or_else(|| live_in(started, snap, DISK_OVERFLOW_KEEP_GB).and_then(Value::as_u64))
        .unwrap_or(DEFAULT_DISK_OVERFLOW_KEEP_GB)
}

/// The MiB `node`'s overflow volume keeps free of a cache folder its gc pass would move there, by the rules a spilled room
/// goes by: None while placement.disk_overflow is off or the volume's health takes nothing new.
pub(crate) fn overflow_lent_keep_mb(started: &BTreeMap<String, Value>, io_max_age_ms: u64, snap: &StoreSnapshot, node: &NodeRecord, now_ms: u64) -> Option<u64> {
    let on = live_in(started, snap, DISK_OVERFLOW).and_then(Value::as_bool).unwrap_or(DEFAULT_DISK_OVERFLOW);
    let calm = || overflow_health(&overflow_bars(started, io_max_age_ms, snap), &node.host,
        node.extra.get(crate::probe::WORK_DISK_KEY), node.extra.get(crate::probe::HOST_IO_FULL_KEY), now_ms).is_ok();
    (on && calm()).then(|| overflow_keep_gb(started, snap, &node.host).saturating_mul(1024))
}

/// A job record's scratch volume for one attempt (`{"attempt": <id>, "volume": "overflow", "target": <SpillTarget>}`),
/// stamped when placement admits it on its node's overflow volume (`overflow_spill`); absent, its room is on the hot
/// store. The runner makes the room there (node_runner INTERNAL_SCRATCH_VOLUME_ENV), and each volume is charged only its
/// own jobs' claims (and the hot store a spilled land gate's slot growth in place, SpillTarget::InPlace).
pub(crate) const SCRATCH_VOLUME_KEY: &str = "scratch_volume";

/// Which of its node's volumes holds a live job's room, so each is charged only its own claims (`disk_claims_summary`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScratchVolume { Hot, Overflow }

impl ScratchVolume {
    /// The volume `job`'s `attempt` was placed on: Overflow only when its stamp names that attempt.
    fn of_attempt(job: &JobRecord, attempt: Option<&str>) -> Self {
        let tag = job.extra.get(SCRATCH_VOLUME_KEY);
        let on = tag.and_then(|t| t.get("volume")).and_then(Value::as_str) == Some("overflow")
            && attempt.is_some_and(|a| tag.and_then(|t| t.get("attempt")).and_then(Value::as_str) == Some(a));
        if on { Self::Overflow } else { Self::Hot }
    }

    /// The volume `job`'s current attempt holds its room on.
    fn of(job: &JobRecord) -> Self { Self::of_attempt(job, job.current_attempt_id.as_deref()) }

    /// Stamp (or clear) the volume `attempt` of `job` was placed on, and a spilled attempt's target arm.
    fn stamp(job: &mut JobRecord, attempt: &str, spill: Option<SpillTarget>) {
        match spill {
            Some(target) => {
                let mut doc = target.doc();
                doc["attempt"] = json!(attempt);
                doc["volume"] = json!("overflow");
                job.extra.insert(SCRATCH_VOLUME_KEY.to_owned(), doc);
            }
            None => { job.extra.remove(SCRATCH_VOLUME_KEY); }
        }
    }

    /// The target arm of `job`'s spilled `attempt`; None when that attempt's room is on the hot store.
    fn target_of_attempt(job: &JobRecord, attempt: Option<&str>) -> Option<SpillTarget> {
        (Self::of_attempt(job, attempt) == Self::Overflow).then(|| SpillTarget::read(&job.extra[SCRATCH_VOLUME_KEY]))
    }

    /// The hot store's live claim for a spilled job: its placed in-place refill (`SpillTarget::InPlace`, `Idle`), raised if a
    /// coherent probe shows its leased hot slot shrank below what it leased (`SlotTerms::need`'s refill rule) or grew by more
    /// than that: as much again as it grew, by no more than `most` (as `charged_disk` raises a job's whose room is there). Else 0.
    fn hot_claim(job: &JobRecord, slot_now: Option<&crate::probe::SlotNow>, most: u64) -> u64 {
        let current = job.current_attempt_id.as_deref();
        let Some(SpillTarget::InPlace { hot_bytes, .. } | SpillTarget::Idle { hot_bytes, .. }) = Self::target_of_attempt(job, current) else { return 0 };
        let lease = job.extra.get(SLOT_LEASE_KEY).and_then(|v| serde_json::from_value::<SlotLease>(v.clone()).ok())
            .filter(|l| current == Some(l.attempt.as_str()));
        let held = lease.as_ref().and(current).and_then(|att| slot_now?.slots.get(att).copied());
        match (lease, held) {
            (Some(l), Some(now)) => {
                hot_bytes.max(l.terms.slot_bytes(l.lease_bytes, now)).max(now.saturating_sub(l.lease_bytes).min(most))
            }
            _ => hot_bytes,
        }
    }
}

/// Whether the node's overflow volume takes a job its hot tier refuses (placement.disk_overflow): the setting is on, the hot store still has its keep free (`hot_keep`: node.min_free_gb + storage.admission_reserve_bytes; a hot store under it is short for what lives there beside the rooms, whatever another volume holds), and the overflow's own free bytes hold `required` (the job's cold need, the claims of the jobs already there and the volume's own keep, placement.disk_overflow_keeps or placement.disk_overflow_keep_gb).
fn overflow_spill(on: bool, hot_free: u64, hot_keep: u64, required: u64, overflow_free: Option<u64>) -> bool {
    on && hot_free >= hot_keep && overflow_free.is_some_and(|free| free >= required)
}

/// One candidate's grant and what the job's note says when it is below its ask; `borrowed`: the cores of it reserves lent
/// (crate::reserves), by kind, and whether its least is among them (then only a stop gives them back).
#[derive(Clone)]
/// `spill`: its room goes on the node's overflow volume, the hot tier having refused it on these figures (`overflow_spill`);
/// `hot_spare`: what the hot store has free past its keep, live claims, the land reserve this job may not take and pin hold
/// then (`None` when in deficit);
/// `tmp`: where its temp files go there (crate::job_tmp).
struct NodeFit { write_headroom: u64, cores: u32, short_reason: Option<String>, borrowed: BTreeMap<crate::reserves::Kind, u32>, borrowed_least: bool, spill: Option<spill_target::HotRefused>, hot_spare: Option<u64>, tmp: crate::job_tmp::JobTmp }

/// One placement: its decision, the note it says beside it, and (when the calm gate held for the job: a land gate with a
/// speed floor, or a `placement.quiet` ask) the gate's outcome on the chosen node, recorded on the job and its attempt.
#[derive(Debug, Clone)]
/// `borrow`: the cores of the grant reserves lent, by kind, and whether its least is among them (crate::reserves).
/// `spill`: the chosen node's overflow volume holds its room (`NodeFit::spill`, SCRATCH_VOLUME_KEY), `hot_spare` its hot store's.
struct Placement { decision: PlacementDecision, note: Option<String>, calm: Option<crate::gate_calm::CalmResult>, borrow: Option<(BTreeMap<crate::reserves::Kind, u32>, bool)>, spill: Option<spill_target::HotRefused>, hot_spare: Option<u64>, tmp: crate::job_tmp::JobTmp }

impl Placement {
    fn blocked(blocker: QueueBlocker) -> Self { Self { decision: PlacementDecision::Blocked(blocker), note: None, calm: None, borrow: None, spill: None, hot_spare: None, tmp: Default::default() } }

    fn selected(host: String, fit: NodeFit, note: Option<String>, calm: Option<crate::gate_calm::CalmResult>) -> Self {
        let NodeFit { cores, short_reason, borrowed, borrowed_least, spill, hot_spare, tmp, .. } = fit;
        let lent = (!borrowed.is_empty()).then(|| {
            let words: Vec<String> = borrowed.iter().map(|(k, n)| format!("{n} of its {} reserve", k.word())).collect();
            format!("{host} lent it {} (crate::reserves: it gives them back when their owner wakes{})", words.join(", "),
                if borrowed_least { ", stopped and requeued if a shrink cannot" } else { ", shrinking toward its least" })
        });
        let spilled = spill.map(|_| format!("its room goes on {host}'s overflow volume: its hot store cannot hold it (placement.disk_overflow)"));
        let note = [note, short_reason, lent, spilled].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
        let borrow = (!borrowed.is_empty()).then_some((borrowed, borrowed_least));
        Self { decision: PlacementDecision::Selected { host, cores }, note, calm, borrow, spill, hot_spare, tmp }
    }

    /// A pin or the local fallback places without the calm gate: a quiet ask placed so is recorded unmeasured.
    fn ungated(host: String, fit: NodeFit, needs: &PlacementNeeds<'_>) -> Self {
        let calm = needs.quiet.then(|| crate::gate_calm::CalmResult::ungated(&host, needs.calm_waited_s));
        Self::selected(host, fit, None, calm)
    }
}

/// The reason an attempt the executor stopped past its timeout ends with (`JobEngine::try_overrun_requeue`).
pub const OVERRUN_REASON: &str = "overrun_timeout";
/// `JobEngine::recover_orphans`: why a job the last process left reads as it does after a restart.
pub const RESTART_PRIOR_ATTEMPT_REASON: &str = "restart_prior_attempt_unseen: a prior daemon placed this job and fabd can neither read nor stop its attempt; job.reconcile requeues it once that process is gone";
pub const RESTART_PRIOR_STOPPED_REASON: &str = "restart_prior_attempt_stopped: a prior daemon placed this job and fabd stopped its attempt at startup; claim freed for job.reconcile";
pub const RESTART_STOP_UNCONFIRMED_REASON: &str = "restart_stop_unconfirmed: fabd could not confirm the previous attempt stopped on its node; claim kept until job.cancel or job.reconcile";
pub const RESTART_WITHDRAWN_REASON: &str = "restart_withdrawn: fabd restarted before this attempt launched; back in the queue";
pub const RESTART_REQUEUED_REASON: &str = "restart_requeued: fabd restarted and its attempt ended with it (job.restart_requeue)";
pub const RESTART_UNKNOWN_REASON: &str = "restart_unknown: fabd restarted and its attempt ended with it; job.restart_requeue is off, so job.reconcile requeues it";
pub const RESTART_CANCELLED_REASON: &str = "restart_cancelled: fabd restarted while its cancel was asked; its attempt ended with that process";
/// The attempt record's count of restarts that re-adopted it (`JobEngine::recover_orphans`, `Executor::adopt_attempt`).
pub const RESTART_ADOPTED_KEY: &str = "restart_adopted";

pub fn restart_may_adopt(job: &JobRecord) -> bool {
    job.state == JobState::Running && job.current_attempt_id.is_some() && !job.extra.contains_key("prior_effect_key")
}

/// A job a restart costs nothing: one it may adopt (`restart_may_adopt`) whose attempt runs under a node executor,
/// which keeps a lost session's attempt node.lifeline_adopt_grace_s for the restarted fabd to re-adopt on the same
/// attempt. A local attempt ends with fabd's own unit (`probe_persisted_attempt` answers Unsupported for it), and a
/// record with no executor is not counted as kept. A fabd-node pass holds a restart only for the jobs this is false
/// for. The land class a job's record names, whatever the policy: `land` (the land queue's train gate,
/// land_priority, or the land work its record marks LAND) or `gate-authority` (a land-authority gate); None for
/// every other job. The engine's reserve classes start from it (`JobEngine::class_under`), and a fabd-node pass
/// never restarts fabd under one (fabd_node.rs `land_gates`).
pub fn land_gate_class(land_priority: bool, extra: &BTreeMap<String, Value>) -> Option<&'static str> {
    if land_priority || extra.get("kind").and_then(Value::as_str) == Some("LAND") { return Some("land"); }
    (extra.get("gate").and_then(|g| g.get("class")).and_then(Value::as_str) == Some("land-authority")).then_some("gate-authority")
}

pub fn restart_keeps(job: &JobRecord) -> bool {
    restart_may_adopt(job)
        && job.extra.get("executor").and_then(Value::as_str).is_some_and(|e| !e.is_empty() && !matches!(e, "local" | "local-process"))
}
/// `JobEngine::recover_orphans`: the reason on an attempt record a restart wrote back for an attempt it re-adopted from its node with no record in the store.
pub const RESTART_REGAINED_REASON: &str = "restart_regained: fabd re-adopted this attempt from its node with no record in its store; the actual start is unknown, so started_ms is the first recovery time";
/// A job's ended attempts, oldest first (`JobEngine::record_attempt_end`): `{attempt, node, reason, exit_code, ended_ms}` each,
/// on the job record `job.get` answers, so why an earlier attempt ended (a restart, a lost lifeline, its exit) stays
/// readable after the job moved on to another; an attempt record need not outlive a restart.
pub const ATTEMPT_HISTORY_KEY: &str = "attempt_history";
/// `job.attempt_history_max`: the newest ended attempts a job keeps in its history.
pub const DEFAULT_ATTEMPT_HISTORY_MAX: usize = 20;

/// How much of an ended attempt's log fabd reads for what it says.
const LOG_END_BYTES: usize = 65_536;

pub(crate) fn read_log_tail(path: &str, max_bytes: usize) -> Vec<u8> {
    // fail-open-allow: reading own attempt log tail to inspect for ENOSPC/SIGBUS or a red under exit 0
    let Ok(mut f) = File::open(path) else { return Vec::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max_bytes as u64 { let _ = f.seek(SeekFrom::Start(len - max_bytes as u64)); }
    let mut buf = Vec::new();
    let _ = f.take(max_bytes as u64).read_to_end(&mut buf);
    buf
}

/// The waits before an attempt's end the store refused is written again (`JobEngine::write_end_again`).
const END_WRITE_AGAIN_MS: [u64; 5] = [200, 500, 1_000, 2_000, 4_000];

/// A grow's cores as the store claimed them before its node was asked, and what the job held before (`JobEngine::claim_grow`).
struct ClaimedGrow { attempt: Option<String>, held: u32, cores: u32, extra: [(&'static str, Option<Value>); 3] }

/// One job's resize while its node is asked (`JobEngine::one_move`); its end lets the next one go.
struct OneMove<'a> { moving: &'a (Mutex<BTreeSet<String>>, Condvar), job: String }

impl Drop for OneMove<'_> {
    fn drop(&mut self) {
        self.moving.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.job);
        self.moving.1.notify_all();
    }
}

/// What a dispatched attempt's launch registration decided (`JobEngine::register_launch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launch {
    /// Run the command (or record the failed prepare as the attempt's failure).
    Run,
    /// No launch: the attempt ended unlaunched and nothing runs.
    Withdrawn,
}

// ---------------------------------------------------------------------------
// Executor trait + LocalProcessExecutor
// ---------------------------------------------------------------------------

pub fn core_speed_env(milli: u32) -> String {
    format!("{}", f64::from(milli) / 1000.0)
}

#[derive(Debug, Clone)]
pub struct ExecutionRequest {
    pub job_id: String,
    pub attempt_id: String,
    pub host: String,
    pub cores: u32,
    pub command: Vec<String>,
    pub workdir: Option<String>,
    pub source_bare_dir: Option<PathBuf>,
    pub tip: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_secs: Option<u64>,
    pub memory_props: Vec<String>,
    pub cpu_claim: CpuClaim,
    pub cargo_target: CargoTarget,
    /// Staged job input `(project, sha256)` for remote `$FAB_INPUT_DIR` materialization.
    pub input: Option<(String, String)>,
    pub artifacts: Vec<String>,
}

/// The engine's committed absolute wall for this attempt, including raises since dispatch.
pub type WallLookup = Arc<dyn Fn(&ExecutionRequest) -> Option<u64> + Send + Sync>;

impl ExecutionRequest {
    /// Read the exact deadline at launch and when it would expire, not on every poll. Never call
    /// under an active-child lock: a combined resize takes the store lock before the child lock.
    pub(crate) fn wall_expired<'a>(&'a self, lookup: Option<&'a WallLookup>, default_s: u64) -> impl FnMut() -> bool + 'a {
        let read = move || lookup.and_then(|f| f(self));
        let mut by = read().unwrap_or_else(|| now_ms().saturating_add(self.timeout_secs.unwrap_or(default_s).max(1).saturating_mul(1000)));
        move || {
            if now_ms() < by { return false; }
            if let Some(raised) = read() { by = raised; }
            now_ms() >= by
        }
    }
}

pub const GATE_WEIGHT_CLASSES: [&str; 5] = ["land", "gate-authority", "keeper", "push-proof", "p0"];

/// What a node job's scope is weighed by on its node (node_runner job.cpu_weight_by_claim,
/// job.cpu_weight_class_factor). Admission counts a running job's guaranteed claim (JobEngine::guaranteed_of), not
/// its grant: an elastic grant is a ceiling it may burst to while its node has idle cores, and only its least is
/// held for it. A CPUWeight from the grant gave a 1..64 elastic job at its 64-core ceiling 6400 beside a 40-core p0
/// exact gate's 4000, so on a node bursting past its threads the gate lost its granted cores to work admitted on
/// its least.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuClaim {
    pub class: String,
    /// An elastic grant's guaranteed least (JobEngine::elastic_least): its scope's weight follows this, not the grant.
    /// None: the grant is held whole (a gate, quiet work, an exact or fixed ask), so the weight follows the grant.
    pub least: Option<u32>,
    /// An elastic grant's ask, the most it may be given: the cap of a scope that may not burst follows this, not the grant.
    pub most: Option<u32>,
}

impl CpuClaim {
    pub fn gate(&self) -> bool {
        GATE_WEIGHT_CLASSES.contains(&self.class.as_str())
    }

    /// A claim of `class` held whole (no elastic least), for callers that build a request by hand.
    pub fn of_class(class: &str) -> Self {
        Self { class: class.to_owned(), least: None, most: None }
    }
}

/// A start the node's CPU reading saw but that has not ramped yet (JobEngine::ramp_of, job.kinds ramp_s).
#[derive(Debug, Clone, PartialEq)]
struct Ramp {
    job_id: String,
    grant: u32,
    /// Cores its own latest readings show it using; None while its monitor has read no interval of it.
    read: Option<f64>,
    /// Seconds from its start to the node's reading.
    age_s: f64,
    /// The share of its grant its kind's runs say to keep it at that age (crate::start_use), None with too few of them.
    kept: Option<f64>,
    /// What it counts on the measured side: grant x exp(-age_s / ramp_s) unread, else grant x `kept` (whole without) - read.
    cores: f64,
}

/// The refusal's clause for `ramps`: empty when none, else their total and the jobs, most first (at most three named).
fn ramp_words(ramps: &[Ramp]) -> String {
    if ramps.is_empty() { return String::new(); }
    let total: f64 = ramps.iter().map(|r| r.cores).sum();
    let named: Vec<String> = ramps.iter().take(3).map(|r| {
        let read = r.read.map_or_else(|| "none read".to_owned(), |c| format!("{c:.1} read"));
        let kept = r.kept.map_or_else(String::new, |k| format!(", kept {:.0}% of its grant by its kind's runs", k * 100.0));
        format!("{} {:.1} of its {}-core grant ({read} {:.0} s after its start{kept})", r.job_id, r.cores, r.grant, r.age_s)
    }).collect();
    let more = if ramps.len() > 3 { format!(" and {} more", ramps.len() - 3) } else { String::new() };
    format!(", {total:.1} ramping ({}{more}; job.kinds ramp_s)", named.join(", "))
}

/// What a node's fab jobs give back of its CPU reading (JobEngine::burst_given_back).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct BurstBack {
    /// Cores they run past their grants.
    cores: f64,
    /// Of those, at most what a shrink took from a grant (its placed width less its width now): a waiter's reclaim credit
    /// (JobEngine::reclaimed_for) already holds these.
    shrunk: f64,
}

const DEFAULT_LEASED_SLOT_FRESH_S: u64 = 3600;
const DEFAULT_NODE_GC_TIMEOUT_S: u64 = 1800;
/// `placement.slot_idle_probe` (default on): a waiting job's warm need reads each idle slot as the node probe read it
/// (`probe::SlotNow::idle`), so neither a fabd restart nor a slot's age voids what the node still holds, and a slot a gc pass
/// reaped is cold at once (JobEngine::scratch_by_host). Off: the book's last exits alone, under placement.leased_slot_fresh_s,
/// the node's last gc pass and this fabd's start + node.gc_timeout_s.
pub(crate) const SLOT_IDLE_PROBE: &str = "placement.slot_idle_probe";
const DEFAULT_SLOT_IDLE_PROBE: bool = true;
pub const SCRATCH_SEED_FILE: &str = "placement.scratch_seed_file";
/// A job record's scratch book key (kind_identity::kind_of's id), stamped at submit and by rebook_queued.
pub const KIND_ID_KEY: &str = "kind_id";

/// The job record key of `ScratchNeed::cold_build`, when it is over the job's need.
/// A job record's mark that its program's last runs started no cargo (ScratchBook::starts_no_cargo): it leases no warm slot. If
/// it does start cargo it builds in its room, and that run says so for the next.
const NO_CARGO_KEY: &str = "starts_no_cargo";
const COLD_BUILD_KEY: &str = "scratch_cold_build_bytes";

/// A job's scratch need as the book reads it (JobEngine::scratch_need_for). `cold_build`: a room plus a whole slot, by its
/// kind's or its family's runs; past `need` when that is learned from builds from nothing (`ScratchBook::net_scratch`).
/// What a job writes over a warm slot, or refills of it, is capped by `cold_build`, never by the learned need. `ask`: the ask
/// in force, no more than its kind's own runs wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScratchNeed { ask: u64, need: u64, family: Option<String>, unseen: bool, cold_build: u64 }

/// What `fab.land_disk_reserve_gb` holds on one node (JobEngine::land_disk_reserve_on): `bytes` held, the setting's
/// `ceiling`, half the disk above the floor, and the scratch book's land-class figure with its kind, when it has one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LandDiskReserve { bytes: u64, ceiling: u64, half_above_floor: u64, book: Option<(u64, String)> }

impl LandDiskReserve {
    /// Where the figure came from, as a land_disk_reserve refusal names it.
    fn words(&self) -> String {
        let gib = |b: u64| b.div_ceil(crate::BYTES_PER_GIB);
        let ceiling = gib(self.ceiling);
        let mut words = match &self.book {
            Some((b, kind)) if *b <= self.ceiling => format!("land kind `{kind}`'s {} GiB scratch need in the scratch book, under fab.land_disk_reserve_gb {ceiling}", gib(*b)),
            Some((b, kind)) => format!("fab.land_disk_reserve_gb {ceiling}, under land kind `{kind}`'s {} GiB scratch need in the scratch book", gib(*b)),
            None => format!("fab.land_disk_reserve_gb {ceiling}: the scratch book has no land-class figure"),
        };
        let want = self.book.as_ref().map_or(self.ceiling, |(b, _)| (*b).min(self.ceiling));
        if self.bytes < want { words.push_str(&format!(", capped at half the disk above the floor, {} GiB", gib(self.half_above_floor))); }
        words
    }
}
pub const DEFAULT_SCRATCH_SEED_FILE: &str = "resource-use.json";
/// `placement.scratch_unseen_floor` (default on): a kind the scratch book has no figure for is charged
/// node.expected_disk_gb when its ask is less (ScratchBook::knows_scratch); off charges its ask.
pub const SCRATCH_UNSEEN_FLOOR: &str = "placement.scratch_unseen_floor";
pub const DEFAULT_SCRATCH_UNSEEN_FLOOR: bool = true;
pub const SCRATCH_ASK_STANDS: &str = "placement.scratch_ask_stands";
pub const DEFAULT_SCRATCH_ASK_STANDS: bool = true;
/// A memory ask the submitter stated (`--memory-gb`, the request's resources.memory_bytes) stands over its program
/// family's p90 when its kind's own runs do not measure it; only the kind's own readings may raise it.
pub const MEMORY_ASK_STANDS: &str = "placement.memory_ask_stands";
pub const DEFAULT_MEMORY_ASK_STANDS: bool = true;

/// `placement.disk_claim_measured`: what a running job is charged follows what it is read to grow to
/// (JobEngine::growth_charge): up at once when it outgrew its claim, down once its readings settle. Off: it stands
/// as placed to the job's end, less what it wrote, and is 0 past that.
pub(crate) const MEASURED_CLAIM: &str = "placement.disk_claim_measured";
const DEFAULT_MEASURED_CLAIM: bool = true;
pub(crate) const CLAIM_SETTLE: &str = "placement.disk_claim_settle_s";
pub(crate) const CLAIM_GROWTH: &str = "placement.disk_claim_growth";
pub(crate) const CREDITS_WRITTEN: &str = "placement.disk_claim_credits_written";
const DEFAULT_CREDITS_WRITTEN: bool = true;
/// `placement.disk_claim_credits_leases`: a leased job with no measured run of its own kind is charged its warm
/// terms less what its room holds and its slot grew past the lease, and a lease the scratch book has no warm terms
/// for is charged a build from nothing less what its slot holds (JobEngine::unpaid_disk, record_slot_lease). Off:
/// the first is charged its terms whole, the second as placed.
pub(crate) const CREDITS_LEASES: &str = "placement.disk_claim_credits_leases";
const DEFAULT_CREDITS_LEASES: bool = true;
const DEFAULT_CLAIM_SETTLE_S: u64 = 120;
const DEFAULT_CLAIM_GROWTH: f64 = 2.0;
/// The most, in GiB, a running job is charged past what it was read to hold: placement.disk_claim_growth doubles a
/// small peak, and past this many GiB a large one is charged no more on top. 0 (as shipped): no such bound.
pub(crate) const CLAIM_GROWTH_MAX_GB: &str = "placement.disk_claim_growth_max_gb";

pub(crate) const LEARNED_CLAIMS: &str = "placement.learned_claims";
pub(crate) const LEARNED_CLAIM_MARGIN_CORES: &str = "placement.learned_claim_margin_cores";
pub(crate) const LEARNED_CLAIM_PRIOR_RUNS: &str = "placement.learned_claim_prior_runs";
pub(crate) const LEARNED_CLAIM_PRIOR_FRESH_S: &str = "placement.learned_claim_prior_fresh_s";
const DEFAULT_LEARNED_CLAIMS: bool = false;
pub(crate) const LEARNED_CLAIMS_LAND: &str = "placement.learned_claims_land";
const DEFAULT_LEARNED_CLAIMS_LAND: bool = true;
/// `placement.learn_by_tests` (default off): a cargo test whose kind has too few runs reads those of the same crates, whole or by
/// name (reds_first::tests_of), for its finish and its width before those of every cargo test. Replayed over a day, 3,603 such
/// jobs: the expected finish was off by 1.47 times in the middle against 1.62.
pub(crate) const LEARN_BY_TESTS: &str = "placement.learn_by_tests";
const DEFAULT_LEARN_BY_TESTS: bool = false;
const TESTS_KEY: &str = "tests_of";
const DEFAULT_LEARNED_CLAIM_MARGIN_CORES: u64 = 1;
const DEFAULT_LEARNED_CLAIM_PRIOR_RUNS: u64 = 0;
pub(crate) const DEFAULT_LEARNED_CLAIM_PRIOR_FRESH_S: u64 = 21_600;

pub(crate) fn validate_learned_claim_setting(key: &str, v: &Value) -> Result<(), String> {
    let expected = match key {
        LEARNED_CLAIMS | LEARNED_CLAIMS_LAND | LEARN_BY_TESTS if !v.is_boolean() => "true or false",
        LEARNED_CLAIM_MARGIN_CORES | LEARNED_CLAIM_PRIOR_RUNS if v.as_u64().is_none() => "a whole number >= 0",
        LEARNED_CLAIM_PRIOR_FRESH_S if v.as_u64().is_none_or(|n| n == 0) => "a whole number of seconds >= 1",
        _ => return Ok(()),
    };
    Err(format!("policy.{key} must be {expected}"))
}

pub(crate) fn validate_claim_setting(key: &str, v: &Value) -> Result<(), String> {
    let expected = match key {
        MEASURED_CLAIM | CREDITS_WRITTEN | CREDITS_LEASES if !v.is_boolean() => "true or false",
        CLAIM_GROWTH_MAX_GB if v.as_u64().is_none_or(|n| n > 100_000) => "whole GiB from 0 to 100000",
        CLAIM_SETTLE if v.as_u64().is_none_or(|n| n == 0) => "positive whole seconds",
        CLAIM_GROWTH if !v.as_f64().is_some_and(|n| n.is_finite() && n >= 1.0) => "a finite number >= 1",
        _ => return Ok(()),
    };
    Err(format!("policy.{key} must be {expected}"))
}
/// A job record's mark that its scratch need is that floor: what a disk refusal names as its need (need_words).
const SCRATCH_UNSEEN_KEY: &str = "scratch_unseen_floor";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CargoTarget {
    /// Not a Rust job (or a record from before `compiler_use`): no `CARGO_TARGET_DIR`; its disk is its room.
    #[default]
    NoTarget,
    /// An unsandboxed Rust job, one whose repo key cannot name a slot, or one whose program starts no cargo (NO_CARGO_KEY):
    /// `<room>/target`.
    Room,
    /// A Rust job: lease one of `repo_key`'s warm slots; `slot_max_gb` (0: never emptied) bounds what a slot keeps
    /// at exit, named by `slot_max_setting` (`ci.target_slot_max_gb` or `job.target_slot_max_gb`).
    Warm { repo_key: String, slot_max_gb: u64, slot_max_setting: String },
    /// The submitter's env sets `CARGO_TARGET_DIR`: left alone, and its disk custody is unknown.
    Own,
}

impl CargoTarget {
    /// The target placement for `job` (its `compiler_use`, env, and `target_slot_max_gb` as resolved at submit).
    pub fn for_job(job: &JobRecord) -> Self { Self::of(&job.project, &job.repo, &job.env, &job.extra) }

    /// for_job's decision from a job's parts, so a submit judges a lease before its record exists (scratch_by_host).
    pub fn of(project: &str, repo: &str, env: &BTreeMap<String, String>, extra: &BTreeMap<String, Value>) -> Self {
        if env.contains_key("CARGO_TARGET_DIR") { return Self::Own; }
        if extra.get("compiler_use").and_then(Value::as_str) != Some("rust") { return Self::NoTarget; }
        // Only the sandbox keeps another tree this job builds out of the slot (SANDBOX_SH's two cargo configs).
        if requirements::effective_unsandboxed(extra) || extra.contains_key(NO_CARGO_KEY) { return Self::Room; }
        let repo_key = format!("{project}-{repo}");
        let plain = !repo_key.starts_with(['.', '-']) && repo_key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        // Slot zero of repo.1 would share repo's slot 1 directory under a different lock. Match GC's slot_repo:
        // _ct_lease appends only positive, unpadded decimal indices. Judge this at admission as well as dispatch.
        let numbered = repo_key.rsplit_once('.').is_some_and(|(_, n)| {
            !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
        });
        if !plain || repo_key.contains("..") || numbered { return Self::Room; }
        let slot_max_gb = extra.get("target_slot_max_gb").and_then(Value::as_u64).unwrap_or(0);
        let slot_max_setting = extra.get("target_slot_max_setting").and_then(Value::as_str).unwrap_or("job.target_slot_max_gb").to_owned();
        Self::Warm { repo_key, slot_max_gb, slot_max_setting }
    }
}

#[derive(Debug, Clone)]
pub struct ExecutionOutput {
    pub exit_code: i32,
    pub log_path: String,
    pub cancelled: bool,
    pub overrun: bool,
    pub reserved_cpus: Vec<u32>,
    pub cpu_s: Option<f64>,
}

/// A dispatch pause as a lease (`JobEngine::pause_dispatch_lease`; a rollback's, or the fabd-node pass's drain before a
/// restart): the hold in force, and the ids a resume cancelled, each until its own deadline. Every read lapses what is
/// past due first, so no lost reply or ordering leaves dispatch paused past a deadline.
#[derive(Default)]
pub struct DispatchLease {
    held: Option<DispatchHold>,
    cancelled: BTreeMap<String, u64>,
}

/// `<state root>/<this>`: a dispatch fence fabd boots under (fabd_node's restart writes it first). A fabd that starts with
/// it holds dispatch paused under the id it names, with no deadline, until a resume under that id
/// (`admin.dispatch resume`): the pass lifts it only once the restarted fabd reports the disk policy it must run
/// (`effective_disk_policy`), so a release never admits work before its policy is proven. Fail closed: a fence that
/// does not read still fences, under BOOT_FENCE_ID.
pub const DISPATCH_FENCE_REL: &str = "run/dispatch-fence";
pub const BOOT_FENCE_ID: &str = "boot-fence";

/// The pause in force: the id holding it, its lease deadline (renewed up to `not_after`), the deadline its client set,
/// and the reason the client gave, so a queued job's reason names who paused dispatch and why, never a guessed cause.
struct DispatchHold {
    id: String,
    until: u64,
    not_after: u64,
    reason: Option<String>,
}

impl DispatchLease {
    /// The lease a fabd starts with: the boot fence its state root holds (DISPATCH_FENCE_REL), else none.
    pub fn at_boot(state_root: &std::path::Path) -> Self {
        let path = state_root.join(DISPATCH_FENCE_REL);
        // fail-open-allow: fails closed; a fence that does not read still fences, under BOOT_FENCE_ID (arm below).
        let id = match fs::read_to_string(&path) {
            Ok(text) => text.lines().next().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(BOOT_FENCE_ID).to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => { eprintln!("fabd: the boot fence {} did not read ({e}): dispatch starts fenced under {BOOT_FENCE_ID}", path.display()); BOOT_FENCE_ID.to_owned() }
        };
        eprintln!("fabd: dispatch starts fenced under {id} ({}): admin.dispatch resume {id} lifts it", path.display());
        let reason = Some(format!("the boot fence {}: the fabd-node pass lifts it once the restarted fabd runs the disk policy fabd.json states", path.display()));
        Self { held: Some(DispatchHold { id, until: u64::MAX, not_after: u64::MAX, reason }), cancelled: BTreeMap::new() }
    }

    fn lapse(&mut self, now: u64) {
        if self.held.as_ref().is_some_and(|h| h.until <= now) {
            self.held = None;
        }
        self.cancelled.retain(|_, until| *until > now);
    }

    fn in_force(lease: &Mutex<DispatchLease>) -> bool {
        let mut lease = lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        lease.lapse(now_ms());
        lease.held.is_some()
    }

    fn words(lease: &Mutex<DispatchLease>) -> Option<String> {
        let now = now_ms();
        let mut lease = lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        lease.lapse(now);
        lease.held.as_ref().map(|h| {
            let why = h.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default();
            format!("dispatch paused by {}{why}, up to {} s more", h.id, h.not_after.saturating_sub(now).div_ceil(1000))
        })
    }
}

pub trait Executor: Send + Sync {
    /// On service drain, detach only transports whose attempts can outlive this writer.
    /// Their workers report Draining, never a fabricated job exit. Local work still joins.
    fn handoff_remote_attempts(&self) {}
    /// Bind the engine's wall reader once, before dispatch. Executors without a timer need none.
    fn bind_wall_lookup(&self, _lookup: WallLookup) {}
    /// The node's own work before a command can start (its checkout, reaching the node): THE PAUSE POINT between
    /// dispatch and launch. The attempt thread runs it outside the store lock, after dispatch committed the job
    /// DISPATCHED, and launches (`execute`) only after it; a cancel or a drain in this window must leave no launch to
    /// make (blackbox/03-fab/gap-fab-dispatch-cancel-before-launch.json, gap-fab-drain-stops-in-flight-dispatch.json).
    fn prepare(&self, _req: &ExecutionRequest) -> Result<(), FabError> {
        Ok(())
    }
    fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError>;
    fn cancel_attempt(&self, attempt_id: &str) -> Result<bool, FabError>;
    fn cancel_persisted_attempt(&self, _host: &str, _key: &str, _executor_hint: Option<&str>) -> Result<bool, FabError> {
        Ok(false)
    }
    /// What `host` holds of a persisted attempt a restart found RUNNING (`JobEngine::recover_orphans`), without stopping
    /// it. `Err` when the host cannot be read.
    fn probe_persisted_attempt(&self, _host: &str, _key: &str, _executor_hint: Option<&str>) -> Result<PersistedAttempt, FabError> {
        Ok(PersistedAttempt::Unsupported)
    }
    fn adopt_attempt(&self, req: &ExecutionRequest, _confirmed: &mut dyn FnMut()) -> Result<ExecutionOutput, FabError> {
        Err(FabError::new(ErrorCode::Unavailable, format!("this executor keeps no attempt past its process: {} cannot be adopted", req.attempt_id)))
    }
    fn resize_attempt(&self, attempt_id: &str, new_cores: u32) -> Result<u32, FabError>;
    /// Resize a running attempt to `cores` and hold its use there: its scope gets a CPUQuota of those cores even where
    /// `job.cpu_burst` lets it run past its grant by weight alone (crate::gate_calm, placement.gate_reclaim_lent). The engine
    /// asks it again at every later resize of a held attempt, so a grant the round grows lifts the cap with it. An executor
    /// that caps nothing resizes.
    fn hold_attempt(&self, attempt_id: &str, cores: u32) -> Result<u32, FabError> { self.resize_attempt(attempt_id, cores) }
    /// The ask a running attempt's resize door (`$FAB_RESIZE`) holds unanswered, as this executor's last
    /// `observe_attempt` of it read; taking it clears it here. None when there is none or this executor has no door.
    fn door_ask(&self, _attempt_id: &str) -> Option<DoorAsk> { None }
    fn answer_door(&self, _attempt_id: &str, _ask: &DoorAsk, _line: &str) {}
    fn handles_node(&self, _node: &NodeRecord) -> bool {
        true
    }
    /// Node root on `host` when this executor launches remote node jobs (and therefore runs under fabd's bwrap
    /// sandbox when `job.sandbox = bwrap`), or `None` for local-process executors.
    fn sandbox_node_root(&self, _host: &str) -> Option<String> { None }
    /// The engine registered this attempt's launch (`JobEngine::register_launch`, under the store lock): a cancel from now
    /// until `execute` spawns its command must find it, so the command never starts. An executor that has no such window
    /// keeps nothing.
    fn expect_launch(&self, _attempt_id: &str) {}
    /// The attempt is over for the engine (its execute returned, or it never ran): whatever this executor kept for its
    /// launch window goes, so what it keeps is bounded by the attempts in flight.
    fn settled(&self, _attempt_id: &str) {}
    /// What `attempt_id` waits or waited for before its command started, until `settled` (`None`: nothing).
    fn launch_wait(&self, _attempt_id: &str) -> Option<LaunchWait> { None }
    /// Whether `attempt_id` currently has a live process on this executor (`None` when unknown).
    fn is_attempt_alive(&self, _attempt_id: &str) -> Option<bool> { None }
    /// Why the log of running `attempt_id` does not come here now, so that its silence says nothing of the run; None while it does.
    fn log_unread(&self, _attempt_id: &str) -> Option<String> { None }
    /// What the silence watchdog can read of a RUNNING attempt now (`AttemptSight`). An attempt still in its launch window
    /// (`expect_launch` seen, the command not spawned) is `Launching`, never `Unread`: the watchdog owes it a look once it starts.
    fn observe_attempt(&self, _attempt_id: &str) -> AttemptSight { AttemptSight::Unread }
    /// `observe_attempt` of each, in their order, for an executor that can read several in one call.
    fn observe_attempts(&self, attempt_ids: &[&str]) -> Vec<AttemptSight> { attempt_ids.iter().map(|a| self.observe_attempt(a)).collect() }
    fn capture_attempt_snapshot(&self, _attempt_id: &str, _cap: usize, _why: &str) -> Option<Vec<u8>> { None }
    /// Stream a finished attempt's collected artifact tar (`./.fabd-artifacts.json` + `./tree/...`)
    /// from `host` for `attempt_key` (up to `max_bytes`). Returns `Ok(None)` when absent or unsupported.
    fn fetch_artifacts_tar(
        &self,
        _host: &str,
        _attempt_key: &str,
        _max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        Ok(None)
    }
    /// Marks `attempt_key`'s output on `host` as received whole, while its manifest's sha256 still is `manifest`. Returns
    /// `Ok(false)` when no such output stands there or this executor keeps none.
    fn mark_artifacts_fetched(&self, _host: &str, _attempt_key: &str, _manifest: &str) -> Result<bool, FabError> { Ok(false) }
    fn terminal_resources(&self, _host: &str, _attempt_id: &str) -> Option<TerminalResources> { None }
    fn read_remote_log(
        &self,
        _host: &str,
        _remote_key: &str,
        _offset: u64,
        _limit: usize,
    ) -> Result<Option<RemoteLogSlice>, FabError> {
        Ok(None)
    }
}

/// One page read from a remote node's attempt log (`Executor::read_remote_log`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLogSlice {
    pub bytes: Vec<u8>,
    pub total_size: u64,
    pub offset: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoorAsk {
    /// The door's count of asks this attempt made: an answer names the one it answers.
    pub seq: u64,
    pub cores: u32,
    pub release: bool,
}

/// What an executor's host holds of an attempt the last fabd process ran (`Executor::probe_persisted_attempt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedAttempt {
    /// Its run still runs: `adopt_attempt` takes it over.
    Alive,
    /// It ended on its own while no fabd held it, with this exit code: `adopt_attempt` finishes it with that.
    Exited(i32),
    /// Gone, or a stop (a lost lifeline's, a cancel's) ended it: nothing to adopt.
    Ended,
    /// This executor keeps no attempt past its process.
    Unsupported,
}

/// What an attempt waited for between its launch and its command's start (`Executor::launch_wait`): `waiting` while it still
/// does, `waited_ms` its ended waits in all. Kept on the attempt's record (LAUNCH_WAIT_KEY) once it is over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LaunchWait { pub why: String, pub since_ms: u64, pub waited_ms: u64, pub waiting: bool }
/// The attempt extra holding its `LaunchWait`; an attempt that waited for nothing has none.
pub const LAUNCH_WAIT_KEY: &str = "launch_wait";

#[derive(Debug, Clone, Default)]
pub struct AttemptObservation {
    pub log_bytes: u64,
    pub cpu_usec: u64,
    /// `cpu_usec` is the attempt scope's cgroup cpu.stat usage_usec, which counts the run's whole life (its first reading
    /// is a window from its launch, `JobEngine::sample_busy`); false for the process-tree fallback, which loses the CPU of
    /// children that exited.
    pub cpu_scope: bool,
    /// The CPU of the containers this attempt started, which `cpu_usec` misses (they run in the docker daemon's cgroups). It
    /// falls when one ends. Only the silence watch reads it; None when it started none or the probe read none.
    pub box_cpu_usec: Option<u64>,
    pub expect_min: Option<u64>,
    /// Why its quiet is no hang, which holds the silence watch off: a link slot, a file lock another job's process holds,
    /// a service (EXPECT_SERVICE), or containers whose CPU could not be read.
    pub waiting_on: Option<String>,
    pub unmetered: Vec<String>,
    /// Its hot-disk reading (node_runner WRITTEN_SH), recorded on its job as an observation. None when the probe read none.
    pub disk: Option<Box<DiskObservation>>,
    /// Kernel writes charged to this attempt, independent of the directory walk.
    pub write_io: Option<Box<crate::write_rate::AttemptSample>>,
    /// What its RAM tmp held (node_runner::TmpClaim). None when the probe read none.
    pub tmp_bytes: Option<u64>,
    /// The memory its scope held beside files and its RAM tmp (node_runner JOB_MEM_SH). None when the probe read none.
    pub mem_bytes: Option<u64>,
}

/// A running attempt's hot-disk reading as the observe probe sent it (node_runner WRITTEN_SH): its room, the cargo target
/// it writes, how long ago the node sampled them (the node's own clock, so no skew), the target's kind (`room`: none
/// outside the room; `slot`: a leased warm slot, with its bytes as leased; `other`) and path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskObservation {
    pub room_bytes: u64,
    #[serde(default)] pub target_bytes: Option<u64>,
    pub age_s: u64,
    pub target_kind: String,
    #[serde(default)] pub lease_bytes: Option<u64>,
    #[serde(default)] pub target: Option<String>,
}

impl DiskObservation {
    /// The probe's six words: room KiB, target KiB, age s, kind, lease bytes, target path (`-` for none); None when the
    /// room or age does not read.
    pub fn parse<'a>(parts: &mut impl Iterator<Item = &'a str>) -> Option<Self> {
        let (room, tgt, age, kind, lease, target) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let kib = |s: &str| s.parse::<u64>().ok().and_then(|k| k.checked_mul(1024));
        let some = |s: &'a str| (s != "-").then_some(s);
        Some(Self {
            room_bytes: kib(room)?, target_bytes: some(tgt).and_then(kib), age_s: age.parse().ok()?,
            target_kind: kind.to_owned(), lease_bytes: some(lease).and_then(|b| b.parse().ok()), target: some(target).map(str::to_owned),
        })
    }

    /// Room plus the whole target, the units a terminal reading (and the scratch book) counts in.
    pub fn total(&self) -> u64 { self.room_bytes.saturating_add(self.target_bytes.unwrap_or(0)) }
}

/// A reading as a job record keeps it (`disk_reading`): the attempt it is of and when the node sampled it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskReading {
    pub attempt: String, pub at_ms: u64,
    /// The sweep starts before it visits each job. Only receipt proves the room was already read.
    /// Older records still count for peaks, not for credit against a free-space sample.
    #[serde(default)] pub received_ms: Option<u64>,
    #[serde(flatten)] pub obs: DiskObservation,
    /// The last reading of this attempt received before the node's free-space sample, kept while this one is newer than
    /// that sample (`JobEngine::room_written`).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub before: Option<RoomReading>,
}

/// What a room was read to hold, when the node sampled it and when the scheduler had the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomReading { pub at_ms: u64, pub received_ms: Option<u64>, pub room_bytes: u64 }

impl DiskReading {
    fn room(&self) -> RoomReading { RoomReading { at_ms: self.at_ms, received_ms: self.received_ms, room_bytes: self.obs.room_bytes } }
}

impl RoomReading {
    /// Whether the free space sampled at `df_at` already shows these bytes: the answer was in hand before that sample.
    fn precedes(&self, df_at: Option<u64>) -> bool {
        self.received_ms.zip(df_at).is_some_and(|(received, df)| self.at_ms <= received && received <= df)
    }
}

/// The most a job's current attempt has been read to hold (`disk_hw`): its room, its leased slot's growth over the bytes
/// as leased, and room plus target. A sampled peak, so a lower bound on its real one; an observation, never netted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskHighWater { pub attempt: String, pub room: u64, #[serde(default)] pub growth: Option<u64>, pub total: u64 }

/// One job's hot-disk claim on its node, as `disk_claim_of` judges it for placement, refusals and gc alike: the bytes
/// it claims, the most its current attempt was read to hold (an observation), its leased slot as the probe read it, and
/// what placement charges of the claim (`unpaid`: the claim less what the job already wrote, `charged_disk`). `given_up`: what its
/// readings took off `unpaid`; the most any one job of a node gave up is still kept for them all (`JobEngine::kept_for_one`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskClaim { pub claim: u64, pub high_water: Option<u64>, pub slot_now: Option<u64>, pub unpaid: u64, pub given_up: u64 }

/// A running attempt's warm-slot lease as the sweep read it (`JobEngine::record_slot_lease`), the terms its claim is
/// judged on at each admission (`disk_claim_of`). `no_terms`: the scratch book had no warm terms for it, so `terms` is the
/// placed claim less the lease (placement.disk_claim_credits_leases).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotLease {
    pub attempt: String, pub lease_bytes: u64, pub terms: crate::compiler_use::SlotTerms, pub cold: u64, pub ask: u64,
    #[serde(default)] pub no_terms: bool,
}

/// The job record key a `SlotLease` rides under.
pub const SLOT_LEASE_KEY: &str = "slot_lease";

/// The index of the warm slot at `path` (node_runner _ct_lease: `<repo key>` is slot 0, `<repo key>.N` slot N).
fn slot_index(path: &str, repo_key: &str) -> Option<u64> {
    let rest = path.rsplit('/').next()?.strip_prefix(repo_key)?;
    if rest.is_empty() { Some(0) } else { rest.strip_prefix('.')?.parse().ok() }
}

/// A refusal's words for the slot a need was judged over.
fn slot_words(w: WarmNeed) -> String {
    format!("its repo's warm slot {}, which held {} MB at its last exit, placement.leased_slot_net_of_existing", w.slot, w.held / compiler_use::MIB)
}

/// What the silence watchdog learns of one RUNNING attempt (`Executor::observe_attempt`).
#[derive(Debug, Clone)]
pub enum AttemptSight {
    /// The engine registered its launch and the executor has not spawned its command yet. The record reads RUNNING from
    /// `register_launch` on, so a sweep can land in this window; it owes the attempt a look the round after it starts.
    Launching,
    /// Started: its log and CPU as read now.
    Seen(AttemptObservation),
    /// Not readable now: a host in its probe cooldown, a probe that failed, or an attempt this executor does not hold.
    Unread,
}

/// The silence watchdog's clock (`JobEngine::silence_watchdog_round`): when the last full sweep ran, and the attempts a
/// look found still launching, which each later round looks at until they start.
#[derive(Default)]
struct SilenceClock {
    last_sweep_ms: u64,
    owed: BTreeSet<String>,
}

struct RunningChild {
    child: Child,
    pgid: u32,
    job_cgroup: Option<PathBuf>,
    log_path: PathBuf,
    job_dir: PathBuf,
    scratch_dir: PathBuf,
    cancelled: bool,
    cores: u32,
}

/// The clock ticks per second procfs reports process times in (Linux's USER_HZ, fixed at 100 for every userspace reader:
/// sysconf(_SC_CLK_TCK)); the kernel's ABI, not a policy.
const PROC_TICKS_PER_S: f64 = 100.0;

/// A job cgroup's CPU-seconds: its `cpu.stat` usage_usec (every process that ran in it, reaped or orphaned), or None.
fn cgroup_cpu_s(cgroup: &std::path::Path) -> Option<f64> {
    let text = fs::read_to_string(cgroup.join("cpu.stat")).ok()?;
    let usec: u64 = text.lines().find_map(|l| l.strip_prefix("usage_usec "))?.trim().parse().ok()?;
    Some(round3(usec as f64 / 1e6))
}

/// A process's CPU-seconds from procfs: its own user and system time and that of the children it has waited for
/// (`/proc/<pid>/stat` fields 14-17), or None when it does not read.
fn process_cpu_s(pid: u32) -> Option<f64> {
    // fail-open-allow: a process stat that does not read keeps the last read (or None, UNKNOWN), never a 0.
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command's closing parenthesis start at field 3 (state); utime is field 14.
    let rest: Vec<&str> = text.rsplit_once(") ")?.1.split_whitespace().collect();
    let ticks: Option<u64> = rest.get(11..15)?.iter().map(|t| t.parse::<u64>().ok()).sum();
    Some(round3(ticks? as f64 / PROC_TICKS_PER_S))
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn cgroup_cpu_usec(cgroup: &Path) -> Option<u64> {
    // fail-open-allow: missing or unreadable cgroup cpu.stat means CPU observation is UNKNOWN, never 0.
    let text = fs::read_to_string(cgroup.join("cpu.stat")).ok()?;
    let usec: u64 = text.lines().find_map(|l| l.strip_prefix("usage_usec "))?.trim().parse().ok()?;
    Some(usec)
}

fn pgid_member_pids(pgid: u32, cgroup: Option<&Path>) -> Vec<u32> {
    if let Some(cg) = cgroup {
        // fail-open-allow: a tearing-down cgroup's cgroup.procs may vanish mid-snapshot; fall back to /proc scan.
        if let Ok(text) = fs::read_to_string(cg.join("cgroup.procs")) {
            let mut pids: Vec<u32> = text.split_whitespace().filter_map(|w| w.parse::<u32>().ok()).collect();
            pids.sort_unstable();
            pids.dedup();
            return pids;
        }
    }
    let mut pids = Vec::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            if pid == pgid { pids.push(pid); continue; }
            // fail-open-allow: /proc/<pid>/stat vanishes when a short-lived process exits mid-scan.
            if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
                if let Some((_, rest)) = stat.rsplit_once(") ") {
                    let mut parts = rest.split_whitespace();
                    let _state = parts.next();
                    let ppid = parts.next().and_then(|s| s.parse::<u32>().ok());
                    let pgrp = parts.next().and_then(|s| s.parse::<u32>().ok());
                    if pgrp == Some(pgid) || ppid == Some(pgid) { pids.push(pid); }
                }
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// The attempt's CPU microseconds and whether they are its scope's whole-life cgroup counter (else its live process tree's).
fn process_tree_cpu_usec(pgid: u32, cgroup: Option<&Path>) -> Option<(u64, bool)> {
    if let Some(cg) = cgroup {
        if let Some(usec) = cgroup_cpu_usec(cg) { return Some((usec, true)); }
    }
    let pids = pgid_member_pids(pgid, None);
    let mut total_ticks = 0u64;
    let mut any = false;
    for pid in pids {
        // fail-open-allow: /proc/<pid>/stat may vanish between listing and reading; skip gone processes.
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some((_, rest)) = text.rsplit_once(") ") {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                if let Some(slice) = fields.get(11..15) {
                    if let Some(sum) = slice.iter().map(|t| t.parse::<u64>().ok()).sum::<Option<u64>>() {
                        total_ticks = total_ticks.saturating_add(sum);
                        any = true;
                    }
                }
            }
        }
    }
    any.then(|| (total_ticks.saturating_mul((1_000_000.0 / PROC_TICKS_PER_S) as u64), false))
}

/// What a job that serves until it is stopped writes to $FAB_JOB_SCRATCH/expect in place of minutes: the silence watch lets
/// it be until it did nothing for job.silence_declared_max_s, and its wall ends it. The node's probe spells the word out (node_runner REMOTE_OBSERVE_SH).
pub const EXPECT_SERVICE: &str = "service";

/// The first word of $FAB_JOB_SCRATCH/expect: the minutes a job expects to be quiet, or EXPECT_SERVICE.
fn read_expect(scratch_dir: &Path) -> Option<String> {
    // fail-open-allow: $FAB_JOB_SCRATCH/expect is an optional user-written quiet declaration; absent/unreadable means no extension.
    let mut fh = File::open(scratch_dir.join("expect")).ok()?;
    let mut buf = [0u8; 9];
    let n = std::io::Read::read(&mut fh, &mut buf).ok()?;
    let raw = std::str::from_utf8(&buf[..n]).ok()?;
    let word = raw.lines().next().unwrap_or("").trim();
    (word.len() <= 8).then(|| word.to_owned())
}

fn proc_text_lossy(pid: u32, name: &str) -> Option<String> {
    // fail-open-allow: /proc/<pid>/* (especially stack) may be EACCES/ENOENT during process snapshot; snapshot records 'gone'/'unreadable'.
    let raw = fs::read(format!("/proc/{pid}/{name}")).ok()?;
    Some(String::from_utf8_lossy(&raw[..raw.len().min(65_536)]).into_owned())
}

fn proc_argv(pid: u32) -> String {
    proc_text_lossy(pid, "cmdline")
        .map(|s| s.trim_end_matches('\0').split('\0').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "?".to_owned())
}

fn collect_lock_files(roots: &[PathBuf], cap: usize) -> HashMap<(u64, u64, u64), String> {
    use std::os::unix::fs::MetadataExt;
    let mut found = HashMap::new();
    let mut level: Vec<PathBuf> = roots.iter().filter(|r| r.is_dir()).cloned().collect();
    while !level.is_empty() && found.len() < cap {
        let mut deeper = Vec::new();
        for top in level {
            let Ok(entries) = fs::read_dir(&top) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if meta.is_dir() { deeper.push(path); } else {
                    let dev = meta.dev();
                    let maj = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
                    let min = (dev & 0xff) | ((dev >> 12) & !0xff);
                    found.entry((maj, min, meta.ino())).or_insert_with(|| path.to_string_lossy().into_owned());
                }
                if found.len() >= cap { break; }
            }
        }
        level = deeper;
    }
    found
}

pub fn capture_process_snapshot(pids: &[u32], roots: &[PathBuf], cap: usize, why: &str) -> Vec<u8> {
    let mut sorted: Vec<u32> = pids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut lines = vec![format!("fab-node: process snapshot of {} processes{}, {}ms", sorted.len(), why, now_ms())];
    for pid in &sorted {
        let Some(stat) = proc_text_lossy(*pid, "stat") else {
            lines.push(format!("pid {pid}: gone"));
            continue;
        };
        let rest: Vec<&str> = stat.rsplit_once(')').map(|(_, r)| r).unwrap_or("").split_whitespace().collect();
        let state = rest.first().copied().unwrap_or("?");
        let ppid = rest.get(1).copied().unwrap_or("?");
        let wchan = proc_text_lossy(*pid, "wchan").map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".to_owned());
        lines.push(format!("pid {pid} ppid {ppid} state {state} wchan {wchan} argv {}", proc_argv(*pid)));
        let stack = match proc_text_lossy(*pid, "stack") {
            None => "unreadable".to_owned(),
            Some(s) => {
                let joined = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | ");
                if joined.is_empty() { "empty".to_owned() } else { joined }
            }
        };
        lines.push(format!("  stack: {stack}"));
    }
    let files = collect_lock_files(roots, 20_000);
    let mut held = Vec::new();
    // fail-open-allow: /proc/locks is best-effort diagnostic context in silence snapshot; cancel must never block on it.
    if let Ok(table) = fleetd_infra::fs::lock_table(Path::new(fleetd_infra::fs::LOCK_TABLE)) {
        for line in table.lines() {
            let mut words: Vec<&str> = line.split_whitespace().collect();
            let waiting = words.get(1) == Some(&"->");
            if waiting { words.remove(1); }
            if words.len() < 6 { continue; }
            let Ok(pid) = words[4].parse::<i64>() else { continue };
            let mut dev_ino = words[5].split(':');
            let (Some(mj), Some(mn), Some(ino)) = (dev_ino.next(), dev_ino.next(), dev_ino.next()) else { continue };
            let (Ok(maj), Ok(min), Ok(inode)) = (u64::from_str_radix(mj, 16), u64::from_str_radix(mn, 16), ino.parse::<u64>()) else { continue };
            let Some(path) = files.get(&(maj, min, inode)) else { continue };
            let in_job = u32::try_from(pid).ok().is_some_and(|p| sorted.contains(&p));
            let argv = u32::try_from(pid).ok().map(proc_argv).unwrap_or_else(|| "?".to_owned());
            held.push(format!("  {} {} {} by pid {}{} ({}) on {}", words[1], words[3], if waiting { "WAITED FOR" } else { "HELD" }, pid, if in_job { "" } else { ", not this job's" }, argv, path));
        }
    }
    let root_names = roots.iter().map(|r| r.to_string_lossy().into_owned()).collect::<Vec<_>>().join(", ");
    lines.push(format!("locks on files under {}: {}", if root_names.is_empty() { "-" } else { &root_names }, if held.is_empty() { "none".to_owned() } else { held.len().to_string() }));
    lines.extend(held);
    let mut raw = format!("{}\n", lines.join("\n")).into_bytes();
    if raw.len() <= cap { return raw; }
    let mark = b"\n[fab-node: snapshot cut at job.silent_snapshot_bytes]\n";
    let keep = cap.saturating_sub(mark.len());
    raw.truncate(keep);
    raw.extend_from_slice(mark);
    raw
}

pub fn silence_limit_s(base_s: u64, declared_max_s: u64, expect_min: Option<u64>) -> u64 {
    if base_s == 0 { return 0; }
    match expect_min.filter(|&m| m > 0) {
        Some(m) if declared_max_s > 0 => base_s.max(m.saturating_mul(60).min(declared_max_s)),
        _ => base_s,
    }
}

/// Whether one of these processes waits for a file lock that none of them holds: work elsewhere keeps it, so it is no hang of
/// their own. A lock one of them holds is, and stays one. The holder is the process that took the lock, gone or not.
fn waits_on_anothers_lock(pids: &[u32]) -> bool {
    // fail-open-allow: an unreadable lock table reads as no wait, and the job is judged by its output and CPU as before.
    let Ok(reads) = fleetd_infra::fs::lock_table_reads(Path::new(fleetd_infra::fs::LOCK_TABLE)) else { return false };
    let ours = |word: Option<&&str>| word.and_then(|w| w.parse::<u32>().ok()).is_some_and(|p| pids.contains(&p));
    reads.iter().any(|table| {
        let mut held_by_us = HashMap::new();
        for line in table.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            let Some(id) = words.first() else { continue };
            if words.get(1) != Some(&"->") { held_by_us.insert(*id, ours(words.get(4))); }
            else if ours(words.get(5)) && held_by_us.get(id) == Some(&false) { return true; }
        }
        false
    })
}

pub fn silent_reason_text(base_s: u64, declared_max_s: u64, expect_min: Option<u64>) -> String {
    let limit = silence_limit_s(base_s, declared_max_s, expect_min);
    let suffix = match expect_min.filter(|&m| m > 0 && base_s > 0) {
        Some(m) => format!(" (it declared {m} min)"),
        None => String::new(),
    };
    format!("{}: no output and no CPU for {limit}s{suffix}; its log's last line is in the job's log. A job that is quiet on purpose says so in $FAB_JOB_SCRATCH/expect: the minutes, or the word {EXPECT_SERVICE}", crate::SILENT_REASON_PREFIX)
}

struct CoreReservation {
    pool: Arc<Mutex<BTreeSet<u32>>>,
    cores: Vec<u32>,
}

impl CoreReservation {
    /// Reserve `count` disjoint CPUs strictly from `effective_cpus`. Refuses cleanly with zero
    /// partial reservation if fewer than `count` effective CPUs are free.
    fn acquire(pool: Arc<Mutex<BTreeSet<u32>>>, effective_cpus: &[u32], count: u32) -> Result<Self, FabError> {
        static NEXT_CPU_CURSOR: AtomicUsize = AtomicUsize::new(0);
        Self::acquire_with_cursor(pool, effective_cpus, count, &NEXT_CPU_CURSOR)
    }

    /// acquire with the start cursor named: the process-wide one in service, a test's own so other tests in the binary
    /// cannot advance it between its calls.
    fn acquire_with_cursor(pool: Arc<Mutex<BTreeSet<u32>>>, effective_cpus: &[u32], count: u32, cursor: &AtomicUsize) -> Result<Self, FabError> {
        let need = count.max(1) as usize;
        let mut guard = pool.lock().map_err(|_| FabError::internal("core reservation lock poisoned"))?;
        let len = effective_cpus.len();
        let start = if len == 0 { 0 } else { (std::process::id() as usize).wrapping_add(cursor.fetch_add(need, Ordering::Relaxed)) % len };
        let chosen: Vec<u32> = effective_cpus.iter().cycle().skip(start).take(len).copied().filter(|c| !guard.contains(c)).take(need).collect();
        if chosen.len() < need {
            return Err(FabError::new(ErrorCode::QueueBlocked, format!("insufficient effective CPUs for reservation: need {need}, free {} of {len}", chosen.len())));
        }
        guard.extend(&chosen);
        Ok(Self { pool: Arc::clone(&pool), cores: chosen })
    }

    fn csv(&self) -> String {
        self.cores.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
    }
}

impl Drop for CoreReservation {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pool.lock() {
            for cid in &self.cores {
                guard.remove(cid);
            }
        }
    }
}

fn own_pgid() -> u32 {
    let pid = std::process::id();
    fleetd_infra::fs::read_regular(&PathBuf::from(format!("/proc/{pid}/stat"))).ok()
        .and_then(|b| String::from_utf8_lossy(&b).rsplit_once(") ").and_then(|(_, r)| r.split_whitespace().nth(2)).and_then(|v| v.parse().ok()))
        .unwrap_or(pid)
}

pub struct LocalProcessExecutor {
    walls: std::sync::OnceLock<WallLookup>,
    results_dir: PathBuf,
    timeout_secs: u64,
    poll: Duration,
    env_allowlist: Vec<String>,
    local_cpu_weight: u32,
    local_cgroup_root: Option<PathBuf>,
    local_host_only: Option<String>,
    artifact_error_exit: i32,
    reserved_cores: Arc<Mutex<BTreeSet<u32>>>,
    active: Arc<Mutex<HashMap<String, RunningChild>>>,
    /// The attempts in their launch window (`expect_launch` until `execute` spawns, or `settled`), each with whether a
    /// cancel came in it: `execute` takes its attempt out and, cancelled, starts nothing. A cancel for an attempt not here
    /// (already ended, or never launched on this executor) keeps nothing, so the map holds only attempts in flight.
    launching: Arc<Mutex<BTreeMap<String, bool>>>,
}

impl LocalProcessExecutor {
    pub fn new(results_dir: PathBuf, timeout_secs: u64) -> Self {
        Self {
            results_dir,
            walls: Default::default(),
            timeout_secs,
            poll: Duration::from_millis(crate::DEFAULT_EXECUTOR_POLL_MS),
            env_allowlist: crate::DEFAULT_CHILD_ENV_ALLOWLIST
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            local_cpu_weight: crate::DEFAULT_LOCAL_CPU_WEIGHT,
            local_cgroup_root: None,
            local_host_only: None,
            artifact_error_exit: crate::DEFAULT_ARTIFACT_ERROR_EXIT,
            reserved_cores: Arc::new(Mutex::new(BTreeSet::new())),
            active: Arc::new(Mutex::new(HashMap::new())),
            launching: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// How many attempts this executor holds in their launch window (bounded by the attempts in flight).
    pub fn launching_len(&self) -> usize {
        self.launching.lock().map(|l| l.len()).unwrap_or(0)
    }

    /// The step between looks at a running attempt (`FabConfig::executor_poll_ms`).
    pub fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    /// Override the daemon environment variable allowlist forwarded into child processes
    /// (`FabConfig::child_env_allowlist`).
    pub fn with_env_allowlist(mut self, allowlist: Vec<String>) -> Self {
        self.env_allowlist = allowlist;
        self
    }

    /// Equal-user CPU weight applied to local jobs (`FabConfig::local_cpu_weight`).
    pub fn with_local_cpu_weight(mut self, weight: u32) -> Self {
        if weight > 0 {
            self.local_cpu_weight = weight;
        }
        self
    }

    /// Optional delegated cgroup v2 root where per-job `cpu.weight`, `cpuset.cpus`, and
    /// `cgroup.procs` are written (fail-closed on any controller write or attach error).
    pub fn with_local_cgroup_root(mut self, root: Option<PathBuf>) -> Self {
        self.local_cgroup_root = root;
        self
    }

    /// Restrict `LocalProcessExecutor` to serve only `host` (plus nodes explicitly marked `executor: "local"`).
    pub fn with_local_host_only(mut self, host: Option<String>) -> Self {
        self.local_host_only = host;
        self
    }

    /// Exit code assigned when a zero-exit payload fails required artifact collection (`artifact.error_exit`).
    pub fn with_artifact_error_exit(mut self, code: i32) -> Self {
        if (1..=254).contains(&code) {
            self.artifact_error_exit = code;
        }
        self
    }

    fn effective_cpu_set(&self) -> Result<Vec<u32>, FabError> {
        if let Some(cg_root) = &self.local_cgroup_root {
            let eff_path = cg_root.join("cpuset.cpus.effective");
            match fleetd_infra::fs::read_regular(&eff_path) {
                Ok(bytes) => {
                    let raw = String::from_utf8(bytes).map_err(|e| {
                        FabError::internal(format!("read {}: {e}", eff_path.display()))
                    })?;
                    return fleetd_infra::isolation::parse_cpu_list(&raw).map_err(|msg| {
                        FabError::internal(format!("parse {}: {msg}", eff_path.display()))
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(FabError::internal(format!("read {}: {e}", eff_path.display())));
                }
            }
        }
        resolve_effective_cpus(fleetd_infra::isolation::effective_cpus())
    }

    /// -> the job cgroup's CPU-seconds (`cpu.stat` usage_usec, read once every process in it is gone and before it is
    /// removed), or None with no cgroup or none read.
    fn terminate_and_drain_group(&self, pgid: u32, job_cgroup: Option<&PathBuf>) -> Option<f64> {
        if let Some(cg) = job_cgroup {
            let kill_file = cg.join("cgroup.kill");
            if kill_file.exists() {
                let _ = fs::write(&kill_file, "1\n");
            }
        }
        let _ = fleetd_infra::isolation::kill_process_group(pgid);
        let deadline = Instant::now() + Duration::from_secs(5);
        while fleetd_infra::isolation::process_group_alive(pgid) && Instant::now() < deadline {
            let _ = fleetd_infra::isolation::kill_process_group(pgid);
            thread::sleep(self.poll);
        }
        let cpu = job_cgroup.and_then(|cg| cgroup_cpu_s(cg));
        if let Some(cg) = job_cgroup {
            let _ = fs::remove_dir(cg);
        }
        cpu
    }

    fn prepare_with_git(&self, req: &ExecutionRequest, git_exe: &str) -> Result<(), FabError> {
        if req.workdir.is_some() {
            return Ok(());
        }
        let Some(ref tip) = req.tip else {
            return Ok(());
        };
        if tip.is_empty() || tip.starts_with('-') || tip.contains('\0') {
            return Err(FabError::bad_request(format!("invalid source tip '{tip}'")));
        }
        let job_dir = self.results_dir.join(&req.job_id);
        let bare = req.source_bare_dir.as_ref().ok_or_else(|| {
            FabError::not_found(format!("source bare repository missing for requested tip '{tip}'"))
        })?;
        if !bare.join("HEAD").exists() {
            return Err(FabError::not_found(format!(
                "source bare repository '{}' is absent for requested tip '{tip}'",
                bare.display()
            )));
        }
        let wt_dir = job_dir.join("wt");
        if wt_dir.exists() {
            fs::remove_dir_all(&wt_dir)?;
        }
        fs::create_dir_all(&wt_dir)?;
        fs::create_dir_all(job_dir.join("scratch"))?;
        let git_timeout = Duration::from_secs(
            req.timeout_secs.unwrap_or(self.timeout_secs).clamp(1, 300),
        );
        const PREPARE_GIT_MAX_BYTES: usize = 16 << 20;
        let run_git = |label: &str, mut cmd: Command| -> Result<(), FabError> {
            for var in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            ] {
                cmd.env_remove(var);
            }
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0");
            let res = fleetd_infra::child::capped(&mut cmd, None, git_timeout, PREPARE_GIT_MAX_BYTES)?;
            if !res.finished() {
                return Err(FabError::internal(format!(
                    "git {label} {tip} timed out after {}s",
                    git_timeout.as_secs()
                )));
            }
            if !res.ok() {
                return Err(FabError::internal(format!(
                    "git {label} {tip} failed: {}",
                    res.err_text().trim()
                )));
            }
            Ok(())
        };
        let mut init_cmd = Command::new(git_exe);
        init_cmd.args(["init", "-q", "--template="]).arg(&wt_dir);
        run_git("init", init_cmd)?;
        let objects = fs::canonicalize(bare)
            .unwrap_or_else(|_| bare.to_path_buf())
            .join("objects");
        let info_dir = wt_dir.join(".git").join("objects").join("info");
        fs::create_dir_all(&info_dir)?;
        fs::write(info_dir.join("alternates"), format!("{}\n", objects.display()))?;
        let mut checkout_cmd = Command::new(git_exe);
        checkout_cmd
            .arg("-C")
            .arg(&wt_dir)
            .args(["checkout", "-q", "--detach", tip]);
        run_git("checkout", checkout_cmd)?;
        Ok(())
    }
}

impl Executor for LocalProcessExecutor {
    fn bind_wall_lookup(&self, lookup: WallLookup) { let _ = self.walls.set(lookup); }

    fn handles_node(&self, node: &NodeRecord) -> bool {
        if let Some(driver) = node.executor.as_deref() {
            if driver != "local" && driver != "local-process" {
                return false;
            }
        }
        if let Some(ref local_host) = self.local_host_only {
            if node.host != *local_host
                && !matches!(node.executor.as_deref(), Some("local" | "local-process"))
            {
                return false;
            }
        }
        true
    }
    /// The tip's checkout into the job's own work tree (`<results>/<job>/wt`), before the command can start: the pause
    /// point between dispatch and launch, so a cancel or a drain while it runs finds no launch to make.
    fn prepare(&self, req: &ExecutionRequest) -> Result<(), FabError> {
        self.prepare_with_git(req, "git")
    }

    fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError> {
        if req.command.is_empty() {
            return Err(FabError::bad_request("job command cannot be empty"));
        }
        let job_dir = self.results_dir.join(&req.job_id);
        fs::create_dir_all(&job_dir)?;
        let log_path = job_dir.join(format!("{}.log", req.attempt_id));
        let log_file = File::create(&log_path)?;
        let err_file = log_file.try_clone()?;

        // `prepare` checked the tip out into the job's work tree; ensure scratch exists for FAB_JOB_SCRATCH (`expect`).
        let scratch_dir = job_dir.join("scratch");
        let _ = fs::create_dir_all(&scratch_dir);
        let effective_workdir = match (&req.workdir, &req.tip) {
            (Some(dir), _) => Some(PathBuf::from(dir)),
            (None, Some(_)) => Some(job_dir.join("wt")),
            (None, None) => None,
        };

        let mut cmd = Command::new(&req.command[0]);
        cmd.env_clear();
        for key in &self.env_allowlist {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        if req.command.len() > 1 {
            cmd.args(&req.command[1..]);
        }
        if let Some(dir) = &effective_workdir {
            cmd.current_dir(dir);
        }
        let art_err_exit = req
            .env
            .get(node_runner::INTERNAL_ARTIFACT_ERROR_EXIT_ENV)
            .and_then(|raw| raw.parse::<i32>().ok())
            .filter(|code| (1..=254).contains(code))
            .unwrap_or(self.artifact_error_exit);
        for (k, v) in &req.env {
            if k.as_str() != node_runner::INTERNAL_ARTIFACT_ERROR_EXIT_ENV { cmd.env(k, v); }
        }
        let effective_cpus = self.effective_cpu_set()?;
        let core_guard =
            CoreReservation::acquire(Arc::clone(&self.reserved_cores), &effective_cpus, req.cores)?;
        let reserved_csv = core_guard.csv();
        let cores_str = req.cores.max(1).to_string();
        let weight_str = self.local_cpu_weight.to_string();

        let mut cgroup_procs: Option<File> = None;
        let job_cgroup = if let Some(cg_root) = &self.local_cgroup_root {
            // A root that is not on a mounted cgroup v2 filesystem fails closed: writes into a plain directory
            // would "succeed" and the job would run unconfined while its record says it is confined.
            if !fleetd_infra::isolation::is_cgroup2_dir(cg_root).unwrap_or(false) {
                return Err(FabError::internal(format!(
                    "local_cgroup_root {} is not on a mounted cgroup v2 filesystem",
                    cg_root.display()
                )));
            }
            let job_cg = cg_root.join(&req.attempt_id);
            fs::create_dir(&job_cg).map_err(|e| {
                FabError::internal(format!(
                    "isolation cgroup mkdir {} failed: {e}",
                    job_cg.display()
                ))
            })?;
            fs::write(job_cg.join("cpu.weight"), format!("{weight_str}\n")).map_err(|e| {
                let _ = fs::remove_dir(&job_cg);
                FabError::internal(format!(
                    "isolation cgroup cpu.weight write failed in {}: {e}",
                    job_cg.display()
                ))
            })?;
            fs::write(job_cg.join("cpuset.cpus"), format!("{reserved_csv}\n")).map_err(|e| {
                let _ = fs::remove_dir(&job_cg);
                FabError::internal(format!(
                    "isolation cgroup cpuset.cpus write failed in {}: {e}",
                    job_cg.display()
                ))
            })?;
            // Opened here, written by the child itself before exec (fleetd_infra::isolation), so nothing the
            // job forks can start outside the cgroup the way a post-spawn pid write lets it.
            cgroup_procs = Some(
                fleetd_infra::fs::open_no_follow(&job_cg.join("cgroup.procs"), fs::OpenOptions::new().write(true), false)
                    .map_err(|e| {
                        let _ = fs::remove_dir(&job_cg);
                        FabError::internal(format!(
                            "isolation cgroup.procs open failed in {}: {e}",
                            job_cg.display()
                        ))
                    })?,
            );
            Some(job_cg)
        } else {
            None
        };

        cmd.env("FAB_JOB_ID", &req.job_id);
        cmd.env("FAB_ATTEMPT_ID", &req.attempt_id);
        cmd.env("FAB_CORES", &cores_str);
        cmd.env("FAB_RESERVED_CORES", &reserved_csv);
        cmd.env("FAB_CPU_WEIGHT", &weight_str);
        cmd.env("OMP_NUM_THREADS", &cores_str);
        cmd.env("RAYON_NUM_THREADS", &cores_str);
        cmd.env("GOMAXPROCS", &cores_str);
        cmd.env("FABD_JOB_DIR", &job_dir);
        if scratch_dir.exists() {
            cmd.env("FAB_JOB_SCRATCH", &scratch_dir);
        }
        if !req.memory_props.is_empty() {
            cmd.env("FAB_MEMORY_PROPS", req.memory_props.join(","));
        }
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::from(log_file));
        cmd.stderr(Stdio::from(err_file));

        fleetd_infra::isolation::configure_child_isolation(
            &mut cmd,
            child_isolation_cpus(&core_guard.cores),
            cgroup_procs,
        )
            .map_err(|e| {
                if let Some(ref cg) = job_cgroup {
                    let _ = fs::remove_dir(cg);
                }
                FabError::internal(format!("configure child isolation failed: {e}"))
            })?;

        // Spawn and register under the executor's lock, the one `cancel_attempt` takes: a cancel that came after the
        // engine registered this launch and before the spawn left its attempt in `unspawned_cancels`, and the command
        // never starts; one that comes later finds the child registered and kills it.
        let pgid = {
            let mut guard = self
                .active
                .lock()
                .map_err(|_| FabError::internal("executor lock poisoned"))?;
            let cancelled_first = self
                .launching
                .lock()
                .map_err(|_| FabError::internal("executor lock poisoned"))?
                .remove(&req.attempt_id)
                .unwrap_or(false);
            if cancelled_first {
                if let Some(ref cg) = job_cgroup {
                    let _ = fs::remove_dir(cg);
                }
                return Ok(ExecutionOutput {
                    exit_code: -1,
                    log_path: log_path.to_string_lossy().into_owned(),
                    cancelled: true,
                    overrun: false,
                    reserved_cpus: Vec::new(),
                    cpu_s: None,
                });
            }
            fleetd_infra::nofile::restore_in_child(&mut cmd);
            let child = cmd.spawn().map_err(|e| {
                if let Some(ref cg) = job_cgroup {
                    let _ = fs::remove_dir(cg);
                }
                FabError::internal(format!("failed to spawn '{}': {e}", req.command[0]))
            })?;
            let pgid = child.id();
            guard.insert(
                req.attempt_id.clone(),
                RunningChild {
                    child,
                    pgid,
                    job_cgroup: job_cgroup.clone(),
                    log_path: log_path.clone(),
                    job_dir: job_dir.clone(),
                    scratch_dir: scratch_dir.clone(),
                    cancelled: false,
                    cores: req.cores,
                },
            );
            pgid
        };

        let mut wall_expired = req.wall_expired(self.walls.get(), self.timeout_secs);
        let mut exit_code = -1;
        let mut cancelled = false;
        let mut overrun = false;
        // The command's own CPU, read each look before the look that reaps it: an exited child is a zombie until then, so
        // the last read holds its final times and those of the children it waited for.
        let mut process_cpu = None;

        loop {
            if let Some(read) = process_cpu_s(pgid) {
                process_cpu = Some(read);
            }
            let expired = wall_expired();
            let poll_res = {
                let mut guard = self
                    .active
                    .lock()
                    .map_err(|_| FabError::internal("executor lock poisoned"))?;
                let Some(entry) = guard.get_mut(&req.attempt_id) else {
                    break;
                };
                if entry.cancelled {
                    cancelled = true;
                }
                match entry.child.try_wait()? {
                    Some(status) => {
                        exit_code = status.code().unwrap_or(-1);
                        guard.remove(&req.attempt_id);
                        Some(())
                    }
                    None => {
                        if expired {
                            let _ = fleetd_infra::isolation::kill_process_group(entry.pgid);
                            let _ = entry.child.kill();
                            let _ = entry.child.wait();
                            overrun = true;
                            guard.remove(&req.attempt_id);
                            Some(())
                        } else {
                            None
                        }
                    }
                }
            };
            if poll_res.is_some() {
                break;
            }
            thread::sleep(self.poll);
        }

        // Wait for EVERY descendant in the job's process group / cgroup to exit BEFORE
        // releasing `core_guard` (`CoreReservation`) and returning control to the engine.
        let cgroup_cpu = self.terminate_and_drain_group(pgid, job_cgroup.as_ref());

        if overrun {
            if let Ok(mut f) = fleetd_infra::fs::open_no_follow(&log_path, fs::OpenOptions::new().append(true), false) {
                let note = format!("\n[fab] attempt {} exceeded timeout\n", req.attempt_id);
                let _ = f.write_all(note.as_bytes());
            }
        }
        if !req.artifacts.is_empty() {
            if let Some(data_dir) = self.results_dir.parent() {
                let art_dir = data_dir.join("artifacts").join(&req.job_id);
                let art_cap = usize::try_from(crate::FabConfig::default().pack_max_bytes)
                    .unwrap_or(crate::DEFAULT_MAX_RAW_STREAM_BYTES)
                    .max(crate::DEFAULT_MAX_RAW_STREAM_BYTES);
                let art_failed = collect_local_artifacts(req, effective_workdir.as_deref(), &art_dir, art_cap)
                    .unwrap_or(true);
                if art_failed && exit_code == 0 {
                    exit_code = art_err_exit;
                }
            }
        }
        let _ = crate::land_bridge::finish_audits_into_log(&job_dir, &log_path);

        let reserved_cpus = core_guard.cores.clone();
        Ok(ExecutionOutput {
            exit_code,
            log_path: log_path.to_string_lossy().into_owned(),
            cancelled,
            overrun,
            reserved_cpus,
            cpu_s: cgroup_cpu.or(process_cpu),
        })
    }

    fn cancel_attempt(&self, attempt_id: &str) -> Result<bool, FabError> {
        let mut guard = self
            .active
            .lock()
            .map_err(|_| FabError::internal("executor lock poisoned"))?;
        if let Some(entry) = guard.get_mut(attempt_id) {
            entry.cancelled = true;
            if let Some(ref cg) = entry.job_cgroup {
                let kill_file = cg.join("cgroup.kill");
                if kill_file.exists() {
                    let _ = fs::write(&kill_file, "1\n");
                }
            }
            let _ = fleetd_infra::isolation::kill_process_group(entry.pgid);
            let _ = entry.child.kill();
            return Ok(true);
        }
        // Not spawned: in its launch window (the engine registered the launch and `execute` has not reached its spawn), the
        // spawn still to come reads the mark and starts nothing; ended, or never launched here, there is nothing to kill
        // and nothing is kept.
        if let Some(cancelled) = self
            .launching
            .lock()
            .map_err(|_| FabError::internal("executor lock poisoned"))?
            .get_mut(attempt_id)
        {
            *cancelled = true;
        }
        Ok(false)
    }

    fn cancel_persisted_attempt(&self, host: &str, key: &str, executor_hint: Option<&str>) -> Result<bool, FabError> {
        let hint = executor_hint.filter(|s| !s.is_empty());
        if let Some(ex) = hint {
            if !matches!(ex, "local" | "local-process") {
                return Err(FabError::new(ErrorCode::Unavailable, format!("local executor cannot reach remote executor '{ex}' on host '{host}'")));
            }
        }
        let (exec_id, key_seg) = (crate::path_segment(hint.unwrap_or("local"))?, crate::path_segment(key)?);
        let Some(data_dir) = self.results_dir.parent() else { return Ok(false); };
        let dir = data_dir.join("exec").join(exec_id).join(key_seg);
        if dir.join("exit").exists() { return Ok(false); }
        let pgid_path = dir.join("pgid");
        let raw = match fleetd_infra::fs::read_regular(&pgid_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(FabError::internal(format!("read {}: {e}", pgid_path.display()))),
        };
        let Ok(pgid) = String::from_utf8_lossy(&raw).trim().parse::<u32>() else { return Ok(false); };
        if pgid <= 1 || pgid == own_pgid() || pgid == std::process::id() || !fleetd_infra::isolation::process_group_alive(pgid) {
            return Ok(false);
        }
        let _ = Command::new("kill").args(["-TERM", &format!("-{pgid}")]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        let deadline = Instant::now() + Duration::from_millis(500);
        while fleetd_infra::isolation::process_group_alive(pgid) && Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
        if fleetd_infra::isolation::process_group_alive(pgid) { let _ = fleetd_infra::isolation::kill_process_group(pgid); }
        Ok(true)
    }

    fn expect_launch(&self, attempt_id: &str) {
        if let Ok(mut launching) = self.launching.lock() {
            launching.insert(attempt_id.to_owned(), false);
        }
    }

    fn settled(&self, attempt_id: &str) {
        if let Ok(mut launching) = self.launching.lock() {
            launching.remove(attempt_id);
        }
    }

    fn is_attempt_alive(&self, attempt_id: &str) -> Option<bool> {
        if self.launching.lock().ok().is_some_and(|l| l.contains_key(attempt_id)) {
            return Some(true);
        }
        let guard = self.active.lock().ok()?;
        match guard.get(attempt_id) {
            Some(rc) => Some(fleetd_infra::isolation::process_group_alive(rc.pgid)),
            None => Some(false),
        }
    }

    fn observe_attempt(&self, attempt_id: &str) -> AttemptSight {
        // The launch window first: `execute` leaves it under the `active` lock it inserts under, so an attempt not in it
        // is in `active` by the time that lock is ours, or ended.
        if self.launching.lock().is_ok_and(|l| l.contains_key(attempt_id)) {
            return AttemptSight::Launching;
        }
        let Some((pgid, cg, log_path, scratch_dir)) = self.active.lock().ok().and_then(|guard| {
            guard.get(attempt_id).map(|rc| (rc.pgid, rc.job_cgroup.clone(), rc.log_path.clone(), rc.scratch_dir.clone()))
        }) else { return AttemptSight::Unread };
        let log_bytes = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let Some((cpu_usec, cpu_scope)) = process_tree_cpu_usec(pgid, cg.as_deref()) else { return AttemptSight::Unread };
        let expect = read_expect(&scratch_dir);
        let expect_min = expect.as_deref().and_then(|w| w.parse::<u64>().ok()).filter(|&m| m >= 1);
        let unmetered = if scratch_dir.join(crate::node_runner::DOCKER_WITNESS).exists() { vec!["docker".to_owned()] } else { Vec::new() };
        let waiting_on = if expect.as_deref() == Some(EXPECT_SERVICE) { Some(EXPECT_SERVICE) }
            else if waits_on_anothers_lock(&pgid_member_pids(pgid, cg.as_deref())) { Some("file-lock") } else { None };
        AttemptSight::Seen(AttemptObservation { log_bytes, cpu_usec, cpu_scope, box_cpu_usec: None, expect_min, waiting_on: waiting_on.map(str::to_owned), unmetered, disk: None, write_io: None, tmp_bytes: None, mem_bytes: None })
    }

    fn capture_attempt_snapshot(&self, attempt_id: &str, cap: usize, why: &str) -> Option<Vec<u8>> {
        let (pgid, cg, job_dir) = {
            let guard = self.active.lock().ok()?;
            let rc = guard.get(attempt_id)?;
            (rc.pgid, rc.job_cgroup.clone(), rc.job_dir.clone())
        };
        let pids = pgid_member_pids(pgid, cg.as_deref());
        Some(capture_process_snapshot(&pids, &[job_dir], cap, why))
    }

    fn resize_attempt(&self, attempt_id: &str, new_cores: u32) -> Result<u32, FabError> {
        let mut guard = self
            .active
            .lock()
            .map_err(|_| FabError::internal("executor lock poisoned"))?;
        if let Some(entry) = guard.get_mut(attempt_id) {
            entry.cores = new_cores;
            return Ok(new_cores);
        }
        Ok(new_cores)
    }
}

fn rel_path_escapes(rel: &str) -> bool {
    let mut depth: i32 = 0;
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

fn copy_local_artifact_entry(
    real_root: &Path,
    src: &Path,
    dst: &Path,
    rel_under_tree: &str,
    files: &mut BTreeMap<String, String>,
    total_bytes: &mut usize,
    max_bytes: usize,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| format!("stat failed: {e}"))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src).map_err(|e| format!("readlink failed: {e}"))?;
        if target.is_absolute() {
            return Err("symlink leaves its root".to_owned());
        }
        let resolved = fs::canonicalize(src).map_err(|e| format!("symlink resolve failed: {e}"))?;
        if !resolved.starts_with(real_root) {
            return Err("symlink leaves its root".to_owned());
        }
        let parent_rel = rel_under_tree.rsplit_once('/').map_or("", |(p, _)| p);
        let joined = if parent_rel.is_empty() {
            target.to_string_lossy().into_owned()
        } else {
            format!("{parent_rel}/{}", target.to_string_lossy())
        };
        if rel_path_escapes(&joined) {
            return Err("symlink leaves artifact tree".to_owned());
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst).map_err(|e| format!("symlink failed: {e}"))?;
        return Ok(());
    }
    if meta.file_type().is_dir() {
        fs::create_dir_all(dst).map_err(|e| format!("mkdir failed: {e}"))?;
        let mut entries: Vec<_> = fs::read_dir(src)
            .map_err(|e| format!("readdir failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("readdir entry failed: {e}"))?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = format!("{rel_under_tree}/{name}");
            copy_local_artifact_entry(
                real_root,
                &entry.path(),
                &dst.join(&name),
                &child_rel,
                files,
                total_bytes,
                max_bytes,
            )?;
        }
        return Ok(());
    }
    if !meta.file_type().is_file() {
        return Err("not a regular file or directory".to_owned());
    }
    let bytes = fleetd_infra::fs::read_regular(src).map_err(|e| format!("read failed: {e}"))?;
    let next_total = total_bytes.saturating_add(bytes.len());
    if next_total > max_bytes {
        return Err("artifact exceeds size cap".to_owned());
    }
    *total_bytes = next_total;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
    }
    fs::write(dst, &bytes).map_err(|e| format!("write failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = (meta.permissions().mode() & 0o777) | 0o600;
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
    }
    files.insert(rel_under_tree.to_owned(), sha256_hex(&bytes));
    Ok(())
}

fn collect_local_artifacts(
    req: &ExecutionRequest,
    effective_workdir: Option<&Path>,
    art_dir: &Path,
    max_bytes: usize,
) -> Result<bool, FabError> {
    fs::create_dir_all(art_dir)?;
    let tree_dir = art_dir.join("tree");
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let mut failed: BTreeMap<String, String> = BTreeMap::new();
    let base_wdir = match effective_workdir {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let mut total_bytes: usize = 0;
    for selector in &req.artifacts {
        if let Err(err) = validate_artifact_selectors(std::slice::from_ref(selector)) {
            failed.insert(selector.clone(), err.message);
            continue;
        }
        let (root, rest): (PathBuf, &str) = if let Some(r) = selector.strip_prefix("target/") {
            if let Some(ct) = req.env.get("CARGO_TARGET_DIR").filter(|s| !s.is_empty()) {
                (PathBuf::from(ct), r)
            } else {
                (base_wdir.clone(), selector.as_str())
            }
        } else if let Some(r) = selector.strip_prefix("worktree/") {
            (base_wdir.clone(), r)
        } else {
            (base_wdir.clone(), selector.as_str())
        };
        let Ok(real_root) = fs::canonicalize(&root) else {
            failed.insert(selector.clone(), "FileNotFoundError: artifact root missing".to_owned());
            continue;
        };
        let candidate = root.join(rest);
        let Ok(real_src) = fs::canonicalize(&candidate) else {
            failed.insert(selector.clone(), "FileNotFoundError: not found".to_owned());
            continue;
        };
        if !real_src.starts_with(&real_root) {
            failed.insert(selector.clone(), format!("ValueError: {selector} leaves its root"));
            continue;
        }
        let dst = tree_dir.join(selector);
        if let Err(why) = copy_local_artifact_entry(
            &real_root,
            &real_src,
            &dst,
            selector,
            &mut files,
            &mut total_bytes,
            max_bytes,
        ) {
            let _ = fs::remove_dir_all(&dst);
            let _ = fs::remove_file(&dst);
            files.retain(|k, _| k != selector && !k.starts_with(&format!("{selector}/")));
            failed.insert(selector.clone(), why);
        }
    }
    let manifest = json!({
        "v": 1,
        "job_id": req.job_id,
        "attempt_id": req.attempt_id,
        "files": files,
        "failed": failed,
        "build_host_libc": { "status": "unknown" },
    });
    let encoded = serde_json::to_vec(&manifest)?;
    let tmp = art_dir.join(".fabd-artifacts.json.tmp");
    fs::write(&tmp, &encoded)?;
    fs::rename(&tmp, art_dir.join(".fabd-artifacts.json"))?;
    Ok(!failed.is_empty())
}

// ---------------------------------------------------------------------------
// JobEngine
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DispatchWake {
    /// (rung since the last round, stopped)
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl DispatchWake {
    fn ring(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.0 = true;
            self.cv.notify_all();
        }
    }

    fn stop(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.1 = true;
            self.cv.notify_all();
        }
    }

    /// Wait for a ring or `poll`, whichever comes first; false once stopped.
    fn wait(&self, poll: Duration) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return false;
        };
        if !s.0 && !s.1 {
            s = match self.cv.wait_timeout(s, poll) {
                Ok((s, _)) => s,
                Err(_) => return false,
            };
        }
        s.0 = false;
        !s.1
    }
}

/// Each attempt's quiet stretch: its log and CPU as the stretch began, when that was, and whether it is a wait that holds the watch off.
type QuietTracker = Arc<Mutex<BTreeMap<String, (u64, u64, u64, bool)>>>;
type PersistedStopTarget = (String, Vec<String>, Option<String>);
type StopPlan = (String, Option<PersistedStopTarget>);
pub type CancelAuthorizer<'a> = &'a dyn Fn(&dyn FabStore, &str, &str) -> Result<(), FabError>;

/// The last marker projection: the directory, the lines by host, and when (ms).
type MarkerProjection = (String, BTreeMap<String, String>, u64);

/// Secondary index of non-terminal (`JobState::is_live()`) job IDs held on `JobEngine`.
///
/// Kept in deterministic `BTreeSet` key order (matching `StoreSnapshot::jobs` iteration order) so
/// hot-path dispatch, placement, grant-release, client-lost reaping, and silence-watchdog loops
/// iterate `O(active)` live jobs instead of scanning thousands of retained terminal rows.
#[derive(Debug, Default)]
struct ActiveJobIndex {
    ids: Arc<BTreeSet<String>>,
    tracked_len: usize,
    dirty: bool,
    #[cfg(test)]
    refreshes: usize,
    #[cfg(test)]
    visits: Arc<AtomicUsize>,
}

impl ActiveJobIndex {
    fn from_snapshot(snap: &StoreSnapshot) -> Self {
        let ids: BTreeSet<String> = snap
            .jobs
            .iter()
            .filter(|&(_, job)| job.state.is_live())
            .map(|(id, _)| id.clone())
            .collect();
        Self {
            ids: Arc::new(ids),
            tracked_len: snap.jobs.len(),
            dirty: false,
            #[cfg(test)]
            refreshes: 0,
            #[cfg(test)]
            visits: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn refresh(&mut self, snap: &StoreSnapshot) {
        let ids: BTreeSet<String> = snap
            .jobs
            .iter()
            .filter(|&(_, job)| job.state.is_live())
            .map(|(id, _)| id.clone())
            .collect();
        self.ids = Arc::new(ids);
        self.tracked_len = snap.jobs.len();
        self.dirty = false;
        #[cfg(test)]
        {
            self.refreshes = self.refreshes.saturating_add(1);
        }
    }

    fn sync_job(&mut self, snap: &StoreSnapshot, job_id: &str, inserted_new: bool) {
        if self.dirty {
            return;
        }
        let expected_len = self.tracked_len.saturating_add(usize::from(inserted_new));
        if snap.jobs.len() != expected_len {
            self.dirty = true;
            return;
        }
        let want = snap.jobs.get(job_id).is_some_and(|j| j.state.is_live());
        let have = self.ids.contains(job_id);
        if want != have {
            let set = Arc::make_mut(&mut self.ids);
            if want {
                set.insert(job_id.to_owned());
            } else {
                set.remove(job_id);
            }
        }
        self.tracked_len = snap.jobs.len();
    }

    fn snapshot_locked(index: &Arc<Mutex<Self>>, snap: &StoreSnapshot) -> LiveJobIds {
        match index.lock() {
            Ok(mut guard) => {
                if guard.dirty || guard.tracked_len != snap.jobs.len() {
                    guard.refresh(snap);
                }
                LiveJobIds {
                    ids: Arc::clone(&guard.ids),
                    #[cfg(test)]
                    visits: Arc::clone(&guard.visits),
                }
            }
            Err(_) => {
                let ids: BTreeSet<String> = snap
                    .jobs
                    .iter()
                    .filter(|&(_, job)| job.state.is_live())
                    .map(|(id, _)| id.clone())
                    .collect();
                LiveJobIds {
                    ids: Arc::new(ids),
                    #[cfg(test)]
                    visits: Arc::new(AtomicUsize::new(0)),
                }
            }
        }
    }

    fn sync_locked(index: &Arc<Mutex<Self>>, snap: &StoreSnapshot, job_id: &str, inserted_new: bool) {
        if let Ok(mut guard) = index.lock() {
            guard.sync_job(snap, job_id, inserted_new);
        }
    }

    fn mark_dirty_locked(index: &Arc<Mutex<Self>>) {
        if let Ok(mut guard) = index.lock() {
            guard.dirty = true;
        }
    }
}

struct LiveJobIds {
    ids: Arc<BTreeSet<String>>,
    #[cfg(test)]
    visits: Arc<AtomicUsize>,
}

impl LiveJobIds {
    fn iter<'a, 'b>(&'b self, snap: &'a StoreSnapshot) -> LiveJobsIter<'a, 'b> {
        LiveJobsIter {
            ids: self.ids.iter(),
            jobs: &snap.jobs,
            #[cfg(test)]
            visits: &self.visits,
        }
    }
}

struct LiveJobsIter<'a, 'b> {
    ids: std::collections::btree_set::Iter<'b, String>,
    jobs: &'a BTreeMap<String, JobRecord>,
    #[cfg(test)]
    visits: &'b AtomicUsize,
}

impl<'a, 'b> Iterator for LiveJobsIter<'a, 'b> {
    type Item = &'a JobRecord;

    fn next(&mut self) -> Option<Self::Item> {
        for id in self.ids.by_ref() {
            #[cfg(test)]
            self.visits.fetch_add(1, Ordering::Relaxed);
            if let Some(job) = self.jobs.get(id) {
                if job.state.is_live() {
                    return Some(job);
                }
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.ids.len()))
    }
}

pub struct JobEngine {
    /// When this engine started: a slot reading before `node.gc_timeout_s` past it never nets (scratch_by_host).
    started_ms: u64,
    config: FabConfig,
    store: Arc<Mutex<Box<dyn FabStore>>>,
    executor: Arc<dyn Executor>,
    job_feed: Arc<JobFeed>,
    dispatch_wake: Arc<DispatchWake>,
    watchdog_wake: Arc<DispatchWake>,
    /// One placement pass at a time: a pass lets go of the store lock between jobs (`round_share`).
    placing: Mutex<()>,
    /// The jobs whose node is being asked a resize, which is asked without the store lock (`one_move`).
    moving: (Mutex<BTreeSet<String>>, Condvar),
    lock_gauge: round_share::Gauge,
    lock_settings: Mutex<BTreeMap<&'static str, u64>>,
    /// Updated under the same store lock as placement, after a successful demand write.
    wants: Mutex<crate::node_lifecycle::WantIndex>,
    /// Per-node failure-isolation quarantine (`host -> unreachable_until_ms`).
    quarantined_nodes: Arc<Mutex<HashMap<String, u64>>>,
    /// Slice A (`node_runner`): live per-job memory claim accounting.
    memory_claims: Arc<Mutex<NodeRunnerClaims>>,
    /// Live hot-disk placement policy toggles (`placement.disk_claims`, `learned_scratch`, `disk_claims_written`).
    disk_policy: Arc<Mutex<compiler_use::DiskClaimPolicy>>,
    /// Slice B (`compiler_use`): per-custody scratch/memory end-use book & classifier catalog.
    scratch_book: Arc<Mutex<ScratchBook>>,
    compiler_catalog: CompilerUseCatalog,
    /// Slice C (`grant_release`): elastic grant-release round state and CPU usage samples.
    grant_tracker: Arc<Mutex<GrantRoundTracker>>,
    /// `job.kinds` as last read, beside the setting it was read from (`JobEngine::job_kinds`).
    kinds: Mutex<(Option<Value>, Arc<job_kinds::Table>)>,
    /// The families a job's command shows (`families_shown`), by job: a command never changes, and a placement round asks
    /// for each live job once per queued job and node, so a 100 KB script was parsed hundreds of times a round.
    families: Mutex<BTreeMap<String, Arc<[String]>>>,
    grant_states: Arc<Mutex<BTreeMap<String, RunningJobGrantState>>>,
    cpu_samples: Arc<Mutex<BTreeMap<String, Vec<CpuSample>>>>,
    /// What each kind's runs use while they start (`ramp_of` reads it). Taken after `cpu_samples` where both are held.
    start_use: Arc<Mutex<StartBook>>,
    /// Which scopes burst past their grants, as the node runner starts them (fabd's loaded policy).
    cpu_share: node_runner::CpuShare,
    /// Set once by `begin_drain`, before it takes the store lock; read under that lock by each placement of a dispatch round and by each attempt before it registers its launch.
    draining: Arc<AtomicBool>,
    /// A rollback's dispatch pause, a lease (`pause_dispatch_lease`): read at the drain fence's two points, each
    /// placement of a round and each launch registration, under the same store lock; lifted by its resume or its deadline.
    dispatch_lease: Arc<Mutex<DispatchLease>>,
    /// Live `placement.job_tmp_min_mb` floor (default 4096 MiB): the least RAM tmp a job of unknown need gets (crate::job_tmp::Rules).
    job_tmp_min_mb: AtomicU64,
    disk_full_requeue: Arc<AtomicBool>,
    attempt_pool: Arc<Pool>,
    /// Start timestamp and per-job active follower counts (`job_id -> (active_waits, last_wait_ms)`).
    started_at_ms: u64,
    followers: Mutex<BTreeMap<String, (usize, Option<u64>)>>,
    /// Silence watchdog tracker: `attempt_id -> (log_bytes, cpu_usec, quiet_since_ms)`.
    job_quiet: QuietTracker,
    silence_clock: Mutex<SilenceClock>,
    /// Where each lane and main stood at their newest submits (`overtaken`).
    lane_heads: Mutex<overtaken::Heads>,
    /// Duty 3 placement-health sensor state (latch + 15-min duration tracking + schedule clock).
    placement_health: Arc<Mutex<crate::placement_health::PlacementHealthState>>,
    /// The maintenance markers last projected (`node.maint_marker_dir`, the lines by host, when): a round rereads the
    /// disk only on a change or past `node.maint_marker_check_s`.
    maint_markers: Mutex<Option<MarkerProjection>>,
    /// Job id -> what each queued job its nodes' claims refused waits for (`ClaimWait`), set by each dispatch round's
    /// placement and read by the one resize round (`run_grant_release_round`).
    claim_waits: Mutex<BTreeMap<String, ClaimWait>>,
    /// (waiter job id, host) -> each continuing wait's `ClaimWait::reclaim_asks` as the current placement pass began (the pass rebuilds claim_waits).
    wait_credit: Mutex<BTreeMap<(String, String), u32>>,
    unplaced: Arc<Mutex<unplaced::Book>>,
    booking_notice_busy: Arc<AtomicBool>,
    expiry_notices: Arc<Mutex<booking_notice::Attempts>>,
    /// Every placement refusal, bounded (`crate::pass_overs`): read by `status.read` `pass_overs`.
    pass_overs: Mutex<crate::pass_overs::Table>,
    /// Waiting land gate -> the node kept for it (`calm_hold`), so the next pass keeps the same one. A restart picks again.
    calm_kept: Mutex<BTreeMap<String, String>>,
    /// Attempts whose attempt thread will still write their end: entered when the thread registers the launch and left
    /// when it commits the attempt's end, both under the store lock (a thread that unwinds leaves it too). A RUNNING job
    /// whose attempt is here is owned, even in the moment its process has exited and its end is not yet written, so the
    /// placement-health `stuck` sensor judges only RUNNING jobs no thread will finish.
    attempts_in_flight: Arc<Mutex<BTreeSet<String>>>,
    /// Non-terminal (`JobState::is_live()`) job ID index kept synchronized with `StoreSnapshot::jobs`.
    active_jobs: Arc<Mutex<ActiveJobIndex>>,
    /// What each project was told it asks and nothing reads (`tell_unread`): once per fabd run, not once per job.
    told_unread: Mutex<BTreeSet<String>>,
}

/// Holds one attempt in `JobEngine::attempts_in_flight` for its attempt thread; dropping it (the thread's end, or an
/// unwind) lets the attempt go.
struct InFlight(Arc<Mutex<BTreeSet<String>>>, String);

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut set) = self.0.lock() { set.remove(&self.1); }
    }
}

pub(crate) struct FollowerGuard<'a> {
    followers: &'a Mutex<BTreeMap<String, (usize, Option<u64>)>>,
    job_id: String,
    pub(crate) terminal: bool,
}

impl Drop for FollowerGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.followers.lock() {
            if let Some(entry) = map.get_mut(&self.job_id) {
                entry.0 = entry.0.saturating_sub(1);
                entry.1 = Some(now_ms());
                if self.terminal && entry.0 == 0 {
                    map.remove(&self.job_id);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct JobTmpAsk { scratch_ask_bytes: u64, unsandboxed: bool, user_manager: bool, filled: bool, isolated_memory_bytes: Option<u64> }

fn tmp_ask_from_extra(extra: &BTreeMap<String, Value>, scratch_ask_bytes: u64) -> JobTmpAsk {
    JobTmpAsk {
        scratch_ask_bytes,
        unsandboxed: requirements::effective_unsandboxed(extra),
        user_manager: requirements::effective_user_manager(extra),
        filled: crate::job_tmp::filled(extra).is_some(),
        isolated_memory_bytes: JobEngine::extract_u64_extra(extra, "isolated_memory_bytes", "isolated_memory_bytes"),
    }
}

#[cfg(test)]
thread_local! {
    /// The commands this thread has read for their families.
    static COMMANDS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl JobEngine {
    pub fn new(
        config: FabConfig,
        store: Arc<Mutex<Box<dyn FabStore>>>,
        executor: Arc<dyn Executor>,
    ) -> Self {
        let source = Arc::downgrade(&store);
        executor.bind_wall_lookup(Arc::new(move |req| {
            let store = source.upgrade()?;
            let guard = store.lock().ok()?;
            let job = guard.snapshot().jobs.get(&req.job_id)?;
            if job.current_attempt_id.as_deref() != Some(&req.attempt_id) { return None; }
            job.extra.get(WALL_BY_KEY)?.as_u64()
        }));
        let mem_policy = config.memory_policy.clone();
        let boot_lease = DispatchLease::at_boot(&config.data_dir);
        let start_use = store.lock().map(|g| {
            let snap = g.snapshot();
            StartBook::of(snap.jobs.values(), StartRules::read(|k| snap.settings.get(k).or_else(|| config.extra.get(k))).kept)
        }).unwrap_or_default();
        let mut dp = config.disk_policy.clone();
        dp.disk_claims = config.disk_claims;
        dp.learned_scratch = config.learned_scratch;
        let mut book_policy = config.book_policy.clone();
        book_policy.learned_scratch &= dp.learned_scratch;
        let job_tmp_min_mb = config.job_tmp_min_mb;
        let disk_full_requeue = Arc::new(AtomicBool::new(config.disk_full_requeue));
        // One thread holds each attempt for its whole run (launch, execute, record its end), so this pool's size is a cap
        // on RUNNING jobs, never on launches. It has none: cores and placement bound what runs, and
        // dispatch.launch_workers bounds what is still launching (grant_release::classify_pass_over, at dispatch).
        let attempt_pool = Arc::new(Pool::new(PoolConfig {
            max_workers: usize::MAX,
            thread_name_prefix: "fab-attempt".to_owned(),
            queue: None,
            queue_age_s: None,
        }));
        let active_jobs = Arc::new(Mutex::new(Self::boot_active_jobs(&store)));
        let waits = Self::boot_pass_overs(&store);
        let job_feed = JobFeed::attach(&store);
        Self {
            started_ms: now_ms(),
            scratch_book: Arc::new(Mutex::new(Self::boot_book(&config, &store, book_policy))),
            wants: Mutex::new(crate::node_lifecycle::WantIndex::at_boot(
                &config.data_dir.join("demand"), (now_ms() / 1000) as i64, config.node_lifecycle.demand_ttl_s,
            )),
            cpu_share: node_runner::CpuShare::read(&config),
            config, store, executor,
            job_feed,
            dispatch_wake: Arc::new(DispatchWake::default()),
            watchdog_wake: Arc::new(DispatchWake::default()),
            placing: Mutex::new(()), moving: (Mutex::new(BTreeSet::new()), Condvar::new()), lock_gauge: Default::default(), lock_settings: Mutex::new(BTreeMap::new()),
            quarantined_nodes: Arc::new(Mutex::new(HashMap::new())),
            memory_claims: Arc::new(Mutex::new(NodeRunnerClaims::new(mem_policy))),
            disk_policy: Arc::new(Mutex::new(dp)),
            compiler_catalog: CompilerUseCatalog::default(),
            grant_tracker: Arc::new(Mutex::new(GrantRoundTracker::new())),
            kinds: Mutex::new((None, Arc::new(job_kinds::Table::shipped()))),
            families: Mutex::default(),
            grant_states: Arc::new(Mutex::new(BTreeMap::new())),
            cpu_samples: Arc::new(Mutex::new(BTreeMap::new())),
            start_use: Arc::new(Mutex::new(start_use)),
            draining: Arc::new(AtomicBool::new(false)),
            dispatch_lease: Arc::new(Mutex::new(boot_lease)),
            job_tmp_min_mb: AtomicU64::new(job_tmp_min_mb),
            disk_full_requeue,
            attempt_pool,
            started_at_ms: now_ms(),
            followers: Mutex::new(BTreeMap::new()),
            job_quiet: Arc::new(Mutex::new(BTreeMap::new())),
            silence_clock: Mutex::new(SilenceClock::default()),
            lane_heads: Mutex::new(overtaken::Heads::default()),
            placement_health: Arc::new(Mutex::new(crate::placement_health::PlacementHealthState::new(now_ms()))),
            attempts_in_flight: Arc::new(Mutex::new(BTreeSet::new())),
            active_jobs,
            claim_waits: Mutex::new(BTreeMap::new()),
            wait_credit: Mutex::new(BTreeMap::new()),
            maint_markers: Mutex::new(None),
            unplaced: Arc::default(),
            booking_notice_busy: Arc::default(),
            expiry_notices: Arc::default(),
            pass_overs: Mutex::new(waits),
            calm_kept: Mutex::default(),
            told_unread: Mutex::default(),
        }
    }

    /// What the jobs still waiting had waited on before this fabd started, off their records.
    fn boot_pass_overs(store: &Arc<Mutex<Box<dyn FabStore>>>) -> crate::pass_overs::Table {
        let mut table = crate::pass_overs::Table::default();
        if let Ok(guard) = store.lock() {
            let now = now_ms();
            for job in guard.snapshot().jobs.values().filter(|j| !j.state.is_terminal()) {
                if let Some(waits) = job.extra.get(crate::pass_overs::WAITED_ON_KEY) { table.take_back(now, &job.job_id, &job.project, waits); }
            }
        }
        table
    }

    fn boot_active_jobs(store: &Arc<Mutex<Box<dyn FabStore>>>) -> ActiveJobIndex {
        store
            .lock()
            .map(|guard| ActiveJobIndex::from_snapshot(guard.snapshot()))
            .unwrap_or_default()
    }

    fn live_job_ids(&self, snap: &StoreSnapshot) -> LiveJobIds {
        ActiveJobIndex::snapshot_locked(&self.active_jobs, snap)
    }

    pub(crate) fn sync_active_job(&self, snap: &StoreSnapshot, job_id: &str, inserted_new: bool) {
        ActiveJobIndex::sync_locked(&self.active_jobs, snap, job_id, inserted_new);
    }

    pub(crate) fn mark_active_jobs_dirty(&self) {
        ActiveJobIndex::mark_dirty_locked(&self.active_jobs);
    }

    fn commit_store(&self, store: &mut dyn FabStore) -> Result<(), FabError> {
        let res = store.commit();
        if res.is_err() {
            self.mark_active_jobs_dirty();
        }
        res
    }

    fn boot_book(config: &FabConfig, store: &Arc<Mutex<Box<dyn FabStore>>>, policy: compiler_use::BookPolicy) -> ScratchBook {
        let mut book = ScratchBook::new(policy);
        let mut runs: Vec<(u64, KindKey, Sample, bool)> = Vec::new();
        let mut fills = Vec::new();
        let mut seed = config.extra.get(SCRATCH_SEED_FILE).cloned();
        if let Ok(mut guard) = store.lock() {
            crate::write_rate::Policy::read(config, guard.snapshot()).restore(guard.snapshot_mut(), now_ms());
            // As the other live keys are read: the store's settings (config.set) over the config.
            if let Some(live) = guard.snapshot().settings.get(SCRATCH_SEED_FILE) { seed = Some(live.clone()); }
            runs = guard.snapshot().jobs.values()
                .filter(|j| matches!(j.state, JobState::Succeeded | JobState::Failed))
                .filter_map(|j| Self::book_sample(config, j).map(|(key, sample, terminal)| (j.finished_ms.unwrap_or(0), key, sample, terminal)))
                .collect();
            fills = guard.snapshot().jobs.values().filter_map(|j| Some((Self::kind_key(j), crate::job_tmp::filled(&j.extra)?.1))).collect();
        }
        for (key, t) in fills { book.learn_tmp_full(&key, t); }
        let seed = seed.as_ref().and_then(Value::as_str).unwrap_or(DEFAULT_SCRATCH_SEED_FILE);
        if !seed.is_empty() {
            if let Err(err) = crate::resource_meter::settle(&config.data_dir.join(seed), config.book_policy.meter_runs.max(config.book_policy.learned_claim_runs),
                config.book_policy.meter_max_rows, config.state_file_mode) {
                eprintln!("fabd: resource meter: the newest runs are not in the scratch seed: {err}");
            }
            let folded: BTreeSet<String> = runs.iter().map(|r| r.2.job_id.clone()).filter(|id| !id.is_empty()).collect();
            if let Some(doc) = fs::read(config.data_dir.join(seed)).ok().and_then(|raw| serde_json::from_slice::<Value>(&raw).ok()) {
                runs.extend(compiler_use::prior_samples(&doc).into_iter().filter(|(_, _, sample)| !folded.contains(&sample.job_id))
                    .map(|(at, key, sample)| (at, key, sample, true)));
            }
        }
        // One history in the order it happened: a kind and a node keep their newest runs whichever fabd measured them.
        runs.sort_by_key(|r| r.0);
        for (_, key, sample, terminal) in runs {
            if terminal { book.learn_terminal(key, sample); } else { book.learn(key, sample); }
        }
        book
    }

    pub(crate) fn store_ref(&self) -> &Arc<Mutex<Box<dyn FabStore>>> { &self.store }
    pub(crate) fn config_ref(&self) -> &FabConfig { &self.config }
    pub(crate) fn placement_health_state(&self) -> &Arc<Mutex<crate::placement_health::PlacementHealthState>> { &self.placement_health }
    /// Read under the store lock, beside the snapshot it qualifies (see the field).
    pub(crate) fn attempts_in_flight(&self) -> &Arc<Mutex<BTreeSet<String>>> { &self.attempts_in_flight }
    pub(crate) fn launch_wait(&self, attempt_id: &str) -> Option<LaunchWait> { self.executor.launch_wait(attempt_id) }
    pub(crate) fn log_unread(&self, attempt_id: &str) -> Option<String> { self.executor.log_unread(attempt_id) }

    pub(crate) fn executor_attempt_alive(&self, attempt_id: &str) -> Option<bool> { self.executor.is_attempt_alive(attempt_id) }
    pub(crate) fn clear_job_claims(&self, job_id: &str) {
        if let Ok(mut c) = self.memory_claims.lock() { c.unplace(job_id); }
        if let Ok(mut g) = self.grant_states.lock() { g.remove(job_id); }
        if let Ok(mut s) = self.cpu_samples.lock() { s.remove(job_id); }
    }
    pub fn run_placement_health_at(&self, ts_ms: u64) -> Result<crate::placement_health::PlacementHealthReport, FabError> {
        crate::placement_health::run_sweep(self, ts_ms)
    }
    pub(crate) fn maybe_run_placement_health(&self, ts_ms: u64) -> Result<Option<crate::placement_health::PlacementHealthReport>, FabError> {
        crate::placement_health::maybe_run_scheduled(self, ts_ms)
    }

    pub(crate) fn lock_store(&self) -> Result<std::sync::MutexGuard<'_, Box<dyn FabStore>>, FabError> {
        let asked = Instant::now();
        let guard = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"));
        self.note_lock_wait(asked.elapsed());
        guard
    }

    /// Mark the engine draining without acquiring the store lock (used by `FabService::drop`
    /// before `stop_dispatch` so in-flight dispatch rounds and unlaunched attempts withdraw cleanly).
    pub(crate) fn mark_draining(&self) {
        self.draining.store(true, Ordering::SeqCst);
    }

    /// Fence dispatch for a service drain: once this returns, no dispatch round places a job and no dispatched attempt
    /// registers a launch. The flag is set before the store lock is taken, so a round or an attempt holding the lock now
    /// reads it at its next placement or registration, and one that takes the lock later reads it too. Jobs already
    /// launched run on; a dispatched job whose attempt had not launched goes back to the queue (`withdraw_launch`).
    pub fn begin_drain(&self) {
        self.draining.store(true, Ordering::SeqCst);
        self.stop_dispatch();
        // The fence: wait out whichever round or launch registration holds the store now.
        drop(self.store.lock());
        self.executor.handoff_remote_attempts();
    }

    /// Whether `begin_drain` has been called.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// The drain fence, reversible and leased, for a rollback or the fabd-node pass's drain before
    /// a restart (fabd_node.rs drain_for_restart); `reason` says which, in each queued job's reason. Once this returns no round places a
    /// job and no dispatched attempt registers a launch (one that had not launched goes back to the queue), as
    /// `begin_drain`, but only until the lease's deadline: `now + ttl_ms`, never past `not_after_ms`, the deadline the
    /// client set when it issued this request. Pausing again under the held id renews it. Refused: a request past its own
    /// deadline, an id a resume already cancelled (until that cancel lapses), and another id's lease in force. Nothing is
    /// written: no hold, no booking moves. -> the lease's deadline (ms).
    pub fn pause_dispatch_lease(&self, id: &str, reason: Option<&str>, not_after_ms: u64, ttl_ms: u64) -> Result<u64, String> {
        let now = now_ms();
        {
            let mut lease = self.dispatch_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            lease.lapse(now);
            if now >= not_after_ms {
                return Err(format!("pause {id} arrived past its own deadline ({not_after_ms}, now {now})"));
            }
            if lease.cancelled.contains_key(id) {
                return Err(format!("pause {id} was cancelled by its resume"));
            }
            if let Some(held) = lease.held.as_ref().filter(|h| h.id != id) {
                return Err(format!("dispatch is paused under another lease, {}", held.id));
            }
            let until = now.saturating_add(ttl_ms).min(not_after_ms);
            // Pausing again under the held id renews it and keeps the reason it was given unless this one says another.
            let reason = reason.filter(|r| !r.trim().is_empty()).map(str::to_owned)
                .or_else(|| lease.held.as_mut().and_then(|h| h.reason.take()));
            lease.held = Some(DispatchHold { id: id.to_owned(), until, not_after: not_after_ms, reason });
        }
        // The fence: wait out whichever round or launch registration holds the store now.
        drop(self.store.lock());
        Ok(self.dispatch_lease().map_or(now, |(_, until)| until))
    }

    /// Extend the lease `id` holds now to `now + ttl_ms`, never past `not_after_ms`. Only a lease in force under `id` is
    /// renewed: once it has lapsed (its holder stalled past the TTL, and a round may have placed work since) the renew is
    /// refused and nothing is paused, so a lapsed lease is never taken again. -> the lease's deadline (ms).
    pub fn renew_dispatch_lease(&self, id: &str, not_after_ms: u64, ttl_ms: u64) -> Result<u64, String> {
        let now = now_ms();
        let mut lease = self.dispatch_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        lease.lapse(now);
        if now >= not_after_ms {
            return Err(format!("renew {id} arrived past its own deadline ({not_after_ms}, now {now})"));
        }
        match lease.held.as_mut() {
            Some(h) if h.id == id => {
                h.until = now.saturating_add(ttl_ms).min(not_after_ms);
                h.not_after = not_after_ms;
                Ok(h.until)
            }
            Some(h) => Err(format!("dispatch is paused under another lease, {}", h.id)),
            None => Err(format!("renew {id}: the lease is not held (lapsed, resumed, or never taken)")),
        }
    }

    /// End the lease `id` names, in one transition: a held lease under it is released, another id's lease in force is
    /// refused, and either way `id` is cancelled, so a pause under it that arrives late (an independent connection, a
    /// renewal whose reply was lost) is refused rather than pausing anew. The cancel lasts as long as such a request can
    /// still be accepted: until `cancel_until_ms`, the latest deadline its client issued under `id`, and never less
    /// than `ttl_ms` (a TTL set shorter than the client's deadlines must not forget the cancel first).
    pub fn resume_dispatch_lease(&self, id: &str, ttl_ms: u64, cancel_until_ms: Option<u64>) -> Result<(), String> {
        let now = now_ms();
        {
            let mut lease = self.dispatch_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            lease.lapse(now);
            if let Some(held) = lease.held.as_ref().filter(|h| h.id != id) {
                return Err(format!("dispatch is paused under another lease, {}", held.id));
            }
            lease.held = None;
            let until = now.saturating_add(ttl_ms).max(cancel_until_ms.unwrap_or(0));
            // A second resume never shortens a cancel an earlier one set.
            let cancel = lease.cancelled.entry(id.to_owned()).or_insert(0);
            *cancel = (*cancel).max(until);
        }
        self.ring_dispatch();
        Ok(())
    }

    /// The lease in force: its id and deadline (ms).
    pub fn dispatch_lease(&self) -> Option<(String, u64)> {
        let mut lease = self.dispatch_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        lease.lapse(now_ms());
        lease.held.as_ref().map(|h| (h.id.clone(), h.until))
    }

    /// The pause in force as a queued job's reason (`DispatchLease::words`): who holds it, why, and for how long more.
    pub fn dispatch_pause_words(&self) -> Option<String> {
        DispatchLease::words(&self.dispatch_lease)
    }

    pub fn is_dispatch_paused(&self) -> bool {
        DispatchLease::in_force(&self.dispatch_lease)
    }

    fn is_node_quarantined(&self, host: &str, now: u64, prune: bool) -> bool {
        let Ok(mut guard) = self.quarantined_nodes.lock() else {
            return false;
        };
        if let Some(&until) = guard.get(host) {
            if until > now {
                return true;
            }
            if prune { guard.remove(host); }
        }
        false
    }

    /// Quarantine `host` in the shared engine quarantine map until `until_ms`.
    pub fn quarantine_node(&self, host: &str, until_ms: u64) {
        if let Ok(mut guard) = self.quarantined_nodes.lock() {
            guard.insert(host.to_owned(), until_ms);
        }
    }

    /// Clear `host` from the shared engine quarantine map (e.g. on healthy probe recovery).
    pub fn unquarantine_node(&self, host: &str) {
        if let Ok(mut guard) = self.quarantined_nodes.lock() {
            guard.remove(host);
        }
    }

    /// Return whether `host` is currently quarantined at `now_ms()`.
    pub fn is_quarantined(&self, host: &str) -> bool {
        self.is_node_quarantined(host, now_ms(), true)
    }

    /// Record a completed attempt's wall time, keeping what the rules that learn from it still read (run_history::Keep), and
    /// refresh each node's `measured_wall_ratio` (measured_speed).
    pub fn record_wall_sample(snap: &mut StoreSnapshot, sample: WallSample, config: &FabConfig) {
        let finished_ms = sample.finished_ms;
        let keep = crate::run_history::Keep::of(config, snap);
        snap.wall_samples.record(WallSample { actual_ms: sample.actual_ms.max(1), ..sample }, &keep);
        let speeds = crate::measured_speed::measured_speeds(snap, finished_ms, &crate::measured_speed::SpeedPolicy::of(config));
        for (h, node) in &mut snap.nodes {
            // Display only. Placement reads the speed live (measured_speed_now), so a job finishing never stamps
            // measured_at_ms: a node no probe refreshes would read "stale" one reading_max_age_ms later and be held
            // from new work forever (no job can refresh it).
            node.measured_wall_ratio = speeds.get(h).map(crate::measured_speed::MeasuredSpeed::wall_ratio);
        }
    }

    /// placement.floor_reads_measured_speed, live from the settings store over the fabd policy.
    fn floor_reads_measured_speed(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get(FLOOR_READS_MEASURED).and_then(Value::as_bool).unwrap_or(self.config.floor_reads_measured_speed)
    }

    /// Every node's speed as a speed floor reads it at `now`, by host: the one owner of the floor's speed, read by place_among (every floor test, the finish estimate beside it, the relaxed-floor rank and note), calm_hold and floor_kept_off.
    fn floor_speeds(&self, snap: &StoreSnapshot, now: u64) -> BTreeMap<String, FloorSpeed> {
        let policy = crate::measured_speed::SpeedPolicy::of(&self.config);
        let measured = if self.floor_reads_measured_speed(snap) { crate::measured_speed::measured_speeds(snap, now, &policy) } else { BTreeMap::new() };
        snap.nodes.values().map(|n| {
            let factor = measured.get(&n.host)
                .filter(|m| m.comparisons >= 2 && m.weight >= policy.prior && m.factor.is_finite() && m.factor > 0.0)
                .map(|m| m.factor);
            (n.host.clone(), FloorSpeed::new(n, factor))
        }).collect()
    }

    /// The node's measured speed at `now` (measured_speed), or None (Unknown: no comparison, or the half-life is 0).
    pub(crate) fn measured_speed_now(&self, snap: &StoreSnapshot, host: &str, now: u64) -> Option<crate::measured_speed::MeasuredSpeed> {
        crate::measured_speed::measured_speed(snap, host, now, &crate::measured_speed::SpeedPolicy::of(&self.config))
    }

    /// Synthesize a virtual `local` node when a one-machine fleet has zero remote nodes.
    fn synthetic_local_node(&self) -> NodeRecord {
        let min_cores = self
            .config
            .land_reserve_cores_for("local")
            .saturating_add(2);
        let total_cores = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4)
            .max(min_cores);
        NodeRecord {
            host: "local".to_owned(),
            total_cores,
            status: NodeStatus::Online,
            pinned_project: None,
            maintenance_reason: None,
            down_reason: None,
            labels: BTreeMap::new(),
            last_seen_ms: now_ms(),
            disk_total_bytes: 0,
            disk_used_bytes: 0,
            memory_total_bytes: 0,
            memory_available_bytes: 0,
            memory_slice_max_bytes: None,
            tmp_tmpfs_mb: None,
            gc_runs: 0,
            measured_load_1m: None,
            measured_speed_milli: None,
            catalog_speed_milli: Some(1000),
            measured_idle_pct: None,
            cpu_pressure_some_pct: None,
            measured_wall_ratio: None,
            measured_at_ms: None,
            sibling_max_cpu_weight: None,
            fab_slice_cpu_weight: None,
            executor: Some("local".to_owned()),
            io_pressure_full_pct: None,
            memory_pressure_full_pct: None,
            stall_source: None,
            extra: BTreeMap::new(),
        }
    }

    pub fn notify_drain(&self) {
        self.job_feed.end();
    }

    pub(crate) fn job_feed(&self) -> &Arc<JobFeed> { &self.job_feed }

    /// Presence on a job for as long as the guard lives: an attached job with nobody present is reaped (reap_client_lost).
    pub(crate) fn follow(&self, job_id: &str) -> FollowerGuard<'_> {
        if let Ok(mut map) = self.followers.lock() {
            let entry = map.entry(job_id.to_owned()).or_insert((0, None));
            entry.0 = entry.0.saturating_add(1);
        }
        FollowerGuard { followers: &self.followers, job_id: job_id.to_owned(), terminal: false }
    }

    fn new_id(prefix: &str) -> Result<String, FabError> {
        let bytes = random_bytes::<12>()?;
        Ok(format!("{prefix}_{}", hex_encode(&bytes)))
    }

    /// Return a node's reading age in ms if fresh, or a reason why it is Unknown (never read or stale).
    fn reading_age(config: &FabConfig, node: &NodeRecord, now: u64) -> Result<u64, String> {
        let Some(at) = node.measured_at_ms else {
            return Err("never read".to_owned());
        };
        let age = now.saturating_sub(at);
        if config.reading_max_age_ms > 0 && age > config.reading_max_age_ms {
            return Err(format!(
                "stale age={age}ms (>{}ms)",
                config.reading_max_age_ms
            ));
        }
        Ok(age)
    }

    pub(crate) fn note_want(&self, label: &str, cores: u32, now_s: i64) {
        self.wants.lock().unwrap_or_else(|e| e.into_inner()).update(label, cores, now_s, self.config.node_lifecycle.demand_ttl_s);
    }

    pub(crate) fn wanted_cores(&self, host: &str, now: u64) -> u32 {
        self.wants.lock().unwrap_or_else(|e| e.into_inner()).cores(host, (now / 1000) as i64)
    }

    /// Compute cores currently in use by live jobs on `host` (full-scan oracle for tests).
    #[cfg(test)]
    fn used_cores_on_host(store: &dyn FabStore, host: &str) -> (u32, Vec<String>) {
        let mut used = 0u32;
        let mut blocking = Vec::new();
        for job in store.snapshot().jobs.values() {
            if job.state.is_live() && job.assigned_host.as_deref() == Some(host) {
                used = used.saturating_add(job.allocated_cores);
                blocking.push(job.job_id.clone());
            }
        }
        (used, blocking)
    }

    pub(crate) fn used_cores_on_host_live(&self, snap: &StoreSnapshot, host: &str) -> (u32, Vec<String>) {
        let mut used = 0u32;
        let mut blocking = Vec::new();
        let live = self.live_job_ids(snap);
        for job in live.iter(snap) {
            if job.assigned_host.as_deref() == Some(host) {
                used = used.saturating_add(job.allocated_cores);
                blocking.push(job.job_id.clone());
            }
        }
        (used, blocking)
    }

    /// Compute live hot-disk scratch claims `(total_claims, reserve_claims)` on `host`, as placement and refusals read
    /// them: the total is what each live job is still charged (`DiskClaim::unpaid`); reserve_claims is the whole claims of
    /// the jobs that take the land reserve, which is what they use of it.
    pub fn disk_claims_on_host(&self, store: &dyn FabStore, host: &str) -> (u64, u64) {
        let (total, reserve, _) = self.disk_claims_summary(store, host, "", now_ms(), ScratchVolume::Hot);
        (total, reserve)
    }

    /// What a node keeps free for one of its jobs that still writes all it was placed on after quiet readings: the most
    /// any one of them gave up, no more than node.expected_disk_gb.
    fn kept_for_one(&self, given_up: u64) -> u64 { given_up.min(self.expected_disk_bytes()) }

    /// `volume`: only the jobs whose rooms that volume of the node holds (ScratchVolume::of); the two are never summed.
    fn disk_claims_summary(&self, store: &dyn FabStore, host: &str, exclude_key: &str, now: u64, volume: ScratchVolume) -> (u64, u64, usize) {
        let dp = self.disk_policy.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.disk_policy.clone());
        if !dp.disk_claims {
            return (0, 0, 0);
        }
        let (mut total, mut reserve, mut claimers, mut given_up) = (0u64, 0u64, 0usize, 0u64);
        let snap = store.snapshot();
        // Hot-store slot_now readings belong strictly to the hot tier; never credit them against overflow volume claims.
        let slot_now = (volume == ScratchVolume::Hot).then(|| self.slot_now_on(snap, host)).flatten();
        let raise = if self.live_setting(snap, MEASURED_CLAIM).and_then(Value::as_bool).unwrap_or(DEFAULT_MEASURED_CLAIM) { self.expected_disk_bytes() } else { 0 };
        let live = self.live_job_ids(snap);
        for job in live.iter(snap) {
            if job.assigned_host.as_deref() != Some(host) || job.job_id == exclude_key { continue; }
            // A spilled land gate's room is the overflow volume's claim; its warm slot's refill in place is the hot store's.
            let (unpaid, whole) = if ScratchVolume::of(job) == volume { let c = self.charged_disk(snap, job, slot_now.as_ref(), now); given_up = given_up.max(c.given_up); (c.unpaid, c.claim) }
                else if volume == ScratchVolume::Hot { let c = ScratchVolume::hot_claim(job, slot_now.as_ref(), raise); (c, c) } else { continue };
            if unpaid > 0 {
                claimers += 1;
            }
            total = total.saturating_add(unpaid);
            // Whole, what it wrote included: that came out of the reserve. Taking only the unpaid part off it grew the reserve
            // back as the job wrote, beside a free space that already lacked those bytes.
            if self.serves_first(job) {
                reserve = reserve.saturating_add(whole);
            }
        }
        (total.saturating_add(self.kept_for_one(given_up)), reserve, claimers)
    }

    fn land_disk_reserve_on(&self, host: &str, disk_total: u64, disk_keep: u64) -> LandDiskReserve {
        let ceiling = self.config.land_disk_reserve_gb_for(host).saturating_mul(crate::BYTES_PER_GIB);
        let half_above_floor = disk_total.saturating_sub(disk_keep) / 2;
        if ceiling == 0 { return LandDiskReserve { ceiling, half_above_floor, ..LandDiskReserve::default() }; }
        let book = self.scratch_book.lock().ok().and_then(|book| book.land_need().map(|(bytes, kind)| (bytes, kind.to_owned())));
        let bytes = book.as_ref().map_or(ceiling, |(b, _)| (*b).min(ceiling)).min(half_above_floor);
        LandDiskReserve { bytes, ceiling, half_above_floor, book }
    }

    /// Compute available cores for a job on `node`, respecting `land_reserve`, `land_disk_reserve_gb`,
    /// bookings, holds, status, and live `node_runner::NodeRunnerClaims` memory admission.
    // The blocker is the queue's answer, built once per placement pass; boxing it buys nothing here.
    #[allow(clippy::too_many_arguments)]
    fn build_disk_refusal(&self, store: &dyn FabStore, host: &str, free_bytes: u64, needs: &PlacementNeeds<'_>, keep_bytes: u64, min_free_gb: u64, dp: &compiler_use::DiskClaimPolicy, now: u64) -> (Value, String) {
        let cap = self.config.disk_refusal_claims_max;
        let (mut gross, mut unpaid, mut read, mut unread, mut given_up) = (0u64, 0u64, 0u64, 0u64, 0u64);
        let mut sources: BTreeMap<String, u64> = BTreeMap::new();
        let mut claims: Vec<Value> = Vec::new();
        let snap = store.snapshot();
        let slot_now = self.slot_now_on(snap, host);
        let live = self.live_job_ids(snap);
        for job in live.iter(snap) {
            if job.assigned_host.as_deref() != Some(host) || job.job_id == needs.exclude_key || ScratchVolume::of(job) != ScratchVolume::Hot { continue; }
            let c = self.charged_disk(snap, job, slot_now.as_ref(), now);
            let g = c.claim;
            gross = gross.saturating_add(g);
            unpaid = unpaid.saturating_add(c.unpaid);
            given_up = given_up.max(c.given_up);
            // What it was last read to hold: the reading unpaid_disk credits when fresh, beside its claim.
            let reading = job.extra.get("disk_reading").and_then(|v| serde_json::from_value::<DiskReading>(v.clone()).ok())
                .filter(|r| job.current_attempt_id.as_deref() == Some(r.attempt.as_str()));
            let written = reading.as_ref().map(|r| r.obs.total());
            let age_s = reading.as_ref().map(|r| now.saturating_sub(r.at_ms) / 1000);
            if written.is_some() { read += 1 } else { unread += 1 }
            let src = if c.slot_now.is_some() { "warm slot as leased, held now" } else if g != job.scratch_bytes && !job.extra.contains_key(SLOT_LEASE_KEY) { "measured attempt peak" } else { job.extra.get("disk_claim_source").and_then(Value::as_str).unwrap_or("ask (not placed by this fabd)") }.to_owned();
            *sources.entry(src.clone()).or_insert(0) += 1;
            let kind = job.extra.get("kind").and_then(Value::as_str).unwrap_or("default");
            let cmd = job.command.join(" ");
            let cmd_trim: String = cmd.chars().take(120).collect();
            claims.push(json!({ "key": job.job_id, "job_id": job.job_id, "kind": kind, "command": cmd_trim, "source": src, "claim_bytes": g, "unpaid_bytes": c.unpaid, "prior_bytes": job.scratch_bytes, "written_bytes": written, "written_age_s": age_s, "high_water_bytes": c.high_water, "slot_now_bytes": c.slot_now }));
        }
        let held = claims.len();
        let claims_cut = held.saturating_sub(cap);
        claims.truncate(cap);
        let need_source = if let Some(fam) = needs.scratch_family { format!("family p90 {fam}") } else if needs.scratch_need > needs.scratch_ask { "kind end use".to_owned() } else { "ask".to_owned() };
        // Claims off (placement.disk_claims): admission charges none of them (disk_claims_summary), so neither does its
        // refusal, which still names every holder and what it claims.
        let for_one = if dp.disk_claims { self.kept_for_one(given_up) } else { 0 };
        unpaid = if dp.disk_claims { unpaid.saturating_add(for_one) } else { 0 };
        let mut src_note = if !dp.disk_claims || sources.is_empty() { String::new() } else {
            let s: Vec<String> = sources.iter().map(|(k, v)| format!("{v} {k}")).collect();
            format!("; claimed on {}", s.join(", "))
        };
        if dp.disk_claims && gross > unpaid {
            src_note.push_str(&format!("; {} MB of those claims already written or past their kinds' p90, not charged (placement.disk_claim_credits_written)", (gross - unpaid) / compiler_use::MIB));
        }
        let credit = self.live_setting(snap, CREDITS_WRITTEN).and_then(Value::as_bool).unwrap_or(DEFAULT_CREDITS_WRITTEN);
        // What must be free for the job to start here; the land reserve's refusal, whose bar is higher, writes its own.
        let floor_bytes = if needs.meets_floor_on(host) { min_free_gb.saturating_add(dp.expected_disk_gb).saturating_mul(crate::BYTES_PER_GIB) } else { 0 };
        let required = needs.scratch_need.saturating_add(keep_bytes).saturating_add(unpaid).max(floor_bytes);
        let rec = json!({
            "host": host, "free_bytes": free_bytes, "required_bytes": required, "need_bytes": needs.scratch_need, "ask_bytes": needs.scratch_ask,
            "need_source": need_source, "warm_slot": needs.warm_on(host).map(|w| json!({ "slot": w.slot, "held_bytes": w.held })), "keep_bytes": keep_bytes, "min_free_gb": min_free_gb,
            "admission_reserve_bytes": dp.admission_reserve_bytes, "claimed_gross_bytes": gross,
            // claims_written: the loaded setting, which the release fence reads and nothing nets by; written_credit: whether
            // placement charges each claim less what its job wrote (placement.disk_claim_credits_written, unpaid_disk).
            "claimed_unpaid_bytes": unpaid, "kept_for_one_bytes": for_one, "claims_written": dp.disk_claims_written, "written_credit": credit,
            "held": held, "readings": { "read": read, "unread": unread },
            "sources": sources, "claims": claims, "claims_cut": claims_cut,
        });
        (rec, src_note)
    }

    fn uncovered_cores(&self, snap: &StoreSnapshot, host: &str, measured_at_ms: Option<u64>, exclude_key: &str) -> f64 {
        let Some(at) = measured_at_ms else { return 0.0 };
        let live = self.live_job_ids(snap);
        // undrawn_cores already removes attributed grants from the reservation. Until a reading includes
        // their starts, count them here too: the earlier reading can be entirely outside work.
        live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
                && matches!(j.state, JobState::Dispatched | JobState::Running))
            .filter(|j| Self::uncovered_start(snap, j, at))
            .map(|j| f64::from(j.allocated_cores)).sum::<f64>() + 0.0 // an empty f64 sum is -0.0, and a refusal printed it
    }

    /// The live jobs on `host` the reading taken at `at` saw start but not ramp (`ramp_of`), most cores first.
    fn ramping_on(&self, snap: &StoreSnapshot, host: &str, at: Option<u64>, exclude_key: &str) -> Vec<Ramp> {
        let Some(at) = at else { return Vec::new() };
        let busy_window_s = self.grant_policy(snap).busy_window_s;
        let Ok(samples) = self.cpu_samples.lock() else { return Vec::new() };
        let live = self.live_job_ids(snap);
        let mut out: Vec<Ramp> = live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
                && matches!(j.state, JobState::Dispatched | JobState::Running))
            .filter_map(|j| self.ramp_of(snap, j, at, samples.get(&j.job_id).map(Vec::as_slice), busy_window_s)).collect();
        out.sort_by(|a, b| b.cores.total_cmp(&a.cores).then_with(|| a.job_id.cmp(&b.job_id)));
        out
    }

    /// job.kinds ramp_s: what of `job`'s grant a node reading taken at `at` does not show yet though it postdates the start: a build idles
    /// through its checkout, then takes its cores. Never read by its own monitor: its grant times exp(-(at - start) /
    /// its kind's ramp_s), as before (0: a start the reading postdates counts as seen whatever it uses). Read: what its kind's finished
    /// runs say a start of that age, as quiet as it reads, takes of its grant (`StartBook::share`, placement.start_learned; too few
    /// runs: the whole grant) less what its latest readings show it using, at least 0, until any interval of
    /// its own reads at or above its grant (it has ramped and stays seen) or it is busy_window_s old at the reading, or was
    /// read for that long (its use is then its own, quiet or not). Its age too, not its readings' span alone (the previous
    /// scheduler's _untrusted_unused): a restart drops the readings, and a stopped monitor never fills the span. None under START_RAMP_DROP_CORES,
    /// for a start the reading does not show (`uncovered_start` counts it whole), or for a job with no attempt on record.
    fn ramp_of(&self, snap: &StoreSnapshot, job: &JobRecord, at: u64, samples: Option<&[CpuSample]>, busy_window_s: u64) -> Option<Ramp> {
        let started = job.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a))?.started_ms;
        if started >= at || job.allocated_cores == 0 { return None; }
        let ramp_s = self.kind_needs(snap, job).ramp_s;
        if ramp_s == 0 { return None; }
        let grant = f64::from(job.allocated_cores);
        let samples = samples.unwrap_or(&[]);
        let readings = grant_release::node_readings(samples);
        let age_s = (at - started) as f64 / 1000.0;
        let read = grant_release::latest_rate(samples).or_else(|| grant_release::window_rate(readings))
            .filter(|r| r.is_finite()).map(|r| r.max(0.0));
        let mut kept = None;
        let cores = match read {
            None => grant * (-age_s / ramp_s as f64).exp(),
            Some(read) => {
                if grant_release::peak_rate(samples).is_some_and(|peak| peak + 1e-9 >= grant) { return None; }
                let read_for_s = readings.first().zip(readings.last()).map_or(0.0, |(a, b)| b.when_s - a.when_s);
                if age_s.max(read_for_s) >= busy_window_s as f64 { return None; }
                kept = self.start_use.lock().ok().and_then(|b| b.share(job_kinds::kind_of(job), age_s, read / grant, &StartRules::read(|k| self.live_setting(snap, k))));
                (grant * kept.unwrap_or(1.0) - read).max(0.0)
            }
        };
        (cores >= START_RAMP_DROP_CORES).then(|| Ramp { job_id: job.job_id.clone(), grant: job.allocated_cores, read, age_s, kept, cores })
    }

    /// Of the cores the starts on `host` count past its reading (`uncovered_cores`, `ramping_on`), those a reclaim there gives
    /// back: what an elastic grant holds above its least, and for a land or p0 job (`owner`) the whole grant of a borrower of
    /// the land reserve it may stop. A start that can do neither keeps its count.
    fn starts_given_back(&self, snap: &StoreSnapshot, host: &str, at: Option<u64>, ramps: &[Ramp], exclude_key: &str, owner: bool) -> f64 {
        let Some(at) = at else { return 0.0 };
        let policy = self.grant_policy(snap);
        self.live_job_ids(snap).iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
                && matches!(j.state, JobState::Dispatched | JobState::Running))
            .map(|j| {
                let counted = if Self::uncovered_start(snap, j, at) { f64::from(j.allocated_cores) }
                    else { ramps.iter().find(|r| r.job_id == j.job_id).map_or(0.0, |r| r.cores) };
                if counted <= 0.0 { return 0.0; }
                let stops = owner && crate::reserves::borrow_of(&j.extra).is_some_and(|(on, kinds, least)| on == host && least && kinds.contains_key(&crate::reserves::Kind::Land))
                    && self.restartable(snap, j);
                let gives = if stops { j.allocated_cores } else {
                    self.elastic_least(self.kind_needs(snap, j), j, &policy).map_or(0, |least| j.allocated_cores.saturating_sub(least))
                };
                counted.min(f64::from(gives))
            }).sum::<f64>() + 0.0
    }

    /// Of the cores the starts on `host` count past its reading, those of starts after `first_ms`, when a strict pin past its patience was queued: what such a start may still grow to does not hold up the pin's least.
    fn starts_after(&self, snap: &StoreSnapshot, host: &str, at: Option<u64>, ramps: &[Ramp], exclude_key: &str, first_ms: u64) -> f64 {
        let Some(at) = at else { return 0.0 };
        self.live_job_ids(snap).iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
                && matches!(j.state, JobState::Dispatched | JobState::Running)
                && !(j.pin_host.is_some() && self.pin_hard(snap, j.strict, &j.extra))
                && j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).is_none_or(|a| a.started_ms > first_ms))
            .map(|j| if Self::uncovered_start(snap, j, at) { f64::from(j.allocated_cores) }
                else { ramps.iter().find(|r| r.job_id == j.job_id).map_or(0.0, |r| r.cores) })
            .sum::<f64>() + 0.0
    }

    /// The memory claims as an admission on `node` reads them now, with what each plain ask there still holds back
    /// while its job grows to it: the ramp rule of its cores (`ramp_of`) on its memory. A start the node's reading does
    /// not show counts its whole ask. One it shows counts its ask less what its monitor reads it holding, until it once
    /// held the whole ask or is a busy window old (job.busy_window_s): its use is then its own. Never read, its ask
    /// times exp(-age / its kind's ramp_s).
    fn memory_claims_now(&self, snap: &StoreSnapshot, node: &NodeRecord) -> std::sync::LockResult<std::sync::MutexGuard<'_, NodeRunnerClaims>> {
        let at = crate::probe::idle_window_covered_at_ms(node);
        let busy_window_ms = self.grant_policy(snap).busy_window_s.saturating_mul(1000);
        // (job, None for a start the reading does not show, else its age there and its kind's ramp_s), read before the claims'
        // lock is taken: no other lock is taken under it.
        let starts: Vec<(String, Option<(u64, u64)>)> = self.live_job_ids(snap).iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str()) && matches!(j.state, JobState::Dispatched | JobState::Running))
            .filter_map(|j| {
                let Some(at) = at.filter(|&at| !Self::uncovered_start(snap, j, at)) else { return Some((j.job_id.clone(), None)) };
                let age_ms = at - j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a))?.started_ms;
                (age_ms < busy_window_ms).then(|| (j.job_id.clone(), Some((age_ms, self.kind_needs(snap, j).ramp_s))))
            }).collect();
        let mut claims = self.memory_claims.lock()?;
        let ramping: Vec<(String, u64)> = starts.into_iter().filter_map(|(job, start)| {
            let need = claims.memory_needs.get(&job).filter(|e| e.host == node.host && e.need_bytes <= e.ask_bytes)?.need_bytes;
            let rest = match start {
                None => need,
                Some((_, 0)) => 0,
                Some((age_ms, ramp_s)) => match claims.memory_used.get(&job) {
                    None => (need as f64 * (-(age_ms as f64) / 1000.0 / ramp_s as f64).exp()) as u64,
                    Some(_) if claims.memory_peak.get(&job).is_some_and(|&p| p >= need) => 0,
                    Some(&used) => need.saturating_sub(used),
                },
            };
            (rest > 0).then_some((job, rest))
        }).collect();
        let claims_mut = &mut *claims;
        let needs = &claims_mut.memory_needs;
        claims_mut.ramping.retain(|job, _| needs.get(job).is_some_and(|e| e.host != node.host));
        claims_mut.ramping.extend(ramping);
        Ok(claims)
    }

    /// What `job` counts on its node's reading now as a start not yet ramped (`ramp_of`), 0 off it.
    fn ramp_now(&self, snap: &StoreSnapshot, job: &JobRecord) -> f64 {
        let Some(at) = job.assigned_host.as_deref().and_then(|h| snap.nodes.get(h)).and_then(crate::probe::idle_window_covered_at_ms) else { return 0.0 };
        let busy_window_s = self.grant_policy(snap).busy_window_s;
        let Ok(samples) = self.cpu_samples.lock() else { return 0.0 };
        self.ramp_of(snap, job, at, samples.get(&job.job_id).map(Vec::as_slice), busy_window_s).map_or(0.0, |r| r.cores)
    }

    /// The cores of `busy` (the node's reading taken at `at`) fab's own jobs on `host` use past their grants.
    fn burst_given_back(&self, snap: &StoreSnapshot, host: &str, at: Option<u64>, busy: f64, exclude_key: &str, now: u64) -> BurstBack {
        let Some(at) = at else { return BurstBack::default() };
        let (Ok(states), Ok(samples)) = (self.grant_states.lock(), self.cpu_samples.lock()) else { return BurstBack::default() };
        let fresh = |s: &[CpuSample]| s.last().is_some_and(|last| {
            let age_ms = now as f64 - last.when_s * 1000.0;
            age_ms.is_finite() && (self.config.reading_max_age_ms == 0 || age_ms <= self.config.reading_max_age_ms as f64)
        });
        let (mut back, mut within) = (BurstBack::default(), 0.0f64);
        let policy = self.grant_policy(snap);
        let live = self.live_job_ids(snap);
        for job in live.iter(snap).filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
            && matches!(j.state, JobState::Dispatched | JobState::Running) && !Self::uncovered_start(snap, j, at))
        {
            let Some(s) = samples.get(&job.job_id).filter(|s| fresh(s)) else { continue };
            let Some(rate) = grant_release::window_rate(grant_release::node_readings(s)).zip(grant_release::latest_rate(s)).map(|(w, l)| w.min(l)) else { continue };
            if !self.cpu_share.bursts(&self.cpu_claim(snap, job, &policy)) { continue; }
            let grant = f64::from(job.allocated_cores);
            let ramping = self.ramp_of(snap, job, at, Some(s), policy.busy_window_s).is_some();
            let past = if ramping { 0.0 } else { (rate - grant).max(0.0) };
            let taken = states.get(&job.job_id).map_or(0, |st| grant_release::placed_cores(st).saturating_sub(job.allocated_cores));
            back.cores += past;
            back.shrunk += past.min(f64::from(taken));
            within += rate.min(grant);
        }
        back.cores = back.cores.min((busy - within).max(0.0));
        back.shrunk = back.shrunk.min(back.cores);
        back
    }

    fn uncovered_start(snap: &StoreSnapshot, job: &JobRecord, at: u64) -> bool {
        match job.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)) {
            Some(a) => a.started_ms >= at,
            None => job.state == JobState::Dispatched,
        }
    }

    fn declared_gate(policy: &GrantReleasePolicy, extra: &BTreeMap<String, Value>) -> bool {
        extra.get("is_gate").and_then(Value::as_bool).unwrap_or(false) || extra.get("gate").is_some_and(Value::is_object)
            || extra.get("job_class").and_then(Value::as_str).is_some_and(|c| policy.is_reserve_class(c))
    }

    /// Admission only: a running gate keeps its grant. A land arm job whose kind has measured runs is
    /// held at the lower of that and its kind's learned width (land_learned_width, placement.learned_claims_land).
    fn guaranteed_of(&self, snap: &StoreSnapshot, job: &JobRecord, gate_min: u32, policy: &GrantReleasePolicy) -> u32 {
        let kind = self.kind_needs(snap, job);
        let held = if kind.cores == Cores::Gate {
            let held = gate_min.max(policy.grant_release_floor_cores);
            self.land_learned_width(snap, job).map_or(held, |w| held.min(w))
        } else {
            self.elastic_least(kind, job, policy).unwrap_or(job.allocated_cores)
        };
        held.min(job.allocated_cores)
    }

    /// The live table of work kinds (crate::job_kinds): fabd's policy file under a `config.set`, read again when it changes.
    pub(crate) fn job_kinds(&self, snap: &StoreSnapshot) -> Arc<job_kinds::Table> {
        let live = self.live_setting(snap, job_kinds::TABLE_KEY);
        let Ok(mut kept) = self.kinds.lock() else { return Arc::new(job_kinds::Table::shipped()) };
        if kept.0.as_ref() != live {
            // Both doors judge the setting (daemon.rs, config.set), so one that does not read is an old store's.
            *kept = (live.cloned(), Arc::new(job_kinds::Table::read(live).unwrap_or_else(|_| job_kinds::Table::shipped())));
        }
        Arc::clone(&kept.1)
    }

    /// What a job shows of its kind, from its record or its submit's fields. A record whose kept nature still exists in
    /// `table` is not re-scanned for its program; if its nature is absent (`other`) or its row was removed by `config.set`
    /// or a restart, families are read so live rows and fallbacks still apply.
    fn kind_signs<'a>(&self, table: &job_kinds::Table, policy: &GrantReleasePolicy, land_priority: bool, priority: &'a str, command: &[String], extra: &'a BTreeMap<String, Value>) -> job_kinds::Signs<'a> {
        self.kind_signs_with(table, policy, land_priority, priority, extra, || Self::families_shown(command, extra))
    }

    /// `kind_signs`, its families asked for only where they are a sign.
    fn kind_signs_with<'a>(&self, table: &job_kinds::Table, policy: &GrantReleasePolicy, land_priority: bool, priority: &'a str, extra: &'a BTreeMap<String, Value>, families: impl FnOnce() -> Arc<[String]>) -> job_kinds::Signs<'a> {
        let word = job_kinds::word_of(extra);
        let known = extra.contains_key(job_kinds::KIND_KEY) && word.is_some_and(|w| table.has_kind(w));
        job_kinds::Signs {
            word, class: self.job_class_of(land_priority, extra),
            gate: Self::declared_gate(policy, extra), quiet: crate::gate_calm::asks_quiet(extra),
            verb: extra.get("kind").and_then(Value::as_str),
            requires: extra.get("requires").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect(),
            families: if known { Vec::new() } else {
                families().iter().map(|f| Cow::Owned(f.clone())).collect()
            },
            priority,
        }
    }

    /// The families `command` shows: the one its submitter named, then its programs. A family the older service gave it unasked is only
    /// its script's first word (crate::programs), and no sign.
    fn families_shown(command: &[String], extra: &BTreeMap<String, Value>) -> Arc<[String]> {
        #[cfg(test)]
        COMMANDS_READ.with(|n| n.set(n.get() + 1));
        let named = extra.get("family").and_then(Value::as_str).filter(|f| !crate::programs::derived_family(f, command));
        named.map(str::to_owned).into_iter().chain(Programs::of(command).names).collect()
    }

    /// `families_shown` of a recorded job, read once. The kept ones are dropped with the jobs no longer live (`place_queued`).
    fn families_of(&self, job: &JobRecord) -> Arc<[String]> {
        let Ok(mut kept) = self.families.lock() else { return Self::families_shown(&job.command, &job.extra) };
        Arc::clone(kept.entry(job.job_id.clone()).or_insert_with(|| Self::families_shown(&job.command, &job.extra)))
    }

    /// The placement note with the job's kind and why: beside any other note, and alone where its row held the node to something.
    fn note_with_kind(note: Option<String>, decision: &PlacementDecision, kind: job_kinds::Needs, extra: &BTreeMap<String, Value>) -> Option<String> {
        let says = matches!(decision, PlacementDecision::Selected { .. }) && (note.is_some() || kind.held() || kind.load_max.is_some() || kind.per_disk_max.is_some());
        let note = match (note, job_kinds::placed_words(extra).filter(|_| says)) {
            (Some(n), Some(k)) => Some(format!("{n}; placed {k}")),
            (None, Some(k)) => Some(format!("placed {k}")),
            (n, None) => n,
        };
        let Some(ceiling) = extra.get(UNASKED_CEILING_KEY).and_then(Value::as_u64) else { return note; };
        let words = format!("no cores named: at most {ceiling} ({UNASKED_MAX_CORES}); --cores N asks for more");
        Some(match note { Some(n) => format!("{words}; {n}"), None => words })
    }

    /// What a recorded job's kind needs.
    fn kind_needs(&self, snap: &StoreSnapshot, job: &JobRecord) -> job_kinds::Needs {
        let table = self.job_kinds(snap);
        table.needs(&self.kind_signs_with(&table, &self.grant_policy(snap), job.land_priority, &job.priority, &job.extra, || self.families_of(job)))
    }

    /// guaranteed_of's last arm: the least an elastic grant is guaranteed (its min_cores, at least
    /// job.grant_release_floor_cores). None when the grant is held whole or as a land gate's: quiet work, a grant that
    /// cannot shrink (an exact ask, a width the grant round keeps: JobEngine::shrinkable), land work or a gate.
    fn elastic_least(&self, kind: job_kinds::Needs, job: &JobRecord, policy: &GrantReleasePolicy) -> Option<u32> {
        let whole = kind.held() || !self.shrinkable(policy, job.land_priority, job.min_cores, job.max_cores, job.strict, &job.extra);
        (!whole).then(|| job.min_cores.max(policy.grant_release_floor_cores))
    }

    fn cpu_claim(&self, snap: &StoreSnapshot, job: &JobRecord, policy: &GrantReleasePolicy) -> CpuClaim {
        let kind = self.kind_needs(snap, job);
        match self.job_class(job) {
            // core_range can infer a smaller minimum from the bulk share even for equal submit bounds.
            // Classify by the guaranteed least vs the ceiling, not a temporarily reduced grant.
            "bulk" => { let least = self.elastic_least(kind, job, policy).filter(|&least| least < job.max_cores); CpuClaim {
                class: if job.priority == "p0" || kind.cores == Cores::Gate {
                    job.priority.clone()
                } else {
                    kind.weight.map_or_else(|| job.priority.clone(), |w| w.class().to_owned())
                },
                least,
                most: least.map(|_| job.max_cores),
            } },
            // Land work is a land gate (guaranteed_of's first arm), so its grant is held whole.
            land => CpuClaim::of_class(land),
        }
    }

    /// The grant round's policy, live: fabd's policy file with each `config.set` of a setting it holds laid over it
    /// (grant_release::effective_policy), as gate_minimum reads placement.gate_min_cores. Every reader of the grant
    /// policy takes it here, never from the startup copy in `self.config`.
    pub(crate) fn grant_policy(&self, snap: &StoreSnapshot) -> Cow<'_, GrantReleasePolicy> {
        Self::grant_policy_for(&self.config, snap)
    }

    // Attempt workers carry the config, not the engine. Keep one live policy reader.
    fn grant_policy_for<'a>(config: &'a FabConfig, snap: &StoreSnapshot) -> Cow<'a, GrantReleasePolicy> {
        grant_release::effective_policy(&config.grant_policy, &snap.settings)
    }

    fn gate_minimum(&self, snap: &StoreSnapshot) -> u32 {
        snap.settings.get("placement.gate_min_cores").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n >= 1).unwrap_or(self.config.gate_min_cores)
    }

    /// The guaranteed claims of the live jobs on `host` but `exclude_key` (JobEngine::guaranteed_of).
    fn guaranteed_on_host(&self, snap: &StoreSnapshot, host: &str, exclude_key: &str) -> u32 {
        let (gate_min, policy) = (self.gate_minimum(snap), self.grant_policy(snap));
        let live = self.live_job_ids(snap);
        live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key)
            .map(|j| self.owed_least(snap, j, &policy).unwrap_or_else(|| self.guaranteed_of(snap, j, gate_min, &policy)))
            .fold(0u32, u32::saturating_add)
    }

    /// The least of a running elastic job that lent some of it away while idle and now uses all it holds: a debt.
    /// Admission counts it whole, so no new start takes the cores first, and the grant round grows the job back to it
    /// past the elastic cores others hold above their own leasts (`grow_room`). None for a size a principal or the job
    /// itself set, and for one a reserve is stopping.
    fn owed_least(&self, snap: &StoreSnapshot, job: &JobRecord, policy: &GrantReleasePolicy) -> Option<u32> {
        if job.state != JobState::Running || job.allocated_cores >= job.min_cores || job.extra.contains_key(crate::reserves::YIELD_KEY) { return None; }
        let least = self.elastic_least(self.kind_needs(snap, job), job, policy)?;
        let (states, samples) = (self.grant_states.lock().ok()?, self.cpu_samples.lock().ok()?);
        let state = states.get(&job.job_id).filter(|s| s.grant_by.is_none())?;
        let least = least.min(grant_release::grow_ceiling(state)).min(grant_release::placed_cores(state));
        let rate = grant_release::latest_rate(samples.get(&job.job_id)?)?;
        (least > job.allocated_cores && rate >= policy.grant_release_grow_share * f64::from(job.allocated_cores)).then_some(least)
    }

    /// placement.preferred_pin_respects_calm, live from the settings store over the fabd policy (default true).
    fn preferred_pin_respects_calm(&self, snap: &StoreSnapshot) -> bool {
        const KEY: &str = "placement.preferred_pin_respects_calm";
        snap.settings.get(KEY).or_else(|| self.config.extra.get(KEY)).and_then(Value::as_bool).unwrap_or(true)
    }

    /// placement.pack_first, live from the settings store over the fabd policy (wave 3: a near-tie packs, see place_among).
    fn pack_first(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.pack_first").and_then(Value::as_bool).unwrap_or(self.config.pack_first)
    }

    /// placement.pack_sleepable_last, live from the settings store over the fabd policy (see place_among).
    fn pack_sleepable_last(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.pack_sleepable_last").and_then(Value::as_bool).unwrap_or(self.config.pack_sleepable_last)
    }

    /// placement.rank_by_finish_all, live from the settings store over the fabd policy.
    fn rank_by_finish_all(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.rank_by_finish_all").and_then(Value::as_bool).unwrap_or(self.config.rank_by_finish_all)
    }

    fn family_lean(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, rank_all: bool) -> FamilyLean {
        if f.follow { return FamilyLean::Fast; }
        let Some(family) = f.family.filter(|_| rank_all) else { return FamilyLean::Any };
        snap.settings.get(&format!("{}{family}{}", crate::FAMILY_PREFER_PREFIX, crate::FAMILY_PREFER_SUFFIX))
            .and_then(Value::as_str).and_then(FamilyLean::parse)
            .or_else(|| self.config.family_prefer.get(family).copied())
            .unwrap_or(FamilyLean::Any)
    }

    /// The cores the recent ones of `runs` used (within placement.learned_claim_prior_fresh_s): what a learned width and the
    /// shadow's learned leg read.
    fn fresh_used(&self, snap: &StoreSnapshot, runs: Runs<'_>, now: u64) -> Vec<f64> {
        let fresh_ms = crate::run_history::learned_fresh_ms(&self.config, snap);
        runs.iter().filter(|s| now.saturating_sub(s.finished_ms) <= fresh_ms)
            .filter_map(|s| s.used_cores.filter(|u| u.is_finite() && *u >= 0.0)).collect()
    }

    pub(crate) fn learned_width(&self, snap: &StoreSnapshot, key: &KindKey, max_cores: u32, now: u64) -> Option<(u32, String)> {
        if !self.live_setting(snap, LEARNED_CLAIMS).and_then(Value::as_bool).unwrap_or(DEFAULT_LEARNED_CLAIMS) { return None; }
        self.measured_width(snap, key, max_cores, now, true)
    }

    fn land_learned_width(&self, snap: &StoreSnapshot, job: &JobRecord) -> Option<u32> {
        if job.strict || crate::gate_calm::asks_quiet(&job.extra)
            || !self.live_setting(snap, LEARNED_CLAIMS_LAND).and_then(Value::as_bool).unwrap_or(DEFAULT_LEARNED_CLAIMS_LAND) { return None; }
        self.measured_width(snap, &Self::kind_key(job), job.allocated_cores, now_ms(), false).map(|(w, _)| w)
    }

    /// learned_width's figure, whatever switch asked: `family_prior` lets a kind with too few runs read its program family's.
    fn measured_width(&self, snap: &StoreSnapshot, key: &KindKey, max_cores: u32, now: u64, family_prior: bool) -> Option<(u32, String)> {
        let num = |k: &str, d: u64| self.live_setting(snap, k).and_then(Value::as_u64).unwrap_or(d);
        let kind_least = snap.settings.get("placement.learned_claim_runs").and_then(Value::as_u64)
            .unwrap_or(self.config.book_policy.learned_claim_runs as u64).max(1) as usize;
        let prior_least = num(LEARNED_CLAIM_PRIOR_RUNS, DEFAULT_LEARNED_CLAIM_PRIOR_RUNS) as usize;
        let own = self.fresh_used(snap, snap.wall_samples.of_kind(&key.project, &key.repo, &key.kind), now);
        let (mut used, from) = if own.len() >= kind_least {
            (own, "its kind".to_owned())
        } else {
            let family = key.family.as_deref().filter(|_| family_prior && prior_least >= 1)?;
            let family = self.tests_pool(snap, &key.project, &key.repo, key.tests.as_deref(), prior_least).unwrap_or(family);
            let pool = self.fresh_used(snap, snap.wall_samples.of_family(&key.project, &key.repo, family), now);
            if pool.len() < prior_least { return None; }
            (pool, format!("its program family `{family}`, its kind having {} of placement.learned_claim_runs {kind_least}", own.len()))
        };
        used.sort_by(f64::total_cmp);
        let p90 = used[((0.9 * used.len() as f64).ceil() as usize).saturating_sub(1)];
        let margin = u32::try_from(num(LEARNED_CLAIM_MARGIN_CORES, DEFAULT_LEARNED_CLAIM_MARGIN_CORES)).unwrap_or(u32::MAX);
        let width = ((p90 - 1e-9).ceil().max(0.0) as u32).saturating_add(margin).max(self.grant_policy(snap).grant_release_floor_cores).max(1);
        (width < max_cores).then(|| (width, format!("p90 {p90:.2} cores used over {} runs of {from}, + placement.learned_claim_margin_cores {margin}", used.len())))
    }

    /// placement.finish_runs_min, live from the settings store over the fabd policy.
    fn finish_runs_min(&self, snap: &StoreSnapshot) -> usize {
        snap.settings.get("placement.finish_runs_min").and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()).filter(|n| *n >= 1).unwrap_or(self.config.finish_runs_min.max(1))
    }

    /// Whose walls a job's expected finish reads, and how many runs its kind has: its kind's in its project and repo (store wall_samples with the cores they ran on) once there are placement.finish_runs_min of them on any node, else its program family's.
    fn finish_pool<'f>(&self, snap: &StoreSnapshot, f: &FinishOf<'f>) -> Option<(WallPool<'f>, usize)> {
        let kind_runs = f.kind.map_or(0, |kind| snap.wall_samples.of_kind(f.project, f.repo, kind).iter()
            .filter(|s| s.actual_ms > 0 && s.cores.is_some_and(|c| c > 0)).count());
        match f.kind.filter(|_| kind_runs >= self.finish_runs_min(snap)) {
            Some(kind) => Some((WallPool::Kind(kind), kind_runs)),
            None => self.tests_pool(snap, f.project, f.repo, f.tests, self.finish_runs_min(snap)).or(f.family).map(|family| (WallPool::Family(family), kind_runs)),
        }
    }

    /// The pool of a cargo test's own crates (KindKey::tests), once it has `least` runs that read (placement.learn_by_tests).
    fn tests_pool<'f>(&self, snap: &StoreSnapshot, project: &str, repo: &str, tests: Option<&'f str>, least: usize) -> Option<&'f str> {
        if !self.live_setting(snap, LEARN_BY_TESTS).and_then(Value::as_bool).unwrap_or(DEFAULT_LEARN_BY_TESTS) { return None; }
        tests.filter(|t| snap.wall_samples.of_family(project, repo, t).iter().filter(|s| s.cores.is_some_and(|c| c > 0)).take(least).count() >= least)
    }

    /// The placement note's name for the walls an expected finish read (finish_pool).
    fn finish_pool_note(&self, snap: &StoreSnapshot, f: &FinishOf<'_>) -> String {
        match self.finish_pool(snap, f) {
            Some((WallPool::Kind(_), n)) => format!("its kind ({n} runs)"),
            Some((WallPool::Family(family), n)) => format!("its family `{family}`, its kind having {n} of placement.finish_runs_min {}", self.finish_runs_min(snap)),
            None => "no pool".to_owned(),
        }
    }

    /// Whether a kind's own measured runs on a node class rank the nodes of that class
    /// (placement.node_class_prefers, live): the class history composes into the expected finish, so a kind prefers the
    /// class it finished soonest in. Off, today's rule ranks the nodes as before.
    fn node_class_prefers(&self, snap: &StoreSnapshot) -> bool {
        self.live_setting(snap, crate::light_node::CLASS_PREFERS_KEY).and_then(Value::as_bool).unwrap_or(true)
    }

    /// Whether a light node takes no kind whose measured memory peak passes what it holds a job to
    /// (placement.node_class_memory_guard, live): off, today's rule admits a kind whatever it measured there.
    fn class_memory_guard(&self, snap: &StoreSnapshot) -> bool {
        self.live_setting(snap, crate::light_node::CLASS_MEMORY_KEY).and_then(Value::as_bool).unwrap_or(true)
    }

    /// placement.node_class_runs_min, live from the settings store over the fabd policy: the runs of a kind on one node
    /// class before its measured duration ranks the nodes of that class, never under 2.
    fn class_runs_min(&self, snap: &StoreSnapshot) -> usize {
        self.live_setting(snap, crate::light_node::CLASS_RUNS_MIN_KEY).and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()).unwrap_or(crate::light_node::DEFAULT_CLASS_RUNS_MIN as usize).max(2)
    }

    fn light_class_refusal(&self, snap: &StoreSnapshot, key: &KindKey, node: &NodeRecord) -> Option<String> {
        let p = crate::light_node::profile(node)?;
        let mut hosts = self.class_hosts(snap, &self.node_class(snap, node));
        if !hosts.contains(&node.host.as_str()) { hosts.push(node.host.as_str()); }
        let (runs, peak) = self.scratch_book.lock().ok()?.memory_peak_on(key, &hosts)?;
        let bound = p.job_memory_max_bytes;
        (runs >= self.class_runs_min(snap) && peak > bound).then_some(format!(
            "light_node: {} takes no kind that measured {} ({runs} runs of it on this class), over the {} it holds a job to (capabilities.light job_memory_gb_max)",
            node.host, crate::light_node::gb_words(peak), crate::light_node::gb_words(bound)))
    }

    /// placement.node_class_width_edges, live from the settings store over the fabd policy; a value it cannot take reads
    /// the shipped edges (validate refuses one at the door).
    fn class_width_edges(&self, snap: &StoreSnapshot) -> Vec<u32> {
        self.live_setting(snap, crate::light_node::CLASS_WIDTH_EDGES_KEY).and_then(crate::light_node::width_edges)
            .unwrap_or_else(|| crate::light_node::DEFAULT_CLASS_WIDTH_EDGES.to_vec())
    }

    /// A node's class (crate::light_node::NodeClass) at the live width edges.
    fn node_class(&self, snap: &StoreSnapshot, node: &NodeRecord) -> crate::light_node::NodeClass {
        crate::light_node::NodeClass::of(node, &self.class_width_edges(snap))
    }

    /// The hosts of every node of a class (crate::light_node::NodeClass: declared core speed, width, whether it is light,
    /// its disk class), so a kind's measured runs on that class read across the nodes of it, not on one node alone.
    fn class_hosts<'a>(&self, snap: &'a StoreSnapshot, class: &crate::light_node::NodeClass) -> Vec<&'a str> {
        let edges = self.class_width_edges(snap);
        snap.nodes.values()
            .filter(|n| crate::light_node::NodeClass::of(n, &edges) == *class)
            .map(|n| n.host.as_str()).collect()
    }

    /// A kind's measured walls on the nodes of one node class, newest kept first: (host, wall in seconds, cores the run
    /// used, its used cores). Its own kind's runs there only (never its family's), each with cores it ran on and a wall it
    /// read, and `runs_min` of them on one class before they rank the nodes of it (class_runs_min).
    fn class_walls<'a>(&self, snap: &'a StoreSnapshot, f: &FinishOf<'_>, hosts: &[&str], runs_min: usize) -> Option<Vec<WallRun<'a>>> {
        let kind = f.kind.filter(|k| !k.is_empty())?;
        let kept: Vec<WallRun> = snap.wall_samples.of_kind(f.project, f.repo, kind).by_node().filter(|(host, _)| hosts.contains(host))
            .flat_map(|(_, runs)| self.finish_runs(runs)).collect();
        (kept.len() >= runs_min).then_some(kept)
    }

    /// The newest placement.finish_runs_kept runs of one node a finish reads: (host, wall in seconds, cores the run had, its used cores).
    fn finish_runs<'s>(&self, runs: impl Iterator<Item = &'s WallSample>) -> impl Iterator<Item = WallRun<'s>> {
        runs.filter(|s| s.actual_ms > 0)
            .filter_map(|s| Some((s.host.as_str(), s.actual_ms as f64 / 1000.0, s.cores.filter(|&c| c > 0)?, s.used_cores)))
            .take(self.config.finish_runs_kept.max(1))
    }

    /// A job's expected wall in seconds on `host` at `cores` and `speed` (its effective core speed x pace), learned from
    /// the retained walls of its pool (finish_pool: its kind's, else its program family's) in the job's project and repo
    /// (store wall_samples, each with the cores it ran on). The node's own newest placement.finish_runs_kept runs, once
    /// there are placement.finish_runs_min, are its estimate (they override the lean's arithmetic); else every node's
    /// newest runs, each normalized to core speed 1.0 at their declared speed, over this node's speed. A wall scales by the
    /// cores its run was seen to use (wall_ratio) whatever the lean; a fast lean leaves a run of unread use unscaled
    /// (lean_ratio). None with too few runs: the lean ranks alone.
    ///
    /// A kind's own measured runs on the node's class (crate::light_node::NodeClass) rank it first when
    /// placement.node_class_prefers reads on: they are what that class finished the kind in, so a kind prefers the class
    /// it finished soonest in whatever its declared speed says. With too few of them it falls back to the reading above.
    #[allow(clippy::too_many_arguments)]
    fn expected_wall_s(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, host: &str, cores: u32, speed: f64, of: WallOf) -> Option<f64> {
        let (pool, _) = self.finish_pool(snap, f)?;
        let runs_min = self.finish_runs_min(snap);
        let scaled = |wall: f64, c: u32, used: Option<f64>| wall * Self::lean_ratio(lean, used, c, cores);
        let runs: Vec<WallRun> = match pool {
            WallPool::Kind(kind) => snap.wall_samples.of_kind(f.project, f.repo, kind),
            WallPool::Family(family) => snap.wall_samples.of_family(f.project, f.repo, family),
        }.by_node().flat_map(|(_, runs)| self.finish_runs(runs)).collect();
        let own: Vec<f64> = runs.iter().filter(|r| r.0 == host).map(|&(_, wall, c, used)| scaled(wall, c, used)).collect();
        if own.len() >= runs_min {
            return Some(of(own));
        }
        let declared = |h: &str| snap.nodes.get(h).and_then(|n| n.catalog_speed_milli).filter(|&c| c > 0).map_or(1.0, |c| f64::from(c) / 1000.0);
        let pooled: Vec<f64> = runs.iter().map(|&(h, wall, c, used)| scaled(wall, c, used) * declared(h)).collect();
        (pooled.len() >= runs_min && speed > 0.0).then(|| of(pooled) / speed)
    }

    /// A kind's measured runs on the nodes of one class, newest kept first: what that class finished the kind in. Reads the
    /// candidate host's OWN runs there once there are placement.finish_runs_min of them; a cold sibling with too few of its
    /// own inherits the CLASS's runs across all its hosts (sibling-class history) once the class has placement.node_class_runs_min
    /// of them, so a node that has never run this kind still prefers the class it finished soonest in. None with too few anywhere:
    /// the caller falls back to the pooled reading. Returns `(seconds, runs_used)`. (class_walls: its kind's runs on the nodes
    /// of the class alone, never its family's.)
    #[allow(clippy::too_many_arguments)]
    fn class_finish_s(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, class: &crate::light_node::NodeClass, host: &str, cores: u32, of: WallOf) -> Option<(f64, usize)> {
        let hosts = self.class_hosts(snap, class);
        let runs = self.class_walls(snap, f, &hosts, self.class_runs_min(snap))?;
        let scaled = |wall: f64, c: u32, used: Option<f64>| wall * Self::lean_ratio(lean, used, c, cores);
        let own: Vec<f64> = runs.iter().filter(|r| r.0 == host)
            .map(|&(_, wall, c, used)| scaled(wall, c, used)).collect();
        if own.len() >= self.finish_runs_min(snap) {
            let n = own.len();
            return Some((of(own), n));
        }
        // Cold sibling: the candidate host has too few of its own runs on this class. Inherit the
        // class's history across all its hosts (`class_walls` already enforced `class_runs_min`).
        let class_wide: Vec<f64> = runs.iter()
            .map(|&(_, wall, c, used)| scaled(wall, c, used)).collect();
        let n = class_wide.len();
        Some((of(class_wide), n))
    }

    /// Expected finish in seconds on `host`, preferring its node class's measured kind runs when
    /// `placement.node_class_prefers` is on, else falling back to `expected_wall_s`. Returns `(seconds, Some(runs))`
    /// when class history supplied the estimate, or `(seconds, None)` from `expected_wall_s`.
    fn finish_wall_s(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, host: &str, cores: u32, speed: f64) -> Option<(f64, Option<usize>)> {
        self.finish_wall_of(snap, f, lean, host, cores, speed, Self::median)
    }

    /// finish_wall_s, by `of` the retained runs it reads: their median ranks nodes, their longest bounds a loan (ends_within).
    #[allow(clippy::too_many_arguments)]
    fn finish_wall_of(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, host: &str, cores: u32, speed: f64, of: WallOf) -> Option<(f64, Option<usize>)> {
        if self.node_class_prefers(snap) {
            if let Some(node) = snap.nodes.get(host) {
                let class = self.node_class(snap, node);
                if let Some((s, runs)) = self.class_finish_s(snap, f, lean, &class, host, cores, of) {
                    return Some((s, Some(runs)));
                }
            }
        }
        self.expected_wall_s(snap, f, lean, host, cores, speed, of).map(|s| (s, None))
    }

    /// Whether a job is over within `within_s` of a start on `node` at its least cores: cut by its own wall, or as long as
    /// the longest of the runs its expected finish reads (finish_wall_of): nothing stops the job for the owner who waits, so a
    /// kind that ran long once in a few is not soon over, whatever its median. A job neither says so of is not.
    fn ends_within(&self, snap: &StoreSnapshot, node: &NodeRecord, needs: &PlacementNeeds<'_>, cores: u32, within_s: u64, now: u64) -> bool {
        within_s > 0 && needs.finish.is_some_and(|f| f.wall_s.is_some_and(|w| w <= within_s)
            || self.finish_wall_of(snap, &f, self.family_lean(snap, &f, true), &node.host, cores, self.node_speed_now(snap, node, now), Self::longest).is_some_and(|(s, _)| s <= within_s as f64))
    }

    /// The median of a kind's scaled walls (expected_wall_s, class_finish_s).
    fn median(mut v: Vec<f64>) -> f64 {
        v.sort_by(f64::total_cmp);
        let n = v.len();
        if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
    }

    fn longest(v: Vec<f64>) -> f64 { v.into_iter().fold(0.0, f64::max) }

    /// What a wall on `from` cores becomes on `to` under a family's lean: the parallelism its run measured (wall_ratio)
    /// whatever the lean, since a measurement outranks a seed (a `cargo check` of a workspace, seeded fast, kept 30 cores
    /// busy and finishes on 8 in four times its wall); a fast lean keeps the wall only for a run whose use went unread,
    /// where wall_ratio would read it as fully parallel.
    fn lean_ratio(lean: FamilyLean, used: Option<f64>, from: u32, to: u32) -> f64 {
        if lean == FamilyLean::Fast && !used.is_some_and(|u| u.is_finite() && u >= 0.0) { 1.0 } else { Self::wall_ratio(used, from, to) }
    }

    /// What a wall on `from` cores becomes on `to`, from the cores the run used (its CPU over its wall). A run that
    /// kept all its cores busy shortens in proportion; one that used a few has a serial part no core shortens (Amdahl:
    /// with serial work 1 and parallel work x, used = (1 + x) / (1 + x / from)). Replayed over 60 h, the median error
    /// fell from 12 to 9 % on 89 gates and from 23 to 19 % (p90 115 to 68 %) on 730 other runs.
    fn wall_ratio(used: Option<f64>, from: u32, to: u32) -> f64 {
        let (from, to) = (f64::from(from.max(1)), f64::from(to.max(1)));
        // A metered zero is a wait, not a missing reading: extra cores cannot shorten it.
        match used.filter(|u| u.is_finite() && *u >= 0.0 && *u < from) {
            None => from / to,
            Some(u) if u <= 1.0 => 1.0,
            Some(u) => {
                let x = (u - 1.0) / (1.0 - u / from);
                (1.0 + x / to) / (1.0 + x / from)
            }
        }
    }

    /// The running jobs on `host` (but `exclude`) with the seconds from `now_s` to each one's expected end: its start plus its own expected wall there (its kind's walls, else its family's) at `speed`.
    fn running_ends<'s>(&self, snap: &'s StoreSnapshot, host: &str, exclude: &str, speed: f64, now_s: f64) -> Vec<(f64, &'s JobRecord)> {
        let live = self.live_job_ids(snap);
        live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude
                && matches!(j.state, JobState::Running | JobState::Dispatched))
            .filter_map(|j| {
                let started = j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a))?.started_ms as f64 / 1000.0;
                let key = Self::kind_key(j);
                let of = FinishOf { project: &j.project, repo: &j.repo, kind: Some(&key.kind), family: key.family.as_deref(), tests: key.tests.as_deref(), follow: false, wall_s: None, bound: false, retry: false };
                let wall = self.finish_wall_s(snap, &of, self.family_lean(snap, &of, true), host, j.allocated_cores, speed)?.0;
                let left = started + wall - now_s;
                (left > 0.0).then_some((left, j))
            }).collect()
    }

    /// A node's core speed now (1.0 = the reference core): its declared speed scaled by its measured factor.
    fn node_speed_now(&self, snap: &StoreSnapshot, node: &NodeRecord, now: u64) -> f64 {
        let declared = node.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000);
        self.measured_speed_now(snap, &node.host, now).map_or(f64::from(declared), |m| f64::from(declared) * m.factor) / 1000.0
    }

    #[allow(clippy::too_many_arguments)]
    fn release_wait_s(&self, snap: &StoreSnapshot, host: &str, free: u32, need: u32, speed: f64, exclude: &str, now_s: f64) -> Option<(f64, u32)> {
        let mut ends: Vec<(f64, u32)> = self.running_ends(snap, host, exclude, speed, now_s).into_iter().map(|(left, j)| (left, j.allocated_cores)).collect();
        ends.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut freed = free;
        ends.iter().find_map(|&(end, c)| { freed = freed.saturating_add(c); (freed >= need).then_some((end, freed)) })
    }

    /// A release is waited for once: the cores the holders before it wait for there (promised_on) go to them, so it
    /// waits until its least is free beside them, on what is left after them. And a job holds once: its node and its
    /// end (`FinishHold`) are fixed when the hold is made, later rounds only keep it or give it up, and once it is
    /// spent the job starts where it can. `urgency` is the job's dispatch_urgency.
    #[allow(clippy::too_many_arguments)]
    fn finish_hold(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, full: &[(String, u32, u32, f64)], pick: &str, here_s: f64,
        min_cores: u32, needs: PlacementNeeds<'_>, pin_host: Option<&str>, urgency: (bool, usize), now: u64) -> Option<(String, FinishHold)> {
        let bound = snap.settings.get("placement.finish_wait_max_s").and_then(Value::as_u64).unwrap_or(self.config.finish_wait_max_s);
        if bound == 0 || needs.waited_s >= bound || pin_host.is_some() { return None; }
        let prior = snap.jobs.get(needs.exclude_key).and_then(FinishHold::of);
        if prior.as_ref().is_some_and(|h| h.until_ms <= now) { return None; }
        let limit_ms = now.saturating_add((bound - needs.waited_s).saturating_mul(1000)).min(prior.as_ref().map_or(u64::MAX, |h| h.until_ms));
        let mut best: Option<(f64, f64, &str, u32, u32)> = None;
        for (host, free, cap, speed) in full.iter().filter(|(host, ..)| prior.as_ref().is_none_or(|h| h.host == *host)) {
            let promised = self.promised_on(snap, host, needs.exclude_key, urgency, now);
            let Some((wait, freed)) = self.release_wait_s(snap, host, *free, min_cores.saturating_add(promised), *speed, needs.exclude_key, now as f64 / 1000.0) else { continue };
            if now.saturating_add((wait * 1000.0).round() as u64) > limit_ms { continue; }
            let cores = (freed - promised).min(*cap);
            let Some(there) = self.finish_wall_s(snap, f, lean, host, cores, *speed).map(|(w, _)| w + wait) else { continue };
            if there < here_s && best.is_none_or(|b| there < b.0) {
                best = Some((there, wait, host.as_str(), cores, promised));
            }
        }
        best.map(|(there, wait, host, cores, promised)| (format!(
            "finish_hold: holding for {host}: expected finish there in {} s ({} s until its running jobs free {cores} cores{}) against {} s on {pick} now; waited {} s of placement.finish_wait_max_s {bound}",
            there.ceil(), wait.ceil(), if promised > 0 { format!(" beside the {promised} promised to jobs holding before it") } else { String::new() }, here_s.ceil(), needs.waited_s,
        ), prior.unwrap_or_else(|| FinishHold { host: host.to_owned(), since_ms: now, until_ms: limit_ms.min(now.saturating_add((wait.ceil() * 1000.0) as u64)) })))
    }

    /// The cores on `host` promised to queued jobs that hold for it (`FinishHold`) and go before job `id`: their leasts.
    /// Before it is dispatch order, so a p0 is never behind a normal that held first, and two holders never each yield to
    /// the other. A submit not yet recorded goes behind every holder no less urgent than it (`urgency`).
    fn promised_on(&self, snap: &StoreSnapshot, host: &str, id: &str, urgency: (bool, usize), now: u64) -> u32 {
        let now_s = now as f64 / 1000.0;
        let mine = snap.jobs.get(id).map(|j| self.dispatch_order(j, now_s));
        let live = self.live_job_ids(snap);
        live.iter(snap)
            .filter(|j| j.job_id != id && j.state == JobState::Accepted && j.assigned_host.is_none()
                && FinishHold::of(j).is_some_and(|h| h.host == host && h.until_ms > now))
            .filter(|j| match &mine {
                Some(mine) => self.dispatch_order(j, now_s) < *mine,
                None => self.dispatch_urgency(j.land_priority || Self::job_gate_class(&j.extra) == "land-authority", &j.priority) <= urgency,
            })
            .map(|j| j.min_cores).fold(0, u32::saturating_add)
    }

    /// placement.admit_by_measured, live from the settings store over the fabd policy: false counts every grant whole.
    fn admit_by_measured(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.admit_by_measured").and_then(Value::as_bool).unwrap_or(self.config.admit_by_measured)
    }

    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    pub fn evaluate_node(&self, store: &dyn FabStore, node: &NodeRecord, actor: &str, min_cores: u32, max_cores: u32, land_priority: bool, priority: &str, scratch_bytes: u64) -> Result<u32, QueueBlocker> {
        let elastic = self.shrinkable(&self.grant_policy(store.snapshot()), land_priority, min_cores, max_cores, false, &BTreeMap::new());
        self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, PlacementNeeds::from_scratch(scratch_bytes, elastic)).map(|fit| fit.cores)
    }

    /// Why `node` can start no job of `actor`'s now, whatever its load and claims: no wired executor, not online, its last probe could not reach it, quarantined, held, or booked whole by another.
    #[allow(clippy::too_many_arguments)]
    fn node_unusable(&self, store: &dyn FabStore, node: &NodeRecord, (actor, named): (&str, Option<&str>), canary: Option<&str>, land: bool, min_cores: u32, now: u64) -> Option<QueueBlocker> {
        if !self.executor.handles_node(node) {
            return Some(QueueBlocker::for_node(format!("no_executor_for_host: host '{}' has no matching wired executor", node.host), &node.host, min_cores, 0, Vec::new()));
        }
        if node.status != NodeStatus::Online {
            return Some(QueueBlocker::for_node(format!("node_status_{:?}", node.status).to_lowercase(), &node.host, min_cores, 0, Vec::new()));
        }
        if crate::probe::unreachable(node) || self.is_node_quarantined(&node.host, now, min_cores > 0) {
            return Some(QueueBlocker::for_node("node_unreachable", &node.host, min_cores, 0, Vec::new()));
        }
        // Both placement and the empty-node fit must reject an unread limit before falling back to inventory RAM.
        if node.extra.get(crate::probe::MEMORY_UNREAD_KEY).and_then(Value::as_bool) == Some(true) {
            return Some(QueueBlocker::for_node("memory_unread: probe could not read usable job memory", &node.host, min_cores, 0, Vec::new()));
        }
        if let Some(why) = crate::probe::memory_unanswered(node, now, self.config.reading_max_age_ms) {
            return Some(QueueBlocker::for_node(why, &node.host, min_cores, 0, Vec::new()));
        }
        // Any live hold fences its holder's own jobs too; only a drain's own return canary passes, and a RED hold fences land and
        // gate work only (`land`: the job's class is not bulk) (crate::node_drain::fences).
        for hold in crate::node_drain::holds_on(store.snapshot(), &node.host, now) {
            // A game hold is a reserve (crate::reserves): its node lends the player's idle threads to work fab may stop,
            // and evaluate_node_with_needs refuses the rest. With placement.reserves_lend false it fences whole, as before.
            let reserves = crate::reserves::Policy::read(&store.snapshot().settings, &self.config.extra);
            let game_reserve = reserves.lend && reserves.is_game_hold(hold);
            if !game_reserve && crate::node_drain::fences(hold, canary, land, now) {
                let mut b = QueueBlocker::for_node("node_held", &node.host, min_cores, 0, Vec::new());
                b.hold_holder = Some(hold.holder.clone());
                return Some(b);
            }
        }
        if let Some(booking) = store.snapshot().bookings.holding(&node.host, now).find(|b| b.is_whole() && !draws_booking(b, actor, named)) {
            let mut b = QueueBlocker::for_node("node_booked", &node.host, min_cores, 0, Vec::new());
            b.booking_owner = Some(booking.owner.clone());
            return Some(b);
        }
        None
    }

    /// A light node whose profile never takes this ask, whatever its readings (crate::light_node: its kinds, job_cores_max
    /// and work it may not stop): no job waits on it or counts it among the nodes that could finish it.
    fn light_never(node: &NodeRecord, needs: &PlacementNeeds<'_>, cores: u32, land_priority: bool, priority: &str) -> bool {
        crate::light_node::profile(node).is_some_and(|p| !p.kinds.iter().any(|k| k == needs.job_kind.unwrap_or("TEST"))
            || cores > p.job_cores_max || needs.kind.held() || land_priority || priority == "p0")
    }

    /// A node with fewer threads than the job's least can never take it (an unknown count, 0, is no evidence).
    fn too_small(node: &NodeRecord, min_cores: u32) -> bool {
        node.total_cores > 0 && node.total_cores < min_cores
    }

    /// Why a strict pin's node could never start this ask, by thread count alone, or None.
    fn unplaceable_cores(&self, snap: &StoreSnapshot, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool) -> Option<(String, Value)> {
        let node = snap.nodes.get(pin_host.filter(|_| strict)?)?;
        if !Self::too_small(node, min_cores) || !self.live_setting(snap, REFUSE_UNPLACEABLE).and_then(Value::as_bool).unwrap_or(true) { return None; }
        let (host, threads) = (node.host.as_str(), node.total_cores);
        let words = format!("{host} has {threads} threads, under this job's least {min_cores} cores (ask {min_cores}:{max_cores}): a strict pin to it can never start. Ask at most {threads} cores (--cores N, or MIN:MAX with MIN at most {threads}) or pin another node; {REFUSE_UNPLACEABLE} false queues it instead");
        Some((words, json!({ "host": host, "total_cores": threads, "min_cores": min_cores, "max_cores": max_cores, "setting": REFUSE_UNPLACEABLE })))
    }

    /// The width a job of the kind waits to start on, when its own least is under it: the kind's start_share of its
    /// ask, read on the largest node it may take. A gate's programs read their core count once, as it starts
    /// (node_runner.rs CARGO_BUILD_JOBS, RUST_TEST_THREADS), so one started on 1 core of 64 keeps 1 compile job and 2
    /// test threads to its end whatever its node frees. The kind's learned width does not lower it: that width is what
    /// runs so started used.
    fn start_width(snap: &StoreSnapshot, kind: &job_kinds::Needs, (min, max): (u32, u32), hard_pin: Option<&str>, exclude: &[String]) -> Option<StartWidth> {
        if kind.start_share <= 0.0 || kind.start_wait_s == 0 { return None; }
        let widest = snap.nodes.values().filter(|n| hard_pin.map_or(n.status == NodeStatus::Online && !exclude.contains(&n.host), |p| p == n.host))
            .map(|n| n.total_cores).max().filter(|&n| n > 0)?;
        let cores = (f64::from(max.min(widest)) * kind.start_share).ceil() as u32;
        (cores > min).then_some(StartWidth { cores, wait_s: kind.start_wait_s, own_least: min, ask: max })
    }

    /// The first requirement that keeps this ask off every node it may run on, with what each holds of that kind, or None.
    fn unplaceable_requires(&self, snap: &StoreSnapshot, req: &SubmitRequest, requires: &[String]) -> Option<(String, Value)> {
        let nodes = self.requires_nodes(snap, req, requires);
        let lacks = |n: &NodeRecord, r: &str| requirements::evidence(n, r) == Evidence::Unsupported;
        let first = nodes.first().and_then(|n| requires.iter().find(|r| lacks(n, r)))?;
        if !nodes.iter().all(|n| requires.iter().any(|r| lacks(n, r))) { return None; }
        let now = now_ms();
        // A value no node holds, else each node lacks its own and only the set is held by none.
        let nowhere = requires.iter().find(|r| nodes.iter().all(|n| lacks(n, r)));
        let mut held: Vec<String> = nodes.iter().filter_map(|n| {
            let lacked = nowhere.or_else(|| requires.iter().find(|r| lacks(n, r)))?;
            let kind = requirements::kind(lacked);
            let has = requirements::held(n, kind);
            let off = if n.status == NodeStatus::Online { String::new() } else { format!(" ({})", Self::status_word(n)) };
            let of = if nowhere.is_some() { String::new() } else { format!(" of {kind}") };
            let age = requirements::unread_ms(n, kind, now).map_or(String::new(), |ms| format!(" (read last over {} s ago)", ms / 1000));
            Some(format!("{}{off} holds {}{of}{age}", n.host, if has.is_empty() { "none".to_owned() } else { has.join(", ") }))
        }).collect();
        if req.pin_host.is_none() {
            held.extend(snap.nodes.values().filter(|n| !nodes.iter().any(|m| m.host == n.host) && requirements::supports(n, requires))
                .map(|n| format!("{} holds {} but takes only a job pinned to it", n.host, if nowhere.is_some() { "it" } else { "them" })));
        }
        let what = match nowhere {
            Some(r) if !requirements::measured(requirements::kind(r)) => format!("--require {r}: no node holds it (no probe measures {0}, and no node's inventory states this {0})", requirements::kind(r)),
            Some(r) => format!("--require {r}: no node holds it"),
            None => format!("--require {}: no one node holds them all", requires.join(", ")),
        };
        let words = format!("{what}, so this job could never start: {}. Ask for one of these, or drop the requirement if the job does not need it; {REFUSE_UNPLACEABLE} false queues it. If you just installed it, ask again in a few seconds: the nodes are asked now.", held.join("; "));
        Some((words, json!({ "requirement": nowhere.unwrap_or(first), "held": held, "setting": REFUSE_UNPLACEABLE })))
    }

    /// The nodes whose inventory judges this ask's requirements: a hard pin's node alone, else every node that takes unpinned
    /// work of its executor, and the node it prefers. None for an ask with no requirement or with the setting off.
    fn requires_nodes<'a>(&self, snap: &'a StoreSnapshot, req: &SubmitRequest, requires: &[String]) -> Vec<&'a NodeRecord> {
        if requires.is_empty() || !self.live_setting(snap, REFUSE_UNPLACEABLE).and_then(Value::as_bool).unwrap_or(true) { return Vec::new(); }
        let executor = req.extra.get("executor").and_then(Value::as_str);
        let hard = self.pin_hard(snap, req.strict, &req.extra);
        snap.nodes.values().filter(|n| match req.pin_host.as_deref() {
            Some(pin) if hard || pin == n.host => pin == n.host,
            _ => Self::node_auto_place(n) && Self::node_matches_executor(&self.config, n, executor),
        }).collect()
    }

    fn status_word(node: &NodeRecord) -> String { format!("{:?}", node.status).to_lowercase() }

    /// One line for a queued ask that no node can start now for its requirements: the nodes it waits for, each with why it
    /// cannot take it now (off, held, booked, or no reading of the kind yet). None when a node that holds them all is up and
    /// free of holds: that is an ordinary queue. The reply carries it as ask_note, which every client prints as a warning.
    fn requires_wait_note(&self, store: &dyn FabStore, req: &SubmitRequest, requires: &[String], job: &JobRecord) -> Option<String> {
        let (now, land) = (now_ms(), self.job_class(job) != "bulk");
        let who = (job.submitted_by.as_str(), job.extra.get(BOOKING_KEY).and_then(Value::as_str));
        let mut waits = Vec::new();
        for n in self.requires_nodes(store.snapshot(), req, requires) {
            if requires.iter().any(|r| requirements::evidence(n, r) == Evidence::Unsupported) { continue; }
            let unread = requires.iter().find(|r| requirements::evidence(n, r) == Evidence::Unknown);
            let why = match (self.node_unusable(store, n, who, crate::node_drain::canary_of(job), land, job.min_cores, now), unread) {
                (None, None) => return None,
                (Some(_), _) if n.status != NodeStatus::Online => Self::status_word(n),
                (Some(b), _) => match (b.hold_holder, b.booking_owner) {
                    (Some(holder), _) => format!("held by {holder}"),
                    (_, Some(owner)) => format!("booked by {owner}"),
                    _ => b.reason,
                },
                (None, Some(r)) => format!("no reading of {} yet", requirements::kind(r)),
            };
            waits.push(format!("{} ({why})", n.host));
        }
        (!waits.is_empty()).then(|| format!("--require {}: no node can start this job now; it waits for {}", requires.join(", "), waits.join(" or ")))
    }

    fn is_executor_local_cfg(config: &FabConfig, exec_id: &str) -> bool {
        if matches!(exec_id, "local" | "local-process") {
            return true;
        }
        config
            .extra
            .get("executors")
            .and_then(Value::as_object)
            .and_then(|m| m.get(exec_id))
            .and_then(|ex| ex.get("driver"))
            .and_then(Value::as_str)
            == Some("local-process")
    }

    fn has_non_local_executor_cfg(config: &FabConfig) -> bool {
        config
            .extra
            .get("executors")
            .and_then(Value::as_object)
            .is_some_and(|m| m.keys().any(|id| !Self::is_executor_local_cfg(config, id)))
    }

    fn configured_default_executor(config: &FabConfig) -> Option<&str> {
        config
            .extra
            .get("default_executor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    fn effective_target_executor<'a>(config: &'a FabConfig, requested: Option<&'a str>) -> Option<&'a str> {
        requested
            .filter(|s| !s.is_empty())
            .or_else(|| Self::configured_default_executor(config))
    }

    fn is_local_process_node_cfg(config: &FabConfig, node: &NodeRecord) -> bool {
        let Some(execs) = config.extra.get("executors").and_then(Value::as_object) else {
            return false;
        };
        let exec_id = node
            .executor
            .as_deref()
            .or_else(|| (node.host == "local").then_some("local"));
        let Some(id) = exec_id else {
            return false;
        };
        execs
            .get(id)
            .and_then(|ex| ex.get("driver"))
            .and_then(Value::as_str)
            == Some("local-process")
    }

    fn node_is_local_cfg(config: &FabConfig, node: &NodeRecord) -> bool {
        Self::is_local_process_node_cfg(config, node)
            || node.host == "local"
            || node
                .executor
                .as_deref()
                .is_some_and(|e| Self::is_executor_local_cfg(config, e))
    }

    fn node_matches_executor(config: &FabConfig, node: &NodeRecord, requested: Option<&str>) -> bool {
        match Self::effective_target_executor(config, requested) {
            Some(target) if Self::is_executor_local_cfg(config, target) => {
                Self::node_is_local_cfg(config, node) || node.executor.as_deref() == Some(target)
            }
            Some(target) => {
                if Self::node_is_local_cfg(config, node) {
                    return false;
                }
                node.executor.as_deref().is_none_or(|e| e == target)
            }
            None => !(Self::has_non_local_executor_cfg(config) && Self::node_is_local_cfg(config, node)),
        }
    }

    /// Whether `synthetic_local_node()` fallback is permitted when `nodes` is empty.
    fn allows_local_fallback(&self, requested: Option<&str>) -> bool {
        if !self.config.local_fallback_enabled {
            return false;
        }
        match Self::effective_target_executor(&self.config, requested) {
            Some(target) => Self::is_executor_local_cfg(&self.config, target),
            None => !Self::has_non_local_executor_cfg(&self.config),
        }
    }

    fn is_local_process_node(&self, node: &NodeRecord) -> bool {
        Self::is_local_process_node_cfg(&self.config, node)
    }

    /// When this fabd started: capacity.read names it, so a reader sees a restart on the same release and policy.
    pub(crate) fn started_at_ms(&self) -> u64 { self.started_at_ms }

    fn local_reserve_threads(&self) -> u32 {
        self.config.extra.get("placement.local_reserve_threads").and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()).unwrap_or(1)
    }

    /// Whether the end of fab's own jobs on `node` could let the strict pin `job` start there.
    fn pin_can_drain(&self, store: &dyn FabStore, node: &NodeRecord, job: &JobRecord, now: u64) -> bool {
        if Self::too_small(node, job.min_cores) || self.node_unusable(store, node, (&job.submitted_by, job.extra.get(BOOKING_KEY).and_then(Value::as_str)),
            crate::node_drain::canary_of(job), job.land_priority || self.job_class(job) != "bulk", job.min_cores, now).is_some() { return false; }
        if job.exclude_hosts.contains(&node.host)
            || requirements::recorded(&job.extra).iter().any(|r| requirements::evidence(node, r) != Evidence::Supported) { return false; }
        let booked_of = |of: fn(&NodeBooking) -> Option<u64>| -> u64 {
            store.snapshot().bookings.holding(&node.host, now).filter(|b| !job_draws_booking(b, job)).filter_map(of).sum()
        };
        let wanted = self.wanted_cores(&node.host, now);
        let booked = booked_of(NodeBooking::booked_cores);
        if wanted > 0 || booked > 0 {
            let capacity = if self.is_local_process_node(node) {
                node.total_cores.saturating_sub(self.local_reserve_threads()).max(1)
            } else { self.unbooked_capacity(node, job, self.config.land_reserve_cores_for(&node.host)) };
            if capacity.saturating_sub(wanted).saturating_sub(u32::try_from(booked).unwrap_or(capacity)) < job.min_cores { return false; }
        }
        if node.memory_total_bytes > 0 || node.memory_available_bytes > 0 {
            // Free as the probe read it, and what each fab job there gives back: what it was read to use, else what it asked.
            let asked = |j: &JobRecord| j.extra.get("memory_need_bytes").or_else(|| j.extra.get("memory_ask_bytes")).and_then(Value::as_u64).unwrap_or(0);
            let snap = store.snapshot();
            let live = self.live_job_ids(snap);
            let given_back = live.iter(snap)
                .filter(|j| j.job_id != job.job_id && j.assigned_host.as_deref() == Some(node.host.as_str()))
                .fold(0u64, |sum, j| sum.saturating_add(j.extra.get("observed_memory_bytes").and_then(Value::as_u64).unwrap_or_else(|| asked(j))));
            let most = if node.memory_total_bytes > 0 { node.memory_total_bytes } else { u64::MAX };
            let free = if node.memory_available_bytes > 0 { node.memory_available_bytes } else { most };
            let available = free.saturating_add(given_back).min(most)
                .saturating_sub(booked_of(NodeBooking::booked_mem_gb).saturating_mul(crate::BYTES_PER_GIB));
            let need = asked(job);
            let empty = NodeRunnerClaims::new(self.config.memory_policy.clone());
            if empty.check_memory_admission(&node.host, &job.job_id, need, available, None).is_err() { return false; }
        }
        true
    }

    /// Additional CPU room for a whole land-priority gate, before job-specific checks. A zero
    /// minimum returns even a zero fit with its basis. No project, pin, or prior shrink credit.
    pub(crate) fn whole_gate_room(&self, store: &dyn FabStore, node: &NodeRecord, actor: &str) -> GateRoom {
        let busy_per_thread = self.gate_runq_reading(store.snapshot(), node, now_ms(), true);
        let gate = |cores, basis, memory_room_bytes| GateRoom { cores, basis, busy_per_thread, memory_room_bytes };
        if node.total_cores == 0 { return gate(None, "unknown", None); }
        // Placement never auto-places an unpinned gate there, and light nodes refuse every gate, land, or p0 ask
        // (light_node::refusal).
        if !Self::node_auto_place(node) || crate::light_node::profile(node).is_some() { return gate(Some(0), "blocked", None); }
        let kind = self.job_kinds(store.snapshot()).needs(&job_kinds::Signs { class: "land", gate: true, ..Default::default() });
        let needs = PlacementNeeds { kind, land_work: true, owns_land: true, ..PlacementNeeds::from_scratch(0, false) };
        match self.evaluate_node_cpu(store, node, actor, 0, 0, true, "p0", needs) {
            Ok(fit) => {
                // The free RAM a new job's need must fit under, by check_memory_admission_with_need's terms with no job.
                let room = self.mem_operands(node, None, &needs, fit.booked_mem_gb, fit.booked_mem_resident).and_then(|m| {
                    self.memory_claims_now(store.snapshot(), node).ok().map(|c| c.memory_room_bytes(&node.host, m.effective_avail, m.slice_budget, None))
                });
                gate(Some(fit.free.min(fit.want_limit)), if fit.measured { "measured" } else { "claims" }, room)
            }
            Err(b) if b.reason.starts_with("reading_unknown:") => gate(None, "unknown", None),
            Err(_) => gate(Some(0), "blocked", None),
        }
    }

    /// The busy cores per thread the calm bar (placement.gate_max_runq_per_core) compares on `node`: land work reads it net
    /// of what its land reserve gets back (land_gives_back): the reserve's borrowers yield once the gate waits short there,
    /// which it can only do once this bar lets it through. And what a gate's holds took back there since the reading
    /// (`gate_held_back`). None with no fresh reading.
    fn gate_runq_reading(&self, snap: &StoreSnapshot, node: &NodeRecord, now: u64, land_work: bool) -> Option<f64> {
        Self::busy_per_thread(&self.config, node, now).map(|raw| self.gate_runq_net(snap, node, raw, land_work))
    }

    /// `raw` busy cores per thread (busy_per_thread) as the calm bar reads them on `node`: net, for land work, of what its
    /// land reserve gets back and what a gate's holds took back there (gate_runq_reading).
    fn gate_runq_net(&self, snap: &StoreSnapshot, node: &NodeRecord, raw: f64, land_work: bool) -> f64 {
        let giving = if land_work { f64::from(self.land_gives_back(snap, node)) + self.gate_held_back(snap, node) } else { 0.0 };
        (raw - giving / f64::from(node.total_cores.max(1))).max(0.0)
    }

    /// placement.gate_max_runq_per_core as placement reads it now (the live setting over the policy); None when it is off.
    pub(crate) fn gate_runq_bound(&self, snap: &StoreSnapshot) -> Option<f64> {
        crate::gate_calm::effective_config(&self.config.gate_calm, &snap.settings).gate_max_runq_per_core
    }

    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    fn evaluate_node_cpu(&self, store: &dyn FabStore, node: &NodeRecord, actor: &str, min_cores: u32, max_cores: u32, land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Result<CpuFit, QueueBlocker> {
        let release_floor = self.grant_policy(store.snapshot()).grant_release_floor_cores;
        let (used, blocking_jobs) = self.used_cores_on_host_live(store.snapshot(), &node.host);
        if let Some(mut b) = self.node_unusable(store, node, (actor, needs.booking), needs.drain_canary, needs.land_work || land_priority, min_cores, now_ms()) {
            b.blocking_jobs = blocking_jobs;
            return Err(b);
        }
        // The node's core bookings add up. `booked_cores`: what the asker's own booking and the others' draws leave held against
        // it; `booked_whole`: those same bookings' cores before any draw, of which `booked_drawn` are in use.
        let (mut booked_cores, mut booked_by_anyone, mut booked_whole, mut booked_drawn) = (0u32, 0u32, 0u32, 0u32);
        let mut booked_mem_gb = 0u64;
        let mut mem_owners: Vec<&str> = Vec::new();
        // The booking holders' fab work on the node, resident as its last lookup read it: the node's measured free memory
        // already leaves it out, so a booking's memory reserves only what its own work does not yet hold.
        let mut booked_mem_resident = 0u64;
        for booking in store.snapshot().bookings.holding(&node.host, now_ms()) {
            let cores = booking.booked_cores().map_or(0, |c| u32::try_from(c).unwrap_or(node.total_cores));
            booked_by_anyone = booked_by_anyone.saturating_add(cores);
            if draws_booking(booking, actor, needs.booking) { continue; }
            let undrawn = self.undrawn_cores(store.snapshot(), booking, cores);
            booked_cores = booked_cores.saturating_add(undrawn);
            booked_whole = booked_whole.saturating_add(cores);
            let drawn = if booking.book_id().is_none() { self.booking_claims(store.snapshot(), booking) } else { cores.saturating_sub(undrawn) };
            booked_drawn = booked_drawn.saturating_add(drawn);
            if let Some(m) = booking.booked_mem_gb() {
                booked_mem_gb = booked_mem_gb.saturating_add(m);
                mem_owners.push(&booking.owner);
                let resident = Self::holder_resident_bytes(store.snapshot(), booking).min(m.saturating_mul(crate::BYTES_PER_GIB));
                booked_mem_resident = booked_mem_resident.saturating_add(resident);
            }
        }
        let booked_mem_owner = (!mem_owners.is_empty()).then(|| mem_owners.join(", "));
        let now = now_ms();
        let pin_hold = match needs.pin { PinSide::Beside(h) => Some(h), _ => None };
        let kept = pin_hold.map_or(0, |h| h.cores);
        let (mut borrowed, mut borrowed_least) = (BTreeMap::new(), false);
        let is_reserve = land_priority || needs.owns_land;
        let local_process = self.is_local_process_node(node);
        // Only inventory hosts hold cores. A generic wake label cannot reserve the synthetic local fallback.
        let wanted = if store.snapshot().nodes.contains_key(&node.host) { self.wanted_cores(&node.host, now) } else { 0 };
        let mut measured = false;
        let mut want_limit = u32::MAX;
        let (free, short_reason) = if local_process {
            let (free, local_reserve) = if used == 0 && booked_cores == 0 && wanted == 0 && kept == 0 {
                (node.total_cores.max(min_cores), 0)
            } else {
                let local_reserve = self.local_reserve_threads();
                let capacity = node.total_cores.saturating_sub(local_reserve).max(1).saturating_sub(booked_cores);
                let avail = capacity.saturating_sub(used).saturating_sub(wanted).saturating_sub(kept);
                if avail < min_cores {
                    if let Some(h) = pin_hold { return Err(h.cores_refusal(&node.host, avail, min_cores, blocking_jobs)); }
                    if wanted > 0 {
                        return Err(QueueBlocker::for_want(&node.host, wanted, avail, min_cores, blocking_jobs));
                    }
                    let reason = if booked_cores > 0
                        && node.total_cores.saturating_sub(local_reserve).max(1).saturating_sub(used) >= min_cores
                    {
                        format!("{} booked cores leave {avail} free, under ask {min_cores}", node.host)
                    } else {
                        "insufficient_cores".to_owned()
                    };
                    let mut b = QueueBlocker::for_node(reason, &node.host, min_cores, avail, blocking_jobs);
                    b.cores_short = true;
                    b.finish_capacity = max_cores.min(if booked_cores == 0 { node.total_cores } else { capacity });
                    return Err(b);
                }
                (avail, local_reserve)
            };
            let short_reason = (free < max_cores).then(|| format!(
                "{} local-process admission left {free} cores ({used} claimed, {local_reserve} reserved, {booked_cores} booked, {wanted} wanted)", node.host,
            ));
            (free, short_reason)
        } else {
            if let (Some(fab_w), Some(sib_w)) = (node.fab_slice_cpu_weight, node.sibling_max_cpu_weight) {
                if fab_w < sib_w {
                    return Err(QueueBlocker::for_node(format!("cpu_weight_drift: fab_slice={fab_w} < sibling_max={sib_w}"), &node.host, min_cores, 0, blocking_jobs));
                }
            }
            let window = node.extra.contains_key(crate::probe::IDLE_WINDOW_KEY);
            let fresh = match Self::reading_age(&self.config, node, now) {
                Ok(age) => Some(age),
                Err(why) if self.config.measured_gate_enabled && !window && node.measured_at_ms.is_some() => {
                    return Err(QueueBlocker::for_node(format!("reading_unknown: {why}"), &node.host, min_cores, 0, blocking_jobs));
                }
                Err(_) => None,
            };
            // One admission rule on every node. Claims split in two. A guaranteed claim is a job's least, or its whole grant
            // when it holds it whole (a quiet, exact or width-protected job; a land gate's least up to
            // placement.gate_min_cores, or its kind's learned width when lower, placement.learned_claims_land:
            // JobEngine::guaranteed_of); guaranteed claims never pass the node's capacity, whatever its idle reads. The rest
            // of an elastic grant is admitted by what is free: the node's measured free threads (its /proc/stat window less
            // its reserve, bookings, wants and the starts the window does not show yet, counted once) above
            // placement.admit_idle_floor_pct, times placement.admit_overcommit_max. A whole ask takes its cores from the
            // guaranteed room and the measured free threads. With no fresh reading, a stall past
            // placement.admit_io_pressure_max_pct or placement.admit_by_measured off, every grant counts whole against
            // capacity. Replaced placement.stretch_exact_asks, overcommit_kinds and grant_within_load, and the claim-only
            // learned use. Free is the reading less what fab's own jobs burst past their grants (burst_given_back), but for a
            // quiet ask, whose cores must be idle and not only yielding (the calm gates, busy_per_thread, read the raw load
            // for the same reason), and for a whole ask while job.weight_by_claim is off: its weight then follows no claim and
            // need not win those cores.
            let granted = used;
            let threads = f64::from(node.total_cores);
            let whole = !needs.elastic || land_priority || needs.kind.held();
            let cpu_at = crate::probe::idle_window_covered_at_ms(node);
            let busy = fresh.and(node.measured_idle_pct).filter(|p| p.is_finite()).map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * threads);
            let back = self.yielding_burst(store.snapshot(), node, &needs, whole, busy, now);
            let busy_words = busy.map_or(String::new(), |b| if back.cores > 0.0 {
                format!("{b:.1} busy ({:.1} of it fab's own jobs past their grants, given back by CPUWeight)", back.cores)
            } else { format!("{b:.1} busy") });
            if let (true, false, Some(age_ms)) = (self.config.measured_gate_enabled, window, fresh) {
                if let Some(idle) = node.measured_idle_pct.filter(|&idle| idle + 100.0 * back.cores / threads.max(1.0) < self.config.min_measured_idle_pct) {
                    let given = if back.cores > 0.0 { format!(", {busy_words}") } else { String::new() };
                    return Err(QueueBlocker::for_node(format!("measured_busy: idle={idle:.1}% (<{:.1}%), age={age_ms}ms{given}", self.config.min_measured_idle_pct), &node.host, min_cores, 0, blocking_jobs));
                }
                if let Some(pressure) = node.cpu_pressure_some_pct.filter(|&p| p > self.config.max_cpu_pressure_some_pct) {
                    return Err(QueueBlocker::for_node(format!("measured_busy: cpu_pressure_some={pressure:.1}% (>{:.1}%), age={age_ms}ms", self.config.max_cpu_pressure_some_pct), &node.host, min_cores, 0, blocking_jobs));
                }
            }
            let is_scheduler_host = self.config.effective_scheduler_host() == Some(node.host.as_str())
                || (node.host == "local" && store.snapshot().nodes.is_empty());
            let sched_reserve = if is_scheduler_host { self.config.effective_scheduler_reserve().min(node.total_cores) } else { 0 };
            let node_reserve = Self::node_reserve_threads(node).min(node.total_cores);
            // What admission counts as used: the reading less the bursts given back.
            let load = busy.map(|b| b - back.cores);
            let uncovered = self.uncovered_cores(store.snapshot(), &node.host, cpu_at, needs.exclude_key);
            // The starts the reading saw but that have not ramped yet (job.kinds ramp_s): what of their grant it misses.
            let ramps = self.ramping_on(store.snapshot(), &node.host, cpu_at, needs.exclude_key);
            let ramping: f64 = ramps.iter().map(|r| r.cores).sum::<f64>() + 0.0;
            let ramp_words = ramp_words(&ramps);
            let stall_bar = self.stall_bar(store.snapshot());
            let overcommit_max = self.live_or(store.snapshot(), OVERCOMMIT_MAX, self.config.admit_overcommit_max);
            let io_bar = needs.light_bar(stall_bar).unwrap_or(stall_bar);
            let stalls: Vec<String> = [("I/O", node.io_pressure_full_pct, io_bar), ("memory", node.memory_pressure_full_pct, stall_bar)].into_iter()
                .filter_map(|(name, pct, bar)| pct.filter(|p| *p > bar).map(|p| format!("{name} pressure {p:.3}%"))).collect();
            let snap = store.snapshot();
            let by_claims = if !self.admit_by_measured(snap) {
                Some("placement.admit_by_measured is off".to_owned())
            } else if busy.is_none() {
                Some("no fresh measured idle".to_owned())
            } else if !stalls.is_empty() {
                Some(format!("{} is past {}", stalls.join(" and "), stall_words(io_bar, stall_bar, false)))
            } else { None };
            let policy = crate::reserves::Policy::read(&store.snapshot().settings, &self.config.extra);
            // What the land reserve holds against this job: what landing work does not use of it, grown to the least of a
            // landing job waiting short here, and beside it the cores kept for a p0 or long-waiting job (new work, so nothing running answers for it). Land work below a reserve
            // priority takes the reserve as its owner, but holds back from the least of a land job at a reserve priority
            // waiting short here (crate::reserves::LAND_FIRST_KEY): a pre-gate never starts on the cores the train waits for.
            let below_first = policy.land_first && is_reserve && self.below_land_first(land_priority, priority, needs.land_work);
            let waits_hold = if !is_reserve || below_first { self.land_hold_on(&policy, &node.host, needs.exclude_key, is_reserve, crate::priority_rank(priority)) } else { LandHold::default() };
            // Work that is over before the running jobs' ends can fill the hold delays no holder: it passes.
            let passes = waits_hold.fill_ms.is_some_and(|at| self.ends_within(snap, node, &needs, min_cores, at.saturating_sub(now) / 1000, now));
            let (land_hold, long_hold) = if passes { (0, 0) } else { (waits_hold.cores, waits_hold.long) };
            let (land_unused, land_held) = if is_reserve { (0, 0) } else { self.land_reserve_unused(snap, &node.host, needs.exclude_key, by_claims.is_some()) };
            let land_reserve = land_unused.max(land_hold).saturating_add(long_hold).min(node.total_cores);
            let game = policy.lend && store.snapshot().node_holds.get(&node.host)
                .is_some_and(|h| crate::node_drain::live(h, now) && policy.is_game_hold(h));
            // A light node is the game's case with a standing owner (crate::reserves Kind::Interactive): every thread is its
            // interactive user's, lent to the work its profile admitted (evaluate_node_with_needs), which it may stop.
            let light_owner = policy.lend && !game && crate::light_node::profile(node).is_some();
            let owner_kind = if game { Some(crate::reserves::Kind::Game) } else if light_owner { Some(crate::reserves::Kind::Interactive) } else { None };
            let whole_owner = owner_kind.is_some();
            let lend_least = needs.restartable && !needs.least_not_lent_on.contains(&node.host);
            let land_borrower = policy.lend && !is_reserve && needs.kind.borrow && (needs.elastic || lend_least);
            let borrower = land_borrower && priority != "p0"; // of a booking or a game
            // A land gate borrows a game's loan too (the game record's lend_to_gates, crate::reserves::Policy::game_borrower),
            // never the land reserve's or a booking's: the player keeps to its own CCD, so the gate on the lent one does not
            // contend with the game, and the game never stops it. Only the idle part, within the same lend_share.
            let gate_on_game = game && !borrower && policy.game_borrower(false, needs.kind.cores == Cores::Gate, needs.quiet);
            let disk_calm = node.io_pressure_full_pct.is_some_and(|p| p.is_finite() && p <= io_bar);
            let threads_lent = if disk_calm { crate::reserves::lendable(node_reserve, 0.0, policy.share(crate::reserves::Kind::Threads)) } else { 0 };
            let outside = busy.map(|b| (b - self.fab_busy_on_host(store.snapshot(), &node.host, cpu_at, |_| false)).max(0.0));
            let held_busy = busy.filter(|_| booked_by_anyone > 0 || wanted > 0)
                .map_or(0.0, |b| (b - self.fab_busy_on_host(store.snapshot(), &node.host, cpu_at, |_| true)).max(0.0));
            let booking_busy = held_busy.min(f64::from(booked_by_anyone));
            let want_busy = (held_busy - booking_busy).min(f64::from(wanted));
            let (land_lent, booking_lent) = if land_borrower {
                let land = if waits_hold.cores == 0 {
                    crate::reserves::lendable(self.config.land_reserve_cores_for(&node.host), f64::from(land_held), policy.share(crate::reserves::Kind::Land)).min(land_reserve)
                } else { 0 };
                // The share caps the original reservation. Its live draws already came out of booked_cores.
                let booking = outside.filter(|_| borrower && booked_cores > 0).map_or(0, |o|
                    crate::reserves::lendable(booked_whole, o + f64::from(booked_drawn), policy.share(crate::reserves::Kind::Booking)));
                (land, booking)
            } else { (0, 0) };
            let game_lent = match owner_kind {
                Some(k) if light_owner || borrower || gate_on_game => outside.map_or(0, |o| crate::reserves::lendable(node.total_cores, o, policy.share(k))),
                _ => 0,
            };
            // A project's floor here (placement.reserves project record) holds against every job but its owner's; it lends its idle part to
            // any work that gives it back (land work included), and nothing new while one of its owner's jobs waits here.
            let floors: Vec<crate::reserves::ProjectReserve> = policy.floors().iter()
                .filter(|r| r.host == node.host && !needs.finish.is_some_and(|f| r.owns(f.project))).cloned().collect();
            let mut project_cores = 0u32;
            let mut project_lent = 0u32;
            // Work nothing may stop, soon over: a floor lends it its least too (the project record's short_loan_s).
            let short = policy.lend && !floors.is_empty() && !needs.restartable && self.ends_within(snap, node, &needs, min_cores, policy.short_loan_s, now);
            let mut floors_left: Vec<(String, u32)> = Vec::with_capacity(floors.len());
            let mut floors_lent: Vec<u32> = Vec::with_capacity(floors.len());
            for r in &floors {
                let (held, guaranteed) = self.project_claims_on_host(snap, &node.host, r, needs.exclude_key);
                let counted = if by_claims.is_some() { held } else { guaranteed };
                let left = r.cores.saturating_sub(counted);
                project_cores = project_cores.saturating_add(left).min(node.total_cores);
                floors_left.push((r.project.clone(), left));
                floors_lent.push(0);
                if policy.lend && needs.kind.borrow && (needs.elastic || lend_least || short) && !self.project_waits_on(&node.host, r) {
                    let loan = crate::reserves::lendable(r.cores, f64::from(held), policy.floor_share(r));
                    project_lent = project_lent.saturating_add(loan).min(project_cores);
                    if let Some(lent) = floors_lent.last_mut() { *lent = loan; }
                }
            }
            let sched_and_guard = node_reserve.saturating_sub(threads_lent).saturating_add(sched_reserve).min(node.total_cores);
            let own_reserve = sched_and_guard;
            // The free threads the reading must still show past this job: a holder is itself admitted above the idle floor, so
            // the cores kept for it lie past that floor and never inside it.
            let floor_pct = self.idle_floor_pct(snap, &node.host);
            let idle_floor = floor_pct / 100.0 * threads;
            let held_free = if land_hold + long_hold == 0 || policy.land_hold_max_s == 0 { 0.0 } else {
                f64::from(land_hold + long_hold) + f64::from(sched_and_guard).max(if waits_hold.past_floor { idle_floor } else { 0.0 })
            };
            // The cores kept for waiting pins: those of a pin that starts on a reserve here are part of that reserve.
            let pins = pin_hold.map_or_else(PinsWithin::default, |h| h.within(land_reserve, booked_cores, &floors_left));
            // A waiting strict pin may borrow nothing it starts on, so every reserve here is already out of its room, and the
            // borrowers inside those reserves are too. Charged again as claims, they would keep it out for as long as new ones
            // came. A pin that is soon over borrows as any borrower does, what is left of a floor included.
            let loan = if matches!(needs.pin, PinSide::Aged) && !(short && project_lent > 0) {
                let charged = land_reserve.saturating_sub(sched_and_guard).saturating_add(booked_cores).saturating_add(project_cores);
                self.on_loan(snap, node, needs.exclude_key, charged, |k| match k {
                    crate::reserves::Kind::Land => land_reserve > 0,
                    crate::reserves::Kind::Booking => booked_cores > 0,
                    crate::reserves::Kind::Project => project_cores > 0,
                    _ => false,
                })
            } else { OnLoan::default() };
            // What is lent already is not lent to the pin again.
            let (land_lent, booking_lent, project_lent) = if loan.claimed > 0 { (0, 0, 0) } else { (land_lent, booking_lent, project_lent) };
            let granted = granted.saturating_sub(loan.claimed);
            // The node's claim capacity and free threads with (lent) or without the reserves' loans; a game hold caps every
            // claim on the node at what it lends (none, for work that cannot give it back).
            // `starts`: the cores of the starts the reading does not show yet (`uncovered`) and of those it shows not yet ramped
            // (`ramping`), taken off its free threads.
            let room_of = |land_lent: u32, booking_lent: u32, project_lent: u32, game_cap: Option<u32>, starts: f64| {
                // A pin on a reserve finds its least there whatever the reserve lends or its owner's outside work fills; the
                // land reserve overlaps the guard, which a land pin leaves free too.
                let land_pins = if pins.land > 0 { sched_and_guard.saturating_add(pins.land) } else { 0 };
                let keep = sched_and_guard.max(land_reserve.saturating_sub(land_lent)).max(land_pins).min(node.total_cores);
                let pins_past_floors: u32 = floors_left.iter().zip(&floors_lent).zip(&pins.floors)
                    .map(|(((_, left), lent), pin)| pin.saturating_sub(left.saturating_sub(if project_lent > 0 { *lent } else { 0 }))).sum();
                let floors_hold = project_cores.saturating_sub(project_lent).saturating_add(pins_past_floors);
                let booked = booked_cores.saturating_sub(booking_lent).max(pins.booking).saturating_add(floors_hold).saturating_add(pins.rest);
                let mut schedulable = node.total_cores.saturating_sub(keep).saturating_sub(booked).saturating_sub(wanted);
                if let Some(cap) = game_cap { schedulable = schedulable.min(cap); }
                let idle_booked = (f64::from(booked_cores) - booking_busy - f64::from(booking_lent)).max(f64::from(pins.booking));
                // A borrower's load is credited only against cores this side still keeps for the reserves it borrows from.
                let on_loan_busy = loan.busy.min(f64::from(keep.saturating_sub(sched_and_guard)) + idle_booked + f64::from(floors_hold));
                let free = load.map(|b| (threads - f64::from(keep).max(held_free) - idle_booked - f64::from(floors_hold) - f64::from(pins.rest) - (f64::from(wanted) - want_busy) - b - starts + on_loan_busy).max(0.0));
                (keep, schedulable, free)
            };
            let (keep, schedulable, measured_free) = room_of(land_lent, booking_lent, project_lent, whole_owner.then_some(game_lent), uncovered + ramping);
            // A want protects actual grant room, not measured idle. Refuse before the measured side. Outside demand
            // reclaims nothing when it alone rules the ask out: the jobs already running finish normally. Where the ask fits
            // beside it, this node gives back as any other does: a grant above its least by a shrink, and a reserve's loan of a
            // job's least to that reserve's owner by a stop (reserve_yield_round).
            measured = by_claims.is_none();
            if wanted > 0 { want_limit = schedulable.saturating_sub(granted); }
            if want_limit < min_cores {
                let avail = want_limit;
                if let Some(h) = pin_hold { return Err(h.cores_refusal(&node.host, avail, min_cores, blocking_jobs)); }
                let mut b = QueueBlocker::for_want(&node.host, wanted, avail, min_cores, blocking_jobs);
                // The ask fits beside the want, and only running grants stand between: what an elastic one holds above its
                // least may be reclaimed for a job that outranks it. The want's own cores never are (schedulable is net of
                // them), nor is anything when the free threads could not carry the ask whatever a shrink gave back.
                // What a start the reading misses gives back on that reclaim is no such thread: it is off `starts` here.
                let given = self.starts_given_back(store.snapshot(), &node.host, cpu_at, &ramps, needs.exclude_key, is_reserve);
                let after = if given > 0.0 { room_of(land_lent, booking_lent, project_lent, whole_owner.then_some(game_lent), (uncovered + ramping - given).max(0.0)).2 } else { measured_free };
                if schedulable >= min_cores && after.is_none_or(|free| free * overcommit_max + 1e-9 >= f64::from(min_cores)) {
                    b.cores_short = true;
                    b.deficit = granted.saturating_sub(schedulable - min_cores);
                    b.reclaim = b.deficit;
                    if by_claims.is_some() { b.grant_debt.insert(node.host.clone()); }
                }
                return Err(b);
            }
            let guaranteed = self.guaranteed_on_host(store.snapshot(), &node.host, needs.exclude_key).saturating_sub(loan.least);
            // Beside a pin's hold the measured free threads already leave out the cores it keeps (pins.rest), so the rest
            // is admitted as any node's is, at placement.pin_hold_overcommit (default placement.admit_overcommit_max).
            let overcommit = match snap.settings.get(PIN_HOLD_OVERCOMMIT) {
                _ if kept == 0 => overcommit_max,
                Some(Value::Null) => overcommit_max, // put back to its default
                _ => self.live_or(snap, PIN_HOLD_OVERCOMMIT, self.config.pin_hold_overcommit.unwrap_or(overcommit_max)),
            };
            let credit = if whole { (f64::from(self.reclaimed_for(needs.exclude_key, &node.host)) - back.shrunk).max(0.0) } else { 0.0 };
            let admit = |keep: u32, schedulable: u32, measured_free: Option<f64>, game_cap: Option<u32>| -> (u32, f64) {
                match (&by_claims, measured_free) {
                    // The cores outranked grants gave back for it count as free, within what placement.admit_overcommit_max
                    // lets the reading admit (free x the bound): their scopes weigh their least, so the reading never shows them.
                    (None, Some(free)) if whole => (guaranteed, f64::from(schedulable.saturating_sub(guaranteed))
                        .min((free + credit).min(free * overcommit).max(free))),
                    (None, Some(free)) => {
                        let floor = (idle_floor - f64::from(keep).max(held_free)).max(0.0);
                        // guaranteed_of protects min(grant, max(least, release floor)). If even that
                        // floor will not fit, only lend up to the remaining guaranteed room.
                        let left = schedulable.saturating_sub(guaranteed);
                        let cap = if left < min_cores.max(release_floor) { left } else { schedulable };
                        // Under a game hold every fab claim on the node stays within what it lends.
                        let cap = game_cap.map_or(cap, |g| cap.min(g.saturating_sub(granted)));
                        let room = ((free - floor).max(0.0) * overcommit).min(f64::from(cap));
                        (guaranteed, room)
                    }
                    _ => (granted, measured_free.map_or(f64::from(schedulable.saturating_sub(granted)), |free| free.min(f64::from(schedulable.saturating_sub(granted))))),
                }
            };
            let (counted, free_f) = admit(keep, schedulable, measured_free, whole_owner.then_some(game_lent));
            let mut avail = (free_f + 1e-9).floor().max(0.0) as u32;
            // A strict pin past its patience starts on its least where only later starts' growth is in its way.
            let mut starts = uncovered + ramping;
            if matches!(needs.pin, PinSide::Aged) && avail < min_cores {
                let first_ms = now.saturating_sub(needs.pin_waited_ms);
                let without = (starts - self.starts_after(snap, &node.host, cpu_at, &ramps, needs.exclude_key, first_ms)).max(0.0);
                let free = room_of(land_lent, booking_lent, project_lent, whole_owner.then_some(game_lent), without).2;
                if admit(keep, schedulable, free, whole_owner.then_some(game_lent)).1 + 1e-9 >= f64::from(min_cores) {
                    (avail, starts) = (min_cores, without);
                }
            }
            let fits_with_loans = avail >= min_cores;
            if land_lent + booking_lent + project_lent + game_lent > 0 {
                // A game caps the entire grant, including any cores also lent by land, a project floor or a booking.
                // Measure those loans against the same game cap; they cannot hide the game loan.
                let cap = whole_owner.then_some(game_lent);
                let (keep0, schedulable0, free0) = room_of(0, 0, 0, cap, starts);
                let base = (admit(keep0, schedulable0, free0, cap).1 + 1e-9).floor().max(0.0) as u32;
                let avail0 = if whole_owner { 0 } else { base };
                let protected = min_cores.max(release_floor);
                // A gate on a game loan is never stopped for it (gate_on_game): its least may be the game's.
                // Work a light node admitted is its owner's to stop, whatever its ask (crate::light_node).
                if avail0 < protected && !lend_least && !gate_on_game && !light_owner {
                    let by_floors = if short && project_lent > 0 {
                        let (keep, schedulable, free) = room_of(0, 0, project_lent, cap, starts);
                        (admit(keep, schedulable, free, cap).1 + 1e-9).floor().max(0.0) as u32
                    } else { avail0 };
                    avail = avail.min(by_floors);
                }
                let cores = avail.min(max_cores);
                if avail >= min_cores && cores > avail0 {
                    borrowed = crate::reserves::attribute(cores.saturating_sub(base), &[
                        (crate::reserves::Kind::Land, land_lent), (crate::reserves::Kind::Project, project_lent),
                        (crate::reserves::Kind::Booking, booking_lent),
                    ]);
                    if let Some(k) = owner_kind { borrowed.insert(k, cores); }
                    borrowed_least = avail0 < protected && !gate_on_game;
                }
            }
            // The cores admission counts as used by the reading, the starts it does not show yet and those it shows not yet
            // ramped: the claim side's measured twin, for the refusal's words.
            let measured_used = load.map_or(0, |b| ((b + uncovered + ramping).max(0.0) - 1e-9).max(0.0).ceil() as u32);
            let effective_used = counted.max(measured_used);
            if avail < min_cores {
                if let Some(h) = pin_hold { return Err(h.cores_refusal(&node.host, avail, min_cores, blocking_jobs)); }
                let project_words = || {
                    let owners: Vec<String> = floors.iter().map(|r| format!("{} {}", r.project, r.cores)).collect();
                    format!("project_reserve: {} keeps {} cores for {} (placement.reserves project record), lent {project_lent} now to work that can give them back or is over within the project record's short_loan_s {}", node.host, project_cores, owners.join(", "), policy.short_loan_s)
                };
                let land_words = || if below_first && land_hold.max(long_hold) > 0 {
                    format!("land_reserve: {} keeps {land_reserve} cores for work at a reserve priority waiting on them; land work below that priority starts there after it (placement.land.reserve_first)", node.host)
                } else if long_hold > 0 {
                    format!("land_reserve: {} keeps {land_reserve} cores, {long_hold} of them for a job that has waited past {} or a p0 job", node.host, crate::reserves::HOLD_AFTER_WAIT_KEY)
                } else if !land_borrower {
                    format!("land_reserve: {} keeps {land_reserve} cores for landing work (fab.land_reserve), lent only to work that can give them back (an elastic grant above its least, or work fab may stop)", node.host)
                } else if land_hold > 0 {
                    format!("land_reserve: {} keeps {land_reserve} cores for a landing job waiting on them (crate::reserves)", node.host)
                } else {
                    format!("land_reserve: {} lends {land_lent} of its {land_reserve} land-reserve cores (land work holds the rest); its least goes to no work fab may not stop, or that this node already stopped for its reserve (placement.gate_preempt_max)", node.host)
                };
                // If only the non-returnable minimum failed, name the loan it needed, not the busy
                // reading (which includes that room). The guard can overlap the land reserve.
                let (booking_holds, project_holds, land_holds) = if fits_with_loans {
                    (booking_lent, project_lent, land_reserve.saturating_sub(keep))
                } else {
                    (booked_cores.saturating_sub(booking_lent), project_cores.saturating_sub(project_lent), keep.saturating_sub(own_reserve))
                };
                let over_claims = counted.saturating_add(min_cores) > schedulable;
                let reason = if light_owner {
                    format!("{} is a light node: it lends the idle part of its threads, at most the interactive record's lend_share (placement.reserves) {} of them ({game_lent} now), and takes them back within its yield_s {} when its interactive user needs them: {avail} free for this job, under ask {min_cores}",
                        node.host, policy.share(crate::reserves::Kind::Interactive), policy.yield_s(crate::reserves::Kind::Interactive))
                } else if game {
                    format!("{} is in game mode (a game hold): it lends the idle part of its threads, at most the game record's lend_share (placement.reserves) {} of them ({game_lent} now), only to work fab may stop{}, and gives them back within the game record's yield_s (placement.reserves) {}: {avail} free for this job, under ask {min_cores}",
                        node.host, policy.share(crate::reserves::Kind::Game),
                        if policy.game_borrower(false, true, false) { " and to land gates (the game record's lend_to_gates)" } else { "" },
                        policy.yield_s(crate::reserves::Kind::Game))
                } else if fits_with_loans || (booked_cores > 0 && node.total_cores.saturating_sub(keep).saturating_sub(effective_used) >= min_cores) {
                    // The largest hold is the limit to name: a booking of 1 core hid a land reserve of 8.
                    if project_holds > booking_holds && project_holds >= land_holds { project_words() }
                    else if land_holds > booking_holds { land_words() }
                    else { format!("{} booked cores leave {avail} free, under ask {min_cores}", node.host) }
                } else if node_reserve > threads_lent && node.total_cores.saturating_sub(sched_reserve.max(land_reserve)).saturating_sub(effective_used) >= min_cores {
                    format!("{} keeps {} reserve threads (inventory reserve.threads, a disk-load guard held while its I/O stall reads past {} or unread): {avail} free, under ask {min_cores}", node.host, node_reserve - threads_lent, stall_words(io_bar, stall_bar, false))
                } else if sched_reserve > 0 && node.total_cores.saturating_sub(effective_used) >= min_cores && node.total_cores.saturating_sub(sched_reserve).saturating_sub(effective_used) < min_cores {
                    format!("scheduler_reserve: {sched_reserve} threads reserved for scheduler on {}", node.host)
                } else if project_cores > project_lent && node.total_cores.saturating_sub(counted).saturating_sub(keep).saturating_sub(booked_cores) >= min_cores {
                    project_words()
                } else if land_reserve > land_lent && node.total_cores.saturating_sub(counted).saturating_sub(own_reserve) >= min_cores {
                    land_words()
                } else if over_claims {
                    let words = match (&by_claims, whole) {
                        (Some(why), _) => format!("{granted} claimed (every grant whole: {why})"),
                        (None, true) => format!("{guaranteed} guaranteed (an exact, quiet or land ask takes its grant from the guaranteed room)"),
                        (None, false) => format!("{guaranteed} guaranteed (each elastic grant's least, each whole one's grant)"),
                    };
                    format!("{} claims {words} + {min_cores} exceed capacity {schedulable}", node.host)
                } else if let (None, false, Some(free)) = (&by_claims, whole, measured_free) {
                    format!("node_loaded: {} reads {busy_words} and {uncovered:.1} starting{ramp_words} of {} threads: {free:.3} free less the {}% floor, x placement.admit_overcommit_max {} leaves {avail}, under the min {min_cores} of ask {max_cores}",
                        node.host, node.total_cores, floor_pct, overcommit_max)
                } else if let Some(free) = measured_free {
                    format!("node_loaded: {} reads {busy_words} and {uncovered:.1} starting{ramp_words} of {} threads: {free:.3} free, under the min {min_cores} of ask {max_cores}", node.host, node.total_cores)
                } else {
                    "insufficient_cores".to_owned()
                };
                let mut b = QueueBlocker::for_node(reason, &node.host, min_cores, avail, blocking_jobs);
                b.cores_short = true;
                b.finish_capacity = max_cores.min(schedulable);
                // Shrinking claims cannot fix measured load, a reservation larger than the node, or a busy start.
                if schedulable >= min_cores && measured_free.is_none_or(|p| p + 1e-9 >= f64::from(min_cores)) && counted > schedulable - min_cores {
                    b.deficit = counted - (schedulable - min_cores);
                    if by_claims.is_some() { b.grant_debt.insert(node.host.clone()); }
                }
                // What a reclaim of outranked elastic grants makes admission accept. Counting every grant whole, the whole
                // short (a shrink lowers the claims and the starts the reading does not show yet). By the reading, only when
                // guaranteed room already fits (a shrink toward an elastic grant's least never lowers `guaranteed_of`): for
                // an exact (whole) ask whose free reading covers it within placement.admit_overcommit_max, its whole short
                // (the admit arm credits seen grants and unseen starts lower `uncovered`); otherwise only the part those
                // unshown starts hold (`reclaim_uncovered_only`, never shrinking grants the reading already saw).
                let short = min_cores.saturating_sub(avail).max(b.deficit);
                (b.reclaim, b.reclaim_uncovered_only) = match (&by_claims, measured_free) {
                    (Some(_), _) | (None, None) => (short, false),
                    (None, Some(free)) if whole && schedulable.saturating_sub(guaranteed) >= min_cores
                        && free * overcommit_max + 1e-9 >= f64::from(min_cores) => (short, false),
                    (None, Some(_)) if schedulable.saturating_sub(guaranteed) >= min_cores => {
                        let unc = short.min((uncovered.max(0.0) + 1e-9).floor() as u32);
                        (unc, unc > 0)
                    }
                    (None, Some(_)) => (0, false),
                };
                return Err(b);
            }
            let short_reason = (avail < max_cores).then(|| match (&by_claims, measured_free) {
                (None, Some(free)) => format!(
                    "{} had {avail} free by what is free: {} threads, {busy_words}, {uncovered:.1} starting{ramp_words}, {} reserved (inventory reserve.threads {node_reserve}, scheduler {sched_reserve}, land reserve {land_reserve}), {booked_cores} booked ({booking_busy:.1} of it busy already), {wanted} wanted ({want_busy:.1} of it busy already): {free:.3} free{}",
                    node.host, node.total_cores, keep,
                    if whole { format!(", {guaranteed} of capacity {schedulable} guaranteed") } else { format!(" above the {}% floor, x placement.admit_overcommit_max {}", floor_pct, overcommit_max) },
                ),
                _ => format!(
                    "{} had {avail} free by its claims: {granted} claimed by other jobs of a claim capacity {schedulable} ({} threads less inventory reserve.threads {node_reserve}, scheduler {sched_reserve}, land reserve {land_reserve}, booked {booked_cores}, wanted {wanted}){}",
                    node.host, node.total_cores, by_claims.as_deref().map_or(String::new(), |why| format!(": {why}")),
                ),
            });
            (avail, short_reason.map(|why| pin_hold.map_or_else(|| why.clone(), |h| format!("{why}, beside {} cores {}", h.cores, h.for_whom()))))
        };
        Ok(CpuFit { free, measured, want_limit, short_reason, borrowed, borrowed_least, blocking_jobs, now, is_reserve,
            booked_mem_gb, booked_mem_resident, booked_mem_owner })
    }

    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    fn evaluate_node_with_needs(&self, store: &dyn FabStore, node: &NodeRecord, actor: &str, min_cores: u32, max_cores: u32, land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Result<NodeFit, QueueBlocker> {
        let sandboxed = !needs.tmp_ask.unsandboxed && store.snapshot().settings.get("job.sandbox").and_then(Value::as_str).unwrap_or(&self.config.job_sandbox) == "bwrap";
        // A light node (crate::light_node) takes only what its profile admits, and grants a job at most its job_cores_max:
        // pinned or ranked alike, as every path to a node comes through here.
        let light = crate::light_node::profile(node);
        if let Some(p) = &light {
            let lend = crate::reserves::Policy::read(&store.snapshot().settings, &self.config.extra).lend;
            let ask = crate::light_node::Ask {
                kind: needs.job_kind, cores: max_cores, mem_need: crate::light_node::known_need(needs.mem_need, needs.mem_family).max(needs.mem_ask),
                held_whole: needs.kind.held() || land_priority || priority == "p0",
                rust: needs.rust, unsandboxed: !sandboxed || needs.tmp_ask.user_manager,
            };
            let rust_toolchain = node.extra.get("capabilities").and_then(|c| c.get(requirements::RUST_TOOLCHAIN_TARGET))
                .and_then(Value::as_array).is_some_and(|a| !a.is_empty());
            // A kind that measured over this light node's floor never lands there again, and it reads first: the kind's own
            // runs on this node are what its floor is judged from (placement.node_class_memory_guard), so a kind that
            // measured over it is refused by that peak, not by the ask-derived need a profile also reads. A kind with too
            // few measured runs of its own here falls through to today's ask-based rule.
            let measured = needs.finish.and_then(|f| {
                let kind = f.kind.filter(|k| !k.is_empty())?;
                self.light_class_refusal(store.snapshot(), &KindKey {
                    project: f.project.to_owned(), repo: f.repo.to_owned(), kind: kind.to_owned(), family: f.family.map(str::to_owned), tests: None,
                }, node)
            }).filter(|_| self.class_memory_guard(store.snapshot()));
            let why = if !lend { Some(format!("light_node: {} lends nothing while {} is off: its interactive user keeps it whole", node.host, crate::reserves::LEND_KEY)) }
                else { measured.or_else(|| crate::light_node::refusal(p, node, &ask, rust_toolchain, now_ms(), self.config.reading_max_age_ms)) };
            if let Some(why) = why { return Err(QueueBlocker::for_node(why, &node.host, min_cores, 0, Vec::new())); }
        }
        // Beside a game fab keeps to a job count and a share of the memory (the game record's max_jobs and mem_share), so the
        // jobs sent back at its start (reserve_yield_round) do not come straight back.
        if let Some(hold) = store.snapshot().node_holds.get(&node.host).filter(|h| crate::node_drain::live(h, now_ms())) {
            let snap = store.snapshot();
            let policy = crate::reserves::Policy::read(&snap.settings, &self.config.extra);
            if policy.lend && policy.is_game_hold(hold) {
                let (jobs, mem) = self.live_job_ids(snap).iter(snap)
                    .filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str()) && j.job_id != needs.exclude_key)
                    .fold((1u32, needs.mem_need.max(needs.mem_ask)), |(n, m), j| (n.saturating_add(1), m.saturating_add(Self::memory_need_of(j))));
                if let Some(why) = policy.game_over(jobs, mem, node.memory_total_bytes) {
                    return Err(QueueBlocker::for_node(format!("{} is in game mode (a game hold): with this one, {why} (placement.reserves)", node.host), &node.host, min_cores, 0, Vec::new()));
                }
            }
        }
        let pin_hold = match needs.pin { PinSide::Beside(h) => Some(h), _ => None };
        let disk_unread = node.extra.get(crate::probe::DISK_UNREAD_KEY).and_then(Value::as_bool) == Some(true);
        let CpuFit { free, short_reason, borrowed, borrowed_least, blocking_jobs, now, is_reserve,
            booked_mem_gb, booked_mem_resident, booked_mem_owner, .. } = self.evaluate_node_cpu(store, node, actor, min_cores, max_cores, land_priority, priority, needs)?;
        let mem = self.mem_operands(node, light.as_ref(), &needs, booked_mem_gb, booked_mem_resident);
        // The any-node need: a room on the overflow volume is charged there cold, never netted over a warm slot on the hot store.
        let cold_need = needs.scratch_need;
        let (mut spill, mut hot_spare) = (None, None);
        // Memory, then the hot disk: the first refusal is the live verdict, unless the overflow volume meets a hot refusal.
        let mem_disk: Result<(), QueueBlocker> = 'mem_disk: {
            if let Some(m) = &mem {
                let mem_res = self.memory_claims_now(store.snapshot(), node).map_or_else(
                    |_| Err(("memory claims lock poisoned".to_owned(), None)),
                    |claims| claims.check_memory_admission_with_need(&node.host, needs.exclude_key, needs.mem_ask, m.need, needs.mem_family, m.effective_avail, m.slice_budget, m.floor)
                        .map(|_| ())
                        .map_err(|msg| (msg, claims.free_needed_bytes(&node.host, needs.exclude_key, m.need, m.effective_avail, m.slice_budget, m.floor))),
                );
                if let Err((msg, free_needed)) = mem_res {
                    let mut b = if let Some(owner) = booked_mem_owner.as_deref().filter(|_| m.effective_avail < m.base_avail) {
                        let outside_gb = m.effective_avail / crate::BYTES_PER_GIB;
                        QueueBlocker::for_node(
                            format!("memory_admission: {} has {outside_gb} GB outside the {booked_mem_gb} GB memory booking held by {owner}, under this job's ask ({msg})", node.host),
                            &node.host, min_cores, 0, blocking_jobs.clone(),
                        )
                    } else {
                        QueueBlocker::for_node(format!("memory_admission: {msg}"), &node.host, min_cores, 0, blocking_jobs.clone())
                    };
                    // What free RAM would let it in, when that alone refuses it: node gc frees a memory-backed hot store for it
                    // (node_gc::NodeGcBook::waiting_ram_short_mb, node.hot_tmpfs_evict_for_admission).
                    b.memory_refusal = free_needed.map(|required| json!({ "host": node.host, "free_bytes": m.effective_avail, "required_bytes": required }));
                    break 'mem_disk Err(b);
                }
            }
            let needs = needs.on_host(&node.host);
            // Fail closed: a node whose last probe answered without reading its hot disk is refused, never judged on the
            // inventory's static disk_free_gb (probe.rs DISK_UNREAD_KEY).
            if disk_unread {
                break 'mem_disk Err(QueueBlocker::for_node(format!("disk_unread: {}'s last probe read no free space on its hot disk, so its disk is unknown", node.host), &node.host, min_cores, free, blocking_jobs.clone()));
            }
            if node.disk_total_bytes > 0 {
                let d = self.disk_operands(store, node, &needs, is_reserve || is_reserve_job(land_priority, priority, &self.config.reserve_priorities), now);
                let (disk_free, disk_mb, floor_mb, disk_keep, ask_mb, dp) = (d.disk_free, d.disk_mb, d.floor_mb, d.disk_keep, d.ask_mb, &d.dp);
                let (min_free_gb, expected_disk_gb) = (d.min_free_gb, d.expected_disk_gb);
                let need_mb = needs.scratch_need.div_ceil(compiler_use::MIB);
                let words = if let Some(w) = needs.warm_on(&node.host) {
                    format!("scratch need (its room and growth over {})", slot_words(w))
                } else if needs.scratch_unseen && needs.scratch_need > needs.scratch_ask {
                    format!("scratch need (node.expected_disk_gb: its kind has no figure in the scratch book, {SCRATCH_UNSEEN_FLOOR})")
                } else {
                    compiler_use::need_words(Metric::ScratchBytes, needs.scratch_ask, needs.scratch_need, needs.scratch_family)
                };
                // The hot tier's verdict on this job, each of its disk bars in turn; a refusal may yet be met by the overflow
                // volume below. floor_mb is the floor this job is held to: 0 for a measured need (PlacementNeeds::meets_floor_on).
                let hot: Result<(), QueueBlocker> = 'hot: {
                    if disk_mb < floor_mb || disk_mb < ask_mb {
                        let bar = if disk_mb < floor_mb {
                            format!("the {floor_mb} MB placement floor (node.min_free_gb {min_free_gb} + node.expected_disk_gb {expected_disk_gb})")
                        } else {
                            format!("this job's {need_mb} MB {words} + node.min_free_gb {min_free_gb} + storage.admission_reserve_bytes")
                        };
                        let mut b = QueueBlocker::for_node(format!("disk_blocked: {} has {disk_mb} MB free on its hot disk, under {bar}", node.host), &node.host, min_cores, free, blocking_jobs.clone());
                        b.disk_refusal = Some(self.build_disk_refusal(store, &node.host, disk_free, &needs, disk_keep, min_free_gb, dp, now).0);
                        break 'hot Err(b);
                    }
                    let (live_disk_claims, reserve_disk_claims, disk_claimers) = (d.live_disk_claims, d.reserve_disk_claims, d.disk_claimers);
                    let land_reserve = &d.land_reserve;
                    let land_disk_reserve = land_reserve.bytes;
                    let effective_disk_reserve = d.effective_disk_reserve;
                    let base_required = d.base_required;
                    if live_disk_claims > 0 && disk_free < base_required {
                        let claimed_mb = live_disk_claims.div_ceil(compiler_use::MIB);
                        let noun = if disk_claimers == 1 { "job" } else { "jobs" };
                        let (rec, src_note) = self.build_disk_refusal(store, &node.host, disk_free, &needs, disk_keep, min_free_gb, dp, now);
                        let mut b = QueueBlocker::for_node(format!(
                            "disk_blocked: {} has {disk_mb} MB free on its hot disk, under this job's {need_mb} MB {words} + {claimed_mb} MB claimed by {disk_claimers} starting or running {noun} (placement.disk_claims) + node.min_free_gb {min_free_gb} + storage.admission_reserve_bytes{src_note}",
                            node.host
                        ), &node.host, min_cores, free, blocking_jobs.clone());
                        b.disk_refusal = Some(rec);
                        break 'hot Err(b);
                    }
                    let required = d.required;
                    if disk_free < required {
                        // Keep the stable blocker key via `<rule>: <host> ...` (pass_overs::rule_key). Report the exact
                        // admission operands; the reserve's running jobs already count in live_disk_claims, so only the
                        // unspent reserve is added to the bar.
                        let (mut rec, src_note) = self.build_disk_refusal(store, &node.host, disk_free, &needs, disk_keep, min_free_gb, dp, now);
                        if let Some(obj) = rec.as_object_mut() {
                            obj.insert("land_reserve_bytes".to_owned(), json!(land_disk_reserve));
                            obj.insert("land_reserve_claimed_bytes".to_owned(), json!(reserve_disk_claims));
                            obj.insert("land_reserve_remaining_bytes".to_owned(), json!(effective_disk_reserve));
                            obj.insert("land_reserve_ceiling_bytes".to_owned(), json!(land_reserve.ceiling));
                            obj.insert("land_reserve_half_above_floor_bytes".to_owned(), json!(land_reserve.half_above_floor));
                            obj.insert("land_reserve_book_bytes".to_owned(), json!(land_reserve.book.as_ref().map(|(b, _)| *b)));
                            obj.insert("land_reserve_book_kind".to_owned(), json!(land_reserve.book.as_ref().map(|(_, k)| k)));
                            obj.insert("required_bytes".to_owned(), json!(required));
                        }
                        let free_gb = disk_free / crate::BYTES_PER_GIB;
                        let required_gb = required.div_ceil(crate::BYTES_PER_GIB);
                        let need_gb = needs.scratch_need.div_ceil(crate::BYTES_PER_GIB);
                        let claimed_gb = live_disk_claims.div_ceil(crate::BYTES_PER_GIB);
                        let keep_gb = disk_keep.div_ceil(crate::BYTES_PER_GIB);
                        let reserve_gb = land_disk_reserve.div_ceil(crate::BYTES_PER_GIB);
                        let reserve_claimed_gb = reserve_disk_claims / crate::BYTES_PER_GIB;
                        let reserve_rem_gb = effective_disk_reserve.div_ceil(crate::BYTES_PER_GIB);
                        let slot_note = needs.warm_on(&node.host).map(|w| format!(" over {}", slot_words(w))).unwrap_or_default();
                        let mut b = QueueBlocker::for_node(format!(
                            "land_disk_reserve: {} has {free_gb} GiB free against {required_gb} required ({need_gb} need{slot_note} + {claimed_gb} claimed + {keep_gb} keep + {reserve_rem_gb} of {reserve_gb} GiB land reserve remaining after {reserve_claimed_gb} claimed, sized by {}){src_note}",
                            node.host, land_reserve.words()
                        ), &node.host, min_cores, free, blocking_jobs.clone());
                        b.disk_refusal = Some(rec);
                        break 'hot Err(b);
                    }
                    if let Some(h) = pin_hold.filter(|h| dp.disk_claims && h.disk > 0 && needs.scratch_need > 0 && disk_free < required.saturating_add(h.disk)) {
                        break 'hot Err(QueueBlocker::for_node(format!(
                            "{} has {disk_mb} MB free on its hot disk, {} MB of it {}: the rest is under the {} MB this job needs beside running work",
                            node.host, h.disk.div_ceil(compiler_use::MIB), h.for_whom(), required.div_ceil(compiler_use::MIB)), &node.host, min_cores, free, blocking_jobs.clone()));
                    }
                    Ok(())
                };
                if let Err(refused) = hot {
                    // The node's overflow volume, as its last probe read it beside the hot tier (probe.rs WORK_DISK_KEY): a
                    // filesystem of its own, the rendered disk policy's work role. It takes the job the hot tier refused when
                    // its own free bytes hold the job's cold need beside the claims of the jobs already there and its own keep.
                    let overflow_free = node.extra.get(crate::probe::WORK_DISK_KEY).and_then(|w| w.get("avail_bytes")).and_then(Value::as_u64);
                    let overflow_on = self.live_setting(store.snapshot(), DISK_OVERFLOW).and_then(Value::as_bool).unwrap_or(DEFAULT_DISK_OVERFLOW);
                    let (overflow_claims, _, _) = self.disk_claims_summary(store, &node.host, needs.exclude_key, now, ScratchVolume::Overflow);
                    let overflow_keep = overflow_keep_gb(&self.config.extra, store.snapshot(), &node.host).saturating_mul(crate::BYTES_PER_GIB);
                    let required = cold_need.saturating_add(overflow_claims).saturating_add(overflow_keep);
                    if !overflow_spill(overflow_on, disk_free, disk_keep, required, overflow_free) { break 'mem_disk Err(refused); }
                    // Space holds the room; with a readings file set, the volume's health must too (overflow_health): a slow or
                    // unread volume takes no new room, and the hot refusal says why beside its own rule.
                    if let Err(why) = overflow_health(&overflow_bars(&self.config.extra, self.config.reading_max_age_ms, store.snapshot()), &node.host, node.extra.get(crate::probe::WORK_DISK_KEY),
                        node.extra.get(crate::probe::HOST_IO_FULL_KEY), now) {
                        let mut refused = refused;
                        refused.reason = format!("{}; its overflow volume takes no new room: {why}", refused.reason);
                        break 'mem_disk Err(refused);
                    }
                    spill = Some(spill_target::HotRefused { need: needs.on_host(&node.host).scratch_need, free: disk_free, claimed: d.live_disk_claims, reserve: d.effective_disk_reserve, keep: disk_keep });
                    let pin_disk = pin_hold.filter(|_| dp.disk_claims).map_or(0, |h| h.disk);
                    hot_spare = disk_free.checked_sub(disk_keep.saturating_add(d.live_disk_claims).saturating_add(d.effective_disk_reserve).saturating_add(pin_disk));
                }
            }
            Ok(())
        };
        mem_disk?;
        let needs = needs.on_host(&node.host);
        let tmp = self.job_tmp_on(store, node, &needs, sandboxed, mem.as_ref(), light.as_ref());
        let write_headroom = self.write_policy(store.snapshot())
            .fit(store.snapshot(), node, needs.write_bps, needs.exclude_key, now, self.attempts_in_flight())
            .map_err(|reason| QueueBlocker::for_node(reason, &node.host, min_cores, free, blocking_jobs))?;
        let cores = free.min(max_cores);
        // A job that named no core count has the node's width as its most: the default ceiling cut to it is no shortfall.
        let short_reason = if !needs.cores_unasked { short_reason.map(|why| format!("placed on {cores} of its {max_cores} cores: {why}")) }
            else { short_reason.filter(|_| cores < node.total_cores).map(|why| format!("placed on {cores} cores (it named no core count): {why}")) };
        Ok(NodeFit { write_headroom, cores, short_reason, borrowed, borrowed_least, spill, hot_spare, tmp })
    }

    /// Select a node for a job according to `--host` pin, `--strict`, `exclude_hosts`, and `land_reserve`.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_placement(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, scratch_bytes: u64) -> PlacementDecision {
        let elastic = self.shrinkable(&self.grant_policy(store.snapshot()), land_priority, min_cores, max_cores, false, &BTreeMap::new());
        self.plan_placement_with_needs(store, actor, min_cores, max_cores, pin_host, strict, exclude_hosts, land_priority, priority, PlacementNeeds::from_scratch(scratch_bytes, elastic))
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_placement_with_needs(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> PlacementDecision {
        self.plan_placement_with_needs_note(store, actor, min_cores, max_cores, pin_host, strict, exclude_hosts, land_priority, priority, needs).decision
    }

    pub(crate) fn node_auto_place(node: &NodeRecord) -> bool {
        match node.extra.get("auto_place").or_else(|| node.extra.get("capabilities").and_then(|c| c.get("auto_place"))) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_u64() != Some(0) && n.as_f64() != Some(0.0),
            _ => true,
        }
    }

    pub(crate) fn node_reserve_threads(node: &NodeRecord) -> u32 {
        node.reserve().effective().0
    }

    pub(crate) fn node_spill_lpc(node: &NodeRecord) -> f64 {
        let Some(v) = node.extra.get("spill_lpc").or_else(|| node.extra.get("capabilities").and_then(|c| c.get("spill_lpc"))) else {
            return 0.0;
        };
        if let Some(n) = v.as_u64() { return n as f64; }
        if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
            return if f < 1.0 { f * 100.0 } else { f };
        }
        0.0
    }

    /// The wall a job's next attempt has, in seconds: its timeout, and once a run of a job whose caller declared its wall has
    /// started (`WALL_BY_KEY`) no more than what is left of that from now (0 once it has passed). One law with wave 2 A's
    /// wall check: placement judges expected finish against it, and the attempt runs under it.
    pub(crate) fn wall_left_s(&self, job: &JobRecord, now: u64) -> u64 {
        let timeout = if job.timeout_secs > 0 { job.timeout_secs } else { self.config.default_job_timeout_secs };
        job.extra.get(WALL_BY_KEY).and_then(Value::as_u64).map_or(timeout, |by| timeout.min(by.saturating_sub(now) / 1000))
    }

    /// At a placement, stamp when the verdict its caller declared a wall for is owed (`WALL_BY_KEY`): this run's start + the
    /// declared wall.
    fn stamp_wall_by(job: &mut JobRecord, started_ms: u64) {
        if job.extra.contains_key(WALL_BY_KEY) { return; }
        if let Some(wall_ms) = job.extra.get(WALL_KEY).and_then(Value::as_u64) {
            job.extra.insert(WALL_BY_KEY.to_owned(), json!(started_ms.saturating_add(wall_ms)));
        }
    }

    /// node.pin_patience_s as the store's setting says, else the config's (60 s): how long a caller's soft pin, and its
    /// FAB_AVOID_HOSTS, hold before the job places by the ordinary ranking.
    pub(crate) fn pin_patience_ms(&self, snapshot: &StoreSnapshot) -> u64 {
        snapshot.settings.get("node.pin_patience_s").and_then(Value::as_u64)
            .map_or_else(|| self.config.pin_patience_ms(), |s| s.saturating_mul(1000))
    }

    fn pin_drain(&self, snap: &StoreSnapshot) -> Option<PinDrain> {
        self.live_setting(snap, "node.pinned_drain_enabled").and_then(Value::as_bool).unwrap_or(true).then(|| PinDrain {
            patience_ms: self.pin_patience_ms(snap),
            max_s: self.live_setting(snap, "node.pinned_drain_max_hold_s").and_then(Value::as_u64).unwrap_or(1800),
        })
    }

    /// Said at submit when the ask names nodes to avoid: the caller hears that the job may still run there, before it does.
    fn say_wish(&self, snap: &StoreSnapshot, req: &SubmitRequest, answer: &mut Value) {
        let avoid = avoided_hosts(&req.extra);
        if avoid.is_empty() { return; }
        let mut note = format!("FAB_AVOID_HOSTS {} is a wish: when no other node fits for {} s (node.pin_patience_s) the job may run there; to keep it off: --exclude-host or FAB_EXCLUDE_HOSTS", avoid.join(", "), self.pin_patience_ms(snap) / 1000);
        if let Some(had) = answer.get("ask_note").and_then(Value::as_str) { note = format!("{had}; {note}"); }
        answer["ask_note"] = json!(note);
    }

    /// `exclude_hosts` binds: the job runs on none of them, however long it waits (FAB_EXCLUDE_HOSTS, --exclude-host, and each node fabd moved the job off).
    ///
    /// An elastic seat ask places within its kind's learned width (`needs.learned`, placement.learned_claims), never under
    /// its least: the grant it starts on is what its kind uses, and the resize round grows it toward its ask as it uses
    /// more (grant_release::grow_ceiling). A strict, exact, quiet, p0 or land ask, and a gate, place within their ask.
    #[allow(clippy::too_many_arguments)]
    fn plan_placement_with_needs_note(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Placement {
        let start = Self::start_width(store.snapshot(), &needs.kind, (min_cores, max_cores), pin_host.filter(|_| strict), exclude_hosts);
        let min_cores = start.map_or(min_cores, |s| s.least(needs.waited_s));
        let learned = needs.learned
            .filter(|_| needs.elastic && !strict && !land_priority && !needs.kind.held() && priority != "p0")
            .map(|(w, why)| (w.max(min_cores).max(1), why)).filter(|&(w, _)| w < max_cores);
        let mut placed = self.place_off_avoided(store, actor, min_cores, learned.map_or(max_cores, |l| l.0), pin_host, strict, exclude_hosts, land_priority, priority, needs);
        if let (Some((width, why)), PlacementDecision::Selected { host, .. }) = (learned, &placed.decision) {
            let line = if !needs.cores_unasked {
                Some(format!("placed within its kind's learned width {width} of its ask {max_cores} ({why}; placement.learned_claims); it grows toward its ask as it uses more"))
            } else {
                // Nobody asked for the default ceiling: the width is news only where the node is wider.
                let wider = store.snapshot().nodes.get(host).is_none_or(|n| width < n.total_cores);
                wider.then(|| format!("placed within its kind's learned width {width} (it named no core count; {why}; placement.learned_claims); it grows as it uses more"))
            };
            placed.note = [placed.note.take(), line].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
        }
        // A pin's reason speaks of its own node, and job.preview reads node_unreachable whole.
        if let PlacementDecision::Blocked(b) = &mut placed.decision {
            if pin_host.is_none() && !exclude_hosts.is_empty() && b.reason != "node_unreachable" {
                b.reason.push_str(&format!("; kept off {} (FAB_EXCLUDE_HOSTS or --exclude-host)", exclude_hosts.join(", ")));
            }
        }
        if let Some(s) = start { s.say(&mut placed, needs.waited_s); }
        placed
    }

    /// A node the job avoids (FAB_AVOID_HOSTS) is kept off it while it has waited under node.pin_patience_s; past that, when
    /// no other node takes the job, it places as if the wish were not there and says so on the job (`placement_note`).
    #[allow(clippy::too_many_arguments)]
    fn place_off_avoided(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Placement {
        let place = |off: &[String]| self.place_among(store, actor, min_cores, max_cores, pin_host, strict, off, land_priority, priority, needs);
        // A node the caller pins and avoids both is its pin: the wish says nothing of it.
        let avoid: Vec<&String> = needs.avoid.iter().filter(|h| !exclude_hosts.contains(h) && pin_host != Some(h.as_str())).collect();
        if avoid.is_empty() { return place(exclude_hosts); }
        let off: Vec<String> = exclude_hosts.iter().chain(avoid.iter().copied()).cloned().collect();
        let bound = place(&off);
        let snapshot = store.snapshot();
        let patience_ms = self.pin_patience_ms(snapshot);
        if needs.pin_waited_ms < patience_ms || !matches!(bound.decision, PlacementDecision::Blocked(_)) { return bound; }
        // An avoided node whose disk or memory stalls is no idle capacity: it stays out until it reads calm. On a night when
        // no node reads calm the ordinary ranking takes a stalled one, so patience put a job where its caller said it must
        // not run, onto the slowest disk of all.
        let bar = self.stall_bar(snapshot);
        let stalls = |h: &str| snapshot.nodes.get(h).is_some_and(|n| !node_stalls(n, bar, bar).is_empty());
        let denied: Vec<String> = exclude_hosts.iter().chain(avoid.iter().copied().filter(|h| stalls(h))).cloned().collect();
        if denied.len() == off.len() { return bound; }
        let mut relaxed = place(&denied);
        let PlacementDecision::Selected { host, .. } = &relaxed.decision else { return bound };
        if avoid.contains(&host) {
            let line = format!("ran on {host}, which FAB_AVOID_HOSTS names: no other node fits (waited {} s, node.pin_patience_s {}; FAB_EXCLUDE_HOSTS or --exclude-host keeps a job off a node)",
                needs.pin_waited_ms / 1000, patience_ms / 1000);
            relaxed.note = Some(relaxed.note.take().map_or_else(|| line.clone(), |n| format!("{line}; {n}")));
        }
        relaxed
    }

    /// A job's own speed floor (`placement.min_core_speed_milli`, recorded in its extra), in thousandths; none when unset or 0.
    fn own_floor_milli(extra: &BTreeMap<String, Value>) -> Option<u32> {
        extra.get("min_core_speed_milli").and_then(Value::as_u64).filter(|&v| v > 0).map(|v| u32::try_from(v).unwrap_or(u32::MAX))
    }

    /// Whether a job asked its floor hard: `floor_hard` as recorded, else its strictness.
    fn floor_hard_of(extra: &BTreeMap<String, Value>, strict: bool) -> bool {
        extra.get("floor_hard").and_then(Value::as_bool).unwrap_or(strict)
    }

    /// The land priority dispatch places a queued job with: its own, or a land-authority gate's.
    fn effective_land_priority(job: &JobRecord) -> bool {
        job.land_priority || Self::job_gate_class(&job.extra) == "land-authority"
    }

    /// Whether `node` meets a speed floor, by its floor speed (floor_speeds), as place_among judges it.
    fn meets_floor(speeds: &BTreeMap<String, FloorSpeed>, node: &NodeRecord, floor_milli: u32) -> bool {
        FloorSpeed::of(speeds, node).milli >= floor_milli
    }

    /// place_among's hard speed floor: the one that keeps a job off every slower node however long it waits (no patience
    /// relaxes it, no FLOOR_UNMET opens it). Land work (`land`: a land class or land priority) holds one only as a p0 land
    /// gate (`p0_land_gate`), its own floor or else placement.land.min_core_speed, and only while
    /// placement.land.floor_patience_s is over 0 and its floor is not finish-aware (`finish_aware`:
    /// placement.land.floor_finish_aware, which lets a slower node that finishes it sooner take it): its `floor_hard` is not
    /// read. Any other job holds its own floor when it holds it hard or its patience is 0 (own_floor_terms).
    fn hard_floor_milli(land: bool, p0_land_gate: bool, finish_aware: bool, own_floor: Option<u32>, floor_hard: bool, reserves: &crate::reserves::Policy, patience_s: u64) -> Option<u32> {
        if land {
            (p0_land_gate && !finish_aware).then(|| own_floor.unwrap_or(reserves.land_floor_milli)).filter(|&f| f > 0 && reserves.land_patience_s > 0)
        } else {
            own_floor.filter(|_| floor_hard || patience_s == 0)
        }
    }

    /// How a job that is not land work holds its own floor: hard or not, the seconds a soft one holds, and the setting
    /// that says so. A hard floor of p0 work that is no gate (`gate`: it declared its wall, or asked exact cores as a
    /// qualification does) gives way after placement.land.floor_patience_s, 0 for never. A gate's floor stays hard: its
    /// tests have wall budgets.
    fn own_floor_terms(&self, priority: &str, gate: bool, floor_hard: bool, reserves: &crate::reserves::Policy) -> (bool, u64, &'static str) {
        if floor_hard && priority == "p0" && !gate && reserves.land_patience_s > 0 {
            (false, reserves.land_patience_s, crate::reserves::LAND_PATIENCE_KEY)
        } else {
            (floor_hard, self.config.node_floor_patience_s, "node.floor_patience_s")
        }
    }

    /// capacity.read's and status.read's `placement.floor_kept_off` for a queued job: every node its hard speed floor keeps
    /// it off (hard_floor_milli, meets_floor: place_among's own rule, with the land terms dispatch places it with), less its
    /// pin, which place_among tries before any floor. Empty when no hard floor binds: a soft floor relaxes, so it keeps the
    /// job off nothing for certain. A p0 land gate's finish-aware floor gives way to a slower node that finishes it sooner,
    /// so it lists only the nodes under it with no learned wall for the gate.
    pub fn floor_kept_off(&self, snap: &StoreSnapshot, job: &JobRecord) -> Vec<String> {
        let land_priority = Self::effective_land_priority(job);
        let land = land_priority || self.job_class(job) != "bulk";
        let p0_land_gate = land && job.extra.contains_key(WALL_KEY) && (land_priority || job.priority == "p0");
        let reserves = crate::reserves::Policy::read(&snap.settings, &self.config.extra);
        let own = Self::own_floor_milli(&job.extra);
        let gate = job.extra.contains_key(WALL_KEY)
            || crate::gate_calm::effective_config(&self.config.gate_calm, &snap.settings).exact_p0(&job.priority, job.min_cores, job.max_cores);
        let (floor_hard, patience_s, _) = self.own_floor_terms(&job.priority, gate, Self::floor_hard_of(&job.extra, job.strict), &reserves);
        let Some(floor) = Self::hard_floor_milli(land, p0_land_gate, false, own, floor_hard, &reserves, patience_s) else {
            return Vec::new();
        };
        let speeds = self.floor_speeds(snap, now_ms());
        // A finish-aware floor (place_among: a p0 land gate with no floor of its own, placement.land.floor_finish_aware, and
        // a learned wall for it) keeps the gate off only the nodes under it where no learned wall estimates its finish.
        let key = Self::kind_key(job);
        let of = FinishOf { project: &job.project, repo: &job.repo, kind: Some(&key.kind), family: key.family.as_deref(), tests: key.tests.as_deref(), follow: false, wall_s: None, bound: false, retry: false };
        let aware = p0_land_gate && own.is_none() && reserves.land_finish_aware && self.rank_by_finish_all(snap);
        let estimated = |n: &NodeRecord| aware && self.finish_wall_s(snap, &of, self.family_lean(snap, &of, true), &n.host,
            job.max_cores.min(n.total_cores).max(1), FloorSpeed::of(&speeds, n).wall_speed()).is_some();
        snap.nodes.values().filter(|n| !Self::meets_floor(&speeds, n, floor) && job.pin_host.as_deref() != Some(n.host.as_str()) && !estimated(n))
            .map(|n| n.host.clone()).collect()
    }

    /// One placement with every exclusion in `exclude_hosts` binding.
    #[allow(clippy::too_many_arguments)]
    fn place_among(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Placement {
        let snapshot = store.snapshot();
        let nodes = &snapshot.nodes;
        let patience_ms = self.pin_patience_ms(snapshot);
        let drain = self.pin_drain(snapshot);
        let aged = drain.is_some() && strict && pin_host.is_some() && needs.pin_waited_ms >= patience_ms;
        let needs = if aged { PlacementNeeds { pin: PinSide::Aged, ..needs } } else { needs };
        let requirement_blocker = |node: &NodeRecord| {
            let req = needs.requires.iter().find(|r| requirements::evidence(node, r) != Evidence::Supported)?;
            let unread = if requirements::evidence(node, req) == Evidence::Unknown { format!(" (no reading of {} yet)", requirements::kind(req)) } else { String::new() };
            Some(QueueBlocker::bare(format!("node_requirement_unmet: {req}{unread}"), Some(node.host.clone()), min_cores))
        };
        // Carry the measured reason into the job note: a stalled pin may have plenty of room.
        let mut pin_fallback = None;
        if let Some(host) = pin_host {
            if exclude_hosts.iter().any(|h| h == host) {
                return Placement::blocked(QueueBlocker::bare("pinned_host_excluded", Some(host.to_owned()), min_cores));
            }
            let Some(node) = nodes.get(host) else {
                return Placement::blocked(QueueBlocker::bare("pinned_host_not_found", Some(host.to_owned()), min_cores));
            };
            let pinned = if let Some(req_exec) = needs.executor.filter(|s| !s.is_empty()) {
                if !Self::node_matches_executor(&self.config, node, Some(req_exec)) {
                    Err(QueueBlocker::bare(
                        format!("pinned_host_executor_mismatch: host '{}' does not belong to executor '{req_exec}'", node.host),
                        Some(host.to_owned()),
                        min_cores,
                    ))
                } else {
                    match requirement_blocker(node) {
                        Some(blocker) => Err(blocker),
                        None => self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, needs),
                    }
                }
            } else {
                match requirement_blocker(node) {
                    Some(blocker) => Err(blocker),
                    None => self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, needs),
                }
            };
            let pin_stall = match &pinned {
                Ok(_) if self.preferred_pin_respects_calm(snapshot) && !self.is_local_process_node(node) => {
                    let stall_bar = self.stall_bar(snapshot);
                    let gcfg = crate::gate_calm::effective_config(&self.config.gate_calm, &snapshot.settings);
                    let gate = priority == "p0" && needs.land_work;
                    let io_bar = if gate { gcfg.gate_io_pressure_max_pct } else { needs.light_bar(stall_bar).unwrap_or(stall_bar) };
                    let stalls = node_stalls(node, io_bar, stall_bar);
                    (!stalls.is_empty()).then(|| format!("{host} is stalled ({}, full avg60) past {}: a {} pin {} (placement.preferred_pin_respects_calm)",
                        stalls.join(" and "),
                        stall_words(io_bar, stall_bar, gate),
                        if strict { "strict" } else { "preferred" },
                        if strict { "waits for it to calm" } else { "ranks with the calm nodes instead" }))
                }
                _ => None,
            };
            match pinned {
                Ok(fit) if pin_stall.is_none() => return Placement::ungated(host.to_owned(), fit, &needs),
                Ok(_) if strict => return Placement::blocked(QueueBlocker::bare(pin_stall.unwrap_or_default(), Some(host.to_owned()), min_cores)),
                Ok(_) => pin_fallback = pin_stall,
                Err(mut blocker) if strict || needs.pin_waited_ms < patience_ms => {
                    if blocker.cores_short && blocker.available_cores < min_cores {
                        blocker.claims_short.push(Short { host: host.to_owned(), cores: (min_cores - blocker.available_cores).max(blocker.deficit), reclaim: blocker.reclaim, reclaim_uncovered_only: blocker.reclaim_uncovered_only, run_s: None });
                    }
                    return Placement::blocked(blocker);
                }
                Err(_) => pin_fallback = Some(format!("{host} had no room")),
            }
        }

        let mut refusals: Vec<QueueBlocker> = Vec::new();
        let mut stall_blocker: Option<QueueBlocker> = None;

        if nodes.is_empty()
            && self.allows_local_fallback(needs.executor)
            && pin_host.is_none()
            && !exclude_hosts.iter().any(|h| h == "local")
        {
            let local_node = self.synthetic_local_node();
            if let Some(blocker) = requirement_blocker(&local_node) { return Placement::blocked(blocker); }
            return match self.evaluate_node_with_needs(store, &local_node, actor, min_cores, max_cores, land_priority, priority, needs) {
                Ok(fit) => Placement::ungated(local_node.host, fit, &needs),
                Err(blocker) => Placement::blocked(blocker),
            };
        }

        let (now, stall_bar) = (now_ms(), self.stall_bar(store.snapshot()));
        let floor_speeds = self.floor_speeds(snapshot, now);
        let floor_speed = |n: &NodeRecord| FloorSpeed::of(&floor_speeds, n);
        // Every job with a known family ranks by its expected finish (JobEngine::expected_wall_s), learned from its kind's
        // walls, else its family's; with too few, its lean (placement.family.<family>.prefer) decides.
        let rank_all = self.rank_by_finish_all(snapshot);
        let finish = needs.finish.filter(|f| rank_all || f.follow);
        let lean = finish.map_or(FamilyLean::Any, |f| self.family_lean(snapshot, &f, rank_all));
        let learn = finish.filter(|_| rank_all);
        // Wave 2 D (crate::reserves): land work (a LAND, the keeper, a land-authority gate, a push proof; not mere p0
        // priority, whose own floor holds as any caller's does) holds one speed floor, the job's own --min-core-speed or
        // else placement.land.min_core_speed. A land gate (land work that declared its wall, below) holds it whatever its
        // finish estimate, hard at p0; other land work always holds a floor of its own, and holds the fallback only when it
        // has no finish estimate on any node it may use: with one, its wall decides (below). A soft floor relaxes after placement.land.floor_patience_s. Any other job keeps
        // its own floor, as own_floor_terms says.
        let land = needs.land_work || land_priority;
        let reserves = crate::reserves::Policy::read(&snapshot.settings, &self.config.extra);
        let own_floor = needs.min_core_speed_milli.filter(|&f| f > 0);
        let estimate = land && learn.is_some_and(|f| nodes.values()
            .filter(|n| !exclude_hosts.iter().any(|h| h == &n.host) && Self::node_auto_place(n) && !Self::too_small(n, min_cores))
            .any(|n| {
                self.finish_wall_s(snapshot, &f, lean, &n.host, max_cores.min(n.total_cores).max(1), floor_speed(n).wall_speed()).is_some()
            }));
        let declared_wall = needs.finish.is_some_and(|f| f.bound);
        let land_gate = land && declared_wall;
        let p0_land_gate_floor = land_gate && (land_priority || priority == "p0");
        let floor_milli = if land {
            own_floor.or((land_gate || !estimate).then_some(reserves.land_floor_milli)).filter(|&f| f > 0 && reserves.land_patience_s > 0)
        } else { own_floor };
        let gcfg = crate::gate_calm::effective_config(&self.config.gate_calm, &snapshot.settings);
        // Placement only. A qualification's arbitrary key must not grant land custody, preemption or I/O privileges.
        let exact_p0 = gcfg.exact_p0(priority, min_cores, max_cores);
        let (floor_hard, floor_patience_s, patience_key) = if land { (p0_land_gate_floor, reserves.land_patience_s, crate::reserves::LAND_PATIENCE_KEY) }
            else { self.own_floor_terms(priority, declared_wall || exact_p0, needs.floor_hard, &reserves) };
        let finish_aware = p0_land_gate_floor && own_floor.is_none() && reserves.land_finish_aware && learn.is_some();
        let hard_floor = Self::hard_floor_milli(land, p0_land_gate_floor, finish_aware, own_floor, floor_hard, &reserves, floor_patience_s);
        debug_assert_eq!(hard_floor, floor_milli.filter(|_| (floor_hard && !finish_aware) || floor_patience_s == 0), "hard_floor_milli drifted from place_among's floor terms");
        let skipped_by = |n: &NodeRecord| {
            if exclude_hosts.iter().any(|h| h == &n.host) { Some("excluded") }
            else if !Self::node_auto_place(n) { Some("auto_place") }
            else if !Self::node_matches_executor(&self.config, n, needs.executor) { Some("executor") }
            else { None }
        };
        let could_ever_take = |n: &NodeRecord| skipped_by(n).is_none()
            && hard_floor.is_none_or(|fl| Self::meets_floor(&floor_speeds, n, fl))
            && requirements::supports(n, needs.requires) && self.executor.handles_node(n) && !Self::too_small(n, min_cores)
            && !Self::light_never(n, &needs, max_cores, land_priority, priority);
        // placement.gate_max_runq_per_core (crate::gate_calm): a land gate (land work naming a speed floor of its own)
        // skips a node past the runq bound until its patience ends, then places as any job with a note.
        let p0_land_gate = priority == "p0" && needs.land_work;
        // placement.gate_io_pressure_max_pct (crate::gate_calm): a p0 land gate reads I/O stall against its own, higher
        // bar, and a kind that hardly writes its own (placement.write_light_io_max_pct); memory and every other job keep
        // placement.admit_io_pressure_max_pct.
        let io_bar = if p0_land_gate { gcfg.gate_io_pressure_max_pct } else { needs.light_bar(stall_bar).unwrap_or(stall_bar) };
        let bar_words = stall_words(io_bar, stall_bar, p0_land_gate);
        let io_settle_ms = self.live_setting(snapshot, "placement.io_settle_s").and_then(Value::as_u64).unwrap_or(DEFAULT_IO_SETTLE_S).saturating_mul(1000);
        let runq_set = if exact_p0 { gcfg.gate_max_runq_per_core } else { needs.kind.load_bar(gcfg.gate_max_runq_per_core, own_floor.is_some() || declared_wall) };
        let runq_lapsed = runq_set.filter(|_| needs.calm_waited_s >= gcfg.timing_patience_s);
        let runq = runq_set.filter(|_| runq_lapsed.is_none());
        let (mut short_of, mut hold_blocker, mut runq_read) = (Vec::<Short>::new(), None::<QueueBlocker>, BTreeMap::<String, f64>::new());
        let mut pin_drains: BTreeMap<String, PinHold> = BTreeMap::new();
        if let Some(drain) = drain.filter(|_| !(strict && pin_host.is_some())) {
            let tier = |land: bool, p: &str| (u8::from(!land), crate::priority_rank(p));
            let mine = tier(land_priority || needs.land_work, priority);
            let live = self.live_job_ids(snapshot);
            for j in live.iter(snapshot) {
                let Some(h) = j.pin_host.as_deref().filter(|_| self.pin_hard(snapshot, j.strict, &j.extra)) else { continue };
                if j.job_id == needs.exclude_key || j.state != JobState::Accepted || j.assigned_host.is_some() { continue; }
                let waited = now.saturating_sub(j.queued_ms);
                if j.queued_ms == 0 || waited < drain.patience_ms || drain.ended(waited) { continue; }
                if tier(j.land_priority || self.job_class(j) != "bulk", &j.priority) > mine { continue; }
                if !nodes.get(h).is_some_and(|n| self.pin_can_drain(store, n, j, now)) { continue; }
                let hold = pin_drains.entry(h.to_owned()).or_insert_with(|| PinHold { job: j.job_id.clone(), waited_s: waited / 1000, patience_s: drain.patience_ms / 1000, pins: 0, cores: 0, disk: 0, asks: Vec::new() });
                hold.pins += 1;
                hold.cores = hold.cores.saturating_add(j.min_cores.max(1));
                let takes_booking = snapshot.bookings.on(h).iter().any(|b| job_draws_booking(b, j));
                hold.asks.push(PinAsk { cores: j.min_cores.max(1), takes_land: self.job_takes_land_reserve(j), takes_booking, project: j.project.clone() });
                hold.disk = hold.disk.saturating_add(self.scratch_need_on(snapshot, j, h));
            }
        }
        let calm_hold = if priority == "p0" || needs.quiet || (strict && pin_host.is_some()) { None }
            else {
                let below_first = reserves.land_first && self.below_land_first(land_priority, priority, land);
                self.calm_hold(store, nodes, &gcfg, reserves.land_floor_milli, stall_bar, land, below_first, needs.exclude_key, now)
            };
        let soft_floor = floor_milli.filter(|_| !floor_hard && floor_patience_s > 0);
        let relax_now = soft_floor.filter(|_| needs.waited_s < floor_patience_s).and_then(|fl| {
            (!nodes.values().any(|n| could_ever_take(n) && floor_speed(n).milli >= fl)).then(|| FLOOR_UNMET.to_owned())
        });
        let floor_relaxed = soft_floor.is_some() && (needs.waited_s >= floor_patience_s || relax_now.is_some());
        let relaxed_floor = floor_milli.filter(|_| floor_relaxed);
        let active_floor = (!floor_relaxed).then_some(floor_milli).flatten();
        let floor_holds = active_floor.is_some() && !floor_hard && floor_patience_s > 0;
        // When a soft floor gives way, to the minute (up), so a waiting job's words stay the same from pass to pass.
        let gives_way = if floor_holds {
            let at = (now / 1000 + floor_patience_s.saturating_sub(needs.waited_s).min(86_400)).div_ceil(60) * 60;
            format!(", which holds until {}Z ({patience_key} {floor_patience_s})", &fleetd_infra::time::epoch_ts(at as i64)[11..16])
        } else { String::new() };
        let wall_at = |n: &NodeRecord, f: &FinishOf<'_>| {
            self.finish_wall_s(snapshot, f, lean, &n.host, max_cores.min(n.total_cores).max(1), floor_speed(n).wall_speed()).map(|(s, _)| s)
        };
        let fastest = relaxed_floor.filter(|_| land && relax_now.is_none()).zip(learn).and_then(|(fl, f)| nodes.values()
            .filter(|n| could_ever_take(n) && floor_speed(n).milli >= fl && !Self::too_small(n, min_cores)
                && self.node_unusable(store, n, (actor, needs.booking), needs.drain_canary, land, min_cores, now).is_none())
            .filter_map(|n| wall_at(n, &f).map(|wall| (wall, n.host.as_str(), fl, f)))
            .min_by(|a, b| a.0.total_cmp(&b.0)));
        let waits_out = |n: &NodeRecord| fastest.as_ref().filter(|(_, _, fl, _)| floor_speed(n).milli < *fl).and_then(|(there, host, fl, f)| {
            let loss = (wall_at(n, f)? - there).max(0.0).ceil() as u64;
            (needs.waited_s < loss.min(gcfg.timing_patience_s)).then(|| format!(
                "{} would finish it {loss} s later than {host}: the floor {} holds until it has waited that long, at most placement.timing_patience_s {}; waited {} s",
                n.host, f64::from(*fl) / 1000.0, gcfg.timing_patience_s, needs.waited_s))
        });
        // A calm peer is worth waiting for only if it could take the job: not one with fewer threads than its least, nor a
        // light node whose profile refuses it, that lends nothing, or whose user has every thread back.
        let calm_for_it = |n: &NodeRecord| !Self::too_small(n, min_cores) && crate::light_node::profile(n).is_none_or(|p| reserves.lend
            && !Self::light_never(n, &needs, max_cores, land_priority, priority)
            && crate::light_node::owner_wakes(&p, n, now, self.config.reading_max_age_ms).is_none());
        let allowed_node = |n: &NodeRecord| skipped_by(n).is_none() && active_floor.is_none_or(|fl| floor_speed(n).milli >= fl);
        let calm_hosts: Vec<String> = nodes.values()
            .filter(|n| allowed_node(n) && calm_for_it(n) && self.node_unusable(store, n, (actor, needs.booking), needs.drain_canary, land, min_cores, now).is_none()
                && requirements::supports(n, needs.requires)
                && (n.io_pressure_full_pct.is_some() || n.memory_pressure_full_pct.is_some()) && node_stalls(n, io_bar, stall_bar).is_empty())
            .map(|n| n.host.clone()).collect();

        struct Candidate { host: String, fit: NodeFit, rate: f64, work: f64, static_work: f64, load_milli: u64, spill_lpc: f64, lpc_hundredths: f64, can_sleep: bool, meets_floor: bool, finish_s: Option<f64>, by_class: Option<usize> }
        // Nodes full now whose expected release the job may hold for (finish_hold): host, free, grant cap, speed.
        let mut full: Vec<(String, u32, u32, f64)> = Vec::new();
        let mut eligible: Vec<Candidate> = Vec::new();
        let mut unmet = None;
        // Every node a requirement refused, for the pass-over table; the reason still leads with the first (`unmet`).
        let mut unmet_all: Vec<QueueBlocker> = Vec::new();
        // A first-pass land start has no waited_on. Keep one short cause per skipped host
        // for its note, never a synthetic blocker: pass-overs also drive booking yields.
        let mut filtered = Vec::new();
        // Whether a node can take the job soon: none down, unreachable, quarantined, booked whole by another or under a live
        // hold (a wall's wait target below, and a finish-aware floor's node at the floor).
        let takes_soon = |n: &NodeRecord| -> bool {
            let held = crate::node_drain::holds_on(snapshot, &n.host, now)
                .any(|h| crate::node_drain::fences(h, needs.drain_canary, land, now) || reserves.is_game_hold(h));
            !held && self.node_unusable(store, n, (actor, needs.booking), needs.drain_canary, land, min_cores, now).is_none()
        };
        // A finish-aware floor (placement.land.floor_finish_aware, finish_aware above) reads the nodes at the floor first, so
        // a node under it is judged only once every node at the floor has said whether it can start the gate now: one that
        // can keeps the floor (no candidate under it), else the node under it takes the gate when its learned walls finish it
        // sooner than the soonest node at the floor would (its expected wait, then its run). The wait is the queue's own
        // estimate (release_wait_s, after the cores promised to holders before it), else placement.land.floor_wait_estimate_s
        // or the gate's own wait so far, whichever is longer.
        let aware = learn.filter(|_| finish_aware).zip(active_floor);
        let order: Vec<&NodeRecord> = match aware {
            Some((_, fl)) => {
                let (at, under): (Vec<&NodeRecord>, Vec<&NodeRecord>) = nodes.values().partition(|n| Self::meets_floor(&floor_speeds, n, fl));
                at.into_iter().chain(under).collect()
            }
            None => nodes.values().collect(),
        };
        // The soonest node at the floor (host, expected wait, run there, whether the queue estimated the wait), and how many
        // nodes at the floor could take the gate soon at all; once, at the first node under the floor.
        type FloorEta = (Option<(String, f64, f64, bool)>, usize);
        let mut floor_eta: Option<FloorEta> = None;
        let mut by_finish_words: BTreeMap<String, String> = BTreeMap::new();
        for node in order {
            if let Some(rule) = skipped_by(node) {
                if land { filtered.push(format!("{}: {rule}", node.host)); }
                continue;
            }
            if let Some(blocker) = requirement_blocker(node) { unmet_all.push(blocker.clone()); unmet.get_or_insert(blocker); continue; }
            if let Some(fl) = active_floor {
                if !Self::meets_floor(&floor_speeds, node, fl) {
                    let spd = floor_speed(node);
                    let measured = spd.factor.map_or(String::new(), |f| format!(" (declared {} x measured {f:.2}, {FLOOR_READS_MEASURED})", f64::from(spd.catalog.unwrap_or(1000)) / 1000.0));
                    let under = format!("{} core speed {} is under the floor {}{measured}{gives_way}", node.host, f64::from(spd.milli) / 1000.0, fl as f64 / 1000.0);
                    // A finish-aware floor: no node at the floor can start the gate now (no eligible one meets it; a node
                    // under it judged before this one may be), so this node takes it when it finishes the gate sooner than
                    // the soonest node at the floor would, and the ranking below picks among those by finish.
                    let judged = aware.filter(|_| !eligible.iter().any(|c| c.meets_floor)).and_then(|(f, _)| {
                        let mine = wall_at(node, &f)?;
                        let (eta, usable) = floor_eta.get_or_insert_with(|| {
                            let urgency = self.dispatch_urgency(land_priority, priority);
                            let at_floor: Vec<&NodeRecord> = nodes.values().filter(|n| Self::meets_floor(&floor_speeds, n, fl) && could_ever_take(n) && takes_soon(n)).collect();
                            let best = at_floor.iter().filter_map(|n| {
                                let run = wall_at(n, &f)?;
                                let promised = self.promised_on(snapshot, &n.host, needs.exclude_key, urgency, now);
                                let need = min_cores.saturating_add(promised);
                                // A run-queue veto precedes the claim check, so these hosts never enter `full`.
                                // Forecast only: enough jobs must end both to clear the busy bar and to fit the gate.
                                // Do not give a busy host credit for free cores or make it admissible now.
                                let release = full.iter().find(|(h, ..)| *h == n.host).map(|(_, free, _, speed)| (*free, need, *speed))
                                    .or_else(|| {
                                        let excess: f64 = *runq_read.get(&n.host)? - runq?;
                                        let calm = (excess * f64::from(n.total_cores)).ceil() as u32;
                                        (excess > 0.0).then(|| (0, need.max(calm), floor_speed(n).wall_speed()))
                                    });
                                let queued = release.and_then(|(free, required, speed)| {
                                    self.release_wait_s(snapshot, &n.host, free, required, speed, needs.exclude_key, now as f64 / 1000.0)
                                }).map(|(w, _)| w);
                                let wait = queued.unwrap_or_else(|| reserves.land_floor_wait_s.max(needs.waited_s) as f64);
                                Some((n.host.clone(), wait, run, queued.is_some()))
                            }).min_by(|a, b| (a.1 + a.2).total_cmp(&(b.1 + b.2)));
                            (best, at_floor.len())
                        }).clone();
                        // No node at the floor can take it soon at all (each down, held, drained or too small): the floor
                        // would hold it for nothing, so this node takes it at its finish.
                        let eta = eta.or_else(|| (usable == 0).then(|| ("no node at the floor that can take it soon".to_owned(), f64::INFINITY, 0.0, false)))?;
                        Some((mine, eta))
                    });
                    match judged {
                        Some((mine, (host, wait, _, _))) if wait.is_infinite() => {
                            by_finish_words.insert(node.host.clone(), format!(
                                "floor {} gave way by finish ({}): {} finishes it in {} s, and there is {host}",
                                fl as f64 / 1000.0, crate::reserves::LAND_FINISH_AWARE_KEY, node.host, mine.ceil()));
                        }
                        Some((mine, (host, wait, run, queued))) => {
                            let wait_words = if queued { "its running jobs' expected ends".to_owned() } else {
                                format!("no estimate of its release: {} {}, or the {} s waited", crate::reserves::LAND_FLOOR_WAIT_KEY, reserves.land_floor_wait_s, needs.waited_s)
                            };
                            let at_floor = format!("{host} at the floor in {} s ({} s wait, {wait_words}, + {} s run)", (wait + run).ceil(), wait.ceil(), run.ceil());
                            if mine < wait + run {
                                by_finish_words.insert(node.host.clone(), format!(
                                    "floor {} gave way by finish ({}): {} finishes it in {} s, sooner than {at_floor}",
                                    fl as f64 / 1000.0, crate::reserves::LAND_FINISH_AWARE_KEY, node.host, mine.ceil()));
                            } else {
                                refusals.push(QueueBlocker::bare(format!("{under}, and finishes it in {} s, no sooner than {at_floor}: the floor holds ({})",
                                    mine.ceil(), crate::reserves::LAND_FINISH_AWARE_KEY), Some(node.host.clone()), min_cores));
                                continue;
                            }
                        }
                        None => {
                            refusals.push(QueueBlocker::bare(under, Some(node.host.clone()), min_cores));
                            continue;
                        }
                    }
                }
            }
            if let Some(why) = waits_out(node) { refusals.push(QueueBlocker::bare(why, Some(node.host.clone()), min_cores)); continue; }
            let needs = pin_drains.get(&node.host).map_or(needs, |h| PlacementNeeds { pin: PinSide::Beside(h), ..needs });
            if let Some(keep) = calm_hold.as_ref().filter(|k| k.host == node.host) {
                refusals.push(QueueBlocker::bare(keep.words.clone(), Some(node.host.clone()), min_cores));
                continue;
            }
            if runq.or(runq_lapsed).is_some() {
                if let Some(b) = self.node_unusable(store, node, (actor, needs.booking), needs.drain_canary, land, min_cores, now) {
                    refusals.push(b);
                    continue;
                }
            }
            // Its kind's count at once on one hot store (job.kinds per_disk_max): a second one would wait on the same disk.
            if let Some((most, row)) = needs.kind.per_disk_max {
                let live = self.live_job_ids(snapshot);
                let here = live.iter(snapshot).filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str()) && j.job_id != needs.exclude_key && ScratchVolume::of(j) == ScratchVolume::Hot
                    && self.kind_needs(snapshot, j).per_disk_max.is_some_and(|(_, r)| r == row)).count();
                if here >= most as usize {
                    refusals.push(QueueBlocker::bare(format!("{} runs {here} of its kind already, and job.kinds gives a hot store at most {most} at once (per_disk_max)", node.host), Some(node.host.clone()), min_cores));
                    continue;
                }
            }
            if let (Some(bound), Some(raw)) = (runq.or(runq_lapsed), Self::busy_per_thread(&self.config, node, now).filter(|_| !Self::too_small(node, min_cores))) {
                let per_thread = self.gate_runq_net(snapshot, node, raw, needs.land_work);
                runq_read.insert(node.host.clone(), per_thread);
                if runq.is_some() && per_thread > bound {
                    let words = if !exact_p0 && needs.kind.load_bar_from_kind(gcfg.gate_max_runq_per_core, own_floor.is_some() || declared_wall) {
                        format!("{} runs {per_thread:.2} busy cores per thread, past {bound}, its kind's bar (job.kinds load_max)", node.host)
                    } else {
                        crate::gate_calm::runq_refusal(&node.host, per_thread, bound)
                    };
                    refusals.push(QueueBlocker::bare(words, Some(node.host.clone()), min_cores));
                    continue;
                }
            }
            let stalls = if self.is_local_process_node(node) { Vec::new() } else { node_stalls(node, io_bar, stall_bar) };
            if floor_holds && calm_hosts.is_empty() && !stalls.is_empty() {
                let scope_words = match node.stall_source.as_deref() { Some("fab") => "in fab's own slices", Some("host") => "node-wide, past placement.host_io_pressure_max_pct", _ => "node-wide" };
                let fl = active_floor.unwrap_or(0) as f64 / 1000.0;
                let b = QueueBlocker::bare(format!("{} is stalled ({}, full avg60 {}) past {} while the floor {} holds slower nodes out: it waits for a node to calm, at most {patience_key}", node.host, stalls.join(" and "), scope_words, bar_words, fl), Some(node.host.clone()), min_cores);
                stall_blocker.get_or_insert(b.clone());
                refusals.push(b);
                continue;
            }
            if !calm_hosts.is_empty() && !stalls.is_empty() {
                let scope_words = match node.stall_source.as_deref() { Some("fab") => "in fab's own slices", Some("host") => "node-wide, past placement.host_io_pressure_max_pct", _ => "node-wide" };
                let b = QueueBlocker::bare(format!("{} is stalled ({}, full avg60 {}) past {} while {} reads calm: work started there waits on the stall", node.host, stalls.join(" and "), scope_words, bar_words, calm_hosts.join(", ")), Some(node.host.clone()), min_cores);
                stall_blocker.get_or_insert(b.clone());
                refusals.push(b);
                continue;
            }
            if io_settle_ms > 0 && stalls.is_empty() && !self.is_local_process_node(node) {
                if let Some(io) = node.io_pressure_full_pct.filter(|p| p.is_finite() && *p > io_bar / 2.0) {
                    let others: Vec<&str> = calm_hosts.iter().map(String::as_str).filter(|h| *h != node.host).collect();
                    let started = self.newest_start_ms(snapshot, &node.host, needs.exclude_key, now);
                    if let Some(at) = started.filter(|at| !others.is_empty() && now.saturating_sub(*at) < io_settle_ms) {
                        let b = QueueBlocker::bare(format!(
                            "{} reads I/O {} (past half of {bar_words}) and started a job {} s ago: one start per placement.io_settle_s {} s lets its reading show that start while {} reads calm",
                            node.host, format_stall_pct(io), now.saturating_sub(at) / 1000, io_settle_ms / 1000, others.join(", "),
                        ), Some(node.host.clone()), min_cores);
                        stall_blocker.get_or_insert(b.clone());
                        refusals.push(b);
                        continue;
                    }
                }
            }
            match self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, needs) {
                Ok(fit) => {
                    let cores = fit.cores;
                    let fresh = Self::reading_age(&self.config, node, now).is_ok();
                    let declared_milli = node.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000);
                    let from_wall = self
                        .measured_speed_now(store.snapshot(), &node.host, now)
                        .map(|m| (f64::from(declared_milli) * m.factor).round().clamp(1.0, f64::from(u32::MAX)) as u32);
                    let measured = from_wall.or(node.measured_speed_milli.filter(|_| fresh));
                    let effective_milli = measured.or(node.catalog_speed_milli).unwrap_or(1000).max(1);
                    let io_pace = (1.0 - node.io_pressure_full_pct.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0).max(0.01);
                    let mem_pace = (1.0 - node.memory_pressure_full_pct.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0).max(0.01);
                    let pace = io_pace * mem_pace;
                    let work = f64::from(cores) * (f64::from(effective_milli) / 1000.0) * pace;
                    let static_work = node.catalog_speed_milli.filter(|&c| c > 0)
                        .map_or(0.0, |c| f64::from(cores) * (f64::from(c) / 1000.0) * pace);
                    let load_milli = node.measured_load_1m.filter(|_| fresh)
                        .map_or(u64::MAX, |l| (l.max(0.0) * 1000.0) as u64);
                    let (used, _) = self.used_cores_on_host_live(store.snapshot(), &node.host);
                    let eff_load = f64::from(used).max(node.measured_load_1m.filter(|_| fresh).unwrap_or(0.0).max(0.0));
                    let lpc_hundredths = eff_load * 100.0 / f64::from(node.total_cores.max(1));
                    let speed_arg = f64::from(effective_milli) / 1000.0 * pace;
                    let (finish_s, by_class) = match learn.and_then(|f| self.finish_wall_s(snapshot, &f, lean, &node.host, cores, speed_arg)) {
                        Some((s, c)) => (Some(s), c),
                        None => (None, None),
                    };
                    eligible.push(Candidate {
                        host: node.host.clone(), fit, rate: f64::from(effective_milli) * pace, work, static_work, load_milli,
                        spill_lpc: Self::node_spill_lpc(node), lpc_hundredths,
                        can_sleep: crate::node_power::can_autosleep(node, &self.config.node_lifecycle),
                        meets_floor: relaxed_floor.or(aware.map(|(_, fl)| fl)).is_none_or(|fl| floor_speed(node).milli >= fl), finish_s, by_class,
                    });
                }
                Err(blocker) => {
                    if blocker.cores_short && blocker.available_cores < min_cores && !Self::too_small(node, min_cores) {
                        let free = blocker.available_cores;
                        let speed = self.node_speed_now(store.snapshot(), node, now);
                        let mut run_s = None;
                        if blocker.finish_capacity >= min_cores {
                            full.push((node.host.clone(), free, blocker.finish_capacity, speed));
                            run_s = learn.and_then(|f| self.finish_wall_s(snapshot, &f, lean, &node.host, blocker.finish_capacity, speed)).map(|w| w.0.ceil() as u64);
                        }
                        short_of.push(Short { host: node.host.clone(), cores: (min_cores - free).max(blocker.deficit), reclaim: blocker.reclaim, reclaim_uncovered_only: blocker.reclaim_uncovered_only, run_s });
                    }
                    if blocker.reason.contains(KEPT_FOR_PIN) { hold_blocker.get_or_insert_with(|| blocker.clone()); }
                    refusals.push(blocker);
                }
            }
        }

        let grant_debt = || refusals.iter().flat_map(|b| b.grant_debt.iter().cloned()).collect();
        let ever_wall_hosts = |f: &FinishOf<'_>| -> Vec<(f64, &str)> {
            nodes.values().filter(|n| could_ever_take(n) && (f.retry || takes_soon(n))).filter_map(|n| {
                let cap = max_cores.min(n.total_cores);
                let speed = self.node_speed_now(snapshot, n, now);
                self.finish_wall_s(snapshot, f, lean, &n.host, cap, speed).map(|(s, _)| (s, n.host.as_str()))
            }).collect()
        };

        if eligible.is_empty() {
            if let Some((f, wall)) = learn.filter(|f| f.bound && f.retry).and_then(|f| f.wall_s.filter(|&w| w > 0).map(|w| (f, w as f64))) {
                let ever_all = ever_wall_hosts(&f);
                let fastest = ever_all.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((soonest, host)) = fastest.filter(|(s, _)| *s > wall) {
                    return Placement::blocked(QueueBlocker::bare(format!(
                        "{NO_VERDICT}: a retry with {wall} s left of its declared wall; its expected finish on {host} at full capacity is {} s, and no node it may use could finish it in time",
                        soonest.ceil()),
                        None, min_cores));
                }
            }
            let mut blocker = stall_blocker.or(hold_blocker).or(refusals.last().cloned()).or(unmet)
                .unwrap_or_else(|| QueueBlocker::bare("no_eligible_nodes", pin_host.map(str::to_owned), min_cores));
            let mut pass_overs: Vec<(Option<String>, String, u32)> = refusals.iter().chain(&unmet_all).map(QueueBlocker::pass_over).collect();
            let lead = blocker.pass_over();
            if !pass_overs.iter().any(|p| p.0 == lead.0 && p.1 == lead.1) { pass_overs.insert(0, lead); }
            blocker.pass_overs = pass_overs;
            blocker.reason = every_node_reason(&blocker.reason, &refusals);
            blocker.grant_debt = grant_debt();
            blocker.claims_short = short_of;
            blocker.other_refusals = refusals;
            return Placement::blocked(blocker);
        }

        let mut keep = |c: &Candidate, rule: &str, stays: bool| {
            if land && !stays { filtered.push(format!("{}: {rule}", c.host)); }
            stays
        };
        let mut ranked: Vec<&Candidate> = if eligible.iter().any(|c| c.meets_floor) {
            eligible.iter().filter(|c| keep(c, "floor", c.meets_floor)).collect()
        } else {
            eligible.iter().collect()
        };
        let open: Vec<&Candidate> = ranked.iter().copied().filter(|c| {
            c.spill_lpc <= 0.0 || !ranked.iter().any(|p| p.spill_lpc < c.spill_lpc && p.lpc_hundredths < c.spill_lpc)
        }).collect();
        // The fit tier (crate::light_node::FitTier, placement.fit_tier.*): a small job that a light node finishes within its
        // wall goes there while bigger work waits, so the build nodes stay free for it; with none waiting it ranks by finish.
        let tier = crate::light_node::FitTier::read(&snapshot.settings, &self.config.extra);
        let mut fit_note = None;
        if tier.small(max_cores, crate::light_node::known_need(needs.mem_need, needs.mem_family)) && learn.is_some() {
            let light: Vec<(&str, Option<f64>)> = ranked.iter()
                .filter(|c| nodes.get(&c.host).and_then(crate::light_node::profile).is_some())
                .map(|c| (c.host.as_str(), c.finish_s)).collect();
            if !light.is_empty() {
                let live = self.live_job_ids(snapshot);
                let bigger = live.iter(snapshot).filter(|j| j.state == JobState::Accepted && j.assigned_host.is_none() && j.job_id != needs.exclude_key
                    && !tier.small(j.max_cores, crate::light_node::known_need(j.extra.get("memory_need_bytes").and_then(Value::as_u64).unwrap_or(0), Self::memory_prior_of(&j.extra)))).count();
                if let Some((host, s)) = tier.choose(true, bigger, learn.and_then(|f| f.wall_s), &light) {
                    fit_note = Some(format!(
                        "fit tier: a small job (ask {max_cores} cores, placement.fit_tier.small_cores_max {}) went to light node {host}, which finishes it in {} s within placement.fit_tier.small_wall_s_max {}, so the build nodes stay free for the {bigger} bigger job(s) waiting",
                        tier.small_cores_max, s.ceil(), tier.small_wall_s_max));
                    let pick = host.to_owned();
                    ranked.retain(|c| keep(c, "fit", c.host == pick));
                }
            }
        }
        let open: Vec<&Candidate> = if fit_note.is_some() { ranked.clone() } else { open };
        // Only count spill when its subset is actually used (fit supersedes it).
        if land && !open.is_empty() && open.len() < ranked.len() {
            let retained: BTreeSet<_> = open.iter().map(|c| &c.host).collect();
            for c in &ranked { keep(c, "spill", retained.contains(&c.host)); }
        }
        let mut pool: Vec<&Candidate> = if open.is_empty() { ranked } else { open };

        // Preserve the gate and spill tiers. For heavy writers prefer the most unreserved
        // bandwidth in the eligible tier, then rank those nodes by the usual CPU/PSI rule.
        if let Some(most) = pool.iter().map(|c| c.fit.write_headroom).max().filter(|&v| v > 0) {
            pool.retain(|c| keep(c, "write_headroom", c.fit.write_headroom == most));
        }
        let margin = snapshot.settings.get("placement.rank_tie_margin")
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && (0.0..1.0).contains(f))
            .unwrap_or(self.config.rank_tie_margin);
        if let Some(wall) = learn.and_then(|f| f.wall_s).filter(|&w| w > 0).map(|w| w as f64) {
            let meets = |c: &&Candidate| c.finish_s.is_none_or(|s| s <= wall);
            if pool.iter().any(meets) {
                pool.retain(|c| keep(c, "wall", meets(c)));
            } else if let Some(f) = learn {
                let soonest = pool.iter().filter_map(|c| c.finish_s.map(|s| (s, c.host.as_str()))).min_by(|a, b| a.0.total_cmp(&b.0));
                let wall_hosts: Vec<(f64, &str)> = full.iter()
                    .filter(|(h, ..)| f.retry || nodes.get(h).is_some_and(takes_soon))
                    .filter_map(|(h, _, cap, speed)| self.finish_wall_s(snapshot, &f, lean, h, *cap, *speed).map(|(s, _)| (s, h.as_str())))
                    .filter(|(s, _)| *s <= wall)
                    .collect();
                let could = wall_hosts.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
                if let (Some((here, pick)), Some((there, host))) = (soonest, could) {
                    let mut blocker = QueueBlocker::bare(format!(
                        "finish_over_wall: expected finish on {pick} in {} s passes the job's {wall} s wall; {host}, full now, finishes it in {} s: waiting for it rather than a cut",
                        here.ceil(), there.ceil()), Some(host.to_owned()), min_cores);
                    blocker.grant_debt = grant_debt();
                    blocker.claims_short = short_of.into_iter().filter(|s| wall_hosts.iter().any(|(_, wh)| *wh == s.host.as_str())).collect();
                    return Placement::blocked(blocker);
                }
                // Wave 2 D: land work never starts where it would be cut while any node it may use could finish it within the wall
                // at that node's whole capacity; it waits for one. Only a wall no node could ever meet lets it start on the
                // soonest. Wave 2 E: so does a job whose caller declared its wall, so a caller states the time it has rather than
                // a speed floor; and a retry of one that no node could finish in the wall it has left gets no attempt at all (case
                // 12: a gate retried from a cold compile with 10 min left of its driver's 2400 s, then cancelled): NO_VERDICT at
                // once.
                if land || f.bound {
                    let ever_hosts: Vec<(f64, &str)> = ever_wall_hosts(&f).into_iter().filter(|(s, _)| *s <= wall).collect();
                    let ever = ever_hosts.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
                    if let (Some((here, pick)), Some((there, host))) = (soonest, ever) {
                        let kind_words = if land { "this land job's" } else { "the job's declared" };
                        let mut blocker = QueueBlocker::bare(format!(
                            "finish_over_wall: expected finish on {pick} in {} s passes {kind_words} {wall} s wall; {host} finishes it in {} s once it has room: waiting for it rather than a cut",
                            here.ceil(), there.ceil()), Some(host.to_owned()), min_cores);
                        blocker.grant_debt = grant_debt();
                        blocker.claims_short = short_of.into_iter().filter(|s| ever_hosts.iter().any(|(_, eh)| *eh == s.host.as_str())).collect();
                        return Placement::blocked(blocker);
                    }
                    if let (true, true, None, Some((here, pick))) = (f.bound, f.retry, ever, soonest) {
                        return Placement::blocked(QueueBlocker::bare(format!(
                            "{NO_VERDICT}: a retry with {wall} s left of its declared wall; its expected finish on {pick} is {} s, and no node it may use could finish it in time", here.ceil()),
                            None, min_cores));
                    }
                }
            }
        }
        let by_finish = learn.is_some() && pool.iter().all(|c| c.finish_s.is_some());
        // Keep the two earliest estimates from the actual ranking pool, not `eligible`: floor, spill,
        // write headroom and wall filters can already have ruled out a nominally faster node.
        let mut earliest = None;
        let mut next = None;
        if by_finish {
            let soonest_except = |skip: Option<&str>| pool.iter().copied()
                .filter(|c| Some(c.host.as_str()) != skip).filter_map(|c| Some((c.finish_s?, c)))
                .min_by(|a, b| a.0.total_cmp(&b.0));
            earliest = soonest_except(None);
            let (soonest, first) = earliest.expect("non-empty pool with learned walls");
            next = soonest_except(Some(&first.host));
            // Urgent gates can pack equal finishes, but work rank must not buy a later finish.
            let urgent = land_priority || exact_p0 || (priority == "p0" && needs.kind.cores == Cores::Gate);
            let cutoff = if urgent { soonest } else { soonest * (1.0 + margin.max(0.0)) + 1e-9 };
            pool.retain(|c| c.finish_s.is_some_and(|s| s <= cutoff));
        } else if lean == FamilyLean::Fast {
            let fastest = pool.iter().map(|c| c.rate).fold(0.0, f64::max);
            let cutoff = fastest * (1.0 - margin.max(0.0));
            pool.retain(|c| keep(c, "fast", c.rate >= cutoff));
        }
        let best = *pool.iter().max_by(|a, b| {
            a.work.total_cmp(&b.work)
                .then_with(|| b.load_milli.cmp(&a.load_milli))
                .then_with(|| b.host.cmp(&a.host))
        }).expect("non-empty pool");

        let (pick, note) = if margin > 0.0 && best.work > 0.0 {
            let floor = best.work * (1.0 - margin);
            let pack = self.pack_first(snapshot);
            let choose = |sleepable_last: bool| *pool.iter().filter(|c| c.work >= floor).max_by(|a, b| {
                let packed = if pack {
                    b.spill_lpc.total_cmp(&a.spill_lpc)
                        .then_with(|| if sleepable_last { b.can_sleep.cmp(&a.can_sleep) } else { std::cmp::Ordering::Equal })
                        .then_with(|| a.lpc_hundredths.total_cmp(&b.lpc_hundredths))
                } else { std::cmp::Ordering::Equal };
                packed.then_with(|| a.static_work.total_cmp(&b.static_work))
                    .then_with(|| b.spill_lpc.total_cmp(&a.spill_lpc))
                    .then_with(|| a.work.total_cmp(&b.work))
                    .then_with(|| b.load_milli.cmp(&a.load_milli))
                    .then_with(|| b.host.cmp(&a.host))
            }).unwrap_or(&best);
            let busier = choose(false);
            let pick = if self.pack_sleepable_last(snapshot) { choose(true) } else { busier };
            let packed = pack && (pick.spill_lpc < best.spill_lpc || (pick.spill_lpc == best.spill_lpc && pick.lpc_hundredths > best.lpc_hundredths));
            let note = if pick.host != busier.host {
                Some(format!(
                    "near-tie: {}'s work {:.3} and {}'s {:.3} are within placement.rank_tie_margin {} of {}'s {:.3}; placement.pack_sleepable_last keeps {} free to sleep (class {}, {:.0}% used; {} {:.0}% used)",
                    pick.host, pick.work, busier.host, busier.work, margin, best.host, best.work, busier.host, busier.spill_lpc, busier.lpc_hundredths, pick.host, pick.lpc_hundredths
                ))
            } else if pick.host == best.host {
                None
            } else if packed {
                Some(format!(
                    "near-tie: {}'s work {:.3} is within placement.rank_tie_margin {} of {}'s {:.3}; placement.pack_first fills {} (class {}, {:.0}% used) before {} (class {}, {:.0}% used)",
                    pick.host, pick.work, margin, best.host, best.work, pick.host, pick.spill_lpc, pick.lpc_hundredths, best.host, best.spill_lpc, best.lpc_hundredths
                ))
            } else {
                Some(format!(
                    "near-tie: {}'s work {:.3} is within placement.rank_tie_margin {} of {}'s {:.3}; at the declared core speeds {} does {:.3} to {:.3}",
                    pick.host, pick.work, margin, best.host, best.work, pick.host, pick.static_work, best.static_work
                ))
            };
            (pick, note)
        } else {
            (best, None)
        };
        let lapse = runq_lapsed.zip(runq_read.get(&pick.host).copied()).filter(|(bound, read)| read > bound).map(|(bound, read)| format!(
            "{} at {read:.2} busy cores per thread, past placement.gate_max_runq_per_core {bound}: a calm node not required after {}s (placement.timing_patience_s)",
            pick.host, needs.waited_s
        ));
        let under_floor = relaxed_floor.filter(|_| !pick.meets_floor).map(|fl| {
            let declared = nodes.get(&pick.host).map(&floor_speed).filter(|s| s.factor.is_some() || s.catalog.is_some()).map_or_else(|| "an undeclared speed".to_owned(), |s| s.words());
            let how = relax_now.clone().unwrap_or_else(|| format!("relaxed after {}s ({patience_key} {floor_patience_s})", needs.waited_s));
            format!("floor {} {how}: {} at {declared}", f64::from(fl) / 1000.0, pick.host)
        });
        let under_floor = under_floor.or_else(|| by_finish_words.get(&pick.host).cloned());
        let finish_note = pick.finish_s.filter(|_| by_finish).map(|s| {
            let runner = earliest.filter(|(_, c)| c.host != pick.host).or(next).map_or_else(|| "none".to_owned(), |(t, c)| {
                let mut text = format!("{} in {} s", c.host, t.ceil());
                if t < s {
                    text.push_str(&format!("; finish tie within placement.rank_tie_margin {margin}: work rank chose {} (work {:.3} vs {:.3}, declared {:.3} vs {:.3})",
                        pick.host, pick.work, c.work, pick.static_work, c.static_work));
                }
                text
            });
            let class_words = pick.by_class.and_then(|_| nodes.get(&pick.host)).map_or(String::new(),
                |n| format!("node class {}, ", self.node_class(snapshot, n).words()));
            let pool_words = pick.by_class.map_or_else(
                || learn.map_or_else(|| "?".to_owned(), |f| self.finish_pool_note(snapshot, &f)),
                |n| format!("its kind ({n} runs)"),
            );
            format!("expected finish on {} in {} s ({class_words}learned walls of {pool_words}, lean {lean:?}); runner-up {runner}", pick.host, s.ceil())
        });
        // A node full now may hold the job for its release (finish_hold).
        if let Some((why, hold)) = learn.zip(pick.finish_s).filter(|_| fit_note.is_none()).and_then(|(f, here)| self.finish_hold(snapshot, &f, lean, &full, &pick.host, here, min_cores, needs, pin_host, self.dispatch_urgency(land_priority, priority), now)) {
            let mut blocker = QueueBlocker::bare(why, Some(pick.host.clone()), min_cores);
            blocker.grant_debt = grant_debt();
            blocker.claims_short = short_of.into_iter().filter(|s| s.host == hold.host).collect();
            blocker.finish_hold = Some(hold);
            return Placement::blocked(blocker);
        }
        let pin_note = pin_host.zip(pin_fallback).filter(|(pin, _)| *pin != pick.host).map(|(pin, why)| {
            format!("ran on {}, not {pin} as asked, because {why} (waited {} s, node.pin_patience_s {}); {}",
                pick.host, needs.pin_waited_ms / 1000, patience_ms / 1000, hold_it_there(pin))
        });
        // Every node refused here that its own expected finish puts before the pick, and the rule that refused it: a job that
        // starts at once keeps no waited_on, so without this its record shows a slower node and never why.
        let sooner: Vec<String> = learn.zip(pick.finish_s).map_or_else(Vec::new, |(f, here)| refusals.iter().filter_map(|b| {
            let (host, rule, short) = b.pass_over();
            let node = nodes.get(&host?)?;
            let (there, _) = self.finish_wall_s(snapshot, &f, lean, &node.host, max_cores.min(node.total_cores).max(1), self.node_speed_now(snapshot, node, now))?;
            let cores = if short > 0 { format!(" ({short} cores short)") } else { String::new() };
            (there < here).then(|| format!("{} in {} s: {rule}{cores}", node.host, there.ceil()))
        }).collect());
        let sooner = (!sooner.is_empty()).then(|| format!("sooner but refused: {}", sooner.join(", ")));
        let refused = (land && (!refusals.is_empty() || !unmet_all.is_empty())).then(|| {
            let reasons: Vec<_> = refusals.iter().chain(&unmet_all).filter_map(|b| {
                let (host, rule, _) = b.pass_over();
                Some(format!("{}: {rule}", host?))
            }).collect();
            format!("refused [{}]", reasons.join(", "))
        });
        let filters = (!filtered.is_empty()).then(|| format!("filtered [{}]", filtered.join(", ")));
        let note = [fit_note, pin_note, finish_note, sooner, note, lapse, under_floor, refused, filters].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
        // The calm gate's outcome on the node it chose: applied only on a fresh sample it judged (never on a missing one).
        let calm = runq_set.map(|bound| {
            let node = nodes.get(&pick.host);
            let sample = runq_read.get(&pick.host).copied().zip(node.and_then(|n| Self::reading_age(&self.config, n, now).ok()));
            let io = node.filter(|n| Self::reading_age(&self.config, n, now).is_ok()).and_then(|n| n.io_pressure_full_pct);
            crate::gate_calm::CalmResult::judged(&pick.host, bound, io_bar, runq_lapsed.is_some(), sample, io, needs.calm_waited_s, gcfg.timing_patience_s)
        });
        Placement::selected(pick.host.clone(), pick.fit.clone(), note, calm)
    }

    /// Cores busy in `node`'s last reading that a land gate gets back without waiting for the next one: what live
    /// borrowers hold of its land reserve's lent cores (reserve_yield_round takes them back once the gate waits short
    /// there), the whole claim of a job already yielding, and the cores of attempts that ended there since the reading.
    fn land_gives_back(&self, snap: &StoreSnapshot, node: &NodeRecord) -> u32 {
        let host = node.host.as_str();
        let live_ids = self.live_job_ids(snap);
        let live: u32 = live_ids.iter(snap)
            .filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running) && j.assigned_host.as_deref() == Some(host))
            .map(|j| {
                let yielding = j.extra.get(crate::reserves::YIELD_KEY).is_some_and(|y| y.get("attempt").and_then(Value::as_str) == j.current_attempt_id.as_deref());
                if yielding { return j.allocated_cores; }
                crate::reserves::borrow_of(&j.extra).filter(|(h, _, _)| h == host)
                    .and_then(|(_, kinds, _)| kinds.get(&crate::reserves::Kind::Land).copied()).unwrap_or(0)
            }).sum();
        live.saturating_add(Self::ended_since_reading(snap, node)).min(node.total_cores)
    }

    /// The cores of the attempts on `node` its last reading saw running that have ended since: free now, though that
    /// reading still shows their load until the next one. Land work reads the node net of them (`land_gives_back`), and
    /// the reserve yield round asks no borrower for them again.
    fn ended_since_reading(snap: &StoreSnapshot, node: &NodeRecord) -> u32 {
        let at = node.measured_at_ms.unwrap_or(0);
        snap.attempts.values().filter(|a| a.host == node.host && a.started_ms <= at && a.finished_ms.is_some_and(|f| f > at)).map(|a| a.cores).sum()
    }

    /// The use a gate's holds took back on `node` since its last reading (`gate_reclaim_round`), which that reading still
    /// shows: CPU use a land gate's runq read nets out, never claims.
    fn gate_held_back(&self, snap: &StoreSnapshot, node: &NodeRecord) -> f64 {
        let at = node.measured_at_ms.unwrap_or(0);
        let live = self.live_job_ids(snap);
        let held: f64 = live.iter(snap)
            .filter(|j| j.state == JobState::Running && j.assigned_host.as_deref() == Some(node.host.as_str()))
            .filter_map(|j| j.extra.get(crate::gate_calm::RECLAIM_KEY).filter(|r| r.get("attempt").and_then(Value::as_str) == j.current_attempt_id.as_deref()
                && r.get("at_ms").and_then(Value::as_u64).is_some_and(|t| t > at)))
            .filter_map(|r| r.get("freed").and_then(Value::as_f64)).filter(|f| f.is_finite() && *f > 0.0).sum();
        held.min(f64::from(node.total_cores))
    }

    /// The node kept for the oldest land gate that waits for cores or for placement.gate_max_runq_per_core, and the words other work is refused there with (placement.gate_calm_hold): of the nodes it could start on once fab's own jobs end there (its floor, its disk, `pin_can_drain`; never one stalled past its I/O bar or whose load outside fab alone is past the calm bar), the one it is expected to finish on soonest, its wait there and its run (`calm_finish_s`), else the one it is least short on, cores, load and memory counted together.
    #[allow(clippy::too_many_arguments)]
    fn calm_hold(&self, store: &dyn FabStore, nodes: &BTreeMap<String, NodeRecord>, gcfg: &crate::gate_calm::GateCalmConfig, land_floor_milli: u32, stall_bar: f64, land_asks: bool, below_first: bool, asking: &str, now: u64) -> Option<CalmKeep> {
        let bound = gcfg.gate_max_runq_per_core.filter(|_| gcfg.gate_calm_hold)?;
        let snap = store.snapshot();
        let floor_of = |j: &JobRecord| j.extra.get("min_core_speed_milli").and_then(Value::as_u64).filter(|&f| f > 0);
        let patience_ms = gcfg.timing_patience_s.saturating_mul(1000);
        let land_gate = |j: &JobRecord| !(self.pin_hard(snap, j.strict, &j.extra) && j.pin_host.is_some()) && (j.land_priority || self.job_class(j) != "bulk")
            && (j.extra.contains_key(WALL_KEY) || floor_of(j).is_some());
        // The queue's head gate holds, the one waiting longest; one past its patience ends the hold rather than hand it to
        // the next.
        let live = self.live_job_ids(snap);
        let (gate, since) = live.iter(snap)
            .filter(|j| j.state == JobState::Accepted && j.assigned_host.is_none() && j.queued_ms > 0 && j.job_id != asking
                && (!land_asks || j.priority == "p0" || (below_first && self.land_first_job(j))) && land_gate(j))
            .map(|j| (j, calm_since(j)))
            .min_by_key(|(j, since)| (*since, j.job_id.clone()))?;
        let waited_s = now.saturating_sub(since) / 1000;
        if waited_s >= gcfg.timing_patience_s { return None; }
        // One gate after another must not hold the queue without end: within any CALM_HOLD_WINDOWS patiences the gates'
        // calm waits (each from its calm_since to its start, at most one patience; a gate still queued, to now) cover at
        // most one patience, then no node is held until older waits leave the window.
        let window_start = now.saturating_sub(patience_ms.saturating_mul(CALM_HOLD_WINDOWS));
        let mut spans: Vec<(u64, u64)> = snap.jobs.values()
            .filter(|j| land_gate(j) && j.job_id != asking)
            .filter_map(|j| {
                let from = calm_since(j);
                let held_ms = if j.state == JobState::Accepted && j.assigned_host.is_none() { now.saturating_sub(from) } else {
                    j.extra.get(crate::gate_calm::CALM_KEY).and_then(|c| c.get("waited_s")).and_then(Value::as_u64)?.saturating_mul(1000)
                };
                let to = from.saturating_add(held_ms.min(patience_ms)).min(now);
                (to > window_start && to > from).then(|| (from.max(window_start), to))
            })
            .collect();
        spans.sort_unstable();
        let (mut held, mut reach) = (0u64, window_start);
        for (from, to) in spans {
            let from = from.max(reach);
            if to > from { held += to - from; reach = to; }
        }
        if held >= patience_ms { return None; }
        let floor = floor_of(gate).unwrap_or(u64::from(land_floor_milli));
        let io_bar = if gate.priority == "p0" { gcfg.gate_io_pressure_max_pct } else { stall_bar };
        // The gate's claim wait: by node, what the reading left it short less what was given it since.
        let waits: BTreeMap<String, u32> = self.claim_waits.lock().ok().and_then(|w| w.get(&gate.job_id).map(|w| w.shorts.iter()
            .map(|s| (s.host.clone(), s.cores.saturating_sub(w.asked.get(&s.host).copied().unwrap_or(0)))).collect())).unwrap_or_default();
        let refused = self.pass_overs.lock().map(|t| t.last_refusals(&gate.job_id)).unwrap_or_default();
        let before = self.calm_kept.lock().ok().and_then(|mut kept| {
            kept.retain(|id, _| snap.jobs.get(id).is_some_and(|j| j.state == JobState::Accepted && j.assigned_host.is_none()));
            kept.get(&gate.job_id).cloned()
        });
        struct Near<'n> { finish_s: Option<f64>, short: f64, read: f64, lacks: u32, measured: u32, rule: Option<String>, node: &'n NodeRecord }
        let mut best: Option<Near<'_>> = None;
        let speeds = self.floor_speeds(snap, now);
        for node in nodes.values() {
            if !Self::node_auto_place(node) || u64::from(FloorSpeed::of(&speeds, node).milli) < floor || !self.pin_can_drain(store, node, gate, now) { continue; }
            if !self.is_local_process_node(node) && !node_stalls(node, io_bar, stall_bar).is_empty() { continue; }
            let Some(busy) = Self::busy_per_thread(&self.config, node, now) else { continue };
            let threads = f64::from(node.total_cores.max(1));
            if !self.hot_disk_seats(store, node, gate, now) { continue; }
            // Fab's own load: its claims and what its jobs run past them (`burst_given_back`), which a hold takes back too.
            let ours = f64::from(live.iter(snap).filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str())).map(|j| j.allocated_cores).sum::<u32>())
                + self.burst_given_back(snap, &node.host, crate::probe::idle_window_covered_at_ms(node), busy * threads, "", now).cores;
            if busy - ours / threads > bound { continue; }
            let back = self.land_gives_back(snap, node);
            let read = (busy - (f64::from(back) + self.gate_held_back(snap, node)) / threads).max(0.0);
            // A calm node whose cores are all claimed is no node the gate can start on.
            let claims_lacks = gate.min_cores.saturating_sub(node.total_cores.saturating_sub(self.guaranteed_on_host(snap, &node.host, &gate.job_id).saturating_sub(back)));
            // What the free-core count found it short there by the reading (its claim wait, `ClaimWait::shorts`), less what
            // was given it since: a calm node whose reading cannot seat it keeps what it frees too.
            let measured = waits.get(&node.host).copied().unwrap_or(0);
            let lacks = claims_lacks.max(measured);
            let rule = if read <= bound && lacks == 0 {
                match refused.get(&node.host) {
                    None => return None,
                    Some(rule) if crate::pass_overs::HOLD_CURABLE_RULES.contains(&rule.as_str()) => Some(rule.clone()),
                    // Its last pass read the node busier or stalled; it starts there on the next one.
                    Some(rule) if rule == crate::gate_calm::RUNQ_KEY || rule == "stall" => return None,
                    Some(_) => continue,
                }
            } else { None };
            // The free memory its last pass found it short of there.
            let memory_lacks = gate.extra.get(PLACEMENT_MEMORY_KEY).and_then(Value::as_array).into_iter().flatten()
                .find(|r| r.get("host").and_then(Value::as_str) == Some(node.host.as_str()))
                .and_then(|r| Some(r.get("required_bytes")?.as_u64()?.saturating_sub(r.get("free_bytes")?.as_u64()?))).unwrap_or(0);
            let short = (read - bound).max(0.0) + f64::from(lacks) / threads + memory_lacks as f64 / node.memory_total_bytes.max(1) as f64;
            let cores = ((read - bound).max(0.0) * threads).ceil().max(f64::from(lacks)) as u32;
            let at = Near { finish_s: self.calm_finish_s(snap, gate, node, cores, memory_lacks, now), short, read, lacks, measured, rule, node };
            let kept = |n: &Near<'_>| before.as_deref() == Some(n.node.host.as_str());
            // The node kept before stays; else an estimate goes before none, and then the soonest or the least short.
            let order = |a: &Near<'_>, b: &Near<'_>| kept(b).cmp(&kept(a)).then_with(|| match (a.finish_s, b.finish_s) {
                (Some(x), Some(y)) => x.total_cmp(&y).then(a.short.total_cmp(&b.short)),
                (None, None) => a.short.total_cmp(&b.short),
                (x, y) => y.is_some().cmp(&x.is_some()),
            });
            if best.as_ref().is_none_or(|b| order(&at, b).is_lt()) { best = Some(at); }
        }
        let Near { read, lacks, measured, rule, node, .. } = best?;
        if before.as_deref() != Some(node.host.as_str()) {
            if let Ok(mut kept) = self.calm_kept.lock() { kept.insert(gate.job_id.clone(), node.host.clone()); }
        }
        let words = if let Some(rule) = rule { crate::gate_calm::start_hold_refusal(&node.host, &gate.job_id, waited_s, &rule, gcfg.timing_patience_s) }
            else if read > bound { crate::gate_calm::calm_hold_refusal(&node.host, &gate.job_id, waited_s, read, bound, gcfg.timing_patience_s) }
            else { crate::gate_calm::cores_hold_refusal(&node.host, &gate.job_id, waited_s, lacks, gate.min_cores, gcfg.timing_patience_s) };
        Some(CalmKeep { host: node.host.clone(), words, gate: gate.job_id.clone(), read, bound, measured })
    }

    /// Whether the hot store of `node` has room for `job` beside every claim there.
    fn hot_disk_seats(&self, store: &dyn FabStore, node: &NodeRecord, job: &JobRecord, now: u64) -> bool {
        if node.disk_total_bytes == 0 { return true; }
        let (claims, _, _) = self.disk_claims_summary(store, &node.host, &job.job_id, now, ScratchVolume::Hot);
        let need = self.scratch_need_on(store.snapshot(), job, &node.host).saturating_add(claims)
            .saturating_add(self.config.node_min_free_gb.saturating_mul(crate::BYTES_PER_GIB));
        node.disk_total_bytes.saturating_sub(node.disk_used_bytes) >= need
    }

    /// When `gate` is expected to finish on `node`, in seconds from now: until the running jobs there are expected to have
    /// ended that hold the `cores` and the memory it lacks (`running_ends`), then its own learned wall. None when no wall of
    /// its kind or family is learned, or those jobs' ends never free enough.
    fn calm_finish_s(&self, snap: &StoreSnapshot, gate: &JobRecord, node: &NodeRecord, cores: u32, memory: u64, now: u64) -> Option<f64> {
        let key = Self::kind_key(gate);
        let of = FinishOf { project: &gate.project, repo: &gate.repo, kind: Some(&key.kind), family: key.family.as_deref(), tests: key.tests.as_deref(), follow: false, wall_s: None, bound: true, retry: false };
        let speed = self.node_speed_now(snap, node, now);
        let lean = self.family_lean(snap, &of, self.rank_by_finish_all(snap));
        let (wall, _) = self.finish_wall_s(snap, &of, lean, &node.host, gate.max_cores.min(node.total_cores).max(1), speed)?;
        if cores == 0 && memory == 0 { return Some(wall); }
        let mut ends = self.running_ends(snap, &node.host, &gate.job_id, speed, now as f64 / 1000.0);
        ends.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut freed_cores, mut freed_memory) = (0u32, 0u64);
        ends.iter().find_map(|(end, j)| {
            freed_cores = freed_cores.saturating_add(j.allocated_cores);
            freed_memory = freed_memory.saturating_add(["observed_memory_bytes", "memory_need_bytes", "memory_ask_bytes"].iter().find_map(|k| j.extra.get(*k)?.as_u64()).unwrap_or(0));
            (freed_cores >= cores && freed_memory >= memory).then_some(end + wall)
        })
    }

    /// placement.gate_reclaim_lent (crate::gate_calm): the node kept for the oldest waiting land gate (`calm_hold`)
    /// takes back what ordinary work running there uses past its claim, so the gate can start while that work runs on.
    /// The hold alone took no new start there and waited for running jobs to end, which a node refilled with bursting
    /// tests never did. Two needs, each in its own unit: the use past placement.gate_max_runq_per_core (the node's
    /// reading), and the cores the gate's free-core count found it short there (its claim wait, `CalmKeep::measured`),
    /// which a smaller grant meets as admission counts a job's use past its grant as given back. First what each job
    /// uses past its grant, most first: its scope is held to its grant (`Executor::hold_attempt`, x
    /// `node_runner::hold_percent_per_core`). Then grants move toward their claim (their own least,
    /// job.grant_release_floor_cores, a gate's width; a principal's size and an exact ask keep theirs), most room
    /// first. At most placement.gate_reclaim_max_cores a round; never a stop, a requeue, a job a reserve is stopping,
    /// land, p0 or quiet work. Each hold is recorded on the job (gate_calm::RECLAIM_KEY) and the gate
    /// (gate_calm::RECLAIMED_FOR_KEY), and the gate's runq read nets out the use it took until the node's next reading
    /// (`gate_held_back`). -> (the kept node while the gate needs anything there, whether any job was held).
    fn gate_reclaim_round(&self, moment_s: f64) -> (Option<String>, bool) {
        use crate::gate_calm::{RECLAIMED_FOR_KEY, RECLAIMED_FOR_MAX, RECLAIM_KEY};
        let now = now_ms();
        let per_core = crate::node_runner::hold_percent_per_core(&self.config) as f64 / 100.0;
        // Each hold: job -> (attempt, its grant now, the cores it is held to, its use).
        let (keep, plan) = {
            let Ok(guard) = self.store.lock() else { return (None, false) };
            let store: &dyn FabStore = guard.as_ref();
            let snap = store.snapshot();
            let gcfg = crate::gate_calm::effective_config(&self.config.gate_calm, &snap.settings);
            if !gcfg.gate_reclaim_lent || gcfg.gate_reclaim_max_cores == 0 { return (None, false); }
            let land_floor = crate::reserves::Policy::read(&snap.settings, &self.config.extra).land_floor_milli;
            let Some(keep) = self.calm_hold(store, &snap.nodes, &gcfg, land_floor, self.stall_bar(snap), false, false, "", now) else { return (None, false) };
            // A local-process node runs its jobs in no scope a hold can cap.
            let Some(threads) = snap.nodes.get(&keep.host).filter(|n| !self.is_local_process_node(n)).map(|n| f64::from(n.total_cores.max(1))) else { return (None, false) };
            // (use past the bar, cores short by the reading); kept for claims alone, the claim wait's reclaim serves it.
            let (mut use_left, mut grant_left) = (((keep.read - keep.bound) * threads).ceil().max(0.0), f64::from(keep.measured));
            if use_left <= 0.0 && grant_left <= 0.0 { return (None, false); }
            let mut budget = f64::from(gcfg.gate_reclaim_max_cores);
            let policy = self.grant_policy(snap);
            let (Ok(states), Ok(samples)) = (self.grant_states.lock(), self.cpu_samples.lock()) else { return (Some(keep.host), false) };
            let fresh = |s: &[CpuSample]| s.last().is_some_and(|last| {
                let age_ms = now as f64 - last.when_s * 1000.0;
                age_ms.is_finite() && (self.config.reading_max_age_ms == 0 || age_ms <= self.config.reading_max_age_ms as f64)
            });
            // (job, attempt, its grant, its claim, its use): ordinary work running there with fresh readings of its own.
            let live = self.live_job_ids(snap);
            let open: Vec<(String, String, u32, u32, f64)> = live.iter(snap)
                .filter(|j| j.state == JobState::Running && j.assigned_host.as_deref() == Some(keep.host.as_str())
                    && !j.extra.contains_key(crate::reserves::YIELD_KEY) && self.gate_may_hold(snap, j))
                .filter_map(|j| {
                    let att = j.current_attempt_id.clone()?;
                    let s = samples.get(&j.job_id).filter(|s| fresh(s))?;
                    let used = grant_release::window_rate(grant_release::node_readings(s)).zip(grant_release::latest_rate(s)).map(|(w, l)| w.min(l))?;
                    let held = j.allocated_cores.max(1);
                    let claim = states.get(&j.job_id).filter(|st| st.grant_by.is_none())
                        .and_then(|st| grant_release::core_range(&st.ask, &policy).map(|(least, _)| least.max(policy.grant_release_floor_cores).max(grant_release::protected_width(st, &policy))))
                        .unwrap_or(held).clamp(1, held);
                    Some((j.job_id.clone(), att, held, claim, used))
                }).collect();
            let cap = |cores: u32| f64::from(cores) * per_core;
            let mut plan: BTreeMap<String, (String, u32, u32, f64)> = BTreeMap::new();
            // First the use past each grant, most first: held at its grant, its claim untouched.
            let mut by_burst: Vec<&(String, String, u32, u32, f64)> = open.iter().collect();
            by_burst.sort_by(|a, b| (b.4 - cap(b.2)).total_cmp(&(a.4 - cap(a.2))).then(a.0.cmp(&b.0)));
            for (job, att, held, _, used) in by_burst {
                if use_left <= 0.0 { break; }
                let freed = used - cap(*held);
                if freed < 1.0 || freed > budget { continue; }
                plan.insert(job.clone(), (att.clone(), *held, *held, *used));
                (use_left, budget) = (use_left - freed, budget - freed);
            }
            // Then grants toward their claim, most room first, each by what both needs still ask of it.
            let mut by_room: Vec<&(String, String, u32, u32, f64)> = open.iter().collect();
            by_room.sort_by(|a, b| (b.4.min(cap(b.2)) - cap(b.3)).total_cmp(&(a.4.min(cap(a.2)) - cap(a.3))).then(a.0.cmp(&b.0)));
            for (job, att, held, claim, used) in by_room {
                if (use_left <= 0.0 && grant_left <= 0.0) || budget < 1.0 { break; }
                // Only a burst already in the plan has paid for the drop to the current grant's cap.
                // A tighter quota also takes any skipped burst, even when we need only grant room.
                let base = if plan.contains_key(job) { used.min(cap(*held)) } else { *used };
                let for_use = if use_left > 0.0 { ((base - use_left) / per_core).floor().max(0.0) as u32 } else { *held };
                let for_grant = if grant_left > 0.0 { held.saturating_sub(grant_left.min(budget).ceil() as u32) } else { *held };
                // Round the minimum affordable quota up, not the amount reclaimed.
                let budget_floor = ((base - budget) / per_core).ceil().max(0.0) as u32;
                let to = for_use.min(for_grant).max(*claim).max(budget_floor);
                if to >= *held { continue; }
                let (use_freed, grant_freed) = ((base - cap(to)).max(0.0), f64::from(held - to));
                plan.insert(job.clone(), (att.clone(), *held, to, *used));
                (use_left, grant_left, budget) = (use_left - use_freed, grant_left - grant_freed, budget - use_freed.max(grant_freed));
            }
            (keep, plan)
        };
        let mut took = false;
        for (job, (att, held, to, used)) in plan {
            let why = crate::gate_calm::reclaim_words(&keep.host, &keep.gate, keep.read, keep.bound, used, to);
            let _moving = self.one_move(&job);
            // A resize that ended meanwhile moved the grant this hold was planned from.
            if !self.store.lock().is_ok_and(|g| g.snapshot().jobs.get(&job).is_some_and(|j| j.current_attempt_id.as_deref() == Some(att.as_str()) && j.allocated_cores.max(1) == held)) { continue; }
            let applied = match self.executor.hold_attempt(&att, to) {
                Ok(c) => c,
                Err(e) => { eprintln!("fabd: gate reclaim: HOLD {job} on {} to {to} cores ({why}): refused: {}", keep.host, e.message); continue }
            };
            if applied != held {
                // A waiter's shrink: its return is published to the gate's claim wait (`asked`, admission's credit).
                if !self.commit_grant(&job, Some(&att), applied, &why, ShrinkFor::Waiter(&keep.gate)) { continue; }
                if let Ok(mut states) = self.grant_states.lock() {
                    if let Some(st) = states.get_mut(&job) { grant_release::move_claim(st, applied, moment_s); }
                }
            }
            let freed = (used - f64::from(applied) * per_core).max(0.0);
            let Ok(mut guard) = self.store.lock() else { continue };
            let Some(j) = guard.snapshot_mut().jobs.get_mut(&job).filter(|j| j.state == JobState::Running && j.current_attempt_id.as_deref() == Some(att.as_str())) else { continue };
            let record = json!({ "attempt": att, "gate": keep.gate, "host": keep.host, "at_ms": now, "from_cores": held, "held_to": applied, "used": used, "freed": freed, "why": why });
            j.extra.insert(RECLAIM_KEY.to_owned(), record);
            j.updated_ms = now;
            j.revision = j.revision.saturating_add(1);
            if let Some(g) = guard.snapshot_mut().jobs.get_mut(&keep.gate) {
                let mut list = g.extra.get(RECLAIMED_FOR_KEY).and_then(Value::as_array).cloned().unwrap_or_default();
                list.push(json!({ "job": job, "attempt": att, "host": keep.host, "at_ms": now, "from_cores": held, "held_to": applied, "freed": freed }));
                let over = list.len().saturating_sub(RECLAIMED_FOR_MAX);
                list.drain(..over);
                g.extra.insert(RECLAIMED_FOR_KEY.to_owned(), Value::Array(list));
                g.updated_ms = now;
                g.revision = g.revision.saturating_add(1);
            }
            if guard.commit().is_err() { continue; }
            eprintln!("fabd: gate reclaim: HOLD {job} on {} from {held} to {applied} cores, using {used:.2}, takes back {freed:.1} for {}: {why}", keep.host, keep.gate);
            took = true;
        }
        (Some(keep.host), took)
    }

    /// Work the node kept for a waiting land gate holds to its claim (`gate_reclaim_round`) and grows nothing for while the
    /// gate waits: what that node's hold refuses a new start (`calm_hold`'s callers), ordinary work that is not p0 or quiet, nor
    /// of a kind whose cores are whole (a timing test named by `--work-kind` asks no quiet node).
    fn gate_may_hold(&self, snap: &StoreSnapshot, job: &JobRecord) -> bool {
        job.priority != "p0" && !job.land_priority && self.job_class(job) == "bulk" && !crate::gate_calm::asks_quiet(&job.extra)
            && self.kind_needs(snap, job).cores != Cores::Whole
    }

    /// Whether `attempt` of `job` is held to its grant for a gate (`gate_reclaim_round`): every later resize holds it too.
    fn held_for_gate(job: &JobRecord, attempt: &str) -> bool {
        job.extra.get(crate::gate_calm::RECLAIM_KEY).and_then(|r| r.get("attempt")).and_then(Value::as_str) == Some(attempt)
    }

    /// The one resize of `job_id` whose node is being asked; another waits for its end. Taken before the store lock, never
    /// under it: the node answers without that lock, and two answers for one job must not cross.
    fn one_move(&self, job_id: &str) -> OneMove<'_> {
        let (moving, ended) = &self.moving;
        let mut jobs = moving.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while !jobs.insert(job_id.to_owned()) { jobs = ended.wait(jobs).unwrap_or_else(std::sync::PoisonError::into_inner); }
        OneMove { moving: &self.moving, job: job_id.to_owned() }
    }

    /// Claim the cores a running attempt grows to, before its node is asked without the store lock: no start takes them
    /// meanwhile. `return_grow` gives them back when the node refuses or answers too late.
    fn claim_grow(&self, store: &mut dyn FabStore, job_id: &str, cores: u32, why: Option<&str>) -> Result<ClaimedGrow, FabError> {
        const TOUCHED: [&str; 3] = [crate::reserves::BORROW_KEY, "claimed_cores", "grant_move_why"];
        let gate_min = self.gate_minimum(store.snapshot());
        let job = store.snapshot_mut().jobs.get_mut(job_id).ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
        let grow = ClaimedGrow { attempt: job.current_attempt_id.clone(), held: job.allocated_cores, cores, extra: TOUCHED.map(|k| (k, job.extra.get(k).cloned())) };
        Self::apply_grant_resize(job, cores, None, gate_min);
        if let Some(why) = why {
            job.extra.insert("claimed_cores".to_owned(), json!(cores));
            job.extra.insert("grant_move_why".to_owned(), json!(why));
        }
        job.updated_ms = now_ms();
        job.revision = job.revision.saturating_add(1);
        if let Some(a) = grow.attempt.as_ref().and_then(|id| store.snapshot_mut().attempts.get_mut(id)) { a.cores = cores; }
        self.commit_store(store)?;
        Ok(grow)
    }

    /// Whether the job still runs the attempt `grow` claimed for, on the cores it claimed.
    fn grow_stands(snap: &StoreSnapshot, job_id: &str, grow: &ClaimedGrow) -> bool {
        snap.jobs.get(job_id).is_some_and(|j| j.state.is_live() && j.current_attempt_id == grow.attempt && j.allocated_cores == grow.cores)
    }

    /// Give back what `claim_grow` claimed, unless the job moved on since.
    fn return_grow(&self, store: &mut dyn FabStore, job_id: &str, grow: ClaimedGrow) {
        if !Self::grow_stands(store.snapshot(), job_id, &grow) { return; }
        if let Some(job) = store.snapshot_mut().jobs.get_mut(job_id) {
            job.allocated_cores = grow.held;
            for (key, was) in grow.extra {
                match was { Some(v) => { job.extra.insert(key.to_owned(), v); } None => { job.extra.remove(key); } }
            }
            job.updated_ms = now_ms();
            job.revision = job.revision.saturating_add(1);
        }
        if let Some(a) = grow.attempt.as_ref().and_then(|id| store.snapshot_mut().attempts.get_mut(id)) { a.cores = grow.held; }
        if let Err(e) = self.commit_store(store) { eprintln!("fabd: {job_id} keeps the claim of {} cores its node did not give: {}", grow.cores, e.message); }
        self.ring_dispatch();
    }

    /// A resize of a running attempt, held to its cores where a gate held it (`Executor::hold_attempt`).
    fn resize_or_hold(&self, held: bool, attempt_id: &str, cores: u32) -> Result<u32, FabError> {
        if held { self.executor.hold_attempt(attempt_id, cores) } else { self.executor.resize_attempt(attempt_id, cores) }
    }

    fn busy_per_thread(config: &FabConfig, node: &NodeRecord, now: u64) -> Option<f64> {
        if node.total_cores == 0 || Self::reading_age(config, node, now).is_err() { return None; }
        let threads = f64::from(node.total_cores);
        let busy = node.measured_idle_pct.filter(|p| p.is_finite()).map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * threads)
            .or(node.measured_load_1m.filter(|l| l.is_finite()).map(|l| l.max(0.0)))?;
        Some(busy / threads)
    }

    fn checkout_provenance(&self, job: &JobRecord, legacy_source_less: bool) -> Result<Option<(PathBuf, String)>, FabError> {
        match (job.workdir.as_ref(), job.extra.get("tip"), job.extra.get("source_bare_dir")) {
            // With an explicit workdir the old tip, if any, was informational, not a pin.
            (Some(_), None | Some(Value::Null | Value::String(_)), None) | (None, Some(Value::Null), None) => Ok(None),
            (None, None, None) if legacy_source_less => Ok(None),
            (None, None, None) => Err(FabError::bad_request("missing checkout provenance: resubmit the legacy job")),
            (None, Some(Value::String(tip)), Some(Value::String(bare))) if fleetd_judge::GitOid::from_hex(tip).is_some() => {
                let expected = SourceStore::bare_repo_path(&self.config.data_dir.join("repos"), &job.project, &job.repo)?;
                if expected.as_os_str() != bare.as_str() {
                    return Err(FabError::bad_request("checkout provenance names the wrong source"));
                }
                Ok(Some((expected, tip.clone())))
            }
            _ => Err(FabError::bad_request("invalid checkout provenance")),
        }
    }

    fn extract_u64_extra(extra: &BTreeMap<String, Value>, key: &str, res_key: &str) -> Option<u64> {
        extra.get(key).and_then(Value::as_u64)
            .or_else(|| extra.get("resources").and_then(|r| r.get(res_key)).and_then(Value::as_u64))
    }

    /// The job's unit memory properties. `tmp` is the RAM tmp its placement gave it (crate::job_tmp): its pages are charged to
    /// the job's cgroup, so a MemoryHigh without them throttles a job that fills it. `node` and `tmp` are None before
    /// placement; a job placed before `tmp` was stamped has its node's declared size.
    fn build_memory_props(&self, extra: &BTreeMap<String, Value>, node: Option<&NodeRecord>, tmp: Option<&crate::job_tmp::JobTmp>) -> Vec<String> {
        let ask = Self::extract_u64_extra(extra, "memory_ask_bytes", "memory_bytes")
            .or_else(|| extra.get("memory_bytes").and_then(Value::as_u64));
        let hot_in_ram = if extra.contains_key("hot_in_ram") {
            extra.get("hot_in_ram").and_then(Value::as_bool)
        } else if extra.contains_key("mountinfo_path") { None } else { Some(false) };
        node_runner::memory_props(&MemoryPropsDoc {
            root: self.config.data_dir.clone(), hot_in_ram,
            mountinfo_path: extra.get("mountinfo_path").and_then(Value::as_str).map(PathBuf::from),
            memory_bytes_asked: ask,
            isolated_memory_bytes: Self::isolated_memory_on(extra, node),
            tmp_tmpfs_mb: tmp.map(|t| t.ram_mb).or_else(|| node.and_then(declared_tmp_tmpfs_mb)).or_else(|| extra.get("tmp_tmpfs_mb").and_then(Value::as_u64)).or(Some(0)),
            unsandboxed: requirements::effective_unsandboxed(extra),
            user_manager: requirements::effective_user_manager(extra),
            ..MemoryPropsDoc::default()
        })
    }

    /// The memory one job may hold on `node`: its own isolated limit, under a light node's job_memory_gb_max (crate::light_node).
    fn isolated_memory_on(extra: &BTreeMap<String, Value>, node: Option<&NodeRecord>) -> Option<u64> {
        let own = Self::extract_u64_extra(extra, "isolated_memory_bytes", "isolated_memory_bytes");
        match node.and_then(crate::light_node::profile) {
            Some(p) => Some(own.filter(|&o| o > 0).map_or(p.job_memory_max_bytes, |o| o.min(p.job_memory_max_bytes))),
            None => own,
        }
    }

    fn counts_toward_dispatch_caps(job: &JobRecord) -> bool {
        job.state.is_live() && job.state != JobState::Accepted
    }

    /// The dispatch caps' pass-over reason for a job of `project` by `actor`, `exclude` being the job the round is placing
    /// (None at submit, before the job is a row).
    fn check_pass_over(&self, snap: &StoreSnapshot, project: &str, actor: &str, exclude: Option<&str>) -> Option<String> {
        let caps = self.config.dispatch_caps;
        let (mut total, mut proj, mut caller, mut launching) = (0usize, 0usize, 0usize, 0usize);
        let live = self.live_job_ids(snap);
        for j in live.iter(snap).filter(|j| exclude != Some(j.job_id.as_str()) && Self::counts_toward_dispatch_caps(j)) {
            total += 1;
            if j.project == project { proj += 1; }
            if j.submitted_by == actor { caller += 1; }
            if j.state == JobState::Dispatched { launching += 1; }
        }
        grant_release::classify_pass_over(total, proj, caller >= caps.max_inflight_per_caller, actor, launching, caps)
            .map(|c| grant_release::pass_over_reason(&c))
    }

    // Keep the wire precision for core_range, including after the request becomes a job.
    // A stale original ask must not override a different ceiling after a resize.
    fn fractional_ask(extra: &BTreeMap<String, Value>, max: u32) -> Option<u64> {
        Self::extract_u64_extra(extra, "cpu_millicores_asked", "cpu_millicores")
            .filter(|m| !m.is_multiple_of(1000) && m.div_ceil(1000) == u64::from(max))
    }

    /// The core ask the grant round holds a placed job to (`grant_release`), from its submit's cores and record fields.
    fn core_ask_of(land_priority: bool, min_cores: u32, max_cores: u32, strict: bool, extra: &BTreeMap<String, Value>) -> CoreAsk {
        CoreAsk {
            cpu_millicores: Self::fractional_ask(extra, max_cores).unwrap_or(u64::from(max_cores) * 1000),
            cpu_min_millicores: extra.get("cpu_min_millicores").and_then(Value::as_u64)
                .or_else(|| (min_cores < max_cores).then_some(u64::from(min_cores) * 1000)),
            cores_exact: extra.get("cores_exact").and_then(Value::as_str).map(str::to_owned),
            is_gate: extra.get("is_gate").and_then(Value::as_bool).unwrap_or(false) || extra.get("gate").is_some_and(Value::is_object),
            strict,
            job_class: extra.get("job_class").and_then(Value::as_str).map(str::to_owned)
                .unwrap_or_else(|| if land_priority { "land".to_owned() } else { "bulk".to_owned() }),
        }
    }

    // Key-only keepers and push proofs must have the same class here as at placement.
    fn grant_ask(&self, policy: &GrantReleasePolicy, land: bool, min: u32, max: u32, strict: bool, extra: &BTreeMap<String, Value>) -> CoreAsk {
        let mut ask = Self::core_ask_of(land, min, max, strict, extra);
        if policy.gate_keeps_width {
            let class = self.job_class_of(land, extra);
            if class != "bulk" { ask.job_class = class.to_owned(); }
        }
        ask
    }

    /// Whether a job's grant can shrink for an outranking waiter: the grants `outranked_room` shrinks, a whole kind's apart (a core range whose least,
    /// at least job.grant_release_floor_cores, is under its most; never an exact ask). A reserve lends such work the part of
    /// its grant above its least (crate::reserves).
    fn shrinkable(&self, policy: &GrantReleasePolicy, land_priority: bool, min_cores: u32, max_cores: u32, strict: bool, extra: &BTreeMap<String, Value>) -> bool {
        let ask = self.grant_ask(policy, land_priority, min_cores, max_cores, strict, extra);
        (!policy.gate_keeps_width || grant_release::seat_ask(&ask, policy)) && Self::elastic_range(policy, &ask)
    }

    /// Whether fab may stop a job and requeue it for a reserve's owner (crate::reserves), so a reserve may lend it its least too (`least_not_lent_on` says where not): bulk work in a core range (never p0, land work, a gate, a LAND, a pin, a strict ask or an exact ask).
    fn restartable(&self, snap: &StoreSnapshot, job: &JobRecord) -> bool {
        self.kind_needs(snap, job).stop == Stop::Yes && Self::stoppable(&self.grant_policy(snap), job.pin_host.as_deref(), job.land_priority, &job.priority, job.min_cores, job.max_cores, job.strict, &job.extra)
    }

    /// The memory a job needs on its node, as it was admitted: its need, else its ask.
    fn memory_need_of(job: &JobRecord) -> u64 {
        job.extra.get("memory_need_bytes").or_else(|| job.extra.get("memory_ask_bytes")).and_then(Value::as_u64).unwrap_or(0)
    }

    /// placement.gate_preempt_max, None without limit.
    fn preempt_max(&self, snap: &StoreSnapshot) -> Option<u64> {
        Some(self.live_setting(snap, "placement.gate_preempt_max").and_then(Value::as_u64).unwrap_or(DEFAULT_GATE_PREEMPT_MAX)).filter(|max| *max > 0)
    }

    /// placement.gate_preempt_max; without that limit a job that declared its wall has `max_job_attempts`: each run has that
    /// wall whole, so a yield without end would be a job without end.
    fn bump_max(&self, snap: &StoreSnapshot, job: &JobRecord) -> Option<u64> {
        self.preempt_max(snap).or_else(|| job.extra.contains_key(WALL_KEY).then(|| u64::from(self.config.max_job_attempts)))
    }

    /// The nodes that have sent the job back placement.gate_preempt_max times: no reserve there lends it its least again.
    /// Every node, once it has a limit of its own only (`bump_max`) and reached it.
    fn least_not_lent_on(&self, snap: &StoreSnapshot, job: &JobRecord) -> Vec<String> {
        if self.preempt_max(snap).is_none() && !self.under_bump_max(snap, job) { return snap.nodes.keys().cloned().collect(); }
        let (Some(max), Some(by)) = (self.preempt_max(snap), job.extra.get(SENT_BACK_BY_KEY).and_then(Value::as_object)) else { return Vec::new() };
        by.iter().filter(|(_, times)| times.as_u64().unwrap_or(0) >= max).map(|(node, _)| node.clone()).collect()
    }

    /// Whether a job has been sent back fewer than `bump_max` times in all (its preempt_count).
    fn under_bump_max(&self, snap: &StoreSnapshot, job: &JobRecord) -> bool {
        let bumps = job.extra.get("preempt_count").and_then(Value::as_u64).unwrap_or(0);
        self.bump_max(snap, job).is_none_or(|max| bumps < max)
    }

    fn young_pregate(&self, snap: &StoreSnapshot, job: &JobRecord, now: u64) -> bool {
        let max_age_s = self.live_setting(snap, PREGATE_BUMP_MAX_AGE).and_then(Value::as_u64).unwrap_or(DEFAULT_PREGATE_BUMP_MAX_AGE_S);
        let started = job.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).map_or(now, |a| a.started_ms);
        max_age_s > 0 && now.saturating_sub(started) <= max_age_s.saturating_mul(1000) && self.under_bump_max(snap, job)
            && self.kind_needs(snap, job).stop == Stop::Young && Self::stoppable(&self.grant_policy(snap), job.pin_host.as_deref(), job.land_priority, &job.priority, job.min_cores, job.max_cores, job.strict, &job.extra)
    }

    /// Whether a stop could requeue an ask whole, whatever its kind: no p0, no land priority, no pin, no strict or exact ask, a
    /// core range. Whether its kind may be stopped, and by whom, is its row's (`stop`): `restartable` and `young_pregate`.
    #[allow(clippy::too_many_arguments)]
    fn stoppable(policy: &GrantReleasePolicy, pin_host: Option<&str>, land_priority: bool, priority: &str, min: u32, max: u32, strict: bool, extra: &BTreeMap<String, Value>) -> bool {
        priority != "p0" && !land_priority && pin_host.is_none() && !strict
            && Self::elastic_range(policy, &Self::core_ask_of(land_priority, min, max, strict, extra))
    }

    // Requeuing an eligible young pre-gate whole is distinct from resizing it in place.
    fn elastic_range(policy: &GrantReleasePolicy, ask: &CoreAsk) -> bool {
        grant_release::core_range(ask, policy)
            .is_some_and(|(least, most)| least.max(policy.grant_release_floor_cores) < most)
    }

    /// A key-only keeper or push proof is classified at placement. Reclassify it on either edge of
    /// gate_keeps_width while config.set still holds the store lock. Keep placement, meter and grant history.
    pub(crate) fn refresh_grant_classes(&self, snap: &StoreSnapshot) -> Result<(), FabError> {
        let policy = self.grant_policy(snap);
        let mut states = self.grant_states.lock().map_err(|_| FabError::internal("grant states lock poisoned"))?;
        for (id, state) in states.iter_mut() {
            let Some(job) = snap.jobs.get(id) else { continue };
            state.ask.job_class = self.grant_ask(&policy, job.land_priority, job.min_cores, job.max_cores, job.strict, &job.extra).job_class;
        }
        Ok(())
    }

    /// What set a recorded job's memory need past its ask: a program's name or MEMORY_UNSEEN, None its own figures.
    fn memory_prior_of(extra: &BTreeMap<String, Value>) -> Option<&str> { extra.get("memory_family_prior").and_then(Value::as_str) }

    fn record_placed_claims(&self, snap: &StoreSnapshot, host: &str, job: &JobRecord, allocated_cores: u32, placed: u32, ts_ms: u64) {
        let (extra, job_id) = (&job.extra, &job.job_id);
        let (land_priority, min_cores, max_cores, strict) = (job.land_priority, job.min_cores, job.max_cores, job.strict);
        let mem_ask = Self::extract_u64_extra(extra, "memory_ask_bytes", "memory_bytes").unwrap_or(0);
        // A light node's claim is what its admission charged (crate::light_node::charge), carried into the next placement,
        // restart adoption included.
        let need = extra.get("memory_need_bytes").and_then(Value::as_u64).unwrap_or(mem_ask);
        let mem_need = snap.nodes.get(host).and_then(crate::light_node::profile).map_or(need, |p| crate::light_node::charge(&p, crate::light_node::known_need(need, Self::memory_prior_of(extra)).max(mem_ask)));
        if mem_need > 0 || mem_ask > 0 {
            if let Ok(mut claims) = self.memory_claims.lock() {
                claims.memory_needs.insert(job_id.to_owned(), MemoryNeedEntry { host: host.to_owned(), need_bytes: mem_need.max(mem_ask), ask_bytes: mem_ask });
            }
        }
        let ask = self.grant_ask(&self.grant_policy(snap), land_priority, min_cores, max_cores, strict, extra);
        // The age clock runs from launch, not placement: an adopted attempt's launch record, else now (a placement, whose
        // launch moves it again in `spawn_attempt`). Read from adoption, every fabd restart made every job young for a window.
        let now_s = job.current_attempt_id.as_deref().and_then(|a| Self::launched_s(snap, a)).filter(|s| *s <= ts_ms as f64 / 1000.0)
            .unwrap_or(ts_ms as f64 / 1000.0);
        if let Ok(mut states) = self.grant_states.lock() {
            states.insert(job_id.to_owned(), RunningJobGrantState {
                ask, granted: Some(allocated_cores), claim_placed: Some(placed), claim_ceiling: None, idle_floor: 0,
                claim_core_s: None, claim_since_s: Some(now_s), running_since_s: Some(now_s),
                grant_by: None, unmetered: Vec::new(), docker_metered: false,
            });
        }
    }

    /// An attempt's launch record (`queue_waits::RUNNING_MS_KEY`, the engine's first sight of it running), in seconds.
    fn launched_s(snap: &StoreSnapshot, attempt_id: &str) -> Option<f64> {
        snap.attempts.get(attempt_id)?.extra.get(crate::queue_waits::RUNNING_MS_KEY)?.as_u64().map(|ms| ms as f64 / 1000.0)
    }

    /// The RAM tmp of a job just placed on `host` (or re-adopted there), in that node's memory claims.
    fn claim_tmp(&self, host: &str, job_id: &str, tmp: Option<&crate::job_tmp::JobTmp>) {
        let Some(t) = tmp.filter(|t| t.ram_mb > 0) else { return };
        if let Ok(mut claims) = self.memory_claims.lock() {
            claims.tmp.insert(job_id.to_owned(), node_runner::TmpClaim { host: host.to_owned(), hold_bytes: t.hold_mb.saturating_mul(compiler_use::MIB), used_bytes: 0 });
        }
    }

    /// A job over without its run's own CPU count (called off, its node lost, its record unread) keeps the last count
    /// read while it ran: `cpu_s`, a floor, with `cpu_s_from` saying so. No learner reads it: the books and the kinds
    /// table take a run's own count.
    fn keep_last_cpu(job: &mut JobRecord, samples: &Mutex<BTreeMap<String, Vec<CpuSample>>>) {
        if job.extra.contains_key("cpu_s") { return; }
        let last = samples.lock().ok().and_then(|s| s.get(&job.job_id)?.last().filter(|c| !c.launch).map(|c| c.cpu_usec));
        let Some(usec) = last else { return };
        job.extra.insert("cpu_s".to_owned(), json!(usec as f64 / 1e6));
        job.extra.insert("cpu_s_from".to_owned(), json!("last reading"));
    }

    fn unplace_job_claims(&self, job_id: &str) {
        if let Ok(mut c) = self.memory_claims.lock() { c.unplace(job_id); }
        if let Ok(mut g) = self.grant_states.lock() { g.remove(job_id); }
        if let Ok(mut s) = self.cpu_samples.lock() { s.remove(job_id); }
    }

    /// Update live placement toggle switches on the active claim tracker / resource book.
    pub fn set_placement_toggle(&self, key: &str, enabled: bool) -> Result<(), FabError> {
        match key {
            "placement.memory_claims_used" => self.memory_claims.lock().map_err(|_| FabError::internal("memory claims lock poisoned"))?.policy.memory_claims_used = enabled,
            "placement.memory_claims" => self.memory_claims.lock().map_err(|_| FabError::internal("memory claims lock poisoned"))?.policy.memory_claims = enabled,
            "placement.scratch_family_prior" => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.scratch_family_prior = enabled,
            compiler_use::BASH_COLD_SCOPE => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.scratch_bash_cold_scoped_prior = enabled,
            "placement.memory_family_prior" => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.memory_family_prior = enabled,
            "placement.learned_memory" => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.learned_memory = enabled,
            "placement.learned_scratch" => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.learned_scratch = enabled,
            _ => {}
        }
        Ok(())
    }

    /// A live config.set of placement.memory_own_sampled_runs or placement.memory_own_headroom_pct (parse_memory_own).
    pub(crate) fn set_memory_own(&self, key: &str, value: u64) -> Result<(), FabError> {
        let mut book = self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?;
        if key == compiler_use::MEMORY_OWN_HEADROOM { book.policy.memory_own_headroom_pct = value; } else { book.policy.memory_own_sampled_runs = value as usize; }
        Ok(())
    }

    pub(crate) fn set_bash_cold_prior_kinds(&self, count: usize) -> Result<(), FabError> {
        self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?
            .policy.scratch_bash_cold_prior_kinds = count;
        Ok(())
    }

    /// Update live `placement.job_tmp_min_mb` floor on this engine.
    pub fn set_job_tmp_min_mb(&self, mb: u64) {
        self.job_tmp_min_mb.store(mb, Ordering::SeqCst);
    }

    pub fn set_disk_full_requeue(&self, enabled: bool) { self.disk_full_requeue.store(enabled, Ordering::SeqCst); }

    /// Expose live `jobmeter::Pool` waiting/refusal stats and non-lossless bound notice.
    pub fn jobmeter_stats(&self) -> Value {
        let w = self.attempt_pool.waiting();
        json!({ "waiting": w.depth, "oldest_age_s": w.oldest_age_s, "refused": w.refused, "lossless": w.lossless, "bound_note": w.bound_note })
    }

    /// The hot-disk placement flags this fabd runs now (fabd.json, then config.set), under their setting names: what the
    /// fabd-node pass reads after a restart before it lifts the boot fence (admin.dispatch reports it).
    pub fn effective_disk_policy(&self) -> Value {
        let dp = self.disk_policy.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.disk_policy.clone());
        json!({ "placement.disk_claims": dp.disk_claims, "placement.disk_claims_written": dp.disk_claims_written, "placement.learned_scratch": dp.learned_scratch })
    }

    /// Update live hot-disk placement flags (`placement.disk_claims`, `learned_scratch`, `disk_claims_written`).
    pub fn set_disk_policy_flag(&self, key: &str, enabled: bool) -> Result<(), FabError> {
        let mut dp = self.disk_policy.lock().map_err(|_| FabError::internal("disk policy lock poisoned"))?;
        match key {
            "placement.disk_claims" => dp.disk_claims = enabled,
            "placement.disk_claims_written" => dp.disk_claims_written = enabled,
            "placement.learned_scratch" => {
                dp.learned_scratch = enabled;
                self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.learned_scratch = enabled;
            }
            _ => {}
        }
        Ok(())
    }

    /// Feed `LOOKUP_SH` output into live `node_runner::NodeRunnerClaims` and the single durable disk-claim path.
    pub fn apply_lookup_output(&self, output: &str) -> Result<(String, BTreeMap<String, LookupObservation>), FabError> {
        let (boot, obs) = self.memory_claims.lock().map_err(|_| FabError::internal("memory claims lock poisoned"))?.apply_lookup_output(output)?;
        if let Ok(mut guard) = self.store.lock() {
            let mut updated = false;
            for item in obs.values().filter(|o| o.state == "running") {
                if let Some(job) = guard.snapshot_mut().jobs.get_mut(&item.key) {
                    if let Some(m) = item.memory_used_bytes { job.extra.insert("observed_memory_bytes".to_owned(), json!(m)); updated = true; }
                    if let (Some(w), Some(att)) = (item.written_bytes, job.current_attempt_id.clone()) {
                        updated |= Self::raise_disk_hw(job, &att, |hw| hw.total = hw.total.max(w));
                    }
                }
            }
            let mut completed = Vec::new();
            for item in obs.values() {
                let Some(resources) = &item.terminal_resources else { continue };
                let snap = guard.snapshot_mut();
                // Attempt ids survive retries. A job-keyed row is unambiguous only before its first retry.
                let attempt_id = snap.attempts.get(&item.key).map(|a| a.attempt_id.clone()).or_else(|| {
                    snap.jobs.get(&item.key).filter(|j| j.attempt_seq() == 1)?.current_attempt_id.clone()
                });
                let Some(attempt) = attempt_id.as_ref().and_then(|id| snap.attempts.get_mut(id)) else { continue };
                let Some(job) = snap.jobs.get_mut(&attempt.job_id) else { continue };
                if job.current_attempt_id.as_ref() != attempt_id.as_ref() || attempt.state == JobState::Cancelled { continue; }
                attempt.extra.insert("terminal_resources".into(), json!(resources));
                // The job record is what a restart keeps (book_sample, boot_book).
                job.extra.insert("terminal_resources".into(), json!(resources));
                updated = true;
                if matches!(job.state, JobState::Succeeded | JobState::Failed) && attempt.exit_code.is_some() {
                    if let Some((key, sample, true)) = Self::book_sample(&self.config, job) { completed.push((key, sample)); }
                }
            }
            if updated { guard.commit()?; }
            drop(guard);
            if !completed.is_empty() {
                let mut book = self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?;
                for (key, sample) in completed { book.learn_terminal(key, sample); }
            }
        }
        Ok((boot, obs))
    }

    /// job.incremental goes off for a kind of job at its first differing answer (crate::incremental::differs), now and, where
    /// fabd's policy file takes it, for every later start; the settings ledger row and fabd's log name both jobs.
    pub(crate) fn end_differing_incremental(snap: &mut StoreSnapshot, job_id: &str, config: &FabConfig) {
        use crate::incremental::{differs, without, SETTING};
        let Some((kind, other)) = snap.jobs.get(job_id).and_then(|job| differs(job, snap.jobs.values())) else { return };
        let held = snap.settings.get(SETTING).or_else(|| config.extra.get(SETTING));
        let Some(next) = without(held, kind) else { return };
        let why = format!("{job_id} and {other} ran one command on one tree, one of them compiled incrementally, and answered differently");
        eprintln!("fabd: {SETTING} is now {next}: {why}");
        if let Err(e) = crate::policy_file::write(config, SETTING, Some(&next), "fabd", &why, held) { eprintln!("fabd: {SETTING}: off until fabd restarts only: {}", e.message); }
        snap.settings.insert(SETTING.to_owned(), next);
    }

    /// Service config.set overrides last for this process only. After restart the daemon reads its startup
    /// policy again, including placement.reserves rendered by the fabd-node door from fabd_node.reserves.
    fn live_setting<'a>(&'a self, snap: &'a StoreSnapshot, key: &str) -> Option<&'a Value> {
        live_in(&self.config.extra, snap, key)
    }

    /// The percent of `host`'s threads an elastic grant leaves idle: its own placement.admit_idle_floor_pcts word, else
    /// placement.admit_idle_floor_pct.
    fn idle_floor_pct(&self, snap: &StoreSnapshot, host: &str) -> f64 {
        self.live_setting(snap, IDLE_FLOOR_PCTS).and_then(|v| parse_idle_floors(v).ok()).and_then(|floors| floors.get(host).copied())
            .map_or_else(|| self.live_or(snap, IDLE_FLOOR_PCT, self.config.admit_idle_floor_pct), f64::from)
    }

    /// A number config.set holds now (judged as it was set), else what fabd started with.
    fn live_or(&self, snap: &StoreSnapshot, key: &str, started: f64) -> f64 { snap.settings.get(key).and_then(Value::as_f64).unwrap_or(started) }

    /// Where the job of `needs` gets its tmp on `node` (crate::job_tmp), on the memory its admission read (`mem`). Never a
    /// refusal: what RAM does not hold goes to the job's scratch on disk.
    fn job_tmp_on(&self, store: &dyn FabStore, node: &NodeRecord, needs: &PlacementNeeds<'_>, sandboxed: bool, mem: Option<&admission_terms::MemOperands>, light: Option<&crate::light_node::Profile>) -> crate::job_tmp::JobTmp {
        use crate::job_tmp::{self, Ask, JobTmp, Learned, Room, Rules};
        let snap = store.snapshot();
        let never = if self.is_local_process_node(node) { Some("the node's executor mounts none") }
            else if !sandboxed || needs.tmp_ask.user_manager { Some("no sandbox mounts one for it") }
            else if needs.tmp_ask.filled { Some("an attempt of this job filled its RAM tmp") }
            else if needs.kind.tmp == job_kinds::Tmp::Disk { Some("its kind takes it on disk (job.kinds tmp)") } else { None };
        let hold_ms = self.live_setting(snap, job_tmp::FULL_HOLD_S).and_then(Value::as_u64).unwrap_or(job_tmp::DEFAULT_FULL_HOLD_S).saturating_mul(1000);
        // fail-open-allow: a poisoned book knows no kind, as an empty one: the job is sized as an unseen kind.
        let (learned, headroom_pct) = self.scratch_book.lock().map(|book| {
            let learned = needs.finish.and_then(|f| Some(book.tmp_learned(f.project, f.repo, f.kind?, now_ms(), hold_ms))).unwrap_or_default();
            (learned, book.policy.memory_own_headroom_pct)
        }).unwrap_or((Learned::default(), compiler_use::DEFAULT_MEMORY_OWN_HEADROOM_PCT));
        let rules = Rules::read(|k| self.live_setting(snap, k), self.job_tmp_min_mb.load(Ordering::SeqCst), headroom_pct);
        let held_mb = self.live_job_ids(snap).iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str()) && j.job_id != needs.exclude_key)
            .filter_map(|j| JobTmp::of(j, j.current_attempt_id.as_deref())).map(|t| t.ram_mb).sum();
        let free_bytes = mem.map(|m| self.memory_claims_now(snap, node).map_or(0, |c| c.tmp_room_bytes(&node.host, needs.exclude_key, m.need, m.effective_avail, m.slice_budget, m.floor)));
        let own_limit = needs.tmp_ask.isolated_memory_bytes.filter(|&b| b > 0);
        let limit_bytes = own_limit.into_iter().chain(light.map(|p| p.job_memory_max_bytes)).min();
        job_tmp::choose(&rules,
            &Ask { stated_bytes: needs.tmp_ask.scratch_ask_bytes, grant_bytes: needs.mem_ask.max(needs.mem_need), learned, never },
            &Room { declared_mb: declared_tmp_tmpfs_mb(node), ram_bytes: node.memory_total_bytes, held_mb, free_bytes, limit_bytes })
    }

    /// Whether this ask's pin binds hard (pin_binds_hard, placement.verb_pin_is_preference live): every placement reader
    /// of a pin's strictness reads it here, so a verb pin is one preference everywhere.
    pub fn pin_hard(&self, snap: &StoreSnapshot, strict: bool, extra: &BTreeMap<String, Value>) -> bool {
        pin_binds_hard(strict, extra, verb_pin_soft(&snap.settings, Some(&self.config.extra)))
    }

    /// When the newest live job on `host` (other than `exclude_key`) started: its attempt's start, or `now` for one
    /// dispatched with no attempt yet.
    fn newest_start_ms(&self, snap: &StoreSnapshot, host: &str, exclude_key: &str, now: u64) -> Option<u64> {
        let live = self.live_job_ids(snap);
        live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
                && matches!(j.state, JobState::Dispatched | JobState::Running))
            .filter_map(|j| match j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)) {
                Some(a) => Some(a.started_ms),
                None => (j.state == JobState::Dispatched).then_some(now),
            })
            .max()
    }

    /// placement.admit_io_pressure_max_pct as it stands now: the value config.set wrote (validated 0..=100 there), else
    /// the bar this fabd started with. capacity.read reports the same value (server.rs), so the bar a reader sees is the
    /// bar placement, claim stretch and resize refuse at.
    fn stall_bar(&self, snap: &StoreSnapshot) -> f64 {
        self.live_setting(snap, "placement.admit_io_pressure_max_pct").and_then(Value::as_f64)
            .filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
            .unwrap_or(self.config.admit_io_pressure_max_pct)
    }

    /// Per node, the scratch a job of `key` whose `target` is a warm slot needs there when the slot its lease takes (`next_slots`) nets it under the any-node figure `cold` (ScratchBook::scratch_need_on); a node not in the map pays `cold`.
    fn scratch_by_host(&self, snap: &StoreSnapshot, job_id: &str, key: &KindKey, target: &CargoTarget, ask: u64, cold: u64) -> BTreeMap<String, WarmNeed> {
        let setting = |k: &str| self.live_setting(snap, k);
        let on = setting("placement.leased_slot_net_of_existing").and_then(Value::as_bool).unwrap_or(true);
        let read_idle = setting(SLOT_IDLE_PROBE).and_then(Value::as_bool).unwrap_or(DEFAULT_SLOT_IDLE_PROBE);
        let CargoTarget::Warm { slot_max_gb, repo_key, .. } = target else { return BTreeMap::new() };
        if !on { return BTreeMap::new(); }
        let fresh_ms = setting("placement.leased_slot_fresh_s").and_then(Value::as_u64).unwrap_or(DEFAULT_LEASED_SLOT_FRESH_S).saturating_mul(1000);
        let gc_timeout_ms = setting("node.gc_timeout_s").and_then(Value::as_u64).unwrap_or(DEFAULT_NODE_GC_TIMEOUT_S).saturating_mul(1000);
        let Ok(book) = self.scratch_book.lock() else { return BTreeMap::new() };
        let now = now_ms();
        snap.nodes.iter().filter_map(|(host, node)| {
                let mark = |k: &str| node.extra.get(k).and_then(Value::as_u64).unwrap_or(0);
                let (gc_started, gc_ended) = (mark("gc_started_ms"), mark("gc_ended_ms"));
                if gc_started > gc_ended { return None; }
                let not_before = gc_ended.max(self.started_ms.saturating_add(gc_timeout_ms));
                let idle = read_idle.then(|| crate::probe::SlotNow::of(node)).flatten().filter(|s| s.at_ms > gc_ended)
                    .and_then(|s| Some(compiler_use::IdleSlots { at_ms: s.at_ms, bytes: s.idle?.iter()
                        .filter_map(|(name, &bytes)| Some((name.strip_prefix(repo_key.as_str())?.strip_prefix('.')?.parse().ok()?, bytes))).collect() }));
                let slots = self.next_slots(snap, job_id, key, host, node_runner::warm_slots_on(&self.config, host, *slot_max_gb, node.disk_total_bytes), idle.as_ref())?;
                Some((host.clone(), book.scratch_need_on(key, host, &slots, ask, cold, now, fresh_ms, not_before, idle.as_ref())?))
            })
            .collect()
    }

    /// The hot disk queued `job` needs to start on `host`, as its own placement reads it (`PlacementNeeds::on_host`).
    fn scratch_need_on(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str) -> u64 {
        let ask = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes);
        let cold = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes).max(job.scratch_bytes);
        self.scratch_by_host(snap, &job.job_id, &Self::slot_key(job), &CargoTarget::for_job(job), ask, Self::cold_build(job)).get(host).map_or(cold, |w| w.need)
    }

    /// A recorded job's `ScratchNeed::cold_build`.
    fn cold_build(job: &JobRecord) -> u64 {
        let read = |k: &str| job.extra.get(k).and_then(Value::as_u64);
        read(COLD_BUILD_KEY).unwrap_or(0).max(read("scratch_need_bytes").unwrap_or(0)).max(job.scratch_bytes)
    }

    fn net_rule(&self, snap: &StoreSnapshot) -> Option<compiler_use::NetRule> {
        compiler_use::NetRule::read(|k| self.live_setting(snap, k))
    }

    /// The warm slots the next lease of `key`'s repo on `host` may take, of the `cap` there: those the runner chooses among where the node's reading of its idle slots shows one is left for it (slot_pick::surely_warm), else the lowest that no live job of the repo holds.
    fn next_slots(&self, snap: &StoreSnapshot, job_id: &str, key: &KindKey, host: &str, cap: u64, idle: Option<&compiler_use::IdleSlots>) -> Option<Vec<u64>> {
        let (mut held, mut unread) = (BTreeSet::new(), 0usize);
        let spills_known = self.live_setting(snap, SPILL_FREES_SLOT).and_then(Value::as_bool).unwrap_or(false);
        let live = self.live_job_ids(snap);
        for j in live.iter(snap).filter(|j| j.job_id != job_id && j.project == key.project && j.repo == key.repo
            && j.assigned_host.as_deref() == Some(host)) {
            let CargoTarget::Warm { repo_key, .. } = CargoTarget::for_job(j) else { continue };
            let current = j.current_attempt_id.as_deref();
            let reading = j.extra.get("disk_reading").and_then(|v| serde_json::from_value::<DiskReading>(v.clone()).ok()).filter(|r| current == Some(r.attempt.as_str()));
            let elsewhere = reading.as_ref().is_some_and(|r| r.obs.target_kind != "slot");
            if spills_known && ScratchVolume::target_of_attempt(j, current).is_some_and(|t| !t.may_hold_hot_slot(elsewhere)) { continue; }
            match reading.filter(|r| r.obs.target_kind == "slot").and_then(|r| slot_index(r.obs.target.as_deref()?, &repo_key)) {
                Some(index) => { held.insert(index); }
                None => unread += 1,
            }
        }
        let mut free: Vec<u64> = (0..cap).filter(|i| !held.contains(i)).collect();
        if let Some(warm) = idle.zip(self.warm_pick_pct(snap)).and_then(|(idle, pct)| slot_pick::surely_warm(&free, unread, idle, pct)) { return Some(warm); }
        free.truncate(unread + 1);
        (free.len() == unread + 1).then_some(free)
    }

    /// One charge for placement, refusals and GC preview: the claim (`disk_claim_of`) and what placement charges of it
    /// (`unpaid`, placement.disk_claim_credits_written), both moved to what the job is read to grow to
    /// (`growth_charge`, placement.disk_claim_measured): up at once for a job that outgrew its claim, by no more than
    /// node.expected_disk_gb, down once its readings settle, the difference in `given_up`.
    fn charged_disk(&self, snap: &StoreSnapshot, job: &JobRecord, slots: Option<&crate::probe::SlotNow>, now: u64) -> DiskClaim {
        let credit_leases = self.credits_leases(snap);
        let lease = Self::lease_of(job).filter(|l| credit_leases || !l.no_terms);
        let mut c = Self::disk_claim_of(job, lease.as_ref(), slots);
        c.unpaid = c.claim;
        let mut written = 0;
        if self.live_setting(snap, CREDITS_WRITTEN).and_then(Value::as_bool).unwrap_or(DEFAULT_CREDITS_WRITTEN) {
            let df_at = job.assigned_host.as_deref().and_then(|h| snap.nodes.get(h)).and_then(crate::probe::SlotNow::of).map(|s| s.at_ms);
            c.unpaid = self.unpaid_disk(job, &c, lease.as_ref(), credit_leases, self.net_rule(snap), df_at, now);
            written = self.fresh_room(job, df_at, now).saturating_add(match (&lease, c.slot_now) { (Some(l), Some(held)) => held.saturating_sub(l.lease_bytes), _ => 0 });
        }
        if job.state == JobState::Running && self.live_setting(snap, MEASURED_CLAIM).and_then(Value::as_bool).unwrap_or(DEFAULT_MEASURED_CLAIM) {
            if let Some((most, settled)) = self.growth_charge(snap, job, now) {
                if written > 0 && c.unpaid == 0 {
                    c.unpaid = most.saturating_sub(written).min(self.expected_disk_bytes());
                    c.claim = c.claim.max(written.saturating_add(c.unpaid));
                } else if settled {
                    let unpaid = c.unpaid.min(most.saturating_sub(written));
                    c.given_up = c.unpaid - unpaid;
                    (c.claim, c.unpaid) = (c.claim.min(most), unpaid);
                }
            }
        }
        c
    }

    fn expected_disk_bytes(&self) -> u64 {
        self.disk_policy.lock().map(|g| g.expected_disk_gb).unwrap_or(self.config.disk_policy.expected_disk_gb).saturating_mul(crate::BYTES_PER_GIB)
    }

    /// The lease the sweep recorded for `job`'s current attempt.
    fn lease_of(job: &JobRecord) -> Option<SlotLease> {
        job.extra.get(SLOT_LEASE_KEY).and_then(|v| serde_json::from_value::<SlotLease>(v.clone()).ok())
            .filter(|l| job.current_attempt_id.as_deref() == Some(l.attempt.as_str()))
    }

    fn credits_leases(&self, snap: &StoreSnapshot) -> bool {
        self.live_setting(snap, CREDITS_LEASES).and_then(Value::as_bool).unwrap_or(DEFAULT_CREDITS_LEASES)
    }

    /// What a live job still needs of the hot disk (placement.disk_claim_credits_written): its basis less what it
    /// already wrote, never under 0 and never over its claim.
    #[allow(clippy::too_many_arguments)]
    fn unpaid_disk(&self, job: &JobRecord, c: &DiskClaim, lease: Option<&SlotLease>, credit_leases: bool, net: Option<compiler_use::NetRule>, df_at: Option<u64>, now: u64) -> u64 {
        let room = self.fresh_room(job, df_at, now);
        let written = room.saturating_add(c.slot_now.unwrap_or(0));
        let target = if lease.is_some() { ScratchTarget::LeasedSlot } else { ScratchTarget::ColdRoom };
        // A room's p90 is of what runs held at their end: raised as the claim is (NetRule::margin_pct).
        let p90 = self.scratch_book.lock().ok().and_then(|book| book.kind_p90(&Self::kind_key(job), target))
            .map(|p| net.filter(|_| target == ScratchTarget::ColdRoom).map_or(p, |r| r.raised(p)));
        let ask = (job.extra.get("scratch_explicit").and_then(Value::as_bool) == Some(true))
            .then(|| job.extra.get("scratch_ask_bytes").and_then(Value::as_u64)).flatten().filter(|&a| a > 0);
        let basis = match p90 {
            Some(p) => p.max(ask.unwrap_or(0)),
            None => match lease {
                // The claim is already net of the slot as leased (disk_claim_of): nothing written is netted twice. A stated ask
                // that holds the claim up is not net: it is all the job may hold, its slot included, as with a p90 above.
                Some(l) => {
                    let grown = c.slot_now.map_or(0, |held| held.saturating_sub(l.lease_bytes));
                    let left = |claim: u64| claim.saturating_sub(room.saturating_add(grown));
                    return match (ask, c.slot_now) {
                        _ if !credit_leases => c.claim,
                        (Some(ask), Some(held)) => left(l.terms.need(0, l.cold, l.lease_bytes, held)).max(ask.saturating_sub(written)).min(c.claim),
                        _ => left(c.claim),
                    };
                }
                None => c.claim,
            },
        };
        basis.saturating_sub(written).min(c.claim)
    }

    /// The room of `job`'s current attempt that the free space sampled at `df_at` already lacks (`room_written`).
    fn fresh_room(&self, job: &JobRecord, df_at: Option<u64>, now: u64) -> u64 {
        job.extra.get("disk_reading").and_then(|v| serde_json::from_value::<DiskReading>(v.clone()).ok())
            .filter(|r| job.current_attempt_id.as_deref() == Some(r.attempt.as_str()))
            .map_or(0, |r| self.room_written(&r, df_at, now))
    }

    /// The room bytes the free space sampled at `df_at` already lacks: the newest reading in hand before that sample.
    /// While a newer one waits for the next sample, the smaller of the two, so what the job freed since is charged
    /// again.
    fn room_written(&self, r: &DiskReading, df_at: Option<u64>, now: u64) -> u64 {
        let fresh_ms = self.config.disk_written_fresh_s.saturating_mul(1000);
        let counts = |s: &RoomReading| s.precedes(df_at) && df_at.is_some_and(|df| df <= now)
            && now.checked_sub(s.at_ms).is_some_and(|age| age <= fresh_ms);
        let newest = r.room();
        if counts(&newest) { return newest.room_bytes; }
        r.before.filter(counts).map_or(0, |b| b.room_bytes.min(newest.room_bytes))
    }

    /// The most a running job is taken to write in all: the most its room and its slot's growth were read to hold,
    /// times placement.disk_claim_growth (by no more than placement.disk_claim_growth_max_gb), plus its cores' share of
    /// node.min_free_gb, whatever it was placed on (its kind, its family, the unseen floor or its ask). Whether that
    /// may lower its charge: its node has read it over placement.disk_claim_settle_s, and it runs no docker, whose own
    /// store no reading counts.
    fn growth_charge(&self, snap: &StoreSnapshot, job: &JobRecord, now: u64) -> Option<(u64, bool)> {
        let id = job.current_attempt_id.as_ref()?;
        let attempt = snap.attempts.get(id)?;
        if attempt.state != JobState::Running || attempt.job_id != job.job_id || attempt.attempt_id != *id
            || job.assigned_host.as_ref() != Some(&attempt.host) || attempt.finished_ms.is_some() { return None; }
        let reading: DiskReading = serde_json::from_value(job.extra.get("disk_reading")?.clone()).ok()?;
        let hw: DiskHighWater = serde_json::from_value(job.extra.get("disk_hw")?.clone()).ok()?;
        if reading.attempt != *id || hw.attempt != *id { return None; }
        let obs = &reading.obs;
        let most = match (obs.target_kind.as_str(), obs.target_bytes, obs.lease_bytes) {
            ("room", None, None) if obs.target.is_none() => hw.room,
            ("other", Some(_), None) => hw.total,
            ("slot", Some(_), Some(_)) => hw.room.saturating_add(hw.growth?),
            _ => return None,
        };
        let since = job.extra.get("disk_peak_since_ms")?.as_u64()?;
        let settle = self.live_setting(snap, CLAIM_SETTLE).and_then(Value::as_u64).unwrap_or(DEFAULT_CLAIM_SETTLE_S);
        if most == 0 || since < attempt.started_ms || now.checked_sub(reading.at_ms)? > self.config.disk_written_fresh_s.saturating_mul(1000) { return None; }
        let growth = self.live_setting(snap, CLAIM_GROWTH).and_then(Value::as_f64).unwrap_or(DEFAULT_CLAIM_GROWTH);
        let cores = snap.nodes.get(&attempt.host)?.total_cores;
        if cores == 0 || job.allocated_cores == 0 { return None; }
        let share = self.config.node_min_free_gb.saturating_mul(crate::BYTES_PER_GIB)
            .saturating_mul(u64::from(job.allocated_cores)).div_ceil(u64::from(cores));
        let settled = reading.at_ms.checked_sub(since)? >= settle.saturating_mul(1000) && job.extra.get("docker").and_then(Value::as_bool) != Some(true);
        let cap = self.live_setting(snap, CLAIM_GROWTH_MAX_GB).and_then(Value::as_u64).filter(|&gb| gb > 0).map_or(u64::MAX, |gb| gb.saturating_mul(crate::BYTES_PER_GIB));
        let grown = ((most as f64 * growth).ceil() as u64).min(most.saturating_add(cap));
        Some((grown.saturating_add(share), settled))
    }

    fn disk_claim_of(job: &JobRecord, lease: Option<&SlotLease>, slot_now: Option<&crate::probe::SlotNow>) -> DiskClaim {
        let current = job.current_attempt_id.as_deref();
        let hw = job.extra.get("disk_hw").and_then(|v| serde_json::from_value::<DiskHighWater>(v.clone()).ok())
            .filter(|h| current == Some(h.attempt.as_str()));
        let held = lease.and(current).and_then(|att| slot_now?.slots.get(att).copied());
        let claim = match (lease, held) {
            (Some(l), Some(now)) => l.terms.need(l.ask, l.cold, l.lease_bytes, now),
            (Some(l), None) if slot_now.is_some() => l.cold.max(job.scratch_bytes),
            _ => Self::cold_room_claim(job).unwrap_or(job.scratch_bytes),
        };
        DiskClaim { claim, high_water: hw.map(|h| h.total), slot_now: held, unpaid: claim, given_up: 0 }
    }

    /// The cold figure of a job placed over a warm slot (`scratch_slot_net`) that its node reads building in its own room
    /// (_ct_lease found none, or the checkout's times could not be set): past its need there, it is the build from nothing.
    fn cold_room_claim(job: &JobRecord) -> Option<u64> {
        let cold = job.extra.get("scratch_slot_net")?.get("cold_bytes")?.as_u64()?;
        let r: DiskReading = serde_json::from_value(job.extra.get("disk_reading")?.clone()).ok()?;
        (job.current_attempt_id.as_deref() == Some(r.attempt.as_str()) && r.obs.target_kind == "room" && r.obs.room_bytes > job.scratch_bytes)
            .then(|| cold.max(job.scratch_bytes))
    }

    /// Record a running attempt's hot-disk reading as the node sampled it (`disk_reading`) and raise its high water
    /// (`disk_hw`): never deducted from the claim; a settled peak may bound an estimate. True when the
    /// record changed. The sample's own time (now less its age) is kept, never restamped: a cached reading that has not
    /// moved is no new sample. Two rounds can overlap, so an older sample applied later still raises the high water but
    /// never replaces the newer timed reading. `df_at`: the node's last free-space sample. The reading this one replaces is
    /// kept beside it when that sample already shows its bytes (`DiskReading::before`), else the one kept before stays.
    fn record_disk_reading(job: &mut JobRecord, attempt: &str, obs: &DiskObservation, df_at: Option<u64>, now: u64) -> bool {
        let at_ms = now.saturating_sub(obs.age_s.saturating_mul(1000));
        let cur = job.extra.get("disk_reading").and_then(|v| serde_json::from_value::<DiskReading>(v.clone()).ok());
        let current = cur.filter(|c| c.attempt == attempt);
        if let Some(c) = &current {
            // The same sample read again (its age moved with the clock, to the second): nothing new.
            if c.obs.room_bytes == obs.room_bytes && c.obs.target_bytes == obs.target_bytes && c.at_ms.abs_diff(at_ms) < 2_000 { return false; }
            if c.at_ms > at_ms {
                return Self::raise_disk_hw(job, attempt, |hw| Self::raise_disk_hw_observation(hw, obs));
            }
        }
        // An untimed lookup may raise the peak but cannot start the settle clock. A retry starts over.
        if current.is_none() || !job.extra.contains_key("disk_peak_since_ms") {
            job.extra.insert("disk_peak_since_ms".into(), json!(at_ms));
        }
        let before = current.and_then(|c| Some(c.room()).filter(|r| r.precedes(df_at)).or(c.before));
        job.extra.insert("disk_reading".to_owned(), json!(DiskReading { attempt: attempt.to_owned(), at_ms, received_ms: Some(now_ms()), obs: obs.clone(), before }));
        Self::raise_disk_hw(job, attempt, |hw| Self::raise_disk_hw_observation(hw, obs));
        true
    }

    fn raise_disk_hw_observation(hw: &mut DiskHighWater, obs: &DiskObservation) {
        hw.room = hw.room.max(obs.room_bytes);
        if obs.target_kind == "slot" { hw.growth = hw.growth.max(obs.target_bytes.zip(obs.lease_bytes).map(|(t, l)| t.saturating_sub(l))); }
        hw.total = hw.total.max(obs.total());
    }

    /// Raise `attempt`'s high water on its job (`disk_hw`, started over for a new attempt); true when it changed.
    fn raise_disk_hw(job: &mut JobRecord, attempt: &str, raise: impl FnOnce(&mut DiskHighWater)) -> bool {
        let old = job.extra.get("disk_hw").and_then(|v| serde_json::from_value::<DiskHighWater>(v.clone()).ok()).filter(|h| h.attempt == attempt);
        let mut hw = old.clone().unwrap_or_else(|| DiskHighWater { attempt: attempt.to_owned(), ..DiskHighWater::default() });
        raise(&mut hw);
        if old.as_ref() == Some(&hw) { return false; }
        job.extra.insert("disk_hw".to_owned(), json!(hw));
        true
    }

    /// A running job's warm-slot terms once its node has read the slot its lease took (`slot_lease`): the bytes that
    /// slot held as the job took it (measured under the lease before the payload starts, node_runner _ct_lease), and
    /// its kind's room, growth and own slot there (`ScratchBook::slot_terms`), with its cold figure and ask. Placement
    /// judged it by the slot it expected this lease to take (`scratch_by_host`); the lease is the fact. `disk_claim_of`
    /// credits these terms only against the slot as the node probe reads it now. Once per attempt. When the book has no
    /// warm figure for its kind or its family, its placed claim is a build from nothing, slot included, so what the
    /// slot does not hold of it is all it may still write; none with that off. True when it changed.
    fn record_slot_lease(&self, job: &mut JobRecord, attempt: &str, obs: &DiskObservation, credit_leases: bool) -> bool {
        let Some(lease_bytes) = obs.lease_bytes.filter(|_| obs.target_kind == "slot") else { return false };
        if job.extra.get(SLOT_LEASE_KEY).and_then(|n| n.get("attempt")).and_then(Value::as_str) == Some(attempt) { return false; }
        let Some(host) = job.assigned_host.clone() else { return false };
        let need = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes);
        let cold = Self::cold_build(job);
        let ask = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64).unwrap_or(0);
        let key = Self::slot_key(job);
        let known = self.scratch_book.lock().ok().and_then(|b| b.slot_terms(&key, &host));
        let no_terms = known.is_none();
        if no_terms && !credit_leases { return false; }
        let terms = known.unwrap_or(compiler_use::SlotTerms { room: 0, growth: cold.saturating_sub(lease_bytes).min(need), full: 0 });
        job.extra.insert(SLOT_LEASE_KEY.to_owned(), json!(SlotLease { attempt: attempt.to_owned(), lease_bytes, terms, cold, ask, no_terms }));
        true
    }

    /// The node's slot reading placement credits leases against (`probe::SlotNow::of`: the same probe answer as the
    /// free space it judges), none when placement.leased_slot_net_of_existing is off (the rollback: every lease claims as
    /// placed).
    fn slot_now_on(&self, snap: &StoreSnapshot, host: &str) -> Option<crate::probe::SlotNow> {
        let on = self.live_setting(snap, "placement.leased_slot_net_of_existing").and_then(Value::as_bool).unwrap_or(true);
        if !on { return None; }
        // An empty set of verified slots grants no lease credit. Reserve None for explicit rollback.
        Some(snap.nodes.get(host).and_then(crate::probe::SlotNow::of).unwrap_or_default())
    }

    /// A placed job's disk claim is its need on the node chosen (scratch_by_host), recorded with what it nets.
    /// The arm a spilled attempt's Cargo target takes (SpillTarget), decided once at placement and stamped on the attempt.
    /// Land work (`job_class` not bulk: the land queue's gates, pre-gates and train) with a warm target keeps one: in
    /// place on the hot store when its repo's slot there holds bytes (`slot`, scratch_by_host) and the hot store's spare
    /// past its keep and claims (`hot_spare`) holds the slot's growth as the scratch book learned it, else a slot on the
    /// overflow volume. Any other job may take a slot that stands idle (SpillTarget::Idle, placement.spill_idle_warm). With no
    /// `slot` credited (a gc pass runs, or a holder is not read yet) it may take in place a
    /// slot holding job.target_slot_closest_min_pct of the kind's own, and the runner reads each slot under its lease.
    fn spill_target(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str, hot_spare: Option<u64>, slot: Option<&WarmNeed>) -> SpillTarget {
        if !matches!(CargoTarget::for_job(job), CargoTarget::Warm { .. }) { return SpillTarget::Cold; }
        let terms = || self.scratch_book.lock().ok()?.slot_terms(&Self::slot_key(job), host);
        if self.job_class(job) == "bulk" {
            if !self.live_setting(snap, SPILL_IDLE_WARM).and_then(Value::as_bool).unwrap_or(DEFAULT_SPILL_IDLE_WARM) { return SpillTarget::Cold; }
            let in_place = hot_spare.zip(terms()).and_then(|(spare, t)| {
                let held = slot.map(|w| w.held).filter(|&h| h > 0).unwrap_or_else(|| (t.full.saturating_mul(node_runner::slot_closest_min_pct(&self.config)) / 100).max(1));
                let hot_bytes = t.slot_bytes(held, held);
                (hot_bytes <= spare).then_some(SpillTarget::Idle { hot_bytes, held })
            });
            return in_place.unwrap_or(SpillTarget::Idle { hot_bytes: 0, held: 0 });
        }
        let wait_s = self.live_setting(snap, SPILL_WARM_WAIT_S).and_then(Value::as_u64).unwrap_or(DEFAULT_SPILL_WARM_WAIT_S);
        let Some(hot_spare) = hot_spare else { return SpillTarget::Overflow { wait_s }; };
        // In place the hot store pays the slot's growth or its refill to full, whichever is more (SlotTerms::need's rule):
        // a trim that left 5 of a 20 GiB target needs 15 GiB there, not its last run's growth.
        let held = slot.map(|w| w.held).filter(|&h| h > 0);
        let terms = held.and_then(|_| terms());
        match (terms, held) {
            (Some(t), Some(held)) if t.slot_bytes(held, held) <= hot_spare => SpillTarget::InPlace { hot_bytes: t.slot_bytes(held, held), wait_s, held },
            _ => SpillTarget::Overflow { wait_s },
        }
    }

    /// Add the spilled target's arm to the job's placement note (SpillTarget::words); a job with no warm target says none.
    fn note_spill_target(job: &mut JobRecord, target: SpillTarget, slot: Option<WarmNeed>) {
        if !matches!(CargoTarget::for_job(job), CargoTarget::Warm { .. }) { return; }
        let words = target.words(slot);
        let note = match job.extra.get("placement_note").and_then(Value::as_str).filter(|n| !n.is_empty()) { Some(n) => format!("{n}; {words}"), None => words };
        job.extra.insert("placement_note".to_owned(), json!(note));
    }

    fn claim_scratch_on(job: &mut JobRecord, host: &str, by_host: &BTreeMap<String, WarmNeed>) {
        let cold = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes).max(job.scratch_bytes);
        match by_host.get(host) {
            Some(&WarmNeed { need, slot, held }) => {
                let cold_build = Self::cold_build(job);
                job.scratch_bytes = need;
                job.extra.insert("scratch_slot_net".to_owned(), json!({ "host": host, "need_bytes": need, "cold_bytes": cold_build, "credit_bytes": held, "slot": slot }));
            }
            None => { job.scratch_bytes = cold; job.extra.remove("scratch_slot_net"); }
        }
    }

    fn resource_sample(config: &FabConfig, job: &JobRecord, memory_bytes: Option<u64>, scratch_bytes: Option<u64>,
        scratch_target: Option<ScratchTarget>, unmetered: bool, terminal: bool) -> (KindKey, Sample) {
        let effective = job.extra.get("compiler_use").and_then(Value::as_str).and_then(|s| CompilerUse::parse(s).ok());
        let compiler_use = effective.filter(|cu| *cu == CompilerUse::Rust
            || (terminal && job.extra.get("compiler_use_requested").and_then(Value::as_str) == Some("none")));
        // Every memory figure a run's records carry is sampled (node_runner `_fab_resources`, LOOKUP_SH `memused-v1`): a lower
        // bound, never its peak. Only a whole peak given to report_job_resources says otherwise.
        (Self::book_key(job), Sample { job_id: job.job_id.clone(), memory_bytes, memory_sampled: true, scratch_bytes, scratch_peak: false, compiler_use, scratch_target, unmetered,
            slot_use: None, tmp: None, host: job.assigned_host.clone().unwrap_or_default(), land: Self::land_work_under(config, job), cargo: None })
    }

    pub(crate) fn write_policy(&self, snap: &StoreSnapshot) -> crate::write_rate::Policy {
        crate::write_rate::Policy::read(&self.config, snap)
    }

    fn submit_kind(req: &SubmitRequest) -> KindKey {
        let kind = kind_identity::kind_id(&req.repo, req.kind.as_deref(), req.land_priority && req.extra.contains_key("land"), &req.command);
        let named = req.extra.get("family").and_then(Value::as_str);
        let tests = crate::reds_first::tests_of(named.map(str::to_owned).or_else(|| kind_identity::family_of(&req.command)).as_deref(), &req.command);
        let family = named.map(str::to_owned).or_else(|| crate::programs::family(&req.command));
        KindKey { project: req.project.clone(), repo: req.repo.clone(), kind, family, tests }
    }

    pub(crate) fn kind_key(job: &JobRecord) -> KindKey {
        let kind = job.extra.get(KIND_ID_KEY).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
            let word = job.extra.get("kind").and_then(Value::as_str);
            kind_identity::kind_id(&job.repo, word, job.land_priority && job.extra.contains_key("land"), &job.command)
        });
        let family = job.extra.get("family").and_then(Value::as_str).map(str::to_owned).or_else(|| crate::programs::family(&job.command));
        let tests = job.extra.get(TESTS_KEY).and_then(Value::as_str).map(str::to_owned);
        KindKey { project: job.project.clone(), repo: job.repo.clone(), kind, family, tests }
    }

    /// A recorded job's key for its warm-slot terms: the program family its scratch prior was read by (`scratch_key`).
    fn slot_key(job: &JobRecord) -> KindKey {
        let mut key = Self::kind_key(job);
        if let Some(f) = job.extra.get("scratch_program_family").and_then(Value::as_str) { key.family = Some(f.to_owned()); }
        key
    }

    fn book_key(job: &JobRecord) -> KindKey {
        let mut key = Self::kind_key(job);
        if key.family.as_deref().is_none_or(|f| crate::programs::derived_family(f, &job.command)) {
            if let Some(p) = Programs::of(&job.command).primary() { key.family = Some(p.to_owned()); }
        }
        key
    }

    /// The key a submit's scratch prior is read by: of the programs it runs (programs.rs), the one the book says needs the most disk, else the one its own run will be filed under (book_key).
    fn scratch_key(&self, key: &KindKey, command: &[String], explicit_family: bool) -> KindKey {
        let mut scratch = key.clone();
        if explicit_family { return scratch; }
        let programs = Programs::of(command);
        let most = self.scratch_book.lock().ok().and_then(|book| programs.names.iter()
            .filter_map(|f| Some((book.family_peak(f, Metric::ScratchBytes, ScratchTarget::ColdRoom)?.0, f)))
            .max_by_key(|(bytes, _)| *bytes).map(|(_, f)| f.clone()));
        let seeded = || key.family.as_deref().is_some_and(crate::programs::is_interpreter) && self.scratch_book.lock().ok()
            .is_some_and(|book| book.family_peak(key.family.as_deref().unwrap_or_default(), Metric::ScratchBytes, ScratchTarget::ColdRoom).is_some());
        if let Some(family) = most.or_else(|| if seeded() { None } else { programs.primary().map(str::to_owned) }) { scratch.family = Some(family); }
        scratch
    }

    /// A job's scratch need through the book (submit, and a boot's rebook_queued): its kind's learned end use, else its
    /// program family's prior, when past its ask; a kind with no figure at all pays node.expected_disk_gb
    /// (placement.scratch_unseen_floor), never only its ask; placement.learned_scratch off charges the ask. An ask the
    /// submitter stated (`explicit`) stands over the family prior and the unseen floor (SCRATCH_ASK_STANDS). An ask it did
    /// not state is charged by builds from nothing first (`ScratchBook::net_scratch`, placement.scratch_net_percentile). No
    /// ask, stated or not, stands over what placement.learned_claim_runs such runs of its own kind wrote, raised by the
    /// margin: a job that needs more runs under another kind.
    fn scratch_need_for(&self, key: &KindKey, ask: u64, cu: CompilerUse, explicit: bool) -> Result<ScratchNeed, FabError> {
        let learned_scratch_on = self.disk_policy.lock().map(|g| g.learned_scratch).unwrap_or(self.config.learned_scratch);
        let (floor_on, ask_stands, net) = self.store.lock().ok().map(|g| {
            let on = |k: &str, default: bool| self.live_setting(g.snapshot(), k).and_then(Value::as_bool).unwrap_or(default);
            (on(SCRATCH_UNSEEN_FLOOR, DEFAULT_SCRATCH_UNSEEN_FLOOR), on(SCRATCH_ASK_STANDS, DEFAULT_SCRATCH_ASK_STANDS), self.net_rule(g.snapshot()))
        }).unwrap_or((DEFAULT_SCRATCH_UNSEEN_FLOOR, DEFAULT_SCRATCH_ASK_STANDS, Some(compiler_use::NetRule::default())));
        let stands = explicit && ask > 0 && ask_stands;
        let (admission, known, learned) = {
            let book = self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?;
            (book.admission_scratch(key, ask, cu, !stands), book.knows_scratch(key, cu),
                net.filter(|_| learned_scratch_on).and_then(|rule| book.net_scratch(key, cu, &rule))
                    .filter(|n| !stands || matches!(n, compiler_use::NetScratch::Kind { proven: true, .. })))
        };
        // Only runs whose room was read while they ran prove that: one that cleans up ends holding little.
        let ask = match learned { Some(compiler_use::NetScratch::Kind { bytes, proven: true }) => ask.min(bytes), _ => ask };
        let unseen_floor = (learned_scratch_on && !known && floor_on && !stands)
            .then(|| self.disk_policy.lock().map(|g| g.expected_disk_gb).unwrap_or(self.config.disk_policy.expected_disk_gb).saturating_mul(crate::BYTES_PER_GIB))
            .filter(|&floor| floor > ask);
        let (need, family, unseen) = if !learned_scratch_on {
            (ask, None, false)
        } else if let Some(obs) = admission.need.filter(|&l| l > ask) {
            (obs, admission.family, false)
        } else if let Some(floor) = unseen_floor {
            (floor, None, true)
        } else {
            (ask, None, false)
        };
        Ok(match learned {
            None => ScratchNeed { ask, need, family, unseen, cold_build: need },
            // Its own builds from nothing say what it writes.
            Some(compiler_use::NetScratch::Kind { bytes, proven }) => ScratchNeed { ask, need: if proven { bytes.max(ask) } else { need.max(bytes) }, family: None, unseen: false, cold_build: need.max(bytes) },
            Some(compiler_use::NetScratch::Prior { bytes, of }) =>
                ScratchNeed { ask, need: bytes.max(ask), family: (bytes > ask).then_some(of), unseen: false, cold_build: need.max(bytes) },
        })
    }

    fn slot_bound_for(&self, project: &str) -> Result<crate::compiler_use::SlotMaxBound, FabError> {
        let guard = self.lock_store()?;
        let doc = crate::project_config::in_force(guard.snapshot().projects.get(project));
        Ok(crate::compiler_use::project_slot_max_gb(doc.as_ref(), self.config.target_slot_max_gb))
    }

    /// Where a job's disk claim came from, as its record and a disk refusal name it.
    fn claim_source(need: &ScratchNeed, ask: u64) -> String {
        if let Some(fam) = &need.family { format!("family p90 {fam}") } else if need.unseen { "unseen kind: node.expected_disk_gb".to_owned() }
        else if ask > need.ask { "kind end use under its ask".to_owned() }
        else if need.need > ask { "kind end use".to_owned() } else { "ask".to_owned() }
    }

    pub fn rebook_queued(&self) -> Result<Value, FabError> {
        let queued: Vec<JobRecord> = {
            let guard = self.lock_store()?;
            let snap = guard.snapshot();
            let live = self.live_job_ids(snap);
            live.iter(snap)
                .filter(|j| j.state == JobState::Accepted && !j.extra.contains_key(KIND_ID_KEY))
                .cloned()
                .collect()
        };
        let mut rebooked = Vec::new();
        for mut job in queued {
            let key = Self::kind_key(&job);
            let ask = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes);
            let cu = job.extra.get("compiler_use").and_then(Value::as_str).and_then(|s| CompilerUse::parse(s).ok()).unwrap_or(CompilerUse::None);
            let explicit = job.extra.get("scratch_explicit").and_then(Value::as_bool) == Some(true);
            let scratch_key = self.scratch_key(&key, &job.command, job.extra.contains_key("family"));
            let need = self.scratch_need_for(&scratch_key, ask, cu, explicit)?;
            if let Some(f) = scratch_key.family { job.extra.insert("scratch_program_family".into(), json!(f)); }
            let held = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes.max(ask));
            job.extra.insert(KIND_ID_KEY.to_owned(), json!(key.kind));
            if let Some(fam) = &key.family { job.extra.entry("family".to_owned()).or_insert_with(|| json!(fam)); }
            job.extra.insert("scratch_ask_bytes".to_owned(), json!(ask));
            if cu == CompilerUse::Rust && !job.extra.contains_key("target_slot_max_gb") {
                let bound = self.slot_bound_for(&job.project)?;
                job.extra.insert("target_slot_max_gb".to_owned(), json!(bound.gb));
                job.extra.insert("target_slot_max_setting".to_owned(), json!(bound.setting));
            }
            // A need the record already holds is never lowered, and keeps its own source, family and floor marks; a larger
            // one through the book replaces them all, the job's own scratch_bytes (what placement charges) included.
            if need.need > held {
                job.scratch_bytes = need.need;
                job.extra.insert("scratch_need_bytes".to_owned(), json!(need.need));
                job.extra.insert("disk_claim_source".to_owned(), json!(Self::claim_source(&need, ask)));
                if need.cold_build > need.need { job.extra.insert(COLD_BUILD_KEY.to_owned(), json!(need.cold_build)); }
                match &need.family { Some(f) => { job.extra.insert("scratch_family_prior".to_owned(), json!(f)); } None => { job.extra.remove("scratch_family_prior"); } }
                if need.unseen { job.extra.insert(SCRATCH_UNSEEN_KEY.to_owned(), json!(true)); } else { job.extra.remove(SCRATCH_UNSEEN_KEY); }
            } else {
                job.scratch_bytes = job.scratch_bytes.max(held);
                job.extra.insert("scratch_need_bytes".to_owned(), json!(held));
            }
            let mut guard = self.lock_store()?;
            // Only a job still queued as read: a request may have taken it meanwhile.
            if guard.snapshot().jobs.get(&job.job_id).is_some_and(|j| j.state == JobState::Accepted && !j.extra.contains_key(KIND_ID_KEY)) {
                let id = job.job_id.clone();
                rebooked.push(id.clone());
                let was_new = guard.snapshot_mut().jobs.insert(id.clone(), job).is_none();
                self.sync_active_job(guard.snapshot(), &id, was_new);
                self.commit_store(guard.as_mut())?;
            }
        }
        Ok(json!({ "rebooked": rebooked }))
    }

    /// A terminal reading as a book sample; a leased-slot run's slot reading (`slot-v2`) keeps its room and slot apart,
    /// on `host`, the node it ran on, ended at `at_ms`.
    fn terminal_sample(config: &FabConfig, job: &JobRecord, r: &TerminalResources, host: &str, at_ms: u64) -> Option<(KindKey, Sample)> {
        // A slot verdict counts with no byte reading: an emptied slot whose room du left unread is still empty.
        let slot = r.slot.is_some() && r.scratch_target == Some(ScratchTarget::LeasedSlot);
        (r.memory_bytes.is_some() || r.scratch_bytes.is_some() || slot || r.tmp.is_some()).then(|| {
            let (key, mut sample) = Self::resource_sample(config, job, r.memory_bytes, r.scratch_bytes, r.scratch_target, r.unmetered, true);
            let slot_exit = r.slot.as_ref().filter(|_| slot).map(|s| s.exit_bytes);
            let mut room = match slot_exit { None => r.scratch_bytes, Some(exit) => r.scratch_bytes.zip(exit).map(|(all, held)| all.saturating_sub(held)) };
            let hw = job.extra.get("disk_hw").and_then(|v| serde_json::from_value::<DiskHighWater>(v.clone()).ok())
                .filter(|h| h.room > 0 && job.current_attempt_id.as_deref() == Some(h.attempt.as_str()));
            if let (Some(h), Some(end)) = (&hw, room.as_mut()) {
                *end = (*end).max(h.room);
                sample.scratch_bytes = Some(end.saturating_add(slot_exit.flatten().unwrap_or(0)));
                sample.scratch_peak = true;
            }
            if !host.is_empty() { sample.host = host.to_owned(); }
            sample.cargo = r.cargo.filter(|ran| *ran || job.state == JobState::Succeeded);
            sample.tmp = r.tmp.as_ref().map(|t| crate::job_tmp::TmpUse { peak_bytes: t.peak_bytes, size_bytes: t.size_bytes, full: t.full, at_ms });
            sample.slot_use = r.slot.as_ref().filter(|_| r.scratch_target == Some(ScratchTarget::LeasedSlot)).map(|s| compiler_use::SlotUse {
                host: host.to_owned(), index: s.index,
                room_bytes: room,
                lease_bytes: s.lease_bytes, exit_bytes: s.exit_bytes, kept: s.outcome == "kept", at_ms,
            });
            (key, sample)
        })
    }

    /// What a finished job teaches the scratch book, -> (key, sample, terminal): its terminal reading (the job record's `terminal_resources`, stamped from its current attempt's LOOKUP_SH row), else its live counters as a legacy estimate, never terminal custody.
    fn book_sample(config: &FabConfig, job: &JobRecord) -> Option<(KindKey, Sample, bool)> {
        if let Some(r) = job.extra.get("terminal_resources").and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok()) {
            let at_ms = job.finished_ms.unwrap_or_else(now_ms);
            if let Some((key, sample)) = Self::terminal_sample(config, job, &r, job.assigned_host.as_deref().unwrap_or_default(), at_ms) {
                return Some((key, sample, true));
            }
        }
        let scratch_b = job.extra.get("disk_hw").and_then(|v| serde_json::from_value::<DiskHighWater>(v.clone()).ok()).map(|h| h.total);
        let mem_b = job.extra.get("observed_memory_bytes").and_then(Value::as_u64);
        (scratch_b.is_some() || mem_b.is_some()).then(|| {
            let (key, sample) = Self::resource_sample(config, job, mem_b, scratch_b, None, false, false);
            (key, sample, false)
        })
    }

    /// Put a job's end reading in the live `compiler_use::ScratchBook`, as its attempt's end does: for tests, never in a release.
    #[cfg(debug_assertions)]
    pub fn report_job_resources(&self, job_id: &str, memory_bytes: Option<u64>, scratch_bytes: Option<u64>, scratch_target: Option<ScratchTarget>) -> Result<(), FabError> {
        let (key, sample) = {
            let guard = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            let job = guard.snapshot().jobs.get(job_id).ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
            let (key, sample) = Self::resource_sample(&self.config, job, memory_bytes, scratch_bytes, scratch_target, false, true);
            // Its caller reports the run's whole peak.
            (key, Sample { memory_sampled: false, scratch_peak: true, ..sample })
        };
        self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.learn(key, sample);
        Ok(())
    }

    /// Compute `compiler_use` dry-run GC claim preview for `host` over the single `disk_claims_on_host` path.
    pub fn preview_node_gc(&self, store: &dyn FabStore, host: &str, dry: bool, params: &Value) -> Result<Value, FabError> {
        let snap = store.snapshot();
        let node = snap.nodes.get(host).ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
        let dp_claims = self.disk_policy.lock().map(|g| g.disk_claims).unwrap_or(self.config.disk_claims);
        let claimed_mb = if !dry || self.config.disk_policy.gc_fill_pct == 0 || !dp_claims {
            0
        } else {
            let (total_claims, _) = self.disk_claims_on_host(store, host);
            total_claims.div_ceil(1024 * 1024)
        };
        let floor_mb = (self.config.disk_policy.min_free_gb + self.config.disk_policy.expected_disk_gb) * 1024;
        let used_kib = params.get("used_kib").and_then(Value::as_u64).unwrap_or(node.disk_used_bytes / 1024);
        let avail_kib = params.get("avail_kib").and_then(Value::as_i64)
            .unwrap_or((node.disk_total_bytes.saturating_sub(node.disk_used_bytes) / 1024) as i64);
        Ok(match compiler_use::evaluate_gc_fill(used_kib, avail_kib, self.config.disk_policy.gc_fill_pct, floor_mb, claimed_mb, dry) {
            Some(e) => json!({ "dry": dry, "claimed_mb": claimed_mb, "floor_mb": floor_mb, "observed_pct": e.observed_pct, "baseline_eff_pct": e.baseline_eff_pct, "claim_eff_pct": e.claim_eff_pct, "active_eff_pct": e.active_eff_pct, "claim_preview_only": e.claim_preview_only, "preview_note": e.preview_note, "triggers_fill": e.triggers_fill }),
            None => json!({ "dry": dry, "claimed_mb": claimed_mb, "floor_mb": floor_mb, "claim_preview_only": false, "preview_note": Value::Null }),
        })
    }

    fn sample_busy(&self, job_id: &str, when_s: f64, cpu_usec: u64, window_s: u64, launched_s: Option<f64>) -> Result<(), FabError> {
        let window = window_s as f64;
        let mut all = self.cpu_samples.lock().map_err(|_| FabError::internal("cpu samples lock poisoned"))?;
        let first = !all.contains_key(job_id);
        let samples = all.entry(job_id.to_owned()).or_default();
        if let Some(at) = launched_s.filter(|at| first && at.is_finite() && *at >= 0.0 && *at < when_s) {
            samples.push(CpuSample { when_s: at, cpu_usec: 0, launch: true });
        }
        if samples.last().is_some_and(|last| when_s <= last.when_s || cpu_usec < last.cpu_usec) { samples.clear(); }
        samples.push(CpuSample::read(when_s, cpu_usec));
        while samples.len() > 2 && when_s - samples[1].when_s >= window { samples.remove(0); }
        Ok(())
    }

    pub fn busy_of(&self, job_id: &str) -> Option<f64> {
        let all = self.cpu_samples.lock().ok()?;
        grant_release::window_rate(all.get(job_id)?)
    }

    fn mark_unmetered(&self, job_id: &str, marks: &[String]) {
        if marks.is_empty() { return; }
        let Ok(mut states) = self.grant_states.lock() else { return };
        let Some(st) = states.get_mut(job_id) else { return };
        let before = st.unmetered.len();
        for m in marks { if !st.unmetered.contains(m) { st.unmetered.push(m.clone()); } }
        if st.unmetered.len() != before {
            st.unmetered.sort();
            eprintln!("fabd: {job_id} is unmetered ({}): its CPU readings miss work it launched outside its cgroup, so no grant round or idle claim moves its grant", st.unmetered.join(", "));
        }
    }

    /// Record a live CPU usage sample for `job_id` (the `job.cpu_sample` RPC) into the busy window `sample_busy` keeps.
    pub fn record_job_cpu_sample(&self, job_id: &str, when_s: f64, cpu_usec: u64, running_since_s: Option<f64>) -> Result<(), FabError> {
        let window_s = {
            let guard = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            if !guard.snapshot().jobs.contains_key(job_id) { return Err(FabError::not_found(format!("job '{job_id}' not found"))); }
            self.grant_policy(guard.snapshot()).busy_window_s
        };
        self.sample_busy(job_id, when_s, cpu_usec, window_s, None)?;
        if let Some(since) = running_since_s {
            if let Ok(mut states) = self.grant_states.lock() {
                if let Some(st) = states.get_mut(job_id) { st.running_since_s = Some(since); st.claim_since_s = Some(since); }
            }
        }
        Ok(())
    }

    /// The waiting job more urgent than `rank` that keeps the cores that come free on `host` (`core_hold`) or was given cores
    /// there by a shrink: no running grant grows into them, by its use or by a resize.
    fn kept_for_more_urgent(&self, snap: &StoreSnapshot, host: &str, rank: usize) -> Option<String> {
        self.claim_waits.lock().ok()?.iter().find(|(id, w)| w.rank < rank
            && (w.hold.as_ref().is_some_and(|h| h.host == host) || w.asked.get(host).is_some_and(|n| *n > 0))
            && snap.jobs.get(*id).is_some_and(|j| j.state == JobState::Accepted && j.assigned_host.is_none())).map(|(id, _)| id.clone())
    }

    /// An ordinary p0 TEST can idle between gate legs. Keep room for its next burst without changing admission. Strict
    /// asks already keep their stated least. A kind whose cores are whole (a timing test) keeps all it holds: its
    /// scope's CPUWeight follows its grant, so a shrink moves what it measures.
    fn idle_floor(kind: job_kinds::Needs, job: &JobRecord, gate_min: u32) -> u32 {
        if kind.cores == Cores::Whole { return job.allocated_cores; }
        if job.priority == "p0" && !job.strict { gate_min.min(job.max_cores) } else { 0 }
    }

    /// The one resize round. In order: reserves take back what they lent (`reserve_yield_round`); a waiter that
    /// outranks running grants on its node reclaims from them toward their least (`outranked_room`); then every running
    /// grant moves by its own readings (`grant_release::grant_move`): it grows to use, past its placed grant up to its
    /// ask but never past placed while a job no less urgent waits for cores on its node nor at all where an outranking
    /// waiter reclaims, and it shrinks what it holds idle, at once over job.busy_window_fab_s when a job no less urgent
    /// waits on its node ("contested"), else over its own busy window.
    pub fn run_grant_release_round(&self, moment_s: f64, now_mono_s: f64) -> Result<Vec<(String, GrantMove, bool)>, FabError> {
        // Land, project and outranking waiters can all be acting on the same pre-round claim shortage.
        let mut returned = BTreeMap::new();
        let yielded = self.reserve_yield_round(moment_s, now_ms(), &mut returned);
        let (reclaiming, made_room) = self.outranked_room(moment_s, &returned);
        // The node kept for a waiting land gate takes back what ordinary work there uses past its claim (crate::gate_calm).
        let (gate_kept, gate_took) = self.gate_reclaim_round(moment_s);
        if made_room || yielded || gate_took { self.ring_dispatch(); }
        // Each running job's host and urgency, and the waiters for cores: (rank, id, priority, short hosts, the node that holds cores for it), most urgent first.
        let (live, waiters, policy): (BTreeMap<_, _>, Vec<CoreWaiter>, _) = {
            let guard = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            let snap = guard.snapshot();
            let gate_min = self.gate_minimum(snap);
            let live_ids = self.live_job_ids(snap);
            let live = live_ids.iter(snap)
                .filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running))
                .map(|j| {
                    let kind = self.kind_needs(snap, j);
                    (j.job_id.clone(), (j.assigned_host.clone().unwrap_or_default(), crate::priority_rank(&j.priority), Self::idle_floor(kind, j, gate_min)))
                }).collect();
            let mut waiters: Vec<(usize, u64, CoreWaiter)> = self.claim_waits.lock().map(|w| w.iter()
                .filter(|(id, _)| snap.jobs.get(*id).is_some_and(|j| j.state == JobState::Accepted && j.assigned_host.is_none()))
                .map(|(id, w)| (w.rank, w.line_since_ms, (w.rank, id.clone(), w.priority.clone(), w.shorts.iter().map(|s| s.host.clone()).collect(),
                    match &w.hold { Some(h) => WaiterHold::On(h.host.clone()), None if w.long => WaiterHold::WaitedLong, None => WaiterHold::Nowhere })))
                .collect()).unwrap_or_default();
            waiters.sort();
            (live, waiters.into_iter().map(|(.., w)| w).collect(), self.grant_policy(snap))
        };
        // The most urgent waiter short on `host` no less urgent than `rank`.
        let waiter_on = |host: &str, rank: usize| waiters.iter().find(|(r, _, _, hosts, _)| *r <= rank && hosts.iter().any(|h| h == host))
            .map(|(_, id, p, ..)| format!("{id} ({p}) waiting for cores on {host}"));
        // The waiter whose wait stops a growth past the placed grant there, and the cause it counts under. One of equal urgency
        // that has cores held on another node waits for those; one that waited long (placement.hold_after_wait_s) and holds none
        // stops no growth, or it would keep every node's jobs small for a turn that comes on one node.
        let waiter_first = |host: &str, rank: usize| waiters.iter()
            .find(|(r, _, _, hosts, held)| hosts.iter().any(|h| h == host) && (*r < rank || *r == rank && match held { WaiterHold::On(h) => h == host, WaiterHold::Nowhere => true, WaiterHold::WaitedLong => false }))
            .map(|(r, id, p, _, held)| {
                let cause = match held { WaiterHold::On(h) if h == host => "cores held here for a waiter", WaiterHold::On(_) => "a more urgent waiter held elsewhere",
                    _ if *r < rank => "a more urgent waiter held nowhere", _ => "an equal waiter held nowhere" };
                (cause, format!("{id} ({p}) waiting for cores on {host}"))
            });
        let mut work: Vec<(String, RunningJobGrantState, Vec<CpuSample>, Option<String>)> = {
            let states = self.grant_states.lock().map_err(|_| FabError::internal("grant states lock poisoned"))?;
            let samples = self.cpu_samples.lock().map_err(|_| FabError::internal("cpu samples lock poisoned"))?;
            live.into_iter().filter_map(|(id, (host, rank, floor))| {
                let mut state = states.get(&id)?.clone();
                state.idle_floor = floor;
                let readings = samples.get(&id).cloned().unwrap_or_default();
                Some((id, state, readings, waiter_on(&host, rank)))
            }).collect()
        };
        // Jobs that use what they hold and grew no wider this round, by what stopped them.
        let mut held_back: BTreeMap<&str, u32> = BTreeMap::new();
        for cause in work.iter().filter_map(|(_, st, samples, _)| grant_release::sized_by_hand(st, samples, &policy)) { *held_back.entry(cause).or_default() += 1; }
        let applied = {
            let mut tracker = self.grant_tracker.lock().map_err(|_| FabError::internal("grant tracker lock poisoned"))?;
            let mut refs: Vec<(&str, &mut RunningJobGrantState, &[CpuSample], Option<&str>)> =
                work.iter_mut().map(|(k, st, s, w)| (k.as_str(), st, s.as_slice(), w.as_deref())).collect();
            // A kind can gain enough completed runs after placement. Consult the same bounded
            // history only on demand, never for a dispatched job or work exempt at placement.
            let prior = |id: &str| {
                let guard = self.store.lock().ok()?;
                let snap = guard.snapshot();
                let job = snap.jobs.get(id)?;
                if job.state != JobState::Running || job.strict || job.priority == "p0" { return None; }
                let least = self.elastic_least(self.kind_needs(snap, job), job, &policy)?;
                if job.allocated_cores <= least { return None; }
                let (width, why) = self.learned_width(snap, &Self::kind_key(job), job.allocated_cores, now_ms())?;
                Some((width.max(least), why))
            };
            tracker.run_round(&mut refs, moment_s, now_mono_s, &policy, prior, |job_id, mv| {
                // A shrink takes its own (`shrink_grant`).
                let _moving = (mv.direction == GrantDirection::Grow).then(|| self.one_move(job_id));
                let Ok(mut guard) = self.store.lock() else { return false };
                // Do not commit a resize planned under a different gate-width classification.
                if self.grant_policy(guard.snapshot()).gate_keeps_width != policy.gate_keeps_width { return false; }
                // The watchdog may have marked this job since the round took its snapshot.
                if self.grant_states.lock().ok().and_then(|states| {
                    grant_release::movable_least(states.get(job_id)?, &policy)
                }).is_none() { return false; }
                let Some(running) = guard.snapshot().jobs.get(job_id) else { return false };
                let (host, held, rank) = (running.assigned_host.clone().unwrap_or_default(), running.allocated_cores, crate::priority_rank(&running.priority));
                if mv.direction == GrantDirection::Grow {
                    // A reserve is stopping this job, or a waiter that outranks it is reclaiming on its node or keeps what comes free there: never grow back.
                    if running.extra.contains_key(crate::reserves::YIELD_KEY) || reclaiming.get(&host).is_some_and(|&r| r < rank)
                        || self.kept_for_more_urgent(guard.snapshot(), &host, rank).is_some() {
                        *held_back.entry("cores held here for a more urgent job").or_default() += 1;
                        return false;
                    }
                    // The node kept for a waiting land gate grows no ordinary grant: its hold is taking that use back.
                    if gate_kept.as_deref() == Some(host.as_str()) && self.gate_may_hold(guard.snapshot(), running) {
                        *held_back.entry("node kept for a land gate").or_default() += 1;
                        eprintln!("fabd: grant round: GROW {job_id} on {host} held back: the node is kept for a waiting land gate ({})", crate::gate_calm::RECLAIM_LENT_KEY);
                        return false;
                    }
                    // What it lent of its least comes back whole.
                    if let Some(least) = guard.snapshot().jobs.get(job_id).and_then(|j| self.owed_least(guard.snapshot(), j, &policy)) { mv.cores = mv.cores.max(least); }
                    // A waiter no less urgent gets first use of free cores: no growth past the placed grant while one waits there
                    // (grow_room below still enforces claims and reservations).
                    let placed = self.grant_states.lock().ok().and_then(|s| s.get(job_id).map(grant_release::placed_cores));
                    if let Some(placed) = placed.filter(|&p| mv.cores > p) {
                        if let Some((cause, waiter)) = waiter_first(&host, rank) {
                            let fit = placed.max(held);
                            if fit <= held {
                                *held_back.entry(cause).or_default() += 1;
                                eprintln!("fabd: grant round: GROW {job_id} on {host} past its placed {placed} cores held back: {waiter}");
                                return false;
                            }
                            mv.why = format!("{}; held to its placed {placed}: {waiter}", mv.why);
                            mv.cores = fit;
                        }
                    }
                    if let Some(room) = guard.snapshot().jobs.get(job_id).and_then(|j| self.grow_room(guard.as_ref(), j)) {
                        if room < mv.cores {
                            let fit = room.max(held);
                            eprintln!("fabd: grant round: GROW {job_id} on {host} clamped from {} to {fit} cores: its node has room for {room} beside its other claims and by what it reads free ({})", mv.cores, mv.why);
                            if fit <= held {
                                *held_back.entry("node full").or_default() += 1;
                                return false;
                            }
                            mv.why = format!("{}; clamped to {fit} by its node's room", mv.why);
                            mv.cores = fit;
                        }
                    }
                }
                let way = if mv.direction == GrantDirection::Grow { "GROW" } else { "SHRINK" };
                let att_id = guard.snapshot().jobs.get(job_id).and_then(|j| j.current_attempt_id.clone());
                if mv.direction == GrantDirection::Shrink {
                    // A shrink frees cores and needs no room, so the node answers without the store lock (as the reserves'
                    // and outranked_room's shrinks do); its reply belongs only to the same running attempt (`commit_grant`).
                    drop(guard);
                    let Some(applied) = self.shrink_grant((job_id, att_id.as_deref()), held, mv.cores, &mv.why, moment_s, ShrinkFor::Idle) else { return false };
                    mv.cores = applied;
                    return true;
                }
                let held_for_gate = att_id.as_deref().is_some_and(|aid| guard.snapshot().jobs.get(job_id).is_some_and(|j| Self::held_for_gate(j, aid)));
                let Ok(grow) = self.claim_grow(guard.as_mut(), job_id, mv.cores, Some(&mv.why)) else { return false };
                drop(guard);
                let answer = att_id.as_deref().map_or(Ok(mv.cores), |aid| self.resize_or_hold(held_for_gate, aid, mv.cores));
                let Ok(mut guard) = self.store.lock() else { return false };
                if let Err(e) = answer {
                    eprintln!("fabd: grant round: {way} {job_id} on {host} from {held} to {} cores ({}): refused: {}", mv.cores, mv.why, e.message);
                    self.return_grow(guard.as_mut(), job_id, grow);
                    return false;
                }
                // It ended, or started again, while its node answered: the grant is that attempt's no more.
                if !Self::grow_stands(guard.snapshot(), job_id, &grow) { return false; }
                eprintln!("fabd: grant round: {way} {job_id} on {host} from {held} to {} cores ({}): RESIZED", mv.cores, mv.why);
                // Write the resize to the live state, not the planning copy. The watchdog can
                // publish a sticky Docker mark while the executor is answering.
                if let Ok(mut states) = self.grant_states.lock() {
                    if let Some(st) = states.get_mut(job_id) { grant_release::move_claim(st, mv.cores, moment_s); }
                }
                true
            })
        };
        if !held_back.is_empty() {
            let grew = applied.iter().filter(|(_, mv, ok)| *ok && mv.direction == GrantDirection::Grow).count();
            let causes: Vec<String> = held_back.iter().map(|(why, n)| format!("{why} {n}")).collect();
            eprintln!("fabd: grant round: {grew} grew, {} busy jobs held back: {}", held_back.values().sum::<u32>(), causes.join(", "));
        }
        if applied.iter().any(|(_, mv, ok)| *ok && mv.direction == GrantDirection::Shrink) { self.ring_dispatch(); }
        Ok(applied)
    }

    /// A waiter that outranks running grants takes cores back from them.
    fn outranked_room(&self, moment_s: f64, returned: &BTreeMap<(String, String), u32>) -> (BTreeMap<String, usize>, bool) {
        // The running grants that may shrink for an outranking waiter, by node: (room above its floor, job, attempt, held, floor, rank, uncovered).
        type Holder = (u32, String, Option<String>, u32, u32, usize, bool);
        type HoldersByHost = BTreeMap<String, Vec<Holder>>;
        // Per waiter, the nodes it may reclaim on (None: any it is short on).
        type Allowed = BTreeMap<String, Option<BTreeSet<String>>>;
        let short_less = |id: &str, host: &str, short: u32| short.saturating_sub(returned.get(&(host.to_owned(), id.to_owned())).copied().unwrap_or(0));
        let (mut waits, mut by_host, allowed): (Vec<(String, ClaimWait)>, HoldersByHost, Allowed) = {
            let Ok(guard) = self.store.lock() else { return (BTreeMap::new(), false) };
            let snap = guard.snapshot();
            let grants = self.grant_policy(snap);
            let policy: &GrantReleasePolicy = &grants;
            let waits: Vec<(String, ClaimWait)> = match self.claim_waits.lock() {
                Ok(w) => w.iter().filter(|(id, _)| snap.jobs.get(*id).is_some_and(|j| j.state == JobState::Accepted && j.assigned_host.is_none()))
                    .map(|(k, v)| (k.clone(), v.clone())).collect(),
                Err(_) => return (BTreeMap::new(), false),
            };
            let mut by_host: BTreeMap<String, Vec<Holder>> = BTreeMap::new();
            if let Ok(states) = self.grant_states.lock() {
                let live = self.live_job_ids(snap);
                for j in live.iter(snap).filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running) && !j.extra.contains_key(crate::reserves::YIELD_KEY)) {
                    let Some(host) = j.assigned_host.clone() else { continue };
                    let Some(st) = states.get(&j.job_id).filter(|st| st.grant_by.is_none()) else { continue }; // a principal's size is theirs
                    let kind = self.kind_needs(snap, j);
                    if kind.cores == Cores::Whole { continue; } // its cores are what it measures with, and admission counts them whole
                    let Some((least, _)) = grant_release::core_range(&st.ask, policy) else { continue }; // an exact ask runs on its whole ask
                    let held = st.granted.unwrap_or(j.allocated_cores);
                    let floor = least.max(policy.grant_release_floor_cores).max(grant_release::protected_width(st, policy));
                    if held > floor {
                        let uncovered = snap.nodes.get(&host).and_then(crate::probe::idle_window_covered_at_ms)
                            .is_some_and(|at| Self::uncovered_start(snap, j, at));
                        by_host.entry(host).or_default().push((held - floor, j.job_id.clone(), j.current_attempt_id.clone(), held, floor, crate::priority_rank(&j.priority), uncovered));
                    }
                }
            }
            let reserves = crate::reserves::Policy::read(&snap.settings, &self.config.extra);
            let now = now_ms();
            let allowed = waits.iter().filter(|(_, w)| !w.land).map(|(id, w)| (id.clone(), snap.jobs.get(id).and_then(|j| {
                // The floors that can seat it (what its project's own work there leaves of the floor covers its least), by expected
                // finish: the floor's yield (none once this round's returns cover it) plus its wall there.
                let floors: Vec<(&String, u32)> = reserves.floors().iter()
                    .filter(|r| r.owns(&w.project) && r.cores.saturating_sub(self.project_claims_on_host(snap, &r.host, r, id).1) >= w.least)
                    .filter_map(|r| w.shorts.iter().find(|s| s.host == r.host).map(|s| (&s.host, s.cores)))
                    .collect();
                if floors.is_empty() { return None; }
                let key = Self::kind_key(j);
                let of = FinishOf { project: &j.project, repo: &j.repo, kind: Some(&key.kind), family: key.family.as_deref(), tests: key.tests.as_deref(), follow: false, wall_s: None, bound: false, retry: false };
                let lean = self.family_lean(snap, &of, self.rank_by_finish_all(snap));
                let speed_of = |host: &str| {
                    let declared = snap.nodes.get(host).and_then(|n| n.catalog_speed_milli).filter(|&c| c > 0).unwrap_or(1000);
                    self.measured_speed_now(snap, host, now).map_or(f64::from(declared), |m| f64::from(declared) * m.factor) / 1000.0
                };
                let cap = |host: &str| j.max_cores.min(snap.nodes.get(host).map_or(j.max_cores, |n| n.total_cores)).max(1);
                let floor_finish = floors.iter().filter_map(|(h, n)| {
                    let wait = if short_less(id, h, *n) == 0 { 0.0 } else { reserves.yield_s(crate::reserves::Kind::Project) as f64 };
                    self.finish_wall_s(snap, &of, lean, h, cap(h), speed_of(h)).map(|(wall, _)| wait + wall)
                }).min_by(f64::total_cmp);
                let mut ok: BTreeSet<String> = floors.iter().map(|(h, _)| (*h).clone()).collect();
                for Short { host: h, cores: n, .. } in &w.shorts {
                    if ok.contains(h) { continue; }
                    let speed = speed_of(h);
                    let Some((wait, freed)) = self.release_wait_s(snap, h, w.least.saturating_sub(*n), w.least, speed, id, now as f64 / 1000.0) else { continue };
                    let there = self.finish_wall_s(snap, &of, lean, h, freed.min(cap(h)), speed).map(|(wall, _)| wait + wall);
                    if let (Some(there), Some(floor)) = (there, floor_finish) {
                        if there < floor { ok.insert(h.clone()); }
                    }
                }
                Some(ok)
            }))).collect();
            (waits, by_host, allowed)
        };
        waits.sort_by(|a, b| a.1.rank.cmp(&b.1.rank).then(a.1.line_since_ms.cmp(&b.1.line_since_ms)).then(a.0.cmp(&b.0)));
        let room_on = |by_host: &BTreeMap<String, Vec<Holder>>, host: &str, rank: usize, uncovered_only: bool| -> u32 {
            by_host.get(host).map_or(0, |v| v.iter().filter(|h| h.5 > rank && (!uncovered_only || h.6)).map(|h| h.0).sum())
        };
        let (mut reclaiming, mut shrank) = (BTreeMap::<String, usize>::new(), false);
        for (id, w) in waits {
            // What it was given on `host` since its short there was measured: a later short is net of the rest.
            let asked = |host: &str| w.asked.get(host).copied().unwrap_or(0);
            let may = |host: &str| allowed.get(&id).and_then(Option::as_ref).is_none_or(|ok| ok.contains(host));
            // Land work takes what there is on the node it holds; where that cannot seat it and nothing was asked there yet, a
            // node whose shrinks seat it at once goes first, as for any other job.
            let held = w.hold_host().filter(|_| w.land).map(|s| (s.host.clone(), short_less(&id, &s.host, s.reclaim), s.reclaim_uncovered_only, s.reclaim));
            let stays = held.as_ref().is_some_and(|(h, n, uo, raw)| asked(h) > 0 || (*raw > 0 && (*n == 0 || room_on(&by_host, h, w.rank, *uo) >= *n)));
            let held = held.map(|(h, n, uo, _)| (h, n, uo));
            let pick = if stays { held } else {
                w.shorts.iter().filter(|s| !reclaiming.contains_key(&s.host) && may(&s.host))
                    .map(|s| (s.host.clone(), short_less(&id, &s.host, s.reclaim), s.reclaim_uncovered_only))
                    .filter(|(h, n, uo)| *n > 0 && room_on(&by_host, h, w.rank, *uo) >= n.saturating_sub(asked(h)))
                    .min_by_key(|(h, n, _)| (w.hold.as_ref().is_none_or(|held| held.host != *h), *n, h.clone()))
                    .or(held)
            };
            let Some((host, short, uncovered_only)) = pick else { continue };
            if reclaiming.contains_key(&host) { continue; } // a more urgent waiter acts there this round
            reclaiming.insert(host.clone(), w.rank);
            let given = asked(&host);
            let ask = short.saturating_sub(given);
            if ask == 0 { continue; } // asked already: it waits for its start, and nothing less urgent grows back there
            let mut why = format!("for {id} ({}), short {short} cores on {host}, which outranks it", w.priority);
            if given > 0 { why.push_str(&format!(" ({given} given back already, {ask} more asked)")); }
            let mut list: Vec<Holder> = by_host.remove(&host).unwrap_or_default();
            list.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            let mut left = ask;
            let mut kept = Vec::new();
            for h in list {
                if left == 0 || h.5 <= w.rank || (uncovered_only && !h.6) { kept.push(h); continue; }
                let (_, job_id, att, held, floor, _, _) = &h;
                let Some(applied) = self.shrink_grant((job_id, att.as_deref()), *held, (*floor).max(held.saturating_sub(left)), &why, moment_s, ShrinkFor::Waiter(&id)) else { kept.push(h); continue };
                left = left.saturating_sub(held.saturating_sub(applied));
                shrank = true;
            }
            by_host.insert(host, kept);
        }
        (reclaiming, shrank)
    }

    /// Resize a running grant down to `cores` through the executor and record it (`commit_grant`): the cores it holds after,
    /// or None when the node refused or the attempt moved on. The claim moves only on a confirmed resize.
    fn shrink_grant(&self, (job_id, att): (&str, Option<&str>), held: u32, cores: u32, why: &str, moment_s: f64, target: ShrinkFor<'_>) -> Option<u32> {
        let _moving = self.one_move(job_id);
        // A resize that ended meanwhile left it no more than this shrink would: nothing to take.
        let gate_held = self.store.lock().ok()?.snapshot().jobs.get(job_id).filter(|j| j.allocated_cores > cores)
            .map(|j| att.is_some_and(|aid| Self::held_for_gate(j, aid)))?;
        let applied = match att { Some(aid) => self.resize_or_hold(gate_held, aid, cores), None => Ok(cores) };
        let Ok(applied) = applied else {
            eprintln!("fabd: SHRINK {job_id} from {held} to {cores} cores {why}: refused");
            return None;
        };
        if !self.commit_grant(job_id, att, applied, why, target) { return None; }
        if let Ok(mut states) = self.grant_states.lock() {
            if let Some(st) = states.get_mut(job_id) { grant_release::move_claim(st, applied, moment_s); }
        }
        eprintln!("fabd: SHRINK {job_id} from {held} to {applied} cores {why}: RESIZED");
        Some(applied)
    }

    /// crate::reserves: each reserve whose owner woke takes back what it lent. Per node and kind, what the owner wants of
    /// the lent cores now: land, the most a land or p0 job waiting there is short (its claim wait); a booking and a game,
    /// what their borrowers hold past what the reserve lends now (the owner's load rose). Borrowers give it back, largest
    /// loan first: a shrink toward the least, then, for one whose least was lent, a stop. A stop is sent only when the
    /// borrowers there can cover the owner's whole need (never the retired preempt's "frees 0"), and never to work older
    /// than placement.preempt_max_age_s. The stopped job keeps its claim until its attempt ends: the attempt's end
    /// requeues it with no attempt charged (`try_yield_requeue`). A stop the executor could not send is sent again, and
    /// past its record's yield_s to the node's persisted attempt as well. -> whether any cores moved.
    fn reserve_yield_round(&self, moment_s: f64, now: u64, returned: &mut BTreeMap<(String, String), u32>) -> bool {
        use crate::reserves::{Kind, Policy, YIELD_KEY};
        // `own`: the cores of its own project's floor here under its grant (`own_floor_cores`), no reserve's loan.
        // `past_width`: it gives back below the width a gate keeps (placement.gate_keeps_width), down to its stated least.
        struct Loan { job: String, att: Option<String>, kinds: BTreeMap<Kind, u32>, least: bool, restartable: bool, own: u32, held: u32, started: u64, running: bool, yielding: Option<(String, u64)>, past_width: bool }
        let (policy, grants, max_age_s, mut loans, needs, guaranteed_blocked_set, mut freed, woke, sent_back) = {
            let Ok(guard) = self.store.lock() else { return false };
            let snap = guard.snapshot();
            let policy = Policy::read(&snap.settings, &self.config.extra);
            if !policy.lend { return false; }
            let max_age_s = self.live_setting(snap, "placement.preempt_max_age_s").and_then(Value::as_u64).unwrap_or(DEFAULT_PREEMPT_MAX_AGE_S);
            let mut loans: BTreeMap<String, Vec<Loan>> = BTreeMap::new();
            let live = self.live_job_ids(snap);
            // The stop already sent to this attempt: (its kind, when it was last sent).
            let yielding_of = |j: &JobRecord| j.extra.get(YIELD_KEY).filter(|y| y.get("attempt").and_then(Value::as_str) == j.current_attempt_id.as_deref())
                .map(|y| (y.get("kind").and_then(Value::as_str).unwrap_or("").to_owned(), y.get("sent_ms").and_then(Value::as_u64).unwrap_or(0)));
            for j in live.iter(snap).filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running)) {
                let Some((host, mut kinds, least)) = crate::reserves::borrow_of(&j.extra) else { continue };
                if j.assigned_host.as_deref() != Some(host.as_str()) { continue; }
                // Its own project's floor here covers the first of its cores: only the rest is lent (in Kind::ALL order, as
                // placement attributes them), and a stop would take the floor's cores too. A game still covers the whole grant.
                let own = self.own_floor_cores(snap, &policy, &host, j);
                if own > 0 {
                    let mut over = kinds.iter().filter(|(k, _)| !k.whole_node()).map(|(_, n)| *n).sum::<u32>()
                        .saturating_sub(j.allocated_cores.saturating_sub(own));
                    for k in Kind::ALL.into_iter().filter(|k| !k.whole_node()) {
                        let Some(n) = kinds.get_mut(&k) else { continue };
                        let back = over.min(*n);
                        (*n, over) = (*n - back, over - back);
                    }
                    kinds.retain(|_, n| *n > 0);
                    if kinds.is_empty() { continue; }
                }
                let restartable = least && own == 0 && self.restartable(snap, j);
                let started = j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).map_or(now, |a| a.started_ms);
                let yielding = yielding_of(j);
                loans.entry(host).or_default().push(Loan { job: j.job_id.clone(), att: j.current_attempt_id.clone(), kinds, least, restartable, own, held: j.allocated_cores, started, running: j.state == JobState::Running, yielding, past_width: false });
            }
            // A game's hold covers what runs there already, not only what borrowed from it since: a job placed before the game
            // began left no borrow record, so nothing shrank or stopped it. One fab may stop becomes the game's loan for this
            // round; land, p0, pinned and strict work keeps its grant. Past the game record's max_jobs or mem_share the
            // youngest of them go back to the queue.
            let mut sent_back: BTreeMap<String, String> = BTreeMap::new();
            for (host, _) in snap.node_holds.iter().filter(|(_, h)| crate::node_drain::live(h, now) && policy.is_game_hold(h)) {
                let Some(node) = snap.nodes.get(host) else { continue };
                let here: Vec<&JobRecord> = live.iter(snap).filter(|j| j.assigned_host.as_deref() == Some(host.as_str())).collect();
                let list = loans.entry(host.clone()).or_default();
                for j in here.iter().filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running) && self.restartable(snap, j)) {
                    if let Some(l) = list.iter_mut().find(|l| l.job == j.job_id) {
                        if let std::collections::btree_map::Entry::Vacant(e) = l.kinds.entry(Kind::Game) { e.insert(j.allocated_cores); l.least = true; }
                        continue;
                    }
                    let started = j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).map_or(now, |a| a.started_ms);
                    list.push(Loan { job: j.job_id.clone(), att: j.current_attempt_id.clone(), kinds: BTreeMap::from([(Kind::Game, j.allocated_cores)]), least: true,
                        restartable: true, own: 0, held: j.allocated_cores, started, running: j.state == JobState::Running, yielding: yielding_of(j), past_width: false });
                }
                let going = |l: &&Loan| l.yielding.is_some();
                let need_of = |id: &str| here.iter().find(|j| j.job_id == id).map_or(0, |j| Self::memory_need_of(j));
                let mut jobs = u32::try_from(here.len()).unwrap_or(u32::MAX).saturating_sub(u32::try_from(list.iter().filter(going).count()).unwrap_or(0));
                let mut mem = here.iter().map(|j| Self::memory_need_of(j)).sum::<u64>().saturating_sub(list.iter().filter(going).map(|l| need_of(&l.job)).sum());
                let mut open: Vec<&Loan> = list.iter().filter(|l| l.running && l.least && l.yielding.is_none() && l.kinds.contains_key(&Kind::Game)).collect();
                open.sort_by(|a, b| b.started.cmp(&a.started).then(a.job.cmp(&b.job)));
                for l in open {
                    let Some(why) = policy.game_over(jobs, mem, node.memory_total_bytes) else { break };
                    sent_back.insert(l.job.clone(), format!("a game holds {host}: {why} (placement.reserves)"));
                    (jobs, mem) = (jobs.saturating_sub(1), mem.saturating_sub(need_of(&l.job)));
                }
            }
            // (host, kind) -> the cores its owner wants back now, and the waiting job that wants them (if one does)
            let mut needs: BTreeMap<(String, Kind), (u32, Option<String>)> = BTreeMap::new();
            let mut first_on = BTreeSet::new();
            // Why a light node's interactive user took its cores back (crate::light_node), carried onto the stopped job's
            // reserve_yield record so its owner reads the reading that stopped it, not only fabd's log.
            let mut woke: HashMap<String, String> = HashMap::new();
            let mut want = |host: &str, kind: Kind, short: u32, who: Option<&str>| {
                let e = needs.entry((host.to_owned(), kind)).or_insert((0, None));
                // Pick the owner class before the largest short within it. The p0 hold itself can make a normal
                // pre-gate shorter of cores than the release build it must yield to. Keep the winner's own debt.
                if policy.land_first && kind == Kind::Land {
                    let first = who.and_then(|id| snap.jobs.get(id)).is_some_and(|j| self.land_first_job(j));
                    if (first, short) <= (first_on.contains(host), e.0) { return; }
                    if first { first_on.insert(host.to_owned()); }
                } else if short <= e.0 { return; }
                *e = (short, who.map(str::to_owned));
            };
            let floors = policy.floors().to_vec();
            // Admission by the reading counts every grant whole where it has none, so before a fresh fabd's first probe the
            // short it states is claims, not use, and nothing is taken back for it. A node still unread once fabd is older
            // than a reading may be (placement.reading_max_age_ms) goes by its claims: its owner never waits for a probe
            // that does not come.
            let young = self.admit_by_measured(snap) && now.saturating_sub(self.started_at_ms) < self.config.reading_max_age_ms;
            let unread = |host: &str| young && !snap.nodes.get(host).is_some_and(|n|
                Self::reading_age(&self.config, n, now).is_ok() && n.measured_idle_pct.is_some_and(f64::is_finite));
            if let Ok(waits) = self.claim_waits.lock() {
                for (id, w) in waits.iter() {
                    if !snap.jobs.get(id).is_some_and(|j| j.state == JobState::Accepted && j.assigned_host.is_none()) { continue; }
                    if let Some(s) = w.hold_host().filter(|s| w.land_reserve && !unread(&s.host)) { want(&s.host, Kind::Land, s.cores, Some(id)); }
                    for r in floors.iter().filter(|r| r.owns(&w.project) && !unread(&r.host)) {
                        if let Some(s) = w.shorts.iter().find(|s| s.host == r.host) { want(&s.host, Kind::Project, s.cores, Some(id)); }
                    }
                }
            }
            for (host, list) in &loans {
                let Some(node) = snap.nodes.get(host) else { continue };
                let out: u32 = list.iter().filter(|l| sent_back.contains_key(&l.job)).map(|l| l.held).sum();
                if out > 0 { want(host, Kind::Game, out, None); }
                let lent_of = |k: Kind| list.iter().map(|l| l.kinds.get(&k).copied().unwrap_or(0)).sum::<u32>();
                let busy = Self::reading_age(&self.config, node, now).ok().and(node.measured_idle_pct).filter(|p| p.is_finite())
                    .map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * f64::from(node.total_cores));
                // A light node's interactive user (crate::light_node) takes every lent thread back when its free memory reads
                // under the floor, it leaves AC, or either (or its load) goes unread; else, as a game, what its load needs.
                if let Some(p) = crate::light_node::profile(node).filter(|_| !snap.node_holds.get(host).is_some_and(|h| crate::node_drain::live(h, now) && policy.is_game_hold(h))) {
                    let wakes = crate::light_node::owner_wakes(&p, node, now, self.config.reading_max_age_ms)
                        .or_else(|| busy.is_none().then(|| format!("light_node: {host}'s load is unread")));
                    let lend_now = match (&wakes, busy) {
                        (None, Some(b)) => {
                            let others: u32 = live.iter(snap).filter(|j| j.assigned_host.as_deref() == Some(host.as_str())
                                && !list.iter().any(|l| l.job == j.job_id)).map(|j| j.allocated_cores).sum();
                            crate::reserves::lendable(node.total_cores, (b - self.fab_busy_on_host(snap, host, None, |_| true)).max(0.0), policy.share(Kind::Interactive)).saturating_sub(others)
                        }
                        _ => 0,
                    };
                    let over = lent_of(Kind::Interactive).saturating_sub(lend_now);
                    if over > 0 {
                        let why = wakes.unwrap_or_else(|| format!("light_node: {host}'s own load rose, so it lends {lend_now} cores"));
                        eprintln!("fabd: reserve yield: {host}'s interactive user takes {over} lent cores back: {why}");
                        want(host, Kind::Interactive, over, None);
                        woke.insert(host.clone(), why);
                    }
                }
                let Some(busy) = busy else { continue };
                let outside = (busy - self.fab_busy_on_host(snap, host, None, |_| true)).max(0.0);
                if snap.bookings.holding(host, now).next().is_some() {
                    let (booked, claims) = snap.bookings.holding(host, now).fold((0u32, 0u32), |(cores, claims), b| (
                        cores.saturating_add(b.booked_cores().map_or(0, |c| u32::try_from(c).unwrap_or(node.total_cores))),
                        claims.saturating_add(self.booking_claims(snap, b))));
                    let lend_now = crate::reserves::lendable(booked, outside + f64::from(claims), policy.share(Kind::Booking));
                    let over = lent_of(Kind::Booking).saturating_sub(lend_now);
                    if over > 0 { want(host, Kind::Booking, over, None); }
                }
                if snap.node_holds.get(host).is_some_and(|h| crate::node_drain::live(h, now) && policy.is_game_hold(h)) {
                    let others: u32 = live.iter(snap).filter(|j| j.assigned_host.as_deref() == Some(host.as_str())
                        && !list.iter().any(|l| l.job == j.job_id && l.kinds.contains_key(&Kind::Game))).map(|j| j.allocated_cores).sum();
                    let lend_now = crate::reserves::lendable(node.total_cores, outside, policy.share(Kind::Game)).saturating_sub(others);
                    let over = lent_of(Kind::Game).saturating_sub(lend_now);
                    if over > 0 { want(host, Kind::Game, over, None); }
                }
            }
            if !first_on.is_empty() {
                let grants = self.grant_policy(snap);
                for j in live.iter(snap).filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running)) {
                    let Some(host) = j.assigned_host.clone().filter(|h| first_on.contains(h)) else { continue };
                    let land_work = j.land_priority || self.job_class(j) != "bulk";
                    if crate::reserves::borrow_of(&j.extra).is_some() || !self.below_land_first(j.land_priority, &j.priority, land_work) { continue; }
                    let bump = self.young_pregate(snap, j, now);
                    // The width a gate keeps (placement.gate_keeps_width) yields here (`past_width`): a core range is enough.
                    if !bump && !Self::elastic_range(&grants, &Self::core_ask_of(j.land_priority, j.min_cores, j.max_cores, j.strict, &j.extra)) { continue; }
                    // Its own project's floor here is its, not the land reserve's: only the cores past it are lent, and a job with a
                    // floor under it gives them back by a shrink, never a stop.
                    let own = self.own_floor_cores(snap, &policy, &host, j);
                    let lent = j.allocated_cores.saturating_sub(own);
                    if lent == 0 { continue; }
                    let started = j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).map_or(now, |a| a.started_ms);
                    let yielding = yielding_of(j);
                    loans.entry(host).or_default().push(Loan { job: j.job_id.clone(), att: j.current_attempt_id.clone(), kinds: BTreeMap::from([(Kind::Land, lent)]),
                        least: own == 0, restartable: bump, own, held: j.allocated_cores, started, running: j.state == JobState::Running, yielding, past_width: !bump });
                }
            }
            // A waiter's short was read by the free-core count from the node's reading; where that reading predates the end of
            // an attempt there (a stop already confirmed, a job that finished), the cores it held are the waiter's already
            // and no borrower is asked for them again. By claims (no fresh reading, a stall) an ended attempt holds none.
            let stall_bar = self.stall_bar(snap);
            let freed: BTreeMap<String, u32> = if self.admit_by_measured(snap) {
                snap.nodes.values().filter(|n| Self::reading_age(&self.config, n, now).is_ok() && n.measured_idle_pct.is_some_and(f64::is_finite)
                    && n.io_pressure_full_pct.is_none_or(|p| p <= stall_bar) && n.memory_pressure_full_pct.is_none_or(|p| p <= stall_bar))
                    .map(|n| (n.host.clone(), Self::ended_since_reading(snap, n))).filter(|(_, c)| *c > 0).collect()
            } else { BTreeMap::new() };
            let mut guaranteed_blocked_set: BTreeSet<(String, Kind)> = BTreeSet::new();
            if self.admit_by_measured(snap) {
                for ((host, kind), (_, who)) in &needs {
                    if !matches!(kind, Kind::Land | Kind::Project) { continue; }
                    let (Some(node), Some(waiter)) = (snap.nodes.get(host), who.as_deref().and_then(|id| snap.jobs.get(id))) else { continue };
                    let measured = Self::reading_age(&self.config, node, now).is_ok()
                        && node.measured_idle_pct.is_some_and(|p| p.is_finite())
                        && node.io_pressure_full_pct.is_none_or(|p| p <= stall_bar)
                        && node.memory_pressure_full_pct.is_none_or(|p| p <= stall_bar);
                    if !measured { continue; }
                    let sched = if self.config.effective_scheduler_host() == Some(host.as_str()) {
                        self.config.effective_scheduler_reserve().min(node.total_cores)
                    } else { 0 };
                    let node_res = Self::node_reserve_threads(node).min(node.total_cores);
                    let disk_calm = node.io_pressure_full_pct.is_some_and(|p| p.is_finite() && p <= stall_bar);
                    let threads_lent = if disk_calm { crate::reserves::lendable(node_res, 0.0, policy.share(Kind::Threads)) } else { 0 };
                    let land_res = if self.job_takes_land_reserve(waiter) { 0 } else { self.land_reserve_unused(snap, host, &waiter.job_id, false).0.min(node.total_cores) };
                    let keep = node_res.saturating_sub(threads_lent).saturating_add(sched).min(node.total_cores).max(land_res);
                    let booked = snap.bookings.holding(host, now).filter(|b| !job_draws_booking(b, waiter))
                        .filter_map(|b| b.booked_cores().map(|c| self.undrawn_cores(snap, b, u32::try_from(c).unwrap_or(node.total_cores))))
                        .fold(0, u32::saturating_add);
                    let wanted = self.wanted_cores(host, now);
                    let schedulable = node.total_cores.saturating_sub(keep).saturating_sub(booked).saturating_sub(wanted);
                    let guaranteed = self.guaranteed_on_host(snap, host, &waiter.job_id);
                    if guaranteed.saturating_add(waiter.min_cores) > schedulable {
                        guaranteed_blocked_set.insert((host.clone(), *kind));
                    }
                }
            }
            (policy, self.grant_policy(snap), max_age_s, loans, needs, guaranteed_blocked_set, freed, woke, sent_back)
        };
        let mut moved = false;
        let mut stops: Vec<(String, String, Kind, String, Option<String>)> = Vec::new();
        for ((host, kind), (need, who)) in needs {
            let Some(list) = loans.get_mut(&host) else { continue };
            let mut mine: Vec<&mut Loan> = list.iter_mut().filter(|l| l.kinds.contains_key(&kind)).collect();
            if kind == Kind::Game {
                for l in &mine {
                    if stops.iter().any(|(id, ..)| id == &l.job) { continue; }
                    if let (Some(why), Some(att)) = (sent_back.get(&l.job), l.att.clone()) { stops.push((l.job.clone(), att, kind, why.clone(), None)); }
                }
            }
            // A single waiter may own both land and a project floor. Game loans overlay
            // the entire original grant, so any confirmed shrink also reduces game demand.
            let credit = who.as_ref().map(|id| (host.clone(), id.clone()));
            let paid = if kind.whole_node() {
                mine.iter().map(|l| l.kinds[&kind].saturating_sub(l.held)).sum()
            } else {
                credit.as_ref().and_then(|key| returned.get(key)).copied().unwrap_or(0)
            };
            let mut need = need.saturating_sub(paid);
            // A waiter's short (land, a project floor) counts cores freed since the reading as busy: they are its already.
            if matches!(kind, Kind::Land | Kind::Project) {
                if let Some(f) = freed.get_mut(&host) { let take = (*f).min(need); (*f, need) = (*f - take, need - take); }
            }
            if need == 0 { continue; }
            if mine.is_empty() { continue; }
            // A game sends back the youngest first: they lose the least work. The other owners take the largest loan first.
            let size = |l: &Loan| if kind == Kind::Game { 0 } else { l.kinds[&kind] };
            mine.sort_by(|a, b| size(b).cmp(&size(a)).then(b.started.cmp(&a.started)).then(a.job.cmp(&b.job)));
            // A borrower already stopping gives its whole claim back once its attempt ends.
            // Overlapping claims can pick the same attempt in this round. Count it once and
            // never send two stops or overwrite the first yield marker.
            let pending = |l: &Loan| l.yielding.is_some() || stops.iter().any(|(id, ..)| id == &l.job);
            let mut left = need.saturating_sub(mine.iter().filter(|l| pending(l)).map(|l| l.held).sum());
            mine.retain(|l| !pending(l));
            let age_cap_ms = policy.age_cap_s(kind, max_age_s).map(|s| s.saturating_mul(1000));
            // A waiting job (land, a project floor's owner) starts only once its whole short is free: a stop that cannot seat
            // it loses the borrower's work and starts nothing. Taking back what it can is for an owner with no job waiting (a
            // game, a booking), whose load is the need.
            let owner_first = age_cap_ms.is_none() && who.is_none();
            // A game or interactive loan covers the whole grant, but only that owner may stop a strict gate or take its
            // own project floor. Other owners sharing the record can only shrink such work, even on legacy least loans.
            let lent_least = |l: &Loan| l.least && (kind.whole_node() || l.restartable);
            let stoppable = |l: &Loan| l.running && kind.may_stop() && lent_least(l) && age_cap_ms.is_none_or(|cap| now.saturating_sub(l.started) <= cap);
            let least_of = |l: &Loan| -> Option<u32> {
                let states = self.grant_states.lock().ok()?;
                let st = states.get(&l.job).filter(|st| st.grant_by.is_none())?;
                let (least, _) = grant_release::core_range(&st.ask, &grants)?;
                // A job over its own floor gives back the cores past it by a shrink, not a stop, so the width a gate keeps
                // (job.gate_keeps_width) yields to the floor: the stop it replaces took the whole grant. So does a pre-gate past
                // the train's bump age (`past_width`): a shrink to its least is all the train may take, and the width alone would
                // give it nothing.
                let width = if l.own > 0 || l.past_width { 0 } else { grant_release::protected_width(st, &grants) };
                Some(least.max(grants.grant_release_floor_cores).max(width))
            };
            // Each running loan's shrink room: down to its least, at most what this reserve lent it. Game loans stop whole
            // when the player's load rises, and a least-borrower whose waiting owner is blocked by guaranteed claims cannot
            // free guaranteed cores by shrinking down to its least; other elastic loans shrink toward their least first.
            let guaranteed_blocked = guaranteed_blocked_set.contains(&(host.clone(), kind));
            let remaining = left;
            let mut open: Vec<_> = mine.into_iter().map(|l| {
                let shrink = if !l.running || (lent_least(l) && (kind.whole_node() || guaranteed_blocked)) {
                    0
                } else {
                    least_of(l).map_or(0, |least| l.held.saturating_sub(least)).min(l.kinds[&kind])
                };
                (l, shrink)
            }).collect();
            open.sort_by_key(|(l, _)| lent_least(l));
            // For a waiting job's short, the smallest stop that covers it loses the least work: of the loans whose least was lent,
            // those one stop of which covers what is left go first, smallest first; then the rest, largest first.
            if who.is_some() {
                open.sort_by_key(|(l, _)| (lent_least(l), if l.held >= remaining { (0, l.held) } else { (1, u32::MAX - l.held) }));
            }
            let cover: u32 = open.iter().map(|(l, shrink)| if stoppable(l) { l.held } else { *shrink }).sum();
            let mut shrink_cover: u32 = open.iter().map(|(_, s)| *s).sum();
            let mut rem_cover = cover;
            let mut why = format!("{} reserve on {host} wants {need} cores back (crate::reserves, placement.reserves {} record, yield_s {})", kind.word(), kind.word(), policy.yield_s(kind));
            if let Some(w) = woke.get(&host).filter(|_| kind == Kind::Interactive) { why = format!("{why}: {w}"); }
            for (l, shrink) in open {
                if left == 0 { break; }
                let my_cover = if stoppable(l) { l.held } else { shrink };
                // Shrinks first; a stop only when the shrinks cannot cover the owner, and only when the stops can.
                if shrink_cover < left && stoppable(l) && (owner_first || rem_cover >= left) {
                    if let Some(att) = l.att.clone() {
                        stops.push((l.job.clone(), att, kind, why.clone(), who.clone()));
                        left = left.saturating_sub(l.held);
                        shrink_cover = shrink_cover.saturating_sub(shrink);
                        rem_cover = rem_cover.saturating_sub(my_cover);
                        continue;
                    }
                }
                // Once visited, this loan's planned shrink is no longer available to later loans, even if refused or partial.
                shrink_cover = shrink_cover.saturating_sub(shrink);
                let mut freed = 0u32;
                if shrink > 0 {
                    let give = shrink.min(left);
                    if let Some(applied) = self.shrink_grant((&l.job, l.att.as_deref()), l.held, l.held - give, &why, moment_s, ShrinkFor::Reserve(kind)) {
                        freed = l.held.saturating_sub(applied);
                        l.held = applied; // The next reserve must start from this grant, not the snapshot.
                        if let Some(key) = &credit { *returned.entry(key.clone()).or_default() += freed; }
                        left = left.saturating_sub(freed);
                        moved |= freed > 0;
                    }
                }
                // If a stoppable loan's shrink was refused or partial and remaining shrinks can no longer cover `left`, stop it.
                if left > 0 && shrink_cover < left && stoppable(l) && (owner_first || rem_cover.saturating_sub(freed) >= left) {
                    if let Some(att) = l.att.clone() {
                        stops.push((l.job.clone(), att, kind, why.clone(), who.clone()));
                        left = left.saturating_sub(l.held);
                    }
                }
                rem_cover = rem_cover.saturating_sub(my_cover);
            }
            if left > 0 && cover < remaining {
                eprintln!("fabd: reserve yield: {host}'s {} reserve stays short {left} of {need} cores: its borrowers can give back only {cover} (shrinks, and stops of work fab may stop under placement.preempt_max_age_s and placement.pregate_bump_max_age_s)", kind.word());
            }
        }
        // Mark each stop on its job before it is sent: the job keeps its claim until that attempt ends.
        let mut send: Vec<(String, String, Option<PersistedStopTarget>, bool)> = Vec::new();
        if let Ok(mut guard) = self.store.lock() {
            let mut changed = false;
            for (job_id, att, kind, why, who) in stops {
                let target = guard.snapshot().jobs.get(&job_id).and_then(|j| self.persisted_stop_target(guard.snapshot(), j));
                let Some(j) = guard.snapshot_mut().jobs.get_mut(&job_id).filter(|j| j.current_attempt_id.as_deref() == Some(att.as_str()) && j.state == JobState::Running) else { continue };
                // A racing round may have marked this attempt since the snapshot. Only the
                // retry path may send it again, after the configured yield interval.
                if j.extra.get(YIELD_KEY).and_then(|y| y.get("attempt")).and_then(Value::as_str) == Some(att.as_str()) { continue; }
                j.extra.insert(YIELD_KEY.to_owned(), json!({ "attempt": att, "host": j.assigned_host, "kind": kind.word(), "why": why, "for": who, "asked_ms": now, "sent_ms": now }));
                j.updated_ms = now; j.revision = j.revision.saturating_add(1);
                eprintln!("fabd: reserve yield: STOP {job_id} ({}), {why}: it keeps its claim until attempt {att} ends", kind.word());
                send.push((job_id, att, target, false));
                changed = true;
            }
            // A stop not confirmed within its kind's yield_s is sent again, to the node's persisted attempt too.
            for list in loans.values() {
                for l in list {
                    let (Some((kind, sent)), Some(att)) = (&l.yielding, &l.att) else { continue };
                    let yield_ms = Kind::from_word(kind).map_or(60, |k| policy.yield_s(k)).saturating_mul(1000);
                    if now.saturating_sub(*sent) < yield_ms { continue; }
                    // A cancelled attempt may already have requeued and started elsewhere while the
                    // round was unlocked. Never derive the old retry's target from its successor.
                    let Some(j) = guard.snapshot().jobs.get(&l.job).filter(|j| j.state == JobState::Running
                        && j.current_attempt_id.as_ref() == Some(att)
                        && j.extra.get(YIELD_KEY).is_some_and(|y| y.get("attempt").and_then(Value::as_str) == Some(att.as_str())
                            && y.get("sent_ms").and_then(Value::as_u64).unwrap_or(0) == *sent)) else { continue };
                    let target = self.persisted_stop_target(guard.snapshot(), j);
                    let Some(y) = guard.snapshot_mut().jobs.get_mut(&l.job).and_then(|j| j.extra.get_mut(YIELD_KEY)).and_then(Value::as_object_mut) else { continue };
                    y.insert("sent_ms".to_owned(), json!(now));
                    changed = true;
                    eprintln!("fabd: reserve yield: {} has not stopped within its placement.reserves {kind} record's yield_s: stop sent again; it keeps its claim", l.job);
                    send.push((l.job.clone(), att.clone(), target, true));
                }
            }
            if changed && guard.commit().is_err() { return moved; }
        }
        for (job_id, att, target, again) in send {
            let sent = self.executor.cancel_attempt(&att);
            if !matches!(sent, Ok(true)) || again {
                if let Some((h, keys, ex)) = target {
                    for k in keys { let _ = self.executor.cancel_persisted_attempt(&h, &k, ex.as_deref()); }
                }
            }
            if let Err(e) = sent { eprintln!("fabd: reserve yield: the stop of {job_id} (attempt {att}) was not sent: {}; it keeps its claim and is asked again", e.message); }
            moved = true;
        }
        moved
    }

    /// fab's own busy cores on `host`: each live job's CPU rate over the readings its node made (`grant_release::window_rate` of `node_readings`), never a launch reading's whole-life mean, which says nothing of its load now.
    fn fab_busy_on_host(&self, snap: &StoreSnapshot, host: &str, covered_at: Option<u64>, at_claim: impl Fn(&JobRecord) -> bool) -> f64 {
        let Ok(samples) = self.cpu_samples.lock() else { return 0.0 };
        let live = self.live_job_ids(snap);
        live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host))
            .filter(|j| covered_at.is_none_or(|at| !Self::uncovered_start(snap, j, at)))
            .filter_map(|j| samples.get(&j.job_id).and_then(|s| grant_release::window_rate(grant_release::node_readings(s)))
                .or_else(|| at_claim(j).then_some(f64::from(j.allocated_cores)))).sum()
    }

    /// What the borrowers on `node` hold of the reserves `lent_by` names (crate::reserves::BORROW_KEY), at most `cap`. A
    /// borrower's use fills its own cores first; one the node's reading does not show yet counts at its whole claim, as
    /// `uncovered_cores` counts it, and one with too few readings counts none.
    fn on_loan(&self, snap: &StoreSnapshot, node: &NodeRecord, exclude: &str, cap: u32, lent_by: impl Fn(crate::reserves::Kind) -> bool) -> OnLoan {
        let Ok(samples) = self.cpu_samples.lock() else { return OnLoan::default() };
        let (gate_min, policy) = (self.gate_minimum(snap), self.grant_policy(snap));
        let mut out = OnLoan::default();
        let live = self.live_job_ids(snap);
        for j in live.iter(snap).filter(|j| j.job_id != exclude && j.assigned_host.as_deref() == Some(node.host.as_str())) {
            let Some((_, kinds, least)) = crate::reserves::borrow_of(&j.extra).filter(|(h, _, _)| *h == node.host) else { continue };
            let lent = kinds.iter().filter(|(k, _)| lent_by(**k)).map(|(_, n)| *n).sum::<u32>().min(j.allocated_cores);
            let unseen = matches!(j.state, JobState::Dispatched | JobState::Running) && crate::probe::idle_window_covered_at_ms(node).is_some_and(|at| Self::uncovered_start(snap, j, at));
            let uses = if unseen { f64::from(j.allocated_cores) } else { samples.get(&j.job_id).and_then(|s| grant_release::window_rate(grant_release::node_readings(s))).unwrap_or(0.0) };
            out.claimed = out.claimed.saturating_add(lent);
            if least { out.least = out.least.saturating_add(lent.min(self.guaranteed_of(snap, j, gate_min, &policy))); }
            out.busy += (uses - f64::from(j.allocated_cores - lent)).clamp(0.0, f64::from(lent));
        }
        OnLoan { claimed: out.claimed.min(cap), least: out.least.min(cap), busy: out.busy.min(f64::from(cap)) }
    }

    /// (what `host`'s land reserve holds past what its owners already use of it, the cores that work holds there),
    /// `exclude` aside. A reserve holds only what its owner does not use, as a project's floor does: the owner's claims are
    /// charged beside it, so holding it whole counted them twice. `whole` charges those claims whole (admission by claims,
    /// a grant's grow room), else each one's guaranteed width.
    fn land_reserve_unused(&self, snap: &StoreSnapshot, host: &str, exclude: &str, whole: bool) -> (u32, u32) {
        let (gate_min, policy) = (self.gate_minimum(snap), self.grant_policy(snap));
        let live = self.live_job_ids(snap);
        let (held, guaranteed) = live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude && self.job_takes_land_reserve(j))
            .fold((0u32, 0u32), |(held, guaranteed), j| (held.saturating_add(j.allocated_cores), guaranteed.saturating_add(self.guaranteed_of(snap, j, gate_min, &policy))));
        (self.config.land_reserve_cores_for(host).saturating_sub(if whole { held } else { guaranteed }), held)
    }

    /// A resize and a fresh placement both charge live grants separately from this remainder.
    fn undrawn_cores(&self, snap: &StoreSnapshot, booking: &NodeBooking, cores: u32) -> u32 {
        if booking.book_id().is_none() || cores == 0 { return cores; }
        cores.saturating_sub(self.booking_claims(snap, booking))
    }

    /// A loan and its reclaim use the same live draws. Only legacy reservations count untagged holder CI.
    fn booking_claims(&self, snap: &StoreSnapshot, booking: &NodeBooking) -> u32 {
        let live = self.live_job_ids(snap);
        live.iter(snap).filter(|j| j.assigned_host.as_deref() == Some(booking.host.as_str()) && job_draws_booking(booking, j))
            .map(|j| j.allocated_cores).sum()
    }

    /// One of a project floor's owner jobs waits short of cores on `host` (its claim wait): the floor lends nothing new there.
    fn project_waits_on(&self, host: &str, row: &crate::reserves::ProjectReserve) -> bool {
        self.claim_waits.lock().is_ok_and(|w| w.values().any(|w| row.owns(&w.project) && w.shorts.iter().any(|s| s.host == host)))
    }

    /// The owner's (allocated, guaranteed) claims on `host`, excluding the ask under consideration.
    /// The cores outranked grants have given back to waiting job `job_id` on `host` (`wait_credit`): what admission credits
    /// an exact ask short by the reading.
    fn reclaimed_for(&self, job_id: &str, host: &str) -> u32 {
        self.wait_credit.lock().map_or(0, |a| a.get(&(job_id.to_owned(), host.to_owned())).copied().unwrap_or(0))
    }

    /// The cores of its own project's floors on `host` (placement.reserves project records) that `job`'s grant holds as their
    /// owner, never as another reserve's borrower: the floors' cores less what its project's jobs there that started before it
    /// hold (earliest attempt first, then job id), at most its grant. The yield round lends and takes back only the rest.
    fn own_floor_cores(&self, snap: &StoreSnapshot, policy: &crate::reserves::Policy, host: &str, job: &JobRecord) -> u32 {
        let floor = policy.floors().iter().filter(|r| r.host == host && r.owns(&job.project)).fold(0u32, |n, r| n.saturating_add(r.cores));
        if floor == 0 { return 0; }
        let order = |j: &JobRecord| (j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).map_or(u64::MAX, |a| a.started_ms), j.job_id.clone());
        let mine = order(job);
        let live = self.live_job_ids(snap);
        let before = live.iter(snap)
            .filter(|j| j.job_id != job.job_id && j.assigned_host.as_deref() == Some(host) && j.project == job.project && order(j) < mine)
            .fold(0u32, |n, j| n.saturating_add(j.allocated_cores));
        floor.saturating_sub(before).min(job.allocated_cores)
    }

    fn project_claims_on_host(&self, snap: &StoreSnapshot, host: &str, row: &crate::reserves::ProjectReserve, exclude: &str) -> (u32, u32) {
        let (gate_min, policy) = (self.gate_minimum(snap), self.grant_policy(snap));
        let live = self.live_job_ids(snap);
        live.iter(snap).filter(|j| j.job_id != exclude && j.assigned_host.as_deref() == Some(host) && row.owns(&j.project))
            .fold((0u32, 0u32), |(held, guaranteed), j| (held.saturating_add(j.allocated_cores), guaranteed.saturating_add(self.guaranteed_of(snap, j, gate_min, &policy))))
    }

    /// Wave 2 D: what the land and p0 jobs waiting short on `host` ask to be kept there: the leasts of those
    /// that keep their cores there (`core_hold`), added up. The land reserve grows to it while they wait, so no new work but
    /// land work takes the cores they wait for, and lends nothing new (live case 5: the reserve sized by what gates book).
    /// `first_only`: only a land job at a reserve priority (`ClaimWait::land_first`), what land work below it yields to.
    /// With placement.land.hold_max_s 0, the largest least of those least short there.
    /// `long`: the hold of a job that waited long (`waited_long`) and is as urgent as `rank` or more so.
    fn land_hold_on(&self, policy: &crate::reserves::Policy, host: &str, exclude: &str, first_only: bool, rank: usize) -> LandHold {
        let Ok(waits) = self.claim_waits.lock() else { return LandHold::default() };
        let mine = waits.iter().filter(|(_, w)| if first_only { w.land_first } else { w.land_reserve || if w.land_first { w.rank < rank } else { w.rank <= rank && w.hold.is_some() } })
            .filter(|(id, _)| id.as_str() != exclude).map(|(_, w)| w);
        if policy.land_hold_max_s == 0 {
            return LandHold { cores: mine.filter(|w| (w.land_reserve || w.land_first) && w.least_short().is_some_and(|s| s.host == host)).map(|w| w.least).max().unwrap_or(0), ..LandHold::default() };
        }
        mine.filter_map(|w| w.hold.as_ref().filter(|h| h.host == host).map(|h| (w.land_reserve, h))).fold(LandHold::default(), |sum, (land, h)| LandHold {
            cores: sum.cores.saturating_add(if land { h.cores } else { 0 }), long: sum.long.saturating_add(if land { 0 } else { h.cores }), past_floor: sum.past_floor || h.past_floor,
            fill_ms: match (sum.fill_ms, h.fill_ms) { (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b) },
        })
    }

    /// Whether `job`, neither land nor p0 work, has waited past placement.hold_after_wait_s, so that it keeps the cores that
    /// come free on one node. A strict pin has its own hold, and background work never keeps cores from other work.
    fn waits_long(&self, policy: &crate::reserves::Policy, job: &JobRecord, now: u64) -> bool {
        policy.hold_after_wait_s > 0 && policy.land_hold_max_s > 0 && job.waited_ms(now) / 1000 >= policy.hold_after_wait_s && !self.serves_first(job)
            && crate::priority_rank(&job.priority) <= crate::priority_rank(crate::DEFAULT_JOB_PRIORITY) && !(job.strict && job.pin_host.is_some())
    }

    /// Whether `job` waited long (`waits_long`) and no other such job keeps any cores now: one hold in the whole pool, so the
    /// work turned away starts on the other nodes.
    fn waited_long(&self, snap: &StoreSnapshot, policy: &crate::reserves::Policy, job: &JobRecord, now: u64) -> bool {
        self.waits_long(policy, job, now) && !self.live_job_ids(snap).iter(snap).any(|j| j.job_id != job.job_id && j.state == JobState::Accepted && !self.serves_first(j)
            && j.extra.get(CORE_HOLD_KEY).and_then(|v| CoreHold::deserialize(v).ok())
                .is_some_and(|h| h.host.is_some() && now.saturating_sub(h.since_ms) / 1000 < policy.land_hold_max_s))
    }

    /// The one node whose freed cores stay with `job`, a land or p0 job this pass refused (or one that waited long:
    /// `waited_long`, on the node expected to free its least first, and only one that does within the time), for at most
    /// placement.land.hold_max_s from its first hold. The node it holds stays while the job could still start there once
    /// cores come free (`pin_can_drain`, its hot disk, and this pass refused it there by a rule running jobs' ends lift);
    /// a change of node keeps the start of the first hold. Else the node expected to finish it first: its running jobs' ends (or
    /// placement.land.floor_wait_estimate_s) plus its run there; with no learned wall the one it is least short on, ties by
    /// name. The node kept calm for a land gate goes before both.
    ///
    /// Land work below a reserve priority holds on at most placement.land.hold_normal_nodes nodes together.
    /// Jobs go in dispatch order, so what is held already is held for jobs before this one: beside them it takes a node only
    /// if the node is expected to free the sum within the time left, else the next one. It is asked again only when more is
    /// held before it than when it took the node (an estimate that lapses moves nobody).
    /// `shorts`, `refused`: what this pass was short of and refused by; `past_floor`: admission leaves the idle floor beside it.
    #[allow(clippy::too_many_arguments)]
    fn core_hold(&self, store: &dyn FabStore, job: &JobRecord, shorts: &[Short], refused: &[(Option<String>, String, u32)], least: u32, past_floor: bool, now: u64) -> CoreHoldNow {
        let snap = store.snapshot();
        let policy = crate::reserves::Policy::read(&snap.settings, &self.config.extra);
        let (max_s, first) = (policy.land_hold_max_s, self.land_first_job(job));
        let land = self.serves_first(job);
        if max_s == 0 || !land && !self.waited_long(snap, &policy, job, now) { return CoreHoldNow::default(); }
        let key = crate::reserves::LAND_HOLD_MAX_KEY;
        let prior = job.extra.get(CORE_HOLD_KEY).and_then(|v| CoreHold::deserialize(v).ok());
        let since_ms = prior.as_ref().map_or(now, |p| p.since_ms);
        let left_s = max_s.saturating_sub(now.saturating_sub(since_ms) / 1000);
        if left_s == 0 {
            let note = prior.and_then(|p| p.host).map(|host| format!("the {least} cores kept for it on {host} are given up after {max_s} s ({key}): new work may take them"));
            return CoreHoldNow { note, ..CoreHoldNow::default() };
        }
        let (mut before, mut normal) = (BTreeMap::<String, u32>::new(), BTreeSet::<String>::new());
        if let Ok(waits) = self.claim_waits.lock() {
            for (_, w) in waits.iter().filter(|(id, _)| **id != job.job_id) {
                let Some(h) = w.hold.as_ref().filter(|_| w.land_reserve || w.land_first || !land) else { continue };
                *before.entry(h.host.clone()).or_default() += h.cores;
                if w.land_reserve && !w.land_first { normal.insert(h.host.clone()); }
            }
        }
        let open = |host: &str| first || !land || normal.contains(host) || (normal.len() as u64) < policy.land_hold_normal_nodes;
        let beside = |host: &str| before.get(host).copied().unwrap_or(0);
        let free = |host: &str| shorts.iter().find(|s| s.host == host).map_or(0, |s| least.saturating_sub(s.cores));
        let able = |host: &str| snap.nodes.get(host).is_some_and(|n| self.pin_can_drain(store, n, job, now) && self.hot_disk_seats(store, n, job, now));
        // When the node has freed this job's least beside what is held before it, in seconds.
        let fills = |host: &str| {
            let need = beside(host).saturating_add(least);
            if free(host) >= need { return Some(0.0); }
            let speed = self.node_speed_now(snap, snap.nodes.get(host)?, now);
            self.release_wait_s(snap, host, free(host), need, speed, &job.job_id, now as f64 / 1000.0).map(|(s, _)| s)
        };
        let gives = |host: &str| beside(host) == 0 || fills(host).is_some_and(|s| s <= left_s as f64);
        let curable = |host: &str| shorts.iter().any(|s| s.host == host) || refused.iter()
            .any(|(h, rule, _)| h.as_deref() == Some(host) && crate::pass_overs::HOLD_CURABLE_RULES.contains(&rule.as_str()));
        let kept = prior.as_ref().and_then(|p| p.host.clone().map(|h| (h, p.beside)))
            .filter(|(h, was)| open(h) && curable(h) && able(h) && (beside(h) <= *was || gives(h)));
        // One node for both holds of a land gate: the one kept to run calm for it (`calm_hold`) goes first.
        let calm = self.calm_kept.lock().ok().and_then(|k| k.get(&job.job_id).cloned())
            .filter(|h| open(h) && curable(h) && able(h) && gives(h)).map(|h| { let was = beside(&h); (h, was) });
        let taken = calm.or(kept).or_else(|| {
            if !land {
                return shorts.iter().filter(|s| able(&s.host)).filter_map(|s| fills(&s.host).filter(|at| *at <= left_s as f64).map(|at| (at, s)))
                    .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cores.cmp(&b.1.cores)).then(a.1.host.cmp(&b.1.host)))
                    .map(|(_, s)| (s.host.clone(), beside(&s.host)));
            }
            let mut near: Vec<&Short> = shorts.iter().collect();
            near.sort_by(|a, b| a.cores.cmp(&b.cores).then(a.host.cmp(&b.host)));
            if near.iter().all(|s| s.run_s.is_some()) {
                near.sort_by_cached_key(|s| s.run_s.unwrap_or(0) + fills(&s.host).map_or(policy.land_floor_wait_s, |w| w.ceil() as u64));
            }
            near.into_iter().find(|s| open(&s.host) && able(&s.host) && gives(&s.host)).map(|s| (s.host.clone(), beside(&s.host)))
        });
        let Some((host, beside)) = taken else {
            return CoreHoldNow { record: prior.map(|p| CoreHold { host: None, ..p }), ..CoreHoldNow::default() };
        };
        CoreHoldNow {
            note: Some(format!("{least} cores that come free on {host} stay for it, for at most {left_s} s more ({key}); running work uses them until it starts")),
            held: Some(HeldCores { host: host.clone(), cores: least, past_floor, fill_ms: fills(&host).map(|s| now.saturating_add((s * 1000.0) as u64)) }),
            record: Some(CoreHold { host: Some(host), since_ms, beside }),
        }
    }

    /// Commit a confirmed shrink for a reserve, p0 or idle claim to the job and its attempt together.
    fn commit_grant(&self, job_id: &str, att: Option<&str>, applied: u32, why: &str, target: ShrinkFor<'_>) -> bool {
        let Ok(mut g) = self.store.lock() else { return false };
        let gate_min = self.gate_minimum(g.snapshot());
        let ramp_before = g.snapshot().jobs.get(job_id).map_or(0.0, |j| self.ramp_now(g.snapshot(), j));
        // The resize runs without the store lock. Its reply belongs to the same running attempt, not a
        // terminal row or a replacement attempt that acquired this job while the node was answering.
        let Some(j) = g.snapshot_mut().jobs.get_mut(job_id).filter(|j| {
            j.state == JobState::Running && j.current_attempt_id.as_deref() == att
        }) else { return false };
        let freed = j.allocated_cores.saturating_sub(applied);
        let host = j.assigned_host.clone();
        Self::apply_grant_resize(j, applied, match target { ShrinkFor::Reserve(k) => Some(k), _ => None }, gate_min);
        j.extra.insert("claimed_cores".to_owned(), json!(applied));
        j.extra.insert("grant_move_why".to_owned(), json!(why));
        j.updated_ms = now_ms();
        j.revision = j.revision.saturating_add(1);
        if let Some(aid) = att { if let Some(a) = g.snapshot_mut().attempts.get_mut(aid) { a.cores = applied; } }
        if g.commit().is_err() { return false; }
        if let (ShrinkFor::Waiter(id), Some(host)) = (target, host) {
            // Every return satisfies this round's ask. A start the CPU reading has not seen already
            // gives the same cores back through uncovered_cores, and one not yet ramped what its ramp fell by; never add
            // them to admission twice.
            let snap = g.snapshot();
            let uncovered = snap.nodes.get(&host).and_then(crate::probe::idle_window_covered_at_ms)
                .is_some_and(|at| Self::uncovered_start(snap, &snap.jobs[job_id], at));
            let ramp_fell = (ramp_before - self.ramp_now(snap, &snap.jobs[job_id])).max(0.0);
            let credit = (f64::from(freed) - ramp_fell + 1e-9).floor().max(0.0) as u32;
            if let Ok(mut waits) = self.claim_waits.lock() {
                if let Some(w) = waits.get_mut(id).filter(|w| w.shorts.iter().any(|s| s.host == host)) {
                    if !uncovered { *w.reclaim_asks.entry(host.clone()).or_default() += credit; }
                    *w.asked.entry(host).or_default() += freed;
                }
            }
        }
        true
    }

    /// Claim capacity after inventory, scheduler and land reserves (`land`: what the land reserve holds there against work
    /// that is not its owner's), before bookings and running jobs.
    fn unbooked_capacity(&self, node: &NodeRecord, job: &JobRecord, land: u32) -> u32 {
        let host = node.host.as_str();
        let sched = if self.config.effective_scheduler_host() == Some(host) { self.config.effective_scheduler_reserve() } else { 0 };
        let own = Self::node_reserve_threads(node).saturating_add(sched);
        let land = if self.job_takes_land_reserve(job) { 0 } else { land };
        node.total_cores.saturating_sub(own.max(land))
    }

    /// Record the job's low water mark at dispatch and on confirmed moves, never the zero between
    /// attempts. Remember the policy at the breach: a later growth or setting change cannot erase it.
    fn record_grant(job: &mut JobRecord, cores: u32, gate_min: u32) {
        if cores == 0 { return; }
        let low = job.extra.get("grant_min_seen").and_then(Value::as_u64).unwrap_or(u64::MAX);
        if u64::from(cores) < low { job.extra.insert("grant_min_seen".into(), json!(cores)); }
        if job.priority == "p0" && cores < gate_min.min(job.max_cores) {
            job.extra.entry("grant_below_floor".to_owned()).or_insert_with(|| json!(gate_min));
        }
    }

    /// Repay only what the live grant actually released, in the same commit as the resize.
    /// The requesting reserve comes first, then undo placement attribution in reverse order.
    fn apply_grant_resize(job: &mut JobRecord, applied: u32, target: Option<crate::reserves::Kind>, gate_min: u32) {
        use crate::reserves::{borrow_doc, borrow_of, Kind, BORROW_KEY};
        let mut released = job.allocated_cores.saturating_sub(applied);
        Self::record_grant(job, applied, gate_min);
        job.allocated_cores = applied;
        let Some((host, mut kinds, least)) = borrow_of(&job.extra) else { return };
        if job.assigned_host.as_deref() != Some(host.as_str()) { return; }

        // A whole-node owner (a game, a light node's user) covers the whole grant, including cores also lent by another reserve.
        for (_, whole) in kinds.iter_mut().filter(|(k, _)| k.whole_node()) { *whole = applied; }
        for kind in target.into_iter().chain(Kind::ALL.into_iter().rev()) {
            if released == 0 { break; }
            if kind.whole_node() { continue; }
            let Some(loan) = kinds.get_mut(&kind) else { continue };
            let paid = released.min(*loan);
            *loan -= paid;
            released -= paid;
        }
        kinds.retain(|_, n| *n > 0);
        if kinds.is_empty() {
            job.extra.remove(BORROW_KEY);
        } else {
            job.extra.insert(BORROW_KEY.to_owned(), borrow_doc(&host, &kinds, least));
        }
    }

    /// The cores a running job's grant may grow to on its node: the more of its node's claim capacity (threads less applicable
    /// reserves, bookings, project floors, game holds and outside demand) past its other claims, and of what the node reads
    /// free (`measured_grow_room`). None when fabd has no record for the job's node.
    fn grow_room(&self, store: &dyn FabStore, job: &JobRecord) -> Option<u32> {
        let host = job.assigned_host.as_deref()?;
        let snap = store.snapshot();
        let node = snap.nodes.get(host)?;
        if job.extra.contains_key(crate::reserves::YIELD_KEY) { return Some(0); }
        let now = now_ms();
        let (used, _) = self.used_cores_on_host_live(snap, host);
        let other = used.saturating_sub(job.allocated_cores);
        let booked = snap.bookings.holding(host, now).filter(|b| !job_draws_booking(b, job))
            .map(|b| match b.booked_cores() {
                Some(cores) => self.undrawn_cores(snap, b, u32::try_from(cores).unwrap_or(node.total_cores)),
                None if b.is_whole() => node.total_cores,
                None => 0,
            }).fold(0, u32::saturating_add);
        let wanted = self.wanted_cores(host, now);
        let policy = crate::reserves::Policy::read(&snap.settings, &self.config.extra);
        let mut project_cores = 0u32;
        for r in policy.floors().iter().filter(|r| r.host == host && !r.owns(&job.project)) {
            let (owner_held, _) = self.project_claims_on_host(snap, host, r, &job.job_id);
            project_cores = project_cores.saturating_add(r.cores.saturating_sub(owner_held)).min(node.total_cores);
        }
        // A land or p0 job waiting short here is still kept the reserve, whatever its running fellows use.
        let land = self.land_reserve_unused(snap, host, &job.job_id, true).0
            .max(self.land_hold_on(&policy, host, &job.job_id, false, 0).cores.min(self.config.land_reserve_cores_for(host)));
        let mut capacity = self.unbooked_capacity(node, job, land);
        let held_out = booked.saturating_add(project_cores).saturating_add(wanted);
        if wanted > 0 && self.is_local_process_node(node) {
            capacity = capacity.min(node.total_cores.saturating_sub(self.local_reserve_threads()).max(1));
        }
        capacity = capacity.saturating_sub(booked).saturating_sub(project_cores).saturating_sub(wanted);
        if snap.node_holds.get(host).is_some_and(|h| crate::node_drain::live(h, now) && policy.is_game_hold(h)) {
            // The same borrowers placement lends a game's loan to (crate::reserves::Policy::game_borrower).
            let quiet = crate::gate_calm::asks_quiet(&job.extra);
            let kind = self.kind_needs(snap, job);
            let gate = kind.cores == Cores::Gate;
            let borrower = kind.borrow && !self.job_takes_land_reserve(job) && job.priority != "p0" && self.restartable(snap, job);
            let can_borrow_game = policy.game_borrower(borrower, gate, quiet)
                && crate::reserves::borrow_of(&job.extra).is_some_and(|(h, kinds, _)| h == host && kinds.contains_key(&crate::reserves::Kind::Game));
            let game_cap = if can_borrow_game {
                let busy = Self::reading_age(&self.config, node, now).ok()
                    .and(node.measured_idle_pct).filter(|p| p.is_finite())
                    .map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * f64::from(node.total_cores));
                let outside = busy.map(|b| (b - self.fab_busy_on_host(snap, host, crate::probe::idle_window_covered_at_ms(node), |_| false)).max(0.0));
                outside.map_or(0, |o| crate::reserves::lendable(node.total_cores, o, policy.share(crate::reserves::Kind::Game)))
            } else {
                0
            };
            capacity = capacity.min(game_cap);
        } else if let Some(p) = crate::light_node::profile(node) {
            // A light node's interactive user lends at most the interactive record's share of what it leaves idle, and a job
            // there never grows past the profile's job_cores_max (crate::light_node).
            let lent_here = crate::reserves::borrow_of(&job.extra).is_some_and(|(h, kinds, _)| h == host && kinds.contains_key(&crate::reserves::Kind::Interactive));
            let cap = if lent_here && policy.lend && crate::light_node::owner_wakes(&p, node, now, self.config.reading_max_age_ms).is_none() {
                Self::reading_age(&self.config, node, now).ok().and(node.measured_idle_pct).filter(|p| p.is_finite())
                    .map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * f64::from(node.total_cores))
                    .map_or(0, |b| crate::reserves::lendable(node.total_cores, (b - self.fab_busy_on_host(snap, host, crate::probe::idle_window_covered_at_ms(node), |_| false)).max(0.0), policy.share(crate::reserves::Kind::Interactive)))
            } else { 0 };
            return Some(capacity.min(cap).saturating_sub(other).min(p.job_cores_max));
        }
        let owed = self.owed_least(snap, job, &self.grant_policy(snap))
            .map_or(0, |least| least.min(capacity.saturating_sub(self.guaranteed_on_host(snap, host, &job.job_id))));
        let game = snap.node_holds.get(host).is_some_and(|h| crate::node_drain::live(h, now) && policy.is_game_hold(h));
        let measured = if game { None } else { self.measured_grow_room(snap, node, job, land, held_out, now) };
        Some(capacity.saturating_sub(other).max(owed).max(measured.unwrap_or(0).min(capacity)))
    }

    /// The cores `job` may hold by what its node reads free, as a start is admitted (placement.admit_by_measured): what
    /// it holds and the free threads above the idle floor, less the reserves (`land`), what is held for others
    /// (`held_out`), the starts the reading does not show yet and the grants moved since it. No overcommit: a job that
    /// grows uses what it holds. None where a start would go by claims: the setting off, no fresh reading, a stall.
    fn measured_grow_room(&self, snap: &StoreSnapshot, node: &NodeRecord, job: &JobRecord, land: u32, held_out: u32, now: u64) -> Option<u32> {
        let bar = self.stall_bar(snap);
        if !self.admit_by_measured(snap) || [node.io_pressure_full_pct, node.memory_pressure_full_pct].into_iter().flatten().any(|p| p > bar) { return None; }
        Self::reading_age(&self.config, node, now).ok()?;
        let (idle, at) = (node.measured_idle_pct.filter(|p| p.is_finite())?, crate::probe::idle_window_covered_at_ms(node)?);
        let (host, threads) = (node.host.as_str(), f64::from(node.total_cores));
        let starts = self.uncovered_cores(snap, host, Some(at), &job.job_id) + self.ramping_on(snap, host, Some(at), &job.job_id).iter().map(|r| r.cores).sum::<f64>();
        let moved: f64 = {
            let (states, samples) = (self.grant_states.lock().ok()?, self.cpu_samples.lock().ok()?);
            self.live_job_ids(snap).iter(snap)
                .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != job.job_id && !Self::uncovered_start(snap, j, at))
                .filter(|j| states.get(&j.job_id).and_then(|s| s.claim_since_s).is_some_and(|s| s * 1000.0 >= at as f64))
                .map(|j| (f64::from(j.allocated_cores) - samples.get(&j.job_id).and_then(|s| grant_release::latest_rate(s)).unwrap_or(0.0)).max(0.0)).sum()
        };
        let keep = f64::from(node.total_cores - self.unbooked_capacity(node, job, land)).max(self.idle_floor_pct(snap, host) / 100.0 * threads);
        let free = idle.clamp(0.0, 100.0) / 100.0 * threads - keep - f64::from(held_out) - starts - moved;
        Some(job.allocated_cores.saturating_add((free + 1e-9).floor().max(0.0) as u32))
    }

    /// Split a running job's grant using the caller's locked snapshot, including any live floor override.
    /// Missing grant state is different from a known grant waiting for its first CPU window.
    pub fn claim_decision_of(&self, snap: &StoreSnapshot, job: &JobRecord, now_s: f64) -> Option<grant_release::ClaimDecision> {
        let mut state = self.grant_states.lock().ok()?.get(&job.job_id)?.clone();
        state.idle_floor = Self::idle_floor(self.kind_needs(snap, job), job, self.gate_minimum(snap));
        let policy = self.grant_policy(snap);
        let samples = self.cpu_samples.lock().ok()?;
        let readings = samples.get(&job.job_id).map(Vec::as_slice).unwrap_or_default();
        Some(grant_release::claim_decision(&state, readings, now_s, &policy))
    }

    /// Run one full live scheduler tick: elastic grant-release round followed by queued dispatch.
    pub fn tick(&self) -> Result<Value, FabError> {
        let now_s = now_ms() as f64 / 1000.0;
        Ok(json!({ "grant_moves": self.run_grant_release_round(now_s, now_s)?.len(), "dispatched": self.dispatch_queued()? }))
    }

    /// The live ceiling (UNASKED_MAX_CORES) of a submit that names neither a least nor a most and is not p0. None: the ask
    /// takes the default most, because it named cores, is p0, or the setting stands at that default or above.
    fn unasked_ceiling(&self, snap: &StoreSnapshot, req: &SubmitRequest) -> Option<u32> {
        if req.min_cores.is_some() || req.max_cores.is_some() || crate::priority_class(&req.priority).is_ok_and(|p| p == "p0") { return None; }
        let ceiling = self.live_setting(snap, UNASKED_MAX_CORES).and_then(Value::as_u64).filter(|n| *n >= 1)
            .map_or(crate::DEFAULT_UNASKED_MAX_CORES, |n| u32::try_from(n).unwrap_or(u32::MAX));
        (ceiling < self.config.default_max_cores).then_some(ceiling)
    }

    /// Dry-run placement probe for `grant_release::hub_port_preview`.
    fn submit_core_bounds(&self, policy: &GrantReleasePolicy, req: &SubmitRequest, unasked: Option<u32>) -> (u32, u32) {
        let max_cores = req.max_cores.or(unasked).unwrap_or(self.config.default_max_cores).max(1);
        if req.extra.get("cores_exact").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            || Self::fractional_ask(&req.extra, max_cores).is_some() {
            return (max_cores, max_cores);
        }
        let min_cores = match (req.min_cores, req.max_cores) {
            (Some(min), _) if min < max_cores || req.strict => min,
            (None, None) => self.config.default_min_cores,
            (stated, _) => {
                // Its class as its record will read it (a submit's `key` is recorded as idempotency_key: keeper, push proof).
                let mut extra = req.extra.clone();
                kept_submit_fields(req, &mut extra);
                let mut ask = self.grant_ask(policy, req.land_priority, max_cores, max_cores, req.strict, &extra);
                if let Some(min) = stated { ask.cpu_min_millicores = Some(u64::from(min) * 1000); }
                grant_release::core_range(&ask, policy).map_or(stated.unwrap_or(max_cores), |(least, _)| least)
            }
        }.max(1);
        (min_cores, max_cores.max(min_cores))
    }

    fn place_ask_lease_ms(&self, snap: &StoreSnapshot) -> u64 {
        self.live_setting(snap, PLACE_ASK_LEASE_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_PLACE_ASK_LEASE_S).saturating_mul(1000)
    }

    fn place_ask_row(&self, snap: &StoreSnapshot, of: &str) -> Option<JobRecord> {
        let live = self.live_job_ids(snap);
        live.iter(snap).find(|j| j.state == JobState::Accepted && PlaceAsk::on(j).is_some_and(|a| a.of == of)).cloned()
    }

    fn end_place_ask(&self, snap: &mut StoreSnapshot, job_id: &str, reason: &str, ts: u64) {
        let Some(row) = snap.jobs.get_mut(job_id) else { return };
        row.state = JobState::Cancelled;
        row.extra.insert("reason".to_owned(), json!(reason));
        row.extra.remove("last_reason");
        (row.updated_ms, row.finished_ms, row.revision) = (ts, Some(ts), row.revision.saturating_add(1));
        self.sync_active_job(snap, job_id, false);
    }

    /// End the asks whose sender stopped asking. -> whether any ended.
    fn lapse_place_asks(&self, snap: &mut StoreSnapshot, now: u64) -> bool {
        let lease = self.place_ask_lease_ms(snap);
        let lapsed: Vec<String> = {
            let live = self.live_job_ids(snap);
            live.iter(snap).filter(|j| j.state == JobState::Accepted && PlaceAsk::on(j).is_some_and(|a| now.saturating_sub(a.asked_ms) > lease))
                .map(|j| j.job_id.clone()).collect()
        };
        for id in &lapsed {
            self.end_place_ask(snap, id, &format!("its sender has not asked for {} s ({PLACE_ASK_LEASE_KEY}): it lost its place in line", lease / 1000), now);
        }
        !lapsed.is_empty()
    }

    /// One ask of a job.preview: a --hub-port ask no node can take now stands in line until its sender's next one.
    pub(crate) fn preview_in_line(&self, actor: &str, req: &SubmitRequest, requires: &[String], pin_waited_ms: u64) -> Result<PreviewAnswer, PreviewRefusal> {
        let refusal = |why: String| grant_release::classify_preview_place_error(&PreviewPlaceError::NoNodeNow(why));
        let of = {
            let mut guard = self.lock_store().map_err(|e| refusal(e.message))?;
            let of = place_ask_of(actor, req).filter(|_| self.place_ask_lease_ms(guard.snapshot()) > 0);
            if let Some(row) = of.as_deref().and_then(|of| self.place_ask_row(guard.snapshot(), of)) {
                if let Some(j) = guard.snapshot_mut().jobs.get_mut(&row.job_id) { j.extra.insert(PLACE_ASK_KEY.to_owned(), json!(PlaceAsk { of: of.unwrap_or_default(), asked_ms: now_ms() })); }
                self.commit_store(guard.as_mut()).map_err(|e| refusal(e.message))?;
                return row.assigned_host.map(|host| PreviewAnswer { transport_host: host }).ok_or_else(|| {
                    let why = row.extra.get("last_reason").and_then(Value::as_str).unwrap_or("no node has room yet");
                    refusal(format!("in line as {}: {why}", row.job_id))
                });
            }
            of
        };
        let answer = self.preview_placement(actor, req, requires, pin_waited_ms);
        let (Some(of), Err(refused)) = (of, &answer) else { return answer };
        if refused.error == grant_release::PLACEMENT_UNSATISFIABLE { return answer; }
        // It never runs, so it names no source and stands for no lane's newest run.
        let mut ask = SubmitRequest { run_now: false, tip: None, tree: None, workdir: None, source_bare_dir: None, verified_tree: None, keyed: None, artifacts: Vec::new(), ..req.clone() };
        for key in ["supersede_key", overtaken::LANE_HEAD_KEY, "input", "keep_on_loss", "attached"] { ask.extra.remove(key); }
        ask.extra.insert(PLACE_ASK_KEY.to_owned(), json!(PlaceAsk { of, asked_ms: now_ms() }));
        match self.submit_job(actor, ask) {
            Ok(row) => match row["host"].as_str() {
                Some(host) => Ok(PreviewAnswer { transport_host: host.to_owned() }),
                None => Err(refusal(format!("in line as {}: {}", row["job"].as_str().unwrap_or("?"), refused.detail))),
            },
            Err(e) => Err(refusal(format!("{} (it has no place in line: {})", refused.detail, e.message))),
        }
    }

    pub(crate) fn preview_placement(&self, actor: &str, req: &SubmitRequest, requires: &[String], pin_waited_ms: u64) -> Result<PreviewAnswer, PreviewRefusal> {
        let mem_ask = Self::extract_u64_extra(&req.extra, "memory_bytes", "memory_bytes").unwrap_or(0);
        let mem_need = req.extra.get("memory_need_bytes").and_then(Value::as_u64).unwrap_or(mem_ask);
        let priority = if req.priority.trim().is_empty() { crate::DEFAULT_JOB_PRIORITY } else { req.priority.trim() };
        let scratch_ask = if req.scratch_bytes > 0 { req.scratch_bytes } else { Self::extract_u64_extra(&req.extra, "scratch_bytes", "scratch_bytes").unwrap_or(0) };
        let guard = self.store.lock().map_err(|_| grant_release::classify_preview_place_error(&PreviewPlaceError::NoNodeNow("store lock poisoned".into())))?;
        let policy = self.grant_policy(guard.snapshot());
        let (min_cores, max_cores) = self.submit_core_bounds(&policy, req, self.unasked_ceiling(guard.snapshot(), req));
        let kind = Self::submit_kind(req);
        let write_policy = self.write_policy(guard.snapshot());
        let write_bps = write_policy.demand(guard.snapshot(), &kind, now_ms());
        let light_io_bar = write_policy.light_io_bar(guard.snapshot(), &kind, now_ms());
        let learned = self.learned_width(guard.snapshot(), &kind, max_cores, now_ms());
        // Its kind as its record will read it.
        let kind_row = {
            let mut extra = req.extra.clone();
            kept_submit_fields(req, &mut extra);
            extra.insert("requires".to_owned(), json!(requires));
            let table = self.job_kinds(guard.snapshot());
            table.needs(&self.kind_signs(&table, &policy, req.land_priority, priority, &req.command, &extra))
        };
        // Unknown, it is charged its row's memory_gb, as the submit charges a program the book has no run of.
        let (mem_need, mem_family) = if mem_need > 0 { (mem_need, None) } else { (kind_row.memory_gb.unwrap_or(0).saturating_mul(crate::BYTES_PER_GIB), Some(crate::compiler_use::MEMORY_UNSEEN)) };
        // The hub-port carrier will strictly pin the submit to whichever host this preview selects.
        let restartable = req.extra.get("hub_ports").and_then(Value::as_array).is_none_or(Vec::is_empty)
            && kind_row.stop == Stop::Yes && Self::stoppable(&policy, req.pin_host.as_deref(), req.land_priority, priority, min_cores, max_cores, req.strict, &req.extra);
        let (land_work, owns_land) = self.preview_land_work(req);
        let needs = PlacementNeeds { pin: PinSide::Neither, job_kind: req.kind.as_deref(), rust: req.extra.get("compiler_use").and_then(Value::as_str) == Some("rust"), learned: learned.as_ref().map(|(w, why)| (*w, why.as_str())), write_bps: Some(write_bps), light_io_bar, scratch_ask, scratch_need: scratch_ask, scratch_family: None, scratch_unseen: false, mem_ask, mem_need, mem_family, exclude_key: "", tmp_ask: tmp_ask_from_extra(&req.extra, scratch_ask), min_core_speed_milli: Self::own_floor_milli(&req.extra), floor_hard: Self::floor_hard_of(&req.extra, req.strict), waited_s: 0, calm_waited_s: 0, requires, avoid: &avoided_hosts(&req.extra), pin_waited_ms, land_work, owns_land, kind: kind_row, finish: Some(FinishOf { project: &req.project, repo: &req.repo, kind: Some(&kind.kind), family: kind.family.as_deref(), tests: kind.tests.as_deref(), follow: follow_build(req.kind.as_deref(), &req.extra, &req.artifacts, &req.command), wall_s: Some(req.timeout_secs.filter(|&t| t > 0).unwrap_or(self.config.default_job_timeout_secs)), bound: declared_wall_ms(&req.extra).is_some(), retry: false }), quiet: crate::gate_calm::asks_quiet(&req.extra), scratch_by_host: None, elastic: self.shrinkable(&policy, req.land_priority, min_cores, max_cores, req.strict, &req.extra), restartable, least_not_lent_on: &[], executor: req.extra.get("executor").and_then(Value::as_str), drain_canary: req.extra.get(crate::node_drain::CANARY_KEY).and_then(Value::as_str), cores_unasked: req.max_cores.is_none(), booking: req.extra.get(BOOKING_KEY).and_then(Value::as_str) };
        let hard = self.pin_hard(guard.snapshot(), req.strict, &req.extra);
        match self.plan_placement_with_needs(guard.as_ref(), actor, min_cores, max_cores, req.pin_host.as_deref(), hard, &req.exclude_hosts, req.land_priority, priority, needs) {
            PlacementDecision::Selected { host, .. } => Ok(PreviewAnswer { transport_host: host }),
            PlacementDecision::Blocked(b) => {
                let nodes = &guard.snapshot().nodes;
                let local = (nodes.is_empty() && self.allows_local_fallback(needs.executor) && req.pin_host.is_none()).then(|| self.synthetic_local_node());
                let any_possible = nodes.values().chain(local.iter()).any(|n| !req.exclude_hosts.contains(&n.host)
                    && req.pin_host.as_deref().is_none_or(|p| !hard || p == n.host)
                    && ((req.pin_host.as_deref() == Some(n.host.as_str()) && needs.executor.is_none()) || Self::node_matches_executor(&self.config, n, needs.executor))
                    && self.executor.handles_node(n) && n.total_cores >= min_cores
                    && (n.memory_total_bytes == 0 || mem_need <= n.memory_total_bytes)
                    && requires.iter().all(|r| requirements::evidence(n, r) != Evidence::Unsupported));
                let err = if matches!(b.reason.as_str(), "pinned_host_not_found" | "pinned_host_excluded") || !any_possible {
                    PreviewPlaceError::Unsatisfiable(b.reason)
                } else if b.reason == "node_unreachable" { PreviewPlaceError::NodeUnreachable(b.reason) } else { PreviewPlaceError::NoNodeNow(b.reason) };
                Err(grant_release::classify_preview_place_error(&err))
            }
        }
    }

    /// A Rust job's CARGO_BUILD_JOBS on `host` (node.link_jobs): what the node's link budget leaves after the cargo jobs
    /// its other live Rust jobs run, at least 1, never past `placed`. Cargo runs up to that many rustc and linker
    /// processes at once, and a test binary's link reads its inputs and writes a binary of hundreds of MB, so N jobs each
    /// at its grant link side by side on one disk minutes after placement read it calm: the I/O bar stops new starts and
    /// cannot see a link phase still to come. None: not a Rust job, a job that set its own count (it stands), or a node
    /// with no budget (one with node.link_slots has no `*` budget: its links are already bounded).
    fn link_jobs(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str, placed: u32) -> Option<u32> {
        let rust = Self::builds_rust;
        if !rust(job) || job.env.contains_key("CARGO_BUILD_JOBS") { return None; }
        let budget = self.link_words(snap, LINK_JOBS_SETTING, DEFAULT_LINK_JOBS, host, self.link_slots(snap, job, host).is_none())?;
        let live = self.live_job_ids(snap);
        let others: u32 = live.iter(snap)
            .filter(|j| j.job_id != job.job_id && j.assigned_host.as_deref() == Some(host) && matches!(j.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested) && rust(j))
            .map(|j| {
                if let Some(n) = j.env.get("CARGO_BUILD_JOBS").and_then(|s| s.trim().parse::<u32>().ok()) { return n; }
                let a = j.current_attempt_id.as_ref().and_then(|id| snap.attempts.get(id));
                a.and_then(|a| a.extra.get(LINK_JOBS_KEY).or_else(|| a.extra.get("placed_cores")).and_then(Value::as_u64))
                    .and_then(|n| u32::try_from(n).ok()).or(a.map(|a| a.cores)).unwrap_or(j.allocated_cores)
            })
            .fold(0u32, u32::saturating_add);
        Some(placed.max(1).min(budget.saturating_sub(others).max(1)))
    }

    fn builds_rust(job: &JobRecord) -> bool { job.extra.get("compiler_use").and_then(Value::as_str) == Some("rust") }

    /// `host`'s count in a live `<host>=<n>` setting, or its `*` count when `wildcard` lets that stand for it.
    fn link_words(&self, snap: &StoreSnapshot, key: &str, default: &[&str], host: &str, wildcard: bool) -> Option<u32> {
        let shipped = json!(default);
        let words = crate::daemon::parse_reserve_words::<u32>(key, self.live_setting(snap, key).unwrap_or(&shipped)).ok()?;
        words.get(host).or_else(|| words.get(crate::LAND_RESERVE_WILDCARD_HOST).filter(|_| wildcard)).copied()
    }

    /// LINK_SLOTS_ENV's value for a Rust job on `host`, None when node.link_slots gives the node none. Never more slots than
    /// the node has threads: past that they bound nothing.
    fn link_slots(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str) -> Option<String> {
        if !Self::builds_rust(job) { return None; }
        let slots = self.link_words(snap, LINK_SLOTS_SETTING, DEFAULT_LINK_SLOTS, host, true)?;
        let slots = snap.nodes.get(host).map_or(slots, |n| slots.min(n.total_cores.max(1)));
        let whole = |key: &str, default: u64| self.live_setting(snap, key).and_then(Value::as_u64).filter(|n| *n >= 1).unwrap_or(default);
        Some(format!("{slots} {} {}", whole(LINK_SLOT_WAIT_SETTING, DEFAULT_LINK_SLOT_WAIT_MAX_S), whole(LINK_SLOT_POLL_SETTING, DEFAULT_LINK_SLOT_POLL_MS)))
    }

    fn link_bounds(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str, placed: u32) -> LinkBounds {
        LinkBounds { jobs: self.link_jobs(snap, job, host, placed), slots: self.link_slots(snap, job, host) }
    }

    #[allow(clippy::too_many_arguments)]
    fn execution_request(&self, snap: &StoreSnapshot, job: &JobRecord, attempt_id: String, host: String, cores: u32, checkout: Option<(PathBuf, String)>, links: LinkBounds) -> ExecutionRequest {
        let (source_bare_dir, tip) = checkout.unzip();
        // The runner exports CARGO_BUILD_JOBS = the grant and then the job's env pairs, so both bounds ride those.
        let mut env = job.env.clone();
        for word in node_runner::FAB_WORDS { env.remove(word); }
        // Where its tmp lives is its placement's word (crate::job_tmp), never the job's own.
        let tmp = crate::job_tmp::JobTmp::of(job, Some(&attempt_id));
        if let Some(t) = &tmp {
            env.insert(node_runner::JOB_TMPFS_ENV.to_owned(), t.ram_mb.to_string());
            if t.ram_mb == 0 { env.insert(node_runner::JOB_TMP_ON_DISK_ENV.to_owned(), t.why.clone()); }
        }
        if let Some(n) = links.jobs { env.insert("CARGO_BUILD_JOBS".to_owned(), n.to_string()); }
        if let Some(word) = links.slots { env.insert(LINK_SLOTS_ENV.to_owned(), word); }
        let ram_temps = self.live_setting(snap, RUSTC_RAM_TEMPS).and_then(Value::as_u64).unwrap_or(DEFAULT_RUSTC_RAM_TEMPS_MIN_GB);
        if ram_temps > 0 && Self::builds_rust(job) && crate::project_config::rustc_ram_temps(crate::project_config::in_force(snap.projects.get(&job.project)).as_ref()).unwrap_or(true) { env.insert(RUSTC_RAM_TEMPS_ENV.to_owned(), ram_temps.to_string()); }
        if Self::builds_rust(job) {
            if let Some(word) = crate::incremental::word(self.live_setting(snap, crate::incremental::SETTING), job, snap.jobs.values()) { env.insert(crate::incremental::ENV.to_owned(), word); }
        }
        // Built for the node it starts on, whatever placement path got it there: a job queued at submit has no node yet.
        let mut memory_props = self.build_memory_props(&job.extra, snap.nodes.get(&host), tmp.as_ref());
        // A light node holds every job to its grant (crate::light_node): no burst over its owner's idle threads.
        if snap.nodes.get(&host).and_then(crate::light_node::profile).is_some() {
            memory_props.push(format!("CPUQuota={}%", u64::from(cores.max(1)) * 100));
        }
        let input = job.extra.get("input").and_then(Value::as_str).filter(|s| !s.is_empty())
            .map(|d| (job.project.clone(), d.to_owned()));
        // Placement put this attempt's room on its node's overflow volume (SCRATCH_VOLUME_KEY): the runner makes it there.
        // Its Cargo target takes the arm placement stamped (SpillTarget): a warm slot, in place on the hot store or on
        // the overflow volume, else cold in its room. A submitter's own word for either never counts.
        env.remove(node_runner::INTERNAL_SCRATCH_VOLUME_ENV);
        env.remove(crate::own_cores::INTERNAL_OWN_CORES_ENV);
        // The steps that may ask cores of their own are a Rust test run's (scripts/cargo-test-par), a quiet ask's, or any
        // job whose own kind row names own_cores > 0.
        let table = self.job_kinds(snap);
        let kind_own = self.kind_needs(snap, job).own_cores;
        let rust_or_quiet = Self::builds_rust(job) || crate::gate_calm::asks_quiet(&job.extra);
        let own = if rust_or_quiet { kind_own.max(table.timed_step_cores()) } else { kind_own };
        if rust_or_quiet || own > 0 { env.insert(crate::own_cores::INTERNAL_OWN_CORES_ENV.to_owned(), own.to_string()); }
        env.remove(node_runner::INTERNAL_SPILL_TARGET_ENV);
        let spill = ScratchVolume::target_of_attempt(job, Some(&attempt_id));
        if spill.is_some() { env.insert(node_runner::INTERNAL_SCRATCH_VOLUME_ENV.to_owned(), node_runner::SCRATCH_VOLUME_OVERFLOW.to_owned()); }
        let cargo_target = match (CargoTarget::for_job(job), spill) {
            (CargoTarget::Warm { .. }, Some(SpillTarget::Cold)) => CargoTarget::Room,
            (target, _) => target,
        };
        if let (CargoTarget::Warm { .. }, Some(word)) = (&cargo_target, spill.and_then(SpillTarget::runner_word)) {
            env.insert(node_runner::INTERNAL_SPILL_TARGET_ENV.to_owned(), word);
        }
        ExecutionRequest {
            job_id: job.job_id.clone(), attempt_id, host, cores, command: job.command.clone(),
            workdir: job.workdir.clone(), source_bare_dir, tip, env,
            timeout_secs: Some(self.wall_left_s(job, now_ms()).max(1)),
            memory_props, cpu_claim: self.cpu_claim(snap, job, &self.grant_policy(snap)),
            cargo_target, input, artifacts: job.artifacts.clone(),
        }
    }

    pub fn mark_artifacts_fetched(&self, host: &str, attempt_key: &str, manifest: &str) -> Result<bool, FabError> {
        self.executor.mark_artifacts_fetched(host, attempt_key, manifest)
    }

    pub fn fetch_artifacts_tar(
        &self,
        host: &str,
        attempt_key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        self.executor.fetch_artifacts_tar(host, attempt_key, max_bytes)
    }

    pub fn read_remote_log(
        &self,
        host: &str,
        remote_key: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Option<RemoteLogSlice>, FabError> {
        self.executor.read_remote_log(host, remote_key, offset, limit)
    }

    pub fn is_remote_host(&self, host: &str) -> bool {
        self.executor.sandbox_node_root(host).is_some()
    }

    /// Submit a job, run placement, and optionally dispatch immediately on a worker thread.
    /// The submit's compiler use: `compiler_use::classify` (Slice B) over the live ci.* settings, and the declared one. job.preview
    /// asks it too, so a Rust job previews with the same toolchain requirements its submit records.
    pub(crate) fn classify_submit(&self, req: &SubmitRequest) -> Result<(Option<CompilerUse>, compiler_use::Classification), FabError> {
        let declared_cu = req.extra.get("compiler_use").and_then(Value::as_str).map(CompilerUse::parse).transpose().map_err(FabError::bad_request)?;
        let (live_shell_mode, live_cu_default) = {
            let guard = self.lock_store()?;
            let settings = &guard.snapshot().settings;
            let shell = settings
                .get("ci.shell_compiler_use")
                .and_then(Value::as_str)
                .and_then(|raw| ShellCompilerUse::parse(raw).ok())
                .unwrap_or(self.config.shell_compiler_use);
            let default = settings
                .get("ci.compiler_use_default")
                .and_then(Value::as_str)
                .and_then(|raw| CompilerUseDefault::parse(raw).ok())
                .unwrap_or(self.config.compiler_use_default);
            (shell, default)
        };
        let shell_mode = match req.extra.get("shell_compiler_use").and_then(Value::as_str) {
            Some(raw) => ShellCompilerUse::parse(raw).map_err(FabError::bad_request)?,
            None => live_shell_mode,
        };
        let argv_refs: Vec<&str> = req.command.iter().map(String::as_str).collect();
        let workspace = (declared_cu.is_none() && live_cu_default == CompilerUseDefault::Auto)
            .then(|| requirements::cargo_workspace(req, Duration::from_millis(self.config.probe_timeout_ms.max(5_000)))).flatten();
        let classification = compiler_use::classify(declared_cu, &argv_refs, &self.compiler_catalog, shell_mode, workspace)
            .map_err(|compiler_use::ClassifyError::Conflict(msg)| FabError::bad_request(msg))?;
        Ok((declared_cu, classification))
    }

    pub(crate) fn requested_requirements(&self, req: &SubmitRequest, rust: bool) -> Result<Vec<String>, FabError> {
        let (repo_toolchain, test_needs) = {
            let store = self.lock_store()?;
            let on = |key| self.live_setting(store.snapshot(), key).and_then(Value::as_bool).unwrap_or(true);
            (rust && on(REQUIRE_REPO_TOOLCHAIN), on(REQUIRE_TEST_NEEDS))
        };
        requirements::requested(req, &self.compiler_catalog, Duration::from_millis(self.config.probe_timeout_ms.max(5_000)), repo_toolchain, test_needs)
    }

    fn job_executor_id(extra: &BTreeMap<String, Value>) -> &str {
        extra.get("executor").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("local")
    }

    fn job_gate_class(extra: &BTreeMap<String, Value>) -> &str {
        extra.get("gate").and_then(|g| g.get("class")).and_then(Value::as_str).unwrap_or("ordinary")
    }

    fn job_gate_authority(extra: &BTreeMap<String, Value>) -> Option<&str> {
        extra.get("gate").and_then(|g| g.get("authority")).and_then(Value::as_str).filter(|s| !s.is_empty())
    }

    pub(crate) fn gate_occupants(&self, snap: &StoreSnapshot, executor: &str, gate_class: &str, authority: Option<&str>) -> Vec<JobRecord> {
        let live = self.live_job_ids(snap);
        live.iter(snap).filter(|j| {
            Self::job_executor_id(&j.extra) == executor
                && Self::job_gate_class(&j.extra) == gate_class
                && (gate_class != "land-authority" || j.state != JobState::Running || Self::job_gate_authority(&j.extra) == authority)
        }).cloned().collect()
    }

    /// Populate placement provenance on a new attempt record (`project`, `placement_calm`, and
    /// `contention: { node, node_boot_id, executor, attempt_id }`) so `job.get` exposes custody
    /// provenance from placement time even if the node later reboots.
    fn attempt_extra(
        &self,
        snap: &StoreSnapshot,
        job: &JobRecord,
        host: &str,
        attempt_id: &str,
        placed_cores: u32,
        calm: Option<&crate::gate_calm::CalmResult>,
    ) -> BTreeMap<String, Value> {
        let mut extra: BTreeMap<String, Value> = calm
            .map(|c| (crate::gate_calm::CALM_KEY.to_owned(), c.doc(Some(attempt_id))))
            .into_iter()
            .collect();
        // The attempt grant can shrink; the dispatch ceiling must survive it and daemon restarts.
        extra.insert("placed_cores".to_owned(), json!(placed_cores));
        extra.insert(crate::write_rate::CLAIM.into(), json!(self.write_policy(snap).demand(snap, &Self::kind_key(job), now_ms())));
        let node_rec = snap.nodes.get(host);
        if let Some(sample) = node_rec.and_then(crate::write_rate::Policy::launch_sample) {
            extra.insert("write_io".into(), json!(sample));
        }
        let node_boot_id = node_rec.and_then(crate::probe::boot_id_of);
        let exec_id = job
            .extra
            .get("executor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                node_rec
                    .and_then(|n| n.executor.as_deref())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                self.config
                    .extra
                    .get("default_executor")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(if host == "local" { "local" } else { "nodes" });
        extra.insert("project".to_owned(), json!(job.project));
        extra.insert(
            "contention".to_owned(),
            json!({
                "node": host,
                "node_boot_id": node_boot_id,
                "executor": exec_id,
                "attempt_id": attempt_id,
            }),
        );
        extra
    }

    /// Why `actor` may not submit against booking `bid` on `pin`, or Ok.
    fn check_booking_ask(snap: &StoreSnapshot, actor: &str, bid: &str, pin: Option<&str>, now: u64) -> Result<(), FabError> {
        let found = snap.bookings.values()
            .find(|b| b.book_id() == Some(bid) && b.is_live_at(now) && !b.is_yielded())
            .ok_or_else(|| FabError::bad_request(format!("booking {bid} is not a live booking: it is unknown, expired, yielded or rebooked")))?;
        if let Some(host) = pin.filter(|h| *h != found.host) {
            return Err(FabError::bad_request(format!("booking {bid} is on {}, not on pinned {host}", found.host)));
        }
        if found.owner != actor {
            return Err(FabError::forbidden(format!("booking {bid} is held by {}, not by {actor}: only its holder may draw from it", found.owner)));
        }
        Ok(())
    }

    /// What an admitted submit asks that this fabd never reads: said to each project once. What the project's CONFIG holds
    /// unread is said where it is read and set (`project.config`), not to whoever submits a job and cannot change it.
    pub(crate) fn tell_unread(&self, project: &str, params: &Value) -> Result<Option<String>, FabError> {
        let mut told = self.told_unread.lock().map_err(|_| FabError::internal("told lock poisoned"))?;
        let said: Vec<String> = crate::accepts::told_fields(params).map(|(name, why)| (format!("{project}\0{name}"), format!("{name}: {why}")))
            .filter(|(key, _)| told.insert(key.clone())).map(|(_, words)| words).collect();
        Ok((!said.is_empty()).then(|| said.join(". ")))
    }

    pub fn submit_job(&self, actor: &str, req: SubmitRequest) -> Result<Value, FabError> {
        self.submit_job_with_gate_auth(actor, req, &|_, _, _| Ok(()))
    }

    pub fn submit_job_with_gate_auth(
        &self,
        actor: &str,
        req: SubmitRequest,
        authorize_cancel: CancelAuthorizer<'_>,
    ) -> Result<Value, FabError> {
        if self.config.effective_scheduler_role() == SchedulerRole::Worker {
            return Err(FabError::new(
                ErrorCode::Unavailable,
                "scheduler role is worker; placement disabled on this host",
            ));
        }
        if req.command.is_empty() {
            return Err(FabError::bad_request("command must not be empty"));
        }
        validate_artifact_selectors(&req.artifacts)?;
        // A strict pin its node could never start is refused here, not queued to wait forever (unplaceable_cores).
        let (min_cores, max_cores, unasked, never) = {
            let guard = self.lock_store()?;
            let unasked = self.unasked_ceiling(guard.snapshot(), &req);
            let (min_cores, max_cores) = self.submit_core_bounds(&self.grant_policy(guard.snapshot()), &req, unasked);
            (min_cores, max_cores, unasked, self.unplaceable_cores(guard.snapshot(), min_cores, max_cores, req.pin_host.as_deref(), self.pin_hard(guard.snapshot(), req.strict, &req.extra)))
        };
        if let Some((words, details)) = never {
            return Err(FabError::with_details(ErrorCode::PlacementUnsatisfiable, words, details));
        }
        let booking_id = req.extra.get(BOOKING_KEY).filter(|v| !v.is_null()).map(|v| {
            v.as_str().filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .map(str::to_owned)
                .ok_or_else(|| FabError::bad_request("booking must be a booking id string"))
        }).transpose()?;
        if let Some(bid) = booking_id.as_deref() {
            let guard = self.lock_store()?;
            Self::check_booking_ask(guard.snapshot(), actor, bid, req.pin_host.as_deref(), now_ms())?;
        }
        let keep_on_loss = req.extra.get("keep_on_loss").and_then(Value::as_bool).unwrap_or(false);
        let explicit_wall_ms = declared_wall_ms(&req.extra);
        let effective_wall_ms = match explicit_wall_ms {
            Some(ms) => Some(ms),
            None if keep_on_loss => Some(req.timeout_secs.map(|s| s.saturating_mul(1000)).unwrap_or_else(|| self.config.effective_client_kept_wall_ms())),
            None => None,
        };
        // A declared wall (fab test --wall-min) is the attempt's wall too: it raises a shorter timeout (a client's
        // default), and wall_left_s keeps every attempt within it.
        let timeout_secs = match explicit_wall_ms {
            Some(ms) => req.timeout_secs.unwrap_or(0).max(ms.div_ceil(1000)),
            None => req.timeout_secs.or_else(|| effective_wall_ms.map(|ms| ms.div_ceil(1000).max(1))).unwrap_or(self.config.default_job_timeout_secs),
        }
        .max(1);

        let job_id = Self::new_id("job")?;
        let attempt_id = Self::new_id("att")?;
        let receipt_id = Self::new_id("rcpt")?;
        let ts = now_ms();
        let deadline_ms = Some(ts.saturating_add(timeout_secs.saturating_mul(1000)));
        let (declared_cu, classification) = self.classify_submit(&req)?;
        let (cu, mut compiler_note) = (classification.compiler_use, classification.compiler_note());
        let kind_name = req.kind.clone().unwrap_or_else(|| "default".to_owned());
        let kind_key = Self::submit_kind(&req);
        let (kind_id, family) = (kind_key.kind.clone(), kind_key.family.clone());
        let scratch_ask = if req.scratch_bytes > 0 { req.scratch_bytes } else { Self::extract_u64_extra(&req.extra, "scratch_bytes", "scratch_bytes").unwrap_or(0) };
        let scratch_explicit = req.extra.get("scratch_explicit").and_then(Value::as_bool)
            .or_else(|| req.extra.get("resources").and_then(|r| r.get("scratch_bytes")).is_some_and(|v| !v.is_null()).then_some(true));
        let mem_ask = Self::extract_u64_extra(&req.extra, "memory_bytes", "memory_bytes").unwrap_or(0);
        let mem_stated = mem_ask > 0 && req.extra.get("memory_explicit").and_then(Value::as_bool)
            .unwrap_or_else(|| req.extra.get("resources").and_then(|r| r.get("memory_bytes")).is_some_and(|v| !v.is_null()));
        let mem_ask_stands = mem_stated && self.store.lock().ok().and_then(|g| self.live_setting(g.snapshot(), MEMORY_ASK_STANDS).and_then(Value::as_bool))
            .unwrap_or(DEFAULT_MEMORY_ASK_STANDS);
        let scratch_key = self.scratch_key(&kind_key, &req.command, req.extra.contains_key("family"));
        let no_cargo = cu == CompilerUse::Rust && declared_cu.is_none() && !req.extra.contains_key("family") && Programs::may_start_cargo(&req.command).is_some_and(|program| {
            let key = KindKey { family: Some(program), ..kind_key.clone() };
            self.scratch_book.lock().is_ok_and(|book| book.starts_no_cargo(&key))
        });
        if no_cargo {
            compiler_note = Some("compiler-use: rust, but no warm target: this program's last runs started no cargo. If it does now it builds in its own room, and its next run gets one again (--compiler-use rust asks for one)".to_owned());
        }
        // What a program that builds nothing writes, not what a build from nothing does.
        let priced = if no_cargo { CompilerUse::None } else { cu };
        let scratch_need = self.scratch_need_for(&scratch_key, scratch_ask, priced, scratch_explicit == Some(true))?;
        let claim_source = Self::claim_source(&scratch_need, scratch_ask);
        let asked = scratch_ask;
        let ScratchNeed { ask: scratch_ask, need: scratch_need_bytes, family: scratch_family, unseen, cold_build } = scratch_need;
        let requires = self.requested_requirements(&req, cu == CompilerUse::Rust)?;
        let never = self.unplaceable_requires(self.lock_store()?.snapshot(), &req, &requires);
        if let Some((words, details)) = never {
            // A tool put there since the last reading: the next probe asks, so the same ask a few seconds later is placed.
            self.lock_store()?.snapshot_mut().nodes.values_mut().for_each(crate::probe::ask_tools_again);
            return Err(FabError::with_details(ErrorCode::PlacementUnsatisfiable, words, details));
        }
        let slot_bound = self.slot_bound_for(&req.project)?;
        // Null explicitly records a new source-less submission; absence is ambiguous in old rows.
        // Only the server-populated field supplies a bare repo, never the request's extra map.
        let mut extra = BTreeMap::from([
            ("tip".to_owned(), json!(req.tip)), ("compiler_use".to_owned(), json!(cu.as_str())), ("kind".to_owned(), json!(kind_name)),
            (KIND_ID_KEY.to_owned(), json!(kind_id)),
            ("scratch_ask_bytes".to_owned(), json!(scratch_ask)), ("scratch_need_bytes".to_owned(), json!(scratch_need_bytes)),
            ("target_slot_max_gb".to_owned(), json!(slot_bound.gb)), ("target_slot_max_setting".to_owned(), json!(slot_bound.setting)),
        ]);
        if asked > scratch_ask { extra.insert("scratch_asked_bytes".to_owned(), json!(asked)); }
        if let Some(declared) = declared_cu { extra.insert("compiler_use_requested".to_owned(), json!(declared.as_str())); }
        if let Some(ref note) = compiler_note { extra.insert("compiler_note".to_owned(), json!(note)); }
        if let Some(ref fam) = family { extra.insert("family".to_owned(), json!(fam)); }
        if let Some(tests) = &kind_key.tests { extra.insert(TESTS_KEY.to_owned(), json!(tests)); }
        if let Some(exp) = scratch_explicit { extra.insert("scratch_explicit".to_owned(), json!(exp)); }
        if let Some(f) = &scratch_key.family { extra.insert("scratch_program_family".into(), json!(f)); }
        if let Some(ref prior_fam) = scratch_family { extra.insert("scratch_family_prior".to_owned(), json!(prior_fam)); }
        if cold_build > scratch_need_bytes { extra.insert(COLD_BUILD_KEY.to_owned(), json!(cold_build)); }
        if no_cargo { extra.insert(NO_CARGO_KEY.to_owned(), json!(true)); }
        if unseen { extra.insert(SCRATCH_UNSEEN_KEY.to_owned(), json!(true)); }
        if mem_ask > 0 { extra.insert("memory_ask_bytes".to_owned(), json!(mem_ask)); }
        for k in ["isolated_memory_bytes", "hot_in_ram", "mountinfo_path", "tmp_tmpfs_mb", "job_class", "cores_exact", "is_gate", "cpu_min_millicores", "unsandboxed", "user_manager", AVOID_HOSTS_KEY] {
            if let Some(v) = req.extra.get(k) { extra.insert(k.to_owned(), v.clone()); }
        }
        if req.extra.get("placement_quiet").and_then(Value::as_bool) == Some(true) {
            extra.insert("placement_quiet".to_owned(), json!(true));
        }
        if let Some(bare) = &req.source_bare_dir {
            extra.insert("source_bare_dir".to_owned(), serde_json::to_value(bare)?);
        }
        extra.insert("disk_claim_source".to_owned(), json!(claim_source));
        kept_submit_fields(&req, &mut extra);
        if req.max_cores.is_none() { extra.insert(CORES_UNASKED_KEY.to_owned(), json!(true)); }
        if let Some(bid) = booking_id.as_deref() { extra.insert(BOOKING_KEY.to_owned(), json!(bid)); }
        // The wall its caller declared bounds each run of it: JobEngine::wall_left_s.
        if let Some(wall_ms) = explicit_wall_ms { extra.insert(WALL_KEY.to_owned(), json!(wall_ms)); }
        if let Some(wall_ms) = effective_wall_ms {
            let mut res = req.extra.get("resources").and_then(Value::as_object).cloned().unwrap_or_default();
            res.insert("wall_ms".to_owned(), json!(wall_ms));
            extra.insert("resources".to_owned(), Value::Object(res));
        }
        if !requires.is_empty() { extra.insert("requires".to_owned(), json!(requires)); }
        // Kept on the record so every placement note says it (note_with_kind), at submit and at a later dispatch.
        if let Some(ceiling) = unasked { extra.insert(UNASKED_CEILING_KEY.to_owned(), json!(ceiling)); }

        // An in-process submit (land bridge, tests) gets the RPC's class too: "research" is RESEARCH_PRIORITY.
        let priority = crate::priority_class(&req.priority).unwrap_or_else(|_| req.priority.trim().to_owned());

        let gate_class = Self::job_gate_class(&extra).to_owned();
        let gate_authority = Self::job_gate_authority(&extra).map(str::to_owned);
        let exec_key = Self::job_executor_id(&extra).to_owned();
        if !matches!(gate_class.as_str(), "ordinary" | "shadow" | "land-authority") {
            return Err(FabError::bad_request("gate class needs ordinary, shadow or land-authority"));
        }
        let effective_land_priority = req.land_priority || gate_class == "land-authority";
        // Its kind, kept with why, so every later pass reads the same row and `fab job get` shows it (crate::job_kinds).
        let kind_row = {
            let guard = self.lock_store()?;
            let kinds = self.job_kinds(guard.snapshot());
            if let Some(word) = extra.get(job_kinds::WORD_KEY).and_then(Value::as_str) {
                if kinds.is_reserved(word) {
                    return Err(FabError::bad_request(format!("placement.work_kind {word:?} is set by fab's gate markers alone, not a submitter; valid kinds: {}", kinds.claimable().collect::<Vec<_>>().join(", "))));
                }
                if !kinds.claimable().any(|k| k == word) {
                    return Err(FabError::bad_request(format!("placement.work_kind {word:?} is no kind of job.kinds: {}", kinds.claimable().collect::<Vec<_>>().join(", "))));
                }
            }
            let (row, doc) = {
                let signs = self.kind_signs(&kinds, &self.grant_policy(guard.snapshot()), effective_land_priority, &priority, &req.command, &extra);
                (kinds.needs(&signs), kinds.doc(&signs))
            };
            extra.insert(job_kinds::KIND_KEY.to_owned(), doc);
            row
        };
        // What it needs of memory: its ask, its kind's own runs, else the most of the programs it runs, never under its row's
        // memory_gb while the book has no run of one of them.
        let mem_admission = {
            let unseen = kind_row.memory_gb.filter(|_| mem_ask == 0).unwrap_or(0).saturating_mul(crate::BYTES_PER_GIB);
            let book = self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?;
            if mem_ask_stands || req.extra.contains_key("family") { book.admission_memory(&kind_key, mem_ask, !mem_ask_stands) }
            else { book.admission_memory_over(&kind_key, mem_ask, book.programs_memory(&Programs::of(&req.command), unseen)) }
        };
        let explicit_mem_need = req.extra.get("memory_need_bytes").and_then(Value::as_u64);
        let (mem_need_bytes, mem_family) = match (explicit_mem_need, mem_admission.need) {
            (Some(exp), Some(obs)) if obs > exp => (obs, mem_admission.family),
            (Some(exp), _) => (exp.max(mem_ask), None),
            (None, Some(obs)) => (obs.max(mem_ask), mem_admission.family),
            (None, None) => (mem_ask, None),
        };
        if let Some(ref prior_fam) = mem_family { extra.insert("memory_family_prior".to_owned(), json!(prior_fam)); }
        if mem_need_bytes > 0 { extra.insert("memory_need_bytes".to_owned(), json!(mem_need_bytes)); }
        let memory_props = self.build_memory_props(&extra, None, None);
        extra.insert("memory_props".to_owned(), json!(memory_props));

        let (mut answer, exec_req, superseded_attempts, superseded_persisted) = {
            let mut guard = self.lock_store()?;
            // The submit a --hub-port ask stood in line for takes its cores, and its place if they no longer fit.
            if !extra.contains_key(PLACE_ASK_KEY) {
                if let Some(row) = place_ask_of(actor, &req).and_then(|of| self.place_ask_row(guard.snapshot(), &of)) {
                    extra.insert(crate::store::LINE_SINCE_KEY.to_owned(), json!(row.line_since_ms()));
                    self.end_place_ask(guard.snapshot_mut(), &row.job_id, &format!("its job {job_id} took its place"), ts);
                }
            }
            // A gate's smaller re-ask keeps its first ask's calm wait (reask_carry, calm_since).
            let calm_since_ms = match reask_carry(guard.snapshot(), actor, &req, &extra, &priority, (min_cores, max_cores), ts) {
                Some(first) => {
                    let since = calm_since(first).min(ts);
                    extra.insert(REASK_OF_KEY.to_owned(), json!(first.job_id));
                    extra.insert(CALM_SINCE_KEY.to_owned(), json!(since));
                    since
                }
                None => ts,
            };
            if gate_class == "shadow" && !self.gate_occupants(guard.snapshot(), &exec_key, "land-authority", gate_authority.as_deref()).is_empty() {
                return Err(FabError::conflict("GATE_OCCUPIED: a native land authority is awaiting admission or live on this host"));
            }
            let mut preempted_attempts: Vec<String> = Vec::new();
            let mut waiting_shadow_withdrawal = false;
            if gate_class == "land-authority" {
                let shadows = self.gate_occupants(guard.snapshot(), &exec_key, "shadow", None);
                for sh in &shadows {
                    authorize_cancel(guard.as_ref(), &sh.project, &sh.repo)?;
                }
                let preempt_reason = format!("preempted by land authority {job_id} on this host");
                for sh in &shadows {
                    if let Some(old) = guard.snapshot_mut().jobs.get_mut(&sh.job_id) {
                        old.extra.insert("reason".to_owned(), json!(preempt_reason));
                        old.extra.insert("preempted_by".to_owned(), json!(job_id));
                        old.updated_ms = ts;
                        old.revision = old.revision.saturating_add(1);
                        if old.state == JobState::Running {
                            if let Some(att_id) = old.current_attempt_id.clone() { preempted_attempts.push(att_id); }
                            old.state = JobState::CancelRequested;
                            waiting_shadow_withdrawal = true;
                        } else if old.state == JobState::CancelRequested {
                            waiting_shadow_withdrawal = true;
                        } else {
                            let unlaunched = old.current_attempt_id.clone();
                            old.state = JobState::Cancelled;
                            old.finished_ms = Some(ts);
                            if let Some(att_id) = unlaunched {
                                if let Some(a) = guard.snapshot_mut().attempts.get_mut(&att_id) {
                                    a.state = JobState::Cancelled;
                                    a.reason = Some(preempt_reason.clone());
                                    a.finished_ms = Some(ts);
                                }
                            }
                        }
                    }
                    self.sync_active_job(guard.snapshot(), &sh.job_id, false);
                }
            }
            let commit_seq = guard.snapshot().audit_seq.saturating_add(1);
            let hard = self.pin_hard(guard.snapshot(), req.strict, &req.extra);
            let pass_over = if req.run_now && !hard {
                self.check_pass_over(guard.snapshot(), &req.project, actor, None)
            } else {
                None
            };
            // A draining service places nothing (`begin_drain`): the job waits in the queue for the next start.
            let scratch_by_host = self.scratch_by_host(guard.snapshot(), &job_id, &scratch_key, &CargoTarget::of(&req.project, &req.repo, &req.env, &extra), scratch_ask, cold_build);
            let learned = self.learned_width(guard.snapshot(), &kind_key, max_cores, now_ms());
            let Placement { decision, note: placement_note, calm, borrow, spill, hot_spare, tmp } = if waiting_shadow_withdrawal {
                let why = "waiting for exact shadow withdrawal".to_owned();
                extra.insert("last_reason".to_owned(), json!(why));
                Placement::blocked(QueueBlocker::bare(why, req.pin_host.clone(), min_cores))
            } else if self.is_draining() {
                Placement::blocked(QueueBlocker::bare("service is draining", None, min_cores))
            } else if let Some(why) = self.dispatch_pause_words() {
                Placement::blocked(QueueBlocker::bare(why, None, min_cores))
            } else if let Some(ref reason) = pass_over {
                extra.insert("last_reason".to_owned(), json!(reason));
                Placement::blocked(QueueBlocker::bare(reason.clone(), req.pin_host.clone(), min_cores))
            } else if let Some(reason) = (req.run_now && !hard).then(|| self.research_held_at_submit(guard.snapshot(), &job_id, effective_land_priority, &priority)).flatten() {
                extra.insert("last_reason".to_owned(), json!(reason));
                Placement::blocked(QueueBlocker::bare(reason, req.pin_host.clone(), min_cores))
            } else {
                self.plan_placement_with_needs_note(
                    guard.as_ref(), actor, min_cores, max_cores, req.pin_host.as_deref(), hard, &req.exclude_hosts, effective_land_priority, &priority,
                    PlacementNeeds { pin: PinSide::Neither, job_kind: extra.get("kind").and_then(Value::as_str), rust: extra.get("compiler_use").and_then(Value::as_str) == Some("rust"), learned: learned.as_ref().map(|(w, why)| (*w, why.as_str())), write_bps: Some(self.write_policy(guard.snapshot()).demand(guard.snapshot(), &kind_key, now_ms())), light_io_bar: self.write_policy(guard.snapshot()).light_io_bar(guard.snapshot(), &kind_key, now_ms()), scratch_by_host: Some(&scratch_by_host), scratch_ask, scratch_need: scratch_need_bytes, scratch_family: scratch_family.as_deref(), scratch_unseen: unseen, mem_ask, mem_need: mem_need_bytes, mem_family: mem_family.as_deref(), exclude_key: &job_id, tmp_ask: tmp_ask_from_extra(&extra, scratch_ask), min_core_speed_milli: Self::own_floor_milli(&extra), floor_hard: Self::floor_hard_of(&extra, req.strict), waited_s: 0, calm_waited_s: ts.saturating_sub(calm_since_ms) / 1000, requires: &requires, avoid: &avoided_hosts(&extra), pin_waited_ms: 0, land_work: self.job_class_of(effective_land_priority, &extra) != "bulk", owns_land: self.takes_land_reserve(effective_land_priority, &priority, &extra), kind: kind_row, finish: Some(FinishOf { project: &req.project, repo: &req.repo, kind: Some(&kind_key.kind), family: kind_key.family.as_deref(), tests: kind_key.tests.as_deref(), follow: follow_build(req.kind.as_deref(), &req.extra, &req.artifacts, &req.command), wall_s: Some(timeout_secs), bound: explicit_wall_ms.is_some(), retry: false }), quiet: crate::gate_calm::asks_quiet(&extra), elastic: self.shrinkable(&self.grant_policy(guard.snapshot()), effective_land_priority, min_cores, max_cores, req.strict, &extra), restartable: kind_row.stop == Stop::Yes && Self::stoppable(&self.grant_policy(guard.snapshot()), req.pin_host.as_deref(), effective_land_priority, &priority, min_cores, max_cores, req.strict, &extra), least_not_lent_on: &[], executor: extra.get("executor").and_then(Value::as_str), drain_canary: extra.get(crate::node_drain::CANARY_KEY).and_then(Value::as_str), cores_unasked: req.max_cores.is_none(), booking: booking_id.as_deref() },
                )
            };
            let placement_note = Self::note_with_kind(placement_note, &decision, kind_row, &extra);
            if let Some(note) = placement_note { extra.insert("placement_note".to_owned(), json!(note)); }
            // The calm gate's outcome, bound to the attempt this submit starts (none yet for a queued one: dispatch binds it)
            if let Some(ref c) = calm { extra.insert(crate::gate_calm::CALM_KEY.to_owned(), c.doc(req.run_now.then_some(attempt_id.as_str()))); }

            extra.remove(FAILURE_CLASS_KEY);
            let mut job = JobRecord {
                job_id: job_id.clone(), project: req.project.clone(), repo: req.repo.clone(),
                submitted_by: actor.to_owned(), command: req.command.clone(), workdir: req.workdir.clone(),
                env: req.env.clone(), state: JobState::Accepted, min_cores, max_cores, allocated_cores: 0,
                pin_host: req.pin_host.clone(), strict: req.strict, exclude_hosts: req.exclude_hosts.clone(),
                land_priority: req.land_priority, priority, scratch_bytes: scratch_need_bytes,
                assigned_host: None, current_attempt_id: None, attempt_count: 0, exit_code: None,
                log_path: None, artifacts: req.artifacts.clone(), created_ms: ts, queued_ms: ts, deadline_ms,
                timeout_secs, requeue_count: 0, reserved_cpus: Vec::new(), updated_ms: ts,
                finished_ms: None, displaced_by: None, expected_wall_ms: req.expected_wall_ms, revision: 1, extra,
            };
            self.hear_lane_head(&job);
            let mut superseded_attempts: Vec<String> = preempted_attempts;
            let mut superseded_persisted: Vec<(String, String, Vec<String>, Option<String>)> = Vec::new();
            let mut apply_supersede = |snap: &mut StoreSnapshot, new_job: &JobRecord| {
                let Some(mark) = new_job.extra.get("supersede_key").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
                if new_job.extra.get("kind").and_then(Value::as_str) == Some("LAND") || new_job.extra.get("gate").is_some_and(|v| !v.is_null()) { return; }
                let (new_input, reason) = (new_job.extra.get("input").and_then(Value::as_str), format!("superseded by {} (same branch and question, newer push)", new_job.job_id));
                let hosts = |j: &JobRecord| j.exclude_hosts.iter().cloned().collect::<BTreeSet<String>>();
                let same_place = |j: &JobRecord| j.pin_host == new_job.pin_host && j.strict == new_job.strict
                    && j.extra.get(AVOID_HOSTS_KEY) == new_job.extra.get(AVOID_HOSTS_KEY)
                    && j.extra.get("strict_reason") == new_job.extra.get("strict_reason") && hosts(j) == hosts(new_job);
                let matches: Vec<StopPlan> = {
                    let live = self.live_job_ids(snap);
                    live.iter(snap).filter(|j| j.job_id != new_job.job_id && j.project == new_job.project && j.repo == new_job.repo && j.submitted_by == new_job.submitted_by
                        && matches!(j.state, JobState::Accepted | JobState::Dispatched | JobState::Running) && j.extra.get("kind").and_then(Value::as_str) != Some("LAND")
                        && j.extra.get("gate").is_none_or(Value::is_null) && j.extra.get("supersede_key").and_then(Value::as_str) == Some(mark) && j.extra.get("input").and_then(Value::as_str) == new_input
                        && same_place(j))
                        .map(|j| {
                            let target = (j.current_attempt_id.is_none() && matches!(j.state, JobState::Dispatched | JobState::Running))
                                .then(|| self.persisted_stop_target(snap, j)).flatten();
                            (j.job_id.clone(), target)
                        })
                        .collect()
                };
                for (old_id, persisted_target) in matches {
                    let Some(old) = snap.jobs.get_mut(&old_id) else { continue };
                    let (run_att, unlaunched) = (old.current_attempt_id.clone().filter(|_| old.state == JobState::Running), old.current_attempt_id.clone().filter(|_| old.state == JobState::Dispatched));
                    old.extra.insert("reason".to_owned(), json!(reason)); old.updated_ms = ts; old.revision = old.revision.saturating_add(1);
                    if let Some(att_id) = run_att { old.state = JobState::CancelRequested; superseded_attempts.push(att_id); }
                    else if let Some((h, keys, ex)) = persisted_target { old.state = JobState::CancelRequested; superseded_persisted.push((old_id.clone(), h, keys, ex)); }
                    else { old.state = JobState::Cancelled; old.finished_ms = Some(ts); }
                    if let Some(a) = unlaunched.and_then(|id| snap.attempts.get_mut(&id)) { a.state = JobState::Cancelled; a.reason = Some(reason.clone()); a.finished_ms = Some(ts); }
                    self.sync_active_job(snap, &old_id, false);
                }
            };
            match &decision {
                PlacementDecision::Blocked(blocker) if !waiting_shadow_withdrawal && req.strict && !req.extra.contains_key("strict_reason") => {
                    return Err(FabError::with_details(ErrorCode::QueueBlocked, format!("strict placement blocked: {}", blocker.reason), json!({ "queue.blocker": blocker })));
                }
                PlacementDecision::Blocked(blocker) => {
                    job.extra.insert("last_reason".to_owned(), json!(blocker.reason));
                    if let Some(hold) = &blocker.finish_hold { job.extra.insert(FINISH_HOLD_KEY.to_owned(), json!(hold)); }
                    blocker.keep_on(&mut job.extra);
                    self.checkout_provenance(&job, false)?;
                    let ask_note = [p0_note(&job.extra), stated_least_note(&req, &job), self.requires_wait_note(guard.as_ref(), &req, &requires, &job), land_key_note(&job.extra)].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
                    apply_supersede(guard.snapshot_mut(), &job);
                    let was_new = guard.snapshot_mut().jobs.insert(job_id.clone(), job.clone()).is_none();
                    self.sync_active_job(guard.snapshot(), &job_id, was_new);
                    let receipt_json = serde_json::to_string(&json!({ "outcome": "ACCEPTED", "receipt_id": receipt_id, "commit_seq": commit_seq, "job_id": job_id }))?;
                    let mut answer = json!({ "job": job_id, "project_id": req.project, "tip": req.tip, "tree": req.tree, "replayed": false, "receipt": receipt_json, "queue.blocker": blocker, "ask_note": ask_note, "compiler_use": cu.as_str(), "compiler_note": compiler_note, "scratch_need_bytes": scratch_need_bytes, "target_slot_max_gb": slot_bound.gb, "memory_props": memory_props });
                    self.say_wish(guard.snapshot(), &req, &mut answer);
                    if let Err(err) = commit_admitted(guard.as_mut(), actor, req.keyed.as_ref(), &answer) {
                        self.mark_active_jobs_dirty();
                        return Err(err);
                    }
                    drop(guard);
                    for att_id in superseded_attempts { let _ = self.executor.cancel_attempt(&att_id); }
                    self.stop_superseded_persisted(superseded_persisted);
                    (answer["state"], answer["job_record"]) = (json!(job.state), json!(job));
                    return Ok(answer);
                }
                PlacementDecision::Selected { host, cores } => {
                    if let Some(node) = guard.snapshot().nodes.get(host) { let refined = self.build_memory_props(&job.extra, Some(node), Some(&tmp)); job.extra.insert("memory_props".to_owned(), json!(refined)); }
                    job.state = if req.run_now { JobState::Dispatched } else { JobState::Accepted };
                    job.allocated_cores = *cores;
                    job.assigned_host = Some(host.clone());
                    // A room on the overflow volume is charged there cold: no warm slot on the hot store is netted from it.
                    let no_slot = BTreeMap::new();
                    Self::claim_scratch_on(&mut job, host, if spill.is_some() { &no_slot } else { &scratch_by_host });
                    let refused = spill;
                    let spill = spill.map(|_| self.spill_target(guard.snapshot(), &job, host, hot_spare, scratch_by_host.get(host)));
                    if let Some((ref kinds, least)) = borrow { job.extra.insert(crate::reserves::BORROW_KEY.to_owned(), crate::reserves::borrow_doc(host, kinds, least)); }
                    let attempt_num = req.run_now.then(|| { job.current_attempt_id = Some(attempt_id.clone()); job.issue_attempt_num() });
                    let checkout = self.checkout_provenance(&job, false)?;
                    let mut exec = None;
                    if let Some(attempt_num) = attempt_num {
                        ScratchVolume::stamp(&mut job, &attempt_id, spill);
                        if let Some(r) = refused { r.keep_on(&mut job); }
                        tmp.stamp(&mut job, &attempt_id);
                        if let Some(target) = spill { Self::note_spill_target(&mut job, target, scratch_by_host.get(host).copied()); }
                        Self::record_grant(&mut job, *cores, self.gate_minimum(guard.snapshot()));
                        Self::stamp_wall_by(&mut job, ts);
                        let mut att_extra = self.attempt_extra(guard.snapshot(), &job, host, &attempt_id, *cores, calm.as_ref());
                        let links = self.link_bounds(guard.snapshot(), &job, host, *cores);
                        if let Some(n) = links.jobs { att_extra.insert(LINK_JOBS_KEY.to_owned(), json!(n)); }
                        guard.snapshot_mut().attempts.insert(attempt_id.clone(), AttemptRecord {
                            attempt_id: attempt_id.clone(), job_id: job_id.clone(), attempt_num, host: host.clone(),
                            cores: *cores, state: JobState::Dispatched, exit_code: None, reason: None,
                            log_path: None, started_ms: ts, finished_ms: None,
                            extra: att_extra,
                        });
                        self.record_placed_claims(guard.snapshot(), host, &job, *cores, *cores, ts);
                        self.claim_tmp(host, &job_id, Some(&tmp));
                        exec = Some(self.execution_request(guard.snapshot(), &job, attempt_id.clone(), host.clone(), *cores, checkout, links));
                    }
                    apply_supersede(guard.snapshot_mut(), &job);
                    let receipt_json = serde_json::to_string(&json!({ "outcome": "ACCEPTED", "receipt_id": receipt_id, "commit_seq": commit_seq, "job_id": job_id }))?;
                    let ask_note = [p0_note(&job.extra), stated_least_note(&req, &job)].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
                    let mut answer = json!({ "job": job_id, "project_id": req.project, "host": host, "tip": req.tip, "tree": req.tree, "replayed": false, "receipt": receipt_json, "ask_note": ask_note, "compiler_use": cu.as_str(), "compiler_note": compiler_note, "scratch_need_bytes": scratch_need_bytes, "target_slot_max_gb": slot_bound.gb, "memory_props": job.extra.get("memory_props").cloned().unwrap_or_else(|| json!(memory_props)) });
                    let was_new = guard.snapshot_mut().jobs.insert(job_id.clone(), job).is_none();
                    self.sync_active_job(guard.snapshot(), &job_id, was_new);
                    self.say_wish(guard.snapshot(), &req, &mut answer);
                    if let Err(err) = commit_admitted(guard.as_mut(), actor, req.keyed.as_ref(), &answer) {
                        self.mark_active_jobs_dirty();
                        self.unplace_job_claims(&job_id);
                        return Err(err);
                    }
                    (answer, exec, superseded_attempts, superseded_persisted)
                }
            }
        };

        for att_id in superseded_attempts { let _ = self.executor.cancel_attempt(&att_id); }
        self.stop_superseded_persisted(superseded_persisted);

        if let Some(exec_req) = exec_req {
            self.spawn_attempt_thread(exec_req);
        }

        let job = {
            let guard = self.lock_store()?;
            guard
                .snapshot()
                .jobs
                .get(&job_id)
                .cloned()
                .ok_or_else(|| FabError::not_found("submitted job disappeared"))?
        };
        (answer["state"], answer["job_record"]) = (json!(job.state), json!(job));
        Ok(answer)
    }

    /// An attempt whose try the job got back (a drain or a restart withdrew it): no try of the job's, which a reopen reads
    /// from its row (`ATTEMPT_REFUNDED_KEY`).
    fn refund_attempt(attempts: &mut crate::rows::Rows<AttemptRecord>, attempt_id: &str) {
        if let Some(att) = attempts.get_mut(attempt_id) {
            att.extra.insert(crate::store::ATTEMPT_REFUNDED_KEY.to_owned(), json!(true));
        }
    }

    /// Launch registration of one dispatched attempt under the store lock after `Executor::prepare`.
    fn register_launch(snap: &mut StoreSnapshot, req: &ExecutionRequest, prepared: bool, draining: bool, ts: u64) -> Launch {
        let current = snap.jobs.get(&req.job_id).is_some_and(|j| j.state == JobState::Dispatched && j.current_attempt_id.as_deref() == Some(req.attempt_id.as_str()));
        let withdraw = |snap: &mut StoreSnapshot, reason: String| {
            if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
                if !att.state.is_terminal() { att.state = JobState::Cancelled; att.reason = Some(reason); att.finished_ms = Some(ts); }
            }
        };
        if !current {
            let state = snap.jobs.get(&req.job_id).map(|j| format!("{:?}", j.state)).unwrap_or_else(|| "gone".to_owned());
            withdraw(snap, format!("launch_withdrawn: job reads {state} for this attempt"));
            return Launch::Withdrawn;
        }
        if !prepared { return Launch::Run; }
        // The final launch is fenced too: a drain hold set after this attempt was placed sends it back to the queue,
        // unlaunched, unless it is that drain's own return canary (crate::node_drain; a plain hold fences placement only).
        let canary = snap.jobs.get(&req.job_id).and_then(crate::node_drain::canary_of);
        let drained = crate::node_drain::launch_withdrawn(&snap.node_holds, &req.host, canary, ts);
        if draining || drained.is_some() {
            withdraw(snap, drained.unwrap_or_else(|| "launch_withdrawn: service draining".to_owned()));
            Self::refund_attempt(&mut snap.attempts, &req.attempt_id);
            if let Some(job) = snap.jobs.get_mut(&req.job_id) {
                job.state = JobState::Accepted; job.assigned_host = None; job.allocated_cores = 0;
                job.current_attempt_id = None; job.attempt_count = job.attempt_count.saturating_sub(1);
                job.extra.remove(WALL_BY_KEY);
                job.updated_ms = ts; job.revision = job.revision.saturating_add(1);
            }
            return Launch::Withdrawn;
        }
        if let Some(job) = snap.jobs.get_mut(&req.job_id) { job.state = JobState::Running; job.updated_ms = ts; job.revision = job.revision.saturating_add(1); }
        if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
            att.state = JobState::Running;
            // The engine's first sight of the attempt running: `fab status --waits` reads it as the job's start.
            att.extra.entry(crate::queue_waits::RUNNING_MS_KEY.to_owned()).or_insert_with(|| json!(ts));
        }
        Launch::Run
    }

    /// `job.attempt_history_max` as configured.
    fn attempt_history_max(config: &FabConfig) -> usize {
        config.extra.get("job.attempt_history_max").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(DEFAULT_ATTEMPT_HISTORY_MAX)
    }

    /// Append an ended attempt to `job`'s ATTEMPT_HISTORY_KEY (once per attempt), keeping the newest `max`.
    fn record_attempt_end(job: &mut JobRecord, attempt_id: &str, node: &str, reason: &str, exit_code: Option<i32>, ts: u64, max: usize) {
        if max == 0 { job.extra.remove(ATTEMPT_HISTORY_KEY); return; }
        let mut rows = job.extra.get(ATTEMPT_HISTORY_KEY).and_then(Value::as_array).cloned().unwrap_or_default();
        if rows.iter().any(|r| r.get("attempt").and_then(Value::as_str) == Some(attempt_id)) { return; }
        rows.push(json!({ "attempt": attempt_id, "node": node, "reason": reason, "exit_code": exit_code, "ended_ms": ts }));
        let cut = rows.len().saturating_sub(max);
        rows.drain(..cut);
        job.extra.insert(ATTEMPT_HISTORY_KEY.to_owned(), Value::Array(rows));
    }

    fn fail_attempt(snap: &mut StoreSnapshot, req: &ExecutionRequest, msg: String, ts: u64, history_max: usize) {
        if let Some(job) = snap.jobs.get_mut(&req.job_id) {
            Self::record_attempt_end(job, &req.attempt_id, &req.host, &msg, None, ts, history_max);
            if job.current_attempt_id.as_deref() == Some(&req.attempt_id) && !job.state.is_terminal() {
                job.state = JobState::Failed; job.finished_ms = Some(ts); job.updated_ms = ts; job.revision = job.revision.saturating_add(1);
                job.extra.insert("reason".to_owned(), json!(msg));
                job.set_failure_class(Some(FailureClass::Infra));
            }
        }
        if let Some(att) = snap.attempts.get_mut(&req.attempt_id).filter(|a| !a.state.is_terminal()) {
            att.state = JobState::Failed; att.reason = Some(msg); att.finished_ms = Some(ts);
            att.extra.insert(FAILURE_CLASS_KEY.to_owned(), json!(FailureClass::Infra.as_str()));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn movable_off(snap: &StoreSnapshot, job: &JobRecord, req: &ExecutionRequest, executor: &dyn Executor, config: &FabConfig) -> bool {
        job.current_attempt_id.as_deref() == Some(&req.attempt_id)
            && !job.state.is_terminal() && job.state != JobState::CancelRequested && job.pin_host.is_none()
            && snap.nodes.values().any(|n| n.host != req.host && !job.exclude_hosts.contains(&n.host) && n.status == NodeStatus::Online && n.total_cores >= job.min_cores && executor.handles_node(n)
                && Self::node_matches_executor(config, n, job.extra.get("executor").and_then(Value::as_str))
                && requirements::supports(n, &requirements::recorded(&job.extra)))
    }

    #[allow(clippy::too_many_arguments)]
    fn back_to_queue(snap: &mut StoreSnapshot, req: &ExecutionRequest, exit_code: Option<i32>, log_path: Option<&str>, reason: &str, mark: (&str, Value), outcome: &str, receipt: Value, moved: bool, config: &FabConfig, ts: u64) {
        if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
            att.state = JobState::Cancelled; att.exit_code = exit_code;
            if let Some(path) = log_path { att.log_path = Some(path.to_owned()); }
            att.reason = Some(reason.to_owned()); att.finished_ms = Some(ts);
            att.extra.insert("replaced".to_owned(), json!(req.host));
            att.extra.insert(mark.0.to_owned(), mark.1);
        }
        if let Some(job) = snap.jobs.get_mut(&req.job_id) {
            Self::record_attempt_end(job, &req.attempt_id, &req.host, reason, exit_code, ts, Self::attempt_history_max(config));
            if moved && !job.exclude_hosts.contains(&req.host) { job.exclude_hosts.push(req.host.clone()); }
            Self::requeue_job_record(job, ts, config.default_job_timeout_secs, None);
            job.current_attempt_id = None;
            if let Some(path) = log_path { job.log_path = Some(path.to_owned()); }
            job.extra.insert("last_reason".to_owned(), json!(reason));
            for k in ["disk_reading", "disk_hw", "observed_memory_bytes"] { job.extra.remove(k); }
        }
        let key = format!("{}:{}:{}", outcome.to_ascii_lowercase(), req.job_id, req.attempt_id);
        snap.receipts.insert(key.clone(), Receipt {
            key, principal: "fabd".to_owned(), op: outcome.to_owned(), payload_hash: String::new(),
            response: receipt, created_ms: ts, extra: BTreeMap::new(),
        });
        // The process holds no receipt past the bounds the rows keep, whatever path put it here.
        let bounds = crate::sqlite_store::ReceiptBounds::of(config);
        snap.prune_receipts(bounds.keep_ms, bounds.max);
    }

    fn hot_disk_below_floor(terminal: Option<&TerminalResources>, config: &FabConfig) -> Option<u64> {
        let floor_bytes = config.node_min_free_gb.saturating_mul(crate::BYTES_PER_GIB);
        terminal
            .filter(|tr| tr.cgroup_empty)
            .and_then(|tr| tr.hot_disk)
            .filter(|&(free, size)| free <= size && free < floor_bytes)
            .map(|(free, _)| free)
    }

    fn try_disk_full_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, line: &str, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some(hot_free_bytes) = Self::hot_disk_below_floor(term.as_ref(), config) else { return false; };
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key("disk_full"))
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let reason = format!("infra:disk_full on {} (exit {}: {}; its hot disk {} MB free at exit): moved to another node", req.host, output.exit_code, line, hot_free_bytes >> 20);
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("disk_full", json!({ "exit": output.exit_code, "line": line })), "DISK_FULL_REPLACED",
            json!({ "outcome": "DISK_FULL_REPLACED", "job_id": req.job_id, "full_node": req.host, "exit_code": output.exit_code, "line": line }), true, config, ts);
        true
    }

    /// The guard of the box that stopped this attempt, by the box's own record (`.stopped`), once nothing of it runs.
    fn box_stopped(terminal: Option<&TerminalResources>) -> Option<&node_runner::BoxStop> {
        terminal.filter(|tr| tr.cgroup_empty).and_then(|tr| tr.stopped_by.as_ref())
    }

    fn box_stop_reason(stop: &node_runner::BoxStop, host: &str) -> String {
        format!("infra:box_guard: {} stopped it on {host} because the box ran short of memory; this job held {} MB. It is no verdict on the job", stop.by, stop.held_bytes >> 20)
    }

    fn oom_facts(k: &node_runner::OomKill, host: &str) -> String {
        format!("out_of_memory: the kernel killed a process of it on {host}: {} met its memory limit of {} MB; the biggest user was {} with {} MB, this job held {} MB at most",
            k.limit, k.limit_bytes >> 20, k.biggest, k.biggest_bytes >> 20, k.held_bytes >> 20)
    }

    fn oom_reason(k: &node_runner::OomKill, host: &str) -> String {
        format!("infra:{}{}", Self::oom_facts(k, host), if k.limit == "job" { " (the limit is its own)" } else { ". It is no verdict on the job" })
    }

    /// Whether the job itself met the limit: its own one, or one it held at least half of and more than any other unit.
    fn oom_by_itself(k: &node_runner::OomKill) -> bool {
        k.limit == "job" || (k.biggest == "this-job" && k.held_bytes > 0 && k.held_bytes.saturating_mul(2) >= k.limit_bytes)
    }

    /// Whether the attempt's RAM tmp had filled: fab chose its size, so memory it met then was not all the job's own.
    fn ram_tmp_full(r: &TerminalResources) -> bool { r.tmp.as_ref().is_some_and(|t| t.full) }

    /// Why an attempt the kernel killed for memory is the job's own end after all: it met the limit itself, and so did an
    /// attempt of it before (`oom_killed`), neither with a filled RAM tmp. Infra for ever would hide a change that eats the memory.
    fn oom_own_end(snap: &StoreSnapshot, req: &ExecutionRequest) -> Option<String> {
        let kill = snap.attempts.get(&req.attempt_id)
            .and_then(|a| serde_json::from_value::<TerminalResources>(a.extra.get("terminal_resources")?.clone()).ok())
            .filter(|r| r.cgroup_empty && r.stopped_by.is_none() && !Self::ram_tmp_full(r))?.oom.filter(Self::oom_by_itself)?;
        snap.attempts.values()
            .filter(|a| a.job_id == req.job_id && !a.extra.get("terminal_resources")
                .and_then(|r| serde_json::from_value(r.clone()).ok()).is_some_and(|r| Self::ram_tmp_full(&r)))
            .filter_map(|a| serde_json::from_value::<node_runner::OomKill>(a.extra.get("oom_killed")?.clone()).ok())
            .any(|k| Self::oom_by_itself(&k))
            .then(|| format!("{}. It took that memory itself, as an attempt of it before did: the end is its own", Self::oom_facts(&kill, &req.host)))
    }

    /// Why a failed attempt's end is its node's and no verdict on the job, by the node's own record of an attempt nothing of
    /// which runs: the box's guard or the kernel took its memory, or its RAM tmp filled. None: the end is the job's own.
    fn node_end(terminal: Option<&TerminalResources>, host: &str) -> Option<String> {
        if let Some(stop) = Self::box_stopped(terminal) { return Some(Self::box_stop_reason(stop, host)); }
        if let Some(k) = terminal.filter(|r| r.cgroup_empty).and_then(|r| r.oom.as_ref()) { return Some(Self::oom_reason(k, host)); }
        terminal.and_then(|r| r.tmp.as_ref()).filter(|t| t.full).map(|t| crate::job_tmp::full_reason(t, host))
    }

    /// An attempt the box's own guard stopped to save the box runs once more, on another node. Who never leaves its
    /// node stays here too (`fixed_to_its_node`). A job that declared its wall moves: unlike an overrun it has wall
    /// left, and takes that with it. -> false when it may not move: it then ends FAILED with the reason.
    fn try_box_stop_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some(stop) = Self::box_stopped(term.as_ref()) else { return false };
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            job.attempt_count < config.max_job_attempts && Self::fixed_to_its_node(job).is_none()
                && !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key("box_stopped"))
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let reason = format!("{}: moved to another node", Self::box_stop_reason(stop, &req.host));
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("box_stopped", json!(stop)), "BOX_STOP_REPLACED",
            json!({ "outcome": "BOX_STOP_REPLACED", "job_id": req.job_id, "from": req.host, "by": stop.by, "held_bytes": stop.held_bytes }), true, config, ts);
        true
    }

    /// A job's box went away under its running attempt (ssh session lost, adopted attempt ended without its exit, box
    /// restarted; `node_runner.rs`'s `Unavailable` errors). The attempt is stopped and the job runs again once on another
    /// node, marked `node_lost`, told why (`last_reason`). The loss is no verdict on the job: the reason carries an infra
    /// word and `requeue_job_record` clears the failure class, so the job is ACCEPTED again, not FAILED. A job that may
    /// not run twice (tries spent, pinned, or already moved off a lost node) stays FAILED with its reason. -> false then.
    fn try_lost_node_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, err: &FabError, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            job.attempt_count < config.max_job_attempts && Self::fixed_to_its_node(job).is_none()
                && !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key(LOST_NODE_KEY))
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let attempt = snap.jobs.get(&req.job_id).map_or(0, |j| j.attempt_count);
        let reason = format!("node lost on {} ({})", req.host, err.message);
        Self::back_to_queue(snap, req, None, None, &reason, (LOST_NODE_KEY, json!({ "from": req.host, "attempt": attempt })), "LOST_NODE_REPLACED",
            json!({ "outcome": "LOST_NODE_REPLACED", "job_id": req.job_id, "from": req.host, "attempt": attempt }), true, config, ts);
        true
    }

    /// An attempt that failed with a process of it killed for memory (`TerminalResources::oom`) runs once more: on
    /// another node when one can take it, else on this one when its memory admits the job again (a pinned job, a fleet
    /// of one). Who never leaves its node does not run again, as on a guard's stop. -> false when it may not, or did
    /// already.
    fn try_oom_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some((kill, tmp)) = term.filter(|r| r.cgroup_empty).and_then(|r| Some((r.oom?, r.tmp.filter(|t| t.full)))) else { return false };
        let Some(job) = snap.jobs.get(&req.job_id).filter(|job| job.current_attempt_id.as_deref() == Some(&req.attempt_id)
            && !job.state.is_terminal() && job.state != JobState::CancelRequested
            && job.attempt_count < config.max_job_attempts && Self::fixed_to_its_node(job).is_none()
            && !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key("oom_killed"))) else { return false };
        let moved = Self::movable_off(snap, job, req, executor, config);
        let reason = format!("{}: {}", Self::oom_reason(&kill, &req.host), if moved { "moved to another node" } else { "run again here once its memory admits it" });
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("oom_killed", json!(kill)), "OOM_KILL_REPLACED",
            json!({ "outcome": "OOM_KILL_REPLACED", "job_id": req.job_id, "from": req.host, "moved": moved, "kill": kill }), moved, config, ts);
        // A RAM tmp it had filled was memory of the job too: it runs again with its tmp on disk (`try_tmp_full_requeue`).
        if let (Some(t), Some(job)) = (tmp, snap.jobs.get_mut(&req.job_id)) {
            crate::job_tmp::mark_filled(job, &req.attempt_id, crate::job_tmp::TmpUse { peak_bytes: t.peak_bytes, size_bytes: t.size_bytes, full: true, at_ms: ts });
        }
        true
    }

    /// An attempt that failed with its RAM tmp full runs once more with its tmp on disk (crate::job_tmp): fab chose the size,
    /// so the end is no verdict on the job. It stays free to run on the same node, whose disk is not what filled, so a pinned
    /// job and a gate run again too, each with its whole declared wall. -> false when it may not, or did already.
    fn try_tmp_full_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, config: &FabConfig, ts: u64) -> bool {
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some(t) = term.filter(|r| r.cgroup_empty).and_then(|r| r.tmp).filter(|t| t.full) else { return false };
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| job.current_attempt_id.as_deref() == Some(&req.attempt_id)
            && !job.state.is_terminal() && job.state != JobState::CancelRequested
            && job.attempt_count < config.max_job_attempts && crate::job_tmp::filled(&job.extra).is_none());
        if !eligible { return false; }
        let reason = format!("{}: run again with its tmp on disk", crate::job_tmp::full_reason(&t, &req.host));
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("ram_tmp_full", json!(t)), "RAM_TMP_FULL_REPLACED",
            json!({ "outcome": "RAM_TMP_FULL_REPLACED", "job_id": req.job_id, "from": req.host, "size_bytes": t.size_bytes, "peak_bytes": t.peak_bytes }), false, config, ts);
        if let Some(job) = snap.jobs.get_mut(&req.job_id) {
            crate::job_tmp::mark_filled(job, &req.attempt_id, crate::job_tmp::TmpUse { peak_bytes: t.peak_bytes, size_bytes: t.size_bytes, full: true, at_ms: ts });
        }
        true
    }

    /// crate::reserves: an attempt a reserve's owner stopped (`JobEngine::reserve_yield_round`, the job's `YIELD_KEY` naming this very attempt) has ended, so its stop is confirmed and its claim goes: the job waits in the queue again, ACCEPTED, with no attempt charged and its `preempt_count` one up, and its node is not denied (the loan, not the node, ended).
    fn try_yield_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, config: &FabConfig, ts: u64) -> bool {
        let Some(job) = snap.jobs.get_mut(&req.job_id) else { return false };
        let Some(y) = job.extra.get(crate::reserves::YIELD_KEY).cloned() else { return false };
        if y.get("attempt").and_then(Value::as_str) != Some(req.attempt_id.as_str()) || job.current_attempt_id.as_deref() != Some(req.attempt_id.as_str())
            || !matches!(job.state, JobState::Running | JobState::Dispatched) { return false; }
        let why = format!("yielded on {}: {} (back in the queue, no attempt charged)", req.host, y.get("why").and_then(Value::as_str).unwrap_or("a reserve's owner woke"));
        Self::record_attempt_end(job, &req.attempt_id, &req.host, &why, Some(output.exit_code), ts, Self::attempt_history_max(config));
        Self::requeue_job_record(job, ts, config.default_job_timeout_secs, None);
        job.attempt_count = job.attempt_count.saturating_sub(1);
        job.current_attempt_id = None; job.log_path = Some(output.log_path.clone());
        let n = job.extra.get("preempt_count").and_then(Value::as_u64).unwrap_or(0).saturating_add(1);
        job.extra.insert("preempt_count".to_owned(), json!(n));
        let here = job.extra.get(SENT_BACK_BY_KEY).and_then(|by| by.get(&req.host)).and_then(Value::as_u64).unwrap_or(0).saturating_add(1);
        job.extra.entry(SENT_BACK_BY_KEY.to_owned()).or_insert_with(|| json!({}))[&req.host] = json!(here);
        job.extra.insert("last_reason".to_owned(), json!(why));
        if let Some(by) = y.get("for").and_then(Value::as_str) { job.extra.insert("preempted_by".to_owned(), json!(by)); }
        job.extra.remove(crate::reserves::BORROW_KEY); job.extra.remove(crate::reserves::YIELD_KEY);
        if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
            att.state = JobState::Cancelled; att.exit_code = Some(output.exit_code); att.log_path = Some(output.log_path.clone());
            att.reason = Some(why.clone()); att.finished_ms = Some(ts);
            att.extra.insert("yielded".to_owned(), y);
        }
        true
    }

    /// Who never leaves its node, whatever ended the attempt: LAND, actual gates, and jobs with a state home on it. A
    /// priority or a reserve claim is not a gate.
    fn fixed_to_its_node(job: &JobRecord) -> Option<&'static str> {
        if job.extra.get("kind").and_then(Value::as_str) == Some("LAND") {
            Some("LAND jobs do not move on overrun")
        } else if job.extra.get("gate").is_some_and(|v| !v.is_null()) {
            Some("gate jobs do not move on overrun")
        } else if job.extra.get(crate::sqlite_store::PRIOR_STATE_HOME_KEY).is_some_and(|v| !v.is_null()) {
            Some("state-home jobs do not move on overrun")
        } else {
            None
        }
    }

    /// Who stays put on an overrun: who is fixed to its node, and a job that declared its wall (`WALL_KEY`, fab test
    /// --wall-min, as every scripts/land gate since wave 3). A run past that wall is the verdict its caller asked for,
    /// not a node's fault. Apply this only to overrun: disk-full and a guard's stop have their own move policy.
    fn overrun_stays_put(job: &JobRecord) -> Option<&'static str> {
        Self::fixed_to_its_node(job).or_else(|| job.extra.contains_key(WALL_KEY)
            .then_some("a job with a declared wall owes its verdict within it: a run past it is that verdict"))
    }

    fn try_overrun_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            job.attempt_count < config.max_job_attempts && Self::overrun_stays_put(job).is_none()
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let attempt = snap.jobs.get(&req.job_id).map_or(0, |j| j.attempt_count);
        // The job's wall, not the request's: an attempt re-adopted after a fabd restart carries only what was left of it.
        let wall_s = snap.jobs.get(&req.job_id).map(|j| j.timeout_secs).filter(|&t| t > 0)
            .or(req.timeout_secs).unwrap_or(config.default_job_timeout_secs);
        let reason = format!("{OVERRUN_REASON} on {} past its {wall_s}s wall (attempt {attempt} of {}): moved to another node", req.host, config.max_job_attempts);
        Self::back_to_queue(snap, req, Some(output.exit_code), Some(output.log_path.as_str()), &reason, ("overrun", json!({ "from": req.host, "wall_s": wall_s, "attempt": attempt })), "OVERRUN_REPLACED",
            json!({ "outcome": "OVERRUN_REPLACED", "job_id": req.job_id, "from": req.host, "wall_s": wall_s, "attempt": attempt }), true, config, ts);
        // Its own run used the wall up: it stands in line anew, as a job submitted now.
        if let Some(job) = snap.jobs.get_mut(&req.job_id) {
            job.extra.insert(crate::store::LINE_SINCE_KEY.to_owned(), json!(ts));
            job.extra.remove(crate::store::WAITED_BEFORE_KEY);
        }
        true
    }

    fn wall_exceeded_reason(job: &JobRecord, host: &str, wall_s: u64, max_attempts: u32) -> String {
        let why = if job.attempt_count >= max_attempts { format!("attempt {} of {max_attempts}", job.attempt_count) }
            else if job.pin_host.is_some() { "pinned to its node".to_owned() }
            else { Self::overrun_stays_put(job).unwrap_or("no other node could take it").to_owned() };
        format!("WALL_EXCEEDED: ran past its {wall_s}s wall on {host} ({why})")
    }

    /// Write an attempt's end the store refused (`ended`: its job and its own record as the end left them; the store put both
    /// back). No other thread ends this attempt: unwritten, the job reads RUNNING until the stuck sweep calls it UNKNOWN, its
    /// verdict lost. The job is written only while it still names this attempt and has not ended otherwise. The run's place among the
    /// finished ones (`ended.2`) went back with them.
    fn write_end_again(store: &Mutex<Box<dyn FabStore>>, active_jobs: &Arc<Mutex<ActiveJobIndex>>, req: &ExecutionRequest, ended: (Option<JobRecord>, Option<AttemptRecord>, Option<WallSample>), config: &FabConfig) {
        for wait_ms in END_WRITE_AGAIN_MS {
            thread::sleep(Duration::from_millis(wait_ms));
            let Ok(mut guard) = store.lock() else { return };
            let snap = guard.snapshot_mut();
            if let (Some(now), Some(end)) = (snap.jobs.get_mut(&req.job_id), &ended.0) {
                if now.current_attempt_id.as_ref() == Some(&req.attempt_id) && !now.state.is_terminal() {
                    let revision = end.revision.max(now.revision.saturating_add(1));
                    *now = JobRecord { revision, ..end.clone() };
                }
            }
            if let (Some(now), Some(end)) = (snap.attempts.get_mut(&req.attempt_id).filter(|a| !a.state.is_terminal()), &ended.1) {
                *now = end.clone();
                if let Some(ran) = &ended.2 { Self::record_wall_sample(snap, ran.clone(), config); }
            }
            ActiveJobIndex::sync_locked(active_jobs, guard.snapshot(), &req.job_id, false);
            match guard.commit() {
                Ok(()) => return,
                Err(e) => {
                    ActiveJobIndex::mark_dirty_locked(active_jobs);
                    eprintln!("fabd: the end of {} attempt {} is not written: {}", req.job_id, req.attempt_id, e.message);
                }
            }
        }
    }

    fn spawn_attempt_thread(&self, exec_req: ExecutionRequest) {
        self.spawn_attempt(exec_req, false);
    }

    /// The attempt thread: launch `exec_req` (prepare, register_launch, execute), or with `adopt` re-adopt the attempt
    /// the last process launched (`Executor::adopt_attempt`), and record its end either way.
    fn spawn_attempt(&self, mut exec_req: ExecutionRequest, adopt: bool) {
        let (store, executor, config) = (Arc::clone(&self.store), Arc::clone(&self.executor), self.config.clone());
        let (quarantined, dispatch, watchdog, memory_claims, scratch_book) = (Arc::clone(&self.quarantined_nodes), Arc::clone(&self.dispatch_wake), Arc::clone(&self.watchdog_wake), Arc::clone(&self.memory_claims), Arc::clone(&self.scratch_book));
        let (grant_states, cpu_samples, draining, disk_full_requeue, job_quiet) = (Arc::clone(&self.grant_states), Arc::clone(&self.cpu_samples), Arc::clone(&self.draining), Arc::clone(&self.disk_full_requeue), Arc::clone(&self.job_quiet));
        let start_use = Arc::clone(&self.start_use);
        let paused = Arc::clone(&self.dispatch_lease);
        let active_jobs = Arc::clone(&self.active_jobs);
        let fail_req = exec_req.clone();
        let in_flight = InFlight(Arc::clone(&self.attempts_in_flight), exec_req.attempt_id.clone());
        if adopt {
            // In flight from now: a placement-health sweep never reads a re-adopted attempt as stuck before its thread runs.
            if let Ok(mut set) = in_flight.0.lock() { set.insert(exec_req.attempt_id.clone()); }
        }

        let submit_res = self.attempt_pool.submit(move || {
            let in_flight = in_flight;
            // The claims are the job's: an attempt that ends, or finds no launch, after its job started again leaves them to
            // the attempt that runs on them.
            let release = |snap: &StoreSnapshot, req: &ExecutionRequest| {
                if snap.jobs.get(&req.job_id).and_then(|j| j.current_attempt_id.as_ref()).is_some_and(|a| *a != req.attempt_id) { return; }
                if let Ok(mut c) = memory_claims.lock() { c.unplace(&req.job_id); }
                if let Ok(mut g) = grant_states.lock() { g.remove(&req.job_id); }
                if let Ok(mut s) = cpu_samples.lock() { s.remove(&req.job_id); }
            };
            // A job cancelled while its attempt waited for a thread stays cancelled (fail_attempt).
            let refuse = |mut guard: std::sync::MutexGuard<'_, Box<dyn FabStore>>, req: &ExecutionRequest, msg: String| {
                Self::fail_attempt(guard.snapshot_mut(), req, msg, now_ms(), Self::attempt_history_max(&config));
                ActiveJobIndex::sync_locked(&active_jobs, guard.snapshot(), &req.job_id, false);
                release(guard.snapshot(), req);
                let ended = (guard.snapshot().jobs.get(&req.job_id).cloned(), guard.snapshot().attempts.get(&req.attempt_id).cloned(), None);
                let refused = guard.commit().is_err();
                drop(guard);
                if refused {
                    ActiveJobIndex::mark_dirty_locked(&active_jobs);
                    Self::write_end_again(&store, &active_jobs, req, ended, &config);
                }
                dispatch.ring();
                watchdog.ring();
            };
            let run_result = if adopt {
                // A restart's re-adoption (recover_orphans): the attempt is launched already, on its node.
                // The first (startup) probe found a candidate. Only the node can confirm that the
                // second probe and attach succeeded. Do not wait for the job to finish to report it.
                let mut confirmed = false;
                let result = executor.adopt_attempt(&exec_req, &mut || {
                    if confirmed { return; }
                    confirmed = true;
                    eprintln!("fabd: restart: adopted {} attempt {} on {}", exec_req.job_id, exec_req.attempt_id, exec_req.host);
                    if let Ok(mut guard) = store.lock() {
                        if let Some(a) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) {
                            let n = a.extra.get(RESTART_ADOPTED_KEY).and_then(Value::as_u64).unwrap_or(0);
                            a.extra.insert(RESTART_ADOPTED_KEY.to_owned(), json!(n.saturating_add(1)));
                            if let Err(e) = guard.commit() { eprintln!("fabd: restart: adoption record for {} not saved: {e}", exec_req.job_id); }
                        }
                    }
                });
                if let Some(err) = result.as_ref().err().filter(|e| e.code != ErrorCode::Draining) {
                    let stage = if confirmed { "session lost after adoption" } else { "adoption failed" };
                    eprintln!("fabd: restart: {stage}: {} attempt {} on {} ({:?})", exec_req.job_id, exec_req.attempt_id, exec_req.host, err.code);
                }
                result
            } else {
                let mut isolation: Option<node_runner::JobIsolation> = None;
                if let Ok(guard) = store.lock() {
                    let snap = guard.snapshot();
                    let art_err_exit = crate::effective_artifact_error_exit(
                        snap.settings.get("artifact.error_exit"),
                        config.extra.get("artifact.error_exit"),
                    );
                    exec_req.env.insert(node_runner::INTERNAL_ARTIFACT_ERROR_EXIT_ENV.to_owned(), art_err_exit.to_string());
                    let sandbox = snap.settings.get("job.sandbox").and_then(Value::as_str).unwrap_or(&config.job_sandbox).to_owned();
                    let sandbox_net = snap.settings.get("job.sandbox_network").and_then(Value::as_str).unwrap_or(&config.job_sandbox_network).to_owned();
                    if let Some(job) = snap.jobs.get(&exec_req.job_id) {
                        let iso_net = job.extra.get("isolated_network").and_then(Value::as_str).map(str::to_owned);
                        let unsandboxed = requirements::effective_unsandboxed(&job.extra);
                        let user_manager = requirements::effective_user_manager(&job.extra);
                        let docker = job.extra.get("docker").and_then(Value::as_bool).unwrap_or(false);
                        let is_land = job.extra.get("kind").and_then(Value::as_str) == Some("LAND");
                        let hub_ports: Vec<u16> = job.extra.get("hub_ports").and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok())).collect()).unwrap_or_default();
                        let exec_id = job.extra.get("executor").and_then(Value::as_str)
                            .or_else(|| snap.nodes.get(&exec_req.host).and_then(|nd| nd.executor.as_deref()))
                            .or_else(|| (exec_req.host == "local").then_some("local"));
                        if let Some((_, why)) = node_runner::isolation_refusal(&sandbox, &sandbox_net, iso_net.as_deref(), exec_id, unsandboxed, user_manager, docker, &hub_ports, is_land) {
                            refuse(guard, &exec_req, format!("refused before launch: {why}"));
                            return;
                        }
                        isolation = node_runner::job_isolation(&sandbox, &sandbox_net, iso_net.as_deref(), unsandboxed, user_manager).ok().flatten();
                        if let Some(ref iso) = isolation {
                            exec_req.env.insert("FAB_JOB_NETWORK".to_owned(), iso.network.clone());
                            exec_req.env.insert("FAB_JOB_PID".to_owned(), iso.pid.clone());
                        }
                        if let Some(milli) = snap.nodes.get(&exec_req.host).and_then(|n| n.catalog_speed_milli).filter(|&m| m > 0) {
                            exec_req.env.entry("FAB_CORE_SPEED".to_owned()).or_insert_with(|| core_speed_env(milli));
                        }
                        if let Some(node_root) = executor.sandbox_node_root(&exec_req.host) {
                            let keep = node_runner::sandbox_keep(
                                snap.settings.get("job.sandbox_home_keep"),
                                config.extra.get("job.sandbox_home_keep"),
                            );
                            let hide = node_runner::sandbox_hide(
                                snap.settings.get("job.sandbox_hide"),
                                config.extra.get("job.sandbox_hide"),
                                &config.data_dir,
                            );
                            let repo_key = format!("{}-{}", job.project, job.repo);
                            exec_req.env.insert("FAB_KEY".to_owned(), repo_key.clone());
                            exec_req.env.insert("FAB_PROJECT_ID".to_owned(), job.project.clone());
                            let isolated_home = job.extra.get("isolated_home").and_then(Value::as_bool).unwrap_or(true);
                            if isolated_home {
                                exec_req.env.remove("FAB_HOME_PROFILE");
                            } else {
                                exec_req.env.insert("FAB_HOME_PROFILE".to_owned(), node_runner::OPEN_HOME_MARKER.to_owned());
                            }
                            exec_req.env.remove(node_runner::COMPILE_CACHE_ENV); // fab's own word, never a submitter's
                            if docker {
                                let least = crate::live_setting(&snap.settings, &config, node_runner::DOCKER_LEAST_CPUS).and_then(Value::as_u64)
                                    .unwrap_or(node_runner::DEFAULT_DOCKER_LEAST_CPUS);
                                exec_req.env.insert(node_runner::DOCKER_LEAST_CPUS_ENV.to_owned(), least.to_string());
                            }
                            match node_runner::box_node_argv(
                                &sandbox,
                                &node_root,
                                &keep,
                                &hide,
                                &repo_key,
                                &sandbox_net,
                                iso_net.as_deref(),
                                unsandboxed,
                                docker,
                                user_manager,
                                &exec_req.command,
                            ) {
                                Ok(mut boxed) => {
                                    // A debugger prints locals: only ordinary isolated tests, never
                                    // gates, shared homes or privileged runs.
                                    if sandbox == "bwrap" && isolated_home && !unsandboxed && !docker && !user_manager
                                        && job.extra.get("kind").and_then(Value::as_str) == Some("TEST")
                                        && Self::class_under(&config, job.land_priority, &job.extra) == "bulk"
                                    {
                                        let doc = crate::project_config::in_force(snap.projects.get(&job.project));
                                        let debug = doc.as_ref().and_then(|d| node_runner::failure_debug(d).ok().flatten());
                                        if let Some((tool, cap)) = debug.filter(|_| !Self::declared_gate(&Self::grant_policy_for(&config, snap), &job.extra)) {
                                            let wall = exec_req.timeout_secs.unwrap_or(config.default_job_timeout_secs);
                                            let by = now_ms().saturating_add(wall.saturating_mul(1000));
                                            let deadline = job.extra.get(WALL_BY_KEY).and_then(Value::as_u64).unwrap_or(by).min(by);
                                            // A program's own pass (serves.pass) has no reader who waits for the variables: its log only names the test.
                                            let own_pass = job.extra.get("serves").is_some_and(|s| s.get("pass").is_some());
                                            let tool = if own_pass { "" } else { tool };
                                            let before = crate::reds_first::rules(doc.as_ref()).map(|r| crate::reds_first::before(r, job, snap.jobs.values(), now_ms())).unwrap_or_default();
                                            node_runner::with_failure_debug(&mut boxed, exec_req.command.len(), tool, cap, deadline / 1000, before, &config);
                                        }
                                    }
                                    exec_req.command = boxed;
                                    if sandbox == "bwrap" && !unsandboxed && !user_manager {
                                        let setting = |k: &str| snap.settings.get(k).or_else(|| config.extra.get(k)).and_then(Value::as_str).map(str::to_owned);
                                        let checkout = setting("job.checkout_mount").unwrap_or_default();
                                        let root = setting("job.sccache_mount").unwrap_or_else(|| node_runner::DEFAULT_SCCACHE_MOUNT.to_owned());
                                        exec_req.env.extend(node_runner::fixed_mounts(&checkout, &root, &exec_req.cargo_target));
                                        let doc = crate::project_config::in_force(snap.projects.get(&job.project));
                                        let cached = compiler_use::project_compile_cache(doc.as_ref())
                                            .filter(|_| !root.is_empty() && matches!(exec_req.cargo_target, CargoTarget::Warm { .. } | CargoTarget::Room));
                                        if let Some(what) = cached {
                                            let what = if crate::incremental::judges(job) { "outside" } else { what };
                                            let size = setting("job.sccache_cache_size").unwrap_or_else(|| node_runner::DEFAULT_SCCACHE_CACHE_SIZE.to_owned());
                                            exec_req.env.insert(node_runner::COMPILE_CACHE_ENV.to_owned(), format!("{what} {size}"));
                                        }
                                    }
                                }
                                Err(err) => {
                                    refuse(guard, &exec_req, format!("refused before launch: {}", err.message));
                                    return;
                                }
                            }
                        }
                    }
                }
                let prepared = executor.prepare(&exec_req);
                // A launch or a withdrawal the store refused is judged and written again: unwritten, the job reads DISPATCHED,
                // which no sweep ends and a cancel takes for a command that never started.
                let mut again = END_WRITE_AGAIN_MS.into_iter();
                let launch = loop { match store.lock() {
                    Ok(mut guard) => {
                        let launched_ms = now_ms();
                        let launch = Self::register_launch(guard.snapshot_mut(), &exec_req, prepared.is_ok(), draining.load(Ordering::SeqCst) || DispatchLease::in_force(&paused), launched_ms);
                        ActiveJobIndex::sync_locked(&active_jobs, guard.snapshot(), &exec_req.job_id, false);
                        if launch == Launch::Run && prepared.is_ok() {
                            if let Some(ref iso) = isolation {
                                if let Some(att) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) { att.extra.insert("isolation".to_owned(), json!(iso)); }
                                if let Some(j) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id) { j.extra.insert("isolation".to_owned(), json!(iso)); }
                            } else if let Some(j) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id) {
                                j.extra.remove("isolation");
                            }
                        }
                        if launch == Launch::Run {
                            if let Ok(mut set) = in_flight.0.lock() { set.insert(exec_req.attempt_id.clone()); }
                            // Its age runs from launch, not placement: a slow prepare is no part of its busy window.
                            if let Ok(mut g) = grant_states.lock() {
                                if let Some(st) = g.get_mut(&exec_req.job_id) {
                                    st.running_since_s = Some(launched_ms as f64 / 1000.0);
                                    if st.claim_core_s.is_none() { st.claim_since_s = st.running_since_s; }
                                }
                            }
                        }
                        if let Err(e) = guard.commit() {
                            ActiveJobIndex::mark_dirty_locked(&active_jobs);
                            eprintln!("fabd: the launch of {} attempt {} is not written: {}", exec_req.job_id, exec_req.attempt_id, e.message);
                            if let Some(wait_ms) = again.next() {
                                drop(guard);
                                thread::sleep(Duration::from_millis(wait_ms));
                                continue;
                            }
                        }
                        // Cancelled, superseded or sent back by a drain before its launch: nothing runs on its claims.
                        if launch == Launch::Withdrawn { release(guard.snapshot(), &exec_req); }
                        if launch == Launch::Run { executor.expect_launch(&exec_req.attempt_id); }
                        break launch;
                    }
                    Err(_) => break Launch::Withdrawn,
                } };
                if launch == Launch::Withdrawn { dispatch.ring(); return; }

                prepared.and_then(|()| executor.execute(&exec_req))
            };
            // A transport handed off during shutdown has no result. Leave the durable attempt and
            // claim untouched for recover_orphans; in particular do not cancel or requeue it.
            if draining.load(Ordering::SeqCst) && run_result.as_ref().is_err_and(|e| e.code == ErrorCode::Draining) {
                executor.settled(&exec_req.attempt_id);
                return;
            }
            let terminal_read = match &run_result {
                Ok(o) if !o.cancelled => executor.terminal_resources(&exec_req.host, &exec_req.attempt_id),
                _ => None,
            };
            let mut run_result = run_result;
            if let (Ok(o), Some(usec)) = (run_result.as_mut(), terminal_read.as_ref().and_then(|r| r.cpu_usec)) {
                if o.cpu_s.is_none() { o.cpu_s = Some(usec as f64 / 1e6); }
            }
            let launch_wait = executor.launch_wait(&exec_req.attempt_id);
            executor.settled(&exec_req.attempt_id);
            if let Ok(mut q) = quarantined.lock() {
                match &run_result {
                    Ok(_) => { q.remove(&exec_req.host); }
                    Err(err) if err.code == ErrorCode::Unavailable && config.node_quarantine_ms > 0 => { q.insert(exec_req.host.clone(), now_ms().saturating_add(config.node_quarantine_ms)); }
                    Err(_) => {}
                }
            }
            let allow_disk_requeue = disk_full_requeue.load(Ordering::SeqCst);
            // One read of the log's end at most, before the store's lock. A log that cannot be read says nothing.
            let (mut lacks_tool, mut only_red) = (false, None);
            let (disk_full_hit, full_disk_end, log_says) = match &run_result {
                Ok(o) if !o.cancelled && !o.overrun && o.exit_code != 0 => {
                    let tail = read_log_tail(&o.log_path, LOG_END_BYTES);
                    lacks_tool = log_says::no_tool(o.exit_code, &tail);
                    only_red = crate::reds_first::only_red(&tail);
                    (disk_full_line(&tail), full_disk_end(&tail), log_says::no_docker(&tail))
                }
                Ok(o) if !o.cancelled && !o.overrun && o.exit_code == 0 => {
                    let tail = read_log_tail(&o.log_path, LOG_END_BYTES);
                    only_red = crate::reds_first::only_red(&tail);
                    (None, None, log_says::log_says(&tail, tail.len() == LOG_END_BYTES))
                }
                _ => (None, None, None),
            };

            let mut meter_sample = None;
            let mut ran: Option<WallSample> = None;
            let mut tmp_filled: Option<(KindKey, crate::job_tmp::TmpUse)> = None;
            let mut meter_run: Option<(PathBuf, crate::resource_meter::MeterRun)> = None;
            if let Ok(mut guard) = store.lock() {
                let ts = now_ms();
                let meter_path = crate::resource_meter::path_of(&config.data_dir, guard.snapshot().settings.get(crate::resource_meter::METER_FILE)
                    .or_else(|| config.extra.get(crate::resource_meter::METER_FILE)));
                if let (Some(w), Some(att)) = (launch_wait, guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id)) {
                    att.extra.insert(LAUNCH_WAIT_KEY.to_owned(), json!(w));
                }
                if let Some(node) = guard.snapshot_mut().nodes.get_mut(&exec_req.host).filter(|_| lacks_tool) { crate::probe::ask_tools_again(node); }
                match run_result {
                    Ok(output) => {
                        if let Some(r) = terminal_read.as_ref() {
                            if let Some(att) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) {
                                att.extra.entry("terminal_resources".to_owned()).or_insert_with(|| json!(r));
                            }
                        }
                        let requeued = (output.cancelled && Self::try_yield_requeue(guard.snapshot_mut(), &exec_req, &output, &config, ts))
                            || (allow_disk_requeue && disk_full_hit.as_deref().is_some_and(|line| {
                            Self::try_disk_full_requeue(guard.snapshot_mut(), &exec_req, &output, line, executor.as_ref(), &config, ts)
                        })) || (output.overrun && !output.cancelled
                            && Self::try_overrun_requeue(guard.snapshot_mut(), &exec_req, &output, executor.as_ref(), &config, ts))
                            || (output.exit_code != 0 && !output.cancelled && !output.overrun
                            && (Self::try_box_stop_requeue(guard.snapshot_mut(), &exec_req, &output, executor.as_ref(), &config, ts)
                                || Self::try_oom_requeue(guard.snapshot_mut(), &exec_req, &output, executor.as_ref(), &config, ts)
                                || Self::try_tmp_full_requeue(guard.snapshot_mut(), &exec_req, &output, &config, ts)));
                        // The one thing an attempt that runs again teaches: its kind fills a RAM tmp of that size.
                        tmp_filled = guard.snapshot().jobs.get(&exec_req.job_id).filter(|_| requeued).and_then(|j| {
                            crate::job_tmp::filled(&j.extra).filter(|(a, _)| *a == exec_req.attempt_id).map(|(_, t)| (Self::kind_key(j), t))
                        });
                        if !requeued {
                            let existing_reason = guard.snapshot().jobs.get(&exec_req.job_id)
                                .and_then(|j| j.extra.get("reason"))
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let is_silent = existing_reason.as_deref()
                                .is_some_and(|r| r.starts_with(crate::SILENT_REASON_PREFIX));
                            let final_state = if output.cancelled {
                                if is_silent { JobState::Failed } else { JobState::Cancelled }
                            } else if output.overrun { JobState::Failed } else if output.exit_code == 0 { JobState::Succeeded } else { JobState::Failed };
                            let (mut started_ms, mut terminal) = (None, None);
                            let mut resolved_failure_class: Option<FailureClass> = None;
                            let mut node_end: Option<String> = None;
                            let own_end = Self::oom_own_end(guard.snapshot(), &exec_req)
                                .filter(|_| final_state == JobState::Failed && !output.cancelled && !output.overrun);
                            if let Some(att) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) {
                                terminal = att.extra.get("terminal_resources").and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
                                // A log that ends on a full disk is no verdict, whatever the node read: a wrong word here never makes a
                                // green, it only has the question asked again. A move needs the node's reading (try_disk_full_requeue).
                                node_end = Self::node_end(terminal.as_ref(), &exec_req.host)
                                    .or_else(|| full_disk_end.as_ref().map(|line| format!("infra:disk_full on {} (exit {}: {line}). It is no verdict on the job", exec_req.host, output.exit_code)))
                                    .filter(|_| own_end.is_none() && final_state == JobState::Failed && !output.cancelled && !output.overrun);
                                resolved_failure_class = (final_state == JobState::Failed).then(|| {
                                    if own_end.is_some() { FailureClass::Test } else if node_end.is_some() || (output.cancelled && is_silent) || (output.overrun && !output.cancelled) {
                                        FailureClass::Infra
                                    } else {
                                        classify_failure(Some(output.exit_code), existing_reason.as_deref())
                                    }
                                });
                                started_ms = Some(att.started_ms); att.state = final_state; att.exit_code = Some(output.exit_code);
                                att.log_path = Some(output.log_path.clone()); att.finished_ms = Some(ts);
                                if let Some(cpu) = output.cpu_s { att.extra.insert("cpu_s".to_owned(), json!(cpu)); }
                                if output.overrun { att.reason = Some(OVERRUN_REASON.to_owned()); }
                                if let Some(why) = own_end.as_ref().or(node_end.as_ref()) { att.reason = Some(why.clone()); }
                                match resolved_failure_class {
                                    Some(fc) => { att.extra.insert(FAILURE_CLASS_KEY.to_owned(), json!(fc.as_str())); }
                                    None => { att.extra.remove(FAILURE_CLASS_KEY); }
                                }
                            }
                            if resolved_failure_class.is_none() && final_state == JobState::Failed {
                                resolved_failure_class = Some(if (output.cancelled && is_silent) || (output.overrun && !output.cancelled) || full_disk_end.is_some() {
                                    FailureClass::Infra
                                } else {
                                    classify_failure(Some(output.exit_code), existing_reason.as_deref())
                                });
                            }
                            let (mut wall_meta, mut unmetered_run) = (None, false);
                            let start_kept = StartRules::read(|k| guard.snapshot().settings.get(k).or_else(|| config.extra.get(k))).kept;
                            if let Some(job) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id) {
                                let why = if output.cancelled { "cancelled".to_owned() } else if output.overrun { OVERRUN_REASON.to_owned() } else { format!("exit {}", output.exit_code) };
                                Self::record_attempt_end(job, &exec_req.attempt_id, &exec_req.host, &why, Some(output.exit_code), ts, Self::attempt_history_max(&config));
                                wall_meta = Some((job.project.clone(), job.repo.clone(), job.extra.get(KIND_ID_KEY).and_then(Value::as_str).map(str::to_owned), job.expected_wall_ms,
                                    Some(Self::kind_key(job)).and_then(|k| k.tests.or(k.family)), if job.allocated_cores > 0 { job.allocated_cores } else { exec_req.cores }));
                                if job.current_attempt_id.as_deref() == Some(&exec_req.attempt_id) {
                                    job.state = final_state; job.exit_code = Some(output.exit_code); job.finished_ms = Some(ts);
                                    job.set_failure_class(resolved_failure_class);
                                    if let Some(cpu) = output.cpu_s { job.extra.insert("cpu_s".to_owned(), json!(cpu)); job.extra.remove("cpu_s_from"); }
                                    else if !output.cancelled { job.extra.remove("cpu_s"); job.extra.remove("cpu_s_from"); }
                                    if let Some(r) = terminal.as_ref() { job.extra.insert("terminal_resources".to_owned(), json!(r)); }
                                    // What its grant cost, by its kind and its steps' (crate::job_kinds::use_doc), read before the grant's state goes.
                                    if let Some(s) = started_ms {
                                        let held = grant_states.lock().ok().and_then(|g| g.get(&exec_req.job_id).map(|st| grant_release::claimed_cores(st, ts as f64 / 1000.0))).unwrap_or(f64::from(exec_req.cores));
                                        let tr = terminal.as_ref().or(terminal_read.as_ref());
                                        let cpu = output.cpu_s.filter(|_| !tr.is_some_and(|r| r.unmetered));
                                        let mut cost = job_kinds::use_doc(job, ts.saturating_sub(s) as f64 / 1000.0, held, cpu, tr.map_or(&[], |r| r.steps.as_slice()));
                                        // A run stopped early says nothing of what it would have used.
                                        if let Some(start) = start_use.lock().ok().and_then(|mut b| b.finish(&exec_req.job_id, &exec_req.attempt_id, job_kinds::kind_of(job), ts, cpu.filter(|_| !output.cancelled), start_kept)) {
                                            cost[job_kinds::START_KEY] = start;
                                        }
                                        job.extra.insert(job_kinds::USE_KEY.to_owned(), cost);
                                    }
                                    if !output.cancelled {
                                        meter_sample = Self::book_sample(&config, job);
                                        let tr = terminal.as_ref().or(terminal_read.as_ref());
                                        unmetered_run = tr.is_some_and(|r| r.unmetered);
                                        meter_run = meter_path.clone().zip(started_ms.and_then(|s| crate::resource_meter::MeterRun::of(
                                            job, &Self::book_key(job), &exec_req.host, s, ts, if job.allocated_cores > 0 { job.allocated_cores } else { exec_req.cores },
                                            output.cpu_s, tr.and_then(|r| r.memory_bytes), meter_sample.as_ref().and_then(|(_, s, _)| s.scratch_bytes),
                                            tr.and_then(|r| r.scratch_target).map(|t| t.as_str().to_owned()), tr.is_some_and(|r| r.unmetered),
                                        )));
                                    }
                                    if let Some(why) = own_end.as_ref().or(node_end.as_ref()) { job.extra.insert("reason".to_owned(), json!(why)); }
                                    // The state and exit stay the job's own; the reason only quotes its log.
                                    // A failed one's says how to get docker: only to a sandboxed job that ran without it and may ask.
                                    let wants_docker = final_state == JobState::Failed && own_end.is_none() && node_end.is_none()
                                        && job.extra.contains_key("isolation") && !job.extra.contains_key("isolated_network")
                                        && job.extra.get("docker").and_then(Value::as_bool) != Some(true);
                                    if let Some(says) = log_says.filter(|_| final_state == JobState::Succeeded || wants_docker) {
                                        job.extra.insert("reason".to_owned(), json!(says));
                                    }
                                    if output.overrun && !output.cancelled {
                                        // The wall's verdict (try_overrun_requeue moved it no further): FAILED, holding no
                                        // cores, as a stop (cancel_job) leaves a job. Never UNKNOWN: nothing of it runs.
                                        let wall_s = Some(job.timeout_secs).filter(|&t| t > 0).or(exec_req.timeout_secs).unwrap_or(config.default_job_timeout_secs);
                                        job.extra.insert("reason".to_owned(), json!(Self::wall_exceeded_reason(job, &exec_req.host, wall_s, config.max_job_attempts)));
                                        job.allocated_cores = 0;
                                    }
                                    match only_red {
                                        Some(command) => { job.extra.insert(crate::reds_first::ONLY_RED_KEY.to_owned(), json!(command)); }
                                        None => { job.extra.remove(crate::reds_first::ONLY_RED_KEY); }
                                    }
                                    job.log_path = Some(output.log_path);
                                    if !output.reserved_cpus.is_empty() { job.reserved_cpus = output.reserved_cpus; }
                                    job.updated_ms = ts; job.revision = job.revision.saturating_add(1);
                                }
                            }
                            if !output.cancelled {
                                if let (Some(start_ts), Some((project, repo, kind, expected_ms, family, cores))) = (started_ms, wall_meta) {
                                    let actual_ms = ts.saturating_sub(start_ts).max(1);
                                    // Its CPU over its wall, as the resource meter reads it (resource_meter::MeterRun::of): what a
                                    // kind's learned width is read from (learned_width); an unmetered run's use is no evidence.
                                    let used_cores = output.cpu_s.filter(|c| c.is_finite() && *c >= 0.0 && !unmetered_run).map(|c| c / (actual_ms as f64 / 1000.0));
                                    let sample = WallSample { host: exec_req.host.clone(), project, repo, kind, actual_ms, expected_ms,
                                        finished_ms: ts, family, cores: Some(cores).filter(|&c| c > 0), used_cores,
                                        // The most memory its run held, as the terminal record read it (node_runner's
                                        // `memory_bytes`): a kind's measured peak on a node class (placement.node_class_memory_guard).
                                        memory_bytes: terminal.as_ref().or(terminal_read.as_ref()).filter(|_| !unmetered_run).and_then(|r| r.memory_bytes).filter(|&b| b > 0) };
                                    ran = Some(sample.clone());
                                    Self::record_wall_sample(guard.snapshot_mut(), sample, &config);
                                }
                            }
                        }
                    }
                    // The box went away under the attempt: no verdict on the job, so it runs again once on another node.
                    Err(err) if err.code == ErrorCode::Unavailable && Self::try_lost_node_requeue(guard.snapshot_mut(), &exec_req, &err, executor.as_ref(), &config, ts) => {}
                    Err(err) => Self::fail_attempt(guard.snapshot_mut(), &exec_req, err.message, ts, Self::attempt_history_max(&config)),
                }
                if let Some(job) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id).filter(|j| j.state.is_terminal()) { Self::keep_last_cpu(job, &cpu_samples); }
                Self::end_differing_incremental(guard.snapshot_mut(), &exec_req.job_id, &config);
                ActiveJobIndex::sync_locked(&active_jobs, guard.snapshot(), &exec_req.job_id, false);
                Self::advance_bookings(
                    guard.snapshot_mut(),
                    &active_jobs,
                    ts,
                    &config,
                );
                // Fold learned meter sample, write the resource meter file, and release live claims before
                // dropping `store` so any caller observing the terminal job via `job.wait` / `job.get` immediately
                // sees the updated book and meter file and no background write races with `data_dir` teardown.
                if let Some((key, sample, terminal)) = meter_sample.take() {
                    if let Ok(mut book) = scratch_book.lock() {
                        if terminal { book.learn_terminal(key, sample); } else { book.learn(key, sample); }
                    }
                }
                if let Some((key, t)) = tmp_filled.take() {
                    if let Ok(mut book) = scratch_book.lock() { book.learn_tmp_full(&key, t); }
                }
                if let Some((path, run)) = meter_run.take() {
                    let policy = &config.book_policy;
                    if let Err(err) = crate::resource_meter::learn(&path, &run, policy.meter_runs.max(policy.learned_claim_runs), policy.meter_max_rows, config.state_file_mode) {
                        eprintln!("fabd: resource meter: cannot write {}: {err}", path.display());
                    }
                }
                release(guard.snapshot(), &exec_req);
                if let Ok(mut q) = job_quiet.lock() { q.remove(&exec_req.attempt_id); }
                let ended = (guard.snapshot().jobs.get(&exec_req.job_id).cloned(), guard.snapshot().attempts.get(&exec_req.attempt_id).cloned(), ran.take());
                if guard.commit().is_err() {
                    ActiveJobIndex::mark_dirty_locked(&active_jobs);
                    drop(guard);
                    Self::write_end_again(&store, &active_jobs, &exec_req, ended, &config);
                }
                drop(in_flight);
            }
            dispatch.ring();
            watchdog.ring();
        });

        if let Err(err) = submit_res {
            match err {
                crate::jobmeter::SubmitError::Shutdown => {
                    // The attempt pool shut down while this attempt was in the commit-to-submit window
                    // (e.g. `begin_drain` or `FabService::drop` calling `stop_dispatch` mid-round). Withdraw an
                    // unlaunched `Dispatched` placement back to `Accepted` with its try refunded — matching
                    // `register_launch` under `draining` — instead of failing the job permanently. For a restart
                    // adoption (`adopt`), leave the already-running job intact for the next boot.
                    if !adopt {
                        if let Ok(mut guard) = self.store.lock() {
                            Self::register_launch(guard.snapshot_mut(), &fail_req, true, true, now_ms());
                            self.sync_active_job(guard.snapshot(), &fail_req.job_id, false);
                            let _ = self.commit_store(guard.as_mut());
                        }
                    }
                    self.unplace_job_claims(&fail_req.job_id);
                }
                _ => {
                    if adopt { eprintln!("fabd: restart: adoption failed: {} attempt {} on {} (worker unavailable)", fail_req.job_id, fail_req.attempt_id, fail_req.host); }
                    if let Ok(mut guard) = self.store.lock() {
                        Self::fail_attempt(guard.snapshot_mut(), &fail_req, err.to_string(), now_ms(), Self::attempt_history_max(&self.config));
                        self.sync_active_job(guard.snapshot(), &fail_req.job_id, false);
                        let _ = self.commit_store(guard.as_mut());
                    }
                    self.unplace_job_claims(&fail_req.job_id);
                }
            }
        }
    }

    fn persisted_stop_target(&self, snap: &StoreSnapshot, job: &JobRecord) -> Option<PersistedStopTarget> {
        let host = job.assigned_host.as_deref().filter(|h| !h.is_empty() && *h != crate::sqlite_store::UNPLACED_NODE)?;
        fn push_key(keys: &mut Vec<String>, k: &str) {
            if !k.is_empty() && !keys.iter().any(|e| e == k) { keys.push(k.to_owned()); }
        }
        let mut keys = Vec::new();
        if let Some(att) = job.current_attempt_id.as_deref() { push_key(&mut keys, att); }
        if let Some(ek) = job.extra.get("prior_effect_key").and_then(Value::as_str) { push_key(&mut keys, ek); }
        let dom = if !self.config.domain_id.is_empty() { self.config.domain_id.as_str() } else { snap.domain_id.as_str() };
        if job.current_attempt_id.is_none() && keys.is_empty() && job.extra.contains_key("prior_op_id") && !dom.is_empty() {
            push_key(&mut keys, &crate::sqlite_store::prior_effect_key_for(dom, &job.job_id));
        }
        if keys.is_empty() { return None; }
        let executor_hint = job.extra.get("executor").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
            .or_else(|| if job.current_attempt_id.is_none() { snap.nodes.get(host).and_then(|n| n.executor.clone()).filter(|s| !s.is_empty()) } else { None });
        Some((host.to_owned(), keys, executor_hint))
    }

    fn stop_superseded_persisted(&self, items: Vec<(String, String, Vec<String>, Option<String>)>) {
        let finalized: Vec<String> = items.into_iter()
            .filter(|(_, h, keys, ex)| keys.iter().all(|k| self.executor.cancel_persisted_attempt(h, k, ex.as_deref()).is_ok()))
            .map(|(id, _, _, _)| id).collect();
        if finalized.is_empty() { return; }
        if let Ok(mut guard) = self.lock_store() {
            let ts = now_ms();
            for old_id in &finalized {
                if let Some(job) = guard.snapshot_mut().jobs.get_mut(old_id).filter(|j| j.state == JobState::CancelRequested) {
                    (job.state, job.finished_ms, job.assigned_host, job.allocated_cores, job.updated_ms) = (JobState::Cancelled, Some(ts), None, 0, ts);
                    job.revision = job.revision.saturating_add(1);
                }
                self.sync_active_job(guard.snapshot(), old_id, false);
            }
            Self::advance_bookings(guard.snapshot_mut(), &self.active_jobs, ts, &self.config);
            let _ = self.commit_store(guard.as_mut());
        }
        for old_id in &finalized { self.unplace_job_claims(old_id); }
    }

    /// Cancel a live job (kills active attempt if running).
    pub fn cancel_job(&self, job_id: &str) -> Result<JobRecord, FabError> {
        self.cancel_job_with_reason(job_id, None)
    }

    fn cancel_job_with_reason(&self, job_id: &str, reason: Option<String>) -> Result<JobRecord, FabError> {
        self.cancel_job_recording(job_id, |_| (reason, None))
    }

    /// Stop a job a sweep judged outside the store lock, unless `still` no longer holds of it: whether it was stopped.
    fn stop_job_if(&self, job_id: &str, reason: String, still: impl FnOnce(&StoreSnapshot, &JobRecord) -> bool) -> bool {
        self.cancel_job_judged(job_id, |snap, job| still(snap, job).then_some((Some(reason), None))).is_ok_and(|stopped| stopped.is_some())
    }

    /// Judge and name the stop under the launch lock: an accepted job can start between RPC authorization and here.
    pub(crate) fn cancel_job_recording(&self, job_id: &str,
        asked: impl FnOnce(&JobRecord) -> (Option<String>, Option<Value>),
    ) -> Result<JobRecord, FabError> {
        self.cancel_job_judged(job_id, |_, job| Some(asked(job)))?.ok_or_else(|| FabError::internal("a cancel that judges nothing was refused"))
    }

    /// `cancel_job_recording` whose judge may leave the job alone: None, with nothing changed.
    fn cancel_job_judged(&self, job_id: &str,
        asked: impl FnOnce(&StoreSnapshot, &JobRecord) -> Option<(Option<String>, Option<Value>)>,
    ) -> Result<Option<JobRecord>, FabError> {
        let (in_proc_att, persisted_target) = {
            let mut guard = self.lock_store()?;
            let (reason, cancel);
            let persisted_target = {
                let snap = guard.snapshot();
                let job = snap
                    .jobs
                    .get(job_id)
                    .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
                if job.state.is_terminal() {
                    return Ok(Some(job.clone()));
                }
                let Some(judged) = asked(snap, job) else { return Ok(None) };
                (reason, cancel) = judged;
                let unlaunched_current = job.current_attempt_id.is_some() && job.state == JobState::Dispatched;
                if !unlaunched_current
                    && matches!(job.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested | JobState::Unknown)
                {
                    self.persisted_stop_target(snap, job)
                } else {
                    None
                }
            };
            let job = guard
                .snapshot_mut()
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
            let ts = now_ms();
            // A job DISPATCHED has registered no launch (`register_launch`): the cancel wins the window under this same
            // lock, the attempt finds no launch to make, and there is nothing to kill. A launched one is killed.
            let att = job.current_attempt_id.clone().filter(|_| job.state != JobState::Dispatched);
            let unlaunched = job.current_attempt_id.clone().filter(|_| job.state == JobState::Dispatched);
            let needs_stop = att.is_some() || persisted_target.is_some();
            if needs_stop {
                job.state = JobState::CancelRequested;
                // Now: the claims below take its readings with them.
                Self::keep_last_cpu(job, &self.cpu_samples);
            } else {
                job.state = JobState::Cancelled;
                job.set_failure_class(None);
                job.finished_ms = Some(ts);
            }
            if let Some(ref why) = reason {
                job.extra.insert("reason".to_owned(), json!(why));
            }
            if let Some(mut cancel) = cancel {
                // The snapshot store keeps this receipt. SQLite supplies its canonical bytes in the same commit.
                cancel["receipt"] = json!(json!({"verb": "job.cancel", "key": cancel["key"], "outcome": job.state,
                    "detail": cancel["detail"]}).to_string());
                job.extra.insert("cancel_request".to_owned(), cancel);
            }
            job.updated_ms = ts;
            job.revision = job.revision.saturating_add(1);
            if let Some(a) = unlaunched.and_then(|id| guard.snapshot_mut().attempts.get_mut(&id)) {
                a.state = JobState::Cancelled;
                a.reason = Some(reason.clone().unwrap_or_else(|| "cancelled before launch".to_owned()));
                a.finished_ms = Some(ts);
            } else if let (Some(ref why), Some(ref att_id)) = (&reason, &att) {
                if let Some(a) = guard.snapshot_mut().attempts.get_mut(att_id) {
                    a.reason = Some(why.clone());
                }
            }
            self.sync_active_job(guard.snapshot(), job_id, false);
            if !needs_stop {
                Self::advance_bookings(guard.snapshot_mut(), &self.active_jobs, ts, &self.config);
            }
            self.commit_store(guard.as_mut())?;
            (att, persisted_target)
        };

        if in_proc_att.is_some() || persisted_target.is_some() {
            let killed = match in_proc_att {
                Some(ref att_id) => self.executor.cancel_attempt(att_id)?,
                None => false,
            };
            if !killed {
                if let Some((ref host, ref keys, ref exec_hint)) = persisted_target {
                    for key in keys {
                        self.executor.cancel_persisted_attempt(host, key, exec_hint.as_deref())?;
                    }
                }
                let mut guard = self.lock_store()?;
                let ts = now_ms();
                if let Some(job) = guard.snapshot_mut().jobs.get_mut(job_id) {
                    if job.state == JobState::CancelRequested {
                        let is_silent = job.extra.get("reason").and_then(Value::as_str).is_some_and(|r| r.starts_with(crate::SILENT_REASON_PREFIX));
                        job.state = if is_silent { JobState::Failed } else { JobState::Cancelled };
                        job.set_failure_class(is_silent.then_some(FailureClass::Infra));
                        job.finished_ms = Some(ts);
                        job.assigned_host = None;
                        job.allocated_cores = 0;
                        job.updated_ms = ts;
                        job.revision = job.revision.saturating_add(1);
                    }
                }
                self.sync_active_job(guard.snapshot(), job_id, false);
                Self::advance_bookings(guard.snapshot_mut(), &self.active_jobs, ts, &self.config);
                self.commit_store(guard.as_mut())?;
            }
        }
        self.unplace_job_claims(job_id);

        let guard = self.lock_store()?;
        guard
            .snapshot()
            .jobs
            .get(job_id)
            .cloned()
            .map(Some)
            .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))
    }

    pub fn resize_job(&self, job_id: &str, requested_cores: u32, by: &str) -> Result<JobRecord, FabError> {
        self.resize_limits(job_id, Some(requested_cores), None, by).map(|(job, _)| job)
    }

    pub(crate) fn resize_limits(&self, job_id: &str, cores: Option<u32>, wall: Option<u64>, by: &str) -> Result<(JobRecord, Option<String>), FabError> {
        self.regrant_job(job_id, cores, wall, false, Some(by))
    }

    /// `fab job priority`: put a waiting job in another class of the queue. Only its own sender may, and to any class it may
    /// name at submit, where nothing more is judged. Once the job has left the queue its class has done its work.
    pub(crate) fn set_priority(&self, job_id: &str, priority: &str, by: &str) -> Result<(JobRecord, String), FabError> {
        let mut guard = self.lock_store()?;
        let mut job = guard.snapshot().jobs.get(job_id).cloned()
            .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
        if job.submitted_by != by {
            return Err(FabError::forbidden(format!("only the sender of {job_id} may move its priority")));
        }
        if job.state != JobState::Accepted {
            return Err(FabError::conflict(format!("{job_id} is {:?}: only a waiting job's priority moves", job.state)));
        }
        let was = std::mem::replace(&mut job.priority, priority.to_owned());
        if was == job.priority { return Ok((job, format!("{job_id} already waits as {was}"))); }
        let kinds = self.job_kinds(guard.snapshot());
        let doc = kinds.doc(&self.kind_signs_with(&kinds, &self.grant_policy(guard.snapshot()), Self::effective_land_priority(&job), &job.priority, &job.extra, || self.families_of(&job)));
        job.extra.insert(job_kinds::KIND_KEY.to_owned(), doc);
        job.updated_ms = now_ms();
        job.revision = job.revision.saturating_add(1);
        guard.snapshot_mut().jobs.insert(job_id.to_owned(), job.clone());
        self.sync_active_job(guard.snapshot(), job_id, false);
        self.commit_store(guard.as_mut())?;
        drop(guard);
        self.ring_dispatch();
        let said = format!("{job_id} waits as {} now (it was {was})", job.priority);
        Ok((job, said))
    }

    fn raise_wall(&self, snap: &StoreSnapshot, job: &mut JobRecord, wall: u64) -> Result<(u64, String), FabError> {
        if !matches!(job.state, JobState::Accepted | JobState::Dispatched | JobState::Running) {
            return Err(FabError::new(ErrorCode::NotLive, format!("NOT_LIVE: {} is {:?}", job.job_id, job.state)));
        }
        let held = job.extra.get(WALL_KEY).and_then(Value::as_u64).or_else(|| declared_wall_ms(&job.extra))
            .filter(|&n| n > 0 && n < crate::sqlite_store::PRIOR_NO_WALL_MS as u64)
            .ok_or_else(|| FabError::new(ErrorCode::WallRefused, "NO_WALL: no wall to raise"))?;
        if job.extra.get("gate").and_then(|g| g.get("execution_ms")).is_some_and(|v| !v.is_null()) {
            return Err(FabError::new(ErrorCode::WallRefused, "GATE_BUDGET: execution budget fixed at submit"));
        }
        if job.command.first().is_some_and(|s| s == "fab-step-plan") {
            return Err(FabError::new(ErrorCode::WallRefused, "STEP_PLAN: wall fixed at launch"));
        }
        let max_min = self.config.extra.get("job.wall_extend_max_min").and_then(Value::as_u64).unwrap_or(2880);
        if wall > max_min.saturating_mul(60_000) || wall >= crate::sqlite_store::PRIOR_NO_WALL_MS as u64 {
            return Err(FabError::new(ErrorCode::WallRefused, format!("OVER_MAX: job.wall_extend_max_min is {max_min}")));
        }
        if wall < held {
            return Err(FabError::new(ErrorCode::WallRefused, format!("LOWER: {} holds a {held} ms wall", job.job_id)));
        }
        let start = job.extra.get(WALL_BY_KEY).and_then(Value::as_u64).map(|by| by.saturating_sub(held))
            .or_else(|| job.current_attempt_id.as_ref().and_then(|id| snap.attempts.get(id)).map(|a| a.started_ms));
        if start.is_some_and(|s| s.saturating_add(wall) <= now_ms()) {
            return Err(FabError::new(ErrorCode::WallRefused, "PASSED: the job has already run that long"));
        }
        if wall == held {
            return Ok((held, format!("UNCHANGED: {} already holds a {wall} ms wall", job.job_id)));
        }
        if let Some(start) = start { job.extra.insert(WALL_BY_KEY.to_owned(), json!(start.saturating_add(wall))); }
        job.extra.insert(WALL_KEY.to_owned(), json!(wall));
        job.extra.insert("wall_ms".to_owned(), json!(wall));
        let res = job.extra.entry("resources".to_owned()).or_insert_with(|| json!({}));
        if let Some(res) = res.as_object_mut() {
            let asked = res.get("wall_ms").and_then(Value::as_u64).unwrap_or(held);
            res.entry("wall_ms_asked").or_insert(json!(asked));
            res.insert("wall_ms".to_owned(), json!(wall));
        }
        job.timeout_secs = wall.div_ceil(1000);
        job.deadline_ms = Some(start.unwrap_or(job.queued_ms).saturating_add(wall));
        Ok((held, format!("WALL_RAISED {held} -> {wall} ms from its start: {}", job.job_id)))
    }

    fn answer_door_ask(&self, job_id: &str, attempt_id: &str, ask: &DoorAsk) {
        let was = self.lock_store().ok().and_then(|g| g.snapshot().jobs.get(job_id).map(|j| j.allocated_cores));
        let line = match self.regrant_job(job_id, Some(ask.cores), None, ask.release, None) {
            Ok((j, _)) => format!("{} {} -> {} cores", if ask.release { "RELEASED" } else { "RESIZED" }, was.unwrap_or(j.allocated_cores), j.allocated_cores),
            Err(e) => format!("REFUSED {}", e.message),
        };
        eprintln!("fabd: {job_id} asked its resize door for {}{} cores: {line}", if ask.release { "release " } else { "" }, ask.cores);
        self.executor.answer_door(attempt_id, ask, &line);
    }

    /// The one regrant of a live job (`resize_job`, `answer_door_ask`); of a queued one, a change of its ask.
    fn regrant_job(&self, job_id: &str, cores: Option<u32>, wall: Option<u64>, release: bool, by: Option<&str>) -> Result<(JobRecord, Option<String>), FabError> {
        let _moving = cores.map(|_| self.one_move(job_id));
        let mut guard = self.lock_store()?;
        let mut job = guard.snapshot().jobs.get(job_id).cloned()
            .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
        // Judge the wall before any executor or grant change.
        let mut raised = wall.map(|ms| self.raise_wall(guard.snapshot(), &mut job, ms)).transpose()?;
        // What the node was told and what it held before, should the store refuse the record of it.
        let mut told = None;
        if let Some(n) = cores {
            let ceiling = self.grant_ceiling(guard.as_ref(), &job, n, release)?;
            if let Some(att) = job.current_attempt_id.clone() {
                // The node answers without the store lock, on the claim it was asked with: a grow's cores are claimed first.
                let (gate_held, held) = (Self::held_for_gate(&job, &att), job.allocated_cores);
                let grow = if n > held { Some(self.claim_grow(guard.as_mut(), job_id, n, None)?) } else { None };
                drop(guard);
                let answer = self.resize_or_hold(gate_held, &att, n);
                guard = self.lock_store()?;
                let answered = answer.is_ok();
                let claim = if n > held { n } else { held };
                let now = guard.snapshot().jobs.get(job_id)
                    .filter(|j| j.state.is_live() && j.current_attempt_id.as_ref() == Some(&att) && j.allocated_cores == claim).cloned();
                // The wall is judged again: the job may have run past it, or had it raised, while its node answered.
                let settled = answer.and_then(|applied| {
                    job = now.ok_or_else(|| FabError::conflict(format!("job '{job_id}' ended or started again while its node answered the resize")))?;
                    raised = wall.map(|ms| self.raise_wall(guard.snapshot(), &mut job, ms)).transpose()?;
                    Ok(applied)
                });
                match settled {
                    Ok(applied) => self.record_regrant(guard.as_mut(), &mut job, applied, ceiling, release),
                    Err(e) => {
                        if let Some(grow) = grow { self.return_grow(guard.as_mut(), job_id, grow); }
                        drop(guard);
                        if answered { let _ = self.resize_or_hold(gate_held, &att, held); }
                        return Err(e);
                    }
                }
                told = Some((att, gate_held, held, grow));
            } else if job.waits_unplaced() {
                Self::move_ask(&mut job, n);
            } else {
                self.record_regrant(guard.as_mut(), &mut job, n, ceiling, release);
            }
        }
        let wall_said = raised.as_ref().map(|(_, said)| said.clone());
        let raised = raised.zip(wall).filter(|((was, _), ms)| was != ms);
        if cores.is_none() && raised.is_none() { return Ok((job, wall_said)); }
        let ts = now_ms();
        if let Some(((was, _), ms)) = raised {
            // The SQLite writer appends this detail to the submit operation in the wall's transaction.
            job.extra.insert("wall_raise".to_owned(), json!({"job_id": job_id, "was_ms": was, "wall_ms": ms, "by": by}));
        }
        job.updated_ms = ts;
        job.revision = job.revision.saturating_add(1);
        let was_new = guard.snapshot_mut().jobs.insert(job_id.to_owned(), job.clone()).is_none();
        self.sync_active_job(guard.snapshot(), job_id, was_new);
        if let Err(e) = self.commit_store(guard.as_mut()) {
            if let Some((att, gate_held, held, grow)) = told {
                if let Some(grow) = grow { self.return_grow(guard.as_mut(), job_id, grow); }
                drop(guard);
                let _ = self.resize_or_hold(gate_held, &att, held);
            }
            return Err(e);
        }
        if cores.is_none() { return Ok((job, wall_said)); }
        if job.waits_unplaced() {
            drop(guard);
            self.ring_dispatch();
            return Ok((job, wall_said));
        }
        if let Ok(mut states) = self.grant_states.lock() {
            if let Some(st) = states.get_mut(job_id) {
                let moment_s = ts as f64 / 1000.0;
                let applied = job.allocated_cores;
                if release { grant_release::release_claim(st, applied, moment_s); } else { grant_release::move_claim(st, applied, moment_s); }
                if let Some(by) = by { st.grant_by = Some(by.to_owned()); }
            }
        }
        Ok((job, wall_said))
    }

    /// The least and most cores a job was submitted with, whatever a resize in the queue made of them since: a later resize
    /// there may widen it back to them.
    fn asked_cores(job: &JobRecord) -> (u32, u32) {
        job.extra.get(ASKED_CORES_KEY).cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or((job.min_cores, job.max_cores))
    }

    /// The most cores `job` may be moved to, or why it may not be moved to `requested_cores` now.
    fn grant_ceiling(&self, guard: &dyn FabStore, job: &JobRecord, requested_cores: u32, release: bool) -> Result<u32, FabError> {
        let job_id = &job.job_id;
        if !job.state.is_live() {
            return Err(FabError::conflict(format!(
                "cannot resize terminal job '{job_id}' in state {:?}",
                job.state
            )));
        }
        let ceiling = if let Some(id) = &job.current_attempt_id {
            // A running job always has its attempt record: a restart writes back one it re-adopts without one
            // (recover_orphans, RESTART_REGAINED_REASON).
            let attempt = guard.snapshot().attempts.get(id)
                .filter(|a| a.job_id == job.job_id)
                .ok_or_else(|| FabError::conflict("current attempt record is missing"))?;
            Self::extract_u64_extra(&attempt.extra, "placed_cores", "placed_cores")
                .and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0)
                .unwrap_or(attempt.cores).max(if release { 0 } else { job.allocated_cores }).min(job.max_cores)
        } else {
            Self::asked_cores(job).1
        };
        if requested_cores < 1 || requested_cores > ceiling {
            return Err(FabError::bad_request(format!(
                "requested cores {requested_cores} outside 1..={ceiling}: the grant cannot exceed its placement (or ask before placement)"
            )));
        }

        // A node picked for a queued job was picked for its old ask: `move_ask` forgets it, so its room is not asked.
        if job.waits_unplaced() { return Ok(ceiling); }

        if let Some(host) = &job.assigned_host {
            if let Some(node) = guard.snapshot().nodes.get(host) {
                if requested_cores > job.allocated_cores {
                    let bar = self.stall_bar(guard.snapshot());
                    let mut ps = Vec::new();
                    if let Some(p) = node.io_pressure_full_pct.filter(|p| p.is_finite() && *p > bar) { ps.push(format!("I/O pressure {}", format_stall_pct(p))); }
                    if let Some(p) = node.memory_pressure_full_pct.filter(|p| p.is_finite() && *p > bar) { ps.push(format!("memory pressure {}", format_stall_pct(p))); }
                    if !ps.is_empty() { return Err(FabError::conflict(format!("{} is past placement.admit_io_pressure_max_pct {bar}", ps.join(" and ")))); }
                    if let Some(waiter) = self.kept_for_more_urgent(guard.snapshot(), host, crate::priority_rank(&job.priority)) {
                        return Err(FabError::conflict(format!("no growth on {host} now: the more urgent {waiter} waits for the cores that come free there")));
                    }
                    let max_allowed = self.grow_room(guard, job).unwrap_or(0);
                    if requested_cores > max_allowed {
                        return Err(FabError::conflict(format!(
                            "node '{host}' only has {max_allowed} cores available for resize (requested {requested_cores})"
                        )));
                    }
                }
            }
        }

        Ok(ceiling)
    }

    /// A queued job holds no grant: what moves is its ask, which placement reads, its least with it. The node its submit may
    /// have picked was picked for the old ask, and is forgotten with the cores it named there.
    fn move_ask(job: &mut JobRecord, cores: u32) {
        let asked = Self::asked_cores(job);
        job.extra.insert(ASKED_CORES_KEY.to_owned(), json!([asked.0, asked.1]));
        (job.min_cores, job.max_cores) = (asked.0.min(cores), cores);
        (job.assigned_host, job.allocated_cores) = (None, 0);
        let (least, most) = (json!(u64::from(job.min_cores) * 1000), json!(u64::from(cores) * 1000));
        job.extra.insert("cpu_millicores_asked".to_owned(), most.clone());
        if let Some(had) = job.extra.get_mut("cpu_min_millicores") { *had = least.clone(); }
        if let Some(res) = job.extra.get_mut("resources").and_then(Value::as_object_mut) {
            res.insert("cpu_millicores".to_owned(), most.clone());
            if let Some(had) = res.get_mut("cpu_millicores_asked") { *had = most; }
            if let Some(had) = res.get_mut("cpu_min_millicores") { *had = least; }
        }
    }

    /// Write the grant `applied` to `job` and to its attempt's record.
    fn record_regrant(&self, guard: &mut dyn FabStore, job: &mut JobRecord, applied: u32, ceiling: u32, release: bool) {
        let refreshed_props = self.build_memory_props(&job.extra, job.assigned_host.as_deref().and_then(|h| guard.snapshot().nodes.get(h)),
            crate::job_tmp::JobTmp::of(job, job.current_attempt_id.as_deref()).as_ref());
        let gate_min = self.gate_minimum(guard.snapshot());
        Self::apply_grant_resize(job, applied, None, gate_min);
        job.extra.insert("memory_props".to_owned(), json!(refreshed_props));
        if let Some(att_id) = &job.current_attempt_id {
            if let Some(a) = guard.snapshot_mut().attempts.get_mut(att_id) {
                // Preserve the conservative ceiling on pre-upgrade attempts before replacing their current grant.
                if !a.extra.get("placed_cores").and_then(Value::as_u64).is_some_and(|n| n > 0 && n <= u32::MAX as u64) {
                    a.extra.insert("placed_cores".to_owned(), json!(ceiling));
                }
                if release { a.extra.insert("placed_cores".to_owned(), json!(applied)); }
                a.cores = applied;
            }
        }
    }

    pub fn wait_job(&self, job_id: &str, seen: Option<u64>, timeout_ms: u64) -> Result<JobRecord, FabError> {
        let mut follower = self.follow(job_id);
        let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(timeout_ms as f64 / 1000.0);
        let mut waiter = self.job_feed.open();
        let mut last = timeout_ms == 0;
        loop {
            let job = {
                let store = self.lock_store()?;
                let snap = store.snapshot();
                match snap.jobs.get(job_id) {
                    Some(job) => {
                        waiter.watch(snap, 0, job_id, seen);
                        job.clone()
                    }
                    // The commit that ended it may also have dropped it from memory (store.finished_jobs_load_bytes).
                    None => store.job_beyond_snapshot(job_id)?.and_then(|mut beyond| beyond.jobs.remove(job_id))
                        .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?,
                }
            };
            if last || job.state.is_terminal() || seen != Some(job.revision) {
                follower.terminal = job.state.is_terminal();
                return Ok(job);
            }
            last = waiter.take(deadline).over || Instant::now() >= deadline;
        }
    }

    fn job_class(&self, job: &JobRecord) -> &'static str {
        self.job_class_of(job.land_priority, &job.extra)
    }

    /// The owner of the cores `fab.land_reserve` keeps (crate::reserves): a land class (`job_class_of` not bulk) or a
    /// landing's own test job at a reserve priority. It takes the reserve, and no other work borrows it while such work
    /// waits short of cores. Every other p0 borrows, as any job does: while its priority alone made it an owner, two
    /// other projects' p0 jobs sat on a node's kept cores as a landing's tests waited. The disk
    /// `fab.land_disk_reserve_gb` keeps cannot be taken back, so it stays open to any p0 (`serves_first`).
    fn takes_land_reserve(&self, land_priority: bool, priority: &str, extra: &BTreeMap<String, Value>) -> bool {
        self.job_class_of(land_priority, extra) != "bulk"
            || is_reserve_job(land_priority, priority, &self.config.reserve_priorities) && class_key(extra).is_some_and(|k| k.starts_with(LANDING_KEY_PREFIX))
    }

    /// Land work or any p0: cores that come free stay with it at once while it waits (`core_hold`).
    fn serves_first(&self, job: &JobRecord) -> bool { self.land_first_job(job) || self.job_class(job) != "bulk" }

    /// Work at a reserve priority (fab.reserve_priorities, p0, or land_priority: the land queue's train gate, a release build
    /// asked at release.follow.build_priority p0): the land reserve's first owner, served before land work below that
    /// priority (crate::reserves::LAND_FIRST_KEY).
    fn land_first_job(&self, job: &JobRecord) -> bool {
        is_reserve_job(job.land_priority, &job.priority, &self.config.reserve_priorities)
    }

    /// Land work below a reserve priority (the land queue's normal pre-gates and preflights): it takes the land reserve only
    /// while no `land_first_job` waits on it there (crate::reserves::LAND_FIRST_KEY).
    fn below_land_first(&self, land_priority: bool, priority: &str, land_work: bool) -> bool {
        land_work && !is_reserve_job(land_priority, priority, &self.config.reserve_priorities)
    }

    /// `takes_land_reserve` of a recorded job.
    fn job_takes_land_reserve(&self, job: &JobRecord) -> bool {
        self.takes_land_reserve(job.land_priority, &job.priority, &job.extra)
    }

    fn job_class_of(&self, land_priority: bool, extra: &BTreeMap<String, Value>) -> &'static str { Self::class_under(&self.config, land_priority, extra) }

    /// Land and gate work: what a RED hold fences (crate::node_drain::fences, `land`) and so what `fab node return` of a
    /// RED hold waits out (crate::node_drain::running_on, each row's `land`), and the runs that size the land disk reserve
    /// (`Sample::land`): not every job that takes the reserve, which a p0 batch does too.
    pub(crate) fn land_work_under(config: &FabConfig, job: &JobRecord) -> bool {
        Self::class_under(config, job.land_priority, &job.extra) != "bulk"
    }

    fn class_under(config: &FabConfig, land_priority: bool, extra: &BTreeMap<String, Value>) -> &'static str {
        if let Some(class) = land_gate_class(land_priority, extra) { return class; }
        let op_key = class_key(extra);
        if op_key.is_some_and(|k| k.starts_with(KEEPER_KEY_PREFIX)) { return "keeper"; }
        let prefix = config.push_proof_key_prefix.as_str();
        if !prefix.is_empty() && op_key.is_some_and(|k| k.starts_with(prefix)) { return "push-proof"; }
        "bulk"
    }

    /// client.lost_grace_s as it stands now: a live config.set over the start-up policy.
    pub(crate) fn client_lost_grace_s(&self, snap: &StoreSnapshot) -> u64 {
        self.live_setting(snap, "client.lost_grace_s").and_then(Value::as_u64).unwrap_or(self.config.client_lost_grace_s)
    }

    fn client_lost_reason(&self, snap: &StoreSnapshot, job: &JobRecord, now: u64, grace: u64, keep_kinds: &[String]) -> Option<String> {
        // A waiting job (ACCEPTED) costs its absent client nothing and is never ended for it.
        if grace == 0 || !job.state.is_live() || job.state == JobState::Accepted || job.extra.get("custody").and_then(Value::as_str) != Some("attached") {
            return None;
        }
        let (active, last) = self.followers.lock().ok()
            .and_then(|m| m.get(&job.job_id).copied())
            .unwrap_or((0, None));
        if active > 0 { return None; }
        // A client that left while the job waited leaves it the whole grace once it runs.
        let run_began = job.current_attempt_id.as_ref().and_then(|id| snap.attempts.get(id)).map_or(job.created_ms, |a| a.started_ms);
        let since = last.unwrap_or(0).max(self.started_at_ms).max(run_began);
        let gone_s = now.saturating_sub(since) / 1000;
        if gone_s < grace { return None; }
        let cls = self.job_class(job);
        if keep_kinds.iter().any(|k| k == cls) { return None; }
        Some(format!("CLIENT_LOST: client lost for {gone_s}s (client.lost_grace_s {grace}); kind {cls} not in client.keep_kinds"))
    }

    pub fn reap_client_lost(&self) -> Result<Vec<String>, FabError> {
        let grace = self.client_lost_grace_s(self.lock_store()?.snapshot());
        if grace == 0 { return Ok(Vec::new()); }
        let now = now_ms();
        if let Ok(mut map) = self.followers.lock() {
            let cutoff = now.saturating_sub(grace.saturating_mul(1000));
            map.retain(|_, (active, last)| *active > 0 || last.is_some_and(|t| t >= cutoff));
        }
        let keep_kinds = self.config.effective_client_keep_kinds();
        let victims: Vec<(String, String)> = {
            let guard = self.lock_store()?;
            let snap = guard.snapshot();
            let live = self.live_job_ids(snap);
            live.iter(snap)
                .filter_map(|j| self.client_lost_reason(snap, j, now, grace, &keep_kinds).map(|r| (j.job_id.clone(), r)))
                .collect()
        };
        let mut reaped = Vec::with_capacity(victims.len());
        for (job_id, reason) in victims {
            // Each stop before this one waited for its node: this job's client may be back.
            if self.stop_job_if(&job_id, reason, |snap, j| self.client_lost_reason(snap, j, now_ms(), grace, &keep_kinds).is_some()) {
                reaped.push(job_id);
            }
        }
        Ok(reaped)
    }

    /// Shared requeue transition helper: stamps fresh `queued_ms`, `deadline_ms`, `requeue_count`,
    /// and `revision` for displaced and reconciled jobs alike. The job keeps its place in line (JobRecord::line_since_ms).
    fn requeue_job_record(
        job: &mut JobRecord,
        ts: u64,
        default_timeout_secs: u64,
        displaced_by: Option<String>,
    ) {
        let t_secs = if job.timeout_secs > 0 {
            job.timeout_secs
        } else {
            default_timeout_secs
        };
        job.state = JobState::Accepted;
        job.assigned_host = None;
        job.allocated_cores = 0;
        job.displaced_by = displaced_by;
        if let Some(waited) = job.extra.remove(crate::store::STARTED_WAITED_KEY) { job.extra.insert(crate::store::WAITED_BEFORE_KEY.to_owned(), waited); }
        job.queued_ms = ts;
        job.deadline_ms = Some(ts.saturating_add(t_secs.saturating_mul(1000)));
        job.requeue_count = job.requeue_count.saturating_add(1);
        job.revision = job.revision.saturating_add(1);
        job.updated_ms = ts;
        // Its next run has the whole declared wall: this one's end was fab's doing or its node's.
        job.extra.remove(WALL_BY_KEY);
        // The attempt that ended is not the run the book learns from (book_sample): the next one's reading replaces it.
        job.extra.remove("terminal_resources");
        job.set_failure_class(None);
    }

    pub fn recover_orphans(&self) -> Result<Value, FabError> {
        let plans: Vec<restart_ask::Plan> = {
            let guard = self.lock_store()?;
            let snap = guard.snapshot();
            let live = self.live_job_ids(snap);
            live.iter(snap)
                .filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested))
                .map(|j| {
                    let target = if j.current_attempt_id.is_some() && j.state == JobState::Dispatched {
                        None
                    } else {
                        self.persisted_stop_target(snap, j)
                    };
                    let adoptable = j.current_attempt_id.clone().filter(|_| restart_may_adopt(j));
                    (j.job_id.clone(), target, adoptable)
                })
                .collect()
        };
        let restart_ask::Answers { adopt, stop_confirmed: stop_confirmed_map, failed_probes } = self.ask_nodes(&plans);
        let mut guard = self.lock_store()?;
        let ts = now_ms();
        let (mut requeued, mut unknown, mut cancelled, mut freed) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut adopted: Vec<(ExecutionRequest, JobRecord, u32)> = Vec::new();
        for (job_id, _, _) in &plans {
            let snap = guard.snapshot_mut();
            let Some(job) = snap.jobs.get_mut(job_id) else { continue };
            if !matches!(job.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested) { continue; }
            if adopt.contains(job_id) && job.state == JobState::Running {
                // Same job, attempt and fence: RUNNING still, its claim kept; the attempt thread follows it to its end.
                if let Some(found) = self.adoption_of(snap, job_id, ts) { adopted.push(found); }
                continue;
            }
            let attempt = job.current_attempt_id.clone();
            let ended_on = job.assigned_host.clone().unwrap_or_default();
            let stop_confirmed = stop_confirmed_map.get(job_id).copied().unwrap_or(true);
            let tries = job.attempt_count;
            let (attempt_state, why) = match (job.state, attempt.is_some(), stop_confirmed) {
                (JobState::CancelRequested, _, true) => {
                    (job.state, job.finished_ms, job.assigned_host, job.allocated_cores) = (JobState::Cancelled, Some(ts), None, 0);
                    // A restart confirms the stop; it is not the sender of an attributed cancel.
                    if !job.extra.contains_key("cancel_request") {
                        job.extra.insert("reason".to_owned(), json!(RESTART_CANCELLED_REASON));
                    }
                    cancelled.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Cancelled, RESTART_CANCELLED_REASON)
                }
                (_, false, true) => {
                    (job.state, job.assigned_host, job.allocated_cores) = (JobState::Unknown, None, 0);
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_PRIOR_STOPPED_REASON));
                    unknown.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Unknown, RESTART_PRIOR_STOPPED_REASON)
                }
                (_, false, false) => {
                    job.state = JobState::Unknown;
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_PRIOR_ATTEMPT_REASON));
                    unknown.push(job_id.clone());
                    (JobState::Unknown, RESTART_PRIOR_ATTEMPT_REASON)
                }
                (JobState::Running | JobState::CancelRequested, true, false) => {
                    job.state = JobState::Unknown;
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_STOP_UNCONFIRMED_REASON));
                    unknown.push(job_id.clone());
                    (JobState::Unknown, RESTART_STOP_UNCONFIRMED_REASON)
                }
                (JobState::Dispatched, true, _) => {
                    job.state = JobState::Accepted;
                    (job.assigned_host, job.allocated_cores, job.current_attempt_id) = (None, 0, None);
                    job.attempt_count = job.attempt_count.saturating_sub(1);
                    job.extra.remove(WALL_BY_KEY);
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_WITHDRAWN_REASON));
                    requeued.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Cancelled, RESTART_WITHDRAWN_REASON)
                }
                (_, true, true) if self.config.restart_requeue => {
                    Self::requeue_job_record(job, ts, self.config.default_job_timeout_secs, None);
                    job.current_attempt_id = None;
                    job.attempt_count = job.attempt_count.saturating_sub(1); // the restart's, not the job's: never toward max_job_attempts
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_REQUEUED_REASON));
                    requeued.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Unknown, RESTART_REQUEUED_REASON)
                }
                (_, true, true) => {
                    job.state = JobState::Unknown;
                    (job.assigned_host, job.allocated_cores) = (None, 0);
                    job.attempt_count = job.attempt_count.saturating_sub(1);
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_UNKNOWN_REASON));
                    unknown.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Unknown, RESTART_UNKNOWN_REASON)
                }
                _ => continue,
            };
            if let Some(a) = attempt.as_deref() { Self::record_attempt_end(job, a, &ended_on, why, None, ts, Self::attempt_history_max(&self.config)); }
            job.updated_ms = ts;
            job.revision = job.revision.saturating_add(1);
            let refunded = job.attempt_count < tries;
            if let Some(att) = attempt.as_ref().and_then(|a| snap.attempts.get_mut(a)).filter(|a| !a.state.is_terminal()) {
                (att.state, att.reason, att.finished_ms) = (attempt_state, Some(why.to_owned()), Some(ts));
            }
            if let Some(a) = attempt.as_deref().filter(|_| refunded) { Self::refund_attempt(&mut snap.attempts, a); }
        }
        let candidates: Vec<String> = adopted.iter().map(|(r, _, _)| r.job_id.clone()).collect();
        for (job_id, _, _) in &plans {
            self.sync_active_job(guard.snapshot(), job_id, false);
        }
        if !plans.is_empty() {
            self.commit_store(guard.as_mut())?;
            eprintln!(
                "fabd: restart: {} job(s) of the last process: pending adoption {candidates:?}, probe did not confirm {failed_probes:?}, requeued {requeued:?}, unknown {unknown:?}, cancelled {cancelled:?} (job.restart_requeue {})",
                plans.len(), self.config.restart_requeue
            );
        }
        // Publish adopted claims under the same store lock as placement and live reclassification.
        for job_id in freed { self.unplace_job_claims(&job_id); }
        for (req, job, placed) in &adopted {
            self.record_placed_claims(guard.snapshot(), &req.host, job, job.allocated_cores, *placed, ts);
            self.claim_tmp(&req.host, &job.job_id, crate::job_tmp::JobTmp::of(job, Some(&req.attempt_id)).as_ref());
        }
        drop(guard);
        for (req, _, _) in adopted { self.spawn_attempt(req, true); }
        Ok(json!({ "pending_adoption": candidates, "unconfirmed_probes": failed_probes, "requeued": requeued, "unknown": unknown, "cancelled": cancelled }))
    }

    /// What re-adopts the attempt of a RUNNING job no thread of this process follows (`spawn_attempt` with `adopt`): its
    /// request, its record and the cores it was placed with.
    fn adoption_of(&self, snap: &mut StoreSnapshot, job_id: &str, ts: u64) -> Option<(ExecutionRequest, JobRecord, u32)> {
        let job = snap.jobs.get(job_id)?;
        let (att, host) = (job.current_attempt_id.clone()?, job.assigned_host.clone()?);
        if !snap.attempts.contains_key(&att) {
            let job = job.clone();
            let placed = job.min_cores.max(job.allocated_cores).min(job.max_cores);
            let extra = self.attempt_extra(snap, &job, &host, &att, placed, None);
            snap.attempts.insert(att.clone(), AttemptRecord {
                attempt_id: att.clone(), job_id: job_id.to_owned(), attempt_num: job.attempt_seq().max(1), host: host.clone(),
                cores: job.allocated_cores, state: JobState::Running, exit_code: None,
                reason: Some(RESTART_REGAINED_REASON.to_owned()), log_path: None,
                // Preserve the missing-record timeout fallback. Queue wait is not runtime;
                // persist the first recovery time so later restarts do not reset this budget.
                started_ms: ts, finished_ms: None, extra,
            });
        }
        let attempt = snap.attempts.get(&att);
        let started = attempt.map_or(ts, |a| a.started_ms);
        let job = snap.jobs.get(job_id).cloned()?;
        // A gate may have grown since placement. Only the starting grant is protected after restart.
        let placed = attempt.and_then(|a| a.extra.get("placed_cores")).and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0).unwrap_or(job.allocated_cores);
        let mut req = self.execution_request(snap, &job, att, host, job.allocated_cores, None, LinkBounds::default());
        let timeout = if job.timeout_secs > 0 { job.timeout_secs } else { self.config.default_job_timeout_secs };
        let left = timeout.saturating_sub(ts.saturating_sub(started) / 1000).min(self.wall_left_s(&job, ts));
        req.timeout_secs = Some(left.max(1));
        Some((req, job, placed))
    }

    /// Reconcile `Unknown` / overrun / displaced `Accepted` jobs by attempting re-placement (`job.reconcile`). An UNKNOWN
    /// job's old run may live on where fabd lost sight of it, so its node is asked first: a run that ended by itself gives its
    /// exit (`adopted` in the answer), any other is told to stop, and the job starts again only once the node says that run is
    /// stopped or absent. One whose node does not answer, or is not known, stays UNKNOWN (`kept`) for the next reconcile or a
    /// cancel. One no node has room for goes back to the queue.
    pub fn reconcile_jobs(&self) -> Result<Value, FabError> {
        // Nothing starts now, so no run is stopped for it: the pass answers.
        if self.config.effective_scheduler_role() == SchedulerRole::Worker || self.is_draining() || self.is_dispatch_paused() { return self.place_queued(Some(&BTreeMap::new())); }
        let unknown: Vec<(JobRecord, Option<PersistedStopTarget>)> = {
            let guard = self.lock_store()?;
            let snap = guard.snapshot();
            snap.jobs.values().filter(|j| j.state == JobState::Unknown && self.may_be_placed(j)).cloned().map(|mut j| {
                // The stuck sweep gave its cores back and its host with them: its attempt still names the node.
                if j.assigned_host.is_none() {
                    j.assigned_host = j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).map(|a| a.host.clone());
                }
                let target = self.persisted_stop_target(snap, &j);
                (j, target)
            }).collect()
        };
        // Without the store lock, and a node that does not answer is asked once.
        let (mut ended, mut exited, mut kept, mut silent) = (BTreeMap::new(), Vec::new(), Vec::new(), BTreeMap::<String, String>::new());
        for (job, target) in unknown {
            let (job_id, att) = (job.job_id.clone(), job.current_attempt_id.clone());
            let Some((host, keys, executor)) = target else {
                if att.is_none() { ended.insert(job_id, att); } else {
                    kept.push(json!({ "job_id": job_id, "reason": "the node of its old run is not known" }));
                }
                continue;
            };
            if !silent.contains_key(&host) {
                // Only an attempt its node knows by its own id alone has the log and the exit an adoption reads (`restart_may_adopt`).
                let own = att.as_deref().filter(|a| keys == [*a]);
                let seen = own.map_or(Ok(PersistedAttempt::Unsupported), |a| self.executor.probe_persisted_attempt(&host, a, executor.as_deref()));
                let stopped = match seen {
                    Ok(PersistedAttempt::Exited(_)) => { exited.push((job_id, att, host)); continue; }
                    Ok(_) => keys.iter().try_for_each(|key| self.executor.cancel_persisted_attempt(&host, key, executor.as_deref()).map(|_| ())),
                    Err(e) => Err(e),
                };
                if let Err(e) = stopped { silent.insert(host.clone(), e.message); }
            }
            if let Some(why) = silent.get(&host) {
                eprintln!("fabd: reconcile: {job_id} stays UNKNOWN: its old run on {host} is not known to have ended: {why}");
                kept.push(json!({ "job_id": job_id, "host": host, "reason": format!("its old run is not known to have ended: {why}") }));
                continue;
            }
            ended.insert(job_id, att);
        }
        let adopted = self.adopt_exited(exited)?;
        let mut placed = self.place_queued(Some(&ended))?;
        self.requeue_ended(&ended)?;
        if !kept.is_empty() { placed["kept"] = json!(kept); }
        if !adopted.is_empty() { placed["adopted"] = json!(adopted); }
        Ok(placed)
    }

    /// UNKNOWN jobs whose run ended by itself on its node (job, attempt, host): RUNNING again for as long as its adoption
    /// takes to read the exit and the log, by the one path that ends every attempt.
    fn adopt_exited(&self, exited: Vec<(String, Option<String>, String)>) -> Result<Vec<String>, FabError> {
        if exited.is_empty() { return Ok(Vec::new()); }
        let (ts, mut found) = (now_ms(), Vec::new());
        let mut guard = self.lock_store()?;
        for (job_id, att, host) in exited {
            let snap = guard.snapshot_mut();
            let cores = att.as_ref().and_then(|a| snap.attempts.get(a)).map(|a| a.cores);
            let Some(job) = snap.jobs.get_mut(&job_id).filter(|j| j.state == JobState::Unknown && j.current_attempt_id == att) else { continue };
            (job.state, job.assigned_host, job.allocated_cores) = (JobState::Running, Some(host), cores.unwrap_or(job.min_cores));
            (job.updated_ms, job.revision) = (ts, job.revision.saturating_add(1));
            if let Some(a) = att.as_ref().and_then(|a| snap.attempts.get_mut(a)) { (a.state, a.finished_ms) = (JobState::Running, None); }
            found.extend(self.adoption_of(snap, &job_id, ts));
            self.sync_active_job(guard.snapshot(), &job_id, false);
        }
        self.commit_store(guard.as_mut())?;
        for (req, job, placed) in &found {
            self.record_placed_claims(guard.snapshot(), &req.host, job, job.allocated_cores, *placed, ts);
            self.claim_tmp(&req.host, &job.job_id, crate::job_tmp::JobTmp::of(job, Some(&req.attempt_id)).as_ref());
        }
        drop(guard);
        let ids = found.iter().map(|(r, _, _)| r.job_id.clone()).collect();
        for (req, _, _) in found { self.spawn_attempt(req, true); }
        Ok(ids)
    }

    /// The jobs of a reconcile whose old run is over and that found no room (`ended`: each with that run's attempt): back in
    /// the queue, where the dispatch rounds take them up. UNKNOWN, no round would.
    fn requeue_ended(&self, ended: &BTreeMap<String, Option<String>>) -> Result<(), FabError> {
        let mut guard = self.lock_store()?;
        let (ts, mut back) = (now_ms(), Vec::new());
        for (job_id, att) in ended {
            let Some(job) = guard.snapshot_mut().jobs.get_mut(job_id).filter(|j| j.state == JobState::Unknown && j.current_attempt_id == *att) else { continue };
            Self::requeue_job_record(job, ts, self.config.default_job_timeout_secs, None);
            job.current_attempt_id = None;
            self.sync_active_job(guard.snapshot(), job_id, false);
            back.push(job_id);
        }
        if back.is_empty() { return Ok(()); }
        self.commit_store(guard.as_mut())?;
        for job_id in back { self.unplace_job_claims(job_id); }
        drop(guard);
        self.ring_dispatch();
        Ok(())
    }

    pub fn dispatch_queued(&self) -> Result<Value, FabError> {
        let placed = self.place_queued(None)?;
        if !self.is_draining() { self.start_booking_notices(); }
        Ok(placed)
    }

    /// Whether a submit not yet recorded is land work (`job_class_of` over the fields its record would keep).
    fn preview_land_work(&self, req: &SubmitRequest) -> (bool, bool) {
        let mut extra = BTreeMap::new();
        kept_submit_fields(req, &mut extra);
        (self.job_class_of(req.land_priority, &extra) != "bulk", self.takes_land_reserve(req.land_priority, &req.priority, &extra))
    }

    fn silence_sweep(&self, only: Option<&BTreeSet<String>>, now: u64) -> Result<(Vec<String>, BTreeSet<String>), FabError> {
        // Each running job, its attempt and that attempt's launch record (`launched_s`).
        // and what its start is measured by: when the attempt started, epoch ms, and the cores it holds.
        type Look = (String, String, Option<f64>, Option<(u64, u32)>);
        let (silence_s, busy_cpu_s, declared_max_s, snap_cap, running, busy_window_s): (u64, u64, u64, usize, Vec<Look>, u64) = {
            let guard = self.lock_store()?;
            let snap = guard.snapshot();
            let s = snap.settings.get("job.silence_s").and_then(Value::as_u64).unwrap_or(self.config.job_silence_s);
            let b = snap.settings.get("job.silence_busy_cpu_s").and_then(Value::as_u64).unwrap_or(self.config.job_silence_busy_cpu_s);
            let dm = snap.settings.get("job.silence_declared_max_s").and_then(Value::as_u64).unwrap_or(self.config.job_silence_declared_max_s);
            let cap = snap.settings.get("job.silent_snapshot_bytes").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).filter(|&n| n >= 1024).unwrap_or(self.config.job_silent_snapshot_bytes);
            let live = self.live_job_ids(snap);
            let jobs = live.iter(snap)
                .filter(|j| j.state == JobState::Running)
                .filter_map(|j| j.current_attempt_id.as_ref().map(|a| (j.job_id.clone(), a.clone(), Self::launched_s(snap, a), snap.attempts.get(a).map(|a| (a.started_ms, j.allocated_cores)))))
                .filter(|(_, a, ..)| only.is_none_or(|o| o.contains(a)))
                .collect();
            if let Ok(mut book) = self.start_use.lock() { book.keep_live(|job| snap.jobs.get(job).is_some_and(|j| !j.state.is_terminal())); }
            (s, b, dm, cap, jobs, self.grant_policy(snap).busy_window_s)
        };
        let mut launching = BTreeSet::new();
        let busy_usec = busy_cpu_s.saturating_mul(1_000_000);
        let mut victims: Vec<(String, String, String)> = Vec::new();
        let mut readings: Vec<(String, String, DiskObservation)> = Vec::new();
        let mut writes = Vec::new();
        let asked: Vec<&str> = running.iter().map(|(_, att, ..)| att.as_str()).collect();
        let sights = self.executor.observe_attempts(&asked);
        for ((job_id, att_id, launched_s, start), sight) in running.into_iter().zip(sights) {
            let obs = match sight {
                AttemptSight::Seen(obs) => obs,
                AttemptSight::Launching => { launching.insert(att_id); continue; }
                AttemptSight::Unread => continue,
            };
            self.mark_unmetered(&job_id, &obs.unmetered);
            if let Ok(mut claims) = self.memory_claims.lock() {
                if let (Some(b), Some(t)) = (obs.tmp_bytes, claims.tmp.get_mut(&job_id)) { t.used_bytes = b; }
                // A job placed since this look is claimed already; one that ended meanwhile has no claim to count it less for.
                if let Some(b) = obs.mem_bytes.filter(|_| claims.memory_needs.contains_key(&job_id)) { claims.note_memory_used(&job_id, b); }
            }
            if let Some(w) = obs.write_io { writes.push((job_id.clone(), att_id.clone(), *w)); }
            if let Some(d) = &obs.disk { readings.push((job_id.clone(), att_id.clone(), d.as_ref().clone())); }
            // Only the scope's whole-life counter is a window from launch; the process-tree fallback is not.
            let _ = self.sample_busy(&job_id, now as f64 / 1000.0, obs.cpu_usec, busy_window_s, launched_s.filter(|_| obs.cpu_scope));
            // What its start uses, for its kind (crate::start_use): the rate `ramp_of` reads, of a counter that holds its whole life.
            if let Some((age_ms, grant)) = start.and_then(|(at, grant)| Some((now.checked_sub(at)?, grant))).filter(|(age, _)| obs.cpu_scope && *age < busy_window_s.saturating_mul(1000)) {
                let rate = self.cpu_samples.lock().ok().and_then(|s| grant_release::latest_rate(s.get(&job_id)?));
                if let (Some(rate), Ok(mut book)) = (rate, self.start_use.lock()) { book.note(&job_id, &att_id, age_ms as f64 / 1000.0, now, obs.cpu_usec, rate, grant); }
            }
            if let Some(ask) = self.executor.door_ask(&att_id) { self.answer_door_ask(&job_id, &att_id, &ask); }
            // A wait holds the watch off as long as the longest quiet a job may declare. The first look after it starts a window anew.
            let held = obs.waiting_on.is_some();
            let limit = silence_limit_s(silence_s, declared_max_s, if held { Some(u64::MAX) } else { obs.expect_min });
            if limit == 0 { continue; }
            let cpu_usec = obs.cpu_usec.saturating_add(obs.box_cpu_usec.unwrap_or(0));
            let went_silent = if let Ok(mut q) = self.job_quiet.lock() {
                match q.get(&att_id).copied() {
                    Some((prev_log, prev_cpu, since, was_held)) if was_held == held && prev_log == obs.log_bytes && cpu_usec.abs_diff(prev_cpu) < busy_usec => {
                        now.saturating_sub(since) > limit.saturating_mul(1000)
                    }
                    _ => {
                        q.insert(att_id.clone(), (obs.log_bytes, cpu_usec, now, held));
                        false
                    }
                }
            } else { false };
            if went_silent {
                let why = match &obs.waiting_on {
                    Some(what) => format!("{}: no output and no CPU for {limit}s while it waited ({what}): a wait holds the watch off no longer than job.silence_declared_max_s", crate::SILENT_REASON_PREFIX),
                    None => silent_reason_text(silence_s, declared_max_s, obs.expect_min),
                };
                victims.push((job_id, att_id, why));
            }
        }
        self.record_disk_readings(&readings, &writes, now);
        let mut stopped = Vec::with_capacity(victims.len());
        for (job_id, att_id, reason) in victims {
            // Capture process snapshot BEFORE cancel signals the process group.
            if let Some(raw) = self.executor.capture_attempt_snapshot(&att_id, snap_cap, " before the silence watchdog's stop") {
                let snap_path = self.config.data_dir.join("artifacts").join(&job_id).join(crate::SNAPSHOT_ARTIFACT);
                if let Some(parent) = snap_path.parent() { let _ = fs::create_dir_all(parent); }
                let tmp = snap_path.with_extension("txt.tmp");
                if fs::write(&tmp, &raw).is_ok() && fs::rename(&tmp, &snap_path).is_ok() {
                    if let Ok(mut guard) = self.lock_store() {
                        if let Some(job) = guard.snapshot_mut().jobs.get_mut(&job_id).filter(|j| j.current_attempt_id.as_ref() == Some(&att_id)) {
                            if !job.artifacts.iter().any(|a| a == crate::SNAPSHOT_ARTIFACT) {
                                job.artifacts.push(crate::SNAPSHOT_ARTIFACT.to_owned());
                            }
                            job.extra.insert("silent_snapshot_path".to_owned(), json!(snap_path.to_string_lossy()));
                        }
                        let _ = guard.commit();
                    }
                }
            }
            if let Ok(mut q) = self.job_quiet.lock() { q.remove(&att_id); }
            if self.stop_job_if(&job_id, reason, |_, j| j.current_attempt_id.as_ref() == Some(&att_id)) {
                stopped.push(job_id);
            }
        }
        Ok((stopped, launching))
    }

    /// Store the hot-disk readings one silence sweep took, each on its job while that attempt still runs it: observations
    /// beside its claim (`record_disk_reading`).
    fn record_disk_readings(&self, readings: &[(String, String, DiskObservation)], writes: &[(String, String, crate::write_rate::AttemptSample)], now: u64) {
        if readings.is_empty() && writes.is_empty() { return; }
        let Ok(mut guard) = self.lock_store() else { return };
        let mut updated = false;
        let policy = self.write_policy(guard.snapshot());
        for (job_id, att, obs) in writes {
            updated |= policy.observe(guard.snapshot_mut(), job_id, att, obs, now);
        }
        let credit_leases = self.credits_leases(guard.snapshot());
        for (job_id, att, obs) in readings {
            let df_at = {
                let snap = guard.snapshot();
                snap.jobs.get(job_id).and_then(|j| snap.nodes.get(j.assigned_host.as_deref()?)).and_then(crate::probe::SlotNow::of).map(|s| s.at_ms)
            };
            if let Some(job) = guard.snapshot_mut().jobs.get_mut(job_id).filter(|j| j.state == JobState::Running && j.current_attempt_id.as_deref() == Some(att.as_str())) {
                updated |= Self::record_disk_reading(job, att, obs, df_at, now);
                updated |= self.record_slot_lease(job, att, obs, credit_leases);
            }
        }
        if updated { let _ = guard.commit(); }
    }

    /// The silence watchdog's turn (`run_watchdog_loop`): a full sweep when one is due
    /// (`silence_watchdog_due`), and between sweeps a look at only the attempts the last look found still launching. A
    /// sweep that lands between `register_launch` and the executor's spawn so never costs those attempts a whole sweep
    /// interval: each gets its first look the round after it starts. Returns the jobs it stopped.
    pub fn silence_watchdog_round(&self, now_cur: u64) -> Vec<String> {
        let Some((last_sweep_ms, owed)) = self.silence_clock.lock().ok().map(|c| (c.last_sweep_ms, c.owed.clone())) else { return Vec::new() };
        let full = self.silence_watchdog_due(now_cur, last_sweep_ms);
        if !full && owed.is_empty() { return Vec::new(); }
        let Ok((stopped, launching)) = self.silence_sweep((!full).then_some(&owed), now_cur) else { return Vec::new() };
        if let Ok(mut clock) = self.silence_clock.lock() {
            if full { clock.last_sweep_ms = now_cur; }
            clock.owed = launching;
        }
        stopped
    }

    fn silence_watchdog_due(&self, now_cur: u64, last_ms: u64) -> bool {
        let Ok(guard) = self.lock_store() else { return false };
        let snap = guard.snapshot();
        let silence_s = snap.settings.get("job.silence_s").and_then(Value::as_u64).unwrap_or(self.config.job_silence_s);
        let live = self.live_job_ids(snap);
        if !live.iter(snap).any(|j| j.state == JobState::Running && j.current_attempt_id.is_some()) {
            return false;
        }
        // Off (`job.silence_s` 0) the sweep still reads every attempt's CPU for the busy meter, at the longest interval.
        let every_ms = if silence_s == 0 { 15_000 } else { silence_s.saturating_mul(500).clamp(250, 15_000) };
        now_cur.saturating_sub(last_ms) >= every_ms
    }

    pub fn run_dispatch_loop(engine: std::sync::Weak<Self>) {
        let Some((wake, poll)) = engine.upgrade().map(|e| {
            let poll_ms = if e.config.placement_health.enabled && e.config.placement_health.interval_s > 0 {
                e.config.dispatch_poll_ms.min(e.config.placement_health.interval_s.saturating_mul(1000))
            } else { e.config.dispatch_poll_ms };
            (Arc::clone(&e.dispatch_wake), Duration::from_millis(poll_ms.max(10)))
        }) else { return };
        while wake.wait(poll) {
            let Some(engine) = engine.upgrade() else { return };
            let now_cur = now_ms();
            let now_s = now_cur as f64 / 1000.0;
            // The pass shares the store lock by itself (`round_share`); each step after it leaves the callers a gap too.
            let _ = engine.dispatch_queued();
            engine.step_then_rest(|| engine.reap_client_lost());
            engine.step_then_rest(|| engine.run_grant_release_round(now_s, now_s));
            engine.step_then_rest(|| engine.maybe_run_placement_health(now_cur));
            engine.project_maint_markers(now_cur);
        }
    }

    /// Write each held node's maintenance marker under `node.maint_marker_dir` (crate::node_drain::project_markers),
    /// when the holds in force changed or `node.maint_marker_check_s` passed since the last projection; empty projects
    /// nothing.
    pub fn project_maint_markers(&self, now: u64) {
        let Ok(guard) = self.lock_store() else { return };
        let snap = guard.snapshot();
        let dir = self.live_setting(snap, "node.maint_marker_dir").and_then(Value::as_str).unwrap_or("").to_owned();
        if dir.is_empty() { return; }
        let check_ms = crate::node_drain::setting(snap, &self.config, "node.maint_marker_check_s").as_u64().unwrap_or(30).saturating_mul(1000);
        let want = crate::node_drain::marker_lines(snap, now);
        drop(guard);
        let Ok(mut last) = self.maint_markers.lock() else { return };
        if last.as_ref().is_some_and(|(d, w, at)| *d == dir && *w == want && now.saturating_sub(*at) < check_ms) { return; }
        match crate::node_drain::project_markers(&crate::node_drain::expand_home(&dir), &want) {
            Ok(_) => *last = Some((dir, want, now)),
            Err(e) => eprintln!("fabd: maintenance markers under {dir}: {e}"),
        }
    }

    /// Run silence watchdog sweeps until `stop_dispatch`, off `fabd-dispatch` so a slow or dead host's
    /// `observe_attempt` SSH probe (`probe_timeout_ms`) can never stall `dispatch_queued`.
    pub(crate) fn run_watchdog_loop(engine: std::sync::Weak<Self>) {
        /// Between two trims of the heap's freed pages (the front's own stride, `fleetd.malloc_trim_s`).
        const HEAP_TRIM_EVERY: Duration = Duration::from_secs(60);
        let Some((wake, poll)) = engine.upgrade().map(|e| {
            (Arc::clone(&e.watchdog_wake), Duration::from_millis(e.config.dispatch_poll_ms.max(10)))
        }) else { return };
        let mut trimmed = std::time::Instant::now();
        while wake.wait(poll) {
            let Some(engine) = engine.upgrade() else { return };
            let _ = engine.silence_watchdog_round(now_ms());
            engine.stop_overtaken(now_ms());
            // Replies of tens of MB leave holes in the few arenas the daemon has (bin/fabd.rs): give them back, as the front does.
            if trimmed.elapsed() >= HEAP_TRIM_EVERY {
                fleetd_infra::alloc::trim_if_fragmented(fleetd_infra::alloc::TRIM_FREE_THRESHOLD);
                trimmed = std::time::Instant::now();
            }
        }
    }

    /// Wake the dispatch round now (a node came up or freed, a job ended or was cancelled).
    pub fn ring_dispatch(&self) {
        self.dispatch_wake.ring();
        self.watchdog_wake.ring();
    }

    /// Stop the dispatch and watchdog rounds and take no new attempt, without waiting for the attempts running: a drain
    /// lets launched jobs run on (`FabService::begin_drain`).
    pub fn stop_dispatch(&self) {
        self.dispatch_wake.stop();
        self.watchdog_wake.stop();
        self.attempt_pool.shutdown(false);
    }

    /// Stop the attempt pool and join every attempt worker (`Pool::shutdown`'s waiting arm): each worker holds its own
    /// store `Arc` until its attempt ends, so once this returns no attempt writes to the store. `FabService::drop` calls
    /// it before the store is dropped, so a later open of the same root never races a still-running writer for fabd.lock.
    pub(crate) fn join_attempts(&self) {
        self.attempt_pool.shutdown(true);
    }

    fn outranks_research(job: &JobRecord) -> bool {
        job.land_priority || Self::job_gate_class(&job.extra) == "land-authority"
            || crate::priority_rank(&job.priority) < crate::priority_rank(crate::RESEARCH_PRIORITY)
    }

    fn pass_over_policy(&self, snap: &StoreSnapshot) -> crate::pass_overs::Policy {
        crate::pass_overs::Policy::read(|k| self.live_setting(snap, k).and_then(Value::as_u64))
    }

    /// Record this pass's refusals of `job` (host, rule key, cores short) in the pass-over table, and what it waited on so far on
    /// its own record each time one of them passed another placement.pass_over_note_s: whether the record changed.
    fn note_pass_overs(&self, snap: &mut StoreSnapshot, job: &JobRecord, refusals: &[(Option<String>, String, u32)], now: u64) -> bool {
        let (policy, note_ms) = (self.pass_over_policy(snap), self.pass_over_note_s(snap).saturating_mul(1000));
        let mut due = false;
        if let Ok(mut table) = self.pass_overs.lock() {
            let beside = self.room_beside(snap, job, refusals, now).then(|| (None, crate::pass_overs::BESIDE_ROOM.to_owned(), 0));
            for (host, rule, short) in refusals.iter().chain(&beside) {
                let (was, is) = table.note(policy, now, &job.job_id, &job.project, rule, host.as_deref(), *short);
                due |= note_ms == 0 || is / note_ms > was / note_ms;
            }
        }
        let Some(waits) = due.then(|| self.waited_on(snap, job, now)).flatten() else { return false };
        snap.jobs.get_mut(&job.job_id).is_some_and(|row| { row.extra.insert(crate::pass_overs::WAITED_ON_KEY.to_owned(), waits); true })
    }

    /// Whether a node `job` may use reads the cores for its least, one to spare, and its memory free, whatever rule held it.
    fn room_beside(&self, snap: &StoreSnapshot, job: &JobRecord, refusals: &[(Option<String>, String, u32)], now: u64) -> bool {
        let need = job.extra.get("memory_need_bytes").and_then(Value::as_u64).unwrap_or(0).saturating_add(4 * crate::BYTES_PER_GIB);
        let pin = job.pin_host.as_deref().filter(|_| self.pin_hard(snap, job.strict, &job.extra));
        snap.nodes.values().filter(|n| n.status == NodeStatus::Online && pin.is_none_or(|p| p == n.host) && !job.exclude_hosts.contains(&n.host))
            .filter(|n| Self::reading_age(&self.config, n, now).is_ok() && n.memory_available_bytes >= need)
            .filter(|n| n.measured_idle_pct.is_some_and(|idle| idle / 100.0 * f64::from(n.total_cores) - f64::from(Self::node_reserve_threads(n)) >= f64::from(job.min_cores.max(1) + 1)))
            .any(|n| !refusals.iter().any(|(h, rule, _)| h.as_deref() == Some(n.host.as_str()) && crate::pass_overs::NO_NODE_RULES.contains(&rule.as_str())))
    }

    /// placement.pass_over_note_s, live.
    fn pass_over_note_s(&self, snap: &StoreSnapshot) -> u64 {
        self.live_setting(snap, crate::pass_overs::NOTE_S).and_then(Value::as_u64).unwrap_or(crate::pass_overs::DEFAULT_NOTE_S)
    }

    /// The jobs a placement pass refused on `host` since `since_ms` for cores or memory a booking holds
    /// (`pass_overs::BOOKING_CURABLE_RULES`): the fab work a booking there stands in front of.
    pub(crate) fn refused_for_booking(&self, host: &str, since_ms: u64) -> BTreeSet<String> {
        self.pass_overs.lock().map(|t| t.refused_on(host, since_ms, crate::pass_overs::BOOKING_CURABLE_RULES)).unwrap_or_default()
    }

    /// What a job waited on until now, when it waited `placement.pass_over_note_s` or longer: kept on its record.
    fn waited_on(&self, snap: &StoreSnapshot, job: &JobRecord, now: u64) -> Option<Value> {
        if now.saturating_sub(job.created_ms) < self.pass_over_note_s(snap).saturating_mul(1000) { return None; }
        self.pass_overs.lock().ok()?.waited_on(&job.job_id)
    }

    /// The pass-over rows whose last pass is at or after `since_ms` that `readable` passes, with each rule's minutes.
    pub fn read_pass_overs(&self, since_ms: u64, readable: impl Fn(&crate::pass_overs::PassOver) -> bool) -> Value {
        self.pass_overs.lock().map_or_else(|_| json!({ "rows": [], "by_rule": {} }), |t| t.read(since_ms, readable))
    }

    fn research_hold_reason() -> String {
        format!("{}a higher class was left behind this pass (dispatch.research_priority {})", grant_release::PASSED_OVER, crate::RESEARCH_PRIORITY)
    }

    fn research_cap_snapshot<'a>(&self, snap: &'a StoreSnapshot) -> impl Fn(&JobRecord) -> bool + 'a {
        let caps = self.config.dispatch_caps;
        let (mut projects, mut callers) = (HashMap::<&str, usize>::new(), HashMap::<&str, usize>::new());
        let live = self.live_job_ids(snap);
        for job in live.iter(snap).filter(|j| Self::counts_toward_dispatch_caps(j)) {
            *projects.entry(job.project.as_str()).or_default() += 1;
            *callers.entry(job.submitted_by.as_str()).or_default() += 1;
        }
        move |job| {
            let own = Self::counts_toward_dispatch_caps(job) as usize;
            projects.get(job.project.as_str()).copied().unwrap_or(0).saturating_sub(own) >= caps.max_inflight_per_project
                || callers.get(job.submitted_by.as_str()).copied().unwrap_or(0).saturating_sub(own) >= caps.max_inflight_per_caller
        }
    }

    fn research_held_at_submit(&self, snap: &StoreSnapshot, job_id: &str, land: bool, priority: &str) -> Option<String> {
        if land || crate::priority_rank(priority) != crate::priority_rank(crate::RESEARCH_PRIORITY) { return None; }
        let capped = self.research_cap_snapshot(snap);
        let live = self.live_job_ids(snap);
        live.iter(snap).any(|j| j.job_id != job_id
            && j.state == JobState::Accepted && j.assigned_host.is_none()
            && j.attempt_count < self.config.max_job_attempts && j.displaced_by.is_none()
            && !requirements::has_pair_marker(&j.extra) && Self::outranks_research(j) && capped(j))
            .then(Self::research_hold_reason)
    }

    /// Pre-push gates (including scripts/land without serves.land.head), not nightly release builds.
    pub(crate) fn is_push_proof_gate(&self, job: &JobRecord) -> bool {
        let Some(key) = class_key(&job.extra) else { return false; };
        let prefix = self.config.push_proof_key_prefix.as_str();
        !prefix.is_empty() && key.starts_with(prefix) && !key.starts_with(KEEPER_KEY_PREFIX)
            && job.extra.get("gate").and_then(|g| g.get("class")).and_then(Value::as_str) != Some("land-authority")
            && (!key[prefix.len()..].starts_with("release-")
                || job.extra.get("serves").and_then(|s| s.get("land")).and_then(|l| l.get("head")).is_some_and(|v| !v.is_null()))
    }

    /// Whether a submitter's key names land work: the push-proof prefix or the keeper's.
    pub(crate) fn key_names_land(&self, key: &str) -> bool {
        let prefix = self.config.push_proof_key_prefix.as_str();
        key.starts_with(KEEPER_KEY_PREFIX) || key.starts_with(LANDING_KEY_PREFIX) || (!prefix.is_empty() && key.starts_with(prefix))
    }

    fn dispatch_class_rank(&self, job: &JobRecord) -> usize {
        if job.land_priority { return 0; }
        let op_key = class_key(&job.extra);
        let gate_class = job.extra.get("gate").and_then(|g| g.get("class")).and_then(Value::as_str).unwrap_or("");
        for (idx, cls) in self.config.dispatch_class_first.iter().enumerate() {
            let matched = match cls.as_str() {
                "gate-authority" => gate_class == "land-authority",
                "keeper" => op_key.is_some_and(|k| k.starts_with(KEEPER_KEY_PREFIX)),
                "push-proof" => self.is_push_proof_gate(job),
                // The build every landed change waits for: as bulk it stood behind each younger gate of its priority.
                "release-build" => follow_build(job.extra.get("kind").and_then(Value::as_str), &job.extra, &job.artifacts, &job.command),
                _ => false,
            };
            if matched { return idx + 1; }
        }
        self.config.dispatch_class_first.len() + 1
    }

    /// What leads dispatch order whatever the job's class: a reserve-class ask first, then the priority.
    fn dispatch_urgency(&self, land: bool, priority: &str) -> (bool, usize) {
        (!is_reserve_job(land, priority, &self.config.reserve_priorities), crate::priority_rank(priority))
    }

    /// Where a queued job stands in a dispatch pass, first lowest: the order place_queued places in and finish_hold
    /// promises cores in.
    fn dispatch_order(&self, j: &JobRecord, now_s: f64) -> DispatchOrder {
        let (bulk, priority) = self.dispatch_urgency(j.land_priority || Self::job_gate_class(&j.extra) == "land-authority", &j.priority);
        (bulk, self.dispatch_class_rank(j), priority, self.blocked_wait_key(j, now_s), j.line_since_ms(), j.job_id.clone())
    }

    fn blocked_wait_key(&self, job: &JobRecord, now_s: f64) -> u64 {
        if !self.config.dispatch_blocked_wait_rank { return u64::MAX; }
        let Some(raw) = job.extra.get("serves").and_then(|s| s.get("blocks")).and_then(Value::as_str) else { return u64::MAX; };
        let Some((n_s, t_s)) = raw.split_once('@') else { return u64::MAX; };
        let (Ok(n), Ok(t)) = (n_s.parse::<f64>(), t_s.parse::<f64>()) else { return u64::MAX; };
        let w = (n * (now_s - t).max(0.0)).max(0.0);
        u64::MAX.saturating_sub((w * 1000.0) as u64)
    }

    /// Write what a pass decided. Refused, the store puts the jobs it `placed` back in the queue, and they hold no node's
    /// cores or memory.
    fn commit_placed(&self, store: &mut dyn FabStore, placed: &[ExecutionRequest]) -> Result<(), FabError> {
        self.commit_store(store).inspect_err(|_| placed.iter().for_each(|req| self.unplace_job_claims(&req.job_id)))
    }

    /// Whether a pass may start `j` at all. Restored and retried rows must not take the solo path around the submit guard.
    fn may_be_placed(&self, j: &JobRecord) -> bool {
        j.attempt_count < self.config.max_job_attempts && j.displaced_by.is_none() && !requirements::has_pair_marker(&j.extra)
            && (j.assigned_host.is_none() || !j.extra.contains_key(PLACE_ASK_KEY))
    }

    /// `ended`: a reconcile, and the UNKNOWN jobs whose old run is known to have ended, each with that run's attempt: one on
    /// another attempt by now was not asked about. None: a dispatch round.
    fn place_queued(&self, ended: Option<&BTreeMap<String, Option<String>>>) -> Result<Value, FabError> {
        let reconcile = ended.is_some();
        if self.config.effective_scheduler_role() == SchedulerRole::Worker {
            return Err(FabError::new(ErrorCode::Unavailable, "scheduler role is worker; reconcile disabled on this host"));
        }
        let _placing = self.placing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut replaced, mut to_spawn, mut refused, mut pass_over_updated, mut source_less_receipts) = (Vec::new(), Vec::new(), false, false, None);
        let last_hold = {
            let mut guard = self.lock_store()?;
            let mut holds = self.begin_holds(guard.snapshot());
            // Only this placement pass can establish a core-short wait. A still-queued job may now be
            // passed over by a cap or a shadow withdrawal instead of being eligible for those cores.
            let mut previous = self.claim_waits.lock().map(|mut waits| std::mem::take(&mut *waits)).unwrap_or_default();
            if let Ok(mut credit) = self.wait_credit.lock() {
                *credit = previous.iter().flat_map(|(id, w)| w.reclaim_asks.iter().map(move |(h, c)| ((id.clone(), h.clone()), *c))).collect();
            }
            let now_cur = now_ms();
            let now_s = now_cur as f64 / 1000.0;
            let mut bookings_changed = Self::advance_bookings(guard.snapshot_mut(), &self.active_jobs, now_cur, &self.config);
            bookings_changed |= self.lapse_place_asks(guard.snapshot_mut(), now_cur);
            let waits_for_a_node = |j: &JobRecord| {
                let queued = match ended {
                    Some(ended) => j.state == JobState::Accepted || j.state == JobState::Unknown && ended.get(&j.job_id) == Some(&j.current_attempt_id),
                    None => j.state == JobState::Accepted && j.assigned_host.is_none(),
                };
                queued && self.may_be_placed(j)
            };
            let mut candidates: Vec<(DispatchOrder, bool)> = {
                let snap = guard.snapshot();
                let capped = self.research_cap_snapshot(snap);
                let live = self.live_job_ids(snap);
                if let Ok(mut kept) = self.families.lock() {
                    if !kept.is_empty() { let ids: BTreeSet<&str> = live.iter(snap).map(|j| j.job_id.as_str()).collect(); kept.retain(|id, _| ids.contains(id.as_str())); }
                }
                live.iter(snap)
                    .filter(|j| waits_for_a_node(j))
                    .map(|j| (self.dispatch_order(j, now_s), Self::outranks_research(j) && capped(j)))
                    .collect()
            };
            if !reconcile && !self.is_draining() && !self.is_dispatch_paused() {
                self.escalate_unplaced(candidates.iter().filter_map(|c| guard.snapshot().jobs.get(&c.0.5)), now_cur);
            }
            candidates.sort();

            let mut higher_left_behind = false;
            for ((.., job_id), initially_capped) in candidates {
                if holds.spent() {
                    // What this hold decided is stored and starts now; the waits of the jobs not judged yet stand as the last
                    // pass left them, so a call that places or resizes between holds sees no waiter gone.
                    if bookings_changed || refused || !to_spawn.is_empty() {
                        self.commit_placed(guard.as_mut(), &to_spawn)?;
                        (bookings_changed, refused, pass_over_updated) = (false, false, false);
                    }
                    let unjudged: Vec<String> = previous.keys().cloned().collect();
                    if let Ok(mut waits) = self.claim_waits.lock() { waits.append(&mut previous); }
                    drop(guard);
                    let held = holds.let_go();
                    to_spawn.drain(..).for_each(|req| self.spawn_attempt_thread(req));
                    self.rest(held);
                    guard = self.lock_store()?;
                    holds.taken();
                    if let Ok(mut waits) = self.claim_waits.lock() { previous.extend(unjudged.into_iter().filter_map(|id| waits.remove_entry(&id))); }
                }
                // The drain fence and a rollback's pause: read under the store lock at each job, so a pause that returned
                // (it waits for this lock) is seen by every placement after it.
                if self.is_draining() || self.is_dispatch_paused() { break; }
                let mut waited_before = previous.remove(&job_id);
                // Cancelled, taken or changed since the pass began, while it was off the lock.
                let Some(job) = guard.snapshot().jobs.get(&job_id).filter(|j| waits_for_a_node(j)).cloned() else { continue };
                let higher = Self::outranks_research(&job);
                higher_left_behind |= initially_capped;
                if !higher && crate::priority_rank(&job.priority) == crate::priority_rank(crate::RESEARCH_PRIORITY) && higher_left_behind {
                    let reason = Self::research_hold_reason();
                    pass_over_updated |= self.note_pass_overs(guard.snapshot_mut(), &job, &[(None, crate::pass_overs::rule_key(&reason, false, false, false, false), 0)], now_cur);
                    if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                        if grant_release::should_write_pass_over(row.extra.get("last_reason").and_then(Value::as_str), &reason) {
                            row.extra.insert("last_reason".to_owned(), json!(reason)); row.updated_ms = now_ms(); pass_over_updated = true;
                        }
                    }
                    continue;
                }
                if Self::job_gate_class(&job.extra) == "land-authority"
                    && !self.gate_occupants(guard.snapshot(), Self::job_executor_id(&job.extra), "shadow", None).is_empty()
                {
                    higher_left_behind |= higher;
                    pass_over_updated |= self.note_pass_overs(guard.snapshot_mut(), &job, &[(None, "shadow_withdrawal".to_owned(), 0)], now_cur);
                    if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                        row.extra.insert("last_reason".to_owned(), json!("waiting for exact shadow withdrawal"));
                        pass_over_updated = true;
                    }
                    continue;
                }
                if let Some(reason) = self.check_pass_over(guard.snapshot(), &job.project, &job.submitted_by, Some(&job_id)) {
                    pass_over_updated |= self.note_pass_overs(guard.snapshot_mut(), &job, &[(None, crate::pass_overs::rule_key(&reason, false, false, false, false), 0)], now_cur);
                    if grant_release::should_write_pass_over(job.extra.get("last_reason").and_then(Value::as_str), &reason) {
                        if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                            row.extra.insert("last_reason".to_owned(), json!(reason)); row.updated_ms = now_ms(); pass_over_updated = true;
                        }
                    }
                    continue;
                }
                let kind = self.kind_needs(guard.snapshot(), &job);
                let mem_ask = job.extra.get("memory_ask_bytes").and_then(Value::as_u64).unwrap_or(0);
                let mem_need = job.extra.get("memory_need_bytes").or_else(|| job.extra.get("memory_ask_bytes")).and_then(Value::as_u64).unwrap_or(0);
                let scratch_ask = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes);
                // The any-node need as submitted: job.scratch_bytes is the claim, netted on the node a placement chose.
                let scratch_cold = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes).max(job.scratch_bytes);
                let scratch_by_host = self.scratch_by_host(guard.snapshot(), &job_id, &Self::slot_key(&job), &CargoTarget::for_job(&job), scratch_ask, Self::cold_build(&job));
                let requires = requirements::recorded(&job.extra);
                let least_not_lent_on = self.least_not_lent_on(guard.snapshot(), &job);
                let queued_base = job.entered_ms();
                let job_kind = Self::kind_key(&job);
                let learned = self.learned_width(guard.snapshot(), &Self::kind_key(&job), job.max_cores, now_cur);
                let needs = PlacementNeeds {
                    pin: PinSide::Neither,
                    job_kind: job.extra.get("kind").and_then(Value::as_str),
                    rust: Self::builds_rust(&job),
                    learned: learned.as_ref().map(|(w, why)| (*w, why.as_str())),
                    write_bps: Some(self.write_policy(guard.snapshot()).demand(guard.snapshot(), &job_kind, now_cur)),
                    light_io_bar: self.write_policy(guard.snapshot()).light_io_bar(guard.snapshot(), &job_kind, now_cur),
                    scratch_ask, scratch_need: scratch_cold, scratch_family: job.extra.get("scratch_family_prior").and_then(Value::as_str),
                    scratch_unseen: job.extra.get(SCRATCH_UNSEEN_KEY).and_then(Value::as_bool).unwrap_or(false),
                    mem_ask, mem_need, mem_family: job.extra.get("memory_family_prior").and_then(Value::as_str),
                    exclude_key: &job_id, tmp_ask: tmp_ask_from_extra(&job.extra, scratch_ask), requires: &requires,
                    avoid: &avoided_hosts(&job.extra),
                    pin_waited_ms: now_cur.saturating_sub(queued_base),
                    min_core_speed_milli: Self::own_floor_milli(&job.extra),
                    floor_hard: Self::floor_hard_of(&job.extra, job.strict),
                    waited_s: now_cur.saturating_sub(queued_base) / 1000,
                    calm_waited_s: now_cur.saturating_sub(calm_since(&job)) / 1000,
                    land_work: self.job_class(&job) != "bulk",
                    owns_land: self.job_takes_land_reserve(&job),
                    kind,
                    finish: Some(FinishOf { project: &job.project, repo: &job.repo, kind: Some(&job_kind.kind), family: job_kind.family.as_deref(), tests: job_kind.tests.as_deref(), follow: follow_build(job.extra.get("kind").and_then(Value::as_str), &job.extra, &job.artifacts, &job.command),
                        wall_s: Some(self.wall_left_s(&job, now_cur)), bound: job.extra.contains_key(WALL_KEY), retry: job.attempt_count > 0 || job.extra.contains_key(WALL_BY_KEY) }),
                    quiet: crate::gate_calm::asks_quiet(&job.extra),
                    scratch_by_host: Some(&scratch_by_host),
                    elastic: self.shrinkable(&self.grant_policy(guard.snapshot()), job.land_priority, job.min_cores, job.max_cores, job.strict, &job.extra),
                    restartable: !job.extra.contains_key(PLACE_ASK_KEY) && self.restartable(guard.snapshot(), &job),
                    least_not_lent_on: &least_not_lent_on,
                    executor: job.extra.get("executor").and_then(Value::as_str),
                    drain_canary: crate::node_drain::canary_of(&job),
                    cores_unasked: job.extra.get(CORES_UNASKED_KEY).and_then(Value::as_bool) == Some(true) && !job.extra.contains_key(ASKED_CORES_KEY),
                    booking: job.extra.get(BOOKING_KEY).and_then(Value::as_str),
                };
                let eff_land = Self::effective_land_priority(&job);
                let hard_pin = self.pin_hard(guard.snapshot(), job.strict, &job.extra);
                let Placement { decision, note: placement_note, calm, borrow, spill, hot_spare, tmp } = self.plan_placement_with_needs_note(
                    guard.as_ref(), &job.submitted_by, job.min_cores, job.max_cores, job.pin_host.as_deref(), hard_pin, &job.exclude_hosts, eff_land, &job.priority, needs,
                );
                let placement_note = Self::note_with_kind(placement_note, &decision, needs.kind, &job.extra);
                // Wave 2 E (case 12): a job whose declared wall has passed, or whose retry no node could finish in what is left
                // of it, gets no attempt: it ends FAILED with NO_VERDICT at once, before its caller's own deadline cancels a run.
                let spent = (job.extra.contains_key(WALL_BY_KEY) && self.wall_left_s(&job, now_cur) == 0)
                    .then(|| format!("{NO_VERDICT}: its declared wall ({} s of run time) is used up", job.extra.get(WALL_KEY).and_then(Value::as_u64).unwrap_or(0) / 1000));
                let no_verdict = spent.or_else(|| match &decision {
                    PlacementDecision::Blocked(b) if b.reason.starts_with(NO_VERDICT) => Some(b.reason.clone()),
                    _ => None,
                });
                if let Some(reason) = no_verdict {
                    if let Ok(mut waits) = self.claim_waits.lock() { waits.remove(&job_id); }
                    let ts = now_ms();
                    if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                        row.state = JobState::Failed; row.extra.insert("reason".to_owned(), json!(reason));
                        row.extra.remove("last_reason");
                        row.set_failure_class(Some(FailureClass::Infra));
                        row.updated_ms = ts; row.finished_ms = Some(ts); row.revision = row.revision.saturating_add(1);
                    }
                    self.sync_active_job(guard.snapshot(), &job_id, false);
                    eprintln!("fabd: {job_id}: {reason}");
                    refused = true;
                    continue;
                }
                match decision {
                    PlacementDecision::Blocked(mut blocker) => {
                        let passed_over = if blocker.pass_overs.is_empty() { vec![blocker.pass_over()] } else { std::mem::take(&mut blocker.pass_overs) };
                        pass_over_updated |= self.note_pass_overs(guard.snapshot_mut(), &job, &passed_over, now_cur);
                        // What this pass asked at the least, as `claims_short` counts it (the kind's start width inside its wait).
                        let least = Self::start_width(guard.snapshot(), &needs.kind, (job.min_cores, job.max_cores), job.pin_host.as_deref().filter(|_| hard_pin), &job.exclude_hosts).map_or(job.min_cores, |s| s.least(needs.waited_s));
                        let whole = !needs.elastic || eff_land || needs.kind.held();
                        let CoreHoldNow { held, record: core_hold, note: hold_note } = self.core_hold(guard.as_ref(), &job, &blocker.claims_short, &passed_over, least, !whole, now_cur);
                        if let Some(note) = hold_note { blocker.reason.push_str(CORE_HOLD_NOTE); blocker.reason.push_str(&note); }
                        if let Ok(mut waits) = self.claim_waits.lock() {
                            if blocker.claims_short.is_empty() && held.is_none() { waits.remove(&job_id); } else {
                                // A later start may take room a reclaim made: a fresh whole-grant debt carries no past return,
                                // only a continuing measured wait does.
                                let mut reclaim_asks = waited_before.take().map(|w| w.reclaim_asks).unwrap_or_default();
                                reclaim_asks.retain(|h, _| !blocker.grant_debt.contains(h) && blocker.claims_short.iter().any(|s| s.host == *h));
                                waits.insert(job_id.clone(), ClaimWait {
                                    reclaim_asks, asked: BTreeMap::new(),
                                    rank: crate::priority_rank(&job.priority), priority: job.priority.clone(), line_since_ms: job.line_since_ms(),
                                    shorts: std::mem::take(&mut blocker.claims_short),
                                    land: job.land_priority || self.job_class(&job) != "bulk", land_reserve: self.job_takes_land_reserve(&job),
                                    least, hold: held,
                                    long: self.waits_long(&crate::reserves::Policy::read(&guard.snapshot().settings, &self.config.extra), &job, now_cur),
                                    land_first: self.land_first_job(&job),
                                    project: job.project.clone(),
                                });
                            }
                        }
                        if let Some(host) = job.pin_host.as_deref().filter(|_| hard_pin && job.queued_ms != 0) {
                            let snap = guard.snapshot();
                            let waited = now_cur.saturating_sub(job.queued_ms);
                            if let Some(drain) = self.pin_drain(snap).filter(|d| waited >= d.patience_ms) {
                                if drain.ended(waited) || snap.nodes.get(host).is_some_and(|n| self.pin_can_drain(guard.as_ref(), n, &job, now_cur)) {
                                    blocker.reason.push_str(PIN_NOTE);
                                    blocker.reason.push_str(&drain.words(host, waited, job.min_cores.max(1)));
                                }
                            }
                        }
                        if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                            row.extra.insert("last_reason".to_owned(), json!(blocker.reason));
                            blocker.keep_on(&mut row.extra);
                            if let Some(hold) = core_hold { row.extra.insert(CORE_HOLD_KEY.to_owned(), json!(hold)); }
                            if let Some(hold) = blocker.finish_hold { row.extra.insert(FINISH_HOLD_KEY.to_owned(), json!(hold)); }
                            pass_over_updated = true;
                        }
                    }
                    PlacementDecision::Selected { host, cores } => {
                        if let Ok(mut waits) = self.claim_waits.lock() { waits.remove(&job_id); }
                        if job.extra.contains_key(PLACE_ASK_KEY) {
                            if let Some(j) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                                (j.assigned_host, j.allocated_cores) = (Some(host.clone()), cores);
                                (j.updated_ms, j.revision) = (now_ms(), j.revision.saturating_add(1));
                                j.extra.insert("last_reason".to_owned(), json!(format!("{cores} cores on {host} are kept for its sender's next ask")));
                                j.extra.remove(CORE_HOLD_KEY);
                            }
                            self.sync_active_job(guard.snapshot(), &job_id, false);
                            pass_over_updated = true;
                            continue;
                        }
                        let legacy_source_less = job.workdir.is_none() && !job.extra.contains_key("tip") && !job.extra.contains_key("source_bare_dir")
                            && source_less_receipts.get_or_insert_with(|| {
                                guard.snapshot().receipts.values().filter_map(|receipt| {
                                    if receipt.op != "job.submit" || receipt.response.get("tip") != Some(&Value::Null) { return None; }
                                    Some((receipt.response.get("job")?.as_str()?.to_owned(), receipt.principal.clone()))
                                }).collect::<BTreeSet<_>>()
                            }).contains(&(job_id.clone(), job.submitted_by.clone()));
                        let ts = now_ms();
                        let checkout = match self.checkout_provenance(&job, legacy_source_less) {
                            Ok(checkout) => checkout,
                            Err(err) => {
                                let row = guard.snapshot_mut().jobs.get_mut(&job_id).unwrap();
                                row.state = JobState::Failed; row.extra.insert("reason".to_owned(), json!(err.message));
                                row.set_failure_class(Some(FailureClass::Infra));
                                row.updated_ms = ts; row.finished_ms = Some(ts); row.revision = row.revision.saturating_add(1);
                                self.sync_active_job(guard.snapshot(), &job_id, false);
                                refused = true; continue;
                            }
                        };
                        let att_id = Self::new_id("att")?;
                        // A refund gave back a try, never a number: this attempt's is past every one the job issued.
                        let next_num = guard.snapshot_mut().jobs.get_mut(&job_id).map_or(1, JobRecord::issue_attempt_num);
                        let mut att_extra = self.attempt_extra(guard.snapshot(), &job, &host, &att_id, cores, calm.as_ref());
                        let links = self.link_bounds(guard.snapshot(), &job, &host, cores);
                        if let Some(n) = links.jobs { att_extra.insert(LINK_JOBS_KEY.to_owned(), json!(n)); }
                        guard.snapshot_mut().attempts.insert(att_id.clone(), AttemptRecord {
                            attempt_id: att_id.clone(), job_id: job_id.clone(), attempt_num: next_num, host: host.clone(),
                            cores, state: JobState::Dispatched, exit_code: None,
                            reason: Some(if reconcile { "reconcile_replacement" } else { "dispatch" }.to_owned()),
                            log_path: None, started_ms: ts, finished_ms: None,
                            extra: att_extra,
                        });
                        let gate_min = self.gate_minimum(guard.snapshot());
                        let waited_on = self.waited_on(guard.snapshot(), &job, ts);
                        let placed_props = self.build_memory_props(&job.extra, guard.snapshot().nodes.get(&host), Some(&tmp));
                        let spill_target = spill.map(|_| self.spill_target(guard.snapshot(), &job, &host, hot_spare, scratch_by_host.get(&host)));
                        if let Some(j) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                            if let Some(why) = waited_on { j.extra.insert(crate::pass_overs::WAITED_ON_KEY.to_owned(), why); }
                            j.extra.insert("memory_props".to_owned(), json!(placed_props));
                            Self::record_grant(j, cores, gate_min);
                            if reconcile { Self::requeue_job_record(j, ts, self.config.default_job_timeout_secs, None); }
                            else {
                                j.extra.insert(crate::store::STARTED_WAITED_KEY.to_owned(), json!(j.waited_ms(ts)));
                                j.revision = j.revision.saturating_add(1); j.updated_ms = ts;
                            }
                            j.state = JobState::Dispatched; j.assigned_host = Some(host.clone()); j.allocated_cores = cores;
                            Self::stamp_wall_by(j, ts);
                            FinishHold::spend(j, ts);
                            j.extra.remove(CORE_HOLD_KEY);
                            // A room on the overflow volume is charged there cold: no warm slot on the hot store is netted from it.
                            let no_slot = BTreeMap::new();
                            Self::claim_scratch_on(j, &host, if spill.is_some() { &no_slot } else { &scratch_by_host });
                            j.current_attempt_id = Some(att_id.clone());
                            ScratchVolume::stamp(j, &att_id, spill_target);
                            if let Some(r) = spill { r.keep_on(j); }
                            tmp.stamp(j, &att_id);
                            j.extra.remove("last_reason"); j.extra.remove("placement_disk"); j.extra.remove(PLACEMENT_MEMORY_KEY);
                            if let Some(note) = placement_note { j.extra.insert("placement_note".to_owned(), json!(note)); }
                            else { j.extra.remove("placement_note"); }
                            if let Some(target) = spill_target { Self::note_spill_target(j, target, scratch_by_host.get(&host).copied()); }
                            // What reserves lent this attempt (crate::reserves): the yield round takes it back for their owners.
                            j.extra.remove(crate::reserves::YIELD_KEY);
                            match borrow { Some((ref kinds, least)) => { j.extra.insert(crate::reserves::BORROW_KEY.to_owned(), crate::reserves::borrow_doc(&host, kinds, least)); }
                                           None => { j.extra.remove(crate::reserves::BORROW_KEY); } }
                            // this attempt's calm outcome replaces any earlier attempt's: a proof never outlives its attempt
                            match calm { Some(ref c) => { j.extra.insert(crate::gate_calm::CALM_KEY.to_owned(), c.doc(Some(&att_id))); }
                                         None => { j.extra.remove(crate::gate_calm::CALM_KEY); } }
                        }
                        self.sync_active_job(guard.snapshot(), &job_id, false);
                        self.record_placed_claims(guard.snapshot(), &host, &job, cores, cores, ts);
                        self.claim_tmp(&host, &job_id, Some(&tmp));
                        replaced.push(json!({ "job_id": job_id, "host": host, "cores": cores }));
                        let mut job = job;
                        ScratchVolume::stamp(&mut job, &att_id, spill_target);
                        tmp.stamp(&mut job, &att_id);
                        to_spawn.push(self.execution_request(guard.snapshot(), &job, att_id, host, cores, checkout, links));
                    }
                }
            }
            if bookings_changed || refused || pass_over_updated || !to_spawn.is_empty() {
                self.commit_placed(guard.as_mut(), &to_spawn)?;
            }
            drop(guard);
            let held = holds.let_go();
            self.end_holds(&holds);
            held
        };

        for exec_req in to_spawn {
            self.spawn_attempt_thread(exec_req);
        }
        if !reconcile { self.rest(last_hold); }

        Ok(json!({ "replaced": replaced }))
    }

    fn booking_drain_max_ms(&self) -> u64 {
        self.config.booking_drain_max_secs.saturating_mul(1000)
    }

    fn has_other_principal_live_jobs(snapshot: &StoreSnapshot, live: &LiveJobIds, host: &str, owner: &str) -> bool {
        live.iter(snapshot).any(|job| {
            matches!(
                job.state,
                JobState::Dispatched | JobState::Running | JobState::CancelRequested
            ) && job.assigned_host.as_deref() == Some(host)
                && job.submitted_by != owner
        })
    }

    /// What `owner`'s live fab jobs on `host` hold resident, as each one's last lookup read it (`observed_memory_bytes`). Work
    /// outside fab is no fab job, so nothing attributes its memory. Only draws on this booking return bytes.
    fn holder_resident_bytes(snap: &StoreSnapshot, booking: &NodeBooking) -> u64 {
        snap.jobs.values()
            .filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(booking.host.as_str()))
            .filter(|j| job_draws_booking(booking, j))
            .filter_map(|j| j.extra.get("observed_memory_bytes").and_then(Value::as_u64))
            .fold(0u64, u64::saturating_add)
    }

    fn booking_hours(b: &NodeBooking) -> u64 {
        b.extra.get("hours").and_then(Value::as_u64).unwrap_or_else(|| b.ttl_secs.div_ceil(3600).max(1))
    }

    pub fn booking_doc(b: &NodeBooking) -> Value {
        let mut doc = serde_json::Map::new();
        doc.insert("id".to_owned(), json!(b.book_id().unwrap_or("?")));
        doc.insert("holder".to_owned(), json!(b.owner));
        doc.insert("state".to_owned(), json!(b.state));
        doc.insert("at".to_owned(), json!(b.extra.get("at").and_then(Value::as_u64).unwrap_or(b.created_ms / 1000)));
        doc.insert("hours".to_owned(), json!(Self::booking_hours(b)));
        doc.insert("prio".to_owned(), json!(b.extra.get("prio").and_then(Value::as_u64).unwrap_or(0)));
        doc.insert("purpose".to_owned(), json!(b.extra.get("purpose").and_then(Value::as_str).unwrap_or("")));
        for key in ["cores", "mem_gb", "whole", "start", "started", "yielded", "touched", "touchwhy", "touched_by",
                    crate::placement_health::BOOKED_BY_KEY, crate::placement_health::IDLE_WARNED_KEY] {
            if let Some(v) = b.extra.get(key) { doc.insert(key.to_owned(), v.clone()); }
        }
        Value::Object(doc)
    }

    /// The key of the live booking on `host` that `verb` means: the one `id` names, else the one whose holder the caller is
    /// (`--holder NAME`, or its own name). A caller holds none by having made it for another name (`booked_by`), since every
    /// seat of a box may share one principal; the id says which it means. `any`: a verb that may name another's booking takes
    /// the node's only one too.
    fn pick_booking(snap: &StoreSnapshot, host: &str, verb: &str, params: &Value, actor: &str, any: bool, now: u64) -> Result<String, FabError> {
        let text = |key: &str| match params.get(key).filter(|v| !v.is_null()) {
            Some(v) => v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(Some).ok_or_else(|| FabError::bad_request(format!("--{key} takes text"))),
            None => Ok(None),
        };
        let (id, holder) = (text("id")?, text("holder")?);
        let live: Vec<&NodeBooking> = snap.bookings.live_on(host, now).collect();
        if live.is_empty() { return Err(FabError::not_found(format!("{host} has no booking to {verb}"))); }
        let claim = holder.unwrap_or(actor);
        if let Some(id) = id {
            let b = live.iter().find(|b| b.key() == id).ok_or_else(|| FabError::conflict(format!("booking {id} is not in force on {host}:\n{}", Self::listed(&live))))?;
            let own = b.owner == claim || (holder.is_none() && b.extra.get(crate::placement_health::BOOKED_BY_KEY).and_then(Value::as_str) == Some(actor));
            if !own && !any { return Err(FabError::forbidden(format!("NOT_YOURS: {host}'s booking {id} is {}'s, not {claim}'s", b.owner))); }
            return Ok(b.key());
        }
        let own: Vec<&&NodeBooking> = live.iter().filter(|b| b.owner == claim).collect();
        match (own.as_slice(), live.as_slice()) {
            ([b], _) => Ok(b.key()),
            ([], [b]) if any && holder.is_none() => Ok(b.key()),
            (own, _) => Err(FabError::conflict(format!("{}: {host} carries {} booking of {claim}; name it, --id B:\n{}",
                if own.is_empty() { "NOT_YOURS" } else { "AMBIGUOUS" }, if own.is_empty() { "no" } else { "more than one" }, Self::listed(&live)))),
        }
    }

    fn listed(bookings: &[&NodeBooking]) -> String {
        bookings.iter().map(|b| format!("  book={}  holder={}  {}  purpose: {}", b.key(), b.owner, format!("{:?}", b.state).to_uppercase(),
            Some(b.purpose()).filter(|p| !p.is_empty()).unwrap_or("(none)"))).collect::<Vec<_>>().join("\n")
    }

    fn record_booking_end(snap: &mut StoreSnapshot, node: &str, booking: &NodeBooking, by: &str, why: &str, rule: &str, ts_ms: u64) -> String {
        let notice = if rule == "own" || rule == "planned" { "none" } else { "pending" };
        snap.booking_ends.push(crate::store::BookingEndRecord {
            node: node.to_owned(),
            book_id: booking.book_id().unwrap_or("?").to_owned(),
            holder: booking.owner.clone(),
            ended_at: ts_ms / 1000,
            by: by.chars().take(200).collect(),
            why: why.chars().take(500).collect(),
            rule: rule.to_owned(),
            book: Self::booking_doc(booking),
            notice: notice.to_owned(),
        });
        notice.to_owned()
    }

    pub fn book_node_action(&self, host: &str, actor: &str, params: &Value) -> Result<Value, FabError> {
        let action = params.get("action").and_then(Value::as_str).unwrap_or("set");
        let ts = now_ms();
        let now_s = ts / 1000;
        match action {
            "set" => {
                let explicit_set = params.get("action").and_then(Value::as_str) == Some("set");
                let limit_h = self.config.book_max_hours.max(1);
                let cores = match params.get("cores").filter(|v| !v.is_null()) {
                    Some(v) => {
                        let c = v.as_u64().filter(|&n| n >= 1).and_then(|n| u32::try_from(n).ok())
                            .ok_or_else(|| FabError::bad_request("--cores must be a whole number of cores from 1"))?;
                        Some(c)
                    }
                    None => None,
                };
                let mem_gb = match params.get("mem_gb").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_u64().filter(|&n| n >= 1).ok_or_else(|| FabError::bad_request("--mem-gb must be a whole number of GiB from 1"))?),
                    None => None,
                };
                let whole = match params.get("whole").filter(|v| !v.is_null()) {
                    Some(v) => {
                        let s = v.as_str().map(str::trim).filter(|s| !s.is_empty())
                            .ok_or_else(|| FabError::bad_request("--whole takes why the run needs every core of the node"))?;
                        Some(s.chars().take(200).collect::<String>())
                    }
                    None => None,
                };
                let purpose = match params.get("purpose").filter(|v| !v.is_null()) {
                    Some(v) => v.as_str().ok_or_else(|| FabError::bad_request("purpose must be a string"))?.to_owned(),
                    None => String::new(),
                };
                let holder = match params.get("holder").filter(|v| !v.is_null()) {
                    Some(v) => v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("holder must be a string"))?.to_owned(),
                    None => actor.to_owned(),
                };
                let prio = match params.get("prio").filter(|v| !v.is_null()) {
                    Some(v) => v.as_u64().ok_or_else(|| FabError::bad_request("--prio must be a whole number"))?,
                    None => 0,
                };
                let started = match params.get("started").filter(|v| !v.is_null()) {
                    Some(v) => v.as_bool().ok_or_else(|| FabError::bad_request("started is true or false"))?,
                    None => false,
                };
                let mut guard = self.lock_store()?;
                // booking.cards_hold_cpu false: a booking whose purpose names its cards and asks no cores, memory or whole node
                // holds its cards only (NodeBooking::holds_cards_only); every core of its node stays fab's from its start.
                let cards_only = cores.is_none() && mem_gb.is_none() && whole.is_none()
                    && !crate::placement_health::effective_config(&self.config.placement_health, &guard.snapshot().settings).cards_hold_cpu
                    && crate::placement_health::purpose_names_cards(&purpose);
                let raw_start = params.get("start").and_then(Value::as_str);
                if (cores.is_some() || mem_gb.is_some() || cards_only) && raw_start == Some("drained") {
                    return Err(FabError::bad_request("a core, memory or cards booking starts now; --start drained waits for the whole node"));
                }
                let start = if cores.is_some() || mem_gb.is_some() || cards_only { "now" } else { raw_start.unwrap_or("drained") };
                if !matches!(start, "now" | "drained") {
                    return Err(FabError::bad_request("--start must be now or drained"));
                }
                let ttl_secs = if let Some(v) = params.get("hours").filter(|v| !v.is_null()) {
                    let h = v.as_u64().filter(|&n| n >= 1 && n <= limit_h)
                        .ok_or_else(|| FabError::bad_request(format!("--hours must be a whole number of hours from 1 to node.book_max_hours={limit_h}")))?;
                    h.saturating_mul(3600)
                } else {
                    params.get("ttl_secs").and_then(Value::as_u64).unwrap_or(self.config.default_booking_ttl_secs)
                };
                let hours = ttl_secs.div_ceil(3600).max(1);
                if explicit_set && cores.is_none() && mem_gb.is_none() && whole.is_none() && !cards_only && params.get("reason").is_none() {
                    return Err(FabError::bad_request(format!(
                        "WHOLE_NODE: a whole-node booking takes every core of {host} from fleet work. Book what the run needs: fab book {host} --hours {hours} --purpose 'cards=CARD,CARD WHAT' (cards only, no cores), --cores N for CPU it uses too, or fab book {host} --hours {hours} --whole WHY"
                    )));
                }
                let (total_cores, ram_gb) = {
                    let node = guard.snapshot().nodes.get(host).ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
                    (node.total_cores, (node.memory_total_bytes > 0).then_some(node.memory_total_bytes / crate::BYTES_PER_GIB))
                };
                if let Some(c) = cores {
                    if total_cores > 0 && c > total_cores { return Err(FabError::bad_request(format!("--cores {c} is more than {host}'s {total_cores} threads"))); }
                }
                if let (Some(m), Some(ram)) = (mem_gb, ram_gb) {
                    if m > ram { return Err(FabError::bad_request(format!("--mem-gb {m} is more than {host}'s {ram} GB of RAM"))); }
                }
                if let Some(h) = guard.snapshot().node_holds.get(host).filter(|h| h.expires_ms.is_none_or(|e| e > ts)) {
                    return Err(FabError::conflict(format!("HELD: {host} is held by {} ({}); a booking never replaces a hold. Wait for its end, or its setter clears it first", h.holder, h.reason)));
                }
                // Fab work already queued for the node past booking.ci_backlog_yield_s: the booking starts yielded, or asks its
                // holder (booking.ci_backlog_new), read before anything below changes the snapshot.
                let backlog = crate::placement_health::effective_config(&self.config.placement_health, &guard.snapshot().settings);
                let backlog_why = (backlog.ci_backlog_yield_enabled && !cards_only).then(|| {
                    let window_ms = backlog.ci_backlog_yield_s.saturating_mul(MS_PER_S);
                    // Refused on the node for cores or memory within the window: the new booking would stand in front of it.
                    let refused = self.refused_for_booking(host, ts.saturating_sub(window_ms.max(backlog.ci_backlog_check_s.saturating_mul(MS_PER_S))));
                    let ids: Vec<&str> = guard.snapshot().bookings.on(host).iter().filter_map(NodeBooking::book_id).collect();
                    let queued = crate::placement_health::ci_backlog_queue(guard.snapshot(), &refused, host, &ids, ts, 0, window_ms);
                    (!queued.is_empty()).then(|| crate::placement_health::ci_backlog_why(&backlog, host, &queued))
                }).flatten();
                let busy = cores.is_none() && mem_gb.is_none() && start == "drained" && {
                    let snap = guard.snapshot();
                    let live = self.live_job_ids(snap);
                    Self::has_other_principal_live_jobs(snap, &live, host, &holder)
                };
                let ttl_ms = ttl_secs.saturating_mul(1000);
                let (state, active_since_ms, drain_until_ms, expires_ms) = if busy {
                    let drain_until = ts.saturating_add(self.booking_drain_max_ms());
                    (BookingState::Draining, None, Some(drain_until), drain_until.saturating_add(ttl_ms))
                } else {
                    (BookingState::Active, Some(ts), None, ts.saturating_add(ttl_ms))
                };
                let reason = if !purpose.is_empty() {
                    format!("book: {purpose}")
                } else {
                    params.get("reason").and_then(Value::as_str).unwrap_or("book").to_owned()
                };
                let book_id = format!("b{}-{}", now_s, &Self::new_id("b")?[2..8]);
                let mut extra = BTreeMap::from([
                    ("id".to_owned(), json!(book_id)), ("holder".to_owned(), json!(holder)),
                    ("prio".to_owned(), json!(prio)), ("start".to_owned(), json!(start)),
                    ("purpose".to_owned(), json!(purpose)), ("hours".to_owned(), json!(hours)),
                    ("at".to_owned(), json!(now_s)),
                    (crate::placement_health::BOOKED_BY_KEY.to_owned(), json!(actor)),
                ]);
                if started { extra.insert("started".to_owned(), json!(now_s)); }
                if let Some(c) = cores { extra.insert("cores".to_owned(), json!(c)); }
                if let Some(m) = mem_gb { extra.insert("mem_gb".to_owned(), json!(m)); }
                if let Some(w) = whole { extra.insert("whole".to_owned(), json!(w)); }
                if cards_only { extra.insert(crate::store::CARDS_ONLY_KEY.to_owned(), json!(true)); }
                let (mut state, mut active_since_ms, mut drain_until_ms, mut expires_ms) = (state, active_since_ms, drain_until_ms, expires_ms);
                if let Some(why) = backlog_why {
                    // The holder alone: the maker under --holder is often a principal or host alias, no seat to tell.
                    let to = vec![holder.clone()];
                    if backlog.ci_backlog_new == crate::placement_health::CI_BACKLOG_NEW_ASK {
                        let yield_at = now_s.saturating_add(backlog.ci_backlog_yield_s);
                        extra.insert(crate::placement_health::CI_BACKLOG_ASK_KEY.to_owned(),
                            json!({ "at": now_s, "yield_at": yield_at, "why": why, "to": to, "notice": "pending" }));
                    } else {
                        // As node.book yield records it: what it gave back, when, by whom and why, and the holder's notice.
                        let mut yielded = serde_json::Map::new();
                        for key in ["cores", "mem_gb", "whole"] {
                            if let Some(v) = extra.remove(key) { yielded.insert(key.to_owned(), v); }
                        }
                        yielded.extend([("at".to_owned(), json!(now_s)), ("by".to_owned(), json!("fabd/node.book")), ("why".to_owned(), json!(why)),
                            ("to".to_owned(), json!(to)), ("notice".to_owned(), json!("pending"))]);
                        extra.insert(crate::placement_health::YIELDED_KEY.to_owned(), Value::Object(yielded));
                        (state, active_since_ms, drain_until_ms, expires_ms) = (BookingState::Active, Some(ts), None, ts.saturating_add(ttl_ms));
                    }
                }
                let booking = NodeBooking { host: host.to_owned(), owner: holder, reason, state, ttl_secs, created_ms: ts, active_since_ms, drain_until_ms, expires_ms, displaced_jobs: Vec::new(), extra };
                // It stands beside the node's other bookings; one that wants the same card, cores or memory gives way to a
                // higher prio only, and waits displaced. Every one is judged before any gives way.
                let mut beside = guard.snapshot().bookings.clone();
                let mut displaced = Vec::new();
                while let Some((other, why)) = beside.refusal(&booking, guard.snapshot().nodes.get(host), ts) {
                    if prio <= other.prio() {
                        return Err(FabError::conflict(format!("HELD: {host} is already booked by {} (prio={}): {why}; only a higher --prio displaces it", other.owner, other.prio())));
                    }
                    let key = other.key();
                    displaced.extend(beside.remove(host, &key));
                }
                beside.add(booking.clone());
                let snap = guard.snapshot_mut();
                snap.bookings = beside;
                displaced.into_iter().for_each(|b| snap.displaced_bookings.add(b));
                let jobs: Vec<String> = {
                    let snap = guard.snapshot();
                    let live = self.live_job_ids(snap);
                    live.iter(snap)
                        .filter(|j| j.assigned_host.as_deref() == Some(host) && matches!(j.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested))
                        .map(|j| j.job_id.clone()).collect()
                };
                guard.commit()?;
                let book = Self::booking_doc(&booking);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": expires_ms / 1000, "booking": booking, "book": book, "jobs": jobs, "drain_until": ts.saturating_add(self.booking_drain_max_ms()) / 1000 }))
            }
            "purpose" => {
                let purpose = params.get("purpose").and_then(Value::as_str)
                    .ok_or_else(|| FabError::bad_request("purpose action needs a string 'purpose'"))?;
                let mut guard = self.lock_store()?;
                let key = Self::pick_booking(guard.snapshot(), host, "say the purpose of", params, actor, true, ts)?;
                let mut named = guard.snapshot().bookings.on(host).iter().find(|b| b.key() == key).cloned()
                    .ok_or_else(|| FabError::not_found(format!("{host} has no booking {key}")))?;
                named.extra.insert("purpose".to_owned(), json!(purpose));
                // The new words may name a card another booking holds.
                if let Some((other, why)) = guard.snapshot().bookings.live_on(host, ts).filter(|b| b.key() != key).find_map(|b| named.clash(b).map(|why| (b, why))) {
                    return Err(FabError::conflict(format!("HELD: {host} is already booked by {} (prio={}): {why}", other.owner, other.prio())));
                }
                let booking = guard.snapshot_mut().bookings.find_mut(host, &key).ok_or_else(|| FabError::not_found(format!("{host} has no booking {key}")))?;
                booking.extra.insert("purpose".to_owned(), json!(purpose));
                booking.reason = if purpose.is_empty() { "book".to_owned() } else { format!("book: {purpose}") };
                let updated = booking.clone();
                guard.commit()?;
                let book = Self::booking_doc(&updated);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": updated.expires_ms / 1000, "booking": updated, "book": book }))
            }
            "started" => {
                let mut guard = self.lock_store()?;
                let key = Self::pick_booking(guard.snapshot(), host, "mark started", params, actor, false, ts)?;
                let booking = guard.snapshot_mut().bookings.find_mut(host, &key).ok_or_else(|| FabError::not_found(format!("{host} has no booking {key}")))?;
                booking.extra.entry("started".to_owned()).or_insert_with(|| json!(now_s));
                let updated = booking.clone();
                guard.commit()?;
                let book = Self::booking_doc(&updated);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": updated.expires_ms / 1000, "booking": updated, "book": book }))
            }
            "yield" => {
                let book_id = params.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("yield names the booking it judged: --id B"))?;
                let why = params.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("yield needs --why, what took the cores back"))?;
                let by = match params.get("by").filter(|v| !v.is_null()) {
                    Some(v) => v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--by takes a name"))?.to_owned(),
                    None => actor.to_owned(),
                };
                let mut guard = self.lock_store()?;
                let booking = guard.snapshot_mut().bookings.find_mut(host, book_id)
                    .filter(|b| b.is_live_at(ts))
                    .ok_or_else(|| FabError::conflict(format!("not the booking in force on {host}")))?;
                if booking.is_yielded() {
                    return Err(FabError::conflict(format!("fab book {host} yield --id {book_id}: already yielded")));
                }
                let mut yielded = serde_json::Map::new();
                for key in ["cores", "mem_gb", "whole"] {
                    if let Some(v) = booking.extra.remove(key) { yielded.insert(key.to_owned(), v); }
                }
                yielded.insert("at".to_owned(), json!(now_s));
                yielded.insert("by".to_owned(), json!(by.chars().take(200).collect::<String>()));
                yielded.insert("why".to_owned(), json!(why.chars().take(500).collect::<String>()));
                booking.extra.insert("yielded".to_owned(), Value::Object(yielded));
                // A drain ends here, so its hours run from now, as at the drain's own end (advance_bookings).
                if booking.state == BookingState::Draining { booking.expires_ms = ts.saturating_add(booking.ttl_secs.saturating_mul(1000)); }
                booking.state = BookingState::Active;
                if booking.active_since_ms.is_none() { booking.active_since_ms = Some(ts); }
                booking.drain_until_ms = None;
                let updated = booking.clone();
                guard.commit()?;
                self.ring_dispatch();
                let book = Self::booking_doc(&updated);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": updated.expires_ms / 1000, "booking": updated, "book": book }))
            }
            "touch" => {
                let why = params.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request(format!("touch needs --why, what uses {host} outside fab")))?;
                let mut guard = self.lock_store()?;
                let key = Self::pick_booking(guard.snapshot(), host, "touch", params, actor, true, ts)?;
                let booking = guard.snapshot_mut().bookings.find_mut(host, &key).ok_or_else(|| FabError::not_found(format!("{host} has no booking {key}")))?;
                booking.extra.insert("touched".to_owned(), json!(now_s));
                booking.extra.insert("touchwhy".to_owned(), json!(why));
                booking.extra.insert("touched_by".to_owned(), json!(actor));
                let updated = booking.clone();
                guard.commit()?;
                let book = Self::booking_doc(&updated);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": updated.expires_ms / 1000, "booking": updated, "book": book }))
            }
            "end" => {
                let req_id = match params.get("id").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_str().filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--id takes a booking id"))?.to_owned()),
                    None => None,
                };
                let why = match params.get("why").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--why takes text"))?.to_owned()),
                    None => None,
                };
                let by = match params.get("by").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--by takes text"))?.to_owned()),
                    None => None,
                };
                let holder = match params.get("holder").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--holder takes text"))?.to_owned()),
                    None => None,
                };
                let force = match params.get("force").filter(|v| !v.is_null()) {
                    Some(v) => v.as_bool().ok_or_else(|| FabError::bad_request("force is true or false"))?,
                    None => false,
                };
                let mut guard = self.lock_store()?;
                let mut candidates: Vec<(NodeBooking, bool)> = Vec::new();
                candidates.extend(guard.snapshot().bookings.live_on(host, ts).map(|b| (b.clone(), false)));
                candidates.extend(guard.snapshot().displaced_bookings.live_on(host, ts).map(|b| (b.clone(), true)));
                if candidates.is_empty() {
                    return Err(FabError::not_found(format!("fab book {host} end: not booked")));
                }
                let listed = candidates.iter().map(|(b, disp)| format!(
                    "  book={}  holder={}  {}  purpose: {}",
                    b.book_id().unwrap_or("?"), b.owner,
                    if *disp { "displaced".to_owned() } else { format!("{:?}", b.state).to_uppercase() },
                    b.extra.get("purpose").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("(none)")
                )).collect::<Vec<_>>().join("\n");
                let matched: Vec<(NodeBooking, bool)> = if let Some(ref id) = req_id {
                    let m: Vec<_> = candidates.into_iter().filter(|(b, _)| b.book_id() == Some(id.as_str())).collect();
                    if m.is_empty() {
                        return Err(FabError::not_found(format!("fab book {host} end --id {id}: not booked ({host} does not carry that booking)")));
                    }
                    m
                } else if let Some(ref h) = holder {
                    let m: Vec<_> = candidates.into_iter().filter(|(b, _)| b.owner == *h).collect();
                    if m.len() != 1 {
                        let code = if m.is_empty() { "NOT_YOURS" } else { "AMBIGUOUS" };
                        return Err(FabError::conflict(format!("{code}: {host} carries {} booking of holder {h}; name it: fab book {host} end --id B\n{listed}", if m.is_empty() { "no" } else { "more than one" })));
                    }
                    m
                } else {
                    return Err(FabError::bad_request(format!("NAME_IT: fab book {host} end names the booking it ends: --id B, or --holder NAME:\n{listed}")));
                };
                let (booking, displaced) = matched.into_iter().next().expect("matched one");
                let claim = holder.as_deref().unwrap_or(actor);
                // A seat books under its seat name (the client sends it as the holder) while fab knows it by its principal, which
                // booked_by records: an end by --id from that principal, naming no holder, is its own end.
                let own = booking.owner == claim || (holder.is_none()
                    && booking.extra.get(crate::placement_health::BOOKED_BY_KEY).and_then(Value::as_str) == Some(actor));
                if !own && !(force && why.as_deref().is_some_and(|w| !w.is_empty())) {
                    return Err(FabError::new(ErrorCode::Forbidden, format!("NOT_YOURS: {host}'s booking {} is {}'s, not {claim}'s: ending another's booking takes --force --why TEXT", booking.book_id().unwrap_or("?"), booking.owner)));
                }
                let (rule, end_by, end_why) = (if own { "own" } else { "operator" }, by.as_deref().unwrap_or(claim), why.as_deref().unwrap_or("fab book end by its holder"));
                let notice = if displaced {
                    guard.snapshot_mut().displaced_bookings.remove(host, &booking.key());
                    Self::record_booking_end(guard.snapshot_mut(), host, &booking, end_by, end_why, rule, ts)
                } else {
                    Self::end_active_booking(guard.snapshot_mut(), host, &booking, end_by, end_why, rule, ts).1
                };
                guard.commit()?;
                self.ring_dispatch();
                let book = Self::booking_doc(&booking);
                Ok(json!({ "ok": true, "node": host, "host": host, "book": book, "displaced": displaced, "released": true, "rule": rule, "notice": notice }))
            }
            _ => Err(FabError::bad_request("action is set, end, yield, touch, started or purpose")),
        }
    }

    /// Clear `booking:<host>` from any legacy displaced jobs so they rejoin the queue; their ids.
    fn restore_booked(snapshot: &mut StoreSnapshot, host: &str, ts: u64) -> Vec<String> {
        let tag = format!("booking:{host}");
        let mut restored = Vec::new();
        for job in snapshot.jobs.matching_mut(|j| j.displaced_by.as_deref() == Some(tag.as_str())) {
            job.displaced_by = None; job.updated_ms = ts; job.revision = job.revision.saturating_add(1);
            restored.push(job.job_id.clone());
        }
        restored
    }

    /// Each displaced booking of `host` that nothing in force there refuses any more stands again, the highest prio first and
    /// then the oldest; one whose hours ran out meanwhile ends. True when any of them moved.
    fn restore_displaced_bookings(snapshot: &mut StoreSnapshot, host: &str, now: u64) -> bool {
        let mut waiting = snapshot.displaced_bookings.on(host).to_vec();
        waiting.sort_by_key(|b| (std::cmp::Reverse(b.prio()), b.created_ms));
        let mut moved = false;
        for b in waiting {
            let live = b.is_live_at(now);
            if live && snapshot.bookings.refusal(&b, snapshot.nodes.get(host), now).is_some() { continue; }
            snapshot.displaced_bookings.remove(host, &b.key());
            if live { snapshot.bookings.add(b); }
            else { Self::record_booking_end(snapshot, host, &b, "fabd/book_round", "its booked hours ran out while another record held the node", "displaced_expired", now); }
            moved = true;
        }
        moved
    }

    fn end_active_booking(snapshot: &mut StoreSnapshot, host: &str, booking: &NodeBooking, by: &str, why: &str, rule: &str, now: u64) -> (Vec<String>, String) {
        snapshot.bookings.remove(host, &booking.key());
        let restored = Self::restore_booked(snapshot, host, now);
        Self::restore_displaced_bookings(snapshot, host, now);
        (restored, Self::record_booking_end(snapshot, host, booking, by, why, rule, now))
    }

    fn advance_bookings(snapshot: &mut StoreSnapshot, active_jobs: &Arc<Mutex<ActiveJobIndex>>, now: u64, config: &FabConfig) -> bool {
        let drain_max_ms = config.booking_drain_max_secs.saturating_mul(1000);
        // A hold that ran out gives its place to the strictest one under it (crate::node_drain::rise).
        let mut changed = false;
        for host in snapshot.under_holds.keys().cloned().collect::<Vec<_>>() { changed |= crate::node_drain::rise(snapshot, &host, now); }
        // As they stood before the round: a displaced booking an end brings back waits for the next one.
        for booking in snapshot.bookings.values().cloned().collect::<Vec<_>>() {
            let host = booking.host.clone();
            let end_planned = |s: &mut StoreSnapshot| {
                let why = format!("its booked {} h ran out", Self::booking_hours(&booking));
                Self::end_active_booking(s, &host, &booking, "fabd/book_round", &why, "planned", now);
                // end_active_booking appends the active end last, after any displaced expiry.
                if booking_notice::planned(config) {
                    if let Some(end) = s.booking_ends.last_mut() { end.notice = "pending".to_owned(); }
                }
            };
            match booking.state {
                BookingState::Draining if !{
                    let live = ActiveJobIndex::snapshot_locked(active_jobs, snapshot);
                    Self::has_other_principal_live_jobs(snapshot, &live, &host, &booking.owner)
                } => {
                    let expires = now.saturating_add(booking.ttl_secs.saturating_mul(1000));
                    // One past its end drained while no fabd ran: its hours went by with it.
                    if booking.expires_ms <= now || expires <= now { end_planned(snapshot); }
                    else if let Some(e) = snapshot.bookings.find_mut(&host, &booking.key()) { e.state = BookingState::Active; e.active_since_ms = Some(now); e.drain_until_ms = None; e.expires_ms = expires; }
                    changed = true;
                }
                BookingState::Draining => {
                    let drain_deadline = booking.drain_until_ms.unwrap_or_else(|| booking.created_ms.saturating_add(drain_max_ms));
                    if now >= drain_deadline {
                        let why = format!("still running fab work {} h after it was booked (node.book_drain_max_hours={})", now.saturating_sub(booking.created_ms) / 3_600_000, drain_max_ms / 3_600_000);
                        Self::end_active_booking(snapshot, &host, &booking, "fabd/book_round", &why, "drain_cap", now);
                        changed = true;
                    } else if booking.expires_ms <= now { end_planned(snapshot); changed = true; }
                }
                BookingState::Active if booking.expires_ms <= now => { end_planned(snapshot); changed = true; }
                BookingState::Active => {}
            }
        }
        for host in snapshot.displaced_bookings.by_node().keys().cloned().collect::<Vec<_>>() {
            changed |= Self::restore_displaced_bookings(snapshot, &host, now);
        }
        changed
    }

    /// Release the booking `key` names on `host`, or the node's only one, record `booking_ends`, and restore displaced jobs and
    /// bookings.
    pub fn release_booking(&self, host: &str, key: Option<&str>, by: &str, why: Option<&str>, rule_override: Option<&str>) -> Result<Value, FabError> {
        let (mut guard, ts) = (self.lock_store()?, now_ms());
        let on: Vec<&NodeBooking> = guard.snapshot().bookings.on(host).iter().filter(|b| key.is_none_or(|k| b.key() == k)).collect();
        if on.len() > 1 { return Err(FabError::conflict(format!("AMBIGUOUS: {host} carries more than one booking; name it, --id B:\n{}", Self::listed(&on)))); }
        let (released, restored, rule, notice) = if let Some(booking) = on.first().map(|b| (*b).clone()) {
            let rule = rule_override.unwrap_or(if booking.owner == by { "own" } else { "operator" });
            let default_why = if rule == "own" { "fab book end by its holder" } else { "fab book release by operator" };
            let (restored, notice) = Self::end_active_booking(guard.snapshot_mut(), host, &booking, by, why.unwrap_or(default_why), rule, ts);
            (true, restored, Some(rule), Some(notice))
        } else { (false, Self::restore_booked(guard.snapshot_mut(), host, ts), None, None) };
        guard.commit()?;
        if released { self.ring_dispatch(); }
        Ok(json!({ "host": host, "released": released, "restored_jobs": restored, "rule": rule, "notice": notice }))
    }

    /// Toggle node maintenance mode: entering displaces live jobs; leaving restores node & jobs.
    pub fn set_maintenance(
        &self,
        host: &str,
        enabled: bool,
        reason: Option<String>,
    ) -> Result<Value, FabError> {
        let mut attempts_to_kill: Vec<StopPlan> = Vec::new();
        let mut persisted_to_kill: Vec<PersistedStopTarget> = Vec::new();
        let result = {
            let mut guard = self.lock_store()?;
            let ts = now_ms();
            {
                let node = guard
                    .snapshot_mut()
                    .nodes
                    .get_mut(host)
                    .ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
                if enabled {
                    node.status = NodeStatus::Maintenance;
                    node.maintenance_reason = reason.clone();
                } else {
                    node.status = NodeStatus::Online;
                    node.maintenance_reason = None;
                }
                node.last_seen_ms = ts;
            }

            let tag = format!("maintenance:{host}");
            let mut affected = Vec::new();
            if enabled {
                let live_targets: Vec<StopPlan> = {
                    let snap = guard.snapshot();
                    let live = self.live_job_ids(snap);
                    live.iter(snap)
                        // A job whose cancel was asked is its owner's to end: requeued here, it would run again.
                        .filter(|j| j.assigned_host.as_deref() == Some(host) && j.state != JobState::CancelRequested)
                        .map(|j| {
                            let target = (j.current_attempt_id.is_none() || j.state != JobState::Dispatched)
                                .then(|| self.persisted_stop_target(snap, j)).flatten();
                            (j.job_id.clone(), target)
                        })
                        .collect()
                };
                for (jid, target) in live_targets {
                    if let Some(job) = guard.snapshot_mut().jobs.get_mut(&jid) {
                        let stopped = job.current_attempt_id.take();
                        if let Some(att_id) = &stopped {
                            // The box, not the job, ended this try: it costs none of its tries, as a restart and a reserve's yield
                            // cost none. On its last try it would wait in the queue for ever.
                            job.attempt_count = job.attempt_count.saturating_sub(1);
                            attempts_to_kill.push((att_id.clone(), target));
                        } else if let Some(t) = target {
                            persisted_to_kill.push(t);
                        }
                        Self::requeue_job_record(
                            job,
                            ts,
                            self.config.default_job_timeout_secs,
                            Some(tag.clone()),
                        );
                        if let Some(att_id) = &stopped { Self::refund_attempt(&mut guard.snapshot_mut().attempts, att_id); }
                        affected.push(jid);
                    }
                }
            } else {
                for job in guard.snapshot_mut().jobs.matching_mut(|j| j.displaced_by.as_deref() == Some(tag.as_str())) {
                    job.displaced_by = None;
                    job.updated_ms = ts;
                    job.revision = job.revision.saturating_add(1);
                    affected.push(job.job_id.clone());
                }
            }
            if enabled {
                Self::advance_bookings(guard.snapshot_mut(), &self.active_jobs, ts, &self.config);
            }
            self.commit_store(guard.as_mut())?;
            // Under this lock: once it is free, a job may start again on claims of its own.
            if enabled { for id in &affected { self.unplace_job_claims(id); } }
            json!({
                "host": host,
                "maintenance": enabled,
                "displaced_or_restored_jobs": affected,
            })
        };

        for (att_id, target) in attempts_to_kill {
            if !self.executor.cancel_attempt(&att_id).unwrap_or(false) {
                if let Some((h, keys, ex)) = target {
                    for k in keys { let _ = self.executor.cancel_persisted_attempt(&h, &k, ex.as_deref()); }
                }
            }
        }
        for (h, keys, ex) in persisted_to_kill {
            for k in keys { let _ = self.executor.cancel_persisted_attempt(&h, &k, ex.as_deref()); }
        }
        if !enabled { self.ring_dispatch(); }
        Ok(result)
    }
}

impl JobEngine {
    /// The engine's per-job memory (grant states and CPU samples, dropped as each job ends) and its quarantine list.
    pub fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{shallow_tree, shallow_vec, Reading};
        vec![
            Reading::new("fab.engine.grant_states", "engine.rs:JobEngine::grant_states", "running jobs")
                .read(&self.grant_states, |r, states| r.entries(states.len()).bytes(shallow_tree(states) as u64)),
            Reading::new("fab.engine.cpu_samples", "engine.rs:JobEngine::cpu_samples", "running jobs").read(&self.cpu_samples, |r, samples| {
                let n: usize = samples.values().map(Vec::len).sum();
                r.entries(n).bytes((shallow_tree(samples) + samples.values().map(|v| shallow_vec(v)).sum::<usize>()) as u64)
            }),
            Reading::new("fab.engine.start_use", "engine.rs:JobEngine::start_use", "running jobs and placement.start_learned_kept runs a kind and age").read(&self.start_use, |r, b| r.entries(b.len())),
            Reading::new("fab.engine.quarantined", "engine.rs:JobEngine::quarantined_nodes", "nodes").read(&self.quarantined_nodes, |r, q| r.of(q.len(), q)),
        ]
    }
}


#[cfg(test)]
mod learned_history_tests;

#[cfg(test)]
mod core_reservation_tests {
    use super::CoreReservation;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    #[test]
    fn independent_executors_spread_single_core_reservations_across_effective_cpus() {
        let cpus = [10u32, 11, 12, 13, 14, 15, 16, 17];
        // The test's own cursor: the service's is process-wide, and other tests in this binary advanced it between these
        // calls.
        let cursor = std::sync::atomic::AtomicUsize::new(0);
        let mut chosen = BTreeSet::new();
        let mut guards = Vec::new();
        for _ in 0..4 {
            let pool = Arc::new(Mutex::new(BTreeSet::new()));
            let res = CoreReservation::acquire_with_cursor(pool, &cpus, 1, &cursor).expect("acquire 1 core");
            assert_eq!(res.cores.len(), 1);
            assert!(cpus.contains(&res.cores[0]));
            chosen.insert(res.cores[0]);
            guards.push(res);
        }
        assert_eq!(
            chosen.len(),
            4,
            "four independent executors must not all pile onto effective_cpus[0]: got {chosen:?}"
        );
    }

    #[test]
    fn single_executor_remains_strictly_disjoint_and_refuses_over_allocation() {
        let cpus = [2u32, 5, 9];
        let pool = Arc::new(Mutex::new(BTreeSet::new()));
        let a = CoreReservation::acquire(Arc::clone(&pool), &cpus, 1).expect("first");
        let b = CoreReservation::acquire(Arc::clone(&pool), &cpus, 2).expect("second");
        let combined: BTreeSet<u32> = a.cores.iter().chain(b.cores.iter()).copied().collect();
        assert_eq!(combined, BTreeSet::from([2, 5, 9]));
        assert!(CoreReservation::acquire(Arc::clone(&pool), &cpus, 1).is_err());
        drop(a);
        assert!(CoreReservation::acquire(Arc::clone(&pool), &cpus, 2).is_err());
        assert_eq!(pool.lock().unwrap().len(), 2, "failed acquire must not partially reserve");
    }
}

#[cfg(test)]
mod hang_timeout_tests;

#[cfg(all(test, unix))]
mod fail_open_wave7_tests {
    use super::*;

    #[test]
    fn fail_open_wave7_engine_refuses_symlink_cpuset() {
        let dir = std::env::temp_dir().join(format!("fleetd-fab-engine-w7-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cg = dir.join("cg");
        fs::create_dir_all(&cg).unwrap();
        let outside = dir.join("outside_cpus");
        fs::write(&outside, "0-1\n").unwrap();
        std::os::unix::fs::symlink(&outside, cg.join("cpuset.cpus.effective")).unwrap();

        let exec = LocalProcessExecutor::new(dir.join("res"), 10)
            .with_local_cgroup_root(Some(cg));
        let res = exec.effective_cpu_set();

        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_err(), "effective_cpu_set must refuse symlink cpuset.cpus.effective: {res:?}");
    }
}

#[cfg(test)]
mod pass_over_row_tests {
    use super::QueueBlocker;

    #[test]
    fn a_fab_want_refusal_records_the_cores_it_was_short() {
        let (host, rule, short) = QueueBlocker::for_want("node-a", 24, 2, 8, Vec::new()).pass_over();
        assert_eq!((host.as_deref(), rule.as_str(), short), (Some("node-a"), "fab_want", 6));
        let mut held = QueueBlocker::for_node("node_held", "node-b", 8, 0, Vec::new());
        held.hold_holder = Some("bob".into());
        assert_eq!(held.pass_over().2, 0, "a hold is no core count");
    }
}

/// Resolve `isolation::effective_cpus()`: on kernels without CPU affinity (e.g. macOS, where `effective_cpus()` answers
/// `Unsupported`), fall back to logical CPU indices `0..available_parallelism` so local core reservation accounting
/// still runs while real I/O errors remain fatal.
fn resolve_effective_cpus(result: std::io::Result<Vec<u32>>) -> Result<Vec<u32>, FabError> {
    match result {
        Ok(cpus) => Ok(cpus),
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            let count = std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1);
            Ok((0..count).collect())
        }
        Err(e) => Err(FabError::internal(format!("read effective CPUs: {e}"))),
    }
}

/// CPU slice passed to `configure_child_isolation`: Linux pins the child to its reserved cores; off Linux there is no
/// `sched_setaffinity`, so pass `&[]` while keeping `CoreReservation` accounting and thread-count env vars intact.
#[cfg(target_os = "linux")]
fn child_isolation_cpus(reserved: &[u32]) -> &[u32] {
    reserved
}

#[cfg(not(target_os = "linux"))]
fn child_isolation_cpus(_reserved: &[u32]) -> &[u32] {
    &[]
}

#[cfg(test)]
mod non_linux_isolation_tests {
    use super::*;

    #[test]
    fn resolve_effective_cpus_falls_back_on_unsupported_and_propagates_real_errors() {
        let unsupported = std::io::Error::new(std::io::ErrorKind::Unsupported, "no affinity off Linux");
        let cpus = resolve_effective_cpus(Err(unsupported)).expect("Unsupported must fall back");
        let expected = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
        assert_eq!(cpus, (0..expected).collect::<Vec<_>>());

        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert!(resolve_effective_cpus(Err(denied)).is_err());

        assert_eq!(resolve_effective_cpus(Ok(vec![2, 5])).unwrap(), vec![2, 5]);
    }
}

#[cfg(test)]
pub(super) mod active_job_index_tests {
    use super::*;
    use crate::store::{AuditEntry, ZERO_HASH};

    pub(in crate::engine) struct MemStore {
        snap: StoreSnapshot,
        fail_next_commit: Arc<AtomicBool>,
        committed: StoreSnapshot,
    }

    impl MemStore {
        pub(in crate::engine) fn new(snap: StoreSnapshot, fail_next_commit: Arc<AtomicBool>) -> Self {
            let committed = snap.clone();
            Self { snap, fail_next_commit, committed }
        }
    }

    impl FabStore for MemStore {
        fn writer_epoch(&self) -> u64 { self.snap.writer_epoch }
        fn writer_instance(&self) -> &str { &self.snap.writer_instance }
        fn snapshot(&self) -> &StoreSnapshot { &self.snap }
        fn snapshot_mut(&mut self) -> &mut StoreSnapshot { &mut self.snap }
        fn commit(&mut self) -> Result<(), FabError> {
            if self.fail_next_commit.swap(false, Ordering::SeqCst) {
                self.snap = self.committed.clone();
                return Err(FabError::internal("simulated commit failure"));
            }
            self.committed = self.snap.clone();
            Ok(())
        }
        fn append_audit(&mut self, actor: &str, op: &str, payload_hash: &str) -> Result<AuditEntry, FabError> {
            self.snap.audit_seq = self.snap.audit_seq.saturating_add(1);
            let prev_hash = self.snap.audit_head_hash.clone();
            let ts_ms = now_ms();
            let entry_hash = AuditEntry::compute_hash(&prev_hash, self.snap.audit_seq, ts_ms, actor, op, payload_hash);
            self.snap.audit_head_hash = entry_hash.clone();
            Ok(AuditEntry {
                seq: self.snap.audit_seq,
                ts_ms,
                actor: actor.to_owned(),
                op: op.to_owned(),
                payload_hash: payload_hash.to_owned(),
                prev_hash,
                entry_hash,
                extra: BTreeMap::new(),
            })
        }
        fn verify_audit_chain(&self) -> Result<u64, FabError> { Ok(self.snap.audit_seq) }
    }

    pub(in crate::engine) struct NoopExecutor;

    impl Executor for NoopExecutor {
        fn execute(&self, _req: &ExecutionRequest) -> Result<ExecutionOutput, FabError> {
            Ok(ExecutionOutput {
                exit_code: 0,
                log_path: String::new(),
                cancelled: false,
                overrun: false,
                reserved_cpus: Vec::new(),
                cpu_s: None,
            })
        }
        fn cancel_attempt(&self, _attempt_id: &str) -> Result<bool, FabError> { Ok(false) }
        fn resize_attempt(&self, _attempt_id: &str, new_cores: u32) -> Result<u32, FabError> { Ok(new_cores) }
    }

    /// A node that says something of an old run only once `answers` is set: `exit` if it ended by itself, else that it lives
    /// until it is stopped. `stops` counts the stops, `started` the runs.
    #[derive(Default)]
    struct OldRun { answers: AtomicBool, exit: Option<i32>, stops: AtomicUsize, started: AtomicUsize }

    impl OldRun {
        fn said<T>(&self, answer: T) -> Result<T, FabError> {
            if self.answers.load(Ordering::SeqCst) { Ok(answer) } else { Err(FabError::new(ErrorCode::Unavailable, "no answer")) }
        }
    }

    impl Executor for OldRun {
        fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError> {
            self.started.fetch_add(1, Ordering::SeqCst);
            NoopExecutor.execute(req)
        }
        fn cancel_attempt(&self, _attempt_id: &str) -> Result<bool, FabError> { Ok(false) }
        fn probe_persisted_attempt(&self, _host: &str, _key: &str, _hint: Option<&str>) -> Result<PersistedAttempt, FabError> {
            self.said(self.exit.map_or(PersistedAttempt::Alive, PersistedAttempt::Exited))
        }
        fn cancel_persisted_attempt(&self, _host: &str, _key: &str, _hint: Option<&str>) -> Result<bool, FabError> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            self.said(true)
        }
        fn adopt_attempt(&self, req: &ExecutionRequest, confirmed: &mut dyn FnMut()) -> Result<ExecutionOutput, FabError> {
            confirmed();
            Ok(ExecutionOutput { exit_code: self.exit.unwrap_or(-1), ..NoopExecutor.execute(req)? })
        }
        fn resize_attempt(&self, _attempt_id: &str, new_cores: u32) -> Result<u32, FabError> { Ok(new_cores) }
    }

    type SharedStore = Arc<Mutex<Box<dyn FabStore>>>;

    /// A job fabd lost sight of on its node, as the stuck sweep leaves it: only its attempt names the node. `busy`: the cores
    /// another job holds there.
    fn lost_sight(tag: &str, old: OldRun, busy: u32) -> (Arc<OldRun>, SharedStore, JobEngine) {
        let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
        snap.audit_head_hash = ZERO_HASH.to_owned();
        let mut node = make_node("n", 16);
        (node.disk_total_bytes, node.memory_total_bytes, node.memory_available_bytes) = (4_096 * crate::BYTES_PER_GIB, 512 * crate::BYTES_PER_GIB, 500 * crate::BYTES_PER_GIB);
        snap.nodes.insert("n".into(), node);
        let mut lost = make_job("lost", "p", "alice", JobState::Unknown, Some("n"), 2);
        lost.workdir = Some(std::env::temp_dir().to_string_lossy().into_owned());
        (lost.assigned_host, lost.allocated_cores) = (None, 0);
        snap.attempts.insert("att-lost".into(), AttemptRecord {
            attempt_id: "att-lost".into(), job_id: "lost".into(), attempt_num: 1, host: "n".into(), cores: 2, state: JobState::Unknown,
            exit_code: None, reason: None, log_path: None, started_ms: 1_000, finished_ms: Some(2_000), extra: BTreeMap::new(),
        });
        snap.jobs.insert(lost.job_id.clone(), lost);
        if busy > 0 { snap.jobs.insert("beside".into(), make_job("beside", "p", "alice", JobState::Running, Some("n"), busy)); }
        let store: SharedStore = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
        let old = Arc::new(old);
        let engine = JobEngine::new(test_config(tag), Arc::clone(&store), Arc::clone(&old) as Arc<dyn Executor>);
        (old, store, engine)
    }

    fn lost_job(store: &SharedStore) -> JobRecord { store.lock().unwrap().snapshot().jobs["lost"].clone() }

    // danger: lost-data: a job runs twice at once, and both runs write what it makes.
    #[test]
    fn an_unknown_job_runs_again_only_once_its_node_says_the_old_run_ended() {
        let (old, store, engine) = lost_sight("reconcile-asks", OldRun::default(), 0);
        let answer = engine.reconcile_jobs().unwrap();
        assert_eq!((old.started.load(Ordering::SeqCst), lost_job(&store).state), (0, JobState::Unknown), "its node said nothing of the old run: {answer}");
        assert_eq!(answer["kept"][0]["job_id"], "lost", "{answer}");

        old.answers.store(true, Ordering::SeqCst);
        let answer = engine.reconcile_jobs().unwrap();
        engine.join_attempts();
        assert_eq!((old.started.load(Ordering::SeqCst), lost_job(&store).state), (1, JobState::Succeeded), "{answer}");
        assert_eq!(old.stops.load(Ordering::SeqCst), 1);
    }

    // danger: stuck: a job whose old run was stopped waits for ever, since no round takes up an UNKNOWN one.
    #[test]
    fn an_unknown_job_whose_old_run_was_stopped_waits_in_the_queue_for_room() {
        let old = OldRun { answers: AtomicBool::new(true), ..OldRun::default() };
        let (old, store, engine) = lost_sight("reconcile-full", old, 16);
        let answer = engine.reconcile_jobs().unwrap();
        let job = lost_job(&store);
        assert_eq!((old.stops.load(Ordering::SeqCst), old.started.load(Ordering::SeqCst)), (1, 0), "{answer}");
        assert_eq!((job.state, job.assigned_host, job.allocated_cores, job.current_attempt_id), (JobState::Accepted, None, 0, None), "{answer}");
    }

    // danger: lost-data: a finished run's exit is thrown away and the job runs again.
    #[test]
    fn an_unknown_job_whose_run_ended_by_itself_gets_that_runs_exit() {
        let old = OldRun { answers: AtomicBool::new(true), exit: Some(7), ..OldRun::default() };
        let (old, store, engine) = lost_sight("reconcile-exit", old, 0);
        let answer = engine.reconcile_jobs().unwrap();
        engine.join_attempts();
        let job = lost_job(&store);
        assert_eq!((job.state, job.exit_code), (JobState::Failed, Some(7)), "{answer}");
        assert_eq!((old.stops.load(Ordering::SeqCst), old.started.load(Ordering::SeqCst)), (0, 0), "{answer}");
    }

    pub(in crate::engine) fn make_job(id: &str, project: &str, actor: &str, state: JobState, host: Option<&str>, cores: u32) -> JobRecord {
        JobRecord {
            job_id: id.to_owned(),
            project: project.to_owned(),
            repo: "repo".to_owned(),
            submitted_by: actor.to_owned(),
            command: vec!["true".to_owned()],
            workdir: None,
            env: BTreeMap::new(),
            state,
            min_cores: cores.max(1),
            max_cores: cores.max(1),
            allocated_cores: if host.is_some() { cores } else { 0 },
            pin_host: None,
            strict: false,
            exclude_hosts: Vec::new(),
            land_priority: false,
            priority: crate::DEFAULT_JOB_PRIORITY.to_owned(),
            scratch_bytes: 0,
            assigned_host: host.map(str::to_owned),
            current_attempt_id: host.map(|_| format!("att-{id}")),
            attempt_count: if host.is_some() { 1 } else { 0 },
            exit_code: if state.is_terminal() { Some(0) } else { None },
            log_path: None,
            artifacts: Vec::new(),
            created_ms: 1_000,
            queued_ms: 1_000,
            deadline_ms: None,
            timeout_secs: 60,
            requeue_count: 0,
            reserved_cpus: Vec::new(),
            updated_ms: 1_000,
            finished_ms: if state.is_terminal() { Some(2_000) } else { None },
            displaced_by: None,
            expected_wall_ms: None,
            revision: 1,
            extra: BTreeMap::new(),
        }
    }

    pub(in crate::engine) fn make_node(host: &str, total_cores: u32) -> NodeRecord {
        NodeRecord {
            host: host.to_owned(),
            total_cores,
            status: NodeStatus::Online,
            pinned_project: None,
            maintenance_reason: None,
            down_reason: None,
            labels: BTreeMap::new(),
            last_seen_ms: now_ms(),
            disk_total_bytes: 100 * crate::BYTES_PER_GIB,
            disk_used_bytes: 10 * crate::BYTES_PER_GIB,
            memory_total_bytes: 64 * crate::BYTES_PER_GIB,
            memory_available_bytes: 48 * crate::BYTES_PER_GIB,
            memory_slice_max_bytes: None,
            tmp_tmpfs_mb: None,
            gc_runs: 0,
            measured_load_1m: None,
            measured_speed_milli: None,
            catalog_speed_milli: None,
            measured_idle_pct: None,
            cpu_pressure_some_pct: None,
            measured_wall_ratio: None,
            measured_at_ms: None,
            sibling_max_cpu_weight: None,
            fab_slice_cpu_weight: None,
            executor: Some("local".to_owned()),
            io_pressure_full_pct: None,
            memory_pressure_full_pct: None,
            stall_source: None,
            extra: BTreeMap::new(),
        }
    }

    pub(in crate::engine) fn test_config(tag: &str) -> FabConfig {
        FabConfig {
            data_dir: std::env::temp_dir().join(format!("fleetd-fab-active-idx-{tag}-{}", std::process::id())),
            client_lost_grace_s: 1,
            ..FabConfig::default()
        }
    }

    fn live_ids_set(engine: &JobEngine, snap: &StoreSnapshot) -> BTreeSet<String> {
        engine.live_job_ids(snap).iter(snap).map(|j| j.job_id.clone()).collect()
    }

    fn full_live_ids_set(snap: &StoreSnapshot) -> BTreeSet<String> {
        snap.jobs.values().filter(|j| j.state.is_live()).map(|j| j.job_id.clone()).collect()
    }

    fn index_refreshes(engine: &JobEngine) -> usize {
        engine.active_jobs.lock().unwrap().refreshes
    }

    fn reset_visits(engine: &JobEngine) {
        engine.active_jobs.lock().unwrap().visits.store(0, Ordering::Relaxed);
    }

    fn read_visits(engine: &JobEngine) -> usize {
        engine.active_jobs.lock().unwrap().visits.load(Ordering::Relaxed)
    }

    #[test]
    fn active_job_ids_stays_synchronized_across_lifecycle_and_reload() {
        let mut snap = StoreSnapshot::new("dom", 1, "inst".to_owned());
        snap.audit_head_hash = ZERO_HASH.to_owned();
        snap.jobs.insert("done-ok".into(), make_job("done-ok", "p1", "alice", JobState::Succeeded, Some("n1"), 4));
        snap.jobs.insert("done-fail".into(), make_job("done-fail", "p1", "alice", JobState::Failed, Some("n1"), 4));
        snap.jobs.insert("done-cancel".into(), make_job("done-cancel", "p1", "alice", JobState::Cancelled, None, 2));
        snap.jobs.insert("boot-live".into(), make_job("boot-live", "p1", "alice", JobState::Accepted, None, 2));

        let fail_commit = Arc::new(AtomicBool::new(false));
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::clone(&fail_commit)))));
        let engine = JobEngine::new(test_config("lifecycle"), Arc::clone(&store), Arc::new(NoopExecutor));

        // 1. Boot initialization matches live subset with zero refreshes.
        {
            let guard = store.lock().unwrap();
            assert_eq!(live_ids_set(&engine, guard.snapshot()), BTreeSet::from(["boot-live".to_owned()]));
            assert_eq!(index_refreshes(&engine), 0);
        }

        // 2. Full lifecycle: insert -> ACCEPTED -> DISPATCHED (starting) -> RUNNING -> CANCEL_REQUESTED -> SUCCEEDED.
        for (state, expect_present) in [
            (JobState::Accepted, true),
            (JobState::Dispatched, true),
            (JobState::Running, true),
            (JobState::CancelRequested, true),
            (JobState::Succeeded, false),
        ] {
            let mut guard = store.lock().unwrap();
            let inserted = if !guard.snapshot().jobs.contains_key("j-life") {
                guard.snapshot_mut().jobs.insert("j-life".into(), make_job("j-life", "p1", "bob", state, None, 2)).is_none()
            } else {
                guard.snapshot_mut().jobs.get_mut("j-life").unwrap().state = state;
                false
            };
            engine.sync_active_job(guard.snapshot(), "j-life", inserted);
            engine.commit_store(guard.as_mut()).unwrap();
            let got = live_ids_set(&engine, guard.snapshot());
            assert_eq!(got.contains("j-life"), expect_present, "state={state:?}");
            assert_eq!(got, full_live_ids_set(guard.snapshot()), "parity at state={state:?}");
            assert_eq!(index_refreshes(&engine), 0);
        }

        // 3. Transitions to FAILED and CANCELLED remove from active_job_ids; UNKNOWN -> ACCEPTED stays active.
        for (id, terminal) in [("j-fail", JobState::Failed), ("j-cancel", JobState::Cancelled)] {
            let mut guard = store.lock().unwrap();
            let was_new = guard.snapshot_mut().jobs.insert(id.into(), make_job(id, "p1", "bob", JobState::Unknown, None, 2)).is_none();
            engine.sync_active_job(guard.snapshot(), id, was_new);
            assert!(live_ids_set(&engine, guard.snapshot()).contains(id));

            guard.snapshot_mut().jobs.get_mut(id).unwrap().state = JobState::Accepted;
            engine.sync_active_job(guard.snapshot(), id, false);
            assert!(live_ids_set(&engine, guard.snapshot()).contains(id));

            guard.snapshot_mut().jobs.get_mut(id).unwrap().state = terminal;
            engine.sync_active_job(guard.snapshot(), id, false);
            engine.commit_store(guard.as_mut()).unwrap();
            assert!(!live_ids_set(&engine, guard.snapshot()).contains(id));
            assert_eq!(live_ids_set(&engine, guard.snapshot()), full_live_ids_set(guard.snapshot()));
        }

        // 4. Commit rollback marks dirty and next read resyncs cleanly.
        {
            let mut guard = store.lock().unwrap();
            guard.snapshot_mut().jobs.get_mut("boot-live").unwrap().state = JobState::Cancelled;
            engine.sync_active_job(guard.snapshot(), "boot-live", false);
            assert!(!engine.active_jobs.lock().unwrap().ids.contains("boot-live"));
            fail_commit.store(true, Ordering::SeqCst);
            assert!(engine.commit_store(guard.as_mut()).is_err());
            let got = live_ids_set(&engine, guard.snapshot());
            assert_eq!(got, full_live_ids_set(guard.snapshot()));
            assert!(got.contains("boot-live"));
            assert_eq!(index_refreshes(&engine), 1);
        }

        // 5. External direct snap.jobs.insert is detected in O(1) via len mismatch and resynced.
        {
            let mut guard = store.lock().unwrap();
            guard.snapshot_mut().jobs.insert("ext-live".into(), make_job("ext-live", "p2", "carol", JobState::Running, Some("n1"), 4));
            let got = live_ids_set(&engine, guard.snapshot());
            assert_eq!(got, full_live_ids_set(guard.snapshot()));
            assert!(got.contains("ext-live"));
            assert_eq!(index_refreshes(&engine), 2);
        }

        // 6. Reloading a fresh JobEngine from the snapshot populates the exact live set.
        let reloaded = JobEngine::new(test_config("reload"), Arc::clone(&store), Arc::new(NoopExecutor));
        let guard = store.lock().unwrap();
        assert_eq!(live_ids_set(&reloaded, guard.snapshot()), full_live_ids_set(guard.snapshot()));
        assert_eq!(index_refreshes(&reloaded), 0);
    }

    /// Work fab sent back stands in line where it stood, and people read all it waited, its run left out; an overrun is the job's own and
    /// stands behind what waits already. Its last entry to the queue is still what the patiences count from.
    #[test]
    fn a_yielded_job_keeps_its_place_in_line_and_an_overrun_loses_it() {
        let now = now_ms();
        let (first, second, back) = (now - 3_600_000, now - 1_800_000, now - 60_000);
        let run = |own: bool| {
            let mut snap = StoreSnapshot::new("dom", 1, "inst".to_owned());
            snap.audit_head_hash = ZERO_HASH.to_owned();
            for host in ["node-a", "node-b"] { snap.nodes.insert(host.into(), make_node(host, 16)); }
            let mut early = make_job("early", "p", "alice", JobState::Running, Some("node-a"), 4);
            (early.created_ms, early.queued_ms, early.current_attempt_id, early.attempt_count) = (first, first, Some("att-1".into()), 1);
            early.extra.insert(crate::store::STARTED_WAITED_KEY.into(), json!(600_000));
            let mut late = make_job("late", "p", "alice", JobState::Accepted, None, 4);
            (late.created_ms, late.queued_ms) = (second, second);
            if !own { early.extra.insert(crate::reserves::YIELD_KEY.into(), json!({ "attempt": "att-1", "why": "a land gate waits" })); }
            snap.jobs.insert("early".into(), early.clone());
            snap.jobs.insert("late".into(), late);
            let config = test_config("line-since");
            let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap.clone(), Arc::new(AtomicBool::new(false))))));
            let engine = JobEngine::new(config.clone(), store, Arc::new(NoopExecutor));
            let req = engine.execution_request(&snap, &early, "att-1".into(), "node-a".into(), 4, None, LinkBounds::default());
            let out = ExecutionOutput { exit_code: -1, log_path: String::new(), cancelled: !own, overrun: own, reserved_cpus: Vec::new(), cpu_s: None };
            let sent_back = if own { JobEngine::try_overrun_requeue(&mut snap, &req, &out, &NoopExecutor, &config, back) }
                else { JobEngine::try_yield_requeue(&mut snap, &req, &out, &config, back) };
            assert!(sent_back, "own {own}: back in the queue");
            let (early, late) = (&snap.jobs["early"], &snap.jobs["late"]);
            assert_eq!((early.queued_ms, early.entered_ms()), (back, back), "own {own}: the patiences start again");
            let waited = crate::server::job_doc(early)["queue"]["waited_s"].as_u64().unwrap();
            (engine.dispatch_order(early, 0.0) < engine.dispatch_order(late, 0.0), waited)
        };
        let ((yielded_first, yielded_wait), (overrun_first, overrun_wait)) = (run(false), run(true));
        assert!(yielded_first, "the older job, sent back for a reserve, stands before the younger one");
        assert!((660..760).contains(&yielded_wait), "10 min before its run and one since: {yielded_wait} s");
        assert!(!overrun_first, "a job that used its own wall up does not jump the line");
        assert!((60..160).contains(&overrun_wait), "{overrun_wait} s");
    }

    #[test]
    fn a_round_reads_each_live_jobs_command_once_however_many_wait() {
        let read_with = |waiting: usize| {
            let mut snap = StoreSnapshot::new("dom", 1, "inst".to_owned());
            snap.audit_head_hash = ZERO_HASH.to_owned();
            snap.nodes.insert("node-a".into(), make_node("node-a", 16));
            let mut run = make_job("run", "proj-a", "alice", JobState::Running, Some("node-a"), 16);
            run.command = ["bash", "-c", "make-a-thing"].map(String::from).into();
            snap.jobs.insert("run".into(), run);
            for i in 0..waiting {
                let mut j = make_job(&format!("wait-{i:02}"), "proj-b", "bob", JobState::Accepted, None, 16);
                j.command = ["bash", "-c", "make-another"].map(String::from).into();
                j.min_cores = 16;
                snap.jobs.insert(j.job_id.clone(), j);
            }
            let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
            let engine = JobEngine::new(test_config("commands-read"), Arc::clone(&store), Arc::new(NoopExecutor));
            COMMANDS_READ.with(|n| n.set(0));
            engine.dispatch_queued().unwrap();
            let first = COMMANDS_READ.with(std::cell::Cell::get);
            engine.dispatch_queued().unwrap();
            assert_eq!(store.lock().unwrap().snapshot().jobs.values().filter(|j| j.state == JobState::Accepted).count(), waiting, "the node is full");
            (first, COMMANDS_READ.with(std::cell::Cell::get) - first)
        };
        for waiting in [3usize, 30] {
            let (first, second) = read_with(waiting);
            assert!((waiting..=waiting + 1).contains(&first), "{waiting} waiting: {first} commands read in the first round");
            assert_eq!(second, 0, "{waiting} waiting: a later round reads none again");
        }
    }

    #[test]
    fn dispatch_reap_and_research_cap_inspect_only_active_jobs_with_5000_finished() {
        let mut snap = StoreSnapshot::new("dom", 1, "inst".to_owned());
        snap.audit_head_hash = ZERO_HASH.to_owned();
        snap.nodes.insert("node-a".into(), make_node("node-a", 16));

        // 5,000 terminal jobs across all terminal states, some with custody=attached.
        for i in 0..5_000usize {
            let state = match i % 3 {
                0 => JobState::Succeeded,
                1 => JobState::Failed,
                _ => JobState::Cancelled,
            };
            let id = format!("fin-{i:05}");
            let mut job = make_job(&id, "proj-a", "alice", state, Some("node-a"), 4);
            job.extra.insert("custody".into(), json!("attached"));
            snap.jobs.insert(id, job);
        }

        // 5 active jobs: 3 Running (one attached + expired for reap_client_lost), 1 Dispatched, 1 Accepted.
        let run1 = make_job("live-01-run", "proj-a", "alice", JobState::Running, Some("node-a"), 4);
        let run2 = make_job("live-02-run", "proj-a", "bob", JobState::Running, Some("node-a"), 4);
        let disp = make_job("live-03-disp", "proj-b", "alice", JobState::Dispatched, Some("node-a"), 2);
        let mut acc_pinned = make_job("live-04-acc", "proj-c", "carol", JobState::Accepted, None, 2);
        acc_pinned.pin_host = Some("missing-node".into());
        acc_pinned.strict = true;
        acc_pinned.extra.insert("strict_reason".into(), json!("unit test pin"));
        let mut acc_lost = make_job("live-05-lost", "proj-d", "dave", JobState::Running, None, 2);
        acc_lost.extra.insert("custody".into(), json!("attached"));
        acc_lost.created_ms = 1_000;

        for j in [run1, run2, disp, acc_pinned, acc_lost] {
            snap.jobs.insert(j.job_id.clone(), j);
        }

        let mut cfg = test_config("scale5000");
        cfg.dispatch_caps.max_inflight_per_project = 2;
        cfg.dispatch_caps.max_inflight_per_caller = 2;
        cfg.client_lost_grace_s = 1;
        cfg.client_keep_kinds = Vec::new();

        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
        let mut engine = JobEngine::new(cfg, Arc::clone(&store), Arc::new(NoopExecutor));
        // Backdate started_at_ms so live-05-lost is immediately past client_lost_grace_s (1s).
        engine.started_at_ms = 1_000;

        assert_eq!(index_refreshes(&engine), 0);
        assert_eq!(engine.active_jobs.lock().unwrap().ids.len(), 5);

        // 1. research_cap_snapshot: inspects ONLY the 5 active jobs and matches full-scan parity.
        {
            let guard = store.lock().unwrap();
            let snap = guard.snapshot();
            reset_visits(&engine);
            let capped = engine.research_cap_snapshot(snap);
            assert_eq!(read_visits(&engine), 5, "research_cap_snapshot must inspect only the 5 active jobs");
            assert_eq!(index_refreshes(&engine), 0);

            // Parity check against brute-force full scan.
            let probe_proj_a = make_job("probe-a", "proj-a", "eve", JobState::Accepted, None, 1);
            let probe_alice = make_job("probe-alice", "proj-z", "alice", JobState::Accepted, None, 1);
            let probe_free = make_job("probe-free", "proj-z", "eve", JobState::Accepted, None, 1);
            assert!(capped(&probe_proj_a), "proj-a has 2 inflight live jobs (cap 2)");
            assert!(capped(&probe_alice), "alice has 2 inflight live jobs (cap 2)");
            assert!(!capped(&probe_free), "proj-z/eve has 0 inflight live jobs");

            // used_cores_on_host_live exact parity with JobEngine::used_cores_on_host.
            reset_visits(&engine);
            let fast = engine.used_cores_on_host_live(snap, "node-a");
            assert_eq!(read_visits(&engine), 5, "used_cores_on_host_live must inspect only 5 active jobs");
            let full = JobEngine::used_cores_on_host(guard.as_ref(), "node-a");
            assert_eq!(fast, full);
            assert_eq!(fast.0, 10);
        }

        // silence_watchdog_due acquires the store lock itself and inspects at most 5 active jobs.
        reset_visits(&engine);
        assert!(engine.silence_watchdog_due(now_ms(), 0));
        assert!(read_visits(&engine) <= 5, "silence_watchdog_due must inspect <= 5 active jobs");

        // 2. run_grant_release_round: O(active), zero refreshes.
        reset_visits(&engine);
        let now_s = now_ms() as f64 / 1000.0;
        let _ = engine.run_grant_release_round(now_s, now_s).expect("grant release round");
        assert_eq!(index_refreshes(&engine), 0);
        assert!(read_visits(&engine) <= 25, "grant release round visits={}, expected O(active)", read_visits(&engine));

        // 3. dispatch_queued (place_queued): evaluates queued jobs with O(active) scans, never 5,000.
        reset_visits(&engine);
        let _ = engine.dispatch_queued().expect("dispatch_queued");
        assert_eq!(index_refreshes(&engine), 0);
        assert!(read_visits(&engine) < 200, "dispatch_queued visits={}, expected O(active) << 5000", read_visits(&engine));

        // 4. reap_client_lost: inspects ONLY the 5 active jobs, reaps live-05-lost, and removes it from active_jobs.
        reset_visits(&engine);
        let reaped = engine.reap_client_lost().expect("reap_client_lost");
        assert_eq!(reaped, vec!["live-05-lost".to_owned()]);
        assert_eq!(read_visits(&engine), 5, "reap_client_lost must inspect only the 5 active jobs");
        assert_eq!(index_refreshes(&engine), 0);

        let guard = store.lock().unwrap();
        assert_eq!(guard.snapshot().jobs["live-05-lost"].state, JobState::Cancelled);
        assert_eq!(engine.active_jobs.lock().unwrap().ids.len(), 4);
        assert_eq!(live_ids_set(&engine, guard.snapshot()), full_live_ids_set(guard.snapshot()));
    }
}

#[cfg(test)]
mod overflow_spill_tests {
    use super::overflow_spill;

    #[test]
    fn a_slow_or_stale_overflow_volume_takes_no_new_room_and_a_healthy_one_does() {
        use super::{overflow_health, OverflowBars};
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("fab-overflow-health-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sync.json");
        let now_ms = 1_800_000_000_000u64;
        let now_s = now_ms / 1000;
        // node-a's root went to p50 99 ms; node-b reads 2-4 ms with one spike; node-c's reading is an hour old; node-d's
        // carries no time at all (the readings before the stamp).
        std::fs::write(&file, json!({
            "node-a:/": { "samples": [2.0, 3.0, 99.0, 120.0, 583.0], "at": now_s - 60 },
            "node-b:/": { "samples": [2.0, 59.0, 3.1, 4.0], "at": now_s - 60 },
            "node-c:/": { "samples": [1.0, 1.0, 1.0], "at": now_s - 3600 },
            "node-d:/": { "samples": [1.0, 1.0, 1.0] },
        }).to_string()).unwrap();
        let bars = OverflowBars { fsync_ms: 20.0, io_full_pct: 20.0, file: file.to_string_lossy().into_owned(), max_age_s: 900, io_max_age_ms: 60_000 };
        let work = json!({ "size_bytes": 1, "avail_bytes": 1, "dev": 2066, "mount": "/" });
        let calm = json!({ "pct": 1.5, "at_ms": now_ms - 1000 });
        let judge = |host: &str, work: &serde_json::Value, io: Option<&serde_json::Value>| overflow_health(&bars, host, Some(work), io, now_ms);

        assert_eq!(judge("node-b", &work, Some(&calm)), Ok(()), "a healthy volume takes the room; one spike is no p50");
        let slow = judge("node-a", &work, Some(&calm)).unwrap_err();
        assert!(slow.contains("p50 over its last 3 samples (node-a:/) is 120 ms, past placement.overflow_max_fsync_ms 20"), "{slow}");
        let stale = judge("node-c", &work, Some(&calm)).unwrap_err();
        assert!(stale.contains("is stale: taken 3600 s ago, past placement.overflow_health_max_age_s 900"), "{stale}");
        let unstamped = judge("node-d", &work, Some(&calm)).unwrap_err();
        assert!(unstamped.contains("says no time it was taken"), "{unstamped}");
        let none = judge("node-e", &work, Some(&calm)).unwrap_err();
        assert!(none.contains("holds no 4 KiB + fsync reading of node-e:/"), "{none}");
        // The node-wide I/O stall: past its bar, stale, or unread, no new room either way.
        let busy = judge("node-b", &work, Some(&json!({ "pct": 32.0, "at_ms": now_ms - 1000 }))).unwrap_err();
        assert!(busy.contains("node-wide I/O full stall avg60 32% is past placement.overflow_max_io_full_pct 20"), "{busy}");
        let old_io = judge("node-b", &work, Some(&json!({ "pct": 1.0, "at_ms": now_ms - 120_000 }))).unwrap_err();
        assert!(old_io.contains("stale (120000 ms old, past reading_max_age_ms 60000)"), "{old_io}");
        assert!(judge("node-b", &work, None).unwrap_err().contains("node-wide I/O full stall is unread"));
        // A volume whose mount point no probe named has no reading, and neither has one whose readings file is not there.
        let no_mount = json!({ "size_bytes": 1, "avail_bytes": 1, "dev": 2066 });
        assert!(judge("node-b", &no_mount, Some(&calm)).unwrap_err().contains("its mount point is unread"));
        let gone = OverflowBars { file: dir.join("gone.json").to_string_lossy().into_owned(), ..bars.clone() };
        assert!(overflow_health(&gone, "node-b", Some(&work), Some(&calm), now_ms).unwrap_err().contains("gone.json does not read"));
        // No file set, as shipped: space alone decides, whatever else is slow or unread.
        let unset = OverflowBars { file: String::new(), ..bars.clone() };
        assert_eq!(overflow_health(&unset, "node-a", Some(&work), Some(&json!({ "pct": 90.0, "at_ms": now_ms })), now_ms), Ok(()));
        assert_eq!(overflow_health(&unset, "node-e", None, None, now_ms), Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The policy file outlives the nodes it names: fabd says so (daemon.rs stray_overflow_keeps).
    #[test]
    fn a_keep_for_a_node_that_is_not_there_is_named() {
        let nodes = std::collections::BTreeMap::from([("node-a".to_owned(), ())]);
        let said = super::overflow_keeps_strays(&serde_json::json!(["node-a=50", "node-gone=50"]), &nodes).unwrap();
        assert!(said.contains("no node is named node-gone (nodes: node-a)"), "{said}");
        assert_eq!(super::overflow_keeps_strays(&serde_json::json!(["node-a=50"]), &nodes), None);
    }

    #[test]
    fn the_overflow_takes_only_an_ask_the_hot_tier_cannot_hold_and_it_can() {
        let gib = 1u64 << 30;
        // The hot tier refused it with its keep still free, and the volume holds the job, its claims and the keep: spilled.
        assert!(overflow_spill(true, 40 * gib, 9 * gib, 65 * gib, Some(112 * gib)));
        assert!(overflow_spill(true, 9 * gib, 9 * gib, 112 * gib, Some(112 * gib)));
        // The volume alone must hold it: one byte short is short.
        assert!(!overflow_spill(true, 40 * gib, 9 * gib, 112 * gib + 1, Some(112 * gib)));
        // A hot store under its keep is short for what lives there: never spilled, whatever the volume holds.
        assert!(!overflow_spill(true, 9 * gib - 1, 9 * gib, gib, Some(10_000 * gib)));
        // Off, or unread: judged on the hot tier alone.
        assert!(!overflow_spill(false, 40 * gib, 9 * gib, gib, Some(10_000 * gib)));
        assert!(!overflow_spill(true, 40 * gib, 9 * gib, gib, None));
    }

    #[test]
    fn a_spilled_gate_charges_the_refill_of_a_trimmed_slot_before_it_can_lease_in_place() {
        use super::{active_job_index_tests::*, *};
        let gib = 1u64 << 30;
        let mut gate = make_job("gate", "p", "builder", JobState::Running, Some("n"), 1);
        gate.land_priority = true;
        gate.extra.insert("compiler_use".into(), json!("rust"));
        gate.scratch_bytes = 23 * gib;
        let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
        snap.jobs.insert(gate.job_id.clone(), gate.clone());
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
        let engine = JobEngine::new(test_config("spill-refill"), Arc::clone(&store), Arc::new(NoopExecutor));
        let key = JobEngine::slot_key(&gate);
        engine.scratch_book.lock().unwrap().learn(key.clone(), Sample {
            job_id: "previous".into(), memory_bytes: None, memory_sampled: false, scratch_bytes: Some(23 * gib), scratch_peak: false,
            compiler_use: Some(CompilerUse::Rust), scratch_target: Some(ScratchTarget::LeasedSlot), unmetered: false,
            tmp: None, slot_use: Some(compiler_use::SlotUse { host: "n".into(), index: 0, room_bytes: Some(3 * gib),
                lease_bytes: Some(19 * gib), exit_bytes: Some(20 * gib), kept: true, at_ms: 1000 }), host: "n".into(), land: true, cargo: None,
        });
        // Its last warm build grew 1 GiB, but a trim left 5 GiB of the 20 GiB target.
        let idle = compiler_use::IdleSlots { at_ms: 2000, bytes: BTreeMap::from([(0, 5 * gib)]) };
        let slot = engine.scratch_book.lock().unwrap().scratch_need_on(&key, "n", &[0], 0, gate.scratch_bytes, 2000, 3000, 0, Some(&idle)).unwrap();
        assert_eq!(slot.need, 18 * gib);
        let mut guard = store.lock().unwrap();
        let choose = |spare| engine.spill_target(guard.snapshot(), &gate, "n", Some(spare), Some(&slot));
        assert!(matches!(choose(15 * gib - 1), SpillTarget::Overflow { .. }), "one byte short: {:?}", choose(15 * gib - 1));
        let arm = choose(15 * gib);
        assert!(matches!(arm, SpillTarget::InPlace { hot_bytes, .. } if hot_bytes == 15 * gib));
        assert_eq!(arm.runner_word(), Some(format!("in_place {DEFAULT_SPILL_WARM_WAIT_S} {}", 5 * gib)));
        ScratchVolume::stamp(guard.snapshot_mut().jobs.get_mut("gate").unwrap(), "att-gate", Some(arm));
        assert_eq!(engine.disk_claims_on_host(guard.as_ref(), "n").0, 15 * gib, "the next placement sees the refill, not the room");

        // An ordinary job of the same kind, with no reading of any idle slot: a slot
        // at least half full may be taken in place while the hot store holds the other half, and that half is charged there.
        let plain = JobRecord { land_priority: false, ..gate.clone() };
        guard.snapshot_mut().settings.insert(SPILL_IDLE_WARM.into(), json!(true));
        let word = |spare| engine.spill_target(guard.snapshot(), &plain, "n", spare, None).runner_word();
        assert_eq!(word(Some(10 * gib)), Some(format!("idle {}", 10 * gib)));
        assert_eq!(word(Some(10 * gib - 1)).as_deref(), Some("idle 0"), "one byte short: only a slot on the overflow volume");
        assert_eq!(word(None).as_deref(), Some("idle 0"), "a hot store in deficit");
        let arm = engine.spill_target(guard.snapshot(), &plain, "n", Some(10 * gib), None);
        ScratchVolume::stamp(guard.snapshot_mut().jobs.get_mut("gate").unwrap(), "att-gate", Some(arm));
        assert_eq!(engine.disk_claims_on_host(guard.as_ref(), "n").0, 10 * gib);
    }

    /// The arm a spilled attempt's target takes reads back as placement stamped it, and the runner hears only a warm one.
    #[test]
    fn a_spill_target_reads_back_as_stamped_and_tells_the_runner_only_a_warm_arm() {
        use super::SpillTarget;
        for t in [SpillTarget::Cold, SpillTarget::InPlace { hot_bytes: 7 << 30, wait_s: 300, held: 3 << 30 }, SpillTarget::Overflow { wait_s: 9 }, SpillTarget::Idle { hot_bytes: 2 << 30, held: 1 << 30 }] {
            assert_eq!(SpillTarget::read(&t.doc()), t);
        }
        // A stamp from before the arms ran cold, as it did then.
        assert_eq!(SpillTarget::read(&serde_json::json!({ "attempt": "att_a", "volume": "overflow" })), SpillTarget::Cold);
        assert_eq!(SpillTarget::Cold.runner_word(), None);
        assert_eq!(SpillTarget::InPlace { hot_bytes: 1, wait_s: 300, held: 2 }.runner_word().as_deref(), Some("in_place 300 2"));
        assert_eq!(SpillTarget::Overflow { wait_s: 9 }.runner_word().as_deref(), Some("overflow 9"));
    }

    #[test]
    fn a_spilled_gate_never_leases_in_place_on_an_overcommitted_hot_store_or_into_a_pin_hold() {
        use super::{active_job_index_tests::*, *};
        let gib = 1u64 << 30;
        let now = now_ms();
        let make_env = |tag: &str, disk_used_gib: u64, hot_claimer_gib: u64| {
            let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
            snap.settings.insert(DISK_OVERFLOW.into(), json!(true));
            snap.settings.insert(DISK_OVERFLOW_KEEP_GB.into(), json!(50));
            let mut node = make_node("n", 16);
            node.disk_total_bytes = 100 * gib;
            node.disk_used_bytes = disk_used_gib * gib;
            node.extra.insert(crate::probe::WORK_DISK_KEY.into(), json!({ "size_bytes": 1000 * gib, "avail_bytes": 500 * gib, "dev": 2066, "mount": "/" }));
            snap.nodes.insert("n".into(), node);
            if hot_claimer_gib > 0 {
                let mut other = make_job("other", "p", "root", JobState::Running, Some("n"), 2);
                other.scratch_bytes = hot_claimer_gib * gib;
                snap.jobs.insert(other.job_id.clone(), other);
            }
            let mut gate = make_job("gate", "p", "root", JobState::Accepted, None, 2);
            gate.land_priority = true;
            gate.extra.insert("compiler_use".into(), json!("rust"));
            gate.scratch_bytes = 23 * gib;
            snap.jobs.insert(gate.job_id.clone(), gate.clone());
            let mut cfg = test_config(tag);
            cfg.node_min_free_gb = 10;
            cfg.disk_policy.min_free_gb = 10;
            cfg.disk_policy.admission_reserve_bytes = 0;
            let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
            let engine = JobEngine::new(cfg, Arc::clone(&store), Arc::new(NoopExecutor));
            (engine, store, gate)
        };

        // Case (a): Hot store has 15 GiB free (>= 10 GiB keep so spill is admitted), but 20 GiB of live hot claims
        // (15 GiB deficit!). Even with 0 growth and a full 20 GiB slot, saturating_sub must not mask deficit as 0 spare.
        let (engine, store, gate) = make_env("overcommit-hot", 85, 20);
        let key = JobEngine::slot_key(&gate);
        engine.scratch_book.lock().unwrap().learn(key.clone(), Sample {
            job_id: "prev".into(), memory_bytes: None, memory_sampled: false, scratch_bytes: Some(23 * gib), scratch_peak: false,
            compiler_use: Some(CompilerUse::Rust), scratch_target: Some(ScratchTarget::LeasedSlot), unmetered: false,
            tmp: None, slot_use: Some(compiler_use::SlotUse { host: "n".into(), index: 0, room_bytes: Some(3 * gib),
                lease_bytes: Some(20 * gib), exit_bytes: Some(20 * gib), kept: true, at_ms: now }), host: "n".into(), land: true, cargo: None,
        });
        let idle = compiler_use::IdleSlots { at_ms: now, bytes: BTreeMap::from([(0, 20 * gib)]) };
        let slot = engine.scratch_book.lock().unwrap().scratch_need_on(&key, "n", &[0], 0, gate.scratch_bytes, now, 3_600_000, 0, Some(&idle)).unwrap();
        let guard = store.lock().unwrap();
        let node = guard.snapshot().nodes["n"].clone();
        let by_host = BTreeMap::from([("n".to_owned(), slot)]);
        let mut needs = PlacementNeeds::from_scratch(gate.scratch_bytes, false);
        needs.exclude_key = "gate";
        needs.land_work = true;
        needs.scratch_by_host = Some(&by_host);
        let fit = engine.evaluate_node_with_needs(guard.as_ref(), &node, "root", 2, 2, true, "p0", needs).expect("spills to overflow");
        assert!(fit.spill.is_some());
        let arm = engine.spill_target(guard.snapshot(), &gate, "n", fit.hot_spare, Some(&slot));
        assert!(matches!(arm, SpillTarget::Overflow { .. }), "overcommitted hot store must never lease InPlace even at 0 growth: {arm:?}");
        drop(guard);

        // Case (b): Hot store has 30 GiB free (20 GiB above keep), 0 live claims, but a higher-priority pinned job holds
        // 18 GiB of hot disk (leaving only 2 GiB spare). Refill is 5 GiB > 2 GiB, so it must not eat into pin_hold.
        let (engine, store, gate) = make_env("pin-hold-hot", 70, 0);
        let key = JobEngine::slot_key(&gate);
        engine.scratch_book.lock().unwrap().learn(key.clone(), Sample {
            job_id: "prev".into(), memory_bytes: None, memory_sampled: false, scratch_bytes: Some(23 * gib), scratch_peak: false,
            compiler_use: Some(CompilerUse::Rust), scratch_target: Some(ScratchTarget::LeasedSlot), unmetered: false,
            tmp: None, slot_use: Some(compiler_use::SlotUse { host: "n".into(), index: 0, room_bytes: Some(3 * gib),
                lease_bytes: Some(19 * gib), exit_bytes: Some(20 * gib), kept: true, at_ms: now }), host: "n".into(), land: true, cargo: None,
        });
        let idle = compiler_use::IdleSlots { at_ms: now, bytes: BTreeMap::from([(0, 15 * gib)]) };
        let slot = engine.scratch_book.lock().unwrap().scratch_need_on(&key, "n", &[0], 0, gate.scratch_bytes, now, 3_600_000, 0, Some(&idle)).unwrap();
        let guard = store.lock().unwrap();
        let node = guard.snapshot().nodes["n"].clone();
        let by_host = BTreeMap::from([("n".to_owned(), slot)]);
        let pin = PinHold { job: "pinned_hi".into(), waited_s: 60, patience_s: 30, pins: 1, cores: 0, disk: 18 * gib, asks: Vec::new() };
        let mut needs = PlacementNeeds::from_scratch(gate.scratch_bytes, false);
        needs.exclude_key = "gate";
        needs.land_work = true;
        needs.scratch_by_host = Some(&by_host);
        needs.pin = PinSide::Beside(&pin);
        let fit = engine.evaluate_node_with_needs(guard.as_ref(), &node, "root", 2, 2, true, "p0", needs).expect("spills to overflow");
        assert!(fit.spill.is_some());
        let arm = engine.spill_target(guard.snapshot(), &gate, "n", fit.hot_spare, Some(&slot));
        assert!(matches!(arm, SpillTarget::Overflow { .. }), "must not eat into pinned job's held hot disk: {arm:?}");
    }

    #[test]
    fn overflow_volume_claims_never_credit_hot_store_slot_now_and_hot_share_rises_on_slot_shrink() {
        use super::{active_job_index_tests::*, *};
        let gib = 1u64 << 30;
        let now = now_ms();
        let mut gate = make_job("gate", "p", "root", JobState::Running, Some("n"), 2);
        gate.land_priority = true;
        gate.current_attempt_id = Some("att-gate".into());
        gate.extra.insert("compiler_use".into(), json!("rust"));
        gate.scratch_bytes = 23 * gib;
        ScratchVolume::stamp(&mut gate, "att-gate", Some(SpillTarget::InPlace { hot_bytes: 5 * gib, wait_s: 300, held: 15 * gib }));
        let terms = compiler_use::SlotTerms { room: 3 * gib, growth: gib, full: 20 * gib };
        gate.extra.insert(SLOT_LEASE_KEY.into(), json!(SlotLease {
            attempt: "att-gate".into(), lease_bytes: 15 * gib, terms, cold: 23 * gib, ask: 0, no_terms: false,
        }));
        // Overflow room has written 0 bytes so far, before the probe df_at.
        gate.extra.insert("disk_reading".into(), json!(DiskReading {
            attempt: "att-gate".into(), at_ms: now - 5_000, received_ms: Some(now - 4_000),
            obs: DiskObservation { room_bytes: 0, target_bytes: Some(20 * gib), age_s: 5, target_kind: "slot".into(), lease_bytes: Some(15 * gib), target: Some("/hot/target/p-r".into()) },
            before: None,
        }));

        let mut node = make_node("n", 16);
        let (tot, used) = (node.disk_total_bytes, node.disk_used_bytes);
        node.extra.insert(crate::probe::SLOT_NOW_KEY.into(), json!({
            "at_ms": now - 1_000, "total_bytes": tot, "used_bytes": used, "slots": { "att-gate": 20 * gib },
        }));
        let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
        snap.nodes.insert("n".into(), node);
        snap.jobs.insert(gate.job_id.clone(), gate.clone());
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
        let engine = JobEngine::new(test_config("spill-claims"), Arc::clone(&store), Arc::new(NoopExecutor));
        // Seed kind_p90(LeasedSlot) = 20 GiB so unpaid_disk's p90 branch runs.
        let key = JobEngine::kind_key(&gate);
        engine.scratch_book.lock().unwrap().learn(key, Sample {
            job_id: "prev".into(), memory_bytes: None, memory_sampled: false, scratch_bytes: Some(20 * gib), scratch_peak: false,
            compiler_use: Some(CompilerUse::Rust), scratch_target: Some(ScratchTarget::LeasedSlot), unmetered: false,
            slot_use: None, tmp: None, host: "n".into(), land: true, cargo: None,
        });

        let guard = store.lock().unwrap();
        // (a) Overflow volume claim must NOT subtract hot-store slot_now (20 GiB) from p90 (20 GiB).
        let (ovf_claim, _, _) = engine.disk_claims_summary(guard.as_ref(), "n", "", now, ScratchVolume::Overflow);
        assert!(ovf_claim >= 20 * gib, "hot-store slot_now must not zero out overflow volume claim: got {ovf_claim}");
        drop(guard);

        // (b) When the running InPlace job shrinks its leased hot slot from 15 GiB down to 5 GiB, hot-store claim must rise
        // from static 5 GiB to 15 GiB so concurrent placements cannot steal the refill space.
        store.lock().unwrap().snapshot_mut().nodes.get_mut("n").unwrap().extra.insert(
            crate::probe::SLOT_NOW_KEY.into(), json!({ "at_ms": now - 1_000, "total_bytes": tot, "used_bytes": used, "slots": { "att-gate": 5 * gib } }),
        );
        let guard = store.lock().unwrap();
        let (hot_claim, _) = engine.disk_claims_on_host(guard.as_ref(), "n");
        assert!(hot_claim >= 15 * gib, "shrunk hot slot must raise InPlace hot claim to cover refill (15 GiB), got {hot_claim}");
        drop(guard);

        // (c) The slot grows by 12 GiB, past the 5 it was placed on: charged as much again, as a job whose room is there is.
        let grown = json!({ "at_ms": now - 1_000, "total_bytes": tot, "used_bytes": used, "slots": { "att-gate": 27 * gib } });
        store.lock().unwrap().snapshot_mut().nodes.get_mut("n").unwrap().extra.insert(crate::probe::SLOT_NOW_KEY.into(), grown);
        assert_eq!(engine.disk_claims_on_host(store.lock().unwrap().as_ref(), "n").0, 12 * gib);
    }

    /// A key that did not count gives no class; one that nothing could judge gives the class it always gave.
    #[test]
    fn a_land_key_gives_its_class_unless_its_principal_was_refused_it() {
        use super::{JobEngine, LAND_KEY_UNJUDGED, LAND_KEY_UNPROVEN};
        let config = crate::FabConfig::for_dir(std::env::temp_dir());
        for (key, class) in [("push-proof-land-01", "push-proof"), ("keeper-judge-01", "keeper")] {
            let with = |mark: Option<&str>| {
                let mut extra = std::collections::BTreeMap::from([("idempotency_key".to_owned(), serde_json::json!(key))]);
                extra.extend(mark.map(|m| (m.to_owned(), serde_json::json!(true))));
                JobEngine::class_under(&config, false, &extra)
            };
            assert_eq!([with(None), with(Some(LAND_KEY_UNJUDGED)), with(Some(LAND_KEY_UNPROVEN))], [class, class, "bulk"], "{key}");
        }
    }

    #[test]
    fn overflow_health_fails_closed_on_corrupt_or_negative_samples_and_negative_io_stall() {
        use super::{overflow_health, OverflowBars};
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("fab-overflow-health-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sync.json");
        let now_ms = 1_800_000_000_000u64;
        let now_s = now_ms / 1000;
        std::fs::write(&file, json!({
            "node-corrupt:/": { "samples": [1.0, null, "timeout"], "at": now_s - 30 },
            "node-neg:/": { "samples": [-5.0, -1.0, -2.0], "at": now_s - 30 },
            "node-ok:/": { "samples": [1.0, 2.0, 1.5], "at": now_s - 30 },
        }).to_string()).unwrap();
        let bars = OverflowBars { fsync_ms: 20.0, io_full_pct: 20.0, file: file.to_string_lossy().into_owned(), max_age_s: 900, io_max_age_ms: 60_000 };
        let work = json!({ "size_bytes": 1, "avail_bytes": 1, "dev": 2066, "mount": "/" });
        let calm = json!({ "pct": 1.0, "at_ms": now_ms - 1000 });
        assert!(overflow_health(&bars, "node-corrupt", Some(&work), Some(&calm), now_ms).is_err(), "corrupt recent samples must fail closed");
        assert!(overflow_health(&bars, "node-neg", Some(&work), Some(&calm), now_ms).is_err(), "negative fsync samples must fail closed");
        let neg_io = json!({ "pct": -1.0, "at_ms": now_ms - 1000 });
        assert!(overflow_health(&bars, "node-ok", Some(&work), Some(&neg_io), now_ms).is_err(), "negative io_full_pct must fail closed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
