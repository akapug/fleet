//! Real Linux system probes for Duty 7 (`fleetd-release`):
//! - `/proc/<pid>` readers (`stat`, `cmdline`, `cwd`, `exe`, `maps`) and fail-closed
//!   `scan_proc_snapshot` for release GC custody (Rule 4 & Rule 7).
//! - Bounded `systemctl --user` unit inspection behind the `UnitInspector` trait so
//!   live estate operations read real systemd state while tests stay hermetic.
//! - Real handover precondition & poll probes (`run/ready.json`, `MainPID`, `/proc/<pid>/cwd`).
//! - Real active call-scope counting for `drain-calls`.
//! - Real pre-flip gate evaluation (`seatlines`, `slicelimits`, `rollupline`,
//!   `servicetier`, `start-rehearsal`).

use crate::door::{Channel, DoorSettings, PreFlipGateReport, ProcSnapshot};
use crate::follow::{DigestHandoverProbe, FollowSettings, HandoverPreconditions, HandoverProbe};
use crate::{validate_sha, ReleaseError, ReleaseSettings};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Parsed process metadata read from `/proc/<pid>/{stat,cmdline,cwd}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcInfo {
    pub pid: u32,
    pub comm: String,
    pub state: char,
    pub utime_ticks: u64,
    pub stime_ticks: u64,
    pub cmdline: Vec<String>,
    pub cwd: Option<String>,
}

/// Read `/proc/<pid>/stat`, `/proc/<pid>/cmdline`, and `/proc/<pid>/cwd` under `proc_root`.
pub fn read_proc_info(proc_root: &Path, pid: u32) -> Result<ProcInfo, ReleaseError> {
    let dir = proc_root.join(pid.to_string());
    let stat_raw = fs::read_to_string(dir.join("stat"))?;
    let (comm, state, utime_ticks, stime_ticks) = parse_proc_stat(&stat_raw).ok_or_else(|| {
        ReleaseError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("malformed /proc/{pid}/stat"),
        ))
    })?;

    let cmdline = match fs::read(dir.join("cmdline")) {
        Ok(bytes) => parse_proc_cmdline(&bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(ReleaseError::Io(err)),
    };

    let cwd = match fs::read_link(dir.join("cwd")) {
        Ok(path) => Some(path.display().to_string()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(ReleaseError::Io(err)),
    };

    Ok(ProcInfo { pid, comm, state, utime_ticks, stime_ticks, cmdline, cwd })
}

/// Parse `/proc/<pid>/stat`, handling spaces and parentheses inside `(comm)`.
pub fn parse_proc_stat(raw: &str) -> Option<(String, char, u64, u64)> {
    let (open, close) = (raw.find('(')?, raw.rfind(')')?);
    if close <= open { return None; }
    let comm = raw[open + 1..close].to_owned();
    let fields: Vec<&str> = raw[close + 1..].split_whitespace().collect();
    Some((comm, fields.first()?.chars().next()?, fields.get(11)?.parse::<u64>().ok()?, fields.get(12)?.parse::<u64>().ok()?))
}

fn parse_proc_cmdline(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// Scan `proc_root` (normally `/proc`) for live processes referencing release directories under any of `dirs` (the
/// releases dir, and the gc trash shelf whose entries are `<sha>.<time_ns>`) via `cwd`, `exe`, `cmdline`, or `maps`.
///
/// Fail-closed (GC Rule 7): any unreadable PID entry (other than `NotFound`, which indicates
/// a process exited mid-scan) sets `unreadable_pid_detected = true` so GC retains all releases.
pub fn scan_proc_snapshot(proc_root: &Path, dirs: &[&Path], sha_len: usize) -> ProcSnapshot {
    let entries = match fs::read_dir(proc_root) {
        Ok(rd) => rd,
        Err(_) => return ProcSnapshot::default(),
    };

    let mut prefixes: Vec<String> = Vec::new();
    for dir in dirs {
        for p in [dir.display().to_string(), dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()).display().to_string()] {
            if !prefixes.contains(&p) {
                prefixes.push(p);
            }
        }
    }

    let own_uid = fs::metadata("/proc/self").ok().map(|m| m.uid());
    let mut live_release_shas = BTreeSet::new();
    let mut unreadable_pid_detected = false;

    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => {
                unreadable_pid_detected = true;
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let pid_dir = entry.path();
        if !scan_single_pid(&pid_dir, own_uid, &prefixes, sha_len, &mut live_release_shas) {
            unreadable_pid_detected = true;
        }
    }

    ProcSnapshot {
        unreadable_pid_detected,
        live_release_shas,
    }
}

fn is_gone_err(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3)
}

fn scan_single_pid(
    pid_dir: &Path,
    own_uid: Option<u32>,
    prefixes: &[String],
    sha_len: usize,
    live_shas: &mut BTreeSet<String>,
) -> bool {
    let pid_uid = match fs::metadata(pid_dir) {
        Ok(m) => Some(m.uid()),
        Err(err) if is_gone_err(&err) => return true,
        Err(_) => None,
    };
    let mut unread: Vec<&str> = Vec::new();
    let mut denied: BTreeSet<&str> = BTreeSet::new();

    for link_name in ["cwd", "exe"] {
        match fs::read_link(pid_dir.join(link_name)) {
            Ok(target) => {
                collect_shas_from_text(&target.display().to_string(), prefixes, sha_len, live_shas);
            }
            Err(err) if is_gone_err(&err) => {}
            Err(err) => {
                unread.push(link_name);
                if err.kind() == io::ErrorKind::PermissionDenied {
                    denied.insert(link_name);
                }
            }
        }
    }

    match fs::read(pid_dir.join("cmdline")) {
        Ok(bytes) => {
            for arg in parse_proc_cmdline(&bytes) {
                collect_shas_from_text(&arg, prefixes, sha_len, live_shas);
            }
        }
        Err(err) if is_gone_err(&err) => {}
        Err(err) => {
            unread.push("cmdline");
            if err.kind() == io::ErrorKind::PermissionDenied {
                denied.insert("cmdline");
            }
        }
    }

    match fleetd_infra::fs::read_no_follow(&pid_dir.join("environ"), 4 << 20, false) {
        Ok((bytes, _)) => {
            for item in parse_proc_cmdline(&bytes) {
                collect_shas_from_text(&item, prefixes, sha_len, live_shas);
            }
        }
        Err(err) if is_gone_err(&err) => {}
        Err(err) => {
            unread.push("environ");
            if err.kind() == io::ErrorKind::PermissionDenied {
                denied.insert("environ");
            }
        }
    }

    match fs::read_to_string(pid_dir.join("maps")) {
        Ok(maps) => {
            for line in maps.lines() {
                collect_shas_from_text(line, prefixes, sha_len, live_shas);
            }
        }
        Err(err) if is_gone_err(&err) => {}
        Err(err) => {
            unread.push("maps");
            if err.kind() == io::ErrorKind::PermissionDenied {
                denied.insert("maps");
            }
        }
    }

    if unread.is_empty() {
        return true;
    }
    if let (Some(own), Some(uid)) = (own_uid, pid_uid) {
        if uid != own {
            return true;
        }
    }
    pid_holds_nothing(pid_dir, &unread, &denied, prefixes)
}

/// Gen3 `_holds_nothing` (deploy.py, bb99acf175): zombies (state Z/X), non-dumpable same-uid processes (exe, cwd,
/// environ all EACCES while cmdline read), and a process in a mount namespace of its own (a flatpak or app sandbox) whose
/// environ alone refuses, whose exe and cwd read outside every release and whose exe is no path in this namespace: it runs
/// from a root the door never builds (the door's and fabd's sandboxes bind / at /, so their exe paths are this namespace's).
/// 12-11 hub: the gen5 port left that clause out, so one Discord flatpak (environ EACCES) held every release of both
/// folders custody-unknown and each hourly pass moved nothing.
fn pid_holds_nothing(pid_dir: &Path, unread: &[&str], denied: &BTreeSet<&str>, prefixes: &[String]) -> bool {
    if unread == ["environ"] && denied.contains("environ") {
        let read = |p: &Path| fs::read_link(p).ok();
        if let (Some(exe), Some(cwd), Some(mine), Some(theirs)) = (
            read(&pid_dir.join("exe")),
            read(&pid_dir.join("cwd")),
            read(Path::new("/proc/self/ns/mnt")),
            read(&pid_dir.join("ns/mnt")),
        ) {
            // Only ENOENT for a real path is evidence of a different root. A lookup error or
            // procfs's synthetic " (deleted)" suffix can hide an ordinary host executable.
            let outside = |p: &Path| p.is_absolute() && !p.as_os_str().as_encoded_bytes().ends_with(b" (deleted)")
                && !prefixes.iter().any(|r| p.starts_with(r));
            if theirs != mine && outside(&exe) && outside(&cwd)
                && fs::symlink_metadata(&exe).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                return true;
            }
        }
    }
    if let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&pid_dir.join("stat"), 64 << 10, false) {
        if let Some((_, state, _, _)) = parse_proc_stat(&String::from_utf8_lossy(&bytes)) {
            if matches!(state, 'Z' | 'X') {
                return true;
            }
        }
    }
    let mut sorted = unread.to_vec();
    sorted.sort_unstable();
    let non_dumpable_shape = sorted == ["cwd", "environ", "exe"]
        || sorted == ["cwd", "environ", "exe", "maps"];
    non_dumpable_shape
        && denied.contains("exe")
        && denied.contains("cwd")
        && denied.contains("environ")
}

fn collect_shas_from_text(
    text: &str,
    prefixes: &[String],
    sha_len: usize,
    out: &mut BTreeSet<String>,
) {
    for prefix in prefixes {
        let needle = if prefix.ends_with('/') {
            prefix.clone()
        } else {
            format!("{prefix}/")
        };
        let mut cursor = text;
        while let Some(idx) = cursor.find(&needle) {
            let after = &cursor[idx + needle.len()..];
            if let Some(candidate) = after.get(..sha_len) {
                let boundary_ok = after
                    .as_bytes()
                    .get(sha_len)
                    .is_none_or(|&b| matches!(b, b'/' | b'.' | b' ' | b'\t' | b'\n' | b'\r' | b'\0'));
                if boundary_ok && validate_sha(candidate, sha_len).is_ok() {
                    out.insert(candidate.to_owned());
                }
            }
            cursor = after;
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded systemd user-unit inspection
// ---------------------------------------------------------------------------

/// Trait abstracting systemd user-unit queries so live runs use bounded `systemctl --user`
/// and tests inject hermetic unit state without touching host systemd.
pub trait UnitInspector {
    /// Return `MainPID` for a systemd user unit, or `None` if inactive / `0`.
    fn unit_main_pid(&self, unit: &str) -> Result<Option<u32>, ReleaseError>;
    /// Return whether `systemctl --user daemon-reload` succeeds.
    fn daemon_reload_ok(&self) -> Result<bool, ReleaseError>;
    /// Return currently active `fleet-call-*.scope` unit names.
    fn list_active_call_scopes(&self) -> Result<Vec<String>, ReleaseError>;
}

/// Real Linux systemd user-unit inspector using bounded `systemctl --user` invocations.
#[derive(Debug, Clone)]
pub struct LinuxUnitInspector {
    pub systemctl_path: PathBuf,
    pub timeout: Duration,
}

impl LinuxUnitInspector {
    pub const DEFAULT_SYSTEMCTL: &'static str = "systemctl";
    pub const DEFAULT_TIMEOUT_SECS: u64 = 10;

    pub fn new(timeout: Duration) -> Self {
        Self {
            systemctl_path: PathBuf::from(Self::DEFAULT_SYSTEMCTL),
            timeout,
        }
    }

    fn run_bounded(&self, args: &[&str]) -> Result<(bool, String), ReleaseError> {
        let mut cmd = Command::new(&self.systemctl_path);
        cmd.args(args);
        let got = fleetd_infra::child::bounded(&mut cmd, None, self.timeout)?;
        if !got.finished() {
            return Err(ReleaseError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("systemctl {} timed out after {}s", args.join(" "), self.timeout.as_secs()),
            )));
        }
        Ok((got.ok(), got.out_text()))
    }
}

impl Default for LinuxUnitInspector {
    fn default() -> Self {
        Self::new(Duration::from_secs(Self::DEFAULT_TIMEOUT_SECS))
    }
}

impl UnitInspector for LinuxUnitInspector {
    fn unit_main_pid(&self, unit: &str) -> Result<Option<u32>, ReleaseError> {
        if unit.is_empty() || unit.starts_with('-') || unit.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(ReleaseError::Usage(format!("invalid unit name {unit:?}")));
        }
        let (ok, stdout) = self.run_bounded(&["--user", "show", "-p", "MainPID", "--value", "--", unit])?;
        Ok(if ok { stdout.trim().parse::<u32>().ok().filter(|&pid| pid > 0) } else { None })
    }

    fn daemon_reload_ok(&self) -> Result<bool, ReleaseError> { Ok(self.run_bounded(&["--user", "daemon-reload"])?.0) }

    fn list_active_call_scopes(&self) -> Result<Vec<String>, ReleaseError> {
        let (ok, stdout) = self.run_bounded(&["--user", "list-units", "--type=scope", "--state=active", "--plain", "--no-legend", "--no-pager", "fleet-call-*.scope"])?;
        if !ok { return Ok(Vec::new()); }
        Ok(stdout.lines().filter_map(|line| line.split_whitespace().next()).filter(|name| name.starts_with("fleet-call-") && name.ends_with(".scope")).map(str::to_owned).collect())
    }
}

// ---------------------------------------------------------------------------
// Real handover, drain-calls, and pre-flip gate probes
// ---------------------------------------------------------------------------

/// Schema of `<estate_root>/run/ready.json` written by the serving front.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyRecord {
    pub pid: Option<u32>,
    pub sha: Option<String>,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub handover_supported: bool,
}

/// Read `<estate_root>/<ready_file_rel>` if present and valid JSON.
pub fn read_ready_record(estate_root: &Path, settings: &FollowSettings) -> Option<ReadyRecord> {
    let bytes = fs::read(estate_root.join(&settings.ready_file_rel)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Probe real handover preconditions from `<estate_root>/run/ready.json` and `UnitInspector`.
pub fn probe_handover_preconditions(estate_root: &Path, unit_name: &str, settings: &FollowSettings, inspector: &dyn UnitInspector) -> Result<HandoverPreconditions, ReleaseError> {
    let ready = read_ready_record(estate_root, settings);
    Ok(HandoverPreconditions {
        handover_supported: ready.as_ref().is_some_and(|r| r.handover_supported),
        ready_pid: ready.and_then(|r| r.pid),
        active_main_pid: inspector.unit_main_pid(unit_name)?,
        daemon_reload_ok: inspector.daemon_reload_ok()?,
    })
}

/// Take one live handover poll observation from `run/ready.json` and `/proc/<pid>/cwd`.
pub fn probe_handover_once(estate_root: &Path, proc_root: &Path, pid: u32, elapsed_secs: u64, settings: &FollowSettings) -> HandoverProbe {
    let ready = read_ready_record(estate_root, settings);
    let proc_cwd = fs::read_link(proc_root.join(pid.to_string()).join("cwd")).ok().map(|p| p.display().to_string());
    HandoverProbe { elapsed_secs, ready_sha: ready.as_ref().and_then(|r| r.sha.clone()), ready_flag: ready.as_ref().is_some_and(|r| r.ready), proc_cwd }
}

/// Take one digest-only warm handover observation: active unit `MainPID`, `run/ready.json`, and `/proc/<pid>/{cwd,exe}`.
pub fn probe_digest_handover_once(estate_root: &Path, proc_root: &Path, unit_name: &str, elapsed_secs: u64, settings: &FollowSettings, inspector: &dyn UnitInspector) -> Result<DigestHandoverProbe, ReleaseError> {
    let active_main_pid = inspector.unit_main_pid(unit_name)?;
    let ready = read_ready_record(estate_root, settings);
    let read_proc_link = |name: &str| active_main_pid.and_then(|pid| fs::read_link(proc_root.join(pid.to_string()).join(name)).ok()).map(|p| p.display().to_string());
    Ok(DigestHandoverProbe {
        elapsed_secs, active_main_pid, ready_pid: ready.as_ref().and_then(|r| r.pid),
        ready_sha: ready.as_ref().and_then(|r| r.sha.clone()), ready_flag: ready.as_ref().is_some_and(|r| r.ready),
        proc_cwd: read_proc_link("cwd"), proc_exe: read_proc_link("exe"),
    })
}

/// Count currently active `fleet-call-*.scope` units via `UnitInspector`.
pub fn count_active_call_scopes(inspector: &dyn UnitInspector) -> Result<usize, ReleaseError> {
    Ok(inspector.list_active_call_scopes()?.len())
}

/// Run one of the candidate's own gate programs with `args` and report whether it took.
///
/// gen3's `_candidate_lines`/`_seat_lines` run the candidate's script and refuse on rc != 0, on a timeout, or when the
/// program cannot run at all (`scripts/deploy.py:4123,4016`). The CANDIDATE's code is what runs, never the old
/// release's (the 11-10 "second writer" incident the docstrings name). A program that is absent, not executable, or has
/// no interpreter is refused too: the door never flips on an unasked question (`_start_rehearsal` docstring,
/// deploy.py:7070). -> `true` only when the program ran and reported success; every other outcome refuses.
fn run_gate_program(program: &Path, args: &[&str], settings: &ReleaseSettings) -> bool {
    let mut command = if settings.door.gate_interpreter.trim().is_empty() {
        // No configured interpreter: execute the program itself (a shebang'd script or a binary the candidate ships).
        Command::new(program)
    } else {
        let mut c = Command::new(&settings.door.gate_interpreter);
        c.arg("-I").arg(program);
        c
    };
    command.args(args);
    // Not runnable (missing, not executable, no interpreter), past its bound, or failing: each refuses alike.
    fleetd_infra::child::bounded(&mut command, None, Duration::from_secs(settings.door.render_timeout_secs.max(1)))
        .is_ok_and(|got| got.ok())
}

/// Resolve the user systemd unit directory (`$FLEET_USER_UNIT_DIR` overrides `DEFAULT_UNIT_DIR`,
/// matching gen3 `scripts/deploy.py::_unit_dir` and `fleetd/slicelimits.py::unit_dir`).
pub(crate) fn resolve_unit_dir(configured: &str) -> String {
    let raw = if configured.trim().is_empty()
        || configured == crate::door::DoorSettings::DEFAULT_UNIT_DIR
    {
        std::env::var("FLEET_USER_UNIT_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| crate::door::DoorSettings::DEFAULT_UNIT_DIR.to_owned())
    } else {
        configured.to_owned()
    };
    expand_home(&raw)
}

/// The `--apply --fab-settings <fab> --fleet-settings <fleet> --unit-dir <unit>` tail gen3's line scripts get
/// (`_seat_lines_verb`/`_candidate_lines`). A script that ignores a flag is unharmed; one that requires it is served.
fn line_gate_args(settings: &ReleaseSettings) -> Vec<String> {
    let fab = if settings.door.fab_settings_path.trim().is_empty() {
        fleetd_infra::fabhome::fab_home().map(|h| h.join("_global/settings.json").display().to_string()).unwrap_or_default()
    } else {
        expand_home(&settings.door.fab_settings_path)
    };
    let fleet = resolve_settings_path(&settings.door.fleet_settings_path, "FLEET_HOME", ".fleet");
    vec![
        "--apply".to_owned(),
        "--fab-settings".to_owned(),
        fab,
        "--fleet-settings".to_owned(),
        fleet,
        "--unit-dir".to_owned(),
        resolve_unit_dir(&settings.door.unit_dir),
    ]
}

/// A settings file path: the configured value, else `$HOME/<env>/...` — the `<home>/_global/settings.json` gen3's
/// `_fab_global`/`_fleet_global` build. Empty stays empty, which a gate program treats as "no settings file".
pub(crate) fn resolve_settings_path(configured: &str, home_env: &str, default_home: &str) -> String {
    if !configured.trim().is_empty() {
        return expand_home(configured);
    }
    let home = std::env::var(home_env)
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var("HOME").ok().filter(|h| !h.is_empty()))
        .unwrap_or_default();
    if home.is_empty() {
        return String::new();
    }
    if std::env::var(home_env).is_ok() {
        // `$FAB_HOME`/`$FLEET_HOME` name the home itself.
        Path::new(&home)
            .join("_global/settings.json")
            .display()
            .to_string()
    } else {
        Path::new(&home)
            .join(default_home)
            .join("_global/settings.json")
            .display()
            .to_string()
    }
}

/// Expand a leading `~` to `$HOME`; any other path is returned unchanged.
pub(crate) fn expand_home(path: &str) -> String {
    if let Some(home) = std::env::var("HOME").ok().filter(|h| !h.trim().is_empty()) {
        if let Some(rest) = path.strip_prefix("~/") {
            return Path::new(&home).join(rest).display().to_string();
        }
        if path == "~" {
            return home;
        }
    }
    path.to_owned()
}

/// Resolve the start-rehearsal program for a release (`settings.door.gate_start_rehearsal_rel`). The door's own script
/// run against the candidate release (gen3 `_rehearse_start`, scripts/start_rehearsal.py `--release <dir> --state-root
/// <state> --wait-s <timeout>`). A door install points the setting at an absolute path; a relative one is searched in
/// the candidate release (a candidate that carries its rehearsal) then the process directory. `None` everywhere means
/// the rehearsal cannot run here.
fn resolve_rehearsal(release_dir: &Path, settings: &ReleaseSettings) -> Option<PathBuf> {
    let rehearsal_setting = Path::new(&settings.door.gate_start_rehearsal_rel);
    if rehearsal_setting.is_absolute() {
        return rehearsal_setting
            .is_file()
            .then(|| rehearsal_setting.to_path_buf());
    }
    let in_release = release_dir.join(rehearsal_setting);
    if in_release.is_file() {
        Some(in_release)
    } else {
        rehearsal_setting
            .is_file()
            .then(|| rehearsal_setting.to_path_buf())
    }
}

