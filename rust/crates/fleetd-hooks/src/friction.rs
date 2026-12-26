
mod autopilot;
pub(crate) mod dial;
mod outcome;

use fleetd_infra::filecache::FileStamp;
pub use autopilot::{FrictionSeams, NativeTaskOp, RoomPoster};
pub use dial::read_dial;

/// Minimum wait before the first resident autopilot pass after startup, so rapid restarts never
/// starve the loop while startup itself never blocks on a ledger scan.
const FIRST_FLOOR_S: f64 = 30.0;
/// Default interval between resident friction autopilot passes (`frictionpilot.pass_every_s`).
pub const DEFAULT_PASS_EVERY_S: f64 = 900.0;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Maximum cached generation entries per friction verb cache.
const FRICTION_CACHE_MAX: usize = 64;
/// Only persist on-disk checkpoints for friction files at least this large (avoids tiny test churn).
const FRICTION_CKPT_MIN_BYTES: u64 = 64 << 10;
const FRICTION_CKPT_STAMP: &str = "fleetd-hooks/friction-fold/v2";
pub(super) const FRICTION_FOLD_VERSION: u8 = 2;

#[derive(Clone, Default, Serialize, Deserialize)]
struct CensusAgg {
    total: i64,
    passes: [i64; 3],
    guards: BTreeMap<String, BTreeMap<String, i64>>,
    per_rung: BTreeMap<String, BTreeMap<String, BTreeMap<String, i64>>>,
    shapes: BTreeMap<String, i64>,
    shapes_by_rung: BTreeMap<String, BTreeMap<String, i64>>,
    per_check: BTreeMap<String, BTreeMap<String, i64>>,
    by_guard: BTreeMap<String, BTreeMap<String, i64>>,
    by_env: BTreeMap<String, i64>,
    bypass_total: i64,
    mismatched: i64,
    by_gate: BTreeMap<String, BTreeMap<String, i64>>,
    by_declared: BTreeMap<String, i64>,
    declared_total: i64,
    /// Per guard, newest instant seen for each distinct raw `why` string.
    whys: BTreeMap<String, BTreeMap<String, f64>>,
}

impl CensusAgg {
    fn record_row(&mut self, row: &Value, at_f64: f64, guard: &str, prefix: &str) {
        if fleetd_infra::friction::is_synthetic_probe(row) {
            return;
        }
        match category(row, prefix) {
            Some("declared") => {
                let reason = token_or(row.get("reason"));
                *self.by_gate.entry(token_or(row.get("gate"))).or_default().entry(reason.clone()).or_default() += 1;
                *self.by_declared.entry(reason).or_default() += 1;
                self.declared_total += 1;
            }
            Some("bypass") => {
                let reason = token_of(row.get("reason"));
                let env = match reason.strip_prefix(prefix).unwrap_or("") {
                    "" => "(unlabeled)".to_owned(),
                    env => env.to_owned(),
                };
                *self.by_guard.entry(guard.to_owned()).or_default().entry(env.clone()).or_default() += 1;
                *self.by_env.entry(env).or_default() += 1;
                self.bypass_total += 1;
            }
            // One row stands for `n` rewritten calls (settle::friction counts them); an older row, for one.
            Some("rewrite") => self.passes[0] += row.get("n").and_then(Value::as_i64).unwrap_or(1).max(1),
            Some("cant_tell") => self.passes[1] += 1,
            Some("other_pass") => self.passes[2] += 1,
            Some("refusal") => {
                let seat = label(row);
                *self.guards.entry(guard.to_owned()).or_default().entry(seat.clone()).or_default() += 1;
                let rung = rung_of(guard, row.get("reason").and_then(Value::as_str));
                let reason = row.get("reason").and_then(Value::as_str).unwrap_or_default();
                if guard == "argv-guard"
                    && (reason.starts_with("PreToolUse:Bash:") || reason.starts_with("PreToolUse:Monitor:"))
                {
                    let shape = row
                        .pointer("/facts/shape")
                        .and_then(Value::as_str)
                        .filter(|s| crate::settle::friction::valid_shape(s))
                        .unwrap_or("UNKNOWN:missing");
                    *self.shapes.entry(shape.to_owned()).or_default() += 1;
                    *self.shapes_by_rung.entry(rung.clone()).or_default().entry(shape.to_owned()).or_default() += 1;
                }
                *self
                    .per_rung
                    .entry(guard.to_owned())
                    .or_default()
                    .entry(seat)
                    .or_default()
                    .entry(rung)
                    .or_default() += 1;
                for check in checks_of(row, guard) {
                    *self.per_check.entry(guard.to_owned()).or_default().entry(check).or_default() += 1;
                }
                self.mismatched += i64::from(row.get("repo").is_some() || row.get("sha").is_some());
                if let Some(why) = row.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()) {
                    let slot = self.whys.entry(guard.to_owned()).or_default();
                    match slot.get_mut(why) {
                        Some(prev) => {
                            if at_f64 > *prev {
                                *prev = at_f64;
                            }
                        }
                        None => {
                            slot.insert(why.to_owned(), at_f64);
                        }
                    }
                }
                self.total += 1;
            }
            _ => {}
        }
    }

    fn approx_bytes(&self) -> usize {
        let map2 = |m: &BTreeMap<String, BTreeMap<String, i64>>| -> usize {
            m.iter()
                .map(|(k, v)| k.len() + 48 + v.keys().map(|k2| k2.len() + 40).sum::<usize>())
                .sum()
        };
        let map1 = |m: &BTreeMap<String, i64>| -> usize { m.keys().map(|k| k.len() + 40).sum() };
        let whys_b: usize = self
            .whys
            .iter()
            .map(|(k, v)| k.len() + 48 + v.keys().map(|w| w.len() + 40).sum::<usize>())
            .sum();
        let rung_b: usize = self.per_rung.iter().map(|(k, v)| k.len() + 48 + map2(v)).sum();
        map2(&self.guards)
            + rung_b
            + map1(&self.shapes)
            + map2(&self.shapes_by_rung)
            + map2(&self.per_check)
            + map2(&self.by_guard)
            + map1(&self.by_env)
            + map2(&self.by_gate)
            + map1(&self.by_declared)
            + whys_b
    }
}

/// Prefix/suffix bytes verified before trusting an incremental cursor on a growing friction file.
const CURSOR_PROBE_BYTES: usize = 64;

