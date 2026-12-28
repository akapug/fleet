//! THE CLASS. A plan another owner's agent also lives on carries a share that is never ours to draw:
//! `capacity.hard_reserve` (`family=PCT`). The burn modes cut lanes to zero at it, but zero CHILD lanes still
//! leaves the seat's own turn drawing. So at or under the reserve every seat that spends the pool RESTS here,
//! through the one rest writer `fleet seat rest` and the owner's door use (`wake::rest`); when a reading shows the
//! pool above its reserve again, the rest THIS consumer wrote is ended, and the seat relaunched if its process is
//! gone.
//!
//! AN UNREAD METER IS NEVER ROOM. A pool whose reading is UNKNOWN ends no park before the park's own date; a seat already parked stays parked, and the
//! seat named in `capacity.hard_reserve_page` is paged once per unread episode.
//!
//! WHAT IS NEVER DONE. Another hand's rest is never written over and never ended (`ours`). The consumer's own record,
//! `<fleet global>/.state/reserve-park.json`, names each seat it parked and the family that parked it, so a restart
//! re-derives the same plan and never rests twice or ends a stranger's rest. `fleet q reserve-park` reads the projection.

use crate::bodies::{on, read_record, text, words, keep_record, Emitted, Pass, Seams, Setting, Tick};
use crate::wake::rest::{self, RestRecord};
use crate::wake::Reader;
use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Mount};
use fleetd_bones::seat_passes::ReserveParkState;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The `by` this consumer writes on a rest record it owns.
pub const BY: &str = "hard-reserve";
pub const ROLE: &str = "derived";
pub const RECORD: &str = "reserve-park.json";
pub const TICK: &str = "timer:kernel:tick:reserve-park";
const UNBOUND_AT_REST: &str = "no seat domain is bound here, so the rest record alone holds this seat";

/// One family's reading: RESERVED, ROOM or UNREAD, why, and the pool's own reset when a RESERVED reading names one.
pub type Readings = BTreeMap<String, (String, String, Option<f64>)>;
const SAME_RESET_S: f64 = 300.0;

/// The `park` word of a record entry this consumer wrote for a pool's hard reserve (an entry with none is one).
pub const RESERVE: &str = "reserve";
/// The `park` word of a record entry this consumer wrote for a held api-credit fallback key (module doc, THE FALLBACK).
pub const FALLBACK: &str = "fallback";
const FALLBACK_BECAUSE: &str = "credit fallback: ";

/// The planner's api-credit verdict for one seat a `fallback_of=` key names (module doc, THE FALLBACK).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    /// The key may start no row (why): the seat is parked.
    Held(String),
    /// The key is open: the park this consumer wrote is ended and a stopped seat relaunched.
    Open,
    /// The seat's key does not read (why): a park it holds stays, and none is written.
    Unread(String),
}

/// The seam that reads [`Gate`] for the named seats at `now`: a seat no fallback key names is absent. Err: nothing read, so
/// no fallback park is written or ended this pass.
pub type CreditGates = Arc<dyn Fn(&[String], f64) -> Result<BTreeMap<String, Gate>, String> + Send + Sync>;

/// The rest text of a fallback park.
pub fn because_fallback(why: &str) -> String {
    format!("{FALLBACK_BECAUSE}{}", why.split_whitespace().collect::<Vec<_>>().join(" ")).chars().take(400).collect()
}

/// Which park of this consumer's `rec` is, by its text: `RESERVE`, `FALLBACK` or None (not ours).
fn park_of_rest(rec: &RestRecord) -> Option<&'static str> {
    if rec.by != BY {
        None
    } else if rec.because.starts_with("hard reserve ") {
        Some(RESERVE)
    } else if rec.because.starts_with(FALLBACK_BECAUSE) {
        Some(FALLBACK)
    } else {
        None
    }
}

/// Which park a record entry names (`RESERVE` when it names none: entries written before the fallback).
fn park_of(entry: &Value) -> &str {
    entry.get("park").and_then(Value::as_str).unwrap_or(RESERVE)
}

pub fn because(family: &str, why: &str) -> String {
    format!("hard reserve {family}: {}", why.split_whitespace().collect::<Vec<_>>().join(" ")).chars().take(400).collect()
}

/// Is `rec` a rest this consumer wrote (and no one else's)?
pub fn ours(rec: &RestRecord) -> bool {
    park_of_rest(rec).is_some()
}

/// The entry of a seat let go while its api-credit key is open: this open episode starts it no second time.
fn woken(gates: &BTreeMap<String, Gate>, seat: &str, now: f64) -> Option<(String, Value)> {
    matches!(gates.get(seat), Some(Gate::Open)).then(|| (seat.to_owned(), json!({"park": FALLBACK, "at": now, "woke": now})))
}

fn waived(rec: Option<&RestRecord>, entry: Option<&Value>) -> bool {
    let (Some(rec), Some(entry)) = (rec, entry.and_then(Value::as_object)) else { return false };
    let began = entry.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    ours(rec) && rec.ended.as_ref().is_some_and(|e| e.by != BY && e.at >= began)
}

/// A seat the register lists: its name, family and project.
#[derive(Clone, Debug)]
pub struct SeatRow {
    pub name: String,
    pub family: Option<String>,
    pub project: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Rest,
    End,
    Adopt,
    /// Give the park this consumer already holds its pool's reset as its end.
    Date,
    Forget,
    Hold,
    /// Relaunch a stopped seat this consumer did not park (`capacity.fallback_wake_seats`, module doc).
    Wake,
}

pub type Step = (Act, String, String, String);

