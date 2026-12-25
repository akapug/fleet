//! A repository's metadata read from its own files, with no git process (PLAN.md "SPAWN COST IS A GATE": git goes
//! through a library or one long-lived helper, never a fork per question). The kept-git layer (crate::kept) asks here
//! before it starts git. Measured on a cold `fab work list --repo R --json` over a one-commit repository (the staging
//! task-verbs step, 7 resident processes against a budget of 0): the board asked git exactly seven questions of the
//! repository's metadata, and each is answered here from the files git itself would read:
//!
//! - `worktree list --porcelain -z`: the main worktree and each `<common>/worktrees/<id>`, linked ones by path;
//! - `config --local -z --list`: `<common>/config` in git's grammar;
//! - `rev-parse --verify -q REF` and `show-ref --verify --quiet|--hash REF`: a loose ref, else `packed-refs`;
//! - `check-ref-format REF`: git's refname rules;
//! - `remote`: the remotes the repository's config names;
//! - `rev-parse --abbrev-ref --symbolic-full-name REF`: git's shortest unambiguous spelling.
//!
//! Each answer is git's own bytes, or None: a shape this reader does not hold whole is declined and git answers it. A
//! decline is never wrong; an answer that differs from git's is, and tests/gitfiles.rs holds every answer to git's on the
//! same repositories. Declined: a repository named through the environment, one this user does not own, any
//! `extensions.*` except `worktreeConfig` without a worktree file and format-0 `worktreePruneExpire`,
//! `core.bare`, `core.worktree`, an include, a
//! config git would refuse or this grammar does not hold, a legacy remotes file, a remote or ambiguity setting in the
//! global or system config, a per-worktree ref, a symbolic ref where a branch is asked, a relative or prunable linked
//! worktree, an object store with alternates, a link where a file is read, and any file past `work.git_file_bytes`
//! (0 declines everything: the rollback).

use crate::git::{How, Ran};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use fleetd_infra::filecache::FileStamp;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The environment that points git at another repository, store, namespace or config (vcs.rs SELECTION_ENV and the
/// rest git reads for these questions): set in the resident, it declines every answer.
const STEERING_ENV: [&str; 19] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_NAMESPACE", "GIT_PREFIX", "GIT_CONFIG",
    "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_ALTERNATE_REFS", "GIT_REPLACE_REF_BASE", "GIT_CEILING_DIRECTORIES",
    "GIT_REF_PARANOIA", "GIT_TEST_DEFAULT_REF_FORMAT", "GIT_DEFAULT_REF_FORMAT", "GIT_CONFIG_KEY_0",
];
/// git refs.c ref_rev_parse_rules, the spellings a short name expands to.
const RULES: [(&str, &str); 6] =
    [("", ""), ("refs/", ""), ("refs/tags/", ""), ("refs/heads/", ""), ("refs/remotes/", ""), ("refs/remotes/", "/HEAD")];
/// Symbolic refs followed before a ref reads as broken (git SYMREF_MAXDEPTH).
const SYMREF_DEPTH: usize = 5;
const ZERO: &str = "0000000000000000000000000000000000000000";

/// git's answer to `git -C cwd ARGS` read from the repository's files, or None to let git answer. `cap` bounds every
/// file read (`work.git_file_bytes`).
pub fn answer(cwd: &Path, args: &[&str], how: How, cap: usize) -> Option<Ran> {
    if cap == 0 || how.stdin.is_some() || has_steering_env(how) {
        return None;
    }
    if let ["check-ref-format", name] = args {
        if !std::fs::metadata(cwd).is_ok_and(|m| m.is_dir()) {
            return None;
        }
        return Some(Ran {
            code: if refname_ok(name.as_bytes()) { 0 } else { 1 },
            out: String::new(),
            err: String::new(),
        });
    }
    if let ["config", "--file", file, rest @ ..] = args {
        let (code, out) = answer_config_file(cwd, file, rest, cap)?;
        let out = if how.raw { out } else { out.trim().to_owned() };
        return Some(Ran { code, out, err: String::new() });
    }
    let repo = Repo::open(cwd, cap)?;
    let (code, out) = match args {
        ["worktree", "list", "--porcelain", "-z"] => (0, repo.worktrees()?),
        ["config", ..] => answer_local_config(&repo, args, how)?,
        ["rev-parse", "--verify", "-q", name] if name.starts_with("refs/") => match repo.resolve(name)? {
            Some(sha) => (0, format!("{sha}\n")),
            None => (1, String::new()),
        },
        ["show-ref", "--verify", "--quiet", name] if name.starts_with("refs/") => match repo.resolve(name)? {
            Some(sha) if repo.has_object(&sha)? => (0, String::new()),
            Some(_) => return None,
            None => (1, String::new()),
        },
        ["show-ref", "--verify", "--hash", name] if name.starts_with("refs/") => match repo.resolve(name)? {
            Some(sha) if repo.has_object(&sha)? => (0, format!("{sha}\n")),
            // Unlike --quiet, a missing ref is fatal and Git supplies the diagnostic.
            _ => return None,
        },
        ["remote"] => (0, repo.remotes(how)?),
        ["rev-parse", "--abbrev-ref", "--symbolic-full-name", name] if name.starts_with("refs/") => (0, format!("{}\n", repo.abbrev(name, how)?)),
        _ => return None,
    };
    let out = if how.raw { out } else { out.trim().to_owned() };
    Some(Ran { code, out, err: String::new() })
}

const LANES_RECORD_PATTERN: &str = r"^branch\.lane/(.+)\.(fabtask|fleettask|fabtaskcorrection|fleettaskcorrection)$";
const RETIRE_FILTER_ATTR_PATTERN: &str = r"^(filter\.(lfs\.|.*\.(clean|process|required)$)|core\.attributesfile$)$";
const RETIRE_FILTER_ATTR_PATTERN_LEGACY: &str = r"^(filter\.(lfs\.|.*\.(clean|process|required)$)|core\.attributesfile$)";

fn has_steering_env(how: How) -> bool {
    STEERING_ENV.iter().any(|k| {
        how.env.iter().any(|(ek, _)| ek == k)
            || (std::env::var_os(k).is_some() && !how.unset.contains(k))
    })
}

fn effective_env_os(name: &str, how: How) -> Option<std::ffi::OsString> {
    if let Some((_, v)) = how.env.iter().rev().find(|(k, _)| *k == name) {
        return Some(std::ffi::OsString::from(v));
    }
    if how.unset.contains(&name) {
        return None;
    }
    std::env::var_os(name)
}

