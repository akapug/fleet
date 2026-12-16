//! Gen5 Duty 7 (`fleetd-release`): release door, systemd units, follow/handover,
//! post-flip canary, certified export, `fleet pieces` DAG, and `move_seat`.

// Shipped code forbids unsafe; the unit tests deny it, so the memory teeth's counting allocator (fleetd-infra
// tests/support/teeth.rs, `#[allow(unsafe_code)]` on its one impl) can be their allocator.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

/// The duty this crate owns, as PLAN.md names it (the front's ledger and typed refusals read it).
pub const DUTY: &str = "release door + deploy";

pub mod argv;
pub mod boxweight;
pub mod canary;
pub mod door;
pub mod duty;
pub mod export;
pub mod export_pieces;
pub mod follow;
pub mod gen5follow;
mod gen5follow_build;
pub mod gen5land;
pub mod gen5watch;
mod gc_holds;
pub mod pieces;
pub mod nightly;
pub mod probes;
pub mod releaselag;
mod route_unit_install;
pub mod route_units;
pub mod units;

pub use duty::{release_writes, serve_release_argv, ReleaseDuty};

/// Process-wide bounded export caches reported to the front's heap census.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    export::blobcache::census()
}

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Standard process exit codes for release door and routed CLI verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitCode {
    Ok,
    Err,
    Usage,
    Blocked,
    TempFail,
}

impl ExitCode {
    pub const CODE_OK: i32 = 0;
    pub const CODE_ERR: i32 = 1;
    pub const CODE_USAGE: i32 = 2;
    pub const CODE_BLOCKED: i32 = 3;
    pub const CODE_EX_TEMPFAIL: i32 = 75;

    pub fn code(self) -> i32 {
        match self {
            Self::Ok => Self::CODE_OK,
            Self::Err => Self::CODE_ERR,
            Self::Usage => Self::CODE_USAGE,
            Self::Blocked => Self::CODE_BLOCKED,
            Self::TempFail => Self::CODE_EX_TEMPFAIL,
        }
    }
}

/// Unified typed error for all Duty 7 operations.
#[derive(Debug)]
pub enum ReleaseError {
    Usage(String),
    InvalidSha(String),
    NotFound(String),
    SymlinkEscape { path: String, target: String },
    Tampered { path: String, detail: String },
    ManifestInvalid(String),
    GateFailed { gate: String, detail: String },
    FrontMismatch { expected: String, actual: Option<String> },
    ChannelMismatch { expected: String, actual: String },
    Blocked(String),
    LockBusy(String),
    ForbiddenSlice(String),
    InvalidCpuWeight(u32),
    CpuIdleForbidden(String),
    InvalidPathDir { dir: String, reason: String },
    ExportRefused(Vec<export_pieces::ExportRefusal>),
    PieceDependencyBlocked { piece: String, dependents: Vec<String> },
    /// A verb another duty owns by the ledger (`ledger/rows.jsonl`): refused here by name, never answered "ok".
    OtherDuty { verb: String, owner: String },
    Io(std::io::Error),
    Json(serde_json::Error),
}

