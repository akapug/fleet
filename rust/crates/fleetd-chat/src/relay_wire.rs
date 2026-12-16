//! Native fabd flat-wire client for `room.pull` and `room.ack` (gen3 `fabd/transport.py`
//! `call`, `_dial`, `_Gateway`, and `prove`): u32-BE length-prefixed JSON framing over a proved
//! local Unix socket (`fabd-socket/1` SSHSIG) or an SSH gateway channel.

use crate::agreement::{openssh_public_key_for_pk, sshsig_sign_ed25519};
use crate::error::ChatError;
use crate::relay::{truncate, Binding};
use fleetd_infra::crypto::ed25519_public_key;
use fleetd_infra::frame::{read_frame, write_frame, WireFrameError, MAX_FRAME_BYTES};
use fleetd_infra::fs::read_regular;
use fleetd_infra::time::Deadline;
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const SOCKET_AUTH_DOMAIN: &str = "fabd-socket/1";
const CLIENT_BANNER: &str = "fleetd/room-relay";
const SSHSIG_MAX_BYTES: usize = 64 << 10;
const GATEWAY_STDERR_MAX_BYTES: u64 = 64 << 10;

/// One fabd RPC call: `(binding, request, timeout) -> reply`.
pub type FabCall<'a> = dyn Fn(&Binding, &Value, Duration) -> Result<Value, Transport> + 'a;

/// Typed fabd transport refusal or unreachable outcome (gen3 `client.Refused` / `client.Unreachable`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport { Refused { code: String, detail: String }, Unreachable(String) }

impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Transport::Refused { code, detail } => write!(f, "{code}: {detail}"),
            Transport::Unreachable(why) => write!(f, "{why}"),
        }
    }
}

/// Dial `binding` (Unix socket with `fabd-socket/1` SSHSIG proof, or SSH gateway) for one RPC.
pub fn call_fabd(binding: &Binding, request: &Value, timeout: Duration) -> Result<Value, Transport> {
    call_fabd_with_bins(binding, request, timeout, OsStr::new("ssh"), OsStr::new("ssh-keygen"))
}

fn unreach(msg: impl Into<String>) -> Transport { Transport::Unreachable(msg.into()) }
fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> { v.get(key).and_then(Value::as_str) }
fn non_empty<'a>(v: &'a Value, key: &str) -> Option<&'a str> { str_of(v, key).filter(|s| !s.is_empty()) }
fn refused_of(doc: &Value) -> (String, String) { (str_of(doc, "error").unwrap_or("ERROR").into(), str_of(doc, "detail").unwrap_or("").into()) }
fn unreachable(e: WireFrameError) -> Transport { unreach(e.to_string()) }

fn call_fabd_with_bins(binding: &Binding, request: &Value, timeout: Duration, ssh_bin: &OsStr, ssh_keygen_bin: &OsStr) -> Result<Value, Transport> {
    if let Some(gw) = &binding.gateway { return call_gateway(gw, request, timeout, ssh_bin); }
    let (Some(sock), Some(id)) = (&binding.socket, &binding.identity) else { return Err(unreach("binding names neither gateway nor proved socket")); };
    let mut stream = fleetd_infra::accept::connect(sock).map_err(|e| unreach(format!("connect {}: {e}", sock.display())))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    exchange(&mut stream, request, Some(id), timeout, ssh_keygen_bin)
}

fn exchange<S: Read + Write>(stream: &mut S, request: &Value, identity: Option<&Path>, timeout: Duration, ssh_keygen_bin: &OsStr) -> Result<Value, Transport> {
    let is_ok = |v: &Value| v.get("ok").and_then(Value::as_bool) == Some(true);
    write_frame(stream, &json!({"op": "hello", "proto": 1, "client": CLIENT_BANNER}), MAX_FRAME_BYTES).map_err(unreachable)?;
    let ack: Value = read_frame(stream, MAX_FRAME_BYTES).map_err(unreachable)?;
    if !is_ok(&ack) {
        let (code, detail) = refused_of(&ack);
        return Err(if code == "DRAINING" { unreach(format!("fabd draining: {detail}")) } else { Transport::Refused { code, detail } });
    }
    let mut req = request.clone();
    if let Some(id_path) = identity {
        let auth = prove_socket(id_path, &ack, timeout, ssh_keygen_bin)?;
        if let Some(map) = req.as_object_mut() { map.insert("auth".into(), auth); }
    }
    write_frame(stream, &req, MAX_FRAME_BYTES).map_err(unreachable)?;
    let reply: Value = read_frame(stream, MAX_FRAME_BYTES).map_err(unreachable)?;
    if is_ok(&reply) { return Ok(reply); }
    let (code, detail) = refused_of(&reply);
    Err(Transport::Refused { code, detail })
}

