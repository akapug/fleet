//! Bounded git fact readers for `seat-attribution` (`rules/seat_attribution.ts`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::attribution_clean;
use super::git::{find_git_dir, git_common_dir, git_head_info};
use super::{is_py_space, LiveFactContext};
// The credit grammar is shared with the rail pre-push's authorship rung (fleetd-gates commitguard rail_push.rs).
pub(super) use fleetd_infra::attribution::{credit, py_casefold};
use fleetd_infra::attribution::py_splitlines;
use fleetd_store::registry_publish::forkparent;

const MAX_ATTR_STDOUT: usize = 16 << 20;
/// Reserve kept ahead of a hook call's wall deadline for remote git reads (`git.published_tips`,
/// `git.other_remote_tips`) so a slow remote falls back cleanly before `hook_deadline` abandons
/// the worker thread, leaving headroom for local `git.scan_commits` and response encoding.
const REMOTE_DEADLINE_RESERVE: Duration = Duration::from_millis(450);
/// Reserve kept ahead of a hook call's wall deadline for local git reads (`git.scan_commits`, `git.rev_parse`).
const LOCAL_DEADLINE_RESERVE: Duration = Duration::from_millis(50);

/// One shared wall deadline across every git subprocess inside a single attribution fact read,
/// bounded by both `judge.attribution_git_seconds` and the enclosing hook call's deadline.
#[derive(Clone, Copy)]
pub(super) struct Budget {
    deadline: Instant,
}

impl Budget {
    fn from_seconds(seconds: f64, call_deadline: Option<Instant>, reserve: Duration) -> Result<Self, AttrGitErr> {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err(AttrGitErr::InvalidTimeout);
        }
        let dur = Duration::try_from_secs_f64(seconds).map_err(|_| AttrGitErr::InvalidTimeout)?;
        let now = Instant::now();
        let mut deadline = now.checked_add(dur).unwrap_or(now);
        if let Some(cap) = call_deadline {
            let capped = now + cap.saturating_duration_since(now).saturating_sub(reserve);
            if capped < deadline {
                deadline = capped;
            }
        }
        Ok(Self { deadline })
    }

    pub(super) fn remaining(&self) -> Option<Duration> {
        let rem = self.deadline.checked_duration_since(Instant::now())?;
        (!rem.is_zero()).then_some(rem)
    }

    pub(super) fn remaining_secs(&self) -> Option<f64> {
        self.remaining().map(|d| d.as_secs_f64())
    }
}

#[derive(Debug)]
pub(super) enum AttrGitErr { InvalidTimeout, Timeout, Truncated, Spawn }
#[derive(Clone, Copy, Debug)]
enum LiveErr { Unreadable, Truncated }

#[cfg(test)]
#[derive(Clone, Debug)]
struct GitCallLog {
    subcmd: String,
    argc: usize,
    had_stdin: bool,
}

#[cfg(test)]
thread_local! {
    static TEST_GIT_LOG: std::cell::RefCell<Option<Vec<GitCallLog>>> = const { std::cell::RefCell::new(None) };
}

fn run_attr_git_with(
    dir: Option<&str>,
    git_dir: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
    seconds: f64,
) -> Result<(i32, String), AttrGitErr> {
    if !seconds.is_finite() || seconds <= 0.0 { return Err(AttrGitErr::InvalidTimeout); }
    let timeout = Duration::try_from_secs_f64(seconds).map_err(|_| AttrGitErr::InvalidTimeout)?;
    #[cfg(test)]
    TEST_GIT_LOG.with(|cell| {
        if let Some(log) = cell.borrow_mut().as_mut() {
            let subcmd = args.iter().copied().find(|a| !a.starts_with('-')).unwrap_or("").to_string();
            log.push(GitCallLog { subcmd, argc: args.len(), had_stdin: stdin.is_some() });
        }
    });
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT);
    if let Some(d) = dir { cmd.arg("-C").arg(d); }
    if let Some(gd) = git_dir { cmd.arg("--git-dir").arg(gd); }
    cmd.args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    let got = fleetd_infra::child::capped(&mut cmd, stdin, timeout, MAX_ATTR_STDOUT + 1)
        .map_err(|_| AttrGitErr::Spawn)?;
    if !got.finished() { return Err(AttrGitErr::Timeout); }
    if got.out.len() > MAX_ATTR_STDOUT { return Err(AttrGitErr::Truncated); }
    Ok((got.code().unwrap_or(-1), got.out_text()))
}

pub(super) fn run_attr_git_budget(at: &str, args: &[&str], stdin: Option<&[u8]>, budget: Budget) -> Result<(i32, String), AttrGitErr> {
    let Some(rem) = budget.remaining_secs() else { return Err(AttrGitErr::Timeout); };
    run_attr_git_with(Some(at), None, args, stdin, rem)
}

fn run_attr_git_with_budget(
    dir: Option<&str>,
    git_dir: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
    budget: Budget,
) -> Result<(i32, String), AttrGitErr> {
    let Some(rem) = budget.remaining_secs() else { return Err(AttrGitErr::Timeout); };
    run_attr_git_with(dir, git_dir, args, stdin, rem)
}

pub(super) use fleetd_infra::crypto::is_full_sha as is_oid;

fn req_seconds(obj: &serde_json::Map<String, Value>, label: &str) -> Result<f64, String> {
    obj.get("seconds").and_then(Value::as_f64).ok_or_else(|| format!("{label} wants seconds: number"))
}

fn req_str_list(obj: &serde_json::Map<String, Value>, key: &str, label: &str) -> Result<Vec<String>, String> {
    let arr = obj.get(key).and_then(Value::as_array).ok_or_else(|| format!("{label} wants {key}: string[]"))?;
    arr.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| format!("{label} {key} must be strings"))).collect()
}

enum LocalDest {
    SelfRepo,
    Worktree(PathBuf),
    Bare(PathBuf),
}

fn config_needs_ls_remote(ctx: Option<&LiveFactContext>, cfg_path: &Path) -> bool {
    super::git::config_needs_ls_remote(ctx, cfg_path)
}

fn for_each_ref_prefixes(patterns: &[&str]) -> Option<Vec<String>> {
    if patterns.is_empty() { return Some(vec!["refs/".into()]); }
    let mut out = Vec::with_capacity(patterns.len());
    for pat in patterns {
        let prefix = pat.strip_suffix('*')?;
        if !prefix.starts_with("refs/") || !prefix.ends_with('/') || prefix.contains(['*', '?', '[']) {
            return None;
        }
        out.push(prefix.to_string());
    }
    Some(out)
}

/// Whether `destination` names a repository on this machine (`.`, `file:`, or a path), whatever its config asks of the
/// read; [`local_dest`] answers None for one that wants ls-remote.
fn names_local_path(destination: &str) -> bool {
    destination == "."
        || destination.starts_with("file:")
        || !(destination.contains("://") || destination.split_once(':').is_some_and(|(host, _)| !host.contains('/')))
}

fn local_dest(ctx: Option<&LiveFactContext>, at: &str, destination: &str) -> Option<LocalDest> {
    if destination == "." {
        let gd = find_git_dir(at)?;
        let common = git_common_dir(&gd);
        return (!config_needs_ls_remote(ctx, &Path::new(&common).join("config"))).then_some(LocalDest::SelfRepo);
    }
    if destination.is_empty() || destination.starts_with('-') { return None; }
    let resolved = if let Some(rest) = destination.strip_prefix("file:///") {
        if rest.contains('%') { return None; }
        PathBuf::from(format!("/{rest}"))
    } else if destination.contains("://")
        || destination.split_once(':').is_some_and(|(host, _)| !host.contains('/'))
    {
        return None;
    } else {
        let p = Path::new(destination);
        if p.is_absolute() { p.to_path_buf() } else { Path::new(at).join(p) }
    };
    if resolved.join(".git").exists() {
        let gd = find_git_dir(resolved.to_str()?)?;
        let common = git_common_dir(&gd);
        if config_needs_ls_remote(ctx, &Path::new(&common).join("config")) { return None; }
        Some(LocalDest::Worktree(resolved))
    } else if resolved.join("HEAD").is_file() && resolved.join("objects").is_dir() {
        if config_needs_ls_remote(ctx, &resolved.join("config")) { return None; }
        Some(LocalDest::Bare(resolved))
    } else {
        None
    }
}

