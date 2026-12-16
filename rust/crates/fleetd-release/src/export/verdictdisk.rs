//! Disk-persisted per-blob export verdicts: the `ScrubVerdictCache` and `NameCountsCache` answers
//! kept under the fleet global state dir so a new `fab release export` process never rescans a blob
//! an earlier process already judged.
//!
//! One small JSON file per entry, named by the SHA-256 of its full key, written by atomic rename
//! (`replace_unsynced`: a reader sees the old record or the new one whole, never a partial one; a
//! crash may drop the newest entries, which a cache may always do). The key digest folds in the
//! repo's canonical common dir, the blob OID (content), the path, the mode where the verdict has
//! one, and the complete policy digest — so a changed names list, a changed file, a changed
//! manifest/policy, or a different repository each MISS, exactly as the in-memory caches' keys do.
//!
//! FAIL-CLOSED: callers reach these functions only under the same gate the memory caches use —
//! both operator lists cleanly read and parsed and `export.verdict_cache_entries > 0` — so an
//! unreadable list can never be answered or stored from disk. A corrupt, oversized, or
//! key-mismatched file is a miss (and is evicted), never an error and never a verdict.
//!
//! Bounds mirror `export.verdict_cache_entries`: at most that many entries per kind and
//! [`VERDICT_CACHE_MAX_BYTES`] payload bytes per kind; `0` disables disk caching entirely (the
//! callers never consult it then). Eviction is oldest-write-first by file mtime — cheap, needs no
//! index file, and a wrongly evicted entry is only ever recomputed. The bound is per process
//! index: two processes writing disjoint keys at once can briefly hold up to twice it on disk,
//! which a cache may always do.

use super::blobcache::{push_len_prefixed, VERDICT_CACHE_MAX_BYTES, VERDICT_CACHE_MAX_ENTRIES};
use super::scrub::CachedScrubVerdict;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{create_private_dirs, open_no_follow, replace_unsynced, ReplaceOptions};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The program running now. The kernel keeps this handle on the file the process was started from, also after a release
/// replaced or deleted it: the path `current_exe` answers would then name the new program, or nothing.
#[cfg(target_os = "linux")]
fn running_program() -> Option<PathBuf> {
    Some(PathBuf::from("/proc/self/exe"))
}
#[cfg(not(target_os = "linux"))]
fn running_program() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// The program's identity, folded into every disk key: on disk a verdict outlives the process that wrote it, and the code
/// that judged must match too, or a scanner that learned a rule would still be answered "clean" for every unchanged file.
/// It is the SHA-256 of the program itself, not a source list or a version somebody must remember to raise (64 ms for
/// 154 MB). None when it cannot be read: then there is no disk cache, never a name two builds could share.
fn program_identity(program: &Path) -> Option<String> {
    // fail-open-allow: a program that cannot be read gets no disk cache, so every file is scanned
    fs::read(program).ok().map(|bytes| sha256_hex(&bytes))
}

/// `program_identity` of this process, read once.
static OWN: OnceLock<Option<Arc<str>>> = OnceLock::new();

fn own_identity() -> Option<Arc<str>> {
    OWN.get_or_init(|| running_program().and_then(|p| program_identity(&p)).map(Arc::from)).clone()
}

/// Only return an identity the check actually used. Disabled caches never pay for a digest.
pub fn checked_image() -> Option<&'static str> {
    OWN.get()?.as_deref()
}

/// A front re-execs its own pinned image for each check. Only take the previous worker's
/// digest on that front's pipe, never from client words, settings, a path or the environment.
/// A standalone worker, missing procfs or incomplete frame falls back to hashing as before.
pub fn inherit_checked_image(is_front: fn(&[String]) -> bool) {
    #[cfg(not(target_os = "linux"))]
    let _ = is_front;
    #[cfg(target_os = "linux")]
    if let Some(image) = front_image(is_front) {
        let _ = OWN.get_or_init(|| Some(Arc::from(image)));
    }
}

#[cfg(target_os = "linux")]
fn front_image(is_front: fn(&[String]) -> bool) -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    if !fs::metadata("/proc/self/fd/0").ok()?.file_type().is_fifo() { return None; }
    let status = String::from_utf8(fleetd_infra::fs::read_regular(Path::new("/proc/self/status")).ok()?).ok()?;
    let pid = status.lines().find_map(|l| l.strip_prefix("PPid:"))?.trim().parse::<u32>().ok()?;
    let parent = PathBuf::from(format!("/proc/{pid}"));
    same_image_digest(&running_program()?, &parent, std::io::stdin(), is_front)
}

