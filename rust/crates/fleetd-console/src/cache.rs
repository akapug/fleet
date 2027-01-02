//! Bounded TTL page cache, RAII post-write invalidation, page latency metrics (`page_times`),
//! and HTML weight/budget enforcement (`page_weight` / `over_budget`).

use crate::backing::PageData;
use crate::registry::{ACTUATOR_ROUTES, CHAT_ROUTES, DECIDE_ROUTES, EXPERT_ROUTES, LAND_VETO_ROUTES};
use crate::settings::{ConsoleSettings, PageBudgets};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

/// A held page read. Every draw shares the one the cache holds: `clone` copies a pointer, and only a draw that
/// writes to its data (a request's own controls) copies the read.
#[derive(Clone, Debug)]
pub struct Held(Arc<PageData>);

impl Held {
    /// The read itself, copied only while another holder shares it.
    pub fn into_inner(self) -> PageData { Arc::unwrap_or_clone(self.0) }

    /// Whether two handles share the exact same underlying cached `PageData` allocation.
    pub(crate) fn ptr_eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }

    /// The read itself without moving the handle: the Arc clones, the `PageData` never copies.
    pub fn clone_held(&self) -> Self { Self(self.0.clone()) }
}

impl From<PageData> for Held {
    fn from(data: PageData) -> Self { Self(Arc::new(data)) }
}

impl Serialize for Held {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> { self.0.as_ref().serialize(s) }
}

impl std::ops::Deref for Held {
    type Target = PageData;
    fn deref(&self) -> &PageData { &self.0 }
}

impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut PageData { Arc::make_mut(&mut self.0) }
}

/// Compact core SWR pages kept warm across idle sweeps while under [`CORE_IDLE_KEEP_MAX_BYTES`]
/// (used by `/home`'s `going()`, `/chat`'s `count_presence()`, and start-seeded `/landed`), and each project's places
/// (`team:PROJECT`, http.rs held_chart): dropped after a quiet quarter of an hour, the next draw read them itself.
const CORE_IDLE_KEEP_KEYS: &[&str] = &["seats", "home", "landed"];
const CORE_IDLE_KEEP_MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
struct MemoEntry {
    key: String,
    data: Held,
    hidden: Option<Held>,
    filled_at: Instant,
    accessed_at: Instant,
    hidden_accessed_at: Option<Instant>,
    read_at: Option<UtcTimestamp>,
    approx_bytes: usize,
    hidden_bytes: usize,
    reread: bool,
    generation: u64,
}

impl MemoEntry {
    fn total_bytes(&self) -> usize { self.approx_bytes.saturating_add(self.hidden_bytes) }
}

#[derive(Clone, Debug)]
struct JsonCacheEntry {
    cache_key: (String, bool),
    generation: u64,
    status: u16,
    body: Vec<u8>,
    accessed_at: Instant,
}

#[derive(Default)]
struct Pruned {
    memo: Vec<MemoEntry>,
    hidden: Vec<Held>,
    json: Vec<JsonCacheEntry>,
}

impl Drop for Pruned {
    fn drop(&mut self) {
        let freed = (std::mem::take(&mut self.memo), std::mem::take(&mut self.hidden), std::mem::take(&mut self.json));
        if freed.0.is_empty() && freed.1.is_empty() { return; }
        // No thread to be had: freed here, as before.
        let _ = std::thread::Builder::new().name("console-prune".into()).spawn(move || drop(freed));
    }
}

struct ColdFlight {
    started_at: SystemTime,
    waiters: AtomicUsize,
    result: Mutex<Option<Option<(Held, u64)>>>,
    cond: Condvar,
}

impl ColdFlight {
    fn new() -> Self {
        Self {
            started_at: SystemTime::now(),
            waiters: AtomicUsize::new(0),
            result: Mutex::new(None),
            cond: Condvar::new(),
        }
    }

    fn finish(&self, outcome: Option<(Held, u64)>) {
        let mut res = lock(&self.result);
        if res.is_none() {
            *res = Some(outcome);
            self.cond.notify_all();
        }
    }
}

struct ColdWaiterGuard<'a>(&'a ColdFlight);
impl Drop for ColdWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

/// RAII guard for the single leader computing a cold miss on [`PageCache`].
/// Calling [`Self::commit`] atomically publishes the entry to the cache and wakes all coalesced waiters;
/// dropping without committing cancels the flight so waiters retry cleanly instead of deadlocking.
pub(crate) struct ColdFillGuard<'a> {
    cache: &'a PageCache,
    key: String,
    slot: Option<Arc<ColdFlight>>,
}

impl ColdFillGuard<'_> {
    /// Atomically publish `data` into the cache (unless invalidated while in flight), clear the in-flight
    /// marker, and wake every waiter that coalesced onto this cold miss.
    pub(crate) fn commit(mut self, data: impl Into<Held>) -> u64 {
        let Some(slot) = self.slot.take() else { return 0; };
        let data = data.into();
        let (approx_bytes, kept) = (estimate_page_bytes(&self.key, &data).max(64), self.cache.is_kept(&self.key));
        let (published, pruned) = {
            let mut st = lock(&self.cache.state);
            let now = Instant::now();
            let pruned = self.cache.prune_idle_locked(&mut st, now);
            let active = st.cold_flights.get(&self.key).is_some_and(|s| Arc::ptr_eq(s, &slot));
            let published = if active {
                st.inflight.remove(&self.key);
                st.cold_flights.remove(&self.key);
                let gen = self.cache.put_locked(&mut st, self.key.clone(), data.clone(), approx_bytes, kept);
                Some((data, gen))
            } else {
                None
            };
            (published, pruned)
        };
        drop(pruned);
        self.cache.fill_done.notify_all();
        let gen = published.as_ref().map_or(0, |(_, g)| *g);
        slot.finish(published);
        gen
    }
}

impl Drop for ColdFillGuard<'_> {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else { return; };
        {
            let mut st = lock(&self.cache.state);
            if st.cold_flights.get(&self.key).is_some_and(|s| Arc::ptr_eq(s, &slot)) {
                st.cold_flights.remove(&self.key);
            }
        }
        slot.finish(None);
    }
}

#[derive(Clone, Copy, Debug)]
struct InflightEntry {
    claim: u64,
    started_at: SystemTime,
}

struct CacheState {
    memo: VecDeque<MemoEntry>,
    memo_bytes: usize,
    next_gen: u64,
    inflight: BTreeMap<String, InflightEntry>,
    cold_flights: BTreeMap<String, Arc<ColdFlight>>,
    next_claim: u64,
    json: VecDeque<JsonCacheEntry>,
    json_bytes: usize,
}

/// Outcome of looking up a held page in [`PageCache`] with cold-miss single-flight coalescing.
pub(crate) enum ColdLookup<'a> {
    /// Entry is present and within TTL (or resolved by joining a concurrent cold leader).
    Fresh(Held, u64),
    /// Entry is present past TTL; serve immediately and refresh off-request when `claim` is `Some`.
    Stale {
        data: Held,
        generation: u64,
        claim: Option<u64>,
    },
    /// Entry is absent and this caller leads the cold fill for `key`; call [`ColdFillGuard::commit`].
    Lead(ColdFillGuard<'a>),
    /// Entry is absent and no leader was claimed (`ttl_s <= 0`, or `can_lead == false` with no active leader).
    Miss,
}

/// Outcome of looking up a held page in [`PageCache`] for stale-while-revalidate serving.
pub enum CacheLookup {
    /// Entry is present and within TTL; serve immediately with no fill.
    Fresh(Held, u64),
    /// Entry is present past TTL; serve immediately and refresh off-request when `claim` is `Some`.
    Stale {
        data: Held,
        generation: u64,
        claim: Option<u64>,
    },
    /// Entry is absent or caching is disabled (`ttl_s <= 0`).
    Miss,
}

/// Bounded TTL cache for console page reads and encoded `?format=json` payloads.
pub struct PageCache {
    max_entries: usize,
    max_memo_bytes: usize,
    max_json_bytes: usize,
    memo_idle: Option<std::time::Duration>,
    memo_hidden_idle: Option<std::time::Duration>,
    kept_prefixes: Vec<String>,
    state: Mutex<CacheState>,
    fill_done: Condvar,
    /// The Guards page's census of refusals, read beside its draws (estate_readers::read_guards).
    pub(crate) census: Kept<crate::estate_readers::Census>,
}

use fleetd_infra::heap::locked as lock;

fn key_matches(key: &str, wanted: &BTreeSet<&str>) -> bool {
    wanted.iter().any(|k| key == *k || key.strip_prefix(*k).is_some_and(|r| r.starts_with(':')))
}

impl CacheState {
    fn claim(&mut self, key: &str) -> Option<u64> {
        if self.inflight.contains_key(key) { return None; }
        let id = self.next_claim;
        self.next_claim = id.saturating_add(1);
        self.inflight.insert(key.to_owned(), InflightEntry { claim: id, started_at: SystemTime::now() });
        Some(id)
    }

    fn promote_memo(&mut self, pos: usize, now: Instant) -> Option<(Held, u64)> {
        let mut entry = self.memo.remove(pos)?;
        entry.reread = true;
        entry.accessed_at = now;
        let out = (entry.data.clone(), entry.generation);
        self.memo.push_back(entry);
        Some(out)
    }

    fn remove_memo_at(&mut self, pos: usize) -> Option<MemoEntry> {
        let old = self.memo.remove(pos)?;
        self.memo_bytes = self.memo_bytes.saturating_sub(old.total_bytes());
        Some(old)
    }

    fn drop_memo(&mut self, mut pred: impl FnMut(&MemoEntry) -> bool) {
        let bytes = &mut self.memo_bytes;
        self.memo.retain(|e| {
            if pred(e) {
                *bytes = bytes.saturating_sub(e.total_bytes());
                false
            } else {
                true
            }
        });
    }

    fn remove_json_at(&mut self, pos: usize) -> Option<JsonCacheEntry> {
        let old = self.json.remove(pos)?;
        self.json_bytes = self.json_bytes.saturating_sub(old.body.len());
        Some(old)
    }

    fn drop_json(&mut self, mut pred: impl FnMut(&JsonCacheEntry) -> bool) {
        let bytes = &mut self.json_bytes;
        self.json.retain(|e| {
            if pred(e) {
                *bytes = bytes.saturating_sub(e.body.len());
                false
            } else {
                true
            }
        });
    }
}

