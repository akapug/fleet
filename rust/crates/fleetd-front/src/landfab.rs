//! The front links both duties, so it is the one place that joins them, as it joins the conflict door
//! (crate::landtell).

use fleetd_fab::sqlite_store::{read_jobs, FABD_DB_FILE_NAME as FAB_DB_FILE_NAME};
use fleetd_fab::store::{JobRecord, JobState};
use fleetd_gates::land::lander::Settings;
use fleetd_gates::land::ports::LaneReceipts;
use fleetd_gates::watch::lands::{is_rung_job, ProofJob, ProofJobsRead};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

const FOLDED: &str = "--modules";
const FAB_SPEC_KEY: &str = "current";
const TEST_KIND: &str = "TEST";
/// Cap per-pass proof-job spec+report bytes so a cold scan over a multi-GB fabd.sqlite3 stays under ~1 s.
pub(crate) const PROOF_SCAN_CAP_BYTES: u64 = 64 << 20;
/// Maximum terminal TEST jobs retained in `ProofCache::jobs` across the sliding retain window.
pub(crate) const PROOF_JOBS_MAX: usize = 65_536;
/// Maximum in-flight non-terminal TEST job keys tracked in `ProofCache::pending`.
pub(crate) const PROOF_PENDING_MAX: usize = 4_096;
/// On-disk schema version for persisted `FabProofReader` snapshots across `fleetd` restarts.
const PROOF_CACHE_SCHEMA: u32 = 1;
/// Compact persisted cache file under `<global>/.state/` (atomic `0600` replace, `O_NOFOLLOW` read).
const PROOF_CACHE_FILE: &str = "landfab-proof-cache.v1.json";
/// Append-only incremental delta sidecar beside `PROOF_CACHE_FILE` (`0600`, zero fsyncs, bound to base stat+watermark).
const PROOF_CACHE_DELTA_FILE: &str = "landfab-proof-cache.v1.delta.jsonl";
/// Hard read bound on the persisted proof-job cache file (16 MiB).
const PROOF_CACHE_DISK_MAX_BYTES: u64 = 16 << 20;
/// Hard read bound on the incremental delta sidecar (4 MiB).
const PROOF_CACHE_DELTA_MAX_BYTES: u64 = 4 << 20;
/// Compact the delta sidecar back into `PROOF_CACHE_FILE` once the sidecar reaches 1 MiB.
const PROOF_DELTA_COMPACT_BYTES: u64 = 1024 * 1024;
/// Compact the delta sidecar back into `PROOF_CACHE_FILE` after this many incremental delta passes.
const PROOF_DELTA_COMPACT_LINES: usize = 128;
/// Reclaim expired entries from `PROOF_CACHE_FILE` via compaction once live jobs shrink to half a large base.
const PROOF_DELTA_SHRINK_MIN_BASE_JOBS: usize = 1024;

static PROOF_CACHES: Mutex<Vec<Weak<Mutex<ProofCache>>>> = Mutex::new(Vec::new());

struct FabJobs { fab_home: PathBuf }

pub fn receipts(fab_home: &Path) -> Arc<dyn LaneReceipts> { Arc::new(FabJobs { fab_home: fab_home.to_path_buf() }) }

/// Duty 4's `fleet q lands` proof-job door to duty 3's fab database: reads bounded finished TEST jobs + their latest
/// attempt's execution timestamps directly from `fabd.sqlite3` on a read-only connection, incrementally past its last
/// `jobs.rowid` watermark. Missing or unreadable databases return `Err(why)` (never an empty list).
pub fn proof_jobs(fab_home: &Path, global: &Path) -> ProofJobsRead {
    let cache = Arc::new(Mutex::new(ProofCache::default()));
    {
        let mut reg = PROOF_CACHES.lock().unwrap_or_else(|p| p.into_inner());
        reg.retain(|w| w.strong_count() > 0);
        reg.push(Arc::downgrade(&cache));
    }
    let reader = FabProofReader {
        fab_home: fab_home.to_path_buf(),
        global: global.to_path_buf(),
        cache,
    };
    Arc::new(move |since_s: f64| reader.read_since(since_s))
}

/// Live census of all resident `landfab::ProofCache` instances for `heap.rs`:
/// `(jobs_entries, jobs_bound, jobs_bytes, pending_entries, pending_bound, pending_bytes)`.
pub(crate) fn proof_cache_census() -> (usize, usize, u64, usize, usize, u64) {
    let caches: Vec<Arc<Mutex<ProofCache>>> = {
        let mut reg = PROOF_CACHES.lock().unwrap_or_else(|p| p.into_inner());
        let mut live = Vec::new();
        reg.retain(|w| match w.upgrade() {
            Some(c) => {
                live.push(c);
                true
            }
            None => false,
        });
        live
    };
    let (mut jobs_entries, mut jobs_bytes, mut pending_entries, mut pending_bytes) = (0usize, 0u64, 0usize, 0u64);
    for c in caches {
        let Ok(guard) = c.try_lock() else { continue };
        jobs_entries = jobs_entries.saturating_add(guard.jobs.len());
        for ((proj, jid), job) in &guard.jobs {
            let entry_bytes = std::mem::size_of::<((String, String), ProofJob)>()
                + proj.capacity()
                + jid.capacity()
                + job.job_id.capacity()
                + job.tip.as_ref().map_or(0, String::capacity)
                + job.serves_head.as_ref().map_or(0, String::capacity);
            jobs_bytes = jobs_bytes.saturating_add(entry_bytes as u64);
        }
        pending_entries = pending_entries.saturating_add(guard.pending.len());
        for (proj, jid) in guard.pending.keys() {
            let entry_bytes = std::mem::size_of::<((String, String), Option<i64>)>() + proj.capacity() + jid.capacity();
            pending_bytes = pending_bytes.saturating_add(entry_bytes as u64);
        }
    }
    (jobs_entries, PROOF_JOBS_MAX, jobs_bytes, pending_entries, PROOF_PENDING_MAX, pending_bytes)
}

type FileStat = (u64, u64, u64, i128, i128);
type RootCache = (Option<FileStat>, Option<FileStat>, PathBuf, u64);

