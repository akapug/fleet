//! Pure shared land helpers: checkout/git identity, trunk declaration, settings override reads,
//! stat-keyed config caches, state directory resolution, rung line classifiers, and live lane holder.

use super::git;
use fleetd_infra::fs::{read_regular, rename_in_dir_noreplace, replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::same_address::SameAddress;
pub use fleetd_infra::shell::quote as shell_quote;
use fleetd_infra::tail::StatKey;
use fleetd_infra::text::repr as py_repr;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const RC_REFUSED: i32 = 1;
pub const RC_USAGE: i32 = 2;

/// What a land or meter call printed and its exit code.
#[derive(Debug, Default)]
pub struct Answer {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub rc: i32,
}

pub fn announce_exit(rc: i32, spelling: &str) -> String {
    let why = match rc {
        RC_USAGE => "USAGE, nothing ran",
        RC_REFUSED => "REFUSED, this run did not land",
        _ => "this run did not succeed",
    };
    format!(
        "{spelling}: exit status {rc} ({why}). A piped reader (`fleet land ... | tail`, or a background task's log tailed after it) sees the pipeline's own status 0, not this one: read THIS line, never a pipe's exit code"
    )
}

/// The job client of the running release: `<release>/entry-points/fab` beside this program's `bin/`.
pub(crate) fn release_fab() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.parent()?.join("entry-points").join("fab"))
}

/// The fab client's last JSON object on stdout. `fab build --json` prints one line, but `fab job wait` and `fab job get`
/// print the job pretty, one key per line: the object read from the last line that opens one at column 0 to the end.
pub(crate) fn last_json(out: &str) -> Option<Map<String, Value>> {
    let lines: Vec<&str> = out.lines().collect();
    (0..lines.len()).rev().filter(|&i| lines[i].starts_with('{')).find_map(|i| {
        serde_json::from_str::<Value>(lines[i..].join("\n").trim()).ok().and_then(|v| v.as_object().cloned())
    })
}

pub(crate) fn now() -> f64 {
    fleetd_infra::time::unix_now_ns()
        .map(|ns| (ns as f64) / 1e9)
        .unwrap_or(0.0)
}

/// The fab or fleet home's host override (`<home>/_global/settings.json`, `{key: value}`), the land's and the keeper's one read of it; a file that does not read is every default.
pub(crate) fn override_doc(fab_home: &Path) -> Map<String, Value> {
    let raw: Map<String, Value> = std::fs::read(fab_home.join("_global").join("settings.json"))
        .ok()
        .and_then(|raw| fleetd_infra::json::decode(&raw).ok())
        .unwrap_or_default();
    if raw.is_empty() {
        return raw;
    }
    let mut doc = fleetd_infra::settings_until::until_view(&raw, now());
    for catalog in [
        fleetd_infra::tree_text!(include_str!("../../../fleetd-store/src/settings/shipped_fab.json")),
        fleetd_infra::tree_text!(include_str!("../../../fleetd-store/src/settings/shipped_fleet.json")),
    ] {
        fleetd_infra::settings_keyed::merge_shipped(&mut doc, catalog);
    }
    doc
}

pub(crate) fn over<'a>(doc: &'a Map<String, Value>, key: &str, at: f64) -> Option<&'a Value> {
    fleetd_infra::settings_until::over(doc, key, at)
}

/// Configured `land.fabd_state_root` (from `<fab home>/_global/settings.json`), else `FABD_STATE_ROOT`, when absolute.
pub fn fabd_state_root(fab_home: &Path) -> Option<PathBuf> {
    let doc = override_doc(fab_home);
    over(&doc, "land.fabd_state_root", now())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| Path::new(p).is_absolute())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("FABD_STATE_ROOT").map(PathBuf::from).filter(|p| p.is_absolute()))
}

