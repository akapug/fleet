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

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const CACHE_CAP: usize = 4096;
/// Maximum repositories whose parsed `packed-refs` map is memoized in-process.
const PACKED_REFS_CACHE_CAP: usize = 64;
/// Maximum bytes read from `.git`, `HEAD`, loose refs, or `packed-refs` during zero-spawn lookup.
const REF_FILE_MAX: u64 = 16 << 20;
const SMALL_REF_MAX: u64 = 64 << 10;
/// Maximum symbolic-ref hops (matches git's `SYMREF_MAXDEPTH`).
const MAX_SYMREF_DEPTH: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CountKind {
    /// `git rev-list --count <base>..<tip>` -> `(0, count)`
    OneWay,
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
struct ObjectStoreStamp {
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

fn normalize_sha(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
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
fn object_store_stamp(repo: &Path, base: &str, tip: &str) -> Option<ObjectStoreStamp> {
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
pub fn count_one_way<E: CachedFailure>(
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
    let key = CacheKey {
        repo: cache_repo_key(repo),
        kind: CountKind::OneWay,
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

/// Cached `git rev-list --left-right --count <base_sha>...<tip_sha>` returning `(left_behind, right_ahead)`.
///
/// - If `base_sha` and `tip_sha` are equal valid 40-hex SHAs, returns `Ok((0, 0))` without invoking `compute`.
/// - If either is not a valid 40-hex SHA, invokes `compute` directly without caching.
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
    let file = crate::fs::open_no_follow(path, OpenOptions::new().read(true), true).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if (buf.len() as u64) > max_bytes {
        return None;
    }
    Some(buf)
}

/// Locate `(gitdir, commondir)` for a checkout or bare/common git directory without spawning git.
pub fn gitdirs_no_spawn(path: &Path) -> Option<(PathBuf, PathBuf)> {
    // Case 1: `path` itself is a gitdir / bare repo (has HEAD + objects or commondir).
    if path.join("HEAD").is_file() && (path.join("objects").is_dir() || path.join("commondir").is_file()) {
        let gitdir = std::fs::canonicalize(path).ok()?;
        let common = commondir_of(&gitdir);
        return Some((gitdir, common));
    }
    // Case 2: walk up looking for `.git` (directory or worktree pointer file).
    let mut cur = Some(path);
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

fn safe_rel_ref(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains('\0')
        && !name.contains('\\')
        && name.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedRefsStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl PackedRefsStamp {
    fn from_meta(md: &std::fs::Metadata) -> Self {
        Self {
            dev: md.dev(),
            ino: md.ino(),
            len: md.len(),
            mtime: md.mtime(),
            mtime_nsec: md.mtime_nsec(),
            ctime: md.ctime(),
            ctime_nsec: md.ctime_nsec(),
        }
    }
}

struct PackedRefsEntry {
    seq: u64,
    stamp: PackedRefsStamp,
    refs: HashMap<String, Option<String>>,
}

#[derive(Default)]
struct PackedRefsCache {
    seq: u64,
    repos: HashMap<PathBuf, PackedRefsEntry>,
}

static PACKED_REFS_CACHE: LazyLock<Mutex<PackedRefsCache>> =
    LazyLock::new(|| Mutex::new(PackedRefsCache::default()));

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

fn parse_packed_refs(text: &str) -> HashMap<String, Option<String>> {
    let mut refs: HashMap<String, Option<String>> = HashMap::new();
    let mut last_ref: Option<String> = None;
    for line in text.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some(peeled) = line.strip_prefix('^') {
            if let Some(ref prev) = last_ref {
                if let Some(Some(_)) = refs.get(prev) {
                    if let Some(sha) = normalize_sha(peeled) {
                        refs.insert(prev.clone(), Some(sha));
                    }
                }
            }
            continue;
        }
        let Some((oid, refname)) = line.split_once(' ') else {
            last_ref = None;
            continue;
        };
        let key = refname.trim().to_owned();
        refs.insert(key.clone(), normalize_sha(oid));
        last_ref = Some(key);
    }
    refs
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

/// Look up `full_ref` in `<common>/packed-refs`, memoizing the parsed map per repository keyed by
/// `(dev, ino, len, mtime, ctime)` so N packed worktrees read `packed-refs` at most once per repo.
/// Fails closed on symlinks, non-regular files, oversized files (> 16 MiB), or read/UTF-8 errors.
pub fn lookup_packed_ref_status(common: &Path, full_ref: &str) -> PackedRefStatus {
    let key = cache_repo_key(common);
    let packed_path = key.join("packed-refs");
    let stamp = match std::fs::symlink_metadata(&packed_path) {
        Ok(md) if md.is_file() && md.len() <= REF_FILE_MAX => PackedRefsStamp::from_meta(&md),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_packed_refs(&key);
            return PackedRefStatus::Missing;
        }
        _ => {
            evict_packed_refs(&key);
            return PackedRefStatus::Unreadable;
        }
    };
    {
        let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if cache.repos.get(&key).is_some_and(|e| e.stamp == stamp) {
            let seq = cache.seq.wrapping_add(1);
            cache.seq = seq;
            if let Some(entry) = cache.repos.get_mut(&key) {
                entry.seq = seq;
                return answer_from_map(&entry.refs, full_ref);
            }
        }
    }
    let file = match crate::fs::open_no_follow(&packed_path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_packed_refs(&key);
            return PackedRefStatus::Missing;
        }
        Err(_) => {
            evict_packed_refs(&key);
            return PackedRefStatus::Unreadable;
        }
    };
    let Ok(meta) = file.metadata() else {
        evict_packed_refs(&key);
        return PackedRefStatus::Unreadable;
    };
    if !meta.is_file() || meta.len() > REF_FILE_MAX {
        evict_packed_refs(&key);
        return PackedRefStatus::Unreadable;
    }
    let actual_stamp = PackedRefsStamp::from_meta(&meta);
    let mut buf = Vec::with_capacity(meta.len() as usize);
    if file
        .take(REF_FILE_MAX.saturating_add(1))
        .read_to_end(&mut buf)
        .is_err()
        || (buf.len() as u64) > REF_FILE_MAX
    {
        evict_packed_refs(&key);
        return PackedRefStatus::Unreadable;
    }
    let Ok(text) = std::str::from_utf8(&buf) else {
        evict_packed_refs(&key);
        return PackedRefStatus::Unreadable;
    };
    let refs = parse_packed_refs(text);
    let answer = answer_from_map(&refs, full_ref);
    {
        let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if cache.repos.len() >= PACKED_REFS_CACHE_CAP && !cache.repos.contains_key(&key) {
            if let Some(oldest) = cache
                .repos
                .iter()
                .min_by_key(|(_, e)| e.seq)
                .map(|(k, _)| k.clone())
            {
                cache.repos.remove(&oldest);
            }
        }
        let seq = cache.seq.wrapping_add(1);
        cache.seq = seq;
        cache.repos.insert(
            key,
            PackedRefsEntry {
                seq,
                stamp: actual_stamp,
                refs,
            },
        );
    }
    answer
}

fn lookup_packed_ref(common: &Path, full_ref: &str) -> Option<String> {
    match lookup_packed_ref_status(common, full_ref) {
        PackedRefStatus::Resolved(sha) => Some(sha),
        _ => None,
    }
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
        if let Some(raw) = read_bounded_regular(cand, SMALL_REF_MAX) {
            let line = std::str::from_utf8(&raw).ok()?.lines().next()?.trim();
            if let Some(target) = line.strip_prefix("ref:") {
                return resolve_exact_ref(gitdir, common, target.trim(), depth + 1);
            }
            return normalize_sha(line);
        }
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
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleet-revlist-cache-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unchanged_head_and_base_runs_zero_rev_list_calls_on_second_pass_and_invalidates_on_move() {
        let dir = tmp("cache-hit-and-invalidate");
        git(&dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "1\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-m", "base"]);
        let base1 = git(&dir, &["rev-parse", "HEAD"]);

        git(&dir, &["checkout", "-b", "lane/x"]);
        std::fs::write(dir.join("a.txt"), "2\n").unwrap();
        git(&dir, &["commit", "-am", "lane-1"]);
        let head1 = git(&dir, &["rev-parse", "HEAD"]);

        assert_eq!(resolve_ref_sha_no_spawn(&dir, "HEAD").as_deref(), Some(head1.as_str()));
        assert_eq!(resolve_ref_sha_no_spawn(&dir, "main").as_deref(), Some(base1.as_str()));
        assert_eq!(resolve_ref_sha_no_spawn(&dir, "refs/heads/main").as_deref(), Some(base1.as_str()));

        let calls = AtomicUsize::new(0);
        let run_one = |b: &str, t: &str| -> Result<u64, String> {
            count_one_way(&dir, b, t, || {
                calls.fetch_add(1, Ordering::SeqCst);
                let out = git(&dir, &["rev-list", "--count", &format!("{b}..{t}")]);
                out.parse::<u64>().map_err(|e| e.to_string())
            })
        };

        // First pass runs git rev-list --count once.
        assert_eq!(run_one(&base1, &head1).unwrap(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Second pass on unchanged (HEAD, base) runs 0 rev-list calls.
        assert_eq!(run_one(&base1, &head1).unwrap(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "second pass on unchanged (HEAD, base) must run 0 rev-list calls");

        // Equal SHAs take the 0-call fast path without ever invoking git.
        assert_eq!(run_one(&head1, &head1).unwrap(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "equal SHAs must not spawn rev-list");

        // Advance HEAD: invalidates cleanly and recounts.
        std::fs::write(dir.join("a.txt"), "3\n").unwrap();
        git(&dir, &["commit", "-am", "lane-2"]);
        let head2 = resolve_ref_sha_no_spawn(&dir, "HEAD").unwrap();
        assert_ne!(head2, head1);
        assert_eq!(run_one(&base1, &head2).unwrap(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "moving HEAD must invalidate and recount");

        // Advance base (main): invalidates cleanly and recounts.
        git(&dir, &["checkout", "main"]);
        std::fs::write(dir.join("b.txt"), "m\n").unwrap();
        git(&dir, &["add", "b.txt"]);
        git(&dir, &["commit", "-m", "main-2"]);
        let base2 = resolve_ref_sha_no_spawn(&dir, "refs/heads/main").unwrap();
        assert_ne!(base2, base1);

        let lr_calls = AtomicUsize::new(0);
        let run_lr = |b: &str, t: &str| -> Result<(u64, u64), String> {
            count_left_right(&dir, b, t, || {
                lr_calls.fetch_add(1, Ordering::SeqCst);
                let out = git(&dir, &["rev-list", "--left-right", "--count", &format!("{b}...{t}")]);
                let (l, r) = out.split_once('\t').ok_or_else(|| "bad tab".to_owned())?;
                Ok((l.parse::<u64>().unwrap(), r.parse::<u64>().unwrap()))
            })
        };
        assert_eq!(run_lr(&base2, &head2).unwrap(), (1, 2));
        assert_eq!(lr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(run_lr(&base2, &head2).unwrap(), (1, 2));
        assert_eq!(lr_calls.load(Ordering::SeqCst), 1, "second left-right pass must run 0 rev-list calls");

        // Packed-refs resolution works without spawning git.
        git(&dir, &["pack-refs", "--all"]);
        assert_eq!(resolve_ref_sha_no_spawn(&dir, "refs/heads/main").as_deref(), Some(base2.as_str()));

        // A transient failure is never cached.
        let err_calls = AtomicUsize::new(0);
        let fake_a = "1111111111111111111111111111111111111111";
        let fake_b = "2222222222222222222222222222222222222222";
        for _ in 0..2 {
            let res: Result<u64, &str> = count_one_way(&dir, fake_a, fake_b, || {
                err_calls.fetch_add(1, Ordering::SeqCst);
                Err("boom")
            });
            assert!(res.is_err());
        }
        assert_eq!(err_calls.load(Ordering::SeqCst), 2, "transient errors must never be cached");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn proc_self_rchar() -> u64 {
        let text = std::fs::read_to_string("/proc/thread-self/io").expect("/proc/thread-self/io readable");
        text.lines()
            .find_map(|l| l.strip_prefix("rchar:").and_then(|v| v.trim().parse::<u64>().ok()))
            .expect("rchar line")
    }

    #[test]
    fn proc_rchar_counter_isolates_current_thread_from_parallel_sibling_reads() {
        let dir = tmp("rchar-thread-isolation");
        let noise_file = dir.join("noise.bin");
        let payload = vec![b'x'; 2 * 1024 * 1024];
        std::fs::write(&noise_file, &payload).unwrap();

        let r0 = proc_self_rchar();
        let noise_path = noise_file.clone();
        let sibling = std::thread::spawn(move || {
            let mut total = 0usize;
            for _ in 0..4 {
                total += std::fs::read(&noise_path).unwrap().len();
            }
            total
        });
        assert_eq!(sibling.join().unwrap(), 8 * 1024 * 1024);
        let delta = proc_self_rchar().saturating_sub(r0);
        assert!(
            delta < 64 * 1024,
            "current-thread rchar helper must ignore parallel sibling thread reads (< 65536 B), got {delta} B"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packed_refs_memoizes_across_lookups_and_refreshes_on_change() {
        let dir = tmp("packed-refs-memo");
        git(&dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "1\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-m", "c1"]);
        let sha1 = git(&dir, &["rev-parse", "HEAD"]);
        std::fs::write(dir.join("a.txt"), "2\n").unwrap();
        git(&dir, &["commit", "-am", "c2"]);
        let sha2 = git(&dir, &["rev-parse", "HEAD"]);

        // Create 24 branches and pad packed-refs to > 512 KiB so re-reads show clearly in rchar.
        let mut refs = Vec::new();
        for i in 0..24 {
            let name = format!("refs/heads/lane/packed-{i}");
            git(&dir, &["update-ref", &name, &sha1]);
            refs.push(name);
        }
        git(&dir, &["pack-refs", "--all"]);
        let packed_path = dir.join(".git/packed-refs");
        let mut raw = std::fs::read_to_string(&packed_path).unwrap();
        for i in 0..8000 {
            raw.push_str(&format!("{sha1} refs/tags/pad-{i:05}-xxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"));
        }
        std::fs::write(&packed_path, &raw).unwrap();
        let packed_len = std::fs::metadata(&packed_path).unwrap().len();
        assert!(packed_len > 500_000, "packed-refs should exceed 500 KiB, got {packed_len}");

        // Cold sweep across 24 packed refs must read packed-refs ONCE (not 24x).
        let r0 = proc_self_rchar();
        for r in &refs {
            assert_eq!(resolve_ref_sha_no_spawn(&dir, r).as_deref(), Some(sha1.as_str()));
        }
        let cold_rchar = proc_self_rchar().saturating_sub(r0);
        assert!(
            cold_rchar < packed_len * 3,
            "cold sweep over 24 packed refs should read packed-refs once (< {} B), got {} B",
            packed_len * 3,
            cold_rchar
        );

        // Warm sweep at rest must read 0 bytes of packed-refs.
        let r1 = proc_self_rchar();
        for r in &refs {
            assert_eq!(resolve_ref_sha_no_spawn(&dir, r).as_deref(), Some(sha1.as_str()));
        }
        let warm_rchar = proc_self_rchar().saturating_sub(r1);
        assert!(
            warm_rchar < packed_len / 4,
            "warm sweep over 24 packed refs must not re-read packed-refs (< {} B), got {} B",
            packed_len / 4,
            warm_rchar
        );

        let updated = raw.replacen(&format!("{sha1} refs/heads/lane/packed-0"), &format!("{sha2} refs/heads/lane/packed-0"), 1);
        let tmp_packed = dir.join(".git/packed-refs.new");
        std::fs::write(&tmp_packed, &updated).unwrap();
        std::fs::rename(&tmp_packed, &packed_path).unwrap();
        assert_eq!(
            resolve_ref_sha_no_spawn(&dir, "refs/heads/lane/packed-0").as_deref(),
            Some(sha2.as_str()),
            "packed-refs change must refresh memoized SHA"
        );

        // Symlinked packed-refs must fail closed (evict cache and return None).
        let target = dir.join(".git/packed-refs.real");
        std::fs::rename(&packed_path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &packed_path).unwrap();
        assert_eq!(
            resolve_ref_sha_no_spawn(&dir, "refs/heads/lane/packed-0"),
            None,
            "symlinked packed-refs must fail closed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_count_is_held_until_the_object_store_moves() {
        let dir = tmp("miss-cached");
        git(&dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "1\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-m", "base"]);
        let head = git(&dir, &["rev-parse", "HEAD"]);
        // A 40-hex SHA whose object is absent from this repository: `git rev-list --count` exits 128
        // ("Invalid revision range") on every spawn (live /experts: 12 such spawns per draw = ~100 ms).
        // The timestamp-dependent base commit can already occupy any fixed fanout directory.
        // Choose an absent one so creating it below always changes the stamp, even on a coarse clock.
        let objects = dir.join(".git/objects");
        let missing_sha = (1..=u8::MAX)
            .map(|byte| format!("{byte:02x}").repeat(20))
            .find(|sha| !objects.join(&sha[..2]).try_exists().unwrap())
            .expect("a one-commit fixture has an unused object directory");
        let missing = missing_sha.as_str();
        let calls = AtomicUsize::new(0);
        let run = || -> Result<u64, String> {
            count_one_way(&dir, missing, &head, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Err("fatal: Invalid revision range".to_owned())
            })
        };
        assert!(run().is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(run().is_err());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a failed count for an unchanged object store must be held, not respawned"
        );
        // Moving the object store (a fetched pack or a loose object lands) re-asks git.
        std::fs::create_dir(objects.join(&missing[..2])).unwrap();
        assert!(run().is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "object store change must re-run the count");

        // A transient error is not held.
        let transient = AtomicUsize::new(0);
        let transient_missing = "cafebabecafebabecafebabecafebabecafebabe";
        let run_transient = || -> Result<u64, String> {
            count_one_way(&dir, transient_missing, &head, || {
                transient.fetch_add(1, Ordering::SeqCst);
                Err("git rev-list failed".to_owned())
            })
        };
        assert!(run_transient().is_err());
        assert!(run_transient().is_err());
        assert_eq!(transient.load(Ordering::SeqCst), 2, "a transient failure must never be cached");

        let lr_calls = AtomicUsize::new(0);
        let run_lr = || -> Result<(u64, u64), String> {
            count_left_right(&dir, missing, &head, || {
                lr_calls.fetch_add(1, Ordering::SeqCst);
                Err("fatal: Invalid revision range".to_owned())
            })
        };
        assert!(run_lr().is_err());
        assert!(run_lr().is_err());
        assert_eq!(lr_calls.load(Ordering::SeqCst), 1, "a permanent left-right failure must be held too");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
