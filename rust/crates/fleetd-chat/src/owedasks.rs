//! An [ACT] ask or a meeting invite this seat never answered, said again at its tool boundary (gen3
//! fleetd/chatread/owedasks.py; its native twins rust/crates/fleetd-chat/src/owedasks.rs and
//! rust/crates/fleetd-rulehost/src/owed_facts.rs). One ledger per seat under the chat store,
//! `<chat>/state/owedask/owed.<slug>`, beside its room cursor `cur.<slug>` and its lock `lock.<slug>`:
//!
//!  - [`due`] reads the ledger as the last scan left it (`due(seat, scan_first=False, report=said)`, the rung's read):
//!    the unread-span UNKNOWN line, then each ask past its `chat.owed_ask_after_s` wait and its last telling that no
//!    ack closes, worded as gen3 words it, and whether a scan is owed (`stale`).
//!  - [`work`] is the after-answer pass under the seat's ledger lock (`_owed_work`): the told marks of the asks the
//!    note said (`mark_told`), and a scan when the ledger read stale (`refresh` -> `scan`), the ledger saved when
//!    either wrote.
//!
//! Who answered what is `pending`'s `Said` (gen3 `classify.Said`), the record the inbox's view keeps too, persisted
//! here (`ids`, `named`).
//!
//! ONE AUTHORITATIVE CHECKPOINT: the scan's per-room positions (`cursor`) live in the owed ledger beside the asks and
//! are written with them in one atomic save ([`commit`]), so a save that fails moves neither and the rows are read
//! again (gen3 saves `cur` first, so a failed ledger save after it lost the asks it read). gen3's `cur` file is read
//! only for a ledger gen3 wrote, and kept as a mirror for a rollback.
//!
//! A LOST OR REWOUND CHECKPOINT NEVER REPLAYS OLD ROWS AS NEW (the 12-04 replay class: a cursor re-created behind where
//! the reader had been re-delivered 320 old rows). A separate file, `floor.<slug>`, holds per room the furthest offset
//! any committed scan read, moved forward only and written after the ledger. A row at or below it (or below the
//! checkpoint's offset) is never filed as a new ask: a re-read for proof, capped or not, re-proves the asks already held
//! and files nothing else, and never lowers the floor. A missing or rewound checkpoint for a room holding no ask resumes
//! at the floor, and a lost ledger beside a floor is no first join, so rows appended since the last scan are still read.
//!
//! FLOORS (each changes an answer only where named):
//!  - No resident index (gen3 `owedindex.settled()` is None wherever no resident runs): every listed room is visited
//!    from its own cursor.
//!  - The room listing yields only names that are their own slug (`readop::rooms`), so no two listed names share one
//!    file and gen3's alias mirroring has nothing to mirror.
//!  - The ledger lock is waited for at most `chat.owed_ask_lock_wait_s`; past it the pass does nothing and no retry is
//!    armed: the ledger stays stale, so the seat's next boundary owes the scan again (gen3's Rust twin's floor).
//!  - An obligation's page (`tags.paged_ask`) is not read as an ask: `pending::is_ask` has no page arm yet, so `bound`
//!    is never set here.

use crate::names::{canonical, clip, names_match, row_text};
use crate::pending::{commit_key, epoch, is_ask, AckMap, Said};
use crate::render::{launder, py_str, truthy};
use crate::store::{slug, ChatStore, DM_PREFIX};
use fleetd_infra::fs::LockGuard;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const FAMILY: &str = "owedask";
const NS: i128 = 1_000_000_000;
/// `names.MAX_BYTES`: an ask's text is kept, and a span or id said, clipped to this.
const MAX_BYTES: usize = 200;
const OWED_CACHE_MAX: usize = 256;

type Acks = AckMap;

struct OwedEntry {
    tick: u64,
    stamp: crate::statkey::Stamp,
    doc: Arc<Map<String, Value>>,
}

#[derive(Default)]
struct OwedCache {
    tick: u64,
    entries: HashMap<PathBuf, OwedEntry>,
}

fn owed_cache() -> &'static Mutex<OwedCache> {
    static CACHE: OnceLock<Mutex<OwedCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn empty_owed_doc() -> Arc<Map<String, Value>> {
    static EMPTY: OnceLock<Arc<Map<String, Value>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Map::new())))
}

fn evict_owed_cache(path: &Path) {
    if let Ok(mut guard) = owed_cache().lock() {
        guard.entries.remove(path);
    }
}

/// The settings the ledger reads (`chat.owed_ask_after_s`, `chat.owed_ask_horizon_s`, `chat.owed_ask_scan_every_s`,
/// `chat.scan_cap_bytes`, `chat.owed_ask_lock_wait_s`).
#[derive(Clone, Debug)]
pub struct Settings {
    pub after_s: i64,
    pub horizon_s: i64,
    pub scan_every_s: i64,
    pub scan_cap_bytes: u64,
    pub lock_wait_s: f64,
}

impl Settings {
    /// The chat store's own settings.
    pub fn of(store: &ChatStore) -> Self {
        let s = store.settings();
        Self {
            after_s: s.int("chat.owed_ask_after_s"),
            horizon_s: s.int("chat.owed_ask_horizon_s"),
            scan_every_s: s.int("chat.owed_ask_scan_every_s"),
            scan_cap_bytes: s.int("chat.scan_cap_bytes").max(0) as u64,
            lock_wait_s: s.number("chat.owed_ask_lock_wait_s"),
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

/// `_load` (uncached, for locked read-modify-write in `work`/`scan`): a missing file is `{}`; an unreadable or
/// non-object one is an error (its raise), never empty.
fn load(path: &Path) -> Result<Map<String, Value>, String> {
    Ok(read_ledger(path)?.map_or_else(Map::new, |(m, _)| m))
}

fn next_tick(guard: &mut OwedCache) -> u64 {
    guard.tick = guard.tick.wrapping_add(1);
    guard.tick
}

/// Settled `statkey`-validated shared view of `owed.<slug>` for hot-path `due()` reads.
/// Never caches absence, errors, or racy writes; opens `O_NOFOLLOW` and never holds the cache lock across I/O.
fn load_shared(path: &Path) -> Result<Arc<Map<String, Value>>, String> {
    let pre_meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_owed_cache(path);
            return Ok(empty_owed_doc());
        }
        Err(e) => return Err(format!("OSError: {e}")),
    };
    if let Some(stamp) = crate::pending::settled_regular_stamp(&pre_meta) {
        if let Ok(mut guard) = owed_cache().lock() {
            if let Some(doc) = guard.entries.get(path).filter(|e| e.stamp == stamp).map(|e| Arc::clone(&e.doc)) {
                let tick = next_tick(&mut guard);
                if let Some(entry) = guard.entries.get_mut(path) {
                    entry.tick = tick;
                }
                return Ok(doc);
            }
        }
    }
    let Some((m, meta)) = read_ledger(path)? else {
        evict_owed_cache(path);
        return Ok(empty_owed_doc());
    };
    let doc = Arc::new(m);
    if let Some(stamp) = crate::pending::settled_regular_stamp(&meta) {
        if let Ok(mut guard) = owed_cache().lock() {
            if !guard.entries.contains_key(path) && guard.entries.len() >= OWED_CACHE_MAX {
                if let Some(oldest) = guard.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                    guard.entries.remove(&oldest);
                }
            }
            let tick = next_tick(&mut guard);
            guard.entries.insert(path.to_path_buf(), OwedEntry { tick, stamp, doc: Arc::clone(&doc) });
        }
    }
    Ok(doc)
}

/// `_save`: `json.dumps(data, sort_keys=True)`, written whole and renamed over (folder 0700).
fn save(path: &Path, data: &Map<String, Value>) -> Result<(), String> {
    let dir = path.parent().ok_or("owedasks.save: no directory")?;
    make_dir(dir).map_err(|e| format!("owedasks.save.mkdir: {e}"))?;
    let text = fleetd_infra::pyjson::dumps_spaced(&fleetd_infra::pyjson::PyJson::from(&Value::Object(data.clone())));
    crate::store::atomic_write(path, text.as_bytes()).map_err(|e| format!("owedasks.save: {e}"))?;
    evict_owed_cache(path);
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

/// A stored commit key: ns as written, or an older ledger's epoch seconds (`_answers`).
fn key_ns(v: &Value) -> Option<i128> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(if (i as f64) < 1e12 { i as i128 * NS } else { i as i128 })
            } else {
                let f = n.as_f64().filter(|f| f.is_finite())?;
                Some(if f < 1e12 { (f * 1e9) as i128 } else { f as i128 })
            }
        }
        Value::Bool(b) => Some(if *b { NS } else { 0 }),
        _ => None,
    }
}

fn int_json(n: i128) -> Value {
    i64::try_from(n).map(Value::from).unwrap_or_else(|_| json!(n as f64))
}

/// `classify.fold(name)`.
fn fold(v: Option<&Value>) -> String {
    let s = match v {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => "None".to_string(),
        Some(other) => py_str(other),
    };
    s.trim().trim_start_matches('@').to_lowercase()
}

