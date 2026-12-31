//! Both answer null wherever they cannot tell (no checkout, an unread register, a git that did not answer, a merge or a
//! rebase under way): the rules behind them refuse only on a home that was read. Local refs only, never a fetch.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

use fleetd_seats::oldcopy;
use fleetd_store::store_jit::FileSig;
use serde_json::{json, Map, Value};

use super::git::{branch_lease, cached_registry, file_sig, find_git_dir, git_common_dir, head_branch, run_git_bounded, shared_opted_in, shared_top_of};
use super::{catalog_default, read_json_opt, realpath, LiveFactContext, LiveReader};

pub(crate) static READERS: &[(&str, LiveReader)] = &[("seat.home", read_seat_home), ("shared.tracked", read_shared_tracked), ("lane.behind", read_lane_behind), ("lane.lease_record", read_lane_lease_record), ("lane.own", read_lane_own), ("project.own", read_project_own), ("copy.old", read_old_copies)];

/// The projects whose seat homes are no workplace, each named by its main checkout's folder, its registry key or its
/// registry name; "*" is every project. Empty turns the whole rule off.
const HOMES_KEY: &str = "shared_checkout.home_projects";
/// How many trunk commits a lane may lack before its first edit is told to take main in, by project; 0 is off.
const BEHIND_KEY: &str = "shared_checkout.lane_behind_max";
/// Seat home branch template (prior default of seats.home_branch_template).
const HOME_BRANCH_TEMPLATE: &str = "seat/{seat}";
/// Seconds one local git read may take on the answer path.
const GIT_S: f64 = 2.0;
/// What a merge, rebase, pick or revert under way leaves in the worktree's git directory.
const IN_FLIGHT: [&str; 5] = ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply"];
/// The first word of the lock reason fab work claim leaves on a room.
const LEASE_LOCK: &str = "lease:";

fn setting(ctx: &LiveFactContext, key: &str) -> Option<Value> {
    ctx.settings.get(key).or_else(|| catalog_default(key)).cloned()
}

/// The worktree a path stands in: its top, its own git directory, and the names its project goes by.
struct Checkout {
    top: String,
    gitdir: PathBuf,
    linked: bool,
    names: Vec<String>,
}

impl Checkout {
    fn at(ctx: &LiveFactContext, path: &str) -> Option<Checkout> {
        let mut dir = PathBuf::from(path);
        while !dir.is_dir() {
            if !dir.pop() { return None; }
        }
        let real = realpath(dir.to_str()?).ok()?;
        let top = Path::new(&real).ancestors().find(|d| fs::symlink_metadata(d.join(".git")).is_ok())?;
        let gitdir = find_git_dir(top.to_str()?)?;
        let common = git_common_dir(&gitdir);
        let main = Path::new(&common).parent()?.to_str()?;
        let mut names: Vec<String> = Path::new(main).file_name().and_then(|n| n.to_str()).map(str::to_owned).into_iter().collect();
        let registry = cached_registry(ctx);
        for (_, key) in registry.roots.iter().filter(|(root, _)| root == main) {
            names.push(key.clone());
            names.extend(registry.projects.get(key).and_then(|p| p.get("name")).and_then(Value::as_str).map(str::to_owned));
        }
        Some(Checkout { top: top.to_str()?.to_owned(), linked: gitdir != common, gitdir: PathBuf::from(gitdir), names })
    }

    fn in_flight(&self) -> bool {
        IN_FLIGHT.iter().any(|name| fs::symlink_metadata(self.gitdir.join(name)).is_ok())
    }

