//! May this key put a change into this repository?
//!
//! Every ordinary seat's key is bound to one checkout, the estate's. It lands there, and in a registered project whose
//! authored team names the seat; nowhere else. The project is read from the folder's own Git repository and never from a
//! field of the request, so a change made in one repository cannot be entered as another's: the caller keeps
//! Entry.root beside the change and fills Change.project from Entry.project.
//!
//! What was judged is what is published: push to Entry.url and Entry.branch by that address, never by a remote's name.
//! Whether a repository is private is what the registry pass last read from the forge; for a key's own checkout without a
//! fresh visibility record, asks the remote once without credentials whether it answers publicly.

use crate::kinds::Readers;
use fleetd_infra::child::{bounded, QUIET_GIT};
use fleetd_infra::routeread::common_gitdir;
use fleetd_infra::same_address::{self, SameAddress};
use fleetd_seats::record::{current_names, valid_name, Register};
use fleetd_store::registry_publish::visibility;
use fleetd_store::registry_read::{to_json, Registry};
use fleetd_store::settings::{catalog::Catalog, products::Product, scoped, val};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::canonicalize;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The projects whose authored team names `seat`, or the name the rename lineage says it has now: a change handed in and
/// a lane claimed before a rename still say the old name. A name a record still holds is its own seat — a renamed seat's
/// stub keeps `<seat>.json` on disk but is no seat ([`Register::renamed_stub`]), so the file's existence alone cannot
/// say it; the register's own-record read can.
fn teams_of(registry: &Registry, settings: &Product, global: &Path, seat: &str) -> BTreeSet<String> {
    let of = |name: &str| scoped::memberships(Some(registry), name, &|k| scoped::lookup_from_product(settings, k));
    let mut teams = of(seat);
    // `fleetd-front/seats` is the folder family_of reads too. A record that will not read keeps the name its own seat,
    // as the file's existence did: widening to the lineage's name is the answer that must not come by mistake.
    let own = || valid_name(seat) && Register::new(global.join("fleetd-front/seats"), global.join("seats")).with_global_dir(global).own_seat(seat).unwrap_or(true);
    if let Some(now) = current_names(global).get(&seat.to_lowercase()).filter(|_| !own()) {
        teams.extend(of(now));
    }
    teams
}

/// Who may ask for the pull requests of a project without being on its team.
const ASKERS: &str = "land.request_askers";

const TEAMS: &str = "land.teams";

/// The words of `key` that stand in the project `project`'s OWN value, as a list of names. What does not read names
/// nobody, and neither do words of the host: not alone, and not where the project's own are an addition over them, since
/// then a name the host already holds is the host's and not the project's. None: nothing of the project's stands there.
fn own_words(key: &str, project: &str, facts: &Facts) -> Option<Vec<String>> {
    let fab = Product::fab(facts.fab_home, Some(facts.global), Catalog::shipped_fab_arc());
    if fab.lookup_strict(key, Some(project)).is_err() {
        return None;
    }
    let (said, from) = fab.lookup(key, Some(project))?;
    if !from.starts_with("project ") {
        return None;
    }
    let said = val::as_list(&said)?;
    let held: Vec<String> = if from.contains(" over ") {
        fab.lookup(key, None).and_then(|(host, _)| val::as_list(&host).map(|l| l.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect())).unwrap_or_default()
    } else {
        Vec::new()
    };
    Some(said.iter().filter_map(|w| w.as_str()).filter(|name| !held.iter().any(|h| h == name)).map(str::to_owned).collect())
}

/// Whether the project's own [ASKERS] names exactly this caller.
fn asks_in(project: &str, name: &str, facts: &Facts) -> bool {
    !name.is_empty() && own_words(ASKERS, project, facts).is_some_and(|names| names.iter().any(|n| n == name))
}

/// The whole teams the project `key` itself names in its own [TEAMS]: the teams whose every agent counts for `key`. It does
/// not pass on — what `key` names brings the teams THAT it names not. Empty when the project names nobody.
fn teams_named_by(key: &str, facts: &Facts) -> Vec<String> {
    own_words(TEAMS, key, facts).unwrap_or_default()
}

