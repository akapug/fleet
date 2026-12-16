//! The `FabStore` trait and its domain records.
//!
//! The daemon's store is `sqlite_store::SqliteStore`, gen3's own database opened in place (`FabService::open`). The
//! tests' JSON snapshot store, `FileStore`, lives in tests/common/file_store.rs: it starts a blank domain wherever it
//! finds none, so no production root opens it.

use crate::{base64_encode, now_ms, FabError, DEFAULT_SCHEMA_VERSION};
use fleetd_infra::crypto::{hex_decode_lower, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;

pub const ZERO_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

// ---------------------------------------------------------------------------
// Domain records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Principal {
    pub name: String, pub domain_admin: bool, pub active: bool,
    pub keys: Vec<PrincipalKey>, #[serde(default)] pub tokens: Vec<PrincipalToken>,
    pub created_ms: u64, #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrincipalKey {
    pub key_id: String, pub public_key_hex: String, pub revoked: bool, pub added_ms: u64,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrincipalToken {
    pub token_id: String, pub token_sha256: String, pub revoked: bool, pub added_ms: u64,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub name: String, pub description: String, pub created_ms: u64,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Repo {
    pub project: String, pub name: String, pub default_branch: String, pub created_ms: u64,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Grant {
    pub id: String, pub principal: String, pub capability: String,
    pub project: Option<String>, pub repo: Option<String>, pub granted_by: String,
    pub shared: bool, pub revoked: bool, pub created_ms: u64,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeKeyRecord {
    pub key_id: String, pub project: String, pub forge: String, pub fingerprint: String,
    pub revoked: bool, pub created_ms: u64, #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobState { Accepted, Dispatched, Running, CancelRequested, Succeeded, Failed, Unknown, Cancelled }

impl JobState {
    /// Matches schema v15 index-safe live query states.
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Accepted | Self::Dispatched | Self::Running | Self::Unknown | Self::CancelRequested)
    }
    pub fn is_terminal(&self) -> bool { !self.is_live() }
    pub fn can_transition_to(&self, next: Self) -> bool {
        if *self == next { return true; }
        match self {
            Self::Accepted => matches!(next, Self::Dispatched | Self::Running | Self::CancelRequested | Self::Cancelled | Self::Failed),
            Self::Dispatched => matches!(next, Self::Running | Self::CancelRequested | Self::Cancelled | Self::Failed | Self::Unknown | Self::Accepted),
            Self::Running => matches!(next, Self::Succeeded | Self::Failed | Self::Unknown | Self::CancelRequested | Self::Cancelled | Self::Accepted),
            Self::CancelRequested => matches!(next, Self::Cancelled | Self::Succeeded | Self::Failed | Self::Unknown),
            Self::Unknown => matches!(next, Self::Accepted | Self::Succeeded | Self::Failed | Self::Cancelled),
            Self::Succeeded | Self::Failed | Self::Cancelled => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String, pub project: String, pub repo: String, pub submitted_by: String,
    pub command: Vec<String>, pub workdir: Option<String>, pub env: BTreeMap<String, String>,
    pub state: JobState, pub min_cores: u32, pub max_cores: u32, pub allocated_cores: u32,
    pub pin_host: Option<String>, pub strict: bool, pub exclude_hosts: Vec<String>, pub land_priority: bool,
    #[serde(default = "default_job_priority")] pub priority: String,
    #[serde(default)] pub scratch_bytes: u64,
    pub assigned_host: Option<String>, pub current_attempt_id: Option<String>, pub attempt_count: u32,
    pub exit_code: Option<i32>, pub log_path: Option<String>, pub artifacts: Vec<String>, pub created_ms: u64,
    #[serde(default)] pub queued_ms: u64, #[serde(default)] pub deadline_ms: Option<u64>,
    #[serde(default)] pub timeout_secs: u64, #[serde(default)] pub requeue_count: u32,
    #[serde(default)] pub reserved_cpus: Vec<u32>,
    pub updated_ms: u64, pub finished_ms: Option<u64>, pub displaced_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub expected_wall_ms: Option<u64>,
    #[serde(default = "default_revision")] pub revision: u64,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

fn default_job_priority() -> String { crate::DEFAULT_JOB_PRIORITY.to_owned() }

/// `JobRecord.extra` key: the highest attempt number the job ever issued. `attempt_count` is the retry budget, and a
/// refund (a restart or a drain withdrawing an attempt before it launched) gives one back; a number is never given back,
/// so no two attempts of a job share one, and gen3's attempts.fence (the number, engine.py _attempt_is_current) names
/// only the newest.
pub const ATTEMPT_SEQ_KEY: &str = "attempt_seq";

/// `AttemptRecord.extra` key: the job got this attempt's try back (a drain or a restart withdrew it). Its attempts row
/// stays, and says so (executor_report.refunded): the newest row holds gen3's MAX(fence), the barrier that keeps an older
/// attempt from reading as current (engine.py:3300 _attempt_is_current), so it is never deleted; a reopen counts no try
/// for it. gen3's own dispatch.max_tries reads COUNT(*) of every row (engine.py:3365), so a rollback counts it.
pub const ATTEMPT_REFUNDED_KEY: &str = "refunded";

/// `JobRecord.extra` / `AttemptRecord.extra` key recording why a terminal `FAILED` job failed (`"infra"` vs `"test"`).
/// Absent for non-`FAILED` jobs (live, `SUCCEEDED`, `CANCELLED`). Persisted in `job_specs.spec["gen5"]` with zero
/// schema-16 table changes so gen3 rollback stays intact.
pub const FAILURE_CLASS_KEY: &str = "failure_class";

/// Classification of why a terminal `FAILED` job failed (`"infra"` vs `"test"`).
///
/// Surfaces on `job.get`, `job.list`, and `finished_history` so callers (e.g. `fleet q stack` Layer 2
/// "jobs failing for infrastructure") can separate fabric/infrastructure failures from user test failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Infrastructure failure: node loss, SSH/transport error, mirror/checkout/staging error,
    /// placement/pre-launch/sandbox refusal, runner/pool crash, wall-clock or silence timeout,
    /// node disk exhaustion, OOM/external signal kill, or node-runner harness exit.
    Infra,
    /// User command/test failure: user payload launched and exited with a normal non-zero exit code
    /// (or a LAND job failed a gate check refusal).
    Test,
}

impl FailureClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Infra => "infra",
            Self::Test => "test",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "infra" => Some(Self::Infra),
            "test" => Some(Self::Test),
            _ => None,
        }
    }
}

fn is_infra_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    if lower.starts_with("gate refused:") {
        return false;
    }
    const PREFIXES: &[&str] = &[
        "infra:",
        "wall_exceeded",
        "overrun_timeout",
        "silent:",
        "silent ",
        "refused before launch:",
        "missing checkout provenance",
        "invalid checkout provenance",
        "checkout provenance",
        "ssh ",
        "ssh:",
        "node_lost",
        "node lost",
        "node_down",
        "node down",
        "node runner",
        "adopted attempt ",
        "failed to spawn ",
        "isolation cgroup ",
        "configure child isolation ",
        "local_cgroup_root ",
        "insufficient effective cpus",
        "mirror ",
        "mirror:",
        "runner ",
        "oom",
    ];
    if lower == "silent" || PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    if lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "oom")
    {
        return true;
    }
    const SUBSTRINGS: &[&str] = &[
        "out of memory",
        "cannot be adopted",
        "ssh transport",
        "ssh session",
        "ssh spawn",
        "no space left on device",
        "enospc",
        "timed out",
        "timeout",
    ];
    SUBSTRINGS.iter().any(|s| lower.contains(s))
}

