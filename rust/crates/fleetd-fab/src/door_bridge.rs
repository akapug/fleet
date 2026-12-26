
use crate::{base64_encode, FabConfig, FabError};
use fleetd_infra::crypto::hex_decode_lower;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const BRIDGE_CHUNK: usize = 64 << 10;
pub const BRIDGE_UNAVAILABLE_EXIT: i32 = 75;
pub const DOOR_BRIDGE_FLAG: &str = "--door-bridge";
const BRIDGE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a caller gives a bridge to answer the probe: a door that hangs holds its caller no longer. The probe ends when
/// the bridge exits, so a test hands in its own patience and a busy node refuses it no good bridge.
pub const BRIDGE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_PROBE_CAP: usize = 16 << 10;

fn is_safe_word(w: &str) -> bool {
    !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
}

fn is_safe_directive_word(w: &str) -> bool {
    !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./[]-".contains(&b))
}

pub fn clean_public_key_for_sshd(raw: &str) -> Option<String> {
    if raw.contains(['\n', '\r']) {
        return None;
    }
    let mut parts = raw.split_ascii_whitespace();
    if let (Some("ssh-ed25519"), Some(blob)) = (parts.next(), parts.next()) {
        let valid_b64 = !blob.is_empty()
            && blob.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
            && blob.trim_end_matches('=').len() + 2 >= blob.len();
        if valid_b64 {
            return Some(format!("ssh-ed25519 {blob}"));
        }
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.len() == 64 {
        let raw_bytes = hex_decode_lower(trimmed)?;
        if raw_bytes.len() == 32 {
            const PREFIX: &[u8] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";
            let mut blob = [0u8; 51];
            blob[..PREFIX.len()].copy_from_slice(PREFIX);
            blob[PREFIX.len()..].copy_from_slice(&raw_bytes);
            return Some(format!("ssh-ed25519 {}", base64_encode(&blob)));
        }
    }
    None
}

fn service_user() -> Result<String, FabError> {
    let euid = fleetd_infra::peer::effective_uid().to_string();
    if let Some(passwd) = read_regular(Path::new("/etc/passwd")).ok().and_then(|b| String::from_utf8(b).ok()) {
        for line in passwd.lines() {
            let mut fields = line.split(':');
            let (Some(name), Some(_), Some(uid)) = (fields.next(), fields.next(), fields.next()) else {
                continue;
            };
            if uid == euid && !name.is_empty() {
                return Ok(name.to_owned());
            }
        }
    }
    std::env::var("USER")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FabError::internal("unable to determine gateway service user"))
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

fn probe_door_bridge_support(path: &Path, patience: Duration) -> Result<(), String> {
    if !is_executable_file(path) {
        return Err(format!("gateway bridge '{}' is not an executable file", path.display()));
    }
    let mut cmd = Command::new(path);
    cmd.arg(DOOR_BRIDGE_FLAG);
    let out = fleetd_infra::child::capped(&mut cmd, None, patience, BRIDGE_PROBE_CAP)
        .map_err(|e| format!("gateway bridge '{}' could not be probed: {e}", path.display()))?;
    if !out.finished() {
        return Err(format!(
            "gateway bridge '{}' timed out probing {DOOR_BRIDGE_FLAG}",
            path.display()
        ));
    }
    let combined = format!("{}\n{}", out.out_text(), out.err_text());
    let lower = combined.to_ascii_lowercase();
    let rejected_opt = [
        "unknown option",
        "unrecognized option",
        "invalid option",
        "illegal option",
        "unexpected argument",
        "unknown flag",
        "flag provided but not defined",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    let mentions_flag = lower.contains(DOOR_BRIDGE_FLAG);
    if !rejected_opt && (mentions_flag || (out.ok() && !lower.contains("usage:"))) {
        return Ok(());
    }
    let sample = combined.trim().lines().next().unwrap_or("");
    if sample.is_empty() {
        Err(format!(
            "gateway bridge '{}' does not support {DOOR_BRIDGE_FLAG} (exit {:?})",
            path.display(),
            out.code()
        ))
    } else {
        Err(format!(
            "gateway bridge '{}' does not support {DOOR_BRIDGE_FLAG}: {sample}",
            path.display()
        ))
    }
}

fn resolve_default_bridge_argv(explicit: Option<&str>, patience: Duration) -> Result<Vec<String>, FabError> {
    if let Some(path_str) = explicit {
        probe_door_bridge_support(Path::new(path_str), patience).map_err(FabError::bad_request)?;
        return Ok(vec![path_str.to_owned(), DOOR_BRIDGE_FLAG.to_owned()]);
    }
    if let Ok(exe) = fleetd_infra::proc::own_exe() {
        return Ok(vec![exe.to_string_lossy().into_owned(), DOOR_BRIDGE_FLAG.to_owned()]);
    }
    Err(FabError::internal("unable to resolve gateway bridge executable"))
}

/// gateway.max_startups N: from the Nth login still under way sshd drops 30 in 100 of the new ones, from twice N
/// all. A lone N is no such setting: OpenSSH 10.2 reads it as 10:30:N, so random drops begin at 10 whatever is set;
/// another sshd here reads N:30:N and drops every new login from the Nth on.
pub(crate) const MAX_STARTUPS: &str = "gateway.max_startups";
/// Twice it is the largest number sshd reads.
const MAX_STARTUPS_CEILING: u64 = i32::MAX as u64 / 2;
/// gateway.log_level: sshd names a login it drops at INFO and below, never at ERROR.
pub(crate) const LOG_LEVEL: &str = "gateway.log_level";
const DEFAULT_LOG_LEVEL: &str = "INFO";
const LOG_LEVELS: [&str; 9] = ["QUIET", "FATAL", "ERROR", "INFO", "VERBOSE", "DEBUG", "DEBUG1", "DEBUG2", "DEBUG3"];
/// A door that starts with a longer sshd.log begins a new one and keeps that one as sshd.log.1.
const LOG_MAX_BYTES: u64 = 64 << 20;

/// What the door's settings refuse, as they are loaded (daemon.rs) and as they are set (server.rs): a value sshd would not
/// read ends the door at fabd's next start. None: not one of them.
pub(crate) fn validate(key: &str, v: &Value) -> Option<Result<(), String>> {
    match key {
        MAX_STARTUPS => Some(v.as_u64().filter(|n| (1..=MAX_STARTUPS_CEILING).contains(n)).map(drop)
            .ok_or_else(|| format!("policy.{key} must be a whole number from 1 to {MAX_STARTUPS_CEILING}: the logins under way at which sshd begins to drop new ones"))),
        LOG_LEVEL => Some(v.as_str().filter(|s| LOG_LEVELS.contains(s)).map(drop)
            .ok_or_else(|| format!("policy.{key} must be one of sshd's levels: {}", LOG_LEVELS.join(", ")))),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub state_root: PathBuf,
    pub bridge_socket: PathBuf,
    pub bind: String,
    pub port: u16,
    pub strict_modes: bool,
    pub sshd_bin: String,
    pub bridge_argv: Vec<String>,
    pub log_level: String,
    pub login_grace_s: u64,
    pub max_sessions: u64,
    pub max_startups: u64,
    pub client_alive_s: u64,
    pub ipqos: String,
    pub restart_backoff_s: u64,
    pub max_consecutive_failures: u32,
}

impl GatewayConfig {
    /// `patience` bounds the probe of a bridge the config names (`BRIDGE_PROBE_TIMEOUT` in the daemon).
    pub fn from_fab_config(cfg: &FabConfig, bridge_socket: PathBuf, patience: Duration) -> Result<Option<Self>, FabError> {
        let Some(gw_val) = cfg.extra.get("gateway").filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let gw = gw_val
            .as_object()
            .ok_or_else(|| FabError::bad_request("fabd.json gateway must be a JSON object"))?;
        let port_u64 = gw
            .get("port")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_u64)
            .filter(|p| (1..=65535).contains(p))
            .ok_or_else(|| FabError::bad_request("gateway.port must be an integer in 1..=65535"))?;
        let port = port_u64 as u16;
        let bind = gw
            .get("bind")
            .and_then(Value::as_str)
            .unwrap_or("127.0.0.1")
            .to_owned();
        if !is_safe_directive_word(&bind) {
            return Err(FabError::bad_request(format!("'{bind}' cannot appear in sshd_config ListenAddress")));
        }
        let strict_modes = gw.get("strict_modes").and_then(Value::as_bool).unwrap_or(true);
        let sshd_bin = gw
            .get("sshd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("/usr/sbin/sshd")
            .to_owned();
        let explicit_bridge = gw.get("bridge").and_then(Value::as_str);
        let bridge_argv = resolve_default_bridge_argv(explicit_bridge, patience)?;
        let str_pol = |k: &str, d: &str| -> String {
            cfg.extra.get(k).and_then(Value::as_str).unwrap_or(d).to_owned()
        };
        let u64_pol = |k: &str, d: u64| -> u64 {
            cfg.extra.get(k).and_then(Value::as_u64).unwrap_or(d)
        };
        let log_level = str_pol(LOG_LEVEL, DEFAULT_LOG_LEVEL);
        if !is_safe_directive_word(&log_level) {
            return Err(FabError::bad_request(format!("'{log_level}' cannot appear in sshd_config LogLevel")));
        }
        let ipqos = str_pol("gateway.ipqos", "none");
        let qos_words: Vec<&str> = ipqos.split_whitespace().collect();
        if ipqos.contains(['\n', '\r'])
            || !(1..=2).contains(&qos_words.len())
            || !qos_words.iter().all(|w| is_safe_word(w))
        {
            return Err(FabError::bad_request(format!("'{ipqos}' cannot appear in sshd_config IPQoS")));
        }
        Ok(Some(Self {
            state_root: cfg.data_dir.clone(),
            bridge_socket,
            bind,
            port,
            strict_modes,
            sshd_bin,
            bridge_argv,
            log_level,
            login_grace_s: u64_pol("gateway.login_grace_s", 20),
            max_sessions: u64_pol("gateway.max_sessions", 64),
            max_startups: u64_pol(MAX_STARTUPS, 64),
            client_alive_s: u64_pol("gateway.client_alive_s", 30),
            ipqos,
            restart_backoff_s: u64_pol("gateway.restart_backoff_s", 2).max(1),
            max_consecutive_failures: u64_pol("gateway.max_consecutive_failures", 5) as u32,
        }))
    }
}

#[cfg(target_os = "linux")]
mod gateway_drain {
    use fleetd_infra::proc::{children_of, process_comm_and_ppid, process_life_sid, signal_pid_verified, SIGKILL, SIGTERM};
    use std::collections::BTreeSet;
    use std::process::Child;
    use std::thread;
    use std::time::{Duration, Instant};

    const POLL: Duration = Duration::from_millis(25);

    #[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
    struct Session {
        pid: u32,
        birth: u64,
        sid: i64,
    }

    impl Session {
        fn capture(pid: u32, parent: u32, sid: i64) -> Option<Self> {
            let (birth, _) = process_life_sid(pid)?;
            let session = Self { pid, birth, sid };
            (session.parent()? == parent).then_some(session)
        }

        // Recheck birth after reading comm/ppid. Once the listener exits, reparenting
        // is expected; only the identities captured while attached remain eligible.
        fn parent(self) -> Option<u32> {
            let (comm, parent) = process_comm_and_ppid(self.pid)?;
            (matches!(comm.as_str(), "sshd-session" | "sshd")
                && process_life_sid(self.pid)? == (self.birth, self.sid)).then_some(parent)
        }
    }

    fn snapshot(listener: u32, sessions: &mut BTreeSet<Session>) {
        for pid in children_of(listener) {
            let Some(leader) = Session::capture(pid, listener, i64::from(pid)) else { continue };
            sessions.insert(leader);
            // Only the same-session sshd worker, never the forced command's separate
            // session. Recheck the leader after enumeration to rule out a reused PID.
            for worker in children_of(pid) {
                if let Some(member) = Session::capture(worker, pid, leader.sid) {
                    if leader.parent() == Some(listener) {
                        sessions.insert(member);
                    }
                }
            }
        }
    }

    fn signal(pid: u32, birth: u64, sig: i32) {
        if let Err(err) = signal_pid_verified(pid, birth, sig) {
            eprintln!("fabd: gateway pidfd signal {sig} to {pid}: {err}");
        }
    }

    pub(super) fn stop(child: &mut Child, budget: Duration) {
        let start = Instant::now();
        let deadline = start + budget;
        let listener = child.id();
        let mut sessions = BTreeSet::new();
        // The unreaped Child pins the listener PID. TERM can orphan all session
        // leaders immediately, so take the first snapshot before sending it.
        snapshot(listener, &mut sessions);
        let birth = process_life_sid(listener).map(|(birth, _)| birth);
        if let Some(birth) = birth {
            signal(listener, birth, SIGTERM);
        }
        let mut forced = false;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(err) => {
                    eprintln!("fabd: gateway listener {listener} wait failed: {err}");
                    break;
                }
            }
            snapshot(listener, &mut sessions);
            if !forced && start.elapsed() >= budget / 2 {
                if let Some(birth) = birth {
                    signal(listener, birth, SIGKILL);
                }
                forced = true;
            }
            if Instant::now() >= deadline {
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    eprintln!("fabd: gateway listener {listener} did not drain");
                }
                // Still signal the verified sessions, without adding another wait.
                break;
            }
            thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
        }

        // One shared grace period, not a wait per session. Keep the worker's own
        // identity for escalation even when its leader exits on TERM.
        for sig in [SIGTERM, SIGKILL] {
            for session in &sessions {
                if session.parent().is_some() {
                    signal(session.pid, session.birth, sig);
                }
            }
            let until = if sig == SIGTERM { start + budget * 3 / 4 } else { deadline };
            loop {
                sessions.retain(|s| s.parent().is_some());
                if sessions.is_empty() { return; }
                let remaining = until.saturating_duration_since(Instant::now());
                if remaining.is_zero() { break; }
                thread::sleep(POLL.min(remaining));
            }
        }
        eprintln!("fabd: {} gateway session processes did not drain", sessions.len());
    }
}

