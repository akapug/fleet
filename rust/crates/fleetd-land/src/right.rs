//! May this key put a change into this repository?
//!
//! Every ordinary seat's key is bound to one checkout, the estate's. It lands there, and in a registered project whose
//! authored team names the seat; nowhere else. The project is read from the folder's own Git repository and never from a
//! field of the request, so a change made in one repository cannot be entered as another's: the caller keeps
//! Entry.root beside the change and fills Change.project from Entry.project.
//!
//! What was judged is what is published: push to Entry.url and Entry.branch by that address, never by a remote's name.
//! No network here. Whether a repository is private is what the registry pass last read from the forge.

use crate::kinds::Readers;
use fleetd_infra::child::{bounded, QUIET_GIT};
use fleetd_infra::routeread::common_gitdir;
use fleetd_store::registry_publish::visibility;
use fleetd_store::registry_read::{to_json, Registry};
use fleetd_store::settings::{catalog::Catalog, products::Product, scoped, val};
use std::ffi::OsStr;
use std::fs::canonicalize;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Who asks, as the front proved it from the key.
pub struct Caller<'a> {
    pub name: &'a str,
    /// The checkout the front binds this key to.
    pub own: Option<&'a Path>,
    /// The key is on the estate pair, so teams count. A key issued for one repository stays in that one.
    pub teams: bool,
}

/// A checkout's remote and branch, or why it has none to push to.
pub type TrunkOf<'a> = &'a dyn Fn(&Path) -> Result<(String, String), String>;

/// Where the project list, the teams and the settings lie, and the two reads of a repository this crate does not hold.
pub struct Facts<'a> {
    /// The fleet home's _global folder, and the fab home.
    pub global: &'a Path,
    pub fab_home: &'a Path,
    /// The remote and branch the checkout declares as its trunk; Err for one it keeps local.
    pub trunk: TrunkOf<'a>,
    /// owner/repo of a plain GitHub address, None for any other.
    pub slug: &'a dyn Fn(&str) -> Option<String>,
    /// Seconds since 1970.
    pub now: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// None: the key's own checkout, which the registry does not name.
    pub project: Option<String>,
    pub root: PathBuf,
    pub lane: PathBuf,
    pub remote: String,
    pub branch: String,
    pub url: String,
}

/// What the key is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To {
    Land,
    /// Whoever the project lets read it: with [Readers::Team] only who may land.
    Read(Readers),
}

pub fn may_enter(who: &Caller, folder: &Path, facts: &Facts) -> Result<Entry, String> {
    may(To::Land, who, folder, facts)
}