mod stamp_serde {
    use fleetd_infra::filecache::FileStamp;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(s: &FileStamp, ser: S) -> Result<S::Ok, S::Error> {
        (s.dev, s.ino, s.len, s.mtime, s.mtime_nsec, s.ctime, s.ctime_nsec).serialize(ser)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<FileStamp, D::Error> {
        let (dev, ino, len, mtime, mtime_nsec, ctime, ctime_nsec) = Deserialize::deserialize(de)?;
        Ok(FileStamp { dev, ino, len, mtime, mtime_nsec, ctime, ctime_nsec })
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct FileCursor {
    #[serde(with = "stamp_serde")]
    stamp: FileStamp,
    read_to: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
}

fn ckpt_path(path: &Path, kind: &str) -> Option<PathBuf> {
    let dir = path.parent()?;
    let name = path.file_name()?.to_str()?;
    Some(dir.join("friction-fold").join(format!("{name}.{kind}.ckpt")))
}

fn load_ckpt<T: serde::de::DeserializeOwned>(path: &Path, kind: &str) -> Option<T> {
    let ckpt = fleetd_infra::checkpoint::load(&ckpt_path(path, kind)?).ok()?;
    if ckpt.cursors.len() != 1 {
        return None;
    }
    serde_json::from_slice(&ckpt.payload).ok()
}

fn save_ckpt<T: Serialize>(path: &Path, kind: &str, cursor: &FileCursor, value: &T) {
    if cursor.read_to < FRICTION_CKPT_MIN_BYTES {
        return;
    }
    let Some(dst) = ckpt_path(path, kind) else { return };
    let Ok(payload) = serde_json::to_vec(value) else { return };
    let s = cursor.stamp;
    let cur = fleetd_infra::checkpoint::Cursor {
        path: path.to_string_lossy().into_owned(),
        identity: vec![s.dev as i64, s.ino as i64, s.len as i64, s.mtime, s.mtime_nsec, s.ctime, s.ctime_nsec],
        offset: cursor.read_to,
        sha256: None,
    };
    let _ = fleetd_infra::checkpoint::save(&dst, FRICTION_CKPT_STAMP, &[cur], &payload);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorMatch {
    Unchanged,
    Append,
    Reset,
}

fn open_regular_stamped(path: &Path) -> std::io::Result<Option<(std::fs::File, FileStamp)>> {
    Ok(fleetd_infra::fs::open_regular(path)?.map(|(file, meta)| (file, fleetd_infra::filecache::meta_stamp(&meta).0)))
}

fn read_cursor_probes(file: &mut std::fs::File, read_to: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let n = (read_to as usize).min(CURSOR_PROBE_BYTES);
    if n == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut head = vec![0u8; n];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut head)?;
    if read_to <= CURSOR_PROBE_BYTES as u64 {
        return Ok((head.clone(), head));
    }
    let mut tail = vec![0u8; n];
    file.seek(SeekFrom::Start(read_to - n as u64))?;
    file.read_exact(&mut tail)?;
    Ok((head, tail))
}

fn match_cursor(file: &mut std::fs::File, cur: &FileCursor, post_stamp: FileStamp) -> CursorMatch {
    if cur.read_to == 0 || cur.stamp.dev != post_stamp.dev || cur.stamp.ino != post_stamp.ino {
        return CursorMatch::Reset;
    }
    if post_stamp.len < cur.read_to {
        return CursorMatch::Reset;
    }
    if post_stamp.len == cur.read_to && post_stamp != cur.stamp {
        return CursorMatch::Reset;
    }
    let ok = read_cursor_probes(file, cur.read_to)
        .ok()
        .is_some_and(|(h, t)| h == cur.head_probe && t == cur.tail_probe);
    if !ok {
        return CursorMatch::Reset;
    }
    if post_stamp.len == cur.read_to {
        CursorMatch::Unchanged
    } else {
        CursorMatch::Append
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedCensusHour {
    min_ts: f64,
    max_ts: f64,
    first_off: u64,
    last_end_off: u64,
    agg: CensusAgg,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedCensusFile {
    #[serde(default)]
    version: u8,
    path: PathBuf,
    prefix: String,
    excluded: Vec<String>,
    cursor: FileCursor,
    invalid: i64,
    hours: BTreeMap<i64, CachedCensusHour>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum BreakKind {
    Break,
    Notice,
    Fix,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedBreakEvent {
    kind: BreakKind,
    ref_key: String,
    id_key: String,
    at: f64,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedBreaksFile {
    path: PathBuf,
    cursor: FileCursor,
    min_ts: Option<f64>,
    events: Vec<CachedBreakEvent>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedCostHour {
    min_ts: f64,
    max_ts: f64,
    first_off: u64,
    last_end_off: u64,
    counts: BTreeMap<String, i64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedCostFile {
    #[serde(default)]
    version: u8,
    path: PathBuf,
    excluded: Vec<String>,
    cursor: FileCursor,
    invalid: i64,
    hours: BTreeMap<i64, CachedCostHour>,
}

static CENSUS_FILE_CACHE: OnceLock<Mutex<Vec<Arc<CachedCensusFile>>>> = OnceLock::new();
static BREAKS_FILE_CACHE: OnceLock<Mutex<Vec<Arc<CachedBreaksFile>>>> = OnceLock::new();
static COST_FILE_CACHE: OnceLock<Mutex<Vec<Arc<CachedCostFile>>>> = OnceLock::new();

fn census_cache() -> &'static Mutex<Vec<Arc<CachedCensusFile>>> {
    CENSUS_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn breaks_cache() -> &'static Mutex<Vec<Arc<CachedBreaksFile>>> {
    BREAKS_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn cost_cache() -> &'static Mutex<Vec<Arc<CachedCostFile>>> {
    COST_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Heap census for the friction generation-file caches (`fleet friction`, `breaks`, `cost`).
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![
        fleetd_infra::heap::Reading::new("hooks.friction.census_cache", "CENSUS_FILE_CACHE", "capped")
            .bound(FRICTION_CACHE_MAX)
            .read(census_cache(), |r, held| {
                let bytes: u64 = held
                    .iter()
                    .map(|e| {
                        (e.path.as_os_str().len()
                            + e.prefix.len()
                            + e.hours.values().map(|h| 64 + h.agg.approx_bytes()).sum::<usize>())
                            as u64
                    })
                    .sum();
                r.entries(held.len()).bytes(bytes)
            }),
        fleetd_infra::heap::Reading::new("hooks.friction.breaks_cache", "BREAKS_FILE_CACHE", "capped")
            .bound(FRICTION_CACHE_MAX)
            .read(breaks_cache(), |r, held| {
                let bytes: u64 = held
                    .iter()
                    .map(|e| {
                        (e.path.as_os_str().len()
                            + e.events.iter().map(|ev| ev.ref_key.len() + ev.id_key.len() + 40).sum::<usize>())
                            as u64
                    })
                    .sum();
                r.entries(held.len()).bytes(bytes)
            }),
        fleetd_infra::heap::Reading::new("hooks.friction.cost_cache", "COST_FILE_CACHE", "capped")
            .bound(FRICTION_CACHE_MAX)
            .read(cost_cache(), |r, held| {
                let bytes: u64 = held
                    .iter()
                    .map(|e| {
                        (e.path.as_os_str().len()
                            + e.hours
                                .values()
                                .map(|h| 64 + h.counts.keys().map(|k| k.len() + 40).sum::<usize>())
                                .sum::<usize>()) as u64
                    })
                    .sum();
                r.entries(held.len()).bytes(bytes)
            }),
        autopilot::heap_reading(),
    ]
}

fn hour_bucket(at: f64) -> i64 {
    (at.floor() as i64).div_euclid(3_600)
}

fn apply_cached_census(
    cached: &CachedCensusFile,
    path: &Path,
    open_file: Option<&mut std::fs::File>,
    census: &mut Census,
) -> std::io::Result<bool> {
    let mut straddling: Vec<(i64, u64, u64)> = Vec::new();
    for (&hr, slot) in &cached.hours {
        if slot.max_ts < census.since || slot.min_ts > census.until {
            continue;
        }
        if slot.min_ts >= census.since && slot.max_ts <= census.until {
            continue;
        }
        straddling.push((hr, slot.first_off, slot.last_end_off));
    }
    if straddling.is_empty() {
        census.invalid += cached.invalid;
        for slot in cached.hours.values() {
            if slot.min_ts >= census.since && slot.max_ts <= census.until {
                census.merge_agg(&slot.agg);
            }
        }
        return Ok(true);
    }
    let mut reopened;
    let file = match open_file {
        Some(f) => f,
        None => {
            reopened = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
            let meta = reopened.metadata()?;
            if !meta.is_file() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
            }
            if fleetd_infra::filecache::meta_stamp(&meta).0 != cached.cursor.stamp {
                return Ok(false);
            }
            &mut reopened
        }
    };
    census.invalid += cached.invalid;
    for slot in cached.hours.values() {
        if slot.min_ts >= census.since && slot.max_ts <= census.until {
            census.merge_agg(&slot.agg);
        }
    }
    for (hr, first_off, last_end_off) in straddling {
        file.seek(SeekFrom::Start(first_off))?;
        let mut lines = fleetd_infra::lines::Lines::new(&*file, first_off);
        while let Some(line) = lines.next_line()? {
            if line.at >= last_end_off {
                break;
            }
            if line.over_long {
                continue;
            }
            let raw = line.bytes();
            let stripped = raw.strip_suffix(b"\r").unwrap_or(raw);
            let Ok(row) = fleetd_infra::json::decode::<Value>(stripped) else {
                continue;
            };
            if excluded(&row, &census.excluded) {
                continue;
            }
            let at = row.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc);
            let guard = token_of(row.get("guard"));
            if row.get("kind").and_then(Value::as_str) != Some(DECLARED) && (guard.is_empty() || at.is_none()) {
                continue;
            }
            if let Some(at_f64) = at.map(UtcTimestamp::as_unix_f64) {
                if hour_bucket(at_f64) == hr && (census.since..=census.until).contains(&at_f64) {
                    census.record_valid_row(&row, at_f64, &guard);
                }
            }
        }
    }
    Ok(true)
}

fn fold_census_file(path: &Path, census: &mut Census) -> std::io::Result<()> {
    let (pre_stamp, pre_settled) = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
            (Some(stamp), settled)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        _ => (None, false),
    };
    let mut from_ckpt = false;
    let existing = census_cache()
        .lock()
        .ok()
        .and_then(|mut held| {
            let pos = held
                .iter()
                .position(|e| e.path == path && e.prefix == census.prefix && e.excluded == census.excluded)?;
            fleetd_infra::filecache::touch(&mut held, pos);
            Some(Arc::clone(held.last()?))
        })
        .or_else(|| {
            let mut loaded: CachedCensusFile = load_ckpt(path, "census")?;
            if loaded.version != FRICTION_FOLD_VERSION
                || loaded.prefix != census.prefix
                || loaded.excluded != census.excluded
            {
                return None;
            }
            loaded.path = path.to_path_buf();
            from_ckpt = true;
            Some(Arc::new(loaded))
        });
    if let (Some(stamp), true, Some(cached)) = (pre_stamp, pre_settled, existing.as_ref()) {
        if cached.cursor.stamp == stamp && apply_cached_census(cached, path, None, census)? {
            if from_ckpt {
                if let Ok(mut held) = census_cache().lock() {
                    fleetd_infra::filecache::hold_newest(
                        &mut held,
                        FRICTION_CACHE_MAX,
                        Arc::clone(cached),
                        |a, b| a.path == b.path && a.prefix == b.prefix && a.excluded == b.excluded,
                    );
                }
            }
            return Ok(());
        }
    }

    let Some((mut file, post_stamp)) = open_regular_stamped(path)? else {
        return Ok(());
    };
    let (mut entry, start_off) = match existing.as_ref() {
        Some(cached) => match match_cursor(&mut file, &cached.cursor, post_stamp) {
            CursorMatch::Unchanged => {
                let _ = apply_cached_census(cached, path, Some(&mut file), census)?;
                if from_ckpt {
                    if let Ok(mut held) = census_cache().lock() {
                        fleetd_infra::filecache::hold_newest(
                            &mut held,
                            FRICTION_CACHE_MAX,
                            Arc::clone(cached),
                            |a, b| a.path == b.path && a.prefix == b.prefix && a.excluded == b.excluded,
                        );
                    }
                }
                return Ok(());
            }
            CursorMatch::Append => {
                let off = cached.cursor.read_to;
                ((**cached).clone(), off)
            }
            CursorMatch::Reset => (
                CachedCensusFile {
                    version: FRICTION_FOLD_VERSION,
                    path: path.to_path_buf(),
                    prefix: census.prefix.clone(),
                    excluded: census.excluded.clone(),
                    cursor: FileCursor::default(),
                    invalid: 0,
                    hours: BTreeMap::new(),
                },
                0,
            ),
        },
        None => (
            CachedCensusFile {
                version: FRICTION_FOLD_VERSION,
                path: path.to_path_buf(),
                prefix: census.prefix.clone(),
                excluded: census.excluded.clone(),
                cursor: FileCursor::default(),
                invalid: 0,
                hours: BTreeMap::new(),
            },
            0,
        ),
    };
    file.seek(SeekFrom::Start(start_off))?;
    let mut extra_invalid = 0_i64;
    let mut extra_rows: Vec<(Value, f64, String)> = Vec::new();
    let res = fleetd_infra::lines::Lines::new(&file, start_off).for_each(|line| {
        let end_off = line.at.saturating_add(line.len);
        if line.terminated {
            entry.cursor.read_to = end_off;
        }
        if line.over_long {
            return;
        }
        let raw = line.bytes();
        let stripped = raw.strip_suffix(b"\r").unwrap_or(raw);
        let Ok(row) = fleetd_infra::json::decode::<Value>(stripped) else {
            return;
        };
        if excluded(&row, &census.excluded) {
            return;
        }
        let at = row.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc);
        let guard = token_of(row.get("guard"));
        if row.get("kind").and_then(Value::as_str) != Some(DECLARED) && (guard.is_empty() || at.is_none()) {
            if line.terminated {
                entry.invalid += 1;
            } else {
                extra_invalid += 1;
            }
            return;
        }
        let Some(at_f64) = at.map(UtcTimestamp::as_unix_f64) else {
            return;
        };
        if !line.terminated {
            if (census.since..=census.until).contains(&at_f64) {
                extra_rows.push((row, at_f64, guard));
            }
            return;
        }
        let hr = hour_bucket(at_f64);
        let slot = entry.hours.entry(hr).or_insert_with(|| CachedCensusHour {
            min_ts: at_f64,
            max_ts: at_f64,
            first_off: line.at,
            last_end_off: end_off,
            agg: CensusAgg::default(),
        });
        slot.min_ts = slot.min_ts.min(at_f64);
        slot.max_ts = slot.max_ts.max(at_f64);
        slot.first_off = slot.first_off.min(line.at);
        slot.last_end_off = slot.last_end_off.max(end_off);
        slot.agg.record_row(&row, at_f64, &guard, &census.prefix);
    });
    res?;
    let (head_probe, tail_probe) = read_cursor_probes(&mut file, entry.cursor.read_to)?;
    entry.cursor.stamp = post_stamp;
    entry.cursor.head_probe = head_probe;
    entry.cursor.tail_probe = tail_probe;
    let _ = apply_cached_census(&entry, path, Some(&mut file), census)?;
    census.invalid += extra_invalid;
    for (row, at_f64, guard) in extra_rows {
        census.record_valid_row(&row, at_f64, &guard);
    }
    if post_stamp.len >= fleetd_infra::fs::COLD_FADVISE_BYTES && start_off == 0 {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    save_ckpt(path, "census", &entry.cursor, &entry);
    if let Ok(mut held) = census_cache().lock() {
        fleetd_infra::filecache::hold_newest(
            &mut held,
            FRICTION_CACHE_MAX,
            Arc::new(entry),
            |a, b| a.path == b.path && a.prefix == b.prefix && a.excluded == b.excluded,
        );
    }
    Ok(())
}

fn load_breaks_file(path: &Path) -> std::io::Result<Option<Arc<CachedBreaksFile>>> {
    let (pre_stamp, pre_settled) = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
            (Some(stamp), settled)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => (None, false),
    };
    let mut from_ckpt = false;
    let existing = breaks_cache()
        .lock()
        .ok()
        .and_then(|mut held| {
            let pos = held.iter().position(|e| e.path == path)?;
            fleetd_infra::filecache::touch(&mut held, pos);
            Some(Arc::clone(held.last()?))
        })
        .or_else(|| {
            let mut loaded: CachedBreaksFile = load_ckpt(path, "breaks")?;
            loaded.path = path.to_path_buf();
            from_ckpt = true;
            Some(Arc::new(loaded))
        });
    if let (Some(stamp), true, Some(cached)) = (pre_stamp, pre_settled, existing.as_ref()) {
        if cached.cursor.stamp == stamp {
            if from_ckpt {
                if let Ok(mut held) = breaks_cache().lock() {
                    fleetd_infra::filecache::hold_newest(&mut held, FRICTION_CACHE_MAX, Arc::clone(cached), |a, b| a.path == b.path);
                }
            }
            return Ok(Some(Arc::clone(cached)));
        }
    }

    let Some((mut file, post_stamp)) = open_regular_stamped(path)? else {
        return Ok(None);
    };
    let (mut entry, start_off) = match existing.as_ref() {
        Some(cached) => match match_cursor(&mut file, &cached.cursor, post_stamp) {
            CursorMatch::Unchanged => {
                if from_ckpt {
                    if let Ok(mut held) = breaks_cache().lock() {
                        fleetd_infra::filecache::hold_newest(&mut held, FRICTION_CACHE_MAX, Arc::clone(cached), |a, b| a.path == b.path);
                    }
                }
                return Ok(Some(Arc::clone(cached)));
            }
            CursorMatch::Append => {
                let off = cached.cursor.read_to;
                ((**cached).clone(), off)
            }
            CursorMatch::Reset => (
                CachedBreaksFile {
                    path: path.to_path_buf(),
                    cursor: FileCursor::default(),
                    min_ts: None,
                    events: Vec::new(),
                },
                0,
            ),
        },
        None => (
            CachedBreaksFile {
                path: path.to_path_buf(),
                cursor: FileCursor::default(),
                min_ts: None,
                events: Vec::new(),
            },
            0,
        ),
    };
    file.seek(SeekFrom::Start(start_off))?;
    let res = fleetd_infra::lines::Lines::new(&file, start_off).for_each(|line| {
        if !line.terminated {
            return;
        }
        entry.cursor.read_to = line.at.saturating_add(line.len);
        if line.over_long {
            return;
        }
        let Ok(row) = fleetd_infra::json::decode::<Value>(line.bytes()) else {
            return;
        };
        let at = row
            .get("ts")
            .and_then(Value::as_str)
            .and_then(UtcTimestamp::parse_utc_seconds)
            .map(UtcTimestamp::as_unix_f64);
        if let Some(at) = at {
            entry.min_ts = Some(entry.min_ts.map_or(at, |r| r.min(at)));
        }
        let kind = match row.get("kind").and_then(Value::as_str) {
            Some("break") => BreakKind::Break,
            Some("notice") => BreakKind::Notice,
            Some("fix") => BreakKind::Fix,
            _ => return,
        };
        let Some(at) = at else {
            return;
        };
        entry.events.push(CachedBreakEvent {
            kind,
            ref_key: token_of(row.get("ref")),
            id_key: token_of(row.get("id")),
            at,
        });
    });
    res?;
    let (head_probe, tail_probe) = read_cursor_probes(&mut file, entry.cursor.read_to)?;
    entry.cursor.stamp = post_stamp;
    entry.cursor.head_probe = head_probe;
    entry.cursor.tail_probe = tail_probe;
    if post_stamp.len >= fleetd_infra::fs::COLD_FADVISE_BYTES && start_off == 0 {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    save_ckpt(path, "breaks", &entry.cursor, &entry);
    let entry = Arc::new(entry);
    if let Ok(mut held) = breaks_cache().lock() {
        fleetd_infra::filecache::hold_newest(&mut held, FRICTION_CACHE_MAX, Arc::clone(&entry), |a, b| a.path == b.path);
    }
    Ok(Some(entry))
}

#[allow(clippy::too_many_arguments)]
fn apply_cached_cost(
    cached: &CachedCostFile,
    path: &Path,
    open_file: Option<&mut std::fs::File>,
    excluded_prefixes: &[String],
    since: f64,
    now: f64,
    counts: &mut BTreeMap<String, i64>,
    invalid: &mut i64,
) -> std::io::Result<bool> {
    let mut straddling: Vec<(i64, u64, u64)> = Vec::new();
    for (&hr, slot) in &cached.hours {
        if slot.max_ts < since || slot.min_ts > now {
            continue;
        }
        if slot.min_ts >= since && slot.max_ts <= now {
            continue;
        }
        straddling.push((hr, slot.first_off, slot.last_end_off));
    }
    if straddling.is_empty() {
        *invalid += cached.invalid;
        for slot in cached.hours.values() {
            if slot.min_ts >= since && slot.max_ts <= now {
                for (k, n) in &slot.counts {
                    *counts.entry(k.clone()).or_default() += *n;
                }
            }
        }
        return Ok(true);
    }
    let mut reopened;
    let file = match open_file {
        Some(f) => f,
        None => {
            reopened = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
            let meta = reopened.metadata()?;
            if !meta.is_file() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
            }
            if fleetd_infra::filecache::meta_stamp(&meta).0 != cached.cursor.stamp {
                return Ok(false);
            }
            &mut reopened
        }
    };
    *invalid += cached.invalid;
    for slot in cached.hours.values() {
        if slot.min_ts >= since && slot.max_ts <= now {
            for (k, n) in &slot.counts {
                *counts.entry(k.clone()).or_default() += *n;
            }
        }
    }
    for (hr, first_off, last_end_off) in straddling {
        file.seek(SeekFrom::Start(first_off))?;
        let mut lines = fleetd_infra::lines::Lines::new(&*file, first_off);
        while let Some(line) = lines.next_line()? {
            if line.at >= last_end_off {
                break;
            }
            if line.over_long {
                continue;
            }
            let raw = line.bytes();
            let stripped = raw.strip_suffix(b"\r").unwrap_or(raw);
            let Ok(row) = fleetd_infra::json::decode::<Value>(stripped) else {
                continue;
            };
            if row.get("kind").and_then(Value::as_str).is_some_and(|k| NON_REFUSAL_KINDS.contains(&k)) {
                continue;
            }
            let Some(at) = row
                .get("ts")
                .and_then(Value::as_str)
                .and_then(UtcTimestamp::parse_iso_utc)
                .map(UtcTimestamp::as_unix_f64)
            else {
                continue;
            };
            if hour_bucket(at) == hr && since <= at && at <= now && !excluded(&row, excluded_prefixes) {
                let key = cost_key(&row);
                *counts.entry(key).or_default() += 1;
            }
        }
    }
    Ok(true)
}

fn fold_cost_file(
    path: &Path,
    excluded_prefixes: &[String],
    since: f64,
    now: f64,
    counts: &mut BTreeMap<String, i64>,
    invalid: &mut i64,
) -> std::io::Result<()> {
    let (pre_stamp, pre_settled) = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
            (Some(stamp), settled)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        _ => (None, false),
    };
    let mut from_ckpt = false;
    let existing = cost_cache()
        .lock()
        .ok()
        .and_then(|mut held| {
            let pos = held
                .iter()
                .position(|e| e.path == path && e.excluded == excluded_prefixes)?;
            fleetd_infra::filecache::touch(&mut held, pos);
            Some(Arc::clone(held.last()?))
        })
        .or_else(|| {
            let mut loaded: CachedCostFile = load_ckpt(path, "cost")?;
            if loaded.version != FRICTION_FOLD_VERSION || loaded.excluded != excluded_prefixes {
                return None;
            }
            loaded.path = path.to_path_buf();
            from_ckpt = true;
            Some(Arc::new(loaded))
        });
    if let (Some(stamp), true, Some(cached)) = (pre_stamp, pre_settled, existing.as_ref()) {
        if cached.cursor.stamp == stamp
            && apply_cached_cost(cached, path, None, excluded_prefixes, since, now, counts, invalid)?
        {
            if from_ckpt {
                if let Ok(mut held) = cost_cache().lock() {
                    fleetd_infra::filecache::hold_newest(
                        &mut held,
                        FRICTION_CACHE_MAX,
                        Arc::clone(cached),
                        |a, b| a.path == b.path && a.excluded == b.excluded,
                    );
                }
            }
            return Ok(());
        }
    }

    let Some((mut file, post_stamp)) = open_regular_stamped(path)? else {
        return Ok(());
    };
    let (mut entry, start_off) = match existing.as_ref() {
        Some(cached) => match match_cursor(&mut file, &cached.cursor, post_stamp) {
            CursorMatch::Unchanged => {
                let _ = apply_cached_cost(cached, path, Some(&mut file), excluded_prefixes, since, now, counts, invalid)?;
                if from_ckpt {
                    if let Ok(mut held) = cost_cache().lock() {
                        fleetd_infra::filecache::hold_newest(
                            &mut held,
                            FRICTION_CACHE_MAX,
                            Arc::clone(cached),
                            |a, b| a.path == b.path && a.excluded == b.excluded,
                        );
                    }
                }
                return Ok(());
            }
            CursorMatch::Append => {
                let off = cached.cursor.read_to;
                ((**cached).clone(), off)
            }
            CursorMatch::Reset => (
                CachedCostFile {
                    version: FRICTION_FOLD_VERSION,
                    path: path.to_path_buf(),
                    excluded: excluded_prefixes.to_vec(),
                    cursor: FileCursor::default(),
                    invalid: 0,
                    hours: BTreeMap::new(),
                },
                0,
            ),
        },
        None => (
            CachedCostFile {
                version: FRICTION_FOLD_VERSION,
                path: path.to_path_buf(),
                excluded: excluded_prefixes.to_vec(),
                cursor: FileCursor::default(),
                invalid: 0,
                hours: BTreeMap::new(),
            },
            0,
        ),
    };
    file.seek(SeekFrom::Start(start_off))?;
    let mut extra_invalid = 0_i64;
    let mut extra_keys: Vec<String> = Vec::new();
    let res = fleetd_infra::lines::Lines::new(&file, start_off).for_each(|line| {
        let end_off = line.at.saturating_add(line.len);
        if line.terminated {
            entry.cursor.read_to = end_off;
        }
        if line.over_long {
            return;
        }
        let raw = line.bytes();
        let stripped = raw.strip_suffix(b"\r").unwrap_or(raw);
        let Ok(row) = fleetd_infra::json::decode::<Value>(stripped) else {
            return;
        };
        if row.get("kind").and_then(Value::as_str).is_some_and(|k| NON_REFUSAL_KINDS.contains(&k)) {
            return;
        }
        let Some(at) = row
            .get("ts")
            .and_then(Value::as_str)
            .and_then(UtcTimestamp::parse_iso_utc)
            .map(UtcTimestamp::as_unix_f64)
        else {
            if line.terminated {
                entry.invalid += 1;
            } else {
                extra_invalid += 1;
            }
            return;
        };
        if excluded(&row, excluded_prefixes) {
            return;
        }
        let key = cost_key(&row);
        if !line.terminated {
            if since <= at && at <= now {
                extra_keys.push(key);
            }
            return;
        }
        let hr = hour_bucket(at);
        let slot = entry.hours.entry(hr).or_insert_with(|| CachedCostHour {
            min_ts: at,
            max_ts: at,
            first_off: line.at,
            last_end_off: end_off,
            counts: BTreeMap::new(),
        });
        slot.min_ts = slot.min_ts.min(at);
        slot.max_ts = slot.max_ts.max(at);
        slot.first_off = slot.first_off.min(line.at);
        slot.last_end_off = slot.last_end_off.max(end_off);
        *slot.counts.entry(key).or_default() += 1;
    });
    res?;
    let (head_probe, tail_probe) = read_cursor_probes(&mut file, entry.cursor.read_to)?;
    entry.cursor.stamp = post_stamp;
    entry.cursor.head_probe = head_probe;
    entry.cursor.tail_probe = tail_probe;
    let _ = apply_cached_cost(&entry, path, Some(&mut file), excluded_prefixes, since, now, counts, invalid)?;
    *invalid += extra_invalid;
    for key in extra_keys {
        *counts.entry(key).or_default() += 1;
    }
    if post_stamp.len >= fleetd_infra::fs::COLD_FADVISE_BYTES && start_off == 0 {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    save_ckpt(path, "cost", &entry.cursor, &entry);
    if let Ok(mut held) = cost_cache().lock() {
        fleetd_infra::filecache::hold_newest(
            &mut held,
            FRICTION_CACHE_MAX,
            Arc::new(entry),
            |a, b| a.path == b.path && a.excluded == b.excluded,
        );
    }
    Ok(())
}

use fleetd_infra::duty::{CliAnswer, Refusal};
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::time::{civil_from_days, days_from_civil, epoch_ts_f64, UtcTimestamp};
use serde_json::{json, Value};

const WINDOW_DAYS: i64 = 7;
const RETAIN_DAYS_DEFAULT: i64 = 29;
const BYPASS_PREFIX_DEFAULT: &str = "bypass:";
use fleetd_infra::friction::{category, excluded, generations as ledger_generations, label, read_generations, token_of, DECLARED, NON_REFUSAL_KINDS};
const CHECKS_SHOWN_DEFAULT: i64 = 8;
const WHY_SHOWN_DEFAULT: i64 = 3;
const WHY_MAX_CHARS_DEFAULT: i64 = 240;
const COST_TOP_DEFAULT: i64 = 15;
const BREAKS_EXPECTED_PER_WEEK_DEFAULT: i64 = 5;
const BREAKS_WEEKS_DEFAULT: i64 = 4;

pub const USAGE: &str = "usage: fleet friction [--days N] [--seat] [--json]
       fleet friction report [--days N] [--seat] [--json]
       fleet friction breaks [--weeks N] [--json]
       fleet friction autopilot [--dry-run] [--json] | --tick | --status
       fleet friction receipt-mark [--json]
       fleet friction dial [N] [--json]
       fleet friction record <guard> [--reason TOKEN]
       fleet friction cost [--days N] [--top N|--all] [--json]
       fleet friction outcome REFUSAL-ID wrong-guard|prevented-mistake --proof TASK-NUMBER
  Refusals per guard over the window (default 7 days), read from the friction ledger; --seat adds the per-seat split.
  Skipped-rung bypasses (`bypass:<ENV>`) and declared passes print as their own census, never as refusals.
  Keys this reader does not compute are null and named in `not_computed` (--json), never a zero or an empty set.";

/// The refusal reason for a clock that did not read. `friction::serve` (a belt against any caller) and the duty's
/// caller both raise it, so it is one definition: a test that asserts the reason cannot drift between the two.
pub const CLOCK_UNAVAILABLE: &str = "clock_unavailable";

/// The keys `--json` answers `null` for, and why. Named in the answer's `not_computed`.
const NOT_COMPUTED: [(&str, &str); 5] = [
    ("outcomes", "needs calibrate's labels.jsonl join; not yet computed here"),
    ("command_shapes", "no validated facts.shape on a refused shell call in this window"),
    ("command_shapes_by_rung", "same source as command_shapes"),
    ("seat_hours", "carries Python round(x, 2|3) of a float quotient (ties-to-even); no exact port here"),
    ("guards[].whys", "null only for a guard no refusal row carried a why for; a row's why is screened through crate::friction_record::why_text and capped by friction.why_shown"),
];

/// The settings this verb reads out of the front's effective map.
pub struct Settings {
    pub bypass_prefix: String,
    pub retain_days: i64,
    pub exclude_project_prefixes: Vec<String>,
    pub checks_shown: i64,
    pub why_shown: i64,
    pub why_max_chars: i64,
    pub breaks_weeks: i64,
    pub breaks_expected_per_week: i64,
}

impl Settings {
    pub fn of(map: &BTreeMap<String, Value>) -> Settings {
        let text = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_owned);
        let int = |key: &str, default: i64| {
            map.get(key)
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
                .filter(|n| *n > 0)
                .unwrap_or(default)
        };
        Settings {
            bypass_prefix: text("friction.bypass_prefix").unwrap_or_else(|| BYPASS_PREFIX_DEFAULT.to_owned()),
            retain_days: int("friction.retain_days", RETAIN_DAYS_DEFAULT),
            exclude_project_prefixes: map
                .get("telemetry.exclude_project_prefixes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default(),
            checks_shown: int("friction.checks_shown", CHECKS_SHOWN_DEFAULT),
            why_shown: int("friction.why_shown", WHY_SHOWN_DEFAULT),
            why_max_chars: int("friction.why_max_chars", WHY_MAX_CHARS_DEFAULT),
            breaks_weeks: map.get("friction.breaks_weeks").map_or(BREAKS_WEEKS_DEFAULT, |v| v.as_i64().unwrap_or(0)),
            breaks_expected_per_week: map
                .get("friction.breaks_expected_per_week")
                .and_then(Value::as_i64)
                .filter(|n| *n >= 0)
                .unwrap_or(BREAKS_EXPECTED_PER_WEEK_DEFAULT),
        }
    }
}

/// `fleet friction <args>`: the words after `friction`, over the fleet's global dir. `now` ends the window.
pub fn serve(global_dir: &Path, map: &BTreeMap<String, Value>, args: &[String], now: f64) -> Result<CliAnswer, Refusal> {
    serve_with(global_dir, global_dir, map, args, now, None, None, None)
}

#[allow(clippy::too_many_arguments)]
pub fn serve_with(
    global_dir: &Path,
    state_root: &Path,
    map: &BTreeMap<String, Value>,
    args: &[String],
    now: f64,
    tasks: Option<&fleetd_tasks::Tasks>,
    seat: Option<&str>,
    seams: Option<&FrictionSeams>,
) -> Result<CliAnswer, Refusal> {
    if !now.is_finite() || now <= 0.0 {
        return Err(Refusal::with(
            CLOCK_UNAVAILABLE,
            format!("fleet friction: the clock this read windows by did not read (now={now}); nothing was measured"),
        ));
    }
    let verb = args.first().map(String::as_str);
    if verb == Some("dial") {
        return dial::serve(global_dir, state_root, map, &args[1..], seat, now);
    }
    if verb == Some("breaks") {
        return breaks_serve(global_dir, map, &args[1..], now);
    }
    if matches!(verb, Some("receipt-mark" | "autopilot" | "outcome")) {
        const NOT_COMPOSED: &str = "fleet friction: the resident's friction owner is not composed (frictionpilot.enabled is off or the state root is a throwaway); nothing was read";
        if map.get("frictionpilot.enabled").is_some_and(|v| v.as_bool() != Some(true)) {
            return Ok(CliAnswer::refuse(3, NOT_COMPOSED.into()));
        }
        if verb == Some("outcome") {
            let Some(tasks) = tasks.filter(|t| t.root() == global_dir) else {
                return Ok(CliAnswer::refuse(3, NOT_COMPOSED.into()));
            };
            return Ok(outcome::serve(tasks, map, &args[1..], seat, now));
        }
        if verb == Some("receipt-mark") {
            return receipt_mark_serve(&args[1..]);
        }
        let flags = &args[1..];
        let allowed = ["--dry-run", "--json", "--tick", "--status"];
        if let Some(bad) = flags.iter().map(String::as_str).filter(|flag| !allowed.contains(flag)).min() {
            return Ok(CliAnswer {
                lines: Vec::new(),
                notes: vec![format!("fleet friction autopilot: unknown argument '{bad}'"), USAGE.to_owned()],
                rc: 2,
            });
        }
        if flags.iter().any(|flag| flag == "--status") {
            return Ok(autopilot_status(global_dir, map));
        }
        return Ok(autopilot::run_pass(global_dir, map, flags, now, tasks, seams));
    }
    if crate::verbs::asks_help(args) {
        return Ok(refused(USAGE));
    }
    let args = match args.split_first() {
        Some((head, tail)) if head == "report" => tail,
        _ => args,
    };
    if args.first().map(String::as_str) == Some("cost") {
        return cost_serve(global_dir, map, &args[1..], now);
    }
    let settings = Settings::of(map);
    let (mut days, mut by_seat, mut want_json) = (WINDOW_DAYS, false, false);
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        rest = tail;
        match head.as_str() {
            "--json" => want_json = true,
            "--seat" => by_seat = true,
            "--days" => match rest.first().and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
                Some(n) => (days, rest) = (n, &rest[1..]),
                None => return Ok(refused(&format!("--days needs a positive whole number\n{USAGE}"))),
            },
            other => return Ok(refused(&format!("fleet friction: unknown argument '{other}'\n{USAGE}"))),
        }
    }
    let ledger = global_dir.join(".state").join("friction.jsonl");
    let mut census = Census::new(days, now, &settings, map);
    for file in read_generations(&ledger, days, now, settings.retain_days) {
        if fold_census_file(&file, &mut census).is_err() {
            return Ok(unreadable_answer(&census, &ledger, days, want_json));
        }
    }
    let value = census.finish(&ledger);
    if want_json {
        return Ok(json_answer(&value));
    }
    Ok(CliAnswer::out(0, census_lines(&value, days, by_seat, settings.checks_shown)))
}

fn cost_days_of(map: &BTreeMap<String, Value>) -> Result<i64, Refusal> {
    match map.get("friction.cost_days") {
        None | Some(Value::Null) => Ok(WINDOW_DAYS),
        Some(v) => v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .filter(|n| *n > 0 && !v.is_boolean())
            .ok_or_else(|| {
                Refusal::with(
                    "settings",
                    format!(
                        "fleet friction cost: friction.cost_days is {v} — days and top must be positive whole numbers"
                    ),
                )
            }),
    }
}

fn cost_source_bytes_of(map: &BTreeMap<String, Value>) -> Option<u64> {
    map.get("friction.cost_source_bytes")
        .and_then(|v| (!v.is_boolean()).then(|| v.as_u64()).flatten())
        .filter(|&n| n > 0)
}

fn cost_inventory_bounds(map: &BTreeMap<String, Value>) -> (usize, usize) {
    let files = map
        .get("friction.cost_inventory_files")
        .and_then(|v| (!v.is_boolean()).then(|| v.as_u64()).flatten())
        .filter(|&n| n > 0)
        .unwrap_or(5000) as usize;
    let header_bytes = map
        .get("friction.cost_header_bytes")
        .and_then(|v| (!v.is_boolean()).then(|| v.as_u64()).flatten())
        .filter(|&n| n > 0)
        .unwrap_or(65_536) as usize;
    (files, header_bytes)
}

fn cost_inventory(global_dir: &Path, map: &BTreeMap<String, Value>) -> (Vec<Value>, Value) {
    let (file_limit, header_limit) = cost_inventory_bounds(map);
    let dirs = [
        ("store", global_dir.join("store")),
        ("reflex", global_dir.join("reflexes")),
    ];
    let mut rules: Vec<Value> = Vec::new();
    let mut scanned = 0usize;
    let mut complete = true;
    for (root_scope, dir) in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".md") {
                continue;
            }
            scanned += 1;
            if scanned > file_limit {
                return (
                    rules,
                    json!({"complete": false, "files": scanned - 1, "reason": "inventory file bound"}),
                );
            }
            let kind = if name.starts_with("prior-") || name.starts_with("legacy-") {
                "prior"
            } else if name.starts_with("heuristic-") {
                "heuristic"
            } else if name.starts_with("lex-") {
                "lexicon"
            } else if name.starts_with("ref-") {
                "reference"
            } else if name.starts_with("reflex-") {
                "reflex"
            } else {
                continue;
            };
            let path = entry.path();
            let Ok(bytes) = fleetd_infra::filecache::read_bounded(&path, 4 << 20) else {
                complete = false;
                continue;
            };
            let mut fences = 0u8;
            let mut used = 0usize;
            let mut id: Option<String> = None;
            let mut status = "live".to_owned();
            let mut valid_until: Option<String> = None;
            let mut ok = true;
            for raw_line in bytes.split_inclusive(|&b| b == b'\n') {
                used = used.saturating_add(raw_line.len());
                if used > header_limit {
                    ok = false;
                    break;
                }
                let Ok(line) = std::str::from_utf8(raw_line) else {
                    ok = false;
                    break;
                };
                if line.trim() == "---" {
                    fences += 1;
                    if fences == 2 {
                        break;
                    }
                    continue;
                }
                if fences != 1 {
                    ok = false;
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim().to_ascii_lowercase();
                    let v = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                    match k.as_str() {
                        "id" if kind != "lexicon" => id = Some(v),
                        "term" if kind == "lexicon" => id = Some(v),
                        "name" if kind == "reference" && id.is_none() => id = Some(v),
                        "status" if !v.is_empty() => status = v,
                        "valid_until" if !v.is_empty() => valid_until = Some(v),
                        _ => {}
                    }
                }
            }
            if !ok || fences != 2 {
                complete = false;
                continue;
            }
            if let Some(identity) = id.filter(|s| !s.is_empty()) {
                rules.push(json!({
                    "id": identity,
                    "type": kind,
                    "scope": root_scope,
                    "status": status,
                    "valid_until": valid_until,
                }));
            }
        }
    }
    (rules, json!({"complete": complete, "files": scanned}))
}

fn cost_top_of(map: &BTreeMap<String, Value>) -> Result<i64, Refusal> {
    match map.get("friction.cost_top") {
        None => Ok(COST_TOP_DEFAULT),
        Some(v) => match v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).filter(|n| *n > 0) {
            Some(n) => Ok(n),
            None => Err(Refusal::with(
                "settings",
                format!("fleet friction cost: friction.cost_top is {v} — days and top must be positive whole numbers"),
            )),
        },
    }
}