/// Resolve both claims on the one rest before choosing a writer. A positive hold may always
/// park an unrested seat. To release or wake, *both* readings must permit it. Transfer by
/// marking our live rest directly, never through End (which also relaunches a stopped seat).
#[allow(clippy::too_many_arguments)]
fn plan(states: &Readings, gates: &BTreeMap<String, Gate>, seats: &[SeatRow], rested: &Map<String, Value>,
        current: &dyn Fn(&str) -> Reader<RestRecord>, now: f64, spends: &dyn Fn(&SeatRow, &str) -> bool,
        wake: &BTreeSet<String>, stopped: &dyn Fn(&str) -> Reader<bool>) -> (Vec<Step>, Vec<Step>) {
    let (mut reserve, mut fallback) = (Vec::new(), Vec::new());
    for seat in seats {
        let name = &seat.name;
        let entry = rested.get(name);
        let gate = gates.get(name);
        let mut pools = states.iter().filter(|(family, _)| spends(seat, family));
        let reserved = pools.clone().find(|(_, (state, _, reset))| state == "RESERVED" && reset.is_none_or(|at| at > now));
        if reserved.is_none() && entry.is_none() && gate.is_none() {
            continue;
        }
        let old = entry.map(park_of);
        let family = entry.and_then(|e| e.get("family")).and_then(Value::as_str).unwrap_or("");
        let woke = entry.is_some_and(|e| e.get("woke").is_some());
        let rec = match current(name) {
            Reader::Unknown(why) => {
                reserve.push((Act::Hold, name.clone(), family.into(), format!("its rest record does not read ({why})")));
                continue;
            }
            Reader::Read(r) => Some(r),
            Reader::Absent => None,
        };
        let live = rec.as_ref().filter(|r| !rest::over(r, now));
        let held = match (reserved, gate) {
            (Some((pool, (_, why, _))), _) => Some((RESERVE, pool.as_str(), why)),
            (_, Some(Gate::Held(why))) => Some((FALLBACK, FALLBACK, why)),
            _ => None,
        };
        if let Some((park, pool, why)) = held {
            let steps = if park == RESERVE { &mut reserve } else { &mut fallback };
            match live.and_then(park_of_rest) {
                Some(kind) if kind == park => {
                    if old != Some(park) || woke || (park == RESERVE && pool != family) {
                        steps.push((Act::Adopt, name.clone(), pool.into(), why.clone()));
                    }
                    let reset = reserved.filter(|_| park == RESERVE).and_then(|(_, (_, _, reset))| *reset);
                    let until = live.and_then(|r| r.until);
                    if reset.is_some_and(|at| until.is_none_or(|was| (was - at).abs() > SAME_RESET_S)) {
                        steps.push((Act::Date, name.clone(), pool.into(), why.clone()));
                    }
                }
                None if live.is_some() => {
                    // The owner holds the seat, but HELD still closes the previous open episode.
                    if woke && matches!(gate, Some(Gate::Held(_))) {
                        steps.push((Act::Forget, name.clone(), pool.into(), why.clone()));
                    }
                }
                None if !woke && waived(rec.as_ref(), entry) => {}
                _ => steps.push((Act::Rest, name.clone(), pool.into(), why.clone())),
            }
            continue;
        }
        if let Some(Gate::Unread(why)) = gate {
            if entry.is_some() {
                fallback.push((Act::Hold, name.clone(), FALLBACK.into(), format!("its api-credit key does not read ({why})")));
            }
            continue;
        }
        // Our park whose date came: its pool's stated reset passed, whatever the meter reads since (a reading at the reserve
        // with a reset still ahead held above).
        let lapsed = old == Some(RESERVE) && rec.as_ref().is_some_and(|r| ours(r) && r.ended.is_none() && r.until.is_some() && rest::over(r, now));
        if lapsed {
            reserve.push((Act::End, name.clone(), family.into(), "its pool's own reset passed".into()));
            continue;
        }
        if pools.any(|(_, (state, _, reset))| state != "ROOM" && reset.is_none_or(|at| at > now))
            || (!states.is_empty() && seat.family.as_deref().is_none_or(|f| f.trim().is_empty() || f.eq_ignore_ascii_case("unknown")))
        {
            continue;
        }
        if let Some(kind) = old {
            let (steps, pool, why) = if kind == FALLBACK {
                let why = if gate.is_some() { "its api-credit key opened" } else { "no api-credit fallback key names it now" };
                (&mut fallback, FALLBACK, why.to_owned())
            } else {
                let why = states.get(family).map(|(_, why, _)| why.clone()).unwrap_or_else(|| format!("{family} keeps no hard reserve now"));
                (&mut reserve, family, why)
            };
            if live.is_some_and(ours) {
                steps.push((Act::End, name.clone(), pool.into(), why));
            } else if !woke || gate.is_none() {
                steps.push((Act::Forget, name.clone(), pool.into(), why));
            }
        } else if matches!(gate, Some(Gate::Open)) && live.is_none() && wake.contains(name) {
            match stopped(name) {
                Reader::Read(true) => fallback.push((Act::Wake, name.clone(), FALLBACK.into(), "its api-credit key opened and capacity.fallback_wake_seats names it".into())),
                Reader::Unknown(why) => fallback.push((Act::Hold, name.clone(), FALLBACK.into(), format!("not woken: whether it runs does not read ({why})"))),
                _ => {}
            }
        }
    }
    let known: BTreeSet<_> = seats.iter().map(|s| &s.name).collect();
    for name in rested.keys().filter(|n| !known.contains(n)) {
        reserve.push((Act::Forget, name.clone(), String::new(), "the seat has no record".into()));
    }
    (reserve, fallback)
}

fn provider_family_map(s: &Setting) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for w in words(s, "capacity.provider_families") {
        if let Some((p, f)) = w.split_once('=') {
            let (p, f) = (p.trim(), f.trim());
            if !p.is_empty() && !f.is_empty() {
                out.insert(p.to_owned(), f.to_owned());
            }
        }
    }
    out
}

fn resolve_family(map: &BTreeMap<String, String>, word: &str) -> String {
    map.get(word).cloned().unwrap_or_else(|| word.to_owned())
}

/// Bounded incremental follower cache for `capacity-modes.jsonl` (`reservepark::readings`):
/// avoids re-reading the multi-MB append-only ledger from byte 0 on every 60s `reserve-park` tick.
const MODES_CACHE_MAX_PATHS: usize = 16;
const MODES_CACHE_MAX_FAMILIES: usize = 256;
const MODES_VERIFY_BYTES: usize = 4096;
const MODES_RACY_NS: i64 = 2_000_000_000;