/// The whole refusal: where the key lands, whose the folder is, what is wrong and the next step.
pub fn may(to: To, who: &Caller, folder: &Path, facts: &Facts) -> Result<Entry, String> {
    let own = who.own.and_then(|p| canonicalize(p).ok());
    let lands = own.as_ref().map_or("no checkout".into(), |p| p.display().to_string());
    let no = |whose: &str, why: String| format!("{}'s key lands in {lands}; {} is {whose}: {why}", who.name, folder.display());
    let lane = canonicalize(folder).map_err(|e| no("not readable", format!("{e}. Next: name a folder that is there")))?;
    let unowned = || no("in no Git checkout", "nothing to land. Next: fab work claim LANE in the project, and land from there".into());
    let top = lane.ancestors().find(|p| p.join(".git").exists()).ok_or_else(unowned)?;
    let common = repository(top).ok_or_else(unowned)?;
    let whose = format!("in the repository {}", common.display());
    let no = |why: String| no(&whose, why);

    let settings = Product::fleet(facts.global, Some(facts.fab_home), Catalog::shipped_fleet_arc());
    let unread = |e: String| no(format!("{e}, so no project is known. Next: fleet projects"));
    let registry = Registry::new(&facts.global.join("registry.json"), &facts.fab_home.join("_global/registry-authored.json")).map_err(unread)?;
    let mut claims = claims(&registry, &common).map_err(unread)?;
    if claims.len() > 1 {
        let names: Vec<&str> = claims.iter().map(|(k, _)| k.as_str()).collect();
        return Err(no(format!("{} projects claim it ({}). Next: fleet projects forget the wrong ones", names.len(), names.join(", "))));
    }
    let claim = claims.pop();
    // The key's own checkout is its own only while the list gives this repository to no other folder.
    let is_own = own.filter(|root| repository(root).as_ref() == Some(&common) && claim.as_ref().is_none_or(|(_, p)| p == root));
    if is_own.is_none() && !who.teams {
        return Err(no("this key was issued for its own repository only. Next: hand the change to a seat of that project".into()));
    }
    let own_one = is_own.is_some();
    let (project, root) = match (is_own, claim) {
        (Some(root), claim) => (claim.map(|(key, _)| key), root),
        (None, None) => return Err(no("no registered project has it. Next: fleet projects add CHECKOUT --apply".into())),
        (None, Some((key, root))) => {
            // A list or a team that does not read names nobody.
            let reads = to == To::Read(Readers::Fleet);
            if !reads && !scoped::memberships(Some(&registry), who.name, &|k| scoped::lookup_from_product(&settings, k)).contains(&key) {
                return Err(no(format!("the team of {key} does not name {}. Next: fleet team {key} shows who leads it and the line that adds the seat", who.name)));
            }
            (Some(key), root)
        }
    };
    // Both folders are proven, the key's own checkout too: a seat can write its own .git to point into another repository.
    if !linked(&root, &common, &root) || !linked(top, &common, &lane) {
        return Err(no("the folder is not a worktree Git itself registered there. Next: fab work claim LANE in the project, and land from there".into()));
    }

    let (remote, branch) = (facts.trunk)(&root).map_err(|e| no(format!("{e}. Next: land by a merge there")))?;
    let urls = git(&root, &["remote", "get-url", "--push", "--all", "--", &remote]).unwrap_or_default();
    let mut urls = urls.split(|b| *b == b'\n').filter_map(|u| std::str::from_utf8(u).ok()).filter(|u| !u.is_empty());
    let (Some(url), None) = (urls.next(), urls.next()) else {
        return Err(no(format!("remote {remote} has not exactly one push address. Next: git remote -v in {}", root.display())));
    };
    match reach(url, facts, &settings) {
        Reach::Inside => {}
        Reach::Unread if own_one => {}
        Reach::Public => return Err(no(format!("{url} is public and a public push is the owner's yes. Next: he adds owner/repo to judge.outward_allowed"))),
        Reach::Unread => return Err(no(format!("nothing fresh says {url} is private. Next: wait for the registry pass, or the owner adds owner/repo to judge.outward_allowed"))),
    }
    let url = url.to_owned();
    Ok(Entry { project, root, lane, remote, branch, url })
}

/// The registered checkout of a project.
pub fn checkout(project: &str, facts: &Facts) -> Result<PathBuf, String> {
    let registry = Registry::new(&facts.global.join("registry.json"), &facts.fab_home.join("_global/registry-authored.json"))?;
    let projects = to_json(&registry.fold().map_err(|e| e.0)?.projects);
    projects[project]["path"].as_str().map(PathBuf::from).ok_or_else(|| format!("the project list names no checkout of {project}. Next: fleet projects"))
}

/// The model family a seat runs on, from the record the front keeps of it. A team's word for it is not asked: teams and
/// records name one family by two words, and two words would pass for two families.
pub fn family_of(seat: &str, facts: &Facts) -> Option<String> {
    if seat.starts_with('.') || seat.contains('/') {
        return None;
    }
    let record = facts.global.join("fleetd-front/seats").join(format!("{seat}.json"));
    // fail-open-allow: a record that is not there or does not read names no family, and no family is never another one
    let (text, _) = fleetd_infra::fs::read_no_follow(&record, 1 << 20, false).ok()?;
    let record: serde_json::Value = serde_json::from_slice(&text).ok()?;
    record["family"].as_str().map(str::trim).filter(|f| !f.is_empty()).map(str::to_owned)
}

pub const USAGE: &str = "usage: fleet land may [FOLDER]\nMay this seat put a change of FOLDER (here, when none is named) onto that repository's main, and where it would go. Reads only.";

/// fleet land may [FOLDER]: the answer in one line; a refusal says the next step.
pub fn say(who: &Caller, folder: &Path, facts: &Facts) -> Result<Vec<String>, String> {
    let e = may_enter(who, folder, facts)?;
    let project = e.project.as_deref().unwrap_or("its own checkout");
    Ok(vec![format!("{} may land {} in {project} ({}): {} {} at {}", who.name, e.lane.display(), e.root.display(), e.remote, e.branch, e.url)])
}