impl PageCache {
    pub fn from_settings(settings: &ConsoleSettings) -> Self {
        let opt_ttl = |s: f64| (s.is_finite() && s > 0.0).then(|| fleetd_infra::time::safe_duration_secs(s));
        Self {
            max_entries: settings.max_memo_entries.max(1),
            max_memo_bytes: settings.memo_max_bytes.max(1024),
            max_json_bytes: settings.json_cache_max_bytes.max(1024),
            memo_idle: opt_ttl(settings.memo_idle_s),
            memo_hidden_idle: opt_ttl(settings.memo_hidden_idle_s),
            kept_prefixes: settings.memo_kept_prefixes.clone(),
            state: Mutex::new(CacheState {
                memo: VecDeque::new(), memo_bytes: 0, next_gen: 1,
                inflight: BTreeMap::new(), cold_flights: BTreeMap::new(), next_claim: 1,
                json: VecDeque::new(), json_bytes: 0,
            }),
            fill_done: Condvar::new(),
            census: Kept::default(),
        }
    }

    /// Reclaim idle `hidden` clones past `memo_hidden_idle` and untouched non-core entries / JSON payloads
    /// past `memo_idle`. Caller drops the returned [`Pruned`] outside `self.state`.
    fn prune_idle_locked(&self, st: &mut CacheState, now: Instant) -> Pruned {
        let mut pruned = Pruned::default();
        if let Some(ttl) = self.memo_hidden_idle {
            for entry in &mut st.memo {
                if entry.hidden.is_some()
                    && entry.hidden_accessed_at.is_some_and(|at| now.saturating_duration_since(at) >= ttl)
                {
                    if let Some(h) = entry.hidden.take() {
                        pruned.hidden.push(h);
                    }
                    st.memo_bytes = st.memo_bytes.saturating_sub(entry.hidden_bytes);
                    entry.hidden_bytes = 0;
                    entry.hidden_accessed_at = None;
                }
            }
        }
        if let Some(ttl) = self.memo_idle {
            let mut dropped_gens = BTreeSet::new();
            let old_memo = std::mem::take(&mut st.memo);
            let mut kept_memo = VecDeque::with_capacity(old_memo.len());
            for entry in old_memo {
                let active = now.saturating_duration_since(entry.accessed_at) < ttl
                    || st.inflight.contains_key(&entry.key)
                    || st.cold_flights.contains_key(&entry.key)
                    || ((CORE_IDLE_KEEP_KEYS.contains(&entry.key.as_str()) || entry.key.starts_with("team:"))
                        && entry.approx_bytes <= CORE_IDLE_KEEP_MAX_BYTES);
                if active {
                    kept_memo.push_back(entry);
                } else {
                    st.memo_bytes = st.memo_bytes.saturating_sub(entry.total_bytes());
                    dropped_gens.insert(entry.generation);
                    pruned.memo.push(entry);
                }
            }
            st.memo = kept_memo;

            let old_json = std::mem::take(&mut st.json);
            let mut kept_json = VecDeque::with_capacity(old_json.len());
            for entry in old_json {
                if dropped_gens.contains(&entry.generation)
                    || now.saturating_duration_since(entry.accessed_at) >= ttl
                {
                    st.json_bytes = st.json_bytes.saturating_sub(entry.body.len());
                    pruned.json.push(entry);
                } else {
                    kept_json.push_back(entry);
                }
            }
            st.json = kept_json;
        }
        pruned
    }

    /// Return a cached `(Held, generation)` if present and within `ttl_s`.
    /// A hit marks the entry as `reread` and moves it to the MRU end.
    pub fn get(&self, key: &str, ttl_s: f64) -> Option<(Held, u64)> {
        if ttl_s <= 0.0 { return None; }
        let ttl = fleetd_infra::time::safe_duration_secs(ttl_s);
        let now = Instant::now();
        let (out, pruned) = {
            let mut st = self.state.lock().ok()?;
            let pruned = self.prune_idle_locked(&mut st, now);
            let out = st
                .memo
                .iter()
                .position(|e| e.key == key)
                .filter(|&pos| st.memo[pos].filled_at.elapsed() <= ttl)
                .and_then(|pos| st.promote_memo(pos, now));
            (out, pruned)
        };
        drop(pruned);
        out
    }

    /// The held read of `key` whatever its age, and how many seconds ago it was read (a last front's own read by its own time).
    pub(crate) fn held(&self, key: &str) -> Option<(Held, u64)> {
        let filled = lock(&self.state).memo.iter().find(|e| e.key == key)?.filled_at;
        let (held, _) = self.get(key, f64::MAX)?;
        let kept_s = held.facts.get("kept_at").and_then(serde_json::Value::as_f64).map_or(0.0, |at| (now_unix_s() - at).max(0.0));
        Some((held, filled.elapsed().as_secs().max(kept_s as u64)))
    }

    pub fn lookup(&self, key: &str, ttl_s: f64) -> CacheLookup {
        if ttl_s <= 0.0 { return CacheLookup::Miss; }
        let ttl = fleetd_infra::time::safe_duration_secs(ttl_s);
        let now = Instant::now();
        let (out, pruned) = {
            let mut st = lock(&self.state);
            let pruned = self.prune_idle_locked(&mut st, now);
            let out = match st.memo.iter().position(|e| e.key == key) {
                None => CacheLookup::Miss,
                Some(pos) => {
                    let fresh = st.memo[pos].filled_at.elapsed() <= ttl;
                    match st.promote_memo(pos, now) {
                        None => CacheLookup::Miss,
                        Some((data, generation)) if fresh => CacheLookup::Fresh(data, generation),
                        Some((data, generation)) => {
                            let claim = st.claim(key);
                            CacheLookup::Stale { data, generation, claim }
                        }
                    }
                }
            };
            (out, pruned)
        };
        drop(pruned);
        out
    }

