//! The commit-citation door: gen3 fleetd/commitproof.py and the `commit_proof` seam in fleetd/taskverbs.py. A close or an
//! observation that cites a commit names a PROOF a door can check, not a sentence a text filter refuses. The token is
//! resolved to a commit in the row's repository and must be an ancestor of the trunk. A strict close also requires a
//! named path hit or evidence the recorded lane authored that very commit. Only observations retain the task/13128
//! message exception. A citation that does not verify is REFUSED with the reason, never accepted on trust.
//!
//! WHICH REPOSITORY. The row's tagged project's registered checkout (`<state root>/registry.json`) and its declared extra
//! repos (`tasks.commit_proof.extra_repos`, each `<repo>@<branch>`, read from the project's own `<root>/<project>/
//! settings.json` and the registry record as gen3 does), read in that order; a caller's `cwd` is asked first
//! only when it is one of those (a lane worktree shares its repository's object store, so a lane sees the trunk its land
//! pushed to), never merely because the caller stands in it (the 12-01 census: a `fleet` row whose registered folder no
//! longer exists closed on another project's commit because the caller's cwd was the one repository asked). A row naming
//! no project may prove in a seat's registered checkouts, each against its own trunk.
//!
//! `--repo DIR` (the lane this lands names it): an audited override. A row whose project tag points at one checkout while
//! the commit lives in a second (a `fleet` row, `fleet` registered at a folder that is not the one the commit was made in)
//! cannot be proven from the tag alone; the operator passes `--repo` and the door proves the citation THERE, in that
//! checkout's own trunk, and every other check still stands. It is checked before the project's repos, so the override is
//! the first and often only lookup, and the refusal names it.
//!
//! THE TRUNK IS THE LAND'S OWN ANSWER, `Repo::trunk_ref` (gen3 land/revert.py trunk_ref, the one copy the keeper and the
//! reverts share): the declared trunk, else the undeclared repository's own (main, else origin/HEAD, else master). A
//! repository that declares no trunk gets that same answer, never a fallback invented here. A declared extra repo reads its
//! own configured branch, as gen3 `_branch_trunk` does.

use crate::git::{Git, How, Ran};
use crate::record::{s, Row};
use crate::text;
use crate::vcs::{self, Repo, SELECTION_ENV};
use crate::{kept::Kept, vcs::Caps};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// gen3 EXTRA_REPOS_KEY: the fab setting naming declared extra repos as `<repo>@<branch>` words.
pub(crate) const EXTRA_REPOS_KEY: &str = "tasks.commit_proof.extra_repos";

/// gen5 LANE_REPOS_KEY: `<prefix>=<repo>[@<branch>]` mappings from lane prefix to candidate repo.
pub(crate) const LANE_REPOS_KEY: &str = "tasks.commit_proof.lane_repos";

/// The accepted form, said in every refusal so a seat never has to guess the wording (gen3 ACCEPTED).
const ACCEPTED: &str = "A close citing a commit is accepted when every sha it names is a commit on the trunk (`git merge-base --is-ancestor <sha> <trunk>`), and, when the row names a path, the commit touches it.";

/// The words of the refusal for a citation no asked repository holds (gen3 UNHELD): the door appends its retag line to
/// exactly this one.
const UNHELD: &str = "could not be checked in any repository";

/// gen3 PATH_REF: a ref that names a repo-relative path a commit touches (a slash, no scheme, no leading `/` or `~`, a
/// final segment with an extension). Deliberately narrow: a ref misread as a path would refuse a real close, so it errs
/// toward naming no path, and the check is skipped, never wrong.
fn path_ref(text: &str) -> bool {
    let b = text.as_bytes();
    if b.is_empty() || b[0] == b'/' || b[0] == b'~' || text.contains("://") {
        return false;
    }
    let Some((stem, ext)) = text.rsplit_once('.') else { return false };
    !stem.is_empty()
        && stem.contains('/')
        && !ext.is_empty()
        && ext.len() <= 8
        && ext.bytes().all(|c| c.is_ascii_alphanumeric())
        && text
            .split('/')
            .all(|seg| !seg.is_empty() && seg.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')))
}

/// gen3 named_paths: the repo-relative paths a row names in its `refs`, in order, each once.
pub(crate) fn named_paths(row: &Row) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in row.get("refs").and_then(Value::as_array).into_iter().flatten() {
        let t = match r {
            Value::String(t) => t.clone(),
            Value::Number(_) => r.to_string(),
            _ => continue,
        };
        if path_ref(&t) && !out.iter().any(|p| p == &t) {
            out.push(t);
        }
    }
    out
}

/// One repository the door asks: its checkout, and, for a declared extra repo, the trunk branch it declares (empty for the
/// project's own registered checkout, whose trunk is the repository's own answer).
struct Where {
    path: PathBuf,
    branch: Option<String>,
}

/// Ordered checkouts `prove` asks for `row`: `--repo` override, caller `cwd` when it belongs to any candidate repo,
/// the task row's own `repo` (or `check.repo`), the repo recorded by `fab work claim` for the task/lane, any repo
/// matched via `tasks.commit_proof.lane_repos`, the project's registered checkout, its declared extra repos, and (with
/// no project) the seat's registered checkouts. An unreadable registry or claims file adds no checkout (fail closed).
#[allow(clippy::too_many_arguments)]
fn project_repos(
    root: &Path,
    fab_home: &Path,
    row: &Row,
    project: Option<&str>,
    cwd: Option<&str>,
    override_repo: Option<&str>,
    claims_file: &str,
    host_lane_repos: &[String],
) -> (Vec<Where>, Option<String>) {
    let (projects, registry_unread) = match read_projects(root) {
        Ok(projects) => (projects, None),
        Err(why) => (serde_json::Map::new(), Some(why)),
    };
    let mut repos: Vec<Where> = Vec::new();
    let mut add = |path: PathBuf, branch: Option<String>| {
        if !repos.iter().any(|r| same_repo(&r.path, &path, &r.branch, &branch)) {
            repos.push(Where { path, branch });
        }
    };
    if let Some(dir) = override_repo.map(str::trim).filter(|d| !d.is_empty()).and_then(|d| normalize_checkout(PathBuf::from(d))) {
        add(dir, None);
    }
    let registered = project.and_then(|p| checkout(&projects, p));
    let extras = project
        .map(|p| {
            let declared = project_override_list(fab_home, root, Some(p), EXTRA_REPOS_KEY);
            extra_repos(root, &projects, p, &declared)
        })
        .unwrap_or_default();
    let primary = registered.as_deref();
    let from_row = row_repos(&projects, row, primary);
    let row_id = row.get("id").and_then(Value::as_str);
    let mut lanes = row_lanes(row);
    let (from_claims, claim_lanes) = claim_repos_and_lanes(root, claims_file, &projects, row_id, &lanes);
    for l in claim_lanes {
        if !lanes.iter().any(|x| x == &l) {
            lanes.push(l);
        }
    }
    let fab_lane_repos = if lanes.is_empty() {
        Vec::new()
    } else {
        project_override_list(fab_home, root, project, LANE_REPOS_KEY)
    };
    let from_lane_cfg = lane_prefix_repos(root, &projects, project, primary, host_lane_repos, &fab_lane_repos, &lanes);
    if let Some(cwd) = cwd.map(str::trim).filter(|c| !c.is_empty()) {
        let cwd = PathBuf::from(cwd);
        let matches_plain = |p: &PathBuf| same_repo(&cwd, p, &None, &None);
        if from_row.iter().any(matches_plain)
            || from_claims.iter().any(matches_plain)
            || registered.as_ref().is_some_and(matches_plain)
        {
            add(cwd, None);
        } else if let Some(branch) = from_lane_cfg.iter().find(|(p, _)| same_repo(&cwd, p, &None, &None)).map(|(_, b)| b.clone()) {
            add(cwd, branch);
        } else if let Some(branch) = extras.iter().find(|(p, _)| same_repo(&cwd, p, &None, &None)).map(|(_, b)| b.clone()) {
            add(cwd, Some(branch));
        } else if project.is_none() {
            add(cwd, None);
        }
    }
    for path in from_row {
        add(path, None);
    }
    for path in from_claims {
        add(path, None);
    }
    for (path, branch) in from_lane_cfg {
        add(path, branch);
    }
    if let Some(reg) = registered {
        add(reg, None);
    }
    for (path, branch) in extras {
        add(path, Some(branch));
    }
    if project.is_none() {
        for path in registered_checkouts(&projects) {
            add(path, None);
        }
    }
    (repos, registry_unread)
}

