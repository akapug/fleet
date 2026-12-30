
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use fleetd_infra::install_kind::InstallKind;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use crate::doctor::{Check, FAULT, NA, OK, UNKNOWN};
use crate::doctor_store::load_store_entries;

const MIB: u64 = 1 << 20;

/// The user manager's unit census and the states a unit counts as running in: one reader in `fleetd_infra::unit_census`,
/// which the seat-exemption review (`fleetd_seats::exemptions`) reads too.
pub use fleetd_infra::unit_census::{user_units, Units, LIVE_UNIT, NO_USER_MANAGER};

#[derive(Debug, Clone)]
pub struct EstateContext {
    pub fleet_global: PathBuf,
    pub estate_dir: PathBuf,
    pub release_root: Option<PathBuf>,
    pub bin_dir: Option<PathBuf>,
    pub chat_dir: Option<PathBuf>,
    pub durable_dir: PathBuf,
    pub artifacts_dir: Option<PathBuf>,
    /// The release follower's state (`release.follow.estate_root`): when the release last flipped.
    pub follower_state: PathBuf,
    pub mounts_path: PathBuf,
    /// Duty 5's `fleet q sources` lines, when the kernel is bound in this process.
    pub sources_lines: Option<Vec<String>>,
    pub units: Units,
    pub pause_registry: PathBuf,
    pub unanswered_window_s: f64,
    pub unanswered_tail_bytes: u64,
}

const UNANSWERED_WINDOW_S: f64 = 900.0;
const UNANSWERED_TAIL_BYTES: u64 = 1_048_576;

impl EstateContext {
    pub fn new(fleet_global: &Path, state_root: &Path, chat_dir: &Path, settings: &crate::settings::Settings) -> Self {
        let bin_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".local/bin"));
        let artifact_root = settings.text("seats.artifact_root");
        Self {
            durable_dir: state_root.join("chat-durable"),
            artifacts_dir: (!artifact_root.is_empty()).then(|| fleet_global.join(artifact_root)),
            follower_state: follower_state(fleet_global),
            pause_registry: fleet_global.join(".state").join("pauses.jsonl"),
            fleet_global: fleet_global.to_path_buf(),
            estate_dir: state_root.to_path_buf(),
            release_root: release_tree(),
            bin_dir,
            chat_dir: Some(chat_dir.to_path_buf()),
            mounts_path: PathBuf::from("/proc/self/mounts"),
            sources_lines: None,
            units: user_units(),
            unanswered_window_s: UNANSWERED_WINDOW_S,
            unanswered_tail_bytes: UNANSWERED_TAIL_BYTES,
        }
    }

    /// Which kind of install the estate checks judge. A release-door timer the user manager still knows, in any state, is
    /// a deployed host's mark too: one whose pointers were lost keeps its faults.
    pub fn install_kind(&self) -> InstallKind {
        let known = |units: &BTreeMap<String, (String, String, String)>| {
            rendered_timers(self.release_root.as_deref()).iter().any(|unit| units.contains_key(unit))
        };
        if self.units.as_ref().is_ok_and(known) { return InstallKind::Deployed; }
        InstallKind::of(self.artifacts_dir.as_deref())
    }
}

/// Every timer unit the release's routes.json has the release door render, in its order.
fn rendered_timers(release: Option<&Path>) -> Vec<String> {
    let routes = release_json(release, &["routes.json"]);
    let rows = routes.get("timers").and_then(Value::as_object);
    rows.into_iter().flatten().map(|(name, row)| format!("{}.timer", row.get("unit").and_then(Value::as_str).unwrap_or(name))).collect()
}

/// The release follower's state file, in the estate the fleet's settings name (the host override over the shipped catalog).
fn follower_state(fleet_global: &Path) -> PathBuf {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let named = Product::fleet(fleet_global, None, Catalog::shipped_fleet_arc()).lookup("release.follow.estate_root", None);
    let raw = named.and_then(|(v, _)| v.as_str().map(str::to_owned)).unwrap_or_default();
    let home = std::env::var("HOME").ok();
    fleetd_infra::fabhome::absolute(&raw.replace("{global}", &fleet_global.to_string_lossy()), home.as_deref(), None)
        .join(fleetd_infra::release_flips::STATE)
}

pub(crate) fn release_tree() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    Some(if dir.file_name().is_some_and(|n| n == "bin") { dir.parent()?.to_path_buf() } else { dir.to_path_buf() })
}

fn paused(path: &Path, now_s: f64) -> Option<BTreeSet<String>> {
    let raw = match open_regular(path).and_then(|f| read_bounded(f, 4 * MIB)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(BTreeSet::new()),
        Err(_) => return None,
    };
    let mut open: BTreeMap<String, f64> = BTreeMap::new();
    for row in json_rows(&raw) {
        let key = pause_key(row.get("item").and_then(Value::as_str).unwrap_or(""));
        if key.is_empty() {
            continue;
        }
        match row.get("op").and_then(Value::as_str) {
            Some("resume") => {
                open.remove(&key);
            }
            Some("add") => {
                let due = match row.get("due") {
                    Some(Value::Number(n)) => n.as_f64(),
                    Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s.trim()).map(UtcTimestamp::as_unix_f64),
                    _ => None,
                };
                if let Some(due) = due {
                    open.insert(key, due);
                }
            }
            _ => {}
        }
    }
    Some(open.into_iter().filter(|(_, due)| *due > now_s).map(|(k, _)| k).collect())
}

fn pause_key(item: &str) -> String {
    let item = item.trim();
    item.strip_suffix(".timer").unwrap_or(item).to_string()
}

fn release_json(release: Option<&Path>, parts: &[&str]) -> Map<String, Value> {
    let Some(mut path) = release.map(Path::to_path_buf) else { return Map::new() };
    for p in parts {
        path.push(p);
    }
    open_regular(&path)
        .and_then(|f| read_bounded(f, 4 * MIB))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub(crate) use fleetd_infra::unit_census::io_class;

fn open_regular(path: &Path) -> io::Result<File> {
    let file = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn read_bounded(file: File, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::other("read exceeds the estate check's bound"));
    }
    Ok(bytes)
}

fn read_tail(path: &Path, max: u64, complete: bool) -> io::Result<Vec<u8>> {
    let mut file = open_regular(path)?;
    let size = file.metadata()?.len();
    if size > max {
        file.seek(SeekFrom::Start(size - max))?;
    }
    let mut raw = Vec::new();
    file.take(max).read_to_end(&mut raw)?;
    if size > max {
        let cut = raw
            .iter()
            .position(|b| *b == b'\n')
            .map_or(raw.len(), |p| p + 1);
        raw.drain(..cut);
    }
    if complete {
        raw.truncate(raw.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1));
    }
    Ok(raw)
}

