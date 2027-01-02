//! The `FabStore` trait and its domain records.

use crate::run_history::RunHistory;
use crate::{base64_encode, now_ms, FabError, DEFAULT_SCHEMA_VERSION};
use crate::rows::Rows;
use fleetd_infra::crypto::{hex_decode_lower, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

pub const ZERO_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

// ---------------------------------------------------------------------------
// Domain records
// ---------------------------------------------------------------------------

/// The principal extra that says who revoked it and when (`{by, at_ms}`).
pub(crate) const REVOKED_KEY: &str = "revoked";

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

impl Grant {
    /// Keep retired rights readable and revocable, but not as authority even for an any-grant read.
    pub(crate) fn active(&self) -> bool {
        !self.revoked && !matches!(self.capability.as_str(), "room.use" | "room.share" | "state.lease")
    }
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

/// `JobRecord.extra` key: the highest attempt number the job ever issued.
pub const ATTEMPT_SEQ_KEY: &str = "attempt_seq";

/// `AttemptRecord.extra` key: the job got this attempt's try back (a drain or a restart withdrew it).
pub const ATTEMPT_REFUNDED_KEY: &str = "refunded";

/// `JobRecord.extra` / `AttemptRecord.extra` key recording why a terminal `FAILED` job failed (`"infra"` vs `"test"`).
pub const FAILURE_CLASS_KEY: &str = "failure_class";

/// Classification of why a terminal `FAILED` job failed (`"infra"` vs `"test"`).
///
/// Surfaces on `job.get` and `job.list` so callers (e.g. `fleet q stack` Layer 2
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

/// When a job's place in line began again, in ms: its own overrun put it back (JobEngine::try_overrun_requeue).
pub const LINE_SINCE_KEY: &str = "line_since_ms";
/// How long a job had waited in the queue in all when its attempt started; a requeue carries it on as what it waited before.
pub const STARTED_WAITED_KEY: &str = "started_waited_ms";
pub const WAITED_BEFORE_KEY: &str = "waited_before_ms";

impl JobRecord {
    /// When the job last entered the queue. The patiences count from it (a pin's, a speed floor's, a drain's, a collection's)
    /// and so does its deadline: a requeue starts them again.
    pub fn entered_ms(&self) -> u64 { if self.queued_ms > 0 { self.queued_ms } else { self.created_ms } }

    /// Since when the job stands in line, its place among the waiting. A requeue fab caused (a reserve took its cores
    /// back, its node stopped, filled up or was lost, fabd restarted) keeps the first entry, so work fab sent back
    /// stands where it stood; its own overrun starts a new one.
    pub fn line_since_ms(&self) -> u64 {
        self.extra.get(LINE_SINCE_KEY).and_then(Value::as_u64)
            .or((self.requeue_count > 0 && self.created_ms > 0).then_some(self.created_ms))
            .map_or(self.entered_ms(), |since| since.min(self.entered_ms()))
    }

    /// How long it has waited in the queue at `now`, in ms, over every requeue fab caused: the wait people and alarms
    /// read. Its runs are no wait.
    pub fn waited_ms(&self, now: u64) -> u64 {
        self.extra.get(WAITED_BEFORE_KEY).and_then(Value::as_u64).unwrap_or(0).saturating_add(now.saturating_sub(self.entered_ms()))
    }

    /// Queued with no attempt: it holds no grant, and its cores are only what it asks for.
    pub(crate) fn waits_unplaced(&self) -> bool { self.state == JobState::Accepted && self.current_attempt_id.is_none() }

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

/// Keep both values even in the runner cache: a failed reload, or a delayed launch or
/// resize, must not turn a temporary reserve into a standing one.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NodeReserve {
    pub threads: Option<u32>,
    pub ram_gb: Option<f64>,
    pub situational: Option<SituationalReserve>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct SituationalReserve {
    pub until: f64,
    pub threads: Option<u32>,
    pub ram_gb: Option<f64>,
}

impl NodeReserve {
    pub fn at(self, now_s: f64) -> (Option<f64>, Option<u32>) {
        match self.situational {
            Some(s) if now_s < s.until => (s.ram_gb.or(self.ram_gb), s.threads.or(self.threads)),
            _ => (self.ram_gb, self.threads),
        }
    }

    pub fn effective(self) -> (u32, u64) {
        let (ram, threads) = self.at(now_ms() as f64 / 1000.0);
        (threads.unwrap_or_default(), (ram.unwrap_or_default() * crate::BYTES_PER_GIB as f64) as u64)
    }
}

impl NodeRecord {
    pub(crate) fn reserve(&self) -> NodeReserve {
        NodeReserve {
            threads: self.extra.get("reserve_threads").or_else(|| self.extra.get("capabilities")?.get("reserve_threads"))
                .and_then(Value::as_u64).and_then(|r| u32::try_from(r).ok()),
            ram_gb: self.extra.get("reserve_ram_gb").and_then(Value::as_f64).filter(|f| f.is_finite() && *f >= 0.0),
            situational: self.extra.get("reserve_situational").and_then(|v| SituationalReserve::deserialize(v).ok()),
        }
    }

    /// Set the node's status and the readings `report` carries (load, speed, idle, pressure, wall ratio, disk and memory), as a probe would record them; a reading it does not carry keeps its value.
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
            self.extra.remove(crate::probe::IDLE_WINDOW_START_MS_KEY);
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
    #[serde(default, skip_serializing_if = "Option::is_none")] pub kind: Option<String>,
    /// The job's program family (kind_identity::family_of) and the cores it ran on: what a family's expected finish on
    /// a node is learned from (JobEngine::finish_rank).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub cores: Option<u32>,
    /// The cores it used over its wall (its command's CPU-seconds / wall seconds): what a kind's learned width is read
    /// from (JobEngine::learned_width, placement.learned_claims).
    #[serde(default, skip_serializing_if = "Option::is_none")] pub used_cores: Option<f64>,
    /// The most memory its run held (its terminal record's `memory_bytes`, the resource meter's peak): what a kind's
    /// measured peak on a node class is read from (light_node::NodeClass's floor, placement.node_class_memory_guard).
    /// None when the node read none, its run was unmetered, or its wall was recorded before the meter's peak: unknown,
    /// never 0.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub memory_bytes: Option<u64>,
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
    pub fn prior_id(&self) -> String {
        if let Some(id) = self.book_id() { return id.to_owned(); }
        let at = self.created_ms / 1000;
        format!("b{at}-{}", &sha256_hex(format!("{}\0{}\0{at}", self.host, self.owner).as_bytes())[..6])
    }

    /// Whether this booking still holds its node at `now` (either actively draining within its
    /// drain cap, or active before its TTL elapses).
    pub fn is_live_at(&self, now: u64) -> bool {
        !self.is_planned_at(now) && match self.state {
            BookingState::Draining => self.drain_until_ms.is_none_or(|until| until > now) && self.expires_ms > now,
            BookingState::Active => self.expires_ms > now,
        }
    }
    /// A round planned for a later hour (`fab book HOST --at TIME`): `created_ms` is that hour, and until it comes the
    /// booking holds nothing and no sweep reads it. Only a marked one: a caller's clock may be a moment behind a new booking.
    pub fn is_planned_at(&self, now: u64) -> bool { self.created_ms > now && self.extra.contains_key(PLANNED_KEY) }
    /// In force or still to come.
    pub fn stands(&self, now: u64) -> bool { self.is_planned_at(now) || self.is_live_at(now) }
    pub fn is_yielded(&self) -> bool { self.extra.get("yielded").is_some_and(Value::is_object) }
    /// A core booking's count (`fab book HOST --cores N`): placement takes these out of the node's claim capacity.
    pub fn booked_cores(&self) -> Option<u64> { self.extra.get("cores").and_then(Value::as_u64).filter(|c| *c > 0) }
    /// Whether `actor` made it for the name that holds it: a seat books under its own name, and fab knows the seat by its principal.
    pub fn made_by(&self, actor: &str) -> bool { self.extra.get(crate::placement_health::BOOKED_BY_KEY).and_then(Value::as_str) == Some(actor) }
    /// The principal used to start the drain, even if a seat signed as its own maker. Older rows have only the owner.
    pub(crate) fn resolved_holder(&self) -> Option<&str> {
        self.extra.get(crate::placement_health::HOLDER_PRINCIPAL_KEY).and_then(Value::as_str).filter(|p| !p.is_empty())
    }
    /// Whether `actor` holds it: the holder's name is its own (through seat rename lineage when `global` is set),
    /// or `fab book set` found the name to be that principal's (HOLDER_PRINCIPAL_KEY) and another made it.
    pub fn held_by_in(&self, global: Option<&std::path::Path>, actor: &str) -> bool {
        crate::seat_lineage::same_seat(global, &self.owner, actor)
            || !self.made_by(actor) && self.resolved_holder().is_some_and(|p| crate::seat_lineage::same_seat(global, p, actor))
    }
    /// The seat or session that asks (`from`, node.book `from`: what the caller's client says of itself) is the one that made it,
    /// resolving seat names through `global`'s rename lineage.
    pub fn made_from_in(&self, global: Option<&std::path::Path>, from: &Value) -> bool {
        crate::seat_lineage::same_from(global, self.extra.get(crate::placement_health::BOOKED_FROM_KEY), from)
    }
    /// It is `actor`'s own, as `fab book HOST end --id B` asks it: in its name, made by it, or made from the same seat or session.
    pub fn is_own_of_in(&self, global: Option<&std::path::Path>, actor: &str, from: &Value) -> bool {
        self.held_by_in(global, actor) || self.made_by(actor) || self.made_from_in(global, from)
    }
    pub fn holder_inferred(&self) -> bool {
        self.extra.get(crate::placement_health::HOLDER_INFERRED_KEY).and_then(Value::as_bool).unwrap_or(false)
    }
    /// Asked with `--whole WHY`: a restart, a cool-down or a reading that wants the node empty. Idle is what it is for,
    /// so it is lent to nobody and stands until its hours end or its holder ends it.
    pub fn asked_whole(&self) -> bool { self.extra.get("whole").and_then(Value::as_str).is_some() }
    /// Its run started on whole cores held apart from fab's jobs (`--fixed`, engine::fixed_booking): they are lent to nobody.
    pub fn is_fixed(&self) -> bool { self.extra.contains_key("fixed_cpus") }
    /// A memory booking's GiB (`fab book HOST --mem-gb N`): placement judges the node's memory less these.
    pub fn booked_mem_gb(&self) -> Option<u64> { self.extra.get("mem_gb").and_then(Value::as_u64).filter(|m| *m > 0) }
    /// A booking of the whole node (neither cores nor memory named, `fab book HOST --whole WHY`): fab places nothing there while it is live and not yielded.
    pub fn is_whole(&self) -> bool { self.booked_cores().is_none() && self.booked_mem_gb().is_none() && !self.holds_cards_only() }
    /// A cards booking that named no cores or memory (`fab book HOST --hours N --purpose 'cards=C WHAT'`, recorded under
    /// booking.cards_hold_cpu false): it holds its cards and no CPU, so every core of its node stays fab's from its start.
    pub fn holds_cards_only(&self) -> bool { self.extra.get(CARDS_ONLY_KEY).and_then(Value::as_bool).unwrap_or(false) }
    pub fn book_id(&self) -> Option<&str> { self.extra.get("id").and_then(Value::as_str) }
    /// What names this booking among its node's: its id, or for a record made without one, when it was made.
    pub fn key(&self) -> String { self.book_id().map_or_else(|| format!("at{}", self.created_ms), str::to_owned) }
    pub fn prio(&self) -> u64 { self.extra.get("prio").and_then(Value::as_u64).unwrap_or(0) }
    /// What the run is for: the book's purpose, else the reason of a booking made with only that.
    pub fn purpose(&self) -> &str {
        self.extra.get("purpose").and_then(Value::as_str).filter(|p| !p.is_empty())
            .unwrap_or_else(|| self.reason.strip_prefix("book: ").unwrap_or(if self.reason == "book" { "" } else { &self.reason }))
    }
    /// What the two hold that only one may have, or None: a card both name, or the node where one of them is whole. A whole
    /// booking stands alone (mostly a timing run, and work on any card uses memory bandwidth, disk and CPU). Core and memory
    /// counts add up instead (`Bookings::refusal`), and a yielded booking holds its cards only.
    pub fn clash(&self, other: &Self) -> Option<String> {
        let (mine, theirs) = (purpose_cards(self.purpose()), purpose_cards(other.purpose()));
        // A name without its number (cards=x) means any of its kind (x-0, x-1).
        let same = |a: &str, b: &str| a == b || a.strip_prefix(b).or_else(|| b.strip_prefix(a)).is_some_and(|rest| rest.starts_with('-'));
        if let Some(card) = mine.iter().find(|a| theirs.iter().any(|b| same(a, b))) { return Some(format!("both name the card {card}")); }
        let whole = |b: &Self| !b.is_yielded() && b.is_whole();
        let holds = |b: &Self, cards: &BTreeSet<String>| !b.is_yielded() || !cards.is_empty();
        ((whole(self) && holds(other, &theirs)) || (whole(other) && holds(self, &mine)))
            .then(|| "a --whole booking takes the whole node, its cards too, and stands beside no other".to_owned())
    }
}

/// The cards a booking's purpose names (`cards=A,B WHAT`), in lower case.
pub fn purpose_cards(purpose: &str) -> BTreeSet<String> {
    purpose.split(|c: char| c.is_whitespace() || c == ';')
        .filter_map(|word| word.split_once('=').filter(|(k, _)| k.eq_ignore_ascii_case("cards")))
        .flat_map(|(_, cards)| cards.split(',')).filter(|card| !card.is_empty()).map(str::to_ascii_lowercase).collect()
}

/// The bookings of every node, each in the order it was made. A node has one or more of them or no entry: two stand side by
/// side unless they want the same thing (`refusal`), so every reader takes all of a node's, never "the" booking.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Bookings(BTreeMap<String, Vec<NodeBooking>>);

impl Bookings {
    pub fn on(&self, host: &str) -> &[NodeBooking] { self.0.get(host).map_or(&[], Vec::as_slice) }
    pub fn on_mut(&mut self, host: &str) -> &mut [NodeBooking] { self.0.get_mut(host).map_or(&mut [], Vec::as_mut_slice) }
    /// The bookings on `host` in force at `now`.
    pub fn live_on<'a>(&'a self, host: &str, now: u64) -> impl Iterator<Item = &'a NodeBooking> { self.on(host).iter().filter(move |b| b.is_live_at(now)) }
    /// Those of them that hold cores or memory now: a yielded one gave its own back.
    pub fn holding<'a>(&'a self, host: &str, now: u64) -> impl Iterator<Item = &'a NodeBooking> { self.live_on(host, now).filter(|b| !b.is_yielded()) }
    pub fn find_mut(&mut self, host: &str, key: &str) -> Option<&mut NodeBooking> { self.on_mut(host).iter_mut().find(|b| b.key() == key) }
    pub fn values(&self) -> impl Iterator<Item = &NodeBooking> { self.0.values().flatten() }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut NodeBooking> { self.0.values_mut().flatten() }
    /// The bookings past each node's first, "HOST ID of HOLDER" each: an older fabd reads the first only.
    pub fn past_first(&self) -> Vec<String> {
        self.0.iter().flat_map(|(host, list)| list.iter().skip(1).map(move |b| format!("{host} {} of {}", b.key(), b.owner))).collect()
    }
    pub fn by_node(&self) -> &BTreeMap<String, Vec<NodeBooking>> { &self.0 }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
    pub fn add(&mut self, booking: NodeBooking) { self.0.entry(booking.host.clone()).or_default().push(booking); }
    pub fn remove(&mut self, host: &str, key: &str) -> Option<NodeBooking> {
        let list = self.0.get_mut(host)?;
        let gone = list.iter().position(|b| b.key() == key).map(|i| list.remove(i));
        if list.is_empty() { self.0.remove(host); }
        gone
    }
    /// Every booking `host` carries goes with its record: the node's whole list, live or not.
    pub fn remove_host(&mut self, host: &str) { self.0.remove(host); }
    /// Why `new` cannot stand on its node beside the bookings whose hours it shares (in force at `now` or planned), and
    /// which of them is in its way, or None: one clashes with it (`NodeBooking::clash`), or the cores or memory of all of them come to more than `node` has
    /// (an unknown count refuses nothing). In the way of a sum is the lowest prio that holds any of it, the latest made first.
    pub fn refusal<'a>(&'a self, new: &NodeBooking, node: Option<&NodeRecord>, now: u64) -> Option<(&'a NodeBooking, String)> {
        let (from, to) = (new.created_ms.max(now), new.expires_ms);
        let shares = move |b: &&NodeBooking| b.stands(now) && b.expires_ms > from && b.created_ms < to;
        if let Some(hit) = self.on(&new.host).iter().filter(shares).filter_map(|b| new.clash(b).map(|why| (b, why))).max_by_key(|(b, _)| b.prio()) { return Some(hit); }
        if new.is_yielded() { return None; }
        let has = node.map_or((0, 0), |n| (u64::from(n.total_cores), n.memory_total_bytes / crate::BYTES_PER_GIB));
        let cores: fn(&NodeBooking) -> Option<u64> = NodeBooking::booked_cores;
        [(cores, has.0, "cores"), (NodeBooking::booked_mem_gb, has.1, "GB of memory")].into_iter().find_map(|(of, has, unit)| {
            let want = of(new).filter(|_| has > 0)?;
            // The fullest moment of the new one's hours: as they begin, or as a later round begins in them.
            std::iter::once(from).chain(self.on(&new.host).iter().filter(shares).map(|b| b.created_ms).filter(|&t| t > from)).find_map(|t| {
                let at = || self.on(&new.host).iter().filter(shares).filter(move |b| !b.is_yielded() && of(b).is_some() && b.created_ms <= t && b.expires_ms > t);
                let held: u64 = at().filter_map(of).sum();
                let last = at().min_by_key(|b| (b.prio(), std::cmp::Reverse(b.created_ms)))?;
                (held.saturating_add(want) > has).then(|| (last, format!("bookings hold {held} of its {has} {unit}, and {want} more do not fit")))
            })
        })
    }
}

