//! WHY THIS IS SOUND WITHOUT INOTIFY: in git's object model, the commit DAG between two immutable
//! 40-hex commit OIDs `(base_sha, tip_sha)` in a repository never changes. Whenever `HEAD` or a
//! base ref (such as `origin/main`) moves, resolving `HEAD` and `base` to their current 40-hex
//! OIDs produces a new key — invalidating the old entry automatically with zero stale answers.
//! Non-40-hex specs (symbolic names or unresolved refs) bypass the cache and run live. A failed git
//! read is held against the repository's object store stamp: the same failure answers again while the store
//! is unchanged and git is asked again once a pack, loose object or alternates changes it.
//!
//! [`resolve_ref_sha_no_spawn`] resolves `HEAD`, full refs (`refs/...`), short refs (`main`,
//! `origin/main`), and raw 40-hex SHAs directly from `.git` metadata files (`open_no_follow`,
//! bounded reads, never following symlinks) so unchanged worktrees form their cache key with ZERO
//! git subprocesses.

use crate::filecache::FileStamp;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

const CACHE_CAP: usize = 4096;
/// Maximum immutable commit-pair ancestry answers held in `ANCESTOR_CACHE`.
const ANCESTOR_CACHE_CAP: usize = 4096;
/// Maximum immutable commit-pair `merge-base` answers held in `MERGE_BASE_CACHE`.
const MERGE_BASE_CACHE_CAP: usize = 4096;
/// Maximum repositories whose parsed `packed-refs` map is memoized in-process.
const PACKED_REFS_CACHE_CAP: usize = 64;
/// Maximum sparse binary-searched ref or prefix answers cached per repository under one `FileStamp`.
const PACKED_REFS_SPARSE_CAP: usize = 512;
/// Maximum bytes read from `.git`, `HEAD`, loose refs, or `packed-refs` during zero-spawn lookup.
const REF_FILE_MAX: u64 = 16 << 20;
const SMALL_REF_MAX: u64 = 64 << 10;
const CONFIG_MAX: u64 = 16 << 20;
/// Maximum symbolic-ref hops (matches git's `SYMREF_MAXDEPTH`).
const MAX_SYMREF_DEPTH: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CountKind {
    /// `git rev-list --count <base>..<tip>` -> `(0, count)`
    OneWay,
    /// `git rev-list --count --first-parent <base>..<tip>` -> `(0, count)`
    OneWayFirstParent,
    /// `git rev-list --left-right --count <base>...<tip>` -> `(behind, ahead)`
    LeftRight,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    repo: PathBuf,
    kind: CountKind,
    base_sha: String,
    tip_sha: String,
}

/// What one cache entry answers: an immutable count, or a failure held against the repository's object store.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CachedCount {
    Count((u64, u64)),
    Failed,
}

/// A failure a cached `rev-list` count can answer with. The cache is one process-global map shared by callers with
/// different error types, so a first run's error text is not kept; a cached failure names itself instead.
///
/// Only a PERMANENT failure is held (an object absent from the repository, which git reports in `Invalid revision
/// range`, and which cannot change until the object store moves): a timeout, a spawn or a parse failure may pass,
/// so those are never cached.
pub trait CachedFailure: Clone {
    fn cached_failure() -> Self;
    /// Whether this failure is a property of the immutable object store, held until the store moves.
    fn permanent_failure(&self) -> bool { false }
}
impl CachedFailure for String {
    fn cached_failure() -> Self { "git rev-list failed (cached for an unchanged object store)".to_owned() }
    fn permanent_failure(&self) -> bool { self.contains("Invalid revision range") }
}
impl CachedFailure for &str {
    fn cached_failure() -> Self { "git rev-list failed (cached for an unchanged object store)" }
    fn permanent_failure(&self) -> bool { self.contains("Invalid revision range") }
}

/// Identity stamp of one directory (or file) under an object store: `(dev, ino, mtime_ns, ctime_ns)`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

/// What a failed count is held against: the fanout directories of the two commits and the pack, objects and
/// alternates entries that move when an object lands in or leaves the repository (a fetch writes a pack or a loose
/// object; a repack rewrites the pack directory). A negative answer is only reused while this is unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectStoreStamp {
    objects: Option<DirStamp>,
    pack: Option<DirStamp>,
    alternates: Option<DirStamp>,
    base_fan: Option<DirStamp>,
    tip_fan: Option<DirStamp>,
}

#[derive(Clone)]
struct CacheEntry {
    seq: u64,
    val: CachedCount,
    stamp: Option<ObjectStoreStamp>,
}

#[derive(Default)]
struct CacheState {
    seq: u64,
    entries: HashMap<CacheKey, CacheEntry>,
}

static CACHE: LazyLock<Mutex<CacheState>> = LazyLock::new(|| Mutex::new(CacheState::default()));

type OidPairKey = (PathBuf, String, String);

struct OidPairCache<V> {
    seq: u64,
    entries: HashMap<OidPairKey, (u64, V)>,
}

impl<V> Default for OidPairCache<V> {
    fn default() -> Self {
        Self { seq: 0, entries: HashMap::new() }
    }
}

impl<V: Clone> OidPairCache<V> {
    fn get_or_compute<E>(
        cache: &Mutex<Self>,
        cap: usize,
        key: OidPairKey,
        compute: impl FnOnce() -> Result<V, E>,
    ) -> Result<V, E> {
        {
            let mut state = cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(val) = state.entries.get(&key).map(|(_, v)| v.clone()) {
                state.seq = state.seq.wrapping_add(1);
                let seq = state.seq;
                if let Some(slot) = state.entries.get_mut(&key) {
                    slot.0 = seq;
                }
                return Ok(val);
            }
        }
        let ans = compute()?;
        let mut state = cache.lock().unwrap_or_else(|p| p.into_inner());
        if !state.entries.contains_key(&key) && state.entries.len() >= cap {
            let mut by_age: Vec<(u64, OidPairKey)> = state
                .entries
                .iter()
                .map(|(k, (s, _))| (*s, k.clone()))
                .collect();
            by_age.sort_unstable_by_key(|(s, _)| *s);
            let drop_n = by_age.len() / 2;
            for (_, old_key) in by_age.into_iter().take(drop_n) {
                state.entries.remove(&old_key);
            }
        }
        state.seq = state.seq.wrapping_add(1);
        let seq = state.seq;
        state.entries.insert(key, (seq, ans.clone()));
        Ok(ans)
    }
}

static ANCESTOR_CACHE: OnceLock<Mutex<OidPairCache<bool>>> = OnceLock::new();

fn ancestor_cache() -> &'static Mutex<OidPairCache<bool>> {
    ANCESTOR_CACHE.get_or_init(|| {
        Mutex::new(OidPairCache::default())
    })
}

fn normalize_sha(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if !crate::crypto::is_full_sha(trimmed) {
        return None;
    }
    Some(trimmed.to_owned())
}

const SHA1_OID_HEX_LEN: usize = 40;
const SHA256_OID_HEX_LEN: usize = 64;

fn normalize_oid(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if (trimmed.len() != SHA1_OID_HEX_LEN && trimmed.len() != SHA256_OID_HEX_LEN)
        || !trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Cached `git merge-base --is-ancestor <anc_sha> <tip_sha>` for immutable 40/64-hex commit OIDs.
///
/// - If either `anc_sha` or `tip_sha` is not a full 40/64-hex OID, bypasses the cache and calls `compute`.
/// - Only definitive `Ok(true)` / `Ok(false)` answers are cached (git DAG ancestry between two existing
///   commits is immutable). Errors (missing objects, timeouts, spawn failures) are never cached.
pub fn is_ancestor<E>(
    repo: &Path,
    anc_sha: &str,
    tip_sha: &str,
    compute: impl FnOnce() -> Result<bool, E>,
) -> Result<bool, E> {
    let (Some(anc), Some(tip)) = (normalize_oid(anc_sha), normalize_oid(tip_sha)) else {
        return compute();
    };
    let repo_key = gitdirs_no_spawn(repo)
        .map(|(_, common)| common)
        .unwrap_or_else(|| cache_repo_key(repo));
    OidPairCache::get_or_compute(ancestor_cache(), ANCESTOR_CACHE_CAP, (repo_key, anc, tip), compute)
}

static MERGE_BASE_CACHE: OnceLock<Mutex<OidPairCache<Option<String>>>> = OnceLock::new();

fn merge_base_cache() -> &'static Mutex<OidPairCache<Option<String>>> {
    MERGE_BASE_CACHE.get_or_init(|| {
        Mutex::new(OidPairCache::default())
    })
}

/// Cached `git merge-base <a_sha> <b_sha>` for immutable 40/64-hex commit OIDs.
///
/// - Canonicalizes `(a, b)` order since `merge-base(a, b) == merge-base(b, a)`.
/// - Caches definitive `Ok(Some(oid))` and `Ok(None)` (unrelated histories, exit 1) answers.
/// - Non-OID specs bypass the cache; transient errors (`Err`) are never cached.
pub fn merge_base_oid<E>(
    repo: &Path,
    a_sha: &str,
    b_sha: &str,
    compute: impl FnOnce() -> Result<Option<String>, E>,
) -> Result<Option<String>, E> {
    let (Some(a), Some(b)) = (normalize_oid(a_sha), normalize_oid(b_sha)) else {
        return compute();
    };
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let repo_key = gitdirs_no_spawn(repo)
        .map(|(_, common)| common)
        .unwrap_or_else(|| cache_repo_key(repo));
    OidPairCache::get_or_compute(merge_base_cache(), MERGE_BASE_CACHE_CAP, (repo_key, lo, hi), compute)
}

static COMMIT_TIME_CACHE: OnceLock<Mutex<OidPairCache<i64>>> = OnceLock::new();

