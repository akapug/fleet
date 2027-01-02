
use super::close::{ready_command, reverted, SEEN_BLANK};
use super::{s, Row};
use crate::{
    commitproof,
    git::{Git, How},
    resident::liveseen,
    vcs::SELECTION_ENV,
};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

fn own_is_row(repo: &Path, sha: &str, git: &Git, row: &Map<String, Value>, id: &str) -> bool {
    let mut lanes = lane_names_of(row);
    // A lane the row does not record is still its own when the claim bound it (branch.<lane>.fabTask).
    if let Some((_, common)) = crate::vcs::common_of(repo) {
        lanes.extend(crate::paused::lane_bindings(&common).iter().filter(|(_, task)| task == id).map(|(lane, _)| lane.clone()));
    }
    let mut is_row = commitproof::commit_is_row(repo, sha, git, id, &lanes);
    if is_row.is_none() {
        is_row = commitproof::subject_names_another_row(repo, sha, git, id).map(|named_another| !named_another);
    }
    // A message that did not read is judged: left out, an older live commit could close over this row's un-live fix.
    is_row.unwrap_or(true)
}

fn is_program(path: &str, row: &Row) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    let test = name.contains(".test.") || name.ends_with("_test.go") || path.split('/').any(|part| part == "tests");
    let named = row.get("refs").and_then(Value::as_array).is_some_and(|refs| refs.iter().any(|r| r.as_str() == Some(path)));
    !(matches!(ext, "md" | "markdown" | "txt" | "rst" | "adoc" | "csv")
        || test
        || (named && matches!(ext, "toml" | "json" | "yaml" | "yml")))
}

/// The commits `row` records (its measured trunk commit and its close's) and the checkouts that may hold them.
fn recorded_commits(repos: &[PathBuf], row: &Row) -> (Vec<String>, Vec<PathBuf>) {
    let own = crate::finished::trunk_commit(row);
    let closed = row.get("closed");
    let mut recorded: Vec<String> = own.iter().map(|(_, sha)| (*sha).to_owned()).collect();
    recorded.extend(closed.and_then(|c| c.get("why")).and_then(Value::as_str).map(hexes).unwrap_or_default());
    recorded.extend(closed.and_then(|c| c.pointer("/self_close/shas")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
    let repos = own.iter().filter(|(r, _)| !r.is_empty()).map(|(r, _)| PathBuf::from(r)).chain(repos.iter().cloned()).collect();
    (recorded, repos)
}

fn hexes(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| liveseen::is_bare_hex_sha(w)).map(str::to_owned).collect()
}

pub(super) fn close_is_the_change(root: &Path, git: &Git, repos: &[PathBuf], row: &Row, note: &str) -> bool {
    const CLOSE_CODE: [&str; 3] = ["verbs/close.rs", "verbs/selfclose.rs", "close_proposal.rs"];
    let (mut recorded, repos) = recorded_commits(repos, row);
    if recorded.is_empty() {
        recorded = hexes(note.split("SEEN").next().unwrap_or_default());
    }
    repos.iter().any(|repo| {
        recorded.iter().filter_map(|t| commitproof::resolve(repo, t, git).ok()).any(|sha| {
            on_main(git, root, repo, &sha)
                && commitproof::touched_files(repo, &sha, true, git).is_ok_and(|files| {
                    files.iter().any(|f| CLOSE_CODE.iter().any(|code| f.ends_with(&format!("fleetd-tasks/src/{code}"))))
                })
        })
    })
}

pub(super) fn file_look(root: &Path, git: &Git, repos: &[PathBuf], row: &Row, note: &str) -> Option<Vec<String>> {
    let (recorded, repos) = recorded_commits(repos, row);
    repos.iter().find_map(|repo| {
        let resolve = |tokens: &[String]| -> Vec<String> { tokens.iter().filter_map(|t| commitproof::resolve(repo, t, git).ok()).collect() };
        let mut shas = resolve(&recorded);
        if shas.is_empty() {
            return None;
        }
        shas.extend(resolve(&hexes(note)));
        shas.sort();
        shas.dedup();
        if !shas.iter().any(|sha| on_main(git, root, repo, sha)) {
            return None;
        }
        let mut names = Vec::new();
        for sha in &shas {
            let files = commitproof::touched_files(repo, sha, true, git).ok()?;
            if files.iter().any(|path| is_program(path, row)) {
                return None;
            }
            names.push(sha.chars().take(7).collect());
            names.extend(files);
        }
        Some(names)
    })
}

/// The lane names the row records: its `lane` field and its `lane/<name>` refs.
fn lane_names_of(row: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(lane) = row.get("lane").and_then(Value::as_str) {
        out.push(lane.to_owned());
    }
    if let Some(refs) = row.get("refs").and_then(Value::as_array) {
        for raw in refs.iter().filter_map(Value::as_str) {
            if let Some(lane) = raw.strip_prefix("lane/") {
                if !out.iter().any(|l| l == lane) {
                    out.push(lane.to_owned());
                }
            }
        }
    }
    out
}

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

/// Whether `sha` was made no earlier than the row; None when git cannot say.
fn newer_than(git: &Git, repo: &Path, sha: &str, created: f64) -> Option<bool> {
    liveseen::commit_time(git, repo, sha).map(|at| at >= created.floor())
}

pub(crate) fn unfit(root: &Path, row: &Row, repo_flag: Option<&str>, shas: &[&str]) -> Option<String> {
    let git = Git { timeout: crate::settings::Settings::load(root).ok()?.git_timeout };
    let vals = crate::resident::values_arc(root);
    let project = crate::custodyserve::project_key(root, super::tagged_project(row));
    let call = Call {
        root,
        chat_dir: PathBuf::new(),
        row,
        git_timeout: git.timeout,
        cited: Vec::new(),
        repo: repo_flag,
        project: project.as_deref(),
        union_fab_home: vals.get("tasks.union_fab_home").and_then(Value::as_str).unwrap_or(""),
        inline_seen: None,
        allow_not_seen_event: false,
    };
    let candidates = repo_candidates(&call, crate::finished::trunk_commit(row).map(|(repo, _)| repo));
    let id = s(row, "id");
    shas.iter().find_map(|sha| {
        let repo = candidates.iter().find(|dir| commit_exists(&git, dir, sha))?;
        let short: String = sha.chars().take(10).collect();
        if !own_is_row(repo, sha, &git, row, id) && commitproof::subject_names_another_row(repo, sha, &git, id) == Some(true) {
            return Some(format!("{short} names only another row"));
        }
        (newer_than(&git, repo, sha, row_created(row)?) == Some(false)).then(|| format!("{short} predates {id}"))
    })
}

/// What every answer says in place of a commit that [`unfit`] refused.
pub(crate) const NO_COMMIT: &str = "no commit of this row found";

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
    pub project: Option<&'a str>,
    pub union_fab_home: &'a str,
    pub inline_seen: Option<(&'a str, &'a str)>,
    pub allow_not_seen_event: bool,
}

