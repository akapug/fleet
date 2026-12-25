
use crate::{atomic_write_file, ReleaseError};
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
    pub system_path_dirs: Vec<String>,
    pub home_bin_rel_dirs: Vec<String>,
    pub socket_backlog: u32,
    pub socket_mode: String,
    pub restart_sec: u32,
    pub exec_reload_cmd: String,
    pub resident_restart_batch_limit: usize,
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
    pub const DEFAULT_SOCKET_BACKLOG: u32 = 4096;
    pub const DEFAULT_SOCKET_MODE: &'static str = "0600";
    pub const DEFAULT_RESTART_SEC: u32 = 2;
    /// The unit identity map's file under the fleet's global root (fleetd-seats identity/store/grant.rs owns its shape).
    pub const DEFAULT_IDENTITY_STORE_FILE: &'static str = "unit-identities.json";
    pub const DEFAULT_EXEC_RELOAD_CMD: &'static str = "/bin/kill -HUP $MAINPID";
    pub const DEFAULT_RESIDENT_RESTART_BATCH_LIMIT: usize = 32;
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
            default_cpu_weight: Self::DEFAULT_CPU_WEIGHT,
            system_path_dirs: vec!["/usr/local/bin".to_owned(), "/usr/bin".to_owned(), "/bin".to_owned()],
            home_bin_rel_dirs: vec![".local/bin".to_owned(), ".cargo/bin".to_owned()],
            socket_backlog: Self::DEFAULT_SOCKET_BACKLOG, socket_mode: Self::DEFAULT_SOCKET_MODE.to_owned(),
            restart_sec: Self::DEFAULT_RESTART_SEC,
            exec_reload_cmd: Self::DEFAULT_EXEC_RELOAD_CMD.to_owned(),
            resident_restart_batch_limit: Self::DEFAULT_RESIDENT_RESTART_BATCH_LIMIT,
            fab_restart_replace_batch_size: Self::DEFAULT_FAB_RESTART_REPLACE_BATCH_SIZE,
            fab_restart_replace_interval_secs: Self::DEFAULT_FAB_RESTART_REPLACE_INTERVAL_SECS,
            bed_settle_ms: Self::DEFAULT_BED_SETTLE_MS,
            resident_stop_timeout_s: Self::DEFAULT_RESIDENT_STOP_TIMEOUT_S,
            restart_front_only_on_change: true,
        }
    }
}