fn read_autopilot_state(global_dir: &Path) -> Value {
    let path = global_dir.join(".state/friction-autopilot.json");
    fleetd_infra::fs::read_regular(&path)
        .ok()
        .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok())
        .filter(|state| state["v"].as_f64() == Some(1.0))
        .unwrap_or(Value::Null)
}

/// Delay in seconds until the first resident autopilot pass, counted from the `last_pass` stamp
/// persisted in `.state/friction-autopilot.json` rather than process start.
pub fn autopilot_first_delay_s(global_dir: &Path, pass_every_s: f64, now: f64) -> f64 {
    let period = if pass_every_s.is_finite() && pass_every_s > 0.0 {
        pass_every_s.max(1.0)
    } else {
        DEFAULT_PASS_EVERY_S
    };
    let floor = FIRST_FLOOR_S.min(period);
    if !now.is_finite() || now <= 0.0 {
        return floor;
    }
    let Some(stamp) = read_autopilot_state(global_dir)["last_pass"]
        .as_f64()
        .filter(|t| t.is_finite() && *t > 0.0)
    else {
        return floor;
    };
    ((stamp + period) - now).clamp(floor, period)
}

/// Run one resident friction autopilot tick (`--tick`), persisting `.state/friction-autopilot.json`.
pub fn run_autopilot_tick(
    global_dir: &Path,
    map: &BTreeMap<String, Value>,
    now: f64,
    tasks: Option<&fleetd_tasks::Tasks>,
    seams: Option<&FrictionSeams>,
) -> CliAnswer {
    autopilot::run_pass(global_dir, map, &["--tick".to_owned()], now, tasks, seams)
}