#[cfg(target_os = "linux")]
fn same_image_digest(exe: &Path, parent: &Path, pipe: impl Read, is_front: fn(&[String]) -> bool) -> Option<String> {
    use fleetd_infra::tail::stat_key;
    // Both running processes pin this file against changes. A readable image is still required.
    // fail-open-allow: follow the kernel's /proc/self/exe link; an open error rejects reuse and forces local hashing.
    fs::File::open(exe).ok()?;
    if stat_key(exe).ok()?? != stat_key(&parent.join("exe")).ok()?? { return None; }
    // Ask the front's own parser: a serving front can have registry binding flags.
    let cmdline = String::from_utf8(fleetd_infra::fs::read_regular(&parent.join("cmdline")).ok()?).ok()?;
    let mut words = cmdline.strip_suffix('\0')?.split('\0');
    if words.next()?.is_empty() || !is_front(&words.map(str::to_owned).collect::<Vec<_>>()) { return None; }
    let mut image = String::new();
    pipe.take(65).read_to_string(&mut image).ok()?;
    (image.len() == 64 && fleetd_infra::crypto::hex_decode_lower(&image).is_some()).then_some(image)
}

/// One cache file's read ceiling: a verdict is findings and warnings, never blob bytes; 1 MiB is
/// orders over the largest honest verdict and bounds what a corrupt directory entry can make us read.
const DISK_ENTRY_MAX_BYTES: u64 = 1 << 20;
/// File mode for cache records: the `.state` tree is private (0o700 dirs), so are its entries.
const RECORD_MODE: u32 = 0o600;
const DISK_VALUE_VERSION: u32 = 1;

#[derive(Clone)]
pub(crate) struct VerdictDisk {
    root: Arc<DiskRoot>,
    program: Arc<str>,
}

struct DiskRoot {
    scrub: Mutex<KindIndex>,
    counts: Mutex<KindIndex>,
}

struct KindIndex {
    dir: PathBuf,
    loaded: bool,
    made: bool,
    /// digest -> (mtime_ns, file bytes)
    entries: HashMap<String, (i128, u64)>,
    /// (mtime_ns, digest) -> () oldest first, the eviction order
    order: BTreeMap<(i128, String), ()>,
    bytes: u64,
}

fn now_mtime_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn file_mtime_ns(path: &Path) -> i128 {
    fs::symlink_metadata(path)
        .map(|m| m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128)
        .unwrap_or_else(|_| now_mtime_ns())
}

impl KindIndex {
    fn new(dir: PathBuf) -> Self {
        Self { dir, loaded: false, made: false, entries: HashMap::new(), order: BTreeMap::new(), bytes: 0 }
    }

    /// One `read_dir` + `stat` per file, once per process per root: filenames are the key digests,
    /// so a file that does not spell `<64 hex>.json` is somebody else's and is left alone.
    fn load(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Ok(rd) = fs::read_dir(&self.dir) else { return };
        for ent in rd.flatten() {
            let name = ent.file_name();
            let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".json")) else { continue };
            if stem.len() != 64 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let Ok(meta) = ent.metadata() else { continue };
            if !meta.is_file() || meta.len() > DISK_ENTRY_MAX_BYTES {
                continue;
            }
            let mtime_ns = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
            let digest = stem.to_owned();
            self.bytes = self.bytes.saturating_add(meta.len());
            self.entries.insert(digest.clone(), (mtime_ns, meta.len()));
            self.order.insert((mtime_ns, digest), ());
        }
    }

    fn ensure_dir(&mut self) {
        if !self.made {
            self.made = true;
            let _ = create_private_dirs(&self.dir);
        }
    }

    /// The subset of `digests` present on disk, under the lock; file reads happen after release.
    fn present(&mut self, digests: &[String]) -> BTreeSet<String> {
        self.load();
        digests.iter().filter(|d| self.entries.contains_key(*d)).cloned().collect()
    }

    /// Record a freshly written file; evict oldest-write-first until both bounds hold again.
    fn record(&mut self, digest: String, len: u64, max_entries: usize) {
        self.load();
        let mtime_ns = file_mtime_ns(&self.dir.join(format!("{digest}.json")));
        if let Some((old_mtime, old_len)) = self.entries.insert(digest.clone(), (mtime_ns, len)) {
            self.order.remove(&(old_mtime, digest.clone()));
            self.bytes = self.bytes.saturating_sub(old_len);
        }
        self.order.insert((mtime_ns, digest), ());
        self.bytes = self.bytes.saturating_add(len);
        let cap = max_entries.min(VERDICT_CACHE_MAX_ENTRIES);
        while self.entries.len() > cap || self.bytes > VERDICT_CACHE_MAX_BYTES as u64 {
            let Some(((mtime, dg), ())) = self.order.pop_first() else { break };
            if self.entries.get(&dg).is_some_and(|(m, _)| *m == mtime) {
                if let Some((_, l)) = self.entries.remove(&dg) {
                    self.bytes = self.bytes.saturating_sub(l);
                }
                let _ = fs::remove_file(self.dir.join(format!("{dg}.json")));
            }
        }
    }

    /// A read or parse failed: the file is not a usable verdict — drop it so the next pass does not
    /// pay the same corrupt read again.
    fn evict(&mut self, digest: &str) {
        if let Some((mtime, len)) = self.entries.remove(digest) {
            self.order.remove(&(mtime, digest.to_owned()));
            self.bytes = self.bytes.saturating_sub(len);
            let _ = fs::remove_file(self.dir.join(format!("{digest}.json")));
        }
    }
}