fn prove_socket(identity: &Path, ack: &Value, timeout: Duration, ssh_keygen_bin: &OsStr) -> Result<Value, Transport> {
    let domain = non_empty(ack, "domain_id").ok_or_else(|| unreach("fabd hello omitted domain_id"))?;
    let challenge = non_empty(ack, "challenge").ok_or_else(|| unreach("fabd hello omitted challenge"))?;
    let pub_path = PathBuf::from(format!("{}.pub", identity.display()));
    let pub_from_file = match read_regular(&pub_path) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes).map_err(|_| unreach("identity.pub is not utf-8"))?;
            let parts: Vec<&str> = text.split_whitespace().take(2).collect();
            if parts.len() < 2 { return Err(unreach("identity.pub is malformed")); }
            Some(parts.join(" "))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(unreach(format!("read {}: {e}", pub_path.display()))),
    };
    let (pk, sig) = match crate::machinekey::seed_from_path(identity) {
        Ok(Some(seed)) => {
            let pk = pub_from_file.unwrap_or_else(|| openssh_public_key_for_pk(&ed25519_public_key(&seed)));
            let sig = sshsig_sign_ed25519(&seed, SOCKET_AUTH_DOMAIN, format!("{domain}\0{challenge}\0{pk}").as_bytes());
            (pk, sig)
        }
        Ok(None) => return Err(unreach(format!("identity not found: {}", identity.display()))),
        Err(ChatError::BadKey(_)) => {
            let pk = pub_from_file.ok_or_else(|| unreach("identity.pub missing"))?;
            let mut cmd = Command::new(ssh_keygen_bin);
            cmd.args(["-q", "-Y", "sign", "-f"]).arg(identity).args(["-n", SOCKET_AUTH_DOMAIN]);
            let out = fleetd_infra::child::capped(&mut cmd, Some(format!("{domain}\0{challenge}\0{pk}").as_bytes()), timeout, SSHSIG_MAX_BYTES)
                .map_err(|e| unreach(format!("ssh-keygen: {e}")))?;
            if !out.finished() { return Err(unreach(format!("ssh-keygen -Y sign timed out after {}ms", timeout.as_millis()))); }
            if !out.ok() { return Err(Transport::Refused { code: "UNAUTHENTICATED".into(), detail: format!("ssh-keygen -Y sign: rc {}", out.code().unwrap_or(-1)) }); }
            (pk, out.out_text())
        }
        Err(e) => return Err(unreach(e.to_string())),
    };
    Ok(json!({"public_key": pk, "signature": sig}))
}

struct Pipe { r: ChildStdout, w: ChildStdin }
impl Read for Pipe { fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.r.read(buf) } }
impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> { self.w.write(buf) }
    fn flush(&mut self) -> io::Result<()> { self.w.flush() }
}

fn valid_host(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=253).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'-'))
}