fn autopilot_status(global_dir: &Path, map: &BTreeMap<String, Value>) -> CliAnswer {
    let state = read_autopilot_state(global_dir);
    let Some(at) = state["last_pass"].as_f64() else {
        let every = map.get("frictionpilot.pass_every_s").and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(900);
        return CliAnswer::out(0, vec![format!(
            "friction autopilot: no resident pass has run yet and the state file carries none (every {every}s)"
        )]);
    };
    let mut lines = vec![format!("friction autopilot: last resident pass {}", epoch_ts_f64(at))];
    if let Some(kept) = state["last_lines"].as_array() {
        lines.extend(kept.iter().filter_map(Value::as_str).filter(|line| !line.contains('\n')).map(str::to_owned));
        if lines.len() == 1 {
            lines.push("(a quiet pass)".to_owned());
        }
    } else {
        lines.push("(the stored pass's lines were not kept; this start has not run one yet)".to_owned());
    }
    CliAnswer::out(0, lines)
}

const MARK: &str = "[fleet/friction-autopilot:";

fn receipt_mark_serve(args: &[String]) -> Result<CliAnswer, Refusal> {
    match args {
        [] => Ok(CliAnswer::out(0, vec![MARK.to_owned()])),
        [one] if one == "--json" => Ok(json_answer(&json!({"mark": MARK}))),
        _ => Ok(refused("usage: fleet friction receipt-mark [--json]")),
    }
}

fn iso_week(at: f64) -> (String, i64) {
    let day = (at / 86_400.0).floor() as i64;
    let (y, m, d) = civil_from_days(day);
    let weekday = (days_from_civil(y, m, d) + 3).rem_euclid(7);
    let monday = day - weekday;
    // The ISO year is the year of the week's Thursday (monday + 3).
    let (ty, _, _) = civil_from_days(monday + 3);
    (format!("{:04}-W{:02}", ty, iso_week_number(monday, ty)), monday * 86_400)
}

/// The ISO week number of the Monday `monday` in ISO year `ty` (the Thursday's year): exactly Python's
/// `date.isocalendar().week`. Week 1 is the week containing Jan 4 (the first Thursday of the year), so the count is
/// the Monday's offset from the year's first ISO week's Monday — `(monday - jan1 + jan1_weekday) / 7 + 1`, minus one
/// more when Jan 1 itself falls Thu..Sun (ISO weekday > 3), because then the year's first Monday belongs to the
/// PREVIOUS year's last week and this year's week 1 starts a week later. `jan1_weekday` is ISO (Mon=0).
fn iso_week_number(monday: i64, ty: i64) -> i64 {
    let jan1 = days_from_civil(ty, 1, 1);
    let jan1_weekday = (jan1 + 3).rem_euclid(7);
    let week = (monday - jan1 + jan1_weekday).div_euclid(7) + 1;
    if jan1_weekday > 3 {
        week - 1
    } else {
        week
    }
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    Some(if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    })
}

fn say_hours(seconds: Option<f64>) -> String {
    match seconds {
        None => "UNKNOWN".to_owned(),
        Some(s) if s >= 172_800.0 => format!("{:.1}d", s / 86_400.0),
        Some(s) => format!("{:.1}h", s / 3600.0),
    }
}

fn breaks_serve(global_dir: &Path, map: &BTreeMap<String, Value>, args: &[String], now: f64) -> Result<CliAnswer, Refusal> {
    const BREAKS_USAGE: &str = "fleet friction breaks [--weeks N] [--json]";
    let mut weeks: Option<i64> = None;
    let mut want_json = false;
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        rest = tail;
        match head.as_str() {
            "--help" | "-h" => return Ok(CliAnswer::out(0, vec![BREAKS_USAGE.to_owned()])),
            "--json" => want_json = true,
            "--weeks" => match rest.first().and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
                Some(n) => {
                    weeks = Some(n);
                    rest = &rest[1..];
                }
                None => return Ok(CliAnswer { lines: Vec::new(), notes: vec![BREAKS_USAGE.to_owned()], rc: 2 }),
            },
            _ => return Ok(CliAnswer { lines: Vec::new(), notes: vec![BREAKS_USAGE.to_owned()], rc: 2 }),
        }
    }
    let settings = Settings::of(map);
    let weeks = weeks.unwrap_or(settings.breaks_weeks);
    if weeks <= 0 {
        return Err(Refusal::with("settings", "fleet friction breaks: friction.breaks_weeks must be a positive whole number"));
    }
    let expected = settings.breaks_expected_per_week;
    let since = now - weeks as f64 * 7.0 * 86_400.0;
    if [since, now].iter().any(|at| UtcTimestamp::from_unix_parts(at.floor() as i64, 0).is_none()) {
        return Ok(refused(BREAKS_USAGE));
    }
    let ledger = global_dir.join(".state").join("friction.jsonl");

    let mut episodes: BTreeMap<String, Episode> = BTreeMap::new();
    let mut unmatched_notice = 0_i64;
    let mut unmatched_fix = 0_i64;
    let mut retained: Option<f64> = None;
    let window_end = epoch_ts_f64(now);
    for file in read_generations(&ledger, weeks * 7, now, settings.retain_days) {
        let cached = match load_breaks_file(&file) {
            Ok(Some(c)) => c,
            Ok(None) => continue,
            Err(e) => {
                let reason = match e.kind() {
                    std::io::ErrorKind::PermissionDenied => "unreadable: PermissionError",
                    std::io::ErrorKind::NotADirectory => "unreadable: NotADirectoryError",
                    _ if file.is_dir() => "unreadable: IsADirectoryError",
                    _ => "unreadable: OSError",
                };
                if want_json {
                    let report = json!({
                        "weeks": weeks, "ledger": ledger.display().to_string(), "unreadable": reason,
                        "expected_per_week": expected, "by_week": null, "unmatched": null,
                        "retained_since": null, "window_start": null, "window_end": window_end,
                    });
                    return Ok(CliAnswer::out(1, vec![dumps_value(&report, None, true)]));
                }
                return Ok(CliAnswer {
                    lines: Vec::new(),
                    notes: vec![format!("fleet friction breaks: UNREADABLE — {reason} ({}). This is NOT zero breaks.", ledger.display())],
                    rc: 1,
                });
            }
        };
        if let Some(at) = cached.min_ts {
            retained = Some(retained.map_or(at, |r| r.min(at)));
        }
        for ev in &cached.events {
            match ev.kind {
                BreakKind::Break => {
                    let key = if !ev.ref_key.is_empty() {
                        ev.ref_key.clone()
                    } else if !ev.id_key.is_empty() {
                        ev.id_key.clone()
                    } else {
                        "?".to_owned()
                    };
                    let ep = episodes.entry(key).or_insert_with(|| Episode { at: ev.at, notice_at: None, fix_at: None });
                    ep.at = ep.at.min(ev.at);
                }
                BreakKind::Notice => match episodes.get_mut(&ev.ref_key) {
                    Some(ep) if !ev.ref_key.is_empty() => {
                        ep.notice_at.get_or_insert(ev.at);
                    }
                    _ => unmatched_notice += 1,
                },
                BreakKind::Fix => match episodes.get_mut(&ev.ref_key) {
                    Some(ep) if !ev.ref_key.is_empty() => {
                        ep.fix_at.get_or_insert(ev.at);
                    }
                    _ => unmatched_fix += 1,
                },
            }
        }
    }

    let mut by_week: BTreeMap<String, WeekFold> = BTreeMap::new();
    for ep in episodes.values() {
        if !(since <= ep.at && ep.at <= now) {
            continue;
        }
        let (wkey, _) = iso_week(ep.at);
        let w = by_week.entry(wkey).or_default();
        w.breaks += 1;
        match ep.notice_at {
            Some(n) => w.notice_s.push((n - ep.at).max(0.0)),
            None => w.unnoticed += 1,
        }
        match ep.fix_at {
            Some(f) => w.fix_s.push((f - ep.at).max(0.0)),
            None => w.open += 1,
        }
    }

    let start_day = (since / 86_400.0).floor() as i64;
    let (sy, sm, sd) = civil_from_days(start_day);
    let start_weekday = (days_from_civil(sy, sm, sd) + 3).rem_euclid(7);
    let mut monday = start_day - start_weekday; // the Monday of the window's first day
    let mut by_week_rows: Vec<Value> = Vec::new();
    while monday * 86_400 <= (now as i64) {
        let (wkey, monday_epoch) = iso_week(monday as f64 * 86_400.0);
        let w = by_week.get(&wkey).cloned().unwrap_or_default();
        let begin = since.max(monday_epoch as f64);
        let end = if begin > now { begin } else { now.min(monday_epoch as f64 + 7.0 * 86_400.0) };
        let coverage = match retained {
            None => "none",
            Some(r) if end < r => "none",
            Some(r) if begin < r => "partial",
            Some(_) => "full",
        };
        let known = coverage != "none";
        by_week_rows.push(json!({
            "week": wkey,
            "breaks": if known { json!(w.breaks) } else { Value::Null },
            "expected": expected,
            "coverage": coverage,
            "open": if known { json!(w.open) } else { Value::Null },
            "unnoticed": if known { json!(w.unnoticed) } else { Value::Null },
            "median_notice_s": median(&w.notice_s),
            "median_fix_s": median(&w.fix_s),
        }));
        monday += 7; // a DAY number: calendar week advance is +7 days, not 7*86400 seconds
    }

    let window_start = epoch_ts_f64(since);
    let retained_since = retained.map(epoch_ts_f64);
    if want_json {
        return Ok(json_answer(&json!({
            "weeks": weeks,
            "ledger": ledger.display().to_string(),
            "unreadable": null,
            "expected_per_week": expected,
            "by_week": by_week_rows,
            "unmatched": {"notice": unmatched_notice, "fix": unmatched_fix},
            "retained_since": retained_since,
            "window_start": window_start,
            "window_end": window_end,
        })));
    }
    let mut lines = vec![
        format!(
            "fleet friction breaks — reversible breaks per ISO week, {window_start} .. {window_end} (expected rate {expected}/week: a reported comparator, NOT an error budget or a paging threshold)"
        ),
        format!(
            "  the ledger retains rows from {}; a week before that is UNKNOWN, never zero breaks",
            retained_since.as_deref().unwrap_or("nothing (no rows)")
        ),
    ];
    for w in &by_week_rows {
        let week = w["week"].as_str().unwrap_or("?");
        let expected = w["expected"].as_i64().unwrap_or(0);
        match w["breaks"].as_i64() {
            None => lines.push(format!(
                "  {week}  UNKNOWN (expected {expected}): the ledger no longer holds this week"
            )),
            Some(breaks) => {
                let coverage = w["coverage"].as_str().unwrap_or("full");
                let notice = say_hours(w["median_notice_s"].as_f64());
                let fix = say_hours(w["median_fix_s"].as_f64());
                let open = w["open"].as_i64().unwrap_or(0);
                let unnoticed = w["unnoticed"].as_i64().unwrap_or(0);
                let mut line = format!(
                    "  {week}  {breaks:>2} break{}{} (expected {expected}): noticed {notice}, fixed {fix}",
                    if breaks == 1 { "" } else { "s" },
                    if coverage == "partial" { " at least (partly retained)" } else { "" }
                );
                if open > 0 {
                    line.push_str(&format!("; {open} still open"));
                }
                if unnoticed > 0 {
                    line.push_str(&format!("; {unnoticed} unnoticed"));
                }
                lines.push(line);
            }
        }
    }
    if unmatched_notice > 0 || unmatched_fix > 0 {
        lines.push(format!(
            "  unmatched: {unmatched_notice} notice, {unmatched_fix} fix event{} named a break no break event recorded",
            if unmatched_fix == 1 { "" } else { "s" }
        ));
    }
    Ok(CliAnswer::out(0, lines))
}

