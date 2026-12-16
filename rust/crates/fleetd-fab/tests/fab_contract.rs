//! Gen5 Duty 3 (`fleetd-fab`) real `fabd` binary lifecycle and Gen3 oracle contract tests.
//!
//! Spawns the real compiled `fabd` binary (`CARGO_BIN_EXE_fabd`), verifies Gen3 CLI flags,
//! production-root refusal, Gen3 `fabd.json` + `defaults.json` settings loading, live framed
//! RPCs over `fabd.sock`, clean `SIGTERM` drain + socket unlink, and replays every scenario
//! recorded by `blackbox/03-fab/contract/oracle.py` against Gen3 `fabd` covering all 55 Duty 3
//! `socket_op:fabd:*` ops in `ledger/rows.jsonl`.

#![forbid(unsafe_code)]

use super::common;

use fleetd_fab::wire::{read_frame, write_frame};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const FABD_BIN: &str = env!("CARGO_BIN_EXE_fabd");
const MAX_FRAME: usize = 16 * 1024 * 1024;
/// How many of the service's own budgets a test waits before it gives up. A loaded node can take several
/// multiples of one ceiling to bind, place a job or drain, and a tight literal (the old `READY_TIMEOUT =
/// 10s`, `EXIT_TIMEOUT = 10s`, a `15s` socket read) went red under hub load. Every wait below is computed
/// from the service's own budget (`DEFAULT_STARTUP_WAIT_MS`, the config's `drain_wait_s` x
/// `stop_drain_fraction`, its `conn_io_timeout_ms` and `job_wait_max_ms`) times this, so the test's ceiling
/// moves with the service's rather than beside it.
const BUDGET_MULTIPLE: u32 = 4;
/// A floor on the readiness and exit waits: the daemon's startup and drain budgets are configurable per
/// domain, and a test must still allow a real process to fork, bind and unlink even from a tiny budget.
const MIN_WAIT: Duration = Duration::from_secs(10);
/// The live daemon's wait.max_ms setting, and the ceiling each of the test's job.wait calls is clamped to.
const WAIT_MAX_MS: u64 = 4000;

/// `budget * multiple`, floored at `MIN_WAIT`: the wait a test spends on a step the service itself bounds.
fn bounded_wait(budget: Duration, multiple: u32) -> Duration {
    (budget * multiple).max(MIN_WAIT)
}

/// A clean `SIGTERM` stop's budget: the acceptor drains every in-flight call, then unlinks the socket, all
/// within `drain_wait_s * stop_drain_fraction` (fleetd_infra::accept::Acceptor::drain_and_stop). The daemon
/// reaches that drain from its own config; a test waiting for the exit derives the same ceiling here.
fn exit_budget(cfg: &fleetd_fab::FabConfig) -> Duration {
    Duration::from_secs(cfg.drain_wait_s).mul_f64(cfg.stop_drain_fraction)
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("repo root")
}