fn repo_candidates(call: &Call<'_>, own_repo: Option<&str>) -> Vec<PathBuf> {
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
    candidates
}

fn commit_exists(git: &Git, repo: &Path, sha: &str) -> bool {
    let check = || {
        let spec = format!("{sha}^{{commit}}");
        git.run(repo, &["cat-file", "-e", &spec]).ok()
    };
    if crate::git::has_git_bin_override() {
        return check();
    }
    fleetd_infra::revlist_cache::commit_exists(repo, sha, check)
}

pub(super) struct Elsewhere {
    pub sha: String,
    pub project: String,
    /// When the commit was made in that checkout, epoch seconds: the landing a SEEN must be younger than.
    pub landed_at: f64,
}

/// One checkout a cited commit may stand in beside the live-release one: the folder, the trunk branch its `<repo>@<branch>`
/// spec names (None: the checkout's own answer, [`on_main`]), and the registered project that owns it (None: `--repo` named
/// a folder no project registers, which [`landed_elsewhere`] refuses rather than reads).
struct Candidate {
    dir: PathBuf,
    branch: Option<String>,
    project: Option<String>,
}

fn candidates(call: &Call<'_>) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    if let Some(named) = call.repo.filter(|r| !r.is_empty()) {
        out.push(Candidate { dir: PathBuf::from(named), branch: None, project: crate::custodyserve::project_key(call.root, Some(named)) });
    }
    if let Some(project) = call.project {
        for (dir, branch) in commitproof::project_extra_repos(call.root, project, call.union_fab_home) {
            out.push(Candidate { dir, branch: Some(branch), project: Some(project.to_owned()) });
        }
    }
    out
}

/// Whether two paths are one checkout: the same real path, or the same git common dir (a lane worktree of the other).
fn same_checkout(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (crate::vcs::common_of(a), crate::vcs::common_of(b)) {
        (Some((_, ca)), Some((_, cb))) => ca == cb,
        _ => false,
    }
}

fn landed_elsewhere(call: &Call<'_>, git: &Git, tok: &str, skip: &Path) -> Result<Option<Elsewhere>, String> {
    let live_project = crate::custodyserve::project_key(call.root, skip.to_str());
    let mut off_main: Option<(Candidate, String)> = None;
    for cand in candidates(call) {
        if same_checkout(&cand.dir, skip) {
            continue;
        }
        if cand.branch.is_none() && live_project.is_some() && cand.project.as_deref() == live_project.as_deref() {
            continue;
        }
        let Ok(full) = commitproof::resolve(&cand.dir, tok, git) else { continue };
        let on_main = match cand.branch.as_deref() {
            Some(branch) => {
                ancestor(git, &cand.dir, &full, &format!("refs/heads/{branch}"))
                    || ancestor(git, &cand.dir, &full, &format!("refs/remotes/origin/{branch}"))
            }
            None => on_main(git, call.root, &cand.dir, &full),
        };
        if !on_main {
            if off_main.is_none() {
                off_main = Some((cand, full));
            }
            continue;
        }
        let Some(project) = cand.project else {
            return Err(format!("`{tok}` stands in {} which no registered project owns", cand.dir.display()));
        };
        let Some(landed_at) = liveseen::commit_time(git, &cand.dir, &full) else {
            return Err(format!("whether `{tok}` is newer than the row is UNKNOWN ({} cannot read when it was made)", cand.dir.display()));
        };
        return Ok(Some(Elsewhere { sha: full, project, landed_at }));
    }
    // A folder that is no registered project is refused (the row's KEEP), by name, never read past.
    if let Some((cand, full)) = off_main {
        let where_in = cand.project.map_or_else(|| format!("{}", cand.dir.display()), |p| format!("{} ({p})", cand.dir.display()));
        let short: String = full.chars().take(10).collect();
        return Err(format!("`{tok}` ({short}) is on no main of {where_in}: a commit of another project closes on that project's main"));
    }
    Ok(None)
}

fn named_elsewhere(call: &Call<'_>, own_repo: Option<&str>, git: &Git, live: &str) -> bool {
    let Some(named) = call.repo.filter(|r| !r.is_empty()).map(Path::new) else { return false };
    let chat = commitproof::chat_row_tokens(&call.chat_dir, &call.cited);
    let mut cited = call.cited.iter().filter(|tok| !chat.contains(*tok)).peekable();
    cited.peek().is_some() && cited.all(|sha| commit_exists(git, named, sha)) && !commit_exists(git, named, live)
        && !own_repo.is_some_and(|own| commit_exists(git, Path::new(own), live))
}

fn resolve_repo(call: &Call<'_>, own_repo: Option<&str>, git: &Git, live: &str) -> Option<PathBuf> {
    if named_elsewhere(call, own_repo, git, live) {
        return None;
    }
    repo_candidates(call, own_repo).into_iter().find(|dir| commit_exists(git, dir, live))
}

pub(super) fn waits_live(root: &Path, row: &Row, repo_flag: Option<&str>, sha: &str, git_timeout: std::time::Duration) -> Option<(String, String)> {
    let live = fleetd_seats::duty::live_release_commit(root)?;
    let git = Git { timeout: git_timeout };
    let vals = crate::resident::values_arc(root);
    let project = crate::custodyserve::project_key(root, super::tagged_project(row));
    let call = Call {
        root,
        chat_dir: PathBuf::new(),
        row,
        git_timeout,
        cited: vec![sha.to_owned()],
        repo: repo_flag,
        project: project.as_deref(),
        union_fab_home: vals.get("tasks.union_fab_home").and_then(Value::as_str).unwrap_or(""),
        inline_seen: None,
        allow_not_seen_event: false,
    };
    let repo = resolve_repo(&call, crate::finished::trunk_commit(row).map(|(r, _)| r), &git, &live)?;
    match ancestor_result(&git, &repo, sha, &live) {
        Ok(false) if on_main(&git, root, &repo, sha) => Some((repo.display().to_string(), sha.to_owned())),
        _ => None,
    }
}

pub(super) struct LiveProof {
    pub shas: Vec<String>,
    pub live: String,
    pub since: f64,
    pub repo: PathBuf,
}