fn json_rows(raw: &[u8]) -> Vec<Map<String, Value>> {
    raw.split(|b| matches!(b, b'\n' | b'\r'))
        .filter_map(|line| std::str::from_utf8(line).ok())
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .filter_map(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .collect()
}

pub fn check_estate(ctx: &EstateContext, now_s: f64) -> Vec<Check> {
    let mut out = vec![
        check_launcher(ctx.release_root.as_deref(), ctx.bin_dir.as_deref()),
        check_sources(ctx.sources_lines.as_deref()),
        check_timers(ctx, now_s),
        check_dropped(ctx),
        check_failed(ctx, now_s),
        check_project_registry(&ctx.fleet_global),
    ];
    check_roster(
        &mut out,
        ctx.chat_dir.as_deref(),
        &ctx.estate_dir,
        &ctx.durable_dir,
        &ctx.mounts_path,
    );
    out.push(check_front_service(ctx));
    out.push(check_front_release(
        ctx.release_root.as_deref(),
        ctx.artifacts_dir.as_deref(),
        ctx.install_kind(),
    ));
    out.push(check_unanswered(
        &ctx.estate_dir,
        &ctx.follower_state,
        now_s,
        ctx.unanswered_window_s,
        ctx.unanswered_tail_bytes.min(64 * MIB),
    ));
    out.push(check_sensors(&ctx.fleet_global, now_s));
    out.push(crate::doctor::unread_settings_check(&ctx.fleet_global));
    crate::doctor::guard_check_names(out)
}

#[derive(Debug, Clone)]
pub struct Computer<'a> {
    /// `std::env::consts::OS`: "linux", "macos", ...
    pub os: &'a str,
    /// `/proc/version`'s text; empty where it does not read.
    pub proc_version: &'a str,
    /// `/.dockerenv` or `/run/.containerenv` exists: this is a container.
    pub container: bool,
    /// The server's login service is set up: see [`starts_at_login`].
    pub service_enabled: bool,
    /// `/var/lib/systemd/linger/<user>` exists: the user manager runs at boot, so a unit comes back.
    pub linger: bool,
}

/// Owned form of [`Computer`], so [`read_computer`] can hand back a `Computer` that borrows from it.
#[derive(Debug, Default)]
pub struct ComputerOwned {
    pub os: &'static str,
    pub proc_version: String,
    pub container: bool,
    pub service_enabled: bool,
    pub linger: bool,
}

impl ComputerOwned {
    /// The borrowed [`Computer`] view of the owned facts.
    pub fn computer(&self) -> Computer<'_> {
        Computer {
            os: self.os,
            proc_version: &self.proc_version,
            container: self.container,
            service_enabled: self.service_enabled,
            linger: self.linger,
        }
    }
}

/// The name `fleet doctor` prints the line under; it is news, never a fault.
const COMPUTER_NAME: &str = "this computer";

/// The `fleet doctor` line: what kind of computer this is, and whether Fleet starts again after a restart there. Always
/// OK — it tells, it finds no fault, and a fresh install still exits 0. "yes" needs the service and, on Linux/WSL,
/// linger; a Mac needs the plist only; a container answers "unknown". A "no" names the one missing thing.
pub fn check_computer(computer: &Computer) -> Check {
    let lowered = computer.proc_version.to_ascii_lowercase();
    let kind = if computer.container {
        "container"
    } else if computer.os == "macos" {
        "Mac"
    } else if lowered.contains("microsoft") || lowered.contains("wsl") {
        "Windows with WSL"
    } else if computer.os == "linux" {
        "Linux"
    } else {
        computer.os
    };
    let back: String = if computer.container {
        "unknown".to_string()
    } else if computer.os == "macos" {
        if computer.service_enabled { "yes".to_string() } else { "no, because the login service is not set up (sh install --service)".to_string() }
    } else {
        let why = if !computer.service_enabled {
            Some("the login service is not set up (sh install --service)")
        } else if !computer.linger {
            Some("linger is not enabled (loginctl enable-linger)")
        } else {
            None
        };
        match why {
            None => "yes".to_string(),
            Some(why) => format!("no, because {why}"),
        }
    };
    Check::say(COMPUTER_NAME, OK, format!("{kind}. Fleet starts again after a restart: {back}"))
}

/// Whether the server's login service is set up to start: on Linux its unit is linked into `default.target.wants`
/// (what `systemctl --user enable` does), on a Mac its plist is in `~/Library/LaunchAgents`. Any `fleet-fleetd*` name
/// counts: the installer's, and a release door's.
pub fn starts_at_login(os: &str, home: &Path, config: &Path) -> bool {
    let (dir, end) = match os {
        "macos" => (home.join("Library/LaunchAgents"), ".plist"),
        _ => (config.join("systemd/user/default.target.wants"), ".service"),
    };
    if !dir.is_absolute() {
        return false;
    }
    // fail-open-allow: a folder that does not read holds no service this line could name; it then says "not set up".
    let Ok(entries) = fs::read_dir(dir) else { return false };
    entries.flatten().any(|e| {
        e.file_name().to_str().is_some_and(|n| n.starts_with("fleet-fleetd") && n.ends_with(end))
            && fs::metadata(e.path()).is_ok_and(|m| m.is_file())
    })
}

/// Resolve `(home, config)` for [`starts_at_login`]: ignores empty or relative `HOME` / `XDG_CONFIG_HOME`, falling
/// back to the account's passwd home when `HOME` is empty or relative so empty env never resolves against CWD.
pub fn login_service_paths(
    home_env: Option<&std::ffi::OsStr>,
    xdg_config_env: Option<&std::ffi::OsStr>,
    passwd_home: Option<&Path>,
) -> (PathBuf, PathBuf) {
    let home = home_env
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| passwd_home.filter(|p| p.is_absolute()).map(Path::to_path_buf))
        .unwrap_or_default();
    let config = xdg_config_env
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.is_absolute().then(|| home.join(".config")))
        .unwrap_or_default();
    (home, config)
}