/// Normalize a checkout or gitdir path (such as `<repo>/.git` recorded by `fab work claim`) to a readable checkout dir.
fn normalize_checkout(dir: PathBuf) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    if dir.file_name().is_some_and(|n| n == ".git") {
        return dir.parent().filter(|p| p.is_dir()).map(Path::to_path_buf);
    }
    if dir.join("commondir").is_file() {
        if let Ok(bytes) = crate::custody::read_no_follow(&dir.join("commondir")) {
            let common = real(&dir.join(String::from_utf8_lossy(&bytes).trim()));
            if common.file_name().is_some_and(|n| n == ".git") {
                if let Some(parent) = common.parent().filter(|p| p.is_dir()) {
                    return Some(parent.to_path_buf());
                }
            }
        }
    }
    Some(dir)
}

/// Candidate checkouts named directly on the task row (`repo` or `check.repo`).
fn row_repos(projects: &serde_json::Map<String, Value>, row: &Row, primary: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |spec: &str| {
        let spec = spec.trim();
        if spec.is_empty() {
            return;
        }
        if let Some(resolved) = resolve_extra_repo(projects, spec, primary) {
            if !out.iter().any(|p| same_repo(p, &resolved, &None, &None)) {
                out.push(resolved);
            }
        }
    };
    if let Some(r) = row.get("repo").and_then(Value::as_str) {
        push(r);
    }
    if let Some(r) = row.get("check").and_then(|c| c.get("repo")).and_then(Value::as_str) {
        push(r);
    }
    out
}

/// Normalize a lane reference (`refs/heads/lane/foo`, `lane/foo`, or `foo`) to its bare lane name (`foo`).
fn bare_lane(raw: &str, require_prefix: bool) -> Option<String> {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("refs/heads/lane/").or_else(|| t.strip_prefix("lane/")) {
        let rest = rest.trim();
        return (!rest.is_empty()).then(|| rest.to_owned());
    }
    (!require_prefix && !t.is_empty()).then(|| t.to_owned())
}

/// Bare lane names declared on the task row (`lane`, `branch`, or `lane/*` entries in `refs`).
fn row_lanes(row: &Row) -> Vec<String> {
    let mut out = Vec::new();
    let mut add = |name: Option<String>| {
        if let Some(n) = name {
            if !out.iter().any(|x| x == &n) {
                out.push(n);
            }
        }
    };
    if let Some(l) = row.get("lane").and_then(Value::as_str) {
        add(bare_lane(l, false));
    }
    if let Some(b) = row.get("branch").and_then(Value::as_str) {
        add(bare_lane(b, true));
    }
    for r in row.get("refs").and_then(Value::as_array).into_iter().flatten() {
        if let Some(text) = r.as_str() {
            add(bare_lane(text, true));
        }
    }
    out
}

/// A lane ref with a dotted name is not also a path. Claims and prefix mappings locate repositories; they do not
/// declare the row's scope. Validate the full ref before passing it to Git (no revision expressions).
fn close_scope(row: &Row) -> (Vec<String>, Vec<String>) {
    let mut paths = named_paths(row);
    paths.retain(|p| bare_lane(p, true).is_none() && !p.split('/').any(|part| matches!(part, "." | "..")));
    let mut lanes = row_lanes(row);
    lanes.retain(|lane| crate::gitfiles::refname_ok(format!("refs/heads/lane/{lane}").as_bytes()));
    (paths, lanes)
}

/// Declaration only. Whether the repository can actually prove a citation is `commit_proof`'s job.
pub(crate) fn has_close_scope(row: &Row) -> bool {
    let (paths, lanes) = close_scope(row);
    !paths.is_empty() || !lanes.is_empty()
}

/// Bare lane names in `checkout`'s git config bound to `row_id` via `branch.lane/<name>.fabTask` (or `helmTask`).
fn git_config_task_lanes(checkout: &Path, row_id: &str) -> Vec<String> {
    let Some((_, common)) = vcs::common_of(checkout) else { return Vec::new() };
    crate::paused::lane_bindings(&common)
        .into_iter()
        .filter_map(|(lane, task)| (task == row_id).then_some(lane))
        .collect()
}

/// Candidate checkouts and bound lane names recorded by `fab work claim` (in `<root>/<claims_file>` and in git config
/// `branch.lane/<name>.fabTask` bindings across claimed and registered checkouts). Unreadable files add nothing.
fn claim_repos_and_lanes(
    root: &Path,
    claims_file: &str,
    projects: &serde_json::Map<String, Value>,
    row_id: Option<&str>,
    known_lanes: &[String],
) -> (Vec<PathBuf>, Vec<String>) {
    let mut repos: Vec<PathBuf> = Vec::new();
    let mut lanes: Vec<String> = Vec::new();
    let mut push_repo = |dir: PathBuf| {
        if !repos.iter().any(|p| same_repo(p, &dir, &None, &None)) {
            repos.push(dir);
        }
    };
    let mut push_lane = |lane: String| {
        if !lanes.iter().any(|l| l == &lane) {
            lanes.push(lane);
        }
    };
    if let Ok(bytes) = crate::custody::read_no_follow(&root.join(claims_file)) {
        if let Ok(Value::Object(rows)) = fleetd_infra::json::decode::<Value>(&bytes) {
            let mut keys: Vec<&String> = rows.keys().collect();
            keys.sort();
            for resource in keys {
                let Some(grant) = rows.get(resource).and_then(Value::as_object) else { continue };
                let Some(repo_raw) = grant.get("repo").and_then(Value::as_str) else { continue };
                let Some(checkout) = normalize_checkout(PathBuf::from(repo_raw)) else { continue };
                let claim_lane = resource
                    .strip_prefix("worktree:")
                    .and_then(|rest| rest.split_once(':'))
                    .map(|(_, lane)| lane)
                    .filter(|l| !l.is_empty());
                let matched_lane = claim_lane.is_some_and(|l| known_lanes.iter().any(|k| k == l));
                let matched_grant_task = row_id.is_some_and(|id| grant.get("task").and_then(Value::as_str) == Some(id));
                let cfg_lanes = row_id.map(|id| git_config_task_lanes(&checkout, id)).unwrap_or_default();
                if matched_lane || matched_grant_task || !cfg_lanes.is_empty() {
                    push_repo(checkout);
                    if let Some(l) = claim_lane.filter(|_| matched_lane || matched_grant_task) {
                        push_lane(l.to_owned());
                    }
                    for l in cfg_lanes {
                        push_lane(l);
                    }
                }
            }
        }
    }
    if let Some(id) = row_id {
        for checkout in registered_checkouts(projects) {
            let cfg_lanes = git_config_task_lanes(&checkout, id);
            if !cfg_lanes.is_empty() {
                push_repo(checkout);
                for l in cfg_lanes {
                    push_lane(l);
                }
            }
        }
    }
    (repos, lanes)
}