struct GatewayRuntime {
    stopping: bool,
    child_pid: Option<u32>,
}

pub struct GatewayDaemon {
    cfg: GatewayConfig,
    dir: PathBuf,
    host_key: PathBuf,
    keys_file: PathBuf,
    config_file: PathBuf,
    pid_file: PathBuf,
    runtime: Mutex<GatewayRuntime>,
    wake: Condvar,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl GatewayDaemon {
    pub fn new(cfg: GatewayConfig) -> Self {
        let dir = cfg.state_root.join("gateway");
        Self {
            host_key: dir.join("host_ed25519_key"),
            keys_file: dir.join("authorized_keys"),
            config_file: dir.join("sshd_config"),
            pid_file: dir.join("sshd.pid"),
            dir,
            cfg,
            runtime: Mutex::new(GatewayRuntime { stopping: false, child_pid: None }),
            wake: Condvar::new(),
            supervisor: Mutex::new(None),
        }
    }

    pub fn config(&self) -> &GatewayConfig { &self.cfg }

    pub fn sshd_pid(&self) -> Option<u32> {
        self.runtime.lock().ok().and_then(|g| g.child_pid)
    }

    pub fn host_public_key(&self) -> Option<String> {
        let pub_path = PathBuf::from(format!("{}.pub", self.host_key.display()));
        let text = read_regular(&pub_path).ok().and_then(|b| String::from_utf8(b).ok())?;
        let mut parts = text.split_ascii_whitespace();
        Some(format!("{} {}", parts.next()?, parts.next()?))
    }

    // writes: fleet's own
    pub fn prepare(&self) -> Result<(), FabError> {
        if !self.dir.exists() {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir)?;
        }
        if !self.host_key.exists() {
            let out = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "fabd-gateway", "-f"])
                .arg(&self.host_key)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| FabError::internal(format!("ssh-keygen failed: {e}")))?;
            if !out.status.success() {
                return Err(FabError::internal(format!(
                    "ssh-keygen exited {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        if !self.keys_file.exists() {
            self.write_keys(&[])?;
        }
        let user = service_user()?;
        let (hk, kf, pf) = (
            self.host_key.to_string_lossy(),
            self.keys_file.to_string_lossy(),
            self.pid_file.to_string_lossy(),
        );
        for word in [self.cfg.bind.as_str(), hk.as_ref(), kf.as_ref(), pf.as_ref(), user.as_str(), self.cfg.log_level.as_str()] {
            if !is_safe_directive_word(word) {
                return Err(FabError::bad_request(format!("'{word}' cannot appear in sshd_config")));
            }
        }
        let body = format!(
            concat!(
                "Port {port}\nListenAddress {bind}\nHostKey {hk}\nAuthorizedKeysFile {kf}\nPidFile {pf}\n",
                "StrictModes {strict}\nAllowUsers {user}\nAuthenticationMethods publickey\nPubkeyAuthentication yes\n",
                "PasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nPermitRootLogin no\n",
                "PermitUserEnvironment no\nPermitUserRC no\nPermitTTY no\nPermitTunnel no\n",
                "AllowTcpForwarding no\nAllowStreamLocalForwarding no\nAllowAgentForwarding no\nX11Forwarding no\n",
                "GatewayPorts no\nDisableForwarding yes\nPrintMotd no\nPrintLastLog no\nUseDNS no\n",
                "LogLevel {log_level}\nLoginGraceTime {grace}\nMaxSessions {max_sess}\nMaxStartups {max_start}:30:{all_dropped}\n",
                "ClientAliveInterval {alive}\nIPQoS {ipqos}\n"
            ),
            port = self.cfg.port,
            bind = self.cfg.bind,
            hk = hk,
            kf = kf,
            pf = pf,
            user = user,
            strict = if self.cfg.strict_modes { "yes" } else { "no" },
            log_level = self.cfg.log_level,
            grace = self.cfg.login_grace_s,
            max_sess = self.cfg.max_sessions,
            max_start = self.cfg.max_startups,
            all_dropped = self.cfg.max_startups.saturating_mul(2),
            alive = self.cfg.client_alive_s,
            ipqos = self.cfg.ipqos,
        );
        replace_atomic(&self.config_file, body.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| FabError::internal(format!("write sshd_config: {e}")))
    }

    // writes: fleet's own
    pub fn write_keys(&self, rows: &[(String, String)]) -> Result<(), FabError> {
        let sock = self.cfg.bridge_socket.to_string_lossy();
        let mut out = String::new();
        for (key_id, raw_pk) in rows {
            if let Some(clean_pk) = clean_public_key_for_sshd(raw_pk) {
                out.push_str(&gateway_key_line(&self.cfg.bridge_argv, &sock, key_id, &clean_pk)?);
            }
        }
        replace_atomic(&self.keys_file, out.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| FabError::internal(format!("write authorized_keys: {e}")))
    }

    // writes: fleet's own
    fn spawn_sshd(&self) -> Result<Child, FabError> {
        let log_path = self.dir.join("sshd.log");
        if fs::symlink_metadata(&log_path).is_ok_and(|m| m.is_file() && m.len() > LOG_MAX_BYTES) {
            if let Err(e) = fs::rename(&log_path, self.dir.join("sshd.log.1")) { eprintln!("fabd: gateway log {} stays as it is: {e}", log_path.display()); }
        }
        let log_out = open_no_follow(&log_path, OpenOptions::new().create(true).append(true), false)?;
        let log_err = log_out.try_clone()?;
        let mut cmd = Command::new(&self.cfg.sshd_bin);
        cmd.args(["-D", "-e", "-f"])
            .arg(&self.config_file)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));
        // Bind sshd lifetime to the supervisor thread so SIGKILL on fabd never orphans sshd.
        fleetd_infra::proc::configure_pdeathsig_term(&mut cmd);
        fleetd_infra::nofile::restore_in_child(&mut cmd);
        cmd.spawn()
            .map_err(|e| FabError::internal(format!("spawn gateway sshd '{}': {e}", self.cfg.sshd_bin)))
    }

    pub fn start(self: &Arc<Self>) -> Result<(), FabError> {
        self.prepare()?;
        if let Ok(mut rt) = self.runtime.lock() {
            rt.stopping = false;
            rt.child_pid = None;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), FabError>>(1);
        let me = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("fabd-gateway".to_owned())
            .spawn(move || {
                // Spawn initial sshd on the long-lived supervisor thread so PR_SET_PDEATHSIG tracks
                // this thread rather than a transient caller thread.
                match me.spawn_sshd() {
                    Ok(initial) => {
                        if let Ok(mut rt) = me.runtime.lock() {
                            rt.child_pid = Some(initial.id());
                        }
                        let _ = tx.send(Ok(()));
                        me.supervise(initial);
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| FabError::internal(format!("spawn fabd-gateway thread: {e}")))?;
        match rx.recv() {
            Ok(Ok(())) => {
                if let Ok(mut sup) = self.supervisor.lock() {
                    *sup = Some(handle);
                }
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err(FabError::internal("fabd-gateway supervisor exited before starting sshd"))
            }
        }
    }

    fn supervise(&self, mut child: Child) {
        let backoff = fleetd_infra::time::safe_duration_secs(self.cfg.restart_backoff_s as f64);
        let mut failures: u32 = 0;
        let mut started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if let Ok(mut rt) = self.runtime.lock() {
                        rt.child_pid = None;
                        if rt.stopping {
                            return;
                        }
                    }
                    failures = if started.elapsed() >= backoff { 0 } else { failures.saturating_add(1) };
                    eprintln!("fabd: gateway sshd exited {status}; restarting");
                    if failures >= self.cfg.max_consecutive_failures {
                        eprintln!("fabd: gateway sshd failed {failures} times consecutively; giving up");
                        return;
                    }
                    if let Ok(rt) = self.runtime.lock() {
                        let (rt, _) = self.wake.wait_timeout_while(rt, backoff, |r| !r.stopping).unwrap_or_else(|e| e.into_inner());
                        if rt.stopping {
                            return;
                        }
                    }
                    match self.spawn_sshd() {
                        Ok(next) => {
                            started = Instant::now();
                            if let Ok(mut rt) = self.runtime.lock() {
                                rt.child_pid = Some(next.id());
                            }
                            child = next;
                        }
                        Err(e) => {
                            eprintln!("fabd: gateway sshd restart failed: {e}");
                            return;
                        }
                    }
                }
                Ok(None) => {
                    let stopping = self.runtime.lock().map(|r| r.stopping).unwrap_or(true);
                    if stopping {
                        #[cfg(target_os = "linux")]
                        gateway_drain::stop(&mut child, backoff);
                        #[cfg(not(target_os = "linux"))]
                        {
                            let pid = child.id();
                            let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
                            let deadline = Instant::now() + backoff;
                            while Instant::now() < deadline {
                                if matches!(child.try_wait(), Ok(Some(_))) {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(25));
                            }
                            if matches!(child.try_wait(), Ok(None)) {
                                let _ = child.kill();
                                let _ = child.wait();
                            }
                        }
                        if let Ok(mut rt) = self.runtime.lock() {
                            rt.child_pid = None;
                        }
                        return;
                    }
                    if let Ok(rt) = self.runtime.lock() {
                        let _ = self.wake.wait_timeout_while(rt, Duration::from_millis(50), |r| !r.stopping);
                    }
                }
                Err(_) => {
                    if let Ok(mut rt) = self.runtime.lock() {
                        rt.child_pid = None;
                    }
                    return;
                }
            }
        }
    }

    pub fn stop(&self) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.stopping = true;
            self.wake.notify_all();
        }
        if let Ok(mut sup) = self.supervisor.lock() {
            if let Some(handle) = sup.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for GatewayDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn gateway_bridge_argv(python: &str, compiled: &Path, fallback_script: &Path, named: bool, patience: Duration) -> Result<Vec<String>, FabError> {
    match probe_door_bridge_support(compiled, patience) {
        Ok(()) => return Ok(vec![compiled.to_string_lossy().into_owned(), DOOR_BRIDGE_FLAG.to_owned()]),
        Err(msg) if named => return Err(FabError::bad_request(msg)),
        Err(_) => {}
    }
    Ok(vec![python.to_owned(), "-I".to_owned(), "-S".to_owned(), fallback_script.to_string_lossy().into_owned()])
}

pub fn gateway_key_line(bridge_argv: &[String], bridge_socket: &str, key_id: &str, public_key: &str) -> Result<String, FabError> {
    let words: Vec<&str> = bridge_argv.iter().map(String::as_str).chain([bridge_socket, key_id]).collect();
    if let Some(bad) = words.iter().find(|w| !is_safe_word(w)) {
        return Err(FabError::bad_request(format!("'{bad}' cannot appear in a forced command")));
    }
    let pk = public_key.trim();
    if pk.is_empty() || pk.contains(['\n', '\r']) {
        return Err(FabError::bad_request("invalid public key for gateway authorized_keys"));
    }
    Ok(format!("restrict,command=\"exec {}\" {pk}\n", words.join(" ")))
}

/// Run compiled `--door-bridge <socket> <key_id>` entrypoint (`client/cmd/fabc/doorbridge.go`).
pub fn run_door_bridge(socket_path: &Path, key_id: &str) -> i32 {
    match connect_bridge(socket_path, key_id) {
        // The descriptors themselves: std's own stdin and stdout hold bytes back in buffers poll(2) cannot see.
        Ok(sock) => match (io::stdin().as_fd().try_clone_to_owned(), io::stdout().as_fd().try_clone_to_owned()) {
            (Ok(client_in), Ok(client_out)) => pump_bidirectional(client_in, client_out, sock).unwrap_or_else(|rc| rc),
            _ => BRIDGE_UNAVAILABLE_EXIT,
        },
        Err((rc, msg)) => { eprintln!("{msg}"); rc }
    }
}

/// Build the length-prefixed (`u32` big-endian) bridge handshake frame.
pub fn build_bridge_frame(key_id: &str) -> Vec<u8> {
    let body = json!({"op": "bridge", "key": key_id}).to_string();
    let bytes = body.as_bytes();
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(bytes);
    frame
}

/// Connect to `socket_path`, send the bridge handshake for `key_id`, and return the live stream.
pub fn connect_bridge(socket_path: &Path, key_id: &str) -> Result<UnixStream, (i32, String)> {
    connect_bridge_with_timeout(socket_path, key_id, BRIDGE_HANDSHAKE_TIMEOUT)
}

/// Connect to `socket_path` with a bounded handshake timeout, then clear timeouts for streaming pump I/O.
fn connect_bridge_with_timeout(
    socket_path: &Path,
    key_id: &str,
    timeout: Duration,
) -> Result<UnixStream, (i32, String)> {
    let mut sock = fleetd_infra::accept::connect(socket_path)
        .map_err(|e| (BRIDGE_UNAVAILABLE_EXIT, format!("fabd is not answering: {e}")))?;
    sock.set_write_timeout(Some(timeout))
        .map_err(|e| (BRIDGE_UNAVAILABLE_EXIT, format!("fabd handshake timeout setup failed: {e}")))?;
    sock.set_read_timeout(Some(timeout))
        .map_err(|e| (BRIDGE_UNAVAILABLE_EXIT, format!("fabd handshake timeout setup failed: {e}")))?;
    let frame = build_bridge_frame(key_id);
    sock.write_all(&frame)
        .map_err(|e| (BRIDGE_UNAVAILABLE_EXIT, format!("fabd handshake failed: {e}")))?;
    sock.set_write_timeout(None)
        .map_err(|e| (BRIDGE_UNAVAILABLE_EXIT, format!("fabd handshake timeout clear failed: {e}")))?;
    sock.set_read_timeout(None)
        .map_err(|e| (BRIDGE_UNAVAILABLE_EXIT, format!("fabd handshake timeout clear failed: {e}")))?;
    Ok(sock)
}

/// The most one write to the client asks for: what poll(2) says a pipe takes at once (PIPE_BUF).
const CLIENT_WRITE: usize = 4096;

/// Pump bytes bidirectionally between `(client_in, client_out)` and `fabd_sock`, on this one thread. Client EOF
/// half-closes the write side of `fabd_sock` so any trailing reply still reaches `client_out`; it returns 0 the
/// moment fabd closes, whatever the client still holds open. Neither side's bytes ever wait for the other's to
/// move.
pub fn pump_bidirectional(client_in: OwnedFd, client_out: OwnedFd, mut fabd_sock: UnixStream) -> Result<i32, i32> {
    let lost = |_: io::Error| BRIDGE_UNAVAILABLE_EXIT;
    let (mut client_in, mut client_out) = (fs::File::from(client_in), fs::File::from(client_out));
    let (stdin, stdout, sock) = (client_in.as_raw_fd(), client_out.as_raw_fd(), fabd_sock.as_raw_fd());
    fabd_sock.set_nonblocking(true).map_err(lost)?;
    let again = |e: &io::Error| matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock);
    let (mut up, mut down) = (vec![0u8; BRIDGE_CHUNK], vec![0u8; BRIDGE_CHUNK]);
    // What each buffer holds unsent, and whether the client may still send.
    let (mut up_left, mut down_left, mut client_open) = (0..0, 0..0, true);
    loop {
        let ready = fleetd_infra::wait::ready(&[
            (client_open && up_left.is_empty()).then_some((stdin, false)),
            (!up_left.is_empty()).then_some((sock, true)),
            down_left.is_empty().then_some((sock, false)),
            (!down_left.is_empty()).then_some((stdout, true)),
        ], None).map_err(lost)?;
        if ready[0] {
            match client_in.read(&mut up) {
                Ok(n) if n > 0 => up_left = 0..n,
                Err(e) if again(&e) => {}
                ended => {
                    client_open = false;
                    if ended.is_ok() { let _ = fabd_sock.shutdown(Shutdown::Write); }
                }
            }
        }
        if ready[1] {
            match fabd_sock.write(&up[up_left.clone()]) {
                Ok(n) => up_left.start += n,
                Err(e) if again(&e) => {}
                // fabd reads no more: its answer may still come.
                Err(_) => (up_left, client_open) = (0..0, false),
            }
        }
        if ready[2] {
            match fabd_sock.read(&mut down) {
                Ok(0) => return Ok(0),
                Ok(n) => down_left = 0..n,
                Err(e) if again(&e) => {}
                Err(e) => return Err(lost(e)),
            }
        }
        if ready[3] {
            let end = down_left.end.min(down_left.start + CLIENT_WRITE);
            match client_out.write(&down[down_left.start..end]) {
                Ok(n) => down_left.start += n,
                Err(e) if again(&e) => {}
                Err(e) => return Err(lost(e)),
            }
        }
    }
}

