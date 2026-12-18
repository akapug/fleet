#![allow(dead_code)]

pub mod file_store;

use fleetd_fab::{FabError, FabService};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many full wait ceilings a follower spends before it hands back what it last saw.
pub const FOLLOW_ROUNDS: u32 = 6;

/// The bound on any step that must happen (a job reaching a state, a probe returning once released): a test waits
/// on the event itself, and this only ends a wait for one that never comes. Loaded land pre-gates ran the suite at
/// many times its quiet wall, so a test never needs the step within a time of its own.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Put a runnable copy of the executable `src` at `dst` for a test to exec, with no write descriptor on it left anywhere
/// (fleetd-front tests/common's helper, task test-exec-race). A copy written in this process (fs::copy) leaves its
/// descriptor in every child a sibling test thread forks before that child reaches exec, and exec of `dst` meanwhile
/// can fail with ETXTBSY (text file busy). The destination may be on a different filesystem,
/// so a hard link cannot stand in. `cp` writes it in its own process, reaped before this returns.
pub fn install_executable(src: &std::path::Path, dst: &std::path::Path) {
    let out = std::process::Command::new("cp")
        .arg("--")
        .arg(src)
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn cp");
    assert!(out.status.success(), "cp {} {}: {}", src.display(), dst.display(), String::from_utf8_lossy(&out.stderr));
}