/// Candidate checkouts matched from `tasks.commit_proof.lane_repos` (`<prefix>=<repo>[@<branch>]`) against `lanes`.
fn lane_prefix_repos(
    root: &Path,
    projects: &serde_json::Map<String, Value>,
    project: Option<&str>,
    primary: Option<&Path>,
    host_entries: &[String],
    override_entries: &[String],
    lanes: &[String],
) -> Vec<(PathBuf, Option<String>)> {
    if lanes.is_empty() {
        return Vec::new();
    }
    let mut raw: Vec<String> = project.map(|p| project_setting_list(root, p, LANE_REPOS_KEY)).unwrap_or_default();
    for entry in override_entries {
        if !raw.contains(entry) {
            raw.push(entry.clone());
        }
    }
    for entry in host_entries {
        if !raw.contains(entry) {
            raw.push(entry.clone());
        }
    }
    let mut out: Vec<(PathBuf, Option<String>)> = Vec::new();
    for entry in raw {
        let Some((prefix, target)) = entry.trim().split_once('=') else { continue };
        let (prefix, target) = (prefix.trim(), target.trim());
        if prefix.is_empty() || target.is_empty() {
            continue;
        }
        let matches = lanes.iter().any(|bare| {
            let full = format!("lane/{bare}");
            if prefix.starts_with("lane/") {
                full.starts_with(prefix)
            } else {
                bare.starts_with(prefix) || full.starts_with(prefix)
            }
        });
        if !matches {
            continue;
        }
        let (spec, branch) = if Path::new(target).is_dir() {
            (target, None)
        } else if let Some((s, b)) = target.rsplit_once('@').filter(|(s, b)| !s.trim().is_empty() && !b.trim().is_empty()) {
            (s.trim(), Some(b.trim().to_owned()))
        } else {
            (target, None)
        };
        let Some(resolved) = resolve_extra_repo(projects, spec, primary) else { continue };
        if !out.iter().any(|(p, b)| same_repo(p, &resolved, b, &branch)) {
            out.push((resolved, branch));
        }
    }
    out
}

/// gen3 checkout: the checkout `project` is registered at, when its `path` is a directory.
fn checkout(projects: &serde_json::Map<String, Value>, project: &str) -> Option<PathBuf> {
    projects.get(project).and_then(|r| r.get("path")).and_then(Value::as_str).map(PathBuf::from).filter(|p| p.is_dir())
}

/// gen3 _registered_checkouts: the seat's registered project checkouts, in key order, that are directories.
fn registered_checkouts(projects: &serde_json::Map<String, Value>) -> Vec<PathBuf> {
    let mut keys: Vec<&String> = projects.keys().collect();
    keys.sort();
    keys.into_iter()
        .filter_map(|k| projects.get(k).and_then(|r| r.get("path")).and_then(Value::as_str).map(PathBuf::from))
        .filter(|p| p.is_dir())
        .collect()
}