/// The booking extra that marks a round planned for a later hour (NodeBooking::is_planned_at).
pub const PLANNED_KEY: &str = "planned";

/// The booking extra that marks a cards-only booking (NodeBooking::holds_cards_only).
pub const CARDS_ONLY_KEY: &str = "cards_only";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomGrant {
    pub grant_id: String, pub dest_fleet: String, pub project: String, pub room: String,
    pub grantee: String, pub consumer: String, pub granted_by: String, pub op_id: String,
    pub created_ms: u64, pub revoked_ms: Option<u64>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

/// One relayed post and where it stands: `PENDING` until the consumer drains it, then `DELIVERED` (written as
/// `row_id`), `DROPPED` (unwritable, with `reason`), or `UNKNOWN` (pulled, then unshared before any answer) —
/// which expires at `final_ack_deadline_ms` and is never read as dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomDelivery {
    pub project: String, pub op_id: String, pub grant_id: String, pub sender: String, pub consumer: String,
    pub room: String, pub text: String, pub payload_hash: String, pub state: String,
    pub row_id: Option<String>, pub reason: Option<String>, pub created_ms: u64,
    pub pulled_ms: Option<u64>, pub final_ack_deadline_ms: Option<u64>, pub settled_ms: Option<u64>,
    #[serde(flatten, default)] pub extra: BTreeMap<String, Value>,
}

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

