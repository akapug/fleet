
#![forbid(unsafe_code)]

// A unit test that mutates process-wide state (e.g. PATH) runs alone in a child copy of this binary
// (rust/testsupport/alone.rs); declared first so its `alone!()` macro is in scope for every module below.
#[cfg(test)]
#[macro_use]
#[path = "../../../testsupport/alone.rs"]
mod alone;
// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;

/// The duty this crate owns, as PLAN.md names it (the front's ledger and typed refusals read it).
pub const DUTY: &str = "fab: jobs, nodes, placement, execution";

pub mod accepts; mod cache_carry; pub(crate) mod cache_ram; pub(crate) mod claim_pool; pub mod client_cli; pub mod cold_outputs; pub mod compiler_use; pub mod compute_options; pub mod console_follow; pub mod daemon; mod job_feed; mod job_log;
pub mod write_rate;
pub mod door_bridge; pub mod engine; pub mod fabd_node; pub mod fabd_state; pub mod fabtest_trial; pub mod incremental; pub mod job_tmp; pub mod job_view; mod job_top; pub mod jobmeter; pub mod kind_identity; pub mod programs;
pub mod measured_speed;
mod node_defaults;
mod own_cores;
pub mod node_gc;
pub mod node_gc_classes;
pub mod event_ledger; pub mod gate_calm; pub mod job_kinds; pub mod grant_release; pub mod reserves; pub mod light_node;
pub mod run_history;
pub mod pass_overs;
pub mod queue_waits;
pub mod resource_meter;
pub mod retention; pub mod rows; pub mod spec_text;
mod requirements;
pub mod node_contact; pub mod node_drain; pub mod node_lifecycle; pub mod node_power; pub mod node_reboot; pub mod node_runner; pub mod mirror; pub mod placement_health; pub mod policy; pub mod probe;
pub mod policy_file;
mod refusal_notice; pub mod project_config; pub mod site_settings; pub mod route_read; pub mod server; pub mod sources; pub mod sqlite_store;
mod reds_first; pub mod start_use; pub(crate) mod lent; pub(crate) mod visit; pub mod storage; pub mod store; pub mod test_options; pub mod wire; pub mod witness;

pub use fleetd_infra::crypto::base64_encode;
use crate::engine::{Executor, JobEngine, LocalProcessExecutor};
use crate::policy::PolicyEngine;
use crate::probe::{LocalHostProber, NodeProbeRunner, NodeProber};
use crate::server::{RpcContext, RpcDispatcher};
use crate::sources::SourceStore;
use crate::storage::StorageManager;
use crate::sqlite_store::SqliteStore;
use crate::store::FabStore;
use crate::wire::{
    handle_connection, is_resend_safe, HelloRequest, HelloResponse, WireConfig,
    WireFrameError, WireStream, SERVER_BANNER,
};
use fleetd_infra::accept::{AcceptLimits, Acceptor, AdmissionSlot, Peer};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::duty::{Call, Duty, Refusal, Writes, WORDS_OP};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Named default constants (no magic literals in logic)
// ---------------------------------------------------------------------------

pub const DEFAULT_DOMAIN_ID: &str = "fab.local"; pub const DEFAULT_PROTO_VERSION: u32 = 1; pub const DEFAULT_SCHEMA_VERSION: u32 = 15;
pub const DEFAULT_MAX_FRAME_BYTES: usize = fleetd_infra::frame::MAX_FRAME_BYTES; pub const DEFAULT_STREAM_CHUNK_BYTES: usize = 64 * 1024;
pub const DEFAULT_IDEMPOTENCY_KEY_MIN_LEN: usize = 8; pub const DEFAULT_IDEMPOTENCY_KEY_MAX_LEN: usize = 128;
pub const DEFAULT_LAND_RESERVE_CORES: u32 = 2; pub const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;
pub const LAND_RESERVE_WILDCARD_HOST: &str = "*"; pub const DEFAULT_LAND_DISK_RESERVE_GB: u64 = 48;
pub const DEFAULT_NODE_MIN_FREE_GB: u64 = 25;
pub const DEFAULT_SCHEDULER_RESERVE_THREADS: u32 = 2;
pub const DEFAULT_NODE_FLOOR_PATIENCE_S: u64 = 300; pub(crate) const DEFAULT_GC_KEEP_DAYS: u64 = 7; pub const DEFAULT_RESERVE_PRIORITIES: &[&str] = &["p0"];
/// A client asks for its job to be kept, so losing the client ends none; a door may carry another word of its own.
pub const CLIENT_KEEP_ON_LOSS: bool = true;
/// The wall of a kept job that names none: a day, after which nobody still waits for it. A longer one is asked with --wall.
pub const CLIENT_KEPT_WALL_MS: u64 = 86_400_000;
/// How long a running attached job lives without its client: half an hour, a laptop's nap. --detach keeps a job always.
pub const CLIENT_LOST_GRACE_S: u64 = 1800;
pub const CLIENT_KEEP_KINDS: &str = "client.keep_kinds"; pub const DEFAULT_CLIENT_KEEP_KINDS: &[&str] = &["land", "keeper", "gate-authority"];
pub const DEFAULT_TARGET_SLOTS_RESERVE: u32 = 1; pub const DEFAULT_DISK_CLAIMS_ENABLED: bool = true;
pub const DEFAULT_LEARNED_SCRATCH_ENABLED: bool = true; pub const DEFAULT_JOB_PRIORITY: &str = "normal";
pub const DEFAULT_JOB_MIN_CORES: u32 = 1; pub const DEFAULT_JOB_MAX_CORES: u32 = 64;
/// `dispatch.unasked_max_cores`: the most cores a job that names none may grow to (JobEngine::unasked_ceiling).
pub const DEFAULT_UNASKED_MAX_CORES: u32 = 16;
/// `dispatch.local_max_cores`: the most cores a job pinned to this computer itself may ask beside other boxes (JobEngine::local_bound).
pub const DEFAULT_LOCAL_MAX_CORES: u32 = 1;
pub const DEFAULT_JOB_MAX_ATTEMPTS: u32 = 3; pub const DEFAULT_JOB_TIMEOUT_SECS: u64 = 1800;
pub const DEFAULT_JOB_WAIT_DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_BOOKING_TTL_SECS: u64 = 3600;
/// Maximum time a booking may wait in DRAINING before ending (`node.book_drain_max_hours`, 12 h).
pub const DEFAULT_BOOKING_DRAIN_MAX_SECS: u64 = 12 * 3600;
pub const DEFAULT_INPUT_BLOB_STORE_MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024; pub const DEFAULT_INPUT_MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const DEFAULT_INPUT_RETENTION_MIN: u64 = 10080;
/// input.store_min_free_gb (GiB): the inputs' disk keeps this free, never more than 3% of it
/// (SourceStore::keep_disk_floor); an upload evicts unheld inputs to keep it, else refuses.
pub const DEFAULT_INPUT_STORE_MIN_FREE_GB: u64 = 55;
pub const DEFAULT_DRAIN_POLL_MS: u64 = 25; pub const DEFAULT_DRAIN_WAIT_S: u64 = 30;
pub const DEFAULT_MAX_CONNECTIONS: usize = 128; pub const DEFAULT_MAX_CONNECTIONS_PER_PRINCIPAL: usize = 64;
pub const WAIT_MUX_OP: &str = "job.wait.mux"; pub const WAIT_MUX_FEATURE: &str = "job-wait-mux/1";
pub const WAIT_MUX_FOLLOW_FEATURE: &str = "job-wait-mux-follow/1";
pub const WAIT_MUX_HELD_FEATURE: &str = "job-wait-mux-held/1";
/// A stream also follows logs: a `log` frame is answered once the job's log holds bytes past its offset or the job ended.
pub const LOG_WAIT_FEATURE: &str = "job-log-wait/1";
pub const DEFAULT_MAX_WAITS: usize = 64; pub const DEFAULT_CONN_STACK_BYTES: usize = 2 << 20;
pub const DEFAULT_STOP_DRAIN_FRACTION: f64 = 1.0;
/// service.stop_drain_s: one release-stop window for both listeners, as in the node's restart budget.
pub const DEFAULT_STOP_DRAIN_S: u64 = 5;
pub const DEFAULT_CONN_IO_TIMEOUT_MS: u64 = 120_000;
pub const DEFAULT_FULL_REFUSAL_TIMEOUT_MS: u64 = 1_000;
pub const DEFAULT_JOB_WAIT_MAX_MS: u64 = 30_000;
pub const DEFAULT_DISPATCH_POLL_MS: u64 = 15_000; pub const DEFAULT_PACK_THREADS: u32 = 1;
/// How many threads of one socket wait a few seconds for their next connection (`Acceptor::keep_threads`).
const KEPT_CONN_THREADS: usize = 8;
pub const DEFAULT_OBJECT_HAVES_MAX: usize = 0; pub const DEFAULT_LOG_PAGE_BYTES: usize = 1024 * 1024;
/// `source.ancestor_haves_max`: how many of its tip's first-parent ancestors (tip~1, ~2, ~4,...) a client whose held haves are none of them ancestors of its tip may ask one source.check about; 0 asks none.
pub const DEFAULT_ANCESTOR_HAVES_MAX: usize = 16;
pub const DEFAULT_MAX_RAW_STREAM_BYTES: usize = 256 * 1024 * 1024; pub const DEFAULT_STATE_FILE_MODE: u32 = 0o600;
/// The policy key that sizes every raw upload stream (source.put's git bundle, input.put/blobs/manifest), from DEFAULT_MAX_RAW_STREAM_BYTES up to MAX_RAW_STREAM_BYTES_CEILING.
pub const RAW_STREAM_CAP_KEY: &str = "wire.max_raw_stream_bytes";
pub const MAX_RAW_STREAM_BYTES_CEILING: usize = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_LOCK_WAIT_MS: u64 = 5_000; pub const DEFAULT_LOCK_POLL_MS: u64 = 10; pub const DEFAULT_EXECUTOR_POLL_MS: u64 = 10;
/// Standard Linux/systemd equal-user CPU weight (100 = same share as any other local user).
pub const DEFAULT_LOCAL_CPU_WEIGHT: u32 = 100;
/// How long an unreachable node is quarantined from new placement without affecting other nodes.
pub const DEFAULT_NODE_QUARANTINE_MS: u64 = 30_000;
/// How old a node's measured load/idle/pressure/speed reading may be before placement reads it as Unknown.
pub const DEFAULT_READING_MAX_AGE_MS: u64 = 120_000;
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 5_000; pub const DEFAULT_PROBE_INTERVAL_MS: u64 = 5_000; pub const DEFAULT_PROBE_INITIAL_DELTA_MS: u64 = 15;
/// `node.first_probe_deadline_s`: every node has a completed probe this long after serve, or fabd logs it with its reason.
/// Three probe bounds: the first sweep starts at serve and ends within one probe timeout.
pub const DEFAULT_FIRST_PROBE_DEADLINE_MS: u64 = 15_000;
pub const DEFAULT_LOCK_FILE_NAME: &str = "fabd.lock"; pub const DEFAULT_STATE_FILE_NAME: &str = "state.json";
pub const DEFAULT_CONFIG_FILE_NAME: &str = "fabd.json";
pub const DEFAULT_SOCKET_FILE_NAME: &str = "fabd.sock";
pub const DEFAULT_DISK_WORK_PATH: &str = "/work"; pub const DEFAULT_DISK_WORK_WARN_PCT: u64 = 90; pub const DEFAULT_DISK_WORK_REFUSE_PCT: u64 = 97;
pub const DEFAULT_RANK_TIE_MARGIN: f64 = 0.2;
/// placement.floor_reads_measured_speed: a speed floor reads the speed the ranking reads (declared x measured factor).
pub const DEFAULT_FLOOR_READS_MEASURED_SPEED: bool = true;
pub const DEFAULT_MEASURED_SPEED_MIN_WALL_S: u64 = 30;
pub const MEASURED_SPEED_HALF_LIFE_S: u64 = 10_800;
pub const DEFAULT_MEASURED_SPEED_PRIOR: f64 = 2.0;
pub const DEFAULT_MEASURED_SPEED_FACTOR_MIN: f64 = 1.0 / 32.0;
pub const DEFAULT_MEASURED_SPEED_FACTOR_MAX: f64 = 4.0;
/// The newest walls of one work on one node its median reads.
pub const FINISH_RUNS_KEPT: usize = 12;
pub const DEFAULT_FINISH_RUNS_MIN: usize = 2;
pub const DEFAULT_FINISH_WAIT_MAX_S: u64 = 120;
/// `placement.gate_min_cores`: the usual gate guarantee; at this default, a lower land ask sets its own guarantee.
pub const DEFAULT_GATE_MIN_CORES: u32 = 12;
/// A family's lean is the setting `placement.family.<family>.prefer` (the family as crate::programs::family names it).
pub const FAMILY_PREFER_PREFIX: &str = "placement.family.";
pub const FAMILY_PREFER_SUFFIX: &str = ".prefer";

/// How a program family's wall answers more cores (placement.family.<family>.prefer): `Wide` shortens with every core
/// (a parallel build), `Fast` does not (a serial check, a link), `Any` names no lean, so the node rank is the grant's
/// work as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FamilyLean { Wide, Fast, Any }

impl FamilyLean {
    pub fn parse(word: &str) -> Option<Self> {
        match word { "wide" => Some(Self::Wide), "fast" => Some(Self::Fast), "any" => Some(Self::Any), _ => None }
    }
}

/// Seeded family leans: a cargo build fills cores; python, the checks runner, cargo check, clippy and go test run on a core's speed.
/// Learned walls override a seed once a kind, or else its family, has placement.finish_runs_min runs.
pub const DEFAULT_FAMILY_PREFER: &[(&str, FamilyLean)] = &[
    ("cargo build", FamilyLean::Wide), ("python3", FamilyLean::Fast), ("python3.14", FamilyLean::Fast),
    ("checks/run", FamilyLean::Fast), ("cargo check", FamilyLean::Fast), ("cargo clippy", FamilyLean::Fast),
    ("go test", FamilyLean::Fast),
];
pub const DEFAULT_JOB_SILENCE_S: u64 = 300;
pub const DEFAULT_JOB_SILENCE_BUSY_CPU_S: u64 = 1;
pub const DEFAULT_JOB_SILENCE_DECLARED_MAX_S: u64 = 86_400;
pub const DEFAULT_JOB_SERVICE_IDLE_HELD_S: u64 = 60;
pub const DEFAULT_JOB_SILENT_SNAPSHOT_BYTES: usize = 65_536;
pub const SILENT_REASON_PREFIX: &str = "SILENT";
pub const SNAPSHOT_ARTIFACT: &str = ".fab-silent/process-snapshot.txt";
pub const DEFAULT_ARTIFACT_ERROR_EXIT: i32 = 97;

