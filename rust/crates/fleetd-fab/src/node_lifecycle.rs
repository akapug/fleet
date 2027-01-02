//! All file state reads use `fleetd_infra::fs::read_regular` (no-follow, regular-file
//! only, fail-closed on symlinks/FIFOs/corrupt data), all durable writes use
//! `fleetd_infra::fs::replace_atomic`, and all state mutations coordinate through
//! `fleetd_infra::fs::LockGuard`.

use crate::store::JobState;
use crate::{ErrorCode, FabError, DEFAULT_LOCK_POLL_MS, DEFAULT_LOCK_WAIT_MS, DEFAULT_STATE_FILE_MODE};
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Prefix for power transition holds stored in `node_holds.reason`.
pub const POWER_HOLD_PREFIX: &str = "node-power:";
/// Prefix for authenticated maintenance co-holder metadata in `node_holds.reason`.
pub const MAINT_HOLD_PREFIX: &str = "fab-maint/1:";
/// Structural indefinite hold (SQLite's largest signed 64-bit integer).
pub const UNTIL_UP: i64 = i64::MAX;

/// Remote shell command for poweroff (acceptance by systemd is NOT confirmation of OFF).
pub const OFF_SH: &str = "exec systemctl poweroff\n";

/// Remote shell command verifying no unfinished claims or run-records remain. A failed directory/read never means
/// no work. A record older than the machine's boot is no running job, unless a process it names runs.
pub const QUIET_SH: &str = r#"
L=$HOME/fab/logs
BOOT=; while read -r W V _; do [ "$W" = btime ] && BOOT=$V; done < /proc/stat
case "$BOOT" in ''|*[!0-9]*) BOOT=0;; esac
before_boot() {
  T=$(stat -c %Y -- "$1") && [ "$T" -lt "$BOOT" ] || return 1
  for F in "$L/$K.pid" "$L/$K.mpid"; do
    [ -e "$F" ] || continue
    read -r N < "$F"; case "$N" in ''|*[!0-9]*) return 1;; esac
    [ ! -d "/proc/$N" ] || return 1
  done
}
[ -r "$R/claims" ] && [ -x "$R/claims" ] && [ -r "$L" ] && [ -x "$L" ] || exit 2
for P in "$R/claims/"* "$L/"*.spec; do
  [ -e "$P" ] || continue
  K=${P##*/}; K=${K%.spec}
  E=; [ ! -e "$L/$K.exit" ] || read -r E < "$L/$K.exit"
  case "${E#-}" in ''|*[!0-9]*) before_boot "$P" || exit 1;; esac
 done
printf 'clear\n'
"#;

fn new_typed_id(prefix: &str) -> String { format!("{prefix}_{}", hex_encode(&random_bytes::<8>().unwrap_or([0u8; 8]))) }

fn unread_custody(detail: impl fmt::Display) -> WantError {
    WantError::UnreadCustody(format!("demand custody UNREAD (the reader FAILED, not a real hold): {detail}"))
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WantError { BadWant(String), UnreadCustody(String), Io(String) }

impl fmt::Display for WantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self { Self::BadWant(msg) | Self::UnreadCustody(msg) | Self::Io(msg) => f.write_str(msg) }
    }
}

impl std::error::Error for WantError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WantEntry { pub label: String, pub first: i64, pub last: i64, pub cores: u32 }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WantRecordResult { pub first: i64, pub waiting_s: i64 }

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WantLiveResult { pub demands: Vec<WantEntry>, pub lapsed: Vec<String> }

pub fn sanitize_want_label(label: &str) -> String {
    label.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect()
}

fn want_file_path(demand_dir: &Path, label: &str) -> Result<PathBuf, WantError> {
    if label.is_empty() {
        return Err(WantError::BadWant(
            "usage: fab want <label> <cores>  (work outside fab waits for <cores> free cores; send it again while it waits; 0 withdraws)".to_owned(),
        ));
    }
    let safe = sanitize_want_label(label);
    if matches!(safe.as_str(), "" | "." | "..") { return Err(WantError::BadWant(format!("invalid want label '{label}'"))); }
    Ok(demand_dir.join(safe))
}

fn parse_want_bytes(bytes: &[u8]) -> Option<(i64, i64, u32)> {
    let mut parts = std::str::from_utf8(bytes).ok()?.split_whitespace();
    let triple = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    parts.next().is_none().then_some(triple)
}

// A power scan may prune a lapsed file. It must not unlink a renewal written between
// its read and remove. The daemon is the single writer; placement uses the in-memory index.
static WANT_FILES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Record one want demand, preserving `first` from a live earlier entry within `ttl_s`.
// writes: fleet's own
pub fn record_want(demand_dir: &Path, label: &str, cores: u32, now_s: i64, ttl_s: i64) -> Result<WantRecordResult, WantError> {
    let _guard = WANT_FILES.lock().unwrap_or_else(|e| e.into_inner());
    let path = want_file_path(demand_dir, label)?;
    if cores < 1 { return Err(WantError::BadWant(format!("fab want: cores must be a whole number (got {cores})"))); }
    std::fs::create_dir_all(demand_dir).map_err(|e| WantError::Io(format!("create demand dir failed: {e}")))?;
    let mut first = now_s;
    match read_regular(&path) {
        Ok(bytes) => if let Some((old_first, old_last, _)) = parse_want_bytes(&bytes) {
            if now_s.saturating_sub(old_last) <= ttl_s { first = old_first; }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(unread_custody(format_args!("{} in {}: {err}", path.display(), demand_dir.display()))),
    }
    replace_atomic(&path, format!("{first} {now_s} {cores}\n").as_bytes(), ReplaceOptions { mode: DEFAULT_STATE_FILE_MODE })
        .map_err(|e| WantError::Io(format!("write want failed: {e}")))?;
    Ok(WantRecordResult { first, waiting_s: now_s.saturating_sub(first) })
}

/// Remove one want demand. Returns `true` if a demand file existed and was removed.
// writes: fleet's own
pub fn withdraw_want(demand_dir: &Path, label: &str) -> Result<bool, WantError> {
    let _guard = WANT_FILES.lock().unwrap_or_else(|e| e.into_inner());
    match std::fs::remove_file(want_file_path(demand_dir, label)?) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(WantError::Io(format!("withdraw want failed: {err}"))),
    }
}

/// Scan every live want under `demand_dir`.
///
/// When `strict == false` (normal wake/query scan), malformed and lapsed files are dropped
/// and dot-prefixed entries are skipped.
/// When `strict == true` (shutdown/sleep census), unreadable, non-regular (symlink/dir/FIFO),
/// or malformed files — including dot-prefixed ones — refuse with `UnreadCustody` and are
/// retained rather than dropped.
pub fn live_wants(demand_dir: &Path, now_s: i64, ttl_s: i64, strict: bool) -> Result<WantLiveResult, WantError> {
    scan_wants(demand_dir, now_s, ttl_s, if strict { WantScan::Custody } else { WantScan::Prune })
}

#[derive(PartialEq)]
enum WantScan { Boot, Custody, Prune }