pub(crate) fn rung_running(line: &str) -> bool {
    if line.starts_with("fab-run: node admission acquired") {
        return true;
    }
    let Some(rest) = line.strip_prefix("fab: job ") else { return false };
    let Some((job, tail)) = rest.split_once(':') else { return false };
    !job.is_empty()
        && !job.contains(char::is_whitespace)
        && tail.strip_prefix(" RUNNING").is_some_and(|after| after.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')))
}

pub(crate) fn rung_queued(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("fab: job ") else { return false };
    let Some((job, tail)) = rest.split_once(' ') else { return false };
    let job = job.strip_suffix(':').unwrap_or(job);
    if job.is_empty() || job.contains(char::is_whitespace) {
        return false;
    }
    ["ACCEPTED", "DISPATCHED"].iter().any(|stage| {
        tail.strip_prefix(stage).is_some_and(|after| after.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')))
    })
}

// ------------------------------------------------------------------------------------------- the checkout, from its files

/// os.path.realpath: links resolved as far as the path exists, the rest kept as spelled.
pub fn realpath(p: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(p) {
        return real;
    }
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if parent != p => realpath(parent).join(name),
        _ => p.to_owned(),
    }
}

/// The working tree `where_` is in: the nearest directory holding a .git entry.
pub(crate) fn checkout_root(where_: &Path) -> Option<PathBuf> {
    let mut here = realpath(where_);
    loop {
        if here.join(".git").exists() {
            return Some(here);
        }
        if !here.pop() {
            return None;
        }
    }
}

/// Upper bound on small Git and hook metadata files read directly.
pub(crate) const LANDER_META_READ_CAP: u64 = 1 << 20;
/// Upper bound on `<fleet home>/_global/registry.json`.
const LANDER_REGISTRY_READ_CAP: u64 = 16 << 20;

/// Read a small UTF-8 regular file without following a final symlink or hanging on a FIFO.
pub(crate) fn read_small_text(path: &Path) -> std::io::Result<String> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, LANDER_META_READ_CAP, false)?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The checkout's own git dir (a linked worktree's private one).
pub(crate) fn git_dir(checkout: &Path) -> Option<PathBuf> {
    let dot = checkout.join(".git");
    let meta = std::fs::metadata(&dot).ok()?;
    if meta.is_dir() {
        return Some(dot);
    }
    let text = read_small_text(&dot).ok()?;
    let gitdir = git::py_strip(text.strip_prefix("gitdir: ")?.lines().next()?).to_owned();
    let path = PathBuf::from(&gitdir);
    Some(realpath(&if path.is_absolute() { path } else { checkout.join(path) }))
}

pub(crate) fn common_gitdir(checkout: &Path) -> Option<PathBuf> {
    let gitdir = git_dir(checkout)?;
    match read_small_text(&gitdir.join("commondir")) {
        Ok(rel) => Some(realpath(&gitdir.join(git::py_strip(&rel)))),
        Err(e) if e.kind() == ErrorKind::NotFound => Some(gitdir),
        Err(_) => None,
    }
}

pub fn project_root(where_: &Path) -> PathBuf {
    let Some(checkout) = checkout_root(where_) else { return where_.to_owned() };
    match common_gitdir(&checkout) {
        Some(common) if common.file_name().is_some_and(|n| n == ".git") => common.parent().map(Path::to_owned).unwrap_or(checkout),
        _ => checkout,
    }
}

const CONFIG_CACHE_MAX: usize = 32;

#[derive(Clone, Default)]
pub(crate) struct TrunkConfig {
    pub(crate) fab: [Vec<String>; 3],
    pub(crate) fleet_legacy: [Vec<String>; 3],
    pub(crate) remote_origin_url: Option<String>,
    /// The file is there, or may be, and did not read: what it names is unknown, not absent.
    unread: bool,
}

impl TrunkConfig {
    fn unread() -> TrunkConfig {
        TrunkConfig { unread: true, ..TrunkConfig::default() }
    }
}

type TrunkConfigEntry = (StatKey, TrunkConfig);
type PackedRefsEntry = (StatKey, BTreeMap<String, bool>);
type OverrideDocEntry = (StatKey, Arc<Map<String, Value>>);

