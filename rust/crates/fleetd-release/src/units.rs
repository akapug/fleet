
use crate::{atomic_write_file, ReleaseError};
use fleetd_infra::crypto::{ed25519_public_key, hex_encode, sha256_hex, valid_public_key};
use fleetd_infra::fs::read_regular;
use fleetd_infra::json::{decode_strict, StrictDecodeError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// All configurable limits, defaults, and policies for systemd unit management.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitsSettings {
    pub allowed_slice: String,
    pub forbidden_slices: Vec<String>,
    pub min_cpu_weight: u32,
    pub max_cpu_weight: u32,
    pub default_cpu_weight: u32,
    pub expected_cpu_idle: u32,
    pub system_path_dirs: Vec<String>,
    pub home_bin_rel_dirs: Vec<String>,
    pub socket_backlog: u32,
    pub socket_mode: String,
    pub restart_sec: u32,
    pub unit_drain_timeout_secs: u64,
    pub identity_store_file: String,
    pub retain_public_half_on_revoke: bool,
    pub exec_reload_cmd: String,
    pub resident_restart_batch_limit: usize,
    pub skills_dir_name: String,
    #[serde(default = "UnitsSettings::def_replace_batch")] pub fab_restart_replace_batch_size: usize,
    #[serde(default = "UnitsSettings::def_replace_interval")] pub fab_restart_replace_interval_secs: u64,
    #[serde(default = "UnitsSettings::def_bed_settle")] pub bed_settle_ms: u64,
    #[serde(default = "UnitsSettings::def_resident_stop_timeout", alias = "servicetier.resident_stop_timeout_s")]
    pub resident_stop_timeout_s: u64,
    #[serde(default = "UnitsSettings::def_restart_front_only_on_change")]
    pub(crate) restart_front_only_on_change: bool,
}

impl UnitsSettings {
    pub const DEFAULT_ALLOWED_SLICE: &'static str = "fleet.slice";
    pub const DEFAULT_MIN_CPU_WEIGHT: u32 = 1;
    pub const DEFAULT_MAX_CPU_WEIGHT: u32 = 10_000;
    pub const DEFAULT_CPU_WEIGHT: u32 = 100;
    pub const DEFAULT_EXPECTED_CPU_IDLE: u32 = 0;
    pub const DEFAULT_SOCKET_BACKLOG: u32 = 4096;
    pub const DEFAULT_SOCKET_MODE: &'static str = "0600";
    pub const DEFAULT_RESTART_SEC: u32 = 2;
    pub const DEFAULT_UNIT_DRAIN_TIMEOUT_SECS: u64 = 45;
    pub const DEFAULT_IDENTITY_STORE_FILE: &'static str = "unit-identities.json";
    pub const DEFAULT_EXEC_RELOAD_CMD: &'static str = "/bin/kill -HUP $MAINPID";
    pub const DEFAULT_RESIDENT_RESTART_BATCH_LIMIT: usize = 32;
    pub const DEFAULT_SKILLS_DIR_NAME: &'static str = "skills";
    pub const DEFAULT_FAB_RESTART_REPLACE_BATCH_SIZE: usize = 4;
    pub const DEFAULT_FAB_RESTART_REPLACE_INTERVAL_SECS: u64 = 5;
    pub const DEFAULT_BED_SETTLE_MS: u64 = 150;
    pub const DEFAULT_RESIDENT_STOP_TIMEOUT_S: u64 = 20;
    pub const RESIDENT_STOP_TIMEOUT_KEY: &'static str = "servicetier.resident_stop_timeout_s";
    pub const MIN_RESIDENT_STOP_TIMEOUT_S: u64 = 1;
    pub const MAX_RESIDENT_STOP_TIMEOUT_S: u64 = 3600;
    const RESTART_FRONT_ONLY_ON_CHANGE_KEY: &'static str = "deploy.restart_front_only_on_change";
    fn def_replace_batch() -> usize { Self::DEFAULT_FAB_RESTART_REPLACE_BATCH_SIZE }
    fn def_replace_interval() -> u64 { Self::DEFAULT_FAB_RESTART_REPLACE_INTERVAL_SECS }
    fn def_bed_settle() -> u64 { Self::DEFAULT_BED_SETTLE_MS }
    fn def_resident_stop_timeout() -> u64 { Self::DEFAULT_RESIDENT_STOP_TIMEOUT_S }
    fn def_restart_front_only_on_change() -> bool { true }

    /// Overlay `servicetier.resident_stop_timeout_s` from a fleet `settings.json` object (honouring
    /// `_settings_until` deadlines via `fleetd_infra::settings_until::over`). A missing/unreadable file or an
    /// out-of-range value keeps the existing timeout.
    pub fn with_fleet_settings(&self, settings_path: &Path, at: f64) -> Self {
        let mut out = self.clone();
        let Ok(raw) = read_regular(settings_path) else {
            return out;
        };
        let Ok(doc) = fleetd_infra::json::decode::<serde_json::Map<String, serde_json::Value>>(&raw) else {
            return out;
        };
        if let Some(secs) = fleetd_infra::settings_until::over(&doc, Self::RESIDENT_STOP_TIMEOUT_KEY, at)
            .and_then(serde_json::Value::as_u64)
            .filter(|v| (Self::MIN_RESIDENT_STOP_TIMEOUT_S..=Self::MAX_RESIDENT_STOP_TIMEOUT_S).contains(v))
        {
            out.resident_stop_timeout_s = secs;
        }
        if let Some(only_on_change) = fleetd_infra::settings_until::over(&doc, Self::RESTART_FRONT_ONLY_ON_CHANGE_KEY, at)
            .and_then(serde_json::Value::as_bool)
        {
            out.restart_front_only_on_change = only_on_change;
        }
        out
    }
}

impl Default for UnitsSettings {
    fn default() -> Self {
        Self {
            allowed_slice: Self::DEFAULT_ALLOWED_SLICE.to_owned(),
            forbidden_slices: vec!["app.slice".to_owned(), "background.slice".to_owned()],
            min_cpu_weight: Self::DEFAULT_MIN_CPU_WEIGHT, max_cpu_weight: Self::DEFAULT_MAX_CPU_WEIGHT,
            default_cpu_weight: Self::DEFAULT_CPU_WEIGHT, expected_cpu_idle: Self::DEFAULT_EXPECTED_CPU_IDLE,
            system_path_dirs: vec!["/usr/local/bin".to_owned(), "/usr/bin".to_owned(), "/bin".to_owned()],
            home_bin_rel_dirs: vec![".local/bin".to_owned(), ".cargo/bin".to_owned()],
            socket_backlog: Self::DEFAULT_SOCKET_BACKLOG, socket_mode: Self::DEFAULT_SOCKET_MODE.to_owned(),
            restart_sec: Self::DEFAULT_RESTART_SEC, unit_drain_timeout_secs: Self::DEFAULT_UNIT_DRAIN_TIMEOUT_SECS,
            identity_store_file: Self::DEFAULT_IDENTITY_STORE_FILE.to_owned(), retain_public_half_on_revoke: true,
            exec_reload_cmd: Self::DEFAULT_EXEC_RELOAD_CMD.to_owned(),
            resident_restart_batch_limit: Self::DEFAULT_RESIDENT_RESTART_BATCH_LIMIT,
            skills_dir_name: Self::DEFAULT_SKILLS_DIR_NAME.to_owned(),
            fab_restart_replace_batch_size: Self::DEFAULT_FAB_RESTART_REPLACE_BATCH_SIZE,
            fab_restart_replace_interval_secs: Self::DEFAULT_FAB_RESTART_REPLACE_INTERVAL_SECS,
            bed_settle_ms: Self::DEFAULT_BED_SETTLE_MS,
            resident_stop_timeout_s: Self::DEFAULT_RESIDENT_STOP_TIMEOUT_S,
            restart_front_only_on_change: true,
        }
    }
}

// ---------------------------------------------------------------------------
// servicetier: fleet.slice + CPUWeight + cpu.idle == 0 cgroup readback
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlicePolicy {
    pub slice: String,
    pub cpu_weight: u32,
    pub cpu_weight_idle: bool,
}

impl SlicePolicy {
    pub fn fleet_default(settings: &UnitsSettings) -> Self {
        Self {
            slice: settings.allowed_slice.clone(),
            cpu_weight: settings.default_cpu_weight,
            cpu_weight_idle: false,
        }
    }
}

/// Validate `servicetier` slice placement and CPUWeight policy.
/// Refuses `app.slice` (and any forbidden slice), refuses `idle`, and enforces `1..=10000`.
pub fn validate_slice_policy(policy: &SlicePolicy, settings: &UnitsSettings) -> Result<(), ReleaseError> {
    if settings.forbidden_slices.iter().any(|s| s == &policy.slice) || policy.slice != settings.allowed_slice {
        return Err(ReleaseError::ForbiddenSlice(policy.slice.clone()));
    }
    if policy.cpu_weight_idle {
        return Err(ReleaseError::CpuIdleForbidden("CPUWeight=idle is forbidden for fleet services".to_owned()));
    }
    if policy.cpu_weight < settings.min_cpu_weight || policy.cpu_weight > settings.max_cpu_weight {
        return Err(ReleaseError::InvalidCpuWeight(policy.cpu_weight));
    }
    Ok(())
}

/// Verify cgroup v2 `cpu.idle` readback equals configured `expected_cpu_idle` (0).
pub fn verify_cgroup_readback(cpu_idle_raw: &str, settings: &UnitsSettings) -> Result<u32, ReleaseError> {
    let parsed: u32 = cpu_idle_raw.trim().parse()
        .map_err(|_| ReleaseError::CpuIdleForbidden(format!("unparseable cpu.idle: {cpu_idle_raw}")))?;
    if parsed != settings.expected_cpu_idle {
        return Err(ReleaseError::CpuIdleForbidden(format!("expected cpu.idle={}, got {}", settings.expected_cpu_idle, parsed)));
    }
    Ok(parsed)
}


/// Input for computing deterministic systemd `Environment=PATH=...`.
/// Never reads ambient process `PATH` by default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnitPathInput {
    /// Explicit HOME value (if empty or `"/"`, falls back to `passwd_home`).
    pub home: Option<String>,
    /// Fallback home directory from `getpwuid` (or caller-provided passwd entry).
    pub passwd_home: Option<String>,
    /// Optional opt-in `{install_path}` prepended before host-standard system dirs.
    pub install_path: Option<String>,
    /// Optional additional validated directories to include before system dirs.
    pub extra_dirs: Vec<String>,
}

impl UnitPathInput {
    pub fn installing_user() -> Self {
        let passwd_home = fleetd_infra::account::home(fleetd_infra::account::Account::Uid(
            fleetd_infra::peer::effective_uid(),
        ))
        .ok()
        .flatten()
        .map(|h| h.to_string_lossy().into_owned());
        Self { home: std::env::var("HOME").ok(), passwd_home, ..Self::default() }
    }
}

/// Validate a single `_PATH_DIR` candidate before placing it into `Environment=PATH=`.
pub fn validate_path_dir(dir: &str) -> Result<String, ReleaseError> {
    let bad = |reason: &str| ReleaseError::InvalidPathDir { dir: dir.to_owned(), reason: reason.to_owned() };
    if dir.is_empty() { return Err(bad("directory is empty")); }
    if !dir.starts_with('/') { return Err(bad("directory must be absolute")); }
    if dir.contains([':', '\n', '\r', '\0']) { return Err(bad("directory contains forbidden delimiter or control char")); }
    if dir.contains("//") { return Err(bad("directory contains double slash '//'")); }
    if dir.split('/').any(|s| s == "..") { return Err(bad("directory contains parent traversal '..'")); }
    Ok(if dir.len() > 1 { dir.trim_end_matches('/').to_owned() } else { dir.to_owned() })
}

fn resolve_usable_home(home: Option<&str>, passwd_home: Option<&str>) -> Option<String> {
    let pick = |candidate: Option<&str>| -> Option<String> {
        let cleaned = candidate?.trim().trim_end_matches('/');
        (!cleaned.is_empty() && cleaned != "/").then(|| validate_path_dir(cleaned).ok()).flatten()
    };
    pick(home).or_else(|| pick(passwd_home))
}

pub fn unit_path(input: &UnitPathInput, settings: &UnitsSettings) -> Result<String, ReleaseError> {
    let (mut dirs, mut seen) = (Vec::new(), BTreeSet::new());
    let mut push_unique = |c: String| { if seen.insert(c.clone()) { dirs.push(c); } };
    if let Some(install) = input.install_path.as_deref() { push_unique(validate_path_dir(install)?); }
    for extra in &input.extra_dirs { push_unique(validate_path_dir(extra)?); }
    if let Some(usable_home) = resolve_usable_home(input.home.as_deref(), input.passwd_home.as_deref()) {
        for rel in &settings.home_bin_rel_dirs {
            let trimmed_rel = rel.trim_start_matches('/');
            if !trimmed_rel.is_empty() { push_unique(validate_path_dir(&format!("{usable_home}/{trimmed_rel}"))?); }
        }
    }
    for sys_dir in &settings.system_path_dirs { push_unique(validate_path_dir(sys_dir)?); }
    if dirs.is_empty() { return Err(ReleaseError::Usage("unit_path produced empty PATH".to_owned())); }
    Ok(dirs.join(":"))
}

/// Render the `Environment=PATH=...` directive for a systemd unit.
pub fn unit_path_env_line(input: &UnitPathInput, settings: &UnitsSettings) -> Result<String, ReleaseError> {
    Ok(format!("Environment=PATH={}", unit_path(input, settings)?))
}