/// Partition `<oid> <objecttype>` rows into commit OIDs, peeling only annotated `tag` objects via stdin
/// `cat-file --batch-check` (zero `rev-parse` argv explosion) and failing closed on non-commit objects.
fn commits_from_typed_rows(at: &str, typed_rows: &str, budget: Budget) -> Result<Vec<String>, LiveErr> {
    let (mut commits, mut tags) = (BTreeSet::new(), BTreeSet::new());
    for row in py_splitlines(typed_rows) {
        let Some((oid, ty)) = row.split_once(' ') else { return Err(LiveErr::Unreadable); };
        match ty {
            "missing" => {}
            "commit" => {
                if !is_oid(oid) { return Err(LiveErr::Unreadable); }
                commits.insert(oid.to_string());
            }
            "tag" => {
                if !is_oid(oid) { return Err(LiveErr::Unreadable); }
                tags.insert(oid);
            }
            _ => return Err(LiveErr::Unreadable),
        }
    }
    if !tags.is_empty() {
        let tag_oids: Vec<String> = tags.iter().map(|oid| oid.to_string()).collect();
        for oid in peel_tag_commits(at, &tag_oids, budget)? {
            commits.insert(oid);
        }
    }
    Ok(commits.into_iter().collect())
}

/// What `cat-file --batch-check` says one remote-tip oid is in `at`'s object store. `missing` covers
/// every absent or unanswerable row exactly as the unrowed `missing` rows did before.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OidKind {
    Commit,
    Tag,
    Missing,
}

/// One memoized per-oid answer: the object's kind, a tag's peeled `^{commit}` target once read, the
/// object-store stamp it was read under, and its LRU tick.
#[derive(Clone)]
struct OidRead {
    kind: OidKind,
    peel: Option<String>,
    stamp: u64,
    tick: u64,
}


const OID_READS_CACHE_MAX: usize = 1 << 16;

/// Not StatCache: the stamp is the object store's own revision stamp, not a [`FileStamp`], and the cap
/// (65 536) is an ordered-eviction shape whose LRU order spans two key levels (common dir, then oid) —
/// StatCache keys one entry per key, not a nested map.
#[derive(Default)]
struct OidReads {
    tick: u64,
    total: usize,
    /// common git dir -> oid -> held answer.
    repos: HashMap<String, HashMap<String, OidRead>>,
    /// LRU order: tick -> (common, oid); every held answer owns exactly one slot at its current tick.
    order: BTreeMap<u64, (String, String)>,
}

impl OidReads {
    /// The held answer for `oid` in `common`'s object store while `stamp` still reads the same, touched
    /// for LRU. Answers read under any other stamp are misses, never served.
    fn get(&mut self, common: &str, oid: &str, stamp: u64) -> Option<OidRead> {
        let entry = self.repos.get_mut(common)?.get_mut(oid)?;
        if entry.stamp != stamp {
            return None;
        }
        self.tick += 1;
        let tick = self.tick;
        self.order.remove(&entry.tick);
        self.order.insert(tick, (common.to_string(), oid.to_string()));
        entry.tick = tick;
        Some(entry.clone())
    }

    /// Hold `read` for `oid` under `stamp`, evicting the least recently touched answers past the cap.
    fn put(&mut self, common: &str, oid: &str, kind: OidKind, peel: Option<String>, stamp: u64) {
        let old_tick = self
            .repos
            .get(common)
            .and_then(|repo| repo.get(oid))
            .map(|entry| entry.tick);
        if let Some(tick) = old_tick {
            self.order.remove(&tick);
            self.total -= 1;
        } else if self.total >= OID_READS_CACHE_MAX {
            while self.total >= OID_READS_CACHE_MAX {
                let Some((_, (c, o))) = self.order.pop_first() else { break };
                let mut empty = false;
                if let Some(repo) = self.repos.get_mut(&c) {
                    if repo.remove(&o).is_some() {
                        self.total -= 1;
                        empty = repo.is_empty();
                    }
                }
                if empty {
                    self.repos.remove(&c);
                }
            }
        }
        self.tick += 1;
        let tick = self.tick;
        self.order.insert(tick, (common.to_string(), oid.to_string()));
        self.repos
            .entry(common.to_string())
            .or_default()
            .insert(oid.to_string(), OidRead { kind, peel, stamp, tick });
        self.total += 1;
    }
}

fn ensure_oid_reads_heap_registered() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
    });
}

fn oid_reads_cache() -> &'static Mutex<OidReads> {
    static CACHE: OnceLock<Mutex<OidReads>> = OnceLock::new();
    ensure_oid_reads_heap_registered();
    CACHE.get_or_init(|| Mutex::new(OidReads::default()))
}

/// own-stamp: a fold over every pack of the store, not one file's identity
/// A digest of every directory and file a `cat-file` object answer can move with: the objects root, its
/// pack/ and info/alternates, every fanout directory a loose object lands in, and the replace refs and
/// packed-refs a lookup honors. Any fetch, repack, prune, alternate or replace moves one stamp, so a held
/// per-oid answer is only served while the store reads identically. None when a stamp cannot be read
/// without spawning git — then nothing is held.
fn oid_store_stamp(gitdir: &Path, common: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    let objects = common.join("objects");
    let mut buf = Vec::with_capacity(280 * 48);
    let mut push = |path: &Path| -> bool {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                buf.push(0);
                return true;
            }
            Err(_) => return false,
        };
        // A symlinked objects/, pack/ or fanout dir answers for its target; stamp the target, not the link.
        let meta = if meta.file_type().is_symlink() {
            match std::fs::canonicalize(path).and_then(std::fs::symlink_metadata) {
                Ok(t) => t,
                Err(_) => return false,
            }
        } else {
            meta
        };
        buf.extend_from_slice(&meta.dev().to_le_bytes());
        buf.extend_from_slice(&meta.ino().to_le_bytes());
        buf.extend_from_slice(&meta.len().to_le_bytes());
        buf.extend_from_slice(
            &(i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())).to_le_bytes(),
        );
        buf.extend_from_slice(
            &(i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())).to_le_bytes(),
        );
        buf.push(u8::from(meta.is_dir()));
        true
    };
    if !push(&objects) {
        return None;
    }
    for i in 0..256u32 {
        if !push(&objects.join(format!("{i:02x}"))) {
            return None;
        }
    }
    for path in [
        objects.join("pack"),
        objects.join("info").join("alternates"),
        common.join("refs").join("replace"),
        gitdir.join("refs").join("replace"),
        common.join("packed-refs"),
    ] {
        if !push(&path) {
            return None;
        }
    }
    let digest = fleetd_infra::crypto::sha256(&[buf.as_slice()]);
    Some(u64::from_le_bytes(digest[..8].try_into().unwrap_or([0; 8])))
}

/// The common git dir and object-store stamp `at`'s `cat-file` answers are held against, when both can
/// be read without spawning git.
fn oid_read_store(at: &str) -> Option<(String, u64)> {
    let (gitdir, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(at))?;
    let stamp = oid_store_stamp(&gitdir, &common)?;
    Some((common.to_string_lossy().into_owned(), stamp))
}