    /// A room, by its lease lock. A lock that does not read counts as one: the guard cannot tell, so it stands aside.
    fn leased(&self) -> bool {
        match fleetd_infra::fs::read_regular(&self.gitdir.join("locked")) {
            Ok(why) => why.starts_with(LEASE_LOCK.as_bytes()),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }

    fn head(&self) -> Option<String> {
        head_branch(self.gitdir.to_str()?)
    }

    fn git(&self, args: &[&str]) -> Option<String> {
        run_git_bounded(&self.top, args, GIT_S).filter(|(code, _)| *code == 0).map(|(_, out)| out.trim().to_owned())
    }

    /// The trunk's branch and commit as last fetched: the start every home and room shares, read and never fetched here.
    fn trunk(&self) -> Option<fleetd_infra::trunk::Trunk> {
        fleetd_infra::trunk::start_from(Path::new(&self.top), None).ok()?
    }

    /// The branch a checkout or switch of word would put here: a local branch, the one it stood on before for a dash,
    /// or one git makes from a single remote's. None: a commit, a tag, a path, or nothing git knows.
    fn branch_of(&self, word: &str, at: &str, verb: &str) -> Option<String> {
        if word == "-" {
            return self.git(&["rev-parse", "--symbolic-full-name", "@{-1}"])?.strip_prefix("refs/heads/").map(str::to_owned);
        }
        if word.is_empty() || word.starts_with('-') { return None; }
        let local = format!("refs/heads/{word}");
        if self.git(&["show-ref", "--verify", "--hash", &local]).is_some() {
            return Some(word.to_owned());
        }
        if self.git(&["rev-parse", "--verify", "--quiet", &format!("{word}^{{commit}}")]).is_some()
            || verb == "checkout" && fs::symlink_metadata(Path::new(at).join(word)).is_ok()
        {
            return None;
        }
        let remote = self.git(&["for-each-ref", "--format=%(refname)", &format!("refs/remotes/*/{word}")])?;
        (remote.lines().count() == 1).then(|| word.to_owned())
    }
}

/// One seat record as last read: its file's stat, and the home it names.
type Home = (FileSig, Option<String>);

/// The seat whose record names top as its folder.
fn seat_at(ctx: &LiveFactContext, top: &str) -> Option<String> {
    homes(ctx, |seats| seats.iter().find(|(_, (_, home))| home.as_deref() == Some(top)).map(|(seat, _)| seat.clone()))?
}

/// What `ask` finds among the seats' homes. Each record is parsed again only when its file moved.
fn homes<T>(ctx: &LiveFactContext, ask: impl FnOnce(&BTreeMap<String, Home>) -> T) -> Option<T> {
    static HELD: OnceLock<Mutex<(PathBuf, BTreeMap<String, Home>)>> = OnceLock::new();
    let dir = ctx.front_state_root().join("seats");
    let mut guard = HELD.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if guard.0 != dir {
        *guard = (dir.clone(), BTreeMap::new());
    }
    let racy = ctx.now_epoch - fleetd_store::store_jit::RACY_S;
    let mut seen = BTreeMap::new();
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        let Some(seat) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).map(str::to_owned) else { continue };
        let Some(sig) = file_sig(path.clone()) else { continue };
        let home = match guard.1.remove(&seat) {
            Some((old, home)) if old == sig && sig.changed_s() < racy => home,
            _ => read_json_opt(&path).ok().flatten()
                .filter(|record| record.get("retired").is_none_or(|r| r.is_null() || *r == Value::Bool(false)))
                .and_then(|record| record.get("worktree").and_then(Value::as_str).filter(|w| w.starts_with('/')).map(str::to_owned))
                .and_then(|home| realpath(&home).ok()),
        };
        seen.insert(seat, (sig, home));
    }
    guard.1 = seen;
    Some(ask(&guard.1))
}

/// seat.home {path, act, word, verb} or {act: edit, paths}: the registered home path stands in and whose it is, when the act is one its
/// setting speaks of; null for every other call.
/// - attach: git checkout or switch of word would put a branch here that is neither the trunk's nor the home's own;
///   create: word is the branch it would make. lane names the branch.
/// - edit: paths are the files a call writes; answered for the first one a home's git tracks, which path then names.
/// - door: word is the trunk as last fetched, and the home stands off its trunk branch. A registered home of any project
///   while the setting names one (empty is the rollback: the shared-checkout guard is then as it was), since this
///   act only opens what the shared-checkout guard would refuse.
fn read_seat_home(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let ask = args.as_object().ok_or("seat.home wants {path, act, word, verb} or {act, paths}")?;
    let word = |key: &str| ask.get(key).and_then(Value::as_str).unwrap_or("");
    let answer = if word("act") == "edit" {
        let paths = ask.get("paths").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        edited_home(ctx, paths)
    } else {
        home_of(ctx, word("path"), word("act"), word("word"), word("verb"))
    };
    Ok(answer.unwrap_or(Value::Null))
}

fn projects(ctx: &LiveFactContext) -> Vec<String> {
    let named = setting(ctx, HOMES_KEY).unwrap_or_default();
    named.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned).collect()
}