/// The keyed writes whose receipt outlives the process (sqlite_store's current_receipts): their whole effect is rows the
/// store keeps, and it stands until another write changes it, so the answer given before a restart is still true after
/// it. Every other keyed write runs again after a restart: its effect went with the process (a live setting, a registered
/// node, the admission switch, the land bridge's records), ends by itself (a booking, a hold, a lease), or is
/// an act on a node (gc, power), and an old receipt would claim what no longer holds. A cancel's receipt is on its job
/// (`cancel_request`, read by server.rs authorized_receipt).
const LASTING_OPS: &[&str] = &[
    "job.submit", "job.resize", "job.priority", "job.reconcile", "project.onboard", "project.rename", "admin.project.rename",
    "admin.project.add", "admin.project.delete", "admin.project.onboard", "admin.repo.add", "admin.principal.add", "admin.principal.delete",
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
/// `of`: the job the key already names, where what it answered was a job.
pub enum ReceiptMatch { New, Replay(Value), Conflict { expected_hash: String, actual_hash: String, of: Option<String> } }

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
    pub grants: Vec<Grant>, pub forge_keys: BTreeMap<String, ForgeKeyRecord>, pub jobs: Rows<JobRecord>,
    pub attempts: Rows<AttemptRecord>, pub nodes: BTreeMap<String, NodeRecord>,
    /// The one hold a node is under: `fab maint`, a drain, a power or reboot transition.
    pub node_holds: BTreeMap<String, NodeHold>, pub bookings: Bookings,
    /// The node's RED hold (crate::node_drain), which stands beside any plain hold: it fences land and gate work only, so it
    /// is no maintenance and a reader of `node_holds` never meets one.
    #[serde(default)] pub red_holds: BTreeMap<String, NodeHold>,
    /// The plain holds that stand under each node's `node_holds` one, strictest first: another setter's, which rises to its
    /// place when that ends (crate::node_drain::stand).
    #[serde(default)] pub under_holds: BTreeMap<String, Vec<NodeHold>>,
    /// Bookings a higher one took their place from: each stands again once nothing on its node clashes with it.
    #[serde(default)] pub displaced_bookings: Bookings,
    #[serde(default)] pub booking_ends: Vec<BookingEndRecord>,
    /// The project names an admin removed ({by, at_ms}), until one adds the name again: no onboarding brings one back.
    #[serde(default)] pub removed_projects: BTreeMap<String, Value>,
    /// Each computer's drive readings by node name (engine::drive_wear); "local" also where this computer is no node.
    #[serde(default)] pub drive_wear: BTreeMap<String, Value>,
    #[serde(default)] pub room_grants: Vec<RoomGrant>, #[serde(default)] pub room_deliveries: Rows<RoomDelivery>,
    #[serde(default)] pub room_ops: Vec<RoomOp>, pub state_leases: BTreeMap<String, StateLease>,
    pub witness_heads: BTreeMap<String, WitnessHead>, pub witness_history: BTreeMap<String, Vec<WitnessHead>>,
    pub receipts: BTreeMap<String, Receipt>,
    /// The finished runs placement learns from.
    #[serde(default)] pub wall_samples: RunHistory,
    /// Set once finished jobs are on disk alone, past `store.finished_jobs_load_bytes` at the open or since: every job
    /// submitted since this moment is in `jobs`, an older finished one may not be. A read over an earlier window says so.
    #[serde(skip)] pub finished_held_since_ms: Option<u64>,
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
            jobs: Rows::default(), attempts: Rows::default(), nodes: BTreeMap::new(), node_holds: BTreeMap::new(),
            red_holds: BTreeMap::new(), under_holds: BTreeMap::new(), removed_projects: BTreeMap::new(), drive_wear: BTreeMap::new(),
            bookings: Bookings::default(), displaced_bookings: Bookings::default(), booking_ends: Vec::new(), room_grants: Vec::new(), room_deliveries: Rows::default(),
            room_ops: Vec::new(), state_leases: BTreeMap::new(), witness_heads: BTreeMap::new(),
            witness_history: BTreeMap::new(), receipts: BTreeMap::new(), wall_samples: RunHistory::default(), finished_held_since_ms: None,
            extra: BTreeMap::new(),
        }
    }
}