fn valid_username(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

/// Whether systemd user linger is enabled in `linger_dir` (normally `/var/lib/systemd/linger`): prefers the
/// effective account login over `$USER`, rejects empty/path-like usernames, and requires a real linger directory
/// holding a regular (non-symlink) marker file named for that user.
pub fn linger_enabled_in(linger_dir: &Path, login: Option<&str>, env_user: Option<&str>) -> bool {
    let Some(user) = login.filter(|u| valid_username(u)).or_else(|| env_user.filter(|u| valid_username(u))) else {
        return false;
    };
    // fail-open-allow: a missing or non-directory linger root holds no linger marker, so linger is off.
    let Ok(dir_meta) = fs::symlink_metadata(linger_dir) else {
        return false;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return false;
    }
    let marker = linger_dir.join(user);
    // fail-open-allow: an absent or non-regular linger marker means linger is not enabled for this user.
    fs::symlink_metadata(&marker).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
}

/// Read the five facts off this host: file reads and env lookups, no process.
pub fn read_computer() -> ComputerOwned {
    let mut out = ComputerOwned::default();
    out.os = std::env::consts::OS;
    // fail-open-allow: /proc/version is news for this line; an unread kernel version leaves it empty, which is the honest answer.
    out.proc_version = fs::read_to_string("/proc/version").unwrap_or_default();
    out.container = Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
    let home_env = std::env::var_os("HOME");
    let xdg_env = std::env::var_os("XDG_CONFIG_HOME");
    let passwd_home = home_env.as_deref().is_none_or(|v| !Path::new(v).is_absolute()).then(fleetd_infra::account::own_home).flatten();
    let (home, config) = login_service_paths(home_env.as_deref(), xdg_env.as_deref(), passwd_home.as_deref());
    out.service_enabled = starts_at_login(out.os, &home, &config);
    let login = fleetd_infra::account::login(fleetd_infra::fs::current_uid()).ok().flatten();
    let env_user = std::env::var("USER").ok();
    out.linger = linger_enabled_in(Path::new("/var/lib/systemd/linger"), login.as_deref(), env_user.as_deref());
    out
}

/// A check over the unit census that has none: n/a where no user manager runs, UNKNOWN where one did not answer.
fn units_unread(name: &str, why: &str) -> Check {
    if why != NO_USER_MANAGER {
        return Check::say(name, UNKNOWN, why);
    }
    // On macOS the `--service` install writes LaunchAgents, which this systemd census does not read: still n/a,
    // but the line says so rather than leaving a Mac reader to wonder where its agents went.
    #[cfg(target_os = "macos")]
    let why = "no systemd user manager runs here; the macOS login services are LaunchAgents this census does not read";
    Check::say(name, NA, why)
}

fn check_launcher(release: Option<&Path>, bin: Option<&Path>) -> Check {
    const NAME: &str = "claude launcher";
    const REMEDY: &str = "`fab release door status` checks the installed release and launcher";
    let Some(bin) = bin else {
        return Check::unknown(NAME, "this resident's home directory is not bound");
    };
    let installed = bin.join("claude");
    let shown = installed.display();
    let got = match open_regular(&installed).and_then(|f| read_bounded(f, MIB)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let has_shim = release.is_some_and(|r| open_regular(&r.join("fleetd/seats/claude_shim.sh")).is_ok());
            return if has_shim {
                Check::unknown(NAME, format!("{shown} is not installed: the release door's host-file install puts it there (`fab release door status`)"))
            } else {
                Check::say(NAME, NA, format!("{shown} is not installed (no managed claude shim is bundled in this release)"))
            };
        }
        Err(e) => return Check::unknown(NAME, format!("{shown} does not read ({})", io_class(&e))),
    };
    let Some(release) = release else {
        return Check::unknown(NAME, "the release's shim does not read (FileNotFoundError)");
    };
    match open_regular(&release.join("fleetd/seats/claude_shim.sh")).and_then(|f| read_bounded(f, MIB)) {
        Ok(want) if want == got => Check::say(NAME, OK, format!("{shown} is the release's shim")),
        Ok(_) => Check::new(
            NAME,
            FAULT,
            format!("{shown} differs from the release's fleetd/seats/claude_shim.sh"),
            REMEDY,
            None,
        ),
        Err(e) => Check::unknown(NAME, format!("the release's shim does not read ({})", io_class(&e))),
    }
}

fn check_timers(ctx: &EstateContext, now_s: f64) -> Check {
    const NAME: &str = "rendered timers";
    let units = match &ctx.units {
        Ok(units) => units,
        Err(why) => return units_unread(NAME, why),
    };
    let rows = rendered_timers(ctx.release_root.as_deref());
    if ctx.install_kind() == InstallKind::Local {
        return Check::say(NAME, OK, format!("none on a local install: a release door renders the {} on a host it deploys", rows.len()));
    }
    let paused = paused(&ctx.pause_registry, now_s).unwrap_or_default();
    let mut off = Vec::new();
    for unit in &rows {
        let active = units.get(unit).map_or("inactive", |u| u.1.as_str());
        if !LIVE_UNIT.contains(&active) && !paused.contains(&pause_key(unit)) {
            off.push(format!("{unit} {}", units.get(unit).map_or("not loaded", |u| u.1.as_str())));
        }
    }
    if off.is_empty() {
        return Check::say(NAME, OK, format!("{} active or paused", rows.len()));
    }
    Check::new(
        NAME,
        FAULT,
        format!("{} of {} not active: {}", off.len(), rows.len(), off[..off.len().min(8)].join(", ")),
        "a production deploy renders and enables them (`fab release door status`); `fleet pause add` if meant",
        None,
    )
}

pub(crate) fn check_dropped_units(units: &Units, release_root: Option<&Path>) -> Check {
    const NAME: &str = "dropped units";
    let units = match units {
        Ok(units) => units,
        Err(why) => return units_unread(NAME, why),
    };
    let rows = release_json(release_root, &["scripts", "unit_duties.json"])
        .get("units")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut live = Vec::new();
    for (base, row) in &rows {
        if row.get("owner").and_then(Value::as_str) != Some("DROPPED") {
            continue;
        }
        for kind in row.get("kinds").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            let unit = format!("{base}.{kind}");
            if units.get(&unit).is_some_and(|u| LIVE_UNIT.contains(&u.1.as_str())) {
                live.push(unit);
            }
        }
    }
    if live.is_empty() {
        return Check::say(NAME, OK, "none of the duty table's dropped units runs");
    }
    Check::new(
        NAME,
        FAULT,
        format!("{} unit(s) the duty table retires are running: {}", live.len(), live[..live.len().min(8)].join(", ")),
        "a production deploy turns each off (`fab release door status`); `systemctl --user list-units` lists them",
        None,
    )
}

