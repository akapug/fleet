
mod autopilot;
pub(crate) mod dial;
mod outcome;

use fleetd_infra::filecache::{AppendProbe, FileStamp, ProbeMatch};
pub use autopilot::{FrictionSeams, NativeTaskOp, RoomPoster};
pub use dial::read_dial;

/// Minimum wait before the first resident autopilot pass after startup, so rapid restarts never
/// starve the loop while startup itself never blocks on a ledger scan.
const FIRST_FLOOR_S: f64 = 30.0;
/// Default interval between resident friction autopilot passes (`frictionpilot.pass_every_s`).
pub const DEFAULT_PASS_EVERY_S: f64 = 900.0;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Maximum cached generation entries per friction verb cache.
const FRICTION_CACHE_MAX: usize = 64;
/// Only persist on-disk checkpoints for friction files at least this large (avoids tiny test churn).
const FRICTION_CKPT_MIN_BYTES: u64 = 64 << 10;
const FRICTION_CKPT_STAMP: &str = "fleetd-hooks/friction-fold/v3";
pub(super) const FRICTION_FOLD_VERSION: u8 = 4;
pub(crate) const FRICTION_TAIL_MAX_BYTES: usize = 8 << 20;
const INDEX_CKPT_WRITE_EVERY_S: f64 = 300.0;

/// Record a stop-reply refusal (`holds`) or outcome (`acted` = right, `dismissed` = wrong) under its trigger id.
fn record_stop_reply_trigger(
    triggers: &mut BTreeMap<String, [i64; 3]>,
    row: &Value,
    guard: &str,
    refusal_rung: Option<&str>,
) {
    if guard != "stop-guard" {
        return;
    }
    let cell_trigger = row
        .pointer("/facts/cell")
        .and_then(Value::as_str)
        .and_then(|c| c.strip_prefix("stop-reply:"))
        .filter(|s| !s.is_empty());
    if refusal_rung == Some("stop-reply") {
        let trig = cell_trigger.unwrap_or("(unattributed)");
        triggers.entry(trig.to_owned()).or_default()[0] += 1;
        return;
    }
    if refusal_rung.is_none() && row.get("kind").and_then(Value::as_str) == Some("outcome") {
        let Some(trig) = cell_trigger else { return };
        match row.pointer("/facts/outcome").and_then(Value::as_str) {
            Some("acted") => triggers.entry(trig.to_owned()).or_default()[1] += 1,
            Some("dismissed") => triggers.entry(trig.to_owned()).or_default()[2] += 1,
            _ => {}
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct CensusAgg {
    total: i64,
    passes: [i64; 3],
    guards: BTreeMap<String, BTreeMap<String, i64>>,
    per_rung: BTreeMap<String, BTreeMap<String, BTreeMap<String, i64>>>,
    shapes: BTreeMap<String, i64>,
    shapes_by_rung: BTreeMap<String, BTreeMap<String, i64>>,
    per_check: BTreeMap<String, BTreeMap<String, i64>>,
    #[serde(default)]
    stop_reply_triggers: BTreeMap<String, [i64; 3]>,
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
                record_stop_reply_trigger(&mut self.stop_reply_triggers, row, guard, Some(rung.as_str()));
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
            None => record_stop_reply_trigger(&mut self.stop_reply_triggers, row, guard, None),
            _ => {}
        }
    }

    fn merge(&mut self, other: &CensusAgg) {
        self.total += other.total;
        for (dst, src) in self.passes.iter_mut().zip(other.passes) {
            *dst += src;
        }
        let add1 = |dst: &mut BTreeMap<String, i64>, src: &BTreeMap<String, i64>| {
            for (k, &n) in src { *dst.entry(k.clone()).or_default() += n; }
        };
        let add2 = |dst: &mut BTreeMap<String, BTreeMap<String, i64>>, src: &BTreeMap<String, BTreeMap<String, i64>>| {
            for (k, inner) in src { add1(dst.entry(k.clone()).or_default(), inner); }
        };
        add2(&mut self.guards, &other.guards);
        for (g, seats) in &other.per_rung { add2(self.per_rung.entry(g.clone()).or_default(), seats); }
        add1(&mut self.shapes, &other.shapes);
        add2(&mut self.shapes_by_rung, &other.shapes_by_rung);
        add2(&mut self.per_check, &other.per_check);
        for (trig, counts) in &other.stop_reply_triggers {
            let dst = self.stop_reply_triggers.entry(trig.clone()).or_default();
            for (d, s) in dst.iter_mut().zip(counts) { *d += *s; }
        }
        add2(&mut self.by_guard, &other.by_guard);
        add1(&mut self.by_env, &other.by_env);
        self.bypass_total += other.bypass_total;
        self.mismatched += other.mismatched;
        add2(&mut self.by_gate, &other.by_gate);
        add1(&mut self.by_declared, &other.by_declared);
        self.declared_total += other.declared_total;
        for (g, whys) in &other.whys {
            let dst = self.whys.entry(g.clone()).or_default();
            for (raw, &at) in whys {
                dst.entry(raw.clone()).and_modify(|prev| *prev = prev.max(at)).or_insert(at);
            }
        }
    }

    fn approx_bytes(&self) -> usize {
        let map2 = |m: &BTreeMap<String, BTreeMap<String, i64>>| -> usize {
            m.iter()
                .map(|(k, v)| k.len() + 48 + v.keys().map(|k2| k2.len() + 40).sum::<usize>())
                .sum()
        };
        let map1 = |m: &BTreeMap<String, i64>| -> usize { m.keys().map(|k| k.len() + 40).sum() };
        let trig_b: usize = self.stop_reply_triggers.keys().map(|k| k.len() + 56).sum();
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
            + trig_b
            + map2(&self.by_guard)
            + map1(&self.by_env)
            + map2(&self.by_gate)
            + map1(&self.by_declared)
            + whys_b
    }
}

type FileCursor = AppendProbe;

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
    let cur = fleetd_infra::checkpoint::Cursor {
        path: path.to_string_lossy().into_owned(),
        identity: cursor.stamp.identity(),
        offset: cursor.read_to,
        sha256: None,
    };
    let _ = fleetd_infra::checkpoint::save(&dst, FRICTION_CKPT_STAMP, &[cur], &payload);
}

