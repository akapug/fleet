//! Transport: per-call SSH (`SshWitness`) with strict host-key verification and bounded child execution via
//! `fleetd_infra::child::capped`, plus local Unix socket bindings (`SocketWitness`) for socket-only roots. Zero new
//! daemons; `fleetd notary witness-put` reuses the exact same `SshWitness` / `Fabd` client to forward CLIProxyAPI's
//! `{head, box_pk, rows}` stdin payload to `witness.put`.

use super::{fleet_lookup, Lookup};
use fleetd_infra::frame::{read_frame, write_frame, WireFrameError, MAX_FRAME_BYTES};
use fleetd_infra::fs::read_regular;
use fleetd_infra::pyjson::PyJson;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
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
        if timeout.is_zero() {
            return Err(CallError::TimedOut("witness call timed out after 0ms".into()));
        }
        if let Some(id) = &self.identity {
            let binding = fleetd_chat::relay::Binding {
                socket: Some(self.socket.clone()),
                identity: Some(id.clone()),
                gateway: None,
                project: (!self.project.is_empty()).then(|| self.project.clone()),
                repo: (!self.repo.is_empty()).then(|| self.repo.clone()),
            };
            return fleetd_chat::relay::call_fabd(&binding, &Value::Object(request.clone()), timeout)
                .map_err(|e| match e {
                    fleetd_chat::relay::Transport::Refused { code, detail } => {
                        if detail.is_empty() { CallError::Refused(code) } else { CallError::Refused(format!("{code}: {detail}")) }
                    }
                    fleetd_chat::relay::Transport::Unreachable(why) => {
                        if why.contains("timed out") { CallError::TimedOut(why) } else { CallError::Unreachable(why) }
                    }
                });
        }
        let mut stream = fleetd_infra::accept::connect(&self.socket)
            .map_err(|e| CallError::Unreachable(format!("connect {}: {e}", self.socket.display())))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let hello = json!({"op": "hello", "proto": 1, "client": CLIENT_BANNER});
        write_frame(&mut stream, &hello, MAX_FRAME_BYTES).map_err(wire_err)?;
        let ack: Value = read_frame(&mut stream, MAX_FRAME_BYTES).map_err(wire_err)?;
        check_hello_ack(&ack)?;
        write_frame(&mut stream, request, MAX_FRAME_BYTES).map_err(wire_err)?;
        let reply: Value = read_frame(&mut stream, MAX_FRAME_BYTES).map_err(wire_err)?;
        check_reply_value(reply)
    }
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
        project: text("notary.witness_project").unwrap_or_else(|| DEFAULT_WITNESS_PROJECT.to_owned()),
        repo: text("notary.witness_repo").unwrap_or_else(|| DEFAULT_WITNESS_REPO.to_owned()),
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
}