/// `oid^{commit}` peels for tag oids, memoized per (common, oid) under the object-store stamp — the
/// second half of [`commits_from_typed_rows`]' read and of [`resolve_local_oids`]' cached path. Answers
/// in input order is not assumed: batch-check replies one row per stdin line, so row `i` peels `todo[i]`.
fn peel_tag_commits(at: &str, tags: &[String], budget: Budget) -> Result<Vec<String>, LiveErr> {
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let store = oid_read_store(at);
    let mut out = Vec::with_capacity(tags.len());
    let mut todo: Vec<String> = Vec::new();
    if let Some((common, stamp)) = store.as_ref() {
        let mut guard = oid_reads_cache().lock().unwrap_or_else(|p| p.into_inner());
        for tag in tags {
            match guard.get(common, tag, *stamp) {
                Some(read) if read.kind == OidKind::Tag => match read.peel {
                    Some(peeled) => out.push(peeled),
                    None => todo.push(tag.clone()),
                },
                _ => todo.push(tag.clone()),
            }
        }
    } else {
        todo = tags.to_vec();
    }
    if !todo.is_empty() {
        let mut tag_in = String::with_capacity(todo.len() * 52);
        for oid in &todo {
            tag_in.push_str(oid);
            tag_in.push_str("^{commit}\n");
        }
        let (rc, peeled) = match run_attr_git_budget(
            at,
            &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(tag_in.as_bytes()),
            budget,
        ) {
            Ok(res) => res,
            Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
            Err(_) => return Err(LiveErr::Unreadable),
        };
        if rc != 0 {
            return Err(LiveErr::Unreadable);
        }
        let lines = py_splitlines(&peeled);
        if lines.len() != todo.len() {
            return Err(LiveErr::Unreadable);
        }
        let mut guard = store
            .as_ref()
            .map(|_| oid_reads_cache().lock().unwrap_or_else(|p| p.into_inner()));
        for (tag_oid, row) in todo.iter().zip(lines) {
            let Some((oid, ty)) = row.split_once(' ') else { return Err(LiveErr::Unreadable) };
            if ty != "commit" || !is_oid(oid) {
                return Err(LiveErr::Unreadable);
            }
            out.push(oid.to_string());
            if let (Some(g), Some((common, stamp))) = (guard.as_mut(), store.as_ref()) {
                g.put(common, tag_oid, OidKind::Tag, Some(oid.to_string()), *stamp);
            }
        }
    }
    Ok(out)
}

fn resolve_local_oids(at: &str, unique_oids: &[String], budget: Budget) -> Result<Vec<String>, LiveErr> {
    if unique_oids.is_empty() {
        return Ok(Vec::new());
    }
    let store = oid_read_store(at);
    let mut kinds: HashMap<String, OidKind> = HashMap::with_capacity(unique_oids.len());
    let mut to_check: Vec<String> = Vec::new();
    if let Some((common, stamp)) = store.as_ref() {
        let mut guard = oid_reads_cache().lock().unwrap_or_else(|p| p.into_inner());
        for oid in unique_oids {
            match guard.get(common, oid, *stamp) {
                Some(read) => {
                    kinds.insert(oid.clone(), read.kind);
                }
                None => to_check.push(oid.clone()),
            }
        }
    } else {
        to_check = unique_oids.to_vec();
    }
    if !to_check.is_empty() {
        let mut batch_in = String::with_capacity(to_check.len() * 41);
        for oid in &to_check {
            batch_in.push_str(oid);
            batch_in.push('\n');
        }
        let (rc, present) = match run_attr_git_budget(
            at,
            &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(batch_in.as_bytes()),
            budget,
        ) {
            Ok(res) => res,
            Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
            Err(_) => return Err(LiveErr::Unreadable),
        };
        if rc != 0 {
            return Err(LiveErr::Unreadable);
        }
        let mut guard = store
            .as_ref()
            .map(|_| oid_reads_cache().lock().unwrap_or_else(|p| p.into_inner()));
        for row in py_splitlines(&present) {
            let Some((oid, ty)) = row.split_once(' ') else { return Err(LiveErr::Unreadable) };
            let kind = match ty {
                "missing" => OidKind::Missing,
                "commit" => {
                    if !is_oid(oid) {
                        return Err(LiveErr::Unreadable);
                    }
                    OidKind::Commit
                }
                "tag" => {
                    if !is_oid(oid) {
                        return Err(LiveErr::Unreadable);
                    }
                    OidKind::Tag
                }
                _ => return Err(LiveErr::Unreadable),
            };
            kinds.insert(oid.to_string(), kind);
            if let (Some(g), Some((common, stamp))) = (guard.as_mut(), store.as_ref()) {
                if is_oid(oid) {
                    g.put(common, oid, kind, None, *stamp);
                }
            }
        }
    }
    // Assembly walks the answered rows' oids exactly as the unrowed-row parse did: an input no row
    // answered for contributes nothing, and a row's own `%(objectname)` is what lands in the result.
    let (mut commits, mut tags) = (BTreeSet::new(), BTreeSet::new());
    for (oid, kind) in &kinds {
        match kind {
            OidKind::Commit => {
                commits.insert(oid.clone());
            }
            OidKind::Tag => {
                tags.insert(oid.clone());
            }
            OidKind::Missing => {}
        }
    }
    let tag_oids: Vec<String> = tags.iter().cloned().collect();
    for oid in peel_tag_commits(at, &tag_oids, budget)? {
        commits.insert(oid);
    }
    Ok(commits.into_iter().collect())
}

const LS_REMOTE_CACHE_MAX: usize = 64;
const LS_REMOTE_CACHE_TTL: Duration = Duration::from_secs(60);
const LS_REMOTE_MAX_REFRESHERS: usize = 16;
const LS_REMOTE_BG_TIMEOUT: Duration = Duration::from_secs(10);

type LsRemoteKey = (Option<String>, String, Vec<String>);

#[derive(Default)]
struct LsRemoteCache {
    tick: u64,
    entries: HashMap<LsRemoteKey, (u64, Instant, Arc<Vec<String>>)>,
}

fn ensure_ls_remote_heap_registered() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
    });
}

fn ls_remote_cache() -> &'static Mutex<LsRemoteCache> {
    static CACHE: OnceLock<Mutex<LsRemoteCache>> = OnceLock::new();
    ensure_ls_remote_heap_registered();
    CACHE.get_or_init(|| Mutex::new(LsRemoteCache::default()))
}

/// The destinations being read off-path now, and the signal each read's end gives ([`refreshed_oids`] waits on it).
fn ls_remote_refreshing() -> &'static (Mutex<HashSet<LsRemoteKey>>, Condvar) {
    static SET: OnceLock<(Mutex<HashSet<LsRemoteKey>>, Condvar)> = OnceLock::new();
    SET.get_or_init(|| (Mutex::new(HashSet::new()), Condvar::new()))
}

fn end_ls_remote_refresh(key: &LsRemoteKey) {
    let (set, ended) = ls_remote_refreshing();
    set.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    ended.notify_all();
}

#[cfg(test)]
fn ls_remote_refresh_signal() -> &'static (Mutex<HashMap<LsRemoteKey, u64>>, Condvar) {
    static SIG: OnceLock<(Mutex<HashMap<LsRemoteKey, u64>>, Condvar)> = OnceLock::new();
    SIG.get_or_init(|| (Mutex::new(HashMap::new()), Condvar::new()))
}

struct RefreshGuard {
    key: LsRemoteKey,
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        end_ls_remote_refresh(&self.key);
        #[cfg(test)]
        {
            let (lock, cv) = ls_remote_refresh_signal();
            let mut counts = lock.lock().unwrap_or_else(|e| e.into_inner());
            *counts.entry(self.key.clone()).or_default() += 1;
            cv.notify_all();
        }
    }
}

fn ls_remote_key(at: &str, destination: &str, patterns: &[&str]) -> LsRemoteKey {
    (
        find_git_dir(at).map(|g| git_common_dir(&g)),
        destination.to_string(),
        if patterns.is_empty() { vec!["refs/*".into()] } else { patterns.iter().map(|s| (*s).to_string()).collect() },
    )
}

