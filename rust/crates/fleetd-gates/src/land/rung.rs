#![forbid(unsafe_code)]
//! Duty 4 push-tests rung runtime: host-wide hub admission & node-wait slot lending
//! (`land/pushhook/pushtests.py`), client-args zero-run refusal, wait-socket client pick
//! (gen3 clientpick `python_serves`), measured-seconds module core sizing, quiet-confirmation
//! stop clearing, wait-only stream multiplexing (`fabd/waitmux.py`, `land/pushhook/waitbroker.py`),
//! and rung wait broker fallback with unbounded pre-hello wait (`client/cmd/fabc/rungwait.go`).

use super::git::Expired;
use fleetd_infra::frame::{read_frame, write_frame, WireFrameError, MAX_FRAME_BYTES};
use fleetd_infra::fs::{open_no_follow, read_regular, LockGuard};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const ADMISSION_SLOTS_DIR: &str = "push-rung-slots";
pub const WAIT_MUX_CAPABILITY: &str = "job-wait-mux/1";
pub const RUNG_WAIT_CLIENT_FLAG: &str = "--rung-wait-client";
pub const RUNG_WAIT_FD_ENV: &str = "FAB_RUNG_WAIT_FD";

/// gen3 fabd/waitmux.py `MAX_REQUEST_BYTES`: the bound a mux or rung-wait peer reads each frame under.
const MAX_MUX_FRAME_BYTES: usize = 4096;
const MAX_MUX_JOBS: usize = 128;
const RUNG_WAIT_IO_TIMEOUT: Duration = Duration::from_secs(30);
const RUNG_ADMISSION_PREFIX: &str = "[fab push-tests] RUNG ADMISSION: ";

const COMPILED_VERBS: &[&str] = &[
    "test", "build", "run", "jest", "vitest", "js", "land", "agreement", "job", "config",
    "status", "tail", "capacity", "whoami", "log", "logs", "kill", "nodes", "artifacts",
];
const NATIVE_OPTIONS: &[&str] = &[
    "--min-core-speed", "--isolated-limits", "--isolated-toolchain", "--isolated-sockets",
    "--hub-port", "--fab-source", "--fab-source-repo", "--fab-source-commit", "--fab-source-tree",
    "--gate-authority", "--gate-request-key", "--gate-expected-tree", "--gate-identity-json",
    "--gate-queue-s", "--gate-execution-s", "--gate-label", "--gate-class",
];
const PYTHON_WORDS: &[&str] = &[
    "--input", "--input-follow-outside", "--artifact", "--state", "--patch", "--again", "--steps",
    "--only",
];

// ---------------------------------------------------------------------------
// 1. Wait Mux (0709e5f81b4e)
// ---------------------------------------------------------------------------

/// Configuration for `job.wait.mux` (both switches ship off by default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitMuxConfig {
    pub tests_wait_mux: bool,
    pub mux_max_jobs: usize,
    pub wait_max_ms: u64,
}

impl Default for WaitMuxConfig {
    fn default() -> Self {
        Self {
            tests_wait_mux: false,
            mux_max_jobs: 0,
            wait_max_ms: 30_000,
        }
    }
}

/// Features advertised in `hello`: includes `job-wait-mux/1` only when `wait.mux_max_jobs > 0`.
pub fn wait_mux_hello_features(cfg: &WaitMuxConfig) -> Vec<String> {
    let mut features = vec!["proto:1".to_owned()];
    if cfg.mux_max_jobs > 0 && cfg.mux_max_jobs <= MAX_MUX_JOBS {
        features.push(WAIT_MUX_CAPABILITY.to_owned());
    }
    features
}

/// Whether the rung follower opens a shared wait-only mux stream rather than ordinary waits.
pub fn use_wait_mux(cfg: &WaitMuxConfig, hello_features: &[String]) -> bool {
    cfg.tests_wait_mux && hello_features.iter().any(|f| f == WAIT_MUX_CAPABILITY)
}

/// Backend invoked by `serve_wait_mux` for project authorization and per-job waits.
pub trait WaitMuxBackend: Send + Sync {
    fn check_project_read(&self, principal: &str, project: &str) -> Result<(), (String, String)>;
    fn wait_job(
        &self,
        principal: &str,
        project: &str,
        job: &str,
        seen_revision: Option<u64>,
        timeout_ms: u64,
    ) -> Result<Value, (String, String)>;
}

