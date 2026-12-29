//! Transfer the installed route timer fragments without enabling, disabling or restarting units.

use fleetd_infra::fs::{read_regular, replace_atomic_checked, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use crate::release_follower::{Host, ReleaseFollowerSettings, LIVE_LINK};
use crate::route_units::{render_route_units, RenderTarget, OLD_UNIT_MARK, UNIT_MARK};
use crate::ReleaseError;

/// Run only on the follower's selected green release, under its existing follow lock. With `apply` false nothing is
/// written: the line names the fragments a refresh would rewrite and the ones it would leave. With it come the timers this
/// release ships and nobody installed, and the installed route timers this release owns.
pub(crate) fn refresh(
    s: &ReleaseFollowerSettings,
    release: &Path,
    global: &Path,
    now: u64,
    apply: bool,
) -> Result<(String, Vec<String>, Vec<String>), String> {
    let link = s.estate_root.join(LIVE_LINK);
    let expected = release
        .strip_prefix(&s.estate_root)
        .map_err(|_| "selected release outside the release estate")?;
    if fs::read_link(&link).map_err(|e| format!("{}: {e}", link.display()))? != expected {
        return Err("live link no longer names the selected release".into());
    }
    let input = Inputs::read(release, global)?;
    let home = global
        .parent()
        .ok_or("fleet global directory has no parent")?;
    let plan = render_route_units(
        &input.routes,
        RenderTarget::Live {
            estate_root: &s.estate_root,
            release,
        },
        home,
        |_, key| {
            if input.keys.contains_key(key) {
                input
                    .setting(key, now)
                    .map(Some)
                    .map_err(ReleaseError::Usage)
            } else {
                Ok(None)
            }
        },
    )
    .map_err(|e| e.to_string())?;
    if plan.files.is_empty() {
        return Err("selected release has no route timers".into());
    }
    let rendered = plan
        .files
        .into_iter()
        .map(|unit| (unit.name, unit.body))
        .collect();
    let mut plan = Refresh::plan(&s.unit_dir, &[&s.estate_root], &rendered)?;
    let missing = std::mem::take(&mut plan.missing);
    let installed = std::mem::take(&mut plan.installed);
    let mut line = if apply { plan.publish() } else { plan.preview() };
    if !missing.is_empty() {
        line.push_str(&format!("; shipped but NOT installed: {}", missing.join(" ")));
    }
    Ok((line, missing, installed))
}

struct Inputs {
    pub routes: Value,
    keys: Map<String, Value>,
    settings: Map<String, Value>,
}

impl Inputs {
    pub fn read(release: &Path, global: &Path) -> Result<Self, String> {
        fn document(path: &Path, bytes: &[u8]) -> Result<Value, String> {
            fleetd_infra::json::decode_strict(bytes).map_err(|e| format!("{}: {e}", path.display()))
        }
        fn read(path: &Path) -> Result<Value, String> {
            document(
                path,
                &read_regular(path).map_err(|e| format!("{}: {e}", path.display()))?,
            )
        }
        let routes = read(&release.join("routes.json"))?;
        let keys = read(&release.join("fleetd/defaults.json"))?
            .get("keys")
            .and_then(Value::as_object)
            .cloned()
            .ok_or("release catalog names no keys")?;
        let settings_path = global.join("settings.json");
        let settings = match read_regular(&settings_path) {
            Ok(raw) => document(&settings_path, &raw)?
                .as_object()
                .cloned()
                .ok_or("fleet settings are not an object")?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(format!("{}: {e}", settings_path.display())),
        };
        Ok(Self {
            routes,
            keys,
            settings,
        })
    }

    pub fn setting(&self, key: &str, now: u64) -> Result<Value, String> {
        let spec = self
            .keys
            .get(key)
            .ok_or_else(|| format!("release does not ship setting {key}"))?;
        let value = fleetd_infra::settings_until::over(&self.settings, key, now as f64)
            .or_else(|| spec.get("default"))
            .ok_or_else(|| format!("setting {key} has no value"))?;
        if spec.get("type").and_then(Value::as_str) == Some("int") {
            let n = value
                .as_i64()
                .ok_or_else(|| format!("setting {key} is not an integer"))?;
            if spec
                .get("min")
                .and_then(Value::as_i64)
                .is_some_and(|min| n < min)
                || spec
                    .get("max")
                    .and_then(Value::as_i64)
                    .is_some_and(|max| n > max)
            {
                return Err(format!(
                    "setting {key} is outside its shipped integer bounds"
                ));
            }
        }
        Ok(value.clone())
    }
}

struct Fragment {
    path: PathBuf,
    before: Vec<u8>,
    after: String,
}

pub(crate) struct Refresh {
    fragments: Vec<Fragment>,
    kept: Vec<String>,
    /// Timers the release ships that have no unit here: nothing installs one by itself.
    missing: Vec<String>,
    /// Route timer unit stems installed here and owned by this estate.
    installed: Vec<String>,
}

fn read_fragment(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => read_regular(path)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Ok(_) => Err(format!("{} is not a regular unit fragment", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn strip_mark<'a>(text: &'a str, unit: &str, suffix: &str) -> Option<&'a str> {
    [UNIT_MARK, OLD_UNIT_MARK].iter().find_map(|mark| text.strip_prefix(&format!("{mark}{unit}.{suffix}\n")))
}

fn own_service(text: &str, unit: &str, estates: &[&Path]) -> bool {
    let mut paths = text
        .lines()
        .filter_map(|l| l.strip_prefix("WorkingDirectory="));
    let Some(dir) = paths.next() else {
        return false;
    };
    if paths.next().is_some() || !text.lines().any(|l| l == "Type=oneshot") {
        return false;
    }
    let path = Path::new(dir);
    let generated = strip_mark(text, unit, "service");
    if let (Some(body), Some(follower_estate)) = (generated, estates.first()) {
        if follower_estate.join(LIVE_LINK).as_os_str() == path.as_os_str() {
            return body.starts_with(&format!(
                "[Unit]\nDescription={unit} for release pair {dir}\n"
            ));
        }
    }
    let Some(sha) = path.file_name().and_then(|v| v.to_str()) else {
        return false;
    };
    let release_dir = sha.len() == 40
        && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if release_dir && generated.is_none() {
        if let Some(follower_estate) = estates.first() {
            if follower_estate.join("releases").join(sha).as_os_str() == path.as_os_str()
                && text.starts_with(&format!("[Unit]\nDescription={unit} "))
                && runs_in_estate(text, follower_estate)
            {
                return true;
            }
        }
    }
    release_dir
        && estates
            .iter()
            .any(|root| root.join("releases").join(sha).as_os_str() == path.as_os_str())
        && match generated {
            Some(body) => body.starts_with(&format!(
                "[Unit]\nDescription={unit} for release pair {dir}\n"
            )),
            None => text.starts_with(&format!(
                "[Unit]\nDescription={unit} for release pair {sha}\n"
            )),
        }
}

/// The fragment's one plain ExecStart runs a program from the estate's `live` link or one of its `releases/<sha>`.
fn runs_in_estate(text: &str, estate: &Path) -> bool {
    let mut execs = text
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("ExecStart="));
    let (Some(exec), None) = (execs.next(), execs.next()) else {
        return false;
    };
    let Some(program) = exec.split_ascii_whitespace().next() else {
        return false;
    };
    let Some(rest) = Path::new(program).strip_prefix(estate).ok() else {
        return false;
    };
    let mut parts = rest.components().map(|c| c.as_os_str().to_str().unwrap_or(""));
    match (parts.next(), parts.next()) {
        (Some(LIVE_LINK), Some(_)) => true,
        (Some("releases"), Some(sha)) => {
            sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) && parts.next().is_some()
        }
        _ => false,
    }
}

