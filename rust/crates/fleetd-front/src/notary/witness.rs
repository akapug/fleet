//! Transport: per-call SSH (`SshWitness`) with strict host-key verification and bounded child execution via
//! `fleetd_infra::child::capped`, plus local Unix socket bindings (`SocketWitness`) for socket-only roots. Zero new
//! daemons; `fleetd notary witness-put` reuses the exact same `SshWitness` / `Fabd` client to forward CLIProxyAPI's
//! `{head, box_pk, rows}` stdin payload to `witness.put`.

use super::{fleet_lookup, Lookup};
use fleetd_infra::frame::{read_frame, write_frame, WireFrameError, MAX_FRAME_BYTES};
use fleetd_infra::fs::read_regular;
use fleetd_infra::pyjson::PyJson;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CLIENT_BANNER: &str = "fleetd/notary-witness";
const DEFAULT_SSH_PORT: u16 = 22;
const DEFAULT_WITNESS_LOGIN: &str = "notary-witness";
const DEFAULT_WITNESS_PROJECT: &str = "notary";
const DEFAULT_WITNESS_REPO: &str = "seats";
const DEFAULT_GATEWAY_PORT: u16 = 8724;
const DEFAULT_PUT_TIMEOUT_S: f64 = 30.0;
const STDERR_SNIPPET_CHARS: usize = 300;
const CONFIG_FILES: [&str; 3] = ["fabd-client.json", "witness.json", "client.json"];

pub const WITNESS_PUT_USAGE: &str =
    "usage: fleetd notary witness-put [--client-root DIR] [--timeout SECS]";
pub const WITNESS_SEAT_USAGE: &str =
    "usage: fleetd notary witness-seat SEAT [--log PATH] [--client-root DIR] [--timeout SECS]";
const MAX_WITNESS_SEAT_LINE_BYTES: usize = 16 << 20;
const MAX_WITNESS_SEAT_ROWS_BYTES: usize = 4 << 20;
const MAX_WITNESS_SEAT_ROWS: usize = 4096;
const MAX_WITNESS_SEAT_BATCHES: usize = 8;
const WITNESS_TAIL_HASH_BYTES: usize = 4096;
/// Trailing bytes read by `probe_cold_large_log` before cold-scanning a multi-MiB `notary.jsonl`.
const COLD_TAIL_PROBE_BYTES: u64 = 64 * 1024;
/// Periodic cadence for automatic witnessing of hook-recorded non-proxy seats (`< 2 min` witnessed head target).
pub const NOTARY_WITNESS_EVERY_S: u64 = 60;
/// A standing refusal is said once when it is found, then at most once a day with its count, never
/// once a minute: the same refusal stays the same until the witness moves or the file changes, and
/// one journal line every 60 s for a day is 1,440 lines that say nothing new.
const REFUSED_REPEAT_S: f64 = 86_400.0;

/// Logical refusal codes defined by the standalone `notary-witness` SSH protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WitnessRefusalCode {
    Invalid,
    WitnessRefused,
    WitnessFull,
    WitnessDamaged,
}

impl WitnessRefusalCode {
    pub fn parse(code: &str) -> Option<Self> {
        match code.trim() {
            "INVALID" => Some(Self::Invalid),
            "WITNESS_REFUSED" => Some(Self::WitnessRefused),
            "WITNESS_FULL" => Some(Self::WitnessFull),
            "WITNESS_DAMAGED" => Some(Self::WitnessDamaged),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "INVALID",
            Self::WitnessRefused => "WITNESS_REFUSED",
            Self::WitnessFull => "WITNESS_FULL",
            Self::WitnessDamaged => "WITNESS_DAMAGED",
        }
    }
}

#[derive(Debug)]
pub enum CallError {
    /// No reply in the bound: `Unreachable` whose text says `timed out`.
    TimedOut(String),
    /// Any other unreachable channel.
    Unreachable(String),
    /// Witness logical refusal (`{"ok": false, "code": "...", "msg": "..."}`), formatted as `CODE: msg`.
    Refused(String),
    /// A reply that cannot be shown whole (`witness_every`'s ValueError) or non-JSON stdout.
    Invalid(String),
}

impl CallError {
    /// Structured refusal code when `self` is [`CallError::Refused`] carrying one of the four witness codes.
    pub fn refusal_code(&self) -> Option<WitnessRefusalCode> {
        let CallError::Refused(text) = self else { return None };
        let head = text.split(':').next().unwrap_or("");
        WitnessRefusalCode::parse(head)
    }
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::TimedOut(s) | CallError::Unreachable(s) | CallError::Refused(s) | CallError::Invalid(s) => f.write_str(s),
        }
    }
}

/// A bound fab client: where it calls, the project and repo it asks by, and one call.
pub trait Fabd: Send + Sync {
    /// The gateway or socket the binding goes to, as text (part of what is held's key).
    fn place(&self) -> String;
    fn project(&self) -> String;
    fn repo(&self) -> String;
    /// Optional pinned lowercase hex witness public key (`notary.witness_pk` or client-root `witness_pk`).
    fn pinned_pk(&self) -> Option<&str> {
        None
    }
    fn call(&self, request: &Map<String, Value>, timeout: Duration) -> Result<Value, CallError>;
}

/// How one witness call frames requests and replies over the child's stdio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireFraming {
    /// fabd flat wire: u32-BE length-prefixed JSON `hello` + request -> `ack` + reply.
    FabdFrame,
    /// Standalone JSON-stdio witness: one JSON object on stdin -> one JSON object on stdout.
    JsonStdio,
}

#[derive(Clone, Debug)]
enum SshTarget {
    Ssh {
        ssh_bin: PathBuf,
        hosts: Vec<String>,
        port: u16,
        user: String,
        identity: PathBuf,
        known_hosts: PathBuf,
        host_key_alias: Option<String>,
        remote_command: Vec<String>,
    },
    #[cfg(test)]
    Command {
        program: PathBuf,
        args: Vec<String>,
    },
}

/// Per-call SSH witness client implementing [`Fabd`] with strict SSH options and bounded execution.
#[derive(Clone, Debug)]
pub struct SshWitness {
    target: SshTarget,
    project: String,
    repo: String,
    framing: WireFraming,
    pinned_pk: Option<String>,
}

impl SshWitness {
    /// Testable command seam: runs `program` with `args`, framing requests/replies as JSON over stdin/stdout.
    #[cfg(test)]
    fn with_command(
        program: impl Into<PathBuf>,
        args: Vec<String>,
        project: impl Into<String>,
        repo: impl Into<String>,
    ) -> Self {
        Self {
            target: SshTarget::Command { program: program.into(), args },
            project: project.into(),
            repo: repo.into(),
            framing: WireFraming::JsonStdio,
            pinned_pk: None,
        }
    }

    /// Select the wire framing (`FabdFrame` or `JsonStdio`).
    pub fn with_framing(mut self, framing: WireFraming) -> Self {
        self.framing = framing;
        self
    }

    /// Pin the expected lowercase hex witness public key; mismatched or absent `witness_pk` replies fail closed.
    pub fn with_pinned_pk(mut self, pk: impl Into<String>) -> Self {
        let norm = pk.into().trim().to_ascii_lowercase();
        self.pinned_pk = (!norm.is_empty()).then_some(norm);
        self
    }

    /// Build the strict SSH argv for one host and call timeout (never `StrictHostKeyChecking=no`).
    pub fn ssh_args_for(&self, host: &str, timeout: Duration) -> Option<Vec<String>> {
        let (port, user, identity, known_hosts, host_key_alias, remote_command) = match &self.target {
            SshTarget::Ssh { port, user, identity, known_hosts, host_key_alias, remote_command, .. } => {
                (port, user, identity, known_hosts, host_key_alias, remote_command)
            }
            #[cfg(test)]
            SshTarget::Command { .. } => return None,
        };
        let connect_s = timeout.as_secs().clamp(1, 60).to_string();
        let mut args = vec![
            "-T".to_owned(),
            "-o".to_owned(), "BatchMode=yes".to_owned(),
            "-o".to_owned(), "StrictHostKeyChecking=yes".to_owned(),
            "-o".to_owned(), "IdentitiesOnly=yes".to_owned(),
            "-o".to_owned(), "LogLevel=ERROR".to_owned(),
            "-o".to_owned(), "ControlMaster=no".to_owned(),
            "-o".to_owned(), "ControlPath=none".to_owned(),
            "-o".to_owned(), format!("ConnectTimeout={connect_s}"),
            "-o".to_owned(), format!("UserKnownHostsFile={}", known_hosts.display()),
        ];
        if let Some(alias) = host_key_alias {
            args.push("-o".to_owned());
            args.push(format!("HostKeyAlias={alias}"));
        }
        args.extend([
            "-i".to_owned(), identity.display().to_string(),
            "-p".to_owned(), port.to_string(),
            format!("{user}@{host}"),
        ]);
        args.extend(remote_command.iter().cloned());
        Some(args)
    }

    fn call_once(&self, cmd: &mut Command, request: &Map<String, Value>, timeout: Duration) -> Result<Value, CallError> {
        let stdin_bytes = encode_request(request, self.framing)?;
        let out = fleetd_infra::child::capped(cmd, Some(&stdin_bytes), timeout, MAX_FRAME_BYTES)
            .map_err(|e| CallError::Unreachable(format!("witness spawn failed: {e}")))?;
        if !out.finished() {
            return Err(CallError::TimedOut(format!(
                "witness call timed out after {}ms",
                timeout.as_millis()
            )));
        }
        decode_reply(&out, self.framing)
    }
}

impl Fabd for SshWitness {
    fn place(&self) -> String {
        match &self.target {
            SshTarget::Ssh { hosts, port, user, .. } => {
                format!("ssh://{user}@{}:{port}", hosts.join(","))
            }
            #[cfg(test)]
            SshTarget::Command { program, .. } => format!("cmd:{}", program.display()),
        }
    }

    fn project(&self) -> String {
        self.project.clone()
    }

    fn repo(&self) -> String {
        self.repo.clone()
    }

    fn pinned_pk(&self) -> Option<&str> {
        self.pinned_pk.as_deref()
    }

    fn call(&self, request: &Map<String, Value>, timeout: Duration) -> Result<Value, CallError> {
        if timeout.is_zero() {
            return Err(CallError::TimedOut("witness call timed out after 0ms".into()));
        }
        match &self.target {
            #[cfg(test)]
            SshTarget::Command { program, args } => {
                let mut cmd = Command::new(program);
                cmd.args(args);
                self.call_once(&mut cmd, request, timeout)
            }
            SshTarget::Ssh { ssh_bin, hosts, .. } => {
                let started = Instant::now();
                let mut last_err = None;
                for host in hosts {
                    let left = timeout.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        return Err(last_err.unwrap_or_else(|| {
                            CallError::TimedOut(format!("witness call timed out after {}ms", timeout.as_millis()))
                        }));
                    }
                    let mut cmd = Command::new(ssh_bin);
                    if let Some(args) = self.ssh_args_for(host, left) {
                        cmd.args(args);
                    }
                    match self.call_once(&mut cmd, request, left) {
                        Ok(reply) => return Ok(reply),
                        Err(e @ (CallError::Refused(_) | CallError::Invalid(_))) => return Err(e),
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(last_err.unwrap_or_else(|| CallError::Unreachable("witness names no host".into())))
            }
        }
    }
}

/// Local Unix socket witness client for socket-bound `fabd-client.json` roots.
struct SocketWitness {
    socket: PathBuf,
    identity: Option<PathBuf>,
    project: String,
    repo: String,
    pinned_pk: Option<String>,
}

impl Fabd for SocketWitness {
    fn place(&self) -> String {
        format!("unix:{}", self.socket.display())
    }

    fn project(&self) -> String {
        self.project.clone()
    }

    fn repo(&self) -> String {
        self.repo.clone()
    }

    fn pinned_pk(&self) -> Option<&str> {
        self.pinned_pk.as_deref()
    }

    fn call(&self, request: &Map<String, Value>, timeout: Duration) -> Result<Value, CallError> {
        self.call_with_keygen(request, timeout, std::ffi::OsStr::new("ssh-keygen"))
    }
}

const SOCKET_AUTH_DOMAIN: &str = "fabd-socket/1";
const SSHSIG_MAX_BYTES: usize = 64 << 10;

impl SocketWitness {
    fn call_with_keygen(
        &self,
        request: &Map<String, Value>,
        timeout: Duration,
        ssh_keygen_bin: &std::ffi::OsStr,
    ) -> Result<Value, CallError> {
        if timeout.is_zero() {
            return Err(CallError::TimedOut("witness call timed out after 0ms".into()));
        }
        let mut stream = fleetd_infra::accept::connect(&self.socket)
            .map_err(|e| CallError::Unreachable(format!("connect {}: {e}", self.socket.display())))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let hello = json!({"op": "hello", "proto": 1, "client": CLIENT_BANNER});
        write_frame(&mut stream, &hello, MAX_FRAME_BYTES).map_err(wire_err)?;
        let ack: Value = read_frame(&mut stream, MAX_FRAME_BYTES).map_err(wire_err)?;
        check_hello_ack(&ack)?;
        if let Some(id) = &self.identity {
            let auth = prove_socket_auth(id, &ack, timeout, ssh_keygen_bin)?;
            let mut req = request.clone();
            req.insert("auth".into(), auth);
            write_frame(&mut stream, &req, MAX_FRAME_BYTES).map_err(wire_err)?;
        } else {
            write_frame(&mut stream, request, MAX_FRAME_BYTES).map_err(wire_err)?;
        }
        let reply: Value = read_frame(&mut stream, MAX_FRAME_BYTES).map_err(wire_err)?;
        check_reply_value(reply)
    }
}

/// Prove a local fabd Unix socket identity (`fabd-socket/1` SSHSIG): native ed25519 when the key parses,
/// bounded `ssh-keygen -Y sign` otherwise.
fn prove_socket_auth(
    identity: &Path,
    ack: &Value,
    timeout: Duration,
    ssh_keygen_bin: &std::ffi::OsStr,
) -> Result<Value, CallError> {
    let non_empty = |k: &str| ack.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let domain = non_empty("domain_id").ok_or_else(|| CallError::Unreachable("fabd hello omitted domain_id".into()))?;
    let challenge = non_empty("challenge").ok_or_else(|| CallError::Unreachable("fabd hello omitted challenge".into()))?;
    let pub_path = PathBuf::from(format!("{}.pub", identity.display()));
    let pub_from_file = match read_regular(&pub_path) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes).map_err(|_| CallError::Unreachable("identity.pub is not utf-8".into()))?;
            let parts: Vec<&str> = text.split_whitespace().take(2).collect();
            if parts.len() < 2 {
                return Err(CallError::Unreachable("identity.pub is malformed".into()));
            }
            Some(parts.join(" "))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(CallError::Unreachable(format!("read {}: {e}", pub_path.display()))),
    };
    let (pk, sig) = match fleetd_chat::machinekey::seed_from_path(identity) {
        Ok(Some(seed)) => {
            let pk = pub_from_file.unwrap_or_else(|| {
                fleetd_chat::agreement::openssh_public_key_for_pk(&fleetd_infra::crypto::ed25519_public_key(&seed))
            });
            let sig = fleetd_chat::agreement::sshsig_sign_ed25519(
                &seed,
                SOCKET_AUTH_DOMAIN,
                format!("{domain}\0{challenge}\0{pk}").as_bytes(),
            );
            (pk, sig)
        }
        Ok(None) => return Err(CallError::Unreachable(format!("identity not found: {}", identity.display()))),
        Err(fleetd_chat::error::ChatError::BadKey(_)) => {
            let pk = pub_from_file.ok_or_else(|| CallError::Unreachable("identity.pub missing".into()))?;
            let mut cmd = Command::new(ssh_keygen_bin);
            cmd.args(["-q", "-Y", "sign", "-f"]).arg(identity).args(["-n", SOCKET_AUTH_DOMAIN]);
            let out = fleetd_infra::child::capped(
                &mut cmd,
                Some(format!("{domain}\0{challenge}\0{pk}").as_bytes()),
                timeout,
                SSHSIG_MAX_BYTES,
            )
            .map_err(|e| CallError::Unreachable(format!("ssh-keygen: {e}")))?;
            if !out.finished() {
                return Err(CallError::TimedOut(format!(
                    "ssh-keygen -Y sign timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            if !out.ok() {
                return Err(CallError::Refused(format!(
                    "UNAUTHENTICATED: ssh-keygen -Y sign: rc {}",
                    out.code().unwrap_or(-1)
                )));
            }
            (pk, out.out_text())
        }
        Err(e) => return Err(CallError::Unreachable(e.to_string())),
    };
    Ok(json!({"public_key": pk, "signature": sig}))
}

fn wire_err(e: WireFrameError) -> CallError {
    match &e {
        WireFrameError::Io(io_e) if matches!(io_e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
            CallError::TimedOut(format!("witness timed out: {e}"))
        }
        _ => CallError::Unreachable(e.to_string()),
    }
}

fn format_refusal(doc: &Value) -> String {
    let code = doc
        .get("code")
        .or_else(|| doc.get("error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let detail = doc
        .get("msg")
        .or_else(|| doc.get("detail"))
        .or_else(|| doc.get("why"))
        .or_else(|| doc.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    match (code.is_empty(), detail.is_empty()) {
        (false, false) => format!("{code}: {detail}"),
        (true, false) => detail.to_owned(),
        (false, true) => code.to_owned(),
        (true, true) => "witness refused request".to_owned(),
    }
}

fn check_hello_ack(ack: &Value) -> Result<(), CallError> {
    if ack.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    if ack.get("error").and_then(Value::as_str) == Some("DRAINING") {
        return Err(CallError::Unreachable(format!("fabd draining: {}", format_refusal(ack))));
    }
    Err(CallError::Refused(format_refusal(ack)))
}

fn check_reply_value(reply: Value) -> Result<Value, CallError> {
    if !reply.is_object() {
        return Err(CallError::Invalid("witness reply must be a JSON object".into()));
    }
    match reply.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(reply),
        Some(false) => Err(CallError::Refused(format_refusal(&reply))),
        None => Err(CallError::Invalid("witness reply missing boolean ok".into())),
    }
}

fn encode_request(request: &Map<String, Value>, framing: WireFraming) -> Result<Vec<u8>, CallError> {
    let mut buf = Vec::new();
    match framing {
        WireFraming::FabdFrame => {
            let hello = json!({"op": "hello", "proto": 1, "client": CLIENT_BANNER});
            write_frame(&mut buf, &hello, MAX_FRAME_BYTES).map_err(|e| CallError::Invalid(e.to_string()))?;
            write_frame(&mut buf, request, MAX_FRAME_BYTES).map_err(|e| CallError::Invalid(e.to_string()))?;
        }
        WireFraming::JsonStdio => {
            serde_json::to_writer(&mut buf, request).map_err(|e| CallError::Invalid(e.to_string()))?;
            buf.push(b'\n');
        }
    }
    Ok(buf)
}

fn stderr_snippet(err: &[u8]) -> String {
    let text = String::from_utf8_lossy(err);
    let trimmed = text.trim();
    let mut out: String = trimmed.chars().take(STDERR_SNIPPET_CHARS).collect();
    if trimmed.chars().count() > STDERR_SNIPPET_CHARS {
        out.push_str("...");
    }
    out
}

fn exit_unreachable(out: &fleetd_infra::child::Bounded) -> CallError {
    let code = out.code().map_or_else(|| "signal".to_owned(), |c| c.to_string());
    let detail = stderr_snippet(&out.err);
    if detail.is_empty() {
        CallError::Unreachable(format!("witness exited {code}"))
    } else {
        CallError::Unreachable(format!("witness exited {code}: {detail}"))
    }
}

fn decode_reply(out: &fleetd_infra::child::Bounded, framing: WireFraming) -> Result<Value, CallError> {
    match framing {
        WireFraming::FabdFrame => {
            if !out.out.is_empty() {
                let mut cur = Cursor::new(out.out.as_slice());
                if let Ok(ack) = read_frame::<_, Value>(&mut cur, MAX_FRAME_BYTES) {
                    check_hello_ack(&ack)?;
                    if let Ok(reply) = read_frame::<_, Value>(&mut cur, MAX_FRAME_BYTES) {
                        return check_reply_value(reply);
                    }
                }
            }
            if !out.ok() {
                return Err(exit_unreachable(out));
            }
            Err(CallError::Invalid("witness reply frame unreadable".into()))
        }
        WireFraming::JsonStdio => {
            if !out.ok() {
                return Err(exit_unreachable(out));
            }
            let reply: Value = serde_json::from_slice(&out.out)
                .map_err(|e| CallError::Invalid(format!("witness reply is not valid JSON: {e}")))?;
            check_reply_value(reply)
        }
    }
}

fn valid_host(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=253).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'-'))
}

fn valid_user(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len())
        && !s.starts_with('-')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn expand_tilde(raw: &str) -> String {
    match raw.strip_prefix("~/") {
        Some(rest) => std::env::var("HOME").map_or_else(|_| raw.to_owned(), |h| format!("{h}/{rest}")),
        None => raw.to_owned(),
    }
}

fn resolve_path(root: &Path, raw: &str) -> Result<PathBuf, String> {
    let expanded = expand_tilde(raw.trim());
    if expanded.is_empty() || expanded.starts_with('-') {
        return Err(format!("invalid path {raw:?}"));
    }
    let p = PathBuf::from(&expanded);
    Ok(if p.is_absolute() { p } else { root.join(p) })
}

fn config_file_in(root: &Path) -> Option<PathBuf> {
    if root.as_os_str().is_empty() {
        return None;
    }
    CONFIG_FILES.iter().map(|name| root.join(name)).find(|p| p.is_file())
}

fn client_file_pinned_pk(root: &Path, fallback_root: Option<&Path>) -> Result<Option<String>, String> {
    let Some(conf_path) = config_file_in(root).or_else(|| fallback_root.and_then(config_file_in)) else {
        return Ok(None);
    };
    let raw = read_regular(&conf_path).map_err(|e| format!("{}: {e}", conf_path.display()))?;
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", conf_path.display()))?;
    let Some(obj) = doc.as_object() else {
        return Ok(None);
    };
    let raw_pk = obj
        .get("gateway")
        .and_then(Value::as_object)
        .and_then(|g| g.get("witness_pk"))
        .or_else(|| obj.get("witness_pk"));
    match raw_pk {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => normalize_pinned_pk(s, "witness_pk").map(Some),
        Some(other) => Err(format!("{} witness_pk must be even-length hex, it reads {other}", conf_path.display())),
    }
}

fn inferred_global_dir(root: &Path) -> Option<PathBuf> {
    for ancestor in root.ancestors() {
        if ancestor.file_name().and_then(|n| n.to_str()) == Some("_global") && ancestor.is_dir() {
            return Some(ancestor.to_path_buf());
        }
    }
    if let Ok(fh) = std::env::var("FLEET_HOME") {
        if !fh.trim().is_empty() {
            let g = PathBuf::from(fh).join("_global");
            if g.is_dir() {
                return Some(g);
            }
        }
    }
    if root.as_os_str().is_empty() {
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                let g = PathBuf::from(home).join(".fleet").join("_global");
                if g.is_dir() {
                    return Some(g);
                }
            }
        }
    }
    None
}