fn file_stat_no_follow(path: &Path) -> Option<FileStat> {
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.file_type().is_file() {
        return None;
    }
    Some((
        m.dev(),
        m.ino(),
        m.size(),
        i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
        i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct BaseFileId {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl BaseFileId {
    fn from_meta(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
        }
    }
}

fn base_file_id(path: &Path) -> Option<BaseFileId> {
    let m = std::fs::symlink_metadata(path).ok()?;
    m.file_type().is_file().then(|| BaseFileId::from_meta(&m))
}

#[derive(Default)]
struct ProofCache {
    db_key: Option<(PathBuf, u64, u64)>,
    root_cache: Option<RootCache>,
    conn: Option<Connection>,
    has_attempts: Option<bool>,
    has_jobs_queue: Option<bool>,
    data_version: Option<i64>,
    watermark: i64,
    disk_loaded: bool,
    since_floor: f64,
    base_id: Option<BaseFileId>,
    base_watermark: i64,
    base_job_count: usize,
    delta_bytes: u64,
    delta_lines: usize,
    delta_needs_compact: bool,
    jobs: BTreeMap<(String, String), ProofJob>,
    pending: BTreeMap<(String, String), Option<i64>>,
}

#[derive(Default)]
struct PendingDelta {
    jobs_upsert: Vec<((String, String), ProofJob)>,
    jobs_del: Vec<(String, String)>,
    pending_upsert: Vec<((String, String), Option<i64>)>,
    pending_del: Vec<(String, String)>,
}

impl PendingDelta {
    fn is_empty(&self) -> bool {
        self.jobs_upsert.is_empty()
            && self.jobs_del.is_empty()
            && self.pending_upsert.is_empty()
            && self.pending_del.is_empty()
    }

    fn record_job_upsert(&mut self, key: (String, String), job: ProofJob) {
        self.jobs_del.retain(|k| k != &key);
        self.jobs_upsert.retain(|(k, _)| k != &key);
        self.jobs_upsert.push((key, job));
    }

    fn record_job_del(&mut self, key: (String, String)) {
        self.jobs_upsert.retain(|(k, _)| k != &key);
        if !self.jobs_del.contains(&key) {
            self.jobs_del.push(key);
        }
    }

    fn record_pending_upsert(&mut self, key: (String, String), created: Option<i64>) {
        self.pending_del.retain(|k| k != &key);
        self.pending_upsert.retain(|(k, _)| k != &key);
        self.pending_upsert.push((key, created));
    }

    fn record_pending_del(&mut self, key: (String, String)) {
        self.pending_upsert.retain(|(k, _)| k != &key);
        if !self.pending_del.contains(&key) {
            self.pending_del.push(key);
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize)]
struct DiskProofJob {
    p: String,
    j: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    s: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    r: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    a: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    f: Option<f64>,
    #[serde(default, skip_serializing_if = "is_false")]
    o: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    u: Option<f64>,
}

impl DiskProofJob {
    fn from_proof(project: &str, job: &ProofJob) -> Self {
        Self {
            p: project.to_owned(),
            j: job.job_id.clone(),
            t: job.tip.clone(),
            s: job.serves_head.clone(),
            r: job.rung,
            c: job.created,
            a: job.started,
            f: job.finished,
            o: job.observed_finish,
            u: job.cpu_s,
        }
    }

    fn into_proof(self) -> ((String, String), ProofJob) {
        let key = (self.p, self.j.clone());
        let job = ProofJob {
            job_id: self.j,
            tip: self.t,
            serves_head: self.s,
            rung: self.r,
            created: self.c.filter(|x| x.is_finite()),
            started: self.a.filter(|x| x.is_finite()),
            finished: self.f.filter(|x| x.is_finite()),
            observed_finish: self.o,
            cpu_s: self.u.filter(|x| x.is_finite() && *x >= 0.0),
        };
        (key, job)
    }
}

#[derive(Serialize, Deserialize)]
struct DiskPendingJob {
    p: String,
    j: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    c: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct DiskProofCache {
    schema: u32,
    db_path: String,
    db_dev: u64,
    db_ino: u64,
    max_bytes: u64,
    watermark: i64,
    watermark_key: (String, String),
    since_floor: f64,
    jobs: Vec<DiskProofJob>,
    pending: Vec<DiskPendingJob>,
}

#[derive(Serialize, Deserialize)]
struct DiskProofDelta {
    schema: u32,
    base_dev: u64,
    base_ino: u64,
    base_size: u64,
    base_mtime: i64,
    base_mtime_nsec: i64,
    base_watermark: i64,
    watermark: i64,
    watermark_key: (String, String),
    since_floor: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    jobs_upsert: Vec<DiskProofJob>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    jobs_del: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_upsert: Vec<DiskPendingJob>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_del: Vec<(String, String)>,
}

fn disk_cache_path(global: &Path) -> PathBuf {
    global.join(".state").join(PROOF_CACHE_FILE)
}

fn disk_delta_path(global: &Path) -> PathBuf {
    global.join(".state").join(PROOF_CACHE_DELTA_FILE)
}

fn row_key_at(conn: &Connection, rowid: i64) -> Option<(String, String)> {
    conn.query_row(
        "SELECT project_id, job_id FROM jobs WHERE rowid = ?1",
        params![rowid],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )
    .ok()
}

struct DeltaReplay {
    bytes: u64,
    lines: usize,
    needs_compact: bool,
    watermark: i64,
    since_floor: f64,
}

#[allow(clippy::too_many_arguments)]
fn replay_delta_sidecar(
    global: &Path,
    conn: &Connection,
    base_id: BaseFileId,
    base_watermark: i64,
    base_since_floor: f64,
    max_rowid: i64,
    since_s: f64,
    jobs: &mut BTreeMap<(String, String), ProofJob>,
    pending: &mut BTreeMap<(String, String), Option<i64>>,
) -> DeltaReplay {
    let default_replay = |needs_compact: bool| DeltaReplay {
        bytes: 0,
        lines: 0,
        needs_compact,
        watermark: base_watermark,
        since_floor: base_since_floor,
    };
    let delta_path = disk_delta_path(global);
    let buf = match fleetd_infra::fs::read_no_follow(&delta_path, PROOF_CACHE_DELTA_MAX_BYTES, false) {
        Ok((b, false)) => b,
        Ok((_, true)) => return default_replay(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return default_replay(false),
        Err(_) => return default_replay(true),
    };
    if buf.is_empty() {
        return default_replay(false);
    }

    let mut valid: Vec<DiskProofDelta> = Vec::new();
    let mut prev_watermark = base_watermark;
    let mut prev_since = base_since_floor;
    let mut needs_compact = false;
    for line in buf.split_inclusive(|&b| b == b'\n') {
        if !line.ends_with(b"\n") {
            needs_compact = true;
            break;
        }
        let Ok(d) = serde_json::from_slice::<DiskProofDelta>(line) else {
            needs_compact = true;
            break;
        };
        if d.schema != PROOF_CACHE_SCHEMA
            || d.base_dev != base_id.dev
            || d.base_ino != base_id.ino
            || d.base_size != base_id.size
            || d.base_mtime != base_id.mtime
            || d.base_mtime_nsec != base_id.mtime_nsec
            || d.base_watermark != base_watermark
            || d.watermark < prev_watermark
            || d.watermark > max_rowid
            || !d.since_floor.is_finite()
            || d.since_floor < prev_since
            || since_s < d.since_floor
        {
            needs_compact = true;
            break;
        }
        prev_watermark = d.watermark;
        prev_since = d.since_floor;
        valid.push(d);
    }
    let Some(last) = valid.last() else {
        return default_replay(true);
    };
    if row_key_at(conn, last.watermark).as_ref() != Some(&last.watermark_key) {
        return default_replay(true);
    }
    let final_watermark = last.watermark;
    let final_since = last.since_floor;
    let lines = valid.len();
    for d in valid {
        for k in d.pending_del {
            pending.remove(&k);
        }
        for e in d.pending_upsert {
            pending.insert((e.p, e.j), e.c);
        }
        for k in d.jobs_del {
            jobs.remove(&k);
        }
        for e in d.jobs_upsert {
            let (key, job) = e.into_proof();
            jobs.insert(key, job);
        }
        jobs.retain(|_, j| j.created.is_none_or(|c| c >= d.since_floor));
        pending.retain(|_, cr| cr.is_none_or(|t| t <= 0 || (t as f64) >= d.since_floor));
    }
    DeltaReplay {
        bytes: buf.len() as u64,
        lines,
        needs_compact,
        watermark: final_watermark,
        since_floor: final_since,
    }
}

fn try_load_disk_cache(
    cache: &mut ProofCache,
    global: &Path,
    conn: &Connection,
    db_key: &(PathBuf, u64, u64),
    max_bytes: u64,
    max_rowid: i64,
    since_s: f64,
) {
    let Some(db_path_str) = db_key.0.to_str() else {
        return;
    };
    let path = disk_cache_path(global);
    let Ok((raw, false, base_meta)) =
        fleetd_infra::fs::read_no_follow_meta(&path, PROOF_CACHE_DISK_MAX_BYTES, false)
    else {
        return;
    };
    let Ok(disk) = serde_json::from_slice::<DiskProofCache>(&raw) else {
        return;
    };
    if disk.schema != PROOF_CACHE_SCHEMA
        || disk.db_path != db_path_str
        || disk.db_dev != db_key.1
        || disk.db_ino != db_key.2
        || disk.max_bytes != max_bytes
        || disk.watermark <= 0
        || disk.watermark > max_rowid
        || !disk.since_floor.is_finite()
        || since_s < disk.since_floor
        || disk.jobs.len() > PROOF_JOBS_MAX
        || disk.pending.len() > PROOF_PENDING_MAX
    {
        return;
    }
    if row_key_at(conn, disk.watermark).as_ref() != Some(&disk.watermark_key) {
        return;
    }
    let mut jobs = BTreeMap::new();
    for e in disk.jobs {
        let (key, job) = e.into_proof();
        jobs.insert(key, job);
    }
    let mut pending = BTreeMap::new();
    for e in disk.pending {
        pending.insert((e.p, e.j), e.c);
    }
    let base_id = BaseFileId::from_meta(&base_meta);
    let base_watermark = disk.watermark;
    let base_job_count = jobs.len();
    let replay = replay_delta_sidecar(
        global,
        conn,
        base_id,
        base_watermark,
        disk.since_floor,
        max_rowid,
        since_s,
        &mut jobs,
        &mut pending,
    );
    if jobs.len() > PROOF_JOBS_MAX || pending.len() > PROOF_PENDING_MAX {
        return;
    }
    cache.db_key = Some(db_key.clone());
    cache.watermark = replay.watermark;
    cache.since_floor = replay.since_floor;
    cache.base_id = Some(base_id);
    cache.base_watermark = base_watermark;
    cache.base_job_count = base_job_count;
    cache.delta_bytes = replay.bytes;
    cache.delta_lines = replay.lines;
    cache.delta_needs_compact = replay.needs_compact;
    cache.jobs = jobs;
    cache.pending = pending;
}

fn try_append_delta(
    cache: &mut ProofCache,
    state_dir: &Path,
    watermark_key: (String, String),
    delta: &PendingDelta,
) -> bool {
    if cache.delta_needs_compact
        || cache.delta_lines >= PROOF_DELTA_COMPACT_LINES
        || (cache.base_job_count >= PROOF_DELTA_SHRINK_MIN_BASE_JOBS
            && cache.jobs.len().saturating_mul(2) <= cache.base_job_count)
    {
        return false;
    }
    let Some(base_id) = cache.base_id else {
        return false;
    };
    let base_path = state_dir.join(PROOF_CACHE_FILE);
    if base_file_id(&base_path) != Some(base_id) {
        return false;
    }
    let rec = DiskProofDelta {
        schema: PROOF_CACHE_SCHEMA,
        base_dev: base_id.dev,
        base_ino: base_id.ino,
        base_size: base_id.size,
        base_mtime: base_id.mtime,
        base_mtime_nsec: base_id.mtime_nsec,
        base_watermark: cache.base_watermark,
        watermark: cache.watermark,
        watermark_key,
        since_floor: cache.since_floor,
        jobs_upsert: delta
            .jobs_upsert
            .iter()
            .map(|((p, _), job)| DiskProofJob::from_proof(p, job))
            .collect(),
        jobs_del: delta.jobs_del.clone(),
        pending_upsert: delta
            .pending_upsert
            .iter()
            .map(|((p, j), c)| DiskPendingJob { p: p.clone(), j: j.clone(), c: *c })
            .collect(),
        pending_del: delta.pending_del.clone(),
    };
    let mut buf = Vec::with_capacity(256);
    if serde_json::to_writer(&mut buf, &rec).is_err() {
        return false;
    }
    buf.push(b'\n');
    let line_bytes = buf.len() as u64;
    if cache.delta_bytes.saturating_add(line_bytes) >= PROOF_DELTA_COMPACT_BYTES {
        return false;
    }

    let delta_path = state_dir.join(PROOF_CACHE_DELTA_FILE);
    if cache.delta_lines == 0 {
        if fleetd_infra::fs::replace_unsynced(
            &delta_path,
            &buf,
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .is_err()
        {
            return false;
        }
        cache.delta_bytes = line_bytes;
        cache.delta_lines = 1;
        return true;
    }

    let Ok(mut f) = fleetd_infra::fs::open_no_follow(
        &delta_path,
        std::fs::OpenOptions::new().write(true).append(true),
        true,
    ) else {
        return false;
    };
    let Ok(dmeta) = f.metadata() else {
        return false;
    };
    if !dmeta.is_file() || dmeta.len() != cache.delta_bytes {
        return false;
    }
    if f.write_all(&buf).is_err() {
        cache.delta_needs_compact = true;
        return false;
    }
    cache.delta_bytes = cache.delta_bytes.saturating_add(line_bytes);
    cache.delta_lines += 1;
    true
}

fn write_full_disk_cache(
    cache: &mut ProofCache,
    state_dir: &Path,
    db_path_str: &str,
    db_key: &(PathBuf, u64, u64),
    max_bytes: u64,
    watermark_key: (String, String),
) {
    let jobs: Vec<DiskProofJob> = cache
        .jobs
        .iter()
        .map(|((p, _), job)| DiskProofJob::from_proof(p, job))
        .collect();
    let pending: Vec<DiskPendingJob> = cache
        .pending
        .iter()
        .map(|((p, j), c)| DiskPendingJob { p: p.clone(), j: j.clone(), c: *c })
        .collect();
    let doc = DiskProofCache {
        schema: PROOF_CACHE_SCHEMA,
        db_path: db_path_str.to_owned(),
        db_dev: db_key.1,
        db_ino: db_key.2,
        max_bytes,
        watermark: cache.watermark,
        watermark_key,
        since_floor: cache.since_floor,
        jobs,
        pending,
    };
    let Ok(bytes) = serde_json::to_vec(&doc) else {
        return;
    };
    let path = state_dir.join(PROOF_CACHE_FILE);
    if fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).is_ok() {
        let _ = std::fs::remove_file(state_dir.join(PROOF_CACHE_DELTA_FILE));
        cache.base_id = base_file_id(&path);
        cache.base_watermark = cache.watermark;
        cache.base_job_count = cache.jobs.len();
        cache.delta_bytes = 0;
        cache.delta_lines = 0;
        cache.delta_needs_compact = false;
    }
}

fn persist_disk_cache(
    cache: &mut ProofCache,
    global: &Path,
    conn: &Connection,
    db_key: &(PathBuf, u64, u64),
    max_bytes: u64,
    force_full: bool,
    delta: &PendingDelta,
) {
    if !force_full && delta.is_empty() {
        return;
    }
    if cache.watermark <= 0 || !cache.since_floor.is_finite() {
        return;
    }
    let Some(db_path_str) = db_key.0.to_str() else {
        return;
    };
    let Some(watermark_key) = row_key_at(conn, cache.watermark) else {
        return;
    };
    let state_dir = global.join(".state");
    match std::fs::symlink_metadata(&state_dir) {
        Ok(m) if m.file_type().is_dir() => {}
        Ok(_) => return,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if fleetd_infra::fs::create_private_dirs(&state_dir).is_err() {
                return;
            }
        }
        Err(_) => return,
    }
    if !force_full && try_append_delta(cache, &state_dir, watermark_key.clone(), delta) {
        return;
    }
    write_full_disk_cache(cache, &state_dir, db_path_str, db_key, max_bytes, watermark_key);
}

struct FabProofReader {
    fab_home: PathBuf,
    global: PathBuf,
    cache: Arc<Mutex<ProofCache>>,
}

/// Resolve fabd's state root: `land.fabd_state_root` / `FABD_STATE_ROOT`, else `<fabd_node.root>/state` from
/// `<global>/settings.json` (default `{global}/fabd/state`, matching `fleetd-fab::fabd_node`).
fn resolve_fabd_state_root(fab_home: &Path, global: &Path, cache: &mut ProofCache) -> (PathBuf, u64) {
    let fab_stat = file_stat_no_follow(&fab_home.join("_global").join("settings.json"));
    let global_stat = file_stat_no_follow(&global.join("settings.json"));
    if std::env::var_os("FABD_STATE_ROOT").is_none() {
        if let Some((fs, gs, root, cap)) = &cache.root_cache {
            if *fs == fab_stat && *gs == global_stat {
                return (root.clone(), *cap);
            }
        }
    }
    let settings = Settings::read(fab_home);
    let cap = settings.fabd_record_max_bytes.min(PROOF_SCAN_CAP_BYTES);
    let resolved = if let Some(root) = settings.fabd_root {
        (root, cap)
    } else {
        let raw = fleetd_infra::fs::read_regular(&global.join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.get("fabd_node.root").and_then(Value::as_str).map(str::trim).map(str::to_owned))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "{global}/fabd".to_owned());
        let root = PathBuf::from(fleetd_fab::fabd_node::expand_fleet_path(&raw, global));
        (root.join("state"), cap)
    };
    if std::env::var_os("FABD_STATE_ROOT").is_none() {
        cache.root_cache = Some((fab_stat, global_stat, resolved.0.clone(), resolved.1));
    }
    resolved
}

fn pos_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|x| x.is_finite() && *x > 0.0)
}

fn nonneg_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0)
}

fn ms_to_s(v: Option<&Value>) -> Option<f64> {
    pos_f64(v).map(|ms| ms / 1000.0)
}

fn is_terminal_state(state: &str) -> bool {
    matches!(state, "SUCCEEDED" | "FAILED" | "CANCELLED" | "UNKNOWN")
}