// writes: fleet's own
fn scan_wants(demand_dir: &Path, now_s: i64, ttl_s: i64, mode: WantScan) -> Result<WantLiveResult, WantError> {
    let _guard = WANT_FILES.lock().unwrap_or_else(|e| e.into_inner());
    let entries = match std::fs::read_dir(demand_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(WantLiveResult::default()),
        Err(err) => return Err(unread_custody(format_args!("cannot read demand fold {}: {err}", demand_dir.display()))),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| unread_custody(format_args!("dir entry error in {}: {e}", demand_dir.display())))?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    let mut result = WantLiveResult::default();
    for name in names {
        if name.starts_with('.') && mode == WantScan::Prune { continue; }
        let path = demand_dir.join(&name);
        let bytes = match read_regular(&path) {
            Ok(b) => b,
            Err(err) => {
                if mode == WantScan::Custody {
                    return Err(unread_custody(format_args!(
                        "{name} is not a regular file in the demand fold {}; re-read with `fab node want` and `fab node status`, then retry ({err})",
                        demand_dir.display()
                    )));
                }
                if mode == WantScan::Prune && err.kind() != ErrorKind::InvalidInput { let _ = std::fs::remove_file(&path); }
                continue;
            }
        };
        let Some((first, last, cores)) = parse_want_bytes(&bytes)
            .filter(|&(first, last, cores)| mode == WantScan::Prune || (0 <= first && first <= last && last <= now_s && cores > 0))
        else {
            if mode == WantScan::Custody {
                return Err(unread_custody(format_args!(
                    "{name} in the demand fold {} does not read as first/last/cores; re-read with `fab node want` and `fab node status`, then retry",
                    demand_dir.display()
                )));
            }
            if mode == WantScan::Prune { let _ = std::fs::remove_file(&path); }
            continue;
        };
        if now_s.saturating_sub(last) > ttl_s {
            if mode != WantScan::Boot { let _ = std::fs::remove_file(&path); }
            result.lapsed.push(name);
            continue;
        }
        result.demands.push(WantEntry { label: name, first, last, cores });
    }
    Ok(result)
}

/// Admission's view of the daemon's demand files. Boot reads valid siblings even when
/// one file is malformed; only the power census decides custody. The deadline is inclusive.
#[derive(Default)]
pub(crate) struct WantIndex(BTreeMap<String, (i64, u32)>);

impl WantIndex {
    pub(crate) fn at_boot(dir: &Path, now_s: i64, ttl_s: i64) -> Self {
        match scan_wants(dir, now_s, ttl_s, WantScan::Boot) {
            Ok(live) => Self(live.demands.into_iter().map(|w| (w.label, (w.last.saturating_add(ttl_s), w.cores))).collect()),
            Err(e) => { eprintln!("fabd: cannot restore outside demand: {e}"); Self::default() }
        }
    }

    pub(crate) fn update(&mut self, label: &str, cores: u32, now_s: i64, ttl_s: i64) {
        self.0.retain(|_, (until, _)| *until >= now_s);
        let key = sanitize_want_label(label);
        if cores == 0 { self.0.remove(&key); } else { self.0.insert(key, (now_s.saturating_add(ttl_s), cores)); }
    }

    pub(crate) fn cores(&self, host: &str, now_s: i64) -> u32 {
        self.0.get(host).filter(|(until, _)| *until >= now_s).map_or(0, |(_, cores)| *cores)
    }
}

#[test]
fn want_index_expires_from_the_last_send_without_a_scan() {
    let mut index = WantIndex::default();
    index.update("host", 8, 100, 10);
    index.update("host", 5, 108, 10);
    assert_eq!(index.cores("host", 118), 5);
    assert_eq!(index.cores("host", 119), 0);
}


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PowerState { On, Off }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerUnsafe { pub message: String, pub word: Option<String>, pub holder: Option<String>, pub until: Option<i64> }

impl PowerUnsafe {
    pub fn new(message: impl Into<String>) -> Self { Self { message: message.into(), word: None, holder: None, until: None } }
    fn with_word(message: impl Into<String>, word: String) -> Self { Self { word: Some(word), ..Self::new(message) } }
    pub fn held(holder: String, until: Option<i64>) -> Self {
        let message = format!("custody held: {holder}");
        Self { holder: Some(holder), until, ..Self::new(message) }
    }
}

impl fmt::Display for PowerUnsafe { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.message) } }
impl std::error::Error for PowerUnsafe {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerTransportError { NodeUnreachable(String), Io(String) }

impl fmt::Display for PowerTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self { Self::NodeUnreachable(m) | Self::Io(m) => f.write_str(m) }
    }
}

impl std::error::Error for PowerTransportError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderOutput { pub exit_code: i32, pub stdout: String }

/// Operator-owned executor power binding (never a request field or credential discovery).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PowerBinding {
    pub operator: String, pub nodes: Vec<String>,
    #[serde(default)]
    pub status: Option<Vec<String>>,
    #[serde(default)]
    pub custody: Option<Vec<String>>,
    #[serde(default)]
    pub ready: Option<Vec<String>>,
    /// `power.wake`: the site's argv that powers the node on (the node is its last argument; exit 0 = the request was taken).
    #[serde(default)]
    pub wake: Option<Vec<String>>,
    /// Optional site notification argv. Append `mark NODE` after intentional, confirmed OFF,
    /// `seen NODE` after a verified return. Never infer intent from a status read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_record: Option<Vec<String>>,
}

impl PowerBinding {
    /// A watcher failure must be visible but cannot undo a physical transition or cause a second power request.
    pub(crate) fn record_sleep<T: PowerTransport + ?Sized>(&self, transport: &T, timeout_s: u64, action: &str, node: &str) {
        let Some(prefix) = self.sleep_record.as_deref() else { return };
        if !self.nodes.iter().any(|n| n == node) { return; }
        let Some(prefix) = nonempty_argv(Some(prefix)) else {
            eprintln!("fabd: power.sleep_record {action} {node}: invalid argv");
            return;
        };
        let mut argv = prefix.to_vec();
        argv.push(action.to_owned());
        match transport.run_provider(&argv, node, timeout_s) {
            Ok(out) if out.exit_code == 0 => {}
            Ok(out) => eprintln!("fabd: power.sleep_record {action} {node} failed (rc {})", out.exit_code),
            Err(err) => eprintln!("fabd: power.sleep_record {action} {node} failed: {}", err.message),
        }
    }
}

/// Transport abstraction for power providers and SSH commands.
pub trait PowerTransport {
    fn run_provider(&self, argv: &[String], node: &str, timeout_s: u64) -> Result<ProviderOutput, PowerUnsafe>;
    fn ssh_exec(&self, node: &str, script: &str) -> Result<ProviderOutput, PowerTransportError>;
}

const POWER_PROVIDER_MAX_BYTES: usize = 4 << 20;

/// Real process provider runner with clean `PATH` + `LANG=C` environment and null stdin.
fn nonempty_argv(argv: Option<&[String]>) -> Option<&[String]> { argv.filter(|a| !a.is_empty() && a.iter().all(|w| !w.is_empty())) }

