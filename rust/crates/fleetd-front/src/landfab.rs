//! Duty 4's door to duty 3's job records (DECISIONS 12-04, duty 4 records, call A (3)): the land service reads a lane's
//! receipts and a landed move's gate CPU from fab's own records of its jobs, never from a line the lane wrote. The front
//! links both duties, so it is the one place that joins them, as it joins the conflict door (crate::landtell).
//!
//! gen3 read them through `fab job list` and `fab job get` from the push hook (land/pushhook/pushtests.py `lane_receipts`,
//! `receipt_cover`) and fleetd/landmeter.py `rung_cpu_of`. Here the records are read in place: fabd's state root
//! (`land.fabd_state_root`, else the front's FABD_STATE_ROOT) holds gen3's fab database, which gen3's fabd and gen5's
//! (`fleetd_fab::sqlite_store`) both write, and fleetd-fab's own reader (`sqlite_store::read_jobs`) reads it on a read-only
//! connection, so no process is spawned and no socket is dialed per land.

use fleetd_fab::sqlite_store::{read_jobs, GEN3_DB_FILE_NAME};
use fleetd_fab::store::{JobRecord, JobState};
use fleetd_gates::land::lander::Settings;
use fleetd_gates::land::ports::LaneReceipts;
use fleetd_gates::watch::lands::{is_rung_job, ProofJob, ProofJobsRead};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

const FOLDED: &str = "--modules";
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
/// Hard read bound on the persisted proof-job cache file (16 MiB).
const PROOF_CACHE_DISK_MAX_BYTES: u64 = 16 << 20;
/// Persist even without `TEST` job mutations once `jobs.rowid` advances this many rows past the last checkpoint.
const PERSIST_ROWID_STRIDE: i64 = 64;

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

#[derive(Default)]
struct ProofCache {
    db_key: Option<(PathBuf, u64, u64)>,
    root_cache: Option<RootCache>,
    conn: Option<Connection>,
    has_attempts: Option<bool>,
    data_version: Option<i64>,
    watermark: i64,
    persisted_watermark: i64,
    disk_loaded: bool,
    since_floor: f64,
    jobs: BTreeMap<(String, String), ProofJob>,
    pending: BTreeMap<(String, String), Option<i64>>,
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

fn disk_cache_path(global: &Path) -> PathBuf {
    global.join(".state").join(PROOF_CACHE_FILE)
}

fn row_key_at(conn: &Connection, rowid: i64) -> Option<(String, String)> {
    conn.query_row(
        "SELECT project_id, job_id FROM jobs WHERE rowid = ?1",
        params![rowid],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )
    .ok()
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
    let Ok((raw, false)) = fleetd_infra::fs::read_no_follow(&path, PROOF_CACHE_DISK_MAX_BYTES, false) else {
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
        let key = (e.p, e.j.clone());
        jobs.insert(
            key,
            ProofJob {
                job_id: e.j,
                tip: e.t,
                serves_head: e.s,
                rung: e.r,
                created: e.c.filter(|x| x.is_finite()),
                started: e.a.filter(|x| x.is_finite()),
                finished: e.f.filter(|x| x.is_finite()),
                observed_finish: e.o,
                cpu_s: e.u.filter(|x| x.is_finite() && *x >= 0.0),
            },
        );
    }
    let mut pending = BTreeMap::new();
    for e in disk.pending {
        pending.insert((e.p, e.j), e.c);
    }
    cache.db_key = Some(db_key.clone());
    cache.watermark = disk.watermark;
    cache.persisted_watermark = disk.watermark;
    cache.since_floor = disk.since_floor;
    cache.jobs = jobs;
    cache.pending = pending;
}

fn persist_disk_cache(
    cache: &mut ProofCache,
    global: &Path,
    conn: &Connection,
    db_key: &(PathBuf, u64, u64),
    max_bytes: u64,
) {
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
    let jobs: Vec<DiskProofJob> = cache
        .jobs
        .iter()
        .map(|((p, _), job)| DiskProofJob {
            p: p.clone(),
            j: job.job_id.clone(),
            t: job.tip.clone(),
            s: job.serves_head.clone(),
            r: job.rung,
            c: job.created,
            a: job.started,
            f: job.finished,
            o: job.observed_finish,
            u: job.cpu_s,
        })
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
        cache.persisted_watermark = cache.watermark;
    }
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
    let gen5 = spec.get("gen5");
    let extra = gen5.and_then(|g| g.get("extra"));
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
        .or_else(|| gen5.and_then(|g| g.get("command")))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let rung = is_rung_job(&argv, serves_head.as_deref());