/// The checkout `path` stands in and its seat, when it is a registered home that nothing holds mid-merge. `any`: in
/// every project, not only the ones the setting names.
fn registered(ctx: &LiveFactContext, path: &str, projects: &[String], any: bool) -> Option<(Checkout, String)> {
    if projects.is_empty() || !path.starts_with('/') { return None; }
    let here = Checkout::at(ctx, path)?;
    let on = any || projects.iter().any(|p| p == "*" || here.names.contains(p));
    if !on || here.leased() || here.in_flight() { return None; }
    let seat = seat_at(ctx, &here.top)?;
    Some((here, seat))
}

/// How many written paths one call asks git about: a recursive copy names every leaf.
const EDITS_MAX: usize = 2000;

fn edited_home<'a>(ctx: &LiveFactContext, paths: impl Iterator<Item = &'a str>) -> Option<Value> {
    let projects = projects(ctx);
    let mut homes: BTreeMap<PathBuf, Option<usize>> = BTreeMap::new();
    let mut found: Vec<(Checkout, String, Vec<&str>)> = Vec::new();
    for path in paths.take(EDITS_MAX) {
        let folder = Path::new(path).parent()?.to_path_buf();
        let at = *homes.entry(folder).or_insert_with_key(|folder| {
            let (here, seat) = registered(ctx, folder.to_str()?, &projects, false)?;
            Some(found.iter().position(|(held, _, _)| held.top == here.top).unwrap_or_else(|| {
                found.push((here, seat, Vec::new()));
                found.len() - 1
            }))
        });
        if let Some(at) = at { found[at].2.push(path); }
    }
    found.into_iter().find_map(|(here, seat, paths)| {
        let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--full-name", "--"];
        args.extend(&paths);
        let tracked = here.git(&args)?;
        let first = tracked.split('\0').find(|name| !name.is_empty())?;
        Some(json!({ "home": here.top, "seat": seat, "lane": null, "path": format!("{}/{first}", here.top) }))
    })
}

fn read_shared_tracked(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let ask = args.as_object().ok_or("shared.tracked wants {paths}")?;
    let paths = ask.get("paths").and_then(Value::as_array).ok_or("shared.tracked wants {paths}")?;
    Ok(tracked_in_shared(ctx, paths.iter().filter_map(Value::as_str)).unwrap_or(Value::Null))
}

fn tracked_in_shared<'a>(ctx: &LiveFactContext, paths: impl Iterator<Item = &'a str>) -> Option<Value> {
    let rail = setting(ctx, "judge.rail_profile").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
    let opted: Vec<String> = setting(ctx, "work.shared_checkout_projects")
        .unwrap_or_default()
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    let mut dirs: BTreeMap<PathBuf, Option<usize>> = BTreeMap::new();
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    for raw in paths.take(EDITS_MAX) {
        if !raw.starts_with('/') { continue; }
        let real = realpath(raw).unwrap_or_else(|_| raw.to_owned());
        let mut dir = PathBuf::from(&real);
        while !dir.is_dir() {
            if !dir.pop() { break; }
        }
        if !dir.is_dir() { continue; }
        let at = *dirs.entry(dir).or_insert_with_key(|dir| {
            let top = shared_top_of(ctx, dir.to_str()?, &rail)?;
            if shared_opted_in(ctx, &top, &opted) { return None; }
            Some(found.iter().position(|(held, _)| *held == top).unwrap_or_else(|| {
                found.push((top, Vec::new()));
                found.len() - 1
            }))
        });
        let Some(at) = at else { continue };
        let top = &found[at].0;
        let exclude = realpath(&format!("{top}/.git/info/exclude")).unwrap_or_else(|_| format!("{top}/.git/info/exclude"));
        if real == exclude { continue; }
        let rel = if real == *top {
            ".".to_owned()
        } else if let Some(rest) = real.strip_prefix(&format!("{top}/")) {
            if rest.is_empty() { ".".to_owned() } else { rest.to_owned() }
        } else {
            continue;
        };
        if !found[at].1.contains(&rel) {
            found[at].1.push(rel);
        }
    }
    found.into_iter().find_map(|(top, rels)| {
        if rels.is_empty() { return None; }
        let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--full-name", "--"];
        args.extend(rels.iter().map(String::as_str));
        let tracked = run_git_bounded(&top, &args, GIT_S).filter(|(code, _)| *code == 0).map(|(_, out)| out)?;
        let first = tracked.split('\0').find(|name| !name.is_empty())?;
        Some(json!({ "top": top, "path": format!("{top}/{first}") }))
    })
}