impl StoreSnapshot {
    /// A copy of the live work for a round that runs outside the store lock: the settings, the nodes with their holds
    /// and bookings, each unfinished job and the attempt it runs. The finished jobs stay behind the lock: the snapshot
    /// keeps every one it ever held, and a copy of them all is hundreds of MB. A round that reads history takes what it
    /// needs from it under the lock.
    pub(crate) fn live_work(&self) -> Self {
        let jobs: Rows<JobRecord> = self.jobs.iter().filter(|(_, j)| j.state.is_live()).map(|(id, j)| (id.clone(), j.clone())).collect();
        let attempts = jobs.values().filter_map(|j| self.attempts.get_key_value(j.current_attempt_id.as_deref()?))
            .map(|(id, a)| (id.clone(), a.clone())).collect();
        Self {
            settings: self.settings.clone(), jobs, attempts, nodes: self.nodes.clone(), node_holds: self.node_holds.clone(),
            under_holds: self.under_holds.clone(), red_holds: self.red_holds.clone(),
            bookings: self.bookings.clone(), displaced_bookings: self.displaced_bookings.clone(),
            principals: BTreeMap::new(),
            ..Self::new(&self.domain_id, self.writer_epoch, self.writer_instance.clone())
        }
    }

    /// Forget the receipts past the store's bounds: older than `keep_ms` (0: none by age), and past the newest `max`
    /// (0: no count bound), oldest first by creation, then by key. The bounds are what the store's own rows keep
    /// (`store.receipts_keep_days`, `store.receipts_max`): a receipt the process holds answers no longer than the rows do.
    pub fn prune_receipts(&mut self, keep_ms: u64, max: u64) {
        if keep_ms > 0 {
            let floor = now_ms().saturating_sub(keep_ms);
            self.receipts.retain(|_, r| r.created_ms >= floor);
        }
        if max > 0 && (self.receipts.len() as u64) > max {
            let drop = self.receipts.len() - max as usize;
            let mut oldest: Vec<(u64, String)> = self.receipts.iter().map(|(k, r)| (r.created_ms, k.clone())).collect();
            oldest.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            for (_, k) in oldest.iter().take(drop) { self.receipts.remove(k); }
        }
    }

