//! Read once at startup: joins a proved `(project_id, repo_id)` to one registry key and existing
//! physical directory. Absence yields an empty list; an invalid, non-private, or changed document
//! refuses startup.

use crate::registry_read::key_is_malformed;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::pyjson::{loads_strict, PyJson};
use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Operator bindings file name under `state_root`.
pub const FILE: &str = "registry-bindings.json";

const MAX_DOCUMENT_BYTES: u64 = 4 << 20;
const FIELD_SET: [&str; 4] = ["key", "path", "project_id", "repo_id"];
const PRIVATE_ROOT: &str = "operator registry bindings need an owned private state root";
const PRIVATE_FILE: &str = "operator registry bindings must be a private regular file";
const AMBIGUOUS_JSON: &str = "operator registry bindings must be valid unambiguous JSON";
const SHAPE: &str = "operator registry bindings need v=1 and a bindings list";
const ROW_FIELDS: &str = "operator binding needs exactly project_id, repo_id, key and path";
const ROW_VALUE: &str = "operator binding identity or physical directory is invalid";
const CHANGED: &str = "operator registry bindings changed during startup";

/// A Binding's physical location: canonical directory and `(dev, ino)` at resolution time.
pub type Location = (String, u64, u64);

/// One proved `(project_id, repo_id)` joined to one registry key and existing physical directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub project_id: String,
    pub repo_id: String,
    pub key: String,
    pub path: String,
    location: Location,
}

impl Binding {
    pub fn new(project_id: String, repo_id: String, key: String, path: String) -> Result<Self, String> {
        if [&project_id, &repo_id, &key, &path].iter().any(|v| v.is_empty()) {
            return Err("incomplete registry identity binding".to_string());
        }
        if key_is_malformed(&key) {
            return Err("invalid registry key".to_string());
        }
        if !Path::new(&path).is_absolute() {
            return Err("registry binding path must be absolute".to_string());
        }
        let location = Self::location(&path).ok_or_else(|| "registry binding must name a directory".to_string())?;
        Ok(Self { project_id, repo_id, key, path, location })
    }

    /// Canonical directory and its `(dev, ino)`, or None when `path` is not an existing directory.
    pub fn location(path: &str) -> Option<Location> {
        let Ok(resolved) = std::fs::canonicalize(path) else { return None };
        let Ok(info) = std::fs::metadata(&resolved) else { return None };
        info.is_dir().then(|| (resolved.to_string_lossy().into_owned(), info.dev(), info.ino()))
    }

    /// True when `record["path"]` is absolute and both it and this binding still resolve to `location`.
    pub fn check(&self, record: &PyJson) -> bool {
        let Some(path) = record.get("path").and_then(PyJson::as_str) else {
            return false;
        };
        Path::new(path).is_absolute()
            && Self::location(&self.path).as_ref() == Some(&self.location)
            && Self::location(path).as_ref() == Some(&self.location)
    }
}

pub fn estate(
    registry: &crate::registry_read::Registry,
    scope: Option<(String, String)>,
    home: &Path,
) -> Result<Binding, String> {
    let reason = |why: &str| format!("estate registry binding {why}");
    if !home.is_absolute() {
        return Err(reason("needs an absolute release home"));
    }
    let here = home.to_string_lossy();
    let location = Binding::location(&here).ok_or_else(|| "registry binding must name a directory".to_string())?;
    let Some((project_id, repo_id)) = scope.filter(|(p, r)| !p.is_empty() && !r.is_empty()) else {
        return Err(reason("needs exactly one Store project/repository"));
    };
    let PyJson::Object(records) = registry.fold().map_err(|_| reason("needs the canonical registry"))?.projects else {
        return Err(reason("needs the canonical registry"));
    };
    // Re-stat after the fold: a directory that moved is not the estate the release selected.
    if Binding::location(&here).as_ref() != Some(&location) {
        return Err(reason("changed during startup"));
    }
    let matches: Vec<(String, String, PyJson)> = records
        .iter()
        .filter_map(|(key, record)| {
            let path = record.get("path").and_then(PyJson::as_str)?;
            (Path::new(path).is_absolute() && Binding::location(path).as_ref() == Some(&location))
                .then(|| (key.clone(), path.to_string(), record.clone()))
        })
        .collect();
    let Ok([(key, path, record)]) = <[_; 1]>::try_from(matches) else {
        return Err(reason("needs exactly one registry physical directory"));
    };
    let binding = Binding::new(project_id, repo_id, key, path)?;
    if binding.location != location
        || Binding::location(&here).as_ref() != Some(&location)
        || !binding.check(&record)
    {
        return Err(reason("changed during startup"));
    }
    Ok(binding)
}

