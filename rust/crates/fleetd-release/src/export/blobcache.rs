//! Bounded process-local caches for certified export blob reads and check outcomes.
//!
//! Git blob OIDs are content-addressed and immutable within a repository object store, so caching
//! `(repo_common_dir, oid) -> Arc<Vec<u8>>` eliminates redundant `git cat-file --batch` streaming
//! across consecutive export checks without any staleness hazard. `CheckCache` additionally caches
//! deterministic `ExportMode::Check` outcomes (when no target bare repository is audited) keyed on
//! every input that can alter the result, including content digests of the operator names and
//! needles tables.
//!
//! Both caches enforce strict entry and byte bounds and report live readings to `fleetd-release`'s
//! heap census via non-blocking `fleetd_infra::heap::Reading::read`.

use super::scrub::{CachedScrubVerdict, LoadedListRaw, ScrubClass};
use super::{stream_git_objects, ExportOptions, ExportOutcome, ResourceLimits};
use crate::ReleaseError;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use fleetd_infra::heap::Reading;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::mem::size_of;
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
/// Secondary byte ceiling per verdict cache (16 MiB) so heap census carries a finite byte bound.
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

type BlobHits = Vec<(String, Arc<Vec<u8>>)>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BlobKey {
    repo: Arc<PathBuf>,
    oid: String,
}

struct BlobSlot {
    bytes: Arc<Vec<u8>>,
    stamp: u64,
}

/// Strictly bounded LRU mapping `(repo_common_dir, blob_oid) -> Arc<Vec<u8>>`.
pub(crate) struct BlobCache {
    entries: HashMap<BlobKey, BlobSlot>,
    order: VecDeque<(BlobKey, u64)>,
    seq: u64,
    held_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    max_item_bytes: usize,
}

