//! Release GC custody reference census & `door.gc_auto_apply` policy
//! (Gen3 `scripts/deploy.py`: `_settings_blobs`, `_unit_blobs`, `_git_hook_blobs`,
//! `_overlay_blobs`, `_skills_hub`, `_record_links`, `_seat_move_holds`,
//! `_release_pair`/`_old_half`, and `_do_gc` `door.gc_auto_apply`).

use crate::door::DoorSettings;
use crate::ReleaseError;
use fleetd_infra::fs::read_no_follow;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fleetd_infra::unit_census::{self, MAX_CENSUS_BYTES};
const DEFAULT_INCIDENT_OVERLAY: &str = "incidents.json";
const GIT_HOOKS_TIMEOUT_SECS: u64 = 10;

pub(crate) struct GcHoldCensus {
    pub(crate) settings_blobs: Vec<String>,
    pub(crate) unit_blobs: Vec<String>,
    pub(crate) unit_shas: BTreeSet<String>,
    pub(crate) git_hook_blobs: Vec<String>,
    pub(crate) overlay_blobs: Vec<String>,
    pub(crate) rollback_links: Vec<String>,
    pub(crate) seat_holds: BTreeMap<String, String>,
    /// Releases a pin link names (`pins/`, `seats/`, `front-seats/` under any link root): rule 3.
    pub(crate) pin_links: BTreeSet<String>,
    /// Releases any other link names: a top-level estate link (`current`, `front`, `bin`, `live`, `<sha>`) under any
    /// link root, or an entry of `~/.local/bin`, each with the link that names it.
    pub(crate) link_holds: BTreeMap<String, String>,
}

fn census_err(what: impl std::fmt::Display) -> ReleaseError {
    ReleaseError::Blocked(format!("GC reference census unreadable: {what}"))
}