/// gen3 extra_repos: `tasks.commit_proof.extra_repos` (read from the project's own `<root>/<project>/settings.json`, as gen3
/// `_project_setting_extra_repos` does) plus the registry record's own `extra_repos`, each `<repo>@<branch>`, resolved
/// against the registry and disk into `(checkout, branch)` pairs.
fn extra_repos(
    root: &Path,
    projects: &serde_json::Map<String, Value>,
    project: &str,
    override_specs: &[String],
) -> Vec<(PathBuf, String)> {
    let mut raw: Vec<String> = project_setting_list(root, project, EXTRA_REPOS_KEY);
    // The project override the settings door writes, so `fab settings set --project P` and this door agree.
    for spec in override_specs {
        if !raw.contains(spec) {
            raw.push(spec.clone());
        }
    }
    if let Some(list) = projects.get(project).and_then(|r| r.get("extra_repos")).and_then(Value::as_array) {
        raw.extend(list.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let primary = projects.get(project).and_then(|r| r.get("path")).and_then(Value::as_str).map(PathBuf::from);
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for entry in raw {
        let Some((spec, branch)) = entry.trim().rsplit_once('@') else { continue };
        let (spec, branch) = (spec.trim(), branch.trim());
        if spec.is_empty() || branch.is_empty() {
            continue;
        }
        let Some(resolved) = resolve_extra_repo(projects, spec, primary.as_deref()) else { continue };
        if !out.iter().any(|(p, b)| same_repo(p, &resolved, &Some(b.clone()), &Some(branch.to_owned()))) {
            out.push((resolved, branch.to_owned()));
        }
    }
    out
}

/// Read a string-list setting `key` from `<root>/<project>/settings.json` (a project name with a path separator names
/// no per-project file, so it reads none). An unreadable or badly-shaped file returns empty, never a verified citation.
fn project_setting_list(root: &Path, project: &str, key: &str) -> Vec<String> {
    project_setting_list_under(root, project, key)
}

/// Resolve the fab home for `root`, honoring `tasks.fab_home` (`st.union_fab_home`) when set and otherwise matching
/// `SettingsDuty::new(root)` (`fleetd_infra::fabhome::for_global(root)`), so sandboxed fronts and isolated tests stay
/// inside their own fab home instead of reading process-global `$HOME/.fab`.
fn fab_home_for(root: &Path, union_fab_home: &str) -> PathBuf {
    fab_home_for_in(root, union_fab_home, &fleetd_infra::fabhome::process_env)
}

fn fab_home_for_in(root: &Path, union_fab_home: &str, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if !union_fab_home.is_empty() {
        if union_fab_home.starts_with("~/") {
            let home = env("HOME");
            if let Some(h) = home.as_deref().filter(|h| !h.is_empty()) {
                return fleetd_infra::fabhome::absolute(union_fab_home, Some(h), None);
            }
        } else {
            return PathBuf::from(union_fab_home);
        }
    }
    fleetd_infra::fabhome::for_global_in(root, env)
}

/// Read a string-list setting `key` through fab's settings product (`Product::fab(...).lookup(key, project)`), honoring
/// project-name validation, `--until` expiry, catalog value validation, and host-level `<fab_home>/_global/settings.json`
/// fallback. Matches what `fab settings set/get [--project P]` writes and answers.
fn project_override_list(fab_home: &Path, root: &Path, project: Option<&str>, key: &str) -> Vec<String> {
    use fleetd_store::settings::{catalog::Catalog, products::{self, Product}, val};
    if project.is_some_and(|p| products::check_project_name(p).is_some()) {
        return Vec::new();
    }
    let product = Product::fab(fab_home, Some(root), Catalog::shipped_merged_arcs().1);
    let Some((value, _)) = product.lookup(key, project) else { return Vec::new() };
    val::as_list(&value)
        .map(|items| items.iter().filter_map(val::Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn project_setting_list_under(root: &Path, project: &str, key: &str) -> Vec<String> {
    if project.is_empty()
        || project == "."
        || project == ".."
        || project.contains(['/', '\\', '\0'])
        || project.contains(std::path::MAIN_SEPARATOR)
    {
        return Vec::new();
    }
    let path = root.join(project).join("settings.json");
    let Ok(bytes) = crate::custody::read_no_follow(&path) else { return Vec::new() };
    match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Object(doc)) => doc.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// gen3 _resolve_extra_repo: a `<repo>` spec (`~/path`, `/path`, a registry key or name, or a `org/repo` beside the
/// primary checkout) to a local checkout directory, or None.
fn resolve_extra_repo(projects: &serde_json::Map<String, Value>, spec: &str, primary: Option<&Path>) -> Option<PathBuf> {
    let expanded = if let Some(rest) = spec.strip_prefix("~/") {
        let rel = Path::new(rest);
        let rel_ok = !rest.is_empty()
            && !rest.contains(['\\', '\0'])
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if rel_ok {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rel))
        } else {
            None
        }
    } else if spec.starts_with('/') {
        Some(PathBuf::from(spec))
    } else {
        None
    };
    if let Some(dir) = expanded {
        return normalize_checkout(dir);
    }
    for key in [spec.to_owned(), spec.replace('/', "-")] {
        if let Some(path) = projects.get(&key).and_then(|r| r.get("path")).and_then(Value::as_str) {
            let dir = PathBuf::from(path);
            if dir.is_dir() {
                return Some(dir);
            }
        }
    }
    let suffix = format!("/{}", spec.trim_matches('/'));
    let mut keys: Vec<&String> = projects.keys().collect();
    keys.sort();
    for key in keys {
        if let Some(path) = projects.get(key).and_then(|r| r.get("path")).and_then(Value::as_str) {
            if path.trim_end_matches('/').ends_with(&suffix) && Path::new(path).is_dir() {
                return Some(PathBuf::from(path));
            }
        }
    }
    if let Some(primary) = primary {
        let rel = Path::new(spec);
        let rel_ok = !spec.is_empty()
            && !spec.contains(['\\', '\0'])
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if rel_ok && primary.is_dir() {
            let parent = primary.parent().map(Path::to_path_buf);
            let mut bases: Vec<PathBuf> = parent.into_iter().collect();
            if spec.contains('/') {
                if let Some(up) = bases.first().and_then(|p| p.parent()).map(Path::to_path_buf) {
                    bases.push(up);
                }
            }
            for base in bases {
                let cand = base.join(rel);
                if cand.is_dir() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// The registry's `projects` object (an absent registry has none), through the front's file link when the root is a
/// front's (fleetd_infra::fs::shared_target). A registry that is there and does not read is Err naming why: it adds no
/// checkout (never a verified citation), as gen3 reads it, and the door's refusal says so instead of reading it empty.
fn read_projects(root: &Path) -> Result<serde_json::Map<String, Value>, String> {
    let named = root.join("registry.json");
    let bytes = match fleetd_infra::fs::shared_target(&named).and_then(|p| crate::custody::read_no_follow(&p)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(serde_json::Map::new()),
        Err(e) => return Err(format!("{}: {}", named.display(), crate::text::strerror(&e))),
    };
    match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Object(doc)) => Ok(doc.get("projects").and_then(Value::as_object).cloned().unwrap_or_default()),
        Ok(_) => Err(format!("{}: not a JSON object", named.display())),
        Err(e) => Err(format!("{}: {e}", named.display())),
    }
}

/// Whether two checkouts are the same repository: the same real path, or the same shared git common dir (a lane worktree
/// and its main share one). gen3 `_same_repo`.
fn same_repo(a: &Path, b: &Path, branch_a: &Option<String>, branch_b: &Option<String>) -> bool {
    if branch_a != branch_b {
        return false;
    }
    if real(a) == real(b) {
        return true;
    }
    match (vcs::common_of(a), vcs::common_of(b)) {
        (Some((_, ca)), Some((_, cb))) => ca == cb,
        _ => false,
    }
}

fn real(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// What a verified citation leaves on the row (gen3 `prove`'s detail): the first sha, every sha, the trunk ref and its tip,
/// the checkout, and the row's paths the commit(s) touched.
pub(crate) fn proved(sha: String, shas: Vec<String>, trunk: String, trunk_sha: String, repo: PathBuf, paths: Vec<String>) -> Value {
    serde_json::json!({
        "sha": sha, "shas": shas, "trunk": trunk, "trunk_sha": trunk_sha,
        "repo": repo.display().to_string(), "paths": paths,
    })
}

/// What can substitute for a path hit? A close never gets the observation's message exception.
enum Fit<'a> {
    Observation(Option<&'a str>),
    Close(Vec<String>),
    // Only for an unscoped proposal or its matching lead confirmation. Still prove trunk ancestry.
    LeadReview,
}

/// gen3 commitproof.prove: every citation must verify in the same repository.
fn prove(tokens: &[String], repos: &[Where], paths: &[String], fit: Fit<'_>, git: &Git) -> Result<Option<Value>, String> {
    let accepted = match fit {
        Fit::Observation(_) => ACCEPTED,
        Fit::LeadReview => "Each cited commit must be on the trunk; a row without scope needs project lead confirmation.",
        Fit::Close(_) => "Each cited commit must be on the trunk and touch a path named by the row or be authored on its recorded lane.",
    };
    let mut looked: Vec<String> = Vec::new();
    for at in repos {
        match prove_in(&at.path, tokens, paths, at.branch.as_deref(), &fit, git) {
            Verdict::Ok(record) => return Ok(Some(record)),
            Verdict::Refused(why) => return Err(format!("commit-citation proof: {why}. {accepted}")),
            Verdict::NoObject(why) => looked.push(format!("{} ({why})", at.path.display())),
        }
    }
    let named: Vec<String> = tokens.iter().map(|t| text::repr(t)).collect();
    let where_ = if looked.is_empty() { "no checkout was named".to_owned() } else { looked.join("; ") };
    Err(format!("commit-citation proof: {} {UNHELD} this close could read: {where_}. {accepted}", named.join(", ")))
}

enum Verdict {
    Ok(Value),
    Refused(String),
    NoObject(String),
}

/// gen3 _prove_in: one repository's answer. `NoObject` means it cannot answer (not a checkout, or no such object), so the
/// caller tries the next; `Refused` means it answered and the claim is false.
fn prove_in(repo: &Path, tokens: &[String], paths: &[String], branch: Option<&str>, fit: &Fit<'_>, git: &Git) -> Verdict {
    let mut shas: Vec<(String, String)> = Vec::new();
    for token in tokens {
        match resolve(repo, token, git) {
            Ok(sha) => shas.push((token.clone(), sha)),
            Err(why) => return Verdict::NoObject(why),
        }
    }
    let (trunk_ref, trunk_sha) = match branch {
        Some(b) => match branch_trunk(repo, b, git) {
            Ok(v) => v,
            Err(why) => return Verdict::NoObject(why),
        },
        None => match trunk(repo, git) {
            Ok(v) => v,
            Err(why) => return Verdict::NoObject(why),
        },
    };
    let mut touched: Vec<String> = Vec::new();
    for (token, sha) in &shas {
        let anc = git.call(repo, &["merge-base", "--is-ancestor", sha, &trunk_sha], How { unset: &SELECTION_ENV, ..How::default() });
        match anc.code {
            0 => {}
            1 => {
                return Verdict::Refused(format!(
                    "{} is not on the trunk: {} is not an ancestor of {} ({})",
                    text::repr(token),
                    &sha[..sha.len().min(12)],
                    trunk_ref,
                    &trunk_sha[..trunk_sha.len().min(12)]
                ))
            }
            _ => return Verdict::Refused(format!("whether {} is on the trunk does not read: {}", text::repr(token), said(&anc))),
        }
    }
    let mut lane_hits = None;
    let strict = matches!(fit, Fit::Close(_));
    if strict || !paths.is_empty() {
        for (token, sha) in &shas {
            let files = if paths.is_empty() {
                Vec::new()
            } else {
                match touched_files(repo, sha, strict, git) {
                    Ok(files) => files,
                    Err(why) => return Verdict::Refused(why),
                }
            };
            let mut hit: Vec<String> = files.iter().filter(|f| paths.iter().any(|p| p == *f)).cloned().collect();
            hit.sort();
            hit.dedup();
            if hit.is_empty() {
                match fit {
                    Fit::Observation(Some(id)) if message_cites(repo, sha, id, git) => continue,
                    Fit::Close(lanes) if !lanes.is_empty() => {
                        let hits = lane_hits.get_or_insert_with(|| lane_authorship(repo, lanes, &shas, git));
                        if hits.contains_key(sha) {
                            continue;
                        }
                        return Verdict::Refused(format!(
                            "{} has no named path hit or proof of authorship on the row's recorded lane (lane/{})",
                            text::repr(token), lanes.join(", lane/")
                        ));
                    }
                    Fit::Close(_) if paths.is_empty() => {
                        return Verdict::Refused(format!("{} cannot prove a close: this row names no usable path or lane", text::repr(token)));
                    }
                    _ => {}
                }
                return Verdict::Refused(format!(
                    "{} touches none of the paths this row names ({}); it changed {}",
                    text::repr(token),
                    paths.join(", "),
                    {
                        let mut f = files.clone();
                        f.sort();
                        if f.is_empty() { "no file".to_owned() } else { f.iter().take(8).cloned().collect::<Vec<_>>().join(", ") }
                    }
                ));
            }
            touched.extend(hit);
        }
    }
    touched.sort();
    touched.dedup();
    let shas_out: Vec<String> = shas.iter().map(|(_, s)| s.clone()).collect();
    let mut record = proved(shas_out[0].clone(), shas_out, trunk_ref, trunk_sha, repo.to_path_buf(), touched);
    if let Some(hits) = lane_hits {
        record["lanes"] = Value::Object(hits);
    }
    Verdict::Ok(record)
}

/// As in Repo::reflog_biography, use the branch's own authorship events, not its ancestry. A branch created at a
/// trunk commit (or fast-forwarded to it) did not author it. A missing/expired reflog contributes no proof. Read
/// each lane at most once, only on a path miss, and record the evidence by full cited SHA.
fn lane_authorship(repo: &Path, lanes: &[String], shas: &[(String, String)], git: &Git) -> serde_json::Map<String, Value> {
    let mut hits = serde_json::Map::new();
    for lane in lanes {
        let reference = format!("refs/heads/lane/{lane}");
        let ran = git.call(repo, &["reflog", "show", "--format=%H %gs", "--end-of-options", &reference, "--"], How { unset: &SELECTION_ENV, ..How::default() });
        if !ran.ok() {
            continue;
        }
        for line in ran.out.lines() {
            let Some((sha, action)) = line.split_once(' ') else { continue };
            if matches!(action.split(':').next(), Some("commit" | "commit (amend)" | "commit (initial)" | "commit (merge)" | "cherry-pick" | "revert" | "rebase (pick)"))
                && shas.iter().any(|(_, cited)| cited == sha)
            {
                hits.insert(sha.to_owned(), Value::from(format!("lane/{lane}")));
            }
        }
    }
    hits
}

/// gen3 _resolve: the commit `token` names in `repo`, or the reason it names none.
fn resolve(repo: &Path, token: &str, git: &Git) -> Result<String, String> {
    let spec = format!("{token}^{{commit}}");
    let ran = git.call(repo, &["rev-parse", "--verify", "-q", &spec], How { unset: &SELECTION_ENV, ..How::default() });
    let sha = ran.out.trim();
    if ran.code == 0 && full_sha(sha) {
        Ok(sha.to_owned())
    } else {
        Err(format!("{} names no commit here: {}", text::repr(token), said(&ran)))
    }
}

/// gen3 _trunk: the trunk this repository lands to and its tip now, as `(ref, sha)`, or why it does not read.
fn trunk(repo: &Path, git: &Git) -> Result<(String, String), String> {
    let mut kept = Kept::new(crate::kept::Bounds { buffer: 0, watch_max: 0, kept_for: std::time::Duration::ZERO, kept_bytes: 0, file_bytes: 0 });
    let Some((_, common)) = vcs::common_of(repo) else {
        return Err(format!("{} is no readable checkout", repo.display()));
    };
    let walk = Git { timeout: git.timeout };
    let mut r = Repo::new(&mut kept, git, &walk, repo.to_path_buf(), common, Caps { sequence: 0, twin_window: 0, cherry: 0 }, 0);
    let reference = r.trunk_ref().map_err(|e| format!("the trunk does not read here: {e}"))?;
    let spec = format!("{}^{{commit}}", vcs::trunk_ref_full(&reference).unwrap_or_else(|| reference.clone()));
    let ran = git.call(repo, &["rev-parse", "--verify", "-q", &spec], How { unset: &SELECTION_ENV, ..How::default() });
    let sha = ran.out.trim();
    if ran.code == 0 && full_sha(sha) {
        Ok((reference, sha.to_owned()))
    } else {
        Err(format!("the trunk {reference} does not read here: {}", said(&ran)))
    }
}

/// gen3 _branch_trunk: a declared extra repo's configured trunk branch and its tip.
fn branch_trunk(repo: &Path, branch: &str, git: &Git) -> Result<(String, String), String> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err("declared trunk branch is empty".into());
    }
    let candidates: Vec<String> = if branch.starts_with("refs/") {
        vec![branch.to_owned()]
    } else {
        vec![format!("refs/remotes/origin/{branch}"), format!("refs/remotes/{branch}"), format!("refs/heads/{branch}")]
    };
    let mut last = (branch.to_owned(), Ran { code: 1, out: String::new(), err: String::new() });
    for cand in &candidates {
        let spec = format!("{cand}^{{commit}}");
        let ran = git.call(repo, &["rev-parse", "--verify", "-q", &spec], How { unset: &SELECTION_ENV, ..How::default() });
        let sha = ran.out.trim();
        if ran.code == 0 && full_sha(sha) {
            return Ok((cand.clone(), sha.to_owned()));
        }
        last = (cand.clone(), ran);
    }
    Err(format!("the declared trunk {branch} does not read here: {}", said(&last.1)))
}

/// gen3 _touched: the files `sha` changed, read against its first parent so a land's merge commit answers with what the
/// land brought to the trunk rather than nothing, or the reason the read does not answer.
fn touched_files(repo: &Path, sha: &str, strict: bool, git: &Git) -> Result<Vec<String>, String> {
    let how = How { unset: &SELECTION_ENV, ..How::default() };
    let ran = if strict {
        // Exact filenames (including whitespace), both sides of a rename. A shallow boundary is not a root
        // commit adding the whole tree: require the real first parent to be readable if one exists.
        git.call(repo, &["log", "-1", "--format=", "--name-only", "--diff-merges=first-parent", "--no-renames", "-z", sha],
            How { raw: true, env: &[("GIT_SHALLOW_FILE", "/dev/null")], ..how })
    } else {
        git.call(repo, &["log", "-1", "--format=", "--name-only", "-m", "--first-parent", sha], how)
    };
    if ran.code != 0 {
        return Err(format!("the files {} changed do not read: {}", &sha[..sha.len().min(12)], said(&ran)));
    }
    if strict {
        return Ok(ran.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect());
    }
    Ok(ran.out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect())
}

/// gen3 _commit_message_cites: True when `sha`'s commit message contains the row's own id (a whole `task/NNNN` token).
fn message_cites(repo: &Path, sha: &str, row_id: &str, git: &Git) -> bool {
    let ran = git.call(repo, &["log", "-1", "--format=%B", sha], How { unset: &SELECTION_ENV, ..How::default() });
    if ran.code != 0 {
        return false;
    }
    // The id as a whole token: task/1312 is not cited by a message naming task/13128.
    ran.out
        .split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '_' || c == '-'))
        .any(|tok| tok == row_id)
}

/// A full object id, sha1 or sha256 (gen3 SHA).
fn full_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// gen3 land.reads.said: what a failed git call said, its own words first, else its exit.
fn said(ran: &Ran) -> String {
    let first = ran.err.lines().map(str::trim).find(|l| !l.is_empty()).or_else(|| {
        let o = ran.out.trim();
        (!o.is_empty()).then_some(o)
    });
    match first {
        Some(line) => line.to_owned(),
        None => format!("git exited {}", ran.code),
    }
}

/// The row's tagged project (gen3 taskrows.tagged_project): its `about`, else its `project`; untagged is None.
fn tagged_project(row: &Row) -> Option<String> {
    for key in ["about", "project"] {
        let v = s(row, key);
        if !v.is_empty() {
            return Some(v.to_owned());
        }
    }
    None
}

pub(crate) enum Purpose {
    Observation,
    Close,
    LeadReview,
}

/// The door over one write: gen3 taskverbs.commit_proof. `Ok(Some(record))` when every cited commit verifies,
/// `Ok(None)` when the note cites none, `Err(why)` naming the token and reason when one does not (with the retag hint for a
/// named project no repository of which holds the citation).
#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_proof(
    root: &Path,
    row: &Row,
    note: &str,
    cwd: Option<&str>,
    override_repo: Option<&str>,
    st: &crate::settings::Settings,
    git: &Git,
    purpose: Purpose,
) -> Result<Option<Value>, String> {
    let tokens = text::cited(note);
    if tokens.is_empty() {
        return Ok(None);
    }
    let project = tagged_project(row);
    let fab_home = fab_home_for(root, &st.union_fab_home);
    let (repos, registry_unread) = project_repos(
        root,
        &fab_home,
        row,
        project.as_deref(),
        cwd,
        override_repo,
        &st.claims_file,
        &st.commit_proof_lane_repos,
    );
    let (paths, fit) = match purpose {
        Purpose::Observation => (named_paths(row), Fit::Observation(row.get("id").and_then(Value::as_str))),
        Purpose::Close | Purpose::LeadReview => {
            let (paths, lanes) = close_scope(row);
            let fit = if matches!(purpose, Purpose::LeadReview) && paths.is_empty() && lanes.is_empty() {
                Fit::LeadReview
            } else {
                Fit::Close(lanes)
            };
            (paths, fit)
        }
    };
    match prove(&tokens, &repos, &paths, fit, git) {
        Ok(proof) => Ok(proof),
        Err(why) => {
            let mut why = why;
            if let Some(unread) = registry_unread {
                why.push_str(&format!(" The project registry did not read ({unread}), so no registered checkout was asked."));
            }
            if let Some(project) = project.filter(|_| why.contains(UNHELD)) {
                let rid = row.get("id").and_then(Value::as_str).unwrap_or("ID");
                why.push_str(&format!(
                    " {rid} is tagged {project}, and a commit only another project's repository holds proves that project's row, not this one: retag it with `fab task update {rid} --project NAME --because TEXT`, declare the repository in {EXTRA_REPOS_KEY} for {project}, or pass --repo DIR naming the checkout the commit lives in."
                ));
            }
            Err(why)
        }
    }
}

/// A spec declared through the fab settings door (`fab settings set tasks.commit_proof.extra_repos --project P`, or
/// host-level) must resolve through `project_repos` via `Product::lookup`: honoring active overrides, expiring lapsed
/// `--until` overrides, reading `<fab_home>/_global/settings.json` fallback, honoring `tasks.commit_proof.lane_repos`,
/// and never leaking process host `$HOME/.fab` into sandboxed/temp roots.
#[cfg(test)]
#[test]
fn override_declared_extra_repo_resolves_like_a_root_declared_one() {
    use fleetd_store::settings::{
        catalog::Catalog,
        products::Product,
        products_write::{SetOpts, WriteResult},
        timed, val,
    };

    let outer = std::env::temp_dir().join(format!("g5commitproof-ovr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&outer);
    let sandbox = outer.join("sandbox");
    let root = sandbox.join(".fleet").join("_global");
    let fab_home = sandbox.join(".fab");
    let fake_home = outer.join("host-home");
    let host_fab = fake_home.join(".fab");
    let gen3 = outer.join("fleet-rebuild");
    let gen5 = outer.join("fleet-gen5");
    let poison = outer.join("host-poison");
    for d in [&root, &fab_home, &host_fab, &gen3, &gen5, &poison] {
        std::fs::create_dir_all(d).unwrap();
    }
    let reg = serde_json::json!({
        "version": 1,
        "projects": {
            "fleet-rebuild": {"name": "fleet-rebuild", "path": gen3.display().to_string()},
            "fleet-gen5": {"name": "fleet-gen5", "path": gen5.display().to_string()},
            "host-poison": {"name": "host-poison", "path": poison.display().to_string()}
        }
    });
    std::fs::write(root.join("registry.json"), serde_json::to_vec(&reg).unwrap()).unwrap();
    let row: Row = serde_json::json!({"id": "task/13821", "about": "fleet-rebuild"})
        .as_object()
        .unwrap()
        .clone();

    // (c) Isolation: a poison override in process host `$HOME/.fab` must NEVER leak into a sandboxed or opaque root.
    let host_product = Product::fab(&host_fab, None, Catalog::shipped_fab());
    let poison_write = host_product.set_key(
        EXTRA_REPOS_KEY,
        val::Value::Array(vec![val::Value::Str("host-poison@main".to_owned())]),
        "seat-a",
        &SetOpts { project: Some("fleet-rebuild"), because: "host poison fixture", ..Default::default() },
        &|_| Ok(()),
    );
    assert!(matches!(poison_write, WriteResult::Wrote { .. }), "{poison_write:?}");

    let home_only_env = |k: &str| (k == "HOME").then(|| fake_home.display().to_string());
    let resolved_fab = fab_home_for_in(&root, "", &home_only_env);
    assert_eq!(resolved_fab, fab_home, "sandbox <home>/_global must resolve sibling <home>/.fab, not $HOME/.fab");
    let opaque_root = outer.join("opaque-root");
    assert_eq!(
        fab_home_for_in(&opaque_root, "", &home_only_env),
        opaque_root.join(".fab"),
        "opaque temp root must resolve <root>/.fab, not $HOME/.fab"
    );
    let custom_fab = outer.join("custom-fab");
    assert_eq!(
        fab_home_for_in(&root, custom_fab.to_str().unwrap(), &|k| {
            (k == "FAB_HOME").then(|| host_fab.display().to_string())
        }),
        custom_fab,
        "explicit tasks.fab_home (union_fab_home) must take precedence over env FAB_HOME"
    );
    let (clean_repos, unread) =
        project_repos(&root, &resolved_fab, &row, Some("fleet-rebuild"), None, None, "chat/.claims.json", &[]);
    assert!(unread.is_none(), "{unread:?}");
    let clean_paths: Vec<&Path> = clean_repos.iter().map(|w| w.path.as_path()).collect();
    assert_eq!(clean_paths, vec![gen3.as_path()], "host $HOME/.fab override must not leak: {clean_paths:?}");

    // (a) Active project override written through the real settings door resolves through `project_repos`.
    let fab = Product::fab(&resolved_fab, Some(&root), Catalog::shipped_fab());
    let wrote = fab.set_key(
        EXTRA_REPOS_KEY,
        val::Value::Array(vec![
            val::Value::Str("fleet-gen5@main".to_owned()),
            val::Value::Str("nosuchrepo@main".to_owned()),
        ]),
        "seat-a",
        &SetOpts { project: Some("fleet-rebuild"), because: "declare gen5 checkout", ..Default::default() },
        &|_| Ok(()),
    );
    assert!(matches!(wrote, WriteResult::Wrote { .. }), "{wrote:?}");
    let (active_repos, _) =
        project_repos(&root, &resolved_fab, &row, Some("fleet-rebuild"), None, None, "chat/.claims.json", &[]);
    let active_pairs: Vec<(&Path, Option<&str>)> =
        active_repos.iter().map(|w| (w.path.as_path(), w.branch.as_deref())).collect();
    assert_eq!(
        active_pairs,
        vec![(gen3.as_path(), None), (gen5.as_path(), Some("main"))],
        "active project override must resolve gen5@main and ignore unresolvable specs: {active_pairs:?}"
    );

    // (b) Expired `--until` project override MUST NOT resolve (fails if raw-reading doc.get instead of Product::lookup).
    let timed_fab = outer.join("timed-fab");
    std::fs::create_dir_all(&timed_fab).unwrap();
    let timed_product = Product::fab(&timed_fab, Some(&root), Catalog::shipped_fab());
    let timed_write = timed_product.set_key(
        EXTRA_REPOS_KEY,
        val::Value::Array(vec![val::Value::Str("fleet-gen5@main".to_owned())]),
        "seat-a",
        &SetOpts {
            project: Some("fleet-rebuild"),
            because: "temporary gen5 extra repo",
            until: Some("1h"),
            ..Default::default()
        },
        &|_| Ok(()),
    );
    assert!(matches!(timed_write, WriteResult::Wrote { .. }), "{timed_write:?}");
    let (live_timed, _) =
        project_repos(&root, &timed_fab, &row, Some("fleet-rebuild"), None, None, "chat/.claims.json", &[]);
    assert!(
        live_timed.iter().any(|w| w.path == gen5 && w.branch.as_deref() == Some("main")),
        "unexpired --until override must resolve"
    );
    let ovr_path = timed_product.project_override_path("fleet-rebuild").unwrap();
    let mut ovr_doc: Value = serde_json::from_slice(&std::fs::read(&ovr_path).unwrap()).unwrap();
    ovr_doc[timed::RECORDS][EXTRA_REPOS_KEY]["until"] = serde_json::json!(1_577_836_800.0);
    std::fs::write(&ovr_path, serde_json::to_vec(&ovr_doc).unwrap()).unwrap();
    let (expired_repos, _) =
        project_repos(&root, &timed_fab, &row, Some("fleet-rebuild"), None, None, "chat/.claims.json", &[]);
    assert!(
        !expired_repos.iter().any(|w| w.path == gen5),
        "expired --until override must NOT resolve gen5: {:?}",
        expired_repos.iter().map(|w| &w.path).collect::<Vec<_>>()
    );

    // Host-level fab override (`<fab_home>/_global/settings.json`) fallback + `lane_repos` project override.
    let host_fallback_fab = outer.join("host-fallback-fab");
    std::fs::create_dir_all(&host_fallback_fab).unwrap();
    let fallback_product = Product::fab(&host_fallback_fab, Some(&root), Catalog::shipped_fab());
    let host_wrote = fallback_product.set_key(
        EXTRA_REPOS_KEY,
        val::Value::Array(vec![val::Value::Str("fleet-gen5@main".to_owned())]),
        "seat-a",
        &SetOpts { project: None, because: "host-level extra repo fallback", ..Default::default() },
        &|_| Ok(()),
    );
    assert!(matches!(host_wrote, WriteResult::Wrote { .. }), "{host_wrote:?}");
    let (fallback_repos, _) =
        project_repos(&root, &host_fallback_fab, &row, Some("fleet-rebuild"), None, None, "chat/.claims.json", &[]);
    assert!(
        fallback_repos.iter().any(|w| w.path == gen5 && w.branch.as_deref() == Some("main")),
        "host-level fab override must resolve when no project override is set"
    );
    let lane_wrote = fallback_product.set_key(
        LANE_REPOS_KEY,
        val::Value::Array(vec![val::Value::Str("lane/gen5-=fleet-gen5".to_owned())]),
        "seat-a",
        &SetOpts { project: Some("fleet-rebuild"), because: "project-scoped lane_repos override", ..Default::default() },
        &|_| Ok(()),
    );
    assert!(matches!(lane_wrote, WriteResult::Wrote { .. }), "{lane_wrote:?}");
    let lane_row: Row = serde_json::json!({"id": "task/13822", "about": "fleet-rebuild", "lane": "gen5-cure"})
        .as_object()
        .unwrap()
        .clone();
    let (lane_repos, _) =
        project_repos(&root, &host_fallback_fab, &lane_row, Some("fleet-rebuild"), None, None, "chat/.claims.json", &[]);
    assert!(
        lane_repos.iter().any(|w| w.path == gen5 && w.branch.is_none()),
        "project-scoped lane_repos fab override must resolve gen5 for matching lane"
    );

    // Dedup when both `<root>/<project>/settings.json` and fab override declare the same spec, plus traversal fail-closed.
    std::fs::create_dir_all(root.join("fleet-rebuild")).unwrap();
    std::fs::write(
        root.join("fleet-rebuild").join("settings.json"),
        r#"{"tasks.commit_proof.extra_repos":["fleet-gen5@main"]}"#,
    )
    .unwrap();
    let (dedup_repos, _) =
        project_repos(&root, &resolved_fab, &row, Some("fleet-rebuild"), None, None, "chat/.claims.json", &[]);
    assert_eq!(
        dedup_repos.iter().filter(|w| w.path == gen5).count(),
        1,
        "a spec declared in both root and fab override must not duplicate"
    );
    assert!(
        project_override_list(&resolved_fab, &root, Some(".."), EXTRA_REPOS_KEY).is_empty(),
        "project_override_list must fail closed on traversal project names"
    );

    let _ = std::fs::remove_dir_all(&outer);
}

#[cfg(test)]
mod close_tests {
    use super::*;
    use crate::settings::Settings;
    use serde_json::json;
    use std::fs;

    struct Checkout(PathBuf);

    impl Drop for Checkout {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    impl Checkout {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("g5-close-{name}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let repo = Self(dir);
            repo.git(&["init", "-q", "-b", "main"]);
            fs::create_dir(repo.0.join("src")).unwrap();
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let git = Git { timeout: std::time::Duration::from_secs(20) };
            let ran = git.call(&self.0, args, How {
                unset: &SELECTION_ENV,
                env: &[("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_AUTHOR_NAME", "Test"), ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
                       ("GIT_COMMITTER_NAME", "Test"), ("GIT_COMMITTER_EMAIL", "test@example.invalid")],
                ..How::default()
            });
            assert!(ran.ok(), "git {args:?}: {ran:?}");
            ran.out
        }

        fn change(&self, path: &str, subject: &str) -> String {
            fs::write(self.0.join(path), subject).unwrap();
            self.git(&["add", "--", path]);
            self.git(&["commit", "-qm", subject]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn check(&self, row: &Row, note: &str, strict: bool) -> Result<Option<Value>, String> {
            let st = Settings::from_values(&Row::new()).unwrap();
            let git = Git { timeout: st.git_timeout };
            let purpose = if strict { Purpose::Close } else { Purpose::Observation };
            commit_proof(&self.0, row, note, None, self.0.to_str(), &st, &git, purpose)
        }
    }

    #[test]
    fn close_scope_requires_a_declared_path_or_valid_lane() {
        let mut row = Row::new();
        row.insert("refs".into(), json!(["task/123", "https://example.invalid/src/a.rs", "../src/a.rs", "lane/foo~1", "lane/"]));
        assert!(!has_close_scope(&row));
        row.insert("branch".into(), json!("refs/heads/lane/fix"));
        assert!(has_close_scope(&row));
        assert_eq!(close_scope(json!({"refs":["lane/fix.rs"]}).as_object().unwrap()), (vec![], vec!["fix.rs".to_owned()]));
    }

    #[test]
    fn close_checks_every_diff_but_observations_keep_the_message_exception() {
        let repo = Checkout::new("paths");
        let hit = repo.change("src/a.rs", "cure");
        let topic = repo.change("src/b.rs", "same topic");
        let mentions = repo.change("src/b.rs", "reference task/123");
        let spaced = repo.change("src/a.rs ", "not the same path");
        let mut row = Row::from_iter([("id".to_owned(), json!("task/123"))]);
        assert!(!has_close_scope(&row));
        assert_eq!(repo.check(&row, "no citation", true).unwrap(), None);
        assert!(repo.check(&row, &topic, true).unwrap_err().contains(&topic));
        assert!(repo.check(&row, &topic, false).unwrap().is_some());
        row.insert("refs".into(), json!(["src/a.rs"]));
        assert!(has_close_scope(&row));
        assert_eq!(repo.check(&row, &hit, true).unwrap().unwrap()["paths"], json!(["src/a.rs"]));
        assert!(repo.check(&row, &format!("{hit} {topic}"), true).unwrap_err().contains(&topic));
        assert!(repo.check(&row, &spaced, true).unwrap_err().contains("touches none"));
        assert!(repo.check(&row, &mentions, true).unwrap_err().contains("touches none"));
        assert!(repo.check(&row, &mentions, false).unwrap().is_some());
        assert!(repo.check(&row, &topic, false).is_err());
    }

    #[test]
    fn close_accepts_lane_authorship_not_ancestry_or_a_branch_pointing_at_main() {
        let repo = Checkout::new("lane");
        let base = repo.change("src/base.rs", "shared");
        repo.git(&["checkout", "-qb", "lane/fix"]);
        let cure = repo.change("src/fix.rs", "on lane");
        let tip = repo.change("src/other.rs", "also on lane");
        let mut row = Row::from_iter([("refs".to_owned(), json!(["lane/fix"]))]);
        assert!(repo.check(&row, &cure, true).unwrap_err().contains("not on the trunk"));
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--ff-only", "lane/fix"]);
        assert!(repo.check(&row, &base, true).is_err());
        let record = repo.check(&row, &format!("{cure} {tip}"), true).unwrap().unwrap();
        assert_eq!(record["lanes"][&cure], "lane/fix");
        assert_eq!(record["lanes"][&tip], "lane/fix");
        repo.git(&["branch", "lane/copy"]);
        row.insert("refs".into(), json!(["lane/copy", "lane/missing"]));
        assert!(repo.check(&row, &tip, true).is_err());
        row.insert("refs".into(), json!(["src/base.rs"]));
        row.insert("lane".into(), json!("fix"));
        assert!(repo.check(&row, &format!("{base} {cure}"), true).unwrap().is_some());
    }
}

#[cfg(test)]
mod audit16_tests {
    use super::*;

    #[test]
    fn audit16_project_setting_list_rejects_dotdot_project() {
        let outer = std::env::temp_dir().join(format!("g5commitproof-audit16-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outer);
        let root = outer.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(outer.join("settings.json"), r#"{"k":["escaped"]}"#).unwrap();
        let got = project_setting_list(&root, "..", "k");
        let _ = std::fs::remove_dir_all(&outer);
        assert!(got.is_empty(), "project_setting_list must reject `..` traversal, got {got:?}");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn resolve_extra_repo_rejects_parent_traversal_spec() {
        let outer = std::env::temp_dir().join(format!("g5-commitproof-w3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outer);
        let escape = outer.join("escape_repo");
        let primary = outer.join("a").join("b").join("c").join("primary");
        let sibling = outer.join("a").join("b").join("c").join("sibling");
        for d in [&escape, &primary, &sibling] {
            std::fs::create_dir_all(d).unwrap();
        }
        let projects = serde_json::Map::new();
        let escaped = resolve_extra_repo(&projects, "../../../escape_repo", Some(&primary));
        let allowed = resolve_extra_repo(&projects, "sibling", Some(&primary));
        let _ = std::fs::remove_dir_all(&outer);
        assert!(
            escaped.is_none(),
            "resolve_extra_repo must reject `..` traversal spec, got {escaped:?}"
        );
        assert_eq!(allowed, Some(sibling), "normal sibling repo must still resolve");
    }
}