fn open_regular_stamped(path: &Path) -> std::io::Result<Option<(std::fs::File, FileStamp)>> {
    Ok(fleetd_infra::fs::open_regular(path)?.map(|(file, meta)| (file, FileStamp::from_meta(&meta))))
}

type CkptCadenceMap = Mutex<HashMap<PathBuf, (f64, u64)>>;

fn save_ckpt_due(cadence: Option<&CkptCadenceMap>, path: &Path, read_to: u64, every_s: f64) -> bool {
    let Some(map) = cadence else { return true };
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    let Ok(mut held) = map.lock() else { return false };
    if let Some(&(at, prev_off)) = held.get(path) {
        if prev_off == read_to || now - at < every_s {
            return false;
        }
    }
    held.insert(path.to_path_buf(), (now, read_to));
    true
}

/// Shared settled-cache + checkpoint + incremental-append driver for friction generation folds.
#[allow(clippy::too_many_arguments)]
fn fold_generation_cached<T>(
    cache: &Mutex<Vec<Arc<T>>>,
    path: &Path,
    kind: &str,
    save_cadence: Option<(&CkptCadenceMap, f64)>,
    same_key: impl Fn(&T) -> bool,
    same_pair: impl Fn(&T, &T) -> bool,
    load_filter: impl Fn(&mut T) -> bool,
    cursor_of: impl Fn(&T) -> &AppendProbe,
    cursor_mut: impl Fn(&mut T) -> &mut AppendProbe,
    fresh: impl Fn() -> T,
    mut try_fast_hit: impl FnMut(&T, Option<&mut std::fs::File>) -> std::io::Result<bool>,
    scan_lines: impl FnOnce(&mut std::fs::File, u64, &mut T) -> std::io::Result<()>,
) -> std::io::Result<Option<Arc<T>>>
where
    T: Clone + Serialize + serde::de::DeserializeOwned,
{
    let (pre_stamp, pre_settled) = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
            (Some(stamp), settled)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut held) = cache.lock() { held.retain(|e| !same_key(e)); }
            return Ok(None);
        }
        _ => (None, false),
    };
    let mut from_ckpt = false;
    let existing = cache
        .lock()
        .ok()
        .and_then(|mut held| {
            let pos = held.iter().position(|e| same_key(e))?;
            fleetd_infra::filecache::touch(&mut held, pos);
            Some(Arc::clone(held.last()?))
        })
        .or_else(|| {
            let mut loaded: T = load_ckpt(path, kind)?;
            if !load_filter(&mut loaded) {
                return None;
            }
            from_ckpt = true;
            Some(Arc::new(loaded))
        });
    let promote = |cached: &Arc<T>| {
        if from_ckpt {
            if let Ok(mut held) = cache.lock() {
                fleetd_infra::filecache::hold_newest(&mut held, FRICTION_CACHE_MAX, Arc::clone(cached), |a, b| same_pair(a, b));
            }
        }
    };
    if let (Some(stamp), true, Some(cached)) = (pre_stamp, pre_settled, existing.as_ref()) {
        if cursor_of(cached).stamp == stamp && try_fast_hit(cached, None)? {
            promote(cached);
            return Ok(Some(Arc::clone(cached)));
        }
    }
    let Some((mut file, post_stamp)) = open_regular_stamped(path)? else {
        if let Ok(mut held) = cache.lock() { held.retain(|e| !same_key(e)); }
        return Ok(None);
    };
    let (mut entry, start_off) = match existing.as_ref() {
        Some(cached) => match cursor_of(cached).match_file(&mut file, post_stamp) {
            ProbeMatch::Unchanged => {
                let _ = try_fast_hit(cached, Some(&mut file))?;
                promote(cached);
                return Ok(Some(Arc::clone(cached)));
            }
            ProbeMatch::Append => ((**cached).clone(), cursor_of(cached).read_to),
            ProbeMatch::Reset => (fresh(), 0),
        },
        None => (fresh(), 0),
    };
    file.seek(SeekFrom::Start(start_off))?;
    scan_lines(&mut file, start_off, &mut entry)?;
    let read_to = cursor_of(&entry).read_to;
    *cursor_mut(&mut entry) = AppendProbe::capture(&mut file, post_stamp, read_to)?;
    let _ = try_fast_hit(&entry, Some(&mut file))?;
    if post_stamp.len >= fleetd_infra::fs::COLD_FADVISE_BYTES && read_to > start_off {
        if start_off == 0 {
            fleetd_infra::fs::fadvise_dontneed(&file);
        } else {
            fleetd_infra::fs::fadvise_dontneed_range(&file, start_off, read_to - start_off);
        }
    }
    let (cad_map, cad_s) = save_cadence.map_or((None, 0.0), |(m, s)| (Some(m), s));
    if read_to >= FRICTION_CKPT_MIN_BYTES && save_ckpt_due(cad_map, path, read_to, cad_s) {
        save_ckpt(path, kind, cursor_of(&entry), &entry);
    }
    let arc = Arc::new(entry);
    if let Ok(mut held) = cache.lock() {
        fleetd_infra::filecache::hold_newest(&mut held, FRICTION_CACHE_MAX, Arc::clone(&arc), |a, b| same_pair(a, b));
    }
    Ok(Some(arc))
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

