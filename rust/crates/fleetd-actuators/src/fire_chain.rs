//! `FLCHAIN2` verification, stat-cached steady-state reads, locked appends, and active-stop loading
//! for Fire homes whose ledgers carry `.chain` sidecars.

use crate::fire::{
    is_racy_clean, ledger_stat_key, now_unix_ns, LedgerStatKey, StopRecord,
    TamperError,
};
use crate::fire_stops;
use crate::fire_store::{Home as StoreHome, Machine};
use fleetd_infra::fs::{chain, open_no_follow, read_regular};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const FLCHAIN2_CACHE_MAX: usize = 64;
const FLCHAIN2_PROBE_BYTES: usize = 64;
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(5);

#[derive(Clone)]
enum CachedFlchain2Verdict {
    Tampered(TamperError),
    Valid(chain::Seal),
}

struct Flchain2Memo {
    used: u64,
    ledger_stat: LedgerStatKey,
    chain_stat: LedgerStatKey,
    racy_clean: bool,
    locked_append_verified: bool,
    ledger_head: Vec<u8>,
    ledger_tail: Vec<u8>,
    verdict: CachedFlchain2Verdict,
}

#[derive(Default)]
struct Flchain2Cache {
    clock: u64,
    entries: BTreeMap<PathBuf, Flchain2Memo>,
}

static FLCHAIN2_CACHE: OnceLock<Mutex<Flchain2Cache>> = OnceLock::new();

struct ReadOnlyMachine;

impl Machine for ReadOnlyMachine {
    fn clock(&self) -> f64 {
        0.0
    }

    fn token(&self, _nbytes: usize) -> String {
        String::new()
    }

    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn host(&self) -> String {
        String::new()
    }
}

fn tamper(path: &Path, reason: impl Into<String>) -> TamperError {
    TamperError {
        path: path.to_path_buf(),
        line: 0,
        reason: reason.into(),
    }
}

fn evict_cache(path: &Path) {
    let Some(cache) = FLCHAIN2_CACHE.get() else {
        return;
    };
    if let Ok(mut guard) = cache.lock() {
        guard.entries.remove(path);
    }
}

fn lookup_cache(
    path: &Path,
    ledger_stat: LedgerStatKey,
    chain_stat: LedgerStatKey,
) -> Option<Result<chain::Seal, TamperError>> {
    let cache = FLCHAIN2_CACHE.get()?;
    let mut guard = cache.lock().ok()?;
    let tick = guard.clock.wrapping_add(1);
    guard.clock = tick;
    let memo = guard.entries.get_mut(path)?;
    if memo.ledger_stat != ledger_stat || memo.chain_stat != chain_stat || !memo.racy_clean {
        return None;
    }
    memo.used = tick;
    match &memo.verdict {
        CachedFlchain2Verdict::Valid(seal) => Some(Ok(seal.clone())),
        CachedFlchain2Verdict::Tampered(err) => Some(Err(err.clone())),
    }
}