struct WitnessDefaults {
    host: Option<String>,
    port: u16,
    login: String,
    identity: Option<String>,
    known_hosts: Option<String>,
    pinned_pk: Option<String>,
    project: String,
    repo: String,
    client_root: Option<PathBuf>,
    fleet_home: PathBuf,
}

fn normalize_pinned_pk(raw: &str, label: &str) -> Result<String, String> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() || !norm.len().is_multiple_of(2) || !norm.bytes().all(|b| b.is_ascii_hexdigit()) {
        let held: String = raw.trim().chars().take(160).collect();
        return Err(format!("{label} must be even-length hex, it reads {held:?}"));
    }
    Ok(norm)
}

fn read_witness_defaults(root: &Path, setting: Option<&Lookup>) -> WitnessDefaults {
    let inferred = inferred_global_dir(root);
    let owned = if setting.is_none() {
        inferred.as_deref().map(fleet_lookup)
    } else {
        None
    };
    let lookup = setting.or(owned.as_deref());
    let fleet_home = inferred
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(|| std::env::var("FLEET_HOME").ok().filter(|s| !s.is_empty()).map(PathBuf::from))
        .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".fleet")))
        .unwrap_or_default();
    let get = |k: &str| lookup.and_then(|f| f(k)).or_else(|| super::catalog().default_of(k).cloned());
    let text = |k: &str| {
        get(k)
            .and_then(|v| v.as_str().map(str::to_owned))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let port = get("notary.witness_port")
        .and_then(|v| fleetd_store::settings::val::as_i64(&v))
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_SSH_PORT);
    let login = text("notary.witness_login").unwrap_or_else(|| DEFAULT_WITNESS_LOGIN.to_owned());
    let expand_opt = |k: &str| text(k).map(|s| super::expand(&s, &fleet_home));
    let client_root = lookup
        .and_then(|f| f("notary.witness_client_root"))
        .and_then(|v| v.as_str().map(str::to_owned))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(super::expand(&s, &fleet_home)));
    WitnessDefaults {
        host: text("notary.witness_host"),
        port,
        login,
        identity: expand_opt("notary.witness_identity"),
        known_hosts: expand_opt("notary.witness_known_hosts"),
        pinned_pk: text("notary.witness_pk"),
        project: DEFAULT_WITNESS_PROJECT.to_owned(),
        repo: DEFAULT_WITNESS_REPO.to_owned(),
        client_root,
        fleet_home,
    }
}

fn default_root_file(root: &Path, names: &[&str]) -> Option<PathBuf> {
    if root.as_os_str().is_empty() {
        return None;
    }
    names.iter().map(|n| root.join(n)).find(|p| p.is_file())
}

fn build_ssh_from_settings(root: &Path, defaults: &WitnessDefaults) -> Result<SshWitness, String> {
    let host = defaults
        .host
        .as_deref()
        .filter(|h| valid_host(h))
        .ok_or_else(|| "notary.witness_host names no valid SSH host".to_owned())?
        .to_owned();
    if !valid_user(&defaults.login) {
        return Err(format!("notary.witness_login {:?} is not a valid SSH login", defaults.login));
    }
    let fallback_root = defaults.client_root.as_deref().filter(|p| !p.as_os_str().is_empty());
    let resolve_base = if !root.as_os_str().is_empty() { root } else { fallback_root.unwrap_or(root) };
    let find_default = |names: &[&str]| {
        default_root_file(root, names)
            .or_else(|| fallback_root.and_then(|r| default_root_file(r, names)))
    };
    let identity = match defaults.identity.as_deref() {
        Some(p) => resolve_path(resolve_base, p).map_err(|e| format!("notary.witness_identity: {e}"))?,
        None => find_default(&["id_ed25519", "identity"])
            .ok_or_else(|| "notary.witness_identity is not set and client root has no id_ed25519/identity".to_owned())?,
    };
    let known_hosts = match defaults.known_hosts.as_deref() {
        Some(p) => resolve_path(resolve_base, p).map_err(|e| format!("notary.witness_known_hosts: {e}"))?,
        None => find_default(&["known_hosts"])
            .ok_or_else(|| "notary.witness_known_hosts is not set and client root has no known_hosts (strict host checking required)".to_owned())?,
    };
    let pinned_pk = match defaults.pinned_pk.as_deref() {
        Some(pk) => Some(normalize_pinned_pk(pk, "notary.witness_pk")?),
        None => client_file_pinned_pk(root, fallback_root)?,
    };
    let mut witness = SshWitness {
        target: SshTarget::Ssh {
            ssh_bin: PathBuf::from("ssh"),
            hosts: vec![host],
            port: defaults.port,
            user: defaults.login.clone(),
            identity,
            known_hosts,
            host_key_alias: None,
            remote_command: Vec::new(),
        },
        project: defaults.project.clone(),
        repo: defaults.repo.clone(),
        framing: WireFraming::JsonStdio,
        pinned_pk: None,
    }
    .with_framing(WireFraming::JsonStdio);
    if let Some(pk) = pinned_pk {
        witness = witness.with_pinned_pk(pk);
    }
    Ok(witness)
}

fn resolve_fabd_place(root: &Path, setting: Option<&Lookup>) -> Result<(String, u16), String> {
    let owned = if setting.is_none() {
        inferred_global_dir(root).map(|g| fleet_lookup(&g))
    } else {
        None
    };
    let lookup = setting.or(owned.as_deref());
    let text = |k: &str| {
        lookup
            .and_then(|f| f(k))
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.trim().is_empty())
    };
    let host = text("fabd_node.front_host").or_else(|| text("fabd_node.host")).ok_or_else(|| {
        "gateway has fabd_place=true, but neither fabd_node.front_host nor fabd_node.host is set".to_owned()
    })?;
    if !valid_host(&host) {
        return Err(format!("fabd_place host {host:?} is not a valid SSH host"));
    }
    let port = lookup
        .and_then(|f| f("fabd_node.gateway_port"))
        .and_then(|v| fleetd_store::settings::val::as_i64(&v))
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_GATEWAY_PORT);
    Ok((host, port))
}

fn trimmed_str<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn parse_ssh_witness(
    root: &Path,
    conf_path: &Path,
    doc: &Value,
    door: &Value,
    setting: Option<&Lookup>,
    defaults: &WitnessDefaults,
) -> Result<SshWitness, String> {
    let mut hosts: Vec<String> = door
        .get("hosts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|h| valid_host(h))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if hosts.is_empty() {
        if let Some(h) = trimmed_str(door, "host") {
            if !valid_host(h) {
                return Err(format!("{} names invalid SSH host {h:?}", conf_path.display()));
            }
            hosts.push(h.to_owned());
        }
    }
    let mut default_port = defaults.port;
    if hosts.is_empty() && door.get("fabd_place").and_then(Value::as_bool) == Some(true) {
        let (h, p) = resolve_fabd_place(root, setting)?;
        hosts.push(h);
        default_port = p;
    }
    if hosts.is_empty() {
        if let Some(h) = defaults.host.as_deref().filter(|h| valid_host(h)) {
            hosts.push(h.to_owned());
        }
    }
    if hosts.is_empty() {
        return Err(format!("{} gateway names no valid host", conf_path.display()));
    }
    let port = match door.get("port") {
        None | Some(Value::Null) => default_port,
        Some(v) => v
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("{} names invalid SSH port", conf_path.display()))?,
    };
    let user = trimmed_str(door, "login")
        .or_else(|| trimmed_str(door, "user"))
        .unwrap_or(defaults.login.as_str());
    if !valid_user(user) {
        return Err(format!("{} names no valid SSH login/user", conf_path.display()));
    }
    let user = user.to_owned();
    let raw_id = trimmed_str(door, "identity")
        .or_else(|| trimmed_str(door, "key"))
        .map(|s| super::expand(s, &defaults.fleet_home))
        .or_else(|| defaults.identity.clone());
    let identity = match raw_id {
        Some(raw) => resolve_path(root, &raw)
            .map_err(|e| format!("{} identity: {e}", conf_path.display()))?,
        None => default_root_file(root, &["id_ed25519", "identity"])
            .ok_or_else(|| format!("{} names no SSH identity key", conf_path.display()))?,
    };
    let raw_kh = trimmed_str(door, "known_hosts")
        .map(|s| super::expand(s, &defaults.fleet_home))
        .or_else(|| defaults.known_hosts.clone());
    let known_hosts = match raw_kh {
        Some(raw) => resolve_path(root, &raw)
            .map_err(|e| format!("{} known_hosts: {e}", conf_path.display()))?,
        None => default_root_file(root, &["known_hosts"])
            .ok_or_else(|| format!("{} names no known_hosts file (strict host checking required)", conf_path.display()))?,
    };
    let host_key_alias = match trimmed_str(door, "host_key_alias") {
        Some(a) if valid_host(a) => Some(a.to_owned()),
        Some(a) => return Err(format!("{} names invalid host_key_alias {a:?}", conf_path.display())),
        None => None,
    };
    let remote_command: Vec<String> = match door.get("command").or_else(|| doc.get("command")) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        Some(Value::String(s)) if !s.trim().is_empty() => vec![s.clone()],
        _ => Vec::new(),
    };
    let framing = match trimmed_str(door, "framing").or_else(|| trimmed_str(doc, "framing")) {
        Some("fabd") => WireFraming::FabdFrame,
        _ => WireFraming::JsonStdio,
    };
    let project = trimmed_str(doc, "project").unwrap_or(defaults.project.as_str()).to_owned();
    let repo = trimmed_str(doc, "repo").unwrap_or(defaults.repo.as_str()).to_owned();
    let pinned_pk = match defaults.pinned_pk.as_deref() {
        Some(pk) => Some(normalize_pinned_pk(pk, "notary.witness_pk")?),
        None => trimmed_str(door, "witness_pk")
            .or_else(|| trimmed_str(doc, "witness_pk"))
            .map(|pk| normalize_pinned_pk(pk, "witness_pk"))
            .transpose()?,
    };
    let mut witness = SshWitness {
        target: SshTarget::Ssh {
            ssh_bin: PathBuf::from("ssh"),
            hosts,
            port,
            user,
            identity,
            known_hosts,
            host_key_alias,
            remote_command,
        },
        project,
        repo,
        framing: WireFraming::JsonStdio,
        pinned_pk: None,
    }
    .with_framing(framing);
    if let Some(pk) = pinned_pk {
        witness = witness.with_pinned_pk(pk);
    }
    Ok(witness)
}

/// Bind a client root (`fabd-client.json`, `witness.json`, or `client.json`) or settings-configured SSH witness.
pub fn bind(root: &Path) -> Result<Box<dyn Fabd>, String> {
    bind_with_lookup(root, None)
}

/// Bind a client root, resolving `notary.witness_*` settings and `gateway.fabd_place` against `setting`.
/// When `notary.witness_host` is explicitly non-empty in settings, it takes precedence over any legacy
/// `fabd-client.json` / `witness.json` / `client.json` in `root`.
pub fn bind_with_lookup(root: &Path, setting: Option<&Lookup>) -> Result<Box<dyn Fabd>, String> {
    let defaults = read_witness_defaults(root, setting);
    if defaults.host.is_some() {
        return Ok(Box::new(build_ssh_from_settings(root, &defaults)?));
    }
    let Some(conf_path) = config_file_in(root) else {
        return Err(format!("{} has no fabd-client.json, witness.json, or client.json", root.display()));
    };
    let raw = read_regular(&conf_path).map_err(|e| format!("{}: {e}", conf_path.display()))?;
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", conf_path.display()))?;
    if !doc.is_object() {
        return Err(format!("{}: expected a JSON object", conf_path.display()));
    }
    if let Some(gateway) = doc.get("gateway").filter(|v| v.is_object()) {
        return Ok(Box::new(parse_ssh_witness(root, &conf_path, &doc, gateway, setting, &defaults)?));
    }
    if doc.get("host").is_some()
        || doc.get("hosts").is_some()
        || doc.get("fabd_place").and_then(Value::as_bool) == Some(true)
    {
        return Ok(Box::new(parse_ssh_witness(root, &conf_path, &doc, &doc, setting, &defaults)?));
    }
    if let Some(sock) = doc.get("socket").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let socket = PathBuf::from(expand_tilde(sock));
        let identity = doc
            .get("identity")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|rel| resolve_path(root, rel))
            .transpose()
            .map_err(|e| format!("{} identity: {e}", conf_path.display()))?;
        let project = trimmed_str(&doc, "project").unwrap_or(defaults.project.as_str()).to_owned();
        let repo = trimmed_str(&doc, "repo").unwrap_or(defaults.repo.as_str()).to_owned();
        let pinned_pk = match defaults.pinned_pk.as_deref() {
            Some(pk) => Some(normalize_pinned_pk(pk, "notary.witness_pk")?),
            None => trimmed_str(&doc, "witness_pk")
                .map(|pk| normalize_pinned_pk(pk, "witness_pk"))
                .transpose()?,
        };
        return Ok(Box::new(SocketWitness { socket, identity, project, repo, pinned_pk }));
    }
    Err(format!("{} binds no witness target (gateway, host, or socket)", conf_path.display()))
}

