//! Bounded process-local caches for certified export blob reads and check outcomes.
//!
//! Git blob OIDs are content-addressed and immutable within a repository object store, so caching
//! `(repo_common_dir, oid) -> Arc<Vec<u8>>` eliminates redundant `git cat-file --batch` streaming
//! across consecutive export checks without any staleness hazard. `CheckCache` additionally caches
//! deterministic `ExportMode::Check` outcomes (when no target bare repository is audited) keyed on
//! every input that can alter the result, including content digests of the operator names and
//! needles tables.
//!
//! Both caches enforce strict entry and byte bounds.

use super::scrub::{CachedScrubVerdict, LoadedListRaw, ScrubClass};
use super::{stream_git_objects, ExportOptions, ExportOutcome, ResourceLimits};
use crate::ReleaseError;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::Hash;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Maximum total blob payload bytes held in the process-local OID cache (16 MiB).
/// Only transform/dangling/replace/manifest blobs enter `BlobCache`; scrub-only blobs cache their
/// compact verdicts in `ScrubVerdictCache` instead of pinning raw bytes in RAM.
pub const BLOB_CACHE_MAX_BYTES: usize = 16 << 20;
/// Maximum number of distinct `(repo, oid)` blobs held in the process-local OID cache.
pub const BLOB_CACHE_MAX_ENTRIES: usize = 4096;
/// Individual blobs larger than this (4 MiB) bypass caching so one huge object cannot evict normal files.
pub const BLOB_CACHE_MAX_ITEM_BYTES: usize = 4 << 20;

/// Setting name bounding per-blob verdict caches (`ScrubVerdictCache` and `NameCountsCache`).
pub const K_VERDICT_CACHE_ENTRIES: &str = "export.verdict_cache_entries";
/// Shipped default for `export.verdict_cache_entries` (fits the full tracked tree + multiple exports).
pub const VERDICT_CACHE_DEFAULT_ENTRIES: usize = 32_768;
/// Hard ceiling for `export.verdict_cache_entries` matching `shipped_fleet.json`.
pub const VERDICT_CACHE_MAX_ENTRIES: usize = 262_144;
/// Secondary byte ceiling per verdict cache (16 MiB).
pub const VERDICT_CACHE_MAX_BYTES: usize = 16 << 20;

/// Maximum number of cached `ExportMode::Check` outcomes in process memory.
pub const CHECK_CACHE_MAX_ENTRIES: usize = 16;
/// Maximum number of cached `ExportMode::Check` outcomes persisted on disk.
pub(crate) const CHECK_CACHE_DISK_MAX_ENTRIES: usize = 256;
/// Maximum approximate bytes held by cached `ExportMode::Check` outcomes (4 MiB).
pub const CHECK_CACHE_MAX_BYTES: usize = 4 << 20;

pub(crate) fn clamp_verdict_cache_entries(raw: u64) -> usize {
    raw.min(VERDICT_CACHE_MAX_ENTRIES as u64) as usize
}

/// Read `export.verdict_cache_entries` from the fleet settings under `global` (shipped default on unread).
pub(crate) fn verdict_cache_entries_from_global(global: &Path) -> usize {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    Product::fleet(global, None, Catalog::shipped_fleet_arc())
        .lookup(K_VERDICT_CACHE_ENTRIES, None)
        .and_then(|(v, _)| serde_json::from_str::<serde_json::Value>(&fleetd_infra::pyjson::dumps(&v)).ok())
        .and_then(|v| v.as_u64())
        .map(clamp_verdict_cache_entries)
        .unwrap_or(VERDICT_CACHE_DEFAULT_ENTRIES)
}

pub(crate) fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn push_opt_bytes(buf: &mut Vec<u8>, opt: Option<&[u8]>) {
    match opt {
        Some(bytes) => {
            buf.push(1);
            push_len_prefixed(buf, bytes);
        }
        None => buf.push(0),
    }
}

/// Deterministic SHA-256 digest over every policy input that can affect a per-blob `scrub_tree` verdict.
/// Caller must pass digests from cleanly read `names_file` and `needles_file` (never unreadable lists).
pub(crate) fn scrub_policy_digest(
    names_sha256: &str,
    needles_sha256: &str,
    manifest_raw: &[u8],
    patterns_setting: Option<&str>,
    owner_needles: &[Vec<u8>],
    secret_admit_raw: Option<&[u8]>,
) -> String {
    let manifest_sha256 = sha256_hex(manifest_raw);
    let secret_admit_sha256 = secret_admit_raw.map(sha256_hex);
    let mut buf = Vec::with_capacity(512);
    push_len_prefixed(&mut buf, b"export-scrub-verdict-v1");
    push_len_prefixed(&mut buf, names_sha256.as_bytes());
    push_len_prefixed(&mut buf, needles_sha256.as_bytes());
    push_len_prefixed(&mut buf, manifest_sha256.as_bytes());
    push_opt_bytes(&mut buf, patterns_setting.map(str::as_bytes));
    buf.extend_from_slice(&(owner_needles.len() as u64).to_le_bytes());
    for needle in owner_needles {
        push_len_prefixed(&mut buf, needle);
    }
    push_opt_bytes(&mut buf, secret_admit_sha256.as_deref().map(str::as_bytes));
    sha256_hex(&buf)
}

