//! Gen5 Duty 3 (`fleetd-fab`): core daemon, durable epoch-fenced store,
//! capability policy, `u32` BE wire protocol, job engine, storage/worktree/relay,
//! and RPC server with the Duty 4 `LandBridge` seam.

#![forbid(unsafe_code)]

// A unit test that mutates process-wide state (e.g. PATH) runs alone in a child copy of this binary
// (rust/testsupport/alone.rs); declared first so its `alone!()` macro is in scope for every module below.
#[cfg(test)]
#[macro_use]
#[path = "../../../testsupport/alone.rs"]
mod alone;

/// The duty this crate owns, as PLAN.md names it (the front's ledger and typed refusals read it).
pub const DUTY: &str = "fab: jobs, nodes, placement, execution";

pub mod client_cli; pub mod compiler_use; pub mod compute_options; pub mod console_follow; pub mod daemon;
pub mod write_rate;
pub mod docker_gc; pub mod door_bridge; pub mod engine; pub mod fabd_node; pub mod fabd_state; pub mod job_secrets; pub mod jobmeter; pub mod kind_identity;
pub mod measured_speed;
mod node_defaults;
pub mod node_gc;
pub mod node_gc_classes;
pub mod event_ledger; pub mod failures; pub mod finished_history; pub mod gate_calm; pub mod grant_release; pub mod reserves; pub mod land_bridge;
pub mod pass_overs;
pub mod queue_waits;
pub mod resource_meter;
mod requirements;
pub mod node_drain; pub mod node_lifecycle; pub mod node_power; pub mod node_runner; pub mod mirror; pub mod placement_health; pub mod policy; pub mod probe;
pub mod relay; pub mod route_read; pub mod scoreboard; pub mod scoreboard_follow; pub mod server; pub mod sources; pub mod sqlite_store;
pub mod steps; pub mod storage; pub mod store; pub mod test_options; pub mod wire; pub mod worktree;

use crate::engine::{Executor, JobEngine, LocalProcessExecutor};
pub use crate::land_bridge::GateLandBridge;
use crate::policy::PolicyEngine;
use crate::probe::{LocalHostProber, NodeProbeRunner, NodeProber};
use crate::server::{RpcContext, RpcDispatcher};
use crate::sources::SourceStore;
use crate::storage::StorageManager;
use crate::sqlite_store::SqliteStore;
use crate::store::FabStore;
use crate::wire::{
    handle_connection, is_resend_safe, HelloRequest, HelloResponse, WireConfig,
    WireFrameError, SERVER_BANNER,
};
use crate::worktree::WorktreeBroker;
use fleetd_infra::accept::{AcceptLimits, Acceptor, AdmissionSlot, Peer};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::duty::{Call, Duty, Refusal, Writes, WORDS_OP};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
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
/// gen3 fabd/defaults.json `node.scheduler_reserve_threads` (gen3 0d0031cd17): threads the scheduler's own host keeps
/// from jobs. gen5 shipped 0 until 12-09, so a hub that names node.scheduler_host but no reserve lent its last threads.
pub const DEFAULT_SCHEDULER_RESERVE_THREADS: u32 = 2;
/// gen3 fabd/defaults.json `node.floor_patience_s`: how long a soft speed floor holds before it relaxes. gen5 shipped
/// 600 until 12-09.
pub const DEFAULT_NODE_FLOOR_PATIENCE_S: u64 = 300; pub(crate) const DEFAULT_GC_KEEP_DAYS: u64 = 7; pub const DEFAULT_RESERVE_PRIORITIES: &[&str] = &["p0"];
pub const DEFAULT_CLIENT_KEEP_ON_LOSS: bool = true; pub const DEFAULT_CLIENT_KEPT_WALL_MS: u64 = 86_400_000;
pub const DEFAULT_CLIENT_LOST_GRACE_S: u64 = 1800; pub const DEFAULT_CLIENT_KEEP_KINDS: &[&str] = &["land", "keeper", "gate-authority"];
pub const DEFAULT_TARGET_SLOTS_RESERVE: u32 = 1; pub const DEFAULT_DISK_CLAIMS_ENABLED: bool = true;
pub const DEFAULT_LEARNED_SCRATCH_ENABLED: bool = true; pub const DEFAULT_JOB_PRIORITY: &str = "normal";
pub const DEFAULT_JOB_MIN_CORES: u32 = 1; pub const DEFAULT_JOB_MAX_CORES: u32 = 64;
pub const DEFAULT_JOB_MAX_ATTEMPTS: u32 = 3; pub const DEFAULT_JOB_TIMEOUT_SECS: u64 = 1800;
pub const DEFAULT_JOB_WAIT_POLL_MS: u64 = 20; pub const DEFAULT_JOB_WAIT_DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_BOOKING_TTL_SECS: u64 = 3600;
/// Maximum time a booking may wait in DRAINING before ending (`node.book_drain_max_hours`, 12 h).
pub const DEFAULT_BOOKING_DRAIN_MAX_SECS: u64 = 12 * 3600; pub const DEFAULT_STATE_LEASE_TTL_SECS: u64 = 300;
/// gen3 fabd/defaults.json input.blob_store_max_bytes: the hub's input blobs together (64 GiB; 12-12 the hub's / had 213.9 GB
/// free, 145.2 GB once full, under no fab reserve on that disk). input.max_bytes: the most one input holds. input.retention_min:
/// minutes a blob no submit named stays.
pub const DEFAULT_INPUT_BLOB_STORE_MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024; pub const DEFAULT_INPUT_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_INPUT_RETENTION_MIN: u64 = 10080;
/// input.store_min_free_gb (GiB): the inputs' disk keeps this free, never more than 3% of it (SourceStore::keep_disk_floor);
/// an upload evicts unheld inputs to keep it, else refuses. 55 is about 3% of the hub's / (1822.9 GB usable, the share
/// disk.work_refuse_pct 97 keeps on /work); a full 64 GiB store left 145.2 GB (135 GiB) free there on 12-12.
pub const DEFAULT_INPUT_STORE_MIN_FREE_GB: u64 = 55;
pub const DEFAULT_SCRATCH_MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const DEFAULT_DRAIN_POLL_MS: u64 = 25; pub const DEFAULT_DRAIN_WAIT_S: u64 = 30;
/// Calls admitted at once (gen3 fabd/defaults.json:7 `stream.max_connections`).
pub const DEFAULT_MAX_CONNECTIONS: usize = 128; pub const DEFAULT_MAX_CONNECTIONS_PER_PRINCIPAL: usize = 64;
pub const WAIT_MUX_OP: &str = "job.wait.mux"; pub const WAIT_MUX_FEATURE: &str = "job-wait-mux/1";
pub const WAIT_MUX_FOLLOW_FEATURE: &str = "job-wait-mux-follow/1";
/// `job.wait`s parked at once (gen3 fleetd/server.py:215 `Limits.max_waits`; gen3 fabd had no wait pool, its
/// waits stood in `stream.max_connections`). A full pool is refused as gen3 fabd refused a full stream.
pub const DEFAULT_MAX_WAITS: usize = 64; pub const DEFAULT_CONN_STACK_BYTES: usize = 2 << 20;
/// The share of `drain_wait_s` a stop gives calls in flight: all of it (gen3 fabd/server.py:339 `wait_calls`
/// waits the whole `service.drain_s`).
pub const DEFAULT_STOP_DRAIN_FRACTION: f64 = 1.0;
/// A connection's read and write timeout (gen3 fabd/server.py:466 `conn.settimeout(120)`).
pub const DEFAULT_CONN_IO_TIMEOUT_MS: u64 = 120_000;
/// How long the accept thread waits on a full dial's hello before answering it BACKPRESSURE
/// (gen3 fabd/server.py:384 `_refuse_full`: `conn.settimeout(1)`).
pub const DEFAULT_FULL_REFUSAL_TIMEOUT_MS: u64 = 1_000;
/// The longest one `job.wait` parks (gen3 fabd/defaults.json:23 `wait.max_ms`, server.py:2169).
pub const DEFAULT_JOB_WAIT_MAX_MS: u64 = 30_000;
/// The longest a queued job waits for a dispatch round when nothing rings it (gen3 fabd/defaults.json:65
/// `dispatch.inventory_poll_s`: 15).
pub const DEFAULT_DISPATCH_POLL_MS: u64 = 15_000; pub const DEFAULT_PACK_THREADS: u32 = 1;
pub const DEFAULT_OBJECT_HAVES_MAX: usize = 0; pub const DEFAULT_LOG_PAGE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_MAX_RAW_STREAM_BYTES: usize = 256 * 1024 * 1024; pub const DEFAULT_STATE_FILE_MODE: u32 = 0o600;
/// The policy key that sizes every raw upload stream (source.put's git bundle, input.put/blobs/manifest), from
/// DEFAULT_MAX_RAW_STREAM_BYTES up to MAX_RAW_STREAM_BYTES_CEILING. gen3 read the same lever as
/// `source.max_bundle_bytes` (fabd/defaults.json, server.py op_source_put); daemon.rs reads that name alike.
pub const RAW_STREAM_CAP_KEY: &str = "wire.max_raw_stream_bytes";
/// gen3's shipped `source.max_bundle_bytes` (4 GiB). The wire holds a whole raw stream in memory before dispatch, so a
/// site raises the cap at most this far.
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
pub const DEFAULT_WALL_RATIO_MAX_SAMPLES: usize = 512;
/// Gen3 `fabd/defaults.json` `room.*`: what one fleet's relay (`fabd/roomrelay.py`) admits and drains.
pub const DEFAULT_ROOM_POST_MAX_BYTES: u64 = 4096; pub const DEFAULT_ROOM_SENDER_POSTS_PER_MIN: u64 = 30;
pub const DEFAULT_ROOM_POSTS_PER_MIN: u64 = 60; pub const DEFAULT_ROOM_BACKLOG_MAX: u64 = 200;
pub const DEFAULT_ROOM_PULL_MAX: u64 = 50; pub const DEFAULT_ROOM_FINAL_ACK_WINDOW_S: u64 = 300;
pub const DEFAULT_LOCK_FILE_NAME: &str = "fabd.lock"; pub const DEFAULT_STATE_FILE_NAME: &str = "state.json";
pub const DEFAULT_CONFIG_FILE_NAME: &str = "fabd.json";
pub const DEFAULT_SOCKET_FILE_NAME: &str = "fabd.sock"; pub const DEFAULT_CLAIMS_FILE_NAME: &str = ".claims.json";
pub const DEFAULT_DISK_WORK_PATH: &str = "/work"; pub const DEFAULT_DISK_WORK_WARN_PCT: u64 = 90; pub const DEFAULT_DISK_WORK_REFUSE_PCT: u64 = 97;
pub const DEFAULT_RANK_TIE_MARGIN: f64 = 0.2;
/// gen3 fabd/defaults.json `placement.measured_speed_min_wall_s`: a command whose wall at core speed 1.0 is under this is
/// left out of a node's measured speed (its wall is the launch, not the cores).
pub const DEFAULT_MEASURED_SPEED_MIN_WALL_S: u64 = 30;
/// gen3 fabd/defaults.json `placement.measured_speed_half_life_s`: a node's measured-speed comparison weighs 0.5 per this
/// many seconds since its newest run of that work (measured_speed); 0 turns the measured speed off.
pub const DEFAULT_MEASURED_SPEED_HALF_LIFE_S: u64 = 10_800;
/// gen3 fabd/executors.py MEASURED_SPEED_PRIOR: a node's declared speed is worth this many comparisons that agree with it.
pub const DEFAULT_MEASURED_SPEED_PRIOR: f64 = 2.0;
/// gen3 fabd/executors.py MEASURED_SPEED_BOUNDS: the least and most a measured factor moves a node's declared speed.
pub const DEFAULT_MEASURED_SPEED_FACTOR_MIN: f64 = 1.0 / 32.0;
pub const DEFAULT_MEASURED_SPEED_FACTOR_MAX: f64 = 4.0;
/// gen3 fabd/defaults.json `placement.finish_runs_kept`: the newest walls of one work on one node its median reads.
pub const DEFAULT_FINISH_RUNS_KEPT: usize = 12;
/// gen3 fabd/defaults.json `placement.finish_runs_min`: the runs a work needs before its walls are an estimate.
pub const DEFAULT_FINISH_RUNS_MIN: usize = 2;
/// gen3 fabd/defaults.json `placement.finish_wait_max_s`: the longest a job holds for a faster node that is full now.
pub const DEFAULT_FINISH_WAIT_MAX_S: u64 = 120;
/// `placement.gate_min_cores`: scripts/land's LAND_GATE_CORES 12:12 least, the cores a land gate starts on.
pub const DEFAULT_GATE_MIN_CORES: u32 = 12;
/// A family's lean is the setting `placement.family.<family>.prefer` (the family as kind_identity::family_of names it).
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