/// `startbindings.load`: the document's bindings, or an empty input when the file is not there. Never merges a
/// second authority: the document and explicit argv are the caller's choice, and production passes no argv.
pub fn load(state_root: &Path) -> Result<Vec<Binding>, String> {
    let path = state_root.join(FILE);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let mut file = match fleetd_infra::fs::open_no_follow(&path, &mut options, true) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(PRIVATE_FILE.to_string()),
    };
    let uid = fleetd_infra::peer::effective_uid();
    let root_forbidden = fleetd_infra::os_user::state_root_forbidden_mode_bits(state_root);
    let root = std::fs::symlink_metadata(state_root).map_err(|_| PRIVATE_ROOT.to_string())?;
    if !root.is_dir() || root.uid() != uid || root.permissions().mode() & root_forbidden != 0 {
        return Err(PRIVATE_ROOT.to_string());
    }
    let info = file.metadata().map_err(|_| PRIVATE_FILE.to_string())?;
    if !info.is_file() || info.uid() != uid || info.permissions().mode() & 0o077 != 0 || info.nlink() != 1 {
        return Err(PRIVATE_FILE.to_string());
    }
    let mut raw = Vec::new();
    file.by_ref().take(MAX_DOCUMENT_BYTES + 1).read_to_end(&mut raw).map_err(|_| PRIVATE_FILE.to_string())?;
    if raw.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(PRIVATE_FILE.to_string());
    }
    let text = std::str::from_utf8(&raw).map_err(|_| AMBIGUOUS_JSON.to_string())?;
    let document = loads_strict(text);
    let after = file.metadata().map_err(|_| PRIVATE_FILE.to_string())?;
    let named = std::fs::symlink_metadata(&path).map_err(|_| PRIVATE_FILE.to_string())?;
    if stamp(&info) != stamp(&after) || stamp(&info) != stamp(&named) {
        return Err(CHANGED.to_string());
    }
    parse(document.ok_or_else(|| AMBIGUOUS_JSON.to_string())?)
}

/// The one workspace stamp ([`FileStamp`]): a registry document read between two stats is refused when the
/// file moved under the read; dev, ino, len, mtime and ctime all carried.
fn stamp(m: &std::fs::Metadata) -> FileStamp {
    FileStamp::from_meta(m)
}

fn parse(doc: PyJson) -> Result<Vec<Binding>, String> {
    let PyJson::Object(pairs) = &doc else { return Err(SHAPE.to_string()) };
    if pairs.len() != 2 || !pairs.iter().all(|(k, _)| matches!(k.as_str(), "v" | "bindings")) {
        return Err(SHAPE.to_string());
    }
    if !matches!(doc.get("v"), Some(PyJson::Int(v)) if v == "1") {
        return Err(SHAPE.to_string());
    }
    let Some(PyJson::Array(rows)) = doc.get("bindings") else { return Err(SHAPE.to_string()) };
    let str_field = |row: &PyJson, f: &str| row.get(f).and_then(PyJson::as_str).map(str::to_string);
    let mut bindings: Vec<Binding> = Vec::with_capacity(rows.len());
    let mut joins = BTreeSet::new();
    for row in rows {
        let PyJson::Object(fields) = row else { return Err(ROW_FIELDS.to_string()) };
        if fields.len() != FIELD_SET.len() || !FIELD_SET.iter().all(|f| fields.iter().any(|(k, _)| k.as_str() == *f)) {
            return Err(ROW_FIELDS.to_string());
        }
        let (Some(project_id), Some(repo_id), Some(key), Some(path)) = (
            str_field(row, "project_id"),
            str_field(row, "repo_id"),
            str_field(row, "key"),
            str_field(row, "path"),
        ) else {
            return Err(ROW_VALUE.to_string());
        };
        let binding = Binding::new(project_id, repo_id, key, path).map_err(|_| ROW_VALUE.to_string())?;
        if !joins.insert((binding.project_id.clone(), binding.repo_id.clone(), binding.key.clone())) {
            return Err("duplicate registry identity binding".to_string());
        }
        if let Some(first) = bindings.iter().find(|b| b.location == binding.location) {
            return Err(format!(
                "operator bindings {}/{}/{} and {}/{}/{} name the same physical directory",
                first.project_id, first.repo_id, first.key, binding.project_id, binding.repo_id, binding.key
            ));
        }
        bindings.push(binding);
    }
    Ok(bindings)
}

/// Resolve fab's home root for a front composition (`FAB_HOME` when set, else `.fab` inside or beside `fleet_global`).
pub fn resolve_fab_home(state_root: &Path, fleet_global: &Path) -> PathBuf {
    if state_root == fleet_global {
        return fleetd_infra::fabhome::pinned_in(
            || fleet_global.join(fleetd_infra::fabhome::FAB_ROOT),
            &fleetd_infra::fabhome::process_env,
        );
    }
    fleetd_infra::fabhome::composed(fleet_global.parent().unwrap_or(fleet_global))
}