fn is_absent(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

/// `link_roots`: every estate whose links can name a release of `channel_root`, the collected estate first. Since the 12-07
/// cutover the door's estate (`artifacts/fleet`: `front-seats/`, `current`, `bin`) links into the Gen5 folder, so each
/// folder's pass reads both estates' links (12-12 02:30Z: the gen5 pass read only its own and trashed the release
/// `front-seats/cred-steward-seat-next` named; every hook on that seat failed until the link was repointed).
pub(crate) fn collect_census(
    estate_root: &Path,
    channel_root: &Path,
    settings: &DoorSettings,
    link_roots: &[&Path],
) -> Result<GcHoldCensus, ReleaseError> {
    let fleet_global = resolve_fleet_global(settings);
    let fab_global = resolve_fab_global(settings);
    let (unit_blobs, unit_shas) = collect_unit_holds(settings)?;
    let mut roots: Vec<&Path> = vec![estate_root];
    roots.extend(link_roots.iter().copied().filter(|r| *r != estate_root));
    let (pin_links, link_holds) = collect_link_holds(&roots, channel_root, settings)?;
    let mut seat_holds = BTreeMap::new();
    for root in &roots {
        for (sha, why) in collect_seat_move_holds(root, channel_root, settings)? {
            seat_holds.entry(sha).or_insert(why);
        }
    }
    Ok(GcHoldCensus {
        pin_links,
        link_holds,
        settings_blobs: collect_settings_blobs(fleet_global.as_deref())?,
        unit_blobs,
        unit_shas,
        git_hook_blobs: collect_git_hook_blobs(fleet_global.as_deref())?,
        overlay_blobs: collect_overlay_blobs(fleet_global.as_deref())?,
        rollback_links: collect_rollback_links(fab_global.as_deref())?,
        seat_holds,
    })
}

/// The release a link names in `channel_root`: where it resolves (through any chain: `front-seats/<seat> -> gen5/live ->
/// releases/<sha>`), else a `<releases_dir>/<sha>` its own target names, so a dangling link to a release already on the
/// shelf, or one into the other folder, still holds that sha (fail-closed: a hold too many costs a release's disk for a day).
fn link_release(link: &Path, releases_real: &Path, settings: &DoorSettings) -> Option<String> {
    let sha_len = settings.release_sha_hex_len;
    if let Some(sha) = fs::canonicalize(link)
        .ok()
        .and_then(|real| real.strip_prefix(releases_real).ok().and_then(|rel| rel.components().next()).and_then(|c| match c {
            Component::Normal(s) => s.to_str().map(str::to_owned),
            _ => None,
        }))
        .filter(|s| crate::door::is_release_name(s, sha_len))
    {
        return Some(sha);
    }
    let target = fs::read_link(link).ok()?;
    let parts: Vec<&str> = target.components().filter_map(|c| match c {
        Component::Normal(s) => s.to_str(),
        _ => None,
    }).collect();
    parts.windows(2).rev().find_map(|w| {
        (w[0] == settings.releases_dir && crate::door::is_release_name(w[1], sha_len)).then(|| w[1].to_owned())
    })
}

/// gen3 `_gc_held` (deploy.py:10706, `_link_release_target` over pins/, seats/ and front-seats/), over every link root,
/// plus each root's top-level links and `~/.local/bin`. Reads link targets one directory deep, never walks a tree;
/// a link directory that will not list refuses the pass.
fn collect_link_holds(
    roots: &[&Path],
    channel_root: &Path,
    settings: &DoorSettings,
) -> Result<(BTreeSet<String>, BTreeMap<String, String>), ReleaseError> {
    let releases_real = fs::canonicalize(channel_root).unwrap_or_else(|_| channel_root.to_path_buf());
    let is_link = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    let (mut pins, mut links) = (BTreeSet::new(), BTreeMap::new());
    let mut read_dir_links = |dir: &Path, pin: bool| -> Result<(), ReleaseError> {
        for name in list_sorted_names(dir)?.unwrap_or_default() {
            let p = dir.join(&name);
            if !is_link(&p) {
                continue;
            }
            if let Some(sha) = link_release(&p, &releases_real, settings) {
                if pin {
                    pins.insert(sha);
                } else {
                    links.entry(sha).or_insert_with(|| format!("link {}", p.display()));
                }
            }
        }
        Ok(())
    };
    for root in roots {
        read_dir_links(root, false)?;
        for dir in [&settings.pins_dir, &settings.seats_dir, &settings.front_pins_dir] {
            read_dir_links(&root.join(dir), true)?;
        }
    }
    if let Some(home) = env_non_empty("HOME") {
        read_dir_links(&Path::new(&home).join(".local/bin"), false)?;
    }
    Ok((pins, links))
}

/// A door setting's host override: `<fleet_global>/settings.json` through its `--until` deadline (gen3 `_door_setting`),
/// None when the host sets none. An unreadable or corrupt `settings.json` refuses fail-closed.
pub(crate) fn door_setting_override(settings: &DoorSettings, key: &str) -> Result<Option<Value>, ReleaseError> {
    let doc = match resolve_fleet_settings_path(settings) {
        Some(path) => read_optional_json_object(&path, "settings")?,
        None => None,
    };
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(f64::NAN, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    Ok(doc.as_ref().and_then(|d| fleetd_infra::settings_until::over(d, key, now)).cloned())
}

/// The Gen5 follower's estate (`release.gen5_follow.estate_root`) when this host's fleet global names one with a `live`
/// link: the folder `fab release follow --channel gen5` mints into, `releases/<sha>` beside `live` and the follow state.
pub fn gen5_estate_root(settings: &DoorSettings) -> Option<PathBuf> {
    let global = resolve_fleet_global(settings)?;
    let root = crate::gen5follow::estate_root(&global);
    fs::symlink_metadata(root.join(crate::gen5follow::LIVE_LINK)).is_ok().then_some(root)
}

/// What holds a release in the Gen5 estate beyond the door's census: `live`; while a post-flip watch is armed, the
/// watched release and the pre-flip one it reverts to (`follow-state.json` `watch.sha`/`watch.previous`); while an
/// activation is pending, both its ends (`follow-activation.json` `from`/`to`); and a top-level estate link naming a
/// release (`<estate>/<sha> -> releases/<sha>`). A state file that will not read refuses the pass fail-closed.
pub(crate) fn gen5_holds(root: &Path, sha_len: usize) -> Result<BTreeMap<String, Vec<String>>, ReleaseError> {
    let mut holds: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let releases = root.join("releases");
    let named = |target: &Path| -> Option<String> {
        let rel = target.strip_prefix("releases").ok().or_else(|| target.strip_prefix(&releases).ok())?;
        let name = rel.to_str()?.trim_end_matches('/');
        crate::door::is_release_name(name, sha_len).then(|| name.to_owned())
    };
    let mut hold = |sha: Option<String>, why: &str| {
        if let Some(sha) = sha.filter(|s| crate::door::is_release_name(s, sha_len)) {
            let v = holds.entry(sha).or_default();
            if !v.iter().any(|w| w == why) {
                v.push(why.to_owned());
            }
        }
    };
    for entry in fs::read_dir(root).map_err(|e| census_err(format!("{}: {e}", root.display())))? {
        let entry = entry.map_err(|e| census_err(format!("{}: {e}", root.display())))?;
        let Ok(target) = fs::read_link(entry.path()) else { continue };
        let why = if entry.file_name() == crate::gen5follow::LIVE_LINK { "gen5-live" } else { "estate-link" };
        hold(named(&target), why);
    }
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    if let Some(state) = read_optional_json_object(&root.join("follow-state.json"), "release follow state")? {
        if let Some(watch) = state.get("watch").filter(|w| !w.is_null()) {
            hold(text(watch, "sha"), "gen5-watch");
            hold(text(watch, "previous"), "gen5-watch-previous");
        }
    }
    let activation = root.join("follow-activation.json");
    match read_no_follow(&activation, MAX_CENSUS_BYTES, false) {
        Ok((bytes, _)) => {
            let doc: Value = serde_json::from_slice(&bytes)
                .map_err(|e| census_err(format!("release activation {} won't read: {e}", activation.display())))?;
            hold(text(&doc, "from"), "gen5-activation");
            hold(text(&doc, "to"), "gen5-activation");
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(census_err(format!("release activation {} won't read: {e}", activation.display()))),
    }
    Ok(holds)
}

/// Whether the scheduled release gc collects: `door.gc_auto_apply` as `fleet settings get` reads it, the host override
/// in `<fleet_global>/settings.json` through its `--until` deadline, else the shipped catalog's default (true), as gen3's
/// `_door_setting` read it (the override over the door tree's shipped default). Only exact JSON `true` collects: `false` or
/// any non-bool reports. An unreadable or corrupt `settings.json` refuses fail-closed. 12-11 hub: this read the raw file
/// only, so an unset key reported every hour while `fleet settings get` said True, and 105 releases (13.8 GB) piled up.
pub fn gc_auto_apply_enabled(settings: &DoorSettings) -> Result<bool, ReleaseError> {
    const KEY: &str = "door.gc_auto_apply";
    let value = match door_setting_override(settings, KEY)? {
        Some(v) => v,
        None => fleetd_store::settings::catalog::Catalog::shipped_fleet()
            .default_of(KEY)
            .map(fleetd_store::settings::val::to_serde)
            .ok_or_else(|| census_err(format!("the shipped catalog has no {KEY}")))?,
    };
    Ok(value == Value::Bool(true))
}

/// Kept-pair old-half map (`old_sha -> parent_sha`) for releases kept by primary custody
/// (Gen3 `scripts/deploy.py` `_release_pair` + `_old_half`).
pub(crate) fn held_old_halves(
    candidates: &[(String, PathBuf, Option<u64>)],
    kept: &BTreeSet<String>,
    settings: &DoorSettings,
) -> Result<BTreeMap<String, String>, ReleaseError> {
    let mut held = BTreeMap::new();
    for (sha, release_dir, _) in candidates {
        if !kept.contains(sha) {
            continue;
        }
        let routes_path = release_dir.join("routes.json");
        match fs::symlink_metadata(&routes_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(census_err(format!("{}: {e}", routes_path.display()))),
            Ok(_) => {}
        }
        let (bytes, _) = read_no_follow(&routes_path, MAX_CENSUS_BYTES, false)
            .map_err(|e| census_err(format!("{}: {e}", routes_path.display())))?;
        let mut doc: Value = serde_json::from_slice(&bytes)
            .map_err(|e| census_err(format!("{}: {e}", routes_path.display())))?;
        let routes_obj = doc
            .as_object_mut()
            .ok_or_else(|| census_err(format!("{} is not a JSON object", routes_path.display())))?;
        let manifest_path = release_dir.join(&settings.manifest_filename);
        if let Some(m_obj) = read_optional_json_object(&manifest_path, "manifest")? {
            if let Some(pin) = m_obj.get("old_release").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                if let Some(old_obj) = routes_obj.get_mut("old_release").and_then(Value::as_object_mut) {
                    old_obj.insert("commit".to_owned(), Value::String(pin.to_owned()));
                }
            }
        }
        if let Some(old_sha) = routes_obj
            .get("old_release")
            .and_then(Value::as_object)
            .and_then(|o| o.get("commit"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            held.entry(old_sha.to_owned()).or_insert_with(|| sha.clone());
        }
    }
    Ok(held)
}

/// Exact path boundary match (`path == release || path.starts_with("<release>/")`).
pub(crate) fn path_names_release(path: &str, release: &str) -> bool {
    path == release || path.strip_prefix(release).is_some_and(|rest| rest.starts_with('/'))
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn expand_home(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = env_non_empty("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if raw == "~" {
        if let Some(home) = env_non_empty("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(raw)
}

fn resolve_fleet_settings_path(settings: &DoorSettings) -> Option<PathBuf> {
    if !settings.fleet_settings_path.trim().is_empty() {
        return Some(expand_home(settings.fleet_settings_path.trim()));
    }
    resolve_fleet_global(settings).map(|g| g.join("settings.json"))
}

pub(crate) fn resolve_fleet_global(settings: &DoorSettings) -> Option<PathBuf> {
    if !settings.fleet_settings_path.trim().is_empty() {
        return expand_home(settings.fleet_settings_path.trim()).parent().map(Path::to_path_buf);
    }
    env_non_empty("FLEET_HOME")
        .or_else(|| env_non_empty("MELD_HOME"))
        .map(|h| PathBuf::from(h).join("_global"))
        .or_else(|| env_non_empty("HOME").map(|h| PathBuf::from(h).join(".fleet/_global")))
}

fn resolve_fab_global(settings: &DoorSettings) -> Option<PathBuf> {
    if !settings.fab_settings_path.trim().is_empty() {
        return expand_home(settings.fab_settings_path.trim()).parent().map(Path::to_path_buf);
    }
    fleetd_infra::fabhome::fab_home().map(|h| h.join("_global"))
}

fn resolve_unit_dir(settings: &DoorSettings) -> PathBuf {
    let raw = if settings.unit_dir.trim().is_empty() || settings.unit_dir == DoorSettings::DEFAULT_UNIT_DIR {
        env_non_empty("FLEET_USER_UNIT_DIR").unwrap_or_else(|| DoorSettings::DEFAULT_UNIT_DIR.to_owned())
    } else {
        settings.unit_dir.clone()
    };
    expand_home(&raw)
}

fn resolve_host_data_roots() -> Vec<PathBuf> {
    if let Some(explicit) = env_non_empty("ORCA_USER_DATA_PATH") {
        return vec![expand_home(&explicit)];
    }
    if let Some(xdg) = env_non_empty("XDG_CONFIG_HOME") {
        return vec![expand_home(&xdg).join("orca")];
    }
    env_non_empty("HOME").map(|h| vec![PathBuf::from(h).join(".config/orca")]).unwrap_or_default()
}

fn list_sorted_names(dir: &Path) -> Result<Option<Vec<String>>, ReleaseError> {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if is_absent(&e) => return Ok(None),
        Err(e) => return Err(census_err(format!("{}: {e}", dir.display()))),
    };
    let mut names = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|e| census_err(format!("{}: {e}", dir.display())))?;
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(Some(names))
}

fn read_census_text(path: &Path) -> Result<Option<String>, ReleaseError> {
    unit_census::text(path).map_err(|e| census_err(format!("{}: {e}", path.display())))
}

fn read_optional_json_object(path: &Path, label: &str) -> Result<Option<Map<String, Value>>, ReleaseError> {
    let (bytes, _) = match read_no_follow(path, MAX_CENSUS_BYTES, false) {
        Ok(got) => got,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(census_err(format!("{label} {} won't read: {e}", path.display()))),
    };
    let doc: Value = serde_json::from_slice(&bytes)
        .map_err(|e| census_err(format!("{label} {} won't read: {e}", path.display())))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| census_err(format!("{label} {} is not a JSON object", path.display())))?;
    Ok(Some(obj.clone()))
}

#[derive(Clone, Copy)]
enum SettingsBaseKind {
    Seats,
    DefaultClaude,
    ManagedClaude,
    HostRoot,
}

fn collect_settings_blobs(fleet_global: Option<&Path>) -> Result<Vec<String>, ReleaseError> {
    let mut bases: Vec<(PathBuf, SettingsBaseKind)> = Vec::new();
    if let Some(fg) = fleet_global {
        bases.push((fg.join("seats"), SettingsBaseKind::Seats));
    }
    if let Some(cred) = env_non_empty("FLEET_CREDENTIAL_HOME").or_else(|| env_non_empty("HOME")) {
        let cred_path = expand_home(&cred);
        bases.push((cred_path.join(".claude"), SettingsBaseKind::DefaultClaude));
        bases.push((cred_path.join(".claude-homes"), SettingsBaseKind::ManagedClaude));
    }
    for hr in resolve_host_data_roots() {
        bases.push((hr, SettingsBaseKind::HostRoot));
    }
    let mut blobs = Vec::new();
    let mut seen = BTreeSet::new();
    for (base, kind) in bases {
        walk_settings_dir(&base, &base, kind, 0, &mut seen, &mut blobs)?;
    }
    Ok(blobs)
}

fn walk_settings_dir(
    base: &Path,
    here: &Path,
    kind: SettingsBaseKind,
    depth: usize,
    seen: &mut BTreeSet<PathBuf>,
    blobs: &mut Vec<String>,
) -> Result<(), ReleaseError> {
    let real = match fs::canonicalize(here) {
        Ok(r) => r,
        Err(e) if is_absent(&e) => return Ok(()),
        Err(e) => return Err(census_err(format!("{}: {e}", here.display()))),
    };
    if !real.is_dir() || !seen.insert(real) {
        return Ok(());
    }
    let Some(names) = list_sorted_names(here)? else {
        return Ok(());
    };
    let is_config = match kind {
        SettingsBaseKind::DefaultClaude => here == base,
        SettingsBaseKind::Seats => here.file_name().and_then(|n| n.to_str()) == Some("claude"),
        SettingsBaseKind::ManagedClaude => here != base,
        SettingsBaseKind::HostRoot => true,
    };
    let mut subdirs = Vec::new();
    for leaf in names {
        let path = here.join(&leaf);
        if path.is_dir() {
            if !leaf.starts_with('.') {
                subdirs.push(path);
            }
            continue;
        }
        let is_settings = match kind {
            SettingsBaseKind::DefaultClaude if here == base => {
                leaf.starts_with("settings") && leaf.ends_with(".json")
            }
            _ => leaf == "settings.json",
        };
        if leaf == "launch.sh" || (is_config && is_settings) {
            if let Some(text) = read_census_text(&path)? {
                blobs.push(text);
            }
        }
    }
    let descend = match kind {
        SettingsBaseKind::HostRoot => depth < 3,
        _ => !is_config,
    };
    if descend {
        for sub in subdirs {
            walk_settings_dir(base, &sub, kind, depth + 1, seen, blobs)?;
        }
    }
    Ok(())
}

fn extract_hex_shas(text: &str, sha_len: usize, out: &mut BTreeSet<String>) {
    if sha_len == 0 { return; }
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_hexdigit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_hexdigit() { i += 1; }
            if i - start == sha_len && bytes[start..i].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                out.insert(text[start..i].to_owned());
            }
        } else {
            i += 1;
        }
    }
}

