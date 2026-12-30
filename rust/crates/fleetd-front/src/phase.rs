
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::fs::{read_no_follow, read_regular, replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The phase file's name: the client's (wait.go phaseFile), so it is the protocol's, not a setting.
pub const PHASE_FILE: &str = "serve-phase.json";

/// Subdirectory under `<global>/.state/` where write-once-per-boot readiness receipts live.
pub const BOOT_READY_DIR: &str = "boot-ready";

/// Schema version for `<global>/.state/boot-ready/<boot_id>.json` and `latest.json`.
pub const BOOT_READY_SCHEMA_VERSION: u64 = 1;

const MAX_PROC_READ_BYTES: u64 = 256 * 1024;
const MAX_PASSWD_READ_BYTES: u64 = 4 * 1024 * 1024;

/// System roots read when minting a boot-ready receipt (parameterized for hermetic tests).
#[derive(Clone, Debug)]
pub struct BootReadyRoots {
    pub proc_root: PathBuf,
    pub etc_root: PathBuf,
    pub linger_dir: PathBuf,
    pub uid: Option<u32>,
    pub fallback_user: Option<String>,
}

impl BootReadyRoots {
    pub fn system() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            etc_root: PathBuf::from("/etc"),
            linger_dir: PathBuf::from("/var/lib/systemd/linger"),
            uid: None,
            fallback_user: None,
        }
    }
}

/// Write-once-per-boot readiness receipt minted the first time a front reaches `ready` in a kernel boot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BootReadyRecord {
    pub schema_version: u64,
    pub boot_id: String,
    pub btime: u64,
    pub ts_utc: String,
    pub ready_at: f64,
    pub uptime_s: f64,
    pub pid: u32,
    pub start_ticks: u64,
    pub crypttab_absent: bool,
    pub linger_enabled: bool,
    pub hands_free: bool,
    pub ok: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Starting,
    Ready,
    Stopping,
}

#[derive(Serialize, Deserialize)]
struct PhaseRecord<'a> {
    pid: u32,
    boot_id: &'a str,
    start_ticks: u64,
    #[serde(default, skip_serializing_if = "str::is_empty")]
    instance_id: &'a str,
    #[serde(default, skip_serializing_if = "unset")]
    epoch: u64,
    phase: Phase,
    since: f64,
    /// When this process took the socket at handover, not when readiness was published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    warm_by: Option<f64>,
    /// Where this front's console answers, for a second start to name (`serving`). None while it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    console: Option<&'a str>,
    /// THE MARK OF A STOP ON PURPOSE: the signal that asked for it (`ControlSignals::asked`), on a `stopping` record alone.
    /// It stays when the process is gone, and tells the client when this server was stopped (go/client sock.StoppedAt) and
    /// that a start may follow (sock.ComingBack), until that start puts "start" there ([`forget_stop`]).
    /// A crash and a kill -9 leave the record of a front that serves; a reload's `stopping` carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<&'a str>,
}

/// The front that serves `state_root`, as its own record names it: its process, and its console's address when it has one.
/// None when there is no record, or the process it names is gone.
pub fn serving(state_root: &Path) -> Option<(u32, Option<String>)> {
    // fail-open-allow: the caller has its refusal already; this only names who holds the store
    let record: Value = fleetd_infra::json::decode(&read_regular(&state_root.join(PHASE_FILE)).ok()?).ok()?;
    let pid = u32::try_from(record.get("pid")?.as_u64()?).ok().filter(|pid| fleetd_infra::proc::pid_alive(*pid))?;
    Some((pid, record.get("console").and_then(Value::as_str).map(str::to_owned)))
}

/// Publishes this process's phase beside the socket. One writer at a time, so a stop's `stopping` and the warm mark
/// never interleave.
pub struct Publisher {
    path: PathBuf,
    global_dir: Option<PathBuf>,
    boot_ready_roots: BootReadyRoots,
    boot_id: String,
    start_ticks: u64,
    instance_id: String,
    epoch: u64,
    asked: std::sync::OnceLock<&'static str>,
    writing: Mutex<()>,
}

impl Publisher {
    pub fn new(state_root: &Path, instance_id: String, epoch: u64) -> io::Result<Publisher> {
        let boot_id = read_kernel_boot_id()?;
        Ok(Publisher {
            path: state_root.join(PHASE_FILE),
            global_dir: None,
            boot_ready_roots: BootReadyRoots::system(),
            boot_id,
            start_ticks: own_start_ticks()?,
            instance_id,
            epoch,
            asked: std::sync::OnceLock::new(),
            writing: Mutex::new(()),
        })
    }

    /// Bind the estate global directory so `publish_ready` writes a write-once-per-boot readiness receipt under
    /// `<global>/.state/boot-ready/`.
    pub fn with_global(mut self, global: impl Into<PathBuf>) -> Self {
        self.global_dir = Some(global.into());
        self
    }

    /// Override system roots used by `publish_ready` when writing the boot-ready receipt (hermetic tests).
    #[cfg(test)]
    fn with_boot_ready_roots(mut self, roots: BootReadyRoots) -> Self {
        self.boot_ready_roots = roots;
        self
    }