fn scratch_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = std::env::temp_dir();
    let dir = base.join(format!(
        "g5fabd-{tag}-{}-{}-{seq}",
        std::process::id(),
        fleetd_fab::now_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn send_sigterm(pid: u32) {
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("invoke kill -TERM");
    assert!(status.success(), "kill -TERM {pid} failed");
}

fn wait_exit(child: &mut Child, timeout: Duration) -> i32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait fabd") {
            return status.code().unwrap_or(-1);
        }
        assert!(
            Instant::now() < deadline,
            "fabd pid={} did not exit within {timeout:?}",
            child.id()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A test's wait for a step the service itself bounds is never tighter than the service's own budget: the
/// load-flake class is a tight literal (`10s`, `15s`, `5s`) that a hub-loaded node outruns. Should a future
/// edit put back a literal below a budget, the waits derived through `bounded_wait` stop being a multiple of
/// that budget and this goes red before the flake reaches a land.
#[test]
fn test_waits_derive_from_the_service_budget_not_a_tighter_literal() {
    let cfg = fleetd_fab::FabConfig::default();
    for (name, budget) in [
        (
            "readiness",
            Duration::from_millis(fleetd_fab::DEFAULT_STARTUP_WAIT_MS),
        ),
        ("exit", exit_budget(&cfg)),
        ("conn_io", Duration::from_millis(cfg.conn_io_timeout_ms)),
        ("job_wait", Duration::from_millis(cfg.job_wait_max_ms)),
    ] {
        let wait = bounded_wait(budget, BUDGET_MULTIPLE);
        assert!(
            wait >= budget,
            "a test wait for {name} ({wait:?}) must not be tighter than the service budget ({budget:?})"
        );
        assert_eq!(
            wait,
            (budget * BUDGET_MULTIPLE).max(MIN_WAIT),
            "the {name} wait ({wait:?}) must derive from its budget ({budget:?}) x {BUDGET_MULTIPLE}, \
             never a literal"
        );
    }
    // A budget may be set down to nothing; the test's wait keeps its floor so a real process still gets time
    // to fork, bind and unlink, where a bare `budget x multiple` would collapse to 0.
    assert_eq!(bounded_wait(Duration::ZERO, BUDGET_MULTIPLE), MIN_WAIT);
}

/// One framed RPC over `fabd.sock`; when `io` is named, it bounds this socket's read and write directly
/// (a caller that reads the daemon's own `conn_io_budget`). `None` leaves the socket's own default.
fn rpc_call_within(sock: &Path, token: Option<&str>, request: &Value, io: Option<Duration>) -> Value {
    let mut stream = UnixStream::connect(sock).expect("connect fabd.sock");
    if let Some(io) = io {
        stream.set_read_timeout(Some(io)).expect("read timeout");
        stream.set_write_timeout(Some(io)).expect("write timeout");
    }
    let mut hello = json!({ "proto": 1 });
    if let Some(tok) = token {
        hello["token"] = json!(tok);
    }
    write_frame(&mut stream, &hello, MAX_FRAME).expect("write hello");
    let hello_resp: Value = read_frame(&mut stream, MAX_FRAME).expect("read hello_resp");
    if hello_resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return hello_resp;
    }
    write_frame(&mut stream, request, MAX_FRAME).expect("write request");
    read_frame(&mut stream, MAX_FRAME).expect("read response")
}

struct RunningFabd {
    child: Child,
    sock: PathBuf,
    token: String,
    banner: String,
    /// The config the daemon itself loaded (fabd.json + `--settings`): its budgets bound every test wait.
    config: fleetd_fab::FabConfig,
}

impl RunningFabd {
    fn start(
        state_root: &Path,
        domain: &str,
        policy: Option<&Value>,
        extra_settings: Option<&Path>,
    ) -> Self {
        let init = Command::new(FABD_BIN)
            .args([
                "--state-root",
                state_root.to_str().expect("utf8 state_root"),
                "init",
                "--name",
                domain,
            ])
            .output()
            .expect("run fabd init");
        assert!(
            init.status.success(),
            "fabd init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        let init_doc: Value = serde_json::from_slice(&init.stdout).expect("parse init json");
        let sock = PathBuf::from(init_doc["socket"].as_str().expect("init socket"));
        let token_path = PathBuf::from(
            init_doc["admin_token_file"]
                .as_str()
                .expect("init admin_token_file"),
        );
        let mode = std::fs::metadata(&token_path)
            .expect("stat token")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "domain-admin.token must be 0600");
        let token = std::fs::read_to_string(&token_path)
            .expect("read token")
            .trim()
            .to_owned();
        assert!(!token.is_empty(), "admin token must be non-empty");

        if let Some(pol) = policy {
            let conf_path = state_root.join("fabd.json");
            let mut conf: Value =
                serde_json::from_slice(&std::fs::read(&conf_path).expect("read fabd.json"))
                    .expect("parse fabd.json");
            conf["policy"] = pol.clone();
            std::fs::write(&conf_path, serde_json::to_vec_pretty(&conf).unwrap())
                .expect("write fabd.json");
        }

        let mut cmd = Command::new(FABD_BIN);
        cmd.args([
            "--state-root",
            state_root.to_str().expect("utf8 state_root"),
        ]);
        if let Some(sp) = extra_settings {
            cmd.args(["--settings", sp.to_str().expect("utf8 settings")]);
        }
        cmd.arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Read the exact config the daemon will load (`fabd serve` uses this same loader), so the test's
        // readiness/exit/io waits are the daemon's own budgets, not a literal that a loaded node outruns.
        let config = fleetd_fab::daemon::load_fab_config(state_root, None, extra_settings)
            .expect("load the daemon's config for its budgets");
        let mut child = cmd.spawn().expect("spawn fabd serve");

        let stdout = child.stdout.take().expect("stdout pipe");
        let mut reader = BufReader::new(stdout);
        let mut banner = String::new();
        let deadline = Instant::now()
            + bounded_wait(Duration::from_millis(fleetd_fab::DEFAULT_STARTUP_WAIT_MS), BUDGET_MULTIPLE);
        while Instant::now() < deadline {
            banner.clear();
            let n = reader.read_line(&mut banner).expect("read banner line");
            if n > 0 && banner.contains("fabd: domain ") {
                break;
            }
            if let Some(status) = child.try_wait().expect("try_wait") {
                panic!("fabd exited early ({status}) before banner");
            }
        }
        assert!(
            banner.contains("fabd: domain "),
            "missing readiness banner; got {banner:?}"
        );
        assert!(sock.exists(), "fabd.sock was not bound at {}", sock.display());

        Self {
            child,
            sock,
            token,
            banner,
            config,
        }
    }

    /// One framed RPC bounded by the daemon's own per-call ceiling (`conn_io_timeout_ms` x `BUDGET_MULTIPLE`),
    /// never the socket's default and never a literal: a loaded node's reply is what this wait must outlast.
    fn rpc(&self, token: Option<&str>, request: &Value) -> Value {
        rpc_call_within(
            &self.sock,
            token,
            request,
            Some(bounded_wait(Duration::from_millis(self.config.conn_io_timeout_ms), BUDGET_MULTIPLE)),
        )
    }

    fn stop_and_assert_clean(mut self) {
        send_sigterm(self.child.id());
        let code = wait_exit(&mut self.child, bounded_wait(exit_budget(&self.config), BUDGET_MULTIPLE));
        assert_eq!(code, 0, "fabd must exit 0 after SIGTERM drain");
        assert!(
            !self.sock.exists(),
            "fabd must unlink {} on clean shutdown",
            self.sock.display()
        );
    }
}

#[test]
fn fabd_cli_help_missing_root_and_production_refusal() {
    let help = Command::new(FABD_BIN)
        .arg("--help")
        .output()
        .expect("fabd --help");
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("usage: fabd"));

    let missing = Command::new(FABD_BIN)
        .env_remove("FABD_STATE_ROOT")
        .arg("serve")
        .output()
        .expect("fabd serve without state root");
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("REFUSED: no state root bound"),
        "stderr: {}",
        String::from_utf8_lossy(&missing.stderr)
    );

    let root = scratch_dir("prod");
    let prod = root.join("protected-estate");
    std::fs::create_dir_all(&prod).expect("mkdir prod");
    let target = prod.join("sub");
    let refused = Command::new(FABD_BIN)
        .env("FABD_PRODUCTION_ROOTS", &prod)
        .args(["--state-root", target.to_str().unwrap(), "init"])
        .output()
        .expect("fabd init in production root");
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("REFUSED:"),
        "stderr: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(!target.exists(), "refused init must write nothing");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fabd_binary_lifecycle_settings_and_live_job_execution() {
    let root = scratch_dir("live");
    let state_root = root.join("fabd");
    let settings_path = root.join("override.json");
    std::fs::write(
        &settings_path,
        serde_json::to_vec_pretty(&json!({
            "service": {
                "stream.max_connections": 32,
                "wait.max_ms": WAIT_MAX_MS,
                // The node this host's prober measures ("local") reads busy here at any idle below 100%, as it does
                // on a loaded test node: a job must still run on a node the test declares (local-box, below), whose
                // capacity no shared-host reading decides.
                "placement.min_idle_pct": 100.0,
                "service.drain_s": 5,
                "input.read_timeout_s": 30
            }
        }))
        .unwrap(),
    )
    .expect("write override.json");

    let daemon = RunningFabd::start(&state_root, "live-domain", None, Some(&settings_path));
    assert!(daemon.banner.contains("domain live-domain"));

    // Idempotent --if-absent init must succeed and preserve fabd.json.
    let again = Command::new(FABD_BIN)
        .args([
            "--state-root",
            state_root.to_str().unwrap(),
            "init",
            "--if-absent",
        ])
        .output()
        .expect("init --if-absent");
    assert!(again.status.success());

    // Unauthenticated ping succeeds; unauthenticated whoami refuses UNAUTHORIZED.
    let ping = daemon.rpc(None, &json!({ "op": "ping" }));
    assert_eq!(ping["ok"], json!(true));
    let unauth = daemon.rpc(None, &json!({ "op": "whoami" }));
    assert_eq!(unauth["ok"], json!(false));

    // Authenticated RPCs + live local job execution over the real fabd binary.
    let who = daemon.rpc(Some(&daemon.token), &json!({ "op": "whoami" }));
    assert_eq!(who["ok"], json!(true));

    let proj = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "admin.project.add", "name": "demo" }),
    );
    assert_eq!(proj["ok"], json!(true));

    let repo = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "admin.repo.add", "project": "demo", "name": "demo-repo" }),
    );
    assert_eq!(repo["ok"], json!(true));

    let grant = daemon.rpc(
        Some(&daemon.token),
        &json!({
            "op": "admin.grant.add",
            "principal": "root",
            "project": "demo",
            "repo": "demo-repo",
            "capability": "*"
        }),
    );
    assert_eq!(grant["ok"], json!(true), "admin.grant.add: {grant}");

    let node = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.register", "host": "local-box", "total_cores": 4, "executor": "local" }),
    );
    assert_eq!(node["ok"], json!(true));

    let submitted = daemon.rpc(
        Some(&daemon.token),
        &json!({
            "op": "job.submit",
            "project": "demo",
            "repo": "demo-repo",
            "kind": "TEST",
            "argv": ["/bin/sh", "-c", "echo fabd-binary-live-ok"],
            "idempotency_key": "live-bin-job-0001"
        }),
    );
    assert_eq!(submitted["ok"], json!(true), "job.submit: {submitted}");
    let job_id = submitted["job"]
        .as_str()
        .or_else(|| submitted["job_id"].as_str())
        .or_else(|| submitted["job"]["id"].as_str())
        .expect("job_id")
        .to_owned();

    // gen3's follower: job.wait with the revision last seen, until the job ends, within a few of the daemon's own
    // wait.max_ms ceilings (a loaded node may take seconds to place it). The ceiling is the daemon's own budget
    // (read back from its config), and `follow_to_end` multiplies it by `FOLLOW_ROUNDS`, so the wait scales with
    // the service rather than a literal. The record it ends on must read terminal and SUCCEEDED, where an
    // `ok`-only check would stay green.
    let waited = common::follow_to_end(
        |mut request| {
            request["op"] = json!("job.wait");
            daemon.rpc(Some(&daemon.token), &request)
        }, "demo",
        &job_id,
        daemon.config.job_wait_max_ms,
    );
    assert_eq!(waited["ok"], json!(true), "job.wait: {waited}");
    assert_eq!(
        waited["job"]["state"], "SUCCEEDED",
        "job.wait must return the job once it is done, not the queued record: {waited}"
    );
    assert_eq!(
        waited["job"]["terminal"], true,
        "job.wait must return a terminal record: {waited}"
    );
    assert_eq!(
        waited["job"]["exit_code"], 0,
        "the waited job's command exited 0: {waited}"
    );

    let log_resp = daemon.rpc(
        Some(&daemon.token),
        &json!({ "project": "demo", "op": "job.log", "job_id": job_id, "offset": 0 }),
    );
    assert_eq!(log_resp["ok"], json!(true), "job.log: {log_resp}");
    // The log is the LIVE command's output, not an empty page: the job ran `/bin/sh -c "echo fabd-binary-live-ok"`.
    assert!(
        log_resp["log"]
            .as_str()
            .is_some_and(|text| text.contains("fabd-binary-live-ok")),
        "job.log must carry the command's real stdout: {log_resp}"
    );

    let stats = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "admin.stats" }),
    );
    assert_eq!(stats["ok"], json!(true));

    daemon.stop_and_assert_clean();
    let _ = std::fs::remove_dir_all(&root);
}