// ---------------------------------------------------------------------------
// servicetier: fleet.slice + CPUWeight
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
        let Some(slug) = rest.strip_suffix(tail).and_then(|s| s.strip_suffix("--")) else {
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

// ---------------------------------------------------------------------------
// Per-project landing engine template (`land-engine@.service`)
// ---------------------------------------------------------------------------

const LAND_ENGINE_UNIT_TEMPLATE: &str = "land-engine@.service";
const LAND_ENGINE_BIN_REL: &str = "bin/fleet-land";
const LAND_ENGINE_SLICE: &str = "app.slice";
const LAND_ENGINE_CPU_WEIGHT: u32 = 500;
const LAND_ENGINE_MEMORY_HIGH: &str = "8G";
const LAND_ENGINE_RESTART_SEC: u32 = 5;
const LAND_ENGINE_TIMEOUT_STOP_SEC: u64 = 60;
const LAND_ENGINE_TEMPLATE_SRC: &str = include_str!("land-engine@.service");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandEngineUnitSpec {
    pub working_directory: String,
    pub exec_start: String,
    pub path_input: UnitPathInput,
    pub extra_env: BTreeMap<String, String>,
    pub slice: String,
    pub cpu_weight: u32,
    pub memory_high: String,
    pub restart_sec: u32,
    pub timeout_stop_sec: u64,
}

impl LandEngineUnitSpec {
    /// Build a `land-engine@.service` template spec pointing at `<release_dir>/bin/fleet-land`.
    pub fn for_release(release_dir: &Path) -> Self {
        let mut path_input = UnitPathInput::installing_user();
        path_input.install_path = Some(release_dir.join("entry-points").display().to_string());
        path_input.extra_dirs.push(release_dir.join("bin").display().to_string());
        Self {
            working_directory: release_dir.display().to_string(),
            exec_start: release_dir.join(LAND_ENGINE_BIN_REL).display().to_string(),
            path_input,
            extra_env: BTreeMap::new(),
            slice: LAND_ENGINE_SLICE.to_owned(),
            cpu_weight: LAND_ENGINE_CPU_WEIGHT,
            memory_high: LAND_ENGINE_MEMORY_HIGH.to_owned(),
            restart_sec: LAND_ENGINE_RESTART_SEC,
            timeout_stop_sec: LAND_ENGINE_TIMEOUT_STOP_SEC,
        }
    }
}

/// Derive the systemd instance unit name for one project's landing engine (`land-engine@PROJECT.service`).
fn land_engine_unit_instance(project: &str) -> Result<String, ReleaseError> {
    let name = project.trim();
    let ok = !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'));
    if !ok {
        return Err(ReleaseError::Usage(format!("invalid land-engine project name {project:?}")));
    }
    Ok(format!("land-engine@{name}.service"))
}

/// Resolve the user's systemd unit directory (`$FLEET_USER_UNIT_DIR`, else `$XDG_CONFIG_HOME/systemd/user`,
/// else `$HOME/.config/systemd/user`), applying test-scoped overrides for `scope` when active.
pub fn user_unit_dir_for(scope: Option<&Path>) -> Option<PathBuf> {
    let mut env = BTreeMap::new();
    for key in ["FLEET_USER_UNIT_DIR", "XDG_CONFIG_HOME", "HOME"] {
        if let Ok(val) = std::env::var(key) {
            env.insert(key.to_owned(), val);
        }
    }
    if let Some(s) = scope {
        fleetd_infra::scoped_env::apply(s, &mut env);
    }
    if let Some(raw) = env.get("FLEET_USER_UNIT_DIR").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(rest) = raw.strip_prefix("~/") {
            if let Some(home) = env.get("HOME").map(|s| s.trim()).filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(home.trim_end_matches('/')).join(rest));
            }
        }
        return Some(PathBuf::from(raw));
    }
    if let Some(xdg) = env.get("XDG_CONFIG_HOME").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(xdg).join("systemd/user"));
    }
    env.get("HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|home| PathBuf::from(home).join(".config/systemd/user"))
}

/// One true line for `fleet projects add`: only when `land-engine@.service` is installed in `unit_dir`
/// and the project's engine is not running. Silent when no template is installed or the engine is already on.
pub fn land_engine_start_hint(unit_dir: &Path, project: &str, engine_running: bool) -> Option<String> {
    if engine_running {
        return None;
    }
    if !fs::metadata(unit_dir.join(LAND_ENGINE_UNIT_TEMPLATE)).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let unit = land_engine_unit_instance(project).ok()?;
    let stem = unit.strip_suffix(".service").unwrap_or(&unit);
    Some(format!("Landing engine: off. Start it: systemctl --user enable --now {stem}"))
}

fn unit_exec_start(text: &str) -> Option<String> {
    let mut exec = None;
    for line in logical_unit_lines(text) {
        if unit_directive(&line) == Some("ExecStart") {
            if let Some((_, rhs)) = line.split_once('=') {
                let val = rhs.trim();
                exec = (!val.is_empty()).then(|| val.to_owned());
            }
        }
    }
    exec
}

fn is_release_fleet_land_exec(exec: &str) -> bool {
    use std::path::Component;
    let Some(first) = exec.split_whitespace().next() else {
        return false;
    };
    let bin = first.trim_start_matches(['-', '@', ':', '+', '!']);
    if !bin.starts_with('/') {
        return false;
    }
    let mut normals = Vec::new();
    for comp in Path::new(bin).components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(part) => normals.push(part.to_string_lossy()),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => return false,
        }
    }
    let n = normals.len();
    n >= 4
        && matches!(normals[n - 4].as_ref(), "releases" | "releases-staging")
        && !normals[n - 3].is_empty()
        && normals[n - 2] == "bin"
        && normals[n - 1] == "fleet-land"
}