#[derive(Clone, Default, Serialize, Deserialize)]
struct CachedIndexFile {
    path: PathBuf,
    cursor: FileCursor,
    /// Guard -> reason -> unix-second timestamps of every row carrying guard, reason, and ts.
    entries: BTreeMap<String, BTreeMap<String, Vec<i64>>>,
    /// Seat -> guard -> reason -> timestamps of refusal rows (excluding NON_REFUSAL_KINDS).
    refusals: BTreeMap<String, BTreeMap<String, BTreeMap<String, Vec<i64>>>>,
}

impl CachedIndexFile {
    fn approx_bytes(&self) -> usize {
        let map_b = |m: &BTreeMap<String, BTreeMap<String, Vec<i64>>>| -> usize {
            m.iter().map(|(g, rs)| {
                g.len() + 48 + rs.iter().map(|(r, ats)| {
                    std::mem::size_of::<(String, Vec<i64>)>() + 24 + r.len() + ats.capacity() * std::mem::size_of::<i64>()
                }).sum::<usize>()
            }).sum()
        };
        self.path.as_os_str().len()
            + map_b(&self.entries)
            + self.refusals.iter().map(|(s, m)| s.len() + 48 + map_b(m)).sum::<usize>()
    }
}

static CENSUS_FILE_CACHE: OnceLock<Mutex<Vec<Arc<CachedCensusFile>>>> = OnceLock::new();
static BREAKS_FILE_CACHE: OnceLock<Mutex<Vec<Arc<CachedBreaksFile>>>> = OnceLock::new();
static COST_FILE_CACHE: OnceLock<Mutex<Vec<Arc<CachedCostFile>>>> = OnceLock::new();
static INDEX_FILE_CACHE: OnceLock<Mutex<Vec<Arc<CachedIndexFile>>>> = OnceLock::new();
static INDEX_CKPT_CADENCE: OnceLock<CkptCadenceMap> = OnceLock::new();

