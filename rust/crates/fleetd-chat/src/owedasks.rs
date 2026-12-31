//! An [ACT] ask or a meeting invite this seat never answered, said again at its tool boundary. Which asks stand open is
//! [`crate::owedindex`]'s to say; this file keeps one ledger per seat, `<chat>/state/owedask/owed.<slug>`, of what it needs
//! to remind: each open ask with when it was last told, `gaps` (what the index could not read), `since` (the seat's first
//! look: what was asked before it is history, never owed) and `scanned` (the last look).
//!
//!  - [`due`] reads the ledger as the last look left it: the unread-source UNKNOWN line, then each ask past its
//!    30-minute wait and its last telling that is not answered, and whether a look is owed (`stale`).
//!  - [`work`] is the after-answer pass under the seat's ledger lock: the told marks of the asks the note said, and a
//!    [`refresh`] when the ledger read stale. The lock is waited for at most `chat.owed_ask_lock_wait_s`; past it the pass
//!    does nothing, the ledger stays stale and the seat's next boundary owes the look again.
//!
//! An ask the index no longer lists goes when its row still stands in its room (it is answered) or its answer is known. One
//! whose room would not read, or whose row is gone from its room, is kept to `chat.owed_ask_horizon_s` and said as UNKNOWN;
//! one put to this seat in another seat's lane is kept until this seat answers it.

use crate::names::{canonical, clip, row_text};
use crate::owedindex::{self, Query};
use crate::pending::{commit_key, epoch, is_ask, AckMap};
use crate::render::{launder, py_str, truthy};
use crate::store::{slug, ChatStore, DM_PREFIX};
use fleetd_infra::fs::LockGuard;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const FAMILY: &str = "owedask";

/// `names.MAX_BYTES`: an ask's text is kept, and a span or id said, clipped to this.
const MAX_BYTES: usize = 200;
const OWED_CACHE_MAX: usize = 256;
const OWED_GATE_CACHE_MAX: usize = 256;

type Acks = AckMap;
type GateRowEntry = (u64, crate::statkey::Stamp, Option<Arc<Map<String, Value>>>);

#[derive(Default)]
struct GateRowCache {
    tick: u64,
    entries: HashMap<(PathBuf, String), GateRowEntry>,
}

impl GateRowCache {
    fn get_settled(
        &mut self,
        path: &Path,
        aid: &str,
        stamp: crate::statkey::Stamp,
    ) -> Option<Option<Arc<Map<String, Value>>>> {
        let key = (path.to_path_buf(), aid.to_owned());
        let entry = self.entries.get_mut(&key)?;
        if entry.1 != stamp {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        entry.0 = self.tick;
        Some(entry.2.clone())
    }

    fn put_settled(
        &mut self,
        path: PathBuf,
        aid: String,
        stamp: crate::statkey::Stamp,
        row: Option<Arc<Map<String, Value>>>,
    ) {
        let key = (path, aid);
        if !self.entries.contains_key(&key) && self.entries.len() >= OWED_GATE_CACHE_MAX {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (t, _, _))| *t)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(key, (self.tick, stamp, row));
    }
}

static OWED_CACHE: OnceLock<crate::statkey::StatCache<Arc<Map<String, Value>>>> = OnceLock::new();
static OWED_GATE_ROW_CACHE: OnceLock<Mutex<GateRowCache>> = OnceLock::new();

fn owed_cache() -> &'static crate::statkey::StatCache<Arc<Map<String, Value>>> {
    OWED_CACHE.get_or_init(|| crate::statkey::StatCache::with_cap(OWED_CACHE_MAX))
}

fn gate_row_cache() -> &'static Mutex<GateRowCache> {
    OWED_GATE_ROW_CACHE.get_or_init(Default::default)
}

/// The ask's own row, as its room holds it now: Ok(None) when the room no longer does, Err when the room would not read.
fn gate_row_cached(
    store: &ChatStore,
    room: &str,
    aid: &str,
) -> Result<Option<Arc<Map<String, Value>>>, String> {
    let path = store.room_path(room);
    let before = crate::statkey::settled(&path);
    if let Some(stamp) = before {
        if let Some(hit) = gate_row_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_settled(&path, aid, stamp)
        {
            return Ok(hit);
        }
    }
    let found = crate::span_index::find_first_obj_by_id_fast(store, room, aid)
        .map_err(|e| e.to_string())?
        .map(Arc::new);
    if let Some(stamp) = before {
        if crate::statkey::settled(&path) == Some(stamp) {
            gate_row_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put_settled(path, aid.to_owned(), stamp, found.clone());
        }
    }
    Ok(found)
}

fn empty_owed_doc() -> Arc<Map<String, Value>> {
    static EMPTY: OnceLock<Arc<Map<String, Value>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Map::new())))
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub after_s: i64,
    pub seen_after_s: i64,
    pub horizon_s: i64,
    pub scan_every_s: i64,
    pub lock_wait_s: f64,
}

impl Settings {
    /// The chat store's own settings.
    pub fn of(_store: &ChatStore) -> Self {
        const OWED_ASK_AFTER_S: i64 = 1_800;
        const OWED_ASK_SEEN_AFTER_S: i64 = 7_200;
        const OWED_ASK_HORIZON_S: i64 = 86_400;
        const OWED_ASK_SCAN_EVERY_S: i64 = 60;
        const OWED_ASK_LOCK_WAIT_S: f64 = 2.0;
        Self {
            after_s: OWED_ASK_AFTER_S,
            seen_after_s: OWED_ASK_SEEN_AFTER_S,
            horizon_s: OWED_ASK_HORIZON_S,
            scan_every_s: OWED_ASK_SCAN_EVERY_S,
            lock_wait_s: OWED_ASK_LOCK_WAIT_S,
        }
    }
}

/// `_path(seat, kind)`: `<chat>/state/owedask/<kind>.<slug>`.
pub fn ledger_path(store: &ChatStore, seat: &str, kind: &str) -> PathBuf {
    store.state_path(FAMILY, &format!("{kind}.{}", slug(seat)))
}

type LedgerFile = (Map<String, Value>, fs::Metadata);

/// `_load` / `load_shared` core: open O_NOFOLLOW, verify regular/dir, read and parse JSON object.
fn read_ledger(path: &Path) -> Result<Option<LedgerFile>, String> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    let mut fh = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("OSError: {e}")),
    };
    let meta = fh.metadata().map_err(|e| format!("OSError: {e}"))?;
    if !meta.file_type().is_file() && !meta.is_dir() {
        return Err("OSError: owed state is not a regular file".to_string());
    }
    let mut bytes = Vec::new();
    fh.read_to_end(&mut bytes).map_err(|e| format!("OSError: {e}"))?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => Ok(Some((m, meta))),
        Ok(_) => Err("ValueError: owed state is not an object".to_string()),
        Err(e) => Err(format!("JSONDecodeError: {e}")),
    }
}

/// `_load` (uncached): a missing file is `{}`; an unreadable or non-object one is an error (its raise), never empty.
fn load(path: &Path) -> Result<Map<String, Value>, String> {
    Ok(read_ledger(path)?.map_or_else(Map::new, |(m, _)| m))
}

/// Settled `statkey`-validated + inode-verified write-through shared view of a ledger. Never caches absence, errors, symlinks, or external racy writes; opens `O_NOFOLLOW` and never
/// holds the cache lock across I/O.
fn load_shared(path: &Path) -> Result<Arc<Map<String, Value>>, String> {
    let cache = owed_cache();
    let pre_meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            cache.remove(path);
            return Ok(empty_owed_doc());
        }
        Err(e) => return Err(format!("OSError: {e}")),
    };
    if pre_meta.file_type().is_file() {
        if let Some(stamp) = crate::statkey::checked_stamp_of(&pre_meta) {
            let settled = crate::statkey::is_settled(stamp);
            if let Some(doc) = cache.get(path, stamp, settled) {
                return Ok(doc);
            }
        }
    } else {
        cache.remove(path);
    }
    let Some((m, meta)) = read_ledger(path)? else {
        cache.remove(path);
        return Ok(empty_owed_doc());
    };
    let doc = Arc::new(m);
    if let Some(stamp) = crate::pending::settled_regular_stamp(&meta) {
        cache.put_settled(path.to_path_buf(), stamp, Arc::clone(&doc));
    }
    Ok(doc)
}

/// `_save`: `json.dumps(data, sort_keys=True)`, written whole and renamed over (folder 0700).
/// Populates the inode-verified write-through cache so immediate `PostToolUse` `due()` and `work()` reads within the
/// 2 s racy window serve from memory. Writers publish by atomic replacement under the seat lock.
fn save(path: &Path, data: &Map<String, Value>) -> Result<(), String> {
    let dir = path.parent().ok_or("owedasks.save: no directory")?;
    make_dir(dir).map_err(|e| format!("owedasks.save.mkdir: {e}"))?;
    let text = fleetd_infra::pyjson::dumps_spaced(&fleetd_infra::pyjson::PyJson::from(&Value::Object(data.clone())));
    let ino = crate::store::atomic_write_ino(path, text.as_bytes()).map_err(|e| format!("owedasks.save: {e}"))?;
    owed_cache().put_written(path, Arc::new(data.clone()), ino, text.len() as u64);
    Ok(())
}

