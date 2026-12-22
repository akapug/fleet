//! `FLCHAIN2` verification, stat-cached steady-state reads, locked appends, and active-stop loading
//! for Fire homes whose ledgers carry `.chain` sidecars.

use crate::fire::{
    is_racy_clean, ledger_stat_key, now_unix_ns, LedgerStatKey, LiftRecord, StopRecord,
    TamperError, EXIT_NOT_FOUND, EXIT_TAMPERED,
};
use crate::fire_stops;
use crate::fire_store::{Home as StoreHome, Machine};
use fleetd_infra::fs::{chain, open_no_follow, read_regular};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const FLCHAIN2_CACHE_MAX: usize = 64;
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

fn store_cache(
    path: &Path,
    ledger_stat: LedgerStatKey,
    chain_stat: LedgerStatKey,
    racy_clean: bool,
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
            verdict,
        },
    );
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
    let record_verdict = |verdict: CachedFlchain2Verdict| {
        if use_cache {
            store_cache(path, opened_lstat, opened_cstat, racy_clean, verdict);
        } else {
            evict_cache(path);
        }
    };

    let min_chain = (chain::MAGIC.len() + chain::RECORD) as u64;
    let record_bytes = copened.len().saturating_sub(chain::MAGIC.len() as u64);
    if copened.len() < min_chain || !record_bytes.is_multiple_of(chain::RECORD as u64) {
        let err = tamper(&cp, "FLCHAIN2 chain truncated or misaligned");
        record_verdict(CachedFlchain2Verdict::Tampered(err.clone()));
        return Err(err);
    }
    let mut magic = [0u8; 8];
    if let Err(e) = cfile.read_exact(&mut magic) {
        let err = tamper(&cp, format!("FLCHAIN2 chain header read failed: {e}"));
        record_verdict(CachedFlchain2Verdict::Tampered(err.clone()));
        return Err(err);
    }
    if &magic != chain::MAGIC {
        let err = tamper(&cp, "FLCHAIN2 chain header mismatch");
        record_verdict(CachedFlchain2Verdict::Tampered(err.clone()));
        return Err(err);
    }

    match chain::verify(&lfile, path, &cp) {
        Ok(seal) => {
            record_verdict(CachedFlchain2Verdict::Valid(seal.clone()));
            Ok(seal)
        }
        Err(why) => {
            let err = tamper(path, format!("FLCHAIN2 verification failed: {why}"));
            record_verdict(CachedFlchain2Verdict::Tampered(err.clone()));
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

/// Verify an existing `FLCHAIN2` ledger under its writer lock (bypassing the stat cache) and
/// append one JSON line.
pub(crate) fn append_flchain2(path: &Path, row: &Value) -> Result<(), TamperError> {
    let mut bytes =
        serde_json::to_vec(row).map_err(|e| tamper(path, format!("FLCHAIN2 encode error: {e}")))?;
    bytes.push(b'\n');
    let _guard = chain::lock(path, Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| tamper(path, format!("FLCHAIN2 lock error: {e}")))?;
    evict_cache(path);
    let verified = verify_flchain2_uncached(path)?;
    let mut seal = Some(verified);
    chain::append_bytes(path, &mut seal, &bytes).map_err(|e| {
        evict_cache(path);
        tamper(path, format!("FLCHAIN2 append failed: {e}"))
    })?;
    evict_cache(path);
    Ok(())
}

fn valid_stop_id(stop_id: &str) -> bool {
    !stop_id.is_empty()
        && !stop_id.starts_with('.')
        && !stop_id.contains(['/', '\\', '\0'])
        && !stop_id.contains("..")
}

/// Record a stop on a `FLCHAIN2` Fire home: verify `stops/ledger.jsonl` uncached under lock,
/// write `stops/active/<stop_id>.json`, and append the sealed stop row to `stops/ledger.jsonl`.
pub(crate) fn add_stop_flchain2(root: &Path, stop: &StopRecord) -> Result<(), TamperError> {
    let ledger = root.join("stops").join("ledger.jsonl");
    if !valid_stop_id(&stop.stop_id) {
        return Err(tamper(&ledger, format!("invalid stop id: {}", stop.stop_id)));
    }
    let is_global = matches!(stop.scope.as_str(), "*" | "all" | "");
    let mut rec = Map::new();
    rec.insert("id".into(), Value::String(stop.stop_id.clone()));
    rec.insert(
        "scope".into(),
        Value::String(if is_global { "all" } else { "one" }.into()),
    );
    rec.insert(
        "target".into(),
        if is_global {
            Value::Null
        } else {
            Value::String(stop.scope.clone())
        },
    );
    rec.insert("by".into(), Value::String(stop.actor.clone()));
    rec.insert("why".into(), Value::String(stop.reason.clone()));
    rec.insert(
        "at".into(),
        Value::String(crate::fire_store::stamp(stop.ts as f64)),
    );

    let mut row = rec.clone();
    row.insert("kind".into(), Value::String("stop".into()));
    let mut bytes = serde_json::to_vec(&Value::Object(row))
        .map_err(|e| tamper(&ledger, format!("FLCHAIN2 stop encode error: {e}")))?;
    bytes.push(b'\n');

    let _guard = chain::lock(&ledger, Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| tamper(&ledger, format!("FLCHAIN2 lock error: {e}")))?;
    evict_cache(&ledger);
    let verified = verify_flchain2_uncached(&ledger)?;

    let store = StoreHome::at(root, &ReadOnlyMachine);
    let (active_dir, _) = fire_stops::dirs(&store).map_err(|e| tamper(&ledger, e))?;
    let active_path = active_dir.join(format!("{}.json", stop.stop_id));
    crate::fire_store::write_private_json(&active_path, &rec, "the stop")
        .map_err(|e| tamper(&active_path, e))?;

    let mut seal = Some(verified);
    chain::append_bytes(&ledger, &mut seal, &bytes).map_err(|e| {
        evict_cache(&ledger);
        tamper(&ledger, format!("FLCHAIN2 stop append failed: {e}"))
    })?;
    evict_cache(&ledger);
    Ok(())
}

/// Lift an active stop on a `FLCHAIN2` Fire home: verify `stops/ledger.jsonl` uncached under lock,
/// move `stops/active/<stop_id>.json` into `stops/lifted/`, and append the sealed lift row.
pub(crate) fn lift_stop_flchain2(root: &Path, lift: &LiftRecord) -> Result<(), (i32, String)> {
    let ledger = root.join("stops").join("ledger.jsonl");
    if !valid_stop_id(&lift.stop_id) {
        return Err((EXIT_NOT_FOUND, format!("invalid stop id: {}", lift.stop_id)));
    }
    let at = crate::fire_store::stamp(lift.ts as f64);
    let mut row = Map::new();
    row.insert("kind".into(), Value::String("lift".into()));
    row.insert("id".into(), Value::String(lift.stop_id.clone()));
    row.insert("by".into(), Value::String(lift.actor.clone()));
    row.insert("why".into(), Value::String(lift.reason.clone()));
    row.insert("at".into(), Value::String(at.clone()));
    let mut bytes = serde_json::to_vec(&Value::Object(row))
        .map_err(|e| (EXIT_TAMPERED, format!("FLCHAIN2 lift encode error: {e}")))?;
    bytes.push(b'\n');

    let _guard = chain::lock(&ledger, Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| (EXIT_TAMPERED, format!("FLCHAIN2 lock error: {e}")))?;
    evict_cache(&ledger);
    let verified =
        verify_flchain2_uncached(&ledger).map_err(|e| (EXIT_TAMPERED, e.to_string()))?;

    let store = StoreHome::at(root, &ReadOnlyMachine);
    let (active_dir, lifted_dir) =
        fire_stops::dirs(&store).map_err(|e| (EXIT_TAMPERED, e))?;
    let src = active_dir.join(format!("{}.json", lift.stop_id));
    match fs::symlink_metadata(&src) {
        Ok(m) if m.file_type().is_file() => {}
        Ok(_) => {
            return Err((
                EXIT_TAMPERED,
                format!("active stop is not a regular file: {}", src.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err((EXIT_NOT_FOUND, format!("active stop not found: {}", lift.stop_id)));
        }
        Err(e) => {
            return Err((
                EXIT_TAMPERED,
                format!("cannot check active stop {}: {e}", src.display()),
            ));
        }
    }

    let mut lifted = read_regular(&src)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("id".into(), Value::String(lift.stop_id.clone()));
            m.insert("scope".into(), Value::String("all".into()));
            m.insert("why".into(), Value::String("unreadable stop file lifted".into()));
            m
        });
    lifted.insert("lifted_by".into(), Value::String(lift.actor.clone()));
    lifted.insert("lifted_why".into(), Value::String(lift.reason.clone()));
    lifted.insert("lifted_at".into(), Value::String(at));
    crate::fire_store::write_private_json(
        &lifted_dir.join(format!("{}.json", lift.stop_id)),
        &lifted,
        "the stop",
    )
    .map_err(|e| (EXIT_TAMPERED, e))?;

    let moved = lifted_dir.join(format!("{}.json.moved", lift.stop_id));
    fs::rename(&src, &moved).map_err(|e| {
        (
            EXIT_TAMPERED,
            format!("the stop file did not move out of active ({e})"),
        )
    })?;

    let mut seal = Some(verified);
    if let Err(e) = chain::append_bytes(&ledger, &mut seal, &bytes) {
        let rollback = match fs::rename(&moved, &src) {
            Ok(()) => String::new(),
            Err(re) => format!(" (rollback rename failed: {re})"),
        };
        evict_cache(&ledger);
        return Err((
            EXIT_TAMPERED,
            format!("FLCHAIN2 lift append failed: {e}{rollback}"),
        ));
    }
    evict_cache(&ledger);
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
            "fire-flchain2-append-uncached-{}-{nanos}",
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
        //    append_flchain2 must bypass the cache, verify uncached on disk, and succeed.
        store_cache(
            &ledger,
            lstat,
            cstat,
            true,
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
        .expect("append_flchain2 must verify uncached on disk instead of trusting stale cache");

        // 2. Prime FLCHAIN2_CACHE as racy-clean Valid on the ~260 KiB ledger. Read-only verify
        //    hits the cache (~0 bytes), while append_flchain2 must still read & hash the whole
        //    ledger uncached under its lock.
        let lstat2 = ledger_stat_key(&fs::symlink_metadata(&ledger).unwrap());
        let cstat2 = ledger_stat_key(&fs::symlink_metadata(&chain_file).unwrap());
        let future_ns2 = lstat2
            .mtime_ns
            .max(lstat2.ctime_ns)
            .max(cstat2.mtime_ns)
            .max(cstat2.ctime_ns)
            + 5_000_000_000;
        verify_flchain2_at(&ledger, future_ns2, true).unwrap();
        assert!(
            matches!(lookup_cache(&ledger, lstat2, cstat2), Some(Ok(_))),
            "racy-clean Valid cache entry must be active before append_flchain2"
        );

        let len_before = fs::metadata(&ledger).unwrap().len();
        let r0 = fleetd_infra::proc::thread_read_bytes();
        append_flchain2(
            &ledger,
            &serde_json::json!({"kind": "admission", "go": true, "step": 2}),
        )
        .expect("append_flchain2 should succeed on valid ledger");
        if let Some(delta) = r0
            .zip(fleetd_infra::proc::thread_read_bytes())
            .map(|(a, b)| b.saturating_sub(a))
        {
            assert!(
                delta >= len_before,
                "append_flchain2 must verify full ledger uncached (delta={delta}, expected >= {len_before})"
            );
        }

        // 3. Corrupt 1 byte of `.chain`, then plant a poisoned racy-clean Valid(seal) entry for
        //    the corrupted file's exact stat keys: append_flchain2 must reject during verification,
        //    leave ledger size unchanged, and evict the poisoned cache entry.
        let valid_seal = verify_flchain2(&ledger).unwrap();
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
            CachedFlchain2Verdict::Valid(valid_seal),
        );
        assert!(
            matches!(lookup_cache(&ledger, lstat3, cstat3), Some(Ok(_))),
            "poisoned Valid cache entry must be active before append_flchain2"
        );

        let len_corrupt = fs::metadata(&ledger).unwrap().len();
        let err = append_flchain2(
            &ledger,
            &serde_json::json!({"kind": "admission", "go": true, "step": 3}),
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