static DISK_ROOTS: OnceLock<Mutex<HashMap<PathBuf, Arc<DiskRoot>>>> = OnceLock::new();

fn disk_roots() -> &'static Mutex<HashMap<PathBuf, Arc<DiskRoot>>> {
    DISK_ROOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Serialize, Deserialize)]
struct ScrubDiskValue {
    v: u32,
    key: String,
    blob_len: usize,
    refusals: Vec<super::scrub::ScrubFinding>,
    warnings: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct CountsDiskValue {
    v: u32,
    key: String,
    count: usize,
}

impl VerdictDisk {
    /// The disk cache under `root` (`<fleet global>/.state/export-verdicts`): `root/scrub` holds
    /// scrub verdicts, `root/namecounts` the private-name counts. Directories are created on the
    /// first write only; an unreadable or absent root is simply all-miss, never an error. None when this
    /// program cannot be identified: its verdicts are neither kept nor looked up.
    pub(crate) fn open(root: &Path) -> Option<Self> {
        let program = own_identity()?;
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut roots = disk_roots().lock().unwrap_or_else(PoisonError::into_inner);
        let disk_root = roots.entry(canonical.clone()).or_insert_with(|| {
            Arc::new(DiskRoot {
                scrub: Mutex::new(KindIndex::new(canonical.join("scrub"))),
                counts: Mutex::new(KindIndex::new(canonical.join("namecounts"))),
            })
        });
        Some(Self { root: Arc::clone(disk_root), program })
    }

    fn scrub_key(repo_key: &Arc<PathBuf>, oid: &str, mode: &str, path: &str, policy_digest: &str, exe: &str) -> String {
        let mut buf = Vec::with_capacity(256);
        push_len_prefixed(&mut buf, b"export-scrub-verdict-disk-v2");
        push_len_prefixed(&mut buf, repo_key.as_os_str().as_encoded_bytes());
        push_len_prefixed(&mut buf, oid.as_bytes());
        push_len_prefixed(&mut buf, mode.as_bytes());
        push_len_prefixed(&mut buf, path.as_bytes());
        push_len_prefixed(&mut buf, policy_digest.as_bytes());
        push_len_prefixed(&mut buf, exe.as_bytes());
        sha256_hex(&buf)
    }

    fn counts_key(repo_key: &Arc<PathBuf>, oid: &str, path: &str, policy_digest: &str, exe: &str) -> String {
        let mut buf = Vec::with_capacity(192);
        push_len_prefixed(&mut buf, b"export-name-counts-disk-v2");
        push_len_prefixed(&mut buf, repo_key.as_os_str().as_encoded_bytes());
        push_len_prefixed(&mut buf, oid.as_bytes());
        push_len_prefixed(&mut buf, path.as_bytes());
        push_len_prefixed(&mut buf, policy_digest.as_bytes());
        push_len_prefixed(&mut buf, exe.as_bytes());
        sha256_hex(&buf)
    }