    /// Forget the witness history past the store's bounds: older than `keep_ms` (0: none by age), and past the newest `max`
    /// (0: no count bound), oldest first by timestamp. The bounds mirror what the database keeps for witness heads
    /// (`store.witness_history_keep_days`, `store.witness_history_max`): a witness the process holds answers no longer than the rows do.
    pub fn prune_witness_history(&mut self, keep_ms: u64, max: u64) {
        if keep_ms > 0 {
            let floor = now_ms().saturating_sub(keep_ms);
            for heads in self.witness_history.values_mut() {
                heads.retain(|h| h.ts_ms >= floor);
            }
            self.witness_history.retain(|_, heads| !heads.is_empty());
        }
        if max > 0 {
            let total: usize = self.witness_history.values().map(|v| v.len()).sum();
            if (total as u64) > max {
                let drop = total - max as usize;
                let mut all: Vec<(u64, String, usize)> = Vec::new();
                for (stream, heads) in self.witness_history.iter() {
                    for (i, h) in heads.iter().enumerate() {
                        all.push((h.ts_ms, stream.clone(), i));
                    }
                }
                all.sort_unstable_by_key(|a| a.0);
                for (_, stream, i) in all.into_iter().take(drop) {
                    if let Some(heads) = self.witness_history.get_mut(&stream) {
                        if i < heads.len() { heads.remove(i); }
                    }
                }
                self.witness_history.retain(|_, heads| !heads.is_empty());
            }
        }
    }

