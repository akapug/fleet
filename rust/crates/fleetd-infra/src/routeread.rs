//! Which registered project a checkout serves (gen3 fabd/routeread.py `project_record_of_projects`/`project_of`, with the
//! fleetd/gitident.py readers it calls: `_common_gitdir`, `_origin_url`, `_normalize_remote`, `project_identity`). One
//! copy: fleetd-fab route_read.rs (fab's compute bindings) re-exports it, and fleetd-gates keeper/state.rs (the trunk
//! keeper's placement) and fleetd-actuators superfan.rs (whose land-meter rows gen3 landmeter.py keyed by
//! gitident.project_identity) call it. The lander keeps its own git-config reader for the keys it persists.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::fs::read_regular;
use serde_json::Value;

/// gen3 routeread `HOPS`: how many remote hops a checkout's origin is followed toward a registered checkout.
pub const HOPS: usize = 4;

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectMatch {
    pub project: String,
    pub key: String,
    pub record: Value,
}

fn realpath_lossy(p: &Path) -> PathBuf { fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) }

pub fn common_gitdir(dir: &Path) -> Option<PathBuf> {
    // gen3 `_common_gitdir` realpaths the root first, then reads `.git`.
    let real = realpath_lossy(dir);
    let dot_git = real.join(".git");
    if dot_git.is_dir() { return Some(dot_git); }
    if !dot_git.is_file() { return None; }
    let text = String::from_utf8_lossy(&read_regular(&dot_git).ok()?).into_owned();
    // gen3 requires the literal "gitdir: " prefix and takes the first line after it.
    let rest = text.strip_prefix("gitdir: ")?;
    let raw = rest.lines().next().unwrap_or("").trim();
    if raw.is_empty() { return None; }
    let gd = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { real.join(raw) };
    let gd = realpath_lossy(&gd);
    let cm = gd.join("commondir");
    if cm.is_file() {
        // gen3 wraps the whole read in (OSError, ValueError) -> None; decode never fails there.
        let rel = String::from_utf8_lossy(&read_regular(&cm).ok()?).into_owned();
        let rel = rel.trim();
        if rel.is_empty() { return None; }
        return Some(realpath_lossy(&gd.join(rel)));
    }
    Some(gd)
}

pub fn origin_url(common_dir: &Path) -> Option<String> {
    // gen3 reads with errors="replace"; UTF-8 lossy is the closest std decode.
    let text = String::from_utf8_lossy(&read_regular(&common_dir.join("config")).ok()?).into_owned();
    let mut in_origin = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') { in_origin = t == "[remote \"origin\"]"; continue; }
        if in_origin {
            // gen3 `partition("=")`: first '=' splits key/value; the FIRST url key decides,
            // returning None on an empty value rather than scanning on.
            if let Some((k, v)) = t.split_once('=') {
                if k.trim() == "url" {
                    let v = v.trim();
                    return if v.is_empty() { None } else { Some(v.to_string()) };
                }
            }
        }
    }
    None
}

/// SCP-like `user@host:path` remote: `^[\w.+-]+@([^:]+):(.+)$` on the post-scheme text.
fn scp_remote(u: &str) -> Option<String> {
    let (user, rest) = u.split_once('@')?;
    let scp_user = !user.is_empty()
        && user.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'));
    if !scp_user { return None; }
    let (host, path) = rest.split_once(':')?;
    if host.is_empty() || path.is_empty() { return None; }
    Some(format!("{host}/{path}"))
}

/// gen3 `os.path.expanduser`: `~` and `~/...` only (`~user` needs pwd; left literal).
fn expanduser(u: &str) -> String {
    if u == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| u.to_string());
    }
    if let Some(rest) = u.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    u.to_string()
}

/// Faithful port of gen3 `fleetd/gitident._normalize_remote`.
pub fn normalize_remote(url: &str) -> String {
    let mut u = url.trim().to_string();
    if u.is_empty() { return String::new(); }
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = u.strip_prefix(scheme) { u = rest.to_string(); break; }
    }
    if let Some(host_path) = scp_remote(&u) { u = host_path; }
    u = u.rsplit('@').next().unwrap_or("").to_string();
    if u.starts_with('/') || u.starts_with('.') || u.starts_with('~') {
        u = realpath_lossy(Path::new(&expanduser(&u))).to_string_lossy().into_owned();
    }
    u = u.trim_end_matches('/').to_string();
    if let Some(stripped) = u.strip_suffix(".git") { u = stripped.to_string(); }
    u.to_lowercase()
}

use crate::json::truthy as py_truthy;