/// A service setting as fab reads it: a live config.set's value, else the one fabd's policy file gave at start
/// (`extra`), so a value config.set wrote through to the file (policy_file) reads the same after a restart. A
/// reader with a literal default and no file fallback read the live settings alone, and a restart dropped the
/// tweak.
pub(crate) fn live_setting<'a>(settings: &'a BTreeMap<String, Value>, config: &'a FabConfig, key: &str) -> Option<&'a Value> {
    settings.get(key).or_else(|| config.extra.get(key))
}

pub(crate) fn parse_artifact_error_exit(v: &Value) -> Option<i32> {
    v.as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .filter(|code| (1..=254).contains(code))
}

pub(crate) fn effective_artifact_error_exit(setting: Option<&Value>, fallback: Option<&Value>) -> i32 {
    setting
        .and_then(parse_artifact_error_exit)
        .or_else(|| fallback.and_then(parse_artifact_error_exit))
        .unwrap_or(DEFAULT_ARTIFACT_ERROR_EXIT)
}
pub const DEFAULT_BOOK_MAX_HOURS: u64 = 72;
pub const DEFAULT_READ_WAITS_WINDOW_S: u64 = 3600; pub const DEFAULT_READ_WAITS_WINDOW_MAX_S: u64 = 86_400;
pub const DEFAULT_BOOK_ENDED_LIST_HOURS: u64 = 72;
/// How long `fabd serve` waits for the accept thread to bind `fabd.sock` before it prints its banner.
pub const DEFAULT_STARTUP_WAIT_MS: u64 = 20_000;
pub const DEFAULT_CHILD_ENV_ALLOWLIST: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TERM", "TZ", "TMPDIR"];

/// A caller-named path segment (project, repo, rev) that stays one level under the
/// root it is joined to: not empty, no separator, no `..`, not absolute (an absolute `join` replaces the root).
pub fn path_segment(seg: &str) -> Result<&str, FabError> {
    if seg.is_empty() || seg.contains(['/', '\\', '\0']) || seg == "." || seg.contains("..") {
        return Err(FabError::bad_request(format!("invalid path segment '{seg}'")));
    }
    Ok(seg)
}

/// Whether a job is admitted to the land/p0 reserve slot (`land_priority` OR `priority` in `reserve_priorities`).
pub fn is_reserve_job(land_priority: bool, priority: &str, reserve_priorities: &[String]) -> bool {
    if land_priority { return true; }
    let trimmed = priority.trim();
    !trimmed.is_empty() && reserve_priorities.iter().any(|p| p.trim().eq_ignore_ascii_case(trimmed))
}

pub const PRIORITY_ORDER: &[&str] = &["p0", "normal", "background"];
pub const RESEARCH_PRIORITY: &str = "background";
pub const STRICT_REASON_MAX: usize = 200;

pub fn priority_class(named: &str) -> Result<String, String> {
    let named = named.trim();
    let class = match named { "" => DEFAULT_JOB_PRIORITY, "research" => RESEARCH_PRIORITY, other => other };
    if PRIORITY_ORDER.contains(&class) { Ok(class.to_owned()) } else { Err(format!("priority must name one of {}", PRIORITY_ORDER.join(", "))) }
}

pub fn priority_rank(priority: &str) -> usize {
    let p = priority.trim();
    let p = if p.is_empty() { DEFAULT_JOB_PRIORITY } else if p == "research" { RESEARCH_PRIORITY } else { p };
    PRIORITY_ORDER.iter().position(|c| *c == p).unwrap_or(PRIORITY_ORDER.len())
}

/// The made clock of tests/placement_day.rs, in epoch ms; 0: the real one. A release build reads the real one alone.
#[doc(hidden)]
pub static MADE_CLOCK_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn now_ms() -> u64 {
    if cfg!(debug_assertions) {
        let made = MADE_CLOCK_MS.load(std::sync::atomic::Ordering::SeqCst);
        if made > 0 { return made; }
    }
    fleetd_infra::time::unix_now_ns()
        .filter(|&ns| ns > 0)
        .map(|ns| (ns / 1_000_000) as u64)
        .unwrap_or(0)
}