/// Serve one `job.wait.mux` session over a framed Unix stream.
///
/// Opener takes strictly `{"op": "job.wait.mux", "project": "<name>"}`; unreadable and missing
/// projects both answer `DENIED` identically. Subsequent frames are strictly read-only `wait`
/// (capped by `wait.max_ms`, answering out of order by `id`) and `cancel` (drops wait, no ack).
pub fn serve_wait_mux(
    stream: &mut UnixStream,
    cfg: &WaitMuxConfig,
    principal: &str,
    backend: &dyn WaitMuxBackend,
) -> io::Result<()> {
    let opener: Value = match read_frame(stream, MAX_MUX_FRAME_BYTES) {
        Ok(v) => v,
        Err(WireFrameError::UnexpectedEof) => return Ok(()),
        Err(e) => return Err(io::Error::other(e)),
    };
    let width = cfg.mux_max_jobs.min(MAX_MUX_JOBS);
    let obj = opener.as_object();
    let valid_opener = width > 0
        && obj.is_some_and(|m| {
            m.len() == 2
                && m.get("op").and_then(Value::as_str) == Some("job.wait.mux")
                && m.get("project")
                    .and_then(Value::as_str)
                    .is_some_and(|p| !p.trim().is_empty())
        });
    if !valid_opener {
        let _ = write_frame(
            stream,
            &json!({"ok": false, "error": "INVALID", "detail": "job.wait.mux requires a project"}),
            MAX_FRAME_BYTES,
        );
        return Ok(());
    }
    let project = opener["project"].as_str().unwrap_or_default().to_owned();
    if let Err((code, detail)) = backend.check_project_read(principal, &project) {
        let _ = write_frame(
            stream,
            &json!({"ok": false, "error": code, "detail": detail}),
            MAX_FRAME_BYTES,
        );
        return Ok(());
    }
    write_frame(stream, &json!({"ok": true, "max_jobs": width}), MAX_FRAME_BYTES).map_err(io::Error::other)?;

    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let active: Arc<Mutex<BTreeMap<u64, String>>> = Arc::new(Mutex::new(BTreeMap::new()));

    std::thread::scope(|scope| {
        while let Ok(frame) = read_frame::<_, Value>(stream, MAX_MUX_FRAME_BYTES) {
            let op = frame.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "wait" => {
                let id = frame.get("id").and_then(Value::as_u64).unwrap_or(0);
                let job = frame
                    .get("job")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let seen = frame.get("seen_revision").and_then(Value::as_u64);
                let raw_ms = frame
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(cfg.wait_max_ms);
                let timeout_ms = raw_ms.min(cfg.wait_max_ms);

                let admit_err = {
                    let mut guard = match active.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    if id == 0 || job.is_empty() {
                        Some(("INVALID", "wait requires positive id and job"))
                    } else if guard.contains_key(&id) || guard.values().any(|j| j == &job) {
                        Some(("INVALID", "duplicate wait id or job in flight"))
                    } else if guard.len() >= width {
                        Some(("BACKPRESSURE", "wait mux width reached"))
                    } else {
                        guard.insert(id, job.clone());
                        None
                    }
                };
                if let Some((code, detail)) = admit_err {
                    if let Ok(mut w) = writer.lock() {
                        let _ = write_frame(
                            &mut *w,
                            &json!({"id": id, "ok": false, "error": code, "detail": detail}),
                            MAX_FRAME_BYTES,
                        );
                    }
                    continue;
                }
                let active_ref = Arc::clone(&active);
                let writer_ref = Arc::clone(&writer);
                let proj = project.clone();
                scope.spawn(move || {
                    let res = backend.wait_job(principal, &proj, &job, seen, timeout_ms);
                    let still_waiting = active_ref
                        .lock()
                        .map(|mut g| g.remove(&id).is_some())
                        .unwrap_or(false);
                    if !still_waiting {
                        return;
                    }
                    let reply = match res {
                        Ok(doc) => json!({"id": id, "ok": true, "job": doc}),
                        Err((code, detail)) => {
                            json!({"id": id, "ok": false, "error": code, "detail": detail})
                        }
                    };
                    if let Ok(mut w) = writer_ref.lock() {
                        let _ = write_frame(&mut *w, &reply, MAX_FRAME_BYTES);
                    }
                });
            }
            "cancel" => {
                if let Some(id) = frame.get("id").and_then(Value::as_u64) {
                    if let Ok(mut guard) = active.lock() {
                        guard.remove(&id);
                    }
                }
            }
            _ => {
                if let Ok(mut w) = writer.lock() {
                    let _ = write_frame(
                        &mut *w,
                        &json!({
                            "ok": false,
                            "error": "INVALID",
                            "detail": "job.wait.mux serves only read-only wait and cancel; submits, logs and cancel keep their ordinary connection",
                        }),
                        MAX_FRAME_BYTES,
                    );
                }
                break;
            }
        }
        }
    });
    if let Ok(mut guard) = active.lock() {
        guard.clear();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. Rung Wait Broker & Client Fallback (bd7cddf3352f + 706e26f3b0a4)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RungWaitBinding {
    pub project: String,
    pub door: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RungWaitRequest {
    pub job: String,
    pub seen_revision: Option<u64>,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RungWaitReply {
    Doc(Value),
    Refused { code: String, detail: String },
    Unreachable(String),
}

type RungWaitOwnFn = Box<dyn Fn(&RungWaitRequest) -> Result<RungWaitReply, String> + Send>;
type RungWaitServeFn = dyn Fn(&RungWaitRequest) -> Result<RungWaitReply, String> + Send + Sync;

/// Serve one rung wait child socket. Accepts a late child hello with no pre-hello deadline;
/// closes silently on scope mismatch; relays serial waits until EOF or backend error.
pub fn serve_rung_wait_child(
    mut conn: UnixStream,
    scope: &RungWaitBinding,
    wait_fn: &RungWaitServeFn,
) {
    let _ = conn.set_read_timeout(None);
    let Ok(hello) = read_frame::<_, Value>(&mut conn, MAX_MUX_FRAME_BYTES) else {
        return;
    };
    let offered = RungWaitBinding {
        project: hello
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        door: hello
            .get("door")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    };
    if &offered != scope {
        return;
    }
    let _ = conn.set_read_timeout(Some(RUNG_WAIT_IO_TIMEOUT));
    let _ = conn.set_write_timeout(Some(RUNG_WAIT_IO_TIMEOUT));
    if write_frame(&mut conn, &json!({"ready": true}), MAX_FRAME_BYTES).is_err() {
        return;
    }
    while let Ok(req_val) = read_frame::<_, Value>(&mut conn, MAX_MUX_FRAME_BYTES) {
        let req = RungWaitRequest {
            job: req_val
                .get("job")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            seen_revision: req_val.get("seen_revision").and_then(Value::as_u64),
            timeout_ms: req_val
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(30_000),
        };
        if req.job.is_empty() {
            let _ = write_frame(&mut conn, &json!({"failed": true}), MAX_FRAME_BYTES);
            return;
        }
        let reply = match wait_fn(&req) {
            Ok(RungWaitReply::Doc(doc)) => json!({"doc": doc}),
            Ok(RungWaitReply::Refused { code, detail }) => {
                json!({"refused": {"code": code, "detail": detail}})
            }
            Ok(RungWaitReply::Unreachable(msg)) => json!({"unreachable": msg}),
            Err(_) => {
                let _ = write_frame(&mut conn, &json!({"failed": true}), MAX_FRAME_BYTES);
                return;
            }
        };
        if write_frame(&mut conn, &reply, MAX_FRAME_BYTES).is_err() {
            return;
        }
    }
}

/// Rung wait client transport: uses the broker while it answers and falls back to `own` on any
/// broker loss, mismatch, or pre-submit hangup without failing the job.
pub struct RungWaiter {
    conn: Option<UnixStream>,
    own: RungWaitOwnFn,
}

impl RungWaiter {
    /// Handshake with the broker; on dead/unmatched/errored broker, drops broker and keeps `own`.
    pub fn connect(mut conn: UnixStream, scope: &RungWaitBinding, own: RungWaitOwnFn) -> Self {
        let _ = conn.set_read_timeout(Some(RUNG_WAIT_IO_TIMEOUT));
        let _ = conn.set_write_timeout(Some(RUNG_WAIT_IO_TIMEOUT));
        let hello = json!({"project": scope.project, "door": scope.door});
        let matched = write_frame(&mut conn, &hello, MAX_FRAME_BYTES).is_ok()
            && read_frame::<_, Value>(&mut conn, MAX_MUX_FRAME_BYTES)
                .is_ok_and(|v| v.get("ready").and_then(Value::as_bool) == Some(true));
        Self {
            conn: matched.then_some(conn),
            own,
        }
    }

    pub fn uses_broker(&self) -> bool {
        self.conn.is_some()
    }

    /// Verify broker is still idle before submit; drop broker cleanly if closed or noisy.
    pub fn check_idle_before_submit(&mut self) {
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        if conn.set_nonblocking(true).is_err() {
            self.conn = None;
            return;
        }
        let mut byte = [0u8; 1];
        let idle = matches!(conn.read(&mut byte), Err(e) if e.kind() == io::ErrorKind::WouldBlock);
        if !idle || conn.set_nonblocking(false).is_err() {
            self.conn = None;
        }
    }

    /// Wait via broker if healthy; relayed refusals stand; broker loss falls back to `own`.
    pub fn wait(&mut self, req: &RungWaitRequest) -> Result<RungWaitReply, String> {
        if let Some(conn) = self.conn.as_mut() {
            let payload = json!({
                "job": req.job,
                "seen_revision": req.seen_revision,
                "timeout_ms": req.timeout_ms,
            });
            if write_frame(conn, &payload, MAX_FRAME_BYTES).is_ok() {
                if let Ok(reply) = read_frame::<_, Value>(conn, MAX_MUX_FRAME_BYTES) {
                    if let Some(doc) = reply.get("doc") {
                        return Ok(RungWaitReply::Doc(doc.clone()));
                    }
                    if let Some(refused) = reply.get("refused").and_then(Value::as_object) {
                        let code = refused
                            .get("code")
                            .and_then(Value::as_str)
                            .unwrap_or("REFUSED")
                            .to_owned();
                        let detail = refused
                            .get("detail")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        return Ok(RungWaitReply::Refused { code, detail });
                    }
                    if let Some(msg) = reply.get("unreachable").and_then(Value::as_str) {
                        return Ok(RungWaitReply::Unreachable(msg.to_owned()));
                    }
                }
            }
            // Broker lost, EOF, malformed, or failed before producing a doc: retire it.
            self.conn = None;
        }
        (self.own)(req)
    }
}

// ---------------------------------------------------------------------------
// 3. Rung Admission (2fdc40e386e4) & Hub-Slot Lending (604abd27f2b6)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct AdmissionConfig {
    pub fab_home: PathBuf,
    pub slots: usize,
    pub pid: u32,
    pub lend_enabled: bool,
    pub fix_door: bool,
    pub queue_allowance: Duration,
    pub push_timeout: Duration,
    pub station_hold_left: Option<Duration>,
    pub is_land: bool,
    pub poll_step: Duration,
}

impl AdmissionConfig {
    pub fn new(fab_home: PathBuf, slots: usize, pid: u32) -> Self {
        Self {
            fab_home,
            slots,
            pid,
            lend_enabled: true,
            fix_door: false,
            queue_allowance: Duration::from_secs(3600),
            push_timeout: Duration::from_secs(600),
            station_hold_left: None,
            is_land: true,
            poll_step: Duration::from_millis(250),
        }
    }
}

/// Shared deadline for queue door + slot wait: for a land, the earlier of remaining queue
/// allowance (at least push timeout) and station-hold allowance; for a direct push, the queue
/// allowance (at least push timeout).
pub fn admission_allowance(cfg: &AdmissionConfig) -> Duration {
    let base = cfg.queue_allowance.max(cfg.push_timeout);
    if cfg.is_land {
        match cfg.station_hold_left {
            Some(hold) => base.min(hold),
            None => base,
        }
    } else {
        base
    }
}

#[derive(Debug)]
pub struct AdmissionLease {
    slot: Option<LockGuard>,
    notes: Vec<String>,
    waited: Duration,
    holders: Vec<u32>,
    out: usize,
    lent: bool,
    cfg: AdmissionConfig,
}

impl AdmissionLease {
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    pub fn waited(&self) -> Duration {
        self.waited
    }

    pub fn holders(&self) -> &[u32] {
        &self.holders
    }

    pub fn is_holding_slot(&self) -> bool {
        self.slot.is_some()
    }

    /// Lend this rung's hub slot back while a remote fab job or selection runs on a node, and
    /// reacquire a slot on completion within `queue_allowance` (finishing uncapped with a note
    /// rather than refusing an already-earned verdict if no slot returns in time).
    pub fn with_node_wait<T>(&mut self, f: impl FnOnce() -> T) -> T {
        self.out += 1;
        if self.out == 1 && self.cfg.lend_enabled && self.slot.is_some() {
            self.slot = None;
            self.lent = true;
        }
        let result = f();
        self.out = self.out.saturating_sub(1);
        if self.out == 0 && self.lent {
            self.lent = false;
            let mut re = self.cfg.clone();
            re.push_timeout = Duration::ZERO;
            re.station_hold_left = None;
            re.is_land = false;
            match admit_with_ancestors(&re, &BTreeSet::new()) {
                AdmissionOutcome::Admitted(mut back) => {
                    self.slot = back.slot.take();
                    if !back.holders.is_empty() {
                        self.notes.push(format!(
                            "RUNG ADMISSION BACK: took a hub slot again after {} s",
                            back.waited.as_secs()
                        ));
                    }
                }
                AdmissionOutcome::Timeout { .. } => {
                    self.notes.push(format!(
                        "RUNG ADMISSION BACK: no hub slot came back within land.run.push_queue_s={} s after its node job (timeout); this rung finishes its hub work uncapped, its verdict already earned",
                        self.cfg.queue_allowance.as_secs()
                    ));
                }
                AdmissionOutcome::Unusable { .. } => {
                    self.notes.push(format!(
                        "RUNG ADMISSION BACK: no hub slot came back within land.run.push_queue_s={} s after its node job (unusable); this rung finishes its hub work uncapped, its verdict already earned",
                        self.cfg.queue_allowance.as_secs()
                    ));
                }
                AdmissionOutcome::Off | AdmissionOutcome::FixDoor | AdmissionOutcome::Ancestor { .. } => {}
            }
        }
        result
    }
}

#[derive(Debug)]
pub enum AdmissionOutcome {
    Admitted(AdmissionLease),
    Off,
    FixDoor,
    Ancestor {
        holders: Vec<u32>,
    },
    Timeout {
        waited: Duration,
        holders: Vec<u32>,
        queue_pid: Option<u32>,
        notes: Vec<String>,
    },
    Unusable {
        why: String,
        notes: Vec<String>,
    },
}

fn format_pids(pids: &[u32]) -> String {
    if pids.is_empty() {
        "?".to_owned()
    } else {
        pids.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn write_pid(path: &Path, pid: u32) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).truncate(true);
    let mut f = open_no_follow(path, &mut opts, false)?;
    writeln!(f, "{pid}")
}

fn read_pid(path: &Path) -> io::Result<Option<u32>> {
    match read_regular(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            Ok(text.trim().parse::<u32>().ok())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_slot_holders(paths: &[PathBuf]) -> io::Result<Vec<u32>> {
    let mut holders = Vec::new();
    for p in paths {
        if let Some(pid) = read_pid(p)? {
            holders.push(pid);
        }
    }
    Ok(holders)
}

fn proc_ancestors(pid: u32) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    let mut cur = pid;
    for _ in 0..64 {
        let path = PathBuf::from(format!("/proc/{cur}/stat"));
        let bytes = match read_regular(&path) {
            Ok(b) => b,
            Err(_) => break,
        };
        let text = String::from_utf8_lossy(&bytes);
        let Some(close) = text.rfind(')') else {
            break;
        };
        let ppid = text[close + 1..]
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok());
        match ppid {
            Some(p) if p > 1 && out.insert(p) => cur = p,
            _ => break,
        }
    }
    out
}

/// Acquire one of `cfg.slots` host-wide hub admission slots using `/proc` ancestor detection.
pub fn admit(cfg: &AdmissionConfig) -> AdmissionOutcome {
    let ancestors = proc_ancestors(cfg.pid);
    admit_with_ancestors(cfg, &ancestors)
}

/// Acquire one of `cfg.slots` host-wide hub admission slots with an explicit ancestor PID set.
pub fn admit_with_ancestors(cfg: &AdmissionConfig, ancestors: &BTreeSet<u32>) -> AdmissionOutcome {
    if cfg.slots == 0 {
        return AdmissionOutcome::Off;
    }
    if cfg.fix_door {
        return AdmissionOutcome::FixDoor;
    }
    let unusable = |why: String| AdmissionOutcome::Unusable {
        notes: vec![format!(
            "REFUSED: rung admission could not acquire a usable lock under <fab home>/{ADMISSION_SLOTS_DIR} ({why}); no uncapped rung ran"
        )],
        why,
    };
    let folder = cfg.fab_home.join(ADMISSION_SLOTS_DIR);
    if let Ok(meta) = std::fs::symlink_metadata(&folder) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return unusable("slots path is not a regular directory".to_owned());
        }
    }
    if let Err(e) = std::fs::create_dir_all(&folder) {
        return unusable(e.to_string());
    }

    let deadline = Instant::now() + admission_allowance(cfg);
    let poll = cfg.poll_step.max(Duration::from_millis(5));
    let queue_path = folder.join("queue.lock");
    let slot_paths: Vec<PathBuf> = (0..cfg.slots)
        .map(|i| folder.join(format!("{i}.lock")))
        .collect();

    let mut notes = Vec::new();
    let mut began: Option<Instant> = None;
    let mut observed_holders = Vec::new();
    let mut record_wait = |holders: &[u32], qpid: Option<u32>| {
        observed_holders = holders.to_vec();
        if began.is_none() {
            began = Some(Instant::now());
            let q = qpid.map_or_else(|| "?".to_owned(), |p| p.to_string());
            notes.push(format!(
                "RUNG ADMISSION: this one waits for a hub slot (slot pids {}; queue head pid {q}; land.rung_admission={}), forking nothing",
                format_pids(holders),
                cfg.slots
            ));
        }
    };

    let door = match LockGuard::try_exclusive(&queue_path) {
        Ok(g) => g,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            let holders = match read_slot_holders(&slot_paths) {
                Ok(h) => h,
                Err(err) => return unusable(err.to_string()),
            };
            let queue_pid = match read_pid(&queue_path) {
                Ok(p) => p,
                Err(err) => return unusable(err.to_string()),
            };
            if holders.iter().any(|h| *h == cfg.pid || ancestors.contains(h)) {
                return AdmissionOutcome::Ancestor { holders };
            }
            record_wait(&holders, queue_pid);
            match LockGuard::exclusive_until(&queue_path, deadline, poll) {
                Ok(g) => g,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    let waited = began.map_or(Duration::ZERO, |t| t.elapsed());
                    return rung_timeout(waited, observed_holders, queue_pid, notes);
                }
                Err(err) => return unusable(err.to_string()),
            }
        }
        Err(e) => return unusable(e.to_string()),
    };

    if let Err(e) = write_pid(&queue_path, cfg.pid) {
        return unusable(e.to_string());
    }

    match try_claim_slot(&slot_paths, cfg.pid) {
        Ok(Some(guard)) => {
            drop(door);
            return AdmissionOutcome::Admitted(AdmissionLease {
                slot: Some(guard),
                notes,
                waited: began.map_or(Duration::ZERO, |t| t.elapsed()),
                holders: observed_holders,
                out: 0,
                lent: false,
                cfg: cfg.clone(),
            });
        }
        Err(why) => return unusable(why),
        Ok(None) => {}
    }

    let holders = match read_slot_holders(&slot_paths) {
        Ok(h) => h,
        Err(err) => return unusable(err.to_string()),
    };
    if holders.iter().any(|h| *h == cfg.pid || ancestors.contains(h)) {
        return AdmissionOutcome::Ancestor { holders };
    }
    record_wait(&holders, None);

    loop {
        match try_claim_slot(&slot_paths, cfg.pid) {
            Ok(Some(guard)) => {
                drop(door);
                return AdmissionOutcome::Admitted(AdmissionLease {
                    slot: Some(guard),
                    notes,
                    waited: began.map_or(Duration::ZERO, |t| t.elapsed()),
                    holders: observed_holders,
                    out: 0,
                    lent: false,
                    cfg: cfg.clone(),
                });
            }
            Err(why) => return unusable(why),
            Ok(None) => {}
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let waited = began.map_or(Duration::ZERO, |t| t.elapsed());
            return rung_timeout(waited, observed_holders, None, notes);
        }
        std::thread::sleep(poll.min(left));
    }
}