fn commit_time_cache() -> &'static Mutex<OidPairCache<i64>> {
    COMMIT_TIME_CACHE.get_or_init(|| {
        Mutex::new(OidPairCache::default())
    })
}

/// Cached `git show -s --format=%ct <sha>` for an immutable 40/64-hex commit OID. A spec that is not a full OID
/// bypasses the cache, and an `Err` is never cached.
pub fn commit_time<E>(repo: &Path, sha: &str, compute: impl FnOnce() -> Result<i64, E>) -> Result<i64, E> {
    let Some(sha) = normalize_oid(sha) else {
        return compute();
    };
    let repo_key = gitdirs_no_spawn(repo)
        .map(|(_, common)| common)
        .unwrap_or_else(|| cache_repo_key(repo));
    OidPairCache::get_or_compute(commit_time_cache(), ANCESTOR_CACHE_CAP, (repo_key, sha.clone(), sha), compute)
}

/// [`commit_time`] as the epoch-seconds `Option` the task doors compare row times against: `None` when git
/// cannot read the commit or its `%ct` is not after the epoch (a non-positive time reads as no time, exactly
/// as the bare `git show -s --format=%ct` parse the callers replace did).
pub fn commit_time_opt<E>(repo: &Path, sha: &str, compute: impl FnOnce() -> Result<i64, E>) -> Option<f64> {
    commit_time(repo, sha, compute).ok().filter(|t| *t > 0).map(|t| t as f64)
}

static COMMIT_EXISTS_CACHE: OnceLock<Mutex<OidPairCache<()>>> = OnceLock::new();

fn commit_exists_cache() -> &'static Mutex<OidPairCache<()>> {
    COMMIT_EXISTS_CACHE.get_or_init(|| {
        Mutex::new(OidPairCache::default())
    })
}

/// Cached positive existence check (`cat-file -e <sha>^{commit}` / `rev-parse --verify -q <sha>^{commit}`) for an
/// immutable full 40/64-hex commit OID in `repo`.
///
/// - Only full 40/64-hex OIDs use the cache; symbolic refs and short prefixes always run live.
/// - Only positive (`true`) answers are cached (once a full-OID commit exists in a repository, it remains a valid
///   commit object there). Negative (`false`) answers are never cached and are asked again on the next call.
pub fn commit_exists(repo: &Path, sha: &str, compute: impl FnOnce() -> bool) -> bool {
    let Some(sha) = normalize_oid(sha) else {
        return compute();
    };
    let repo_key = gitdirs_no_spawn(repo)
        .map(|(_, common)| common)
        .unwrap_or_else(|| cache_repo_key(repo));
    OidPairCache::get_or_compute(
        commit_exists_cache(),
        ANCESTOR_CACHE_CAP,
        (repo_key, sha.clone(), sha),
        || if compute() { Ok(()) } else { Err(()) },
    )
    .is_ok()
}

fn cache_repo_key(repo: &Path) -> PathBuf {
    std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf())
}

fn lookup(key: &CacheKey, repo: &Path) -> Option<CachedCount> {
    // A failed entry is only reused while the object store it failed on has not moved; the stamp is taken outside
    // the cache lock (it stats a few directories).
    let held = {
        let state = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        state.entries.get(key).map(|e| (e.val.clone(), e.stamp.clone()))
    };
    let (val, stamp) = held?;
    if val == CachedCount::Failed {
        let now = object_store_stamp(repo, &key.base_sha, &key.tip_sha);
        if stamp.is_none() || stamp != now {
            let mut state = CACHE.lock().unwrap_or_else(|p| p.into_inner());
            state.entries.remove(key);
            return None;
        }
    }
    let mut state = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let seq = state.seq.wrapping_add(1);
    state.seq = seq;
    if let Some(entry) = state.entries.get_mut(key) {
        entry.seq = seq;
    }
    Some(val)
}

fn insert(key: CacheKey, val: CachedCount, stamp: Option<ObjectStoreStamp>) {
    let mut state = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if state.entries.len() >= CACHE_CAP && !state.entries.contains_key(&key) {
        let mut by_age: Vec<(u64, CacheKey)> = state
            .entries
            .iter()
            .map(|(k, e)| (e.seq, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(s, _)| *s);
        let drop_n = by_age.len() / 2;
        for (_, old_key) in by_age.into_iter().take(drop_n) {
            state.entries.remove(&old_key);
        }
    }
    let seq = state.seq.wrapping_add(1);
    state.seq = seq;
    state.entries.insert(key, CacheEntry { seq, val, stamp });
}

/// own-stamp: a directory's identity: the revlist holds the dir, not a file
fn stamp_of(path: &Path) -> Option<DirStamp> {
    let m = std::fs::symlink_metadata(path).ok()?;
    Some(DirStamp {
        dev: m.dev(),
        ino: m.ino(),
        mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
        ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
    })
}

/// The object-store stamp a failed count for `(base, tip)` in `repo` is held against; None when the layout cannot be
/// read without spawning git (then a failure is not held).
pub fn object_store_stamp(repo: &Path, base: &str, tip: &str) -> Option<ObjectStoreStamp> {
    let (_, common) = gitdirs_no_spawn(repo)?;
    let objects = common.join("objects");
    if !objects.is_dir() {
        return None;
    }
    Some(ObjectStoreStamp {
        objects: stamp_of(&objects),
        pack: stamp_of(&objects.join("pack")),
        alternates: stamp_of(&objects.join("info/alternates")),
        base_fan: stamp_of(&objects.join(&base[..2])),
        tip_fan: stamp_of(&objects.join(&tip[..2])),
    })
}

/// Cached `git rev-list --count <base_sha>..<tip_sha>`.
fn count_one_way_kind<E: CachedFailure>(
    kind: CountKind,
    repo: &Path,
    base_sha: &str,
    tip_sha: &str,
    compute: impl FnOnce() -> Result<u64, E>,
) -> Result<u64, E> {
    let (Some(base), Some(tip)) = (normalize_sha(base_sha), normalize_sha(tip_sha)) else {
        return compute();
    };
    if base == tip {
        return Ok(0);
    }
    let repo_key = gitdirs_no_spawn(repo)
        .map(|(_, common)| common)
        .unwrap_or_else(|| cache_repo_key(repo));
    let key = CacheKey {
        repo: repo_key,
        kind,
        base_sha: base,
        tip_sha: tip,
    };
    match lookup(&key, repo) {
        Some(CachedCount::Count((_, count))) => return Ok(count),
        Some(CachedCount::Failed) => return Err(E::cached_failure()),
        None => {}
    }
    // Taken before the compute: a failure is only held against the store it failed on.
    let stamp = object_store_stamp(repo, &key.base_sha, &key.tip_sha);
    match compute() {
        Ok(count) => {
            insert(key, CachedCount::Count((0, count)), None);
            Ok(count)
        }
        Err(e) => {
            if e.permanent_failure() && stamp.is_some() && stamp == object_store_stamp(repo, &key.base_sha, &key.tip_sha) {
                insert(key, CachedCount::Failed, stamp);
            }
            Err(e)
        }
    }
}

pub fn count_one_way<E: CachedFailure>(
    repo: &Path,
    base_sha: &str,
    tip_sha: &str,
    compute: impl FnOnce() -> Result<u64, E>,
) -> Result<u64, E> {
    count_one_way_kind(CountKind::OneWay, repo, base_sha, tip_sha, compute)
}

/// Cached `git rev-list --count --first-parent <base_sha>..<tip_sha>`.
pub fn count_first_parent<E: CachedFailure>(
    repo: &Path,
    base_sha: &str,
    tip_sha: &str,
    compute: impl FnOnce() -> Result<u64, E>,
) -> Result<u64, E> {
    count_one_way_kind(CountKind::OneWayFirstParent, repo, base_sha, tip_sha, compute)
}

/// Cached `git rev-list --left-right --count <base_sha>...<tip_sha>` returning `(left_behind, right_ahead)`.
///
/// - If `base_sha` and `tip_sha` are equal valid 40/64-hex SHAs, returns `Ok((0, 0))` without invoking `compute`.
/// - If either is not a valid 40/64-hex SHA, invokes `compute` directly without caching.
/// - On cache hit, returns the cached `(left, right)` pair without invoking `compute`.
/// - A permanent failure is held against the repository's object store exactly as [`count_one_way`] holds one.
pub fn count_left_right<E: CachedFailure>(
    repo: &Path,
    base_sha: &str,
    tip_sha: &str,
    compute: impl FnOnce() -> Result<(u64, u64), E>,
) -> Result<(u64, u64), E> {
    let (Some(base), Some(tip)) = (normalize_sha(base_sha), normalize_sha(tip_sha)) else {
        return compute();
    };
    if base == tip {
        return Ok((0, 0));
    }
    let key = CacheKey {
        repo: cache_repo_key(repo),
        kind: CountKind::LeftRight,
        base_sha: base,
        tip_sha: tip,
    };
    match lookup(&key, repo) {
        Some(CachedCount::Count(pair)) => return Ok(pair),
        Some(CachedCount::Failed) => return Err(E::cached_failure()),
        None => {}
    }
    let stamp = object_store_stamp(repo, &key.base_sha, &key.tip_sha);
    match compute() {
        Ok(pair) => {
            insert(key, CachedCount::Count(pair), None);
            Ok(pair)
        }
        Err(e) => {
            if e.permanent_failure() && stamp.is_some() && stamp == object_store_stamp(repo, &key.base_sha, &key.tip_sha) {
                insert(key, CachedCount::Failed, stamp);
            }
            Err(e)
        }
    }
}

fn read_bounded_regular(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    crate::fs::read_no_follow(path, max_bytes, false).ok().map(|(bytes, _)| bytes)
}

/// Locate `(gitdir, commondir)` for a checkout or bare/common git directory without spawning git.
///
/// Requires `path` to be an existing directory (following directory symlinks via `canonicalize`), matching
/// `git -C <path> rev-parse --git-common-dir`: a deleted worktree or missing `repo_root` returns `None` rather than
/// walking up into an unrelated ancestor repository.
pub fn gitdirs_no_spawn(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let start = std::fs::canonicalize(path).ok()?;
    if !start.is_dir() {
        return None;
    }
    // Case 1: `path` itself is a gitdir / bare repo (has HEAD + objects or commondir).
    if start.join("HEAD").is_file() && (start.join("objects").is_dir() || start.join("commondir").is_file()) {
        let common = commondir_of(&start);
        return Some((start, common));
    }
    // Case 2: walk up looking for `.git` (directory or worktree pointer file).
    let mut cur = Some(start.as_path());
    while let Some(dir) = cur {
        let dot = dir.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot) else {
            cur = dir.parent();
            continue;
        };
        if meta.file_type().is_dir() {
            let gitdir = std::fs::canonicalize(&dot).ok()?;
            return Some((gitdir.clone(), gitdir));
        }
        if meta.file_type().is_file() {
            let raw = read_bounded_regular(&dot, SMALL_REF_MAX)?;
            let first = std::str::from_utf8(&raw).ok()?.lines().next()?.trim();
            let target = first.strip_prefix("gitdir:")?.trim();
            if target.is_empty() {
                return None;
            }
            let raw_gitdir = if Path::new(target).is_absolute() {
                PathBuf::from(target)
            } else {
                dir.join(target)
            };
            let gitdir = std::fs::canonicalize(&raw_gitdir).ok()?;
            let common = commondir_of(&gitdir);
            return Some((gitdir, common));
        }
        return None;
    }
    None
}