static TRUNK_CONFIG_CACHE: Mutex<BTreeMap<PathBuf, TrunkConfigEntry>> = Mutex::new(BTreeMap::new());
static PACKED_REFS_CACHE: Mutex<BTreeMap<PathBuf, PackedRefsEntry>> = Mutex::new(BTreeMap::new());
static OVERRIDE_DOC_CACHE: Mutex<BTreeMap<PathBuf, OverrideDocEntry>> = Mutex::new(BTreeMap::new());

/// own-stamp: the lander's StatKey: its own no-follow stat, compared as a whole
pub(crate) fn stat_no_follow(path: &Path) -> std::io::Result<Option<StatKey>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Ok(Some(StatKey {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
        })),
        Ok(_) => Err(std::io::Error::new(ErrorKind::InvalidInput, "not a regular file")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Stat-keyed read of `<home>/_global/settings.json` (no-follow regular file): absent => empty map, unreadable => Err.
pub(crate) fn cached_override_doc(home: &Path) -> Result<Arc<Map<String, Value>>, String> {
    let path = home.join("_global").join("settings.json");
    let key = match stat_no_follow(&path) {
        Ok(Some(k)) => k,
        Ok(None) => {
            OVERRIDE_DOC_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
            return Ok(Arc::new(Map::new()));
        }
        Err(e) => {
            OVERRIDE_DOC_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    if let Some((cached_key, doc)) = OVERRIDE_DOC_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(&path) {
        if *cached_key == key {
            return Ok(Arc::clone(doc));
        }
    }
    let raw = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Arc::new(Map::new())),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc = Arc::new(
        fleetd_infra::json::decode::<Map<String, Value>>(&raw)
            .map_err(|e| format!("{}: {e}", path.display()))?,
    );
    let mut cache = OVERRIDE_DOC_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if !cache.contains_key(&path) && cache.len() >= CONFIG_CACHE_MAX {
        if let Some(first) = cache.keys().next().cloned() {
            cache.remove(&first);
        }
    }
    cache.insert(path, (key, Arc::clone(&doc)));
    Ok(doc)
}

/// Parse all six trunk declaration keys and `remote.origin.url` from `<common>/config` in ONE pass, cached by `(path, StatKey)`.
pub(crate) fn trunk_config_in(common: &Path) -> TrunkConfig {
    let path = common.join("config");
    let stat = fleetd_infra::tail::stat_key(&path);
    let Ok(Some(key)) = stat else {
        TRUNK_CONFIG_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
        return if stat.is_err() { TrunkConfig::unread() } else { TrunkConfig::default() };
    };
    if let Some((cached_key, cfg)) = TRUNK_CONFIG_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(&path) {
        if *cached_key == key {
            return cfg.clone();
        }
    }
    let Ok(bytes) = read_regular(&path) else {
        return TrunkConfig::unread();
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut out = TrunkConfig::default();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let mut rest = line;
        if let Some(body) = line.strip_prefix('[') {
            let Some(end) = body.find(']') else { continue };
            let head = &body[..end];
            section = match head.split_once(char::is_whitespace) {
                Some((name, sub)) => format!("{}.{}", name.to_lowercase(), sub.trim().trim_matches('"')),
                None => head.to_lowercase(),
            };
            rest = body[end + 1..].trim();
            if rest.is_empty() {
                continue;
            }
        }
        if section != "fab" && section != "fleet" && section != "remote.origin" {
            continue;
        }
        let (k, value) = match rest.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => (rest, "true"),
        };
        let value = value.split(" #").next().unwrap_or(value).trim();
        let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        let kl = k.to_lowercase();
        match (section.as_str(), kl.as_str()) {
            ("fab", "trunkref") => out.fab[0].push(value.to_owned()),
            ("fab", "trunkremote") => out.fab[1].push(value.to_owned()),
            ("fab", "trunkurl") => out.fab[2].push(value.to_owned()),
            ("fleet", "trunkref") => out.fleet_legacy[0].push(value.to_owned()),
            ("fleet", "trunkremote") => out.fleet_legacy[1].push(value.to_owned()),
            ("fleet", "trunkurl") => out.fleet_legacy[2].push(value.to_owned()),
            ("remote.origin", "url") if out.remote_origin_url.is_none() => {
                out.remote_origin_url = Some(value.to_owned());
            }
            _ => {}
        }
    }
    let mut cache = TRUNK_CONFIG_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if !cache.contains_key(&path) && cache.len() >= CONFIG_CACHE_MAX {
        if let Some(first) = cache.keys().next().cloned() {
            cache.remove(&first);
        }
    }
    cache.insert(path, (key, out.clone()));
    out
}

pub(crate) fn trunk_config_of(where_: &Path) -> TrunkConfig {
    let Some(common) = checkout_root(where_).and_then(|c| common_gitdir(&c)) else {
        return TrunkConfig::unread();
    };
    trunk_config_in(&common)
}

fn ref_exists(where_: &Path, name: &str) -> bool {
    let Some(common) = checkout_root(where_).and_then(|c| common_gitdir(&c)) else { return false };
    if common.join(name).is_file() {
        return true;
    }
    let packed = common.join("packed-refs");
    let Ok(Some(key)) = fleetd_infra::tail::stat_key(&packed) else {
        PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&packed);
        return false;
    };
    {
        let cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((cached_key, seen)) = cache.get(&packed) {
            if *cached_key == key {
                if let Some(&hit) = seen.get(name) {
                    return hit;
                }
            }
        }
    }
    let found = matches!(
        fleetd_infra::revlist_cache::lookup_packed_ref_status(&common, name),
        fleetd_infra::revlist_cache::PackedRefStatus::Resolved(_)
    );
    let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let reset = cache.get(&packed).is_some_and(|(k, _)| *k != key);
    if reset {
        cache.remove(&packed);
    }
    if !cache.contains_key(&packed) && cache.len() >= CONFIG_CACHE_MAX {
        if let Some(first) = cache.keys().next().cloned() {
            cache.remove(&first);
        }
    }
    let entry = cache.entry(packed).or_insert_with(|| (key, BTreeMap::new()));
    if entry.1.len() < 64 {
        entry.1.insert(name.to_owned(), found);
    }
    found
}