    /// The `stopping` said from here on is a stop on purpose, asked by `signal`.
    pub fn asked(&self, signal: &'static str) {
        self.asked.get_or_init(|| signal);
    }

    /// A whole new record for `phase`, `since` now: no `warm` rides over from the record before it.
    pub fn publish(&self, phase: Phase) -> io::Result<()> {
        self.publish_record(phase, None, None)
    }

    /// `ready`, with the bound its warm mark is owed by (`warm_by`, `warm_within` from now): a caller reads the record
    /// as still starting until it says `warm` or that bound passes.
    pub fn publish_ready(&self, warm_within: std::time::Duration, accepted_at: Option<f64>) -> io::Result<()> {
        self.publish_record(Phase::Ready, Some(warm_within), accepted_at)?;
        if let Some(global) = &self.global_dir {
            if let Err(e) = write_boot_ready_once_in(
                global,
                std::process::id(),
                self.start_ticks,
                &self.boot_ready_roots,
            ) {
                eprintln!("fleetd: boot-ready receipt: {e}");
            }
        }
        Ok(())
    }

    fn publish_record(&self, phase: Phase, warm_within: Option<std::time::Duration>, accepted_at: Option<f64>) -> io::Result<()> {
        let _one = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let since = now_unix()?;
        let record = PhaseRecord {
            pid: std::process::id(), boot_id: &self.boot_id, start_ticks: self.start_ticks,
            instance_id: &self.instance_id, epoch: self.epoch, phase, since, accepted_at,
            warm_by: warm_within.map(|w| since + w.as_secs_f64()),
            console: crate::startlog::console_url(),
            asked: self.asked.get().copied().filter(|_| phase == Phase::Stopping),
        };
        replace(&self.path, &fleetd_infra::json::encode(&record).map_err(io::Error::other)?)
    }

    pub fn publish_warm(&self) -> io::Result<bool> {
        let _one = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = match read_regular(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let Ok(Value::Object(mut record)) = fleetd_infra::json::decode::<Value>(&bytes) else { return Ok(false); };
        if record.get("pid") != Some(&Value::from(std::process::id()))
            || record.get("phase").and_then(Value::as_str) != Some("ready")
        {
            return Ok(false);
        }
        record.insert("warm".into(), Value::from(now_unix()?));
        replace(&self.path, &fleetd_infra::json::encode(&record).map_err(io::Error::other)?)?;
        Ok(true)
    }
}

/// A start takes the mark of a stop on purpose away before it does anything else: whoever starts the server wants it to
/// run, also when this start then fails. It leaves its own word and time there until it writes a record of its own, so a
/// caller waits this start out too (go/client sock.ComingBack). Any other record is left as it is, a serving front's above all.
pub fn forget_stop(state_root: &Path) -> io::Result<()> {
    let path = state_root.join(PHASE_FILE);
    let bytes = match read_regular(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        read => read?,
    };
    // A record that does not read is no mark for the client either; the start writes a whole one.
    let Ok(Value::Object(mut record)) = fleetd_infra::json::decode::<Value>(&bytes) else { return Ok(()) };
    if !record.contains_key("asked") {
        return Ok(());
    }
    record.insert("asked".into(), Value::from("start"));
    record.insert("since".into(), Value::from(now_unix()?));
    replace(&path, &fleetd_infra::json::encode(&record).map_err(io::Error::other)?)
}

/// The mark of a stop on purpose for a start that was stopped before it had a record of its own.
pub fn stopped_mid_start(state_root: &Path, signal: &'static str) -> io::Result<()> {
    let own = Publisher::new(state_root, String::new(), 0)?;
    own.asked(signal);
    own.publish(Phase::Stopping)
}

fn unset(epoch: &u64) -> bool {
    *epoch == 0
}

/// Say `starting` before composing an activated start. The caller already holds the identity writer lock, so a refused
/// contender cannot overwrite the serving front's record. Dials queued on the held socket then wait out composition
/// (client/internal/sock/wait.go `Starting`). The front publishes again once it has its instance and epoch (server::start).
pub fn announce_start(state_root: &Path) -> io::Result<()> {
    Publisher::new(state_root, String::new(), 0)?.publish(Phase::Starting)
}

/// Unix seconds, from duty 0's clock.
pub(crate) fn now_unix() -> io::Result<f64> {
    UtcTimestamp::now()
        .map(UtcTimestamp::as_unix_f64)
        .ok_or_else(|| io::Error::other("the clock does not read"))
}

#[cfg(target_os = "linux")]
fn read_kernel_boot_id() -> io::Result<String> {
    Ok(String::from_utf8(read_regular(Path::new("/proc/sys/kernel/random/boot_id"))?)
        .map_err(io::Error::other)?
        .trim()
        .to_owned())
}

#[cfg(not(target_os = "linux"))]
fn read_kernel_boot_id() -> io::Result<String> {
    let out = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()
        .or_else(|_| {
            std::process::Command::new("sysctl")
                .args(["-n", "kern.bootsessionuuid"])
                .output()
        });
    if let Ok(output) = out {
        if output.status.success() {
            if let Ok(text) = std::str::from_utf8(&output.stdout) {
                let id = text.trim();
                if valid_boot_id(id) {
                    return Ok(id.to_owned());
                }
            }
        }
    }
    Ok("unknown-boot".to_owned())
}

#[cfg(target_os = "linux")]
fn own_start_ticks() -> io::Result<u64> {
    start_ticks(Path::new("/proc/self/stat"))
}

#[cfg(not(target_os = "linux"))]
fn own_start_ticks() -> io::Result<u64> {
    static START_TICKS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let ticks = *START_TICKS.get_or_init(|| {
        let micros = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros())
            .unwrap_or(1);
        u64::try_from(micros).unwrap_or(u64::MAX).max(1)
    });
    Ok(ticks)
}

