//! A RAIL IS NEVER DOWNGRADED. A rail declaration (`fab.guard.profile=rail`) or an installed rail (installed_profile: a
//! managed reference-transaction or post-checkout, a managed commit-msg that is not a leak one, a managed pre-commit that is
//! not a leak profile's, a scanner shelf carrying a rail scanner) refuses the install; its original owner cures it.
//!
//! PUSH-TESTS IS NEVER DROPPED SILENTLY. In any profile, a chain whose pre-push runs the push-tests rung is never replaced by
//! one that does not: the rail profile requires the rung of every pre-push it writes (RAIL_RUNGS), and the leak profile, whose
//! pre-push runs no trunk rung, refuses such a chain unless `--downgrade-push-tests` asks for the drop by name. The drop then
//! keeps the dropped hook as `pre-push.push-tests-preimage` and appends a line to `guard-downgrades.log` beside it. A chain
//! behind the land door's `core.hooksPath` loses nothing: the door runs the rung itself.


use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;

use super::git::Repo;
use super::hooks;

const USAGE: &str = "usage: fleetd commit-guard install [--repo DIR]... [--registered] [--repos-from FILE] [--list | --apply] [--profile leak|rail] [--downgrade-push-tests]";
const SELECTORS: [&str; 12] = ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_CONFIG", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT", "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM", "GIT_NAMESPACE"];
const LAND_DOOR_HEADER: &str = "# scripts/land-door-hook: the client half of fleet's land door.";

/// The settings the render bakes, read once.
pub struct Baked {
    pub allowed: Vec<String>,
    pub patterns: String,
    pub admit: String,
    pub freeze: bool,
    pub catch_up: u64,
    pub edit_checks_timeout: u64,
    pub private_name_min_len_in_code: usize,
    pub notes: hooks::Notes,
    pub land_mains: String,
}

pub(crate) fn selector(env: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    SELECTORS.into_iter().find(|key| match env(key) {
        None => false,
        Some(v) if matches!(*key, "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM") => std::fs::canonicalize(&v).map_or(true, |p| p != Path::new("/dev/null")),
        Some(v) if *key == "GIT_CONFIG_COUNT" => v != "0",
        Some(_) => true,
    })
}

fn json_of(v: &fleetd_infra::pyjson::PyJson) -> serde_json::Value {
    serde_json::from_str(&fleetd_infra::pyjson::dumps(v)).unwrap_or(serde_json::Value::Null)
}

/// The fab settings product over this fleet home, and the project `top` serves (None: no registered project).
fn product(global: &Path, fab_home: &Path, top: &Path) -> Result<(Product, Option<String>), String> {
    let project = fleetd_infra::routeread::project_of(top, &global.join("registry.json"))?;
    Ok((Product::fab(fab_home, Some(global), Catalog::shipped_fab()), project))
}

fn hardcode_repo_rung_file(global: &Path, fab_home: &Path, top: &Path) -> Result<String, String> {
    let (fab, project) = product(global, fab_home, top)?;
    let val = fab
        .lookup("hardcode.repo_rung_file", project.as_deref())
        .map(|(v, _)| json_of(&v))
        .ok_or_else(|| "settings authority UNKNOWN for hardcode.repo_rung_file".to_owned())?;
    val.as_str()
        .map(|s| s.trim().to_owned())
        .ok_or_else(|| "hardcode.repo_rung_file UNKNOWN".to_owned())
}

/// Read what the render bakes.
pub fn baked(global: &Path, fab_home: &Path, repo: &Repo, top: &Path) -> Result<Baked, String> {
    let (fab, project) = product(global, fab_home, top)?;
    let get = |key: &str| fab.lookup(key, project.as_deref()).map(|(v, _)| json_of(&v)).ok_or_else(|| format!("settings authority UNKNOWN for {key}"));
    let allowed = get(super::identity::SETTING_KEY)?;
    let mut allowed: Vec<String> = allowed.as_array().ok_or("identity settings UNKNOWN")?.iter()
        .map(|v| v.as_str().map(str::to_owned).ok_or("identity settings UNKNOWN")).collect::<Result<_, _>>()?;
    if allowed.is_empty() {
        let o = repo.git(&["var", "GIT_AUTHOR_IDENT"]);
        let ident = o.text();
        let end = ident.rfind('>').filter(|_| o.ok()).ok_or("git names no author identity to seed this installation with; set user.name and user.email")?;
        allowed.push(ident[..=end].to_owned());
    }
    let patterns = get("secret_guard.patterns")?.as_str().ok_or("secret_guard.patterns UNKNOWN")?.to_owned();
    fleetd_infra::regex::secret_patterns(&patterns)?;
    let admit = get("secret_guard.admit_file")?.as_str().ok_or("secret_guard.admit_file UNKNOWN")?.to_owned();
    const EDIT_CHECKS_TIMEOUT_S: u64 = 30;
    const COMMIT_NOTES_CARRY: &str = "clones";
    let freeze = get("pushhook.freeze_hooks_dir")?.as_bool().ok_or("pushhook.freeze_hooks_dir UNKNOWN")?;
    let catch_up = get("shared_history.catch_up_timeout_s")?.as_u64().ok_or("shared_history.catch_up_timeout_s UNKNOWN")?;
    let edit_checks_timeout = EDIT_CHECKS_TIMEOUT_S;
    let private_name_min_len_in_code = get("private_names.min_len_in_code")?
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or("private_names.min_len_in_code UNKNOWN")?;
    let text = |key: &str| get(key)?.as_str().map(str::to_owned).ok_or_else(|| format!("{key} UNKNOWN"));
    let notes = hooks::Notes {
        on: get("work.commit_notes")?.as_bool().ok_or("work.commit_notes UNKNOWN")?,
        reference: text("work.commit_notes_ref")?,
        carry: COMMIT_NOTES_CARRY.to_owned(),
    };
    let land_mains = canonicalize_missing(&global.join("land").join("mains")).map_or_else(|_| String::new(), |p| p.to_string_lossy().into_owned());
    Ok(Baked { allowed, patterns, admit, freeze, catch_up, edit_checks_timeout, private_name_min_len_in_code, notes, land_mains })
}

/// Canonicalize `path`, or on `NotFound` walk up to the nearest existing ancestor (failing closed on dangling symlinks)
/// and re-append the missing tail components.
fn canonicalize_missing(path: &Path) -> std::io::Result<PathBuf> {
    let mut cur = path;
    let mut tail = Vec::new();
    loop {
        match std::fs::canonicalize(cur) {
            Ok(mut base) => {
                for seg in tail.into_iter().rev() {
                    base.push(seg);
                }
                return Ok(base);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if cur.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err(e);
                }
                let Some(name) = cur.file_name() else { return Err(e) };
                tail.push(name.to_os_string());
                cur = cur.parent().ok_or(e)?;
            }
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn read_following(path: &Path) -> std::io::Result<Vec<u8>> {
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        fleetd_infra::fs::read_regular(&std::fs::canonicalize(path)?)
    } else {
        fleetd_infra::fs::read_regular(path)
    }
}

/// Whether `path` is the land door's hook (scripts/land-door-hook), which chains every door to `<common dir>/hooks`.
fn is_land_door(path: &Path) -> Result<bool, String> {
    match read_following(path) {
        Ok(raw) => Ok(String::from_utf8_lossy(&raw).lines().take(3).any(|l| l == LAND_DOOR_HEADER)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("unreadable hook {}: {e}", path.display())),
    }
}

/// The paths a `--repos-from` file names: its non-empty, non-comment lines. Both guard verbs read the list this way.
pub(crate) fn repos_from(file: &Path) -> Result<Vec<PathBuf>, String> {
    let raw = fleetd_infra::fs::read_regular(file).map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&raw).lines().map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#')).map(PathBuf::from).collect())
}

/// A hook file's text: None when there is none, Err when one is there and does not read.
fn read_hook(path: &Path) -> Result<Option<String>, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(raw) => String::from_utf8(raw).map(Some).map_err(|_| format!("unreadable guard artifact: {} is not UTF-8", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("unreadable guard artifact: {}: {e}", path.display())),
    }
}