fn make_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// `float(v or 0)`: None for a value `float()` would refuse.
fn float_or_zero(v: Option<&Value>) -> Option<f64> {
    match v {
        None => Some(0.0),
        Some(v) if !truthy(Some(v)) => Some(0.0),
        Some(Value::Bool(true)) => Some(1.0),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn str_of(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

/// `(state.get(field) or {}).items()`: a truthy non-object is corrupt, not an empty ledger.
fn ledger_map<'a>(state: &'a Map<String, Value>, field: &str) -> Result<Option<&'a Map<String, Value>>, String> {
    match state.get(field) {
        Some(Value::Object(entries)) => Ok(Some(entries)),
        Some(v) if truthy(Some(v)) => Err(format!("AttributeError: owed state's {field} is not an object")),
        _ => Ok(None),
    }
}

fn triple(v: Option<&Value>) -> Option<[u64; 3]> {
    let Some(Value::Array(a)) = v else { return None };
    let [dev, ino, end] = a.as_slice() else { return None };
    Some([dev.as_u64()?, ino.as_u64()?, end.as_u64()?])
}

fn with_aliases(store: &ChatStore, seat: &str, names: &[String], now: i64) -> Vec<String> {
    let mut out = names.to_vec();
    for alias in crate::roster::seat_all_aliases(store, seat, now) {
        if !alias.is_empty() && !out.iter().any(|n| n.eq_ignore_ascii_case(&alias)) {
            out.push(alias);
        }
    }
    out
}

/// An id that stands in a lane of the seat's own is asked there, and ends there.
fn own_copy(own_ids: &mut crate::span_index::RoomIdBatch<'_>, gate: &crate::ackop::AckGate<'_>, aid: &str) -> bool {
    gate.my_lanes.iter().any(|own| own_ids.has_row_id(own, aid).unwrap_or(false))
}

/// Whether an ask [`Query::LaneAsks`] found stands in another agent's DM lane alone: the reminder and `fleet chat pending`
/// both read it from there.
pub(crate) fn in_anothers_lane(
    own_ids: &mut crate::span_index::RoomIdBatch<'_>,
    store: &ChatStore,
    gate: &crate::ackop::AckGate<'_>,
    owe: &owedindex::OweMeta,
) -> bool {
    owe.room.starts_with(DM_PREFIX)
        && !crate::readop::dm_lane_allowed_for(store, &gate.my_lanes, &owe.room)
        && !own_copy(own_ids, gate, &owe.rid)
}

/// What one of `names` still owes, as the index holds it: the rows `fleet chat pending` counts from, with a reply, a naming answer, a verdict or an ack already taken off each asked seat alone.
fn open_to(
    store: &ChatStore,
    names: &[String],
    gate: &crate::ackop::AckGate<'_>,
    own_ids: &mut crate::span_index::RoomIdBatch<'_>,
    faults: &mut Vec<crate::pending::Fault>,
    mut keep_paged: impl FnMut(&owedindex::OweMeta) -> bool,
) -> Vec<owedindex::OweMeta> {
    let mine: BTreeSet<String> = names.iter().filter_map(|n| canonical(n)).collect();
    let mut to = mine.clone();
    to.extend(gate.my_lanes.iter().map(|lane| format!("room:{lane}")));
    let queries = [Query::To { names: to.clone(), only_from_fold: None }, Query::LaneAsks(mine)];
    let mut open = owedindex::query_batch_meta_with(store, &queries, false, false, faults);
    let mut paged = open.pop().unwrap_or_default();
    paged.retain(|o| keep_paged(o) && in_anothers_lane(own_ids, store, gate, o));
    let mut put = open.pop().unwrap_or_default();
    // A row to many stays open for the rest: it is this seat's only while the seat is still among them.
    put.retain(|o| o.to.iter().any(|t| to.contains(t)));
    put.extend(paged);
    put
}

/// The seat's look at the index: every ask or invite put to one of `names` that stands open, inside
/// `chat.owed_ask_horizon_s` and since the seat's first look, with the told mark the ledger held for it; and each ask the
/// ledger held whose answer nobody could read.
fn refresh(store: &ChatStore, seat: &str, names: &[String], state: &Map<String, Value>, now: f64, s: &Settings)
    -> Result<Map<String, Value>, String> {
    let names = with_aliases(store, seat, names, now as i64);
    let oldest = now - s.horizon_s as f64;
    // A ledger that keeps no `since` had read every row up to its last look.
    let since = float_or_zero(state.get("since").or_else(|| state.get("scanned"))).filter(|t| *t > 0.0).unwrap_or(now).floor();
    let empty = Map::new();
    let held = ledger_map(state, "asks")?.unwrap_or(&empty);
    let gate = crate::ackop::AckGate::for_seat(store, seat);
    let mut own_ids = crate::span_index::RoomIdBatch::new(store);
    let mut faults = Vec::new();
    let others = |room: &str| room.starts_with(DM_PREFIX) && !crate::readop::dm_lane_allowed_for(store, &gate.my_lanes, room);
    let open = open_to(store, &names, &gate, &mut own_ids, &mut faults, |o| {
        o.explicit_ask
            && !o.rid.is_empty()
            && o.ts_epoch.is_some_and(|at| {
                let at = at as f64;
                at >= oldest && (at >= since || held.get(&o.rid).and_then(Value::as_object).is_some())
            })
    });
    let listed = !faults.iter().any(|f| f.kind.ends_with("-namespace"));
    let mut gaps: BTreeSet<String> = faults.into_iter().filter(|f| !f.kind.ends_with("-namespace")).map(|f| f.r#where).collect();
    let mut asks = Map::new();
    let mut files = owedindex::OpenFiles::default();
    for owe in open.into_iter().filter(|o| o.explicit_ask && !o.rid.is_empty()) {
        if asks.contains_key(&owe.rid) {
            continue;
        }
        let Some(at) = owe.ts_epoch.map(|at| at as f64).filter(|at| *at >= oldest) else { continue };
        let was = held.get(&owe.rid).and_then(Value::as_object);
        let mut ask = match was.filter(|a| str_of(a.get("room")) == Some(owe.room.as_str())) {
            Some(same) => same.clone(),
            None if was.is_none() && at < since => continue,
            None => {
                let Ok(row) = owedindex::load_meta_row(store, &mut files, &owe) else {
                    gaps.insert(owe.room.clone());
                    continue;
                };
                let act = is_ask(&row, &names);
                if !(act || crate::inbox::is_invite(&row, &names)) || !gate.allows(&owe.room, &row) {
                    continue;
                }
                let mut a = Map::new();
                a.insert("room".to_string(), json!(owe.room));
                a.insert("from".to_string(), row.get("from").cloned().unwrap_or(Value::Null));
                a.insert("ts".to_string(), row.get("ts").cloned().unwrap_or(Value::Null));
                a.insert("text".to_string(), json!(row_text(str_of(row.get("text")).unwrap_or(""), Some(&owe.rid), MAX_BYTES)));
                a.insert("told".to_string(), was.and_then(|w| w.get("told")).cloned().unwrap_or_else(|| json!(0)));
                if !act {
                    a.insert("kind".to_string(), json!("invite"));
                }
                a
            }
        };
        ask.insert("spot".to_string(), json!([owe.dev, owe.ino, owe.end]));
        asks.insert(owe.rid.clone(), Value::Object(ask));
    }
    for (aid, ask) in held.iter().filter(|(aid, _)| !asks.contains_key(*aid)).collect::<Vec<_>>() {
        let Some(a) = ask.as_object().filter(|a| epoch(a.get("ts")).unwrap_or(0) as f64 >= oldest) else { continue };
        let room = text_or(a.get("room"), "");
        let kept = !listed || gaps.contains(&room) || match gate_row_cached(store, &room, aid) {
            Ok(Some(row)) if !others(&room) || own_copy(&mut own_ids, &gate, aid) || !gate.allows(&room, &row) => false,
            _ => !names.iter().any(|n| owedindex::answered(store, n, aid)),
        };
        if kept {
            asks.insert(aid.clone(), ask.clone());
        }
    }
    if !listed {
        gaps.insert("the room listing".to_string());
    }
    let mut next = Map::new();
    next.insert("asks".to_string(), Value::Object(asks));
    next.insert("gaps".to_string(), json!(gaps));
    next.insert("since".to_string(), json!(since));
    next.insert("scanned".to_string(), json!(now));
    Ok(next)
}

/// `_locked`: the seat's ledger lock, waited for at most `wait` seconds. Err past it, or when the file won't open, in words.
fn locked(store: &ChatStore, seat: &str, wait: f64) -> Result<LockGuard, String> {
    let path = ledger_path(store, seat, "lock");
    if let Some(parent) = path.parent() {
        make_dir(parent).map_err(|e| format!("its ledger folder {} would not be made ({e})", parent.display()))?;
    }
    let wait = if wait.is_finite() { wait.clamp(0.0, 60.0) } else { 0.0 };
    LockGuard::exclusive_until(&path, Instant::now() + fleetd_infra::time::safe_duration_secs(wait), Duration::from_millis(20))
        .map_err(|e| fleetd_infra::fs::lock_refusal(&path, &e, "its ledger lock was not had"))
}

/// One pass over the seat's ledger under its lock: a [`refresh`] when `scan_asked` and the ledger is
/// `chat.owed_ask_scan_every_s` old, then the told marks of `marks` (each id the ledger holds is told at `now`), the
/// ledger saved when either wrote. -> whether it looked. Err is a ledger that did not read or write, left as it was; a lock
/// not had in `chat.owed_ask_lock_wait_s` does nothing (a lost mark says its ask once more).
pub fn work(store: &ChatStore, seat: &str, names: &[String], marks: &[String], scan_asked: bool, now: f64, s: &Settings)
    -> Result<bool, String> {
    if seat.is_empty() || (marks.is_empty() && !scan_asked) {
        return Ok(false);
    }
    let Ok(_lock) = locked(store, seat, s.lock_wait_s) else {
        return Ok(false);
    };
    let path = ledger_path(store, seat, "owed");
    let shared = load_shared(&path)?;
    let scanned = float_or_zero(shared.get("scanned")).ok_or("ValueError: owed state's scanned is not a number")?;
    let looking = scan_asked && now - scanned >= s.scan_every_s as f64;
    if !looking && marks.is_empty() {
        return Ok(false);
    }
    let mut state = if looking { refresh(store, seat, names, &shared, now, s)? } else { (*shared).clone() };
    if let Some(Value::Object(asks)) = state.get_mut("asks") {
        for id in marks {
            if let Some(Value::Object(ask)) = asks.get_mut(id) {
                ask.insert("told".to_string(), json!(now));
            }
        }
    }
    save(&path, &state)?;
    Ok(looking)
}

/// `redact_ask(row_id, tombstone)`: replace any cached ask snippet for `row_id` across every seat's ledger with the tombstone, each under its seat's ledger lock.
pub fn redact_ask(store: &ChatStore, s: &Settings, row_id: &str, tombstone: &str) -> Result<(), String> {
    let dir = store.state_family_dir(FAMILY);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("the owed-ask ledgers did not list ({e})")),
    };
    let mut seats = Vec::new();
    let mut failed = Vec::new();
    for entry in entries {
        match entry.map(|e| e.file_name().into_string()) {
            Ok(Ok(name)) => {
                if let Some(seat) = name
                    .strip_prefix("owed.")
                    .filter(|s| {
                        !s.is_empty()
                            && !s.ends_with(".lock")
                            && !s.ends_with(".tmp")
                            && !s.starts_with("tmp.")
                            && !s.contains(".tmp.")
                    })
                {
                    seats.push(seat.to_string());
                }
            }
            Ok(Err(_)) => {}
            Err(e) => failed.push(format!("the owed-ask ledgers did not list whole ({e})")),
        }
    }
    for seat in seats {
        let _lock = match locked(store, &seat, s.lock_wait_s) {
            Ok(held) => held,
            Err(why) => {
                failed.push(format!("owed.{seat}: {why}"));
                continue;
            }
        };
        let path = dir.join(format!("owed.{seat}"));
        let scrubbed = load(&path).and_then(|mut state| {
            match state
                .get_mut("asks")
                .and_then(|a| a.get_mut(row_id))
                .and_then(Value::as_object_mut)
            {
                Some(ask) if ask.get("text").and_then(Value::as_str) != Some(tombstone) => {
                    ask.insert("text".to_string(), json!(tombstone));
                    save(&path, &state)
                }
                _ => Ok(()),
            }
        });
        if let Err(e) = scrubbed {
            failed.push(format!("owed.{seat}: {e}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// One room's ack map, `owedindex.ack_map(read.ack_acts(room))`: shared incrementally-maintained `Arc<AckMap>`
/// from `pending::ack_map_shared`, avoiding full `Vec<Row>` clones and `BTreeMap` rebuilds on every PostToolUse.
/// A fault `ack_map_shared` names returns an empty map, as `_acks` drops it.
fn ack_map(store: &ChatStore, room: &str) -> Arc<Acks> {
    crate::pending::ack_map_shared(store, room).0
}

/// `_acked(aid, room, names, sender)`: the seat (under any of its names) acked the ask, or its sender withdrew it.
fn acked(by: Option<crate::pending::AckTokens<'_>>, sender: Option<&Value>, names: &[String]) -> bool {
    let Some(by) = by.filter(|by| !by.is_empty()) else { return false };
    let withdrawn = match sender {
        None | Some(Value::Null) => by.iter().any(|t| t.is_some_and(|t| t.starts_with("withdrawn:"))),
        Some(sender) => str_of(Some(sender)).and_then(canonical).is_some_and(|c| by.contains_str(&format!("withdrawn:{c}"))),
    };
    withdrawn || names.iter().filter_map(|n| canonical(n)).any(|c| by.contains_str(&c))
}

/// `read._ROW_ID.fullmatch(aid)`: 8 to 64 lowercase hex digits.
fn row_id(aid: &str) -> bool {
    fleetd_infra::crypto::is_lower_hex_range(aid, 8, 64)
}

/// An invite to a meeting that has ended is not due: `meld::meeting_ended` reads the same lifecycle `fleet chat
/// meld status` reads, at the room and epoch the invite row stamped (its own `room=` when the kept text carries
/// the stamp, the ask's room otherwise). A room, epoch or seat part that cannot be read — and a live meeting —
/// keeps the reminder (fail-safe toward reminding). Asked only of an invite already due and unacked, never per
/// room scan.
pub(crate) fn invite_over(store: &ChatStore, seat: &str, text: &str, room: &str, now: f64) -> bool {
    let (room, epoch) = match crate::meld::invite_ref(text) {
        Some((e, r)) => (r, Some(e)),
        None => (room.to_owned(), None),
    };
    crate::meld::meeting_ended(store, &store.settings(), seat, &room, epoch, now as i64) == Some(true)
}

/// `"%s" % (v or default)` of a ledger field.
fn text_or(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(v) if truthy(Some(v)) => py_str(v),
        _ => default.to_string(),
    }
}

/// One due row: the ask's id (None for the unread-span line) and the line `due` words for it.
pub type DueRow = (Option<String>, String);

struct Engagement<'a> {
    store: &'a ChatStore,
    seat: &'a str,
    last_seen: Option<f64>,
    edge: Option<Option<f64>>,
    cursors: std::collections::HashMap<String, Option<(u64, u64, u64)>>,
    now: f64,
}

impl<'a> Engagement<'a> {
    fn new(store: &'a ChatStore, seat: &'a str, now: f64) -> Self {
        let (rows, _) = crate::roster::roster_checked_shared(store);
        let row = crate::roster::seat_row(seat, &rows);
        Self {
            store,
            seat,
            last_seen: crate::roster::last_seen(store, seat, row),
            edge: None,
            cursors: std::collections::HashMap::new(),
            now,
        }
    }

    /// Whether the seat has seen this ledger ask: its read cursor in the ask's room stands at or
    /// past the row's spot, or a presence beat postdates the row's ts (the consume_state "seen" rule).
    fn seen(&mut self, ask: &Map<String, Value>) -> bool {
        if let (Some(room), Some(spot)) = (str_of(ask.get("room")), triple(ask.get("spot"))) {
            let cur = self
                .cursors
                .entry(room.to_string())
                .or_insert_with(|| crate::wait::seen_through(self.store, room, self.seat));
            if let Some((dev, ino, off)) = *cur {
                if dev == spot[0] && ino == spot[1] && off >= spot[2] {
                    return true;
                }
            }
        }
        match (self.last_seen, epoch(ask.get("ts"))) {
            (Some(ls), Some(t)) => ls as i64 > t,
            _ => false,
        }
    }

    /// Seen, and the seat's own hook record dates work after the row's ts.
    fn engaged(&mut self, ask: &Map<String, Value>) -> bool {
        if !self.seen(ask) {
            return false;
        }
        let Some(ts) = epoch(ask.get("ts")) else { return false };
        self.edge
            .get_or_insert_with(|| crate::roster::seat_work_edge(self.store, self.seat, self.now))
            .is_some_and(|e| e > ts as f64)
    }
}

/// `due(seat, names, now, scan_first=False, report)`: the seat's due rows in `due`'s order and `report["stale"]` (whether a scan is owed).
pub fn due(store: &ChatStore, seat: &str, names: impl FnOnce() -> Vec<String>, now: f64, s: &Settings)
    -> Result<(Vec<DueRow>, bool), String> {
    let mut names = Some(names);
    let mut known: Vec<String> = Vec::new();
    let state = load_shared(&ledger_path(store, seat, "owed"))?;
    let scanned = float_or_zero(state.get("scanned")).ok_or("ValueError: owed state's scanned is not a number")?;
    let stale = now - scanned >= s.scan_every_s as f64;
    let after = s.after_s as f64;
    let mut out: Vec<DueRow> = Vec::new();
    if let Some(gaps) = state.get("gaps").filter(|g| truthy(Some(g))) {
        let spans: Vec<String> = match gaps {
            Value::Array(a) => a.iter().map(py_str).collect(),
            other => vec![py_str(other)],
        };
        out.push((None, format!("[fleet chat] UNKNOWN owed ask source: unread spans in {}. Obligations are retained, not cleared.",
            clip(&launder(&spans.join(", ")), MAX_BYTES))));
    }
    let empty = Map::new();
    let asks = ledger_map(&state, "asks")?.unwrap_or(&empty);
    let mut order: Vec<(&String, &Map<String, Value>)> = asks
        .iter()
        .map(|(aid, ask)| ask.as_object().map(|m| (aid, m)).ok_or("AttributeError: an owed ask is not an object"))
        .collect::<Result<_, _>>()?;
    order.sort_by_key(|(_, m)| m.get("ts").filter(|t| truthy(Some(t))).map(py_str).unwrap_or_default());
    let mut rooms: BTreeMap<String, Arc<Acks>> = BTreeMap::new();
    let mut ask_zone: Option<Arc<fleetd_infra::time::Zone>> = None;
    let mut engagement: Option<Engagement<'_>> = None;
    let mut ack_gate: Option<crate::ackop::AckGate<'_>> = None;
    let mut open = None;
    for (aid, ask) in order {
        let Some(at) = epoch(ask.get("ts")).map(|e| e as f64) else { continue };
        let told = float_or_zero(ask.get("told")).ok_or("ValueError: an owed ask's told is not a number")?;
        if now - told < after {
            continue;
        }
        let due_now = if str_of(ask.get("kind")) == Some("invite") {
            now >= at + after
        } else {
            crate::askdue::is_owed_at_lazy(
                &text_or(ask.get("text"), ""),
                at as i64,
                now,
                s.after_s,
                s.seen_after_s,
                || Arc::clone(ask_zone.get_or_insert_with(|| crate::askdue::zone(&store.settings().snapshot()))),
                || engagement.get_or_insert_with(|| Engagement::new(store, seat, now)).engaged(ask),
            )
        };
        if !due_now {
            continue;
        }
        let room = text_or(ask.get("room"), "");
        if let Some(read) = names.take() {
            known = with_aliases(store, seat, &read(), now as i64);
        }
        let by = rooms.entry(room.clone()).or_insert_with(|| ack_map(store, &room)).get(aid.as_str());
        if acked(by, ask.get("from"), &known) {
            continue;
        }
        // [`owedindex::ask_answered`] is the one judge of a row that ends the ask; `chat.pending` asks it too.
        let invite = str_of(ask.get("kind")) == Some("invite");
        let mut maybe = String::new();
        if invite {
            if invite_over(store, seat, str_of(ask.get("text")).unwrap_or_default(), &room, now) {
                continue;
            }
        } else if let Some(held) = crate::rows::held(store, &room) {
            let asker = str_of(ask.get("from")).unwrap_or_default();
            let acks = rooms.entry(room.clone()).or_insert_with(|| ack_map(store, &room));
            if owedindex::ask_answered(&held.rows, &room, seat, &known, asker, aid, commit_key(ask), acks) {
                continue;
            }
            if let Some(row) = owedindex::names_asker_after(&held.rows, seat, &known, asker, commit_key(ask)) {
                maybe = format!(". Maybe answered in {row}; ack it");
            }
        }
        let row = gate_row_cached(store, &room, aid);
        if let Ok(Some(row)) = &row {
            let gate = ack_gate.get_or_insert_with(|| crate::ackop::AckGate::for_seat(store, seat));
            if !gate.allows(&room, row) {
                continue;
            }
            // The ledger is as old as the seat's last look; the index is read now. A read that fell short keeps the ask,
            // and so does a process that never folded the rooms (no hook waits on that).
            if !invite && owedindex::warmed(store) {
                let (open, short) = open.get_or_insert_with(|| {
                    let mut faults = Vec::new();
                    let names: Vec<String> = known.iter().cloned().chain([seat.to_string()]).collect();
                    let mut own_ids = crate::span_index::RoomIdBatch::new(store);
                    let open = open_to(store, &names, gate, &mut own_ids, &mut faults, |o| asks.contains_key(&o.rid));
                    (open.into_iter().map(|o| (o.room, o.rid)).collect::<BTreeSet<_>>(), faults)
                });
                if !short.iter().any(|f| f.kind.ends_with("-namespace") || f.r#where == room) && !open.contains(&(room.clone(), aid.clone())) {
                    continue;
                }
            }
        }
        let name = crate::roomname::shown(&store.settings(), &room);
        let place = if room.starts_with(DM_PREFIX) { "dm".to_string() } else { format!("#{name}") };
        let sender = launder(&text_or(ask.get("from"), "?"));
        let text = text_or(ask.get("text"), "");
        if !matches!(row, Ok(Some(_))) || !row_id(aid) {
            let detail = if matches!(row, Ok(None)) { "not on the live bus" } else { "live identity unproven" };
            out.push((Some(aid.clone()), format!("[fleet chat] UNKNOWN owed ask: @{sender}'s [ACT] {} in {place} ({detail}). \
                The obligation is retained, not acked; ask @{sender} for the original or reply to them: {text}",
                clip(&launder(aid), MAX_BYTES))));
            continue;
        }
        let mins = ((now - at) / 60.0).floor() as i64;
        let line = if invite {
            format!("[fleet chat] OWED INVITE: @{sender} invited you to a meeting in {place} {mins}m ago and you haven't joined. \
                Join and speak: `fleet chat meld say {room} --marker YIELD \"...\"`, or `fleet chat ack {aid} done|blocked`: {text}")
        } else if crate::store::is_person_lane(&room) {
            format!("[fleet chat] OWED ASK: @{sender}'s [ACT] {aid} in {place}, {mins}m ago, has no answer from you. It ends with \
                `fleet chat reply {aid} 'your answer'`, or for work shown by a sha or a task, \
                `fleet chat ack {aid} done --reply ROWID|--sha SHA|--task ID` (`blocked --note WHY` if not done){maybe}: {text}")
        } else if room.starts_with(DM_PREFIX) {
            // A DM ask: a room reply to a private lane is always refused (postop.rs:1068), so name the lane form.
            // `fleet chat dm` takes the body on stdin and no --reply-to; the sender must be a roster address, not an agent id.
            format!("[fleet chat] OWED ASK: @{sender}'s [ACT] {aid} in {place}, {mins}m ago, has no answer from you. It ends with \
                `fleet chat dm {sender}` (one step; give the body on stdin), or for work shown by a sha or a task, \
                `fleet chat ack {aid} done --reply ROWID|--sha SHA|--task ID` (`blocked --note WHY` if not done){maybe}: {text}")
        } else {
            format!("[fleet chat] OWED ASK: @{sender}'s [ACT] {aid} in {place}, {mins}m ago, has no answer from you. It ends with \
                `fleet chat post --room {name} --reply-to {aid} --stdin` (one step; --reply-to needs no --room, it finds the \
                question's own room), or for work shown by a sha or a task, `fleet chat ack {aid} done --reply ROWID|--sha SHA|--task ID` \
                (`blocked --note WHY` if not done){maybe}: {text}")
        };
        out.push((Some(aid.clone()), line));
    }
    Ok((out, stale))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const NOW: f64 = 1_790_000_000.0;

    fn chat(tag: &str) -> (PathBuf, ChatStore) {
        let root = std::env::temp_dir().join(format!("owedasks-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("dm")).unwrap();
        fs::write(root.join("main.jsonl"), "").unwrap();
        let store = ChatStore::new(&root, &root);
        (root, store)
    }

    fn append(root: &Path, row: &Value) {
        let mut fh = fs::OpenOptions::new().append(true).open(root.join("main.jsonl")).unwrap();
        writeln!(fh, "{row}").unwrap();
    }

    fn append_room(root: &Path, room: &str, row: &Value) {
        let mut fh = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(format!("{room}.jsonl")))
            .unwrap();
        writeln!(fh, "{row}").unwrap();
    }

    fn limits(scan_every_s: i64) -> Settings {
        Settings { after_s: 1800, seen_after_s: 7200, horizon_s: 86_400, scan_every_s, lock_wait_s: 1.0 }
    }

    fn asks(store: &ChatStore) -> Map<String, Value> {
        load(&ledger_path(store, "bob", "owed")).unwrap().get("asks").and_then(Value::as_object).cloned().unwrap_or_default()
    }

    fn due_ids(store: &ChatStore, seat: &str, now: f64) -> Vec<String> {
        let none = || -> Vec<String> { vec![] };
        due(store, seat, none, now, &limits(60)).unwrap().0.iter()
            .filter_map(|(id, _)| id.clone()).collect()
    }

    fn ts(at: f64) -> String {
        fleetd_infra::time::UtcTimestamp::from_unix_parts(at as i64, 0).unwrap().format_utc_seconds()
    }

    /// A first look owes no history; an [ACT] ask and a meeting invite are filed, a plain mention is not; a reply settles the
    /// ask for good; a ledger looked at under scan_every_s ago is left alone; an ask whose row left its room unanswered stays.
    #[test]
    fn a_look_files_asks_and_a_reply_settles_one_for_good() {
        let (root, store) = chat("settle");
        let names = vec!["bob".to_string()];
        append(&root, &json!({"id": "01d1", "from": "alice", "ts": ts(NOW - 600.0), "text": "@bob [ACT] before you joined"}));
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        assert!(asks(&store).is_empty(), "history was owed");

        let at = ts(NOW + 1.0);
        append(&root, &json!({"id": "a1", "from": "alice", "ts": at, "text": "@bob [ACT] check the diff"}));
        append(&root, &json!({"id": "i1", "from": "carol", "ts": at, "text": "@bob [MELD-INVITE e:3] room=x JOIN"}));
        append(&root, &json!({"id": "n1", "from": "alice", "ts": at, "text": "@bob fyi only"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 1.0, &limits(0)).unwrap());
        let filed = asks(&store);
        assert_eq!(filed.keys().cloned().collect::<Vec<_>>(), ["a1", "i1"], "{filed:?}");
        assert_eq!(filed["i1"]["kind"], "invite");
        assert_eq!(filed["a1"]["told"], 0);

        append(&root, &json!({"id": "b1", "from": "bob", "ts": at, "reply_to": "a1", "text": "done"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 2.0, &limits(0)).unwrap());
        assert_eq!(asks(&store).keys().collect::<Vec<_>>(), ["i1"], "a reply left the ask owed");
        assert!(!work(&store, "bob", &names, &[], true, NOW + 4.0, &limits(60)).unwrap(), "a fresh ledger was looked at again");

        fs::write(root.join("next"), "").unwrap();
        fs::rename(root.join("next"), root.join("main.jsonl")).unwrap();
        assert!(work(&store, "bob", &names, &[], true, NOW + 5.0, &limits(0)).unwrap());
        assert_eq!(asks(&store).keys().collect::<Vec<_>>(), ["i1"], "an ask whose row is gone was dropped, or an answered one came back");

        // An ask to two, answered by one after their last look, its room held by nobody here: it ends for that one alone.
        for seat in ["bob", "carol"] {
            assert!(work(&store, seat, &[seat.into()], &[], true, NOW + 5.5, &limits(0)).unwrap());
        }
        let at = ts(NOW + 6.0);
        append(&root, &json!({"id": "00000000a5c2", "from": "alice", "ts": at, "text": "@bob @carol [ACT] one question"}));
        for seat in ["bob", "carol"] {
            assert!(work(&store, seat, &[seat.into()], &[], true, NOW + 7.0, &limits(0)).unwrap());
        }
        append(&root, &json!({"id": "00000000b001", "from": "bob", "ts": at, "reply_to": "00000000a5c2", "text": "mine is here"}));
        for (seat, told) in [("bob", false), ("carol", true)] {
            let (rows, _) = due(&store, seat, Vec::new, NOW + 1900.0, &limits(60)).unwrap();
            assert_eq!(rows.iter().any(|(id, _)| id.as_deref() == Some("00000000a5c2")), told, "{seat}: {rows:?}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// mark_told: each said id the ledger holds is told at the pass's time, an id it does not hold is no new ask, a mark alone
    /// looks at nothing, and the next look keeps the mark.
    #[test]
    fn told_marks_stamp_the_said_asks_and_outlive_a_look() {
        let (root, store) = chat("told");
        let names = ["bob".to_string()];
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        append(&root, &json!({"id": "alice", "from": "alice", "ts": ts(NOW + 1.0), "text": "@bob [ACT] check"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 2.0, &limits(0)).unwrap());
        assert!(!work(&store, "bob", &names, &["alice".into(), "nobody".into()], false, NOW + 5.0, &limits(0)).unwrap());
        let ledger = load(&ledger_path(&store, "bob", "owed")).unwrap();
        assert_eq!(ledger["scanned"].as_f64(), Some(NOW + 2.0), "a mark alone looked");
        assert!(work(&store, "bob", &names, &[], true, NOW + 6.0, &limits(0)).unwrap());
        let held = asks(&store);
        assert_eq!(held.keys().map(String::as_str).collect::<Vec<_>>(), ["alice"]);
        assert_eq!(held["alice"]["told"].as_f64(), Some(NOW + 5.0));
        let _ = fs::remove_dir_all(&root);
    }

    /// The unread-source line, then each due ask in ts order, worded; a post of the seat's that names the asker without
    /// ending the ask is pointed at; the seat's own ack (under any of its names) or the
    /// sender's withdrawal closes one; a missing ledger is stale.
    #[test]
    fn each_due_ask_is_worded_as_due_words_it_in_ts_order() {
        let (root, store) = chat("worded");
        let none = || -> Vec<String> { vec!["seat-a".into(), "old-a".into()] };
        assert_eq!(due(&store, "seat-a", none, NOW, &limits(60)).unwrap(), (vec![], true));
        let path = ledger_path(&store, "seat-a", "owed");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, json!({
            "asks": {
                "aaaa0002": {"room": "fleet", "from": "lead", "ts": "2026-09-21T13:00:00Z", "text": "review it"},
                "aaaa0001": {"room": "ops", "from": "lead", "ts": "2026-09-21T12:00:00Z", "kind": "invite", "text": "join"},
                "aaaa0006": {"room": "meld-100-ended", "from": "lead", "ts": "2026-09-21T12:30:00Z", "kind": "invite",
                             "text": "@seat-a [MELD-INVITE e:100] room=meld-100-ended JOIN: fleet chat meld join meld-100-ended@100 THEN: fleet chat meld recv meld-100-ended || topic: ended sync"},
                "zz": {"room": "fleet", "from": null, "ts": "2026-09-21T13:00:00Z"},
                "aaaa0004": {"room": "fleet", "from": "lead", "ts": "2026-09-21T13:00:00Z"},
                "aaaa0005": {"room": "fleet", "from": "lead", "ts": "2026-09-21T13:00:00Z"},
            },
            "gaps": ["fleet", "the room listing"],
            "scanned": NOW - 100.0,
        }).to_string()).unwrap();
        append_room(&root, "meld-100-ended", &json!({"id": "s100", "from": "lead", "ts": "2026-09-21T12:00:00Z",
            "text": "[MELD e:100] PROBLEM: ended sync | convener=lead invited=seat-a | NORMS: style=standup stall=30m abandon=24h quote=off | MELD DISCIPLINE: reply FAST with what you already know; a fork that needs research is NOT a meld — close [DONE] with the async continuation. [HOLD]"}));
        append_room(&root, "meld-100-ended", &json!({"id": "i100", "from": "lead", "ts": "2026-09-21T12:01:00Z",
            "text": "@seat-a [MELD-INVITE e:100] room=meld-100-ended JOIN: fleet chat meld join meld-100-ended@100 THEN: fleet chat meld recv meld-100-ended || topic: ended sync"}));
        append_room(&root, "meld-100-ended", &json!({"id": "x100", "from": "lead", "ts": "2026-09-21T12:42:00Z",
            "text": "@seat-a [MELD e:100] calling it [ABORT]"}));
        append_room(&root, "ops", &json!({"id": "aaaa0001", "from": "lead", "ts": "2026-09-21T12:00:00Z", "text": "@seat-a [MELD-INVITE e:1] join"}));
        for id in ["aaaa0002", "aaaa0004", "aaaa0005"] {
            append_room(&root, "fleet", &json!({"id": id, "from": "lead", "ts": "2026-09-21T13:00:00Z", "text": "@seat-a [ACT] review it"}));
        }
        append_room(&root, "fleet", &json!({"id": "bbbb0001", "from": "seat-a", "ts": "2026-09-21T13:05:00Z", "reply_to": "cccc0001", "text": "@lead reviewed"}));
        let _ = crate::rows::read_checked(&store, "fleet");
        fs::create_dir_all(store.ack_path("fleet").parent().unwrap()).unwrap();
        fs::write(store.ack_path("fleet"), concat!(
            r#"{"row":"aaaa0004","seat":"@Old-A","state":"done"}"#, "\n",
            r#"{"row":"aaaa0005","seat":"lead","state":"withdrawn"}"#, "\n",
        )).unwrap();
        let (rows, stale) = due(&store, "seat-a", none, NOW, &limits(60)).unwrap();
        assert!(stale);
        let want: Vec<(Option<String>, String)> = vec![
            (None, "[fleet chat] UNKNOWN owed ask source: unread spans in fleet, the room listing. Obligations are retained, not cleared.".into()),
            (Some("aaaa0001".into()), "[fleet chat] OWED INVITE: @lead invited you to a meeting in #ops 133m ago and you haven't joined. Join and speak: `fleet chat meld say ops --marker YIELD \"...\"`, or `fleet chat ack aaaa0001 done|blocked`: join".into()),
            (Some("aaaa0002".into()), "[fleet chat] OWED ASK: @lead's [ACT] aaaa0002 in #fleet, 73m ago, has no answer from you. It ends with `fleet chat post --room fleet --reply-to aaaa0002 --stdin` (one step; --reply-to needs no --room, it finds the question's own room), or for work shown by a sha or a task, `fleet chat ack aaaa0002 done --reply ROWID|--sha SHA|--task ID` (`blocked --note WHY` if not done). Maybe answered in bbbb0001; ack it: review it".into()),
            (Some("zz".into()), "[fleet chat] UNKNOWN owed ask: @?'s [ACT] zz in #fleet (not on the live bus). The obligation is retained, not acked; ask @? for the original or reply to them: ".into()),
        ];
        assert_eq!(rows, want);
        fs::write(&path, "[1]").unwrap();
        assert!(due(&store, "seat-a", none, NOW, &limits(60)).unwrap_err().starts_with("ValueError: "));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_ask_naming_its_due_is_not_re_told_before_the_due() {
        let (root, store) = chat("duegate");
        let path = ledger_path(&store, "seat-a", "owed");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, json!({
            "asks": {
                "aaaa0d01": {"room": "fleet", "from": "lead", "ts": "2026-12-24T08:33:27Z",
                             "text": "@seat-a [ACT] by 12-24 6 PM PT, small: ship it", "told": 0},
                "aaaa0d02": {"room": "fleet", "from": "lead", "ts": "2026-12-24T08:30:00Z",
                             "text": "@seat-a [ACT] answer me", "told": 0},
            },
            "scanned": NOW - 100.0,
        }).to_string()).unwrap();
        let at_page = fleetd_infra::time::strict_ts_epoch("2026-12-24T09:13:27Z").unwrap();
        assert_eq!(due_ids(&store, "seat-a", at_page), ["aaaa0d02"], "the due-named ask was re-told before its due");
        // Past the due both read owed, in ts order (the plain ask sorts first).
        let past_due = fleetd_infra::time::strict_ts_epoch("2026-12-25T02:30:00Z").unwrap();
        assert_eq!(due_ids(&store, "seat-a", past_due), ["aaaa0d02", "aaaa0d01"], "the due-named ask stayed silent past its due");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_seen_ask_a_working_seat_is_not_re_told_before_the_seen_span() {
        let (root, store) = chat("seengate");
        let path = ledger_path(&store, "seat-a", "owed");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // seat-a's last presence beat is NOW-3000 and its hook record's newest edge NOW-4500: asks
        // stamped before the beat read seen; the edge postdates only the oldest one.
        crate::testkit::write_roster(&store, json!({
            "seat-a": {"last_seen": NOW - 3000.0, "session": "sess-a"},
        }));
        crate::testkit::write_hook_edges(&store, "sess-a", json!({"call-at": NOW - 4500.0}));
        fs::write(&path, json!({
            "asks": {
                // seen (ts < last_seen) and worked (edge NOW-4500 > ts NOW-5000): silent until ts + 7200.
                "aaaa0e01": {"room": "fleet", "from": "lead", "ts": ts(NOW - 5000.0),
                             "text": "@seat-a [ACT] answer me", "told": 0},
                // seen but the seat stands still (edge NOW-4500 < ts NOW-4000): due at ts + 1800.
                "aaaa0e02": {"room": "fleet", "from": "lead", "ts": ts(NOW - 4000.0),
                             "text": "@seat-a [ACT] answer me", "told": 0},
                // unseen (ts NOW-2000 > last_seen NOW-3000): due at ts + 1800.
                "aaaa0e03": {"room": "fleet", "from": "lead", "ts": ts(NOW - 2000.0),
                             "text": "@seat-a [ACT] answer me", "told": 0},
            },
            "scanned": NOW - 100.0,
        }).to_string()).unwrap();
        // NOW: the stands-still and the unseen asks are past 1800 s; the engaged one owes from
        // NOW-5000+7200 = NOW+2200 and stays silent.
        assert_eq!(due_ids(&store, "seat-a", NOW), ["aaaa0e02", "aaaa0e03"],
            "a seen ask its seat worked past was re-told inside chat.owed_ask_seen_after_s");
        // Past the seen span all three read owed, in ts order.
        assert_eq!(due_ids(&store, "seat-a", NOW + 2300.0), ["aaaa0e01", "aaaa0e02", "aaaa0e03"],
            "the engaged ask stayed silent past chat.owed_ask_seen_after_s");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_redaction_replaces_the_cached_snippet() {
        let (root, store) = chat("redact-scrub");
        let names = vec!["bob".to_string()];
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        append(
            &root,
            &json!({"id": "0000000000a1", "from": "alice", "ts": ts(NOW + 10.0), "text": "@bob [ACT] the passphrase is swordfish"}),
        );
        assert!(work(&store, "bob", &names, &[], true, NOW + 100.0, &limits(0)).unwrap());
        assert!(asks(&store)["0000000000a1"]["text"].as_str().unwrap().contains("swordfish"));

        // An in-flight atomic_write temp file (`owed.tmp.<hex>`) beside the ledger must be skipped, not locked or parsed.
        let tmp_path = store.state_family_dir(FAMILY).join("owed.tmp.deadbeef1234");
        fs::write(&tmp_path, "{incomplete").unwrap();
        let req = json!({"id": "0000000000a1", "because": "leaked"});
        let (_, notes, rc, _) = crate::redact::Redactor { store: &store }.answer(req.as_object().unwrap(), "owner");
        assert_eq!(rc, 0, "{notes:?}");
        assert!(!store.state_family_dir(FAMILY).join("owed.tmp.deadbeef1234.lock").exists());
        let text = asks(&store)["0000000000a1"]["text"].as_str().unwrap().to_string();
        assert!(!text.contains("swordfish") && !text.is_empty(), "the cached snippet still holds the words: {text}");
        let (rows, _) = due(&store, "bob", || names.clone(), NOW + 2200.0, &limits(60)).unwrap();
        assert!(rows.iter().all(|(_, l)| !l.contains("swordfish")), "due() leaked redacted text: {rows:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// An owed-ledger scrub that cannot acquire a seat's ledger lock reports PARTIAL/INCOMPLETE, and retrying the
    /// redaction on the already-redacted row finishes the idempotent scrub.
    #[test]
    fn a_blocked_owed_ledger_scrub_says_partial_and_retry_finishes_it() {
        let (root, store) = chat("redact-partial-retry");
        let names = ["bob".to_string()];
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        append(
            &root,
            &json!({"id": "0000000000a2", "from": "alice", "ts": ts(NOW + 10.0), "text": "@bob [ACT] secret-token-xyz"}),
        );
        assert!(work(&store, "bob", &names, &[], true, NOW + 100.0, &limits(0)).unwrap());

        let held_lock = locked(&store, "bob", 1.0).expect("hold bob ledger lock");
        let req = json!({"id": "0000000000a2", "because": "leaked"});
        let (_, notes, rc, extra) = crate::redact::Redactor { store: &store }.answer(req.as_object().unwrap(), "owner");
        assert_eq!(rc, 1, "blocked scrub must fail partial: {notes:?}");
        assert_eq!(extra.get("partial"), Some(&json!(true)), "{extra:?}");
        assert_eq!(extra.get("status"), Some(&json!("PARTIAL/INCOMPLETE")), "{extra:?}");
        assert!(notes.iter().any(|n| n.contains("PARTIAL/INCOMPLETE") && n.contains("owed.bob")), "{notes:?}");
        drop(held_lock);

        // Retry on the already-redacted row completes the scrub.
        let (_, retry_notes, retry_rc, _) =
            crate::redact::Redactor { store: &store }.answer(req.as_object().unwrap(), "owner");
        assert_eq!(retry_rc, 0, "retry should succeed: {retry_notes:?}");
        let text = asks(&store)["0000000000a2"]["text"].as_str().unwrap().to_string();
        assert!(!text.contains("secret-token-xyz") && !text.is_empty(), "retry left secret: {text}");
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: owedasks::due reads settings.json 7x during racy window and reads counters.json via Engagement on every PostToolUse even for told or outside-band asks
    #[test]
    fn due_skips_engagement_and_multi_settings_reads_for_told_and_outside_band_asks() {
        let (root, store) = chat("due-lazy-engagement-settings");
        let names = vec!["bob".to_string()];
        // 140 KB settings.json matching live hub size (unsettled inside 2s racy window).
        let big_pad = "p".repeat(138_000);
        fs::write(
            store.global_dir.join("settings.json"),
            json!({"_pad": big_pad}).to_string(),
        ).unwrap();
        // Roster + live session counters.json (~8 KB, as on every live PostToolUse).
        fs::write(root.join(".roster.json"), json!({"bob": {"session": "sess-bob", "last_seen": NOW}}).to_string()).unwrap();
        let sess_dir = store.fleet_global().join(".state/reflex-state/sess-bob");
        fs::create_dir_all(&sess_dir).unwrap();
        let c_pad = "c".repeat(8000);
        fs::write(sess_dir.join("counters.json"), json!({"call-at": NOW - 5.0, "_pad": c_pad}).to_string()).unwrap();
        // Owed ledger with 1 recently told ask (inside after_s) and 1 young ask (not yet after_s old).
        let owed_doc = json!({
            "scanned": NOW,
            "asks": {
                "aaaa000000000001": {"room": "main", "from": "alice", "ts": ts(NOW - 3000.0), "told": NOW - 60.0, "text": "@bob [ACT] already told"},
                "aaaa000000000002": {"room": "main", "from": "alice", "ts": ts(NOW - 300.0), "told": 0.0, "text": "@bob [ACT] too young"},
            },
        });
        save(&ledger_path(&store, "bob", "owed"), owed_doc.as_object().unwrap()).unwrap();

        // Part A: 5 calls while settings.json is unsettled must read settings at most 1x/call (< 1.1 MB, not ~4.9 MB).
        let mark_a = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            let s = Settings::of(&store);
            let (rows, _) = due(&store, "bob", || names.clone(), NOW, &s).unwrap();
            assert!(rows.is_empty());
        }
        let delta_a = fleetd_infra::proc::thread_read_delta(mark_a).unwrap_or(0);
        assert!(delta_a < 1_100_000, "5 Settings::of+due calls on unsettled 140 KB settings.json must not re-read 7x/call (< 1.1 MB, got {delta_a} B)");

        // Part B: once settings/roster settle, 20 PostToolUse due() calls must skip Engagement/counters.json (< 16 KiB).
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));
        let s = Settings::of(&store);
        let _ = due(&store, "bob", || names.clone(), NOW, &s).unwrap();
        let mark_b = fleetd_infra::proc::thread_read_mark();
        for _ in 0..20 {
            let (rows, _) = due(&store, "bob", || names.clone(), NOW, &s).unwrap();
            assert!(rows.is_empty());
        }
        let delta_b = fleetd_infra::proc::thread_read_delta(mark_b).unwrap_or(0);
        assert!(delta_b < 16 * 1024, "20 settled due() calls on told/young asks must skip Engagement/counters.json (< 16 KiB, got {delta_b} B)");

        // Part C: parity inside [at + after_s, at + seen_after_s) — engaged ask defers; older ask past seen_after_s rings.
        let owed_band = json!({
            "scanned": NOW,
            "asks": {
                "aaaa000000000003": {"room": "main", "from": "alice", "ts": ts(NOW - 3000.0), "told": 0.0, "text": "@bob [ACT] inside engaged band"},
                "aaaa000000000004": {"room": "main", "from": "alice", "ts": ts(NOW - 8000.0), "told": 0.0, "text": "@bob [ACT] past seen_after_s"},
            },
        });
        save(&ledger_path(&store, "bob", "owed"), owed_band.as_object().unwrap()).unwrap();
        let (rows, _) = due(&store, "bob", || names.clone(), NOW, &s).unwrap();
        let ids: Vec<_> = rows.iter().filter_map(|(id, _)| id.as_deref()).collect();
        assert_eq!(ids, vec!["aaaa000000000004"], "engaged ask inside [after_s, seen_after_s) defers; ask past seen_after_s rings");

        let _ = fs::remove_dir_all(&root);
    }

    /// danger: refusal: without this guard, OWED ASK shows rows that `fleet chat ack` refuses as "not yours", training seats to ignore alarms.
    #[test]
    fn owed_ask_goes_only_to_a_seat_whose_ack_the_chat_door_accepts() {
        let (root, store) = chat("task-14838-real-1a9f66f74846");
        let settings = crate::settings::Settings::new(&root);
        let acker = crate::ackop::Acker { store: &store, settings: &settings };
        let (a, b) = ("seat-alpha", "seat-beta");
        crate::roster::join(&store, a, "ops").unwrap();
        crate::roster::join(&store, b, "ops").unwrap();
        let (dm_a, dm_b) = (crate::store::dm_room(a), crate::store::dm_room(b));
        let append_dm = |lane: &str, row: &Value| {
            let p = store.room_path(lane);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            writeln!(fs::OpenOptions::new().create(true).append(true).open(p).unwrap(), "{row}").unwrap();
        };

        assert!(work(&store, b, &[b.into()], &[], true, NOW, &limits(0)).unwrap());
        let at = ts(NOW + 10.0);

        for (lane, who) in [(&dm_a, a), (&dm_b, b)] {
            append_dm(lane, &json!({
                "ts": at, "from": "bones", "id": "1a9f66f74846", "to": [who], "origin": "fleetd",
                "text": format!("[ACT] @{who} the check behind main is red; landed: lane/x of {b}, lane/y of {a}")
            }));
        }
        // (2) Foreign private DM leading with @b while `to` names only `a`.
        append_dm(&dm_a, &json!({
            "ts": at, "from": "bones", "id": "aaaa14838001", "to": [a], "origin": "fleetd",
            "text": format!("[ACT] @{b} private notice in another seat's lane")
        }));
        // (3) Foreign private DM invite leading with @b while `to` names only `a` (refused by ack as private DM).
        append_dm(&dm_a, &json!({
            "ts": at, "from": "bones", "id": "aaaa14838002", "to": [a], "origin": "fleetd",
            "text": format!("@{b} [MELD-INVITE e:9] room=x JOIN")
        }));

        assert!(work(&store, b, &[b.into()], &[], true, NOW + 20.0, &limits(0)).unwrap());
        let shown = due_ids(&store, b, NOW + 2000.0);
        assert_eq!(shown, ["1a9f66f74846"], "only ackable asks may be shown: {shown:?}");
        // Control: chat ack itself refuses the suppressed foreign-lane rows as "not yours".
        for foreign_id in ["aaaa14838001", "aaaa14838002"] {
            let (_l, notes, rc) = acker.render(&[foreign_id.into(), "done".into()], b, None, None);
            assert_ne!(rc, 0, "foreign DM {foreign_id} must be refused by ack: {notes:?}");
        }

        let (_lines, notes, rc) = acker.render(&["1a9f66f74846".into(), "done".into()], b, Some("ok"), None);
        assert_eq!(rc, 0, "ack of shown OWED ASK must succeed: {notes:?}");
        let reader = crate::readop::Reader { store: &store, settings: &settings, seat: b, root: &root, only_reads: false };
        let read = crate::readop::read_op(&reader, json!({"id": "1a9f66f74846", "full": true}).as_object().unwrap(), false).unwrap();
        assert_eq!(read["rc"], 0, "{read:?}");
        assert!(read["lines"].to_string().contains(&format!("@{b}")), "{read:?}");

        // Stale pre-existing ledger entry pointing at foreign private DM lane must also stay silent in due().
        let owed_path = ledger_path(&store, b, "owed");
        let mut stale = load(&owed_path).unwrap();
        stale["asks"].as_object_mut().unwrap().insert("aaaa14838001".into(), json!({
            "room": dm_a, "from": "bones", "ts": at, "text": format!("[ACT] @{b} foreign"), "told": 0
        }));
        save(&owed_path, &stale).unwrap();
        assert!(!due_ids(&store, b, NOW + 2100.0).contains(&"aaaa14838001".into()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn third_case_fd4e04dc56e3_and_ack_gate_parity_across_all_rooms() {
        let (root, store) = chat("task-14838-fd4e04dc56e3-parity");
        let settings = crate::settings::Settings::new(&root);
        let acker = crate::ackop::Acker { store: &store, settings: &settings };
        let (a, b, c) = ("lead-alpha", "lead-beta", "worker-gamma");
        for s in [a, b, c] {
            crate::roster::join(&store, s, "main").unwrap();
        }
        let (dm_a, dm_b, dm_c) = (crate::store::dm_room(a), crate::store::dm_room(b), crate::store::dm_room(c));
        let append_dm = |lane: &str, row: &Value| {
            let p = store.room_path(lane);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            writeln!(fs::OpenOptions::new().create(true).append(true).open(p).unwrap(), "{row}").unwrap();
        };

        assert!(work(&store, b, &[b.into()], &[], true, NOW, &limits(0)).unwrap());
        let at = ts(NOW + 10.0);

        append_dm(&dm_a, &json!({
            "ts": at, "from": "bones", "id": "fd4e04dc56e3", "to": [a, c], "origin": "fleetd",
            "text": format!("[ACT] @{a} seat mood: @{c} is live but its mood check-in is stale; 2 asks went unanswered. Obligation mood-ask/{c}")
        }));
        append_dm(&dm_b, &json!({
            "ts": at, "from": "bones", "id": "fd4e04dc56e3", "to": [b, c], "origin": "fleetd",
            "text": format!("[ACT] @{b} seat mood: @{c} is live but its mood check-in is stale; 2 asks went unanswered. Obligation mood-ask/{c}")
        }));

        // (2) Multi-lane collision where higher-priority lane (public room #main) is Foreign for `b`,
        //     while lower-priority party DM lane (`dm_c`) is ackable by `b`.
        append(&root, &json!({
            "ts": at, "from": "bones", "id": "bbbb14838001", "to": [a], "origin": "fleetd",
            "text": format!("[ACT] @{a} public copy for alpha")
        }));
        append_dm(&dm_c, &json!({
            "ts": at, "from": "bones", "id": "bbbb14838001", "to": [b], "origin": "fleetd",
            "text": format!("[ACT] @{b} health notice for beta in gamma lane")
        }));

        // (3) Multi-lane collision where `b` is SENDER in `dm_a` (is_dm_sender=true, but Foreign to `a`)
        //     and RECIPIENT in `dm_c` (Allowed for `b`).
        append_dm(&dm_a, &json!({
            "ts": at, "from": b, "id": "bbbb14838002", "to": [a], "dm": a,
            "text": format!("[ACT] @{a} sent by beta to alpha")
        }));
        append_dm(&dm_c, &json!({
            "ts": at, "from": "bones", "id": "bbbb14838002", "to": [b], "origin": "fleetd",
            "text": format!("[ACT] @{b} follow-up in gamma lane")
        }));

        assert!(work(&store, b, &[b.into()], &[], true, NOW + 20.0, &limits(0)).unwrap());
        let shown = due_ids(&store, b, NOW + 2000.0);
        for id in ["fd4e04dc56e3", "bbbb14838001", "bbbb14838002"] {
            assert!(shown.contains(&id.to_string()), "expected {id} in due_ids: {shown:?}");
            let (_l, notes, rc) = acker.render(&[id.into(), "done".into()], b, Some("ok"), None);
            assert_eq!(rc, 0, "ack of shown OWED ASK {id} must succeed: {notes:?}");
        }
        assert!(due_ids(&store, b, NOW + 2010.0).is_empty(), "all acked asks must clear");

        // (4) Stale pre-existing ledger entries in a public room (`main`) and in `b`'s OWN DM lane
        //     (`dm_b`) whose rows on disk are Foreign for `b` must be refused by ack, suppressed by
        //     `due()`, and pruned by `work()`.
        append(&root, &json!({
            "ts": at, "from": "bones", "id": "cccc14838001", "to": [a], "origin": "fleetd",
            "text": format!("[ACT] @{a} foreign public row")
        }));
        append_dm(&dm_b, &json!({
            "ts": at, "from": "bones", "id": "cccc14838002", "to": [a], "dm": a, "origin": "fleetd",
            "text": format!("[ACT] @{a} foreign row sitting in beta lane")
        }));
        for fid in ["cccc14838001", "cccc14838002"] {
            let (_l, notes, rc) = acker.render(&[fid.into(), "done".into()], b, None, None);
            assert_ne!(rc, 0, "control: {fid} must be refused by ack: {notes:?}");
        }
        let owed_path = ledger_path(&store, b, "owed");
        let mut stale = load(&owed_path).unwrap();
        let asks_map = stale.entry("asks").or_insert_with(|| json!({})).as_object_mut().unwrap();
        asks_map.insert("cccc14838001".into(), json!({
            "room": "main", "from": "bones", "ts": at, "text": format!("[ACT] @{a} foreign public row"), "generation": 1, "told": 0
        }));
        asks_map.insert("cccc14838002".into(), json!({
            "room": dm_b, "from": "bones", "ts": at, "text": format!("[ACT] @{a} foreign row sitting in beta lane"), "generation": 1, "told": 0
        }));
        let proofs_map = stale.entry("proofs").or_insert_with(|| json!({})).as_object_mut().unwrap();
        proofs_map.insert("main".into(), json!({"availability": "observed", "generation": 1, "complete": true}));
        proofs_map.insert(dm_b.clone(), json!({"availability": "observed", "generation": 1, "complete": true}));
        save(&owed_path, &stale).unwrap();

        let after_stale = due_ids(&store, b, NOW + 2100.0);
        for fid in ["cccc14838001", "cccc14838002"] {
            assert!(!after_stale.contains(&fid.to_string()), "due() must not emit un-ackable {fid}: {after_stale:?}");
        }
        assert!(work(&store, b, &[b.into()], &[], true, NOW + 2110.0, &limits(0)).unwrap());
        let pruned = load(&owed_path).unwrap();
        for fid in ["cccc14838001", "cccc14838002"] {
            assert!(pruned["asks"].get(fid).is_none(), "scan() must prune un-ackable {fid}: {pruned:?}");
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: owedasks::due cold-indexes a 12-37 MB room via span_index instead of preading 1 row via rowindex
    #[cfg(target_os = "linux")]
    #[test]
    fn owedasks_due_uses_rowindex_pread_instead_of_cold_indexing_whole_room() {
        let (root, store) = chat("rowindex-pread");
        let room_path = store.room_path("bigroom");
        let pad = "p".repeat(1800);
        let mut body = String::with_capacity(2_100_000);
        let at = "2026-09-21T14:13:20Z";
        for i in 0..1050 {
            body.push_str(&format!(
                "{}\n",
                json!({"ts": at, "from": "other", "id": format!("pad{i:09}"), "room": "bigroom", "text": pad})
            ));
        }
        let target_id = "aaaa14093001";
        body.push_str(&format!(
            "{}\n",
            json!({"ts": at, "from": "lead", "id": target_id, "room": "bigroom", "to": ["seat-a"], "text": "[ACT] @seat-a handle this"})
        ));
        assert!(body.len() > 1_900_000, "room must be > 1.9 MB, got {}", body.len());
        fs::write(&room_path, &body).unwrap();

        // Build rowindex only (span_index stays cold for bigroom).
        let _ = crate::rowindex::scan_room(&store, "bigroom", &std::collections::BTreeSet::from([target_id.to_owned()]), &[]);

        let owed_path = ledger_path(&store, "seat-a", "owed");
        let doc = json!({
            "scanned": NOW + 1000.0,
            "asks": {
                target_id: {
                    "room": "bigroom", "from": "lead", "ts": at,
                    "text": "[ACT] @seat-a handle this", "generation": 1, "told": 0
                }
            },
            "proofs": {
                "bigroom": {"availability": "observed", "generation": 1, "complete": true}
            }
        });
        save(&owed_path, doc.as_object().unwrap()).unwrap();

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (rows, _stale) = due(&store, "seat-a", || vec!["seat-a".into()], NOW + 2000.0, &limits(0)).unwrap();
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = fs::remove_dir_all(&root);
        assert!(rows.iter().any(|(id, _)| id.as_deref() == Some(target_id)), "target ask must be returned: {rows:?}");
        assert!(
            delta < 256 * 1024,
            "owedasks::due over cold {}-byte room with clean rowindex read {delta} B (expected < 256 KiB single-row pread)",
            body.len()
        );
    }

    /// danger: reached-people: every tool call of every seat waits on an uncached read of its 100-153 KiB ledger
    #[cfg(target_os = "linux")]
    #[test]
    fn owedasks_work_reuses_the_owed_cache() {
        let (root, store) = chat("work-cache");
        let names = ["bob".to_string()];
        let asks: Map<String, Value> = (0..600)
            .map(|i| (format!("{i:012x}"), json!({"room": "gone", "from": "lead", "ts": ts(NOW), "text": "p".repeat(150), "told": NOW})))
            .collect();
        save(&ledger_path(&store, "bob", "owed"), json!({"scanned": NOW, "since": NOW, "asks": asks}).as_object().unwrap()).unwrap();
        let mark = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(!work(&store, "bob", &names, &[], true, NOW + 10.0, &limits(60)).unwrap());
        assert!(work(&store, "bob", &names, &[], true, NOW + 70.0, &limits(60)).unwrap());
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(mark);
        let _ = fs::remove_dir_all(&root);
        assert!(read < 32 * 1024, "two warm owedasks::work passes read {read} B (expected < 32 KiB)");
    }

    /// danger: stuck: owedasks::due re-reads each due ask's source row from disk on every PostToolUse (~24 KiB/call, #1 steady-state hook rung)
    #[cfg(target_os = "linux")]
    #[test]
    fn owedasks_due_caches_settled_gate_rows_across_repeated_calls() {
        let (root, store) = chat("gate-row-cache");
        let seat = "seat-gate-cache";
        let at = "2026-09-21T14:13:20Z";
        let mut asks = Map::new();
        let mut proofs = Map::new();
        for i in 0..4usize {
            let rname = format!("gateroom{i}");
            let aid = format!("bbbb1409300{i}");
            let pad = "x".repeat(4000);
            let mut body = String::new();
            for j in 0..10 {
                body.push_str(&format!("{}\n", json!({"ts": at, "from": "other", "id": format!("p{i}_{j:08}"), "room": rname, "text": pad})));
            }
            body.push_str(&format!(
                "{}\n",
                json!({"ts": at, "from": "lead", "id": aid, "room": rname, "to": [seat], "text": format!("[ACT] @{seat} work item {i} {pad}")})
            ));
            fs::write(store.room_path(&rname), &body).unwrap();
            asks.insert(aid, json!({"room": rname, "from": "lead", "ts": at, "text": format!("[ACT] @{seat} work item {i}"), "generation": 1, "told": 0}));
            proofs.insert(rname, json!({"availability": "observed", "generation": 1, "complete": true}));
        }
        let doc = json!({"scanned": NOW + 1000.0, "asks": asks, "proofs": proofs});
        save(&ledger_path(&store, seat, "owed"), doc.as_object().unwrap()).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        let (first, _) = due(&store, seat, || vec![seat.into()], NOW + 2000.0, &limits(0)).unwrap();
        assert_eq!(first.len(), 4);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..20 {
            let (rows, _) = due(&store, seat, || vec![seat.into()], NOW + 2000.0, &limits(0)).unwrap();
            assert_eq!(rows.len(), 4);
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = fs::remove_dir_all(&root);
        assert!(
            delta < 16 * 1024,
            "20 warm owedasks::due calls over 4 settled rooms read {delta} B (expected < 16 KiB)"
        );
    }

    #[test]
    fn a_dm_ask_reminder_names_the_lane_form_not_the_room_form() {
        let (root, store) = chat("dm-reminder");
        let (a, b) = ("seat-alpha", "seat-beta");
        crate::roster::join(&store, a, "ops").unwrap();
        crate::roster::join(&store, b, "ops").unwrap();
        let dm_a = crate::store::dm_room(a);
        let append_dm = |lane: &str, row: &Value| {
            let p = store.room_path(lane);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            writeln!(fs::OpenOptions::new().create(true).append(true).open(p).unwrap(), "{row}").unwrap();
        };

        assert!(work(&store, a, &[a.into()], &[], true, NOW, &limits(0)).unwrap());
        let at = ts(NOW + 10.0);
        append_dm(&dm_a, &json!({
            "ts": at, "from": b, "id": "dddd15937001", "to": [a], "origin": "fleetd",
            "text": format!("[ACT] @{a} review the lane")
        }));

        assert!(work(&store, a, &[a.into()], &[], true, NOW + 20.0, &limits(0)).unwrap());
        let (rows, _) = due(&store, a, || vec![a.into()], NOW + 2000.0, &limits(60)).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let line = rows[0].1.as_str();
        assert!(line.contains("fleet chat dm"), "DM ask must name the lane form: {line}");
        assert!(!line.contains("fleet chat post --room"), "DM ask must not name the room form: {line}");
        let _ = fs::remove_dir_all(&root);
    }
}