/// The seeded leans (journal 2026-12-14-fab-placement-rebuild-design.md wave 2 A, from the 12-13 placement audit's family
/// table): a cargo build fills cores; python, the checks runner, cargo check, clippy and go test run on a core's speed.
/// Learned walls override a seed once a kind, or else its family, has placement.finish_runs_min runs.
pub const DEFAULT_FAMILY_PREFER: &[(&str, FamilyLean)] = &[
    ("cargo build", FamilyLean::Wide), ("python3", FamilyLean::Fast), ("python3.14", FamilyLean::Fast),
    ("checks/run", FamilyLean::Fast), ("cargo check", FamilyLean::Fast), ("cargo clippy", FamilyLean::Fast),
    ("go test", FamilyLean::Fast),
];
pub const DEFAULT_JOB_SILENCE_S: u64 = 900;
pub const DEFAULT_JOB_SILENCE_BUSY_CPU_S: u64 = 1;
pub const DEFAULT_JOB_SILENCE_DECLARED_MAX_S: u64 = 86_400;
pub const DEFAULT_JOB_SILENT_SNAPSHOT_BYTES: usize = 65_536;
pub const SILENT_REASON_PREFIX: &str = "SILENT";
pub const SNAPSHOT_ARTIFACT: &str = ".fab-silent/process-snapshot.txt";
/// Gen3 `artifact.error_exit` (`fabd/defaults.json:201`, `fabd/nodejob.py:4183`): exit code assigned when a
/// zero-exit payload fails required artifact collection (nonzero payload exits are preserved unchanged).
pub const DEFAULT_ARTIFACT_ERROR_EXIT: i32 = 97;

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
/// `fab status --waits` (gen3 fabd/defaults.json `read.waits_window_s`, fabd/queuewaits.py): the window a waits read covers
/// when it names none, and the longest one it may name (`read.waits_window_max_s`).
pub const DEFAULT_READ_WAITS_WINDOW_S: u64 = 3600; pub const DEFAULT_READ_WAITS_WINDOW_MAX_S: u64 = 86_400;
pub const DEFAULT_BOOK_ENDED_LIST_HOURS: u64 = 72;
/// How long `fabd serve` waits for the accept thread to bind `fabd.sock` before it prints its banner. gen3 binds
/// synchronously and needs no wait; gen5 binds on a thread and polls, so the ceiling is a named default (no
/// hardcodes, DECISIONS 12-03) and the value a test that watches for readiness derives from — the `BIND_WAIT`
/// literal it replaces was 5 s, short enough that a loaded node outran it before the accept thread came up.
pub const DEFAULT_STARTUP_WAIT_MS: u64 = 20_000;
pub const DEFAULT_CHILD_ENV_ALLOWLIST: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TERM", "TZ", "TMPDIR"];

/// A caller-named path segment (project, repo, rev, worktree slot, scratch name) that stays one level under the
/// root it is joined to: not empty, no separator, no `..`, not absolute (an absolute `join` replaces the root).
pub fn path_segment(seg: &str) -> Result<&str, FabError> {
    if seg.is_empty() || seg.contains(['/', '\\', '\0']) || seg == "." || seg.contains("..") {
        return Err(FabError::bad_request(format!("invalid path segment '{seg}'")));
    }
    Ok(seg)
}

/// Join a single validated path segment under `root`, refusing symlinks or any resolved path
/// that escapes `root`.
pub fn confined_child_path(root: &Path, segment: &str) -> Result<PathBuf, FabError> {
    let seg = path_segment(segment)?;
    let canon_root = std::fs::canonicalize(root)?;
    let candidate = canon_root.join(seg);
    if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() { return Err(FabError::bad_request(format!("path segment '{seg}' resolves through a symlink"))); }
        let canon_cand = std::fs::canonicalize(&candidate)?;
        if !canon_cand.starts_with(&canon_root) || canon_cand == canon_root { return Err(FabError::bad_request(format!("path segment '{seg}' escapes root"))); }
    }
    Ok(candidate)
}

/// Return the canonical path if `path` exists as a non-symlink strict descendant of `root`.
/// Returns `None` if `path` is outside `root`, equals `root`, or is a symlink.
pub fn confined_existing_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let (canon_root, meta) = (std::fs::canonicalize(root).ok()?, std::fs::symlink_metadata(path).ok()?);
    if meta.file_type().is_symlink() { return None; }
    let canon_path = std::fs::canonicalize(path).ok()?;
    (canon_path.starts_with(&canon_root) && canon_path != canon_root).then_some(canon_path)
}