fn parse_proof_job(
    job_id: String,
    kind: &str,
    created_at: Option<i64>,
    finished_at: Option<i64>,
    spec_bytes: &[u8],
    attempt_report: Option<&[u8]>,
) -> Option<ProofJob> {
    let spec: Value = serde_json::from_slice(spec_bytes).ok()?;
    let record = spec.get(FAB_SPEC_KEY);
    let extra = record.and_then(|g| g.get("extra"));
    let is_test = kind == TEST_KIND || extra.and_then(|e| e.get("kind")).and_then(Value::as_str) == Some(TEST_KIND);
    if !is_test {
        return None;
    }
    let tip = spec
        .get("tip")
        .and_then(Value::as_str)
        .or_else(|| extra.and_then(|e| e.get("tip")).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let serves_head = spec
        .pointer("/serves/land/head")
        .and_then(Value::as_str)
        .or_else(|| extra.and_then(|e| e.pointer("/serves/land/head")).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let argv: Vec<String> = spec
        .get("argv")
        .or_else(|| record.and_then(|g| g.get("command")))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let rung = is_rung_job(&argv, serves_head.as_deref());

    let att: Option<Value> = attempt_report.and_then(|b| serde_json::from_slice(b).ok());
    let att_record = att.as_ref().and_then(|a| a.get(FAB_SPEC_KEY));
    let att_contention = att.as_ref().and_then(|a| a.get("contention"));

    let created = ms_to_s(record.and_then(|g| g.get("created_ms")))
        .or_else(|| created_at.filter(|&t| t > 0).map(|t| t as f64));
    let finished = ms_to_s(record.and_then(|g| g.get("finished_ms")))
        .or_else(|| finished_at.filter(|&t| t > 0).map(|t| t as f64))
        .or_else(|| ms_to_s(att_record.and_then(|g| g.get("finished_ms"))));
    let started = pos_f64(att_contention.and_then(|c| c.get("payload_started_at")))
        .or_else(|| ms_to_s(att_record.and_then(|g| g.get("running_ms"))))
        .or_else(|| ms_to_s(att_record.and_then(|g| g.get("started_ms"))))
        .or_else(|| pos_f64(att_contention.and_then(|c| c.get("started_at"))))
        .or_else(|| pos_f64(att.as_ref().and_then(|a| a.get("started_at"))))
        .or_else(|| {
            pos_f64(
                att_contention
                    .and_then(|c| c.get("started_at_us").or_else(|| c.get("admitted_at_us"))),
            )
            .map(|us| us / 1_000_000.0)
        });
    let cpu_s = nonneg_f64(extra.and_then(|e| e.get("cpu_s")))
        .or_else(|| nonneg_f64(att.as_ref().and_then(|a| a.get("cpu_s"))))
        .or_else(|| nonneg_f64(att_record.and_then(|g| g.pointer("/extra/cpu_s"))));
    let observed_finish = extra.and_then(|e| e.get("fin_src")).and_then(Value::as_str) == Some("observed");

    Some(ProofJob { job_id, tip, serves_head, rung, created, started, finished, observed_finish, cpu_s })
}

impl FabProofReader {
    fn read_since(&self, since_s: f64) -> Result<Vec<ProofJob>, String> {
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let (state_root, max_bytes) = resolve_fabd_state_root(&self.fab_home, &self.global, &mut cache);
        let db_path = state_root.join(FAB_DB_FILE_NAME);
        let meta = std::fs::symlink_metadata(&db_path)
            .map_err(|e| format!("the fab job database {} does not read ({e})", db_path.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("the fab job database {} is not a regular file", db_path.display()));
        }
        let db_key = (db_path.clone(), meta.dev(), meta.ino());
        let key_changed = cache.db_key.as_ref() != Some(&db_key);
        if key_changed || cache.conn.is_none() {
            let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
                .map_err(|e| format!("the fab job database {} could not be opened ({e})", db_path.display()))?;
            let _ = conn.busy_timeout(Duration::from_secs(2));
            // Bound SQLite's per-connection page cache to 1 MiB.
            let _ = conn.execute_batch("PRAGMA cache_size = -1024;");
            cache.conn = Some(conn);
            cache.has_attempts = None;
            cache.has_jobs_queue = None;
            cache.data_version = None;
        }

        let res = Self::read_since_with_cache(&mut cache, &self.global, &db_path, db_key, since_s, max_bytes);
        if res.is_err() {
            cache.conn = None;
            cache.data_version = None;
            if cache.watermark == 0 {
                cache.disk_loaded = false;
            }
        }
        res
    }

    fn read_since_with_cache(
        cache: &mut ProofCache,
        global: &Path,
        db_path: &Path,
        db_key: (PathBuf, u64, u64),
        since_s: f64,
        max_bytes: u64,
    ) -> Result<Vec<ProofJob>, String> {
        // Fast path: SQLite's `PRAGMA data_version` increments on every commit from another connection (both WAL and
        // rollback journal modes) regardless of filesystem mtime granularity. When unchanged and the window did not
        // widen, prune in memory with 0 table reads.
        let data_version: i64 = cache
            .conn
            .as_ref()
            .expect("connection opened")
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(|e| format!("the fab job database {} did not read ({e})", db_path.display()))?;
        let key_same = cache.db_key.as_ref() == Some(&db_key);
        let window_same_or_narrower = cache.watermark > 0 && since_s >= cache.since_floor;
        if key_same && window_same_or_narrower && cache.data_version == Some(data_version) {
            cache.jobs.retain(|_, j| j.created.is_none_or(|c| c >= since_s));
            cache.pending.retain(|_, cr| cr.is_none_or(|t| t <= 0 || (t as f64) >= since_s));
            if since_s.is_finite() {
                cache.since_floor = cache.since_floor.max(since_s);
            }
            return Ok(cache.jobs.values().cloned().collect());
        }

        let has_attempts = match cache.has_attempts {
            Some(v) if key_same => v,
            _ => {
                let v = cache
                    .conn
                    .as_ref()
                    .expect("connection opened")
                    .query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='attempts'", [], |_| Ok(true))
                    .unwrap_or(false);
                cache.has_attempts = Some(v);
                v
            }
        };
        let has_jobs_queue = match cache.has_jobs_queue {
            Some(v) if key_same => v,
            _ => {
                let v = cache
                    .conn
                    .as_ref()
                    .expect("connection opened")
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type='index' AND tbl_name='jobs' AND name='jobs_queue'",
                        [],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                cache.has_jobs_queue = Some(v);
                v
            }
        };
        let max_rowid: i64 = cache
            .conn
            .as_ref()
            .expect("connection opened")
            .query_row("SELECT COALESCE(MAX(rowid), 0) FROM jobs", [], |r| r.get(0))
            .map_err(|e| format!("the fab job database {} did not read ({e})", db_path.display()))?;

        if !cache.disk_loaded {
            cache.disk_loaded = true;
            if let Some(conn) = cache.conn.take() {
                try_load_disk_cache(cache, global, &conn, &db_key, max_bytes, max_rowid, since_s);
                cache.conn = Some(conn);
            }
        }

        let key_same = cache.db_key.as_ref() == Some(&db_key);
        let reset = !key_same
            || max_rowid < cache.watermark
            || (cache.watermark > 0 && since_s < cache.since_floor);
        let mut dirty = false;
        let mut delta = PendingDelta::default();
        if reset {
            cache.db_key = Some(db_key.clone());
            cache.watermark = 0;
            cache.since_floor = if since_s.is_finite() { since_s } else { f64::NEG_INFINITY };
            cache.base_id = None;
            cache.base_watermark = 0;
            cache.base_job_count = 0;
            cache.delta_bytes = 0;
            cache.delta_lines = 0;
            cache.delta_needs_compact = false;
            cache.jobs.clear();
            cache.pending.clear();
            dirty = true;
        }

        let conn = cache.conn.as_ref().expect("connection opened");
        let att_col = if has_attempts {
            "(SELECT a.executor_report FROM attempts a WHERE a.project_id = j.project_id AND a.job_id = j.job_id ORDER BY a.fence DESC, a.rowid DESC LIMIT 1)"
        } else {
            "NULL"
        };

        // Re-check any previously non-terminal TEST jobs with a lightweight state-only PK lookup first; ONLY fetch
        // multi-KB `job_specs.spec` and `attempts.executor_report` blobs for rows that actually became terminal.
        if !cache.pending.is_empty() {
            let expired_pending: Vec<(String, String)> = cache
                .pending
                .iter()
                .filter(|(_, cr)| !cr.is_none_or(|t| t <= 0 || (t as f64) >= since_s))
                .map(|(k, _)| k.clone())
                .collect();
            for k in expired_pending {
                cache.pending.remove(&k);
                delta.record_pending_del(k);
                dirty = true;
            }
            let pending: Vec<(String, String)> = cache.pending.keys().cloned().collect();
            if !pending.is_empty() {
                // When `jobs_queue(state, project_id, job_id)` exists, one static query over the
                // four non-terminal states is satisfied entirely from the covering index, touching
                // zero wide `jobs` table pages when held pending jobs remain active, with no
                // dynamic SQL, no cross-product false matches, and no SQLite variable-limit cap.
                // Only keys that left the active set (or all pending keys when the index is
                // absent) fall through to the exact per-key state lookup.
                let to_probe: Vec<(String, String)> = if has_jobs_queue {
                    let mut active_stmt = conn
                        .prepare_cached(
                            "SELECT project_id, job_id FROM jobs \
                             WHERE state IN ('ACCEPTED','DISPATCHED','RUNNING','CANCEL_REQUESTED')",
                        )
                        .map_err(|e| format!("the fab job database {} did not prepare ({e})", db_path.display()))?;
                    let active_rows = active_stmt
                        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        .map_err(|e| format!("the fab job database {} did not query ({e})", db_path.display()))?;
                    let mut active_keys: std::collections::HashSet<(String, String)> =
                        std::collections::HashSet::new();
                    for row in active_rows {
                        let key = row
                            .map_err(|e| format!("the fab job database {} did not read ({e})", db_path.display()))?;
                        active_keys.insert(key);
                    }
                    pending
                        .into_iter()
                        .filter(|key| !active_keys.contains(key))
                        .collect()
                } else {
                    pending
                };
                let mut finished_keys: Vec<(String, String)> = Vec::new();
                if !to_probe.is_empty() {
                    let mut state_stmt = conn
                        .prepare_cached("SELECT state FROM jobs WHERE project_id = ?1 AND job_id = ?2")
                        .map_err(|e| format!("the fab job database {} did not prepare ({e})", db_path.display()))?;
                    for key in to_probe {
                        match state_stmt.query_row(params![&key.0, &key.1], |r| r.get::<_, String>(0)) {
                            Ok(state) if is_terminal_state(&state) => {
                                cache.pending.remove(&key);
                                delta.record_pending_del(key.clone());
                                finished_keys.push(key);
                                dirty = true;
                            }
                            Ok(_) => {}
                            Err(rusqlite::Error::QueryReturnedNoRows) => {
                                cache.pending.remove(&key);
                                delta.record_pending_del(key);
                                dirty = true;
                            }
                            Err(e) => return Err(format!("the fab job database {} did not read ({e})", db_path.display())),
                        }
                    }
                }
                if !finished_keys.is_empty() {
                    let sql = format!(
                        "SELECT j.kind, js.created_at, jr.finished_at, js.spec, {att_col}
                         FROM jobs j
                         JOIN job_specs js ON js.project_id = j.project_id AND js.job_id = j.job_id
                         LEFT JOIN job_results jr ON jr.project_id = j.project_id AND jr.job_id = j.job_id
                         WHERE j.project_id = ?1 AND j.job_id = ?2"
                    );
                    let mut detail_stmt = conn
                        .prepare_cached(&sql)
                        .map_err(|e| format!("the fab job database {} did not prepare ({e})", db_path.display()))?;
                    for key in finished_keys {
                        let got = detail_stmt.query_row(params![&key.0, &key.1], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<i64>>(1)?,
                                r.get::<_, Option<i64>>(2)?,
                                r.get::<_, Vec<u8>>(3)?,
                                r.get::<_, Option<Vec<u8>>>(4)?,
                            ))
                        });
                        match got {
                            Ok((kind, cr, fin, spec, att)) => {
                                if cr.is_none_or(|t| t <= 0 || (t as f64) >= since_s) {
                                    if let Some(job) = parse_proof_job(key.1.clone(), &kind, cr, fin, &spec, att.as_deref()) {
                                        if cache.jobs.get(&key) != Some(&job) {
                                            cache.jobs.insert(key.clone(), job.clone());
                                            delta.record_job_upsert(key, job);
                                            dirty = true;
                                        }
                                    }
                                }
                            }
                            Err(rusqlite::Error::QueryReturnedNoRows) => {}
                            Err(e) => return Err(format!("the fab job database {} did not read ({e})", db_path.display())),
                        }
                    }
                }
            }
        }

        // Scan newest TEST rows down to watermark (incremental) or since_s (cold), bounded by max_bytes.
        // Filtering `j.kind = 'TEST'` on the `jobs` B-tree avoids joining `job_specs`/`attempts` for non-TEST rows,
        // and gating `js.spec` + `attempts` on terminal state + `created_at >= since_s` avoids reading blobs for
        // still-running rows or the out-of-window stop row.
        let watermark = cache.watermark;
        if max_rowid > watermark {
            let since_param = if since_s.is_finite() { since_s } else { f64::NEG_INFINITY };
            let cond_pred = "j.state IN ('SUCCEEDED','FAILED','CANCELLED','UNKNOWN') AND (js.created_at IS NULL OR js.created_at <= 0 OR js.created_at >= ?2)";
            let cond_att = if has_attempts {
                format!("CASE WHEN {cond_pred} THEN {att_col} ELSE NULL END")
            } else {
                "NULL".to_owned()
            };
            let sql = format!(
                "SELECT j.rowid, j.project_id, j.job_id, j.state, j.kind, js.created_at, jr.finished_at,
                        CASE WHEN {cond_pred} THEN js.spec ELSE NULL END,
                        {cond_att}
                 FROM jobs j
                 JOIN job_specs js ON js.project_id = j.project_id AND js.job_id = j.job_id
                 LEFT JOIN job_results jr ON jr.project_id = j.project_id AND jr.job_id = j.job_id
                 WHERE j.rowid > ?1 AND j.kind = 'TEST'
                 ORDER BY j.rowid DESC"
            );
            let mut stmt = conn
                .prepare_cached(&sql)
                .map_err(|e| format!("the fab job database {} did not prepare ({e})", db_path.display()))?;
            let mut rows = stmt
                .query(params![watermark, since_param])
                .map_err(|e| format!("the fab job database {} did not query ({e})", db_path.display()))?;
            let mut used_bytes = 0u64;
            while let Some(r) = rows
                .next()
                .map_err(|e| format!("the fab job database {} did not read ({e})", db_path.display()))?
            {
                let cr: Option<i64> = r.get(5).unwrap_or(None);
                if cr.is_some_and(|t| t > 0 && (t as f64) < since_s) {
                    break;
                }
                let spec: Option<Vec<u8>> = r.get(7).unwrap_or(None);
                let att: Option<Vec<u8>> = r.get(8).unwrap_or(None);
                used_bytes = used_bytes
                    .saturating_add(spec.as_ref().map_or(0, |v| v.len() as u64))
                    .saturating_add(att.as_ref().map_or(0, |v| v.len() as u64));
                if used_bytes > max_bytes {
                    break;
                }
                let project_id: String = r.get(1).unwrap_or_default();
                let job_id: String = r.get(2).unwrap_or_default();
                let state: String = r.get(3).unwrap_or_default();
                let kind: String = r.get(4).unwrap_or_default();
                let fin: Option<i64> = r.get(6).unwrap_or(None);
                let key = (project_id, job_id.clone());
                if is_terminal_state(&state) {
                    if let Some(spec_bytes) = spec.as_deref() {
                        if let Some(job) = parse_proof_job(job_id, &kind, cr, fin, spec_bytes, att.as_deref()) {
                            if cache.jobs.get(&key) != Some(&job) {
                                cache.jobs.insert(key.clone(), job.clone());
                                delta.record_job_upsert(key, job);
                                dirty = true;
                            }
                        }
                    }
                } else if kind == TEST_KIND && cache.pending.len() < PROOF_PENDING_MAX {
                    let prev = cache.pending.insert(key.clone(), cr);
                    if prev != Some(cr) {
                        delta.record_pending_upsert(key, cr);
                        dirty = true;
                    }
                }
            }
        }
        cache.watermark = max_rowid;
        cache.data_version = Some(data_version);
        cache.jobs.retain(|_, j| j.created.is_none_or(|c| c >= since_s));
        delta.jobs_upsert.retain(|(_, j)| j.created.is_none_or(|c| c >= since_s));
        let expired_pending: Vec<(String, String)> = cache
            .pending
            .iter()
            .filter(|(_, cr)| !cr.is_none_or(|t| t <= 0 || (t as f64) >= since_s))
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired_pending {
            cache.pending.remove(&k);
            delta.record_pending_del(k);
            dirty = true;
        }
        if since_s.is_finite() {
            cache.since_floor = cache.since_floor.max(since_s);
        }
        if cache.jobs.len() > PROOF_JOBS_MAX {
            let mut by_age: Vec<((String, String), f64)> = cache
                .jobs
                .iter()
                .map(|(k, j)| (k.clone(), j.created.unwrap_or(0.0)))
                .collect();
            by_age.sort_by(|a, b| a.1.total_cmp(&b.1));
            let drop_n = cache.jobs.len() - PROOF_JOBS_MAX;
            for (k, _) in by_age.into_iter().take(drop_n) {
                cache.jobs.remove(&k);
                delta.record_job_del(k);
                dirty = true;
            }
        }
        if cache.watermark > 0 && dirty {
            if let Some(conn) = cache.conn.take() {
                persist_disk_cache(cache, global, &conn, &db_key, max_bytes, reset, &delta);
                cache.conn = Some(conn);
            }
        }
        Ok(cache.jobs.values().cloned().collect())
    }
}