impl ReleaseError {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Usage(_)
            | Self::InvalidSha(_)
            | Self::InvalidCpuWeight(_)
            | Self::InvalidPathDir { .. } => ExitCode::Usage,
            Self::Blocked(_)
            | Self::GateFailed { .. }
            | Self::FrontMismatch { .. }
            | Self::ChannelMismatch { .. }
            | Self::ForbiddenSlice(_)
            | Self::CpuIdleForbidden(_)
            | Self::ExportRefused(_)
            | Self::PieceDependencyBlocked { .. }
            | Self::OtherDuty { .. } => ExitCode::Blocked,
            Self::LockBusy(_) => ExitCode::TempFail,
            Self::NotFound(_)
            | Self::SymlinkEscape { .. }
            | Self::Tampered { .. }
            | Self::ManifestInvalid(_)
            | Self::Io(_)
            | Self::Json(_) => ExitCode::Err,
        }
    }
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) => write!(f, "usage error: {msg}"),
            Self::InvalidSha(sha) => write!(f, "invalid 40-hex release sha: {sha}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::SymlinkEscape { path, target } => {
                write!(f, "symlink escape at {path} -> {target}")
            }
            Self::Tampered { path, detail } => write!(f, "artifact tampered at {path}: {detail}"),
            Self::ManifestInvalid(msg) => write!(f, "invalid artifact manifest: {msg}"),
            Self::GateFailed { gate, detail } => write!(f, "pre-flip gate {gate} failed: {detail}"),
            Self::FrontMismatch { expected, actual } => write!(
                f,
                "front mismatch: expected {expected}, actual {}",
                actual.as_deref().unwrap_or("<none>")
            ),
            Self::ChannelMismatch { expected, actual } => {
                write!(f, "channel mismatch: expected {expected}, actual {actual}")
            }
            Self::Blocked(msg) => write!(f, "blocked: {msg}"),
            Self::LockBusy(msg) => write!(f, "lock busy: {msg}"),
            Self::ForbiddenSlice(slice) => write!(f, "forbidden systemd slice: {slice}"),
            Self::InvalidCpuWeight(w) => write!(f, "invalid CPUWeight: {w}"),
            Self::CpuIdleForbidden(detail) => write!(f, "cpu.idle must be 0: {detail}"),
            Self::InvalidPathDir { dir, reason } => {
                write!(f, "invalid unit PATH dir '{dir}': {reason}")
            }
            Self::ExportRefused(refusals) => {
                write!(f, "export refused ({} violation(s))", refusals.len())
            }
            Self::PieceDependencyBlocked { piece, dependents } => write!(
                f,
                "piece '{piece}' required by installed dependent(s): {}",
                dependents.join(", ")
            ),
            Self::OtherDuty { verb, owner } => {
                write!(f, "{verb} is not served by duty 7: the ledger gives it to {owner}")
            }
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Json(err) => write!(f, "json error: {err}"),
        }
    }
}

impl std::error::Error for ReleaseError {}

impl From<std::io::Error> for ReleaseError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for ReleaseError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Aggregate settings for all Duty 7 modules. Every limit, timeout, interval,
/// retry count, mode, path, and policy is configured here with named defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseSettings {
    pub estate_root: PathBuf,
    #[serde(default)]
    pub global_root: Option<PathBuf>,
    pub sha_hex_len: usize,
    pub door: door::DoorSettings,
    pub units: units::UnitsSettings,
    pub follow: follow::FollowSettings,
    pub canary: canary::CanarySettings,
    pub export_pieces: export_pieces::ExportPiecesSettings,
    #[serde(default)]
    pub lag: releaselag::LagSettings,
}

impl ReleaseSettings {
    pub const DEFAULT_SHA_HEX_LEN: usize = 40;
    pub const DEFAULT_ESTATE_ROOT: &'static str = "/var/lib/fleet";

    pub fn with_estate_root(estate_root: impl Into<PathBuf>) -> Self {
        Self {
            estate_root: estate_root.into(),
            ..Self::default()
        }
    }
}

impl Default for ReleaseSettings {
    fn default() -> Self {
        Self {
            estate_root: PathBuf::from(Self::DEFAULT_ESTATE_ROOT),
            global_root: None,
            sha_hex_len: Self::DEFAULT_SHA_HEX_LEN,
            door: door::DoorSettings::default(),
            units: units::UnitsSettings::default(),
            follow: follow::FollowSettings::default(),
            canary: canary::CanarySettings::default(),
            export_pieces: export_pieces::ExportPiecesSettings::default(),
            lag: releaselag::LagSettings::default(),
        }
    }
}

/// Structured output returned by the Duty 7 command router.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandOutput {
    pub exit_code: ExitCode,
    pub stdout: String,
    pub stderr: String,
    pub payload: Option<serde_json::Value>,
}

impl CommandOutput {
    pub fn ok(stdout: impl Into<String>, payload: Option<serde_json::Value>) -> Self {
        Self {
            exit_code: ExitCode::Ok,
            stdout: stdout.into(),
            stderr: String::new(),
            payload,
        }
    }

    pub fn with_exit(
        exit_code: ExitCode,
        stdout: impl Into<String>,
        stderr: impl Into<String>,
        payload: Option<serde_json::Value>,
    ) -> Self {
        Self {
            exit_code,
            stdout: stdout.into(),
            stderr: stderr.into(),
            payload,
        }
    }
}