/// /proc/<pid>/stat's 22nd field, the 20th after a comm that may hold spaces and parentheses.
pub fn start_ticks(path: &Path) -> io::Result<u64> {
    let stat = String::from_utf8(read_regular(path)?).map_err(io::Error::other)?;
    let after = stat.rfind(')').map(|i| &stat[i + 1..]).unwrap_or("");
    after
        .split_whitespace()
        .nth(19)
        .and_then(|t| t.parse().ok())
        .ok_or_else(|| io::Error::other(format!("{} has no start tick", path.display())))
}

pub const SCHEMA_VERSION: u64 = 3;
pub const STATE_MODEL_FLOOR: u64 = 1;

/// The domain record: the id a proof signs (stable for a state root), the start epoch (one more at every start), and the
/// store versions the hello says. Members it does not model ride through every rewrite unchanged.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Domain {
    pub domain_id: String,
    pub epoch: u64,
    #[serde(default)]
    pub schema_version: Option<u64>,
    #[serde(default)]
    pub state_model_floor: Option<u64>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

impl Domain {
    /// Read the record, or mint one for a root that has none, and count this start.
    pub fn start(path: &Path) -> Result<Domain, String> {
        let domain = Self::next(path, None)?;
        domain.write(path)?;
        Ok(domain)
    }

