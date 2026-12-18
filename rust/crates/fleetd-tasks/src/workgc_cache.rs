//! Bounded, sound O(change) caches and zero-spawn metadata readers for `fab work gc` (`workgc.rs`).
//!
//! Safety direction (fail-closed):
//! - Reachability (`is_commit`, `on_trunk`, `remotes_held`, `branches_held`) is keyed by a live
//!   repository refs + objects fingerprint (`packed-refs`, `refs/remotes/**`, `refs/heads/**`,
//!   `objects/pack`, `objects/info/alternates`, `config`, `trunk`). Any ref/pack/config move or
//!   reftable/symlink/error misses and runs live git.
//! - Worktree status caches ONLY `DIRTY` (`KEEP`), never `CLEAN` (`COLLECT`), and verifies a
//!   concrete dirty witness path + `admin/HEAD` + loose HEAD ref + `admin/index` + `packed-refs` +
//!   `config` + `info/exclude` + `.gitignore` chain on every hit. A clean room always runs live
//!   `git status` before collection.
//! - Memory is strictly bounded by `work.git_kept_bytes` (`settings.board.kept_bytes`); setting
//!   `work.git_kept_bytes = 0` disables caching completely (instant rollback).

use fleetd_infra::crypto::sha256;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::revlist_cache::{lookup_packed_ref_status, resolve_ref_sha_no_spawn, PackedRefStatus};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const MAX_LOOSE_REF_WALK: usize = 8_192;
const SMALL_META_CAP: u64 = 64 << 10;
const FRESH_WINDOW_S: i64 = 2;
const CONFIG_FAST_CAP: u64 = 1 << 20;
const PACKED_REFS_FAST_CAP: u64 = 16 << 20;
const CACHE_DISK_VERSION: u32 = 1;
const CACHE_FILE_NAME: &str = "workgc-cache.json";
const CACHE_DISK_READ_MAX: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_meta(md: &fs::Metadata) -> Self {
        Self {
            dev: md.dev(),
            ino: md.ino(),
            size: md.size(),
            mtime: md.mtime(),
            mtime_nsec: md.mtime_nsec(),
            ctime: md.ctime(),
            ctime_nsec: md.ctime_nsec(),
        }
    }
}