/// Run the candidate's start rehearsal for `release_dir`, if it ships one. `None` when no rehearsal program resolves
/// (did not run); `Some(ok)` when the program ran, `ok` its exit status. The state root is the channel's front state
/// dir beside the releases root (`<root>/fleetd-front`, gen3's `_service_path(row, "state_root")` default).
pub(crate) fn run_start_rehearsal_for(
    release_dir: &Path,
    settings: &ReleaseSettings,
) -> Option<bool> {
    let rehearsal = resolve_rehearsal(release_dir, settings)?;
    let state_root = release_dir
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("fleetd-front").display().to_string())
        .unwrap_or_default();
    let release = release_dir.display().to_string();
    // gen3 `_start_rehearsal` (deploy.py:7199) gives the rehearsal `_door_setting(START_REHEARSAL_TIMEOUT_KEY)`
    // seconds, and a read that will not read refuses the same way: the rehearsal is not run, so the flip stops.
    let wait = match start_rehearsal_timeout_secs(&settings.door) {
        Ok(secs) => secs.to_string(),
        Err(_) => return None,
    };
    let rehearsal_args = [
        "--release",
        release.as_str(),
        "--state-root",
        state_root.as_str(),
        "--wait-s",
        wait.as_str(),
    ];
    Some(run_gate_program(&rehearsal, &rehearsal_args, settings))
}