/// Whether a job is admitted to the land/p0 reserve slot (`land_priority` OR `priority` in `reserve_priorities`).
pub fn is_reserve_job(land_priority: bool, priority: &str, reserve_priorities: &[String]) -> bool {
    if land_priority { return true; }
    let trimmed = priority.trim();
    !trimmed.is_empty() && reserve_priorities.iter().any(|p| p.trim().eq_ignore_ascii_case(trimmed))
}

/// gen3 fabd/defaults.json dispatch.priority_order: the priority classes a job may name, highest first. A job's class
/// ranks it inside its dispatch tier (gen3 engine.py:507 priority_rank); a name outside it is refused at submit.
pub const PRIORITY_ORDER: &[&str] = &["p0", "normal", "background"];
/// gen3 dispatch.research_priority: the class `--research` (priority "research") names, admitted only while no higher
/// class was left behind (engine.research_deferrals, hl/157).
pub const RESEARCH_PRIORITY: &str = "background";
/// gen3 policy.py STRICT_REASON_MAX: the longest reason a `--strict WHY` or `--exact WHY` may record.
pub const STRICT_REASON_MAX: usize = 200;

/// gen3 fabd/testoptions.py priority(): the class a submitted priority names ("research" is RESEARCH_PRIORITY; none or
/// blank is DEFAULT_JOB_PRIORITY), or gen3's INVALID text when it names no class in PRIORITY_ORDER.
pub fn priority_class(named: &str) -> Result<String, String> {
    let named = named.trim();
    let class = match named { "" => DEFAULT_JOB_PRIORITY, "research" => RESEARCH_PRIORITY, other => other };
    if PRIORITY_ORDER.contains(&class) { Ok(class.to_owned()) } else { Err(format!("priority must name one of {}", PRIORITY_ORDER.join(", "))) }
}

/// A job's rank in PRIORITY_ORDER (gen3 priority_rank); a stored name outside it ranks last.
pub fn priority_rank(priority: &str) -> usize {
    let p = priority.trim();
    let p = if p.is_empty() { DEFAULT_JOB_PRIORITY } else if p == "research" { RESEARCH_PRIORITY } else { p };
    PRIORITY_ORDER.iter().position(|c| *c == p).unwrap_or(PRIORITY_ORDER.len())
}

pub fn now_ms() -> u64 {
    fleetd_infra::time::unix_now_ns()
        .filter(|&ns| ns > 0)
        .map(|ns| (ns / 1_000_000) as u64)
        .unwrap_or(0)
}