/// Forward one CLIProxyAPI `{head, box_pk?, rows}` payload to `fabd` as `op: "witness.put"`.
/// Uses the strict allowlist expected by `notary-witness`: `op`, `project`, `repo`, `log`, `head`, `rows`,
/// and optional `box_pk` (omitted when absent/empty on subsequent puts).
pub fn witness_put_with(fabd: &dyn Fabd, stdin: &[u8], timeout: Duration) -> Result<Value, String> {
    if stdin.len() > MAX_FRAME_BYTES {
        return Err(format!("witness-put stdin exceeds max frame size ({MAX_FRAME_BYTES} bytes)"));
    }
    let doc: Value = serde_json::from_slice(stdin)
        .map_err(|e| format!("witness-put stdin is not valid JSON: {e}"))?;
    let input = doc
        .as_object()
        .ok_or_else(|| "witness-put stdin must be a JSON object".to_owned())?;
    let head = input
        .get("head")
        .filter(|v| v.is_object())
        .ok_or_else(|| "witness-put stdin requires object head".to_owned())?;
    let log = head
        .get("log")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "witness-put stdin requires object head.log".to_owned())?
        .to_owned();
    let rows = input
        .get("rows")
        .filter(|v| v.is_array())
        .ok_or_else(|| "witness-put stdin requires array rows".to_owned())?;
    let mut req = Map::new();
    req.insert("op".into(), Value::String("witness.put".into()));
    let project = fabd.project();
    let project = if project.is_empty() {
        trimmed_str(&doc, "project").unwrap_or(DEFAULT_WITNESS_PROJECT).to_owned()
    } else {
        project
    };
    let repo = fabd.repo();
    let repo = if repo.is_empty() {
        trimmed_str(&doc, "repo").unwrap_or(DEFAULT_WITNESS_REPO).to_owned()
    } else {
        repo
    };
    req.insert("project".into(), Value::String(project));
    req.insert("repo".into(), Value::String(repo));
    req.insert("log".into(), Value::String(log));
    req.insert("head".into(), head.clone());
    req.insert("rows".into(), rows.clone());
    if let Some(pk) = input.get("box_pk").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        req.insert("box_pk".into(), Value::String(pk.to_owned()));
    }
    fabd.call(&req, timeout).map_err(|e| format_call_error(&e))
}

fn format_call_error(err: &CallError) -> String {
    match err.refusal_code() {
        Some(code) => {
            let text = err.to_string();
            if text.starts_with(code.as_str()) {
                text
            } else {
                format!("{}: {text}", code.as_str())
            }
        }
        None => err.to_string(),
    }
}

/// CLI handler for `fleetd notary witness-put [--client-root DIR] [--timeout SECS]`.
/// Returns `(exit_code, stdout, stderr)`.
pub fn witness_put_cli(args: &[String], stdin: &[u8]) -> (i32, String, String) {
    let mut client_root: Option<String> = None;
    let mut timeout_s: f64 = DEFAULT_PUT_TIMEOUT_S;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return (0, format!("{WITNESS_PUT_USAGE}\n"), String::new()),
            "--client-root" => match args.get(i + 1) {
                Some(v) if !v.is_empty() => {
                    client_root = Some(v.clone());
                    i += 2;
                }
                _ => return (2, String::new(), format!("notary witness-put: --client-root needs a value\n{WITNESS_PUT_USAGE}\n")),
            },
            w if w.starts_with("--client-root=") => {
                let v = &w["--client-root=".len()..];
                if v.is_empty() {
                    return (2, String::new(), format!("notary witness-put: --client-root needs a value\n{WITNESS_PUT_USAGE}\n"));
                }
                client_root = Some(v.to_owned());
                i += 1;
            }
            "--timeout" => match args.get(i + 1).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite() && *v > 0.0) {
                Some(v) => {
                    timeout_s = v;
                    i += 2;
                }
                None => return (2, String::new(), format!("notary witness-put: --timeout needs a positive number\n{WITNESS_PUT_USAGE}\n")),
            },
            w if w.starts_with("--timeout=") => match w["--timeout=".len()..].parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0) {
                Some(v) => {
                    timeout_s = v;
                    i += 1;
                }
                None => return (2, String::new(), format!("notary witness-put: --timeout needs a positive number\n{WITNESS_PUT_USAGE}\n")),
            },
            other => {
                return (2, String::new(), format!("notary witness-put: unknown argument {other:?}\n{WITNESS_PUT_USAGE}\n"));
            }
        }
    }
    let root = client_root
        .or_else(|| std::env::var("NOTARY_WITNESS_CLIENT_ROOT").ok().filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("FABD_CLIENT_ROOT").ok().filter(|s| !s.is_empty()));
    let root_path = root.as_deref().map(Path::new).unwrap_or_else(|| Path::new(""));
    let fabd = match bind(root_path) {
        Ok(f) => f,
        Err(why) => {
            if root.is_none() {
                return (2, String::new(), format!("notary witness-put: missing --client-root (or notary.witness_host): {why}\n{WITNESS_PUT_USAGE}\n"));
            }
            return (1, String::new(), format!("notary witness-put: {why}\n"));
        }
    };
    let timeout = fleetd_infra::time::safe_duration_secs(timeout_s);
    match witness_put_with(&*fabd, stdin, timeout) {
        Ok(reply) => match serde_json::to_string(&reply) {
            Ok(line) => (0, format!("{line}\n"), String::new()),
            Err(e) => (1, String::new(), format!("notary witness-put: encode reply: {e}\n")),
        },
        Err(why) => (1, String::new(), format!("notary witness-put: {why}\n")),
    }
}

fn check_reply_pinned_pk(fabd: &dyn Fabd, reply: &Value) -> Result<(), String> {
    if let Some(expected) = fabd.pinned_pk() {
        if let Some(got) = reply.get("witness_pk").and_then(Value::as_str) {
            if got.trim().to_ascii_lowercase() != expected {
                return Err("witness_pk does not match pinned notary.witness_pk".into());
            }
        }
    }
    Ok(())
}

/// Ask the witness for its latest kept sequence number for `log_id` without pulling stored rows.
fn query_witness_latest(
    fabd: &dyn Fabd,
    log_id: &str,
    after_seq: i64,
    timeout: Duration,
) -> Result<Option<i64>, String> {
    let project = fabd.project();
    let project = if project.is_empty() { DEFAULT_WITNESS_PROJECT } else { project.as_str() };
    let repo = fabd.repo();
    let repo = if repo.is_empty() { DEFAULT_WITNESS_REPO } else { repo.as_str() };
    let mut req = Map::new();
    req.insert("op".into(), Value::String("witness.heads".into()));
    req.insert("project".into(), Value::String(project.into()));
    req.insert("repo".into(), Value::String(repo.into()));
    req.insert("log".into(), Value::String(log_id.into()));
    req.insert("after".into(), Value::from(after_seq));
    let reply = fabd.call(&req, timeout).map_err(|e| format_call_error(&e))?;
    check_reply_pinned_pk(fabd, &reply)?;
    Ok(count(reply.get("latest")))
}

struct ScannedEntry {
    seq: i64,
    start_offset: u64,
    len_bytes: usize,
    row: Value,
}

struct ScannedLog {
    ino: u64,
    scanned_end: u64,
    log_id: String,
    box_pk: String,
    genesis: Option<(usize, Value)>,
    heads: BTreeMap<i64, Value>,
    entries: Vec<ScannedEntry>,
    latest_entry_seq: i64,
    latest_head_seq: Option<i64>,
}

enum DeltaRead {
    Scanned,
    NeedsCold,
}

fn file_ino(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

fn open_regular_notary_log(log_path: &Path) -> Result<(std::fs::File, u64, u64), String> {
    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    let file = fleetd_infra::fs::open_no_follow(log_path, &mut open_opts, false)
        .map_err(|e| format!("{}: {e}", log_path.display()))?;
    let meta = file.metadata().map_err(|e| format!("{}: {e}", log_path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: notary log is not a regular file", log_path.display()));
    }
    Ok((file, file_ino(&meta), meta.len()))
}

fn read_tail_sha256(file: &mut std::fs::File, end_offset: u64) -> std::io::Result<[u8; 32]> {
    use std::io::{Read, Seek, SeekFrom};

    let tail_len = usize::try_from(end_offset.min(WITNESS_TAIL_HASH_BYTES as u64))
        .unwrap_or(WITNESS_TAIL_HASH_BYTES);
    let start = end_offset.saturating_sub(tail_len as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = [0u8; WITNESS_TAIL_HASH_BYTES];
    file.read_exact(&mut buf[..tail_len])?;
    Ok(fleetd_infra::crypto::sha256(&[&buf[..tail_len]]))
}

fn scan_delta_lines(
    reader: &mut std::io::BufReader<std::fs::File>,
    log_path: &Path,
    start_offset: u64,
    scan: &mut ScannedLog,
) -> Result<DeltaRead, String> {
    use std::io::BufRead;

    let mut buf = Vec::new();
    let mut pos = start_offset;
    loop {
        buf.clear();
        let row_start = pos;
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("{}: {e}", log_path.display()))?;
        if n == 0 {
            break;
        }
        pos = pos.saturating_add(n as u64);
        if buf.len() > MAX_WITNESS_SEAT_LINE_BYTES {
            return Err(format!("{}: notary log line exceeds size limit", log_path.display()));
        }
        if !buf.ends_with(b"\n") {
            return Err(format!("{}: notary log ends with an incomplete line", log_path.display()));
        }
        let text = std::str::from_utf8(&buf)
            .map_err(|_| format!("{}: notary log contains non-UTF-8 bytes", log_path.display()))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("{}: malformed JSON row: {e}", log_path.display()))?;
        match row.get("k").and_then(Value::as_str) {
            Some("g") => return Ok(DeltaRead::NeedsCold),
            Some("h") if row.get("log").and_then(Value::as_str) == Some(scan.log_id.as_str()) => {
                if let Some(seq) = count(row.get("seq")) {
                    scan.latest_head_seq = Some(scan.latest_head_seq.map_or(seq, |prev| prev.max(seq)));
                    scan.heads.insert(seq, row);
                }
            }
            Some("e") => {
                let seq = count(row.get("seq"))
                    .ok_or_else(|| format!("{}: entry row missing integer seq", log_path.display()))?;
                scan.latest_entry_seq = scan.latest_entry_seq.max(seq);
                scan.entries.push(ScannedEntry {
                    seq,
                    start_offset: row_start,
                    len_bytes: n,
                    row,
                });
            }
            _ => {}
        }
    }
    scan.scanned_end = pos;
    Ok(DeltaRead::Scanned)
}

struct LargeLogProbe {
    ino: u64,
    len: u64,
    log_id: String,
    box_pk: String,
    latest_entry_seq: Option<i64>,
    latest_head_seq: Option<i64>,
    saw_genesis_in_tail: bool,
}

/// Read only line 1 (genesis `log_id` + `box_pk`) and the trailing `COLD_TAIL_PROBE_BYTES` of a
/// multi-MiB `notary.jsonl` so `SeatWitnessLoop::process_seat_cold` can query `witness.heads`
/// before reading 50-100+ MiB from byte 0 (preventing full-file rescans on unreachable witnesses
/// or already-witnessed logs after restart).
fn probe_cold_large_log(log_path: &Path) -> Result<Option<(std::fs::File, LargeLogProbe)>, String> {
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

    let (file, ino, len) = open_regular_notary_log(log_path)?;
    if len == 0 {
        return Ok(None);
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let (log_id, box_pk) = loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("{}: {e}", log_path.display()))?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() > MAX_WITNESS_SEAT_LINE_BYTES {
            return Err(format!("{}: notary log line exceeds size limit", log_path.display()));
        }
        if !buf.ends_with(b"\n") {
            return Err(format!("{}: notary log ends with an incomplete line", log_path.display()));
        }
        let text = std::str::from_utf8(&buf)
            .map_err(|_| format!("{}: notary log contains non-UTF-8 bytes", log_path.display()))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("{}: malformed JSON row: {e}", log_path.display()))?;
        if row.get("k").and_then(Value::as_str) != Some("g") {
            return Err(format!("{}: notary log does not open with genesis row", log_path.display()));
        }
        let lid = row
            .get("log")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{}: genesis row missing log id", log_path.display()))?
            .to_owned();
        let pk = row
            .get("pk")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{}: genesis row missing box pk", log_path.display()))?
            .to_owned();
        break (lid, pk);
    };

    let mut file = reader.into_inner();
    let tail_start = len.saturating_sub(COLD_TAIL_PROBE_BYTES);
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("{}: {e}", log_path.display()))?;
    let mut tail_buf = Vec::with_capacity((len - tail_start) as usize);
    file.by_ref()
        .take(len - tail_start)
        .read_to_end(&mut tail_buf)
        .map_err(|e| format!("{}: {e}", log_path.display()))?;
    if !tail_buf.ends_with(b"\n") {
        return Err(format!("{}: notary log ends with an incomplete line", log_path.display()));
    }
    let slice = if tail_start > 0 {
        match tail_buf.iter().position(|&b| b == b'\n') {
            Some(i) => &tail_buf[i + 1..],
            None => &[],
        }
    } else {
        tail_buf.as_slice()
    };
    let mut latest_entry_seq: Option<i64> = None;
    let mut latest_head_seq: Option<i64> = None;
    let mut saw_genesis_in_tail = false;
    for raw_line in slice.split(|&b| b == b'\n') {
        if raw_line.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(raw_line)
            .map_err(|_| format!("{}: notary log contains non-UTF-8 bytes", log_path.display()))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("{}: malformed JSON row: {e}", log_path.display()))?;
        match row.get("k").and_then(Value::as_str) {
            Some("g") if tail_start > 0 => saw_genesis_in_tail = true,
            Some("h") if row.get("log").and_then(Value::as_str) == Some(log_id.as_str()) => {
                if let Some(seq) = count(row.get("seq")) {
                    latest_head_seq = Some(latest_head_seq.map_or(seq, |prev| prev.max(seq)));
                }
            }
            Some("e") => {
                let seq = count(row.get("seq"))
                    .ok_or_else(|| format!("{}: entry row missing integer seq", log_path.display()))?;
                latest_entry_seq = Some(latest_entry_seq.map_or(seq, |prev| prev.max(seq)));
            }
            _ => {}
        }
    }
    Ok(Some((
        file,
        LargeLogProbe {
            ino,
            len,
            log_id,
            box_pk,
            latest_entry_seq,
            latest_head_seq,
            saw_genesis_in_tail,
        },
    )))
}

fn scan_cold_log(log_path: &Path) -> Result<Option<(std::fs::File, ScannedLog)>, String> {
    use std::io::{BufRead, BufReader};

    let (file, ino, len) = open_regular_notary_log(log_path)?;
    if len == 0 {
        return Ok(None);
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut pos: u64 = 0;
    let mut genesis: Option<(usize, Value)> = None;
    let mut log_id: Option<String> = None;
    let mut box_pk: Option<String> = None;
    let mut heads: BTreeMap<i64, Value> = BTreeMap::new();
    let mut entries: Vec<ScannedEntry> = Vec::new();
    let mut latest_entry_seq: i64 = 0;
    let mut latest_head_seq: Option<i64> = None;

    loop {
        buf.clear();
        let row_start = pos;
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("{}: {e}", log_path.display()))?;
        if n == 0 {
            break;
        }
        pos = pos.saturating_add(n as u64);
        if buf.len() > MAX_WITNESS_SEAT_LINE_BYTES {
            return Err(format!("{}: notary log line exceeds size limit", log_path.display()));
        }
        if !buf.ends_with(b"\n") {
            return Err(format!("{}: notary log ends with an incomplete line", log_path.display()));
        }
        let text = std::str::from_utf8(&buf)
            .map_err(|_| format!("{}: notary log contains non-UTF-8 bytes", log_path.display()))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("{}: malformed JSON row: {e}", log_path.display()))?;
        let kind = row.get("k").and_then(Value::as_str);
        if genesis.is_none() {
            if kind != Some("g") {
                return Err(format!("{}: notary log does not open with genesis row", log_path.display()));
            }
            let lid = row
                .get("log")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("{}: genesis row missing log id", log_path.display()))?
                .to_owned();
            let pk = row
                .get("pk")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("{}: genesis row missing box pk", log_path.display()))?
                .to_owned();
            log_id = Some(lid);
            box_pk = Some(pk);
            genesis = Some((n, row));
            continue;
        }
        match kind {
            Some("h") if row.get("log").and_then(Value::as_str) == log_id.as_deref() => {
                if let Some(seq) = count(row.get("seq")) {
                    latest_head_seq = Some(latest_head_seq.map_or(seq, |prev| prev.max(seq)));
                    heads.insert(seq, row);
                }
            }
            Some("e") => {
                let seq = count(row.get("seq"))
                    .ok_or_else(|| format!("{}: entry row missing integer seq", log_path.display()))?;
                latest_entry_seq = latest_entry_seq.max(seq);
                entries.push(ScannedEntry {
                    seq,
                    start_offset: row_start,
                    len_bytes: n,
                    row,
                });
            }
            _ => {}
        }
    }
    let Some(genesis) = genesis else {
        return Ok(None);
    };
    let file = reader.into_inner();
    Ok(Some((
        file,
        ScannedLog {
            ino,
            scanned_end: pos,
            log_id: log_id.unwrap_or_default(),
            box_pk: box_pk.unwrap_or_default(),
            genesis: Some(genesis),
            heads,
            entries,
            latest_entry_seq,
            latest_head_seq,
        },
    )))
}