/// One break/notice/fix episode in the fold: the break's earliest `at`, and the first `notice_at`/`fix_at` that
/// matched its `ref` (None = no such event, so the latency is UNKNOWN).
#[derive(Default)]
struct Episode {
    at: f64,
    notice_at: Option<f64>,
    fix_at: Option<f64>,
}

/// One ISO week's fold: the break count, the still-open and unnoticed counts, and the per-week latency samples.
#[derive(Clone, Default)]
struct WeekFold {
    breaks: i64,
    open: i64,
    unnoticed: i64,
    notice_s: Vec<f64>,
    fix_s: Vec<f64>,
}

fn cost_serve(global_dir: &Path, map: &BTreeMap<String, Value>, args: &[String], now: f64) -> Result<CliAnswer, Refusal> {
    const COST_USAGE: &str = "usage: fleet friction cost [--days N] [--top N|--all] [--json]\n  Read-only refusal-event counts over the retained window; --top and --all change only the view.";
    let (mut days, mut top, mut want_json, mut everything) = (None, None, false, false);
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        rest = tail;
        match head.as_str() {
            "--json" => want_json = true,
            "--all" => everything = true,
            "--days" | "--top" => {
                let slot = if head == "--days" { &mut days } else { &mut top };
                match rest.first().and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n > 0) {
                    Some(n) => {
                        *slot = Some(n);
                        rest = &rest[1..];
                    }
                    None => {
                        return Ok(refused(&format!("fleet friction cost: {head} needs a positive whole number\n{COST_USAGE}")))
                    }
                }
            }
            other => return Ok(refused(&format!("fleet friction cost: unknown argument '{other}'\n{COST_USAGE}"))),
        }
    }
    let settings = Settings::of(map);
    let days = match days {
        Some(n) => n,
        None => cost_days_of(map)?,
    };
    let top = match top {
        Some(n) => n,
        None => cost_top_of(map)?,
    };
    let source_bytes_cap = cost_source_bytes_of(map);
    let since = now - days as f64 * 86_400.0;
    let ledger = global_dir.join(".state").join("friction.jsonl");
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut invalid = 0_i64;
    let mut unreadable = false;
    let mut unreadable_reason: Option<String> = None;
    let generations = read_generations(&ledger, days, now, settings.retain_days);
    if let Some(source_bytes_cap) = source_bytes_cap {
        let mut source_bytes: u64 = 0;
        for file in &generations {
            match std::fs::symlink_metadata(file) {
                Ok(meta) if meta.is_file() => {
                    source_bytes = source_bytes.saturating_add(meta.len());
                    if source_bytes > source_bytes_cap {
                        unreadable = true;
                        unreadable_reason = Some(format!(
                            "source exceeds friction.cost_source_bytes ({source_bytes} > {source_bytes_cap})"
                        ));
                        break;
                    }
                }
                Ok(_) => {
                    unreadable = true;
                    unreadable_reason = Some("unreadable: OSError".to_owned());
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    unreadable = true;
                    unreadable_reason = Some("unreadable: OSError".to_owned());
                    break;
                }
            }
        }
    }
    if !unreadable {
        for file in generations {
            if fold_cost_file(&file, &settings.exclude_project_prefixes, since, now, &mut counts, &mut invalid).is_err()
            {
                unreadable = true;
                unreadable_reason = Some("unreadable: OSError".to_owned());
                break;
            }
        }
    }
    let mut ranked_rows: Vec<(String, i64)> = if unreadable { Vec::new() } else { counts.into_iter().collect() };
    ranked_rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let shown: Vec<(String, i64)> = if everything {
        ranked_rows
    } else {
        ranked_rows.into_iter().take(top as usize).collect()
    };
    let entries: Vec<Value> = shown
        .into_iter()
        .map(|(key, n)| {
            json!({
                "rule": format!("gate:{key}"),
                "metric": "refusal-events",
                "observed_events": n,
                "units": "events/retained-window",
                "valid_until": Value::Null,
            })
        })
        .collect();
    let (inv_rules, inv_coverage) = cost_inventory(global_dir, map);
    let status = if unreadable { "UNKNOWN" } else { "observed" };
    let (start, end) = (epoch_ts_f64(since), epoch_ts_f64(now));
    let mut value = json!({
        "days": days,
        "top": top,
        "window_start": start,
        "window_end": end,
        "rankings": {"refusals": entries},
        "sources": {"refusals": {"status": status, "invalid_rows": invalid}},
        "inventory": {"rules": inv_rules, "coverage": inv_coverage},
        "unreadable": if unreadable { json!(unreadable_reason.as_deref().unwrap_or("unreadable: OSError")) } else { Value::Null },
    });
    value["not_computed"] = json!([
        {"key": "rankings.deliveries", "why": "needs the injection fire ledger reader; not yet computed here"},
    ]);
    if want_json {
        let mut answer = json_answer(&value);
        if unreadable {
            answer.rc = 1;
        }
        return Ok(answer);
    }
    let mut lines = vec![format!("rule cost proxy: {start} .. {end}; full-window coverage UNKNOWN")];
    lines.push(format!("refusals: {status}; invalid rows {invalid}; units events/retained-window"));
    for entry in &entries {
        lines.push(format!(
            "  {:>7}  {}  valid_until=UNKNOWN; legitimate UNKNOWN; harm UNKNOWN; keep/UNKNOWN",
            entry["observed_events"], entry["rule"]
        ));
    }
    lines.push("deliveries and inventory: not computed (named in the --json not_computed); nothing measured".to_owned());
    Ok(CliAnswer::out(if unreadable { 1 } else { 0 }, lines))
}

fn unreadable_answer(census: &Census, ledger: &Path, days: i64, want_json: bool) -> CliAnswer {
    let report = census.unreadable(ledger, days, "OSError");
    if want_json {
        return CliAnswer::out(1, vec![dumps_value(&report, None, true)]);
    }
    CliAnswer {
        lines: Vec::new(),
        notes: vec![format!(
            "fleet friction: UNREADABLE — {} ({}). This is NOT zero refusals.",
            report["unreadable"].as_str().unwrap_or("unreadable"),
            ledger.display()
        )],
        rc: 1,
    }
}

fn not_computed(has_shapes: bool) -> Value {
    Value::Array(NOT_COMPUTED.iter().filter(|(key, _)| !has_shapes || !key.starts_with("command_shapes")).map(|(key, why)| json!({"key": key, "why": why})).collect())
}

fn refused(text: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: text.split('\n').map(str::to_owned).collect(), rc: 2 }
}

fn json_answer(value: &Value) -> CliAnswer {
    CliAnswer::out(0, vec![dumps_value(value, None, true)])
}

fn stream_friction_file(path: &Path, mut on_line: impl FnMut(&[u8], bool)) -> std::io::Result<bool> {
    let file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let res = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
        if !line.over_long {
            on_line(line.bytes(), line.terminated);
        }
    });
    if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    res?;
    Ok(true)
}


/// Historical `stop-guard` beacon holds were logged as `Stop:stop-ending` (`away_ending::stop_ending` logs no
/// friction row). Alias them onto `stop-beacon` on read so a 7-day census does not split the week in two.
fn canonical_stop_rung<'a>(guard: &str, rung: &'a str) -> &'a str {
    if guard == "stop-guard" && rung == "stop-ending" { "stop-beacon" } else { rung }
}

fn cost_key(row: &Value) -> String {
    let guard = token_of(row.get("guard"));
    let reason = token_or(row.get("reason"));
    if guard == "stop-guard" {
        if let Some(prefix) = reason.strip_suffix(":stop-ending") {
            return format!("{guard}|{prefix}:stop-beacon");
        }
    }
    format!("{guard}|{reason}")
}

fn rung_of(guard: &str, reason: Option<&str>) -> String {
    let raw = reason
        .filter(|r| crate::settle::friction::token(r))
        .and_then(|r| r.rsplit_once(':'))
        .map_or("(unlabeled)", |(_, last)| last);
    canonical_stop_rung(guard, raw).to_owned()
}

fn checks_of(row: &Value, guard: &str) -> Vec<String> {
    let named = row
        .get("facts")
        .and_then(|f| f.get("checks"))
        .and_then(Value::as_str)
        .filter(|c| crate::settle::friction::token(c));
    match named {
        Some(c) => c.split('.').map(|s| canonical_stop_rung(guard, s).to_owned()).collect(),
        None if !guard.is_empty() => vec![rung_of(guard, row.get("reason").and_then(Value::as_str))],
        None => vec!["(unlabeled)".to_owned()],
    }
}

#[derive(Default)]
struct Census {
    days: i64,
    prefix: String,
    expected_per_week: i64,
    excluded: Vec<String>,
    invalid: i64,
    total: i64,
    passes: [i64; 3],
    guards: BTreeMap<String, BTreeMap<String, i64>>,
    per_rung: BTreeMap<String, BTreeMap<String, BTreeMap<String, i64>>>,
    shapes: BTreeMap<String, i64>,
    shapes_by_rung: BTreeMap<String, BTreeMap<String, i64>>,
    per_check: BTreeMap<String, BTreeMap<String, i64>>,
    by_guard: BTreeMap<String, BTreeMap<String, i64>>,
    by_env: BTreeMap<String, i64>,
    bypass_total: i64,
    mismatched: i64,
    by_gate: BTreeMap<String, BTreeMap<String, i64>>,
    by_declared: BTreeMap<String, i64>,
    declared_total: i64,
    since: f64,
    until: f64,
    why_shown: i64,
    why_max_chars: i64,
    whys: BTreeMap<String, Vec<(f64, String)>>,
    /// Configured `judge.rungs` names for the complete guard census (zero rows included, missing-code marked).
    configured_rungs: Vec<String>,
}

impl Census {
    fn new(days: i64, now: f64, settings: &Settings, map: &BTreeMap<String, Value>) -> Census {
        let configured_rungs = map
            .get(crate::chains::JUDGE_RUNGS_KEY)
            .or_else(|| crate::facts::catalog_default(crate::chains::JUDGE_RUNGS_KEY))
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        Census {
            days,
            prefix: settings.bypass_prefix.clone(),
            expected_per_week: settings.breaks_expected_per_week,
            excluded: settings.exclude_project_prefixes.clone(),
            why_shown: settings.why_shown,
            why_max_chars: settings.why_max_chars,
            since: now - days as f64 * 86_400.0,
            until: now,
            configured_rungs,
            ..Census::default()
        }
    }