    /// Revoke legacy shares with their principal or project, including on rollback to a relay-capable reader.
    pub(crate) fn end_room_grants(&mut self, ends: impl Fn(&RoomGrant) -> bool) {
        let now = now_ms();
        let mut ids = BTreeSet::new();
        for grant in self.room_grants.iter_mut().filter(|g| g.revoked_ms.is_none() && ends(g)) {
            grant.revoked_ms = Some(now);
            ids.insert(grant.grant_id.as_str());
        }
        if ids.is_empty() { return; }
        for post in self.room_deliveries.matching_mut(|d| d.state == "PENDING" && ids.contains(d.grant_id.as_str())) {
            post.settled_ms = Some(now);
            post.reason = Some("unshared".into());
            if post.pulled_ms.is_some() {
                // It may already have reached the room. No further acknowledgement is possible.
                post.state = "UNKNOWN".into();
                post.final_ack_deadline_ms = Some(now);
            } else {
                post.state = "DROPPED".into();
            }
        }
    }

    /// Forget the room operations past the store's bounds: older than `keep_ms` (0: none by age), and past the newest `max`
    /// (0: no count bound), oldest first by creation. The bounds mirror what the database keeps for room ops
    /// (`store.room_ops_keep_days`, `store.room_ops_max`): a room op the process holds answers no longer than the rows do.
    pub fn prune_room_ops(&mut self, keep_ms: u64, max: u64) {
        if keep_ms > 0 {
            let floor = now_ms().saturating_sub(keep_ms);
            self.room_ops.retain(|op| op.created_ms >= floor);
        }
        if max > 0 && (self.room_ops.len() as u64) > max {
            let drop = self.room_ops.len() - max as usize;
            let mut oldest: Vec<(u64, usize)> = self.room_ops.iter().enumerate().map(|(i, op)| (op.created_ms, i)).collect();
            oldest.sort_unstable_by_key(|a| a.0);
            let mut to_remove: Vec<usize> = oldest.into_iter().take(drop).map(|(_, i)| i).collect();
            to_remove.sort_unstable();
            for i in to_remove.into_iter().rev() {
                if i < self.room_ops.len() { self.room_ops.remove(i); }
            }
        }
    }