/// The one shared .git directory behind a checkout, in its real place.
fn repository(checkout: &Path) -> Option<PathBuf> {
    common_gitdir(checkout).and_then(|d| canonicalize(d).ok()).filter(|d| d.is_dir())
}

/// Every registered checkout of exactly this repository, teamed or not. A folder above or below one is no claim.
fn claims(registry: &Registry, common: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let projects = to_json(&registry.fold().map_err(|e| e.0)?.projects);
    let projects = projects.as_object().ok_or("the project registry holds no projects")?;
    let at = |rec: &serde_json::Value| rec["path"].as_str().and_then(|p| canonicalize(p).ok());
    let here = projects.iter().filter_map(|(key, rec)| Some((key.clone(), at(rec)?)));
    Ok(here.filter(|(_, path)| repository(path).as_deref() == Some(common)).collect())
}

/// Is top a checkout of common as Git finds it from inside folder: the main one, or a worktree whose registration
/// points back? A copied, linked or rewritten .git is neither.
fn linked(top: &Path, common: &Path, folder: &Path) -> bool {
    let ask = ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir", "--absolute-git-dir"];
    let Some(out) = git(folder, &ask) else { return false };
    let before = [top.as_os_str().as_bytes(), b"\n", common.as_os_str().as_bytes(), b"\n"].concat();
    let Some(admin) = out.strip_prefix(before.as_slice()).and_then(|a| a.strip_suffix(b"\n")) else { return false };
    let admin = Path::new(OsStr::from_bytes(admin));
    if common == top.join(".git") {
        return true;
    }
    let Ok((back, _)) = fleetd_infra::fs::read_no_follow(&admin.join("gitdir"), 8192, false) else { return false };
    let dot = admin.join(OsStr::from_bytes(back.strip_suffix(b"\n").unwrap_or(&back)));
    admin.parent() == Some(common.join("worktrees").as_path())
        && dot.file_name() == Some(OsStr::new(".git"))
        && dot.parent().and_then(|p| canonicalize(p).ok()).as_deref() == Some(top)
}

enum Reach {
    Inside,
    Public,
    Unread,
}

fn reach(url: &str, facts: &Facts, settings: &Product) -> Reach {
    if let Some(path) = url.strip_prefix("file://").or(Some(url)).filter(|p| p.starts_with('/')) {
        // A folder of this machine that hands on to nobody.
        let ends = git(Path::new(path), &["remote"]).is_some_and(|out| out.is_empty());
        return if ends { Reach::Inside } else { Reach::Unread };
    }
    let Some(slug) = (facts.slug)(url) else { return Reach::Unread };
    let set = |key| settings.lookup(key, None).map(|(value, _)| value);
    let named = |key| set(key).as_ref().and_then(val::as_list).is_some_and(|l| l.iter().any(|w| w.as_str().is_some_and(|w| w.eq_ignore_ascii_case(&slug))));
    // Only a bare owner/repo is a standing yes to a push; the dated words need the owner's card, which is not read here.
    if named("judge.outward_allowed") {
        return Reach::Inside;
    }
    let ttl = set("judge.visibility_private_ttl_s").as_ref().and_then(val::as_i64).and_then(|n| u64::try_from(n).ok());
    let file = settings.lookup_host_authority("judge.visibility_cache").ok().and_then(|v| v.as_str().map(str::to_owned));
    let file = file.map(|name| facts.fab_home.join("_global/.state").join(name));
    let doc = file.and_then(|f| visibility::read(&f).ok().flatten()).map(|(_, doc)| doc).filter(|doc| doc["version"] == 1);
    let repos = doc.as_ref().and_then(|doc| doc["repos"].as_object());
    let rows: Vec<_> = repos.into_iter().flatten().filter(|(k, _)| k.eq_ignore_ascii_case(&slug)).map(|(_, row)| row).collect();
    if named("judge.public_repos") || rows.iter().any(|r| r["visibility"] == "public") {
        Reach::Public
    } else if !rows.is_empty() && rows.iter().all(|r| visibility::fresh_private(r, facts.now, ttl)) {
        Reach::Inside
    } else {
        Reach::Unread
    }
}

/// One bounded Git question about the repository dir is in, whatever repository the environment names.
fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT).arg("-C").arg(dir).args(args);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"] {
        cmd.env_remove(name);
    }
    bounded(&mut cmd, None, GIT_TIMEOUT).ok().filter(|ran| ran.ok()).map(|ran| ran.out)
}