fn entries_contiguous_after(entries: &[ScannedEntry], after_seq: i64) -> bool {
    let Some(mut expected) = after_seq.checked_add(1) else {
        return false;
    };
    for entry in entries {
        if entry.seq != expected {
            return false;
        }
        let Some(next) = expected.checked_add(1) else {
            return false;
        };
        expected = next;
    }
    true
}

fn try_scan_warm_log(
    log_path: &Path,
    cursor: &WitnessCursor,
) -> Result<Option<(std::fs::File, ScannedLog)>, String> {
    use std::io::{BufReader, Seek, SeekFrom};

    if cursor.offset == 0 {
        return Ok(None);
    }
    let (mut file, ino, len) = open_regular_notary_log(log_path)?;
    if ino != cursor.ino || len < cursor.offset {
        return Ok(None);
    }
    let Ok(actual_tail) = read_tail_sha256(&mut file, cursor.offset) else {
        return Ok(None);
    };
    if actual_tail != cursor.tail_sha256 {
        return Ok(None);
    }
    if file.seek(SeekFrom::Start(cursor.offset)).is_err() {
        return Ok(None);
    }
    let mut scan = ScannedLog {
        ino,
        scanned_end: cursor.offset,
        log_id: cursor.log_id.clone(),
        box_pk: cursor.box_pk.clone(),
        genesis: None,
        heads: BTreeMap::new(),
        entries: Vec::new(),
        latest_entry_seq: cursor.witnessed_seq,
        latest_head_seq: cursor.latest_head_seq.map(|h| h.min(cursor.witnessed_seq)),
    };
    let mut reader = BufReader::new(file);
    match scan_delta_lines(&mut reader, log_path, cursor.offset, &mut scan)? {
        DeltaRead::NeedsCold => return Ok(None),
        DeltaRead::Scanned => {}
    }
    if !scan.entries.is_empty() && !entries_contiguous_after(&scan.entries, cursor.witnessed_seq) {
        return Ok(None);
    }
    Ok(Some((reader.into_inner(), scan)))
}

fn extend_scan_after_sign(log_path: &Path, scan: &mut ScannedLog) -> Result<Option<std::fs::File>, String> {
    use std::io::{BufReader, Seek, SeekFrom};

    let (mut file, ino, len) = open_regular_notary_log(log_path)?;
    if ino != scan.ino || len < scan.scanned_end {
        return Ok(None);
    }
    if file.seek(SeekFrom::Start(scan.scanned_end)).is_err() {
        return Ok(None);
    }
    let start_offset = scan.scanned_end;
    let mut reader = BufReader::new(file);
    match scan_delta_lines(&mut reader, log_path, start_offset, scan)? {
        DeltaRead::NeedsCold => Ok(None),
        DeltaRead::Scanned => Ok(Some(reader.into_inner())),
    }
}

fn warm_scan_can_submit(scan: &ScannedLog, witnessed_seq: i64) -> bool {
    if scan.entries.is_empty() || !entries_contiguous_after(&scan.entries, witnessed_seq) {
        return false;
    }
    let Some((&latest_head_seq, _)) = scan.heads.iter().next_back() else {
        return false;
    };
    if latest_head_seq <= witnessed_seq {
        return false;
    }
    let mut batch_count: usize = 0;
    let mut batch_bytes: usize = 0;
    let mut max_batch_seq: Option<i64> = None;
    for entry in &scan.entries {
        if entry.seq > latest_head_seq {
            break;
        }
        if batch_count > 0
            && (batch_count >= MAX_WITNESS_SEAT_ROWS
                || batch_bytes.saturating_add(entry.len_bytes) > MAX_WITNESS_SEAT_ROWS_BYTES)
        {
            break;
        }
        batch_count = batch_count.saturating_add(1);
        batch_bytes = batch_bytes.saturating_add(entry.len_bytes);
        max_batch_seq = Some(entry.seq);
    }
    let Some(max_seq) = max_batch_seq else {
        return false;
    };
    scan.heads
        .range(..=max_seq)
        .next_back()
        .is_some_and(|(&seq, _)| seq > witnessed_seq)
}

fn next_cursor_offset(scan: &ScannedLog, witnessed_seq: i64) -> u64 {
    scan.entries
        .iter()
        .filter(|e| e.seq > witnessed_seq)
        .map(|e| e.start_offset)
        .min()
        .unwrap_or(scan.scanned_end)
}

/// Submit scanned chain rows (`k == "g"` / `k == "e"` only — never `h` or `w` rows, and never
/// entries past the chosen head's `seq`) to the witness via [`witness_put_with`] in bounded
/// contiguous batches starting past `after_seq`.
fn submit_witness_batches(
    fabd: &dyn Fabd,
    log_path: &Path,
    scan: &ScannedLog,
    after_seq: Option<i64>,
    pre_queried_kept: Option<Option<i64>>,
    timeout: Duration,
    max_batches: usize,
) -> Result<(Value, i64), String> {
    submit_witness_batches_counted(fabd, log_path, scan, after_seq, pre_queried_kept, timeout, max_batches)
        .map(|(reply, seq, _)| (reply, seq))
}

fn submit_witness_batches_counted(
    fabd: &dyn Fabd,
    log_path: &Path,
    scan: &ScannedLog,
    after_seq: Option<i64>,
    pre_queried_kept: Option<Option<i64>>,
    timeout: Duration,
    max_batches: usize,
) -> Result<(Value, i64, usize), String> {
    let Some((&latest_head_seq, _)) = scan.heads.iter().next_back() else {
        return Err(format!("{}: notary log has no signed head row to witness", log_path.display()));
    };

    let mut kept_seq = after_seq;
    if kept_seq.is_none() {
        if let Some(pre) = pre_queried_kept {
            kept_seq = pre;
        } else {
            let Some((genesis_len, _)) = scan.genesis.as_ref() else {
                return Err(format!("{}: notary log is empty", log_path.display()));
            };
            let mut full_rows: usize = 1;
            let mut full_bytes: usize = *genesis_len;
            for entry in &scan.entries {
                if entry.seq > latest_head_seq {
                    break;
                }
                full_rows = full_rows.saturating_add(1);
                full_bytes = full_bytes.saturating_add(entry.len_bytes);
            }
            let is_rotated = scan.entries.first().is_some_and(|e| e.seq > 1);
            if is_rotated || full_rows > MAX_WITNESS_SEAT_ROWS || full_bytes > MAX_WITNESS_SEAT_ROWS_BYTES {
                kept_seq = query_witness_latest(fabd, &scan.log_id, latest_head_seq, timeout)?;
            }
        }
    }

    let first_entry_seq = scan.entries.first().map(|e| e.seq);
    let has_continuation_genesis = scan
        .genesis
        .as_ref()
        .is_some_and(|(_, g)| g.get("prev").and_then(Value::as_str).is_some_and(|s| !s.is_empty()));
    let mut last_result: Option<(Value, i64)> = None;
    let mut batches_used: usize = 0;
    for _ in 0..max_batches {
        if let Some(k) = kept_seq {
            if latest_head_seq <= k {
                let unchanged = json!({
                    "ok": true,
                    "unchanged": format!("entry {k} of log {} is already kept", scan.log_id),
                });
                let (reply, seq) = last_result.unwrap_or((unchanged, k));
                return Ok((reply, seq, batches_used));
            }
        }
        let mut batch: Vec<(i64, Value)> = Vec::new();
        let mut batch_bytes: usize = 0;
        let needs_genesis = kept_seq.is_none()
            || (has_continuation_genesis && first_entry_seq.is_some_and(|first| kept_seq == first.checked_sub(1)));
        if needs_genesis {
            let Some((genesis_len, genesis_row)) = scan.genesis.as_ref() else {
                return Err(format!("{}: notary log is empty", log_path.display()));
            };
            batch.push((0, genesis_row.clone()));
            batch_bytes = *genesis_len;
        }
        let mut entry_count: usize = 0;
        for entry in &scan.entries {
            if kept_seq.is_some_and(|k| entry.seq <= k) {
                continue;
            }
            if entry.seq > latest_head_seq {
                break;
            }
            if entry_count > 0
                && (batch.len() >= MAX_WITNESS_SEAT_ROWS
                    || batch_bytes.saturating_add(entry.len_bytes) > MAX_WITNESS_SEAT_ROWS_BYTES)
            {
                break;
            }
            batch.push((entry.seq, entry.row.clone()));
            batch_bytes = batch_bytes.saturating_add(entry.len_bytes);
            entry_count = entry_count.saturating_add(1);
        }
        let Some(&(max_batch_seq, _)) = batch.last() else {
            return Err(format!("{}: no chain rows after kept head to witness", log_path.display()));
        };
        let Some((&chosen_seq, chosen_head)) = scan
            .heads
            .range(..=max_batch_seq)
            .next_back()
            .filter(|(seq, _)| kept_seq.is_none_or(|k| **seq > k))
        else {
            return Err(format!(
                "{}: no signed head fits within witness batch limits",
                log_path.display()
            ));
        };
        let rows: Vec<Value> = batch
            .into_iter()
            .take_while(|(seq, _)| *seq <= chosen_seq)
            .map(|(_, row)| row)
            .collect();
        let payload = serde_json::to_vec(&json!({
            "head": chosen_head,
            "box_pk": scan.box_pk,
            "rows": rows,
        }))
        .map_err(|e| format!("encode witness payload: {e}"))?;
        let reply = witness_put_with(fabd, &payload, timeout)?;
        check_reply_pinned_pk(fabd, &reply)?;
        kept_seq = Some(chosen_seq);
        batches_used = batches_used.saturating_add(1);
        last_result = Some((reply, chosen_seq));
        if chosen_seq >= latest_head_seq {
            break;
        }
    }
    last_result
        .map(|(reply, seq)| (reply, seq, batches_used))
        .ok_or_else(|| format!("{}: no witness batch submitted", log_path.display()))
}

/// Catch up any closed rotated segments `<log>.<first>-<last>` whose `last` is past the
type ClosedCatchUpResult = Result<(Option<Value>, Option<i64>), (String, Option<ClosedSegmentRefusal>)>;

/// Catch up any closed rotated segments whose end `seq` is past `kept_seq`, optionally returning
/// the refused closed segment's metadata when the witness returns `WITNESS_REFUSED`.
fn catch_up_closed_segments_inner(
    fabd: &dyn Fabd,
    log_path: &Path,
    open_log_id: &str,
    open_box_pk: &str,
    mut kept_seq: Option<i64>,
    timeout: Duration,
    batches_left: &mut usize,
) -> ClosedCatchUpResult {
    let segs = fleetd_infra::notary_chain::closed_segments_with_ranges(log_path)
        .map_err(|e| (format!("{}: list rotated segments: {e}", log_path.display()), None))?;
    let mut last_reply: Option<Value> = None;
    for (_seg_first, seg_last, seg_path) in segs {
        if kept_seq.is_some_and(|k| seg_last <= k) {
            continue;
        }
        if *batches_left == 0 {
            break;
        }
        let Some((_, seg_scan)) = scan_cold_log(&seg_path).map_err(|why| (why, None))? else {
            return Err((format!("{}: rotated notary segment is empty", seg_path.display()), None));
        };
        if seg_scan.log_id != open_log_id || seg_scan.box_pk != open_box_pk {
            return Err((
                format!(
                    "{}: rotated notary segment log/key does not match open log {}",
                    seg_path.display(),
                    log_path.display()
                ),
                None,
            ));
        }
        let (reply, w_seq, used) = match submit_witness_batches_counted(
            fabd,
            &seg_path,
            &seg_scan,
            kept_seq,
            None,
            timeout,
            *batches_left,
        ) {
            Ok(ok) => ok,
            Err(why) => {
                let refused_seg = if why.starts_with("WITNESS_REFUSED:") {
                    std::fs::symlink_metadata(&seg_path)
                        .ok()
                        .filter(|m| m.file_type().is_file())
                        .map(|m| ClosedSegmentRefusal {
                            seg_path: seg_path.clone(),
                            seg_ino: file_ino(&m),
                            seg_len: m.len(),
                            seg_mtime_ns: file_mtime_ns(&m),
                            seg_last,
                            refused_kept: kept_seq,
                        })
                } else {
                    None
                };
                return Err((why, refused_seg));
            }
        };
        *batches_left = batches_left.saturating_sub(used);
        kept_seq = Some(w_seq);
        last_reply = Some(reply);
        if *batches_left == 0 {
            break;
        }
    }
    Ok((last_reply, kept_seq))
}

/// witness's kept `seq` (oldest first), spending from `batches_left`.
fn catch_up_closed_segments(
    fabd: &dyn Fabd,
    log_path: &Path,
    open_log_id: &str,
    open_box_pk: &str,
    kept_seq: Option<i64>,
    timeout: Duration,
    batches_left: &mut usize,
) -> Result<(Option<Value>, Option<i64>), String> {
    catch_up_closed_segments_inner(
        fabd,
        log_path,
        open_log_id,
        open_box_pk,
        kept_seq,
        timeout,
        batches_left,
    )
    .map_err(|(why, _)| why)
}

/// Read a seat's open `notary.jsonl` (without following symlinks), catching up any closed rotated
/// segments whose end `seq` exceeds the witness's kept head first, then submitting bounded chain
/// rows from the open log via [`witness_put_with`]. Used for hook-recorded non-proxy seats as well
/// as on-demand witnessing.
pub fn witness_seat_with(fabd: &dyn Fabd, log_path: &Path, timeout: Duration) -> Result<Value, String> {
    let mut batches_left = MAX_WITNESS_SEAT_BATCHES;
    let mut pre_queried_kept: Option<Option<i64>> = None;
    let has_closed = fleetd_infra::notary_chain::closed_segments_with_ranges(log_path)
        .map_err(|e| format!("{}: list rotated segments: {e}", log_path.display()))
        .map(|s| !s.is_empty())?;
    if has_closed {
        let Some((_, probe)) = probe_cold_large_log(log_path)? else {
            return Err(format!("{}: notary log is empty", log_path.display()));
        };
        let probe_after = probe
            .latest_head_seq
            .unwrap_or(0)
            .max(probe.latest_entry_seq.unwrap_or(0));
        let probe_after = if probe_after > 0 { probe_after } else { i64::MAX };
        let kept = query_witness_latest(fabd, &probe.log_id, probe_after, timeout)?;
        let (seg_reply, kept) = catch_up_closed_segments(
            fabd,
            log_path,
            &probe.log_id,
            &probe.box_pk,
            kept,
            timeout,
            &mut batches_left,
        )?;
        if batches_left == 0 {
            return seg_reply.ok_or_else(|| format!("{}: no witness batch submitted", log_path.display()));
        }
        pre_queried_kept = Some(kept);
    }
    let Some((_, scan)) = scan_cold_log(log_path)? else {
        return Err(format!("{}: notary log is empty", log_path.display()));
    };
    submit_witness_batches_counted(fabd, log_path, &scan, None, pre_queried_kept, timeout, batches_left)
        .map(|(reply, _, _)| reply)
}