pub(crate) fn read_tracked(path: &Path) -> Result<Option<String>, String> {
    match read_following(path) {
        Ok(raw) => String::from_utf8(raw).map(Some).map_err(|_| format!("unreadable guard artifact: {} is not UTF-8", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("unreadable guard artifact: {}: {e}", path.display())),
    }
}

pub(crate) const CHAINED_VENUE: &str = "fab-hooks";
pub(crate) const MIRROR_DOORS: [&str; 4] = ["pre-commit", "pre-merge-commit", "post-commit", "commit-msg"];
pub(crate) const CHAINED_DOORS: [&str; 2] = ["pre-commit", "pre-push"];

/// Where the guard is written.
pub struct Venue {
    pub top: PathBuf,
    pub hooks: PathBuf,
    pub mirror: Option<PathBuf>,
    pub runs: PathBuf,
}

/// The venue, or why not.
pub fn venue(repo: &Repo) -> Result<Venue, String> {
    let top = repo.toplevel().ok_or("Git ownership read UNKNOWN: not inside a work tree")?;
    let repo = Repo { root: top.clone(), env: repo.env.clone() };
    let (gitdir, common) = repo.dirs().ok_or("Git ownership read UNKNOWN: rev-parse")?;
    let (gitdir, common) = (canon(&gitdir), canon(&common));
    if gitdir != common {
        let rows = repo.git(&["worktree", "list", "--porcelain", "-z"]).text();
        let primary = rows.split('\0').find_map(|r| r.strip_prefix("worktree ")).unwrap_or("(Git named no worktree row)").to_owned();
        return Err(format!("this is a linked worktree, and the shared guard venue belongs to the primary checkout {primary}; install there and every worktree of this repository runs those bytes"));
    }
    let own = common.join("hooks");
    let runs = super::git::git_path(&repo, "hooks").ok_or("Git ownership read UNKNOWN: --git-path hooks")?;
    if canon(&runs) == canon(&own) {
        return Ok(Venue { top, hooks: own, mirror: None, runs });
    }
    let mut door_chain = true;
    for d in hooks::DOORS.iter().take(4) {
        door_chain &= is_land_door(&runs.join(d))?;
    }
    if door_chain {
        return Ok(Venue { top, hooks: own, mirror: None, runs });
    }
    if let Some(chained) = chained_venue(&repo, &top, &runs)? {
        let mirror = legacy_mirror(&canon(&runs), &own)?;
        return Ok(Venue { top, hooks: chained, mirror, runs });
    }
    Err(format!("core.hooksPath runs {}, which is neither this repository's own {} nor the land door's chain to it; this installer does not write it (the repository owner chains the guard there)", runs.display(), own.display()))
}

fn chained_venue(repo: &Repo, top: &Path, runs: &Path) -> Result<Option<PathBuf>, String> {
    let configured = repo.git(&["config", "--path", "--get", "core.hooksPath"]);
    if !configured.ok() || configured.text().trim().is_empty() {
        return Ok(None);
    }
    let (real, real_top) = (canon(runs), canon(top));
    let Ok(rel) = real.strip_prefix(&real_top) else { return Ok(None) };
    if rel.as_os_str().is_empty() {
        return Ok(None);
    }
    let spec = format!(":(literal){}", rel.display());
    let tracked = repo.git(&["ls-files", "-z", "--", spec.as_str()]);
    if !tracked.ok() || tracked.out.is_empty() {
        return Ok(None);
    }
    let (_, common) = repo.dirs().ok_or("Git ownership read UNKNOWN: rev-parse")?;
    Ok(Some(canon(&common).join(CHAINED_VENUE)))
}

fn legacy_venue_at(text: &str) -> Option<usize> {
    text.match_indices("hooks/").map(|(i, _)| i)
        .find(|i| *i == 0 || !matches!(text.as_bytes()[i - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-'))
}

fn names_venue(text: &str) -> bool {
    text.contains(&format!("{CHAINED_VENUE}/")) || legacy_venue_at(text).is_some()
}

fn chained_first(text: &str) -> bool {
    for row in text.lines() {
        if row.trim().is_empty() || row.trim_start().starts_with('#') {
            continue;
        }
        let asked = row.find(&format!("{CHAINED_VENUE}/"));
        let legacy = legacy_venue_at(row);
        if asked.is_some_and(|a| legacy.is_none_or(|l| a < l)) {
            return true;
        }
        if legacy.is_some() {
            return false;
        }
    }
    false
}

fn reads_legacy(hooks: &Path, name: &str) -> Result<bool, String> {
    let mut text = match read_tracked(&hooks.join(name))? {
        Some(t) => t,
        None => return Ok(false),
    };
    if !names_venue(&text) {
        if let Some(chain) = read_tracked(&hooks.join("chain"))? {
            text.push('\n');
            text.push_str(&chain);
        }
    }
    if !names_venue(&text) {
        return Ok(false);
    }
    Ok(!chained_first(&text))
}

fn legacy_mirror(runs: &Path, own: &Path) -> Result<Option<PathBuf>, String> {
    for door in MIRROR_DOORS {
        if reads_legacy(runs, door)? {
            return Ok(Some(own.to_path_buf()));
        }
    }
    Ok(None)
}

pub(crate) fn chains(text: &str, door: &str) -> bool {
    let needle = format!("/{CHAINED_VENUE}/{door}");
    text.lines().filter(|l| !l.trim_start().starts_with('#')).any(|l| {
        l.match_indices(&needle).any(|(i, n)| {
            let after = i + n.len();
            after == l.len() || !matches!(l.as_bytes()[after], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_')
        })
    })
}

/// The lines a project's own `door` needs to run the chained guard first. Git gives a pre-push its refs once, on stdin, and
/// the guard reads them all, so the pre-push form reads them once and hands the same refs to the guard and to the rest.
/// A push of nothing gives no refs: there is nothing to judge, and the guard refuses the blank line a here-document makes.
fn chain_lines(door: &str) -> String {
    let at = format!("fab_chain=\"$(git rev-parse --path-format=absolute --git-common-dir)/{CHAINED_VENUE}/{door}\"");
    if door != "pre-push" {
        return format!("add this line to it, before anything that execs or reads stdin: {at}; if [ -x \"$fab_chain\" ]; then \"$fab_chain\" \"$@\" || exit $?; fi");
    }
    format!("add these lines to it, before anything that execs or reads stdin:
fab_in=; [ -t 0 ] || fab_in=$(cat) || exit $?
{at}
if [ -n \"$fab_in\" ] && [ -x \"$fab_chain\" ]; then \"$fab_chain\" \"$@\" <<FAB_IN || exit $?; fi
$fab_in
FAB_IN
if [ -n \"$fab_in\" ]; then exec <<FAB_IN; else exec </dev/null; fi
$fab_in
FAB_IN")
}

fn chained_notices(runs: &Path, venue_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for door in CHAINED_DOORS {
        let chained = match read_tracked(&runs.join(door)) {
            Ok(Some(t)) => chains(&t, door),
            _ => false,
        };
        if !chained {
            out.push(format!("{} does not chain the guard at {}; {}",
                runs.join(door).display(), venue_dir.join(door).display(), chain_lines(door)));
        }
    }
    out
}

pub(crate) fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn checked_profile(repo: &Repo) -> Result<bool, String> {
    let unknown = || "guard profile declaration UNKNOWN; correct the declaration in this repository".to_owned();
    let o = repo.git(&["config", "-z", "--show-scope", "--get-regexp", r"^(fab|helm)\.guard\.profile$"]);
    if !o.ok() && !(o.rc == Some(1) && o.out.is_empty()) {
        return Err(unknown());
    }
    // `scope NUL key LF value NUL`, in the order git reads them: the last of a key is the one `config --get` answers.
    let text = o.text();
    let mut declared = std::collections::BTreeMap::new();
    let mut fields = text.split_terminator('\0');
    while let (Some(scope), Some(pair)) = (fields.next(), fields.next()) {
        let (key, value) = pair.split_once('\n').unwrap_or((pair, ""));
        declared.insert(key, (scope, value.trim()));
    }
    if declared.values().any(|(_, v)| !matches!(*v, "leak" | "rail")) {
        return Err(unknown());
    }
    let local = declared.get("fab.guard.profile") == Some(&("local", "leak"));
    let mut seen: Vec<&str> = declared.values().map(|(_, v)| *v).collect();
    seen.sort();
    seen.dedup();
    if seen.len() > 1 {
        return Err("conflicting guard profile declarations; reconcile this repository's declarations".into());
    }
    if seen.first() == Some(&"rail") {
        return Err(RAIL_REFUSED.into());
    }
    Ok(local)
}

const RAIL: [&str; 3] = ["reference-transaction", "post-checkout", "commit-msg"];
const LEGACY_LEAK_MESSAGE: &str = "# fab work managed hook: commit-msg leak-profile v1";
const LEGACY_LEAK_MARK: &str = "# native leak guard v1";
const LEAK_SCANNERS: [&str; 22] = ["nevertrack.py", "publish_law.py", "catalog_names.py", "fleetroots.py", "fleetlegacy.py",
    "conflict_marker.py", "secret_guard.py", "private_names.py", "identity_guard.py", "seamdeclare.py", "seamceil.py",
    "change_notes.py", "hostpath_guard.py", "commit_note.py", "hardcode.py", "settings_catalog.py", "retired_word.py", "argv.py",
    "devtool_guard.py", "runner_manifest.py", "retired_word.ratchet_file.json", "help_companion.py"];
const RAIL_REFUSED: &str = "rail protection cannot be replaced or downgraded by leak birth/conversion; original rail owner cures it";

pub fn installed_profile(hooks_dir: &Path) -> Result<Option<&'static str>, String> {
    let (mut found, mut unread) = (false, None);
    for name in RAIL.iter().chain(hooks::DOORS.iter()) {
        let text = match read_hook(&hooks_dir.join(name)) {
            Ok(Some(t)) => t,
            Ok(None) => continue,
            Err(e) => {
                unread.get_or_insert(e);
                continue;
            }
        };
        if !hooks::managed(&text) {
            continue;
        }
        let head: Vec<&str> = text.lines().take(8).collect();
        let native_message = *name == "commit-msg"
            && ((head.contains(&LEGACY_LEAK_MESSAGE) && head.contains(&LEGACY_LEAK_MARK))
                || (head.contains(&hooks::MARK) && head.iter().any(|l| l.starts_with(&format!("{} commit-msg leak-profile ", hooks::MANAGED)))));
        if (RAIL.contains(name) && !native_message) || (*name == "pre-commit" && !text.contains("leak-profile")) {
            return Ok(Some("rail"));
        }
        found = true;
    }
    let shelf = hooks_dir.join(".fab-scanners");
    if let Ok(meta) = std::fs::symlink_metadata(&shelf) {
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.permissions().mode() & 0o444 == 0 {
            return Err("unreadable or indirect scanner shelf; installed guard profile UNKNOWN".into());
        }
        let unknown = || "installed guard profile UNKNOWN: scanner shelf or source unreadable".to_owned();
        for row in std::fs::read_dir(&shelf).map_err(|_| unknown())? {
            let name = row.map_err(|_| unknown())?.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".py") && !LEAK_SCANNERS.contains(&name.as_ref()) {
                return Ok(Some("rail"));
            }
        }
    }
    if let Some(e) = unread {
        return Err(e);
    }
    Ok(found.then_some("leak"))
}

fn mirror_plan(mdir: &Path, rendered: &[(&'static str, String)]) -> Result<Plan, String> {
    for door in MIRROR_DOORS {
        if let Some(old) = read_hook(&mdir.join(door))? {
            if !hooks::managed(&old) {
                return Err(format!("legacy guard {} is a hand-written hook no installer manages; the repository owner cures it", mdir.join(door).display()));
            }
        }
    }
    let rendered_mirror: Vec<(&'static str, String)> = rendered.iter()
        .filter(|(d, _)| MIRROR_DOORS.contains(d)).cloned().collect();
    plan(mdir, &rendered_mirror)
}

/// One planned write: (path, new text, why).
type Plan = Vec<(PathBuf, String, String)>;

fn plan(hooks_dir: &Path, rendered: &[(&'static str, String)]) -> Result<Plan, String> {
    let mut out = Vec::new();
    for (door, text) in rendered {
        let path = hooks_dir.join(door);
        let user = hooks_dir.join(format!("{door}.fab-user"));
        match read_hook(&path)? {
            Some(old) if old == *text => {}
            Some(old) if hooks::managed(&old) => {
                // It names this very release and profile and is not its text: an edit, or a setting baked since. One copy a door,
                // the last.
                let writer = |t: &str| (t.lines().find(|l| l.starts_with(hooks::MANAGED)).map(str::to_owned), baked_value(t, "native_fleetd"));
                if writer(&old) == writer(text) {
                    out.push((hooks_dir.join(format!("{door}.{REPLACED}")), old, format!("keep the {door} that is not this release's text as its rollback preimage")));
                }
                out.push((path, text.clone(), "replace the managed hook".to_owned()));
            }
            Some(old) => {
                match read_hook(&user)? {
                    Some(kept) if kept != old => return Err(format!("{} is a hand-written hook and {} already holds different bytes; the repository owner reconciles them", path.display(), user.display())),
                    _ => out.push((user, old, format!("keep the repository's own {door} as its companion, run first"))),
                }
                out.push((path, text.clone(), "write the native guard".to_owned()));
            }
            None => out.push((path, text.clone(), "write the native guard".to_owned())),
        }
    }
    Ok(out)
}

pub use fleetd_infra::guardhooks::registered;
use fleetd_infra::guardhooks::REPLACED;

/// The release of `estate` that `path` resolves into (`<estate>/releases/<name>/...`).
pub(crate) fn release_of(path: &Path, estate: &Path) -> Option<PathBuf> {
    let (real, releases) = (std::fs::canonicalize(path).ok()?, estate.join("releases"));
    let std::path::Component::Normal(name) = real.strip_prefix(std::fs::canonicalize(&releases).ok()?).ok()?.components().next()? else { return None };
    Some(releases.join(name))
}

/// The release whose programs the hooks written here run: this program's own, never the link `live`. A hook is this
/// program's text, and only its own release's programs are known to take the words that text says. The gc now keeps
/// a release a hook names, and the follower moves the hooks with each flip (fleetd-infra guardhooks.rs). A program
/// outside the estate has no release; it writes for the one that serves (`main` refuses that with --apply).
pub fn guard_release(estate: &Path) -> Result<PathBuf, String> {
    let release = std::env::current_exe().ok().and_then(|exe| release_of(&exe, estate)).or_else(|| release_of(&estate.join("live"), estate))
        .ok_or_else(|| format!("no release of {} is this program's or serves, so a hook would name no guard program", estate.display()))?;
    let fleetd = release.join("bin").join("fleetd");
    if !std::fs::metadata(&fleetd).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
        return Err(format!("the guard program {} is not an executable file, so every hook that names it would refuse", fleetd.display()));
    }
    Ok(release)
}

/// Record the repository before a hook names a release in it: the gc keeps what a recorded repository's hooks name, and the
/// follower moves them. Unrecorded, the release could be collected under its hooks.
fn record_guarded(estate: &Path, top: &Path) -> Result<(), String> {
    fleetd_infra::guardhooks::record(estate, top).map_err(|e| format!("cannot record {} as guarded in {}: {e}; no hook written", top.display(), estate.display()))
}

/// Record the hooks just installed, so the follower knows them for this program's text (fleetd-infra guardhooks.rs `wrote`). One
/// not recorded is only put to the installer again: the hooks stand.
fn record_written(estate: &Path, top: &Path, rendered: &[(&'static str, String)], lines: &mut Vec<String>) {
    if let Err(e) = fleetd_infra::guardhooks::wrote(estate, top, rendered) {
        lines.push(format!("what was written is NOT on record ({e}); the next pass installs it again"));
    }
}

/// The verb.
pub fn main(args: &[String], estate: &Path, global: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (mut repos, mut apply, mut profile, mut all, mut from, mut list) = (Vec::new(), false, None, false, None, false);
    let mut downgrade = false;
    let mut it = args.iter();
    while let Some(w) = it.next() {
        match w.as_str() {
            "--apply" => apply = true,
            "--list" => list = true,
            "--downgrade-push-tests" => downgrade = true,
            "--registered" | "--all-registered" => all = true,
            "--repo" => match it.next() { Some(r) => repos.push(PathBuf::from(r)), None => { let _ = writeln!(err, "{USAGE}"); return 2; } },
            "--repos-from" => from = it.next().cloned(),
            "--profile" => profile = it.next().cloned(),
            "-h" | "--help" => {
                let _ = writeln!(out, "{USAGE}");
                return 0;
            }
            other => {
                let _ = writeln!(err, "fleetd commit-guard install: {other} is not a word of this verb ({USAGE})");
                return 2;
            }
        }
    }
    if apply && !std::env::current_exe().is_ok_and(|exe| release_of(&exe, estate).is_some()) {
        let _ = writeln!(err, "fab work: REFUSED guard install: this program is not of a release in {}, so the hooks it writes could name words that release does not know; run {} commit-guard install", estate.display(), estate.join("live/bin/fleetd").display());
        return 1;
    }
    let rail = profile.as_deref() == Some("rail");
    if profile.as_deref().is_some_and(|p| p != "leak" && p != "rail") {
        let _ = writeln!(err, "fab work: REFUSED guard install: the native installer writes the leak profile, or converts a rail with --profile rail. Nothing else is authorized; original owner cures this repository.");
        return 1;
    }
    let fab_home = fleetd_infra::fabhome::for_global(global);
    if all {
        match registered(global, &fab_home) {
            Ok(r) => repos.extend(r),
            Err(why) => {
                let _ = writeln!(err, "fab work: REFUSED guard install: {why}");
                return 1;
            }
        }
    }
    if let Some(file) = from {
        match repos_from(Path::new(&file)) {
            Ok(rows) => repos.extend(rows),
            Err(e) => {
                let _ = writeln!(err, "fab work: REFUSED guard install: --repos-from {file}: {e}");
                return 1;
            }
        }
    }
    if repos.is_empty() && !all {
        let _ = writeln!(err, "{USAGE}");
        return 2;
    }
    let mut seen = std::collections::BTreeSet::new();
    repos.retain(|r| seen.insert(r.clone()));
    if list {
        // The repositories this call names, one a line: the kept client reads each one's chain back after a sweep.
        for r in &repos {
            let _ = writeln!(out, "{}", r.display());
        }
        return 0;
    }
    let sweep = repos.len() > 1;
    let (mut rc, mut armed, mut refused) = (0, 0, 0);
    for repo in &repos {
        let env = |k: &str| std::env::var(k).ok();
        let done = if rail { install_rail(repo, estate, global, &fab_home, apply, &env) } else { install(repo, estate, global, &fab_home, apply, downgrade, &env) };
        match done.and_then(|mut lines| { lines.extend(row_merge_driver(repo, estate, apply)?); Ok(lines) }) {
            Ok(lines) => {
                armed += 1;
                for l in lines {
                    let _ = if sweep { writeln!(out, "{}: {l}", repo.display()) } else { writeln!(out, "{l}") };
                }
            }
            Err(why) => {
                refused += 1;
                rc = 1;
                let who = if sweep { format!("{}: ", repo.display()) } else { String::new() };
                let _ = writeln!(err, "{who}fab work: REFUSED guard install: {why}. Nothing else is authorized; original owner cures this repository.");
            }
        }
    }
    if sweep {
        let _ = writeln!(out, "{} repositor{} {}, {refused} refused{}", armed, if armed == 1 { "y" } else { "ies" },
            if apply { "written" } else { "planned" }, if apply { "" } else { "; dry run: nothing written, --apply writes it" });
    }
    rc
}

/// Git's driver for the rows a repository's .gitattributes marks `merge=jsonl-keyed`: the live fleetd's merge-file. Git
/// reads a driver only from configuration, never from the tree, and every worktree of a clone shares that configuration.
fn row_merge_driver(root: &Path, estate: &Path, apply: bool) -> Result<Option<String>, String> {
    const KEY: &str = "merge.jsonl-keyed.driver";
    let repo = Repo::at(root);
    let top = repo.toplevel().ok_or("Git ownership read UNKNOWN: not inside a work tree")?;
    let marks = |t: String| t.lines().any(|l| !l.trim_start().starts_with('#') && l.split_whitespace().any(|w| w == "merge=jsonl-keyed"));
    match fleetd_infra::fs::read_regular(&top.join(".gitattributes")) {
        Ok(raw) if marks(String::from_utf8_lossy(&raw).into_owned()) => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!(".gitattributes does not read: {e}")),
    }
    let fleetd = estate.join("live").join("bin").join("fleetd");
    let fleetd = fleetd.to_string_lossy().replace('\'', "'\\''");
    // The driver's stdout is git's: `git merge-tree --write-tree` echoes a merge driver's stdout into its own answer,
    // so land-door merge-file's one JSON line would stand before the tree oid the land rehearsal reads. Silence it.
    let want = format!("exec '{fleetd}' land-door merge-file --path %P --base %O --ours %A --theirs %B --out %A >/dev/null");
    if repo.git(&["config", "--local", "--get", KEY]).text().trim() == want {
        return Ok(None);
    }
    if apply && !repo.git(&["config", "--local", KEY, &want]).ok() {
        return Err(format!("git config {KEY} was not written"));
    }
    Ok(Some(format!("set {KEY} (rows marked merge=jsonl-keyed join by their key)")))
}

/// The installer lock (`<git common dir>/native-guard.lock`) both profiles take before they read a plan and hold until the
/// config commit: one installer at a time plans and writes a venue. Not reentrant, so neither profile calls the other under it.
/// A dry run takes none.
fn installer_lock(repo: &Repo, apply: bool, who: &str) -> Result<Option<fleetd_infra::fs::LockGuard>, String> {
    if !apply {
        return Ok(None);
    }
    let (_, common) = repo.dirs().ok_or("Git ownership read UNKNOWN: rev-parse")?;
    fleetd_infra::fs::LockGuard::try_exclusive(&canon(&common).join("native-guard.lock"))
        .map(Some).map_err(|e| format!("cannot lock the {who} installer: {e}"))
}

/// The kept copy of a pre-push whose push-tests rung `--downgrade-push-tests` dropped, and the log of each drop.
const DROPPED_PRE_PUSH: &str = "pre-push.push-tests-preimage";
const DOWNGRADE_LOG: &str = "guard-downgrades.log";

/// The program an earlier native pre-push runs its push-tests rung with, when it is gone: that rung tests nothing any more, so
/// refusing to replace the hook would keep a dead file and no check. The rung runs from `release=`, the hook's own first
/// check from `native_release=`; each one the hook names must be gone. Only "not found" counts; any other read is no proof.
fn push_tests_program_gone(text: &str) -> Option<PathBuf> {
    let program = |release: &str| Path::new(release).join("land/pushhook/cli.py");
    let gone = |p: &Path| matches!(std::fs::metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    let native = program(&baked_value(text, "native_release")?);
    let runs = baked_value(text, "release").map_or_else(|| native.clone(), |r| program(&r));
    (gone(&native) && gone(&runs)).then_some(runs)
}

/// Whether git runs the land door's pre-push (scripts/land-door-hook) ahead of the chained `own` hooks: the door runs the
/// push-tests rung itself, so the chained pre-push loses nothing by not running it.
fn land_door_runs_tests(repo: &Repo, own: &Path) -> Result<bool, String> {
    let runs = super::git::git_path(repo, "hooks").ok_or("Git ownership read UNKNOWN: --git-path hooks")?;
    Ok(canon(&runs) != canon(own) && is_land_door(&runs.join("pre-push"))?)
}

/// Plan, and with `apply` write, the native guard into the repository at `root`: the lines to print. `downgrade_push_tests`
/// is the only way it replaces a pre-push that runs the push-tests rung (the leak pre-push runs none), and the drop is kept
/// and logged.
#[allow(clippy::too_many_arguments)]
// writes: <repository>/.git/hooks; asked fleetd commit-guard install --apply
pub fn install(root: &Path, estate: &Path, global: &Path, fab_home: &Path, apply: bool, downgrade_push_tests: bool, env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>, String> {
    if let Some(key) = selector(env) {
        return Err(format!("ambient Git selector {key} makes guard ownership UNKNOWN; remove it for this command"));
    }
    let repo = Repo::at(root);
    let venue = venue(&repo)?;
    let (top, hooks_dir) = (venue.top, venue.hooks);
    let repo = Repo::at(&top);
    // Held across the plan, the publish, the downgrade log and the config commit: one installer at a time plans and writes a venue.
    let _lock = installer_lock(&repo, apply, "guard")?;
    let declared_leak = checked_profile(&repo)?;
    if installed_profile(&hooks_dir)? == Some("rail") {
        return Err(RAIL_REFUSED.into());
    }
    let release = guard_release(estate)?;
    let fleetd = release.join("bin").join("fleetd");
    let fleet = release.join("entry-points").join("fleet");
    let b = baked(global, fab_home, &repo, &top)?;
    let subs = hooks::Subs {
        fleetd: fleetd.to_string_lossy().into_owned(),
        fleet: fleet.to_string_lossy().into_owned(),
        hooks_dir: hooks_dir.to_string_lossy().into_owned(),
        identity_allow: b.allowed,
        secret_patterns: b.patterns,
        secret_admit: b.admit,
        catch_up: b.catch_up,
        edit_checks_timeout: b.edit_checks_timeout,
        notes: b.notes,
        land_mains: b.land_mains,
    };
    let rendered = hooks::render(&subs);
    let mut steps = plan(&hooks_dir, &rendered)?;
    let mut downgraded = None;
    let new_push = &rendered.iter().find(|(d, _)| *d == "pre-push").ok_or("the leak profile rendered no pre-push")?.1;
    if let Some(old) = read_hook(&hooks_dir.join("pre-push"))?.filter(|t| runs_push_tests(t) && !runs_push_tests(new_push)) {
        if !land_door_runs_tests(&repo, &hooks_dir)? {
            let gone = push_tests_program_gone(&old);
            if gone.is_none() && !downgrade_push_tests {
                return Err(format!("{} runs the push-tests rung and the leak profile's pre-push does not, so every push would go out untested; keep it (the rail profile runs the rung), or drop the rung by name with --downgrade-push-tests, which keeps the hook as {DROPPED_PRE_PUSH} and logs the drop in {DOWNGRADE_LOG}",
                    hooks_dir.join("pre-push").display()));
            }
            let keep = hooks_dir.join(DROPPED_PRE_PUSH);
            match read_hook(&keep)? {
                Some(kept) if kept == old => {}
                Some(_) => return Err(format!("{} already holds other bytes than the pre-push it would keep; reconcile it first", keep.display())),
                None => steps.insert(0, (keep.clone(), old.clone(), "keep the pre-push whose push-tests rung is dropped as its rollback preimage".to_owned())),
            }
            let when = fleetd_infra::time::UtcTimestamp::now().map_or_else(|| "UNKNOWN-time".to_owned(), |t| t.format_utc_seconds());
            let by = gone.map_or_else(|| "--downgrade-push-tests".to_owned(), |p| format!("the loss of its program {}, without which it ran no test", p.display()));
            let line = format!("{when} pre-push: push-tests rung dropped by {by} (profile leak); the dropped hook (sha256 {}) is kept as {}\n",
                fleetd_infra::crypto::sha256_hex(old.as_bytes()), keep.display());
            let log = hooks_dir.join(DOWNGRADE_LOG);
            let prior = read_hook(&log)?.unwrap_or_default();
            steps.push((log, format!("{prior}{line}"), "append to the downgrade log".to_owned()));
            downgraded = Some(format!("DOWNGRADE: {}", line.trim_end()));
        }
    }
    let mirror_steps = match &venue.mirror {
        Some(mdir) => mirror_plan(mdir, &rendered)?,
        None => Vec::new(),
    };
    let mut lines: Vec<String> = steps.iter().map(|(p, _, why)| format!("write {} ({why})", p.display())).collect();
    lines.extend(mirror_steps.iter().map(|(p, _, why)| format!("write {} ({why}; the tracked chain still reads the legacy venue)", p.display())));
    if hooks_dir.file_name() == Some(std::ffi::OsStr::new(CHAINED_VENUE)) {
        lines.extend(chained_notices(&canon(&venue.runs), &hooks_dir));
    }
    lines.extend(downgraded);
    if !apply {
        lines.push("dry run: nothing written; --apply writes it".into());
        return Ok(lines);
    }
    // ONE TRANSACTION (rail_transaction.rs): every hook, a dropped pre-push's kept copy and the downgrade log are published
    // in order and the config commit is the last step; a failure anywhere puts every published file back, so a drop is never
    // published without its record. The mirror's doors publish inside the same completion, before the config commit, so a
    // mirror that cannot be written rolls the chained venue back with it.
    use super::rail_transaction::{apply as publish, snapshot, PlannedWrite};
    let old = steps.iter().map(|(path, _, _)| snapshot(path).map_err(|e| format!("snapshot {}: {e}", path.display())))
        .collect::<Result<Vec<_>, _>>()?;
    let writes: Vec<_> = steps.iter().zip(&old).map(|((path, text, why), expected)| PlannedWrite {
        path,
        expected: expected.as_ref(),
        bytes: text.as_bytes(),
        mode: if why.ends_with("rollback preimage") || why.ends_with("downgrade log") { 0o600 } else { 0o755 },
    }).collect();
    let mirror_old = mirror_steps.iter().map(|(path, _, _)| snapshot(path).map_err(|e| format!("snapshot {}: {e}", path.display())))
        .collect::<Result<Vec<_>, _>>()?;
    let mirror_writes: Vec<_> = mirror_steps.iter().zip(&mirror_old).map(|((path, text, _), expected)| PlannedWrite {
        path,
        expected: expected.as_ref(),
        bytes: text.as_bytes(),
        mode: expected.as_ref().map_or(0o755, |v| v.mode | 0o100),
    }).collect();
    lines.extend(super::hook_trial::run(&rendered, &hooks_dir)?);
    record_guarded(estate, &top)?;
    let commit = || {
        if declared_leak {
            return Ok(());
        }
        let o = repo.git(&["config", "--local", "fab.guard.profile", "leak"]);
        if o.ok() { Ok(()) } else { Err("Git ownership read UNKNOWN: config (rc 1)".into()) }
    };
    match &venue.mirror {
        Some(mdir) if !mirror_writes.is_empty() => publish(&hooks_dir, &writes, || publish(mdir, &mirror_writes, commit))?,
        _ => publish(&hooks_dir, &writes, commit)?,
    }
    if b.freeze {
        // Best effort after the commit, as before: a hooks directory left writable is no lost guard.
        for dir in std::iter::once(&hooks_dir).chain(venue.mirror.iter()) {
            if let Ok(meta) = std::fs::metadata(dir) {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(meta.permissions().mode() & 0o7777 & !0o222));
            }
        }
    }
    record_written(estate, &top, &rendered, &mut lines);
    lines.push(format!("native leak guard installed; {} hook(s) changed", steps.len() + mirror_steps.len()));
    Ok(lines)
}

// ------------------------------------------------------------------------------------------------------------ the rail profile

pub const RAIL_RUNGS: [(&str, &[&str]); 5] = [
    ("pre-commit", &["lane-discipline", "identity", "in-flight-gate", "retired-word", "extraction-carry", "conflict-marker", "private-name",
        "secret", "seam-declare", "runner-manifest", "change-note", "help-companion", "hardcode", "never-track"]),
    ("pre-merge-commit", &["identity", "retired-word", "extraction-carry", "conflict-marker", "private-name", "hardcode", "never-track"]),
    ("commit-msg", &["trailer", "commit-message"]),
    ("pre-push", &["shared-history", "push-land", "lease-fence", "push-tests", "hostpath"]),
    ("post-commit", &[]),
];
/// The refusing rungs a native rail door runs and the checks rungs beside them (shared with `fleet friction` in `fleetd_infra::guardhooks`).
pub use fleetd_infra::guardhooks::{CHECKS_RUNGS, RAIL_NATIVE};
const RETIRED_RUNGS: [&str; 3] = ["trunk-door", "seam-ratchet", "seam-land"];
const PREIMAGE: &str = "prior-preimage";
/// A restored leak chain's native door, kept beside its rail successor.
const LEAK_PREIMAGE: &str = "leak-preimage";
const KEPT_PRE_PUSH: &str = "pre-push.v18";

/// Operator evidence beside the hooks, outside the tracked tree. Never generated by this installer.
const RAIL_PREDECESSORS: &str = "rail-reviewed-predecessors.json";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RailPredecessors {
    #[serde(rename = "pre-commit", default)]
    pre_commit: Option<String>,
    #[serde(rename = "pre-merge-commit", default)]
    pre_merge_commit: Option<String>,
    #[serde(rename = "pre-push", default)]
    pre_push: Option<String>,
    #[serde(rename = "commit-msg", default)]
    commit_msg: Option<String>,
    #[serde(rename = "post-commit", default)]
    post_commit: Option<String>,
    #[serde(rename = "pre-push.v18", default)]
    kept_pre_push: Option<String>,
}

impl RailPredecessors {
    fn matches(&self, door: &str, text: &str) -> bool {
        let expected = match door {
            "pre-commit" => self.pre_commit.as_ref(),
            "pre-merge-commit" => self.pre_merge_commit.as_ref(),
            KEPT_PRE_PUSH => self.kept_pre_push.as_ref(),
            "pre-push" => self.pre_push.as_ref(),
            "commit-msg" => self.commit_msg.as_ref(),
            "post-commit" => self.post_commit.as_ref(),
            _ => None,
        };
        let Some(expected) = expected else { return false };
        fleetd_infra::crypto::sha256_hex(text.as_bytes()) == *expected
    }
}

fn rail_predecessors(evidence: Option<&super::rail_transaction::Snapshot>) -> Result<Option<RailPredecessors>, String> {
    let Some(evidence) = evidence else { return Ok(None) };
    let invalid = || format!("{RAIL_PREDECESSORS} is not a protected set of reviewed SHA-256 digests");
    if evidence.mode & 0o022 != 0 {
        return Err(invalid());
    }
    let pins: RailPredecessors = serde_json::from_slice(&evidence.bytes).map_err(|_| invalid())?;
    if [&pins.pre_commit, &pins.pre_merge_commit, &pins.pre_push, &pins.commit_msg, &pins.post_commit, &pins.kept_pre_push].into_iter().flatten().all(|id| {
        id.len() == 64 && id.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
    }) {
        Ok(Some(pins))
    } else {
        Err(invalid())
    }
}

fn runs_push_tests(text: &str) -> bool {
    hooks::managed(text) && (hook_rungs(text).contains("push-tests") || rendered_rungs(text).contains("push-tests"))
}

fn restorable(hooks_dir: &Path, pins: Option<&RailPredecessors>) -> Result<Option<(String, super::rail_transaction::Snapshot)>, String> {
    let path = hooks_dir.join(KEPT_PRE_PUSH);
    let Some(approved) = super::rail_transaction::snapshot(&path).map_err(|e| format!("read {KEPT_PRE_PUSH}: {e}"))? else { return Ok(None) };
    let text = String::from_utf8(approved.bytes.clone()).map_err(|_| format!("unreadable guard artifact: {} is not UTF-8", path.display()))?;
    if !pins.is_some_and(|p| p.matches(KEPT_PRE_PUSH, &text)) {
        return Err(format!("{KEPT_PRE_PUSH} (sha256 {}) is not a reviewed rail predecessor; nothing written (review its exact bytes and record its digest in {RAIL_PREDECESSORS} as \"{KEPT_PRE_PUSH}\")",
            fleetd_infra::crypto::sha256_hex(text.as_bytes())));
    }
    if !runs_push_tests(&text) {
        return Err(format!("{KEPT_PRE_PUSH} runs no push-tests rung, so it is no rail pre-push to restore"));
    }
    Ok(Some((text, approved)))
}

/// A native leak door this installer sealed (hooks.rs `head`): its managed line names the door, and its body still matches
/// its seal. Only a restore replaces one; the rungs it ran are proven native like any predecessor's.
fn native_leak_door(door: &str, body: &str) -> bool {
    let head: Vec<&str> = body.lines().take(8).collect();
    hooks::sealed(body) && head.contains(&hooks::MARK) && head.contains(&format!("{} {door} leak-profile native v1", hooks::MANAGED).as_str())
}

/// A native rail door sealed for `door`, by this installer or by a hand that wrote the digest anew: the seal cannot tell. It needs
/// no reviewed pin because nothing of it survives: the whole text is replaced, the rungs it ran are still required of the
/// replacement ([`required_rungs`]), and one that names this release and is not its text is kept beside it ([`plan`]).
fn native_rail_door(door: &str, body: &str) -> bool {
    let head: Vec<&str> = body.lines().take(8).collect();
    hooks::sealed(body) && head.contains(&hooks::RAIL_MARK) && head.contains(&format!("{} {door} rail-profile native v1", hooks::MANAGED).as_str())
}

fn known_message_door(door: &str, body: &str) -> bool {
    let (line, scanner) = match door {
        "commit-msg" => ("commit-msg v4", ".fab-scanners/trailer_rung.py"),
        "post-commit" => ("post-commit v1", ".fab-scanners/commit_note.py"),
        _ => return false,
    };
    let head: Vec<&str> = body.lines().take(8).collect();
    let legacy_v1 = head.contains(&format!("{} {line}", hooks::MANAGED).as_str()) && body.contains(scanner);
    legacy_v1 || !hooks::managed(body) || (hooks::sealed(body) && head.contains(&hooks::RAIL_MARK))
}

pub fn hook_rungs(text: &str) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for line in text.lines() {
        let line = line.trim_start();
        for lead in ["fab_rung=", "fab_scanner_missing ", "fab_run_rung "] {
            let at = line.find(lead).filter(|i| *i == 0 || line[..*i].ends_with([' ', '&', ';', '|']));
            let Some(at) = at else { continue };
            let word: String = line[at + lead.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
            if !word.is_empty() {
                out.insert(word);
            }
        }
    }
    out
}

fn required_rungs(door: &str, installed: Option<&str>) -> std::collections::BTreeSet<String> {
    let mut want: std::collections::BTreeSet<String> = RAIL_RUNGS.iter().filter(|(d, _)| *d == door).flat_map(|(_, r)| r.iter().map(|s| (*s).to_owned())).collect();
    if let Some(text) = installed.filter(|t| hooks::managed(t)) {
        want.extend(hook_rungs(text));
    }
    want.retain(|r| !RETIRED_RUNGS.contains(&r.as_str()));
    // A leak-only rung the installed leak chain runs natively is dropped with the leak body the rail replaces it with.
    want.retain(|r| !CHECKS_RUNGS.contains(&r.as_str()));
    want
}

/// Which known rungs have no native implementation on the same door.
pub fn uncovered(door: &str, installed: Option<&str>) -> Vec<String> {
    let canonical = RAIL_RUNGS.iter().find(|(d, _)| *d == door).map_or(&[][..], |(_, r)| *r);
    required_rungs(door, installed).into_iter()
        .filter(|r| !canonical.contains(&r.as_str()) || !RAIL_NATIVE.contains(&r.as_str())).collect()
}

/// Read executable calls in our own rendered shell, not the labels printed by its trap.
fn rendered_rungs(text: &str) -> std::collections::BTreeSet<&str> {
    text.lines().filter_map(|line| {
        let line = line.trim();
        let line = line.strip_prefix("FAB_NEVER_TRACK_DOOR=merge ").unwrap_or(line);
        // A pre-push rung reads git's ref lines from the hook's one read of its stdin (hooks.rs RAIL_PUSH).
        let line = line.strip_prefix("fab_push_refs | ").unwrap_or(line);
        // The private-name change rung (hooks.rs CHANGE_RUNG) runs under `timeout`, so its verdict is booked by its own
        // `case "$fab_change_rc"` and is not on this line. Only that bounded form runs without an `||` refusal, and the
        // bound is the whole call: nothing else here reads without one.
        let bounded = line.strip_prefix("timeout \"$fab_change_time\" ");
        let line = bounded.unwrap_or(line);
        let call = line.strip_prefix("\"$native_fleetd\" commit-guard ")?;
        let (cmd, refusal) = match call.split_once(" || ") {
            Some((cmd, refusal)) => (cmd, refusal),
            None if bounded.is_some() => (call, ""),
            None => return None,
        };
        if !matches!(refusal, "" | "exit $?" | "fab_merge_refused $?") {
            return None;
        }
        match cmd.split_whitespace().next()? {
            "verify-carry" => Some("extraction-carry"),
            verb => Some(verb),
        }
    }).collect()
}

/// The declared guard profile, or None; conflicting or unreadable declarations refuse.
fn declared(repo: &Repo) -> Result<Option<String>, String> {
    let mut seen = Vec::new();
    for key in ["fab.guard.profile", "fleet.guard.profile"] {
        let o = repo.git(&["config", "--get", key]);
        if o.rc == Some(1) && o.out.is_empty() {
            continue;
        }
        let v = o.text().trim().to_owned();
        if !o.ok() || !matches!(v.as_str(), "leak" | "rail") {
            return Err("guard profile declaration UNKNOWN; correct the declaration in this repository".into());
        }
        seen.push(v);
    }
    seen.sort();
    seen.dedup();
    if seen.len() > 1 {
        return Err("conflicting guard profile declarations; reconcile this repository's declarations".into());
    }
    Ok(seen.pop())
}

/// A baked shell value `<key>=<value>` from a hook's text (its quotes dropped).
pub(crate) fn baked_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix(&format!("{key}="))).map(|v| v.trim().trim_matches('\'').trim_matches('"').to_owned()).filter(|v| !v.is_empty())
}

fn audience(repo: &Repo, pre_commit: Option<&str>) -> Result<String, String> {
    use super::rail_private_name::{AUDIENCES, AUDIENCE_KEY, LEGACY_AUDIENCE_KEY};
    for key in [AUDIENCE_KEY, LEGACY_AUDIENCE_KEY] {
        let o = repo.git(&["config", "--get", key]);
        if o.ok() {
            let v = o.text().trim().to_uppercase();
            return if AUDIENCES.contains(&v.as_str()) { Ok(v) } else { Err(format!("{key} declares audience {v:?}, which is none of LOCAL, TEAM, WORLD")) };
        }
    }
    let v = pre_commit.and_then(|t| baked_value(t, "private_name_audience")).map(|v| v.to_uppercase());
    v.filter(|v| AUDIENCES.contains(&v.as_str())).ok_or_else(||
        "the private-name audience is UNKNOWN: no fab.audience declaration and no installed rail pre-commit names one; declare it (git config fab.audience LOCAL|TEAM|WORLD)".into())
}

fn retired_word_shelf(hooks_dir: &Path, current: &[Option<String>]) -> Result<String, String> {
    use super::rail_scope::{validated_inactive_binding, DEFAULT_LEDGER};
    let shelf = hooks_dir.join(".fab-scanners");
    let legacy = hooks::RAIL_DOORS.into_iter().zip(current)
        .filter(|(door, _)| matches!(*door, "pre-commit" | "pre-merge-commit"))
        .filter_map(|(_, text)| text.as_deref())
        .filter(|t| hooks::managed(t) && !hooks::sealed(t));
    let (mut hook_local, mut scanner_local) = (false, false);
    for door in legacy {
        if door.contains("--native-binding") { hook_local = true; } else { scanner_local = true; }
    }
    for (dir, required) in [(hooks_dir, hook_local), (shelf.as_path(), scanner_local)] {
        match read_hook(&dir.join("retired_word.local_binding.json"))? {
            Some(t) => validated_inactive_binding(t.as_bytes())?,
            None if required => return Err("installed retired-word binding is missing; participation UNKNOWN".into()),
            None => {}
        }
    }
    let Some(t) = read_hook(&shelf.join("retired_word.ratchet_file.json"))? else { return Ok(DEFAULT_LEDGER.into()); };
    serde_json::from_str::<serde_json::Value>(&t).ok()
        .and_then(|v| v.get("keys")?.get("retired_word.ratchet_file")?.get("default")?.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
        .ok_or_else(|| "installed retired-word ledger setting is unreadable; participation UNKNOWN".into())
}

/// Plan, and with `apply` write, the native rail guard over the rail at `root`: the lines to print.
pub fn install_rail(root: &Path, estate: &Path, global: &Path, fab_home: &Path, apply: bool, env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>, String> {
    install_rail_paused(root, estate, global, fab_home, apply, env, &|| {})
}

/// [`install_rail`], with `pause` run under the lock after the plan is approved and before the publish rechecks it: the
/// window another writer would race (the tests' seam for it).
#[doc(hidden)]
pub fn install_rail_paused(root: &Path, estate: &Path, global: &Path, fab_home: &Path, apply: bool, env: &dyn Fn(&str) -> Option<String>,
    pause: &dyn Fn()) -> Result<Vec<String>, String> {
    if let Some(key) = selector(env) {
        return Err(format!("ambient Git selector {key} makes guard ownership UNKNOWN; remove it for this command"));
    }
    let repo = Repo::at(root);
    let venue = venue(&repo)?;
    let (top, hooks_dir) = (venue.top, venue.hooks);
    let repo = Repo::at(&top);
    // The same lock as the leak installer, taken before the plan is read, not just while publishing it.
    let _lock = installer_lock(&repo, apply, "rail")?;
    let declared = declared(&repo)?;
    let installed = installed_profile(&hooks_dir)?;
    use super::rail_transaction::{apply as publish, snapshot, PlannedWrite};
    let pin_path = hooks_dir.join(RAIL_PREDECESSORS);
    let evidence = snapshot(&pin_path).map_err(|e| format!("read {RAIL_PREDECESSORS}: {e}"))?;
    let pins = rail_predecessors(evidence.as_ref())?;
    let (kept, approved) = match if declared.as_deref() == Some("rail") || installed == Some("rail") { None } else { restorable(&hooks_dir, pins.as_ref())? } {
        Some((text, snap)) => (Some(text), Some(snap)),
        None => (None, None),
    };
    if kept.is_none() && declared.as_deref() == Some("leak") {
        return Err(format!("this repository declares the leak profile; the rail profile converts a rail, it never re-births a leak repository (a leak chain restores the rail only from the reviewed legacy pre-push it kept as {KEPT_PRE_PUSH}). A fresh leak-profile checkout with nothing kept is declared a rail first: git config fab.guard.profile rail; git config fab.audience LOCAL|TEAM|WORLD; chmod u+w on the frozen hooks directory and pin each sealed leak hook's exact sha256 under its door name in {RAIL_PREDECESSORS} (mode 0600), then run --profile rail --apply again"));
    }
    if kept.is_none() && declared.as_deref() != Some("rail") && installed != Some("rail") {
        return Err("no rail here: the rail profile converts a declared or installed rail; to birth one, declare it first (git config fab.guard.profile rail)".into());
    }
    if kept.is_some() && repo.git(&["config", "--get", "fleet.guard.profile"]).ok() {
        return Err("the legacy fleet.guard.profile declaration would contradict the restored rail; remove it first (git config --unset fleet.guard.profile)".into());
    }
    let restoring = kept.is_some();
    let accepted = |door: &str, body: &str| pins.as_ref().is_some_and(|p| p.matches(door, body)) || known_message_door(door, body) || native_rail_door(door, body)
        || (restoring && native_leak_door(door, body));
    let lineage = |door: &str, current: Option<&str>| {
        let mut want = required_rungs(door, current);
        if door == "pre-push" {
            want.extend(required_rungs(door, kept.as_deref()));
        }
        want
    };
    let unrecognized = |door| format!("{door}: unrecognized predecessor kept; no rail hook written (review exact bytes and record its digest in {RAIL_PREDECESSORS})");
    // RUNG BY RUNG: every refusing rung of each door this profile writes has a native check, or nothing is written.
    let mut current = Vec::new();
    for door in hooks::RAIL_DOORS {
        let text = read_hook(&hooks_dir.join(door))?;
        if text.as_deref().is_some_and(|body| !hooks::sealed(body) && !accepted(door, body)) {
            return Err(unrecognized(door));
        }
        let mut missing = uncovered(door, text.as_deref());
        if door == "pre-push" {
            missing.extend(uncovered(door, kept.as_deref()));
            missing.sort();
            missing.dedup();
        }
        if !missing.is_empty() {
            return Err(format!("{door}: refusing rung(s) {} have no native check, and a rail is never converted to less", missing.join(", ")));
        }
        current.push(text);
    }
    let pre_commit = current[0].as_deref();
    let audience = audience(&repo, pre_commit)?;
    if let Some(audit) = super::rail_private_name::land_gated(&repo) {
        return Err(format!("this repository carries the private-name list audit {audit}, whose land-gated scan has no native check"));
    }
    let ledger = retired_word_shelf(&hooks_dir, &current)?;
    if let Some(found) = super::rail_scope::retirement_footprint(&repo, &ledger)?.first() {
        return Err(format!("this repository is enrolled in the retirement ratchet ({found}), which has no native check"));
    }
    if let Some(found) = super::rail_scope::carried(&repo, &super::rail_scope::REGISTRIES)?.first() {
        return Err(format!("this tree ships a settings registry ({found}), where the hardcode rung refuses, and it has no native check"));
    }
    let repo_rung_file = hardcode_repo_rung_file(global, fab_home, &top)?;
    if !repo_rung_file.is_empty() {
        let carried_rung = super::rail_scope::carried(&repo, &[repo_rung_file.as_str()])?;
        if !carried_rung.is_empty() || std::fs::symlink_metadata(top.join(&repo_rung_file)).is_ok() {
            return Err(format!(
                "this repository declares its own hardcode rung ({repo_rung_file}, from hardcode.repo_rung_file), which has no native check"
            ));
        }
    }
    let admit_id_len = pre_commit.and_then(|t| baked_value(t, "private_name_id_len")).and_then(|v| v.parse().ok())
        .unwrap_or(super::rail_private_name::ADMIT_ID_LEN);
    let release = guard_release(estate)?;
    let b = baked(global, fab_home, &repo, &top)?;
    let subs = hooks::RailSubs {
        base: hooks::Subs {
            fleetd: release.join("bin").join("fleetd").to_string_lossy().into_owned(),
            fleet: release.join("entry-points").join("fleet").to_string_lossy().into_owned(),
            hooks_dir: hooks_dir.to_string_lossy().into_owned(),
            identity_allow: b.allowed,
            secret_patterns: b.patterns,
            secret_admit: b.admit,
            catch_up: b.catch_up,
        edit_checks_timeout: b.edit_checks_timeout,
            notes: b.notes,
            land_mains: b.land_mains,
        },
        audience: audience.clone(),
        admit_id_len,
        min_len_in_code: b.private_name_min_len_in_code,
        ledger,
        binding_enabled: false,
    };
    let rendered = hooks::render_rail(&subs);
    for ((door, replacement), predecessor) in rendered.iter().zip(&current) {
        if predecessor.as_ref().is_some_and(|body| body != replacement && !accepted(door, body)) {
            return Err(unrecognized(door));
        }
        let native = rendered_rungs(replacement);
        let missing: Vec<_> = lineage(door, predecessor.as_deref())
            .into_iter().filter(|r| !native.contains(r.as_str())).collect();
        if !missing.is_empty() {
            return Err(format!("{door}: replacement does not run the refusing rung(s) {}; no hook written", missing.join(", ")));
        }
    }
    let mut steps = plan(&hooks_dir, &rendered)?;
    let mut rollback = Vec::new();
    for (door, text) in hooks::RAIL_DOORS.iter().zip(&current) {
        let Some(old) = text.as_deref() else { continue };
        let (suffix, whose) = if hooks::managed(old) && !hooks::sealed(old) {
            (PREIMAGE, "the prior")
        } else if restoring && native_leak_door(door, old) {
            (LEAK_PREIMAGE, "the leak chain's")
        } else {
            continue;
        };
        let keep = hooks_dir.join(format!("{door}.{suffix}"));
        rollback.push(format!("cp {} {}", keep.display(), hooks_dir.join(door).display()));
        match read_hook(&keep)? {
            Some(kept) if kept == old => {}
            Some(_) => return Err(format!("{} already holds other bytes than the {door} it would keep; reconcile it first", keep.display())),
            None => steps.insert(0, (keep, old.to_owned(), format!("keep {whose} {door} as its rollback preimage"))),
        }
    }
    if restoring {
        rollback.push(match declared.as_deref() {
            Some(p) => format!("git -C {} config --local fab.guard.profile {p}", top.display()),
            None => format!("git -C {} config --local --unset fab.guard.profile", top.display()),
        });
    }
    let mirror_steps = match &venue.mirror {
        Some(mdir) => mirror_plan(mdir, &rendered)?,
        None => Vec::new(),
    };
    let mut lines: Vec<String> = steps.iter().map(|(p, _, why)| format!("write {} ({why})", p.display())).collect();
    lines.extend(mirror_steps.iter().map(|(p, _, why)| format!("write {} ({why}; the tracked chain still reads the legacy venue)", p.display())));
    if hooks_dir.file_name() == Some(std::ffi::OsStr::new(CHAINED_VENUE)) {
        lines.extend(chained_notices(&canon(&venue.runs), &hooks_dir));
    }
    if let Some(v18) = kept.as_deref() {
        lines.insert(0, format!("restore: {KEPT_PRE_PUSH} (sha256 {}) is a reviewed legacy pre-push that ran the push-tests rung; this leak chain converts to the native rail",
            fleetd_infra::crypto::sha256_hex(v18.as_bytes())));
    }
    lines.push(format!("private-name audience {audience}"));
    if !apply {
        lines.push("dry run: nothing written; --apply writes it".into());
        return Ok(lines);
    }
    pause();
    if snapshot(&pin_path).map_err(|e| format!("recheck {RAIL_PREDECESSORS}: {e}"))? != evidence {
        return Err(format!("{RAIL_PREDECESSORS} changed since plan; nothing written, plan again"));
    }
    // A restore publishes only while the kept pre-push is still the snapshot it approved, bytes and mode, and its digest is
    // still the pinned one.
    if let Some(approved) = &approved {
        let now = snapshot(&hooks_dir.join(KEPT_PRE_PUSH)).map_err(|e| format!("recheck {KEPT_PRE_PUSH}: {e}"))?;
        let pinned = now.as_ref().is_some_and(|n| pins.as_ref().is_some_and(|p| p.matches(KEPT_PRE_PUSH, &String::from_utf8_lossy(&n.bytes))));
        if now.as_ref() != Some(approved) || !pinned {
            return Err(format!("{KEPT_PRE_PUSH} changed since its approval; nothing written, plan again"));
        }
    }
    let old = steps.iter().map(|(path, _, _)| snapshot(path).map_err(|e| format!("snapshot {}: {e}", path.display())))
        .collect::<Result<Vec<_>, _>>()?;
    // The preimages must match the doors we planned, not just whatever the last read saw.
    for (door, before) in hooks::RAIL_DOORS.iter().zip(&current) {
        if read_hook(&hooks_dir.join(door))?.as_ref() != before.as_ref() {
            return Err(format!("{door} changed since plan; nothing written, plan again"));
        }
    }
    let writes: Vec<_> = steps.iter().zip(&old).map(|((path, text, why), expected)| PlannedWrite {
        path,
        expected: expected.as_ref(),
        bytes: text.as_bytes(),
        mode: if why.ends_with("rollback preimage") { 0o600 } else { expected.as_ref().map_or(0o755, |v| v.mode | 0o100) },
    }).collect();
    let mirror_old = mirror_steps.iter().map(|(path, _, _)| snapshot(path).map_err(|e| format!("snapshot {}: {e}", path.display())))
        .collect::<Result<Vec<_>, _>>()?;
    let mirror_writes: Vec<_> = mirror_steps.iter().zip(&mirror_old).map(|((path, text, _), expected)| PlannedWrite {
        path,
        expected: expected.as_ref(),
        bytes: text.as_bytes(),
        mode: expected.as_ref().map_or(0o755, |v| v.mode | 0o100),
    }).collect();
    lines.extend(super::hook_trial::run(&rendered, &hooks_dir)?);
    record_guarded(estate, &top)?;
    let record = || {
        // Git locks and replaces its local configuration atomically. It is the final step, so
        // a nonzero status rolls back the hooks and a successful config write has no later failure.
        let config = repo.git(&["config", "--local", "fab.guard.profile", "rail"]);
        if config.ok() { Ok(()) } else { Err("could not record the rail guard profile in Git config".into()) }
    };
    match &venue.mirror {
        Some(mdir) if !mirror_writes.is_empty() => publish(&hooks_dir, &writes, || publish(mdir, &mirror_writes, record))?,
        _ => publish(&hooks_dir, &writes, record)?,
    }
    record_written(estate, &top, &rendered, &mut lines);
    lines.push(format!("native rail guard installed; {} file(s) changed{}", steps.len() + mirror_steps.len(),
        if rollback.is_empty() { String::new() } else { format!("; rollback: {}", rollback.join(" && ")) }));
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The configured row merge driver must silence its own stdout: `git merge-tree --write-tree` echoes a merge
    /// driver's stdout into its answer, so land-door merge-file's JSON line would stand before the tree oid the
    /// land rehearsal reads. Reverting the ` >/dev/null` on the `want` string turns this red.
    #[test]
    fn the_row_merge_driver_silences_its_stdout() {
        let dir = std::env::temp_dir().join(format!("fleetd-gates-row-merge-driver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::write(dir.join(".gitattributes"), "rows.jsonl merge=jsonl-keyed jsonl-key=id\n").expect("attributes");
        let repo = Repo::at(&dir);
        assert!(repo.git(&["init", "-q"]).ok(), "git init");
        let line = row_merge_driver(&dir, &dir.join("estate"), true).expect("the driver installs").expect("and names a line");
        let _ = line;
        let got = repo.git(&["config", "--local", "--get", "merge.jsonl-keyed.driver"]).text();
        assert!(got.trim().ends_with("--out %A >/dev/null"),
            "the driver's stdout must never reach merge-tree's answer, so the command ends with the redirect: {got}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