fn collect_unit_holds(settings: &DoorSettings) -> Result<(Vec<String>, BTreeSet<String>), ReleaseError> {
    let unit_dir = resolve_unit_dir(settings);
    let home = env_non_empty("HOME");
    let (mut out, mut shas) = (Vec::new(), BTreeSet::new());
    for (real, joined) in unit_census::blobs(&unit_dir).map_err(|e| census_err(format!("{}: {e}", unit_dir.display())))? {
        let source = real.to_string_lossy().into_owned();
        extract_hex_shas(&source, settings.release_sha_hex_len, &mut shas);
        out.push(source);
        extract_hex_shas(&joined, settings.release_sha_hex_len, &mut shas);
        if let Some(h) = home.as_deref().filter(|_| joined.contains("%h")) { out.push(joined.replace("%h", h)); }
        out.push(joined);
    }
    Ok((out, shas))
}

fn collect_git_hook_blobs(fleet_global: Option<&Path>) -> Result<Vec<String>, ReleaseError> {
    let Some(fg) = fleet_global else {
        return Ok(Vec::new());
    };
    // Through the front's file link when the fleet global is a front's root (fleetd_infra::fs::shared_target).
    let named = fg.join("registry.json");
    let reg_path = fleetd_infra::fs::shared_target(&named).map_err(|e| census_err(format!("registry {} won't resolve: {e}", named.display())))?;
    let Some(doc) = read_optional_json_object(&reg_path, "registry")? else {
        return Ok(Vec::new());
    };
    let projects = doc
        .get("projects")
        .and_then(Value::as_object)
        .ok_or_else(|| census_err(format!("registry {} has no projects table", reg_path.display())))?;
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for (name, rec) in projects {
        let Some(obj) = rec.as_object() else { continue };
        if obj.get("retired").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(proj_path) = obj.get("path").and_then(Value::as_str).filter(|p| Path::new(p).is_dir()) else {
            continue;
        };
        let mut cmd = Command::new("git");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-C", proj_path, "rev-parse", "--path-format=absolute", "--git-path", "hooks"]);
        let got = fleetd_infra::child::bounded(&mut cmd, None, Duration::from_secs(GIT_HOOKS_TIMEOUT_SECS))
            .map_err(|e| census_err(format!("{name}'s hooks dir: {e}")))?;
        if !got.finished() {
            return Err(census_err(format!("{name}'s hooks dir timed out")));
        }
        if !got.ok() {
            continue;
        }
        let hooks_str = got.out_text().trim().to_owned();
        if hooks_str.is_empty() {
            continue;
        }
        let hooks_dir = PathBuf::from(&hooks_str);
        if !hooks_dir.is_dir() {
            continue;
        }
        let real_hooks = fs::canonicalize(&hooks_dir).unwrap_or_else(|_| hooks_dir.clone());
        if !seen.insert(real_hooks) {
            continue;
        }
        for leaf in list_sorted_names(&hooks_dir)?.unwrap_or_default() {
            let hook_path = hooks_dir.join(&leaf);
            if leaf.ends_with(".sample") || !hook_path.is_file() {
                continue;
            }
            if let Some(text) = read_census_text(&hook_path)? {
                let code: Vec<&str> = text.lines().filter(|l| !l.trim_start().starts_with('#')).collect();
                out.push(code.join("\n"));
            }
        }
    }
    Ok(out)
}

