//! The `visit` driver: one job at a time on a computer that belongs to a person, such as a Mac that tests need now and
//! then. Fab holds nothing there: no probe, no cleaning, no files between jobs. Each job is one run of the executor's
//! `command` (scripts/mac-job of this repository: a sandbox that shuts the person's files, its own limits, a folder that
//! goes at the end), started here as a local process, so its record, its log, its wall and its cancel are fab's own.
//!
//! ```json
//! "executors": { "mac": { "driver": "visit", "host": "SSH-NAME", "os": "darwin", "command": ["/path/to/mac-job"] } }
//! ```
//!
//! - It never gets a job by placement: only a job that says `--require os=darwin` goes there (`route`).
//! - `network`: `none` (as shipped), `loopback` (that computer only) or `any`. Every job there has what the row says and
//!   cannot ask for more; `any` also opens the house network and this computer's own ports.
//! - "Not now" (a person uses it, or it is asleep and does not answer) sends the job back to the queue, no attempt charged;
//!   it is asked again after `again_s` (600), and once it has waited `tell_after_s` (a day) its reason says so. The driver
//!   believes that only from the command's own word in the file MAC_JOB_SAYS together with exit 75: a job that ends with 75
//!   has ended. A connection lost while the job ran is a lost job, as on any node.
//! - `wall_s` (3600) bounds each job, under the job's own wall. The other limits are the command's own.
//! - The job's commit comes along as plain files without `.git`, in the folder it starts in. Its artifacts are named from that
//!   folder and bounded as on any node; only they come back, links left out. Environment variables and staged input are
//!   refused, not dropped: a person's computer gets no secret by accident.

use crate::engine::{AttemptSight, ExecutionOutput, ExecutionRequest, Executor, LocalProcessExecutor, SubmitRequest, WallLookup};
use crate::store::NodeRecord;
use crate::{ErrorCode, FabConfig, FabError};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

pub const DRIVER: &str = "visit";
/// The command's exits for "not now" and for a connection lost under the job, each only beside its word in MAC_JOB_SAYS.
const WAIT: i32 = 75;
const LOST: i32 = 255;
const SOURCE: &str = "source.tar";
/// $0 the commit's files; the rest the job's command.
const UNPACK: &str = r#"mkdir src && tar -xf "$0" -C src && rm "$0" && cd src && exec "$@""#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Visit { executor: String, command: Vec<String>, os: String, network: Option<&'static str>, wall_s: u64, again_s: u64, tell_after_s: u64 }

impl Visit {
    pub(crate) fn os(&self) -> &str { &self.os }
}

/// The rows of the `visit` driver by their host, and why each other one is no row: a wrong row takes no job, and stops no fabd.
pub(crate) fn rows(config: &FabConfig) -> (BTreeMap<String, Visit>, Vec<String>) {
    let (mut rows, mut wrong) = (BTreeMap::new(), Vec::new());
    for (id, row) in config.extra.get("executors").and_then(Value::as_object).into_iter().flatten() {
        if row.get("driver").and_then(Value::as_str) != Some(DRIVER) { continue; }
        match read(id, row) {
            Ok((host, _)) if rows.contains_key(&host) => wrong.push(format!("executors.{id}: {host} has a row already")),
            Ok((host, visit)) => { rows.insert(host, visit); }
            Err(why) => wrong.push(format!("executors.{id}: {why}")),
        }
    }
    (rows, wrong)
}