/// Registry source paths: `registry.json` beside fleet's settings and `registry-authored.json` beside fab's.
pub fn registry_paths(state_root: &Path, fleet_global: &Path) -> (PathBuf, PathBuf) {
    let fab_home = resolve_fab_home(state_root, fleet_global);
    let abs = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
    (abs(fleet_global.join("registry.json")), abs(fab_home.join("_global").join("registry-authored.json")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::symlink;

    #[test]
    fn load_checks_privacy_duplicates_and_physical_directory_aliasing() {
        let root = std::env::temp_dir().join(format!("g5-regbind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let state = root.join("state");
        let repo = root.join("repo");
        let alias = root.join("repo-alias");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();
        fs::set_permissions(&state, Permissions::from_mode(0o700)).unwrap();
        symlink(&repo, &alias).unwrap();

        assert!(load(&state).unwrap().is_empty());

        let doc = serde_json::json!({
            "v": 1,
            "bindings": [
                {"project_id": "p1", "repo_id": "r1", "key": "a", "path": repo.display().to_string()},
                {"project_id": "p2", "repo_id": "r2", "key": "b", "path": alias.display().to_string()}
            ]
        });
        let file = state.join(FILE);
        fs::write(&file, doc.to_string()).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load(&state).unwrap_err(), PRIVATE_FILE);

        fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        assert!(load(&state).unwrap_err().contains("name the same physical directory"));

        let dup = serde_json::json!({
            "v": 1,
            "bindings": [
                {"project_id": "p1", "repo_id": "r1", "key": "a", "path": repo.display().to_string()},
                {"project_id": "p1", "repo_id": "r1", "key": "a", "path": repo.display().to_string()}
            ]
        });
        fs::write(&file, dup.to_string()).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load(&state).unwrap_err(), "duplicate registry identity binding");

        let _ = fs::remove_dir_all(&root);
    }

    // danger: refusal: `registry_bindings::load` must accept 0710 on an actively isolated `<global>/fleetd-front`
    // state_root while still refusing 0710 when `seats.isolated_seats` is empty, refusing wider modes (0750/0730/0711),
    // refusing 0710 on arbitrary subdirs, and keeping `registry-bindings.json` strictly 0600.
    #[test]
    fn load_allows_0710_only_for_isolated_state_root_and_keeps_file_0600() {
        let base = std::env::temp_dir().join(format!("g5-regbind-iso-0710-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let global = base.join("_global");
        let state = global.join("fleetd-front");
        let sub = state.join("identity");
        let repo = base.join("repo");
        for d in [&global, &state, &sub, &repo] {
            fs::create_dir_all(d).unwrap();
        }
        let doc = serde_json::json!({
            "v": 1,
            "bindings": [
                {"project_id": "p1", "repo_id": "r1", "key": "a", "path": repo.display().to_string()}
            ]
        });
        for dir in [&state, &sub] {
            let f = dir.join(FILE);
            fs::write(&f, doc.to_string()).unwrap();
            fs::set_permissions(&f, Permissions::from_mode(0o600)).unwrap();
        }

        // Without seats.isolated_seats: 0710 on fleetd-front is refused.
        fs::set_permissions(&state, Permissions::from_mode(0o710)).unwrap();
        assert_eq!(load(&state).unwrap_err(), PRIVATE_ROOT);

        // With delta-form seats.isolated_seats: 0710 on `<global>/fleetd-front` loads cleanly.
        fs::write(
            global.join("settings.json"),
            serde_json::json!({
                fleetd_infra::os_user::ISOLATED_SEATS_KEY: {"add": ["app-qwen"], "drop": []},
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(load(&state).expect("0710 isolated fleetd-front loads").len(), 1);

        // Wider modes on state_root still refused.
        for bad in [0o750, 0o730, 0o711] {
            fs::set_permissions(&state, Permissions::from_mode(bad)).unwrap();
            assert_eq!(load(&state).unwrap_err(), PRIVATE_ROOT, "mode {bad:04o} must be refused");
        }
        fs::set_permissions(&state, Permissions::from_mode(0o710)).unwrap();

        // registry-bindings.json must stay strictly 0600 even when isolated.
        fs::set_permissions(state.join(FILE), Permissions::from_mode(0o610)).unwrap();
        assert_eq!(load(&state).unwrap_err(), PRIVATE_FILE);
        fs::set_permissions(state.join(FILE), Permissions::from_mode(0o600)).unwrap();

        // Arbitrary subdirectory `identity/` still refuses 0710.
        fs::set_permissions(&sub, Permissions::from_mode(0o710)).unwrap();
        assert_eq!(load(&sub).unwrap_err(), PRIVATE_ROOT);

        let _ = fs::remove_dir_all(&base);
    }
}