    let att: Option<Value> = attempt_report.and_then(|b| serde_json::from_slice(b).ok());
    let att_gen5 = att.as_ref().and_then(|a| a.get("gen5"));
    let att_contention = att.as_ref().and_then(|a| a.get("contention"));

    let created = ms_to_s(gen5.and_then(|g| g.get("created_ms")))
        .or_else(|| created_at.filter(|&t| t > 0).map(|t| t as f64));
    let finished = ms_to_s(gen5.and_then(|g| g.get("finished_ms")))
        .or_else(|| finished_at.filter(|&t| t > 0).map(|t| t as f64))
        .or_else(|| ms_to_s(att_gen5.and_then(|g| g.get("finished_ms"))));
    let started = pos_f64(att_contention.and_then(|c| c.get("payload_started_at")))
        .or_else(|| ms_to_s(att_gen5.and_then(|g| g.get("running_ms"))))
        .or_else(|| ms_to_s(att_gen5.and_then(|g| g.get("started_ms"))))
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
        .or_else(|| nonneg_f64(att_gen5.and_then(|g| g.pointer("/extra/cpu_s"))));
    let observed_finish = extra.and_then(|e| e.get("fin_src")).and_then(Value::as_str) == Some("observed");

    Some(ProofJob { job_id, tip, serves_head, rung, created, started, finished, observed_finish, cpu_s })
}