    /// Forget the room deliveries past the store's bounds: older than `keep_ms` (0: none by age), and past the newest `max`
    /// (0: no count bound), oldest first by creation, then by op_id. The bounds mirror what the database keeps for room posts
    /// (`store.room_deliveries_keep_days`, `store.room_deliveries_max`): a room delivery the process holds answers no longer than the rows do.
    pub fn prune_room_deliveries(&mut self, keep_ms: u64, max: u64) {
        if keep_ms > 0 {
            let floor = now_ms().saturating_sub(keep_ms);
            self.room_deliveries.forget(|_, d| d.created_ms < floor);
        }
        if max > 0 && (self.room_deliveries.len() as u64) > max {
            let drop = self.room_deliveries.len() - max as usize;
            let mut oldest: Vec<(u64, String)> = self.room_deliveries.iter().map(|(k, d)| (d.created_ms, k.clone())).collect();
            oldest.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            for (_, k) in oldest.iter().take(drop) {
                let _ = self.room_deliveries.remove(k.as_str());
            }
        }
    }

    /// The principal `name`, when it can be given something. A deleted one is nobody, though the database keeps its row for
    /// the receipts that name it; a revoked one gets no new right or credential, which would outlive its revocation.
    pub(crate) fn enrolled(&self, name: &str) -> Result<&Principal, FabError> {
        let p = self.principals.get(name).ok_or_else(|| FabError::not_found(format!("principal '{name}' not found")))?;
        if !p.active { return Err(FabError::forbidden(format!("principal '{name}' is revoked: nothing is given to it (delete it and add it again to enrol it anew)"))); }
        Ok(p)
    }

    /// Refuses to take `name` out of the domain admins when no other active one is left: fabd acts as one and does not start
    /// without it.
    pub(crate) fn another_admin_than(&self, name: &str) -> Result<(), FabError> {
        let is_admin = |p: &Principal| p.active && p.domain_admin;
        if self.principals.get(name).is_some_and(is_admin) && !self.principals.values().any(|p| p.name != name && is_admin(p)) {
            return Err(FabError::bad_request(format!("INVALID: the last active domain admin stays ({name}); add another first")));
        }
        Ok(())
    }

    fn principal_for_bind(&mut self, actor: &str, taken: bool, err_msg: &str) -> Result<&mut Principal, FabError> {
        if taken { return Err(FabError::bad_request(err_msg)); }
        self.enrolled(actor)?;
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

/// Which of these jobs (project, job) nothing names now, or why that cannot be known (retention.rs).
pub type Free<'a> = &'a mut dyn for<'j> FnMut(&'j [(String, String)]) -> Result<Vec<&'j (String, String)>, FabError>;

pub trait FabStore: Send {
    fn writer_epoch(&self) -> u64;
    fn writer_instance(&self) -> &str;
    fn snapshot(&self) -> &StoreSnapshot;
    fn snapshot_mut(&mut self) -> &mut StoreSnapshot;
    fn commit(&mut self) -> Result<(), FabError>;