fn home_of(ctx: &LiveFactContext, path: &str, act: &str, word: &str, verb: &str) -> Option<Value> {
    let (here, seat) = registered(ctx, path, &projects(ctx), act == "door")?;
    let mut lane = Value::Null;
    match act {
        "attach" | "create" => {
            let branch = if act == "create" { word.to_owned() } else { here.branch_of(word, path, verb)? };
            let own = HOME_BRANCH_TEMPLATE
                .replace("{seat}", &seat).replace("{repo}", here.names.first()?);
            if branch.is_empty() || branch == own || here.trunk().is_some_and(|t| t.branch() == branch) { return None; }
            lane = json!(branch);
        }
        "door" => {
            let trunk = here.trunk()?;
            if word != trunk.short() || here.head().as_deref() == Some(trunk.branch()) { return None; }
        }
        _ => return None,
    }
    Some(json!({ "home": here.top, "seat": seat, "lane": lane, "path": null }))
}

/// lane.behind path: a lane's linked worktree that lacks more trunk commits than its project allows, by the trunk as
/// last fetched; null within the limit, off a lane, mid-merge, or while the lane waits at the land door.
fn read_lane_behind(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    Ok(behind_of(ctx, args.as_str().ok_or("lane.behind wants a path")?).unwrap_or(Value::Null))
}

/// lane.lease_record path: the holder and the end `fab work claim` last wrote for the lane checked out there. The lease
/// book drops a grant that has ended; this record stays. It proves no lease: a refusal's words read it, no verdict does.
fn read_lane_lease_record(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    Ok(lease_record_of(ctx, args.as_str().ok_or("lane.lease_record wants a path")?).unwrap_or(Value::Null))
}

/// lane.own {seat, path}: whether `path`, by its real folder, stands in a linked worktree that is this seat's: the one its
/// record names as its home, or one whose lane it holds. The shared checkout is nobody's own. Read by no rule file, only by
/// the check on a turn that was called for from outside (crate::outside_turn).
fn read_lane_own(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let word = |key: &str| args.get(key).and_then(Value::as_str).ok_or("lane.own wants {seat, path}");
    let (seat, path) = (word("seat")?, word("path")?);
    let own = (|| {
        // What is not there yet stands in the nearest folder that is.
        let there = Path::new(path).ancestors().find(|p| fs::metadata(p).is_ok())?;
        let real = realpath(there.to_str()?).ok()?;
        let here = Checkout::at(ctx, &real).filter(|c| c.linked)?;
        // Its git pointer, or the whole folder: git's own to take away.
        if real == here.top && there == Path::new(path) || real == format!("{}/.git", here.top) { return None; }
        if seat_at(ctx, &here.top).is_some_and(|s| s.eq_ignore_ascii_case(seat)) { return Some(()); }
        let common = git_common_dir(here.gitdir.to_str()?);
        let (holder, _) = branch_lease(Some(ctx), &common, &here.head()?)?;
        holder.eq_ignore_ascii_case(seat).then_some(())
    })();
    Ok(Value::Bool(own.is_some()))
}

/// project.own {seat, path, rev}: for a `path` in the very checkout this seat's record names as its home, by its real folder:
/// {top, file: its place there, kind: what HEAD holds of it, blob, tree or null}. With `rev` instead of file and kind the
/// commit that names: "branch" when a branch or HEAD holds it, "loose" when none does (a stash is one), null when there is none.
/// null for every other folder: a lane, another agent's or another project's checkout, a repository inside this one.
fn read_project_own(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let word = |key: &str| args.get(key).and_then(Value::as_str).ok_or("project.own wants {seat, path, rev}");
    let (seat, path) = (word("seat")?, word("path")?);
    let home = homes(ctx, |seats| seats.iter().find(|(s, _)| s.eq_ignore_ascii_case(seat)).and_then(|(_, (_, home))| home.clone())).flatten();
    let Some(home) = home.filter(|home| Checkout::at(ctx, path).is_some_and(|here| here.top == *home)) else { return Ok(Value::Null) };
    let Some(file) = Path::new(path).strip_prefix(&home).ok().and_then(Path::to_str) else { return Ok(Value::Null) };
    let git = |args: &[&str]| run_git_bounded(&home, args, GIT_S).ok_or("git did not answer");
    if let Some(rev) = args.get("rev").and_then(Value::as_str) {
        let (found, commit) = git(&["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{rev}^{{commit}}")])?;
        let commit = match (found, commit.trim()) {
            (0, commit) if !commit.is_empty() => commit,
            (1, _) => return Ok(json!({ "top": home, "commit": null })),
            _ => return Err(format!("git cannot tell what {rev} is")),
        };
        let held = git(&["merge-base", "--is-ancestor", commit, "HEAD"])?.0 == 0
            || matches!(git(&["for-each-ref", "--count=1", "--format=%(refname)", "--contains", commit, "refs/heads", "refs/remotes"])?, (0, refs) if !refs.trim().is_empty());
        return Ok(json!({ "top": home, "commit": if held { "branch" } else { "loose" } }));
    }
    let (found, kind) = git(&["cat-file", "-t", &format!("HEAD:{file}")])?;
    Ok(json!({ "top": home, "file": file, "kind": (found == 0).then(|| kind.trim().to_owned()) }))
}