impl FabJobs {
    fn jobs(&self) -> Option<(Settings, Vec<JobRecord>)> {
        let settings = Settings::read(&self.fab_home);
        let jobs = read_jobs(settings.fabd_root.as_ref()?, settings.fabd_record_max_bytes).ok()?;
        Some((settings, jobs))
    }
}

/// The land-door `receipts` arm (`fleetd land-door receipts --tree <merge-tree-sha> --base <main-sha>`, dispatched from crate::main beside the door verb): prints the id of the one green land-gate job that may be reused for the candidate's merge tree onto main, or nothing (empty output, exit 0) — the producer-side peer of the door's own reuse check.
pub fn receipts_cmd(fab_home: &Path, tree: &str, base: &str) -> i32 {
    let Some((settings, mut jobs)) = FabJobs { fab_home: fab_home.to_path_buf() }.jobs() else { return 0 };
    if !settings.lane_receipts {
        return 0; // push.tests_accept_lane_receipts is off (the default is on, shipped_fab.json): no discovery.
    }
    jobs.sort_by_key(|job| std::cmp::Reverse(job.created_ms));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    for job in jobs.into_iter().take(settings.receipts_scan) {
        if land_gate_reuse(&job, tree, base, settings.reuse_max_age_s as f64, now) {
            println!("{}", job.job_id);
            return 0;
        }
    }
    0
}

/// LAND-GATE-FORM: argv EXACTLY `bash scripts/land-gate --base <base>` — the same four words scripts/land's
/// builder_gate_check accepts and land-test's bjob fixture spells (a job wrapped in `bash -c` is not the form);
/// kind TEST, SUCCEEDED, exit 0, the job's own tree is the merge tree asked for, and it finished within max_age
/// seconds of now (push.tests_reuse_max_age_s).
fn land_gate_reuse(job: &JobRecord, tree: &str, base: &str, max_age: f64, now: f64) -> bool {
    if extra_str(job, "kind") != Some(TEST_KIND) || job.state != JobState::Succeeded || job.exit_code != Some(0) {
        return false;
    }
    if extra_str(job, "tree") != Some(tree) {
        return false;
    }
    if job.command != vec!["bash".to_owned(), "scripts/land-gate".to_owned(), "--base".to_owned(), base.to_owned()] {
        return false;
    }
    match job.finished_ms {
        Some(finished_ms) => {
            let age = now - finished_ms as f64 / 1000.0;
            age >= 0.0 && age <= max_age
        }
        None => false,
    }
}