fn fill_value(v: &Value, vars: &BTreeMap<String, String>) -> Value {
    match v {
        Value::String(s) => {
            let mut out = s.clone();
            for (k, val) in vars {
                out = out.replace(&format!("{{{k}}}"), val);
            }
            Value::String(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(|x| fill_value(x, vars)).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, val) in map {
                out.insert(k.clone(), fill_value(val, vars));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// The ops whose reply keys must cover gen3's (the oracle's expected `keys`): the reads the kept client renders.
const KEY_PARITY_OPS: &[&str] = &["status.read", "capacity.read"];

/// The oracle recordings the replay reads: `scenarios/<name>.json` and `expected/<name>.json`, in that order.
fn oracle_recording_paths(contract_dir: &Path, scenarios: &[&str]) -> Vec<PathBuf> {
    scenarios
        .iter()
        .flat_map(|name| {
            [contract_dir.join("scenarios").join(format!("{name}.json")),
             contract_dir.join("expected").join(format!("{name}.json"))]
        })
        .collect()
}

/// Which of those recordings this tree does not carry. `export/manifest.json` excludes `blackbox/`, so an
/// exported tree has none and the replay has nothing to read.
fn absent_oracle_recordings(contract_dir: &Path, scenarios: &[&str]) -> Vec<PathBuf> {
    oracle_recording_paths(contract_dir, scenarios)
        .into_iter()
        .filter(|path| !path.is_file())
        .collect()
}

/// A tree that ships the recordings reports none absent; one that withholds them reports every path it reads.
#[test]
fn absent_oracle_recordings_names_every_recording_a_tree_without_blackbox_lacks() {
    let tmp = scratch_dir("oracle-recordings");
    let empty = tmp.join("no-blackbox/contract");
    std::fs::create_dir_all(&empty).unwrap();
    let scenarios = ["01_identity_and_admin"];
    let want = oracle_recording_paths(&empty, &scenarios);
    assert_eq!(want.len(), 2, "one scenario reads two recordings: {want:?}");
    assert_eq!(
        absent_oracle_recordings(&empty, &scenarios),
        want,
        "a tree without blackbox/03-fab/contract must report every recording absent"
    );

    for path in &want { std::fs::create_dir_all(path.parent().unwrap()).unwrap(); std::fs::write(path, b"{}").unwrap(); }
    assert!(
        absent_oracle_recordings(&empty, &scenarios).is_empty(),
        "a tree that carries the recordings must report none absent"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn gen3_oracle_contract_covers_all_duty3_ledger_ops_on_live_fabd() {
    let root = repo_root();
    let contract_dir = root.join("blackbox/03-fab/contract");
    let scenarios = [
        "01_identity_and_admin",
        "02_jobs_and_sources",
        "03_nodes_and_storage",
        "04_mixins_and_relays",
    ];

    // The recordings are this test's whole input and `blackbox/` is excluded from the source export. Name the
    // absence and stop rather than panic on a fixture the exported tree does not carry.
    let missing = absent_oracle_recordings(&contract_dir, &scenarios);
    if !missing.is_empty() {
        eprintln!(
            "skipping gen3_oracle_contract_covers_all_duty3_ledger_ops_on_live_fabd: {}/{} oracle recordings absent under {}; run it in the development checkout",
            missing.len(),
            oracle_recording_paths(&contract_dir, &scenarios).len(),
            contract_dir.display()
        );
        return;
    }

    // 1. Verify our oracle scenarios cover EVERY socket_op:fabd:* row in ledger/rows.jsonl.
    let ledger_text =
        std::fs::read_to_string(root.join("ledger/rows.jsonl")).expect("read ledger/rows.jsonl");
    let mut ledger_ops = BTreeSet::new();
    for line in ledger_text.lines().filter(|l| !l.trim().is_empty()) {
        let row: Value = serde_json::from_str(line).expect("parse ledger row");
        if row.get("gen5_duty").and_then(Value::as_str) == Some("03-fab")
            && row.get("class").and_then(Value::as_str) == Some("socket_op")
        {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                if let Some(op) = id.strip_prefix("socket_op:fabd:") {
                    ledger_ops.insert(op.to_owned());
                }
            }
        }
    }
    assert!(
        !ledger_ops.is_empty(),
        "expected Duty 3 socket_op rows in ledger/rows.jsonl"
    );

    let mut covered_ops = BTreeSet::new();
    let mut refusal_mismatches = Vec::new();
    let mut key_mismatches = Vec::new();

    for name in scenarios {
        let scen_path = contract_dir.join("scenarios").join(format!("{name}.json"));
        let exp_path = contract_dir.join("expected").join(format!("{name}.json"));
        let scen: Value = serde_json::from_slice(&std::fs::read(&scen_path).expect("read scenario"))
            .expect("parse scenario");
        let exp: Value = serde_json::from_slice(&std::fs::read(&exp_path).expect("read expected"))
            .expect("parse expected");

        assert!(
            exp.get("gen3").and_then(Value::as_str).is_some_and(|s| s.len() == 40),
            "{name}: expected file must record exact Gen3 oracle SHA"
        );

        let steps = scen["steps"].as_array().expect("scenario steps");
        let exp_steps = exp["steps"].as_array().expect("expected steps");
        assert_eq!(
            steps.len(),
            exp_steps.len(),
            "{name}: scenario and expected step counts must match"
        );

        let tmp = scratch_dir(name);
        let state_root = tmp.join("fabd");
        let domain = scen
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("oracle-domain");
        let daemon = RunningFabd::start(&state_root, domain, scen.get("policy"), None);

        let mut vars = BTreeMap::new();
        for (idx, (step, exp_step)) in steps.iter().zip(exp_steps.iter()).enumerate() {
            let op = step["op"].as_str().expect("step op");
            assert_eq!(
                exp_step["op"].as_str(),
                Some(op),
                "{name}[{idx}]: op mismatch"
            );
            covered_ops.insert(op.to_owned());

            let params = fill_value(step.get("params").unwrap_or(&json!({})), &vars);
            let mut req = params.as_object().cloned().unwrap_or_default();
            req.insert("op".to_owned(), json!(op));
            let token = if step.get("auth").and_then(Value::as_str) == Some("none") {
                None
            } else {
                Some(daemon.token.as_str())
            };

            let resp = daemon.rpc(token, &Value::Object(req));
            let ok = resp
                .get("ok")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| panic!("{name}[{idx}] ({op}): missing bool ok in {resp}"));
            let code = resp
                .get("code")
                .and_then(Value::as_str)
                .or_else(|| resp.get("error").and_then(|e| e.get("code")).and_then(Value::as_str))
                .or_else(|| resp.get("error").and_then(Value::as_str));

            // DECISIONS:22 — zero own-duty not_implemented on any Duty 3 op.
            if let Some(c) = code {
                assert!(
                    !c.eq_ignore_ascii_case("NOT_IMPLEMENTED"),
                    "{name}[{idx}] ({op}): forbidden NOT_IMPLEMENTED: {resp}"
                );
            }

            // Capture any IDs needed by downstream steps (string or object's "name" field).
            if let Some(cap) = step.get("capture").and_then(Value::as_object) {
                for (var, field) in cap {
                    if let Some(f) = field.as_str() {
                        if let Some(val) = resp
                            .get(f)
                            .and_then(|v| v.as_str().or_else(|| v.get("name").and_then(Value::as_str)))
                        {
                            vars.insert(var.clone(), val.to_owned());
                        }
                    }
                }
            }

            // Every step that succeeded on Gen3 must also succeed on Gen5, and every step that
            // Gen3 refused must also be refused by Gen5 with the matching error code.
            let gen3_ok = exp_step["ok"].as_bool().unwrap_or(false);
            // Every reply key gen3 answered with must be in gen5's (a kept client reads them: 12-10 gen3 fabc's
            // `fab status` died on a status.read with no `executors`). Asserted for KEY_PARITY_OPS; the rest print.
            if gen3_ok && ok {
                let missing: Vec<&str> = exp_step["keys"].as_array().into_iter().flatten().filter_map(Value::as_str)
                    .filter(|k| resp.get(*k).is_none()).collect();
                if !missing.is_empty() {
                    let line = format!("{name}[{idx}] ({op}): gen5 reply lacks gen3's keys {missing:?}");
                    if KEY_PARITY_OPS.contains(&op) { key_mismatches.push(line) } else { println!("key gap (not asserted): {line}") }
                }
            }
            if gen3_ok {
                assert!(
                    ok,
                    "{name}[{idx}] ({op}): Gen3 returned ok=true (keys={:?}), but Gen5 refused: {resp}",
                    exp_step["keys"]
                );
            } else {
                let exp_code = exp_step.get("code").and_then(Value::as_str);
                if ok {
                    refusal_mismatches.push(format!(
                        "{name}[{idx}] ({op}): Gen3 refused (code={exp_code:?}), but Gen5 returned ok=true: {resp}"
                    ));
                } else {
                    let allowed_codes: &[&str] = match exp_code {
                        Some("DENIED") => &["DENIED", "FORBIDDEN", "NOT_FOUND", "BAD_REQUEST"],
                        Some("INVALID") => &["INVALID", "BAD_REQUEST", "NOT_FOUND", "FORBIDDEN"],
                        Some("NO_GATEWAY") => &["NO_GATEWAY", "NOT_FOUND"],
                        Some("NO_NODE_KEY") => &["NO_NODE_KEY", "BAD_REQUEST", "NOT_FOUND"],
                        Some(other) => &[other],
                        None => &[],
                    };
                    if let Some(c) = code {
                        if !allowed_codes.is_empty() && !allowed_codes.contains(&c) {
                            refusal_mismatches.push(format!(
                                "{name}[{idx}] ({op}): Gen3 refused with code={exp_code:?}, but Gen5 returned code={c:?}: {resp}"
                            ));
                        }
                    } else {
                        refusal_mismatches.push(format!(
                            "{name}[{idx}] ({op}): Gen3 refused with code={exp_code:?}, but Gen5 returned ok=false with no error code: {resp}"
                        ));
                    }
                }
            }
        }

        daemon.stop_and_assert_clean();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    assert!(
        refusal_mismatches.is_empty(),
        "Gen5 fab_contract refusal mismatches ({}):\n{}",
        refusal_mismatches.len(),
        refusal_mismatches.join("\n")
    );

    assert!(key_mismatches.is_empty(), "Gen5 replies lack Gen3's keys:\n{}", key_mismatches.join("\n"));

    let missing: Vec<_> = ledger_ops.difference(&covered_ops).cloned().collect();
    assert!(
        missing.is_empty(),
        "Duty 3 ledger socket_op rows not covered by oracle scenarios: {missing:?}"
    );
}

fn set_mtime_age(path: &Path, age_secs: u64) {
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("unix epoch")
        .as_secs();
    let stamp = format!("@{}", now_s.saturating_sub(age_secs));
    let out = Command::new("touch")
        .args(["-d", &stamp])
        .arg(path)
        .output()
        .expect("run touch");
    assert!(
        out.status.success(),
        "touch -d {stamp} {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn touch_aged_file(path: &Path, body: &str, age_secs: u64) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir parent");
    }
    std::fs::write(path, body).expect("write fixture file");
    set_mtime_age(path, age_secs);
}

/// Fields on `nodes["local"]` that `fabd`'s background `NodeProbeRunner` (`LocalHostProber` +
/// `apply_probe_outcome` + `commit_outcome`) legitimately updates asynchronously during `serve`.
const LOCAL_PROBE_TELEMETRY_FIELDS: &[&str] = &[
    "measured_at_ms",
    "measured_load_1m",
    "measured_idle_pct",
    "cpu_pressure_some_pct",
    "io_pressure_full_pct",
    "memory_pressure_full_pct",
    "stall_source",
    "fab_slice_cpu_weight",
    "sibling_max_cpu_weight",
    "last_seen_ms",
    "up",
    "probe_state",
    "no_answer",
    "probe_pending",
    "sampled_at",
    "boot_id",
    "compute_usage",
    "browsers",
    "reason",
    "load",
    "threads",
];

/// What the running daemon holds, for a no-mutation check: gen3's rows in its database, and each node as node.list reads
/// it (a registration's and a probe's detail live in the daemon's memory, not in gen3's rows).
fn persisted(daemon: &RunningFabd, state_root: &Path) -> Vec<u8> {
    use rusqlite::types::ValueRef;
    let listed = daemon.rpc(Some(&daemon.token), &json!({ "op": "node.list" }));
    let nodes: Map<String, Value> = listed["nodes"].as_array().expect("node.list nodes").iter()
        .map(|n| (n["host"].as_str().expect("node host").to_owned(), n.clone())).collect();
    let conn = rusqlite::Connection::open_with_flags(
        state_root.join(fleetd_fab::sqlite_store::GEN3_DB_FILE_NAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ).expect("open the gen3 database");
    let tables: Vec<String> = conn.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name").unwrap()
        .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    let mut db = Map::new();
    for table in tables {
        let mut st = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let width = st.column_count();
        let mut rows: Vec<String> = st.query_map([], |r| {
            Ok((0..width).map(|i| match r.get_ref(i).unwrap() {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(f) => json!(f),
                ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                ValueRef::Blob(b) => json!(fleetd_infra::crypto::hex_encode(b)),
            }).collect::<Vec<Value>>())
        }).unwrap().map(|row| Value::Array(row.unwrap()).to_string()).collect();
        rows.sort();
        db.insert(table, json!(rows));
    }
    serde_json::to_vec(&json!({ "nodes": nodes, "db": db })).unwrap()
}

fn normalize_state_ignoring_local_probe(raw: &[u8]) -> Value {
    let mut doc: Value = serde_json::from_slice(raw).expect("parse the persisted state");
    if let Some(local) = doc
        .get_mut("nodes")
        .and_then(Value::as_object_mut)
        .and_then(|nodes| nodes.get_mut("local"))
        .and_then(Value::as_object_mut)
    {
        for field in LOCAL_PROBE_TELEMETRY_FIELDS {
            local.remove(*field);
        }
        if let Some(caps) = local.get_mut("capabilities").and_then(Value::as_object_mut) {
            for key in fleetd_fab::probe::PROBE_CAPABILITIES {
                caps.remove(key);
            }
            if caps.is_empty() {
                local.remove("capabilities");
            }
        }
    }
    doc
}

#[test]
fn local_probe_normalizer_strips_every_capability_the_probe_writes() {
    let mut caps = Map::new();
    for key in fleetd_fab::probe::PROBE_CAPABILITIES {
        caps.insert(key.to_owned(), json!(["x"]));
    }
    caps.insert("operator_label".to_owned(), json!("kept"));
    let raw = serde_json::to_vec(&json!({"nodes": {"local": {"capabilities": caps}}})).unwrap();
    let norm = normalize_state_ignoring_local_probe(&raw);
    assert_eq!(norm["nodes"]["local"]["capabilities"], json!({"operator_label": "kept"}));
    assert!(fleetd_fab::probe::PROBE_CAPABILITIES.contains(&"rust_toolchain_target"));
    assert!(fleetd_fab::probe::PROBE_CAPABILITIES.contains(&"browser"));
}

fn assert_state_unchanged_except_local_probe(before: &[u8], after: &[u8], msg: &str) {
    assert_eq!(
        normalize_state_ignoring_local_probe(before),
        normalize_state_ignoring_local_probe(after),
        "{msg}"
    );
}

#[test]
fn remote_reachability_does_not_feed_placement_health_load() {
    use fleetd_fab::probe::{apply_probe_outcome, ProbeOutcome, RemoteAnswer};
    use fleetd_fab::store::{NodeRecord, NodeStatus};

    let mut node: NodeRecord = serde_json::from_value(json!({
        "host": "fixture-worker", "total_cores": 4, "status": "online",
        "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
    })).unwrap();
    let answer = ProbeOutcome::Answered(RemoteAnswer { boot_id: "fixture-boot".into(), load_1m: Some(0.5), mem_avail_bytes: None, at_ms: 2000, ..RemoteAnswer::default() });
    apply_probe_outcome(&mut node, &answer);
    assert_eq!(node.extra.get("probe_state"), Some(&json!("UP")));
    assert_eq!(node.extra.get("remote_probe_load_1m"), Some(&json!(0.5)));
    assert!(!node.extra.contains_key("load"), "placement health reads this key");
    assert_eq!(node.measured_load_1m, None);
    assert_eq!(node.measured_at_ms, None);

    for failure in [ProbeOutcome::TimedOut { elapsed_ms: 100, timeout_ms: 100 }, ProbeOutcome::Unreachable { reason: "fixture".into() }] {
        apply_probe_outcome(&mut node, &answer);
        apply_probe_outcome(&mut node, &failure);
        assert_eq!(node.extra.get("up"), Some(&json!(false)));
        assert!(!node.extra.contains_key("remote_probe_load_1m"));
        assert_eq!(node.status, NodeStatus::Online, "reachability is not administrative status");
    }
}

#[test]
fn dry_state_no_mutation_check_ignores_only_local_probe_telemetry_and_catches_real_mutations() {
    use fleetd_fab::probe::{
        apply_probe_outcome, CgroupWeightReading, CgroupWeightStatus, NodeProbeReading,
        ProbeOutcome,
    };
    use fleetd_fab::store::NodeRecord;

    let mut local_node: NodeRecord = serde_json::from_value(json!({
        "host": "local", "total_cores": 17, "status": "online",
        "pinned_project": null, "maintenance_reason": null, "down_reason": null,
        "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0,
        "gc_runs": 0
    }))
    .unwrap();
    let worker_node: NodeRecord = serde_json::from_value(json!({
        "host": "gc-worker-a", "total_cores": 4, "status": "online",
        "pinned_project": null, "maintenance_reason": null, "down_reason": null,
        "labels": {}, "last_seen_ms": 1001, "disk_total_bytes": 0, "disk_used_bytes": 0,
        "gc_runs": 0
    }))
    .unwrap();
    let base = json!({
        "schema_version": 15,
        "audit_seq": 5,
        "jobs": {},
        "receipts": {},
        "nodes": {
            "local": serde_json::to_value(&local_node).unwrap(),
            "gc-worker-a": serde_json::to_value(&worker_node).unwrap()
        }
    });
    let base_bytes = serde_json::to_vec(&base).unwrap();

    // Background Measured + rust_target probe commit on `local` is accepted as non-mutating.
    apply_probe_outcome(
        &mut local_node,
        &ProbeOutcome::Measured(NodeProbeReading {
            host: "local".into(),
            measured_at_ms: 2000,
            measured_load_1m: Some(68.79),
            measured_load_5m: Some(50.0),
            measured_idle_pct: Some(18.8),
            cpu_pressure_some_pct: Some(11.9),
            threads: Some(128),
            cgroup_weight: CgroupWeightReading {
                status: CgroupWeightStatus::Ok,
                fab_slice: Some("fab.slice".into()),
                fab_weight: Some(100),
                max_sibling_slice: None,
                max_sibling_weight: Some(100),
                siblings: BTreeMap::new(),
                weight_drift: false,
            },
            io_pressure_full_pct: Some(0.0),
            memory_pressure_full_pct: Some(0.0),
            stall_source: Some("fab".into()),
        }),
    );
    local_node
        .extra
        .insert("capabilities".into(), json!({ "rust_target": ["x86_64-unknown-linux-gnu"] }));
    let mut after_measured = base.clone();
    after_measured["nodes"]["local"] = serde_json::to_value(&local_node).unwrap();
    assert_state_unchanged_except_local_probe(
        &base_bytes,
        &serde_json::to_vec(&after_measured).unwrap(),
        "local Measured probe telemetry must not trip no-mutation check",
    );

    // Background TimedOut probe commit on `local` is also accepted as non-mutating.
    apply_probe_outcome(&mut local_node, &ProbeOutcome::TimedOut { elapsed_ms: 5000, timeout_ms: 5000 });
    let mut after_timeout = base.clone();
    after_timeout["nodes"]["local"] = serde_json::to_value(&local_node).unwrap();
    assert_state_unchanged_except_local_probe(
        &base_bytes,
        &serde_json::to_vec(&after_timeout).unwrap(),
        "local TimedOut probe telemetry must not trip no-mutation check",
    );

    // Real mutations MUST still fail equality.
    let norm_base = normalize_state_ignoring_local_probe(&base_bytes);
    let assert_catches = |label: &str, mutate: fn(&mut Value)| {
        let mut mutated = base.clone();
        mutate(&mut mutated);
        let norm_mut = normalize_state_ignoring_local_probe(&serde_json::to_vec(&mutated).unwrap());
        assert_ne!(norm_base, norm_mut, "real mutation ({label}) must fail no-mutation check");
    };
    assert_catches("worker gc_runs increment", |d| d["nodes"]["gc-worker-a"]["gc_runs"] = json!(1));
    assert_catches("local gc_runs increment", |d| d["nodes"]["local"]["gc_runs"] = json!(1));
    assert_catches("idempotency receipt added", |d| d["receipts"]["k1"] = json!({"ok": true}));
    assert_catches("audit_seq increment", |d| d["audit_seq"] = json!(6));
    assert_catches("worker last_seen_ms change", |d| d["nodes"]["gc-worker-a"]["last_seen_ms"] = json!(9999));
    assert_catches("non-probe local capability", |d| d["nodes"]["local"]["capabilities"] = json!({"gpu": true}));
    assert_catches("local label mutation", |d| d["nodes"]["local"]["labels"] = json!({"role": "changed"}));
}

#[test]
fn node_gc_dry_reports_the_worker_inventory_unknown_without_mutation_or_key_conflict() {
    let root = scratch_dir("node-gc-dry-absent");
    let state_root = root.join("fabd");
    let daemon = RunningFabd::start(&state_root, "gc-dry-absent-domain", None, None);
    let host = "gc-dry-fixture";

    let node = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.register", "host": host, "total_cores": 1 }),
    );
    assert_eq!(node["ok"], true, "node.register: {node}");
    assert_eq!(node["node"]["gc_runs"], 0);

    let before_state = persisted(&daemon, &state_root);

    // Unauthenticated dry preview is refused UNAUTHORIZED.
    let unauth = daemon.rpc(
        None,
        &json!({ "op": "node.gc", "host": host, "dry": true }),
    );
    assert_eq!(unauth["ok"], false, "unauthenticated node.gc: {unauth}");

    // The hub holds no worker-owned inventory: the dry preview says UNKNOWN, with zero mutation.
    let preview = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": host, "dry": true }),
    );
    let readback = daemon.rpc(Some(&daemon.token), &json!({ "op": "node.list" }));
    let after_state = persisted(&daemon, &state_root);

    // Invalid days is refused BAD_REQUEST.
    let bad_days = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": host, "dry": true, "days": true }),
    );
    assert_eq!(bad_days["ok"], false, "bad days: {bad_days}");
    assert_eq!(bad_days["error"], "BAD_REQUEST", "bad days code: {bad_days}");

    // Ordinary keyed and explicit dry=false preserve ordinary GC path.
    let ordinary = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": host, "idempotency_key": "gc-ordinary-fixture-key" }),
    );
    let false_dry = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": host, "dry": false }),
    );
    let after_writes_state = persisted(&daemon, &state_root);

    // Keyed dry preview reusing the ordinary GC key must NOT collide (PAYLOAD_CONFLICT) or mutate state.
    let keyed_dry = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": host, "dry": true, "idempotency_key": "gc-ordinary-fixture-key" }),
    );
    let after_keyed_state = persisted(&daemon, &state_root);

    daemon.stop_and_assert_clean();
    let _ = std::fs::remove_dir_all(&root);

    let row = readback["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|r| r["host"] == host))
        .expect("registered node present");
    assert_eq!(preview["ok"], true, "dry preview: {preview}");
    assert_eq!(preview["gc_runs"], 0, "dry preview: {preview}");
    assert_eq!(preview["old_logs"], json!(null), "no worker inventory is not zero: {preview}");
    let report = preview["report"].as_str().expect("report text");
    assert!(report.lines().any(|l| l.starts_with("inventory: UNKNOWN")), "{report}");
    assert_eq!(row["gc_runs"], 0, "gc_runs must remain 0");
    assert_state_unchanged_except_local_probe(
        &before_state,
        &after_state,
        "dry GC must not mutate the persisted state",
    );
    assert_ne!(
        normalize_state_ignoring_local_probe(&before_state),
        normalize_state_ignoring_local_probe(&after_writes_state),
        "ordinary GC must be detected as a real mutation of the persisted state",
    );

    assert_eq!(ordinary["ok"], true, "ordinary GC: {ordinary}");
    assert_eq!(ordinary["gc_runs"], 1, "ordinary GC counter: {ordinary}");
    assert_eq!(ordinary["dry"], false, "ordinary GC dry flag: {ordinary}");
    assert_eq!(ordinary["gc_preview"]["claim_preview_only"], false);
    assert_eq!(ordinary["gc_preview"]["claimed_mb"], 0);

    assert_eq!(false_dry["ok"], true, "dry=false GC: {false_dry}");
    assert_eq!(false_dry["gc_runs"], 2, "dry=false GC counter: {false_dry}");
    assert_eq!(false_dry["dry"], false);

    assert_eq!(keyed_dry["ok"], true, "keyed dry GC must not collide with ordinary GC receipt (PAYLOAD_CONFLICT): {keyed_dry}");
    assert_eq!(keyed_dry["gc_runs"], 2, "keyed dry must not increment gc_runs: {keyed_dry}");
    assert_state_unchanged_except_local_probe(
        &after_writes_state,
        &after_keyed_state,
        "keyed dry GC mutated the persisted state",
    );
}