const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Result of asking a remote address once, with zero credentials, whether it answers publicly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnonProbe {
    /// The remote answered without a login: it is public.
    Public,
    /// The remote asked for a login or hid a private repository behind 401/403/404.
    NeedsLogin,
    /// The remote gave no usable answer (timeout, DNS/connect failure, 5xx, tool error).
    NoAnswer(String),
}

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
    /// Anonymous reach probe for a key's own checkout when no fresh visibility record exists.
    /// When `None`, [`probe_anonymous`] is used.
    pub anon_probe: Option<&'a dyn Fn(&str) -> AnonProbe>,
    /// The setting seats.native_family: the family of a seat on Claude Code's own login whose record leaves it out.
    pub native: &'a dyn Fn() -> Option<String>,
    pub handed_land: Option<&'a dyn Fn(&str, &str, &Path) -> Option<String>>,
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
    /// The open handed-off task row (`task/N`) that granted [To::Land] when the caller is not on the project's team.
    pub handed_row: Option<String>,
}

/// What the key is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To {
    Land,
    /// What the project's own land.request_askers gives a key that may not land: to ask for a pull request at a commit it names,
    /// and to take out what it brought in so. Whoever grants it holds the caller to that; [To::Land] is not in it.
    Asks,
    /// Whoever the project lets read it: with [Readers::Team] only who may land.
    Read(Readers),
    /// The owner (`identity.add`, no seat) taking out a landing in any registered project.
    OwnerUndo,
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
    // Readers and undos come by here too, so it never says "nothing to land".
    let unowned = || no("in no Git checkout", "so it names no project. Next: ask from a checkout of the project, or name one with --repo DIR; to land, fab work claim LANE there first".into());
    let top = lane.ancestors().find(|p| p.join(".git").exists()).ok_or_else(unowned)?;
    let common = repository(top).ok_or_else(unowned)?;
    let whose = format!("in the repository {}", common.display());
    let no = |why: String| no(&whose, why);

    let settings = Product::fleet(facts.global, Some(facts.fab_home), Catalog::shipped_fleet_arc());
    let checkout = common.parent().unwrap_or(common.as_path());
    let add = format!("fleet projects add {} --name NAME", fleetd_infra::shell::quote(&checkout.display().to_string()));
    let unread = |e: String| no(format!("{e}, so no project is known. Next: {add}"));
    let (reg_path, auth_path) = (facts.global.join("registry.json"), facts.fab_home.join("_global/registry-authored.json"));
    let registry = Registry::new(&reg_path, &auth_path).map_err(unread)?;
    let claims = claims(&registry, &common).map_err(|why| {
        // Neither layer was ever written: an empty home has no project yet, which is not UNKNOWN. Only a
        // layer that is not there at all is empty; one that does not read stays UNKNOWN.
        if [reg_path.as_path(), auth_path.as_path()]
            .iter()
            .all(|p| matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
        {
            no(format!("no project is registered here. Next: {add}"))
        } else {
            unread(why)
        }
    })?;
    // fail-open-allow: rows that do not read name nobody, and then two folders stay two claims
    let rows = settings.lookup("land.next.projects", None).and_then(|(v, _)| val::as_list(&v).map(|l| l.iter().filter_map(|w| Some(w.as_str()?.split_once('=')?.0.trim().to_owned())).collect()));
    let claim = one_claim(claims, &rows.unwrap_or_default()).map_err(|names| no(format!("{} projects claim it ({}). Next: fleet projects forget the wrong ones", names.len(), names.join(", "))))?;
    let walled = settings.lookup("seats.sandbox_projects", None).and_then(|(v, _)| val::as_list(&v).map(|l| l.iter().filter_map(|w| Some(w.as_str()?.split('=').next()?.trim().to_lowercase())).collect::<BTreeSet<_>>())).unwrap_or_default();
    // The key's own checkout is its own only while the list gives this repository to no other folder. A setting names no checkout.
    let elsewhere = own.is_some();
    let is_own = own.filter(|root| to != To::Asks && repository(root).as_ref() == Some(&common) && claim.as_ref().is_none_or(|(_, p)| p == root));
    let owner_undo = to == To::OwnerUndo;
    if is_own.is_none() && !who.teams && !owner_undo {
        return Err(no("this key was issued for its own repository only. Next: hand the change to a seat of that project".into()));
    }
    let own_one = is_own.is_some();
    let (project, root, handed_row) = match (is_own, claim) {
        (Some(root), claim) => (claim.and_then(|(keys, _)| keys.into_iter().next()), root, None),
        (None, None) => return Err(no(format!("no registered project has it. Next: {add}"))),
        (None, Some((keys, root))) => {
            // A list or a team that does not read names nobody.
            let reads = to == To::Read(Readers::Fleet) || owner_undo;
            // Every name of the claim must name the seat: a name one writes for oneself lets into nothing.
            if let Some(key) = keys.iter().find(|key| to == To::Asks && !asks_in(key, who.name, facts)) {
                return Err(no(format!("{ASKERS} of {key} does not name {}. Next: the lead of {key} names it there: fab settings set {ASKERS} NAMES --project {key} --because TEXT", who.name)));
            }
            let member = teams_of(&registry, &settings, facts.global, who.name);
            let mut handed_row = None;
            if let Some(key) = keys.iter().find(|key| {
                // The project's own [TEAMS] names whole teams: an agent of one of them counts for it without a grant of
                // its own. Never for [To::Asks], which stays with [ASKERS] alone.
                if reads || to == To::Asks || member.contains(*key) || teams_named_by(key, facts).iter().any(|team| member.contains(team)) {
                    return false;
                }
                if to == To::Land {
                    if let Some(row) = facts.handed_land.and_then(|check| check(who.name, key, top)) {
                        handed_row = Some(row);
                        return false;
                    }
                }
                true
            }) {
                return Err(no(format!("the team of {key} does not name {}. Next: fleet team {key} shows who leads it and the line that adds the seat, or hand its sha to that lead, or, for a whole team, the lead of {key} names it once: fab settings set {TEAMS} PROJECT --project {key} --because TEXT", who.name)));
            }
            (keys.into_iter().next(), root, handed_row)
        }
    };
    // Both folders are proven, the key's own checkout too: a seat can write its own .git to point into another repository.
    // A Git that itself failed is asked again with its own words, never read as the folder's verdict.
    let proven = |link: Link| match link {
        Link::Linked => Ok(()),
        Link::ProvenNotLinked => Err(no("the folder is not a worktree Git itself registered there. Next: fab work claim LANE in the project, and land from there".into())),
        Link::GitFailed(why) => Err(no(format!("Git itself could not answer ({why}). Next: ask again"))),
    };
    proven(linked(&root, &common, &root))?;
    proven(linked(top, &common, &lane))?;
    // An agent that is walled off can have made this lane: the git of what follows runs outside, on the lane's own config.
    if root.file_name().into_iter().chain(project.as_deref().map(OsStr::new)).any(|name| walled.contains(&name.to_string_lossy().to_lowercase())) {
        let admin = git_answer(top, &["rev-parse", "--absolute-git-dir"]).map_err(|why| no(format!("Git itself could not answer ({why}). Next: ask again")))?;
        fleetd_seats::recipe::plain_lane_config(Path::new(OsStr::from_bytes(admin.trim_ascii_end()))).map_err(|why| no(format!("{why}. Next: the same change from a new lane, fab work claim LANE")))?;
    }

    // The key may; what is wrong from here on is the project's. Where the key lands helps only when that is another checkout.
    let no = |why: String| if elsewhere && !own_one { no(why) } else { format!("{}: {why}", folder.display()) };
    let (remote, branch) = (facts.trunk)(&root).map_err(|e| {
        let next = if e.contains("Next") { String::new() } else { format!(". Next: git -C {} config --local --get-regexp '^fab.trunk' shows what it declares", root.display()) };
        no(e + &next)
    })?;
    let urls = git_answer(&root, &["remote", "get-url", "--push", "--all", "--", &remote])
        .map_err(|why| no(format!(
            "Git itself could not answer ({why}). Next: ask again if temporary. For a missing remote, compare `git remote` in {} with the project's fab.trunk declaration.",
            root.display()
        )))?;
    let mut urls = urls.split(|b| *b == b'\n').filter_map(|u| std::str::from_utf8(u).ok()).filter(|u| !u.is_empty());
    let (Some(url), None) = (urls.next(), urls.next()) else {
        return Err(no(format!("remote {remote} has not exactly one push address. Next: git remote -v in {}", root.display())));
    };
    let slug = (facts.slug)(url);
    let target = slug
        .clone()
        .or_else(|| http_clean_url(url))
        .unwrap_or_else(|| "owner/repo".to_owned());
    let refuse_public = || {
        Err(no(format!(
            "{url} is public and a public push is the owner's yes. Next: ask the owner, whose yes is written with: fleet settings set judge.outward_allowed --add {target} --because TEXT"
        )))
    };
    let refuse_unread = || {
        if let Some(path) = folder_of(url) {
            return Err(no(format!("{path} is a folder of this machine that has a remote of its own (as a copy made by git clone --bare has), so what goes there may go on. Next: git -C {path} remote, and take that one out if nothing is to go on: git -C {path} remote remove NAME")));
        }
        Err(no(format!(
            "nothing fresh says {url} is private. Next: wait for the registry pass, or ask the owner, whose yes is written with: fleet settings set judge.outward_allowed --add {target} --because TEXT"
        )))
    };
    match reach(url, facts, &settings) {
        Reach::Inside => {}
        Reach::Public => return refuse_public(),
        Reach::Unread if own_one => match own_probe_target(url, slug.as_deref()) {
            OwnReach::OwnHost => {}
            OwnReach::Unread => return refuse_unread(),
            OwnReach::Probe(probe_url) => {
                let probe = facts.anon_probe.unwrap_or(&probe_anonymous);
                match probe(&probe_url) {
                    AnonProbe::NeedsLogin => {}
                    AnonProbe::Public => return refuse_public(),
                    AnonProbe::NoAnswer(why) => {
                        return Err(no(format!(
                            "could not reach {url} to check whether it is public ({why}). Next: retry once reachable, or ask the owner, whose yes is written with: fleet settings set judge.outward_allowed --add {target} --because TEXT"
                        )));
                    }
                }
            }
        },
        Reach::Unread => return refuse_unread(),
    }
    let url = url.to_owned();
    // Asked in a folder below, the change is still the whole lane's, and git fetches only from its top.
    let lane = top.to_path_buf();
    Ok(Entry { project, root, lane, remote, branch, url, handed_row })
}