    /// Look up `key` for stale-while-revalidate serving with atomic cold-miss single-flight coalescing.
    /// When `memo` holds no usable entry (absent, or `skip_empty && found_nothing()`), a caller with
    /// `can_lead == true` claims `cold_flights[key]` under the same mutex as `memo`, and concurrent callers
    /// wait on that flight until [`ColdFillGuard::commit`] atomically publishes `memo[key]` and clears the slot.
    pub(crate) fn lookup_cold(&self, key: &str, ttl_s: f64, skip_empty: bool, can_lead: bool) -> ColdLookup<'_> {
        match self.lookup_cold_until(key, ttl_s, skip_empty, can_lead, None) {
            Ok(found) => found,
            Err(_) => ColdLookup::Miss,
        }
    }

    /// Bounded variant of [`Self::lookup_cold`]: if `deadline` is `Some` and expires while waiting
    /// on an active cold leader for `key`, returns `Err(started_at)` instead of blocking indefinitely.
    pub(crate) fn lookup_cold_until(
        &self,
        key: &str,
        ttl_s: f64,
        skip_empty: bool,
        can_lead: bool,
        deadline: Option<Instant>,
    ) -> Result<ColdLookup<'_>, SystemTime> {
        if ttl_s <= 0.0 { return Ok(ColdLookup::Miss); }
        let ttl = fleetd_infra::time::safe_duration_secs(ttl_s);
        loop {
            let now = Instant::now();
            let (step, pruned) = {
                let mut st = lock(&self.state);
                let pruned = self.prune_idle_locked(&mut st, now);
                let memo_pos = st
                    .memo
                    .iter()
                    .position(|e| e.key == key)
                    .filter(|&pos| !(skip_empty && st.memo[pos].data.found_nothing()));
                let step = if let Some(pos) = memo_pos {
                    let fresh = st.memo[pos].filled_at.elapsed() <= ttl;
                    match st.promote_memo(pos, now) {
                        Some((data, generation)) if fresh => Err(ColdLookup::Fresh(data, generation)),
                        Some((data, generation)) => {
                            let claim = st.claim(key);
                            Err(ColdLookup::Stale { data, generation, claim })
                        }
                        None => Err(ColdLookup::Miss),
                    }
                } else if let Some(existing) = st.cold_flights.get(key) {
                    let slot = Arc::clone(existing);
                    slot.waiters.fetch_add(1, Ordering::SeqCst);
                    Ok(slot)
                } else if can_lead {
                    let slot = Arc::new(ColdFlight::new());
                    st.cold_flights.insert(key.to_owned(), Arc::clone(&slot));
                    Err(ColdLookup::Lead(ColdFillGuard { cache: self, key: key.to_owned(), slot: Some(slot) }))
                } else {
                    Err(ColdLookup::Miss)
                };
                (step, pruned)
            };
            drop(pruned);
            let join_slot = match step {
                Ok(slot) => slot,
                Err(done) => return Ok(done),
            };
            let _waiter = ColdWaiterGuard(&join_slot);
            let mut res = lock(&join_slot.result);
            while res.is_none() {
                res = match deadline {
                    Some(end) => {
                        let Some(rem) = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
                            return Err(join_slot.started_at);
                        };
                        join_slot.cond.wait_timeout(res, rem).unwrap_or_else(|p| p.into_inner()).0
                    }
                    None => join_slot.cond.wait(res).unwrap_or_else(|p| p.into_inner()),
                };
            }
            if let Some((data, generation)) = res.as_ref().and_then(Option::as_ref) {
                return Ok(ColdLookup::Fresh(data.clone(), *generation));
            }
        }
    }

    /// Number of concurrent callers currently waiting on an active cold-miss fill for `key`.
    #[cfg(test)]
    pub(crate) fn cold_flight_waiters(&self, key: &str) -> usize {
        let st = lock(&self.state);
        st.cold_flights.get(key).map_or(0, |s| s.waiters.load(Ordering::SeqCst))
    }

    #[cfg(test)]
    fn backdate_for_test(&self, key: &str, by: std::time::Duration) {
        let mut st = lock(&self.state);
        for entry in &mut st.memo {
            if entry.key == key {
                entry.accessed_at = entry.accessed_at.checked_sub(by).unwrap_or(entry.accessed_at);
                if let Some(at) = entry.hidden_accessed_at {
                    entry.hidden_accessed_at = Some(at.checked_sub(by).unwrap_or(at));
                }
            }
        }
        for entry in &mut st.json {
            if entry.cache_key.0 == key {
                entry.accessed_at = entry.accessed_at.checked_sub(by).unwrap_or(entry.accessed_at);
            }
        }
    }

    /// Commit an off-request background fill if its claim was not superseded by a write invalidation.
    pub fn finish_fill(&self, key: String, claim: u64, data: impl Into<Held>) -> bool {
        self.finish_fill_with_hidden(key, claim, data, None)
    }

    /// Whether `key` currently holds a cached unsigned (word-stripped) view. Used by background SWR
    /// refills so unsigned/gauge pages never pay `signed::hide` synchronously after a refresh.
    pub(crate) fn has_hidden(&self, key: &str) -> bool {
        lock(&self.state).memo.iter().any(|e| e.key == key && e.hidden.is_some())
    }

    /// Commit an off-request background fill together with its precomputed unsigned view.
    pub(crate) fn finish_fill_with_hidden(
        &self,
        key: String,
        claim: u64,
        data: impl Into<Held>,
        hidden: Option<(Held, bool)>,
    ) -> bool {
        self.finish_fill_with_hidden_gen(key, claim, data, hidden).is_some()
    }

    /// Commit an off-request background fill together with its precomputed unsigned view, returning
    /// the published cache generation on success.
    pub(crate) fn finish_fill_with_hidden_gen(
        &self,
        key: String,
        claim: u64,
        data: impl Into<Held>,
        hidden: Option<(Held, bool)>,
    ) -> Option<u64> {
        let data = data.into();
        let (approx_bytes, kept) = (estimate_page_bytes(&key, &data).max(64), self.is_kept(&key));
        let hidden = hidden.map(|(h, changed)| {
            let bytes = if changed { estimate_page_bytes(&key, &h).max(64) } else { 0 };
            (h, bytes)
        });
        let (gen, pruned) = {
            let mut st = lock(&self.state);
            let pruned = self.prune_idle_locked(&mut st, Instant::now());
            if st.inflight.get(&key).map(|e| e.claim) != Some(claim) {
                (None, pruned)
            } else {
                st.inflight.remove(&key);
                let gen = self.put_locked_with_hidden(&mut st, key, data, approx_bytes, hidden, kept);
                (Some(gen), pruned)
            }
        };
        drop(pruned);
        if gen.is_some() {
            self.fill_done.notify_all();
        }
        gen
    }

    /// Wait up to `max_wait` while an off-request fill holds `key` in flight (e.g. `warm_on_start`'s
    /// replacement of a kept snapshot, or a concurrent SWR refill) so callers wait for the warm read
    /// instead of launching a competing read alongside it. Returns `Err(started_at)` if `key` is
    /// still in flight when the wait expires.
    pub(crate) fn wait_inflight(&self, key: &str, max_wait: Duration) -> Result<(), SystemTime> {
        let deadline = Instant::now() + max_wait.min(Duration::from_secs(86_400 * 365));
        let mut st = lock(&self.state);
        while let Some(entry) = st.inflight.get(key).copied() {
            let Some(rem) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
                return Err(entry.started_at);
            };
            let (guard, _) = self.fill_done.wait_timeout(st, rem).unwrap_or_else(|p| p.into_inner());
            st = guard;
        }
        Ok(())
    }

    /// Return the cached unsigned (word-stripped, stream-cleared) view of `data` when `data` is
    /// still the exact `Held` stored under `(key, generation)`. Computes it once outside the lock
    /// on first unsigned draw of that generation; subsequent unsigned draws clone the `Arc` in O(1).
    pub(crate) fn hidden_for<F>(&self, key: &str, generation: u64, data: &Held, hide: F) -> Held
    where
        F: FnOnce(&Held) -> (Held, bool),
    {
        if generation == 0 {
            return hide(data).0;
        }
        {
            let mut st = lock(&self.state);
            let Some(entry) = st.memo.iter_mut().find(|e| e.key == key && e.generation == generation && e.data.ptr_eq(data)) else {
                drop(st);
                return hide(data).0;
            };
            if let Some(h) = &entry.hidden {
                let now = Instant::now();
                entry.hidden_accessed_at = Some(now);
                entry.accessed_at = now;
                return h.clone();
            }
        }
        let (hidden, changed) = hide(data);
        let hidden_bytes = if changed { estimate_page_bytes(key, &hidden).max(64) } else { 0 };
        let now = Instant::now();
        let (out, pruned) = {
            let mut st = lock(&self.state);
            let pruned = self.prune_idle_locked(&mut st, now);
            let out = if let Some(pos) = st.memo.iter().position(|e| e.key == key && e.generation == generation && e.data.ptr_eq(data)) {
                if let Some(existing) = st.memo[pos].hidden.clone() {
                    st.memo[pos].hidden_accessed_at = Some(now);
                    st.memo[pos].accessed_at = now;
                    existing
                } else {
                    if st.memo[pos].approx_bytes.saturating_add(hidden_bytes) <= self.max_memo_bytes {
                        st.memo[pos].hidden = Some(hidden.clone());
                        st.memo[pos].hidden_bytes = hidden_bytes;
                        st.memo[pos].hidden_accessed_at = Some(now);
                        st.memo[pos].accessed_at = now;
                        st.memo_bytes = st.memo_bytes.saturating_add(hidden_bytes);
                        self.evict_memo_except_locked(&mut st, key);
                    }
                    hidden
                }
            } else {
                hidden
            };
            (out, pruned)
        };
        drop(pruned);
        out
    }

    /// Release an in-flight fill claim on cancellation or unwind without replacing the held entry.
    pub fn cancel_fill(&self, key: &str, claim: u64) {
        let removed = {
            let mut st = lock(&self.state);
            if st.inflight.get(key).map(|e| e.claim) == Some(claim) {
                st.inflight.remove(key);
                true
            } else {
                false
            }
        };
        if removed {
            self.fill_done.notify_all();
        }
    }

    /// Insert or replace a cached page read, enforcing entry and byte bounds.
    pub fn put(&self, key: String, data: impl Into<Held>) -> u64 {
        let data = data.into();
        let (approx_bytes, kept) = (estimate_page_bytes(&key, &data).max(64), self.is_kept(&key));
        let (gen, superseded, pruned) = {
            let mut st = lock(&self.state);
            let pruned = self.prune_idle_locked(&mut st, Instant::now());
            st.inflight.remove(&key);
            let superseded = st.cold_flights.remove(&key);
            let gen = self.put_locked(&mut st, key, data, approx_bytes, kept);
            (gen, superseded, pruned)
        };
        drop(pruned);
        self.fill_done.notify_all();
        if let Some(slot) = superseded {
            slot.finish(None);
        }
        gen
    }

    /// Whether `key` holds nothing and has no fill running, so a caller may skip reading a kept snapshot from disk
    /// when [`Self::seed`] would discard it.
    pub(crate) fn needs_seed(&self, key: &str) -> bool {
        let st = lock(&self.state);
        !st.memo.iter().any(|e| e.key == key) && !st.inflight.contains_key(key) && !st.cold_flights.contains_key(key)
    }

    /// Hold `data`, read at `read_at`, under a key that holds nothing and has no fill running, and claim the fill that
    /// replaces it: one claim however many ask at once.
    pub(crate) fn seed(&self, key: &str, data: PageData, read_at: Option<UtcTimestamp>) -> Option<u64> {
        let data = Held::from(data);
        let (approx_bytes, kept) = (estimate_page_bytes(key, &data).max(64), self.is_kept(key));
        let mut st = lock(&self.state);
        if st.memo.iter().any(|e| e.key == key) || st.inflight.contains_key(key) || st.cold_flights.contains_key(key) { return None; }
        self.put_locked(&mut st, key.to_owned(), data, approx_bytes, kept);
        if let Some(entry) = st.memo.iter_mut().find(|e| e.key == key) { entry.read_at = read_at; }
        st.claim(key)
    }

    pub fn read_at(&self, key: &str) -> Option<UtcTimestamp> {
        lock(&self.state).memo.iter().find(|e| e.key == key).and_then(|e| e.read_at)
    }

    /// Date the held answer to when it was truly read, and claim the fill that replaces it.
    pub(crate) fn claim_dated(&self, key: &str, read_at: Option<UtcTimestamp>) -> Option<u64> {
        let mut st = lock(&self.state);
        if let Some(entry) = st.memo.iter_mut().find(|e| e.key == key) { entry.read_at = read_at; }
        st.claim(key)
    }

    fn is_kept(&self, key: &str) -> bool { self.kept_prefixes.iter().any(|p| key.starts_with(p)) }

    fn put_locked(&self, st: &mut CacheState, key: String, data: Held, approx_bytes: usize, kept: bool) -> u64 {
        self.put_locked_with_hidden(st, key, data, approx_bytes, None, kept)
    }

    fn put_locked_with_hidden(
        &self,
        st: &mut CacheState,
        key: String,
        data: Held,
        approx_bytes: usize,
        hidden: Option<(Held, usize)>,
        kept: bool,
    ) -> u64 {
        if let Some(pos) = st.memo.iter().position(|e| e.key == key) {
            st.remove_memo_at(pos);
        }
        let (hidden, hidden_bytes) = match hidden {
            Some((h, b)) if approx_bytes.saturating_add(b) <= self.max_memo_bytes => (Some(h), b),
            _ => (None, 0),
        };
        let gen = st.next_gen;
        st.next_gen = st.next_gen.saturating_add(1);
        let total = approx_bytes.saturating_add(hidden_bytes);
        let now = Instant::now();
        let hidden_accessed_at = hidden.as_ref().map(|_| now);
        st.memo.push_back(MemoEntry {
            key, data, hidden, filled_at: now, accessed_at: now, hidden_accessed_at, read_at: UtcTimestamp::now(),
            approx_bytes, hidden_bytes, reread: kept, generation: gen,
        });
        st.memo_bytes = st.memo_bytes.saturating_add(total);
        self.evict_memo_locked(st);
        gen
    }

    /// Retrieve a cached `?format=json` encoding matching `(page_key, read_only, generation)`.
    pub fn get_json(&self, page_key: &str, read_only: bool, generation: u64) -> Option<(u16, Vec<u8>)> {
        let now = Instant::now();
        let (out, pruned) = {
            let mut st = self.state.lock().ok()?;
            let pruned = self.prune_idle_locked(&mut st, now);
            let out = match st.json.iter().position(|e| e.cache_key.0 == page_key && e.cache_key.1 == read_only) {
                None => None,
                Some(pos) if st.json[pos].generation != generation => {
                    st.remove_json_at(pos);
                    None
                }
                Some(pos) => {
                    let mut entry = st.json.remove(pos)?;
                    entry.accessed_at = now;
                    let res = (entry.status, entry.body.clone());
                    st.json.push_back(entry);
                    Some(res)
                }
            };
            (out, pruned)
        };
        drop(pruned);
        out
    }

    /// Cache an encoded `?format=json` response under `max_json_bytes`.
    pub fn put_json(&self, page_key: &str, read_only: bool, generation: u64, status: u16, body: Vec<u8>) {
        if body.len() > self.max_json_bytes { return; }
        let now = Instant::now();
        let pruned = {
            let mut st = lock(&self.state);
            let pruned = self.prune_idle_locked(&mut st, now);
            if let Some(pos) = st.json.iter().position(|e| e.cache_key.0 == page_key && e.cache_key.1 == read_only) {
                st.remove_json_at(pos);
            }
            let len = body.len();
            st.json.push_back(JsonCacheEntry { cache_key: (page_key.to_owned(), read_only), generation, status, body, accessed_at: now });
            st.json_bytes = st.json_bytes.saturating_add(len);
            while st.json_bytes > self.max_json_bytes {
                if st.remove_json_at(0).is_none() { break; }
            }
            pruned
        };
        drop(pruned);
    }

    /// Drop explicit memo keys (exact or prefix match with `:`) and clear encoded JSON cache.
    pub fn forget(&self, keys: &[&str]) {
        let evicted = {
            let mut st = lock(&self.state);
            let wanted: BTreeSet<&str> = keys.iter().copied().collect();
            st.drop_memo(|e| key_matches(&e.key, &wanted));
            st.inflight.retain(|key, _| !key_matches(key, &wanted));
            let mut out = Vec::new();
            st.cold_flights.retain(|key, slot| {
                if key_matches(key, &wanted) {
                    out.push(Arc::clone(slot));
                    false
                } else {
                    true
                }
            });
            st.json.clear();
            st.json_bytes = 0;
            out
        };
        self.fill_done.notify_all();
        for slot in evicted {
            slot.finish(None);
        }
    }

    fn forget_all_of(&self, name: &str) {
        let evicted = {
            let mut st = lock(&self.state);
            let is_its = |k: &str| k.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with(':'));
            st.drop_memo(|e| is_its(&e.key));
            st.inflight.retain(|key, _| !is_its(key));
            let mut out = Vec::new();
            st.cold_flights.retain(|key, slot| {
                if is_its(key) {
                    out.push(Arc::clone(slot));
                    false
                } else {
                    true
                }
            });
            st.drop_json(|e| e.cache_key.0 == name);
            out
        };
        self.fill_done.notify_all();
        for slot in evicted {
            slot.finish(None);
        }
    }

    fn invalidate_for_route(&self, path: &str) {
        if EXPERT_ROUTES.contains(&path) { self.forget(&["experts"]); }
        if ACTUATOR_ROUTES.contains(&path) { self.forget(&["actuators", "actuators-state", "actuators-digest", "deps-switches", "health", "health:ops_readings"]); }
        if CHAT_ROUTES.contains(&path) { self.forget_all_of("chat"); }
        if DECIDE_ROUTES.contains(&path) { self.forget(&["on-you"]); }
        if LAND_VETO_ROUTES.contains(&path) { self.forget(&["work", "landed", "home"]); }
        // Each project's places are held under `team:PROJECT`, with the version its next press names.
        if path == "/api/owner/projects/team" { self.forget_all_of("team"); }
        // The presses that stand on a held page: the page read after one shows what it changed, not the read before it.
        self.forget(match path {
            "/api/owner/seat" | "/api/owner/seat/rename" | "/api/owner/kudos" | "/api/owner/launch" | "/api/owner/cwd" | "/api/owner/furlough/recall" =>
                &["seats", "team", "roster", "capacity", "home"],
            "/api/owner/capacity/set" | "/api/owner/accounts" | "/api/owner/homes" | "/api/owner/burn/declare" | "/api/owner/codex-reset" =>
                &["capacity", "quota", "home"],
            "/api/owner/projects/state" | "/api/owner/projects/team" => &["projects", "team", "home"],
            "/api/owner/projects/add" => &["projects", "team", "home", "work"],
            "/api/owner/projects/lead" | "/api/owner/agents" => &["projects", "team", "home", "work", "seats", "roster", "capacity"],
            "/api/owner/projects/account" => &["projects", "seats"],
            "/api/owner/ship/mode" => &["projects", "home"],
            "/api/owner/task/comment" | "/api/owner/force-move" => &["work", "home"],
            "/api/owner/node" => &["nodes", "capacity", "home"],
            "/api/owner/guard" | "/api/owner/outward" => &["guards"],
            _ => return,
        });
    }

    fn evict_memo_locked(&self, st: &mut CacheState) {
        while st.memo.len() > self.max_entries || st.memo_bytes > self.max_memo_bytes {
            let victim = st.memo.iter().position(|e| !e.reread).unwrap_or(0);
            let Some(old) = st.remove_memo_at(victim) else { break; };
            st.drop_json(|e| e.generation == old.generation);
        }
    }

    fn evict_memo_except_locked(&self, st: &mut CacheState, keep_key: &str) {
        while st.memo.len() > self.max_entries || st.memo_bytes > self.max_memo_bytes {
            let victim = st
                .memo
                .iter()
                .position(|e| e.key != keep_key && !e.reread)
                .or_else(|| st.memo.iter().position(|e| e.key != keep_key));
            let Some(victim) = victim else { break; };
            let Some(old) = st.remove_memo_at(victim) else { break; };
            st.drop_json(|e| e.generation == old.generation);
        }
    }
}