#[test]
/// A worker's registered node_root names a path on that worker; the same path in the hub's filesystem is the hub's. The
/// fixture plants each "worker" root on the hub: node.gc dry must attribute none of it to the worker (UNKNOWN), while the
/// node-local pass (fabd gc-classes --dry --root, node_gc_classes::worker_inventory) over the same root keeps gen3's
/// GC_SH counts and protections.
fn node_gc_dry_never_attributes_a_hub_local_node_root_to_a_worker_and_the_node_pass_keeps_gen3_counts() {
    let root = scratch_dir("node-gc-dry-inventory");
    let state_root = root.join("fabd");
    let daemon = RunningFabd::start(&state_root, "gc-dry-inv-domain", None, None);

    let old_age = 10 * 86_400;
    let young_age = 86_400 + 3600; // > 1 day (0d cutoff) and < 7d cutoff

    // Worker A: matches Gen3 oracle (2 old logs, 1 stale out/) while holding live, socket-retained, gate, and fresh entries.
    let worker_a = root.join("worker-a");
    let a_logs = worker_a.join("home/fab/logs");
    let a_out = worker_a.join("home/fab/out");
    let a_hot = worker_a.join("hot");
    std::fs::create_dir_all(&a_logs).expect("mkdir a_logs");
    std::fs::create_dir_all(&a_out).expect("mkdir a_out");
    std::fs::create_dir_all(a_hot.join("jobs/retained")).expect("mkdir a_hot");

    // 1. Old finished job "done": 2 old logs + 1 stale out/ entry -> candidates!
    touch_aged_file(&a_logs.join("done.log"), "done log", old_age);
    touch_aged_file(&a_logs.join("done.exit"), "0\n", old_age);
    let a_out_done = a_out.join("done");
    std::fs::create_dir_all(&a_out_done).expect("mkdir out/done");
    set_mtime_age(&a_out_done, old_age);

    // 2. Old live job "live" (.spec without .exit or .orphaned) -> HELD!
    touch_aged_file(&a_logs.join("live.log"), "live log", old_age);
    touch_aged_file(&a_logs.join("live.spec"), "{}", old_age);
    let a_out_live = a_out.join("live");
    std::fs::create_dir_all(&a_out_live).expect("mkdir out/live");
    set_mtime_age(&a_out_live, old_age);

    // 3. Old socket-retained job "retained" (even with .exit, hot/jobs/retained/socket-retained holds it) -> HELD!
    touch_aged_file(&a_logs.join("retained.log"), "retained log", old_age);
    touch_aged_file(&a_logs.join("retained.exit"), "0\n", old_age);
    touch_aged_file(&a_hot.join("jobs/retained/socket-retained"), "", old_age);
    let a_out_retained = a_out.join("retained");
    std::fs::create_dir_all(&a_out_retained).expect("mkdir out/retained");
    set_mtime_age(&a_out_retained, old_age);

    // 4. Old gate-protected log (gate-*) and gate-authority out dir (.fab-gate-authority) -> HELD!
    touch_aged_file(&a_logs.join("gate-keep.log"), "gate log", old_age);
    let a_out_gate = a_out.join("gate-auth");
    std::fs::create_dir_all(&a_out_gate).expect("mkdir out/gate-auth");
    touch_aged_file(&a_out_gate.join(".fab-gate-authority"), "keep", old_age);
    set_mtime_age(&a_out_gate, old_age);

    // 5. Young entries (1d + 1h old): held at default 7d, candidates at days=0!
    touch_aged_file(&a_logs.join("fresh.log"), "fresh log", young_age);
    let a_out_fresh = a_out.join("fresh");
    std::fs::create_dir_all(&a_out_fresh).expect("mkdir out/fresh");
    set_mtime_age(&a_out_fresh, young_age);

    // Worker B: distinct synthetic root with an orphaned job (3 old logs, 2 stale out/ entries).
    let worker_b = root.join("worker-b");
    let b_logs = worker_b.join("home/fab/logs");
    let b_out = worker_b.join("home/fab/out");
    std::fs::create_dir_all(&b_logs).expect("mkdir b_logs");
    std::fs::create_dir_all(&b_out).expect("mkdir b_out");
    touch_aged_file(&b_logs.join("orph.log"), "orph log", old_age);
    touch_aged_file(&b_logs.join("orph.spec"), "{}", old_age);
    touch_aged_file(&b_logs.join("orph.orphaned"), "orphaned", old_age);
    let b_out_orph = b_out.join("orph");
    let b_out_extra = b_out.join("stale-extra");
    std::fs::create_dir_all(&b_out_orph).expect("mkdir b out/orph");
    std::fs::create_dir_all(&b_out_extra).expect("mkdir b out/stale-extra");
    set_mtime_age(&b_out_orph, old_age);
    set_mtime_age(&b_out_extra, old_age);

    let reg_a = daemon.rpc(
        Some(&daemon.token),
        &json!({
            "op": "node.register",
            "host": "gc-worker-a",
            "total_cores": 4,
            "node_root": worker_a.to_string_lossy(),
        }),
    );
    let reg_b = daemon.rpc(
        Some(&daemon.token),
        &json!({
            "op": "node.register",
            "host": "gc-worker-b",
            "total_cores": 4,
            "node_root": worker_b.to_string_lossy(),
        }),
    );
    let reg_missing = daemon.rpc(
        Some(&daemon.token),
        &json!({
            "op": "node.register",
            "host": "gc-worker-missing-root",
            "total_cores": 2,
            "node_root": root.join("does-not-exist").to_string_lossy(),
        }),
    );
    assert_eq!(reg_a["ok"], true, "register worker a: {reg_a}");
    assert_eq!(reg_b["ok"], true, "register worker b: {reg_b}");
    assert_eq!(reg_missing["ok"], true, "register missing root: {reg_missing}");

    let before_state = persisted(&daemon, &state_root);

    let prev_missing = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": "gc-worker-missing-root", "dry": true }),
    );
    assert_eq!(prev_missing["ok"], true, "the hub reads no node_root, present or not: {prev_missing}");
    assert_eq!(prev_missing["old_logs"], json!(null), "{prev_missing}");

    let prev_a = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": "gc-worker-a", "dry": true }),
    );
    let prev_b = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": "gc-worker-b", "dry": true }),
    );
    let prev_a_0d = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": "gc-worker-a", "dry": true, "days": 0 }),
    );

    let after_previews_state = persisted(&daemon, &state_root);

    // Ordinary keyed GC increments gc_runs without deleting worker files, and keyed dry preview never collides.
    let ord_a = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": "gc-worker-a", "idempotency_key": "gc-worker-a-key-01" }),
    );
    let state_after_ord = persisted(&daemon, &state_root);
    let keyed_dry_a = daemon.rpc(
        Some(&daemon.token),
        &json!({ "op": "node.gc", "host": "gc-worker-a", "dry": true, "idempotency_key": "gc-worker-a-key-01" }),
    );
    let state_after_keyed_dry = persisted(&daemon, &state_root);

    // Assert every fixture file still exists on disk (strictly read-only preview + no live GC arming).
    for must_exist in [
        a_logs.join("done.log"),
        a_logs.join("done.exit"),
        a_out_done.clone(),
        a_logs.join("live.log"),
        a_logs.join("retained.log"),
        a_logs.join("gate-keep.log"),
        a_out_gate.clone(),
        a_logs.join("fresh.log"),
        a_out_fresh.clone(),
        b_logs.join("orph.log"),
        b_out_orph.clone(),
        b_out_extra.clone(),
    ] {
        assert!(must_exist.exists(), "must remain untouched on disk: {}", must_exist.display());
    }

    // The node-local pass over the same roots: gen3 GC_SH's counts (the oracle), read where the files are.
    let node_pass = |r: &Path, days: u64| fleetd_fab::node_gc_classes::worker_inventory(r, None, days, None);
    let node_a = node_pass(&worker_a, 7).expect("node pass a");
    let node_b = node_pass(&worker_b, 7).expect("node pass b");
    let node_a_0d = node_pass(&worker_a, 0).expect("node pass a 0d");
    let node_missing = node_pass(&root.join("does-not-exist"), 7);

    daemon.stop_and_assert_clean();
    let _ = std::fs::remove_dir_all(&root);

    // The hub attributes nothing it read in its own filesystem to a worker: no counts, no would-delete line.
    for (who, prev) in [("a", &prev_a), ("b", &prev_b), ("a 0d", &prev_a_0d)] {
        assert_eq!(prev["ok"], true, "worker {who} preview: {prev}");
        assert_eq!(prev["dry"], true);
        assert_eq!(prev["gc_runs"], 0);
        assert_eq!(prev["exit_code"], 0);
        for key in ["old_logs", "stale_out", "held_live_logs", "orphan_hot"] {
            assert_eq!(prev[key], json!(null), "worker {who} {key} must not come from the hub's filesystem: {prev}");
        }
        let rep = prev["report"].as_str().expect("report text");
        assert!(rep.lines().any(|l| l.starts_with("inventory: UNKNOWN")), "worker {who}: {rep}");
        assert!(!rep.lines().any(|l| l.starts_with("DRY would-delete")), "worker {who}: {rep}");
        assert!(!rep.lines().any(|l| l.starts_with("deleted ")), "dry report must never claim deletion: {rep}");
    }
    assert!(prev_a["report"].as_str().unwrap().contains("== fab gc (keep last 7d) on gc-worker-a =="));

    // The node pass: worker A 7d (2 old logs, 1 stale out/; live, retained, gate and fresh held), B isolated from A,
    // A at 0d taking the fresh entries.
    assert_eq!((node_a.old_logs, node_a.stale_out), (2, 1), "worker a node pass: {node_a:?}");
    assert_eq!((node_a.held_live_logs, node_a.held_gate_logs, node_a.held_live_out, node_a.held_gate_out), (4, 1, 2, 1), "{node_a:?}");
    assert!(fleetd_fab::node_gc_classes::inventory_lines(&node_a).iter().any(|l| l == "DRY would-delete 2 old logs, 1 stale out/ entries"), "{node_a:?}");
    assert_eq!((node_b.old_logs, node_b.stale_out), (3, 2), "worker b node pass: {node_b:?}");
    assert_eq!((node_a_0d.old_logs, node_a_0d.stale_out), (3, 2), "worker a 0d node pass: {node_a_0d:?}");
    assert!(node_missing.is_err(), "a missing node root fails closed on the node: {node_missing:?}");

    // Verify zero persisted mutation across all previews (ignoring async local host probe telemetry).
    assert_state_unchanged_except_local_probe(
        &before_state,
        &after_previews_state,
        "dry previews mutated the persisted state",
    );

    // Verify ordinary GC + keyed dry isolation.
    assert_eq!(ord_a["ok"], true, "ordinary a: {ord_a}");
    assert_eq!(ord_a["gc_runs"], 1);
    assert_eq!(ord_a["dry"], false);
    assert_ne!(
        normalize_state_ignoring_local_probe(&before_state),
        normalize_state_ignoring_local_probe(&state_after_ord),
        "ordinary GC must be detected as a real mutation of the persisted state",
    );
    assert_eq!(keyed_dry_a["ok"], true, "keyed dry a: {keyed_dry_a}");
    assert_eq!(keyed_dry_a["gc_runs"], 1, "keyed dry must not increment gc_runs: {keyed_dry_a}");
    assert_eq!(keyed_dry_a["old_logs"], json!(null));
    assert_state_unchanged_except_local_probe(
        &state_after_ord,
        &state_after_keyed_dry,
        "keyed dry mutated the persisted state",
    );
}