/// Padded standard base64 and nothing else (no whitespace, no stray low bits).
pub(crate) fn base64_decode_strict(input: &str) -> Result<Vec<u8>, FabError> {
    fleetd_infra::crypto::base64_decode(input).ok_or_else(|| FabError::bad_request("not strict base64"))
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Configured role of this `fabd` instance in the scheduler topology (deployment plan, row 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerRole { #[default] Leader, Worker }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FabConfig {
    pub data_dir: PathBuf, pub socket_path: PathBuf, pub domain_id: String,
    pub proto_version: u32, pub max_frame_bytes: usize, pub stream_chunk_bytes: usize,
    pub idempotency_key_min_len: usize, pub idempotency_key_max_len: usize,
    pub land_reserve_cores: u32, pub land_reserve: BTreeMap<String, u32>,
    pub land_disk_reserve_gb: BTreeMap<String, u64>, pub reserve_priorities: Vec<String>,
    pub node_min_free_gb: u64, pub disk_claims: bool, pub learned_scratch: bool,
    pub target_slots_reserve: u32, pub default_min_cores: u32, pub default_max_cores: u32,
    pub max_job_attempts: u32, pub default_job_timeout_secs: u64,
    pub job_wait_default_timeout_ms: u64,
    pub default_booking_ttl_secs: u64, pub booking_drain_max_secs: u64,
    pub input_blob_store_max_bytes: u64, pub input_max_bytes: u64, pub input_retention_min: u64, pub input_store_min_free_gb: u64,
    pub drain_poll_ms: u64, pub drain_wait_s: u64,
    pub max_connections: usize, pub max_waits: usize, pub conn_stack_bytes: usize,
    pub stop_drain_fraction: f64, pub conn_io_timeout_ms: u64, pub full_refusal_timeout_ms: u64,
    pub job_wait_max_ms: u64, pub dispatch_poll_ms: u64, pub pack_threads: u32,
    pub object_haves_max: usize, pub ancestor_haves_max: usize, pub log_page_bytes: usize, pub max_raw_stream_bytes: usize,
    pub state_file_mode: u32, pub lock_wait_ms: u64, pub lock_poll_ms: u64,
    pub executor_poll_ms: u64, pub child_env_allowlist: Vec<String>,
    pub scheduler_role: SchedulerRole, pub scheduler_host: Option<String>,
    pub scheduler_reserve_threads: u32, pub local_fallback_enabled: bool,
    pub local_cpu_weight: u32, pub node_quarantine_ms: u64,
    pub min_measured_idle_pct: f64, pub max_cpu_pressure_some_pct: f64,
    /// Admission by what is free (JobEngine::admit_cores): an elastic grant is at most
    /// placement.admit_overcommit_max x the node's measured free threads above placement.admit_idle_floor_pct of them;
    /// placement.admit_by_measured false counts every grant whole against claim capacity (the rollback).
    pub admit_overcommit_max: f64, pub admit_idle_floor_pct: f64, pub admit_by_measured: bool,
    /// placement.pin_hold_overcommit: the overcommit an elastic ask beside a strict pin's hold (JobEngine PinHold) is
    /// admitted at, over the measured free threads that already leave the pin's kept cores out. None (the default): the
    /// placement.admit_overcommit_max in force. 1.0 admits nothing past those free threads.
    pub pin_hold_overcommit: Option<f64>,
    /// placement.gate_min_cores: the most of a running land gate's grant its node guarantees (JobEngine::guaranteed_of),
    /// and the idle-resize floor for a non-strict p0 job, up to its ask (JobEngine::idle_floor).
    pub gate_min_cores: u32,
    pub rank_by_finish_all: bool, pub finish_wait_max_s: u64, pub finish_runs_min: usize,
    pub pack_first: bool,
    /// placement.floor_reads_measured_speed: a speed floor reads each node's declared speed times its measured factor
    /// once that evidence weighs at least placement.measured_speed_prior (JobEngine::floor_speeds); false reads the
    /// catalog speed alone.
    pub floor_reads_measured_speed: bool,
    /// No setting: job.submit refuses a strict pin whose least passes its node's threads (JobEngine::unplaceable_cores), or a
    /// requirement every node lacks (JobEngine::unplaceable_requires), with PLACEMENT_UNSATISFIABLE, and an ask that waits for a
    /// node to come back says which (JobEngine::requires_wait_note). Tests that queue such an ask turn it off.
    pub refuse_unplaceable: bool,
    /// No setting: what a node's jobs are charged of its disk together (JobEngine::charged_together); tests of one job's charge sum.
    pub disk_claim_pooled: bool,
    pub family_prefer: BTreeMap<String, FamilyLean>,
    pub measured_gate_enabled: bool, pub reading_max_age_ms: u64,
    pub local_cgroup_root: Option<PathBuf>, pub local_executor_host: Option<String>,
    pub probe_timeout_ms: u64, pub probe_interval_ms: u64, pub probe_initial_delta_ms: u64, pub first_probe_deadline_ms: u64,
    pub auto_probe_on_serve: bool,
    #[serde(skip)] pub memory_policy: node_runner::PlacementMemoryPolicy,
    #[serde(skip)] pub disk_policy: compiler_use::DiskClaimPolicy,
    #[serde(skip)] pub book_policy: compiler_use::BookPolicy,
    #[serde(skip)] pub grant_policy: grant_release::GrantReleasePolicy,
    #[serde(skip)] pub dispatch_caps: grant_release::DispatchCaps,
    pub compute_memory_percent: f64,
    pub shell_compiler_use: compiler_use::ShellCompilerUse, pub compiler_use_default: compiler_use::CompilerUseDefault,
    pub target_slot_max_gb: u64,
    pub dispatch_class_first: Vec<String>, pub push_proof_key_prefix: String,
    pub admit_io_pressure_max_pct: f64,
    /// `placement.host_io_pressure_max_pct`: set above 0, a node whose host-wide I/O full avg60 is past this bar reads
    /// stalled at that figure though fab's own slices read calm (probe::scoped_stall).
    pub host_io_pressure_max_pct: f64,
    pub job_tmp_min_mb: u64, pub disk_full_requeue: bool,
    /// `job.restart_requeue` (default true): at open, a RUNNING job this fabd's last process ran, whose node no longer runs
    /// its attempt (a node attempt outlives its lost session node.lifeline_adopt_grace_s, and one still running or exited is
    /// re-adopted instead), goes back to the queue; false reads it UNKNOWN for `job.reconcile` (`JobEngine::recover_orphans`).
    pub restart_requeue: bool,
    pub node_watch_calls: bool,
    #[serde(skip)] pub node_ssh_config: Option<PathBuf>,
    /// Which nodes fabd may dial; every clone of this config shares it.
    #[serde(skip)] pub node_contact: Arc<node_contact::NodeContact>,
    /// The fab settings ledger a service-wide config.set writes its row to (policy_file); `fabd serve` sets it under the
    /// fab home. None: no row.
    #[serde(skip)] pub settings_ledger: Option<PathBuf>,
    /// Make the service with no dispatch, watchdog or power thread yet: `FabService::open_ready` starts them.
    #[serde(skip)] pub(crate) rounds_wait: bool,
    /// fabd's `--settings` file, read over fabd.json at each start: config.set refuses a key it names (policy_file).
    #[serde(skip)] pub settings_overlay: Option<PathBuf>,
    /// The fab settings file a person writes (crate::site_settings); None: none is read.
    #[serde(skip)] pub site_settings: Option<PathBuf>,
    /// The fleet's settings file, whose device map a new node must be in (server::enrol_refusal); `fabd serve` sets it.
    /// None: a service no console reads.
    #[serde(skip)] pub fleet_settings: Option<PathBuf>,
    /// Explicit `fleetd.sock` override for forwarding missing-right refusal notices (tests).
    #[serde(skip)] pub refusal_notice_sock: Option<PathBuf>,
    pub reboot_refuse_transient_listeners: bool,
    pub reboot_drop_ok: Vec<String>, pub reboot_listeners_back_s: u64,
    pub wait_mux_max_jobs: usize, pub max_connections_per_principal: usize,
    pub job_sandbox: String, pub job_sandbox_network: String, pub capacity_stall_bar: Option<f64>,
    pub dispatch_blocked_wait_rank: bool, pub unplaced_reason_chars: usize, pub disk_written_fresh_s: u64,
    pub disk_refusal_claims_max: usize, pub node_floor_patience_s: u64, pub max_argv_items: usize, pub pack_max_bytes: u64,
    pub gc_keep_days: u64,
    /// How a retention round goes; tests set it.
    #[serde(skip)] pub retention: retention::Pace,
    /// [`CLIENT_LOST_GRACE_S`], a field so that a test need not wait it out.
    pub client_lost_grace_s: u64, pub client_keep_kinds: Vec<String>,
    pub placement_health: placement_health::PlacementHealthConfig,
    pub node_lifecycle: node_lifecycle::NodeLifecyclePolicy,
    pub gate_calm: gate_calm::GateCalmConfig,
    pub disk_work_path: String, pub disk_work_warn_pct: u64, pub disk_work_refuse_pct: u64,
    pub rank_tie_margin: f64,
    pub measured_speed_min_wall_s: u64,
    pub measured_speed_prior: f64,
    pub measured_speed_factor_min: f64, pub measured_speed_factor_max: f64,
    /// engine/round_share.rs: how long a placement pass may hold the store lock, and how long it then stays off it, in percent of the hold. No setting; tests make a pass let go after each job.
    pub lock_hold_max_ms: u64, pub lock_rest_pct: u64,
    pub job_silence_s: u64, pub job_silence_busy_cpu_s: u64, pub job_silence_declared_max_s: u64, pub job_service_idle_held_s: u64, pub job_silent_snapshot_bytes: usize,
    pub book_max_hours: u64, pub book_ended_list_hours: u64,
    pub read_waits_window_s: u64, pub read_waits_window_max_s: u64,
    /// The policy keys this fabd's config file (and --settings) named, each as it was accepted: capacity's
    /// `fabd.policy` shows them, with any live config.set over them, so a reader sees the value fabd runs rather than
    /// the one a file or a ledger says was written. Kept out of the serialized config, so the policy digest is unchanged.
    #[serde(skip)] pub policy_read: BTreeMap<String, Value>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

impl Default for FabConfig {
    fn default() -> Self {
        let data_dir = PathBuf::from(".");
        Self {
            socket_path: data_dir.join(DEFAULT_SOCKET_FILE_NAME), data_dir,
            domain_id: DEFAULT_DOMAIN_ID.to_owned(), proto_version: DEFAULT_PROTO_VERSION,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES, stream_chunk_bytes: DEFAULT_STREAM_CHUNK_BYTES,
            idempotency_key_min_len: DEFAULT_IDEMPOTENCY_KEY_MIN_LEN, idempotency_key_max_len: DEFAULT_IDEMPOTENCY_KEY_MAX_LEN,
            land_reserve_cores: DEFAULT_LAND_RESERVE_CORES, land_reserve: BTreeMap::new(),
            land_disk_reserve_gb: BTreeMap::from([(LAND_RESERVE_WILDCARD_HOST.to_owned(), DEFAULT_LAND_DISK_RESERVE_GB)]),
            reserve_priorities: DEFAULT_RESERVE_PRIORITIES.iter().map(|s| (*s).to_owned()).collect(),
            node_min_free_gb: DEFAULT_NODE_MIN_FREE_GB, disk_claims: DEFAULT_DISK_CLAIMS_ENABLED,
            learned_scratch: DEFAULT_LEARNED_SCRATCH_ENABLED, target_slots_reserve: DEFAULT_TARGET_SLOTS_RESERVE,
            default_min_cores: DEFAULT_JOB_MIN_CORES, default_max_cores: DEFAULT_JOB_MAX_CORES,
            max_job_attempts: DEFAULT_JOB_MAX_ATTEMPTS, default_job_timeout_secs: DEFAULT_JOB_TIMEOUT_SECS,
            job_wait_default_timeout_ms: DEFAULT_JOB_WAIT_DEFAULT_TIMEOUT_MS,
            default_booking_ttl_secs: DEFAULT_BOOKING_TTL_SECS, booking_drain_max_secs: DEFAULT_BOOKING_DRAIN_MAX_SECS,
            input_blob_store_max_bytes: DEFAULT_INPUT_BLOB_STORE_MAX_BYTES, input_max_bytes: DEFAULT_INPUT_MAX_BYTES, input_retention_min: DEFAULT_INPUT_RETENTION_MIN, input_store_min_free_gb: DEFAULT_INPUT_STORE_MIN_FREE_GB,
            drain_poll_ms: DEFAULT_DRAIN_POLL_MS, drain_wait_s: DEFAULT_DRAIN_WAIT_S,
            max_connections: DEFAULT_MAX_CONNECTIONS, max_waits: DEFAULT_MAX_WAITS,
            conn_stack_bytes: DEFAULT_CONN_STACK_BYTES, stop_drain_fraction: DEFAULT_STOP_DRAIN_FRACTION,
            conn_io_timeout_ms: DEFAULT_CONN_IO_TIMEOUT_MS, full_refusal_timeout_ms: DEFAULT_FULL_REFUSAL_TIMEOUT_MS,
            job_wait_max_ms: DEFAULT_JOB_WAIT_MAX_MS, dispatch_poll_ms: DEFAULT_DISPATCH_POLL_MS,
            pack_threads: DEFAULT_PACK_THREADS, object_haves_max: DEFAULT_OBJECT_HAVES_MAX,
            ancestor_haves_max: DEFAULT_ANCESTOR_HAVES_MAX,
            log_page_bytes: DEFAULT_LOG_PAGE_BYTES, max_raw_stream_bytes: DEFAULT_MAX_RAW_STREAM_BYTES,
            state_file_mode: DEFAULT_STATE_FILE_MODE, lock_wait_ms: DEFAULT_LOCK_WAIT_MS,
            lock_poll_ms: DEFAULT_LOCK_POLL_MS, executor_poll_ms: DEFAULT_EXECUTOR_POLL_MS,
            child_env_allowlist: DEFAULT_CHILD_ENV_ALLOWLIST.iter().map(|s| (*s).to_owned()).collect(),
            scheduler_role: SchedulerRole::Leader, scheduler_host: None, scheduler_reserve_threads: DEFAULT_SCHEDULER_RESERVE_THREADS,
            local_fallback_enabled: true, local_cpu_weight: DEFAULT_LOCAL_CPU_WEIGHT,
            node_quarantine_ms: DEFAULT_NODE_QUARANTINE_MS, min_measured_idle_pct: 15.0,
            admit_overcommit_max: 1.6, admit_idle_floor_pct: 15.0, admit_by_measured: true, pin_hold_overcommit: None, gate_min_cores: DEFAULT_GATE_MIN_CORES,
            rank_by_finish_all: true, finish_wait_max_s: DEFAULT_FINISH_WAIT_MAX_S, finish_runs_min: DEFAULT_FINISH_RUNS_MIN,
            pack_first: true, refuse_unplaceable: true, disk_claim_pooled: true, floor_reads_measured_speed: DEFAULT_FLOOR_READS_MEASURED_SPEED,
            family_prefer: DEFAULT_FAMILY_PREFER.iter().map(|(f, l)| ((*f).to_owned(), *l)).collect(),
            max_cpu_pressure_some_pct: 25.0, measured_gate_enabled: true,
            reading_max_age_ms: DEFAULT_READING_MAX_AGE_MS, local_cgroup_root: None, local_executor_host: None,
            probe_timeout_ms: DEFAULT_PROBE_TIMEOUT_MS, probe_interval_ms: DEFAULT_PROBE_INTERVAL_MS,
            probe_initial_delta_ms: DEFAULT_PROBE_INITIAL_DELTA_MS, first_probe_deadline_ms: DEFAULT_FIRST_PROBE_DEADLINE_MS,
            auto_probe_on_serve: true,
            memory_policy: node_runner::PlacementMemoryPolicy::default(), disk_policy: compiler_use::DiskClaimPolicy::default(),
            book_policy: compiler_use::BookPolicy::default(),
            grant_policy: grant_release::GrantReleasePolicy::default(),
            dispatch_caps: grant_release::DispatchCaps { max_inflight: usize::MAX, max_inflight_per_project: usize::MAX, max_inflight_per_caller: usize::MAX, launch_workers: usize::MAX / 2 },
            compute_memory_percent: 90.0,
            shell_compiler_use: compiler_use::ShellCompilerUse::None, compiler_use_default: compiler_use::CompilerUseDefault::Auto, target_slot_max_gb: 0,
            dispatch_class_first: vec!["release-build".to_owned(), "push-proof".to_owned(), "keeper".to_owned()], push_proof_key_prefix: "push-proof-".to_owned(),
            admit_io_pressure_max_pct: 5.0, host_io_pressure_max_pct: crate::probe::DEFAULT_HOST_IO_BAR,
            job_tmp_min_mb: node_runner::DEFAULT_JOB_TMP_MIN_MB, disk_full_requeue: true, restart_requeue: true,
            node_watch_calls: node_runner::NODE_WATCH_CALLS_DEFAULT_OFF.default,
            node_ssh_config: None, node_contact: Arc::default(), settings_ledger: None, rounds_wait: false, settings_overlay: None,
            site_settings: None, fleet_settings: None, refusal_notice_sock: None,
            reboot_refuse_transient_listeners: true,
            reboot_drop_ok: Vec::new(), reboot_listeners_back_s: 600,
            wait_mux_max_jobs: 0, max_connections_per_principal: DEFAULT_MAX_CONNECTIONS_PER_PRINCIPAL,
            job_sandbox: "bwrap".to_owned(), job_sandbox_network: "shared".to_owned(), capacity_stall_bar: Some(5.0),
            dispatch_blocked_wait_rank: true, unplaced_reason_chars: 600, disk_written_fresh_s: 180,
            disk_refusal_claims_max: 8, node_floor_patience_s: DEFAULT_NODE_FLOOR_PATIENCE_S, max_argv_items: 512, pack_max_bytes: 1_879_048_192,
            gc_keep_days: DEFAULT_GC_KEEP_DAYS,
            retention: retention::Pace::default(),
            client_lost_grace_s: CLIENT_LOST_GRACE_S,
            client_keep_kinds: DEFAULT_CLIENT_KEEP_KINDS.iter().map(|s| (*s).to_owned()).collect(),
            placement_health: placement_health::PlacementHealthConfig::default(),
            node_lifecycle: node_lifecycle::NodeLifecyclePolicy::default(),
            gate_calm: gate_calm::GateCalmConfig::default(),
            disk_work_path: DEFAULT_DISK_WORK_PATH.to_owned(), disk_work_warn_pct: DEFAULT_DISK_WORK_WARN_PCT, disk_work_refuse_pct: DEFAULT_DISK_WORK_REFUSE_PCT,
            rank_tie_margin: DEFAULT_RANK_TIE_MARGIN,
            measured_speed_min_wall_s: DEFAULT_MEASURED_SPEED_MIN_WALL_S,
            measured_speed_prior: DEFAULT_MEASURED_SPEED_PRIOR,
            measured_speed_factor_min: DEFAULT_MEASURED_SPEED_FACTOR_MIN, measured_speed_factor_max: DEFAULT_MEASURED_SPEED_FACTOR_MAX,
            lock_hold_max_ms: engine::round_share::LOCK_HOLD_MAX_MS, lock_rest_pct: engine::round_share::LOCK_REST_PCT,
            job_silence_s: DEFAULT_JOB_SILENCE_S, job_silence_busy_cpu_s: DEFAULT_JOB_SILENCE_BUSY_CPU_S,
            job_silence_declared_max_s: DEFAULT_JOB_SILENCE_DECLARED_MAX_S, job_service_idle_held_s: DEFAULT_JOB_SERVICE_IDLE_HELD_S, job_silent_snapshot_bytes: DEFAULT_JOB_SILENT_SNAPSHOT_BYTES,
            book_max_hours: DEFAULT_BOOK_MAX_HOURS, book_ended_list_hours: DEFAULT_BOOK_ENDED_LIST_HOURS,
            read_waits_window_s: DEFAULT_READ_WAITS_WINDOW_S, read_waits_window_max_s: DEFAULT_READ_WAITS_WINDOW_MAX_S,
            policy_read: BTreeMap::new(), extra: BTreeMap::new(),
        }
    }
}

impl FabConfig {
    /// Resolve the effective scheduler role from the typed field or `fab.scheduler_role` setting.
    pub fn effective_scheduler_role(&self) -> SchedulerRole {
        if let Some(raw) = self.extra.get("fab.scheduler_role").or_else(|| self.extra.get("scheduler_role")).and_then(Value::as_str) {
            if raw.eq_ignore_ascii_case("worker") { return SchedulerRole::Worker; }
            if raw.eq_ignore_ascii_case("leader") { return SchedulerRole::Leader; }
        }
        self.scheduler_role
    }
    /// Resolve the configured scheduler host (setting `fab.scheduler_host` or typed field).
    pub fn effective_scheduler_host(&self) -> Option<&str> {
        self.extra.get("fab.scheduler_host").or_else(|| self.extra.get("scheduler_host"))
            .and_then(Value::as_str).filter(|s| !s.is_empty()).or(self.scheduler_host.as_deref())
    }
    pub(crate) fn pin_patience_ms(&self) -> u64 {
        self.extra.get("node.pin_patience_s").and_then(Value::as_u64).unwrap_or(60).saturating_mul(1000)
    }
    /// The job classes whose followed jobs outlive their client, live (`client.keep_kinds`).
    pub(crate) fn client_keep_kinds_now(&self, settings: &BTreeMap<String, Value>) -> Vec<String> {
        settings.get(CLIENT_KEEP_KINDS).and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_else(|| self.client_keep_kinds.clone())
    }
    /// Resolve threads reserved for the scheduler on its own host (`node.scheduler_reserve_threads`).
    pub fn effective_scheduler_reserve(&self) -> u32 {
        self.extra.get("node.scheduler_reserve_threads").or_else(|| self.extra.get("scheduler_reserve_threads"))
            .and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(self.scheduler_reserve_threads)
    }
    /// `fab.land_reserve` or `fab.land_disk_reserve_gb` as config.set holds it now; None: as fabd started with it.
    pub(crate) fn live_reserve_words<T: std::str::FromStr + PartialOrd + From<u8>>(settings: &BTreeMap<String, Value>, key: &str) -> Option<BTreeMap<String, T>> {
        settings.get(key).and_then(|v| daemon::parse_reserve_words(key, v).ok())
    }
    /// What `fab.land_reserve` names for `host`, live (exact host, then `*`, else none), falling back to
    /// `land_reserve_cores` when `land_reserve` is empty at start: above 0, the `*` word of `fab.land_disk_reserve_gb` covers its
    /// disk. No core is kept by it (engine/keep_none.rs). A machine lent for a time holds nothing back for landings unless its
    /// own name is there.
    pub fn land_reserve_cores_for(&self, settings: &BTreeMap<String, Value>, host: &str) -> u32 {
        if self.node_contact.lent(host).is_some() {
            return Self::live_reserve_words::<u32>(settings, "fab.land_reserve").as_ref().unwrap_or(&self.land_reserve).get(host).copied().unwrap_or(0);
        }
        if let Some(words) = Self::live_reserve_words::<u32>(settings, "fab.land_reserve") {
            return words.get(host).or_else(|| words.get(LAND_RESERVE_WILDCARD_HOST)).copied().unwrap_or(0);
        }
        if self.land_reserve.is_empty() { self.land_reserve_cores }
        else { self.land_reserve.get(host).or_else(|| self.land_reserve.get(LAND_RESERVE_WILDCARD_HOST)).copied().unwrap_or(0) }
    }
    /// Resolve the disk reserve ceiling in GiB for `host` from `fab.land_disk_reserve_gb`.
    /// Explicit `<host>=<gb>` matches its node directly; wildcard `*=<gb>` applies
    /// only to nodes `fab.land_reserve` names above 0; empty disables. Placement holds the largest end
    /// use the scratch book measured of a land-class kind under it, capped at half the disk above the floor (engine land_disk_reserve_on).
    pub fn land_disk_reserve_gb_for(&self, settings: &BTreeMap<String, Value>, host: &str) -> u64 {
        let live = Self::live_reserve_words::<u64>(settings, "fab.land_disk_reserve_gb");
        let words = live.as_ref().unwrap_or(&self.land_disk_reserve_gb);
        if let Some(&gb) = words.get(host) { return gb; }
        if self.land_reserve_cores_for(settings, host) > 0 { if let Some(&gb) = words.get(LAND_RESERVE_WILDCARD_HOST) { return gb; } }
        0
    }
    pub fn for_dir(data_dir: impl Into<PathBuf>) -> Self { let dir = data_dir.into(); Self { socket_path: dir.join(DEFAULT_SOCKET_FILE_NAME), data_dir: dir, ..Self::default() } }
    pub fn wire_config(&self) -> WireConfig {
        WireConfig {
            proto_version: self.proto_version, max_frame_bytes: self.max_frame_bytes, stream_chunk_bytes: self.stream_chunk_bytes,
            max_raw_stream_bytes: self.max_raw_stream_bytes, drain_wait_s: self.drain_wait_s,
            schema_version: DEFAULT_SCHEMA_VERSION, domain_id: self.domain_id.clone(),
        }
    }
    pub fn accept_limits(&self) -> AcceptLimits {
        AcceptLimits {
            max_connections: self.max_connections, max_waits: self.max_waits, conn_stack_bytes: self.conn_stack_bytes,
            stop_budget: Duration::from_secs(self.drain_wait_s), stop_drain_fraction: self.stop_drain_fraction,
            stop_poll: Duration::from_millis(self.drain_poll_ms), thread_name: "fabd-conn".into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Typed error & refusal codes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    BadRequest, Invalid, RecordInvalid, AgreementConflict, AgreementUnverifiable, BadSignature,
    Unauthorized, Forbidden, NotFound, Conflict, PayloadConflict, Draining, WriterFenced, Locked,
    QueueBlocked, ExecutorRefused, PlacementUnsatisfiable, PlacementUnknown, ForkRefused, LeaseExpired, Expired,
    Unavailable, Backpressure, TooLarge, DataHostUnavailable, DataHostTimeout, Internal,
    PowerUnsafe,
    /// A submit that asks what this fabd never reads (accepts.rs).
    UnknownField,
    NoArtifacts, NotFinished, ExecutorUnreachable,
    StateUnconfigured,
    /// A job that asks for secrets: this fabd holds no authority that could release one. The client's remedy table
    /// (proto.go) keys on this word.
    SecretAuthorityUnbound,
    WallRefused, NotLive,
    CancelReasonRequired,
}

impl ErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BadRequest => "BAD_REQUEST", Self::Invalid => "INVALID", Self::RecordInvalid => "RECORD_INVALID",
            Self::AgreementConflict => "AGREEMENT_CONFLICT", Self::AgreementUnverifiable => "AGREEMENT_UNVERIFIABLE",
            Self::BadSignature => "BAD_SIGNATURE", Self::Unauthorized => "UNAUTHORIZED", Self::Forbidden => "FORBIDDEN",
            Self::NotFound => "NOT_FOUND", Self::Conflict => "CONFLICT", Self::PayloadConflict => "PAYLOAD_CONFLICT",
            Self::Draining => "DRAINING", Self::WriterFenced => "WRITER_FENCED", Self::Locked => "LOCKED",
            Self::QueueBlocked => "QUEUE_BLOCKED", Self::ExecutorRefused => "EXECUTOR_REFUSED",
            Self::PlacementUnsatisfiable => grant_release::PLACEMENT_UNSATISFIABLE, Self::PlacementUnknown => grant_release::PLACEMENT_UNKNOWN,
            Self::ForkRefused => "FORK_REFUSED", Self::LeaseExpired => "LEASE_EXPIRED", Self::Expired => "EXPIRED",
            Self::Unavailable => "UNAVAILABLE", Self::Backpressure => "BACKPRESSURE", Self::TooLarge => "TOO_LARGE",
            Self::DataHostUnavailable => "DATA_HOST_UNAVAILABLE", Self::DataHostTimeout => "DATA_HOST_TIMEOUT", Self::Internal => "INTERNAL",
            Self::PowerUnsafe => "POWER_UNSAFE", Self::UnknownField => "UNKNOWN_FIELD",
            Self::NoArtifacts => "NO_ARTIFACTS", Self::NotFinished => "NOT_FINISHED", Self::ExecutorUnreachable => "EXECUTOR_UNREACHABLE",
            Self::StateUnconfigured => "STATE_UNCONFIGURED",
            Self::SecretAuthorityUnbound => "secret_authority_unbound",
            Self::WallRefused => "WALL_REFUSED", Self::NotLive => "NOT_LIVE",
            Self::CancelReasonRequired => "CANCEL_REASON_REQUIRED",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FabError {
    pub code: ErrorCode, pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")] pub details: Option<Value>,
}

/// How many hex characters a job id holds after `job_` (engine `new_id`, 12 bytes).
const JOB_ID_HEX: usize = 24;

/// The hex characters of a job id that lost its last ones; None for a whole id, and for what is no job id.
pub(crate) fn cut_job_id(id: &str) -> Option<usize> {
    let hex = id.strip_prefix("job_")?;
    (hex.len() >= 8 && hex.len() < JOB_ID_HEX && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(hex.len())
}

impl FabError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self { Self { code, message: message.into(), details: None } }
    pub fn with_details(code: ErrorCode, message: impl Into<String>, details: Value) -> Self { Self { code, message: message.into(), details: Some(details) } }
    pub fn bad_request(msg: impl Into<String>) -> Self { Self::new(ErrorCode::BadRequest, msg) }
    pub fn unauthorized(msg: impl Into<String>) -> Self { Self::new(ErrorCode::Unauthorized, msg) }
    pub fn forbidden(msg: impl Into<String>) -> Self { Self::new(ErrorCode::Forbidden, msg) }
    pub fn not_found(msg: impl Into<String>) -> Self { Self::new(ErrorCode::NotFound, msg) }
    /// No such job. An id that lost its last characters says so: "not found" alone was read as lost evidence.
    pub fn no_job(job_id: &str) -> Self {
        let cut = match cut_job_id(job_id) { Some(n) => format!(": the id is cut, it has {n} of {JOB_ID_HEX} characters after job_"), None => String::new() };
        Self::not_found(format!("job '{job_id}' not found{cut}"))
    }
    pub fn conflict(msg: impl Into<String>) -> Self { Self::new(ErrorCode::Conflict, msg) }
    pub fn payload_conflict(msg: impl Into<String>) -> Self { Self::new(ErrorCode::PayloadConflict, msg) }
    pub fn draining(op: &str, resend_safe: bool) -> Self { Self::with_details(ErrorCode::Draining, format!("service is draining; refusing op '{op}'"), json!({ "op": op, "resend_safe": resend_safe })) }
    pub fn writer_fenced(expected: u64, observed: u64) -> Self { Self::with_details(ErrorCode::WriterFenced, format!("writer epoch fenced: held {expected}, store is at {observed}"), json!({ "held_epoch": expected, "store_epoch": observed })) }
    pub fn internal(msg: impl Into<String>) -> Self { Self::new(ErrorCode::Internal, msg) }
    pub fn to_wire_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("ok".to_owned(), Value::Bool(false));
        map.insert("error".to_owned(), Value::String(self.code.as_str().to_owned()));
        map.insert("detail".to_owned(), Value::String(self.message.clone()));
        if let Some(details) = &self.details {
            if let Some(dobj) = details.as_object() {
                for (k, v) in dobj { if !map.contains_key(k) { map.insert(k.clone(), v.clone()); } }
            }
            map.insert("details".to_owned(), details.clone());
        }
        Value::Object(map)
    }
}

impl std::fmt::Display for FabError { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{}: {}", self.code.as_str(), self.message) } }
impl std::error::Error for FabError {}
impl From<std::io::Error> for FabError { fn from(err: std::io::Error) -> Self { Self::internal(format!("io error: {err}")) } }
impl From<serde_json::Error> for FabError { fn from(err: serde_json::Error) -> Self { Self::bad_request(format!("json error: {err}")) } }
impl From<WireFrameError> for FabError { fn from(err: WireFrameError) -> Self { Self::bad_request(format!("wire error: {err}")) } }

// ---------------------------------------------------------------------------
// FabService: lifecycle (init / serve / drain / RPC dispatch)
// ---------------------------------------------------------------------------

pub(crate) struct ConnAccounting {
    pub(crate) principal_conns: BTreeMap<String, usize>,
    pub(crate) job_waits: BTreeMap<(String, String), usize>,
}

struct BucketGuard { acct: Arc<Mutex<ConnAccounting>>, principal: String, job: Option<String> }

impl Drop for BucketGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.acct.lock() {
            if let Some(j) = self.job.take() {
                let key = (self.principal.clone(), j);
                if let Some(c) = g.job_waits.get_mut(&key) { *c = c.saturating_sub(1); if *c == 0 { g.job_waits.remove(&key); } }
            } else if let Some(c) = g.principal_conns.get_mut(&self.principal) {
                *c = c.saturating_sub(1); if *c == 0 { g.principal_conns.remove(&self.principal); }
            }
        }
    }
}

fn acquire_bucket(acct: &Arc<Mutex<ConnAccounting>>, principal: &str, job: Option<&str>, limit: usize) -> Result<BucketGuard, FabError> {
    let mut g = acct.lock().map_err(|_| FabError::internal("accounting lock poisoned"))?;
    let held = match job { Some(j) => g.job_waits.get(&(principal.to_owned(), j.to_owned())).copied().unwrap_or(0), None => g.principal_conns.get(principal).copied().unwrap_or(0) };
    if held >= limit {
        return Err(FabError::new(ErrorCode::Backpressure, format!("stream.max_connections_per_principal: principal={principal}{} held={held} limit={limit}", job.map(|j| format!(" job={j}")).unwrap_or_default())));
    }
    match job { Some(j) => *g.job_waits.entry((principal.to_owned(), j.to_owned())).or_insert(0) += 1, None => *g.principal_conns.entry(principal.to_owned()).or_insert(0) += 1 }
    Ok(BucketGuard { acct: Arc::clone(acct), principal: principal.to_owned(), job: job.map(str::to_owned) })
}

enum ConnCred {
    BridgedKey(String),
    BearerToken(String),
}

pub struct FabService {
    config: FabConfig, store: Arc<Mutex<Box<dyn FabStore>>>, policy: Arc<PolicyEngine>, engine: Arc<JobEngine>,
    sources: Arc<SourceStore>, storage: Arc<StorageManager>,
    probe_runner: Arc<NodeProbeRunner>, node_runner: Arc<node_runner::NodeRunner>,
    draining: Arc<AtomicBool>, draining_refusals: Arc<(Mutex<u64>, Condvar)>,
    inventory_error: Mutex<Option<(String, String)>>,
    admission_closed: Arc<AtomicBool>, admission_reason: Arc<Mutex<Option<String>>>,
    acceptor: Mutex<Option<Arc<Acceptor>>>, bridge_acceptor: Mutex<Option<Arc<Acceptor>>>,
    gateway: Mutex<Option<Arc<door_bridge::GatewayDaemon>>>,
    conn_accounting: Arc<Mutex<ConnAccounting>>, writes_under_way: server::WritesUnderWay,
    /// The dispatch round's thread, joined on drop so the store closes with the service.
    dispatch: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The silence watchdog's thread, off `fabd-dispatch` so dead-host probes never stall placement.
    watchdog: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The node power owner (autosleep and autowake) and its `fabd-power` thread, when an executor has a power binding.
    node_power: Option<Arc<node_power::NodePower>>,
    power: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The owner of planned box restarts and its `fabd-reboot` thread; None on a worker.
    node_reboot: Option<Arc<node_reboot::NodeReboot>>,
    reboot: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Node GC duty state (`<state_root>/node-gc.json`) and its periodic `fabd-node-gc` thread.
    node_gc: Arc<node_gc::NodeGcBook>, retention: Arc<retention::Retention>,
    node_gc_loop: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl FabService {
    pub fn default_executor(config: &FabConfig, snapshot: &crate::store::StoreSnapshot) -> Arc<dyn Executor> {
        let art_err_exit = effective_artifact_error_exit(
            snapshot.settings.get("artifact.error_exit"),
            config.extra.get("artifact.error_exit"),
        );
        let tasks_max = live_setting(&snapshot.settings, config, node_runner::TASKS_MAX)
            .and_then(Value::as_u64)
            .filter(|&n| n <= node_runner::MAX_TASKS_MAX)
            .unwrap_or(node_runner::DEFAULT_TASKS_MAX);
        let local: Arc<dyn Executor> = Arc::new(
            LocalProcessExecutor::new(config.data_dir.join("results"), config.default_job_timeout_secs)
                .with_poll(Duration::from_millis(config.executor_poll_ms))
                .with_stop_policy(config)
                .with_env_allowlist(config.child_env_allowlist.clone())
                .with_local_cpu_weight(config.local_cpu_weight)
                .with_local_cgroup_root(config.local_cgroup_root.clone())
                .with_local_host_only(config.local_executor_host.clone())
                .with_artifact_error_exit(art_err_exit)
                .with_tasks_max(tasks_max),
        );
        let local = match visit::VisitExecutor::from_config(config) {
            Some(visits) => {
                let both = node_runner::CompositeExecutor::new(local, Some(Arc::new(visits)));
                for node in snapshot.nodes.values() { let _ = both.handles_node(node); }
                Arc::new(both) as Arc<dyn Executor>
            }
            None => local,
        };
        let nr_cfg = node_runner::NodeRunnerConfig::from_fab_config(config);
        // Also with no ssh executor in fabd.json: a machine may be lent to this fabd at any time (crate::lent).
        let remote: Arc<dyn Executor> = Arc::new(node_runner::NodeRunnerExecutor::from_fab_config(config, nr_cfg, snapshot));
        let comp = node_runner::CompositeExecutor::new(local, Some(remote));
        for node in snapshot.nodes.values() { let _ = comp.handles_node(node); }
        Arc::new(comp)
    }

    pub fn open(mut config: FabConfig) -> Result<Self, FabError> {
        let store = SqliteStore::open(&config)?;
        config.domain_id = store.snapshot().domain_id.clone();
        Self::with_store(config, Box::new(store))
    }

    /// `open`, with `ready` run before the first round. A node's row holds no cores, so `fabd serve` gives the nodes their
    /// facts here: a round before that read a retry's finish for one core and failed it for good.
    pub fn open_ready(mut config: FabConfig, ready: impl FnOnce(&Self) -> Result<(), FabError>) -> Result<Self, FabError> {
        config.rounds_wait = true;
        let svc = Self::open(config)?;
        ready(&svc)?;
        svc.start_rounds()?;
        Ok(svc)
    }

    pub fn with_store(config: FabConfig, store: Box<dyn FabStore>) -> Result<Self, FabError> {
        let executor = Self::default_executor(&config, store.snapshot());
        Self::with_components(config, store, executor)
    }

    /// Construct a `FabService` with custom store and executor.
    pub fn with_components(config: FabConfig, store: Box<dyn FabStore>, executor: Arc<dyn Executor>) -> Result<Self, FabError> {
        let prober: Arc<dyn NodeProber> = Arc::new(LocalHostProber::for_config(&config));
        Self::with_executor_and_prober(config, store, executor, prober)
    }

    /// Construct a `FabService` on `store` with `executor` and a custom `NodeProber` (e.g. remote/test prober);
    /// `tests/common/file_store.rs` builds one from these two doors.
    pub fn with_executor_and_prober(config: FabConfig, store: Box<dyn FabStore>, executor: Arc<dyn Executor>, prober: Arc<dyn NodeProber>) -> Result<Self, FabError> {
        std::fs::create_dir_all(&config.data_dir)?;
        let sources = Arc::new(SourceStore::new(config.data_dir.join("repos"), config.data_dir.join("inputs"), config.input_blob_store_max_bytes, config.state_file_mode)?
            .with_input_limits(config.input_max_bytes, config.input_retention_min, config.input_store_min_free_gb));
        let storage = Arc::new(StorageManager::new(config.data_dir.clone()));
        let store_arc = Arc::new(Mutex::new(store));
        let held_by = Arc::downgrade(&store_arc);
        sources.set_input_holds(Arc::new(move || {
            let store = held_by.upgrade()?;
            let guard = store.lock().ok()?;
            Some(guard.snapshot().jobs.values().filter(|j| j.state.is_live())
                .filter_map(|j| j.extra.get("input").and_then(serde_json::Value::as_str).filter(|d| !d.is_empty()).map(|d| (j.project.clone(), d.to_owned())))
                .collect())
        }));
        let engine = Arc::new(JobEngine::new(config.clone(), Arc::clone(&store_arc), executor));
        if config.effective_scheduler_role() != SchedulerRole::Worker {
            // Before the first round and before any request: no attempt of this process exists yet.
            engine.recover_orphans()?;
            engine.rebook_queued()?;
        }
        let policy = Arc::new(PolicyEngine::new(config.clone()));
        let node_runner = Arc::new(node_runner::NodeRunner::for_config(&config));
        let probe_runner = Arc::new(NodeProbeRunner::new(Arc::clone(&store_arc), Arc::clone(&engine), prober, &config)
            .with_remote(Arc::clone(&node_runner)));
        let node_power = (config.effective_scheduler_role() != SchedulerRole::Worker).then(|| {
            let transport = Arc::new(node_power::RunnerTransport::new(Arc::clone(&node_runner), config.node_lifecycle.ssh_timeout_s));
            node_power::NodePower::from_config(&config, Arc::clone(&store_arc), &engine, transport)
        }).flatten().map(Arc::new);
        let node_reboot = (config.effective_scheduler_role() != SchedulerRole::Worker).then(|| {
            let transport = Arc::new(node_reboot::RunnerTransport { runner: Arc::clone(&node_runner) });
            Arc::new(node_reboot::NodeReboot::new(&config, Arc::clone(&store_arc), Arc::clone(&engine), transport, daemon::read_local_boot_id()))
        });
        let node_gc = Arc::new(node_gc::NodeGcBook::new(&config));
        let retention = Arc::new(retention::Retention::new(&config, Arc::clone(&store_arc), Arc::clone(&sources), fleetd_infra::time::clock_synced));
        let mut svc = Self {
            config, store: store_arc, policy, engine, sources, storage, probe_runner, node_runner,
            draining: Arc::new(AtomicBool::new(false)), draining_refusals: Arc::new((Mutex::new(0), Condvar::new())),
            inventory_error: Mutex::new(None),
            admission_closed: Arc::new(AtomicBool::new(false)), admission_reason: Arc::new(Mutex::new(None)),
            acceptor: Mutex::new(None), bridge_acceptor: Mutex::new(None), gateway: Mutex::new(None),
            conn_accounting: Arc::new(Mutex::new(ConnAccounting { principal_conns: BTreeMap::new(), job_waits: BTreeMap::new() })),
            writes_under_way: Default::default(), dispatch: Mutex::new(None), watchdog: Mutex::new(None),
            node_power: None, power: Mutex::new(None), node_reboot: None, reboot: Mutex::new(None), node_gc, retention, node_gc_loop: Mutex::new(None),
        };
        if let Some(owner) = node_power { svc = svc.with_node_power(owner); }
        if let Some(owner) = node_reboot { svc = svc.with_node_reboot(owner); }
        if !svc.config.rounds_wait { svc.start_rounds()?; }
        Ok(svc)
    }

    /// Start the dispatch, watchdog and node power threads (none on a worker).
    fn start_rounds(&self) -> Result<(), FabError> {
        if self.config.effective_scheduler_role() == SchedulerRole::Worker { return Ok(()); }
        fn keep(slot: &Mutex<Option<std::thread::JoinHandle<()>>>, what: &str, thread: std::io::Result<std::thread::JoinHandle<()>>) -> Result<(), FabError> {
            let thread = thread.map_err(|e| FabError::internal(format!("{what} thread: {e}")))?;
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(thread);
            Ok(())
        }
        let rounds = Arc::downgrade(&self.engine);
        keep(&self.dispatch, "dispatch", std::thread::Builder::new().name("fabd-dispatch".to_owned()).spawn(move || JobEngine::run_dispatch_loop(rounds)))?;
        let rounds = Arc::downgrade(&self.engine);
        keep(&self.watchdog, "watchdog", std::thread::Builder::new().name("fabd-watchdog".to_owned()).spawn(move || JobEngine::run_watchdog_loop(rounds)))?;
        if let Some(owner) = &self.node_reboot { keep(&self.reboot, "reboot", node_reboot::NodeReboot::spawn(owner))?; }
        match &self.node_power {
            Some(owner) => keep(&self.power, "power", node_power::NodePower::spawn(owner)),
            None => Ok(()),
        }
    }

    /// Stop and join the background `fabd-dispatch` and `fabd-watchdog` threads (idempotent).
    /// Unlike `engine().stop_dispatch()`, this joins both threads so no in-flight background round can race
    /// subsequent calls, while leaving the attempt pool open for running or later attempts.
    pub fn stop_rounds(&self) {
        self.engine.stop_round_loops();
        if let Some(round) = self.dispatch.lock().ok().and_then(|mut g| g.take()) {
            let _ = round.join();
        }
        if let Some(watch) = self.watchdog.lock().ok().and_then(|mut g| g.take()) {
            let _ = watch.join();
        }
    }

    /// Start the bounded background node probe loop and runner probe pool (idempotent).
    pub fn start_probe_loop(&self) {
        self.node_runner.start_placement_probes();
        self.probe_runner.start();
        self.sync_remote_node_watches();
    }

    /// Stop and join the background node probe loop and retire runner probe pool/watches cleanly.
    pub fn stop_probe_loop(&self) {
        self.probe_runner.stop();
        self.node_runner.stop_placement_probes();
        self.node_runner.close_watches();
    }

    /// Start the periodic `fabd-node-gc` loop: node passes while there is a machine to reach by ssh and
    /// `node.gc_every_s > 0` (never SSH work in local-only unit tests), the state root's retention round always (idempotent).
    pub fn start_node_gc_loop(&self) {
        let book = self.node_gc();
        let nodes = book.policy().gc_every_s > 0;
        if self.config.effective_scheduler_role() == SchedulerRole::Worker
            || book.is_stopped() || self.is_draining()
        {
            return;
        }
        let Ok(mut slot) = self.node_gc_loop.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }
        if nodes {
            let _ = cache_carry::spawn(&book, Arc::clone(&self.store), Arc::clone(&self.node_runner), self.node_power.as_ref().map(Arc::downgrade));
        }
        if let Ok(handle) = node_gc::NodeGcBook::spawn_loop(
            &book,
            Arc::clone(&self.store),
            Arc::clone(&self.node_runner),
            self.node_power.as_ref().map(Arc::downgrade),
            nodes, Arc::clone(&self.retention),
        ) {
            *slot = Some(handle);
        }
    }

    /// Stop and join the periodic `fabd-node-gc` loop thread cleanly.
    pub fn stop_node_gc_loop(&self) {
        self.node_gc().stop();
        let handle = self.node_gc_loop.lock().ok().and_then(|mut g| g.take());
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    /// Return the service's `<state_root>/node-gc.json` book.
    pub fn node_gc(&self) -> Arc<node_gc::NodeGcBook> {
        Arc::clone(&self.node_gc)
    }

    fn sync_remote_node_watches(&self) {
        let hosts = self.probe_runner.remote_hosts();
        if hosts.is_empty() { return; }
        self.node_runner.watch(&hosts, Arc::new(|| {}));
        for h in &hosts {
            if self.node_runner.watch_ready(h) {
                let _ = self.node_runner.read_op(h, node_runner::NodeReadOp::Vitals, None);
            }
        }
    }

    /// `NodeProbeRunner::fence_left`.
    pub(crate) fn fence_left_nodes(&self) -> Result<Vec<String>, FabError> { self.probe_runner.fence_left() }

    /// Run one bounded parallel probe sweep across all registered handled nodes.
    pub fn probe_once(&self) { self.probe_runner.probe_once(); }
    pub fn config(&self) -> &FabConfig { &self.config }

    fn rpc_context<'a>(&'a self, gateway: Option<&'a Arc<crate::door_bridge::GatewayDaemon>>) -> RpcContext<'a> {
        RpcContext {
            config: &self.config,
            store: &self.store,
            policy: &self.policy,
            engine: &self.engine,
            sources: &self.sources,
            storage: &self.storage,
            conn_accounting: &self.conn_accounting,
            writes_under_way: &self.writes_under_way,
            admission_closed: &self.admission_closed,
            inventory_error: &self.inventory_error,
            admission_reason: &self.admission_reason,
            gateway,
            node_power: self.node_power.as_ref(),
            node_reboot: self.node_reboot.as_ref(),
            node_gc: &self.node_gc,
            node_runner: &self.node_runner,
        }
    }

    /// A value the fab settings file holds put in force as config.set's is (crate::site_settings); None: nothing sets the key any
    /// more, so what reads it live reads its default.
    pub(crate) fn put_site_setting(&self, key: &str, value: Option<Value>) -> Result<(), String> {
        let Some(value) = value else {
            return RpcDispatcher::put_back(&self.rpc_context(None), key, None).map(|_| ()).map_err(|e| e.message);
        };
        RpcDispatcher::put_setting(&self.rpc_context(None), key, value, None).map(|_| ()).map_err(|e| e.message)
    }
    pub fn store(&self) -> Arc<Mutex<Box<dyn FabStore>>> { Arc::clone(&self.store) }
    pub fn engine(&self) -> Arc<JobEngine> { Arc::clone(&self.engine) }
    /// Install `owner` as this service's node power: `fab sleep`, `fab down`, `fab up` and `fab wake` answer through it.
    /// The constructor installs the owner over the node runner and then starts its round; a fixture installs one over
    /// its fake providers and ssh and drives the rounds itself. An owner already installed is stopped first.
    pub fn with_node_power(mut self, owner: Arc<node_power::NodePower>) -> Self {
        if let Some(old) = self.node_power.take() {
            old.stop();
        }
        if let Some(round) = self.power.get_mut().ok().and_then(Option::take) {
            let _ = round.join();
        }
        self.node_power = Some(owner);
        self
    }
    /// Install `owner` as this service's planned restarts (`fab maint reboot`), as `with_node_power` does its own: a fixture
    /// installs one over its fake boxes and drives the rounds itself.
    pub fn with_node_reboot(mut self, owner: Arc<node_reboot::NodeReboot>) -> Self {
        if let Some(old) = self.node_reboot.replace(owner) { old.stop(); }
        if let Some(round) = self.reboot.get_mut().ok().and_then(Option::take) { let _ = round.join(); }
        self
    }
    pub fn sources(&self) -> Arc<SourceStore> { Arc::clone(&self.sources) }
    pub fn storage(&self) -> Arc<StorageManager> { Arc::clone(&self.storage) }
    pub fn is_draining(&self) -> bool { self.draining.load(Ordering::SeqCst) }
    pub fn attach_gateway(&self, gw: Arc<door_bridge::GatewayDaemon>) {
        if let Ok(mut g) = self.gateway.lock() { *g = Some(gw); }
    }
    pub fn stop_gateway(&self) {
        let gw = self.gateway.lock().ok().and_then(|mut g| g.take());
        if let Some(gw) = gw { gw.stop(); }
    }
    pub fn sync_gateway_keys(&self) -> Result<(), FabError> {
        let gw = self.gateway.lock().ok().and_then(|g| g.clone());
        let Some(gw) = gw else { return Ok(()); };
        let rows: Vec<(String, String)> = {
            let guard = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            guard.snapshot().principals.values().filter(|p| p.active)
                .flat_map(|p| p.keys.iter().filter(|k| !k.revoked).map(|k| (k.key_id.clone(), k.public_key_hex.clone())))
                .collect()
        };
        gw.write_keys(&rows)
    }

    fn record_draining_refusal(&self) {
        let (lock, cvar) = &*self.draining_refusals;
        if let Ok(mut count) = lock.lock() {
            *count = count.saturating_add(1);
            cvar.notify_all();
        }
    }

    /// Number of wire connections that received a `DRAINING` refusal from this service.
    pub fn draining_refusals(&self) -> u64 {
        let (lock, _) = &*self.draining_refusals;
        lock.lock().map(|g| *g).unwrap_or(0)
    }

    /// Block until at least `min_count` wire connections have received a `DRAINING` refusal,
    /// or `timeout` elapses. Returns `true` if the count reached `min_count`.
    pub fn wait_for_draining_refusal(&self, min_count: u64, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.draining_refusals;
        let deadline = Instant::now() + timeout;
        let Ok(mut count) = lock.lock() else {
            return false;
        };
        while *count < min_count {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let Ok((guard, wait_res)) = cvar.wait_timeout(count, remaining) else {
                return false;
            };
            count = guard;
            if wait_res.timed_out() {
                return *count >= min_count;
            }
        }
        true
    }

    /// Initiate graceful SIGTERM drain: wake parked `job.wait` calls immediately, keep accepting
    /// new dials to answer `DRAINING` with remaining `wait_s` while in-flight calls drain, then
    /// stop the accept loop and unlink the socket it created.
    pub fn begin_drain(&self) {
        self.drain_listeners(None);
    }

    fn drain_listeners(&self, deadline: Option<Instant>) {
        for listener in [&self.bridge_acceptor, &self.acceptor] {
            if let Some(acc) = listener.lock().ok().and_then(|g| g.clone()) {
                match deadline {
                    Some(until) => acc.mark_draining_until(until),
                    None => acc.mark_draining(),
                }
            }
        }
        self.draining.store(true, Ordering::SeqCst);
        // Fence launches and hand off running node attempts before waiting for background
        // work. A restart is not a cancellation and needs no per-job SSH call under the store lock.
        self.engine.begin_drain();
        self.engine.notify_drain();
        if let Some(owner) = &self.node_power {
            owner.stop();
        }
        if let Some(owner) = &self.node_reboot { owner.stop(); }
        self.node_gc().stop();
        self.probe_runner.stop();
        self.node_runner.stop_placement_probes();
        self.node_runner.close_watches();
        // Out of the lock before the drain, so the counters and serve_unix's own end never wait on it.
        let acceptor = self.acceptor.lock().ok().and_then(|g| g.clone());
        let bridge_acceptor = self.bridge_acceptor.lock().ok().and_then(|g| g.clone());
        if let Some(acc) = bridge_acceptor {
            acc.drain_and_stop();
        }
        if let Some(acc) = acceptor {
            acc.drain_and_stop();
        }
    }

    /// Admitted connections currently in the active call pool (0 when not serving).
    pub fn active_connections(&self) -> usize {
        self.acceptor
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|a| a.active()))
            .unwrap_or(0)
    }

    /// Long-poll connections currently parked in the wait pool (0 when not serving).
    pub fn waiting_connections(&self) -> usize {
        self.acceptor
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|a| a.waiting()))
            .unwrap_or(0)
    }

    pub fn writer_epoch(&self) -> Result<u64, FabError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| FabError::internal("store lock poisoned"))?;
        Ok(guard.writer_epoch())
    }

    /// The principal a wire call proved: the active holder of the signing key, or `""` (no caller) when the call
    /// carried no proof or its key is held by nobody. `""` names no principal, so every op but `ping` refuses it.
    fn principal_for_key(&self, proved_key: Option<&str>) -> Result<String, FabError> {
        let Some(key) = proved_key else {
            return Ok(String::new());
        };
        let guard = self
            .store
            .lock()
            .map_err(|_| FabError::internal("store lock poisoned"))?;
        Ok(guard
            .principal_for_key(key)
            .map(|p| p.name.clone())
            .unwrap_or_default())
    }

    /// The active principal holding an unrevoked signing key with `key_id` (`bridge.sock`).
    fn principal_for_key_id(&self, key_id: &str) -> Result<Option<String>, FabError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| FabError::internal("store lock poisoned"))?;
        Ok(guard
            .principal_for_key_id(key_id)
            .map(|p| p.name.clone()))
    }

    /// The active domain-admin principal holding bearer digest `token_sha256`, if any.
    fn principal_for_token_sha256(&self, token_sha256: &str) -> Result<Option<String>, FabError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| FabError::internal("store lock poisoned"))?;
        Ok(guard
            .principal_for_token_sha256(token_sha256)
            .map(|p| p.name.clone()))
    }

    /// Re-verify a connection's authenticating bridged key or bearer token on every RPC / mux call.
    fn verify_conn_cred(&self, cred: Option<&ConnCred>) -> Result<Option<String>, FabError> {
        if cred.is_none() { return Ok(None); }
        Self::cred_principal(self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?.as_ref(), cred)
    }

    fn cred_principal(store: &dyn FabStore, cred: Option<&ConnCred>) -> Result<Option<String>, FabError> {
        match cred {
            Some(ConnCred::BridgedKey(kid)) => store.principal_for_key_id(kid).map(|p| Some(p.name.clone()))
                .ok_or_else(|| FabError::unauthorized("this key is revoked")),
            Some(ConnCred::BearerToken(digest)) => store.principal_for_token_sha256(digest).map(|p| Some(p.name.clone()))
                .ok_or_else(|| FabError::unauthorized("unknown or revoked credential")),
            None => Ok(None),
        }
    }

    /// Direct in-process RPC dispatch (used by wire server and black-box tests).
    pub fn dispatch(&self, actor: &str, op: &str, params: Value) -> Result<Value, FabError> {
        self.dispatch_with_raw(actor, op, params, None)
            .map(|(v, _)| v)
    }

    /// RPC dispatch with optional raw trailing upload bytes and optional raw trailing response bytes.
    pub fn dispatch_with_raw(
        &self,
        actor: &str,
        op: &str,
        params: Value,
        raw_bytes: Option<Vec<u8>>,
    ) -> Result<(Value, Option<Vec<u8>>), FabError> {
        let has_idempotency = params
            .get("idempotency_key")
            .or_else(|| params.get("key"))
            .and_then(Value::as_str)
            .is_some();
        if self.is_draining() {
            return Err(FabError::draining(op, is_resend_safe(op, has_idempotency)));
        }
        let grant_target = (op == "admin.grant.add")
            .then(|| params.get("principal").and_then(Value::as_str).map(str::to_owned))
            .flatten();
        let gw_ref = self.gateway.lock().ok().and_then(|g| g.clone());
        let ctx = self.rpc_context(gw_ref.as_ref());
        let res = RpcDispatcher::dispatch_with_raw(&ctx, actor, op, params, raw_bytes);
        match &res {
            Err(err) if err.code == ErrorCode::Forbidden && err.message.contains(" \u{2014} ask @") => {
                let caller = self.principal_seat_name(actor);
                crate::refusal_notice::notify_refusal(&self.config, &caller, &format!("fab:{op}"), &err.message);
            }
            Ok(_) if op == "admin.grant.add" => {
                if let Some(target) = grant_target.as_deref() {
                    let caller = self.principal_seat_name(target);
                    let granter = self.principal_seat_name(actor);
                    crate::refusal_notice::notify_grant_added(&self.config, &caller, &granter);
                }
            }
            _ => {}
        }
        res
    }

    fn principal_seat_name(&self, actor: &str) -> String {
        self.store
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .get_principal(actor)
                    .and_then(|p| p.extra.get("display_name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| actor.to_owned())
    }

    /// Serve a single framed connection (1 `hello` + 1 `op` over `u32` BE frames).
    pub fn serve_stream<S: WireStream>(&self, stream: &mut S) -> Result<(), FabError> {
        self.serve_stream_with_slot(stream, None)
    }

    fn resolve_wire_actor(&self, proved_key: Option<&str>, hello_principal: Option<&str>, claimed_actor: Option<&str>) -> Result<String, FabError> {
        let key_principal = match proved_key {
            Some(pk) => {
                let name = self.principal_for_key(Some(pk))?;
                if name.is_empty() { return Err(FabError::unauthorized("public_key is not registered to any active principal")); }
                Some(name)
            }
            None => None,
        };
        let actor = match (key_principal, hello_principal) {
            (Some(kp), Some(hp)) if kp != hp => return Err(FabError::unauthorized(format!("hello token principal '{hp}' disagrees with signed key principal '{kp}'"))),
            (Some(kp), _) => kp,
            (None, Some(hp)) => hp.to_owned(),
            (None, None) => return Err(FabError::unauthorized("request requires signed auth (public_key and signature) or hello token")),
        };
        if let Some(claim) = claimed_actor {
            if claim != actor { return Err(FabError::unauthorized(format!("claimed actor '{claim}' disagrees with proved principal '{actor}'"))); }
        }
        Ok(actor)
    }

    #[allow(clippy::too_many_arguments)]
    fn serve_wait_mux<S: WireStream>(&self, stream: &mut S, peer: Peer, actor: &str, cred: Option<&ConnCred>, params: Value, slot: Option<&AdmissionSlot>, principal_guard: &std::cell::RefCell<Option<BucketGuard>>) -> Result<(), FabError> {
        let (width, max_frame) = (self.config.wait_mux_max_jobs, self.config.max_frame_bytes);
        let conn_limit = self.config.max_connections_per_principal.min(self.config.max_connections.saturating_sub(1).max(1));
        if width == 0 { return Err(FabError::bad_request("job.wait.mux is disabled")); }
        let obj = params.as_object().filter(|m| m.len() == 1).ok_or_else(|| FabError::bad_request("job.wait.mux requires a project"))?;
        let project = obj.get("project").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("job.wait.mux requires a project"))?;
        self.verify_conn_cred(cred)?;
        self.verify_peer_for_actor(peer, actor)?;
        // The mux skips ordinary RPC dispatch. Resolve the same display name once and pin the ID for every wait.
        let project = {
            let g = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            self.policy.ensure_credential_stands(g.as_ref(), actor)?;
            let project = RpcDispatcher::canonical_project(g.snapshot(), project);
            let visible = g.snapshot().projects.contains_key(project) && (self.policy.ensure_domain_admin(g.as_ref(), actor).is_ok()
                || g.snapshot().grants.iter().any(|gr| !gr.revoked && gr.principal == actor && gr.project.as_deref().is_none_or(|p| p == "*" || p == project) && matches!(gr.capability.as_str(), "*" | "job.read")));
            if !visible { return Err(FabError::forbidden("DENIED")); }
            project.to_owned()
        };
        drop(principal_guard.borrow_mut().take());
        if let Some(s) = slot { if !s.park() { return Err(stream_full("waits", self.config.max_waits)); } }
        wire::write_frame(stream, &json!({"ok": true, "max_jobs": width}), max_frame)?;
        let waiter = self.engine.job_feed().open();
        let (inbox, mut reads) = (waiter.inbox(), stream.reader()?);
        let reader = std::thread::Builder::new().name("fabd-wait-mux".to_owned()).spawn(move || {
            while let Ok(frame) = wire::read_frame::<_, Value>(&mut reads, 4096) {
                if !inbox.push(frame, width) { break; }
            }
            inbox.end();
        })?;
        let served = self.hold_waits(stream, peer, waiter, actor, cred, &project, conn_limit);
        stream.end_reads();
        let _ = reader.join();
        served
    }

    /// The waits of one `job.wait.mux` stream, all held at once. Each turn takes the store lock once for all it has to
    /// read, and between turns the stream sleeps: a waiting job costs a turn when it is asked for, when it changes and
    /// when its timeout ends; a followed log (`job_log`) is looked at besides, without the store. Each turn judges the caller's key and standing again, and a change to them is a turn of its
    /// own: a credential revoked ends the waits it holds. The stream ends with its caller, at a drain, or after `wait.max_ms` with no wait on it.
    #[allow(clippy::too_many_arguments)]
    fn hold_waits<S: WireStream>(&self, stream: &mut S, peer: Peer, mut waiter: job_feed::Waiter, actor: &str, cred: Option<&ConnCred>, project: &str, conn_limit: usize) -> Result<(), FabError> {
        // Naming a job makes nobody its follower: `follower` comes with the first look that finds the caller may read it.
        struct Member<'a> { job: String, seen: Option<u64>, until: Instant, follower: Option<engine::FollowerGuard<'a>>, log: Option<job_log::LogWait>, _charge: BucketGuard }
        let (width, max_frame, idle) = (self.config.wait_mux_max_jobs, self.config.max_frame_bytes, Duration::from_millis(self.config.job_wait_max_ms));
        let mut members: BTreeMap<u64, Member<'_>> = BTreeMap::new();
        let mut idle_until = Instant::now() + idle;
        waiter.vouch(self.engine.lock_store()?.snapshot(), actor);
        loop {
            let next_look = members.values().any(|m| m.log.is_some()).then(|| Instant::now() + job_log::LOOK);
            let turn = waiter.take(members.values().map(|m| m.until).chain(next_look).min().unwrap_or(idle_until));
            let now = Instant::now();
            if turn.over || self.is_draining() || (members.is_empty() && turn.frames.is_empty() && now >= idle_until) { return Ok(()); }
            let mut look: std::collections::BTreeSet<u64> = members.iter().filter(|(id, m)| m.until <= now || turn.ready.contains(*id)).map(|(id, _)| *id).collect();
            let mut answers: Vec<(u64, Result<Value, FabError>)> = Vec::new();
            let as_job = |job: &crate::store::JobRecord, view: &crate::store::StoreSnapshot| {
                json!({"job": crate::server::job_doc_with_snapshot(&self.engine, job, view)})
            };
            for frame in turn.frames {
                let Some(id) = frame.get("id").and_then(Value::as_u64).filter(|i| *i > 0) else { return Ok(()) };
                match frame.get("op").and_then(Value::as_str) {
                    Some("cancel") => { waiter.unwatch(id); members.remove(&id); look.remove(&id); }
                    Some(op @ ("wait" | "log")) if !members.contains_key(&id) => {
                        let Some(job) = frame.get("job").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                            answers.push((id, Err(FabError::bad_request("missing job"))));
                            continue;
                        };
                        if members.len() >= width {
                            answers.push((id, Err(FabError::new(ErrorCode::Backpressure, "wait.mux_max_jobs"))));
                            continue;
                        }
                        let charge = match acquire_bucket(&self.conn_accounting, actor, Some(job), conn_limit) {
                            Ok(g) => g,
                            Err(e) => { answers.push((id, Err(e))); continue; }
                        };
                        let log = match (op == "log").then(|| job_log::LogWait::asked(&frame)).transpose() {
                            Ok(log) => log,
                            Err(e) => { answers.push((id, Err(e))); continue; }
                        };
                        let seen = frame.get("seen_revision").and_then(Value::as_u64);
                        let timeout_ms = frame.get(if op == "log" { "wait_ms" } else { "timeout_ms" }).and_then(Value::as_u64).unwrap_or(self.config.job_wait_default_timeout_ms).min(self.config.job_wait_max_ms);
                        members.insert(id, Member { job: job.to_owned(), seen, until: now + Duration::from_millis(timeout_ms), follower: None, log, _charge: charge });
                        look.insert(id);
                    }
                    _ => return Ok(()),
                }
            }
            let mut stands = Ok(());
            if !look.is_empty() || turn.ready.contains(&job_feed::CALLER) {
                let guard = self.engine.lock_store()?;
                stands = Self::cred_principal(guard.as_ref(), cred)
                    .and_then(|_| self.policy.ensure_credential_stands(guard.as_ref(), actor))
                    .and_then(|()| self.verify_peer_for_actor(peer, actor));
                if stands.is_err() { look = members.keys().copied().collect(); } // a caller cut off loses every wait, and the stream
                for id in look {
                    let Some(m) = members.get_mut(&id) else { continue };
                    let job_id = m.job.as_str();
                    // A job the mux's project cannot read, or no job at all, is DENIED here; a finished job past the
                    // store's load window is read from the store (policy authorize_job), as a loaded finished job is.
                    let read = stands.clone().and_then(|()| self.policy.authorize_job(guard.as_ref(), actor, "job.read", job_id, Some(project)))
                        .map_err(|e| if e.code == ErrorCode::NotFound { FabError::forbidden("DENIED") } else { e });
                    let answer = match read {
                        Err(e) => Err(e),
                        Ok(beyond) => {
                            let view = beyond.as_ref().unwrap_or_else(|| guard.snapshot());
                            match view.jobs.get(job_id) {
                                None => Err(FabError::forbidden("DENIED")),
                                Some(job) if job.state.is_terminal() => {
                                    if let Some(follower) = &mut m.follower { follower.terminal = true; }
                                    if let Some(log) = &mut m.log { log.job = Some(job.clone()); continue; }
                                    Ok(as_job(job, view))
                                }
                                Some(job) => {
                                    m.follower.get_or_insert_with(|| self.engine.follow(job_id));
                                    if let Some(log) = &mut m.log {
                                        // Read again when the record changes: its attempt may be another, or it ended.
                                        log.job = Some(job.clone());
                                        waiter.unwatch(id);
                                        waiter.watch(guard.snapshot(), id, job_id, Some(job.revision));
                                        continue;
                                    }
                                    if m.seen == Some(job.revision) && m.until > now {
                                        waiter.watch(guard.snapshot(), id, job_id, m.seen);
                                        continue;
                                    }
                                    Ok(as_job(job, view))
                                }
                            }
                        }
                    };
                    answers.push((id, answer));
                }
            }
            if stands.is_ok() {
                // After the store's lock: a log is read from its file here, and a job read as ended has its whole log there.
                for (id, m) in &mut members {
                    let Some(log) = &mut m.log else { continue };
                    if let Some(answer) = log.look(&self.engine, &self.config, m.until <= now) { answers.push((*id, answer)); }
                }
            }
            for (id, answer) in answers {
                waiter.unwatch(id);
                members.remove(&id);
                let reply = match answer {
                    Ok(mut said) => { said["id"] = json!(id); said["ok"] = json!(true); said }
                    Err(e) => json!({"id": id, "ok": false, "error": e.code.as_str(), "detail": e.message}),
                };
                if wire::write_frame(stream, &reply, max_frame).is_err() { return Ok(()); }
            }
            if stands.is_err() { return Ok(()); }
            if members.is_empty() { idle_until = Instant::now() + idle; }
        }
    }

    fn enrolled_seat_for_peer_uid(&self, uid: u32) -> Result<Option<String>, FabError> {
        let Some(path) = self.config.fleet_settings.as_deref() else {
            return Ok(None);
        };
        let policy = fleetd_infra::os_user::IsolationPolicy::load_from_settings_file(path)
            .map_err(|e| FabError::unauthorized(format!("isolated-seat settings unreadable: {e}")))?;
        let served_uid = fab_os_user_served_uid();
        policy
            .seat_for_peer_uid(uid, served_uid, &fab_os_user_lookup)
            .map_err(|e| FabError::unauthorized(format!("isolated-seat UID mapping error: {e}")))
    }

    fn admit_peer(&self, peer: Peer) -> bool {
        peer.admitted(|uid| matches!(self.enrolled_seat_for_peer_uid(uid), Ok(Some(_))))
    }

    fn verify_peer_for_actor(&self, peer: Peer, actor: &str) -> Result<(), FabError> {
        match peer {
            Peer::Same => Ok(()),
            Peer::Other(uid) => match self.enrolled_seat_for_peer_uid(uid)? {
                Some(enrolled) if enrolled == actor => Ok(()),
                Some(_) => Err(FabError::unauthorized(format!(
                    "peer uid {uid} does not match authenticated isolated seat '{actor}'"
                ))),
                None => Err(FabError::unauthorized(format!(
                    "peer uid {uid} is not enrolled for isolated seat access"
                ))),
            },
        }
    }

    fn socket_mode(&self) -> u32 {
        self.config
            .fleet_settings
            .as_deref()
            .map(fleetd_infra::os_user::socket_mode_for_settings_file)
            .unwrap_or(fleetd_infra::os_user::SOCKET_MODE_PRIVATE)
    }

    /// Serve a single framed connection with an optional shared accept-loop [`AdmissionSlot`].
    /// Long-poll ops (`job.wait`) park their slot in the wait pool so they never starve fast ops.
    pub fn serve_stream_with_slot<S: WireStream>(&self, stream: &mut S, slot: Option<&AdmissionSlot>) -> Result<(), FabError> {
        let peer = slot.map(AdmissionSlot::peer).unwrap_or(Peer::Same);
        self.serve_stream_inner(stream, slot, peer, None)
    }

    /// Serve a single framed connection under an explicit [`Peer`] (used to verify `Peer::Other(uid)` end to end).
    #[cfg(test)]
    fn serve_stream_with_peer<S: WireStream>(&self, stream: &mut S, peer: Peer) -> Result<(), FabError> {
        self.serve_stream_inner(stream, None, peer, None)
    }

    /// Serve a single bridged connection from `bridge.sock`: reads the forced-command handshake
    /// frame `{"op": "bridge", "key": "<key_id>"}` first, resolves and re-verifies the principal
    /// by `key_id` on hello and every op, ignoring caller-supplied `hello.token` and `request.auth`.
    pub fn serve_bridge_stream_with_slot<S: WireStream>(&self, stream: &mut S, slot: Option<&AdmissionSlot>) -> Result<(), FabError> {
        let frame: Value = wire::read_frame(stream, self.config.max_frame_bytes)?;
        let bridged_key = if frame.get("op").and_then(Value::as_str) == Some("bridge") {
            frame.get("key").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
        } else {
            None
        };
        let peer = slot.map(AdmissionSlot::peer).unwrap_or(Peer::Same);
        self.serve_stream_inner(stream, slot, peer, Some(bridged_key))
    }

    fn serve_stream_inner<S: WireStream>(&self, stream: &mut S, slot: Option<&AdmissionSlot>, peer: Peer, bridged_key: Option<Option<String>>) -> Result<(), FabError> {
        let is_bridged = bridged_key.is_some();
        let (wire_cfg, writer_epoch, draining) = (self.config.wire_config(), self.writer_epoch()?, self.is_draining());
        let conn_limit = self.config.max_connections_per_principal.min(self.config.max_connections.saturating_sub(1).max(1));
        let mut features = vec!["proto:1".into(), "idempotency:fabd-canon/1".into(), "raw-streams".into()];
        if self.config.wait_mux_max_jobs > 0 { features.extend([WAIT_MUX_FEATURE.into(), WAIT_MUX_FOLLOW_FEATURE.into(), WAIT_MUX_HELD_FEATURE.into(), LOG_WAIT_FEATURE.into()]); }
        features.push(gate_calm::PLACEMENT_QUIET_FEATURE.into());
        features.push("speed-floor-source/1".into());
        features.push(job_kinds::FEATURE.into());
        features.push(server::SUBMIT_FIELDS_CLOSED_FEATURE.into());
        if draining { features.push("draining".into()); }
        let mut refused_draining = false;
        let principal_guard = std::cell::RefCell::new(None::<BucketGuard>);
        let conn_cred = std::cell::RefCell::new(None::<ConnCred>);
        let res = handle_connection(
            stream,
            &wire_cfg,
            |hello: &HelloRequest, challenge: &str| {
                if !self.admit_peer(peer) {
                    return Err(FabError::unauthorized("peer uid is not enrolled for isolated seat access"));
                }
                if self.is_draining() {
                    let wait_s = self.acceptor.lock().ok().and_then(|g| g.as_ref().map(|a| drain_wait_s(a.remaining_drain()))).unwrap_or(wire_cfg.drain_wait_s);
                    refused_draining = true;
                    return Err(draining_hello_refusal(wait_s));
                }
                let missing: Vec<&str> = hello.requires.iter().map(String::as_str).filter(|r| !features.iter().any(|f| f == r)).collect();
                if !missing.is_empty() { return Err(FabError::bad_request(format!("MISSING_FEATURE: {}", missing.join(",")))); }
                let hello_principal = if let Some(ref kid_opt) = bridged_key {
                    let kid = kid_opt.as_deref().ok_or_else(|| FabError::unauthorized("this key is revoked"))?;
                    let principal = self.principal_for_key_id(kid)?.ok_or_else(|| FabError::unauthorized("this key is revoked"))?;
                    *conn_cred.borrow_mut() = Some(ConnCred::BridgedKey(kid.to_owned()));
                    Some(principal)
                } else {
                    match &hello.token {
                        Some(tok) => {
                            let digest = sha256_hex(tok.as_bytes());
                            let principal = self.principal_for_token_sha256(&digest)?.ok_or_else(|| FabError::unauthorized("unknown or revoked credential"))?;
                            *conn_cred.borrow_mut() = Some(ConnCred::BearerToken(digest));
                            Some(principal)
                        }
                        None => None,
                    }
                };
                if let Some(hp) = &hello_principal {
                    self.verify_peer_for_actor(peer, hp)?;
                    *principal_guard.borrow_mut() = Some(acquire_bucket(&self.conn_accounting, hp, None, conn_limit)?);
                }
                Ok(HelloResponse {
                    ok: true, proto: wire_cfg.proto_version, server: SERVER_BANNER.into(),
                    min_proto: wire_cfg.proto_version, max_proto: wire_cfg.proto_version,
                    domain_id: wire_cfg.domain_id.clone(), writer_epoch, draining: false,
                    challenge: challenge.into(), schema_version: wire_cfg.schema_version,
                    features: features.clone(), principal: hello_principal, extra: BTreeMap::new(),
                })
            },
            |proved_key, hello_principal, claimed_actor, op, params, raw_bytes| {
                if op == "ping" {
                    if !self.admit_peer(peer) {
                        return Err(FabError::unauthorized("peer uid is not enrolled for isolated seat access"));
                    }
                    return self.dispatch_with_raw("", op, params, raw_bytes);
                }
                let cred_guard = conn_cred.borrow();
                let verified_principal = self.verify_conn_cred(cred_guard.as_ref())?;
                let eff_hello = verified_principal.as_deref().or(hello_principal);
                let eff_proved = if is_bridged { None } else { proved_key };
                let actor = self.resolve_wire_actor(eff_proved, eff_hello, claimed_actor)?;
                self.verify_peer_for_actor(peer, &actor)?;
                if op == "job.wait" {
                    if let Some(s) = slot { if !s.park() { return Err(stream_full("waits", self.config.max_waits)); } }
                    drop(principal_guard.borrow_mut().take());
                    if let Some(jid) = params.get("job").or_else(|| params.get("job_id")).and_then(Value::as_str) {
                        *principal_guard.borrow_mut() = Some(acquire_bucket(&self.conn_accounting, &actor, Some(jid), conn_limit)?);
                    }
                } else if principal_guard.borrow().is_none() {
                    *principal_guard.borrow_mut() = Some(acquire_bucket(&self.conn_accounting, &actor, None, conn_limit)?);
                }
                self.dispatch_with_raw(&actor, op, params, raw_bytes)
            },
            |stream, proved_key, hello_principal, claimed_actor, params| {
                let cred_guard = conn_cred.borrow();
                let verified_principal = self.verify_conn_cred(cred_guard.as_ref())?;
                let eff_hello = verified_principal.as_deref().or(hello_principal);
                let eff_proved = if is_bridged { None } else { proved_key };
                let actor = self.resolve_wire_actor(eff_proved, eff_hello, claimed_actor)?;
                self.verify_peer_for_actor(peer, &actor)?;
                self.serve_wait_mux(stream, peer, &actor, cred_guard.as_ref(), params, slot, &principal_guard)
            },
        );
        if res.is_ok() && refused_draining { self.record_draining_refusal(); }
        res
    }

    /// Bind and serve the gateway `bridge.sock` Unix socket until `begin_drain()` is called.
    pub fn serve_bridge(self: &Arc<Self>, bridge_sock: &Path) -> Result<(), FabError> {
        if self.is_draining() { return Ok(()); }
        if let Some(parent) = bridge_sock.parent() { std::fs::create_dir_all(parent)?; }
        let mut limits = self.config.accept_limits();
        limits.thread_name = "fabd-bridge".to_owned();
        // bridge.sock trusts pre-authenticated gateway key_id frames; always bind 0600 private.
        let acceptor = Acceptor::bind_with_mode(
            bridge_sock.to_path_buf(),
            fleetd_infra::os_user::SOCKET_MODE_PRIVATE,
            limits,
        )
        .map_err(FabError::internal)?;
        acceptor.keep_threads(KEPT_CONN_THREADS);
        {
            let mut guard = self.bridge_acceptor.lock().map_err(|_| FabError::internal("bridge acceptor lock poisoned"))?;
            *guard = Some(Arc::clone(&acceptor));
        }
        if self.is_draining() { acceptor.stop(); }
        let (svc, svc_drain) = (Arc::clone(self), Arc::clone(self));
        let io = Some(Duration::from_millis(self.config.conn_io_timeout_ms));
        let full_io = Some(Duration::from_millis(self.config.full_refusal_timeout_ms));
        let max_frame = self.config.max_frame_bytes;
        let max_calls = self.config.max_connections;
        let served = acceptor.serve_draining(
            move |slot, mut stream| {
                if stream.set_read_timeout(io).is_err() || stream.set_write_timeout(io).is_err() || !svc.admit_peer(slot.peer()) { return; }
                let _ = svc.serve_bridge_stream_with_slot(&mut stream, Some(&slot));
            },
            move |mut stream| {
                if stream.set_read_timeout(full_io).is_err() || stream.set_write_timeout(full_io).is_err() { return; }
                if wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() && wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() {
                    let _ = wire::write_frame(&mut stream, &stream_full("calls", max_calls).to_wire_json(), max_frame);
                }
            },
            move |mut stream, peer, remaining| {
                if stream.set_read_timeout(full_io).is_err() || stream.set_write_timeout(full_io).is_err() || !svc_drain.admit_peer(peer) { return; }
                if wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() && wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() {
                    let refusal = draining_hello_refusal(drain_wait_s(remaining)).to_wire_json();
                    if wire::write_frame(&mut stream, &refusal, max_frame).is_ok() {
                        svc_drain.record_draining_refusal();
                    }
                }
            },
        );
        if let Ok(mut guard) = self.bridge_acceptor.lock() { *guard = None; }
        if !acceptor.is_closing() { acceptor.stop(); }
        served.map_err(FabError::from)
    }

    /// Bind the configured Unix socket and serve requests through the shared
    /// `fleetd_infra::accept::Acceptor` until `begin_drain()` is called.
    pub fn serve_unix(self: &Arc<Self>, socket_override: Option<&Path>) -> Result<(), FabError> {
        if self.is_draining() {
            return Ok(());
        }
        let sock_path = socket_override.unwrap_or(&self.config.socket_path);
        if let Some(parent) = sock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let acceptor = Acceptor::bind_with_mode(sock_path.to_path_buf(), self.socket_mode(), self.config.accept_limits())
            .map_err(FabError::internal)?;
        acceptor.keep_threads(KEPT_CONN_THREADS);
        {
            let mut guard = self
                .acceptor
                .lock()
                .map_err(|_| FabError::internal("acceptor lock poisoned"))?;
            *guard = Some(Arc::clone(&acceptor));
        }
        if self.is_draining() {
            acceptor.stop();
        }
        if self.config.auto_probe_on_serve && !self.is_draining() {
            self.start_probe_loop();
            self.start_node_gc_loop();
        }
        let svc = Arc::clone(self);
        let svc_drain = Arc::clone(self);
        let io = Some(Duration::from_millis(self.config.conn_io_timeout_ms));
        let full_io = Some(Duration::from_millis(self.config.full_refusal_timeout_ms));
        let max_frame = self.config.max_frame_bytes;
        let max_calls = self.config.max_connections;
        let served = acceptor.serve_draining(
            move |slot, mut stream| {
                if stream.set_read_timeout(io).is_err() || stream.set_write_timeout(io).is_err() {
                    return;
                }
                if !svc.admit_peer(slot.peer()) {
                    return;
                }
                let _ = svc.serve_stream_with_slot(&mut stream, Some(&slot));
            },
            move |mut stream| {
                if stream.set_read_timeout(full_io).is_err()
                    || stream.set_write_timeout(full_io).is_err()
                {
                    return;
                }
                if wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() {
                    let _ =
                        wire::write_frame(&mut stream, &stream_full("calls", max_calls).to_wire_json(), max_frame);
                }
            },
            move |mut stream, peer, remaining| {
                if stream.set_read_timeout(full_io).is_err()
                    || stream.set_write_timeout(full_io).is_err()
                {
                    return;
                }
                // The acceptor's one peer gate, as for an admitted call: another uid is closed unless enrolled.
                if !svc_drain.admit_peer(peer) {
                    return;
                }
                if wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() {
                    let refusal = draining_hello_refusal(drain_wait_s(remaining)).to_wire_json();
                    if wire::write_frame(&mut stream, &refusal, max_frame).is_ok() {
                        svc_drain.record_draining_refusal();
                    }
                }
            },
        );
        if let Ok(mut guard) = self.acceptor.lock() {
            *guard = None;
        }
        self.stop_probe_loop();
        self.stop_node_gc_loop();
        if !acceptor.is_closing() {
            acceptor.stop();
        }
        served.map_err(FabError::from)
    }
}