fn held_service(text: &str) -> bool {
    let mut execs = text
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("ExecStart="));
    let Some(exec) = execs.next() else {
        return true;
    };
    // Also leave non-plain or multiple ExecStart assignments alone. The inherited writer emits plain words only.
    execs.next().is_some()
        || exec.contains(['\'', '"', '\\', '$', '%'])
        || exec
            .split_ascii_whitespace()
            .any(|w| w == "--release" || w.starts_with("--release="))
}

fn owns_trigger(text: &str, unit: &str, suffix: &str) -> bool {
    let text = strip_mark(text, unit, suffix).unwrap_or(text);
    let lines = format!("\nUnit={unit}.service\n");
    text.contains(&lines)
        && match suffix {
            "timer" => {
                text.starts_with(&format!("[Unit]\nDescription={unit} every "))
                    || text.starts_with(&format!("[Unit]\nDescription={unit} daily at "))
            }
            "path" => text.starts_with(&format!(
                "[Unit]\nDescription={unit} on a change of a watched path\n"
            )),
            _ => false,
        }
}

impl Refresh {
    pub fn plan(
        unit_dir: &Path,
        estates: &[&Path],
        rendered: &BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let canonical = unit_dir
            .canonicalize()
            .map_err(|e| format!("{}: {e}", unit_dir.display()))?;
        if canonical.as_os_str() != unit_dir.as_os_str() || !canonical.is_dir() {
            return Err(format!(
                "route unit directory is not a real absolute directory: {}",
                unit_dir.display()
            ));
        }
        let mut out = Self {
            fragments: Vec::new(),
            kept: Vec::new(),
            missing: Vec::new(),
            installed: Vec::new(),
        };
        let mut units = BTreeSet::new();
        for name in rendered.keys() {
            let (unit, suffix) = name.rsplit_once('.').ok_or("invalid rendered unit name")?;
            if unit.is_empty()
                || !unit
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                || !matches!(suffix, "service" | "timer" | "path")
            {
                return Err(format!("invalid rendered unit name {name}"));
            }
            units.insert(unit);
        }
        for unit in units {
            let service = format!("{unit}.service");
            let timer = format!("{unit}.timer");
            let path_unit = format!("{unit}.path");
            if !rendered.contains_key(&service) || !rendered.contains_key(&timer) {
                return Err(format!(
                    "render of {unit} did not produce a service and timer"
                ));
            }
            let paths = [&service, &timer, &path_unit].map(|name| unit_dir.join(name));
            let bodies = paths.each_ref().map(|path| read_fragment(path));
            let [Ok(service_body), Ok(timer_body), Ok(path_body)] = bodies else {
                out.kept
                    .push(format!("{unit}: unreadable or non-regular fragment"));
                continue;
            };
            if timer_body.is_none() {
                out.missing.push(timer.clone());
            }
            let (Some(service_body), Some(timer_body)) = (service_body, timer_body) else {
                // No admission/enablement; an incomplete bundle is not ours to reconstruct here.
                if paths.iter().any(|p| fs::symlink_metadata(p).is_ok()) {
                    out.kept.push(format!("{unit}: incomplete bundle"));
                }
                continue;
            };
            let Ok(text) = std::str::from_utf8(&service_body) else {
                out.kept.push(format!("{unit}: non-text service"));
                continue;
            };
            if !own_service(text, unit, estates)
                || !std::str::from_utf8(&timer_body).is_ok_and(|t| owns_trigger(t, unit, "timer"))
                || path_body.as_deref().is_some_and(|p| {
                    !rendered.contains_key(&path_unit)
                        || !std::str::from_utf8(p).is_ok_and(|t| owns_trigger(t, unit, "path"))
                })
            {
                out.kept
                    .push(format!("{unit}: foreign fragment or changed trigger set"));
                continue;
            }
            if held_service(text) {
                out.kept.push(format!(
                    "{unit}: installed explicit hold or non-plain ExecStart"
                ));
                continue;
            }
            out.installed.push(unit.to_owned());
            for ((name, path), prior) in [&service, &timer, &path_unit]
                .into_iter()
                .zip(paths)
                .zip([Some(service_body), Some(timer_body), path_body])
            {
                if let (Some(before), Some(after)) = (prior, rendered.get(name)) {
                    if before != after.as_bytes() {
                        out.fragments.push(Fragment {
                            path,
                            before,
                            after: after.clone(),
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// What [`Refresh::publish`] would do, with nothing written.
    pub fn preview(self) -> String {
        let names: Vec<String> = self
            .fragments
            .iter()
            .map(|f| f.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()))
            .collect();
        let mut line = format!("; route timer fragments to refresh: {}", names.len());
        if !names.is_empty() {
            line.push_str(&format!(" ({})", names.join(" ")));
        }
        if !self.kept.is_empty() {
            line.push_str(&format!("; {}", self.kept.join("; ")));
        }
        line
    }

    pub fn publish(self) -> String {
        let mut n = 0;
        let mut observations = self.kept;
        for fragment in self.fragments {
            let changed = replace_atomic_checked(
                &fragment.path,
                fragment.after.as_bytes(),
                ReplaceOptions { mode: 0o644 },
                || {
                    if read_regular(&fragment.path)? == fragment.before {
                        Ok(())
                    } else {
                        Err(io::Error::other(
                            "fragment changed since the route unit preflight",
                        ))
                    }
                },
            );
            match changed {
                Ok(()) => n += 1,
                Err(e) => {
                    observations.push(format!("{} not refreshed: {e}", fragment.path.display()))
                }
            }
        }
        let notes = if observations.is_empty() {
            String::new()
        } else {
            format!("; {}", observations.join("; "))
        };
        format!("; route timer fragments refreshed: {n}{notes}")
    }
}

/// Units whose release pin is intentionally managed by their own verified switcher rather than `<estate>/live`:
/// the front (`s.front_unit`, via `scripts/front-swap` drop-in), the follower's own timers (`write_units`),
/// and `fleet-fabd.service` (`fabd_node`, which pins each release only after `fabd check-schema` preflight).
pub(crate) fn intentionally_pinned(channel: &str) -> [String; 3] {
    use crate::release_follower::{lag_unit_base, unit_base};
    [format!("{}.service", unit_base(channel)), format!("{}.service", lag_unit_base(channel)), "fleet-fabd.service".to_owned()]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedReleaseUnit {
    pub unit: String,
    pub pinned_sha: String,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleResidentDaemon {
    pub unit: String,
    pub pid: u32,
    pub running_sha: String,
    pub live_sha: String,
    pub exe: String,
}

fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_exec_regular(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Extract `(sha, rel_prog)` from `<estate>/releases/<40-hex>/<rel_prog>` where `<rel_prog>` is a clean
/// relative path with no `..` components.
fn estate_release_prog<'a>(program: &'a str, estate: &Path) -> Option<(&'a str, PathBuf)> {
    let rest = Path::new(program).strip_prefix(estate).ok()?;
    let mut comps = rest.components();
    if comps.next()?.as_os_str() != "releases" {
        return None;
    }
    let sha = comps.next()?.as_os_str().to_str()?;
    if !is_sha40(sha) {
        return None;
    }
    let mut rel = PathBuf::new();
    for c in comps {
        match c {
            Component::Normal(part) => rel.push(part),
            _ => return None,
        }
    }
    (!rel.as_os_str().is_empty()).then_some((sha, rel))
}

/// Extract `<40-hex>` from an exact `<estate>/releases/<40-hex>` path (such as `WorkingDirectory=`).
fn estate_release_dir<'a>(dir: &'a str, estate: &Path) -> Option<&'a str> {
    let rest = Path::new(dir.trim()).strip_prefix(estate).ok()?;
    let mut comps = rest.components();
    if comps.next()?.as_os_str() != "releases" {
        return None;
    }
    let sha = comps.next()?.as_os_str().to_str()?;
    (is_sha40(sha) && comps.next().is_none()).then_some(sha)
}

fn rewrite_pinned_resident(text: &str, estate: &Path) -> Option<String> {
    if text.lines().any(|l| l.trim() == "Type=oneshot") || held_service(text) {
        return None;
    }
    let exec_line = text
        .lines()
        .find_map(|l| l.trim_start().strip_prefix("ExecStart="))?;
    let program = exec_line.split_ascii_whitespace().next()?;
    let (sha, rel_prog) = estate_release_prog(program, estate)?;
    if !is_exec_regular(&estate.join(LIVE_LINK).join(&rel_prog)) {
        return None;
    }
    let pinned_dir = estate.join("releases").join(sha).to_string_lossy().into_owned();
    let live_dir = estate.join(LIVE_LINK).to_string_lossy().into_owned();
    let pinned_prog = format!("{pinned_dir}/{}", rel_prog.display());
    let live_prog = format!("{live_dir}/{}", rel_prog.display());
    let trailing_nl = text.ends_with('\n');
    let mut changed = false;
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("WorkingDirectory=") {
            if rest.trim() == pinned_dir {
                lines.push(format!("WorkingDirectory={live_dir}"));
                changed = true;
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("ExecStart=") {
            if let Some(tail) = rest.strip_prefix(&pinned_prog) {
                if tail.is_empty() || tail.starts_with(char::is_whitespace) {
                    lines.push(format!("ExecStart={live_prog}{tail}"));
                    changed = true;
                    continue;
                }
            }
        }
        lines.push(line.to_owned());
    }
    if !changed {
        return None;
    }
    let mut out = lines.join("\n");
    if trailing_nl {
        out.push('\n');
    }
    Some(out)
}

pub(crate) fn refresh_resident_units(
    s: &ReleaseFollowerSettings,
    release: &Path,
    apply: bool,
) -> Result<String, String> {
    let link = s.estate_root.join(LIVE_LINK);
    let expected = release
        .strip_prefix(&s.estate_root)
        .map_err(|_| "selected release outside the release estate")?;
    if fs::read_link(&link).map_err(|e| format!("{}: {e}", link.display()))? != expected {
        return Err("live link no longer names the selected release".into());
    }
    let canonical = s
        .unit_dir
        .canonicalize()
        .map_err(|e| format!("{}: {e}", s.unit_dir.display()))?;
    if canonical.as_os_str() != s.unit_dir.as_os_str() || !canonical.is_dir() {
        return Err(format!(
            "unit directory is not a real absolute directory: {}",
            s.unit_dir.display()
        ));
    }
    let mut names: Vec<String> = fs::read_dir(&s.unit_dir)
        .map_err(|e| format!("{}: {e}", s.unit_dir.display()))?
        .filter_map(|e| e.ok().and_then(|d| d.file_name().into_string().ok()))
        .filter(|name| name.ends_with(".service"))
        .collect();
    names.sort();

    let mut pending: Vec<(String, PathBuf, Vec<u8>, String, u32)> = Vec::new();
    for name in names {
        if name == s.front_unit || intentionally_pinned(&s.channel).contains(&name) {
            continue;
        }
        let path = s.unit_dir.join(&name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(raw) = read_regular(&path) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        if let Some(after) = rewrite_pinned_resident(text, &s.estate_root) {
            if after.as_bytes() != raw.as_slice() {
                let mode = meta.permissions().mode() & 0o777;
                pending.push((name, path, raw, after, if mode == 0 { 0o644 } else { mode }));
            }
        }
    }
    if pending.is_empty() {
        return Ok(String::new());
    }
    if !apply {
        let list: Vec<&str> = pending.iter().map(|(n, ..)| n.as_str()).collect();
        return Ok(format!(
            "; resident units to move onto live: {} ({})",
            list.len(),
            list.join(" ")
        ));
    }
    let mut moved: Vec<String> = Vec::new();
    let mut errs: Vec<String> = Vec::new();
    for (name, path, before, after, mode) in pending {
        let res = replace_atomic_checked(&path, after.as_bytes(), ReplaceOptions { mode }, || {
            if read_regular(&path)? == before {
                Ok(())
            } else {
                Err(io::Error::other(
                    "resident unit changed since preflight",
                ))
            }
        });
        match res {
            Ok(()) => moved.push(name),
            Err(e) => errs.push(format!("{name} not moved: {e}")),
        }
    }
    let mut line = format!(
        "; resident units moved onto live: {}{}",
        moved.len(),
        if moved.is_empty() {
            String::new()
        } else {
            format!(" ({})", moved.join(" "))
        }
    );
    if !errs.is_empty() {
        line.push_str(&format!("; {}", errs.join("; ")));
    }
    Ok(line)
}

/// Census of regular `*.service` files in `unit_dir` (excluding `exempt_units`) whose `WorkingDirectory=`
/// or `ExecStart=` still pins `<estate_root>/releases/<40-hex>` instead of `<estate_root>/live`.
pub fn pinned_release_units(
    unit_dir: &Path,
    estate_root: &Path,
    live_sha: &str,
    exempt_units: &[&str],
) -> Vec<PinnedReleaseUnit> {
    let mut out = Vec::new();
    // fail-open-allow: status census reports empty when unit_dir does not exist or cannot be enumerated
    let Ok(entries) = fs::read_dir(unit_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.ends_with(".service") || exempt_units.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        // fail-open-allow: unreadable or non-utf8 foreign unit file is skipped by status census
        let Ok(raw) = read_regular(&path) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        let pinned = text
            .lines()
            .find_map(|l| {
                let exec = l.trim_start().strip_prefix("ExecStart=")?;
                let prog = exec.split_ascii_whitespace().next()?;
                estate_release_prog(prog, estate_root).map(|(sha, _)| sha)
            })
            .or_else(|| {
                text.lines().find_map(|l| {
                    let wd = l.trim_start().strip_prefix("WorkingDirectory=")?;
                    estate_release_dir(wd, estate_root)
                })
            });
        if let Some(sha) = pinned {
            out.push(PinnedReleaseUnit {
                unit: name,
                pinned_sha: sha.to_owned(),
                stale: sha != live_sha,
            });
        }
    }
    out.sort_by(|a, b| a.unit.cmp(&b.unit));
    out
}

fn cgroup_service(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|l| l.strip_prefix("0::"))?;
    let leaf = path
        .rsplit('/')
        .find(|c| c.ends_with(".service") || c.ends_with(".scope"))?;
    leaf.ends_with(".service").then(|| leaf.to_owned())
}

/// Zero-subprocess `/proc` census of every running systemd `.service` daemon whose `/proc/<pid>/exe` resolves
/// inside `<estate_root>/releases/<40-hex>/...` with `<40-hex> != live_sha`. Seat `.scope` CLI invocations are
/// excluded (same cgroup leaf rule as `fleetd-hooks` `capacity_hubcost::release_daemons_in`).
pub fn stale_resident_daemons_in(
    proc_root: &Path,
    estate_root: &Path,
    live_sha: &str,
) -> Vec<StaleResidentDaemon> {
    let mut out = Vec::new();
    if !is_sha40(live_sha) {
        return out;
    }
    let releases = estate_root.join("releases");
    let mut roots = vec![releases.clone()];
    if let Ok(real) = fs::canonicalize(&releases) {
        if real != releases {
            roots.push(real);
        }
    }
    // fail-open-allow: procfs root unavailable in non-linux or restricted environments returns empty census
    let Ok(entries) = fs::read_dir(proc_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let dir = entry.path();
        // fail-open-allow: another process's kernel state; a pid gone or not ours is skipped
        let Ok(exe_raw) = fs::read_link(dir.join("exe")) else {
            continue;
        };
        let exe_text = exe_raw.to_string_lossy();
        let clean = exe_text.strip_suffix(" (deleted)").unwrap_or(&exe_text);
        let exe_path = Path::new(clean);
        let running_sha = roots.iter().find_map(|root| {
            let rest = exe_path.strip_prefix(root).ok()?;
            let sha = rest.components().next()?.as_os_str().to_str()?;
            is_sha40(sha).then(|| sha.to_owned())
        });
        let Some(running_sha) = running_sha else {
            continue;
        };
        if running_sha == live_sha {
            continue;
        }
        // fail-open-allow: another process's cgroup in procfs may disappear or deny read
        let Some(unit) = fs::read_to_string(dir.join("cgroup"))
            .ok()
            .as_deref()
            .and_then(cgroup_service)
        else {
            continue;
        };
        out.push(StaleResidentDaemon {
            unit,
            pid,
            running_sha,
            live_sha: live_sha.to_owned(),
            exe: clean.to_owned(),
        });
    }
    out.sort_by(|a, b| a.unit.cmp(&b.unit).then_with(|| a.pid.cmp(&b.pid)));
    out
}

pub(crate) fn stale_daemons_note(proc_root: &Path, estate_root: &Path, live_sha: &str) -> String {
    let stale = stale_resident_daemons_in(proc_root, estate_root, live_sha);
    if stale.is_empty() {
        return String::new();
    }
    // One entry a unit and release, however many processes it runs; `follow status` lists every process.
    let mut units: std::collections::BTreeMap<(&str, &str), Vec<u32>> = std::collections::BTreeMap::new();
    for d in &stale { units.entry((&d.unit, &d.running_sha)).or_default().push(d.pid); }
    let mut items: Vec<String> = units
        .iter()
        .take(STALE_UNITS_NAMED)
        .map(|((unit, sha), pids)| {
            let more = if pids.len() > 1 { format!(" and {} more", pids.len() - 1) } else { String::new() };
            format!("{unit}@{} (pid {}{more})", &sha[..sha.len().min(12)], pids[0])
        })
        .collect();
    if units.len() > STALE_UNITS_NAMED { items.push(format!("{} more unit(s)", units.len() - STALE_UNITS_NAMED)); }
    format!("; stale resident daemons: {}", items.join(", "))
}

/// The most units the stale-daemon note names.
const STALE_UNITS_NAMED: usize = 10;

#[derive(Default)]
struct UnitShow {
    id: String,
    load_state: String,
    unit_file_state: String,
    active_state: String,
    last_trigger_usec: String,
    last_trigger_usec_mono: String,
    exec_main_start_mono: String,
}

fn parse_show_blocks(raw: &str) -> BTreeMap<String, UnitShow> {
    let mut out = BTreeMap::new();
    let mut cur = UnitShow::default();
    let flush = |out: &mut BTreeMap<String, UnitShow>, cur: &mut UnitShow| {
        if !cur.id.is_empty() {
            let entry = std::mem::take(cur);
            out.insert(entry.id.clone(), entry);
        }
    };
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            flush(&mut out, &mut cur);
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k {
            "Id" => {
                if !cur.id.is_empty() { flush(&mut out, &mut cur); }
                cur.id = v.to_owned();
            }
            "LoadState" => cur.load_state = v.to_owned(),
            "UnitFileState" => cur.unit_file_state = v.to_owned(),
            "ActiveState" => cur.active_state = v.to_owned(),
            "LastTriggerUSec" => cur.last_trigger_usec = v.to_owned(),
            "LastTriggerUSecMonotonic" => cur.last_trigger_usec_mono = v.to_owned(),
            "ExecMainStartTimestampMonotonic" => cur.exec_main_start_mono = v.to_owned(),
            _ => {}
        }
    }
    flush(&mut out, &mut cur);
    out
}

fn is_unset(v: &str) -> bool {
    let t = v.trim();
    t.is_empty() || t == "0" || t.eq_ignore_ascii_case("n/a")
}

fn timer_never_ran(timer: &UnitShow, service: Option<&UnitShow>) -> bool {
    if timer.load_state != "loaded" {
        return false;
    }
    let enabled = timer.active_state == "active"
        || matches!(timer.unit_file_state.as_str(), "enabled" | "enabled-runtime");
    if !enabled || !is_unset(&timer.last_trigger_usec) || !is_unset(&timer.last_trigger_usec_mono) {
        return false;
    }
    service.is_none_or(|svc| {
        is_unset(&svc.exec_main_start_mono)
            && !matches!(svc.active_state.as_str(), "active" | "activating" | "reloading")
    })
}

fn last_nonempty_line(raw: &str) -> Option<String> {
    let line = raw.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let clean: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    (!clean.is_empty()).then(|| clean.chars().take(240).collect())
}

fn valid_seat(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    .then(|| t.to_owned())
}

fn parse_commit_author(raw: &str) -> (Option<String>, Option<String>) {
    let mut lines = raw.lines();
    let sha = lines
        .next()
        .map(str::trim)
        .filter(|s| is_sha40(s))
        .map(str::to_owned);
    let mut seat = None;
    let mut land_author = None;
    for line in lines {
        let t = line.trim();
        if seat.is_none() {
            if let Some(rest) = t.strip_prefix("Fleet-Seat:") {
                seat = rest.split_whitespace().next().and_then(valid_seat);
            }
        }
        if land_author.is_none() {
            if let Some(rest) = t.strip_prefix("Land-Record:") {
                if let Ok(doc) = serde_json::from_str::<Value>(rest.trim()) {
                    land_author = doc.get("author").and_then(Value::as_str).and_then(valid_seat);
                }
            }
        }
    }
    (sha, seat.or(land_author))
}

fn timer_change_author(s: &ReleaseFollowerSettings, host: &mut dyn Host, unit: &str) -> (Option<String>, Option<String>) {
    let (sha, author) = if s.repo.as_os_str().is_empty() {
        (None, None)
    } else {
        let needle = format!("\"{unit}\"");
        match crate::release_follower::git(
            host,
            &s.repo,
            &["log", "-n", "1", "--format=%H%n%B", "-S", &needle, "--", "go/kept-client/routes.json"],
        ) {
            Ok(out) => parse_commit_author(&out),
            Err(_) => (None, None),
        }
    };
    (sha, author.or_else(|| valid_seat(&s.page_seat)))
}

pub(crate) fn first_run_new_timers(
    s: &ReleaseFollowerSettings,
    host: &mut dyn Host,
    rel: &Path,
    installed: &[String],
    cwd: &Path,
) -> String {
    if installed.is_empty() {
        return String::new();
    }
    let mut show_argv: Vec<String> = vec![
        "systemctl".into(),
        "--user".into(),
        "show".into(),
        "-p".into(),
        "Id,LoadState,UnitFileState,ActiveState,LastTriggerUSec,LastTriggerUSecMonotonic,ExecMainStartTimestampMonotonic".into(),
        "--".into(),
    ];
    for unit in installed {
        show_argv.push(format!("{unit}.timer"));
        show_argv.push(format!("{unit}.service"));
    }
    let (code, raw) = host.run(&show_argv, cwd);
    if code != 0 {
        return String::new();
    }
    let blocks = parse_show_blocks(&raw);
    let mut ok_units = Vec::new();
    let mut failed_notes = Vec::new();
    for unit in installed {
        let timer_name = format!("{unit}.timer");
        let service_name = format!("{unit}.service");
        let Some(timer) = blocks.get(&timer_name) else { continue };
        if !timer_never_ran(timer, blocks.get(&service_name)) {
            continue;
        }
        let start_argv = ["systemctl", "--user", "start", "--", service_name.as_str()].map(str::to_owned);
        let (start_code, start_out) = host.run(&start_argv, cwd);
        if start_code == 0 {
            ok_units.push(service_name);
            continue;
        }
        let j_argv = ["journalctl", "--user", "-u", service_name.as_str(), "-n", "20", "--no-pager", "-o", "cat"].map(str::to_owned);
        let (j_code, j_out) = host.run(&j_argv, cwd);
        let last = last_nonempty_line(if j_code == 0 { &j_out } else { "" })
            .or_else(|| last_nonempty_line(&start_out))
            .unwrap_or_else(|| format!("systemctl start exited {start_code}"));
        let (commit_sha, author) = timer_change_author(s, host, unit);
        let room = if !s.project_room.trim().is_empty() {
            s.project_room.trim()
        } else if !s.watch.notice_room.trim().is_empty() {
            s.watch.notice_room.trim()
        } else {
            "release"
        };
        let who = author.as_deref().map(|a| format!("@{a} ")).unwrap_or_default();
        let commit_note = commit_sha
            .as_deref()
            .map(|c| format!(", {}", crate::release_follower::short(c)))
            .unwrap_or_default();
        let text = format!("[ACT] {who}timer first run failed: {service_name} (exit {start_code}{commit_note}): {last}");
        let key_sha = commit_sha
            .as_deref()
            .or_else(|| rel.file_name().and_then(|n| n.to_str()))
            .map(crate::release_follower::short)
            .unwrap_or("unknown");
        let key = format!("timer-first-run/{unit}/{key_sha}");
        match host.post_room(room, &text, &key) {
            Ok(()) => failed_notes.push(format!("{service_name} (told {who}in #{room}: {last})")),
            Err(e) => failed_notes.push(format!("{service_name} (notice to #{room} failed: {e}; {who}last: {last})")),
        }
    }
    let mut parts = Vec::new();
    if !ok_units.is_empty() {
        parts.push(format!("started {}", ok_units.join(" ")));
    }
    if !failed_notes.is_empty() {
        parts.push(format!("FAILED {}", failed_notes.join("; ")));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("; timer first runs: {}", parts.join("; "))
    }
}

#[cfg(test)]
mod mark_tests {
    #[test]
    fn a_fragment_under_the_old_first_line_is_still_read() {
        assert_eq!(super::strip_mark("# fleet route unit: a.timer\nbody", "a", "timer"), Some("body"));
        assert_eq!(super::strip_mark("# fleet route unit: a.timer\nbody", "a", "timer"), Some("body"));
    }
}

#[cfg(test)]
mod stale_note_tests {
    use super::*;

    #[test]
    fn the_stale_daemon_note_names_a_unit_once_and_stays_short() {
        let root = std::env::temp_dir().join(format!("stale-note-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (proc_root, estate) = (root.join("proc"), root.join("estate"));
        let (old, live) = ("a".repeat(40), "b".repeat(40));
        fs::create_dir_all(estate.join("releases").join(&old)).unwrap();
        let exe = estate.join("releases").join(&old).join("bin/fabd");
        let mk = |pid: u32, unit: &str| {
            let dir = proc_root.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(&exe, dir.join("exe")).unwrap();
            fs::write(dir.join("cgroup"), format!("0::/user.slice/app.slice/{unit}\n")).unwrap();
        };
        for pid in 100..160 { mk(pid, "fleet-aaa.service"); }
        for n in 0..40 { mk(500 + n, &format!("fleet-check-{n:02}.service")); }
        let said = stale_daemons_note(&proc_root, &estate, &live);
        assert_eq!(said.matches("fleet-aaa.service").count(), 1, "{said}");
        assert!(said.contains("(pid 100 and 59 more)") && said.contains("31 more unit(s)"), "{said}");
        assert!(said.len() < 1000, "{} characters", said.len());
        let _ = fs::remove_dir_all(&root);
    }
}