fn check_dropped(ctx: &EstateContext) -> Check {
    check_dropped_units(&ctx.units, ctx.release_root.as_deref())
}

fn check_failed(ctx: &EstateContext, now_s: f64) -> Check {
    const NAME: &str = "failed units";
    let units = match &ctx.units {
        Ok(units) => units,
        Err(why) => return units_unread(NAME, why),
    };
    let paused = paused(&ctx.pause_registry, now_s);
    let bad: Vec<&String> = units
        .iter()
        .filter(|(unit, u)| u.1 == "failed" && paused.as_ref().is_none_or(|p| !p.contains(&pause_key(unit))))
        .map(|(unit, _)| unit)
        .collect();
    if bad.is_empty() {
        return Check::say(NAME, OK, "no user unit failed");
    }
    let shown: Vec<&str> = bad.iter().take(8).map(|u| u.as_str()).collect();
    Check::new(
        NAME,
        FAULT,
        format!(
            "{} failed: {}{}",
            bad.len(),
            shown.join(", "),
            if paused.is_some() { "" } else { " (the pause registry did not read)" }
        ),
        "`systemctl --user status <unit>` says why; `fleet pause add` if one is meant to be down",
        None,
    )
}

fn check_front_service(ctx: &EstateContext) -> Check {
    const NAME: &str = "front service";
    let units = match &ctx.units {
        Ok(units) => units,
        Err(why) => return units_unread(NAME, why),
    };
    let routes = release_json(ctx.release_root.as_deref(), &["routes.json"]);
    let Some(service) = routes
        .get("services")
        .and_then(|s| s.get("fleetd"))
        .and_then(|s| s.get("unit"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Check::unknown(NAME, "routes.json names no fleetd service unit");
    };
    if ctx.install_kind() == InstallKind::Local {
        return Check::say(NAME, OK, format!("this fleetd answers; a local install does not run it as {service}.service"));
    }
    let state = units.get(&format!("{service}.service")).map_or("not loaded", |u| u.1.as_str());
    Check::new(
        NAME,
        if LIVE_UNIT.contains(&state) { OK } else { FAULT },
        format!("{service}.service {state}"),
        "the release door starts it (`fab release door status`)",
        None,
    )
}

/// The setting naming the core units the hub guard refuses ptrace/attach against (rules/hub_cost.ts).
pub const PTRACE_UNITS_KEY: &str = "hub_cost.ptrace_protected_units";

/// `hub_cost.ptrace_protected_units` as the fleet's settings name it (the shipped catalog under the host override, the
/// table the hooks read), or none when it does not read as a list of words.
pub fn ptrace_protected_units(fleet_global: &Path) -> Vec<String> {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    Product::fleet(fleet_global, None, Catalog::shipped_fleet_arc())
        .lookup(PTRACE_UNITS_KEY, None)
        .and_then(|(v, _)| serde_json::from_str::<Value>(&fleetd_infra::pyjson::dumps(&v)).ok())
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()))
        .unwrap_or_default()
}

/// A protected unit name nothing runs under is stale: the guard's name half protects nothing there.
///
/// Stale reads UNKNOWN only where NOTHING has been made yet: on a fresh install the release door has rendered none
/// of this estate's units, so no name here RUNS and the list is not made rather than broken. A local install runs
/// at most two of the shipped names, so the rest are not stale there: nobody on it listed them.
pub fn check_ptrace_names(names: &[String], units: &Units, kind: InstallKind) -> Check {
    const NAME: &str = "ptrace guard names";
    let units = match units {
        Ok(units) => units,
        Err(why) => return units_unread(NAME, why),
    };
    if names.is_empty() {
        return Check::say(NAME, OK, format!("{PTRACE_UNITS_KEY} is empty: the hub's ptrace guard is off"));
    }
    let stale: Vec<&str> = names
        .iter()
        .filter(|name| {
            let unit = if name.ends_with(".service") { (*name).clone() } else { format!("{name}.service") };
            units.get(&unit).is_none_or(|u| !LIVE_UNIT.contains(&u.1.as_str()))
        })
        .map(String::as_str)
        .collect();
    let running = names.len() - stale.len();
    if running == 0 {
        if kind == InstallKind::Local {
            return Check::say(NAME, NA, "a local install runs none of the units the guard names");
        }
        // Nothing this guard names RUNS on this host: no unit of this estate has been rendered yet, so the list is
        // not made rather than broken. UNKNOWN naming what fills it, never FAULT. A name that IS loaded and does not
        // run stays stale here as it always was.
        return Check::unknown(
            NAME,
            format!(
                "no unit this host has loaded is named by {PTRACE_UNITS_KEY}: the release door renders them, or `fleet settings set {PTRACE_UNITS_KEY} <the live core units>` names what runs here"
            ),
        );
    }
    if stale.is_empty() {
        return Check::say(NAME, OK, format!("all {} running", names.len()));
    }
    if kind == InstallKind::Local {
        return Check::say(NAME, OK, format!("{running} running; a local install does not run {}", stale.join(", ")));
    }
    Check::new(
        NAME,
        FAULT,
        format!("{} of {} stale (not running): {}", stale.len(), names.len(), stale.join(", ")),
        format!("`fleet settings set {PTRACE_UNITS_KEY} <the live core units>` (or unset it to take the shipped list)"),
        None,
    )
}

/// Duty 5 (`fleetd-bones/src/clock.rs::watch`) arms an inotify watch on the nearest existing ancestor when an
/// optional directory or file does not exist yet and writes `waiting for <path> (watching <ancestor>)`. That watch is
/// live — `clock::retry` upgrades it to `reading` the moment `<path>` appears — so it is healthy on a fresh install.
/// Any error, unwatched input, or a `waiting for` line without an armed proper ancestor stays a fault.
fn is_armed_wait(why: &str) -> bool {
    let Some(rest) = why.strip_prefix("waiting for ") else {
        return false;
    };
    let Some((target, parent)) = rest.rsplit_once(" (watching ") else {
        return false;
    };
    let Some(parent) = parent.strip_suffix(')') else {
        return false;
    };
    if target.trim().is_empty() || parent.trim().is_empty() {
        return false;
    }
    let target_path = Path::new(target);
    let parent_path = Path::new(parent);
    target_path != parent_path && target_path.starts_with(parent_path)
}