/// May this seat have its project's first test add the project at the build machines (`fleet projects onboard`)? Only a
/// member may: the project is in the registry and its authored team names the seat, by the same list and the same teams as
/// [may]. Unlike a landing, a key issued for one repository gets nothing here, not even that one: guests hold such keys.
pub fn member_of(who: &Caller, project: &str, global: &Path, fab_home: &Path) -> Result<(), String> {
    if !who.teams {
        return Err(format!("{} is a guest here, or its key was issued for one repository only. Next: a seat of {project}'s team that is no guest runs the first test", who.name));
    }
    let registry = Registry::new(&global.join("registry.json"), &fab_home.join("_global/registry-authored.json"))?;
    if to_json(&registry.fold().map_err(|e| e.0)?.projects).get(project).is_none() {
        return Err(format!("no registered project is named {project}. Next: fleet projects add CHECKOUT --apply"));
    }
    let settings = Product::fleet(global, Some(fab_home), Catalog::shipped_fleet_arc());
    if !teams_of(&registry, &settings, global, who.name).contains(project) {
        return Err(format!("the team of {project} does not name {}. Next: fleet team {project} shows who leads it and the line that adds the seat, or a seat of that team runs the first test", who.name));
    }
    Ok(())
}

/// The registered checkout of a project.
pub fn checkout(project: &str, facts: &Facts) -> Result<PathBuf, String> {
    checkout_at(facts.global, facts.fab_home, project)
}