/// Polls `check` until it holds or `within` passes; whether it held.
pub fn eventually(within: Duration, mut check: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + within;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A job can commit its terminal state while a worker still owns the store. Even after the last
/// strong reference goes away, `SqliteStore::drop` closes SQLite before releasing `fabd.lock`.
/// Wait for both before reopening `root`.
pub fn close_for_restart(svc: FabService, root: &Path) {
    let store = std::sync::Arc::downgrade(&svc.store());
    drop(svc);
    let lock_path = root.join(fleetd_fab::DEFAULT_LOCK_FILE_NAME);
    let released = eventually(scale_duration(Duration::from_secs(10)), || {
        if store.strong_count() != 0 {
            return false;
        }
        match fleetd_infra::fs::LockGuard::try_exclusive(&lock_path) {
            Ok(_guard) => true,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(err) => panic!("failed to probe {} after FabService drop: {err}", lock_path.display()),
        }
    });
    assert!(
        released,
        "fabd.lock at {} still held after FabService drop (store strong_count={})",
        lock_path.display(),
        store.strong_count()
    );
}

/// Multiplier derived from the node's measured `FAB_CORE_SPEED` (never tighter than 1.0x).
pub fn speed_scale() -> f64 {
    let speed = std::env::var("FAB_CORE_SPEED")
        .ok()
        .and_then(|t| t.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);
    (1.0 / speed).clamp(1.0, 20.0)
}

/// Scale a wall/CPU time bound by `FAB_CORE_SPEED` so tests keep their exact bound on 1.0 nodes
/// and still allow slower workers to finish (for example, at 0.28 times the reference speed).
pub fn scale_duration(base: Duration) -> Duration {
    Duration::from_secs_f64(base.as_secs_f64() * speed_scale())
}

/// Follow `job_id` of `project` through `call` (one job.wait request in, its answer out) until `until` holds for the job, the job is
/// terminal, an answer refuses, or the budget ends; the last answer comes back.
pub fn follow(
    mut call: impl FnMut(Value) -> Value,
    project: &str,
    job_id: &str,
    wait_max_ms: u64,
    until: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_millis(wait_max_ms) * FOLLOW_ROUNDS;
    let mut seen = Value::Null;
    loop {
        let got = call(json!({ "project": project, "job_id": job_id, "seen_revision": seen, "timeout_ms": wait_max_ms }));
        let job = &got["job"];
        if until(job) || job["terminal"] == json!(true) || got.get("ok") == Some(&json!(false)) || Instant::now() >= deadline {
            return got;
        }
        seen = job["revision"].clone();
    }
}

/// Follow to the end: the job's terminal record (or the last answer, when the budget ran out first).
pub fn follow_to_end(call: impl FnMut(Value) -> Value, project: &str, job_id: &str, wait_max_ms: u64) -> Value {
    follow(call, project, job_id, wait_max_ms, |_| false)
}

/// Follow until the job runs (or ends), so a wait parked on its revision holds until the job ends.
pub fn follow_to_running(call: impl FnMut(Value) -> Value, project: &str, job_id: &str, wait_max_ms: u64) -> Value {
    follow(call, project, job_id, wait_max_ms, |job| job["state"] == json!("RUNNING"))
}

/// Drop `svc` and wait until every background attempt thread has released `SqliteStore` and its `fabd.lock`
/// before a test reopens `root`: the job's end is committed (and visible) while the worker thread can still hold
/// its `Arc<Mutex<Box<dyn FabStore>>>` through `dispatch.ring()`, and `SqliteStore::drop` closes SQLite before
/// unlocking `fabd.lock`. `FabService::drop` joins the dispatch round and the attempt pool, but a store owner can
/// outlive it (a round or a caller still holding the `Arc`), so the reopen polls the lock instead of racing it.
pub fn close(svc: FabService, root: &Path) {
    let store = Arc::downgrade(&svc.store());
    drop(svc);
    let lock_path = root.join(fleetd_fab::DEFAULT_LOCK_FILE_NAME);
    let released = eventually(scale_duration(Duration::from_secs(10)), || {
        if store.strong_count() != 0 {
            return false;
        }
        match fleetd_infra::fs::LockGuard::try_exclusive(&lock_path) {
            Ok(_guard) => true,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(err) => panic!("failed to probe {} after FabService drop: {err}", lock_path.display()),
        }
    });
    assert!(
        released,
        "fabd.lock at {} still held after FabService drop (store strong_count={})",
        lock_path.display(),
        store.strong_count()
    );
}

/// Follow a job to its end on an in-process service, each wait clamped to the service's own wait.max_ms
/// (FabConfig::job_wait_max_ms): the job's terminal record, or the last one seen when the budget ran out.
pub fn wait_end(svc: &FabService, project: &str, job_id: impl AsRef<str>) -> Result<Value, FabError> {
    let job_id = job_id.as_ref();
    let wait_max_ms = svc.config().job_wait_max_ms;
    let deadline = Instant::now() + Duration::from_millis(wait_max_ms) * FOLLOW_ROUNDS;
    let mut seen = Value::Null;
    loop {
        let got = svc.dispatch(
            "root",
            "job.wait",
            json!({ "project": project, "job_id": job_id, "seen_revision": seen, "timeout_ms": wait_max_ms }),
        )?;
        if got["job"]["terminal"] == json!(true) || Instant::now() >= deadline {
            return Ok(got);
        }
        seen = got["job"]["revision"].clone();
    }
}

pub fn node_report(svc: &FabService, status: fleetd_fab::store::NodeStatus, report: Value) -> Result<Value, FabError> {
    let host = report.get("host").and_then(Value::as_str).ok_or_else(|| FabError::bad_request("report names no host"))?;
    let store = svc.store();
    let mut guard = store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
    let node = guard.snapshot_mut().nodes.get_mut(host).ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
    node.apply_report(status, &report);
    guard.commit()?;
    Ok(json!({ "host": host, "status": status }))
}

fn kept_client_source() -> Result<PathBuf, String> {
    let vendored = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../go/client");
    if !vendored.join("go.mod").is_file() {
        return Err(format!(
            "{} holds no go.mod: the vendored kept client is missing",
            vendored.display()
        ));
    }
    Ok(vendored)
}

pub fn prior_fabc() -> PathBuf {
    static BUILT: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    if let Some(named) = std::env::var_os("FABC_BIN").filter(|v| !v.is_empty()) {
        return PathBuf::from(named);
    }
    BUILT
        .get_or_init(|| {
            let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
            fs::create_dir_all(tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
            let out = tmp.join(format!("fabc-prior-{}", std::process::id()));
            let mut cmd = Command::new("go");
            cmd.current_dir(kept_client_source()?)
                .env("GOTOOLCHAIN", "local")
                .env("GOFLAGS", "-buildvcs=false")
                .env("GOPROXY", "off")
                .stdin(Stdio::null())
                .args(["build", "-o"])
                .arg(&out)
                .arg("./cmd/fabc");
            if std::env::var_os("GOCACHE").filter(|v| !v.is_empty()).is_none() {
                cmd.env("GOCACHE", tmp.join("gocache"));
            }
            let ran = cmd.output().map_err(|e| format!("go build ./cmd/fabc: {e}"))?;
            if !ran.status.success() || !out.is_file() {
                return Err(format!(
                    "go build ./cmd/fabc ({}): {}",
                    ran.status,
                    String::from_utf8_lossy(&ran.stderr)
                ));
            }
            Ok(out)
        })
        .clone()
        .unwrap_or_else(|why| panic!("prior's fabc client: {why}"))
}