pub(crate) fn base_branch(where_: &Path) -> String {
    if ref_exists(where_, "refs/heads/main") {
        return "main".into();
    }
    let symbolic = checkout_root(where_)
        .and_then(|c| common_gitdir(&c))
        .and_then(|common| read_small_text(&common.join("refs/remotes/origin/HEAD")).ok());
    if let Some(name) = symbolic.as_deref().map(git::py_strip).and_then(|t| t.strip_prefix("ref: refs/remotes/origin/")) {
        if !name.is_empty() && !name.contains('\n') {
            return name.to_owned();
        }
    }
    if ref_exists(where_, "refs/heads/master") || ref_exists(where_, "refs/remotes/origin/master") {
        return "master".into();
    }
    "main".into()
}

/// git check-ref-format's rules for one branch name, as far as a trunk declaration can break them.
fn branch_ok(b: &str) -> bool {
    !b.is_empty()
        && !b.starts_with(['-', '/', '.'])
        && !b.ends_with(['/', '.'])
        && !b.ends_with(".lock")
        && !b.contains("..")
        && !b.contains("@{")
        && !b.contains("//")
        && !b.chars().any(|c| c.is_control() || " ~^:?*[\\".contains(c))
}

pub fn trunk_of(where_: &Path) -> Result<(String, String), String> {
    let (remote, destination) = trunk_declaration(where_)?;
    if remote == "." {
        return Err(local_trunk(where_, &destination));
    }
    Ok((remote, destination))
}

/// Why nothing lands here, and the command after which it does, where the repository has a remote to land on.
fn local_trunk(where_: &Path, destination: &str) -> String {
    let why = "this repository declares its trunk local (fab.trunkRemote is .)";
    let listed = git::run(where_, &["remote"], Duration::from_secs(10), &[]);
    let remotes: Vec<&str> = listed.out.split_whitespace().filter(|_| listed.ok()).collect();
    let cure = |remote: &str| format!("git -C {} config --local fab.trunkRemote {remote}", fleetd_infra::shell::quote(&where_.to_string_lossy()));
    let to = match remotes.as_slice() {
        [] => return format!("{why} and has no remote, and `fleet land` lands by a push to one. Next: land on local {destination} by a plain merge there"),
        [one] => one,
        many if many.contains(&"origin") => "origin",
        many => return format!("{why}, and `fleet land` lands by a push to a remote. It has {}. Next: {}", many.join(", "), cure("ONE_OF_THEM")),
    };
    format!("{why}, and `fleet land` lands by a push to a remote, such as this one's {to}. Next, if {destination} belongs on {to}: {}", cure(to))
}