pub struct PostWriteInvalidator { cache: Arc<PageCache>, route: String, walks_root: Option<std::path::PathBuf> }
impl PostWriteInvalidator {
    pub fn new(cache: Arc<PageCache>, route: impl Into<String>) -> Self {
        Self { cache, route: route.into(), walks_root: None }
    }
    pub(crate) fn with_walks_root(mut self, root: std::path::PathBuf) -> Self {
        self.walks_root = Some(root);
        self
    }
}
impl Drop for PostWriteInvalidator {
    fn drop(&mut self) {
        if let Some(root) = &self.walks_root {
            if self.route.starts_with("/api/owner/seat") || self.route == "/api/owner/agents" {
                crate::seat_walk::forget_walks(root);
            }
        }
        self.cache.invalidate_for_route(&self.route);
    }
}

struct FillQueue { jobs: VecDeque<Box<dyn FnOnce() + Send>>, closed: bool, started: bool, handles: Vec<JoinHandle<()>> }

/// Bounded off-request worker pool (`console.fill_workers`) for stale-while-revalidate page fills.
pub(crate) struct FillPool { workers: usize, max_queued: usize, shared: Arc<(Mutex<FillQueue>, Condvar)> }

impl FillPool {
    pub(crate) fn new(workers: usize, max_queued: usize) -> Self {
        Self {
            workers: workers.max(1), max_queued: max_queued.max(32),
            shared: Arc::new((Mutex::new(FillQueue { jobs: VecDeque::new(), closed: false, started: false, handles: Vec::new() }), Condvar::new())),
        }
    }

    pub(crate) fn submit(&self, job: Box<dyn FnOnce() + Send>) -> bool {
        let (mx, cvar) = &*self.shared;
        let mut q = lock(mx);
        if q.closed || q.jobs.len() >= self.max_queued { return false; }
        if !q.started {
            q.started = true;
            for _ in 0..self.workers {
                let shared = Arc::clone(&self.shared);
                if let Ok(h) = thread::Builder::new().name("fleetd-console-fill".into()).spawn(move || loop {
                    let task = {
                        let (mx, cvar) = &*shared;
                        let mut q = lock(mx);
                        while q.jobs.is_empty() && !q.closed { q = cvar.wait(q).unwrap_or_else(|p| p.into_inner()); }
                        match q.jobs.pop_front() { Some(j) => j, None => break }
                    };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold("fleetd-console-fill", task)));
                }) { q.handles.push(h); }
            }
            if q.handles.is_empty() { q.started = false; return false; }
        }
        q.jobs.push_back(job);
        cvar.notify_one();
        true
    }
}

impl Drop for FillPool {
    fn drop(&mut self) {
        let handles = {
            let (mx, cvar) = &*self.shared;
            let mut q = lock(mx);
            q.closed = true;
            q.jobs.clear();
            cvar.notify_all();
            std::mem::take(&mut q.handles)
        };
        for h in handles { let _ = h.join(); }
    }
}

fn estimate_page_bytes(key: &str, data: &PageData) -> usize {
    let sources_bytes = data
        .sources
        .capacity()
        .saturating_mul(std::mem::size_of::<crate::backing::SourceReport>())
        .saturating_add(data.sources.iter().fold(0usize, |acc, s| {
            acc.saturating_add(s.name.capacity())
                .saturating_add(s.path.capacity())
                .saturating_add(s.state.capacity())
                .saturating_add(s.why.as_ref().map_or(0, String::capacity))
        }));
    let facts_bytes = usize::try_from(fleetd_infra::heap::json_object_bytes_unsampled(&data.facts))
        .unwrap_or(usize::MAX);
    std::mem::size_of::<MemoEntry>()
        .saturating_add(key.len())
        .saturating_add(data.state.capacity())
        .saturating_add(sources_bytes)
        .saturating_add(facts_bytes)
}

#[derive(Clone, Debug)]
struct DrawSample {
    wall_ms: f64,
    stamp_s: f64,
    queued_ms: Option<f64>,
    gauge: bool,
    cold_fill: bool,
}

/// Walk slice inside `PageTiming`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WalkTiming {
    pub draws: usize,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub first_at: f64,
    pub last_at: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PageTiming {
    pub draws: usize,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub cold_ms: Option<f64>,
    pub warmup: usize,
    pub warmup_p95_ms: Option<f64>,
    pub stale: usize,
    pub queue_p95_ms: Option<f64>,
    pub at: f64,
    pub window_s: f64,
    pub start_grace_s: f64,
    pub first_at: Option<f64>,
    pub last_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub second_ms: Option<f64>,
    /// Draws that ran the hold's cold fill inline (kept out of `draws`/`p50_ms`/`p95_ms`, counted here).
    #[serde(default)]
    pub cold_fills: usize,
    /// p95 over the cold-fill draws' walls in the window — what a cold-fill draw waits for.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cold_fill_p95_ms: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub walks: Vec<WalkTiming>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageReads {
    /// Summed rchar of the builds that could be measured.
    pub bytes: u64,
    /// Builds that produced a reading: a read a draw ran itself or a fill ran. A draw from the held page is none.
    pub measured: u64,
    /// Builds whose thread could not read its io counters (non-Linux, a hardened /proc).
    pub unmeasured: u64,
    /// Each measuring thread's summed rchar under its actor label (`fleetd_infra::proc::thread_label`:
    /// spawn name + kernel id), so `fleet q stack` names WHICH thread pulled the bytes — same-named
    /// pool workers stay distinct — not only which page. Empty where the kernel id cannot be read.
    pub threads: BTreeMap<String, u64>,
}

