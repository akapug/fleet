//! `fleetd commit-guard install --repo DIR [--apply] [--profile leak|rail]`: write the native leak guard into one repository's
//! hooks (gen3 scripts/install_commithooks.py `GuardInstaller.install_guard`, the leak profile), or convert a rail repository's
//! gen3 rail chain to the native rail guard (`--profile rail`, below). The kept client's
//! `fab work install-guard --apply` runs this, then reads the chain back (verifyGuardChain): this verb's exit code is never
//! the verdict.
//!
//! THE VENUE. The hooks git runs (`git rev-parse --git-path hooks`) when they are the repository's own `<common dir>/hooks`; when
//! `core.hooksPath` names the gen5 land door's directory (scripts/land-door-hook, which chains every door to
//! `<common dir>/hooks`), that chained directory. Any other `core.hooksPath` (a tracked hooks source, a shared directory) is
//! refused by name: gen3's chained `fab-hooks` venue and its legacy mirror have no port. A linked worktree never writes the
//! shared venue: it is refused, naming the primary checkout that owns it.
//!
//! A RAIL IS NEVER DOWNGRADED. A rail declaration (`fab.guard.profile=rail`) or an installed rail (installed_profile: a
//! managed reference-transaction or post-checkout, a managed commit-msg that is not a leak one, a managed pre-commit that is
//! not a leak profile's, a scanner shelf carrying a rail scanner) refuses the install; its original owner cures it.
//!
//! WHAT IT WRITES. Each door's sealed hook (hooks.rs). A door that already holds a hook no installer manages keeps it as
//! `<door>.fab-user`, which the guard runs first (gen3's companion); a managed hook of any generation is replaced. A frozen hooks
//! directory gets its write bit for the write and its mode back. Then `fab.guard.profile=leak` in the repository's config.
//!
//! WHAT IT BAKES. `identity_guard.allowed_identities` read for the repository's PROJECT (fab's project layer, then the host's
//! override, then the shipped default; the project is the fleet registry's for this checkout), seeded from git's own
//! author identity when it is empty (gen3: an empty list arms this installation with the installer's identity and writes
//! no setting); `secret_guard.patterns` (refused when it does not compile) and `secret_guard.admit_file`; the estate's live
//! `bin/fleetd` and `entry-points/fleet`.
//!
//! THE RAIL PROFILE (`--profile rail`) is the one conversion of a rail: a repository that declares the rail
//! (`fab.guard.profile=rail`) or carries one gets gen3's rail pre-commit (v21), pre-merge-commit (v9) and pre-push (v19)
//! replaced by native hooks (hooks.rs `render_rail`) that run the same refusing rungs, in gen3's order, through the live
//! fleetd (the pre-push's trunk rungs: rail_push.rs). It is proven
//! rung by rung before anything is written: every refusing rung gen3's door runs (its canonical set, `RAIL_RUNGS`, and every
//! rung the installed door itself names) must have a native check, or the install is refused naming the rung. The rungs
//! whose gen3 scanner judges only an enrolled repository (retired-word, hardcode, the private-name land-gated mode) are
//! checked against this repository too: where gen3's would have judged, the install is refused. Each replaced gen3 door's
//! bytes are kept beside it as `<door>.gen3-preimage` (git runs no name with a dot): `cp <door>.gen3-preimage <door>` is
//! its rollback. The leak profile's refusal of a rail stays exactly as it was. Gen1's known rail message hooks convert
//! with preimages kept; a hand-written hook is kept as `<door>.fab-user`. Gen3's leak commit-msg (provenance stamp)
//! and post-commit (note and opted-out identity record) convert only on reviewed SHA-256 digests of the exact bytes.
//! The native rail message hooks preserve that behavior (`hooks.rs` `rail_commit_msg`, `rail_post_commit`).
//!
//! THE RESTORE. gen3's pre-push (v18 and on) ran the trunk rungs, push-tests among them, in a leak repository too; gen3's own
//! native leak conversion (11-14) replaced it with a leak pre-push that runs none and kept the old bytes beside it as
//! `pre-push.v18`. Such a repository's pushes have run no push tests since, and `fleet land` refuses it. The rail profile
//! restores it: a leak chain (declared or installed) whose kept `pre-push.v18` matches its reviewed digest in
//! rail-reviewed-predecessors.json (key `pre-push.v18`; exact bytes, never a banner) and runs the push-tests rung converts to
//! the native rail, every rung the kept hook ran proven native as for any rail predecessor. The sealed native leak doors it
//! replaces are kept as `<door>.leak-preimage`, and the rollback names the declaration to put back. The plan and the publish
//! run under the installer lock (`native-guard.lock`) through the one rail transaction, and just before it publishes the
//! restore rechecks that the kept `pre-push.v18` is still the snapshot it approved, bytes, mode and pinned digest.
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
/// gen3 `_selection`: an environment that redirects git makes the venue UNKNOWN.
const SELECTORS: [&str; 12] = ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_CONFIG", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT", "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM", "GIT_NAMESPACE"];
const LAND_DOOR_HEADER: &str = "# scripts/land-door-hook: the client half of fleet-gen5's land door.";