fn commondir_of(gitdir: &Path) -> PathBuf {
    let cd_path = gitdir.join("commondir");
    if let Some(raw) = read_bounded_regular(&cd_path, SMALL_REF_MAX) {
        if let Ok(text) = std::str::from_utf8(&raw) {
            let rel = text.trim();
            if !rel.is_empty() {
                let joined = if Path::new(rel).is_absolute() {
                    PathBuf::from(rel)
                } else {
                    gitdir.join(rel)
                };
                if let Ok(canon) = std::fs::canonicalize(&joined) {
                    return canon;
                }
            }
        }
    }
    gitdir.to_path_buf()
}

fn config_declines_toplevel_fastpath(common: &Path, is_linked_worktree: bool) -> bool {
    let Some(raw) = read_bounded_regular(&common.join("config"), SMALL_REF_MAX) else {
        return true;
    };
    let Ok(text) = std::str::from_utf8(&raw) else {
        return true;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        let low = trimmed.to_ascii_lowercase();
        if low.starts_with("[include") {
            return true;
        }
        if let Some((k, v)) = low.split_once('=') {
            let key = k.trim();
            if key == "worktree" {
                return true;
            }
            if !is_linked_worktree && key == "bare" && v.trim() == "true" {
                return true;
            }
        }
    }
    false
}

/// Resolve `git rev-parse --show-toplevel` without spawning `git`, matching git's canonicalized worktree root.
///
/// Returns `None` on symlinks, bare repos, `core.worktree` / `[include*]` configs, or unreadable layouts so callers
/// fall back to `git rev-parse --show-toplevel`.
pub fn show_toplevel_no_spawn(path: &Path) -> Option<PathBuf> {
    let start = if path.is_dir() { path } else { path.parent()? };
    toplevel_walk(start, &config_declines_toplevel_fastpath)
}

fn toplevel_walk(start: &Path, declines: &dyn Fn(&Path, bool) -> bool) -> Option<PathBuf> {
    let canon = std::fs::canonicalize(start).ok()?;
    let mut cur = Some(canon.as_path());
    while let Some(dir) = cur {
        let dot = dir.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot) {
            if meta.file_type().is_symlink() {
                return None;
            }
            if meta.file_type().is_dir() {
                if declines(&dot, false) {
                    return None;
                }
                return Some(dir.to_path_buf());
            }
            if meta.file_type().is_file() {
                let raw = read_bounded_regular(&dot, SMALL_REF_MAX)?;
                let first = std::str::from_utf8(&raw).ok()?.lines().next()?.trim();
                let target = first.strip_prefix("gitdir:")?.trim();
                if target.is_empty() {
                    return None;
                }
                let raw_gitdir = if Path::new(target).is_absolute() {
                    PathBuf::from(target)
                } else {
                    dir.join(target)
                };
                let gitdir = std::fs::canonicalize(&raw_gitdir).ok()?;
                let common = commondir_of(&gitdir);
                if declines(&common, true) {
                    return None;
                }
                return Some(dir.to_path_buf());
            }
            return None;
        }
        // Inside a bare repo directory with no `.git`: git fails --show-toplevel.
        if dir.join("HEAD").is_file() && (dir.join("objects").is_dir() || dir.join("commondir").is_file()) {
            return None;
        }
        cur = dir.parent();
    }
    None
}

/// The bytes of `path` as `git -C <dir> rev-parse --show-toplevel` names its answer, only where git cannot answer
/// anything else: `dir` is a directory of an ordinary checkout or linked worktree that this user owns, on one filesystem,
/// with a readable HEAD, objects and refs, and a config that moves no worktree and asks for no unknown format. None
/// everywhere else (no repository, bare, submodule, another owner, anything unread): the caller starts git. The
/// environment is the caller's to judge ([`crate::child`]).
pub fn certain_toplevel(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    // `toplevel_walk` judges the config through the check below, which needs the git directory it does not pass.
    let top = toplevel_walk(dir, &|_, _| false)?;
    let device = std::fs::metadata(&top).ok()?.dev();
    let mut below = std::fs::canonicalize(dir).ok()?;
    while below != top {
        // Git stops at a mount point, and an entry that cannot be looked at is not an entry that is absent.
        if std::fs::metadata(&below).ok()?.dev() != device
            || !matches!(std::fs::symlink_metadata(below.join(".git")), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return None;
        }
        below.pop();
    }
    let dot = top.join(".git");
    let (gitdir, common) = gitdirs_no_spawn(&top)?;
    // Git refuses a repository that another user owns (`safe.directory`).
    let me = crate::peer::effective_uid();
    if [&top, &dot, &gitdir].into_iter().any(|p| std::fs::symlink_metadata(p).map_or(true, |m| m.uid() != me)) {
        return None;
    }
    let head = read_bounded_regular(&gitdir.join("HEAD"), SMALL_REF_MAX)?;
    let head = std::str::from_utf8(&head).ok()?.trim_end();
    if !(head.starts_with("ref: refs/") || normalize_oid(head).is_some()) {
        return None;
    }
    if !common.join("objects").is_dir() || !common.join("refs").is_dir() {
        return None;
    }
    let linked = gitdir != common;
    if !config_keeps_toplevel(&common.join("config"), linked) {
        return None;
    }
    let own = gitdir.join("config.worktree");
    match std::fs::symlink_metadata(&own) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ if config_keeps_toplevel(&own, false) => {}
        _ => return None,
    }
    Some(top)
}

/// Whether this config file, read whole, leaves the worktree where its `.git` stands and names nothing this git
/// could refuse. `bare_ignored`: the common config of a linked worktree, whose `core.bare` git does not apply to it.
fn config_keeps_toplevel(path: &Path, bare_ignored: bool) -> bool {
    const EXTENSIONS: [&str; 5] = ["worktreeconfig", "objectformat", "refstorage", "partialclone", "relativeworktrees"];
    let Ok(raw) = crate::filecache::read_bounded(path, CONFIG_MAX) else { return false };
    let Ok(text) = std::str::from_utf8(&raw) else { return false };
    let mut extensions = false;
    for line in text.lines() {
        let mut line = line.trim();
        if let Some(section) = line.strip_prefix('[') {
            let Some(end) = section.rfind(']') else { return false };
            let name = section[..end].to_ascii_lowercase();
            if name.starts_with("include") {
                return false;
            }
            extensions = name == "extensions";
            line = section[end + 1..].trim();
        }
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        let (key, value) = line.split_once('=').map_or((line, None), |(k, v)| (k.trim(), Some(v.trim())));
        let refused = key.eq_ignore_ascii_case("worktree")
            || (key.eq_ignore_ascii_case("bare") && !bare_ignored && value != Some("false"))
            || (key.eq_ignore_ascii_case("repositoryformatversion") && !matches!(value, Some("0" | "1")))
            || (extensions && !EXTENSIONS.iter().any(|known| key.eq_ignore_ascii_case(known)));
        if refused {
            return false;
        }
    }
    true
}

/// Resolve `git symbolic-ref --short -q HEAD` without spawning `git`.
///
/// - `Some(Some(branch))` when `HEAD` is a direct symbolic ref under `refs/heads/<branch>`.
/// - `Some(None)` when `HEAD` is detached (holds a full 40/64-hex OID), matching `git symbolic-ref -q` exit 1.
/// - `None` when reftable, non-heads symref, symlink, or unreadable so callers fall back to `git`.
pub fn symbolic_ref_head_no_spawn(path: &Path) -> Option<Option<String>> {
    let (gitdir, common) = gitdirs_no_spawn(path)?;
    if common.join("reftable").is_dir() {
        return None;
    }
    let raw = read_bounded_regular(&gitdir.join("HEAD"), SMALL_REF_MAX)?;
    let line = std::str::from_utf8(&raw).ok()?.lines().next()?.trim();
    if let Some(target) = line.strip_prefix("ref:") {
        let target = target.trim();
        let short = target.strip_prefix("refs/heads/")?;
        if short.is_empty() {
            return None;
        }
        return Some(Some(short.to_owned()));
    }
    if normalize_oid(line).is_some() {
        return Some(None);
    }
    None
}