/// Canonical git config key folding: section (before first `.`) and variable name (after last `.`)
/// are ASCII-lowercased; any subsection in between keeps its exact case.
fn fold_config_key(key: &str) -> Option<String> {
    if key.is_empty() || key.starts_with('-') {
        return None;
    }
    let first = key.find('.')?;
    let last = key.rfind('.')?;
    let section = &key[..first];
    let var = &key[last + 1..];
    if section.is_empty() || var.is_empty() {
        return None;
    }
    if first == last {
        Some(format!("{}.{}", section.to_ascii_lowercase(), var.to_ascii_lowercase()))
    } else {
        Some(format!(
            "{}.{}.{}",
            section.to_ascii_lowercase(),
            &key[first + 1..last],
            var.to_ascii_lowercase()
        ))
    }
}

fn has_include_entry(entries: &Entries) -> bool {
    entries
        .iter()
        .any(|(k, _)| k.starts_with("include.") || k.starts_with("includeif."))
}

fn format_config_list(entries: &Entries) -> String {
    entries
        .iter()
        .map(|(k, v)| match v {
            Some(v) => format!("{k}\n{v}\0"),
            None => format!("{k}\0"),
        })
        .collect()
}

fn answer_config_file(cwd: &Path, file: &str, rest: &[&str], cap: usize) -> Option<(i32, String)> {
    if file.is_empty() || file.starts_with('-') || !std::fs::metadata(cwd).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let path = {
        let p = Path::new(file);
        if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
    };
    let entries = load_config(&path, cap)?;
    match rest {
        ["--no-includes", "-z" | "--null", "--list"] => Some((0, format_config_list(&entries))),
        ["-z" | "--null", "--list"] => {
            if has_include_entry(&entries) {
                return None;
            }
            Some((0, format_config_list(&entries)))
        }
        ["--get-regexp", pattern] if *pattern == LANES_RECORD_PATTERN => {
            if has_include_entry(&entries) {
                return None;
            }
            let mut out = String::new();
            let mut matched = false;
            for (k, v) in entries.iter() {
                if k.get(..12).is_some_and(|p| p.eq_ignore_ascii_case("branch.lane/")) {
                    if !k.starts_with("branch.lane/") {
                        // Decline mixed-case `branch.LANE/` so git's REG_ICASE rules decide.
                        return None;
                    }
                    let rest = &k[12..];
                    let Some((name, kind)) = rest.rsplit_once('.') else { continue };
                    if name.is_empty()
                        || !matches!(kind, "fabtask" | "fleettask" | "fabtaskcorrection" | "fleettaskcorrection")
                    {
                        continue;
                    }
                    let val = v.as_deref()?;
                    out.push_str(k);
                    out.push(' ');
                    out.push_str(val);
                    out.push('\n');
                    matched = true;
                }
            }
            Some((if matched { 0 } else { 1 }, out))
        }
        _ => None,
    }
}

fn parse_git_bool(val: Option<&str>) -> Option<&'static str> {
    match val {
        None => Some("true\n"),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some("true\n"),
            "false" | "no" | "off" | "0" | "" => Some("false\n"),
            _ => None,
        },
    }
}

fn answer_local_config(repo: &Repo, args: &[&str], how: How) -> Option<(i32, String)> {
    match args {
        ["config", "--local", "-z" | "--null", "--list"] => Some((0, format_config_list(&repo.config))),
        ["config", "--local", "--get-all", key] => {
            let want = fold_config_key(key)?;
            let mut out = String::new();
            let mut matched = false;
            for (k, v) in repo.config.iter() {
                if *k == want {
                    out.push_str(v.as_deref()?);
                    out.push('\n');
                    matched = true;
                }
            }
            Some((if matched { 0 } else { 1 }, out))
        }
        ["config", "--local", "--get", key] => {
            let want = fold_config_key(key)?;
            let mut last: Option<&Option<String>> = None;
            for (k, v) in repo.config.iter() {
                if *k == want {
                    last = Some(v);
                }
            }
            match last {
                None => Some((1, String::new())),
                Some(v) => Some((0, format!("{}\n", v.as_deref()?))),
            }
        }
        ["config", "--local", "--type=bool", "--get", key] => {
            let want = fold_config_key(key)?;
            let mut last: Option<&Option<String>> = None;
            for (k, v) in repo.config.iter() {
                if *k == want {
                    last = Some(v);
                }
            }
            match last {
                None => Some((1, String::new())),
                Some(v) => Some((0, parse_git_bool(v.as_deref())?.to_owned())),
            }
        }
        ["config", "--name-only", "--get-regexp", pattern]
            if *pattern == RETIRE_FILTER_ATTR_PATTERN || *pattern == RETIRE_FILTER_ATTR_PATTERN_LEGACY =>
        {
            let global_dev_null = effective_env_os("GIT_CONFIG_GLOBAL", how)
                .is_some_and(|v| v == std::ffi::OsStr::new("/dev/null"));
            let no_system = effective_env_os("GIT_CONFIG_NOSYSTEM", how).is_some();
            if !global_dev_null || !no_system {
                return None;
            }
            let mut out = String::new();
            let mut matched = false;
            for (k, _) in repo.config.iter() {
                if k.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("filter.lfs.")) && !k.starts_with("filter.lfs.") {
                    return None;
                }
                let hit = k == "core.attributesfile"
                    || k.starts_with("filter.lfs.")
                    || (k.starts_with("filter.")
                        && k.matches('.').count() >= 2
                        && (k.ends_with(".clean") || k.ends_with(".process") || k.ends_with(".required")));
                if hit {
                    out.push_str(k);
                    out.push('\n');
                    matched = true;
                }
            }
            Some((if matched { 0 } else { 1 }, out))
        }
        _ => None,
    }
}

/// Answer plain `git config --get KEY` or `git config --get-all KEY` in-process when global/system
/// config carries neither includes nor an entry for `KEY`, failing closed to real `git` otherwise.
pub(crate) fn answer_config_get(cwd: &Path, args: &[&str], cap: usize) -> Option<Ran> {
    if cap == 0 || crate::git::has_git_bin_override() || has_steering_env(How::default()) {
        return None;
    }
    let (all, key) = match args {
        ["config", "--get-all", key] => (true, *key),
        ["config", "--get", key] => (false, *key),
        _ => return None,
    };
    let want = fold_config_key(key)?;
    let repo = Repo::open(cwd, cap)?;
    let globals = global_configs(How::default())?;
    for entries in &globals {
        if has_include_entry(entries) || entries.iter().any(|(k, _)| *k == want) {
            return None;
        }
    }
    let mut vals = Vec::new();
    for (k, v) in repo.config.iter() {
        if *k == want {
            vals.push(v.as_deref()?);
        }
    }
    if vals.is_empty() {
        return Some(Ran { code: 1, out: String::new(), err: String::new() });
    }
    let out = if all {
        vals.join("\n").trim().to_owned()
    } else {
        vals.last()?.trim().to_owned()
    };
    Some(Ran { code: 0, out, err: String::new() })
}