fn spawn_ls_remote_refresh(key: LsRemoteKey, at: &str, destination: &str, patterns: &[&str]) {
    {
        let mut refreshing = ls_remote_refreshing().0.lock().unwrap_or_else(|e| e.into_inner());
        if refreshing.contains(&key) || refreshing.len() >= LS_REMOTE_MAX_REFRESHERS {
            return;
        }
        refreshing.insert(key.clone());
    }
    let at_owned = at.to_string();
    let dest_owned = destination.to_string();
    let pats_owned: Vec<String> = patterns.iter().map(|s| (*s).to_string()).collect();
    let spawn_key = key.clone();
    let spawned = std::thread::Builder::new()
        .name("git-ls-remote-refresh".into())
        .spawn(move || {
            let _guard = RefreshGuard { key: spawn_key.clone() };
            let pat_refs: Vec<&str> = pats_owned.iter().map(String::as_str).collect();
            let bg_budget = Budget { deadline: Instant::now() + LS_REMOTE_BG_TIMEOUT };
            match fleetd_infra::dutyio::fold("git-ls-remote-refresh", || fetch_ls_remote_oids(&at_owned, &dest_owned, &pat_refs, bg_budget)) {
                Ok(oids) => {
                    let mut cache = ls_remote_cache().lock().unwrap_or_else(|e| e.into_inner());
                    cache.tick = cache.tick.wrapping_add(1);
                    let tick = cache.tick;
                    if !cache.entries.contains_key(&spawn_key) && cache.entries.len() >= LS_REMOTE_CACHE_MAX {
                        if let Some(evict) = cache
                            .entries
                            .iter()
                            .min_by_key(|(_, (t, _, _))| *t)
                            .map(|(k, _)| k.clone())
                        {
                            cache.entries.remove(&evict);
                        }
                    }
                    cache.entries.insert(spawn_key, (tick, Instant::now(), oids));
                }
                Err(_) => {
                    let mut cache = ls_remote_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if cache
                        .entries
                        .get(&spawn_key)
                        .is_some_and(|(_, fetched_at, _)| fetched_at.elapsed() >= LS_REMOTE_CACHE_TTL)
                    {
                        cache.entries.remove(&spawn_key);
                    }
                }
            }
        });
    if spawned.is_err() {
        end_ls_remote_refresh(&key);
    }
}

/// The held `ls-remote` answer for `key` while it is within its TTL.
fn fresh_ls_remote(key: &LsRemoteKey) -> Option<Arc<Vec<String>>> {
    let cache = ls_remote_cache().lock().unwrap_or_else(|e| e.into_inner());
    let (_, fetched_at, oids) = cache.entries.get(key)?;
    (fetched_at.elapsed() < LS_REMOTE_CACHE_TTL).then(|| Arc::clone(oids))
}

/// What the off-path read of `key` brings back, waited for within `budget`; None where it fails or outlasts it.
fn refreshed_oids(key: &LsRemoteKey, budget: Budget) -> Option<Arc<Vec<String>>> {
    let (set, ended) = ls_remote_refreshing();
    let refreshing = set.lock().unwrap_or_else(|e| e.into_inner());
    let wait = budget.remaining()?;
    let (refreshing, _) = ended.wait_timeout_while(refreshing, wait, |keys| keys.contains(key)).unwrap_or_else(|e| e.into_inner());
    drop(refreshing);
    fresh_ls_remote(key)
}

/// Whether `tips` fit under the cap of a tips answer (`git.published_tips`, `git.other_remote_tips`: one cap), with room
/// for its other fields.
pub(super) fn tips_fit_answer(ctx: &LiveFactContext, tips: &[String]) -> bool {
    let cap = ctx.caps.cap_for("git.published_tips").min(ctx.caps.cap_for("git.other_remote_tips"));
    tips.iter().map(|t| t.len() + 3).sum::<usize>() + (8 << 10) <= cap
}

/// The one way out for tips past the cap: an answer over it leaves the rule unanswered, which allows the push. They are
/// bounded to the push ([`attribution_clean::bound_for_push`]); None where that fails or is too long as well, and the
/// caller then vouches for nothing.
fn tips_within_cap(ctx: &LiveFactContext, at: &str, target: Option<&str>, tips: Vec<String>, budget: Budget) -> Option<Vec<String>> {
    if tips_fit_answer(ctx, &tips) { return Some(tips); }
    attribution_clean::bound_for_push(ctx, at, target, &tips, budget).filter(|bound| tips_fit_answer(ctx, bound))
}

/// Whether the push at `at` sends a credited commit that `published` does not cover: what the rule would refuse.
fn credited_past(ctx: &LiveFactContext, at: &str, target: Option<&str>, published: &[String], budget: Budget) -> bool {
    let Some(seconds) = budget.remaining_secs() else { return false; };
    let revs = attribution_clean::source_commits(ctx, at, target, budget).unwrap_or_else(|| vec!["HEAD".to_string()]);
    let setting = |key: &str| ctx.settings.get(key).cloned().unwrap_or(Value::Null);
    const MAX_COMMITS: i64 = 200;
    let ask = json!({
        "at": at, "revs": revs, "excluded": published, "seconds": seconds, "cap": MAX_COMMITS,
        "marks": setting("judge.attribution_marks"), "models": setting("judge.attribution_models"),
    });
    read_git_scan_commits(Some(ctx), &ask).is_ok_and(|scan| scan.get("hit").is_some_and(|hit| !hit.is_null()))
}

/// Read `ls-remote` tip OIDs without blocking the hook hot path on network RTT.
/// Local destinations (`names_local_path`) stay 100% live via `ls_remote_oids_in_flight`.
/// Network destinations serve fresh/stale entries from a bounded TTL cache and refresh off-path;
/// cold misses schedule a background refresh and immediately fail closed to local tracking refs.
/// A push that this answer would refuse waits for the refresh ([`read_git_published_tips`]).
fn ls_remote_oids_cached(at: &str, destination: &str, patterns: &[&str], budget: Budget) -> Result<Arc<Vec<String>>, LiveErr> {
    if destination.is_empty() || destination.starts_with('-') {
        return Err(LiveErr::Unreadable);
    }
    if names_local_path(destination) {
        return ls_remote_oids_in_flight(at, destination, patterns, budget);
    }
    #[cfg(test)]
    TEST_GIT_LOG.with(|cell| {
        if let Some(log) = cell.borrow_mut().as_mut() {
            log.push(GitCallLog { subcmd: "ls-remote-bg".into(), argc: 0, had_stdin: false });
        }
    });
    let key = ls_remote_key(at, destination, patterns);
    let lookup = {
        let mut cache = ls_remote_cache().lock().unwrap_or_else(|e| e.into_inner());
        let next_tick = cache.tick.wrapping_add(1);
        if let Some((tick, fetched_at, oids)) = cache.entries.get_mut(&key) {
            let fresh = fetched_at.elapsed() < LS_REMOTE_CACHE_TTL;
            *tick = next_tick;
            let oids = Arc::clone(oids);
            cache.tick = next_tick;
            Some((fresh, oids))
        } else {
            None
        }
    };
    match lookup {
        Some((true, oids)) => Ok(oids),
        Some((false, oids)) => {
            spawn_ls_remote_refresh(key, at, destination, patterns);
            Ok(oids)
        }
        None => {
            spawn_ls_remote_refresh(key, at, destination, patterns);
            Err(LiveErr::Unreadable)
        }
    }
}

struct LsFlight {
    state: Mutex<Option<Result<Arc<Vec<String>>, LiveErr>>>,
    cv: Condvar,
}

fn in_flight_ls() -> &'static Mutex<HashMap<LsRemoteKey, Arc<LsFlight>>> {
    static MAP: OnceLock<Mutex<HashMap<LsRemoteKey, Arc<LsFlight>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct FlightGuard {
    key: LsRemoteKey,
    flight: Arc<LsFlight>,
    finished: bool,
}

impl FlightGuard {
    fn finish(&mut self, res: Result<Arc<Vec<String>>, LiveErr>) {
        if self.finished { return; }
        self.finished = true;
        // Remove BEFORE waking waiters: zero TTL caching, strictly in-flight coalescing only.
        {
            let mut map = in_flight_ls().lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&self.key).is_some_and(|cur| Arc::ptr_eq(cur, &self.flight)) {
                map.remove(&self.key);
            }
        }
        *self.flight.state.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
        self.flight.cv.notify_all();
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) { self.finish(Err(LiveErr::Unreadable)); }
}