    fn record_valid_row(&mut self, row: &Value, at_f64: f64, guard: &str) {
        if fleetd_infra::friction::is_synthetic_probe(row) {
            return;
        }
        match category(row, &self.prefix) {
            Some("declared") => {
                let reason = token_or(row.get("reason"));
                *self.by_gate.entry(token_or(row.get("gate"))).or_default().entry(reason.clone()).or_default() += 1;
                *self.by_declared.entry(reason).or_default() += 1;
                self.declared_total += 1;
            }
            Some("bypass") => {
                let reason = token_of(row.get("reason"));
                let env = match reason.strip_prefix(self.prefix.as_str()).unwrap_or("") {
                    "" => "(unlabeled)".to_owned(),
                    env => env.to_owned(),
                };
                *self.by_guard.entry(guard.to_owned()).or_default().entry(env.clone()).or_default() += 1;
                *self.by_env.entry(env).or_default() += 1;
                self.bypass_total += 1;
            }
            // One row stands for `n` rewritten calls (settle::friction counts them); an older row, for one.
            Some("rewrite") => self.passes[0] += row.get("n").and_then(Value::as_i64).unwrap_or(1).max(1),
            Some("cant_tell") => self.passes[1] += 1,
            Some("other_pass") => self.passes[2] += 1,
            Some("refusal") => {
                let seat = label(row);
                *self.guards.entry(guard.to_owned()).or_default().entry(seat.clone()).or_default() += 1;
                let rung = rung_of(guard, row.get("reason").and_then(Value::as_str));
                let reason = row.get("reason").and_then(Value::as_str).unwrap_or_default();
                if guard == "argv-guard" && (reason.starts_with("PreToolUse:Bash:") || reason.starts_with("PreToolUse:Monitor:")) {
                    let shape = row.pointer("/facts/shape").and_then(Value::as_str)
                        .filter(|s| crate::settle::friction::valid_shape(s)).unwrap_or("UNKNOWN:missing");
                    *self.shapes.entry(shape.to_owned()).or_default() += 1;
                    *self.shapes_by_rung.entry(rung.clone()).or_default().entry(shape.to_owned()).or_default() += 1;
                }
                *self.per_rung.entry(guard.to_owned()).or_default().entry(seat).or_default().entry(rung).or_default() += 1;
                for check in checks_of(row, guard) {
                    *self.per_check.entry(guard.to_owned()).or_default().entry(check).or_default() += 1;
                }
                self.mismatched += i64::from(row.get("repo").is_some() || row.get("sha").is_some());
                if let Some(why) = row.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()) {
                    self.whys.entry(guard.to_owned()).or_default().push((at_f64, why.to_owned()));
                }
                self.total += 1;
            }
            _ => {}
        }
    }

    fn merge_agg(&mut self, agg: &CensusAgg) {
        self.total += agg.total;
        for (dst, src) in self.passes.iter_mut().zip(agg.passes) {
            *dst += src;
        }
        for (g, seats) in &agg.guards {
            let dst = self.guards.entry(g.clone()).or_default();
            for (s, n) in seats {
                *dst.entry(s.clone()).or_default() += *n;
            }
        }
        for (g, seats) in &agg.per_rung {
            let dst_g = self.per_rung.entry(g.clone()).or_default();
            for (s, rungs) in seats {
                let dst_s = dst_g.entry(s.clone()).or_default();
                for (r, n) in rungs {
                    *dst_s.entry(r.clone()).or_default() += *n;
                }
            }
        }
        for (sh, n) in &agg.shapes {
            *self.shapes.entry(sh.clone()).or_default() += *n;
        }
        for (r, shapes) in &agg.shapes_by_rung {
            let dst = self.shapes_by_rung.entry(r.clone()).or_default();
            for (sh, n) in shapes {
                *dst.entry(sh.clone()).or_default() += *n;
            }
        }
        for (g, checks) in &agg.per_check {
            let dst = self.per_check.entry(g.clone()).or_default();
            for (c, n) in checks {
                *dst.entry(c.clone()).or_default() += *n;
            }
        }
        for (g, envs) in &agg.by_guard {
            let dst = self.by_guard.entry(g.clone()).or_default();
            for (e, n) in envs {
                *dst.entry(e.clone()).or_default() += *n;
            }
        }
        for (e, n) in &agg.by_env {
            *self.by_env.entry(e.clone()).or_default() += *n;
        }
        self.bypass_total += agg.bypass_total;
        self.mismatched += agg.mismatched;
        for (g, reasons) in &agg.by_gate {
            let dst = self.by_gate.entry(g.clone()).or_default();
            for (r, n) in reasons {
                *dst.entry(r.clone()).or_default() += *n;
            }
        }
        for (r, n) in &agg.by_declared {
            *self.by_declared.entry(r.clone()).or_default() += *n;
        }
        self.declared_total += agg.declared_total;
        for (g, whys) in &agg.whys {
            let dst = self.whys.entry(g.clone()).or_default();
            for (raw, &at) in whys {
                dst.push((at, raw.clone()));
            }
        }
    }

    fn unreadable(&self, ledger: &Path, days: i64, kind: &str) -> Value {
        let mut value = json!({"days": days, "ledger": ledger.display().to_string(), "unreadable": format!("unreadable: {kind}")});
        for key in [
            "total", "invalid", "rewrites", "cant_tell", "other_passes", "guards", "all_guards", "checks", "rungs",
            "bypasses", "declared", "outcomes", "command_shapes", "command_shapes_by_rung", "seat_hours",
        ] {
            value[key] = Value::Null;
        }
        value["expected_per_week"] = json!(self.expected_per_week);
        value["not_computed"] = not_computed(false);
        value
    }

    fn finish(&self, ledger: &Path) -> Value {
        let guards: Vec<Value> = order_maps(&self.guards)
            .into_iter()
            .map(|(guard, seats)| {
                let whys: Vec<Value> = self
                    .whys
                    .get(guard)
                    .map(|rows| {
                        let mut rows: Vec<&(f64, String)> = rows.iter().collect();
                        rows.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                        let mut seen: Vec<String> = Vec::new();
                        for (_, raw) in rows {
                            if seen.len() >= self.why_shown as usize {
                                break;
                            }
                            if let Some(line) = crate::friction_record::why_text(raw, self.why_max_chars) {
                                if !seen.contains(&line) {
                                    seen.push(line);
                                }
                            }
                        }
                        seen.into_iter().map(Value::from).collect()
                    })
                    .unwrap_or_default();
                json!({
                    "guard": guard,
                    "refusals": sum(seats),
                    "whys": if self.whys.contains_key(guard) { Value::Array(whys) } else { Value::Null },
                    "seats": ranked(seats),
                    "checks": ranked(self.per_check.get(guard).unwrap_or(&BTreeMap::new())),
                })
            })
            .collect();
        let bypass_guards: Vec<Value> = order_maps(&self.by_guard)
            .into_iter()
            .map(|(guard, envs)| json!({"guard": guard, "skips": sum(envs), "envs": ranked(envs)}))
            .collect();
        let declared_gates: Vec<Value> = order_maps(&self.by_gate)
            .into_iter()
            .map(|(gate, reasons)| json!({"gate": gate, "passes": sum(reasons), "reasons": ranked(reasons)}))
            .collect();
        let rungs = Value::Object(
            self.per_rung
                .iter()
                .map(|(guard, seats)| {
                    let inner = seats.iter().map(|(seat, rungs)| (seat.clone(), ranked(rungs))).collect();
                    (guard.clone(), Value::Object(inner))
                })
                .collect(),
        );
        let mut inventory: BTreeMap<String, (Vec<&'static str>, bool)> = BTreeMap::new();
        let mut add = |name: String, source: &'static str, has_code: bool| {
            let entry = inventory.entry(name).or_insert_with(|| (Vec::new(), false));
            if !entry.0.contains(&source) {
                entry.0.push(source);
            }
            entry.1 |= has_code;
        };
        for name in &self.configured_rungs {
            add(name.clone(), "judge.rungs", false);
        }
        for name in fleetd_store::settings::rungs::shipped_rule_ids() {
            add(name, "rules", true);
        }
        for name in fleetd_infra::guardhooks::native_rails() {
            add(name.to_owned(), "native-rail", true);
        }
        let mut all_rows: Vec<(String, i64, Vec<&'static str>, bool)> = inventory
            .into_iter()
            .map(|(name, (sources, has_code))| {
                let direct = self.guards.get(&name).map_or(0, sum);
                let as_rung: i64 = self
                    .per_rung
                    .iter()
                    .filter(|(g, _)| *g != &name)
                    .flat_map(|(_, seats)| seats.values())
                    .filter_map(|rungs| rungs.get(&name))
                    .sum();
                (name, direct + as_rung, sources, has_code)
            })
            .collect();
        all_rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let all_guards: Vec<Value> = all_rows
            .into_iter()
            .map(|(name, refusals, sources, has_code)| {
                json!({
                    "name": name,
                    "refusals": refusals,
                    "sources": sources,
                    "has_code": has_code,
                })
            })
            .collect();
        let mut value = json!({
            "days": self.days,
            "ledger": ledger.display().to_string(),
            "unreadable": Value::Null,
            "expected_per_week": self.expected_per_week,
            "total": self.total,
            "invalid": self.invalid,
            "rewrites": self.passes[0],
            "cant_tell": self.passes[1],
            "other_passes": self.passes[2],
            "guards": guards,
            "all_guards": all_guards,
            "checks": Value::Object(self.per_check.iter().map(|(g, c)| (g.clone(), ranked(c))).collect()),
            "rungs": rungs,
            "bypasses": {
                "total": self.bypass_total,
                "mismatched": self.mismatched,
                "envs": ranked(&self.by_env),
                "guards": bypass_guards,
            },
            "declared": {"total": self.declared_total, "reasons": ranked(&self.by_declared), "gates": declared_gates},
            "outcomes": Value::Null,
            "command_shapes": Value::Null,
            "command_shapes_by_rung": Value::Null,
            "seat_hours": Value::Null,
        });
        let measured = self.shapes.keys().any(|s| s != "UNKNOWN:missing");
        if measured {
            value["command_shapes"] = ranked(&self.shapes);
            value["command_shapes_by_rung"] = Value::Object(self.shapes_by_rung.iter().map(|(r, counts)| (r.clone(), ranked(counts))).collect());
        }
        value["not_computed"] = not_computed(measured);
        value
    }
}

fn sum(d: &BTreeMap<String, i64>) -> i64 {
    d.values().sum()
}

fn ranked(d: &BTreeMap<String, i64>) -> Value {
    let mut rows: Vec<(&String, &i64)> = d.iter().collect();
    rows.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    Value::Object(rows.into_iter().map(|(k, n)| (k.clone(), json!(n))).collect())
}

/// The maps of maps a guard/bypass/declared list is built from, their totals descending.
fn order_maps(d: &BTreeMap<String, BTreeMap<String, i64>>) -> Vec<(&String, &BTreeMap<String, i64>)> {
    let mut rows: Vec<(&String, &BTreeMap<String, i64>)> = d.iter().collect();
    rows.sort_by(|a, b| sum(b.1).cmp(&sum(a.1)).then_with(|| a.0.cmp(b.0)));
    rows
}

fn token_or(v: Option<&Value>) -> String {
    match token_of(v) {
        s if s.is_empty() => "(unlabeled)".to_owned(),
        s => s,
    }
}