/// The start rehearsal of `sha` on `channel`, named by estate and channel (the entry the rollback path uses). `None`
/// when the candidate ships no rehearsal program.
pub(crate) fn run_start_rehearsal(
    estate_root: &Path,
    channel: Channel,
    sha: &str,
    settings: &ReleaseSettings,
) -> Option<bool> {
    validate_sha(sha, settings.sha_hex_len).ok()?;
    let release_dir = channel.releases_root(estate_root, &settings.door).join(sha);
    if fs::symlink_metadata(&release_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    run_start_rehearsal_for(&release_dir, settings)
}

/// gen3 `START_REHEARSAL_KEY` (`scripts/deploy.py:7108`, `fleetd/defaults.d/door.json`: type choice, default
/// `"require"`, choices `require`/`off`).
const START_REHEARSAL_KEY: &str = "deploy.start_rehearsal";

/// gen3 `START_REHEARSAL_TIMEOUT_KEY` (`scripts/deploy.py:7108`, `fleetd/defaults.d/door.json`: type int,
/// default 120, bounds 5..=1800): the seconds the door gives one start rehearsal before it reads the rehearsal
/// as not run and refuses the flip.
const START_REHEARSAL_TIMEOUT_KEY: &str = "deploy.start_rehearsal_timeout_s";

/// Read `deploy.start_rehearsal_timeout_s` as gen3's `_door_setting` read it (deploy.py:7199 feeds it to
/// `_rehearse_start` as `--wait-s` and the subprocess bound): the host's override in `<fleet global>/settings.json`,
/// else the shipped catalog's default. -> `Ok(secs)` the seconds the door gives the rehearsal; `Err` refuses the
/// same way an unusable `deploy.start_rehearsal` does: the door never runs a rehearsal whose wait it cannot read.
fn start_rehearsal_timeout_secs(settings: &DoorSettings) -> Result<u64, String> {
    let value = crate::gc_holds::door_setting_override(settings, START_REHEARSAL_TIMEOUT_KEY)
        .map_err(|e| format!("{START_REHEARSAL_TIMEOUT_KEY} will not read: {e}"))?
        .or_else(|| {
            fleetd_store::settings::catalog::Catalog::shipped_fleet()
                .default_of(START_REHEARSAL_TIMEOUT_KEY)
                .map(fleetd_store::settings::val::to_serde)
        });
    match value {
        None => Err(format!("the shipped catalog has no {START_REHEARSAL_TIMEOUT_KEY}")),
        Some(v) => v
            .as_u64()
            .ok_or_else(|| {
                format!(
                    "{START_REHEARSAL_TIMEOUT_KEY} is {} and not an int",
                    serde_json::to_string(&v).unwrap_or_else(|_| "an unusable value".to_owned())
                )
            }),
    }
}

/// Read `deploy.start_rehearsal` as gen3's `_door_setting` read it (deploy.py:7177): the host's override in
/// `<fleet global>/settings.json` through its `--until` deadline, else the shipped catalog's default. A key the
/// settings map does not carry reads its catalog default (`"require"`); only a present value of the wrong type or
/// outside its choices is refused. -> `Ok(true)` rehearses (`"require"`), `Ok(false)` skips (`"off"`), `Err` refuses.
fn start_rehearsal_choice(settings: &DoorSettings) -> Result<bool, String> {
    let value = crate::gc_holds::door_setting_override(settings, START_REHEARSAL_KEY)
        .map_err(|e| format!("{START_REHEARSAL_KEY} will not read: {e}"))?
        .or_else(|| {
            fleetd_store::settings::catalog::Catalog::shipped_fleet()
                .default_of(START_REHEARSAL_KEY)
                .map(fleetd_store::settings::val::to_serde)
        });
    match value {
        None => Err(format!("the shipped catalog has no {START_REHEARSAL_KEY}")),
        Some(v) => match v.as_str() {
            Some("require") => Ok(true),
            Some("off") => Ok(false),
            _ => Err(format!(
                "{START_REHEARSAL_KEY} is {} and not one of require, off",
                serde_json::to_string(&v).unwrap_or_else(|_| "an unusable value".to_owned())
            )),
        },
    }
}

/// Evaluate the five pre-flip gates gen3 requires before a flip (`scripts/deploy.py`), running the CANDIDATE's own
/// code for each and refusing on failure with gen3's rule:
///
/// 1. seatlines — `_seat_lines` (deploy.py:4016): the candidate's `fleetd/seatlines.py --apply` writes every seat line
///    over the user's unit directory and reads each back; rc not 0 refuses. "SEAT LINES NOT TAKEN, the flip stops here".
/// 2. slicelimits — `_slice_lines` (deploy.py:4073): the candidate's `fleetd/slicelimits.py` writes the slice layout
///    and each quota period, then reads it back. "SLICE LINES NOT TAKEN".
/// 3. rollupline — `_rollup_line` (deploy.py:4086): the candidate's `fleetd/rollupline.py` writes the console
///    rollup's MemoryMax/MemoryHigh, reloads and reads the line back. "ROLLUP LINES NOT TAKEN".
/// 4. servicetier — `_service_tier` (deploy.py:4098): the candidate's `fleetd/servicetier.py` writes servicetier.slice
///    and its Slice= drop-ins, reloads and reads the slice's line back. "SERVICE-TIER LINES NOT TAKEN".
/// 5. start-rehearsal — `_start_rehearsal` (deploy.py:7070) running `scripts/start_rehearsal.py`: the CANDIDATE's own
///    fleetd opens a private copy of this host's store before the pointer moves; a candidate that cannot start refuses.
///    "START REHEARSAL FAILED, the flip stops here".
///
/// Each is a write-and-read-back (or start-the-candidate) that RUNS the candidate tree; a readability check or a digest
/// is NOT the gate. A gate that cannot run refuses exactly like one that failed ("the door never stops a front on an
/// unasked question"). The artifact's seal is verified by `door::flip_locked` (via `verify_artifact`) before it calls
/// `check`; that is a precondition of any flip, never one of these five gates. A gate this copy does not resolve to a
/// program (the candidate ships none) reports `None` and refuses, so a flip may not assert a gate it did not perform.
pub fn run_pre_flip_gates(
    estate_root: &Path,
    channel: Channel,
    sha: &str,
    settings: &ReleaseSettings,
) -> PreFlipGateReport {
    run_pre_flip_gates_with(estate_root, channel, sha, settings, "")
}

/// `run_pre_flip_gates`, but a gate program the candidate does not ship is recorded SKIPPED with `absent_reason`
/// instead of unaccounted. THE DEPLOY, BREAK-GLASS AND ROLLBACK paths use `run_pre_flip_gates` (empty reason): gen3
/// refuses a candidate whose gate program is absent, and "the door never stops a front on an unasked question." Only a
/// caller with a genuine staging-grade reason (an interchange fixture, a hermetic test) passes one, and it is written
/// into the report so a reader never mistakes the skip for a pass.
pub fn run_pre_flip_gates_with(
    estate_root: &Path,
    channel: Channel,
    sha: &str,
    settings: &ReleaseSettings,
    absent_reason: &str,
) -> PreFlipGateReport {
    let empty_report = || PreFlipGateReport {
        seatlines_ok: None,
        slicelimits_ok: None,
        rollupline_ok: None,
        servicetier_ok: None,
        start_rehearsal_ok: None,
        executed: Vec::new(),
        skipped: BTreeMap::new(),
    };
    if validate_sha(sha, settings.sha_hex_len).is_err() {
        return empty_report();
    }
    let release_dir = channel.releases_root(estate_root, &settings.door).join(sha);
    if fs::symlink_metadata(&release_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return empty_report();
    }
    let args = line_gate_args(settings);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut ran = Vec::new();
    let mut skipped = BTreeMap::new();
    let mut gate = |name: &str, rel: &str| -> Option<bool> {
        let path = release_dir.join(rel);
        if !path.is_file() {
            if !absent_reason.is_empty() {
                skipped.insert(name.to_owned(), absent_reason.to_owned());
            }
            return None;
        }
        let ok = run_gate_program(&path, &arg_refs, settings);
        if ok {
            ran.push(name.to_owned());
        }
        Some(ok)
    };
    let seatlines_ok = gate("seatlines", &settings.door.gate_seatlines_rel);
    let slicelimits_ok = gate("slicelimits", &settings.door.gate_slicelimits_rel);
    let rollupline_ok = gate("rollupline", &settings.door.gate_rollupline_rel);
    let servicetier_ok = gate("servicetier", &settings.door.gate_servicetier_rel);
    // gen3 `_start_rehearsal` (deploy.py:7165) reads `deploy.start_rehearsal` before it asks: `off` skips the
    // rehearsal and says so (the door flips without asking), `require` (the catalog default) runs it. A value that
    // is not one of the choices, or a settings read that will not read, refuses: the door never flips on an
    // unasked question.
    let start_rehearsal_ok = match start_rehearsal_choice(&settings.door) {
        Err(_) => Some(false),
        Ok(false) => {
            skipped.insert(
                "start-rehearsal".to_owned(),
                format!("{START_REHEARSAL_KEY} is off: the door flips without asking"),
            );
            None
        }
        Ok(true) => match run_start_rehearsal_for(&release_dir, settings) {
            Some(ok) => {
                if ok {
                    ran.push("start-rehearsal".to_owned());
                }
                Some(ok)
            }
            None => {
                if !absent_reason.is_empty() {
                    skipped.insert("start-rehearsal".to_owned(), absent_reason.to_owned());
                }
                None
            }
        },
    };
    PreFlipGateReport {
        seatlines_ok,
        slicelimits_ok,
        rollupline_ok,
        servicetier_ok,
        start_rehearsal_ok,
        executed: ran,
        skipped,
    }
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn collect_shas_from_text_non_ascii_after_prefix_does_not_panic() {
        let text = "/srv/fleet/releases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaé/bin";
        let prefixes = vec!["/srv/fleet/releases".to_owned()];
        let mut out = BTreeSet::new();
        collect_shas_from_text(text, &prefixes, 40, &mut out);
        assert!(out.is_empty());
    }
}