/// [checkout] over the two homes a caller derived itself, which is all this read needs of [Facts].
pub fn checkout_at(global: &Path, fab_home: &Path, project: &str) -> Result<PathBuf, String> {
    let registry = Registry::new(&global.join("registry.json"), &fab_home.join("_global/registry-authored.json"))?;
    let projects = to_json(&registry.fold().map_err(|e| e.0)?.projects);
    checkout_in(&projects, project)
}

fn checkout_in(projects: &serde_json::Value, project: &str) -> Result<PathBuf, String> {
    projects[project]["path"].as_str().map(PathBuf::from).ok_or_else(|| format!("the project list names no checkout of {project}. Next: fleet projects"))
}

/// All names of this repository before one_claim selects the door, from one registry snapshot; then every other name whose
/// folder reads as no repository now (moved, gone): of those nobody can say that they are not this one.
pub fn repository_names(global: &Path, fab_home: &Path, project: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let registry = Registry::new(&global.join("registry.json"), &fab_home.join("_global/registry-authored.json"))?;
    let projects = to_json(&registry.fold().map_err(|e| e.0)?.projects);
    let root = checkout_in(&projects, project)?;
    let common = repository(&root).ok_or_else(|| format!("the repository of {project} does not read"))?;
    let names: Vec<_> = claims_in(&projects, &common)?.into_iter().map(|(key, _)| key).collect();
    if !names.iter().any(|name| name == project) {
        return Err(format!("the checkout of {project} changed while looking up its names"));
    }
    let read = |rec: &serde_json::Value| rec["path"].as_str().is_some_and(|p| repository(Path::new(p)).is_some());
    let unread = projects.as_object().into_iter().flatten().filter(|(key, rec)| !names.contains(key) && !read(rec)).map(|(key, _)| key.clone()).collect();
    Ok((names, unread))
}

