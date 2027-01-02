//! `node_under_holds` (NODE_UNDER_HOLDS_SQL) holds the plain holds under each node's node_holds one, in order
//! (StoreSnapshot::under_holds). An older fabd never names it, so a revert reads the strictest alone.
//!
//! `node_more_bookings` (NODE_MORE_BOOKINGS_SQL) holds the bookings of a node past the first in force and the first displaced,
//! which stay in node_holds and node_displaced (one row a node each), in the same row shape. An older fabd never names the
//! table: after a revert it reads and ends a node's first booking only, and the others hold nothing until a fabd that reads
//! the table opens it again; one whose place was given away meanwhile then waits displaced. Dropping the table ends them.
//!
//! `node_probe_refusals` holds only the workers refused by the last definite reachability result. Dispatch starts
//! before the probe loop. Restore this refusal, not a reading or an administrative down_at. Dropping the table
//! restores the old startup behavior; as with wall samples, open recreates it empty.

use crate::store::{
    classify_failure, AttemptRecord, AuditEntry, BookingEndRecord, Bookings, BookingState, FabStore, Grant, JobRecord, JobState, NodeBooking, NodeHold, NodeRecord, NodeStatus, Principal,
    PrincipalKey, PrincipalToken, Project, Receipt, Repo, RoomDelivery, RoomGrant, StateLease, StoreSnapshot, WallSample, ATTEMPT_SEQ_KEY, REVOKED_KEY,
};
use crate::rows::{Before, Rows};
use crate::server::{ONBOARDED_KEY, FORGOT_KEY, FORMER_KEY};
use crate::run_history::RunHistory;
use crate::{now_ms, ErrorCode, FabConfig, FabError, DEFAULT_LOCK_FILE_NAME};
use fleetd_infra::crypto::{hex_decode_lower, hex_encode, random_bytes, sha256_hex};
use fleetd_infra::fs::LockGuard;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::Hasher;
use std::io::ErrorKind;
use std::ops::Bound;
use std::path::Path;

pub const FABD_DB_FILE_NAME: &str = "fabd.sqlite3";
/// The database under a state root.
pub fn database_in(state_root: &Path) -> std::path::PathBuf { state_root.join(FABD_DB_FILE_NAME) }
pub fn check_domain(state_root: &Path) -> Result<Value, String> {
    let path = database_in(state_root);
    let meta = path.symlink_metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let (domain, schema, floor): (String, i64, i64) = conn
        .query_row("SELECT domain_id, schema_version, state_model_floor FROM authority WHERE singleton=1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| format!("{} holds no fabd authority row ({e})", path.display()))?;
    if schema != PRIOR_SCHEMA_VERSION || !(1..=PRIOR_STATE_MODEL_FLOOR).contains(&floor) {
        return Err(format!("{} is fabd schema {schema} (state model floor {floor}); this fabd reads schema {PRIOR_SCHEMA_VERSION} up to floor {PRIOR_STATE_MODEL_FLOOR}", path.display()));
    }
    Ok(json!({"domain_id": domain, "schema_version": schema, "state_model_floor": floor}))
}

pub const PRIOR_SCHEMA_VERSION: i64 = 16;
pub const PRIOR_STATE_MODEL_FLOOR: i64 = 1;
pub const PRIOR_KEY_NAMESPACE: &str = "fab.job.submit/1";
pub const PRIOR_HASH_VERSION: &str = "fabd-canon/1";
pub const PRIOR_NO_WALL_MS: i64 = 1 << 62;
pub const CURRENT_DEFAULT_MEMORY_BYTES: i64 = 1 << 30;
pub const UNPLACED_NODE: &str = "current-unplaced";
pub const CURRENT_SPEC_KEY: &str = "current";

pub fn prior_effect_key_for(domain_id: &str, job_id: &str) -> String {
    let dom_tail: String = domain_id.strip_prefix("dom_").unwrap_or(domain_id).chars().take(8).collect();
    let job_tail = job_id.strip_prefix("job_").unwrap_or(job_id);
    format!("fabd-{dom_tail}-{job_tail}")
}
/// The live store's schema 16, its tables in the order they were first made.
const SCHEMA_SQL: &str = include_str!("schema16.sql");

/// The `record_extras` kind of a node's tool readings (probe::kept_tools): a restarted fabd does not ask them all again.
const NODE_TOOLS: &str = "node_tools";
/// The same of a node's drive wear (engine::drive_wear): its samples of a week and what was already told.
const NODE_DRIVES: &str = "node_drives";
/// An additive table (see the module doc): one document per record, by kind and id, in the order they were first written.
const RECORD_EXTRAS_SQL: &str = "CREATE TABLE IF NOT EXISTS record_extras (
    kind TEXT NOT NULL, id TEXT NOT NULL, doc TEXT NOT NULL,
    PRIMARY KEY (kind, id)
) STRICT";
const NODE_PROBE_REFUSALS_SQL: &str = "CREATE TABLE IF NOT EXISTS node_probe_refusals (
    executor_id TEXT NOT NULL, node_id TEXT NOT NULL,
    PRIMARY KEY (executor_id, node_id),
    FOREIGN KEY (executor_id, node_id) REFERENCES nodes (executor_id, node_id) ON DELETE CASCADE
) STRICT";
/// An additive table (see the module doc): each node's RED hold, a node_holds row with no book.
const NODE_RED_HOLDS_SQL: &str = "CREATE TABLE IF NOT EXISTS node_red_holds (
    executor_id TEXT NOT NULL, node_id TEXT NOT NULL, until INTEGER NOT NULL, reason TEXT NOT NULL,
    PRIMARY KEY (executor_id, node_id)
) STRICT";
/// An additive table (see the module doc): the plain holds under a node's node_holds one, strictest first by `place`.
const NODE_UNDER_HOLDS_SQL: &str = "CREATE TABLE IF NOT EXISTS node_under_holds (
    executor_id TEXT NOT NULL, node_id TEXT NOT NULL, place INTEGER NOT NULL, until INTEGER NOT NULL, reason TEXT NOT NULL,
    PRIMARY KEY (executor_id, node_id, place)
) STRICT";
/// An additive table (see the module doc): a node's further bookings, each a node_holds row with its book.
const NODE_MORE_BOOKINGS_SQL: &str = "CREATE TABLE IF NOT EXISTS node_more_bookings (
    executor_id TEXT NOT NULL, node_id TEXT NOT NULL, seq INTEGER NOT NULL, displaced INTEGER NOT NULL,
    until INTEGER NOT NULL, reason TEXT NOT NULL, book TEXT NOT NULL,
    PRIMARY KEY (executor_id, node_id, seq)
) STRICT";
pub const CURRENT_WALL_SAMPLES_TABLE: &str = "current_wall_samples";
const CURRENT_WALL_SAMPLES_SQL: &str = "CREATE TABLE IF NOT EXISTS current_wall_samples (
    seq INTEGER PRIMARY KEY,
    host TEXT NOT NULL,
    project TEXT NOT NULL,
    repo TEXT NOT NULL,
    kind TEXT,
    actual_ms INTEGER NOT NULL CHECK (actual_ms > 0),
    expected_ms INTEGER CHECK (expected_ms IS NULL OR expected_ms > 0),
    finished_ms INTEGER NOT NULL CHECK (finished_ms >= 0),
    family TEXT,
    cores INTEGER CHECK (cores IS NULL OR cores > 0),
    used_cores REAL CHECK (used_cores IS NULL OR used_cores >= 0),
    memory_bytes INTEGER CHECK (memory_bytes IS NULL OR memory_bytes > 0)
) STRICT";
const CURRENT_WALL_SAMPLES_ADDED: &[(&str, &str)] = &[("family", "TEXT"), ("cores", "INTEGER CHECK (cores IS NULL OR cores > 0)"),
    ("used_cores", "REAL CHECK (used_cores IS NULL OR used_cores >= 0)"),
    ("memory_bytes", "INTEGER CHECK (memory_bytes IS NULL OR memory_bytes > 0)")];

pub const CURRENT_RECEIPTS_TABLE: &str = "current_receipts";
const CURRENT_RECEIPTS_SQL: &str = "CREATE TABLE IF NOT EXISTS current_receipts (
    seq INTEGER PRIMARY KEY,
    principal TEXT NOT NULL,
    op TEXT NOT NULL,
    key TEXT NOT NULL,
    payload_hash TEXT NOT NULL,
    created_ms INTEGER NOT NULL CHECK (created_ms >= 0),
    response TEXT NOT NULL,
    UNIQUE (principal, op, key)
) STRICT";
/// `store.receipts_keep_days`: how long a receipt answers after its write (0: no age bound). Past every client's own
/// retry, and a week of a release follower's builds.
pub const RECEIPTS_KEEP_DAYS: &str = "store.receipts_keep_days";
pub const DEFAULT_RECEIPTS_KEEP_DAYS: u64 = 7;
/// `store.receipts_max`: the most receipts kept, the oldest going first (0: no count bound).
pub const RECEIPTS_MAX: &str = "store.receipts_max";
pub const DEFAULT_RECEIPTS_MAX: u64 = 50_000;

/// The two bounds on current_receipts, as the config sets them.
#[derive(Clone, Copy)]
pub(crate) struct ReceiptBounds { pub keep_ms: u64, pub max: u64 }

impl ReceiptBounds {
    pub fn of(config: &FabConfig) -> Self {
        let read = |key: &str, default: u64| config.extra.get(key).and_then(Value::as_u64).unwrap_or(default);
        Self { keep_ms: read(RECEIPTS_KEEP_DAYS, DEFAULT_RECEIPTS_KEEP_DAYS).saturating_mul(86_400_000), max: read(RECEIPTS_MAX, DEFAULT_RECEIPTS_MAX) }
    }

    /// Drop the oldest of `held` receipts past either bound; the count left. Both walks go up from the oldest `seq` and
    /// stop at the first receipt that stays, so a write pays for what goes, never for the table.
    fn prune(self, conn: &Connection, held: u64) -> rusqlite::Result<u64> {
        let int = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        let mut held = held;
        if self.keep_ms > 0 {
            held = held.saturating_sub(conn.execute("DELETE FROM current_receipts WHERE seq < COALESCE(
                (SELECT seq FROM current_receipts WHERE created_ms >= ? ORDER BY seq LIMIT 1), 9223372036854775807)",
                params![int(now_ms().saturating_sub(self.keep_ms))])? as u64);
        }
        if self.max > 0 && held > self.max {
            held = held.saturating_sub(conn.execute("DELETE FROM current_receipts WHERE seq IN (SELECT seq FROM current_receipts ORDER BY seq LIMIT ?)",
                params![int(held - self.max)])? as u64);
        }
        Ok(held)
    }
}

/// Settings keys for the three growing snapshot parts: witness_history, room_ops, room_deliveries.
pub const WITNESS_HISTORY_KEEP_DAYS: &str = "store.witness_history_keep_days";
pub const DEFAULT_WITNESS_HISTORY_KEEP_DAYS: u64 = 7;
pub const WITNESS_HISTORY_MAX: &str = "store.witness_history_max";
pub const DEFAULT_WITNESS_HISTORY_MAX: u64 = 1_000;

pub const ROOM_OPS_KEEP_DAYS: &str = "store.room_ops_keep_days";
pub const DEFAULT_ROOM_OPS_KEEP_DAYS: u64 = 7;
pub const ROOM_OPS_MAX: &str = "store.room_ops_max";
pub const DEFAULT_ROOM_OPS_MAX: u64 = 10_000;

pub const ROOM_DELIVERIES_KEEP_DAYS: &str = "store.room_deliveries_keep_days";
pub const DEFAULT_ROOM_DELIVERIES_KEEP_DAYS: u64 = 7;
pub const ROOM_DELIVERIES_MAX: &str = "store.room_deliveries_max";
pub const DEFAULT_ROOM_DELIVERIES_MAX: u64 = 10_000;

/// The bounds on the three growing parts: witness_history, room_ops, room_deliveries.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SnapshotBounds {
    pub witness_history_keep_ms: u64,
    pub witness_history_max: u64,
    pub room_ops_keep_ms: u64,
    pub room_ops_max: u64,
    pub room_deliveries_keep_ms: u64,
    pub room_deliveries_max: u64,
}

impl SnapshotBounds {
    pub fn of(config: &FabConfig) -> Self {
        let read = |key: &str, default: u64| config.extra.get(key).and_then(Value::as_u64).unwrap_or(default);
        Self {
            witness_history_keep_ms: read(WITNESS_HISTORY_KEEP_DAYS, DEFAULT_WITNESS_HISTORY_KEEP_DAYS).saturating_mul(86_400_000),
            witness_history_max: read(WITNESS_HISTORY_MAX, DEFAULT_WITNESS_HISTORY_MAX),
            room_ops_keep_ms: read(ROOM_OPS_KEEP_DAYS, DEFAULT_ROOM_OPS_KEEP_DAYS).saturating_mul(86_400_000),
            room_ops_max: read(ROOM_OPS_MAX, DEFAULT_ROOM_OPS_MAX),
            room_deliveries_keep_ms: read(ROOM_DELIVERIES_KEEP_DAYS, DEFAULT_ROOM_DELIVERIES_KEEP_DAYS).saturating_mul(86_400_000),
            room_deliveries_max: read(ROOM_DELIVERIES_MAX, DEFAULT_ROOM_DELIVERIES_MAX),
        }
    }
}

fn add_wall_columns(conn: &Connection) -> rusqlite::Result<()> {
    let have: Vec<String> = conn.prepare("SELECT name FROM pragma_table_info('current_wall_samples')")?
        .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for (name, decl) in CURRENT_WALL_SAMPLES_ADDED {
        if !have.iter().any(|h| h == name) {
            conn.execute_batch(&format!("ALTER TABLE current_wall_samples ADD COLUMN {name} {decl}"))?;
        }
    }
    Ok(())
}

fn sql_err(context: &str) -> impl Fn(rusqlite::Error) -> FabError + '_ {
    move |e| FabError::internal(format!("{context}: {e}"))
}

fn refused(msg: String) -> FabError {
    FabError::new(ErrorCode::Unavailable, format!("REFUSED: {msg}"))
}

fn secs(ms: u64) -> i64 {
    i64::try_from(ms / 1000).unwrap_or(i64::MAX)
}

fn ms(secs: Option<i64>) -> u64 {
    secs.map_or(0, |s| u64::try_from(s).unwrap_or(0).saturating_mul(1000))
}

fn new_id(prefix: &str) -> Result<String, FabError> {
    Ok(format!("{prefix}_{}", hex_encode(&random_bytes::<12>()?)))
}

pub fn canon_encode(value: &Value) -> Vec<u8> {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> = map.iter().map(|(k, v)| (k, sorted(v))).collect();
                Value::Object(ordered.into_iter().map(|(k, v)| (k.clone(), v)).collect::<Map<String, Value>>())
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_vec(&sorted(value)).unwrap_or_default()
}

fn sha256_raw(bytes: &[u8]) -> Vec<u8> {
    hex_decode_lower(&sha256_hex(bytes)).unwrap_or_default()
}

/// One node's hold, bookings and displaced bookings, as `Tx::holds` writes them.
#[derive(Clone, Copy)]
struct NodeRows<'a> { hold: Option<&'a NodeHold>, bookings: &'a [NodeBooking], displaced: &'a [NodeBooking] }

impl<'a> NodeRows<'a> {
    /// The booking node_displaced keeps: one a hold took the node from, else one a higher booking displaced.
    fn under(self) -> Option<&'a NodeBooking> { if self.hold.is_some() { self.bookings.first().or(self.displaced.first()) } else { self.displaced.first() } }
    /// The bookings neither node_holds nor node_displaced has room for, each with whether it is displaced.
    fn more(self) -> Vec<(bool, &'a NodeBooking)> {
        let shown = [self.bookings.first(), self.under()];
        self.bookings.iter().map(|b| (false, b)).chain(self.displaced.iter().map(|b| (true, b)))
            .filter(|(_, b)| !shown.iter().flatten().any(|s| std::ptr::eq(*s, *b))).collect()
    }
}

use crate::engine::booking_notice::attempt_key;

type PendingEnds = BTreeMap<usize, (i64, Option<Value>)>;

/// The snapshot parts the database rows back, as last written: each commit writes only what differs from these. The jobs and the
/// attempts, thousands of them, say themselves which records a commit has to look at (crate::rows).
#[derive(Clone, Default)]
struct Written {
    principals: BTreeMap<String, Principal>,
    projects: BTreeMap<String, Project>,
    repos: BTreeMap<String, Repo>,
    grants: BTreeMap<String, Grant>,
    nodes: BTreeMap<String, NodeRecord>,
    state_leases: BTreeMap<String, StateLease>,
    holds: BTreeMap<String, NodeHold>,
    red_holds: BTreeMap<String, NodeHold>,
    under_holds: BTreeMap<String, Vec<NodeHold>>,
    bookings: Bookings,
    displaced: Bookings,
    /// How many of the snapshot's booking ends are rows already (node_book_ends); the rest are written next commit.
    ends: usize,
    room_grants: Vec<RoomGrant>,
    /// How many of the snapshot's room operations are written; there are only ever more.
    room_ops: usize,
    pending_ends: PendingEnds,
    removed_projects: BTreeMap<String, Value>,
    drive_wear: BTreeMap<String, Value>,
}

impl Written {
    fn of(snap: &StoreSnapshot, pending_ends: PendingEnds) -> Self {
        Self {
            principals: snap.principals.clone(), projects: snap.projects.clone(), repos: snap.repos.clone(),
            grants: snap.grants.iter().map(|g| (g.id.clone(), g.clone())).collect(),
            nodes: snap.nodes.clone(), state_leases: snap.state_leases.clone(), holds: snap.node_holds.clone(), red_holds: snap.red_holds.clone(), under_holds: snap.under_holds.clone(),
            bookings: snap.bookings.clone(), displaced: snap.displaced_bookings.clone(), ends: snap.booking_ends.len(), pending_ends,
            room_grants: snap.room_grants.clone(), room_ops: snap.room_ops.len(), removed_projects: snap.removed_projects.clone(), drive_wear: snap.drive_wear.clone(),
        }
    }
}

/// Ephemeral live-probe keys on `JobRecord.extra` recomputed on every placement/watchdog pass;
/// changes to these keys alone never rewrite `jobs` or multi-KB `job_specs.spec` blobs.
const EPHEMERAL_JOB_EXTRA_KEYS: &[&str] = &[
    "placement_disk",
    crate::engine::PLACEMENT_MEMORY_KEY,
    "disk_reading",
    "disk_hw",
];

/// Probe-only keys on `AttemptRecord.extra` updated by write_rate::observe on every sweep; changes to these alone
/// never rewrite the `attempts` row or its `executor_report` blob.
const EPHEMERAL_ATTEMPT_EXTRA_KEYS: &[&str] = &[
    crate::write_rate::SAMPLE, // "write_sample"
    crate::write_rate::ATTEMPT_IO_KEY, // "write_io"
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobWritePlan {
    Skip,
    QueueReasonOnly,
    Full,
}

fn extra_eq_ignoring(a: &BTreeMap<String, Value>, b: &BTreeMap<String, Value>, ignored: &[&str]) -> bool {
    let mut ia = a.iter().filter(|(k, _)| !ignored.contains(&k.as_str()));
    let mut ib = b.iter().filter(|(k, _)| !ignored.contains(&k.as_str()));
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x == y => {}
            _ => return false,
        }
    }
}

fn job_non_extra_eq(a: &JobRecord, b: &JobRecord) -> bool {
    let JobRecord {
        job_id, project, repo, submitted_by, command, workdir, env, state, min_cores, max_cores,
        allocated_cores, pin_host, strict, exclude_hosts, land_priority, priority, scratch_bytes,
        assigned_host, current_attempt_id, attempt_count, exit_code, log_path, artifacts,
        created_ms, queued_ms, deadline_ms, timeout_secs, requeue_count, reserved_cpus,
        updated_ms, finished_ms, displaced_by, expected_wall_ms, revision, extra: _,
    } = a;
    job_id == &b.job_id && project == &b.project && repo == &b.repo && submitted_by == &b.submitted_by
        && command == &b.command && workdir == &b.workdir && env == &b.env && state == &b.state
        && min_cores == &b.min_cores && max_cores == &b.max_cores && allocated_cores == &b.allocated_cores
        && pin_host == &b.pin_host && strict == &b.strict && exclude_hosts == &b.exclude_hosts
        && land_priority == &b.land_priority && priority == &b.priority && scratch_bytes == &b.scratch_bytes
        && assigned_host == &b.assigned_host && current_attempt_id == &b.current_attempt_id
        && attempt_count == &b.attempt_count && exit_code == &b.exit_code && log_path == &b.log_path
        && artifacts == &b.artifacts && created_ms == &b.created_ms && queued_ms == &b.queued_ms
        && deadline_ms == &b.deadline_ms && timeout_secs == &b.timeout_secs && requeue_count == &b.requeue_count
        && reserved_cpus == &b.reserved_cpus && updated_ms == &b.updated_ms && finished_ms == &b.finished_ms
        && displaced_by == &b.displaced_by && expected_wall_ms == &b.expected_wall_ms && revision == &b.revision
}

fn job_write_plan(old: &JobRecord, new: &JobRecord) -> JobWritePlan {
    if !job_non_extra_eq(old, new) {
        return JobWritePlan::Full;
    }
    if extra_eq_ignoring(&old.extra, &new.extra, EPHEMERAL_JOB_EXTRA_KEYS) {
        return JobWritePlan::Skip;
    }
    if old.state == JobState::Accepted
        && new.state == JobState::Accepted
        && new.extra.get("last_reason").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && extra_eq_ignoring(
            &old.extra,
            &new.extra,
            &["last_reason", "placement_disk", crate::engine::PLACEMENT_MEMORY_KEY, "disk_reading", "disk_hw"],
        )
    {
        return JobWritePlan::QueueReasonOnly;
    }
    JobWritePlan::Full
}

fn attempt_non_extra_eq(a: &AttemptRecord, b: &AttemptRecord) -> bool {
    let AttemptRecord {
        attempt_id, job_id, attempt_num, host, cores, state, exit_code, reason,
        log_path, started_ms, finished_ms, extra: _,
    } = a;
    attempt_id == &b.attempt_id && job_id == &b.job_id && attempt_num == &b.attempt_num && host == &b.host
        && cores == &b.cores && state == &b.state && exit_code == &b.exit_code && reason == &b.reason
        && log_path == &b.log_path && started_ms == &b.started_ms && finished_ms == &b.finished_ms
}

fn attempt_write_plan(old: &AttemptRecord, new: &AttemptRecord) -> JobWritePlan {
    if !attempt_non_extra_eq(old, new) {
        return JobWritePlan::Full;
    }
    if extra_eq_ignoring(&old.extra, &new.extra, EPHEMERAL_ATTEMPT_EXTRA_KEYS) {
        return JobWritePlan::Skip;
    }
    JobWritePlan::Full
}

fn node_persisted_row(n: &NodeRecord, now: i64) -> (String, String, String, i64, i64, i64) {
    let executor = n.executor.clone().unwrap_or_else(|| "local".to_owned());
    let boot = n.extra.get("boot_id").and_then(Value::as_str).unwrap_or("").to_owned();
    let fence = n.extra.get("fence").and_then(Value::as_i64).filter(|f| *f > 0).unwrap_or(1);
    let down = if n.status == NodeStatus::Down {
        n.extra.get("down_at").and_then(Value::as_i64).filter(|d| *d > 0).unwrap_or(now)
    } else {
        0
    };
    (executor, n.host.clone(), boot, fence, secs(n.last_seen_ms), down)
}

fn tools_asked_since(p: &NodeRecord, n: &NodeRecord) -> bool { p.extra.get(crate::probe::TOOLS_READ) != n.extra.get(crate::probe::TOOLS_READ) }

fn node_write_needed(change: &Change<'_, NodeRecord>, now: i64) -> bool {
    match change {
        Change::Gone(_) => true,
        Change::Put(prev, n) => {
            let cur = node_persisted_row(n, now);
            !prev.is_some_and(|p| {
                if crate::probe::unreachable(p) != crate::probe::unreachable(n) || tools_asked_since(p, n) { return false; }
                let p = node_persisted_row(p, now);
                (&p.0, &p.1, &p.2, p.3, p.5) == (&cur.0, &cur.1, &cur.2, cur.3, cur.5)
            })
        }
    }
}

/// One keyed difference between the written rows and the snapshot.
enum Change<'a, V> {
    Put(Option<&'a V>, &'a V),
    Gone(&'a V),
}

#[cfg(test)]
thread_local! {
    /// The rows this thread's commits have looked at.
    static LOOKED_AT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn look(_rows: usize) {
    #[cfg(test)]
    LOOKED_AT.with(|n| n.set(n.get() + _rows));
}

/// What `changes` reads, of the touched records alone: `before` holds each as the last commit left it.
fn changes_among<'a, V: PartialEq>(before: &'a Before<V>, new: &'a BTreeMap<String, V>) -> Vec<(&'a String, Change<'a, V>)> {
    look(before.len());
    let put = before.iter().filter_map(|(k, was)| {
        let (k, v) = new.get_key_value(k)?;
        (was.as_ref() != Some(v)).then_some((k, Change::Put(was.as_ref(), v)))
    });
    let gone = before.iter().filter_map(|(k, was)| was.as_ref().filter(|_| !new.contains_key(k)).map(|v| (k, Change::Gone(v))));
    put.chain(gone).collect()
}

/// How many records of each set a commit re-reads beside the touched ones, the next ones each time.
const RECHECKED_PER_COMMIT: usize = 8;

/// A digest of every record as last written, which catches a change no writer noted: each commit reads the next few records
/// against theirs, and all of them when the set itself was replaced or its size does not add up.
struct Digests {
    of: BTreeMap<String, u64>,
    set: u64,
    next: String,
}

fn digest<V: Serialize>(record: &V) -> Result<u64, FabError> {
    struct Sink(std::hash::DefaultHasher);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> { self.0.write(bytes); Ok(bytes.len()) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut sink = Sink(std::hash::DefaultHasher::new());
    serde_json::to_writer(&mut sink, record)?;
    Ok(sink.0.finish())
}

impl Digests {
    fn of<V: Clone + Serialize>(rows: &mut Rows<V>) -> Result<Self, FabError> {
        rows.take_before();
        let of = rows.iter().map(|(k, v)| Ok((k.clone(), digest(v)?))).collect::<Result<_, FabError>>()?;
        Ok(Self { of, set: rows.id(), next: String::new() })
    }

    /// The keys whose record changed and no writer noted it.
    fn unnoted<V: Clone + Serialize>(&mut self, rows: &mut Rows<V>) -> Result<Vec<String>, FabError> {
        let differs = |key: &String| Ok::<_, FabError>(rows.get(key).map(digest).transpose()? != self.of.get(key).copied());
        let replaced = rows.id() != self.set;
        let added = rows.touched().keys().filter(|k| rows.contains_key(*k) && !self.of.contains_key(*k)).count();
        let gone = rows.touched().keys().filter(|k| !rows.contains_key(*k) && self.of.contains_key(*k)).count();
        if replaced || self.of.len() + added != rows.len() + gone {
            look(rows.len());
            let all: BTreeSet<&String> = self.of.keys().chain(rows.keys()).collect();
            let mut out = Vec::new();
            for key in all { if (replaced || !rows.touched().contains_key(key)) && differs(key)? { out.push(key.clone()); } }
            if replaced { rows.take_before(); }
            self.set = rows.id();
            return Ok(out);
        }
        let turn: Vec<&String> = self.of.range::<str, _>((Bound::Excluded(self.next.as_str()), Bound::Unbounded)).chain(&self.of)
            .map(|(k, _)| k).take(RECHECKED_PER_COMMIT.min(self.of.len())).collect();
        look(turn.len());
        let mut out = Vec::new();
        for key in &turn { if !rows.touched().contains_key(*key) && differs(key)? { out.push((*key).clone()); } }
        let next = turn.last().map(|k| (*k).clone());
        if let Some(next) = next { self.next = next; }
        Ok(out)
    }

    /// Drop records from memory alone, their digests too: no commit reads that as their removal, so their rows stay.
    fn forget<V: Clone>(&mut self, rows: &mut Rows<V>, gone: impl Fn(&String, &V) -> bool) {
        rows.forget(|k, v| {
            let gone = gone(k, v);
            if gone { self.of.remove(k); }
            gone
        });
    }

    /// Keep the written records' digests.
    fn written<V: Clone + Serialize>(&mut self, before: &Before<V>, rows: &Rows<V>) -> Result<(), FabError> {
        for key in before.keys() {
            match rows.get(key) { Some(v) => self.of.insert(key.clone(), digest(v)?), None => self.of.remove(key) };
        }
        Ok(())
    }
}

fn changes<'a, V: PartialEq>(old: &'a BTreeMap<String, V>, new: &'a BTreeMap<String, V>) -> Vec<(&'a String, Change<'a, V>)> {
    look(new.len());
    let mut out = Vec::new();
    for (k, v) in new {
        match old.get(k) {
            Some(prev) if prev == v => {}
            prev => out.push((k, Change::Put(prev, v))),
        }
    }
    for (k, v) in old {
        if !new.contains_key(k) {
            out.push((k, Change::Gone(v)));
        }
    }
    out
}