/// The release door subcommands (porting `scripts/deploy.py` and `scripts/move_seat.py` behaviour).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DoorCommand {
    Mint {
        source_dir: PathBuf,
        sha: String,
        channel: door::Channel,
    },
    Deploy {
        sha: String,
        channel: door::Channel,
        gates: door::PreFlipGateReport,
    },
    Hotfix {
        sha: String,
        channel: door::Channel,
        reason: String,
        gates: door::PreFlipGateReport,
    },
    Promote {
        sha: String,
    },
    Rollback {
        channel: door::Channel,
        target_sha: String,
        expected_front: Option<String>,
    },
    Status {
        channel: door::Channel,
    },
    StatusAll,
    Ledger,
    Hold {
        reason: Option<String>,
        clear: bool,
    },
    Promotion,
    Pin {
        sha: String,
        reason: String,
    },
    Unpin {
        sha: String,
    },
    /// Point `<estate>/front-seats/<seat>` at the gen5 `live` link or one gen5 release (gen3 `move_seat.py`).
    /// An exact release sha only (gen5's, else this estate's own).
    SeatPin {
        seat: String,
        target: String,
        reason: Option<String>,
        actor: Option<String>,
        dry_run: bool,
    },
    /// Put back the seat's prior pin, else remove `<estate>/front-seats/<seat>`.
    SeatUnpin {
        seat: String,
        actor: Option<String>,
        dry_run: bool,
    },
    Seats,
    Hooks,
    ClaudeChanges,
    StartRehearsal {
        sha: String,
        channel: door::Channel,
    },
    RestartResidents {
        units: Vec<String>,
    },
    RestartResidentsPaced {
        units: Vec<String>,
        live_jobs: Option<usize>,
        batch_size: Option<usize>,
    },
    HandRollback {
        channel: door::Channel,
        target_sha: String,
        actor: String,
        reason: String,
    },
    RollbackHold {
        channel: door::Channel,
        target_sha: Option<String>,
        reason: Option<String>,
        expires_at: Option<u64>,
        clear: bool,
    },
    ForkWatch {
        channel: door::Channel,
        forks_per_sec: Option<f64>,
    },
    SettingCanaryOpen {
        key: String,
        old_value: serde_json::Value,
        new_value: serde_json::Value,
        actor: String,
        reason: String,
        incarnation: String,
        release_sha: Option<String>,
    },
    SettingCanaryTick {
        settings_file: Option<PathBuf>,
    },
    SettingCanaryStatus,
    InstallUnits { channel: door::Channel, sha: String, scope: Option<String>, unit_dir: Option<PathBuf> },
    GateUnits { channel: door::Channel, sha: String, scope: Option<String>, unit_dir: Option<PathBuf>, bed: bool },
    InstallLandResident { dest_key: String, repo_dir: String, queue_dir: String, unit_dir: Option<PathBuf>, tmpdir: Option<String>, enable_boot: bool },
    BoxWeight { apply: bool, settings_file: Option<PathBuf>, unit_dir: Option<PathBuf> },
    PointCurrent { channel: door::Channel, sha: String },
    DrainCalls {
        active_calls: usize,
        elapsed_secs: u64,
    },
    Gc {
        channel: door::Channel,
        mode: door::GcMode,
        proc_snapshot: door::ProcSnapshot,
    },
    Duties,
    HostFiles,
    NativeRoutePlan,
}

/// Top-level routed CLI verbs owned by Duty 7.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RouteCommand {
    FabReleaseFollow(follow::FollowAction),
    FabReleaseNightly(follow::NightlyAction),
    FabReleaseExportFollow(export_pieces::ExportFollowAction),
    FleetPieces(export_pieces::PiecesAction),
    FabSliceLimits {
        policy: units::SlicePolicy,
        cgroup_cpu_idle: Option<String>,
    },
    Door(DoorCommand),
}