/// The setting of a project (fab's) that says who puts changes on its main: `land` or `keep`.
pub const MAIN: &str = "land.main";

/// The registered checkouts whose main people keep, as far as that reads. For a rule before a command, which refuses nothing on
/// a guess; what moves main itself asks more strictly (fleetd-gates kept_main.rs).
pub fn kept_checkouts(global: &Path, fab_home: &Path) -> Vec<PathBuf> {
    let registry = Registry::new(&global.join("registry.json"), &fab_home.join("_global/registry-authored.json"));
    let Some(projects) = registry.ok().and_then(|r| Some(to_json(&r.fold().ok()?.projects))) else { return Vec::new() };
    let settings = Product::fab(fab_home, Some(global), Catalog::shipped_fab_arc());
    let kept = |name: &str| settings.lookup_strict(MAIN, Some(name)).is_ok_and(|v| v == "keep");
    projects.as_object().into_iter().flatten().filter(|(name, _)| kept(name)).filter_map(|(_, rec)| rec["path"].as_str().map(PathBuf::from)).collect()
}

/// The model family a seat reads with, from the record the front keeps of it: Claude for a Claude model, whoever bills it.
/// A team's word for it is not asked: teams and records name one family by two words, and two would pass for two families.
pub fn family_of(seat: &str, facts: &Facts) -> Option<String> {
    if seat.starts_with('.') || seat.contains('/') {
        return None;
    }
    let record = facts.global.join("fleetd-front/seats").join(format!("{seat}.json"));
    // fail-open-allow: a record that is not there or does not read names no family, and no family is never another one
    let (text, _) = fleetd_infra::fs::read_no_follow(&record, 1 << 20, false).ok()?;
    let record: serde_json::Value = serde_json::from_slice(&text).ok()?;
    let own_login = matches!(record["harness"].as_str().map(str::trim), Some("claude" | "claude-native"));
    let native = || own_login.then(|| (facts.native)()).flatten().filter(|f| !crate::readers::is_unknown(f));
    fleetd_infra::seatfamily::reading_family(seat, record.as_object()?).map(str::to_owned).or_else(native)
}

pub const USAGE: &str = "usage: fleet land may [FOLDER]\nMay this seat put a change of FOLDER (here, when none is named) onto that repository's main, and where it would go. Reads only. A caller that only the project's setting land.request_askers names hears that it may ask for pull requests and nothing else.";

/// fleet land may [FOLDER]: the answer in one line; a refusal says the next step.
/// `kept`: whether people keep main of the project ([MAIN]), where the door refuses whatever would move it.
pub fn say(who: &Caller, folder: &Path, facts: &Facts, kept: &dyn Fn(&str) -> Result<bool, String>) -> Result<Vec<String>, String> {
    let (e, asks) = match may_enter(who, folder, facts) {
        Ok(e) => (e, false),
        Err(no) => (may(To::Asks, who, folder, facts).map_err(|_| no)?, true),
    };
    if let Some(project) = e.project.as_deref() {
        if kept(project)? {
            let does = if asks {
                format!("{} can have no pull request landed there and take out nothing", who.name)
            } else {
                format!("fleet land enter, from {}, hands the lane over as a branch with the text of a request, and a person merges it", e.lane.display())
            };
            return Ok(vec![format!("{} (the setting {MAIN} of {project} is keep): {does}", crate::words::KEPT)]);
        }
    }
    if asks {
        let project = e.project.as_deref().unwrap_or_default();
        return Ok(vec![format!("{} may ask for pull requests of {project} at a named commit (fleet land enter COMMIT --request N), take out what it brought in so (fleet land undo COMMIT -- WHY), and nothing else", who.name)]);
    }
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
    claims_in(&projects, common)
}

fn claims_in(projects: &serde_json::Value, common: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let projects = projects.as_object().ok_or("the project registry holds no projects")?;
    let at = |rec: &serde_json::Value| rec["path"].as_str().and_then(|p| canonicalize(p).ok());
    let here = projects.iter().filter_map(|(key, rec)| Some((key.clone(), at(rec)?)));
    Ok(here.filter(|(_, path)| repository(path).as_deref() == Some(common)).collect())
}