fn kill_and_reap(child: &mut std::process::Child) {
    let _ = fleetd_infra::isolation::kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

fn call_gateway(gw: &Value, request: &Value, timeout: Duration, ssh_bin: &OsStr) -> Result<Value, Transport> {
    let host = gw.get("hosts").and_then(Value::as_array).and_then(|arr| arr.iter().filter_map(Value::as_str).find(|h| valid_host(h)))
        .or_else(|| str_of(gw, "host").filter(|h| valid_host(h))).ok_or_else(|| unreach("gateway names no valid host"))?;
    let user = non_empty(gw, "user").filter(|s| !s.starts_with('-')).ok_or_else(|| unreach("gateway names no user"))?;
    let identity = non_empty(gw, "identity").ok_or_else(|| unreach("gateway names no identity"))?;
    let known = non_empty(gw, "known_hosts").ok_or_else(|| unreach("gateway names no known_hosts"))?;
    let (port, connect_s) = (gw.get("port").and_then(Value::as_u64).unwrap_or(22).to_string(), timeout.as_secs().clamp(1, 60).to_string());
    let mut cmd = Command::new(ssh_bin);
    cmd.args([
        "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "IdentitiesOnly=yes",
        "-o", "LogLevel=ERROR", "-o", "ControlMaster=no", "-o", "ControlPath=none",
        "-o", &format!("ConnectTimeout={connect_s}"), "-o", &format!("UserKnownHostsFile={known}"), "-i", identity, "-p", &port,
    ]);
    if let Some(alias) = str_of(gw, "host_key_alias").filter(|s| valid_host(s)) { cmd.args(["-o", &format!("HostKeyAlias={alias}")]); }
    cmd.arg(format!("{user}@{host}")).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None).map_err(|e| unreach(format!("ssh isolation: {e}")))?;
    let deadline = Deadline::after(timeout).ok_or_else(|| unreach("ssh gateway deadline is out of range"))?;
    let mut child = cmd.spawn().map_err(|e| unreach(format!("ssh spawn: {e}")))?;
    let (Some(stdout), Some(stdin), Some(stderr)) = (child.stdout.take(), child.stdin.take(), child.stderr.take()) else {
        kill_and_reap(&mut child);
        return Err(unreach("ssh stdio unavailable"));
    };
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let wd_done = Arc::clone(&done);
    // One owner can kill or reap. Do not reap even an exited leader while its
    // group might still hold the pipes open and need to be stopped.
    let watchdog = std::thread::spawn(move || {
        let (lock, cvar) = &*wd_done;
        let guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let pipes_finished = *cvar.wait_timeout_while(guard, deadline.remaining(), |f| !*f).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        while pipes_finished && !deadline.is_expired() {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(Some(status)),
                Ok(None) => std::thread::sleep(Duration::from_millis(5).min(deadline.remaining())),
                Err(err) => return Err(err),
            }
        }
        kill_and_reap(&mut child);
        Ok(None)
    });
    let stderr_reader = std::thread::spawn(move || drain_gateway_stderr(stderr, GATEWAY_STDERR_MAX_BYTES));
    let mut pipe = Pipe { r: stdout, w: stdin };
    let result = exchange(&mut pipe, request, None, timeout, OsStr::new("ssh-keygen"));
    drop(pipe);
    let stderr = stderr_reader.join().unwrap_or_default();
    *done.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    done.1.notify_all();
    let status = watchdog.join().map_err(|_| unreach("ssh gateway wait worker failed"))?
        .map_err(|e| unreach(format!("ssh gateway wait: {e}")))?
        .ok_or_else(|| unreach(format!("ssh gateway timed out after {}ms", timeout.as_millis())))?;
    if result.is_ok() { return result; }
    if status.code() == Some(255) {
        let detail = truncate(String::from_utf8_lossy(&stderr).trim());
        let code = if detail.contains("Permission denied") { Some("UNAUTHENTICATED") }
            else if detail.contains("Host key verification failed") || detail.contains("REMOTE HOST IDENTIFICATION") { Some("HOST_KEY") }
            else { None };
        if let Some(code) = code { return Err(Transport::Refused { code: code.into(), detail }); }
    }
    result
}

/// Retain a diagnostic prefix, but keep the pipe draining after the capture cap.
fn drain_gateway_stderr(mut stream: impl Read, cap: u64) -> Vec<u8> {
    let mut prefix = Vec::new();
    let _ = stream.by_ref().take(cap).read_to_end(&mut prefix);
    let _ = io::copy(&mut stream, &mut io::sink());
    prefix
}