fn fetch_ls_remote_oids(at: &str, destination: &str, patterns: &[&str], budget: Budget) -> Result<Arc<Vec<String>>, LiveErr> {
    if destination.is_empty() || destination.starts_with('-') {
        return Err(LiveErr::Unreadable);
    }
    let mut ls_args = vec!["ls-remote", "--refs", "--", destination];
    if patterns.is_empty() { ls_args.push("refs/*"); } else { ls_args.extend_from_slice(patterns); }
    let (rc, out) = match run_attr_git_budget(at, &ls_args, None, budget) {
        Ok(res) => res,
        Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
        Err(_) => return Err(LiveErr::Unreadable),
    };
    if rc != 0 { return Err(LiveErr::Unreadable); }
    if out.is_empty() { return Ok(Arc::new(Vec::new())); }
    let mut unique = BTreeSet::new();
    for line in py_splitlines(&out) {
        let Some((oid, ref_name)) = line.split_once('\t') else { return Err(LiveErr::Unreadable); };
        if !ref_name.starts_with("refs/") || !is_oid(oid) { return Err(LiveErr::Unreadable); }
        unique.insert(oid.to_string());
    }
    Ok(Arc::new(unique.into_iter().collect()))
}

/// Coalesce strictly overlapping concurrent `ls-remote` calls (0 ms TTL: never cached after completion).
fn ls_remote_oids_in_flight(at: &str, destination: &str, patterns: &[&str], budget: Budget) -> Result<Arc<Vec<String>>, LiveErr> {
    if budget.remaining().is_none() { return Err(LiveErr::Unreadable); }
    let key = ls_remote_key(at, destination, patterns);
    let existing = {
        let mut map = in_flight_ls().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flight) = map.get(&key) {
            Some(Arc::clone(flight))
        } else {
            let flight = Arc::new(LsFlight { state: Mutex::new(None), cv: Condvar::new() });
            map.insert(key.clone(), Arc::clone(&flight));
            let mut guard = FlightGuard { key, flight, finished: false };
            drop(map);
            let res = fetch_ls_remote_oids(at, destination, patterns, budget);
            guard.finish(res.clone());
            return res;
        }
    };
    if let Some(flight) = existing {
        let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.is_none() {
            let Some(rem) = budget.remaining() else {
                return Err(LiveErr::Unreadable);
            };
            let (guard, timed) = flight.cv.wait_timeout(st, rem).unwrap_or_else(|e| e.into_inner());
            st = guard;
            if timed.timed_out() && st.is_none() { return Err(LiveErr::Unreadable); }
        }
        match st.clone().unwrap() {
            Ok(oids) => return Ok(oids),
            Err(LiveErr::Truncated) => return Err(LiveErr::Truncated),
            Err(LiveErr::Unreadable) => {
                // Leader may have had a shorter timeout; retry once if our own budget remains.
                if budget.remaining().is_some_and(|rem| rem > Duration::from_millis(50)) {
                    return fetch_ls_remote_oids(at, destination, patterns, budget);
                }
                return Err(LiveErr::Unreadable);
            }
        }
    }
    Err(LiveErr::Unreadable)
}

enum RefSource<'a> {
    Destination(&'a [&'a str]),
    ApprovedUpstream,
}

fn live_commits(ctx: Option<&LiveFactContext>, at: &str, destination: &str, budget: Budget, source: RefSource<'_>) -> Result<Vec<String>, LiveErr> {
    let patterns = match source {
        RefSource::Destination(patterns) => patterns,
        RefSource::ApprovedUpstream => &["refs/heads/*", "refs/tags/*"],
    };
    // The author rule alone also accepts explicitly named local repositories, by direct ref read.
    if let (Some(dest), Some(prefixes)) = (local_dest(ctx, at, destination), for_each_ref_prefixes(patterns)) {
        match dest {
            LocalDest::SelfRepo => {
                let mut args: Vec<&str> = Vec::with_capacity(2 + prefixes.len());
                args.extend(["for-each-ref", "--format=%(objectname) %(objecttype)"]);
                args.extend(prefixes.iter().map(String::as_str));
                let (rc, out) = match run_attr_git_budget(at, &args, None, budget) {
                    Ok(res) => res,
                    Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
                    Err(_) => return Err(LiveErr::Unreadable),
                };
                if rc != 0 { return Err(LiveErr::Unreadable); }
                if out.is_empty() { return Ok(Vec::new()); }
                return commits_from_typed_rows(at, &out, budget);
            }
            LocalDest::Worktree(ref path) | LocalDest::Bare(ref path) => {
                let mut args: Vec<&str> = Vec::with_capacity(2 + prefixes.len());
                args.extend(["for-each-ref", "--format=%(objectname)"]);
                args.extend(prefixes.iter().map(String::as_str));
                let run = if matches!(dest, LocalDest::Bare(_)) {
                    run_attr_git_with_budget(None, Some(path), &args, None, budget)
                } else {
                    let Some(path_str) = path.to_str() else { return Err(LiveErr::Unreadable); };
                    run_attr_git_budget(path_str, &args, None, budget)
                };
                let (rc, out) = match run {
                    Ok(res) => res,
                    Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
                    Err(_) => return Err(LiveErr::Unreadable),
                };
                if rc != 0 { return Err(LiveErr::Unreadable); }
                let unique: BTreeSet<String> = py_splitlines(&out).into_iter().map(str::to_string).collect();
                if unique.iter().any(|o| !is_oid(o)) { return Err(LiveErr::Unreadable); }
                let oids: Vec<String> = unique.into_iter().collect();
                return resolve_local_oids(at, &oids, budget);
            }
        }
    }
    if matches!(source, RefSource::ApprovedUpstream) {
        let remaining = budget.remaining().ok_or(LiveErr::Unreadable)?;
        let oids = fleetd_infra::attribution::public_github_tips(destination, remaining).ok_or(LiveErr::Unreadable)?;
        return resolve_local_oids(at, &oids, budget);
    }
    let oids = ls_remote_oids_cached(at, destination, patterns, budget)?;
    resolve_local_oids(at, &oids, budget)
}

fn tracking_commits(ctx: Option<&LiveFactContext>, at: &str, target: &str, destination: &str, budget: Budget) -> Vec<String> {
    if target.is_empty() || target.starts_with('-') || target.contains(['*', '?', '[', '\\']) { return Vec::new(); }
    let fetched_urls = match super::git::remote_urls_no_spawn(ctx, at, target, false) {
        Some(urls) if !urls.is_empty() => urls,
        Some(_) => return Vec::new(),
        None => {
            let Ok((0, fetched)) = run_attr_git_budget(at, &["remote", "get-url", "--all", "--", target], None, budget) else {
                return Vec::new();
            };
            py_splitlines(&fetched).into_iter().map(str::to_owned).collect()
        }
    };
    if fetched_urls.len() != 1 || fetched_urls[0] != destination { return Vec::new(); }
    let prefix = format!("refs/remotes/{target}/");
    let Ok((0, refs)) = run_attr_git_budget(at, &["for-each-ref", "--format=%(objectname) %(objecttype)", &prefix], None, budget) else {
        return Vec::new();
    };
    let unique: BTreeSet<String> = py_splitlines(&refs).into_iter()
        .filter_map(|row| { let (oid, kind) = row.split_once(' ').unwrap_or((row, "")); (kind == "commit" && is_oid(oid)).then(|| oid.to_string()) })
        .collect();
    unique.into_iter().collect()
}

fn ref_absent_loose_and_packed(common: &Path, full_ref: &str) -> bool {
    use fleetd_infra::revlist_cache::{lookup_packed_ref_status, PackedRefStatus};
    let loose_absent = std::fs::symlink_metadata(common.join(full_ref))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if !loose_absent {
        return false;
    }
    matches!(
        lookup_packed_ref_status(common, full_ref),
        PackedRefStatus::Absent | PackedRefStatus::Missing
    )
}

