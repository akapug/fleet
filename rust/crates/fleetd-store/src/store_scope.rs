//! The store's read lens: only the server's registry can turn a cwd into a project.

use crate::store_jit::FileSig;
use fleetd_infra::duty::Refusal;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Deserialize)]
struct Registry {
    projects: Projects,
}

struct Projects(Vec<(String, ProjectRow)>);

// Keep malformed records distinct, without allowing one bad record to abort
// iteration over the other keys. The typed arm still rejects duplicate fields.
#[derive(Deserialize)]
#[serde(untagged)]
enum ProjectRow {
    Read(Project),
    Unread(de::IgnoredAny),
}

impl<'de> Deserialize<'de> for Projects {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        struct InOrder;
        impl<'de> Visitor<'de> for InOrder {
            type Value = Projects;
            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("an ordered object of projects")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Projects, M::Error> {
                let (mut keys, mut rows) = (HashSet::new(), Vec::new());
                while let Some((key, row)) = map.next_entry::<String, ProjectRow>()? {
                    if !keys.insert(key.clone()) {
                        return Err(de::Error::custom("duplicate project key"));
                    }
                    rows.push((key, row));
                }
                Ok(Projects(rows))
            }
        }
        decoder.deserialize_map(InOrder)
    }
}

#[derive(Deserialize)]
struct Project {
    name: Option<String>,
    path: Option<String>,
    cv_scope: Option<CvScope>,
}

#[derive(Deserialize)]
struct CvScope {
    cwd_prefixes: Option<Vec<String>>,
}

pub(crate) fn valid_project(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | ".." | "*" | "_global")
        && name == name.trim()
        && !name.starts_with("--")
        && !name.contains(['/', '\\'])
        && !name.chars().any(|c| c.is_ascii_control())
}

#[derive(Default)]
struct Scopes {
    prefixes: Vec<(String, u8, String)>,
    project_paths: Vec<PathBuf>,
    unread: Option<Unread>,
}

/// One stat-keyed snapshot of the server's projection; malformed or absent is
/// never an empty, unclaimed registry. No lock spans reading the file.
///
/// The snapshot memo is process-level and stat-keyed, not per-lens: a fresh `RegistryLens` over the
/// same `<state_root>/registry.json` reuses the snapshot another lens already read while its
/// signature still matches, so the per-call `ProjectLens::new` the hooks and fronts make costs one
/// stat, not one read. A rewrite changes the signature and is read fresh on the next call.
pub(crate) struct RegistryLens {
    path: PathBuf,
}

/// Process-wide, stat-keyed: `(registry.json path) -> (FileSig, scopes)`. A `BTreeMap` keyed by path
/// so `remove`/`insert` are O(log n). A handful of registry paths share one process, so the bound is
/// never met in practice; over it the first key is evicted.
type ScopeMap = BTreeMap<PathBuf, (FileSig, Arc<Scopes>)>;

/// The snapshot cache's entry bound: one stat-keyed snapshot per registry path.
const MAX_SCOPE_CACHE_ENTRIES: usize = 16;

static SCOPE_CACHE: OnceLock<Mutex<ScopeMap>> = OnceLock::new();

fn scope_cache() -> &'static Mutex<ScopeMap> {
    SCOPE_CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

impl RegistryLens {
    pub(crate) fn new(root: &Path) -> Self {
        Self { path: root.join("registry.json") }
    }

    fn signature(&self) -> Option<FileSig> {
        let target = fleetd_infra::fs::shared_target(&self.path).ok()?;
        let meta = fs::symlink_metadata(&target).ok()?;
        meta.file_type().is_file().then(|| FileSig::of(target, &meta))
    }

    /// The registry as one snapshot, or why it could not be read. An unread
    /// registry is never an empty one: the consumer decides what it means.
    fn read(&self) -> Result<Arc<Scopes>, Unread> {
        let sig = self.signature().ok_or(Unread("registry absent or not a file"))?;
        if let Some(scope) = scope_cache()
            .lock()
            .map_err(|_| Unread("registry memo poisoned"))?
            .get(sig.path())
            .filter(|(old, _)| *old == sig)
            .map(|(_, scope)| scope.clone())
        {
            return Ok(scope);
        }
        let bytes = fleetd_infra::fs::read_regular(sig.path()).map_err(|_| Unread("registry unreadable"))?;
        let decoded = serde_json::from_slice(&bytes).map_err(|_| Unread("registry malformed"))?;
        let scopes = Arc::new(compile(decoded));
        // One open file is one coherent document; memoise it only under the
        // signature it was read at, so a concurrent rewrite is read next call.
        if self.signature() == Some(sig.clone()) {
            if let Ok(mut cache) = scope_cache().lock() {
                cache.remove(sig.path());
                while cache.len() >= MAX_SCOPE_CACHE_ENTRIES {
                    let Some(oldest) = cache.iter().next().map(|(k, _)| k.clone()) else { break };
                    cache.remove(&oldest);
                }
                cache.insert(sig.path().to_path_buf(), (sig, scopes.clone()));
            }
        }
        Ok(scopes)
    }