fn existing_foreign_land_engine_exec(path: &Path) -> Result<Option<String>, ReleaseError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
        Ok(meta) if !meta.file_type().is_file() => {
            let what = fs::read_link(path).map_or_else(
                |_| "<non-regular file>".to_owned(),
                |t| format!("symlink -> {}", t.display()),
            );
            Ok(Some(what))
        }
        Ok(_) => {
            let raw = read_regular(path)?;
            let text = String::from_utf8_lossy(&raw);
            let exec = unit_exec_start(&text);
            if exec.as_deref().is_some_and(is_release_fleet_land_exec) {
                Ok(None)
            } else {
                Ok(Some(exec.unwrap_or_else(|| "<none>".to_owned())))
            }
        }
    }
}

/// Render the shipped `land-engine@.service` unit template for a release folder.
/// The unit stays out of `fleet-*.service` (so `fleet-.service.d/` caps do not apply) and touches no running unit.
pub fn render_land_engine_unit(
    spec: &LandEngineUnitSpec,
    settings: &UnitsSettings,
) -> Result<String, ReleaseError> {
    reject_unit_control("working_directory", &spec.working_directory)?;
    reject_unit_control("exec_start", &spec.exec_start)?;
    reject_unit_control("slice", &spec.slice)?;
    reject_unit_control("memory_high", &spec.memory_high)?;
    if spec.working_directory.trim().is_empty() {
        return Err(ReleaseError::Usage("land-engine working_directory cannot be empty".to_owned()));
    }
    let exec = spec.exec_start.trim();
    if exec.is_empty()
        || !(exec.starts_with('/') || exec.starts_with("%h/"))
        || exec.contains("..")
        || exec.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(ReleaseError::Usage(format!("invalid land-engine exec_start {exec:?}")));
    }
    let slice = spec.slice.trim();
    if slice.is_empty() || !slice.ends_with(".slice") || slice.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(ReleaseError::ForbiddenSlice(spec.slice.clone()));
    }
    if spec.cpu_weight < settings.min_cpu_weight || spec.cpu_weight > settings.max_cpu_weight {
        return Err(ReleaseError::InvalidCpuWeight(spec.cpu_weight));
    }
    let mem = spec.memory_high.trim();
    if mem.is_empty() || mem.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(ReleaseError::Usage(format!("invalid land-engine MemoryHigh {:?}", spec.memory_high)));
    }
    let mut extra_env = String::new();
    for (k, v) in &spec.extra_env {
        if k.is_empty() || k.contains('=') || k.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(ReleaseError::Usage(format!("invalid unit Environment key {k:?}")));
        }
        reject_unit_control("extra_env", v)?;
        extra_env.push_str(&format!("Environment={k}={v}\n"));
    }
    let env_path = unit_path_env_line(&spec.path_input, settings)?;
    Ok(LAND_ENGINE_TEMPLATE_SRC
        .replace("@WORKING_DIRECTORY@", spec.working_directory.trim())
        .replace("@ENV_PATH@", &env_path)
        .replace("@EXTRA_ENV@", &extra_env)
        .replace("@FLEET_LAND_BIN@", exec)
        .replace("@RESTART_SEC@", &spec.restart_sec.to_string())
        .replace("@TIMEOUT_STOP_SEC@", &spec.timeout_stop_sec.to_string())
        .replace("@SLICE@", slice)
        .replace("@CPU_WEIGHT@", &spec.cpu_weight.to_string())
        .replace("@MEMORY_HIGH@", mem))
}

// ---------------------------------------------------------------------------
// restart-residents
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
            reasons.insert(unit.clone(), format!("past the batch limit of {} restart(s), not restarted", settings.resident_restart_batch_limit));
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