fn collect_overlay_blobs(fleet_global: Option<&Path>) -> Result<Vec<String>, ReleaseError> {
    let Some(fg) = fleet_global else {
        return Ok(Vec::new());
    };
    let mut overlay_name = DEFAULT_INCIDENT_OVERLAY.to_owned();
    if let Some(flat) = read_optional_json_object(&fg.join("settings.json"), "settings")? {
        if let Some(val) = flat.get("incidents.overlay_file") {
            let name = val
                .as_str()
                .ok_or_else(|| census_err(format!("incidents.overlay_file is not a file name: {val}")))?;
            overlay_name = name.to_owned();
        }
    }
    if overlay_name.is_empty() || overlay_name.contains('/') || overlay_name == "." || overlay_name == ".." {
        return Err(census_err(format!("incidents.overlay_file is invalid: {overlay_name:?}")));
    }
    let overlay_path = fg.join(&overlay_name);
    let Some(doc) = read_optional_json_object(&overlay_path, "incident overlay")? else {
        return Ok(Vec::new());
    };
    let Some(rows) = doc.get("incidents") else {
        return Ok(Vec::new());
    };
    let rows_obj = rows
        .as_object()
        .ok_or_else(|| census_err(format!("{}: its incidents are not rows", overlay_path.display())))?;
    let mut out = Vec::new();
    for row in rows_obj.values() {
        if row.is_null() {
            continue;
        }
        let row_obj = row
            .as_object()
            .ok_or_else(|| census_err(format!("{}: its incidents are not rows", overlay_path.display())))?;
        out.push(serde_json::to_string(row_obj.get("probe").unwrap_or(&Value::Null))?);
    }
    Ok(out)
}

