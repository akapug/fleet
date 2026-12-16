//! The kernel source that parks the seats of a pool at its HARD reserve, and ends that park when a reading shows room
//! (gen3 fleetd/bones/reservepark.py, mounted at :285 as `Tick("reserve-park", bones.reserve_park.look_s)`).
//!
//! THE CLASS (Ember 2026-11-23, the Z.ai GLM Coding Plan). A plan another owner's agent also lives on carries a share that
//! is never ours to draw: `capacity.hard_reserve` (`family=PCT`). The burn modes cut lanes to zero at it, but zero CHILD
//! lanes still leaves the seat's own turn drawing. So at or under the reserve every seat that spends the pool RESTS here,
//! through the one rest writer `fleet seat rest` and the owner's door use (`wake::rest`); when a reading shows the pool
//! above its reserve again, the rest THIS consumer wrote is ended and the seat relaunched.
//!
//! AN UNREAD METER IS NEVER ROOM. A pool whose reading is UNKNOWN ends no park; a seat already parked stays parked, and the
//! seat named in `capacity.hard_reserve_page` is paged once per unread episode.
//!
//! WHAT IS NEVER DONE. Another hand's rest is never written over and never ended (`ours`). The consumer's own record,
//! `<fleet global>/.state/reserve-park.json`, names each seat it parked and the family that parked it, so a restart
//! re-derives the same plan and never rests twice or ends a stranger's rest. `fleet q reserve-park` reads the projection.
//!
//! THE READING. gen3 reads each hard-reserve family's pools itself (`capacity._pools` + `reserve_state`). In gen5 the pools
//! are the planner's (duty 10), whose verdict per family is the modes ledger (`planner.modes_ledger`, gen3's
//! `<state>/capacity-modes.jsonl`): its newest row per family names RESERVED at the reserve (gen5 modes.rs `reserve`, the
//! same `capacity.hard_reserve` + `capacity.hard_reserve_margin_pct` rule), UNKNOWN when the pool did not read (UNREAD
//! here), any other mode above it (ROOM). A family with no row is UNREAD, never room.
//!
//! NOT BOUND IN GEN5 YET, and said: the shared at-rest door that ends the parked seat's turn (gen3 `restlive.at_rest` with
//! `interrupt=True`, an Escape then the freezer) needs a pane host; each park event says `at_rest` "no seat domain is bound
//! here, so the rest record alone holds this seat", gen3's own unbound answer.

use crate::bodies::{family_word, on, read_record, text, words, keep_record, Emitted, Pass, Seams, Setting, Tick};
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

/// One family's reading: RESERVED, ROOM or UNREAD, and why.
pub type Readings = BTreeMap<String, (String, String)>;

pub fn because(family: &str, why: &str) -> String {
    format!("hard reserve {family}: {}", why.split_whitespace().collect::<Vec<_>>().join(" ")).chars().take(400).collect()
}

/// Is `rec` a rest this consumer wrote (and no one else's)?
pub fn ours(rec: &RestRecord) -> bool {
    rec.by == BY && rec.because.starts_with("hard reserve ")
}

/// Did another hand end THIS park (gen3 `_waived`): our rest for `entry`, ended by someone not this consumer at or after
/// the park began. Then the seat runs on that hand's word until the reserve episode ends.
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
    Forget,
    Hold,
}

pub type Step = (Act, String, String, String);