#[derive(Clone)]
struct ModesEntry {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: Option<i64>,
    ctime_ns: Option<i64>,
    settled: bool,
    /// Byte offset immediately after the last complete `\n` folded into `last_raw`.
    offset: u64,
    /// Last `<= MODES_VERIFY_BYTES` bytes ending at `offset` (for append-only overlap verification).
    tail_bytes: Vec<u8>,
    next_seq: u64,
    /// Raw `family` string -> `(sequence, last_row)` so `family_word` remappings stay exact.
    last_raw: BTreeMap<String, (u64, Value)>,
}

static MODES_CACHE: OnceLock<Mutex<BTreeMap<PathBuf, ModesEntry>>> = OnceLock::new();

fn modes_cache() -> &'static Mutex<BTreeMap<PathBuf, ModesEntry>> {
    MODES_CACHE.get_or_init(Default::default)
}

/// Non-blocking heap census for `reservepark`'s bounded `capacity-modes.jsonl` follower cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let Some(cache) = MODES_CACHE.get() else {
        return Vec::new();
    };
    vec![fleetd_infra::heap::Reading::new(
        "seats.reservepark.modes_ledger",
        "reservepark.rs:MODES_CACHE",
        "MODES_CACHE_MAX_PATHS / MODES_CACHE_MAX_FAMILIES incremental modes ledger follower",
    )
    .bound(MODES_CACHE_MAX_PATHS)
    .read(cache, |r, held| {
        let bytes: usize = held
            .iter()
            .map(|(p, e)| {
                p.as_os_str().len()
                    + e.tail_bytes.len()
                    + e.last_raw.len().saturating_mul(256)
                    + 128
            })
            .sum();
        r.entries(held.len()).bytes(bytes as u64)
    })]
}

fn stat_ns(secs: i64, nsec: i64) -> Option<i64> {
    secs.checked_mul(1_000_000_000)?.checked_add(nsec)
}

fn is_settled(mtime_ns: Option<i64>, ctime_ns: Option<i64>) -> bool {
    let (Some(m), Some(c)) = (mtime_ns, ctime_ns) else {
        return false;
    };
    let Some(now_ns) = fleetd_infra::time::unix_now_ns() else {
        return false;
    };
    now_ns - i128::from(m.max(c)) > i128::from(MODES_RACY_NS)
}

fn parse_modes_lines(
    path: &Path,
    bytes: &[u8],
    next_seq: &mut u64,
    last_raw: &mut BTreeMap<String, (u64, Value)>,
) -> Result<(), String> {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(row) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else {
            return Err(format!("{} holds a row that does not read", path.display()));
        };
        if let Some(f) = row.get("family").and_then(Value::as_str).filter(|f| !f.is_empty()) {
            *next_seq = next_seq.wrapping_add(1);
            last_raw.insert(f.to_owned(), (*next_seq, row));
        }
    }
    Ok(())
}