fn resolve_skills_hub(fab_global: Option<&Path>) -> Result<Option<PathBuf>, ReleaseError> {
    for key in ["FLEET_SKILLS_CANONICAL", "MELD_SKILLS_CANONICAL"] {
        if let Some(val) = env_non_empty(key) {
            let p = expand_home(&val);
            return Ok(Some(fs::canonicalize(&p).unwrap_or(p)));
        }
    }
    let Some(fg) = fab_global else {
        return Ok(None);
    };
    let auth_path = fg.join("registry-authored.json");
    let Some(doc) = read_optional_json_object(&auth_path, "registry-authored")? else {
        return Ok(None);
    };
    let Some(host_val) = doc.get("host") else {
        return Ok(None);
    };
    let host = host_val
        .as_object()
        .ok_or_else(|| census_err(format!("{}: its host is not an object", auth_path.display())))?;
    match host.get("skills_canonical") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => {
            let p = expand_home(s);
            Ok(Some(fs::canonicalize(&p).unwrap_or(p)))
        }
        Some(Value::String(_)) => Ok(None),
        Some(_) => Err(census_err(format!("{}: its skills_canonical is not a path", auth_path.display()))),
    }
}

fn collect_rollback_links(fab_global: Option<&Path>) -> Result<Vec<String>, ReleaseError> {
    let Some(hub) = resolve_skills_hub(fab_global)? else {
        return Ok(Vec::new());
    };
    let trash = hub.join(".trash");
    let Some(leaves) = list_sorted_names(&trash)? else {
        return Ok(Vec::new());
    };
    let mut links = Vec::new();
    for leaf in leaves.into_iter().filter(|l| l.starts_with("skills-install-") && l.ends_with(".json")) {
        let path = trash.join(&leaf);
        let Some(doc) = read_optional_json_object(&path, "rollback record")? else {
            continue;
        };
        if let Some(fmt) = doc.get("format").filter(|f| f.as_i64() != Some(1)) {
            return Err(census_err(format!("rollback record {} format {fmt} is not 1", path.display())));
        }
        let entries_arr = doc
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| census_err(format!("rollback record {} entries are not rows", path.display())))?;
        for entry_val in entries_arr {
            let entry = entry_val
                .as_object()
                .ok_or_else(|| census_err(format!("rollback record {} entries are not rows", path.display())))?;
            for key in ["old", "want", "trash"] {
                let Some(val) = entry.get(key).filter(|v| !v.is_null()) else {
                    continue;
                };
                let link = val
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| census_err(format!("rollback record {} {key} is not a path", path.display())))?;
                links.push(norm_path(&hub, link));
            }
        }
    }
    Ok(links)
}