/// Classify a terminal `FAILED` job (or failed attempt) as `FailureClass::Infra` or `FailureClass::Test`
/// from its exit code and recorded failure reason.
pub fn classify_failure(exit_code: Option<i32>, reason: Option<&str>) -> FailureClass {
    // No exit code means the payload never ran to a user exit (prepare/mirror/checkout/SSH/placement/runner error).
    let Some(code) = exit_code else {
        return FailureClass::Infra;
    };
    if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
        if is_infra_reason(r) {
            return FailureClass::Infra;
        }
    }
    // Signal death without code (`-1` from LocalProcessExecutor), node-runner harness refusal (`125`),
    // OOM/external SIGKILL (`137`), external SIGTERM (`143`), or SSH transport exit (`255`).
    if code < 0 || matches!(code, 125 | 137 | 143 | 255) {
        return FailureClass::Infra;
    }
    FailureClass::Test
}

impl JobRecord {
    /// Recorded failure class on a `FAILED` job (`None` for any non-`FAILED` job or if unrecorded).
    pub fn failure_class(&self) -> Option<FailureClass> {
        if self.state != JobState::Failed {
            return None;
        }
        self.extra
            .get(FAILURE_CLASS_KEY)
            .and_then(Value::as_str)
            .and_then(FailureClass::parse)
    }