/// RFC 4648 standard base64 encoder (used by `job.log` for Gen3 `fabc` compatibility).
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let (b0, b1, b2) = (chunk[0] as u32, chunk.get(1).copied().unwrap_or(0) as u32, chunk.get(2).copied().unwrap_or(0) as u32);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 0x3f) as usize] as char } else { '=' });
    }
    out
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
    pub job_wait_poll_ms: u64, pub job_wait_default_timeout_ms: u64,
    pub default_booking_ttl_secs: u64, pub booking_drain_max_secs: u64, pub default_state_lease_ttl_secs: u64,
    pub input_blob_store_max_bytes: u64, pub input_max_bytes: u64, pub input_retention_min: u64, pub input_store_min_free_gb: u64, pub scratch_max_bytes: u64,
    pub drain_poll_ms: u64, pub drain_wait_s: u64,
    pub max_connections: usize, pub max_waits: usize, pub conn_stack_bytes: usize,
    pub stop_drain_fraction: f64, pub conn_io_timeout_ms: u64, pub full_refusal_timeout_ms: u64,
    pub job_wait_max_ms: u64, pub dispatch_poll_ms: u64, pub pack_threads: u32,
    pub object_haves_max: usize, pub log_page_bytes: usize, pub max_raw_stream_bytes: usize,
    pub state_file_mode: u32, pub lock_wait_ms: u64, pub lock_poll_ms: u64,
    pub executor_poll_ms: u64, pub child_env_allowlist: Vec<String>,
    pub scheduler_role: SchedulerRole, pub scheduler_host: Option<String>,
    pub scheduler_reserve_threads: u32, pub local_fallback_enabled: bool,
    pub local_cpu_weight: u32, pub node_quarantine_ms: u64,
    pub min_measured_idle_pct: f64, pub max_cpu_pressure_some_pct: f64,
    /// Admission by what is free (fab placement rebuild wave 2 B, JobEngine::admit_cores): an elastic grant is at most
    /// placement.admit_overcommit_max x the node's measured free threads above placement.admit_idle_floor_pct of them;
    /// placement.admit_by_measured false counts every grant whole against claim capacity (the rollback).
    pub admit_overcommit_max: f64, pub admit_idle_floor_pct: f64, pub admit_by_measured: bool,
    /// placement.gate_min_cores: the most of a running land gate's grant its node guarantees (JobEngine::guaranteed_of),
    /// and the idle-resize floor for a non-strict p0 job, up to its ask (JobEngine::p0_idle_floor).
    pub gate_min_cores: u32,
    /// Rank by expected finish (wave 2 A, JobEngine::finish_rank): placement.rank_by_finish_all (false: only a release
    /// follow build ranks by finish, as before), placement.finish_wait_max_s (gen3's bounded hold for a faster node that
    /// is full now; 0 never holds), placement.finish_runs_min (the runs of a kind, else of its family, on a node or anywhere,
    /// before they override its lean) and placement.family.<family>.prefer (wide|fast|any, seeded by DEFAULT_FAMILY_PREFER).
    pub rank_by_finish_all: bool, pub finish_wait_max_s: u64, pub finish_runs_min: usize,
    /// placement.pack_first (wave 3, owner 12-14 12:19Z): inside placement.rank_tie_margin the better waterfall class
    /// (inventory spill_lpc, 0 first) and then the busier node by measured use take the job, so the best box fills before work
    /// spills down the waterfall and an idle box stays idle (autosleep); false breaks near-ties by declared capacity, as before.
    pub pack_first: bool,
    /// placement.pack_sleepable_last (12-15): inside that band, after the class and before the busier node, an always-on node
    /// takes the job before one autosleep can turn off (node_power::can_autosleep), so the node that can sleep drains and does.
    pub pack_sleepable_last: bool,
    pub family_prefer: BTreeMap<String, FamilyLean>,
    pub measured_gate_enabled: bool, pub reading_max_age_ms: u64,
    pub local_cgroup_root: Option<PathBuf>, pub local_executor_host: Option<String>,
    pub probe_timeout_ms: u64, pub probe_interval_ms: u64, pub probe_initial_delta_ms: u64, pub first_probe_deadline_ms: u64,
    pub wall_ratio_max_samples: usize, pub auto_probe_on_serve: bool,
    pub room_post_max_bytes: u64, pub room_sender_posts_per_min: u64,
    pub room_posts_per_min: u64, pub room_backlog_max: u64,
    pub room_pull_max: u64, pub room_final_ack_window_s: u64,
    #[serde(skip)] pub memory_policy: node_runner::PlacementMemoryPolicy,
    #[serde(skip)] pub disk_policy: compiler_use::DiskClaimPolicy,
    #[serde(skip)] pub book_policy: compiler_use::BookPolicy,
    #[serde(skip)] pub grant_policy: grant_release::GrantReleasePolicy,
    #[serde(skip)] pub dispatch_caps: grant_release::DispatchCaps,
    pub compute_memory_percent: f64,
    pub shell_compiler_use: compiler_use::ShellCompilerUse, pub compiler_use_default: compiler_use::CompilerUseDefault,
    pub target_slot_max_gb: u64,
    pub dispatch_class_first: Vec<String>, pub push_proof_key_prefix: String,
    pub admit_io_pressure_max_pct: f64, pub stall_psi_scope: String,
    /// `placement.host_io_pressure_max_pct` (default 25; 0 turns it off): under stall_psi_scope fab, a node whose host-wide
    /// I/O full avg60 is past this bar reads stalled at that figure though fab's own slices read calm (probe::StallScope).
    /// It sits above the slice bar: a busy fast box's writeback (the fastest node 12-14, 12-17 % with one fab job) still places.
    pub host_io_pressure_max_pct: f64,
    pub job_tmp_min_mb: u64, pub disk_full_requeue: bool,
    /// `job.restart_requeue` (default true): at open, a RUNNING job this fabd's last process ran, whose node no longer runs
    /// its attempt (a node attempt outlives its lost session node.lifeline_adopt_grace_s, and one still running or exited is
    /// re-adopted instead), goes back to the queue; false reads it UNKNOWN for `job.reconcile` (`JobEngine::recover_orphans`).
    pub restart_requeue: bool,
    pub node_exit_watch: bool, pub node_watch_calls: bool,
    #[serde(skip)] pub node_ssh_config: Option<PathBuf>,
    pub reboot_refuse_transient_listeners: bool,
    pub reboot_drop_ok: Vec<String>, pub reboot_listeners_back_s: u64,
    pub wait_mux_max_jobs: usize, pub max_connections_per_principal: usize,
    pub seat_unknown_max_share: f64,
    pub autorun_reattach_attempts: usize,
    pub job_sandbox: String, pub job_sandbox_network: String, pub capacity_stall_bar: Option<f64>,
    pub dispatch_blocked_wait_rank: bool, pub unplaced_reason_chars: usize, pub disk_written_fresh_s: u64,
    pub disk_refusal_claims_max: usize, pub node_floor_patience_s: u64, pub max_argv_items: usize, pub pack_max_bytes: u64,
    pub gc_keep_days: u64,
    pub client_keep_on_loss: bool, pub client_kept_wall_ms: u64,
    pub client_lost_grace_s: u64, pub client_keep_kinds: Vec<String>,
    pub placement_health: placement_health::PlacementHealthConfig,
    /// gen3's node power policy (node.autosleep_*, node.autowake_*, node.wake_*, ssh.timeout_s): node_power reads it.
    pub node_lifecycle: node_lifecycle::NodeLifecyclePolicy,
    pub gate_calm: gate_calm::GateCalmConfig,
    pub disk_work_path: String, pub disk_work_warn_pct: u64, pub disk_work_refuse_pct: u64,
    pub rank_tie_margin: f64,
    pub measured_speed_min_wall_s: u64,
    /// gen3's measured-speed estimator (measured_speed::SpeedPolicy): placement.measured_speed_half_life_s,
    /// placement.measured_speed_prior, placement.measured_speed_factor_min and _max, placement.finish_runs_kept.
    pub measured_speed_half_life_s: u64, pub measured_speed_prior: f64,
    pub measured_speed_factor_min: f64, pub measured_speed_factor_max: f64, pub finish_runs_kept: usize,
    pub job_silence_s: u64, pub job_silence_busy_cpu_s: u64, pub job_silence_declared_max_s: u64, pub job_silent_snapshot_bytes: usize,
    pub book_max_hours: u64, pub book_ended_list_hours: u64,
    pub read_waits_window_s: u64, pub read_waits_window_max_s: u64,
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
            job_wait_poll_ms: DEFAULT_JOB_WAIT_POLL_MS, job_wait_default_timeout_ms: DEFAULT_JOB_WAIT_DEFAULT_TIMEOUT_MS,
            default_booking_ttl_secs: DEFAULT_BOOKING_TTL_SECS, booking_drain_max_secs: DEFAULT_BOOKING_DRAIN_MAX_SECS, default_state_lease_ttl_secs: DEFAULT_STATE_LEASE_TTL_SECS,
            input_blob_store_max_bytes: DEFAULT_INPUT_BLOB_STORE_MAX_BYTES, input_max_bytes: DEFAULT_INPUT_MAX_BYTES, input_retention_min: DEFAULT_INPUT_RETENTION_MIN, input_store_min_free_gb: DEFAULT_INPUT_STORE_MIN_FREE_GB, scratch_max_bytes: DEFAULT_SCRATCH_MAX_BYTES,
            drain_poll_ms: DEFAULT_DRAIN_POLL_MS, drain_wait_s: DEFAULT_DRAIN_WAIT_S,
            max_connections: DEFAULT_MAX_CONNECTIONS, max_waits: DEFAULT_MAX_WAITS,
            conn_stack_bytes: DEFAULT_CONN_STACK_BYTES, stop_drain_fraction: DEFAULT_STOP_DRAIN_FRACTION,
            conn_io_timeout_ms: DEFAULT_CONN_IO_TIMEOUT_MS, full_refusal_timeout_ms: DEFAULT_FULL_REFUSAL_TIMEOUT_MS,
            job_wait_max_ms: DEFAULT_JOB_WAIT_MAX_MS, dispatch_poll_ms: DEFAULT_DISPATCH_POLL_MS,
            pack_threads: DEFAULT_PACK_THREADS, object_haves_max: DEFAULT_OBJECT_HAVES_MAX,
            log_page_bytes: DEFAULT_LOG_PAGE_BYTES, max_raw_stream_bytes: DEFAULT_MAX_RAW_STREAM_BYTES,
            state_file_mode: DEFAULT_STATE_FILE_MODE, lock_wait_ms: DEFAULT_LOCK_WAIT_MS,
            lock_poll_ms: DEFAULT_LOCK_POLL_MS, executor_poll_ms: DEFAULT_EXECUTOR_POLL_MS,
            child_env_allowlist: DEFAULT_CHILD_ENV_ALLOWLIST.iter().map(|s| (*s).to_owned()).collect(),
            scheduler_role: SchedulerRole::Leader, scheduler_host: None, scheduler_reserve_threads: DEFAULT_SCHEDULER_RESERVE_THREADS,
            local_fallback_enabled: true, local_cpu_weight: DEFAULT_LOCAL_CPU_WEIGHT,
            node_quarantine_ms: DEFAULT_NODE_QUARANTINE_MS, min_measured_idle_pct: 15.0,
            admit_overcommit_max: 1.6, admit_idle_floor_pct: 15.0, admit_by_measured: true, gate_min_cores: DEFAULT_GATE_MIN_CORES,
            rank_by_finish_all: true, finish_wait_max_s: DEFAULT_FINISH_WAIT_MAX_S, finish_runs_min: DEFAULT_FINISH_RUNS_MIN,
            pack_first: true, pack_sleepable_last: true,
            family_prefer: DEFAULT_FAMILY_PREFER.iter().map(|(f, l)| ((*f).to_owned(), *l)).collect(),
            max_cpu_pressure_some_pct: 25.0, measured_gate_enabled: true,
            reading_max_age_ms: DEFAULT_READING_MAX_AGE_MS, local_cgroup_root: None, local_executor_host: None,
            probe_timeout_ms: DEFAULT_PROBE_TIMEOUT_MS, probe_interval_ms: DEFAULT_PROBE_INTERVAL_MS,
            probe_initial_delta_ms: DEFAULT_PROBE_INITIAL_DELTA_MS, first_probe_deadline_ms: DEFAULT_FIRST_PROBE_DEADLINE_MS,
            wall_ratio_max_samples: DEFAULT_WALL_RATIO_MAX_SAMPLES, auto_probe_on_serve: true,
            room_post_max_bytes: DEFAULT_ROOM_POST_MAX_BYTES, room_sender_posts_per_min: DEFAULT_ROOM_SENDER_POSTS_PER_MIN,
            room_posts_per_min: DEFAULT_ROOM_POSTS_PER_MIN, room_backlog_max: DEFAULT_ROOM_BACKLOG_MAX,
            room_pull_max: DEFAULT_ROOM_PULL_MAX, room_final_ack_window_s: DEFAULT_ROOM_FINAL_ACK_WINDOW_S,
            memory_policy: node_runner::PlacementMemoryPolicy::default(), disk_policy: compiler_use::DiskClaimPolicy::default(),
            book_policy: compiler_use::BookPolicy::default(),
            grant_policy: grant_release::GrantReleasePolicy::default(),
            dispatch_caps: grant_release::DispatchCaps { max_inflight: usize::MAX, max_inflight_per_project: usize::MAX, max_inflight_per_caller: usize::MAX, launch_workers: usize::MAX / 2 },
            compute_memory_percent: 90.0,
            shell_compiler_use: compiler_use::ShellCompilerUse::None, compiler_use_default: compiler_use::CompilerUseDefault::Auto, target_slot_max_gb: 0,
            dispatch_class_first: vec!["push-proof".to_owned(), "keeper".to_owned()], push_proof_key_prefix: "push-proof-".to_owned(),
            admit_io_pressure_max_pct: 5.0, stall_psi_scope: "fab".to_owned(), host_io_pressure_max_pct: crate::probe::DEFAULT_HOST_IO_BAR,
            job_tmp_min_mb: node_runner::DEFAULT_JOB_TMP_MIN_MB, disk_full_requeue: true, restart_requeue: true,
            node_exit_watch: true, node_watch_calls: node_runner::NODE_WATCH_CALLS_DEFAULT_OFF.default,
            node_ssh_config: None,
            reboot_refuse_transient_listeners: true,
            reboot_drop_ok: Vec::new(), reboot_listeners_back_s: 600,
            wait_mux_max_jobs: 0, max_connections_per_principal: DEFAULT_MAX_CONNECTIONS_PER_PRINCIPAL,
            seat_unknown_max_share: scoreboard::DEFAULT_SEAT_UNKNOWN_MAX_SHARE,
            autorun_reattach_attempts: scoreboard::DEFAULT_REATTACH_ATTEMPTS,
            job_sandbox: "bwrap".to_owned(), job_sandbox_network: "shared".to_owned(), capacity_stall_bar: Some(5.0),
            dispatch_blocked_wait_rank: true, unplaced_reason_chars: 600, disk_written_fresh_s: 180,
            disk_refusal_claims_max: 8, node_floor_patience_s: DEFAULT_NODE_FLOOR_PATIENCE_S, max_argv_items: 512, pack_max_bytes: 1_879_048_192,
            gc_keep_days: DEFAULT_GC_KEEP_DAYS,
            client_keep_on_loss: DEFAULT_CLIENT_KEEP_ON_LOSS, client_kept_wall_ms: DEFAULT_CLIENT_KEPT_WALL_MS,
            client_lost_grace_s: DEFAULT_CLIENT_LOST_GRACE_S,
            client_keep_kinds: DEFAULT_CLIENT_KEEP_KINDS.iter().map(|s| (*s).to_owned()).collect(),
            placement_health: placement_health::PlacementHealthConfig::default(),
            node_lifecycle: node_lifecycle::NodeLifecyclePolicy::default(),
            gate_calm: gate_calm::GateCalmConfig::default(),
            disk_work_path: DEFAULT_DISK_WORK_PATH.to_owned(), disk_work_warn_pct: DEFAULT_DISK_WORK_WARN_PCT, disk_work_refuse_pct: DEFAULT_DISK_WORK_REFUSE_PCT,
            rank_tie_margin: DEFAULT_RANK_TIE_MARGIN,
            measured_speed_min_wall_s: DEFAULT_MEASURED_SPEED_MIN_WALL_S,
            measured_speed_half_life_s: DEFAULT_MEASURED_SPEED_HALF_LIFE_S, measured_speed_prior: DEFAULT_MEASURED_SPEED_PRIOR,
            measured_speed_factor_min: DEFAULT_MEASURED_SPEED_FACTOR_MIN, measured_speed_factor_max: DEFAULT_MEASURED_SPEED_FACTOR_MAX,
            finish_runs_kept: DEFAULT_FINISH_RUNS_KEPT,
            job_silence_s: DEFAULT_JOB_SILENCE_S, job_silence_busy_cpu_s: DEFAULT_JOB_SILENCE_BUSY_CPU_S,
            job_silence_declared_max_s: DEFAULT_JOB_SILENCE_DECLARED_MAX_S, job_silent_snapshot_bytes: DEFAULT_JOB_SILENT_SNAPSHOT_BYTES,
            book_max_hours: DEFAULT_BOOK_MAX_HOURS, book_ended_list_hours: DEFAULT_BOOK_ENDED_LIST_HOURS,
            read_waits_window_s: DEFAULT_READ_WAITS_WINDOW_S, read_waits_window_max_s: DEFAULT_READ_WAITS_WINDOW_MAX_S,
            extra: BTreeMap::new(),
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
    pub fn effective_client_keep_on_loss(&self) -> bool {
        self.extra.get("client.keep_on_loss").and_then(|v| v.as_bool().or_else(|| v.as_u64().map(|n| n != 0))).unwrap_or(self.client_keep_on_loss)
    }
    pub fn effective_client_kept_wall_ms(&self) -> u64 {
        self.extra.get("client.kept_wall_ms").and_then(Value::as_u64).filter(|&n| n > 0).unwrap_or(self.client_kept_wall_ms)
    }
    pub fn effective_client_lost_grace_s(&self) -> u64 {
        self.extra.get("client.lost_grace_s").and_then(Value::as_u64).unwrap_or(self.client_lost_grace_s)
    }
    pub fn effective_client_keep_kinds(&self) -> Vec<String> {
        self.extra.get("client.keep_kinds").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_else(|| self.client_keep_kinds.clone())
    }
    /// Resolve threads reserved for the scheduler on its own host (`node.scheduler_reserve_threads`).
    pub fn effective_scheduler_reserve(&self) -> u32 {
        self.extra.get("node.scheduler_reserve_threads").or_else(|| self.extra.get("scheduler_reserve_threads"))
            .and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(self.scheduler_reserve_threads)
    }
    /// Resolve core reserve for `host` from `fab.land_reserve` (exact host, then `*`,
    /// falling back to `land_reserve_cores` when `land_reserve` is empty).
    pub fn land_reserve_cores_for(&self, host: &str) -> u32 {
        if self.land_reserve.is_empty() { self.land_reserve_cores }
        else { self.land_reserve.get(host).or_else(|| self.land_reserve.get(LAND_RESERVE_WILDCARD_HOST)).copied().unwrap_or(0) }
    }
    /// Resolve the disk reserve ceiling in GiB for `host` from `fab.land_disk_reserve_gb`.
    /// Explicit `<host>=<gb>` matches its node directly; wildcard `*=<gb>` applies
    /// only to nodes holding a nonzero `fab.land_reserve` core hold; empty disables. Placement holds the largest end
    /// use the scratch book measured of a land-class kind under it, capped at half the disk above the floor (engine land_disk_reserve_on).
    pub fn land_disk_reserve_gb_for(&self, host: &str) -> u64 {
        if let Some(&gb) = self.land_disk_reserve_gb.get(host) { return gb; }
        if self.land_reserve_cores_for(host) > 0 { if let Some(&gb) = self.land_disk_reserve_gb.get(LAND_RESERVE_WILDCARD_HOST) { return gb; } }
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
    /// gen3 node_lifecycle `Refusal("POWER_UNSAFE", ...)`: a planned sleep, down or up that is not safe to run now.
    PowerUnsafe,
    /// gen3 `job.artifacts` refusals: no artifacts held on node/hub, job still running, or node unreachable.
    NoArtifacts, NotFinished, ExecutorUnreachable,
    /// gen3 fabd/statehome.py `home()`: a `state` name the setting policy.state.homes does not give the job's project.
    StateUnconfigured,
    /// gen3 Engine.raise_wall distinguishes a fixed or out-of-range wall from an ending job.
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
            Self::PowerUnsafe => "POWER_UNSAFE",
            Self::NoArtifacts => "NO_ARTIFACTS", Self::NotFinished => "NOT_FINISHED", Self::ExecutorUnreachable => "EXECUTOR_UNREACHABLE",
            Self::StateUnconfigured => "STATE_UNCONFIGURED",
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

impl FabError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self { Self { code, message: message.into(), details: None } }
    pub fn with_details(code: ErrorCode, message: impl Into<String>, details: Value) -> Self { Self { code, message: message.into(), details: Some(details) } }
    pub fn bad_request(msg: impl Into<String>) -> Self { Self::new(ErrorCode::BadRequest, msg) }
    pub fn unauthorized(msg: impl Into<String>) -> Self { Self::new(ErrorCode::Unauthorized, msg) }
    pub fn forbidden(msg: impl Into<String>) -> Self { Self::new(ErrorCode::Forbidden, msg) }
    pub fn not_found(msg: impl Into<String>) -> Self { Self::new(ErrorCode::NotFound, msg) }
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
// Duty 4 LandBridge seam
// ---------------------------------------------------------------------------

/// Trait seam implemented by Duty 4 (gates, land, Judge, keeper, pushhook).
/// All land/PR/agreement/trunk/module/select/patch RPCs (and `job.submit kind=LAND`) delegate here.
pub trait LandBridge: Send + Sync {
    fn handle(&self, op: &str, actor: &str, params: &Value) -> Result<Value, FabError>;

    /// Execute an already-authorized Duty 4 op bound to the `(declaration_version, scope)`
    /// snapshot observed at authorization time.
    fn handle_bound(
        &self,
        op: &str,
        actor: &str,
        params: &Value,
        _expected_declaration_version: Option<u64>,
        _expected_scope: Option<(String, String)>,
    ) -> Result<Value, FabError> {
        self.handle(op, actor, params)
    }

    /// Server-owned `(project, repo)` scope for a declared trunk, if known to this bridge.
    fn trunk_scope(&self, _trunk: &str) -> Option<(String, String)> {
        None
    }

    /// Server-owned `(project, repo, declaration_version)` binding for a declared trunk.
    fn trunk_scope_version(&self, trunk: &str) -> Option<(String, String, u64)> {
        self.trunk_scope(trunk).map(|(p, r)| (p, r, 0))
    }

    /// Execute a commandless `job.submit` with `kind == "LAND"` directly through the land coordinator.
    #[allow(clippy::too_many_arguments)] // each argument is a distinct binding from the RPC layer
    fn submit_land_job(
        &self,
        _actor: &str,
        _project: &str,
        _repo: &str,
        _tip: &str,
        _attempt: &str,
        _source_bare_path: Option<PathBuf>,
        _params: &Value,
    ) -> Result<Value, FabError> {
        Err(FabError::new(
            ErrorCode::Unavailable,
            "land bridge does not support job.submit kind=LAND",
        ))
    }
}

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
    sources: Arc<SourceStore>, storage: Arc<StorageManager>, worktree: Arc<WorktreeBroker>,
    land_bridge: Option<Arc<dyn LandBridge>>, probe_runner: Arc<NodeProbeRunner>, node_runner: Arc<node_runner::NodeRunner>,
    draining: Arc<AtomicBool>, draining_refusals: Arc<(Mutex<u64>, Condvar)>,
    admission_closed: Arc<AtomicBool>, admission_reason: Arc<Mutex<Option<String>>>,
    acceptor: Mutex<Option<Arc<Acceptor>>>, bridge_acceptor: Mutex<Option<Arc<Acceptor>>>,
    gateway: Mutex<Option<Arc<door_bridge::GatewayDaemon>>>,
    conn_accounting: Arc<Mutex<ConnAccounting>>, idempotency_gate: Mutex<()>,
    /// The dispatch round's thread, joined on drop so the store closes with the service.
    dispatch: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The silence watchdog's thread, off `fabd-dispatch` so dead-host probes never stall placement.
    watchdog: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The node power owner (autosleep and autowake) and its `fabd-power` thread, when an executor has a power binding.
    node_power: Option<Arc<node_power::NodePower>>,
    power: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Node GC duty state (`<state_root>/node-gc.json`) and its periodic `fabd-node-gc` thread.
    node_gc: Arc<node_gc::NodeGcBook>,
    node_gc_loop: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl FabService {
    /// The executor (gen5's local process executor, and neon's remote NodeRunnerExecutor beside it when `node_runner` names
    /// an ssh command, B6) and the production Duty 4 `GateLandBridge`, for the store the service runs on.
    fn default_parts(config: &FabConfig, snapshot: &crate::store::StoreSnapshot) -> Result<(Arc<dyn Executor>, Arc<GateLandBridge>), FabError> {
        let art_err_exit = effective_artifact_error_exit(
            snapshot.settings.get("artifact.error_exit"),
            config.extra.get("artifact.error_exit"),
        );
        let local: Arc<dyn Executor> = Arc::new(
            LocalProcessExecutor::new(config.data_dir.join("results"), config.default_job_timeout_secs)
                .with_poll(Duration::from_millis(config.executor_poll_ms))
                .with_env_allowlist(config.child_env_allowlist.clone())
                .with_local_cpu_weight(config.local_cpu_weight)
                .with_local_cgroup_root(config.local_cgroup_root.clone())
                .with_local_host_only(config.local_executor_host.clone())
                .with_artifact_error_exit(art_err_exit),
        );
        let nr_cfg = node_runner::NodeRunnerConfig::from_fab_config(config);
        let executor: Arc<dyn Executor> = if !nr_cfg.ssh_cmd.is_empty() {
            let remote: Arc<dyn Executor> = Arc::new(node_runner::NodeRunnerExecutor::from_fab_config(
                config,
                nr_cfg,
                snapshot,
            ));
            let comp = node_runner::CompositeExecutor::new(local, Some(remote));
            for node in snapshot.nodes.values() {
                let _ = comp.handles_node(node);
            }
            Arc::new(comp)
        } else {
            local
        };
        let land_bridge = Arc::new(GateLandBridge::with_receipt_store(config.data_dir.join("land_receipts.json"))?);
        Ok((executor, land_bridge))
    }

    /// The daemon's service: gen3's fab database under `config.data_dir`, opened in place (`SqliteStore`), with the
    /// `LocalProcessExecutor` and the production Duty 4 `GateLandBridge`. A state root with no gen3 database refuses.
    pub fn open(mut config: FabConfig) -> Result<Self, FabError> {
        let store = SqliteStore::open(&config)?;
        config.domain_id = store.snapshot().domain_id.clone();
        Self::with_store(config, Box::new(store))
    }

    /// A service on `store`, with the `LocalProcessExecutor` and the production Duty 4 `GateLandBridge` (`open` hands
    /// it gen3's database; the tests hand it their JSON snapshot store, tests/common/file_store.rs).
    pub fn with_store(config: FabConfig, store: Box<dyn FabStore>) -> Result<Self, FabError> {
        let (executor, land_bridge) = Self::default_parts(&config, store.snapshot())?;
        Self::with_components(config, store, executor, land_bridge)
    }

    /// Construct a `FabService` with custom store, executor, or Duty 4 `LandBridge`.
    pub fn with_components(config: FabConfig, store: Box<dyn FabStore>, executor: Arc<dyn Executor>, land_bridge: Arc<dyn LandBridge>) -> Result<Self, FabError> {
        let prober: Arc<dyn NodeProber> = Arc::new(LocalHostProber::for_config(&config));
        Self::with_optional_bridge_and_prober(config, store, executor, Some(land_bridge), prober)
    }

    /// Construct a `FabService` on `store` with a custom `NodeProber` (e.g. remote/test prober).
    pub fn with_prober(config: FabConfig, store: Box<dyn FabStore>, prober: Arc<dyn NodeProber>) -> Result<Self, FabError> {
        let (executor, land_bridge) = Self::default_parts(&config, store.snapshot())?;
        Self::with_optional_bridge_and_prober(config, store, executor, Some(land_bridge), prober)
    }

    /// Construct a `FabService` with no Duty 4 `LandBridge` attached; any land RPC
    /// refuses explicitly by name (`missing_land_bridge` / `Unavailable`).
    pub fn without_land_bridge(config: FabConfig, store: Box<dyn FabStore>, executor: Arc<dyn Executor>) -> Result<Self, FabError> {
        let prober: Arc<dyn NodeProber> = Arc::new(LocalHostProber::for_config(&config));
        Self::with_optional_bridge_and_prober(config, store, executor, None, prober)
    }

    fn with_optional_bridge_and_prober(config: FabConfig, store: Box<dyn FabStore>, executor: Arc<dyn Executor>, land_bridge: Option<Arc<dyn LandBridge>>, prober: Arc<dyn NodeProber>) -> Result<Self, FabError> {
        std::fs::create_dir_all(&config.data_dir)?;
        let sources = Arc::new(SourceStore::new(config.data_dir.join("repos"), config.data_dir.join("inputs"), config.input_blob_store_max_bytes, config.state_file_mode)?
            .with_input_limits(config.input_max_bytes, config.input_retention_min, config.input_store_min_free_gb));
        let storage = Arc::new(StorageManager::new(config.data_dir.join("scratch"), config.scratch_max_bytes)?);
        let worktree = Arc::new(WorktreeBroker::new(config.data_dir.join("worktrees"), config.data_dir.join(DEFAULT_CLAIMS_FILE_NAME), Duration::from_millis(config.lock_wait_ms), Duration::from_millis(config.lock_poll_ms), config.state_file_mode)?);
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
            // A queued job gen3 admitted kept its bare ask: its need is the book's, as a submit's is.
            engine.rebook_queued()?;
        }
        let (dispatch, watchdog) = if config.effective_scheduler_role() != SchedulerRole::Worker {
            let rounds = Arc::downgrade(&engine);
            let d = std::thread::Builder::new().name("fabd-dispatch".to_owned()).spawn(move || JobEngine::run_dispatch_loop(rounds)).map_err(|e| FabError::internal(format!("dispatch thread: {e}")))?;
            let w_rounds = Arc::downgrade(&engine);
            let w = std::thread::Builder::new().name("fabd-watchdog".to_owned()).spawn(move || JobEngine::run_watchdog_loop(w_rounds)).map_err(|e| FabError::internal(format!("watchdog thread: {e}")))?;
            (Some(d), Some(w))
        } else { (None, None) };
        let policy = Arc::new(PolicyEngine::new(config.clone()));
        let node_runner = Arc::new(node_runner::NodeRunner::new(node_runner::NodeRunnerConfig::from_fab_config(&config)));
        let probe_runner = Arc::new(NodeProbeRunner::new(Arc::clone(&store_arc), Arc::clone(&engine), prober, &config)
            .with_remote(Arc::clone(&node_runner)));
        let node_power = (config.effective_scheduler_role() != SchedulerRole::Worker).then(|| {
            let transport = Arc::new(node_power::RunnerTransport::new(Arc::clone(&node_runner), config.node_lifecycle.ssh_timeout_s));
            node_power::NodePower::from_config(&config, Arc::clone(&store_arc), &engine, transport)
        }).flatten().map(Arc::new);
        let node_gc = Arc::new(node_gc::NodeGcBook::new(&config));
        let svc = Self {
            config, store: store_arc, policy, engine, sources, storage, worktree, land_bridge, probe_runner, node_runner,
            draining: Arc::new(AtomicBool::new(false)), draining_refusals: Arc::new((Mutex::new(0), Condvar::new())),
            admission_closed: Arc::new(AtomicBool::new(false)), admission_reason: Arc::new(Mutex::new(None)),
            acceptor: Mutex::new(None), bridge_acceptor: Mutex::new(None), gateway: Mutex::new(None),
            conn_accounting: Arc::new(Mutex::new(ConnAccounting { principal_conns: BTreeMap::new(), job_waits: BTreeMap::new() })),
            idempotency_gate: Mutex::new(()), dispatch: Mutex::new(dispatch), watchdog: Mutex::new(watchdog),
            node_power: None, power: Mutex::new(None), node_gc, node_gc_loop: Mutex::new(None),
        };
        let Some(owner) = node_power else { return Ok(svc) };
        let svc = Self::with_node_power(svc, Arc::clone(&owner));
        let round = node_power::NodePower::spawn(&owner).map_err(|e| FabError::internal(format!("power thread: {e}")))?;
        if let Ok(mut slot) = svc.power.lock() {
            *slot = Some(round);
        }
        Ok(svc)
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

    /// Start the periodic `fabd-node-gc` loop when a remote SSH executor is configured and
    /// `node.gc_every_s > 0` (idempotent; never spawns SSH work in local-only unit tests).
    pub fn start_node_gc_loop(&self) {
        let book = self.node_gc();
        if self.config.effective_scheduler_role() == SchedulerRole::Worker
            || !self.node_runner.is_remote_enabled()
            || book.policy().gc_every_s == 0 || book.is_stopped() || self.is_draining()
        {
            return;
        }
        let Ok(mut slot) = self.node_gc_loop.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }
        if let Ok(handle) = node_gc::NodeGcBook::spawn_loop(
            &book,
            Arc::clone(&self.store),
            Arc::clone(&self.node_runner),
            self.node_power.as_ref().map(Arc::downgrade),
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

    /// Run one bounded parallel probe sweep across all registered handled nodes.
    pub fn probe_once(&self) { self.probe_runner.probe_once(); }
    pub fn config(&self) -> &FabConfig { &self.config }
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
    pub fn sources(&self) -> Arc<SourceStore> { Arc::clone(&self.sources) }
    pub fn storage(&self) -> Arc<StorageManager> { Arc::clone(&self.storage) }
    pub fn worktree(&self) -> Arc<WorktreeBroker> { Arc::clone(&self.worktree) }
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
        self.draining.store(true, Ordering::SeqCst);
        if let Some(owner) = &self.node_power {
            owner.stop();
        }
        self.node_gc().stop();
        self.probe_runner.stop();
        if self.node_runner.is_remote_enabled() {
            if let Ok(g) = self.store.lock() {
                for job in g.snapshot().jobs.values().filter(|j| j.state.is_live()) {
                    if let Some(host) = &job.assigned_host {
                        let _ = self.node_runner.cancel(host, &job.job_id);
                    }
                }
            }
        }
        self.node_runner.stop_placement_probes();
        self.node_runner.close_watches();
        // Fences dispatch before it returns: no round places a job and no dispatched attempt launches after this.
        self.engine.begin_drain();
        self.engine.notify_drain();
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
        match cred {
            Some(ConnCred::BridgedKey(kid)) => self
                .principal_for_key_id(kid)?
                .ok_or_else(|| FabError::unauthorized("this key is revoked"))
                .map(Some),
            Some(ConnCred::BearerToken(digest)) => self
                .principal_for_token_sha256(digest)?
                .ok_or_else(|| FabError::unauthorized("unknown or revoked credential"))
                .map(Some),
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
        let gw_ref = self.gateway.lock().ok().and_then(|g| g.clone());
        let ctx = RpcContext {
            config: &self.config,
            store: &self.store,
            policy: &self.policy,
            engine: &self.engine,
            sources: &self.sources,
            storage: &self.storage,
            worktree: &self.worktree,
            land_bridge: self.land_bridge.as_ref(),
            conn_accounting: &self.conn_accounting,
            idempotency_gate: &self.idempotency_gate,
            admission_closed: &self.admission_closed,
            admission_reason: &self.admission_reason,
            gateway: gw_ref.as_ref(),
            node_power: self.node_power.as_ref(),
            node_gc: &self.node_gc,
            node_runner: &self.node_runner,
        };
        RpcDispatcher::dispatch_with_raw(&ctx, actor, op, params, raw_bytes)
    }

    /// Serve a single framed connection (1 `hello` + 1 `op` over `u32` BE frames).
    pub fn serve_stream<S: Read + Write>(&self, stream: &mut S) -> Result<(), FabError> {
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

    fn serve_wait_mux<S: Read + Write>(&self, stream: &mut S, actor: &str, cred: Option<&ConnCred>, params: Value, slot: Option<&AdmissionSlot>, principal_guard: &std::cell::RefCell<Option<BucketGuard>>) -> Result<(), FabError> {
        let (width, max_frame) = (self.config.wait_mux_max_jobs, self.config.max_frame_bytes);
        let conn_limit = self.config.max_connections_per_principal.min(self.config.max_connections.saturating_sub(1).max(1));
        if width == 0 { return Err(FabError::bad_request("job.wait.mux is disabled")); }
        let obj = params.as_object().filter(|m| m.len() == 1).ok_or_else(|| FabError::bad_request("job.wait.mux requires a project"))?;
        let project = obj.get("project").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("job.wait.mux requires a project"))?;
        self.verify_conn_cred(cred)?;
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
        // 302c356e231b: upgraded mux stream leaves stream.max_connections_per_principal; member waits charge (principal, job).
        drop(principal_guard.borrow_mut().take());
        if let Some(s) = slot { if !s.park() { return Err(stream_full()); } }
        wire::write_frame(stream, &json!({"ok": true, "max_jobs": width}), max_frame)?;
        while !self.is_draining() {
            let Ok(frame) = wire::read_frame::<_, Value>(stream, 4096) else { break };
            let op = frame.get("op").and_then(Value::as_str).unwrap_or("");
            let Some(id) = frame.get("id").and_then(Value::as_u64).filter(|i| *i > 0) else { break };
            if op == "cancel" { continue; }
            if op != "wait" { break; }
            if let Err(e) = self.verify_conn_cred(cred) {
                let _ = wire::write_frame(stream, &json!({"id": id, "ok": false, "error": e.code.as_str(), "detail": e.message}), max_frame);
                break;
            }
            let Some(job_id) = frame.get("job").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                let _ = wire::write_frame(stream, &json!({"id": id, "ok": false, "error": "BAD_REQUEST", "detail": "missing job"}), max_frame);
                continue;
            };
            // A job the mux's project cannot read, or no job at all, is DENIED here; a finished job past the store's load
            // window is read from the store (policy authorize_job) and answered at once, as a loaded finished job is.
            let auth = self.store.lock().map_err(|_| FabError::internal("store lock poisoned")).and_then(|g| {
                self.policy.authorize_job(g.as_ref(), actor, "job.read", job_id, Some(&project))
                    .map_err(|e| if e.code == ErrorCode::NotFound { FabError::forbidden("DENIED") } else { e })
            });
            let beyond = match auth {
                Ok(beyond) => beyond,
                Err(e) => { let _ = wire::write_frame(stream, &json!({"id": id, "ok": false, "error": e.code.as_str(), "detail": e.message}), max_frame); continue; }
            };
            if let Some(job) = beyond.and_then(|mut b| b.jobs.remove(job_id)) {
                if wire::write_frame(stream, &json!({"id": id, "ok": true, "job": crate::server::job_doc(&job)}), max_frame).is_err() { break; }
                continue;
            }
            let wait_guard = match acquire_bucket(&self.conn_accounting, actor, Some(job_id), conn_limit) {
                Ok(g) => g,
                Err(e) => { let _ = wire::write_frame(stream, &json!({"id": id, "ok": false, "error": e.code.as_str(), "detail": e.message}), max_frame); continue; }
            };
            let seen = frame.get("seen_revision").and_then(Value::as_u64);
            let timeout_ms = frame.get("timeout_ms").and_then(Value::as_u64).unwrap_or(self.config.job_wait_default_timeout_ms).min(self.config.job_wait_max_ms);
            let res = self.engine.wait_job(job_id, seen, timeout_ms);
            drop(wait_guard);
            let reply = match res.and_then(|rec| {
                self.verify_conn_cred(cred)?;
                self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))
                    .and_then(|g| self.policy.ensure_credential_stands(g.as_ref(), actor))
                    .map(|()| rec)
            }) {
                Ok(rec) => json!({"id": id, "ok": true, "job": crate::server::job_doc(&rec)}),
                Err(e) => json!({"id": id, "ok": false, "error": e.code.as_str(), "detail": e.message}),
            };
            if wire::write_frame(stream, &reply, max_frame).is_err() { break; }
        }
        Ok(())
    }

    /// Serve a single framed connection with an optional shared accept-loop [`AdmissionSlot`].
    /// Long-poll ops (`job.wait`) park their slot in the wait pool so they never starve fast ops.
    pub fn serve_stream_with_slot<S: Read + Write>(&self, stream: &mut S, slot: Option<&AdmissionSlot>) -> Result<(), FabError> {
        self.serve_stream_inner(stream, slot, None)
    }

    /// Serve a single bridged connection from `bridge.sock`: reads the forced-command handshake
    /// frame `{"op": "bridge", "key": "<key_id>"}` first, resolves and re-verifies the principal
    /// by `key_id` on hello and every op, ignoring caller-supplied `hello.token` and `request.auth`.
    pub fn serve_bridge_stream_with_slot<S: Read + Write>(&self, stream: &mut S, slot: Option<&AdmissionSlot>) -> Result<(), FabError> {
        let frame: Value = wire::read_frame(stream, self.config.max_frame_bytes)?;
        let bridged_key = if frame.get("op").and_then(Value::as_str) == Some("bridge") {
            frame.get("key").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
        } else {
            None
        };
        self.serve_stream_inner(stream, slot, Some(bridged_key))
    }

    fn serve_stream_inner<S: Read + Write>(&self, stream: &mut S, slot: Option<&AdmissionSlot>, bridged_key: Option<Option<String>>) -> Result<(), FabError> {
        let is_bridged = bridged_key.is_some();
        let (wire_cfg, writer_epoch, draining) = (self.config.wire_config(), self.writer_epoch()?, self.is_draining());
        let conn_limit = self.config.max_connections_per_principal.min(self.config.max_connections.saturating_sub(1).max(1));
        let mut features = vec!["proto:1".into(), "idempotency:fabd-canon/1".into(), "raw-streams".into(), "relay".into()];
        if self.config.wait_mux_max_jobs > 0 { features.extend([WAIT_MUX_FEATURE.into(), WAIT_MUX_FOLLOW_FEATURE.into()]); }
        features.push(gate_calm::PLACEMENT_QUIET_FEATURE.into());
        features.push(server::SUBMIT_FIELDS_CLOSED_FEATURE.into());
        if draining { features.push("draining".into()); }
        let mut refused_draining = false;
        let principal_guard = std::cell::RefCell::new(None::<BucketGuard>);
        let conn_cred = std::cell::RefCell::new(None::<ConnCred>);
        let res = handle_connection(
            stream,
            &wire_cfg,
            |hello: &HelloRequest, challenge: &str| {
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
                if let Some(hp) = &hello_principal { *principal_guard.borrow_mut() = Some(acquire_bucket(&self.conn_accounting, hp, None, conn_limit)?); }
                Ok(HelloResponse {
                    ok: true, proto: wire_cfg.proto_version, server: SERVER_BANNER.into(),
                    min_proto: wire_cfg.proto_version, max_proto: wire_cfg.proto_version,
                    domain_id: wire_cfg.domain_id.clone(), writer_epoch, draining: false,
                    challenge: challenge.into(), schema_version: wire_cfg.schema_version,
                    features: features.clone(), principal: hello_principal, extra: BTreeMap::new(),
                })
            },
            |proved_key, hello_principal, claimed_actor, op, params, raw_bytes| {
                if op == "ping" { return self.dispatch_with_raw("", op, params, raw_bytes); }
                let cred_guard = conn_cred.borrow();
                let verified_principal = self.verify_conn_cred(cred_guard.as_ref())?;
                let eff_hello = verified_principal.as_deref().or(hello_principal);
                let eff_proved = if is_bridged { None } else { proved_key };
                let actor = self.resolve_wire_actor(eff_proved, eff_hello, claimed_actor)?;
                if op == "job.wait" {
                    if let Some(s) = slot { if !s.park() { return Err(stream_full()); } }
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
                self.serve_wait_mux(stream, &actor, cred_guard.as_ref(), params, slot, &principal_guard)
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
        let acceptor = Acceptor::bind(bridge_sock.to_path_buf(), limits).map_err(FabError::internal)?;
        {
            let mut guard = self.bridge_acceptor.lock().map_err(|_| FabError::internal("bridge acceptor lock poisoned"))?;
            *guard = Some(Arc::clone(&acceptor));
        }
        if self.is_draining() { acceptor.stop(); }
        let (svc, svc_drain) = (Arc::clone(self), Arc::clone(self));
        let io = Some(Duration::from_millis(self.config.conn_io_timeout_ms));
        let full_io = Some(Duration::from_millis(self.config.full_refusal_timeout_ms));
        let max_frame = self.config.max_frame_bytes;
        let served = acceptor.serve_draining(
            move |slot, mut stream| {
                if stream.set_read_timeout(io).is_err() || stream.set_write_timeout(io).is_err() || slot.peer() != Peer::Same { return; }
                let _ = svc.serve_bridge_stream_with_slot(&mut stream, Some(&slot));
            },
            move |mut stream| {
                if stream.set_read_timeout(full_io).is_err() || stream.set_write_timeout(full_io).is_err() { return; }
                if wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() && wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() {
                    let _ = wire::write_frame(&mut stream, &stream_full().to_wire_json(), max_frame);
                }
            },
            move |mut stream, peer, remaining| {
                if stream.set_read_timeout(full_io).is_err() || stream.set_write_timeout(full_io).is_err() || peer != Peer::Same { return; }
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
        let acceptor = Acceptor::bind(sock_path.to_path_buf(), self.config.accept_limits())
            .map_err(FabError::internal)?;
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
        let served = acceptor.serve_draining(
            move |slot, mut stream| {
                if stream.set_read_timeout(io).is_err() || stream.set_write_timeout(io).is_err() {
                    return;
                }
                // The acceptor's one peer gate read SO_PEERCRED at accept (a dial it cannot read never
                // reaches here); another uid is closed, never served.
                if slot.peer() != Peer::Same {
                    return;
                }
                let _ = svc.serve_stream_with_slot(&mut stream, Some(&slot));
            },
            // gen3 fabd/server.py:382 _refuse_full: read the hello, answer BACKPRESSURE, close.
            move |mut stream| {
                if stream.set_read_timeout(full_io).is_err()
                    || stream.set_write_timeout(full_io).is_err()
                {
                    return;
                }
                if wire::read_frame::<_, Value>(&mut stream, max_frame).is_ok() {
                    let _ =
                        wire::write_frame(&mut stream, &stream_full().to_wire_json(), max_frame);
                }
            },
            // gen3 fabd/server.py:330, :475: keep accepting while draining and answer DRAINING with remaining wait_s.
            move |mut stream, peer, remaining| {
                if stream.set_read_timeout(full_io).is_err()
                    || stream.set_write_timeout(full_io).is_err()
                {
                    return;
                }
                // The acceptor's one peer gate, as for an admitted call: another uid is closed.
                if peer != Peer::Same {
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
        self.engine.stop_dispatch();
        if let Some(owner) = &self.node_power {
            owner.stop();
        }
        if let Some(power) = self.power.get_mut().ok().and_then(Option::take) {
            let _ = power.join();
        }
        if let Some(round) = self.dispatch.get_mut().ok().and_then(Option::take) {
            let _ = round.join();
        }
        if let Some(watch) = self.watchdog.get_mut().ok().and_then(Option::take) {
            let _ = watch.join();
        }
    }
}

/// A full fabd, as gen3 fabd answers it (fabd/server.py:388) and gen3's client follows through it
/// (client/internal/fabd/fabd.go `connectionsFull`): the call pool past `max_connections`, or a
/// `job.wait` past `max_waits` (gen3 counted a wait in `stream.max_connections`).
fn stream_full() -> FabError {
    FabError::new(ErrorCode::Backpressure, "stream.max_connections")
}

/// Remaining drain duration rounded up to whole seconds for gen3 `DRAINING` `wait_s`
/// (`fabd/server.py:363`, `client/internal/fabd/fabd.go:265`).
fn drain_wait_s(remaining: Duration) -> u64 {
    (remaining.as_millis().saturating_add(999) / 1000) as u64
}

/// Hello refusal while draining (`fabd/server.py:475`): nothing was asked, so every op redials.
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
        out.push(self.storage.census());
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