/// own-stamp: fold: the modes cache holds the identity of the file it read
/// Read the latest row per raw `family` from `path` incrementally past the cached byte offset,
/// verifying append-only continuity and falling back to a full no-follow read on rotation,
/// truncation, overlap mismatch, or racy same-size overwrite.
fn read_modes_last_raw(path: &Path) -> Result<BTreeMap<String, (u64, Value)>, String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: NotFound is an empty modes ledger (matching read_regular); every other open error returns Err
    let mut fh = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            modes_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            return Ok(BTreeMap::new());
        }
        Err(e) => return Err(format!("{} did not read ({e})", path.display())),
    };
    let meta = fh
        .metadata()
        .map_err(|e| format!("{} did not read ({e})", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} did not read (not a regular file)", path.display()));
    }
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let mtime_ns = stat_ns(meta.mtime(), meta.mtime_nsec());
    let ctime_ns = stat_ns(meta.ctime(), meta.ctime_nsec());
    let settled = is_settled(mtime_ns, ctime_ns);

    let cached = modes_cache().lock().unwrap_or_else(|p| p.into_inner()).get(path).cloned();
    if let Some(mut entry) = cached {
        if entry.dev == dev && entry.ino == ino && size >= entry.offset {
            // Fast path 1: unchanged settled file whose entire content ended on a line boundary.
            if size == entry.size
                && entry.offset == size
                && entry.settled
                && mtime_ns == entry.mtime_ns
                && ctime_ns == entry.ctime_ns
            {
                return Ok(entry.last_raw);
            }
            // Fast path 2: verify `tail_bytes` ending at `entry.offset` and read only `[offset..size]`.
            let vlen = entry.tail_bytes.len();
            let start = entry.offset.saturating_sub(vlen as u64);
            let delta = size - entry.offset;
            let need = (vlen as u64).saturating_add(delta);
            let mut buf = Vec::with_capacity(usize::try_from(need).unwrap_or(0).min(256 * 1024));
            if fh.seek(SeekFrom::Start(start)).is_ok()
                && fh.by_ref().take(need).read_to_end(&mut buf).is_ok()
                && buf.len() as u64 == need
                && &buf[..vlen] == entry.tail_bytes.as_slice()
            {
                let appended = &buf[vlen..];
                if appended.is_empty() && size == entry.size {
                    if mtime_ns == entry.mtime_ns && ctime_ns == entry.ctime_ns {
                        if settled && !entry.settled {
                            entry.settled = true;
                            modes_cache()
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(path.to_path_buf(), entry.clone());
                        }
                        return Ok(entry.last_raw);
                    }
                    // Same size with modified mtime/ctime: fall through to full re-read.
                } else {
                    let complete_end = appended.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                    let mut next_seq = entry.next_seq;
                    let mut last_raw = entry.last_raw.clone();
                    if complete_end > 0 {
                        parse_modes_lines(path, &appended[..complete_end], &mut next_seq, &mut last_raw)?;
                        entry.offset += complete_end as u64;
                        entry.next_seq = next_seq;
                        entry.last_raw = last_raw.clone();
                        let end_in_buf = vlen + complete_end;
                        let keep = end_in_buf.min(MODES_VERIFY_BYTES);
                        entry.tail_bytes = buf[end_in_buf - keep..end_in_buf].to_vec();
                    }
                    if complete_end < appended.len() {
                        parse_modes_lines(path, &appended[complete_end..], &mut next_seq, &mut last_raw)?;
                    }
                    entry.size = size;
                    entry.mtime_ns = mtime_ns;
                    entry.ctime_ns = ctime_ns;
                    entry.settled = settled;
                    if entry.last_raw.len() <= MODES_CACHE_MAX_FAMILIES {
                        let mut guard = modes_cache().lock().unwrap_or_else(|p| p.into_inner());
                        if guard.len() >= MODES_CACHE_MAX_PATHS && !guard.contains_key(path) {
                            if let Some(oldest) = guard.keys().next().cloned() {
                                guard.remove(&oldest);
                            }
                        }
                        guard.insert(path.to_path_buf(), entry);
                    }
                    return Ok(last_raw);
                }
            }
        }
    }

    // Full no-follow read (cold start, rotation, truncation, overlap mismatch, or same-size overwrite).
    fh.seek(SeekFrom::Start(0))
        .map_err(|e| format!("{} did not read ({e})", path.display()))?;
    let mut all = Vec::new();
    fh.read_to_end(&mut all)
        .map_err(|e| format!("{} did not read ({e})", path.display()))?;
    let complete_end = all.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut next_seq = 0u64;
    let mut committed = BTreeMap::new();
    if complete_end > 0 {
        if let Err(e) = parse_modes_lines(path, &all[..complete_end], &mut next_seq, &mut committed) {
            modes_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            return Err(e);
        }
    }
    let mut last_raw = committed.clone();
    let mut tail_seq = next_seq;
    if complete_end < all.len() {
        if let Err(e) = parse_modes_lines(path, &all[complete_end..], &mut tail_seq, &mut last_raw) {
            modes_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            return Err(e);
        }
    }
    if committed.len() <= MODES_CACHE_MAX_FAMILIES {
        let keep = complete_end.min(MODES_VERIFY_BYTES);
        let tail_bytes = all[complete_end - keep..complete_end].to_vec();
        let entry = ModesEntry {
            dev,
            ino,
            size,
            mtime_ns,
            ctime_ns,
            settled,
            offset: complete_end as u64,
            tail_bytes,
            next_seq,
            last_raw: committed,
        };
        let mut guard = modes_cache().lock().unwrap_or_else(|p| p.into_inner());
        if guard.len() >= MODES_CACHE_MAX_PATHS && !guard.contains_key(path) {
            if let Some(oldest) = guard.keys().next().cloned() {
                guard.remove(&oldest);
            }
        }
        guard.insert(path.to_path_buf(), entry);
    } else {
        modes_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(path);
    }
    Ok(last_raw)
}

/// Each hard-reserve family's reading from the planner's modes ledger (module doc, THE READING).
pub fn readings(global: &Path, s: &Setting) -> Result<Readings, String> {
    let mut out = Readings::new();
    let entries = words(s, "capacity.hard_reserve");
    let pf_map = provider_family_map(s);
    let valid_canon: BTreeSet<String> = entries
        .iter()
        .filter_map(|w| {
            let (head, value) = w.split_once('=')?;
            let pct = value.trim().parse::<f64>().ok()?;
            (0.0..=100.0).contains(&pct).then(|| resolve_family(&pf_map, head.trim()))
        })
        .collect();
    for w in &entries {
        let family = w.split_once('=').map_or("", |(f, _)| f.trim()).to_owned();
        if !family.is_empty() && valid_canon.contains(&resolve_family(&pf_map, &family)) {
            out.insert(family.clone(), ("UNREAD".into(), format!("no pool of {family} read (no capacity-modes row names it)"), None));
        }
    }
    if out.is_empty() {
        return Ok(out);
    }
    let rel = text(s, "planner.modes_ledger");
    let path = global.join(if rel.is_empty() { ".state/capacity-modes.jsonl" } else { rel.as_str() });
    let last_raw = read_modes_last_raw(&path)?;
    let mut last: BTreeMap<String, (u64, Value)> = BTreeMap::new();
    for (raw_family, (seq, row)) in last_raw {
        let canon = resolve_family(&pf_map, &raw_family);
        if last.get(&canon).is_none_or(|(prev_seq, _)| seq >= *prev_seq) {
            last.insert(canon, (seq, row));
        }
    }
    for (family, reading) in out.iter_mut() {
        let Some((_, row)) = last.get(&resolve_family(&pf_map, family)) else { continue };
        let mode = row.get("mode").and_then(Value::as_str).unwrap_or("UNKNOWN");
        let why = row.get("why").and_then(Value::as_str).unwrap_or("");
        let pool = row.get("pool").and_then(Value::as_str).unwrap_or(family);
        *reading = match mode {
            "RESERVED" => {
                let num = |key: &str| row.get(key).and_then(Value::as_f64).filter(|at| at.is_finite());
                // A reset behind the reading itself is no end of what it read.
                let reset = num("reset_at").filter(|at| num("read_at").or_else(|| num("at")).is_none_or(|read| *at > read));
                ("RESERVED".into(), format!("{pool}: {why}"), reset)
            }
            "UNKNOWN" => ("UNREAD".into(), format!("{pool}: its meter did not read ({why}); a hard reserve never assumes room"), None),
            other => ("ROOM".into(), format!("{pool}: mode {other}, above its hard reserve"), None),
        };
    }
    Ok(out)
}