/// CLI handler for `fleetd notary witness-seat SEAT [--log PATH] [--client-root DIR] [--timeout SECS]`.
/// Returns `(exit_code, stdout, stderr)`.
pub fn witness_seat_cli(args: &[String]) -> (i32, String, String) {
    let mut seat: Option<String> = None;
    let mut log_override: Option<PathBuf> = None;
    let mut client_root: Option<String> = None;
    let mut timeout_s: f64 = DEFAULT_PUT_TIMEOUT_S;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(v) = arg.strip_prefix("--log=") {
            if v.is_empty() {
                return (2, String::new(), format!("notary witness-seat: --log needs a value\n{WITNESS_SEAT_USAGE}\n"));
            }
            log_override = Some(PathBuf::from(v));
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--client-root=") {
            if v.is_empty() {
                return (2, String::new(), format!("notary witness-seat: --client-root needs a value\n{WITNESS_SEAT_USAGE}\n"));
            }
            client_root = Some(v.to_owned());
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--timeout=") {
            match v.parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0) {
                Some(secs) => {
                    timeout_s = secs;
                    i += 1;
                    continue;
                }
                None => return (2, String::new(), format!("notary witness-seat: --timeout needs a positive number\n{WITNESS_SEAT_USAGE}\n")),
            }
        }
        match arg {
            "--help" | "-h" => return (0, format!("{WITNESS_SEAT_USAGE}\n"), String::new()),
            "--log" => match args.get(i + 1) {
                Some(v) if !v.is_empty() => {
                    log_override = Some(PathBuf::from(v));
                    i += 2;
                }
                _ => return (2, String::new(), format!("notary witness-seat: --log needs a value\n{WITNESS_SEAT_USAGE}\n")),
            },
            "--client-root" => match args.get(i + 1) {
                Some(v) if !v.is_empty() => {
                    client_root = Some(v.clone());
                    i += 2;
                }
                _ => return (2, String::new(), format!("notary witness-seat: --client-root needs a value\n{WITNESS_SEAT_USAGE}\n")),
            },
            "--timeout" => match args.get(i + 1).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite() && *v > 0.0) {
                Some(v) => {
                    timeout_s = v;
                    i += 2;
                }
                None => return (2, String::new(), format!("notary witness-seat: --timeout needs a positive number\n{WITNESS_SEAT_USAGE}\n")),
            },
            other if seat.is_none() && !other.starts_with('-') => {
                seat = Some(other.to_owned());
                i += 1;
            }
            other => {
                return (2, String::new(), format!("notary witness-seat: unknown argument {other:?}\n{WITNESS_SEAT_USAGE}\n"));
            }
        }
    }
    let Some(seat) = seat else {
        return (2, String::new(), format!("notary witness-seat: SEAT is required\n{WITNESS_SEAT_USAGE}\n"));
    };
    let env_seats = std::env::var("NOTARY_SEATS_DIR").ok().filter(|s| !s.is_empty()).map(PathBuf::from);
    let root_hint = client_root.as_deref().map(PathBuf::from);
    let mut hints: Vec<&Path> = Vec::new();
    if let Some(p) = env_seats.as_deref() {
        hints.push(p);
    }
    if let Some(p) = root_hint.as_deref() {
        hints.push(p);
    }
    let global = super::cold_global(&hints, log_override.as_deref());
    let fleet_home = global
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(|| std::env::var("FLEET_HOME").ok().filter(|s| !s.is_empty()).map(PathBuf::from))
        .or_else(|| std::env::var("HOME").ok().filter(|s| !s.is_empty()).map(|h| PathBuf::from(h).join(".fleet")))
        .unwrap_or_default();
    let seats_dir = env_seats
        .or_else(|| global.as_deref().map(|g| g.join("seats")))
        .unwrap_or_default();
    let (log_path, is_non_proxy_default) = match log_override {
        Some(p) => (p, false),
        None => match fleetd_infra::notary_chain::resolve_seat_log(&seats_dir, &seat) {
            Ok(Some(fleetd_infra::notary_chain::SeatLog::NonProxy(p))) => (p, true),
            Ok(Some(fleetd_infra::notary_chain::SeatLog::Proxy(p))) => (p, false),
            Ok(None) => {
                return (1, String::new(), format!("notary witness-seat: {seat}: no notary log found\n"));
            }
            Err(err) => {
                return (1, String::new(), format!("notary witness-seat: {}\n", super::seat_log_error_line(&seat, err)));
            }
        },
    };
    let lookup = super::env_lookup(global.as_deref());
    let root = client_root
        .or_else(|| std::env::var("NOTARY_WITNESS_CLIENT_ROOT").ok().filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("FABD_CLIENT_ROOT").ok().filter(|s| !s.is_empty()))
        .or_else(|| {
            lookup("notary.witness_client_root")
                .and_then(|v| v.as_str().map(str::to_owned))
                .map(|s| super::expand(&s, &fleet_home))
                .filter(|s| !s.is_empty())
        });
    let root_path = root.as_deref().map(Path::new).unwrap_or_else(|| Path::new(""));
    let has_host = lookup("notary.witness_host")
        .and_then(|v| v.as_str().map(str::to_owned))
        .is_some_and(|s| !s.trim().is_empty());
    let fabd = match bind_with_lookup(root_path, Some(&*lookup)) {
        Ok(f) => f,
        Err(why) => return (1, String::new(), format!("notary witness-seat: {why}\n")),
    };
    if has_host && fabd.pinned_pk().is_none() {
        return (
            1,
            String::new(),
            "notary witness-seat: notary.witness_host is set without notary.witness_pk (not pinned)\n".into(),
        );
    }
    let timeout = fleetd_infra::time::safe_duration_secs(timeout_s);
    if is_non_proxy_default {
        let sign_global = global.as_deref().or_else(|| {
            seats_dir
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| *n == "seats")
                .and_then(|_| seats_dir.parent())
        });
        if let Some(g) = sign_global {
            if let Err(err) = fleetd_infra::notary_chain::sign_head_for_non_proxy_seat(g, &seat, now_epoch_f64()) {
                return (1, String::new(), format!("notary witness-seat: {seat}: sign head: {err}\n"));
            }
        }
    }
    match witness_seat_with(&*fabd, &log_path, timeout) {
        Ok(reply) => match serde_json::to_string(&reply) {
            Ok(line) => (0, format!("{line}\n"), String::new()),
            Err(e) => (1, String::new(), format!("notary witness-seat: encode reply: {e}\n")),
        },
        Err(why) => (1, String::new(), format!("notary witness-seat: {why}\n")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WitnessCursor {
    log_id: String,
    box_pk: String,
    ino: u64,
    len: u64,
    offset: u64,
    tail_sha256: [u8; 32],
    witnessed_seq: i64,
    latest_entry_seq: i64,
    latest_head_seq: Option<i64>,
}

/// Outcome of one automatic non-proxy seat witnessing pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WitnessPassReport {
    pub checked: usize,
    pub witnessed: Vec<(String, i64)>,
    pub skipped: usize,
    pub errors: Vec<(String, String)>,
}

use fleetd_infra::time::now_epoch as now_epoch_f64;

fn maybe_sign_head(seats_dir: &Path, seat: &str) -> Result<Option<i64>, String> {
    let Some(global_dir) = seats_dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| *n == "seats")
        .and_then(|_| seats_dir.parent())
    else {
        return Ok(None);
    };
    fleetd_infra::notary_chain::sign_head_for_non_proxy_seat(global_dir, seat, now_epoch_f64())
        .map_err(|err| format!("sign head before witness: {err}"))
}

fn configured_notary_seats(lookup: &Lookup) -> Vec<String> {
    let Some(PyJson::Array(items)) = lookup("notary.seats") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if !out.iter().any(|seen: &String| seen == name) {
                out.push(name.to_owned());
            }
        }
    }
    out
}

enum SeatOutcome {
    Skipped,
    Witnessed(i64),
    Error(String),
}

enum WarmAttempt {
    Done(SeatOutcome),
    FallbackCold,
}

/// Maximum seats tracked in `SeatWitnessLoop::refused`.
pub(crate) const REFUSED_GAP_CAP: usize = 512;

/// Heap census reading for [`SeatWitnessLoop`]'s two resident maps (`seen` and `refused`).
#[derive(Clone, Copy, Default)]
pub(crate) struct WitnessLoopCensus {
    pub seen_entries: usize,
    pub seen_bytes: u64,
    pub refused_entries: usize,
    pub refused_bytes: u64,
}

fn file_mtime_ns(meta: &std::fs::Metadata) -> i128 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| i128::from(d.as_nanos()))
    }
}

/// Deterministic `WITNESS_REFUSED` on an immutable closed rotated segment (`notary.jsonl.<first>-<last>`):
/// until the witness head moves away from `refused_kept`, or the segment is replaced/removed, or an
/// earlier segment appears ahead of it, rescanning 50-100+ MiB from byte 0 every 60s repeats the same refusal.
#[derive(Clone)]
struct ClosedSegmentRefusal {
    seg_path: PathBuf,
    seg_ino: u64,
    seg_len: u64,
    seg_mtime_ns: i128,
    seg_last: i64,
    refused_kept: Option<i64>,
}

#[derive(Clone)]
enum RefusedKind {
    /// Missing prior segment on an open `notary.jsonl` (`first_entry_seq > witness_latest + 1`).
    OpenLogGap {
        ino: u64,
        scanned_end: u64,
        first_entry_seq: i64,
    },
    /// Deterministic `WITNESS_REFUSED` on a closed rotated segment.
    ClosedSegment(ClosedSegmentRefusal),
}

/// Permanent refusal on a rotated `notary.jsonl` or closed segment: subsequent passes probe
/// `witness.heads` (zero local file bytes) until either the witness moves or the file changes.
///
/// A standing refusal is said once when found, then at most once a day with its count (`REFUSED_REPEAT_S`):
/// the same refusal stays the same until the witness moves or the file changes, so one line a minute for a
/// day is 1,440 lines that say nothing new. The gap itself is recorded here (gap, not rewritten entry): a
/// kept entry is never replaced, and a refusal of the witness stands until proved otherwise.
#[derive(Clone)]
struct RefusedGap {
    log_id: String,
    why: String,
    kind: RefusedKind,
    /// Wall-clock seconds of the last line this gap said on the journal (first sight: said at once).
    last_said: f64,
    /// How many passes have stood on this same refusal since the last said line.
    count: u64,
}

/// Stateful periodic watcher that countersigns hook-recorded non-proxy seats listed in `notary.seats`
/// whenever their local log head `seq` advances past the last witnessed `seq`.
#[derive(Default)]
pub struct SeatWitnessLoop {
    seen: HashMap<String, WitnessCursor>,
    refused: HashMap<String, RefusedGap>,
}

impl SeatWitnessLoop {
    /// Snapshot entry counts and owned heap bytes of `seen` and `refused` for the front's heap census.
    pub(crate) fn census_snapshot(&self) -> WitnessLoopCensus {
        let seen_table = self
            .seen
            .capacity()
            .saturating_mul(std::mem::size_of::<(String, WitnessCursor)>() + 1);
        let seen_inner = self.seen.iter().fold(0usize, |acc, (k, v)| {
            acc.saturating_add(k.capacity())
                .saturating_add(v.log_id.capacity())
                .saturating_add(v.box_pk.capacity())
        });
        let refused_table = self
            .refused
            .capacity()
            .saturating_mul(std::mem::size_of::<(String, RefusedGap)>() + 1);
        let refused_inner = self.refused.iter().fold(0usize, |acc, (k, v)| {
            let kind_b = match &v.kind {
                RefusedKind::OpenLogGap { .. } => 0,
                RefusedKind::ClosedSegment(seg) => seg.seg_path.as_os_str().len(),
            };
            acc.saturating_add(k.capacity())
                .saturating_add(v.log_id.capacity())
                .saturating_add(v.why.capacity())
                .saturating_add(kind_b)
        });
        WitnessLoopCensus {
            seen_entries: self.seen.len(),
            seen_bytes: seen_table.saturating_add(seen_inner) as u64,
            refused_entries: self.refused.len(),
            refused_bytes: refused_table.saturating_add(refused_inner) as u64,
        }
    }

    fn process_seat_warm(
        &mut self,
        seats_dir: &Path,
        seat: &str,
        log_path: &Path,
        cursor: &WitnessCursor,
        fabd: &dyn Fabd,
        timeout: Duration,
    ) -> WarmAttempt {
        let (mut file, mut scan) = match try_scan_warm_log(log_path, cursor) {
            Ok(Some(pair)) => pair,
            Ok(None) => return WarmAttempt::FallbackCold,
            Err(why) => return WarmAttempt::Done(SeatOutcome::Error(why)),
        };
        let target_seq = scan
            .latest_head_seq
            .map_or(scan.latest_entry_seq, |h| h.max(scan.latest_entry_seq));
        if target_seq <= cursor.witnessed_seq {
            let next_offset = next_cursor_offset(&scan, cursor.witnessed_seq);
            let tail_sha256 = if next_offset == cursor.offset {
                cursor.tail_sha256
            } else {
                match read_tail_sha256(&mut file, next_offset) {
                    Ok(h) => h,
                    Err(_) => return WarmAttempt::FallbackCold,
                }
            };
            self.seen.insert(
                seat.to_owned(),
                WitnessCursor {
                    log_id: scan.log_id,
                    box_pk: scan.box_pk,
                    ino: scan.ino,
                    len: scan.scanned_end,
                    offset: next_offset,
                    tail_sha256,
                    witnessed_seq: cursor.witnessed_seq,
                    latest_entry_seq: scan.latest_entry_seq,
                    latest_head_seq: scan.latest_head_seq,
                },
            );
            return WarmAttempt::Done(SeatOutcome::Skipped);
        }
        if scan.latest_head_seq.is_none_or(|h| scan.latest_entry_seq > h) {
            match maybe_sign_head(seats_dir, seat) {
                Ok(Some(_)) => match extend_scan_after_sign(log_path, &mut scan) {
                    Ok(Some(new_file)) => file = new_file,
                    Ok(None) => return WarmAttempt::FallbackCold,
                    Err(why) => return WarmAttempt::Done(SeatOutcome::Error(why)),
                },
                Ok(None) => {}
                Err(why) => return WarmAttempt::Done(SeatOutcome::Error(why)),
            }
        }
        let Some(latest_head_seq) = scan.latest_head_seq else {
            return WarmAttempt::Done(SeatOutcome::Skipped);
        };
        if latest_head_seq <= cursor.witnessed_seq {
            let next_offset = next_cursor_offset(&scan, cursor.witnessed_seq);
            let tail_sha256 = if next_offset == cursor.offset {
                cursor.tail_sha256
            } else {
                match read_tail_sha256(&mut file, next_offset) {
                    Ok(h) => h,
                    Err(_) => return WarmAttempt::FallbackCold,
                }
            };
            self.seen.insert(
                seat.to_owned(),
                WitnessCursor {
                    log_id: scan.log_id,
                    box_pk: scan.box_pk,
                    ino: scan.ino,
                    len: scan.scanned_end,
                    offset: next_offset,
                    tail_sha256,
                    witnessed_seq: cursor.witnessed_seq,
                    latest_entry_seq: scan.latest_entry_seq,
                    latest_head_seq: Some(latest_head_seq),
                },
            );
            return WarmAttempt::Done(SeatOutcome::Skipped);
        }
        if !warm_scan_can_submit(&scan, cursor.witnessed_seq) {
            return WarmAttempt::FallbackCold;
        }
        match submit_witness_batches(
            fabd,
            log_path,
            &scan,
            Some(cursor.witnessed_seq),
            None,
            timeout,
            MAX_WITNESS_SEAT_BATCHES,
        ) {
            Ok((_, witnessed_seq)) => {
                let next_offset = next_cursor_offset(&scan, witnessed_seq);
                let tail_sha256 = if next_offset == cursor.offset {
                    Ok(cursor.tail_sha256)
                } else {
                    read_tail_sha256(&mut file, next_offset)
                };
                if let Ok(tail_sha256) = tail_sha256 {
                    self.seen.insert(
                        seat.to_owned(),
                        WitnessCursor {
                            log_id: scan.log_id,
                            box_pk: scan.box_pk,
                            ino: scan.ino,
                            len: if witnessed_seq >= latest_head_seq { scan.scanned_end } else { 0 },
                            offset: next_offset,
                            tail_sha256,
                            witnessed_seq,
                            latest_entry_seq: scan.latest_entry_seq,
                            latest_head_seq: Some(latest_head_seq),
                        },
                    );
                } else {
                    self.seen.remove(seat);
                }
                WarmAttempt::Done(SeatOutcome::Witnessed(witnessed_seq))
            }
            Err(why) => {
                self.seen.remove(seat);
                WarmAttempt::Done(SeatOutcome::Error(why))
            }
        }
    }

    /// The standing refusal of a seat, said once when found, then at most once a day with its count.
    /// `None` stands for a pass in between: the gap stays recorded (a gap is recorded as a gap; no kept
    /// entry is ever replaced, and the refusal stands until proved otherwise), and the journal stays quiet.
    fn standing_refusal_line(&mut self, seat: &str, gap: &RefusedGap, now: f64) -> Option<String> {
        let entry = self.refused.get_mut(seat)?;
        if gap.last_said <= 0.0 || now >= gap.last_said + REFUSED_REPEAT_S {
            let count = std::mem::replace(&mut entry.count, 0);
            entry.last_said = now;
            let text = gap.why.clone();
            return Some(if count > 0 {
                format!("{text} (said again after {count} passes)")
            } else {
                text
            });
        }
        entry.count = entry.count.saturating_add(1);
        None
    }