fn lookup_valid_seal_for_append(
    path: &Path,
    ledger_stat: LedgerStatKey,
    chain_stat: LedgerStatKey,
) -> Option<(chain::Seal, Vec<u8>, Vec<u8>)> {
    let cache = FLCHAIN2_CACHE.get()?;
    let mut guard = cache.lock().ok()?;
    let tick = guard.clock.wrapping_add(1);
    guard.clock = tick;
    let memo = guard.entries.get_mut(path)?;
    if memo.ledger_stat != ledger_stat
        || memo.chain_stat != chain_stat
        || !(memo.racy_clean || memo.locked_append_verified)
    {
        return None;
    }
    let CachedFlchain2Verdict::Valid(seal) = &memo.verdict else {
        return None;
    };
    memo.used = tick;
    Some((
        seal.clone(),
        memo.ledger_head.clone(),
        memo.ledger_tail.clone(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn store_cache(
    path: &Path,
    ledger_stat: LedgerStatKey,
    chain_stat: LedgerStatKey,
    racy_clean: bool,
    locked_append_verified: bool,
    ledger_head: Vec<u8>,
    ledger_tail: Vec<u8>,
    verdict: CachedFlchain2Verdict,
) {
    let cache = FLCHAIN2_CACHE.get_or_init(|| Mutex::new(Flchain2Cache::default()));
    let Ok(mut guard) = cache.lock() else {
        return;
    };
    let tick = guard.clock.wrapping_add(1);
    guard.clock = tick;
    if guard.entries.len() >= FLCHAIN2_CACHE_MAX && !guard.entries.contains_key(path) {
        let drop_n = (FLCHAIN2_CACHE_MAX / 4).max(1);
        let mut by_age: Vec<(u64, PathBuf)> = guard
            .entries
            .iter()
            .map(|(k, m)| (m.used, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(u, _)| *u);
        for (_, old_path) in by_age.into_iter().take(drop_n) {
            guard.entries.remove(&old_path);
        }
    }
    guard.entries.insert(
        path.to_path_buf(),
        Flchain2Memo {
            used: tick,
            ledger_stat,
            chain_stat,
            racy_clean,
            locked_append_verified,
            ledger_head,
            ledger_tail,
            verdict,
        },
    );
}

fn read_ledger_probes(file: &File, len: u64) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let probe_len = (len as usize).min(FLCHAIN2_PROBE_BYTES);
    let mut head = vec![0u8; probe_len];
    let mut tail = vec![0u8; probe_len];
    if probe_len > 0 {
        file.read_exact_at(&mut head, 0)?;
        file.read_exact_at(&mut tail, len - probe_len as u64)?;
    }
    Ok((head, tail))
}

fn chain_tail_matches(cfile: &File, chain_len: u64, seal: &chain::Seal) -> bool {
    let min_chain = (chain::MAGIC.len() + chain::RECORD) as u64;
    let record_bytes = chain_len.saturating_sub(chain::MAGIC.len() as u64);
    if chain_len < min_chain || !record_bytes.is_multiple_of(chain::RECORD as u64) {
        return false;
    }
    let mut rec = [0u8; chain::RECORD];
    if cfile
        .read_exact_at(&mut rec, chain_len - chain::RECORD as u64)
        .is_err()
    {
        return false;
    }
    const WORD_BYTES: usize = std::mem::size_of::<u64>();
    let word = |k: usize| {
        u64::from_le_bytes(
            rec[k * WORD_BYTES..k * WORD_BYTES + WORD_BYTES]
                .try_into()
                .expect("8 bytes"),
        )
    };
    word(0) == seal.dev
        && word(1) == seal.ino
        && word(3) == seal.end
        && rec[64..96] == seal.mark
}

/// Whether `path` carries a `.chain` sidecar. An uncheckable path fails closed as tampered.
pub(crate) fn has_chain(path: &Path) -> Result<bool, TamperError> {
    let cp = chain::chain_path(path);
    match fs::symlink_metadata(&cp) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(tamper(&cp, format!("cannot check append chain: {e}"))),
    }
}

fn verify_flchain2_at(
    path: &Path,
    now_ns: i128,
    use_cache: bool,
) -> Result<chain::Seal, TamperError> {
    let cp = chain::chain_path(path);
    let lmeta = fs::symlink_metadata(path).map_err(|e| {
        evict_cache(path);
        tamper(path, format!("FLCHAIN2 ledger stat failed: {e}"))
    })?;
    if !lmeta.file_type().is_file() {
        evict_cache(path);
        return Err(tamper(path, "FLCHAIN2 ledger is not a regular file"));
    }
    let cmeta = fs::symlink_metadata(&cp).map_err(|e| {
        evict_cache(path);
        tamper(&cp, format!("FLCHAIN2 chain stat failed: {e}"))
    })?;
    if !cmeta.file_type().is_file() {
        evict_cache(path);
        return Err(tamper(&cp, "FLCHAIN2 chain is not a regular file"));
    }
    if use_cache {
        let ledger_stat = ledger_stat_key(&lmeta);
        let chain_stat = ledger_stat_key(&cmeta);
        if let Some(hit) = lookup_cache(path, ledger_stat, chain_stat) {
            return hit;
        }
    }

    let mut ro = OpenOptions::new();
    ro.read(true);
    let mut cfile = open_no_follow(&cp, &mut ro, true).map_err(|e| {
        evict_cache(path);
        tamper(&cp, format!("FLCHAIN2 chain open failed: {e}"))
    })?;
    let copened = cfile.metadata().map_err(|e| {
        evict_cache(path);
        tamper(&cp, format!("FLCHAIN2 chain stat failed: {e}"))
    })?;
    if !copened.is_file() {
        evict_cache(path);
        return Err(tamper(&cp, "FLCHAIN2 chain is not a regular file"));
    }
    let opened_cstat = ledger_stat_key(&copened);

    let lfile = open_no_follow(path, &mut ro, true).map_err(|e| {
        evict_cache(path);
        tamper(path, format!("FLCHAIN2 ledger open failed: {e}"))
    })?;
    let lopened = lfile.metadata().map_err(|e| {
        evict_cache(path);
        tamper(path, format!("FLCHAIN2 ledger stat failed: {e}"))
    })?;
    if !lopened.is_file() {
        evict_cache(path);
        return Err(tamper(path, "FLCHAIN2 ledger is not a regular file"));
    }
    let opened_lstat = ledger_stat_key(&lopened);
    let racy_clean = is_racy_clean(&opened_lstat, now_ns) && is_racy_clean(&opened_cstat, now_ns);
    let record_verdict = |verdict: CachedFlchain2Verdict, head: Vec<u8>, tail: Vec<u8>| {
        if use_cache {
            store_cache(
                path,
                opened_lstat,
                opened_cstat,
                racy_clean,
                false,
                head,
                tail,
                verdict,
            );
        } else {
            evict_cache(path);
        }
    };

    let min_chain = (chain::MAGIC.len() + chain::RECORD) as u64;
    let record_bytes = copened.len().saturating_sub(chain::MAGIC.len() as u64);
    if copened.len() < min_chain || !record_bytes.is_multiple_of(chain::RECORD as u64) {
        let err = tamper(&cp, "FLCHAIN2 chain truncated or misaligned");
        record_verdict(CachedFlchain2Verdict::Tampered(err.clone()), Vec::new(), Vec::new());
        return Err(err);
    }
    let mut magic = [0u8; 8];
    if let Err(e) = cfile.read_exact(&mut magic) {
        let err = tamper(&cp, format!("FLCHAIN2 chain header read failed: {e}"));
        record_verdict(CachedFlchain2Verdict::Tampered(err.clone()), Vec::new(), Vec::new());
        return Err(err);
    }
    if &magic != chain::MAGIC {
        let err = tamper(&cp, "FLCHAIN2 chain header mismatch");
        record_verdict(CachedFlchain2Verdict::Tampered(err.clone()), Vec::new(), Vec::new());
        return Err(err);
    }

    match chain::verify(&lfile, path, &cp) {
        Ok(seal) => {
            let (head, tail) = if use_cache {
                read_ledger_probes(&lfile, lopened.len()).unwrap_or_default()
            } else {
                (Vec::new(), Vec::new())
            };
            record_verdict(CachedFlchain2Verdict::Valid(seal.clone()), head, tail);
            Ok(seal)
        }
        Err(why) => {
            let err = tamper(path, format!("FLCHAIN2 verification failed: {why}"));
            record_verdict(CachedFlchain2Verdict::Tampered(err.clone()), Vec::new(), Vec::new());
            Err(err)
        }
    }
}

pub(crate) fn verify_flchain2(path: &Path) -> Result<chain::Seal, TamperError> {
    verify_flchain2_at(path, now_unix_ns(), true)
}

fn verify_flchain2_uncached(path: &Path) -> Result<chain::Seal, TamperError> {
    verify_flchain2_at(path, now_unix_ns(), false)
}

struct LockedPair {
    lfile: File,
    lmeta: fs::Metadata,
    lstat: LedgerStatKey,
    cfile: File,
    cmeta: fs::Metadata,
    cstat: LedgerStatKey,
}

fn open_locked_pair(path: &Path, cp: &Path) -> Result<LockedPair, ()> {
    let mut ro = OpenOptions::new();
    ro.read(true);
    let lfile = open_no_follow(path, &mut ro, true).map_err(|_| ())?;
    let lmeta = lfile.metadata().map_err(|_| ())?;
    if !lmeta.is_file() {
        return Err(());
    }
    let lstat = ledger_stat_key(&lmeta);
    let path_lmeta = fs::symlink_metadata(path).map_err(|_| ())?;
    if !path_lmeta.file_type().is_file() || ledger_stat_key(&path_lmeta) != lstat {
        return Err(());
    }

    let cfile = open_no_follow(cp, &mut ro, true).map_err(|_| ())?;
    let cmeta = cfile.metadata().map_err(|_| ())?;
    if !cmeta.is_file() {
        return Err(());
    }
    let cstat = ledger_stat_key(&cmeta);
    let path_cmeta = fs::symlink_metadata(cp).map_err(|_| ())?;
    if !path_cmeta.file_type().is_file() || ledger_stat_key(&path_cmeta) != cstat {
        return Err(());
    }
    Ok(LockedPair {
        lfile,
        lmeta,
        lstat,
        cfile,
        cmeta,
        cstat,
    })
}

fn cached_seal_under_lock(path: &Path, pair: &LockedPair) -> Option<chain::Seal> {
    let (seal, cached_head, cached_tail) =
        lookup_valid_seal_for_append(path, pair.lstat, pair.cstat)?;
    if !seal.holds(&pair.lmeta)
        || seal.dev != pair.lstat.dev
        || seal.ino != pair.lstat.ino
        || seal.end != pair.lmeta.len()
        || !chain_tail_matches(&pair.cfile, pair.cmeta.len(), &seal)
    {
        return None;
    }
    if pair.lmeta.len() > 0 && (cached_head.is_empty() || cached_tail.is_empty()) {
        return None;
    }
    let Ok((head, tail)) = read_ledger_probes(&pair.lfile, pair.lmeta.len()) else {
        return None;
    };
    (head == cached_head && tail == cached_tail).then_some(seal)
}

fn cache_post_append_seal(
    path: &Path,
    cp: &Path,
    lfile: &File,
    cfile: &File,
    new_seal: chain::Seal,
) -> bool {
    let Ok(post_lmeta) = lfile.metadata() else {
        return false;
    };
    let Ok(post_cmeta) = cfile.metadata() else {
        return false;
    };
    if !post_lmeta.is_file() || !post_cmeta.is_file() {
        return false;
    }
    let post_lstat = ledger_stat_key(&post_lmeta);
    let post_cstat = ledger_stat_key(&post_cmeta);
    let Ok(path_lmeta) = fs::symlink_metadata(path) else {
        return false;
    };
    let Ok(path_cmeta) = fs::symlink_metadata(cp) else {
        return false;
    };
    if !path_lmeta.file_type().is_file()
        || ledger_stat_key(&path_lmeta) != post_lstat
        || !path_cmeta.file_type().is_file()
        || ledger_stat_key(&path_cmeta) != post_cstat
    {
        return false;
    }
    if !new_seal.holds(&post_lmeta)
        || new_seal.dev != post_lstat.dev
        || new_seal.ino != post_lstat.ino
        || new_seal.end != post_lmeta.len()
        || !chain_tail_matches(cfile, post_cmeta.len(), &new_seal)
    {
        return false;
    }
    let Ok((head, tail)) = read_ledger_probes(lfile, post_lmeta.len()) else {
        return false;
    };
    let now_ns = now_unix_ns();
    let racy_clean = is_racy_clean(&post_lstat, now_ns) && is_racy_clean(&post_cstat, now_ns);
    store_cache(
        path,
        post_lstat,
        post_cstat,
        racy_clean,
        true,
        head,
        tail,
        CachedFlchain2Verdict::Valid(new_seal),
    );
    true
}

/// Verify an existing `FLCHAIN2` ledger under its writer lock — reusing a verified cached
/// `Valid(seal)` only on exact opened-fd stat, seal-identity, ledger-probe, and `.chain`-tail
/// match, otherwise running full uncached verification — and append one JSON line.
pub(crate) fn append_flchain2(path: &Path, row: &Value) -> Result<(), TamperError> {
    let mut bytes =
        serde_json::to_vec(row).map_err(|e| tamper(path, format!("FLCHAIN2 encode error: {e}")))?;
    bytes.push(b'\n');
    let _guard = chain::lock(path, Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| tamper(path, format!("FLCHAIN2 lock error: {e}")))?;
    let cp = chain::chain_path(path);
    let opened = open_locked_pair(path, &cp).ok();
    let cached_seal = opened
        .as_ref()
        .and_then(|pair| cached_seal_under_lock(path, pair));
    let verified = match cached_seal {
        Some(seal) => seal,
        None => {
            evict_cache(path);
            verify_flchain2_uncached(path)?
        }
    };
    let mut seal = Some(verified);
    chain::append_bytes(path, &mut seal, &bytes).map_err(|e| {
        evict_cache(path);
        tamper(path, format!("FLCHAIN2 append failed: {e}"))
    })?;
    let cached = match (seal, opened.as_ref()) {
        (Some(new_seal), Some(pair)) => {
            cache_post_append_seal(path, &cp, &pair.lfile, &pair.cfile, new_seal)
        }
        _ => false,
    };
    if !cached {
        evict_cache(path);
    }
    Ok(())
}

fn ancestor_parents(root: &Path, tid: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut cur = tid.to_owned();
    while seen.insert(cur.clone()) {
        let rec_path = root.join("traj").join(&cur).join("record.json");
        let parent = read_regular(&rec_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| {
                v.get("parent")
                    .or_else(|| v.get("parent_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        let Some(p) = parent else {
            break;
        };
        out.insert(cur, p.clone());
        cur = p;
    }
    out
}

fn normalize_stop(mut rec: Map<String, Value>) -> Map<String, Value> {
    let scope = rec.get("scope").and_then(Value::as_str).unwrap_or("");
    let target = rec
        .get("target")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty());
    let is_stop_record = rec.contains_key("stop_id");
    match scope {
        "all" => {}
        "*" => {
            rec.insert("scope".into(), Value::String("all".into()));
        }
        "one" | "tree" if target.is_some() => {}
        other if !other.is_empty() && is_stop_record && target.is_none() => {
            let target_id = other.to_owned();
            rec.insert("scope".into(), Value::String("one".into()));
            rec.insert("target".into(), Value::String(target_id));
        }
        _ => {
            rec.insert("scope".into(), Value::String("all".into()));
            rec.entry("why".to_owned())
                .or_insert_with(|| Value::String("malformed active stop holds everything".into()));
        }
    }
    rec
}

fn stop_to_record(rec: &Map<String, Value>) -> StopRecord {
    let stop_id = rec
        .get("id")
        .or_else(|| rec.get("stop_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?")
        .to_owned();
    let scope = match rec.get("scope").and_then(Value::as_str) {
        Some("one") | Some("tree") => rec
            .get("target")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .unwrap_or("*")
            .to_owned(),
        Some("all") | Some("*") => "*".to_owned(),
        Some(other) if !other.is_empty() && rec.contains_key("stop_id") => other.to_owned(),
        _ => "*".to_owned(),
    };
    let reason = rec
        .get("why")
        .or_else(|| rec.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let actor = rec
        .get("by")
        .or_else(|| rec.get("actor"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?")
        .to_owned();
    let ts = rec
        .get("at")
        .and_then(Value::as_str)
        .and_then(UtcTimestamp::parse_iso_utc)
        .map(|t| t.as_unix_f64().max(0.0) as u64)
        .or_else(|| rec.get("ts").and_then(Value::as_u64))
        .unwrap_or(0);
    StopRecord {
        stop_id,
        scope,
        reason,
        actor,
        ts,
    }
}

/// Verify `stops/ledger.jsonl` via `FLCHAIN2` (stat-cached) and load active stops from
/// `stops/active/*.json` via `fire_stops`.
pub(crate) fn active_stops_flchain2(
    root: &Path,
    traj_id: Option<&str>,
) -> Result<Vec<StopRecord>, TamperError> {
    let ledger = root.join("stops").join("ledger.jsonl");
    verify_flchain2(&ledger)?;

    let active_dir = root.join("stops").join("active");
    match fs::symlink_metadata(&active_dir) {
        Ok(m) if !m.file_type().is_dir() => {
            return Err(tamper(&active_dir, "stops/active is not a directory"));
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(tamper(&active_dir, format!("cannot check stops/active: {e}")));
        }
        _ => {}
    }

    let store = StoreHome::at(root, &ReadOnlyMachine);
    let raw: Vec<Map<String, Value>> = fire_stops::active(&store)
        .map_err(|e| tamper(&active_dir, e))?
        .into_iter()
        .map(normalize_stop)
        .collect();

    let selected = match traj_id {
        None => raw,
        Some(tid) => {
            let parents = raw
                .iter()
                .any(|s| s.get("scope").and_then(Value::as_str) == Some("tree"))
                .then(|| ancestor_parents(root, tid));
            fire_stops::covering(&store, tid, Some(&raw), parents.as_ref())
                .map_err(|e| tamper(&active_dir, e))?
        }
    };
    Ok(selected.iter().map(stop_to_record).collect())
}

pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let Some(cache) = FLCHAIN2_CACHE.get() else {
        return Vec::new();
    };
    vec![fleetd_infra::heap::Reading::new(
        "actuators.flchain2_ledger",
        "fire_chain.rs:FLCHAIN2_CACHE",
        "FLCHAIN2_CACHE_MAX",
    )
    .bound(FLCHAIN2_CACHE_MAX)
    .read(cache, |r, held| r.entries(held.entries.len()))]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn flchain2_racy_clean_stat_cache_reads_zero_bytes_and_invalidates_on_change() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "fire-flchain2-cache-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let ledger = root.join("admissions.jsonl");
        {
            let _guard =
                chain::lock(&ledger, Instant::now() + Duration::from_secs(10), LOCK_POLL).unwrap();
            let mut seal = None;
            let mut row = serde_json::to_vec(&serde_json::json!({
                "kind": "admission",
                "go": true,
                "pad": "a".repeat(1024),
            }))
            .unwrap();
            row.push(b'\n');
            for _ in 0..256 {
                chain::append_bytes(&ledger, &mut seal, &row).unwrap();
            }
        }
        let lstat = ledger_stat_key(&fs::symlink_metadata(&ledger).unwrap());
        let cstat = ledger_stat_key(&fs::symlink_metadata(chain::chain_path(&ledger)).unwrap());
        let future_ns = lstat
            .mtime_ns
            .max(lstat.ctime_ns)
            .max(cstat.mtime_ns)
            .max(cstat.ctime_ns)
            + 5_000_000_000;

        verify_flchain2_at(&ledger, future_ns, true).unwrap();

        let self_probe = fleetd_infra::proc::thread_read_bytes()
            .zip(fleetd_infra::proc::thread_read_bytes())
            .map(|(a, b)| b.saturating_sub(a))
            .unwrap_or(0);
        let r0 = fleetd_infra::proc::thread_read_bytes();
        for _ in 0..5 {
            verify_flchain2_at(&ledger, future_ns, true).unwrap();
        }
        if let Some(delta) = r0
            .zip(fleetd_infra::proc::thread_read_bytes())
            .map(|(a, b)| b.saturating_sub(a))
        {
            assert!(
                delta <= self_probe.saturating_add(16),
                "racy-clean unchanged FLCHAIN2 ledger must read 0 file bytes (delta={delta}, self_probe={self_probe})"
            );
        }

        // Modifying 1 byte immediately invalidates the cache and fails closed.
        let mut raw = fs::read(&ledger).unwrap();
        raw[10] ^= 0x01;
        fs::write(&ledger, &raw).unwrap();
        assert!(verify_flchain2_at(&ledger, future_ns + 5_000_000_000, true).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn append_flchain2_bypasses_stat_cache_and_verifies_uncached() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "fire-flchain2-append-cache-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let ledger = root.join("admissions.jsonl");
        let chain_file = chain::chain_path(&ledger);
        {
            let _guard =
                chain::lock(&ledger, Instant::now() + Duration::from_secs(10), LOCK_POLL).unwrap();
            let mut seal = None;
            let mut row = serde_json::to_vec(&serde_json::json!({
                "kind": "admission",
                "go": true,
                "pad": "b".repeat(1024),
            }))
            .unwrap();
            row.push(b'\n');
            for _ in 0..256 {
                chain::append_bytes(&ledger, &mut seal, &row).unwrap();
            }
        }
        let ledger_len = fs::metadata(&ledger).unwrap().len();
        assert!(ledger_len >= 256 * 1024);

        let lstat = ledger_stat_key(&fs::symlink_metadata(&ledger).unwrap());
        let cstat = ledger_stat_key(&fs::symlink_metadata(&chain_file).unwrap());

        // 1. Poison FLCHAIN2_CACHE with a stale racy-clean Tampered entry on a valid ledger:
        //    append_flchain2 must never reuse a cached Tampered verdict, verify uncached on disk,
        //    and succeed.
        store_cache(
            &ledger,
            lstat,
            cstat,
            true,
            false,
            Vec::new(),
            Vec::new(),
            CachedFlchain2Verdict::Tampered(tamper(&ledger, "stale cached tamper")),
        );
        assert!(
            matches!(lookup_cache(&ledger, lstat, cstat), Some(Err(_))),
            "poisoned cache entry must be active before append_flchain2"
        );
        append_flchain2(
            &ledger,
            &serde_json::json!({"kind": "admission", "go": true, "step": 1}),
        )
        .expect("append_flchain2 must verify uncached instead of trusting stale Tampered cache");

        // 2. Back-to-back append_flchain2 calls reuse the verified locked-append cache in O(1)
        //    bytes instead of re-reading & re-hashing the whole ~260 KiB ledger.
        let r0 = fleetd_infra::proc::thread_read_bytes();
        append_flchain2(
            &ledger,
            &serde_json::json!({"kind": "admission", "go": true, "step": 2}),
        )
        .expect("append_flchain2 should reuse verified post-append cache");
        append_flchain2(
            &ledger,
            &serde_json::json!({"kind": "admission", "go": true, "step": 3}),
        )
        .expect("second back-to-back append_flchain2 should also hit cache");
        if let Some(delta) = r0
            .zip(fleetd_infra::proc::thread_read_bytes())
            .map(|(a, b)| b.saturating_sub(a))
        {
            assert!(
                delta < 64 * 1024,
                "back-to-back append_flchain2 must read O(1) bytes (delta={delta}, expected < 64 KiB)"
            );
        }

        // 3. Corrupt 1 byte of `.chain`, then plant a poisoned racy-clean Valid(seal) entry for
        //    the corrupted file's exact stat keys: append_flchain2 must bypass the poisoned cache
        //    entry, reject during uncached verification, leave ledger size unchanged, and evict
        //    the poisoned entry.
        let valid_seal = verify_flchain2(&ledger).unwrap();
        let (head3, tail3) =
            read_ledger_probes(&File::open(&ledger).unwrap(), fs::metadata(&ledger).unwrap().len())
                .unwrap();
        let mut raw_chain = fs::read(&chain_file).unwrap();
        let last = raw_chain.len() - 1;
        raw_chain[last] ^= 0x01;
        fs::write(&chain_file, &raw_chain).unwrap();

        let lstat3 = ledger_stat_key(&fs::symlink_metadata(&ledger).unwrap());
        let cstat3 = ledger_stat_key(&fs::symlink_metadata(&chain_file).unwrap());
        store_cache(
            &ledger,
            lstat3,
            cstat3,
            true,
            true,
            head3,
            tail3,
            CachedFlchain2Verdict::Valid(valid_seal),
        );
        assert!(
            matches!(lookup_cache(&ledger, lstat3, cstat3), Some(Ok(_))),
            "poisoned Valid cache entry must be active before append_flchain2"
        );

        let len_corrupt = fs::metadata(&ledger).unwrap().len();
        let err = append_flchain2(
            &ledger,
            &serde_json::json!({"kind": "admission", "go": true, "step": 4}),
        )
        .expect_err("append_flchain2 must refuse a corrupted .chain even when cached Valid");
        assert!(
            err.reason.contains("FLCHAIN2 verification failed"),
            "rejection must come from uncached verification before append_bytes: {err}"
        );
        assert_eq!(
            fs::metadata(&ledger).unwrap().len(),
            len_corrupt,
            "corrupted chain must not be appended to"
        );
        assert!(
            lookup_cache(&ledger, lstat3, cstat3).is_none(),
            "poisoned cache entry must be evicted on uncached verification failure"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