pub struct SqliteStore {
    conn: Connection,
    _lock: LockGuard,
    held_epoch: u64,
    held_instance: String,
    snapshot: StoreSnapshot,
    written: Written,
    jobs_written: Digests,
    attempts_written: Digests,
    root: std::path::PathBuf,
    /// current_receipts: its bounds, how many rows it holds, and the receipt the commit under way writes (`commit_receipt`).
    receipt_bounds: ReceiptBounds,
    receipts_held: u64,
    receipt_due: Option<String>,
    finished: FinishedWindow,
    /// The three growing parts: witness_history, room_ops, room_deliveries.
    snapshot_bounds: SnapshotBounds,
}

fn connect(path: &Path, create: bool) -> Result<Connection, FabError> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let conn = Connection::open_with_flags(path, flags)
        .map_err(|e| refused(format!("cannot open the fab database {}: {e}", path.display())))?;
    let unreadable = |e: rusqlite::Error| refused(format!("the fab database {} does not read: {e}", path.display()));
    conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(unreadable)?;
    conn.execute_batch("PRAGMA foreign_keys = ON").map_err(unreadable)?;
    let fk: i64 = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).map_err(unreadable)?;
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0)).map_err(unreadable)?;
    conn.execute_batch("PRAGMA synchronous = FULL").map_err(unreadable)?;
    let sync: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).map_err(unreadable)?;
    if fk != 1 || !mode.eq_ignore_ascii_case("wal") || sync != 2 {
        return Err(refused(format!(
            "durable commit settings not held on {} (foreign_keys={fk} journal={mode} synchronous={sync})",
            path.display()
        )));
    }
    Ok(conn)
}

fn take_lock(state_root: &Path) -> Result<LockGuard, FabError> {
    let lock_path = state_root.join(DEFAULT_LOCK_FILE_NAME);
    LockGuard::try_exclusive(&lock_path).map_err(|err| {
        if err.kind() == ErrorKind::WouldBlock {
            FabError::new(ErrorCode::Locked, format!("exclusive lock '{}' is already held by another writer", lock_path.display()))
        } else {
            FabError::from(err)
        }
    })
}

impl SqliteStore {
    pub fn initialize(state_root: &Path, domain_name: &str) -> Result<String, FabError> {
        std::fs::create_dir_all(state_root)?;
        let path = state_root.join(FABD_DB_FILE_NAME);
        let taken = || refused(format!("{} already holds a domain", path.display()));
        if path.symlink_metadata().is_ok_and(|m| !m.file_type().is_file()) { return Err(taken()); }
        let _lock = take_lock(state_root)?;
        let conn = connect(&path, true)?;
        let ctx = sql_err("seed the fabd domain");
        if conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master)", [], |r| r.get(0)).map_err(&ctx)? { return Err(taken()); }
        let domain = new_id("dom")?;
        conn.execute_batch("BEGIN IMMEDIATE").map_err(&ctx)?;
        conn.execute_batch(SCHEMA_SQL).map_err(sql_err("create the fabd schema"))?;
        conn.execute("INSERT INTO authority VALUES (1,?,0,'init','current',?,?,1)", params![domain, PRIOR_SCHEMA_VERSION, PRIOR_STATE_MODEL_FLOOR]).map_err(&ctx)?;
        conn.execute("INSERT INTO commit_counter VALUES (1,0)", []).map_err(&ctx)?;
        conn.execute("INSERT INTO teams VALUES (?,?)", params![new_id("team")?, domain_name]).map_err(&ctx)?;
        conn.execute("INSERT INTO principals VALUES ('root','domain-admin')", []).map_err(&ctx)?;
        conn.execute("INSERT INTO principal_fleets VALUES ('root',?,'domain-admin')", params![domain_name]).map_err(&ctx)?;
        conn.execute("INSERT INTO domain_admins VALUES ('root')", []).map_err(&ctx)?;
        conn.execute_batch("COMMIT").map_err(&ctx)?;
        Ok(domain)
    }

    pub fn open(config: &FabConfig) -> Result<Self, FabError> {
        let root = &config.data_dir;
        let db_path = root.join(FABD_DB_FILE_NAME);
        match db_path.symlink_metadata() {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => return Err(refused(format!("{} is not a regular file", db_path.display()))),
            Err(e) => {
                return Err(refused(format!(
                    "no fab database at {} ({e}): fabd opens an existing store in place and never starts a blank \
                     domain on a state root; restore the database or create one with fabd init",
                    db_path.display()
                )))
            }
        }
        let lock = take_lock(root)?;
        let conn = connect(&db_path, false)?;
        let unreadable = |e: rusqlite::Error| refused(format!("the fab database {} does not read: {e}", db_path.display()));
        let (domain_id, epoch, schema, floor): (String, i64, i64, i64) = conn
            .query_row("SELECT domain_id, writer_epoch, schema_version, state_model_floor FROM authority", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(unreadable)?;
        if schema != PRIOR_SCHEMA_VERSION || floor > PRIOR_STATE_MODEL_FLOOR {
            return Err(refused(format!(
                "{} is fabd schema {schema} (state model floor {floor}); this fabd reads schema {PRIOR_SCHEMA_VERSION} \
                 floor {PRIOR_STATE_MODEL_FLOOR} only, and does not run automatic schema migrations",
                db_path.display()
            )));
        }
        let held_instance = new_id("inst")?;
        let held_epoch = u64::try_from(epoch).unwrap_or(0).saturating_add(1);
        let ctx = sql_err("install the writer epoch");
        conn.execute_batch("BEGIN IMMEDIATE").map_err(&ctx)?;
        conn.execute("UPDATE authority SET writer_epoch=?, writer_instance=?, release_id='current'", params![held_epoch as i64, held_instance])
            .map_err(&ctx)?;
        conn.execute_batch(CURRENT_WALL_SAMPLES_SQL).map_err(&ctx)?;
        add_wall_columns(&conn).map_err(&ctx)?;
        conn.execute_batch(CURRENT_RECEIPTS_SQL).map_err(&ctx)?;
        conn.execute_batch(NODE_PROBE_REFUSALS_SQL).map_err(&ctx)?;
        conn.execute_batch(crate::spec_text::TABLE_SQL).map_err(&ctx)?;
        conn.execute_batch(RECORD_EXTRAS_SQL).map_err(&ctx)?;
        conn.execute_batch(NODE_RED_HOLDS_SQL).map_err(&ctx)?;
        conn.execute_batch(NODE_UNDER_HOLDS_SQL).map_err(&ctx)?;
        conn.execute_batch(NODE_MORE_BOOKINGS_SQL).map_err(&ctx)?;
        move_red_rows(&conn).map_err(&ctx)?;
        let receipt_bounds = ReceiptBounds::of(config);
        let receipts = conn.query_row(&format!("SELECT COUNT(*) FROM {CURRENT_RECEIPTS_TABLE}"), [], |r| r.get::<_, i64>(0)).map_err(&ctx)?;
        let receipts_held = receipt_bounds.prune(&conn, u64::try_from(receipts).unwrap_or(0)).map_err(&ctx)?;
        conn.execute_batch("COMMIT").map_err(&ctx)?;
        let mut snapshot = StoreSnapshot::new(&domain_id, held_epoch, held_instance.clone());
        snapshot.schema_version = PRIOR_SCHEMA_VERSION as u32;
        snapshot.principals.clear();
        let finished_bytes = config.extra.get("store.finished_jobs_load_bytes").and_then(Value::as_u64).unwrap_or(DEFAULT_FINISHED_JOBS_LOAD_BYTES);
        let (pending_ends, finished) = load(&conn, root, &mut snapshot, finished_bytes).map_err(|e| refused(format!("the fab database {} does not read: {e}", db_path.display())))?;
        load_extras(&conn, &mut snapshot).map_err(|e| refused(format!("the record_extras rows of {} do not read: {e}", db_path.display())))?;
        load_walls(&conn, &mut snapshot).map_err(|e| refused(format!("the {CURRENT_WALL_SAMPLES_TABLE} rows of {} do not read: {e}", db_path.display())))?;
        let written = Written::of(&snapshot, pending_ends);
        let (jobs_written, attempts_written) = (Digests::of(&mut snapshot.jobs)?, Digests::of(&mut snapshot.attempts)?);
        let snapshot_bounds = SnapshotBounds::of(config);
        Ok(Self { conn, _lock: lock, held_epoch, held_instance, snapshot, written, jobs_written, attempts_written, root: root.clone(), receipt_bounds, receipts_held, receipt_due: None, finished, snapshot_bounds })
    }

    fn check_fence(conn: &Connection, epoch: u64, instance: &str) -> Result<(), FabError> {
        let (disk_epoch, disk_instance): (i64, String) = conn
            .query_row("SELECT writer_epoch, writer_instance FROM authority", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(sql_err("read the writer fence"))?;
        if disk_epoch as u64 != epoch || disk_instance != instance {
            return Err(FabError::writer_fenced(epoch, disk_epoch as u64));
        }
        Ok(())
    }

    /// One fenced writer transaction on rows the snapshot does not hold, or holds as they read before and after; how many.
    fn retire(&self, what: &str, delete: impl FnOnce(&Connection) -> rusqlite::Result<usize>) -> Result<u64, FabError> {
        self.retire_of(what, || Ok(()), |conn, ()| delete(conn))
    }

    /// As `retire`, of what `choose` picks once the transaction has shut every other writer out.
    fn retire_of<T>(&self, what: &str, choose: impl FnOnce() -> Result<T, FabError>, delete: impl FnOnce(&Connection, T) -> rusqlite::Result<usize>) -> Result<u64, FabError> {
        let conn = &self.conn;
        conn.execute_batch("BEGIN IMMEDIATE").map_err(sql_err(what))?;
        let gone = Self::check_fence(conn, self.held_epoch, &self.held_instance)
            .and_then(|()| choose())
            .and_then(|chosen| delete(conn, chosen).map_err(sql_err(what)))
            .and_then(|gone| conn.execute_batch("COMMIT").map(|()| gone as u64).map_err(sql_err(what)));
        if gone.is_err() { let _ = conn.execute_batch("ROLLBACK"); }
        gone
    }

    /// Note every change to a job or an attempt that went past the notes (Digests), as its rows still read, and say it: a
    /// row nobody writes is lost at the next restart. Production code has no way to make one but a whole new set.
    fn note_unnoted(&mut self) -> Result<(), FabError> {
        let ctx = sql_err("read a row changed without a note");
        for id in self.jobs_written.unnoted(&mut self.snapshot.jobs)? {
            eprintln!("fabd: store: job {id} changed and no writer noted it; it is written now");
            let was = load_job(&self.conn, &self.root, &id).map_err(&ctx)?.and_then(|mut s| s.jobs.remove(&id));
            self.snapshot.jobs.note(id, was);
        }
        for id in self.attempts_written.unnoted(&mut self.snapshot.attempts)? {
            eprintln!("fabd: store: attempt {id} changed and no writer noted it; it is written now");
            let job = match self.snapshot.attempts.get(&id) {
                Some(a) => Some(a.job_id.clone()),
                None => self.conn.query_row("SELECT job_id FROM attempts WHERE attempt_id=?1", params![id], |r| r.get(0)).optional().map_err(&ctx)?,
            };
            let was = job.map(|job| load_job(&self.conn, &self.root, &job).map_err(&ctx)).transpose()?.flatten().and_then(|mut s| s.attempts.remove(&id));
            self.snapshot.attempts.note(id, was);
        }
        Ok(())
    }

    /// Put back every snapshot part a failed write changed, so memory never runs ahead of the database.
    fn restore(&mut self, jobs: Before<JobRecord>, attempts: Before<AttemptRecord>, posts: Before<RoomDelivery>) {
        self.snapshot.room_deliveries.put_back(posts);
        self.snapshot.jobs.put_back(jobs);
        self.snapshot.attempts.put_back(attempts);
        let w = &self.written;
        let s = &mut self.snapshot;
        s.principals = w.principals.clone();
        s.projects = w.projects.clone();
        s.removed_projects = w.removed_projects.clone();
        s.drive_wear = w.drive_wear.clone();
        s.repos = w.repos.clone();
        s.grants = w.grants.values().cloned().collect();
        s.nodes = w.nodes.clone();
        s.state_leases = w.state_leases.clone();
        s.node_holds = w.holds.clone();
        s.red_holds = w.red_holds.clone();
        s.under_holds = w.under_holds.clone();
        s.bookings = w.bookings.clone();
        s.displaced_bookings = w.displaced.clone();
        s.booking_ends.truncate(w.ends);
        s.room_grants = w.room_grants.clone();
        s.room_ops.truncate(w.room_ops);
        for (&i, (_, attempt)) in &w.pending_ends {
            s.booking_ends[i].notice = "pending".to_owned();
            if let Some(last) = attempt { s.extra.insert(attempt_key(i), last.clone()); }
            else { s.extra.remove(&attempt_key(i)); }
        }
        s.wall_samples.put_back();
    }
}


fn load(conn: &Connection, root: &Path, snap: &mut StoreSnapshot, finished_bytes: u64) -> rusqlite::Result<(PendingEnds, FinishedWindow)> {
    // A deleted principal's row stays, for the receipts that name it, with no name, key, token or grant left
    // (Tx::principal): it is nobody, and its id is free to be added again.
    let mut st = conn.prepare(
        "SELECT p.principal_id, p.display_name, f.fleet, f.name, EXISTS(SELECT 1 FROM domain_admins d WHERE d.principal_id=p.principal_id) AS admin
         FROM principals p LEFT JOIN principal_fleets f ON f.principal_id=p.principal_id
         WHERE f.name IS NOT NULL OR admin OR EXISTS(SELECT 1 FROM ssh_keys k WHERE k.principal_id=p.principal_id)
            OR EXISTS(SELECT 1 FROM credentials c WHERE c.principal_id=p.principal_id) OR EXISTS(SELECT 1 FROM grants g WHERE g.principal_id=p.principal_id)",
    )?;
    let rows = st.query_map([], |r| {
        let (id, display): (String, String) = (r.get(0)?, r.get(1)?);
        let (fleet, name): (Option<String>, Option<String>) = (r.get(2)?, r.get(3)?);
        let mut extra = BTreeMap::from([("display_name".to_owned(), json!(display))]);
        if let (Some(fleet), Some(name)) = (fleet, name) {
            extra.insert("fleet".to_owned(), json!(fleet));
            extra.insert("fleet_name".to_owned(), json!(name));
        }
        Ok(Principal { name: id, domain_admin: r.get(4)?, active: true, keys: Vec::new(), tokens: Vec::new(), created_ms: 0, extra })
    })?;
    for p in rows {
        let p = p?;
        snap.principals.insert(p.name.clone(), p);
    }
    let mut st = conn.prepare("SELECT key_id, principal_id, public_key, added_at, revoked_at FROM ssh_keys ORDER BY rowid")?;
    for row in st.query_map([], |r| {
        Ok((r.get::<_, String>(1)?, PrincipalKey {
            key_id: r.get(0)?, public_key_hex: r.get(2)?, added_ms: ms(r.get(3)?),
            revoked: r.get::<_, Option<i64>>(4)?.is_some(), extra: BTreeMap::new(),
        }))
    })? {
        let (owner, key) = row?;
        if let Some(p) = snap.principals.get_mut(&owner) {
            p.keys.push(key);
        }
    }
    let mut st = conn.prepare("SELECT credential_id, principal_id, token_sha256, revoked_at FROM credentials ORDER BY rowid")?;
    for row in st.query_map([], |r| {
        Ok((r.get::<_, String>(1)?, PrincipalToken {
            token_id: r.get(0)?, token_sha256: r.get(2)?, added_ms: 0,
            revoked: r.get::<_, Option<i64>>(3)?.is_some(), extra: BTreeMap::new(),
        }))
    })? {
        let (owner, token) = row?;
        if let Some(p) = snap.principals.get_mut(&owner) {
            p.tokens.push(token);
        }
    }
    let mut st = conn.prepare("SELECT project_id, team_id, display_name FROM projects WHERE display_name <> 'deleted.' || project_id")?;
    for row in st.query_map([], |r| {
        let (id, team, display): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
        Ok(Project { name: id, description: String::new(), created_ms: 0,
            extra: BTreeMap::from([("display_name".to_owned(), json!(display)), ("team_id".to_owned(), json!(team))]) })
    })? {
        let p = row?;
        snap.projects.insert(p.name.clone(), p);
    }
    // A row under "deleted.<id>" was removed on purpose. One keyed by its name is known by it even with no record of who and
    // when (REMOVED_PROJECT, which load_extras lays over this).
    let mut st = conn.prepare("SELECT project_id FROM projects WHERE display_name = 'deleted.' || project_id")?;
    for id in st.query_map([], |r| r.get::<_, String>(0))? { snap.removed_projects.insert(id?, json!({})); }
    let mut st = conn.prepare("SELECT c.project_id, c.doc, c.revision, c.doc_hash FROM project_configs c WHERE c.revision = (SELECT MAX(revision) FROM project_configs m WHERE m.project_id = c.project_id)")?;
    for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))? {
        let (project, doc, revision, hash) = row?;
        if let (Some(p), Ok(doc)) = (snap.projects.get_mut(&project), serde_json::from_slice::<Value>(&doc)) {
            p.extra.insert(crate::kind_identity::PROJECT_CONFIG_KEY.to_owned(), doc);
            p.extra.insert(crate::kind_identity::PROJECT_CONFIG_REVISION_KEY.to_owned(), json!(revision));
            p.extra.insert(crate::kind_identity::PROJECT_CONFIG_HASH_KEY.to_owned(), json!(hash));
        }
    }
    let mut st = conn.prepare("SELECT project_id, repo_id, display_name FROM repos")?;
    for row in st.query_map([], |r| {
        let display: String = r.get(2)?;
        Ok(Repo { project: r.get(0)?, name: r.get(1)?, default_branch: "main".to_owned(), created_ms: 0,
            extra: BTreeMap::from([("display_name".to_owned(), json!(display))]) })
    })? {
        let repo = row?;
        snap.repos.insert(format!("{}/{}", repo.project, repo.name), repo);
    }
    let mut st = conn.prepare("SELECT grant_id, principal_id, project_id, repo_id, capability, revision, revoked_at FROM grants ORDER BY rowid")?;
    for row in st.query_map([], |r| {
        Ok(Grant {
            id: r.get(0)?, principal: r.get(1)?, project: Some(r.get(2)?), repo: r.get(3)?, capability: r.get(4)?,
            granted_by: String::new(), shared: false, revoked: r.get::<_, Option<i64>>(6)?.is_some(), created_ms: 0,
            extra: BTreeMap::from([("revision".to_owned(), json!(r.get::<_, i64>(5)?))]),
        })
    })? {
        snap.grants.push(row?);
    }
    let (floor, window) = load_jobs(conn, root, snap, finished_bytes)?;
    load_attempts(conn, snap, floor)?;
    let mut st = conn.prepare("SELECT executor_id, node_id, boot_id, fence, observed_at, down_at, u.node_id IS NOT NULL
        FROM nodes LEFT JOIN node_probe_refusals u USING (executor_id, node_id) ORDER BY executor_id, node_id")?;
    for row in st.query_map([], |r| {
        let (executor, host, boot, fence, observed, down): (String, String, String, i64, i64, i64) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?);
        let mut node = prior_node(executor, host, boot, fence, observed, down);
        if r.get::<_, bool>(6)? { crate::probe::remember_unreachable(&mut node); }
        Ok(node)
    })? {
        let node = row?;
        snap.nodes.entry(node.host.clone()).or_insert(node);
    }
    let mut st = conn.prepare("SELECT name, fence, holder, project_id, expires_at, acquired_at FROM state_leases")?;
    for row in st.query_map([], |r| {
        let holder: Option<String> = r.get(2)?;
        let project: Option<String> = r.get(3)?;
        let mut extra = BTreeMap::new();
        if let Some(p) = project {
            extra.insert("project".to_owned(), json!(p));
        }
        Ok(StateLease {
            key: r.get(0)?, fence_epoch: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(1), active: holder.is_some(),
            owner: holder.unwrap_or_default(), expires_ms: ms(r.get(4)?), acquired_ms: ms(r.get(5)?), extra,
        })
    })? {
        let lease = row?;
        snap.state_leases.insert(lease.key.clone(), lease);
    }
    load_holds(conn, snap)?;
    Ok((load_ends(conn, snap)?, window))
}

/// The record_extras kind of a project name an admin removed ({by, at_ms}).
const REMOVED_PROJECT: &str = "removed_project";

/// What `Tx::keep` wrote: the room relay, and what is put back on the records it belongs to. A record with no document reads as its own row alone.
fn load_extras(conn: &Connection, snap: &mut StoreSnapshot) -> Result<(), String> {
    let mut st = conn.prepare("SELECT kind, id, doc FROM record_extras ORDER BY rowid").map_err(|e| e.to_string())?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|e| e.to_string())?;
    let mut grants: BTreeMap<String, &mut Grant> = snap.grants.iter_mut().map(|g| (g.id.clone(), g)).collect();
    let mut posts = BTreeMap::<String, RoomDelivery>::new();
    for row in rows {
        let (kind, id, doc): (String, String, String) = row.map_err(|e| e.to_string())?;
        let bad = |e: serde_json::Error| format!("{kind} {id}: {e}");
        let doc: Value = serde_json::from_str(&doc).map_err(bad)?;
        let text = |key: &str| doc[key].as_str().unwrap_or_default().to_owned();
        let created_ms = doc["created_ms"].as_u64().unwrap_or(0);
        match kind.as_str() {
            "principal" => if let Some(p) = snap.principals.get_mut(&id) {
                (p.active, p.created_ms) = (doc["active"] == true, created_ms);
                if doc["revoked"].is_object() { p.extra.insert(REVOKED_KEY.to_owned(), doc["revoked"].clone()); }
            },
            "project" => if let Some(p) = snap.projects.get_mut(&id) { 
                (p.description, p.created_ms) = (text("description"), created_ms);
                if doc[ONBOARDED_KEY].is_object() { p.extra.insert(ONBOARDED_KEY.to_owned(), doc[ONBOARDED_KEY].clone()); }
                // What a forget took, so a restore after a restart gives back those and only those (server.rs op_member_take_back).
                if doc[FORGOT_KEY].is_object() { p.extra.insert(FORGOT_KEY.to_owned(), doc[FORGOT_KEY].clone()); }
                if doc[FORMER_KEY].is_array() { p.extra.insert(FORMER_KEY.to_owned(), doc[FORMER_KEY].clone()); }
            },
            REMOVED_PROJECT => { snap.removed_projects.insert(id, doc); }
            "repo" => if let Some(r) = snap.repos.get_mut(&id) {
                (r.default_branch, r.created_ms) = (text("default_branch"), created_ms);
                if doc["origin"].is_string() { r.extra.insert(crate::project_config::REPO_ORIGIN_KEY.to_owned(), doc["origin"].clone()); }
            },
            "grant" => if let Some(g) = grants.get_mut(&id) { (g.shared, g.granted_by, g.created_ms) = (doc["shared"] == true, text("granted_by"), created_ms); },
            NODE_TOOLS => if let Some(n) = snap.nodes.get_mut(&id) { crate::probe::restore_tools(n, doc); },
            NODE_DRIVES => { snap.drive_wear.insert(id, doc); }
            "room_grant" => snap.room_grants.push(serde_json::from_value(doc).map_err(bad)?),
            "room_op" => snap.room_ops.push(serde_json::from_value(doc).map_err(bad)?),
            "room_post" => { posts.insert(id.clone(), serde_json::from_value(doc).map_err(bad)?); }
            _ => {}
        }
    }
    snap.room_deliveries = posts.into();
    Ok(())
}

const PRIOR_MAINT_PREFIX: &str = "fab-maint/1:";
const PRIOR_VERBATIM_HOLDS: [&str; 3] = [PRIOR_MAINT_PREFIX, "node-reboot:", "node-power:"];
const PRIOR_HOLD_NO_END: i64 = 253_402_300_799;

fn load_walls(conn: &Connection, snap: &mut StoreSnapshot) -> rusqlite::Result<()> {
    let mut st = conn.prepare("SELECT host, project, repo, kind, actual_ms, expected_ms, finished_ms, family, cores, used_cores, memory_bytes, seq FROM current_wall_samples ORDER BY seq")?;
    let rows = st.query_map([], |r| {
        let unsigned = |v: i64| u64::try_from(v).unwrap_or(0);
        Ok((unsigned(r.get(11)?), WallSample {
            host: r.get(0)?, project: r.get(1)?, repo: r.get(2)?, kind: r.get(3)?,
            actual_ms: unsigned(r.get(4)?), expected_ms: r.get::<_, Option<i64>>(5)?.map(unsigned), finished_ms: unsigned(r.get(6)?),
            family: r.get(7)?, cores: r.get::<_, Option<i64>>(8)?.and_then(|c| u32::try_from(c).ok()).filter(|&c| c > 0),
            used_cores: r.get::<_, Option<f64>>(9)?.filter(|u| u.is_finite() && *u >= 0.0),
            memory_bytes: r.get::<_, Option<i64>>(10)?.and_then(|b| u64::try_from(b).ok()).filter(|&b| b > 0),
        }))
    })?;
    snap.wall_samples = RunHistory::stored(rows.collect::<rusqlite::Result<Vec<_>>>()?);
    Ok(())
}

fn executor_of(host: &str, snap: &StoreSnapshot, w: &Written) -> String {
    let named = |extra: Option<&BTreeMap<String, Value>>| extra.and_then(|x| x.get("executor")).and_then(Value::as_str).map(str::to_owned);
    let books = |a: &'_ Bookings, b: &'_ Bookings| a.on(host).iter().chain(b.on(host)).find_map(|b| named(Some(&b.extra)));
    [snap.node_holds.get(host).map(|h| &h.extra), snap.red_holds.get(host).map(|h| &h.extra), snap.under_holds.get(host).and_then(|u| u.first()).map(|h| &h.extra)]
        .into_iter().find_map(named)
        .or_else(|| books(&snap.bookings, &snap.displaced_bookings))
        .or_else(|| [w.holds.get(host).map(|h| &h.extra), w.red_holds.get(host).map(|h| &h.extra), w.under_holds.get(host).and_then(|u| u.first()).map(|h| &h.extra)]
            .into_iter().find_map(named))
        .or_else(|| books(&w.bookings, &w.displaced))
        .or_else(|| snap.nodes.get(host).and_then(|n| n.executor.clone()))
        .or_else(|| w.nodes.get(host).and_then(|n| n.executor.clone()))
        .unwrap_or_else(|| "local".to_owned())
}

/// Move each RED hold an older fabd kept as its node's node_holds row to node_red_holds; the booking it kept waiting in
/// node_displaced goes back to node_holds.
fn move_red_rows(conn: &Connection) -> rusqlite::Result<()> {
    let mut st = conn.prepare("SELECT executor_id, node_id, until, reason FROM node_holds WHERE book IS NULL")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (executor, host, until, reason) in rows {
        if !crate::node_drain::is_red(&stored_hold(&executor, &host, until, reason.clone())) { continue; }
        let key = params![executor, host];
        conn.execute("INSERT OR REPLACE INTO node_red_holds (executor_id, node_id, until, reason) VALUES (?,?,?,?)", params![executor, host, until, reason])?;
        conn.execute("DELETE FROM node_holds WHERE executor_id=? AND node_id=?", key)?;
        conn.execute("INSERT INTO node_holds (executor_id, node_id, until, reason, book) SELECT executor_id, node_id, until, reason, book FROM node_displaced WHERE executor_id=? AND node_id=?", key)?;
        conn.execute("DELETE FROM node_displaced WHERE executor_id=? AND node_id=?", key)?;
    }
    Ok(())
}