    fn process_seat_cold(
        &mut self,
        seats_dir: &Path,
        seat: &str,
        log_path: &Path,
        large_probe_len: Option<u64>,
        fabd: &dyn Fabd,
        timeout: Duration,
    ) -> SeatOutcome {
        let mut pre_queried_kept: Option<Option<i64>> = None;
        let mut probed_ids: Option<(String, String)> = None;
        let mut batches_left = MAX_WITNESS_SEAT_BATCHES;
        if large_probe_len.is_some_and(|len| len > MAX_WITNESS_SEAT_ROWS_BYTES as u64) {
            let Some((mut probe_file, probe)) = (match probe_cold_large_log(log_path) {
                Ok(v) => v,
                Err(why) => return SeatOutcome::Error(why),
            }) else {
                return SeatOutcome::Skipped;
            };
            let probe_after = probe
                .latest_head_seq
                .unwrap_or(0)
                .max(probe.latest_entry_seq.unwrap_or(0));
            let probe_after = if probe_after > 0 { probe_after } else { i64::MAX };
            let kept = match query_witness_latest(fabd, &probe.log_id, probe_after, timeout) {
                Ok(k) => k,
                Err(why) => {
                    self.seen.remove(seat);
                    return SeatOutcome::Error(why);
                }
            };
            if !probe.saw_genesis_in_tail {
                if let (Some(k), Some(latest_head)) = (kept, probe.latest_head_seq) {
                    let latest_entry = probe.latest_entry_seq.unwrap_or(latest_head);
                    if latest_head <= k && latest_entry <= k {
                        self.refused.remove(seat);
                        if let Ok(tail_sha256) = read_tail_sha256(&mut probe_file, probe.len) {
                            self.seen.insert(
                                seat.to_owned(),
                                WitnessCursor {
                                    log_id: probe.log_id,
                                    box_pk: probe.box_pk,
                                    ino: probe.ino,
                                    len: probe.len,
                                    offset: probe.len,
                                    tail_sha256,
                                    witnessed_seq: k,
                                    latest_entry_seq: latest_entry,
                                    latest_head_seq: Some(latest_head),
                                },
                            );
                        }
                        return SeatOutcome::Witnessed(k);
                    }
                }
            }
            probed_ids = Some((probe.log_id, probe.box_pk));
            pre_queried_kept = Some(kept);
        }
        let has_closed = match fleetd_infra::notary_chain::closed_segments_with_ranges(log_path) {
            Ok(segs) => !segs.is_empty(),
            Err(e) => return SeatOutcome::Error(format!("{}: list rotated segments: {e}", log_path.display())),
        };
        if has_closed {
            let (open_log_id, open_box_pk, kept) = match (probed_ids.take(), pre_queried_kept) {
                (Some((lid, pk)), Some(k)) => (lid, pk, k),
                _ => {
                    let Some((_, probe)) = (match probe_cold_large_log(log_path) {
                        Ok(v) => v,
                        Err(why) => return SeatOutcome::Error(why),
                    }) else {
                        return SeatOutcome::Skipped;
                    };
                    let probe_after = probe
                        .latest_head_seq
                        .unwrap_or(0)
                        .max(probe.latest_entry_seq.unwrap_or(0));
                    let probe_after = if probe_after > 0 { probe_after } else { i64::MAX };
                    let k = match query_witness_latest(fabd, &probe.log_id, probe_after, timeout) {
                        Ok(k) => k,
                        Err(why) => {
                            self.seen.remove(seat);
                            return SeatOutcome::Error(why);
                        }
                    };
                    (probe.log_id, probe.box_pk, k)
                }
            };
            match catch_up_closed_segments_inner(
                fabd,
                log_path,
                &open_log_id,
                &open_box_pk,
                kept,
                timeout,
                &mut batches_left,
            ) {
                Ok((_, new_kept)) => {
                    pre_queried_kept = Some(new_kept);
                    if batches_left == 0 {
                        self.refused.remove(seat);
                        return SeatOutcome::Witnessed(new_kept.unwrap_or(0));
                    }
                }
                Err((why, refused_seg)) => {
                    self.seen.remove(seat);
                    if let Some(seg) = refused_seg {
                        if !self.refused.contains_key(seat) && self.refused.len() >= REFUSED_GAP_CAP {
                            self.refused.clear();
                        }
                        self.refused.insert(
                            seat.to_owned(),
                            RefusedGap {
                                log_id: open_log_id,
                                why: why.clone(),
                                kind: RefusedKind::ClosedSegment(seg),
                                last_said: now_epoch_f64(),
                                count: 0,
                            },
                        );
                    }
                    return SeatOutcome::Error(why);
                }
            }
        }
        let Some((mut file, mut scan)) = (match scan_cold_log(log_path) {
            Ok(v) => v,
            Err(why) => return SeatOutcome::Error(why),
        }) else {
            return SeatOutcome::Skipped;
        };
        if scan.latest_head_seq.is_none_or(|h| scan.latest_entry_seq > h) {
            match maybe_sign_head(seats_dir, seat) {
                Ok(Some(_)) => match extend_scan_after_sign(log_path, &mut scan) {
                    Ok(Some(new_file)) => file = new_file,
                    Ok(None) => match scan_cold_log(log_path) {
                        Ok(Some((new_file, new_scan))) => {
                            file = new_file;
                            scan = new_scan;
                        }
                        Ok(None) => return SeatOutcome::Skipped,
                        Err(why) => return SeatOutcome::Error(why),
                    },
                    Err(why) => return SeatOutcome::Error(why),
                },
                Ok(None) => {}
                Err(why) => return SeatOutcome::Error(why),
            }
        }
        let Some(latest_head_seq) = scan.latest_head_seq else {
            return SeatOutcome::Skipped;
        };
        match submit_witness_batches(
            fabd,
            log_path,
            &scan,
            None,
            pre_queried_kept,
            timeout,
            batches_left,
        ) {
            Ok((_, witnessed_seq)) => {
                self.refused.remove(seat);
                let next_offset = next_cursor_offset(&scan, witnessed_seq);
                if next_offset > 0 {
                    if let Ok(tail_sha256) = read_tail_sha256(&mut file, next_offset) {
                        self.seen.insert(
                            seat.to_owned(),
                            WitnessCursor {
                                log_id: scan.log_id,
                                box_pk: scan.box_pk,
                                ino: scan.ino,
                                len: if witnessed_seq >= latest_head_seq { scan.scanned_end } else { 0 },
                                offset: next_offset,
                                tail_sha256,
                                witnessed_seq,
                                latest_entry_seq: scan.latest_entry_seq,
                                latest_head_seq: Some(latest_head_seq),
                            },
                        );
                    }
                }
                SeatOutcome::Witnessed(witnessed_seq)
            }
            Err(why) => {
                self.seen.remove(seat);
                if why.starts_with("WITNESS_REFUSED:") {
                    if let Some(first_entry_seq) = scan.entries.first().map(|e| e.seq).filter(|&s| s > 1) {
                        if matches!(
                            query_witness_latest(fabd, &scan.log_id, first_entry_seq, timeout),
                            Ok(Some(k)) if k.saturating_add(1) < first_entry_seq
                        ) {
                            if !self.refused.contains_key(seat) && self.refused.len() >= REFUSED_GAP_CAP {
                                self.refused.clear();
                            }
                            self.refused.insert(
                                seat.to_owned(),
                                RefusedGap {
                                    log_id: scan.log_id,
                                    why: why.clone(),
                                    kind: RefusedKind::OpenLogGap {
                                        ino: scan.ino,
                                        scanned_end: scan.scanned_end,
                                        first_entry_seq,
                                    },
                                    last_said: now_epoch_f64(),
                                    count: 0,
                                },
                            );
                        }
                    }
                }
                SeatOutcome::Error(why)
            }
        }
    }

    /// Run one bounded pass over `seats` under `seats_dir` using an already-bound `fabd` witness client.
    /// Does zero file reads/writes or witness calls for seats whose `(ino, len)` or head `seq` has not advanced,
    /// and reads only appended delta bytes (`O(delta)`) when a warm cursor's 4 KiB tail hash still matches.
    pub fn run_pass_with(
        &mut self,
        seats_dir: &Path,
        seats: &[String],
        fabd: &dyn Fabd,
        timeout: Duration,
    ) -> WitnessPassReport {
        self.run_pass_with_at(seats_dir, seats, fabd, timeout, now_epoch_f64())
    }

    /// One pass at a given wall clock. `now` is the only clock read, so a test can stand a refusal in
    /// the past and see the once-a-day line without waiting a day.
    pub fn run_pass_with_at(
        &mut self,
        seats_dir: &Path,
        seats: &[String],
        fabd: &dyn Fabd,
        timeout: Duration,
        now: f64,
    ) -> WitnessPassReport {
        let mut report = WitnessPassReport::default();
        if seats.is_empty() {
            return report;
        }
        for seat in seats {
            let log_path = match fleetd_infra::notary_chain::resolve_seat_log(seats_dir, seat) {
                Ok(Some(fleetd_infra::notary_chain::SeatLog::NonProxy(path))) => path,
                Ok(Some(fleetd_infra::notary_chain::SeatLog::Proxy(_))) | Ok(None) => {
                    report.skipped += 1;
                    continue;
                }
                Err(err) => {
                    report.errors.push((seat.clone(), super::seat_log_error_line(seat, err)));
                    continue;
                }
            };
            let meta = match std::fs::symlink_metadata(&log_path) {
                Ok(m) if m.file_type().is_file() && m.len() > 0 => m,
                Ok(m) if m.file_type().is_file() => {
                    self.seen.remove(seat);
                    self.refused.remove(seat);
                    report.skipped += 1;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.seen.remove(seat);
                    self.refused.remove(seat);
                    report.skipped += 1;
                    continue;
                }
                Ok(_) => {
                    report
                        .errors
                        .push((seat.clone(), format!("{}: notary log is not a regular file", log_path.display())));
                    continue;
                }
                Err(e) => {
                    report.errors.push((seat.clone(), format!("{}: {e}", log_path.display())));
                    continue;
                }
            };
            report.checked += 1;
            let ino = file_ino(&meta);
            let len = meta.len();
            if self.seen.get(seat).is_some_and(|c| c.ino == ino && c.len == len) {
                report.skipped += 1;
                continue;
            }
            if let Some(gap) = self.refused.get(seat).cloned() {
                match gap.kind {
                    RefusedKind::OpenLogGap {
                        ino: gap_ino,
                        scanned_end,
                        first_entry_seq,
                    } => {
                        if gap_ino == ino && len >= scanned_end {
                            match query_witness_latest(fabd, &gap.log_id, first_entry_seq, timeout) {
                                Ok(Some(k)) if k.saturating_add(1) < first_entry_seq => {
                                    if let Some(line) = self.standing_refusal_line(seat, &gap, now) {
                                        report.errors.push((seat.clone(), line));
                                    }
                                    continue;
                                }
                                Err(why) => {
                                    report.errors.push((seat.clone(), why));
                                    continue;
                                }
                                _ => {}
                            }
                        }
                    }
                    RefusedKind::ClosedSegment(ref seg) => {
                        let same_file = std::fs::symlink_metadata(&seg.seg_path)
                            .ok()
                            .filter(|m| m.file_type().is_file())
                            .is_some_and(|m| {
                                file_ino(&m) == seg.seg_ino
                                    && m.len() == seg.seg_len
                                    && file_mtime_ns(&m) == seg.seg_mtime_ns
                            });
                        let still_first_pending = same_file
                            && fleetd_infra::notary_chain::closed_segments_with_ranges(&log_path)
                                .ok()
                                .and_then(|segs| {
                                    segs.into_iter()
                                        .find(|(_, last, _)| seg.refused_kept.is_none_or(|k| *last > k))
                                })
                                .is_some_and(|(_, _, path)| path == seg.seg_path);
                        if still_first_pending {
                            match query_witness_latest(fabd, &gap.log_id, seg.seg_last, timeout) {
                                Ok(k) if k == seg.refused_kept => {
                                    if let Some(line) = self.standing_refusal_line(seat, &gap, now) {
                                        report.errors.push((seat.clone(), line));
                                    }
                                    continue;
                                }
                                Err(why) => {
                                    report.errors.push((seat.clone(), why));
                                    continue;
                                }
                                Ok(_) => {}
                            }
                        }
                    }
                }
                self.refused.remove(seat);
            }
            let outcome = if let Some(cursor) = self.seen.get(seat).cloned() {
                match self.process_seat_warm(seats_dir, seat, &log_path, &cursor, fabd, timeout) {
                    WarmAttempt::Done(out) => out,
                    WarmAttempt::FallbackCold => {
                        self.seen.remove(seat);
                        self.process_seat_cold(seats_dir, seat, &log_path, None, fabd, timeout)
                    }
                }
            } else {
                self.process_seat_cold(seats_dir, seat, &log_path, Some(len), fabd, timeout)
            };
            match outcome {
                SeatOutcome::Skipped => report.skipped += 1,
                SeatOutcome::Witnessed(seq) => report.witnessed.push((seat.clone(), seq)),
                SeatOutcome::Error(why) => report.errors.push((seat.clone(), why)),
            }
        }
        report
    }

    /// Run one periodic pass from `<global>/settings.json` over `<global>/seats`.
    /// Fast no-op when `notary.seats` is empty or `notary.witness_host` is unset.
    pub fn run_pass(&mut self, global: &Path) -> WitnessPassReport {
        let lookup = fleet_lookup(global);
        let seats = configured_notary_seats(&*lookup);
        if seats.is_empty() {
            return WitnessPassReport::default();
        }
        let has_host = lookup("notary.witness_host")
            .and_then(|v| v.as_str().map(str::to_owned))
            .is_some_and(|s| !s.trim().is_empty());
        if !has_host {
            return WitnessPassReport::default();
        }
        let fleet_home = global.parent().unwrap_or(global);
        let root = lookup("notary.witness_client_root")
            .and_then(|v| v.as_str().map(str::to_owned))
            .map(|s| super::expand(&s, fleet_home))
            .unwrap_or_default();
        let timeout = fleetd_infra::time::safe_duration_secs(DEFAULT_PUT_TIMEOUT_S);
        let fabd = match bind_with_lookup(Path::new(&root), Some(&*lookup)) {
            Ok(f) => f,
            Err(why) => {
                return WitnessPassReport {
                    errors: vec![("*".to_owned(), why)],
                    ..WitnessPassReport::default()
                };
            }
        };
        if fabd.pinned_pk().is_none() {
            return WitnessPassReport {
                errors: vec![(
                    "*".to_owned(),
                    "notary.witness_host is set without notary.witness_pk (not pinned)".to_owned(),
                )],
                ..WitnessPassReport::default()
            };
        }
        self.run_pass_with(&global.join("seats"), &seats, &*fabd, timeout)
    }
}

/// What the check was handed: the first and latest kept heads, or every one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    Endpoints,
    Every,
}

impl Read {
    pub fn word(self) -> &'static str {
        match self {
            Read::Endpoints => "endpoints",
            Read::Every => "every",
        }
    }
}

/// The rows, the witness's key (hex), its id, and what the rows are; or why none were read.
pub struct Rows {
    pub rows: Vec<Value>,
    pub pk: Option<String>,
    pub id: String,
    pub read: Read,
}

#[derive(Clone, Default)]
struct Held {
    through: i64,
    first: Option<Value>,
    last: Option<Value>,
    pk: Option<Value>,
    id: Option<Value>,
    scope: Option<Value>,
    count: Option<i64>,
}

/// What one witness read is keyed by: the client root, the fabd it binds, the project and repo it resolved, and the log.
type Scope = (String, String, String, String, String);

/// What this process holds of each witness it read, by scope (the client root, where it binds, the project and repo,
/// the log): a refill asks only for the heads past what it read.
#[derive(Default)]
pub struct Witnesses {
    held: Mutex<HashMap<Scope, Held>>,
}

fn count(v: Option<&Value>) -> Option<i64> {
    v.filter(|v| !v.is_boolean()).and_then(Value::as_i64)
}

fn reply_rows(v: &Value) -> Vec<Value> {
    v.get("rows").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn with_after(base: &Map<String, Value>, after: Option<i64>) -> Map<String, Value> {
    let mut ask = base.clone();
    if let Some(a) = after { ask.insert("after".into(), a.into()); }
    ask
}

/// `_store_behind`: the reply's own `latest` and `count` say the store no longer holds what was read.
fn store_behind(reply: &Value, through: i64, count_was: Option<i64>) -> bool {
    let behind_latest = reply.get("latest").is_some_and(|l| through >= 0 && (l.is_null() || count(Some(l)).is_some_and(|n| n < through)));
    behind_latest || matches!((count(reply.get("count")), count_was), (Some(kept), Some(was)) if kept < was)
}

fn check_pinned_pk(fabd: &dyn Fabd, rows: &Rows) -> Result<(), String> {
    let Some(expected) = fabd.pinned_pk() else { return Ok(()); };
    match rows.pk.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
        Some(ref got) if got == expected => Ok(()),
        Some(_) => Err("the witness could not be read: witness_pk does not match pinned notary.witness_pk".into()),
        None => Err("the witness could not be read: witness reply omitted witness_pk while notary.witness_pk is pinned".into()),
    }
}

/// A signed witness row names its log. Another log's rows are no answer about this one: the check passes over them, and a
/// status would still name the last of them as this log's witnessed head.
fn check_rows_log(rows: &[Value], log_id: &str) -> Result<(), String> {
    match rows.iter().all(|r| r.get("log").and_then(Value::as_str) == Some(log_id)) {
        true => Ok(()),
        false => Err("the witness could not be read: it answered with heads of another log".into()),
    }
}