/// Resolve a commit-bearing ref (`HEAD`, `refs/heads/*`, `refs/remotes/*`, optionally suffixed with `^{commit}`)
/// to a lowercase 40-hex commit OID without spawning `git`.
///
/// Declines tags, raw SHAs (which require object-existence verification), and complex revspecs so callers fall back
/// to `git rev-parse --verify -q <spec>^{commit}`.
pub fn resolve_commit_ref_no_spawn(cwd: &Path, spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    let base = trimmed.strip_suffix("^{commit}").unwrap_or(trimmed);
    if base == "HEAD" || base.starts_with("refs/heads/") || base.starts_with("refs/remotes/") {
        return resolve_ref_sha_no_spawn(cwd, base);
    }
    if base.is_empty()
        || base.starts_with('-')
        || base.starts_with("refs/")
        || base.contains("..")
        || base.contains(['~', '^', ':', '@', '*', '?', '[', '\\', ' ', '\t', '\n', '\r'])
        || normalize_oid(base).is_some()
    {
        return None;
    }
    let (gitdir, common) = gitdirs_no_spawn(cwd)?;
    if common.join("reftable").is_dir() {
        return None;
    }
    // Decline if a non-branch ref or tag matches (tags may point to non-commits or shadow branches).
    for non_branch in [format!("refs/{base}"), format!("refs/tags/{base}")] {
        if resolve_exact_ref(&gitdir, &common, &non_branch, 0).is_some() {
            return None;
        }
    }
    let branch_candidates = [
        format!("refs/heads/{base}"),
        format!("refs/remotes/{base}"),
        format!("refs/remotes/{base}/HEAD"),
    ];
    let mut hits = Vec::new();
    for cand in &branch_candidates {
        if let Some(sha) = resolve_exact_ref(&gitdir, &common, cand, 0) {
            hits.push(sha);
        }
    }
    if hits.len() == 1 { hits.pop() } else { None }
}

fn safe_rel_ref(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains('\0')
        && !name.contains('\\')
        && name.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

enum PackedRefsData {
    /// Complete parsed map of `packed-refs` (small/unsorted files or full scans).
    Full(HashMap<String, Option<String>>),
    /// Stat-keyed memoized answers from O(log N) binary search over a large sorted `packed-refs`,
    /// keeping cold lookups O(log N) and repeated warm lookups at 0 disk bytes.
    Sparse {
        refs: HashMap<String, PackedRefStatus>,
        prefixes: HashMap<String, PackedPrefixStatus>,
    },
}

struct PackedRefsEntry {
    seq: u64,
    stamp: FileStamp,
    data: PackedRefsData,
    /// The names held under each prefix asked for, kept beside `data` and never inside it: enumeration answers
    /// from these alone, so a multi-MB `packed-refs` leaves only the names it was asked for behind, and a lookup's
    /// own memo is not thrown away by an enumeration (nor the other way round).
    prefixes: HashMap<String, Vec<String>>,
}

#[derive(Default)]
struct PackedRefsCache {
    seq: u64,
    repos: HashMap<PathBuf, PackedRefsEntry>,
}

impl PackedRefsCache {
    fn ensure_slot(&mut self, key: &Path) {
        if self.repos.len() >= PACKED_REFS_CACHE_CAP && !self.repos.contains_key(key) {
            if let Some(oldest) = self
                .repos
                .iter()
                .min_by_key(|(_, e)| e.seq)
                .map(|(k, _)| k.clone())
            {
                self.repos.remove(&oldest);
            }
        }
    }

    fn put_full(&mut self, key: PathBuf, stamp: FileStamp, refs: HashMap<String, Option<String>>) {
        self.ensure_slot(&key);
        let seq = self.seq.wrapping_add(1);
        self.seq = seq;
        self.repos.insert(
            key,
            PackedRefsEntry { seq, stamp, data: PackedRefsData::Full(refs), prefixes: HashMap::new() },
        );
    }

    fn put_sparse_ref(&mut self, key: PathBuf, stamp: FileStamp, full_ref: &str, status: PackedRefStatus) {
        self.ensure_slot(&key);
        let seq = self.seq.wrapping_add(1);
        self.seq = seq;
        match self.repos.get_mut(&key) {
            Some(entry) if entry.stamp == stamp => {
                entry.seq = seq;
                if let PackedRefsData::Sparse { refs, .. } = &mut entry.data {
                    if refs.len() >= PACKED_REFS_SPARSE_CAP && !refs.contains_key(full_ref) {
                        refs.clear();
                    }
                    refs.insert(full_ref.to_owned(), status);
                }
            }
            _ => {
                let mut refs = HashMap::new();
                refs.insert(full_ref.to_owned(), status);
                self.repos.insert(
                    key,
                    PackedRefsEntry {
                        seq,
                        stamp,
                        data: PackedRefsData::Sparse { refs, prefixes: HashMap::new() },
                        prefixes: HashMap::new(),
                    },
                );
            }
        }
    }

    fn put_sparse_prefix(&mut self, key: PathBuf, stamp: FileStamp, prefix: &str, status: PackedPrefixStatus) {
        self.ensure_slot(&key);
        let seq = self.seq.wrapping_add(1);
        self.seq = seq;
        match self.repos.get_mut(&key) {
            Some(entry) if entry.stamp == stamp => {
                entry.seq = seq;
                if let PackedRefsData::Sparse { prefixes, .. } = &mut entry.data {
                    if prefixes.len() >= PACKED_REFS_SPARSE_CAP && !prefixes.contains_key(prefix) {
                        prefixes.clear();
                    }
                    prefixes.insert(prefix.to_owned(), status);
                }
            }
            _ => {
                let mut prefixes = HashMap::new();
                prefixes.insert(prefix.to_owned(), status);
                self.repos.insert(
                    key,
                    PackedRefsEntry {
                        seq,
                        stamp,
                        data: PackedRefsData::Sparse { refs: HashMap::new(), prefixes },
                        prefixes: HashMap::new(),
                    },
                );
            }
        }
    }

    /// Hold the names under `prefix` for the file this stamp settled to. The bound is [`PACKED_REFS_SPARSE_CAP`]
    /// prefixes per repository, oldest first out when it is past.
    fn put_prefix_names(&mut self, key: PathBuf, stamp: FileStamp, prefix: &str, names: Vec<String>) {
        self.ensure_slot(&key);
        let seq = self.seq.wrapping_add(1);
        self.seq = seq;
        match self.repos.get_mut(&key) {
            Some(entry) if entry.stamp == stamp => {
                entry.seq = seq;
                if entry.prefixes.len() >= PACKED_REFS_SPARSE_CAP && !entry.prefixes.contains_key(prefix) {
                    entry.prefixes.clear();
                }
                entry.prefixes.insert(prefix.to_owned(), names);
            }
            _ => {
                let mut prefixes = HashMap::new();
                prefixes.insert(prefix.to_owned(), names);
                self.repos.insert(
                    key,
                    PackedRefsEntry {
                        seq,
                        stamp,
                        data: PackedRefsData::Sparse { refs: HashMap::new(), prefixes: HashMap::new() },
                        prefixes,
                    },
                );
            }
        }
    }
}

static PACKED_REFS_CACHE: LazyLock<Mutex<PackedRefsCache>> =
    LazyLock::new(|| Mutex::new(PackedRefsCache::default()));

/// Outcome of a stat-keyed, memoized prefix check in `<common>/packed-refs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackedPrefixStatus {
    /// At least one valid ref in `packed-refs` starts with the requested prefix.
    Present,
    /// `packed-refs` was conclusively read and contains no ref starting with the requested prefix.
    Absent,
    /// `packed-refs` does not exist.
    Missing,
    /// `packed-refs` is a symlink, non-regular, oversized, unreadable, or non-UTF-8 (fail closed).
    Unreadable,
}

/// Outcome of a stat-keyed, memoized lookup in `<common>/packed-refs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackedRefStatus {
    /// Ref resolved cleanly to a lowercase 40-hex OID (peeled when annotated tag).
    Resolved(String),
    /// Ref line exists in `packed-refs`, but its OID was non-40-hex/malformed (caller should fall back to git).
    PresentInvalid,
    /// `packed-refs` was conclusively read and does not contain the requested ref.
    Absent,
    /// `packed-refs` does not exist.
    Missing,
    /// `packed-refs` is a symlink, non-regular, oversized, unreadable, or non-UTF-8 (fail closed).
    Unreadable,
}

/// One line of `packed-refs` as git writes it: a comment or a blank line is nothing, a `^<oid>` line peels the ref
/// above it, and a ref line is an id and a name. `last` carries the ref a peel line peels, so a caller that keeps no
/// map of its own still reads the peel beside the ref it belongs to.
enum PackedLine<'a> {
    Nothing,
    Peeled(&'a str),
    Ref { oid: &'a str, name: String },
}

/// The estate's ONE `packed-refs` line reader: every caller of [`parse_packed_refs`] and of
/// [`names_under_prefix`] walks these same lines, so enumeration and lookup never disagree about what the file holds.
fn packed_line<'a>(line: &'a str, last: &mut Option<String>) -> PackedLine<'a> {
    if line.starts_with('#') || line.is_empty() {
        return PackedLine::Nothing;
    }
    if let Some(peeled) = line.strip_prefix('^') {
        return PackedLine::Peeled(peeled);
    }
    let Some((oid, refname)) = line.split_once(' ') else {
        *last = None;
        return PackedLine::Nothing;
    };
    let name = refname.trim().to_owned();
    *last = Some(name.clone());
    PackedLine::Ref { oid, name }
}

fn parse_packed_refs(text: &str) -> HashMap<String, Option<String>> {
    let mut refs: HashMap<String, Option<String>> = HashMap::new();
    let mut last_ref: Option<String> = None;
    for line in text.lines() {
        match packed_line(line, &mut last_ref) {
            PackedLine::Nothing => {}
            PackedLine::Peeled(peeled) => {
                if let Some(ref prev) = last_ref {
                    if let Some(Some(_)) = refs.get(prev) {
                        if let Some(sha) = normalize_sha(peeled) {
                            refs.insert(prev.clone(), Some(sha));
                        }
                    }
                }
            }
            PackedLine::Ref { oid, name } => {
                refs.insert(name.clone(), normalize_sha(oid));
            }
        }
    }
    refs
}