    /// Effective failure class for this job: `None` unless `state == JobState::Failed`; on `FAILED`
    /// jobs returns the explicitly recorded class or derives it from `(exit_code, reason)`.
    pub fn effective_failure_class(&self) -> Option<FailureClass> {
        if self.state != JobState::Failed {
            return None;
        }
        Some(self.failure_class().unwrap_or_else(|| {
            classify_failure(self.exit_code, self.extra.get("reason").and_then(Value::as_str))
        }))
    }

    /// Record or clear `failure_class` in `JobRecord.extra`.
    pub fn set_failure_class(&mut self, class: Option<FailureClass>) {
        match class {
            Some(c) => {
                self.extra.insert(FAILURE_CLASS_KEY.to_owned(), Value::String(c.as_str().to_owned()));
            }
            None => {
                self.extra.remove(FAILURE_CLASS_KEY);
            }
        }
    }

    /// The highest attempt number this job issued (`attempt_count` for a record older than the key).
    pub fn attempt_seq(&self) -> u32 {
        self.extra.get(ATTEMPT_SEQ_KEY).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0).max(self.attempt_count)
    }

    /// A new attempt: its number, one past every number the job issued, and one try of the budget.
    pub fn issue_attempt_num(&mut self) -> u32 {
        let num = self.attempt_seq().saturating_add(1);
        self.extra.insert(ATTEMPT_SEQ_KEY.to_owned(), Value::from(num));
        self.attempt_count = self.attempt_count.saturating_add(1);
        num
    }
}
fn default_revision() -> u64 { 1 }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub attempt_id: String, pub job_id: String, pub attempt_num: u32, pub host: String,
    pub cores: u32, pub state: JobState, pub exit_code: Option<i32>, pub reason: Option<String>,
    pub log_path: Option<String>, pub started_ms: u64, pub finished_ms: Option<u64>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus { Online, Sleeping, Down, Maintenance }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeRecord {
    pub host: String, pub total_cores: u32, pub status: NodeStatus,
    pub pinned_project: Option<String>, pub maintenance_reason: Option<String>, pub down_reason: Option<String>,
    pub labels: BTreeMap<String, String>, pub last_seen_ms: u64, pub disk_total_bytes: u64, pub disk_used_bytes: u64,
    #[serde(default)] pub memory_total_bytes: u64, #[serde(default)] pub memory_available_bytes: u64,
    #[serde(default)] pub memory_slice_max_bytes: Option<u64>, #[serde(default)] pub tmp_tmpfs_mb: Option<u64>,
    pub gc_runs: u64,
    #[serde(default)] pub measured_load_1m: Option<f64>, #[serde(default)] pub measured_speed_milli: Option<u32>,
    #[serde(default)] pub catalog_speed_milli: Option<u32>, #[serde(default)] pub measured_idle_pct: Option<f64>,
    #[serde(default)] pub cpu_pressure_some_pct: Option<f64>, #[serde(default)] pub measured_wall_ratio: Option<f64>,
    #[serde(default)] pub measured_at_ms: Option<u64>, #[serde(default)] pub sibling_max_cpu_weight: Option<u32>,
    #[serde(default)] pub fab_slice_cpu_weight: Option<u32>, #[serde(default)] pub executor: Option<String>,
    /// Node's last measured I/O and memory full avg60 PSI (%) and scope (`"fab"`, `"node"`, or `"host"`: fab's slices read calm but the host's I/O was past placement.host_io_pressure_max_pct).
    #[serde(default)] pub io_pressure_full_pct: Option<f64>, #[serde(default)] pub memory_pressure_full_pct: Option<f64>,
    #[serde(default)] pub stall_source: Option<String>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

impl NodeRecord {
    /// Set the node's status and the readings `report` carries (load, speed, idle, pressure, wall ratio, disk and
    /// memory), as a probe would record them; a reading it does not carry keeps its value. This is the status write
    /// gen5's `node.up`/`node.down`/`node.sleep`/`node.wake` once were. Those ops are gen3's power verbs now
    /// (node_power), so this has no op of its own: it is the door a fixture writes a node's readings through.
    pub fn apply_report(&mut self, status: NodeStatus, report: &Value) {
        let first = |keys: &[&str]| keys.iter().find_map(|k| report.get(*k));
        let f64_of = |keys: &[&str]| first(keys).and_then(Value::as_f64);
        let u64_of = |keys: &[&str]| first(keys).and_then(Value::as_u64);
        self.status = status;
        self.down_reason = if status == NodeStatus::Down {
            report.get("reason").and_then(Value::as_str).map(str::to_owned)
        } else {
            None
        };
        self.measured_load_1m = f64_of(&["measured_load_1m", "load_1m"]).or(self.measured_load_1m);
        self.measured_speed_milli = u64_of(&["measured_speed_milli", "speed_milli"])
            .and_then(|n| u32::try_from(n).ok())
            .or(self.measured_speed_milli);
        let (idle, pressure) = (f64_of(&["measured_idle_pct"]), f64_of(&["cpu_pressure_some_pct"]));
        let (io_psi, mem_psi) = (
            f64_of(&["io_pressure_full_pct", "io_pressure_pct"]),
            f64_of(&["memory_pressure_full_pct", "memory_pressure_pct"]),
        );
        let ratio = f64_of(&["measured_wall_ratio"]);
        self.measured_idle_pct = idle.or(self.measured_idle_pct);
        self.cpu_pressure_some_pct = pressure.or(self.cpu_pressure_some_pct);
        self.io_pressure_full_pct = io_psi.or(self.io_pressure_full_pct);
        self.memory_pressure_full_pct = mem_psi.or(self.memory_pressure_full_pct);
        if let Some(s) = report.get("stall_source").and_then(Value::as_str).filter(|s| matches!(*s, "fab" | "node")) {
            self.stall_source = Some(s.to_owned());
        }
        self.measured_wall_ratio = ratio.or(self.measured_wall_ratio);
        let carried = first(&["measured_load_1m", "load_1m", "measured_speed_milli", "speed_milli"]).is_some()
            || [idle, pressure, io_psi, mem_psi, ratio].iter().any(Option::is_some);
        if carried {
            self.measured_at_ms = Some(u64_of(&["measured_at_ms"]).unwrap_or_else(now_ms));
        }
        // Equal free space does not imply the same slot contents. A separate disk report has no slot sample.
        if first(&["disk_total_bytes", "disk_used_bytes", "disk_free_bytes"]).is_some() {
            self.extra.remove(crate::probe::SLOT_NOW_KEY);
        }
        if let Some(total) = u64_of(&["disk_total_bytes"]) { self.disk_total_bytes = total; }
        if let Some(used) = u64_of(&["disk_used_bytes"]) {
            self.disk_used_bytes = used;
        } else if let Some(free) = u64_of(&["disk_free_bytes"]) {
            self.disk_used_bytes = self.disk_total_bytes.saturating_sub(free);
        }
        if let Some(m) = u64_of(&["memory_total_bytes"]) { self.memory_total_bytes = m; }
        if let Some(m) = u64_of(&["memory_available_bytes"]) { self.memory_available_bytes = m; }
        self.memory_slice_max_bytes = u64_of(&["memory_slice_max_bytes"]).or(self.memory_slice_max_bytes);
        self.last_seen_ms = now_ms();
    }
}


#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WallSample {
    pub host: String, pub project: String, pub repo: String, pub actual_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub expected_ms: Option<u64>,
    pub finished_ms: u64,
    /// The job's kind identity (`kind_id`, gen3 kinduse kind_of): only the same work run on another node is a comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub kind: Option<String>,
    /// The job's program family (kind_identity::family_of) and the cores it ran on: what a family's expected finish on a
    /// node is learned from (JobEngine::finish_rank). None on a wall recorded before 12-14.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub cores: Option<u32>,
    /// The cores it used over its wall (its command's CPU-seconds / wall seconds): what a kind's learned width is read
    /// from (JobEngine::learned_width, placement.learned_claims). None when its CPU was not read or its run was unmetered
    /// (a docker launch), and on a wall recorded before 12-15: unknown, never 0.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub used_cores: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeHold {
    pub host: String, pub holder: String, pub reason: String, pub created_ms: u64, pub expires_ms: Option<u64>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BookingState { Draining, Active }
fn default_booking_state() -> BookingState { BookingState::Active }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeBooking {
    pub host: String, pub owner: String, pub reason: String,
    #[serde(default = "default_booking_state")] pub state: BookingState,
    #[serde(default)] pub ttl_secs: u64, pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub active_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub drain_until_ms: Option<u64>,
    pub expires_ms: u64, pub displaced_jobs: Vec<String>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookingEndRecord {
    pub node: String, pub book_id: String, pub holder: String, pub ended_at: u64,
    pub by: String, pub why: String, pub rule: String, pub book: Value, pub notice: String,
}

impl NodeBooking {
    /// Whether this booking still holds its node at `now` (either actively draining within its
    /// drain cap, or active before its TTL elapses).
    /// gen3's id for this booking ("b<at>-<six>", server.py op_node_book): the one it was given, else one derived from
    /// the booking itself, so every read and write of it names one id.
    pub fn gen3_id(&self) -> String {
        if let Some(id) = self.book_id() { return id.to_owned(); }
        let at = self.created_ms / 1000;
        format!("b{at}-{}", &sha256_hex(format!("{}\0{}\0{at}", self.host, self.owner).as_bytes())[..6])
    }

    pub fn is_live_at(&self, now: u64) -> bool {
        match self.state {
            BookingState::Draining => self.drain_until_ms.is_none_or(|until| until > now) && self.expires_ms > now,
            BookingState::Active => self.expires_ms > now,
        }
    }
    pub fn is_yielded(&self) -> bool { self.extra.get("yielded").is_some_and(Value::is_object) }
    /// A core booking's count (`fab book HOST --cores N`): placement takes these out of the node's claim capacity.
    pub fn booked_cores(&self) -> Option<u64> { self.extra.get("cores").and_then(Value::as_u64).filter(|c| *c > 0) }
    /// A memory booking's GiB (`fab book HOST --mem-gb N`): placement judges the node's memory less these.
    pub fn booked_mem_gb(&self) -> Option<u64> { self.extra.get("mem_gb").and_then(Value::as_u64).filter(|m| *m > 0) }
    /// A booking of the whole node (neither cores nor memory named, `fab book HOST --whole WHY`): fab places nothing
    /// there while it is live and not yielded. A core or memory booking leaves the node placeable (gen3
    /// node_maintenance.partial_booking).
    pub fn is_whole(&self) -> bool { self.booked_cores().is_none() && self.booked_mem_gb().is_none() }
    pub fn book_id(&self) -> Option<&str> { self.extra.get("id").and_then(Value::as_str) }
}

/// One fleet's grant of one of its rooms to one principal of another fleet (`fabd/roomrelay.py` `room.share`).
/// `consumer` is the principal that drains this fleet's outbox for the grant, always a principal of `dest_fleet`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomGrant {
    pub grant_id: String, pub dest_fleet: String, pub project: String, pub room: String,
    pub grantee: String, pub consumer: String, pub granted_by: String, pub op_id: String,
    pub created_ms: u64, pub revoked_ms: Option<u64>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

/// One relayed post and where it stands: `PENDING` until the consumer drains it, then `DELIVERED` (written as
/// `row_id`), `DROPPED` (unwritable, with `reason`), or `UNKNOWN` (pulled, then unshared before any answer) —
/// which expires at `final_ack_deadline_ms` and is never read as dropped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomDelivery {
    pub project: String, pub op_id: String, pub grant_id: String, pub sender: String, pub consumer: String,
    pub room: String, pub text: String, pub payload_hash: String, pub state: String,
    pub row_id: Option<String>, pub reason: Option<String>, pub created_ms: u64,
    pub pulled_ms: Option<u64>, pub final_ack_deadline_ms: Option<u64>, pub settled_ms: Option<u64>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

/// A keyed relay write (`room.share`, `room.post`): one operation key admits one execution, and the same key with
/// other words is `PAYLOAD_CONFLICT` (`fabd/roomrelay.py` `_existing_op`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomOp {
    pub project: String, pub principal: String, pub verb: String, pub key: String,
    pub payload_hash: String, pub op_id: String, pub created_ms: u64,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateLease {
    pub key: String, pub owner: String, pub fence_epoch: u64, pub acquired_ms: u64,
    pub expires_ms: u64, pub active: bool, #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WitnessHead {
    pub stream: String, pub seq: u64, pub prev_hash: String, pub commit_hash: String,
    pub signer: String, pub ts_ms: u64, #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub key: String, pub principal: String, pub op: String, pub payload_hash: String,
    pub response: Value, pub created_ms: u64, #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

/// The keyed writes whose receipt outlives the process (sqlite_store's gen5_receipts): their whole effect is rows the
/// store keeps, and it stands until another write changes it, so the answer given before a restart is still true after
/// it. Every other keyed write runs again after a restart: its effect went with the process (a live setting, a registered
/// node, the admission switch, a room row, the land bridge's records), ends by itself (a booking, a hold, a lease), or is
/// an act on a node (gc, power), and an old receipt would claim what no longer holds. A cancel's receipt is on its job
/// (`cancel_request`, read by server.rs authorized_receipt).
const LASTING_OPS: &[&str] = &[
    "job.submit", "job.resize", "job.reconcile", "project.onboard", "grant.share", "grant.unshare",
    "admin.project.add", "admin.project.delete", "admin.repo.add", "admin.principal.add", "admin.principal.delete",
    "admin.key.add", "admin.token.add", "admin.credential.revoke", "admin.domain.admin.add", "admin.domain.admin.remove",
    "admin.grant.add", "admin.grant.revoke",
];

impl Receipt {
    pub(crate) fn new(principal: &str, op: &str, key: &str, payload_hash: &str, response: Value) -> Self {
        Self {
            key: key.to_owned(), principal: principal.to_owned(), op: op.to_owned(),
            payload_hash: payload_hash.to_owned(), response, created_ms: now_ms(), extra: BTreeMap::new(),
        }
    }

    /// `LASTING_OPS`, and a project's config document (config.set with `doc`, answered with its revision): a service
    /// setting (config.set with `key`) lives in the process.
    pub(crate) fn lasts(&self) -> bool {
        LASTING_OPS.contains(&self.op.as_str()) || (self.op == "config.set" && self.response.get("revision").is_some())
    }
}

#[derive(Debug, Clone)]
pub enum ReceiptMatch { New, Replay(Value), Conflict { expected_hash: String, actual_hash: String } }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: u64, pub ts_ms: u64, pub actor: String, pub op: String,
    pub payload_hash: String, pub prev_hash: String, pub entry_hash: String,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

impl AuditEntry {
    pub fn compute_hash(prev_hash: &str, seq: u64, ts_ms: u64, actor: &str, op: &str, payload_hash: &str) -> String {
        sha256_hex(format!("{prev_hash}\0{seq}\0{ts_ms}\0{actor}\0{op}\0{payload_hash}").as_bytes())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreSnapshot {
    pub schema_version: u32, pub domain_id: String, pub writer_epoch: u64, pub writer_instance: String,
    pub audit_seq: u64, pub audit_head_hash: String, pub settings: BTreeMap<String, Value>,
    pub principals: BTreeMap<String, Principal>, pub projects: BTreeMap<String, Project>, pub repos: BTreeMap<String, Repo>,
    pub grants: Vec<Grant>, pub forge_keys: BTreeMap<String, ForgeKeyRecord>, pub jobs: BTreeMap<String, JobRecord>,
    pub attempts: BTreeMap<String, AttemptRecord>, pub nodes: BTreeMap<String, NodeRecord>,
    pub node_holds: BTreeMap<String, NodeHold>, pub bookings: BTreeMap<String, NodeBooking>,
    #[serde(default)] pub displaced_bookings: BTreeMap<String, NodeBooking>,
    #[serde(default)] pub booking_ends: Vec<BookingEndRecord>,
    #[serde(default)] pub room_grants: Vec<RoomGrant>, #[serde(default)] pub room_deliveries: BTreeMap<String, RoomDelivery>,
    #[serde(default)] pub room_ops: Vec<RoomOp>, pub state_leases: BTreeMap<String, StateLease>,
    pub witness_heads: BTreeMap<String, WitnessHead>, pub witness_history: BTreeMap<String, Vec<WitnessHead>>,
    pub receipts: BTreeMap<String, Receipt>, #[serde(default)] pub wall_samples: Vec<WallSample>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

impl StoreSnapshot {
    pub fn new(domain_id: &str, writer_epoch: u64, writer_instance: String) -> Self {
        let mut principals = BTreeMap::new();
        principals.insert("root".to_owned(), Principal {
            name: "root".to_owned(), domain_admin: true, active: true,
            keys: Vec::new(), tokens: Vec::new(), created_ms: now_ms(), extra: BTreeMap::new(),
        });
        Self {
            schema_version: DEFAULT_SCHEMA_VERSION, domain_id: domain_id.to_owned(), writer_epoch, writer_instance,
            audit_seq: 0, audit_head_hash: ZERO_HASH.to_owned(), settings: BTreeMap::new(), principals,
            projects: BTreeMap::new(), repos: BTreeMap::new(), grants: Vec::new(), forge_keys: BTreeMap::new(),
            jobs: BTreeMap::new(), attempts: BTreeMap::new(), nodes: BTreeMap::new(), node_holds: BTreeMap::new(),
            bookings: BTreeMap::new(), displaced_bookings: BTreeMap::new(), booking_ends: Vec::new(), room_grants: Vec::new(), room_deliveries: BTreeMap::new(),
            room_ops: Vec::new(), state_leases: BTreeMap::new(), witness_heads: BTreeMap::new(),
            witness_history: BTreeMap::new(), receipts: BTreeMap::new(), wall_samples: Vec::new(), extra: BTreeMap::new(),
        }
    }
}

impl StoreSnapshot {
    fn principal_for_bind(&mut self, actor: &str, taken: bool, err_msg: &str) -> Result<&mut Principal, FabError> {
        if taken { return Err(FabError::bad_request(err_msg)); }
        self.principals.get_mut(actor).ok_or_else(|| FabError::not_found(format!("principal '{actor}' not found")))
    }

    pub(crate) fn bind_signing_key(&mut self, actor: &str, key: PrincipalKey) -> Result<(), FabError> {
        let id = signing_identity(&key.public_key_hex);
        let taken = self.principals.values().any(|p| p.keys.iter().any(|k| signing_identity(&k.public_key_hex) == id));
        self.principal_for_bind(actor, taken, "signing key is already bound")?.keys.push(key);
        Ok(())
    }

    pub(crate) fn bind_bearer(&mut self, actor: &str, token: PrincipalToken) -> Result<(), FabError> {
        let taken = self.principals.values().any(|p| p.tokens.iter().any(|t| t.token_sha256 == token.token_sha256));
        self.principal_for_bind(actor, taken, "bearer credential is already bound")?.tokens.push(token);
        Ok(())
    }

    fn unique_active_binding(&self, bound: impl Fn(&Principal) -> bool, active: impl Fn(&Principal) -> bool) -> Option<&Principal> {
        let mut matches = self.principals.values().filter(|p| bound(p));
        let holder = matches.next()?;
        (matches.next().is_none() && holder.active && active(holder)).then_some(holder)
    }
}

#[derive(PartialEq, Eq)]
enum SigningIdentity<'a> { SshEd25519(Cow<'a, str>), Exact(&'a str) }

// Compare both of the existing Ed25519 encodings by public key, not comment or
// spelling. This is only a collision check; it doesn't accept new proof forms.
fn signing_identity(key: &str) -> SigningIdentity<'_> {
    let mut words = key.split_ascii_whitespace();
    if let (Some("ssh-ed25519"), Some(blob)) = (words.next(), words.next()) {
        return SigningIdentity::SshEd25519(Cow::Borrowed(blob));
    }
    if let Some(raw) = (key.len() == 64).then(|| hex_decode_lower(key)).flatten() {
        // SSH public key blob: string "ssh-ed25519", string 32-byte public key.
        const PREFIX: &[u8] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";
        let mut blob = [0; 51];
        blob[..PREFIX.len()].copy_from_slice(PREFIX);
        blob[PREFIX.len()..].copy_from_slice(&raw);
        return SigningIdentity::SshEd25519(Cow::Owned(base64_encode(&blob)));
    }
    SigningIdentity::Exact(key)
}

pub(crate) fn receipt_key(principal: &str, op: &str, key: &str) -> String { format!("{principal}\0{op}\0{key}") }

// ---------------------------------------------------------------------------
// Store trait (clean SQLite v15 plug-in seam)
// ---------------------------------------------------------------------------

pub trait FabStore: Send {
    fn writer_epoch(&self) -> u64;
    fn writer_instance(&self) -> &str;
    fn snapshot(&self) -> &StoreSnapshot;
    fn snapshot_mut(&mut self) -> &mut StoreSnapshot;
    fn commit(&mut self) -> Result<(), FabError>;

    /// A job the snapshot does not hold, read from the store's own rows: a store may load only a bounded window of
    /// finished jobs (`store.finished_jobs_load_bytes`), while gen3 answered a read of any job it kept. A snapshot that
    /// holds just that job and its attempts, or None when the store has no such job. A store holding every job in
    /// memory has none beyond it.
    fn job_beyond_snapshot(&self, _job_id: &str) -> Result<Option<StoreSnapshot>, FabError> {
        Ok(None)
    }

    /// A receipt the snapshot does not hold, read from the store's own rows: a keyed write answered before this process
    /// opened the store. A store that keeps none has none beyond its snapshot.
    fn receipt_beyond_snapshot(&self, _principal: &str, _op: &str, _idempotency_key: &str) -> Result<Option<Receipt>, FabError> {
        Ok(None)
    }
    fn append_audit(&mut self, actor: &str, op: &str, payload_hash: &str) -> Result<AuditEntry, FabError>;
    fn verify_audit_chain(&self) -> Result<u64, FabError>;

    fn get_principal(&self, name: &str) -> Option<&Principal> { self.snapshot().principals.get(name) }

    /// A proved key names at most one recorded actor, including historical bindings.
    fn principal_for_key(&self, public_key: &str) -> Option<&Principal> {
        let id = signing_identity(public_key);
        self.snapshot().unique_active_binding(
            |p| p.keys.iter().any(|k| signing_identity(&k.public_key_hex) == id),
            |p| p.keys.iter().any(|k| !k.revoked && k.public_key_hex == public_key),
        )
    }

    /// An active signing key id matched by the gateway's `authorized_keys` (`bridge.sock`).
    fn principal_for_key_id(&self, key_id: &str) -> Option<&Principal> {
        if key_id.is_empty() { return None; }
        self.snapshot().unique_active_binding(
            |p| p.keys.iter().any(|k| k.key_id == key_id),
            |p| p.keys.iter().any(|k| !k.revoked && k.key_id == key_id),
        )
    }

    /// A bearer digest names at most one recorded actor, who must still be a domain admin.
    fn principal_for_token_sha256(&self, token_sha256: &str) -> Option<&Principal> {
        self.snapshot().unique_active_binding(
            |p| p.tokens.iter().any(|t| t.token_sha256 == token_sha256),
            |p| p.domain_admin && p.tokens.iter().any(|t| !t.revoked && t.token_sha256 == token_sha256),
        )
    }

    fn principal_has_any_grant(&self, principal: &str) -> bool {
        self.snapshot().grants.iter().any(|g| !g.revoked && g.principal == principal)
    }

    fn principal_has_grant(&self, principal: &str, capability: &str, project: Option<&str>, repo: Option<&str>) -> bool {
        self.snapshot().grants.iter().any(|g| {
            !g.revoked && g.principal == principal && g.capability == capability
                && g.project.as_deref().is_none_or(|gp| project == Some(gp))
                // Match Gen3 fabd/server.py: a repo verb needs a grant on that repo;
                // project-wide grants (g.repo == None) never confer repo rights.
                && g.repo.as_deref() == repo
        })
    }

    /// What the receipt under this principal's key answers; one that cannot be read is an error, never `New`.
    fn check_receipt(&self, principal: &str, op: &str, idempotency_key: &str, payload_hash: &str) -> Result<ReceiptMatch, FabError> {
        let beyond;
        let held = match self.snapshot().receipts.get(&receipt_key(principal, op, idempotency_key)) {
            Some(r) => Some(r),
            None => { beyond = self.receipt_beyond_snapshot(principal, op, idempotency_key)?; beyond.as_ref() }
        };
        Ok(match held {
            None => ReceiptMatch::New,
            Some(r) if r.payload_hash == payload_hash => ReceiptMatch::Replay(r.response.clone()),
            Some(r) => ReceiptMatch::Conflict { expected_hash: r.payload_hash.clone(), actual_hash: payload_hash.to_owned() },
        })
    }

    /// Commit with the receipt just put under `lookup`; a store with rows of its own writes that one receipt beside them.
    fn commit_receipt(&mut self, _lookup: &str) -> Result<(), FabError> { self.commit() }

    /// Keep `response` as the answer under this principal's key. A commit that fails leaves the receipt as it was.
    fn record_receipt(&mut self, principal: &str, op: &str, idempotency_key: &str, payload_hash: &str, response: Value) -> Result<(), FabError> {
        let lookup = receipt_key(principal, op, idempotency_key);
        let was = self.snapshot_mut().receipts.insert(lookup.clone(), Receipt::new(principal, op, idempotency_key, payload_hash, response));
        let kept = self.commit_receipt(&lookup);
        if kept.is_err() {
            let receipts = &mut self.snapshot_mut().receipts;
            match was { Some(r) => receipts.insert(lookup, r), None => receipts.remove(&lookup) };
        }
        kept
    }
}