/// The one claim out of them, with its names; Err: the names that claim the repository against each other. Names of one
/// folder are one claim. Where land.next.projects names one of them, that one alone is it: the other folders are copies.
fn one_claim(all: Vec<(String, PathBuf)>, rows: &BTreeSet<String>) -> Result<Option<(Vec<String>, PathBuf)>, Vec<String>> {
    let named: Vec<_> = all.iter().filter(|(key, _)| rows.contains(key)).collect();
    let of: Vec<_> = if named.is_empty() { all.iter().collect() } else { named };
    let Some((_, root)) = of.first().copied() else { return Ok(None) };
    if (of.len() > 1 && rows.contains(&of[0].0)) || of.iter().any(|(_, path)| path != root) {
        return Err(all.iter().map(|(key, _)| key.clone()).collect());
    }
    Ok(Some((of.iter().map(|(key, _)| key.clone()).collect(), root.clone())))
}

/// What Git's own answer makes of top being a checkout of common, found from inside folder.
enum Link {
    /// Git itself registered it there.
    Linked,
    /// Git answered and it is not — a verdict on the folder.
    ProvenNotLinked,
    /// Git itself errored: no verdict on the folder, only its own words and a retry.
    GitFailed(String),
}

/// Is top a checkout of common as Git finds it from inside folder: the main one, or a worktree whose registration
/// points back? A copied, linked or rewritten .git is neither — and a Git that itself errored is no verdict at all.
fn linked(top: &Path, common: &Path, folder: &Path) -> Link {
    if let (Some(got_top), Some((got_admin, got_common))) = (
        fleetd_infra::revlist_cache::show_toplevel_no_spawn(folder),
        fleetd_infra::revlist_cache::gitdirs_no_spawn(folder),
    ) {
        if got_top == top && got_common == common {
            if common == top.join(".git") {
                if got_admin == common
                    && std::fs::symlink_metadata(common).is_ok_and(|m| m.is_dir())
                {
                    return Link::Linked;
                }
            } else if got_admin.parent() == Some(common.join("worktrees").as_path()) {
                if let Ok((back, _)) = fleetd_infra::fs::read_no_follow(&got_admin.join("gitdir"), 8192, false) {
                    let dot = got_admin.join(OsStr::from_bytes(back.strip_suffix(b"\n").unwrap_or(&back)));
                    if dot.file_name() == Some(OsStr::new(".git"))
                        && dot.parent().and_then(|p| canonicalize(p).ok()).as_deref() == Some(top)
                    {
                        return Link::Linked;
                    }
                }
            }
        }
    }
    let ask = ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir", "--absolute-git-dir"];
    let out = match git_answer(folder, &ask) {
        Ok(out) => out,
        Err(why) => return Link::GitFailed(why),
    };
    let before = [top.as_os_str().as_bytes(), b"\n", common.as_os_str().as_bytes(), b"\n"].concat();
    let Some(admin) = out.strip_prefix(before.as_slice()).and_then(|a| a.strip_suffix(b"\n")) else { return Link::ProvenNotLinked };
    let admin = Path::new(OsStr::from_bytes(admin));
    if common == top.join(".git") {
        return Link::Linked;
    }
    let Ok((back, _)) = fleetd_infra::fs::read_no_follow(&admin.join("gitdir"), 8192, false) else { return Link::ProvenNotLinked };
    let dot = admin.join(OsStr::from_bytes(back.strip_suffix(b"\n").unwrap_or(&back)));
    if admin.parent() == Some(common.join("worktrees").as_path())
        && dot.file_name() == Some(OsStr::new(".git"))
        && dot.parent().and_then(|p| canonicalize(p).ok()).as_deref() == Some(top)
    {
        Link::Linked
    } else {
        Link::ProvenNotLinked
    }
}

enum Reach {
    Inside,
    Public,
    Unread,
}

enum OwnReach {
    OwnHost,
    Probe(String),
    Unread,
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len()).filter(|h| h.eq_ignore_ascii_case(prefix)).map(|_| &s[prefix.len()..])
}

/// For an `http://` or `https://` URL, return the URL with scheme lowercased and any `userinfo@` stripped.
pub fn http_clean_url(url: &str) -> Option<String> {
    let (scheme, rest) = strip_prefix_ci(url, "https://")
        .map(|r| ("https", r))
        .or_else(|| strip_prefix_ci(url, "http://").map(|r| ("http", r)))?;
    let (authority, tail) = match rest.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (rest, None),
    };
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if hostport.is_empty() {
        return None;
    }
    Some(match tail {
        Some(p) => format!("{scheme}://{hostport}/{p}"),
        None => format!("{scheme}://{hostport}"),
    })
}