/// The ref names `text` holds under `prefix`, sorted, from the estate's one line reader. Only the NAMES are kept:
/// a name whose own id does not read is still listed, the id being the caller's to validate through the estate's one
/// id reader, and a multi-MB `packed-refs` leaves nothing of the whole map behind.
fn names_under_prefix(text: &str, prefix: &str) -> Vec<String> {
    let mut last_ref: Option<String> = None;
    let mut names: Vec<String> = Vec::new();
    for line in text.lines() {
        if let PackedLine::Ref { name, .. } = packed_line(line, &mut last_ref) {
            if name.starts_with(prefix) {
                names.push(name);
            }
        }
    }
    names.sort();
    names
}

fn evict_packed_refs(key: &Path) {
    let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    cache.repos.remove(key);
}

fn answer_from_map(refs: &HashMap<String, Option<String>>, full_ref: &str) -> PackedRefStatus {
    match refs.get(full_ref) {
        Some(Some(sha)) => PackedRefStatus::Resolved(sha.clone()),
        Some(None) => PackedRefStatus::PresentInvalid,
        None => PackedRefStatus::Absent,
    }
}

/// Why `<common>/packed-refs` gave nothing: it is not there at all ([`Self::Missing`]), or it is there and this
/// reader refused it, with what it refused ([`Self::Unreadable`]). The two never merge: a file that is not there
/// answers no names and says nothing wrong, while a file that is there and will not read says WHY, so a caller
/// reports "could not read" rather than "holds none".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackedRefsReadErr {
    /// `<common>/packed-refs` does not exist.
    Missing,
    /// `<common>/packed-refs` is there and this reader refused it: symlinked, not a regular file, over
    /// [`REF_FILE_MAX`], unreadable, or not UTF-8.
    Unreadable(&'static str),
}

impl std::fmt::Display for PackedRefsReadErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PackedRefsReadErr::Missing => write!(f, "no packed-refs"),
            PackedRefsReadErr::Unreadable(why) => write!(f, "packed-refs could not be read: {why}"),
        }
    }
}

/// Read `<common>/packed-refs` whole, by the estate's one no-follow read and its caps, and hand the text to `query`.
/// The stamp is what the file settled to, so a caller may memoize what it made of the text against it.
fn read_packed_refs_text<R>(
    packed_path: &Path,
    query: impl FnOnce(&str, FileStamp) -> R,
) -> Result<R, PackedRefsReadErr> {
    let key = cache_repo_key(packed_path.parent().unwrap_or(packed_path));
    match std::fs::symlink_metadata(packed_path) {
        Ok(md) if md.is_file() && md.len() <= REF_FILE_MAX => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_packed_refs(&key);
            return Err(PackedRefsReadErr::Missing);
        }
        Ok(md) => {
            evict_packed_refs(&key);
            return Err(PackedRefsReadErr::Unreadable(if md.is_file() { "over 16 MiB" } else { "not a regular file" }));
        }
        Err(_) => {
            evict_packed_refs(&key);
            return Err(PackedRefsReadErr::Unreadable("could not be stat-ed"));
        }
    };
    let file = match crate::fs::open_no_follow(packed_path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_packed_refs(&key);
            return Err(PackedRefsReadErr::Missing);
        }
        Err(_) => {
            evict_packed_refs(&key);
            return Err(PackedRefsReadErr::Unreadable("could not be opened"));
        }
    };
    let Ok(meta) = file.metadata() else {
        evict_packed_refs(&key);
        return Err(PackedRefsReadErr::Unreadable("could not be stat-ed"));
    };
    if !meta.is_file() {
        evict_packed_refs(&key);
        return Err(PackedRefsReadErr::Unreadable("not a regular file"));
    }
    if meta.len() > REF_FILE_MAX {
        evict_packed_refs(&key);
        return Err(PackedRefsReadErr::Unreadable("over 16 MiB"));
    }
    let actual_stamp = FileStamp::from_meta(&meta);
    let mut buf = Vec::with_capacity(meta.len() as usize);
    if file
        .take(REF_FILE_MAX.saturating_add(1))
        .read_to_end(&mut buf)
        .is_err()
        || (buf.len() as u64) > REF_FILE_MAX
    {
        evict_packed_refs(&key);
        return Err(PackedRefsReadErr::Unreadable("could not be read"));
    }
    let Ok(text) = std::str::from_utf8(&buf) else {
        evict_packed_refs(&key);
        return Err(PackedRefsReadErr::Unreadable("not UTF-8"));
    };
    Ok(query(text, actual_stamp))
}

fn with_packed_refs<R>(
    common: &Path,
    query: impl FnOnce(&HashMap<String, Option<String>>) -> R,
) -> Result<R, PackedRefsReadErr> {
    let key = cache_repo_key(common);
    let packed_path = key.join("packed-refs");
    let stamp = match std::fs::symlink_metadata(&packed_path) {
        Ok(md) if md.is_file() && md.len() <= REF_FILE_MAX => FileStamp::from_meta(&md),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_packed_refs(&key);
            return Err(PackedRefsReadErr::Missing);
        }
        _ => {
            evict_packed_refs(&key);
            return Err(PackedRefsReadErr::Unreadable("not a regular file"));
        }
    };
    {
        let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if cache.repos.get(&key).is_some_and(|e| e.stamp == stamp && matches!(e.data, PackedRefsData::Full(_))) {
            let seq = cache.seq.wrapping_add(1);
            cache.seq = seq;
            if let Some(entry) = cache.repos.get_mut(&key) {
                entry.seq = seq;
                if let PackedRefsData::Full(refs) = &entry.data {
                    return Ok(query(refs));
                }
            }
        }
    }
    let (refs, actual_stamp) = read_packed_refs_text(&packed_path, |text, stamp| (parse_packed_refs(text), stamp))?;
    let answer = query(&refs);
    {
        let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        cache.put_full(key, actual_stamp, refs);
    }
    Ok(answer)
}

/// Minimum `packed-refs` file size before single-ref lookups use O(log N) binary search over `sorted`
/// files instead of loading the entire file into memory. Small files stay on full parse+validate.
const SORTED_PACKED_REFS_MIN_BYTES: u64 = 64 * 1024;
/// Final linear-scan window size once binary search narrows `[lo..hi]` down to <= 8 KiB.
const SORTED_PACKED_REFS_LINEAR_WINDOW: u64 = 8 * 1024;
/// Probe read size around `mid` during binary search (must hold at least one complete ref line + peeled line).
const SORTED_PACKED_REFS_PROBE_BYTES: usize = 4096;

#[cfg(unix)]
fn read_at_upto(file: &std::fs::File, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt as _;
    let mut done = 0usize;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], offset.saturating_add(done as u64)) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

#[cfg(unix)]
fn maybe_peel_at(file: &std::fs::File, next_offset: u64, sha: String) -> String {
    let mut peek = [0u8; 64];
    let Ok(n) = read_at_upto(file, next_offset, &mut peek) else {
        return sha;
    };
    let slice = &peek[..n];
    let end = slice.iter().position(|&b| b == b'\n').unwrap_or(slice.len());
    let Ok(line) = std::str::from_utf8(&slice[..end]) else {
        return sha;
    };
    let line = line.trim_end_matches('\r');
    if let Some(peeled) = line.strip_prefix('^') {
        if let Some(p_sha) = normalize_sha(peeled) {
            return p_sha;
        }
    }
    sha
}

#[cfg(unix)]
enum SortedPackedOpen {
    Ready(std::fs::File, FileStamp, u64, u64),
    Missing,
    Unreadable,
    Fallback,
}

#[cfg(unix)]
fn stable_open_stamp(file: &std::fs::File, open_stamp: FileStamp) -> Option<FileStamp> {
    file.metadata()
        .ok()
        .filter(|m| m.is_file())
        .map(|m| FileStamp::from_meta(&m))
        .filter(|post| *post == open_stamp)
}

#[cfg(unix)]
fn open_sorted_packed_refs(path: &Path, max_bytes: u64) -> SortedPackedOpen {
    let file = match crate::fs::open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            return SortedPackedOpen::Missing;
        }
        Err(_) => return SortedPackedOpen::Unreadable,
    };
    let Ok(meta) = file.metadata() else {
        return SortedPackedOpen::Unreadable;
    };
    if !meta.is_file() || meta.len() > max_bytes {
        return SortedPackedOpen::Unreadable;
    }
    let open_stamp = FileStamp::from_meta(&meta);
    let file_len = meta.len();
    if file_len < SORTED_PACKED_REFS_MIN_BYTES {
        return SortedPackedOpen::Fallback;
    }
    let mut head = [0u8; 256];
    let Ok(head_n) = read_at_upto(&file, 0, &mut head) else {
        return SortedPackedOpen::Fallback;
    };
    let Some(nl) = head[..head_n].iter().position(|&b| b == b'\n') else {
        return SortedPackedOpen::Fallback;
    };
    let Ok(header) = std::str::from_utf8(&head[..nl]) else {
        return SortedPackedOpen::Fallback;
    };
    let Some(traits) = header.trim_end_matches('\r').strip_prefix("# pack-refs with:") else {
        return SortedPackedOpen::Fallback;
    };
    if !traits.split_whitespace().any(|t| t == "sorted") {
        return SortedPackedOpen::Fallback;
    }
    SortedPackedOpen::Ready(file, open_stamp, (nl + 1) as u64, file_len)
}