    fn read_record(dir: &Path, digest: &str) -> Option<Vec<u8>> {
        let path = dir.join(format!("{digest}.json"));
        let mut opts = OpenOptions::new();
        opts.read(true);
        // fail-open-allow: a record that cannot be read is a miss, and the file is scanned again
        let file = open_no_follow(&path, &mut opts, true).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > DISK_ENTRY_MAX_BYTES {
            return None;
        }
        let mut buf = Vec::with_capacity(meta.len() as usize);
        file.take(DISK_ENTRY_MAX_BYTES + 1).read_to_end(&mut buf).ok()?;
        if buf.len() as u64 > DISK_ENTRY_MAX_BYTES {
            return None;
        }
        Some(buf)
    }

    fn write_record(dir: &Path, digest: &str, bytes: &[u8]) -> bool {
        replace_unsynced(&dir.join(format!("{digest}.json")), bytes, ReplaceOptions { mode: RECORD_MODE }).is_ok()
    }

    /// The records `digests` names that parse as this kind's value at version 1 under their own key,
    /// as `digest -> value`; every other present file is corrupt-or-foreign and is evicted so the
    /// next pass does not repay the same bad read.
    fn collect<V, F>(index: &Mutex<KindIndex>, digests: Vec<String>, parse: F) -> HashMap<String, V>
    where
        F: Fn(&str, &[u8]) -> Option<V>,
    {
        let (dir, present) = {
            let mut idx = index.lock().unwrap_or_else(PoisonError::into_inner);
            (idx.dir.clone(), idx.present(&digests))
        };
        let mut found = HashMap::new();
        let mut corrupt = Vec::new();
        for digest in present {
            match Self::read_record(&dir, &digest).and_then(|raw| parse(&digest, &raw)) {
                Some(v) => {
                    found.insert(digest, v);
                }
                None => corrupt.push(digest),
            }
        }
        if !corrupt.is_empty() {
            let mut idx = index.lock().unwrap_or_else(PoisonError::into_inner);
            for d in corrupt {
                idx.evict(&d);
            }
        }
        found
    }

    /// Disk hits for `(path, mode, oid)` items the caller still needs after the memory pass.
    pub(crate) fn scrub_get_many(
        &self,
        repo_key: &Arc<PathBuf>,
        policy_digest: &str,
        items: &[(&str, &str, &str)],
    ) -> HashMap<String, CachedScrubVerdict> {
        let keyed: Vec<(String, String)> = items
            .iter()
            .map(|&(path, mode, oid)| (path.to_owned(), Self::scrub_key(repo_key, oid, mode, path, policy_digest, &self.program)))
            .collect();
        let digests: Vec<String> = keyed.iter().map(|(_, d)| d.clone()).collect();
        let by_digest = Self::collect(&self.root.scrub, digests, |digest, raw| {
            let v: ScrubDiskValue = serde_json::from_slice(raw).ok()?;
            (v.v == DISK_VALUE_VERSION && v.key == digest).then_some(CachedScrubVerdict {
                blob_len: v.blob_len,
                refusals: v.refusals,
                warnings: v.warnings,
            })
        });
        let mut by_digest = by_digest;
        keyed
            .into_iter()
            .filter_map(|(path, digest)| by_digest.remove(&digest).map(|v| (path, v)))
            .collect()
    }

    /// Persist freshly computed scrub verdicts; the index records them for eviction accounting.
    pub(crate) fn scrub_insert_many(
        &self,
        repo_key: &Arc<PathBuf>,
        policy_digest: &str,
        computed: Vec<(String, String, String, CachedScrubVerdict)>,
        max_entries: usize,
    ) {
        let mut pending: Vec<(String, u64)> = Vec::with_capacity(computed.len());
        for (path, mode, oid, verdict) in computed {
            let digest = Self::scrub_key(repo_key, &oid, &mode, &path, policy_digest, &self.program);
            let value = ScrubDiskValue {
                v: DISK_VALUE_VERSION,
                key: digest.clone(),
                blob_len: verdict.blob_len,
                refusals: verdict.refusals,
                warnings: verdict.warnings,
            };
            let Ok(bytes) = serde_json::to_vec(&value) else { continue };
            if bytes.len() as u64 > DISK_ENTRY_MAX_BYTES {
                continue;
            }
            let dir = {
                let mut index = self.root.scrub.lock().unwrap_or_else(PoisonError::into_inner);
                index.ensure_dir();
                index.dir.clone()
            };
            if Self::write_record(&dir, &digest, &bytes) {
                pending.push((digest, bytes.len() as u64));
            }
        }
        if pending.is_empty() {
            return;
        }
        let mut index = self.root.scrub.lock().unwrap_or_else(PoisonError::into_inner);
        for (digest, len) in pending {
            index.record(digest, len, max_entries);
        }
    }