/// One file's bytes, read without following a link and only when it is a regular file within `cap`: Ok(None) when it
/// is not there, Err when it is there and does not read whole (the caller declines).
fn small(path: &Path, cap: usize) -> Result<Option<Vec<u8>>, ()> {
    let file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        Err(_) => return Err(()),
    };
    if !file.metadata().map_err(|_| ())?.is_file() {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut bytes).map_err(|_| ())?;
    if bytes.len() > cap {
        return Err(());
    }
    Ok(Some(bytes))
}

fn text(path: &Path, cap: usize) -> Result<Option<String>, ()> {
    small(path, cap)?.map(|b| String::from_utf8(b).map_err(|_| ())).transpose()
}

fn full_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One parsed config file: (section, subsection, key) lowercased as git spells them in a listing, and the value (None for
/// a key written with no `=`), in file order.
type Entries = Vec<(String, Option<String>)>;
type PackedMap = HashMap<String, String>;

const NS_PER_SEC: i128 = 1_000_000_000;
const SETTLE_NS: i128 = 2 * NS_PER_SEC;
const PATH_KEY_COPIES: usize = 2; // PathBuf key held in both `entries` and `order`
const PACKED_REFS_CACHE_MAX: usize = 512;
const PACKED_REFS_CACHE_MAX_BYTES: usize = 32 << 20;
const CONFIG_CACHE_MAX: usize = 512;
const CONFIG_CACHE_MAX_BYTES: usize = 16 << 20;

fn settled_regular_stamp(meta: &std::fs::Metadata) -> Option<FileStamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = i128::from(meta.mtime()).checked_mul(NS_PER_SEC)?.checked_add(i128::from(meta.mtime_nsec()))?;
    let ctime_ns = i128::from(meta.ctime()).checked_mul(NS_PER_SEC)?.checked_add(i128::from(meta.ctime_nsec()))?;
    let now = fleetd_infra::time::unix_now_ns()?;
    (now - mtime_ns.max(ctime_ns) >= SETTLE_NS).then(|| FileStamp::from_meta(meta))
}

struct BoundedCache<V> {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, (u64, FileStamp, usize, Arc<V>)>,
    order: BTreeMap<u64, PathBuf>,
}

impl<V> Default for BoundedCache<V> {
    fn default() -> Self {
        Self { tick: 0, total_bytes: 0, entries: HashMap::new(), order: BTreeMap::new() }
    }
}

impl<V> BoundedCache<V> {
    fn remove(&mut self, path: &Path) {
        if let Some((old_tick, _, old_bytes, _)) = self.entries.remove(path) {
            self.order.remove(&old_tick);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
    }

    fn get(&mut self, path: &Path, stamp: FileStamp) -> Option<Arc<V>> {
        let (old_tick, cached_stamp, _, val) = self.entries.get(path)?;
        if *cached_stamp != stamp {
            return None;
        }
        let prev = *old_tick;
        let hit = Arc::clone(val);
        self.tick = self.tick.wrapping_add(1);
        let next = self.tick;
        if let Some(entry) = self.entries.get_mut(path) {
            entry.0 = next;
        }
        if let Some(p) = self.order.remove(&prev) {
            self.order.insert(next, p);
        }
        Some(hit)
    }

    fn put(&mut self, path: PathBuf, stamp: FileStamp, cost: usize, val: Arc<V>, max_entries: usize, max_bytes: usize) {
        self.remove(&path);
        if max_entries == 0 || cost > max_bytes / 2 {
            return;
        }
        while self.entries.len() >= max_entries || self.total_bytes.saturating_add(cost) > max_bytes {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            if let Some((_, _, old_bytes, _)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.order.insert(tick, path.clone());
        self.entries.insert(path, (tick, stamp, cost, val));
        self.total_bytes = self.total_bytes.saturating_add(cost);
    }
}

static PACKED_REFS_CACHE: OnceLock<Mutex<BoundedCache<PackedMap>>> = OnceLock::new();
static CONFIG_CACHE: OnceLock<Mutex<BoundedCache<Entries>>> = OnceLock::new();

fn packed_refs_cache() -> &'static Mutex<BoundedCache<PackedMap>> {
    PACKED_REFS_CACHE.get_or_init(Default::default)
}

fn config_cache() -> &'static Mutex<BoundedCache<Entries>> {
    CONFIG_CACHE.get_or_init(Default::default)
}

/// Non-blocking heap census readings for `gitfiles`'s bounded `packed-refs` and `.git/config` caches.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let mut out = Vec::new();
    if let Some(c) = PACKED_REFS_CACHE.get() {
        out.push(
            Reading::new(
                "tasks.gitfiles.packed_refs",
                "gitfiles.rs:PACKED_REFS_CACHE",
                "PACKED_REFS_CACHE_MAX / PACKED_REFS_CACHE_MAX_BYTES",
            )
            .bound(PACKED_REFS_CACHE_MAX)
            .bound_bytes(PACKED_REFS_CACHE_MAX_BYTES as u64)
            .read(c, |r, held| r.entries(held.entries.len()).bytes(held.total_bytes as u64)),
        );
    }
    if let Some(c) = CONFIG_CACHE.get() {
        out.push(
            Reading::new(
                "tasks.gitfiles.config",
                "gitfiles.rs:CONFIG_CACHE",
                "CONFIG_CACHE_MAX / CONFIG_CACHE_MAX_BYTES",
            )
            .bound(CONFIG_CACHE_MAX)
            .bound_bytes(CONFIG_CACHE_MAX_BYTES as u64)
            .read(c, |r, held| r.entries(held.entries.len()).bytes(held.total_bytes as u64)),
        );
    }
    out
}