fn check_sources(lines: Option<&[String]>) -> Check {
    const NAME: &str = "resident sources";
    const UNREAD: &str = "duty 5's source census (`fleet q sources`, ledger row invocation:q:fleet q sources)";
    let Some(lines) = lines else {
        return Check::unknown(NAME, format!("{UNREAD} is not bound in this process"));
    };
    // Duty 5's empty book answers one sentence, not a source: no input is subscribed is zero sources.
    let lines: &[String] = if lines.len() == 1 && lines[0].starts_with("no input is subscribed") { &[] } else { lines };
    if lines.is_empty() {
        return Check::unknown(NAME, format!("{UNREAD} names no source: nothing here proves one is reading"));
    }
    let mut reading = 0usize;
    let mut waiting = 0usize;
    let mut stopped = Vec::new();
    for line in lines {
        let Some((name, detail)) = line.split_once(": ") else {
            return Check::unknown(NAME, "the resident source census is malformed");
        };
        let why = detail
            .rsplit_once("  (")
            .filter(|(_, cost)| cost.ends_with(')') && (cost.contains(" signals, read by ") || cost.contains(" polls, last ")))
            .map_or(detail, |(why, _)| why);
        if why == "reading" {
            reading += 1;
        } else if is_armed_wait(why) {
            waiting += 1;
        } else {
            let clipped: String = why.chars().take(80).collect();
            stopped.push(format!("{name}: {clipped}"));
        }
    }
    if stopped.is_empty() {
        let detail = if waiting == 0 {
            format!("{reading} reading")
        } else {
            format!("{reading} reading, {waiting} waiting")
        };
        Check::say(NAME, OK, detail)
    } else {
        Check::new(
            NAME,
            FAULT,
            format!(
                "{} of {} not reading: {}",
                stopped.len(),
                lines.len(),
                stopped[..stopped.len().min(6)].join("; ")
            ),
            "`fleet q sources` names each; the resident's journal says why",
            None,
        )
    }
}

fn check_project_registry(fleet_global: &Path) -> Check {
    const NAME: &str = "project registry";
    let path = fleet_global.join("registry.json");
    let raw = match open_regular(&path).and_then(|f| read_bounded(f, 4 * MIB)) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => b"{}".to_vec(),
        Err(e) => {
            return Check::unknown(
                NAME,
                format!("the project registry does not read ({})", io_class(&e)),
            );
        }
    };
    let doc: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => {
            return Check::unknown(NAME, "the project registry does not read (JSONDecodeError)");
        }
    };
    let projects = doc
        .get("projects")
        .and_then(Value::as_object)
        .or_else(|| doc.as_object());
    let Some(projects) = projects else {
        return Check::unknown(NAME, "the project registry is not an object");
    };
    let mut bad = Vec::new();
    for (key, row) in projects {
        let val = row.get("path");
        if let Some(p) = val.and_then(Value::as_str).filter(|p| p.starts_with('/')) {
            match fs::canonicalize(p) {
                Ok(real) if real.as_os_str() == p => {}
                Ok(real) => bad.push(format!("{key} ({p} is a link to {})", real.display())),
                Err(_) => bad.push(format!("{key} ({p} does not resolve)")),
            }
        } else {
            let shown = val
                .map(Value::to_string)
                .unwrap_or_else(|| "None".to_string());
            bad.push(format!("{key} (path {shown})"));
        }
    }
    if bad.is_empty() {
        Check::say(
            NAME,
            OK,
            format!("{} rows, each a real absolute path", projects.len()),
        )
    } else {
        Check::new(
            NAME,
            FAULT,
            format!(
                "{} of {} rows are not provable: {}",
                bad.len(),
                projects.len(),
                bad[..bad.len().min(4)].join("; ")
            ),
            "point each row at the real folder it resolves to: the gc pass's work and worktree steps refuse the whole registry until then",
            None,
        )
    }
}

fn mount_kind(path: &Path, mounts: &Path) -> Option<String> {
    let real = fs::canonicalize(path).ok()?;
    let raw = read_bounded(open_regular(mounts).ok()?, MIB).ok()?;
    let text = String::from_utf8_lossy(&raw);
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().skip(1);
            let point = fields.next()?.replace("\\040", " ");
            let fs_type = fields.next()?;
            real.starts_with(&point).then_some((point.len(), fs_type))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, kind)| kind.to_string())
}

fn check_roster(
    out: &mut Vec<Check>,
    chat_dir: Option<&Path>,
    state_root: &Path,
    durable_dir: &Path,
    mounts: &Path,
) {
    const RAM: &str = "roster file";
    const DURABLE: &str = "roster durable copy";
    const KEEP: &str = "the next roster write keeps it (roster.keep)";
    let Some(chat) = chat_dir else {
        out.push(Check::unknown(
            RAM,
            "the roster's paths do not resolve (OSError)",
        ));
        out.push(Check::unknown(
            DURABLE,
            "the roster's paths do not resolve (OSError)",
        ));
        return;
    };
    let ram = chat.join(".roster.json");
    let durable = durable_dir.join(".roster.json");
    let store = fleetd_chat::ChatStore::new(chat, state_root);
    let (ram_rows, failed) = fleetd_chat::roster::roster_checked(&store);
    if failed {
        let exists = ram.exists();
        out.push(Check::new(
            RAM,
            if exists { UNKNOWN } else { FAULT },
            format!("the RAM roster {} {}", ram.display(), if exists { "does not read" } else { "is missing" }),
            "its durable copy puts it back at fleetd's start (roster.put_back)",
            None,
        ));
        return;
    }
    out.push(Check::say(
        RAM,
        OK,
        format!("{} seat rows at {}", ram_rows.len(), ram.display()),
    ));

    let shown = durable.display();
    if !durable.exists() {
        // An ABSENT durable copy is not a lost one: on a fresh install no roster has been written yet, so nothing has
        // had a chance to keep it (roster::publish writes both copies on every write), and there is no row to lose: n/a.
        // With rows in the RAM roster it reads UNKNOWN, never FAULT: the next roster write keeps them. A durable copy
        // that IS there and is missing a row the RAM roster holds stays the fault it always was.
        out.push(if ram_rows.is_empty() {
            Check::say(DURABLE, NA, format!("{shown} does not exist: no roster has been written here yet, so the next one keeps it"))
        } else {
            Check::unknown(DURABLE, format!("{shown} does not exist, and the roster holds {} rows: the next write keeps them", ram_rows.len()))
        });
        return;
    }
    let Some(kind) = mount_kind(&durable, mounts) else {
        out.push(Check::unknown(
            DURABLE,
            format!("which filesystem holds {shown} does not read"),
        ));
        return;
    };
    if matches!(kind.as_str(), "tmpfs" | "ramfs") {
        out.push(Check::new(
            DURABLE,
            FAULT,
            format!("{shown} is on {kind}, which a reboot empties"),
            "place chat-durable on a disk filesystem, not tmpfs",
            None,
        ));
        return;
    }
    let kept: Value = match open_regular(&durable).and_then(|f| read_bounded(f, 4 * MIB)) {
        Ok(raw) => match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(_) => {
                out.push(Check::unknown(
                    DURABLE,
                    format!("{shown} does not read (JSONDecodeError)"),
                ));
                return;
            }
        },
        Err(e) => {
            out.push(Check::unknown(
                DURABLE,
                format!("{shown} does not read ({})", io_class(&e)),
            ));
            return;
        }
    };
    let Some(kept_obj) = kept.as_object() else {
        out.push(Check::unknown(
            DURABLE,
            format!("{shown} does not read as a roster"),
        ));
        return;
    };
    let mut missing: Vec<String> = ram_rows
        .keys()
        .filter(|name| !kept_obj.contains_key(*name))
        .cloned()
        .collect();
    missing.sort();
    if !missing.is_empty() {
        out.push(Check::new(
            DURABLE,
            FAULT,
            format!(
                "{} RAM roster seat(s) are not in the durable copy: {}",
                missing.len(),
                missing[..missing.len().min(6)].join(", ")
            ),
            KEEP,
            None,
        ));
    } else {
        out.push(Check::say(
            DURABLE,
            OK,
            format!("{} rows on {kind}", kept_obj.len()),
        ));
    }
}

