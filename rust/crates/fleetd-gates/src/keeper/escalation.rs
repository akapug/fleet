//! The escalation seat: the one lookup of who is told what no seat holds (gen3 fleetd/bones/live.py:847 `escalation`,
//! land/conflict_delivery.py:210 `escalation_seat` over land/pushhook/landtrunk.py:107 `setting`). It is the trunk keeper's
//! own routing seat, `tasks.trunk_keeper.escalation_seat` (a fab key, project-scoped), read for the repository the keeper
//! measures, so the land service's conflict delivery, the resident's sensors (agent-cost's model switches) and the kernel's
//! heal all name one seat. Every reader binds this module; none keeps a copy.
//!
//! - `escalation_seat(fleet home, fab home, repo)`: the seat the registered projects of `repo`'s repository set (their
//!   `<fab home>/<project>/settings.json`, matched on the repository's common git dir, so a linked worktree asks as its
//!   clone); projects of one repository that disagree name none (landtrunk.py:113); no project setting it, the host's
//!   `<fab home>/_global/settings.json`; a value no DM could address is none (conflict_delivery.py `_SEAT`).
//! - `measured_repo(fleet home, tree)`: gen3 fleetd/landmeter.py:335 — `land.meter.repo`, else `keeper_repo`.
//! - `keeper_repo(fleet home, tree)`: the checkout `fab ci trunk --home-repo` judges — `keeper_lag.repo` (the fleet home's
//!   `_global/settings.json`), else the release tree's artifact-manifest.json `home_repo`, else the main checkout of a
//!   linked worktree (landmeter.py:352 `worktree_home`), else the tree itself. One resolver for the keeper, the meter and
//!   the escalation seat: gen3's keeper (scripts/keeper_lag.py `home_repo`) read only the manifest, which a gen5 release
//!   does not seal, so on gen5 the keeper's `--home-repo` named the release tree and every timer pass read UNKNOWN.
//! - `lead(fleet home, fab home, tree)`: the measured repository's seat; with nothing measured, the host's (gen3 reads the
//!   key with project None).
//!
//! Gen3's resident found the project by fabd/routeread.py `project_of` (one project, also by an unambiguous remote) and its
//! lander by every project of the repository; gen5 asks the lander's way for both, so two projects of one repository that
//! disagree name nobody instead of whichever sorted first.

use crate::land::lander::{checkout_root, common_gitdir, over, realpath};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// gen3 ESCALATE_KEY.
pub const KEY: &str = "tasks.trunk_keeper.escalation_seat";
/// The measured checkout's settings, in gen3 measured_repo's order.
pub const MEASURED_KEYS: [&str; 2] = ["land.meter.repo", KEEPER_KEY];
/// The checkout the trunk keeper judges (shipped catalog: empty is the release's own home repository).
pub const KEEPER_KEY: &str = "keeper_lag.repo";
/// The release tree's manifest and the field naming its home repository.
const MANIFEST: &str = "artifact-manifest.json";
const HOME_REPO: &str = "home_repo";

/// gen3 conflict_delivery _SEAT: a seat name a delivery may address (never `.` or `..`).
pub fn seat_ok(s: &str) -> bool {
    !matches!(s, "." | "..")
        && (1..=128).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// One flat override document; a file that does not read is no override (gen3 landtrunk _read answers {}).
fn doc(path: &Path) -> Map<String, Value> {
    // fail-open-allow: gen3 landtrunk.py _read and landmeter.py measured_repo read a missing or bad file as empty.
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

/// gen3 landmeter.py worktree_home: the main checkout a linked worktree belongs to, else None.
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

/// gen3 landmeter.py measured_repo: the checkout whose main the keeper and the meter measure; None with no setting and no tree.
pub fn measured_repo(fleet_home: &Path, tree: Option<&Path>) -> Option<PathBuf> {
    let settings = settings(fleet_home);
    if let Some(named) = MEASURED_KEYS.iter().find_map(|k| text(&settings, k)) {
        return Some(PathBuf::from(named));
    }
    tree.map(release_home)
}

/// gen3 bones/live.py escalation: the measured repository's routing seat; nothing measured, the host's.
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
