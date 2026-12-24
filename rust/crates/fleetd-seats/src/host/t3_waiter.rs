//! T3 Code ends a thread's `pi` provider process ~120 s after a turn finishes (`SessionEnd`), so an
//! in-agent background `fleet chat wait` dies with `pi` and subsequent DMs wake nothing. This waiter
//! runs on the host outside T3: it loops `fleet chat wait --seat <seat>` and delivers each incoming
//! row to the thread via `t3 thread send [--base-dir <B>] [--wait] --json <THREAD_ID> <MSG>`.

use super::{failed, run_capped, stderr_or, which, HostError, Settings};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const WAIT_POLL_MS: u64 = 20;
const ERROR_BACKOFF_STEPS: usize = 8;
const MAX_WAIT_OUT_BYTES: u64 = 1 << 20;

/// Settings-driven configuration for one seat's T3 host-side waiter.
#[derive(Debug, Clone, PartialEq)]
pub struct T3WaiterConfig {
    pub seat: String,
    pub thread_id: String,
    pub t3_exe: String,
    pub base_dir: Option<String>,
    pub send_timeout_s: f64,
    pub fleet_exe: String,
    pub wait_turn: bool,
    pub env: BTreeMap<String, String>,
}

impl T3WaiterConfig {
    /// Build a waiter config from settings (`seats.t3_exe`, `seats.t3_base_dir`,
    /// `seats.t3_send_timeout_s`, `seats.t3_fleet_exe`).
    pub fn from_settings(
        settings: &dyn Settings,
        seat: &str,
        thread_id: &str,
    ) -> Result<Self, HostError> {
        let seat = seat.trim();
        let thread_id = thread_id.trim();
        if seat.is_empty() {
            return Err(HostError::refused("t3 waiter: empty seat name"));
        }
        if thread_id.is_empty() {
            return Err(HostError::refused("t3 waiter: empty thread id"));
        }
        let t3_exe = text_or(settings, "seats.t3_exe", "t3", false)?;
        let base_raw = text_or(settings, "seats.t3_base_dir", "", true)?;
        let base_dir = (!base_raw.trim().is_empty()).then_some(base_raw);
        let fleet_exe = text_or(settings, "seats.t3_fleet_exe", "fleet", false)?;
        let send_timeout_s = match settings.get("seats.t3_send_timeout_s") {
            Ok(v) => v
                .as_f64()
                .filter(|n| n.is_finite() && *n > 0.0)
                .ok_or_else(|| {
                    HostError::unreadable(format!(
                        "setting seats.t3_send_timeout_s must be a positive finite number (got {v})"
                    ))
                })?,
            Err(_) => 300.0,
        };
        Ok(Self {
            seat: seat.to_owned(),
            thread_id: thread_id.to_owned(),
            t3_exe,
            base_dir,
            send_timeout_s,
            fleet_exe,
            wait_turn: true,
            env: BTreeMap::new(),
        })
    }
}

fn text_or(
    settings: &dyn Settings,
    key: &str,
    default: &str,
    empty_ok: bool,
) -> Result<String, HostError> {
    match settings.get(key) {
        Ok(Value::String(s)) if empty_ok || !s.trim().is_empty() => Ok(s),
        Ok(other) => Err(HostError::unreadable(format!(
            "setting {key} is not a valid string (got {other})"
        ))),
        Err(_) => Ok(default.to_owned()),
    }
}

