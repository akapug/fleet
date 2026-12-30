
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::filecache::{hold_newest, touch, FileStamp};
use crate::fs::{open_no_follow, read_regular};
use serde_json::Value;

const ORIGIN_URL_CACHE_CAP: usize = 256;
const ORIGIN_URL_BUF_BYTES: usize = 8192;

struct OriginUrlEntry {
    path: PathBuf,
    stamp: FileStamp,
    url: Option<String>,
}

fn origin_url_cache() -> &'static Mutex<Vec<OriginUrlEntry>> {
    static CACHE: OnceLock<Mutex<Vec<OriginUrlEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

pub const HOPS: usize = 4;

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectMatch {
    pub project: String,
    pub key: String,
    pub record: Value,
}

fn realpath_lossy(p: &Path) -> PathBuf { fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) }

pub fn common_gitdir(dir: &Path) -> Option<PathBuf> {
    let real = realpath_lossy(dir);
    let dot_git = real.join(".git");
    if dot_git.is_dir() { return Some(dot_git); }
    if !dot_git.is_file() { return None; }
    let text = String::from_utf8_lossy(&read_regular(&dot_git).ok()?).into_owned();
    let rest = text.strip_prefix("gitdir: ")?;
    let raw = rest.lines().next().unwrap_or("").trim();
    if raw.is_empty() { return None; }
    let gd = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { real.join(raw) };
    let gd = realpath_lossy(&gd);
    let cm = gd.join("commondir");
    if cm.is_file() {
        let rel = String::from_utf8_lossy(&read_regular(&cm).ok()?).into_owned();
        let rel = rel.trim();
        if rel.is_empty() { return None; }
        return Some(realpath_lossy(&gd.join(rel)));
    }
    Some(gd)
}

pub fn origin_url(common_dir: &Path) -> Option<String> {
    let config_path = common_dir.join("config");
    let pre_stamp = FileStamp::of_file(&config_path)?;
    if pre_stamp.settled() {
        let mut cache = origin_url_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|e| e.path == config_path && e.stamp == pre_stamp) {
            let hit = cache[pos].url.clone();
            touch(&mut cache, pos);
            return hit;
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = open_no_follow(&config_path, &mut opts, true).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let open_stamp = FileStamp::from_meta(&meta);
    let mut reader = BufReader::with_capacity(ORIGIN_URL_BUF_BYTES, file);
    let mut raw = Vec::new();
    let mut in_origin = false;
    let mut result = None;
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw).ok()?;
        if n == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&raw);
        let t = text.trim();
        if t.starts_with('[') {
            in_origin = t == "[remote \"origin\"]";
            continue;
        }
        if in_origin {
            if let Some((k, v)) = t.split_once('=') {
                if k.trim() == "url" {
                    let v = v.trim();
                    result = (!v.is_empty()).then(|| v.to_string());
                    break;
                }
            }
        }
    }
    if FileStamp::of_file(&config_path) == Some(open_stamp) {
        let mut cache = origin_url_cache().lock().unwrap_or_else(|e| e.into_inner());
        hold_newest(
            &mut cache,
            ORIGIN_URL_CACHE_CAP,
            OriginUrlEntry { path: config_path, stamp: open_stamp, url: result.clone() },
            |a, b| a.path == b.path,
        );
    }
    result
}

/// Every remote's first url, origin first. A section is a remote only with both `[remote "` and `"]`.
fn remote_urls(common_dir: &Path) -> Vec<(String, String)> {
    let raw = read_regular(&common_dir.join("config")).unwrap_or_default();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut section = None;
    for line in String::from_utf8_lossy(&raw).lines().map(str::trim) {
        if line.starts_with('[') {
            section = line.strip_prefix("[remote \"").and_then(|rest| rest.strip_suffix("\"]")).map(str::to_owned);
        } else if let (Some(name), Some((key, url))) = (&section, line.split_once('=')) {
            if key.trim() == "url" && !url.trim().is_empty() && !out.iter().any(|(held, _)| held == name) {
                let at = if name == "origin" { 0 } else { out.len() };
                out.insert(at, (name.clone(), url.trim().to_owned()));
            }
        }
    }
    out
}