#[cfg(test)]
mod hang_timeout_wave2_tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    #[test]
    fn connect_bridge_bounds_stalled_handshake_socket() {
        let dir = std::env::temp_dir().join(format!("door-bridge-wave2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("stalled.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (hold_tx, hold_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let _accepted = listener.accept().ok();
            let _ = hold_rx.recv_timeout(Duration::from_secs(5));
        });

        let sock_clone = sock_path.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let big_key = "k".repeat(4 << 20);
            let _ = tx.send(connect_bridge_with_timeout(
                &sock_clone,
                &big_key,
                Duration::from_millis(250),
            ));
        });
        // The wait is for the result itself; the 250 ms budget inside bounds how long it takes, never the test's patience.
        let res = crate::testwait::seen(|| rx.try_recv().ok());
        let _ = hold_tx.send(());
        let _ = server.join();
        let err = match res {
            Some(Err(e)) => e,
            Some(Ok(_)) => panic!("stalled socket unexpectedly succeeded"),
            None => panic!("connect_bridge_with_timeout never bounded its handshake to a stalled UnixStream (a wait lasts crate::testwait::HANG)"),
        };
        assert_eq!(err.0, BRIDGE_UNAVAILABLE_EXIT);

        // A live peer handshake clears socket timeouts before returning the stream for streaming pump I/O.
        let live_sock = dir.join("live.sock");
        let live_listener = UnixListener::bind(&live_sock).unwrap();
        let live_srv = thread::spawn(move || {
            if let Ok((mut st, _)) = live_listener.accept() {
                let mut hdr = [0u8; 4];
                if st.read_exact(&mut hdr).is_ok() {
                    let n = u32::from_be_bytes(hdr) as usize;
                    let mut body = vec![0u8; n];
                    let _ = st.read_exact(&mut body);
                }
            }
        });
        let stream = connect_bridge(&live_sock, "k-live").expect("live handshake succeeds");
        assert_eq!(stream.read_timeout().unwrap(), None, "read timeout must be restored for pump");
        assert_eq!(stream.write_timeout().unwrap(), None, "write timeout must be restored for pump");
        drop(stream);
        let _ = live_srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