impl Drop for FabService {
    fn drop(&mut self) {
        self.stop_gateway();
        self.stop_node_gc_loop();
        self.probe_runner.stop();
        self.node_runner.stop_placement_probes();
        self.node_runner.close_watches();
        self.engine.mark_draining();
        self.engine.stop_dispatch();
        if let Some(owner) = &self.node_power {
            owner.stop();
        }
        if let Some(power) = self.power.get_mut().ok().and_then(Option::take) {
            let _ = power.join();
        }
        if let Some(owner) = &self.node_reboot { owner.stop(); }
        if let Some(reboot) = self.reboot.get_mut().ok().and_then(Option::take) { let _ = reboot.join(); }
        self.stop_rounds();
        // Last, because every attempt worker holds its own store Arc: joining them is what lets the store close (and
        // fabd.lock release) with the service instead of after Drop returns, when a reopen would find it still held.
        self.engine.join_attempts();
    }
}

fn stream_full(pool: &str, limit: usize) -> FabError {
    // The refused slot saw a full pool. A later counter read can race a release.
    // Keep the exact detail: older clients match it to decide whether to retry.
    FabError::with_details(ErrorCode::Backpressure, "stream.max_connections",
        json!({ "pool": pool, "held": limit, "limit": limit }))
}

fn drain_wait_s(remaining: Duration) -> u64 {
    (remaining.as_millis().saturating_add(999) / 1000) as u64
}

