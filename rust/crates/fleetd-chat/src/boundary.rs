//! gen3 `fleetd/chatread/boundary.py`: the tool boundary's delivery, one event per boundary, from the first room that owes
//! one (`deliver`, `room_event`, `batch`, `broadcast_budget`, `hold_until`, `_rooms`, `_owes`, `_claim`, `_spend`).
//! The hooks engine asks it to answer a `chat_delivery.ts` deferral, as gen3's native pass does with no Python front
//! (`rust/crates/fleetd-hooks/src/stopguard/boundary.rs` `answer`, task/13218): [`pass`] only reads and stages, and the
//! cursor moves it owes run once the call's answer is final ([`spend`]). A pass whose answer never goes out moves nothing,
//! so the rows it would have said stay owed for the next boundary.
//!
//! FLOORS (each narrows what is read or defers; none says a row twice in one answer or crosses a row unsaid):
//!  - Rooms: no wake plane and no owed index run in gen5, so every look is Python's first look with neither: the pins (the
//!    seat's lane, its primary room, its home and main, each with a log), the rooms a budget-cut or answered pass left,
//!    the seat's standing rooms, then `chat.boundary_rotate_rooms` rooms of the listing in rotation. The census is not run.
//!  - `wake.alias_ahead` / `adopt_alias`: no alias registry, as in gen3's native pass.
//!  - The seat's room lock (`domain.room_lock("seat:...")`) is not taken; a move re-reads its cursor under
//!    [`cursor::moving`] and never writes over one that moved since the pass read it.
//!  - A resting seat's boundary (`_resting`) is not answered here: the caller keeps its deferral ([`Outcome::Defer`]).

use crate::cursor::{self, Anchor};
use crate::deliverable::{self, Scope};
use crate::delivery::{self, Reaching, SessionKey};
use crate::render::{py_str, truthy, Row};
use crate::settings::Settings;
use crate::store::{seat_key, slug, ChatStore, DM_PREFIX};
use crate::wait::WakePlane;
use crate::wake::RoomWatch;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// `chat_delivery.QUIET_TTL_S`: how long a proven-quiet boundary holds without re-scanning.
pub const QUIET_TTL_S: f64 = 30.0;

/// Per-room `(dev, ino, size)` stamps captured before a boundary pass (`None` when a log's stat failed).
pub type RoomStamps = BTreeMap<String, Option<(u64, u64, u64)>>;

/// `boundary.RESTING_NOTE` is not said here (FLOORS): a resting seat stays the caller's deferral.
pub const DEFER_REST: &str = "rest";

/// `_MAX_SCANS`: how many (seat, session) scans the process keeps.
const MAX_SCANS: usize = 512;

/// What one boundary asks: the seat, its chat session (none: a conversation with no chat session) and its primary room.
pub struct Ask<'a> {
    pub seat: &'a str,
    pub session: Option<&'a str>,
    pub primary: &'a str,
    /// A subagent's boundary: a beat of its seat that reads no row.
    pub sidechain: bool,
}

/// What the pass did with one boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A line was said.
    Said(String),
    /// Nothing is said: nothing owed, a coalesce hold, a line still on its way, or no chat session.
    Quiet,
    /// The boundary stays the caller's deferral, for the cause named.
    Defer(&'static str),
}

/// One pass: its outcome, the seen file its beat touches, the cursor moves owed once the answer is final, and when
/// proven quiet against the caller's pre-pass room stamps, the epoch deadline `quiet_until`.
#[derive(Debug, Clone, PartialEq)]
pub struct Pass {
    pub outcome: Outcome,
    pub seen: PathBuf,
    pub moves: Vec<Value>,
    pub quiet_until: Option<f64>,
}

/// The seat's seen file (`delivery.touch_seen`): the beat every boundary past the hold touches.
pub fn seen_path(store: &ChatStore, seat: &str) -> PathBuf {
    store.state_path(delivery::SEEN_FAMILY, &format!(".seen.{}", seat_key(seat)))
}

type Key = (PathBuf, String, String);

const MAX_OUT: usize = 4096;

/// `_OUT`: (chat dir, seat, session) -> until when a line said for it may still be on its way.
fn out() -> &'static Mutex<HashMap<Key, Instant>> {
    static OUT: OnceLock<Mutex<HashMap<Key, Instant>>> = OnceLock::new();
    OUT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `_claim`: is a line for this session still on its way? False while it is and has time left: this pass says nothing.
fn claim(key: &Key) -> bool {
    let now = Instant::now();
    let mut held = out().lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|_, until| *until > now);
    !held.contains_key(key)
}

/// `_spend`'s hold: the session's next pass waits for these moves, at most `chat.boundary_commit_hold_s`.
fn hold(key: Key, settings: &Settings) {
    let now = Instant::now();
    let secs = settings.int("chat.boundary_commit_hold_s").max(1) as u64;
    let mut held = out().lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|_, until| *until > now);
    while !held.contains_key(&key) && held.len() >= MAX_OUT {
        let Some(drop_k) = held.iter().min_by_key(|(_, u)| *u).map(|(k, _)| k.clone()) else {
            break;
        };
        held.remove(&drop_k);
    }
    held.insert(key, now + fleetd_infra::time::safe_duration_secs(secs as f64));
}

#[derive(Default)]
struct Scan {
    token: Option<u64>,
    left: Vec<String>,
    at: usize,
    clean_stamps: HashMap<String, (u64, u64, u64)>,
    swept_once: bool,
}

fn scans() -> &'static Mutex<HashMap<Key, Scan>> {
    static SCANS: OnceLock<Mutex<HashMap<Key, Scan>>> = OnceLock::new();
    SCANS.get_or_init(|| Mutex::new(HashMap::new()))
}

type Listed = HashMap<PathBuf, (Instant, Vec<String>)>;
static LISTED: OnceLock<Mutex<Listed>> = OnceLock::new();

/// `_listing`: every room, re-listed at most once per `chat.boundary_list_s`.
fn listing(store: &ChatStore, settings: &Settings) -> Vec<String> {
    let cache = LISTED.get_or_init(|| Mutex::new(HashMap::new()));
    let ttl = Duration::from_secs(settings.int("chat.boundary_list_s").max(0) as u64);
    if let Some((at, names)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&store.chat_dir) {
        if !names.is_empty() && at.elapsed() < ttl {
            return names.clone();
        }
    }
    let Ok(mut names) = crate::readop::rooms(store, false) else {
        return Vec::new();
    };
    names.sort();
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(store.chat_dir.clone(), (Instant::now(), names.clone()));
    names
}

/// `chat_delivery._boundary` past the published entry, for a boundary the hosted rule deferred: the beat, then (for a
/// conversation with a chat session, outside a line still on its way) `boundary.deliver`. `resting`: the seat's rest
/// record stands (FLOORS).
pub fn pass(store: &ChatStore, ask: &Ask<'_>, resting: bool) -> Pass {
    pass_on(store, None, None, ask, resting, None)
}

/// [`pass`] with the resident's wake plane, kernel watch (gen3 `boundary.bind(_PLANE)`), and optional pre-pass
/// room-log stamps (`fleetd-hooks`'s `ChatWatch`) for quiet proof verification: while `watch` holds,
/// `chat.boundary_rotate_rooms` stays 0 (no blind directory rotation on every tool boundary) and subsequent boundaries
/// read only rooms in `plane.since(token)`.
pub fn pass_on(
    store: &ChatStore, plane: Option<&WakePlane>, watch: Option<&RoomWatch>, ask: &Ask<'_>, resting: bool,
    stamps: Option<&RoomStamps>,
) -> Pass {
    let seen = seen_path(store, ask.seat);
    let quiet = |outcome| Pass { outcome, seen: seen.clone(), moves: Vec::new(), quiet_until: None };
    if resting { return quiet(Outcome::Defer(DEFER_REST)); }
    if ask.sidechain { return quiet(Outcome::Quiet); }
    let Some(session) = ask.session.filter(|s| !s.is_empty()) else { return quiet(Outcome::Quiet); };
    let key: Key = (store.chat_dir.clone(), ask.seat.to_string(), session.to_string());
    if !claim(&key) { return quiet(Outcome::Quiet); }
    let settings = store.settings();
    let (line, moves, quiet_until) = deliver(store, plane, watch, &settings, ask.seat, session, ask.primary, &key, stamps);
    let moves: Vec<Value> = moves.into_iter().map(|m| m.to_value(ask.seat, session)).collect();
    if !moves.is_empty() { hold(key, &settings); }
    let quiet_until = (line.is_none() && moves.is_empty()).then_some(quiet_until).flatten();
    Pass { outcome: line.map_or(Outcome::Quiet, Outcome::Said), seen, moves, quiet_until }
}