/// What to do this pass (gen3 `plan`, PURE): the steps and the families to page as unread. `states` is each hard-reserve
/// family's reading, `seats` every seat record, `rested` what this consumer parked (`{seat: {family, at}}`), `current(seat)`
/// the seat's rest record as the three-way reader answers it, `spends(seat, family)` whether the seat draws that pool.
///
/// A REST THAT IS OVER IS NO PARK (11-26): the file keeps an ended rest, and a plan that read any record of ours as live
/// adopted a park nobody held. A RESERVED family rests every seat that holds no live rest, unless another hand ended this
/// very park (`waived`).
pub fn plan(states: &Readings, seats: &[SeatRow], rested: &Map<String, Value>, current: &dyn Fn(&str) -> Reader<RestRecord>,
            now: f64, spends: &dyn Fn(&SeatRow, &str) -> bool) -> (Vec<Step>, Vec<(String, String)>) {
    let (mut steps, mut pages) = (Vec::new(), Vec::new());
    let hold_why = |why: &str, park: &str| format!("its rest record does not read ({why}): {park}");
    for (family, (state, why)) in states {
        if state == "UNREAD" {
            pages.push((family.clone(), why.clone()));
            continue;
        }
        for seat in seats.iter().filter(|s| spends(s, family)) {
            let name = &seat.name;
            let rec = match current(name) {
                Reader::Unknown(unread) => {
                    steps.push((Act::Hold, name.clone(), family.clone(), hold_why(&unread, "nothing is parked over it, ended or forgotten")));
                    continue;
                }
                Reader::Read(r) => Some(r),
                Reader::Absent => None,
            };
            let live = rec.as_ref().filter(|r| !rest::over(r, now));
            let entry = rested.get(name);
            if state == "RESERVED" {
                if live.is_none() && !waived(rec.as_ref(), entry) {
                    steps.push((Act::Rest, name.clone(), family.clone(), why.clone()));
                } else if live.is_some_and(ours) && entry.is_none() {
                    steps.push((Act::Adopt, name.clone(), family.clone(), why.clone()));
                }
            } else if state == "ROOM" && entry.and_then(|e| e.get("family")).and_then(Value::as_str) == Some(family.as_str()) {
                let act = if live.is_some_and(ours) { Act::End } else { Act::Forget };
                steps.push((act, name.clone(), family.clone(), why.clone()));
            }
        }
    }
    let known: BTreeSet<&str> = seats.iter().map(|s| s.name.as_str()).collect();
    for (name, entry) in rested {
        let family = entry.get("family").and_then(Value::as_str).unwrap_or("").to_owned();
        if !states.contains_key(&family) {
            // The family keeps no hard reserve any more (the setting changed): our park ends with it.
            match current(name) {
                Reader::Unknown(unread) => steps.push((Act::Hold, name.clone(), family, hold_why(&unread, "its park is neither ended nor forgotten"))),
                got => {
                    let live = match &got { Reader::Read(r) if !rest::over(r, now) => Some(r), _ => None };
                    let act = if live.is_some_and(ours) { Act::End } else { Act::Forget };
                    let why = format!("{family} keeps no hard reserve now");
                    steps.push((act, name.clone(), family, why));
                }
            }
        } else if !known.contains(name.as_str()) {
            steps.push((Act::Forget, name.clone(), family, "the seat has no record".into()));
        }
    }
    (steps, pages)
}

