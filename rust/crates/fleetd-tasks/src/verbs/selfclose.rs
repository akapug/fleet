
use super::close::{ready_command, reverted};
use super::{s, Row};
use crate::{
    commitproof,
    duetruth,
    git::{Git, How},
    resident::liveseen,
    vcs::SELECTION_ENV,
};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

fn ancestor_result(git: &Git, repo: &Path, sha: &str, tip: &str) -> Result<bool, String> {
    fleetd_infra::revlist_cache::is_ancestor(repo, sha, tip, || {
        let ran = git.call(repo, &["merge-base", "--is-ancestor", sha, tip], How { unset: &SELECTION_ENV, ..How::default() });
        match ran.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(if ran.err.trim().is_empty() { format!("git exited {}", ran.code) } else { ran.err.trim().to_owned() }),
        }
    })
}

fn ancestor(git: &Git, repo: &Path, sha: &str, tip: &str) -> bool {
    ancestor_result(git, repo, sha, tip).unwrap_or(false)
}

fn row_created(row: &Row) -> Option<f64> {
    [row.get("created"), row.get("created_at"), row.get("ts")]
        .into_iter()
        .flatten()
        .find_map(|at| at.as_f64().or_else(|| crate::clock::parse_stamp(at.as_str()?)))
        .filter(|t| t.is_finite() && *t > 0.0)
}

fn commit_time(git: &Git, repo: &Path, sha: &str) -> Option<f64> {
    let ran = git.run(repo, &["show", "-s", "--format=%ct", sha]);
    ran.ok()
        .then(|| ran.out.trim().parse::<f64>().ok())
        .flatten()
        .filter(|t| t.is_finite() && *t > 0.0)
}

fn mtime_secs(path: &Path, follow_symlinks: bool) -> Option<f64> {
    let meta = if follow_symlinks { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) }.ok()?;
    meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

/// When the first release kept in the estate that holds every one of `shas` was laid down, epoch seconds. A release the
/// estate has since collected reads as a later one: the door then asks for a newer SEEN, never takes an older one.
/// When `estate/live` points to a release, take `max(release_dir_mtime, live_symlink_mtime)` so a pre-staged release
/// directory cannot predate the actual live flip.
fn went_live(git: &Git, repo: &Path, estate: &Path, shas: &[String], live: &str) -> Option<f64> {
    let live_link_at = mtime_secs(&estate.join("live"), false);
    let mut releases: Vec<(f64, String)> = std::fs::read_dir(estate.join("releases"))
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let mut at = e.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
            if name == live {
                if let Some(link_at) = live_link_at {
                    at = at.max(link_at);
                }
            }
            fleetd_seats::record::is_release_commit(&name).then_some((at, name))
        })
        .collect();
    releases.sort_by(|a, b| a.0.total_cmp(&b.0));
    releases
        .into_iter()
        .find(|(_, release)| (release == live || ancestor(git, repo, release, live)) && shas.iter().all(|sha| ancestor(git, repo, sha, release)))
        .map(|(at, _)| at)
}

pub(super) struct Call<'a> {
    pub root: &'a Path,
    pub chat_dir: PathBuf,
    pub row: &'a Row,
    pub git_timeout: std::time::Duration,
    /// The commits the call cites; empty: the row's own measured commit is asked.
    pub cited: Vec<String>,
    pub repo: Option<&'a str>,
    pub cause: Option<&'a str>,
    pub project: Option<&'a str>,
    pub union_fab_home: &'a str,
}

fn resolve_repo(call: &Call<'_>, own_repo: Option<&str>, git: &Git, live: &str) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(r) = own_repo.filter(|r| !r.is_empty()) {
        candidates.push(PathBuf::from(r));
    }
    if let Some(r) = call.repo.filter(|r| !r.is_empty()) {
        candidates.push(PathBuf::from(r));
    }
    if let Some(project) = call.project {
        candidates.extend(commitproof::project_checkouts(call.root, project, call.union_fab_home));
    }
    let spec = format!("{live}^{{commit}}");
    candidates.into_iter().find(|dir| git.run(dir, &["cat-file", "-e", &spec]).ok())
}