fn file_stamp(path: &Path) -> Result<Option<FileStamp>, ()> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.is_file() => Ok(Some(FileStamp::from_meta(&md))),
        Ok(_) => Err(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn dir_stamp(path: &Path) -> Result<Option<FileStamp>, ()> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.is_dir() => Ok(Some(FileStamp::from_meta(&md))),
        Ok(_) => Err(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn path_stamp(path: &Path) -> Result<Option<(u8, FileStamp)>, ()> {
    match fs::symlink_metadata(path) {
        Ok(md) => {
            let kind = if md.is_file() {
                1
            } else if md.file_type().is_symlink() {
                2
            } else if md.is_dir() {
                3
            } else {
                return Err(());
            };
            Ok(Some((kind, FileStamp::from_meta(&md))))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// FNV-1a 64-bit hasher for deterministic, allocation-free fingerprint mixing.
struct Hasher64(u64);

impl Hasher64 {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.write(&v.to_le_bytes());
    }

    fn write_i64(&mut self, v: i64) {
        self.write(&v.to_le_bytes());
    }

    fn write_stamp(&mut self, s: Option<FileStamp>) {
        match s {
            None => self.write(&[0]),
            Some(st) => {
                self.write(&[1]);
                self.write_u64(st.dev);
                self.write_u64(st.ino);
                self.write_u64(st.size);
                self.write_i64(st.mtime);
                self.write_i64(st.mtime_nsec);
                self.write_i64(st.ctime);
                self.write_i64(st.ctime_nsec);
            }
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

/// Walk a loose refs subtree (`refs/remotes` or `refs/heads`), mixing sorted relative paths, stats,
/// and short loose-ref content bytes (<= 256 bytes, i.e. standard 41-byte OID/symref files) into `h`.
/// Deterministically invariant to wall-clock `now_s` while still catching same-tick in-place edits.
/// Returns `Err(())` on symlinks, I/O errors, or trees past `MAX_LOOSE_REF_WALK` (safe git fallback).
fn hash_refs_subtree(root: &Path, h: &mut Hasher64) -> Result<(), ()> {
    const LOOSE_REF_CONTENT_CAP: u64 = 256;
    let Some(root_st) = dir_stamp(root)? else {
        h.write(&[0]);
        return Ok(());
    };
    h.write(&[1]);
    h.write_stamp(Some(root_st));
    let mut stack = vec![(root.to_path_buf(), String::new())];
    let mut visited = 0usize;
    let mut rows: Vec<(String, u8, FileStamp, Option<Vec<u8>>)> = Vec::new();
    while let Some((dir, prefix)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => return Err(()),
        };
        for entry in rd {
            visited += 1;
            if visited > MAX_LOOSE_REF_WALK {
                return Err(());
            }
            let entry = entry.map_err(|_| ())?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let rel = if prefix.is_empty() {
                name_str.into_owned()
            } else {
                format!("{prefix}/{name_str}")
            };
            let path = entry.path();
            let md = fs::symlink_metadata(&path).map_err(|_| ())?;
            if md.file_type().is_symlink() {
                return Err(());
            }
            let st = FileStamp::from_meta(&md);
            if md.is_dir() {
                rows.push((rel.clone(), 2, st, None));
                stack.push((path, rel));
            } else if md.is_file() {
                let body = if st.size <= LOOSE_REF_CONTENT_CAP {
                    match read_no_follow(&path, LOOSE_REF_CONTENT_CAP, false) {
                        Ok((b, _)) => Some(b),
                        Err(_) => return Err(()),
                    }
                } else {
                    None
                };
                rows.push((rel, 1, st, body));
            } else {
                return Err(());
            }
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, kind, st, body) in rows {
        h.write(&[kind]);
        h.write(rel.as_bytes());
        h.write(&[0]);
        h.write_stamp(Some(st));
        if let Some(b) = body {
            h.write(&[9]);
            h.write(&b);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct ObjectsFp {
    pack_dir: Option<FileStamp>,
    config: Option<FileStamp>,
}

pub(super) struct RepoFingerprint {
    pub objects_fp: Option<ObjectsFp>,
    pub remotes_fp: Option<u64>,
}

/// Compute repository fingerprints (`objects_fp` and `remotes_fp`) without spawning git.
/// Returns `None` fields whenever the repo uses reftables, symlinks, alternates, or unreadable metadata.
pub(super) fn repo_fingerprint(
    common: &Path,
    trunk: &str,
    trunk_oid: Option<&str>,
    file_cap: usize,
) -> RepoFingerprint {
    if common.join("reftable").is_dir() {
        return RepoFingerprint { objects_fp: None, remotes_fp: None };
    }
    let Ok(config) = file_stamp(&common.join("config")) else {
        return RepoFingerprint { objects_fp: None, remotes_fp: None };
    };
    let Ok(pack_dir) = dir_stamp(&common.join("objects/pack")) else {
        return RepoFingerprint { objects_fp: None, remotes_fp: None };
    };
    let Ok(alternates) = file_stamp(&common.join("objects/info/alternates")) else {
        return RepoFingerprint { objects_fp: None, remotes_fp: None };
    };
    let objects_fp = alternates.is_none().then_some(ObjectsFp { pack_dir, config });
    let remotes_fp = (|| -> Result<u64, ()> {
        let packed = file_stamp(&common.join("packed-refs"))?;
        let mut h = Hasher64::new();
        h.write(trunk.as_bytes());
        h.write(&[0]);
        if let Some(oid) = trunk_oid {
            h.write(oid.as_bytes());
        }
        h.write(&[0]);
        h.write_stamp(config);
        h.write_stamp(pack_dir);
        h.write_stamp(alternates);
        h.write_stamp(packed);
        if let Some(st) = packed {
            let cap = (file_cap as u64).min(SMALL_META_CAP);
            if st.size <= cap {
                let (bytes, _) = read_no_follow(&common.join("packed-refs"), cap, false).map_err(|_| ())?;
                h.write(&sha256(&[&bytes]));
            }
        }
        hash_refs_subtree(&common.join("refs/remotes"), &mut h)?;
        // If trunk is a local branch (no remote), include its loose ref file too.
        if trunk.starts_with("refs/heads/") {
            let tpath = common.join(trunk);
            let tst = file_stamp(&tpath)?;
            h.write_stamp(tst);
            if let Some(st) = tst {
                if st.size <= 256 {
                    let (bytes, _) = read_no_follow(&tpath, 256, false).map_err(|_| ())?;
                    h.write(&bytes);
                }
            }
        }
        Ok(h.finish())
    })()
    .ok();
    RepoFingerprint { objects_fp, remotes_fp }
}

/// Extend `remotes_fp` with `refs/heads/**` when an abandoned-room check needs `--branches`.
pub(super) fn branches_fingerprint(common: &Path, remotes_fp: u64) -> Option<u64> {
    let mut h = Hasher64::new();
    h.write_u64(remotes_fp);
    hash_refs_subtree(&common.join("refs/heads"), &mut h).ok()?;
    Some(h.finish())
}

// ---------------------------------------------------------------------------
// Zero-spawn metadata helpers (trunk, HEAD, config fast checks)
// ---------------------------------------------------------------------------

/// Resolve `trunk_of` without spawning git on standard `files`-backend repositories.
/// Returns `Some(trunk_opt)` when answered conclusively in-process, or `None` to fall back to git.
pub(super) fn trunk_of_no_spawn(repo: &Path, common: &Path) -> Option<Option<String>> {
    if common.join("reftable").is_dir() {
        return None;
    }
    // Packed-refs must be absent or readable within our cap so an absence answer is conclusive.
    let packed_path = common.join("packed-refs");
    match fs::symlink_metadata(&packed_path) {
        Ok(md) if md.is_file() && md.size() <= PACKED_REFS_FAST_CAP => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => return None,
    }
    // 1. `git symbolic-ref --quiet refs/remotes/origin/HEAD`
    let origin_head = common.join("refs/remotes/origin/HEAD");
    match read_no_follow(&origin_head, SMALL_META_CAP, false) {
        Ok((bytes, _)) => {
            let text = std::str::from_utf8(&bytes).ok()?;
            let first = text.lines().next().unwrap_or("").trim();
            if let Some(target) = first.strip_prefix("ref:") {
                let t = target.trim();
                if !t.is_empty() {
                    return Some(Some(t.to_owned()));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    // 2. Fallback candidate refs in exact `trunk_of` order.
    for name in [
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
        "refs/heads/main",
        "refs/heads/master",
    ] {
        if resolve_ref_sha_no_spawn(repo, name).is_some() {
            return Some(Some(name.to_owned()));
        }
    }
    Some(None)
}

pub(super) enum HeadRead {
    Oid(String),
    Unborn,
    Fallback,
}

/// Resolve a room's `HEAD` commit OID without spawning git when safe (`files`-backend, regular files).
pub(super) fn resolve_head_no_spawn(room: &Path, admin_dir: &Path, room_common: &Path) -> HeadRead {
    if room_common.join("reftable").is_dir() {
        return HeadRead::Fallback;
    }
    if let Some(oid) = resolve_ref_sha_no_spawn(room, "HEAD") {
        return HeadRead::Oid(oid);
    }
    // Distinguish a genuinely unborn branch from an unreadable/complex ref so unborn rooms need 0 git calls.
    let head_bytes = match read_no_follow(&admin_dir.join("HEAD"), SMALL_META_CAP, false) {
        Ok((b, _)) => b,
        Err(_) => return HeadRead::Fallback,
    };
    let Ok(head_text) = std::str::from_utf8(&head_bytes) else {
        return HeadRead::Fallback;
    };
    let Some(target) = head_text.trim().strip_prefix("ref:") else {
        return HeadRead::Fallback;
    };
    let target = target.trim();
    if !target.starts_with("refs/") || !crate::gitfiles::refname_ok(target.as_bytes()) {
        return HeadRead::Fallback;
    }
    if !matches!(fs::symlink_metadata(room_common.join(target)), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return HeadRead::Fallback;
    }
    if !matches!(fs::symlink_metadata(admin_dir.join(target)), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return HeadRead::Fallback;
    }
    match lookup_packed_ref_status(room_common, target) {
        PackedRefStatus::Missing | PackedRefStatus::Absent => HeadRead::Unborn,
        PackedRefStatus::Resolved(_) | PackedRefStatus::PresentInvalid | PackedRefStatus::Unreadable => {
            HeadRead::Fallback
        }
    }
}

/// Fast in-process scan of `<common>/config` for two local-config checks:
/// - `refstorage_ok`: `Some(true)` when `<common>/config` is a regular file with no includes and no
///   `refstorage` mention (so `extensions.refstorage` is guaranteed absent).
/// - `no_partial_clone`: `Some(true)` when `<common>/config` has no includes and no `partialclone`
///   or `promisor` mention (so `storage_problem`'s `git config` regex is guaranteed empty).
///
/// Returns `None` on any mention, include, symlink, or oversized file so live `git config` answers.
pub(super) fn config_fast_checks(common: &Path) -> (Option<bool>, Option<bool>) {
    let bytes = match read_no_follow(&common.join("config"), CONFIG_FAST_CAP, false) {
        Ok((b, _)) => b,
        Err(_) => return (None, None),
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return (None, None);
    };
    let lower = text.to_ascii_lowercase();
    if lower.contains("include") {
        return (None, None);
    }
    let refstorage_ok = (!lower.contains("refstorage")).then_some(true);
    let no_partial = (!lower.contains("partialclone") && !lower.contains("promisor")).then_some(true);
    (refstorage_ok, no_partial)
}

// ---------------------------------------------------------------------------
// Bounded global in-process O(change) cache
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum PackedRefsDep {
    Unused,
    Absent,
    Present(FileStamp),
}

struct CommitEntry {
    seq: u64,
    objects_fp: ObjectsFp,
    is_loose: bool,
}

struct DirtyWitness {
    seq: u64,
    admin_head: Option<FileStamp>,
    head_ref: Option<(PathBuf, Option<FileStamp>)>,
    admin_index: Option<FileStamp>,
    common_packed_refs: PackedRefsDep,
    common_config: Option<FileStamp>,
    common_exclude: Option<FileStamp>,
    gitignores: Vec<(PathBuf, Option<FileStamp>)>,
    witness_path: PathBuf,
    witness_stamp: Option<(u8, FileStamp)>,
    fresh_digest: Option<[u8; 32]>,
    approx_bytes: usize,
}

#[derive(Default)]
struct WorkGcCache {
    seq: u64,
    approx_bytes: usize,
    dirty_seq: u64,
    saved_by_root: HashMap<PathBuf, u64>,
    loaded_paths: HashSet<PathBuf>,
    is_commit: HashMap<(PathBuf, String), CommitEntry>,
    on_trunk: HashMap<(PathBuf, String, String), (u64, bool)>,
    remotes_held: HashMap<(PathBuf, u64, String), (u64, bool)>,
    branches_held: HashMap<(PathBuf, u64, String), (u64, bool)>,
    dirty: HashMap<PathBuf, DirtyWitness>,
}

#[derive(Serialize, Deserialize)]
struct CommitRow {
    common: String,
    oid: String,
    seq: u64,
    objects_fp: ObjectsFp,
    is_loose: bool,
}

#[derive(Serialize, Deserialize)]
struct OnTrunkRow {
    common: String,
    trunk_oid: String,
    oid: String,
    seq: u64,
    val: bool,
}

#[derive(Serialize, Deserialize)]
struct HeldRow {
    common: String,
    fp: u64,
    oid: String,
    seq: u64,
    val: bool,
}

#[derive(Serialize, Deserialize)]
struct DirtyRow {
    room: String,
    seq: u64,
    admin_head: Option<FileStamp>,
    head_ref: Option<(String, Option<FileStamp>)>,
    admin_index: Option<FileStamp>,
    common_packed_refs: PackedRefsDep,
    common_config: Option<FileStamp>,
    common_exclude: Option<FileStamp>,
    gitignores: Vec<(String, Option<FileStamp>)>,
    witness_path: String,
    witness_stamp: Option<(u8, FileStamp)>,
    fresh_digest: Option<[u8; 32]>,
}

#[derive(Serialize, Deserialize)]
struct WorkGcCacheDisk {
    version: u32,
    seq: u64,
    #[serde(default)]
    is_commit: Vec<CommitRow>,
    #[serde(default)]
    on_trunk: Vec<OnTrunkRow>,
    #[serde(default)]
    remotes_held: Vec<HeldRow>,
    #[serde(default)]
    branches_held: Vec<HeldRow>,
    #[serde(default)]
    dirty: Vec<DirtyRow>,
}

static CACHE: LazyLock<Mutex<WorkGcCache>> = LazyLock::new(|| Mutex::new(WorkGcCache::default()));

impl WorkGcCache {
    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn mark_dirty(&mut self) {
        self.dirty_seq = self.dirty_seq.wrapping_add(1).max(1);
    }

    fn total_entries(&self) -> usize {
        self.is_commit.len()
            + self.on_trunk.len()
            + self.remotes_held.len()
            + self.branches_held.len()
            + self.dirty.len()
    }

    fn enforce_budget(&mut self, kept_bytes: usize) {
        let entry_cap = (kept_bytes / 128).clamp(256, 65_536);
        if self.approx_bytes <= kept_bytes && self.total_entries() <= entry_cap {
            return;
        }
        // Evict the oldest half across all maps by sequence number.
        let mut seqs: Vec<u64> = Vec::with_capacity(self.total_entries());
        seqs.extend(self.is_commit.values().map(|e| e.seq));
        seqs.extend(self.on_trunk.values().map(|(s, _)| *s));
        seqs.extend(self.remotes_held.values().map(|(s, _)| *s));
        seqs.extend(self.branches_held.values().map(|(s, _)| *s));
        seqs.extend(self.dirty.values().map(|e| e.seq));
        if seqs.is_empty() {
            return;
        }
        seqs.sort_unstable();
        let cutoff = seqs[seqs.len() / 2];
        self.is_commit.retain(|_, e| e.seq > cutoff);
        self.on_trunk.retain(|_, (s, _)| *s > cutoff);
        self.remotes_held.retain(|_, (s, _)| *s > cutoff);
        self.branches_held.retain(|_, (s, _)| *s > cutoff);
        self.dirty.retain(|_, e| e.seq > cutoff);
        self.recompute_bytes();
        self.mark_dirty();
    }

    fn recompute_bytes(&mut self) {
        let mut total = 0usize;
        for (p, o) in self.is_commit.keys() {
            total += p.as_os_str().len() + o.len() + 64;
        }
        for (p, t, o) in self.on_trunk.keys() {
            total += p.as_os_str().len() + t.len() + o.len() + 48;
        }
        for (p, _, o) in self.remotes_held.keys() {
            total += p.as_os_str().len() + o.len() + 48;
        }
        for (p, _, o) in self.branches_held.keys() {
            total += p.as_os_str().len() + o.len() + 48;
        }
        for e in self.dirty.values() {
            total += e.approx_bytes;
        }
        self.approx_bytes = total;
    }

    fn to_disk(&self) -> WorkGcCacheDisk {
        let mut is_commit = Vec::with_capacity(self.is_commit.len());
        for ((p, oid), e) in &self.is_commit {
            if let Some(common) = p.to_str() {
                is_commit.push(CommitRow {
                    common: common.to_owned(),
                    oid: oid.clone(),
                    seq: e.seq,
                    objects_fp: e.objects_fp,
                    is_loose: e.is_loose,
                });
            }
        }
        let mut on_trunk = Vec::with_capacity(self.on_trunk.len());
        for ((p, trunk_oid, oid), (seq, val)) in &self.on_trunk {
            if let Some(common) = p.to_str() {
                on_trunk.push(OnTrunkRow {
                    common: common.to_owned(),
                    trunk_oid: trunk_oid.clone(),
                    oid: oid.clone(),
                    seq: *seq,
                    val: *val,
                });
            }
        }
        let mut remotes_held = Vec::with_capacity(self.remotes_held.len());
        for ((p, fp, oid), (seq, val)) in &self.remotes_held {
            if let Some(common) = p.to_str() {
                remotes_held.push(HeldRow {
                    common: common.to_owned(),
                    fp: *fp,
                    oid: oid.clone(),
                    seq: *seq,
                    val: *val,
                });
            }
        }
        let mut branches_held = Vec::with_capacity(self.branches_held.len());
        for ((p, fp, oid), (seq, val)) in &self.branches_held {
            if let Some(common) = p.to_str() {
                branches_held.push(HeldRow {
                    common: common.to_owned(),
                    fp: *fp,
                    oid: oid.clone(),
                    seq: *seq,
                    val: *val,
                });
            }
        }
        let mut dirty = Vec::with_capacity(self.dirty.len());
        for (room_p, w) in &self.dirty {
            let Some(room) = room_p.to_str() else { continue };
            let Some(witness_path) = w.witness_path.to_str() else { continue };
            let head_ref = match &w.head_ref {
                None => None,
                Some((p, st)) => match p.to_str() {
                    Some(s) => Some((s.to_owned(), *st)),
                    None => continue,
                },
            };
            let mut gitignores = Vec::with_capacity(w.gitignores.len());
            let mut gi_ok = true;
            for (gp, gst) in &w.gitignores {
                match gp.to_str() {
                    Some(s) => gitignores.push((s.to_owned(), *gst)),
                    None => {
                        gi_ok = false;
                        break;
                    }
                }
            }
            if !gi_ok {
                continue;
            }
            dirty.push(DirtyRow {
                room: room.to_owned(),
                seq: w.seq,
                admin_head: w.admin_head,
                head_ref,
                admin_index: w.admin_index,
                common_packed_refs: w.common_packed_refs,
                common_config: w.common_config,
                common_exclude: w.common_exclude,
                gitignores,
                witness_path: witness_path.to_owned(),
                witness_stamp: w.witness_stamp,
                fresh_digest: w.fresh_digest,
            });
        }
        WorkGcCacheDisk {
            version: CACHE_DISK_VERSION,
            seq: self.seq,
            is_commit,
            on_trunk,
            remotes_held,
            branches_held,
            dirty,
        }
    }

    fn merge_disk(&mut self, disk: WorkGcCacheDisk, kept_bytes: usize) {
        if disk.version != CACHE_DISK_VERSION {
            return;
        }
        self.seq = self.seq.max(disk.seq);
        for row in disk.is_commit {
            if row.oid.len() < 40 {
                continue;
            }
            self.is_commit.entry((PathBuf::from(row.common), row.oid)).or_insert(CommitEntry {
                seq: row.seq,
                objects_fp: row.objects_fp,
                is_loose: row.is_loose,
            });
        }
        for row in disk.on_trunk {
            self.on_trunk
                .entry((PathBuf::from(row.common), row.trunk_oid, row.oid))
                .or_insert((row.seq, row.val));
        }
        for row in disk.remotes_held {
            self.remotes_held
                .entry((PathBuf::from(row.common), row.fp, row.oid))
                .or_insert((row.seq, row.val));
        }
        for row in disk.branches_held {
            self.branches_held
                .entry((PathBuf::from(row.common), row.fp, row.oid))
                .or_insert((row.seq, row.val));
        }
        for row in disk.dirty {
            let witness_path = PathBuf::from(row.witness_path);
            let head_ref = row.head_ref.map(|(p, st)| (PathBuf::from(p), st));
            let gitignores: Vec<(PathBuf, Option<FileStamp>)> =
                row.gitignores.into_iter().map(|(p, st)| (PathBuf::from(p), st)).collect();
            let approx_bytes = 256
                + witness_path.as_os_str().len()
                + head_ref.as_ref().map_or(0, |(p, _)| p.as_os_str().len())
                + gitignores.iter().map(|(p, _)| p.as_os_str().len() + 64).sum::<usize>();
            self.dirty.entry(PathBuf::from(row.room)).or_insert(DirtyWitness {
                seq: row.seq,
                admin_head: row.admin_head,
                head_ref,
                admin_index: row.admin_index,
                common_packed_refs: row.common_packed_refs,
                common_config: row.common_config,
                common_exclude: row.common_exclude,
                gitignores,
                witness_path,
                witness_stamp: row.witness_stamp,
                fresh_digest: row.fresh_digest,
                approx_bytes,
            });
        }
        self.recompute_bytes();
        let prev_dirty = self.dirty_seq;
        self.enforce_budget(kept_bytes);
        if prev_dirty == 0 {
            self.dirty_seq = 0;
        }
    }
}

fn cache_state_dir(state_root: &Path) -> PathBuf {
    state_root.join(".state")
}

/// Load persisted `WorkGcCache` from `<state_root>/.state/workgc-cache.json` once on cold start.
/// Fail-closed: ignores missing, symlinked, non-regular, oversized, or corrupt files.
pub(super) fn load_disk_cache(state_root: &Path, kept_bytes: usize) {
    if kept_bytes == 0 {
        return;
    }
    let canon_root = fs::canonicalize(state_root).unwrap_or_else(|_| state_root.to_path_buf());
    {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.loaded_paths.contains(&canon_root) {
            return;
        }
    }
    let state_dir = cache_state_dir(state_root);
    let loaded = match fs::symlink_metadata(&state_dir) {
        Ok(md) if md.is_dir() => {
            let path = state_dir.join(CACHE_FILE_NAME);
            let cap = (kept_bytes as u64).saturating_mul(4).clamp(1 << 20, CACHE_DISK_READ_MAX);
            match read_no_follow(&path, cap, false) {
                Ok((bytes, _)) => serde_json::from_slice::<WorkGcCacheDisk>(&bytes).ok(),
                Err(_) => None,
            }
        }
        _ => None,
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.loaded_paths.len() >= 64 {
        cache.loaded_paths.clear();
    }
    cache.loaded_paths.insert(canon_root);
    if let Some(disk) = loaded {
        cache.merge_disk(disk, kept_bytes);
    }
}

/// Persist `WorkGcCache` atomically to `<state_root>/.state/workgc-cache.json` once at pass end if mutated.
pub(super) fn save_disk_cache(state_root: &Path, kept_bytes: usize) {
    if kept_bytes == 0 {
        return;
    }
    let canon_root = fs::canonicalize(state_root).unwrap_or_else(|_| state_root.to_path_buf());
    let snapshot = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.dirty_seq == 0 || cache.saved_by_root.get(&canon_root) == Some(&cache.dirty_seq) {
            return;
        }
        cache.enforce_budget(kept_bytes);
        if cache.saved_by_root.len() >= 64 {
            cache.saved_by_root.clear();
        }
        let seq = cache.dirty_seq;
        cache.saved_by_root.insert(canon_root, seq);
        cache.to_disk()
    };
    let state_dir = cache_state_dir(state_root);
    if create_private_dirs(&state_dir).is_err() {
        return;
    }
    if !fs::symlink_metadata(&state_dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(&snapshot) else {
        return;
    };
    let _ = replace_atomic(&state_dir.join(CACHE_FILE_NAME), &bytes, ReplaceOptions { mode: 0o600 });
}

#[cfg(test)]
static TEST_CACHE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[cfg(test)]
pub(super) fn lock_cache_for_test() -> std::sync::MutexGuard<'static, ()> {
    TEST_CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(super) fn evict_root_for_test(root: &Path) {
    let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let matches = |p: &Path| p.starts_with(root) || p.starts_with(&canon);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.loaded_paths.retain(|p| !matches(p));
    cache.saved_by_root.retain(|p, _| !matches(p));
    cache.is_commit.retain(|(p, _), _| !matches(p));
    cache.on_trunk.retain(|(p, _, _), _| !matches(p));
    cache.remotes_held.retain(|(p, _, _), _| !matches(p));
    cache.branches_held.retain(|(p, _, _), _| !matches(p));
    cache.dirty.retain(|p, _| !matches(p));
    cache.recompute_bytes();
}

pub(super) fn cached_is_commit(
    common: &Path,
    objects_fp: Option<ObjectsFp>,
    oid: &str,
    kept_bytes: usize,
) -> bool {
    if kept_bytes == 0 {
        return false;
    }
    let Some(fp) = objects_fp else { return false };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let key = (common.to_path_buf(), oid.to_owned());
    let Some(entry) = cache.is_commit.get(&key) else {
        return false;
    };
    if entry.objects_fp != fp {
        cache.is_commit.remove(&key);
        cache.mark_dirty();
        return false;
    }
    let is_loose = entry.is_loose;
    if is_loose {
        let loose = common.join("objects").join(&oid[..2]).join(&oid[2..]);
        if !fs::symlink_metadata(&loose).is_ok_and(|m| m.is_file()) {
            cache.is_commit.remove(&key);
            cache.mark_dirty();
            return false;
        }
    }
    let seq = cache.next_seq();
    if let Some(entry) = cache.is_commit.get_mut(&key) {
        entry.seq = seq;
    }
    true
}

pub(super) fn record_is_commits(
    common: &Path,
    objects_fp: Option<ObjectsFp>,
    oids: &[String],
    kept_bytes: usize,
) {
    if kept_bytes == 0 || oids.is_empty() {
        return;
    }
    let Some(fp) = objects_fp else { return };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    for oid in oids {
        if oid.len() < 40 {
            continue;
        }
        let loose = common.join("objects").join(&oid[..2]).join(&oid[2..]);
        let is_loose = fs::symlink_metadata(&loose).is_ok_and(|m| m.is_file());
        let seq = cache.next_seq();
        let key = (common.to_path_buf(), oid.clone());
        let added = key.0.as_os_str().len() + key.1.len() + 64;
        if cache.is_commit.insert(key, CommitEntry { seq, objects_fp: fp, is_loose }).is_none() {
            cache.approx_bytes += added;
        }
        cache.mark_dirty();
    }
    cache.enforce_budget(kept_bytes);
}

pub(super) fn cached_on_trunk(
    common: &Path,
    trunk_oid: &str,
    oid: &str,
    kept_bytes: usize,
) -> Option<bool> {
    if oid == trunk_oid {
        return Some(true);
    }
    if kept_bytes == 0 {
        return None;
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let key = (common.to_path_buf(), trunk_oid.to_owned(), oid.to_owned());
    let val = cache.on_trunk.get(&key).map(|(_, b)| *b)?;
    let seq = cache.next_seq();
    if let Some(e) = cache.on_trunk.get_mut(&key) {
        e.0 = seq;
    }
    Some(val)
}

pub(super) fn record_on_trunk(
    common: &Path,
    trunk_oid: &str,
    results: &[(String, bool)],
    kept_bytes: usize,
) {
    if kept_bytes == 0 || results.is_empty() {
        return;
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    for (oid, val) in results {
        let seq = cache.next_seq();
        let key = (common.to_path_buf(), trunk_oid.to_owned(), oid.clone());
        let added = key.0.as_os_str().len() + key.1.len() + key.2.len() + 48;
        if cache.on_trunk.insert(key, (seq, *val)).is_none() {
            cache.approx_bytes += added;
        }
        cache.mark_dirty();
    }
    cache.enforce_budget(kept_bytes);
}

pub(super) fn cached_remotes_held(
    common: &Path,
    remotes_fp: Option<u64>,
    oid: &str,
    kept_bytes: usize,
) -> Option<bool> {
    if kept_bytes == 0 {
        return None;
    }
    let fp = remotes_fp?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let key = (common.to_path_buf(), fp, oid.to_owned());
    let val = cache.remotes_held.get(&key).map(|(_, b)| *b)?;
    let seq = cache.next_seq();
    if let Some(e) = cache.remotes_held.get_mut(&key) {
        e.0 = seq;
    }
    Some(val)
}

pub(super) fn record_remotes_held(
    common: &Path,
    remotes_fp: Option<u64>,
    results: &[(String, bool)],
    kept_bytes: usize,
) {
    if kept_bytes == 0 || results.is_empty() {
        return;
    }
    let Some(fp) = remotes_fp else { return };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    for (oid, val) in results {
        let seq = cache.next_seq();
        let key = (common.to_path_buf(), fp, oid.clone());
        let added = key.0.as_os_str().len() + key.2.len() + 48;
        if cache.remotes_held.insert(key, (seq, *val)).is_none() {
            cache.approx_bytes += added;
        }
        cache.mark_dirty();
    }
    cache.enforce_budget(kept_bytes);
}

pub(super) fn cached_branches_held(
    common: &Path,
    branches_fp: Option<u64>,
    oid: &str,
    kept_bytes: usize,
) -> Option<bool> {
    if kept_bytes == 0 {
        return None;
    }
    let fp = branches_fp?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let key = (common.to_path_buf(), fp, oid.to_owned());
    let val = cache.branches_held.get(&key).map(|(_, b)| *b)?;
    let seq = cache.next_seq();
    if let Some(e) = cache.branches_held.get_mut(&key) {
        e.0 = seq;
    }
    Some(val)
}

pub(super) fn record_branches_held(
    common: &Path,
    branches_fp: Option<u64>,
    results: &[(String, bool)],
    kept_bytes: usize,
) {
    if kept_bytes == 0 || results.is_empty() {
        return;
    }
    let Some(fp) = branches_fp else { return };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    for (oid, val) in results {
        let seq = cache.next_seq();
        let key = (common.to_path_buf(), fp, oid.clone());
        let added = key.0.as_os_str().len() + key.2.len() + 48;
        if cache.branches_held.insert(key, (seq, *val)).is_none() {
            cache.approx_bytes += added;
        }
        cache.mark_dirty();
    }
    cache.enforce_budget(kept_bytes);
}

// ---------------------------------------------------------------------------
// Dirty-witness cache (caches ONLY DIRTY -> KEEP, never CLEAN -> COLLECT)
// ---------------------------------------------------------------------------

fn head_loose_ref(admin_dir: &Path, common: &Path) -> Result<Option<(PathBuf, Option<FileStamp>)>, ()> {
    let bytes = match read_no_follow(&admin_dir.join("HEAD"), SMALL_META_CAP, false) {
        Ok((b, _)) => b,
        Err(_) => return Err(()),
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| ())?;
    let Some(target) = text.trim().strip_prefix("ref:") else {
        return Ok(None);
    };
    let target = target.trim();
    if !target.starts_with("refs/") || !crate::gitfiles::refname_ok(target.as_bytes()) {
        return Err(());
    }
    let path = common.join(target);
    let st = file_stamp(&path)?;
    Ok(Some((path, st)))
}

fn find_untracked_leaf(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    let mut checked = 0usize;
    while let Some((cur, depth)) = stack.pop() {
        if depth > 4 || checked > 64 {
            return None;
        }
        let Ok(rd) = fs::read_dir(&cur) else { continue };
        for entry in rd.flatten() {
            checked += 1;
            if checked > 64 {
                return None;
            }
            let p = entry.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            let Ok(md) = fs::symlink_metadata(&p) else { continue };
            if md.is_file() || md.file_type().is_symlink() {
                return Some(p);
            }
            if md.is_dir() && depth < 4 {
                stack.push((p, depth + 1));
            }
        }
    }
    None
}

fn collect_gitignores(room: &Path, witness: &Path) -> Result<Vec<(PathBuf, Option<FileStamp>)>, ()> {
    let mut out = Vec::new();
    let mut cur = witness.parent();
    while let Some(dir) = cur {
        if !dir.starts_with(room) {
            break;
        }
        let gi = dir.join(".gitignore");
        out.push((gi.clone(), file_stamp(&gi)?));
        if dir == room {
            break;
        }
        cur = dir.parent();
    }
    Ok(out)
}

/// True iff `room` has a cached dirty witness whose stats and ignore/index/HEAD dependencies are
/// 100% unchanged since live `git status --porcelain` proved it dirty.
pub(super) fn is_dirty_cached(
    room: &Path,
    admin_dir: &Path,
    common: &Path,
    kept_bytes: usize,
) -> bool {
    if kept_bytes == 0 || room.join(".gitmodules").exists() || common.join("reftable").is_dir() {
        return false;
    }
    let key = fs::canonicalize(room).unwrap_or_else(|_| room.to_path_buf());
    let valid = {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = cache.dirty.get(&key) else {
            return false;
        };
        let ok = (|| -> Result<bool, ()> {
            if file_stamp(&admin_dir.join("HEAD"))? != w.admin_head {
                return Ok(false);
            }
            if file_stamp(&admin_dir.join("index"))? != w.admin_index {
                return Ok(false);
            }
            match w.common_packed_refs {
                PackedRefsDep::Unused => {}
                PackedRefsDep::Absent => {
                    if file_stamp(&common.join("packed-refs"))?.is_some() {
                        return Ok(false);
                    }
                }
                PackedRefsDep::Present(expected) => {
                    if file_stamp(&common.join("packed-refs"))? != Some(expected) {
                        return Ok(false);
                    }
                }
            }
            if file_stamp(&common.join("config"))? != w.common_config {
                return Ok(false);
            }
            if file_stamp(&common.join("info/exclude"))? != w.common_exclude {
                return Ok(false);
            }
            if let Some((ref rpath, ref rst)) = w.head_ref {
                if file_stamp(rpath)? != *rst {
                    return Ok(false);
                }
            }
            for (gi_path, gi_st) in &w.gitignores {
                if file_stamp(gi_path)? != *gi_st {
                    return Ok(false);
                }
            }
            if path_stamp(&w.witness_path)? != w.witness_stamp {
                return Ok(false);
            }
            if let Some(expected) = w.fresh_digest {
                let (bytes, _) = read_no_follow(&w.witness_path, SMALL_META_CAP, false).map_err(|_| ())?;
                if sha256(&[&bytes]) != expected {
                    return Ok(false);
                }
            }
            Ok(true)
        })();
        matches!(ok, Ok(true))
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if valid {
        let seq = cache.next_seq();
        if let Some(w) = cache.dirty.get_mut(&key) {
            w.seq = seq;
        }
        true
    } else {
        if let Some(old) = cache.dirty.remove(&key) {
            cache.approx_bytes = cache.approx_bytes.saturating_sub(old.approx_bytes);
            cache.mark_dirty();
        }
        false
    }
}

pub(super) fn evict_dirty(room: &Path) {
    let key = fs::canonicalize(room).unwrap_or_else(|_| room.to_path_buf());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = cache.dirty.remove(&key) {
        cache.approx_bytes = cache.approx_bytes.saturating_sub(old.approx_bytes);
        cache.mark_dirty();
    }
}

/// Record a concrete dirty witness from live `git status --porcelain` output.
/// Declines caching for submodules, quoted/rename porcelain paths, reftable repos, or unreadable stats.
pub(super) fn record_dirty(
    room: &Path,
    admin_dir: &Path,
    common: &Path,
    porcelain_out: &str,
    now_s: i64,
    kept_bytes: usize,
) {
    if kept_bytes == 0 || room.join(".gitmodules").exists() || common.join("reftable").is_dir() {
        return;
    }
    let Some(first_line) = porcelain_out.lines().find(|l| !l.trim().is_empty()) else {
        return;
    };
    if first_line.len() < 4 || first_line.as_bytes()[2] != b' ' {
        return;
    }
    let xy = &first_line[..2];
    let rel = &first_line[3..];
    if rel.is_empty()
        || rel.starts_with('"')
        || rel.starts_with('/')
        || rel.contains(" -> ")
        || rel.contains('\0')
        || Path::new(rel)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return;
    }
    let witness_path = if xy == "??" && rel.ends_with('/') {
        match find_untracked_leaf(&room.join(rel)) {
            Some(p) => p,
            None => return,
        }
    } else {
        room.join(rel)
    };
    let built = (|| -> Result<DirtyWitness, ()> {
        let admin_head = file_stamp(&admin_dir.join("HEAD"))?;
        let head_ref = head_loose_ref(admin_dir, common)?;
        let admin_index = file_stamp(&admin_dir.join("index"))?;
        let common_packed_refs = if matches!(head_ref, Some((_, None))) {
            match file_stamp(&common.join("packed-refs"))? {
                Some(st) => PackedRefsDep::Present(st),
                None => PackedRefsDep::Absent,
            }
        } else {
            PackedRefsDep::Unused
        };
        let common_config = file_stamp(&common.join("config"))?;
        let common_exclude = file_stamp(&common.join("info/exclude"))?;
        let gitignores = if xy == "??" {
            collect_gitignores(room, &witness_path)?
        } else {
            Vec::new()
        };
        let witness_stamp = path_stamp(&witness_path)?;
        let fresh_digest = match witness_stamp {
            Some((1, st))
                if (now_s.saturating_sub(st.mtime)).abs() <= FRESH_WINDOW_S
                    || (now_s.saturating_sub(st.ctime)).abs() <= FRESH_WINDOW_S =>
            {
                if st.size > SMALL_META_CAP {
                    return Err(());
                }
                let (bytes, _) = read_no_follow(&witness_path, SMALL_META_CAP, false).map_err(|_| ())?;
                Some(sha256(&[&bytes]))
            }
            Some((2 | 3, st))
                if (now_s.saturating_sub(st.mtime)).abs() <= FRESH_WINDOW_S
                    || (now_s.saturating_sub(st.ctime)).abs() <= FRESH_WINDOW_S =>
            {
                return Err(());
            }
            _ => None,
        };
        let approx_bytes = 256
            + witness_path.as_os_str().len()
            + head_ref.as_ref().map_or(0, |(p, _)| p.as_os_str().len())
            + gitignores.iter().map(|(p, _)| p.as_os_str().len() + 64).sum::<usize>();
        Ok(DirtyWitness {
            seq: 0,
            admin_head,
            head_ref,
            admin_index,
            common_packed_refs,
            common_config,
            common_exclude,
            gitignores,
            witness_path,
            witness_stamp,
            fresh_digest,
            approx_bytes,
        })
    })();
    let Ok(mut witness) = built else { return };
    let key = fs::canonicalize(room).unwrap_or_else(|_| room.to_path_buf());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    witness.seq = cache.next_seq();
    let added = witness.approx_bytes;
    if let Some(old) = cache.dirty.insert(key, witness) {
        cache.approx_bytes = cache.approx_bytes.saturating_sub(old.approx_bytes);
    }
    cache.approx_bytes += added;
    cache.mark_dirty();
    cache.enforce_budget(kept_bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "current-workgc-cache-unit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn dirty_witness_ignores_packed_refs_for_loose_and_detached_head_but_invalidates_packed_head() {
        let _guard = lock_cache_for_test();
        let dir = scratch("dirty-packed-refs");
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        let common = repo.join(".git");

        // 1. Packed-branch dirty worktree.
        let wt_packed = dir.join("wt-packed");
        git(&repo, &["worktree", "add", "-q", wt_packed.to_str().unwrap(), "-b", "lane/packed"]);
        git(&repo, &["pack-refs", "--all"]);
        fs::write(wt_packed.join("dirty.txt"), "x\n").unwrap();
        let (admin_packed, _) = fleetd_infra::revlist_cache::gitdirs_no_spawn(&wt_packed).unwrap();

        // 2. Loose-branch dirty worktree (created after pack-refs so its ref stays loose).
        let wt_loose = dir.join("wt-loose");
        git(&repo, &["worktree", "add", "-q", wt_loose.to_str().unwrap(), "-b", "lane/loose"]);
        fs::write(wt_loose.join("dirty.txt"), "x\n").unwrap();
        let (admin_loose, _) = fleetd_infra::revlist_cache::gitdirs_no_spawn(&wt_loose).unwrap();

        // 3. Detached-HEAD dirty worktree.
        let wt_detached = dir.join("wt-detached");
        git(&repo, &["worktree", "add", "-q", "--detach", wt_detached.to_str().unwrap(), "HEAD"]);
        fs::write(wt_detached.join("dirty.txt"), "x\n").unwrap();
        let (admin_detached, _) = fleetd_infra::revlist_cache::gitdirs_no_spawn(&wt_detached).unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 60;
        let kept = 8 << 20;
        for (wt, admin) in [(&wt_packed, &admin_packed), (&wt_loose, &admin_loose), (&wt_detached, &admin_detached)] {
            record_dirty(wt, admin, &common, "?? dirty.txt\n", now, kept);
            assert!(is_dirty_cached(wt, admin, &common, kept), "precondition: {} cached", wt.display());
        }

        git(&repo, &["tag", "v-bump"]);
        git(&repo, &["pack-refs"]);
        assert!(common.join("refs/heads/lane/loose").is_file(), "lane/loose must remain a loose ref");

        assert!(
            is_dirty_cached(&wt_loose, &admin_loose, &common, kept),
            "loose-ref dirty worktree must stay warm across packed-refs rewrite"
        );
        assert!(
            is_dirty_cached(&wt_detached, &admin_detached, &common, kept),
            "detached-HEAD dirty worktree must stay warm across packed-refs rewrite"
        );
        assert!(
            !is_dirty_cached(&wt_packed, &admin_packed, &common, kept),
            "packed-ref dirty worktree must invalidate when packed-refs changes"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
