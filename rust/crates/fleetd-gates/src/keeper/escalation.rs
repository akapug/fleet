
use crate::land::lander::{checkout_root, common_gitdir, over, realpath};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const KEY: &str = "tasks.trunk_keeper.escalation_seat";
pub const MEASURED_KEYS: [&str; 2] = ["land.meter.repo", KEEPER_KEY];
/// The checkout the trunk keeper judges (shipped catalog: empty is the release's own home repository).
pub const KEEPER_KEY: &str = "keeper_lag.repo";
/// The release tree's manifest and the field naming its home repository.
const MANIFEST: &str = "artifact-manifest.json";
const HOME_REPO: &str = "home_repo";

pub fn seat_ok(s: &str) -> bool {
    !matches!(s, "." | "..")
        && (1..=128).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn doc(path: &Path) -> Map<String, Value> {
    fleetd_infra::fs::read_regular(path).ok().and_then(|raw| fleetd_infra::json::decode(&raw).ok()).unwrap_or_default()
}

fn text(doc: &Map<String, Value>, key: &str) -> Option<String> {
    over(doc, key, super::now()).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// The host's seat, `<fab home>/_global/settings.json`.
fn host(fab_home: &Path) -> Option<String> {
    text(&doc(&fab_home.join("_global").join("settings.json")), KEY).filter(|v| seat_ok(v))
}

/// The routing seat of `repo`'s repository: its registered projects' when they agree, else none; no project naming one,
/// the host's.
pub fn escalation_seat(fleet_home: &Path, fab_home: &Path, repo: &Path) -> Option<String> {
    let mut named: Vec<(String, String)> = Vec::new();
    if let Some(common) = checkout_root(repo).and_then(|c| common_gitdir(&c)) {
        let registry = doc(&fleet_home.join("_global").join("registry.json"));
        for (name, rec) in registry.get("projects").and_then(Value::as_object).into_iter().flatten() {
            let Some(path) = rec.get("path").and_then(Value::as_str) else { continue };
            if name.contains('/') {
                continue;
            }
            let Some(value) = text(&doc(&fab_home.join(name).join("settings.json")), KEY) else { continue };
            if checkout_root(&realpath(Path::new(path))).and_then(|c| common_gitdir(&c)).as_ref() == Some(&common) {
                named.push((name.clone(), value));
            }
        }
    }
    named.sort();
    match named.first() {
        Some((_, first)) if named.iter().all(|(_, v)| v == first) => Some(first.clone()).filter(|v| seat_ok(v)),
        Some(_) => None,
        None => host(fab_home),
    }
}

fn worktree_home(tree: &Path) -> Option<PathBuf> {
    if !tree.join(".git").is_file() {
        return None;
    }
    let common = common_gitdir(tree)?;
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_owned)).flatten()
}

/// The fleet home's settings document.
fn settings(fleet_home: &Path) -> Map<String, Value> {
    doc(&fleet_home.join("_global").join("settings.json"))
}

/// The home repository a release tree names: its manifest's `home_repo`, else the main checkout of a linked worktree, else
/// the tree itself.
pub fn release_home(tree: &Path) -> PathBuf {
    if let Some(home) = doc(&tree.join(MANIFEST)).get(HOME_REPO).and_then(Value::as_str).filter(|h| !h.is_empty()) {
        return PathBuf::from(home);
    }
    worktree_home(tree).unwrap_or_else(|| tree.to_owned())
}

/// The checkout the trunk keeper judges for `--home-repo`: `keeper_lag.repo`, else the release tree's home repository.
pub fn keeper_repo(fleet_home: &Path, tree: &Path) -> PathBuf {
    text(&settings(fleet_home), KEEPER_KEY).map(PathBuf::from).unwrap_or_else(|| release_home(tree))
}

pub fn measured_repo(fleet_home: &Path, tree: Option<&Path>) -> Option<PathBuf> {
    let settings = settings(fleet_home);
    if let Some(named) = MEASURED_KEYS.iter().find_map(|k| text(&settings, k)) {
        return Some(PathBuf::from(named));
    }
    tree.map(release_home)
}

/// The trunk keeper's own record of the checkout `repo` measures: the `trunk-keeper.json` the keeper writes in that
/// checkout's land state (keeper/state.rs `STATE` under lander `repo_state_dir`, beside its `flakes.jsonl`).
/// `fab_home` is the caller's own fab home; None reads the process's (`$FAB_HOME`).
pub fn keeper_record_path(fab_home: Option<&Path>, fleet_home: &Path, repo: &Path) -> Option<PathBuf> {
    let fab = fab_home.map(Path::to_owned).or_else(fleetd_infra::fabhome::fab_home)?;
    Some(crate::land::lander::repo_state_dir(&fab, &crate::land::lander::train_root(repo, fleet_home)).join(crate::keeper::state::STATE))
}

/// The trunk keeper's own record of `repo`, at `now`: [`keeper_record_path`] when the keeper last wrote it within
/// `retain_s` (a stopped keeper is not a reading), else None.
pub fn keeper_record(fab_home: Option<&Path>, fleet_home: &Path, repo: &Path, now: f64, retain_s: f64) -> Option<PathBuf> {
    let record = keeper_record_path(fab_home, fleet_home, repo)?;
    let written = std::fs::metadata(&record).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    (now - written <= retain_s).then_some(record)
}

pub fn lead(fleet_home: &Path, fab_home: &Path, tree: Option<&Path>) -> Option<String> {
    match measured_repo(fleet_home, tree) {
        Some(repo) => escalation_seat(fleet_home, fab_home, &repo),
        None => host(fab_home),
    }
}

#[cfg(test)]
mod tests {
    use super::seat_ok;

    #[test]
    fn seat_ok_refuses_dot_names_and_slashes() {
        for bad in ["", ".", "..", "a/b", "../x"] {
            assert!(!seat_ok(bad), "seat_ok({bad:?}) must refuse");
        }
        for ok in ["lead-a", ".hidden-ok", "-x", "a.b"] {
            assert!(seat_ok(ok), "seat_ok({ok:?}) must accept");
        }
    }
}