/// What a registered checkout is known by: its origin; with none, every remote it has; with no remote, its git folder.
fn addresses(real: &Path) -> Vec<String> {
    let Some(common) = common_gitdir(real) else { return vec![real.to_string_lossy().into_owned()] };
    let urls = match origin_url(&common) {
        Some(url) => vec![url],
        None => remote_urls(&common).into_iter().map(|(_, url)| url).collect(),
    };
    let known: Vec<String> = urls.iter().map(|u| normalize_remote(u)).filter(|n| !n.is_empty()).collect();
    if known.is_empty() { vec![common.to_string_lossy().into_owned()] } else { known }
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

/// The address a project is known by, whichever of its addresses `url` is (projects.same_address): what two remotes are
/// compared by. An address that is asked, shown or followed is [`plain_address`].
pub fn normalize_remote(url: &str) -> String {
    crate::same_address::SameAddress::here().first(plain_address(url))
}

pub fn plain_address(url: &str) -> String {
    let mut u = url.trim().to_string();
    if u.is_empty() { return String::new(); }
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = u.strip_prefix(scheme) { u = rest.to_string(); break; }
    }
    if let Some(host_path) = scp_remote(&u) { u = host_path; }
    // A user name stands before the first `/`. An `@` behind it is part of the path, and the host stays.
    let host_end = u.find('/').unwrap_or(u.len());
    if let Some(at) = u[..host_end].rfind('@') { u.drain(..=at); }
    if u.starts_with('/') || u.starts_with('.') || u.starts_with('~') {
        u = realpath_lossy(Path::new(&expanduser(&u))).to_string_lossy().into_owned();
    }
    u = u.trim_end_matches('/').to_string();
    if let Some(stripped) = u.strip_suffix(".git") { u = stripped.to_string(); }
    u.to_lowercase()
}

use crate::json::truthy as py_truthy;

pub fn project_identity(root: &Path) -> String {
    let real = realpath_lossy(root);
    let common = common_gitdir(&real);
    let norm = common.as_deref().and_then(origin_url).map(|u| normalize_remote(&u)).unwrap_or_default();
    if !norm.is_empty() { return norm; }
    if let Some(c) = common { return c.to_string_lossy().into_owned(); }
    real.to_string_lossy().into_owned()
}

pub fn project_record_of_projects(root: &Path, projects: &Value, git_only: bool) -> Option<ProjectMatch> {
    let map = projects.as_object()?;
    let mut checkouts: BTreeMap<PathBuf, ProjectMatch> = BTreeMap::new();
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    let rank: std::collections::HashMap<&str, usize> =
        keys.iter().enumerate().map(|(i, k)| (k.as_str(), i)).collect();
    for key in keys {
        let Some(obj) = map[key].as_object() else { continue };
        let Some(path) = obj.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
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
        let matching = |url: &str| {
            let norm = normalize_remote(url);
            checkouts.iter()
                .filter(|(real, _)| !norm.is_empty() && real.is_dir() && addresses(real).contains(&norm))
                .map(|(_, m)| m).collect::<Vec<&ProjectMatch>>()
        };
        // By origin; only when it names no project, by the other remotes. Two projects are never guessed between.
        let origin = common.as_deref().and_then(origin_url);
        let mut same = origin.as_deref().map(&matching).unwrap_or_default();
        let remotes = match &common {
            Some(common) if same.is_empty() => remote_urls(common),
            _ => Vec::new(),
        };
        for (_, url) in &remotes {
            same.extend(matching(url));
        }
        if !same.is_empty() {
            same.sort_by_key(|m| rank.get(m.key.as_str()).copied().unwrap_or(usize::MAX));
            if same.iter().map(|m| m.project.as_str()).collect::<BTreeSet<_>>().len() == 1 { return same.first().copied().cloned(); }
            return None;
        }
        // A clone of a local checkout is followed, by the path as it is spelled (the normalized one is lowercased).
        let next = origin.or_else(|| match remotes.as_slice() {
            [(_, only)] => Some(only.clone()),
            _ => None,
        })?;
        let next = next.trim();
        let next = next.strip_prefix("file://").unwrap_or(next);
        if !Path::new(&plain_address(next)).is_absolute() { return None; }
        let path = expanduser(next);
        let path = path.trim_end_matches('/');
        here = realpath_lossy(Path::new(path.strip_suffix(".git").unwrap_or(path)));
    }
    None
}