/// `(state.get(field) or {}).items()`: a truthy non-object is corrupt, not an empty ledger.
fn ledger_map<'a>(state: &'a Map<String, Value>, field: &str) -> Result<Option<&'a Map<String, Value>>, String> {
    match state.get(field) {
        Some(Value::Object(entries)) => Ok(Some(entries)),
        Some(v) if truthy(Some(v)) => Err(format!("AttributeError: owed state's {field} is not an object")),
        _ => Ok(None),
    }
}

/// `_answers(state, now)`: the persisted `Said`, answers past the horizon dropped.
fn answers(state: &Map<String, Value>, now: f64, horizon: i64) -> Result<Said, String> {
    let oldest = ((now - horizon as f64) * 1e9) as i128;
    let mut ans = Said::default();
    for (k, v) in ledger_map(state, "ids")?.into_iter().flatten() {
        let (Some((who, rid)), Some(at)) = (k.split_once('\0'), key_ns(v)) else { continue };
        if at >= oldest {
            ans.ids.insert((who.to_string(), rid.to_string()), Some(at));
        }
    }
    for (k, v) in ledger_map(state, "named")?.into_iter().flatten() {
        let mut kept = BTreeMap::new();
        if let Value::Object(places) = v {
            for (place, rec) in places {
                let (room, rest) = place.split_once('\0').unwrap_or((place, ""));
                let (dev, ino) = rest.split_once('\0').unwrap_or((rest, ""));
                let number = |s: &str| if s.is_empty() { Ok(0) } else { s.parse::<u64>() };
                let dev = number(dev).map_err(|_| "ValueError: an answer's place has no device number")?;
                let ino = number(ino).map_err(|_| "ValueError: an answer's place has no inode number")?;
                let Value::Array(pair) = rec else { continue };
                let [end, key] = pair.as_slice() else { continue };
                let Some(key) = key_ns(key).filter(|k| *k >= oldest) else { continue };
                // A legacy answer (end -1) stands in no file: its end is never compared.
                let end = if end.as_i64() == Some(-1) {
                    0
                } else {
                    end.as_u64().ok_or("ValueError: an answer's place has no offset")?
                };
                kept.insert((room.to_string(), dev, ino), (end, Some(key)));
            }
        } else if let Some(key) = key_ns(v).filter(|k| *k >= oldest) {
            kept.insert((String::new(), 0, 0), (0, Some(key)));
        }
        if let Some((who, name)) = k.split_once('\0').filter(|_| !kept.is_empty()) {
            ans.named.insert((who.to_string(), name.to_string()), kept);
        }
    }
    Ok(ans)
}

/// `_keep(state, ans)`: the answers with a commit key, written back into the ledger.
fn keep(state: &mut Map<String, Value>, ans: &Said) {
    let ids: Map<String, Value> =
        ans.ids.iter().filter_map(|((who, rid), at)| Some((format!("{who}\0{rid}"), int_json((*at)?)))).collect();
    let named: Map<String, Value> = ans
        .named
        .iter()
        .map(|((who, name), places)| {
            let kept: Map<String, Value> = places
                .iter()
                .filter_map(|((room, dev, ino), (end, at))| {
                    Some((format!("{room}\0{dev}\0{ino}"), Value::Array(vec![json!(end), int_json((*at)?)])))
                })
                .collect();
            (format!("{who}\0{name}"), Value::Object(kept))
        })
        .collect();
    state.insert("ids".to_string(), Value::Object(ids));
    state.insert("named".to_string(), Value::Object(named));
}

/// `_answered`: did a seat named `names` answer the ask `rid` that `sender` wrote at (`place`, `end`, `key`)?
fn answered(ans: &Said, rid: &str, sender: Option<&Value>, names: &[String], place: &(String, u64, u64), end: u64,
            key: Option<i128>) -> bool {
    let sender = fold(sender);
    names.iter().any(|n| ans.answered(&fold(Some(&Value::String(n.clone()))), rid, &sender, place, end, key))
}

fn triple(v: Option<&Value>) -> Option<[u64; 3]> {
    let Some(Value::Array(a)) = v else { return None };
    let [dev, ino, end] = a.as_slice() else { return None };
    Some([dev.as_u64()?, ino.as_u64()?, end.as_u64()?])
}

/// `_settled`: `_answered` of an ask this ledger stored; one stored before places were kept stands in no file.
fn settled(ans: &Said, rid: &str, ask: &Map<String, Value>, names: &[String]) -> bool {
    let spot = ask.get("spot");
    let key = match spot {
        Some(Value::Array(a)) if a.len() == 3 => ask.get("key").and_then(key_ns),
        _ => commit_key(ask),
    };
    match (str_of(ask.get("room")), triple(spot)) {
        (Some(room), Some([dev, ino, end])) => answered(ans, rid, ask.get("from"), names, &(room.to_string(), dev, ino), end, key),
        // No stored place can match this room: NUL is the place key's delimiter.
        _ => answered(ans, rid, ask.get("from"), names, &("\0".to_string(), 0, 0), 0, key),
    }
}

/// `_settle`: answered and aged-out asks dropped, and answer records past the horizon. -> the answers.
fn settle(state: &mut Map<String, Value>, names: &[String], now: f64, horizon: i64) -> Result<Said, String> {
    let ans = answers(state, now, horizon)?;
    let asks = ledger_map(state, "asks")?.cloned().unwrap_or_default();
    let floor = now - horizon as f64;
    let kept: Map<String, Value> = asks
        .into_iter()
        .filter(|(rid, ask)| {
            let Value::Object(a) = ask else { return false };
            epoch(a.get("ts")).unwrap_or(0) as f64 >= floor
                && (matches!(a.get("bound"), Some(Value::Bool(true))) || !settled(&ans, rid, a, names))
        })
        .collect();
    state.insert("asks".to_string(), Value::Object(kept));
    keep(state, &ans);
    Ok(ans)
}

/// `_Stat`: absent, unknown or observed (identity, size, ctime ns).
enum Stat {
    Absent,
    Unknown,
    Observed { dev: u64, ino: u64, size: u64, stamp: i64 },
}

fn ctime_ns(md: &fs::Metadata) -> i64 {
    md.ctime() * 1_000_000_000 + md.ctime_nsec()
}

fn stat(store: &ChatStore, room: &str) -> Stat {
    match fs::metadata(store.room_path(room)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stat::Absent,
        Err(_) => Stat::Unknown,
        Ok(md) => Stat::Observed { dev: md.dev(), ino: md.ino(), size: md.size(), stamp: ctime_ns(&md) },
    }
}

/// One span `_span` read: its rows (None where a line did not parse) with each one's end offset, the bytes the cap
/// cut, the file's size and ctime, and whether its text was all UTF-8.
struct Span {
    rows: Vec<(Option<Value>, u64)>,
    rest: u64,
    size: u64,
    stamp: i64,
    clean: bool,
}

/// `_span(room, ident, off, cap)`: the rows past `off` on the file `ident` names, at most `cap` bytes; None when it is
/// another file now or would not read.
fn span(store: &ChatStore, room: &str, ident: (u64, u64), off: u64, cap: u64) -> Option<Span> {
    // gen3 _span opens the room as every chat reader does.
    // fail-open-allow: a room that will not open is availability unknown, said as an unread span, never a clean zero
    let mut fh = fs::File::open(store.room_path(room)).ok()?;
    let md = fh.metadata().ok()?;
    if (md.dev(), md.ino()) != ident {
        return None;
    }
    fh.seek(SeekFrom::Start(off)).ok()?;
    let mut data = Vec::new();
    (&mut fh).take(cap).read_to_end(&mut data).ok()?;
    let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let rest = (data.len() - end) as u64;
    let (mut rows, mut at, mut clean) = (Vec::new(), off, true);
    for line in data[..end].split_inclusive(|b| *b == b'\n') {
        let row = match std::str::from_utf8(line) {
            Err(_) => {
                clean = false;
                None
            }
            Ok(text) => serde_json::from_str::<Value>(text.trim()).ok(),
        };
        at += line.len() as u64;
        rows.push((row, at));
    }
    Some(Span { rows, rest, size: md.size(), stamp: ctime_ns(&md), clean })
}

/// `_lanes()`: every room and DM lane, and whether both listings were read.
fn lanes(store: &ChatStore) -> (Vec<String>, bool) {
    let (mut out, mut whole) = (Vec::new(), true);
    for dm in [false, true] {
        match crate::readop::rooms(store, dm) {
            Ok(names) => out.extend(names),
            Err(_) => whole = false,
        }
    }
    (out, whole)
}

/// `_read_whole(proof)`: did this room's scan read to its end? A room proved gone did.
fn read_whole(proof: Option<&Value>) -> bool {
    let Some(Value::Object(p)) = proof else { return false };
    match str_of(p.get("availability")) {
        Some("absent") => true,
        Some("observed") => truthy(p.get("complete")) && !truthy(p.get("fault")),
        _ => false,
    }
}

fn at_json(dev: u64, ino: u64, off: u64) -> Value {
    json!([dev, ino, off])
}

fn obj_mut<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let slot = map.entry(key.to_string()).or_insert_with(|| Value::Object(Map::new()));
    if !slot.is_object() {
        *slot = Value::Object(Map::new());
    }
    slot.as_object_mut().expect("set to an object above")
}

