//! What the registered clones say of a commit or a lane: whether a tip has landed (the meld door's land line, a sealed `landed` fact) and whether a lane exists (a sealed claim on one).
//!
//! Landed needs one trunk that reaches the tip. Unlanded needs a clone that holds the tip off a trunk known current inside
//! `runnext.land_fresh_s`, and every clone to have answered. Anything else is Unknown with its reason, never Unlanded.

use crate::settings::Settings;
use fleetd_infra::fs::read_regular;
use fleetd_infra::revlist_cache::{gitdirs_no_spawn, is_ancestor, resolve_ref_sha_no_spawn};
use fleetd_infra::time::Deadline;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

const TRUNK: &str = "refs/remotes/origin/main";
/// The shipped defaults and bounds of the run-next keys (fleetd-store shipped_fleet.json): (key, default, min, max).
const FRESH_S: (&str, i64, i64, i64) = ("runnext.land_fresh_s", 900, 30, 86_400);
/// Budget of the whole ancestry answer across every clone: a meld call waits on it.
const GIT_TIMEOUT_S: u64 = 5;
const REFLOG_TAIL_BYTES: u64 = 16 << 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Landing {
    /// The trunk that reaches the tip, as `REPO REF`.
    Landed(String),
    Unlanded,
    Unknown(String),
}

/// Why one clone gave no ancestry answer.
enum Miss {
    /// git answered with an error: the clone does not hold the tip.
    NotHeld,
    /// git did not run, or ran out of time.
    Silent,
}

pub fn of_tip(global_dir: &Path, settings: &Settings, tip: &str) -> Landing {
    let clones = match clones(global_dir, settings) {
        Ok(clones) => clones,
        Err(why) => return Landing::Unknown(why),
    };
    let git_s = GIT_TIMEOUT_S;
    let Some(deadline) = Deadline::after(Duration::from_secs(git_s)) else {
        return Landing::Unknown("git timeout is out of range".into());
    };
    let fresh_s = bounded(settings, FRESH_S);
    let (mut off_trunk, mut stale, mut silent) = (false, Vec::new(), Vec::new());
    for (repo, trunk) in &clones {
        let name = repo.display();
        // A clone with no such ref tracks no trunk, so it can say nothing of a land.
        let Some(head) = resolve_ref_sha_no_spawn(repo, trunk) else { continue };
        let reached = is_ancestor(repo, tip, &head, || {
            let left = deadline.remaining();
            if left.is_zero() {
                return Err(Miss::Silent);
            }
            match crate::gitread::git_within(&repo.to_string_lossy(), &["merge-base", "--is-ancestor", tip, &head], left).0 {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                Some(_) => Err(Miss::NotHeld),
                None => Err(Miss::Silent),
            }
        });
        match reached {
            Ok(true) => return Landing::Landed(format!("{name} {trunk}")),
            Ok(false) if current_at(repo, trunk, &head).is_some_and(|at| crate::readop::now_epoch() - at <= fresh_s) => off_trunk = true,
            Ok(false) => stale.push(name.to_string()),
            Err(Miss::NotHeld) => {}
            Err(Miss::Silent) => silent.push(name.to_string()),
        }
    }
    if !silent.is_empty() {
        return Landing::Unknown(format!("git did not answer within {git_s}s in {}", silent.join(", ")));
    }
    if off_trunk {
        return Landing::Unlanded;
    }
    if !stale.is_empty() {
        return Landing::Unknown(format!("not on the trunk last fetched in {}, more than {fresh_s}s ago", stale.join(", ")));
    }
    Landing::Unknown(format!("none of the {} clones asked holds the tip and a trunk", clones.len()))
}

/// The whole message of commit `sha`, from whichever of the clones holds it, by one git process.
pub(crate) fn message_of(global_dir: &Path, settings: &Settings, sha: &str) -> Option<String> {
    let clones = clones(global_dir, settings).ok()?;
    let (first, rest) = clones.split_first()?;
    let objects: Vec<String> = rest.iter().filter_map(|(repo, _)| gitdirs_no_spawn(repo))
        .map(|(_, common)| common.join("objects").to_string_lossy().into_owned())
        .collect();
    let commit = format!("{sha}^{{commit}}");
    let (rc, out) = crate::gitread::git_across(&first.0.to_string_lossy(), &objects.join(":"), &["show", "-s", "--format=%B", &commit, "--"]);
    (rc == Some(0)).then(|| String::from_utf8_lossy(&out).into_owned())
}