fn load_holds(conn: &Connection, snap: &mut StoreSnapshot) -> rusqlite::Result<()> {
    let now = secs(now_ms());
    let mut st = conn.prepare("SELECT executor_id, node_id, until, reason FROM node_red_holds WHERE until>?")?;
    for row in st.query_map(params![now], |r| Ok(stored_hold(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?, r.get(2)?, r.get(3)?)))? {
        let hold = row?;
        snap.red_holds.insert(hold.host.clone(), hold);
    }
    let mut st = conn.prepare("SELECT executor_id, node_id, until, reason FROM node_under_holds WHERE until>? ORDER BY executor_id, node_id, place")?;
    for row in st.query_map(params![now], |r| Ok(stored_hold(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?, r.get(2)?, r.get(3)?)))? {
        let hold = row?;
        snap.under_holds.entry(hold.host.clone()).or_default().push(hold);
    }
    for table in ["node_holds", "node_displaced"] {
        let mut st = conn.prepare(&format!("SELECT executor_id, node_id, until, reason, book FROM {table} WHERE until>? OR book IS NOT NULL ORDER BY executor_id, node_id"))?;
        let rows = st.query_map(params![now], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?))
        })?;
        for row in rows {
            let (executor, host, until, reason, book) = row?;
            match book.as_deref().map(serde_json::from_str::<Map<String, Value>>) {
                Some(Ok(book)) => {
                    let into = if table == "node_holds" || snap.node_holds.contains_key(&host) { &mut snap.bookings } else { &mut snap.displaced_bookings };
                    if into.on(&host).is_empty() { into.add(stored_booking(&executor, &host, until, &reason, book, &snap.principals)); }
                }
                Some(Err(_)) => {}
                None => {
                    snap.node_holds.entry(host.clone()).or_insert_with(|| stored_hold(&executor, &host, until, reason));
                }
            }
        }
    }
    let mut st = conn.prepare("SELECT executor_id, node_id, until, reason, book, displaced FROM node_more_bookings WHERE until>? ORDER BY executor_id, node_id, seq")?;
    let mut rows = st.query(params![now])?;
    while let Some(r) = rows.next()? {
        let (executor, host, until, reason): (String, String, i64, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let Ok(book) = serde_json::from_str::<Map<String, Value>>(&r.get::<_, String>(4)?) else { continue };
        let b = stored_booking(&executor, &host, until, &reason, book, &snap.principals);
        if snap.bookings.on(&host).iter().chain(snap.displaced_bookings.on(&host)).any(|kept| kept.key() == b.key()) { continue; }
        // An older fabd may have given its place away while it could not read this row.
        let waits = r.get::<_, bool>(5)? || snap.bookings.refusal(&b, snap.nodes.get(&host), now_ms()).is_some();
        if waits { snap.displaced_bookings.add(b) } else { snap.bookings.add(b) }
    }
    Ok(())
}

fn load_ends(conn: &Connection, snap: &mut StoreSnapshot) -> rusqlite::Result<PendingEnds> {
    let mut pending = PendingEnds::new();
    let mut st = conn.prepare("SELECT node_id, book_id, holder, ended_at, ended_by, why, rule, book, notice, seq, notice_at, notice_note FROM node_book_ends ORDER BY seq")?;
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let i = snap.booking_ends.len();
        let notice: String = r.get(8)?;
        let at: Option<i64> = r.get(10)?;
        let note: Option<String> = r.get(11)?;
        if at.is_some() || note.is_some() {
            snap.extra.insert(attempt_key(i), json!({"notice_at": at, "notice_note": note}));
        }
        if notice == "pending" { pending.insert(i, (r.get(9)?, snap.extra.get(&attempt_key(i)).cloned())); }
        snap.booking_ends.push(BookingEndRecord {
            node: r.get(0)?, book_id: r.get(1)?, holder: r.get(2)?, ended_at: u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
            by: r.get(4)?, why: r.get(5)?, rule: r.get(6)?,
            book: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or(Value::Null), notice,
        });
    }
    Ok(pending)
}

fn stored_hold(executor: &str, host: &str, until: i64, reason: String) -> NodeHold {
    let meta = reason.strip_prefix(PRIOR_MAINT_PREFIX).and_then(|doc| serde_json::from_str::<Value>(doc).ok())
        .filter(|m| m.get("holders").is_some_and(Value::is_object) && m.get("asks").is_some_and(Value::is_object));
    let shown = meta.as_ref().and_then(|m| m.get("reason")).and_then(Value::as_str).map_or_else(|| reason.clone(), str::to_owned);
    let holder = meta.as_ref().and_then(|m| m["holders"].as_object()).and_then(|h| h.iter().next())
        .map(|(id, h)| h.get("name").and_then(Value::as_str).unwrap_or(id).to_owned()).unwrap_or_default();
    let mut extra = BTreeMap::from([("executor".to_owned(), json!(executor)), ("prior_reason".to_owned(), json!(reason))]);
    // A drain's generation and kind ride in its record (node_lifecycle::MaintDrain): a restart reloads a drain as one.
    if let Some(drain) = meta.as_ref().and_then(|m| m.get("drain")) {
        for (field, key) in [("gen", crate::node_drain::GEN_KEY), ("kind", crate::node_drain::KIND_KEY)] {
            if let Some(v) = drain.get(field).and_then(Value::as_str).filter(|v| !v.is_empty()) {
                extra.insert(key.to_owned(), json!(v));
            }
        }
    }
    NodeHold {
        host: host.to_owned(), holder, reason: shown, created_ms: 0,
        expires_ms: (until < PRIOR_HOLD_NO_END).then(|| ms(Some(until))),
        extra,
    }
}

/// The book key of an owner its holder's name does not lead back to (`named_owner`).
const OWNER_KEY: &str = "owner";

/// Who a `book` naming only its holder belongs to: the one principal of that fleet name, else the holder's text itself.
fn named_owner(holder: &str, principals: &BTreeMap<String, Principal>) -> String {
    let mut named = principals.values().filter(|p| p.extra.get("fleet_name").and_then(Value::as_str) == Some(holder));
    match (named.next(), named.next()) {
        (Some(p), None) => p.name.clone(),
        _ => holder.to_owned(),
    }
}

fn stored_booking(executor: &str, host: &str, until: i64, reason: &str, mut book: Map<String, Value>, principals: &BTreeMap<String, Principal>) -> NodeBooking {
    let holder = book.get("holder").and_then(Value::as_str).map(str::to_owned).unwrap_or_default();
    let owner = book.remove(OWNER_KEY).and_then(|o| o.as_str().map(str::to_owned)).unwrap_or_else(|| named_owner(&holder, principals));
    let state = if book.remove("state").as_ref().and_then(Value::as_str) == Some("DRAINING") { BookingState::Draining } else { BookingState::Active };
    let ttl_secs = book.get("hours").and_then(Value::as_f64).map_or(0, |h| (h * 3600.0).round().max(0.0) as u64);
    let created_ms = ms(book.get("at").and_then(Value::as_i64));
    let displaced_jobs = book.remove("displaced_jobs").and_then(|d| serde_json::from_value(d).ok()).unwrap_or_default();
    let expires_ms = ms(Some(until));
    NodeBooking {
        host: host.to_owned(), owner, reason: reason.to_owned(), state, ttl_secs, created_ms,
        active_since_ms: (state == BookingState::Active).then(|| expires_ms.saturating_sub(ttl_secs.saturating_mul(1000))),
        drain_until_ms: None, expires_ms, displaced_jobs,
        extra: book.into_iter().chain([("executor".to_owned(), json!(executor))]).collect(),
    }
}

pub(crate) fn holder_name(who: &str, principals: &BTreeMap<String, Principal>) -> String {
    principals.get(who).and_then(|p| p.extra.get("fleet_name")).and_then(Value::as_str).unwrap_or(who).to_owned()
}

/// The name of the account `who` is the id of, for a person to read beside that id. None where fab knows no name, where
/// `who` is already that name, and where the name holds a mail address: an answer never carries one.
pub(crate) fn account_name<'a>(who: &str, principals: &'a BTreeMap<String, Principal>) -> Option<&'a str> {
    let extra = &principals.get(who)?.extra;
    let name = extra.get("fleet_name").or_else(|| extra.get("display_name")).and_then(Value::as_str)?;
    (!name.is_empty() && name != who && !name.contains('@')).then_some(name)
}

fn stored_book(b: &NodeBooking, principals: &BTreeMap<String, Principal>) -> (String, Value) {
    let mut book: Map<String, Value> = b.extra.clone().into_iter().collect();
    book.remove("executor");
    let holder = book.remove("holder").and_then(|h| h.as_str().map(str::to_owned)).unwrap_or_else(|| b.owner.clone());
    let holder = holder_name(&holder, principals);
    // A booking made under a seat's name (`--holder`) is that name's, not its principal's, and stays so over a restart.
    if named_owner(&holder, principals) != b.owner { book.insert(OWNER_KEY.to_owned(), json!(b.owner)); }
    book.insert("holder".to_owned(), json!(holder));
    let purpose = book.get("purpose").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_owned)
        .unwrap_or_else(|| b.reason.strip_prefix("book: ").unwrap_or(if b.reason == "book" { "" } else { &b.reason }).to_owned());
    book.insert("purpose".to_owned(), json!(purpose));
    book.insert("state".to_owned(), json!(if b.state == BookingState::Draining { "DRAINING" } else { "ACTIVE" }));
    book.insert("hours".to_owned(), json!(b.ttl_secs.div_ceil(3600).max(1)));
    book.insert("at".to_owned(), json!(secs(b.created_ms)));
    book.entry("id").or_insert_with(|| json!(b.prior_id()));
    book.entry("prio").or_insert_with(|| json!(0));
    let drained = b.state == BookingState::Draining || b.active_since_ms.is_some_and(|a| a > b.created_ms);
    book.entry("start").or_insert_with(|| json!(if drained { "drained" } else { "now" }));
    if !b.displaced_jobs.is_empty() {
        book.insert("displaced_jobs".to_owned(), json!(b.displaced_jobs));
    }
    let reason = if purpose.is_empty() { "book".to_owned() } else { format!("book: {purpose}") };
    (reason, Value::Object(book))
}

fn stored_hold_row(h: &NodeHold) -> (String, i64) {
    let until = h.expires_ms.map_or(PRIOR_HOLD_NO_END, secs);
    if let Some(raw) = h.extra.get("prior_reason").and_then(Value::as_str) {
        if stored_hold("", &h.host, until, raw.to_owned()).reason == h.reason {
            return (raw.to_owned(), until);
        }
    }
    if PRIOR_VERBATIM_HOLDS.iter().any(|p| h.reason.starts_with(p)) {
        return (h.reason.clone(), until);
    }
    let mut holders = Map::new();
    holders.insert(h.holder.clone(), json!({"name": h.holder, "until": until}));
    let doc = json!({"reason": h.reason, "holders": holders, "asks": {}});
    (format!("{PRIOR_MAINT_PREFIX}{}", String::from_utf8_lossy(&canon_encode(&doc))), until)
}

fn prior_node(executor: String, host: String, boot: String, fence: i64, observed: i64, down: i64) -> NodeRecord {
    let mut node: NodeRecord = serde_json::from_value(json!({
        "host": host, "total_cores": 0, "status": if down > 0 { "down" } else { "online" }, "pinned_project": null,
        "maintenance_reason": null, "down_reason": null, "labels": {}, "last_seen_ms": ms(Some(observed)),
        "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0, "executor": executor,
    }))
    .expect("a node record from its required fields");
    node.extra.insert("boot_id".to_owned(), json!(boot));
    node.extra.insert("fence".to_owned(), json!(fence));
    node.extra.insert("down_at".to_owned(), json!(down));
    node
}

fn state_of(word: &str) -> JobState {
    serde_json::from_value(json!(word)).unwrap_or(JobState::Unknown)
}

fn word_of(state: JobState) -> String {
    serde_json::to_value(state).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| "UNKNOWN".to_owned())
}

fn cores(millicores: i64) -> u32 {
    u32::try_from((millicores.max(1) + 999) / 1000).unwrap_or(u32::MAX)
}

const PRIOR_TERMINAL: &str = "('SUCCEEDED','FAILED','CANCELLED')";
const PRIOR_UNFINISHED: &str = "('ACCEPTED','DISPATCHED','RUNNING','UNKNOWN','CANCEL_REQUESTED')";
pub const DEFAULT_FINISHED_JOBS_LOAD_BYTES: u64 = 64 << 20;

/// How long a job stays in memory after it ended, whatever the window's size: the round that ended it, its waiters and a
/// client that asks what became of it all read it there.
const FINISHED_STAY_MS: u64 = 3_600_000;

/// The finished jobs in memory, oldest first, each with its spec's bytes: `store.finished_jobs_load_bytes` bounds
/// what a running store holds as it bounds what an open loads. A job past it reads from its rows
/// (`job_beyond_snapshot`), as one past the load does.
struct FinishedWindow {
    bound: u64,
    held: u64,
    jobs: VecDeque<(String, u64)>,
}

impl FinishedWindow {
    fn push(&mut self, job: &JobRecord) {
        let bytes = serde_json::to_vec(job).map_or(0, |spec| spec.len() as u64);
        self.held = self.held.saturating_add(bytes);
        self.jobs.push_back((job.job_id.clone(), bytes));
    }

    /// The jobs to drop at `now`, oldest first: none until the window is a sixteenth past its bound, so the attempts are
    /// walked once a batch and not once a commit. A job that ran again since it entered enters again when it ends.
    fn past(&mut self, jobs: &BTreeMap<String, JobRecord>, now: u64) -> BTreeSet<String> {
        let mut gone = BTreeSet::new();
        if self.held <= self.bound.saturating_add(self.bound / 16) { return gone; }
        while self.held > self.bound {
            let Some((id, bytes)) = self.jobs.front() else { break };
            if let Some(job) = jobs.get(id).filter(|j| j.state.is_terminal()) {
                if job.finished_ms.unwrap_or(job.updated_ms).saturating_add(FINISHED_STAY_MS) > now { break; }
                gone.insert(id.clone());
            }
            self.held = self.held.saturating_sub(*bytes);
            self.jobs.pop_front();
        }
        gone
    }
}

/// Every unfinished job, and the newest finished ones whose specs fit in `finished_bytes` together.
/// Returns the `jobs.rowid` floor so `load_attempts` reads the exact same bounded job window, and that window.
fn load_jobs(conn: &Connection, root: &Path, snap: &mut StoreSnapshot, finished_bytes: u64) -> rusqlite::Result<(i64, FinishedWindow)> {
    // The oldest finished row that still fits, walking back from the newest: `+j.state` disqualifies
    // `jobs_queue(state)` so SQLite walks `jobs` in `rowid DESC` order and stops at the bound instead
    // of sorting every historical row in a temp B-tree.
    let mut st = conn.prepare(&format!(
        // A cut spec counts as long as it was (spec_text.rs), so a cut moves no job into the window, nor its kind into
        // what is learned from it.
        "SELECT j.rowid, length(s.spec) + CASE WHEN instr(s.spec, CAST('\"{cut}\":' AS BLOB))>0 AND json_valid(CAST(s.spec AS TEXT))
                THEN COALESCE(json_extract(CAST(s.spec AS TEXT), '$.{cut}'), 0) ELSE 0 END, j.job_id
         FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
         WHERE +j.state IN {PRIOR_TERMINAL} ORDER BY j.rowid DESC", cut = crate::spec_text::CUT_KEY
    ))?;
    let mut walk = st.query([])?;
    let mut window = FinishedWindow { bound: finished_bytes, held: 0, jobs: VecDeque::new() };
    let (mut floor, mut cut) = (i64::MAX, false);
    while let Some(r) = walk.next()? {
        let bytes = u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
        if window.held.saturating_add(bytes) > finished_bytes {
            cut = true;
            break;
        }
        window.held += bytes;
        window.jobs.push_front((r.get(2)?, bytes));
        floor = r.get(0)?;
    }
    drop(walk);
    let mut st = conn.prepare(&format!(
        "{JOB_SELECT} WHERE j.rowid>=?1 UNION ALL {JOB_SELECT} WHERE j.state IN {PRIOR_UNFINISHED} AND j.rowid<?1"
    ))?;
    read_job_rows(conn, st.query(params![floor])?, root, snap)?;
    if cut {
        // Row order is submit order, so the oldest finished job read marks where the held record begins.
        let oldest = snap.jobs.values().filter(|j| j.state.is_terminal()).map(|j| j.created_ms).min();
        snap.finished_held_since_ms = Some(oldest.unwrap_or_else(crate::now_ms));
    }
    Ok((floor, window))
}

/// One job row as `read_job_rows` reads it, before its WHERE.
pub(crate) const JOB_SELECT: &str = "SELECT j.project_id, j.job_id, j.repo_id, j.state, j.revision, j.kind, j.cpu_millicores, j.scratch_bytes,
                j.wall_ms, j.selected_node_id, j.op_id, s.spec, s.created_at, o.principal_id,
                r.exit_code, r.reason, r.log_ref, r.finished_at, q.tries, q.last_reason,
                (SELECT COUNT(*) FROM attempts a WHERE a.project_id=j.project_id AND a.job_id=j.job_id
                   AND NOT COALESCE(CASE WHEN json_valid(CAST(a.executor_report AS TEXT))
                                         THEN json_extract(CAST(a.executor_report AS TEXT), '$.refunded') END, 0)),
                COALESCE((SELECT a.effect_key FROM attempts a WHERE a.project_id=j.project_id AND a.job_id=j.job_id ORDER BY a.fence DESC LIMIT 1),
                         (SELECT e.effect_key FROM effects e WHERE e.project_id=j.project_id AND e.job_id=j.job_id AND e.executor_id NOT IN ('forge','forge-land') ORDER BY e.effect_key LIMIT 1),
                         (SELECT e.effect_key FROM effects e WHERE e.project_id=j.project_id AND e.job_id=j.job_id LIMIT 1)),
                COALESCE((SELECT e.executor_id FROM effects e WHERE e.project_id=j.project_id AND e.job_id=j.job_id AND e.executor_id NOT IN ('forge','forge-land') ORDER BY e.effect_key LIMIT 1),
                         (SELECT e.executor_id FROM effects e WHERE e.project_id=j.project_id AND e.job_id=j.job_id LIMIT 1)),
                (SELECT a.attempt_id FROM attempts a WHERE a.project_id=j.project_id AND a.job_id=j.job_id ORDER BY a.fence DESC, a.attempt_id DESC LIMIT 1),
                (SELECT MAX(a.fence) FROM attempts a WHERE a.project_id=j.project_id AND a.job_id=j.job_id),
                EXISTS(SELECT 1 FROM receipts rc WHERE rc.project_id=j.project_id AND rc.op_id=j.op_id AND rc.outcome='WALL_RAISED')
         FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
         LEFT JOIN operations o ON o.project_id=j.project_id AND o.op_id=j.op_id
         LEFT JOIN job_results r ON r.project_id=j.project_id AND r.job_id=j.job_id
         LEFT JOIN job_queue q ON q.project_id=j.project_id AND q.job_id=j.job_id";

/// Put a cut spec's texts back (spec_text.rs): `(was_cut, first_missing_sha)`.
/// When `first_missing_sha` is `Some(sha)`, that note stayed in place because `job_spec_texts` lacked its row.
pub fn whole_spec(conn: &Connection, spec: &mut Value) -> rusqlite::Result<(bool, Option<String>)> {
    let mut failed = Ok(());
    let mut missing = None;
    let was_cut = crate::spec_text::restore(spec, |sha| {
        let got = conn.prepare_cached("SELECT text FROM job_spec_texts WHERE sha256=?1").and_then(|mut st| st.query_row(params![sha], |r| r.get(0)).optional());
        match got {
            Ok(Some(text)) => Some(text),
            Ok(None) => { if missing.is_none() { missing = Some(sha.to_owned()); } None }
            Err(e) => { failed = Err(e); None }
        }
    });
    failed.map(|()| (was_cut, missing))
}

pub(crate) fn read_job_rows(conn: &Connection, mut rows: rusqlite::Rows<'_>, root: &Path, snap: &mut StoreSnapshot) -> rusqlite::Result<()> {
    while let Some(r) = rows.next()? {
        let mut spec: Value = serde_json::from_slice(&r.get::<_, Vec<u8>>(11)?).unwrap_or(Value::Null);
        whole_spec(conn, &mut spec)?;
        let state = state_of(&r.get::<_, String>(3)?);
        let node: Option<String> = r.get(9)?;
        let exit: Option<i64> = r.get(14)?;
        let reason: Option<String> = r.get(15)?;
        let log_ref: Option<String> = r.get(16)?;
        let finished: Option<i64> = r.get(17)?;
        let queue_tries = u32::try_from(r.get::<_, Option<i64>>(18)?.unwrap_or(0)).unwrap_or(0);
        let queue_reason: Option<String> = r.get(19)?;
        // Every row but a refunded one is a try (ATTEMPT_REFUNDED_KEY).
        let sql_attempts = u32::try_from(r.get::<_, i64>(20)?).unwrap_or(0);
        let effect_key: Option<String> = r.get(21)?;
        let effect_executor: Option<String> = r.get(22)?;
        let top_attempt: Option<String> = r.get(23)?;
        let top_fence = r.get::<_, Option<i64>>(24)?.and_then(|f| u64::try_from(f).ok());
        let revision = u64::try_from(r.get::<_, i64>(4)?).unwrap_or(1);
        let mut job = match spec.get(CURRENT_SPEC_KEY).cloned().map(serde_json::from_value::<JobRecord>) {
            Some(Ok(mut job)) => {
                job.attempt_count = job.attempt_count.max(sql_attempts);
                job.requeue_count = job.requeue_count.max(queue_tries);
                job
            }
            _ => prior_job(r, root, &spec, sql_attempts, queue_tries)?,
        };
        // The next attempt's number passes every row's, whoever wrote it.
        if let Some(top) = top_fence.filter(|&t| t > job.extra.get(ATTEMPT_SEQ_KEY).and_then(Value::as_u64).unwrap_or(0)) {
            job.extra.insert(ATTEMPT_SEQ_KEY.to_owned(), json!(top));
        }
        let current_owned = job.current_attempt_id.is_some() && top_attempt.as_deref() == job.current_attempt_id.as_deref();
        if current_owned {
            job.extra.remove("prior_effect_key");
        } else if let Some(ek) = effect_key.filter(|s| !s.is_empty()) {
            job.extra.insert("prior_effect_key".to_owned(), json!(ek));
        }
        if let Some(ex) = effect_executor.filter(|s| !s.is_empty()) {
            if job.extra.get("executor").and_then(Value::as_str).is_none_or(str::is_empty) {
                job.extra.insert("executor".to_owned(), json!(ex));
            }
        }
        if node.as_deref().is_some_and(|n| n != UNPLACED_NODE) && job.allocated_cores == 0
            && matches!(state, JobState::Dispatched | JobState::Running | JobState::CancelRequested | JobState::Unknown) {
            job.allocated_cores = job.max_cores;
        }
        job.state = state;
        job.assigned_host = node.filter(|n| n != UNPLACED_NODE);
        job.revision = revision;
        if let Some(lr) = (state == JobState::Accepted).then_some(queue_reason).flatten().filter(|s| !s.is_empty()) {
            job.extra.insert("last_reason".to_owned(), json!(lr));
        }
        if exit.is_some() || finished.is_some() {
            job.exit_code = exit.and_then(|e| i32::try_from(e).ok());
            job.finished_ms = finished.map(|f| ms(Some(f)));
            job.log_path = log_ref.or(job.log_path.take());
            if let Some(reason) = reason {
                job.extra.insert("reason".to_owned(), json!(reason));
            }
        }
        if job.state == JobState::Failed {
            if job.failure_class().is_none() {
                let fc = classify_failure(job.exit_code, job.extra.get("reason").and_then(Value::as_str));
                job.set_failure_class(Some(fc));
            }
        } else {
            job.set_failure_class(None);
        }
        snap.jobs.insert(job.job_id.clone(), job);
    }
    Ok(())
}

const ATTEMPT_STRUCT_FIELDS: &[&str] = &[
    "attempt_id", "job_id", "attempt_num", "host", "cores", "state",
    "exit_code", "reason", "log_path", "started_ms", "finished_ms", CURRENT_SPEC_KEY,
];

fn attempt_state_of(word: &str, job_state: Option<JobState>, exit_code: Option<i32>) -> JobState {
    match word {
        "STARTING" => JobState::Dispatched,
        "LAUNCHED" => JobState::Running,
        "ABORTED" => JobState::Cancelled,
        "AMBIGUOUS" => JobState::Unknown,
        "FINISHED" => {
            if job_state == Some(JobState::Failed) || exit_code.is_some_and(|c| c != 0) {
                JobState::Failed
            } else {
                JobState::Succeeded
            }
        }
        other => state_of(other),
    }
}

fn prior_attempt_state(state: JobState) -> &'static str {
    match state {
        JobState::Accepted | JobState::Dispatched => "STARTING",
        JobState::Running | JobState::CancelRequested => "LAUNCHED",
        JobState::Succeeded | JobState::Failed => "FINISHED",
        JobState::Cancelled => "ABORTED",
        JobState::Unknown => "AMBIGUOUS",
    }
}

/// Every attempt belonging to the loaded jobs window (`j.rowid >= floor` or unfinished), ordered oldest fence first.
fn load_attempts(conn: &Connection, snap: &mut StoreSnapshot, floor: i64) -> rusqlite::Result<()> {
    let mut st = conn.prepare(&format!(
        "{ATTEMPT_SELECT} WHERE j.rowid>=?1 UNION ALL {ATTEMPT_SELECT} WHERE j.state IN {PRIOR_UNFINISHED} AND j.rowid<?1 ORDER BY 1, 2, 5, 4"
    ))?;
    read_attempt_rows(st.query(params![floor])?, snap)?;
    Ok(())
}

/// One attempt row as `read_attempt_rows` reads it, before its WHERE.
const ATTEMPT_SELECT: &str = "SELECT a.project_id, a.job_id, a.effect_key, a.attempt_id, a.fence, a.node_id, a.node_fence,
                a.lease_until, a.state, a.executor_report, e.executor_id
         FROM jobs j
         JOIN attempts a ON a.project_id=j.project_id AND a.job_id=j.job_id
         LEFT JOIN effects e ON e.project_id=a.project_id AND e.job_id=a.job_id AND e.effect_key=a.effect_key";