struct MetricsState {
    started_at_s: f64,
    timings_window: usize,
    all_timings: VecDeque<f64>,
    cold_ms: BTreeMap<String, f64>,
    samples: BTreeMap<String, VecDeque<DrawSample>>,
    walks: VecDeque<(f64, String)>,
    overweight: BTreeMap<String, BTreeMap<String, OverBudgetEntry>>,
    reads: BTreeMap<String, PageReads>,
    opens: BTreeMap<String, f64>,
}

/// Windowed warm samples for one page, separating cold, start-grace warmup, and expired draws.
#[derive(Clone, Debug, Default)]
pub(crate) struct PageWindowSamples {
    pub(crate) warm_ms: Vec<f64>,
    pub(crate) cold_ms: Option<f64>,
    pub(crate) warmup: usize,
    pub(crate) stale: usize,
    pub(crate) cold_fills: usize,
    /// Seconds since the newest held draw (warm, start-grace or expired), so an empty window still says how old its last sample is.
    pub(crate) newest_age_s: Option<f64>,
}

/// Tracks page draw latencies, named walks, overweight pages, and listener-queue refusals.
pub struct PageMetrics {
    state: Mutex<MetricsState>,
    listener_refusals: AtomicU64,
}

impl PageMetrics {
    pub fn new(timings_window: usize) -> Self {
        Self {
            state: Mutex::new(MetricsState {
                started_at_s: now_unix_s(), timings_window: timings_window.max(1),
                all_timings: VecDeque::new(), cold_ms: BTreeMap::new(),
                samples: BTreeMap::new(), walks: VecDeque::new(), overweight: BTreeMap::new(),
                reads: BTreeMap::new(),
                opens: BTreeMap::new(),
            }),
            listener_refusals: AtomicU64::new(0),
        }
    }

    pub fn note_page_wall(&self, key: &str, spent_ms: f64, queued_ms: Option<f64>, gauge: bool, cold_fill: bool) {
        self.note_page_wall_at(key, spent_ms, queued_ms, gauge, now_unix_s(), cold_fill);
    }

    /// Deterministic timestamped variant for tests and callers with an explicit clock sample.
    pub fn note_page_wall_at(&self, key: &str, spent_ms: f64, queued_ms: Option<f64>, gauge: bool, stamp_s: f64, cold_fill: bool) {
        let mut st = lock(&self.state);
        let cap = st.timings_window;
        if st.all_timings.len() >= cap { st.all_timings.pop_front(); }
        st.all_timings.push_back(spent_ms);
        if st.cold_ms.contains_key(key) {
            let queue = st.samples.entry(key.to_owned()).or_default();
            if queue.len() >= cap { queue.pop_front(); }
            queue.push_back(DrawSample { wall_ms: spent_ms, stamp_s, queued_ms, gauge, cold_fill });
        } else {
            st.cold_ms.insert(key.to_owned(), round1(spent_ms));
            st.samples.entry(key.to_owned()).or_default();
        }
    }

    /// Seconds since a person last opened this page, `None` where it was never opened.
    pub fn page_open_age_s(&self, key: &str) -> Option<f64> {
        lock(&self.state).opens.get(key).copied().map(|at| (now_unix_s() - at).max(0.0))
    }

    /// Note one person's own open of `page` at `at_s`, the one place that says someone is standing at it.
    pub fn note_page_open(&self, key: &str, at_s: f64) {
        lock(&self.state).opens.insert(key.to_owned(), at_s);
    }

    pub fn note_page_read(&self, key: &str, read: Option<u64>) {
        self.note_read(key, read, true);
    }

    /// A draw answered from the held page is no build: its bytes are the page's and its thread's, and the count of builds stays.
    pub(crate) fn note_held_read(&self, key: &str, read: Option<u64>) {
        self.note_read(key, read, false);
    }

    fn note_read(&self, key: &str, read: Option<u64>, build: bool) {
        // The label's procfs read stays out of the metrics lock, and an unmeasured build never pays for it.
        let actor = read.and_then(|_| fleetd_infra::proc::thread_label());
        let mut st = lock(&self.state);
        let row = st.reads.entry(key.to_owned()).or_default();
        match read {
            Some(bytes) => {
                row.bytes = row.bytes.saturating_add(bytes);
                row.measured += u64::from(build);
                if let Some(actor) = actor {
                    let slot = row.threads.entry(actor).or_insert(0);
                    *slot = slot.saturating_add(bytes);
                }
            }
            None => row.unmeasured += u64::from(build),
        }
    }

    pub fn page_reads(&self) -> BTreeMap<String, PageReads> {
        lock(&self.state).reads.clone()
    }

    pub fn note_walk(&self, name: &str) {
        if !valid_walk_name(name) { return; }
        let now = now_unix_s();
        let mut st = lock(&self.state);
        if st.walks.iter().any(|(_, existing)| existing == name) { return; }
        let cap = st.timings_window;
        if st.walks.len() >= cap { st.walks.pop_front(); }
        st.walks.push_back((now, name.to_owned()));
    }

    pub fn median_ms(&self) -> Option<f64> {
        let st = lock(&self.state);
        if st.all_timings.is_empty() { return None; }
        let mut vals: Vec<f64> = st.all_timings.iter().copied().collect();
        vals.sort_by(|a, b| a.total_cmp(b));
        let mid = vals.len() / 2;
        let med = if vals.len() % 2 == 1 { vals[mid] } else { (vals[mid - 1] + vals[mid]) / 2.0 };
        Some((med * 100.0).round() / 100.0)
    }

    /// Warm wall-time samples (in ms) for `key` inside `settings.page_window_s`,
    /// excluding the one-time cold draw and draws inside `settings.page_start_grace_s`
    /// (matching `page_times_at`).
    pub(crate) fn warm_samples_at(&self, key: &str, settings: &ConsoleSettings, now_s: f64) -> PageWindowSamples {
        let (grace, window) = (settings.page_start_grace_s.max(0.0), settings.page_window_s.max(0.0));
        let st = lock(&self.state);
        let started = st.started_at_s;
        let mut out = PageWindowSamples { cold_ms: st.cold_ms.get(key).copied(), ..Default::default() };
        if let Some(samples) = st.samples.get(key) {
            for s in samples.iter().filter(|s| s.wall_ms.is_finite()) {
                let age = (now_s - s.stamp_s).max(0.0);
                out.newest_age_s = Some(out.newest_age_s.map_or(age, |a: f64| a.min(age)));
                if s.stamp_s >= started && s.stamp_s < started + grace { out.warmup += 1; }
                else if window > 0.0 && now_s - s.stamp_s > window { out.stale += 1; }
                else if s.cold_fill { out.cold_fills += 1; }
                else { out.warm_ms.push(s.wall_ms); }
            }
        }
        out
    }

    /// Total draws recorded in the current timing window.
    pub fn total_draws(&self) -> usize { lock(&self.state).all_timings.len() }

    /// Count one listener-queue refusal (a connection the bounded pool answered 503 before a worker took it).
    pub fn note_listener_refusal(&self) {
        self.listener_refusals.fetch_add(1, Ordering::SeqCst);
    }

    /// Listener-queue refusals since this console started.
    pub fn listener_refusals(&self) -> u64 {
        self.listener_refusals.load(Ordering::SeqCst)
    }

    pub fn page_times(&self, settings: &ConsoleSettings) -> BTreeMap<String, PageTiming> {
        self.page_times_at(settings, now_unix_s())
    }

    fn page_times_at(&self, settings: &ConsoleSettings, now_s: f64) -> BTreeMap<String, PageTiming> {
        let (grace, window) = (settings.page_start_grace_s.max(0.0), settings.page_window_s.max(0.0));
        let st = lock(&self.state);
        let started = st.started_at_s;
        let walk_starts: Vec<f64> = st.walks.iter().map(|(at, _)| *at).collect();
        let mut out = BTreeMap::new();
        for (key, samples) in &st.samples {
            let (mut warm, mut warmup, mut stale, mut cold_fill_walls, mut queued, mut warm_stamps, mut walked) =
                (Vec::new(), Vec::new(), 0usize, Vec::new(), Vec::new(), Vec::new(), Vec::<(f64, f64)>::new());
            for s in samples {
                if s.stamp_s >= started && s.stamp_s < started + grace {
                    warmup.push(s.wall_ms);
                } else if window > 0.0 && now_s - s.stamp_s > window {
                    stale += 1;
                } else if s.cold_fill {
                    cold_fill_walls.push(s.wall_ms);
                } else {
                    warm.push(s.wall_ms);
                    warm_stamps.push(s.stamp_s);
                    if !s.gauge { walked.push((s.stamp_s, s.wall_ms)); }
                    if let Some(q) = s.queued_ms { queued.push(q); }
                }
            }
            let mut walks = Vec::new();
            if !walk_starts.is_empty() && !walked.is_empty() {
                for (i, &start) in walk_starts.iter().enumerate() {
                    let lo = walked.partition_point(|(ts, _)| *ts < start);
                    let hi = if i + 1 < walk_starts.len() { walked.partition_point(|(ts, _)| *ts < walk_starts[i + 1]) } else { walked.len() };
                    if lo < hi {
                        let slice = &walked[lo..hi];
                        let walls: Vec<f64> = slice.iter().map(|(_, w)| *w).collect();
                        walks.push(WalkTiming {
                            draws: slice.len(), p50_ms: pct(&walls, 0.50).map(round1), p95_ms: pct(&walls, 0.95).map(round1),
                            first_at: slice.iter().map(|(ts, _)| *ts).reduce(f64::min).unwrap_or(start),
                            last_at: slice.iter().map(|(ts, _)| *ts).reduce(f64::max).unwrap_or(start),
                        });
                    }
                }
            }
            out.insert(key.clone(), PageTiming {
                draws: warm.len(), p50_ms: pct(&warm, 0.50).map(round1), p95_ms: pct(&warm, 0.95).map(round1),
                cold_ms: st.cold_ms.get(key).copied(), warmup: warmup.len(), warmup_p95_ms: pct(&warmup, 0.95).map(round1),
                stale, queue_p95_ms: (!queued.is_empty()).then(|| pct(&queued, 0.95).map(round1)).flatten(),
                at: now_s, window_s: window, start_grace_s: grace,
                first_at: warm_stamps.iter().copied().reduce(f64::min),
                last_at: warm_stamps.iter().copied().reduce(f64::max),
                second_ms: second_largest(&warm),
                cold_fills: cold_fill_walls.len(),
                cold_fill_p95_ms: (!cold_fill_walls.is_empty()).then(|| pct(&cold_fill_walls, 0.95).map(round1)).flatten(),
                walks,
            });
        }
        out
    }