pub fn run_provider_process(argv: &[String], node: &str, timeout_s: u64) -> Result<ProviderOutput, PowerUnsafe> {
    let (prog, rest) = argv.split_first().ok_or_else(|| PowerUnsafe::new("power provider argv is empty"))?;
    let mut cmd = Command::new(prog);
    cmd.args(rest).arg(node).env_clear().env("PATH", "/bin:/usr/bin").env("LANG", "C");
    let got = fleetd_infra::child::capped(&mut cmd, None, Duration::from_secs(timeout_s), POWER_PROVIDER_MAX_BYTES)
        .map_err(|e| PowerUnsafe::new(format!("power provider spawn failed: {e}")))?;
    let status = got.status.ok_or_else(|| PowerUnsafe::new(format!("power provider timed out after {timeout_s}s")))?;
    // A provider that refuses says why on stderr; its answer on stdout is read only after exit 0.
    let stdout = if status.success() || got.err_text().trim().is_empty() { got.out_text() } else { got.err_text() };
    Ok(ProviderOutput { exit_code: status.code().unwrap_or(-1), stdout })
}

/// Node power custody adapter bound to an authenticated principal and explicit executor config.
pub struct PowerCustody<'a, T: PowerTransport> {
    binding: Option<&'a PowerBinding>, principal: Option<&'a str>, timeout_s: u64, transport: &'a T,
    /// How long `off` reads the state again after the machine took the request, and how often (`node.off_wait_s`, `node.wake_poll_s`).
    off_wait: (Duration, Duration),
}

impl<'a, T: PowerTransport> PowerCustody<'a, T> {
    pub fn new(binding: Option<&'a PowerBinding>, principal: Option<&'a str>, timeout_s: u64, transport: &'a T) -> Self {
        Self { binding, principal, timeout_s, transport, off_wait: (Duration::ZERO, Duration::ZERO) }
    }

    pub fn off_wait(self, wait: Duration, poll: Duration) -> Self { Self { off_wait: (wait, poll), ..self } }

    /// Verify explicit operator + node binding before any I/O.
    pub fn bound(&self, node: &str) -> Result<&'a PowerBinding, PowerUnsafe> {
        let conf = match (self.binding, self.principal.filter(|p| !p.is_empty())) {
            (Some(conf), Some(p)) if conf.operator == p => conf,
            _ => return Err(PowerUnsafe::new("power operator binding is absent or does not match the authenticated caller")),
        };
        if conf.nodes.is_empty() || conf.nodes.iter().any(String::is_empty) || !conf.nodes.iter().any(|n| n == node) {
            return Err(PowerUnsafe::new("power node binding is absent or does not cover this inventory node"));
        }
        Ok(conf)
    }

    fn read_provider(&self, node: &str, name: &str, allowed_words: &[&str]) -> Result<String, PowerUnsafe> {
        let conf = self.bound(node)?;
        let raw_argv = match name { "status" => conf.status.as_deref(), "custody" => conf.custody.as_deref(), "ready" => conf.ready.as_deref(), _ => None };
        let argv = nonempty_argv(raw_argv).ok_or_else(|| PowerUnsafe::new(format!("power.{name} provider is not configured")))?;
        let done = self.transport.run_provider(argv, node, self.timeout_s).map_err(|e| PowerUnsafe::new(format!("power.{name} is UNKNOWN: {e}")))?;
        let word = done.stdout.trim().to_owned();
        if done.exit_code != 0 || !allowed_words.contains(&word.as_str()) {
            return Err(PowerUnsafe::with_word(format!("power.{name} is UNKNOWN (rc {})", done.exit_code), if done.exit_code != 0 { String::new() } else { word }));
        }
        Ok(word)
    }

    pub fn state(&self, node: &str) -> Result<PowerState, PowerUnsafe> {
        match self.read_provider(node, "status", &["on", "off"])?.as_str() {
            "on" => Ok(PowerState::On),
            "off" => Ok(PowerState::Off),
            other => Err(PowerUnsafe::new(format!("power.status returned unexpected state '{other}'"))),
        }
    }

    /// Site custody must answer `clear`, or `held <who> [until <epoch>]`. Anything else is UNKNOWN.
    pub fn custody(&self, node: &str) -> Result<(), PowerUnsafe> {
        let Err(exc) = self.read_provider(node, "custody", &["clear"]) else { return Ok(()) };
        let mut words: Vec<&str> = exc.word.as_deref().unwrap_or("").split_whitespace().collect();
        let mut until = None;
        if words.len() >= 4 && words[words.len() - 2] == "until" && words[words.len() - 1].bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(parsed) = words[words.len() - 1].parse::<i64>() { until = Some(parsed); words.truncate(words.len() - 2); }
        }
        if words.len() < 2 || words[0] != "held" { return Err(exc); }
        Err(PowerUnsafe::held(words[1..].join(" ").chars().take(200).collect(), until))
    }

    pub fn ready(&self, node: &str) -> Result<(), PowerUnsafe> { self.read_provider(node, "ready", &["clear"]).map(|_| ()) }

    pub fn unfinished(&self, node: &str) -> Result<(), PowerUnsafe> {
        self.bound(node)?;
        let done = self.transport.ssh_exec(node, QUIET_SH).map_err(|e| PowerUnsafe::new(format!("run-record/claim custody busy or UNKNOWN: {e}")))?;
        if done.exit_code != 0 || done.stdout.trim() != "clear" { return Err(PowerUnsafe::new("run-record/claim custody busy or UNKNOWN")); }
        Ok(())
    }

    /// One request, then the independent state until it reads off or `off_wait` is over: a machine takes about a minute
    /// to go down. Ambiguity keeps the hold.
    pub fn off(&self, node: &str) -> Result<PowerState, PowerUnsafe> {
        let binding = self.bound(node)?;
        let done = self.transport.ssh_exec(node, OFF_SH).map_err(|e| PowerUnsafe::new(format!("poweroff acknowledgement UNKNOWN: {e}")))?;
        if done.exit_code != 0 { return Err(PowerUnsafe::new(format!("poweroff refused (rc {})", done.exit_code))); }
        let (wait, poll) = self.off_wait;
        let asked = Instant::now();
        loop {
            match self.state(node) {
                Ok(PowerState::Off) => break,
                _ if asked.elapsed() + poll < wait => std::thread::sleep(poll),
                Err(unread) => return Err(unread),
                Ok(_) => return Err(PowerUnsafe::new(format!("poweroff accepted; OFF not confirmed after {} s (node.off_wait_s): it may still go down, read fab nodes", wait.as_secs()))),
            }
        }
        binding.record_sleep(self.transport, self.timeout_s, "mark", node);
        Ok(PowerState::Off)
    }
}