/// The trunk's remote and branch as declared, the remote "." for a trunk the repository keeps local (a revert moves that
/// branch in place), or why the declaration names none.
pub(crate) fn trunk_declaration(where_: &Path) -> Result<(String, String), String> {
    let (remote, destination, _) = declared_parts(where_);
    let unsafe_name = |s: &str| s.starts_with('-') || s.chars().any(|c| c.is_whitespace() || (c as u32) < 32);
    if remote == "." {
        return Ok((remote, destination));
    }
    if unsafe_name(&remote) || remote.is_empty() {
        return Err(format!("the trunk's remote {} is not a safe git remote name", py_repr(&remote)));
    }
    if destination.is_empty() || unsafe_name(&destination) {
        return Err(format!("the trunk's branch {} is not a safe git branch name", py_repr(&destination)));
    }
    Ok((remote, destination))
}

/// The remote and branch this repository itself names as its trunk, the remote "." for a local one, or None where it names
/// none. Never a guess: a config that does not read, a key that stands twice and a value that is no name are each why.
pub(crate) fn named_trunk(where_: &Path) -> Result<Option<(String, String)>, String> {
    let cfg = trunk_config_of(where_);
    if cfg.unread {
        return Err("this repository's git config does not read, so the trunk it names is unknown".into());
    }
    let (remote, branch, error) = declared_parts(where_);
    if let Some(why) = error {
        return Err(why);
    }
    let [reference, named, _] = if cfg.fab.iter().all(Vec::is_empty) { &cfg.fleet_legacy } else { &cfg.fab };
    if named.is_empty() && reference.iter().all(|r| git::py_strip(r).is_empty()) {
        return Ok(None);
    }
    if named.iter().any(|r| git::py_strip(r).is_empty()) {
        return Err("fab.trunkRemote is empty".into());
    }
    // A remote such as ../heads would make the tracking ref a local branch.
    if remote != "." && !(branch_ok(&remote) && branch_ok(&branch)) {
        return Err(format!("the trunk's remote {} and branch {} make no tracking ref", py_repr(&remote), py_repr(&branch)));
    }
    Ok(Some((remote, branch)))
}

pub fn trunk_destination(where_: &Path) -> String {
    format!("refs/heads/{}", declared_parts(where_).1)
}

/// The declared trunk's (remote, branch, why it does not read): the remote "" when it does not, "." for a local trunk.
fn declared_parts(where_: &Path) -> (String, String, Option<String>) {
    let cfg = trunk_config_of(where_);
    let current = if cfg.fab.iter().all(Vec::is_empty) { &cfg.fleet_legacy } else { &cfg.fab };
    let names = ["fab.trunkRef", "fab.trunkRemote", "fab.trunkUrl"];
    let mut values: Vec<Option<String>> = Vec::new();
    let mut error = None;
    for (i, v) in current.iter().enumerate() {
        match v.len() {
            0 => values.push(None),
            1 => values.push(Some(git::py_strip(&v[0]).to_owned())),
            n => {
                error.get_or_insert(format!("{} is ambiguous: it holds {n} values", names[i].to_lowercase()));
                values.push(None);
            }
        }
    }
    let (declared_ref, declared_remote) = (values[0].clone(), values[1].clone());
    let mut branch = None;
    let mut named = String::new();
    if error.is_none() {
        if let Some(r) = declared_ref.as_deref().filter(|r| !r.is_empty()) {
            let b = if let Some(b) = r.strip_prefix("refs/heads/") {
                b.to_owned()
            } else if let Some(rest) = r.strip_prefix("refs/remotes/") {
                let (n, b) = rest.split_once('/').unwrap_or((rest, ""));
                named = n.to_owned();
                b.to_owned()
            } else if !r.contains('/') && !r.starts_with("refs") {
                r.to_owned()
            } else {
                String::new()
            };
            if b.is_empty() || !branch_ok(&b) {
                error = Some(format!("fab.trunkRef {r:?} names no branch"));
            } else {
                branch = Some(b);
            }
        }
    }
    let declared = error.is_none() && (declared_ref.as_deref().is_some_and(|r| !r.is_empty()) || declared_remote.is_some());
    let destination = match (&error, declared, &branch) {
        (None, false, _) if ref_exists(where_, "refs/remotes/origin/main") => "main".to_owned(),
        (None, true, Some(b)) => b.clone(),
        _ => base_branch(where_),
    };
    let remote = if error.is_some() {
        String::new()
    } else if !declared {
        "origin".into()
    } else {
        let r = declared_remote.unwrap_or_default();
        if r == "." {
            ".".into()
        } else if !r.is_empty() {
            r
        } else if !named.is_empty() {
            named
        } else {
            "origin".into()
        }
    };
    (remote, destination, error)
}