/// What every unit of estate `scope` starts with, for one family (`fleet` or `fab`). A scope holds no `--`
/// ([`validate_estate_scope`]), so the double dash ends it: a bed of scope `a` stops and deletes everything under its
/// prefix, and behind a single dash that took the units of scope `a-b` too.
fn scope_prefix(family: &str, scope: &str) -> String { format!("{family}-scope-{scope}--") }

/// Derive a release unit's systemd name from `scope` (`None` keeps canonical prod names).
pub fn scoped_unit_name(scope: Option<&str>, canonical: &str) -> Result<String, ReleaseError> {
    let (base, suffix) = split_unit_suffix(canonical.trim());
    let ok = !base.is_empty() && !base.contains('/') && !base.contains("..")
        && base.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'));
    if !ok { return Err(ReleaseError::Usage(format!("invalid unit name {canonical:?}"))); }
    let Some(slug) = validate_scope_opt(scope)? else { return Ok(format!("{base}{suffix}")); };
    if base.starts_with("fleet-scope-") || base.starts_with("fab-scope-") { return Err(ReleaseError::Usage(format!("unit name {canonical:?} is already scoped"))); }
    if let Some(rest) = base.strip_prefix("fleet-") { return Ok(format!("{}{rest}{suffix}", scope_prefix("fleet", &slug))); }
    if let Some(rest) = base.strip_prefix("fab-") { return Ok(format!("{}{rest}{suffix}", scope_prefix("fab", &slug))); }
    Ok(format!("{}{base}{suffix}", scope_prefix("fleet", &slug)))
}

/// Whether `unit` belongs to the given estate `scope` (never true for unscoped live units).
pub fn unit_belongs_to_scope(unit: &str, scope: &str) -> bool {
    !scope.is_empty() && ["fleet", "fab"].iter().any(|family| unit.starts_with(&scope_prefix(family, scope)))
}