/// `_spend`'s work: every move a pass staged, in order, once its answer is final. One that fails leaves the others to
/// land (the row said must not stay owed for a room nothing was said in); the first failure is returned.
pub fn spend(store: &ChatStore, moves: &[Value]) -> Result<(), String> {
    let mut failed = None;
    let mut keys = BTreeSet::new();
    for raw in moves {
        let applied = Move::from_value(raw).ok_or_else(|| "a malformed chat delivery move".to_string()).and_then(|mv| {
            keys.insert((mv.seat.clone(), mv.session.clone()));
            mv.apply(store).map_err(|e| e.to_string())
        });
        if let Err(why) = applied {
            failed.get_or_insert(why);
        }
    }
    let mut held = out().lock().unwrap_or_else(|e| e.into_inner());
    for (seat, session) in keys {
        held.remove(&(store.chat_dir.clone(), seat, session));
    }
    failed.map_or(Ok(()), Err)
}

/// `boundary.deliver(seat, session, primary, after)`: at most one event. -> (its line, moves, optional quiet deadline).
#[allow(clippy::too_many_arguments)]
fn deliver(store: &ChatStore, plane: Option<&WakePlane>, watch: Option<&RoomWatch>, settings: &Settings,
           seat: &str, session: &str, primary: &str, key: &Key, stamps: Option<&RoomStamps>)
           -> (Option<String>, Vec<Move>, Option<f64>) {
    let give_up = Instant::now() + fleetd_infra::time::safe_duration_secs(settings.int("chat.boundary_budget_ms").max(1) as f64 / 1000.0);
    let sc = delivery::seat_scope(store, seat);
    let names = deliverable::seat_names(seat, &sc);
    let mut tracked_cache: Option<bool> = None;
    let (rooms, size) = rooms(store, plane, watch, settings, seat, primary, &sc, &names, key, stamps);
    let window_s = settings.int("chat.wake_coalesce_s");
    let (mut moves, mut ripens, mut uncertain) = (Vec::new(), None::<f64>, false);
    let (mut held_rooms, mut newly_clean, mut dirty_rooms) = (BTreeSet::new(), Vec::new(), Vec::new());
    let record = |clean: &[(String, (u64, u64, u64))], dirty: &[String], left: Vec<String>| {
        if let Some(scan) = scans().lock().unwrap_or_else(|e| e.into_inner()).get_mut(key) {
            if let Some(st) = stamps { scan.clean_stamps.retain(|r, _| st.contains_key(r)); }
            for (r, s) in clean { scan.clean_stamps.insert(r.clone(), *s); }
            for r in dirty { scan.clean_stamps.remove(r); }
            scan.left = left;
        }
    };
    for (i, room) in rooms.iter().enumerate() {
        if Instant::now() > give_up {
            record(&newly_clean, &dirty_rooms, rooms[i..].to_vec());
            return (None, moves, None);
        }
        let rk = slug(room);
        if !owes(store, room, seat, session) {
            if let Some(Some(s)) = stamps.and_then(|st| st.get(&rk)) { newly_clean.push((rk, *s)); }
            continue;
        }
        let tracked = *tracked_cache.get_or_insert_with(|| {
            sc.tracked
                || cursor::checked(store, primary, seat, Some(session), false).0.is_some()
                || cursor::checked(store, primary, seat, None, false).0.is_some()
        });
        let backfill = (tracked && room != primary) || room.starts_with(DM_PREFIX);
        match room_event(store, settings, room, seat, session, &sc, &names, backfill, window_s) {
            RoomCheck::Said(line, event) => {
                dirty_rooms.push(rk);
                record(&newly_clean, &dirty_rooms, rooms[i + 1..].to_vec());
                moves.push(event);
                return (Some(line), moves, None);
            }
            RoomCheck::Crossed(mv) => {
                dirty_rooms.push(rk);
                moves.push(mv);
            }
            RoomCheck::Held(until) => {
                ripens = Some(ripens.map_or(until, |r| r.min(until)));
                held_rooms.insert(rk.clone());
                dirty_rooms.push(rk);
            }
            RoomCheck::Quiet => {
                if let Some(Some(s)) = stamps.and_then(|st| st.get(&rk)) { newly_clean.push((rk, *s)); }
            }
            RoomCheck::Uncertain => {
                dirty_rooms.push(rk);
                uncertain = true;
            }
        }
    }
    record(&newly_clean, &dirty_rooms, Vec::new());
    let quiet_until = if moves.is_empty() && !uncertain {
        stamps.and_then(|st| {
            let mut all = scans().lock().unwrap_or_else(|e| e.into_inner());
            let scan = all.get_mut(key)?;
            let covered = |r: &str| match st.get(r) {
                None => true,
                Some(None) => false,
                Some(Some(s)) => held_rooms.contains(r) || scan.clean_stamps.get(r) == Some(s),
            };
            if !covered(&crate::store::dm_room(seat)) || !rooms.iter().all(|r| covered(&slug(r))) { return None; }
            if size > 0 {
                if !st.keys().filter(|r| !r.starts_with(DM_PREFIX)).all(|r| covered(r)) { return None; }
                scan.swept_once = true;
            }
            let now = now_secs();
            let until = ripens.map_or(now + QUIET_TTL_S, |r| (now + QUIET_TTL_S).min(r));
            (until > now).then_some(until)
        })
    } else {
        None
    };
    (None, moves, quiet_until)
}