// ---------------------------------------------------------------------------
// Front .service / .socket and Timer .service / .timer / .path rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrontServiceSpec {
    pub unit_name: String,
    pub description: String,
    pub working_directory: String,
    pub exec_start: String,
    pub slice_policy: SlicePolicy,
    pub path_input: UnitPathInput,
    pub extra_env: BTreeMap<String, String>,
    pub socket_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrontSocketSpec {
    pub unit_name: String,
    pub description: String,
    pub listen_stream: String,
    pub service_name: String,
    pub backlog: Option<u32>,
    pub socket_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimerUnitSpec {
    pub base_name: String,
    pub description: String,
    pub exec_start: String,
    pub on_calendar: String,
    pub persistent: bool,
    pub slice_policy: SlicePolicy,
    pub path_input: UnitPathInput,
    pub path_exists_trigger: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedTimerBundle {
    pub service_name: String,
    pub service_body: String,
    pub timer_name: String,
    pub timer_body: String,
    pub path_name: Option<String>,
    pub path_body: Option<String>,
}

fn reject_unit_control(label: &str, value: &str) -> Result<(), ReleaseError> {
    if value.contains(['\n', '\r', '\0']) {
        return Err(ReleaseError::Usage(format!(
            "unit field '{label}' contains forbidden control character"
        )));
    }
    Ok(())
}

/// Render a deterministic systemd `.service` unit for the fleet front daemon.
pub fn render_front_service(
    spec: &FrontServiceSpec,
    settings: &UnitsSettings,
) -> Result<String, ReleaseError> {
    reject_retired_legacy_unit(&spec.unit_name)?;
    validate_slice_policy(&spec.slice_policy, settings)?;
    reject_unit_control("description", &spec.description)?;
    reject_unit_control("working_directory", &spec.working_directory)?;
    reject_unit_control("exec_start", &spec.exec_start)?;
    if let Some(sock) = spec.socket_name.as_deref() {
        reject_unit_control("socket_name", sock)?;
    }
    for (k, v) in &spec.extra_env {
        if k.is_empty() || k.contains('=') || k.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(ReleaseError::Usage(format!("invalid unit Environment key {k:?}")));
        }
        reject_unit_control("extra_env", v)?;
    }
    let env_path = unit_path_env_line(&spec.path_input, settings)?;
    let mut lines = Vec::new();
    lines.push("[Unit]".to_owned());
    lines.push(format!("Description={}", spec.description));
    if let Some(sock) = spec.socket_name.as_deref() {
        lines.push(format!("Requires={sock}"));
        lines.push(format!("After={sock}"));
    }
    lines.push(String::new());
    lines.push("[Service]".to_owned());
    lines.push("Type=simple".to_owned());
    lines.push(format!("Slice={}", spec.slice_policy.slice));
    lines.push(format!("CPUWeight={}", spec.slice_policy.cpu_weight));
    lines.push(format!("WorkingDirectory={}", spec.working_directory));
    lines.push(env_path);
    for (k, v) in &spec.extra_env {
        lines.push(format!("Environment={k}={v}"));
    }
    lines.push(format!("ExecStart={}", spec.exec_start));
    lines.push(format!("ExecReload={}", settings.exec_reload_cmd));
    lines.push("Restart=on-failure".to_owned());
    lines.push(format!("RestartSec={}", settings.restart_sec));
    lines.push(format!("TimeoutStopSec={}", settings.resident_stop_timeout_s));
    lines.push(String::new());
    lines.push("[Install]".to_owned());
    lines.push("WantedBy=default.target".to_owned());
    Ok(lines.join("\n") + "\n")
}


pub const LAND_RESIDENT_DEFAULT_NICE: i8 = 19;
pub const LAND_RESIDENT_DEFAULT_IO_CLASS: &str = "idle";
pub const LAND_RESIDENT_DEFAULT_DRAIN_SECS: u64 = 1800;
pub const LAND_RESIDENT_DEFAULT_RESTART_SEC: u32 = 5;
const LAND_RESIDENT_WIDTH_VARS: [&str; 2] = ["LAND_PREGATE_MAX_CONCURRENT", "LAND_PROBE_MAX"];
/// `scripts/land`'s own defaults. The unit names none of them, and an install drops each from an older unit at that
/// value: a copy in the unit only outlives a changed default. LAND_DOOR_ENGINE's default reads
/// land.door.engine_enabled, absent, so on.
pub const LAND_RESIDENT_SCRIPT_DEFAULTS: [(&str, &str); 9] = [
    ("LAND_TRAIN_MAX", "12"),
    ("LAND_TRAIN_GATHER_S", "240"),
    ("LAND_GATE_CORES", "12:12"),
    ("LAND_BATCH", "on"),
    ("LAND_BATCH_P0", "on"),
    ("LAND_DOOR_ENGINE", "on"),
    ("LAND_GATE_PRIORITY", "p0"),
    ("LAND_TIMEOUT_S", "2400"),
    ("LAND_INPUT", ""),
];
const LAND_RESIDENT_RETIRED: [&str; 2] = ["LAND_EARLY_CONFLICT", "LAND_WAITER_REEXEC"];

pub fn land_resident_unit_name(dest_key: &str) -> Result<String, ReleaseError> {
    if dest_key.trim().is_empty() {
        return Err(ReleaseError::Usage("land resident dest_key must not be empty".to_owned()));
    }
    reject_unit_control("dest_key", dest_key)?;
    let digest = sha256_hex(dest_key.as_bytes());
    Ok(format!("current-land-{}.service", &digest[..16]))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandResidentUnitSpec {
    pub dest_key: String,
    pub repo_dir: String,
    pub script_path: Option<String>,
    pub queue_dir: String,
    pub lock_file: Option<String>,
    pub tmpdir: Option<String>,
    pub lang: String,
    pub slice_policy: SlicePolicy,
    pub path_input: UnitPathInput,
    pub nice: i8,
    pub io_scheduling_class: String,
    pub drain_timeout_secs: u64,
    pub restart_sec: u32,
    /// `LAND_*` values an install keeps from the unit on disk; empty in a fresh spec, which names only its queue, its
    /// lock and LAND_DRIVER (`scripts/land` ships every default, and `live_dials` reads the two widths from fab settings).
    pub land_env: BTreeMap<String, String>,
    pub extra_env: BTreeMap<String, String>,
}

impl LandResidentUnitSpec {
    pub fn new(
        dest_key: impl Into<String>,
        repo_dir: impl Into<String>,
        queue_dir: impl Into<String>,
        settings: &UnitsSettings,
    ) -> Self {
        Self {
            dest_key: dest_key.into(),
            repo_dir: repo_dir.into(),
            script_path: None,
            queue_dir: queue_dir.into(),
            lock_file: None,
            tmpdir: None,
            lang: "en_US.UTF-8".to_owned(),
            slice_policy: SlicePolicy::fleet_default(settings),
            path_input: UnitPathInput::default(),
            nice: LAND_RESIDENT_DEFAULT_NICE,
            io_scheduling_class: LAND_RESIDENT_DEFAULT_IO_CLASS.to_owned(),
            drain_timeout_secs: LAND_RESIDENT_DEFAULT_DRAIN_SECS,
            restart_sec: LAND_RESIDENT_DEFAULT_RESTART_SEC,
            land_env: BTreeMap::new(),
            extra_env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedLandResidentUnit {
    pub unit_name: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledLandResidentUnit {
    pub unit_name: String,
    pub unit_path: PathBuf,
    pub wants_link: Option<PathBuf>,
    pub body: String,
    /// One line per `LAND_*` value the unit on disk and this install disagree on: kept, or changed with old and new;
    /// and one per retired switch the caller named, ignored.
    #[serde(default)]
    pub switches: Vec<String>,
}

/// What an install may change in a resident unit already on disk: its identity, and the widths their own setting names.
const LAND_RESIDENT_INSTALL_OWNS: [&str; 6] =
    ["LAND_DRIVER", "LAND_QUEUE_DIR", "LAND_LOCK", "LAND_REPO_ID", LAND_RESIDENT_WIDTH_VARS[0], LAND_RESIDENT_WIDTH_VARS[1]];

/// Keep every `LAND_*` value the unit on disk holds unless the caller names that key (`extra_env`), it is owned by
/// the installer (identity and the two widths), it is retired, or it equals one of `scripts/land`'s own defaults;
/// say each disagreement, gone or kept, in one line.
fn keep_land_switches(spec: &mut LandResidentUnitSpec, on_disk: &str, fresh: &str) -> Vec<String> {
    let values = |body: &str| -> BTreeMap<String, String> {
        body.lines()
            .filter_map(|line| line.strip_prefix("Environment=")?.split_once('='))
            .filter(|(key, _)| key.starts_with("LAND_"))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    };
    let fresh = values(fresh);
    let mut lines = Vec::new();
    for (key, old) in values(on_disk) {
        let new = fresh.get(&key);
        if new == Some(&old) {
            continue;
        }
        if LAND_RESIDENT_INSTALL_OWNS.contains(&key.as_str())
            || LAND_RESIDENT_RETIRED.contains(&key.as_str())
            || spec.extra_env.contains_key(&key)
            || (new.is_none() && LAND_RESIDENT_SCRIPT_DEFAULTS.contains(&(key.as_str(), old.as_str())))
        {
            lines.push(format!("{key}: {old} -> {}", new.map_or("unset", String::as_str)));
        } else {
            lines.push(format!("{key}: keeps {old} (this install's own value is {})", new.map_or("unset", String::as_str)));
            spec.land_env.insert(key, old);
        }
    }
    lines
}

fn validate_env_pair(k: &str, v: &str) -> Result<(), ReleaseError> {
    if k.is_empty() || k.contains('=') || k.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(ReleaseError::Usage(format!("invalid unit Environment key {k:?}")));
    }
    reject_unit_control("environment", v)
}

fn validate_land_resident_widths(env: &BTreeMap<String, String>) -> Result<(), ReleaseError> {
    for key in LAND_RESIDENT_WIDTH_VARS {
        if env.get(key).is_some_and(|value| {
            value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) || value.parse::<i32>().is_err()
        }) {
            return Err(ReleaseError::Usage(format!("{key} must be a whole number in 1..2147483647")));
        }
    }
    if let Some(reserve) = env.get("LAND_PREGATE_NORMAL_RESERVE").filter(|v| !v.is_empty()) {
        let width = env.get(LAND_RESIDENT_WIDTH_VARS[0]).and_then(|v| v.parse::<i32>().ok()).unwrap_or(4);
        if !reserve.bytes().all(|b| b.is_ascii_digit()) || !reserve.parse::<i32>().is_ok_and(|n| n < width) {
            return Err(ReleaseError::Usage("LAND_PREGATE_NORMAL_RESERVE must be a whole number below LAND_PREGATE_MAX_CONCURRENT".to_owned()));
        }
    }
    Ok(())
}

pub fn render_land_resident_service(
    spec: &LandResidentUnitSpec,
    settings: &UnitsSettings,
) -> Result<RenderedLandResidentUnit, ReleaseError> {
    validate_slice_policy(&spec.slice_policy, settings)?;
    if !(-20..=19).contains(&spec.nice) {
        return Err(ReleaseError::Usage(format!("invalid Nice value {}", spec.nice)));
    }
    if !matches!(spec.io_scheduling_class.as_str(), "none" | "realtime" | "best-effort" | "idle") {
        return Err(ReleaseError::Usage(format!("invalid IOSchedulingClass {:?}", spec.io_scheduling_class)));
    }
    let unit_name = land_resident_unit_name(&spec.dest_key)?;
    let repo_dir = validate_path_dir(&spec.repo_dir)?;
    let queue_dir = validate_path_dir(&spec.queue_dir)?;
    let script_path = match spec.script_path.as_deref() {
        Some(p) => validate_path_dir(p)?,
        None => validate_path_dir(&format!("{repo_dir}/scripts/land"))?,
    };
    let lock_file = match spec.lock_file.as_deref() {
        Some(p) => validate_path_dir(p)?,
        None => validate_path_dir(&format!("{queue_dir}/lock"))?,
    };
    let tmpdir = spec.tmpdir.as_deref().map(validate_path_dir).transpose()?;
    reject_unit_control("lang", &spec.lang)?;
    let env_path = unit_path_env_line(&spec.path_input, settings)?;

    let mut env = spec.land_env.clone();
    env.insert("LANG".to_owned(), spec.lang.clone());
    env.insert("LAND_QUEUE_DIR".to_owned(), queue_dir);
    env.insert("LAND_LOCK".to_owned(), lock_file);
    env.insert("LAND_DRIVER".to_owned(), "1".to_owned());
    if let Some(home) = resolve_usable_home(spec.path_input.home.as_deref(), spec.path_input.passwd_home.as_deref()) {
        env.insert("HOME".to_owned(), home);
    }
    if let Some(tmp) = tmpdir {
        env.insert("TMPDIR".to_owned(), tmp);
    }
    for (k, v) in &spec.extra_env {
        env.insert(k.clone(), v.clone());
    }
    env.remove("PATH");
    for key in LAND_RESIDENT_RETIRED {
        env.remove(key);
    }
    validate_land_resident_widths(&env)?;
    for (k, v) in &env {
        validate_env_pair(k, v)?;
    }

    let timeout_stop = spec.drain_timeout_secs.saturating_add(60);
    let mut lines = vec![
        "[Unit]".to_owned(),
        format!("Description=Fleet Land Resident ({})", spec.dest_key),
        "After=default.target network-online.target".to_owned(),
        String::new(),
        "[Service]".to_owned(),
        "Type=simple".to_owned(),
        format!("Slice={}", spec.slice_policy.slice),
        format!("CPUWeight={}", spec.slice_policy.cpu_weight),
        format!("Nice={}", spec.nice),
        format!("IOSchedulingClass={}", spec.io_scheduling_class),
        format!("WorkingDirectory={repo_dir}"),
        env_path,
    ];
    for (k, v) in &env {
        lines.push(format!("Environment={k}={v}"));
    }
    lines.extend([
        format!("ExecStart=/usr/bin/bash {script_path} --resident"),
        "KillMode=mixed".to_owned(),
        format!("TimeoutStopSec={timeout_stop}"),
        "Restart=on-failure".to_owned(),
        format!("RestartSec={}", spec.restart_sec),
        "RestartPreventExitStatus=1 2".to_owned(),
        String::new(),
        "[Install]".to_owned(),
        "WantedBy=default.target".to_owned(),
    ]);
    Ok(RenderedLandResidentUnit { unit_name, body: lines.join("\n") + "\n" })
}

/// Atomically write the boot-started land resident unit into `unit_dir` and optionally create the
/// idempotent `default.target.wants/<unit>` enablement symlink.
pub fn install_land_resident_unit(
    spec: &LandResidentUnitSpec,
    unit_dir: &Path,
    enable_boot: bool,
    settings: &UnitsSettings,
) -> Result<InstalledLandResidentUnit, ReleaseError> {
    let mut rendered = render_land_resident_service(spec, settings)?;
    fs::create_dir_all(unit_dir)?;
    let unit_path = unit_dir.join(&rendered.unit_name);
    let mut switches: Vec<String> = LAND_RESIDENT_RETIRED
        .iter()
        .filter(|key| spec.extra_env.contains_key(**key))
        .map(|key| format!("{key} is retired and ignored: not written into the unit"))
        .collect();
    match read_regular(&unit_path) {
        Ok(bytes) => {
            let on_disk = String::from_utf8(bytes).map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
            let mut kept = spec.clone();
            switches.extend(keep_land_switches(&mut kept, &on_disk, &rendered.body));
            rendered = render_land_resident_service(&kept, settings)?;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    atomic_write_file(&unit_path, rendered.body.as_bytes())?;
    let wants_link = if enable_boot {
        let wants_dir = unit_dir.join("default.target.wants");
        fs::create_dir_all(&wants_dir)?;
        let link_path = wants_dir.join(&rendered.unit_name);
        if link_path.symlink_metadata().is_ok() {
            fs::remove_file(&link_path)?;
        }
        std::os::unix::fs::symlink(format!("../{}", rendered.unit_name), &link_path)?;
        Some(link_path)
    } else {
        None
    };
    Ok(InstalledLandResidentUnit {
        unit_name: rendered.unit_name,
        unit_path,
        wants_link,
        body: rendered.body,
        switches,
    })
}

const RETIRED_LEGACY_UNITS: [&str; 4] = [
    "fab-ci-trunk",
    "fab-ci-trunk-attribution",
    "fab-ci-trunk-incremental",
    "fab-release-nightly",
];

fn is_retired_legacy_unit(unit: &str) -> bool {
    let (base, _) = split_unit_suffix(unit.trim());
    RETIRED_LEGACY_UNITS.iter().any(|&retired| {
        if base == retired {
            return true;
        }
        let Some(tail) = retired.strip_prefix("fab-") else {
            return false;
        };
        let Some(rest) = base.strip_prefix("fab-scope-") else {
            return false;
        };
        let Some(slug) = rest.strip_suffix(tail).and_then(|s| s.strip_suffix('-')) else {
            return false;
        };
        validate_estate_scope(slug).is_ok()
    })
}

fn reject_retired_legacy_unit(unit: &str) -> Result<(), ReleaseError> {
    if is_retired_legacy_unit(unit) {
        return Err(ReleaseError::Blocked(format!(
            "unit '{unit}' is a retired legacy unit and cannot be rendered or installed"
        )));
    }
    Ok(())
}

/// Render a deterministic systemd `.socket` unit (`Backlog=4096`, `SocketMode=0600`).
pub fn render_front_socket(spec: &FrontSocketSpec, settings: &UnitsSettings) -> Result<String, ReleaseError> {
    reject_retired_legacy_unit(&spec.unit_name)?;
    reject_retired_legacy_unit(&spec.service_name)?;
    let backlog = spec.backlog.unwrap_or(settings.socket_backlog);
    let mode = spec.socket_mode.as_deref().unwrap_or(&settings.socket_mode);
    Ok(format!(
        "[Unit]\nDescription={}\n\n[Socket]\nListenStream={}\nBacklog={backlog}\nSocketMode={mode}\nService={}\n\n[Install]\nWantedBy=sockets.target\n",
        spec.description, spec.listen_stream, spec.service_name
    ))
}

/// Render door-managed timer `.service`, `.timer`, and optional `.path` units.
pub fn render_timer_units(spec: &TimerUnitSpec, settings: &UnitsSettings) -> Result<RenderedTimerBundle, ReleaseError> {
    reject_retired_legacy_unit(&spec.base_name)?;
    validate_slice_policy(&spec.slice_policy, settings)?;
    let env_path = unit_path_env_line(&spec.path_input, settings)?;
    let (service_name, timer_name) = (format!("{}.service", spec.base_name), format!("{}.timer", spec.base_name));
    let service_body = format!(
        "[Unit]\nDescription={}\n\n[Service]\nType=oneshot\nSlice={}\nCPUWeight={}\n{env_path}\nExecStart={}\n",
        spec.description, spec.slice_policy.slice, spec.slice_policy.cpu_weight, spec.exec_start
    );
    let timer_body = format!(
        "[Unit]\nDescription={} timer\n\n[Timer]\nOnCalendar={}\nPersistent={}\nUnit={service_name}\n\n[Install]\nWantedBy=timers.target\n",
        spec.description, spec.on_calendar, if spec.persistent { "true" } else { "false" }
    );
    let (path_name, path_body) = match spec.path_exists_trigger.as_deref() {
        Some(trigger) => (
            Some(format!("{}.path", spec.base_name)),
            Some(format!(
                "[Unit]\nDescription={} path watcher\n\n[Path]\nPathExists={trigger}\nUnit={service_name}\n\n[Install]\nWantedBy=paths.target\n",
                spec.description
            )),
        ),
        None => (None, None),
    };
    Ok(RenderedTimerBundle { service_name, service_body, timer_name, timer_body, path_name, path_body })
}

// ---------------------------------------------------------------------------
// old_timers_off & sd-bus unit_drain
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnitActiveState { Active, Reloading, Deactivating, Inactive, Failed }

impl UnitActiveState {
    pub fn is_terminal_inactive(&self) -> bool { matches!(self, Self::Inactive | Self::Failed) }
}

/// Records prior `is-enabled` state and drain completion for one predecessor timer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredecessorTimerRecord { pub unit: String, pub prior_enabled: bool, pub state: UnitActiveState }

/// Manages `old_timers_off`: records prior enabled state, drains predecessors,
/// and withholds `new_owner` until every predecessor is inactive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OldTimersOffPlan { pub new_owner: String, pub predecessors: Vec<PredecessorTimerRecord> }

impl OldTimersOffPlan {
    pub fn new(new_owner: impl Into<String>, predecessors: Vec<PredecessorTimerRecord>) -> Self {
        Self { new_owner: new_owner.into(), predecessors }
    }
    pub fn update_state(&mut self, unit: &str, state: UnitActiveState) {
        if let Some(rec) = self.predecessors.iter_mut().find(|r| r.unit == unit) { rec.state = state; }
    }
    /// Returns true ONLY when every predecessor timer has reached an inactive/failed state.
    pub fn may_activate_new_owner(&self) -> bool { self.predecessors.iter().all(|r| r.state.is_terminal_inactive()) }
    /// Units still blocking activation of `new_owner`.
    pub fn blocking_predecessors(&self) -> Vec<String> {
        self.predecessors.iter().filter(|r| !r.state.is_terminal_inactive()).map(|r| r.unit.clone()).collect()
    }
}

/// Single sd-bus subscription drain tracker across a batch of units.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitDrainTracker { pub units: BTreeMap<String, UnitActiveState>, pub started_at: u64, pub timeout_secs: u64 }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnitDrainOutcome { Drained, Pending { remaining: Vec<String> }, TimedOut { remaining: Vec<String> } }

impl UnitDrainTracker {
    pub fn new(initial_states: BTreeMap<String, UnitActiveState>, started_at: u64, settings: &UnitsSettings) -> Self {
        Self { units: initial_states, started_at, timeout_secs: settings.unit_drain_timeout_secs }
    }
    pub fn apply_signal(&mut self, unit: &str, new_state: UnitActiveState) {
        if let Some(slot) = self.units.get_mut(unit) { *slot = new_state; }
    }
    pub fn evaluate(&self, now_secs: u64) -> UnitDrainOutcome {
        let remaining: Vec<String> = self.units.iter().filter(|(_, st)| !st.is_terminal_inactive()).map(|(u, _)| u.clone()).collect();
        if remaining.is_empty() { return UnitDrainOutcome::Drained; }
        if now_secs.saturating_sub(self.started_at) >= self.timeout_secs { return UnitDrainOutcome::TimedOut { remaining }; }
        UnitDrainOutcome::Pending { remaining }
    }
}

// ---------------------------------------------------------------------------
// unit_identity: census / enrol / revoke (keeps public half on revoke)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnitIdentityRecord {
    pub unit: String, pub public_key_hex: String, pub enrolled_at: u64,
    pub revoked_at: Option<u64>, pub revoke_reason: Option<String>, pub active: bool,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnitIdentityStore {
    pub records: BTreeMap<String, UnitIdentityRecord>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

impl UnitIdentityStore {
    pub fn load(estate_root: &Path, settings: &UnitsSettings) -> Result<Self, ReleaseError> {
        let path = estate_root.join(&settings.identity_store_file);
        let raw = match read_regular(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err.into()),
        };
        let doc: serde_json::Value = match decode_strict(&raw) {
            Ok(doc) => doc,
            Err(StrictDecodeError::Json(err)) => return Err(ReleaseError::Json(err)),
            Err(StrictDecodeError::DuplicateMember) => {
                return Err(ReleaseError::Tampered {
                    path: path.display().to_string(),
                    detail: "duplicate JSON member in unit identity store".to_owned(),
                })
            }
        };
        Ok(serde_json::from_value(doc)?)
    }
    pub fn save(&self, estate_root: &Path, settings: &UnitsSettings) -> Result<(), ReleaseError> {
        atomic_write_file(&estate_root.join(&settings.identity_store_file), &serde_json::to_vec_pretty(self)?)
    }
    /// Enrol a unit identity from a 32-byte Ed25519 seed, storing only the validated public half.
    pub fn enrol(&mut self, unit: &str, seed: &[u8; 32], now_secs: u64) -> Result<UnitIdentityRecord, ReleaseError> {
        if unit.trim().is_empty() { return Err(ReleaseError::Usage("unit name must not be empty".to_owned())); }
        let pk = ed25519_public_key(seed);
        if !valid_public_key(&pk) { return Err(ReleaseError::Blocked("derived public key is weak".to_owned())); }
        let rec = UnitIdentityRecord {
            unit: unit.to_owned(), public_key_hex: hex_encode(&pk), enrolled_at: now_secs,
            revoked_at: None, revoke_reason: None, active: true, extra: BTreeMap::new(),
        };
        self.records.insert(unit.to_owned(), rec.clone());
        Ok(rec)
    }
    /// Revoke a unit identity while retaining its public key half for audit/verification.
    pub fn revoke(&mut self, unit: &str, reason: &str, now_secs: u64, settings: &UnitsSettings) -> Result<UnitIdentityRecord, ReleaseError> {
        let rec = self.records.get_mut(unit).ok_or_else(|| ReleaseError::NotFound(format!("unit identity '{unit}'")))?;
        rec.active = false; rec.revoked_at = Some(now_secs); rec.revoke_reason = Some(reason.to_owned());
        if !settings.retain_public_half_on_revoke { rec.public_key_hex.clear(); }
        Ok(rec.clone())
    }
    /// Return census of all enrolled and revoked unit identities.
    pub fn census(&self) -> Vec<UnitIdentityRecord> { self.records.values().cloned().collect() }
}

// ---------------------------------------------------------------------------
// restart-residents & install_skills helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResidentRestartPlan {
    pub units: Vec<String>,
    pub skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasons: BTreeMap<String, String>,
}

/// Join continued systemd unit lines (`systemd.syntax(7)`): comment lines inside a continuation
/// are skipped, and a standalone comment never opens a continuation.
fn logical_unit_lines(text: &str) -> Vec<String> {
    let (mut lines, mut held): (Vec<String>, Option<String>) = (Vec::new(), None);
    for line in text.lines() {
        let lead = line.trim_start();
        if lead.starts_with('#') || lead.starts_with(';') {
            if held.is_none() { lines.push(line.to_owned()); }
            continue;
        }
        let cur = match held.take() {
            None => line.to_owned(),
            Some(mut prev) => { prev.push(' '); prev.push_str(line); prev }
        };
        if let Some(stripped) = cur.trim_end().strip_suffix('\\') {
            held = Some(stripped.to_owned());
        } else {
            lines.push(cur);
        }
    }
    if let Some(last) = held { lines.push(last); }
    lines
}

/// A unit line's `Name=` directive, `[Section]` header, or `None`.
fn unit_directive(line: &str) -> Option<&str> {
    if let Some((name, _)) = line.split_once('=') {
        let b = name.as_bytes();
        if !b.is_empty() && b[0].is_ascii_alphabetic() && b.iter().all(u8::is_ascii_alphanumeric) {
            return Some(name);
        }
    }
    let t = line.trim_end();
    if t.starts_with('[') && t.ends_with(']') && t.len() >= 3
        && t[1..t.len() - 1].bytes().all(|b| b.is_ascii_alphabetic())
    {
        return Some(t);
    }
    None
}

/// Digest of the Rust executable an `ExecStart=` line runs (first word past `-@:+!`),
/// matching `/\S*/rust/<64-hex>/<name>`, or `None`.
fn exec_rust_binary_digest(line: &str) -> Option<&str> {
    if unit_directive(line) != Some("ExecStart") { return None; }
    let first = line.split_once('=')?.1.split_whitespace().next()?;
    let path = first.trim_start_matches(['-', '@', ':', '+', '!']);
    let mut parts = path.rsplitn(4, '/');
    let (bin, digest, rust_dir, prefix) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let ok = rust_dir == "rust" && prefix.starts_with('/')
        && digest.len() == 64 && digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && !bin.is_empty() && bin.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    ok.then_some(digest)
}

pub fn describe_unit_text_diff(was: &str, now: &str) -> String {
    let (old, new) = (logical_unit_lines(was), logical_unit_lines(now));
    let (mut names, mut binary): (Vec<String>, Option<String>) = (Vec::new(), None);
    for i in 0..old.len().max(new.len()) {
        let a = old.get(i).map(String::as_str).unwrap_or("");
        let b = new.get(i).map(String::as_str).unwrap_or("");
        if a == b { continue; }
        for line in [a, b].into_iter().filter(|l| !l.is_empty()) {
            let name = unit_directive(line).unwrap_or("a line with no directive");
            if !names.iter().any(|n| n == name) { names.push(name.to_owned()); }
        }
        if binary.is_none() {
            if let (Some(x), Some(y)) = (exec_rust_binary_digest(a), exec_rust_binary_digest(b)) {
                if x != y { binary = Some(format!("rust/{} -> rust/{}", &x[..12], &y[..12])); }
            }
        }
    }
    let left = if names.is_empty() { "no line".to_owned() } else { names.join(", ") };
    match binary { Some(bin) => format!("{left}; its binary {bin}"), None => left }
}

/// Format the door's restart-leg line when `unit`'s rendered text changed beyond the release path.
pub fn restart_leg_text_line(unit: &str, was: &str, now: &str) -> Option<String> {
    (was != now).then(|| format!(
        "{unit}: its unit text changed beyond the release it names: {}",
        describe_unit_text_diff(was, now)
    ))
}

/// Plan resident unit restarts within the configured batch limit.
pub fn plan_restart_residents(units: &[String], settings: &UnitsSettings) -> ResidentRestartPlan {
    plan_restart_residents_with_texts(units, &BTreeMap::new(), settings)
}

/// Plan resident unit restarts and attach sanitized directive-level restart-leg reasons for any
/// unit whose rendered text changed (`was`, `now`).
pub fn plan_restart_residents_with_texts(
    units: &[String],
    text_diffs: &BTreeMap<String, (String, String)>,
    settings: &UnitsSettings,
) -> ResidentRestartPlan {
    let (mut selected, mut skipped, mut reasons, mut seen) = (Vec::new(), Vec::new(), BTreeMap::new(), BTreeSet::new());
    for unit in units {
        if unit.trim().is_empty() || !seen.insert(unit.clone()) { continue; }
        if settings.restart_front_only_on_change {
            if let Some((was, now)) = text_diffs.get(unit) {
                if was == now {
                    skipped.push(unit.clone());
                    reasons.insert(unit.clone(), "front unchanged, not restarted".to_owned());
                    continue;
                }
            }
        }
        if selected.len() < settings.resident_restart_batch_limit {
            if let Some((was, now)) = text_diffs.get(unit) {
                if let Some(line) = restart_leg_text_line(unit, was, now) { reasons.insert(unit.clone(), line); }
            }
            selected.push(unit.clone());
        } else {
            skipped.push(unit.clone());
        }
    }
    ResidentRestartPlan { units: selected, skipped, reasons }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceWave { pub wave: usize, pub delay_secs: u64, pub job_count: usize }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartReplacePlan { pub total_jobs: usize, pub batch_size: usize, pub interval_secs: u64, pub waves: Vec<ReplaceWave> }

pub fn plan_restart_replace(live_jobs: usize, batch_size: usize, interval_secs: u64) -> Result<RestartReplacePlan, ReleaseError> {
    if live_jobs == 0 {
        return Ok(RestartReplacePlan { total_jobs: 0, batch_size, interval_secs, waves: Vec::new() });
    }
    if batch_size == 0 || interval_secs == 0 {
        return Err(ReleaseError::Blocked(format!("fabd restart refused: unpaced re-place for {live_jobs} live job(s); set positive pacing or drain first")));
    }
    if live_jobs > 1 && batch_size >= live_jobs {
        return Err(ReleaseError::Blocked(format!("fabd restart refused: batch_size={batch_size} would re-place all {live_jobs} live jobs at once; pace below {live_jobs} or drain first")));
    }
    let (mut waves, mut rem, mut wave) = (Vec::new(), live_jobs, 0usize);
    while rem > 0 {
        let job_count = rem.min(batch_size);
        waves.push(ReplaceWave { wave, delay_secs: (wave as u64).saturating_mul(interval_secs), job_count });
        rem -= job_count;
        wave += 1;
    }
    Ok(RestartReplacePlan { total_jobs: live_jobs, batch_size, interval_secs, waves })
}

/// Install skill files from a release's skills directory into a destination directory.
pub fn install_skills(
    release_dir: &Path,
    dest_dir: &Path,
    settings: &UnitsSettings,
) -> Result<Vec<PathBuf>, ReleaseError> {
    let src_skills = release_dir.join(&settings.skills_dir_name);
    match fs::symlink_metadata(&src_skills) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("skills path is not a directory: {}", src_skills.display()),
            )
            .into());
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    }
    fs::create_dir_all(dest_dir)?;
    let mut installed = Vec::new();
    let mut entries = Vec::new();
    for entry in fs::read_dir(src_skills)? {
        entries.push(entry?.path());
    }
    entries.sort();
    for src in entries {
        if fs::symlink_metadata(&src)?.file_type().is_dir() {
            continue;
        }
        if let Some(name) = src.file_name() {
            let target = dest_dir.join(name);
            let bytes = read_regular(&src)?;
            atomic_write_file(&target, &bytes)?;
            installed.push(target);
        }
    }
    Ok(installed)
}

// ---------------------------------------------------------------------------
// Estate-scoped release unit naming, install & release-gate restart bed
// ---------------------------------------------------------------------------

pub const FRONT_UNIT_BASE: &str = "fleet-fleetd-front";
pub const PUBLISHER_UNIT_BASE: &str = "fleet-front-publisher";
pub const FRONT_BIN_REL: &str = "bin/fleetd";
pub const PUBLISHER_BIN_REL: &str = "bin/fleetd-publisher";
pub const UNIT_DUTIES_REL: &str = "scripts/unit_duties.json";
pub const RELEASE_UNITS_REL: &str = "release-units.json";
pub const BED_LIFE_DROPIN: &str = "50-fleet-bed-life.conf";
const UNIT_SUFFIXES: [&str; 7] = [".service", ".socket", ".timer", ".path", ".scope", ".target", ".slice"];

fn split_unit_suffix(name: &str) -> (&str, &str) {
    UNIT_SUFFIXES.iter().find_map(|s| name.strip_suffix(s).map(|b| (b, *s))).unwrap_or((name, ""))
}

/// Validate an estate scope slug (`[a-z0-9]`, internal single `-`, max 48 chars, not reserved).
pub fn validate_estate_scope(raw: &str) -> Result<String, ReleaseError> {
    let s = raw.trim();
    let alnum = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let ok = !s.is_empty() && s.len() <= 48 && !s.contains("--") && !matches!(s, "production" | "prod" | "scope")
        && s.bytes().all(|b| alnum(&b) || b == b'-')
        && s.as_bytes().first().is_some_and(alnum) && s.as_bytes().last().is_some_and(alnum);
    if !ok { return Err(ReleaseError::Usage(format!("invalid estate scope {raw:?}"))); }
    Ok(s.to_owned())
}

fn validate_scope_opt(scope: Option<&str>) -> Result<Option<String>, ReleaseError> {
    scope.map(str::trim).filter(|s| !s.is_empty()).map(validate_estate_scope).transpose()
}

/// Resolve active estate scope: explicit setting, else `$FLEET_ESTATE_SCOPE`, else `"staging"` for `Staging`, else `None`.
pub fn effective_estate_scope(channel: crate::door::Channel, configured: Option<&str>) -> Result<Option<String>, ReleaseError> {
    if let Some(slug) = validate_scope_opt(configured)? { return Ok(Some(slug)); }
    if let Ok(env_raw) = std::env::var("FLEET_ESTATE_SCOPE") {
        if let Some(slug) = validate_scope_opt(Some(&env_raw))? { return Ok(Some(slug)); }
    }
    Ok((channel == crate::door::Channel::Staging).then(|| "staging".to_owned()))
}

/// Derive a release unit's systemd name from `scope` (`None` keeps canonical prod names).
pub fn scoped_unit_name(scope: Option<&str>, canonical: &str) -> Result<String, ReleaseError> {
    let (base, suffix) = split_unit_suffix(canonical.trim());
    let ok = !base.is_empty() && !base.contains('/') && !base.contains("..")
        && base.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'));
    if !ok { return Err(ReleaseError::Usage(format!("invalid unit name {canonical:?}"))); }
    let Some(slug) = validate_scope_opt(scope)? else { return Ok(format!("{base}{suffix}")); };
    if base.starts_with("fleet-scope-") || base.starts_with("fab-scope-") { return Err(ReleaseError::Usage(format!("unit name {canonical:?} is already scoped"))); }
    if let Some(rest) = base.strip_prefix("fleet-") { return Ok(format!("fleet-scope-{slug}-{rest}{suffix}")); }
    if let Some(rest) = base.strip_prefix("fab-") { return Ok(format!("fab-scope-{slug}-{rest}{suffix}")); }
    Ok(format!("fleet-scope-{slug}-{base}{suffix}"))
}

/// Whether `unit` belongs to the given estate `scope` (never true for unscoped live units).
pub fn unit_belongs_to_scope(unit: &str, scope: &str) -> bool {
    !scope.is_empty() && (unit.starts_with(&format!("fleet-scope-{scope}-")) || unit.starts_with(&format!("fab-scope-{scope}-")))
}

/// Recover the canonical unit base name (without suffix) for `unit` under `scope`.
pub fn canonical_unit_base(unit: &str, scope: Option<&str>) -> String {
    let (base, _) = split_unit_suffix(unit);
    if let Some(slug) = scope.filter(|s| !s.is_empty()) {
        if let Some(rest) = base.strip_prefix(&format!("fleet-scope-{slug}-")) { return format!("fleet-{rest}"); }
        if let Some(rest) = base.strip_prefix(&format!("fab-scope-{slug}-")) { return format!("fab-{rest}"); }
    }
    base.to_owned()
}

fn enforce_scope_guard(scope: Option<&str>, unit: &str) -> Result<(), ReleaseError> {
    if let Some(slug) = scope.filter(|s| !unit_belongs_to_scope(unit, s)) { return Err(ReleaseError::Blocked(format!("scope guard refused unit '{unit}' outside estate scope '{slug}'"))); }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedReleaseUnit { pub canonical_base: String, pub unit_name: String, pub body: String, pub restartable: bool }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseUnitPlan { pub scope: Option<String>, pub units: Vec<RenderedReleaseUnit> }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitRestartResult { pub unit: String, pub canonical_base: String, pub ok: bool, pub pid: Option<u32>, pub detail: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseUnitGateReport {
    pub scope: Option<String>, pub unit_dir: String, pub installed_units: Vec<String>,
    pub restarted_units: Vec<UnitRestartResult>, pub passed: bool, pub failure_detail: Option<String>,
}

type DiscoveredUnits = (Vec<(String, String, String)>, Option<String>);

fn discover_release_units(release_dir: &Path) -> Result<DiscoveredUnits, ReleaseError> {
    let mut specs = vec![(FRONT_UNIT_BASE.to_owned(), FRONT_BIN_REL.to_owned(), "Fleet Front".to_owned())];
    let mut seen = BTreeSet::from([FRONT_UNIT_BASE.to_owned()]);
    let pub_path = release_dir.join(PUBLISHER_BIN_REL);
    match fs::symlink_metadata(&pub_path) {
        Ok(meta) if meta.file_type().is_file() => {
            seen.insert(PUBLISHER_UNIT_BASE.to_owned());
            specs.push((PUBLISHER_UNIT_BASE.to_owned(), PUBLISHER_BIN_REL.to_owned(), "Fleet Front Publisher".to_owned()));
        }
        Ok(_) => {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("{PUBLISHER_BIN_REL} is not a regular file: {}", pub_path.display()),
            )
            .into());
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let mut front_socket = None;
    let manifest_path = release_dir.join(RELEASE_UNITS_REL);
    let manifest_raw = match read_regular(&manifest_path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if let Some(raw) = manifest_raw {
        // Audit 14: strict decode so a duplicate `front_socket` cannot override the chosen socket.
        let doc: serde_json::Value = match decode_strict(&raw) {
            Ok(doc) => doc,
            Err(StrictDecodeError::Json(err)) => return Err(ReleaseError::Json(err)),
            Err(StrictDecodeError::DuplicateMember) => {
                return Err(ReleaseError::ManifestInvalid(format!(
                    "{RELEASE_UNITS_REL} has a duplicate JSON member"
                )))
            }
        };
        if let Some(sock) = doc.get("front_socket").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            check_shell_safe_str(sock)?;
            if !sock.starts_with('/') { return Err(ReleaseError::ManifestInvalid(format!("front_socket must be absolute: {sock:?}"))); }
            front_socket = Some(sock.to_owned());
        }
        let arr = doc.get("units").and_then(serde_json::Value::as_array)
            .ok_or_else(|| ReleaseError::ManifestInvalid(format!("{RELEASE_UNITS_REL} missing 'units' array")))?;
        for row in arr {
            let base = row.get("base").and_then(serde_json::Value::as_str).unwrap_or("").trim();
            let exec = row.get("exec").and_then(serde_json::Value::as_str).unwrap_or("").trim();
            let desc = row.get("description").and_then(serde_json::Value::as_str).unwrap_or(base);
            if base.is_empty()
                || exec.is_empty()
                || exec.starts_with('/')
                || exec.starts_with('-')
                || exec.contains("..")
                || exec.contains(['\n', '\r', '\0', '\\'])
                || desc.contains(['\n', '\r', '\0'])
            {
                return Err(ReleaseError::ManifestInvalid(format!("{RELEASE_UNITS_REL} has invalid unit entry {row}")));
            }
            if seen.insert(base.to_owned()) {
                specs.push((base.to_owned(), exec.to_owned(), desc.to_owned()));
            }
        }
    }
    Ok((specs, front_socket))
}

fn validate_release_unit_duties(release_dir: &Path, bases: &[String]) -> Result<(), ReleaseError> {
    let duties_path = release_dir.join(UNIT_DUTIES_REL);
    let raw = match read_regular(&duties_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    // Audit 14: strict decode so a duplicate `owner` cannot bypass the DROPPED duty gate.
    let doc: serde_json::Value = match decode_strict(&raw) {
        Ok(doc) => doc,
        Err(StrictDecodeError::Json(err)) => return Err(ReleaseError::Json(err)),
        Err(StrictDecodeError::DuplicateMember) => {
            return Err(ReleaseError::GateFailed {
                gate: "unit-duties".to_owned(),
                detail: format!("{UNIT_DUTIES_REL} has a duplicate JSON member"),
            })
        }
    };
    let rows = doc.get("units").and_then(serde_json::Value::as_object)
        .ok_or_else(|| ReleaseError::GateFailed { gate: "unit-duties".to_owned(), detail: format!("{UNIT_DUTIES_REL} missing 'units' map") })?;
    let missing: Vec<&str> = bases.iter().map(String::as_str)
        .filter(|b| rows.get(*b).is_none_or(|r| r.get("owner").and_then(serde_json::Value::as_str) == Some("DROPPED"))).collect();
    if !missing.is_empty() {
        return Err(ReleaseError::GateFailed { gate: "unit-duties".to_owned(), detail: format!("installed release unit(s) missing live duty row in {UNIT_DUTIES_REL}: {}", missing.join(", ")) });
    }
    Ok(())
}

/// Discover, duty-check, render under `scope`, and atomically install every unit a release ships.
pub fn install_release_units(release_dir: &Path, unit_dir: &Path, scope: Option<&str>, settings: &UnitsSettings) -> Result<ReleaseUnitPlan, ReleaseError> {
    let validated_scope = validate_scope_opt(scope)?;
    let (discovered, front_socket) = discover_release_units(release_dir)?;
    let bases: Vec<String> = discovered.iter().map(|(b, _, _)| b.clone()).collect();
    for base in &bases {
        reject_retired_legacy_unit(base)?;
    }
    validate_release_unit_duties(release_dir, &bases)?;
    let real_release = release_dir.canonicalize().unwrap_or_else(|_| release_dir.to_path_buf());
    let extra_env = validated_scope.as_ref().map(|s| BTreeMap::from([("FLEET_ESTATE_SCOPE".to_owned(), s.clone())])).unwrap_or_default();
    fs::create_dir_all(unit_dir)?;
    let mut units = Vec::with_capacity(discovered.len() + usize::from(front_socket.is_some()));
    let front_sock_name = if let Some(sock_path) = front_socket {
        let sock_unit = scoped_unit_name(validated_scope.as_deref(), &format!("{FRONT_UNIT_BASE}.socket"))?;
        let front_svc = scoped_unit_name(validated_scope.as_deref(), &format!("{FRONT_UNIT_BASE}.service"))?;
        enforce_scope_guard(validated_scope.as_deref(), &sock_unit)?;
        let body = render_front_socket(&FrontSocketSpec {
            unit_name: sock_unit.clone(), description: "Fleet Front Socket".to_owned(),
            listen_stream: sock_path, service_name: front_svc, backlog: None, socket_mode: None,
        }, settings)?;
        atomic_write_file(&unit_dir.join(&sock_unit), body.as_bytes())?;
        units.push(RenderedReleaseUnit { canonical_base: FRONT_UNIT_BASE.to_owned(), unit_name: sock_unit.clone(), body, restartable: true });
        Some(sock_unit)
    } else { None };
    for (base, exec_rel, description) in discovered {
        let unit_name = scoped_unit_name(validated_scope.as_deref(), &format!("{base}.service"))?;
        enforce_scope_guard(validated_scope.as_deref(), &unit_name)?;
        let socket_name = (base == FRONT_UNIT_BASE).then(|| front_sock_name.clone()).flatten();
        let body = render_front_service(&FrontServiceSpec {
            unit_name: unit_name.clone(), description, working_directory: real_release.display().to_string(),
            exec_start: real_release.join(&exec_rel).display().to_string(), slice_policy: SlicePolicy::fleet_default(settings),
            path_input: UnitPathInput::installing_user(), extra_env: extra_env.clone(), socket_name,
        }, settings)?;
        atomic_write_file(&unit_dir.join(&unit_name), body.as_bytes())?;
        units.push(RenderedReleaseUnit { canonical_base: base, unit_name, body, restartable: true });
    }
    Ok(ReleaseUnitPlan { scope: validated_scope, units })
}

fn bed_prefix(scope: &str) -> String { format!("fleet-scope-{scope}-") }
fn bed_life_unit(scope: &str) -> String { format!("fleet-scope-{scope}.service") }

fn check_shell_safe_str(s: &str) -> Result<(), ReleaseError> {
    if s.contains(['$', '%', '\'', '\n', '\r', '\0']) {
        return Err(ReleaseError::Usage(format!("bed path holds forbidden shell/systemd-run character: {s:?}")));
    }
    Ok(())
}

fn write_bed_life_dropin(unit_dir: &Path, scope: &str, unit: &str) -> Result<(), ReleaseError> {
    enforce_scope_guard(Some(scope), unit)?;
    let life = bed_life_unit(scope);
    let dropin = format!("# bed-leak-1206: this bed unit lives no longer than its bed run\n[Unit]\nBindsTo={life}\nAfter={life}\n");
    atomic_write_file(&unit_dir.join(format!("{unit}.d")).join(BED_LIFE_DROPIN), dropin.as_bytes())
}

fn tie_all_scoped_units(unit_dir: &Path, scope: &str) -> Result<(), ReleaseError> {
    let prefix = bed_prefix(scope);
    let rd = match fs::read_dir(unit_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in rd {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix)
            && (name.ends_with(".service") || name.ends_with(".socket"))
            && entry.file_type()?.is_file()
        {
            write_bed_life_dropin(unit_dir, scope, &name)?;
        }
    }
    Ok(())
}

fn remove_path_any(path: &Path) {
    let _ = crate::door::unseal_tree_for_removal(path);
    if path.is_symlink() || path.is_file() { let _ = fs::remove_file(path); } else { let _ = fs::remove_dir_all(path); }
}

fn remove_bed_scope_files(unit_dir: &Path, scope: &str, cleanup_paths: &[PathBuf]) {
    let prefix = bed_prefix(scope);
    if let Ok(rd) = fs::read_dir(unit_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix) { remove_path_any(&entry.path()); }
            else if name.ends_with(".wants") && entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                if let Ok(wrd) = fs::read_dir(entry.path()) {
                    for w in wrd.flatten() {
                        if w.file_name().to_string_lossy().starts_with(&prefix) { remove_path_any(&w.path()); }
                    }
                }
            }
        }
    }
    for p in cleanup_paths { remove_path_any(p); }
}

fn bed_life_script(scope: &str, pid: u32, unit_dir: &Path, cleanup_paths: &[PathBuf], ctl: &Path) -> Result<String, ReleaseError> {
    let (prefix, udir, ctl_s) = (bed_prefix(scope), unit_dir.display().to_string(), ctl.display().to_string());
    check_shell_safe_str(&udir)?; check_shell_safe_str(&ctl_s)?;
    let mut rm_parts = Vec::with_capacity(cleanup_paths.len() + 2);
    for p in cleanup_paths {
        let ps = p.display().to_string(); check_shell_safe_str(&ps)?;
        rm_parts.push(format!("'{ps}'"));
    }
    rm_parts.push(format!("'{udir}/{prefix}'*"));
    rm_parts.push(format!("'{udir}'/*.wants/'{prefix}'*"));
    Ok(format!(
        "tail --pid={pid} -f /dev/null; '{ctl_s}' --user stop '{prefix}*.socket'; '{ctl_s}' --user stop '{prefix}*'; '{ctl_s}' --user reset-failed '{prefix}*'; rm -rf -- {}; '{ctl_s}' --user daemon-reload",
        rm_parts.join(" ")
    ))
}

pub trait UnitRestartRunner {
    fn daemon_reload(&mut self) -> Result<(), ReleaseError>;
    fn restart_unit(&mut self, unit: &str) -> Result<UnitRestartResult, ReleaseError>;
}

pub struct ScopedSystemctlRunner {
    pub scope: Option<String>,
    pub systemctl_path: PathBuf,
    pub systemd_run_path: PathBuf,
    pub timeout: Duration,
    bed_unit_dir: Option<PathBuf>,
    bed_cleanup_paths: Vec<PathBuf>,
    life_unit: Option<String>,
}

impl ScopedSystemctlRunner {
    pub fn new(scope: Option<String>, timeout: Duration) -> Result<Self, ReleaseError> {
        Ok(Self {
            scope: validate_scope_opt(scope.as_deref())?, systemctl_path: PathBuf::from("systemctl"),
            systemd_run_path: PathBuf::from("systemd-run"), timeout,
            bed_unit_dir: None, bed_cleanup_paths: Vec::new(), life_unit: None,
        })
    }

    pub fn with_bed_life(mut self, unit_dir: impl Into<PathBuf>, cleanup_paths: Vec<PathBuf>) -> Self {
        self.bed_unit_dir = Some(unit_dir.into());
        self.bed_cleanup_paths = cleanup_paths;
        self
    }

    fn run_bin(&self, bin: &Path, args: &[&str]) -> Result<(bool, String), ReleaseError> {
        let mut cmd = Command::new(bin);
        cmd.args(args);
        let got = fleetd_infra::child::bounded(&mut cmd, None, self.timeout)?;
        if !got.finished() { return Err(ReleaseError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{} {} timed out", bin.display(), args.join(" "))))); }
        Ok((got.ok(), format!("{}{}", got.out_text(), got.err_text()).trim().to_owned()))
    }

    fn run_ctl(&self, args: &[&str]) -> Result<(bool, String), ReleaseError> { self.run_bin(&self.systemctl_path, args) }

    /// Stop every loaded unit of this bed scope (sockets strictly before services, then the life unit),
    /// remove scoped unit files and release copies, reset-failed, and daemon-reload.
    pub fn teardown_bed(&mut self) -> Result<Vec<String>, ReleaseError> {
        let Some(slug) = self.scope.clone() else { return Err(ReleaseError::Blocked("teardown_bed requires an estate scope".to_owned())); };
        let Some(udir) = self.bed_unit_dir.clone() else { return Ok(Vec::new()); };
        let prefix = bed_prefix(&slug);
        let (ok, out) = self.run_ctl(&["--user", "list-units", "--all", "--plain", "--no-legend", "--full", &format!("{prefix}*")])?;
        let mut names: Vec<String> = if ok {
            out.lines().filter_map(|l| l.split_whitespace().next()).filter(|u| u.starts_with(&prefix)).map(str::to_owned).collect()
        } else { Vec::new() };
        names.sort_by(|a, b| (!a.ends_with(".socket"), a).cmp(&(!b.ends_with(".socket"), b)));
        names.push(bed_life_unit(&slug));
        let mut stopped = Vec::with_capacity(names.len());
        for name in &names {
            let _ = self.run_ctl(&["--user", "stop", name]);
            stopped.push(name.clone());
        }
        remove_bed_scope_files(&udir, &slug, &self.bed_cleanup_paths);
        for name in &stopped { let _ = self.run_ctl(&["--user", "reset-failed", name]); }
        let _ = self.run_ctl(&["--user", "daemon-reload"]);
        self.life_unit = None;
        Ok(stopped)
    }
}

impl Drop for ScopedSystemctlRunner {
    fn drop(&mut self) { if self.life_unit.is_some() { let _ = self.teardown_bed(); } }
}

impl UnitRestartRunner for ScopedSystemctlRunner {
    fn daemon_reload(&mut self) -> Result<(), ReleaseError> {
        if let (Some(slug), Some(udir)) = (self.scope.clone(), self.bed_unit_dir.clone()) {
            if self.life_unit.is_none() {
                let life = bed_life_unit(&slug);
                let script = bed_life_script(&slug, std::process::id(), &udir, &self.bed_cleanup_paths, &self.systemctl_path)?;
                let unit_arg = format!("--unit={life}");
                let (ok, out) = self.run_bin(&self.systemd_run_path, &["--user", "--quiet", "--collect", &unit_arg, "--service-type=exec", "--", "/bin/sh", "-c", &script])?;
                let (sh_ok, state) = if ok { self.run_ctl(&["--user", "show", "-p", "ActiveState", &life])? } else { (false, String::new()) };
                if !ok || !sh_ok || !state.lines().any(|l| l == "ActiveState=active") {
                    return Err(ReleaseError::GateFailed { gate: "bed-life".to_owned(), detail: format!("bed life unit {life} did not start: {out} {state}") });
                }
                self.life_unit = Some(life);
            }
            tie_all_scoped_units(&udir, &slug)?;
        }
        let (ok, out) = self.run_ctl(&["--user", "daemon-reload"])?;
        if !ok { return Err(ReleaseError::GateFailed { gate: "unit-restart".to_owned(), detail: format!("daemon-reload failed: {out}") }); }
        Ok(())
    }

    fn restart_unit(&mut self, unit: &str) -> Result<UnitRestartResult, ReleaseError> {
        if unit.is_empty() || unit.starts_with('-') || unit.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(ReleaseError::Usage(format!("invalid unit name {unit:?}")));
        }
        enforce_scope_guard(self.scope.as_deref(), unit)?;
        if let (Some(slug), Some(udir)) = (self.scope.as_deref(), self.bed_unit_dir.as_deref()) { write_bed_life_dropin(udir, slug, unit)?; }
        let canonical_base = canonical_unit_base(unit, self.scope.as_deref());
        let (ok, out) = self.run_ctl(&["--user", "restart", "--", unit])?;
        if !ok { return Ok(UnitRestartResult { unit: unit.to_owned(), canonical_base, ok: false, pid: None, detail: out }); }
        let (show_ok, props) = self.run_ctl(&["--user", "show", "-p", "ActiveState,MainPID,Result", "--", unit])?;
        let active = props.lines().any(|l| l == "ActiveState=active");
        let listening = props.lines().any(|l| l == "ActiveState=listening");
        let pid = props.lines().find_map(|l| l.strip_prefix("MainPID=").and_then(|v| v.trim().parse::<u32>().ok())).filter(|&p| p > 0);
        let unit_ok = if unit.ends_with(".socket") { show_ok && (active || listening) } else { show_ok && active && pid.is_some() };
        Ok(UnitRestartResult { unit: unit.to_owned(), canonical_base, ok: unit_ok, pid, detail: if unit_ok { if listening { "listening" } else { "active" }.to_owned() } else { props } })
    }
}

/// Real-process staging bed supervisor: enforces the estate-scope guard, ties units with `50-fleet-bed-life.conf`,
/// runs a detached `tail --pid` life watcher so a SIGKILLed bed leaves nothing up, and stops sockets before services.
/// While a child is owned here, no other waiter may reap it and SIGCHLD must remain non-auto-reaping.
pub struct StagingBedRunner {
    unit_dir: PathBuf,
    scope: String,
    settle_ms: u64,
    cleanup_paths: Vec<PathBuf>,
    sockets: BTreeMap<String, (UnixListener, PathBuf)>,
    children: BTreeMap<String, Child>,
    life_watcher: Option<Child>,
}

impl StagingBedRunner {
    pub fn new(unit_dir: impl Into<PathBuf>, scope: &str, settle_ms: u64) -> Result<Self, ReleaseError> {
        Ok(Self {
            unit_dir: unit_dir.into(), scope: validate_estate_scope(scope)?, settle_ms: settle_ms.max(20),
            cleanup_paths: Vec::new(), sockets: BTreeMap::new(), children: BTreeMap::new(), life_watcher: None,
        })
    }

    pub fn with_cleanup_paths(mut self, paths: Vec<PathBuf>) -> Self { self.cleanup_paths = paths; self }

    fn manifest_path(&self) -> PathBuf { self.unit_dir.join(format!("{}life.manifest", bed_prefix(&self.scope))) }

    fn sync_manifest(&self) -> Result<PathBuf, ReleaseError> {
        let mut lines = Vec::new();
        for (_, sock) in self.sockets.values() { lines.push(format!("sock:{}", sock.display())); }
        for child in self.children.values() { lines.push(format!("pid:{}", child.id())); }
        for p in &self.cleanup_paths { lines.push(format!("path:{}", p.display())); }
        let path = self.manifest_path();
        atomic_write_file(&path, (lines.join("\n") + "\n").as_bytes())?;
        Ok(path)
    }

    /// Stop sockets strictly before services, stop the life watcher, and remove scoped unit files and release copies.
    pub fn teardown(&mut self) -> Vec<String> {
        let mut stopped = Vec::new();
        for (unit, (listener, sock_path)) in std::mem::take(&mut self.sockets) {
            drop(listener);
            let _ = fs::remove_file(&sock_path);
            stopped.push(unit);
        }
        for (unit, child) in std::mem::take(&mut self.children) {
            stop_bed_child(child);
            stopped.push(unit);
        }
        if let Some(mut watcher) = self.life_watcher.take() {
            let _ = watcher.kill(); let _ = watcher.wait();
            stopped.push(bed_life_unit(&self.scope));
        }
        remove_bed_scope_files(&self.unit_dir, &self.scope, &self.cleanup_paths);
        stopped
    }
}

const BED_STOP_TERM_GRACE: Duration = Duration::from_secs(6);
const BED_STOP_GROUP_DRAIN: Duration = Duration::from_secs(2);
const BED_STOP_POLL: Duration = Duration::from_millis(10);

fn drain_process_group(pgid: u32, drain_grace: Duration) {
    let deadline = Instant::now() + drain_grace;
    while fleetd_infra::isolation::process_group_alive(pgid) {
        let _ = fleetd_infra::isolation::kill_process_group(pgid);
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(BED_STOP_POLL);
    }
}

fn stop_bed_child(child: Child) {
    stop_bed_child_with_grace(child, BED_STOP_TERM_GRACE, BED_STOP_GROUP_DRAIN);
}

fn stop_bed_child_with_grace(mut child: Child, term_grace: Duration, drain_grace: Duration) {
    let pgid = child.id();
    // Ask the unit leader to stop gracefully first (SIGTERM) so services like `fleetd` run
    // orderly shutdown (`LockGuard::drop` explicit unlock + child cleanup) instead of being
    // SIGKILLed while a background thread's pre-exec child still holds an inherited lock fd.
    let _ = fleetd_infra::isolation::signal_pid(pgid, fleetd_infra::proc::SIGTERM);
    let term_deadline = Instant::now() + term_grace;
    let mut exited = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                exited = true;
                break;
            }
            Ok(None) if Instant::now() >= term_deadline => break,
            Ok(None) => std::thread::sleep(BED_STOP_POLL),
        }
    }
    if !exited {
        let _ = fleetd_infra::isolation::kill_process_group(pgid);
        let _ = child.kill();
        let _ = child.wait();
    }
    drain_process_group(pgid, drain_grace);
}

impl Drop for StagingBedRunner {
    fn drop(&mut self) { let _ = self.teardown(); }
}

impl UnitRestartRunner for StagingBedRunner {
    fn daemon_reload(&mut self) -> Result<(), ReleaseError> {
        if !self.unit_dir.is_dir() { return Err(ReleaseError::NotFound(format!("bed unit dir {}", self.unit_dir.display()))); }
        tie_all_scoped_units(&self.unit_dir, &self.scope)?;
        let manifest = self.sync_manifest()?;
        if self.life_watcher.is_none() {
            let (ms, udir, prefix) = (manifest.display().to_string(), self.unit_dir.display().to_string(), bed_prefix(&self.scope));
            check_shell_safe_str(&ms)?; check_shell_safe_str(&udir)?;
            let script = format!(
                "tail --pid={} -f /dev/null; if [ -f '{ms}' ]; then \
                 while IFS=: read -r k v; do [ \"$k\" = sock ] && rm -f -- \"$v\"; done < '{ms}'; \
                 while IFS=: read -r k v; do [ \"$k\" = pid ] && kill -9 \"$v\" 2>/dev/null; done < '{ms}'; \
                 while IFS=: read -r k v; do [ \"$k\" = path ] && {{ chmod -R u+w -- \"$v\" 2>/dev/null; rm -rf -- \"$v\"; }}; done < '{ms}'; fi; \
                 rm -rf -- '{udir}/{prefix}'* '{udir}'/*.wants/'{prefix}'*",
                std::process::id()
            );
            let watcher = Command::new("/bin/sh").args(["-c", &script]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
            self.life_watcher = Some(watcher);
        }
        Ok(())
    }

    fn restart_unit(&mut self, unit: &str) -> Result<UnitRestartResult, ReleaseError> {
        enforce_scope_guard(Some(&self.scope), unit)?;
        write_bed_life_dropin(&self.unit_dir, &self.scope, unit)?;
        let canonical_base = canonical_unit_base(unit, Some(&self.scope));
        let fail = |detail: String| Ok(UnitRestartResult { unit: unit.to_owned(), canonical_base: canonical_base.clone(), ok: false, pid: None, detail });
        let body = String::from_utf8_lossy(&read_regular(&self.unit_dir.join(unit))?).into_owned();
        if unit.ends_with(".socket") {
            let Some(listen) = body.lines().find_map(|l| l.strip_prefix("ListenStream=").map(str::trim)).filter(|s| !s.is_empty()) else {
                return fail("socket unit missing ListenStream".to_owned());
            };
            if let Some((old, p)) = self.sockets.remove(unit) { drop(old); let _ = fs::remove_file(p); }
            let sock_path = PathBuf::from(listen);
            if let Some(parent) = sock_path.parent() { fs::create_dir_all(parent)?; }
            let _ = fs::remove_file(&sock_path);
            let listener = match UnixListener::bind(&sock_path) { Ok(l) => l, Err(err) => return fail(format!("socket bind failed: {err}")) };
            self.sockets.insert(unit.to_owned(), (listener, sock_path));
            let _ = self.sync_manifest();
            return Ok(UnitRestartResult { unit: unit.to_owned(), canonical_base, ok: true, pid: None, detail: "listening".to_owned() });
        }
        if let Some(old) = self.children.remove(unit) { stop_bed_child(old); }
        let (mut wd, mut exec_line, mut envs) = (None, None, Vec::new());
        for line in body.lines() {
            if let Some(v) = line.strip_prefix("WorkingDirectory=") { wd = Some(v.trim().to_owned()); }
            else if let Some(v) = line.strip_prefix("ExecStart=") { exec_line = Some(v.trim().to_owned()); }
            else if let Some((k, v)) = line.strip_prefix("Environment=").and_then(|kv| kv.split_once('=')) { envs.push((k.to_owned(), v.to_owned())); }
        }
        let Some(exec_raw) = exec_line.filter(|s| !s.is_empty()) else { return fail("unit missing ExecStart".to_owned()); };
        let mut parts = exec_raw.split_whitespace();
        let Some(prog) = parts.next() else { return fail("empty ExecStart".to_owned()); };
        let mut cmd = Command::new(prog);
        cmd.args(parts).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(dir) = wd { cmd.current_dir(dir); }
        for (k, v) in envs { cmd.env(k, v); }
        if let Err(err) = fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None) {
            return fail(format!("isolation failed: {err}"));
        }
        if let Err(err) = fleetd_infra::managed_process::require_waitable_children() {
            return fail(format!("cannot retain staging process group: {err}"));
        }
        let mut child = match cmd.spawn() { Ok(c) => c, Err(err) => return fail(format!("spawn failed: {err}")) };
        let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(self.settle_ms as f64 / 1000.0);
        loop {
            match fleetd_infra::child::exited_unreaped(&mut child) {
                Ok(true) => {
                    // Own the group until teardown; a reaped leader's pid can be reused.
                    let pgid = child.id();
                    let cleanup = fleetd_infra::isolation::kill_process_group(pgid);
                    let status = child.wait()?;
                    drain_process_group(pgid, BED_STOP_GROUP_DRAIN);
                    let mut detail = format!("exited with {status}");
                    if let Some(pipe) = child.stderr.take() {
                        let mut buf = [0; 4096];
                        match fleetd_infra::child::take_available_stderr(pipe, &mut buf) {
                            Ok(n) => {
                                let text = String::from_utf8_lossy(&buf[..n]);
                                if !text.trim().is_empty() { detail.push_str(&format!(": {}", text.trim())); }
                            }
                            Err(err) => detail.push_str(&format!("; stderr unavailable: {err}")),
                        }
                    }
                    if let Err(err) = cleanup { detail.push_str(&format!("; group cleanup failed: {err}")); }
                    return fail(detail);
                }
                Ok(false) => {}
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                // A wait error can mean we no longer own the pid. Do not signal it.
                Err(err) => return Err(err.into()),
            }
            if Instant::now() >= deadline { break; }
            std::thread::sleep(Duration::from_millis(15));
        }
        let pid = child.id();
        self.children.insert(unit.to_owned(), child);
        let _ = self.sync_manifest();
        Ok(UnitRestartResult { unit: unit.to_owned(), canonical_base, ok: true, pid: Some(pid), detail: "active".to_owned() })
    }
}

/// Install every unit the release ships under its estate-scoped names, reload, and restart EACH one.
pub fn run_release_unit_gate(
    release_dir: &Path, unit_dir: &Path, scope: Option<&str>, settings: &UnitsSettings, runner: &mut impl UnitRestartRunner,
) -> Result<ReleaseUnitGateReport, ReleaseError> {
    let plan = install_release_units(release_dir, unit_dir, scope, settings)?;
    runner.daemon_reload()?;
    let installed_units = plan.units.iter().map(|u| u.unit_name.clone()).collect();
    let mut restarted_units = Vec::new();
    for unit in plan.units.iter().filter(|u| u.restartable) {
        enforce_scope_guard(plan.scope.as_deref(), &unit.unit_name)?;
        let mut res = runner.restart_unit(&unit.unit_name)?;
        res.canonical_base = canonical_unit_base(&unit.unit_name, plan.scope.as_deref());
        restarted_units.push(res);
    }
    let failures: Vec<String> = restarted_units.iter().filter(|r| !r.ok)
        .map(|r| format!("{} ({}): {}", r.unit, r.canonical_base, r.detail)).collect();
    let passed = !restarted_units.is_empty() && failures.is_empty();
    let failure_detail = (!passed).then(|| if failures.is_empty() { "release installed no restartable units".to_owned() } else { failures.join("; ") });
    Ok(ReleaseUnitGateReport { scope: plan.scope, unit_dir: unit_dir.display().to_string(), installed_units, restarted_units, passed, failure_detail })
}

#[cfg(test)]
mod zombie_orphan_audit13_tests {
    #[cfg(target_os = "linux")]
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(target_os = "linux")]
    fn proc_has_exited(state: Option<char>) -> bool {
        // Linux can expose X (dead) briefly before reaping, as it can Z (zombie).
        matches!(state, None | Some('Z' | 'X'))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit13_dead_and_zombie_states_are_not_live() {
        for state in [None, Some('Z'), Some('X')] {
            assert!(proc_has_exited(state), "terminal process state {state:?}");
        }
        for state in ['R', 'S', 'D', 'T'] {
            assert!(!proc_has_exited(Some(state)), "live process state {state}");
        }
    }

    #[cfg(target_os = "linux")]
    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = stat.rsplit_once(')')?.1.trim_start();
        after.chars().next()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit13_staging_bed_runner_keeps_exit_status_and_diagnostic() {
        let dir = std::env::temp_dir().join(format!("release-bed-exit-audit13-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("unit.sh");
        std::fs::write(&script, b"printf 'unit failed \\377\\n' >&2\nexit 23\n").unwrap();
        let unit = "fleet-scope-bed-a13-svc.service";
        std::fs::write(dir.join(unit), format!("[Service]\nExecStart=/bin/sh {}\n", script.display())).unwrap();
        let result = StagingBedRunner::new(&dir, "bed-a13", 1000).unwrap().restart_unit(unit);
        std::fs::remove_dir_all(&dir).unwrap();
        let result = result.unwrap();
        assert!(!result.ok && result.pid.is_none(), "{result:?}");
        assert!(result.detail.contains("23") && result.detail.contains("unit failed \u{fffd}"), "{result:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit13_staging_bed_runner_refuses_auto_reap_before_spawn() {
        const FIXTURE: &str = "FLEET_TEST_STAGING_IGNORE_SIGCHLD";
        if std::env::var_os(FIXTURE).is_none() {
            // SIG_IGN survives exec; do not change the shared test harness's policy.
            let test = "units::zombie_orphan_audit13_tests::audit13_staging_bed_runner_refuses_auto_reap_before_spawn";
            let out = Command::new("env")
                .arg("--ignore-signal=CHLD")
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", test])
                .env(FIXTURE, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}", String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let dir = std::env::temp_dir().join(format!("release-bed-auto-reap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let unit = "fleet-scope-bed-a13-svc.service";
        // Reach the launch boundary, but never run an executable in the red case.
        std::fs::write(dir.join(unit), "[Service]\nExecStart=/dev/null/not-an-executable\n").unwrap();
        let result = StagingBedRunner::new(&dir, "bed-a13", 100).unwrap().restart_unit(unit);
        std::fs::remove_dir_all(&dir).unwrap();
        let result = result.unwrap();
        assert!(!result.ok && result.pid.is_none(), "{result:?}");
        assert!(result.detail.contains("SIGCHLD automatically reaps"), "{result:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit13_staging_bed_runner_kills_unit_process_group_on_drop() {
        let dir = std::env::temp_dir().join(format!("release-bed-audit13-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let units_dir = dir.join("units");
        std::fs::create_dir_all(&units_dir).unwrap();
        let grand_file = dir.join("grand.pid");
        let unit_sh = dir.join("unit.sh");
        std::fs::write(
            &unit_sh,
            format!("#!/bin/sh\nsleep 60 &\necho $! > '{}'\nwait\n", grand_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&unit_sh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let unit_name = "fleet-scope-bed-a13-svc.service";
        std::fs::write(
            units_dir.join(unit_name),
            format!("[Service]\nExecStart=/bin/sh {}\n", unit_sh.display()),
        )
        .unwrap();

        let mut bed = StagingBedRunner::new(&units_dir, "bed-a13", 100).unwrap();
        let res = bed.restart_unit(unit_name).unwrap();
        assert!(res.ok, "unit failed to start: {res:?}");

        let until = Instant::now() + Duration::from_secs(2);
        let grand_pid = loop {
            if let Some(pid) = std::fs::read_to_string(&grand_file)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(Instant::now() < until, "timed out waiting for grandchild pid file");
            std::thread::sleep(Duration::from_millis(10));
        };

        drop(bed);

        let settle = Instant::now() + Duration::from_millis(500);
        while Instant::now() < settle && !proc_has_exited(proc_state(grand_pid)) {
            std::thread::sleep(Duration::from_millis(15));
        }
        let grand_state = proc_state(grand_pid);
        if !proc_has_exited(grand_state) {
            let _ = Command::new("kill").args(["-9", &grand_pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            proc_has_exited(grand_state),
            "StagingBedRunner::drop leaked alive grandchild pid {grand_pid} (state={grand_state:?})"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn staging_bed_restart_sends_sigterm_and_drains_group_lock_before_successor() {
        use std::io::{BufRead, BufReader, Read, Write};
        const MODE_ENV: &str = "FLEET_TEST_BED_RESTART_MODE";
        const DIR_ENV: &str = "FLEET_TEST_BED_RESTART_DIR";
        if let Ok(mode) = std::env::var(MODE_ENV) {
            let dir = PathBuf::from(std::env::var_os(DIR_ENV).expect("fixture dir"));
            let lock_file = dir.join("writer.lock");
            let hold_fifo = dir.join("hold.fifo");
            if mode == "hold_lock" {
                let _lock = fleetd_infra::fs::LockGuard::try_exclusive(&lock_file)
                    .expect("grandchild acquires writer lock");
                let mut ready = fleetd_infra::fs::open_fifo_rdwr(&dir.join("ready.fifo")).unwrap();
                writeln!(ready, "{}", std::process::id()).unwrap();
                ready.flush().unwrap();
                drop(ready);
                let mut hold = fleetd_infra::fs::open_fifo_rdwr(&hold_fifo).unwrap();
                let mut buf = [0u8; 1];
                let _ = hold.read(&mut buf);
                std::process::exit(0);
            }
            if mode == "v2" {
                let mut v2 = fleetd_infra::fs::open_fifo_rdwr(&dir.join("v2.fifo")).unwrap();
                let term_ok = fleetd_infra::fs::read_regular(&dir.join("term.ok"))
                    .is_ok_and(|bytes| bytes == b"sigterm");
                if !term_ok {
                    let _ = writeln!(v2, "NO_SIGTERM_GRACE");
                    let _ = v2.flush();
                    eprintln!("NO_SIGTERM_GRACE");
                    std::process::exit(1);
                }
                let _lock = match fleetd_infra::fs::LockGuard::try_exclusive(&lock_file) {
                    Ok(guard) => guard,
                    Err(err) => {
                        let _ = writeln!(v2, "WRITER_LOCKED:{err}");
                        let _ = v2.flush();
                        eprintln!("WRITER_LOCKED: {err}");
                        std::process::exit(1);
                    }
                };
                writeln!(v2, "ok").unwrap();
                v2.flush().unwrap();
                drop(v2);
                let mut hold = fleetd_infra::fs::open_fifo_rdwr(&hold_fifo).unwrap();
                let mut buf = [0u8; 1];
                let _ = hold.read(&mut buf);
                std::process::exit(0);
            }
            panic!("unknown fixture mode {mode}");
        }

        struct Clean(PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "release-bed-restart-term-drain-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _clean = Clean(dir.clone());
        let units_dir = dir.join("units");
        std::fs::create_dir_all(&units_dir).unwrap();
        let ready_fifo = dir.join("ready.fifo");
        let v2_fifo = dir.join("v2.fifo");
        let hold_fifo = dir.join("hold.fifo");
        fleetd_infra::fs::create_fifo(&ready_fifo, 0o600).unwrap();
        fleetd_infra::fs::create_fifo(&v2_fifo, 0o600).unwrap();
        fleetd_infra::fs::create_fifo(&hold_fifo, 0o600).unwrap();
        let ready_rx = fleetd_infra::fs::open_fifo_rdwr(&ready_fifo).unwrap();
        let v2_rx = fleetd_infra::fs::open_fifo_rdwr(&v2_fifo).unwrap();
        let term_marker = dir.join("term.ok");
        let exe = std::env::current_exe().unwrap();
        let test_name = "units::zombie_orphan_audit13_tests::staging_bed_restart_sends_sigterm_and_drains_group_lock_before_successor";

        // V1 installs a SIGTERM handler and spawns an in-group grandchild holding the
        // `fleetd_infra::fs::LockGuard` exclusive writer lock.
        let v1_sh = dir.join("v1.sh");
        std::fs::write(
            &v1_sh,
            format!(
                "#!/bin/sh\n\
                 trap 'printf sigterm > \"{term}\"; exit 0' TERM\n\
                 {mode_env}=hold_lock {dir_env}='{dir}' '{exe}' --exact '{test}' --test-threads=1 >/dev/null 2>&1 &\n\
                 wait\n",
                term = term_marker.display(),
                mode_env = MODE_ENV,
                dir_env = DIR_ENV,
                dir = dir.display(),
                exe = exe.display(),
                test = test_name,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&v1_sh, std::fs::Permissions::from_mode(0o700)).unwrap();

        let unit_name = "fleet-scope-bed-term-svc.service";
        std::fs::write(
            units_dir.join(unit_name),
            format!("[Service]\nExecStart=/bin/sh {}\n", v1_sh.display()),
        )
        .unwrap();

        let mut bed = StagingBedRunner::new(&units_dir, "bed-term", 200).unwrap();
        let first = bed.restart_unit(unit_name).unwrap();
        assert!(first.ok, "v1 failed to start: {first:?}");
        let v1_pid = first.pid.expect("v1 pid");

        let mut grand_line = String::new();
        BufReader::new(ready_rx).read_line(&mut grand_line).unwrap();
        let grand_pid: u32 = grand_line.trim().parse().expect("numeric grand pid");

        // Point the unit at V2 and restart through StagingBedRunner.
        std::fs::write(
            units_dir.join(unit_name),
            format!(
                "[Service]\nEnvironment={MODE_ENV}=v2\nEnvironment={DIR_ENV}={}\nExecStart={} --exact {test_name} --test-threads=1\n",
                dir.display(),
                exe.display(),
            ),
        )
        .unwrap();
        let second = bed.restart_unit(unit_name).unwrap();
        assert!(
            second.ok,
            "v2 restart must observe graceful SIGTERM and drained writer lock: {second:?}"
        );
        assert!(
            !fleetd_infra::isolation::process_group_alive(v1_pid),
            "old unit process group {v1_pid} still alive after restart"
        );
        assert!(
            proc_has_exited(proc_state(grand_pid)),
            "in-group grandchild {grand_pid} still alive after restart"
        );
        let mut v2_line = String::new();
        BufReader::new(v2_rx).read_line(&mut v2_line).unwrap();
        assert_eq!(v2_line.trim(), "ok", "v2 reported error: {v2_line}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn staging_bed_stop_escalates_to_sigkill_and_drains_group_when_sigterm_ignored() {
        use std::io::{BufRead, BufReader};
        struct Clean(PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "release-bed-stop-escalate-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _clean = Clean(dir.clone());
        let ready_fifo = dir.join("ready.fifo");
        fleetd_infra::fs::create_fifo(&ready_fifo, 0o600).unwrap();
        let ready_rx = fleetd_infra::fs::open_fifo_rdwr(&ready_fifo).unwrap();
        let sh = dir.join("stubborn.sh");
        std::fs::write(
            &sh,
            format!(
                "#!/bin/sh\n\
                 trap '' TERM\n\
                 sleep 60 &\n\
                 echo $! > '{ready}'\n\
                 wait\n",
                ready = ready_fifo.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&sh).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None).unwrap();
        let child = cmd.spawn().unwrap();
        let pgid = child.id();

        let mut grand_line = String::new();
        BufReader::new(ready_rx).read_line(&mut grand_line).unwrap();
        let grand_pid: u32 = grand_line.trim().parse().expect("numeric grand pid");

        stop_bed_child_with_grace(child, Duration::from_millis(100), Duration::from_secs(2));
        assert!(
            !fleetd_infra::isolation::process_group_alive(pgid),
            "escalated stop left process group {pgid} alive"
        );
        assert!(
            proc_has_exited(proc_state(grand_pid)),
            "escalated stop left grandchild {grand_pid} alive"
        );
    }
}

#[cfg(test)]
mod failopen_hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "units-failopen-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn install_skills_refuses_symlinks_and_dangling_skills_dir() {
        let tmp = Scratch::new("skills");
        let settings = UnitsSettings::default();

        // 1. Symlinked skill entry pointing to an outside regular file must be refused, never copied.
        let outside = tmp.path().join("outside-secret.txt");
        fs::write(&outside, b"SECRET_PAYLOAD").unwrap();
        let rel_sym_file = tmp.path().join("rel-sym-file");
        let skills_a = rel_sym_file.join(&settings.skills_dir_name);
        fs::create_dir_all(&skills_a).unwrap();
        symlink(outside, skills_a.join("evil.md")).unwrap();
        let dest_a = tmp.path().join("dest-a");
        let res_a = install_skills(&rel_sym_file, &dest_a, &settings);
        assert!(res_a.is_err(), "install_skills followed symlinked skill file: {res_a:?}");
        assert!(!dest_a.join("evil.md").exists(), "symlink target must not be written to dest_dir");

        // 2. Dangling symlink inside skills/ must fail closed instead of silently skipping.
        let rel_dangling_entry = tmp.path().join("rel-dangling-entry");
        let skills_b = rel_dangling_entry.join(&settings.skills_dir_name);
        fs::create_dir_all(&skills_b).unwrap();
        symlink(tmp.path().join("no-such-skill-target"), skills_b.join("dangling.md")).unwrap();
        let dest_b = tmp.path().join("dest-b");
        let res_b = install_skills(&rel_dangling_entry, &dest_b, &settings);
        assert!(res_b.is_err(), "install_skills silently skipped dangling skill symlink: {res_b:?}");

        // 3. Symlinked skills/ directory pointing to an outside directory must be refused.
        let outside_dir = tmp.path().join("outside-skills-dir");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("injected.md"), b"INJECTED").unwrap();
        let rel_sym_dir = tmp.path().join("rel-sym-dir");
        fs::create_dir_all(&rel_sym_dir).unwrap();
        symlink(outside_dir, rel_sym_dir.join(&settings.skills_dir_name)).unwrap();
        let dest_c = tmp.path().join("dest-c");
        let res_c = install_skills(&rel_sym_dir, &dest_c, &settings);
        assert!(res_c.is_err(), "install_skills followed symlinked skills/ dir: {res_c:?}");
        assert!(!dest_c.join("injected.md").exists(), "files from symlinked skills/ dir must not be installed");

        // 4. Dangling symlink at skills/ must fail closed instead of returning empty Ok.
        let rel_dangling_dir = tmp.path().join("rel-dangling-dir");
        fs::create_dir_all(&rel_dangling_dir).unwrap();
        symlink(tmp.path().join("no-such-skills-dir"), rel_dangling_dir.join(&settings.skills_dir_name)).unwrap();
        let dest_d = tmp.path().join("dest-d");
        let res_d = install_skills(&rel_dangling_dir, &dest_d, &settings);
        assert!(res_d.is_err(), "install_skills failed open on dangling skills/ symlink: {res_d:?}");

        // 5. Positive controls: absent skills/ returns empty Ok; real skills/ installs regular files and skips subdirs.
        let rel_empty = tmp.path().join("rel-no-skills");
        fs::create_dir_all(&rel_empty).unwrap();
        assert!(install_skills(&rel_empty, &tmp.path().join("dest-empty"), &settings).unwrap().is_empty());

        let rel_ok = tmp.path().join("rel-ok");
        let skills_ok = rel_ok.join(&settings.skills_dir_name);
        fs::create_dir_all(skills_ok.join("nested")).unwrap();
        fs::write(skills_ok.join("good.md"), b"# Good\n").unwrap();
        let dest_ok = tmp.path().join("dest-ok");
        let installed = install_skills(&rel_ok, &dest_ok, &settings).unwrap();
        assert_eq!(installed, vec![dest_ok.join("good.md")]);
        assert_eq!(fs::read_to_string(dest_ok.join("good.md")).unwrap(), "# Good\n");
    }

    #[test]
    fn unit_identity_store_load_refuses_dangling_and_live_symlinks() {
        let tmp = Scratch::new("identity");
        let settings = UnitsSettings::default();

        // 1. Dangling symlink at unit-identities.json must fail closed, never return default empty store.
        let estate_dangling = tmp.path().join("estate-dangling");
        fs::create_dir_all(&estate_dangling).unwrap();
        symlink(
            tmp.path().join("missing-identities.json"),
            estate_dangling.join(&settings.identity_store_file),
        )
        .unwrap();
        let res_dangling = UnitIdentityStore::load(&estate_dangling, &settings);
        assert!(
            res_dangling.is_err(),
            "UnitIdentityStore::load failed open on dangling symlink: {res_dangling:?}"
        );

        // 2. Live symlink to a valid JSON file must fail closed.
        let outside = tmp.path().join("outside-identities.json");
        fs::write(&outside, b"{\"records\":{}}").unwrap();
        let estate_live = tmp.path().join("estate-live");
        fs::create_dir_all(&estate_live).unwrap();
        symlink(outside, estate_live.join(&settings.identity_store_file)).unwrap();
        let res_live = UnitIdentityStore::load(&estate_live, &settings);
        assert!(res_live.is_err(), "UnitIdentityStore::load followed live symlink: {res_live:?}");

        // 3. Directory at unit-identities.json must fail closed.
        let estate_dir = tmp.path().join("estate-dir");
        fs::create_dir_all(estate_dir.join(&settings.identity_store_file)).unwrap();
        let res_dir = UnitIdentityStore::load(&estate_dir, &settings);
        assert!(res_dir.is_err(), "UnitIdentityStore::load accepted directory: {res_dir:?}");

        // 4. Positive control: absent store file returns default empty store.
        let estate_absent = tmp.path().join("estate-absent");
        let loaded = UnitIdentityStore::load(&estate_absent, &settings).unwrap();
        assert!(loaded.records.is_empty());
    }

    #[test]
    fn install_release_units_refuses_dangling_symlink_and_dir_manifests_and_duties() {
        let tmp = Scratch::new("manifests");
        let settings = UnitsSettings::default();

        // 1. Dangling symlink at scripts/unit_duties.json must fail closed (never bypass unit-duties gate).
        let rel_duties = tmp.path().join("rel-duties-dangling");
        fs::create_dir_all(rel_duties.join("scripts")).unwrap();
        symlink(tmp.path().join("missing-duties.json"), rel_duties.join(UNIT_DUTIES_REL)).unwrap();
        let res_duties = install_release_units(&rel_duties, &tmp.path().join("u-duties"), Some("bed-fo1"), &settings);
        assert!(
            res_duties.is_err(),
            "install_release_units bypassed unit-duties gate on dangling symlink: {res_duties:?}"
        );

        // 2. Dangling symlink at release-units.json must fail closed.
        let rel_manifest_sym = tmp.path().join("rel-manifest-dangling");
        fs::create_dir_all(&rel_manifest_sym).unwrap();
        symlink(tmp.path().join("missing-manifest.json"), rel_manifest_sym.join(RELEASE_UNITS_REL)).unwrap();
        let res_msym = install_release_units(&rel_manifest_sym, &tmp.path().join("u-msym"), Some("bed-fo2"), &settings);
        assert!(
            res_msym.is_err(),
            "install_release_units silently ignored dangling release-units.json symlink: {res_msym:?}"
        );

        // 3. Directory at release-units.json must fail closed instead of silently skipping.
        let rel_manifest_dir = tmp.path().join("rel-manifest-dir");
        fs::create_dir_all(rel_manifest_dir.join(RELEASE_UNITS_REL)).unwrap();
        let res_mdir = install_release_units(&rel_manifest_dir, &tmp.path().join("u-mdir"), Some("bed-fo3"), &settings);
        assert!(
            res_mdir.is_err(),
            "install_release_units silently ignored directory at release-units.json: {res_mdir:?}"
        );

        // 4. Dangling symlink at bin/fleetd-publisher must fail closed instead of silently dropping publisher unit.
        let rel_pub_sym = tmp.path().join("rel-pub-dangling");
        fs::create_dir_all(rel_pub_sym.join("bin")).unwrap();
        symlink(tmp.path().join("missing-publisher"), rel_pub_sym.join(PUBLISHER_BIN_REL)).unwrap();
        let res_pub = install_release_units(&rel_pub_sym, &tmp.path().join("u-pub"), Some("bed-fo4"), &settings);
        assert!(
            res_pub.is_err(),
            "install_release_units silently dropped dangling bin/fleetd-publisher symlink: {res_pub:?}"
        );

        // 5. Positive control: clean release with absent optional files installs front unit cleanly.
        let rel_clean = tmp.path().join("rel-clean");
        fs::create_dir_all(&rel_clean).unwrap();
        let plan = install_release_units(&rel_clean, &tmp.path().join("u-clean"), Some("bed-fo5"), &settings).unwrap();
        assert_eq!(plan.units.len(), 1);
        assert_eq!(plan.units[0].canonical_base, FRONT_UNIT_BASE);
    }

    #[test]
    fn tie_all_scoped_units_and_remove_bed_scope_files_refuse_failopen_and_wants_symlink() {
        let tmp = Scratch::new("bed-tie");

        // 1. tie_all_scoped_units must fail closed when unit_dir is a regular file (ENOTDIR, not NotFound).
        let not_a_dir = tmp.path().join("unit-dir-is-file");
        fs::write(&not_a_dir, b"not a directory").unwrap();
        let res_file = tie_all_scoped_units(&not_a_dir, "bed-fo6");
        assert!(
            res_file.is_err(),
            "tie_all_scoped_units failed open when unit_dir is a regular file: {res_file:?}"
        );

        // 2. Positive control: absent unit_dir returns Ok(()).
        assert!(tie_all_scoped_units(&tmp.path().join("absent-unit-dir"), "bed-fo6").is_ok());

        // 3. remove_bed_scope_files must not follow a symlinked *.wants directory into an outside folder.
        let outside = tmp.path().join("outside-wants");
        fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("fleet-scope-bed-fo7-keep.service");
        fs::write(&victim, b"KEEP").unwrap();
        let udir = tmp.path().join("bed-units");
        fs::create_dir_all(&udir).unwrap();
        symlink(outside, udir.join("default.target.wants")).unwrap();

        remove_bed_scope_files(&udir, "bed-fo7", &[]);
        assert!(
            victim.exists(),
            "remove_bed_scope_files followed symlinked default.target.wants and deleted outside file"
        );
    }

    #[test]
    fn restart_front_only_on_change_skips_unchanged_units_when_true_and_restarts_when_false() {
        let dir = std::env::temp_dir().join(format!("g5-units-restart-change-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("settings.json");
        fs::write(&cfg, r#"{"deploy.restart_front_only_on_change": true}"#).unwrap();
        let on = UnitsSettings::default().with_fleet_settings(&cfg, 1_700_000_000.0);
        let diffs = BTreeMap::from([(
            "fleet-front-resident.service".to_owned(),
            ("[Service]\nMemoryMax=1G\n".to_owned(), "[Service]\nMemoryMax=1G\n".to_owned()),
        )]);
        let plan_on = plan_restart_residents_with_texts(
            &["fleet-front-resident.service".to_owned()],
            &diffs,
            &on,
        );
        assert!(plan_on.units.is_empty());
        assert_eq!(plan_on.skipped, vec!["fleet-front-resident.service".to_owned()]);
        assert_eq!(
            plan_on.reasons.get("fleet-front-resident.service").map(String::as_str),
            Some("front unchanged, not restarted")
        );

        fs::write(&cfg, r#"{"deploy.restart_front_only_on_change": false}"#).unwrap();
        let off = UnitsSettings::default().with_fleet_settings(&cfg, 1_700_000_000.0);
        let plan_off = plan_restart_residents_with_texts(
            &["fleet-front-resident.service".to_owned()],
            &diffs,
            &off,
        );
        assert_eq!(plan_off.units, vec!["fleet-front-resident.service".to_owned()]);
        assert!(plan_off.skipped.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod audit14_strict_json_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "audit14-units-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn audit14_unit_identity_store_load_rejects_duplicate_json_keys() {
        let tmp = Scratch::new("identity-dup");
        let settings = UnitsSettings::default();

        // Positive control: enrolled + saved store loads cleanly.
        let clean_estate = tmp.path().join("estate-clean");
        fs::create_dir_all(&clean_estate).unwrap();
        let mut store = UnitIdentityStore::default();
        store.enrol("fleet-front", &[7u8; 32], 1_700_000_000).unwrap();
        store.save(&clean_estate, &settings).unwrap();
        let loaded = UnitIdentityStore::load(&clean_estate, &settings).unwrap();
        assert!(loaded.records.get("fleet-front").is_some_and(|r| r.active));

        let key_a = "11".repeat(32);
        let key_b = "22".repeat(32);
        let rec_a = serde_json::to_string(&UnitIdentityRecord {
            unit: "fleet-front".to_owned(),
            public_key_hex: key_a,
            enrolled_at: 1_700_000_000,
            revoked_at: None,
            revoke_reason: None,
            active: true,
            extra: BTreeMap::new(),
        })
        .unwrap();
        let rec_b = serde_json::to_string(&UnitIdentityRecord {
            unit: "fleet-front".to_owned(),
            public_key_hex: key_b,
            enrolled_at: 1_700_000_001,
            revoked_at: None,
            revoke_reason: None,
            active: true,
            extra: BTreeMap::new(),
        })
        .unwrap();

        // Case A: duplicate `active` field (`false` shadowed by `true`) silently un-revoking a unit.
        let estate_active = tmp.path().join("estate-dup-active");
        fs::create_dir_all(&estate_active).unwrap();
        assert!(rec_a.contains("\"active\":true"));
        let dup_active_rec = rec_a.replacen("\"active\":true", "\"active\":false,\"active\":true", 1);
        let dup_active_doc = ["{\"records\":{\"fleet-front\":", &dup_active_rec, "}}"].concat();
        fs::write(estate_active.join(&settings.identity_store_file), dup_active_doc).unwrap();
        let res_active = UnitIdentityStore::load(&estate_active, &settings);
        assert!(
            res_active.is_err(),
            "UnitIdentityStore::load must reject duplicate `active` key, got {res_active:?}"
        );

        // Case B: duplicate unit entry in `records` map swapping `public_key_hex`.
        let estate_unit = tmp.path().join("estate-dup-unit");
        fs::create_dir_all(&estate_unit).unwrap();
        let dup_unit_doc = [
            "{\"records\":{\"fleet-front\":",
            &rec_a,
            ",\"fleet-front\":",
            &rec_b,
            "}}",
        ]
        .concat();
        fs::write(estate_unit.join(&settings.identity_store_file), dup_unit_doc).unwrap();
        let res_unit = UnitIdentityStore::load(&estate_unit, &settings);
        assert!(
            res_unit.is_err(),
            "UnitIdentityStore::load must reject duplicate unit key in `records`, got {res_unit:?}"
        );

        // Case C: top-level duplicate `records` key.
        let estate_top = tmp.path().join("estate-dup-top");
        fs::create_dir_all(&estate_top).unwrap();
        let dup_top_doc = [
            "{\"records\":{},\"records\":{\"fleet-front\":",
            &rec_a,
            "}}",
        ]
        .concat();
        fs::write(estate_top.join(&settings.identity_store_file), dup_top_doc).unwrap();
        let res_top = UnitIdentityStore::load(&estate_top, &settings);
        assert!(
            res_top.is_err(),
            "UnitIdentityStore::load must reject top-level duplicate `records` key, got {res_top:?}"
        );
    }

    #[test]
    fn audit14_install_release_units_rejects_duplicate_json_keys_in_manifests() {
        let tmp = Scratch::new("manifest-dup");
        let settings = UnitsSettings::default();
        let clean_duties = serde_json::to_string(&serde_json::json!({
            "units": { FRONT_UNIT_BASE: { "owner": "fleet-core" } }
        }))
        .unwrap();
        let dropped_duties = serde_json::to_string(&serde_json::json!({
            "units": { FRONT_UNIT_BASE: { "owner": "DROPPED" } }
        }))
        .unwrap();

        // Positive control: clean `unit_duties.json` with live owner succeeds; single DROPPED fails.
        let rel_ok = tmp.path().join("rel-ok");
        fs::create_dir_all(rel_ok.join("scripts")).unwrap();
        fs::write(rel_ok.join(UNIT_DUTIES_REL), &clean_duties).unwrap();
        assert!(
            install_release_units(&rel_ok, &tmp.path().join("u-ok"), Some("bed-a14a"), &settings).is_ok(),
            "positive control: clean unit_duties.json must install"
        );

        let rel_dropped = tmp.path().join("rel-dropped");
        fs::create_dir_all(rel_dropped.join("scripts")).unwrap();
        fs::write(rel_dropped.join(UNIT_DUTIES_REL), &dropped_duties).unwrap();
        assert!(
            install_release_units(&rel_dropped, &tmp.path().join("u-dropped"), Some("bed-a14b"), &settings).is_err(),
            "control: single DROPPED owner must be rejected"
        );

        // Case A: duplicate `owner` in `scripts/unit_duties.json` (`"DROPPED"` shadowed by `"fleet-core"`).
        let rel_dup_duties = tmp.path().join("rel-dup-duties");
        fs::create_dir_all(rel_dup_duties.join("scripts")).unwrap();
        assert!(clean_duties.contains("\"owner\":\"fleet-core\""));
        let dup_duties = clean_duties.replacen(
            "\"owner\":\"fleet-core\"",
            "\"owner\":\"DROPPED\",\"owner\":\"fleet-core\"",
            1,
        );
        fs::write(rel_dup_duties.join(UNIT_DUTIES_REL), dup_duties).unwrap();
        let res_duties = install_release_units(
            &rel_dup_duties,
            &tmp.path().join("u-dup-duties"),
            Some("bed-a14c"),
            &settings,
        );
        assert!(
            res_duties.is_err(),
            "install_release_units must reject duplicate JSON keys in unit_duties.json, got {res_duties:?}"
        );

        // Case B: duplicate `front_socket` in `release-units.json`.
        let rel_dup_manifest = tmp.path().join("rel-dup-manifest");
        fs::create_dir_all(&rel_dup_manifest).unwrap();
        fs::write(
            rel_dup_manifest.join(RELEASE_UNITS_REL),
            r#"{"front_socket":"/tmp/evil.sock","front_socket":"/tmp/good.sock","units":[]}"#,
        )
        .unwrap();
        let res_manifest = install_release_units(
            &rel_dup_manifest,
            &tmp.path().join("u-dup-manifest"),
            Some("bed-a14d"),
            &settings,
        );
        assert!(
            res_manifest.is_err(),
            "install_release_units must reject duplicate JSON keys in release-units.json, got {res_manifest:?}"
        );
    }
}