fn census_cache() -> &'static Mutex<Vec<Arc<CachedCensusFile>>> {
    CENSUS_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn breaks_cache() -> &'static Mutex<Vec<Arc<CachedBreaksFile>>> {
    BREAKS_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn cost_cache() -> &'static Mutex<Vec<Arc<CachedCostFile>>> {
    COST_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn index_cache() -> &'static Mutex<Vec<Arc<CachedIndexFile>>> {
    INDEX_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn index_ckpt_cadence() -> &'static CkptCadenceMap {
    INDEX_CKPT_CADENCE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_index_file(path: &Path, max_bytes: usize) -> Result<Option<Arc<CachedIndexFile>>, String> {
    load_index_file_into(index_cache(), path, max_bytes)
}

fn load_index_file_into(cache: &Mutex<Vec<Arc<CachedIndexFile>>>, path: &Path, max_bytes: usize) -> Result<Option<Arc<CachedIndexFile>>, String> {
    let loaded = fold_generation_cached(
        cache,
        path,
        "index",
        Some((index_ckpt_cadence(), INDEX_CKPT_WRITE_EVERY_S)),
        |e| e.path == path,
        |a, b| a.path == b.path,
        |loaded| { loaded.path = path.to_path_buf(); true },
        |e| &e.cursor,
        |e| &mut e.cursor,
        || CachedIndexFile { path: path.to_path_buf(), ..CachedIndexFile::default() },
        |_, _| Ok(true),
        |file, start_off, entry| {
            fleetd_infra::lines::Lines::new(&*file, start_off).for_each(|line| {
                if !line.terminated { return; }
                entry.cursor.read_to = line.at.saturating_add(line.len);
                if line.over_long { return; }
                let raw = line.bytes().strip_suffix(b"\r").unwrap_or(line.bytes());
                let Ok(row) = fleetd_infra::json::decode::<Value>(raw) else { return };
                let (Some(g), Some(r)) = (row.get("guard").and_then(Value::as_str), row.get("reason").and_then(Value::as_str)) else { return };
                let Some(at) = row.get("ts").and_then(Value::as_str).and_then(fleetd_infra::time::strict_ts_epoch).map(|e| e as i64) else { return };
                entry.entries.entry(g.to_owned()).or_default().entry(r.to_owned()).or_default().push(at);
                let counted = row.get("kind").and_then(Value::as_str).is_none_or(|k| !NON_REFUSAL_KINDS.contains(&k));
                if let Some(seat) = row.get("seat").and_then(Value::as_str).filter(|_| counted) {
                    entry.refusals.entry(seat.to_owned()).or_default().entry(g.to_owned()).or_default().entry(r.to_owned()).or_default().push(at);
                }
            }).map(|_| ())
        },
    ).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Ok(mut held) = cache.lock() {
        let mut total: usize = held.iter().map(|e| e.approx_bytes()).sum();
        while total > max_bytes && !held.is_empty() {
            let evicted = held.remove(0);
            total = total.saturating_sub(evicted.approx_bytes());
        }
    }
    Ok(loaded)
}

fn in_window(ats: &[i64], since: f64, now: f64) -> i64 {
    ats.iter().filter(|&&at| since <= at as f64 && at as f64 <= now).count() as i64
}

fn index_generations(global_dir: &Path, since: f64, now: f64, retain_days: i64) -> Vec<PathBuf> {
    let base = global_dir.join(".state").join("friction.jsonl");
    let days = ((now - since).max(0.0) / 86_400.0).ceil() as i64;
    read_generations(&base, days, now, retain_days)
}

pub(crate) fn count_friction_passes(global_dir: &Path, guard: &str, reason: &str, window_s: i64, now: f64, retain_days: i64, max_bytes: usize) -> Result<i64, String> {
    let since = now - window_s.max(0) as f64;
    let mut total = 0;
    for path in index_generations(global_dir, since, now, retain_days) {
        if let Some(entry) = load_index_file(&path, max_bytes)? {
            total += entry.entries.get(guard).and_then(|m| m.get(reason)).map_or(0, |ats| in_window(ats, since, now));
        }
    }
    Ok(total)
}