    fn job_beyond_snapshot(&self, _job_id: &str) -> Result<Option<StoreSnapshot>, FabError> {
        Ok(None)
    }

    /// The database whose `finished_jobs` rows this store keeps, and the state root its jobs are read under: what
    /// `job.list` with `since` opens a connection of its own on (finished_read.rs). None: the store keeps no rows.
    fn finished_db(&self) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        None
    }

    /// Read `job_id` directly from durable backing storage (not in-memory cache alone) to verify persistence
    /// before retiring fast output storage. In-memory test stores return their snapshot copy.
    fn read_back_job(&self, job_id: &str) -> Result<Option<JobRecord>, FabError> {
        Ok(self.snapshot().jobs.get(job_id).cloned())
    }

    /// Mutate and durably commit a finished job's `extra` metadata even if the job lies beyond the in-memory
    /// snapshot load window (`store.finished_jobs_load_bytes`).
    fn persist_job_extra(
        &mut self,
        job_id: &str,
        update: &mut dyn FnMut(&mut JobRecord) -> Result<(), FabError>,
    ) -> Result<Option<JobRecord>, FabError> {
        let Some(job) = self.snapshot_mut().jobs.get_mut(job_id) else {
            return Ok(None);
        };
        update(job)?;
        self.commit()?;
        Ok(self.snapshot().jobs.get(job_id).cloned())
    }

    /// The jobs of `project` whose id starts with `start`, at most two: one, or more than one, is all a reader asks.
    fn jobs_starting(&self, project: &str, start: &str) -> Result<Vec<String>, FabError> {
        Ok(self.snapshot().jobs.values().filter(|j| j.project == project && j.job_id.starts_with(start)).take(2).map(|j| j.job_id.clone()).collect())
    }

    /// A receipt the snapshot does not hold, read from the store's own rows: a keyed write answered before this process
    /// opened the store. A store that keeps none has none beyond its snapshot.
    fn receipt_beyond_snapshot(&self, _principal: &str, _op: &str, _idempotency_key: &str) -> Result<Option<Receipt>, FabError> {
        Ok(None)
    }

    /// The receipt bounds the store's rows keep (`keep_ms`, `max`): the process forgets what the rows forget. A store
    /// that keeps no rows of its own keeps every receipt for the process.
    fn receipt_window(&self) -> (u64, u64) { (0, 0) }

    /// Rewrite old specs whose bytes are still `was` and whose job is finished, each one's texts kept first, in one
    /// transaction; how many were (spec_text.rs). This and the two below refuse where a store does not say how: a none would
    /// end the round as done, its first pass with it, with every row still there.
    fn rewrite_specs(&mut self, _rows: &[crate::spec_text::Rewrite]) -> Result<u64, FabError> { Err(FabError::internal("this store rewrites no specs")) }

    /// Remove the result rows of `jobs` (project, job) that finished before the second `before`, in one transaction; how
    /// many went (retention.rs). `free` is asked inside it, with the writers shut out, which of them nothing names now.
    fn retire_results(&mut self, _jobs: &[(String, String)], _before: i64, _free: Free<'_>) -> Result<u64, FabError> { Err(FabError::internal("this store removes no result rows")) }

    /// Remove audit outbox rows up to seq `through` of operations made before the second `before`, from the oldest, at most
    /// `limit` in one transaction; how many went. The newest row always stays: the next one links to its hash.
    fn retire_outbox(&mut self, _before: i64, _through: i64, _limit: usize) -> Result<u64, FabError> { Err(FabError::internal("this store removes no outbox rows")) }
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
        self.snapshot().grants.iter().any(|g| g.active() && g.principal == principal)
    }

    fn principal_has_grant(&self, principal: &str, capability: &str, project: Option<&str>, repo: Option<&str>) -> bool {
        self.snapshot().grants.iter().any(|g| {
            g.active() && g.principal == principal && g.capability == capability
                && g.project.as_deref().is_none_or(|gp| project == Some(gp))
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
            Some(r) => ReceiptMatch::Conflict { expected_hash: r.payload_hash.clone(), actual_hash: payload_hash.to_owned(),
                of: r.response.get("job").and_then(Value::as_str).map(str::to_owned) },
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
        let (keep_ms, max) = self.receipt_window();
        self.snapshot_mut().prune_receipts(keep_ms, max);
        kept
    }
}