pub(super) fn verify_live(call: &Call<'_>) -> Result<Option<LiveProof>, String> {
    let own = crate::finished::trunk_commit(call.row);
    let live = fleetd_seats::duty::live_release_commit(call.root)
        .ok_or_else(|| "the live release is UNKNOWN (cannot verify that the commit is live)".to_owned())?;
    let estate = fleetd_seats::duty::live_estate_root(call.root)
        .ok_or_else(|| "the estate root is UNKNOWN (cannot verify when the commit went live)".to_owned())?;
    let git = Git { timeout: call.git_timeout };
    if named_elsewhere(call, own.map(|(r, _)| r), &git, &live) {
        return Ok(None);
    }
    let candidates = repo_candidates(call, own.map(|(r, _)| r));
    if let Some(repo) = candidates.iter().find(|dir| commit_exists(&git, dir, &live)) {
        return verify_live_in(call, own, &git, &live, &estate, repo.clone()).map(Some);
    }
    if candidates.iter().any(|dir| git.run(dir, &["rev-parse", "--git-dir"]).ok()) {
        return Ok(None);
    }
    Err("no readable checkout holds the live release (cannot verify that the commit is live)".to_owned())
}

/// Same live-SHA verification as [`verify_live`], returning `None` when this estate has no live release
/// or when none of the row's project checkouts hold it (another project's commit is in no version of this
/// estate, matching [`judge`]).
pub(super) fn verify_live_if_estate(call: &Call<'_>) -> Option<Result<LiveProof, String>> {
    let own = crate::finished::trunk_commit(call.row);
    let live = fleetd_seats::duty::live_release_commit(call.root)?;
    let estate = fleetd_seats::duty::live_estate_root(call.root)?;
    let git = Git { timeout: call.git_timeout };
    let repo = resolve_repo(call, own.map(|(r, _)| r), &git, &live)?;
    Some(verify_live_in(call, own, &git, &live, &estate, repo))
}

/// Fast-paths in memory first (zero git spawns or filesystem reads unless the row has both a non-reverted
/// measured trunk commit and a candidate post-close proved `SEEN:` / `"NOT SEEN because:"` comment).
pub(crate) fn live_cure_ready_to_end_at(root: &Path, row: &Row, git_timeout: std::time::Duration) -> Option<f64> {
    if !matches!(crate::record::status_word(row), Some("open" | "in_progress")) {
        return None;
    }
    crate::finished::trunk_commit(row)?;
    let own_reverted = row.get("observed").and_then(Value::as_object).is_some_and(|o| {
        reverted(
            o.get("rank").and_then(Value::as_str).unwrap_or(""),
            o.get("evidence").and_then(Value::as_str).unwrap_or(""),
        )
    });
    if own_reverted {
        return None;
    }
    let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    if liveseen::seen_since(row, closed_at).is_none() && liveseen::not_seen_event_since(row, closed_at).is_none() {
        return None;
    }
    let vals = crate::resident::values_arc(root);
    let union_fab_home = vals
        .get("tasks.union_fab_home")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let project = crate::custodyserve::project_key(root, super::tagged_project(row));
    let call = Call {
        root,
        chat_dir: PathBuf::new(),
        row,
        git_timeout,
        cited: Vec::new(),
        repo: None,
        project: project.as_deref(),
        union_fab_home: &union_fab_home,
        inline_seen: None,
        allow_not_seen_event: true,
    };
    let live_proof = verify_live_if_estate(&call)?.ok()?;
    let seen_floor = live_proof.since.max(closed_at);
    seen_since_or_inline(row, seen_floor, None)
        .map(|(_, at)| at)
        .or_else(|| liveseen::not_seen_event_since(row, seen_floor).map(|(_, at, _)| at))
}

fn verify_live_in(
    call: &Call<'_>,
    own: Option<(&str, &str)>,
    git: &Git,
    live: &str,
    estate: &Path,
    repo: PathBuf,
) -> Result<LiveProof, String> {
    let id = s(call.row, "id");
    let own_reverted = call.row.get("observed").and_then(Value::as_object).is_some_and(|o| {
        reverted(
            o.get("rank").and_then(Value::as_str).unwrap_or(""),
            o.get("evidence").and_then(Value::as_str).unwrap_or(""),
        )
    });
    let chat_tokens = commitproof::chat_row_tokens(&call.chat_dir, &call.cited);
    let mut shas: Vec<String> = Vec::new();
    let mut elsewhere: Vec<Elsewhere> = Vec::new();
    let mut own_judged: Option<String> = None;
    for tok in call.cited.iter().filter(|tok| !chat_tokens.contains(*tok)) {
        match commitproof::resolve(&repo, tok, git) {
            Ok(full) => {
                if !shas.contains(&full) {
                    shas.push(full);
                }
            }
            Err(_) => match landed_elsewhere(call, git, tok, &repo) {
                Ok(Some(hit)) => {
                    if !elsewhere.iter().any(|e| e.sha == hit.sha) {
                        elsewhere.push(hit);
                    }
                }
                Ok(None) => return Err(format!("`{tok}` is not a valid commit in this repository")),
                Err(why) => return Err(why),
            },
        }
    }
    if own_reverted {
        if let Some((_, rev_sha)) = own {
            let rev_full = commitproof::resolve(&repo, rev_sha, git).ok();
            let cites_revert = shas.iter().any(|sha| {
                rev_full.as_deref() == Some(sha.as_str()) || rev_sha.starts_with(sha.as_str()) || sha == rev_sha
            });
            if cites_revert {
                return Err(format!("{} is a revert, not a live cure commit", &rev_sha[..10.min(rev_sha.len())]));
            }
        }
    } else if let Some((_, own_sha)) = own {
        let own_full = commitproof::resolve(&repo, own_sha, git)
            .map_err(|_| format!("the row's observed commit `{own_sha}` is not in this live-release repository"))?;
        if !shas.contains(&own_full) && own_is_row(&repo, &own_full, git, call.row, id) {
            own_judged = Some(own_full.clone());
            shas.push(own_full);
        }
    }
    if shas.is_empty() && elsewhere.is_empty() {
        return Err("no commit is cited and the row records none".into());
    }
    for sha in &shas {
        let short: String = sha.chars().take(10).collect();
        match ancestor_result(git, &repo, sha, live) {
            Ok(true) => {}
            Ok(false) if on_main(git, call.root, &repo, sha) => {
                return Err(format!("{short} is on main, not live yet (live is {}). {}", &live[..10.min(live.len())], wait_way(id, sha)))
            }
            Ok(false) => return Err(not_live_word(live, &repo, sha, git, &wait_way(id, sha))),
            Err(why) => return Err(format!("whether {short} is in the live version is UNKNOWN ({why})")),
        }
    }
    let created = row_created(call.row)
        .ok_or_else(|| "whether the commit is newer than the row is UNKNOWN (the row carries no creation time)".to_owned())?;
    for sha in &shas {
        let short: String = sha.chars().take(10).collect();
        match newer_than(git, &repo, sha, created) {
            Some(true) => {}
            Some(false) => return Err(format!("{short} predates {id}: it cannot be this row's work.{}", abandon_way(call.root, call.row, id))),
            None => return Err(format!("whether {short} is newer than {id} is UNKNOWN")),
        }
    }
    for hit in &elsewhere {
        let short: String = hit.sha.chars().take(10).collect();
        if hit.landed_at < created.floor() {
            return Err(format!("{short} predates {id}: it cannot be this row's work.{}", abandon_way(call.root, call.row, id)));
        }
    }
    let estate_since = (!shas.is_empty()).then(|| went_live(git, &repo, estate, &shas, live)).flatten();
    let landed_floor = (!elsewhere.is_empty()).then(|| elsewhere.iter().map(|e| e.landed_at).fold(f64::MIN, f64::max));
    let since = match (estate_since, landed_floor) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => {
            return Err("when the commit went live is UNKNOWN (no release in the estate reads as holding it)".to_owned());
        }
    };
    let proof_shas: Vec<String> = shas
    .iter()
    .filter(|sha| Some(*sha) != own_judged.as_ref().filter(|_| !elsewhere.is_empty()))
    .cloned()
    .chain(elsewhere.iter().map(|e| e.sha.clone()))
    .collect();
    Ok(LiveProof { shas: proof_shas, live: live.to_owned(), since, repo })
}