/// Recover the canonical unit base name (without suffix) for `unit` under `scope`.
pub fn canonical_unit_base(unit: &str, scope: Option<&str>) -> String {
    let (base, _) = split_unit_suffix(unit);
    if let Some(slug) = scope.filter(|s| !s.is_empty()) {
        for family in ["fleet", "fab"] {
            if let Some(rest) = base.strip_prefix(&scope_prefix(family, slug)) { return format!("{family}-{rest}"); }
        }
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
pub struct ReleaseUnitPlan {
    pub scope: Option<String>,
    pub units: Vec<RenderedReleaseUnit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
}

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
// writes: ~/.config/systemd/user; asked fab release door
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
    let mut kept = Vec::new();
    if validated_scope.is_none() {
        let land_bin = release_dir.join(LAND_ENGINE_BIN_REL);
        match fs::symlink_metadata(&land_bin) {
            Ok(meta) if meta.file_type().is_file() => {
                let target = unit_dir.join(LAND_ENGINE_UNIT_TEMPLATE);
                if let Some(foreign_exec) = existing_foreign_land_engine_exec(&target)? {
                    kept.push(format!("kept: {}, starts {foreign_exec}", target.display()));
                } else {
                    let body = render_land_engine_unit(&LandEngineUnitSpec::for_release(&real_release), settings)?;
                    atomic_write_file(&target, body.as_bytes())?;
                    units.push(RenderedReleaseUnit {
                        canonical_base: "land-engine@".to_owned(),
                        unit_name: LAND_ENGINE_UNIT_TEMPLATE.to_owned(),
                        body,
                        restartable: false,
                    });
                }
            }
            Ok(_) => {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("{LAND_ENGINE_BIN_REL} is not a regular file: {}", land_bin.display()),
                )
                .into());
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(ReleaseUnitPlan { scope: validated_scope, units, kept })
}

/// A bed's units of both families: what it ties to its life, stops and removes.
fn bed_prefixes(scope: &str) -> [String; 2] { ["fleet", "fab"].map(|family| scope_prefix(family, scope)) }
fn bed_life_unit(scope: &str) -> String { format!("fleet-scope-{scope}.service") }

fn check_shell_safe_str(s: &str) -> Result<(), ReleaseError> {
    if s.contains(['$', '%', '\'', '\n', '\r', '\0']) {
        return Err(ReleaseError::Usage(format!("bed path holds forbidden shell/systemd-run character: {s:?}")));
    }
    Ok(())
}

// writes: ~/.config/systemd/user; asked fab release door
fn write_bed_life_dropin(unit_dir: &Path, scope: &str, unit: &str) -> Result<(), ReleaseError> {
    enforce_scope_guard(Some(scope), unit)?;
    let life = bed_life_unit(scope);
    let dropin = format!("# bed-leak-1206: this bed unit lives no longer than its bed run\n[Unit]\nBindsTo={life}\nAfter={life}\n");
    atomic_write_file(&unit_dir.join(format!("{unit}.d")).join(BED_LIFE_DROPIN), dropin.as_bytes())
}

fn tie_all_scoped_units(unit_dir: &Path, scope: &str) -> Result<(), ReleaseError> {
    let prefixes = bed_prefixes(scope);
    let rd = match fs::read_dir(unit_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in rd {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if prefixes.iter().any(|p| name.starts_with(p))
            && (name.ends_with(".service") || name.ends_with(".socket"))
            && entry.file_type()?.is_file()
        {
            write_bed_life_dropin(unit_dir, scope, &name)?;
        }
    }
    Ok(())
}

// writes: ~/.config/systemd/user; asked fab release door
fn remove_path_any(path: &Path) {
    let _ = crate::door::unseal_tree_for_removal(path);
    if path.is_symlink() || path.is_file() { let _ = fs::remove_file(path); } else { let _ = fs::remove_dir_all(path); }
}

fn remove_bed_scope_files(unit_dir: &Path, scope: &str, cleanup_paths: &[PathBuf]) {
    let prefixes = bed_prefixes(scope);
    let own = |name: &str| prefixes.iter().any(|p| name.starts_with(p));
    if let Ok(rd) = fs::read_dir(unit_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if own(&name) { remove_path_any(&entry.path()); }
            else if name.ends_with(".wants") && entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                if let Ok(wrd) = fs::read_dir(entry.path()) {
                    for w in wrd.flatten() {
                        if own(&w.file_name().to_string_lossy()) { remove_path_any(&w.path()); }
                    }
                }
            }
        }
    }
    for p in cleanup_paths { remove_path_any(p); }
}

fn bed_life_script(scope: &str, pid: u32, unit_dir: &Path, cleanup_paths: &[PathBuf], ctl: &Path) -> Result<String, ReleaseError> {
    let ([fleet, fab], udir, ctl_s) = (bed_prefixes(scope), unit_dir.display().to_string(), ctl.display().to_string());
    check_shell_safe_str(&udir)?; check_shell_safe_str(&ctl_s)?;
    let mut rm_parts = Vec::with_capacity(cleanup_paths.len() + 2);
    for p in cleanup_paths {
        let ps = p.display().to_string(); check_shell_safe_str(&ps)?;
        rm_parts.push(format!("'{ps}'"));
    }
    for prefix in [&fleet, &fab] {
        rm_parts.push(format!("'{udir}/{prefix}'*"));
        rm_parts.push(format!("'{udir}'/*.wants/'{prefix}'*"));
    }
    Ok(format!(
        "tail --pid={pid} -f /dev/null; '{ctl_s}' --user stop '{fleet}*.socket' '{fab}*.socket'; '{ctl_s}' --user stop '{fleet}*' '{fab}*'; '{ctl_s}' --user reset-failed '{fleet}*' '{fab}*'; rm -rf -- {}; '{ctl_s}' --user daemon-reload",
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
        let prefixes = bed_prefixes(&slug);
        let [fleet, fab] = prefixes.each_ref().map(|p| format!("{p}*"));
        let (ok, out) = self.run_ctl(&["--user", "list-units", "--all", "--plain", "--no-legend", "--full", &fleet, &fab])?;
        let mut names: Vec<String> = if ok {
            out.lines().filter_map(|l| l.split_whitespace().next()).filter(|u| prefixes.iter().any(|p| u.starts_with(p))).map(str::to_owned).collect()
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

    fn manifest_path(&self) -> PathBuf { self.unit_dir.join(format!("{}life.manifest", scope_prefix("fleet", &self.scope))) }

    // writes: fleet's own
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
    // writes: fleet's own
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
            let (ms, udir, [fleet, fab]) = (manifest.display().to_string(), self.unit_dir.display().to_string(), bed_prefixes(&self.scope));
            check_shell_safe_str(&ms)?; check_shell_safe_str(&udir)?;
            let script = format!(
                "tail --pid={} -f /dev/null; if [ -f '{ms}' ]; then \
                 while IFS=: read -r k v; do [ \"$k\" = sock ] && rm -f -- \"$v\"; done < '{ms}'; \
                 while IFS=: read -r k v; do [ \"$k\" = pid ] && kill -9 \"$v\" 2>/dev/null; done < '{ms}'; \
                 while IFS=: read -r k v; do [ \"$k\" = path ] && {{ chmod -R u+w -- \"$v\" 2>/dev/null; rm -rf -- \"$v\"; }}; done < '{ms}'; fi; \
                 rm -rf -- '{udir}/{fleet}'* '{udir}'/*.wants/'{fleet}'* '{udir}/{fab}'* '{udir}'/*.wants/'{fab}'*",
                std::process::id()
            );
            let watcher = Command::new("/bin/sh").args(["-c", &script]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
            self.life_watcher = Some(watcher);
        }
        Ok(())
    }

    // writes: fleet's own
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
        let unit = "fleet-scope-bed-a13--svc.service";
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
        let unit = "fleet-scope-bed-a13--svc.service";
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
            format!("#!/bin/sh\nsleep 600 &\necho $! > '{}'\nwait\n", grand_file.display()), // outlasts testwait::HANG
        )
        .unwrap();
        std::fs::set_permissions(&unit_sh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let unit_name = "fleet-scope-bed-a13--svc.service";
        std::fs::write(
            units_dir.join(unit_name),
            format!("[Service]\nExecStart=/bin/sh {}\n", unit_sh.display()),
        )
        .unwrap();

        let mut bed = StagingBedRunner::new(&units_dir, "bed-a13", 100).unwrap();
        let res = bed.restart_unit(unit_name).unwrap();
        assert!(res.ok, "unit failed to start: {res:?}");

        let grand_pid = crate::testwait::until("the grandchild's pid file", || {
            std::fs::read_to_string(&grand_file).ok()?.trim().parse::<u32>().ok()
        });

        drop(bed);

        let _ = crate::testwait::seen(|| proc_has_exited(proc_state(grand_pid)));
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

        let unit_name = "fleet-scope-bed-term--svc.service";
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
        let victim = outside.join("fleet-scope-bed-fo7--keep.service");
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

#[cfg(test)]
mod land_engine_unit_tests {
    use super::*;

    /// danger: release: a broken land-engine@.service template ships a unit pointing at a missing binary or wrong slice/limits
    #[test]
    fn render_land_engine_unit_renders_release_bin_and_settings_from_template() {
        let settings = UnitsSettings::default();
        let release = Path::new("/opt/fleet/releases/live");
        let mut spec = LandEngineUnitSpec::for_release(release);
        spec.path_input = UnitPathInput {
            home: Some("/srv/user".to_owned()),
            passwd_home: None,
            install_path: Some("/opt/fleet/releases/live/entry-points".to_owned()),
            extra_dirs: vec!["/opt/fleet/releases/live/bin".to_owned()],
        };
        let rendered = render_land_engine_unit(&spec, &settings).expect("render land-engine template");
        assert!(rendered.contains("Description=landing engine for %i\n"), "{rendered}");
        assert!(rendered.contains("StartLimitIntervalSec=0\n"), "{rendered}");
        assert!(rendered.contains("WorkingDirectory=/opt/fleet/releases/live\n"), "{rendered}");
        assert!(
            rendered.contains("Environment=PATH=/opt/fleet/releases/live/entry-points:/opt/fleet/releases/live/bin:/srv/user/.local/bin:/srv/user/.cargo/bin:/usr/local/bin:/usr/bin:/bin\n"),
            "{rendered}"
        );
        assert!(rendered.contains("UnsetEnvironment=GIT_CONFIG_GLOBAL\n"), "{rendered}");
        assert!(rendered.contains("EnvironmentFile=-%h/.config/land-engine/%i.env\n"), "{rendered}");
        assert!(rendered.contains("ExecStart=/opt/fleet/releases/live/bin/fleet-land run %i\n"), "{rendered}");
        assert!(rendered.contains("Restart=always\nRestartSec=5\n"), "{rendered}");
        assert!(rendered.contains("KillMode=control-group\nTimeoutStopSec=60\n"), "{rendered}");
        assert!(rendered.contains("Slice=app.slice\nCPUWeight=500\nMemoryHigh=8G\n"), "{rendered}");
        assert!(rendered.contains("WantedBy=default.target\n"), "{rendered}");
        for placeholder in [
            "@WORKING_DIRECTORY@",
            "@ENV_PATH@",
            "@EXTRA_ENV@",
            "@FLEET_LAND_BIN@",
            "@RESTART_SEC@",
            "@TIMEOUT_STOP_SEC@",
            "@SLICE@",
            "@CPU_WEIGHT@",
            "@MEMORY_HIGH@",
        ] {
            assert!(!rendered.contains(placeholder), "unreplaced {placeholder}:\n{rendered}");
        }

        // Optional extra_env lines appear cleanly before UnsetEnvironment.
        spec.extra_env.insert("FLEET_HOME".to_owned(), "%h/.fleet".to_owned());
        let with_env = render_land_engine_unit(&spec, &settings).expect("render with extra_env");
        assert!(
            with_env.contains("Environment=FLEET_HOME=%h/.fleet\nUnsetEnvironment=GIT_CONFIG_GLOBAL\n"),
            "{with_env}"
        );

        // Unscoped install_release_units writes land-engine@.service (restartable: false) when bin/fleet-land is present.
        let dir = std::env::temp_dir().join(format!("land-engine-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rel = dir.join("rel");
        let udir = dir.join("units");
        fs::create_dir_all(rel.join("bin")).unwrap();
        fs::write(rel.join(LAND_ENGINE_BIN_REL), b"#!/bin/sh\n").unwrap();
        let plan = install_release_units(&rel, &udir, None, &settings).expect("install unscoped with fleet-land");
        let tmpl = plan.units.iter().find(|u| u.unit_name == LAND_ENGINE_UNIT_TEMPLATE).expect("land-engine template");
        assert!(!tmpl.restartable, "template unit must never be restarted by release unit gate");
        assert!(tmpl.body.contains("bin/fleet-land run %i\n"), "{}", tmpl.body);
        assert_eq!(fs::read_to_string(udir.join(LAND_ENGINE_UNIT_TEMPLATE)).unwrap(), tmpl.body);
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: refusal: invalid exec_start, slice, cpu_weight, env, or project name must be refused fail-closed before writing a unit
    #[test]
    fn render_land_engine_unit_and_instance_name_reject_invalid_inputs() {
        let settings = UnitsSettings::default();
        let base = LandEngineUnitSpec::for_release(Path::new("/opt/fleet/live"));

        let mut bad_exec = base.clone();
        bad_exec.exec_start = "bin/fleet-land".to_owned();
        assert!(render_land_engine_unit(&bad_exec, &settings).is_err());

        let mut bad_exec_nl = base.clone();
        bad_exec_nl.exec_start = "/opt/fleet/bin/fleet-land\nExecStartPost=/bin/true".to_owned();
        assert!(render_land_engine_unit(&bad_exec_nl, &settings).is_err());

        let mut bad_weight = base.clone();
        bad_weight.cpu_weight = 0;
        assert!(matches!(render_land_engine_unit(&bad_weight, &settings), Err(ReleaseError::InvalidCpuWeight(0))));

        let mut bad_slice = base.clone();
        bad_slice.slice = "not-a-slice".to_owned();
        assert!(matches!(render_land_engine_unit(&bad_slice, &settings), Err(ReleaseError::ForbiddenSlice(_))));

        let mut bad_env = base.clone();
        bad_env.extra_env.insert("BAD=KEY".to_owned(), "1".to_owned());
        assert!(render_land_engine_unit(&bad_env, &settings).is_err());

        assert_eq!(land_engine_unit_instance("shop").unwrap(), "land-engine@shop.service");
        assert_eq!(land_engine_unit_instance("demo-app").unwrap(), "land-engine@demo-app.service");
        for bad in ["", " ", "-flag", "a/b", "a@b", "a..b", "a b", "a\nb"] {
            assert!(land_engine_unit_instance(bad).is_err(), "expected refusal for {bad:?}");
        }
    }

    /// danger: release: overwriting a hand-managed land-engine@.service would switch live projects to an unchosen binary
    #[test]
    fn install_release_units_keeps_foreign_land_engine_template_and_updates_release_owned() {
        let settings = UnitsSettings::default();
        let dir = std::env::temp_dir().join(format!("land-engine-keep-foreign-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rel1 = dir.join("releases/rel1");
        let rel2 = dir.join("releases/rel2");
        let udir = dir.join("units-foreign");
        for rel in [&rel1, &rel2] {
            fs::create_dir_all(rel.join("bin")).unwrap();
            fs::write(rel.join(LAND_ENGINE_BIN_REL), b"#!/bin/sh\n").unwrap();
        }
        fs::create_dir_all(&udir).unwrap();
        let foreign_exec = "/home/op/land-dry/current/bin/fleet-land run %i";
        let foreign_body = format!(
            "# hand-owned unit\n[Unit]\nDescription=custom engine for %i\n\n[Service]\nExecStart={foreign_exec}\n"
        );
        let target = udir.join(LAND_ENGINE_UNIT_TEMPLATE);
        fs::write(&target, &foreign_body).unwrap();

        let plan = install_release_units(&rel1, &udir, None, &settings).expect("install with foreign unit");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            foreign_body,
            "foreign land-engine@.service must remain byte-for-byte untouched"
        );
        assert!(
            !plan.units.iter().any(|u| u.unit_name == LAND_ENGINE_UNIT_TEMPLATE),
            "kept foreign template must not be listed as installed"
        );
        let plan_json = serde_json::to_value(&plan).unwrap();
        let want_kept = format!("kept: {}, starts {foreign_exec}", target.display());
        let kept_list: Vec<&str> = plan_json["kept"]
            .as_array()
            .map(|a| a.iter().filter_map(serde_json::Value::as_str).collect())
            .unwrap_or_default();
        assert!(
            kept_list.contains(&want_kept.as_str()),
            "plan must record {want_kept:?}, got {plan_json}"
        );

        // Positive control: a release-owned land-engine@.service IS updated when a newer release installs.
        let udir_rel = dir.join("units-release");
        let p1 = install_release_units(&rel1, &udir_rel, None, &settings).expect("first release install");
        assert!(p1.units.iter().any(|u| u.unit_name == LAND_ENGINE_UNIT_TEMPLATE));
        assert!(fs::read_to_string(udir_rel.join(LAND_ENGINE_UNIT_TEMPLATE)).unwrap().contains("releases/rel1/bin/fleet-land run %i"));
        let p2 = install_release_units(&rel2, &udir_rel, None, &settings).expect("second release install");
        assert!(p2.units.iter().any(|u| u.unit_name == LAND_ENGINE_UNIT_TEMPLATE));
        let body2 = fs::read_to_string(udir_rel.join(LAND_ENGINE_UNIT_TEMPLATE)).unwrap();
        assert!(body2.contains("releases/rel2/bin/fleet-land run %i"), "release-owned unit must update:\n{body2}");
        let _ = fs::remove_dir_all(&dir);
    }
}