pub struct Watch {
    pub duty: Arc<SeatsDuty>,
    pub seams: Seams,
    /// The readings (module doc); a test binds its own.
    pub readings: Box<dyn Fn() -> Result<Readings, String> + Send>,
    /// The planner's api-credit verdict for the seats a `fallback_of=` key names (module doc, THE FALLBACK). None: unbound
    /// here, so no fallback park is written or ended.
    pub gates: Option<CreditGates>,
    /// The rests of agents with nothing left to do, looked at on this clock (crate::nothingleft). None: unbound here.
    pub left: Option<crate::nothingleft::Watch>,
    pub why: Option<String>,
}

/// The consumer's record halves: {seat: what it parked} and {family: since when its pool did not read}.
type Record = (Map<String, Value>, Map<String, Value>);

impl Watch {
    fn path(&self) -> PathBuf {
        self.duty.fleet_global().join(".state").join(RECORD)
    }

    /// The consumer's record: {seats, unread}. Err: it does not read, so nothing is done.
    fn record(&self) -> Result<Record, String> {
        let Some(doc) = read_record(&self.path())? else { return Ok((Map::new(), Map::new())) };
        let seats = doc.get("seats").and_then(Value::as_object).ok_or_else(|| format!("{RECORD} is not a reserve-park record"))?;
        Ok((seats.clone(), doc.get("unread").and_then(Value::as_object).cloned().unwrap_or_default()))
    }

    fn seats(&self) -> Result<Vec<SeatRow>, String> {
        let register = self.duty.seat_register();
        let names = register.names().map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for name in names {
            let Ok(Some(rec)) = self.duty.cached_seat_record(&register, &name) else { continue };
            if rec.get("error").is_some_and(|v| !v.is_null()) || rec.get("archived").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let field = |k: &str| rec.get(k).and_then(Value::as_str).map(str::to_owned);
            out.push(SeatRow { name, family: field("family"), project: field("project") });
        }
        Ok(out)
    }

    /// Carry out one half's steps (`park`: `RESERVE` or `FALLBACK`) through the one rest writer and the relaunch door,
    /// keeping the record entry of each seat it parks, ends or wakes.
    #[allow(clippy::too_many_arguments)]
    fn apply(&self, steps: Vec<Step>, park: &str, states: &Readings, gates: &BTreeMap<String, Gate>, rested: &mut Map<String, Value>, global: &Path, now: f64,
             out: &mut Vec<Emitted>, whys: &mut Vec<String>) {
        let fallback = park == FALLBACK;
        let entry = |family: &str, at: f64| {
            if fallback { json!({"park": FALLBACK, "at": at}) } else { json!({"park": RESERVE, "family": family, "at": at}) }
        };
        let text = |family: &str, why: &str| if fallback { because_fallback(why) } else { because(family, why) };
        let event = |seat: &str, family: &str, action: &str, why: &str| -> Emitted {
            let mut data = json!({"seat": seat, "family": family, "action": action, "why": why});
            if fallback {
                data["park"] = json!(FALLBACK);
            }
            ("seat.reserve_parked".into(), format!("{seat}@{}", now as i64), data)
        };
        let until = |family: &str| states.get(family).and_then(|(_, _, reset)| *reset).filter(|at| !fallback && *at > now);
        for (act, seat, family, why) in steps {
            match act {
                Act::Hold => whys.push(format!("{seat} held: {why}")),
                Act::Forget => {
                    rested.remove(&seat);
                }
                Act::Adopt => {
                    rested.insert(seat, entry(&family, now));
                }
                Act::Date => match rest::mark(global, &seat, &text(&family, &why), BY, ROLE, until(&family), now) {
                    Err(e) => whys.push(format!("{seat}'s park not dated: {e}")),
                    Ok(rec) => {
                        rested.insert(seat, entry(&family, rec.at));
                    }
                },
                Act::Rest => match rest::mark(global, &seat, &text(&family, &why), BY, ROLE, until(&family), now) {
                    Err(e) => whys.push(format!("{seat} not parked: {e}")),
                    Ok(rec) => {
                        rested.insert(seat.clone(), entry(&family, rec.at));
                        let mut ev = event(&seat, &family, "rest", &why);
                        ev.2["at_rest"] = json!({"outcome": null, "said": UNBOUND_AT_REST});
                        out.push(ev);
                        if !fallback {
                            whys.extend(self.page(&family, &format!("{seat} parked: {why}"),
                                                  &format!("hard-reserve/{family}/park/{seat}@{}", now as i64)));
                        }
                    }
                },
                Act::End => match rest::end(global, &seat, BY, ROLE, Some(&text(&family, &why)), now) {
                    Err(e) => whys.push(format!("{seat}'s park not ended: {e}")),
                    Ok(_) => {
                        let done = self.seams.let_go(&self.duty, &seat, now, whys);
                        rested.remove(&seat);
                        if done.unread() {
                            let mut pending = entry(&family, now);
                            pending["wake"] = json!(true);
                            rested.insert(seat.clone(), pending);
                        } else {
                            rested.extend(woken(gates, &seat, now));
                        }
                        let mut ev = event(&seat, &family, "end", &why);
                        ev.2["found"] = json!(done.found());
                        out.push(ev);
                    }
                },
                Act::Wake => {
                    rested.insert(seat.clone(), json!({"park": FALLBACK, "at": now, "woke": now}));
                    out.push(event(&seat, &family, "wake", &why));
                    // Named to be started once its key opens, and proven stopped by the plan.
                    if let (Some(rc), line) = self.seams.relaunch(&seat, &[]) {
                        whys.extend((rc != 0).then(|| format!("{seat} woken by no relaunch: {line}")));
                    }
                }
            }
        }
    }

    fn page(&self, family: &str, said: &str, key: &str) -> Option<String> {
        let target = text(&self.seams.setting, "capacity.hard_reserve_page");
        if target.is_empty() {
            return None;
        }
        let Some(tell) = self.seams.tell.as_ref() else {
            return Some(format!("page target {target} (capacity.hard_reserve_page) has no delivery bound"));
        };
        tell(&target, &format!("[hard reserve {family}] {said}"), key).err().map(|e| format!("page to {target} not delivered ({e})"))
    }
}