#[cfg(unix)]
enum ProbeLine<'a> {
    Ref { line_start: u64, line_end: u64, oid: &'a str, refname: &'a str },
    ShrinkHi(u64),
    Abort,
}

#[cfg(unix)]
fn probe_sorted_ref<'a>(file: &std::fs::File, mid: u64, hi: u64, probe: &'a mut [u8]) -> ProbeLine<'a> {
    let max_probe = probe.len().min((hi - mid) as usize);
    let Ok(n) = read_at_upto(file, mid, &mut probe[..max_probe]) else {
        return ProbeLine::Abort;
    };
    let slice = &probe[..n];
    let Some(first_nl) = slice.iter().position(|&b| b == b'\n') else {
        return ProbeLine::Abort;
    };
    let mut rel = first_nl + 1;
    while rel < slice.len() {
        let Some(next_nl_off) = slice[rel..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let line_start = mid.saturating_add(rel as u64);
        let line_end = line_start.saturating_add((next_nl_off + 1) as u64);
        let raw_line = &slice[rel..rel + next_nl_off];
        rel += next_nl_off + 1;
        if raw_line.is_empty() || raw_line[0] == b'^' || raw_line[0] == b'#' {
            continue;
        }
        let Ok(line) = std::str::from_utf8(raw_line) else {
            return ProbeLine::Abort;
        };
        let Some((oid, refname)) = line.trim_end_matches('\r').split_once(' ') else {
            return ProbeLine::Abort;
        };
        return ProbeLine::Ref { line_start, line_end, oid, refname: refname.trim() };
    }
    let next_hi = mid.saturating_add((first_nl + 1) as u64);
    if next_hi < hi { ProbeLine::ShrinkHi(next_hi) } else { ProbeLine::Abort }
}

/// O(log N) lookup of `full_ref` inside a `sorted` `packed-refs` file larger than 64 KiB using `pread`,
/// avoiding reading the whole multi-MB file on cold misses or unsettled writes.
///
/// Returns `Some(status)` when answered conclusively (resolved, invalid OID, absent, missing, or unreadable),
/// or `None` when the file is small (`< 64 KiB`), lacks the `# pack-refs with: ... sorted` header, or hits an
/// unusual/malformed line so the caller falls back to full-file parsing.
/// When `peel` is true, an immediately following `^<oid>` peeled-tag line overrides the ref's SHA (matching
/// `revlist_cache::parse_packed_refs`); when `peel` is false, `^<oid>` lines are skipped (matching `git rev-parse`).
#[cfg(unix)]
pub fn binary_search_sorted_packed_ref(
    path: &Path,
    full_ref: &str,
    max_bytes: u64,
    peel: bool,
) -> Option<PackedRefStatus> {
    binary_search_sorted_packed_ref_stamped(path, full_ref, max_bytes, peel).map(|(_, status)| status)
}

#[cfg(unix)]
fn binary_search_sorted_packed_ref_stamped(
    path: &Path,
    full_ref: &str,
    max_bytes: u64,
    peel: bool,
) -> Option<(Option<FileStamp>, PackedRefStatus)> {
    let (file, open_stamp, mut lo, file_len) = match open_sorted_packed_refs(path, max_bytes) {
        SortedPackedOpen::Ready(f, stamp, start, len) => (f, stamp, start, len),
        SortedPackedOpen::Missing => return Some((None, PackedRefStatus::Missing)),
        SortedPackedOpen::Unreadable => return Some((None, PackedRefStatus::Unreadable)),
        SortedPackedOpen::Fallback => return None,
    };
    let mut hi = file_len;
    let mut probe = vec![0u8; SORTED_PACKED_REFS_PROBE_BYTES];

    while hi.saturating_sub(lo) > SORTED_PACKED_REFS_LINEAR_WINDOW {
        let mid = lo + (hi - lo) / 2;
        match probe_sorted_ref(&file, mid, hi, &mut probe) {
            ProbeLine::ShrinkHi(next_hi) => hi = next_hi,
            ProbeLine::Abort => return None,
            ProbeLine::Ref { line_start, line_end, oid, refname } => match refname.as_bytes().cmp(full_ref.as_bytes()) {
                std::cmp::Ordering::Equal => {
                    let status = match normalize_sha(oid) {
                        Some(sha) => PackedRefStatus::Resolved(if peel { maybe_peel_at(&file, line_end, sha) } else { sha }),
                        None => PackedRefStatus::PresentInvalid,
                    };
                    return Some((stable_open_stamp(&file, open_stamp), status));
                }
                std::cmp::Ordering::Less => {
                    if line_end <= lo { return None; }
                    lo = line_end;
                }
                std::cmp::Ordering::Greater => {
                    if line_start >= hi { return None; }
                    hi = line_start;
                }
            },
        }
    }

    // Exact line-aligned linear scan over `[lo..hi]` plus up to 128 bytes past `hi` so an immediate `^<oid>`
    // peeled line on the final row of `[lo..hi]` is observed when `peel == true`.
    let scan_end = if peel { hi.saturating_add(128).min(file_len) } else { hi };
    let scan_len = usize::try_from(scan_end.saturating_sub(lo)).ok()?;
    let mut tail = vec![0u8; scan_len];
    let n = read_at_upto(&file, lo, &mut tail).ok()?;
    let body = std::str::from_utf8(&tail[..n]).ok()?;
    let hi_rel = (hi - lo) as usize;
    let mut pos = 0usize;
    let mut matched: Option<Option<String>> = None;
    for raw_line in body.split_inclusive('\n') {
        let line_start_rel = pos;
        pos += raw_line.len();
        let line = raw_line.trim_end_matches(['\n', '\r']);
        if let Some(ref mut found) = matched {
            if peel {
                if let Some(peeled) = line.strip_prefix('^') {
                    if found.is_some() {
                        if let Some(p_sha) = normalize_sha(peeled) {
                            *found = Some(p_sha);
                        }
                    }
                }
            }
            let status = match found.take() {
                Some(sha) => PackedRefStatus::Resolved(sha),
                None => PackedRefStatus::PresentInvalid,
            };
            return Some((stable_open_stamp(&file, open_stamp), status));
        }
        if line_start_rel >= hi_rel {
            break;
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        let (oid, refname) = line.split_once(' ')?;
        let refname = refname.trim();
        match refname.as_bytes().cmp(full_ref.as_bytes()) {
            std::cmp::Ordering::Equal => {
                let sha = normalize_sha(oid);
                if !peel {
                    let status = match sha {
                        Some(s) => PackedRefStatus::Resolved(s),
                        None => PackedRefStatus::PresentInvalid,
                    };
                    return Some((stable_open_stamp(&file, open_stamp), status));
                }
                matched = Some(sha);
            }
            std::cmp::Ordering::Greater => return Some((stable_open_stamp(&file, open_stamp), PackedRefStatus::Absent)),
            std::cmp::Ordering::Less => {}
        }
    }
    if let Some(found) = matched {
        let status = match found {
            Some(sha) => PackedRefStatus::Resolved(sha),
            None => PackedRefStatus::PresentInvalid,
        };
        return Some((stable_open_stamp(&file, open_stamp), status));
    }
    Some((stable_open_stamp(&file, open_stamp), PackedRefStatus::Absent))
}

#[cfg(not(unix))]
pub fn binary_search_sorted_packed_ref(
    _path: &Path,
    _full_ref: &str,
    _max_bytes: u64,
    _peel: bool,
) -> Option<PackedRefStatus> {
    None
}

#[cfg(not(unix))]
fn binary_search_sorted_packed_ref_stamped(
    _path: &Path,
    _full_ref: &str,
    _max_bytes: u64,
    _peel: bool,
) -> Option<(Option<FileStamp>, PackedRefStatus)> {
    None
}

/// O(log N) prefix probe inside a `sorted` `packed-refs` file larger than 64 KiB using `pread`,
/// avoiding reading the whole multi-MB file on cold misses or unsettled writes.
///
/// Returns `Some((stable_stamp, status))` when answered conclusively (present, absent, missing, or unreadable), or
/// `None` when the file is small (`< 64 KiB`), lacks `# pack-refs with: ... sorted`, or hits an
/// unusual/malformed line so the caller falls back to full-file parsing.
#[cfg(unix)]
fn binary_search_sorted_packed_ref_prefix_stamped(
    path: &Path,
    prefix: &str,
    max_bytes: u64,
) -> Option<(Option<FileStamp>, PackedPrefixStatus)> {
    let (file, open_stamp, mut lo, mut hi) = match open_sorted_packed_refs(path, max_bytes) {
        SortedPackedOpen::Ready(f, stamp, start, len) => (f, stamp, start, len),
        SortedPackedOpen::Missing => return Some((None, PackedPrefixStatus::Missing)),
        SortedPackedOpen::Unreadable => return Some((None, PackedPrefixStatus::Unreadable)),
        SortedPackedOpen::Fallback => return None,
    };
    let mut probe = vec![0u8; SORTED_PACKED_REFS_PROBE_BYTES];

    while hi.saturating_sub(lo) > SORTED_PACKED_REFS_LINEAR_WINDOW {
        let mid = lo + (hi - lo) / 2;
        match probe_sorted_ref(&file, mid, hi, &mut probe) {
            ProbeLine::ShrinkHi(next_hi) => hi = next_hi,
            ProbeLine::Abort => return None,
            ProbeLine::Ref { line_start, line_end, oid, refname } => {
                if refname.starts_with(prefix) {
                    return normalize_sha(oid)
                        .map(|_| (stable_open_stamp(&file, open_stamp), PackedPrefixStatus::Present));
                }
                if refname.as_bytes() < prefix.as_bytes() {
                    if line_end <= lo { return None; }
                    lo = line_end;
                } else {
                    if line_start >= hi { return None; }
                    hi = line_start;
                }
            }
        }
    }

    let scan_len = usize::try_from(hi.saturating_sub(lo)).ok()?;
    let mut tail = vec![0u8; scan_len];
    let n = read_at_upto(&file, lo, &mut tail).ok()?;
    let body = std::str::from_utf8(&tail[..n]).ok()?;
    for raw_line in body.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        let (oid, refname) = line.split_once(' ')?;
        let refname = refname.trim();
        if refname.starts_with(prefix) {
            return normalize_sha(oid)
                .map(|_| (stable_open_stamp(&file, open_stamp), PackedPrefixStatus::Present));
        }
        if refname.as_bytes() > prefix.as_bytes() {
            return Some((stable_open_stamp(&file, open_stamp), PackedPrefixStatus::Absent));
        }
    }
    Some((stable_open_stamp(&file, open_stamp), PackedPrefixStatus::Absent))
}

