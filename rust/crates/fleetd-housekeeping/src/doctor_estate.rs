
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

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
    pub mounts_path: PathBuf,
    /// Duty 5's `fleet q sources` lines, when the kernel is bound in this process.
    pub sources_lines: Option<Vec<String>>,
    pub units: Units,
    pub pause_registry: PathBuf,
    pub unanswered_window_s: f64,
    pub unanswered_tail_bytes: u64,
    pub relevance_stale_s: f64,
    pub relevance_tail_bytes: u64,
}

impl EstateContext {
    pub fn new(fleet_global: &Path, state_root: &Path, chat_dir: &Path, settings: &crate::settings::Settings) -> Self {
        let bin_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".local/bin"));
        let artifact_root = settings.text("seats.artifact_root");
        Self {
            durable_dir: state_root.join(settings.text("chat.durable_dir")),
            artifacts_dir: (!artifact_root.is_empty()).then(|| fleet_global.join(artifact_root)),
            pause_registry: fleet_global.join(".state").join(settings.text("pause.registry_file")),
            fleet_global: fleet_global.to_path_buf(),
            estate_dir: state_root.to_path_buf(),
            release_root: release_tree(),
            bin_dir,
            chat_dir: Some(chat_dir.to_path_buf()),
            mounts_path: PathBuf::from("/proc/self/mounts"),
            sources_lines: None,
            units: user_units(),
            unanswered_window_s: settings.number("seatdoctor.unanswered_window_s"),
            unanswered_tail_bytes: settings.int("seatdoctor.unanswered_tail_bytes").max(0) as u64,
            relevance_stale_s: settings.number("seatdoctor.relevance_stale_s"),
            relevance_tail_bytes: settings.int("seatdoctor.relevance_tail_bytes").max(0) as u64,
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
        ctx.artifacts_dir.as_deref(),
        now_s,
        ctx.unanswered_window_s,
        ctx.unanswered_tail_bytes.min(64 * MIB),
    ));
    out.push(check_sensors(&ctx.fleet_global, now_s));
    out.push(check_relevance(
        &ctx.estate_dir,
        now_s,
        ctx.relevance_stale_s,
        ctx.relevance_tail_bytes.min(16 * MIB),
    ));
    crate::doctor::guard_check_names(out)
}

/// A check over the unit census that has none: n/a where no user manager runs, UNKNOWN where one did not answer.
fn units_unread(name: &str, why: &str) -> Check {
    Check::say(name, if why == NO_USER_MANAGER { NA } else { UNKNOWN }, why)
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
            "set chat.durable_dir to a folder on disk",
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

fn front_windows(artifacts: Option<&Path>) -> Vec<(f64, f64)> {
    let raw = artifacts
        .and_then(|root| read_tail(&root.join("journal.jsonl"), 4 * MIB, false).ok())
        .unwrap_or_default();
    let mut opened: Option<f64> = None;
    let mut windows = Vec::new();
    for row in json_rows(&raw) {
        let Some(at) = row
            .get("ts")
            .and_then(Value::as_str)
            .and_then(UtcTimestamp::parse_iso_utc)
            .map(UtcTimestamp::as_unix_f64)
        else {
            continue;
        };
        match row.get("action").and_then(Value::as_str) {
            Some("flip-intent" | "restart-pending") if opened.is_none() => opened = Some(at),
            Some("restart-complete") => {
                if let Some(start) = opened.take() {
                    windows.push(((start - 5.0) * 1000.0, (at + 120.0) * 1000.0));
                }
            }
            _ => {}
        }
    }
    windows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut end = f64::NEG_INFINITY;
    for (_, until) in &mut windows {
        end = end.max(*until);
        *until = end;
    }
    windows
}

fn check_unanswered(
    estate: &Path,
    artifacts: Option<&Path>,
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
    let windows = front_windows(artifacts);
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
            "{front} hook miss(es) inside a release flip's restart window (the release journal), the front's"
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

fn valid_score_ts(row: &Map<String, Value>) -> Option<i64> {
    let prob = |v: Option<&Value>| {
        v.and_then(Value::as_f64)
            .is_some_and(|n| n.is_finite() && (0.0..=1.0).contains(&n))
    };
    let scores = row.get("scores").and_then(Value::as_object)?;
    if row.get("ev").and_then(Value::as_str) != Some("score")
        || !row
            .get("turn")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        || !scores.values().all(|v| prob(Some(v)))
        || (!scores.is_empty() && !prob(row.get("threshold")))
        || row.get("keep").is_some_and(|v| {
            !v.as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        })
    {
        return None;
    }
    let ts = UtcTimestamp::parse_iso_utc(row.get("ts")?.as_str()?)?;
    Some(ts.unix_parts().0)
}

fn check_relevance(estate: &Path, now_s: f64, stale: f64, max: u64) -> Check {
    const NAME: &str = "relevance scorer";
    let state = estate.join(".state");
    let fired = match fs::metadata(state.join("inject-ledger.jsonl")).and_then(|m| m.modified()) {
        Ok(at) => at
            .duration_since(UNIX_EPOCH)
            .map_or_else(|e| -(e.duration().as_secs_f64()), |d| d.as_secs_f64()),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Check::say(NAME, OK, "no fire ledger: nothing to score");
        }
        Err(e) => {
            return Check::unknown(
                NAME,
                format!("the fire ledger does not stat ({})", io_class(&e)),
            );
        }
    };
    if now_s - fired > stale {
        return Check::say(
            NAME,
            OK,
            format!(
                "no fire recorded in the last {}m: nothing to score",
                (stale / 60.0).floor() as i64
            ),
        );
    }
    let mut scored: Option<i64> = None;
    for path in [
        state.join("relevance-ledger.jsonl"),
        state.join("relevance-ledger.jsonl.1"),
    ] {
        match read_tail(&path, max, true) {
            Ok(raw) => {
                let best = json_rows(&raw).iter().filter_map(valid_score_ts).max();
                scored = scored.max(best);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Check::unknown(
                    NAME,
                    format!("{} does not read ({})", path.display(), io_class(&e)),
                );
            }
        }
    }
    let why = if let Some(at) = scored {
        let lag = fired - at as f64;
        let stamp = UtcTimestamp::from_unix_parts(at, 0)
            .map(UtcTimestamp::format_utc_seconds)
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
        if lag <= stale {
            return Check::say(
                NAME,
                OK,
                format!(
                    "last score {stamp}, {}s before the last fire",
                    lag.max(0.0) as i64
                ),
            );
        }
        format!(
            "the last score row is {stamp}, {:.1}h before the last fire",
            lag / 3600.0
        )
    } else {
        "no score row in the relevance ledger's tail".to_string()
    };
    Check::new(
        NAME,
        FAULT,
        format!(
            "fires are recording and nothing scores them: {why}, so the fire census's off-topic share reads UNKNOWN"
        ),
        "no code in this release scores a delivered note, so no setting clears this; it clears when a scorer writes fresh rows to .state/relevance-ledger.jsonl",
        None,
    )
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
}