/// A local install's own pointer is `live` beside its releases, which `fleet-upgrade` moves: a server started before the
/// update goes on with the release it started from, and nothing else says so.
fn check_local_release(name: &str, release: Option<&Path>) -> Check {
    let of = |release: &Path| {
        // fail-open-allow: a release that names no version is told by its commit
        let doc = fs::read(release.join("artifact-manifest.json")).ok();
        let doc = doc.and_then(|raw| fleetd_infra::json::decode::<serde_json::Value>(&raw).ok());
        let version = doc.as_ref().and_then(|doc| doc.get("package_version")?.as_str()).filter(|v| !v.is_empty());
        let commit = release.file_name().unwrap_or_default().to_string_lossy().chars().take(12).collect::<String>();
        version.map_or_else(|| commit.clone(), |version| format!("Fleet {version} ({commit})"))
    };
    let releases = release.and_then(Path::parent).filter(|dir| dir.file_name().is_some_and(|n| n == "releases"));
    let (Some(mine), Some(runtime)) = (release, releases.and_then(Path::parent)) else {
        return Check::say(name, NA, "this fleetd does not run from an installed release");
    };
    let live = match fs::read_link(runtime.join("live")) {
        Ok(to) => runtime.join(to),
        Err(e) => return Check::unknown(name, format!("{} does not read ({})", runtime.join("live").display(), io_class(&e))),
    };
    if live.file_name() == mine.file_name() {
        return Check::say(name, OK, format!("runs {}, the installed release", of(mine)));
    }
    Check::new(
        name,
        FAULT,
        format!("this fleetd still runs {}; {} is installed", of(mine), of(&live)),
        "stop fleetd (Ctrl-C in its terminal, or its service) and start it again",
        None,
    )
}

fn check_front_release(release: Option<&Path>, artifacts: Option<&Path>, kind: InstallKind) -> Check {
    const NAME: &str = "front release";
    let Some(artifacts) = artifacts else {
        return Check::unknown(
            NAME,
            "seats.artifact_root is empty, so no release pointer is named",
        );
    };
    if kind == InstallKind::Local {
        return check_local_release(NAME, release);
    }
    let live = match fs::read_link(artifacts.join("front")) {
        Ok(path) => path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        Err(e) => {
            return Check::unknown(
                NAME,
                format!("the front pointer does not read ({})", io_class(&e)),
            );
        }
    };
    let Some(release) = release else {
        return Check::unknown(NAME, "no release tree is bound");
    };
    let mine = release.file_name().filter(|_| {
        release
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|p| p == "releases")
    });
    let Some(mine) = mine else {
        return Check::unknown(
            NAME,
            format!(
                "this fleetd does not run from a release folder ({})",
                release.display()
            ),
        );
    };
    let short = |s: &str| s.chars().take(12).collect::<String>();
    if mine == live.as_str() {
        Check::say(NAME, OK, format!("runs the live release {}", short(&live)))
    } else {
        Check::new(
            NAME,
            FAULT,
            format!(
                "this fleetd runs {}; the front pointer names {}",
                short(&mine.to_string_lossy()),
                short(&live)
            ),
            "the release door restarts the front on the release it selects (`fab release door status`)",
            None,
        )
    }
}

/// The seconds around each release flip in which an unanswered hook is the front's own restart, in ms: from the release
/// follower's state, or why it does not read.
fn front_windows(follower_state: &Path) -> Result<Vec<(f64, f64)>, fleetd_infra::reading::Unread> {
    let flips = fleetd_infra::release_flips::read(follower_state)?;
    Ok(flips.iter().map(|f| ((f.at - 5.0) * 1000.0, (f.at + 120.0) * 1000.0)).collect())
}