fn read(id: &str, row: &Value) -> Result<(String, Visit), String> {
    let word = |key: &str| row.get(key).and_then(Value::as_str)
        .filter(|w| !w.is_empty() && !w.starts_with('-') && w.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
        .map(str::to_owned).ok_or_else(|| format!("{key} must be one plain word"));
    let command: Vec<String> = row.get("command").and_then(Value::as_array).into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect();
    if !command.first().is_some_and(|c| c.starts_with('/')) { return Err("command must be a list that starts with an absolute path".to_owned()); }
    let network = match row.get("network").map_or(Some("none"), Value::as_str) {
        Some("none") => None,
        Some("loopback") => Some("--loopback"),
        Some("any") => Some("--network"),
        _ => return Err("network must be none, loopback or any".to_owned()),
    };
    let secs = |key: &str, shipped: u64| match row.get(key) {
        None => Ok(shipped),
        Some(v) => v.as_u64().filter(|s| *s > 0).ok_or_else(|| format!("{key} must be a whole number of seconds")),
    };
    Ok((word("host")?, Visit { executor: id.to_owned(), command, os: word("os")?, network, wall_s: secs("wall_s", 3600)?, again_s: secs("again_s", 600)?, tell_after_s: secs("tell_after_s", 86_400)? }))
}

/// A job that asks for the `os` of a visited computer goes there and nowhere else; one that names the computer alone is refused.
pub(crate) fn route(config: &FabConfig, req: &mut SubmitRequest) -> Result<(), FabError> {
    let rows = rows(config).0;
    if rows.is_empty() { return Ok(()); }
    let requires = crate::requirements::declared_list(req)?;
    let asks = |v: &Visit| requires.iter().any(|r| r.strip_prefix("os=") == Some(v.os.as_str()));
    let found = match req.pin_host.as_deref() {
        Some(host) => match rows.get_key_value(host) {
            Some((_, v)) if !asks(v) =>
                return Err(FabError::bad_request(format!("{host} belongs to a person and takes only a job that asks for it: add --require os={}", v.os))),
            found => found,
        },
        None => rows.iter().find(|(_, v)| asks(v)),
    };
    let Some((host, visit)) = found else { return Ok(()) };
    if req.workdir.is_some() || req.extra.get("input").is_some_and(|v| !v.is_null()) || !req.env.is_empty() {
        return Err(FabError::bad_request(format!("a job on {host} takes its commit and its command, no working folder, staged input or environment variables")));
    }
    req.pin_host = Some(host.clone());
    req.strict = true;
    // One job at a time: the node has one core here, and the command holds the cores there.
    (req.min_cores, req.max_cores) = (Some(1), Some(1));
    req.extra.insert("executor".to_owned(), json!(visit.executor));
    req.extra.insert("strict_reason".to_owned(), json!(format!("only {host} has os={}", visit.os)));
    Ok(())
}

/// The record of each visited computer: one core, its os as its row states it, no reading of anything, and no placement.
pub(crate) fn node_fields(visit: &Visit) -> Value {
    json!({ "total_cores": 1, "executor": visit.executor, "auto_place": false, "capabilities": { "os": [visit.os] } })
}

/// Why a visit row does not get the computer it names.
pub(crate) fn another_kind(host: &str) -> String {
    format!("node {host} has a record of another kind; fab node remove it, then the visit row takes it")
}

/// Whether this record is a visited computer's. Nothing probes one, so its rows say `visited` and no reader judges it by a probe.
pub(crate) fn visited(rows: &BTreeMap<String, Visit>, node: &NodeRecord) -> bool {
    rows.get(&node.host).is_some_and(|v| node.executor.as_deref() == Some(v.executor.as_str()))
}

/// Runs each job as one local process of the row's command.
pub(crate) struct VisitExecutor { rows: BTreeMap<String, Visit>, results: PathBuf, timeout_s: u64, local: LocalProcessExecutor, waits: Mutex<BTreeMap<String, String>> }

impl VisitExecutor {
    pub(crate) fn from_config(config: &FabConfig) -> Option<Self> {
        let rows = rows(config).0;
        let results = config.data_dir.join("results");
        (!rows.is_empty()).then(|| Self {
            rows, timeout_s: config.default_job_timeout_secs,
            local: LocalProcessExecutor::new(results.clone(), config.default_job_timeout_secs).with_inputs_dir(config.inputs_dir()).with_poll(Duration::from_millis(config.executor_poll_ms)),
            results, waits: Mutex::default(),
        })
    }

    fn row(&self, host: &str) -> Result<&Visit, FabError> {
        self.rows.get(host).ok_or_else(|| FabError::new(ErrorCode::Unavailable, format!("no visit row names {host}")))
    }
    /// One attempt's own folder: a second attempt of the job finds nothing of the first.
    fn room(&self, req: &ExecutionRequest) -> PathBuf { self.results.join(&req.job_id).join(format!("visit-{}", req.attempt_id)) }
}

impl Executor for VisitExecutor {
    fn bind_wall_lookup(&self, lookup: WallLookup) { self.local.bind_wall_lookup(lookup); }
    fn owns_host(&self, host: &str) -> bool { self.rows.contains_key(host) }
    fn handles_node(&self, node: &NodeRecord) -> bool {
        visited(&self.rows, node)
    }

    fn prepare(&self, req: &ExecutionRequest) -> Result<(), FabError> {
        self.row(&req.host)?;
        // What came back lands beside the commit's files, in a folder that must be empty.
        std::fs::create_dir_all(self.room(req).join("back"))?;
        let Some(tip) = req.tip.as_deref() else { return Ok(()) };
        if tip.is_empty() || !tip.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(FabError::bad_request(format!("invalid source tip '{tip}'"))); }
        let bare = req.source_bare_dir.as_ref().ok_or_else(|| FabError::not_found(format!("source bare repository missing for requested tip '{tip}'")))?;
        let mut git = Command::new("git");
        for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"] { git.env_remove(var); }
        git.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C").arg(bare).args(["archive", "--format=tar", "-o"]).arg(self.room(req).join(SOURCE)).arg(tip);
        let ran = fleetd_infra::child::capped(&mut git, None, Duration::from_secs(300), 1 << 20)?;
        if ran.ok() { Ok(()) } else { Err(FabError::internal(format!("git archive {tip} failed: {}", ran.err_text().trim()))) }
    }

    fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError> {
        let (visit, room) = (self.row(&req.host)?, self.room(req));
        let (source, back) = (room.join(SOURCE), room.join("back"));
        let mut command = visit.command.clone();
        command.extend(visit.network.map(str::to_owned));
        if req.tip.is_some() { command.extend(["--in".to_owned(), source.display().to_string()]); }
        if !req.artifacts.is_empty() {
            command.extend(["--out".to_owned(), back.display().to_string(), "--from".to_owned(), if req.tip.is_some() { "src" } else { "." }.to_owned()]);
            // As the collector reads each name, which looks in `back` for them.
            for name in &req.artifacts { command.push(format!("--take={}", name.strip_prefix("worktree/").unwrap_or(name))); }
        }
        command.extend([req.host.clone(), "--".to_owned()]);
        if req.tip.is_some() { command.extend(["/bin/sh", "-c", UNPACK, SOURCE].map(str::to_owned)); }
        command.extend(req.command.iter().cloned());
        // Never the job's own environment: MAC_JOB_IDLE_MIN in it would be the person's ten minutes gone.
        let mut env = BTreeMap::from([("MAC_JOB_WALL_S".to_owned(), req.timeout_secs.unwrap_or(self.timeout_s).min(visit.wall_s).to_string())]);
        // With room for the archive's own bytes: which file is too large is the collector's to say.
        env.insert("MAC_JOB_OUT_MB".to_owned(), ((crate::engine::local_artifact_cap() >> 20) + 64).to_string());
        let says = room.join("says");
        env.insert("MAC_JOB_SAYS".to_owned(), says.display().to_string());
        let exit_key = crate::node_runner::INTERNAL_ARTIFACT_ERROR_EXIT_ENV;
        if let Some(code) = req.env.get(exit_key) { env.insert(exit_key.to_owned(), code.clone()); }
        let ran = self.local.execute(&ExecutionRequest {
            command, env, cores: 1, workdir: Some(back.display().to_string()), tip: None, source_bare_dir: None, memory_props: Vec::new(), ..req.clone()
        });
        let word = fleetd_infra::fs::read_regular(&says).map(|raw| String::from_utf8_lossy(&raw).trim().to_owned()).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&room);
        if let Some(out) = ran.as_ref().ok().filter(|o| !o.cancelled && !o.overrun) {
            if let (WAIT, Some(why)) = (out.exit_code, word.strip_prefix("wait ")) {
                if let Ok(mut waits) = self.waits.lock() { waits.insert(req.attempt_id.clone(), why.to_owned()); }
            } else if out.exit_code == LOST && word == "lost" {
                return Err(FabError::new(ErrorCode::Unavailable, format!("the connection to {} was lost while the job ran there", req.host)));
            }
        }
        // The CPU and the core of the ssh client here say nothing of the job.
        ran.map(|out| ExecutionOutput { cpu_s: None, reserved_cpus: Vec::new(), ..out })
    }

    fn asked_to_wait(&self, host: &str, attempt_id: &str) -> Option<(String, u64)> {
        let (visit, why) = (self.rows.get(host)?, self.waits.lock().ok()?.remove(attempt_id)?);
        Some((format!("{host}: not now: {why}; asked again after {} s", visit.again_s), visit.again_s.saturating_mul(1000)))
    }
    fn long_wait(&self, host: &str, waited_ms: u64) -> Option<String> {
        let hours = waited_ms / 3_600_000;
        self.rows.get(host).filter(|v| waited_ms >= v.tell_after_s.saturating_mul(1000))
            .map(|_| format!("; it has waited {hours} h for {host}: is that computer still there and on?"))
    }

    fn cancel_attempt(&self, attempt_id: &str) -> Result<bool, FabError> { self.local.cancel_attempt(attempt_id) }
    /// A client that dies with its fabd ends the job there within seconds: the command's own rule. Nothing is left to stop.
    fn cancel_persisted_attempt(&self, host: &str, _key: &str, _executor_hint: Option<&str>) -> Result<bool, FabError> { self.row(host).map(|_| false) }
    /// The cores there are the command's own.
    fn resize_attempt(&self, attempt_id: &str, _cores: u32) -> Result<u32, FabError> { self.local.resize_attempt(attempt_id, 1) }
    fn expect_launch(&self, attempt_id: &str) { self.local.expect_launch(attempt_id); }
    fn settled(&self, attempt_id: &str) { self.local.settled(attempt_id); }
    fn is_attempt_alive(&self, attempt_id: &str) -> Option<bool> { self.local.is_attempt_alive(attempt_id) }
    /// A quiet ssh client is no hang: what the job does there cannot be read here, and the command's own wall ends it.
    fn observe_attempt(&self, attempt_id: &str) -> AttemptSight {
        match self.local.observe_attempt(attempt_id) {
            AttemptSight::Seen(mut seen) => { seen.waiting_on = Some("a visit".to_owned()); seen.unmetered = vec![DRIVER.to_owned()]; AttemptSight::Seen(seen) }
            other => other,
        }
    }
}