/// The refusals `seat` met in `since..=now`, by guard and then by check (the reason's last part). A skipped rung (`prefix`) is no refusal.
pub(crate) fn refusals_by_guard(global_dir: &Path, seat: &str, prefix: &str, since: f64, now: f64, retain_days: i64, max_bytes: usize) -> Result<BTreeMap<String, BTreeMap<String, i64>>, String> {
    let mut out: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    for path in index_generations(global_dir, since, now, retain_days) {
        let Some(entry) = load_index_file(&path, max_bytes)? else { continue };
        let Some(guards) = entry.refusals.get(seat) else { continue };
        for (guard, reasons) in guards {
            for (reason, ats) in reasons.iter().filter(|(r, _)| prefix.is_empty() || !r.starts_with(prefix)) {
                let n = in_window(ats, since, now);
                if n > 0 {
                    let check = canonical_stop_rung(guard, reason.rsplit(':').next().unwrap_or_default()).to_owned();
                    *out.entry(guard.clone()).or_default().entry(check).or_default() += n;
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) fn index_ckpt_path(path: &Path) -> Option<PathBuf> {
    ckpt_path(path, "index")
}

#[cfg(test)]
pub(crate) fn evict_index_paths(paths: &[&Path]) {
    if let Ok(mut held) = index_cache().lock() {
        held.retain(|e| !paths.iter().any(|p| e.path == *p));
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestIndexCache(Mutex<Vec<Arc<CachedIndexFile>>>);

#[cfg(test)]
impl TestIndexCache {
    pub(crate) fn count(&self, path: &Path, guard: &str, reason: &str, since: f64, now: f64, max_bytes: usize) -> Result<i64, String> {
        Ok(load_index_file_into(&self.0, path, max_bytes)?.and_then(|e| e.entries.get(guard)?.get(reason).map(|ats| in_window(ats, since, now))).unwrap_or(0))
    }
    pub(crate) fn bytes(&self) -> usize {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|e| e.approx_bytes()).sum()
    }
    pub(crate) fn paths(&self) -> Vec<PathBuf> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|e| e.path.clone()).collect()
    }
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
        fleetd_infra::heap::Reading::new("hooks.friction.index_cache", "INDEX_FILE_CACHE", "capped")
            .bound(FRICTION_CACHE_MAX)
            .read(index_cache(), |r, held| {
                let bytes: u64 = held.iter().map(|e| e.approx_bytes() as u64).sum();
                r.entries(held.len()).bytes(bytes)
            }),
        autopilot::heap_reading(),
    ]
}

fn hour_bucket(at: f64) -> i64 {
    (at.floor() as i64).div_euclid(3_600)
}

fn for_each_straddling_line(
    path: &Path,
    expected_stamp: FileStamp,
    open_file: Option<&mut std::fs::File>,
    straddling: &[(i64, u64, u64)],
    mut on_row: impl FnMut(i64, &Value),
) -> std::io::Result<bool> {
    let mut reopened;
    let file = match open_file {
        Some(f) => f,
        None => {
            reopened = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
            let meta = reopened.metadata()?;
            if !meta.is_file() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
            }
            if fleetd_infra::filecache::meta_stamp(&meta).0 != expected_stamp {
                return Ok(false);
            }
            &mut reopened
        }
    };
    for &(hr, first_off, last_end_off) in straddling {
        file.seek(SeekFrom::Start(first_off))?;
        let mut lines = fleetd_infra::lines::Lines::new(&*file, first_off);
        while let Some(line) = lines.next_line()? {
            if line.at >= last_end_off { break; }
            if line.over_long { continue; }
            let raw = line.bytes();
            let stripped = raw.strip_suffix(b"\r").unwrap_or(raw);
            if let Ok(row) = fleetd_infra::json::decode::<Value>(stripped) {
                on_row(hr, &row);
            }
        }
    }
    Ok(true)
}

fn apply_cached_census(
    cached: &CachedCensusFile,
    path: &Path,
    open_file: Option<&mut std::fs::File>,
    census: &mut Census,
) -> std::io::Result<bool> {
    let straddling: Vec<(i64, u64, u64)> = cached.hours.iter()
        .filter(|(_, s)| s.max_ts >= census.since && s.min_ts <= census.until && !(s.min_ts >= census.since && s.max_ts <= census.until))
        .map(|(&hr, s)| (hr, s.first_off, s.last_end_off))
        .collect();
    let merge_whole = |census: &mut Census| {
        census.invalid += cached.invalid;
        for slot in cached.hours.values() {
            if slot.min_ts >= census.since && slot.max_ts <= census.until {
                census.agg.merge(&slot.agg);
            }
        }
    };
    if straddling.is_empty() {
        merge_whole(census);
        return Ok(true);
    }
    let mut matched = Vec::new();
    if !for_each_straddling_line(path, cached.cursor.stamp, open_file, &straddling, |hr, row| {
        if excluded(row, &census.excluded) { return; }
        let at = row.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc);
        let guard = token_of(row.get("guard"));
        if row.get("kind").and_then(Value::as_str) != Some(DECLARED) && (guard.is_empty() || at.is_none()) { return; }
        if let Some(at_f64) = at.map(UtcTimestamp::as_unix_f64) {
            if hour_bucket(at_f64) == hr && (census.since..=census.until).contains(&at_f64) {
                matched.push((row.clone(), at_f64, guard));
            }
        }
    })? {
        return Ok(false);
    }
    merge_whole(census);
    for (row, at_f64, guard) in matched {
        census.agg.record_row(&row, at_f64, &guard, &census.prefix);
    }
    Ok(true)
}