/// Extract `(host, path)` from an SSH URL (`ssh://[user@]host[:port]/path`) or SCP-style address (`[user@]host:path`).
fn ssh_host_and_path(url: &str) -> Option<(String, &str)> {
    if let Some(rest) = strip_prefix_ci(url, "ssh://") {
        let (authority, path) = rest.split_once('/')?;
        let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = if let Some(inner) = hostport.strip_prefix('[') {
            inner.split_once(']')?.0
        } else {
            hostport.split_once(':').map_or(hostport, |(h, _)| h)
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        return (!host.is_empty()).then_some((host, path));
    }
    if url.contains("://") || url.starts_with('/') || url.starts_with('.') {
        return None;
    }
    let (before, path) = url.split_once(':')?;
    if before.is_empty() || before.contains('/') || path.is_empty() {
        return None;
    }
    let host = before.rsplit_once('@').map_or(before, |(_, h)| h);
    let host = host.trim_matches(['[', ']']).trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some((host, path))
}

fn own_probe_target(url: &str, slug: Option<&str>) -> OwnReach {
    if let Some(slug) = slug {
        return OwnReach::Probe(format!("https://github.com/{slug}.git"));
    }
    if let Some(clean) = http_clean_url(url) {
        return OwnReach::Probe(clean);
    }
    if let Some((host, path)) = ssh_host_and_path(url) {
        let public_host = match host.as_str() {
            "github.com" | "www.github.com" | "ssh.github.com" => Some("github.com"),
            "gitlab.com" | "www.gitlab.com" => Some("gitlab.com"),
            "bitbucket.org" | "www.bitbucket.org" => Some("bitbucket.org"),
            "codeberg.org" | "www.codeberg.org" => Some("codeberg.org"),
            "git.sr.ht" => Some("git.sr.ht"),
            _ => None,
        };
        if let Some(forge) = public_host {
            return OwnReach::Probe(format!("https://{forge}/{}", path.trim_start_matches('/')));
        }
        return OwnReach::OwnHost;
    }
    OwnReach::Unread
}

/// Ask `probe_url` once via `git ls-remote` with zero credentials and a bounded timeout.
pub fn probe_anonymous(probe_url: &str) -> AnonProbe {
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT)
        .args(["-c", "credential.helper=", "-c", "core.askPass=", "-c", "http.extraHeader=", "ls-remote", "--heads", "--", probe_url])
        .current_dir("/");
    for name in [
        "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX",
        "GIT_CONFIG", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_ASKPASS", "SSH_ASKPASS",
        "HOME", "XDG_CONFIG_HOME", "NETRC",
    ] {
        cmd.env_remove(name);
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    let ran = match bounded(&mut cmd, None, PROBE_TIMEOUT) {
        Ok(ran) => ran,
        Err(e) => return AnonProbe::NoAnswer(format!("could not run git ls-remote: {e}")),
    };
    if !ran.finished() {
        return AnonProbe::NoAnswer(format!("timed out after {}s", PROBE_TIMEOUT.as_secs()));
    }
    if ran.ok() {
        return AnonProbe::Public;
    }
    let err = String::from_utf8_lossy(&ran.err);
    let low = err.to_ascii_lowercase();
    if low.contains("could not read username")
        || low.contains("could not read password")
        || low.contains("authentication failed")
        || low.contains("returned error: 401")
        || low.contains("returned error: 403")
        || low.contains("returned error: 404")
        || low.contains("repository not found")
        || (low.contains("repository '") && low.contains("' not found"))
    {
        return AnonProbe::NeedsLogin;
    }
    let why = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no answer").trim().to_owned();
    AnonProbe::NoAnswer(why)
}

fn folder_of(url: &str) -> Option<&str> {
    url.strip_prefix("file://").or(Some(url)).filter(|p| p.starts_with('/'))
}

fn reach(url: &str, facts: &Facts, settings: &Product) -> Reach {
    if let Some(path) = folder_of(url) {
        // A folder of this machine that hands on to nobody.
        let ends = git(Path::new(path), &["remote"]).is_some_and(|out| out.is_empty());
        return if ends { Reach::Inside } else { Reach::Unread };
    }
    let set = |key| settings.lookup(key, None).map(|(value, _)| value);
    let named = |key, needle: &str| set(key).as_ref().and_then(val::as_list).is_some_and(|l| l.iter().any(|w| w.as_str().is_some_and(|w| w.eq_ignore_ascii_case(needle))));
    let Some(slug) = (facts.slug)(url) else {
        if http_clean_url(url).is_some_and(|clean| named("judge.outward_allowed", &clean)) {
            return Reach::Inside;
        }
        return Reach::Unread;
    };
    // Only a bare owner/repo is a standing yes to a push; the dated words need the owner's card, which is not read here.
    if named("judge.outward_allowed", &slug) {
        return Reach::Inside;
    }
    let file = settings.lookup_host_authority("judge.visibility_cache").ok().and_then(|v| v.as_str().map(str::to_owned));
    let file = file.map(|name| facts.fab_home.join("_global/.state").join(name));
    let doc = file.and_then(|f| visibility::read(&f).ok().flatten()).map(|(_, doc)| doc).filter(|doc| doc["version"] == 1);
    let repos = doc.as_ref().and_then(|doc| doc["repos"].as_object());
    let rows_of = |name: &str| repos.into_iter().flatten().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, row)| row).collect::<Vec<_>>();
    // A renamed repository is public when any of its names is; its new name has no answer of its own yet.
    let words: Vec<String> = set(same_address::SETTING).as_ref().and_then(val::as_list).into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect();
    let others = SameAddress::of(&words).other_github_names(&slug);
    let public = |name: &str| named("judge.public_repos", name) || rows_of(name).iter().any(|r| r["visibility"] == "public");
    let mut rows = rows_of(&slug);
    if rows.is_empty() {
        rows = others.iter().flat_map(|o| rows_of(o)).collect();
    }
    if public(&slug) || others.iter().any(|o| public(o)) {
        Reach::Public
    } else if !rows.is_empty() && rows.iter().all(|r| visibility::fresh_private(r, facts.now)) {
        Reach::Inside
    } else {
        Reach::Unread
    }
}