/// gen3 `fleetd/gitident.project_identity`: normalized origin, else common gitdir, else the checkout's realpath.
pub fn project_identity(root: &Path) -> String {
    let real = realpath_lossy(root);
    let common = common_gitdir(&real);
    let norm = common.as_deref().and_then(origin_url).map(|u| normalize_remote(&u)).unwrap_or_default();
    if !norm.is_empty() { return norm; }
    if let Some(c) = common { return c.to_string_lossy().into_owned(); }
    real.to_string_lossy().into_owned()
}

/// gen3 `fabd/routeread.py project_record_of_projects`: (project, key, record) of the registered project this checkout,
/// linked worktree or unambiguous remote serves (up to [`HOPS`] remote hops).
pub fn project_record_of_projects(root: &Path, projects: &Value, git_only: bool) -> Option<ProjectMatch> {
    let map = projects.as_object()?;
    let mut checkouts: BTreeMap<PathBuf, ProjectMatch> = BTreeMap::new();
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    // gen3 `sorted(items)` fixes `same[0]` tie-breaks by registry key order, not path order.
    let rank: std::collections::HashMap<&str, usize> =
        keys.iter().enumerate().map(|(i, k)| (k.as_str(), i)).collect();
    for key in keys {
        let Some(obj) = map[key].as_object() else { continue };
        let Some(path) = obj.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        // gen3 `rec.get("kind") in (None, "git")`: an explicit null reads as absent.
        let kind = obj.get("kind");
        let kind_ok = matches!(kind.and_then(Value::as_str), Some("git"))
            || (!git_only && kind.is_none_or(Value::is_null));
        if !kind_ok || obj.get("retired").is_some_and(py_truthy) { continue; }
        let name = obj.get("name").filter(|v| py_truthy(v)).and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(key);
        checkouts.entry(realpath_lossy(Path::new(path))).or_insert_with(|| ProjectMatch {
            project: name.to_string(), key: key.clone(), record: map[key].clone(),
        });
    }
    let mut here = realpath_lossy(root);
    for _ in 0..HOPS {
        if let Some(m) = checkouts.get(&here) { return Some(m.clone()); }
        let common = common_gitdir(&here);
        if let Some(m) = common.as_ref().filter(|c| c.file_name().and_then(|n| n.to_str()) == Some(".git"))
            .and_then(|c| c.parent()).and_then(|p| checkouts.get(p))
        {
            return Some(m.clone());
        }
        let norm = common.as_deref().and_then(origin_url).map(|u| normalize_remote(&u)).unwrap_or_default();
        if norm.is_empty() { return None; }
        let mut same: Vec<&ProjectMatch> = checkouts.iter()
            .filter(|(real, _)| real.is_dir() && project_identity(real) == norm)
            .map(|(_, m)| m).collect();
        same.sort_by_key(|m| rank.get(m.key.as_str()).copied().unwrap_or(usize::MAX));
        if same.is_empty() && Path::new(&norm).is_absolute() { here = PathBuf::from(&norm); continue; }
        if same.iter().map(|m| m.project.as_str()).collect::<BTreeSet<_>>().len() == 1 { return same.first().copied().cloned(); }
        return None;
    }
    None
}

/// gen3 `fabd/routeread.py project_of`: the registered project `root` serves; no registry yet is no project, any other
/// unreadable registry an error.
pub fn project_of(root: &Path, registry: &Path) -> Result<Option<String>, String> {
    let bytes = match read_regular(registry) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("registry unreadable: {e}")),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("registry invalid JSON: {e}"))?;
    Ok(project_record_of_projects(root, doc.get("projects").unwrap_or(&Value::Null), true).map(|m| m.project))
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let suffix = hex_encode(&random_bytes::<16>().unwrap());
            let dir = std::env::temp_dir().join(format!("fleet-infra-w3-route-{suffix}"));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn common_gitdir_rejects_empty_gitdir_and_empty_commondir() {
        let scratch = Scratch::new();
        let wt1 = scratch.0.join("wt1");
        fs::create_dir(&wt1).unwrap();
        fs::write(wt1.join(".git"), b"gitdir:    \n").unwrap();
        assert_eq!(common_gitdir(&wt1), None);

        let wt2 = scratch.0.join("wt2");
        let gd = scratch.0.join("gd");
        fs::create_dir(&wt2).unwrap();
        fs::create_dir(&gd).unwrap();
        fs::write(wt2.join(".git"), format!("gitdir: {}\n", gd.display())).unwrap();
        fs::write(gd.join("commondir"), b"   \n").unwrap();
        assert_eq!(common_gitdir(&wt2), None);
    }
}