impl FabProofReader {
    fn read_since(&self, since_s: f64) -> Result<Vec<ProofJob>, String> {
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let (state_root, max_bytes) = resolve_fabd_state_root(&self.fab_home, &self.global, &mut cache);
        let db_path = state_root.join(GEN3_DB_FILE_NAME);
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
        if reset {
            cache.db_key = Some(db_key.clone());
            cache.watermark = 0;
            cache.persisted_watermark = 0;
            cache.since_floor = if since_s.is_finite() { since_s } else { f64::NEG_INFINITY };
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
            let before_pending = cache.pending.len();
            cache.pending.retain(|_, cr| cr.is_none_or(|t| t <= 0 || (t as f64) >= since_s));
            if cache.pending.len() != before_pending {
                dirty = true;
            }
            let pending: Vec<(String, String)> = cache.pending.keys().cloned().collect();
            if !pending.is_empty() {
                let mut state_stmt = conn
                    .prepare_cached("SELECT state FROM jobs WHERE project_id = ?1 AND job_id = ?2")
                    .map_err(|e| format!("the fab job database {} did not prepare ({e})", db_path.display()))?;
                let mut finished_keys: Vec<(String, String)> = Vec::new();
                for key in pending {
                    match state_stmt.query_row(params![&key.0, &key.1], |r| r.get::<_, String>(0)) {
                        Ok(state) if is_terminal_state(&state) => {
                            cache.pending.remove(&key);
                            finished_keys.push(key);
                            dirty = true;
                        }
                        Ok(_) => {}
                        Err(rusqlite::Error::QueryReturnedNoRows) => {
                            cache.pending.remove(&key);
                            dirty = true;
                        }
                        Err(e) => return Err(format!("the fab job database {} did not read ({e})", db_path.display())),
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
                                        cache.jobs.insert(key, job);
                                        dirty = true;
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
                            cache.jobs.insert(key, job);
                            dirty = true;
                        }
                    }
                } else if kind == TEST_KIND && cache.pending.len() < PROOF_PENDING_MAX {
                    cache.pending.insert(key, cr);
                    dirty = true;
                }
            }
        }
        cache.watermark = max_rowid;
        cache.data_version = Some(data_version);
        cache.jobs.retain(|_, j| j.created.is_none_or(|c| c >= since_s));
        cache.pending.retain(|_, cr| cr.is_none_or(|t| t <= 0 || (t as f64) >= since_s));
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
            }
        }
        if cache.watermark > 0
            && (dirty || cache.watermark.saturating_sub(cache.persisted_watermark) >= PERSIST_ROWID_STRIDE)
        {
            if let Some(conn) = cache.conn.take() {
                persist_disk_cache(cache, global, &conn, &db_key, max_bytes);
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

/// The land-door `receipts` arm (`fleetd land-door receipts --tree <merge-tree-sha> --base <main-sha>`, dispatched
/// from crate::main beside the door verb): prints the id of the one green land-gate job that may be reused for the
/// candidate's merge tree onto main, or nothing (empty output, exit 0) — the producer-side peer of the door's own
/// reuse check. gen3's prior art is land/pushhook/pushtests.py `lane_receipts`/`receipt_cover` (gen3 archive
/// :2721/:2766, discovery call site ~:6172); gen3 stopped when the gen5 door port left this file's FabJobs reader
/// unwired (no CLI verb), so the verb is wired here to the same reader (`FabJobs::jobs` above, lander::Settings),
/// never to a new Bash twin. Anything unreadable (no fabd root, no database, a bad row) prints nothing: the producer
/// then gates the tip itself, which is the safe direction.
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
            let spec = serde_json::to_vec(&json!({"gen5": job})).unwrap();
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
    fn proof_jobs_reads_gen5_and_gen3_jobs_with_attempts_and_incremental_cursor() {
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
        // No land.fabd_state_root: resolves via <fabd_node.root>/state as live fleet-fleetd-gen5 does.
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

        // 1. Gen5 land-gate job: has running_ms/finished_ms, NO cpu_s.
        let gate_spec = serde_json::to_vec(&json!({
            "argv": ["bash", "-c", "exec bash scripts/land-gate --base \"$1\"", "land-gate", "0000"],
            "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "gen5": {"created_ms": 1_000_000, "finished_ms": 1_120_000, "extra": {"kind": "TEST"}}
        }))
        .unwrap();
        let gate_att = serde_json::to_vec(&json!({
            "gen5": {"started_ms": 1_010_000, "running_ms": 1_015_000, "finished_ms": 1_120_000}
        }))
        .unwrap();
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_gate', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 120000, 'n1', 'o1')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_gate', ?1, 1000)", rusqlite::params![gate_spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_gate', 0, '', NULL, 1120)", []).unwrap();
        conn.execute("INSERT INTO attempts VALUES ('p', 'j_gate', 'ek1', 'a1', 1, 'n1', 1, 0, 'FINISHED', ?1)", rusqlite::params![gate_att]).unwrap();

        // 2. Gen3 serves.land.head rung job with payload_started_at and cpu_s.
        let gen3_spec = serde_json::to_vec(&json!({
            "argv": ["bash", "-c", "echo PUSH-START m 0"],
            "serves": {"land": {"head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},
            "gen5": {"created_ms": 2_000_000, "finished_ms": 2_180_000, "extra": {"kind": "TEST", "cpu_s": 55.5}}
        }))
        .unwrap();
        let gen3_att = serde_json::to_vec(&json!({
            "contention": {"payload_started_at": 2030.0}
        }))
        .unwrap();
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_gen3', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 180000, 'n1', 'o2')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_gen3', ?1, 2000)", rusqlite::params![gen3_spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_gen3', 0, '', NULL, 2180)", []).unwrap();
        conn.execute("INSERT INTO attempts VALUES ('p', 'j_gen3', 'ek2', 'a2', 1, 'n1', 1, 0, 'FINISHED', ?1)", rusqlite::params![gen3_att]).unwrap();

        // 3. Lane own-test job still RUNNING during pass 1.
        let own_spec = serde_json::to_vec(&json!({
            "argv": ["bash", "-lc", "cargo test -p fleetd-gates"],
            "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "gen5": {"created_ms": 3_000_000, "extra": {"kind": "TEST"}}
        }))
        .unwrap();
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
        let r3 = pass1.iter().find(|j| j.job_id == "j_gen3").unwrap();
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
            let spec = serde_json::to_vec(&json!({
                "argv": ["bash", "-lc", "cargo test"],
                "tip": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "pad": big_pad,
                "gen5": {"created_ms": 2_000_000 + i * 1000, "extra": {"kind": "TEST"}}
            }))
            .unwrap();
            let att = serde_json::to_vec(&json!({
                "pad": att_pad,
                "gen5": {"started_ms": 2_001_000 + i * 1000}
            }))
            .unwrap();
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
        let done_spec = serde_json::to_vec(&json!({
            "argv": ["bash", "-c", "exec bash scripts/land-gate --base 0000"],
            "tip": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "gen5": {"created_ms": 1_500_000, "finished_ms": 1_550_000, "extra": {"kind": "TEST"}}
        }))
        .unwrap();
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
        let other_spec = serde_json::to_vec(&json!({"argv": ["echo", "hi"], "gen5": {"created_ms": 2_100_000}})).unwrap();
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
        let old_spec = serde_json::to_vec(&json!({
            "argv": ["bash", "-lc", "cargo test"],
            "tip": "0000000000000000000000000000000000000001",
            "gen5": {"created_ms": 500_000, "finished_ms": 520_000, "extra": {"kind": "TEST"}}
        }))
        .unwrap();
        conn.execute("INSERT INTO jobs VALUES ('p', 'j_old_test', 'r', 'SUCCEEDED', 1, 'TEST', 1000, 0, 20000, 'n1', 'o_old')", []).unwrap();
        conn.execute("INSERT INTO job_specs VALUES ('p', 'j_old_test', ?1, 500)", rusqlite::params![old_spec]).unwrap();
        conn.execute("INSERT INTO job_results VALUES ('p', 'j_old_test', 0, '', NULL, 520)", []).unwrap();

        // 120 heavy non-TEST jobs (BUILD/LAND) with ~48 KiB spec+report each (~5.8 MiB total).
        for i in 0..120 {
            let kind = if i % 2 == 0 { "BUILD" } else { "LAND" };
            let jid = format!("j_nontest_{i:03}");
            let spec = serde_json::to_vec(&json!({
                "argv": ["cargo", "build"],
                "pad": big_non_test_spec,
                "gen5": {"created_ms": 2_000_000 + i * 1000, "finished_ms": 2_010_000 + i * 1000, "extra": {"kind": kind}}
            }))
            .unwrap();
            let att = serde_json::to_vec(&json!({
                "pad": big_non_test_att,
                "gen5": {"started_ms": 2_001_000 + i * 1000}
            }))
            .unwrap();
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
            let spec = serde_json::to_vec(&json!({
                "argv": argv,
                "tip": format!("{i:040x}"),
                "pad": test_spec_pad,
                "gen5": {"created_ms": 2_200_000 + i * 1000, "finished_ms": 2_250_000 + i * 1000, "extra": {"kind": "TEST", "cpu_s": 12.5}}
            }))
            .unwrap();
            let att = serde_json::to_vec(&json!({
                "pad": test_att_pad,
                "gen5": {"running_ms": 2_205_000 + i * 1000, "finished_ms": 2_250_000 + i * 1000}
            }))
            .unwrap();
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
            let spec = serde_json::to_vec(&json!({
                "argv": ["bash", "-lc", "cargo test"],
                "tip": "ffffffffffffffffffffffffffffffffffffffff",
                "pad": test_spec_pad,
                "gen5": {"created_ms": 2_400_000 + i * 1000, "extra": {"kind": "TEST"}}
            }))
            .unwrap();
            let att = serde_json::to_vec(&json!({
                "pad": test_att_pad,
                "gen5": {"running_ms": 2_405_000 + i * 1000}
            }))
            .unwrap();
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
        let new_gate_spec = serde_json::to_vec(&json!({
            "argv": ["bash", "-c", "exec bash scripts/land-gate --base 0000", "land-gate", "0000"],
            "tip": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "gen5": {"created_ms": 2_500_000, "finished_ms": 2_560_000, "extra": {"kind": "TEST", "cpu_s": 42.0}}
        }))
        .unwrap();
        let new_gate_att = serde_json::to_vec(&json!({
            "gen5": {"running_ms": 2_510_000, "finished_ms": 2_560_000}
        }))
        .unwrap();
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
        let rot_spec = serde_json::to_vec(&json!({
            "argv": ["bash", "-lc", "cargo test"],
            "tip": "1111111111111111111111111111111111111111",
            "gen5": {"created_ms": 3_000_000, "finished_ms": 3_010_000, "extra": {"kind": "TEST"}}
        }))
        .unwrap();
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
        let repl_spec = serde_json::to_vec(&json!({
            "argv": ["bash", "-lc", "cargo test"],
            "tip": "2222222222222222222222222222222222222222",
            "gen5": {"created_ms": 3_100_000, "finished_ms": 3_110_000, "extra": {"kind": "TEST"}}
        }))
        .unwrap();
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
}