    /// Write this record as the root's: a start beside a serving front does it only once it has the socket.
    pub fn write(&self, path: &Path) -> Result<(), String> {
        let bytes = fleetd_infra::json::encode(self).map_err(|e| e.to_string())?;
        replace(path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The record this start will write, computed and not written.
    pub fn next(path: &Path, store: Option<(&str, u64)>) -> Result<Domain, String> {
        let existing = match read_regular(path) {
            Ok(bytes) => {
                let old: Domain = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                if old.domain_id.is_empty() || old.domain_id.len() > 128 {
                    return Err(format!("{}: domain_id must be 1 to 128 characters", path.display()));
                }
                let v = (old.schema_version.unwrap_or(SCHEMA_VERSION), old.state_model_floor.unwrap_or(STATE_MODEL_FLOOR));
                if v != (SCHEMA_VERSION, STATE_MODEL_FLOOR) {
                    return Err(format!(
                        "{}: a store of schema_version {} and state_model_floor {}; this front reads schema_version {SCHEMA_VERSION} and state_model_floor {STATE_MODEL_FLOOR} (SCHEMA_UNSAFE)",
                        path.display(), v.0, v.1
                    ));
                }
                Some(old)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let next_epoch = |e: u64| e.checked_add(1).ok_or_else(|| format!("{}: epoch overflow", path.display()));
        let (domain_id, epoch, rest) = match (existing, store) {
            (Some(o), Some((sid, se))) if o.domain_id == sid => (sid.to_owned(), next_epoch(o.epoch)?.max(se), o.rest),
            (_, Some((sid, se))) => (sid.to_owned(), se.max(1), Map::new()),
            (Some(o), None) => (o.domain_id, next_epoch(o.epoch)?, o.rest),
            (None, None) => (hex_encode(&random_bytes::<16>().map_err(|e| format!("urandom: {e}"))?), 1, Map::new()),
        };
        Ok(Domain { domain_id, epoch, schema_version: Some(SCHEMA_VERSION), state_model_floor: Some(STATE_MODEL_FLOOR), rest })
    }
}

/// The release this front runs from (fleetd_infra::proc::release_of).
pub use fleetd_infra::proc::{own_release, release_of};
use fleetd_infra::proc::running_exe;

pub(crate) fn own_release_root() -> Option<std::path::PathBuf> {
    release_root_of(&running_exe()?).map(Path::to_path_buf)
}

/// What the landing engine's log of the project checked out at `repo` says of its main, for the score board.
pub(crate) fn main_read(global: &Path, repo: &Path) -> Result<fleetd_actuators::superfan::MainRead, String> {
    let url = fleetd_infra::routeread::project_identity(repo);
    let log = fleetd_land::lands::log_of(&global.join("land"), &url).ok_or_else(|| format!("no landing system stands for {url}"))?;
    log_read(&log)
}

/// What one landing log says of its main.
pub(crate) fn log_read(log: &Path) -> Result<fleetd_actuators::superfan::MainRead, String> {
    /// Every part of the engine writes once a minute: a log older than this says nothing of main now.
    const STILL_S: f64 = 600.0;
    let snap = fleetd_land::heads::main_snapshot(log).map_err(|e| e.0)?;
    let at = |ms: u64| ms as f64 / 1000.0;
    let written = snap.last_at_ms.map_or(0.0, at);
    let age_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()) - written;
    if age_s > STILL_S {
        return Err(fleetd_infra::reading::Unread::Stale { path: log.to_path_buf(), written, age_s, limit_s: STILL_S }.into());
    }
    let verdicts = snap.verdicts.into_iter().map(|v| serde_json::json!({"at": at(v.at_ms), "sha": v.commit, "red": v.red})).collect();
    let lands = snap.landed.into_iter().map(|l| serde_json::json!({"sha": l.commit, "ts": at(l.at_ms), "by": l.author})).collect();
    Ok(fleetd_actuators::superfan::MainRead { lands, verdicts })
}

/// Whether this process is the live resident's front: the `fleetd` binary of an INSTALLED release (the staged channel does not confer host-write authority) running inside the front's own systemd unit, the one `front_unit` names (`release.follow.front_unit`, as the follower that restarts it reads it).
pub(crate) fn is_live_resident(front_unit: &str) -> bool {
    let Some(exe) = running_exe() else { return false };
    let Ok(cgroup) = fleetd_infra::fs::read_regular(Path::new("/proc/self/cgroup")) else { return false };
    is_live_resident_for(front_unit, &exe, std::str::from_utf8(&cgroup).unwrap_or_default())
}

fn is_live_resident_for(front_unit: &str, exe: &Path, cgroup: &str) -> bool {
    use fleetd_release::door::DoorSettings;
    exe.file_name().is_some_and(|n| n == "fleetd")
        && release_root_of(exe)
            .and_then(|root| root.parent())
            .and_then(Path::file_name)
            .is_some_and(|name| name == DoorSettings::DEFAULT_RELEASES_DIR)
        && cgroup.lines().any(|line| {
            line.strip_prefix("0::/")
                .and_then(|path| path.rsplit('/').next())
                == Some(front_unit)
        })
}

/// Assets for either installed release channel, including the staged candidate before promotion.
pub fn release_root_of(exe: &Path) -> Option<&Path> {
    use fleetd_release::door::DoorSettings;

    let bin = exe.parent()?;
    let tree = bin.parent()?;
    let channel = tree.parent()?.file_name()?;
    let installed = channel == DoorSettings::DEFAULT_RELEASES_DIR
        || channel == DoorSettings::DEFAULT_STAGING_RELEASES_DIR;
    (bin.file_name()? == "bin" && installed).then_some(tree)
}

/// Write a whole record durably (duty 0's fsyncing replace): a reader sees the old record or the new one, never half,
/// and only the front's uid reads it. Published but not synced is a record that may not survive a crash: said, not fatal.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_mode(path, bytes, 0o600)
}

fn replace_mode(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    match replace_atomic(path, bytes, ReplaceOptions { mode }) {
        Ok(()) => Ok(()),
        Err(ReplaceError::PublishedButNotSynced(e)) => {
            eprintln!(
                "fleetd: {}: written, but its directory did not sync: {e}",
                path.display()
            );
            Ok(())
        }
        Err(ReplaceError::NotPublished(e)) => Err(e),
    }
}

fn valid_boot_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
}

fn ensure_real_dir(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular directory", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match std::fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(path)?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} is not a regular directory", path.display()),
                    ));
                }
                Ok(())
            }
            Err(ce) => Err(ce),
        },
        Err(e) => Err(e),
    }
}

fn parse_proc_btime(stat_text: &str) -> Option<u64> {
    stat_text.lines().find_map(|line| {
        let rest = line.strip_prefix("btime ")?;
        let val = rest.split_whitespace().next()?.parse::<u64>().ok()?;
        (val > 0).then_some(val)
    })
}

fn parse_proc_uptime_s(uptime_text: &str) -> Option<f64> {
    let val = uptime_text.split_whitespace().next()?.parse::<f64>().ok()?;
    (val.is_finite() && val >= 0.0).then_some(val)
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn parse_sysctl_boottime(text: &str) -> Option<u64> {
    let idx = text.find("sec")?;
    let rest = text[idx + 3..].trim_start().strip_prefix('=')?.trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let val = digits.parse::<u64>().ok()?;
    (val > 0).then_some(val)
}

#[cfg(not(target_os = "linux"))]
fn non_linux_btime() -> u64 {
    let out = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .or_else(|_| {
            std::process::Command::new("sysctl")
                .args(["-n", "kern.boottime"])
                .output()
        });
    out.ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|text| parse_sysctl_boottime(&text))
        .unwrap_or(0)
}