/// Deliver one message to a T3 thread via `t3 thread send [--base-dir <B>] [--wait] --json <TID> <MSG>`.
pub fn deliver_to_thread(cfg: &T3WaiterConfig, message: &str) -> Result<Value, HostError> {
    if cfg.thread_id.trim().is_empty() || message.trim().is_empty() {
        return Err(HostError::refused(
            "t3 thread send: thread_id and message must be non-empty",
        ));
    }
    let mut cmd = Command::new(&cfg.t3_exe);
    cmd.args(["thread", "send"]);
    if let Some(dir) = &cfg.base_dir {
        cmd.args(["--base-dir", dir]);
    }
    if cfg.wait_turn {
        cmd.arg("--wait");
    }
    cmd.args(["--json", &cfg.thread_id, message]);
    cmd.envs(&cfg.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_capped(&mut cmd, cfg.send_timeout_s)
        .map_err(|why| HostError::unreadable(format!("t3 thread send: {why}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let rc = output.status.code().unwrap_or(-1);
    if rc != 0 {
        return Err(HostError::unreadable(format!(
            "t3 thread send: {}",
            failed(rc, &stderr_or(&stdout, &stderr))
        )));
    }
    let parsed: Value = serde_json::from_str(stdout.trim())
        .map_err(|_| HostError::unreadable("t3 thread send: unparseable JSON reply"))?;
    if let Some(err) = parsed.get("error").filter(|v| !v.is_null()) {
        return Err(HostError::refused(format!("t3 thread send: {err}")));
    }
    Ok(parsed)
}

/// Handle to a running host-side T3 waiter thread. Stops and reaps cleanly on `Drop`.
pub struct HostWaiterHandle {
    thread_id: String,
    stop: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl HostWaiterHandle {
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.worker.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for HostWaiterHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn format_wake(seat: &str, raw_row: &str) -> String {
    format!(
        "[fleet wake for {seat}] incoming chat row:\n{raw_row}\nRead and act on this row (`fleet chat read --dm --seat {seat}` if needed)."
    )
}

fn wait_once(cfg: &T3WaiterConfig, stop: &AtomicBool) -> Result<Option<String>, String> {
    let mut cmd = Command::new(&cfg.fleet_exe);
    cmd.args(["chat", "wait", "--seat", &cfg.seat])
        .envs(&cfg.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    fleetd_infra::nofile::restore_in_child(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("fleet chat wait spawn failed: {err}"))?;
    let status = loop {
        if stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => thread::sleep(Duration::from_millis(WAIT_POLL_MS)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("fleet chat wait poll failed: {err}"));
            }
        }
    };
    let mut out_buf = Vec::new();
    if let Some(out) = child.stdout.take() {
        let _ = out.take(MAX_WAIT_OUT_BYTES).read_to_end(&mut out_buf);
    }
    let mut err_buf = Vec::new();
    if let Some(err) = child.stderr.take() {
        let _ = err.take(MAX_WAIT_OUT_BYTES).read_to_end(&mut err_buf);
    }
    let stdout = String::from_utf8_lossy(&out_buf);
    let stderr = String::from_utf8_lossy(&err_buf);
    if status.code() != Some(0) {
        return Err(failed(
            status.code().unwrap_or(-1),
            &stderr_or(&stdout, &stderr),
        ));
    }
    let trimmed = stdout.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

fn sleep_interruptible(stop: &AtomicBool, steps: usize) {
    for _ in 0..steps {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        thread::sleep(Duration::from_millis(WAIT_POLL_MS));
    }
}

/// Start a host-side T3 waiter outside T3's agent process tree.
pub fn start_waiter(cfg: T3WaiterConfig) -> Result<HostWaiterHandle, HostError> {
    if which(&cfg.t3_exe).is_none() {
        return Err(HostError::unreadable(format!(
            "t3 waiter: {:?} is not on PATH; set seats.t3_exe",
            cfg.t3_exe
        )));
    }
    if which(&cfg.fleet_exe).is_none() {
        return Err(HostError::unreadable(format!(
            "t3 waiter: {:?} is not on PATH; set seats.t3_fleet_exe",
            cfg.fleet_exe
        )));
    }
    let thread_id = cfg.thread_id.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicBool::new(true));
    let (s, r) = (Arc::clone(&stop), Arc::clone(&running));
    let duty_name = format!("t3-waiter-{}", cfg.seat);
    let handle = thread::Builder::new()
        .name(duty_name.clone())
        .spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match fleetd_infra::dutyio::fold(&duty_name, || wait_once(&cfg, &s)) {
                    Ok(Some(raw_row)) => {
                        let msg = format_wake(&cfg.seat, &raw_row);
                        if deliver_to_thread(&cfg, &msg).is_err() {
                            sleep_interruptible(&s, ERROR_BACKOFF_STEPS);
                        }
                    }
                    Ok(None) => sleep_interruptible(&s, 2),
                    Err(_) => sleep_interruptible(&s, ERROR_BACKOFF_STEPS),
                }
            }
            r.store(false, Ordering::SeqCst);
        })
        .map_err(|err| HostError::unreadable(format!("t3 waiter thread failed: {err}")))?;
    Ok(HostWaiterHandle {
        thread_id,
        stop,
        running,
        worker: Mutex::new(Some(handle)),
    })
}