fn draining_hello_refusal(wait_s: u64) -> FabError {
    FabError::with_details(
        ErrorCode::Draining,
        "fabd is stopping and takes no new call; nothing was asked, dial again",
        json!({ "wait_s": wait_s }),
    )
}

fn always_writes(_request: &Map<String, Value>) -> bool {
    true
}

fn never_writes(_request: &Map<String, Value>) -> bool {
    false
}

/// Request-level `writes` classifier for `WORDS_OP` (`cli.run`) or dynamic fab RPC dispatch:
/// inspects the request's `op` member and fails closed (`true`) when absent.
fn fab_request_writes(request: &Map<String, Value>) -> bool {
    request
        .get("op")
        .and_then(Value::as_str)
        .map(RpcDispatcher::is_mutating_op)
        .unwrap_or(true)
}

impl Duty for FabService {
    /// Fab's resident memory: the engine's per-job maps, the source index, the scratch entries and the connection
    /// accounting.
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        let mut out = self.engine.census();
        out.push(self.sources.census());
        out.push(fleetd_infra::heap::Reading::new("fab.conn_accounting", "lib.rs:ConnAccounting", "open connections").read(&self.conn_accounting, |r, conns| {
            r.entries(conns.principal_conns.len() + conns.job_waits.len())
                .bytes(fleetd_infra::heap::bytes_of(&conns.principal_conns) + fleetd_infra::heap::bytes_of(&conns.job_waits))
        }));
        out
    }

    fn number(&self) -> u8 {
        3
    }

    fn ops(&self) -> &[&'static str] {
        // Duty 3 serves its 82 RPC ops on `fabd.sock` via `fleetd_infra::accept::Acceptor`;
        // `routes-duty1.jsonl` assigns no `fleetd.sock` routes to duty 3.
        &[]
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let params = Value::Object(call.request.clone());
        let actor = if call.op == "ping" {
            ""
        } else {
            call.caller_text("principal_id")
                .or_else(|| call.caller_text("name"))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    Refusal::with(
                        "authentication_required",
                        "duty 3 requires a proved caller (no default identity)",
                    )
                })?
        };
        self.dispatch(actor, call.op, params)
            .map_err(|err| Refusal::with(err.code.as_str(), err.message))
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        if op == WORDS_OP {
            return Some(fab_request_writes);
        }
        if RpcDispatcher::is_mutating_op(op) {
            Some(always_writes)
        } else {
            Some(never_writes)
        }
    }

    fn stop(&self) {
        self.begin_drain();
    }
}

