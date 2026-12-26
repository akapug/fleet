#![allow(dead_code)]

pub mod file_store;
#[path = "../../../../testsupport/wait.rs"]
pub mod wait;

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
pub const PATIENCE: Duration = wait::HANG;

/// A `job.kinds` value that lays `columns` over every shipped kind.
pub fn every_kind(columns: Value) -> Value {
    fleetd_fab::job_kinds::Table::shipped().doc_rows().as_array().expect("job.kinds rows").iter().map(|shipped| {
        let mut row = columns.clone();
        row["kind"] = shipped["kind"].clone();
        row
    }).collect()
}

/// Put `used` in the book as job `job_id`'s end reading: what a node reports when a job ends.
pub fn record_job_use(svc: &FabService, used: Value) -> Result<(), FabError> {
    let target = used["scratch_target"].as_str().map(|t| fleetd_fab::compiler_use::ScratchTarget::parse(t).expect("scratch_target"));
    svc.engine().report_job_resources(used["job_id"].as_str().expect("job_id"), used["memory_bytes"].as_u64(), used["scratch_bytes"].as_u64(), target)
}

/// Every kind counts a start the node's reading saw as ramped (`ramp_s` 0).
pub fn no_ramp() -> Value { every_kind(json!({ "ramp_s": 0 })) }

/// No kind is charged memory it did not ask and nothing measured (`memory_gb` null).
pub fn no_unseen_memory() -> Value { every_kind(json!({ "memory_gb": null })) }

/// Put a runnable copy of the executable `src` at `dst` for a test to exec, with no write descriptor on it left anywhere (fleetd-front tests/common's helper, task test-exec-race).
pub fn install_executable(src: &std::path::Path, dst: &std::path::Path) {
    if fs::hard_link(src, dst).is_ok() {
        return;
    }
    let out = std::process::Command::new("cp")
        .args(["--reflink=auto", "--"])
        .arg(src)
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn cp");
    assert!(out.status.success(), "cp {} {}: {}", src.display(), dst.display(), String::from_utf8_lossy(&out.stderr));
}

/// Polls `check` until it holds or `within` passes; whether it held. A wait of `PATIENCE` is `wait::seen`'s: it ends sooner
/// once a test of this binary hung.
pub fn eventually(within: Duration, mut check: impl FnMut() -> bool) -> bool {
    if within == PATIENCE {
        return wait::seen(check).is_some();
    }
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

/// Scale a wall/CPU time bound by `FAB_CORE_SPEED` (fleetd_infra::time::scaled_wall) so tests keep their exact bound on
/// 1.0 nodes and still allow slower workers to finish (for example, at 0.28 times the reference speed).
pub fn scale_duration(base: Duration) -> Duration {
    fleetd_infra::time::scaled_wall(base, fleetd_infra::time::node_core_speed())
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
    wait::until("the last owner of the dropped service's store lets go", || store.strong_count() == 0);
    lock_free(root);
}

/// Wait until nothing holds `root`'s `fabd.lock`, before another process or service opens it. A holder that is dead can
/// leave it held: a child it was forking duplicates the lock's descriptor until that child reaches exec.
pub fn lock_free(root: &Path) {
    let lock_path = root.join(fleetd_fab::DEFAULT_LOCK_FILE_NAME);
    wait::until(&format!("{} is free", lock_path.display()), || {
        match fleetd_infra::fs::LockGuard::try_exclusive(&lock_path) {
            Ok(_guard) => true,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(err) => panic!("failed to probe {}: {err}", lock_path.display()),
        }
    });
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
    if let Some(named) = std::env::var_os("FABC_BIN").filter(|v| !v.is_empty()) {
        return PathBuf::from(named);
    }
    unpatched_fabc()
}

/// The older unpatched `./cmd/fabc` built straight from sealed `go/client` (ignoring `FABC_BIN`), so wire-compat
/// tests can exercise an installed older client even when `scripts/test-workspace` sets `FABC_BIN` to the patched one.
pub fn unpatched_fabc() -> PathBuf {
    static BUILT: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
            fs::create_dir_all(tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
            let out = tmp.join(format!("fabc-unpatched-{}", std::process::id()));
            go_build(&kept_client_source()?, "./cmd/fabc", &out)?;
            Ok(out)
        })
        .clone()
        .unwrap_or_else(|why| panic!("unpatched fabc client: {why}"))
}

/// This tree's own fab client (go/cmd/fabclient) under the name a release gives it, built once per test binary.
pub fn fabclient() -> PathBuf {
    static BUILT: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fabclient-{}", std::process::id())).join("fabclient");
            fs::create_dir_all(out.parent().expect("a directory")).map_err(|e| format!("create {}: {e}", out.display()))?;
            go_build(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../go"), "./cmd/fabclient", &out)?;
            Ok(out)
        })
        .clone()
        .unwrap_or_else(|why| panic!("this tree's fabclient: {why}"))
}

fn go_build(module: &Path, package: &str, out: &Path) -> Result<(), String> {
    let mut cmd = Command::new("go");
    cmd.current_dir(module)
        .env("GOTOOLCHAIN", "local")
        .env("GOFLAGS", "-buildvcs=false")
        .env("GOPROXY", "off")
        .stdin(Stdio::null())
        .args(["build", "-o"])
        .arg(out)
        .arg(package);
    if std::env::var_os("GOCACHE").filter(|v| !v.is_empty()).is_none() {
        cmd.env("GOCACHE", Path::new(env!("CARGO_TARGET_TMPDIR")).join("gocache"));
    }
    let ran = cmd.output().map_err(|e| format!("go build {package}: {e}"))?;
    if !ran.status.success() || !out.is_file() {
        return Err(format!("go build {package} ({}): {}", ran.status, String::from_utf8_lossy(&ran.stderr)));
    }
    Ok(())
}

/// A node runner's settings for a test's own node: no watch, one probe worker, the shipped names. `root` is its node root,
/// `ssh` the stand-in that runs the remote command here.
pub fn runner_config(root: &str, ssh: &Path) -> fleetd_fab::node_runner::NodeRunnerConfig {
    fleetd_fab::node_runner::NodeRunnerConfig {
        compute_memory_percent: 90.0,
        cache_credit_pressure_max_pct: 5.0,
        node_root: root.to_owned(),
        ssh_cmd: vec![ssh.to_string_lossy().into_owned()],
        watch_bin: "fabd".into(),
        ssh_timeout: Duration::from_secs(60),
        node_exit_watch: false,
        node_watch_calls: false,
        channel_timings: Default::default(),
        max_probe_workers: 1,
        compute_slice: "fab.slice".into(),
        docker_slice: "fab-docker.slice".into(),
        browsers_dir: ".cache/ms-playwright".into(),
        capability_probes: String::new(),
        node_min_free_gb: fleetd_fab::DEFAULT_NODE_MIN_FREE_GB,
    }
}

/// A script the test may run at `path`.
pub fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// State a device for each of `hosts` in the settings of the fleet home `fleet`, so a fabd served with it enrols them.
pub fn map_workers(fleet: &Path, hosts: &[&str]) {
    let pairs: Vec<String> = hosts.iter().enumerate().map(|(n, host)| format!("{host}/nDevice{n}")).collect();
    std::fs::create_dir_all(fleet.join("_global")).expect("fleet global dir");
    std::fs::write(fleet.join("_global/settings.json"), serde_json::json!({ "console.worker_devices": pairs }).to_string()).expect("fleet settings");
}