/// Python's `==` of two stored generation values (`1 == 1.0`, ignoring null).
fn same_generation(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a.filter(|g| !g.is_null()), b.filter(|g| !g.is_null())) {
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (x, y) => x == y,
    }
}

fn gen_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        _ => None,
    }
}

fn set_proof_gen(proof: &mut Map<String, Value>, generation: i64, at: Option<Value>, complete: bool, clear_stamp: bool) {
    proof.insert("generation".into(), json!(generation));
    if let Some(at) = at {
        proof.insert("at".into(), at);
    }
    proof.insert("complete".into(), Value::Bool(complete));
    proof.insert("fault".into(), Value::Bool(false));
    if clear_stamp {
        proof.remove("stamp");
    }
}

fn take_obj(state: &mut Map<String, Value>, key: &str) -> Map<String, Value> {
    match state.remove(key) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn ask_rooms(asks: &Map<String, Value>) -> BTreeSet<String> {
    asks.values().filter_map(|a| str_of(a.get("room")).map(str::to_string)).collect()
}

/// Carry an owed-ask room cursor across a journal-proven `window_retention` cut (`state/rowhome/<room>.reborn`).
/// Fail-closed: returns `None` (forcing a full scan from byte 0) if the old file is not chained to `(dev, ino)` in
/// `.reborn`, if the mapped offset exceeds `size`, or if any held live ask in `room` cannot have its exact post-cut
/// spot proven.
fn carry_forward_reborn(
    store: &ChatStore,
    room: &str,
    proof: &mut Map<String, Value>,
    prev: [u64; 3],
    obs: (u64, u64, u64),
    asks: &mut Map<String, Value>,
) -> Option<u64> {
    let ([prev_dev, prev_ino, prev_off], (dev, ino, size)) = (prev, obs);
    if (prev_dev, prev_ino) == (dev, ino) {
        return None;
    }
    let (cut, mapped) = crate::rotate::carried_forward(store, room, prev_dev, prev_ino, prev_off, (dev, ino));
    let mapped_off = mapped.filter(|&o| cut && o <= size)?;
    let next_gen = if !asks.values().any(|a| str_of(a.get("room")) == Some(room)) {
        gen_i64(proof.get("generation")).unwrap_or(0).checked_add(1)?
    } else {
        if triple(proof.get("at")) != Some(prev) || !truthy(proof.get("generation")) {
            return None;
        }
        let proof_gen = proof.get("generation");
        let mut max_gen = gen_i64(proof_gen)?;
        let mut survived = Vec::new();
        for (aid, val) in asks.iter() {
            let Some(a) = val.as_object().filter(|a| str_of(a.get("room")) == Some(room)) else { continue };
            if let Some(g) = gen_i64(a.get("generation")) {
                max_gen = max_gen.max(g);
            }
            if !same_generation(a.get("generation"), proof_gen) {
                continue;
            }
            let [sdev, sino, send] = triple(a.get("spot"))?;
            if (sdev, sino) != (prev_dev, prev_ino) {
                return None;
            }
            let (ask_cut, ask_mapped) = crate::rotate::carried_forward(store, room, prev_dev, prev_ino, send, (dev, ino));
            let new_end = ask_mapped.filter(|&e| ask_cut && e <= mapped_off)?;
            if new_end > 0 {
                survived.push((aid.clone(), new_end));
            }
        }
        let next_gen = max_gen.checked_add(1)?;
        for (aid, new_end) in survived {
            if let Some(Value::Object(a)) = asks.get_mut(&aid) {
                a.insert("spot".into(), at_json(dev, ino, new_end));
                a.insert("generation".into(), json!(next_gen));
            }
        }
        next_gen
    };
    set_proof_gen(proof, next_gen, Some(at_json(dev, ino, mapped_off)), false, true);
    Some(mapped_off)
}

/// Resume a proven cursor, or upgrade a prejoined cursor that need not prove a held ask (gen3 `scan`'s reset test).
fn resume_offset(proof: &mut Map<String, Value>, prev: Option<&Value>, ident: (u64, u64), size: u64, stamp: i64,
                 has_ask: bool) -> Option<u64> {
    let [dev, ino, off] = triple(prev)?;
    if (dev, ino) != ident || off > size {
        return None;
    }
    if !truthy(proof.get("generation")) && !has_ask {
        // Upgrading a cursor does not retroactively deliver old history.
        set_proof_gen(proof, 1, Some(at_json(dev, ino, off)), true, false);
        proof.insert("progress".into(), at_json(dev, ino, off));
    }
    let stamp_moved = off == size && proof.get("stamp").is_some_and(|v| !v.is_null()) && proof.get("stamp").and_then(Value::as_i64) != Some(stamp);
    if triple(proof.get("progress").or_else(|| proof.get("at"))) != Some([dev, ino, off]) || !truthy(proof.get("generation")) || stamp_moved {
        return None;
    }
    Some(off)
}

/// What one [`scan`] read, and the replay floor it moved. Nothing a scan does is durable until [`commit`] saves it.
pub struct Scanned {
    pub read: u64,
    /// `{room: [dev, ino, offset]}`: the furthest each file has been read, forward only.
    pub floor: Map<String, Value>,
}

/// Make a scan durable, in this order: the owed ledger with its asks, answers and checkpoint (`cursor`) in ONE atomic
/// write, so a scan whose save fails moved nothing and its rows are read again; then the replay floor, which therefore
/// never runs ahead of a ledger that holds what was read below it; then gen3's `cur` file, a mirror kept only so a
/// rollback to gen3 resumes where this ledger is (gen5 never reads it back while the ledger holds a checkpoint).
fn commit(store: &ChatStore, seat: &str, state: &Map<String, Value>, scanned: Option<&Scanned>) -> Result<(), String> {
    save(&ledger_path(store, seat, "owed"), state)?;
    let Some(scanned) = scanned else { return Ok(()) };
    save(&ledger_path(store, seat, "floor"), &scanned.floor)?;
    if let Some(Value::Object(cursor)) = state.get("cursor") {
        // The mirror holds each room's trusted offset, never a capped re-read's progress (gen3 has no floor to stop it).
        let mut mirror = cursor.clone();
        if let Some(Value::Object(rooms)) = mirror.get_mut("rooms") {
            for (room, pos) in rooms.iter_mut() {
                let cur_val: &Value = pos;
                let pos_triple = triple(Some(cur_val));
                let trusted = scanned
                    .floor
                    .get(room)
                    .filter(|&f| triple(Some(f)).zip(pos_triple).is_some_and(|(f, p)| f[..2] == p[..2]));
                if let Some(trusted) = trusted {
                    *pos = trusted.clone();
                }
            }
        }
        // A mirror that did not write leaves gen3's resume behind gen5's; the ledger's own checkpoint is unaffected.
        let _ = save(&ledger_path(store, seat, "cur"), &mirror);
    }
    Ok(())
}

/// `scan(seat, names, state, now)`: fold the rows appended since this seat's last scan into `state` (asks to it,
/// answers by it). -> rows read and the replay floor. A seat's first scan baselines history: only rooms holding an ask
/// it already owes are read back.
pub fn scan(store: &ChatStore, seat: &str, names: &[String], state: &mut Map<String, Value>, now: f64, s: &Settings)
    -> Result<Scanned, String> {
    // The checkpoint is the ledger's own; gen3's cur file is read only for a ledger gen3 wrote (it has none).
    let cur = match state.get("cursor") {
        Some(Value::Object(cur)) => cur.clone(),
        _ => load(&ledger_path(store, seat, "cur"))?,
    };
    let mut rooms: Map<String, Value> = cur.get("rooms").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut faults: BTreeSet<String> = cur
        .get("faults")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let mut floor = load(&ledger_path(store, seat, "floor"))?;
    let first = !truthy(cur.get("rooms")) && !truthy(cur.get("baselined")) && floor.is_empty();
    let horizon_floor = now - s.horizon_s as f64;
    let mut ans = settle(state, names, now, s.horizon_s)?;
    let (mut asks, mut proofs, mut read) = (take_obj(state, "asks"), take_obj(state, "proofs"), 0);
    let (lanes, whole) = lanes(store);
    let listed: BTreeSet<&str> = lanes.iter().map(String::as_str).collect();
    let asked_rooms = ask_rooms(&asks);
    for room in asked_rooms.iter().filter(|r| !listed.contains(r.as_str())) {
        obj_mut(&mut proofs, room).insert("availability".into(), json!(if whole { "absent" } else { "unknown" }));
    }
    if whole {
        // A retired room's position goes with it; never on a guess.
        rooms.retain(|r, _| listed.contains(r.as_str()));
        faults.retain(|r| listed.contains(r.as_str()));
        floor.retain(|r, _| listed.contains(r.as_str()));
    }
    for room in &lanes {
        let proof = obj_mut(&mut proofs, room);
        let (dev, ino, size, stamp) = match stat(store, room) {
            Stat::Observed { dev, ino, size, stamp } => (dev, ino, size, stamp),
            Stat::Absent => { proof.insert("availability".into(), json!("absent")); continue; }
            Stat::Unknown => { proof.insert("availability".into(), json!("unknown")); continue; }
        };
        let has_ask = asked_rooms.contains(room);
        let same = |p: Option<[u64; 3]>| p.filter(|[d, i, o]| (*d, *i) == (dev, ino) && *o <= size).map(|[_, _, o]| o);
        let seen = same(triple(floor.get(room)));
        let mut prev_triple = triple(rooms.get(room));
        // The replay guard: nothing at or below what either checkpoint says this file was read to is filed as new.
        let guard = seen.max(same(prev_triple));
        if let Some(seen_off) = seen.filter(|s| !has_ask && same(prev_triple).is_none_or(|o| o < *s)) {
            // A lost or rewound cursor of a room that holds no ask resumes where this ledger last read it.
            prev_triple = Some([dev, ino, seen_off]);
        }
        let prev_val = prev_triple.map(|[d, i, o]| at_json(d, i, o));
        // A file a journal-proven retention cut replaced (state/rowhome/<room>.reborn) carries its cursor forward
        // (main 2b0dd844bd); the replay floor is per file, so the new file starts with no guard below the carried spot.
        let prev = resume_offset(proof, prev_val.as_ref(), (dev, ino), size, stamp, has_ask).or_else(|| {
            let old = (!faults.contains(room)).then(|| triple(rooms.get(room)))??;
            carry_forward_reborn(store, room, proof, old, (dev, ino, size), &mut asks)
        });
        let mut off = prev.unwrap_or(0);
        if prev.is_none() {
            faults.remove(room); // the rebuild must re-prove this generation
            let generation = proof.get("generation").and_then(Value::as_i64).unwrap_or(0) + 1;
            set_proof_gen(proof, generation, None, false, false);
        } else if faults.contains(room) {
            proof.insert("fault".into(), Value::Bool(true));
        }
        proof.insert("availability".into(), json!("observed"));
        if first && !has_ask {
            off = size; // first join baselines history
        }
        if off < size {
            let Some(got) = span(store, room, (dev, ino), off, s.scan_cap_bytes) else {
                proof.insert("availability".to_string(), json!("unknown"));
                continue;
            };
            if !got.clean {
                proof.insert("fault".to_string(), Value::Bool(true));
            }
            let generation = proof.get("generation").cloned().unwrap_or(Value::Null);
            let place = (room.clone(), dev, ino);
            for (row, end) in &got.rows {
                off = off.max(*end);
                let Some(Value::Object(m)) = row else {
                    proof.insert("fault".to_string(), Value::Bool(true));
                    continue;
                };
                read += 1;
                let aid = m.get("id").filter(|v| truthy(Some(v))).map(py_str).unwrap_or_default();
                if let Some(Value::Object(a)) = asks.get_mut(&aid) {
                    if str_of(a.get("room")) == Some(room.as_str()) {
                        a.insert("generation".to_string(), generation.clone());
                    }
                }
                if names_match(str_of(m.get("from")).unwrap_or(""), names) {
                    ans.add(m, &place, *end);
                    continue;
                }
                let ask = is_ask(m, names);
                if !(ask || crate::inbox::is_invite(m, names)) || aid.is_empty() || (epoch(m.get("ts")).unwrap_or(0) as f64) < horizon_floor {
                    continue;
                }
                // An obligation's page of this seat would be bound (no row this seat wrote answers it): see FLOORS.
                let key = commit_key(m);
                if answered(&ans, &aid, m.get("from"), names, &place, *end, key) {
                    continue;
                }
                if !asks.contains_key(&aid) && guard.is_some_and(|g| *end <= g) {
                    continue; // read before: the replay guard
                }
                let entry = asks.entry(aid.clone()).or_insert_with(|| {
                    let mut a = Map::new();
                    a.insert("room".to_string(), json!(room));
                    a.insert("from".to_string(), m.get("from").cloned().unwrap_or(Value::Null));
                    a.insert("ts".to_string(), m.get("ts").cloned().unwrap_or(Value::Null));
                    a.insert("spot".to_string(), at_json(dev, ino, *end));
                    a.insert("key".to_string(), key.map_or(Value::Null, int_json));
                    a.insert("text".to_string(), json!(row_text(str_of(m.get("text")).unwrap_or(""), Some(&aid), MAX_BYTES)));
                    a.insert("told".to_string(), json!(0));
                    if !ask {
                        a.insert("kind".to_string(), json!("invite"));
                    }
                    Value::Object(a)
                });
                if let Value::Object(a) = entry {
                    a.insert("generation".to_string(), generation.clone());
                }
            }
            proof.insert("complete".to_string(), Value::Bool(off >= got.size && got.rest == 0));
            proof.insert("stamp".to_string(), json!(got.stamp));
        } else {
            proof.insert("complete".to_string(), Value::Bool(true));
            proof.insert("stamp".to_string(), json!(stamp));
        }
        // Two positions: `progress`, where this scan's (possibly capped) proof re-read stopped, which gen5 resumes from;
        // and the trusted one, forward only, which a proof re-read never lowers. gen3 reads a room's proof `at` and its
        // cur offset as one resume point (owedasks.py scan's reset test) and has no floor, so `at` and the cur mirror
        // carry the trusted offset: a gen3 reader resumes there, and never re-reads history it would file as new.
        let trusted = off.max(guard.unwrap_or(0));
        proof.insert("progress".to_string(), at_json(dev, ino, off));
        proof.insert("at".to_string(), at_json(dev, ino, trusted));
        rooms.insert(room.clone(), at_json(dev, ino, off));
        floor.insert(room.clone(), at_json(dev, ino, trusted));
    }
    state.insert("asks".into(), Value::Object(asks));
    keep(state, &ans);
    settle(state, names, now, s.horizon_s)?;
    // What this scan proved, read before the proofs are pruned: a cut span, a failed stat or a partial room listing must
    // not read as a clean zero.
    faults.extend(lanes.iter().filter(|r| proofs.get(*r).is_some_and(|p| truthy(p.get("fault")))).cloned());
    let mut gaps: Vec<String> = lanes.iter().filter(|r| !read_whole(proofs.get(*r))).cloned().collect();
    if !whole {
        gaps.push("the room listing".to_string());
    }
    gaps.sort();
    state.insert("gaps".into(), json!(gaps));
    let held = state.get("asks").and_then(Value::as_object).map(ask_rooms).unwrap_or_default();
    proofs.retain(|r, _| held.contains(r));
    state.insert("proofs".to_string(), Value::Object(proofs));
    let mut cursor = Map::new();
    cursor.insert("baselined".to_string(), Value::Bool(true));
    cursor.insert("faults".to_string(), json!(faults.into_iter().collect::<Vec<_>>()));
    cursor.insert("rooms".to_string(), Value::Object(rooms));
    state.insert("cursor".to_string(), Value::Object(cursor));
    state.insert("scanned".to_string(), json!(now));
    Ok(Scanned { read, floor })
}

/// `_locked`: the seat's ledger lock, waited for at most `wait` seconds; None past it, or when the file won't open.
fn locked(store: &ChatStore, seat: &str, wait: f64) -> Option<LockGuard> {
    let path = ledger_path(store, seat, "lock");
    make_dir(path.parent()?).ok()?;
    let wait = if wait.is_finite() { wait.clamp(0.0, 60.0) } else { 0.0 };
    LockGuard::exclusive_until(&path, Instant::now() + fleetd_infra::time::safe_duration_secs(wait), Duration::from_millis(20)).ok()
}

/// `_owed_work`'s one pass over the seat's ledger under its lock: the scan when `scan_asked` and the ledger is
/// `chat.owed_ask_scan_every_s` old, then the told marks of `marks` (`mark_told`: each id the ledger holds is told at
/// `now`), the ledger saved when either wrote. -> whether it scanned. Err is a ledger that did not read or write, left
/// as it was; a lock not had in `chat.owed_ask_lock_wait_s` does nothing (a lost mark says its ask once more).
pub fn work(store: &ChatStore, seat: &str, names: &[String], marks: &[String], scan_asked: bool, now: f64, s: &Settings)
    -> Result<bool, String> {
    if seat.is_empty() || (marks.is_empty() && !scan_asked) {
        return Ok(false);
    }
    let Some(_lock) = locked(store, seat, s.lock_wait_s) else {
        return Ok(false);
    };
    let path = ledger_path(store, seat, "owed");
    let mut state = load(&path)?;
    let scanned = float_or_zero(state.get("scanned")).ok_or("ValueError: owed state's scanned is not a number")?;
    let scanning = scan_asked && now - scanned >= s.scan_every_s as f64;
    let pass_scan = if scanning {
        Some(scan(store, seat, names, &mut state, now, s)?)
    } else {
        None
    };
    if !marks.is_empty() {
        if let Some(Value::Object(asks)) = state.get_mut("asks") {
            for id in marks {
                if let Some(Value::Object(ask)) = asks.get_mut(id) {
                    ask.insert("told".to_string(), json!(now));
                }
            }
        }
    }
    if pass_scan.is_some() || !marks.is_empty() {
        commit(store, seat, &state, pass_scan.as_ref())?;
    }
    Ok(pass_scan.is_some())
}

/// `redact_ask(row_id, tombstone)`: replace any cached ask snippet for `row_id` across every seat's ledger with the
/// tombstone, each under its seat's ledger lock. The redaction door calls it once the room is rewritten
/// (redactrow.scrub), and again on a retry of a row already redacted: it is idempotent. `Err` names every ledger it
/// could not scrub (a lock not had, a ledger that did not read or write, a directory that did not list), so the door
/// says the redaction is incomplete rather than claiming a full scrub; gen3 skips such a ledger silently.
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
        let Some(_lock) = locked(store, &seat, s.lock_wait_s) else {
            failed.push(format!("owed.{seat}: its ledger lock was not had"));
            continue;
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
fn acked(by: Option<&BTreeSet<Option<String>>>, sender: Option<&Value>, names: &[String]) -> bool {
    let Some(by) = by.filter(|by| !by.is_empty()) else { return false };
    let withdrawn = match sender {
        None | Some(Value::Null) => by.iter().any(|t| t.as_deref().is_some_and(|t| t.starts_with("withdrawn:"))),
        Some(sender) => str_of(Some(sender)).and_then(canonical).is_some_and(|c| by.contains(&Some(format!("withdrawn:{c}")))),
    };
    withdrawn || names.iter().filter_map(|n| canonical(n)).any(|c| by.contains(&Some(c)))
}

/// `read._ROW_ID.fullmatch(aid)`: 8 to 64 lowercase hex digits.
fn row_id(aid: &str) -> bool {
    (8..=64).contains(&aid.len()) && aid.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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

/// `due(seat, names, now, scan_first=False, report)`: the seat's due rows in `due`'s order and `report["stale"]`
/// (whether a scan is owed). Err is the raise `due` would raise on an unreadable or corrupt ledger (its type and text).
/// The seat's names (`address.seat_names`: it and its live aliases, a roster read) are asked only of an ask due to be
/// said, as gen3 asks them.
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
    let proofs = ledger_map(&state, "proofs")?;
    let mut rooms: BTreeMap<String, Arc<Acks>> = BTreeMap::new();
    for (aid, ask) in order {
        let Some(at) = epoch(ask.get("ts")).map(|e| e as f64) else { continue };
        let told = float_or_zero(ask.get("told")).ok_or("ValueError: an owed ask's told is not a number")?;
        if now - at < after || now - told < after {
            continue;
        }
        let room = text_or(ask.get("room"), "");
        if let Some(read) = names.take() {
            known = read();
        }
        let by = rooms.entry(room.clone()).or_insert_with(|| ack_map(store, &room)).get(aid.as_str());
        if acked(by, ask.get("from"), &known) {
            continue;
        }
        let place = if room.starts_with(DM_PREFIX) { "dm".to_string() } else { format!("#{room}") };
        let sender = launder(&text_or(ask.get("from"), "?"));
        let text = text_or(ask.get("text"), "");
        let proof = proofs.and_then(|p| p.get(&room)).and_then(Value::as_object).unwrap_or(&empty);
        let availability = str_of(proof.get("availability"));
        let generation = ask.get("generation").filter(|g| !g.is_null());
        let same = same_generation(generation, proof.get("generation"));
        let live = availability == Some("observed") && generation.is_some() && same && row_id(aid);
        if !live {
            let absent = availability == Some("absent")
                || (availability == Some("observed") && !same && truthy(proof.get("complete")) && !truthy(proof.get("fault")));
            let detail = if absent { "not on the live bus" } else { "live identity unproven" };
            out.push((Some(aid.clone()), format!("[fleet chat] UNKNOWN owed ask: @{sender}'s [ACT] {} in {place} ({detail}). \
                The obligation is retained, not acked; ask @{sender} for the original or reply to them: {text}",
                clip(&launder(aid), MAX_BYTES))));
            continue;
        }
        let mins = ((now - at) / 60.0).floor() as i64;
        let line = if str_of(ask.get("kind")) == Some("invite") {
            format!("[fleet chat] OWED INVITE: @{sender} invited you to a meeting in {place} {mins}m ago and you haven't joined. \
                Join and speak: `fleet chat meld say {room} --marker YIELD \"...\"`, or `fleet chat ack {aid} done|blocked`: {text}")
        } else if matches!(ask.get("bound"), Some(Value::Bool(true))) {
            format!("[fleet chat] OWED ASK: @{sender}'s page {aid} in {place}, {mins}m ago, is not closed. Only your ack of it \
                closes it, `fleet chat ack {aid} done|blocked`; a reply or a post naming @{sender} does not: {text}")
        } else {
            format!("[fleet chat] OWED ASK: @{sender}'s [ACT] {aid} in {place}, {mins}m ago, has no answer from you. Reply to it, \
                name @{sender} in a post, or `fleet chat ack {aid} done --reply ROWID|--sha SHA|--task ID` \
                (`blocked --note WHY` if not done): {text}")
        };
        out.push((Some(aid.clone()), line));
    }
    Ok((out, stale))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const NOW: f64 = 1_790_000_000.0; // 2026-09-21T14:13:20Z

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

    fn limits(scan_every_s: i64) -> Settings {
        Settings { after_s: 1800, horizon_s: 86_400, scan_every_s, scan_cap_bytes: 1 << 20, lock_wait_s: 1.0 }
    }

    fn asks(store: &ChatStore) -> Map<String, Value> {
        load(&ledger_path(store, "bob", "owed")).unwrap().get("asks").and_then(Value::as_object).cloned().unwrap_or_default()
    }

    fn ts(at: f64) -> String {
        fleetd_infra::time::UtcTimestamp::from_unix_parts(at as i64, 0).unwrap().format_utc_seconds()
    }

    /// gen3 owedasks.rs a_scan_files_asks_and_a_reply_settles_one_for_good: a first scan baselines history; an [ACT] ask
    /// and a meeting invite are filed, a plain mention is not; a reply settles the ask, and the kept answer still settles it
    /// on the next scan; a ledger scanned under scan_every_s ago is not scanned again.
    #[test]
    fn a_scan_files_asks_and_a_reply_settles_one_for_good() {
        let (root, store) = chat("settle");
        let names = vec!["bob".to_string()];
        let at = ts(NOW - 600.0);
        append(&root, &json!({"id": "old1", "from": "alice", "ts": at, "text": "@bob [ACT] before you joined"}));
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        assert!(asks(&store).is_empty(), "history was owed");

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
        assert!(!asks(&store).contains_key("a1"), "a reply left the ask owed");
        assert!(asks(&store).contains_key("i1"));
        assert!(work(&store, "bob", &names, &[], true, NOW + 3.0, &limits(0)).unwrap());
        assert!(!asks(&store).contains_key("a1"), "the kept answer was lost");
        assert!(!work(&store, "bob", &names, &[], true, NOW + 4.0, &limits(60)).unwrap(), "a fresh ledger was scanned");
        let _ = fs::remove_dir_all(&root);
    }

    /// mark_told: each said id the ledger holds is told at the pass's time, an id it does not hold is no new ask, and a
    /// mark alone scans nothing.
    #[test]
    fn told_marks_stamp_the_said_asks_and_scan_nothing() {
        let (root, store) = chat("told");
        let names = ["bob".to_string()];
        fs::create_dir_all(ledger_path(&store, "bob", "cur").parent().unwrap()).unwrap();
        fs::write(ledger_path(&store, "bob", "cur"), r#"{"baselined":true}"#).unwrap();
        append(&root, &json!({"id": "alice", "from": "alice", "ts": ts(NOW - 600.0), "text": "@bob [ACT] check"}));
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        let scanned = load(&ledger_path(&store, "bob", "owed")).unwrap()["scanned"].clone();
        assert!(!work(&store, "bob", &names, &["alice".into(), "nobody".into()], false, NOW + 5.0, &limits(0)).unwrap());
        let held = asks(&store);
        assert_eq!(held.keys().map(String::as_str).collect::<Vec<_>>(), ["alice"]);
        assert_eq!(held["alice"]["told"].as_f64(), Some(NOW + 5.0));
        assert_eq!(load(&ledger_path(&store, "bob", "owed")).unwrap()["scanned"], scanned, "a mark alone scanned");
        let _ = fs::remove_dir_all(&root);
    }

    /// gen3 owed_facts.rs each_due_ask_is_worded_as_due_words_it_in_ts_order, and its ack cases: the unread-span line,
    /// then each due ask in ts order, worded as gen3's due() words it; the seat's own ack (under any of its names) or the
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
                "aaaa0002": {"room": "fleet", "from": "lead", "ts": "2026-09-21T13:00:00Z", "text": "review it", "generation": 7},
                "aaaa0001": {"room": "dm-lead", "from": "lead", "ts": "2026-09-21T12:00:00Z", "kind": "invite", "text": "join", "generation": 3},
                "aaaa0003": {"room": "fleet", "from": "boss\u{7}", "ts": "2026-09-21T13:00:00Z", "bound": true, "generation": 7.0},
                "zz": {"room": "fleet", "from": null, "ts": "2026-09-21T13:00:00Z", "generation": 9},
                "aaaa0004": {"room": "fleet", "from": "lead", "ts": "2026-09-21T13:00:00Z", "generation": 7},
                "aaaa0005": {"room": "fleet", "from": "lead", "ts": "2026-09-21T13:00:00Z", "generation": 7},
            },
            "gaps": ["fleet", "the room listing"],
            "proofs": {"fleet": {"availability": "observed", "generation": 7, "complete": true},
                       "dm-lead": {"availability": "observed", "generation": 3}},
            "scanned": NOW - 100.0,
        }).to_string()).unwrap();
        fs::create_dir_all(store.ack_path("fleet").parent().unwrap()).unwrap();
        fs::write(store.ack_path("fleet"), concat!(
            r#"{"row":"aaaa0004","seat":"@Old-A","state":"done"}"#, "\n",
            r#"{"row":"aaaa0005","seat":"lead","state":"withdrawn"}"#, "\n",
        )).unwrap();
        let (rows, stale) = due(&store, "seat-a", none, NOW, &limits(60)).unwrap();
        assert!(stale);
        let want: Vec<(Option<String>, String)> = vec![
            (None, "[fleet chat] UNKNOWN owed ask source: unread spans in fleet, the room listing. Obligations are retained, not cleared.".into()),
            (Some("aaaa0001".into()), "[fleet chat] OWED INVITE: @lead invited you to a meeting in dm 133m ago and you haven't joined. Join and speak: `fleet chat meld say dm-lead --marker YIELD \"...\"`, or `fleet chat ack aaaa0001 done|blocked`: join".into()),
            (Some("aaaa0002".into()), "[fleet chat] OWED ASK: @lead's [ACT] aaaa0002 in #fleet, 73m ago, has no answer from you. Reply to it, name @lead in a post, or `fleet chat ack aaaa0002 done --reply ROWID|--sha SHA|--task ID` (`blocked --note WHY` if not done): review it".into()),
            (Some("aaaa0003".into()), "[fleet chat] OWED ASK: @boss's page aaaa0003 in #fleet, 73m ago, is not closed. Only your ack of it closes it, `fleet chat ack aaaa0003 done|blocked`; a reply or a post naming @boss does not: ".into()),
            (Some("zz".into()), "[fleet chat] UNKNOWN owed ask: @?'s [ACT] zz in #fleet (not on the live bus). The obligation is retained, not acked; ask @? for the original or reply to them: ".into()),
        ];
        assert_eq!(rows, want);
        fs::write(&path, "[1]").unwrap();
        assert!(due(&store, "seat-a", none, NOW, &limits(60)).unwrap_err().starts_with("ValueError: "));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn owedasks_due_uses_settled_ledger_and_ack_cache_and_invalidates_fail_closed() {
        use std::sync::Barrier;

        let rchar = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .and_then(|v| v.trim().parse().ok())
                .expect("rchar line")
        };

        let (root, store) = chat("due-speed");
        fs::write(root.join("settings.json"), "{}").unwrap();
        let owed_path = ledger_path(&store, "seat-a", "owed");
        fs::create_dir_all(owed_path.parent().unwrap()).unwrap();

        // Build a ~25 KB owed ledger with 20 due asks in `fleet-rebuild`.
        let mut asks_map = Map::new();
        let pad = "p".repeat(1_000);
        for i in 0..20u64 {
            let aid = format!("aaaa{:012x}", i);
            asks_map.insert(
                aid,
                json!({
                    "room": "fleet-rebuild",
                    "from": "lead",
                    "ts": "2026-09-21T12:00:00Z",
                    "text": format!("ask-{i} {pad}"),
                    "generation": 7,
                    "told": 0,
                }),
            );
        }
        let doc = json!({
            "asks": asks_map,
            "proofs": {"fleet-rebuild": {"availability": "observed", "generation": 7, "complete": true}},
            "scanned": NOW - 10.0,
        })
        .to_string();
        assert!(doc.len() > 20_000, "owed fixture len={}", doc.len());
        fs::write(&owed_path, &doc).unwrap();

        // Build a ~500 KB ack file for `fleet-rebuild`.
        let ack_path = store.ack_path("fleet-rebuild");
        fs::create_dir_all(ack_path.parent().unwrap()).unwrap();
        let mut ack_body = String::with_capacity(550_000);
        for i in 0..3_000u64 {
            let rid = format!("{:016x}", 0x2000_0000_0000_0000u64 + i);
            let line = json!({
                "note": format!("ack-pad-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"),
                "row": rid,
                "seat": "other-seat",
                "state": "done",
                "ts": "2026-09-21T12:00:00Z",
            });
            ack_body.push_str(&line.to_string());
            ack_body.push('\n');
        }
        fs::write(&ack_path, &ack_body).unwrap();

        // Let both files settle past statkey's 2s racy window once.
        std::thread::sleep(Duration::from_millis(2_100));

        let lim = limits(60);
        let names = || vec!["seat-a".to_string()];

        // Warm caches.
        let (rows, stale) = due(&store, "seat-a", names, NOW, &lim).unwrap();
        assert!(!stale);
        assert_eq!(rows.len(), 20);

        // Single-thread repeat: 20 calls must NOT re-read the 25 KB owed ledger or 500 KB ack file.
        let b0 = rchar();
        for _ in 0..20 {
            let (rows, stale) = due(&store, "seat-a", names, NOW, &lim).unwrap();
            assert!(!stale);
            assert_eq!(rows.len(), 20);
        }
        let single_delta = rchar().saturating_sub(b0);
        assert!(
            single_delta < 8_192,
            "20x owedasks::due on settled 25 KB ledger + 500 KB ack file read {single_delta} bytes (expected < 8 KB; uncached reads > 500 KB)"
        );

        // Concurrent repeat: 8 threads x 10 calls must stay bounded with zero ack-tail thrashing.
        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let b = Arc::clone(&barrier);
            let r = root.clone();
            let lim_c = lim.clone();
            handles.push(std::thread::spawn(move || {
                let s = ChatStore::new(&r, &r);
                b.wait();
                let before = rchar();
                for _ in 0..10 {
                    let (rows, _) = due(&s, "seat-a", || vec!["seat-a".to_string()], NOW, &lim_c).unwrap();
                    assert_eq!(rows.len(), 20);
                }
                rchar().saturating_sub(before)
            }));
        }
        let conc_rchar: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert!(
            conc_rchar < 32_768,
            "8 concurrent threads x 10 owedasks::due read {conc_rchar} bytes (expected < 32 KB)"
        );

        // Invalidation 1: appending an ack immediately closes that ask.
        crate::pending::record(
            &store,
            "fleet-rebuild",
            &crate::pending::Act {
                seat: "seat-a",
                keys: &["aaaa000000000000".to_string()],
                state: "done",
                session: None,
                note: None,
                evidence: None,
            },
        )
        .unwrap();
        let (after_ack, _) = due(&store, "seat-a", names, NOW, &lim).unwrap();
        assert_eq!(after_ack.len(), 19, "new ack must immediately close ask aaaa000000000000");

        // Invalidation 2: marking an ask told via work() immediately hides it.
        assert!(!work(&store, "seat-a", &["seat-a".to_string()], &["aaaa000000000001".to_string()], false, NOW, &lim).unwrap());
        let (after_told, _) = due(&store, "seat-a", names, NOW, &lim).unwrap();
        assert_eq!(after_told.len(), 18, "work() told-mark must immediately invalidate ledger cache");

        // Invalidation 3: corrupt ledger fails closed (never serves stale cached Ok).
        let tmp = owed_path.with_extension("tmp");
        fs::write(&tmp, "{broken").unwrap();
        fs::rename(&tmp, &owed_path).unwrap();
        assert!(
            due(&store, "seat-a", names, NOW, &lim).unwrap_err().starts_with("JSONDecodeError: "),
            "corrupt ledger must fail closed immediately"
        );

        // Invalidation 4: restoring valid JSON recovers cleanly (errors are never cached).
        fs::write(&tmp, &doc).unwrap();
        fs::rename(&tmp, &owed_path).unwrap();
        let (recovered, _) = due(&store, "seat-a", names, NOW, &lim).unwrap();
        assert_eq!(recovered.len(), 19);

        // Invalidation 5: removing ledger returns empty + stale immediately.
        fs::remove_file(&owed_path).unwrap();
        let (gone, stale) = due(&store, "seat-a", names, NOW, &lim).unwrap();
        assert!(gone.is_empty() && stale);

        let _ = fs::remove_dir_all(&root);
    }

    fn append_room(root: &Path, room: &str, row: &Value) {
        let mut fh = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(format!("{room}.jsonl")))
            .unwrap();
        writeln!(fh, "{row}").unwrap();
    }

    fn ask_keys(store: &ChatStore) -> Vec<String> {
        let mut keys: Vec<String> = asks(store).keys().cloned().collect();
        keys.sort();
        keys
    }

    /// gen3 `redactrow.scrub` -> `owedasks.redact_ask`: redacting a row through the redaction door replaces its cached
    /// snippet in every seat's ledger with the tombstone's text and invalidates the settled ledger cache.
    #[test]
    fn a_redaction_replaces_the_cached_snippet() {
        let (root, store) = chat("redact-scrub");
        let names = vec!["bob".to_string()];
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        append(
            &root,
            &json!({"id": "0000000000a1", "from": "alice", "ts": ts(NOW - 600.0), "text": "@bob [ACT] the passphrase is swordfish"}),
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
        fs::write(root.join("settings.json"), r#"{"chat.owed_ask_lock_wait_s": 0.05}"#).unwrap();
        let names = ["bob".to_string()];
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        append(
            &root,
            &json!({"id": "0000000000a2", "from": "alice", "ts": ts(NOW - 600.0), "text": "@bob [ACT] secret-token-xyz"}),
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

    /// THE CHECKPOINT INVARIANT (12-04): a lost checkpoint never files an old row as a new ask. Here the checkpoint is
    /// the ledger's own, so a lost cur file changes nothing; and a lost ledger beside the replay floor files only what
    /// was posted since: never history, never an ask it held before.
    #[test]
    fn a_lost_checkpoint_never_replays_old_rows_as_new_asks() {
        let (root, store) = chat("lost-checkpoint");
        let names = vec!["bob".to_string()];
        let at = ts(NOW - 600.0);
        append_room(&root, "main", &json!({"id": "0000000000h1", "from": "alice", "ts": at, "text": "@bob [ACT] old history"}));
        append_room(&root, "ops", &json!({"id": "0000000000h2", "from": "alice", "ts": at, "text": "@bob [ACT] old ops"}));
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        assert!(ask_keys(&store).is_empty());

        append_room(&root, "main", &json!({"id": "0000000000a1", "from": "alice", "ts": at, "text": "@bob [ACT] held"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 100.0, &limits(0)).unwrap());
        assert_eq!(ask_keys(&store), ["0000000000a1"]);

        // Lost cur mirror alone changes nothing; held ask stays proven live.
        fs::remove_file(ledger_path(&store, "bob", "cur")).unwrap();
        assert!(work(&store, "bob", &names, &[], true, NOW + 200.0, &limits(0)).unwrap());
        assert_eq!(ask_keys(&store), ["0000000000a1"]);
        let (said, _) = due(&store, "bob", || names.clone(), NOW + 2200.0, &limits(60)).unwrap();
        assert!(!said.is_empty() && said.iter().all(|(_, l)| l.starts_with("[fleet chat] OWED ASK")), "{said:?}");

        // The whole ledger lost, its gen3 mirror too: only what was posted since is filed.
        fs::remove_file(ledger_path(&store, "bob", "owed")).unwrap();
        fs::remove_file(ledger_path(&store, "bob", "cur")).unwrap();
        append_room(&root, "ops", &json!({"id": "0000000000a4", "from": "carol", "ts": at, "text": "@bob [ACT] posted after the loss"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 300.0, &limits(0)).unwrap());
        assert_eq!(ask_keys(&store), ["0000000000a4"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// THE CHECKPOINT INVARIANT, rewound: a checkpoint written back to offset 0 re-reads to prove held asks and never
    /// files history as new.
    #[test]
    fn a_rewound_checkpoint_never_replays_old_rows_as_new_asks() {
        let (root, store) = chat("rewound-checkpoint");
        let names = ["bob".to_string()];
        let at = ts(NOW - 600.0);
        append_room(&root, "main", &json!({"id": "0000000000h1", "from": "alice", "ts": at, "text": "@bob [ACT] old history"}));
        append_room(&root, "ops", &json!({"id": "0000000000h2", "from": "alice", "ts": at, "text": "@bob [ACT] old ops"}));
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        append_room(&root, "main", &json!({"id": "0000000000a1", "from": "alice", "ts": at, "text": "@bob [ACT] held"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 100.0, &limits(0)).unwrap());

        let owed = ledger_path(&store, "bob", "owed");
        let mut state = load(&owed).unwrap();
        for (_, pos) in state["cursor"]["rooms"].as_object_mut().unwrap().iter_mut() {
            pos.as_array_mut().unwrap()[2] = json!(0);
        }
        save(&owed, &state).unwrap();

        assert!(work(&store, "bob", &names, &[], true, NOW + 200.0, &limits(0)).unwrap());
        assert_eq!(ask_keys(&store), ["0000000000a1"]);
        append_room(&root, "ops", &json!({"id": "0000000000a3", "from": "carol", "ts": at, "text": "@bob [ACT] new"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 300.0, &limits(0)).unwrap());
        assert_eq!(ask_keys(&store), ["0000000000a1", "0000000000a3"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// Codex HOLD 18170b32 (1): a scan whose ledger save fails moves nothing, so the next scan reads its rows again.
    #[test]
    fn a_scan_whose_save_fails_reads_its_rows_again() {
        let (root, store) = chat("failed-save");
        let names = ["bob".to_string()];
        let at = ts(NOW - 600.0);
        assert!(work(&store, "bob", &names, &[], true, NOW, &limits(0)).unwrap());
        append(&root, &json!({"id": "0000000000a1", "from": "alice", "ts": at, "text": "@bob [ACT] read by failed scan"}));
        let mut state = load(&ledger_path(&store, "bob", "owed")).unwrap();
        let scanned = scan(&store, "bob", &names, &mut state, NOW + 100.0, &limits(0)).unwrap();
        assert_eq!(scanned.read, 1);
        assert!(state["asks"].get("0000000000a1").is_some());
        // The save failed: `state` and `scanned` are dropped unwritten.
        drop((state, scanned));
        assert!(work(&store, "bob", &names, &[], true, NOW + 200.0, &limits(0)).unwrap());
        assert_eq!(ask_keys(&store), ["0000000000a1"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// Codex HOLD 18170b32 (2): a capped proof re-read takes multiple passes and never lowers the replay floor or
    /// refiles history, and the gen3 `cur` mirror keeps the trusted offset.
    #[test]
    fn a_capped_proof_rebuild_never_lowers_the_floor() {
        let (root, store) = chat("capped-rebuild");
        let names = ["bob".to_string()];
        let at = ts(NOW - 600.0);
        for k in 0..60 {
            append(
                &root,
                &json!({"id": format!("00000000f{k:03}"), "from": "alice", "ts": at, "text": format!("@bob [ACT] history ask {k} {}", "x".repeat(80))}),
            );
        }
        append(&root, &json!({"id": "0000000000a1", "from": "carol", "ts": at, "text": "@bob [ACT] the held ask"}));
        let md = fs::metadata(store.room_path("main")).unwrap();
        assert!(md.len() > 2 * 4096, "room must need >1 capped span: {}", md.len());
        let spot = json!([md.dev(), md.ino(), md.len()]);
        save(
            &ledger_path(&store, "bob", "cur"),
            &serde_json::from_value(json!({"rooms": {"main": spot}, "baselined": true})).unwrap(),
        )
        .unwrap();
        let held = json!({"asks": {"0000000000a1": {"room": "main", "from": "carol", "ts": at, "spot": spot, "text": "held", "told": 0}}});
        save(&ledger_path(&store, "bob", "owed"), &serde_json::from_value(held).unwrap()).unwrap();

        let capped = Settings { after_s: 1800, horizon_s: 86_400, scan_every_s: 0, scan_cap_bytes: 4096, lock_wait_s: 1.0 };
        for pass in 0..4 {
            assert!(work(&store, "bob", &names, &[], true, NOW + 100.0 * f64::from(pass + 1), &capped).unwrap());
            assert_eq!(ask_keys(&store), ["0000000000a1"], "pass {pass} refiled history");
            let cur_mirror = load(&ledger_path(&store, "bob", "cur")).unwrap();
            assert_eq!(cur_mirror["rooms"]["main"], spot, "pass {pass} lowered cur mirror");
        }
        let final_state = load(&ledger_path(&store, "bob", "owed")).unwrap();
        assert_eq!(final_state["gaps"], json!([]), "rebuild never finished: {final_state:?}");
        let _ = fs::remove_dir_all(&root);
    }

    fn rotate_room(root: &Path, store: &ChatStore, cut: usize, record: bool) -> (u64, u64) {
        let path = root.join("main.jsonl");
        let old_md = fs::metadata(&path).unwrap();
        let old = (old_md.dev(), old_md.ino());
        let raw = fs::read(&path).unwrap();
        assert!(cut <= raw.len(), "cut {cut} exceeds room size {}", raw.len());
        let tmp = root.join(".main.jsonl.rot");
        fs::write(&tmp, &raw[cut..]).unwrap();
        fs::rename(&tmp, &path).unwrap();
        let new_md = fs::metadata(&path).unwrap();
        let new = (new_md.dev(), new_md.ino());
        assert_ne!(old, new, "rotation must replace room with a new inode");
        if record {
            crate::rotate::record_reborn(store, "main", old, new, cut as u64).unwrap();
        }
        new
    }

    #[test]
    fn reborn_window_cut_carries_owedasks_cursor_forward_without_unread_span_crawl() {
        let (root, store) = chat("reborn-carry");
        let names = vec!["bob".to_string()];
        let cap_lim = Settings {
            after_s: 1800,
            horizon_s: 86_400,
            scan_every_s: 0,
            scan_cap_bytes: 4096,
            lock_wait_s: 1.0,
        };
        let at = ts(NOW - 600.0);
        let pad = "x".repeat(160);
        append(&root, &json!({"id": "p0000001", "from": "alice", "ts": at, "text": format!("prefix-1 {pad}")}));
        let cut1 = fs::metadata(root.join("main.jsonl")).unwrap().len() as usize;
        append(&root, &json!({"id": "p0000002", "from": "alice", "ts": at, "text": format!("prefix-2 {pad}")}));
        let after_p2 = fs::metadata(root.join("main.jsonl")).unwrap().len() as usize;
        let cut2 = after_p2 - cut1;
        for i in 0..80u32 {
            append(&root, &json!({"id": format!("f{i:07}"), "from": "carol", "ts": at, "text": format!("filler-{i} {pad}")}));
        }
        let pre_size = fs::metadata(root.join("main.jsonl")).unwrap().len();
        assert!(pre_size > 16_384, "fixture must exceed 4x scan_cap_bytes: {pre_size}");

        // Baseline bob at EOF (no held asks, no gaps).
        assert!(work(&store, "bob", &names, &[], true, NOW, &cap_lim).unwrap());
        assert_eq!(load(&ledger_path(&store, "bob", "owed")).unwrap()["gaps"], json!([]));

        // Simulate a retention cut (new inode + .reborn record) and append one new [ACT] ask after the cut.
        let (new_dev, new_ino) = rotate_room(&root, &store, cut1, true);
        let retained_size = fs::metadata(root.join("main.jsonl")).unwrap().len();
        assert!(retained_size > cap_lim.scan_cap_bytes * 3);
        append(&root, &json!({"id": "a000000000000001", "from": "alice", "ts": at, "text": "@bob [ACT] after cut"}));
        let post_size = fs::metadata(root.join("main.jsonl")).unwrap().len();

        // One scan must carry forward across .reborn instead of rewinding to 0 and reporting unread spans.
        assert!(work(&store, "bob", &names, &[], true, NOW + 10.0, &cap_lim).unwrap());
        let owed = load(&ledger_path(&store, "bob", "owed")).unwrap();
        assert_eq!(owed["gaps"], json!([]), "reborn cut must not trigger unread-span crawl: {owed:?}");
        let cur = load(&ledger_path(&store, "bob", "cur")).unwrap();
        assert_eq!(cur["rooms"]["main"], json!([new_dev, new_ino, post_size]), "cursor must catch up to EOF in one pass");
        assert!(asks(&store).contains_key("a000000000000001"), "post-cut ask must be filed immediately");

        // Multi-hop: reply settles the ask, then two consecutive .reborn cuts happen before bob scans again.
        append(&root, &json!({"id": "b000000000000001", "from": "bob", "ts": at, "reply_to": "a000000000000001", "text": "done"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 20.0, &cap_lim).unwrap());
        assert!(asks(&store).is_empty());

        rotate_room(&root, &store, cut2, true);
        let first_line_len = fs::read(root.join("main.jsonl")).unwrap().iter().position(|&b| b == b'\n').unwrap() + 1;
        let (hop_dev, hop_ino) = rotate_room(&root, &store, first_line_len, true);
        let hop_size = fs::metadata(root.join("main.jsonl")).unwrap().len();
        assert!(work(&store, "bob", &names, &[], true, NOW + 30.0, &cap_lim).unwrap());
        let owed2 = load(&ledger_path(&store, "bob", "owed")).unwrap();
        assert_eq!(owed2["gaps"], json!([]), "multi-hop reborn cuts must carry forward cleanly: {owed2:?}");
        let cur2 = load(&ledger_path(&store, "bob", "cur")).unwrap();
        assert_eq!(cur2["rooms"]["main"], json!([hop_dev, hop_ino, hop_size]));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reborn_window_cut_proves_held_asks_and_fails_closed_without_reborn_or_on_fault() {
        let (root, store) = chat("reborn-held-failclosed");
        let names = vec!["bob".to_string()];
        let big_lim = Settings {
            after_s: 1800,
            horizon_s: 86_400,
            scan_every_s: 0,
            scan_cap_bytes: 1 << 20,
            lock_wait_s: 1.0,
        };
        let cap_lim = Settings { scan_cap_bytes: 4096, ..big_lim.clone() };
        let asked_at = ts(NOW - 3600.0);
        let pad = "y".repeat(160);

        // 1. Baseline on empty room, then append: dropped ask (before cut), ~16 KB filler, surviving ask (after cut).
        assert!(work(&store, "bob", &names, &[], true, NOW - 100.0, &big_lim).unwrap());
        append(&root, &json!({"id": "aaaa000000000001", "from": "alice", "ts": asked_at, "text": "@bob [ACT] trimmed ask"}));
        let cut = fs::metadata(root.join("main.jsonl")).unwrap().len() as usize;
        for i in 0..80u32 {
            append(&root, &json!({"id": format!("c{i:07}"), "from": "carol", "ts": asked_at, "text": format!("pad-{i} {pad}")}));
        }
        append(&root, &json!({"id": "aaaa000000000002", "from": "alice", "ts": asked_at, "text": "@bob [ACT] kept ask"}));
        assert!(work(&store, "bob", &names, &[], true, NOW - 50.0, &big_lim).unwrap());
        assert_eq!(asks(&store).len(), 2);

        // Rotate with .reborn dropping aaaa000000000001 while keeping aaaa000000000002 (> 15 KB retained).
        let (new_dev, new_ino) = rotate_room(&root, &store, cut, true);
        let kept_size = fs::metadata(root.join("main.jsonl")).unwrap().len();
        assert!(kept_size > cap_lim.scan_cap_bytes * 3);

        // One scan under tight scan_cap_bytes must carry forward: zero gaps, trimmed ask marked not-on-live-bus,
        // kept ask still proven live with remapped spot on the new inode.
        assert!(work(&store, "bob", &names, &[], true, NOW, &cap_lim).unwrap());
        let owed = load(&ledger_path(&store, "bob", "owed")).unwrap();
        assert_eq!(owed["gaps"], json!([]), "reborn cut with held asks must not leave unread spans: {owed:?}");
        let (rows, _) = due(&store, "bob", || names.clone(), NOW, &cap_lim).unwrap();
        let trimmed_line = rows.iter().find(|(id, _)| id.as_deref() == Some("aaaa000000000001")).map(|(_, l)| l.as_str()).unwrap_or("");
        let kept_line = rows.iter().find(|(id, _)| id.as_deref() == Some("aaaa000000000002")).map(|(_, l)| l.as_str()).unwrap_or("");
        assert!(trimmed_line.contains("UNKNOWN owed ask") && trimmed_line.contains("not on the live bus"), "trimmed ask must not claim live identity: {trimmed_line}");
        assert!(kept_line.contains("OWED ASK: @alice's [ACT] aaaa000000000002"), "kept ask must stay live: {kept_line}");
        let kept_spot = owed["asks"]["aaaa000000000002"]["spot"].clone();
        assert_eq!(kept_spot, json!([new_dev, new_ino, kept_size]), "kept ask spot must remap onto new inode");

        // A same-second unthreaded mention from bob on the new inode can settle only via the remapped spot offset.
        append(&root, &json!({"id": "b000000000000002", "from": "bob", "ts": asked_at, "text": "@alice handled"}));
        assert!(work(&store, "bob", &names, &[], true, NOW + 5.0, &cap_lim).unwrap());
        assert!(!asks(&store).contains_key("aaaa000000000002"), "kept ask must settle via remapped spot on new inode");

        // 2. Fail-closed: an unrecorded inode replacement (NO .reborn step) MUST rewind to 0 and report gaps.
        rotate_room(&root, &store, 0, false);
        assert!(work(&store, "bob", &names, &[], true, NOW + 10.0, &cap_lim).unwrap());
        let unrec = load(&ledger_path(&store, "bob", "owed")).unwrap();
        assert_eq!(unrec["gaps"], json!(["main"]), "unrecorded inode replacement must fail closed with unread span");
        let unrec_off = load(&ledger_path(&store, "bob", "cur")).unwrap()["rooms"]["main"][2].as_u64().unwrap();
        assert!(unrec_off <= cap_lim.scan_cap_bytes, "unrecorded replacement must rewind to 0, got off={unrec_off}");

        // 3. Fail-closed: if the checkpoint's faults name the room, a .reborn cut MUST NOT carry forward past the fault.
        // The checkpoint is the owed ledger's own `cursor` (gen3's cur file is a mirror gen5 never reads back).
        assert!(work(&store, "bob", &names, &[], true, NOW + 20.0, &big_lim).unwrap());
        let owed_path = ledger_path(&store, "bob", "owed");
        let mut owed_doc = load(&owed_path).unwrap();
        owed_doc.get_mut("cursor").and_then(Value::as_object_mut).expect("the ledger holds its checkpoint").insert("faults".to_string(), json!(["main"]));
        save(&owed_path, &owed_doc).unwrap();
        let line1_len = fs::read(root.join("main.jsonl")).unwrap().iter().position(|&b| b == b'\n').unwrap() + 1;
        rotate_room(&root, &store, line1_len, true);
        assert!(work(&store, "bob", &names, &[], true, NOW + 30.0, &cap_lim).unwrap());
        let faulted = load(&ledger_path(&store, "bob", "owed")).unwrap();
        assert_eq!(faulted["gaps"], json!(["main"]), "room with prior fault must rebuild from 0, not carry forward");

        let _ = fs::remove_dir_all(&root);
    }
}