    pub fn record_overweight(&self, key: &str, over: BTreeMap<String, OverBudgetEntry>) {
        let mut st = lock(&self.state);
        if over.is_empty() { st.overweight.remove(key); } else { st.overweight.insert(key.to_owned(), over); }
    }

    /// Snapshot pages that exceeded their HTML weight/script/link/request/poller budget on their latest render.
    pub fn overweight(&self) -> BTreeMap<String, BTreeMap<String, OverBudgetEntry>> {
        lock(&self.state).overweight.clone()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct PageWeight {
    pub bytes: usize,
    pub script: usize,
    pub linked: usize,
    pub requests: usize,
    pub pollers: usize,
}

/// One exceeded budget metric returned by `over_budget`.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct OverBudgetEntry {
    pub actual: usize,
    pub budget: usize,
}

/// Measure `{bytes, script, linked, requests, pollers}` of rendered HTML.
/// Enforces the owner's 0-poller (`setInterval`) and 0-external-links rules.
pub fn page_weight(html: &str) -> PageWeight {
    let lower = html.to_ascii_lowercase();
    let (linked, has_icon, parts) = scan_html_tags(&lower);
    let (script, pollers) = measure_inline_scripts(html, &lower);
    PageWeight {
        bytes: html.len(),
        script,
        linked,
        requests: 1 + linked + parts + usize::from(!has_icon),
        pollers,
    }
}

/// Compare a page's measured weight against `PageBudgets`, returning only exceeded metrics.
pub fn over_budget(
    budgets: &PageBudgets,
    page_key: &str,
    weight: &PageWeight,
) -> BTreeMap<String, OverBudgetEntry> {
    let checks = [
        ("bytes", weight.bytes, &budgets.bytes),
        ("script", weight.script, &budgets.script_bytes),
        ("linked", weight.linked, &budgets.linked),
        ("requests", weight.requests, &budgets.requests),
        ("pollers", weight.pollers, &budgets.pollers),
    ];
    checks
        .into_iter()
        .filter_map(|(name, actual, table)| {
            let budget = PageBudgets::budget_usize(table, page_key)?;
            (actual > budget).then(|| (name.to_owned(), OverBudgetEntry { actual, budget }))
        })
        .collect()
}

fn shell_asset(value: &str) -> bool {
    if let Some(rest) = value.strip_prefix(crate::http::ASSETS_AT.as_str()) {
        return crate::http::served_asset(rest).is_some();
    }
    matches!(
        value,
        "/console_push.js" | "/sw.js" | "/manifest.webmanifest" | "/icon-192.png" | "/icon-512.png"
    )
}

fn scan_html_tags(lower: &str) -> (usize, bool, usize) {
    let (mut linked, mut has_icon, mut parts, mut pos) = (0usize, false, 0usize, 0usize);
    let bytes = lower.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if let Some(end) = lower[pos..].find('>') {
                let tag = &lower[pos + 1..pos + end];
                let tag_name = tag.split(|c: char| c.is_ascii_whitespace() || c == '/').next().unwrap_or("");
                if matches!(tag_name, "script" | "img" | "iframe" | "source" | "audio" | "video") {
                    if attr_value(tag, "src").is_some_and(|v| !v.starts_with("data:") && !shell_asset(v)) { linked += 1; }
                } else if tag_name == "link" {
                    if attr_value(tag, "href").is_some_and(|v| !v.starts_with("data:") && !shell_asset(v)) { linked += 1; }
                    if attr_value(tag, "rel").is_some_and(|v| v.split_ascii_whitespace().any(|w| w == "icon")) {
                        has_icon = true;
                    }
                }
                if bytes.get(pos + 1).is_some_and(u8::is_ascii_alphabetic) && attr_value(tag, "data-part").is_some() {
                    parts += 1;
                }
                pos += end + 1;
                continue;
            }
        }
        pos += 1;
    }
    // CSS url(...) and @import external fetches
    let mut scan = lower;
    while let Some(idx) = scan.find("url(") {
        let unquoted = scan[idx + 4..].trim_start().trim_start_matches(['"', '\'']);
        if !unquoted.starts_with("data:") { linked += 1; }
        scan = &scan[idx + 4..];
    }
    let mut imp = lower;
    while let Some(idx) = imp.find("@import") {
        if imp.as_bytes().get(idx + 7).copied().is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_') {
            linked += 1;
        }
        imp = &imp[idx + 7..];
    }
    (linked, has_icon, parts)
}

fn measure_inline_scripts(original: &str, lower: &str) -> (usize, usize) {
    let (mut script_bytes, mut pollers, mut cursor) = (0usize, 0usize, 0usize);
    while let Some(start_rel) = lower[cursor..].find("<script") {
        let start = cursor + start_rel;
        let Some(open_end_rel) = lower[start..].find('>') else { break; };
        let open_end = start + open_end_rel;
        let body_start = open_end + 1;
        let Some(close_rel) = lower[body_start..].find("</script>") else { break; };
        let body_end = body_start + close_rel;
        if attr_value(&lower[start + 7..open_end], "src").is_none() {
            let body = &original[body_start..body_end];
            script_bytes += body.len();
            pollers += count_set_intervals(body);
        }
        cursor = body_end + 9;
    }
    (script_bytes, pollers)
}

fn count_set_intervals(body: &str) -> usize {
    let (mut count, mut pos, needle, bytes) = (0usize, 0usize, "setInterval", body.as_bytes());
    while let Some(rel) = body[pos..].find(needle) {
        let idx = pos + rel;
        let prev_ok = idx == 0 || (!bytes[idx - 1].is_ascii_alphanumeric() && bytes[idx - 1] != b'_');
        if prev_ok && body[idx + needle.len()..].trim_start().starts_with('(') {
            count += 1;
        }
        pos = idx + needle.len();
    }
    count
}

fn attr_value<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let (bytes, mut pos) = (tag.as_bytes(), 0usize);
    while let Some(rel) = tag[pos..].find(name) {
        let idx = pos + rel;
        let prev_ok = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        let trimmed = tag[idx + name.len()..].trim_start();
        if prev_ok && trimmed.starts_with('=') {
            let val = trimmed[1..].trim_start();
            return if let Some(rest) = val.strip_prefix('"') {
                rest.split('"').next()
            } else if let Some(rest) = val.strip_prefix('\'') {
                rest.split('\'').next()
            } else {
                val.split_ascii_whitespace().next()
            };
        }
        pos = idx + name.len();
    }
    None
}

fn valid_walk_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn pct(samples: &[f64], q: f64) -> Option<f64> {
    if samples.is_empty() { return None; }
    let mut ranked = samples.to_vec();
    ranked.sort_by(|a, b| a.total_cmp(b));
    let idx = ((ranked.len() as f64 * q + 0.999) as isize - 1).clamp(0, (ranked.len() - 1) as isize) as usize;
    Some(ranked[idx])
}

fn round1(x: f64) -> f64 { (x * 10.0).round() / 10.0 }

fn second_largest(warm: &[f64]) -> Option<f64> {
    if warm.len() < 2 { return None; }
    let mut ranked = warm.to_vec();
    ranked.sort_by(|a, b| b.total_cmp(a));
    Some(round1(ranked[1]))
}

pub(crate) use fleetd_infra::time::now_epoch as now_unix_s;

impl PageCache {
    /// Drops what no page has asked for past its idle time. A fill holding the lock is not waited on; the freed payloads
    /// are dropped outside it.
    pub fn sweep_idle(&self) {
        let pruned = fleetd_infra::heap::free(&self.state).map(|mut st| self.prune_idle_locked(&mut st, Instant::now()));
        drop(pruned);
    }

    /// What is held after a sweep: the memo's entries and bytes, then the JSON payloads'.
    #[cfg(test)]
    fn held_for_test(&self) -> [usize; 4] {
        self.sweep_idle();
        let st = lock(&self.state);
        [st.memo.len(), st.memo_bytes, st.json.len(), st.json_bytes]
    }
}

/// A reading of Home's that can stand behind somebody else's work (a held lock, a slow disk). For a draw somebody waits
/// for it is made beside the draw, which waits for it until its time and then takes the last one.
pub(crate) struct Kept<T>(Arc<(Mutex<KeptState<T>>, Condvar)>);

struct KeptState<T> {
    last: Option<(Instant, T)>,
    reading: bool,
    done: u64,
    #[cfg(test)]
    age_bias: std::time::Duration,
}

impl<T> Clone for Kept<T> {
    fn clone(&self) -> Self { Self(Arc::clone(&self.0)) }
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self(Arc::new((
            Mutex::new(KeptState {
                last: None,
                reading: false,
                done: 0,
                #[cfg(test)]
                age_bias: std::time::Duration::ZERO,
            }),
            Condvar::new(),
        )))
    }
}

impl<T> std::fmt::Debug for Kept<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Kept") }
}

/// The end of one reading, also of one that panicked.
struct Ended<T>(Kept<T>);

impl<T> Drop for Ended<T> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.reading = false;
        state.done += 1;
        self.0 .0 .1.notify_all();
    }
}

impl<T> Kept<T> {
    fn state(&self) -> std::sync::MutexGuard<'_, KeptState<T>> {
        self.0 .0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl<T: Clone + Send + 'static> Kept<T> {
    /// Hold a value its caller read just now.
    pub(crate) fn put(&self, value: T) {
        let mut state = self.state();
        state.last = Some((Instant::now(), value));
        #[cfg(test)]
        { state.age_bias = std::time::Duration::ZERO; }
    }

    #[cfg(test)]
    pub(crate) fn put_aged(&self, value: T, age: std::time::Duration) {
        let mut state = self.state();
        state.last = Some((Instant::now(), value));
        state.age_bias = age;
    }