impl BlobCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize, max_item_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            seq: 0,
            held_bytes: 0,
            max_entries,
            max_bytes,
            max_item_bytes,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn held_bytes(&self) -> usize {
        self.held_bytes
    }

    /// O(1) heap estimate: exact payload bytes plus map and LRU queue overhead.
    pub(crate) fn heap_bytes(&self) -> usize {
        let map_overhead = self.entries.capacity().saturating_mul(size_of::<(BlobKey, BlobSlot)>() + 64);
        let queue_overhead = self.order.capacity().saturating_mul(size_of::<(BlobKey, u64)>() + 48);
        self.held_bytes
            .saturating_add(map_overhead)
            .saturating_add(queue_overhead)
    }

    fn next_stamp(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn compact_order_if_needed(&mut self) {
        let limit = self.entries.len().saturating_mul(2).max(256);
        if self.order.len() > limit {
            self.order
                .retain(|(k, g)| self.entries.get(k).is_some_and(|s| s.stamp == *g));
        }
    }

    pub(crate) fn get(&mut self, repo: &Arc<PathBuf>, oid: &str) -> Option<Arc<Vec<u8>>> {
        let key = BlobKey { repo: Arc::clone(repo), oid: oid.to_owned() };
        let stamp = self.next_stamp();
        let bytes = {
            let slot = self.entries.get_mut(&key)?;
            slot.stamp = stamp;
            Arc::clone(&slot.bytes)
        };
        self.order.push_back((key, stamp));
        self.compact_order_if_needed();
        Some(bytes)
    }

    pub(crate) fn get_many(
        &mut self,
        repo: &Arc<PathBuf>,
        oids: &BTreeSet<String>,
    ) -> (BlobHits, BTreeSet<String>) {
        let mut hits = Vec::new();
        let mut misses = BTreeSet::new();
        for oid in oids {
            match self.get(repo, oid) {
                Some(bytes) => hits.push((oid.clone(), bytes)),
                None => {
                    misses.insert(oid.clone());
                }
            }
        }
        (hits, misses)
    }

    pub(crate) fn insert(&mut self, repo: &Arc<PathBuf>, oid: String, bytes: Arc<Vec<u8>>) {
        let len = bytes.len();
        if self.max_entries == 0 || len > self.max_item_bytes || len > self.max_bytes {
            return;
        }
        let key = BlobKey { repo: Arc::clone(repo), oid };
        let stamp = self.next_stamp();
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.stamp = stamp;
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
            return;
        }
        while self.entries.len() >= self.max_entries
            || self.held_bytes.saturating_add(len) > self.max_bytes
        {
            let Some((evict_key, evict_stamp)) = self.order.pop_front() else {
                break;
            };
            if self.entries.get(&evict_key).is_some_and(|s| s.stamp == evict_stamp) {
                if let Some(removed) = self.entries.remove(&evict_key) {
                    self.held_bytes = self.held_bytes.saturating_sub(removed.bytes.len());
                }
            }
        }
        if self.entries.len() < self.max_entries && self.held_bytes.saturating_add(len) <= self.max_bytes {
            self.held_bytes = self.held_bytes.saturating_add(len);
            self.entries.insert(key.clone(), BlobSlot { bytes, stamp });
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
        }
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

struct CheckSlot {
    outcome: ExportOutcome,
    approx_bytes: usize,
    stamp: u64,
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

/// Strictly bounded LRU mapping `CheckCacheKey -> ExportOutcome`.
pub(crate) struct CheckCache {
    entries: HashMap<CheckCacheKey, CheckSlot>,
    order: VecDeque<(CheckCacheKey, u64)>,
    seq: u64,
    held_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl CheckCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            seq: 0,
            held_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let map_overhead = self.entries.capacity().saturating_mul(size_of::<(CheckCacheKey, CheckSlot)>() + 128);
        let queue_overhead = self.order.capacity().saturating_mul(size_of::<(CheckCacheKey, u64)>() + 64);
        self.held_bytes
            .saturating_add(map_overhead)
            .saturating_add(queue_overhead)
    }

    fn next_stamp(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn compact_order_if_needed(&mut self) {
        let limit = self.entries.len().saturating_mul(2).max(64);
        if self.order.len() > limit {
            self.order
                .retain(|(k, g)| self.entries.get(k).is_some_and(|s| s.stamp == *g));
        }
    }

    pub(crate) fn get(&mut self, key: &CheckCacheKey) -> Option<ExportOutcome> {
        let stamp = self.next_stamp();
        let outcome = {
            let slot = self.entries.get_mut(key)?;
            slot.stamp = stamp;
            slot.outcome.clone()
        };
        self.order.push_back((key.clone(), stamp));
        self.compact_order_if_needed();
        Some(outcome)
    }

    pub(crate) fn insert(&mut self, key: CheckCacheKey, outcome: ExportOutcome) {
        if !is_cacheable_check_outcome(&outcome) {
            return;
        }
        let approx = outcome_approx_bytes(&outcome);
        if self.max_entries == 0 || approx > self.max_bytes {
            return;
        }
        let stamp = self.next_stamp();
        if let Some(existing) = self.entries.get_mut(&key) {
            self.held_bytes = self.held_bytes.saturating_sub(existing.approx_bytes);
            self.held_bytes = self.held_bytes.saturating_add(approx);
            existing.outcome = outcome;
            existing.approx_bytes = approx;
            existing.stamp = stamp;
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
            return;
        }
        while self.entries.len() >= self.max_entries
            || self.held_bytes.saturating_add(approx) > self.max_bytes
        {
            let Some((evict_key, evict_stamp)) = self.order.pop_front() else {
                break;
            };
            if self.entries.get(&evict_key).is_some_and(|s| s.stamp == evict_stamp) {
                if let Some(removed) = self.entries.remove(&evict_key) {
                    self.held_bytes = self.held_bytes.saturating_sub(removed.approx_bytes);
                }
            }
        }
        if self.entries.len() < self.max_entries && self.held_bytes.saturating_add(approx) <= self.max_bytes {
            self.held_bytes = self.held_bytes.saturating_add(approx);
            self.entries.insert(
                key.clone(),
                CheckSlot {
                    outcome,
                    approx_bytes: approx,
                    stamp,
                },
            );
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
        }
    }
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

struct ScrubVerdictSlot {
    verdict: CachedScrubVerdict,
    approx_bytes: usize,
    stamp: u64,
}

/// Strictly bounded LRU mapping `(repo, oid, mode, path, policy_digest) -> CachedScrubVerdict`.
pub(crate) struct ScrubVerdictCache {
    entries: HashMap<ScrubVerdictKey, ScrubVerdictSlot>,
    order: VecDeque<(ScrubVerdictKey, u64)>,
    seq: u64,
    held_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl ScrubVerdictCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            seq: 0,
            held_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn bound_entries(&self) -> usize {
        self.max_entries
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let map_overhead = self
            .entries
            .capacity()
            .saturating_mul(size_of::<(ScrubVerdictKey, ScrubVerdictSlot)>() + 64);
        let queue_overhead = self
            .order
            .capacity()
            .saturating_mul(size_of::<(ScrubVerdictKey, u64)>() + 48);
        self.held_bytes
            .saturating_add(map_overhead)
            .saturating_add(queue_overhead)
    }

    fn next_stamp(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn compact_order_if_needed(&mut self) {
        let limit = self.entries.len().saturating_mul(2).max(256);
        if self.order.len() > limit {
            self.order
                .retain(|(k, g)| self.entries.get(k).is_some_and(|s| s.stamp == *g));
        }
    }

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

    pub(crate) fn sync_cap(&mut self, max_entries: usize) {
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

    pub(crate) fn get(&mut self, key: &ScrubVerdictKey) -> Option<CachedScrubVerdict> {
        if self.max_entries == 0 {
            return None;
        }
        let stamp = self.next_stamp();
        let verdict = {
            let slot = self.entries.get_mut(key)?;
            slot.stamp = stamp;
            slot.verdict.clone()
        };
        self.order.push_back((key.clone(), stamp));
        self.compact_order_if_needed();
        Some(verdict)
    }

    pub(crate) fn insert(&mut self, key: ScrubVerdictKey, verdict: CachedScrubVerdict) {
        let approx = verdict_approx_bytes(&key, &verdict);
        if self.max_entries == 0 || approx > self.max_bytes {
            return;
        }
        let stamp = self.next_stamp();
        if let Some(existing) = self.entries.get_mut(&key) {
            self.held_bytes = self.held_bytes.saturating_sub(existing.approx_bytes);
            self.held_bytes = self.held_bytes.saturating_add(approx);
            existing.verdict = verdict;
            existing.approx_bytes = approx;
            existing.stamp = stamp;
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
            return;
        }
        while self.entries.len() >= self.max_entries
            || self.held_bytes.saturating_add(approx) > self.max_bytes
        {
            if !self.evict_one() {
                break;
            }
        }
        if self.entries.len() < self.max_entries && self.held_bytes.saturating_add(approx) <= self.max_bytes {
            self.held_bytes = self.held_bytes.saturating_add(approx);
            self.entries.insert(
                key.clone(),
                ScrubVerdictSlot { verdict, approx_bytes: approx, stamp },
            );
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
        }
    }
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

struct NameCountSlot {
    body_count: usize,
    approx_bytes: usize,
    stamp: u64,
}

/// Strictly bounded LRU mapping `(repo, oid, path, policy_digest) -> body_count` for `export name-counts`.
pub(crate) struct NameCountsCache {
    entries: HashMap<NameCountKey, NameCountSlot>,
    order: VecDeque<(NameCountKey, u64)>,
    seq: u64,
    held_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl NameCountsCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            seq: 0,
            held_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn bound_entries(&self) -> usize {
        self.max_entries
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let map_overhead = self
            .entries
            .capacity()
            .saturating_mul(size_of::<(NameCountKey, NameCountSlot)>() + 48);
        let queue_overhead = self
            .order
            .capacity()
            .saturating_mul(size_of::<(NameCountKey, u64)>() + 32);
        self.held_bytes
            .saturating_add(map_overhead)
            .saturating_add(queue_overhead)
    }

    fn next_stamp(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn compact_order_if_needed(&mut self) {
        let limit = self.entries.len().saturating_mul(2).max(256);
        if self.order.len() > limit {
            self.order
                .retain(|(k, g)| self.entries.get(k).is_some_and(|s| s.stamp == *g));
        }
    }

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

    pub(crate) fn sync_cap(&mut self, max_entries: usize) {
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

    pub(crate) fn get(&mut self, key: &NameCountKey) -> Option<usize> {
        if self.max_entries == 0 {
            return None;
        }
        let stamp = self.next_stamp();
        let count = {
            let slot = self.entries.get_mut(key)?;
            slot.stamp = stamp;
            slot.body_count
        };
        self.order.push_back((key.clone(), stamp));
        self.compact_order_if_needed();
        Some(count)
    }

    pub(crate) fn insert(&mut self, key: NameCountKey, body_count: usize) {
        let approx = name_count_approx_bytes(&key);
        if self.max_entries == 0 || approx > self.max_bytes {
            return;
        }
        let stamp = self.next_stamp();
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.body_count = body_count;
            existing.stamp = stamp;
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
            return;
        }
        while self.entries.len() >= self.max_entries
            || self.held_bytes.saturating_add(approx) > self.max_bytes
        {
            if !self.evict_one() {
                break;
            }
        }
        if self.entries.len() < self.max_entries && self.held_bytes.saturating_add(approx) <= self.max_bytes {
            self.held_bytes = self.held_bytes.saturating_add(approx);
            self.entries.insert(
                key.clone(),
                NameCountSlot { body_count, approx_bytes: approx, stamp },
            );
            self.order.push_back((key, stamp));
            self.compact_order_if_needed();
        }
    }
}

struct ExportCaches {
    blobs: Mutex<BlobCache>,
    checks: Mutex<CheckCache>,
    scrub_verdicts: Mutex<ScrubVerdictCache>,
    name_counts: Mutex<NameCountsCache>,
}

static GLOBAL_CACHES: OnceLock<ExportCaches> = OnceLock::new();

fn global_caches() -> &'static ExportCaches {
    GLOBAL_CACHES.get_or_init(|| ExportCaches {
        blobs: Mutex::new(BlobCache::new(
            BLOB_CACHE_MAX_ENTRIES,
            BLOB_CACHE_MAX_BYTES,
            BLOB_CACHE_MAX_ITEM_BYTES,
        )),
        checks: Mutex::new(CheckCache::new(CHECK_CACHE_MAX_ENTRIES, CHECK_CACHE_MAX_BYTES)),
        scrub_verdicts: Mutex::new(ScrubVerdictCache::new(
            VERDICT_CACHE_DEFAULT_ENTRIES,
            VERDICT_CACHE_MAX_BYTES,
        )),
        name_counts: Mutex::new(NameCountsCache::new(
            VERDICT_CACHE_DEFAULT_ENTRIES,
            VERDICT_CACHE_MAX_BYTES,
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
        cache.get_many(repo_key, oids)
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
            cache.insert(repo_key, oid, shared);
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
    cache.insert(key.clone(), disk_hit.clone());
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
        cache.insert(key.clone(), outcome.clone());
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
                    cache.insert(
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
            cache.insert(key, verdict.clone());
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
                    cache.insert(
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
            cache.insert(key, *body_count);
        }
    }
    if let (Some(disk), false) = (disk, computed.is_empty()) {
        disk.name_counts_insert_many(repo_key, policy_digest, computed, max_entries);
    }
}

/// Non-blocking heap census readings for all process-local export caches.
pub(crate) fn census() -> Vec<Reading> {
    let blob_reading = Reading::new(
        "release.export.blob_cache",
        "export/blobcache.rs:BlobCache::entries",
        "export.blob_cache_max_entries_and_bytes",
    )
    .bound(BLOB_CACHE_MAX_ENTRIES)
    .bound_bytes(BLOB_CACHE_MAX_BYTES as u64);
    let check_reading = Reading::new(
        "release.export.check_cache",
        "export/blobcache.rs:CheckCache::entries",
        "export.check_cache_max_entries_and_bytes",
    )
    .bound(CHECK_CACHE_MAX_ENTRIES)
    .bound_bytes(CHECK_CACHE_MAX_BYTES as u64);
    let scrub_verdict_reading = Reading::new(
        "release.export.scrub_verdict_cache",
        "export/blobcache.rs:ScrubVerdictCache::entries",
        K_VERDICT_CACHE_ENTRIES,
    )
    .bound(VERDICT_CACHE_DEFAULT_ENTRIES)
    .bound_bytes(VERDICT_CACHE_MAX_BYTES as u64);
    let name_counts_reading = Reading::new(
        "release.export.name_counts_cache",
        "export/blobcache.rs:NameCountsCache::entries",
        K_VERDICT_CACHE_ENTRIES,
    )
    .bound(VERDICT_CACHE_DEFAULT_ENTRIES)
    .bound_bytes(VERDICT_CACHE_MAX_BYTES as u64);
    let Some(caches) = GLOBAL_CACHES.get() else {
        return vec![
            blob_reading.entries(0).bytes(0),
            check_reading.entries(0).bytes(0),
            scrub_verdict_reading.entries(0).bytes(0),
            name_counts_reading.entries(0).bytes(0),
        ];
    };
    vec![
        blob_reading.read(&caches.blobs, |r, c| r.entries(c.len()).bytes(c.heap_bytes() as u64)),
        check_reading.read(&caches.checks, |r, c| r.entries(c.len()).bytes(c.heap_bytes() as u64)),
        scrub_verdict_reading.read(&caches.scrub_verdicts, |r, c| {
            r.bound(c.bound_entries())
                .entries(c.len())
                .bytes(c.heap_bytes() as u64)
        }),
        name_counts_reading.read(&caches.name_counts, |r, c| {
            r.bound(c.bound_entries())
                .entries(c.len())
                .bytes(c.heap_bytes() as u64)
        }),
    ]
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
        let mut cache = BlobCache::new(3, 100, 60);

        // Oversized single item (> 60 B) must be skipped without evicting anything.
        cache.insert(&repo, "oid1".into(), Arc::new(vec![1u8; 40]));
        cache.insert(&repo, "oid2".into(), Arc::new(vec![2u8; 40]));
        cache.insert(&repo, "huge".into(), Arc::new(vec![9u8; 61]));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.held_bytes(), 80);
        assert!(cache.get(&repo, "huge").is_none());

        // Touch oid1 so oid2 becomes LRU; inserting 40 B more must evict oid2 (to fit 100 B cap).
        assert_eq!(cache.get(&repo, "oid1").unwrap().as_slice(), &[1u8; 40]);
        cache.insert(&repo, "oid3".into(), Arc::new(vec![3u8; 40]));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.held_bytes(), 80);
        assert!(cache.get(&repo, "oid1").is_some(), "recently touched oid1 must survive");
        assert!(cache.get(&repo, "oid2").is_none(), "LRU oid2 must be evicted");
        assert!(cache.get(&repo, "oid3").is_some());

        // Entry-count bound (max 3): inserting two small items evicts LRU once past 3 entries.
        cache.insert(&repo, "oid4".into(), Arc::new(vec![4u8; 10]));
        assert_eq!(cache.len(), 3);
        cache.insert(&repo, "oid5".into(), Arc::new(vec![5u8; 10]));
        assert_eq!(cache.len(), 3);
        assert!(cache.held_bytes() <= 100);
    }

    #[test]
    fn check_cache_enforces_bounds_and_skips_reach_unavailable() {
        let mut cache = CheckCache::new(2, 64 * 1024);

        let k1 = sample_check_key("c1");
        let k2 = sample_check_key("c2");
        let k3 = sample_check_key("c3");
        let k_unavail = sample_check_key("c_unavail");

        cache.insert(
            k_unavail.clone(),
            sample_outcome(
                false,
                vec![ScrubFinding::new(ScrubClass::ReachUnavailable, "reach.json", "timed out")],
            ),
        );
        assert!(cache.get(&k_unavail).is_none(), "ReachUnavailable must never be cached");

        cache.insert(k1.clone(), sample_outcome(true, Vec::new()));
        cache.insert(k2.clone(), sample_outcome(false, Vec::new()));
        // Touch k1 so k2 is LRU.
        assert!(cache.get(&k1).is_some());
        cache.insert(k3.clone(), sample_outcome(true, Vec::new()));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&k1).is_some());
        assert!(cache.get(&k2).is_none(), "LRU k2 must be evicted");
        assert!(cache.get(&k3).is_some());
    }

    #[test]
    fn heap_census_reports_both_bounded_export_caches() {
        let readings = crate::heap_census();
        let owners: Vec<&str> = readings.iter().map(|r| r.owner.as_str()).collect();
        assert!(owners.contains(&"release.export.blob_cache"), "{owners:?}");
        assert!(owners.contains(&"release.export.check_cache"), "{owners:?}");
        assert!(owners.contains(&"release.export.scrub_verdict_cache"), "{owners:?}");
        assert!(owners.contains(&"release.export.name_counts_cache"), "{owners:?}");
        for r in &readings {
            assert_ne!(r.bound_kind, fleetd_infra::heap::UNBOUNDED, "{r:?}");
            assert!(r.bound.is_some(), "{r:?}");
            assert!(r.bound_bytes.is_some(), "{r:?}");
        }
    }

    #[test]
    fn verdict_caches_enforce_setting_cap_and_disable_at_zero() {
        let repo = Arc::new(PathBuf::from("/tmp/repo/.git"));
        let mut scrub = ScrubVerdictCache::new(2, 64 * 1024);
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
        scrub.insert(mk("o1", "a.rs"), v(10));
        scrub.insert(mk("o2", "b.rs"), v(20));
        assert!(scrub.get(&mk("o1", "a.rs")).is_some());
        scrub.insert(mk("o3", "c.rs"), v(30));
        assert_eq!(scrub.len(), 2);
        assert!(scrub.get(&mk("o1", "a.rs")).is_some());
        assert!(scrub.get(&mk("o2", "b.rs")).is_none(), "LRU o2 evicted");
        scrub.sync_cap(0);
        assert_eq!(scrub.len(), 0);
        scrub.insert(mk("o4", "d.rs"), v(40));
        assert_eq!(scrub.len(), 0, "cap 0 disables scrub verdict caching");

        let mut counts = NameCountsCache::new(2, 64 * 1024);
        let nk = |oid: &str, path: &str| NameCountKey {
            repo: Arc::clone(&repo),
            oid: oid.to_owned(),
            path: path.to_owned(),
            policy_digest: "p1".to_owned(),
        };
        counts.insert(nk("o1", "a.rs"), 1);
        counts.insert(nk("o2", "b.rs"), 2);
        assert_eq!(counts.get(&nk("o1", "a.rs")), Some(1));
        counts.insert(nk("o3", "c.rs"), 3);
        assert_eq!(counts.len(), 2);
        assert_eq!(counts.get(&nk("o2", "b.rs")), None);
        counts.sync_cap(0);
        assert_eq!(counts.len(), 0);
    }

    #[test]
    fn check_cache_skips_unreadable_list_refusals() {
        let mut cache = CheckCache::new(4, 64 * 1024);
        for class in [ScrubClass::PrivateNamesUnknown, ScrubClass::PrivateNeedlesUnknown] {
            let key = sample_check_key(class.code());
            cache.insert(
                key.clone(),
                sample_outcome(false, vec![ScrubFinding::new(class, "list", "unreadable")]),
            );
            assert!(cache.get(&key).is_none(), "{class:?} must never be cached");
        }
    }
}