fn norm_path(base: &Path, rel: &str) -> String {
    let joined = base.join(rel);
    let mut parts: Vec<Component<'_>> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(parts.last(), Some(Component::Normal(_))) {
                    parts.pop();
                } else if !matches!(parts.last(), Some(Component::RootDir)) {
                    parts.push(comp);
                }
            }
            other => parts.push(other),
        }
    }
    parts.iter().collect::<PathBuf>().display().to_string()
}

/// gen3 move_seat's records (`<estate>/seat-moves/<seat>.json`), and beside them the door's own seat pin records.
pub const SEAT_MOVES_DIR: &str = "seat-moves";
/// The door's own seat pin record: `<estate>/seat-moves/<seat>.gen5-hook-pin.json` (`{target, prior_link, at, actor}`,
/// both links written as they sit in `<estate>/<front pins dir>/`).
pub const SEAT_PIN_RECORD_SUFFIX: &str = ".gen5-hook-pin.json";

fn collect_seat_move_holds(
    estate_root: &Path,
    channel_root: &Path,
    settings: &DoorSettings,
) -> Result<BTreeMap<String, String>, ReleaseError> {
    let mut held = BTreeMap::new();
    let releases_real = fs::canonicalize(channel_root).unwrap_or_else(|_| channel_root.to_path_buf());
    let into_release = |target: &Path| -> Option<String> {
        let real = fs::canonicalize(target).ok()?;
        let rel = real.strip_prefix(&releases_real).ok()?;
        match rel.components().next()? {
            Component::Normal(s) => s.to_str().map(str::to_owned),
            _ => None,
        }
    };
    let seat_path_base = estate_root.join("seat-path");
    if let Some(seats) = list_sorted_names(&seat_path_base)? {
        for seat_name in seats {
            let seat = seat_path_base.join(&seat_name);
            if !seat.is_dir() {
                continue;
            }
            for leaf in list_sorted_names(&seat)?.unwrap_or_default() {
                let p = seat.join(&leaf);
                if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                    if let Some(sha) = into_release(&p) {
                        held.entry(sha).or_insert_with(|| "seat-path".to_owned());
                    }
                }
            }
        }
    }
    let moves_base = estate_root.join(SEAT_MOVES_DIR);
    if let Some(records) = list_sorted_names(&moves_base)? {
        for rec_name in records.into_iter().filter(|n| n.ends_with(".json")) {
            let p = moves_base.join(&rec_name);
            if !p.is_file() {
                continue;
            }
            let Some(doc) = read_optional_json_object(&p, "seat move record")? else {
                continue;
            };
            for key in ["release", "old"] {
                match doc.get(key) {
                    None | Some(Value::Null) => {}
                    Some(Value::String(s)) if !s.is_empty() && !s.contains('/') && s != "." && s != ".." => {
                        held.entry(s.clone()).or_insert_with(|| "seat-move".to_owned());
                    }
                    Some(Value::String(_)) => {}
                    Some(other) => return Err(census_err(format!("seat move record {} {key} is {other}", p.display()))),
                }
            }
            // The door's own seat pin record: the link it wrote and the link it replaced, each as it sits in the pin dir.
            for key in ["target", "prior_link"] {
                match doc.get(key) {
                    None | Some(Value::Null) => {}
                    Some(Value::String(link)) if !link.is_empty() => {
                        if let Some(sha) = into_release(&estate_root.join(&settings.front_pins_dir).join(link)) {
                            held.entry(sha).or_insert_with(|| "seat-pin".to_owned());
                        }
                    }
                    Some(other) => return Err(census_err(format!("seat pin record {} {key} is {other}", p.display()))),
                }
            }
            if let Some(prior_val) = doc.get("prior").filter(|v| !v.is_null()) {
                let prior = prior_val
                    .as_object()
                    .ok_or_else(|| census_err(format!("seat move record {} prior is not an object", p.display())))?;
                for (dir, link_val) in prior {
                    let Some(val) = Some(link_val).filter(|v| !v.is_null()) else { continue };
                    let link = val
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| census_err(format!("seat move record {} prior {dir} is invalid", p.display())))?;
                    if let Some(sha) = into_release(&estate_root.join(dir).join(link)) {
                        held.entry(sha).or_insert_with(|| "seat-move".to_owned());
                    }
                }
            }
        }
    }
    Ok(held)
}