pub fn project_of(root: &Path, registry: &Path) -> Result<Option<String>, String> {
    let bytes = match crate::filecache::read_bounded(registry, 16 << 20) {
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

    /// danger: money: a checkout of a registered project that reads as no project's, by what its remote is called.
    #[test]
    fn a_project_is_found_whatever_its_remote_is_called() {
        let scratch = Scratch::new();
        let checkout = |dir: &str, config: &str| {
            let at = scratch.0.join(dir);
            fs::create_dir_all(at.join(".git")).unwrap();
            fs::write(at.join(".git/config"), config).unwrap();
            at
        };
        let remote = |name: &str, url: &str| format!("[remote \"{name}\"]\n\turl = {url}\n");
        let (gt, other) = ("https://example.invalid/o/good.git", "https://example.invalid/o/other.git");
        let good = checkout("Good", &remote("github", gt));
        let projects = serde_json::json!({
            "good": {"path": good.clone(), "kind": "git"},
            "other": {"path": checkout("other", &remote("origin", other)), "kind": "git"},
        });
        let found = |dir: &Path| project_record_of_projects(dir, &projects, true).map(|m| m.project);
        let submodule = format!("{}[submodule \"lib\"]\n\turl = {other}\n", remote("github", gt));
        for (dir, config) in [
            ("store", remote("origin", gt)),
            ("clone", remote("github", gt)),
            ("beside", remote("origin", "https://example.invalid/me/fork.git") + &remote("up", gt)),
            ("submodule", submodule),
            ("local", remote("origin", good.to_str().unwrap())),
            ("by-file-address", remote("origin", &format!("file://{}", good.display()))),
        ] {
            assert_eq!(found(&checkout(dir, &config)).as_deref(), Some("good"), "{dir}");
        }
        assert_eq!(found(&checkout("two", &(remote("a", gt) + &remote("b", other)))), None);
    }

    /// danger: stuck: routeread::origin_url reads the entire ~862 KiB .git/config uncached on every call
    /// across /landed, /signing, hooks, and landmeter instead of streaming to [remote "origin"] and caching settled stamps.
    #[cfg(target_os = "linux")]
    #[test]
    fn origin_url_streams_prefix_and_caches_settled_config() {
        let scratch = Scratch::new();
        let common = scratch.0.join("repo/.git");
        fs::create_dir_all(&common).unwrap();
        let mut cfg = String::from(
            "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://github.com/example/big-repo.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
        );
        for i in 0..8000 {
            cfg.push_str(&format!("[branch \"lane/item-{i:05}\"]\n\tremote = origin\n\tmerge = refs/heads/main\n"));
        }
        assert!(cfg.len() > 512 * 1024, "fixture must exceed 512 KiB");
        let cfg_path = common.join("config");
        fs::write(&cfg_path, &cfg).unwrap();

        // Cold/unsettled call must stream only the prefix containing [remote "origin"] (< 32 KiB), not all >512 KiB.
        let r0 = crate::proc::thread_read_bytes().expect("thread_read_bytes");
        let got_cold = origin_url(&common);
        let cold_read = crate::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert_eq!(got_cold.as_deref(), Some("https://github.com/example/big-repo.git"));
        assert!(
            cold_read < 32 * 1024,
            "cold origin_url read {cold_read} B on a {} B config (expected < 32 KiB streaming prefix)",
            cfg.len()
        );

        // Once settled past the 2 s racy window, repeat calls must hit the stamp cache with ~0 B read.
        let _clk = crate::time::advance_test_clock(std::time::Duration::from_secs(5));
        let _ = origin_url(&common); // seed settled cache
        let r1 = crate::proc::thread_read_bytes().unwrap();
        for _ in 0..8 {
            assert_eq!(origin_url(&common).as_deref(), Some("https://github.com/example/big-repo.git"));
        }
        let warm_read = crate::proc::thread_read_bytes().unwrap().saturating_sub(r1);
        assert!(
            warm_read < 4096,
            "8 warm settled origin_url calls read {warm_read} B (expected < 4 KiB)"
        );

        // Overwriting config (e.g. changing remote URL or clearing it) must invalidate immediately.
        let updated = cfg.replace("https://github.com/example/big-repo.git", "https://github.com/example/moved-repo.git");
        fs::write(&cfg_path, &updated).unwrap();
        assert_eq!(origin_url(&common).as_deref(), Some("https://github.com/example/moved-repo.git"));

        // Empty url inside [remote "origin"] must return None rather than scanning onward.
        fs::write(&cfg_path, "[remote \"origin\"]\n\turl =   \n\turl = https://github.com/example/second.git\n").unwrap();
        assert_eq!(origin_url(&common), None);

        // Symlinked config must still be refused (open_no_follow parity with read_regular).
        let link_common = scratch.0.join("link-repo/.git");
        fs::create_dir_all(&link_common).unwrap();
        std::os::unix::fs::symlink(&cfg_path, link_common.join("config")).unwrap();
        assert_eq!(origin_url(&link_common), None);
    }
}