/// The settings the render bakes, read once.
pub struct Baked {
    pub allowed: Vec<String>,
    pub patterns: String,
    pub admit: String,
    pub freeze: bool,
    pub catch_up: u64,
    pub notes: hooks::Notes,
}

fn selector(env: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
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
    let freeze = get("pushhook.freeze_hooks_dir")?.as_bool().ok_or("pushhook.freeze_hooks_dir UNKNOWN")?;
    let catch_up = get("shared_history.catch_up_timeout_s")?.as_u64().ok_or("shared_history.catch_up_timeout_s UNKNOWN")?;
    let text = |key: &str| get(key)?.as_str().map(str::to_owned).ok_or_else(|| format!("{key} UNKNOWN"));
    let notes = hooks::Notes {
        on: get("work.commit_notes")?.as_bool().ok_or("work.commit_notes UNKNOWN")?,
        reference: text("work.commit_notes_ref")?,
        carry: text("work.commit_notes_carry")?,
    };
    Ok(Baked { allowed, patterns, admit, freeze, catch_up, notes })
}

/// Whether `path` is the land door's hook (scripts/land-door-hook), which chains every door to `<common dir>/hooks`.
fn is_land_door(path: &Path) -> Result<bool, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(raw) => Ok(String::from_utf8_lossy(&raw).lines().take(3).any(|l| l == LAND_DOOR_HEADER)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("unreadable hook {}: {e}", path.display())),
    }
}

/// A hook file's text: None when there is none, Err when one is there and does not read.
fn read_hook(path: &Path) -> Result<Option<String>, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(raw) => String::from_utf8(raw).map(Some).map_err(|_| format!("unreadable guard artifact: {} is not UTF-8", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("unreadable guard artifact: {}: {e}", path.display())),
    }
}