fn try_claim_slot(slot_paths: &[PathBuf], pid: u32) -> Result<Option<LockGuard>, String> {
    for path in slot_paths {
        match LockGuard::try_exclusive(path) {
            Ok(guard) => {
                write_pid(path, pid).map_err(|e| e.to_string())?;
                return Ok(Some(guard));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(None)
}

fn rung_timeout(
    waited: Duration,
    holders: Vec<u32>,
    queue_pid: Option<u32>,
    mut notes: Vec<String>,
) -> AdmissionOutcome {
    let q = queue_pid.map_or_else(|| "?".to_owned(), |p| p.to_string());
    notes.push(format!(
        "REFUSED: rung admission timed out after {:.2} s of waiting (slot pids {}; queue head pid {q}): the queue or station allowance ended; no uncapped rung ran",
        waited.as_secs_f64(),
        format_pids(&holders),
    ));
    AdmissionOutcome::Timeout { waited, holders, queue_pid, notes }
}

/// Lander push-timeout reason line distinguishing hub-side rung admission wait from fabd queue wait.
pub fn push_timeout_line(expired: Expired, queue_s: u64, wall_s: u64, lines: &[String]) -> String {
    match expired {
        Expired::Queue => {
            let mut waiting_for_admission = false;
            for line in lines {
                if let Some(rest) = line.strip_prefix(RUNG_ADMISSION_PREFIX) {
                    waiting_for_admission = rest.contains("this one waits");
                }
            }
            if waiting_for_admission {
                format!(
                    "git push timed out after {queue_s} s waiting for a hub-side push-rung slot (land.run.push_queue_s); the tests never ran and the push's execution budget did not start"
                )
            } else {
                format!(
                    "git push timed out after {queue_s} s waiting for its gate job to reach a node (land.run.push_queue_s); the tests never ran: fabd's queue is the blocker, not the push's budget"
                )
            }
        }
        Expired::Wall => format!("git push timed out after {wall_s} s (land.run.push_timeout_s)"),
    }
}

// ---------------------------------------------------------------------------
// 4. Client-Args Zero-Run, Wait-Socket Selection, Module Cores (36fc2e2e, d07b0191, a6c857f2)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZeroRunAnswer {
    Refuse,
    Keeper,
    Allow,
}

impl ZeroRunAnswer {
    fn as_str(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::Keeper => "keeper",
            Self::Allow => "allow",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZeroRunDecision {
    pub refuse: bool,
    pub case: String,
    pub answer: ZeroRunAnswer,
    pub notes: Vec<String>,
}

fn is_client_args_error(line: &str) -> bool {
    line.contains("unknown argument(s)")
        || line.contains("unrecognized argument")
        || line.contains("invalid rung wait client invocation")
        || line.contains("invalid rung wait broker invocation")
}

/// Classify a zero-run client exit. On a land, a client argument usage error (`client-args`)
/// ALWAYS refuses regardless of `push.zero_run_answer`, never `NOT CHECKED`.
pub fn classify_zero_run(
    is_land: bool,
    rc: i32,
    stdout: &str,
    stderr: &str,
    zero_run_answer: ZeroRunAnswer,
    plain_answer: ZeroRunAnswer,
) -> ZeroRunDecision {
    let mut matched = Vec::new();
    for line in stderr.lines().chain(stdout.lines()) {
        let t = line.trim();
        if !t.is_empty() && is_client_args_error(t) && !matched.iter().any(|m| m == t) {
            matched.push(t.to_owned());
        }
    }
    if is_land && !matched.is_empty() {
        let why = format!("the test job never started (client exit {rc}: {})", matched.join(" | "));
        return ZeroRunDecision {
            refuse: true,
            case: "client-args".to_owned(),
            answer: ZeroRunAnswer::Refuse,
            notes: vec![
                "ZERO RUN client-args push.zero_run_answer=refuse".to_owned(),
                format!(
                    "REFUSED: THE FAB CLIENT REFUSED THE RUNG'S OWN ARGUMENTS, NOTHING RAN: {why}; a usage error is the rung's defect, never left to the keeper whatever push.zero_run_answer says ({}); cure the client or the rung's command line and `fleet land` again",
                    zero_run_answer.as_str()
                ),
            ],
        };
    }
    let (key, answer) = if is_land {
        ("push.zero_run_answer", zero_run_answer)
    } else {
        ("push.plain_unchecked_answer", plain_answer)
    };
    let refuse = matches!(answer, ZeroRunAnswer::Refuse);
    let note = if refuse {
        format!("REFUSED: NOTHING RAN ({key}={})", answer.as_str())
    } else {
        format!("NOT CHECKED: NOTHING RAN ({key}={})", answer.as_str())
    };
    ZeroRunDecision {
        refuse,
        case: "unchecked".to_owned(),
        answer,
        notes: vec![format!("ZERO RUN unchecked {key}={}", answer.as_str()), note],
    }
}

/// Exact port of gen3 `clientpick::python_serves`: true when `fab argv` runs the Python client.
pub fn python_serves(argv: &[String], env: &BTreeMap<String, String>) -> bool {
    let Some(verb) = argv.first().map(String::as_str) else {
        return true;
    };
    if !COMPILED_VERBS.contains(&verb) {
        return true;
    }
    if env
        .get("FAB_MIN_CORE_SPEED")
        .is_some_and(|v| !v.is_empty())
    {
        return true;
    }
    let end = argv
        .iter()
        .position(|w| w == "--")
        .unwrap_or(argv.len());
    for word in &argv[1..end] {
        let flag = word.split('=').next().unwrap_or(word.as_str());
        if NATIVE_OPTIONS.contains(&flag) || PYTHON_WORDS.contains(&word.as_str()) {
            return true;
        }
    }
    false
}

/// Only a call served by the compiled client receives a wait broker socket and `--rung-wait-client`.
pub fn should_attach_wait_broker(
    has_broker: bool,
    argv: &[String],
    env: &BTreeMap<String, String>,
) -> bool {
    has_broker && !python_serves(argv, env)
}

/// Minimum cores a module job may ask: 1 when `push.tests_cores_follow_seconds` is on, else `cores_min`.
pub fn rung_least(cores_min: u32, follow_seconds: bool) -> u32 {
    if follow_seconds { 1 } else { cores_min }
}

/// Cores a module job asks: ceil(sum(measured) / longest) + unmeasured, capped by `cores_max`
/// and floored by `rung_least(cores_min, follow_seconds)` (never below 1).
pub fn rung_cores(
    cores_max: u32,
    cores_min: u32,
    follow_seconds: bool,
    measured_seconds: &[Option<f64>],
) -> u32 {
    let cap = cores_max.max(1);
    let mut longest = 0.0f64;
    let mut total = 0.0f64;
    let mut unmeasured = 0u32;
    for entry in measured_seconds {
        match entry {
            Some(s) if s.is_finite() && *s > 0.0 => {
                total += *s;
                if *s > longest {
                    longest = *s;
                }
            }
            _ => unmeasured = unmeasured.saturating_add(1),
        }
    }
    let busy = if longest > 0.0 {
        ((total / longest).ceil() as u32).saturating_add(unmeasured)
    } else {
        unmeasured
    };
    let least = rung_least(cores_min, follow_seconds).max(1).min(cap);
    busy.min(cap).max(least).max(1)
}

/// Per-module split memo stats (gen3 `c8ebedb1b405` `pushtests.py::split_stats`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SplitStats { pub pieces: usize, pub longest: f64, pub total: f64 }

/// One push-tests seconds memo entry with optional split stats (gen3 `c8ebedb1b405`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RungMemoRow { pub s: Option<f64>, pub at: f64, pub split: Option<SplitStats> }

/// Aggregated wall bounds for a module selection (gen3 `c8ebedb1b405` `rung_seconds`).
#[derive(Clone, Debug, PartialEq)]
pub struct RungSeconds { pub longest: f64, pub total: f64, pub measured: usize, pub unmeasured: usize, pub unknown: bool }

/// One rung part sized for a free slot's core speed (gen3 `c8ebedb1b405` `rung_parts`).
#[derive(Clone, Debug, PartialEq)]
pub struct RungPart { pub modules: Vec<String>, pub slot: Option<(String, f64)>, pub avoid: Vec<String> }

/// gen3 `1c2712af9679` (`pushtests.py` + `piecefork.py` `QUIET_CORES`): the cores a quiet or wide module is measured on.
pub const QUIET_CORES: u32 = 4;

/// gen3 `41681135dba1` `QUIET_SPEED_KEY`: least share of fastest node's core speed a quiet part allows.
pub const QUIET_SPEED_KEY: &str = "push.tests_quiet_speed_share";

/// One planned rung part with its core ask and whether it targets a quiet node (gen3 `1c2712af9679` + `41681135dba1`).
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedRungPart {
    pub part: RungPart,
    pub cores: u32,
    pub quiet: bool,
}

pub fn rung_seconds(order: &[String], split: &BTreeSet<String>, memo: &BTreeMap<String, RungMemoRow>, max_age: f64, now: f64) -> RungSeconds {
    let fresh_split = |key: &str| memo.get(key).filter(|r| max_age <= 0.0 || now - r.at <= max_age).and_then(|r| r.split.as_ref());
    let (mut longest, mut total, mut measured, mut unmeasured, mut unknown) = (0.0f64, 0.0f64, 0usize, 0usize, false);
    for name in order {
        let seen = memo.get(name);
        let fresh = seen.is_some_and(|r| max_age <= 0.0 || now - r.at <= max_age);
        if split.contains(name) {
            if let Some(st) = if fresh { seen.and_then(|r| r.split.as_ref()) } else { None } {
                let prefix = format!("{name}.");
                if split.iter().any(|sub| sub.starts_with(&prefix) && fresh_split(sub).is_none()) { unknown = true; }
                longest = longest.max(st.longest);
                total += st.total;
                measured += 1;
                continue;
            }
            unknown = true;
        }
        if let Some(s) = if fresh { seen.and_then(|r| r.s).filter(|v| v.is_finite() && *v > 0.0) } else { None } {
            longest = longest.max(s);
            total += s;
            measured += 1;
        } else {
            unmeasured += 1;
        }
    }
    RungSeconds { longest, total, measured, unmeasured, unknown }
}

pub fn expected_wall(longest: f64, total: f64, measured: usize, unmeasured: usize, cores: u32) -> Option<f64> {
    if measured == 0 { return None; }
    let work = total + (unmeasured as f64) * total / (measured as f64);
    Some(longest.max(work / (cores.max(1) as f64)))
}

pub fn rung_expect(order: &[String], split: &BTreeSet<String>, memo: &BTreeMap<String, RungMemoRow>, max_age: f64, cores: u32, now: f64) -> Option<f64> {
    let sec = rung_seconds(order, split, memo, max_age, now);
    expected_wall(sec.longest, sec.total, sec.measured, sec.unmeasured, cores)
}

#[allow(clippy::too_many_arguments)]
pub fn rung_cores_with_split(cores_max: u32, cores_min: u32, follow_seconds: bool, order: &[String], split: &BTreeSet<String>, memo: &BTreeMap<String, RungMemoRow>, max_age: f64, now: f64) -> u32 {
    let cap = cores_max.max(1);
    let sec = rung_seconds(order, split, memo, max_age, now);
    if sec.unknown { return cap; }
    let busy = if sec.longest > 0.0 { ((sec.total / sec.longest).ceil() as u32).saturating_add(sec.unmeasured as u32) } else { sec.unmeasured as u32 };
    let least = rung_least(cores_min, follow_seconds).max(1).min(cap);
    busy.min(cap).max(least).max(1)
}

#[allow(clippy::too_many_arguments)]
pub fn rung_parts<F>(order: &[String], split: &BTreeSet<String>, memo: &BTreeMap<String, RungMemoRow>, max_age: f64, cores: u32, budget: f64, most: usize, now: f64, mut read_slots: F) -> Vec<RungPart>
where
    F: FnMut() -> (Vec<(String, f64)>, BTreeMap<String, f64>),
{
    let one = || vec![RungPart { modules: order.to_vec(), slot: None, avoid: Vec::new() }];
    if order.len() < 2 || !budget.is_finite() || budget <= 0.0 { return one(); }
    let sec = rung_seconds(order, split, memo, max_age, now);
    if sec.measured == 0 { return one(); }
    let work = sec.total + (sec.unmeasured as f64) * sec.total / (sec.measured as f64);
    let cap = if most == 0 { order.len() } else { most.min(order.len()) };
    let want = ((work / (budget * (cores.max(1) as f64))).ceil() as usize).min(cap);
    if want < 2 { return one(); }
    let (mut free, speeds) = read_slots();
    free.retain(|(_, sp)| sp.is_finite() && *sp > 0.0);
    free.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    free.truncate(want);
    if free.len() < 2 { return one(); }
    let mut walls = BTreeMap::new();
    for name in order {
        let g = rung_seconds(std::slice::from_ref(name), split, memo, max_age, now);
        if g.measured > 0 { walls.insert(name.clone(), g.total); }
    }
    let slot_speeds: Vec<f64> = free.iter().map(|(_, s)| *s).collect();
    let bins = crate::keeper::parts::lpt(order, &walls, &slot_speeds, Some(cores.max(1) as f64));
    let mut place = BTreeMap::new();
    for (i, mine) in bins.iter().enumerate() { for m in mine { place.insert(m.as_str(), i); } }
    let mut out = Vec::new();
    for (i, (node, speed)) in free.into_iter().enumerate() {
        let mine: Vec<String> = order.iter().filter(|m| place.get(m.as_str()) == Some(&i)).cloned().collect();
        if !mine.is_empty() {
            let avoid: Vec<String> = speeds.iter().filter(|(h, &sp)| sp.is_finite() && sp > 0.0 && sp < speed && h.as_str() != node.as_str()).map(|(h, _)| h.clone()).collect();
            out.push(RungPart { modules: mine, slot: Some((node, speed)), avoid });
        }
    }
    if out.len() > 1 { out } else { one() }
}

/// gen3 `1c2712af9679` (`pushtests.py::quiet_parts`): cut `FLEET_TEST_QUIET` modules by their one-at-a-time
/// sum over the longest module across free quiet slots (each part runs its modules serially on a quiet node).
pub fn quiet_parts<F>(
    order: &[String],
    split: &BTreeSet<String>,
    memo: &BTreeMap<String, RungMemoRow>,
    max_age: f64,
    most: usize,
    now: f64,
    read_slots: F,
) -> Vec<RungPart>
where
    F: FnMut() -> (Vec<(String, f64)>, BTreeMap<String, f64>),
{
    let longest = rung_seconds(order, split, memo, max_age, now).longest;
    rung_parts(order, split, memo, max_age, 1, longest, most, now, read_slots)
}

/// gen3 `41681135dba1` (`pushtests.py::quiet_avoid`): sorted hosts in `speeds` strictly slower than `share` of the
/// fastest positive core speed; empty when `share <= 0` or no positive speed is known.
pub fn quiet_avoid(speeds: &BTreeMap<String, f64>, share: f64) -> Vec<String> {
    if !share.is_finite() || share <= 0.0 {
        return Vec::new();
    }
    let known: BTreeMap<&str, f64> = speeds
        .iter()
        .filter(|(_, &sp)| sp.is_finite() && sp > 0.0)
        .map(|(h, &sp)| (h.as_str(), sp))
        .collect();
    let Some(&top) = known.values().max_by(|a, b| a.total_cmp(b)) else {
        return Vec::new();
    };
    known
        .into_iter()
        .filter(|(_, sp)| *sp < share * top)
        .map(|(h, _)| h.to_owned())
        .collect()
}

/// gen3 `1c2712af9679`: floor a quiet part's core ask at `max(mine_cores, min(cores, QUIET_CORES))`.
pub fn quiet_part_cores(mine_cores: u32, cores: u32) -> u32 {
    mine_cores.max(cores.min(QUIET_CORES))
}

/// Plan packed and quiet rung parts together (gen3 `1c2712af9679` + `41681135dba1`):
/// - splits `quiet_modules` into quiet-node parts via `quiet_parts`,
/// - unions `quiet_avoid(speeds, quiet_speed_share)` into every quiet part's `avoid`,
/// - floors every quiet part's core ask at `max(mine_cores, min(cores, QUIET_CORES))`.
#[allow(clippy::too_many_arguments)]
pub fn plan_rung_parts<FP, FQ>(
    order: &[String],
    quiet_modules: &BTreeSet<String>,
    split: &BTreeSet<String>,
    memo: &BTreeMap<String, RungMemoRow>,
    max_age: f64,
    cores: u32,
    cores_min: u32,
    follow_seconds: bool,
    budget: f64,
    most: usize,
    quiet_speed_share: f64,
    now: f64,
    read_packed_slots: FP,
    mut read_quiet_slots: FQ,
) -> Vec<PlannedRungPart>
where
    FP: FnMut() -> (Vec<(String, f64)>, BTreeMap<String, f64>),
    FQ: FnMut() -> (Vec<(String, f64)>, BTreeMap<String, f64>),
{
    let timing: Vec<String> = order.iter().filter(|m| quiet_modules.contains(*m)).cloned().collect();
    let packed: Vec<String> = order.iter().filter(|m| !quiet_modules.contains(*m)).cloned().collect();
    let job_cores = rung_cores_with_split(cores, cores_min, follow_seconds, order, split, memo, max_age, now);

    let mut cut: Vec<(RungPart, bool)> = Vec::new();
    if !packed.is_empty() {
        for part in rung_parts(&packed, split, memo, max_age, job_cores, budget, most, now, read_packed_slots) {
            cut.push((part, false));
        }
    }
    if !timing.is_empty() {
        let mut cached_quiet = None;
        let mut qparts = quiet_parts(&timing, split, memo, max_age, most, now, || {
            let (slots, speeds) = cached_quiet.get_or_insert_with(&mut read_quiet_slots);
            let capped = if most == 1 {
                Vec::new()
            } else {
                let cap = if most == 0 { order.len() } else { most };
                slots.iter().take(cap).cloned().collect()
            };
            (capped, speeds.clone())
        });
        if quiet_speed_share.is_finite() && quiet_speed_share > 0.0 {
            let (_, speeds) = cached_quiet.get_or_insert_with(&mut read_quiet_slots);
            let slow = quiet_avoid(speeds, quiet_speed_share);
            if !slow.is_empty() {
                for p in &mut qparts {
                    let mut merged: BTreeSet<String> = p.avoid.iter().cloned().collect();
                    merged.extend(slow.iter().cloned());
                    p.avoid = merged.into_iter().collect();
                }
            }
        }
        for part in qparts {
            cut.push((part, true));
        }
    }
    let total_parts = cut.len();
    let has_quiet = !timing.is_empty();
    cut.into_iter()
        .map(|(part, quiet)| {
            let mut mine_cores = if total_parts == 1 || (!has_quiet && !quiet) {
                job_cores
            } else {
                rung_cores_with_split(cores, cores_min, follow_seconds, &part.modules, split, memo, max_age, now)
            };
            if quiet {
                mine_cores = quiet_part_cores(mine_cores, cores);
            }
            PlannedRungPart { part, cores: mine_cores, quiet }
        })
        .collect()
}

pub fn declare_rung_env(base_env: &BTreeMap<String, String>, setting_exclude: &[String], avoid: &[String], expect_s: Option<f64>, replace_x: f64) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = base_env.iter().filter(|(k, _)| k.as_str() != "FAB_EXPECT_S" && k.as_str() != "FAB_REPLACE_X").map(|(k, v)| (k.clone(), v.clone())).collect();
    if let Some(secs) = expect_s.filter(|s| s.is_finite() && *s > 0.0) {
        if replace_x.is_finite() && replace_x > 0.0 {
            env.insert("FAB_EXPECT_S".to_owned(), format!("{}", (secs.round() as i64).max(1)));
            env.insert("FAB_REPLACE_X".to_owned(), format!("{replace_x}"));
        }
    }
    env.insert("FAB_CANCEL_ON_EXIT".to_owned(), "1".to_owned());
    let mut excluded = BTreeSet::new();
    if let Some(raw) = env.get("FAB_EXCLUDE_HOSTS") {
        for h in raw.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()) { excluded.insert(h.to_owned()); }
    }
    for h in setting_exclude.iter().chain(avoid.iter()).filter(|s| !s.is_empty()) { excluded.insert(h.clone()); }
    if !excluded.is_empty() {
        env.insert("FAB_EXCLUDE_HOSTS".to_owned(), excluded.into_iter().collect::<Vec<_>>().join(","));
    }
    env
}

// ---------------------------------------------------------------------------
// 5. Push Stop Cleared (91e08f6f38d5)
// ---------------------------------------------------------------------------

/// True iff `stopped_names` is non-empty and every named red reported at least one failing test
/// and every failing test of each named red is now judged `FLAKY` (ran green alone on quiet node).
pub fn stop_cleared(
    stopped_names: &[String],
    rows: &BTreeMap<String, Vec<String>>,
    flaky_tests: &BTreeSet<String>,
) -> bool {
    if stopped_names.is_empty() {
        return false;
    }
    for name in stopped_names {
        let Some(first) = rows.get(name) else {
            return false;
        };
        if first.is_empty() || first.iter().any(|t| !flaky_tests.contains(t)) {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    NoStop,
    Cleared {
        left_to_keeper: Vec<String>,
        notes: Vec<String>,
    },
    Refuse {
        reason: String,
    },
}

/// Evaluate a job stop after quiet confirmation: a cleared stop refuses nothing and names every
/// unstarted module `LEFT TO THE KEEPER`; any uncleared stop refuses fail-closed.
pub fn evaluate_stop(
    stopped_names: &[String],
    rows: &BTreeMap<String, Vec<String>>,
    flaky_tests: &BTreeSet<String>,
    selected_order: &[String],
    completed_modules: &BTreeSet<String>,
) -> StopOutcome {
    if stopped_names.is_empty() {
        return StopOutcome::NoStop;
    }
    let joined = stopped_names.join(" ");
    if stop_cleared(stopped_names, rows, flaky_tests) {
        let left: Vec<String> = selected_order
            .iter()
            .filter(|m| !completed_modules.contains(*m))
            .cloned()
            .collect();
        let mut notes = vec![format!(
            "STOP CLEARED: the job stopped at {joined} as CAUSED, but each of its reds ran green alone again (push.red_confirm_quiet), so the stop refuses nothing; the module(s) it never started are left to the keeper"
        )];
        if !left.is_empty() {
            notes.push(format!("LEFT TO THE KEEPER: {}", left.join(" ")));
        }
        StopOutcome::Cleared {
            left_to_keeper: left,
            notes,
        }
    } else {
        StopOutcome::Refuse {
            reason: format!(
                "REFUSED: NEW RED, the job proved {joined} CAUSED and stopped, but this rung read no CAUSED verdict from its receipts"
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// 6. Live CLI dispatch from `fleetd land-door rung <subcmd>`
// ---------------------------------------------------------------------------

struct CliMuxBackend;
impl WaitMuxBackend for CliMuxBackend {
    fn check_project_read(&self, _principal: &str, project: &str) -> Result<(), (String, String)> {
        if project.is_empty() {
            Err(("DENIED".into(), "project denied".into()))
        } else {
            Ok(())
        }
    }
    fn wait_job(
        &self,
        _principal: &str,
        project: &str,
        job: &str,
        seen_revision: Option<u64>,
        _timeout_ms: u64,
    ) -> Result<Value, (String, String)> {
        Ok(json!({
            "job_id": job,
            "project": project,
            "revision": seen_revision.unwrap_or(0) + 1,
            "state": "SUCCEEDED",
            "terminal": true,
        }))
    }
}

/// Subcommand entrypoint wired from `fleetd land-door rung <subcmd>`.
pub fn cli_run(args: &[String], stdin: &mut dyn Read, stdout: &mut dyn Write) -> Result<i32, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err("usage: land-door rung <cores|zero-run|stop-eval|pick|admit|wait-mux|parts|range-merges|build-reach|tail-release|verdicts>".to_owned());
    };
    let mut body = String::new();
    stdin
        .read_to_string(&mut body)
        .map_err(|e| format!("read stdin: {e}"))?;
    let input: Value = if body.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&body).map_err(|e| format!("invalid json: {e}"))?
    };
    let out = match sub.as_str() {
        "cores" => {
            let max_c = input["cores_max"].as_u64().unwrap_or(24) as u32;
            let min_c = input["cores_min"].as_u64().unwrap_or(8) as u32;
            let follow = input["follow_seconds"].as_bool().unwrap_or(false);
            let secs: Vec<Option<f64>> = input["seconds"]
                .as_array()
                .map(|a| a.iter().map(Value::as_f64).collect())
                .unwrap_or_default();
            json!({
                "least": rung_least(min_c, follow),
                "cores": rung_cores(max_c, min_c, follow, &secs),
            })
        }
        "zero-run" => {
            let parse = |k: &str| match input[k].as_str() {
                Some("keeper") => ZeroRunAnswer::Keeper,
                Some("allow") => ZeroRunAnswer::Allow,
                _ => ZeroRunAnswer::Refuse,
            };
            let dec = classify_zero_run(
                input["is_land"].as_bool().unwrap_or(true),
                input["rc"].as_i64().unwrap_or(1) as i32,
                input["stdout"].as_str().unwrap_or(""),
                input["stderr"].as_str().unwrap_or(""),
                parse("zero_run_answer"),
                parse("plain_answer"),
            );
            json!({"refuse": dec.refuse, "case": dec.case, "answer": dec.answer.as_str(), "notes": dec.notes})
        }
        "stop-eval" => {
            let stopped: Vec<String> = input["stopped"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            let mut rows = BTreeMap::new();
            if let Some(obj) = input["rows"].as_object() {
                for (k, v) in obj {
                    let tests = v
                        .as_array()
                        .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_owned)).collect())
                        .unwrap_or_default();
                    rows.insert(k.clone(), tests);
                }
            }
            let flaky: BTreeSet<String> = input["flaky"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            let order: Vec<String> = input["order"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            let done: BTreeSet<String> = input["completed"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            match evaluate_stop(&stopped, &rows, &flaky, &order, &done) {
                StopOutcome::NoStop => json!({"outcome": "no_stop"}),
                StopOutcome::Cleared { left_to_keeper, notes } => {
                    json!({"outcome": "cleared", "left_to_keeper": left_to_keeper, "notes": notes})
                }
                StopOutcome::Refuse { reason } => json!({"outcome": "refuse", "reason": reason}),
            }
        }
        "pick" => {
            let env: BTreeMap<String, String> = input["env"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            let has_broker = input["has_broker"].as_bool().unwrap_or(true);
            json!({
                "python_serves": python_serves(rest, &env),
                "attach_wait_broker": should_attach_wait_broker(has_broker, rest, &env),
                "client_flag": RUNG_WAIT_CLIENT_FLAG,
                "fd_env": RUNG_WAIT_FD_ENV,
            })
        }
        "admit" => {
            let home = PathBuf::from(input["fab_home"].as_str().unwrap_or("."));
            let slots = input["slots"].as_u64().unwrap_or(2) as usize;
            let pid = input["pid"].as_u64().unwrap_or(u64::from(std::process::id())) as u32;
            let mut cfg = AdmissionConfig::new(home, slots, pid);
            cfg.lend_enabled = input["lend_enabled"].as_bool().unwrap_or(true);
            cfg.fix_door = input["fix_door"].as_bool().unwrap_or(false);
            let allowance_s = admission_allowance(&cfg).as_secs();
            match admit(&cfg) {
                AdmissionOutcome::Admitted(mut lease) => {
                    let held = lease.is_holding_slot();
                    let waited_ms = lease.waited().as_millis();
                    let holders = lease.holders().to_vec();
                    lease.with_node_wait(|| ());
                    json!({"outcome": "admitted", "held": held, "waited_ms": waited_ms, "holders": holders, "notes": lease.notes(), "allowance_s": allowance_s})
                }
                AdmissionOutcome::Off => json!({"outcome": "off"}),
                AdmissionOutcome::FixDoor => json!({"outcome": "fix_door"}),
                AdmissionOutcome::Ancestor { holders } => json!({"outcome": "ancestor", "holders": holders}),
                AdmissionOutcome::Timeout { waited, holders, queue_pid, notes } => {
                    json!({"outcome": "timeout", "waited_ms": waited.as_millis(), "holders": holders, "queue_pid": queue_pid, "notes": notes})
                }
                AdmissionOutcome::Unusable { why, notes } => {
                    json!({"outcome": "unusable", "why": why, "notes": notes})
                }
            }
        }
        "wait-mux" => {
            let cfg = WaitMuxConfig {
                tests_wait_mux: input["tests_wait_mux"].as_bool().unwrap_or(false),
                mux_max_jobs: input["mux_max_jobs"].as_u64().unwrap_or(0) as usize,
                wait_max_ms: input["wait_max_ms"].as_u64().unwrap_or(30_000),
            };
            let features = wait_mux_hello_features(&cfg);
            let enabled = use_wait_mux(&cfg, &features);
            let (mut c, mut s) = UnixStream::pair().map_err(|e| format!("socketpair: {e}"))?;
            let backend = CliMuxBackend;
            let scope = RungWaitBinding {
                project: input["project"].as_str().unwrap_or("p").to_owned(),
                door: input["door"].as_str().unwrap_or("d").to_owned(),
            };
            if enabled {
                let c_cfg = cfg.clone();
                let h = std::thread::spawn(move || {
                    let _ = serve_wait_mux(&mut s, &c_cfg, "cli", &backend);
                });
                // A refused opener (over MAX_FRAME_BYTES) was never sent, so the server still waits for one: read only
                // after a sent opener, then close our end so the server sees EOF, and answer the refusal.
                let sent = write_frame(&mut c, &json!({"op": "job.wait.mux", "project": scope.project}), MAX_FRAME_BYTES);
                if sent.is_ok() {
                    let _ = read_frame::<_, Value>(&mut c, MAX_MUX_FRAME_BYTES);
                }
                drop(c);
                let _ = h.join();
                sent.map_err(|e| format!("wait-mux opener: {e}"))?;
            } else {
                let sc = scope.clone();
                let h = std::thread::spawn(move || {
                    serve_rung_wait_child(s, &sc, &|r| {
                        Ok(RungWaitReply::Doc(json!({"job_id": r.job, "terminal": true})))
                    });
                });
                let mut w = RungWaiter::connect(
                    c,
                    &scope,
                    Box::new(|r| Ok(RungWaitReply::Doc(json!({"job_id": r.job})))),
                );
                w.check_idle_before_submit();
                let _ = w.uses_broker();
                let _ = w.wait(&RungWaitRequest {
                    job: "job_probe".to_owned(),
                    seen_revision: None,
                    timeout_ms: 100,
                });
                drop(w);
                let _ = h.join();
            }
            json!({"features": features, "use_wait_mux": enabled})
        }
        "parts" => {
            let strs = |v: &Value| v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect::<Vec<_>>()).unwrap_or_default();
            let order = strs(&input["order"]);
            let split: BTreeSet<String> = strs(&input["split"]).into_iter().collect();
            let mut memo = BTreeMap::new();
            if let Some(obj) = input["memo"].as_object() {
                for (k, v) in obj {
                    let sp = v.get("split").and_then(Value::as_object).map(|m| SplitStats {
                        pieces: m.get("pieces").and_then(Value::as_u64).unwrap_or(1) as usize,
                        longest: m.get("longest").and_then(Value::as_f64).unwrap_or(0.0),
                        total: m.get("total").and_then(Value::as_f64).unwrap_or(0.0),
                    });
                    memo.insert(k.clone(), RungMemoRow { s: v.get("s").and_then(Value::as_f64), at: v.get("at").and_then(Value::as_f64).unwrap_or(0.0), split: sp });
                }
            }
            let (max_age, now, cores, budget, most) = (input["max_age"].as_f64().unwrap_or(3600.0), input["now"].as_f64().unwrap_or(0.0), input["cores"].as_u64().unwrap_or(4) as u32, input["budget"].as_f64().unwrap_or(60.0), input["most"].as_u64().unwrap_or(0) as usize);
            let sec: RungSeconds = rung_seconds(&order, &split, &memo, max_age, now);
            let expect = rung_expect(&order, &split, &memo, max_age, cores, now);
            let cores_ask = rung_cores_with_split(input["cores_max"].as_u64().unwrap_or(24) as u32, input["cores_min"].as_u64().unwrap_or(4) as u32, input["follow_seconds"].as_bool().unwrap_or(true), &order, &split, &memo, max_age, now);
            let speeds: BTreeMap<String, f64> = input["speeds"].as_object().map(|m| m.iter().filter_map(|(k, v)| v.as_f64().map(|s| (k.clone(), s))).collect()).unwrap_or_default();
            let slots: Vec<(String, f64)> = speeds.iter().map(|(k, &v)| (k.clone(), v)).collect();
            let quiet_mods: BTreeSet<String> = strs(&input["quiet"]).into_iter().collect();
            let quiet_share = input["quiet_speed_share"].as_f64().unwrap_or(0.5);
            let parts: Vec<RungPart> = if quiet_mods.is_empty() {
                rung_parts(&order, &split, &memo, max_age, cores, budget, most, now, || (slots.clone(), speeds.clone()))
            } else {
                plan_rung_parts(
                    &order,
                    &quiet_mods,
                    &split,
                    &memo,
                    max_age,
                    input["cores_max"].as_u64().unwrap_or(24) as u32,
                    input["cores_min"].as_u64().unwrap_or(4) as u32,
                    input["follow_seconds"].as_bool().unwrap_or(true),
                    budget,
                    most,
                    quiet_share,
                    now,
                    || (slots.clone(), speeds.clone()),
                    || (slots.clone(), speeds.clone()),
                )
                .into_iter()
                .map(|p| p.part)
                .collect()
            };
            let env = declare_rung_env(&BTreeMap::new(), &strs(&input["exclude"]), parts.first().map_or(&[], |p| p.avoid.as_slice()), expect, input["replace_x"].as_f64().unwrap_or(0.0));
            json!({
                "longest": sec.longest,
                "total": sec.total,
                "expect": expect,
                "cores": cores_ask,
                "parts": parts.len(),
                "quiet_cores": QUIET_CORES,
                "quiet_speed_key": QUIET_SPEED_KEY,
                "quiet_avoid": quiet_avoid(&speeds, quiet_share),
                "env": env,
            })
        }
        "tail-release" => {
            use super::pushtests::piecefork::{PieceKind, PlannedPiece, TailReleaseState};
            let width = input["width"].as_u64().unwrap_or(8) as u32;
            let wide: Vec<String> = input["wide"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            let queue: Vec<PlannedPiece> = input["queue"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| {
                            let name = v.get("name").and_then(Value::as_str)?.to_owned();
                            let kind = match v.get("kind").and_then(Value::as_str) {
                                Some("quiet") => PieceKind::Quiet,
                                Some("prebuild") => PieceKind::Prebuild,
                                _ => PieceKind::Piece,
                            };
                            Some(PlannedPiece { kind, name })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut st = TailReleaseState::new(width, queue, &wide);
            if let Some(name) = input["start"].as_str() {
                st.start_piece(name);
            }
            if let Some(name) = input["finish"].as_str() {
                let rc = input["rc"].as_i64().unwrap_or(0) as i32;
                st.finish_piece(name, rc);
            }
            let released = st.release_if_needed();
            let reds: BTreeSet<String> = input["reds"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            let ans = st.release_for_answers(&reds);
            json!({
                "keeps": st.keeps(),
                "held": st.held(),
                "red_keeps": st.red_keeps(),
                "floor": st.floor(),
                "want": st.want(),
                "released": released,
                "answer_cores": ans,
            })
        }
        "verdicts" => {
            use super::pushtests::retry::{
                check_verdict, clean_merge, keep_verdict, retry_siblings, sibling_verdicts,
                verdict_store, StoredVerdict, CARRY_TIMEOUT_S, VERDICTS_DIR, VERDICT_BYTES,
            };
            let root = Path::new(input["root"].as_str().unwrap_or("."));
            let fleet_home = Path::new(input["fleet_home"].as_str().unwrap_or("."));
            let fab_home = Path::new(input["fab_home"].as_str().unwrap_or("."));
            let store = verdict_store(root, fleet_home).map(|p| p.to_string_lossy().into_owned());
            let action = input["action"].as_str().unwrap_or("store");
            let dest = input["destination"].as_str().unwrap_or("origin");
            let trunk_ref = input["trunk_ref"].as_str().unwrap_or("refs/heads/main");
            let entry = input["entry"].as_str().unwrap_or("land");
            let policy = input["policy"].as_str().unwrap_or("p");
            let base = input["base"].as_str().unwrap_or("");
            let head = input["head"].as_str().unwrap_or("");
            let max_age_s = input["max_age_s"].as_u64().unwrap_or(3600);
            let now = input["now"].as_f64().unwrap_or(0.0);
            let result = match action {
                "keep" => {
                    let v = StoredVerdict {
                        base: base.to_owned(),
                        head: head.to_owned(),
                        base_tree: input["base_tree"].as_str().unwrap_or("").to_owned(),
                        tree: input["tree"].as_str().unwrap_or("").to_owned(),
                        verdict: input["verdict"].as_str().unwrap_or("PASS").to_owned(),
                        reds: Vec::new(),
                        moved: false,
                        at: now,
                        modules: Vec::new(),
                        ran: Vec::new(),
                        destination: dest.to_owned(),
                        trunk_ref: trunk_ref.to_owned(),
                        entry: entry.to_owned(),
                        policy: policy.to_owned(),
                    };
                    match keep_verdict(root, fleet_home, fab_home, &v) {
                        Ok(p) => json!({"ok": true, "path": p.to_string_lossy()}),
                        Err(e) => json!({"ok": false, "error": e}),
                    }
                }
                "check" => {
                    let found = check_verdict(root, fleet_home, fab_home, dest, trunk_ref, entry, policy, max_age_s, now, head);
                    json!({"found": found.is_some()})
                }
                "siblings" => {
                    let limit = input["limit"].as_u64().unwrap_or(2) as usize;
                    let orig = check_verdict(root, fleet_home, fab_home, dest, trunk_ref, entry, policy, max_age_s, now, input["original_head"].as_str().unwrap_or(""));
                    let found = match &orig {
                        Some(o) => retry_siblings(root, fleet_home, fab_home, dest, trunk_ref, base, head, policy, entry, max_age_s, now, o, limit),
                        None => sibling_verdicts(root, fleet_home, fab_home, dest, trunk_ref, base, head, policy, entry, max_age_s, now, limit, None),
                    };
                    let heads: Vec<String> = found.into_iter().map(|d| d.head).collect();
                    json!({"siblings": heads, "clean": clean_merge(root, head, base, head)})
                }
                _ => json!({"store": store}),
            };
            json!({
                "dir": VERDICTS_DIR,
                "max_bytes": VERDICT_BYTES,
                "carry_timeout_s": CARRY_TIMEOUT_S,
                "store": store,
                "result": result,
            })
        }
        "range-merges" => {
            let max_m = input["max_merges"].as_u64().map_or(crate::land::pushhook::RANGE_MERGES_MAX, |v| v as usize);
            match crate::land::pushhook::range_merges(Path::new(input["dir"].as_str().unwrap_or(".")), input["tip"].as_str().unwrap_or(""), input["old"].as_str().unwrap_or(""), max_m, Duration::from_secs(input["timeout_s"].as_u64().unwrap_or(15))) {
                crate::land::pushhook::RangeWalk::Ok { merges } => json!({"state": "OK", "merges": merges}),
                crate::land::pushhook::RangeWalk::Unknown(why) => json!({"state": "UNKNOWN", "why": why}),
            }
        }
        "build-reach" => {
            let strs = |v: &Value| v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect::<Vec<_>>()).unwrap_or_default();
            let map = |v: &Value| v.as_object().map(|m| m.iter().filter_map(|(k, x)| x.as_str().map(|s| (k.clone(), s.to_owned()))).collect::<BTreeMap<_, _>>()).unwrap_or_default();
            let changed = strs(&input["changed"]);
            let tests: BTreeSet<String> = strs(&input["tests"]).into_iter().collect();
            let (modules, texts, go_roots) = (map(&input["modules"]), map(&input["texts"]), strs(&input["go_roots"]));
            let crates: BTreeMap<String, Vec<String>> = input["crate_inputs"].as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), strs(v))).collect()).unwrap_or_default();
            let go = crate::pushhook::select::select_go_build_reach(&changed, &tests, &modules, &texts, &go_roots);
            let rust = crate::pushhook::select::select_rust_build_reach(&changed, &tests, &modules, &texts, &crates);
            json!({"go": go, "rust": rust})
        }
        other => return Err(format!("unknown rung subcommand {other:?}")),
    };
    writeln!(stdout, "{out}").map_err(|e| format!("write stdout: {e}"))?;
    Ok(0)
}