/// copy.old paths: each old copy one of `paths` stands in, once, by its real folder ([`oldcopy::Known`]). `today` is the
/// checkout this release serves. Stats and one small read, no git: file reads wait on this. The folders found in no
/// marked tree are remembered, up to CLEAN_MAX of them.
fn read_old_copies(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    const CLEAN_MAX: usize = 4096;
    static CLEAN: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    let paths = args.get("paths").and_then(Value::as_array).ok_or("copy.old wants {paths}")?;
    let get = |key: &str| setting(ctx, key);
    let known = oldcopy::Known::read(&get);
    let mut held = CLEAN.lock().unwrap_or_else(|e| e.into_inner());
    if held.len() > CLEAN_MAX { held.clear(); }
    let mut found: Vec<oldcopy::OldCopy> = Vec::new();
    for path in paths.iter().filter_map(Value::as_str) {
        let Some(copy) = realpath(path).ok().and_then(|real| known.at(Path::new(&real), &mut held)) else { continue };
        if !found.iter().any(|f| f.root == copy.root) { found.push(copy); }
    }
    drop(held);
    let today = if found.is_empty() { None } else { oldcopy::measured_repo(&get, super::state_claim::running_release_root().as_deref()) };
    let copies: Vec<Value> = found.iter().map(|c| json!({ "root": c.root.to_str(), "legacy": c.legacy, "date": c.date })).collect();
    Ok(json!({ "copies": copies, "today": today }))
}

fn lease_record_of(ctx: &LiveFactContext, path: &str) -> Option<Value> {
    let here = Checkout::at(ctx, path).filter(|c| path.starts_with('/') && c.linked)?;
    let (branch, common) = (here.head()?, git_common_dir(here.gitdir.to_str()?));
    let (holder, ends) = branch_lease(Some(ctx), &common, &branch)?;
    let ends_at = ends.as_deref().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(fleetd_infra::time::UtcTimestamp::as_unix_f64);
    let repo = Path::new(&common).parent()?.to_str()?;
    Some(json!({ "lane": branch.strip_prefix("lane/")?, "repo": repo, "holder": holder, "ends": ends_at.and(ends), "ends_at": ends_at }))
}

fn limit_for(limits: &Map<String, Value>, names: &[String]) -> u64 {
    names.iter().find_map(|n| limits.get(n)).or_else(|| limits.get("*")).and_then(Value::as_u64).unwrap_or(0)
}

fn behind_of(ctx: &LiveFactContext, path: &str) -> Option<Value> {
    let limits = setting(ctx, BEHIND_KEY)?;
    let limits = limits.as_object()?;
    if !path.starts_with('/') || limits.values().all(|v| v.as_u64().unwrap_or(0) == 0) { return None; }
    let here = Checkout::at(ctx, path).filter(|c| c.linked)?;
    let limit = limit_for(limits, &here.names);
    if limit == 0 || here.in_flight() { return None; }
    let (lane, trunk) = (here.head()?, here.trunk()?);
    if lane == trunk.branch() { return None; }
    let tip = &trunk.sha;
    let head = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(Path::new(&here.top), &format!("refs/heads/{lane}"))?;
    let behind = fleetd_infra::revlist_cache::count_one_way(Path::new(&here.top), &head, tip, || {
        here.git(&["rev-list", "--count", &format!("{head}..{tip}")]).and_then(|n| n.parse::<u64>().ok()).ok_or_else(|| "git rev-list did not answer".to_owned())
    }).ok()?;
    if behind <= limit { return None; }
    Some(json!({ "top": here.top, "lane": lane, "base": trunk.short(), "behind": behind, "limit": limit }))
}