impl Pass for Watch {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        let out = self.park(now);
        if let Some(left) = &self.left {
            let whys: Vec<String> = self.why.take().into_iter()
                .chain(fleetd_bones::clock::note_spent("nothingleft", || left.look(now)))
                .chain(fleetd_bones::clock::note_spent("climbnews", || left.climbs(now))).collect();
            self.why = (!whys.is_empty()).then(|| whys.join("; "));
        }
        out
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}

impl Watch {
    fn park(&mut self, now: f64) -> Vec<Emitted> {
        let s = self.seams.setting.clone();
        if !on(&s, "bones.reserve_park.enabled") {
            self.why = None;
            return Vec::new();
        }
        let read = fleetd_bones::clock::note_spent("park_record", || self.record())
            .and_then(|r| {
                // Read in the original's order and short-circuit: a readings error never pays the seat walk.
                let states = fleetd_bones::clock::note_spent("modes_readings", || (self.readings)())?;
                let seats = fleetd_bones::clock::note_spent("seat_register", || self.seats())?;
                Ok((r, states, seats))
            });
        let ((mut rested, mut unread), states, seats) = match read {
            Ok(got) => got,
            Err(e) => {
                self.why = Some(format!("reserve park did not read: {e}"));
                return Vec::new();
            }
        };
        // A seat whose process did not read when its park ended is out of the plan: a pool or a key that holds it now parks it
        // as any seat, and only one that no step took up is asked again below.
        let waiting = Seams::unread(&mut rested);
        let global = self.duty.fleet_global().to_path_buf();
        let current = |seat: &str| crate::wake::read::rest_record(&global, seat);
        let pf_map = provider_family_map(&s);
        let spends = |seat: &SeatRow, family: &str| seat.family.as_deref().is_some_and(|f| resolve_family(&pf_map, f) == resolve_family(&pf_map, family));
        let pages: Vec<_> = states.iter().filter(|(_, (state, _, _))| state == "UNREAD")
            .map(|(family, (_, why, _))| (family.clone(), why.clone())).collect();
        let (mut out, mut whys) = (Vec::new(), Vec::new());
        let paged: BTreeSet<String> = pages.iter().map(|p| p.0.clone()).collect();
        for (family, why) in &pages {
            let since = unread.entry(family.clone()).or_insert(json!(now)).as_f64().unwrap_or(now);
            let said = format!("its meter did not read ({why}). A hard reserve never assumes room: parked seats stay parked; \
                                unparked seats run at their declared width. Check the pool's meter.");
            whys.extend(self.page(family, &said, &format!("hard-reserve/{family}/unread@{}", since as i64)));
        }
        unread.retain(|f, _| paged.contains(f));
        let gates = match &self.gates {
            None => rested.iter().chain(waiting.iter().filter(|(name, _)| seats.iter().any(|s| s.name == *name)).map(|(name, e)| (name, e)))
                .filter(|(_, e)| park_of(e) == FALLBACK).map(|(name, _)| (name.clone(), Gate::Unread("fallback reader unbound".into()))).collect(),
            Some(read) => {
                let names: Vec<_> = seats.iter().map(|s| s.name.clone()).collect();
                fleetd_bones::clock::note_spent("fallback_gates", || read(&names, now)).unwrap_or_else(|e| {
                    whys.push(format!("api-credit fallback did not read ({e}): no park is ended"));
                    names.into_iter().map(|name| (name, Gate::Unread(e.clone()))).collect()
                })
            }
        };
        let wake = words(&s, "capacity.fallback_wake_seats").iter().map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()).collect();
        let stopped = |seat: &str| match self.duty.verdict(seat) {
            Ok((v, _)) if v.state == crate::state::UNKNOWN => Reader::Unknown(v.reason),
            Ok((v, _)) => Reader::Read(crate::state::proven_stopped(v.state)),
            Err(e) => Reader::Unknown(e),
        };
        let (reserve, fallback) = fleetd_bones::clock::note_spent("park_plan", || {
            plan(&states, &gates, &seats, &rested, &current, now, &spends, &wake, &stopped)
        });
        // A pool or a key that holds the seat now, or a rest record that does not read: no second look starts it.
        let stays: BTreeSet<String> = reserve.iter().chain(&fallback).filter(|s| matches!(s.0, Act::Rest | Act::Hold)).map(|s| s.1.clone()).collect();
        fleetd_bones::clock::note_spent("park_apply_reserve", || {
            self.apply(reserve, RESERVE, &states, &gates, &mut rested, &global, now, &mut out, &mut whys)
        });
        fleetd_bones::clock::note_spent("park_apply_fallback", || {
            self.apply(fallback, FALLBACK, &states, &gates, &mut rested, &global, now, &mut out, &mut whys)
        });
        // A key that does not read starts nothing: its seat waits as it is. A pool's meter that does not read keeps no seat
        // down whose park has ended.
        let (held, ask): (Vec<_>, Vec<_>) = waiting.into_iter().filter(|(seat, _)| !rested.contains_key(seat))
            .partition(|(seat, _)| stays.contains(seat) || matches!(gates.get(seat), Some(Gate::Unread(_))));
        whys.extend(held.iter().map(|(seat, _)| format!("{seat} not started: its pool or its key holds it, or does not read")));
        for seat in fleetd_bones::clock::note_spent("park_relaunch_look", || {
            self.seams.look_again(&self.duty, ask, &mut rested, now, &mut whys)
        }) {
            if !rested.contains_key(&seat) { rested.extend(woken(&gates, &seat, now)); }
        }
        rested.extend(held);
        if let Err(e) = keep_record(&self.path(), &json!({"v": 1, "seats": rested, "unread": unread})) {
            whys.push(format!("record not written ({e})"));
        }
        self.why = (!whys.is_empty()).then(|| whys.join("; "));
        out
    }
}

fn query(state: &ReserveParkState, _args: &[String], _now: f64) -> Vec<String> {
    state.query()
}

pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams, gates: Option<CreditGates>, left: Option<crate::nothingleft::Doors>) -> Result<(), String> {
    let state = Arc::new(Mutex::new(ReserveParkState::default()));
    crate::bodies::project(bones, "reserve-park", "seats parked at their pool's hard reserve until a reading shows room (capacity.hard_reserve)",
                           Arc::clone(&state), query)?;
    let (global, setting) = (duty.fleet_global().to_path_buf(), seams.setting.clone());
    let readings = Box::new(move || readings(&global, &setting));
    let left = left.map(|doors| crate::nothingleft::Watch { duty: Arc::clone(&duty), seams: seams.clone(), doors });
    let watch = Watch { duty, seams: seams.clone(), readings, gates, left, why: None };
    bones.mount(TICK, mount_of(watch, seams.setting, state))
}

/// The clock mount of a watch folding into `state`: run at start, then every `bones.reserve_park.look_s`.
pub fn mount_of(watch: Watch, setting: Setting, state: Arc<Mutex<ReserveParkState>>) -> Mount {
    let fold = Box::new(move |_: &str, at: f64, data: &Value| hold(&state).apply(at, data));
    Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "seats parked at a pool's hard reserve, each bones.reserve_park.look_s".into(),
        body: Box::new(Tick { pass: watch, setting, look_key: "bones.reserve_park.look_s", look_default: 60.0, fold }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn test_setting(extra: Vec<(&'static str, Value)>) -> Setting {
        let mut map = BTreeMap::new();
        map.insert("capacity.hard_reserve", json!(["glm=15"]));
        map.insert("capacity.provider_families", json!([]));
        map.insert("planner.modes_ledger", json!(".state/capacity-modes.jsonl"));
        for (k, v) in extra {
            map.insert(k, v);
        }
        Arc::new(move |k: &str| map.get(k).cloned().unwrap_or(Value::Null))
    }

    /// Phase 6 tooth: `reservepark::readings` must follow `capacity-modes.jsonl` incrementally
    /// instead of re-reading the entire multi-MB ledger from byte 0 every 60s, while preserving
    /// mode transitions, family remapping, rotation/truncation reset, and corrupt-row errors.
    #[test]
    fn incremental_modes_ledger_reads_delta_and_preserves_exact_semantics() {
        let dir = std::env::temp_dir().join(format!(
            "g5-p6-reservepark-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let state_dir = dir.join(".state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let ledger = state_dir.join("capacity-modes.jsonl");
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&ledger).unwrap());
            let pad = "p".repeat(300);
            for i in 0..10_000usize {
                let row = json!({
                    "family": "glm",
                    "pool": "glm-main",
                    "mode": "GREEN",
                    "why": format!("ok {i} {pad}"),
                });
                writeln!(w, "{row}").unwrap();
            }
            w.flush().unwrap();
        }
        let ledger_bytes = std::fs::metadata(&ledger).unwrap().len();
        assert!(ledger_bytes > 3 * 1024 * 1024, "fixture must be > 3 MiB: {ledger_bytes}");

        let s = test_setting(vec![]);
        let r0 = readings(&dir, &s).unwrap();
        assert_eq!(r0["glm"].0, "ROOM");

        // 10 steady-state reads (unchanged + incremental appends transitioning ROOM -> RESERVED -> ROOM).
        #[cfg(target_os = "linux")]
        let b0 = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");

        for step in 0..10usize {
            if step == 3 {
                let mut f = OpenOptions::new().append(true).open(&ledger).unwrap();
                let row = json!({"family": "glm", "pool": "glm-main", "mode": "RESERVED", "why": "at 14%"});
                writeln!(f, "{row}").unwrap();
            } else if step == 7 {
                let mut f = OpenOptions::new().append(true).open(&ledger).unwrap();
                let row = json!({"family": "glm", "pool": "glm-main", "mode": "GREEN", "why": "recovered 40%"});
                writeln!(f, "{row}").unwrap();
            }
            let got = readings(&dir, &s).unwrap();
            let want = if (3..7).contains(&step) { "RESERVED" } else { "ROOM" };
            assert_eq!(got["glm"].0, want, "step {step}: {got:?}");
        }

        #[cfg(target_os = "linux")]
        {
            let delta = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(b0);
            eprintln!(
                "AB_RESERVE_PARK: ledger_bytes={ledger_bytes} 10_reads_rchar={delta} B (baseline ~{} B)",
                ledger_bytes * 10
            );
            assert!(
                delta < 256 * 1024,
                "10 reserve-park reads over {ledger_bytes} B ledger read {delta} B (expected < 256 KiB)"
            );
        }

        // Heap census reports the bounded follower cache.
        let entry = crate::census_row::of("seats.reservepark.modes_ledger", crate::heap_census);
        assert!(entry.entries >= 1 && entry.bound == Some(MODES_CACHE_MAX_PATHS));

        // Truncation/rewrite must reset and reflect the new content.
        let fresh = json!({"family": "glm", "pool": "glm-main", "mode": "RESERVED", "why": "fresh"});
        std::fs::write(&ledger, format!("{fresh}\n")).unwrap();
        assert_eq!(readings(&dir, &s).unwrap()["glm"].0, "RESERVED");

        // Corrupt appended row must error and stay errored until repaired.
        {
            let mut f = OpenOptions::new().append(true).open(&ledger).unwrap();
            writeln!(f, "{{not-valid-json").unwrap();
        }
        assert!(readings(&dir, &s).is_err(), "corrupt ledger row must return Err");
        assert!(readings(&dir, &s).is_err(), "corrupt ledger row must stay Err on repeat call");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn watch_scratch(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "g5-reservepark-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("g/.state")).unwrap();
        std::fs::create_dir_all(base.join("s/seats")).unwrap();
        base
    }

    fn unread_watch(base: &Path, page_target: &str, tell: Option<crate::bodies::Tell>) -> Watch {
        let setting = test_setting(vec![
            ("bones.reserve_park.enabled", json!(true)),
            ("capacity.hard_reserve", json!(["zai=15"])),
            ("capacity.hard_reserve_page", json!(page_target)),
        ]);
        let seams = Seams { setting, relaunch: None, tell, rows: None, lands: None, stood_down: None };
        let readings = Box::new(|| {
            Ok(BTreeMap::from([(
                "zai".to_owned(),
                ("UNREAD".to_owned(), "no capacity-modes row names it".to_owned(), None),
            )]))
        });
        Watch {
            duty: Arc::new(SeatsDuty::new(&base.join("g"), &base.join("s"), None)),
            seams,
            readings,
            gates: None,
            left: None,
            why: None,
        }
    }

    #[test]
    fn empty_hard_reserve_page_with_unread_meter_leaves_watch_healthy() {
        for raw_target in ["", "   "] {
            let base = watch_scratch("empty-page");
            let calls: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
            let c = Arc::clone(&calls);
            let tell: crate::bodies::Tell = Arc::new(move |to, msg, key| {
                c.lock().unwrap().push((to.to_owned(), msg.to_owned(), key.to_owned()));
                Ok(())
            });
            let mut watch = unread_watch(&base, raw_target, Some(tell));
            let _ = watch.tick(1000.0);
            assert!(
                watch.why().is_none(),
                "empty/blank capacity.hard_reserve_page ({raw_target:?}) must not fail the pass: {:?}",
                watch.why()
            );
            assert!(calls.lock().unwrap().is_empty(), "empty page target must not invoke tell");
            let rec: Value = serde_json::from_str(
                &std::fs::read_to_string(base.join("g/.state").join(RECORD)).unwrap(),
            )
            .unwrap();
            assert_eq!(rec["unread"]["zai"], json!(1000.0), "unread episode stays recorded: {rec}");

            // Same with tell: None (catalog default in tests/unbound front).
            let mut unbound = unread_watch(&base, raw_target, None);
            let _ = unbound.tick(1060.0);
            assert!(
                unbound.why().is_none(),
                "empty capacity.hard_reserve_page with tell: None must stay healthy: {:?}",
                unbound.why()
            );
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn non_empty_hard_reserve_page_without_delivery_fails_closed() {
        let base = watch_scratch("missing-tell");
        let mut watch = unread_watch(&base, "lead-seat", None);
        let _ = watch.tick(1000.0);
        let why = watch
            .why()
            .expect("non-empty capacity.hard_reserve_page with no tell bound must fail closed");
        assert!(why.contains("lead-seat") && why.contains("no delivery bound"), "unexpected why: {why}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn non_empty_hard_reserve_page_delivers_and_surfaces_delivery_errors() {
        let base = watch_scratch("deliver-tell");
        let calls: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
        let c = Arc::clone(&calls);
        let tell: crate::bodies::Tell = Arc::new(move |to, msg, key| {
            c.lock().unwrap().push((to.to_owned(), msg.to_owned(), key.to_owned()));
            Ok(())
        });
        let mut watch = unread_watch(&base, "lead-seat", Some(tell));
        let _ = watch.tick(1000.0);
        assert!(watch.why().is_none(), "clean delivery must leave watch healthy: {:?}", watch.why());
        let delivered = calls.lock().unwrap();
        assert_eq!(delivered.len(), 1, "expected 1 page: {delivered:?}");
        assert_eq!(delivered[0].0, "lead-seat");
        assert!(delivered[0].1.contains("[hard reserve zai]") && delivered[0].1.contains("no capacity-modes row names it"));
        assert_eq!(delivered[0].2, "hard-reserve/zai/unread@1000");
        drop(delivered);

        let err_tell: crate::bodies::Tell = Arc::new(|_, _, _| Err("socket closed".into()));
        let mut failing = unread_watch(&base, "lead-seat", Some(err_tell));
        let _ = failing.tick(1060.0);
        let why = failing.why().expect("delivery failure must still fail closed");
        assert!(why.contains("page to lead-seat not delivered (socket closed)"), "unexpected why: {why}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tick_and_readings_resolve_provider_families_once_across_many_seats() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let base = watch_scratch("setting-once");
        let ledger = base.join("g/.state/capacity-modes.jsonl");
        std::fs::write(
            &ledger,
            format!("{}\n", json!({"family": "zai-alias", "pool": "zai-main", "mode": "GREEN", "why": "ok"})),
        )
        .unwrap();
        for i in 0..80 {
            let rec = json!({"seat": format!("seat-{i:03}"), "family": "zai-alias", "project": "p"});
            std::fs::write(base.join(format!("s/seats/seat-{i:03}.json")), rec.to_string()).unwrap();
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let setting: Setting = Arc::new(move |k: &str| {
            counter.fetch_add(1, Ordering::Relaxed);
            match k {
                "bones.reserve_park.enabled" => json!(true),
                "capacity.hard_reserve" => json!(["zai=15"]),
                "capacity.provider_families" => json!(["zai-alias=zai"]),
                "planner.modes_ledger" => json!(".state/capacity-modes.jsonl"),
                _ => Value::Null,
            }
        });
        let got = readings(&base.join("g"), &setting).unwrap();
        assert_eq!(got["zai"].0, "ROOM");
        let after_readings = calls.load(Ordering::Relaxed);
        assert!(after_readings <= 4, "readings must not re-fold settings per entry: {after_readings}");

        let seams = Seams { setting: Arc::clone(&setting), relaunch: None, tell: None, rows: None, lands: None, stood_down: None };
        let g = base.join("g");
        let s_read = Arc::clone(&setting);
        let mut watch = Watch {
            duty: Arc::new(SeatsDuty::new(&g, &base.join("s"), None)),
            seams,
            readings: Box::new(move || readings(&g, &s_read)),
            gates: None,
            left: None,
            why: None,
        };
        let before_tick = calls.load(Ordering::Relaxed);
        let emitted = watch.tick(1000.0);
        let tick_calls = calls.load(Ordering::Relaxed) - before_tick;
        assert!(emitted.is_empty() && watch.why().is_none(), "unexpected tick result: {emitted:?} {:?}", watch.why());
        assert!(
            tick_calls <= 8,
            "tick over 80 seats must not invoke setting per seat/family pair: {tick_calls}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