#[cfg(test)]
mod hang_timeout_cure_teeth {
    use super::*;
    use crate::agreement_pub::{publish_via_fabc, SignedPayload};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn gateway_diagnostics_are_capped_without_abandoning_the_stream() {
        let mut stream = io::Cursor::new(b"prefix and remaining diagnostics");
        assert_eq!(drain_gateway_stderr(&mut stream, 6), b"prefix");
        assert_eq!(stream.position(), stream.get_ref().len() as u64);
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!("fleetd-chat-hang-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path { &self.0 }
    }
    impl Drop for TempDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    struct JoinOnDrop(Option<thread::JoinHandle<()>>);
    impl Drop for JoinOnDrop { fn drop(&mut self) { if let Some(h) = self.0.take() { let _ = h.join(); } } }

    fn write_exec(path: &Path, script: &str) {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_stall_stub(path: &Path, sentinel: &str, pid_file: &Path, real_bin: &str) {
        write_exec(path, &format!(
            "#!/bin/sh\ncase \"$*\" in\n  *{sentinel}*) echo $$ > {}; exec sleep 60 ;;\n  *) exec {real_bin} \"$@\" ;;\nesac\n",
            pid_file.display()
        ));
    }

    fn fabc_conf(dir: &Path, stub: &Path, timeout_s: f64) -> Value {
        json!({"client_root": dir.to_string_lossy(), "fabc": stub.to_string_lossy(), "publish_timeout_s": timeout_s})
    }

    fn read_pid(path: &Path, wait_for: Duration) -> Option<i32> {
        let deadline = Instant::now() + wait_for;
        while Instant::now() < deadline {
            if let Some(pid) = fs::read_to_string(path).ok().and_then(|t| t.trim().parse::<i32>().ok()) { return Some(pid); }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    fn proc_dead(pid: i32, wait_for: Duration) -> bool {
        let deadline = Instant::now() + wait_for;
        loop {
            let state = fs::read_to_string(format!("/proc/{pid}/stat")).ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) { return true; }
            if Instant::now() >= deadline { return false; }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill9(pid: i32) { let _ = Command::new("kill").args(["-9", &pid.to_string()]).status(); }

    fn run_bounded<T: Send + 'static>(pid_file: &Path, hang_msg: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || { let _ = tx.send(f()); });
        rx.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| {
            if let Some(pid) = read_pid(pid_file, Duration::from_millis(200)) { kill9(pid); }
            panic!("{hang_msg}");
        })
    }

    fn wait_pid_dead(pid_file: &Path, label: &str) -> (i32, bool) {
        let pid = read_pid(pid_file, Duration::from_secs(1)).unwrap_or_else(|| panic!("{label} pid recorded"));
        let dead = proc_dead(pid, Duration::from_secs(1));
        if !dead { kill9(pid); }
        (pid, dead)
    }

    #[test]
    fn publish_via_fabc_does_not_deadlock_on_large_stderr() {
        let tmp = TempDir::new("pub-big-stderr");
        let stub = tmp.path().join("fabc-big-stderr.sh");
        write_exec(&stub, "#!/bin/sh\npython3 -c 'import sys; sys.stderr.write(\"x\" * 131072 + \"\\nSENTINEL_ERR\\n\")'\nexit 1\n");
        let out = publish_via_fabc(&fabc_conf(tmp.path(), &stub, 0.4), &SignedPayload { record: "{}".into(), signature: "sig".into() }, None);
        assert!(!out.sent, "failing stub must not report sent: {out:?}");
        let why = out.why.unwrap_or_default();
        assert_ne!(why, "TimeoutExpired", "stderr >64 KiB must drain concurrently instead of pipe-deadlocking into TimeoutExpired");
        assert!(why.contains("SENTINEL_ERR"), "expected stderr tail sentinel, got: {why:?}");
    }

    #[test]
    fn publish_via_fabc_kills_grandchild_holding_stderr_at_timeout() {
        let tmp = TempDir::new("pub-grandchild");
        let (pid_file, stub) = (tmp.path().join("sleeper.pid"), tmp.path().join("fabc-grandchild.sh"));
        write_exec(&stub, &format!("#!/bin/sh\nsleep 60 &\necho $! > {}\necho early-fail >&2\nexit 1\n", pid_file.display()));
        let conf = fabc_conf(tmp.path(), &stub, 0.25);
        let outcome = run_bounded(&pid_file, "publish_via_fabc hung >2s waiting for grandchild holding stderr open", move || {
            publish_via_fabc(&conf, &SignedPayload { record: "{}".into(), signature: "sig".into() }, None)
        });
        let (pid, dead) = wait_pid_dead(&pid_file, "grandchild");
        assert!(!outcome.sent, "timed-out publish must not report sent: {outcome:?}");
        assert_eq!(outcome.why.as_deref(), Some("TimeoutExpired"), "grandchild holding stderr past deadline must report TimeoutExpired: {outcome:?}");
        assert!(dead, "grandchild {pid} must be killed at publish_timeout_s");
    }

    #[test]
    fn call_fabd_gateway_enforces_timeout_on_stalled_ssh() {
        let tmp = TempDir::new("gw-timeout");
        let (pid_file, ssh_stub) = (tmp.path().join("ssh.pid"), tmp.path().join("ssh"));
        write_stall_stub(&ssh_stub, "fleet-hang-test-gw-sentinel", &pid_file, "/usr/bin/ssh");
        let binding = Binding {
            gateway: Some(json!({
                "host": "fleet-hang-test-gw-sentinel.invalid", "user": "fab",
                "identity": tmp.path().join("id").to_string_lossy(), "known_hosts": tmp.path().join("known").to_string_lossy(),
            })),
            ..Default::default()
        };
        let res = run_bounded(&pid_file, "call_fabd gateway hung >2s past 250ms timeout", move || {
            call_fabd_with_bins(&binding, &json!({"op": "ping"}), Duration::from_millis(250), ssh_stub.as_os_str(), OsStr::new("ssh-keygen"))
        });
        let (pid, dead) = wait_pid_dead(&pid_file, "ssh stub");
        assert!(matches!(res, Err(Transport::Unreachable(_))), "stalled gateway must return Transport::Unreachable, got: {res:?}");
        assert!(dead, "stalled ssh process {pid} must be killed at timeout");
    }

    #[test]
    fn call_fabd_prove_socket_enforces_timeout_on_stalled_ssh_keygen() {
        let tmp = TempDir::new("prove-sentinel");
        let (pid_file, keygen_stub) = (tmp.path().join("keygen.pid"), tmp.path().join("ssh-keygen"));
        write_stall_stub(&keygen_stub, "prove-sentinel", &pid_file, "/usr/bin/ssh-keygen");
        let (id_path, pub_path, sock_path) = (tmp.path().join("id_rsa"), tmp.path().join("id_rsa.pub"), tmp.path().join("fabd.sock"));
        fs::write(&id_path, "not-a-valid-ed25519-key-fixture\n").unwrap();
        fs::write(&pub_path, "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQ test@host\n").unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server = JoinOnDrop(Some(thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                let _: Result<Value, _> = read_frame(&mut stream, MAX_FRAME_BYTES);
                let _ = write_frame(&mut stream, &json!({"ok": true, "domain_id": "test-domain", "challenge": "chal-123"}), MAX_FRAME_BYTES);
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
            }
        })));
        let binding = Binding { socket: Some(sock_path), identity: Some(id_path), ..Default::default() };
        let res = run_bounded(&pid_file, "call_fabd prove_socket hung >2s past 250ms timeout", move || {
            call_fabd_with_bins(&binding, &json!({"op": "ping"}), Duration::from_millis(250), OsStr::new("ssh"), keygen_stub.as_os_str())
        });
        let _ = release_tx.send(());
        drop(server);
        let (pid, dead) = wait_pid_dead(&pid_file, "ssh-keygen stub");
        assert!(matches!(res, Err(Transport::Unreachable(_))), "stalled ssh-keygen must return Transport::Unreachable, got: {res:?}");
        assert!(dead, "stalled ssh-keygen {pid} must be killed at timeout");
    }
}