fn check_crypttab_absent(etc_root: &Path) -> bool {
    let path = etc_root.join("crypttab");
    match read_no_follow(&path, MAX_PROC_READ_BYTES, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Ok((bytes, _)) => match std::str::from_utf8(&bytes) {
            Ok(text) => !text.lines().any(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty() && !trimmed.starts_with('#')
            }),
            Err(_) => false,
        },
        Err(_) => false,
    }
}

fn resolve_effective_username(etc_root: &Path, uid_override: Option<u32>, fallback_user: Option<&str>) -> Option<String> {
    let uid = uid_override.unwrap_or_else(fleetd_infra::peer::effective_uid);
    let passwd_path = etc_root.join("passwd");
    if let Ok((bytes, _)) = read_no_follow(&passwd_path, MAX_PASSWD_READ_BYTES, false) {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            for line in text.lines() {
                let mut parts = line.split(':');
                let Some(name) = parts.next() else { continue };
                let _pw = parts.next();
                let Some(uid_str) = parts.next() else { continue };
                if uid_str.parse::<u32>().ok() == Some(uid) && valid_username(name) {
                    return Some(name.to_owned());
                }
            }
        }
    }
    if let Some(u) = fallback_user.filter(|s| valid_username(s)) {
        return Some(u.to_owned());
    }
    if uid_override.is_none() {
        for key in ["USER", "LOGNAME"] {
            if let Ok(val) = std::env::var(key) {
                if valid_username(&val) {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn check_linger_enabled(etc_root: &Path, linger_dir: &Path, uid_override: Option<u32>, fallback_user: Option<&str>) -> bool {
    let Some(user) = resolve_effective_username(etc_root, uid_override, fallback_user) else {
        return false;
    };
    let Ok(dir_meta) = std::fs::symlink_metadata(linger_dir) else {
        return false;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return false;
    }
    let marker = linger_dir.join(user);
    match std::fs::symlink_metadata(&marker) {
        Ok(meta) => !meta.file_type().is_symlink() && meta.is_file(),
        Err(_) => false,
    }
}

/// Write `<global>/.state/boot-ready/<boot_id>.json` and `latest.json` once per kernel boot
/// using parameterized system roots. Returns `Ok(true)` when minted, `Ok(false)` when this boot
/// already has a receipt.
fn write_boot_ready_once_in(
    global: &Path,
    pid: u32,
    start_ticks: u64,
    roots: &BootReadyRoots,
) -> io::Result<bool> {
    let boot_id_path = roots.proc_root.join("sys/kernel/random/boot_id");
    let boot_id = match read_no_follow(&boot_id_path, 4096, false) {
        Ok((boot_id_bytes, _)) => String::from_utf8(boot_id_bytes)
            .map_err(io::Error::other)?
            .trim()
            .to_owned(),
        #[cfg(not(target_os = "linux"))]
        Err(e) if e.kind() == io::ErrorKind::NotFound => read_kernel_boot_id()?,
        Err(e) => return Err(e),
    };
    if !valid_boot_id(&boot_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid kernel boot_id from {}", boot_id_path.display()),
        ));
    }

    let state_dir = global.join(".state");
    ensure_real_dir(&state_dir)?;
    let boot_dir = state_dir.join(BOOT_READY_DIR);
    ensure_real_dir(&boot_dir)?;

    let boot_path = boot_dir.join(format!("{boot_id}.json"));
    match std::fs::symlink_metadata(&boot_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", boot_path.display()),
            ));
        }
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let latest_path = boot_dir.join("latest.json");
    match std::fs::symlink_metadata(&latest_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", latest_path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let stat_path = roots.proc_root.join("stat");
    let btime = match read_no_follow(&stat_path, MAX_PROC_READ_BYTES, false) {
        Ok((stat_bytes, _)) => {
            let stat_text = std::str::from_utf8(&stat_bytes).map_err(io::Error::other)?;
            parse_proc_btime(stat_text)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{} has no valid btime", stat_path.display())))?
        }
        #[cfg(not(target_os = "linux"))]
        Err(e) if e.kind() == io::ErrorKind::NotFound => non_linux_btime(),
        Err(e) => return Err(e),
    };

    let now = UtcTimestamp::now().ok_or_else(|| io::Error::other("the clock does not read"))?;
    let uptime_path = roots.proc_root.join("uptime");
    let uptime_s = match read_no_follow(&uptime_path, 4096, false) {
        Ok((uptime_bytes, _)) => {
            let uptime_text = std::str::from_utf8(&uptime_bytes).map_err(io::Error::other)?;
            parse_proc_uptime_s(uptime_text)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{} has no valid uptime", uptime_path.display())))?
        }
        #[cfg(not(target_os = "linux"))]
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if btime > 0 { (now.as_unix_f64() - btime as f64).max(0.0) } else { 0.0 }
        }
        Err(e) => return Err(e),
    };
    let crypttab_absent = check_crypttab_absent(&roots.etc_root);
    let linger_enabled = check_linger_enabled(
        &roots.etc_root,
        &roots.linger_dir,
        roots.uid,
        roots.fallback_user.as_deref(),
    );
    let hands_free = crypttab_absent && linger_enabled;

    let record = BootReadyRecord {
        schema_version: BOOT_READY_SCHEMA_VERSION,
        boot_id,
        btime,
        ts_utc: now.format_utc_seconds(),
        ready_at: now.as_unix_f64(),
        uptime_s,
        pid,
        start_ticks,
        crypttab_absent,
        linger_enabled,
        hands_free,
        ok: hands_free,
    };
    let encoded = fleetd_infra::json::encode(&record).map_err(io::Error::other)?;
    replace_mode(&boot_path, &encoded, 0o644)?;
    replace_mode(&latest_path, &encoded, 0o644)?;
    Ok(true)
}