fn check_unanswered(
    estate: &Path,
    follower_state: &Path,
    now_s: f64,
    window: f64,
    max: u64,
) -> Check {
    const NAME: &str = "unanswered hooks";
    let raw = match read_tail(&estate.join("hooks-unanswered.jsonl"), max, false) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            return Check::unknown(
                NAME,
                format!("the unanswered-hook log does not read ({})", io_class(&e)),
            );
        }
    };
    let since = (now_s - window) * 1000.0;
    let minutes = (window / 60.0).floor() as i64;
    let mut hooks: Vec<(f64, String)> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut cli = 0usize;
    for row in json_rows(&raw) {
        let Some(at) = row
            .get("ts")
            .and_then(Value::as_f64)
            .filter(|at| at.is_finite() && *at >= since)
        else {
            continue;
        };
        let why_str = row.get("why").and_then(Value::as_str).unwrap_or("None");
        if why_str == "client_refused" {
            continue;
        }
        if why_str == "route_no_answer" {
            cli += 1;
            continue;
        }
        let seat = row
            .get("seat")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let event = row.get("event").and_then(Value::as_str).unwrap_or("None");
        hooks.push((at, seat));
        labels.push(format!("{event} {why_str}"));
    }
    let said_cli = format!("{cli} CLI verb call(s) in the same ledger, not hooks");
    if hooks.is_empty() {
        let said = if cli == 0 {
            String::new()
        } else {
            format!(" ({said_cli})")
        };
        return Check::say(NAME, OK, format!("none in the last {minutes}m{said}"));
    }
    let (windows, unread_flips) = match front_windows(follower_state) {
        Ok(windows) => (windows, None),
        Err(why) => (Vec::new(), Some(why)),
    };
    let is_front = |at: f64| {
        windows[..windows.partition_point(|(start, _)| *start <= at)]
            .last()
            .is_some_and(|(_, end)| at <= *end)
    };
    let mut order: Vec<usize> = (0..hooks.len())
        .filter(|i| !hooks[*i].1.is_empty())
        .collect();
    order.sort_by(|a, b| hooks[*a].0.total_cmp(&hooks[*b].0));
    let mut correlated = vec![false; hooks.len()];
    for reverse in [false, true] {
        if reverse {
            order.reverse();
        }
        let (mut current, mut different) = (None::<usize>, None::<usize>);
        for &i in &order {
            if current.is_some_and(|j| hooks[i].1 != hooks[j].1) {
                different = current;
            }
            correlated[i] |= different.is_some_and(|j| (hooks[i].0 - hooks[j].0).abs() <= 60_000.0);
            current = Some(i);
        }
    }
    let (mut own, mut shared, mut front, mut seatless) = (0usize, 0usize, 0usize, 0usize);
    for (i, (at, seat)) in hooks.iter().enumerate() {
        if is_front(*at) {
            front += 1;
        } else if seat.is_empty() {
            seatless += 1;
        } else if correlated[i] {
            shared += 1;
        } else {
            own += 1;
        }
    }
    let mut said = Vec::new();
    if front != 0 {
        said.push(format!(
            "{front} hook miss(es) inside a release flip's restart window (the release follower's state), the front's"
        ));
    }
    if shared != 0 {
        said.push(format!(
            "{shared} hook miss(es) correlated with another caller's miss within 60s, cause unconfirmed"
        ));
    }
    if seatless != 0 {
        said.push(format!(
            "{seatless} hook miss(es) name no seat, so none can be ruled out"
        ));
    }
    if let Some(why) = unread_flips {
        said.push(format!("the release's flips are unread ({why}), so none is the front's restart for certain"));
    }
    if cli != 0 {
        said.push(said_cli);
    }
    let mut tally = BTreeMap::<String, (usize, usize)>::new();
    for (i, why) in labels.into_iter().enumerate() {
        tally.entry(why).or_insert((0, i)).0 += 1;
    }
    let mut counts: Vec<_> = tally.into_iter().collect();
    counts.sort_by_key(|(_, (n, i))| (std::cmp::Reverse(*n), *i));
    let reasons = counts
        .into_iter()
        .take(5)
        .map(|(why, (n, _))| format!("{why} x{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    Check::new(
        NAME,
        FAULT,
        format!(
            "{} hook call(s) went unanswered in the last {minutes}m ({own} a seat's own; {}): {reasons}",
            hooks.len(),
            said.join("; ")
        ),
        "`fleet hooks status`; the front's journal says why fleetd did not answer",
        None,
    )
}

/// Every store id the shipped constitution cites (backticked after `store:`) is a rule the store still serves.
pub fn check_constitution(release: Option<&Path>, fleet_global: &Path, now_s: f64) -> Check {
    const NAME: &str = "constitution";
    let raw = release
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no release tree"))
        .and_then(|r| open_regular(&r.join("docs/fleet/CONSTITUTION.md")))
        .and_then(|f| read_bounded(f, MIB));
    let text = match raw {
        Ok(raw) => String::from_utf8_lossy(&raw).into_owned(),
        Err(e) => return Check::unknown(NAME, format!("the release's docs/fleet/CONSTITUTION.md does not read ({e})")),
    };
    let mut cited: BTreeSet<&str> = text
        .lines()
        .filter_map(|line| line.split_once("store: `"))
        .flat_map(|(_, ids)| ids.split('`').step_by(2))
        .filter(|id| !id.is_empty())
        .collect();
    let all = cited.len();
    if all == 0 {
        return Check::say(NAME, OK, "it cites no store rule");
    }
    // The store's own reader, the one `fleet store get` answers from: a lexicon entry's id is its `term`.
    for e in fleetd_store::store_model::load_all_rows_shared(fleet_global, None, now_s) {
        if e.status == fleetd_store::store_model::STATUS_LIVE && !fleetd_store::store_model::expired(&e, now_s) {
            cited.remove(e.id.as_str());
        }
    }
    if cited.is_empty() {
        return Check::say(NAME, OK, format!("{all} cited rule(s) are live"));
    }
    let gone = cited.into_iter().collect::<Vec<_>>().join(", ");
    Check::new(
        NAME,
        FAULT,
        format!("it cites rule(s) the store does not serve: {gone}"),
        "point docs/fleet/CONSTITUTION.md at the rule that took over (`fleet store resolve`), or drop the citation",
        None,
    )
}