#[cfg(not(unix))]
fn binary_search_sorted_packed_ref_prefix_stamped(
    _path: &Path,
    _prefix: &str,
    _max_bytes: u64,
) -> Option<(Option<FileStamp>, PackedPrefixStatus)> {
    None
}

/// Look up `full_ref` in `<common>/packed-refs`, memoizing the parsed map (or sparse binary-searched answers
/// on large sorted files) per repository keyed by `(dev, ino, len, mtime, ctime)` so warm lookups read 0 bytes
/// and cold lookups on large (`>= 64 KiB`) `sorted` files binary-search in O(log N) bytes.
/// Fails closed on symlinks, non-regular files, oversized files (> 16 MiB), or read/UTF-8 errors.
pub fn lookup_packed_ref_status(common: &Path, full_ref: &str) -> PackedRefStatus {
    let key = cache_repo_key(common);
    let packed_path = key.join("packed-refs");
    if let Ok(md) = std::fs::symlink_metadata(&packed_path) {
        if md.is_file() && md.len() <= REF_FILE_MAX {
            let stamp = FileStamp::from_meta(&md);
            let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            if cache.repos.get(&key).is_some_and(|e| e.stamp == stamp) {
                let seq = cache.seq.wrapping_add(1);
                cache.seq = seq;
                if let Some(entry) = cache.repos.get_mut(&key) {
                    entry.seq = seq;
                    match &entry.data {
                        PackedRefsData::Full(refs) => return answer_from_map(refs, full_ref),
                        PackedRefsData::Sparse { refs, .. } => {
                            if let Some(status) = refs.get(full_ref) {
                                return status.clone();
                            }
                        }
                    }
                }
            }
            drop(cache);
            if md.len() >= SORTED_PACKED_REFS_MIN_BYTES {
                if let Some((actual_stamp, status)) =
                    binary_search_sorted_packed_ref_stamped(&packed_path, full_ref, REF_FILE_MAX, true)
                {
                    if matches!(status, PackedRefStatus::Missing | PackedRefStatus::Unreadable) {
                        evict_packed_refs(&key);
                    } else if let Some(st) = actual_stamp {
                        PACKED_REFS_CACHE
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .put_sparse_ref(key, st, full_ref, status.clone());
                    }
                    return status;
                }
            }
        }
    }
    match with_packed_refs(common, |refs| answer_from_map(refs, full_ref)) {
        Ok(status) => status,
        Err(PackedRefsReadErr::Missing) => PackedRefStatus::Missing,
        Err(PackedRefsReadErr::Unreadable(_)) => PackedRefStatus::Unreadable,
    }
}

/// Whether `<common>/packed-refs` contains any ref whose name starts with `prefix`,
/// preserving the distinction between `Absent`, `Missing`, and `Unreadable` (fail-closed).
/// Hits `PACKED_REFS_CACHE` when warm (0 bytes read), or O(log N) binary-searches large sorted
/// `packed-refs` files without reading the entire file and memoizes the result under `FileStamp`.
pub fn packed_refs_has_prefix_status(common: &Path, prefix: &str) -> PackedPrefixStatus {
    let key = cache_repo_key(common);
    let packed_path = key.join("packed-refs");
    if let Ok(md) = std::fs::symlink_metadata(&packed_path) {
        if md.is_file() && md.len() <= REF_FILE_MAX {
            let stamp = FileStamp::from_meta(&md);
            let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            if cache.repos.get(&key).is_some_and(|e| e.stamp == stamp) {
                let seq = cache.seq.wrapping_add(1);
                cache.seq = seq;
                if let Some(entry) = cache.repos.get_mut(&key) {
                    entry.seq = seq;
                    match &entry.data {
                        PackedRefsData::Full(refs) => {
                            return if refs.keys().any(|k| k.starts_with(prefix)) {
                                PackedPrefixStatus::Present
                            } else {
                                PackedPrefixStatus::Absent
                            };
                        }
                        PackedRefsData::Sparse { prefixes, .. } => {
                            if let Some(&status) = prefixes.get(prefix) {
                                return status;
                            }
                        }
                    }
                }
            }
            drop(cache);
            if md.len() >= SORTED_PACKED_REFS_MIN_BYTES {
                if let Some((actual_stamp, status)) =
                    binary_search_sorted_packed_ref_prefix_stamped(&packed_path, prefix, REF_FILE_MAX)
                {
                    if matches!(status, PackedPrefixStatus::Missing | PackedPrefixStatus::Unreadable) {
                        evict_packed_refs(&key);
                    } else if let Some(st) = actual_stamp {
                        PACKED_REFS_CACHE
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .put_sparse_prefix(key, st, prefix, status);
                    }
                    return status;
                }
            }
        }
    }
    match with_packed_refs(common, |refs| refs.keys().any(|k| k.starts_with(prefix))) {
        Ok(true) => PackedPrefixStatus::Present,
        Ok(false) => PackedPrefixStatus::Absent,
        Err(PackedRefsReadErr::Missing) => PackedPrefixStatus::Missing,
        Err(PackedRefsReadErr::Unreadable(_)) => PackedPrefixStatus::Unreadable,
    }
}

/// Whether `<common>/packed-refs` contains any ref whose name starts with `prefix` (reusing `PACKED_REFS_CACHE`
/// and O(log N) binary search on large sorted `packed-refs`).
/// Returns `None` when `packed-refs` is missing, symlinked, oversized (> 16 MiB), or unreadable.
pub fn packed_refs_has_prefix(common: &Path, prefix: &str) -> Option<bool> {
    match packed_refs_has_prefix_status(common, prefix) {
        PackedPrefixStatus::Present => Some(true),
        PackedPrefixStatus::Absent => Some(false),
        PackedPrefixStatus::Missing | PackedPrefixStatus::Unreadable => None,
    }
}

fn lookup_packed_ref(common: &Path, full_ref: &str) -> Option<String> {
    match lookup_packed_ref_status(common, full_ref) {
        PackedRefStatus::Resolved(sha) => Some(sha),
        _ => None,
    }
}

/// The ref names `<common>/packed-refs` holds under `prefix`, from the SAME line reader the ref lookups use
/// ([`lookup_packed_ref_status`]), so enumeration and lookup never disagree about what the file holds. Only the names
/// under `prefix` are kept and memoized: a multi-MB `packed-refs` never leaves the whole map behind.
///
/// `Ok(names)` covers both "the file is not there" (no names, and nothing wrong) and "read, and it holds these
/// names" — a name whose own id does not read is still listed: the id is the caller's to validate through the
/// estate's one id reader. `Err` is the file that IS there and this reader refused, with why ([`PackedRefsReadErr`]),
/// so a caller says "could not read" and never reads a refusal as "holds none".
pub fn packed_refs_under_prefix(common: &Path, prefix: &str) -> Result<Vec<String>, PackedRefsReadErr> {
    let key = cache_repo_key(common);
    let packed_path = key.join("packed-refs");
    if let Ok(md) = std::fs::symlink_metadata(&packed_path) {
        if md.is_file() && md.len() <= REF_FILE_MAX {
            let stamp = FileStamp::from_meta(&md);
            let held = PACKED_REFS_CACHE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .repos
                .get(&key)
                .filter(|e| e.stamp == stamp)
                .and_then(|e| e.prefixes.get(prefix).cloned());
            if let Some(names) = held {
                return Ok(names);
            }
        }
    }
    let (names, stamp) = read_packed_refs_text(&packed_path, |text, stamp| {
        (names_under_prefix(text, prefix), stamp)
    })?;
    PACKED_REFS_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .put_prefix_names(key, stamp, prefix, names.clone());
    Ok(names)
}