fn census_lines(result: &Value, days: i64, by_seat: bool, checks_shown: i64) -> Vec<String> {
    let plural = |n: i64, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let counts = |v: &Value| -> Vec<String> {
        // `ranked` already ordered `v` (count descending, then key); a `serde_json::Value::Object` is a BTreeMap and
        // lost that order, so the sort `ranked` used is re-applied here rather than trusting the map's own key order.
        let mut rows: Vec<(&String, i64)> =
            v.as_object().into_iter().flatten().map(|(k, n)| (k, n.as_i64().unwrap_or(0))).collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        rows.into_iter().map(|(k, n)| format!("{k} {n}")).collect()
    };
    let mut out = vec![format!(
        "fleet friction — {} in the last {}",
        plural(result["total"].as_i64().unwrap_or(0), "refusal"),
        plural(days, "day")
    )];
    for g in result["guards"].as_array().into_iter().flatten() {
        let guard = g["guard"].as_str().unwrap_or("");
        let mut line = format!("  {:5}  {guard}", g["refusals"].as_i64().unwrap_or(0));
        if by_seat {
            line.push_str(&format!("  [{}]", counts(&g["seats"]).join(", ")));
        }
        out.push(line);
        let per = counts(&g["checks"]);
        let only_self = per.len() <= 1
            && per.iter().all(|c| c.rsplit_once(' ').is_some_and(|(name, _)| name == guard || name == "(unlabeled)"));
        if checks_shown > 0 && !only_self {
            let more = per.len().saturating_sub(checks_shown as usize);
            let listed = per.iter().take(checks_shown as usize).cloned().collect::<Vec<_>>().join(", ");
            out.push(format!("         by check: {listed}{}", if more > 0 { format!(", +{more} more") } else { String::new() }));
        }
        for why in g["whys"].as_array().into_iter().flatten() {
            if let Some(w) = why.as_str() {
                out.push(format!("         - {w}"));
            }
        }
    }
    let bp = &result["bypasses"];
    if bp["total"].as_i64().unwrap_or(0) > 0 {
        out.push(format!("  bypasses (skipped rungs, not refusals): {}", bp["total"]));
        for g in bp["guards"].as_array().into_iter().flatten() {
            out.push(format!("  {:5}  {}  [{}]", g["skips"].as_i64().unwrap_or(0), g["guard"].as_str().unwrap_or(""), counts(&g["envs"]).join(", ")));
        }
    }
    if let Some(n) = bp["mismatched"].as_i64().filter(|n| *n > 0) {
        out.push(format!(
            "  ({n} row{} with skip provenance and no bypass: reason; the writer and this reader disagree)",
            if n == 1 { "" } else { "s" }
        ));
    }
    for (key, label) in [("rewrites", "rewrites"), ("cant_tell", "cant-tell passes"), ("other_passes", "other passes")] {
        if let Some(n) = result[key].as_i64().filter(|n| *n > 0) {
            out.push(format!("  {label} (not refusals): {n}"));
        }
    }
    if let Some(n) = result["declared"]["total"].as_i64().filter(|n| *n > 0) {
        out.push(format!("  declared passes (not refusals): {n}"));
        for g in result["declared"]["gates"].as_array().into_iter().flatten() {
            out.push(format!(
                "  {:5}  {}  [{}]",
                g["passes"].as_i64().unwrap_or(0),
                g["gate"].as_str().unwrap_or(""),
                counts(&g["reasons"]).join(", ")
            ));
        }
    }
    if let Some(n) = result["invalid"].as_i64().filter(|n| *n > 0) {
        out.push(format!("  ({n} ledger row{} not countable)", if n == 1 { "" } else { "s" }));
    }
    if let Some(all) = result["all_guards"].as_array().filter(|a| !a.is_empty()) {
        let zeros = all.iter().filter(|g| g["refusals"].as_i64().unwrap_or(0) == 0).count();
        let no_code = all.iter().filter(|g| g["has_code"].as_bool() == Some(false)).count();
        let tail = if no_code > 0 { format!(", {no_code} no code") } else { String::new() };
        out.push(format!("  guards ({} total, {zeros} at zero{tail}):", all.len()));
        for g in all {
            let name = g["name"].as_str().unwrap_or("");
            let count = g["refusals"].as_i64().unwrap_or(0);
            let sources = g["sources"]
                .as_array()
                .map(|s| s.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            let mark = if g["has_code"].as_bool() == Some(false) { "  NO CODE" } else { "" };
            out.push(format!("  {:5}  {name}  [{sources}]{mark}", count));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_map() -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    #[test]
    fn autopilot_status_distinguishes_no_pass_quiet_and_pre_upgrade_lines() {
        let root = std::env::temp_dir().join(format!("g5f-autopilot-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let state = root.join(".state");
        let path = state.join("friction-autopilot.json");
        let map = BTreeMap::from([("frictionpilot.pass_every_s".to_owned(), json!(123))]);
        let status = || serve(&root, &map, &["autopilot".into(), "--status".into()], 2_000.0).unwrap();
        let none = CliAnswer::out(0, vec![
            "friction autopilot: no resident pass has run yet and the state file carries none (every 123s)".into()
        ]);
        assert_eq!(status(), none);
        assert!(!state.exists(), "a status read must not initialize state");
        std::fs::create_dir(&state).unwrap();
        for raw in ["{", "[]", r#"{"v":2,"last_pass":1}"#, r#"{"v":1,"last_pass":"1"}"#, r#"{"v":1,"last_lines":["old"]}"#] {
            std::fs::write(&path, raw).unwrap();
            assert_eq!(status(), none, "{raw}");
        }
        let header = "friction autopilot: last resident pass 1970-01-01T00:15:00Z";
        let old = "(the stored pass's lines were not kept; this start has not run one yet)";
        for (raw, body) in [
            (r#"{"v":1,"last_pass":900}"#, old),
            (r#"{"v":1,"last_pass":900,"last_lines":"bad"}"#, old),
            (r#"{"v":1,"last_pass":900,"last_lines":[]}"#, "(a quiet pass)"),
            (r#"{"v":1,"last_pass":900,"last_lines":[null,"bad\nline",4]}"#, "(a quiet pass)"),
            (r#"{"v":1,"last_pass":900.95,"last_lines":[false,"kept","bad\nline"]}"#, "kept"),
        ] {
            std::fs::write(&path, raw).unwrap();
            assert_eq!(status(), CliAnswer::out(0, vec![header.into(), body.into()]), "{raw}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 1, "no lock or new ledger");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn autopilot_owner_then_sorted_unknown_then_status_before_any_pass_flag() {
        let root = std::env::temp_dir().join(format!("g5f-autopilot-flags-{}", std::process::id()));
        let call = |map: &BTreeMap<String, Value>, flags: &[&str]| {
            let mut args = vec!["autopilot".to_owned()];
            args.extend(flags.iter().map(|s| (*s).to_owned()));
            serve(&root, map, &args, 2_000.0).unwrap()
        };
        let bad = ["--zzz", "--status", "--aaa", "--tick"];
        let off = BTreeMap::from([("frictionpilot.enabled".to_owned(), json!(false))]);
        let disabled = call(&off, &bad);
        assert_eq!(disabled.rc, 3);
        assert!(disabled.lines.is_empty() && disabled.notes[0].contains("not composed"));
        let on = settings_map();
        for flags in [&bad[..], &["--aaa", "--dry-run"]] {
            let unknown = call(&on, flags);
            assert_eq!(unknown.rc, 2);
            assert!(unknown.lines.is_empty());
            assert_eq!(unknown.notes[0], "fleet friction autopilot: unknown argument '--aaa'");
            assert!(unknown.notes[1].contains("fleet friction autopilot"));
        }
        let mixed = call(&on, &["--tick", "--status", "--json", "--dry-run", "--status"]);
        assert_eq!(mixed, call(&on, &["--status"]));
        assert_eq!(mixed.rc, 0);
        assert!(mixed.lines[0].ends_with("(every 900s)"));
        assert!(!root.exists());
    }

    /// The window is `[now - days, now]`. `now = 0.0` is the shape a caller's failed clock read takes when it is handed
    /// down as `unwrap_or(0.0)`: every real row (near 1.7e9) falls outside the window, and the census prints as a
    /// measured zero. This arm FAILS on the pre-guard code — its failure message prints the answer it got, which is the
    /// empty census `total=0 rc=0` — and PASSES once `serve` refuses a `now` it cannot window by.
    #[test]
    fn a_clock_that_did_not_read_refuses_rather_than_printing_an_empty_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let refusal = match serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], bad) {
                Err(refusal) => refusal,
                Ok(answer) => {
                    let doc: Value = answer.lines.first()
                        .and_then(|l| serde_json::from_str(l).ok())
                        .unwrap_or(Value::Null);
                    panic!(
                        "now={bad} answered instead of refusing: it printed an empty census total={} rc={} over a \
                         window no real row can fall in",
                        doc["total"], answer.rc
                    );
                }
            };
            assert_eq!(refusal.reason, CLOCK_UNAVAILABLE, "now={bad}: {refusal:?}");
            assert!(refusal.detail.as_deref().unwrap_or("").contains("nothing was measured"), "{refusal:?}");
        }
    }

    /// A real instant is not refused (the control for the arm above): the same ledger counts its one row.
    #[test]
    fn a_real_clock_still_answers_the_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-clock-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        let answer = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0)
            .expect("a real instant answers");
        let doc: Value = serde_json::from_str(&answer.lines[0]).unwrap();
        assert_eq!(doc["total"], json!(1), "{doc}");
    }

    /// THE RED-FIRST TOOTH for the tip's own fix: a guard whose refusal answered for a check whose NAME is a prefix of another check name (`reach` / `reachcallers`, both live in this codebase and both emitting `Check: "reach"` from one arm and `"reachcallers"` from another).
    #[test]
    fn a_check_that_merely_starts_with_the_guard_name_still_prints_by_check() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{
                "guard": "reach",
                "refusals": 1,
                "whys": Value::Null,
                "seats": {"seat-a": 1},
                "checks": {"reachcallers": 1}
            }],
            "bypasses": {"total": 0, "mismatched": 0, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        let by_check = lines.iter().find(|l| l.trim_start().starts_with("by check:"));
        assert_eq!(by_check.map(String::as_str), Some("         by check: reachcallers 1"), "{lines:#?}");
    }

    #[test]
    fn read_generations_bounds_extreme_retain_days_without_overflow() {
        let base = std::env::temp_dir().join(format!("fleet-friction-retain-{}.jsonl", std::process::id()));
        let got_max = read_generations(&base, i64::MAX, 1_796_504_400.0, i64::MAX);
        assert_eq!(got_max, vec![base.clone()]);
        let got_min = read_generations(&base, 7, 1_796_504_400.0, i64::MIN);
        assert_eq!(got_min, vec![base]);
    }

    #[test]
    fn a_check_equal_to_the_guard_name_is_suppressed() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{"guard": "reach", "refusals": 1, "whys": Value::Null, "seats": {"seat-a": 1}, "checks": {"reach": 1}}],
            "bypasses": {"total": 0, "mismatched": 0, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        assert!(!lines.iter().any(|l| l.trim_start().starts_with("by check:")), "{lines:#?}");
    }

    #[test]
    fn an_unreadable_ledger_answers_rc_1_and_a_note_not_an_empty_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state/friction.jsonl")).unwrap();
        let text = serve(&root, &settings_map(), &["--days".into(), "1".into()], 1_796_504_400.0).unwrap();
        assert_eq!(text.rc, 1, "{text:?}");
        assert!(text.lines.is_empty(), "a text caller gets no stdout line: {text:?}");
        assert!(
            text.notes.iter().any(|n| n.contains("UNREADABLE") && n.contains("NOT zero refusals")),
            "{text:?}"
        );
        let json = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        assert_eq!(json.rc, 1, "{json:?}");
        let doc: Value = serde_json::from_str(&json.lines[0]).unwrap();
        assert_eq!(doc["total"], Value::Null, "an unreadable ledger is null, never 0: {doc}");
        assert!(doc["unreadable"].as_str().unwrap_or("").starts_with("unreadable: "), "{doc}");
    }

    #[test]
    fn the_report_alias_answers_the_census_exactly_as_the_bare_verb() {
        let root = std::env::temp_dir().join(format!("g5f-friction-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        let bare = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        let alias = serve(&root, &settings_map(), &["report".into(), "--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        assert_eq!(alias.lines, bare.lines, "report is an alias for the bare verb");
        assert_eq!(alias.rc, bare.rc);
    }

    #[test]
    fn a_mismatched_row_prints_its_line_even_with_no_bypasses() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{"guard": "g", "refusals": 1, "whys": Value::Null, "seats": {"s": 1}, "checks": {"r": 1}}],
            "bypasses": {"total": 0, "mismatched": 1, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        assert!(
            lines.iter().any(|l| l.contains("1 row with skip provenance and no bypass: reason")),
            "{lines:#?}"
        );
    }

    #[test]
    fn friction_verbs_stream_ledger_over_64_mib() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let root = std::env::temp_dir().join(format!("g5f-friction-over64m-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let path = root.join(".state/friction.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        f.set_len(64 << 20).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let refusal = json!({"id": "r1", "ts": "2026-12-05T18:00:00Z", "guard": "g", "seat": "s", "reason": "PreToolUse:Bash:r"});
        let brk = json!({"id": "b1", "kind": "break", "ref": "ep1", "ts": "2026-12-05T18:00:00Z"});
        writeln!(f, "\n{refusal}").unwrap();
        writeln!(f, "{brk}").unwrap();
        drop(f);
        let now = 1_796_504_400.0;
        let census = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], now).unwrap();
        let breaks = serve(&root, &settings_map(), &["breaks".into(), "--weeks".into(), "1".into(), "--json".into()], now).unwrap();
        let cost = serve(&root, &settings_map(), &["cost".into(), "--days".into(), "1".into(), "--json".into()], now).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(census.rc, 0, "{census:?}");
        let cdoc: Value = serde_json::from_str(&census.lines[0]).unwrap();
        assert_eq!(cdoc["total"], json!(1), "{cdoc}");
        assert_eq!(breaks.rc, 0, "{breaks:?}");
        let bdoc: Value = serde_json::from_str(&breaks.lines[0]).unwrap();
        assert_eq!(bdoc["unreadable"], Value::Null, "{bdoc}");
        assert_eq!(cost.rc, 0, "{cost:?}");
        let kdoc: Value = serde_json::from_str(&cost.lines[0]).unwrap();
        assert_eq!(kdoc["sources"]["refusals"]["status"], json!("observed"), "{kdoc}");
        assert_eq!(kdoc["rankings"]["refusals"][0]["observed_events"], json!(1), "{kdoc}");
    }

    #[test]
    fn friction_census_and_cost_warm_straddle_equals_cold_scan() {
        use std::io::Write as _;
        use std::time::Duration;

        let base = std::env::temp_dir().join(format!("t14093-friction-straddle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let rows: Vec<Value> = {
            let mut v = Vec::new();
            // Two days of refusals, one every 7 minutes, guards, seats, reasons and whys varying, plus invalid rows.
            for i in 0..420 {
                let at = 1_796_342_400 + i * 420;
                let ts = epoch_ts_f64(at as f64);
                let guard = ["argv-guard", "push-guard", "reach"][i as usize % 3];
                let seat = ["alpha", "beta"][i as usize % 2];
                v.push(json!({
                    "id": format!("r-{i}"),
                    "ts": ts,
                    "guard": guard,
                    "seat": seat,
                    "reason": format!("PreToolUse:Bash:rung{}", i % 4),
                    "why": format!("why {}", i % 5),
                }));
                if i % 50 == 0 {
                    v.push(json!({"id": format!("bad-{i}"), "ts": ts}));
                }
            }
            v
        };
        let write_ledger = |dir: &Path| {
            std::fs::create_dir_all(dir.join(".state")).unwrap();
            let mut f = std::fs::File::create(dir.join(".state/friction.jsonl")).unwrap();
            for row in &rows {
                serde_json::to_writer(&mut f, row).unwrap();
                writeln!(f).unwrap();
            }
        };
        let warm = base.join("warm");
        write_ledger(&warm);
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let map = settings_map();
        let census_args = vec!["--days".into(), "1".into(), "--json".into()];
        let cost_args = vec!["cost".into(), "--days".into(), "1".into(), "--json".into()];
        // Fill the warm cache with a full scan whose window holds every row.
        let _ = serve(&warm, &map, &["--days".to_owned(), "7".to_owned(), "--json".to_owned()], 1_796_600_000.0).unwrap();
        let _ = serve(&warm, &map, &["cost".to_owned(), "--days".to_owned(), "7".to_owned(), "--json".to_owned()], 1_796_600_000.0).unwrap();
        // Clocks mid-hour (both window ends split an hour that holds rows on each side) and on an hour edge.
        for (k, now) in [1_796_452_200.0, 1_796_454_000.0, 1_796_458_333.5, 1_796_400_000.0].into_iter().enumerate() {
            let cold = base.join(format!("cold-{k}"));
            write_ledger(&cold);
            for args in [&census_args, &cost_args] {
                let read = |dir: &Path| {
                    let ans = serve(dir, &map, args, now).unwrap();
                    let root = dir.display().to_string();
                    (ans.rc, ans.lines.iter().map(|l| l.replace(&root, "<root>")).collect::<Vec<_>>(), ans.notes)
                };
                let want = read(&cold);
                assert_eq!(read(&warm), want, "warm != cold at now={now} for {args:?}");
                assert_eq!(want.0, 0);
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn friction_census_breaks_and_cost_steady_state_rchar_bounded_and_invalidates() {
        use std::io::Write as _;
        use std::os::unix::fs::symlink;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("t14093-friction-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();

        let rotated = root.join(".state/friction.jsonl.2026-12-04");
        let active = root.join(".state/friction.jsonl");

        // Build ~2 MiB across a rotated day and the active ledger, dominated by rewrite rows like production.
        let write_row = |f: &mut std::fs::File, row: &Value| {
            serde_json::to_writer(&mut *f, row).unwrap();
            writeln!(f).unwrap();
        };
        {
            let mut f = std::fs::File::create(&rotated).unwrap();
            let pad = "p".repeat(180);
            for i in 0..7_000 {
                let sec = i % 60;
                let min = (i / 60) % 60;
                let hr = (i / 3600) % 24;
                write_row(&mut f, &json!({
                    "id": format!("rw-{i}"),
                    "kind": "rewrite",
                    "ts": format!("2026-12-04T{hr:02}:{min:02}:{sec:02}Z"),
                    "guard": "argv-guard",
                    "seat": "alpha",
                    "pad": pad,
                }));
            }
            write_row(&mut f, &json!({
                "id": "ref-rot-1",
                "ts": "2026-12-04T12:00:00Z",
                "guard": "argv-guard",
                "seat": "alpha",
                "reason": "PreToolUse:Bash:rung1",
                "why": "rotated refusal",
            }));
            write_row(&mut f, &json!({
                "id": "brk-1",
                "kind": "break",
                "ref": "ep-1",
                "ts": "2026-12-04T13:00:00Z",
            }));
            write_row(&mut f, &json!({
                "id": "not-1",
                "kind": "notice",
                "ref": "ep-1",
                "ts": "2026-12-04T13:30:00Z",
            }));
        }
        {
            let mut f = std::fs::File::create(&active).unwrap();
            let pad = "q".repeat(180);
            for i in 0..3_000 {
                let sec = i % 60;
                let min = (i / 60) % 60;
                write_row(&mut f, &json!({
                    "id": format!("rwa-{i}"),
                    "kind": "rewrite",
                    "ts": format!("2026-12-05T10:{min:02}:{sec:02}Z"),
                    "guard": "argv-guard",
                    "seat": "beta",
                    "pad": pad,
                }));
            }
            write_row(&mut f, &json!({
                "id": "ref-act-1",
                "ts": "2026-12-05T17:00:00Z",
                "guard": "push-guard",
                "seat": "beta",
                "reason": "PreToolUse:Bash:rung2",
                "why": "active refusal",
            }));
            write_row(&mut f, &json!({
                "id": "fix-1",
                "kind": "fix",
                "ref": "ep-1",
                "ts": "2026-12-05T14:00:00Z",
            }));
        }

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let now = 1_796_504_400.0;
        let map = settings_map();
        let census_args = vec!["--days".into(), "7".into(), "--json".into()];
        let breaks_args = vec!["breaks".into(), "--weeks".into(), "2".into(), "--json".into()];
        let cost_args = vec!["cost".into(), "--days".into(), "7".into(), "--json".into()];

        let cold_census = serve(&root, &map, &census_args, now).unwrap();
        let cold_breaks = serve(&root, &map, &breaks_args, now).unwrap();
        let cold_cost = serve(&root, &map, &cost_args, now).unwrap();
        assert_eq!(cold_census.rc, 0);
        assert_eq!(cold_breaks.rc, 0);
        assert_eq!(cold_cost.rc, 0);

        // Repeat calls on unchanged files must read bounded steady-state bytes (well below 1 MiB across 15 calls).
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            assert_eq!(serve(&root, &map, &census_args, now).unwrap(), cold_census);
            assert_eq!(serve(&root, &map, &breaks_args, now).unwrap(), cold_breaks);
            assert_eq!(serve(&root, &map, &cost_args, now).unwrap(), cold_cost);
        }
        if let Some(warm_rchar) = fleetd_infra::proc::thread_read_delta(mark) {
            assert!(
                warm_rchar < 65_536,
                "15 warm friction calls must stay < 64 KiB rchar, read {warm_rchar} B"
            );
        }

        // Appending new rows immediately invalidates cache for all three verbs.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&active).unwrap();
            write_row(&mut f, &json!({
                "id": "ref-act-2",
                "ts": "2026-12-05T18:00:00Z",
                "guard": "push-guard",
                "seat": "beta",
                "reason": "PreToolUse:Bash:rung2",
                "why": "fresh refusal",
            }));
            write_row(&mut f, &json!({
                "id": "brk-2",
                "kind": "break",
                "ref": "ep-2",
                "ts": "2026-12-05T18:05:00Z",
            }));
        }
        let upd_census: Value =
            serde_json::from_str(&serve(&root, &map, &census_args, now).unwrap().lines[0]).unwrap();
        assert_eq!(upd_census["total"], json!(3), "appended refusal must invalidate census cache");
        let upd_cost: Value =
            serde_json::from_str(&serve(&root, &map, &cost_args, now).unwrap().lines[0]).unwrap();
        assert_eq!(
            upd_cost["rankings"]["refusals"][0]["observed_events"],
            json!(2),
            "appended refusal must invalidate cost cache"
        );
        let upd_breaks: Value =
            serde_json::from_str(&serve(&root, &map, &breaks_args, now).unwrap().lines[0]).unwrap();
        let total_breaks: i64 = upd_breaks["by_week"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["breaks"].as_i64())
            .sum();
        assert_eq!(total_breaks, 2, "appended break must invalidate breaks cache");

        // Fail closed: replacing a cached generation with a symlink must answer UNREADABLE (rc 1), never stale cache.
        let decoy = root.join(".state/decoy.jsonl");
        std::fs::write(&decoy, "{}\n").unwrap();
        std::fs::remove_file(&rotated).unwrap();
        symlink(&decoy, &rotated).unwrap();
        assert_eq!(serve(&root, &map, &census_args, now).unwrap().rc, 1);
        assert_eq!(serve(&root, &map, &breaks_args, now).unwrap().rc, 1);
        assert_eq!(serve(&root, &map, &cost_args, now).unwrap().rc, 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    fn setup_large_friction_fixture(tag: &str, with_break: bool) -> (std::path::PathBuf, std::path::PathBuf, u64) {
        let root = std::env::temp_dir().join(format!("g5-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let active = state.join("friction.jsonl");
        let pad = "p".repeat(1450);
        {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&active).unwrap();
            for i in 0..2000 {
                let row = json!({
                    "id": format!("rw-{i}"),
                    "kind": "rewrite",
                    "ts": format!("2026-12-05T10:{:02}:{:02}Z", (i / 60) % 60, i % 60),
                    "guard": "argv-guard",
                    "seat": "alpha",
                    "pad": pad,
                });
                writeln!(f, "{row}").unwrap();
            }
            writeln!(f, "{}", json!({"id":"ref-0","ts":"2026-12-05T17:00:00Z","guard":"push-guard","seat":"alpha","reason":"PreToolUse:Bash:rung2","why":"init"})).unwrap();
            if with_break {
                writeln!(f, "{}", json!({"id":"brk-0","kind":"break","ref":"ep-0","ts":"2026-12-05T17:01:00Z"})).unwrap();
            }
        }
        let len = std::fs::metadata(&active).unwrap().len();
        assert!(len > 2_500_000, "fixture must exceed 2.5 MiB (got {len})");
        (root, active, len)
    }

    #[cfg(target_os = "linux")]
    fn append_refusal_row(path: &Path, id: &str, ts: &str, why: &str, brk: Option<(&str, &str)>) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(f, "{}", json!({"id": id, "ts": ts, "guard": "push-guard", "seat": "alpha", "reason": "PreToolUse:Bash:rung2", "why": why})).unwrap();
        if let Some((bid, bts)) = brk {
            writeln!(f, "{}", json!({"id": bid, "kind": "break", "ref": format!("ep-{bid}"), "ts": bts})).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    fn reset_refusal_file(path: &Path, id: &str) {
        std::fs::write(
            path,
            format!("{}\n", json!({"id": id, "ts": "2026-12-05T19:00:00Z", "guard": "push-guard", "seat": "alpha", "reason": "PreToolUse:Bash:rung2", "why": "reset"})),
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn active_growing_friction_ledger_scans_incrementally_across_appends() {
        let (root, active, file_len) = setup_large_friction_fixture("friction-inc-active", true);

        let now = 1_796_504_400.0;
        let map = settings_map();
        let run = |args: &[&str]| -> Value {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let ans = serve(&root, &map, &owned, now).unwrap();
            assert_eq!(ans.rc, 0, "{:?}: {:?}", args, ans.lines);
            serde_json::from_str(&ans.lines[0]).unwrap()
        };

        // Cold population (unsettled active file).
        assert_eq!(run(&["--days", "7", "--json"])["total"], json!(1));
        let _ = run(&["breaks", "--weeks", "2", "--json"]);
        let _ = run(&["cost", "--days", "7", "--json"]);

        // Two rounds of appends + reads across all 3 verbs (6 calls total) without settling.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for round in 1..=2 {
            let r_ts = format!("2026-12-05T18:0{round}:00Z");
            let b_id = format!("brk-{round}");
            let b_ts = format!("2026-12-05T18:1{round}:00Z");
            append_refusal_row(&active, &format!("ref-{round}"), &r_ts, &format!("app-{round}"), Some((&b_id, &b_ts)));
            assert_eq!(run(&["--days", "7", "--json"])["total"], json!(1 + round), "round {round} census");
            let b = run(&["breaks", "--weeks", "2", "--json"]);
            let breaks: i64 = b["by_week"].as_array().unwrap().iter().filter_map(|w| w["breaks"].as_i64()).sum();
            assert_eq!(breaks, 1 + round, "round {round} breaks");
            assert_eq!(
                run(&["cost", "--days", "7", "--json"])["rankings"]["refusals"][0]["observed_events"],
                json!(1 + round),
                "round {round} cost"
            );
        }
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            inc_rchar < 256 * 1024,
            "6 incremental friction calls over growing {file_len}-byte active ledger read {inc_rchar} B (must be < 256 KiB)"
        );

        reset_refusal_file(&active, "ref-reset");
        assert_eq!(run(&["--days", "7", "--json"])["total"], json!(1), "truncation must reset census cache");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn autopilot_scans_growing_friction_ledger_incrementally() {
        let (root, active, len) = setup_large_friction_fixture("friction-ap-inc", false);
        let state = root.join(".state");
        let now = 1_796_504_400.0;
        let map = settings_map();
        let ask = || -> Value {
            let args: Vec<String> = ["autopilot", "--dry-run", "--json"].iter().map(|s| (*s).to_owned()).collect();
            let ans = serve(&root, &map, &args, now).unwrap();
            assert_eq!(ans.rc, 0, "{:?}", ans.lines);
            serde_json::from_str(&ans.lines[0]).unwrap()
        };

        assert_eq!(ask()["causes"][0]["hits"], json!(1));

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for step in 1..=3 {
            append_refusal_row(&active, &format!("ap-{step}"), &format!("2026-12-05T18:0{step}:00Z"), &format!("step-{step}"), None);
            let rep = ask();
            assert_eq!(rep["causes"][0]["hits"], json!(1 + step), "step {step}: {rep}");
        }
        let read_b = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            read_b < 256 * 1024,
            "3 incremental autopilot passes over {len}-byte ledger read {read_b} B (must be < 256 KiB)"
        );

        reset_refusal_file(&active, "ap-reset");
        assert_eq!(ask()["causes"][0]["hits"], json!(1));

        let decoy = state.join("decoy.jsonl");
        std::fs::write(&decoy, "").unwrap();
        std::fs::remove_file(&active).unwrap();
        std::os::unix::fs::symlink(&decoy, &active).unwrap();
        assert!(ask()["unreadable"].is_string(), "symlink must fail closed");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: false-green: without on-disk checkpoints, a fleetd restart re-scans 1+ GB of friction logs.
    #[cfg(target_os = "linux")]
    #[test]
    fn friction_caches_persist_checkpoints_across_cold_restart() {
        let (root, active, len) = setup_large_friction_fixture("friction-ckpt-restart", false);
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let (now, map) = (1_796_504_400.0, settings_map());
        let verbs: Vec<Vec<String>> = [
            &["--days", "7", "--json"][..],
            &["breaks", "--weeks", "2", "--json"][..],
            &["cost", "--days", "7", "--json"][..],
            &["autopilot", "--dry-run", "--json"][..],
        ].iter().map(|v| v.iter().map(|s| (*s).to_owned()).collect()).collect();
        let clear_all = || {
            census_cache().lock().unwrap().clear();
            breaks_cache().lock().unwrap().clear();
            cost_cache().lock().unwrap().clear();
            autopilot::clear_cache();
        };

        let cold: Vec<_> = verbs.iter().map(|a| serve(&root, &map, a, now).unwrap()).collect();
        assert!(cold.iter().all(|a| a.rc == 0));

        clear_all();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for (a, want) in verbs.iter().zip(&cold) {
            assert_eq!(&serve(&root, &map, a, now).unwrap(), want);
        }
        let restart_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(restart_read < 256 * 1024, "restart across 4 friction verbs over {len} B read {restart_read} B");

        append_refusal_row(&active, "ckpt-inc-1", "2026-12-05T18:10:00Z", "inc-1", None);
        clear_all();
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let after: Vec<Value> = verbs.iter().map(|a| serde_json::from_str(&serve(&root, &map, a, now).unwrap().lines[0]).unwrap()).collect();
        let inc_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(after[0]["total"], json!(2));
        assert_eq!(after[2]["rankings"]["refusals"][0]["observed_events"], json!(2));
        assert_eq!(after[3]["causes"][0]["hits"], json!(2));
        assert!(inc_read < 256 * 1024, "post-restart append resume over {len} B read {inc_read} B");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: refusal: historical release probe rows in friction.jsonl inflate refusal census, cost, and autopilot counts.
    #[test]
    fn historical_synthetic_probe_rows_are_ignored_by_census_cost_autopilot_and_agg() {
        use std::io::Write as _;
        let root = std::env::temp_dir().join(format!("g5f-friction-probe-filter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let ledger = root.join(".state/friction.jsonl");

        let probe_exact = json!({
            "id": "p1",
            "ts": "2026-12-05T18:00:00Z",
            "guard": "argv-guard",
            "seat": "hook-decision-probe",
            "session": "hook-decision-probe",
            "reason": "PreToolUse:Bash:hub-cost",
            "facts": {"tool_use_id": "toolu_probe_deny", "shape": "find:path.flag.arg"},
        });
        let probe_tool_id = json!({
            "id": "p2",
            "ts": "2026-12-05T18:01:00Z",
            "guard": "argv-guard",
            "seat": "custom-seat",
            "session": "custom-session",
            "reason": "PreToolUse:Bash:hub-cost",
            "facts": {"tool_use_id": "toolu_probe_extra", "shape": "find:path"},
        });
        let probe_session = json!({
            "id": "p3",
            "ts": "2026-12-05T18:02:00Z",
            "guard": "push-guard",
            "seat": "custom-seat",
            "session": "hook-decision-probe",
            "reason": "PreToolUse:Bash:hub-cost",
            "facts": {"tool_use_id": "toolu_other"},
        });
        let real_argv = json!({
            "id": "r1",
            "ts": "2026-12-05T18:03:00Z",
            "guard": "argv-guard",
            "seat": "fleet-demodc",
            "session": "real-session",
            "reason": "PreToolUse:Bash:hub-cost",
            "facts": {"tool_use_id": "toolu_real_1", "shape": "git:arg"},
        });
        let real_push = json!({
            "id": "r2",
            "ts": "2026-12-05T18:04:00Z",
            "guard": "push-guard",
            "seat": "fleet-demodc",
            "session": "real-session",
            "reason": "PreToolUse:Bash:push",
            "facts": {"tool_use_id": "toolu_real_2"},
        });
        {
            let mut f = std::fs::File::create(&ledger).unwrap();
            for row in [&probe_exact, &probe_tool_id, &probe_session, &real_argv, &real_push] {
                writeln!(f, "{row}").unwrap();
            }
        }

        let now = 1_796_504_400.0;
        let map = settings_map();

        let census_ans = serve(&root, &map, &["--days".into(), "1".into(), "--json".into()], now).unwrap();
        assert_eq!(census_ans.rc, 0);
        let cdoc: Value = serde_json::from_str(&census_ans.lines[0]).unwrap();
        assert_eq!(cdoc["total"], json!(2), "only the 2 real refusals should count: {cdoc}");
        assert_eq!(cdoc["command_shapes"], json!({"git:arg": 1}), "probe shapes must be excluded: {cdoc}");

        let cost_ans = serve(&root, &map, &["cost".into(), "--days".into(), "1".into(), "--json".into()], now).unwrap();
        assert_eq!(cost_ans.rc, 0);
        let kdoc: Value = serde_json::from_str(&cost_ans.lines[0]).unwrap();
        let total_cost_events: i64 = kdoc["rankings"]["refusals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["observed_events"].as_i64())
            .sum();
        assert_eq!(total_cost_events, 2, "cost must exclude probe rows: {kdoc}");

        let ap_ans = serve(&root, &map, &["autopilot".into(), "--dry-run".into(), "--json".into()], now).unwrap();
        assert_eq!(ap_ans.rc, 0);
        let adoc: Value = serde_json::from_str(&ap_ans.lines[0]).unwrap();
        let ap_hits: i64 = adoc["causes"].as_array().unwrap().iter().filter_map(|c| c["hits"].as_i64()).sum();
        assert_eq!(ap_hits, 1, "autopilot must exclude probe push-guard row: {adoc}");

        // Direct CensusAgg::record_row guard against synthetic probe rows.
        let mut agg = CensusAgg::default();
        agg.record_row(&probe_exact, now, "argv-guard", "bypass:");
        agg.record_row(&probe_tool_id, now, "argv-guard", "bypass:");
        assert_eq!(agg.total, 0, "CensusAgg::record_row must ignore synthetic probes");

        let _ = std::fs::remove_dir_all(&root);
    }
}