impl Witnesses {
    pub(super) fn census(&self) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{bytes_of, peek, Reading};
        let reading = Reading::new("front.notary.witnesses", "notary/witness.rs:Witnesses::held", "one held cursor per witness scope");
        match peek(&self.held) {
            Ok(held) => {
                let mut total = (held.capacity() * (std::mem::size_of::<(Scope, Held)>() + 1)) as u64;
                for ((a, b, c, d, e), h) in held.iter() {
                    total = total.saturating_add((a.capacity() + b.capacity() + c.capacity() + d.capacity() + e.capacity()) as u64);
                    for v in [&h.first, &h.last, &h.pk, &h.id, &h.scope].into_iter().flatten() {
                        total = total.saturating_add(bytes_of(v));
                    }
                }
                reading.entries(held.len()).bytes(total)
            }
            Err(why) => reading.skipped(why),
        }
    }

    pub fn rows(&self, root: &str, log_id: &str, every: bool, pages: usize, budget: Duration) -> Result<Rows, String> {
        self.rows_with_lookup(root, log_id, every, pages, budget, None)
    }

    /// As [`Self::rows`], passing the fleet settings lookup so `notary.witness_*` and `gateway.fabd_place` resolve live.
    pub fn rows_with_lookup(
        &self,
        root: &str,
        log_id: &str,
        every: bool,
        pages: usize,
        budget: Duration,
        setting: Option<&Lookup>,
    ) -> Result<Rows, String> {
        let root_path = Path::new(root);
        let has_host_setting = setting
            .and_then(|f| f("notary.witness_host"))
            .and_then(|v| v.as_str().map(str::to_owned))
            .is_some_and(|s| !s.trim().is_empty());
        if (root.is_empty() || config_file_in(root_path).is_none()) && !has_host_setting {
            return Err("no witness is read (notary.witness_client_root names no fab client root here)".into());
        }
        let has_host = has_host_setting || (setting.is_none() && read_witness_defaults(root_path, None).host.is_some());
        let fabd = bind_with_lookup(root_path, setting).map_err(|e| format!("the witness could not be read: {e}"))?;
        if has_host && fabd.pinned_pk().is_none() {
            return Err(
                "the witness could not be read: notary.witness_host is set without notary.witness_pk (not pinned)"
                    .into(),
            );
        }
        self.read(&*fabd, root, log_id, every, pages, budget)
    }

    pub fn read(&self, fabd: &dyn Fabd, root: &str, log_id: &str, every: bool, pages: usize, budget: Duration) -> Result<Rows, String> {
        let unread = |e: CallError| format!("the witness could not be read: {}", format_call_error(&e));
        let base = match json!({"op": "witness.heads", "project": fabd.project(), "repo": fabd.repo(), "log": log_id}) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        if every {
            let reply = witness_every(fabd, &base, budget).map_err(unread)?;
            let out = rows_of(&reply, reply_rows(&reply), Read::Every);
            check_pinned_pk(fabd, &out)?;
            check_rows_log(&out.rows, log_id)?;
            return Ok(out);
        }
        let key = (root.to_string(), fabd.place(), fabd.project(), fabd.repo(), log_id.to_string());
        let mut h = self.held.lock().ok().and_then(|m| m.get(&key).cloned()).unwrap_or(Held { through: -1, ..Held::default() });
        let (started, mut cut_short, mut held_any) = (Instant::now(), true, h.first.is_some() || h.scope.is_some());
        for _ in 0..pages {
            let left = budget.saturating_sub(started.elapsed());
            if left.is_zero() { break; }
            let reply = match fabd.call(&with_after(&base, Some(h.through)), left) {
                Ok(r) => r,
                Err(CallError::TimedOut(_)) if h.through >= 0 => break,
                Err(CallError::Refused(why)) if why.contains("unknown witness.heads field") => {
                    let left = budget.saturating_sub(started.elapsed());
                    if left.is_zero() { break; }
                    let whole = match fabd.call(&base, left) {
                        Ok(r) => r,
                        Err(CallError::TimedOut(_)) if h.through >= 0 => break,
                        Err(e) => return Err(unread(e)),
                    };
                    let out = rows_of(&whole, reply_rows(&whole), Read::Every);
                    check_pinned_pk(fabd, &out)?;
                    check_rows_log(&out.rows, log_id)?;
                    return Ok(out);
                }
                Err(e) => return Err(unread(e)),
            };
            if let Some(expected) = fabd.pinned_pk() {
                match reply.get("witness_pk").and_then(Value::as_str).map(|s| s.trim().to_ascii_lowercase()) {
                    Some(ref got) if got == expected => {}
                    Some(_) => {
                        self.forget(&key);
                        return Err("the witness could not be read: witness_pk does not match pinned notary.witness_pk".into());
                    }
                    None => {
                        self.forget(&key);
                        return Err("the witness could not be read: witness reply omitted witness_pk while notary.witness_pk is pinned".into());
                    }
                }
            }
            if let Err(why) = check_rows_log(&reply_rows(&reply), log_id) {
                self.forget(&key);
                return Err(why);
            }
            let named = reply.get("scope").filter(|s| s.is_object()).cloned();
            let other_key = h.pk.is_some() && reply.get("witness_pk") != h.pk.as_ref();
            if other_key || ((held_any || h.first.is_some()) && named != h.scope) || store_behind(&reply, h.through, h.count) {
                // Another witness key, other project and repo ids, or a store wiped or replaced under the same key: what
                // was held is not this store's, and the store is read from its first.
                self.forget(&key);
                h = Held { through: -1, ..Held::default() };
                held_any = false;
                continue;
            }
            (h.pk, h.id, h.scope) = (reply.get("witness_pk").cloned(), reply.get("witness").cloned(), named);
            if let Some(c) = count(reply.get("count")) { h.count = Some(c); }
            let rows: Vec<Value> = reply_rows(&reply).into_iter().filter(|r| count(r.get("seq")).is_some()).collect();
            if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
                h.first.get_or_insert_with(|| first.clone());
                h.last = Some(last.clone());
                h.through = count(last.get("seq")).unwrap_or(h.through);
            }
            if h.scope.is_some() {
                held_any = true;
                if let Ok(mut m) = self.held.lock() { m.insert(key.clone(), h.clone()); }
            }
            if reply.get("more").is_none_or(|m| m != &Value::Bool(true)) || rows.is_empty() {
                cut_short = false;
                break;
            }
        }
        if cut_short {
            return Err(format!(
                "the witness is still being read: its kept heads are read through entry {} so far, {pages} pages a status; {}",
                h.through,
                if h.scope.is_some() {
                    "the next status goes on from there".to_string()
                } else {
                    format!("this fabd does not name the project and repo it resolved, so nothing is held between statuses and a store past {pages} pages is never read whole here (a fabd with witness scope ids is)")
                }
            ));
        }
        let mut rows: Vec<Value> = [h.first, h.last].into_iter().flatten().collect();
        if rows.len() == 2 && rows[0] == rows[1] { rows.truncate(1); }
        let out = rows_of(&json!({"witness_pk": h.pk, "witness": h.id}), rows, Read::Endpoints);
        check_pinned_pk(fabd, &out)?;
        Ok(out)
    }

    fn forget(&self, key: &Scope) {
        if let Ok(mut m) = self.held.lock() { m.remove(key); }
    }
}

fn rows_of(reply: &Value, rows: Vec<Value>, read: Read) -> Rows {
    let id = match reply.get("witness") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "None".into(),
        Some(other) => other.to_string(),
    };
    Rows { rows, pk: reply.get("witness_pk").and_then(Value::as_str).map(str::to_owned), id, read }
}

pub fn witness_every(fabd: &dyn Fabd, base: &Map<String, Value>, budget: Duration) -> Result<Value, CallError> {
    let (mut rows, mut tail) = (Vec::<Value>::new(), Vec::<Value>::new());
    let (mut first, mut after, mut through_was) = (None::<Value>, None::<i64>, None::<i64>);
    for page_no in 1..=100_000u64 {
        let reply = fabd.call(&with_after(base, after), budget)?;
        match &first {
            None => first = Some(reply.clone()),
            Some(f) if reply.get("witness_pk") != f.get("witness_pk") || reply.get("scope") != f.get("scope") => {
                return Err(CallError::Invalid("the witness's key or scope changed between pages".into()));
            }
            _ => {}
        }
        let fresh: Vec<Value> = reply_rows(&reply).into_iter().filter(|r| !tail.contains(r)).collect();
        rows.extend(fresh.iter().cloned());
        if !fleetd_infra::json::truthy_opt(reply.get("more")) {
            let mut whole = first.unwrap_or_default();
            if let Value::Object(m) = &mut whole {
                m.remove("through");
                if let Some(seq) = rows.last().and_then(|r| r.get("seq")).cloned() { m.insert("through".into(), seq); }
                m.extend([("rows".into(), Value::Array(rows)), ("more".into(), false.into()), ("pages".into(), page_no.into())]);
            }
            return Ok(whole);
        }
        let Some(through) = count(reply.get("through")).filter(|t| through_was.is_none_or(|w| *t >= w)) else {
            return Err(CallError::Invalid(format!("the witness's pages do not move forward past entry {}", through_was.map_or("None".into(), |w| w.to_string()))));
        };
        if reply.get("whole_entries") == Some(&Value::Bool(true)) {
            if Some(through) == through_was {
                return Err(CallError::Invalid(format!("the witness's pages do not move forward past entry {through}")));
            }
            (tail, after) = (Vec::new(), Some(through));
        } else {
            if Some(through) == through_was && fresh.is_empty() {
                return Err(CallError::Invalid(format!("this fabd can end a page between two rows of one entry, and its page past entry {through} brought nothing new: whether it holds another row for that entry cannot be shown")));
            }
            let carried = if Some(through) == through_was { tail } else { Vec::new() };
            tail = carried.into_iter().chain(fresh).filter(|r| count(r.get("seq")) == Some(through)).collect();
            after = Some(through.checked_sub(1).ok_or_else(|| CallError::Invalid(format!("the witness's page cursor {through} is out of range")))?);
        }
        through_was = Some(through);
    }
    Err(CallError::Invalid("the witness answered more than 100000 pages".into()))
}