/// Resolve `HEAD`, `refs/heads/*`, `refs/remotes/*`, or an unambiguous short branch name (`refs/heads/<rev>`)
/// to its lowercase 40-hex commit OID without spawning `git`. Fails closed (`None`) on any ambiguity, tag
/// collision, raw SHA, complex revspec, or reftable repo so callers fall back to `git`.
pub(super) fn resolve_commit_ref_unambiguous(at: &str, rev: &str) -> Option<String> {
    if let Some(sha) = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(Path::new(at), rev) {
        return Some(sha);
    }
    let trimmed = rev.trim();
    let base = trimmed.strip_suffix("^{commit}").unwrap_or(trimmed);
    if base.is_empty()
        || base.starts_with('-')
        || base.starts_with('/')
        || base.ends_with('/')
        || base.starts_with("refs/")
        || is_oid(base)
        || base.contains("..")
        || base.split('/').any(|seg| seg.is_empty() || seg == ".")
        || base.bytes().any(|b| b <= 0x20 || b == 0x7f || b":^~@*?[\\".contains(&b))
    {
        return None;
    }
    let (gitdir, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(at))?;
    if common.join("reftable").exists() {
        return None;
    }
    let full_head = format!("refs/heads/{base}");
    let sha = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(Path::new(at), &full_head)?;
    // Verify no colliding ref exists at higher or sibling lookup slots in gitrevisions(7).
    if !std::fs::symlink_metadata(gitdir.join(base))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return None;
    }
    for other in [
        format!("refs/{base}"),
        format!("refs/tags/{base}"),
        format!("refs/remotes/{base}"),
        format!("refs/remotes/{base}/HEAD"),
    ] {
        if !ref_absent_loose_and_packed(&common, &other) {
            return None;
        }
    }
    Some(sha)
}

pub(crate) fn read_git_rev_parse(ctx: Option<&LiveFactContext>, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.rev_parse wants object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.rev_parse wants at: string")?;
    let rev = obj.get("rev").and_then(Value::as_str).ok_or("git.rev_parse wants rev: string")?;
    let secs = req_seconds(obj, "git.rev_parse")?;
    let Ok(budget) = Budget::from_seconds(secs, ctx.and_then(|c| c.deadline), LOCAL_DEADLINE_RESERVE) else {
        return Ok(Value::Null);
    };
    if let Some(sha) = resolve_commit_ref_unambiguous(at, rev) {
        return Ok(json!({ "rc": 0, "out": format!("{sha}\n") }));
    }
    let spec = format!("{rev}^{{commit}}");
    Ok(match run_attr_git_budget(at, &["rev-parse", "--verify", "--end-of-options", &spec], None, budget) {
        Ok((rc, out)) => json!({ "rc": rc, "out": out }),
        Err(_) => Value::Null,
    })
}

fn escape_ere(s: &str) -> String {
    const ERE_META: &str = ".^$*+?()[]{}\\|";
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ERE_META.contains(ch) { out.push('\\'); }
        out.push(ch);
    }
    out
}

fn resolve_default_target(ctx: Option<&LiveFactContext>, at: &str, budget: Budget) -> Option<String> {
    let (_gitdir, cur) = git_head_info(at);
    if let Some(target) = super::git::default_push_target_no_spawn(ctx, at, cur.as_deref()) {
        return Some(target);
    }
    let Some(b) = cur else {
        let Ok((rc, out)) = run_attr_git_budget(at, &["config", "--get", "remote.pushDefault"], None, budget) else {
            return None;
        };
        if rc == 0 {
            let trimmed = out.trim_matches(is_py_space);
            if !trimmed.is_empty() { return Some(trimmed.to_string()); }
        }
        return Some("origin".to_string());
    };
    let pat = format!("^(branch\\.{}\\.(pushremote|remote)|remote\\.pushdefault)$", escape_ere(&b));
    let Ok((rc, out)) = run_attr_git_budget(at, &["config", "--null", "--get-regexp", &pat], None, budget) else {
        return None;
    };
    if rc != 0 { return Some("origin".to_string()); }
    let push_key = format!("branch.{b}.pushremote");
    let rem_key = format!("branch.{b}.remote");
    let (mut push_remote, mut push_default, mut branch_remote) = (None, None, None);
    for rec in out.split('\0').filter(|r| !r.is_empty()) {
        let (k, v) = rec.split_once('\n').unwrap_or((rec, ""));
        let val = {
            let t = v.trim_matches(is_py_space);
            (!t.is_empty()).then(|| t.to_string())
        };
        if k == push_key { push_remote = val; }
        else if k == "remote.pushdefault" { push_default = val; }
        else if k == rem_key { branch_remote = val; }
    }
    Some(push_remote.or(push_default).or(branch_remote).unwrap_or_else(|| "origin".to_string()))
}

/// `ctx`, the live call, lets a push whose whole history is clean skip the destination's read
/// ([`attribution_clean`]); a local destination is always read live.
pub(crate) fn read_git_published_tips(ctx: Option<&LiveFactContext>, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.published_tips wants object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.published_tips wants at: string")?;
    let target_arg = match obj.get("target") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return Err("git.published_tips target must be a string or null".into()),
    };
    let secs = req_seconds(obj, "git.published_tips")?;
    let Ok(budget) = Budget::from_seconds(secs, ctx.and_then(|c| c.deadline), REMOTE_DEADLINE_RESERVE) else {
        return Ok(json!({ "ok": false, "commits": [], "target": null, "destination": null }));
    };
    let named = target_arg.clone();
    let target = match target_arg {
        Some(t) => t,
        None => match resolve_default_target(ctx, at, budget) {
            Some(t) => t,
            None => return Ok(json!({ "ok": false, "commits": [], "target": null, "destination": null })),
        },
    };
    let destination = match super::git::remote_urls_no_spawn(ctx, at, &target, true) {
        Some(urls) if urls.len() == 1 => urls[0].clone(),
        Some(urls) if urls.len() > 1 => {
            return Ok(json!({ "ok": false, "commits": [], "target": null, "destination": null }));
        }
        Some(_) => target.clone(),
        None => {
            let Ok((rc, out)) = run_attr_git_budget(at, &["remote", "get-url", "--push", "--all", "--", &target], None, budget) else {
                return Ok(json!({ "ok": false, "commits": [], "target": null, "destination": null }));
            };
            if rc == 0 {
                let urls = py_splitlines(&out);
                if urls.len() != 1 { return Ok(json!({ "ok": false, "commits": [], "target": null, "destination": null })); }
                urls[0].to_string()
            } else {
                target.clone()
            }
        }
    };
    if let Some(ctx) = ctx.filter(|_| !names_local_path(&destination)) {
        if let Some(mut clean) = attribution_clean::tips_for_push(ctx, at, named.as_deref(), budget) {
            // The mark carries the clean path to `git.scan_commits` (the rule hands `commits` on as its exclusions).
            clean.push(attribution_clean::CLEAN_MARK.to_string());
            return Ok(json!({ "ok": false, "commits": clean, "target": target, "destination": destination, "clean": true }));
        }
    }
    let patterns = ["refs/*"];
    let network = (!names_local_path(&destination)).then(|| ls_remote_key(at, &destination, &patterns));
    let was_fresh = network.as_ref().is_some_and(|key| fresh_ls_remote(key).is_some());
    let (mut ok, mut commits) = match live_commits(ctx, at, &destination, budget, RefSource::Destination(&patterns)) {
        Ok(commits) => (true, commits),
        Err(LiveErr::Truncated | LiveErr::Unreadable) => (false, tracking_commits(ctx, at, &target, &destination, budget)),
    };
    // A network destination answers from what is held, so a first or stale read can miss commits it already has. That
    // costs nothing while the push is clean past them; one it would refuse waits for the read under way. A read that
    // fails or outlasts the budget changes nothing.
    if let (Some(ctx), Some(key), false) = (ctx, &network, ok && was_fresh) {
        if credited_past(ctx, at, named.as_deref(), &commits, budget) {
            if let Some(Ok(live)) = refreshed_oids(key, budget).map(|oids| resolve_local_oids(at, &oids, budget)) {
                (ok, commits) = (true, live);
            }
        }
    }
    if ok {
        // Only the published commits that bound this push: every tip of a busy remote outgrows the answer cap.
        if let Some(bound) = ctx.and_then(|c| attribution_clean::bound_for_push(c, at, named.as_deref(), &commits, budget)) {
            commits = bound;
        }
    }
    if let Some(ctx) = ctx {
        let fit = tips_within_cap(ctx, at, named.as_deref(), commits, budget);
        ok &= fit.is_some();
        commits = fit.unwrap_or_default();
    }
    Ok(json!({ "ok": ok, "commits": commits, "target": target, "destination": destination }))
}