fn parse_packed_refs(body: &str) -> Option<PackedMap> {
    let mut lines = body.lines();
    if body.starts_with('#') {
        lines.next()?.strip_prefix("# pack-refs with:")?;
    }
    let mut map = HashMap::new();
    for line in lines {
        if let Some(peeled) = line.strip_prefix('^') {
            if !full_sha(peeled) {
                return None;
            }
            continue;
        }
        let (sha, refname) = line.split_once(' ')?;
        if !full_sha(sha) {
            return None;
        }
        map.entry(refname.to_owned()).or_insert_with(|| sha.to_owned());
    }
    Some(map)
}

fn packed_map_bytes(path: &Path, map: &PackedMap) -> usize {
    let entries_b: usize = map
        .iter()
        .map(|(k, v)| k.capacity().saturating_add(v.capacity()).saturating_add(std::mem::size_of::<(String, String)>() + 16))
        .sum();
    path.as_os_str().len().saturating_mul(PATH_KEY_COPIES).saturating_add(entries_b).saturating_add(128)
}

fn config_entries_bytes(path: &Path, entries: &Entries) -> usize {
    let items_b: usize = entries
        .iter()
        .map(|(k, v)| {
            k.capacity()
                .saturating_add(v.as_ref().map_or(0, String::capacity))
                .saturating_add(std::mem::size_of::<(String, Option<String>)>())
        })
        .sum();
    path.as_os_str().len().saturating_mul(PATH_KEY_COPIES).saturating_add(items_b).saturating_add(128)
}

/// Load and parse `<common>/packed-refs` through the bounded settled-stat cache.
/// Returns `Some(Some(map))` when present and valid, `Some(None)` when absent, and `None` to decline fail-closed.
fn load_packed_refs(path: &Path, cap: usize) -> Option<Option<Arc<PackedMap>>> {
    let pre = match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.file_type().is_file() || m.len() > cap as u64 {
                if let Ok(mut g) = packed_refs_cache().lock() {
                    g.remove(path);
                }
                return None;
            }
            settled_regular_stamp(&m)
        }
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            if let Ok(mut g) = packed_refs_cache().lock() {
                g.remove(path);
            }
            return Some(None);
        }
        Err(_) => return None,
    };
    if let Some(stamp) = pre {
        if let Ok(mut g) = packed_refs_cache().lock() {
            if let Some(hit) = g.get(path, stamp) {
                return Some(Some(hit));
            }
        }
    }
    let Some(body) = text(path, cap).ok()? else {
        if let Ok(mut g) = packed_refs_cache().lock() {
            g.remove(path);
        }
        return Some(None);
    };
    let Some(map) = parse_packed_refs(&body) else {
        if let Ok(mut g) = packed_refs_cache().lock() {
            g.remove(path);
        }
        return None;
    };
    let arc = Arc::new(map);
    if let Some(stamp) = pre {
        let still_same = std::fs::symlink_metadata(path)
            .ok()
            .and_then(|m| settled_regular_stamp(&m))
            .is_some_and(|s| s == stamp);
        if still_same {
            let cost = packed_map_bytes(path, &arc);
            if let Ok(mut g) = packed_refs_cache().lock() {
                g.put(path.to_path_buf(), stamp, cost, Arc::clone(&arc), PACKED_REFS_CACHE_MAX, PACKED_REFS_CACHE_MAX_BYTES);
            }
        }
    } else if let Ok(mut g) = packed_refs_cache().lock() {
        g.remove(path);
    }
    Some(Some(arc))
}

/// Load and parse a config file through the bounded settled-stat cache; `Some(None)` when absent, `None` on decline.
fn load_config_opt(path: &Path, cap: usize) -> Option<Option<Arc<Entries>>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            if let Ok(mut g) = config_cache().lock() {
                g.remove(path);
            }
            Some(None)
        }
        _ => load_config(path, cap).map(Some),
    }
}

/// Load and parse `<common>/config` through the bounded settled-stat cache; None declines fail-closed.
fn load_config(path: &Path, cap: usize) -> Option<Arc<Entries>> {
    let pre = match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.file_type().is_file() || m.len() > cap as u64 {
                if let Ok(mut g) = config_cache().lock() {
                    g.remove(path);
                }
                return None;
            }
            settled_regular_stamp(&m)
        }
        Err(_) => {
            if let Ok(mut g) = config_cache().lock() {
                g.remove(path);
            }
            return None;
        }
    };
    if let Some(stamp) = pre {
        if let Ok(mut g) = config_cache().lock() {
            if let Some(hit) = g.get(path, stamp) {
                return Some(hit);
            }
        }
    }
    let body = text(path, cap).ok()??;
    let Some(entries) = parse_config(&body) else {
        if let Ok(mut g) = config_cache().lock() {
            g.remove(path);
        }
        return None;
    };
    let arc = Arc::new(entries);
    if let Some(stamp) = pre {
        let still_same = std::fs::symlink_metadata(path)
            .ok()
            .and_then(|m| settled_regular_stamp(&m))
            .is_some_and(|s| s == stamp);
        if still_same {
            let cost = config_entries_bytes(path, &arc);
            if let Ok(mut g) = config_cache().lock() {
                g.put(path.to_path_buf(), stamp, cost, Arc::clone(&arc), CONFIG_CACHE_MAX, CONFIG_CACHE_MAX_BYTES);
            }
        }
    } else if let Ok(mut g) = config_cache().lock() {
        g.remove(path);
    }
    Some(arc)
}

struct Repo {
    /// The checkout's own gitdir and the common dir it shares.
    gitdir: PathBuf,
    common: PathBuf,
    /// The main worktree's top: the common dir's parent, its `.git` stripped.
    top: PathBuf,
    config: Arc<Entries>,
    cap: usize,
    /// Per-call memo over `<common>/packed-refs` so even inside the 2 s racy settle window,
    /// `worktrees()` over hundreds of packed worktrees or `abbrev()`'s 12 probes read it at most once.
    packed_refs: OnceCell<Option<Option<Arc<PackedMap>>>>,
    /// Per-call memo of individual sorted binary-search lookups + miss counter so single/unsettled lookups
    /// pay ~13 KiB via `binary_search_sorted_packed_ref` instead of reading a multi-MB `packed-refs` whole.
    packed_single: RefCell<HashMap<String, Option<String>>>,
    packed_bsearch_misses: Cell<u8>,
}