pub fn sd_notify(state: &str) {
    let Some(where_) = std::env::var_os("NOTIFY_SOCKET").filter(|v| !v.is_empty()) else { return };
    let Some(target) = where_.to_str() else { eprintln!("fleetd: sd_notify: NOTIFY_SOCKET is not UTF-8"); return };
    let send = || -> io::Result<()> {
        let sock = std::os::unix::net::UnixDatagram::unbound()?;
        if let Some(name) = target.strip_prefix('@') {
            #[cfg(target_os = "linux")]
            {
                use std::os::linux::net::SocketAddrExt;
                let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
                sock.send_to_addr(state.as_bytes(), &addr)?;
            }
            #[cfg(not(target_os = "linux"))]
            { let _ = name; return Err(io::Error::new(io::ErrorKind::Unsupported, "abstract notify sockets require linux")); }
        } else {
            sock.send_to(state.as_bytes(), target)?;
        }
        Ok(())
    };
    if let Err(e) = send() { eprintln!("fleetd: sd_notify {state:?} -> {target}: {e}"); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_domain_keeps_its_id_and_counts_its_starts() {
        let dir = std::env::temp_dir().join(format!("g5dom{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("domain.json");
        let first = Domain::start(&path).unwrap();
        let second = Domain::start(&path).unwrap();
        assert_eq!(first.domain_id, second.domain_id);
        assert_eq!((first.epoch, second.epoch), (1, 2));
        std::fs::write(&path, b"{").unwrap();
        assert!(
            Domain::start(&path).is_err(),
            "an unreadable record is never replaced by a new id"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_release_is_the_tree_two_up_from_the_binary_under_releases() {
        assert_eq!(
            release_of(Path::new("/e/releases/abc/bin/fleetd")).as_deref(),
            Some("abc")
        );
        assert_eq!(release_of(Path::new("/w/rust/target/debug/fleetd")), None);
        assert_eq!(release_of(Path::new("/fleetd")), None);
    }

    #[test]
    fn the_start_tick_reads() {
        assert!(own_start_ticks().unwrap() > 0);
    }

    #[test]
    fn parse_sysctl_boottime_extracts_positive_seconds() {
        assert_eq!(
            parse_sysctl_boottime("{ sec = 1797200000, usec = 123456 } Mon Dec 16 01:00:00 2026\n"),
            Some(1_797_200_000)
        );
        assert_eq!(parse_sysctl_boottime("{ sec=42, usec=0 }"), Some(42));
        assert_eq!(parse_sysctl_boottime("{ sec = 0, usec = 0 }"), None);
        assert_eq!(parse_sysctl_boottime("garbage"), None);
    }

    #[test]
    fn is_live_resident_requires_installed_fleetd_inside_front_unit() {
        let unit = &fleetd_infra::settings_read::fleet_default_text("release.follow.front_unit");
        let live_cg = format!("0::/user.slice/user-1000.slice/user@1000.service/fleet.slice/{unit}\n");
        let other_cg = "0::/user.slice/user-1000.slice/session-1.scope\n";
        let installed = Path::new("/e/releases/abc/bin/fleetd");
        let staged = Path::new("/e/releases-staging/abc/bin/fleetd");
        let build = Path::new("/w/rust/target/debug/fleetd");
        let other_bin = Path::new("/e/releases/abc/bin/fleetc");
        assert!(is_live_resident_for(unit, installed, &live_cg));
        // A channel move names another unit in release.follow.front_unit: that one is the resident from then on.
        let moved = "0::/user.slice/fleet.slice/fleet-fleetd-dev.service\n";
        assert!(is_live_resident_for("fleet-fleetd-dev.service", installed, moved), "the named unit is the resident");
        assert!(!is_live_resident_for("fleet-fleetd-dev.service", installed, &live_cg), "a unit no longer named is not");
        assert!(!is_live_resident_for(unit, staged, &live_cg), "staged channel never gets host-write authority");
        assert!(!is_live_resident_for(unit, installed, other_cg), "outside front unit never gets host-write authority");
        assert!(!is_live_resident_for(unit, build, &live_cg));
        assert!(!is_live_resident_for(unit, other_bin, &live_cg));
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-bootready-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plant_file(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// danger: stuck: the mark of a stop outlives the start that should end it, or a start eats a serving front's record
    #[test]
    fn a_start_takes_only_the_mark_of_a_stop_away() {
        let dir = tmp_dir("asked-to-stop");
        let path = dir.join(PHASE_FILE);
        forget_stop(&dir).unwrap();
        assert!(!path.exists(), "no record is no mark, and none is made");
        stopped_mid_start(&dir, "interrupt").unwrap();
        let read = || fleetd_infra::json::decode::<Value>(&std::fs::read(&path).unwrap()).unwrap();
        assert!(read()["asked"] == "interrupt" && read()["phase"] == "stopping");
        forget_stop(&dir).unwrap();
        assert!(read()["asked"] == "start" && read()["phase"] == "stopping", "{}", read());
        for kept in ["{\"pid\": 7, \"phase\": \"ready\"}", "{\"asked\": \"interr"] {
            std::fs::write(&path, kept).unwrap();
            forget_stop(&dir).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), kept);
        }
    }

    fn plant_boot_env(
        root: &Path,
        boot_id: &str,
        btime: u64,
        uptime: &str,
        user: &str,
        uid: u32,
        linger: bool,
    ) -> BootReadyRoots {
        let proc_root = root.join("proc");
        let etc_root = root.join("etc");
        let linger_dir = root.join("linger");
        plant_file(&proc_root.join("sys/kernel/random/boot_id"), &format!("{boot_id}\n"));
        plant_file(&proc_root.join("stat"), &format!("cpu 0 0 0 0\nbtime {btime}\nprocesses 100\n"));
        plant_file(&proc_root.join("uptime"), uptime);
        plant_file(
            &etc_root.join("passwd"),
            &format!("root:x:0:0:root:/root:/bin/sh\n{user}:x:{uid}:{uid}:{user}:/home/{user}:/bin/bash\n"),
        );
        std::fs::create_dir_all(&linger_dir).unwrap();
        if linger {
            plant_file(&linger_dir.join(user), "");
        }
        BootReadyRoots {
            proc_root,
            etc_root,
            linger_dir,
            uid: Some(uid),
            fallback_user: None,
        }
    }

    #[test]
    fn boot_ready_publish_writes_once_per_boot_and_refreshes_on_new_boot() {
        use std::os::unix::fs::PermissionsExt;

        let root = tmp_dir("write-once");
        let state_root = root.join("state");
        let global = root.join("global");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&global).unwrap();

        let boot1 = "11111111-2222-3333-4444-555555555555";
        let roots1 = plant_boot_env(&root, boot1, 1_797_200_000, "14.25 28.50\n", "operator", 2001, true);

        let pub1 = Publisher::new(&state_root, "inst-1".into(), 1)
            .unwrap()
            .with_global(&global)
            .with_boot_ready_roots(roots1.clone());
        pub1.publish_ready(std::time::Duration::from_secs(5), None).unwrap();

        let boot1_path = global.join(".state/boot-ready").join(format!("{boot1}.json"));
        let latest_path = global.join(".state/boot-ready/latest.json");
        let rec1: BootReadyRecord = serde_json::from_slice(&std::fs::read(&boot1_path).unwrap()).unwrap();
        let latest1: BootReadyRecord = serde_json::from_slice(&std::fs::read(&latest_path).unwrap()).unwrap();
        assert_eq!(rec1, latest1);
        assert_eq!(rec1.schema_version, BOOT_READY_SCHEMA_VERSION);
        assert_eq!(rec1.boot_id, boot1);
        assert_eq!(rec1.btime, 1_797_200_000);
        assert!((rec1.uptime_s - 14.25).abs() < 1e-6);
        assert!(rec1.crypttab_absent && rec1.linger_enabled && rec1.hands_free && rec1.ok);
        assert_eq!(std::fs::metadata(&boot1_path).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(std::fs::metadata(&latest_path).unwrap().permissions().mode() & 0o777, 0o644);

        // Second publish_ready in the same boot (hot-swap/restart) MUST NOT overwrite!
        plant_file(&roots1.proc_root.join("uptime"), "999.75 1500.00\n");
        let pub1_swap = Publisher::new(&state_root, "inst-2".into(), 2)
            .unwrap()
            .with_global(&global)
            .with_boot_ready_roots(roots1.clone());
        pub1_swap.publish_ready(std::time::Duration::from_secs(5), None).unwrap();

        let rec1_after: BootReadyRecord = serde_json::from_slice(&std::fs::read(&boot1_path).unwrap()).unwrap();
        let latest_after: BootReadyRecord = serde_json::from_slice(&std::fs::read(&latest_path).unwrap()).unwrap();
        assert_eq!(rec1_after, rec1, "same-boot hot-swap must not overwrite per-boot receipt");
        assert_eq!(latest_after, rec1, "same-boot hot-swap must not overwrite latest.json");

        // A new boot_id DOES mint a fresh receipt and updates latest.json.
        let boot2 = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        plant_file(&roots1.proc_root.join("sys/kernel/random/boot_id"), &format!("{boot2}\n"));
        plant_file(&roots1.proc_root.join("stat"), "cpu 0 0 0 0\nbtime 1797250000\n");
        plant_file(&roots1.proc_root.join("uptime"), "8.50 12.00\n");
        let pub2 = Publisher::new(&state_root, "inst-3".into(), 3)
            .unwrap()
            .with_global(&global)
            .with_boot_ready_roots(roots1);
        pub2.publish_ready(std::time::Duration::from_secs(5), None).unwrap();

        let boot2_path = global.join(".state/boot-ready").join(format!("{boot2}.json"));
        let rec2: BootReadyRecord = serde_json::from_slice(&std::fs::read(&boot2_path).unwrap()).unwrap();
        let latest2: BootReadyRecord = serde_json::from_slice(&std::fs::read(&latest_path).unwrap()).unwrap();
        assert_eq!(rec2, latest2);
        assert_eq!(rec2.boot_id, boot2);
        assert_eq!(rec2.btime, 1_797_250_000);
        assert!((rec2.uptime_s - 8.50).abs() < 1e-6);
        assert_eq!(
            serde_json::from_slice::<BootReadyRecord>(&std::fs::read(&boot1_path).unwrap()).unwrap(),
            rec1,
            "prior boot receipt remains preserved"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn boot_ready_active_crypttab_or_missing_linger_sets_hands_free_false() {
        // 1. Comment-only crypttab + linger enabled -> hands_free: true, ok: true.
        let root_ok = tmp_dir("crypttab-comments");
        let global_ok = root_ok.join("global");
        std::fs::create_dir_all(&global_ok).unwrap();
        let roots_ok = plant_boot_env(&root_ok, "boot-comments", 1_797_200_100, "10.0 20.0\n", "alice", 2002, true);
        plant_file(&roots_ok.etc_root.join("crypttab"), "# no encrypted root\n   \n# comment\n");
        assert!(write_boot_ready_once_in(&global_ok, 42, 100, &roots_ok).unwrap());
        let rec_ok: BootReadyRecord =
            serde_json::from_slice(&std::fs::read(global_ok.join(".state/boot-ready/latest.json")).unwrap()).unwrap();
        assert!(rec_ok.crypttab_absent && rec_ok.linger_enabled && rec_ok.hands_free && rec_ok.ok);
        let _ = std::fs::remove_dir_all(&root_ok);

        // 2. Active crypttab entry -> crypttab_absent: false, hands_free: false, ok: false.
        let root_crypt = tmp_dir("crypttab-active");
        let global_crypt = root_crypt.join("global");
        std::fs::create_dir_all(&global_crypt).unwrap();
        let roots_crypt = plant_boot_env(&root_crypt, "boot-crypt", 1_797_200_200, "11.0 22.0\n", "alice", 2002, true);
        plant_file(&roots_crypt.etc_root.join("crypttab"), "# active volume\nvault UUID=0000-1111 none luks\n");
        assert!(write_boot_ready_once_in(&global_crypt, 42, 100, &roots_crypt).unwrap());
        let rec_crypt: BootReadyRecord =
            serde_json::from_slice(&std::fs::read(global_crypt.join(".state/boot-ready/latest.json")).unwrap()).unwrap();
        assert!(!rec_crypt.crypttab_absent);
        assert!(rec_crypt.linger_enabled);
        assert!(!rec_crypt.hands_free && !rec_crypt.ok);
        let _ = std::fs::remove_dir_all(&root_crypt);

        // 3. Missing linger file -> linger_enabled: false, hands_free: false, ok: false.
        let root_nolinger = tmp_dir("no-linger");
        let global_nl = root_nolinger.join("global");
        std::fs::create_dir_all(&global_nl).unwrap();
        let roots_nl = plant_boot_env(&root_nolinger, "boot-nolinger", 1_797_200_300, "12.0 24.0\n", "operator", 2003, false);
        assert!(write_boot_ready_once_in(&global_nl, 42, 100, &roots_nl).unwrap());
        let rec_nl: BootReadyRecord =
            serde_json::from_slice(&std::fs::read(global_nl.join(".state/boot-ready/latest.json")).unwrap()).unwrap();
        assert!(rec_nl.crypttab_absent);
        assert!(!rec_nl.linger_enabled);
        assert!(!rec_nl.hands_free && !rec_nl.ok);
        let _ = std::fs::remove_dir_all(&root_nolinger);
    }

    #[test]
    fn boot_ready_refuses_symlink_receipt_and_dir() {
        let root = tmp_dir("symlink-refuse");
        let global = root.join("global");
        std::fs::create_dir_all(&global).unwrap();
        let roots = plant_boot_env(&root, "boot-sym", 1_797_200_400, "9.0 18.0\n", "operator", 2004, true);

        let outside = root.join("outside.json");
        plant_file(&outside, "untouched");
        let dir = global.join(".state/boot-ready");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("latest.json")).unwrap();

        let err = write_boot_ready_once_in(&global, 42, 100, &roots).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn domain_start_refuses_u64_max_epoch_without_panic() {
        let dir = std::env::temp_dir().join(format!("g5dommax-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("domain.json");
        let doc = serde_json::json!({"domain_id": "dom-max", "epoch": u64::MAX}).to_string();
        std::fs::write(&path, doc).unwrap();
        let res = Domain::start(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "u64::MAX epoch must return Err, not panic: {res:?}");
    }
}