/// Dispatch a Duty 7 command against the configured estate and settings.
pub fn dispatch(
    command: RouteCommand,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<CommandOutput, ReleaseError> {
    match command {
        RouteCommand::FabReleaseFollow(action) => {
            follow::run_follow_action(&settings.estate_root, action, settings, now_secs)
        }
        RouteCommand::FabReleaseNightly(action) => {
            follow::run_nightly_action(&settings.estate_root, action, settings, now_secs)
        }
        RouteCommand::FabReleaseExportFollow(action) => {
            export_pieces::run_export_follow(&settings.estate_root, action, &settings.export_pieces, now_secs)
        }
        RouteCommand::FleetPieces(action) => {
            export_pieces::run_pieces_action(&settings.estate_root, action, &settings.export_pieces, now_secs)
        }
        RouteCommand::FabSliceLimits {
            policy,
            cgroup_cpu_idle,
        } => {
            units::validate_slice_policy(&policy, &settings.units)?;
            if let Some(raw) = cgroup_cpu_idle.as_deref() {
                units::verify_cgroup_readback(raw, &settings.units)?;
            }
            let val = serde_json::to_value(&policy)?;
            Ok(CommandOutput::ok(
                format!("slice {} cpu_weight={}", policy.slice, policy.cpu_weight),
                Some(val),
            ))
        }
        RouteCommand::Door(door_cmd) => {
            door::run_door_command(&settings.estate_root, door_cmd, settings, now_secs)
        }
    }
}

/// Return current UNIX timestamp in seconds from `fleetd_infra::time::UtcTimestamp`.
/// Returns `None` if the wall clock is unreadable or before the UNIX epoch.
pub fn now_epoch_secs() -> Option<u64> {
    let (secs, _) = fleetd_infra::time::UtcTimestamp::now()?.unix_parts();
    u64::try_from(secs).ok()
}

/// Validate that a release SHA is exact lowercase hex of configured length (default 40).
pub fn validate_sha(sha: &str, expected_len: usize) -> Result<(), ReleaseError> {
    if sha.len() != expected_len
        || !sha
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(ReleaseError::InvalidSha(sha.to_owned()));
    }
    Ok(())
}

fn current_umask() -> Option<u32> {
    // fail-open-allow: reading /proc/self/status Umask; unreadable procfs fails closed to umask 0o077 (0600)
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Umask:") {
            return u32::from_str_radix(rest.trim(), 8).ok();
        }
    }
    None
}

/// Filter `base_mode` through the current process umask (failing closed to `0o077` if unreadable).
pub(crate) fn umask_filtered_mode(base_mode: u32) -> u32 {
    let umask = current_umask().unwrap_or(0o077);
    (base_mode & 0o777) & !umask
}

/// Atomically write bytes to `path` via sibling temp file + rename with `base_mode` filtered by process umask.
pub(crate) fn atomic_write_file_with_mode(
    path: &Path,
    bytes: &[u8],
    base_mode: u32,
) -> Result<(), ReleaseError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.file_name().and_then(|n| n.to_str()).is_none() {
        return Err(ReleaseError::Usage(format!("invalid target path: {}", path.display())));
    }
    let mode = umask_filtered_mode(base_mode);
    fleetd_infra::fs::replace_atomic(path, bytes, fleetd_infra::fs::ReplaceOptions { mode })
        .map_err(|err| match err {
            fleetd_infra::fs::ReplaceError::NotPublished(e)
            | fleetd_infra::fs::ReplaceError::PublishedButNotSynced(e) => ReleaseError::Io(e),
        })
}

/// Atomically write bytes to `path` via sibling temp file + rename.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), ReleaseError> {
    atomic_write_file_with_mode(path, bytes, 0o644)
}

/// Append one compact JSON line to a `.jsonl` ledger file, creating parent dirs if needed.
pub fn append_jsonl_line<T: Serialize>(path: &Path, record: &T) -> Result<(), ReleaseError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    let mut f = fleetd_infra::fs::open_no_follow(
        path,
        OpenOptions::new().create(true).append(true),
        true,
    )?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ledger target is not a regular file",
        )
        .into());
    }
    f.write_all(&bytes)?;
    f.sync_all()?;
    Ok(())
}

/// Read all non-empty JSONL records from a file (returns empty Vec if file does not exist).
pub fn read_jsonl_lines<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>, ReleaseError> {
    let file = match fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file").into());
    }
    // A line at a time (fleetd_infra::lines), never the file whole.
    let mut out = Vec::new();
    for line in fleetd_infra::lines::Lines::new(file, 0).text() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(serde_json::from_str::<T>(trimmed)?);
    }
    Ok(out)
}

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;

