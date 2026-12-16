//! Read existing compute bindings without importing dispatch or onboarding (`fabd/routeread.py`).
//!
//! Gen3 source: `fabd/routeread.py` at `4eb323f0e9` (113 lines).

use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::read_regular;
use serde_json::Value;

pub const BOX_ROOT_KEY: &str = "fabd.box_client_root";
pub const CLIENT_ROOT_KEY: &str = "fabd.client_root";
pub const ONBOARDED_FILE: &str = "fabd-onboarded.json";

pub fn is_fabd_atom(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// The project a checkout serves, and the gitident readers under it, are fleetd-infra's (one copy with the trunk keeper's
/// placement in fleetd-gates).
pub use fleetd_infra::routeread::{
    common_gitdir, normalize_remote, origin_url, project_identity, project_of, project_record_of_projects, ProjectMatch, HOPS,
};

fn realpath_lossy(p: &Path) -> PathBuf { fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) }

pub(crate) fn expand_tilde(raw: &str) -> PathBuf {
    fleetd_infra::fs::configwrite::expand_path(raw, None)
}

fn valid_project_segment(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0'])
}

pub fn root_of<F: FnMut(&str, Option<&str>) -> Result<Option<String>, String>>(
    fab_home: &Path, project: Option<&str>, mut setting: F,
) -> Result<Option<PathBuf>, String> {
    if let Some(named) = setting(CLIENT_ROOT_KEY, project)?.filter(|s| !s.is_empty()) { return Ok(Some(expand_tilde(&named))); }
    match project {
        None => Ok(None),
        Some(p) if !valid_project_segment(p) => Err(format!("invalid project segment: {p:?}")),
        Some(p) => Ok(Some(fab_home.join(p).join("fabd-client"))),
    }
}

pub fn box_root<F: FnMut(&str, Option<&str>) -> Result<Option<String>, String>>(
    fab_home: &Path, mut setting: F,
) -> Result<PathBuf, String> {
    if let Some(named) = setting(BOX_ROOT_KEY, None)?.filter(|s| !s.is_empty()) { return Ok(expand_tilde(&named)); }
    Ok(fab_home.join("_global").join("fabd-client"))
}

pub fn recorded_name(fab_home: &Path, project: &str, root: &Path) -> Result<Option<String>, String> {
    if !valid_project_segment(project) {
        return Err(format!("invalid project segment: {project:?}"));
    }
    let bytes = match read_regular(&fab_home.join(project).join(ONBOARDED_FILE)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("onboarding record for {project} does not read ({e})")),
    };
    let held: Value = serde_json::from_slice(&bytes).map_err(|e| format!("onboarding record for {project} does not read ({e})"))?;
    let Some(obj) = held.as_object() else { return Err(format!("onboarding record for {project} must be an object")); };
    let want = realpath_lossy(root).to_string_lossy().into_owned();
    if obj.get("root").and_then(Value::as_str) != Some(want.as_str()) { return Ok(None); }
    let Some(name) = obj.get("project").and_then(Value::as_str).filter(|s| is_fabd_atom(s)) else {
        return Err(format!("onboarding record for {project} holds no valid fabd project"));
    };
    Ok(Some(name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn root_of_and_recorded_name_reject_path_traversal_projects() {
        let base = std::env::temp_dir().join(format!("g5-route-read-trav-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let fab_home = base.join("fab");
        let outside = base.join("outside");
        let repo = base.join("repo");
        fs::create_dir_all(&fab_home).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let real_repo = fs::canonicalize(&repo).unwrap();
        fs::write(
            outside.join(ONBOARDED_FILE),
            json!({"root": real_repo, "project": "escaped"}).to_string(),
        )
        .unwrap();

        for bad in ["../outside", "/etc", "a/b", r"a\b", "..", ".", "", "bad\0seg"] {
            assert!(root_of(&fab_home, Some(bad), |_, _| Ok(None)).is_err(), "root_of must refuse {bad:?}");
            assert!(recorded_name(&fab_home, bad, &repo).is_err(), "recorded_name must refuse {bad:?}");
        }
        assert_eq!(root_of(&fab_home, None, |_, _| Ok(None)).unwrap(), None);
        assert_eq!(
            root_of(&fab_home, Some("demo"), |_, _| Ok(None)).unwrap(),
            Some(fab_home.join("demo").join("fabd-client"))
        );

        let _ = fs::remove_dir_all(&base);
    }
}