#[cfg(test)]
type FabOsUserLookup = Box<dyn Fn(&str) -> std::io::Result<Option<fleetd_infra::account::PasswdEntry>>>;

#[cfg(test)]
thread_local! {
    static TEST_FAB_SERVED_UID: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    static TEST_FAB_LOOKUP: std::cell::RefCell<Option<FabOsUserLookup>> = const { std::cell::RefCell::new(None) };
}

fn fab_os_user_served_uid() -> u32 {
    #[cfg(test)]
    if let Some(u) = TEST_FAB_SERVED_UID.with(|c| c.get()) {
        return u;
    }
    fleetd_infra::peer::effective_uid()
}

fn fab_os_user_lookup(name: &str) -> std::io::Result<Option<fleetd_infra::account::PasswdEntry>> {
    #[cfg(test)]
    if let Some(res) = TEST_FAB_LOOKUP.with(|c| c.borrow().as_ref().map(|f| f(name))) {
        return res;
    }
    fleetd_infra::os_user::lookup_system_user(name)
}

#[cfg(test)]
mod peer_other_uid_tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    struct ResetFabPeerHooks;
    impl Drop for ResetFabPeerHooks {
        fn drop(&mut self) {
            TEST_FAB_SERVED_UID.with(|c| c.set(None));
            TEST_FAB_LOOKUP.with(|c| *c.borrow_mut() = None);
        }
    }

    fn run_wire_call(
        svc: &FabService,
        peer: Peer,
        token: Option<&str>,
        op: &str,
        params: Value,
    ) -> (Value, Option<Value>) {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let token_owned = token.map(str::to_owned);
        let op_owned = op.to_owned();
        let client_t = std::thread::spawn(move || {
            let mut hello = json!({"proto": 1});
            if let Some(tok) = token_owned {
                hello["token"] = json!(tok);
            }
            wire::write_frame(&mut client, &hello, 65536).unwrap();
            let hello_resp: Value = wire::read_frame(&mut client, 65536).unwrap();
            let op_resp = if hello_resp["ok"] == Value::Bool(true) {
                wire::write_frame(&mut client, &json!({"op": op_owned, "params": params}), 65536).unwrap();
                wire::read_frame(&mut client, 65536).ok()
            } else {
                None
            };
            drop(client);
            (hello_resp, op_resp)
        });
        let _ = svc.serve_stream_with_peer(&mut server, peer);
        drop(server);
        client_t.join().unwrap()
    }

    #[test]
    fn fab_peer_other_uid_admits_only_enrolled_matching_seat_and_rechecks_reconnect() {
        let _reset = ResetFabPeerHooks;
        let dir = std::env::temp_dir().join(format!("g5-fab-peer-uid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings_path = dir.join("fleet-settings.json");
        std::fs::write(
            &settings_path,
            json!({
                fleetd_infra::os_user::ISOLATED_SEATS_KEY: ["seat-a", "seat-b"],
                fleetd_infra::os_user::OS_USER_MAP_KEY: ["seat-a=stage_a", "seat-b=stage_b"],
            })
            .to_string(),
        )
        .unwrap();

        TEST_FAB_SERVED_UID.with(|c| c.set(Some(1000)));
        TEST_FAB_LOOKUP.with(|c| {
            *c.borrow_mut() = Some(Box::new(|name: &str| {
                Ok(match name {
                    "stage_a" => Some(fleetd_infra::account::PasswdEntry {
                        name: "stage_a".into(),
                        uid: 2001,
                        gid: 2001,
                        home: PathBuf::from("/tmp/stage_a"),
                    }),
                    "stage_b" => Some(fleetd_infra::account::PasswdEntry {
                        name: "stage_b".into(),
                        uid: 2002,
                        gid: 2002,
                        home: PathBuf::from("/tmp/stage_b"),
                    }),
                    _ => None,
                })
            }));
        });

        crate::sqlite_store::SqliteStore::initialize(&dir, "fab").unwrap();
        let mut cfg = FabConfig::for_dir(&dir);
        cfg.auto_probe_on_serve = false;
        cfg.fleet_settings = Some(settings_path.clone());
        let svc = FabService::open(cfg).unwrap();
        {
            let mut store = svc.store.lock().unwrap();
            let snap = store.snapshot_mut();
            let mk_tok = |id: &str, raw: &[u8]| crate::store::PrincipalToken {
                token_id: id.into(),
                token_sha256: sha256_hex(raw),
                revoked: false,
                added_ms: 1,
                extra: BTreeMap::new(),
            };
            let mut pa = snap.principals["root"].clone();
            pa.name = "seat-a".into();
            pa.tokens = vec![mk_tok("ta", b"tok-a")];
            let mut pb = snap.principals["root"].clone();
            pb.name = "seat-b".into();
            pb.tokens = vec![mk_tok("tb", b"tok-b")];
            snap.principals.insert("seat-a".into(), pa);
            snap.principals.insert("seat-b".into(), pb);
        }

        // Socket admission gate checks enrolled UIDs only.
        assert!(svc.admit_peer(Peer::Same));
        assert!(svc.admit_peer(Peer::Other(2001)));
        assert!(svc.admit_peer(Peer::Other(2002)));
        assert!(!svc.admit_peer(Peer::Other(2999)));
        assert!(!svc.admit_peer(Peer::Other(0)));

        // Enrolled uid 2001 authenticating as seat-a -> admitted end-to-end.
        let (h, r) = run_wire_call(&svc, Peer::Other(2001), Some("tok-a"), "ping", json!({}));
        assert_eq!(h["ok"], json!(true), "{h}");
        assert_eq!(r.as_ref().and_then(|v| v.get("ok")), Some(&json!(true)), "{r:?}");

        // Cross-seat mismatch: uid 2001 authenticating with seat-b's token -> refused.
        let (h_bad, _) = run_wire_call(&svc, Peer::Other(2001), Some("tok-b"), "ping", json!({}));
        assert_eq!(h_bad["ok"], json!(false), "{h_bad}");

        // Unenrolled uid 2999 -> refused.
        let (h_un, _) = run_wire_call(&svc, Peer::Other(2999), Some("tok-a"), "ping", json!({}));
        assert_eq!(h_un["ok"], json!(false), "{h_un}");

        // Revoke seat-a from isolated_seats -> reconnect immediately refused.
        std::fs::write(
            &settings_path,
            json!({
                fleetd_infra::os_user::ISOLATED_SEATS_KEY: ["seat-b"],
                fleetd_infra::os_user::OS_USER_MAP_KEY: ["seat-a=stage_a", "seat-b=stage_b"],
            })
            .to_string(),
        )
        .unwrap();
        assert!(!svc.admit_peer(Peer::Other(2001)));
        let (h_rev, _) = run_wire_call(&svc, Peer::Other(2001), Some("tok-a"), "ping", json!({}));
        assert_eq!(h_rev["ok"], json!(false), "{h_rev}");

        drop(svc);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