    /// Disk hits for `(oid, path)` items, answering `(oid, path) -> body_count` like the memory cache.
    pub(crate) fn name_counts_get_many(
        &self,
        repo_key: &Arc<PathBuf>,
        policy_digest: &str,
        items: &[(&str, &str)],
    ) -> HashMap<(String, String), usize> {
        let keyed: Vec<((String, String), String)> = items
            .iter()
            .map(|&(oid, path)| ((oid.to_owned(), path.to_owned()), Self::counts_key(repo_key, oid, path, policy_digest, &self.program)))
            .collect();
        let digests: Vec<String> = keyed.iter().map(|(_, d)| d.clone()).collect();
        let mut by_digest = Self::collect(&self.root.counts, digests, |digest, raw| {
            let v: CountsDiskValue = serde_json::from_slice(raw).ok()?;
            (v.v == DISK_VALUE_VERSION && v.key == digest).then_some(v.count)
        });
        keyed
            .into_iter()
            .filter_map(|(key, digest)| by_digest.remove(&digest).map(|count| (key, count)))
            .collect()
    }

    pub(crate) fn name_counts_insert_many(
        &self,
        repo_key: &Arc<PathBuf>,
        policy_digest: &str,
        computed: Vec<(String, String, usize)>,
        max_entries: usize,
    ) {
        let mut pending: Vec<(String, u64)> = Vec::with_capacity(computed.len());
        for (oid, path, body_count) in computed {
            let digest = Self::counts_key(repo_key, &oid, &path, policy_digest, &self.program);
            let value = CountsDiskValue { v: DISK_VALUE_VERSION, key: digest.clone(), count: body_count };
            let Ok(bytes) = serde_json::to_vec(&value) else { continue };
            let dir = {
                let mut index = self.root.counts.lock().unwrap_or_else(PoisonError::into_inner);
                index.ensure_dir();
                index.dir.clone()
            };
            if Self::write_record(&dir, &digest, &bytes) {
                pending.push((digest, bytes.len() as u64));
            }
        }
        if pending.is_empty() {
            return;
        }
        let mut index = self.root.counts.lock().unwrap_or_else(PoisonError::into_inner);
        for (digest, len) in pending {
            index.record(digest, len, max_entries);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::scrub::{CachedScrubVerdict, ScrubClass, ScrubFinding};

    /// A fresh `VerdictDisk` on `root`, bypassing the per-process `DISK_ROOTS` registry so a second
    /// handle stands in for a second `fab release export` process.
    fn fresh(root: &Path) -> VerdictDisk {
        fresh_as(root, "this-build")
    }

    fn fresh_as(root: &Path, program: &str) -> VerdictDisk {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        VerdictDisk {
            root: Arc::new(DiskRoot {
                scrub: Mutex::new(KindIndex::new(canonical.join("scrub"))),
                counts: Mutex::new(KindIndex::new(canonical.join("namecounts"))),
            }),
            program: Arc::from(program),
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("verdictdisk-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn verdict(n: usize) -> CachedScrubVerdict {
        CachedScrubVerdict {
            blob_len: n,
            refusals: vec![ScrubFinding::new(ScrubClass::TooBig, "f.rs", "is big")],
            warnings: vec!["a warning".to_owned()],
        }
    }

    #[test]
    fn scrub_verdict_survives_a_new_process_and_each_key_plant_misses() {
        let root = scratch("scrub");
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));
        let policy = "policy-a";
        let items = [("src/f.rs", "100644", "oid1")];

        let writer = fresh(&root);
        writer.scrub_insert_many(
            &repo,
            policy,
            vec![("src/f.rs".to_owned(), "100644".to_owned(), "oid1".to_owned(), verdict(7))],
            16,
        );

        let reader = fresh(&root);
        let hits = reader.scrub_get_many(&repo, policy, &items);
        assert_eq!(hits.get("src/f.rs").map(|v| v.blob_len), Some(7), "disk verdict must serve a fresh process");
        assert_eq!(hits.get("src/f.rs").unwrap().warnings, vec!["a warning".to_owned()]);

        // Each single-key change is a miss: different policy digest, blob oid, path, mode, repo.
        assert!(reader.scrub_get_many(&repo, "policy-b", &items).is_empty(), "changed policy must miss");
        assert!(reader.scrub_get_many(&repo, policy, &[("src/f.rs", "100644", "oid2")]).is_empty(), "changed blob must miss");
        assert!(reader.scrub_get_many(&repo, policy, &[("src/g.rs", "100644", "oid1")]).is_empty(), "changed path must miss");
        assert!(reader.scrub_get_many(&repo, policy, &[("src/f.rs", "100755", "oid1")]).is_empty(), "changed mode must miss");
        let other_repo = Arc::new(PathBuf::from("/tmp/other/.git"));
        assert!(reader.scrub_get_many(&other_repo, policy, &items).is_empty(), "changed repo must miss");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn name_counts_survive_a_new_process_and_each_key_plant_misses() {
        let root = scratch("counts");
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));
        let policy = "policy-a";
        let items = [("oid1", "src/f.rs")];

        let writer = fresh(&root);
        writer.name_counts_insert_many(&repo, policy, vec![("oid1".to_owned(), "src/f.rs".to_owned(), 3)], 16);

        let reader = fresh(&root);
        assert_eq!(reader.name_counts_get_many(&repo, policy, &items).get(&("oid1".to_owned(), "src/f.rs".to_owned())), Some(&3));
        assert!(reader.name_counts_get_many(&repo, "policy-b", &items).is_empty());
        assert!(reader.name_counts_get_many(&repo, policy, &[("oid2", "src/f.rs")]).is_empty());
        assert!(reader.name_counts_get_many(&repo, policy, &[("oid1", "src/g.rs")]).is_empty());
        let other_repo = Arc::new(PathBuf::from("/tmp/other/.git"));
        assert!(reader.name_counts_get_many(&other_repo, policy, &items).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_or_key_mismatched_records_are_misses_and_are_evicted() {
        let root = scratch("corrupt");
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));
        let items = [("src/f.rs", "100644", "oid1")];

        let writer = fresh(&root);
        writer.scrub_insert_many(
            &repo,
            "p",
            vec![("src/f.rs".to_owned(), "100644".to_owned(), "oid1".to_owned(), verdict(7))],
            16,
        );
        let digest = VerdictDisk::scrub_key(&repo, "oid1", "100644", "src/f.rs", "p", "this-build");
        let file = root.join("scrub").join(format!("{digest}.json"));
        assert!(file.is_file(), "insert must create the record");

        // Garbage bytes: miss, then the file is gone so the next pass does not repay the read.
        fs::write(&file, b"not json").unwrap();
        let reader = fresh(&root);
        assert!(reader.scrub_get_many(&repo, "p", &items).is_empty(), "corrupt record must miss");
        assert!(!file.exists(), "corrupt record must be evicted");

        // Well-formed JSON naming a different key: still a miss and still evicted.
        writer.scrub_insert_many(
            &repo,
            "p",
            vec![("src/f.rs".to_owned(), "100644".to_owned(), "oid1".to_owned(), verdict(7))],
            16,
        );
        let forged = ScrubDiskValue { v: DISK_VALUE_VERSION, key: "0".repeat(64), blob_len: 7, refusals: Vec::new(), warnings: Vec::new() };
        fs::write(&file, serde_json::to_vec(&forged).unwrap()).unwrap();
        let reader = fresh(&root);
        assert!(reader.scrub_get_many(&repo, "p", &items).is_empty(), "key-mismatched record must miss");
        assert!(!file.exists(), "key-mismatched record must be evicted");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn entry_bound_evicts_oldest_writes() {
        let root = scratch("bound");
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));
        let disk = fresh(&root);
        for i in 0..3 {
            disk.scrub_insert_many(
                &repo,
                "p",
                vec![(format!("f{i}.rs"), "100644".to_owned(), format!("oid{i}"), verdict(i))],
                2,
            );
        }
        let entries: Vec<_> = fs::read_dir(root.join("scrub")).unwrap().flatten().collect();
        assert_eq!(entries.len(), 2, "max_entries must bound the files on disk");
        // The oldest write is gone; the newest two serve.
        let items = [("f0.rs", "100644", "oid0"), ("f1.rs", "100644", "oid1"), ("f2.rs", "100644", "oid2")];
        let hits = disk.scrub_get_many(&repo, "p", &items);
        assert!(!hits.contains_key("f0.rs"), "oldest write must be evicted");
        assert!(hits.contains_key("f2.rs"), "newest write must remain");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_record_is_never_read() {
        let root = scratch("oversize");
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));
        let items = [("src/f.rs", "100644", "oid1")];
        let writer = fresh(&root);
        writer.scrub_insert_many(
            &repo,
            "p",
            vec![("src/f.rs".to_owned(), "100644".to_owned(), "oid1".to_owned(), verdict(7))],
            16,
        );
        let digest = VerdictDisk::scrub_key(&repo, "oid1", "100644", "src/f.rs", "p", "this-build");
        let file = root.join("scrub").join(format!("{digest}.json"));
        let mut big = vec![b' '; DISK_ENTRY_MAX_BYTES as usize + 1];
        big[..2].copy_from_slice(b"{}");
        fs::write(&file, &big).unwrap();
        let reader = fresh(&root);
        assert!(reader.scrub_get_many(&repo, "p", &items).is_empty(), "oversized record must miss");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_accepts_the_front_digest_only_for_the_same_running_image() {
        let root = scratch("worker-image");
        let front = root.join("exe");
        let other = root.join("other");
        fs::write(&front, b"build a").unwrap();
        fs::write(&other, b"build b").unwrap();
        fs::write(root.join("cmdline"), b"fleetd\0").unwrap();
        let digest = program_identity(&front).unwrap();
        let read = |exe: &Path, data: &str| same_image_digest(exe, &root, data.as_bytes(), <[String]>::is_empty);
        assert_eq!(read(&front, &digest).as_ref(), Some(&digest));
        assert_eq!(read(&other, &digest), None, "a different program must hash itself");
        assert_eq!(read(&root.join("absent"), &digest), None);
        for invalid in [&digest[..63], &format!("{digest}0"), &"g".repeat(64)] {
            assert_eq!(read(&front, invalid), None);
        }
        fs::write(root.join("cmdline"), b"fleetd\0tick\0").unwrap();
        assert_eq!(read(&front, &digest), None, "another tick is not the front");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn another_build_of_the_program_misses_both_kinds() {
        let root = scratch("identity");
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));
        let scrub_items = [("src/f.rs", "100644", "oid1")];
        let count_items = [("oid1", "src/f.rs")];
        let writer = fresh_as(&root, "build-a");
        writer.scrub_insert_many(
            &repo,
            "p",
            vec![("src/f.rs".to_owned(), "100644".to_owned(), "oid1".to_owned(), verdict(7))],
            16,
        );
        writer.name_counts_insert_many(&repo, "p", vec![("oid1".to_owned(), "src/f.rs".to_owned(), 3)], 16);