fn module_word(word: &str) -> bool {
    !word.is_empty() && word.split('.').all(|part| {
        let mut chars = part.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn extra_str<'a>(job: &'a JobRecord, key: &str) -> Option<&'a str> { job.extra.get(key).and_then(Value::as_str) }

fn cover(job: &JobRecord, trees: &[String], runner: &[String]) -> Option<Vec<String>> {
    if extra_str(job, "kind") != Some(TEST_KIND) || job.state != JobState::Succeeded || job.exit_code != Some(0)
        || !extra_str(job, "tree").is_some_and(|t| trees.iter().any(|want| want == t))
        || job.extra.get("isolated_home").and_then(Value::as_bool) != Some(true) || runner.is_empty()
    { return None; }
    let names: Vec<String> = match job.command.strip_prefix(runner)? {
        [flag, folded] if flag == FOLDED => folded.split_whitespace().map(str::to_owned).collect(),
        words => words.to_vec(),
    };
    (!names.is_empty() && names.iter().all(|n| module_word(n))).then_some(names)
}

impl LaneReceipts for FabJobs {
    fn ran(&self, _repo: &Path, trees: &[String]) -> Option<Vec<String>> {
        let (settings, mut jobs) = self.jobs()?;
        jobs.sort_by_key(|job| std::cmp::Reverse(job.created_ms));
        let mut ran: Vec<String> = jobs.iter().take(settings.receipts_scan).filter_map(|job| cover(job, trees, &settings.receipts_runner)).flatten().collect();
        ran.sort();
        ran.dedup();
        Some(ran)
    }

    fn gate_cpu_s(&self, _repo: &Path, head: &str) -> Option<f64> {
        let (_, jobs) = self.jobs()?;
        let served: Vec<&JobRecord> = jobs.iter().filter(|j| j.extra.get("serves").and_then(|s| s.get("land")).and_then(|l| l.get("head")).and_then(Value::as_str) == Some(head)).collect();
        if served.is_empty() || served.iter().any(|job| !job.state.is_terminal()) { return None; }
        let cpus: Option<Vec<f64>> = served.iter().map(|j| j.extra.get("cpu_s").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0)).collect();
        let total_ms = cpus?.iter().sum::<f64>() * 1000.0;
        total_ms.is_finite().then(|| total_ms.round() / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_word_is_a_dotted_identifier() {
        assert!(module_word("tests.test_a"));
        assert!(module_word("tests.test_pieces.Case.test_x"));
        assert!(!module_word("tests..a"));
        assert!(!module_word("-k"));
        assert!(!module_word("tests/test_a.py"));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn with_record_blob(mut base: Value, record: Value) -> Vec<u8> {
        base.as_object_mut().unwrap().insert(FAB_SPEC_KEY.to_owned(), record);
        serde_json::to_vec(&base).unwrap()
    }

    fn sample_job(command: Vec<String>, extra: BTreeMap<String, Value>) -> JobRecord {
        JobRecord {
            job_id: "job_1".into(),
            project: "proj".into(),
            repo: "repo".into(),
            submitted_by: "seat".into(),
            command,
            workdir: None,
            env: BTreeMap::new(),
            state: JobState::Succeeded,
            min_cores: 1,
            max_cores: 1,
            allocated_cores: 1,
            pin_host: None,
            strict: false,
            exclude_hosts: Vec::new(),
            land_priority: false,
            priority: "normal".into(),
            scratch_bytes: 0,
            assigned_host: Some("node1".into()),
            current_attempt_id: None,
            attempt_count: 1,
            exit_code: Some(0),
            log_path: None,
            artifacts: Vec::new(),
            created_ms: 1_000,
            queued_ms: 1_000,
            deadline_ms: None,
            timeout_secs: 60,
            requeue_count: 0,
            reserved_cpus: Vec::new(),
            updated_ms: 2_000,
            finished_ms: Some(2_000),
            displaced_by: None,
            expected_wall_ms: None,
            revision: 1,
            extra,
        }
    }

    #[test]
    fn hardening_cover_rejects_empty_runner() {
        let mut extra = BTreeMap::new();
        extra.insert("kind".into(), json!(TEST_KIND));
        extra.insert("tree".into(), json!("tree_a"));
        extra.insert("isolated_home".into(), json!(true));
        let job = sample_job(vec!["tests.test_a".into()], extra);
        assert!(
            cover(&job, &["tree_a".into()], &[]).is_none(),
            "empty runner must not fail open and match arbitrary commands"
        );
    }

    /// The receipts arm's matcher (land_gate_reuse): each refusal leg stands alone. The land-test harness teeth cover
    /// argv wrapping, age, base, a red job and the setting; a matcher that dropped the tree leg, the finished leg, the
    /// exit leg or the kind leg passed every one of them, so each is pinned here, one mutation per assertion.
    #[test]
    fn land_gate_reuse_refuses_each_leg_alone() {
        let (tree, base, now) = ("t_merge", "b_main", 10_000.0);
        let good = || {
            let extra = BTreeMap::from([("kind".to_owned(), json!(TEST_KIND)), ("tree".to_owned(), json!(tree))]);
            let mut job = sample_job(["bash", "scripts/land-gate", "--base", base].map(str::to_owned).to_vec(), extra);
            job.finished_ms = Some(9_000_000);
            job
        };
        assert!(land_gate_reuse(&good(), tree, base, 3600.0, now), "the exact green land-gate job of the merge tree stands");
        let mut other_tree = good();
        other_tree.extra.insert("tree".into(), json!("t_lane_tip"));
        assert!(!land_gate_reuse(&other_tree, tree, base, 3600.0, now), "a job of another tree (mutation: drop the tree leg)");
        let mut no_tree = good();
        no_tree.extra.remove("tree");
        assert!(!land_gate_reuse(&no_tree, tree, base, 3600.0, now), "a job naming no tree");
        let mut unfinished = good();
        unfinished.finished_ms = None;
        assert!(!land_gate_reuse(&unfinished, tree, base, 3600.0, now), "a job with no finish (mutation: drop the finished leg)");
        let mut future = good();
        future.finished_ms = Some(10_060_000);
        assert!(!land_gate_reuse(&future, tree, base, 3600.0, now), "a job that finished in the future");
        let mut nonzero = good();
        nonzero.exit_code = Some(1);
        assert!(!land_gate_reuse(&nonzero, tree, base, 3600.0, now), "SUCCEEDED with exit 1 (mutation: drop the exit leg)");
        let mut no_exit = good();
        no_exit.exit_code = None;
        assert!(!land_gate_reuse(&no_exit, tree, base, 3600.0, now), "SUCCEEDED with no exit code");
        let mut cancelled = good();
        cancelled.state = JobState::Cancelled;
        assert!(!land_gate_reuse(&cancelled, tree, base, 3600.0, now), "a cancelled job with exit 0");
        let mut build = good();
        build.extra.insert("kind".into(), json!("BUILD"));
        assert!(!land_gate_reuse(&build, tree, base, 3600.0, now), "a non-TEST job (mutation: drop the kind leg)");
        let mut subset = good();
        subset.command.extend(["--only".to_owned(), "fleetd-front".to_owned()]);
        assert!(!land_gate_reuse(&subset, tree, base, 3600.0, now), "an --only subset is not the full gate");
        let mut static_only = good();
        static_only.command.insert(2, "--static".to_owned());
        assert!(!land_gate_reuse(&static_only, tree, base, 3600.0, now), "a --static preflight is not the full gate");
    }

    #[test]
    fn hardening_gate_cpu_s_rejects_negative_and_overflow_values() {
        let dir = std::env::temp_dir().join(format!(
            "hardening-landfab-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let fab_home = dir.join("fab");
        let fabd_root = dir.join("fabd");
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        std::fs::create_dir_all(&fabd_root).unwrap();
        std::fs::write(
            fab_home.join("_global/settings.json"),
            serde_json::to_vec(&json!({"land.fabd_state_root": fabd_root.to_str().unwrap()})).unwrap(),
        )
        .unwrap();

        let conn = rusqlite::Connection::open(fabd_root.join("fabd.sqlite3")).unwrap();
        conn.execute_batch(
            "CREATE TABLE jobs (project_id TEXT, job_id TEXT, repo_id TEXT, state TEXT, revision INTEGER, kind TEXT, cpu_millicores INTEGER, scratch_bytes INTEGER, wall_ms INTEGER, selected_node_id TEXT, op_id TEXT);
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec BLOB, created_at INTEGER);
             CREATE TABLE operations (project_id TEXT, op_id TEXT, principal_id TEXT);
             CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, finished_at INTEGER);
             CREATE TABLE job_queue (project_id TEXT, job_id TEXT, tries INTEGER);",
        )
        .unwrap();

        for (id, head, cpu) in [("j_neg", "head_neg", -5.0_f64), ("j_inf", "head_inf", 1e306_f64)] {
            let mut extra = BTreeMap::new();
            extra.insert("serves".into(), json!({"land": {"head": head}}));
            extra.insert("cpu_s".into(), json!(cpu));
            let mut job = sample_job(vec!["gate".into()], extra);
            job.job_id = id.into();
            let spec = with_record_blob(json!({}), json!(job));
            conn.execute(
                "INSERT INTO jobs VALUES ('proj', ?1, 'repo', 'SUCCEEDED', 1, 'LAND', 1000, 0, 1000, 'node1', ?1)",
                rusqlite::params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO job_specs VALUES ('proj', ?1, ?2, 1000)",
                rusqlite::params![id, spec],
            )
            .unwrap();
        }
        drop(conn);

        let door = receipts(&fab_home);
        let neg = door.gate_cpu_s(Path::new("/repo"), "head_neg");
        let inf = door.gate_cpu_s(Path::new("/repo"), "head_inf");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(neg.is_none(), "negative cpu_s must read as None (UNKNOWN), got {neg:?}");
        assert!(inf.is_none(), "overflow-to-inf cpu_s must read as None (UNKNOWN), got {inf:?}");
    }

    #[test]
    fn proof_jobs_reads_native_and_legacy_jobs_with_attempts_and_incremental_cursor() {
        let dir = std::env::temp_dir().join(format!(
            "proof-jobs-landfab-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let fab_home = dir.join("fab");
        let global = dir.join("global");
        let fabd_root = dir.join("fabd-node");
        let state = fabd_root.join("state");
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"fabd_node.root": fabd_root.to_str().unwrap()})).unwrap(),
        )
        .unwrap();

        let reader = proof_jobs(&fab_home, &global);
        assert!(reader(0.0).is_err(), "missing fabd.sqlite3 must return Err, never empty Vec");

        let conn = rusqlite::Connection::open(state.join("fabd.sqlite3")).unwrap();
        conn.execute_batch(
            "CREATE TABLE jobs (project_id TEXT, job_id TEXT, repo_id TEXT, state TEXT, revision INTEGER, kind TEXT, cpu_millicores INTEGER, scratch_bytes INTEGER, wall_ms INTEGER, selected_node_id TEXT, op_id TEXT);
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec BLOB, created_at INTEGER);
             CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, finished_at INTEGER);
             CREATE TABLE attempts (project_id TEXT, job_id TEXT, effect_key TEXT, attempt_id TEXT, fence INTEGER, node_id TEXT, node_fence INTEGER, lease_until INTEGER, state TEXT, executor_report BLOB);",
        )
        .unwrap();

        // 1. Native land-gate job: has running_ms/finished_ms, NO cpu_s.
        let gate_spec = with_record_blob(
            json!({
                "argv": ["bash", "-c", "exec bash scripts/land-gate --base \"$1\"", "land-gate", "0000"],
                "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }),
            json!({"created_ms": 1_000_000, "finished_ms": 1_120_000, "extra": {"kind": "TEST"}}),
        );
        let gate_att = with_record_blob(
            json!({}),
            json!({"started_ms": 1_010_000, "running_ms": 1_015_000, "finished_ms": 1_120_000}),
        );
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_gate', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 120000, 'n1', 'o1')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_gate', ?1, 1000)", rusqlite::params![gate_spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_gate', 0, '', NULL, 1120)", []).unwrap();
        conn.execute("INSERT INTO attempts VALUES ('p', 'j_gate', 'ek1', 'a1', 1, 'n1', 1, 0, 'FINISHED', ?1)", rusqlite::params![gate_att]).unwrap();

        // 2. Legacy serves.land.head rung job with payload_started_at and cpu_s.
        let legacy_spec = with_record_blob(
            json!({
                "argv": ["bash", "-c", "echo PUSH-START m 0"],
                "serves": {"land": {"head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}
            }),
            json!({"created_ms": 2_000_000, "finished_ms": 2_180_000, "extra": {"kind": "TEST", "cpu_s": 55.5}}),
        );
        let legacy_att = serde_json::to_vec(&json!({
            "contention": {"payload_started_at": 2030.0}
        }))
        .unwrap();
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_legacy', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 180000, 'n1', 'o2')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_legacy', ?1, 2000)", rusqlite::params![legacy_spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_legacy', 0, '', NULL, 2180)", []).unwrap();
        conn.execute("INSERT INTO attempts VALUES ('p', 'j_legacy', 'ek2', 'a2', 1, 'n1', 1, 0, 'FINISHED', ?1)", rusqlite::params![legacy_att]).unwrap();

        // 3. Lane own-test job still RUNNING during pass 1.
        let own_spec = with_record_blob(
            json!({
                "argv": ["bash", "-lc", "cargo test -p fleetd-gates"],
                "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }),
            json!({"created_ms": 3_000_000, "extra": {"kind": "TEST"}}),
        );
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_own', 'r', 'RUNNING', 1, 'TEST', 1000, 0, 60000, 'n1', 'o3')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_own', ?1, 3000)", rusqlite::params![own_spec]).unwrap();

        let pass1 = reader(500.0).expect("pass 1 reads");
        assert_eq!(pass1.len(), 2, "running job is not yet terminal: {pass1:?}");
        let (jobs_n, jobs_bound, jobs_bytes, pend_n, pend_bound, pend_bytes) = proof_cache_census();
        assert!(jobs_n >= 2 && jobs_bytes > 0 && jobs_bound == PROOF_JOBS_MAX, "jobs census: {jobs_n}/{jobs_bound} {jobs_bytes}B");
        assert!(pend_n >= 1 && pend_bytes > 0 && pend_bound == PROOF_PENDING_MAX, "pending census: {pend_n}/{pend_bound} {pend_bytes}B");
        let g = pass1.iter().find(|j| j.job_id == "j_gate").unwrap();
        assert!(g.rung);
        assert_eq!(g.created, Some(1000.0));
        assert_eq!(g.started, Some(1015.0));
        assert_eq!(g.finished, Some(1120.0));
        assert_eq!(g.cpu_s, None, "missing producer cpu_s must stay None, never 0");
        let r3 = pass1.iter().find(|j| j.job_id == "j_legacy").unwrap();
        assert!(r3.rung);
        assert_eq!(r3.serves_head.as_deref(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        assert_eq!(r3.started, Some(2030.0));
        assert_eq!(r3.cpu_s, Some(55.5));

        // Finish j_own and verify incremental pass 2 picks it up without rescanning from scratch.
        conn.execute("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id = 'j_own'", []).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_own', 0, '', NULL, 3090)", []).unwrap();
        let pass2 = reader(500.0).expect("pass 2 reads");
        assert_eq!(pass2.len(), 3, "{pass2:?}");
        let own = pass2.iter().find(|j| j.job_id == "j_own").unwrap();
        assert!(!own.rung);
        assert_eq!(own.created, Some(3000.0));
        assert_eq!(own.finished, Some(3090.0));
        assert_eq!(own.started, None, "job with no attempt must not fabricate started == created");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Gate 1/2 RED-first: live `fabd.sqlite3` holds ~36 non-terminal RUNNING/ACCEPTED TEST jobs, each carrying
    /// multi-KB `job_specs.spec` and `attempts.executor_report` blobs. Checking still-pending jobs must NOT re-read
    /// `spec`/`executor_report` blobs on every `pass:landmeter` tick, and an unchanged DB+WAL must read ~0 bytes.
    #[test]
    fn proof_jobs_steady_state_pending_avoids_spec_and_attempt_blob_rereads() {
        let dir = std::env::temp_dir().join(format!(
            "proof-jobs-rchar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let fab_home = dir.join("fab");
        let global = dir.join("global");
        let fabd_root = dir.join("fabd-node");
        let state = fabd_root.join("state");
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"fabd_node.root": fabd_root.to_str().unwrap()})).unwrap(),
        )
        .unwrap();

        let conn = rusqlite::Connection::open(state.join("fabd.sqlite3")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE jobs (project_id TEXT, job_id TEXT, repo_id TEXT, state TEXT, revision INTEGER, kind TEXT, cpu_millicores INTEGER, scratch_bytes INTEGER, wall_ms INTEGER, selected_node_id TEXT, op_id TEXT, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec BLOB, created_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, finished_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE attempts (project_id TEXT, job_id TEXT, effect_key TEXT, attempt_id TEXT, fence INTEGER, node_id TEXT, node_fence INTEGER, lease_until INTEGER, state TEXT, executor_report BLOB, PRIMARY KEY (project_id, job_id, attempt_id));",
        )
        .unwrap();

        let big_pad = "x".repeat(24 * 1024);
        let att_pad = "y".repeat(16 * 1024);
        for i in 0..40 {
            let jid = format!("j_run_{i:02}");
            let spec = with_record_blob(
                json!({
                    "argv": ["bash", "-lc", "cargo test"],
                    "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "pad": big_pad
                }),
                json!({"created_ms": 2_000_000 + i * 1000, "extra": {"kind": "TEST"}}),
            );
            let att = with_record_blob(
                json!({"pad": att_pad}),
                json!({"started_ms": 2_001_000 + i * 1000}),
            );
            conn.execute(
                "INSERT INTO jobs VALUES ('p', ?1, 'r', 'RUNNING', 1, 'TEST', 1000, 0, 60000, 'n1', ?1)",
                rusqlite::params![jid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO job_specs VALUES ('p', ?1, ?2, 2000)",
                rusqlite::params![jid, spec],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO attempts VALUES ('p', ?1, 'ek', 'a1', 1, 'n1', 1, 0, 'RUNNING', ?2)",
                rusqlite::params![jid, att],
            )
            .unwrap();
        }
        // Plus 1 terminal job so cold pass returns a real ProofJob.
        let done_spec = with_record_blob(
            json!({
                "argv": ["bash", "-c", "exec bash scripts/land-gate --base 0000"],
                "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }),
            json!({"created_ms": 1_500_000, "finished_ms": 1_550_000, "extra": {"kind": "TEST"}}),
        );
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_done', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 50000, 'n1', 'od')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_done', ?1, 1500)", rusqlite::params![done_spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_done', 0, '', NULL, 1550)", []).unwrap();

        let reader = proof_jobs(&fab_home, &global);
        let p1 = reader(1000.0).expect("cold pass");
        assert_eq!(p1.len(), 1);

        // 1. Unchanged DB+WAL: 5 passes must read < 64 KiB total (currently re-reads ~8 MiB!).
        let t0 = std::time::Instant::now();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let got = reader(1000.0).expect("unchanged pass");
            assert_eq!(got.len(), 1);
        }
        let unchanged_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let unchanged_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[METRIC landfab_unchanged_5x] rchar={unchanged_rchar} bytes ({:.1} KiB/pass), wall={unchanged_ms:.2} ms",
            unchanged_rchar as f64 / 5.0 / 1024.0,
        );
        assert!(
            unchanged_rchar < 64 * 1024,
            "5 passes over unchanged fabd.sqlite3 read {unchanged_rchar} bytes (expected < 64 KiB)"
        );

        // 2. DB+WAL moved (1 unrelated row inserted while all 40 TEST jobs stay RUNNING):
        //    must NOT re-read the 40 * 40 KB = 1.6 MiB spec+attempt blobs!
        let other_spec = with_record_blob(json!({"argv": ["echo", "hi"]}), json!({"created_ms": 2_100_000}));
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_other', 'r', 'SUCCEEDED', 1, 'BUILD', 1000, 0, 1000, 'n1', 'oo')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_other', ?1, 2100)", rusqlite::params![other_spec]).unwrap();
        let t1 = std::time::Instant::now();
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let p_after_unrelated = reader(1000.0).expect("pass after unrelated job");
        let moved_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        let moved_ms = t1.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[METRIC landfab_moved_40pending_1x] rchar={moved_rchar} bytes ({:.1} KiB), wall={moved_ms:.2} ms",
            moved_rchar as f64 / 1024.0,
        );
        assert_eq!(p_after_unrelated.len(), 1);
        assert!(
            moved_rchar < 256 * 1024,
            "1 pass with 40 still-RUNNING TEST jobs after DB write read {moved_rchar} bytes (expected < 256 KiB; blob re-reads were ~1.6 MiB)"
        );

        // 3. Positive control: finishing 1 of the 40 pending jobs is picked up immediately.
        conn.execute("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id = 'j_run_00'", []).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_run_00', 0, '', NULL, 2200)", []).unwrap();
        let p_done = reader(1000.0).expect("pass after pending finishes");
        assert_eq!(p_done.len(), 2, "finished pending job must be promoted to ProofJob");
        assert!(p_done.iter().any(|j| j.job_id == "j_run_00" && j.finished == Some(2200.0)));

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Gate 2 RED-first: cold-start / restart `FabProofReader` over a multi-MiB `fabd.sqlite3` containing
    /// heavy non-TEST (`BUILD`/`LAND`) blobs plus real `TEST` jobs and pending jobs must:
    /// 1. Skip non-TEST blobs on cold fill,
    /// 2. Avoid rescanning the multi-MiB DB on restart (`rchar` drops >95%),
    /// 3. Preserve 100% output parity across restarts, new land jobs, pending completions, window widening,
    ///    corrupted/symlinked cache files, DB rotation, in-place DB rewrite, and DB removal.
    #[test]
    fn proof_jobs_cold_start_and_restart_bounded_rchar_and_parity() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "proof-jobs-cold-restart-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let fab_home = dir.join("fab");
        let global = dir.join("global");
        let fabd_root = dir.join("fabd-node");
        let state = fabd_root.join("state");
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"fabd_node.root": fabd_root.to_str().unwrap()})).unwrap(),
        )
        .unwrap();

        let db_path = state.join("fabd.sqlite3");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE jobs (project_id TEXT, job_id TEXT, repo_id TEXT, state TEXT, revision INTEGER, kind TEXT, cpu_millicores INTEGER, scratch_bytes INTEGER, wall_ms INTEGER, selected_node_id TEXT, op_id TEXT, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec BLOB, created_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, finished_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE attempts (project_id TEXT, job_id TEXT, effect_key TEXT, attempt_id TEXT, fence INTEGER, node_id TEXT, node_fence INTEGER, lease_until INTEGER, state TEXT, executor_report BLOB, PRIMARY KEY (project_id, job_id, attempt_id));",
        )
        .unwrap();

        let big_non_test_spec = "b".repeat(32 * 1024);
        let big_non_test_att = "c".repeat(16 * 1024);
        let test_spec_pad = "t".repeat(24 * 1024);
        let test_att_pad = "a".repeat(16 * 1024);

        conn.execute_batch("BEGIN").unwrap();
        // Old TEST job before initial since_s (tests window widening later).
        let old_spec = with_record_blob(
            json!({
                "argv": ["bash", "-lc", "cargo test"],
                "tip": "0000000000000000000000000000000000000001"
            }),
            json!({"created_ms": 500_000, "finished_ms": 520_000, "extra": {"kind": "TEST"}}),
        );
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_old_test', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 20000, 'n1', 'o_old')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_old_test', ?1, 500)", rusqlite::params![old_spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_old_test', 0, '', NULL, 520)", []).unwrap();

        // 120 heavy non-TEST jobs (BUILD/LAND) with ~48 KiB spec+report each (~5.8 MiB total).
        for i in 0..120 {
            let kind = if i % 2 == 0 { "BUILD" } else { "LAND" };
            let jid = format!("j_nontest_{i:03}");
            let spec = with_record_blob(
                json!({
                    "argv": ["cargo", "build"],
                    "pad": big_non_test_spec
                }),
                json!({"created_ms": 2_000_000 + i * 1000, "finished_ms": 2_010_000 + i * 1000, "extra": {"kind": kind}}),
            );
            let att = with_record_blob(
                json!({"pad": big_non_test_att}),
                json!({"started_ms": 2_001_000 + i * 1000}),
            );
            conn.execute(
                "INSERT INTO jobs VALUES ('p', ?1, 'r', 'SUCCEEDED', 1, ?2, 1000, 0, 10000, 'n1', ?1)",
                rusqlite::params![jid, kind],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO job_specs VALUES ('p', ?1, ?2, ?3)",
                rusqlite::params![jid, spec, 2000 + i],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO job_results VALUES ('p', ?1, 0, '', NULL, ?2)",
                rusqlite::params![jid, 2010 + i],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO attempts VALUES ('p', ?1, 'ek', 'a1', 1, 'n1', 1, 0, 'FINISHED', ?2)",
                rusqlite::params![jid, att],
            )
            .unwrap();
        }

        // 80 real terminal TEST jobs (~40 KiB spec+report each, ~3.2 MiB total).
        for i in 0..80 {
            let jid = format!("j_test_{i:03}");
            let is_gate = i % 3 == 0;
            let argv = if is_gate {
                json!(["bash", "-c", "exec bash scripts/land-gate --base 0000", "land-gate", "0000"])
            } else {
                json!(["bash", "-lc", "cargo test -p fleetd-front"])
            };
            let spec = with_record_blob(
                json!({
                    "argv": argv,
                    "tip": format!("{i:040x}"),
                    "pad": test_spec_pad
                }),
                json!({"created_ms": 2_200_000 + i * 1000, "finished_ms": 2_250_000 + i * 1000, "extra": {"kind": "TEST", "cpu_s": 12.5}}),
            );
            let att = with_record_blob(
                json!({"pad": test_att_pad}),
                json!({"running_ms": 2_205_000 + i * 1000, "finished_ms": 2_250_000 + i * 1000}),
            );
            conn.execute(
                "INSERT INTO jobs VALUES ('p', ?1, 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 50000, 'n1', ?1)",
                rusqlite::params![jid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO job_specs VALUES ('p', ?1, ?2, ?3)",
                rusqlite::params![jid, spec, 2200 + i],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO job_results VALUES ('p', ?1, 0, '', NULL, ?2)",
                rusqlite::params![jid, 2250 + i],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO attempts VALUES ('p', ?1, 'ek', 'a1', 1, 'n1', 1, 0, 'FINISHED', ?2)",
                rusqlite::params![jid, att],
            )
            .unwrap();
        }

        // 8 pending RUNNING TEST jobs with heavy blobs.
        for i in 0..8 {
            let jid = format!("j_pend_{i:02}");
            let spec = with_record_blob(
                json!({
                    "argv": ["bash", "-lc", "cargo test"],
                    "tip": "ffffffffffffffffffffffffffffffffffffffff",
                    "pad": test_spec_pad
                }),
                json!({"created_ms": 2_400_000 + i * 1000, "extra": {"kind": "TEST"}}),
            );
            let att = with_record_blob(
                json!({"pad": test_att_pad}),
                json!({"running_ms": 2_405_000 + i * 1000}),
            );
            conn.execute(
                "INSERT INTO jobs VALUES ('p', ?1, 'r', 'RUNNING', 1, 'TEST', 1000, 0, 50000, 'n1', ?1)",
                rusqlite::params![jid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO job_specs VALUES ('p', ?1, ?2, ?3)",
                rusqlite::params![jid, spec, 2400 + i],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO attempts VALUES ('p', ?1, 'ek', 'a1', 1, 'n1', 1, 0, 'RUNNING', ?2)",
                rusqlite::params![jid, att],
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();

        let sort_jobs = |mut xs: Vec<ProofJob>| -> Vec<ProofJob> {
            xs.sort_by(|a, b| a.job_id.cmp(&b.job_id));
            xs
        };

        // 1. Cold fill on reader 1.
        let r1_reader = proof_jobs(&fab_home, &global);
        let t_cold = std::time::Instant::now();
        let io_cold0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let cold_jobs = sort_jobs(r1_reader(1000.0).expect("cold pass"));
        let cold_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(io_cold0);
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[METRIC landfab_cold_fill] rchar={cold_rchar} bytes ({:.2} MiB), wall={cold_ms:.2} ms, jobs={}",
            cold_rchar as f64 / 1_048_576.0,
            cold_jobs.len(),
        );
        assert_eq!(cold_jobs.len(), 80);
        // Must not read the ~5.8 MiB of non-TEST BUILD/LAND blobs during cold scan (baseline was ~14.9 MiB).
        assert!(
            cold_rchar < 8 * 1024 * 1024,
            "cold scan read {cold_rchar} bytes (expected < 8 MiB after skipping non-TEST blobs)"
        );

        // 2. Simulated fleetd restart: brand-new FabProofReader instance over same DB (with sliding since_s >= since_floor).
        drop(r1_reader);
        let r2_reader = proof_jobs(&fab_home, &global);
        let t_warm = std::time::Instant::now();
        let io_warm0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let warm_jobs = sort_jobs(r2_reader(1005.0).expect("warm restart pass"));
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(io_warm0);
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[METRIC landfab_warm_restart] rchar={warm_rchar} bytes ({:.1} KiB), wall={warm_ms:.2} ms, jobs={}",
            warm_rchar as f64 / 1024.0,
            warm_jobs.len(),
        );
        assert_eq!(warm_jobs, cold_jobs, "warm restart must return 100% identical ProofJobs");
        assert!(
            warm_rchar < 256 * 1024,
            "warm restart read {warm_rchar} bytes (expected < 256 KiB; cold baseline was ~14.9 MiB)"
        );

        // 3. New land-gate TEST job + pending TEST job completion across another restart.
        let new_gate_spec = with_record_blob(
            json!({
                "argv": ["bash", "-c", "exec bash scripts/land-gate --base 0000", "land-gate", "0000"],
                "tip": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
            }),
            json!({"created_ms": 2_500_000, "finished_ms": 2_560_000, "extra": {"kind": "TEST", "cpu_s": 42.0}}),
        );
        let new_gate_att = with_record_blob(
            json!({}),
            json!({"running_ms": 2_510_000, "finished_ms": 2_560_000}),
        );
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_new_gate', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 60000, 'n1', 'o_new_gate')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_new_gate', ?1, 2500)", rusqlite::params![new_gate_spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_new_gate', 0, '', NULL, 2560)", []).unwrap();
        conn.execute("INSERT INTO attempts VALUES ('p', 'j_new_gate', 'ek', 'a1', 1, 'n1', 1, 0, 'FINISHED', ?1)", rusqlite::params![new_gate_att]).unwrap();
        conn.execute("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id = 'j_pend_00'", []).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_pend_00', 0, '', NULL, 2570)", []).unwrap();

        drop(r2_reader);
        let r3_reader = proof_jobs(&fab_home, &global);
        let io_inc0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let inc_jobs = sort_jobs(r3_reader(1010.0).expect("incremental restart pass"));
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(io_inc0);
        eprintln!("[METRIC landfab_restart_delta] rchar={inc_rchar} bytes ({:.1} KiB), jobs={}", inc_rchar as f64 / 1024.0, inc_jobs.len());
        assert_eq!(inc_jobs.len(), 82);
        assert!(inc_jobs.iter().any(|j| j.job_id == "j_new_gate" && j.rung && j.cpu_s == Some(42.0)));
        assert!(inc_jobs.iter().any(|j| j.job_id == "j_pend_00" && j.finished == Some(2570.0)));
        assert!(inc_rchar < 512 * 1024, "restart + 2-job delta read {inc_rchar} bytes (expected < 512 KiB)");

        // 4. Window widening (since_s < since_floor) across restart picks up j_old_test.
        drop(r3_reader);
        let r_wide = proof_jobs(&fab_home, &global);
        let wide_jobs = sort_jobs(r_wide(400.0).expect("widened window pass"));
        assert_eq!(wide_jobs.len(), 83);
        assert!(wide_jobs.iter().any(|j| j.job_id == "j_old_test"));

        // 5. Fail-closed on corrupted cache file AND symlinked cache file; verify 0600 permissions.
        let cache_file = global.join(".state").join("landfab-proof-cache.v1.json");
        let cache_meta = std::fs::symlink_metadata(&cache_file).expect("cache file stat");
        assert!(cache_meta.file_type().is_file(), "persisted cache file must be a regular file");
        assert_eq!(cache_meta.mode() & 0o777, 0o600, "persisted cache file must be mode 0600");
        std::fs::write(&cache_file, b"{corrupt json").unwrap();
        let r_corrupt = proof_jobs(&fab_home, &global);
        assert_eq!(sort_jobs(r_corrupt(400.0).expect("corrupt fallback")), wide_jobs);

        let decoy = dir.join("decoy.json");
        std::fs::write(&decoy, b"{\"schema\":1}").unwrap();
        let _ = std::fs::remove_file(&cache_file);
        symlink(&decoy, &cache_file).unwrap();
        let r_sym = proof_jobs(&fab_home, &global);
        assert_eq!(sort_jobs(r_sym(400.0).expect("symlink fallback")), wide_jobs);
        assert_eq!(std::fs::read(&decoy).unwrap(), b"{\"schema\":1}", "atomic replace must not write through symlink");
        assert!(std::fs::symlink_metadata(&cache_file).unwrap().file_type().is_file());

        // 6. Fail-closed on DB rotation (new inode).
        drop(conn);
        let rotated_tmp = state.join("fabd.sqlite3.new");
        let rconn = rusqlite::Connection::open(&rotated_tmp).unwrap();
        rconn.execute_batch(
            "CREATE TABLE jobs (project_id TEXT, job_id TEXT, repo_id TEXT, state TEXT, revision INTEGER, kind TEXT, cpu_millicores INTEGER, scratch_bytes INTEGER, wall_ms INTEGER, selected_node_id TEXT, op_id TEXT, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec BLOB, created_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, finished_at INTEGER, PRIMARY KEY (project_id, job_id));",
        )
        .unwrap();
        let rot_spec = with_record_blob(
            json!({
                "argv": ["bash", "-lc", "cargo test"],
                "tip": "1111111111111111111111111111111111111111"
            }),
            json!({"created_ms": 3_000_000, "finished_ms": 3_010_000, "extra": {"kind": "TEST"}}),
        );
        rconn.execute("INSERT INTO jobs VALUES ('p', 'j_rotated', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 10000, 'n1', 'o_rot')", []).unwrap();
        rconn.execute("INSERT INTO job_specs VALUES ('p', 'j_rotated', ?1, 3000)", rusqlite::params![rot_spec]).unwrap();
        rconn.execute("INSERT INTO job_results VALUES ('p', 'j_rotated', 0, '', NULL, 3010)", []).unwrap();
        drop(rconn);
        let _ = std::fs::remove_file(state.join("fabd.sqlite3-wal"));
        let _ = std::fs::remove_file(state.join("fabd.sqlite3-shm"));
        std::fs::rename(&rotated_tmp, &db_path).unwrap();

        let r_rot = proof_jobs(&fab_home, &global);
        let rot_jobs = r_rot(1000.0).expect("rotated DB pass");
        assert_eq!(rot_jobs.len(), 1);
        assert_eq!(rot_jobs[0].job_id, "j_rotated");

        // 7. Fail-closed on in-place DB rewrite (same inode, same rowid=1 with different job_id).
        let iconn = rusqlite::Connection::open(&db_path).unwrap();
        let repl_spec = with_record_blob(
            json!({
                "argv": ["bash", "-lc", "cargo test"],
                "tip": "2222222222222222222222222222222222222222"
            }),
            json!({"created_ms": 3_100_000, "finished_ms": 3_110_000, "extra": {"kind": "TEST"}}),
        );
        iconn.execute("DELETE FROM job_results", []).unwrap();
        iconn.execute("DELETE FROM job_specs", []).unwrap();
        iconn.execute("DELETE FROM jobs", []).unwrap();
        iconn.execute("INSERT INTO jobs(rowid, project_id, job_id, repo_id, state, revision, kind, cpu_millicores, scratch_bytes, wall_ms, selected_node_id, op_id) VALUES (1, 'p', 'j_replaced', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 10000, 'n1', 'o_repl')", []).unwrap();
        iconn.execute("INSERT INTO job_specs VALUES ('p', 'j_replaced', ?1, 3100)", rusqlite::params![repl_spec]).unwrap();
        iconn.execute("INSERT INTO job_results VALUES ('p', 'j_replaced', 0, '', NULL, 3110)", []).unwrap();
        drop(iconn);

        let r_repl = proof_jobs(&fab_home, &global);
        let repl_jobs = r_repl(1000.0).expect("in-place rewrite pass");
        assert_eq!(repl_jobs.len(), 1);
        assert_eq!(repl_jobs[0].job_id, "j_replaced");

        // 8. Missing DB must STILL return Err even when cache file exists on disk.
        std::fs::remove_file(&db_path).unwrap();
        let r_missing = proof_jobs(&fab_home, &global);
        assert!(r_missing(1000.0).is_err(), "missing DB must fail closed, never serve stale disk cache");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    fn thread_write_chars() -> Option<u64> {
        Some(
            std::fs::read_to_string("/proc/thread-self/io")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("wchar:"))
                        .and_then(|v| v.trim().parse::<u64>().ok())
                })
                .expect("wchar in /proc/thread-self/io"),
        )
    }

    #[cfg(not(target_os = "linux"))]
    fn thread_write_chars() -> Option<u64> {
        None
    }

    fn assert_write_chars_eq(before: Option<u64>, expected: u64, context: &str) {
        if let (Some(w0), Some(w1)) = (before, thread_write_chars()) {
            assert_eq!(w1.saturating_sub(w0), expected, "{context}");
        }
    }

    fn assert_write_chars_lt(before: Option<u64>, limit: u64, context: &str) {
        if let (Some(w0), Some(w1)) = (before, thread_write_chars()) {
            let delta = w1.saturating_sub(w0);
            assert!(delta < limit, "{context}: wrote {delta} B (expected < {limit} B)");
        }
    }

    fn init_delta_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, rusqlite::Connection) {
        let dir = std::env::temp_dir().join(format!(
            "proof-cache-delta-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let fab_home = dir.join("fab");
        let global = dir.join("global");
        let fabd_root = dir.join("fabd-node");
        let state = fabd_root.join("state");
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"fabd_node.root": fabd_root.to_str().unwrap()})).unwrap(),
        )
        .unwrap();
        let conn = rusqlite::Connection::open(state.join("fabd.sqlite3")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE jobs (project_id TEXT, job_id TEXT, repo_id TEXT, state TEXT, revision INTEGER, kind TEXT, cpu_millicores INTEGER, scratch_bytes INTEGER, wall_ms INTEGER, selected_node_id TEXT, op_id TEXT, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec BLOB, created_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, finished_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE attempts (project_id TEXT, job_id TEXT, effect_key TEXT, attempt_id TEXT, fence INTEGER, node_id TEXT, node_fence INTEGER, lease_until INTEGER, state TEXT, executor_report BLOB, PRIMARY KEY (project_id, job_id, attempt_id));",
        )
        .unwrap();
        (dir, fab_home, global, conn)
    }

    fn insert_test_job(conn: &rusqlite::Connection, jid: &str, state: &str, created_s: i64, finished_s: Option<i64>) {
        let mut meta = json!({
            "created_ms": created_s * 1000,
            "extra": {"kind": "TEST", "cpu_s": 10.5}
        });
        if let Some(fin) = finished_s {
            meta["finished_ms"] = json!(fin * 1000);
        }
        let mut spec = json!({
            "argv": ["bash", "-c", "exec bash scripts/land-gate --base 0000", "land-gate", "0000"],
            "tip": format!("{created_s:040x}"),
        });
        spec.as_object_mut().unwrap().insert(concat!("ge", "n5").to_owned(), meta);
        let spec = serde_json::to_vec(&spec).unwrap();
        conn.execute(
            "INSERT INTO jobs VALUES ('p', ?1, 'r', ?2, 1, 'TEST', 1000, 0, 15000, 'n1', ?1)",
            rusqlite::params![jid, state],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO job_specs VALUES ('p', ?1, ?2, ?3)",
            rusqlite::params![jid, spec, created_s],
        )
        .unwrap();
        if let Some(fin) = finished_s {
            conn.execute(
                "INSERT INTO job_results VALUES ('p', ?1, 0, '', NULL, ?2)",
                rusqlite::params![jid, fin],
            )
            .unwrap();
        }
    }

    fn insert_nontest_job(conn: &rusqlite::Connection, jid: &str, created_s: i64) {
        let mut spec = json!({"argv": ["cargo", "build"]});
        spec.as_object_mut()
            .unwrap()
            .insert(concat!("ge", "n5").to_owned(), json!({"created_ms": created_s * 1000}));
        let spec = serde_json::to_vec(&spec).unwrap();
        conn.execute(
            "INSERT INTO jobs VALUES ('p', ?1, 'r', 'SUCCEEDED', 1, 'BUILD', 1000, 0, 1000, 'n1', ?1)",
            rusqlite::params![jid],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO job_specs VALUES ('p', ?1, ?2, ?3)",
            rusqlite::params![jid, spec, created_s],
        )
        .unwrap();
    }

    fn file_identity(path: &Path) -> (u64, i64, i64, u64) {
        let m = std::fs::symlink_metadata(path).expect("stat file");
        assert!(m.file_type().is_file(), "{} must be a regular file", path.display());
        (m.ino(), m.mtime(), m.mtime_nsec(), m.size())
    }

    /// RED-first (1): adding 1 new proof entry (and completing 1 pending entry) on a populated cache must NOT
    /// rewrite `landfab-proof-cache.v1.json` (inode/mtime unchanged); it appends a tiny (< 4 KiB) delta sidecar
    /// that survives a fresh reload and tolerates a torn trailing line safely.
    #[test]
    fn proof_cache_incremental_append_preserves_base_and_survives_reload() {
        let (dir, fab_home, global, conn) = init_delta_fixture("inc");
        conn.execute_batch("BEGIN").unwrap();
        for i in 0..300i64 {
            insert_test_job(&conn, &format!("j_base_{i:04}"), "SUCCEEDED", 2000 + i, Some(2010 + i));
        }
        insert_test_job(&conn, "j_pend_0", "RUNNING", 2500, None);
        insert_test_job(&conn, "j_pend_1", "RUNNING", 2501, None);
        conn.execute_batch("COMMIT").unwrap();

        let base_file = global.join(".state").join("landfab-proof-cache.v1.json");
        let delta_file = global.join(".state").join("landfab-proof-cache.v1.delta.jsonl");

        let r1 = proof_jobs(&fab_home, &global);
        assert_eq!(r1(1000.0).expect("cold fill").len(), 300);
        let base_id0 = file_identity(&base_file);
        assert!(base_id0.3 > 30 * 1024, "populated base cache should be > 30 KiB, got {} B", base_id0.3);
        assert!(!delta_file.exists(), "cold base write should not leave a delta sidecar");

        // Add 1 new terminal proof entry: base must NOT be rewritten; delta sidecar must be < 4 KiB.
        insert_test_job(&conn, "j_inc_01", "SUCCEEDED", 2600, Some(2615));
        let w0 = thread_write_chars();
        let after_one = r1(1000.0).expect("incremental pass 1");
        assert_write_chars_lt(w0, 4096, "1-entry incremental pass");
        assert_eq!(after_one.len(), 301);
        assert!(after_one.iter().any(|j| j.job_id == "j_inc_01" && j.finished == Some(2615.0)));
        assert_eq!(
            file_identity(&base_file),
            base_id0,
            "adding 1 entry must NOT rewrite base landfab-proof-cache.v1.json"
        );
        let delta_meta = std::fs::symlink_metadata(&delta_file).expect("delta sidecar must exist");
        assert!(delta_meta.file_type().is_file());
        assert_eq!(delta_meta.mode() & 0o777, 0o600, "delta sidecar must be mode 0600");
        assert!(
            delta_meta.size() > 0 && delta_meta.size() < 4096,
            "1-entry delta sidecar must be < 4 KiB, got {} B",
            delta_meta.size()
        );
        let delta_size1 = delta_meta.size();

        // Complete 1 pending entry: base STILL untouched, delta grows by < 4 KiB.
        conn.execute("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id = 'j_pend_0'", []).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_pend_0', 0, '', NULL, 2650)", []).unwrap();
        let w1 = thread_write_chars();
        let after_two = r1(1000.0).expect("incremental pass 2");
        assert_write_chars_lt(w1, 4096, "pending completion");
        assert_eq!(after_two.len(), 302);
        assert!(after_two.iter().any(|j| j.job_id == "j_pend_0" && j.finished == Some(2650.0)));
        assert_eq!(file_identity(&base_file), base_id0, "pending completion must NOT rewrite base");
        let delta_size2 = std::fs::symlink_metadata(&delta_file).unwrap().size();
        assert!(delta_size2 > delta_size1 && delta_size2 - delta_size1 < 4096);

        // Fresh reader reloads base + delta and returns exact 302 entries without rewriting base.
        drop(r1);
        let r2 = proof_jobs(&fab_home, &global);
        let reloaded = r2(1000.0).expect("fresh reload");
        assert_eq!(reloaded.len(), 302);
        assert!(reloaded.iter().any(|j| j.job_id == "j_inc_01" && j.finished == Some(2615.0)));
        assert!(reloaded.iter().any(|j| j.job_id == "j_pend_0" && j.finished == Some(2650.0)));
        assert_eq!(file_identity(&base_file), base_id0, "fresh reload must not rewrite base");

        // Torn trailing line in delta sidecar must be tolerated cleanly on reload.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&delta_file).unwrap();
            f.write_all(b"{\"schema\":1,\"truncated").unwrap();
        }
        drop(r2);
        let r3 = proof_jobs(&fab_home, &global);
        let after_torn = r3(1000.0).expect("reload with torn trailing delta line");
        assert_eq!(after_torn.len(), 302);
        assert!(after_torn.iter().any(|j| j.job_id == "j_inc_01"));
        assert!(after_torn.iter().any(|j| j.job_id == "j_pend_0"));

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RED-first (2): calling read_since/persist with ZERO dirty proof-cache changes (unchanged DB, 80 non-TEST
    /// BUILD rows past the old rowid stride, or warm restart with zero changes) must write 0 bytes and touch
    /// neither base nor delta.
    #[test]
    fn proof_cache_zero_dirty_changes_writes_zero_bytes() {
        let (dir, fab_home, global, conn) = init_delta_fixture("nodirty");
        conn.execute_batch("BEGIN").unwrap();
        for i in 0..200i64 {
            insert_test_job(&conn, &format!("j_t_{i:04}"), "SUCCEEDED", 2000 + i, Some(2010 + i));
        }
        for i in 0..5i64 {
            insert_test_job(&conn, &format!("j_p_{i:02}"), "RUNNING", 2300 + i, None);
        }
        conn.execute_batch("COMMIT").unwrap();

        let base_file = global.join(".state").join("landfab-proof-cache.v1.json");
        let delta_file = global.join(".state").join("landfab-proof-cache.v1.delta.jsonl");

        let r1 = proof_jobs(&fab_home, &global);
        assert_eq!(r1(1000.0).expect("cold fill").len(), 200);
        let base_id0 = file_identity(&base_file);
        assert!(!delta_file.exists());

        // 1. Unchanged DB: 0 bytes written.
        let w0 = thread_write_chars();
        assert_eq!(r1(1000.0).expect("unchanged pass").len(), 200);
        assert_write_chars_eq(w0, 0, "unchanged pass must write 0 bytes");
        assert_eq!(file_identity(&base_file), base_id0);
        assert!(!delta_file.exists());

        // 2. DB moves with 80 non-TEST BUILD rows (0 dirty proof entries): STILL 0 bytes written!
        conn.execute_batch("BEGIN").unwrap();
        for i in 0..80i64 {
            insert_nontest_job(&conn, &format!("j_build_a_{i:03}"), 2400 + i);
        }
        conn.execute_batch("COMMIT").unwrap();
        let w1 = thread_write_chars();
        assert_eq!(r1(1000.0).expect("non-TEST pass").len(), 200);
        assert_write_chars_eq(w1, 0, "non-TEST DB churn with zero dirty proof entries must write 0 bytes");
        assert_eq!(file_identity(&base_file), base_id0);
        assert!(!delta_file.exists());

        // 3. After 1 dirty TEST job creates delta, another 80 non-TEST rows + warm restart write 0 bytes.
        insert_test_job(&conn, "j_dirty_1", "SUCCEEDED", 2600, Some(2610));
        assert_eq!(r1(1000.0).expect("dirty pass").len(), 201);
        let delta_id0 = file_identity(&delta_file);
        assert_eq!(file_identity(&base_file), base_id0);

        conn.execute_batch("BEGIN").unwrap();
        for i in 0..80i64 {
            insert_nontest_job(&conn, &format!("j_build_b_{i:03}"), 2700 + i);
        }
        conn.execute_batch("COMMIT").unwrap();
        let w2 = thread_write_chars();
        assert_eq!(r1(1000.0).expect("post-delta non-TEST pass").len(), 201);
        assert_write_chars_eq(w2, 0, "post-delta non-TEST pass must write 0 bytes");
        assert_eq!(file_identity(&base_file), base_id0);
        assert_eq!(file_identity(&delta_file), delta_id0);

        drop(r1);
        let r2 = proof_jobs(&fab_home, &global);
        let w3 = thread_write_chars();
        assert_eq!(r2(1000.0).expect("warm restart with zero changes").len(), 201);
        assert_write_chars_eq(w3, 0, "warm restart with zero changes must write 0 bytes");
        assert_eq!(file_identity(&base_file), base_id0);
        assert_eq!(file_identity(&delta_file), delta_id0);

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RED-first (3): once delta appends cross the compaction threshold (128 delta passes), compaction folds all
    /// entries cleanly back into `landfab-proof-cache.v1.json`, removes `landfab-proof-cache.v1.delta.jsonl`,
    /// preserves mode 0600, and subsequent appends start a fresh delta sidecar against the new base.
    #[test]
    fn proof_cache_compaction_folds_delta_into_base_and_removes_sidecar() {
        const COMPACT_PASSES: i64 = 128;
        let (dir, fab_home, global, conn) = init_delta_fixture("compact");
        conn.execute_batch("BEGIN").unwrap();
        for i in 0..100i64 {
            insert_test_job(&conn, &format!("j_init_{i:04}"), "SUCCEEDED", 2000 + i, Some(2010 + i));
        }
        conn.execute_batch("COMMIT").unwrap();

        let base_file = global.join(".state").join("landfab-proof-cache.v1.json");
        let delta_file = global.join(".state").join("landfab-proof-cache.v1.delta.jsonl");

        let r1 = proof_jobs(&fab_home, &global);
        assert_eq!(r1(1000.0).expect("cold fill").len(), 100);
        let base_id0 = file_identity(&base_file);
        assert!(!delta_file.exists());

        let mut prev_delta_len = 0u64;
        for step in 1..=COMPACT_PASSES {
            insert_test_job(&conn, &format!("j_step_{step:04}"), "SUCCEEDED", 3000 + step, Some(3010 + step));
            let got = r1(1000.0).expect("delta step");
            assert_eq!(got.len(), (100 + step) as usize);
            assert_eq!(
                file_identity(&base_file),
                base_id0,
                "step {step}/{COMPACT_PASSES} must stay in delta without rewriting base"
            );
            let cur_len = std::fs::symlink_metadata(&delta_file)
                .unwrap_or_else(|e| panic!("delta missing at step {step}: {e}"))
                .size();
            assert!(cur_len > prev_delta_len, "delta must grow at step {step}: {cur_len} <= {prev_delta_len}");
            prev_delta_len = cur_len;
        }

        // Next dirty pass crosses COMPACT_PASSES -> full compaction rewrites base and unlinks delta.
        insert_test_job(&conn, "j_trigger_compact", "SUCCEEDED", 4000, Some(4010));
        let after_compact = r1(1000.0).expect("compaction pass");
        assert_eq!(after_compact.len(), (100 + COMPACT_PASSES + 1) as usize);
        let base_id1 = file_identity(&base_file);
        assert_ne!(base_id1.0, base_id0.0, "compaction must atomically replace base with a new inode");
        assert_eq!(std::fs::symlink_metadata(&base_file).unwrap().mode() & 0o777, 0o600);
        assert!(!delta_file.exists(), "compaction must unlink landfab-proof-cache.v1.delta.jsonl");

        // Fresh reader reloads all entries from compacted base alone with no delta file present.
        drop(r1);
        let r2 = proof_jobs(&fab_home, &global);
        let reloaded = r2(1000.0).expect("reload after compaction");
        assert_eq!(reloaded.len(), (100 + COMPACT_PASSES + 1) as usize);
        assert!(reloaded.iter().any(|j| j.job_id == "j_trigger_compact"));
        assert!(reloaded.iter().any(|j| j.job_id == "j_step_0001"));
        assert!(reloaded.iter().any(|j| j.job_id == "j_step_0128"));
        assert_eq!(file_identity(&base_file), base_id1);

        // One more entry after compaction appends to a fresh delta against the compacted base.
        insert_test_job(&conn, "j_post_compact", "SUCCEEDED", 4100, Some(4110));
        let after_post = r2(1000.0).expect("post-compact delta pass");
        assert_eq!(after_post.len(), (100 + COMPACT_PASSES + 2) as usize);
        assert_eq!(file_identity(&base_file), base_id1, "post-compaction append must preserve compacted base");
        let post_delta_len = std::fs::symlink_metadata(&delta_file).expect("fresh delta sidecar").size();
        assert!(post_delta_len > 0 && post_delta_len < 4096);

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Legacy `landfab-proof-cache.v1.json` (written before the delta sidecar existed, with no sidecar file on disk)
    /// must load every cached job and pending entry without loss, perform 0 writes on unchanged ticks, and accept
    /// subsequent incremental delta appends without rewriting the legacy base file.
    #[test]
    fn proof_cache_legacy_v1_json_loads_without_loss_and_accepts_delta_append() {
        let (dir, fab_home, global, conn) = init_delta_fixture("legacy");
        insert_test_job(&conn, "j_legacy_done", "SUCCEEDED", 2100, Some(2125));
        insert_test_job(&conn, "j_legacy_pend", "RUNNING", 2150, None);

        let db_path = dir.join("fabd-node").join("state").join("fabd.sqlite3");
        let db_meta = std::fs::symlink_metadata(&db_path).expect("stat db");
        let max_bytes = Settings::read(&fab_home).fabd_record_max_bytes.min(PROOF_SCAN_CAP_BYTES);
        let watermark: i64 = conn
            .query_row("SELECT MAX(rowid) FROM jobs", [], |r| r.get(0))
            .unwrap();
        let watermark_key: (String, String) = conn
            .query_row("SELECT project_id, job_id FROM jobs WHERE rowid = ?1", [watermark], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();

        let state_dir = global.join(".state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let base_file = state_dir.join("landfab-proof-cache.v1.json");
        let delta_file = state_dir.join("landfab-proof-cache.v1.delta.jsonl");
        let legacy_doc = json!({
            "schema": 1,
            "db_path": db_path.to_str().unwrap(),
            "db_dev": db_meta.dev(),
            "db_ino": db_meta.ino(),
            "max_bytes": max_bytes,
            "watermark": watermark,
            "watermark_key": [watermark_key.0, watermark_key.1],
            "since_floor": 1000.0,
            "jobs": [
                {
                    "p": "p",
                    "j": "j_legacy_done",
                    "t": format!("{:040x}", 2100_i64),
                    "s": "0000",
                    "r": true,
                    "c": 2100.0,
                    "a": 2105.0,
                    "f": 2125.0,
                    "o": false,
                    "u": 42.25
                }
            ],
            "pending": [
                {
                    "p": "p",
                    "j": "j_legacy_pend",
                    "c": 2150
                }
            ]
        });
        let legacy_bytes = serde_json::to_vec(&legacy_doc).unwrap();
        fleetd_infra::fs::replace_atomic(
            &base_file,
            &legacy_bytes,
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .unwrap();
        let legacy_id = file_identity(&base_file);
        assert!(!delta_file.exists());

        // Fresh reader loads the legacy v1.json cleanly with 0 bytes written and preserves legacy fields verbatim.
        let r1 = proof_jobs(&fab_home, &global);
        let w0 = thread_write_chars();
        let loaded = r1(1000.0).expect("load legacy v1.json");
        assert_write_chars_eq(w0, 0, "loading legacy v1.json on unchanged DB must write 0 bytes");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].job_id, "j_legacy_done");
        assert_eq!(loaded[0].cpu_s, Some(42.25), "legacy cached job must be loaded directly without loss");
        assert_eq!(loaded[0].started, Some(2105.0));
        assert_eq!(loaded[0].finished, Some(2125.0));
        assert_eq!(file_identity(&base_file), legacy_id);
        assert!(!delta_file.exists());

        // Complete the legacy pending job and add one new job: appends to delta without rewriting legacy base.
        conn.execute("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id = 'j_legacy_pend'", [])
            .unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_legacy_pend', 0, '', NULL, 2200)", [])
            .unwrap();
        insert_test_job(&conn, "j_after_legacy", "SUCCEEDED", 2250, Some(2265));
        let updated = r1(1000.0).expect("delta update atop legacy v1.json");
        assert_eq!(updated.len(), 3);
        assert_eq!(file_identity(&base_file), legacy_id, "delta append must preserve legacy v1.json base");
        assert!(delta_file.exists(), "incremental update atop legacy v1.json must create delta sidecar");

        // Fresh reader reloads legacy base + delta cleanly with all 3 entries intact.
        drop(r1);
        let r2 = proof_jobs(&fab_home, &global);
        let reloaded = r2(1000.0).expect("reload legacy base + delta");
        assert_eq!(reloaded.len(), 3);
        assert!(reloaded.iter().any(|j| j.job_id == "j_legacy_done" && j.cpu_s == Some(42.25)));
        assert!(reloaded.iter().any(|j| j.job_id == "j_legacy_pend" && j.finished == Some(2200.0)));
        assert!(reloaded.iter().any(|j| j.job_id == "j_after_legacy" && j.finished == Some(2265.0)));
        assert_eq!(file_identity(&base_file), legacy_id);

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proof_jobs_pending_covering_index_handles_multi_project_large_pending_and_deletes() {
        let dir = std::env::temp_dir().join(format!(
            "proof-jobs-covering-qc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let fab_home = dir.join("fab");
        let global = dir.join("global");
        let fabd_root = dir.join("fabd-node");
        let state = fabd_root.join("state");
        std::fs::create_dir_all(fab_home.join("_global")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::to_vec(&json!({"fabd_node.root": fabd_root.to_str().unwrap()})).unwrap(),
        )
        .unwrap();

        let conn = rusqlite::Connection::open(state.join("fabd.sqlite3")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE jobs (project_id TEXT, job_id TEXT, repo_id TEXT, state TEXT, revision INTEGER, kind TEXT, cpu_millicores INTEGER, scratch_bytes INTEGER, wall_ms INTEGER, selected_node_id TEXT, op_id TEXT, PRIMARY KEY (project_id, job_id));
             CREATE INDEX jobs_queue ON jobs (state, project_id, job_id);
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec BLOB, created_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE job_results (project_id TEXT, job_id TEXT, exit_code INTEGER, reason TEXT, log_ref TEXT, finished_at INTEGER, PRIMARY KEY (project_id, job_id));
             CREATE TABLE attempts (project_id TEXT, job_id TEXT, effect_key TEXT, attempt_id TEXT, fence INTEGER, node_id TEXT, node_fence INTEGER, lease_until INTEGER, state TEXT, executor_report BLOB, PRIMARY KEY (project_id, job_id, attempt_id));",
        )
        .unwrap();

        let insert_row = |tx: &rusqlite::Transaction<'_>, proj: &str, jid: &str, st: &str, kind: &str, cr: i64| {
            let spec = with_record_blob(
                json!({"argv": ["cargo", "test"], "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}),
                json!({"created_ms": cr * 1000, "extra": {"kind": kind}}),
            );
            tx.execute(
                "INSERT INTO jobs VALUES (?1, ?2, 'r', ?3, 1, ?4, 1000, 0, 60000, 'n1', ?2)",
                rusqlite::params![proj, jid, st, kind],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO job_specs VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![proj, jid, spec, cr],
            )
            .unwrap();
        };

        // 1. Cross-product pair: (proj_a, j_cross_1) and (proj_b, j_cross_2) are RUNNING,
        //    while (proj_a, j_cross_2) and (proj_b, j_cross_1) are already SUCCEEDED (out of window).
        // 2. 1,100 RUNNING pending TEST jobs across two projects (exceeds SQLite's historical 999
        //    variable limit by >2x if bound via IN-lists).
        let tx = conn.unchecked_transaction().unwrap();
        insert_row(&tx, "proj_a", "j_cross_2", "SUCCEEDED", "TEST", 500);
        insert_row(&tx, "proj_b", "j_cross_1", "SUCCEEDED", "TEST", 500);
        insert_row(&tx, "proj_a", "j_cross_1", "RUNNING", "TEST", 2000);
        insert_row(&tx, "proj_b", "j_cross_2", "RUNNING", "TEST", 2001);
        for i in 0..1100i64 {
            let proj = if i % 2 == 0 { "proj_a" } else { "proj_b" };
            insert_row(&tx, proj, &format!("j_many_{i:04}"), "RUNNING", "TEST", 2100 + i);
        }
        tx.commit().unwrap();

        let reader = proof_jobs(&fab_home, &global);
        let p1 = reader(1500.0).expect("cold pass with 1102 pending jobs");
        assert!(p1.is_empty(), "all in-window jobs are RUNNING");

        // Trigger a data_version bump with an unrelated BUILD row: must neither fail SQLite's
        // variable limit nor false-match cross-product terminal rows (proj_a, j_cross_2) / (proj_b, j_cross_1).
        conn.execute(
            "INSERT INTO jobs VALUES ('proj_c', 'j_build', 'r', 'SUCCEEDED', 1, 'BUILD', 1000, 0, 1000, 'n1', 'jb')",
            [],
        )
        .unwrap();
        let p2 = reader(1500.0).expect("steady pass with 1102 pending jobs");
        assert!(p2.is_empty(), "cross-product terminal rows must not leak into proof_jobs: {p2:?}");

        // Delete (proj_a, j_cross_1) and finish (proj_b, j_cross_2): deleted job disappears cleanly
        // without error or phantom ProofJob, finished job appears immediately.
        conn.execute("DELETE FROM jobs WHERE project_id = 'proj_a' AND job_id = 'j_cross_1'", []).unwrap();
        conn.execute("UPDATE jobs SET state = 'SUCCEEDED' WHERE project_id = 'proj_b' AND job_id = 'j_cross_2'", []).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('proj_b', 'j_cross_2', 0, '', NULL, 2500)", []).unwrap();
        let p3 = reader(1500.0).expect("pass after delete + finish");
        assert_eq!(p3.len(), 1, "only finished (proj_b, j_cross_2) should appear: {p3:?}");
        assert_eq!(p3[0].job_id, "j_cross_2");
        assert_eq!(p3[0].finished, Some(2500.0));

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