fn on_main(git: &Git, root: &Path, repo: &Path, sha: &str) -> bool {
    let trunk = crate::resident::lanefill::trunk_name(repo, Some(root));
    ancestor(git, repo, sha, &format!("refs/heads/{trunk}")) || ancestor(git, repo, sha, &format!("refs/remotes/origin/{trunk}"))
}

fn wait_way(id: &str, sha: &str) -> String {
    format!("{NOT_LIVE_WAY}: fab task update {id} --after live:{sha} lets it wait and rings you when it is live; then close with SEEN")
}
pub(super) const NOT_LIVE_WAY: &str = "Do not close yet";

pub(super) fn stranger_not_live(why: &str) -> String {
    match why.find(NOT_LIVE_WAY) {
        Some(at) => format!(
            "{}{NOT_LIVE_WAY}: this row waits for the commit to go live by itself; you are asked again when it is live, and then once",
            &why[..at]
        ),
        None => why.to_owned(),
    }
}

fn not_live_word(live: &str, repo: &Path, sha: &str, git: &Git, tail: &str) -> String {
    let short: String = sha.chars().take(10).collect();
    let live_short: String = live.chars().take(10).collect();
    let head = format!("{short} is not in Fleet's live version ({live_short}), read from {}.", repo.display());
    if !commit_exists(git, repo, sha) {
        format!("{head} It is no commit of that repository: a commit of another repository closes with --repo /path/of/it. {tail}")
    } else {
        format!("{head} {tail}")
    }
}

pub(super) const ABANDON_WAY: &str = " Nothing landed for it? fleet step ";

pub(super) const BEFORE_SEEN: &str = "Put the work commit SHA before SEEN: in the close note. A SHA after SEEN: counts only as part of the observation.";

fn abandon_way(root: &Path, row: &Row, id: &str) -> String {
    use crate::resident::{ownerwait, values};
    let label = ownerwait::Knobs::of(&values(root)).label;
    if ownerwait::is_owner_ask(row, &label) {
        String::new()
    } else {
        format!("{ABANDON_WAY}{id} --abandon 'WHY' ends it.")
    }
}

pub(super) fn seen_since_or_inline(
    row: &Row,
    seen_floor: f64,
    inline_seen: Option<(&str, &str)>,
) -> Option<(String, f64)> {
    liveseen::seen_since(row, seen_floor).or_else(|| {
        let (by, note) = inline_seen?;
        let now = crate::clock::now();
        (now >= seen_floor && !liveseen::has_not_seen_since(row, seen_floor)).then_some(())?;
        let tail = crate::text::seen_tail(note)?;
        liveseen::is_proved_seen_comment(row, tail).then(|| (by.to_owned(), now))
    })
}

/// The git reads go through `revlist_cache` and `commitproof`'s caches, so a repeat over the same live estate spawns
/// no git; the caller reads this OUTSIDE the record's lock (`verbs.rs` `fenced`), as `file_look` is.
pub(crate) fn close_offer(t: &crate::Tasks, global: &Path, st: &crate::settings::Settings, row: &Row, by: &str, note: &str) -> Option<String> {
    if !st.seat_closes_own {
        return None;
    }
    // The writer must own the row: a peer's SEEN on somebody else's row is not an offer to close it.
    if !fleetd_seats::record::row_belongs_to(global, row, by) {
        return None;
    }
    let id = s(row, "id");
    // The door's own row-field gates (owner-ask, owner row, waits-on-owner, second-time, close scope, complete
    // criteria, and the door's restricted-wait gate), read WITHOUT the SEEN: the offer is made before the comment verb
    // records the SEEN, so the look and the live proof are asked below by `judge`, not by `self_closeable` (which needs
    // the SEEN already on the row).
    if !super::close::close_row_gates(t, global, st, row) {
        return None;
    }
    let chat_dir = fleetd_chat::store::resolve_chat_store(global, None).chat_dir;
    let project = crate::custodyserve::project_key(global, super::tagged_project(row));
    let call = Call {
        root: global,
        chat_dir,
        row,
        git_timeout: st.git_timeout,
        cited: Vec::new(),
        repo: None,
        project: project.as_deref(),
        union_fab_home: &st.union_fab_home,
        inline_seen: Some((by, note)),
        allow_not_seen_event: false,
    };
    match judge(&call)? {
        // The whole proof settled: the close can settle in one call. Name the landed sha and the first criterion.
        Ok(judged) => {
            let sha = judged.shas.first()?.as_str();
            // The first criterion, quoted so a multi-word criterion stays one argument of the close command.
            let criterion = super::close::criteria_of(row).first().cloned().unwrap_or_default();
            let tail = if criterion.is_empty() {
                None
            } else {
                Some(fleetd_chat::meld::block::shlex_quote(&criterion))
            };
            Some(format!(
                "close it now: {}",
                ready_command(row, Some(sha), Some(SEEN_BLANK), tail.as_deref()).trim_start_matches("Ready: ")
            ))
        }
        // The door refused. A commit on main but NOT in the live version names the wait (it will ring when it goes
        // live); a commit already in the live version is never sent to wait for itself, and every other refusal (a
        // miss, an unknown liveness) offers nothing.
        Err(_) => {
            let (repo, sha) = crate::finished::trunk_commit(row)?;
            let git = Git { timeout: st.git_timeout };
            let repo_path = Path::new(repo);
            let live = fleetd_seats::duty::live_release_commit(global);
            let not_live = live.as_deref().map(|tip| ancestor_result(&git, repo_path, sha, tip) != Ok(true)).unwrap_or(true);
            if on_main(&git, global, repo_path, sha) && not_live {
                Some(wait_way(id, sha))
            } else {
                None
            }
        }
    }
}