#[cfg(test)]
mod seat_record_tests {
    use super::*;

    /// gen3 move_seat's full record and the door's own seat pin record beside it: the census holds what each names.
    #[test]
    fn the_census_holds_a_gen3_move_record_and_the_doors_seat_pin_record() {
        let n = fleetd_infra::crypto::random_bytes::<6>().map(|b| fleetd_infra::crypto::hex_encode(&b)).unwrap();
        let estate = std::env::temp_dir().join(format!("g5-seat-holds-{n}"));
        let sha = |c: char| c.to_string().repeat(40);
        for c in ['a', 'b', 'c', 'd', 'e'] {
            fs::create_dir_all(estate.join("releases").join(sha(c))).unwrap();
        }
        for d in ["front-seats", "pins", "seats", SEAT_MOVES_DIR] {
            fs::create_dir_all(estate.join(d)).unwrap();
        }
        let moves = estate.join(SEAT_MOVES_DIR);
        fs::write(moves.join("seat-g.json"), serde_json::to_vec(&serde_json::json!({
            "release": sha('a'), "old": null, "seat": "seat-g",
            "prior": {"front-seats": format!("../releases/{}", sha('b')), "pins": null, "seats": null}, "snapshots": [],
        })).unwrap()).unwrap();
        fs::write(moves.join(format!("seat-g{SEAT_PIN_RECORD_SUFFIX}")), serde_json::to_vec(&serde_json::json!({
            "seat": "seat-g", "target": format!("../releases/{}", sha('c')), "prior_link": format!("../releases/{}", sha('d')),
            "at": 1, "actor": "x",
        })).unwrap()).unwrap();
        // A retired door record is no longer read.
        fs::write(moves.join(format!("seat-g{SEAT_PIN_RECORD_SUFFIX}.retired-5")), serde_json::to_vec(&serde_json::json!({
            "target": format!("../releases/{}", sha('e')),
        })).unwrap()).unwrap();
        let held = collect_seat_move_holds(&estate, &estate.join("releases"), &DoorSettings::default()).unwrap();
        let _ = fs::remove_dir_all(&estate);
        assert_eq!(held.get(&sha('a')).map(String::as_str), Some("seat-move"), "{held:?}");
        assert_eq!(held.get(&sha('b')).map(String::as_str), Some("seat-move"), "{held:?}");
        assert_eq!(held.get(&sha('c')).map(String::as_str), Some("seat-pin"), "{held:?}");
        assert_eq!(held.get(&sha('d')).map(String::as_str), Some("seat-pin"), "{held:?}");
        assert!(!held.contains_key(&sha('e')), "{held:?}");
    }
}