/// Each row of an `ATTEMPT_SELECT` query whose job `snap.jobs` holds, oldest fence first, into `snap.attempts`.
fn read_attempt_rows(mut rows: rusqlite::Rows<'_>, snap: &mut StoreSnapshot) -> rusqlite::Result<()> {
    let mut latest_isolation: BTreeMap<String, Value> = BTreeMap::new();
    while let Some(r) = rows.next()? {
        let project_id: String = r.get(0)?;
        let job_id: String = r.get(1)?;
        if !snap.jobs.contains_key(&job_id) {
            continue;
        }
        let effect_key: String = r.get(2)?;
        let attempt_id: String = r.get(3)?;
        let fence: i64 = r.get(4)?;
        let node_id: String = r.get(5)?;
        let node_fence: i64 = r.get(6)?;
        let lease_until: i64 = r.get(7)?;
        let sql_state: String = r.get(8)?;
        let report_bytes: Option<Vec<u8>> = r.get(9)?;
        let executor_id: Option<String> = r.get(10)?;
        let report_map: Option<Map<String, Value>> = report_bytes
            .as_deref()
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            });
        let job_ref = snap.jobs.get(&job_id);
        let job_state = job_ref.map(|j| j.state);
        let mut att = match report_map
            .as_ref()
            .and_then(|m| m.get(CURRENT_SPEC_KEY))
            .cloned()
            .map(serde_json::from_value::<AttemptRecord>)
        {
            Some(Ok(mut att)) => {
                att.attempt_id = attempt_id.clone();
                att.job_id = job_id.clone();
                att.host = node_id.clone();
                if prior_attempt_state(att.state) != sql_state.as_str() {
                    att.state = attempt_state_of(&sql_state, job_state, att.exit_code);
                }
                att
            }
            _ => {
                let exit_code = report_map
                    .as_ref()
                    .and_then(|m| m.get("exit_code").and_then(Value::as_i64))
                    .and_then(|c| i32::try_from(c).ok())
                    .or_else(|| (sql_state == "FINISHED").then(|| job_ref.and_then(|j| j.exit_code)).flatten());
                let reason = report_map
                    .as_ref()
                    .and_then(|m| m.get("reason").and_then(Value::as_str))
                    .map(str::to_owned);
                let log_path = report_map
                    .as_ref()
                    .and_then(|m| m.get("log_path").or_else(|| m.get("log_ref")).and_then(Value::as_str))
                    .map(str::to_owned)
                    .or_else(|| (sql_state == "FINISHED").then(|| job_ref.and_then(|j| j.log_path.clone())).flatten());
                let att_cores = report_map
                    .as_ref()
                    .and_then(|m| {
                        m.get("grant")
                            .and_then(Value::as_u64)
                            .and_then(|n| u32::try_from(n).ok())
                            .or_else(|| m.get("granted").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()))
                    })
                    .or_else(|| job_ref.map(|j| j.allocated_cores.max(j.max_cores)))
                    .unwrap_or(0);
                let started_ms = report_map
                    .as_ref()
                    .and_then(|m| {
                        m.get("started_at")
                            .and_then(Value::as_i64)
                            .map(|s| ms(Some(s)))
                            .or_else(|| {
                                m.get("contention")
                                    .and_then(|c| c.get("admitted_at_us").or_else(|| c.get("started_at_us")))
                                    .and_then(Value::as_u64)
                                    .map(|us| us / 1000)
                            })
                    })
                    .unwrap_or_else(|| job_ref.map_or(0, |j| j.created_ms));
                let finished_ms = report_map
                    .as_ref()
                    .and_then(|m| m.get("finished_at").and_then(Value::as_i64).map(|s| ms(Some(s))))
                    .or_else(|| (sql_state == "FINISHED").then(|| job_ref.and_then(|j| j.finished_ms)).flatten());
                AttemptRecord {
                    attempt_id: attempt_id.clone(),
                    job_id: job_id.clone(),
                    attempt_num: u32::try_from(fence).unwrap_or(1).max(1),
                    host: node_id.clone(),
                    cores: att_cores,
                    state: attempt_state_of(&sql_state, job_state, exit_code),
                    exit_code,
                    reason,
                    log_path,
                    started_ms,
                    finished_ms,
                    extra: BTreeMap::new(),
                }
            }
        };
        if let Some(map) = report_map {
            for (k, v) in map {
                if !ATTEMPT_STRUCT_FIELDS.contains(&k.as_str()) {
                    att.extra.insert(k, v);
                }
            }
        }
        att.extra.insert("project".to_owned(), json!(project_id));
        att.extra.insert("effect_key".to_owned(), json!(effect_key));
        att.extra.insert("fence".to_owned(), json!(fence));
        att.extra.insert("node_fence".to_owned(), json!(node_fence));
        att.extra.insert("lease_until".to_owned(), json!(lease_until));
        if let Some(ex) = executor_id.filter(|s| !s.is_empty()) {
            att.extra.entry("executor".to_owned()).or_insert_with(|| json!(ex));
        }
        match att.extra.get("isolation").filter(|v| !v.is_null()) {
            Some(iso) => {
                latest_isolation.insert(job_id.clone(), iso.clone());
            }
            None => {
                latest_isolation.remove(&job_id);
            }
        }
        snap.attempts.insert(attempt_id, att);
    }
    for (job_id, iso) in latest_isolation {
        if let Some(job) = snap.jobs.get_mut(&job_id) {
            if job.extra.get("isolation").is_none_or(Value::is_null) {
                job.extra.insert("isolation".to_owned(), iso);
            }
        }
    }
    Ok(())
}

fn load_job(conn: &Connection, root: &Path, job_id: &str) -> rusqlite::Result<Option<StoreSnapshot>> {
    let project: Option<String> = conn
        .query_row(
            "SELECT p.project_id FROM projects p CROSS JOIN jobs j WHERE j.project_id=p.project_id AND j.job_id=?1",
            params![job_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(project) = project else { return Ok(None) };
    let mut snap = StoreSnapshot::new("", 0, String::new());
    let mut st = conn.prepare(&format!("{JOB_SELECT} WHERE j.project_id=?1 AND j.job_id=?2"))?;
    read_job_rows(conn, st.query(params![project, job_id])?, root, &mut snap)?;
    let mut st = conn.prepare(&format!("{ATTEMPT_SELECT} WHERE j.project_id=?1 AND j.job_id=?2 ORDER BY 1, 2, 5, 4"))?;
    read_attempt_rows(st.query(params![project, job_id])?, &mut snap)?;
    Ok(Some(snap))
}

pub(crate) const PRIOR_STATE_HOME_KEY: &str = "prior_state_home";

fn prior_job(r: &rusqlite::Row<'_>, root: &Path, spec: &Value, attempt_count: u32, requeue_count: u32) -> rusqlite::Result<JobRecord> {
    let project: String = r.get(0)?;
    let repo: String = r.get(2)?;
    let resources = spec.get("resources").cloned().unwrap_or(Value::Null);
    let placement = spec.get("placement").cloned().unwrap_or(Value::Null);
    let millicores: i64 = r.get(6)?;
    let min_milli = resources.get("cpu_min_millicores").and_then(Value::as_i64).unwrap_or(millicores);
    let wall: i64 = r.get(8)?;
    let created = ms(r.get(12)?);
    let mut extra = BTreeMap::new();
    extra.insert("kind".to_owned(), json!(r.get::<_, String>(5)?));
    extra.insert("prior_op_id".to_owned(), json!(r.get::<_, String>(10)?));
    for key in [
        "tree", "executor", "isolated_home", "supersede_key", "gate", "serves", "compiler_note",
        "input", "isolated_network", "unsandboxed", "user_manager", "userns", "docker", "hub_ports",
        "threads_max", "suite", "scratch_explicit", "land", "python", "setup", "compile_cache",
        "min_core_speed_milli", "min_core_speed_source", "floor_hard",
    ] {
        if let Some(v) = spec.get(key).filter(|v| !v.is_null()) {
            extra.insert(key.to_owned(), v.clone());
        }
    }
    if let Some(v) = spec.get("state").filter(|v| !v.is_null()) {
        extra.insert(PRIOR_STATE_HOME_KEY.to_owned(), v.clone());
    }
    if let Some(tip) = spec.get("tip") {
        if let Some(tip_s) = tip.as_str().filter(|s| !s.is_empty()) {
            extra.insert("tip".to_owned(), json!(tip_s));
            if let Some(bare_str) = crate::sources::SourceStore::bare_repo_path(&root.join("repos"), &project, &repo)
                .ok()
                .and_then(|bare| bare.to_str().map(str::to_owned))
            {
                extra.insert("source_bare_dir".to_owned(), json!(bare_str));
            }
        } else if tip.is_null() {
            extra.insert("tip".to_owned(), Value::Null);
        }
    }
    if let Some(cu) = spec.get("compiler_use").and_then(Value::as_str).and_then(|s| crate::compiler_use::CompilerUse::parse(s).ok()) {
        extra.insert("compiler_use".to_owned(), json!(cu.as_str()));
    }
    if let Some(gb) = spec.get("target_slot_max_gb").and_then(Value::as_u64) {
        extra.insert("target_slot_max_gb".to_owned(), json!(gb));
        extra.insert("target_slot_max_setting".to_owned(), json!("ci.target_slot_max_gb"));
    }
    if let Some(m) = resources.get("memory_bytes") {
        extra.insert("memory_ask_bytes".to_owned(), m.clone());
    }
    if let Some(milli) = resources.get("cpu_millicores_asked").and_then(Value::as_u64).filter(|&m| m > 0)
        .or_else(|| resources.get("cpu_millicores").and_then(Value::as_u64).filter(|&m| m > 0))
        .or_else(|| u64::try_from(millicores).ok().filter(|&m| m > 0))
    {
        extra.insert("cpu_millicores_asked".to_owned(), json!(milli));
    }
    if wall > 0 && wall < PRIOR_NO_WALL_MS {
        extra.insert("wall_ms".to_owned(), json!(wall));
        if let Some(asked) = resources.get("wall_ms").and_then(Value::as_i64).filter(|&n| n > 0 && n != wall) {
            let shown = if r.get::<_, bool>(25)? { json!({"wall_ms": wall, "wall_ms_asked": asked}) } else { json!({"wall_ms": asked}) };
            extra.insert("resources".to_owned(), shown);
        }
    }
    for key in ["role", "volumes"] {
        if let Some(value) = placement.get(key).filter(|v| !v.is_null()) {
            extra.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(req) = placement.get("requires").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
        extra.insert("requires".to_owned(), req.clone());
    }
    if placement.get("quiet").and_then(Value::as_bool) == Some(true) {
        extra.insert("placement_quiet".to_owned(), json!(true));
    }
    let strict = placement.get("strict").and_then(Value::as_str);
    if let Some(reason) = strict {
        extra.insert("strict_reason".to_owned(), json!(reason));
    }
    if let Some(fl) = (!extra.contains_key("min_core_speed_milli"))
        .then(|| {
            placement.get("min_core_speed_milli").filter(|v| !v.is_null()).cloned().or_else(|| {
                placement
                    .get("min_core_speed")
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite() && *f > 0.0)
                    .map(|f| (f * 1000.0).round() as u64)
                    .filter(|&v| v > 0)
                    .map(|v| json!(v))
            })
        })
        .flatten()
    {
        extra.insert("min_core_speed_milli".to_owned(), fl);
    }
    if extra.contains_key("min_core_speed_milli") && placement.get("min_core_speed_source").and_then(Value::as_str) == Some("project") {
        extra.insert("min_core_speed_source".into(), json!("project"));
    }
    if let Some(hard) = (!extra.contains_key("floor_hard"))
        .then(|| placement.get("floor_hard").and_then(Value::as_bool))
        .flatten()
    {
        extra.insert("floor_hard".to_owned(), json!(hard));
    }
    let strings = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array).map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    };
    let workdir = spec.get("workdir").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let env: BTreeMap<String, String> = spec
        .get("env")
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned()))).collect())
        .unwrap_or_default();
    Ok(JobRecord {
        job_id: r.get(1)?, project, repo, submitted_by: r.get::<_, Option<String>>(13)?.unwrap_or_default(),
        command: strings(spec.get("argv")), workdir, env, state: JobState::Unknown,
        min_cores: cores(min_milli), max_cores: cores(millicores), allocated_cores: 0,
        pin_host: placement.get("host").and_then(Value::as_str).map(str::to_owned), strict: strict.is_some(),
        exclude_hosts: strings(placement.get("exclude_hosts")), land_priority: r.get::<_, String>(5)? == "LAND",
        priority: spec.get("priority").and_then(Value::as_str).unwrap_or(crate::DEFAULT_JOB_PRIORITY).to_owned(),
        scratch_bytes: u64::try_from(r.get::<_, i64>(7)?).unwrap_or(0), assigned_host: None, current_attempt_id: None,
        attempt_count, exit_code: None, log_path: None,
        artifacts: strings(spec.get("artifacts")), created_ms: created, queued_ms: created, deadline_ms: None,
        timeout_secs: if wall >= PRIOR_NO_WALL_MS { 0 } else { u64::try_from(wall / 1000).unwrap_or(0) },
        requeue_count, reserved_cpus: Vec::new(), updated_ms: created, finished_ms: None, displaced_by: None,
        expected_wall_ms: None, revision: 1, extra,
    })
}


struct Tx<'c> {
    conn: &'c Connection,
    epoch: u64,
    domain_id: &'c str,
    now: i64,
    principals: &'c BTreeMap<String, Principal>,
    jobs: &'c BTreeMap<String, JobRecord>,
    nodes: &'c BTreeMap<String, NodeRecord>,
}