#[cfg(test)]
thread_local! {
    static RIGHT_GIT_EXECS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One bounded Git question about the repository dir is in, whatever repository the environment names. Ok is Git's
/// own zero answer; Err is its own failure words — a caller must never read them as a verdict on the folder.
fn git_answer(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    #[cfg(test)]
    RIGHT_GIT_EXECS.with(|c| c.set(c.get() + 1));
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT).arg("-C").arg(dir).args(args);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"] {
        cmd.env_remove(name);
    }
    let ran = bounded(&mut cmd, None, GIT_TIMEOUT).map_err(|e| format!("git could not run: {e}"))?;
    if !ran.finished() {
        return Err(format!("git did not answer within {}s", GIT_TIMEOUT.as_secs()));
    }
    if !ran.ok() {
        let err = String::from_utf8_lossy(&ran.err);
        let why = err.lines().find(|l| !l.trim().is_empty()).map(str::trim).map(str::to_owned)
            .or_else(|| ran.code().map(|c| format!("exit status {c}")))
            .unwrap_or_else(|| "no answer".into());
        return Err(why);
    }
    Ok(ran.out)
}

/// The same question's stdout when Git answered zero, else None.
fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    git_answer(dir, args).ok()
}

#[cfg(test)]
mod linked_nospawn_tests {
    use super::*;

    /// proving main checkout and valid linked worktree must spawn 0 git processes while still rejecting forged .git.
    #[test]
    fn linked_proves_main_and_worktree_without_spawning_git_and_rejects_forged() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-right-linked-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(&top).unwrap();
        let top = canonicalize(&top).unwrap();
        let repo = top.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sh = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        sh(&["add", "a.txt"]);
        sh(&["commit", "-q", "-m", "init"]);
        let wt = top.join("wt");
        sh(&["worktree", "add", "-q", "-b", "lane/x", wt.to_str().unwrap()]);
        let common = canonicalize(repo.join(".git")).unwrap();

        let before = RIGHT_GIT_EXECS.with(std::cell::Cell::get);
        assert!(matches!(linked(&repo, &common, &repo), Link::Linked));
        assert!(matches!(linked(&wt, &common, &wt), Link::Linked));
        let sub = wt.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(matches!(linked(&wt, &common, &sub), Link::Linked));
        assert_eq!(RIGHT_GIT_EXECS.with(std::cell::Cell::get) - before, 0, "valid main/worktree linked() must spawn 0 git processes");

        // Forged .git file pointing into common's worktrees admin dir without back-pointer must still be rejected.
        let forged = top.join("forged");
        std::fs::create_dir_all(&forged).unwrap();
        std::fs::write(forged.join(".git"), format!("gitdir: {}\n", common.join("worktrees/wt").display())).unwrap();
        assert!(!matches!(linked(&forged, &common, &forged), Link::Linked), "forged .git without matching back-pointer must be rejected");

        let _ = std::fs::remove_dir_all(&top);
    }
}