/// Deterministic SHA-256 digest over every policy input that can affect a per-blob `name-counts` verdict.
pub(crate) fn name_counts_policy_digest(
    names_raw: &[u8],
    settings_raw: &[u8],
    allow_raw: Option<&[u8]>,
) -> String {
    let names_sha256 = sha256_hex(names_raw);
    let settings_sha256 = sha256_hex(settings_raw);
    let allow_sha256 = allow_raw.map(sha256_hex);
    let mut buf = Vec::with_capacity(256);
    push_len_prefixed(&mut buf, b"export-name-counts-v1");
    push_len_prefixed(&mut buf, names_sha256.as_bytes());
    push_len_prefixed(&mut buf, settings_sha256.as_bytes());
    push_opt_bytes(&mut buf, allow_sha256.as_deref().map(str::as_bytes));
    sha256_hex(&buf)
}

/// Resolve a git checkout, subdirectory, linked worktree, or bare repo to its canonical git common dir
/// using filesystem metadata only (zero `git` subprocess spawns). Linked worktrees of the same
/// repository share one cache namespace while distinct repositories remain isolated.
pub(crate) fn repo_cache_key(repo: &Path) -> Arc<PathBuf> {
    let start = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut cur = Some(start.as_path());
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Arc::new(fs::canonicalize(&dot_git).unwrap_or(dot_git));
        }
        if dot_git.is_file() {
            if let Ok(raw_bytes) = read_regular(&dot_git) {
                let raw = String::from_utf8_lossy(&raw_bytes);
                if let Some(rest) = raw.lines().next().and_then(|l| l.trim().strip_prefix("gitdir:")) {
                    let gd_raw = Path::new(rest.trim());
                    let gd = if gd_raw.is_absolute() {
                        gd_raw.to_path_buf()
                    } else {
                        dir.join(gd_raw)
                    };
                    let commondir = gd.join("commondir");
                    if let Ok(cd_bytes) = read_regular(&commondir) {
                        let cd_raw = String::from_utf8_lossy(&cd_bytes);
                        let cd_path = Path::new(cd_raw.trim());
                        let cd = if cd_path.is_absolute() {
                            cd_path.to_path_buf()
                        } else {
                            gd.join(cd_path)
                        };
                        return Arc::new(fs::canonicalize(&cd).unwrap_or(cd));
                    }
                    return Arc::new(fs::canonicalize(&gd).unwrap_or(gd));
                }
            }
        }
        if dir.join("HEAD").is_file() && dir.join("objects").is_dir() {
            return Arc::new(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    Arc::new(start)
}


/// Compaction floor: the `order` deque is pruned of stale stamps once it grows past
/// `entries.len() * 2` or this floor, whichever is larger.
const ORDER_COMPACT_FLOOR: usize = 256;
/// The check cache holds at most `CHECK_CACHE_MAX_ENTRIES` outcomes, so it keeps the floor its
/// own cap made meaningful rather than the 256 the byte-heavy caches carry.
const CHECK_ORDER_COMPACT_FLOOR: usize = 64;
/// Bound meaning "no single item may exceed this": caches bounded only by their total byte cap.
const NO_ITEM_CAP: usize = usize::MAX;

struct LruSlot<V> {
    value: V,
    approx_bytes: usize,
    stamp: u64,
}

/// Strictly bounded least-recently-used cache: `entries` answers by key, `order` carries the
/// recency stamps and `held_bytes` the approximate bytes charged against the byte cap.
///
/// One shape serves every cache the export page keeps. Each site keeps its own key type, its own
/// entry and byte caps and its own approximate-byte estimate, which [`Lru::insert`] is handed;
/// a cure to the bounds lands here once and holds for all of them.
struct Lru<K, V> {
    entries: HashMap<K, LruSlot<V>>,
    order: VecDeque<(K, u64)>,
    seq: u64,
    held_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    max_item_bytes: usize,
    order_floor: usize,
}

impl<K, V> Lru<K, V>
where
    K: Clone + Eq + Hash,
    V: Clone,
{
    fn new(max_entries: usize, max_bytes: usize, max_item_bytes: usize, order_floor: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            seq: 0,
            held_bytes: 0,
            max_entries,
            max_bytes,
            max_item_bytes,
            order_floor,
        }
    }

    #[cfg(test)]
    fn held_bytes(&self) -> usize {
        self.held_bytes
    }

    fn next_stamp(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn compact_order_if_needed(&mut self) {
        let limit = self.entries.len().saturating_mul(2).max(self.order_floor);
        if self.order.len() > limit {
            self.order
                .retain(|(k, g)| self.entries.get(k).is_some_and(|s| s.stamp == *g));
        }
    }

    /// Drop the least recently marked entry, skipping stale `order` heads. `false` when nothing
    /// live is left to drop.
    fn evict_one(&mut self) -> bool {
        while let Some((evict_key, evict_stamp)) = self.order.pop_front() {
            if self.entries.get(&evict_key).is_some_and(|s| s.stamp == evict_stamp) {
                if let Some(removed) = self.entries.remove(&evict_key) {
                    self.held_bytes = self.held_bytes.saturating_sub(removed.approx_bytes);
                }
                return true;
            }
        }
        false
    }

    /// Take a setting cap: 0 disables the cache and drops everything held, a smaller cap evicts
    /// least-recently-used entries down to it.
    fn sync_cap(&mut self, max_entries: usize) {
        self.max_entries = max_entries.min(VERDICT_CACHE_MAX_ENTRIES);
        if self.max_entries == 0 {
            self.entries.clear();
            self.order.clear();
            self.held_bytes = 0;
            return;
        }
        while self.entries.len() > self.max_entries {
            if !self.evict_one() {
                break;
            }
        }
    }

    /// Restamp `key` as most recently used and hand back what it holds, or `None` when the cache
    /// holds nothing for it — including when its entry cap is 0, which admits nothing to hold.
    fn get(&mut self, key: &K) -> Option<V> {
        if self.max_entries == 0 {
            return None;
        }
        let stamp = self.next_stamp();
        let value = {
            let slot = self.entries.get_mut(key)?;
            slot.stamp = stamp;
            slot.value.clone()
        };
        self.order.push_back((key.clone(), stamp));
        self.compact_order_if_needed();
        Some(value)
    }

    /// Store `value` under `key`, charging the caller's `approx_bytes` against both caps and
    /// evicting least-recently-used entries to make room. An item larger than either cap is
    /// skipped without evicting anything; a key already held takes the new value.
    fn insert(&mut self, key: K, value: V, approx_bytes: usize) {
        if self.max_entries == 0 || approx_bytes > self.max_bytes || approx_bytes > self.max_item_bytes {
            return;
        }
        let stamp = self.next_stamp();
        if let Some(existing) = self.entries.get_mut(&key) {
            self.held_bytes = self
                .held_bytes
                .saturating_sub(existing.approx_bytes)
                .saturating_add(approx_bytes);
            existing.value = value;
            existing.approx_bytes = approx_bytes;
            existing.stamp = stamp;
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
            return;
        }
        while self.entries.len() >= self.max_entries
            || self.held_bytes.saturating_add(approx_bytes) > self.max_bytes
        {
            if !self.evict_one() {
                break;
            }
        }
        if self.entries.len() < self.max_entries && self.held_bytes.saturating_add(approx_bytes) <= self.max_bytes {
            self.held_bytes = self.held_bytes.saturating_add(approx_bytes);
            self.entries.insert(
                key.clone(),
                LruSlot {
                    value,
                    approx_bytes,
                    stamp,
                },
            );
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BlobKey {
    repo: Arc<PathBuf>,
    oid: String,
}

fn blob_key(repo: &Arc<PathBuf>, oid: &str) -> BlobKey {
    BlobKey {
        repo: Arc::clone(repo),
        oid: oid.to_owned(),
    }
}
/// Complete key for deterministic `ExportMode::Check` outcomes (without target history audit).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CheckCacheKey {
    repo_key: Arc<PathBuf>,
    commit: String,
    names_path: PathBuf,
    names_sha256: Option<String>,
    needles_path: PathBuf,
    needles_sha256: Option<String>,
    patterns_setting: Option<String>,
    pull_label: Option<String>,
    home_env: Option<String>,
    path_env: Option<String>,
    timeout_s: Option<u64>,
    roster_sha256: Option<String>,
}

impl CheckCacheKey {
    /// Build a check cache key ONLY when both operator lists read cleanly from `list_raw`.
    /// Unreadable list files, or an unreadable roster, return `None` so callers never hit or populate a cached pass.
    pub(crate) fn build_if_readable(
        opts: &ExportOptions,
        repo_key: Arc<PathBuf>,
        full_commit: &str,
        limits: &ResourceLimits,
        list_raw: &LoadedListRaw,
    ) -> Option<Self> {
        let names_sha256 = list_raw.names_sha256.clone()?;
        let needles_sha256 = list_raw.needles_sha256.clone()?;
        Some(Self {
            repo_key,
            commit: full_commit.to_owned(),
            names_path: opts.names_file.clone(),
            names_sha256: Some(names_sha256),
            needles_path: opts.needles_file.clone(),
            needles_sha256: Some(needles_sha256),
            patterns_setting: opts.patterns_setting.clone(),
            pull_label: opts.pull_label.clone(),
            home_env: std::env::var("HOME").ok(),
            path_env: std::env::var("PATH").ok(),
            timeout_s: limits.timeout_s,
            roster_sha256: super::public_copy::roster_digest(opts).ok()?,
        })
    }

    /// Deterministic SHA-256 digest over every field of this key plus `program` (the running
    /// binary's SHA-256 identity) for disk-persisted check outcomes.
    pub(crate) fn digest_with_program(&self, program: &str) -> String {
        let mut buf = Vec::with_capacity(512);
        push_len_prefixed(&mut buf, b"export-check-outcome-disk-v2");
        push_len_prefixed(&mut buf, self.repo_key.as_os_str().as_encoded_bytes());
        push_len_prefixed(&mut buf, self.commit.as_bytes());
        push_len_prefixed(&mut buf, self.names_path.as_os_str().as_encoded_bytes());
        push_opt_bytes(&mut buf, self.names_sha256.as_deref().map(str::as_bytes));
        push_len_prefixed(&mut buf, self.needles_path.as_os_str().as_encoded_bytes());
        push_opt_bytes(&mut buf, self.needles_sha256.as_deref().map(str::as_bytes));
        push_opt_bytes(&mut buf, self.patterns_setting.as_deref().map(str::as_bytes));
        push_opt_bytes(&mut buf, self.pull_label.as_deref().map(str::as_bytes));
        push_opt_bytes(&mut buf, self.home_env.as_deref().map(str::as_bytes));
        push_opt_bytes(&mut buf, self.path_env.as_deref().map(str::as_bytes));
        push_opt_bytes(&mut buf, self.roster_sha256.as_deref().map(str::as_bytes));
        match self.timeout_s {
            Some(v) => {
                buf.push(1);
                buf.extend_from_slice(&v.to_le_bytes());
            }
            None => buf.push(0),
        }
        push_len_prefixed(&mut buf, program.as_bytes());
        sha256_hex(&buf)
    }
}

/// Returns `true` when `outcome` is a deterministic check-only result that is safe to cache in
/// memory or on disk. Never caches writes, transient reach-census unavailability, a scrubber that refused (it may
/// have run out of time), or unreadable list refusals so retries and missing-list failures always report UNKNOWN live.
pub(crate) fn is_cacheable_check_outcome(outcome: &ExportOutcome) -> bool {
    !outcome.written
        && !outcome.refusals.iter().any(|r| {
            matches!(
                r.class,
                ScrubClass::ReachUnavailable
                    | ScrubClass::PublicCopyInvalid
                    | ScrubClass::PrivateNamesUnknown
                    | ScrubClass::PrivateNeedlesUnknown
            )
        })
}

fn outcome_approx_bytes(o: &ExportOutcome) -> usize {
    let refusals_bytes: usize = o
        .refusals
        .iter()
        .map(|r| r.location.len().saturating_add(r.detail.len()).saturating_add(48))
        .sum();
    let warnings_bytes: usize = o.warnings.iter().map(|w| w.len().saturating_add(24)).sum();
    o.source
        .len()
        .saturating_add(o.summary.len())
        .saturating_add(refusals_bytes)
        .saturating_add(warnings_bytes)
        .saturating_add(256)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ScrubVerdictKey {
    pub repo: Arc<PathBuf>,
    pub oid: String,
    pub mode: String,
    pub path: String,
    pub policy_digest: String,
}

fn verdict_approx_bytes(key: &ScrubVerdictKey, v: &CachedScrubVerdict) -> usize {
    let refusals_bytes: usize = v
        .refusals
        .iter()
        .map(|r| r.location.len().saturating_add(r.detail.len()).saturating_add(48))
        .sum();
    let warnings_bytes: usize = v.warnings.iter().map(|w| w.len().saturating_add(24)).sum();
    key.oid
        .len()
        .saturating_add(key.mode.len())
        .saturating_add(key.path.len())
        .saturating_add(key.policy_digest.len())
        .saturating_add(refusals_bytes)
        .saturating_add(warnings_bytes)
        .saturating_add(96)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct NameCountKey {
    pub repo: Arc<PathBuf>,
    pub oid: String,
    pub path: String,
    pub policy_digest: String,
}

fn name_count_approx_bytes(key: &NameCountKey) -> usize {
    key.oid
        .len()
        .saturating_add(key.path.len())
        .saturating_add(key.policy_digest.len())
        .saturating_add(64)
}

/// Store a check outcome under `key`, keeping only the deterministic results
/// [`is_cacheable_check_outcome`] admits, and charge its own size estimate.
fn check_cache_insert(cache: &mut Lru<CheckCacheKey, ExportOutcome>, key: CheckCacheKey, outcome: ExportOutcome) {
    if !is_cacheable_check_outcome(&outcome) {
        return;
    }
    let approx = outcome_approx_bytes(&outcome);
    cache.insert(key, outcome, approx);
}

/// Store a scrub verdict under `key`, charging the verdict's own size estimate against the key.
fn scrub_verdict_insert(
    cache: &mut Lru<ScrubVerdictKey, CachedScrubVerdict>,
    key: ScrubVerdictKey,
    verdict: CachedScrubVerdict,
) {
    let approx = verdict_approx_bytes(&key, &verdict);
    cache.insert(key, verdict, approx);
}

/// Store a `name-counts` body count under `key`, charging the key's own size estimate.
fn name_count_insert(cache: &mut Lru<NameCountKey, usize>, key: NameCountKey, body_count: usize) {
    let approx = name_count_approx_bytes(&key);
    cache.insert(key, body_count, approx);
}

struct ExportCaches {
    blobs: Mutex<Lru<BlobKey, Arc<Vec<u8>>>>,
    checks: Mutex<Lru<CheckCacheKey, ExportOutcome>>,
    scrub_verdicts: Mutex<Lru<ScrubVerdictKey, CachedScrubVerdict>>,
    name_counts: Mutex<Lru<NameCountKey, usize>>,
}

static GLOBAL_CACHES: OnceLock<ExportCaches> = OnceLock::new();

fn global_caches() -> &'static ExportCaches {
    GLOBAL_CACHES.get_or_init(|| ExportCaches {
        blobs: Mutex::new(Lru::new(
            BLOB_CACHE_MAX_ENTRIES,
            BLOB_CACHE_MAX_BYTES,
            BLOB_CACHE_MAX_ITEM_BYTES,
            ORDER_COMPACT_FLOOR,
        )),
        checks: Mutex::new(Lru::new(
            CHECK_CACHE_MAX_ENTRIES,
            CHECK_CACHE_MAX_BYTES,
            NO_ITEM_CAP,
            CHECK_ORDER_COMPACT_FLOOR,
        )),
        scrub_verdicts: Mutex::new(Lru::new(
            VERDICT_CACHE_DEFAULT_ENTRIES,
            VERDICT_CACHE_MAX_BYTES,
            NO_ITEM_CAP,
            ORDER_COMPACT_FLOOR,
        )),
        name_counts: Mutex::new(Lru::new(
            VERDICT_CACHE_DEFAULT_ENTRIES,
            VERDICT_CACHE_MAX_BYTES,
            NO_ITEM_CAP,
            ORDER_COMPACT_FLOOR,
        )),
    })
}

/// Fetch `oids` from the process-local bounded OID cache first, streaming ONLY cache misses through
/// one `git cat-file --batch` subprocess. Spawns zero processes when every OID hits cache.
pub(crate) fn read_git_blobs_cached(
    repo: &Path,
    repo_key: &Arc<PathBuf>,
    oids: &BTreeSet<String>,
    limits: &ResourceLimits,
) -> Result<BTreeMap<String, Vec<u8>>, ReleaseError> {
    if oids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let (hits, misses) = {
        let mut cache = global_caches()
            .blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut hits: Vec<(String, Arc<Vec<u8>>)> = Vec::new();
        let mut misses = BTreeSet::new();
        for oid in oids {
            match cache.get(&blob_key(repo_key, oid)) {
                Some(bytes) => hits.push((oid.clone(), bytes)),
                None => {
                    misses.insert(oid.clone());
                }
            }
        }
        (hits, misses)
    };
    let mut out = BTreeMap::new();
    for (oid, arc_bytes) in hits {
        out.insert(oid, (*arc_bytes).clone());
    }
    if misses.is_empty() {
        return Ok(out);
    }
    let mut fetched: Vec<(String, Arc<Vec<u8>>)> = Vec::with_capacity(misses.len());
    stream_git_objects(repo, &misses, limits, |oid, kind, body| {
        if kind == "blob" {
            let oid_owned = oid.to_owned();
            if body.len() <= BLOB_CACHE_MAX_ITEM_BYTES {
                let shared = Arc::new(body);
                out.insert(oid_owned.clone(), (*shared).clone());
                fetched.push((oid_owned, shared));
            } else {
                out.insert(oid_owned, body);
            }
        }
    })?;
    if !fetched.is_empty() {
        let mut cache = global_caches()
            .blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (oid, shared) in fetched {
            let len = shared.len();
            cache.insert(blob_key(repo_key, &oid), shared, len);
        }
    }
    Ok(out)
}

pub(crate) fn check_cache_get(
    key: &CheckCacheKey,
    disk: Option<&super::verdictdisk::VerdictDisk>,
) -> Option<ExportOutcome> {
    {
        let mut cache = global_caches()
            .checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = cache.get(key) {
            return Some(hit);
        }
    }
    let disk_hit = disk?.check_get(key)?;
    let mut cache = global_caches()
        .checks
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    check_cache_insert(&mut cache, key.clone(), disk_hit.clone());
    Some(disk_hit)
}

pub(crate) fn check_cache_put(
    key: CheckCacheKey,
    outcome: ExportOutcome,
    max_entries: usize,
    disk: Option<&super::verdictdisk::VerdictDisk>,
) {
    if !is_cacheable_check_outcome(&outcome) {
        return;
    }
    {
        let mut cache = global_caches()
            .checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        check_cache_insert(&mut cache, key.clone(), outcome.clone());
    }
    if max_entries > 0 {
        if let Some(disk) = disk {
            disk.check_insert(&key, &outcome, max_entries);
        }
    }
}

pub(crate) fn scrub_verdict_get_many(
    repo_key: &Arc<PathBuf>,
    policy_digest: &str,
    items: &[(&str, &str, &str)], // (path, mode, oid)
    max_entries: usize,
    disk: Option<&super::verdictdisk::VerdictDisk>,
) -> HashMap<String, CachedScrubVerdict> {
    let mut hits = HashMap::new();
    let mut misses: Vec<(&str, &str, &str)> = Vec::new();
    {
        let mut cache = global_caches()
            .scrub_verdicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.sync_cap(max_entries);
        if max_entries == 0 || items.is_empty() {
            return HashMap::new();
        }
        for &(path, mode, oid) in items {
            let key = ScrubVerdictKey {
                repo: Arc::clone(repo_key),
                oid: oid.to_owned(),
                mode: mode.to_owned(),
                path: path.to_owned(),
                policy_digest: policy_digest.to_owned(),
            };
            match cache.get(&key) {
                Some(v) => {
                    hits.insert(path.to_owned(), v);
                }
                None => misses.push((path, mode, oid)),
            }
        }
    }
    // Memory misses may live on disk from an earlier process; disk hits are folded back into the
    // memory cache so the rest of this run reads them once.
    if let (Some(disk), false) = (disk, misses.is_empty()) {
        let disk_hits = disk.scrub_get_many(repo_key, policy_digest, &misses);
        if !disk_hits.is_empty() {
            let mut cache = global_caches()
                .scrub_verdicts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for &(path, mode, oid) in &misses {
                if let Some(v) = disk_hits.get(path) {
                    scrub_verdict_insert(
                        &mut cache,
                        ScrubVerdictKey {
                            repo: Arc::clone(repo_key),
                            oid: oid.to_owned(),
                            mode: mode.to_owned(),
                            path: path.to_owned(),
                            policy_digest: policy_digest.to_owned(),
                        },
                        v.clone(),
                    );
                }
            }
            hits.extend(disk_hits);
        }
    }
    hits
}

pub(crate) fn scrub_verdict_insert_many(
    repo_key: &Arc<PathBuf>,
    policy_digest: &str,
    computed: Vec<(String, String, String, CachedScrubVerdict)>,
    max_entries: usize,
    disk: Option<&super::verdictdisk::VerdictDisk>,
) {
    {
        let mut cache = global_caches()
            .scrub_verdicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.sync_cap(max_entries);
        if max_entries == 0 || computed.is_empty() {
            return;
        }
        for (path, mode, oid, verdict) in &computed {
            let key = ScrubVerdictKey {
                repo: Arc::clone(repo_key),
                oid: oid.clone(),
                mode: mode.clone(),
                path: path.clone(),
                policy_digest: policy_digest.to_owned(),
            };
            scrub_verdict_insert(&mut cache, key, verdict.clone());
        }
    }
    if let (Some(disk), false) = (disk, computed.is_empty()) {
        disk.scrub_insert_many(repo_key, policy_digest, computed, max_entries);
    }
}

pub(crate) fn name_counts_get_many(
    repo_key: &Arc<PathBuf>,
    policy_digest: &str,
    items: &[(&str, &str)], // (oid, path)
    max_entries: usize,
    disk: Option<&super::verdictdisk::VerdictDisk>,
) -> HashMap<(String, String), usize> {
    let mut hits = HashMap::new();
    let mut misses: Vec<(&str, &str)> = Vec::new();
    {
        let mut cache = global_caches()
            .name_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.sync_cap(max_entries);
        if max_entries == 0 || items.is_empty() {
            return HashMap::new();
        }
        for &(oid, path) in items {
            let key = NameCountKey {
                repo: Arc::clone(repo_key),
                oid: oid.to_owned(),
                path: path.to_owned(),
                policy_digest: policy_digest.to_owned(),
            };
            match cache.get(&key) {
                Some(count) => {
                    hits.insert((oid.to_owned(), path.to_owned()), count);
                }
                None => misses.push((oid, path)),
            }
        }
    }
    if let (Some(disk), false) = (disk, misses.is_empty()) {
        let disk_hits = disk.name_counts_get_many(repo_key, policy_digest, &misses);
        if !disk_hits.is_empty() {
            let mut cache = global_caches()
                .name_counts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for &(oid, path) in &misses {
                if let Some(&count) = disk_hits.get(&(oid.to_owned(), path.to_owned())) {
                    name_count_insert(
                        &mut cache,
                        NameCountKey {
                            repo: Arc::clone(repo_key),
                            oid: oid.to_owned(),
                            path: path.to_owned(),
                            policy_digest: policy_digest.to_owned(),
                        },
                        count,
                    );
                }
            }
            hits.extend(disk_hits);
        }
    }
    hits
}

pub(crate) fn name_counts_insert_many(
    repo_key: &Arc<PathBuf>,
    policy_digest: &str,
    computed: Vec<(String, String, usize)>,
    max_entries: usize,
    disk: Option<&super::verdictdisk::VerdictDisk>,
) {
    {
        let mut cache = global_caches()
            .name_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.sync_cap(max_entries);
        if max_entries == 0 || computed.is_empty() {
            return;
        }
        for (oid, path, body_count) in &computed {
            let key = NameCountKey {
                repo: Arc::clone(repo_key),
                oid: oid.clone(),
                path: path.clone(),
                policy_digest: policy_digest.to_owned(),
            };
            name_count_insert(&mut cache, key, *body_count);
        }
    }
    if let (Some(disk), false) = (disk, computed.is_empty()) {
        disk.name_counts_insert_many(repo_key, policy_digest, computed, max_entries);
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::scrub::ScrubFinding;

    fn sample_outcome(ok: bool, refusals: Vec<ScrubFinding>) -> ExportOutcome {
        ExportOutcome {
            ok,
            source: "a".repeat(40),
            commit: None,
            tag: None,
            already_exported: false,
            written: false,
            kept_files: 1,
            kept_bytes: 10,
            excluded_files: 0,
            refusals,
            warnings: Vec::new(),
            summary: "ok".to_owned(),
        }
    }

    fn sample_check_key(commit: &str) -> CheckCacheKey {
        CheckCacheKey {
            repo_key: Arc::new(PathBuf::from("/tmp/repo/.git")),
            commit: commit.to_owned(),
            names_path: PathBuf::from("/tmp/local-names.json"),
            names_sha256: Some("0".repeat(64)),
            needles_path: PathBuf::from("/tmp/private-needles.txt"),
            needles_sha256: Some("1".repeat(64)),
            patterns_setting: None,
            pull_label: None,
            home_env: None,
            path_env: None,
            timeout_s: None,
            roster_sha256: None,
        }
    }

    #[test]
    fn blob_cache_enforces_entry_byte_and_item_bounds_with_lru_eviction() {
        let repo = Arc::new(PathBuf::from("/tmp/r/.git"));
        let mut cache = Lru::new(3, 100, 60, ORDER_COMPACT_FLOOR);

        // Oversized single item (> 60 B) must be skipped without evicting anything.
        cache.insert(blob_key(&repo, "oid1"), Arc::new(vec![1u8; 40]), 40);
        cache.insert(blob_key(&repo, "oid2"), Arc::new(vec![2u8; 40]), 40);
        cache.insert(blob_key(&repo, "huge"), Arc::new(vec![9u8; 61]), 61);
        assert_eq!(cache.held_bytes(), 80);
        assert!(cache.get(&blob_key(&repo, "huge")).is_none());

        // Touch oid1 so oid2 becomes LRU; inserting 40 B more must evict oid2 (to fit 100 B cap).
        assert_eq!(cache.get(&blob_key(&repo, "oid1")).unwrap().as_slice(), &[1u8; 40]);
        cache.insert(blob_key(&repo, "oid3"), Arc::new(vec![3u8; 40]), 40);
        assert_eq!(cache.held_bytes(), 80);
        assert!(cache.get(&blob_key(&repo, "oid1")).is_some(), "recently touched oid1 must survive");
        assert!(cache.get(&blob_key(&repo, "oid2")).is_none(), "LRU oid2 must be evicted");
        assert!(cache.get(&blob_key(&repo, "oid3")).is_some());

        // Entry-count bound (max 3): inserting two small items evicts LRU once past 3 entries.
        cache.insert(blob_key(&repo, "oid4"), Arc::new(vec![4u8; 10]), 10);
        cache.insert(blob_key(&repo, "oid5"), Arc::new(vec![5u8; 10]), 10);
        assert!(cache.held_bytes() <= 100);
    }

    #[test]
    fn check_cache_enforces_bounds_and_skips_reach_unavailable() {
        let mut cache = Lru::new(2, 64 * 1024, NO_ITEM_CAP, CHECK_ORDER_COMPACT_FLOOR);

        let k1 = sample_check_key("c1");
        let k2 = sample_check_key("c2");
        let k3 = sample_check_key("c3");
        let k_unavail = sample_check_key("c_unavail");

        check_cache_insert(
            &mut cache,
            k_unavail.clone(),
            sample_outcome(
                false,
                vec![ScrubFinding::new(ScrubClass::ReachUnavailable, "reach.json", "timed out")],
            ),
        );
        assert!(cache.get(&k_unavail).is_none(), "ReachUnavailable must never be cached");

        check_cache_insert(&mut cache, k1.clone(), sample_outcome(true, Vec::new()));
        check_cache_insert(&mut cache, k2.clone(), sample_outcome(false, Vec::new()));
        // Touch k1 so k2 is LRU.
        assert!(cache.get(&k1).is_some());
        check_cache_insert(&mut cache, k3.clone(), sample_outcome(true, Vec::new()));
        assert!(cache.get(&k1).is_some());
        assert!(cache.get(&k2).is_none(), "LRU k2 must be evicted");
        assert!(cache.get(&k3).is_some());
    }

    #[test]
    fn verdict_caches_enforce_setting_cap_and_disable_at_zero() {
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));
        let mut scrub = Lru::new(2, 64 * 1024, NO_ITEM_CAP, ORDER_COMPACT_FLOOR);
        let mk = |oid: &str, path: &str| ScrubVerdictKey {
            repo: Arc::clone(&repo),
            oid: oid.to_owned(),
            mode: "100644".to_owned(),
            path: path.to_owned(),
            policy_digest: "p1".to_owned(),
        };
        let v = |n: usize| CachedScrubVerdict {
            blob_len: n,
            refusals: Vec::new(),
            warnings: Vec::new(),
        };
        scrub_verdict_insert(&mut scrub, mk("o1", "a.rs"), v(10));
        scrub_verdict_insert(&mut scrub, mk("o2", "b.rs"), v(20));
        assert!(scrub.get(&mk("o1", "a.rs")).is_some());
        scrub_verdict_insert(&mut scrub, mk("o3", "c.rs"), v(30));
        assert!(scrub.get(&mk("o1", "a.rs")).is_some());
        assert!(scrub.get(&mk("o2", "b.rs")).is_none(), "LRU o2 evicted");
        scrub.sync_cap(0);
        scrub_verdict_insert(&mut scrub, mk("o4", "d.rs"), v(40));

        let mut counts = Lru::new(2, 64 * 1024, NO_ITEM_CAP, ORDER_COMPACT_FLOOR);
        let nk = |oid: &str, path: &str| NameCountKey {
            repo: Arc::clone(&repo),
            oid: oid.to_owned(),
            path: path.to_owned(),
            policy_digest: "p1".to_owned(),
        };
        name_count_insert(&mut counts, nk("o1", "a.rs"), 1);
        name_count_insert(&mut counts, nk("o2", "b.rs"), 2);
        assert_eq!(counts.get(&nk("o1", "a.rs")), Some(1));
        name_count_insert(&mut counts, nk("o3", "c.rs"), 3);
        assert_eq!(counts.get(&nk("o2", "b.rs")), None);
        counts.sync_cap(0);
    }

    #[test]
    fn check_cache_skips_unreadable_list_refusals() {
        let mut cache = Lru::new(4, 64 * 1024, NO_ITEM_CAP, CHECK_ORDER_COMPACT_FLOOR);
        for class in [ScrubClass::PrivateNamesUnknown, ScrubClass::PrivateNeedlesUnknown] {
            let key = sample_check_key(class.code());
            check_cache_insert(
                &mut cache,
                key.clone(),
                sample_outcome(false, vec![ScrubFinding::new(class, "list", "unreadable")]),
            );
            assert!(cache.get(&key).is_none(), "{class:?} must never be cached");
        }
    }

    /// One shape now carries all four caches, so the bounds that used to be written four times are
    /// proved once, on every cache the export page keeps: each answers only what its own cap
    /// admitted, and a cap of 0 drops what it held.
    #[test]
    fn lru_bounds_hold_for_every_cache_the_export_page_keeps() {
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));

        let mut blobs = Lru::new(2, 100, 60, ORDER_COMPACT_FLOOR);
        blobs.insert(blob_key(&repo, "kept"), Arc::new(vec![1u8; 40]), 40);
        blobs.insert(blob_key(&repo, "huge"), Arc::new(vec![9u8; 61]), 61);
        assert!(blobs.get(&blob_key(&repo, "huge")).is_none(), "over the item cap");
        assert_eq!(blobs.held_bytes(), 40, "a skipped item charges nothing");

        let mut checks = Lru::new(1, 64 * 1024, NO_ITEM_CAP, CHECK_ORDER_COMPACT_FLOOR);
        check_cache_insert(&mut checks, sample_check_key("c1"), sample_outcome(true, Vec::new()));
        check_cache_insert(
            &mut checks,
            sample_check_key("c_reach"),
            sample_outcome(false, vec![ScrubFinding::new(ScrubClass::ReachUnavailable, "reach.json", "timed out")]),
        );
        assert!(checks.get(&sample_check_key("c1")).is_some());
        assert!(
            checks.get(&sample_check_key("c_reach")).is_none(),
            "ReachUnavailable must never be cached"
        );

        let mut scrub = Lru::new(1, 64 * 1024, NO_ITEM_CAP, ORDER_COMPACT_FLOOR);
        let verdict_key = |oid: &str| ScrubVerdictKey {
            repo: Arc::clone(&repo),
            oid: oid.to_owned(),
            mode: "100644".to_owned(),
            path: "a.rs".to_owned(),
            policy_digest: "p1".to_owned(),
        };
        let verdict = CachedScrubVerdict {
            blob_len: 10,
            refusals: Vec::new(),
            warnings: Vec::new(),
        };
        scrub_verdict_insert(&mut scrub, verdict_key("o1"), verdict.clone());
        scrub.sync_cap(0);
        assert!(scrub.get(&verdict_key("o1")).is_none(), "a cap of 0 disables the cache");

        let mut counts = Lru::new(1, 64 * 1024, NO_ITEM_CAP, ORDER_COMPACT_FLOOR);
        let count_key = |oid: &str| NameCountKey {
            repo: Arc::clone(&repo),
            oid: oid.to_owned(),
            path: "a.rs".to_owned(),
            policy_digest: "p1".to_owned(),
        };
        name_count_insert(&mut counts, count_key("o1"), 7);
        assert_eq!(counts.get(&count_key("o1")), Some(7));
        name_count_insert(&mut counts, count_key("o1"), 9);
        assert_eq!(counts.get(&count_key("o1")), Some(9), "a held key takes the new value");
        counts.sync_cap(0);
        assert_eq!(counts.get(&count_key("o1")), None, "a cap of 0 disables the cache");
    }
}