impl Tx<'_> {
    fn exec(&self, sql: &str, args: impl rusqlite::Params) -> Result<usize, FabError> {
        self.conn.execute(sql, args).map_err(|e| FabError::internal(format!("fab store write ({}): {e}", sql.split_whitespace().take(3).collect::<Vec<_>>().join(" "))))
    }

    /// Keep what `kind`'s own table has no column for (record_extras).
    fn keep(&self, kind: &str, id: &str, doc: &Value) -> Result<(), FabError> {
        self.exec("INSERT INTO record_extras VALUES (?,?,?) ON CONFLICT(kind, id) DO UPDATE SET doc=excluded.doc", params![kind, id, doc.to_string()])?;
        Ok(())
    }

    /// A principal or project that goes takes its document with it, and those of its grants, whose rows go too.
    fn forget(&self, kind: &str, id: &str) -> Result<(), FabError> {
        self.exec(&format!("DELETE FROM record_extras WHERE (kind=? AND id=?) OR (kind='grant' AND id IN (SELECT grant_id FROM grants WHERE {kind}_id=?))"),
            params![kind, id, id])?;
        Ok(())
    }

    fn principal(&self, change: Change<'_, Principal>) -> Result<(), FabError> {
        let (prev, p) = match change {
            Change::Gone(p) => {
                if p.domain_admin {
                    return Err(FabError::bad_request(format!("INVALID: a domain admin stays ({})", p.name)));
                }
                self.forget("principal", &p.name)?;
                for table in ["grants", "ssh_keys", "credentials", "principal_fleets"] {
                    self.exec(&format!("DELETE FROM {table} WHERE principal_id=?"), params![p.name])?;
                }
                return Ok(());
            }
            Change::Put(prev, p) => (prev, p),
        };
        let display = p.extra.get("display_name").and_then(Value::as_str).unwrap_or(&p.name);
        self.exec("INSERT INTO principals VALUES (?,?) ON CONFLICT(principal_id) DO UPDATE SET display_name=excluded.display_name",
            params![p.name, display])?;
        self.keep("principal", &p.name, &json!({"active": p.active, "created_ms": p.created_ms, "revoked": p.extra.get(REVOKED_KEY)}))?;
        if let (Some(fleet), Some(name)) = (p.extra.get("fleet").and_then(Value::as_str), p.extra.get("fleet_name").and_then(Value::as_str)) {
            self.exec("INSERT INTO principal_fleets VALUES (?,?,?) ON CONFLICT(principal_id) DO UPDATE SET fleet=excluded.fleet, name=excluded.name",
                params![p.name, fleet, name])?;
        }
        if p.domain_admin {
            self.exec("INSERT OR IGNORE INTO domain_admins VALUES (?)", params![p.name])?;
        } else {
            self.exec("DELETE FROM domain_admins WHERE principal_id=?", params![p.name])?;
        }
        for k in &p.keys {
            let was = prev.and_then(|o| o.keys.iter().find(|x| x.key_id == k.key_id));
            if was == Some(k) {
                continue;
            }
            self.exec("INSERT INTO ssh_keys VALUES (?,?,?,?,?) ON CONFLICT(key_id) DO UPDATE SET revoked_at=excluded.revoked_at",
                params![k.key_id, p.name, k.public_key_hex, secs(k.added_ms), k.revoked.then_some(self.now)])?;
        }
        for t in &p.tokens {
            let was = prev.and_then(|o| o.tokens.iter().find(|x| x.token_id == t.token_id));
            if was == Some(t) {
                continue;
            }
            self.exec("INSERT INTO credentials VALUES (?,?,?,?) ON CONFLICT(credential_id) DO UPDATE SET revoked_at=excluded.revoked_at",
                params![t.token_id, p.name, t.token_sha256, t.revoked.then_some(self.now)])?;
        }
        if let Some(old) = prev {
            for k in old.keys.iter().filter(|k| !p.keys.iter().any(|x| x.key_id == k.key_id)) {
                self.exec("DELETE FROM ssh_keys WHERE key_id=?", params![k.key_id])?;
            }
            for t in old.tokens.iter().filter(|t| !p.tokens.iter().any(|x| x.token_id == t.token_id)) {
                self.exec("DELETE FROM credentials WHERE credential_id=?", params![t.token_id])?;
            }
        }
        Ok(())
    }

    fn project(&self, change: Change<'_, Project>) -> Result<(), FabError> {
        match change {
            Change::Gone(p) => {
                self.forget("project", &p.name)?;
                for table in ["grants", "job_queue", "job_results", "source_tips", "project_configs", "agreements", "agreement_signers", "forge_credentials"] {
                    self.exec(&format!("DELETE FROM {table} WHERE project_id=?"), params![p.name])?;
                }
                self.exec("UPDATE projects SET display_name='deleted.' || project_id WHERE project_id=?", params![p.name])?;
            }
            Change::Put(prev, p) => {
                let display = p.extra.get("display_name").and_then(Value::as_str).unwrap_or(&p.name);
                self.exec(
                    "INSERT INTO projects VALUES (?,(SELECT team_id FROM teams LIMIT 1),?) ON CONFLICT(project_id) DO UPDATE SET display_name=excluded.display_name",
                    params![p.name, display],
                )?;
                self.keep("project", &p.name, &json!({"description": p.description, "created_ms": p.created_ms, ONBOARDED_KEY: p.extra.get(ONBOARDED_KEY), FORGOT_KEY: p.extra.get(FORGOT_KEY), FORMER_KEY: p.extra.get(FORMER_KEY)}))?;
                let revision = |x: &Project| x.extra.get(crate::kind_identity::PROJECT_CONFIG_REVISION_KEY).and_then(Value::as_u64);
                if let (Some(rev), Some(doc)) = (revision(p), p.extra.get(crate::kind_identity::PROJECT_CONFIG_KEY)) {
                    if prev.and_then(revision) != Some(rev) {
                        let (bytes, hash) = crate::kind_identity::project_config_row(doc)?;
                        self.exec("INSERT INTO project_configs VALUES (?,?,?,?,?)", params![p.name, rev as i64, bytes, hash, self.now])?;
                    }
                }
            }
        }
        Ok(())
    }

    fn repo(&self, change: Change<'_, Repo>) -> Result<(), FabError> {
        match change {
            Change::Gone(r) => Err(FabError::bad_request(format!(
                "the fab store keeps every repo ({}/{}): a repo goes with its project", r.project, r.name
            ))),
            Change::Put(_, r) => {
                let display = r.extra.get("display_name").and_then(Value::as_str).unwrap_or(&r.name);
                self.exec("INSERT INTO repos VALUES (?,?,?) ON CONFLICT(project_id, repo_id) DO UPDATE SET display_name=excluded.display_name",
                    params![r.project, r.name, display])?;
                self.keep("repo", &format!("{}/{}", r.project, r.name), &json!({"default_branch": r.default_branch, "created_ms": r.created_ms, "origin": r.extra.get(crate::project_config::REPO_ORIGIN_KEY)}))
            }
        }
    }

    fn grant(&self, change: Change<'_, Grant>) -> Result<(), FabError> {
        match change {
            Change::Gone(g) => {
                self.exec("UPDATE grants SET revoked_at=COALESCE(revoked_at, ?) WHERE grant_id=?", params![self.now, g.id])?;
            }
            Change::Put(None, g) => {
                let project = g.project.as_deref().ok_or_else(|| FabError::bad_request(format!(
                    "grant {} names no project; fab grants are project-scoped (a domain admin needs none)", g.id
                )))?;
                if !self.principals.contains_key(&g.principal) {
                    return Err(FabError::new(ErrorCode::Forbidden, format!("DENIED: no principal '{}' here to grant to", g.principal)));
                }
                let has = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> Result<bool, FabError> {
                    self.conn.query_row(sql, args, |r| r.get(0)).map_err(sql_err("read the grant's project and repo"))
                };
                if !has("SELECT EXISTS(SELECT 1 FROM projects WHERE project_id=?)", &[&project])? {
                    return Err(FabError::new(ErrorCode::Forbidden, format!("DENIED: no project '{project}' here to grant on")));
                }
                if let Some(repo) = g.repo.as_deref() {
                    if !has("SELECT EXISTS(SELECT 1 FROM repos WHERE project_id=? AND repo_id=?)", &[&project, &repo])? {
                        return Err(FabError::new(ErrorCode::Forbidden, format!("DENIED: project '{project}' has no repo '{repo}' to grant on")));
                    }
                }
                self.exec("INSERT INTO grants VALUES (?,?,?,?,?,1,?)",
                    params![g.id, g.principal, project, g.repo, g.capability, g.revoked.then_some(self.now)])?;
                self.keep("grant", &g.id, &json!({"shared": g.shared, "granted_by": g.granted_by, "created_ms": g.created_ms}))?;
            }
            Change::Put(Some(_), g) => {
                self.exec(
                    "UPDATE grants SET capability=?, repo_id=?, revision=revision+1,
                     revoked_at=CASE WHEN ? THEN COALESCE(revoked_at, ?) ELSE NULL END WHERE grant_id=?",
                    params![g.capability, g.repo, g.revoked, self.now, g.id],
                )?;
            }
        }
        Ok(())
    }

    fn node(&self, change: Change<'_, NodeRecord>) -> Result<(), FabError> {
        match change {
            Change::Gone(n) => {
                let (executor, host, ..) = node_persisted_row(n, self.now);
                self.exec("DELETE FROM nodes WHERE executor_id=? AND node_id=?", params![executor, host])?;
                self.exec("DELETE FROM record_extras WHERE kind=? AND id=?", params![NODE_TOOLS, n.host])?;
            }
            Change::Put(prev, n) => {
                if prev.map_or(n.extra.contains_key(crate::probe::TOOLS_READ), |p| tools_asked_since(p, n)) {
                    self.keep(NODE_TOOLS, &n.host, &crate::probe::kept_tools(n))?;
                }                let now = node_persisted_row(n, self.now);
                let refused = crate::probe::unreachable(n);
                if let Some(old) = prev.filter(|p| crate::probe::unreachable(p) && (!refused || p.executor != n.executor)) {
                    let (executor, host, ..) = node_persisted_row(old, self.now);
                    self.exec("DELETE FROM node_probe_refusals WHERE executor_id=? AND node_id=?", params![executor, host])?;
                }
                self.exec(
                    "INSERT INTO nodes (executor_id, node_id, boot_id, fence, observed_at, down_at) VALUES (?,?,?,?,?,?)
                     ON CONFLICT(executor_id, node_id) DO UPDATE SET
                     boot_id=CASE WHEN excluded.boot_id='' THEN nodes.boot_id ELSE excluded.boot_id END,
                     fence=MAX(nodes.fence, excluded.fence), observed_at=excluded.observed_at, down_at=excluded.down_at",
                    params![now.0, now.1, now.2, now.3, now.4, now.5],
                )?;
                if refused {
                    self.exec("INSERT INTO node_probe_refusals (executor_id, node_id) VALUES (?, ?) ON CONFLICT DO NOTHING",
                        params![now.0, now.1])?;
                }
            }
        }
        Ok(())
    }

    fn lease(&self, change: Change<'_, StateLease>) -> Result<(), FabError> {
        match change {
            Change::Gone(l) => {
                self.exec("UPDATE state_leases SET holder=NULL, expires_at=NULL WHERE name=?", params![l.key])?;
            }
            Change::Put(_, l) => {
                let (holder, expires) = if l.active { (Some(l.owner.as_str()), Some(secs(l.expires_ms))) } else { (None, None) };
                self.exec(
                    "INSERT INTO state_leases VALUES (?,?,?,?,?,?) ON CONFLICT(name) DO UPDATE SET fence=MAX(state_leases.fence, excluded.fence),
                     holder=excluded.holder, project_id=excluded.project_id, expires_at=excluded.expires_at, acquired_at=excluded.acquired_at",
                    params![l.key, l.fence_epoch.max(1) as i64, holder, l.extra.get("project").and_then(Value::as_str), expires, secs(l.acquired_ms)],
                )?;
            }
        }
        Ok(())
    }

    /// One node's rows after its hold or bookings changed: the hold in force in node_holds, else the first booking; in node_displaced the booking under a hold, else the one a higher booking displaced (server.py _displace).
    fn holds(&self, host: &str, executor: &str, was: NodeRows<'_>, now: NodeRows<'_>) -> Result<(), FabError> {
        let in_force = match (now.hold, now.bookings.first()) {
            (Some(h), _) => Some((stored_hold_row(h), None)),
            (None, Some(b)) => Some((stored_book(b, self.principals), b.expires_ms)).map(|((reason, book), until)| ((reason, secs(until)), Some(book))),
            (None, None) => None,
        };
        match in_force {
            None => {
                self.exec("DELETE FROM node_holds WHERE executor_id=? AND node_id=?", params![executor, host])?;
            }
            Some(((reason, until), book)) => {
                let book = book.map(|b| String::from_utf8_lossy(&canon_encode(&b)).into_owned());
                self.exec(
                    "INSERT INTO node_holds (executor_id, node_id, until, reason, book) VALUES (?,?,?,?,?)
                     ON CONFLICT(executor_id, node_id) DO UPDATE SET until=excluded.until, reason=excluded.reason, book=excluded.book
                     WHERE node_holds.until IS NOT excluded.until OR node_holds.reason IS NOT excluded.reason OR node_holds.book IS NOT excluded.book",
                    params![executor, host, until, reason, book],
                )?;
            }
        }
        match now.under() {
            Some(b) => {
                let (reason, book) = stored_book(b, self.principals);
                self.exec(
                    "INSERT INTO node_displaced (executor_id, node_id, until, reason, book) VALUES (?,?,?,?,?)
                     ON CONFLICT(executor_id, node_id) DO UPDATE SET until=excluded.until, reason=excluded.reason, book=excluded.book
                     WHERE node_displaced.until IS NOT excluded.until OR node_displaced.reason IS NOT excluded.reason OR node_displaced.book IS NOT excluded.book",
                    params![executor, host, secs(b.expires_ms), reason, String::from_utf8_lossy(&canon_encode(&book)).into_owned()],
                )?;
            }
            None if was.under().is_some() => {
                self.exec("DELETE FROM node_displaced WHERE executor_id=? AND node_id=?", params![executor, host])?;
            }
            None => {}
        }
        let more = now.more();
        if was.more() != more {
            self.exec("DELETE FROM node_more_bookings WHERE executor_id=? AND node_id=?", params![executor, host])?;
            for (seq, (displaced, b)) in (0i64..).zip(more) {
                let (reason, book) = stored_book(b, self.principals);
                self.exec("INSERT INTO node_more_bookings (executor_id, node_id, seq, displaced, until, reason, book) VALUES (?,?,?,?,?,?,?)",
                    params![executor, host, seq, displaced, secs(b.expires_ms), reason, String::from_utf8_lossy(&canon_encode(&book)).into_owned()])?;
            }
        }
        Ok(())
    }

    /// One node's RED hold after it changed (node_red_holds).
    fn red_hold(&self, host: &str, executor: &str, now: Option<&NodeHold>) -> Result<(), FabError> {
        match now {
            Some(h) => {
                let (reason, until) = stored_hold_row(h);
                self.exec("INSERT OR REPLACE INTO node_red_holds (executor_id, node_id, until, reason) VALUES (?,?,?,?)", params![executor, host, until, reason])?;
            }
            None => { self.exec("DELETE FROM node_red_holds WHERE executor_id=? AND node_id=?", params![executor, host])?; }
        }
        Ok(())
    }

    /// One node's plain holds under its node_holds one, after they changed (node_under_holds).
    fn under_holds(&self, host: &str, executor: &str, now: &[NodeHold]) -> Result<(), FabError> {
        self.exec("DELETE FROM node_under_holds WHERE executor_id=? AND node_id=?", params![executor, host])?;
        for (place, h) in now.iter().enumerate() {
            let (reason, until) = stored_hold_row(h);
            self.exec("INSERT INTO node_under_holds (executor_id, node_id, place, until, reason) VALUES (?,?,?,?,?)", params![executor, host, place as i64, until, reason])?;
        }
        Ok(())
    }

    fn walls(&self, gone: &[u64], new: &[(u64, &WallSample)]) -> Result<(), FabError> {
        let int = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        for seq in gone { self.exec("DELETE FROM current_wall_samples WHERE seq=?", params![int(*seq)])?; }
        for (seq, s) in new {
            self.exec("INSERT INTO current_wall_samples (seq, host, project, repo, kind, actual_ms, expected_ms, finished_ms, family, cores, used_cores, memory_bytes) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
                params![int(*seq), s.host, s.project, s.repo, s.kind, int(s.actual_ms.max(1)), s.expected_ms.filter(|&e| e > 0).map(int), int(s.finished_ms),
                    s.family, s.cores.filter(|&c| c > 0).map(i64::from), s.used_cores.filter(|u| u.is_finite() && *u >= 0.0),
                    s.memory_bytes.filter(|&b| b > 0).map(int)])?;
        }
        Ok(())
    }

    /// One keyed write's answer, in place of an older one under its key, then the bounds; the count of receipts left.
    fn keep_receipt(&self, r: &Receipt, bounds: ReceiptBounds, held: u64) -> Result<u64, FabError> {
        let replaced = self.exec("DELETE FROM current_receipts WHERE principal=? AND op=? AND key=?", params![r.principal, r.op, r.key])? as u64;
        self.exec("INSERT INTO current_receipts (principal, op, key, payload_hash, created_ms, response) VALUES (?,?,?,?,?,?)",
            params![r.principal, r.op, r.key, r.payload_hash, i64::try_from(r.created_ms).unwrap_or(i64::MAX), r.response.to_string()])?;
        bounds.prune(self.conn, held.saturating_sub(replaced).saturating_add(1)).map_err(sql_err("prune current_receipts"))
    }

    fn book_end(&self, executor: &str, end: &BookingEndRecord) -> Result<(), FabError> {
        let holder = holder_name(&end.holder, self.principals);
        let holder = if holder.is_empty() { "unnamed booking".to_owned() } else { holder };
        let by: String = holder_name(&end.by, self.principals).chars().take(200).collect();
        let mut book = end.book.clone();
        if let Some(h) = book.get("holder").and_then(Value::as_str).map(|h| holder_name(h, self.principals)) {
            book["holder"] = json!(h);
        }
        self.exec(
            "INSERT INTO node_book_ends (executor_id, node_id, book_id, holder, ended_at, ended_by, why, rule, book, notice)
             VALUES (?,?,?,?,?,?,?,?,?,?)",
            params![executor, end.node, end.book_id, holder, i64::try_from(end.ended_at).unwrap_or(i64::MAX), by, end.why, end.rule,
                String::from_utf8_lossy(&canon_encode(&book)).into_owned(), end.notice],
        )?;
        Ok(())
    }

    fn upsert_job_queue(&self, j: &JobRecord, last_reason: Option<&str>) -> Result<(), FabError> {
        // Update in place before falling back to INSERT so AUTOINCREMENT on `job_queue.seq`
        // does not churn `sqlite_sequence` on every placement-reason refresh.
        let updated = self.exec(
            "UPDATE job_queue SET last_reason=?1 WHERE project_id=?2 AND job_id=?3",
            params![last_reason, j.project, j.job_id],
        )?;
        if updated == 0 {
            self.exec(
                "INSERT INTO job_queue (project_id, job_id, not_before, tries, last_reason) VALUES (?,?,?,?,?)",
                params![j.project, j.job_id, self.now, j.requeue_count as i64, last_reason],
            )?;
        }
        Ok(())
    }

    fn job(&self, change: Change<'_, JobRecord>, cancelled: &mut Vec<JobRecord>) -> Result<(), FabError> {
        let (prev, job) = match change {
            Change::Gone(j) => {
                return Err(FabError::internal(format!("the fab store keeps every job, and job {} left the snapshot", j.job_id)));
            }
            Change::Put(None, j) => {
                self.insert_job(j)?;
                if j.state == JobState::Accepted {
                    return Ok(());
                }
                (None, j)
            }
            Change::Put(Some(old), j) => {
                match job_write_plan(old, j) {
                    JobWritePlan::Skip => return Ok(()),
                    JobWritePlan::QueueReasonOnly => {
                        return self.upsert_job_queue(j, j.extra.get("last_reason").and_then(Value::as_str));
                    }
                    JobWritePlan::Full => {}
                }
                if let Some(raise) = j.extra.get("wall_raise").filter(|r| Some(*r) != old.extra.get("wall_raise")) {
                    self.exec("UPDATE jobs SET wall_ms=? WHERE project_id=? AND job_id=?", params![raise["wall_ms"].as_i64(), j.project, j.job_id])?;
                    self.receipt(j, "WALL_RAISED", raise)?;
                }
                if let Some(request) = j.extra.get("cancel_request").filter(|req| Some(*req) != old.extra.get("cancel_request")) {
                    let receipt = self.cancel_receipt(j, old.state, request)?;
                    let mut recorded = j.clone();
                    recorded.extra.get_mut("cancel_request").unwrap()["receipt"] = json!(receipt);
                    self.settle_job(Some(old), &recorded)?;
                    cancelled.push(recorded);
                    return Ok(());
                }
                (Some(old), j)
            }
        };
        self.settle_job(prev, job)
    }

    fn insert_job(&self, j: &JobRecord) -> Result<(), FabError> {
        let spec = prior_spec(j)?;
        let encoded = canon_encode(&spec);
        let kind = spec["kind"].as_str().unwrap_or("TEST").to_owned();
        let res = &spec["resources"];
        let op_id = new_id("op")?;
        let payload_hash = sha256_raw(&canon_encode(&json!({"verb": "job.submit", "project": j.project, "repo": j.repo, "job": j.job_id, "argv": j.command})));
        let created = secs(j.created_ms);
        self.exec(
            "INSERT INTO operations (project_id, op_id, principal_id, repo_id, key_namespace, idempotency_key, verb, hash_version,
             payload_hash, writer_epoch, state, revision, created_at) VALUES (?,?,?,?,?,?,'job.submit',?,?,?,'ACCEPTED',1,?)",
            params![j.project, op_id, j.submitted_by, j.repo, PRIOR_KEY_NAMESPACE, j.job_id, PRIOR_HASH_VERSION, payload_hash, self.epoch as i64, created],
        )?;
        let agreement = (kind == "LAND").then(|| canon_encode(&json!({"none": "land.agreement asks for none"})));
        let artifact = format!("{}:{}", spec["tip"].as_str().unwrap_or(""), spec["tree"].as_str().unwrap_or(""));
        self.exec(
            "INSERT INTO jobs (project_id, job_id, op_id, repo_id, state, revision, kind, cpu_millicores, memory_bytes, scratch_bytes,
             wall_ms, placement_requirement, agreement_ref, artifact_hash) VALUES (?,?,?,?,'ACCEPTED',1,?,?,?,?,?,?,?,?)",
            params![j.project, j.job_id, op_id, j.repo, kind, res["cpu_millicores"].as_i64(), res["memory_bytes"].as_i64(),
                res["scratch_bytes"].as_i64(), res["wall_ms"].as_i64().filter(|w| *w > 0).unwrap_or(PRIOR_NO_WALL_MS),
                canon_encode(&spec["placement"]), agreement, artifact.into_bytes()],
        )?;
        self.exec("INSERT INTO job_specs VALUES (?,?,?,'current',0,?)", params![j.project, j.job_id, encoded, created])?;
        if j.state == JobState::Accepted || kind == "LAND" {
            self.exec(
                "INSERT INTO job_queue (project_id, job_id, not_before, tries, last_reason) VALUES (?,?,?,?,?)",
                params![j.project, j.job_id, created, j.requeue_count as i64, j.extra.get("last_reason").and_then(Value::as_str)],
            )?;
            if kind == "LAND" {
                let seq = self.conn.last_insert_rowid();
                self.exec("UPDATE jobs SET land_order=? WHERE project_id=? AND job_id=?", params![seq, j.project, j.job_id])?;
            }
        }
        self.receipt(j, "ACCEPTED", &json!({"job_id": j.job_id, "policy_version": "current", "config_revision": 0}))
    }

    fn cancel_receipt(&self, j: &JobRecord, was: JobState, request: &Value) -> Result<String, FabError> {
        let op_id = new_id("op")?;
        let mut body = json!({"verb": "job.cancel", "project": j.project, "repo": j.repo, "job": j.job_id});
        if !request["generation"].is_null() { body["generation"] = request["generation"].clone(); }
        let hash = sha256_raw(&canon_encode(&body));
        let spent: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE project_id=? AND principal_id=? AND key_namespace='fab.job.cancel/1' AND idempotency_key=?)",
            params![j.project, request["actor"].as_str(), request["key"].as_str()], |r| r.get(0)).map_err(sql_err("read the cancel key"))?;
        if spent { return Err(FabError::payload_conflict("cancel key reused for a different job")); }
        self.exec(
            "INSERT INTO operations (project_id, op_id, principal_id, repo_id, key_namespace, idempotency_key, verb, hash_version,
             payload_hash, writer_epoch, state, revision, created_at) VALUES (?,?,?,?,'fab.job.cancel/1',?,'job.cancel',?,?,?,?,1,?)",
            params![j.project, op_id, request["actor"].as_str(), j.repo, request["key"].as_str(), PRIOR_HASH_VERSION, hash,
                self.epoch as i64, word_of(was), self.now],
        )?;
        if j.state == JobState::CancelRequested {
            let mut detail = request["detail"].clone();
            if let Some(fields) = detail.as_object_mut() { fields.remove("was"); }
            detail["cancel_op"] = json!(op_id);
            self.receipt(j, "CANCEL_REQUESTED", &detail)?;
        }
        self.op_receipt(j, Some(&op_id), &word_of(j.state), &request["detail"])
    }

    fn receipt(&self, j: &JobRecord, outcome: &str, detail: &Value) -> Result<(), FabError> {
        self.op_receipt(j, None, outcome, detail).map(|_| ())
    }

    fn op_receipt(&self, j: &JobRecord, cancel_op: Option<&str>, outcome: &str, detail: &Value) -> Result<String, FabError> {
        let project = &j.project;
        let (op_id, verb, namespace, key, hash, no): (String, String, String, String, Vec<u8>, i64) = self.conn.query_row(
            "SELECT o.op_id,o.verb,o.key_namespace,o.idempotency_key,o.payload_hash,
             (SELECT COALESCE(MAX(receipt_no),0)+1 FROM receipts WHERE project_id=o.project_id AND op_id=o.op_id)
             FROM jobs j JOIN operations o ON o.project_id=j.project_id AND o.op_id=COALESCE(?3,j.op_id)
             WHERE j.project_id=?1 AND j.job_id=?2",
            params![project, j.job_id, cancel_op], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        ).map_err(sql_err("read the receipt's operation"))?;
        self.exec("UPDATE commit_counter SET seq = seq + 1", [])?;
        let seq: i64 = self.conn.query_row("SELECT seq FROM commit_counter", [], |r| r.get(0)).map_err(sql_err("read the commit counter"))?;
        let receipt_id = new_id("rcpt")?;
        let body = json!({"v": 1, "receipt_id": receipt_id, "receipt_no": no, "domain_id": self.domain_id, "project_id": project,
            "op_id": op_id, "verb": verb, "key_namespace": namespace, "key": key, "hash_version": PRIOR_HASH_VERSION,
            "payload_hash": hex_encode(&hash), "writer_epoch": self.epoch, "commit_seq": seq, "outcome": outcome,
            "detail": detail, "at": self.now});
        let encoded = canon_encode(&body);
        self.exec("INSERT INTO receipts VALUES (?,?,?,?,?,?)", params![project, op_id, no, receipt_id, outcome, encoded])?;
        let previous: Vec<u8> = self.conn
            .query_row("SELECT event_hash FROM audit_outbox ORDER BY seq DESC LIMIT 1", [], |r| r.get(0))
            .optional()
            .map_err(sql_err("read the audit head"))?
            .unwrap_or_else(|| vec![0; 32]);
        let event = sha256_raw(&[previous.as_slice(), encoded.as_slice()].concat());
        self.exec(
            "INSERT INTO audit_outbox (event_id, project_id, op_id, receipt_no, event_type, canonical_event, previous_hash, event_hash)
             VALUES (?,?,?,?,?,?,?,?)",
            params![new_id("evt")?, project, op_id, no, outcome, encoded, previous, event],
        )?;
        String::from_utf8(encoded).map_err(|e| FabError::internal(format!("receipt encoding: {e}")))
    }

    fn settle_job(&self, old: Option<&JobRecord>, j: &JobRecord) -> Result<(), FabError> {
        let jobs_row_changed = old.is_none_or(|o| o.state != j.state || o.assigned_host != j.assigned_host || o.revision != j.revision);
        if jobs_row_changed {
            let state = word_of(j.state);
            let needs_node = !matches!(j.state, JobState::Accepted | JobState::CancelRequested | JobState::Cancelled | JobState::Failed);
            let node = j.assigned_host.clone().or_else(|| needs_node.then(|| UNPLACED_NODE.to_owned()));
            let fence: Option<i64> = match &node {
                None => None,
                Some(n) => Some(self.conn
                    .query_row(
                        "SELECT COALESCE((SELECT node_fence FROM jobs WHERE project_id=? AND job_id=? AND selected_node_id=?),
                         (SELECT MAX(fence) FROM nodes WHERE node_id=?), 1)",
                        params![j.project, j.job_id, n, n],
                        |r| r.get(0),
                    )
                    .map_err(sql_err("read the node fence"))?),
            };
            self.exec("UPDATE jobs SET state=?, revision=revision+1, selected_node_id=?, node_fence=? WHERE project_id=? AND job_id=?",
                params![state, node, fence, j.project, j.job_id])?;
        }
        if j.state == JobState::Accepted {
            let lr = j.extra.get("last_reason").and_then(Value::as_str);
            if old.is_none_or(|o| o.state != JobState::Accepted || o.extra.get("last_reason").and_then(Value::as_str) != lr) {
                self.upsert_job_queue(j, lr)?;
            }
        } else if old.is_none_or(|o| o.state != j.state) {
            self.exec("DELETE FROM job_queue WHERE project_id=? AND job_id=?", params![j.project, j.job_id])?;
        }
        if matches!(j.state, JobState::Succeeded | JobState::Failed | JobState::Cancelled) {
            self.exec(
                "INSERT INTO job_results (project_id, job_id, exit_code, reason, log_ref, log_bytes, finished_at) VALUES (?,?,?,?,?,NULL,?)
                 ON CONFLICT(project_id, job_id) DO UPDATE SET exit_code=excluded.exit_code, reason=excluded.reason,
                 log_ref=excluded.log_ref, finished_at=excluded.finished_at
                 WHERE job_results.exit_code IS NOT excluded.exit_code
                    OR job_results.reason IS NOT excluded.reason
                    OR job_results.log_ref IS NOT excluded.log_ref
                    OR job_results.finished_at IS NOT excluded.finished_at",
                params![j.project, j.job_id, j.exit_code, j.extra.get("reason").and_then(Value::as_str), j.log_path,
                    j.finished_ms.map_or(self.now, secs)],
            )?;
        }
        Self::write_job_spec_record(self.conn, j)?;
        Ok(())
    }

    fn write_job_spec_record(conn: &Connection, j: &JobRecord) -> Result<usize, FabError> {
        let stored: Vec<u8> = conn
            .query_row("SELECT spec FROM job_specs WHERE project_id=? AND job_id=?", params![j.project, j.job_id], |r| r.get(0))
            .map_err(sql_err("read the job spec"))?;
        let mut spec: Value = serde_json::from_slice(&stored).map_err(|e| FabError::internal(format!("job {} spec: {e}", j.job_id)))?;
        spec[CURRENT_SPEC_KEY] = serde_json::to_value(j)?;
        let encoded = canon_encode(&spec);
        if encoded != stored {
            return conn
                .execute("UPDATE job_specs SET spec=? WHERE project_id=? AND job_id=?", params![encoded, j.project, j.job_id])
                .map_err(sql_err("update the job spec"));
        }
        Ok(0)
    }

    fn attempt_project(&self, att: &AttemptRecord) -> Result<Option<String>, FabError> {
        if let Some(job) = self.jobs.get(&att.job_id) {
            return Ok(Some(job.project.clone()));
        }
        if let Some(p) = self.conn
            .query_row(
                "SELECT p.project_id FROM projects p CROSS JOIN jobs j WHERE j.project_id=p.project_id AND j.job_id=?1 LIMIT 1",
                params![att.job_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(sql_err("read the attempt job project"))?
        {
            return Ok(Some(p));
        }
        Ok(att.extra
            .get("project")
            .or_else(|| att.extra.get("project_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned))
    }

    fn attempt(&self, change: Change<'_, AttemptRecord>) -> Result<(), FabError> {
        let (prev, att) = match change {
            Change::Gone(att) => {
                if let Some(project_id) = self.attempt_project(att)? {
                    self.exec(
                        "DELETE FROM attempts WHERE project_id=? AND job_id=? AND attempt_id=?",
                        params![project_id, att.job_id, att.attempt_id],
                    )?;
                } else {
                    self.exec("DELETE FROM attempts WHERE job_id=? AND attempt_id=?", params![att.job_id, att.attempt_id])?;
                }
                return Ok(());
            }
            Change::Put(prev, att) => (prev, att),
        };
        let project_id = self.attempt_project(att)?
            .ok_or_else(|| FabError::internal(format!("attempt {} names unknown job {}", att.attempt_id, att.job_id)))?;
        let effect_key = match att
            .extra
            .get("effect_key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| prev.and_then(|o| o.extra.get("effect_key")).and_then(Value::as_str).filter(|s| !s.is_empty()))
            .or_else(|| {
                self.jobs
                    .get(&att.job_id)
                    .and_then(|j| j.extra.get("prior_effect_key"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            }) {
            Some(ek) => ek.to_owned(),
            None => self.conn
                .query_row(
                    "SELECT COALESCE(
                         (SELECT effect_key FROM attempts WHERE project_id=? AND job_id=? AND attempt_id=? LIMIT 1),
                         (SELECT effect_key FROM effects WHERE project_id=? AND job_id=? AND executor_id NOT IN ('forge','forge-land') ORDER BY effect_key LIMIT 1)
                     )",
                    params![project_id, att.job_id, att.attempt_id, project_id, att.job_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .map_err(sql_err("read the attempt effect key"))?
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| prior_effect_key_for(self.domain_id, &att.job_id)),
        };
        let node_id = if !att.host.is_empty() {
            att.host.clone()
        } else {
            self.jobs
                .get(&att.job_id)
                .and_then(|j| j.assigned_host.clone())
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| UNPLACED_NODE.to_owned())
        };
        let executor_id = att
            .extra
            .get("contention")
            .and_then(|c| c.get("executor"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| att.extra.get("executor").and_then(Value::as_str).filter(|s| !s.is_empty()))
            .or_else(|| {
                self.jobs
                    .get(&att.job_id)
                    .and_then(|j| j.extra.get("executor"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| self.nodes.get(&node_id).and_then(|n| n.executor.as_deref()).filter(|s| !s.is_empty()))
            .unwrap_or(if node_id == "local" { "local" } else { "nodes" });
        let eff_state = match att.state {
            JobState::Cancelled if self.jobs.get(&att.job_id).is_some_and(|j| !j.state.is_terminal()) => "NOT_STARTED",
            JobState::Succeeded | JobState::Failed | JobState::Cancelled => "DONE",
            _ => "STARTED",
        };
        let payload_hash = sha256_raw(&canon_encode(&json!({
            "project": project_id, "job": att.job_id, "effect_key": effect_key, "executor": executor_id,
        })));
        self.exec(
            "INSERT INTO effects (project_id, job_id, effect_key, payload_hash, executor_id, state, result_ref)
             VALUES (?,?,?,?,?,?,NULL)
             ON CONFLICT(project_id, job_id, effect_key) DO UPDATE SET state=excluded.state
             WHERE effects.state IS NOT excluded.state",
            params![project_id, att.job_id, effect_key, payload_hash, executor_id, eff_state],
        )?;
        let fence = match att.extra.get("fence").and_then(Value::as_i64).filter(|&f| f > 0) {
            Some(f) => f,
            None => self.conn
                .query_row(
                    "SELECT COALESCE(MAX(fence),0)+1 FROM attempts WHERE project_id=? AND job_id=? AND effect_key=? AND attempt_id<>?",
                    params![project_id, att.job_id, effect_key, att.attempt_id],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(sql_err("read the attempt fence"))?
                .max(i64::from(att.attempt_num)),
        };
        let node_fence: i64 = match att.extra.get("node_fence").and_then(Value::as_i64).filter(|&f| f > 0) {
            Some(f) => f,
            None => self.conn
                .query_row(
                    "SELECT COALESCE(
                         (SELECT node_fence FROM attempts WHERE project_id=? AND job_id=? AND effect_key=? AND attempt_id=?),
                         (SELECT node_fence FROM jobs WHERE project_id=? AND job_id=? AND selected_node_id=?),
                         (SELECT MAX(fence) FROM nodes WHERE node_id=?),
                         1
                     )",
                    params![project_id, att.job_id, effect_key, att.attempt_id, project_id, att.job_id, node_id, node_id],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(sql_err("read the attempt node fence"))?
                .max(1),
        };
        let lease_until = att
            .extra
            .get("lease_until")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| att.finished_ms.map_or_else(|| self.now.saturating_add(300), secs));
        let sql_state = prior_attempt_state(att.state);
        let report_bytes = canon_encode(&prior_attempt_report(att)?);
        self.exec(
            "INSERT INTO attempts (project_id, job_id, effect_key, attempt_id, fence, node_id, node_fence, lease_until, state, executor_report)
             VALUES (?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(project_id, job_id, effect_key, attempt_id) DO UPDATE SET
               node_id=excluded.node_id,
               node_fence=excluded.node_fence,
               lease_until=excluded.lease_until,
               state=excluded.state,
               executor_report=excluded.executor_report
             WHERE attempts.node_id IS NOT excluded.node_id
                OR attempts.node_fence IS NOT excluded.node_fence
                OR attempts.lease_until IS NOT excluded.lease_until
                OR attempts.state IS NOT excluded.state
                OR attempts.executor_report IS NOT excluded.executor_report",
            params![project_id, att.job_id, effect_key, att.attempt_id, fence, node_id, node_fence, lease_until, sql_state, report_bytes],
        )?;
        Ok(())
    }
}

fn prior_attempt_report(att: &AttemptRecord) -> Result<Value, FabError> {
    let mut report = Map::new();
    for (k, v) in &att.extra {
        if matches!(k.as_str(), "project" | "project_id" | "effect_key" | "fence" | "node_fence" | "lease_until" | CURRENT_SPEC_KEY) {
            continue;
        }
        report.insert(k.clone(), v.clone());
    }
    if att.cores > 0 {
        report.insert("grant".to_owned(), json!(att.cores));
        if let Some(placed) = att.extra.get("placed_cores").and_then(Value::as_u64).filter(|&c| c > 0) {
            report.insert("granted".to_owned(), json!(placed));
        } else {
            report.entry("granted".to_owned()).or_insert_with(|| json!(att.cores));
        }
    }
    report.insert(CURRENT_SPEC_KEY.to_owned(), serde_json::to_value(att)?);
    Ok(Value::Object(report))
}

fn prior_spec(j: &JobRecord) -> Result<Value, FabError> {
    let x = &j.extra;
    let kind = crate::kind_identity::prior_verb(x, j.land_priority);
    let memory = ["memory_ask_bytes", "memory_need_bytes", "memory_bytes"]
        .iter()
        .find_map(|k| x.get(*k).and_then(Value::as_i64).filter(|m| *m > 0))
        .unwrap_or(CURRENT_DEFAULT_MEMORY_BYTES);
    let max_milli = i64::from(j.max_cores.max(1)) * 1000;
    let mut resources = json!({"cpu_millicores": max_milli, "memory_bytes": memory, "scratch_bytes": j.scratch_bytes as i64,
        "wall_ms": x.get("resources").and_then(|r| r.get("wall_ms")).and_then(Value::as_u64).unwrap_or_else(|| j.timeout_secs.saturating_mul(1000)) as i64});
    let min_milli = i64::from(j.min_cores.max(1)) * 1000;
    if min_milli < max_milli {
        resources["cpu_min_millicores"] = json!(min_milli);
    }
    let executor = x.get("executor").and_then(Value::as_str);
    let mut placement = json!({"executor": executor, "host": j.pin_host, "role": null,
        "requires": x.get("requires").cloned().unwrap_or_else(|| json!([]))});
    if !j.exclude_hosts.is_empty() {
        placement["exclude_hosts"] = json!(j.exclude_hosts);
    }
    if j.strict {
        placement["strict"] = json!(x.get("strict_reason").and_then(Value::as_str).unwrap_or("strict placement"));
    }
    if crate::gate_calm::asks_quiet(x) {
        placement["quiet"] = json!(true);
    }
    let flag = |k: &str| x.get(k).and_then(Value::as_bool).unwrap_or(false);
    let or = |k: &str, d: Value| x.get(k).filter(|v| !v.is_null()).cloned().unwrap_or(d);
    let mut spec = json!({"v": 1, "repo_id": j.repo, "suite": or("suite", Value::Null), "isolated_home": flag("isolated_home"),
        "scratch_explicit": flag("scratch_explicit"), "land": or("land", Value::Null), "compiler_use": or("compiler_use", json!("none")),
        "artifacts": if !j.artifacts.is_empty() { json!(j.artifacts) } else { or("artifacts", json!([])) }, "input": or("input", Value::Null), "threads_max": or("threads_max", Value::Null),
        "python": or("python", Value::Null), "setup": or("setup", Value::Null), "compile_cache": or("compile_cache", json!("off")),
        "docker": flag("docker"), "user_manager": flag("user_manager"), "unsandboxed": flag("unsandboxed"), "userns": flag("userns"),
        "isolated_network": or("isolated_network", Value::Null),
        "argv": j.command, "kind": kind, "tip": x.get("tip").cloned().unwrap_or(Value::Null),
        "tree": x.get("tree").or_else(|| x.get("verified_tree")).cloned().unwrap_or(Value::Null),
        "executor": executor.unwrap_or("local"), "resources": resources, "placement": placement, "priority": j.priority,
        "agreement_ref": null, CURRENT_SPEC_KEY: serde_json::to_value(j)?});
    if let Some(state_home) = x.get(PRIOR_STATE_HOME_KEY) {
        spec["state"] = state_home.clone();
    }
    Ok(spec)
}

impl FabStore for SqliteStore {
    fn writer_epoch(&self) -> u64 {
        self.held_epoch
    }

    fn writer_instance(&self) -> &str {
        &self.held_instance
    }

    fn snapshot(&self) -> &StoreSnapshot {
        &self.snapshot
    }

    fn snapshot_mut(&mut self) -> &mut StoreSnapshot {
        &mut self.snapshot
    }

    fn job_beyond_snapshot(&self, job_id: &str) -> Result<Option<StoreSnapshot>, FabError> {
        load_job(&self.conn, &self.root, job_id).map_err(sql_err("read a job beyond the load window"))
    }

    fn finished_db(&self) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        Some((std::path::PathBuf::from(self.conn.path()?), self.root.clone()))
    }

    fn read_back_job(&self, job_id: &str) -> Result<Option<JobRecord>, FabError> {
        Ok(load_job(&self.conn, &self.root, job_id)
            .map_err(sql_err("durable read-back of job record"))?
            .and_then(|mut s| s.jobs.remove(job_id)))
    }

    fn persist_job_extra(
        &mut self,
        job_id: &str,
        update: &mut dyn FnMut(&mut JobRecord) -> Result<(), FabError>,
    ) -> Result<Option<JobRecord>, FabError> {
        if let Some(job) = self.snapshot.jobs.get_mut(job_id) {
            update(job)?;
            self.commit()?;
            return Ok(self.snapshot.jobs.get(job_id).cloned());
        }
        let Some(mut job) = load_job(&self.conn, &self.root, job_id)
            .map_err(sql_err("load job beyond snapshot for extra update"))?
            .and_then(|mut s| s.jobs.remove(job_id))
        else {
            return Ok(None);
        };
        update(&mut job)?;
        let saved = job.clone();
        self.retire("persist job extra beyond snapshot", |conn| {
            Tx::write_job_spec_record(conn, &saved).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, Box::new(std::io::Error::other(e.message)))
            })
        })?;
        Ok(Some(job))
    }

    fn jobs_starting(&self, project: &str, start: &str) -> Result<Vec<String>, FabError> {
        let ctx = sql_err("read the jobs whose id starts so");
        // An id is hex after job_, and 'g' comes right after 'f': a range of the primary key, never a scan.
        let mut st = self.conn.prepare("SELECT job_id FROM jobs WHERE project_id=?1 AND job_id>=?2 AND job_id<?2||'g' LIMIT 2").map_err(&ctx)?;
        let ids = st.query_map(params![project, start], |r| r.get(0)).map_err(&ctx)?.collect::<rusqlite::Result<_>>().map_err(&ctx)?;
        Ok(ids)
    }

    fn receipt_beyond_snapshot(&self, principal: &str, op: &str, idempotency_key: &str) -> Result<Option<Receipt>, FabError> {
        let ctx = sql_err("read a receipt");
        let row: Option<(String, i64, String)> = self.conn
            .query_row("SELECT payload_hash, created_ms, response FROM current_receipts WHERE principal=? AND op=? AND key=?",
                params![principal, op, idempotency_key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional().map_err(&ctx)?;
        let Some((payload_hash, created_ms, response)) = row else { return Ok(None) };
        let mut receipt = Receipt::new(principal, op, idempotency_key, &payload_hash, serde_json::from_str(&response)?);
        receipt.created_ms = u64::try_from(created_ms).unwrap_or(0);
        Ok(Some(receipt))
    }

    /// The bounds the rows keep, so the process forgets a receipt as soon as its row is gone.
    fn receipt_window(&self) -> (u64, u64) { (self.receipt_bounds.keep_ms, self.receipt_bounds.max) }

    fn rewrite_specs(&mut self, rows: &[crate::spec_text::Rewrite]) -> Result<u64, FabError> {
        self.retire("rewrite old specs", |conn| {
            let mut keep = conn.prepare_cached("INSERT OR IGNORE INTO job_spec_texts (sha256, text) VALUES (?1,?2)")?;
            let mut put = conn.prepare_cached(&format!("UPDATE job_specs SET spec=?1 WHERE project_id=?2 AND job_id=?3 AND spec=?4
                AND EXISTS (SELECT 1 FROM jobs j WHERE j.project_id=?2 AND j.job_id=?3 AND j.state IN {PRIOR_TERMINAL})"))?;
            let mut done = 0;
            for row in rows {
                for (sha, text) in &row.texts { keep.execute(params![sha, text])?; }
                done += put.execute(params![row.now, row.project, row.job, row.was])?;
            }
            Ok(done)
        })
    }

    fn retire_results(&mut self, jobs: &[(String, String)], before: i64, free: crate::store::Free<'_>) -> Result<u64, FabError> {
        self.retire_of("remove old results", || free(jobs), |conn, jobs| {
            let mut st = conn.prepare_cached(&format!("DELETE FROM job_results WHERE project_id=?1 AND job_id=?2 AND finished_at<?3
                AND EXISTS (SELECT 1 FROM jobs j WHERE j.project_id=?1 AND j.job_id=?2 AND j.state IN {PRIOR_TERMINAL})"))?;
            let mut gone = 0;
            for (project, job) in jobs { gone += st.execute(params![project, job, before])?; }
            Ok(gone)
        })
    }

    fn retire_outbox(&mut self, before: i64, through: i64, limit: usize) -> Result<u64, FabError> {
        self.retire("remove old outbox rows", |conn| {
            conn.prepare_cached("DELETE FROM audit_outbox WHERE seq<(SELECT MAX(seq) FROM audit_outbox) AND seq IN (SELECT a.seq
                FROM (SELECT seq, project_id, op_id FROM audit_outbox WHERE seq<=?3 ORDER BY seq) a
                CROSS JOIN operations o ON o.project_id=a.project_id AND o.op_id=a.op_id WHERE o.created_at<?1 LIMIT ?2)")?
                .execute(params![before, i64::try_from(limit).unwrap_or(i64::MAX), through])
        })
    }

    fn commit_receipt(&mut self, lookup: &str) -> Result<(), FabError> {
        self.receipt_due = self.snapshot.receipts.get(lookup).is_some_and(Receipt::lasts).then(|| lookup.to_owned());
        let done = self.commit();
        self.receipt_due = None;
        done
    }

    fn commit(&mut self) -> Result<(), FabError> {
        if let Err(err) = self.note_unnoted() {
            // What was found may be half noted: the next commit reads every record.
            (self.jobs_written.set, self.attempts_written.set) = (0, 0);
            let (jobs, attempts) = (self.snapshot.jobs.take_before(), self.snapshot.attempts.take_before());
            let posts = self.snapshot.room_deliveries.take_before();
            self.restore(jobs, attempts, posts);
            return Err(err);
        }
        let posts_before = self.snapshot.room_deliveries.take_before();
        let (jobs_before, attempts_before) = (self.snapshot.jobs.take_before(), self.snapshot.attempts.take_before());
        // Prune the three growing parts: witness_history, room_ops, room_deliveries.
        let bounds = self.snapshot_bounds;
        self.snapshot.prune_witness_history(bounds.witness_history_keep_ms, bounds.witness_history_max);
        self.snapshot.prune_room_ops(bounds.room_ops_keep_ms, bounds.room_ops_max);
        self.snapshot.prune_room_deliveries(bounds.room_deliveries_keep_ms, bounds.room_deliveries_max);
        let same_grants = self.snapshot.grants.len() == self.written.grants.len() && self.snapshot.grants.iter().all(|g| self.written.grants.get(&g.id) == Some(g));
        let grants: Option<BTreeMap<String, Grant>> = (!same_grants).then(|| self.snapshot.grants.iter().map(|g| (g.id.clone(), g.clone())).collect());
        let (snap, w) = (&self.snapshot, &self.written);
        let principals = changes(&w.principals, &snap.principals);
        let projects = changes(&w.projects, &snap.projects);
        let removals = changes(&w.removed_projects, &snap.removed_projects);
        let drives = changes(&w.drive_wear, &snap.drive_wear);
        let repos = changes(&w.repos, &snap.repos);
        let grant_changes = grants.as_ref().map(|now| changes(&w.grants, now)).unwrap_or_default();
        let jobs = changes_among(&jobs_before, &snap.jobs);
        let attempts = changes_among(&attempts_before, &snap.attempts);
        let nodes = changes(&w.nodes, &snap.nodes);
        let leases = changes(&w.state_leases, &snap.state_leases);
        let hold_hosts: BTreeSet<String> = changes(&w.holds, &snap.node_holds).into_iter().map(|(k, _)| k.clone())
            .chain(changes(w.bookings.by_node(), snap.bookings.by_node()).into_iter().map(|(k, _)| k.clone()))
            .chain(changes(w.displaced.by_node(), snap.displaced_bookings.by_node()).into_iter().map(|(k, _)| k.clone()))
            .collect();
        let red_hosts: Vec<String> = changes(&w.red_holds, &snap.red_holds).into_iter().map(|(k, _)| k.clone()).collect();
        let under_hosts: Vec<String> = changes(&w.under_holds, &snap.under_holds).into_iter().map(|(k, _)| k.clone()).collect();
        fn keys<V>(v: &[(&String, Change<'_, V>)]) -> Vec<String> {
            v.iter().map(|(k, _)| (*k).clone()).collect()
        }
        let now = secs(now_ms());
        let touched = (keys(&principals), keys(&projects), keys(&repos), keys(&grant_changes), keys(&nodes), keys(&leases));
        let db_jobs: Vec<_> = jobs.into_iter().filter(|(_, c)| match c {
            Change::Put(Some(old), new) => job_write_plan(old, new) != JobWritePlan::Skip,
            _ => true,
        }).collect();
        let db_attempts: Vec<_> = attempts.into_iter().filter(|(_, c)| match c {
            Change::Put(Some(old), new) => attempt_write_plan(old, new) != JobWritePlan::Skip,
            _ => true,
        }).collect();
        let db_nodes: Vec<_> = nodes.into_iter().filter(|(_, c)| node_write_needed(c, now)).collect();
        let ends: Vec<BookingEndRecord> = snap.booking_ends.get(w.ends..).map(<[_]>::to_vec).unwrap_or_default();
        let mut new_pending = PendingEnds::new();
        let notices: Vec<_> = w.pending_ends.iter().filter_map(|(&i, (seq, last))| {
            let attempt = snap.extra.get(&attempt_key(i))?;
            (last.as_ref() != Some(attempt) || snap.booking_ends[i].notice != "pending")
                .then(|| (i, *seq, attempt.clone(), snap.booking_ends[i].notice.clone()))
        }).collect();
        let (walls_gone, walls_new) = snap.wall_samples.unwritten();
        let room_grants: Vec<&RoomGrant> = snap.room_grants.iter().enumerate().filter(|&(i, g)| w.room_grants.get(i) != Some(g)).map(|(_, g)| g).collect();
        let room_ops = snap.room_ops.get(w.room_ops..).unwrap_or_default();
        let posts = changes_among(&posts_before, &snap.room_deliveries);
        let receipt = self.receipt_due.as_ref().and_then(|lookup| snap.receipts.get(lookup));
        let mut receipts_held = self.receipts_held;
        if receipt.is_none()
            && principals.is_empty()
            && projects.is_empty()
            && removals.is_empty()
            && repos.is_empty()
            && grant_changes.is_empty()
            && db_jobs.is_empty()
            && db_attempts.is_empty()
            && db_nodes.is_empty()
            && leases.is_empty()
            && hold_hosts.is_empty()
            && red_hosts.is_empty()
            && under_hosts.is_empty()
            && ends.is_empty()
            && notices.is_empty()
            && walls_gone.is_empty()
            && walls_new.is_empty()
            && room_grants.is_empty()
            && room_ops.is_empty()
            && posts.is_empty()
            && drives.is_empty()
        {
            let (_, _, _, _, nk, _) = touched;
            sync(&mut self.written.nodes, &self.snapshot.nodes, nk);
            return self.jobs_written.written(&jobs_before, &self.snapshot.jobs);
        }
        let conn = &self.conn;
        let mut cancelled = Vec::new();
        let written = (|| -> Result<(), FabError> {
            conn.execute_batch("BEGIN IMMEDIATE").map_err(sql_err("begin the writer transaction"))?;
            Self::check_fence(conn, self.held_epoch, &self.held_instance)?;
            let tx = Tx { conn, epoch: self.held_epoch, domain_id: &snap.domain_id, now, principals: &snap.principals, jobs: &snap.jobs, nodes: &snap.nodes };
            principals.into_iter().try_for_each(|(_, c)| tx.principal(c))?;
            projects.into_iter().try_for_each(|(_, c)| tx.project(c))?;
            for (name, change) in removals {
                match change {
                    Change::Put(_, record) => tx.keep(REMOVED_PROJECT, name, record)?,
                    Change::Gone(_) => { tx.exec("DELETE FROM record_extras WHERE kind=? AND id=?", params![REMOVED_PROJECT, name])?; }
                }
            }
            for (node, change) in drives {
                match change {
                    Change::Put(_, record) => tx.keep(NODE_DRIVES, node, record)?,
                    Change::Gone(_) => { tx.exec("DELETE FROM record_extras WHERE kind=? AND id=?", params![NODE_DRIVES, node])?; }
                }
            }
            repos.into_iter().try_for_each(|(_, c)| tx.repo(c))?;
            grant_changes.into_iter().try_for_each(|(_, c)| tx.grant(c))?;
            db_nodes.into_iter().try_for_each(|(_, c)| tx.node(c))?;
            db_jobs.into_iter().try_for_each(|(_, c)| tx.job(c, &mut cancelled))?;
            db_attempts.into_iter().try_for_each(|(_, c)| tx.attempt(c))?;
            leases.into_iter().try_for_each(|(_, c)| tx.lease(c))?;
            for host in &hold_hosts {
                let executor = executor_of(host, snap, w);
                tx.holds(host, &executor, NodeRows { hold: w.holds.get(host), bookings: w.bookings.on(host), displaced: w.displaced.on(host) },
                    NodeRows { hold: snap.node_holds.get(host), bookings: snap.bookings.on(host), displaced: snap.displaced_bookings.on(host) })?;
            }
            for host in &red_hosts { tx.red_hold(host, &executor_of(host, snap, w), snap.red_holds.get(host))?; }
            for host in &under_hosts { tx.under_holds(host, &executor_of(host, snap, w), snap.under_holds.get(host).map_or(&[], Vec::as_slice))?; }
            for (offset, end) in ends.iter().enumerate() {
                let kept = w.bookings.on(&end.node).iter().chain(w.displaced.on(&end.node)).chain(snap.bookings.on(&end.node))
                    .find(|b| b.book_id() == Some(end.book_id.as_str()) || b.prior_id() == end.book_id);
                let executor = kept.and_then(|b| b.extra.get("executor")).and_then(Value::as_str)
                    .map_or_else(|| executor_of(&end.node, snap, w), str::to_owned);
                tx.book_end(&executor, end)?;
                if end.notice == "pending" { new_pending.insert(w.ends + offset, (conn.last_insert_rowid(), None)); }
            }
            for (_, seq, attempt, state) in &notices {
                let n = tx.exec("UPDATE node_book_ends SET notice=?, notice_at=?, notice_note=? WHERE seq=? AND notice='pending'",
                    params![state, attempt["notice_at"].as_i64(), attempt["notice_note"].as_str(), seq])?;
                if n != 1 { return Err(FabError::internal("booking end notice no longer pending")); }
            }
            tx.walls(&walls_gone, &walls_new)?;
            for g in room_grants { tx.keep("room_grant", &g.grant_id, &json!(g))?; }
            for op in room_ops { tx.keep("room_op", &op.op_id, &json!(op))?; }
            for (op_id, change) in posts {
                if let Change::Put(_, post) = change { tx.keep("room_post", op_id, &json!(post))?; }
            }
            if let Some(r) = receipt { receipts_held = tx.keep_receipt(r, self.receipt_bounds, receipts_held)?; }
            conn.execute_batch("COMMIT").map_err(sql_err("commit the writer transaction"))
        })();
        if let Err(err) = written {
            let _ = self.conn.execute_batch("ROLLBACK");
            self.restore(jobs_before, attempts_before, posts_before);
            return Err(err);
        }
        for job in cancelled { self.snapshot.jobs.insert(job.job_id.clone(), job); }
        self.snapshot.jobs.take_before();
        self.jobs_written.written(&jobs_before, &self.snapshot.jobs)?;
        self.attempts_written.written(&attempts_before, &self.snapshot.attempts)?;
        let ended = |job: Option<&JobRecord>| job.is_some_and(|j| j.state.is_terminal());
        for (id, was) in &jobs_before {
            if ended(self.snapshot.jobs.get(id)) && !ended(was.as_ref()) { self.finished.push(&self.snapshot.jobs[id]); }
        }
        let (pk, prk, rk, gk, nk, lk) = touched;
        sync(&mut self.written.principals, &self.snapshot.principals, pk);
        sync(&mut self.written.projects, &self.snapshot.projects, prk);
        self.written.removed_projects.clone_from(&self.snapshot.removed_projects);
        self.written.drive_wear.clone_from(&self.snapshot.drive_wear);
        sync(&mut self.written.repos, &self.snapshot.repos, rk);
        if let Some(now) = &grants { sync(&mut self.written.grants, now, gk); }
        sync(&mut self.written.nodes, &self.snapshot.nodes, nk);
        sync(&mut self.written.state_leases, &self.snapshot.state_leases, lk);
        let hosts: Vec<String> = hold_hosts.into_iter().collect();
        if !hosts.is_empty() {
            self.written.bookings.clone_from(&self.snapshot.bookings);
            self.written.displaced.clone_from(&self.snapshot.displaced_bookings);
        }
        sync(&mut self.written.holds, &self.snapshot.node_holds, hosts);
        sync(&mut self.written.red_holds, &self.snapshot.red_holds, red_hosts);
        sync(&mut self.written.under_holds, &self.snapshot.under_holds, under_hosts);
        self.written.ends = self.snapshot.booking_ends.len();
        self.written.room_grants.clone_from(&self.snapshot.room_grants);
        self.written.room_ops = self.snapshot.room_ops.len();
        for (i, seq, attempt, state) in notices {
            if state == "pending" { new_pending.insert(i, (seq, Some(attempt))); }
            else { self.written.pending_ends.remove(&i); }
        }
        self.written.pending_ends.append(&mut new_pending);
        self.snapshot.wall_samples.written();
        self.receipts_held = receipts_held;
        let gone = self.finished.past(&self.snapshot.jobs, now_ms());
        if !gone.is_empty() {
            // Jobs leave in the order they ended, so what is still whole begins after the last-submitted one that left.
            let left = gone.iter().filter_map(|id| self.snapshot.jobs.get(id)).map(|j| j.created_ms.saturating_add(1)).max();
            self.snapshot.finished_held_since_ms = self.snapshot.finished_held_since_ms.max(left);
            self.jobs_written.forget(&mut self.snapshot.jobs, |id, _| gone.contains(id));
            self.attempts_written.forget(&mut self.snapshot.attempts, |_, a| gone.contains(&a.job_id));
        }
        Ok(())
    }

    fn append_audit(&mut self, actor: &str, op: &str, payload_hash: &str) -> Result<AuditEntry, FabError> {
        let seq = self.snapshot.audit_seq.saturating_add(1);
        let ts_ms = now_ms();
        let prev_hash = self.snapshot.audit_head_hash.clone();
        let entry_hash = AuditEntry::compute_hash(&prev_hash, seq, ts_ms, actor, op, payload_hash);
        self.snapshot.audit_seq = seq;
        self.snapshot.audit_head_hash = entry_hash.clone();
        Ok(AuditEntry { seq, ts_ms, actor: actor.to_owned(), op: op.to_owned(), payload_hash: payload_hash.to_owned(), prev_hash, entry_hash, extra: BTreeMap::new() })
    }

    fn verify_audit_chain(&self) -> Result<u64, FabError> {
        Ok(self.snapshot.audit_seq)
    }
}

fn sync<V: Clone>(written: &mut BTreeMap<String, V>, now: &BTreeMap<String, V>, keys: Vec<String>) {
    for k in keys {
        match now.get(&k) {
            Some(v) => written.insert(k, v.clone()),
            None => written.remove(&k),
        };
    }
}

pub fn read_jobs(data_dir: &Path, max_bytes: u64) -> Result<Vec<JobRecord>, String> {
    let path = data_dir.join(FABD_DB_FILE_NAME);
    std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut snap = StoreSnapshot::new("", 0, String::new());
    let _ = load_jobs(&conn, data_dir, &mut snap, max_bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(snap.jobs.into_iter().map(|(_, j)| j).collect())
}

#[cfg(test)]
mod drain_hold_tests {
    use super::*;

    #[test]
    fn a_drain_hold_survives_the_row_round_trip() {
        let until = 253_402_300_799;
        let extra = BTreeMap::from([
            (crate::node_drain::GEN_KEY.to_owned(), json!("d1797105606679-6fbcd6")),
            (crate::node_drain::KIND_KEY.to_owned(), json!("maintain")),
            ("prior_reason".to_owned(), json!(crate::node_lifecycle::encode_drain_reason("ram swap", "prn_a", until, "d1797105606679-6fbcd6", "maintain"))),
        ]);
        let hold = NodeHold { host: "n1".to_owned(), holder: "prn_a".to_owned(), reason: "ram swap".to_owned(), created_ms: 1, expires_ms: None, extra };
        let (reason, until) = stored_hold_row(&hold);
        let back = stored_hold("nodes", "n1", until, reason);
        assert_eq!(crate::node_drain::gen_of(&back), crate::node_drain::gen_of(&hold), "{back:?}");
        assert_eq!(back.extra.get(crate::node_drain::KIND_KEY), Some(&json!("maintain")));
        assert_eq!((back.holder.as_str(), back.reason.as_str(), back.expires_ms), ("prn_a", "ram swap", None));
        let plain = stored_hold("nodes", "n1", until, crate::node_lifecycle::encode_maint_reason("bios", "prn_a", "prn_a", until));
        assert_eq!(crate::node_drain::gen_of(&plain), None, "a plain fab maint row reloads without a generation");
    }
}

#[cfg(test)]
mod more_bookings_rows_tests {
    use super::*;

    const NODE: &str = "n1";

    struct Root(std::path::PathBuf);
    impl Drop for Root { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
    impl Root {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fabd-bookings-{tag}-{}", hex_encode(&random_bytes::<8>().unwrap())));
            std::fs::create_dir_all(&dir).unwrap();
            SqliteStore::initialize(&dir, "d").unwrap();
            Self(dir)
        }
        fn open(&self) -> SqliteStore { SqliteStore::open(&FabConfig::for_dir(&self.0)).unwrap() }
        fn sql(&self) -> Connection { Connection::open(database_in(&self.0)).unwrap() }
    }

    fn booking(id: &str, purpose: &str, cores: u64) -> NodeBooking {
        let at = now_ms() / 1000 * 1000;
        serde_json::from_value(json!({
            "host": NODE, "owner": id, "reason": format!("book: {purpose}"), "state": "ACTIVE", "ttl_secs": 7200, "created_ms": at, "active_since_ms": at,
            "expires_ms": at + 7_200_000, "displaced_jobs": [], "id": id, "holder": id, "purpose": purpose, "cores": cores, "prio": 0, "hours": 2, "start": "now",
        })).unwrap()
    }

    fn ids(b: &Bookings) -> Vec<String> { b.on(NODE).iter().map(NodeBooking::key).collect() }

    /// Every booking of a node outlives a restart, under a hold too, and each ends alone in the rows; an older reader of
    /// node_holds still finds the first.
    #[test]
    fn a_nodes_bookings_survive_a_restart_and_end_apart() {
        let r = Root::new("all");
        let mut s = r.open();
        for (id, purpose) in [("b1", "cards=x1"), ("b2", "cards=x2"), ("b3", "cards=x3")] { s.snapshot_mut().bookings.add(booking(id, purpose, 2)); }
        for id in ["d1", "d2"] { s.snapshot_mut().displaced_bookings.add(booking(id, "cards=x1", 2)); }
        s.commit().unwrap();
        let first: String = r.sql().query_row("SELECT book FROM node_holds WHERE node_id=?", [NODE], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&first).unwrap()["id"], "b1");
        drop(s);
        let mut s = r.open();
        assert_eq!((ids(&s.snapshot().bookings), ids(&s.snapshot().displaced_bookings)), (vec!["b1".into(), "b2".into(), "b3".into()], vec!["d1".into(), "d2".into()]));
        s.snapshot_mut().node_holds.insert(NODE.to_owned(), stored_hold("local", NODE, 4_000_000_000, crate::node_lifecycle::encode_maint_reason("disk swap", "prn_a", "prn_a", 4_000_000_000)));
        s.commit().unwrap();
        drop(s);
        let mut s = r.open();
        assert!(s.snapshot().node_holds.contains_key(NODE));
        assert_eq!((ids(&s.snapshot().bookings), ids(&s.snapshot().displaced_bookings)), (vec!["b1".into(), "b2".into(), "b3".into()], vec!["d1".into(), "d2".into()]), "the hold ends none of them");
        s.snapshot_mut().node_holds.remove(NODE);
        s.snapshot_mut().bookings.remove(NODE, "b1");
        s.snapshot_mut().displaced_bookings.remove(NODE, "d2");
        s.commit().unwrap();
        drop(s);
        let mut s = r.open();
        assert_eq!((ids(&s.snapshot().bookings), ids(&s.snapshot().displaced_bookings)), (vec!["b2".into(), "b3".into()], vec!["d1".into()]));
        for id in ["b2", "b3"] { s.snapshot_mut().bookings.remove(NODE, id); }
        s.snapshot_mut().displaced_bookings.remove(NODE, "d1");
        s.commit().unwrap();
        let left: i64 = r.sql().query_row("SELECT (SELECT COUNT(*) FROM node_holds) + (SELECT COUNT(*) FROM node_displaced) + (SELECT COUNT(*) FROM node_more_bookings)", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    /// A revert and back: the older fabd saw the first booking only, ended it and booked a card a further row holds.
    #[test]
    fn a_booking_whose_card_an_older_fabd_gave_away_waits_displaced() {
        let r = Root::new("revert");
        let mut s = r.open();
        for (id, purpose) in [("b1", "cards=x1"), ("b2", "cards=x2"), ("b3", "cards=x3")] { s.snapshot_mut().bookings.add(booking(id, purpose, 2)); }
        s.commit().unwrap();
        drop(s);
        let (_, newer) = stored_book(&booking("b9", "cards=x2", 2), &BTreeMap::new());
        r.sql().execute("UPDATE node_holds SET book=?, reason='book: cards=x2' WHERE node_id=?", params![newer.to_string(), NODE]).unwrap();
        let s = r.open();
        assert_eq!((ids(&s.snapshot().bookings), ids(&s.snapshot().displaced_bookings)), (vec!["b9".into(), "b3".into()], vec!["b2".into()]));
    }
}

#[cfg(test)]
mod red_hold_rows_tests {
    use super::*;

    struct Root(std::path::PathBuf);
    impl Drop for Root { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    fn root(tag: &str) -> Root {
        let dir = std::env::temp_dir().join(format!("fabd-red-hold-{tag}-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&dir).unwrap();
        SqliteStore::initialize(&dir, "d").unwrap();
        Root(dir)
    }

    fn open(root: &Root) -> SqliteStore { SqliteStore::open(&FabConfig::for_dir(&root.0)).unwrap() }

    /// A fixed end far off, so two readings of one hold are equal.
    const UNTIL: i64 = 4_000_000_000;

    fn hold(red: bool) -> NodeHold {
        stored_hold("nodes", "n1", UNTIL, if red {
            crate::node_lifecycle::encode_drain_reason("node-red: test", "prn_a", UNTIL, "d1-aa", crate::node_drain::RED_KIND)
        } else {
            crate::node_lifecycle::encode_maint_reason("desk-play: a game runs", "prn_a", "prn_a", UNTIL)
        })
    }

    #[test]
    fn an_init_killed_before_its_commit_can_be_run_again() {
        let dir = std::env::temp_dir().join(format!("fabd-half-init-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&dir).unwrap();
        let root = Root(dir);
        let killed = connect(&root.0.join(FABD_DB_FILE_NAME), true).unwrap();
        killed.execute_batch(&format!("BEGIN IMMEDIATE;{SCHEMA_SQL}")).unwrap();
        drop(killed);
        let domain = SqliteStore::initialize(&root.0, "d").unwrap();
        assert_eq!(open(&root).snapshot().domain_id, domain);
        assert!(SqliteStore::initialize(&root.0, "d").unwrap_err().message.contains("already holds a domain"));
        assert_eq!(open(&root).snapshot().domain_id, domain);
    }

    #[test]
    fn a_red_hold_and_a_plain_hold_survive_a_restart_and_end_apart() {
        let r = root("both");
        let mut s = open(&r);
        s.snapshot_mut().red_holds.insert("n1".to_owned(), hold(true));
        s.snapshot_mut().node_holds.insert("n1".to_owned(), hold(false));
        s.commit().unwrap();
        drop(s);
        let mut s = open(&r);
        assert_eq!(s.snapshot().red_holds["n1"], hold(true));
        assert_eq!(s.snapshot().node_holds["n1"], hold(false));
        s.snapshot_mut().node_holds.remove("n1");
        s.commit().unwrap();
        drop(s);
        let mut s = open(&r);
        assert!(s.snapshot().red_holds.contains_key("n1") && s.snapshot().node_holds.is_empty(), "the plain hold's end leaves the RED one");
        s.snapshot_mut().red_holds.remove("n1");
        s.commit().unwrap();
        drop(s);
        assert!(open(&r).snapshot().red_holds.is_empty());
    }

    /// The holds under a node's own outlive a restart in their order, and one that rose or ended never comes back.
    #[test]
    fn the_holds_under_a_nodes_own_survive_a_restart_in_order() {
        let r = root("under");
        let named = |reason: &str| NodeHold { reason: reason.to_owned(), ..hold(false) };
        let mut s = open(&r);
        s.snapshot_mut().node_holds.insert("n1".to_owned(), hold(false));
        s.snapshot_mut().under_holds.insert("n1".to_owned(), vec![named("second"), named("third")]);
        s.commit().unwrap();
        drop(s);
        let shown = |s: &SqliteStore| s.snapshot().under_holds.get("n1").map(|u| u.iter().map(|h| crate::node_lifecycle::display_maint_reason(&h.reason).to_string()).collect::<Vec<_>>());
        let mut s = open(&r);
        assert_eq!(shown(&s), Some(vec!["second".to_owned(), "third".to_owned()]));
        crate::node_drain::end(s.snapshot_mut(), "n1", |_| true, 0);
        s.commit().unwrap();
        drop(s);
        let mut s = open(&r);
        assert_eq!(crate::node_lifecycle::display_maint_reason(&s.snapshot().node_holds["n1"].reason), "second");
        assert_eq!(shown(&s), Some(vec!["third".to_owned()]));
        s.snapshot_mut().under_holds.clear();
        s.commit().unwrap();
        drop(s);
        assert_eq!(shown(&open(&r)), None);
    }

    /// The way down: with the table gone (a revert never reads it) the database opens, reads each node's strictest hold
    /// from node_holds and makes the table anew, empty.
    #[test]
    fn without_the_table_of_holds_under_a_nodes_own_the_strictest_is_still_read() {
        let r = root("down");
        let mut s = open(&r);
        s.snapshot_mut().node_holds.insert("n1".to_owned(), hold(false));
        s.snapshot_mut().under_holds.insert("n1".to_owned(), vec![NodeHold { reason: "second".to_owned(), ..hold(false) }]);
        s.commit().unwrap();
        drop(s);
        Connection::open(r.0.join("fabd.sqlite3")).unwrap().execute_batch("DROP TABLE node_under_holds").unwrap();
        let mut s = open(&r);
        assert_eq!(s.snapshot().node_holds["n1"], hold(false));
        assert!(s.snapshot().under_holds.is_empty());
        s.snapshot_mut().node_holds.remove("n1");
        s.commit().unwrap();
        drop(s);
        assert!(open(&r).snapshot().node_holds.is_empty(), "no hold comes back from the dropped table");
    }

    /// A RED hold an older fabd wrote to node_holds is read as the RED hold it is, and the booking it kept waiting in
    /// node_displaced is the node's booking again, in node_holds; the row it left never brings the hold back.
    #[test]
    fn a_red_row_an_older_fabd_left_in_node_holds_moves_once() {
        let r = root("older");
        let red = hold(true);
        let (reason, until) = stored_hold_row(&red);
        let conn = Connection::open(r.0.join("fabd.sqlite3")).unwrap();
        conn.execute("INSERT INTO node_holds VALUES ('nodes','n1',?,?,NULL)", params![until, reason]).unwrap();
        let book = json!({"id": "bk_1", "holder": "prn_a", "hours": 1.0, "at": UNTIL - 3600, "state": "ACTIVE", "whole": true}).to_string();
        conn.execute("INSERT INTO node_displaced VALUES ('nodes','n1',?,'a card window',?)", params![until, book]).unwrap();
        conn.execute("INSERT INTO node_holds VALUES ('nodes','n2',?,?,NULL)", params![UNTIL, crate::node_lifecycle::encode_maint_reason("bios", "prn_a", "prn_a", UNTIL)]).unwrap();
        let mut s = open(&r);
        let snap = s.snapshot();
        assert_eq!(snap.red_holds["n1"], red);
        assert_eq!(snap.node_holds.keys().collect::<Vec<_>>(), ["n2"], "a plain hold stays where it was");
        assert_eq!(snap.bookings.on("n1")[0].reason, "a card window");
        assert!(snap.displaced_bookings.is_empty());
        let (held, waiting): (i64, i64) = conn.query_row("SELECT (SELECT COUNT(*) FROM node_holds WHERE node_id='n1' AND book IS NOT NULL), (SELECT COUNT(*) FROM node_displaced)", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((held, waiting), (1, 0));
        s.snapshot_mut().red_holds.remove("n1");
        s.commit().unwrap();
        drop(s);
        assert!(open(&r).snapshot().red_holds.is_empty(), "a returned RED hold stays returned");
    }

    fn service(root: &Root) -> crate::FabService { crate::FabService::open(FabConfig::for_dir(&root.0)).unwrap() }

    fn ask(svc: &crate::FabService, op: &str, params: Value) -> Value { svc.dispatch("root", op, params).unwrap_or_else(|e| panic!("{op}: {e:?}")) }

    /// Every record of a booking that ran out while no fabd ran: in force, still draining, and displaced.
    // danger: reached-people: a booking that ran out while fabd was down has no end on record, and its holder is never told.
    #[test]
    fn a_booking_that_ran_out_while_no_fabd_ran_is_ended_and_told() {
        let r = root("lapsed");
        let conn = Connection::open(r.0.join("fabd.sqlite3")).unwrap();
        let until = secs(now_ms()) - 60;
        for (table, host, state) in [("node_holds", "n1", "ACTIVE"), ("node_holds", "n2", "DRAINING"), ("node_displaced", "n3", "ACTIVE")] {
            let book = json!({"id": format!("bk_{host}"), "holder": "seat-a", "hours": 1.0, "at": until - 3600, "state": state, "whole": "all of it"}).to_string();
            conn.execute(&format!("INSERT INTO {table} VALUES ('nodes',?,?,'book',?)"), params![host, until, book]).unwrap();
        }
        let svc = service(&r);
        let now_s = now_ms() as f64 / 1000.0;
        svc.engine().run_grant_release_round(now_s, now_s).unwrap();
        svc.engine().dispatch_queued().unwrap();
        let mut ended: Vec<String> = svc.store().lock().unwrap().snapshot().booking_ends.iter().map(|e| e.book_id.clone()).collect();
        ended.sort();
        assert_eq!(ended, ["bk_n1", "bk_n2", "bk_n3"], "a booking that ran out has its end on record");
        let left: i64 = conn.query_row("SELECT (SELECT COUNT(*) FROM node_holds)+(SELECT COUNT(*) FROM node_displaced)", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0, "its row goes with it");
    }

    #[test]
    fn a_bookings_holder_is_the_same_after_a_restart() {
        let r = root("holder");
        let svc = service(&r);
        ask(&svc, "admin.principal.add", json!({"principal": "prn_a"}));
        {
            let store = svc.store();
            let mut guard = store.lock().unwrap();
            guard.snapshot_mut().principals.get_mut("prn_a").unwrap().extra.insert("fleet_name".to_owned(), json!("seat-a"));
            guard.commit().unwrap();
        }
        for host in ["n1", "n2"] {
            ask(&svc, "node.register", json!({"host": host, "total_cores": 8}));
            ask(&svc, "node.book", json!({"host": host, "action": "set", "hours": 1, "cores": 2, "holder": "seat-a"}));
        }
        ask(&svc, "node.book", json!({"host": "n1", "action": "end", "holder": "seat-a"}));
        drop(svc);
        ask(&service(&r), "node.book", json!({"host": "n2", "action": "end", "holder": "seat-a"}));
    }

    #[test]
    fn a_hold_in_the_capacity_answer_names_its_account_beside_the_id() {
        let r = root("names");
        let svc = service(&r);
        for (id, host, name) in [("prn_a", "n1", "seat-a"), ("prn_m", "n2", "dev@example.invalid")] {
            ask(&svc, "admin.principal.add", json!({"principal": id}));
            ask(&svc, "node.register", json!({"host": host, "total_cores": 8}));
            let store = svc.store();
            let mut guard = store.lock().unwrap();
            guard.snapshot_mut().principals.get_mut(id).unwrap().extra.insert("fleet_name".to_owned(), json!(name));
            guard.snapshot_mut().node_holds.insert(host.to_owned(), crate::store::NodeHold {
                host: host.to_owned(), holder: id.to_owned(), reason: "bios".to_owned(), created_ms: 1, expires_ms: None, extra: Default::default() });
            guard.commit().unwrap();
        }
        let answer = ask(&svc, "capacity.read", json!({}));
        let held = |host: &str| answer["nodes"].as_array().unwrap().iter().find(|n| n["host"] == host).unwrap()["holds"][0].clone();
        assert_eq!((&held("n1")["holder"], &held("n1")["holder_name"]), (&json!("prn_a"), &json!("seat-a")), "{answer}");
        assert_eq!((&held("n2")["holder"], held("n2").get("holder_name")), (&json!("prn_m"), None), "{answer}");
    }
}

#[cfg(test)]
mod wall_column_tests {
    use super::*;

    #[test]
    fn used_cores_is_added_to_an_older_table_round_trips_and_an_older_reader_still_runs() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE current_wall_samples (seq INTEGER PRIMARY KEY, host TEXT NOT NULL, project TEXT NOT NULL,
            repo TEXT NOT NULL, kind TEXT, actual_ms INTEGER NOT NULL CHECK (actual_ms > 0),
            expected_ms INTEGER CHECK (expected_ms IS NULL OR expected_ms > 0), finished_ms INTEGER NOT NULL CHECK (finished_ms >= 0),
            family TEXT, cores INTEGER CHECK (cores IS NULL OR cores > 0)) STRICT").unwrap();
        conn.execute("INSERT INTO current_wall_samples (host, project, repo, kind, actual_ms, expected_ms, finished_ms, family, cores) VALUES ('node-a','p','r','k',1000,NULL,5,'cargo test',64)", []).unwrap();
        add_wall_columns(&conn).unwrap();
        add_wall_columns(&conn).unwrap();
        conn.execute("INSERT INTO current_wall_samples (host, project, repo, kind, actual_ms, expected_ms, finished_ms, family, cores, used_cores) VALUES ('node-b','p','r','k',2000,NULL,6,'cargo test',64,1.5)", []).unwrap();
        let mut snap = StoreSnapshot::new("d", 1, "i".to_owned());
        load_walls(&conn, &mut snap).unwrap();
        let used: Vec<Option<f64>> = snap.wall_samples.iter().map(|w| w.used_cores).collect();
        assert_eq!(used, vec![None, Some(1.5)]);
        conn.execute("INSERT INTO current_wall_samples (host, project, repo, kind, actual_ms, expected_ms, finished_ms, family, cores) VALUES ('node-c','p','r','k',3000,NULL,7,'cargo test',8)", []).unwrap();
        let n: i64 = conn.prepare("SELECT host, project, repo, kind, actual_ms, expected_ms, finished_ms, family, cores FROM current_wall_samples ORDER BY seq").unwrap()
            .query_map([], |_| Ok(())).unwrap().count() as i64;
        assert_eq!(n, 3);
        assert!(conn.execute("INSERT INTO current_wall_samples (host, project, repo, actual_ms, finished_ms, used_cores) VALUES ('x','p','r',1,1,-1.0)", []).is_err(), "a negative use is refused");
    }
}

/// A running fabd and the fabd started after it answer the same (each test asks before and after a reopen).
#[cfg(test)]
mod restart_agrees_tests {
    use super::*;
    use crate::FabService;

    struct Root(std::path::PathBuf);
    impl Drop for Root { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    fn root(tag: &str) -> Root {
        let dir = std::env::temp_dir().join(format!("fabd-restart-{tag}-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&dir).unwrap();
        SqliteStore::initialize(&dir, "d").unwrap();
        Root(dir)
    }

    fn open(root: &Root) -> FabService { FabService::open(FabConfig::for_dir(&root.0)).unwrap() }

    fn ask(svc: &FabService, op: &str, params: Value) -> Value { svc.dispatch("root", op, params).unwrap_or_else(|e| panic!("{op}: {e:?}")) }

    // danger: login: a login an admin deleted is back in the list after a restart, and its name cannot be used again.
    #[test]
    fn a_deleted_principal_stays_deleted_after_a_restart() {
        let r = root("deleted");
        let svc = open(&r);
        ask(&svc, "admin.principal.add", json!({"principal": "seat-a"}));
        ask(&svc, "admin.principal.add", json!({"principal": "seat-b"}));
        ask(&svc, "admin.principal.delete", json!({"principal": "seat-a"}));
        drop(svc);
        let svc = open(&r);
        {
            let store = svc.store();
            let guard = store.lock().unwrap();
            assert!(guard.get_principal("seat-b").is_some(), "a principal with no key, token or grant yet is kept");
            assert!(guard.get_principal("seat-a").is_none(), "the deleted principal is back");
        }
        ask(&svc, "admin.principal.add", json!({"principal": "seat-a"}));
    }

    /// Principals, projects, repos and grants as they read before a restart and after it.
    // danger: login: a login an admin switched off is on again after a restart, and nobody is told.
    #[test]
    fn what_a_record_says_is_the_same_after_a_restart() {
        let r = root("said");
        let svc = open(&r);
        for name in ["seat-a", "seat-b", "seat-c"] { ask(&svc, "admin.principal.add", json!({"principal": name})); }
        ask(&svc, "admin.credential.revoke", json!({"principal": "seat-b"}));
        ask(&svc, "admin.project.add", json!({"project": "p", "description": "the first one"}));
        ask(&svc, "admin.repo.add", json!({"project": "p", "repo": "r", "default_branch": "trunk", "origin": "git@h:o/r.git"}));
        assert!(svc.dispatch("root", "admin.repo.add", json!({"project": "p", "repo": "r", "origin": "https://tok@h/o/r"})).is_err(), "a token in the address");
        legacy_share(&svc, "seat-a", "seat-c", "job.read");
        legacy_share(&svc, "seat-a", "root", "source.read");
        ask(&svc, "admin.grant.revoke", json!({"grant_id": "old-source.read"}));
        let said = |svc: &FabService| {
            let store = svc.store();
            let guard = store.lock().unwrap();
            let s = guard.snapshot();
            let mut out: Vec<String> = s.principals.values().filter(|p| p.name != "root").map(|p| format!("{} active={} revoked={:?} made={}", p.name, p.active, p.extra.get(REVOKED_KEY), p.created_ms)).collect();
            out.extend(s.projects.values().map(|p| format!("{} {:?} made={}", p.name, p.description, p.created_ms)));
            out.extend(s.repos.iter().map(|(id, r)| format!("{id} on {} made={} main at {:?}", r.default_branch, r.created_ms, r.extra.get("origin"))));
            out.extend(s.grants.iter().map(|g| format!("{} shared={} by={} revoked={} made={}", g.id, g.shared, g.granted_by, g.revoked, g.created_ms)));
            out
        };
        let before = said(&svc);
        assert!(before[1].starts_with("seat-b active=false revoked=Some") && before[1].contains("root"), "who revoked it is on it: {}", before[1]);
        drop(svc);
        let svc = open(&r);
        assert_eq!(said(&svc), before);
        ask(&svc, "admin.grant.revoke", json!({"grant_id": "old-job.read"}));
        assert!(svc.store().lock().unwrap().snapshot().grants.iter().any(|g| g.id == "old-job.read" && g.shared && g.revoked));
        // The id of a principal that went is free again, and its next holder starts afresh.
        ask(&svc, "admin.principal.delete", json!({"principal": "seat-b"}));
        ask(&svc, "admin.principal.add", json!({"principal": "seat-b"}));
        drop(svc);
        assert!(open(&r).store().lock().unwrap().get_principal("seat-b").unwrap().active);
    }

    // Seed the old records below the RPC layer: new callers cannot create these grants.
    fn legacy_share(svc: &FabService, by: &str, to: &str, capability: &str) {
        let store = svc.store();
        let mut guard = store.lock().unwrap();
        guard.snapshot_mut().grants.push(Grant {
            id: format!("old-{capability}"), principal: to.into(), capability: capability.into(), project: Some("p".into()),
            repo: None, granted_by: by.into(), shared: true, revoked: false, created_ms: 1, extra: BTreeMap::new(),
        });
        guard.commit().unwrap();
    }

    fn legacy_room(svc: &FabService, by: &str, room: &str) {
        let store = svc.store();
        let mut guard = store.lock().unwrap();
        guard.snapshot_mut().room_grants.push(RoomGrant {
            grant_id: room.into(), dest_fleet: "d".into(), project: "p".into(), room: room.into(),
            grantee: "bob".into(), consumer: "root".into(), granted_by: by.into(), op_id: format!("share-{room}"),
            created_ms: 1, revoked_ms: None, extra: BTreeMap::new(),
        });
        guard.commit().unwrap();
    }

    // danger: lost-data: a share and the posts not read yet are gone after a restart, and nobody is told.
    #[test]
    fn a_shared_room_and_its_posts_are_there_after_a_restart() {
        let r = root("old-posts");
        let svc = open(&r);
        ask(&svc, "admin.project.add", json!({"project": "p"}));
        ask(&svc, "admin.principal.add", json!({"principal": "bob"}));
        legacy_room(&svc, "root", "yard");
        {
            let store = svc.store();
            let mut guard = store.lock().unwrap();
            let snap = guard.snapshot_mut();
            let now = crate::now_ms();
            snap.state_leases.insert("home".into(), StateLease {
                key: "home".into(), owner: String::new(), active: false, fence_epoch: 7,
                acquired_ms: now, expires_ms: 0, extra: BTreeMap::new(),
            });
            for (id, pulled_ms) in [("sent", None), ("pulled", Some(now))] {
                snap.room_deliveries.insert(id.into(), RoomDelivery {
                    op_id: id.into(), project: "p".into(), grant_id: "yard".into(), room: "yard".into(),
                    sender: "bob".into(), consumer: "root".into(), text: "old post".into(), payload_hash: "h".into(),
                    state: "PENDING".into(), created_ms: now, pulled_ms, row_id: None, reason: None,
                    final_ack_deadline_ms: None, settled_ms: None, extra: BTreeMap::new(),
                });
            }
            guard.commit().unwrap();
        }
        drop(svc);
        let svc = open(&r);
        assert_eq!(svc.store().lock().unwrap().snapshot().room_deliveries["sent"].text, "old post");
        ask(&svc, "admin.principal.delete", json!({"principal": "bob"}));
        drop(svc);
        let svc = open(&r);
        let store = svc.store();
        let guard = store.lock().unwrap();
        let snap = guard.snapshot();
        assert_eq!(snap.state_leases["home"].fence_epoch, 7);
        assert!(snap.room_grants[0].revoked_ms.is_some());
        assert_eq!(snap.room_deliveries["sent"].state, "DROPPED");
        assert_eq!(snap.room_deliveries["pulled"].state, "UNKNOWN");
    }

    // danger: login: a retired right alone still unlocks service reads through the any-grant shortcut.
    #[test]
    fn retired_grants_reopen_as_history_not_authority() {
        let r = root("rooms");
        let svc = open(&r);
        ask(&svc, "admin.project.add", json!({"project": "p"}));
        ask(&svc, "admin.principal.add", json!({"principal": "bob"}));
        legacy_room(&svc, "root", "yard");
        let caps = ["room.use", "room.share", "state.lease"];
        {
            let store = svc.store();
            let mut guard = store.lock().unwrap();
            for cap in caps {
                guard.snapshot_mut().grants.push(Grant {
                    id: format!("old-{cap}"), principal: "bob".into(), capability: cap.into(), project: Some("p".into()),
                    repo: None, granted_by: "root".into(), shared: false, revoked: false, created_ms: 1, extra: BTreeMap::new(),
                });
            }
            guard.commit().unwrap();
        }
        drop(svc);
        let svc = open(&r);
        {
            let store = svc.store();
            let guard = store.lock().unwrap();
            let snap = guard.snapshot();
            assert_eq!(snap.room_grants[0].room, "yard");
            for cap in caps {
                assert!(snap.grants.iter().any(|g| g.principal == "bob" && g.capability == cap && !g.revoked));
            }
        }
        assert!(svc.dispatch("bob", "status.read", json!({})).is_err(), "retired grant still authorizes status.read");
        assert_eq!(svc.dispatch("bob", "whoami", json!({})).unwrap()["grants"], json!([]));
        for cap in caps {
            assert!(svc.dispatch("root", "admin.grant.add", json!({"principal": "root", "project": "p", "capability": cap})).is_err());
        }
        for op in ["room.share", "room.unshare", "room.post", "room.pull", "room.ack", "state.lease", "state.renew", "state.release"] {
            assert_eq!(svc.dispatch("root", op, json!({})).unwrap_err().message, format!("unknown rpc op '{op}'"));
        }
        ask(&svc, "admin.grant.add", json!({"principal": "bob", "project": "p", "capability": "config.read"}));
        svc.dispatch("bob", "status.read", json!({})).expect("a current grant still counts");
    }

    // danger: login: the last admin is switched off, and fabd does not start again without one.
    #[test]
    fn the_last_active_domain_admin_stays() {
        let r = root("last");
        let svc = open(&r);
        for op in ["admin.credential.revoke", "admin.domain.admin.remove"] {
            assert!(svc.dispatch("root", op, json!({"principal": "root"})).is_err(), "{op} took the last admin");
        }
        ask(&svc, "admin.principal.add", json!({"principal": "second", "domain_admin": true}));
        ask(&svc, "admin.credential.revoke", json!({"principal": "root"}));
        assert!(svc.dispatch("second", "admin.domain.admin.remove", json!({"principal": "second"})).is_err(), "an inactive admin does not count");
    }

    /// Every write that gives a named principal something: a right, a credential, a seat among the admins.
    // danger: login: a right given to a deleted login brings it back at the next restart.
    #[test]
    fn a_deleted_or_revoked_principal_is_given_nothing() {
        let r = root("given");
        let svc = open(&r);
        for name in ["gone", "out"] { ask(&svc, "admin.principal.add", json!({"principal": name})); }
        ask(&svc, "admin.project.add", json!({"project": "p"}));
        ask(&svc, "admin.principal.delete", json!({"principal": "gone"}));
        ask(&svc, "admin.credential.revoke", json!({"principal": "out"}));
        let mut given = Vec::new();
        for (n, to) in ["gone", "out"].into_iter().enumerate() {
            for (op, params) in [
                ("admin.grant.add", json!({"principal": to, "project": "p", "capability": "config.read"})),
                ("admin.key.add", json!({"principal": to, "public_key_hex": format!("{n}a").repeat(32)})),
                ("admin.token.add", json!({"principal": to, "token": format!("a token for {to}")})),
                ("admin.domain.admin.add", json!({"principal": to})),
            ] {
                if svc.dispatch("root", op, params.clone()).is_ok() { given.push(format!("{op} {params}")); }
            }
        }
        assert_eq!(given, Vec::<String>::new());
        drop(svc);
        assert!(open(&r).store().lock().unwrap().get_principal("gone").is_none(), "the deleted principal is back");
    }

    /// The store's own word, whatever an op forgot to ask.
    // danger: login: an op that forgot to ask gives a right to a deleted login, and it is back at the next restart.
    #[test]
    fn the_store_takes_no_grant_for_a_principal_that_is_not_there() {
        let r = root("no-one");
        let svc = open(&r);
        ask(&svc, "admin.project.add", json!({"project": "p"}));
        ask(&svc, "admin.principal.add", json!({"principal": "gone"}));
        ask(&svc, "admin.principal.delete", json!({"principal": "gone"}));
        let store = svc.store();
        let mut guard = store.lock().unwrap();
        guard.snapshot_mut().grants.push(Grant {
            id: "gr_1".to_owned(), principal: "gone".to_owned(), capability: "job.read".to_owned(), project: Some("p".to_owned()), repo: None,
            granted_by: "root".to_owned(), shared: false, revoked: false, created_ms: 1, extra: BTreeMap::new(),
        });
        assert!(guard.commit().is_err());
        assert!(guard.snapshot().grants.is_empty(), "a refused grant is not kept in memory");
    }

    // danger: login: whoever gets a deleted name next has the rights and rooms of the one before it.
    #[test]
    fn a_principal_added_again_has_nothing_the_one_before_it_had() {
        let r = root("again");
        let svc = open(&r);
        ask(&svc, "admin.project.add", json!({"project": "p"}));
        ask(&svc, "admin.principal.add", json!({"principal": "bob"}));
        ask(&svc, "admin.grant.add", json!({"principal": "bob", "project": "p", "capability": "config.read"}));
        legacy_room(&svc, "root", "yard");
        ask(&svc, "admin.principal.delete", json!({"principal": "bob"}));
        ask(&svc, "admin.principal.add", json!({"principal": "bob"}));
        assert_eq!(left_to_bob(&svc, &["yard"]), (Vec::new(), vec![false]), "before a restart");
        drop(svc);
        assert_eq!(left_to_bob(&open(&r), &["yard"]), (Vec::new(), vec![false]), "and after it");
    }

    /// bob's standing rights, and the legacy shares remaining in each of `rooms`.
    fn left_to_bob(svc: &FabService, rooms: &[&str]) -> (Vec<String>, Vec<bool>) {
        let store = svc.store();
        let guard = store.lock().unwrap();
        let mut rights: Vec<String> = guard.snapshot().grants.iter()
            .filter(|g| g.principal == "bob" && !g.revoked).map(|g| g.capability.clone()).collect();
        rights.sort();
        let held = |room: &&str| guard.snapshot().room_grants.iter().any(|g| g.grantee == "bob" && g.room == *room && g.revoked_ms.is_none());
        (rights, rooms.iter().map(held).collect())
    }

    // danger: login: a login that is deleted or revoked leaves others the rights and rooms it shared, and no one to take a room back.
    #[test]
    fn what_a_principal_shared_ends_with_it_and_what_an_admin_or_another_gave_stays() {
        for end in ["admin.principal.delete", "admin.credential.revoke"] {
            let r = root("giver");
            let svc = open(&r);
            ask(&svc, "admin.project.add", json!({"project": "p"}));
            for name in ["bob", "giver", "other"] { ask(&svc, "admin.principal.add", json!({"principal": name, "fleet": "d"})); }
            ask(&svc, "admin.domain.admin.add", json!({"principal": "giver"}));
            legacy_room(&svc, "giver", "yard");
            legacy_room(&svc, "other", "gate");
            ask(&svc, "admin.repo.add", json!({"project": "p", "repo": "r"}));
            svc.dispatch("giver", "admin.grant.add", json!({"project": "p", "repo": "r", "principal": "bob", "capability": "job.submit"})).unwrap();
            legacy_share(&svc, "giver", "bob", "job.read");
            legacy_share(&svc, "other", "bob", "source.read");
            ask(&svc, "admin.domain.admin.remove", json!({"principal": "giver"}));
            ask(&svc, end, json!({"principal": "giver"}));
            let kept = (vec!["job.submit".to_owned(), "source.read".to_owned()], vec![false, true]);
            assert_eq!(left_to_bob(&svc, &["yard", "gate"]), kept, "{end}");
            drop(svc);
            assert_eq!(left_to_bob(&open(&r), &["yard", "gate"]), kept, "{end}, after a restart");
        }
    }

    #[test]
    fn a_renamed_project_answers_to_its_new_name_and_every_one_it_had_after_a_restart() {
        let r = root("rename");
        let svc = open(&r);
        for name in ["old", "taken"] {
            ask(&svc, "admin.project.add", json!({"project": name}));
        }
        assert!(svc.dispatch("root", "admin.project.rename", json!({"project": "old", "name": "taken"})).is_err());
        ask(&svc, "admin.project.rename", json!({"project": "old", "name": "new"}));
        ask(&svc, "project.rename", json!({"project": "new", "name": "newer"}));
        assert!(svc.dispatch("root", "admin.project.rename", json!({"project": "taken", "name": "new"})).is_err(), "a name it had is still its own");
        drop(svc);
        let svc = open(&r);
        for name in ["old", "new", "newer"] {
            let said = ask(&svc, "admin.project.rename", json!({"project": name, "name": "newer"}));
            assert_eq!((said["project"].as_str(), said["renamed"].as_bool()), (Some("old"), Some(false)), "{name}: {said}");
        }
        let trial = crate::fabtest_trial::rules(&json!(["project=new"])).unwrap();
        assert!(crate::fabtest_trial::in_scope(svc.store().lock().unwrap().snapshot(), "old", &trial));
    }

    // danger: login: a project made again under a deleted name has the room shares of the one before it.
    #[test]
    fn a_project_added_again_has_nothing_the_one_before_it_had() {
        let r = root("project");
        let svc = open(&r);
        ask(&svc, "admin.project.add", json!({"project": "p"}));
        ask(&svc, "admin.principal.add", json!({"principal": "bob"}));
        ask(&svc, "admin.grant.add", json!({"principal": "bob", "project": "p", "capability": "config.read"}));
        legacy_room(&svc, "root", "yard");
        ask(&svc, "admin.project.delete", json!({"project": "p"}));
        ask(&svc, "admin.project.add", json!({"project": "p"}));
        assert_eq!(left_to_bob(&svc, &["yard"]), (Vec::new(), vec![false]), "before a restart");
        drop(svc);
        assert_eq!(left_to_bob(&open(&r), &["yard"]), (Vec::new(), vec![false]), "and after it");
    }
}

#[cfg(test)]
mod perf_cure_tests {
    use super::*;

    pub(super) struct TempRoot(pub(super) std::path::PathBuf);
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn temp_root(tag: &str) -> TempRoot {
        let nonce = hex_encode(&random_bytes::<8>().unwrap());
        let dir = std::env::temp_dir().join(format!("fabd-sqlite-perf-{tag}-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        TempRoot(dir)
    }

    fn sample_node(host: &str) -> NodeRecord {
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": host, "total_cores": 0, "status": "online", "pinned_project": null,
            "maintenance_reason": null, "down_reason": null, "labels": {}, "last_seen_ms": 100_000,
            "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0, "executor": "nodes",
        }))
        .unwrap();
        node.extra.insert("boot_id".to_owned(), json!("boot-1"));
        node.extra.insert("fence".to_owned(), json!(2));
        node.extra.insert("down_at".to_owned(), json!(0));
        node
    }

    pub(super) fn seed_store(root: &Path) -> SqliteStore {
        SqliteStore::initialize(root, "perf-domain").unwrap();
        let mut store = SqliteStore::open(&FabConfig::for_dir(root)).unwrap();
        let snap = store.snapshot_mut();
        snap.projects.insert("prj_demo".to_owned(), Project {
            name: "prj_demo".to_owned(), description: String::new(), created_ms: 1_000, extra: BTreeMap::new(),
        });
        snap.repos.insert("prj_demo/rep_app".to_owned(), Repo {
            project: "prj_demo".to_owned(), name: "rep_app".to_owned(), default_branch: "main".to_owned(),
            created_ms: 1_000, extra: BTreeMap::new(),
        });
        snap.nodes.insert("box-a".to_owned(), sample_node("box-a"));
        store.commit().unwrap();
        store
    }

    pub(super) fn sample_job(id: &str) -> JobRecord {
        JobRecord {
            job_id: id.to_owned(), project: "prj_demo".to_owned(), repo: "rep_app".to_owned(),
            submitted_by: "root".to_owned(), command: vec!["cargo".to_owned(), "test".to_owned(), "x".repeat(4096)],
            workdir: None, env: BTreeMap::new(), state: JobState::Accepted, min_cores: 1, max_cores: 4,
            allocated_cores: 0, pin_host: None, strict: false, exclude_hosts: Vec::new(), land_priority: false,
            priority: crate::DEFAULT_JOB_PRIORITY.to_owned(), scratch_bytes: 0, assigned_host: None,
            current_attempt_id: None, attempt_count: 0, exit_code: None, log_path: None, artifacts: Vec::new(),
            created_ms: 10_000, queued_ms: 10_000, deadline_ms: None, timeout_secs: 60, requeue_count: 0,
            reserved_cpus: Vec::new(), updated_ms: 10_000, finished_ms: None, displaced_by: None,
            expected_wall_ms: None, revision: 1, extra: BTreeMap::new(),
        }
    }

    fn data_version(reader: &Connection) -> i64 {
        reader.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn cold_dispatch_reopens_with_the_last_definite_reachability() {
        use crate::probe::{apply_probe_outcome, unreachable, ProbeOutcome, RemoteAnswer};
        let root = temp_root("reachability");
        let mut store = seed_store(&root.0);
        let reader = Connection::open(root.0.join("fabd.sqlite3")).unwrap();
        let node = store.snapshot_mut().nodes.get_mut("box-a").unwrap();
        apply_probe_outcome(node, &ProbeOutcome::Answered(RemoteAnswer {
            boot_id: "boot-1".into(), at_ms: 100_000, compute_usage: Some(json!({"total": {"cpu_usec": 42}})), ..Default::default()
        }));
        assert_eq!(node.extra["compute_usage"]["total"]["cpu_usec"], 42);
        apply_probe_outcome(node, &ProbeOutcome::Unreachable { reason: "No route to host".into() });
        assert!(unreachable(node));
        store.commit().unwrap();
        let version = data_version(&reader);
        let node = store.snapshot_mut().nodes.get_mut("box-a").unwrap();
        apply_probe_outcome(node, &ProbeOutcome::TimedOut { elapsed_ms: 1000, timeout_ms: 1000 });
        assert_eq!(node.extra["probe_state"], "NO_ANSWER");
        assert!(unreachable(node));
        store.commit().unwrap();
        assert_eq!(data_version(&reader), version, "no write for an unchanged refusal");
        drop(store);
        let cfg = FabConfig::for_dir(&root.0);
        let mut store = SqliteStore::open(&cfg).unwrap();
        let node = store.snapshot_mut().nodes.get_mut("box-a").unwrap();
        assert_eq!(node.status, NodeStatus::Online, "not an administrative down");
        assert!(unreachable(node), "restart admitted a worker before any successful probe");
        assert!(!node.extra.contains_key("probe_state"));
        assert!(!node.extra.contains_key("compute_usage"));
        apply_probe_outcome(node, &ProbeOutcome::TimedOut { elapsed_ms: 1000, timeout_ms: 1000 });
        assert!(unreachable(node));
        apply_probe_outcome(node, &ProbeOutcome::Answered(RemoteAnswer { boot_id: "boot-1".into(), ..Default::default() }));
        assert!(!unreachable(node));
        store.commit().unwrap();
        drop(store);
        let store = SqliteStore::open(&cfg).unwrap();
        assert!(!unreachable(&store.snapshot().nodes["box-a"]), "restored a cleared refusal");
    }

    #[test]
    fn cold_dispatch_rollback_leaves_node_custody_intact() {
        use crate::probe::{apply_probe_outcome, unreachable, ProbeOutcome};
        let root = temp_root("reachability-rollback");
        let mut store = seed_store(&root.0);
        apply_probe_outcome(store.snapshot_mut().nodes.get_mut("box-a").unwrap(),
            &ProbeOutcome::Unreachable { reason: "ssh refused".into() });
        store.commit().unwrap();
        drop(store);
        let conn = Connection::open(root.0.join("fabd.sqlite3")).unwrap();
        conn.execute_batch("DROP TABLE node_probe_refusals").unwrap();
        drop(conn);
        let store = SqliteStore::open(&FabConfig::for_dir(&root.0)).unwrap();
        let node = &store.snapshot().nodes["box-a"];
        assert!(!unreachable(node));
        assert_eq!(node.extra["boot_id"], "boot-1");
        assert_eq!(node.extra["fence"], 2);
        assert_eq!(node.status, NodeStatus::Online);
    }

    #[test]
    fn ephemeral_job_and_node_probe_commits_emit_zero_sqlite_writes() {
        let root = temp_root("ephemeral");
        let mut store = seed_store(&root.0);
        let reader = Connection::open_with_flags(
            root.0.join("fabd.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ).unwrap();

        store.snapshot_mut().jobs.insert("job_1".to_owned(), sample_job("job_1"));
        store.commit().unwrap();
        let rev: i64 = reader.query_row("SELECT revision FROM jobs WHERE job_id='job_1'", [], |r| r.get(0)).unwrap();
        assert_eq!(rev, 1, "fresh Accepted insert must not double-write jobs");

        let v0 = data_version(&reader);
        // Probe-only node mutations must not open a write transaction.
        let node = store.snapshot_mut().nodes.get_mut("box-a").unwrap();
        node.measured_load_1m = Some(3.5);
        node.disk_used_bytes = 9_999_999;
        node.last_seen_ms = 200_000;
        store.commit().unwrap();
        assert_eq!(data_version(&reader), v0, "probe-only node commit wrote to SQLite");

        // Ephemeral placement_disk update on Accepted job must emit zero SQLite writes.
        store.snapshot_mut().jobs.get_mut("job_1").unwrap().extra.insert("placement_disk".to_owned(), json!([{"host": "box-a", "free_bytes": 100}]));
        store.commit().unwrap();
        assert_eq!(data_version(&reader), v0, "placement_disk-only commit wrote to SQLite");
        store.snapshot_mut().jobs.get_mut("job_1").unwrap().extra.insert(crate::engine::PLACEMENT_MEMORY_KEY.to_owned(), json!([{"host": "box-a", "free_bytes": 100, "required_bytes": 200}]));
        store.commit().unwrap();
        assert_eq!(data_version(&reader), v0, "placement_memory-only commit wrote to SQLite");

        // Transition to Running persists state and drops job_queue row.
        {
            let j = store.snapshot_mut().jobs.get_mut("job_1").unwrap();
            j.state = JobState::Running;
            j.assigned_host = Some("box-a".to_owned());
            j.allocated_cores = 2;
            j.revision = 2;
        }
        store.commit().unwrap();
        let v1 = data_version(&reader);
        assert!(v1 > v0, "state transition must commit");

        // Watchdog disk_reading / disk_hw updates emit zero SQLite writes.
        {
            let j = store.snapshot_mut().jobs.get_mut("job_1").unwrap();
            j.extra.insert("disk_reading".to_owned(), json!({"attempt": "att_1", "at_ms": 15_000, "room_bytes": 1024}));
            j.extra.insert("disk_hw".to_owned(), json!({"attempt": "att_1", "room": 1024, "total": 2048}));
        }
        store.commit().unwrap();
        assert_eq!(data_version(&reader), v1, "disk_reading/disk_hw-only commit wrote to SQLite");

        // Terminal transition persists final state and latest disk_hw intact across reopen.
        {
            let j = store.snapshot_mut().jobs.get_mut("job_1").unwrap();
            j.state = JobState::Succeeded;
            j.exit_code = Some(0);
            j.finished_ms = Some(20_000);
            j.revision = 3;
        }
        store.commit().unwrap();
        drop(store);
        drop(reader);
        let reopened = SqliteStore::open(&FabConfig::for_dir(&root.0)).unwrap();
        let j = &reopened.snapshot().jobs["job_1"];
        assert_eq!(j.state, JobState::Succeeded);
        assert_eq!(j.extra.get("disk_hw"), Some(&json!({"attempt": "att_1", "room": 1024, "total": 2048})));
    }

    #[test]
    fn queued_last_reason_update_avoids_spec_rewrite_revision_bump_and_seq_churn() {
        let root = temp_root("queue-reason");
        let mut store = seed_store(&root.0);
        let reader = Connection::open_with_flags(
            root.0.join("fabd.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ).unwrap();

        let mut job = sample_job("job_q");
        job.extra.insert("last_reason".to_owned(), json!("initial wait"));
        store.snapshot_mut().jobs.insert("job_q".to_owned(), job);
        store.commit().unwrap();

        let seq0: i64 = reader.query_row("SELECT seq FROM sqlite_sequence WHERE name='job_queue'", [], |r| r.get(0)).unwrap();
        let rev0: i64 = reader.query_row("SELECT revision FROM jobs WHERE job_id='job_q'", [], |r| r.get(0)).unwrap();
        let spec0: Vec<u8> = reader.query_row("SELECT spec FROM job_specs WHERE job_id='job_q'", [], |r| r.get(0)).unwrap();

        for i in 1..=5 {
            let j = store.snapshot_mut().jobs.get_mut("job_q").unwrap();
            j.extra.insert("last_reason".to_owned(), json!(format!("node_loaded: tick {i}")));
            j.extra.insert("placement_disk".to_owned(), json!([{"host": "box-a", "free_bytes": i * 100}]));
            store.commit().unwrap();
        }

        let seq1: i64 = reader.query_row("SELECT seq FROM sqlite_sequence WHERE name='job_queue'", [], |r| r.get(0)).unwrap();
        let rev1: i64 = reader.query_row("SELECT revision FROM jobs WHERE job_id='job_q'", [], |r| r.get(0)).unwrap();
        let spec1: Vec<u8> = reader.query_row("SELECT spec FROM job_specs WHERE job_id='job_q'", [], |r| r.get(0)).unwrap();
        let qr: Option<String> = reader.query_row("SELECT last_reason FROM job_queue WHERE job_id='job_q'", [], |r| r.get(0)).unwrap();
        assert_eq!(seq1, seq0, "in-place queue reason update must not churn sqlite_sequence");
        assert_eq!(rev1, rev0, "queue reason refresh must not bump jobs.revision");
        assert_eq!(spec1, spec0, "queue reason refresh must not rewrite job_specs blob");
        assert_eq!(qr.as_deref(), Some("node_loaded: tick 5"));

        drop(store);
        drop(reader);
        let mut reopened = SqliteStore::open(&FabConfig::for_dir(&root.0)).unwrap();
        assert_eq!(reopened.snapshot().jobs["job_q"].extra.get("last_reason"), Some(&json!("node_loaded: tick 5")));

        // Clearing last_reason while still Accepted falls back to full settle and survives reopen.
        reopened.snapshot_mut().jobs.get_mut("job_q").unwrap().extra.remove("last_reason");
        reopened.commit().unwrap();
        drop(reopened);
        let cleared = SqliteStore::open(&FabConfig::for_dir(&root.0)).unwrap();
        assert_eq!(cleared.snapshot().jobs["job_q"].extra.get("last_reason"), None);
    }

    #[test]
    fn attempt_update_skips_unchanged_effects_and_hot_queries_avoid_bad_plans() {
        let root = temp_root("plans-and-effects");
        let mut store = seed_store(&root.0);
        let mut job = sample_job("job_run");
        job.state = JobState::Running;
        job.assigned_host = Some("box-a".to_owned());
        job.allocated_cores = 2;
        store.snapshot_mut().jobs.insert("job_run".to_owned(), job);
        store.snapshot_mut().attempts.insert("att_1".to_owned(), AttemptRecord {
            attempt_id: "att_1".to_owned(), job_id: "job_run".to_owned(), attempt_num: 1, host: "box-a".to_owned(),
            cores: 2, state: JobState::Running, exit_code: None, reason: None, log_path: None,
            started_ms: 10_000, finished_ms: None, extra: BTreeMap::from([("project".to_owned(), json!("prj_demo"))]),
        });
        store.commit().unwrap();

        // Updating attempt cores while state stays Running must not touch effects row.
        let before_changes = store.conn.total_changes();
        store.snapshot_mut().attempts.get_mut("att_1").unwrap().cores = 4;
        store.commit().unwrap();
        let delta = store.conn.total_changes() - before_changes;
        assert_eq!(delta, 1, "only attempts row should change when effects.state is unchanged (got {delta})");

        // Verify EXPLAIN QUERY PLAN for load_jobs walk has no TEMP B-TREE sort.
        let walk_plan: Vec<String> = store.conn.prepare(&format!(
            "EXPLAIN QUERY PLAN SELECT j.rowid, length(s.spec) FROM jobs j JOIN job_specs s ON s.project_id=j.project_id AND s.job_id=j.job_id
             WHERE +j.state IN {PRIOR_TERMINAL} ORDER BY j.rowid DESC"
        )).unwrap().query_map([], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect();
        assert!(!walk_plan.iter().any(|p| p.contains("TEMP B-TREE")), "load_jobs walk must avoid TEMP B-TREE: {walk_plan:?}");

        // Verify EXPLAIN QUERY PLAN for attempt_project searches jobs by primary key instead of scanning jobs.
        let proj_plan: Vec<String> = store.conn.prepare(
            "EXPLAIN QUERY PLAN SELECT p.project_id FROM projects p CROSS JOIN jobs j WHERE j.project_id=p.project_id AND j.job_id=?1 LIMIT 1"
        ).unwrap().query_map(["job_run"], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect();
        assert!(proj_plan.iter().any(|p| p.contains("SEARCH j USING") && p.contains("sqlite_autoindex_jobs_1")),
            "attempt_project must search jobs by PK: {proj_plan:?}");
        assert!(!proj_plan.iter().any(|p| p.contains("SCAN jobs") || p.contains("SCAN j")),
            "attempt_project must not scan jobs: {proj_plan:?}");
    }

    /// An attempt whose executor_report differs only in probe-only fields writes no row: EPHEMERAL_ATTEMPT_EXTRA_KEYS
    /// filters write_sample and write_io at attempt_write_plan; the executor_report blob carries extra.
    #[test]
    fn attempt_differing_only_in_probe_fields_writes_no_row() {
        let root = temp_root("probe-only-attempt");
        let mut store = seed_store(&root.0);
        let reader = Connection::open_with_flags(
            root.0.join("fabd.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ).unwrap();
        let mut job = sample_job("job_run");
        job.state = JobState::Running;
        job.assigned_host = Some("box-a".to_owned());
        store.snapshot_mut().jobs.insert("job_run".to_owned(), job);
        store.snapshot_mut().attempts.insert("att_1".to_owned(), AttemptRecord {
            attempt_id: "att_1".to_owned(), job_id: "job_run".to_owned(), attempt_num: 1, host: "box-a".to_owned(),
            cores: 2, state: JobState::Running, exit_code: None, reason: None, log_path: None,
            started_ms: 10_000, finished_ms: None, extra: BTreeMap::from([("project".to_owned(), json!("prj_demo"))]),
        });
        store.commit().unwrap();
        let v0 = data_version(&reader);

        // write_rate::observe updates these two on every sweep; changing them alone writes no row.
        for (key, val) in [
            (crate::write_rate::SAMPLE.to_owned(), json!({"at_ms": 11_000, "bps": 1000})),
            (crate::write_rate::ATTEMPT_IO_KEY.to_owned(), json!({"device": "nvme0n1", "boot": "boot-1", "time_ms": 11_000, "bytes": 4096})),
        ] {
            store.snapshot_mut().attempts.get_mut("att_1").unwrap().extra.insert(key, val);
            store.commit().unwrap();
            assert_eq!(data_version(&reader), v0, "a probe-only commit wrote to SQLite");
        }

        // A non-probe field must still write: the filter is probe-only, not a blanket skip.
        store.snapshot_mut().attempts.get_mut("att_1").unwrap().extra.insert("placed_cores".to_owned(), json!(4));
        store.commit().unwrap();
        assert!(data_version(&reader) > v0, "a non-probe-only change must commit");
    }
}

/// What a commit looks at, and that what it writes is every change there was.
#[cfg(test)]
mod commit_rows_tests {
    use super::perf_cure_tests::{sample_job, seed_store, temp_root, TempRoot};
    use super::*;

    /// One commit's work as fabd does it: a job admitted, told why it waits, placed, run, its reading kept, ended; every
    /// third is cancelled while it runs, every fourth goes back to the queue first.
    fn step(snap: &mut StoreSnapshot, n: usize) {
        let (i, id, att) = (n / 6, format!("job_{:03}", n / 6), format!("att_{:03}", n / 6));
        let at = 20_000 + n as u64 * 1_000;
        if n.is_multiple_of(6) {
            snap.jobs.insert(id.clone(), sample_job(&id));
            return;
        }
        let job = snap.jobs.get_mut(&id).unwrap();
        match n % 6 {
            1 => { job.extra.insert("last_reason".to_owned(), json!("no node is free")); }
            2 => {
                (job.state, job.assigned_host, job.allocated_cores) = (JobState::Running, Some("box-a".to_owned()), 2);
                (job.current_attempt_id, job.attempt_count, job.revision, job.updated_ms) = (Some(att.clone()), 1, job.revision + 1, at);
                snap.attempts.insert(att.clone(), AttemptRecord {
                    attempt_id: att, job_id: id, attempt_num: 1, host: "box-a".to_owned(), cores: 2, state: JobState::Running,
                    exit_code: None, reason: None, log_path: None, started_ms: at, finished_ms: None, extra: BTreeMap::new(),
                });
            }
            3 => { job.extra.insert("disk_reading".to_owned(), json!({ "at_ms": at })); snap.attempts.get_mut(&att).unwrap().cores = 4; }
            4 if i.is_multiple_of(3) => {
                (job.state, job.revision) = (JobState::CancelRequested, job.revision + 1);
                job.extra.insert("cancel_request".to_owned(), json!({ "actor": "root", "key": format!("cancel-{i}"), "detail": { "was": "RUNNING" } }));
            }
            4 if i % 4 == 1 => {
                (job.state, job.assigned_host, job.current_attempt_id, job.requeue_count) = (JobState::Accepted, None, None, 1);
                job.revision += 1;
                snap.attempts.get_mut(&att).unwrap().state = JobState::Unknown;
            }
            4 => job.extra.insert("note".to_owned(), json!("still runs")).map_or((), drop),
            _ => {
                let state = if i.is_multiple_of(3) { JobState::Cancelled } else if i.is_multiple_of(2) { JobState::Failed } else { JobState::Succeeded };
                (job.state, job.exit_code, job.finished_ms, job.updated_ms, job.revision) = (state, Some(i as i32 % 2), Some(at), at, job.revision + 1);
                let a = snap.attempts.get_mut(&att).unwrap();
                (a.state, a.exit_code, a.finished_ms) = (state, Some(i as i32 % 2), Some(at));
            }
        }
    }

    fn finished(store: &mut SqliteStore, from: usize, to: usize) {
        for n in from * 6..to * 6 { step(store.snapshot_mut(), n); if matches!(n % 6, 0 | 5) { store.commit().unwrap(); } }
    }

    fn looked_at(store: &mut SqliteStore, id: &str) -> usize {
        store.snapshot_mut().jobs.get_mut(id).unwrap().extra.insert("note".to_owned(), json!(now_ms()));
        LOOKED_AT.with(|n| n.set(0));
        store.commit().unwrap();
        LOOKED_AT.with(std::cell::Cell::get)
    }

    #[test]
    fn a_commit_with_one_changed_row_looks_at_as_many_rows_however_many_jobs_have_finished() {
        let root = temp_root("rows-looked-at");
        let mut store = seed_store(&root.0);
        finished(&mut store, 0, 20);
        let few = looked_at(&mut store, "job_003");
        finished(&mut store, 20, 120);
        let many = looked_at(&mut store, "job_003");
        assert_eq!(few, many, "rows looked at with 20 finished jobs and with 120");
    }

    /// The window's bytes are what it counts: a job counted twice pushes others out early, one never counted never leaves.
    #[test]
    fn a_job_enters_the_finished_window_once_with_the_commit_that_ends_it() {
        let root = temp_root("finished-window");
        let mut store = seed_store(&root.0);
        let window = |s: &SqliteStore| s.finished.jobs.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
        let end = |j: &mut JobRecord| (j.state, j.finished_ms, j.exit_code) = (JobState::Succeeded, Some(now_ms()), Some(0));
        for id in ["job_a", "job_b"] { store.snapshot_mut().jobs.insert(id.to_owned(), sample_job(id)); }
        store.commit().unwrap();
        assert!(window(&store).is_empty(), "a waiting job is not in it");
        end(store.snapshot_mut().jobs.get_mut("job_a").unwrap());
        store.commit().unwrap();
        assert_eq!(window(&store), ["job_a"]);
        // Another job's commit, then a change to the ended job itself.
        store.snapshot_mut().jobs.get_mut("job_b").unwrap().extra.insert("note".to_owned(), json!("other"));
        store.commit().unwrap();
        store.snapshot_mut().jobs.get_mut("job_a").unwrap().extra.insert("note".to_owned(), json!("late"));
        store.commit().unwrap();
        assert_eq!(window(&store), ["job_a"], "an ended job is counted once");
        let mut born_ended = sample_job("job_c");
        end(&mut born_ended);
        store.snapshot_mut().jobs.insert("job_c".to_owned(), born_ended);
        store.commit().unwrap();
        assert_eq!(window(&store), ["job_a", "job_c"], "new and ended in one commit");
    }

    #[test]
    fn a_change_no_writer_noted_is_found_and_written() {
        let root = temp_root("unnoted");
        let mut store = seed_store(&root.0);
        finished(&mut store, 0, 30);
        let on_disk = |store: &SqliteStore, id: &str| load_job(&store.conn, &store.root, id).unwrap().unwrap();
        store.snapshot.jobs.behind_its_back().get_mut("job_017").unwrap().extra.insert("note".to_owned(), json!("silent"));
        store.snapshot.attempts.behind_its_back().get_mut("att_004").unwrap().cores = 9;
        // Each commit reads the next few records again, so a full turn has read them all.
        for _ in 0..30usize.div_ceil(RECHECKED_PER_COMMIT) + 1 { store.commit().unwrap(); }
        assert_eq!(on_disk(&store, "job_017").jobs["job_017"].extra["note"], "silent");
        assert_eq!(on_disk(&store, "job_004").attempts["att_004"].cores, 9);

        // A set replaced as a whole carries no notes at all, and one more or fewer record is seen by the count: both at once.
        let mut jobs = store.snapshot.jobs.clone();
        jobs.behind_its_back().get_mut("job_002").unwrap().extra.insert("note".to_owned(), json!("replaced"));
        store.snapshot.jobs = jobs;
        store.snapshot.attempts.behind_its_back().remove("att_006");
        store.commit().unwrap();
        assert_eq!(on_disk(&store, "job_002").jobs["job_002"].extra["note"], "replaced");
        assert!(!on_disk(&store, "job_006").attempts.contains_key("att_006"), "the row of a removed attempt goes");
    }

    /// Every row of every table, with what a second run can never repeat (new ids, the hashes over them, now) made even.
    fn dump(store: &SqliteStore) -> Vec<String> {
        let (mut ids, now) = (Vec::<String>::new(), secs(now_ms()));
        let mut even = |text: &str| {
            text.split_inclusive(|c: char| !c.is_ascii_alphanumeric() && c != '_').map(|part| {
                let word = part.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
                let even = if ["op_", "rcpt_", "evt_", "inst_"].iter().any(|p| word.starts_with(p)) {
                    let at = ids.iter().position(|w| w == word).unwrap_or_else(|| { ids.push(word.to_owned()); ids.len() - 1 });
                    format!("id{at}")
                } else if word.parse::<i64>().is_ok_and(|n| (n - now).abs() < 1_000 || (n / 1_000 - now).abs() < 1_000) { "now".to_owned() } else { word.to_owned() };
                even + &part[word.len()..]
            }).collect::<String>()
        };
        let tables: Vec<String> = store.conn.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name").unwrap()
            .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        let mut out = Vec::new();
        for table in tables {
            let mut st = store.conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns: Vec<String> = st.column_names().iter().map(|c| (*c).to_owned()).collect();
            let mut rows = st.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                let cells: Vec<String> = columns.iter().enumerate().filter(|(_, c)| !matches!(c.as_str(), "event_hash" | "previous_hash")).map(|(i, c)| {
                    use rusqlite::types::ValueRef;
                    let cell = match r.get_ref(i).unwrap() {
                        ValueRef::Text(b) | ValueRef::Blob(b) => std::str::from_utf8(b).map_or_else(|_| hex_encode(b), str::to_owned),
                        ValueRef::Integer(n) => n.to_string(),
                        other => format!("{other:?}"),
                    };
                    format!("{c}={}", even(&cell))
                }).collect();
                out.push(format!("{table}: {}", cells.join(" ")));
            }
        }
        out
    }

    fn note_by_comparison<V: Clone + PartialEq>(rows: &mut Rows<V>, copy: &BTreeMap<String, V>) {
        rows.take_before();
        let keys: BTreeSet<String> = copy.keys().chain(rows.keys()).cloned().collect();
        for k in keys { if copy.get(&k) != rows.get(&k) { rows.note(k.clone(), copy.get(&k).cloned()); } }
    }

    /// The same work, once written from the writers' own notes and once from a comparison of every record.
    #[test]
    fn the_noted_rows_leave_the_same_database_as_a_comparison_of_every_row() {
        let (noted, compared) = (temp_root("noted"), temp_root("compared"));
        drop(seed_store(&noted.0));
        std::fs::copy(noted.0.join("fabd.sqlite3"), compared.0.join("fabd.sqlite3")).unwrap();
        let open = |root: &TempRoot| SqliteStore::open(&FabConfig::for_dir(&root.0)).unwrap();
        let (mut a, mut b) = (open(&noted), open(&compared));
        let (mut jobs, mut attempts) = (BTreeMap::new(), BTreeMap::new());
        for n in 0..12 * 6 {
            step(a.snapshot_mut(), n);
            a.commit().unwrap();
            step(b.snapshot_mut(), n);
            note_by_comparison(&mut b.snapshot.jobs, &jobs);
            note_by_comparison(&mut b.snapshot.attempts, &attempts);
            b.commit().unwrap();
            jobs.clone_from(&b.snapshot.jobs);
            attempts.clone_from(&b.snapshot.attempts);
            let (a, b) = (dump(&a), dump(&b));
            if let Some((x, y)) = a.iter().zip(&b).find(|(x, y)| x != y) { panic!("after step {n}:\n{x}\n{y}"); }
            assert_eq!(a.len(), b.len(), "after step {n}");
        }
        // In memory too, but for the cancels' receipts, whose ids are new each run.
        let held = |s: &SqliteStore| -> Vec<JobRecord> {
            s.snapshot.jobs.values().cloned().map(|mut j| { j.extra.remove("cancel_request"); j }).collect()
        };
        assert_eq!(held(&a), held(&b));
    }

    #[test]
    fn a_commit_that_fails_puts_every_touched_record_back() {
        let root = temp_root("put-back");
        let mut store = seed_store(&root.0);
        finished(&mut store, 0, 5);
        let was = serde_json::to_string(store.snapshot()).unwrap();
        store.conn.execute_batch("CREATE TRIGGER no_writes BEFORE UPDATE ON job_specs BEGIN SELECT RAISE(ABORT, 'disk full'); END").unwrap();
        let snap = store.snapshot_mut();
        snap.jobs.get_mut("job_001").unwrap().extra.insert("note".to_owned(), json!("lost"));
        snap.attempts.get_mut("att_001").unwrap().cores = 7;
        snap.jobs.insert("job_new".to_owned(), sample_job("job_new"));
        snap.attempts.remove("att_002");
        store.commit().unwrap_err();
        assert_eq!(serde_json::to_string(store.snapshot()).unwrap(), was);
        store.conn.execute_batch("DROP TRIGGER no_writes").unwrap();
        let looked = looked_at(&mut store, "job_003");
        assert!(looked < 30, "a failed commit leaves no record touched: {looked}");
    }

    /// The database as a crash leaves it: its file and its log, copied while the store holds them open.
    fn crashed(root: &Path) -> TempRoot {
        let copy = temp_root("crashed");
        for name in ["fabd.sqlite3", "fabd.sqlite3-wal"] { std::fs::copy(root.join(name), copy.0.join(name)).unwrap(); }
        copy
    }

    fn reopened(root: &Path) -> String {
        let store = SqliteStore::open(&FabConfig::for_dir(root)).unwrap();
        let s = store.snapshot();
        serde_json::to_string_pretty(&json!([s.jobs, s.attempts, s.projects, s.repos, s.nodes, s.principals])).unwrap()
    }

    #[test]
    fn a_crash_between_two_commits_reopens_to_the_last_ones_state_byte_for_byte() {
        let root = temp_root("crash");
        let mut store = seed_store(&root.0);
        for n in 0..8 * 6 {
            step(store.snapshot_mut(), n);
            store.commit().unwrap();
            let committed = reopened(&crashed(&root.0).0);
            // The next change is made in memory and its commit never runs.
            step(store.snapshot_mut(), n + 1);
            assert_eq!(reopened(&crashed(&root.0).0), committed, "after step {n}");
            assert!(committed.contains(&format!("job_{:03}", n / 6)), "the commit's own job is there");
            let (jobs, attempts) = (store.snapshot.jobs.take_before(), store.snapshot.attempts.take_before());
            store.restore(jobs, attempts, Before::new());
        }
    }
}