pub(crate) fn read_git_other_remote_tips(ctx: Option<&LiveFactContext>, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.other_remote_tips wants object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.other_remote_tips wants at: string")?;
    let target = match obj.get("target") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        _ => return Err("git.other_remote_tips target must be a string or null".into()),
    };
    let destination = match obj.get("destination") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        _ => return Err("git.other_remote_tips destination must be a string or null".into()),
    };
    let secs = req_seconds(obj, "git.other_remote_tips")?;
    let Ok(budget) = Budget::from_seconds(secs, ctx.and_then(|c| c.deadline), REMOTE_DEADLINE_RESERVE) else {
        return Ok(json!([]));
    };
    let approved: Vec<String> = ctx.and_then(|c| c.settings.get("judge.attribution_upstreams").and_then(Value::as_array))
        .map(|words| words.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let lines = |args: &[&str]| match run_attr_git_budget(at, args, None, budget) {
        Ok((0, out)) => Some(py_splitlines(&out).into_iter().map(str::to_owned).collect::<Vec<_>>()),
        _ => None,
    };
    let extra = fleetd_infra::attribution::other_remote_tips(
        &approved,
        target,
        destination,
        || super::git::remote_names_no_spawn(ctx, at).or_else(|| lines(&["remote"])),
        |name| super::git::remote_urls_no_spawn(ctx, at, name, false).or_else(|| lines(&["remote", "get-url", "--all", "--", name])),
        |_name, url| live_commits(ctx, at, url, budget, RefSource::ApprovedUpstream).ok(),
    );
    let extra = match ctx {
        Some(ctx) => tips_within_cap(ctx, at, target, extra, budget).unwrap_or_default(),
        None => extra,
    };
    Ok(json!(extra))
}

/// `git.fork_parent`: what the parent of the fork at `destination` lends this push ([`forkparent::lent`], which git's own push
/// hook asks too). The rule asks once it has found a credit and before it refuses, and judges the rest again.
pub(crate) fn read_git_fork_parent(ctx: Option<&LiveFactContext>, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.fork_parent wants object")?;
    let word = |key: &str| obj.get(key).and_then(Value::as_str).ok_or_else(|| format!("git.fork_parent wants {key}: string"));
    let (at, destination) = (word("at")?, word("destination")?);
    let secs = req_seconds(obj, "git.fork_parent")?;
    let answer = |commits: Vec<String>, said: &str| Ok(json!({ "commits": commits, "said": said }));
    let Some((ctx, budget)) = ctx.zip(Budget::from_seconds(secs, ctx.and_then(|c| c.deadline), REMOTE_DEADLINE_RESERVE).ok()) else {
        return answer(Vec::new(), "There was no time left to ask GitHub what this is a fork of.");
    };
    let git = |args: &[&str], input: &str| run_attr_git_budget(at, args, Some(input.as_bytes()), budget).ok();
    let lent = forkparent::lent(destination, budget.remaining().unwrap_or_default(), &*ctx.fork_parent, git);
    let target = obj.get("target").and_then(Value::as_str);
    match tips_within_cap(ctx, at, target, lent.commits, budget) {
        Some(commits) => answer(commits, &lent.said),
        None => answer(Vec::new(), "The parent of this fork has more branches than this check can weigh."),
    }
}

const SCAN_COMMITS_CACHE_MAX: usize = 256;

/// `(common_git_dir, sorted_revs, excluded_digest, cap, words_key)` for immutable 40/64-hex commit scans.
type ScanCommitsKey = (String, Vec<String>, String, i64, String);

#[derive(Default)]
struct ScanCommitsCache {
    tick: u64,
    entries: HashMap<ScanCommitsKey, (u64, Option<(String, String)>)>,
}

fn scan_commits_cache() -> &'static Mutex<ScanCommitsCache> {
    static CACHE: OnceLock<Mutex<ScanCommitsCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(ScanCommitsCache::default())
    })
}

fn scan_commits_key(
    at: &str,
    rev_flags: &[&str],
    rev_refs: &[&str],
    excluded: &[String],
    cap: i64,
    words: &str,
) -> Option<ScanCommitsKey> {
    if !rev_flags.is_empty()
        || rev_refs.is_empty()
        || !rev_refs.iter().all(|r| is_oid(r))
        || !excluded.iter().all(|e| is_oid(e))
    {
        return None;
    }
    let gd = find_git_dir(at)?;
    let common = git_common_dir(&gd);
    let cd = Path::new(&common);
    if cd.join("shallow").exists() || cd.join("info").join("grafts").exists() {
        return None;
    }
    let mut revs: Vec<String> = rev_refs.iter().map(|s| (*s).to_owned()).collect();
    revs.sort();
    revs.dedup();
    let mut excl: Vec<&str> = excluded.iter().map(String::as_str).collect();
    excl.sort_unstable();
    excl.dedup();
    let mut buf = String::with_capacity(excl.len() * 41);
    for e in excl {
        buf.push_str(e);
        buf.push('\n');
    }
    let excl_digest = fleetd_infra::crypto::sha256_hex(buf.as_bytes());
    Some((common, revs, excl_digest, cap, words.to_owned()))
}

/// The credit a scan of this hook call read, by what it scanned: `(at, revs)`, `[sha, said]`.
pub(crate) type CreditRead = std::sync::Mutex<HashMap<(String, Vec<String>), Value>>;

/// `git.scan_commits`. A credit once read in this call stands until a scan that ran no longer finds it: a later scan of
/// the same revs that git could not run (its time ran out, a tip failed it) answers that credit, never "cannot tell", which
/// allows the push. Where no scan of the call read one, a failed scan is still null: nothing says the push carries any.
pub(crate) fn read_git_scan_commits(ctx: Option<&LiveFactContext>, args: &Value) -> Result<Value, String> {
    let answer = scan_commits(ctx, args)?;
    let Some(ctx) = ctx else { return Ok(answer); };
    let key = (args["at"].as_str().unwrap_or_default().to_string(), req_str_list(args.as_object().ok_or("git.scan_commits wants object")?, "revs", "git.scan_commits")?);
    let mut read = ctx.credit_read.lock().unwrap_or_else(|e| e.into_inner());
    if answer["rc"] != json!(0) { return Ok(read.get(&key).cloned().unwrap_or(answer)); }
    if answer["hit"].is_null() { read.remove(&key); } else { read.insert(key, answer.clone()); }
    Ok(answer)
}