/// `_rooms`: pins, what the last pass left, standing rooms (or `plane.since(token)` when watched), any room whose log
/// moved since our last clean sweep, then a turn of the rotation (`size = 0` while `watch` holds, gen3
/// `boundary.py:452-505`). Deduped by slug.
#[allow(clippy::too_many_arguments)]
fn rooms(store: &ChatStore, plane: Option<&WakePlane>, watch: Option<&RoomWatch>, settings: &Settings,
         seat: &str, primary: &str, sc: &Scope, names: &[String], key: &Key, stamps: Option<&RoomStamps>)
         -> (Vec<String>, usize) {
    let mut out: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut add = |room: &str, out: &mut Vec<String>| {
        if !room.is_empty() && seen.insert(slug(room)) { out.push(room.to_string()); }
    };
    let watched = watch.is_some_and(RoomWatch::watched);
    let prev_tok = scans().lock().unwrap_or_else(|e| e.into_inner()).get(key).and_then(|s| s.token);
    if prev_tok.is_some() && watched { if let Some(w) = watch { w.drain(); } }
    let since = prev_tok.and_then(|t| plane.and_then(|p| p.since(t)));
    let first = prev_tok.is_none() || since.is_none();
    let next_tok = plane.map(WakePlane::token);
    let lane = crate::store::dm_room(seat);
    if store.room_path(&lane).exists() { add(&lane, &mut out); }
    add(primary, &mut out);
    for pin in [sc.home.as_deref(), Some("main")].into_iter().flatten() {
        if store.room_path(pin).exists() { add(pin, &mut out); }
    }
    let listed: Vec<String> = if first || !watched {
        match stamps {
            Some(st) => st.keys().filter(|r| !r.starts_with(DM_PREFIX)).cloned().collect(),
            None => listing(store, settings),
        }
    } else {
        Vec::new()
    };
    let size = if watched { 0 } else { settings.int("chat.boundary_rotate_rooms").max(0) as usize };
    let (left, at, changed) = {
        let mut all = scans().lock().unwrap_or_else(|e| e.into_inner());
        if !all.contains_key(key) {
            while all.len() >= MAX_SCANS {
                let Some(drop) = all.keys().next().cloned() else { break };
                all.remove(&drop);
            }
        }
        let scan = all.entry(key.clone()).or_default();
        scan.token = next_tok;
        let at = if listed.is_empty() { 0 } else { scan.at % listed.len() };
        if size > 0 { scan.at = at + size; }
        let changed: Vec<String> = if scan.swept_once && size > 0 {
            stamps
                .map(|st| {
                    st.iter()
                        .filter(|(r, opt)| !r.starts_with(DM_PREFIX) && opt.as_ref() != scan.clean_stamps.get(*r))
                        .map(|(r, _)| r.clone())
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (scan.left.clone(), at, changed)
    };
    for room in &left { add(room, &mut out); }
    if let Some(since) = since.filter(|_| !first) {
        for room in &since { add(room, &mut out); }
    } else {
        for room in standing_rooms(&listed, names) { add(&room, &mut out); }
    }
    for room in &changed { add(room, &mut out); }
    if !listed.is_empty() && size > 0 {
        let n = listed.len();
        for k in 0..size.min(n) { add(&listed[(at + k) % n], &mut out); }
    }
    (out, size)
}

/// `_standing_rooms`: the listed standing rooms that may be this seat's (`meldstanding.room_for`): a name segment is
/// one of its names, as `room_for` cuts it.
pub(crate) fn standing_rooms(listed: &[String], names: &[String]) -> Vec<String> {
    const PREFIX: &str = "meld-0-standing-";
    let marks: Vec<String> = names
        .iter()
        .filter_map(|n| {
            let cut: String = n
                .to_lowercase()
                .chars()
                .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' { c } else { '-' })
                .collect();
            let part: String = cut.trim_matches('-').chars().take(14).collect();
            let part = part.trim_matches('-');
            (!part.is_empty()).then(|| format!("-{part}-"))
        })
        .collect();
    listed
        .iter()
        .filter(|n| n.strip_prefix(PREFIX).is_some_and(|rest| {
            let framed = format!("-{rest}-");
            marks.iter().any(|m| framed.contains(m.as_str()))
        }))
        .cloned()
        .collect()
}

fn at_of(cur: &Value) -> (Option<u64>, Option<u64>, Option<u64>) {
    let int = |k: &str| cur.get(k).and_then(Value::as_u64);
    (int("dev"), int("ino"), int("off"))
}

/// `room_dirty`: is anything past this session's cursor? Every failure to look answers yes; a room with no log owes
/// nothing, so nothing mints a cursor for it.
pub(crate) fn room_dirty(store: &ChatStore, room: &str, seat: &str, session: &str) -> bool {
    let st = match fs::metadata(store.room_path(room)) {
        Ok(st) => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let (cur, fault) = cursor::checked(store, room, seat, Some(session), false);
    let Some(cur) = cur.filter(|_| fault.is_none()) else {
        return true;
    };
    at_of(&cur) != (Some(st.dev()), Some(st.ino()), Some(st.size()))
}

/// `_carried_quiet`: a room this session holds no position in, where the position it would be carried to stands at the
/// room's end.
fn carried_quiet(store: &ChatStore, room: &str, seat: &str, session: &str, st: &fs::Metadata) -> bool {
    if cursor::checked(store, room, seat, Some(session), true).0.is_some() {
        return false;
    }
    let Some(at) = crate::wake::carried_position(store, room, seat, Some(session)) else {
        return false;
    };
    at_of(&Value::Object(at)) == (Some(st.dev()), Some(st.ino()), Some(st.size()))
}

/// `_owes`: rows stand past this session's position, once that position is carried up to where its seat stands
/// ([`carry_up_with`]). Reads the room stat and session delivery cursor once.
fn owes(store: &ChatStore, room: &str, seat: &str, session: &str) -> bool {
    let st = match fs::metadata(store.room_path(room)) {
        Ok(st) => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let (cur, fault) = cursor::checked(store, room, seat, Some(session), false);
    let Some(own) = cur.filter(|_| fault.is_none()) else {
        return !carried_quiet(store, room, seat, session, &st);
    };
    if at_of(&own) == (Some(st.dev()), Some(st.ino()), Some(st.size())) {
        return false;
    }
    !carry_up_with(store, room, seat, session, &own) || room_dirty(store, room, seat, session)
}

/// A session whose own position here stands behind where its seat stands (`wake.carried_position`: the seat's read cursor
/// and its kept sessions', the furthest on the room's current file) is carried there before anything is read, as gen3's
/// `wake._init_held` carries an existing position. -> true when it was carried.
///
/// gen3 keyed a native-joined seat's delivery on its one canonical session (`_seat.chat_session`: the roster's
/// `native_binding.session_id`), so the cursor it read was the seat's own. A conversation keyed on another id (a resumed
/// harness session whose cursor last moved days ago) read from that stale position and said the whole backlog since, one
/// event a boundary (gen5 retry 5, 12-06: `+221 waiting` from a 12-02 row). Every row behind the seat's read cursor was
/// already handed to the seat, so none of it is said again. A session with no position here is `room_event`'s mint.
fn carry_up_with(store: &ChatStore, room: &str, seat: &str, session: &str, own: &Value) -> bool {
    let Some(seat_at) = crate::wake::carried_position(store, room, seat, Some(session)) else {
        return false;
    };
    let (own, at) = (at_of(own), at_of(&Value::Object(seat_at)));
    let behind = (own.0, own.1) != (at.0, at.1) || at.2.unwrap_or(0) > own.2.unwrap_or(0);
    behind && crate::wake::init_cursor(store, room, seat, Some(session), false, None).unwrap_or(false)
}

/// `pending_rows`: the rows in `room` still owed, cursors untouched, and whether the read was whole (`outcome ==
/// "read"`). A session with no cursor here reads from `start` when the caller names one (the Stop guard's owed start),
/// else from where its first look would place it; `keep`, when given, keeps only the rows starting at those offsets.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pending_rows(store: &ChatStore, settings: &Settings, room: &str, seat: &str, session: &str, sc: &Scope,
                           start: Option<Value>, keep: Option<&BTreeSet<u64>>) -> (Vec<Row>, bool) {
    let (cur, fault) = cursor::checked(store, room, seat, Some(session), false);
    if fault.is_some() {
        return (Vec::new(), false);
    }
    let carried = (cur.is_none() && start.is_none() && cursor::checked(store, room, seat, Some(session), true).0.is_none())
        .then(|| crate::wake::carried_position(store, room, seat, Some(session)).map(Value::Object))
        .flatten();
    let cur = match cur.or(start).or(carried) {
        Some(cur) => cur,
        None => {
            let since = if room.starts_with(DM_PREFIX) { None } else { crate::wake::joined_at(store, seat, Some(session)) };
            let base = match since {
                None => crate::wake::baseline(store, room, true, None),
                Some(at) => crate::wake::baseline(store, room, false, Some(at as i64)),
            };
            match base {
                Ok(m) => Value::Object(m),
                Err(_) => return (Vec::new(), false),
            }
        }
    };
    let got = match delivery::window(store, room, &cur, None) {
        Ok(Some(got)) => got,
        Ok(None) => return (Vec::new(), true),
        Err(_) => return (Vec::new(), false),
    };
    let (dev, ino) = (got.dev.unwrap_or(0), got.ino.unwrap_or(0));
    let acked = delivery::acked_at(store, room, &got.entries, seat, &SessionKey::Of(Some(session.to_string())));
    let wake_cur = cursor::checked(store, room, seat, Some(session), true).0.unwrap_or(Value::Null);
    let mut size = None;
    if (wake_cur.get("dev").and_then(Value::as_u64), wake_cur.get("ino").and_then(Value::as_u64)) == (Some(dev), Some(ino)) {
        if let Ok(st) = fs::metadata(store.room_path(room)) {
            if (st.dev(), st.ino()) == (dev, ino) {
                size = Some(st.size());
            }
        }
    }
    let reach = Reaching::new(dev, ino, &wake_cur, seat, room, settings, sc, acked, true, false, got.replaced, size, false);
    let rows = got
        .entries
        .iter()
        .filter(|(row, start, end)| {
            row.is_some() && keep.is_none_or(|k| k.contains(start)) && reach.reaches(row.as_ref(), *start, *end)
        })
        .filter_map(|(row, _, _)| row.clone())
        .collect();
    (rows, !got.truncated)
}

/// `_held_back`: if the rows owed in `room` are young enough that the coalesce window holds them back, return when the
/// eldest leaves the window.
#[allow(clippy::too_many_arguments)]
fn held_back(store: &ChatStore, settings: &Settings, room: &str, seat: &str, session: &str, sc: &Scope, names: &[String],
             _backfill: bool) -> Option<f64> {
    let (rows, read) = pending_rows(store, settings, room, seat, session, sc, None, None);
    read.then(|| hold_until(settings, &rows, names, now_secs())).flatten()
}

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `boundary.hold_until`: when the eldest of these all-FYI rows leaves `chat.wake_coalesce_s`, or None.
pub fn hold_until(settings: &Settings, rows: &[Row], names: &[String], now: f64) -> Option<f64> {
    let window_s = settings.int("chat.wake_coalesce_s");
    if window_s <= 0 || rows.is_empty() {
        return None;
    }
    let skew = settings.int("chat.wake_future_skew_s") as f64;
    let mut eldest: Option<f64> = None;
    for row in rows {
        if crate::needs_act::needs_act(settings, row, names) {
            return None;
        }
        let at = row.get("ts").and_then(Value::as_str).and_then(crate::readop::parse_ts_epoch)? as f64;
        let age = now - at;
        if age < -skew {
            return None;
        }
        eldest = Some(eldest.map_or(age, |e| e.max(age)));
    }
    let eldest = eldest?;
    (eldest < window_s as f64).then_some(now + (window_s as f64 - eldest))
}

/// `boundary.batch`: the rows after `entries[i]` that ride its event, oldest first. At most one ACT row rides, and a
/// reaction ends it.
fn batch(settings: &Settings, entries: &[(Option<Row>, u64, u64)], i: usize, reach: &Reaching<'_>, names: &[String])
         -> Vec<usize> {
    let cap = settings.usize("chat.wake_batch_max").max(1);
    let mut acts = entries[i].0.as_ref().is_some_and(|row| crate::needs_act::needs_act(settings, row, names));
    let mut picked = Vec::new();
    for (k, (row, start, end)) in entries.iter().enumerate().skip(i + 1) {
        if picked.len() + 1 >= cap {
            break;
        }
        let Some(r) = row.as_ref() else { continue };
        if !reach.reaches(Some(r), *start, *end) {
            continue;
        }
        let react = truthy(r.get("react"));
        let act = react || crate::needs_act::needs_act(settings, r, names);
        if act && (acts || react) {
            break;
        }
        acts = acts || act;
        picked.push(k);
    }
    picked
}

/// `address._BROADCAST` (`@all`, `@fleet`, `@everyone`, any case, never inside a name) cut out of `text`.
fn strip_broadcast(text: &str) -> String {
    let edge = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '`' | '-');
    let cs: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    'scan: while i < cs.len() {
        if cs[i] == '@' && (i == 0 || !edge(cs[i - 1])) {
            for word in ["everyone", "fleet", "all"] {
                let n = word.len();
                if i + 1 + n <= cs.len()
                    && cs[i + 1..i + 1 + n].iter().zip(word.chars()).all(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
                    && cs.get(i + 1 + n).is_none_or(|c| !edge(*c))
                {
                    i += 1 + n;
                    continue 'scan;
                }
            }
        }
        out.push(cs[i]);
        i += 1;
    }
    out
}

/// `boundary.broadcast_budget`: (the lines that render, how many broadcast rows were held back). A DM, a row that names
/// this seat and a row that needs its ACT are never budgeted; a row that does not fit makes no room for a later one.
fn broadcast_budget(settings: &Settings, rows: &[Row], lines: Vec<String>, names: &[String], budget: usize, dm: bool)
                    -> (Vec<String>, usize) {
    let (mut out, mut held_back, mut left) = (Vec::new(), 0usize, budget);
    for (row, line) in rows.iter().zip(lines) {
        let text = match row.get("text") {
            Some(v) if truthy(Some(v)) => py_str(v),
            _ => String::new(),
        };
        let mut stripped = row.clone();
        stripped.insert("text".into(), Value::String(strip_broadcast(&text)));
        if dm || crate::needs_act::addresses(settings, &stripped, names) || crate::needs_act::needs_act(settings, row, names) {
            out.push(line);
            continue;
        }
        let cost = line.len() + 1;
        if cost > left {
            left = 0;
            held_back += 1;
            continue;
        }
        left -= cost;
        out.push(line);
    }
    (out, held_back)
}

fn text_or(v: Option<&Value>, empty: &str) -> String {
    match v {
        Some(v) if truthy(Some(v)) => py_str(v),
        _ => empty.to_string(),
    }
}

/// `wake._reaction_body`.
fn reaction_body(rows: &[Row]) -> String {
    let target = &rows[0];
    let safe = crate::names::sentence_safe;
    let prefix = format!("{}@{} \u{2190} ", safe(&text_or(target.get("tfrom"), "?")), safe(&text_or(target.get("tts"), "?")));
    let acts: Vec<String> = rows
        .iter()
        .map(|r| {
            let verb = if truthy(r.get("un")) { "un-reacted" } else { "reacted" };
            format!("{} {} {}", safe(&text_or(r.get("from"), "?")), verb, safe(&text_or(r.get("react"), "?")))
        })
        .collect();
    clip(&(prefix + &acts.join("; ")), 200)
}

/// `names._clip`: a byte-budget clip on a codepoint boundary, marked "…".
fn clip(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        return s.to_string();
    }
    let mut end = cap;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\u{2026}", &s[..end])
}

/// `wake._same_target`.
fn same_target(a: &Row, b: &Row) -> bool {
    a.get("tts") == b.get("tts")
        && match (a.get("tfrom").and_then(Value::as_str), b.get("tfrom").and_then(Value::as_str)) {
            (Some(x), Some(y)) => crate::names::names_match(x, [&y.to_string()]),
            _ => false,
        }
}

fn where_of(room: &str) -> String {
    if room.starts_with(DM_PREFIX) {
        " dm".to_string()
    } else if room == "main" {
        String::new()
    } else {
        format!(" #{room}")
    }
}

fn row_id(row: Option<&Row>) -> Option<String> {
    row.and_then(|r| r.get("id")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

enum RoomCheck {
    Said(String, Move),
    Crossed(Move),
    Held(f64),
    Quiet,
    Uncertain,
}

/// `boundary.room_event`: one pass over one room.
///
/// For cursored rooms (`delivery_cur` and `wake_cur` both present), evaluates `chat.wake_coalesce_s` directly on the
/// single `delivery::window` already read under the room lock instead of running a duplicate `pending_rows` pass.
#[allow(clippy::too_many_arguments)]
fn room_event(store: &ChatStore, settings: &Settings, room: &str, seat: &str, session: &str, sc: &Scope, names: &[String],
              backfill: bool, window_s: i64) -> RoomCheck {
    let delivery_cur = cursor::checked(store, room, seat, Some(session), false).0;
    let wake_cur = cursor::checked(store, room, seat, Some(session), true).0;
    let cursorless = delivery_cur.is_none() || wake_cur.is_none();
    let mut wrote_cursor = false;
    if cursorless {
        if window_s > 0 {
            if let Some(until) = held_back(store, settings, room, seat, session, sc, names, backfill) {
                return RoomCheck::Held(until);
            }
        }
        if delivery_cur.is_none() && wake_cur.is_none() && crate::wake::quiet_since_join(store, room, seat, Some(session), None) {
            return RoomCheck::Quiet;
        }
        let at_start = backfill || (delivery_cur.is_none() && crate::wake::born_after_join(store, room, seat));
        let inherited = crate::wake::init_cursor(store, room, seat, Some(session), at_start, None).unwrap_or(false);
        wrote_cursor = true;
        if delivery_cur.is_none() && !inherited && !at_start {
            return RoomCheck::Uncertain;
        }
    }
    // Share the room's cursor-transaction lock across cursor read, stat, and decision so a window
    // cut never exposes a gap between room rename and cursor remap (gen3 bb7f9ce222ea, faf5e6d54623).
    let Ok(_room_lock) = cursor::lock_room(store, room) else { return RoomCheck::Uncertain };
    let Some(delivery_cur) = cursor::checked(store, room, seat, Some(session), false).0 else { return RoomCheck::Uncertain };
    let Some(wake_cur) = cursor::checked(store, room, seat, Some(session), true).0 else { return RoomCheck::Uncertain };
    let got = match delivery::window(store, room, &delivery_cur, None) {
        Ok(Some(got)) => got,
        Ok(None) => return if wrote_cursor { RoomCheck::Uncertain } else { RoomCheck::Quiet },
        Err(_) => return RoomCheck::Uncertain,
    };
    let (dev, ino) = (got.dev.unwrap_or(0), got.ino.unwrap_or(0));
    let acked = delivery::acked_at(store, room, &got.entries, seat, &SessionKey::Of(Some(session.to_string())));
    let reach = Reaching::new(dev, ino, &wake_cur, seat, room, settings, sc, acked.clone(), true, false, got.replaced, None, false);
    let entries = &got.entries;
    let at = Stood { got: &got, from: &delivery_cur, wake: &wake_cur, reach: &reach, acked: &acked };
    let mut crossed: Vec<(Option<Row>, u64, u64)> = Vec::new();
    let mut last_end = got.base;
    let mut last_rid = got.ground.clone();
    let mut last_key = if got.anchor_unknown { Key2::Unknown } else { got.anchor.clone().map_or(Key2::Start, Key2::Row) };
    let mut hit = None;
    for (i, (row, start, end)) in entries.iter().enumerate() {
        if reach.reaches(row.as_ref(), *start, *end) {
            hit = Some(i);
            break;
        }
        crossed.push((row.clone(), *start, *end));
        last_end = *end;
        last_rid = row_id(row.as_ref()).or(last_rid);
        if let Some(r) = row {
            last_key = Key2::Row(delivery::row_key(r));
        }
    }
    if !cursorless && window_s > 0 && !got.truncated {
        let wake_past_eof = got.file_size.is_some_and(|s| {
            (wake_cur.get("dev").and_then(Value::as_u64), wake_cur.get("ino").and_then(Value::as_u64)) == (Some(dev), Some(ino))
                && wake_cur.get("off").and_then(Value::as_u64).unwrap_or(0) > s
        });
        if hit.is_some() || wake_past_eof {
            let pending: Vec<Row> = if wake_past_eof {
                let reach_sized = Reaching::new(
                    dev, ino, &wake_cur, seat, room, settings, sc, acked.clone(), true, false, got.replaced, got.file_size, false,
                );
                entries
                    .iter()
                    .filter(|(row, start, end)| row.is_some() && reach_sized.reaches(row.as_ref(), *start, *end))
                    .filter_map(|(row, _, _)| row.clone())
                    .collect()
            } else if let Some(hit_idx) = hit {
                entries[hit_idx..]
                    .iter()
                    .filter(|(row, start, end)| row.is_some() && reach.reaches(row.as_ref(), *start, *end))
                    .filter_map(|(row, _, _)| row.clone())
                    .collect()
            } else {
                Vec::new()
            };
            if let Some(until) = hold_until(settings, &pending, names, now_secs()) {
                return RoomCheck::Held(until);
            }
        }
    }
    let Some(hit) = hit else {
        let active = truthy(delivery_cur.get("active")) || !entries.is_empty();
        return RoomCheck::Crossed(at.write(room, last_end, last_rid.as_deref(), &last_key, active, &crossed, got.skip.as_deref()));
    };
    let (row, start, end) = (&entries[hit].0, entries[hit].1, entries[hit].2);
    let Some(first) = row.clone() else { return RoomCheck::Uncertain };
    let mut grouped = vec![first.clone()];
    let (mut last_i, mut cursor_end) = (hit, end);
    let mut cursor_rid = row_id(Some(&first));
    let mut cursor_key = Key2::Row(delivery::row_key(&first));
    crossed.push((row.clone(), start, end));
    let react = truthy(first.get("react"));
    if react {
        for (j, (other, o_start, o_end)) in entries.iter().enumerate().skip(hit + 1) {
            let yes = reach.reaches(other.as_ref(), *o_start, *o_end);
            let o = other.as_ref();
            if yes && (!o.is_some_and(|o| truthy(o.get("react"))) || !o.is_some_and(|o| same_target(&first, o))) {
                break;
            }
            crossed.push((other.clone(), *o_start, *o_end));
            if yes {
                grouped.extend(other.clone());
            }
            last_i = j;
            cursor_end = *o_end;
            cursor_rid = row_id(o).or(cursor_rid);
            if let Some(o) = o {
                cursor_key = Key2::Row(delivery::row_key(o));
            }
        }
    } else {
        let picked = batch(settings, entries, hit, &reach, names);
        if let Some(&last) = picked.last() {
            crossed.extend(entries[hit + 1..=last].iter().cloned());
            last_i = last;
            grouped.extend(picked.iter().filter_map(|&j| entries[j].0.clone()));
            cursor_end = entries[last].2;
            let last_row = entries[last].0.as_ref();
            cursor_rid = row_id(last_row).or(cursor_rid);
            if let Some(r) = last_row {
                cursor_key = Key2::Row(delivery::row_key(r));
            }
        }
    }
    let waiting = entries[last_i + 1..].iter().filter(|(r, s, e)| reach.reaches(r.as_ref(), *s, *e)).count();
    let dm = room.starts_with(DM_PREFIX);
    let where_ = where_of(room);
    let mut line = if react {
        format!("[fleet chat reaction{where_} \u{2192} {seat} @{}] {}", text_or(first.get("ts"), "?"), reaction_body(&grouped))
    } else {
        // A seat's own `chat.broadcast_budget_bytes_by_seat` word wins over the global (gen3 9993ef4ab316).
        let budget = crate::wake::seat_word(settings, "chat.broadcast_budget_bytes_by_seat", seat)
            .unwrap_or_else(|| settings.int("chat.broadcast_budget_bytes").max(0) as usize);
        let rendered: Vec<String> =
            grouped.iter().map(|r| crate::wake::delivery_line(r, &where_, seat, names, settings)).collect();
        let (kept, held_back) = broadcast_budget(settings, &grouped, rendered, names, budget, dm);
        let mut line = kept.join("\n");
        if held_back > 0 {
            line.push_str(&format!(
                " (+{held_back} broadcast row{} held back \u{2014} broadcast budget {budget} B, setting chat.broadcast_budget_bytes; fleet chat read --room {room})",
                if held_back != 1 { "s" } else { "" }
            ));
        }
        line
    };
    if waiting > 0 {
        let read = if dm { " --dm".to_string() } else if room == "main" { String::new() } else { format!(" --room {room}") };
        line.push_str(&format!(" (+{waiting} waiting \u{2014} fleet chat read{read})"));
    }
    let event = at.write(room, cursor_end, cursor_rid.as_deref(), &cursor_key, true, &crossed, None);
    RoomCheck::Said(line, event)
}

/// The anchor a move's target stands after: the room's start, a row's key, or none known (`UNANCHORED`).
#[derive(Clone)]
enum Key2 {
    Start,
    Row(String),
    Unknown,
}

/// What one room visit read: the window, the two cursors and the still-owed test.
struct Stood<'a> {
    got: &'a delivery::Window,
    from: &'a Value,
    wake: &'a Value,
    reach: &'a Reaching<'a>,
    acked: &'a BTreeSet<u64>,
}

impl Stood<'_> {
    /// `room_event.write`: the target the cursors move to, past `crossed`.
    #[allow(clippy::too_many_arguments)]
    fn write(&self, room: &str, off: u64, rid: Option<&str>, key: &Key2, active: bool, crossed: &[(Option<Row>, u64, u64)],
             skip: Option<&str>) -> Move {
        let (dev, ino) = (self.got.dev.unwrap_or(0), self.got.ino.unwrap_or(0));
        let (fdev, fino, _) = at_of(self.from);
        let cbase = if !self.got.replaced && (fdev, fino) == (Some(dev), Some(ino)) {
            self.from.get("base").and_then(Value::as_u64).unwrap_or(0)
        } else {
            0
        };
        let anchor = match key {
            Key2::Start => Anchor::Start,
            Key2::Row(k) => Anchor::Key(k),
            Key2::Unknown => Anchor::Unknown,
        };
        let mut target = cursor::state(dev, ino, off, rid, self.got.ct, active, cbase, anchor);
        if let Some(skip) = skip {
            target.insert("skip".into(), Value::String(skip.to_string()));
        }
        // `spent(crossed)`: the held occurrences crossed that reach or were acked.
        let held: BTreeSet<&str> =
            self.wake.get("held").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let mut cleared = BTreeSet::new();
        for (row, start, end) in crossed {
            let occ = cursor::occurrence(dev, ino, *start);
            if held.contains(occ.as_str()) && (self.reach.reaches(row.as_ref(), *start, *end) || self.acked.contains(start)) {
                cleared.insert(occ);
            }
        }
        Move {
            room: room.to_string(),
            seat: String::new(),
            session: String::new(),
            from: self.from.clone(),
            wake: self.wake.clone(),
            target,
            cleared,
            fresh: self.got.replaced,
        }
    }
}

/// One cursor move a pass owes once its answer is final: `room_event`'s `write(...)` and its `commit`.
#[derive(Debug, Clone, PartialEq)]
struct Move {
    room: String,
    seat: String,
    session: String,
    /// The delivery cursor the pass read: a cursor that moved since is never written back over.
    from: Value,
    /// The wake cursor the pass read, the pair's base when it is gone at commit.
    wake: Value,
    target: Map<String, Value>,
    cleared: BTreeSet<String>,
    fresh: bool,
}

impl Move {
    fn to_value(&self, seat: &str, session: &str) -> Value {
        json!({
            "room": self.room, "seat": seat, "session": session, "from": self.from, "wake": self.wake,
            "target": self.target, "cleared": self.cleared, "fresh": self.fresh,
        })
    }

    fn from_value(v: &Value) -> Option<Move> {
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        Some(Move {
            room: text("room")?,
            seat: text("seat")?,
            session: text("session")?,
            from: v.get("from")?.clone(),
            wake: v.get("wake")?.clone(),
            target: v.get("target")?.as_object()?.clone(),
            cleared: v.get("cleared")?.as_array()?.iter().filter_map(|t| t.as_str().map(str::to_string)).collect(),
            fresh: v.get("fresh")?.as_bool()?,
        })
    }

    /// `commit`: the delivery cursor to the target, the wake beside it (`_pair`), the seat's own cursor when the target
    /// is ahead of it. Nothing is written over a delivery cursor that moved since the pass read it.
    fn apply(&self, store: &ChatStore) -> crate::error::Result<()> {
        let (room, seat, session) = (self.room.as_str(), self.seat.as_str(), Some(self.session.as_str()));
        let _held = cursor::moving(store, room, seat, session)?;
        let (now, fault) = cursor::checked(store, room, seat, session, false);
        match now {
            Some(now) if fault.is_none() && at_of(&now) == at_of(&self.from) => {}
            _ => return Ok(()),
        }
        let wake = cursor::checked(store, room, seat, session, true).0.unwrap_or_else(|| self.wake.clone());
        let paired = pair(&wake, &self.target, &self.cleared, self.fresh);
        cursor::commit(store, room, seat, session, Some(self.target.clone()), Some(paired))?;
        let target = Value::Object(self.target.clone());
        let behind = |beacon: bool| match cursor::checked(store, room, seat, None, beacon).0 {
            None => true,
            Some(c) => {
                let (t, s) = (at_of(&target), at_of(&c));
                (t.0, t.1) != (s.0, s.1) || t.2.unwrap_or(0) > s.2.unwrap_or(0)
            }
        };
        let (d_behind, w_behind) = (behind(false), behind(true));
        if d_behind || w_behind {
            cursor::commit(
                store,
                room,
                seat,
                None,
                d_behind.then(|| self.target.clone()),
                w_behind.then(|| self.target.clone()),
            )?;
        }
        Ok(())
    }
}

/// `boundary._pair`: the wake cursor beside a delivery target. Hook-first aligns the wake when no hold remains.
fn pair(wake: &Value, target: &Map<String, Value>, cleared: &BTreeSet<String>, fresh: bool) -> Map<String, Value> {
    let int = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_u64);
    let file = (int(target, "dev"), int(target, "ino"));
    let on_file = |t: &str| cursor::occurrence_parts(t).map(|(d, i, _)| (Some(d), Some(i)) == file);
    let tokens = |k: &str| -> Vec<String> {
        wake.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
    };
    let held: BTreeSet<String> = tokens("held").into_iter().filter(|t| !cleared.contains(t)).collect();
    let mut done: BTreeSet<String> = tokens("done").into_iter().filter(|t| !fresh || on_file(t) != Some(true)).collect();
    let mut row = wake.as_object().cloned().unwrap_or_default();
    let ahead = fresh || (int(&row, "dev"), int(&row, "ino")) != file || int(target, "off").unwrap_or(0) > int(&row, "off").unwrap_or(0);
    if ahead && (fresh || held.is_empty()) {
        let active = truthy(target.get("active")) || truthy(wake.get("active"));
        row = target.clone();
        row.insert("active".into(), Value::Bool(active));
        let toff = int(target, "off").unwrap_or(0);
        done.retain(|t| match cursor::occurrence_parts(t) {
            Some((d, i, off)) => !((Some(d), Some(i)) == file && off < toff),
            None => true,
        });
    }
    for (field, values) in [("held", held), ("done", done)] {
        if values.is_empty() {
            row.remove(field);
        } else {
            row.insert(field.into(), Value::Array(values.into_iter().map(Value::String).collect()));
        }
    }
    row
}

fleetd_infra::heap_size!(Scan; left, clean_stamps);

/// The boundary pass's process-wide memory: the lines still on their way, the scans a budget cut, the room listings.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let listed = LISTED.get().map(|l| Reading::new("chat.boundary.listed", "boundary.rs:LISTED", "chat dirs").read(l, |r, l| r.of(l.len(), l)));
    [
        Some(Reading::new("chat.boundary.out", "boundary.rs:OUT", "MAX_OUT").bound(MAX_OUT).read(out(), |r, out| r.of(out.len(), out))),
        Some(Reading::new("chat.boundary.scans", "boundary.rs:SCANS", "MAX_SCANS").bound(MAX_SCANS).read(scans(), |r, scans| r.of(scans.len(), scans))),
        listed,
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn scratch(label: &str) -> (PathBuf, ChatStore) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("fleetd-chat-boundary-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        store.ensure_dirs().unwrap();
        (root, store)
    }

    const SEAT: &str = "seat-a";
    const SESSION: &str = "11111111-aaaa-bbbb-cccc-222222222222";

    /// gen3 test_boundary.py `plant`: a row in `room`, with this session's positions standing just before it.
    fn plant(store: &ChatStore, room: &str, from: &str, text: &str, age_s: i64) -> Row {
        let path = store.room_path(room);
        let before = fs::metadata(&path).map(|m| m.size()).unwrap_or(0);
        let ts = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64 - age_s;
        let row = json!({
            "ts": fleetd_infra::time::UtcTimestamp::from_unix_parts(ts, 0).unwrap().format_utc_seconds(),
            "from": from, "text": text, "id": format!("{:012x}", 0xabc000 + before),
        });
        let mut line = serde_json::to_vec(&row).unwrap();
        line.push(b'\n');
        use std::io::Write;
        fs::OpenOptions::new().create(true).append(true).open(&path).unwrap().write_all(&line).unwrap();
        let st = fs::metadata(&path).unwrap();
        let at = cursor::state(st.dev(), st.ino(), before, None, None, true, 0, Anchor::Unknown);
        let _held = cursor::moving(store, room, SEAT, Some(SESSION)).unwrap();
        cursor::commit(store, room, SEAT, Some(SESSION), Some(at.clone()), Some(at)).unwrap();
        row.as_object().unwrap().clone()
    }

    fn ask(primary: &str) -> Ask<'_> {
        Ask { seat: SEAT, session: Some(SESSION), primary, sidechain: false }
    }

    /// gen3's own pass on the same planted stores (blackbox/06-hooks-rulehost/contract/chat-boundary: oracle.py run on
    /// gen3 4dc0cc192dc7, fab job_d49d12ff9c5ea8659aae0915): the line said and where the delivery cursor stands once the
    /// pass's moves are spent.
    #[test]
    fn the_pass_says_what_gen3s_boundary_says() {
        let expected: Value =
            serde_json::from_str(include_str!("../../../../blackbox/06-hooks-rulehost/contract/chat-boundary/expected/chat-boundary.json"))
                .unwrap();
        type Planted = &'static [(&'static str, &'static str, &'static str)];
        let cases: [(&str, Planted); 4] = [
            ("one-owed-row", &[("seat-b", "@seat-a the build is red", "a1b2c3d4e5f6")]),
            ("fyi-then-ask", &[("seat-b", "fyi the deploy finished", "a1b2c3d4e5f7"),
                               ("seat-c", "@seat-a [ACT] please review lane x", "a1b2c3d4e5f8")]),
            ("two-asks", &[("seat-b", "@seat-a [ACT] first ask", "a1b2c3d4e5f9"),
                           ("seat-c", "@seat-a [ACT] second ask", "a1b2c3d4e5fa")]),
            ("nothing-owed", &[]),
        ];
        for (name, rows) in cases {
            let (root, store) = scratch(name);
            fs::write(store.chat_dir.join(".roster.json"), json!({SEAT: {"session": SESSION}, "seat-b": {}, "seat-c": {}}).to_string())
                .unwrap();
            let path = store.room_path("ops");
            let mut bytes = Vec::new();
            for (from, text, id) in rows {
                // `json.dumps(row)`'s separators, so every row is gen3's length and every offset gen3's.
                let row = json!({"ts": "2026-01-02T03:04:05Z", "from": from, "text": text, "id": id});
                bytes.extend(fleetd_infra::pyjson::dumps_value(&row, None, false).into_bytes());
                bytes.push(b'\n');
            }
            fs::write(&path, &bytes).unwrap();
            let st = fs::metadata(&path).unwrap();
            let at = cursor::state(st.dev(), st.ino(), 0, None, None, true, 0, Anchor::Unknown);
            {
                let _held = cursor::moving(&store, "ops", SEAT, Some(SESSION)).unwrap();
                cursor::commit(&store, "ops", SEAT, Some(SESSION), Some(at.clone()), Some(at)).unwrap();
            }
            let got = pass(&store, &ask("ops"), false);
            spend(&store, &got.moves).unwrap();
            let off = cursor::checked(&store, "ops", SEAT, Some(SESSION), false).0.and_then(|c| c.get("off").and_then(Value::as_u64));
            let line = match got.outcome {
                Outcome::Said(line) => Value::String(line),
                _ => Value::Null,
            };
            let want = &expected[name];
            assert_eq!(line, want["line"], "{name}: the line said");
            assert_eq!(off, want["off"].as_u64(), "{name}: the delivery cursor after the pass's moves");
            assert_eq!(st.size(), want["size"].as_u64().unwrap(), "{name}: the planted room is gen3's bytes");
            let _ = fs::remove_dir_all(&root);
        }
    }

    /// A row owed in the seat's primary room is said once, as `wake.delivery_line` renders it; the pass moves no cursor
    /// until its moves are spent, and after them the same boundary is quiet.
    #[test]
    fn an_owed_row_is_said_once_and_its_cursor_moves_only_when_spent() {
        let (root, store) = scratch("owed");
        let row = plant(&store, "ops", "seat-b", "@seat-a the build is red", 600);
        let first = pass(&store, &ask("ops"), false);
        let names = deliverable::seat_names(SEAT, &delivery::seat_scope(&store, SEAT));
        let line = crate::wake::delivery_line(&row, " #ops", SEAT, &names, &store.settings());
        assert_eq!(first.outcome, Outcome::Said(line));
        let staged = cursor::checked(&store, "ops", SEAT, Some(SESSION), false).0.unwrap();
        assert_eq!(staged.get("off").and_then(Value::as_u64), Some(0), "a pass writes no cursor before its answer is final");
        assert_eq!(pass(&store, &ask("ops"), false).outcome, Outcome::Quiet, "a line on its way holds the next pass");
        spend(&store, &first.moves).unwrap();
        let moved = cursor::checked(&store, "ops", SEAT, Some(SESSION), false).0.unwrap();
        let size = fs::metadata(store.room_path("ops")).unwrap().size();
        assert_eq!(moved.get("off").and_then(Value::as_u64), Some(size), "spent, the cursor stands past the row said");
        assert_eq!(pass(&store, &ask("ops"), false).outcome, Outcome::Quiet, "a row said is not said again");
        let _ = fs::remove_dir_all(&root);
    }

    /// gen5 retry 5 (12-06): a conversation keyed on a session whose own position stands days behind its seat's read cursor
    /// (a resumed harness id; gen3 keyed the seat's canonical session) was said the seat's whole backlog, one event a
    /// boundary. 100 rows the seat already read, the oldest four days old, are never said inline; the row past the seat's
    /// read cursor is said once, and once its moves are spent the next boundary is quiet.
    #[test]
    fn a_stale_session_is_carried_to_its_seats_read_cursor_and_says_no_aged_row() {
        let (root, store) = scratch("carry");
        let path = store.room_path("ops");
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let row = |i: i64, age_s: i64, text: &str| {
            let ts = fleetd_infra::time::UtcTimestamp::from_unix_parts(now - age_s, 0).unwrap().format_utc_seconds();
            let mut line = serde_json::to_vec(&json!({"ts": ts, "from": "seat-b", "text": text, "id": format!("{:012x}", 0xd00000 + i)}))
                .unwrap();
            line.push(b'\n');
            line
        };
        const AGED: i64 = 100;
        let four_days = 4 * 86_400;
        let mut bytes = Vec::new();
        for i in 0..AGED {
            bytes.extend(row(i, four_days - i, &format!("@seat-a aged ask {i}")));
        }
        fs::write(&path, &bytes).unwrap();
        let read_to = bytes.len() as u64;
        use std::io::Write;
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&row(AGED, 600, "@seat-a the new ask")).unwrap();
        let st = fs::metadata(&path).unwrap();
        let commit = |session: Option<&str>, off: u64| {
            let at = cursor::state(st.dev(), st.ino(), off, None, None, true, 0, Anchor::Unknown);
            let _held = cursor::moving(&store, "ops", SEAT, session).unwrap();
            cursor::commit(&store, "ops", SEAT, session, Some(at.clone()), Some(at)).unwrap();
        };
        commit(Some(SESSION), 0);
        commit(None, read_to);

        let first = pass(&store, &ask("ops"), false);
        let Outcome::Said(line) = &first.outcome else { panic!("the row past the seat's read cursor is owed: {:?}", first.outcome) };
        assert!(line.contains("the new ask"), "the row past the seat's read cursor is said: {line}");
        assert!(!line.contains("aged ask"), "no row the seat already read is said: {line}");
        assert!(!line.contains("waiting"), "nothing the seat already read waits behind it: {line}");
        spend(&store, &first.moves).unwrap();
        let moved = cursor::checked(&store, "ops", SEAT, Some(SESSION), false).0.unwrap();
        assert_eq!(moved.get("off").and_then(Value::as_u64), Some(st.size()), "spent, the session stands past the row said");
        assert_eq!(pass(&store, &ask("ops"), false).outcome, Outcome::Quiet, "a row said once is not said again");
        let _ = fs::remove_dir_all(&root);
    }

    /// Moves a pass staged but never spent (its answer did not go out) leave the row owed: the next pass past the commit
    /// hold says it again (duplicates over loss).
    #[test]
    fn an_unspent_pass_leaves_its_row_owed() {
        let (root, store) = scratch("unspent");
        plant(&store, "ops", "seat-b", "@seat-a look", 600);
        let first = pass(&store, &ask("ops"), false);
        assert!(matches!(first.outcome, Outcome::Said(_)));
        // The commit hold lapses (only this store's: the map is the process's, shared by tests running beside this one).
        out().lock().unwrap().remove(&(store.chat_dir.clone(), SEAT.to_string(), SESSION.to_string()));
        assert_eq!(pass(&store, &ask("ops"), false).outcome, first.outcome);
        let _ = fs::remove_dir_all(&root);
    }

    /// A subagent's boundary and a conversation with no chat session say nothing; a resting seat and a result that may
    /// have shown rows stay the caller's.
    #[test]
    fn the_boundaries_this_pass_does_not_answer() {
        let (root, store) = scratch("floors");
        plant(&store, "ops", "seat-b", "@seat-a look", 600);
        let side = Ask { sidechain: true, ..ask("ops") };
        assert_eq!(pass(&store, &side, false).outcome, Outcome::Quiet);
        let none = Ask { session: None, ..ask("ops") };
        assert_eq!(pass(&store, &none, false).outcome, Outcome::Quiet);
        assert_eq!(pass(&store, &ask("ops"), true).outcome, Outcome::Defer(DEFER_REST));
        assert_eq!(pass(&store, &ask("ops"), false).seen, seen_path(&store, SEAT));
        let _ = fs::remove_dir_all(&root);
    }

    /// `hold_until`: an all-FYI batch younger than `chat.wake_coalesce_s` is held to the moment its eldest row leaves it.
    #[test]
    fn a_young_fyi_batch_is_held_until_its_eldest_leaves_the_window() {
        let (root, store) = scratch("hold");
        fs::write(store.chat_dir.join(".roster.json"), json!({SEAT: {"session": SESSION}, "seat-b": {}}).to_string()).unwrap();
        let names = deliverable::seat_names(SEAT, &delivery::seat_scope(&store, SEAT));
        let settings = store.settings();
        let window = settings.int("chat.wake_coalesce_s") as f64;
        let now = 1_796_000_000.0;
        let row = |age: f64| -> Row {
            let ts = fleetd_infra::time::UtcTimestamp::from_unix_parts((now - age) as i64, 0).unwrap().format_utc_seconds();
            json!({"ts": ts, "from": "seat-b", "text": "fyi", "id": "aaaaaaaa"}).as_object().unwrap().clone()
        };
        if window > 0.0 {
            if crate::needs_act::needs_act(&settings, &row(1.0), &names) {
                assert_eq!(hold_until(&settings, &[row(1.0)], &names, now), None, "a row that needs this seat's ACT is never held");
            } else {
                assert_eq!(hold_until(&settings, &[row(1.0)], &names, now), Some(now + window - 1.0));
            }
            assert_eq!(hold_until(&settings, &[row(window + 1.0)], &names, now), None);
        }
        assert_eq!(hold_until(&settings, &[], &names, now), None);
        let _ = fs::remove_dir_all(&root);
    }

    /// Expired `(chat_dir, seat, session)` entries in `OUT` must be swept when other sessions claim/hold,
    /// without dropping still-live holds.
    #[test]
    fn out_sweeps_expired_sessions_when_other_sessions_pass() {
        let (root, store) = scratch("out-sweep");
        let past = Instant::now() - Duration::from_secs(10);
        let future = Instant::now() + Duration::from_secs(60);
        let live_key: Key = (store.chat_dir.clone(), "seat-live".into(), "sess-live".into());
        let dead_keys: Vec<Key> = (0..20)
            .map(|i| (store.chat_dir.clone(), "seat-dead".into(), format!("dead-{i}")))
            .collect();
        {
            let mut held = out().lock().unwrap_or_else(|e| e.into_inner());
            for k in &dead_keys {
                held.insert(k.clone(), past);
            }
            held.insert(live_key.clone(), future);
        }

        // A completely different session claiming must sweep all expired entries.
        let other: Key = (store.chat_dir.clone(), "seat-other".into(), "sess-other".into());
        assert!(claim(&other));

        let remaining: usize;
        let live_kept: bool;
        {
            let mut held = out().lock().unwrap_or_else(|e| e.into_inner());
            remaining = dead_keys.iter().filter(|k| held.contains_key(*k)).count();
            live_kept = held.remove(&live_key).is_some();
            for k in &dead_keys {
                held.remove(k);
            }
        }
        assert_eq!(remaining, 0, "all 20 expired entries in OUT must be swept, {remaining} lingered");
        assert!(live_kept, "still-live hold must not be swept");
        let _ = fs::remove_dir_all(&root);
    }

    /// Live entries in `OUT` must be capped at 4096 by evicting the soonest-expiring entry on `hold`.
    #[test]
    fn out_caps_live_holds_at_max_out() {
        const CAP: usize = 4096;
        struct Cleanup(Vec<Key>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let mut held = out().lock().unwrap_or_else(|e| e.into_inner());
                for k in &self.0 {
                    held.remove(k);
                }
            }
        }

        let (root, store) = scratch("out-cap");
        let settings = store.settings();
        let now = Instant::now();
        // Use 2s..2.004s deadlines: live (> now) yet strictly sooner than default 5s holds of sibling tests.
        let fill_keys: Vec<Key> = (0..CAP)
            .map(|i| (store.chat_dir.clone(), "seat-cap".into(), format!("cap-{i}")))
            .collect();
        let new_key: Key = (store.chat_dir.clone(), "seat-cap".into(), "cap-overflow".into());
        let mut all_keys = fill_keys.clone();
        all_keys.push(new_key.clone());
        let _cleanup = Cleanup(all_keys);

        {
            let mut held = out().lock().unwrap_or_else(|e| e.into_inner());
            for (i, k) in fill_keys.iter().enumerate() {
                held.insert(k.clone(), now + Duration::from_secs(2) + Duration::from_micros(i as u64));
            }
        }

        hold(new_key.clone(), &settings);

        let (len, has_new, has_earliest) = {
            let held = out().lock().unwrap_or_else(|e| e.into_inner());
            (held.len(), held.contains_key(&new_key), held.contains_key(&fill_keys[0]))
        };
        assert!(has_new, "newly held key must be present in OUT");
        assert!(len <= CAP, "OUT grew to {len} live entries past cap {CAP}");
        assert!(!has_earliest, "soonest-expiring live entry must be evicted when OUT hits cap {CAP}");
        let _ = fs::remove_dir_all(&root);
    }
}