/// A witness row as the check reads it.
pub fn py(rows: &[Value]) -> Vec<PyJson> {
    rows.iter().map(PyJson::from).collect()
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ExtremeThrough(AtomicBool);

    impl Fabd for ExtremeThrough {
        fn place(&self) -> String { "p".into() }
        fn project(&self) -> String { "proj".into() }
        fn repo(&self) -> String { "repo".into() }
        fn call(&self, _request: &Map<String, Value>, _timeout: Duration) -> Result<Value, CallError> {
            if !self.0.swap(true, Ordering::SeqCst) {
                Ok(serde_json::json!({
                    "witness": "w",
                    "witness_pk": "00",
                    "more": true,
                    "through": i64::MIN,
                    "rows": [{"seq": i64::MIN}],
                }))
            } else {
                Ok(serde_json::json!({"witness": "w", "witness_pk": "00", "more": false, "rows": []}))
            }
        }
    }

    #[test]
    fn witness_every_rejects_i64_min_through_without_panic() {
        let fabd = ExtremeThrough(AtomicBool::new(false));
        let res = witness_every(&fabd, &Map::new(), Duration::from_secs(1));
        assert!(
            matches!(res, Err(CallError::Invalid(_))),
            "i64::MIN through cursor must fail closed as Invalid, not panic: {res:?}"
        );
    }

    #[test]
    fn ssh_witness_command_seam_framing_paging_refusal_codes_timeout_and_nonzero_exit() {
        use std::os::unix::fs::PermissionsExt;

        let d = std::env::temp_dir().join(format!(
            "g5-ssh-witness-unit-{}-{}",
            std::process::id(),
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        std::fs::create_dir_all(&d).unwrap();
        let write_sh = |name: &str, body: &str| -> PathBuf {
            let p = d.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        // 1. Real stdin/stdout JSON framing + scope paging resume + strict witness.heads allowlist.
        let state_file = d.join("page_calls.txt");
        let pager = write_sh(
            "pager.py",
            &format!(
                "#!/usr/bin/env python3\nimport json, sys, pathlib\nreq = json.load(sys.stdin)\nassert set(req.keys()) <= {{'op','project','repo','log','after'}}, f'extra keys: {{req}}'\nstate = pathlib.Path({:?})\ncalls = state.read_text().splitlines() if state.exists() else []\ncalls.append(json.dumps(req, sort_keys=True))\nstate.write_text('\\n'.join(calls) + '\\n')\nafter = req.get('after', -1)\nif after < 1:\n  rep = {{'ok': True, 'witness': 'notary-witness:test', 'witness_pk': 'aa', 'param': '128s', 'scope': {{'project': 'notary', 'repo': 'seats'}}, 'whole_entries': True, 'count': 2, 'latest': 2, 'through': 1, 'more': True, 'rows': [{{'log': req['log'], 'seq': 1, 'fp': '11'}}]}}\nelse:\n  rep = {{'ok': True, 'witness': 'notary-witness:test', 'witness_pk': 'aa', 'param': '128s', 'scope': {{'project': 'notary', 'repo': 'seats'}}, 'whole_entries': True, 'count': 2, 'latest': 2, 'through': 2, 'more': False, 'rows': [{{'log': req['log'], 'seq': 2, 'fp': '22'}}]}}\nprint(json.dumps(rep))\n",
                state_file
            ),
        );
        let w = SshWitness::with_command(&pager, vec![], "notary", "seats");
        let store = Witnesses::default();
        let err = store.read(&w, "root", "L1", false, 1, Duration::from_secs(5)).err().unwrap();
        assert!(err.contains("read through entry 1 so far"), "{err}");
        let got = store.read(&w, "root", "L1", false, 4, Duration::from_secs(5)).unwrap();
        assert_eq!(got.id, "notary-witness:test");
        assert_eq!(got.rows.len(), 2);
        assert_eq!(got.rows[0]["seq"], json!(1));
        assert_eq!(got.rows[1]["seq"], json!(2));
        let recorded: Vec<Value> = std::fs::read_to_string(&state_file)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0]["after"], json!(-1));
        assert_eq!(recorded[1]["after"], json!(1));

        // 2. All 4 exact notary-witness refusal codes (`{"ok":false,"code":"...","msg":"..."}` with exit 0).
        for (code_str, expected_code) in [
            ("INVALID", WitnessRefusalCode::Invalid),
            ("WITNESS_REFUSED", WitnessRefusalCode::WitnessRefused),
            ("WITNESS_FULL", WitnessRefusalCode::WitnessFull),
            ("WITNESS_DAMAGED", WitnessRefusalCode::WitnessDamaged),
        ] {
            let reply_json = json!({
                "ok": false,
                "code": code_str,
                "msg": format!("reason for {code_str}")
            })
            .to_string();
            let refuser = write_sh(
                &format!("refuse-{code_str}.sh"),
                &format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{reply_json}'\nexit 0\n"),
            );
            let rw = SshWitness::with_command(&refuser, vec![], "notary", "seats");
            let err = rw.call(&Map::new(), Duration::from_secs(5)).expect_err("ok:false must refuse");
            assert_eq!(err.refusal_code(), Some(expected_code), "{code_str}: {err:?}");
            assert!(
                matches!(&err, CallError::Refused(s) if s.starts_with(code_str) && s.contains(&format!("reason for {code_str}"))),
                "{code_str}: {err:?}"
            );
        }

        // 3. Non-JSON stdout on exit 0 -> CallError::Invalid (never ok:true).
        let bad_json = write_sh("bad-json.sh", "#!/bin/sh\ncat >/dev/null\nprintf 'not-json\\n'\nexit 0\n");
        let bw = SshWitness::with_command(&bad_json, vec![], "notary", "seats");
        assert!(matches!(bw.call(&Map::new(), Duration::from_secs(5)), Err(CallError::Invalid(_))));

        // 4. Timeout -> CallError::TimedOut.
        let sleeper = write_sh("sleep.sh", "#!/bin/sh\nexec sleep 30\n");
        let tw = SshWitness::with_command(&sleeper, vec![], "notary", "seats");
        assert!(matches!(tw.call(&Map::new(), Duration::from_millis(200)), Err(CallError::TimedOut(_))));

        // 5. Non-zero exit -> CallError::Unreachable (even if stdout prints ok:true).
        let ok_line = json!({"ok": true}).to_string();
        let failer = write_sh(
            "fail.sh",
            &format!("#!/bin/sh\nprintf '%s\\n' '{ok_line}'\necho 'ssh connect failed' >&2\nexit 255\n"),
        );
        let fw = SshWitness::with_command(&failer, vec![], "notary", "seats");
        let res = fw.call(&Map::new(), Duration::from_secs(5));
        assert!(
            matches!(&res, Err(CallError::Unreachable(msg)) if msg.contains("255") && msg.contains("ssh connect failed")),
            "non-zero exit must map to CallError::Unreachable, got: {res:?}"
        );

        // 6. Strict witness.put allowlist (with & without box_pk) + unchanged reply.
        let req_file = d.join("put_req.json");
        let putter = write_sh(
            "putter.py",
            &format!(
                "#!/usr/bin/env python3\nimport json, sys, pathlib\nreq = json.load(sys.stdin)\nallowed = {{'op','project','repo','log','head','rows','box_pk'}}\nextra = set(req.keys()) - allowed\nif extra:\n  print(json.dumps({{'ok': False, 'code': 'INVALID', 'msg': f'unknown fields: {{sorted(extra)}}'}}))\n  sys.exit(0)\npathlib.Path({:?}).write_text(json.dumps(req, sort_keys=True))\nif 'box_pk' in req:\n  print(json.dumps({{'ok': True, 'row': {{'k': 'w', 'log': req['log'], 'seq': req['head']['seq']}}}}))\nelse:\n  print(json.dumps({{'ok': True, 'unchanged': 'same head', 'row': {{'k': 'w', 'log': req['log'], 'seq': req['head']['seq']}}}}))\n",
                req_file
            ),
        );
        let put_cmd = SshWitness::with_command(&putter, vec![], "notary", "seats");
        let first_stdin = json!({
            "head": {"k": "h", "log": "log-99", "box": "seat-a", "seq": 7, "fp": "ab", "t": 10.0, "sig": "AA=="},
            "box_pk": "11".repeat(32),
            "rows": [{"k": "g", "seq": 0, "log": "log-99"}],
            "unexpected_extra": "must-be-stripped"
        });
        let r1 = witness_put_with(&put_cmd, first_stdin.to_string().as_bytes(), Duration::from_secs(5)).unwrap();
        assert_eq!(r1["ok"], json!(true));
        let sent1: Value = serde_json::from_str(&std::fs::read_to_string(&req_file).unwrap()).unwrap();
        assert_eq!(sent1["op"], json!("witness.put"));
        assert_eq!(sent1["log"], json!("log-99"));
        assert_eq!(sent1["project"], json!("notary"));
        assert_eq!(sent1["repo"], json!("seats"));
        assert!(sent1.get("unexpected_extra").is_none());

        let second_stdin = json!({
            "head": {"k": "h", "log": "log-99", "box": "seat-a", "seq": 7, "fp": "ab", "t": 10.0, "sig": "AA=="},
            "rows": []
        });
        let r2 = witness_put_with(&put_cmd, second_stdin.to_string().as_bytes(), Duration::from_secs(5)).unwrap();
        assert_eq!(r2["unchanged"], json!("same head"));
        let sent2: Value = serde_json::from_str(&std::fs::read_to_string(&req_file).unwrap()).unwrap();
        assert!(sent2.get("box_pk").is_none());

        // 7. Pinned witness_pk: match succeeds, mismatch fails closed.
        let pinned_ok = SshWitness::with_command(&pager, vec![], "notary", "seats").with_pinned_pk("AA");
        assert_eq!(pinned_ok.pinned_pk(), Some("aa"));
        assert_eq!(
            Witnesses::default().read(&pinned_ok, "root-pin", "L1", false, 4, Duration::from_secs(5)).unwrap().pk.as_deref(),
            Some("aa")
        );
        let pinned_bad = SshWitness::with_command(&pager, vec![], "notary", "seats").with_pinned_pk("bb");
        let bad_err = Witnesses::default().read(&pinned_bad, "root-pin-bad", "L1", false, 4, Duration::from_secs(5)).err().unwrap();
        assert!(bad_err.contains("witness_pk does not match pinned notary.witness_pk"), "{bad_err}");

        // 8. Legacy FabdFrame opt-in still works when explicitly configured.
        let framed_sh = write_sh(
            "framed.py",
            "#!/usr/bin/env python3\nimport json, struct, sys\ndef rf():\n  n = struct.unpack('>I', sys.stdin.buffer.read(4))[0]\n  return json.loads(sys.stdin.buffer.read(n).decode())\ndef wf(o):\n  b = json.dumps(o).encode()\n  sys.stdout.buffer.write(struct.pack('>I', len(b)) + b)\n  sys.stdout.buffer.flush()\nassert rf()['op'] == 'hello'\nwf({'ok': True})\nreq = rf()\nwf({'ok': True, 'echo': req['op']})\n",
        );
        let framed = SshWitness::with_command(&framed_sh, vec![], "notary", "seats").with_framing(WireFraming::FabdFrame);
        let mut ask_m = Map::new();
        ask_m.insert("op".into(), json!("witness.heads"));
        let framed_rep = framed.call(&ask_m, Duration::from_secs(5)).expect("FabdFrame opt-in");
        assert_eq!(framed_rep["echo"], json!("witness.heads"));

        let _ = std::fs::remove_dir_all(&d);
    }

    fn make_test_notary_log(tag: &str, seat: &str) -> (PathBuf, PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!(
            "g5-witness-{tag}-{}-{}",
            std::process::id(),
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        let seats_dir = d.join("seats");
        let notary_dir = seats_dir.join(seat).join("notary");
        std::fs::create_dir_all(&notary_dir).unwrap();
        let log_path = notary_dir.join("notary.jsonl");
        (d, seats_dir, log_path)
    }

    #[test]
    fn warm_cursor_partial_batch_resume_and_non_contiguous_fallback() {
        use std::io::Write;

        struct RecordingWitness {
            fail_next: AtomicBool,
            seen_first_seqs: Mutex<Vec<i64>>,
        }

        impl Fabd for RecordingWitness {
            fn place(&self) -> String { "rec://test".into() }
            fn project(&self) -> String { "notary".into() }
            fn repo(&self) -> String { "seats".into() }
            fn call(&self, req: &Map<String, Value>, _timeout: Duration) -> Result<Value, CallError> {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Err(CallError::Unreachable("transient witness error".into()));
                }
                let rows = req.get("rows").and_then(Value::as_array).unwrap();
                let first_seq = rows.first().and_then(|r| r.get("seq")).and_then(Value::as_i64).unwrap_or(-1);
                self.seen_first_seqs.lock().unwrap().push(first_seq);
                let head_seq = req.get("head").and_then(|h| h.get("seq")).and_then(Value::as_i64).unwrap_or(0);
                Ok(json!({"ok": true, "seq": head_seq}))
            }
        }

        let seat = "partial-seat";
        let (d, seats_dir, log_path) = make_test_notary_log("cursor-unit", seat);

        // Write genesis + 3 entries + heads at seq 1 and seq 3.
        let mut f = std::fs::File::create(&log_path).unwrap();
        writeln!(f, "{}", json!({"k": "g", "seq": 0, "log": "L-part", "pk": "aabb"})).unwrap();
        writeln!(f, "{}", json!({"k": "e", "seq": 1, "prev": "00", "body": {"x": 1}})).unwrap();
        writeln!(f, "{}", json!({"k": "h", "log": "L-part", "seq": 1, "fp": "11", "sig": "aa"})).unwrap();
        let offset_before_e2 = f.metadata().unwrap().len();
        writeln!(f, "{}", json!({"k": "e", "seq": 2, "prev": "11", "body": {"x": 2}})).unwrap();
        writeln!(f, "{}", json!({"k": "e", "seq": 3, "prev": "22", "body": {"x": 3}})).unwrap();
        writeln!(f, "{}", json!({"k": "h", "log": "L-part", "seq": 3, "fp": "33", "sig": "bb"})).unwrap();
        f.flush().unwrap();

        let (mut file, scan) = scan_cold_log(&log_path).unwrap().unwrap();
        assert_eq!(next_cursor_offset(&scan, 1), offset_before_e2);
        assert_eq!(next_cursor_offset(&scan, 3), scan.scanned_end);

        // Simulate cursor parked after partial batch at seq 1 (len = 0, offset = offset_before_e2).
        let tail = read_tail_sha256(&mut file, offset_before_e2).unwrap();
        let mut watcher = SeatWitnessLoop::default();
        watcher.seen.insert(
            seat.to_owned(),
            WitnessCursor {
                log_id: "L-part".into(),
                box_pk: "aabb".into(),
                ino: scan.ino,
                len: 0,
                offset: offset_before_e2,
                tail_sha256: tail,
                witnessed_seq: 1,
                latest_entry_seq: 3,
                latest_head_seq: Some(3),
            },
        );

        let rec = RecordingWitness {
            fail_next: AtomicBool::new(false),
            seen_first_seqs: Mutex::new(Vec::new()),
        };
        let seats = vec![seat.to_owned()];
        let rep = watcher.run_pass_with(&seats_dir, &seats, &rec, Duration::from_secs(5));
        assert!(rep.errors.is_empty(), "{rep:?}");
        assert_eq!(rep.witnessed, vec![(seat.to_owned(), 3)]);
        assert_eq!(*rec.seen_first_seqs.lock().unwrap(), vec![2], "must resume at seq 2 without rescanning genesis");
        let cur = watcher.seen.get(seat).unwrap();
        assert_eq!(cur.offset, scan.scanned_end);
        assert_eq!(cur.len, scan.scanned_end);

        // Non-contiguous seq (jump from 3 to 5) must fail closed in try_scan_warm_log -> Ok(None).
        let mut app = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        writeln!(app, "{}", json!({"k": "e", "seq": 5, "prev": "44", "body": {"x": 5}})).unwrap();
        writeln!(app, "{}", json!({"k": "h", "log": "L-part", "seq": 5, "fp": "55", "sig": "cc"})).unwrap();
        app.flush().unwrap();
        assert!(
            try_scan_warm_log(&log_path, cur).unwrap().is_none(),
            "non-contiguous entry seq must invalidate warm cursor"
        );

        // Transient fabd error must clear cursor.
        rec.fail_next.store(true, Ordering::SeqCst);
        let rep_err = watcher.run_pass_with(&seats_dir, &seats, &rec, Duration::from_secs(5));
        assert_eq!(rep_err.errors.len(), 1);
        assert!(!watcher.seen.contains_key(seat), "fabd error must clear cursor");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// danger: stuck: cold witness passes re-read multi-MiB notary logs from byte 0 when unreachable, already caught up, or holding a RefusedGap
    #[cfg(target_os = "linux")]
    #[test]
    fn cold_large_log_probes_witness_before_full_scan_and_preserves_refused_gap() {
        use std::io::Write;
        use std::sync::atomic::{AtomicI64, AtomicU8};

        // mode: 0 = unreachable, 1 = caught-up (latest = latest_seq), 2 = gap-refused (latest = 10)
        struct ProbeWitness {
            mode: AtomicU8,
            latest: AtomicI64,
            puts: AtomicI64,
        }
        impl Fabd for ProbeWitness {
            fn place(&self) -> String { "probe://test".into() }
            fn project(&self) -> String { "notary".into() }
            fn repo(&self) -> String { "seats".into() }
            fn call(&self, req: &Map<String, Value>, _timeout: Duration) -> Result<Value, CallError> {
                match self.mode.load(Ordering::SeqCst) {
                    0 => Err(CallError::Unreachable("ssh: No route to host".into())),
                    1 => {
                        if req.get("op").and_then(Value::as_str) == Some("witness.heads") {
                            return Ok(json!({"ok": true, "latest": self.latest.load(Ordering::SeqCst), "rows": []}));
                        }
                        self.puts.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"ok": true, "seq": self.latest.load(Ordering::SeqCst)}))
                    }
                    _ => {
                        if req.get("op").and_then(Value::as_str) == Some("witness.heads") {
                            return Ok(json!({"ok": true, "latest": 10, "rows": []}));
                        }
                        Err(CallError::Refused("WITNESS_REFUSED: entry 100 does not follow entry 10".into()))
                    }
                }
            }
        }

        let seat = "big-seat";
        let (d, seats_dir, log_path) = make_test_notary_log("large-probe", seat);

        // Build > 4.2 MiB log (> MAX_WITNESS_SEAT_ROWS_BYTES) starting at seq 100.
        let pad = "p".repeat(4000);
        let mut f = std::fs::File::create(&log_path).unwrap();
        writeln!(f, "{}", json!({"k": "g", "seq": 0, "log": "L-big", "pk": "aabb"})).unwrap();
        let last_seq = 1200i64;
        for seq in 100..=last_seq {
            writeln!(f, "{}", json!({"k": "e", "seq": seq, "prev": "00", "body": {"pad": pad}})).unwrap();
            if seq == 100 {
                writeln!(f, "{}", json!({"k": "h", "log": "L-big", "seq": seq, "fp": "ee", "sig": "aa"})).unwrap();
            }
        }
        writeln!(f, "{}", json!({"k": "h", "log": "L-big", "seq": last_seq, "fp": "ff", "sig": "aa"})).unwrap();
        f.flush().unwrap();
        let file_len = std::fs::metadata(&log_path).unwrap().len();
        assert!(file_len > MAX_WITNESS_SEAT_ROWS_BYTES as u64, "log must exceed 4 MiB, got {file_len}");

        let w = ProbeWitness { mode: AtomicU8::new(0), latest: AtomicI64::new(last_seq), puts: AtomicI64::new(0) };
        let seats = vec![seat.to_owned()];
        let mut watcher = SeatWitnessLoop::default();

        // 1. Unreachable witness: 2 passes must NOT cold-scan the 4.4 MiB log (< 256 KiB total).
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let e1 = watcher.run_pass_with(&seats_dir, &seats, &w, Duration::from_secs(5));
        let e2 = watcher.run_pass_with(&seats_dir, &seats, &w, Duration::from_secs(5));
        let unreach_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert_eq!(e1.errors.len(), 1);
        assert_eq!(e2.errors.len(), 1);
        assert!(unreach_read < 256 * 1024, "2 unreachable passes read {unreach_read} B (must be < 256 KiB)");

        // 2. Already caught-up witness: cold pass must probe and cache cursor (< 256 KiB, 0 puts).
        w.mode.store(1, Ordering::SeqCst);
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let rep_ok = watcher.run_pass_with(&seats_dir, &seats, &w, Duration::from_secs(5));
        let caught_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(rep_ok.errors.is_empty(), "{rep_ok:?}");
        assert_eq!(rep_ok.witnessed, vec![(seat.to_owned(), last_seq)]);
        assert_eq!(w.puts.load(Ordering::SeqCst), 0);
        assert!(caught_read < 256 * 1024, "caught-up cold pass read {caught_read} B (must be < 256 KiB)");
        assert!(watcher.seen.contains_key(seat));

        // 3. RefusedGap survives a temporary unreachable tick without rescanning.
        let mut watcher2 = SeatWitnessLoop::default();
        w.mode.store(2, Ordering::SeqCst);
        let rep_gap = watcher2.run_pass_with(&seats_dir, &seats, &w, Duration::from_secs(5));
        assert_eq!(rep_gap.errors.len(), 1);
        assert!(watcher2.refused.contains_key(seat), "expected RefusedGap recorded");
        w.mode.store(0, Ordering::SeqCst);
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let rep_down = watcher2.run_pass_with(&seats_dir, &seats, &w, Duration::from_secs(5));
        let gap_down_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert_eq!(rep_down.errors.len(), 1);
        assert!(watcher2.refused.contains_key(seat), "RefusedGap must survive transient unreachable error");
        assert!(gap_down_read < 64 * 1024, "RefusedGap unreachable pass read {gap_down_read} B");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn socket_witness_prove_socket_enforces_timeout_on_stalled_ssh_keygen() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let dir = std::env::temp_dir().join(format!(
            "fleetd-witness-keygen-timeout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("keygen.pid");
        let keygen_stub = dir.join("ssh-keygen");
        std::fs::write(
            &keygen_stub,
            format!("#!/bin/sh\necho $$ > {}\nexec sleep 60\n", pid_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&keygen_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let id_path = dir.join("id_rsa");
        let pub_path = dir.join("id_rsa.pub");
        let sock_path = dir.join("fabd.sock");
        std::fs::write(&id_path, "not-a-valid-ed25519-key-fixture\n").unwrap();
        std::fs::write(&pub_path, "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQ test@host\n").unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                let _: Result<Value, _> = read_frame(&mut stream, MAX_FRAME_BYTES);
                let _ = write_frame(
                    &mut stream,
                    &json!({"ok": true, "domain_id": "test-domain", "challenge": "chal-123"}),
                    MAX_FRAME_BYTES,
                );
                let _ = release_rx.recv_timeout(crate::testwait::patience());
            }
        });
        let witness = SocketWitness {
            socket: sock_path,
            identity: Some(id_path),
            project: "notary".into(),
            repo: "seats".into(),
            pinned_pk: None,
        };
        let req = json!({"op": "ping"}).as_object().cloned().unwrap();
        let (tx, rx) = mpsc::channel();
        let stub = keygen_stub.clone();
        std::thread::spawn(move || {
            let _ = tx.send(witness.call_with_keygen(&req, Duration::from_millis(250), stub.as_os_str()));
        });
        let res = rx
            .recv_timeout(crate::testwait::patience())
            .expect("socket witness hung past timeout");
        let _ = release_tx.send(());
        let _ = server.join();
        assert!(matches!(res, Err(CallError::TimedOut(_))), "expected TimedOut, got: {res:?}");
        let pid = crate::testwait::until("ssh-keygen stub pid recorded", || {
            std::fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse::<i32>().ok())
        });
        let dead = crate::testwait::seen(|| {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            matches!(state, None | Some('Z') | Some('X'))
        })
        .is_some();
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        assert!(dead, "stalled ssh-keygen {pid} must be killed at timeout");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: witness-refused closed rotated segment is rescanned from byte 0 every 60s pass
    #[cfg(target_os = "linux")]
    #[test]
    fn closed_segment_witness_refusal_avoids_rescan_until_segment_or_witness_changes() {
        use std::io::Write;
        use std::sync::atomic::{AtomicI64, AtomicU8};

        struct SegWitness { mode: AtomicU8, latest: AtomicI64, puts: AtomicI64 }
        impl Fabd for SegWitness {
            fn place(&self) -> String { "seg://test".into() }
            fn project(&self) -> String { "notary".into() }
            fn repo(&self) -> String { "seats".into() }
            fn call(&self, req: &Map<String, Value>, _timeout: Duration) -> Result<Value, CallError> {
                let is_heads = req.get("op").and_then(Value::as_str) == Some("witness.heads");
                match self.mode.load(Ordering::SeqCst) {
                    1 => Err(CallError::Unreachable("ssh: transient".into())),
                    0 if !is_heads => {
                        self.puts.fetch_add(1, Ordering::SeqCst);
                        Err(CallError::Refused("WITNESS_REFUSED: entry 101 does not follow entry 100".into()))
                    }
                    _ if is_heads => Ok(json!({"ok": true, "latest": self.latest.load(Ordering::SeqCst), "rows": []})),
                    _ => {
                        self.puts.fetch_add(1, Ordering::SeqCst);
                        let seq = req.get("head").and_then(|h| h.get("seq")).and_then(Value::as_i64).unwrap_or(701);
                        self.latest.store(seq, Ordering::SeqCst);
                        Ok(json!({"ok": true, "seq": seq}))
                    }
                }
            }
        }

        let seat = "rot-seat";
        let (d, seats_dir, log_path) = make_test_notary_log("closed-seg-refused", seat);
        let seg_path = log_path.with_file_name("notary.jsonl.101-700");
        let pad = "q".repeat(4000);
        let mut sf = std::fs::File::create(&seg_path).unwrap();
        writeln!(sf, "{}", json!({"k":"g","seq":0,"log":"L-rot","pk":"aabb"})).unwrap();
        for seq in 101..=700i64 {
            writeln!(sf, "{}", json!({"k":"e","seq":seq,"prev":"00","body":{"p":pad}})).unwrap();
        }
        writeln!(sf, "{}", json!({"k":"h","log":"L-rot","seq":700,"fp":"ff","sig":"aa"})).unwrap();
        let mut of = std::fs::File::create(&log_path).unwrap();
        writeln!(of, "{}", json!({"k":"g","seq":0,"log":"L-rot","pk":"aabb"})).unwrap();
        writeln!(of, "{}", json!({"k":"e","seq":701,"prev":"ff","body":{"x":1}})).unwrap();
        writeln!(of, "{}", json!({"k":"h","log":"L-rot","seq":701,"fp":"ee","sig":"bb"})).unwrap();
        drop((sf, of));

        let w = SegWitness { mode: AtomicU8::new(0), latest: AtomicI64::new(100), puts: AtomicI64::new(0) };
        let seats = vec![seat.to_owned()];
        let mut loop_w = SeatWitnessLoop::default();
        let dt = Duration::from_secs(5);
        assert!(loop_w.run_pass_with(&seats_dir, &seats, &w, dt).errors[0].1.starts_with("WITNESS_REFUSED:"));
        assert_eq!(w.puts.load(Ordering::SeqCst), 1);

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let t0 = fleetd_infra::time::now_epoch();
        let r2 = loop_w.run_pass_with_at(&seats_dir, &seats, &w, dt, t0 + 60.0);
        let r3 = loop_w.run_pass_with_at(&seats_dir, &seats, &w, dt, t0 + 120.0);
        // The same refusal stays the same: said once when found (the first pass above), then once a day.
        assert!(r2.errors.is_empty() && r3.errors.is_empty(), "{r2:?} {r3:?}");
        assert_eq!(w.puts.load(Ordering::SeqCst), 1);
        assert!(fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b0) < 64 * 1024);

        // A day later the same refusal is said once again, with its count.
        let rd = loop_w.run_pass_with_at(&seats_dir, &seats, &w, dt, t0 + 86_460.0);
        assert_eq!(rd.errors.len(), 1);
        assert!(rd.errors[0].1.starts_with("WITNESS_REFUSED:") && rd.errors[0].1.contains("passes)"));
        assert_eq!(w.puts.load(Ordering::SeqCst), 1);

        w.mode.store(1, Ordering::SeqCst);
        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap();
        assert_eq!(loop_w.run_pass_with_at(&seats_dir, &seats, &w, dt, t0 + 86_520.0).errors.len(), 1);
        assert!(fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b1) < 64 * 1024);

        w.mode.store(2, Ordering::SeqCst);
        w.latest.store(700, Ordering::SeqCst);
        let r5 = loop_w.run_pass_with(&seats_dir, &seats, &w, dt);
        assert!(r5.errors.is_empty() && r5.witnessed == vec![(seat.to_owned(), 701)], "{r5:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