// ------------------------------------------------------------------------------------------- where the record lives

pub(crate) fn normalize_remote(url: &str) -> String {
    let mut u = git::py_strip(url).to_owned();
    if u.is_empty() {
        return u;
    }
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = u.strip_prefix(scheme) {
            u = rest.to_owned();
            break;
        }
    }
    if let Some((user, rest)) = u.split_once('@') {
        if !user.is_empty() && user.chars().all(|c| c.is_alphanumeric() || "_.+-".contains(c)) {
            if let Some((host, path)) = rest.split_once(':') {
                if !host.contains('/') {
                    u = format!("{host}/{path}");
                }
            }
        }
    }
    if let Some(i) = u.rfind('@') {
        u = u[i + 1..].to_owned();
    }
    if u.starts_with(['/', '.', '~']) {
        let home = std::env::var("HOME").unwrap_or_default();
        let expanded = if u == "~" { home } else if let Some(r) = u.strip_prefix("~/") { format!("{}/{r}", home.trim_end_matches('/')) } else { u };
        u = realpath(Path::new(&expanded)).to_string_lossy().into_owned();
    }
    let u = u.trim_end_matches('/');
    u.strip_suffix(".git").unwrap_or(u).to_lowercase()
}

pub fn project_identity(root: &Path) -> String {
    let real = realpath(root);
    match common_gitdir(&real) {
        Some(common) => {
            let url = trunk_config_in(&common).remote_origin_url.unwrap_or_default();
            let norm = if url.is_empty() { String::new() } else { SameAddress::here().first(normalize_remote(&url)) };
            if norm.is_empty() { common.to_string_lossy().into_owned() } else { norm }
        }
        None => real.to_string_lossy().into_owned(),
    }
}

/// The state dir a project's land record, meter and train width share: `<fab home>/<keyed project>/.state/landfast`.
pub fn state_dir_path(fab_home: &Path, fleet_home: &Path, root: &Path) -> PathBuf {
    repo_state_dir(fab_home, &train_root(root, fleet_home)).join(".state").join("landfast")
}

pub fn repo_state_dir(fab_home: &Path, root: &Path) -> PathBuf {
    let base = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let digest = fleetd_infra::crypto::sha256_hex(project_identity(root).as_bytes());
    let keyed = fab_home.join(format!("{base}-{}", &digest[..8]));
    if keyed.is_dir() {
        return keyed;
    }
    let legacy = fab_home.join(&base);
    if !legacy.is_dir() {
        return keyed;
    }
    match read_small_text(&legacy.join(".repo-id")) {
        Err(e) if e.kind() == ErrorKind::NotFound => legacy,
        Ok(owner) if !owner.trim().is_empty() && owner.trim() == project_identity(root) => legacy,
        _ => keyed,
    }
}