impl Repo {
    /// The repository whose checkout `cwd` is the top of, its config read and its shape one this reader holds.
    fn open(cwd: &Path, cap: usize) -> Option<Repo> {
        let (gitdir, common) = crate::vcs::common_of(cwd)?;
        let real = std::fs::canonicalize(cwd).ok()?;
        let owner = std::fs::symlink_metadata(&common).ok()?;
        if !owner.is_dir() || owner.uid() != fleetd_infra::peer::effective_uid() || common.file_name()? != ".git" {
            return None;
        }
        let top = common.parent()?.to_path_buf();
        if gitdir == common && real != top {
            return None;
        }
        let config = load_config(&common.join("config"), cap)?;
        let mut worktree_config = false;
        let mut format_one = false;
        let mut prune_extension = false;
        for (key, value) in config.iter() {
            match key.as_str() {
                "core.repositoryformatversion" => format_one = match value.as_deref()? {
                    "0" => false,
                    "1" => true,
                    _ => return None,
                },
                "extensions.worktreeconfig" => worktree_config = true,
                "extensions.worktreepruneexpire" => prune_extension = true,
                "core.worktree" | "core.warnambiguousrefs" => return None,
                "core.bare" if !matches!(value.as_deref()?.to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0") => return None,
                k if k.starts_with("extensions.") || k.starts_with("include.") || k.starts_with("includeif.") => return None,
                _ => {}
            }
        }
        // Only gc.worktreePruneExpire is known to Git. Format 0 ignores the unknown
        // extension; format 1 rejects it even if the version comes later in the file.
        if format_one && prune_extension {
            return None;
        }
        // Fail closed when per-worktree config is enabled AND `<gitdir>/config.worktree` exists (or cannot be statted).
        if worktree_config {
            match std::fs::symlink_metadata(gitdir.join("config.worktree")) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return None,
            }
        }
        for legacy in ["remotes", "branches"] {
            if std::fs::read_dir(common.join(legacy)).is_ok_and(|mut d| d.next().is_some()) {
                return None;
            }
        }
        if small(&common.join("objects/info/alternates"), cap).ok()?.is_some() {
            return None;
        }
        Some(Repo {
            gitdir,
            common,
            top,
            config,
            cap,
            packed_refs: OnceCell::new(),
            packed_single: RefCell::new(HashMap::new()),
            packed_bsearch_misses: Cell::new(0),
        })
    }

    /// A ref's object name, following symbolic refs: Some(None) when it does not exist, None to decline (a broken or
    /// unreadable ref, a per-worktree ref).
    fn resolve(&self, name: &str) -> Option<Option<String>> {
        let mut name = name.to_owned();
        for _ in 0..=SYMREF_DEPTH {
            if !name.starts_with("refs/") || ["refs/bisect/", "refs/worktree/", "refs/rewritten/"].iter().any(|p| name.starts_with(p)) || !refname_ok(name.as_bytes()) {
                return None;
            }
            match text(&self.common.join(&name), self.cap) {
                Ok(Some(body)) => {
                    let line = body.strip_suffix('\n')?;
                    if full_sha(line) {
                        return Some(Some(line.to_owned()));
                    }
                    name = line.strip_prefix("ref: ")?.trim().to_owned();
                    continue;
                }
                Ok(None) => {}
                Err(()) if self.common.join(&name).is_dir() => {}
                Err(()) => return None,
            }
            return self.packed(&name);
        }
        None
    }