/// `None`: this door does not judge the call, because no checkout or live release here can be compared (another
/// project's commit is in no version of this estate). `Some(Ok)`: the whole proof, written on the close for the
/// reader that comes after. `Some(Err)`: the refusal.
pub(super) fn judge(call: &Call<'_>) -> Option<Result<Value, String>> {
    let id = s(call.row, "id");
    let own = crate::finished::trunk_commit(call.row);
    let own_reverted = call.row.get("observed").and_then(Value::as_object).is_some_and(|o| {
        reverted(
            o.get("rank").and_then(Value::as_str).unwrap_or(""),
            o.get("evidence").and_then(Value::as_str).unwrap_or(""),
        )
    });
    let live = fleetd_seats::duty::live_release_commit(call.root)?;
    let estate = fleetd_seats::duty::live_estate_root(call.root)?;
    let git = Git { timeout: call.git_timeout };
    let repo = resolve_repo(call, own.map(|(r, _)| r), &git, &live)?;
    let chat_tokens = commitproof::chat_row_tokens(&call.chat_dir, &call.cited);
    let mut shas: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for tok in call.cited.iter().filter(|tok| !chat_tokens.contains(*tok)) {
        match commitproof::resolve(&repo, tok, &git) {
            Ok(full) => {
                if !shas.contains(&full) {
                    shas.push(full);
                }
            }
            Err(_) => {
                missing.push(format!(
                    "a valid commit in this repository (`{tok}` is not a commit here; if it is a chat message id, cite it as `chat:{tok}`)"
                ));
            }
        }
    }
    if own_reverted {
        if let Some((_, rev_sha)) = own {
            let rev_full = commitproof::resolve(&repo, rev_sha, &git).ok();
            let cites_revert = shas.iter().any(|sha| {
                rev_full.as_deref() == Some(sha.as_str()) || rev_sha.starts_with(sha.as_str()) || sha == rev_sha
            });
            if cites_revert {
                missing.push(format!("a cure commit ({} is a revert)", &rev_sha[..10.min(rev_sha.len())]));
            }
        }
    } else if let Some((_, own_sha)) = own {
        // The row's own observed trunk_commit MUST be in this live-release repo and live: citing an older live
        // commit cannot override an un-live fix, and an extra-repo commit belongs to no version of this estate.
        let own_full = commitproof::resolve(&repo, own_sha, &git).ok()?;
        if !shas.contains(&own_full) {
            shas.push(own_full);
        }
    }
    let mut waits: Option<String> = None;
    let mut since = None;
    if shas.is_empty() {
        if missing.is_empty() {
            missing.push("a commit of this row (none is cited and the row records none)".into());
        }
    } else {
        let mut live_unknown = false;
        for sha in &shas {
            match ancestor_result(&git, &repo, sha, &live) {
                Ok(true) => {}
                Ok(false) => {
                    if waits.is_none() {
                        waits = Some(sha.clone());
                    }
                }
                Err(why) => {
                    live_unknown = true;
                    let short: String = sha.chars().take(10).collect();
                    missing.push(format!("whether {short} is in the live version is UNKNOWN ({why})"));
                }
            }
        }
        if waits.is_none() && !live_unknown {
            match row_created(call.row) {
                None => missing.push("whether the commit is newer than the row is UNKNOWN (the row carries no creation time)".into()),
                Some(created) => {
                    let floor = created.floor();
                    for sha in &shas {
                        let short: String = sha.chars().take(10).collect();
                        match commit_time(&git, &repo, sha) {
                            Some(ts) if ts >= floor => {}
                            Some(_) => missing.push(format!("a commit newer than the row ({short} predates {id})")),
                            None => missing.push(format!("whether {short} is newer than the row is UNKNOWN")),
                        }
                    }
                }
            }
            since = went_live(&git, &repo, &estate, &shas, &live);
            if since.is_none() {
                missing.push("when the commit went live is UNKNOWN (no release in the estate reads as holding it)".into());
            }
        }
    }
    // A row opened again owes a SEEN newer than the close that was wrong.
    let closed_at = call.row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    let seen = since.and_then(|at| liveseen::seen_since(call.row, at.max(closed_at)));
    if since.is_some() && seen.is_none() {
        missing.push("a SEEN with what you typed and what came back, written since that version went live".into());
    }
    let cause_owed = duetruth::owes_cause(call.row, crate::clock::now()) && !call.cause.is_some_and(duetruth::cause_ok);
    if cause_owed {
        missing.push(format!("--cause, one of {} (it closes late)", duetruth::CAUSES.join(", ")));
    }
    if waits.is_none() && missing.is_empty() {
        let (seen_by, seen_at) = seen?;
        return Some(Ok(json!({"sha": shas[0], "shas": shas, "live": live, "seen_by": seen_by, "seen_at": seen_at})));
    }
    let close = ready_command(&Map::from_iter([("id".to_owned(), json!(id))]), shas.first().map(String::as_str), cause_owed.then_some("--cause WORD"));
    let look = format!(
        "fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'"
    );
    Some(Err(match waits {
        Some(unlive) => {
            let sha: String = unlive.chars().take(10).collect();
            let also = if missing.is_empty() { String::new() } else { format!(" Also missing: {}.", missing.join("; ")) };
            let state = if ancestor(&git, &repo, &unlive, "refs/heads/main") || ancestor(&git, &repo, &unlive, "refs/remotes/origin/main") {
                format!("{id} landed, look owed: {sha} is on main and not yet in the live version")
            } else {
                format!("{id} is not closed: {sha} is not in the live version")
            };
            format!("{state}. Nobody is asked.{also} When it is live, try it, then: {look} and then: {close}")
        }
        None => {
            let first = if seen.is_none() && since.is_some() { format!("{look} and then: ") } else { String::new() };
            format!("{id} is not closed, missing: {}. {first}{close}", missing.join("; "))
        }
    }))
}