#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionCustody {
    pub domain: String, pub project: String, pub job: String, pub attempt: String,
    pub effect: String, pub fence: i64, pub node_fence: i64, pub boot: String,
    pub executor: String, pub node: String, pub principal: String, pub operation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintHolder {
    pub name: String, pub until: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionCustody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintAsk {
    pub at: i64, pub reached: Vec<String>, pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denied_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denied_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintMetadata {
    pub reason: String, pub holders: BTreeMap<String, MaintHolder>, pub asks: BTreeMap<String, MaintAsk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<MaintDrain>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintDrain { pub gen: String, pub kind: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeHoldRow {
    pub executor_id: String, pub node_id: String, pub until: i64, pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub book: Option<String>,
}

fn encode_maint_doc(doc: &MaintMetadata) -> Result<String, FabError> {
    Ok(format!("{MAINT_HOLD_PREFIX}{}", serde_json::to_string(doc).map_err(|e| FabError::internal(format!("encode maint doc: {e}")))?))
}

/// Encode an authenticated maintenance hold reason.
pub fn encode_maint_reason(reason: &str, principal: &str, name: &str, until: i64) -> String {
    let holders = BTreeMap::from([(principal.to_owned(), MaintHolder { name: name.to_owned(), until, execution: None, generation: None })]);
    encode_maint_doc(&MaintMetadata { reason: reason.to_owned(), holders, asks: BTreeMap::new(), started: None, drain: None })
        .expect("MaintMetadata serialization is infallible")
}

/// A drain's hold reason: the maintenance record of `encode_maint_reason` carrying its generation and kind.
pub fn encode_drain_reason(reason: &str, principal: &str, until: i64, gen: &str, kind: &str) -> String {
    let holders = BTreeMap::from([(principal.to_owned(), MaintHolder { name: principal.to_owned(), until, execution: None, generation: None })]);
    let drain = Some(MaintDrain { gen: gen.to_owned(), kind: kind.to_owned() });
    encode_maint_doc(&MaintMetadata { reason: reason.to_owned(), holders, asks: BTreeMap::new(), started: None, drain })
        .expect("MaintMetadata serialization is infallible")
}

/// Parse versioned maintenance metadata; returns `None` for legacy/untyped or corrupt records.
pub fn parse_maint_metadata(reason: &str) -> Option<MaintMetadata> { serde_json::from_str(reason.strip_prefix(MAINT_HOLD_PREFIX)?).ok() }

/// Extract display text from either a versioned maintenance record or raw reason string.
pub fn display_maint_reason(reason: &str) -> String { parse_maint_metadata(reason).map_or_else(|| reason.to_owned(), |m| m.reason) }

/// Content-addressed token binding `(until, reason)` so any mutation invalidates pending asks.
pub fn hold_token(until: i64, reason: &str) -> String {
    sha256_hex(&serde_json::to_vec(&json!({ "reason": reason, "until": until })).expect("canonical token JSON is infallible"))
}

fn booked_u32(row: &NodeHoldRow, field: &str) -> Option<u32> {
    serde_json::from_str::<Value>(row.book.as_deref()?).ok()?.get(field)?.as_u64().filter(|&n| n > 0).and_then(|n| u32::try_from(n).ok())
}

/// Core booking count (`fab book HOST --cores N`), or `None` for a whole-node hold.
pub fn booked_cores(row: &NodeHoldRow) -> Option<u32> { booked_u32(row, "cores") }

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HoldFileState { holds: BTreeMap<String, NodeHoldRow> }

fn hold_key(executor_id: &str, node_id: &str) -> String { format!("{executor_id}\0{node_id}") }
fn unbooked_hold_row(executor_id: &str, node_id: &str, until: i64, reason: String) -> NodeHoldRow {
    NodeHoldRow { executor_id: executor_id.to_owned(), node_id: node_id.to_owned(), until, reason, book: None }
}
fn active_maint_doc(row: &NodeHoldRow, now_s: i64) -> Option<MaintMetadata> { (row.book.is_none() && row.until > now_s).then(|| parse_maint_metadata(&row.reason)).flatten() }

/// Durable, lock-guarded, fail-closed store for `node_holds`.
///
/// Uses `fleetd_infra::fs::{LockGuard, read_regular, replace_atomic}` so symlinks,
/// FIFOs, and corrupt JSON always fail closed and never turn an unreadable hold
/// store into an empty set.
#[derive(Debug, Clone)]
pub struct HoldStore { state_path: PathBuf, lock_path: PathBuf }

impl HoldStore {
    pub fn new(dir: &Path) -> Result<Self, FabError> {
        std::fs::create_dir_all(dir).map_err(|e| FabError::internal(format!("create hold store dir failed: {e}")))?;
        Ok(Self { state_path: dir.join("node_holds.json"), lock_path: dir.join("node_holds.lock") })
    }

    fn lock(&self) -> Result<LockGuard, FabError> {
        let deadline = Instant::now() + Duration::from_millis(DEFAULT_LOCK_WAIT_MS);
        LockGuard::exclusive_until(&self.lock_path, deadline, Duration::from_millis(DEFAULT_LOCK_POLL_MS))
            .map_err(|e| FabError::new(ErrorCode::Locked, format!("hold store lock failed: {e}")))
    }

    fn load_unlocked(&self) -> Result<HoldFileState, FabError> {
        let bytes = match read_regular(&self.state_path) {
            Ok(b) => b,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(HoldFileState::default()),
            Err(err) => return Err(FabError::internal(format!("hold store unreadable (fail-closed): {err}"))),
        };
        serde_json::from_slice(&bytes).map_err(|e| FabError::internal(format!("hold store corrupt JSON (fail-closed): {e}")))
    }

    // writes: fleet's own
    fn save_unlocked(&self, state: &HoldFileState) -> Result<(), FabError> {
        let data = serde_json::to_vec(state).map_err(|e| FabError::internal(format!("serialize hold store failed: {e}")))?;
        replace_atomic(&self.state_path, &data, ReplaceOptions { mode: DEFAULT_STATE_FILE_MODE })
            .map_err(|e| FabError::internal(format!("persist hold store failed: {e}")))
    }

    fn read_locked<R>(&self, f: impl FnOnce(&HoldFileState) -> R) -> Result<R, FabError> { let _guard = self.lock()?; Ok(f(&self.load_unlocked()?)) }

    /// Check whether `(executor_id, node_id)` has an active hold at `now_s`.
    pub fn is_admission_held(&self, executor_id: &str, node_id: &str, now_s: i64) -> Result<bool, FabError> {
        let key = hold_key(executor_id, node_id);
        self.read_locked(|state| state.holds.get(&key).is_some_and(|r| r.until > now_s))
    }

    /// Insert or replace a hold row (the lifecycle tests set one).
    pub fn put_raw_hold(&self, row: NodeHoldRow) -> Result<(), FabError> {
        let _guard = self.lock()?;
        let mut state = self.load_unlocked()?;
        state.holds.insert(hold_key(&row.executor_id, &row.node_id), row);
        self.save_unlocked(&state)
    }

    /// Read the current hold row (if any), regardless of expiry.
    pub fn get_hold(&self, executor_id: &str, node_id: &str) -> Result<Option<NodeHoldRow>, FabError> {
        let key = hold_key(executor_id, node_id);
        self.read_locked(|state| state.holds.get(&key).cloned())
    }

    fn with_power_state<R>(&self, f: impl FnOnce(&mut HoldFileState) -> Result<(R, bool), PowerUnsafe>) -> Result<R, PowerUnsafe> {
        let _guard = self.lock().map_err(|e| PowerUnsafe::new(format!("hold lock failed: {}", e.message)))?;
        let mut state = self.load_unlocked().map_err(|e| PowerUnsafe::new(e.message))?;
        let (out, dirty) = f(&mut state)?;
        if dirty { self.save_unlocked(&state).map_err(|e| PowerUnsafe::new(e.message))?; }
        Ok(out)
    }
}

/// A manual sleep may borrow a generation-bound drain. Keep the complete record in the
/// persisted reason: the database does not retain arbitrary hold extras across restart.
/// The generation must not appear as a top-level drain key while power owns the fence:
/// that would admit a return canary during poweroff.
pub(crate) fn carry_drain(token: &str, prior: &impl Serialize) -> Result<String, PowerUnsafe> {
    let mut doc = power_doc(token);
    if doc["mode"] != "sleep" {
        return Err(held_refusal("a drain, which only a sleep may borrow"));
    }
    doc["prior_drain"] = serde_json::to_value(prior).map_err(|e| PowerUnsafe::new(e.to_string()))?;
    Ok(format!("{POWER_HOLD_PREFIX}{doc}"))
}

fn power_doc(token: &str) -> Value {
    token.strip_prefix(POWER_HOLD_PREFIX).and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null)
}

pub(crate) fn prior_drain<T: serde::de::DeserializeOwned>(token: &str) -> Result<Option<T>, PowerUnsafe> {
    power_doc(token).get("prior_drain").map(|v| serde_json::from_value(v.clone())
        .map_err(|e| PowerUnsafe::new(format!("cannot restore drain: {e}")))).transpose()
}

/// A sleep inside its caller's own whole booking, which stands untouched beside the transition: the token says so.
pub(crate) fn inside_booking(token: &str, id: &str) -> String {
    let mut doc = power_doc(token);
    doc["own_booking"] = json!(id);
    format!("{POWER_HOLD_PREFIX}{doc}")
}

/// Whether `token` is a manual sleep's.
pub(crate) fn is_sleep(token: &str) -> bool { power_doc(token)["mode"] == "sleep" }

/// The node stays held once this transition's hold ends, by the drain or the booking it ran inside: others' queued work
/// cannot start there, so it does not need the node on.
fn stays_held(token: &str) -> bool {
    let doc = power_doc(token);
    ["prior_drain", "own_booking"].iter().any(|k| doc.get(k).is_some())
}

/// `why` names what holds the node and how that ends.
pub(crate) fn held_refusal(why: impl fmt::Display) -> PowerUnsafe { PowerUnsafe::new(format!("node is held: {why}")) }

/// Where a `node-power:` transition hold lives.
pub trait PowerHolds {
    fn is_admission_held(&self, executor_id: &str, node_id: &str, now_s: i64) -> Result<bool, FabError>;
    /// Return the exact token installed, including any drain or booking a manual sleep runs inside.
    fn acquire_power_hold(&self, executor_id: &str, node_id: &str, token: &str, now_s: i64) -> Result<String, PowerUnsafe>;
    /// The node's hold is still exactly `token`.
    fn verify_power_hold(&self, executor_id: &str, node_id: &str, token: &str) -> Result<(), PowerUnsafe>;
    /// Release ONLY the hold matching `token`; false when another holds the node.
    fn release_power_hold_exact(&self, executor_id: &str, node_id: &str, token: &str) -> Result<bool, PowerUnsafe>;
    /// The reason of the hold standing on the node, whatever its until.
    fn hold_reason(&self, executor_id: &str, node_id: &str) -> Result<Option<String>, FabError>;
}

impl PowerHolds for HoldStore {
    fn is_admission_held(&self, executor_id: &str, node_id: &str, now_s: i64) -> Result<bool, FabError> { HoldStore::is_admission_held(self, executor_id, node_id, now_s) }
    fn hold_reason(&self, executor_id: &str, node_id: &str) -> Result<Option<String>, FabError> { Ok(self.get_hold(executor_id, node_id)?.map(|row| row.reason)) }

    fn acquire_power_hold(&self, executor_id: &str, node_id: &str, token: &str, now_s: i64) -> Result<String, PowerUnsafe> {
        self.with_power_state(|state| {
            let key = hold_key(executor_id, node_id);
            let token = if let Some(row) = state.holds.get(&key).filter(|r| r.until > now_s) {
                let held = || held_refusal(display_maint_reason(&row.reason));
                let drain = active_maint_doc(row, now_s).and_then(|m| m.drain).ok_or_else(held)?;
                if row.book.is_some() || drain.gen.is_empty() || !matches!(drain.kind.as_str(), "drain" | "maintain") {
                    return Err(held());
                }
                carry_drain(token, row)?
            } else { token.to_owned() };
            state.holds.insert(key, unbooked_hold_row(executor_id, node_id, UNTIL_UP, token.clone()));
            Ok((token, true))
        })
    }

    /// Verify our power transition hold is still owned by `token`.
    fn verify_power_hold(&self, executor_id: &str, node_id: &str, token: &str) -> Result<(), PowerUnsafe> {
        self.with_power_state(|state| match state.holds.get(&hold_key(executor_id, node_id)) {
            Some(row) if row.reason == token => Ok(((), false)),
            _ => Err(PowerUnsafe::new("transition hold custody changed")),
        })
    }

    /// Release ONLY the exact power transition hold matching `token`.
    fn release_power_hold_exact(&self, executor_id: &str, node_id: &str, token: &str) -> Result<bool, PowerUnsafe> {
        self.with_power_state(|state| {
            let key = hold_key(executor_id, node_id);
            if !state.holds.get(&key).is_some_and(|r| r.reason == token) { return Ok((false, false)); }
            if let Some(row) = prior_drain(token)? {
                state.holds.insert(key, row);
            } else {
                state.holds.remove(&key);
            }
            Ok((true, true))
        })
    }
}


#[derive(Debug, Clone, PartialEq)]
pub struct NodeProbeSample { pub boot_id: String, pub online_cpus: u32, pub load: f64 }

/// Validate fresh capacity probe (not cached UP or a remembered down mark).
pub fn validate_capacity(probe: &NodeProbeSample) -> Result<(), PowerUnsafe> {
    if probe.boot_id.trim().is_empty() || probe.online_cpus < 1 { return Err(PowerUnsafe::new("connection/capacity UNKNOWN")); }
    if !probe.load.is_finite() || probe.load < 0.0 { return Err(PowerUnsafe::new("load UNKNOWN")); }
    Ok(())
}

/// Validate capacity and idle load against `autosleep_load_max`.
pub fn validate_quiet(probe: &NodeProbeSample, autosleep_load_max: f64) -> Result<(), PowerUnsafe> {
    validate_capacity(probe)?;
    if !autosleep_load_max.is_finite() || autosleep_load_max <= 0.0 { return Err(PowerUnsafe::new("idle load policy UNKNOWN")); }
    if probe.load >= autosleep_load_max {
        return Err(PowerUnsafe::new(format!("node is busy: its one-minute load reads {:.2}, under {autosleep_load_max} it may sleep (node.autosleep_load_max); after its last job that falls by itself: ask again in a minute", probe.load)));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeLifecycleMode { Sleep, AutoSleep, Down }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeInventoryEntry {
    pub host: String, pub autowake: bool,
    #[serde(default)]
    pub excluded: bool,
    #[serde(default)]
    pub autosleep_idle_s: Option<f64>,
    /// The inventory's own `capabilities.autowake_after_s` (e.g. 300), else `node.autowake_after_s`.
    #[serde(default)]
    pub autowake_after_s: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeLifecyclePolicy {
    pub autosleep_enabled: bool, pub autosleep_principal: String, pub autosleep_load_max: f64,
    pub autosleep_idle_s: f64, pub idle_hold_report_s: i64, pub demand_ttl_s: i64,
    pub book_max_hours: f64, pub ssh_timeout_s: u64, pub autowake_after_s: f64,
    pub autowake_order: Vec<String>, pub autowake_retry_s: f64, pub wake_wait_s: u64, pub wake_poll_s: u64,
    pub off_wait_s: u64,
}

impl Default for NodeLifecyclePolicy {
    fn default() -> Self {
        Self {
            autosleep_enabled: false, autosleep_principal: String::new(), autosleep_load_max: 1.0,
            autosleep_idle_s: 7200.0, idle_hold_report_s: 86_400, demand_ttl_s: 600,
            book_max_hours: 24.0, ssh_timeout_s: 30, autowake_after_s: 180.0,
            autowake_order: Vec::new(), autowake_retry_s: 900.0, wake_wait_s: 300, wake_poll_s: 5,
            off_wait_s: 90,
        }
    }
}

pub fn apply_policy_entry(policy: &mut NodeLifecyclePolicy, key: &str, v: &Value) -> Result<bool, String> {
    let positive = |v: &Value| v.as_f64().filter(|f| f.is_finite() && *f > 0.0).ok_or_else(|| format!("policy.{key} must be a number above 0"));
    let whole = |v: &Value| v.as_u64().filter(|n| *n >= 1).ok_or_else(|| format!("policy.{key} must be a whole number 1 or more"));
    match key {
        "node.autosleep_enabled" => policy.autosleep_enabled = v.as_bool().ok_or_else(|| format!("policy.{key} must be true or false"))?,
        "node.autosleep_principal" => policy.autosleep_principal = v.as_str().ok_or_else(|| format!("policy.{key} must be a principal name"))?.to_owned(),
        "node.autosleep_load_max" => policy.autosleep_load_max = positive(v)?,
        "node.autosleep_idle_s" => policy.autosleep_idle_s = positive(v)?,
        "node.idle_hold_report_s" => policy.idle_hold_report_s = i64::try_from(whole(v)?).map_err(|_| format!("policy.{key} is out of range"))?,
        "node.demand_ttl_s" => policy.demand_ttl_s = i64::try_from(whole(v)?).map_err(|_| format!("policy.{key} is out of range"))?,
        "ssh.timeout_s" => policy.ssh_timeout_s = positive(v)?.ceil() as u64,
        "node.autowake_after_s" => policy.autowake_after_s = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).ok_or_else(|| format!("policy.{key} must be a number 0 or more"))?,
        "node.autowake_retry_s" => policy.autowake_retry_s = positive(v)?,
        "node.wake_wait_s" => policy.wake_wait_s = whole(v)?,
        "node.wake_poll_s" => policy.wake_poll_s = whole(v)?,
        "node.off_wait_s" => policy.off_wait_s = v.as_u64().ok_or_else(|| format!("policy.{key} must be a whole number 0 or more"))?,
        "node.autowake_order" => {
            let hosts: Vec<String> = v.as_array().and_then(|a| a.iter().map(|h| h.as_str().filter(|s| !s.is_empty()).map(str::to_owned)).collect())
                .ok_or_else(|| format!("policy.{key} must list distinct host names"))?;
            if hosts.iter().collect::<BTreeSet<_>>().len() != hosts.len() { return Err(format!("policy.{key} must list distinct host names")); }
            policy.autowake_order = hosts;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Snapshot of a job for the pre-sleep/pre-down work census.
#[derive(Debug, Clone)]
pub struct WorkCensusJob {
    pub job_id: String, pub state: JobState, pub has_spec: bool,
    pub executor_id: Option<String>, pub selected_node_id: Option<String>, pub candidate_nodes: Vec<String>,
}

pub fn power_unsafe(e: impl fmt::Display) -> FabError { FabError::new(crate::ErrorCode::PowerUnsafe, e.to_string()) }

/// Verify no nonterminal jobs or outside `fab want` demands need `node`.
fn check_work_waiting(executor_id: &str, node: &str, jobs: &[WorkCensusJob], demand_dir: &Path, now_s: i64, demand_ttl_s: i64, fenced: bool) -> Result<(), PowerUnsafe> {
    for job in jobs.iter().filter(|j| !j.state.is_terminal()) {
        if !job.has_spec { return Err(PowerUnsafe::new("job specification custody UNKNOWN")); }
        let owner = job.executor_id.as_deref().ok_or_else(|| PowerUnsafe::new("job executor custody UNKNOWN"))?;
        // A queued candidate cannot start through a drain or a whole booking (`fenced`), and work already assigned to
        // another node does not need this one. Never discount an assignment to THIS node,
        // an unknown job, an outside demand or work on a normally sleepable node.
        if fenced && job.state == JobState::Accepted && job.selected_node_id.is_none() { continue; }
        if fenced && job.selected_node_id.as_deref().is_some_and(|n| n != node) { continue; }
        if owner == executor_id && (job.selected_node_id.as_deref() == Some(node) || job.candidate_nodes.iter().any(|c| c == node)) {
            return Err(PowerUnsafe::new(format!("work needs this node: {} ({:?})", job.job_id, job.state)));
        }
    }
    if !live_wants(demand_dir, now_s, demand_ttl_s, true).map_err(|e| PowerUnsafe::new(e.to_string()))?.demands.is_empty() {
        return Err(PowerUnsafe::new("outside work waits (fab want)"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerTransitionOutcome { pub ok: bool, pub node: String, pub state: PowerState, pub held: bool }

/// Environment hooks supplied by the host daemon/runner to `NodeLifecycleController`.
pub trait LifecycleHost: PowerTransport {
    fn is_operator(&self, principal: &str) -> bool;
    fn inventory(&self) -> Vec<NodeInventoryEntry>;
    fn power_binding(&self) -> Option<&PowerBinding>;
    fn node_power_fenced(&self) -> bool;
    fn probe_node(&self, node: &str) -> Result<NodeProbeSample, PowerTransportError>;
    /// Every live job as it stands at `now_s`, with the nodes that need to be on for it.
    fn work_census(&self, now_s: i64) -> Result<Vec<WorkCensusJob>, PowerUnsafe>;
}

/// Per-node autosleep idle & awake-reason tracking (carried in probe cache).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeAwakeState {
    pub power_idle_since: Option<i64>,
    #[serde(default)]
    pub asleep_since: Option<i64>,
    pub awake_why: Option<String>, pub awake_why_since: Option<i64>,
    pub awake_why_reported: bool, pub idle_held_s: Option<i64>,
}

impl NodeAwakeState {
    pub fn record_refusal(&mut self, node: &str, exc: &PowerUnsafe, epoch: i64, report_s: i64) -> Option<String> {
        self.power_idle_since = None;
        let why: String = exc.message.chars().take(200).collect();
        if self.awake_why.as_deref() != Some(why.as_str()) {
            self.awake_why = Some(why); self.awake_why_since = Some(epoch); self.awake_why_reported = false;
        }
        let Some(holder) = exc.holder.as_deref() else { self.idle_held_s = None; return None; };
        let held = epoch.saturating_sub(self.awake_why_since.unwrap_or(epoch));
        self.idle_held_s = Some(held);
        let late = exc.until.is_some_and(|u| epoch >= u);
        if !self.awake_why_reported && (held >= report_s || late) {
            self.awake_why_reported = true;
            return Some(format!("fabd: node {node} idle but held on {held}s by {holder}{}", if late { " (past its until)" } else { "" }));
        }
        None
    }

    fn clear_awake_why(&mut self) {
        self.awake_why = None; self.awake_why_since = None; self.awake_why_reported = false; self.idle_held_s = None;
    }
}

/// Planned `down` / `sleep` / `up` and `autosleep_round` over `HoldStore` + `PowerCustody`.
pub struct NodeLifecycleController<'a> {
    pub executor_id: String, pub holds: &'a dyn PowerHolds, pub demand_dir: PathBuf, pub policy: NodeLifecyclePolicy,
}

impl<'a> NodeLifecycleController<'a> {
    pub fn new(executor_id: impl Into<String>, holds: &'a dyn PowerHolds, demand_dir: PathBuf, policy: NodeLifecyclePolicy) -> Self {
        Self { executor_id: executor_id.into(), holds, demand_dir, policy }
    }

    fn power_custody<'h, H: LifecycleHost>(&self, host: &'h H, principal: &'h str) -> PowerCustody<'h, H> {
        PowerCustody::new(host.power_binding(), Some(principal), self.policy.ssh_timeout_s, host)
            .off_wait(Duration::from_secs(self.policy.off_wait_s), Duration::from_secs(self.policy.wake_poll_s.max(1)))
    }

    fn verify_quiet_on<H: LifecycleHost>(&self, host: &H, power: &PowerCustody<'_, H>, node: &str, now_s: i64, not_on_msg: &str, fenced: bool) -> Result<(), PowerUnsafe> {
        let jobs = host.work_census(now_s)?;
        check_work_waiting(&self.executor_id, node, &jobs, &self.demand_dir, now_s, self.policy.demand_ttl_s, fenced)?;
        validate_quiet(&host.probe_node(node).map_err(|e| PowerUnsafe::new(e.to_string()))?, self.policy.autosleep_load_max)?;
        power.unfinished(node)?;
        power.custody(node)?;
        if power.state(node)? != PowerState::On { return Err(PowerUnsafe::new(not_on_msg)); }
        Ok(())
    }

    fn check_power_arg<'p, H: LifecycleHost>(&self, host: &H, principal: Option<&'p str>, node: &str) -> Result<(NodeInventoryEntry, &'p str), FabError> {
        let p = principal.filter(|s| !s.is_empty()).ok_or_else(|| FabError::unauthorized("authentication required"))?;
        if !host.is_operator(p) { return Err(FabError::forbidden("node power requires operator authority")); }
        let inv = host.inventory().into_iter().find(|e| e.host == node && !e.excluded).ok_or_else(|| power_unsafe("node is unknown or excluded"))?;
        if !host.node_power_fenced() { return Err(power_unsafe("dispatch node_holds transaction fence is not integrated")); }
        self.power_custody(host, p).bound(node).map_err(power_unsafe)?;
        Ok((inv, p))
    }

    /// Execute `node.sleep` or `node.down`.
    pub fn transition<H: LifecycleHost>(&self, host: &H, principal: Option<&str>, node: &str, mode: NodeLifecycleMode, no_poweroff: bool, now_s: i64) -> Result<PowerTransitionOutcome, FabError> {
        let (inv, p) = self.check_power_arg(host, principal, node)?;
        if no_poweroff && mode != NodeLifecycleMode::Down { return Err(power_unsafe("no_poweroff is a boolean for planned down only")); }
        let sleeping = mode != NodeLifecycleMode::Down;
        if sleeping && !inv.autowake { return Err(power_unsafe("sleep requires native autowake; use planned down")); }
        let mode_str = match mode { NodeLifecycleMode::Sleep => "sleep", NodeLifecycleMode::AutoSleep => "autosleep", NodeLifecycleMode::Down => "down" };
        let token = format!("{POWER_HOLD_PREFIX}{}", serde_json::to_string(&json!({ "mode": mode_str, "owner": p, "transition": new_typed_id("power") })).expect("power token JSON is infallible"));
        let token = self.holds.acquire_power_hold(&self.executor_id, node, &token, now_s).map_err(power_unsafe)?;
        let fenced = stays_held(&token);
        let mut effect_started = false;
        let run_result: Result<PowerTransitionOutcome, FabError> = (|| {
            if !host.is_operator(p) { return Err(FabError::forbidden("operator authority revoked")); }
            self.holds.verify_power_hold(&self.executor_id, node, &token).map_err(power_unsafe)?;
            let power = self.power_custody(host, p);
            self.verify_quiet_on(host, &power, node, now_s, "node is not affirmatively ON", fenced).map_err(power_unsafe)?;
            effect_started = !no_poweroff;
            let state = if !effect_started { PowerState::On } else { power.off(node).map_err(power_unsafe)? };
            if sleeping && state == PowerState::Off {
                self.holds.release_power_hold_exact(&self.executor_id, node, &token).map_err(power_unsafe)?;
            }
            Ok(PowerTransitionOutcome { ok: true, node: node.to_owned(), state, held: fenced || !sleeping || state != PowerState::Off })
        })();
        if run_result.is_err() && sleeping && !effect_started {
            let _ = self.holds.release_power_hold_exact(&self.executor_id, node, &token);
        }
        run_result
    }

    pub fn node_sleep<H: LifecycleHost>(&self, host: &H, principal: Option<&str>, node: &str, now_s: i64) -> Result<PowerTransitionOutcome, FabError> {
        self.transition(host, principal, node, NodeLifecycleMode::Sleep, false, now_s)
    }

    pub fn node_down<H: LifecycleHost>(&self, host: &H, principal: Option<&str>, node: &str, no_poweroff: bool, now_s: i64) -> Result<PowerTransitionOutcome, FabError> {
        self.transition(host, principal, node, NodeLifecycleMode::Down, no_poweroff, now_s)
    }

    /// Execute `node.up`: verify connectivity/capacity, affirmative ON, and `ready == clear`,
    /// then release the `node-power:` transition hold.
    pub fn node_up<H: LifecycleHost>(&self, host: &H, principal: Option<&str>, node: &str) -> Result<PowerTransitionOutcome, FabError> {
        let (_inv, p) = self.check_power_arg(host, principal, node)?;
        let Some(reason) = self.holds.hold_reason(&self.executor_id, node)?.filter(|r| r.starts_with(POWER_HOLD_PREFIX)) else {
            return Err(power_unsafe("no power transition hold to release"));
        };
        validate_capacity(&host.probe_node(node).map_err(power_unsafe)?).map_err(power_unsafe)?;
        let power = self.power_custody(host, p);
        if power.state(node).map_err(power_unsafe)? != PowerState::On { return Err(power_unsafe("node readiness UNKNOWN")); }
        power.ready(node).map_err(power_unsafe)?;
        self.holds.release_power_hold_exact(&self.executor_id, node, &reason).map_err(power_unsafe)?;
        Ok(PowerTransitionOutcome { ok: true, node: node.to_owned(), state: PowerState::On, held: stays_held(&reason) })
    }

    /// Run one autosleep monitor round. Returns `(ran, emitted_reports)`.
    pub fn autosleep_round<H: LifecycleHost>(&self, host: &H, principal: &str, epoch: i64, awake_states: &mut BTreeMap<String, NodeAwakeState>) -> Result<(bool, Vec<String>), FabError> {
        if !self.policy.autosleep_enabled { return Ok((false, Vec::new())); }
        let (mut reports, power) = (Vec::new(), self.power_custody(host, principal));
        for inv in host.inventory().into_iter().filter(|i| !i.excluded && i.autowake) {
            let (node, idle_s) = (inv.host, inv.autosleep_idle_s.unwrap_or(self.policy.autosleep_idle_s));
            let check: Result<(), PowerUnsafe> = (|| {
                power.bound(&node)?;
                if !idle_s.is_finite() || idle_s <= 0.0 { return Err(PowerUnsafe::new("idle duration policy UNKNOWN")); }
                if self.holds.is_admission_held(&self.executor_id, &node, epoch).map_err(|e| PowerUnsafe::new(e.message))? { return Err(PowerUnsafe::new("held")); }
                self.verify_quiet_on(host, &power, &node, epoch, "not ON", false)
            })();
            let state = awake_states.entry(node.clone()).or_default();
            if let Err(exc) = check {
                if let Some(msg) = state.record_refusal(&node, &exc, epoch, self.policy.idle_hold_report_s) { reports.push(msg); }
                continue;
            }
            state.clear_awake_why();
            let since = *state.power_idle_since.get_or_insert(epoch);
            if (epoch - since) as f64 >= idle_s {
                state.power_idle_since = None;
                if self.transition(host, Some(principal), &node, NodeLifecycleMode::AutoSleep, false, epoch)?.state == PowerState::Off { state.asleep_since = Some(epoch); }
            }
        }
        Ok((true, reports))
    }
}


pub const BOOT_SH: &str = "cat /proc/sys/kernel/random/boot_id\n";

/// What the autowake judgment reads of one node the waiting work could use.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeCandidate {
    pub host: String, pub autowake: bool, pub dark: bool, pub held: bool,
    pub threads: Option<u32>, pub autowake_after_s: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WakeLedger { pub wanted: BTreeMap<String, i64>, pub sent: BTreeMap<String, i64>, pub failed: BTreeSet<String> }

impl WakeLedger {
    pub fn keep_only(&mut self, waiting: &BTreeSet<String>) { self.wanted.retain(|k, _| waiting.contains(k)); }
}

pub fn want_awake(
    ledger: &mut WakeLedger, policy: &NodeLifecyclePolicy, candidates: &[WakeCandidate],
    key: &str, cores: u32, moment: i64, waited_s: Option<i64>,
) -> Option<String> {
    let order = &policy.autowake_order;
    let mut ranked: Vec<&WakeCandidate> = order.iter().filter_map(|h| candidates.iter().find(|c| &c.host == h)).collect();
    ranked.extend(candidates.iter().filter(|c| !order.contains(&c.host)));
    let mut first = None;
    let mut retry: Option<(i64, &str)> = None;
    for c in ranked {
        if c.held || !c.dark || !c.autowake || c.threads.is_some_and(|t| t > 0 && cores > t) { continue; }
        let since = *ledger.wanted.entry(key.to_owned()).or_insert(moment);
        if (waited_s.unwrap_or(moment - since) as f64) < c.autowake_after_s.unwrap_or(policy.autowake_after_s) { continue; }
        if let Some(&at) = ledger.sent.get(&c.host) {
            let recent = ((moment - at) as f64) < policy.autowake_retry_s;
            if ledger.failed.contains(&c.host) {
                if !recent && retry.is_none_or(|(oldest, _)| at < oldest) { retry = Some((at, &c.host)); }
                continue;
            }
            if recent { return None; }
        }
        first.get_or_insert(c.host.as_str());
    }
    let host = first.or_else(|| retry.map(|(_, host)| host))?;
    ledger.failed.remove(host);
    ledger.sent.insert(host.to_owned(), moment);
    Some(host.to_owned())
}

pub fn wake_argv<'b>(binding: Option<&'b PowerBinding>, node: &str) -> Result<&'b [String], String> {
    let binding = binding.filter(|b| b.nodes.iter().any(|n| n == node)).ok_or_else(|| format!("{node} is not in the executor's power.nodes"))?;
    nonempty_argv(binding.wake.as_deref()).ok_or_else(|| format!("{node}: the executor names no power.wake"))
}

pub fn wait_up<T: PowerTransport + ?Sized>(
    node: &str, policy: &NodeLifecyclePolicy, transport: &T,
    sleep: &mut dyn FnMut(Duration) -> bool, say: &mut dyn FnMut(String), why: &str,
) -> Result<(), String> {
    let poll = policy.wake_poll_s.max(1);
    let tries = (policy.wake_wait_s / poll).max(1);
    for i in 0..tries {
        if let Ok(out) = transport.ssh_exec(node, BOOT_SH) {
            if out.exit_code == 0 && !out.stdout.trim().is_empty() { say(format!("fab: {node} is UP")); return Ok(()); }
        }
        if i + 1 < tries && !sleep(Duration::from_secs(poll)) { return Err(format!("{node}: fabd is being restarted, so it stopped waiting; the wake stands. Ask again in a minute")); }
    }
    Err(format!("{why} ({}s)", policy.wake_wait_s))
}

pub fn wake_node<T: PowerTransport + ?Sized>(
    binding: Option<&PowerBinding>, node: &str, policy: &NodeLifecyclePolicy, transport: &T,
    sleep: &mut dyn FnMut(Duration) -> bool, say: &mut dyn FnMut(String),
) -> Result<(), String> {
    let sent = transport.run_provider(wake_argv(binding, node)?, node, policy.ssh_timeout_s)
        .map_err(|e| format!("{node}: power.wake is UNKNOWN: {}", e.message))?;
    if sent.exit_code == 0 {
        say(format!("fab: {node} power.wake sent"));
    } else {
        // A wake sent before (by a fabd that has restarted since, or by hand) leaves the machine on, and its switch refuses a second one.
        let on = binding.and_then(|b| nonempty_argv(b.status.as_deref()))
            .and_then(|argv| transport.run_provider(argv, node, policy.ssh_timeout_s).ok())
            .is_some_and(|s| s.exit_code == 0 && s.stdout.trim() == "on");
        if !on {
            let why: String = sent.stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it gave no reason").trim().chars().take(200).collect();
            return Err(format!("{node}: power.wake refused (rc {}): {why}", sent.exit_code));
        }
        say(format!("fab: {node} is switched on already; waiting for it to answer"));
    }
    wait_up(node, policy, transport, sleep, say, &format!("{node} took power.wake but ssh never came up"))
}