/// Verified self-close payload alongside the live commit metadata so callers can enforce
/// post-resolution danger checks and stamp the look state without re-running git.
pub(super) struct Judged {
    pub value: Value,
    pub shas: Vec<String>,
    pub since: f64,
    pub repo: PathBuf,
    pub look_event: Option<String>,
}

/// `None`: this door does not judge the call, because no checkout or live release here can be compared (another
/// project's commit is in no version of this estate). `Some(Ok)`: the whole proof, written on the close for the
/// reader that comes after. `Some(Err)`: the refusal.
pub(super) fn judge(call: &Call<'_>) -> Option<Result<Judged, String>> {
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
    let mut elsewhere: Vec<Elsewhere> = Vec::new();
    let mut own_judged: Option<String> = None;
    let mut missing: Vec<String> = Vec::new();
    for tok in call.cited.iter().filter(|tok| !chat_tokens.contains(*tok)) {
        match commitproof::resolve(&repo, tok, &git) {
            Ok(full) => {
                if !shas.contains(&full) {
                    shas.push(full);
                }
            }
            Err(_) => match landed_elsewhere(call, &git, tok, &repo) {
                Ok(Some(hit)) => {
                    if !elsewhere.iter().any(|e| e.sha == hit.sha) {
                        elsewhere.push(hit);
                    }
                }
                Ok(None) => missing.push(format!(
                    "a valid commit in this repository (`{tok}` is not a commit here; if it is a chat message id, cite it as `chat:{tok}`)"
                )),
                Err(why) => missing.push(why),
            },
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
        let own_full = commitproof::resolve(&repo, own_sha, &git).ok()?;
        if !shas.contains(&own_full) && own_is_row(&repo, &own_full, &git, call.row, id) {
            own_judged = Some(own_full.clone());
            shas.push(own_full);
        }
    }
    let mut waits: Option<String> = None;
    let mut since = None;
    if shas.is_empty() && elsewhere.is_empty() {
        if missing.is_empty() {
            if call.inline_seen.and_then(|(_, note)| crate::text::seen_tail(note)).is_some_and(|tail| hexes(tail).iter().any(|t| commitproof::resolve(&repo, t, &git).is_ok())) {
                return Some(Err(format!("{id} is not closed. {BEFORE_SEEN}")));
            }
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
                    for sha in &shas {
                        let short: String = sha.chars().take(10).collect();
                        match newer_than(&git, &repo, sha, created) {
                            Some(true) => {}
                            Some(false) => missing.push(format!("a commit newer than the row ({short} predates {id})")),
                            None => missing.push(format!("whether {short} is newer than the row is UNKNOWN")),
                        }
                    }
                    for hit in &elsewhere {
                        let short: String = hit.sha.chars().take(10).collect();
                        if hit.landed_at < created.floor() {
                            missing.push(format!("a commit newer than the row ({short} predates {id})"));
                        }
                    }
                }
            }
            let estate_since = (!shas.is_empty()).then(|| went_live(&git, &repo, &estate, &shas, &live)).flatten();
            let landed = (!elsewhere.is_empty()).then(|| elsewhere.iter().map(|e| e.landed_at).fold(f64::MIN, f64::max));
            since = match (estate_since, landed) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            if since.is_none() {
                missing.push("when the commit went live is UNKNOWN (no release in the estate reads as holding it)".into());
            }
        }
    }
    // A row opened again owes a SEEN newer than the close that was wrong.
    let closed_at = call.row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    let seen_floor = since.map(|at| at.max(closed_at));
    let seen = seen_floor.and_then(|at| seen_since_or_inline(call.row, at, call.inline_seen));
    let not_seen_event = if seen.is_none() && call.allow_not_seen_event {
        seen_floor.and_then(|at| liveseen::not_seen_event_since(call.row, at))
    } else {
        None
    };
    if let Some(at) = seen_floor {
        if seen.is_none() && not_seen_event.is_none() {
            if let Some(lack) = call
                .inline_seen
                .and_then(|(_, note)| crate::text::seen_tail(note))
                .and_then(|tail| liveseen::seen_lack(call.row, tail))
                .or_else(|| liveseen::specific_seen_lack_since(call.row, at))
            {
                missing.push(lack.into());
            } else {
                missing.push("a SEEN with what you typed and what came back, written since that version went live".into());
            }
        }
    }
    if waits.is_none() && missing.is_empty() {
        let since = since?;
        let proof_shas: Vec<String> = shas
        .iter()
        .filter(|sha| Some(*sha) != own_judged.as_ref().filter(|_| !elsewhere.is_empty()))
        .cloned()
        .chain(elsewhere.iter().map(|e| e.sha.clone()))
        .collect();
        let found_in: Vec<String> = elsewhere.iter().map(|e| e.project.clone()).collect();
        let mut base = json!({"sha": proof_shas[0], "shas": proof_shas, "live": live});
        if !found_in.is_empty() {
            base["found_in"] = Value::Array(found_in.into_iter().map(Value::from).collect());
        }
        let with = |extra: Vec<(&str, Value)>| {
            let mut value = base.as_object().unwrap().clone();
            for (key, val) in extra {
                value.insert(key.to_owned(), val);
            }
            Value::Object(value)
        };
        let (value, look_event) = if let Some((seen_by, seen_at)) = seen {
            (with(vec![("seen_by", json!(seen_by)), ("seen_at", json!(seen_at))]), None)
        } else if let Some((ns_by, ns_at, event)) = not_seen_event {
            (
                with(vec![("not_seen_by", json!(ns_by)), ("not_seen_at", json!(ns_at)), ("look_event", json!(event))]),
                Some(event),
            )
        } else {
            return None;
        };
        return Some(Ok(Judged { value, shas: proof_shas.clone(), since, repo, look_event }));
    }
    let close = ready_command(
        &Map::from_iter([("id".to_owned(), json!(id))]),
        shas.first().map(String::as_str).or_else(|| elsewhere.first().map(|e| e.sha.as_str())),
        Some(SEEN_BLANK),
        None,
    );
    let look = format!(
        "fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'"
    );
    Some(Err(match waits {
        Some(unlive) => {
            let sha: String = unlive.chars().take(10).collect();
            let also = if missing.is_empty() { String::new() } else { format!(" Also missing: {}.", missing.join("; ")) };
            if on_main(&git, call.root, &repo, &unlive) {
                format!("{id} landed, look owed: {sha} is on main, not live yet. Nobody is asked.{also} {}: {look}", wait_way(id, &unlive))
            } else {
                not_live_word(
                    &live,
                    &repo,
                    &unlive,
                    &git,
                    &format!("{id} is not closed. Nobody is asked.{also} When it is live, try it, then: {close}"),
                )
            }
        }
        None => {
            let ends = |lack: &str| {
                if missing.iter().any(|m| m.contains(lack)) {
                    abandon_way(call.root, call.row, id)
                } else {
                    String::new()
                }
            };
            // No close of this seat's takes a commit made before the row: name who can end it, never the same command.
            if missing.iter().any(|m| m.contains(" predates ")) {
                let lead = call.project.and_then(|key| {
                    let policy = fleetd_seats::team::home_policy(call.root).ok()?;
                    fleetd_seats::team::team_of(call.root, key, &policy).ok().flatten()?.lead()
                });
                let who = lead.map_or(String::new(), |lead| format!(" ({lead})"));
                let shas = shas.first().map_or("FULL-SHA", String::as_str);
                format!("{id} is not closed, missing: {}. If a commit made after the row did this work, cite that one. If this one did it, the project's lead closes it{who}: fab task close {id} {shas}\n{}", missing.join("; "), ends(" predates "))
            } else if missing.iter().any(|m| m.contains("a commit of this row")) {
                // No commit at all is known: `Ready: fab task close task/N FULL-SHA` is no command, so it is left out.
                format!("{id} is not closed, missing: {}.{}", missing.join("; "), ends("a commit of this row"))
            } else {
                format!("{id} is not closed, missing: {}. {close}", missing.join("; "))
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.email=t@t", "-c", "user.name=t"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init_commit(dir: &Path, msg: &str) -> String {
        std::fs::create_dir_all(dir).unwrap();
        git_cmd(dir, &["init", "-b", "main"]);
        git_cmd(dir, &["commit", "--allow-empty", "-m", msg]);
        git_cmd(dir, &["rev-parse", "HEAD"])
    }

    fn make_live(root: &Path, estate: &Path, sha: &str) {
        let rel_live = estate.join("releases").join(sha);
        std::fs::create_dir_all(&rel_live).unwrap();
        symlink(&rel_live, estate.join("live")).unwrap();
        std::fs::write(root.join("settings.json"), serde_json::to_vec(&json!({ fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy() })).unwrap()).unwrap();
    }

    #[test]
    fn own_commit_is_judged_when_its_message_does_not_read_and_left_out_only_for_another_row() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let repo = std::env::temp_dir().join(format!("selfclose-own-is-row-{}-{nanos}", std::process::id()));
        let named_none = init_commit(&repo, "fix the meter");
        git_cmd(&repo, &["commit", "--allow-empty", "-m", "fix(tasks): cure of task/99"]);
        let named_other = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let git = Git { timeout: Duration::from_secs(10) };
        let row = Map::new();
        assert!(own_is_row(&repo, &named_none, &git, &row, "task/1"), "a subject that names no row is judged");
        assert!(!own_is_row(&repo, &named_other, &git, &row, "task/1"), "another row's cure is left out");
        assert!(own_is_row(&repo, &"0".repeat(40), &git, &row, "task/1"), "a message that does not read is judged, never let through");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn live_cure_ready_to_end_and_resolve_repeat_starts_no_git() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("selfclose-cache-{}-{nanos}", std::process::id()));
        let (repo, estate) = (root.join("repo"), root.join("estate"));
        let fix_sha = init_commit(&repo, "fix");
        git_cmd(&repo, &["commit", "--allow-empty", "-m", "live"]);
        let live_sha = git_cmd(&repo, &["rev-parse", "HEAD"]);
        make_live(&root, &estate, &live_sha);

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let seen_at = now + 60.0;
        let row_val = json!({
            "id": "task/99901", "status": "open", "created": 1_000_000_000.0,
            "observed": { "by": "trunk-meter", "rank": "measured", "ts": now,
                "commit": { "repo": repo.to_string_lossy(), "sha": fix_sha, "trunk": "origin/main" } },
            "comments": [{ "by": "seat-a", "at": seen_at, "text": "SEEN: I ran `fleet status --json`, it said \"ok: true\"" }]
        });
        let row = row_val.as_object().unwrap();
        let timeout = Duration::from_secs(10);
        assert_eq!(live_cure_ready_to_end_at(&root, row, timeout), Some(seen_at));

        let git = Git { timeout };
        let call = Call {
            root: &root, chat_dir: PathBuf::new(), row, git_timeout: timeout, cited: Vec::new(),
            repo: None, project: None, union_fab_home: "", inline_seen: None, allow_not_seen_event: true,
        };
        let before = crate::git::thread_git_execs();
        assert_eq!(live_cure_ready_to_end_at(&root, row, timeout), Some(seen_at));
        assert!(verify_live(&call).unwrap().is_some());
        assert_eq!(commitproof::resolve(&repo, &fix_sha, &git).unwrap(), fix_sha);
        assert_eq!(commitproof::resolve(&repo, &live_sha, &git).unwrap(), live_sha);
        assert_eq!(crate::git::thread_git_execs() - before, 0, "repeat selfclose/resolve spawned git");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_row_with_no_commit_to_cite_is_told_the_way_that_ends_it() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("selfclose-nocommit-{}-{nanos}", std::process::id()));
        let (repo, estate) = (root.join("repo"), root.join("estate"));
        let live_sha = init_commit(&repo, "live");
        make_live(&root, &estate, &live_sha);
        let timeout = Duration::from_secs(10);
        macro_rules! call {
            ($row:expr) => {
                Call {
                    root: &root, chat_dir: PathBuf::new(), row: $row, git_timeout: timeout, cited: Vec::new(),
                    repo: Some(repo.to_string_lossy().as_ref()), project: None, union_fab_home: "",
                    inline_seen: None, allow_not_seen_event: true,
                }
            };
        }
        let bare = json!({"id": "task/99904", "status": "open", "created": 1_000_000_000.0});
        let why = judge(&call!(bare.as_object().unwrap())).unwrap().err().unwrap();
        assert!(why.contains("a commit of this row") && why.contains("fleet step task/99904 --abandon 'WHY'"), "{why}");
        assert!(!why.contains("FULL-SHA"), "{why}");
        let made: f64 = git_cmd(&repo, &["show", "-s", "--format=%at", &live_sha]).parse().unwrap();
        let older = json!({"id": "task/99904", "status": "open", "created": made + 60.0,
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": 1_800_000_000.0,
                "commit": {"repo": repo.to_string_lossy(), "sha": live_sha, "trunk": "origin/main"}}});
        let why = judge(&call!(older.as_object().unwrap())).unwrap().err().unwrap();
        assert!(why.contains("predates task/99904") && why.contains("fleet step task/99904 --abandon 'WHY'"), "{why}");
        // The control: an ask of the owner's names NEITHER way. He ends his own row alone.
        let owned = json!({"id": "task/99904", "status": "open", "created": 1_000_000_000.0,
            "labels": [fleetd_infra::owner_wait::OWNER_ASK_LABEL]});
        let why = judge(&call!(owned.as_object().unwrap())).unwrap().err().unwrap();
        assert!(!why.contains("--abandon") && !why.contains("FULL-SHA"), "{why}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_sha_only_after_seen_needs_the_work_commit_before_seen() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("selfclose-before-seen-{}-{nanos}", std::process::id()));
        let repo = root.join("repo");
        init_commit(&repo, "base");
        git_cmd(&repo, &["checkout", "-b", "lane/fix"]);
        git_cmd(&repo, &["commit", "--allow-empty", "-m", "fix"]);
        git_cmd(&repo, &["checkout", "main"]);
        git_cmd(&repo, &["merge", "--no-ff", "lane/fix", "-m", "land lane/fix"]);
        let landed = git_cmd(&repo, &["rev-parse", "HEAD"]);
        make_live(&root, &root.join("estate"), &landed);
        let row = json!({"id": "task/99906", "status": "open", "created": 1_000_000_000.0});
        let chat_dir = root.join("chat");
        let close = |note: &str| judge(&Call {
            root: &root, chat_dir: chat_dir.clone(), row: row.as_object().unwrap(), git_timeout: Duration::from_secs(10),
            cited: super::super::close::first_close_sha(&chat_dir, note).into_iter().collect(),
            repo: repo.to_str(), project: None, union_fab_home: "", inline_seen: Some(("seat-a", note)), allow_not_seen_event: true,
        }).unwrap();
        let seen = format!("SEEN: I ran `fleet status --json`, it said \"ok: true, live: {landed}\"");
        let proved = close(&format!("{landed} {seen}")).unwrap();
        assert_eq!(proved.shas, [landed]);
        let why = close(&seen).err().unwrap();
        assert!(why.contains("work commit") && why.contains("before SEEN:"), "{why}");
        assert!(!why.contains("--abandon") && !why.contains("fab task close") && !why.contains("FULL-SHA"), "{why}");
        assert!(super::super::close::faults_the_note(&why), "would append a guessed Ready command: {why}");
        // A job number is hex too, and no commit: nothing landed, so the way out without one is still named.
        let job = close("SEEN: I ran `fab job log job_07128f8022f9b738dffc5c59`, it said \"ok\"").err().unwrap();
        assert!(job.contains("--abandon") && !job.contains(BEFORE_SEEN), "{job}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_close_refused_for_a_missing_seen_names_the_one_close_command() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("selfclose-seen-{}-{nanos}", std::process::id()));
        let (repo, estate) = (root.join("repo"), root.join("estate"));
        let fix_sha = init_commit(&repo, "fix");
        git_cmd(&repo, &["commit", "--allow-empty", "-m", "live"]);
        let live_sha = git_cmd(&repo, &["rev-parse", "HEAD"]);
        make_live(&root, &estate, &live_sha);
        let row_val = json!({"id": "task/99905", "status": "open", "created": 1_000_000_000.0,
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": 1_800_000_000.0,
                "commit": {"repo": repo.to_string_lossy(), "sha": fix_sha, "trunk": "origin/main"}}});
        let row = row_val.as_object().unwrap();
        macro_rules! call {
            ($seen:expr) => {
                Call {
                    root: &root, chat_dir: PathBuf::new(), row, git_timeout: Duration::from_secs(10),
                    cited: Vec::new(), repo: None, project: None, union_fab_home: "",
                    inline_seen: $seen, allow_not_seen_event: true,
                }
            };
        }
        let ready = format!("Ready: fab task close task/99905 {fix_sha} 'SEEN: I ran \"...\", it said \"...\"'");

        // Missing outright: the one command is the close itself, its SEEN slots to fill.
        let why = judge(&call!(None)).unwrap().err().unwrap();
        assert!(why.contains("missing: a SEEN") && why.contains(&ready), "{why}");
        assert_eq!(why.matches("Ready: ").count(), 1, "{why}");
        assert!(!why.contains("fab task comment") && !why.contains("and then:"), "{why}");

        // A faulted SEEN keeps the sentence of what it lacks, with the same one command after it.
        let note = format!("{fix_sha} SEEN: I ran \"...\", it said \"...\"");
        let why = judge(&call!(Some(("seat-a", note.as_str())))).unwrap().err().unwrap();
        assert!(why.contains("missing: the command and its answer") && why.contains(&ready), "{why}");
        assert_eq!(why.matches("Ready: ").count(), 1, "{why}");
        assert!(!why.contains("fab task comment") && !why.contains("and then:"), "{why}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn on_main_and_not_live_names_the_wait_and_prints_no_ready_line() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("selfclose-unlive-{}-{nanos}", std::process::id()));
        let (repo, estate) = (root.join("repo"), root.join("estate"));
        let live_sha = init_commit(&repo, "live");
        git_cmd(&repo, &["commit", "--allow-empty", "-m", "fix"]);
        let fix_sha = git_cmd(&repo, &["rev-parse", "HEAD"]);
        make_live(&root, &estate, &live_sha);
        let row_val = json!({"id": "task/99902", "status": "open", "created": 1_000_000_000.0,
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": 1_800_000_000.0, "commit": {"repo": repo.to_string_lossy(), "sha": fix_sha, "trunk": "origin/main"}}});
        let call = Call {
            root: &root, chat_dir: PathBuf::new(), row: row_val.as_object().unwrap(), git_timeout: Duration::from_secs(10),
            cited: Vec::new(), repo: None, project: None, union_fab_home: "", inline_seen: None, allow_not_seen_event: true,
        };
        let wait = format!("fab task update task/99902 --after live:{fix_sha}");
        let told = || {
            for why in [verify_live(&call).err().unwrap(), judge(&call).unwrap().err().unwrap()] {
                assert!(why.contains(&wait) && why.contains("on main, not live yet") && !why.contains("Ready: "), "{why}");
            }
        };
        told();
        git_cmd(&repo, &["branch", "-m", "main", "master"]);
        git_cmd(&repo, &["update-ref", "refs/remotes/origin/master", "master"]);
        git_cmd(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/master"]);
        told();
        let made: f64 = git_cmd(&repo, &["show", "-s", "--format=%at", &live_sha]).parse().unwrap();
        let row = |labels: Vec<Value>| json!({"id": "task/99902", "status": "open", "created": made + 60.0, "labels": labels,
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": 1_800_000_000.0, "commit": {"repo": repo.to_string_lossy(), "sha": live_sha, "trunk": "origin/master"}}});
        let owned = row(vec![json!(fleetd_infra::owner_wait::OWNER_ASK_LABEL)]);
        let ask = Call {
            root: &root, chat_dir: PathBuf::new(), row: owned.as_object().unwrap(),
            git_timeout: Duration::from_secs(10), cited: Vec::new(), repo: None, project: None, union_fab_home: "",
            inline_seen: None, allow_not_seen_event: true,
        };
        let owner_only = verify_live(&ask).err().unwrap();
        assert!(owner_only.contains("predates task/99902") && !owner_only.contains("--abandon"), "{owner_only}");
        let mine = row(Vec::new());
        let call = Call {
            root: &root, chat_dir: PathBuf::new(), row: mine.as_object().unwrap(), git_timeout: Duration::from_secs(10),
            cited: Vec::new(), repo: None, project: None, union_fab_home: "", inline_seen: None, allow_not_seen_event: true,
        };
        let why = verify_live(&call).err().unwrap();
        assert!(why.contains("predates task/99902") && why.contains("fleet step task/99902 --abandon 'WHY'"), "{why}");
        let other = root.join("other");
        let theirs = init_commit(&other, "their fix");
        std::fs::write(root.join("registry.json"), json!({"projects": {"proj": {"name": "proj", "path": repo}}}).to_string()).unwrap();
        let (bare, named) = (json!({"id": "task/99903", "status": "open", "created": 1_000_000_000.0}), other.to_string_lossy().into_owned());
        for (row, cited, elsewhere) in [(bare.as_object().unwrap(), &theirs, true), (bare.as_object().unwrap(), &fix_sha, false), (mine.as_object().unwrap(), &theirs, false)] {
            let call = Call { root: &root, chat_dir: PathBuf::new(), row, git_timeout: Duration::from_secs(10), cited: vec![cited.clone()],
                repo: Some(&named), project: Some("proj"), union_fab_home: "", inline_seen: None, allow_not_seen_event: true };
            assert_eq!(judge(&call).is_none(), elsewhere, "{cited}");
            assert_eq!(matches!(verify_live(&call), Ok(None)), elsewhere, "{cited}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nonexistent_full_sha_and_symbolic_refs_are_not_cached() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("selfclose-neg-{}-{nanos}", std::process::id()));
        let (src, dst) = (root.join("src"), root.join("dst"));
        let c1 = init_commit(&src, "c1");
        std::fs::create_dir_all(&dst).unwrap();
        git_cmd(&dst, &["init", "-b", "main"]);

        let git = Git { timeout: Duration::from_secs(10) };
        assert!(commitproof::resolve(&dst, &c1, &git).is_err());
        let before_retry = crate::git::thread_git_execs();
        assert!(commitproof::resolve(&dst, &c1, &git).is_err());
        assert!(crate::git::thread_git_execs() - before_retry >= 1, "negative resolve must not be cached");

        git_cmd(&dst, &["fetch", src.to_str().unwrap(), "main"]);
        assert_eq!(commitproof::resolve(&dst, &c1, &git).unwrap(), c1);
        let before_warm = crate::git::thread_git_execs();
        assert_eq!(commitproof::resolve(&dst, &c1, &git).unwrap(), c1);
        assert_eq!(crate::git::thread_git_execs() - before_warm, 0, "positive resolve should be cached");

        assert_eq!(commitproof::resolve(&src, "HEAD", &git).unwrap(), c1);
        git_cmd(&src, &["commit", "--allow-empty", "-m", "c2"]);
        let c2 = git_cmd(&src, &["rev-parse", "HEAD"]);
        assert_ne!(c1, c2);
        assert_eq!(commitproof::resolve(&src, "HEAD", &git).unwrap(), c2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_land_of_a_lane_bound_by_its_claim_is_this_rows_commit() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let repo = std::env::temp_dir().join(format!("selfclose-prove-{}-{nanos}", std::process::id()));
        init_commit(&repo, "base");
        git_cmd(&repo, &["checkout", "-q", "-b", "lane/p-claimed"]);
        git_cmd(&repo, &["commit", "--allow-empty", "-m", "fix: the thing"]);
        git_cmd(&repo, &["checkout", "-q", "main"]);
        git_cmd(&repo, &["merge", "--no-ff", "-m", "land lane/p-claimed", "lane/p-claimed"]);
        git_cmd(&repo, &["config", "branch.lane/p-claimed.fabTask", "task/7"]);
        let sha = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let row = json!({"id": "task/7"}).as_object().unwrap().clone();
        let git = Git { timeout: Duration::from_secs(10) };
        assert!(own_is_row(&repo, &sha, &git, &row, "task/7"), "the row's own landed fix is left out");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn not_live_refusal_names_the_live_sha_and_the_checkout_and_repo_for_another_repos_commit() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("selfclose-notlive-{}-{nanos}", std::process::id()));
        let (repo, estate) = (root.join("repo"), root.join("estate"));
        let live_sha = init_commit(&repo, "live");
        make_live(&root, &estate, &live_sha);
        let git = Git { timeout: Duration::from_secs(10) };
        let repo_text = repo.to_string_lossy().into_owned();
        let short_live: String = live_sha.chars().take(10).collect();
        // A sha the checkout does not hold: not_live_word names the live sha, the checkout read and --repo.
        let elsewhere = root.join("other");
        let theirs = init_commit(&elsewhere, "their fix");
        let why = not_live_word(&live_sha, &repo, &theirs, &git, "the tail");
        assert!(why.contains(&short_live) && why.contains("Fleet's live version") && why.contains(&repo_text), "{why}");
        assert!(why.contains("--repo /path/of/it"), "{why}");
        // A sha the checkout holds, not live: the live sha and the checkout, and no --repo.
        git_cmd(&repo, &["commit", "--allow-empty", "-m", "fix"]);
        let held = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let why = not_live_word(&live_sha, &repo, &held, &git, "the tail");
        assert!(why.contains(&short_live) && why.contains("Fleet's live version") && why.contains(&repo_text), "{why}");
        assert!(!why.contains("--repo"), "{why}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