    /// The value, and how many seconds ago its reading began. One younger than `fresh_s` is given unread. `by` None:
    /// nobody waits, so it is read here. None: no reading ended by `by` and there is none from before.
    pub(crate) fn read(&self, fresh_s: f64, by: Option<Instant>, read: impl FnOnce() -> T + Send + 'static) -> Option<(T, u64)> {
        self.read_when(fresh_s, |_| true, by, read)
    }

    /// As [`Self::read`], except a held value is only reused while `valid` holds for it (e.g. its backing file stamps match).
    pub(crate) fn read_when(&self, fresh_s: f64, valid: impl FnOnce(&T) -> bool, by: Option<Instant>, read: impl FnOnce() -> T + Send + 'static) -> Option<(T, u64)> {
        let elapsed = |state: &KeptState<T>, at: Instant| {
            #[cfg(test)]
            { at.elapsed() + state.age_bias }
            #[cfg(not(test))]
            { let _ = state; at.elapsed() }
        };
        let given = |state: &KeptState<T>| state.last.as_ref().map(|(at, v)| (v.clone(), elapsed(state, *at).as_secs()));
        let keep = |kept: &Self, began: Instant, value: T| {
            let mut state = kept.state();
            // A reading that began before the one held never takes its place.
            if state.last.as_ref().is_none_or(|(at, _)| *at <= began) {
                state.last = Some((began, value));
                #[cfg(test)]
                { state.age_bias = std::time::Duration::ZERO; }
            }
        };
        let mut state = self.state();
        if state.last.as_ref().is_some_and(|(at, v)| elapsed(&state, *at).as_secs_f64() < fresh_s && valid(v)) { return given(&state); }
        let Some(by) = by else {
            drop(state);
            let began = Instant::now();
            let value = read();
            keep(self, began, value.clone());
            return Some((value, 0));
        };
        let done = state.done;
        if !state.reading {
            state.reading = true;
            drop(state);
            let ended = Ended(self.clone());
            // A thread that does not start drops `ended`, and the last value is given.
            let _ = thread::Builder::new().name("console-home-tile".into()).spawn(move || {
                let began = Instant::now();
                keep(&ended.0, began, read());
            });
            state = self.state();
        }
        let wait = by.saturating_duration_since(Instant::now());
        let (state, _) = self.0 .1.wait_timeout_while(state, wait, |s| s.done == done).unwrap_or_else(std::sync::PoisonError::into_inner);
        given(&state)
    }
}

#[cfg(test)]
mod held_bytes_tests {
    use super::*;

    /// The cache's own byte count grows with each payload held, stops at the bound
    /// as the oldest are evicted, and drop to zero once the payloads are gone.
    #[test]
    fn the_json_cache_reads_bytes_that_grow_with_entries_and_drop_after_eviction() {
        let settings = ConsoleSettings { json_cache_max_bytes: 64 * 1024, ..ConsoleSettings::default() };
        let cache = PageCache::from_settings(&settings);
        let json = |c: &PageCache| c.held_for_test()[2..].to_vec();
        assert_eq!(json(&cache), [0, 0]);
        for n in 0..4 {
            cache.put_json(&format!("page-{n}"), false, 1, 200, vec![b'x'; 10_000]);
        }
        assert_eq!(json(&cache), [4, 40_000]);
        for n in 4..10 {
            cache.put_json(&format!("page-{n}"), false, 1, 200, vec![b'x'; 10_000]);
        }
        assert_eq!(json(&cache), [6, 60_000]);
        cache.forget(&[]);
        assert_eq!(json(&cache), [0, 0]);
    }

    /// A press on an agent, an account or a project is followed by a read of its own page, which must not be the old one.
    #[test]
    fn a_press_drops_the_held_read_of_the_page_it_stands_on() {
        for (route, page, other) in [
            ("/api/owner/seat", "seats", "projects"), ("/api/owner/seat/rename", "seats", "projects"), ("/api/owner/accounts", "capacity", "seats"),
            ("/api/owner/projects/team", "projects", "seats"),
            ("/api/owner/task/comment", "work", "seats"),
            ("/api/owner/ship/mode", "projects", "seats"),
        ] {
            let cache = Arc::new(PageCache::from_settings(&ConsoleSettings::default()));
            for key in [page, other] { cache.put(key.to_owned(), page_v(1)); }
            drop(PostWriteInvalidator::new(Arc::clone(&cache), route));
            assert!(cache.get(page, 30.0).is_none(), "{route} leaves the old {page} page held");
            assert!(cache.get(other, 30.0).is_some(), "{route} dropped {other}, which it does not change");
        }
    }

    fn page_v(v: u64) -> PageData {
        PageData {
            state: "ok".into(),
            sources: Vec::new(),
            facts: serde_json::Map::from_iter([("v".into(), serde_json::json!(v))]),
        }
    }

    #[test]
    fn cold_flight_coalesces_waiters_and_handles_forget_and_drop() {
        let cache = Arc::new(PageCache::from_settings(&ConsoleSettings::default()));

        // 1. Follower joins leader and receives exact committed payload + generation.
        let ColdLookup::Lead(guard) = cache.lookup_cold("seats", 30.0, false, true) else {
            panic!("first caller must lead cold fill");
        };
        let c1 = Arc::clone(&cache);
        let follower = thread::spawn(move || match c1.lookup_cold("seats", 30.0, false, false) {
            ColdLookup::Fresh(data, gen) => (data.facts["v"].as_u64(), gen),
            _ => panic!("follower must join active cold flight and receive Fresh"),
        });
        crate::testwait::until("a waiter joins the flight", || cache.cold_flight_waiters("seats") > 0);
        assert_eq!(cache.cold_flight_waiters("seats"), 1);
        let gen = guard.commit(page_v(1));
        assert!(gen > 0);
        assert_eq!(follower.join().unwrap(), (Some(1), gen));

        // 2. Post-write forget() supersedes an in-flight cold fill and wakes waiters to re-read.
        cache.forget(&["seats"]);
        let ColdLookup::Lead(old_guard) = cache.lookup_cold("seats", 30.0, false, true) else {
            panic!("expected new cold leader after forget");
        };
        let c2 = Arc::clone(&cache);
        let post_write_reader = thread::spawn(move || match c2.lookup_cold("seats", 30.0, false, true) {
            ColdLookup::Lead(g) => {
                let _ = g.commit(page_v(2));
                2u64
            }
            _ => panic!("superseded waiter must become new post-write leader"),
        });
        crate::testwait::until("a waiter joins the flight", || cache.cold_flight_waiters("seats") > 0);
        cache.forget(&["seats"]);
        assert_eq!(post_write_reader.join().unwrap(), 2);
        // Old pre-write leader committing later must NOT overwrite post-write data.
        assert_eq!(old_guard.commit(page_v(999)), 0);
        let (held, _) = cache.get("seats", 30.0).expect("post-write entry preserved");
        assert_eq!(held.facts["v"].as_u64(), Some(2));

        // A warm draw takes the held read itself, never a copy of its rows.
        let (again, _) = cache.get("seats", 30.0).expect("held");
        assert!(std::ptr::eq(&*held, &*again), "two draws of one held read must share it");
        let mut own = again.clone();
        own.facts.insert("v".into(), serde_json::Value::from(7));
        assert_eq!(held.facts["v"].as_u64(), Some(2), "a draw's own write must not reach the held read");

        // 3. Dropping ColdFillGuard without commit (e.g. unwind) wakes waiters cleanly.
        cache.forget(&["seats"]);
        let ColdLookup::Lead(dropped_guard) = cache.lookup_cold("seats", 30.0, false, true) else {
            panic!("expected cold leader");
        };
        let c3 = Arc::clone(&cache);
        let retry_reader = thread::spawn(move || match c3.lookup_cold("seats", 30.0, false, true) {
            ColdLookup::Lead(g) => g.commit(page_v(3)),
            _ => panic!("waiter must retry and lead after dropped leader"),
        });
        crate::testwait::until("a waiter joins the flight", || cache.cold_flight_waiters("seats") > 0);
        drop(dropped_guard);
        assert!(retry_reader.join().unwrap() > 0);
        let (held, _) = cache.get("seats", 30.0).expect("retry entry committed");
        assert_eq!(held.facts["v"].as_u64(), Some(3));

        // 4. Bounded waits return Err(started_at) instead of hanging when a fill never finishes.
        let claim = lock(&cache.state).claim("seats").expect("claim inflight");
        assert!(cache.wait_inflight("seats", Duration::from_millis(20)).is_err());
        cache.cancel_fill("seats", claim);
        assert!(cache.wait_inflight("seats", Duration::from_millis(20)).is_ok());
        cache.forget(&["seats"]);
        let ColdLookup::Lead(hung_guard) = cache.lookup_cold("seats", 30.0, false, true) else {
            panic!("expected hung cold leader");
        };
        assert!(cache.lookup_cold_until("seats", 30.0, false, false, Some(Instant::now() + Duration::from_millis(20))).is_err());
        drop(hung_guard);
    }

    #[test]
    fn page_cache_sizes_memo_by_parsed_tree_heap_bytes_not_json_text_length() {
        let rows: Vec<serde_json::Value> = (0..50usize)
            .map(|i| {
                serde_json::json!({
                    "id": format!("r-{i:02}"),
                    "state": "open",
                    "seat": "alpha",
                    "n": i,
                })
            })
            .collect();
        let make_page = || PageData {
            state: "ok".into(),
            sources: Vec::new(),
            facts: serde_json::Map::from_iter([("rows".into(), serde_json::Value::Array(rows.clone()))]),
        };

        let sample = make_page();
        let json_text_len = serde_json::to_vec(&sample).unwrap().len();
        let tree_bytes = fleetd_infra::heap::json_object_bytes_unsampled(&sample.facts) as usize;
        assert!(
            tree_bytes > json_text_len * 3,
            "fixture must demonstrate >3x Value-tree inflation (json={json_text_len}, tree={tree_bytes})"
        );

        // Budget sized for 2 parsed trees (NOT 5): if sized by JSON text length, all 5 fit easily.
        let budget_two = tree_bytes * 2 + 4096;
        let cache = PageCache::from_settings(&ConsoleSettings {
            memo_max_bytes: budget_two,
            ..ConsoleSettings::default()
        });
        cache.put("p0".into(), make_page());
        let single_bytes = cache.held_for_test()[1];
        assert!(
            single_bytes >= tree_bytes,
            "single cached PageData must account for parsed Value-tree heap (>= {tree_bytes} B), not JSON text length ({json_text_len} B); got {single_bytes} B"
        );

        for i in 1..5 {
            cache.put(format!("p{i}"), make_page());
        }
        let [entries, bytes, ..] = cache.held_for_test();
        assert!(
            entries <= 2 && bytes <= budget_two,
            "budget for 2 parsed trees ({budget_two} B) must evict past 2 entries; held {entries} entries ({bytes} B)"
        );

        // Budget larger than 4x JSON text length, yet smaller than 1 parsed tree: must not retain oversized tree.
        let tiny_budget = (json_text_len * 4).max(1024);
        assert!(tiny_budget < tree_bytes, "fixture sanity: tiny_budget={tiny_budget} < tree_bytes={tree_bytes}");
        let tight = PageCache::from_settings(&ConsoleSettings {
            memo_max_bytes: tiny_budget,
            ..ConsoleSettings::default()
        });
        tight.put("oversized".into(), make_page());
        let tight_memo = tight.held_for_test();
        assert_eq!(
            tight_memo[0], 0,
            "entry whose parsed Value tree ({tree_bytes} B) exceeds budget ({tiny_budget} B) must not stay cached: {tight_memo:?}"
        );
    }