    /// The object `packed-refs` names for `name`; Some(None) when it holds none.
    fn packed(&self, name: &str) -> Option<Option<String>> {
        if let Some(loaded) = self.packed_refs.get() {
            return loaded.as_ref().map(|opt| opt.as_ref().and_then(|map| map.get(name).cloned()));
        }
        if let Some(hit) = self.packed_single.borrow().get(name) {
            return Some(hit.clone());
        }
        let path = self.common.join("packed-refs");
        // Fast path 1: settled cache hit in PACKED_REFS_CACHE (0 bytes read).
        let settled = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() && m.len() <= self.cap as u64 => {
                let s = settled_regular_stamp(&m);
                if let Some(stamp) = s {
                    if let Ok(mut g) = packed_refs_cache().lock() {
                        if let Some(hit) = g.get(&path, stamp) {
                            let ans = hit.get(name).cloned();
                            let _ = self.packed_refs.set(Some(Some(hit)));
                            return Some(ans);
                        }
                    }
                }
                s.is_some()
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
                let _ = self.packed_refs.set(Some(None));
                return Some(None);
            }
            _ => return None,
        };
        // Fast path 2: O(log N) binary search over large (>= 64 KiB) sorted `packed-refs` whenever the file is
        // unsettled (inside 2s racy window) OR on sparse single-ref lookups (< 8 misses on this Repo instance).
        if !settled || self.packed_bsearch_misses.get() < 8 {
            use fleetd_infra::revlist_cache::{binary_search_sorted_packed_ref, PackedRefStatus};
            if let Some(status) = binary_search_sorted_packed_ref(&path, name, self.cap as u64, false) {
                self.packed_bsearch_misses.set(self.packed_bsearch_misses.get().saturating_add(1));
                return match status {
                    PackedRefStatus::Resolved(sha) => {
                        self.packed_single.borrow_mut().insert(name.to_owned(), Some(sha.clone()));
                        Some(Some(sha))
                    }
                    PackedRefStatus::Absent | PackedRefStatus::Missing => {
                        self.packed_single.borrow_mut().insert(name.to_owned(), None);
                        Some(None)
                    }
                    PackedRefStatus::PresentInvalid | PackedRefStatus::Unreadable => None,
                };
            }
        }
        let loaded = self
            .packed_refs
            .get_or_init(|| load_packed_refs(&path, self.cap))
            .as_ref()?;
        Some(loaded.as_ref().and_then(|map| map.get(name).cloned()))
    }

    /// Whether the object store holds `sha`: a loose object, or an entry of a pack's v2 index. None declines.
    fn has_object(&self, sha: &str) -> Option<bool> {
        if !full_sha(sha) {
            return None;
        }
        let objects = self.common.join("objects");
        if std::fs::symlink_metadata(objects.join(&sha[..2]).join(&sha[2..])).is_ok_and(|m| m.is_file()) {
            return Some(true);
        }
        let want = hex(sha)?;
        let Ok(entries) = std::fs::read_dir(objects.join("pack")) else {
            return Some(false);
        };
        for entry in entries {
            let path = entry.ok()?.path();
            if path.extension().is_some_and(|e| e == "idx") && idx_holds(&path, &want)? {
                return Some(true);
            }
        }
        Some(false)
    }

    /// git rev-parse --abbrev-ref --symbolic-full-name for a full ref that exists and is no symbolic ref: git's
    /// shortest spelling no other rule reads as another ref (strict, core.warnAmbiguousRefs' default).
    fn abbrev(&self, name: &str, how: How) -> Option<String> {
        if !name.starts_with("refs/") || !refname_ok(name.as_bytes()) {
            return None;
        }
        quiet_globals(how)?;
        match text(&self.common.join(name), self.cap) {
            Ok(Some(body)) if body.starts_with("ref:") => return None,
            Err(()) => return None,
            _ => {}
        }
        self.resolve(name)??;
        // --symbolic-full-name first: the name must be the only ref its own spelling reads as.
        for (pre, post) in RULES.iter().skip(1) {
            let other = format!("{pre}{name}{post}");
            if self.exists(&other)? {
                return None;
            }
        }
        for i in (1..RULES.len()).rev() {
            let (pre, post) = RULES[i];
            let Some(short) = name.strip_prefix(pre).and_then(|s| s.strip_suffix(post)) else { continue };
            if short.is_empty() {
                continue;
            }
            let mut clear = true;
            for (j, (p, q)) in RULES.iter().enumerate() {
                if j == i {
                    continue;
                }
                if j == 0 {
                    if self.gitdir.join(short).exists() || self.common.join(short).exists() {
                        return None;
                    }
                    continue;
                }
                if self.exists(&format!("{p}{short}{q}"))? {
                    clear = false;
                    break;
                }
            }
            if clear {
                return Some(short.to_owned());
            }
        }
        Some(name.to_owned())
    }

    fn exists(&self, name: &str) -> Option<bool> {
        if !refname_ok(name.as_bytes()) {
            return Some(false);
        }
        self.resolve(name).map(|o| o.is_some())
    }

    /// git remote: the names the repository's config gives a remote, sorted, each once.
    fn remotes(&self, how: How) -> Option<String> {
        quiet_globals(how)?;
        let names: BTreeSet<&str> = self.config.iter().filter_map(|(k, _)| {
            let rest = k.strip_prefix("remote.")?;
            let (name, _key) = rest.rsplit_once('.')?;
            Some(name)
        }).collect();
        Some(names.iter().map(|n| format!("{n}\n")).collect())
    }

    /// git worktree list --porcelain -z: the main worktree, then each linked one by path.
    fn worktrees(&self) -> Option<String> {
        let mut out = self.porcelain(&self.top, &self.common, None)?;
        let mut linked = Vec::new();
        let dir = match std::fs::read_dir(self.common.join("worktrees")) {
            Ok(dir) => Some(dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        if let Some(dir) = dir {
            for entry in dir {
                let admin = entry.ok()?.path();
                if !std::fs::symlink_metadata(&admin).ok()?.is_dir() {
                    return None;
                }
                let named = text(&admin.join("gitdir"), self.cap).ok()??;
                let named = PathBuf::from(named.strip_suffix('\n')?);
                if !named.is_absolute() || named.file_name()? != ".git" || !std::fs::symlink_metadata(&named).is_ok_and(|m| m.is_file()) {
                    return None;
                }
                let path = named.parent()?.to_path_buf();
                let locked = match text(&admin.join("locked"), self.cap) {
                    Ok(Some(reason)) => Some(reason.trim_matches(|c: char| c.is_ascii_whitespace()).to_owned()),
                    Ok(None) => None,
                    Err(()) => return None,
                };
                linked.push((path, admin, locked));
            }
        }
        linked.sort_by(|a, b| a.0.as_os_str().as_bytes().cmp(b.0.as_os_str().as_bytes()));
        for (path, admin, locked) in linked {
            out.push_str(&self.porcelain(&path, &admin, Some(locked))?);
        }
        Some(out)
    }

    /// One worktree's porcelain record: its path, HEAD, branch or detached, lock.
    fn porcelain(&self, path: &Path, gitdir: &Path, locked: Option<Option<String>>) -> Option<String> {
        let head = text(&gitdir.join("HEAD"), self.cap).ok()??;
        let head = head.strip_suffix('\n')?;
        let mut out = format!("worktree {}\0", path.to_str()?);
        if full_sha(head) {
            out.push_str(&format!("HEAD {head}\0detached\0"));
        } else {
            let branch = head.strip_prefix("ref: ")?.trim();
            if !branch.starts_with("refs/heads/") {
                return None;
            }
            let sha = self.resolve(branch)?.unwrap_or_else(|| ZERO.to_owned());
            out.push_str(&format!("HEAD {sha}\0branch {branch}\0"));
        }
        match locked {
            Some(Some(reason)) if !reason.is_empty() => out.push_str(&format!("locked {reason}\0")),
            Some(Some(_)) => out.push_str("locked\0"),
            _ => {}
        }
        out.push('\0');
        Some(out)
    }
}

/// Some(()) when the global and system config name no remote, include or ambiguity setting, the keys that would change
/// an answer read from the repository alone.
fn quiet_globals(how: How) -> Option<()> {
    let loud = global_configs(how)?
        .iter()
        .flat_map(|entries| entries.iter())
        .any(|(k, _)| k.starts_with("remote.") || k.starts_with("include") || k == "core.warnambiguousrefs");
    (!loud).then_some(())
}

/// The global and system config files git reads beside the repository's (none when the environment names none),
/// cached in `CONFIG_CACHE` by settled stat stamp.
fn global_configs(how: How) -> Option<Vec<Arc<Entries>>> {
    let mut files = Vec::new();
    match effective_env_os("GIT_CONFIG_GLOBAL", how) {
        Some(p) => files.push(PathBuf::from(p)),
        None => {
            let home = effective_env_os("HOME", how).map(PathBuf::from)?;
            let xdg = effective_env_os("XDG_CONFIG_HOME", how)
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            files.push(xdg.join("git/config"));
            files.push(home.join(".gitconfig"));
        }
    }
    if effective_env_os("GIT_CONFIG_NOSYSTEM", how).is_none() {
        files.push(
            effective_env_os("GIT_CONFIG_SYSTEM", how)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/gitconfig")),
        );
    }
    let mut out = Vec::new();
    for f in files {
        if f == Path::new("/dev/null") {
            continue;
        }
        if let Some(entries) = load_config_opt(&f, 1 << 20)? {
            out.push(entries);
        }
    }
    Some(out)
}

fn hex(sha: &str) -> Option<[u8; 20]> {
    let mut out = [0u8; 20];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(sha.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Whether a v2 pack index lists `want`: its fan-out bounds the run of names, which are searched in place.
fn idx_holds(path: &Path, want: &[u8; 20]) -> Option<bool> {
    // fail-open-allow: an unreadable pack index answers None, which `has_object` passes up to `answer` as "let git answer" (gitfiles.rs:60, answer's None) rather than "the object is absent"; the read error never becomes a false
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let mut head = [0u8; 8];
    file.read_exact_at(&mut head, 0).ok()?;
    if head != [0xff, b't', b'O', b'c', 0, 0, 0, 2] {
        return None;
    }
    let word = |at: u64| -> Option<u32> {
        let mut b = [0u8; 4];
        file.read_exact_at(&mut b, at).ok()?;
        Some(u32::from_be_bytes(b))
    };
    let first = want[0] as u64;
    let lo = if first == 0 { 0 } else { word(8 + (first - 1) * 4)? } as u64;
    let hi = word(8 + first * 4)? as u64;
    let (mut lo, mut hi) = (lo, hi);
    let names = 8 + 256 * 4;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let mut name = [0u8; 20];
        file.read_exact_at(&mut name, names + mid * 20).ok()?;
        match name.cmp(want) {
            std::cmp::Ordering::Equal => return Some(true),
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    Some(false)
}

/// git refs.c check_refname_format with no flags: at least two components; no component empty, starting with a dot or
/// ending in `.lock`; no `..`, `@{`, control character, space, `~^:?*[\`; not ending in a dot; never `@` alone.
pub fn refname_ok(name: &[u8]) -> bool {
    if name.is_empty() || name == b"@" || name.ends_with(b".") {
        return false;
    }
    let mut parts = 0;
    for part in name.split(|b| *b == b'/') {
        parts += 1;
        if part.is_empty() || part.starts_with(b".") || part.ends_with(b".lock") {
            return false;
        }
        for (i, b) in part.iter().enumerate() {
            let bad = *b < 0x20 || *b == 0x7f || b" ~^:?*[\\".contains(b)
                || (*b == b'.' && part.get(i + 1) == Some(&b'.'))
                || (*b == b'@' && part.get(i + 1) == Some(&b'{'));
            if bad {
                return false;
            }
        }
    }
    parts >= 2
}

/// git config.c's grammar over one file, or None for anything it would refuse or this reader does not hold.
pub(crate) fn parse_config(body: &str) -> Option<Entries> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let chars: Vec<char> = body.chars().collect();
    let (mut i, mut section, mut out) = (0usize, None::<String>, Vec::new());
    let blank = |c: char| c == ' ' || c == '\t' || c == '\r';
    while i < chars.len() {
        let c = chars[i];
        if blank(c) || c == '\n' {
            i += 1;
            continue;
        }
        if c == '#' || c == ';' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '[' {
            i += 1;
            let mut name = String::new();
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-' || chars[i] == '.') {
                name.push(chars[i].to_ascii_lowercase());
                i += 1;
            }
            if name.is_empty() {
                return None;
            }
            if i < chars.len() && chars[i] == ' ' {
                if name.contains('.') {
                    return None;
                }
                while i < chars.len() && chars[i] == ' ' {
                    i += 1;
                }
                if chars.get(i) != Some(&'"') {
                    return None;
                }
                i += 1;
                let mut sub = String::new();
                loop {
                    match chars.get(i)? {
                        '"' => break,
                        '\n' => return None,
                        '\\' => {
                            i += 1;
                            match chars.get(i)? {
                                '\\' | '"' => sub.push(chars[i]),
                                _ => return None,
                            }
                        }
                        ch => sub.push(*ch),
                    }
                    i += 1;
                }
                i += 1;
                name = format!("{name}.{sub}");
            }
            if chars.get(i) != Some(&']') {
                return None;
            }
            i += 1;
            section = Some(name);
            continue;
        }
        if !c.is_ascii_alphabetic() {
            return None;
        }
        let mut key = String::new();
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-') {
            key.push(chars[i].to_ascii_lowercase());
            i += 1;
        }
        let full = format!("{}.{key}", section.as_deref()?);
        while i < chars.len() && blank(chars[i]) {
            i += 1;
        }
        match chars.get(i) {
            None | Some('\n') => {
                out.push((full, None));
                continue;
            }
            Some('#') | Some(';') => {
                out.push((full, None));
                continue;
            }
            Some('=') => i += 1,
            _ => return None,
        }
        // The value: leading space dropped, whitespace outside quotes kept as written between words and dropped at the
        // end, a comment ending it outside quotes, the escapes git reads, a backslash-newline joining the next line.
        let (mut value, mut quote, mut space, mut started) = (String::new(), false, String::new(), false);
        while let Some(&ch) = chars.get(i) {
            i += 1;
            if ch == '\n' {
                if quote {
                    return None;
                }
                break;
            }
            if !quote && blank(ch) {
                if started {
                    space.push(ch);
                }
                continue;
            }
            if !quote && (ch == ';' || ch == '#') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            value.push_str(&space);
            space.clear();
            started = true;
            match ch {
                '\\' => {
                    let esc = *chars.get(i)?;
                    i += 1;
                    match esc {
                        '\n' => {}
                        '\\' => value.push('\\'),
                        '"' => value.push('"'),
                        'n' => value.push('\n'),
                        't' => value.push('\t'),
                        'b' => value.push('\u{8}'),
                        _ => return None,
                    }
                }
                '"' => quote = !quote,
                ch => value.push(ch),
            }
        }
        out.push((full, Some(value)));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refnames_are_judged_as_git_judges_them() {
        for ok in ["refs/heads/main", "refs/remotes/origin/main", "a/b", "refs/heads/ü"] {
            assert!(refname_ok(ok.as_bytes()), "{ok}");
        }
        for bad in ["main", "refs/heads/", "refs//x", "refs/.x", "refs/x.lock", "refs/a..b", "refs/a@{b", "refs/a b", "refs/x.", "@", "refs/a~1", "refs/a:b", "refs/a\\b"] {
            assert!(!refname_ok(bad.as_bytes()), "{bad}");
        }
    }

    #[test]
    fn a_config_the_grammar_does_not_hold_is_declined() {
        assert!(parse_config("[core]\n\tbare = false\n").is_some());
        assert!(parse_config("[core\n").is_none());
        assert!(parse_config("[x]\n\tk = \"open\n").is_none());
        assert!(parse_config("[x]\n\tk = a\\qb\n").is_none());
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::Repo;

    #[test]
    fn has_object_rejects_short_utf8_and_path_traversal_shas() {
        let dir = std::env::temp_dir().join(format!("g5-gitfiles-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let common = dir.join(".git");
        std::fs::create_dir_all(common.join("objects/a")).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, b"secret\n").unwrap();
        let repo = Repo {
            gitdir: common.clone(),
            common: common.clone(),
            top: dir.clone(),
            config: std::sync::Arc::new(Vec::new()),
            cap: 65_536,
            packed_refs: std::cell::OnceCell::new(),
            packed_single: std::cell::RefCell::new(std::collections::HashMap::new()),
            packed_bsearch_misses: std::cell::Cell::new(0),
        };
        assert_eq!(repo.has_object(""), None);
        assert_eq!(repo.has_object("a"), None);
        assert_eq!(repo.has_object("aé"), None);
        assert_eq!(repo.has_object(&format!("..{}", secret.display())), None);
        assert_eq!(repo.has_object("a/../../../secret.txt"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: live hub `tasks.gitfiles.packed_refs` (16/16, 30% bytes) and `tasks.gitfiles.config`
    /// (32/32, 47% bytes) saturate entry caps across >32 repos/worktrees, thrashing `work.claim`, `work.release`,
    /// and `task.close`; 40 settled repos must stay warm on pass 2 (< 64 KiB read).
    #[cfg(target_os = "linux")]
    #[test]
    fn gitfiles_caches_hold_more_than_thirty_two_repos_without_thrashing() {
        use super::{answer, How};
        let base = std::env::temp_dir().join(format!("g5-gitfiles-40repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sha = "a".repeat(40);
        let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        packed.push_str(&format!("{sha} refs/heads/main\n"));
        for k in 0..800usize {
            packed.push_str(&format!("{sha} refs/heads/lane/pad-branch-{k:04}\n"));
        }
        let mut cfg = String::from("[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n");
        for k in 0..200usize {
            cfg.push_str(&format!("[branch \"lane/pad-{k:04}\"]\n\tremote = origin\n\tmerge = refs/heads/main\n"));
        }
        let mut repos = Vec::with_capacity(40);
        for i in 0..40usize {
            let repo = base.join(format!("repo-{i:02}"));
            let git = repo.join(".git");
            std::fs::create_dir_all(git.join("objects")).unwrap();
            std::fs::create_dir_all(git.join("refs/heads")).unwrap();
            std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(git.join("config"), &cfg).unwrap();
            std::fs::write(git.join("packed-refs"), &packed).unwrap();
            repos.push(repo);
        }
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let query_all = || {
            for repo in &repos {
                let ran = answer(repo, &["rev-parse", "--verify", "-q", "refs/heads/main"], How::default(), 1 << 20)
                    .expect("gitfiles must answer rev-parse");
                assert_eq!(ran.code, 0);
                assert_eq!(ran.out, sha);
            }
        };
        query_all();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        query_all();
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!("[METRIC gitfiles_40repos] warm_rchar={warm_rchar}");
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            warm_rchar < 64 * 1024,
            "warm rev-parse across 40 settled repos must read < 64 KiB, read {warm_rchar} B"
        );
    }

    /// danger: stuck: live hub `tasks.gitfiles.packed_refs` (64/64) and `tasks.gitfiles.config` (127/128)
    /// saturate entry caps at ~31-35% bytes across >128 repos/worktrees, driving 27 MB/run in fleetd-board-walk and gcloop.
    #[cfg(target_os = "linux")]
    #[test]
    fn gitfiles_caches_hold_more_than_128_repos_without_thrashing() {
        use super::{answer, How};
        let base = std::env::temp_dir().join(format!("g5-gitfiles-140repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sha = "b".repeat(40);
        let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        packed.push_str(&format!("{sha} refs/heads/main\n"));
        for k in 0..200usize {
            packed.push_str(&format!("{sha} refs/heads/lane/pad-branch-{k:04}\n"));
        }
        let mut cfg = String::from("[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n");
        for k in 0..60usize {
            cfg.push_str(&format!("[branch \"lane/pad-{k:04}\"]\n\tremote = origin\n\tmerge = refs/heads/main\n"));
        }
        let mut repos = Vec::with_capacity(140);
        for i in 0..140usize {
            let repo = base.join(format!("repo-{i:03}"));
            let git = repo.join(".git");
            std::fs::create_dir_all(git.join("objects")).unwrap();
            std::fs::create_dir_all(git.join("refs/heads")).unwrap();
            std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(git.join("config"), &cfg).unwrap();
            std::fs::write(git.join("packed-refs"), &packed).unwrap();
            repos.push(repo);
        }
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let query_all = || {
            for repo in &repos {
                let ran = answer(repo, &["rev-parse", "--verify", "-q", "refs/heads/main"], How::default(), 1 << 20)
                    .expect("gitfiles must answer rev-parse");
                assert_eq!(ran.code, 0);
                assert_eq!(ran.out, sha);
            }
        };
        query_all();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        query_all();
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!("[METRIC gitfiles_140repos] warm_rchar={warm_rchar}");
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            warm_rchar < 128 * 1024,
            "warm rev-parse across 140 settled repos must read < 128 KiB, read {warm_rchar} B"
        );
    }

    /// danger: stuck: unsettled multi-MB sorted packed-refs after branch deletion causes work.release/work-gc to re-read 6.3 MB per lookup
    #[cfg(target_os = "linux")]
    #[test]
    fn unsettled_sorted_packed_refs_uses_binary_search_without_rereading_whole_file() {
        use super::{answer, How};
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("g5-gitfiles-bsearch-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let git = base.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("config"), "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n").unwrap();
        let target_sha = "c0ffee00112233445566778899aabbccddeeff00";
        let mut body = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        for i in 0..16_000u32 {
            let sha = if i == 9_500 { target_sha } else { "0123456789abcdef0123456789abcdef01234567" };
            body.push_str(&format!("{sha} refs/heads/lane/item-{i:05}-padding-for-realistic-ref-length\n"));
        }
        assert!(body.len() > 1_200_000);
        // Intentionally unsettled (just written, inside 2s racy window).
        std::fs::write(git.join("packed-refs"), body.as_bytes()).unwrap();

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let ran = answer(
                &base,
                &["rev-parse", "--verify", "-q", "refs/heads/lane/item-09500-padding-for-realistic-ref-length"],
                How::default(),
                8 << 20,
            )
            .expect("gitfiles must answer rev-parse");
            assert_eq!(ran.code, 0);
            assert_eq!(ran.out, target_sha);
        }
        let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            d < 512 * 1024,
            "10 unsettled rev-parse lookups on >1.2 MiB sorted packed-refs must binary-search (< 512 KiB, got {d} B)"
        );
    }
}