fn check_sensors(fleet_global: &Path, now_s: f64) -> Check {
    const NAME: &str = "sensor-bound rules";
    let entries = load_store_entries(&crate::doctor_store::store_dirs(fleet_global));
    let bound: Vec<(String, BTreeSet<String>)> = entries
        .into_iter()
        .filter_map(|e| {
            if matches!(e.load_class.as_str(), "always" | "dormant") {
                return None;
            }
            if !e.valid_until.is_empty()
                && UtcTimestamp::parse_iso_utc(&e.valid_until)
                    .is_none_or(|ts| ts.as_unix_f64() <= now_s)
            {
                return None;
            }
            let cells: BTreeSet<String> = e
                .keywords
                .to_lowercase()
                .split(',')
                .map(str::trim)
                .filter_map(|s| {
                    s.strip_prefix("route:")
                        .filter(|r| r.starts_with("sensor."))
                })
                .map(String::from)
                .collect();
            (!cells.is_empty()).then_some((e.id, cells))
        })
        .collect();
    if bound.is_empty() {
        return Check::say(NAME, OK, "no store rule binds a sensor");
    }
    let board: Option<Value> = open_regular(&fleet_global.join(".state/sensor-board.json"))
        .and_then(|f| read_bounded(f, MIB))
        .ok()
        .and_then(|r| serde_json::from_slice(&r).ok());
    let reading = board
        .as_ref()
        .filter(|b| b.get("v").and_then(Value::as_i64) == Some(1))
        .and_then(|b| {
            let at = b.get("at").and_then(Value::as_f64)?;
            let max = b.get("max_age_s").and_then(Value::as_f64)?;
            let rows = b.get("readings").and_then(Value::as_object)?;
            (at <= now_s && max >= 0.0).then_some((now_s - at, max, rows))
        });
    let Some((age, max, readings)) = reading else {
        return Check::unknown(
            NAME,
            format!(
                "{} rule(s) bind a sensor and no sensor board is read in this process (`fleet q sensors` reads the resident's)",
                bound.len()
            ),
        );
    };
    let mut dead = Vec::new();
    let mut waiting = Vec::new();
    for (id, cells) in &bound {
        for cell in cells {
            let sensor = cell
                .strip_prefix("sensor.")
                .and_then(|s| s.rsplit_once('.'))
                .filter(|(sid, state)| {
                    matches!(*state, "ok" | "amber" | "broken" | "unmeasured")
                        && sid.contains('.')
                        && sid.split('.').all(|p| !p.is_empty())
                })
                .map_or(cell.as_str(), |(sid, _)| sid);
            let label = format!("{id} ({sensor})");
            if age > max {
                dead.push(format!("{label}: the board is {}s old", age as i64));
            } else {
                let why = match readings
                    .get(sensor)
                    .map(|r| r.get("trust").and_then(Value::as_str))
                {
                    None => "names no sensor on the board",
                    Some(Some("unchecked")) => "its sensor has no second method",
                    Some(Some("disagree")) => "its sensor's two methods disagree",
                    Some(Some("staged")) => {
                        waiting.push(label);
                        continue;
                    }
                    Some(Some("trusted")) => continue,
                    _ => {
                        return Check::unknown(
                            NAME,
                            format!("the sensor board's trust for {sensor} does not read"),
                        );
                    }
                };
                dead.push(format!("{label}: {why}"));
            }
        }
    }
    let staged = if waiting.is_empty() {
        String::new()
    } else {
        format!(
            "; staged, logging what it would say: {}",
            waiting[..waiting.len().min(6)].join(", ")
        )
    };
    if dead.is_empty() {
        Check::say(
            NAME,
            OK,
            format!(
                "{} bound, {} on a trusted sensor{staged}",
                bound.len(),
                bound.len() as i64 - waiting.len() as i64
            ),
        )
    } else {
        Check::new(
            NAME,
            FAULT,
            format!(
                "{} of {} can never fire: {}{staged}",
                dead.len(),
                bound.len(),
                dead[..dead.len().min(6)].join("; ")
            ),
            "`fleet q sensors --all` lists the sensor ids and their trust; fix the rule's cell or give the sensor a second method",
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use InstallKind::{Deployed, Local};

    #[test]
    fn a_protected_unit_name_nothing_runs_under_is_reported_stale() {
        let mut units = BTreeMap::new();
        let live = |a: &str, s: &str| ("loaded".to_string(), a.to_string(), s.to_string());
        units.insert("fleet-front.service".to_string(), live("active", "running"));
        units.insert("fleet-release-follow.service".to_string(), live("activating", "start"));
        units.insert("legacy-worker.service".to_string(), live("inactive", "dead"));
        let units: Units = Ok(units);
        let names: Vec<String> =
            ["fleet-front", "fleet-release-follow.service", "legacy-worker.service", "legacy-resident.service"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        let got = check_ptrace_names(&names, &units, Deployed);
        assert_eq!(got.verdict, FAULT);
        assert_eq!(got.detail, "2 of 4 stale (not running): legacy-worker.service, legacy-resident.service");
        assert_eq!(check_ptrace_names(&names[..2], &units, Deployed).verdict, OK);
        assert_eq!(check_ptrace_names(&[], &units, Deployed).verdict, OK);
        assert_eq!(check_ptrace_names(&names, &Err("no manager".into()), Deployed).verdict, UNKNOWN);
        // A fresh install: no unit of this estate is loaded at all, so the shipped names are not made rather than
        // broken. UNKNOWN naming what fills the list, never FAULT.
        let empty: Units = Ok(BTreeMap::new());
        let fresh = check_ptrace_names(&names, &empty, Deployed);
        assert_eq!(fresh.verdict, UNKNOWN);
        assert!(fresh.detail.contains("no unit this host has loaded is named by"), "{}", fresh.detail);
        // One protected unit loaded and running, the rest not made: the estate HAS made units, so an absent name
        // there is stale exactly as it always was.
        let mut one = BTreeMap::new();
        one.insert("fleet-front.service".to_string(), live("active", "running"));
        let one: Units = Ok(one);
        let mixed = check_ptrace_names(&names, &one, Deployed);
        assert_eq!(mixed.verdict, FAULT);
        assert_eq!(mixed.detail, "3 of 4 stale (not running): fleet-release-follow.service, legacy-worker.service, legacy-resident.service");
        // The same units on a local install, which never lists them: the shipped names it does not run are no fault.
        assert_eq!(check_ptrace_names(&names, &one, Local).verdict, OK);
    }

    #[test]
    fn fail_open_cure_open_regular_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("fleetd-hk-estate-sym-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let real = dir.join("real.json");
        let link = dir.join("link.json");
        fs::write(&real, b"{}").expect("write real");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");
        assert!(open_regular(&real).is_ok(), "regular file should open");
        assert!(open_regular(&link).is_err(), "symlink must be refused by O_NOFOLLOW");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_unanswered_ignores_client_refused_and_keeps_real_no_answers() {
        let dir = std::env::temp_dir().join(format!("fleetd-hk-unans-refused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let now = 1_798_342_000.0;
        let ts = (now - 10.0) * 1000.0;
        let refused = serde_json::json!({"event": "fleet chat search", "ts": ts, "why": "client_refused", "detail": "no seat key", "waited_ms": 0}).to_string();
        fs::write(dir.join("hooks-unanswered.jsonl"), format!("{refused}\n")).unwrap();
        let got = check_unanswered(&dir, &dir, now, 900.0, 1 << 20);
        assert_eq!(got.verdict, OK, "{got:?}");
        assert!(got.detail.starts_with("none in the last 15m"), "{got:?}");

        let real_hook = serde_json::json!({"event": "PreToolUse", "ts": ts, "why": "hook_unavailable", "seat": "alpha"}).to_string();
        fs::write(dir.join("hooks-unanswered.jsonl"), format!("{refused}\n{real_hook}\n")).unwrap();
        assert_eq!(check_unanswered(&dir, &dir, now, 900.0, 1 << 20).verdict, FAULT);
        let _ = fs::remove_dir_all(&dir);
    }
}