pub(crate) fn train_root(root: &Path, fleet_home: &Path) -> PathBuf {
    let mut real = realpath(root);
    if let Some(common) = checkout_root(&real).and_then(|c| common_gitdir(&c)) {
        if common.file_name().is_some_and(|n| n == ".git") {
            if let Some(parent) = common.parent() {
                real = parent.to_owned();
            }
        }
    }
    let paths = registered(fleet_home);
    if paths.contains(&real) {
        return real;
    }
    let mine = project_identity(&real);
    let same: Vec<&PathBuf> = paths.iter().filter(|p| p.is_dir() && project_identity(p) == mine).collect();
    match same.as_slice() {
        [one] => (*one).clone(),
        _ => real,
    }
}

pub(crate) fn registered(fleet_home: &Path) -> Vec<PathBuf> {
    let path = fleet_home.join("_global").join("registry.json");
    let Ok(target) = fleetd_infra::fs::shared_target(&path) else { return Vec::new() };
    let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&target, LANDER_REGISTRY_READ_CAP, false) else { return Vec::new() };
    let Ok(doc) = serde_json::from_slice::<Value>(&raw) else { return Vec::new() };
    let rows: Vec<&Value> = match doc.get("projects") {
        Some(Value::Object(m)) => m.values().collect(),
        Some(Value::Array(a)) => a.iter().collect(),
        _ => Vec::new(),
    };
    rows.into_iter()
        .filter_map(|r| r.get("path").and_then(Value::as_str))
        .map(|p| {
            let home = std::env::var("HOME").unwrap_or_default();
            let p = if let Some(r) = p.strip_prefix("~/") { format!("{}/{r}", home.trim_end_matches('/')) } else { p.to_owned() };
            realpath(Path::new(&p))
        })
        .collect()
}

// ------------------------------------------------------------------------------------------- live lane holder

pub(in crate::land) fn live_claim_holder(where_: &Path, bare: &str, book: Result<PathBuf, String>) -> Result<Option<(String, Option<String>)>, String> {
    let unread = |why: String| format!("the claims ledger did not read ({why})");
    let raw = match read_regular(&book.map_err(unread)?) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unread(e.to_string())),
    };
    let doc: Map<String, Value> = fleetd_infra::json::decode(&raw).map_err(|e| unread(format!("claim state is unreadable: {e}")))?;
    let repo = project_root(where_).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let Some(row) = doc.get(&format!("worktree:{repo}:{bare}")).filter(|row| fleetd_infra::claimsbook::live(row, now())) else { return Ok(None) };
    let word = |key: &str| row.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    Ok(word("holder").map(|holder| (holder, word("session"))))
}

/// Whose lane this branch is now, by its live claim.
pub(in crate::land) fn lane_holder(where_: &Path, branch: &str, book: Result<PathBuf, String>) -> Result<Option<String>, String> {
    Ok(live_claim_holder(where_, branch.strip_prefix("lane/").unwrap_or(branch), book)?.map(|(holder, _)| holder))
}

/// Fleet's own state, private as every other ledger of the estate (traintickets' PRIVATE, the gate ledger's rows).
const STATE_MODE: ReplaceOptions = ReplaceOptions { mode: 0o600 };

/// Publish `bytes` at `path`, whole or not at all, and durable: the staged file is synced before it is renamed over
/// `path`, and the folder that names it is synced after. A hand-rolled `fs::write` beside `fs::rename` is atomic to a
/// reader of a living system and says nothing to the disk, so a power loss leaves the name pointing at an empty file.
/// This is the one place the estate's state is published, so that no writer can forget the sync again.
pub(super) fn publish_state(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_atomic(path, bytes, STATE_MODE).map_err(|e| match e {
        ReplaceError::NotPublished(e) | ReplaceError::PublishedButNotSynced(e) => e,
    })
}

/// Move a folder that was filled beside `rounds` into its own name, and sync `rounds` so the name itself survives a
/// power loss. The files within it are synced by [`publish_state`] before this.
pub(super) fn publish_dir(rounds: &Path, from: &str, to: &str) -> std::io::Result<()> {
    rename_in_dir_noreplace(rounds, from.as_ref(), to.as_ref())
}