fn scan_commits(ctx: Option<&LiveFactContext>, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.scan_commits wants object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.scan_commits wants at: string")?;
    let revs = req_str_list(obj, "revs", "git.scan_commits")?;
    let excluded = req_str_list(obj, "excluded", "git.scan_commits")?;
    let cap = obj.get("cap").and_then(Value::as_i64).ok_or("git.scan_commits wants cap: integer")?;
    let secs = req_seconds(obj, "git.scan_commits")?;
    let Ok(budget) = Budget::from_seconds(secs, ctx.and_then(|c| c.deadline), LOCAL_DEADLINE_RESERVE) else {
        return Ok(Value::Null);
    };
    let marks: Vec<String> = req_str_list(obj, "marks", "git.scan_commits")?.into_iter().map(|s| py_casefold(&s)).collect();
    let models: Vec<String> = req_str_list(obj, "models", "git.scan_commits")?.into_iter().map(|s| py_casefold(&s)).collect();
    let mut rev_flags: Vec<&str> = Vec::new();
    let mut rev_refs: Vec<&str> = Vec::new();
    for r in &revs {
        match r.as_str() {
            "--all" | "--branches" | "--tags" => rev_flags.push(r.as_str()),
            s if s.starts_with('-') => return Ok(Value::Null),
            s => rev_refs.push(s),
        }
    }
    let words = attribution_clean::words_key(&marks, &models);
    let marked = excluded.iter().any(|e| e == attribution_clean::CLEAN_MARK);
    let tips: Vec<String> = excluded.iter().filter(|e| *e != attribution_clean::CLEAN_MARK).cloned().collect();
    let held = tips.iter().all(|e| is_oid(e)) && attribution_clean::all_held(at, &words, &tips);
    if marked || held {
        // Fast path: every target commit is already one of the held clean tips -> rev-list <tip> ^<tip> is empty.
        if held && rev_flags.is_empty() && !rev_refs.is_empty() && rev_refs.iter().all(|r| tips.iter().any(|t| t == *r)) {
            return Ok(json!({ "rc": 0, "hit": null }));
        }
        // The clean path (`git.published_tips` skipped the destination and marked its answer), or exclusions that are
        // all tips held clean: read every commit, uncapped, past the held tips only while every one is still held, else
        // past none. The mark alone never vouches for an exclusion. A failed read is never "the push fails on its own"
        // (a held tip can fail by itself): the held tips are forgotten and the whole history is read, else null.
        let past = if held { tips } else { Vec::new() };
        let mut git_args: Vec<&str> = Vec::with_capacity(5 + rev_flags.len() + rev_refs.len());
        git_args.extend(["--no-replace-objects", "rev-list", "--no-commit-header", SCAN_FORMAT]);
        git_args.extend(rev_flags.iter().copied());
        git_args.push("--end-of-options");
        git_args.extend(rev_refs.iter().copied());
        if !past.is_empty() {
            let held_key = scan_commits_key(at, &rev_flags, &rev_refs, &past, -1, &words);
            if let Some(ref key) = held_key {
                let mut cache = scan_commits_cache().lock().unwrap_or_else(|e| e.into_inner());
                let hit = cache.entries.get(key).map(|(_, ans)| ans.clone());
                if let Some(ans) = hit {
                    cache.tick = cache.tick.wrapping_add(1);
                    let tick = cache.tick;
                    if let Some(slot) = cache.entries.get_mut(key) {
                        slot.0 = tick;
                    }
                    return Ok(match ans {
                        Some((sha, said)) => json!({ "rc": 0, "hit": [sha, said] }),
                        None => json!({ "rc": 0, "hit": null }),
                    });
                }
            }
            let mut input = String::with_capacity(past.len() * 42);
            for sha in &past {
                input.push('^');
                input.push_str(sha);
                input.push('\n');
            }
            let mut with_past: Vec<&str> = Vec::with_capacity(6 + rev_flags.len() + rev_refs.len());
            with_past.extend(["--no-replace-objects", "rev-list", "--no-commit-header", SCAN_FORMAT, "--stdin"]);
            with_past.extend(rev_flags.iter().copied());
            with_past.push("--end-of-options");
            with_past.extend(rev_refs.iter().copied());
            if let Ok((0, out)) = run_attr_git_budget(at, &with_past, Some(input.as_bytes()), budget) {
                let found = find_credit_hit(&out, &marks, &models);
                if let Some(key) = held_key {
                    let mut cache = scan_commits_cache().lock().unwrap_or_else(|e| e.into_inner());
                    if !cache.entries.contains_key(&key) && cache.entries.len() >= SCAN_COMMITS_CACHE_MAX {
                        if let Some(oldest) = cache.entries.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) {
                            cache.entries.remove(&oldest);
                        }
                    }
                    cache.tick = cache.tick.wrapping_add(1);
                    let tick = cache.tick;
                    cache.entries.insert(key, (tick, found.clone()));
                }
                return Ok(match found {
                    Some((sha, said)) => json!({ "rc": 0, "hit": [sha, said] }),
                    None => json!({ "rc": 0, "hit": null }),
                });
            }
            attribution_clean::forget(at, &words);
        }
        return Ok(match run_attr_git_budget(at, &git_args, None, budget) {
            Ok((0, out)) => credit_hit(&out, &marks, &models),
            _ => Value::Null,
        });
    }
    let cache_key = (cap >= 0)
        .then(|| scan_commits_key(at, &rev_flags, &rev_refs, &excluded, cap, &words))
        .flatten();
    if let Some(ref key) = cache_key {
        let mut cache = scan_commits_cache().lock().unwrap_or_else(|e| e.into_inner());
        let hit = cache.entries.get(key).map(|(_, ans)| ans.clone());
        if let Some(ans) = hit {
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            if let Some(slot) = cache.entries.get_mut(key) {
                slot.0 = tick;
            }
            return Ok(match ans {
                Some((sha, said)) => json!({ "rc": 0, "hit": [sha, said] }),
                None => json!({ "rc": 0, "hit": null }),
            });
        }
    }
    let max_count = format!("--max-count={cap}");
    let use_stdin = !excluded.is_empty() && excluded.iter().all(|s| !s.contains(['\n', '\r']));
    let (rc, out) = if use_stdin {
        let mut seen = BTreeSet::new();
        let mut stdin_buf = String::with_capacity(excluded.len().saturating_mul(42));
        for sha in &excluded {
            if seen.insert(sha.as_str()) {
                stdin_buf.push('^');
                stdin_buf.push_str(sha);
                stdin_buf.push('\n');
            }
        }
        let mut git_args: Vec<&str> = Vec::with_capacity(8 + rev_flags.len() + rev_refs.len());
        git_args.extend([
            "--no-replace-objects",
            "rev-list",
            "--no-commit-header",
            &max_count,
            SCAN_FORMAT,
            "--stdin",
        ]);
        git_args.extend(rev_flags.iter().copied());
        git_args.push("--end-of-options");
        git_args.extend(rev_refs.iter().copied());
        let Ok(res) = run_attr_git_budget(at, &git_args, Some(stdin_buf.as_bytes()), budget) else {
            return Ok(Value::Null);
        };
        res
    } else {
        let neg: Vec<String> = excluded.iter().map(|sha| format!("^{sha}")).collect();
        let mut git_args: Vec<&str> = Vec::with_capacity(7 + rev_flags.len() + rev_refs.len() + neg.len());
        git_args.extend(["--no-replace-objects", "rev-list", "--no-commit-header", &max_count, SCAN_FORMAT]);
        git_args.extend(rev_flags.iter().copied());
        git_args.push("--end-of-options");
        git_args.extend(rev_refs.iter().copied());
        git_args.extend(neg.iter().map(String::as_str));
        let Ok(res) = run_attr_git_budget(at, &git_args, None, budget) else { return Ok(Value::Null); };
        res
    };
    if rc != 0 { return Ok(json!({ "rc": rc, "hit": null })); }
    let found = find_credit_hit(&out, &marks, &models);
    if let Some(key) = cache_key {
        let mut cache = scan_commits_cache().lock().unwrap_or_else(|e| e.into_inner());
        if !cache.entries.contains_key(&key) && cache.entries.len() >= SCAN_COMMITS_CACHE_MAX {
            if let Some(oldest) = cache.entries.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) {
                cache.entries.remove(&oldest);
            }
        }
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(key, (tick, found.clone()));
    }
    Ok(match found {
        Some((sha, said)) => json!({ "rc": 0, "hit": [sha, said] }),
        None => json!({ "rc": 0, "hit": null }),
    })
}

const SCAN_FORMAT: &str = "--format=%x1e%H%x00%an%x00%ae%x00%cn%x00%ce%x00%B";

/// Characters of a credit line an answer carries; the refusal shows 120.
const SAID_MAX: usize = 1024;

fn find_credit_hit(out: &str, marks: &[String], models: &[String]) -> Option<(String, String)> {
    for row in out.split('\x1e') {
        let mut parts = row.splitn(6, '\x00');
        let (Some(sha), Some(an), Some(ae), Some(cn), Some(ce), Some(msg)) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) else { continue; };
        let author = format!("{an} <{ae}>");
        let committer = format!("{cn} <{ce}>");
        if let Some(said) = credit(msg, &author, &committer, marks, models) {
            // Cut: a credit line longer than the answer's cap would leave the rule unanswered.
            return Some((sha.to_owned(), said.chars().take(SAID_MAX).collect()));
        }
    }
    None
}

/// The first commit of a [`SCAN_FORMAT`] listing that credits a model, as `git.scan_commits` answers it.
fn credit_hit(out: &str, marks: &[String], models: &[String]) -> Value {
    match find_credit_hit(out, marks, models) {
        Some((sha, said)) => json!({ "rc": 0, "hit": [sha, said] }),
        None => json!({ "rc": 0, "hit": null }),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/facts/git_attribution/tests.rs"]
mod tests;