    #[test]
    fn hidden_view_reuses_arc_accounts_bytes_and_invalidates_on_replace() {
        let cache = PageCache::from_settings(&ConsoleSettings {
            memo_max_bytes: 1_048_576,
            ..ConsoleSettings::default()
        });
        let memo_bytes = |c: &PageCache| c.held_for_test()[1];
        let make = |text: &str| PageData {
            state: "ok".into(),
            sources: Vec::new(),
            facts: serde_json::Map::from_iter([
                ("rows".into(), serde_json::json!([{"fired": [text]}])),
            ]),
        };

        let first_gen = cache.put("whispers".into(), make("secret two words"));
        let (held1, g1) = cache.get("whispers", 60.0).unwrap();
        assert_eq!(g1, first_gen);
        let bytes_before = memo_bytes(&cache);
        let hide_calls = AtomicUsize::new(0);
        let run_hide = |h: &Held| {
            hide_calls.fetch_add(1, Ordering::SeqCst);
            let mut copy = PageData::clone(h);
            let changed = crate::signed::hide(&mut copy);
            if changed { (Held::from(copy), true) } else { (h.clone(), false) }
        };

        // Six unsigned draws of the same generation invoke `hide` exactly once and share one Arc.
        let mut prev: Option<Held> = None;
        for _ in 0..6 {
            let got = cache.hidden_for("whispers", g1, &held1, run_hide);
            assert_eq!(got.facts.get("hidden"), Some(&serde_json::Value::Bool(true)));
            if let Some(p) = &prev {
                assert!(got.ptr_eq(p), "warm unsigned draws must share cached hidden Arc");
            }
            prev = Some(got);
        }
        assert_eq!(hide_calls.load(Ordering::SeqCst), 1);
        assert!(cache.has_hidden("whispers"));
        assert!(memo_bytes(&cache) > bytes_before, "changed hidden view must be accounted in memo_bytes");

        // Replacing the entry immediately drops the old hidden view (never stale).
        let second_gen = cache.put("whispers".into(), make("clean-id"));
        assert!(!cache.has_hidden("whispers"));
        let (held2, g2) = cache.get("whispers", 60.0).unwrap();
        assert_eq!(g2, second_gen);
        let bytes_clean_before = memo_bytes(&cache);
        let clean = cache.hidden_for("whispers", g2, &held2, run_hide);
        assert!(clean.ptr_eq(&held2), "unchanged hidden view must share original Arc");
        assert_eq!(memo_bytes(&cache), bytes_clean_before, "unchanged hidden view must add 0 bytes");
        assert_eq!(hide_calls.load(Ordering::SeqCst), 2);

        // Background SWR fill with precomputed hidden view serves unsigned hits with 0 foreground hides.
        let claim = lock(&cache.state).claim("whispers").expect("claim fill");
        let fresh = Held::from(make("fresh two words"));
        let pre = run_hide(&fresh);
        assert!(cache.finish_fill_with_hidden("whispers".into(), claim, fresh, Some(pre)));
        let (held3, g3) = cache.get("whispers", 60.0).unwrap();
        let served = cache.hidden_for("whispers", g3, &held3, run_hide);
        assert_eq!(served.facts.get("hidden"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(hide_calls.load(Ordering::SeqCst), 3, "precomputed SWR hidden view must not re-run hide on draw");

        // Forgetting drops both primary and hidden bytes back to 0.
        cache.forget(&["whispers"]);
        assert_eq!(memo_bytes(&cache), 0);
    }

    #[test]
    fn cold_fill_draws_are_counted_apart_from_warm_samples() {
        let metrics = PageMetrics::new(64);
        let started = fleetd_infra::time::now_epoch();
        let settings = ConsoleSettings { page_start_grace_s: 0.0, page_window_s: 1800.0, ..Default::default() };
        // First-ever draw -> cold_ms; then warm draws 26,26,26,330; then one cold-fill draw at 700.
        metrics.note_page_wall_at("whispers", 5000.0, Some(0.0), false, started, true);
        for (i, wall) in [26.0, 26.0, 26.0, 330.0].into_iter().enumerate() {
            metrics.note_page_wall_at("whispers", wall, Some(0.0), false, started + 10.0 + i as f64, false);
        }
        metrics.note_page_wall_at("whispers", 700.0, Some(0.0), false, started + 20.0, true);
        let times = metrics.page_times_at(&settings, started + 30.0);
        let t = times.get("whispers").expect("whispers timing");
        assert_eq!(t.cold_ms, Some(5000.0));
        assert_eq!(t.draws, 4, "the cold-fill draw is not a warm draw: {t:?}");
        assert_eq!(t.p50_ms, Some(26.0));
        assert_eq!(t.p95_ms, Some(330.0), "nearest-rank p95 of 4 warm draws is the max");
        assert_eq!(t.second_ms, Some(26.0), "the corroborating second-slowest warm draw");
        assert_eq!(t.cold_fills, 1);
        assert_eq!(t.cold_fill_p95_ms, Some(700.0));

        let win = metrics.warm_samples_at("whispers", &settings, started + 30.0);
        assert_eq!(win.warm_ms.len(), 4);
        assert_eq!(win.cold_fills, 1);
    }

    #[test]
    fn idle_memo_hidden_and_json_entries_evict_while_active_and_core_entries_stay_warm() {
        let mut defaults = ConsoleSettings::default();
        assert_eq!((defaults.memo_hidden_idle_s, defaults.memo_idle_s), (300.0, 900.0));
        assert!(defaults.memo_idle_s > defaults.gauge_refresh_after_s);
        defaults.apply_overrides(serde_json::json!({"console.memo_idle_s": 0, "console.memo_hidden_idle_s": 0}).as_object().unwrap());
        assert_eq!((defaults.memo_idle_s, defaults.memo_hidden_idle_s), (0.0, 0.0));

        let heavy = |tag: &str| PageData {
            state: "ok".into(),
            sources: Vec::new(),
            facts: serde_json::Map::from_iter([(
                "rows".into(),
                serde_json::Value::Array(
                    (0..60usize).map(|i| serde_json::json!({"id": format!("{tag}-{i}"), "args": {"d": "two words"}})).collect(),
                ),
            )]),
        };
        let hide = |h: &Held| {
            let mut copy = PageData::clone(h);
            if crate::signed::hide(&mut copy) { (Held::from(copy), true) } else { (h.clone(), false) }
        };

        let cache = PageCache::from_settings(&ConsoleSettings {
            memo_hidden_idle_s: 1.0,
            memo_idle_s: 3.0,
            ..ConsoleSettings::default()
        });
        let g_trace = cache.put("trace".into(), heavy("t"));
        let g_whispers = cache.put("whispers".into(), heavy("w"));
        let _g_sessions = cache.put("sessions".into(), heavy("s"));
        let g_seats = cache.put("seats".into(), heavy("seats"));
        let _ = (cache.put("home".into(), page_v(1)), cache.put("landed".into(), page_v(2)));
        for (k, g) in [("trace", g_trace), ("whispers", g_whispers), ("seats", g_seats)] {
            let (h, got) = cache.get(k, 60.0).expect(k);
            assert_eq!(got, g);
            let _ = cache.hidden_for(k, g, &h, hide);
        }
        cache.put_json("trace", false, g_trace, 200, vec![b't'; 16_384]);
        cache.put_json("whispers", false, g_whispers, 200, vec![b'w'; 8_192]);
        let inflight = lock(&cache.state).claim("sessions").expect("claim");
        let [entries, b0, _, json] = cache.held_for_test();
        assert_eq!((entries, json), (6, 24_576));

        // Past memo_hidden_idle_s: idle hidden clones drop while primary data stays SWR-warm.
        let d_hidden = std::time::Duration::from_secs(2);
        for k in ["trace", "seats"] { cache.backdate_for_test(k, d_hidden); }
        let [entries, b1, ..] = cache.held_for_test();
        assert!(!cache.has_hidden("trace") && !cache.has_hidden("seats") && cache.has_hidden("whispers"));
        assert_eq!(entries, 6);
        assert!(b1 < b0);

        // Past memo_idle_s: idle non-core `trace` + its JSON evict; active, inflight, and core stay.
        let d_idle = std::time::Duration::from_secs(4);
        for k in ["trace", "seats", "home", "landed", "sessions"] { cache.backdate_for_test(k, d_idle); }
        let [entries, _, _, json] = cache.held_for_test();
        assert_eq!((entries, json), (5, 8_192));
        assert!(cache.get("trace", 3600.0).is_none());
        for k in ["whispers", "seats", "home", "landed", "sessions"] {
            assert!(cache.get(k, 3600.0).is_some(), "{k} must stay warm");
        }
        cache.cancel_fill("sessions", inflight);

        // Rollback (0.0) disables idle eviction.
        let off = PageCache::from_settings(&ConsoleSettings { memo_idle_s: 0.0, memo_hidden_idle_s: 0.0, ..Default::default() });
        let g = off.put("trace".into(), heavy("off"));
        let (h, _) = off.get("trace", 60.0).unwrap();
        let _ = off.hidden_for("trace", g, &h, hide);
        off.backdate_for_test("trace", d_idle);
        assert_eq!(off.held_for_test()[0], 1);
        assert!(off.has_hidden("trace"));
    }
}