/// The hard reserve a family keeps (`capacity.hard_reserve` `family=PCT` through `capacity.provider_families`), or None.
pub fn hard_reserve(family: &str, s: &Setting) -> Option<f64> {
    let want = family_word(family, s);
    words(s, "capacity.hard_reserve").iter().find_map(|w| {
        let (head, value) = w.split_once('=')?;
        (family_word(head.trim(), s) == want).then(|| value.trim().parse::<f64>().ok()).flatten().filter(|p| (0.0..=100.0).contains(p))
    })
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

/// Each hard-reserve family's reading from the planner's modes ledger (module doc, THE READING). Err: the ledger did not
/// read, so every family is unknown and nothing is planned (gen3: nothing read is nothing done).
pub fn readings(global: &Path, s: &Setting) -> Result<Readings, String> {
    let mut out = Readings::new();
    for w in words(s, "capacity.hard_reserve") {
        let family = w.split_once('=').map_or("", |(f, _)| f.trim()).to_owned();
        if !family.is_empty() && hard_reserve(&family, s).is_some() {
            out.insert(family.clone(), ("UNREAD".into(), format!("no pool of {family} read (no capacity-modes row names it)")));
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
        let canon = family_word(&raw_family, s);
        if last.get(&canon).is_none_or(|(prev_seq, _)| seq >= *prev_seq) {
            last.insert(canon, (seq, row));
        }
    }
    for (family, reading) in out.iter_mut() {
        let Some((_, row)) = last.get(&family_word(family, s)) else { continue };
        let mode = row.get("mode").and_then(Value::as_str).unwrap_or("UNKNOWN");
        let why = row.get("why").and_then(Value::as_str).unwrap_or("");
        let pool = row.get("pool").and_then(Value::as_str).unwrap_or(family);
        *reading = match mode {
            "RESERVED" => ("RESERVED".into(), format!("{pool}: {why}")),
            "UNKNOWN" => ("UNREAD".into(), format!("{pool}: its meter did not read ({why}); a hard reserve never assumes room")),
            other => ("ROOM".into(), format!("{pool}: mode {other}, above its hard reserve")),
        };
    }
    Ok(out)
}

pub struct Watch {
    pub duty: Arc<SeatsDuty>,
    pub seams: Seams,
    /// The readings (module doc); a test binds its own.
    pub readings: Box<dyn Fn() -> Result<Readings, String> + Send>,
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
            let Ok(Some(rec)) = register.get_map(&name) else { continue };
            if rec.get("error").is_some_and(|v| !v.is_null()) || rec.get("archived").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let field = |k: &str| rec.get(k).and_then(Value::as_str).map(str::to_owned);
            out.push(SeatRow { name, family: field("family"), project: field("project") });
        }
        Ok(out)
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
        let s = self.seams.setting.clone();
        if !on(&s, "bones.reserve_park.enabled") {
            self.why = None;
            return Vec::new();
        }
        let read = self.record().and_then(|r| Ok((r, (self.readings)()?, self.seats()?)));
        let ((mut rested, mut unread), states, seats) = match read {
            Ok(got) => got,
            Err(e) => {
                self.why = Some(format!("reserve park did not read: {e}"));
                return Vec::new();
            }
        };
        let global = self.duty.fleet_global().to_path_buf();
        let current = |seat: &str| crate::wake::read::rest_record(&global, seat);
        let spends = |seat: &SeatRow, family: &str| seat.family.as_deref().is_some_and(|f| family_word(f, &s) == family_word(family, &s));
        let (steps, pages) = plan(&states, &seats, &rested, &current, now, &spends);
        let (mut out, mut whys) = (Vec::new(), Vec::new());
        let paged: BTreeSet<String> = pages.iter().map(|p| p.0.clone()).collect();
        for (family, why) in &pages {
            let since = unread.entry(family.clone()).or_insert(json!(now)).as_f64().unwrap_or(now);
            let said = format!("its meter did not read ({why}). A hard reserve never assumes room: parked seats stay parked; \
                                unparked seats run at their declared width. Check the pool's meter.");
            whys.extend(self.page(family, &said, &format!("hard-reserve/{family}/unread@{}", since as i64)));
        }
        unread.retain(|f, _| paged.contains(f));
        for (act, seat, family, why) in steps {
            match act {
                Act::Hold => whys.push(format!("{seat} held: {why}")),
                Act::Forget => {
                    rested.remove(&seat);
                }
                Act::Adopt => {
                    rested.insert(seat, json!({"family": family, "at": now}));
                }
                Act::Rest => match rest::mark(&global, &seat, &because(&family, &why), BY, ROLE, None, now) {
                    Err(e) => whys.push(format!("{seat} not parked: {e}")),
                    Ok(rec) => {
                        rested.insert(seat.clone(), json!({"family": family, "at": rec.at}));
                        out.push(("seat.reserve_parked".into(), format!("{seat}@{}", now as i64),
                                  json!({"seat": seat, "family": family, "action": "rest", "why": why,
                                         "at_rest": {"outcome": null, "said": UNBOUND_AT_REST}})));
                        whys.extend(self.page(&family, &format!("{seat} parked: {why}"),
                                              &format!("hard-reserve/{family}/park/{seat}@{}", now as i64)));
                    }
                },
                Act::End => match rest::end(&global, &seat, BY, ROLE, Some(&because(&family, &why)), now) {
                    Err(e) => whys.push(format!("{seat}'s park not ended: {e}")),
                    Ok(_) => {
                        rested.remove(&seat);
                        out.push(("seat.reserve_parked".into(), format!("{seat}@{}", now as i64),
                                  json!({"seat": seat, "family": family, "action": "end", "why": why})));
                        let (rc, line) = self.seams.relaunch(&seat, &[]);
                        if rc.is_some_and(|rc| rc != 0) {
                            whys.push(format!("{seat} woken by no relaunch: {line}"));
                        }
                    }
                },
            }
        }
        if let Err(e) = keep_record(&self.path(), &json!({"v": 1, "seats": rested, "unread": unread})) {
            whys.push(format!("record not written ({e})"));
        }
        self.why = (!whys.is_empty()).then(|| whys.join("; "));
        out
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}

fn query(state: &ReserveParkState, _args: &[String], _now: f64) -> Vec<String> {
    state.query()
}

/// Mount the reserve park's Tick and `fleet q reserve-park` (gen3 `mount`).
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    let state = Arc::new(Mutex::new(ReserveParkState::default()));
    crate::bodies::project(bones, "reserve-park", "seats parked at their pool's hard reserve until a reading shows room (capacity.hard_reserve)",
                           Arc::clone(&state), query)?;
    let (global, setting) = (duty.fleet_global().to_path_buf(), seams.setting.clone());
    let readings = Box::new(move || readings(&global, &setting));
    let watch = Watch { duty, seams: seams.clone(), readings, why: None };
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

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .unwrap()
    }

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
        let b0 = thread_rchar();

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
            let delta = thread_rchar().saturating_sub(b0);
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
        let hc = crate::heap_census();
        let entry = hc
            .iter()
            .find(|r| r.owner == "seats.reservepark.modes_ledger")
            .expect("heap_census must report seats.reservepark.modes_ledger");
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
        let seams = Seams { setting, relaunch: None, tell, rows: None };
        let readings = Box::new(|| {
            Ok(BTreeMap::from([(
                "zai".to_owned(),
                ("UNREAD".to_owned(), "no capacity-modes row names it".to_owned()),
            )]))
        });
        Watch {
            duty: Arc::new(SeatsDuty::new(&base.join("g"), &base.join("s"), None)),
            seams,
            readings,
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
}
