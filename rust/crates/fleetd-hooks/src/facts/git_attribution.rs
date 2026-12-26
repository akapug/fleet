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

pub(super) fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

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

impl fleetd_infra::heap::HeapSize for OidRead {
    fn heap_bytes(&self) -> usize {
        fleetd_infra::heap::HeapSize::heap_bytes(&self.peel)
    }
}

const OID_READS_CACHE_MAX: usize = 1 << 16;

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
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "hooks.git_attribution.oid_reads",
                "facts/git_attribution.rs:oid_reads",
                "per-oid cat-file answers held against object-store stamps",
            )
            .bound(OID_READS_CACHE_MAX)
            .read(oid_reads_cache(), |r, st| {
                let entries: usize = st.repos.values().map(HashMap::len).sum();
                r.entries(entries).bytes(
                    (fleetd_infra::heap::HeapSize::heap_bytes(&st.repos)
                        .saturating_add(fleetd_infra::heap::HeapSize::heap_bytes(&st.order)))
                    as u64,
                )
            });
            Some(vec![r])
        });
    });
}

fn oid_reads_cache() -> &'static Mutex<OidReads> {
    static CACHE: OnceLock<Mutex<OidReads>> = OnceLock::new();
    ensure_oid_reads_heap_registered();
    CACHE.get_or_init(|| Mutex::new(OidReads::default()))
}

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
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "hooks.git_attribution.ls_remote",
                "facts/git_attribution.rs:ls_remote_cache",
                "TTL-cached network git ls-remote tip OIDs",
            )
            .bound(LS_REMOTE_CACHE_MAX)
            .read(ls_remote_cache(), |r, st| r.of(st.entries.len(), &st.entries));
            Some(vec![r])
        });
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
    let ask = json!({
        "at": at, "revs": revs, "excluded": published, "seconds": seconds, "cap": setting("judge.attribution_max_commits"),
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

fn live_commits(ctx: Option<&LiveFactContext>, at: &str, destination: &str, budget: Budget, patterns: &[&str]) -> Result<Vec<String>, LiveErr> {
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
    let (mut ok, mut commits) = match live_commits(ctx, at, &destination, budget, &patterns) {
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

fn plain_github_slug(url: &str) -> Option<String> {
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.~-".contains(c));
    let rest = if let Some(r) = url.strip_prefix("git@github.com:").or_else(|| url.strip_prefix("ssh://git@github.com/")) {
        r
    } else {
        let r = url.strip_prefix("https://")?;
        match r.strip_prefix("github.com/") {
            Some(r) => r,
            None => {
                let (user, host) = r.split_once('@')?;
                let (name, pass) = user.split_once(':').unwrap_or((user, ""));
                if !word(name) || !(pass.is_empty() || word(pass)) {
                    return None;
                }
                host.strip_prefix("github.com/")?
            }
        }
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest = rest.strip_suffix(".git").filter(|r| !r.ends_with('/')).unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    let ok = |s: &str, extra: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
    (ok(owner, "-") && ok(repo, "_.-") && !repo.trim_matches('.').is_empty()).then(|| format!("{owner}/{repo}"))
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
    if approved.is_empty() {
        return Ok(json!([]));
    }
    let remote_names: Vec<String> = match super::git::remote_names_no_spawn(ctx, at) {
        Some(names) => names,
        None => {
            let (rc, out) = match run_attr_git_budget(at, &["remote"], None, budget) {
                Ok(res) => res,
                Err(_) => return Ok(json!([])),
            };
            if rc != 0 { return Ok(json!([])); }
            py_splitlines(&out).into_iter().map(str::to_owned).collect()
        }
    };
    let approved_urls: BTreeSet<&str> = approved.iter().map(String::as_str).collect();
    let approved_slugs: BTreeSet<String> = approved.iter().map(|w| py_casefold(w)).collect();
    let mut extra = BTreeSet::new();
    for name in &remote_names {
        if name.is_empty() || target == Some(name.as_str()) { continue; }
        let urls: Vec<String> = match super::git::remote_urls_no_spawn(ctx, at, name, false) {
            Some(urls) => urls,
            None => {
                let (rc, fetched) = match run_attr_git_budget(at, &["remote", "get-url", "--all", "--", name], None, budget) {
                    Ok(res) => res,
                    Err(_) => continue,
                };
                if rc != 0 { continue; }
                py_splitlines(&fetched).into_iter().map(str::to_owned).collect()
            }
        };
        if urls.len() != 1 || destination == Some(urls[0].as_str()) { continue; }
        let verified = approved_urls.contains(urls[0].as_str())
            || approved_slugs.iter().any(|slug| plain_github_slug(&urls[0]).is_some_and(|s| *slug == py_casefold(&s)));
        if !verified { continue; }
        match live_commits(ctx, at, &urls[0], budget, &["refs/heads/*", "refs/tags/*"]) {
            Ok(commits) => extra.extend(commits),
            Err(LiveErr::Truncated | LiveErr::Unreadable) => {} // it lends nothing
        }
    }
    let extra: Vec<String> = extra.into_iter().collect();
    let extra = match ctx {
        Some(ctx) => tips_within_cap(ctx, at, target, extra, budget).unwrap_or_default(),
        None => extra,
    };
    Ok(json!(extra))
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
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "hooks.git_attribution.scan_commits",
                "facts/git_attribution.rs:SCAN_COMMITS_CACHE",
                "bounded immutable-OID git.scan_commits credit answers",
            )
            .bound(SCAN_COMMITS_CACHE_MAX);
            let Some(cache) = CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(cache, |r, st| r.of(st.entries.len(), &st.entries))])
        });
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
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("g5-git-attr-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("mkdir tmp");
            Self(p)
        }
        fn path(&self) -> &Path { &self.0 }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    fn record_git<T>(f: impl FnOnce() -> T) -> (T, Vec<GitCallLog>) {
        TEST_GIT_LOG.with(|c| *c.borrow_mut() = Some(Vec::new()));
        let res = f();
        let log = TEST_GIT_LOG.with(|c| c.borrow_mut().take()).unwrap_or_default();
        (res, log)
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn git_stdin(dir: &Path, args: &[&str], input: &str) {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git");
        child.stdin.as_mut().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    }

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["config", "user.name", "Owner Name"]);
        git(dir, &["config", "user.email", "owner@example.com"]);
    }

    fn commit(dir: &Path, name: &str, body: &str, msg: &str) -> String {
        fs::write(dir.join(name), body).unwrap();
        git(dir, &["add", name]);
        git(dir, &["commit", "-q", "-m", msg]);
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn p0_1_option_injection_in_destination_and_rev_parse_never_executes_or_parses_flags() {
        let tmp = TmpDir::new("p0-1-opt");
        let bare = tmp.path().join("other.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        let c1 = commit(&repo, "a.txt", "1\n", "clean base");
        git(&repo, &["push", "-q", bare.to_str().unwrap(), "main"]);

        let marker = tmp.path().join("pwned");
        let payload = format!("--upload-pack=touch {}", marker.display());

        // 1. Direct target starting with `-`: must never spawn ls-remote or execute payload.
        let (res, log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": payload,
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res["ok"], json!(false), "leading-dash target must fail closed: {res}");
        assert!(!marker.exists(), "upload-pack payload must never execute");
        assert!(
            !log.iter().any(|c| c.subcmd == "ls-remote"),
            "leading-dash destination must be rejected before spawning ls-remote: {log:?}"
        );

        // 1b. Empty target: must fail closed before spawning ls-remote.
        let (res_empty, log_empty) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": "",
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res_empty["ok"], json!(false), "empty target must fail closed: {res_empty}");
        assert!(
            !log_empty.iter().any(|c| c.subcmd == "ls-remote"),
            "empty destination must be rejected before spawning ls-remote: {log_empty:?}"
        );

        // 2. Remote URL in .git/config starting with `-`: must never spawn ls-remote or execute payload.
        git(&repo, &["config", "remote.evil.url", &payload]);
        let (res2, log2) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": "evil",
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res2["ok"], json!(false), "leading-dash remote URL must fail closed: {res2}");
        assert!(!marker.exists(), "configured upload-pack payload must never execute");
        assert!(
            !log2.iter().any(|c| c.subcmd == "ls-remote"),
            "leading-dash configured URL must be rejected before spawning ls-remote: {log2:?}"
        );

        // 3. Remote literally named `-v`: `--` before <target>/<name> lets remote get-url read it cleanly.
        git(&repo, &["remote", "add", "--", "-v", bare.to_str().unwrap()]);
        let dash_pub = read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "-v",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_eq!(dash_pub["ok"], json!(true), "remote named -v must resolve via `--`: {dash_pub}");
        assert!(dash_pub["commits"].as_array().unwrap().contains(&json!(c1)), "{dash_pub}");

        let mut upstream_settings = std::collections::BTreeMap::new();
        upstream_settings.insert(
            "judge.attribution_upstreams".to_string(),
            json!([bare.to_str().unwrap()]),
        );
        let upstream_ctx = LiveFactContext::new(
            repo.join("g"),
            repo.join("s"),
            super::super::Scalars::from_payload_with_seat(
                crate::Event::PreToolUse,
                &json!({ "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": repo.to_str().unwrap(), "tool_input": { "command": "git status" } }).as_object().unwrap().clone(),
                None,
            ),
            json!({}).as_object().unwrap().clone(),
            Default::default(),
            upstream_settings,
            super::super::FactCaps::default(),
            None,
        );
        let other = read_git_other_remote_tips(
            Some(&upstream_ctx),
            &json!({
                "at": repo.to_str().unwrap(),
                "target": "origin",
                "destination": null,
                "seconds": 5.0,
            }),
        )
        .unwrap();
        assert!(
            other.as_array().unwrap().contains(&json!(c1)),
            "other_remote_tips must pass `--` before remote name `-v` (with the -v URL named as the upstream): {other}"
        );

        // 4. rev-parse --verify must pass --end-of-options so flag-like revs are never parsed as options.
        let rp = read_git_rev_parse(None, &json!({
            "at": repo.to_str().unwrap(),
            "rev": "--git-path=foo",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_ne!(
            rp["rc"],
            json!(0),
            "rev-parse --verify must reject flag-like rev via --end-of-options: {rp}"
        );
    }

    #[test]
    fn p0_3b_git_replace_cannot_hide_ai_credit_on_live_scan_path() {
        let tmp = TmpDir::new("p0-3b-replace");
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let base = commit(&repo, "a.txt", "0\n", "clean base");
        let bad = commit(&repo, "b.txt", "1\n", "work\n\nCo-Authored-By: Claude <bot@example.com>");
        let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
        let clean_copy = git(&repo, &["commit-tree", &tree, "-p", &base, "-m", "clean replacement"]);
        git(&repo, &["replace", &bad, &clean_copy]);

        // Both live scan branches: stdin (non-empty excluded) and non-stdin (empty excluded).
        for excluded in [vec![base.clone()], Vec::new()] {
            let scan = read_git_scan_commits(None, &json!({
                "at": repo.to_str().unwrap(),
                "revs": [bad],
                "excluded": excluded,
                "cap": 200,
                "seconds": 5.0,
                "marks": ["anthropic"],
                "models": ["claude"],
            }))
            .unwrap();
            assert_eq!(scan["rc"], json!(0), "{scan}");
            assert_eq!(
                scan["hit"][0],
                json!(bad),
                "git replace must never hide an AI-credited commit on live scan path: {scan}"
            );
        }
    }

    #[test]
    fn p0_3c_scan_commits_supports_ref_selectors_and_rejects_unknown_flags() {
        let tmp = TmpDir::new("p0-3c-sel");
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let base = commit(&repo, "a.txt", "0\n", "clean base");

        git(&repo, &["checkout", "-q", "-b", "side-ai"]);
        let side_bad = commit(&repo, "side.txt", "1\n", "side\n\nCo-Authored-By: Claude <bot@example.com>");

        git(&repo, &["checkout", "-q", "--detach", &base]);
        let tag_bad = commit(&repo, "tag.txt", "2\n", "tagged\n\nCo-Authored-By: Claude <bot@example.com>");
        git(&repo, &["tag", "v-dirty", &tag_bad]);
        git(&repo, &["checkout", "-q", "main"]);

        // --branches finds side-ai while HEAD (main) is clean.
        let by_branches = read_git_scan_commits(None, &json!({
            "at": repo.to_str().unwrap(),
            "revs": ["--branches"],
            "excluded": [base],
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(by_branches["rc"], json!(0), "--branches must scan all branches: {by_branches}");
        assert_eq!(by_branches["hit"][0], json!(side_bad), "{by_branches}");

        // --tags finds v-dirty while HEAD (main) is clean (also with empty excluded / non-stdin path).
        for excluded in [vec![base.clone()], Vec::new()] {
            let by_tags = read_git_scan_commits(None, &json!({
                "at": repo.to_str().unwrap(),
                "revs": ["--tags"],
                "excluded": excluded,
                "cap": 200,
                "seconds": 5.0,
                "marks": ["anthropic"],
                "models": ["claude"],
            }))
            .unwrap();
            assert_eq!(by_tags["rc"], json!(0), "--tags must scan all tags: {by_tags}");
            assert_eq!(by_tags["hit"][0], json!(tag_bad), "{by_tags}");
        }

        // --all finds unpublished AI commit across all refs.
        let by_all = read_git_scan_commits(None, &json!({
            "at": repo.to_str().unwrap(),
            "revs": ["--all"],
            "excluded": [base],
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(by_all["rc"], json!(0), "--all must scan all refs: {by_all}");
        assert!(by_all["hit"].is_array(), "{by_all}");

        // Combined selector + explicit ref (`HEAD` + `--tags` as emitted for --follow-tags).
        let by_combo = read_git_scan_commits(None, &json!({
            "at": repo.to_str().unwrap(),
            "revs": ["HEAD", "--tags"],
            "excluded": [base],
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(by_combo["rc"], json!(0), "HEAD + --tags must scan both: {by_combo}");
        assert_eq!(by_combo["hit"][0], json!(tag_bad), "{by_combo}");

        // Unknown leading-`-` option must fail closed (Null), never return rc != 0.
        let bad_flag = read_git_scan_commits(None, &json!({
            "at": repo.to_str().unwrap(),
            "revs": ["--upload-pack=evil"],
            "excluded": [],
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert!(bad_flag.is_null(), "unknown leading-dash rev must fail closed as Null: {bad_flag}");
    }

    #[test]
    fn scan_commits_uses_stdin_for_large_excluded_set_without_argv_explosion() {
        let tmp = TmpDir::new("scan-stdin");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let base = commit(&repo, "base.txt", "0\n", "legacy\n\nCo-Authored-By: Claude <bot@example.com>");
        let mut excluded = vec![base.clone()];
        for i in 1..400 {
            excluded.push(format!("{i:040x}"));
        }
        // Only valid SHAs exist in git; create 400 refs pointing to `base` and duplicate/distinct commits.
        let mut real_excluded = vec![base.clone()];
        for i in 0..5 {
            let c = commit(&repo, "f.txt", &format!("{i}\n"), &format!("published {i}"));
            real_excluded.push(c);
        }
        // Duplicate the 6 real commits to 600 entries to simulate large excluded lists cleanly.
        let mut large_excluded = Vec::with_capacity(600);
        while large_excluded.len() < 600 {
            large_excluded.extend(real_excluded.iter().cloned());
        }
        large_excluded.truncate(600);
        let tip_clean = commit(&repo, "clean.txt", "ok\n", "clean commit");

        let (ans, log) = record_git(|| {
            read_git_scan_commits(None, &json!({
                "at": repo.to_str().unwrap(),
                "revs": [tip_clean],
                "excluded": large_excluded,
                "cap": 200,
                "seconds": 5.0,
                "marks": ["anthropic"],
                "models": ["claude"],
            }))
            .unwrap()
        });
        assert_eq!(ans, json!({ "rc": 0, "hit": null }));
        assert_eq!(log.len(), 1, "expected 1 rev-list call, got {log:?}");
        assert!(log[0].had_stdin, "rev-list must feed excluded commits via --stdin, got {log:?}");
        assert!(log[0].argc <= 16, "rev-list must not explode argv ({} args): {log:?}", log[0].argc);

        let tip_bad = commit(&repo, "bad.txt", "bad\n", "bad\n\nCo-Authored-By: Claude <bot@example.com>");
        let (bad_ans, bad_log) = record_git(|| {
            read_git_scan_commits(None, &json!({
                "at": repo.to_str().unwrap(),
                "revs": [tip_bad],
                "excluded": large_excluded,
                "cap": 200,
                "seconds": 5.0,
                "marks": ["anthropic"],
                "models": ["claude"],
            }))
            .unwrap()
        });
        assert_eq!(bad_ans["rc"], json!(0));
        assert_eq!(bad_ans["hit"][0], json!(tip_bad));
        assert!(bad_log[0].had_stdin && bad_log[0].argc <= 16);
    }

    #[test]
    fn published_tips_skips_rev_parse_peel_and_uses_for_each_ref_locally() {
        let tmp = TmpDir::new("pub-perf");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        let base = commit(&repo, "a.txt", "0\n", "base\n\nCo-Authored-By: Claude <bot@example.com>");
        let c2 = commit(&repo, "b.txt", "1\n", "second");
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", "origin", "main"]);

        // Seed 250 refs on the bare remote (with duplicate OIDs) plus an annotated tag + nested tag.
        let mut updates = String::new();
        for i in 0..250 {
            let oid = if i % 2 == 0 { &base } else { &c2 };
            updates.push_str(&format!("create refs/heads/lane/b{i} {oid}\n"));
        }
        git_stdin(&bare, &["update-ref", "--stdin"], &updates);
        git(&repo, &["tag", "-a", "-m", "t1", "v1", &base]);
        let t1 = git(&repo, &["rev-parse", "refs/tags/v1"]);
        git(&repo, &["tag", "-a", "-m", "t2", "v2", &t1]);
        git(&repo, &["push", "-q", "origin", "refs/tags/v1", "refs/tags/v2"]);

        // 1. Bare local remote: must NOT spawn rev-parse peel, must bound argv <= 16, and must peel tags.
        let (res, log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": "origin",
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res["ok"], json!(true));
        let commits: Vec<&str> = res["commits"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(commits.contains(&base.as_str()) && commits.contains(&c2.as_str()), "missing published commits: {commits:?}");
        assert!(
            !log.iter().any(|c| c.subcmd == "rev-parse"),
            "live_commits must not spawn rev-parse peel: {log:?}"
        );
        assert!(
            log.iter().all(|c| c.argc <= 16),
            "published_tips must not explode argv: {log:?}"
        );

        // 2. Local `.` push with commit-only refs: single for-each-ref (no ls-remote, no cat-file, no rev-parse).
        git(&repo, &["tag", "-d", "v1", "v2"]);
        let (dot_res, dot_log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": ".",
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(dot_res["ok"], json!(true));
        assert!(
            !dot_log.iter().any(|c| matches!(c.subcmd.as_str(), "ls-remote" | "cat-file" | "rev-parse")),
            "dot push with commit refs must use for-each-ref directly without ls-remote/cat-file/rev-parse: {dot_log:?}"
        );
    }

    #[test]
    fn resolve_local_oids_serves_settled_object_store_from_oid_reads_cache() {
        let tmp = TmpDir::new("oid-reads");
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let c1 = commit(&repo, "a.txt", "1\n", "first");
        let c2 = commit(&repo, "b.txt", "2\n", "second");
        git(&repo, &["tag", "-a", "-m", "v1", "v1", &c2]);
        let tag_oid = git(&repo, &["rev-parse", "v1^{tag}"]);
        let missing = "0".repeat(40);
        let oids = vec![c1.clone(), c2.clone(), tag_oid.clone(), missing.clone()];
        let budget = || Budget::from_seconds(5.0, None, Duration::ZERO).unwrap();
        let mut want = vec![c1.clone(), c2.clone()];
        want.sort();

        // Cold read: cat-file batch-checks for the kinds and the tag peel.
        let (first, cold) = record_git(|| resolve_local_oids(repo.to_str().unwrap(), &oids, budget()).unwrap());
        assert_eq!(first, want, "commit + peeled tag resolve to their commits, missing stays absent: {first:?}");
        assert!(
            cold.iter().any(|c| c.subcmd == "cat-file"),
            "cold resolve must read the object store live: {cold:?}"
        );

        // Settled store: the same oids cost no git child at all — only the stamp pass runs.
        let (second, warm) = record_git(|| resolve_local_oids(repo.to_str().unwrap(), &oids, budget()).unwrap());
        assert_eq!(second, want);
        assert!(warm.is_empty(), "settled object store must spawn no git child: {warm:?}");

        // A new commit moves the object-store stamp: the next read goes live again and sees it.
        let c3 = commit(&repo, "c.txt", "3\n", "third");
        let oids2 = vec![c1.clone(), c2.clone(), c3.clone(), tag_oid.clone(), missing.clone()];
        let mut want2 = vec![c1.clone(), c2.clone(), c3.clone()];
        want2.sort();
        let (third, moved) = record_git(|| resolve_local_oids(repo.to_str().unwrap(), &oids2, budget()).unwrap());
        assert_eq!(third, want2, "a moved object store must re-resolve live: {third:?}");
        assert!(
            moved.iter().any(|c| c.subcmd == "cat-file"),
            "moved object store must not be served from held answers: {moved:?}"
        );
        let (fourth, warm2) = record_git(|| resolve_local_oids(repo.to_str().unwrap(), &oids2, budget()).unwrap());
        assert_eq!(fourth, want2);
        assert!(warm2.is_empty(), "re-settled object store must spawn no git child: {warm2:?}");

        // The held answers register a bounded heap reading like the sibling caches.
        let reading = crate::census_row::of("hooks.git_attribution.oid_reads", fleetd_infra::heap::registered);
        assert_eq!(reading.bound, Some(OID_READS_CACHE_MAX));
        assert!(reading.entries >= 1, "heap reading must report live entries: {reading:?}");
    }

    #[test]
    fn bare_push_resolves_push_remote_in_one_config_call_with_regex_metachars() {
        let tmp = TmpDir::new("cfg-single");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        commit(&repo, "a.txt", "0\n", "base");
        git(&repo, &["checkout", "-q", "-b", "lane/Foo.Bar+1"]);
        git(&repo, &["remote", "add", "up", bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", "up", "lane/Foo.Bar+1"]);
        git(&repo, &["config", "branch.lane/Foo.Bar+1.remote", "up"]);
        // Distractor branch with lowercased name must NOT match case-sensitive subsection.
        git(&repo, &["config", "branch.lane/foo.bar+1.pushRemote", "wrong"]);

        let (res, log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": null,
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["target"], json!("up"));
        let cfg_calls = log.iter().filter(|c| c.subcmd == "config").count();
        assert!(cfg_calls <= 1, "bare push must resolve target in at most 1 git config call, got {log:?}");
    }

    #[test]
    fn non_commit_refs_fail_closed_and_deleted_remote_branch_never_cached() {
        let tmp = TmpDir::new("fail-closed");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        let c1 = commit(&repo, "a.txt", "0\n", "clean");
        let ai = commit(&repo, "b.txt", "1\n", "ai\n\nCo-Authored-By: Claude <bot@example.com>");
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", "origin", "main"]);

        // 1. Live push sees `ai` published; deleting the remote branch must immediately remove it (no stale cache).
        let first = read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_eq!(first["ok"], json!(true));
        assert!(first["commits"].as_array().unwrap().iter().any(|v| v == &json!(ai)));

        git(&bare, &["update-ref", "refs/heads/main", &c1]);
        let second = read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_eq!(second["ok"], json!(true));
        assert!(
            !second["commits"].as_array().unwrap().iter().any(|v| v == &json!(ai)),
            "deleted/rewound remote commit must NEVER stay cached as published: {second}"
        );

        // 2. A ref pointing to a tree object must fail closed (ok: false), not silently skip.
        let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
        git(&bare, &["update-ref", "refs/snap/tree", &tree]);
        let with_tree = read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_eq!(with_tree["ok"], json!(false), "tree ref must fail closed: {with_tree}");
    }

    fn push_ctx(cwd: &Path, command: &str) -> LiveFactContext {
        let payload = json!({
            "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": cwd.to_str().unwrap(),
            "tool_input": { "command": command },
        })
        .as_object()
        .unwrap()
        .clone();
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
        let mut settings = std::collections::BTreeMap::new();
        settings.insert("judge.attribution_marks".to_string(), json!(["anthropic"]));
        settings.insert("judge.attribution_models".to_string(), json!(["claude"]));
        settings.insert("judge.attribution_max_commits".to_string(), json!(200));
        LiveFactContext::new(cwd.join("g"), cwd.join("s"), scalars, payload, Default::default(), settings,
            super::super::FactCaps::default(), None)
    }

    fn clean_ask(at: &str, target: Option<&str>) -> Value {
        json!({ "at": at, "target": target, "seconds": 5.0 })
    }

    fn clean_repo(tag: &str) -> (TmpDir, PathBuf) {
        let tmp = TmpDir::new(tag);
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let repo = fs::canonicalize(&repo).unwrap();
        commit(&repo, "a.txt", "0\n", "clean root");
        // A network destination: the clean path never reads it, and a live read of it fails.
        git(&repo, &["remote", "add", "origin", "https://127.0.0.1:9/fleet/x.git"]);
        (tmp, repo)
    }

    #[test]
    fn clean_history_push_skips_the_destination_and_scan_reads_past_held_tips_uncapped() {
        let (tmp, repo) = clean_repo("clean-skip");
        let tip = commit(&repo, "b.txt", "1\n", "clean work mentioning claude in prose");
        let at = repo.to_str().unwrap();
        let ctx = push_ctx(&repo, "git push origin main");
        let ask = clean_ask(at, Some("origin"));

        // 1. A wholly clean history: no destination read, nothing taken as published, the pushed tip held clean.
        let (res, log) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
        assert_eq!((&res["clean"], &res["ok"]), (&json!(true), &json!(false)), "{res}");
        assert!(res["commits"].as_array().unwrap().contains(&json!(tip)), "{res}");
        assert!(
            !log.iter().any(|c| matches!(c.subcmd.as_str(), "ls-remote" | "ls-remote-bg")),
            "a clean history must not read the destination: {log:?}"
        );
        // 2. Held: zero rev-list calls (every source is already a held clean tip) and no scan.
        let (again, log2) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
        assert_eq!(again["clean"], json!(true), "{again}");
        assert_eq!(log2.iter().filter(|c| c.subcmd == "rev-list").count(), 0, "a held tip costs zero rev-list calls: {log2:?}");

        // 3. The ref moved past the held tips: a credit under more commits than `cap` is still read.
        let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
        let mut top = String::new();
        for i in 0..3 {
            top = commit(&repo, "d.txt", &format!("{i}\n"), "clean on top");
        }
        let scan = read_git_scan_commits(None, &json!({
            "at": at, "revs": [top], "excluded": again["commits"], "cap": 1, "seconds": 5.0,
            "marks": ["anthropic"], "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(scan["hit"][0], json!(bad), "past held clean tips every commit is read, not the first cap: {scan}");

        // 4. A credited history is never skipped: the destination read runs via the non-blocking network cache path.
        let (live, log3) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
        assert!(live.get("clean").is_none(), "{live}");
        assert!(!log3.iter().any(|c| c.subcmd == "ls-remote"), "network ls-remote must stay off hook thread: {log3:?}");
        assert!(log3.iter().any(|c| c.subcmd == "ls-remote-bg"), "credited history must consult network ls-remote path: {log3:?}");

        // 5. Local destinations are always read live: `.`, and a local bare whose config asks for ls-remote.
        let (clean_tmp, clean) = clean_repo("clean-local");
        let bare = clean_tmp.path().join("hidden.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        git(&bare, &["config", "uploadpack.hideRefs", "refs/hidden/"]);
        git(&clean, &["remote", "add", "hidden", bare.to_str().unwrap()]);
        let cat = clean.to_str().unwrap();
        let dot = read_git_published_tips(Some(&push_ctx(&clean, "git push . HEAD:refs/heads/x")), &clean_ask(cat, Some("."))).unwrap();
        assert!(dot.get("clean").is_none(), "{dot}");
        let (hidden, hlog) = record_git(|| {
            read_git_published_tips(Some(&push_ctx(&clean, "git push hidden main")), &clean_ask(cat, Some("hidden"))).unwrap()
        });
        assert!(hidden.get("clean").is_none() && hlog.iter().any(|c| c.subcmd == "ls-remote"), "{hidden} {hlog:?}");
        drop(tmp);
    }

    #[test]
    fn clean_history_path_only_reads_a_push_whose_command_line_names_its_refs() {
        let (_tmp, repo) = clean_repo("clean-select");
        commit(&repo, "b.txt", "1\n", "clean work");
        let at = repo.to_str().unwrap();
        let clean = |command: &str, target: Option<&str>| -> Value {
            let (res, log) = record_git(|| read_git_published_tips(Some(&push_ctx(&repo, command)), &clean_ask(at, target)).unwrap());
            assert!(!log.iter().any(|c| c.subcmd == "ls-remote"), "{command}: network ls-remote must not block hook thread: {log:?}");
            assert_eq!(res.get("clean").is_some(), !log.iter().any(|c| c.subcmd == "ls-remote-bg"), "{command}: {res} {log:?}");
            res
        };
        assert_eq!(clean("git push origin main", Some("origin"))["clean"], json!(true));
        for (command, target) in [
            ("git push", None),
            ("git push origin", Some("origin")),
            ("git push --all origin", Some("origin")),
            ("git push --tags origin main", Some("origin")),
            ("git push --fol origin main", Some("origin")),
            ("git push --mirror origin", Some("origin")),
            ("git push origin :", Some("origin")),
        ] {
            assert!(clean(command, target).get("clean").is_none(), "{command} selects refs the command line does not name");
        }
        git(&repo, &["config", "remote.origin.push", "refs/heads/other:refs/heads/main"]);
        assert!(clean("git push", None).get("clean").is_none(), "a bare push under remote.origin.push");
        assert!(clean("git push origin main", Some("origin")).get("clean").is_none(), "a named push under remote.origin.push");
    }

    #[test]
    fn a_held_tip_that_fails_to_read_never_answers_the_push_fails_on_its_own() {
        let (_tmp, repo) = clean_repo("clean-pruned");
        let at = repo.to_str().unwrap();
        git(&repo, &["checkout", "-q", "-b", "side"]);
        let side = commit(&repo, "s.txt", "1\n", "clean side work");
        let held = read_git_published_tips(Some(&push_ctx(&repo, "git push origin side")), &clean_ask(at, Some("origin"))).unwrap();
        assert_eq!(held["clean"], json!(true), "{held}");
        assert!(held["commits"].as_array().unwrap().contains(&json!(side)), "{held}");
        git(&repo, &["checkout", "-q", "main"]);
        git(&repo, &["branch", "-q", "-D", "side"]);
        git(&repo, &["reflog", "expire", "--expire=now", "--all"]);
        git(&repo, &["gc", "-q", "--prune=now"]);
        let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
        let scan = read_git_scan_commits(None, &json!({
            "at": at, "revs": [bad], "excluded": held["commits"], "cap": 200, "seconds": 5.0,
            "marks": ["anthropic"], "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(scan["hit"][0], json!(bad), "a held tip that fails to read must not answer rc != 0: {scan}");
    }

    #[test]
    fn a_proof_evicted_between_the_two_facts_reads_the_whole_history_uncapped() {
        let (_tmp, repo) = clean_repo("clean-evicted");
        commit(&repo, "b.txt", "1\n", "clean work");
        let at = repo.to_str().unwrap();
        let answer = read_git_published_tips(Some(&push_ctx(&repo, "git push origin main")), &clean_ask(at, Some("origin"))).unwrap();
        assert_eq!(answer["clean"], json!(true), "{answer}");
        super::super::attribution_clean::forget(at, &super::super::attribution_clean::words_key(&["anthropic".into()], &["claude".into()]));
        let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
        let mut top = String::new();
        for i in 0..3 {
            top = commit(&repo, "d.txt", &format!("{i}\n"), "clean on top");
        }
        let scan = read_git_scan_commits(None, &json!({
            "at": at, "revs": [top], "excluded": answer["commits"], "cap": 1, "seconds": 5.0,
            "marks": ["anthropic"], "models": ["claude"],
        }))
        .unwrap();
        assert!(scan.is_null() || scan["hit"][0] == json!(bad), "an evicted proof must refuse or cannot-decide, never pass: {scan}");
    }

    #[test]
    fn a_range_or_exclusion_source_never_holds_a_tip_over_a_credited_commit() {
        for poison in ["{c1}..lane", "lane ^{c1}", "+{c1}..lane:refs/heads/x"] {
            let (_tmp, repo) = clean_repo("clean-poison");
            let at = repo.to_str().unwrap();
            git(&repo, &["checkout", "-q", "-b", "lane"]);
            let c1 = commit(&repo, "c.txt", "1\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
            let c2 = commit(&repo, "d.txt", "2\n", "clean on top");
            let words = poison.replace("{c1}", &c1);
            let first = read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {words}"))), &clean_ask(at, Some("origin"))).unwrap();
            let plain = read_git_published_tips(Some(&push_ctx(&repo, "git push origin lane")), &clean_ask(at, Some("origin"))).unwrap();
            assert!(plain.get("clean").is_none(), "after {words}, a plain push of a credited history must not be clean: {plain}");
            let excluded = first["commits"].as_array().unwrap().iter().chain(plain["commits"].as_array().unwrap()).cloned().collect::<Vec<_>>();
            let scan = read_git_scan_commits(None, &json!({
                "at": at, "revs": [c2], "excluded": excluded, "cap": 200, "seconds": 5.0,
                "marks": ["anthropic"], "models": ["claude"],
            }))
            .unwrap();
            assert_eq!(scan["hit"][0], json!(c1), "after {words}, the credited commit must be found: {scan}");
            assert!(first.get("clean").is_none(), "{words}: revision syntax must take the live read: {first}");
            // The not-clean mark is keyed by the resolved commit: the same tip named by its id skips the walk.
            let (by_id, log) = record_git(|| {
                read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {c2}:refs/heads/y"))), &clean_ask(at, Some("origin"))).unwrap()
            });
            assert!(by_id.get("clean").is_none(), "{by_id}");
            // The clean walk feeds its sources on stdin; the one capped scan of a push about to refuse does not.
            assert!(!log.iter().any(|c| c.subcmd == "rev-list" && c.had_stdin), "a tip marked not clean by name is not walked again by id: {log:?}");
        }
    }

    #[test]
    fn clean_history_path_reads_only_sources_that_resolve_to_one_commit() {
        let (_tmp, repo) = clean_repo("clean-revsyntax");
        let at = repo.to_str().unwrap();
        git(&repo, &["checkout", "-q", "-b", "lane"]);
        let c1 = commit(&repo, "c.txt", "1\n", "clean one");
        let c2 = commit(&repo, "d.txt", "2\n", "clean two");
        git(&repo, &["tag", "-a", "-m", "t", "tg"]);
        let clean = |words: &str| -> Value {
            super::super::attribution_clean::forget(at, &super::super::attribution_clean::words_key(&["anthropic".into()], &["claude".into()]));
            read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {words}"))), &clean_ask(at, Some("origin"))).unwrap()
        };
        for words in [
            format!("{c1}..lane"),
            format!("{c1}...lane"),
            "lane^!".to_string(),
            "lane^@".to_string(),
            "lane^-".to_string(),
            format!("+^{c1}:refs/heads/x"),
            format!("lane ^{c1}"),
            "nope".to_string(),
        ] {
            assert!(clean(&words).get("clean").is_none(), "{words} names no single commit: the live read");
        }
        for words in ["lane".to_string(), format!("{c2}:refs/heads/x"), "lane~0:refs/heads/y".to_string(), "tg".to_string(), format!("+{c1}:refs/heads/z")] {
            let res = clean(&words);
            assert_eq!(res["clean"], json!(true), "{words} names one commit: the fast path: {res}");
        }
    }

    fn ls_remote_refresh_count(key: &LsRemoteKey) -> u64 {
        let (lock, _) = ls_remote_refresh_signal();
        lock.lock().unwrap_or_else(|e| e.into_inner()).get(key).copied().unwrap_or(0)
    }

    fn wait_for_ls_remote_refresh(key: &LsRemoteKey, prev: u64, max_wait: Duration) -> u64 {
        let (lock, cv) = ls_remote_refresh_signal();
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, timed) = cv
            .wait_timeout_while(guard, max_wait, |counts| counts.get(key).copied().unwrap_or(0) <= prev)
            .unwrap_or_else(|e| e.into_inner());
        let now = guard.get(key).copied().unwrap_or(0);
        assert!(
            !timed.timed_out() && now > prev,
            "timed out waiting for background ls-remote refresh (prev={prev}, now={now})"
        );
        now
    }

    fn age_ls_remote_cache_entry(key: &LsRemoteKey, age: Duration) {
        let mut cache = ls_remote_cache().lock().unwrap_or_else(|e| e.into_inner());
        let entry = cache.entries.get_mut(key).expect("expected cached ls-remote entry");
        entry.1 = Instant::now().checked_sub(age).expect("instant checked_sub");
    }

    #[test]
    fn cold_and_warm_network_ls_remote_never_blocks_hook_path() {
        use std::fs::OpenOptions;
        use std::os::unix::fs::PermissionsExt;

        let tmp = TmpDir::new("net-ls-remote-cache");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        let legacy_ai = commit(&repo, "legacy.txt", "0\n", "legacy\n\nCo-Authored-By: Claude <bot@example.com>");
        git(&repo, &["push", "-q", bare.to_str().unwrap(), "main"]);

        // Configure a network remote (`ssh://...`) whose transport is gated by a FIFO so any
        // synchronous `ls-remote` on the hook thread blocks instead of returning immediately.
        let count_file = tmp.path().join("ssh_count.txt");
        let done_file = tmp.path().join("ssh_done.txt");
        let gate_fifo = tmp.path().join("ssh_gate.fifo");
        let mkfifo = Command::new("mkfifo").arg(&gate_fifo).status().expect("mkfifo");
        assert!(mkfifo.success(), "mkfifo failed");

        let wrapper = tmp.path().join("ssh-wrap.sh");
        let script = format!(
            "#!/bin/sh\nprintf '1\\n' >> '{}'\nif [ -p '{}' ]; then\n  timeout 15 cat '{}' >/dev/null 2>&1 || true\nfi\nprintf 'done\\n' > '{}'\nexec git-upload-pack '{}'\n",
            count_file.display(),
            gate_fifo.display(),
            gate_fifo.display(),
            done_file.display(),
            bare.display(),
        );
        fs::write(&wrapper, script).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let ssh_count = || -> usize {
            fs::read_to_string(&count_file).map(|s| s.lines().count()).unwrap_or(0)
        };

        git(&repo, &["remote", "add", "origin", "ssh://slow.test/repo.git"]);
        git(&repo, &["config", "ssh.variant", "simple"]);
        git(&repo, &["config", "core.sshCommand", wrapper.to_str().unwrap()]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &legacy_ai]);

        let clean_tip = commit(&repo, "clean.txt", "1\n", "clean commit on top of legacy");
        git(&repo, &["checkout", "-q", "-b", "lane/dirty", &legacy_ai]);
        let dirty_ai = commit(&repo, "dirty.txt", "2\n", "new dirty\n\nCo-Authored-By: Claude <bot@example.com>");
        git(&repo, &["checkout", "-q", "main"]);

        let at = repo.to_str().unwrap();
        let cache_key = ls_remote_key(at, "ssh://slow.test/repo.git", &["refs/*"]);
        let prev_refreshes = ls_remote_refresh_count(&cache_key);

        // 1. Cold call: must NEVER run synchronous `ls-remote` on the hook thread; must return
        //    immediately with ok: false + local tracking commits while background refresh warms.
        let (cold, cold_log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": at,
                "target": "origin",
                "seconds": 3.0,
            }))
            .unwrap()
        });
        assert!(
            !cold_log.iter().any(|c| c.subcmd == "ls-remote"),
            "cold network read must not block hook thread on synchronous ls-remote: {cold_log:?}"
        );
        assert!(
            !done_file.exists(),
            "hook call must return before gated background ssh finishes"
        );
        assert_eq!(cold["ok"], json!(false), "cold miss must fail closed to tracking refs: {cold}");
        let cold_commits = cold["commits"].as_array().unwrap();
        assert!(
            cold_commits.contains(&json!(legacy_ai)),
            "cold fallback must include tracking ref commit: {cold}"
        );

        // With cold fallback commits, clean push is allowed while a dirty push is still refused.
        let clean_scan = read_git_scan_commits(None, &json!({
            "at": at,
            "revs": [clean_tip],
            "excluded": cold_commits,
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(clean_scan, json!({ "rc": 0, "hit": null }), "clean push must pass on cold fallback: {clean_scan}");

        let dirty_scan = read_git_scan_commits(None, &json!({
            "at": at,
            "revs": [dirty_ai],
            "excluded": cold_commits,
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(dirty_scan["rc"], json!(0), "{dirty_scan}");
        assert_eq!(dirty_scan["hit"][0], json!(dirty_ai), "dirty push must still refuse on cold fallback: {dirty_scan}");

        // Release the FIFO gate and wait on the Condvar for the background refresh to populate the cache.
        drop(OpenOptions::new().write(true).open(&gate_fifo).expect("release cold gate"));
        let count1 = wait_for_ls_remote_refresh(&cache_key, prev_refreshes, Duration::from_secs(5));
        let _ = fs::remove_file(&gate_fifo);
        assert_eq!(ssh_count(), 1, "cold miss should trigger exactly 1 background ssh invocation");

        // Delete local tracking ref so ONLY the cached `ls-remote` tips know `legacy_ai` is published.
        git(&repo, &["update-ref", "-d", "refs/remotes/origin/main"]);

        // 2. Warm call: must return immediately with ok: true + published legacy AI commit and 0 new ssh calls.
        let (warm, warm_log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": at,
                "target": "origin",
                "seconds": 3.0,
            }))
            .unwrap()
        });
        assert!(
            !warm_log.iter().any(|c| c.subcmd == "ls-remote"),
            "warm hit must never spawn synchronous ls-remote: {warm_log:?}"
        );
        assert_eq!(warm["ok"], json!(true), "warm cache hit must return ok: true: {warm}");
        assert!(
            warm["commits"].as_array().unwrap().contains(&json!(legacy_ai)),
            "warm cache hit must include published legacy AI commit: {warm}"
        );
        assert_eq!(ssh_count(), 1, "warm cache hit must trigger 0 new ssh invocations");

        // 3. Stale call: push a new commit to the bare repo, re-arm the FIFO gate, and age the cache
        //    entry past LS_REMOTE_CACHE_TTL. The hook call must STILL return immediately with the
        //    held commits while the background refresh runs off-path and updates the cache.
        git(&repo, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/extra"]);
        let _ = fs::remove_file(&done_file);
        let mkfifo2 = Command::new("mkfifo").arg(&gate_fifo).status().expect("mkfifo 2");
        assert!(mkfifo2.success(), "mkfifo 2 failed");
        age_ls_remote_cache_entry(&cache_key, LS_REMOTE_CACHE_TTL + Duration::from_secs(1));

        let (stale, stale_log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": at,
                "target": "origin",
                "seconds": 3.0,
            }))
            .unwrap()
        });
        assert!(
            !stale_log.iter().any(|c| c.subcmd == "ls-remote"),
            "stale hit must never block hook thread on synchronous ls-remote: {stale_log:?}"
        );
        assert!(
            !done_file.exists(),
            "stale hit must return before gated background refresh finishes"
        );
        assert_eq!(stale["ok"], json!(true), "stale cache hit must return ok: true: {stale}");
        assert!(
            stale["commits"].as_array().unwrap().contains(&json!(legacy_ai)),
            "stale cache hit must return held commits immediately: {stale}"
        );

        // Release stale refresh gate, wait for refresh completion, and verify updated tips are cached.
        drop(OpenOptions::new().write(true).open(&gate_fifo).expect("release stale gate"));
        let _count2 = wait_for_ls_remote_refresh(&cache_key, count1, Duration::from_secs(5));
        let _ = fs::remove_file(&gate_fifo);
        assert_eq!(ssh_count(), 2, "stale hit must kick off a background refresh");

        let (refreshed, refreshed_log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": at,
                "target": "origin",
                "seconds": 3.0,
            }))
            .unwrap()
        });
        assert!(!refreshed_log.iter().any(|c| c.subcmd == "ls-remote"), "{refreshed_log:?}");
        assert_eq!(refreshed["ok"], json!(true), "{refreshed}");
        let refreshed_commits = refreshed["commits"].as_array().unwrap();
        assert!(
            refreshed_commits.contains(&json!(legacy_ai)) && refreshed_commits.contains(&json!(clean_tip)),
            "refreshed cache must include newly published tip: {refreshed}"
        );
        assert_eq!(ssh_count(), 2, "fresh post-refresh hit must trigger 0 new ssh invocations");

        // 4. Verify heap registration with finite bound.
        let reading = crate::census_row::of("hooks.git_attribution.ls_remote", fleetd_infra::heap::registered);
        assert_eq!(reading.bound, Some(LS_REMOTE_CACHE_MAX));
        assert!(reading.entries >= 1, "heap reading must report live entries: {reading:?}");
    }

    #[test]
    fn wave9_warm_attribution_eliminates_redundant_git_spawns_and_invalidates() {
        let (_tmp, repo) = clean_repo("w9-zero-spawn");
        git(&repo, &["checkout", "-q", "-b", "lane/w9-demo"]);
        let c1 = commit(&repo, "f1.txt", "1\n", "clean work 1");
        let at = repo.to_str().unwrap();

        // 1. Short branch name rev-parse resolves with 0 git spawns and tracks branch advance immediately.
        let (rp1, rp_log1) = record_git(|| {
            read_git_rev_parse(None, &json!({ "at": at, "rev": "lane/w9-demo", "seconds": 5.0 })).unwrap()
        });
        assert_eq!(rp1["rc"], json!(0));
        assert_eq!(rp1["out"], json!(format!("{c1}\n")));
        assert_eq!(rp_log1.len(), 0, "unambiguous short branch rev_parse must spawn 0 git children: {rp_log1:?}");

        let c2 = commit(&repo, "f2.txt", "2\n", "clean work 2");
        let (rp2, rp_log2) = record_git(|| {
            read_git_rev_parse(None, &json!({ "at": at, "rev": "lane/w9-demo", "seconds": 5.0 })).unwrap()
        });
        assert_eq!(rp2["out"], json!(format!("{c2}\n")), "branch advance must invalidate immediately");
        assert_eq!(rp_log2.len(), 0, "advanced branch rev_parse must still spawn 0 git children: {rp_log2:?}");

        // 2. Empty judge.attribution_upstreams must return [] with 0 git spawns (never spawn `git remote`).
        let ctx = push_ctx(&repo, "git push origin lane/w9-demo");
        let (other, other_log) = record_git(|| {
            read_git_other_remote_tips(
                Some(&ctx),
                &json!({ "at": at, "target": "origin", "destination": null, "seconds": 5.0 }),
            )
            .unwrap()
        });
        assert_eq!(other, json!([]));
        assert_eq!(
            other_log.len(),
            0,
            "other_remote_tips with empty attribution_upstreams must spawn 0 git children: {other_log:?}"
        );

        // 3. Clean push warm check: published_tips + rev_parse + scan_commits spawn 0 rev-list/cat-file/rev-parse children.
        let ask = clean_ask(at, Some("origin"));
        let cold_pub = read_git_published_tips(Some(&ctx), &ask).unwrap();
        assert_eq!(cold_pub["clean"], json!(true), "{cold_pub}");

        let ((warm_pub, warm_rp, warm_scan), warm_log) = record_git(|| {
            let p = read_git_published_tips(Some(&ctx), &ask).unwrap();
            let r = read_git_rev_parse(Some(&ctx), &json!({ "at": at, "rev": "lane/w9-demo", "seconds": 5.0 })).unwrap();
            let sha = r["out"].as_str().unwrap().trim().to_string();
            let s = read_git_scan_commits(
                Some(&ctx),
                &json!({
                    "at": at, "revs": [sha], "excluded": p["commits"], "cap": 200, "seconds": 5.0,
                    "marks": ["anthropic"], "models": ["claude"],
                }),
            )
            .unwrap();
            (p, r, s)
        });
        assert_eq!(warm_pub["clean"], json!(true));
        assert_eq!(warm_rp["out"], json!(format!("{c2}\n")));
        assert_eq!(warm_scan, json!({ "rc": 0, "hit": null }));
        let heavy_spawns: Vec<_> = warm_log
            .iter()
            .filter(|c| matches!(c.subcmd.as_str(), "rev-list" | "cat-file" | "rev-parse"))
            .collect();
        assert!(
            heavy_spawns.is_empty(),
            "warm clean push must spawn 0 rev-list/cat-file/rev-parse children: {warm_log:?}"
        );

        // 4. Adding a credited commit invalidates immediately and catches the credit.
        let bad = commit(&repo, "f3.txt", "3\n", "bad\n\nCo-Authored-By: Claude <bot@example.com>");
        let scan_bad = read_git_scan_commits(
            Some(&ctx),
            &json!({
                "at": at, "revs": [bad], "excluded": warm_pub["commits"], "cap": 200, "seconds": 5.0,
                "marks": ["anthropic"], "models": ["claude"],
            }),
        )
        .unwrap();
        assert_eq!(scan_bad["hit"][0], json!(bad), "new credited commit must be detected immediately: {scan_bad}");

        // 5. Repeat identical scan_commits on immutable 40-hex OIDs (both live capped and held uncapped) hits cache (0 spawns).
        let (scan_cold, log_cold) = record_git(|| {
            read_git_scan_commits(
                None,
                &json!({
                    "at": at, "revs": [bad], "excluded": [c1], "cap": 200, "seconds": 5.0,
                    "marks": ["anthropic"], "models": ["claude"],
                }),
            )
            .unwrap()
        });
        assert_eq!(scan_cold["hit"][0], json!(bad));
        assert_eq!(log_cold.len(), 1);
        let (scan_warm, log_warm) = record_git(|| {
            read_git_scan_commits(
                None,
                &json!({
                    "at": at, "revs": [bad], "excluded": [c1], "cap": 200, "seconds": 5.0,
                    "marks": ["anthropic"], "models": ["claude"],
                }),
            )
            .unwrap()
        });
        assert_eq!(scan_warm, scan_cold);
        assert_eq!(log_warm.len(), 0, "repeated immutable-OID live scan_commits must spawn 0 git children: {log_warm:?}");

        let (held_warm, held_log) = record_git(|| {
            read_git_scan_commits(
                Some(&ctx),
                &json!({
                    "at": at, "revs": [bad], "excluded": warm_pub["commits"], "cap": 200, "seconds": 5.0,
                    "marks": ["anthropic"], "models": ["claude"],
                }),
            )
            .unwrap()
        });
        assert_eq!(held_warm["hit"][0], json!(bad));
        assert_eq!(held_log.len(), 0, "repeated immutable-OID held scan_commits must spawn 0 git children: {held_log:?}");

        let registered = fleetd_infra::heap::registered();
        assert!(
            registered.iter().any(|r| r.owner == "hooks.git_attribution.scan_commits" && r.bound.is_some()),
            "hooks.git_attribution.scan_commits must be registered with finite bound"
        );
    }

    /// Only a push the held answer would refuse waits for the destination: one its tracking refs clear returns before
    /// the read ends, and one a stale answer would refuse gets what the destination holds now.
    #[test]
    fn a_push_waits_for_the_destination_only_when_the_held_answer_would_refuse_it() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TmpDir::new("wait-to-refuse");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let repo = fs::canonicalize(&repo).unwrap();
        let legacy = commit(&repo, "legacy.txt", "0\n", "legacy\n\nCo-Authored-By: Claude <bot@example.com>");
        git(&repo, &["push", "-q", bare.to_str().unwrap(), "main"]);
        commit(&repo, "clean.txt", "1\n", "clean work");
        let done = tmp.path().join("done");
        let transport = tmp.path().join("ssh.sh");
        fs::write(&transport, format!("#!/bin/sh\nsleep 2\necho >'{}'\nexec git-upload-pack '{}'\n", done.display(), bare.display())).unwrap();
        fs::set_permissions(&transport, fs::Permissions::from_mode(0o755)).unwrap();
        let url = "ssh://wait.test/repo.git";
        git(&repo, &["remote", "add", "origin", url]);
        git(&repo, &["config", "ssh.variant", "simple"]);
        git(&repo, &["config", "core.sshCommand", transport.to_str().unwrap()]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &legacy]);

        let at = repo.to_str().unwrap();
        let ctx = push_ctx(&repo, "git push origin main");
        let ask = json!({ "at": at, "target": "origin", "seconds": 30.0 });
        let key = ls_remote_key(at, url, &["refs/*"]);
        let seen = ls_remote_refresh_count(&key);

        let cold = read_git_published_tips(Some(&ctx), &ask).unwrap();
        assert!(!done.exists(), "the tracking refs clear this push, so it never waits: {cold}");
        assert_eq!((&cold["ok"], &cold["commits"]), (&json!(false), &json!([legacy])), "{cold}");
        wait_for_ls_remote_refresh(&key, seen, Duration::from_secs(30));

        // Another checkout publishes a credited commit this one then builds on; the held answer is older than it.
        let theirs = commit(&repo, "theirs.txt", "2\n", "theirs\n\nCo-Authored-By: Claude <bot@example.com>");
        git(&repo, &["push", "-q", bare.to_str().unwrap(), "main:refs/heads/theirs"]);
        commit(&repo, "mine.txt", "3\n", "clean work on theirs");
        age_ls_remote_cache_entry(&key, LS_REMOTE_CACHE_TTL + Duration::from_secs(1));
        let stale = read_git_published_tips(Some(&ctx), &ask).unwrap();
        assert_eq!((&stale["ok"], &stale["commits"]), (&json!(true), &json!([theirs])), "{stale}");
    }

    /// Tips that do not fit and cannot be bounded to the push (its source is unreadable), or whose bound is itself too
    /// long (a merge of many published branches), vouch for nothing: an answer over the cap would allow the push.
    #[test]
    fn tips_that_neither_fit_nor_bound_vouch_for_nothing() {
        let tmp = TmpDir::new("no-fit");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let repo = fs::canonicalize(&repo).unwrap();
        let base = commit(&repo, "base.txt", "0\n", "base");
        let mut merge = vec!["commit-tree".to_string(), "HEAD^{tree}".into(), "-m".into(), "merge".into()];
        for i in 0..8 {
            let tip = git(&repo, &["commit-tree", "HEAD^{tree}", "-p", &base, "-m", &format!("branch {i}")]);
            git(&repo, &["push", "-q", bare.to_str().unwrap(), &format!("{tip}:refs/heads/b{i}")]);
            merge.extend(["-p".into(), tip]);
        }
        let merged = git(&repo, &merge.iter().map(String::as_str).collect::<Vec<_>>());
        git(&repo, &["update-ref", "refs/heads/main", &merged]);
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        let ask = |command: &str| {
            let mut ctx = push_ctx(&repo, command);
            let mut caps = super::super::FactCaps::default();
            // Room for five commit ids.
            caps.per_fact_json_bytes.insert("git.published_tips".into(), (8 << 10) + 5 * 43);
            ctx.caps = std::sync::Arc::new(caps);
            read_git_published_tips(Some(&ctx), &json!({ "at": repo.to_str().unwrap(), "target": "origin", "seconds": 30.0 })).unwrap()
        };
        let long_bound = ask("git push origin main");
        git(&repo, &["symbolic-ref", "HEAD", "refs/heads/unborn"]);
        let no_bound = ask("git push origin main $MORE");
        let of = |answer: &Value| json!([answer["ok"], answer["commits"]]);
        assert_eq!([of(&long_bound), of(&no_bound)], [json!([false, []]), json!([false, []])], "[long bound, no bound]");
    }

    /// The rule scans a credited push again past an upstream's tips. That second scan can fail (its time ran out, a tip
    /// is not here), and "cannot tell" allowed the push although the first had read a credit.
    #[test]
    fn a_credit_once_read_outlives_a_later_scan_that_fails() {
        let tmp = TmpDir::new("credit-stands");
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let base = commit(&repo, "base.txt", "0\n", "base");
        let bad = commit(&repo, "bad.txt", "1\n", "bad\n\nCo-Authored-By: Claude <bot@example.com>");
        let ctx = push_ctx(&repo, "git push origin main");
        let scan = |revs: &str, past: &str, seconds: f64| {
            read_git_scan_commits(Some(&ctx), &json!({
                "at": repo.to_str().unwrap(), "revs": [revs], "excluded": [past], "cap": 200, "seconds": seconds,
                "marks": ["anthropic"], "models": ["claude"],
            }))
            .unwrap()
        };
        let absent = "1".repeat(40);
        assert_ne!(scan(&bad, &absent, 30.0)["rc"], json!(0), "no scan has read a credit yet");
        let first = scan(&bad, &base, 30.0);
        assert_eq!(first["hit"][0], json!(bad), "{first}");
        assert_eq!(scan(&bad, &absent, 30.0), first, "a tip git does not have");
        assert_eq!(scan(&bad, &"2".repeat(40), 1e-6), first, "no time left");
        assert_ne!(scan("main~1", &absent, 30.0)["rc"], json!(0), "another push keeps its own answer");
        assert_eq!(scan(&bad, &bad, 30.0)["hit"], json!(null), "a scan that ran clears it");
        assert_ne!(scan(&bad, &absent, 30.0)["rc"], json!(0), "and it stays cleared");
    }
}