/// (top, the hooks directory to write), or why not.
pub fn venue(repo: &Repo) -> Result<(PathBuf, PathBuf), String> {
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
        return Ok((top, own));
    }
    let mut door_chain = true;
    for d in hooks::DOORS.iter().take(4) {
        door_chain &= is_land_door(&runs.join(d))?;
    }
    if door_chain {
        return Ok((top, own));
    }
    Err(format!("core.hooksPath runs {}, which is neither this repository's own {} nor the land door's chain to it; this installer does not write it (the repository owner chains the guard there)", runs.display(), own.display()))
}

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The declared guard profile (`fab.guard.profile` / `helm.guard.profile`), refusing a rail or a conflicting one.
fn checked_profile(repo: &Repo) -> Result<(), String> {
    let mut seen = Vec::new();
    for key in ["fab.guard.profile", "helm.guard.profile"] {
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
    if seen.first().is_some_and(|p| p == "rail") {
        return Err(RAIL_REFUSED.into());
    }
    Ok(())
}

/// gen3 install_commithooks.py GuardInstaller.RAIL: the doors only a rail profile manages (and gen3's own leak commit-msg).
const RAIL: [&str; 3] = ["reference-transaction", "post-checkout", "commit-msg"];
/// gen3's leak commit-msg (leakhooks.py COMMIT_MESSAGE_HOOK under scannercheck.MARK): a leak door, never a rail.
const GEN3_LEAK_MESSAGE: &str = "# fab work managed hook: commit-msg leak-profile v1";
const GEN3_MARK: &str = "# native leak guard v1";
/// gen3 scannercheck.REQUIRED: the leak profile's scanner shelf. Any other `.py` on a `.fab-scanners` shelf is a rail's.
const LEAK_SCANNERS: [&str; 22] = ["nevertrack.py", "publish_law.py", "catalog_names.py", "fleetroots.py", "fleetlegacy.py",
    "conflict_marker.py", "secret_guard.py", "private_names.py", "identity_guard.py", "seamdeclare.py", "seamceil.py",
    "change_notes.py", "hostpath_guard.py", "commit_note.py", "hardcode.py", "settings_catalog.py", "retired_word.py", "argv.py",
    "devtool_guard.py", "runner_manifest.py", "retired_word.ratchet_file.json", "help_companion.py"];
const RAIL_REFUSED: &str = "rail protection cannot be replaced or downgraded by leak birth/conversion; original rail owner cures it";

/// gen3 GuardInstaller.installed_profile: the guard profile the hooks directory already carries, read from the hooks
/// themselves (a declaration can be missing or stale). "rail" when any managed RAIL door other than a leak commit-msg is
/// there, a managed pre-commit is not a leak profile's, or the scanner shelf holds a scanner the leak profile does not
/// ship; "leak" when only leak doors are managed; None when no managed hook is there. An unreadable hook or shelf is
/// UNKNOWN, refused.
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
            && ((head.contains(&GEN3_LEAK_MESSAGE) && head.contains(&GEN3_MARK))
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

/// One planned write: (path, new text, why).
type Plan = Vec<(PathBuf, String, String)>;

fn plan(hooks_dir: &Path, rendered: &[(&'static str, String)]) -> Result<Plan, String> {
    let mut out = Vec::new();
    for (door, text) in rendered {
        let path = hooks_dir.join(door);
        let user = hooks_dir.join(format!("{door}.fab-user"));
        match read_hook(&path)? {
            Some(old) if old == *text => {}
            Some(old) if hooks::managed(&old) => out.push((path, text.clone(), "replace the managed hook".to_owned())),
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

/// The registered checkouts (gen3 `--registered`): every non-retired project path in the fleet registry
/// (`<global>/registry.json`) and fab's authored registry (`<fab home>/_global/registry-authored.json`), sorted, each once.
pub fn registered(global: &Path, fab_home: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = std::collections::BTreeSet::new();
    for file in [global.join("registry.json"), fab_home.join("_global").join("registry-authored.json")] {
        let raw = match fleetd_infra::fs::read_regular(&file) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("registry {} unreadable: {e}", file.display())),
        };
        let doc: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| format!("registry {} invalid JSON: {e}", file.display()))?;
        for rec in doc.get("projects").and_then(serde_json::Value::as_object).into_iter().flat_map(|m| m.values()) {
            let retired = rec.get("retired").is_some_and(|r| !r.is_null() && r != &serde_json::Value::Bool(false));
            if let (Some(path), false) = (rec.get("path").and_then(serde_json::Value::as_str), retired) {
                out.insert(PathBuf::from(path));
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// The verb. `estate` is the gen5 estate root (`release.gen5_follow.estate_root`), `global` the fleet's `_global`. Each
/// repository is planned (and with `--apply` written) on its own; a sweep's refusal names its repository and the pass goes on.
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
        match fleetd_infra::fs::read_regular(Path::new(&file)) {
            Ok(raw) => repos.extend(String::from_utf8_lossy(&raw).lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(PathBuf::from)),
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
        match done {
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
pub fn install(root: &Path, estate: &Path, global: &Path, fab_home: &Path, apply: bool, downgrade_push_tests: bool, env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>, String> {
    if let Some(key) = selector(env) {
        return Err(format!("ambient Git selector {key} makes guard ownership UNKNOWN; remove it for this command"));
    }
    let repo = Repo::at(root);
    let (top, hooks_dir) = venue(&repo)?;
    let repo = Repo::at(&top);
    // Held across the plan, the publish, the downgrade log and the config commit: one installer at a time plans and writes a venue.
    let _lock = installer_lock(&repo, apply, "guard")?;
    checked_profile(&repo)?;
    // An installed rail is never downgraded, whatever the declarations say (gen3 install_guard reads the hooks too).
    if installed_profile(&hooks_dir)? == Some("rail") {
        return Err(RAIL_REFUSED.into());
    }
    let live = estate.join("live");
    let fleetd = live.join("bin").join("fleetd");
    let fleet = live.join("entry-points").join("fleet");
    let b = baked(global, fab_home, &repo, &top)?;
    let subs = hooks::Subs {
        fleetd: fleetd.to_string_lossy().into_owned(),
        fleet: fleet.to_string_lossy().into_owned(),
        hooks_dir: hooks_dir.to_string_lossy().into_owned(),
        identity_allow: b.allowed,
        secret_patterns: b.patterns,
        secret_admit: b.admit,
        catch_up: b.catch_up,
        notes: b.notes,
    };
    let rendered = hooks::render(&subs);
    let mut steps = plan(&hooks_dir, &rendered)?;
    let mut downgraded = None;
    let new_push = &rendered.iter().find(|(d, _)| *d == "pre-push").ok_or("the leak profile rendered no pre-push")?.1;
    if let Some(old) = read_hook(&hooks_dir.join("pre-push"))?.filter(|t| runs_push_tests(t) && !runs_push_tests(new_push)) {
        if !land_door_runs_tests(&repo, &hooks_dir)? {
            if !downgrade_push_tests {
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
            let line = format!("{when} pre-push: push-tests rung dropped by --downgrade-push-tests (profile leak); the dropped hook (sha256 {}) is kept as {}\n",
                fleetd_infra::crypto::sha256_hex(old.as_bytes()), keep.display());
            let log = hooks_dir.join(DOWNGRADE_LOG);
            let prior = read_hook(&log)?.unwrap_or_default();
            steps.push((log, format!("{prior}{line}"), "append to the downgrade log".to_owned()));
            downgraded = Some(format!("DOWNGRADE: {}", line.trim_end()));
        }
    }
    let mut lines: Vec<String> = steps.iter().map(|(p, _, why)| format!("write {} ({why})", p.display())).collect();
    lines.extend(downgraded);
    if !apply {
        lines.push("dry run: nothing written; --apply writes it".into());
        return Ok(lines);
    }
    // ONE TRANSACTION (rail_transaction.rs): every hook, a dropped pre-push's kept copy and the downgrade log are published
    // in order and the config commit is the last step; a failure anywhere puts every published file back, so a drop is never
    // published without its record.
    use super::rail_transaction::{apply as publish, snapshot, PlannedWrite};
    let old = steps.iter().map(|(path, _, _)| snapshot(path).map_err(|e| format!("snapshot {}: {e}", path.display())))
        .collect::<Result<Vec<_>, _>>()?;
    let writes: Vec<_> = steps.iter().zip(&old).map(|((path, text, why), expected)| PlannedWrite {
        path,
        expected: expected.as_ref(),
        bytes: text.as_bytes(),
        mode: if why.ends_with("rollback preimage") || why.ends_with("downgrade log") { 0o600 } else { 0o755 },
    }).collect();
    publish(&hooks_dir, &writes, || {
        let o = repo.git(&["config", "--local", "fab.guard.profile", "leak"]);
        if o.ok() { Ok(()) } else { Err("Git ownership read UNKNOWN: config (rc 1)".into()) }
    })?;
    if b.freeze {
        // Best effort after the commit, as before: a hooks directory left writable is no lost guard.
        if let Ok(meta) = std::fs::metadata(&hooks_dir) {
            let _ = std::fs::set_permissions(&hooks_dir, std::fs::Permissions::from_mode(meta.permissions().mode() & 0o7777 & !0o222));
        }
    }
    lines.push(format!("native leak guard installed; {} hook(s) changed", steps.len()));
    Ok(lines)
}

// ------------------------------------------------------------------------------------------------------------ the rail profile

/// gen3's rail chain, door by door: every rung that REFUSES there (gen3 rail pre-commit v21, pre-merge-commit v9, pre-push
/// v19, gen1 rail commit-msg v4 and gen3's commit-msg provenance stamp, whose unreadable policy refuses; seam-land, deleted
/// by gen3 itself on 11-16 (task/12352), runs nothing). The WARN-only rungs never refused a commit, and post-commit refuses
/// nothing.
pub const RAIL_RUNGS: [(&str, &[&str]); 5] = [
    ("pre-commit", &["lane-discipline", "identity", "in-flight-gate", "retired-word", "extraction-carry", "conflict-marker", "private-name",
        "secret", "seam-declare", "runner-manifest", "change-note", "help-companion", "hardcode", "never-track"]),
    ("pre-merge-commit", &["identity", "retired-word", "extraction-carry", "conflict-marker", "hardcode", "never-track"]),
    ("commit-msg", &["trailer", "commit-message"]),
    ("pre-push", &["shared-history", "push-land", "lease-fence", "push-tests", "hostpath"]),
    ("post-commit", &[]),
];
/// The refusing rungs a native rail door runs (`fleetd commit-guard <rung>`; extraction-carry is `verify-carry`; lease-fence
/// runs the rungs gen3 rode on it, lane-base and authorship, and shared-history the public-trailers one).
pub const RAIL_NATIVE: [&str; 21] = ["trailer", "commit-message", "lane-discipline", "identity", "in-flight-gate", "retired-word", "extraction-carry", "conflict-marker",
    "private-name", "secret", "seam-declare", "runner-manifest", "change-note", "help-companion", "hardcode", "never-track", "shared-history",
    "push-land", "lease-fence", "push-tests", "hostpath"];
/// The gen3 rungs that run nothing (gen3 land/pushhook/cli.py DELETED).
const GEN3_DELETED: [&str; 3] = ["trunk-door", "seam-ratchet", "seam-land"];
const PREIMAGE: &str = "gen3-preimage";
/// A restored leak chain's native door, kept beside its rail successor.
const LEAK_PREIMAGE: &str = "leak-preimage";
/// gen3's pre-push v18, as gen3's native leak conversion (11-14) kept it beside the leak pre-push that replaced it.
const KEPT_PRE_PUSH: &str = "pre-push.v18";

/// Operator evidence beside the hooks, outside the tracked tree. Never generated by this installer.
const RAIL_PREDECESSORS: &str = "rail-reviewed-predecessors.json";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RailPredecessors {
    /// A restored leak chain has no gen3 pre-commit or pre-merge-commit to pin; any gen3 one converts only on its digest.
    #[serde(rename = "pre-commit", default)]
    pre_commit: Option<String>,
    #[serde(rename = "pre-merge-commit", default)]
    pre_merge_commit: Option<String>,
    /// A rail without a gen3 pre-push has none to pin; one with it converts only on its reviewed digest.
    #[serde(rename = "pre-push", default)]
    pre_push: Option<String>,
    /// A message door that is neither gen1's known one nor hand-written converts only on its reviewed digest.
    #[serde(rename = "commit-msg", default)]
    commit_msg: Option<String>,
    #[serde(rename = "post-commit", default)]
    post_commit: Option<String>,
    /// The gen3 pre-push a leak chain kept (KEPT_PRE_PUSH): the one predecessor a restore converts from.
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

/// Whether an installer-managed pre-push runs the push-tests rung: gen3's names it (`fab_rung=push-tests`, `fab_run_rung
/// push-tests`), a native rail one calls it.
fn runs_push_tests(text: &str) -> bool {
    hooks::managed(text) && (hook_rungs(text).contains("push-tests") || rendered_rungs(text).contains("push-tests"))
}

/// The gen3 pre-push a leak chain kept, when it is the reviewed predecessor a restore converts from: None when none is kept;
/// refused when one is kept whose exact bytes are not the reviewed digest, or which runs no push-tests rung.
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

/// The message doors this profile converts without a reviewed digest: Gen1's known rail doors, a sealed native rail
/// render, or a hand-written hook kept as a `.fab-user` companion. Gen3's leak doors still require exact reviewed pins
/// even though the native rail replacements now preserve their provenance behavior.
fn known_message_door(door: &str, body: &str) -> bool {
    let (line, scanner) = match door {
        "commit-msg" => ("commit-msg v4", ".fab-scanners/trailer_rung.py"),
        "post-commit" => ("post-commit v1", ".fab-scanners/commit_note.py"),
        _ => return false,
    };
    let head: Vec<&str> = body.lines().take(8).collect();
    let gen1 = head.contains(&format!("{} {line}", hooks::MANAGED).as_str()) && body.contains(scanner);
    gen1 || !hooks::managed(body) || (hooks::sealed(body) && head.contains(&hooks::RAIL_MARK))
}

/// The rungs a gen3 hook names: `fab_rung=<rung>`, `fab_scanner_missing <rung>` and `fab_run_rung <rung>` (a shell
/// variable is the helper's own parameter, not a rung).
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
    want.retain(|r| !GEN3_DELETED.contains(&r.as_str()));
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
        let call = line.strip_prefix("\"$native_fleetd\" commit-guard ")?;
        let (cmd, refusal) = call.split_once(" || ")?;
        if !matches!(refusal, "exit $?" | "fab_merge_refused $?") {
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
    for key in ["fab.guard.profile", "helm.guard.profile"] {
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
fn baked_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix(&format!("{key}="))).map(|v| v.trim().trim_matches('\'').trim_matches('"').to_owned()).filter(|v| !v.is_empty())
}

/// The private-name audience: the repository's declaration (`fab.audience`, else the legacy `helm.audience`), else the one
/// its installed rail pre-commit was rendered with (gen3 resolved it from the remotes' visibility at install).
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

/// Installed Gen3 commit and merge doors must prove their retired-word binding is inactive; pre-push never reads it.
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
    let (top, hooks_dir) = venue(&repo)?;
    let repo = Repo::at(&top);
    // The same lock as the leak installer, taken before the plan is read, not just while publishing it.
    let _lock = installer_lock(&repo, apply, "rail")?;
    let declared = declared(&repo)?;
    let installed = installed_profile(&hooks_dir)?;
    use super::rail_transaction::{apply as publish, snapshot, PlannedWrite};
    let pin_path = hooks_dir.join(RAIL_PREDECESSORS);
    let evidence = snapshot(&pin_path).map_err(|e| format!("read {RAIL_PREDECESSORS}: {e}"))?;
    let pins = rail_predecessors(evidence.as_ref())?;
    // THE RESTORE: a leak chain is converted only on the reviewed gen3 pre-push it kept, which ran the push-tests rung.
    let (kept, approved) = match if declared.as_deref() == Some("rail") || installed == Some("rail") { None } else { restorable(&hooks_dir, pins.as_ref())? } {
        Some((text, snap)) => (Some(text), Some(snap)),
        None => (None, None),
    };
    if kept.is_none() && declared.as_deref() == Some("leak") {
        return Err(format!("this repository declares the leak profile; the rail profile converts a rail, it never re-births a leak repository (a leak chain restores the rail only from the reviewed legacy pre-push it kept as {KEPT_PRE_PUSH})"));
    }
    if kept.is_none() && declared.as_deref() != Some("rail") && installed != Some("rail") {
        return Err("no rail here: the rail profile converts a declared or installed rail; to birth one, declare it first (git config fab.guard.profile rail)".into());
    }
    if kept.is_some() && repo.git(&["config", "--get", "helm.guard.profile"]).ok() {
        return Err("the legacy helm.guard.profile declaration would contradict the restored rail; remove it first (git config --unset helm.guard.profile)".into());
    }
    let restoring = kept.is_some();
    let accepted = |door: &str, body: &str| pins.as_ref().is_some_and(|p| p.matches(door, body)) || known_message_door(door, body)
        || (restoring && native_leak_door(door, body));
    // The rungs each door must keep: its own predecessor's and, on a restore, the kept gen3 pre-push's.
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
    let admit_id_len = pre_commit.and_then(|t| baked_value(t, "private_name_id_len")).and_then(|v| v.parse().ok())
        .unwrap_or(super::rail_private_name::ADMIT_ID_LEN);
    let live = estate.join("live");
    let b = baked(global, fab_home, &repo, &top)?;
    let subs = hooks::RailSubs {
        base: hooks::Subs {
            fleetd: live.join("bin").join("fleetd").to_string_lossy().into_owned(),
            fleet: live.join("entry-points").join("fleet").to_string_lossy().into_owned(),
            hooks_dir: hooks_dir.to_string_lossy().into_owned(),
            identity_allow: b.allowed,
            secret_patterns: b.patterns,
            secret_admit: b.admit,
            catch_up: b.catch_up,
            notes: b.notes,
        },
        audience: audience.clone(),
        admit_id_len,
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
    // Each gen3 door replaced keeps its bytes beside it, and on a restore each native leak door: the preimage a rollback
    // copies back.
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
    let mut lines: Vec<String> = steps.iter().map(|(p, _, why)| format!("write {} ({why})", p.display())).collect();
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
    publish(&hooks_dir, &writes, || {
        // Git locks and replaces its local configuration atomically. It is the final step, so
        // a nonzero status rolls back the hooks and a successful config write has no later failure.
        let config = repo.git(&["config", "--local", "fab.guard.profile", "rail"]);
        if config.ok() { Ok(()) } else { Err("could not record the rail guard profile in Git config".into()) }
    })?;
    lines.push(format!("native rail guard installed; {} file(s) changed{}", steps.len(),
        if rollback.is_empty() { String::new() } else { format!("; rollback: {}", rollback.join(" && ")) }));
    Ok(lines)
}