#[cfg(test)]
mod ledger_stream_tooth {
    //! The 12-07 memory tooth: this reader over a 64 MiB ledger whose answer is small holds at most a quarter of the file
    //! at once (the thread's heap high water, crate::teeth::PeakCounting); read whole, it held the file and more.
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-release-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_jsonl_record_reads_a_line_at_a_time() {
        let d = dir();
        let path = d.join("record.jsonl");
        tooth_ledger(&path, format!("{}\n", " ".repeat(1023)).as_bytes()).unwrap();
        let _ = line;
        let (got, held) = peak(|| read_jsonl_lines::<serde_json::Value>(&path).unwrap());
        assert!(got.is_empty(), "a blank line is no record");
        assert!(held < TOOTH_PEAK_MAX, "read_jsonl_lines held {held} bytes over a 64 MiB record");
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "audit11-release-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_file_cleans_up_temp_on_rename_failure() {
        let dir = scratch("tmp-leak");
        let target = dir.join("holds.json");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("child"), b"x").unwrap();

        assert!(atomic_write_file(&target, b"payload").is_err());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "holds.json")
            .collect();
        assert!(leftovers.is_empty(), "failed atomic_write_file must not leak temp files: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_jsonl_line_refuses_symlink_target() {
        let dir = scratch("jsonl-symlink");
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"SENTINEL").unwrap();
        let ledger = dir.join("ledger.jsonl");
        symlink(&victim, &ledger).unwrap();

        assert!(append_jsonl_line(&ledger, &serde_json::json!({"k": 1})).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "SENTINEL");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_file_and_piece_backup_restore_respect_umask_and_private_mode() {
        use std::os::unix::fs::PermissionsExt;

        if let Some(child_target) = std::env::var_os("AUDIT11_UMASK_CHILD_PATH") {
            atomic_write_file(Path::new(&child_target), b"umask-checked-bytes").unwrap();
            return;
        }

        let dir = scratch("umask-mode");
        let target = dir.join("umask-target.json");
        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new("sh")
            .args([
                "-c",
                "umask 077 && exec \"$1\" --exact persistence_audit11_teeth::atomic_write_file_and_piece_backup_restore_respect_umask_and_private_mode --nocapture",
            ])
            .arg("--")
            .arg(&exe)
            .env("AUDIT11_UMASK_CHILD_PATH", &target)
            .status()
            .unwrap();
        assert!(status.success(), "umask 077 child test process must succeed");
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode & 0o077,
            0,
            "atomic_write_file widened mode to {mode:04o} past umask 0077"
        );

        let estate = dir.join("estate");
        let piece_rel = "conf/private.conf";
        let piece_path = estate.join(piece_rel);
        fs::create_dir_all(piece_path.parent().unwrap()).unwrap();
        fs::write(&piece_path, b"private-piece-data").unwrap();
        fs::set_permissions(&piece_path, fs::Permissions::from_mode(0o600)).unwrap();

        let settings = export_pieces::ExportPiecesSettings::default();
        let mut reg = export_pieces::PiecesRegistry::default();
        reg.register(export_pieces::PieceSpec {
            id: "priv".to_owned(),
            description: "private piece".to_owned(),
            depends_on: Vec::new(),
            files: vec![piece_rel.to_owned()],
            installed: true,
        });
        let manifest = reg.uninstall("priv", &estate, &settings, 42).unwrap();
        let backup_file = estate
            .join(&settings.pieces_backup_dir)
            .join(&manifest.backup_id)
            .join(piece_rel);
        let backup_mode = fs::metadata(&backup_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            backup_mode & 0o077,
            0,
            "piece backup widened 0600 file to {backup_mode:04o}"
        );

        reg.restore("priv", &manifest.backup_id, &estate, &settings).unwrap();
        let restored_mode = fs::metadata(&piece_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            restored_mode & 0o077,
            0,
            "piece restore widened 0600 file to {restored_mode:04o}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
mod fail_open_wave7_tests {
    use super::*;

    #[test]
    fn fail_open_wave7_release_io_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!("fleetd-release-lib-w7-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("outside.jsonl");
        fs::write(&out, "{\"a\":1}\n").unwrap();
        let link = dir.join("ledger.jsonl");
        std::os::unix::fs::symlink(&out, &link).unwrap();

        let r_read = read_jsonl_lines::<serde_json::Value>(&link);
        let r_append = append_jsonl_line(&link, &serde_json::json!({"b": 2}));

        let _ = fs::remove_dir_all(&dir);
        assert!(r_read.is_err(), "read_jsonl_lines must refuse symlink: {r_read:?}");
        assert!(r_append.is_err(), "append_jsonl_line must refuse symlink: {r_append:?}");
    }
}