    pub(crate) fn project_paths(&self) -> Vec<PathBuf> {
        self.read().map_or_else(|_| Vec::new(), |scopes| scopes.project_paths.clone())
    }

    /// The registry as a first-match table, deduplicated: `(prefix, project)` in the exact winner order [`Self::project_for_cwd`] reads (`compile` already sorted by length, then rank, stable in registry order).
    pub(crate) fn scope_table(&self) -> Vec<(String, String)> {
        let Ok(scopes) = self.read() else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(scopes.prefixes.len());
        for (prefix, _rank, name) in &scopes.prefixes {
            if seen.insert(prefix.clone()) {
                out.push((prefix.clone(), name.clone()));
            }
        }
        out
    }

    /// The project a cwd is in.
    pub(crate) fn project_for_cwd(&self, cwd: &str) -> Result<Option<String>, Refusal> {
        if cwd.is_empty() {
            return Ok(None);
        }
        let cwd = absolute_cwd(cwd).ok_or_else(|| Refusal::new("invalid_store_cwd"))?;
        let scopes = match self.read() {
            Ok(s) => s,
            Err(why) => return Ok(unread_registry_claims_no_cwd(why)),
        };
        let selected = holders(&scopes, &cwd).first().map(|name| (*name).to_owned());
        Ok(selected.or_else(|| scopes.unread.and_then(unread_registry_claims_no_cwd)))
    }

    /// Every project that holds `cwd` as closely as the one [`Self::project_for_cwd`] takes, that one first: more than one
    /// where projects are registered on one folder. An unusable cwd is in none; an unread registry is not "none".
    pub(crate) fn projects_for_cwd(&self, cwd: &str) -> Result<Vec<String>, Unread> {
        let Some(cwd) = absolute_cwd(cwd) else { return Ok(Vec::new()) };
        let scopes = self.read()?;
        let mut names: Vec<String> = Vec::new();
        for name in holders(&scopes, &cwd) {
            if !names.iter().any(|held| held == name) {
                names.push(name.to_owned());
            }
        }
        match scopes.unread.filter(|_| names.is_empty()) {
            Some(why) => Err(why),
            None => Ok(names),
        }
    }
}

/// The names on the winning prefix and rank for `cwd`, in the order `compile` sorted them.
fn holders<'a>(scopes: &'a Scopes, cwd: &str) -> Vec<&'a str> {
    let mut held = scopes.prefixes.iter().filter(|(p, _, _)| cwd == p || cwd.strip_prefix(p.as_str()).is_some_and(|r| r.starts_with('/')));
    let Some((prefix, rank, first)) = held.next() else { return Vec::new() };
    std::iter::once(first.as_str()).chain(held.take_while(|(p, r, _)| p == prefix && r == rank).map(|(_, _, name)| name.as_str())).collect()
}