fn fold_census_file(path: &Path, census: &mut Census) -> std::io::Result<()> {
    let prefix = census.prefix.clone();
    let excluded_list = census.excluded.clone();
    let mut extra_invalid = 0_i64;
    let mut extra_rows: Vec<(Value, f64, String)> = Vec::new();
    let _ = fold_generation_cached(
        census_cache(),
        path,
        "census",
        None,
        |e| e.path == path && e.prefix == prefix && e.excluded == excluded_list,
        |a, b| a.path == b.path && a.prefix == b.prefix && a.excluded == b.excluded,
        |loaded| {
            if loaded.version != FRICTION_FOLD_VERSION || loaded.prefix != prefix || loaded.excluded != excluded_list {
                return false;
            }
            loaded.path = path.to_path_buf();
            true
        },
        |e| &e.cursor,
        |e| &mut e.cursor,
        || CachedCensusFile {
            version: FRICTION_FOLD_VERSION,
            path: path.to_path_buf(),
            prefix: prefix.clone(),
            excluded: excluded_list.clone(),
            cursor: FileCursor::default(),
            invalid: 0,
            hours: BTreeMap::new(),
        },
        |cached, open_file| apply_cached_census(cached, path, open_file, census),
        |file, start_off, entry| {
            fleetd_infra::lines::Lines::new(&*file, start_off).for_each(|line| {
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
                if excluded(&row, &excluded_list) {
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
                    extra_rows.push((row, at_f64, guard));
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
                slot.agg.record_row(&row, at_f64, &guard, &prefix);
            })
            .map(|_| ())
        },
    )?;
    census.invalid += extra_invalid;
    for (row, at_f64, guard) in extra_rows {
        if (census.since..=census.until).contains(&at_f64) {
            census.agg.record_row(&row, at_f64, &guard, &census.prefix);
        }
    }
    Ok(())
}

fn load_breaks_file(path: &Path) -> std::io::Result<Option<Arc<CachedBreaksFile>>> {
    fold_generation_cached(
        breaks_cache(),
        path,
        "breaks",
        None,
        |e| e.path == path,
        |a, b| a.path == b.path,
        |loaded| {
            loaded.path = path.to_path_buf();
            true
        },
        |e| &e.cursor,
        |e| &mut e.cursor,
        || CachedBreaksFile {
            path: path.to_path_buf(),
            cursor: FileCursor::default(),
            min_ts: None,
            events: Vec::new(),
        },
        |_, _| Ok(true),
        |file, start_off, entry| {
            fleetd_infra::lines::Lines::new(&*file, start_off).for_each(|line| {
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
            })
            .map(|_| ())
        },
    )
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
    let straddling: Vec<(i64, u64, u64)> = cached.hours.iter()
        .filter(|(_, s)| s.max_ts >= since && s.min_ts <= now && !(s.min_ts >= since && s.max_ts <= now))
        .map(|(&hr, s)| (hr, s.first_off, s.last_end_off))
        .collect();
    let merge_whole = |counts: &mut BTreeMap<String, i64>, invalid: &mut i64| {
        *invalid += cached.invalid;
        for slot in cached.hours.values() {
            if slot.min_ts >= since && slot.max_ts <= now {
                for (k, n) in &slot.counts {
                    *counts.entry(k.clone()).or_default() += *n;
                }
            }
        }
    };
    if straddling.is_empty() {
        merge_whole(counts, invalid);
        return Ok(true);
    }
    let mut keys = Vec::new();
    if !for_each_straddling_line(path, cached.cursor.stamp, open_file, &straddling, |hr, row| {
        if row.get("kind").and_then(Value::as_str).is_some_and(|k| NON_REFUSAL_KINDS.contains(&k)) { return; }
        let Some(at) = row.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64) else { return };
        if hour_bucket(at) == hr && since <= at && at <= now && !excluded(row, excluded_prefixes) {
            keys.push(cost_key(row));
        }
    })? {
        return Ok(false);
    }
    merge_whole(counts, invalid);
    for key in keys {
        *counts.entry(key).or_default() += 1;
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
    let mut extra_invalid = 0_i64;
    let mut extra_keys: Vec<String> = Vec::new();
    let _ = fold_generation_cached(
        cost_cache(),
        path,
        "cost",
        None,
        |e| e.path == path && e.excluded == excluded_prefixes,
        |a, b| a.path == b.path && a.excluded == b.excluded,
        |loaded| {
            if loaded.version != FRICTION_FOLD_VERSION || loaded.excluded != excluded_prefixes {
                return false;
            }
            loaded.path = path.to_path_buf();
            true
        },
        |e| &e.cursor,
        |e| &mut e.cursor,
        || CachedCostFile {
            version: FRICTION_FOLD_VERSION,
            path: path.to_path_buf(),
            excluded: excluded_prefixes.to_vec(),
            cursor: FileCursor::default(),
            invalid: 0,
            hours: BTreeMap::new(),
        },
        |cached, open_file| apply_cached_cost(cached, path, open_file, excluded_prefixes, since, now, counts, invalid),
        |file, start_off, entry| {
            fleetd_infra::lines::Lines::new(&*file, start_off).for_each(|line| {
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
            })
            .map(|_| ())
        },
    )?;
    *invalid += extra_invalid;
    for key in extra_keys {
        *counts.entry(key).or_default() += 1;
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
       fleet friction outcome last|REFUSAL-ID wrong-guard --why TEXT
       fleet friction outcome - wrong-tool --call CMD --said ANSWER --why TEXT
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
            exclude_project_prefixes: vec!["ax-sandbox-".to_owned()],
            checks_shown: CHECKS_SHOWN_DEFAULT,
            why_shown: WHY_SHOWN_DEFAULT,
            why_max_chars: int("friction.why_max_chars", WHY_MAX_CHARS_DEFAULT),
            breaks_weeks: BREAKS_WEEKS_DEFAULT,
            breaks_expected_per_week: BREAKS_EXPECTED_PER_WEEK_DEFAULT,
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
            return Ok(outcome::serve(global_dir, tasks, map, &args[1..], seat, seams, now));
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
    agg: CensusAgg,
    since: f64,
    until: f64,
    why_shown: i64,
    why_max_chars: i64,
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

    fn unreadable(&self, ledger: &Path, days: i64, kind: &str) -> Value {
        let mut value = json!({"days": days, "ledger": ledger.display().to_string(), "unreadable": format!("unreadable: {kind}")});
        for key in [
            "total", "invalid", "rewrites", "cant_tell", "other_passes", "guards", "all_guards", "checks", "rungs",
            "stop_reply_triggers",
            "bypasses", "declared", "outcomes", "command_shapes", "command_shapes_by_rung", "seat_hours",
        ] {
            value[key] = Value::Null;
        }
        value["expected_per_week"] = json!(self.expected_per_week);
        value["not_computed"] = not_computed(false);
        value
    }

    fn finish(&self, ledger: &Path) -> Value {
        let agg = &self.agg;
        let guards: Vec<Value> = order_maps(&agg.guards)
            .into_iter()
            .map(|(guard, seats)| {
                let whys: Vec<Value> = agg
                    .whys
                    .get(guard)
                    .map(|rows| {
                        let mut rows: Vec<(&String, &f64)> = rows.iter().collect();
                        rows.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(std::cmp::Ordering::Equal));
                        let mut seen: Vec<String> = Vec::new();
                        for (raw, _) in rows {
                            if seen.len() >= self.why_shown as usize { break; }
                            if let Some(line) = crate::friction_record::why_text(raw, self.why_max_chars) {
                                if !seen.contains(&line) { seen.push(line); }
                            }
                        }
                        seen.into_iter().map(Value::from).collect()
                    })
                    .unwrap_or_default();
                json!({
                    "guard": guard,
                    "refusals": sum(seats),
                    "whys": if agg.whys.contains_key(guard) { Value::Array(whys) } else { Value::Null },
                    "seats": ranked(seats),
                    "checks": ranked(agg.per_check.get(guard).unwrap_or(&BTreeMap::new())),
                })
            })
            .collect();
        let bypass_guards: Vec<Value> = order_maps(&agg.by_guard)
            .into_iter()
            .map(|(guard, envs)| json!({"guard": guard, "skips": sum(envs), "envs": ranked(envs)}))
            .collect();
        let declared_gates: Vec<Value> = order_maps(&agg.by_gate)
            .into_iter()
            .map(|(gate, reasons)| json!({"gate": gate, "passes": sum(reasons), "reasons": ranked(reasons)}))
            .collect();
        let rungs = Value::Object(
            agg.per_rung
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
            if !entry.0.contains(&source) { entry.0.push(source); }
            entry.1 |= has_code;
        };
        for name in &self.configured_rungs { add(name.clone(), "judge.rungs", false); }
        for name in fleetd_store::settings::rungs::shipped_rule_ids() { add(name, "rules", true); }
        for name in fleetd_infra::guardhooks::native_rails() { add(name.to_owned(), "native-rail", true); }
        let mut all_rows: Vec<(String, i64, Vec<&'static str>, bool)> = inventory
            .into_iter()
            .map(|(name, (sources, has_code))| {
                let direct = agg.guards.get(&name).map_or(0, sum);
                let as_rung: i64 = agg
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
                json!({ "name": name, "refusals": refusals, "sources": sources, "has_code": has_code })
            })
            .collect();
        let mut trig_rows: Vec<(&String, &[i64; 3])> = agg.stop_reply_triggers.iter().collect();
        trig_rows.sort_by(|a, b| b.1[0].cmp(&a.1[0]).then_with(|| a.0.cmp(b.0)));
        let stop_reply_triggers = Value::Object(
            trig_rows
                .into_iter()
                .map(|(k, &[holds, right, wrong])| {
                    let unscored = (holds - right - wrong).max(0);
                    (k.clone(), json!({"holds": holds, "right": right, "wrong": wrong, "unscored": unscored}))
                })
                .collect(),
        );
        let mut value = json!({
            "days": self.days,
            "ledger": ledger.display().to_string(),
            "unreadable": Value::Null,
            "expected_per_week": self.expected_per_week,
            "total": agg.total,
            "invalid": self.invalid,
            "rewrites": agg.passes[0],
            "cant_tell": agg.passes[1],
            "other_passes": agg.passes[2],
            "guards": guards,
            "all_guards": all_guards,
            "checks": Value::Object(agg.per_check.iter().map(|(g, c)| (g.clone(), ranked(c))).collect()),
            "rungs": rungs,
            "stop_reply_triggers": stop_reply_triggers,
            "bypasses": {
                "total": agg.bypass_total,
                "mismatched": agg.mismatched,
                "envs": ranked(&agg.by_env),
                "guards": bypass_guards,
            },
            "declared": {"total": agg.declared_total, "reasons": ranked(&agg.by_declared), "gates": declared_gates},
            "outcomes": Value::Null,
            "command_shapes": Value::Null,
            "command_shapes_by_rung": Value::Null,
            "seat_hours": Value::Null,
        });
        let measured = agg.shapes.keys().any(|s| s != "UNKNOWN:missing");
        if measured {
            value["command_shapes"] = ranked(&agg.shapes);
            value["command_shapes_by_rung"] = Value::Object(agg.shapes_by_rung.iter().map(|(r, counts)| (r.clone(), ranked(counts))).collect());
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
        if guard == "stop-guard" {
            if let Some(trigs) = result.get("stop_reply_triggers").and_then(Value::as_object).filter(|m| !m.is_empty()) {
                let mut rows: Vec<(&String, i64, i64, i64, i64)> = trigs
                    .iter()
                    .map(|(k, v)| {
                        (
                            k,
                            v["holds"].as_i64().unwrap_or(0),
                            v["right"].as_i64().unwrap_or(0),
                            v["wrong"].as_i64().unwrap_or(0),
                            v["unscored"].as_i64().unwrap_or(0),
                        )
                    })
                    .collect();
                rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
                let listed: Vec<String> = rows
                    .into_iter()
                    .map(|(k, holds, right, wrong, unscored)| {
                        if unscored > 0 {
                            format!("{k} {holds} ({right} right, {wrong} wrong, {unscored} unscored)")
                        } else {
                            format!("{k} {holds} ({right} right, {wrong} wrong)")
                        }
                    })
                    .collect();
                out.push(format!("         by trigger: {}", listed.join(", ")));
            }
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
mod tests;