/// Whether a registered clone holds the branch `lane/NAME`. Err names the clones whose refs do not read, so a lane is never
/// said to be absent from a clone nobody could read. No git process: the ref files answer.
pub fn holds_lane(global_dir: &Path, settings: &Settings, name: &str) -> Result<bool, String> {
    let branch = format!("refs/heads/lane/{name}");
    let mut unread = Vec::new();
    for (repo, _) in clones(global_dir, settings)? {
        if resolve_ref_sha_no_spawn(&repo, &branch).is_some() {
            return Ok(true);
        }
        if resolve_ref_sha_no_spawn(&repo, "HEAD").is_none() {
            unread.push(repo.display().to_string());
        }
    }
    if unread.is_empty() { Ok(false) } else { Err(format!("no ref reads in {}", unread.join(", "))) }
}

fn bounded(settings: &Settings, (key, default, min, max): (&str, i64, i64, i64)) -> i64 {
    settings.foreign(key).as_ref().and_then(Value::as_i64).filter(|n| (min..=max).contains(n)).unwrap_or(default)
}

fn words(settings: &Settings, key: &str) -> Vec<String> {
    settings.words(key)
}

/// The clones to ask, each with the trunk it tracks: `runnext.land_repos` (`ABS_REPO[#REF]`) when set, else every registered
/// git project whose status `runnext.land_repo_statuses` names.
fn clones(global_dir: &Path, settings: &Settings) -> Result<Vec<(PathBuf, String)>, String> {
    let named = words(settings, "runnext.land_repos");
    if !named.is_empty() {
        return Ok(named.iter().map(|w| match w.split_once('#') {
            Some((repo, trunk)) if !trunk.is_empty() => (repo.into(), trunk.to_owned()),
            Some((repo, _)) => (repo.into(), TRUNK.to_owned()),
            None => (w.into(), TRUNK.to_owned()),
        }).collect());
    }
    let projects = crate::owner_cards::registered_projects(global_dir).ok_or("the project registry did not read")?;
    let mut statuses = words(settings, "runnext.land_repo_statuses");
    if statuses.is_empty() {
        statuses.push("active".into());
    }
    let text = |rec: &Value, key: &str| rec.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
    let mut seen = BTreeSet::new();
    let clones: Vec<(PathBuf, String)> = projects.values()
        .filter(|rec| text(rec, "kind") == "git" && statuses.contains(&text(rec, "status")))
        .map(|rec| PathBuf::from(text(rec, "path")))
        .filter(|path| path.is_absolute() && path.join(".git").exists())
        .filter_map(|path| {
            let (_, common) = gitdirs_no_spawn(&path)?;
            let trunk = tracked_trunk(&common);
            seen.insert(common).then_some((path, trunk))
        })
        .collect();
    if clones.is_empty() { Err("no registered project has a git clone here".into()) } else { Ok(clones) }
}

/// What `refs/remotes/origin/HEAD` names, else origin's main.
fn tracked_trunk(common: &Path) -> String {
    read_regular(&common.join("refs/remotes/origin/HEAD")).ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.trim().strip_prefix("ref:").map(|r| r.trim().to_owned()))
        .unwrap_or_else(|| TRUNK.to_owned())
}

/// The latest time `trunk` is known to have stood at `head` on its remote: its last move (the reflog's newest line), or a
/// fetch since that brought the same commit for that branch. A fetch of another branch, or one that failed (git empties
/// FETCH_HEAD first), proves nothing of the trunk.
fn current_at(repo: &Path, trunk: &str, head: &str) -> Option<i64> {
    let (gitdir, common) = gitdirs_no_spawn(repo)?;
    let moved = fleetd_infra::filecache::read_tail(&common.join("logs").join(trunk), REFLOG_TAIL_BYTES).ok().and_then(|(tail, _)| {
        let tail = String::from_utf8_lossy(&tail).into_owned();
        let line = tail.lines().next_back()?.split('\t').next()?;
        (line.split(' ').nth(1) == Some(head)).then(|| line.rsplit(' ').nth(1)?.parse::<i64>().ok())?
    });
    let branch = trunk.strip_prefix("refs/remotes/").and_then(|r| r.split_once('/')).map_or(trunk, |(_, b)| b);
    let named = format!("branch '{branch}' of ");
    let fetched = BTreeSet::from([gitdir, common]).into_iter().filter_map(|dir| {
        let path = dir.join("FETCH_HEAD");
        let at = std::fs::metadata(&path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        let text = String::from_utf8_lossy(&read_regular(&path).ok()?).into_owned();
        text.lines().any(|l| l.starts_with(head) && l.contains(&named)).then(|| i64::try_from(at).ok())?
    });
    fetched.chain(moved).max()
}