/// Why all or part of the registry could not be read; never compared with "no project".
#[derive(Clone, Copy)]
pub(crate) struct Unread(#[allow(dead_code)] pub(crate) &'static str);

fn unread_registry_claims_no_cwd(_why: Unread) -> Option<String> {
    None
}

fn compile(document: Registry) -> Scopes {
    let mut scopes = Scopes::default();
    for (key, row) in document.projects.0 {
        let ProjectRow::Read(row) = row else {
            scopes.unread.get_or_insert(Unread("malformed project record"));
            continue;
        };
        let name = row.name.filter(|name| !name.is_empty()).unwrap_or(key);
        if !valid_project(&name) {
            scopes.unread.get_or_insert(Unread("unsafe project name"));
            continue;
        }
        if let Some(path) = row.path.as_deref().map(Path::new).filter(|p| p.is_absolute()) {
            scopes.project_paths.push(path.to_path_buf());
        }
        let own = row.path.as_deref().unwrap_or("").trim_end_matches('/');
        let own_prefix = [own.to_owned()];
        let prefixes = row
            .cv_scope
            .as_ref()
            .and_then(|s| s.cwd_prefixes.as_deref())
            .filter(|p| !p.is_empty())
            .unwrap_or(&own_prefix);
        if prefixes.iter().any(|p| !p.starts_with('/') || p.trim_end_matches('/').is_empty() || p.contains('\0')) {
            scopes.unread.get_or_insert(Unread("unusable cwd prefix"));
            continue;
        }
        for prefix in prefixes {
            let prefix = prefix.trim_end_matches('/');
            scopes.prefixes.push((prefix.to_owned(), if prefix == own { 2 } else { 1 }, name.clone()));
            scopes.prefixes.push((format!("{prefix}-wt"), 0, name.clone()));
        }
    }
    scopes.prefixes.sort_by_key(|(path, rank, _)| std::cmp::Reverse((path.len(), *rank)));
    scopes
}

fn is_lower_alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

pub(crate) fn names_fleet_artifact(text: &str) -> bool {
    let low = text.to_lowercase();
    if low.starts_with("fleet-wt/") || low.contains("/fleet-wt/") {
        return true;
    }
    for (at, _) in low.char_indices() {
        let (before, tail) = low.split_at(at);
        if before.chars().next_back().is_some_and(word_char) {
            continue;
        }
        if tail.strip_prefix("lane/").is_some_and(|s| s.as_bytes().first().copied().is_some_and(is_lower_alnum))
            || tail.strip_prefix("task/").is_some_and(starts_digit)
            || tail.strip_prefix("compose-train").is_some_and(word_end)
        {
            return true;
        }
        if let Some(rest) = tail.strip_prefix("trains").or_else(|| tail.strip_prefix("train")) {
            let digits = rest.trim_start_matches([' ', '-', '#']);
            if rest.len() != digits.len() && starts_digit(digits) {
                return true;
            }
        }
        if ["arc/", "fleet/"].into_iter().filter_map(|p| tail.strip_prefix(p)).any(|rest| {
            let end = rest.bytes().take_while(|&b| is_lower_alnum(b) || b == b'_').count();
            end > 0 && matches!(rest.as_bytes().get(end), Some(b'/' | b'.'))
        }) {
            return true;
        }
        let hex = tail.bytes().take_while(u8::is_ascii_hexdigit).count();
        if (12..=32).contains(&hex)
            && word_end(&tail[hex..])
            && !before.strip_suffix('-').and_then(|s| s.as_bytes().last()).is_some_and(u8::is_ascii_hexdigit)
        {
            return true;
        }
    }
    false
}

fn word_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}
fn word_end(text: &str) -> bool {
    !text.chars().next().is_some_and(word_char)
}
fn starts_digit(text: &str) -> bool {
    text.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

pub fn scope_table(state_root: &Path) -> Vec<(String, String)> {
    RegistryLens::new(state_root).scope_table()
}

fn absolute_cwd(cwd: &str) -> Option<String> {
    let path = Path::new(cwd);
    if !path.is_absolute() || cwd.contains('\0') {
        return None;
    }
    // Do not realpath, stat, or open the caller's cwd: normalize its spelling only.
    let mut clean = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::Normal(name) => clean.push(name),
            Component::ParentDir => { clean.pop(); }
            _ => {}
        }
    }
    clean.into_os_string().into_string().ok()
}

#[cfg(test)]
mod fail_closed_read_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn registry_lens_reads_shared_target_link_and_refuses_dir_link() {
        let dir = std::env::temp_dir().join(format!("g5-scope-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real-registry.json");
        fs::write(
            &real,
            r#"{"projects":{"demo":{"path":"/srv/demo"}}}"#,
        )
        .unwrap();
        symlink(&real, dir.join("registry.json")).unwrap();
        let lens = RegistryLens::new(&dir);
        assert_eq!(
            lens.project_for_cwd("/srv/demo/src").unwrap().as_deref(),
            Some("demo")
        );

        let subdir = dir.join("subdir");
        fs::create_dir_all(&subdir).unwrap();
        fs::remove_file(dir.join("registry.json")).unwrap();
        symlink(&subdir, dir.join("registry.json")).unwrap();
        assert!(lens.read().is_err(), "symlink to directory must stay Unread");
        let _ = fs::remove_dir_all(&dir);
    }
}