        let same = fresh_as(&root, "build-a");
        assert_eq!(same.scrub_get_many(&repo, "p", &scrub_items).len(), 1);
        assert_eq!(same.name_counts_get_many(&repo, "p", &count_items).len(), 1);

        // Every other field is the same. Take the program out of the key and build-b reads build-a's verdicts.
        let other = fresh_as(&root, "build-b");
        assert!(other.scrub_get_many(&repo, "p", &scrub_items).is_empty(), "another build's scrub verdict must miss");
        assert!(other.name_counts_get_many(&repo, "p", &count_items).is_empty(), "another build's name count must miss");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_identity_is_the_running_programs_and_an_unreadable_program_has_none() {
        let dir = scratch("program");
        let (a, b) = (dir.join("a"), dir.join("b"));
        fs::write(&a, b"build a").unwrap();
        fs::write(&b, b"build b").unwrap();
        assert_ne!(program_identity(&a), program_identity(&b));
        assert_eq!(program_identity(&dir.join("gone")), None, "no shared name for programs that cannot be read");
        // The kernel's handle on the started file, not the path a release replaces under a running process.
        #[cfg(target_os = "linux")]
        assert_eq!(running_program().as_deref(), Some(Path::new("/proc/self/exe")));
        assert_eq!(own_identity().as_deref(), program_identity(&std::env::current_exe().unwrap()).as_deref());
        let _ = fs::remove_dir_all(&dir);
    }
}