fn resolve_exact_ref(gitdir: &Path, common: &Path, name: &str, depth: usize) -> Option<String> {
    if depth > MAX_SYMREF_DEPTH || !safe_rel_ref(name) {
        return None;
    }
    // Per-worktree refs (HEAD, MERGE_HEAD, etc.) live in `gitdir`; `refs/...` live in `common` (or `gitdir` for worktree-private refs).
    let loose_candidates: [PathBuf; 2] = if name == "HEAD" || !name.starts_with("refs/") {
        [gitdir.join(name), common.join(name)]
    } else {
        [common.join(name), gitdir.join(name)]
    };
    for cand in &loose_candidates {
        // Only absence permits a packed answer. An unread loose ref may supersede it, and a
        // linked worktree's HEAD must never fall through to the main checkout's HEAD.
        let raw = match crate::fs::read_no_follow(cand, SMALL_REF_MAX, false) {
            Ok((raw, _)) => raw,
            Err(e) if name != "HEAD" && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let line = std::str::from_utf8(&raw).ok()?.lines().next()?.trim();
        if let Some(target) = line.strip_prefix("ref:") {
            return resolve_exact_ref(gitdir, common, target.trim(), depth + 1);
        }
        return normalize_sha(line);
    }
    if name.starts_with("refs/") {
        return lookup_packed_ref(common, name);
    }
    None
}

/// Resolve `spec` (`HEAD`, `refs/...`, `origin/main`, `main`, or a 40-hex commit SHA) to a lowercase
/// 40-hex OID by reading `.git` files directly, without spawning `git`.
///
/// Returns `None` on any syntax/layout this reader declines (e.g. `~1`, `^`, reftable, symlinks,
/// ambiguous refs), letting the caller fall back to `git rev-parse`.
pub fn resolve_ref_sha_no_spawn(cwd: &Path, spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty()
        || spec.starts_with('-')
        || spec.contains("..")
        || spec.contains(['~', '^', ':', '@', '*', '?', '[', '\\', ' ', '\t', '\n', '\r'])
    {
        return None;
    }
    if let Some(sha) = normalize_sha(spec) {
        return Some(sha);
    }
    let (gitdir, common) = gitdirs_no_spawn(cwd)?;
    // Decline reftable repositories (git extensions.refStorage = reftable).
    if common.join("reftable").is_dir() {
        return None;
    }
    if spec == "HEAD" || spec.starts_with("refs/") {
        return resolve_exact_ref(&gitdir, &common, spec, 0);
    }
    // Standard gitrevisions(7) DWIM order, returning only when unambiguous or matched in order.
    let candidates = [
        format!("refs/{spec}"),
        format!("refs/tags/{spec}"),
        format!("refs/heads/{spec}"),
        format!("refs/remotes/{spec}"),
        format!("refs/remotes/{spec}/HEAD"),
    ];
    let mut hits: Vec<String> = Vec::new();
    for cand in &candidates {
        if let Some(sha) = resolve_exact_ref(&gitdir, &common, cand, 0) {
            hits.push(sha);
        }
    }
    // Only return when unambiguously resolved to one ref (avoids DWIM mismatch with git).
    if hits.len() == 1 {
        hits.pop()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitdirs_no_spawn_rejects_missing_paths_under_ancestor_repo_and_follows_dir_symlinks() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("fleet-gitdirs-missing-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ancestor = base.join("org");
        std::fs::create_dir_all(ancestor.join(".git/objects")).unwrap();
        std::fs::write(ancestor.join(".git/HEAD"), "ref: refs/heads/master\n").unwrap();
        let child_repo = ancestor.join("repo-a");
        let sub = child_repo.join("sub");
        std::fs::create_dir_all(child_repo.join(".git/objects")).unwrap();
        std::fs::write(child_repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        let file = child_repo.join("README.md");
        std::fs::write(&file, "hi\n").unwrap();

        // Non-existent worktree or repo_root under an ancestor git repo must read None, never ancestor/.git.
        assert_eq!(gitdirs_no_spawn(&ancestor.join("repo-b-wt/seats/seat-b")), None);
        assert_eq!(gitdirs_no_spawn(&ancestor.join("deleted-repo")), None);
        assert_eq!(gitdirs_no_spawn(&child_repo.join("deleted-subdir")), None);
        // Regular file is not a git directory / checkout root.
        assert_eq!(gitdirs_no_spawn(&file), None);

        #[cfg(unix)]
        {
            let link_sub = base.join("link-to-sub");
            std::os::unix::fs::symlink(&sub, &link_sub).unwrap();
            let canon_git = std::fs::canonicalize(child_repo.join(".git")).unwrap();
            assert_eq!(gitdirs_no_spawn(&link_sub), Some((canon_git.clone(), canon_git)));

            let broken = ancestor.join("broken-link");
            std::os::unix::fs::symlink(base.join("does-not-exist"), &broken).unwrap();
            assert_eq!(gitdirs_no_spawn(&broken), None);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    fn make_sorted_packed_dir(tag: &str, body: &str) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("fleet-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let git = base.join(".git");
        std::fs::create_dir_all(&git).unwrap();
        assert!(body.len() > 1_200_000);
        std::fs::write(git.join("packed-refs"), body.as_bytes()).unwrap();
        (base, git)
    }

    #[test]
    fn packed_ref_id_is_the_estates_one_id_reader_not_a_second_width_or_case_rule() {
        let sha256 = "b".repeat(64);
        let upper40 = "E".repeat(40);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("fleet-packed-id-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let git = base.join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("packed-refs"), format!("{sha256} refs/heads/lane/x\n")).unwrap();
        assert_eq!(
            lookup_packed_ref_status(&git, "refs/heads/lane/x"),
            PackedRefStatus::Resolved(sha256.clone()),
            "a SHA-256 repository's packed lane ref reads its 64-hex id"
        );
        std::fs::write(git.join("packed-refs"), format!("{upper40} refs/heads/lane/up\n")).unwrap();
        assert_eq!(
            lookup_packed_ref_status(&git, "refs/heads/lane/up"),
            PackedRefStatus::PresentInvalid,
            "an upper-case id is not a full id, so it reads as no id, never as a tip"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sorted_packed_refs_lookup_uses_binary_search_instead_of_full_read() {
        let mut body = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        let target_sha = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f60000";
        let peeled_sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let first_sha = "1111111111111111111111111111111111111111";
        let last_sha = "ffffffffffffffffffffffffffffffffffffffff";
        for i in 0..16_000u32 {
            let sha = if i == 0 {
                first_sha
            } else if i == 8_000 {
                target_sha
            } else if i == 15_999 {
                last_sha
            } else {
                "0123456789abcdef0123456789abcdef01234567"
            };
            body.push_str(&format!("{sha} refs/heads/lane/item-{i:05}-padding-for-realistic-ref-length\n"));
            if i % 10 == 1 {
                body.push_str(&format!("^{peeled_sha}\n"));
            }
        }
        let (base, git) = make_sorted_packed_dir("packed-bsearch", &body);

        #[cfg(target_os = "linux")]
        {
            let b = crate::proc::thread_read_bytes().expect("rchar");
            assert_eq!(
                lookup_packed_ref_status(&git, "refs/heads/lane/item-08000-padding-for-realistic-ref-length"),
                PackedRefStatus::Resolved(target_sha.to_owned())
            );
            assert_eq!(
                lookup_packed_ref_status(&git, "refs/heads/lane/item-08001-padding-for-realistic-ref-length"),
                PackedRefStatus::Resolved(peeled_sha.to_owned())
            );
            assert_eq!(
                lookup_packed_ref_status(&git, "refs/heads/lane/item-00000-padding-for-realistic-ref-length"),
                PackedRefStatus::Resolved(first_sha.to_owned())
            );
            assert_eq!(
                lookup_packed_ref_status(&git, "refs/heads/lane/item-15999-padding-for-realistic-ref-length"),
                PackedRefStatus::Resolved(last_sha.to_owned())
            );
            assert_eq!(
                lookup_packed_ref_status(&git, "refs/heads/lane/item-08000-missing"),
                PackedRefStatus::Absent
            );
            let d = crate::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
            assert!(
                d < 256 * 1024,
                "5 cold lookups on >1.2 MiB sorted packed-refs must binary-search (< 256 KiB, got {d} B)"
            );
            let w0 = crate::proc::thread_read_bytes().expect("rchar");
            assert_eq!(lookup_packed_ref_status(&git, "refs/heads/lane/item-08000-padding-for-realistic-ref-length"), PackedRefStatus::Resolved(target_sha.to_owned()));
            assert_eq!(lookup_packed_ref_status(&git, "refs/heads/lane/item-08000-missing"), PackedRefStatus::Absent);
            let wd = crate::proc::thread_read_bytes().expect("rchar").saturating_sub(w0);
            assert!(wd < 1024, "warm ref lookups must hit sparse PACKED_REFS_CACHE (< 1 KiB incl. /proc/self/io, got {wd} B)");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sorted_packed_refs_prefix_uses_binary_search_instead_of_full_read() {
        let mut body = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        let sha = "0123456789abcdef0123456789abcdef01234567";
        for i in 0..15_000u32 {
            body.push_str(&format!("{sha} refs/heads/lane/item-{i:05}-padding-for-realistic-ref-length\n"));
        }
        body.push_str(&format!("{sha} refs/rescue/workgc/room-1/{sha}\n"));
        for i in 0..1_000u32 {
            body.push_str(&format!("{sha} refs/tags/v-{i:05}-padding-for-realistic-ref-length\n"));
        }
        let (base, git) = make_sorted_packed_dir("packed-pfx", &body);

        #[cfg(target_os = "linux")]
        {
            let b = crate::proc::thread_read_bytes().expect("rchar");
            assert_eq!(packed_refs_has_prefix(&git, "refs/rescue/workgc/"), Some(true));
            assert_eq!(packed_refs_has_prefix(&git, "refs/rescue/absent/"), Some(false));
            assert_eq!(packed_refs_has_prefix(&git, "refs/heads/lane/"), Some(true));
            assert_eq!(packed_refs_has_prefix(&git, "refs/zzz/none/"), Some(false));
            assert_eq!(packed_refs_has_prefix(&git, "refs/aaa/none/"), Some(false));
            let d = crate::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
            assert!(
                d < 256 * 1024,
                "5 cold prefix lookups on >1.2 MiB sorted packed-refs must binary-search (< 256 KiB, got {d} B)"
            );
            let w0 = crate::proc::thread_read_bytes().expect("rchar");
            assert_eq!(packed_refs_has_prefix(&git, "refs/rescue/workgc/"), Some(true));
            assert_eq!(packed_refs_has_prefix(&git, "refs/rescue/absent/"), Some(false));
            assert_eq!(packed_refs_has_prefix(&git, "refs/heads/lane/"), Some(true));
            assert_eq!(packed_refs_has_prefix(&git, "refs/zzz/none/"), Some(false));
            assert_eq!(packed_refs_has_prefix(&git, "refs/aaa/none/"), Some(false));
            let wd = crate::proc::thread_read_bytes().expect("rchar").saturating_sub(w0);
            assert!(wd < 1024, "5 warm prefix lookups must hit sparse PACKED_REFS_CACHE (< 1 KiB incl. /proc/self/io, got {wd} B)");
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
