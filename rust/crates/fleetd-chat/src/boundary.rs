
use crate::cursor::{self, Anchor};
use crate::deliverable::{self, Scope};
use crate::delivery::{self, Reaching, SessionKey};
use crate::render::{helper_short_id, py_str, truthy, Row};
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

/// `_MAX_SCANS`: how many (seat, session) scans the process keeps.
const MAX_SCANS: usize = 512;

/// What one boundary asks: the seat, its chat session (none: a conversation with no chat session) and its primary room.
pub struct Ask<'a> {
    pub seat: &'a str,
    pub session: Option<&'a str>,
    pub primary: &'a str,
    /// A subagent's boundary: a beat of its seat that reads no row.
    pub sidechain: bool,
    pub helper_to: Option<&'a str>,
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

/// `_spend`'s hold: the session's next pass waits for these moves, at most `BOUNDARY_COMMIT_HOLD_S`.
const BOUNDARY_COMMIT_HOLD_S: u64 = 5;
const BOUNDARY_BUDGET_MS: i64 = 1000;
const BOUNDARY_LIST_S: u64 = 30;
const RECOVER_INLINE_MAX_AGE_S: f64 = 86_400.0;
const WAKE_BATCH_MAX: usize = 25;
const BROADCAST_BUDGET_BYTES: usize = 700;
const WAKE_FUTURE_SKEW_S: f64 = 5.0;

fn hold(key: Key, _settings: &Settings) {
    let now = Instant::now();
    let secs = BOUNDARY_COMMIT_HOLD_S;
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
    /// Slugs the restart snapshot fed ([`rooms`]) that no pass has decided yet.
    probe: BTreeSet<String>,
    /// Rooms a recovery announced ([`recover_event`]): slug -> (dev, ino, floor). Rows before the floor were said or
    /// counted once; no cursor moved for them, so an explicit read still lists them, and the boundary says none again
    /// until the room grows past the floor or a read moves this session's cursor to it.
    recovered: HashMap<String, (u64, u64, u64)>,
}

fn scans() -> &'static Mutex<HashMap<Key, Scan>> {
    static SCANS: OnceLock<Mutex<HashMap<Key, Scan>>> = OnceLock::new();
    SCANS.get_or_init(|| Mutex::new(HashMap::new()))
}

type Listed = HashMap<PathBuf, (Instant, Vec<String>)>;
static LISTED: OnceLock<Mutex<Listed>> = OnceLock::new();

/// `_listing`: every room, re-listed at most once per `BOUNDARY_LIST_S`.
fn listing(store: &ChatStore, _settings: &Settings) -> Vec<String> {
    let cache = LISTED.get_or_init(|| Mutex::new(HashMap::new()));
    let ttl = Duration::from_secs(BOUNDARY_LIST_S);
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

fn helper_to_seen_path(store: &ChatStore, seat: &str, helper_to: &str) -> PathBuf {
    store.state_path("helper_to_seen", &format!("{}.{}", seat_key(seat), helper_to))
}

/// The row ids already said to this helper (empty when none yet or the file is unreadable).
fn helper_to_seen(store: &ChatStore, seat: &str, helper_to: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    // fail-open-allow: an absent or unreadable seen file is "nothing said yet" — the row is then said and marked, so a
    // transient read fault costs at most one repeat, never a lost row; a seen mark is best-effort provenance.
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&helper_to_seen_path(store, seat, helper_to)) {
        for line in String::from_utf8_lossy(&bytes).lines() {
            let id = line.trim();
            if !id.is_empty() { seen.insert(id.to_string()); }
        }
    }
    seen
}

/// Record `id` as said to this helper, so a later boundary does not say it again.
fn helper_to_mark_seen(store: &ChatStore, seat: &str, helper_to: &str, id: &str) {
    let mut seen = helper_to_seen(store, seat, helper_to);
    seen.insert(id.to_string());
    let mut body = seen.into_iter().collect::<Vec<_>>().join("\n");
    body.push('\n');
    let _ = crate::store::atomic_write(&helper_to_seen_path(store, seat, helper_to), body.as_bytes());
}

fn helper_addressed_to(stamp: &str, seat: &str, to: &str, others: &BTreeSet<String>) -> bool {
    if stamp.eq_ignore_ascii_case(to) { return true; }
    let short = helper_short_id(seat, to);
    stamp.eq_ignore_ascii_case(&short)
        && !others.iter().any(|other| !other.eq_ignore_ascii_case(to) && helper_short_id(seat, other).eq_ignore_ascii_case(&short))
}

fn lane_helper_ids(path: &std::path::Path) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let Ok(bytes) = fleetd_infra::filecache::read_bounded(path, 1 << 24) else { return ids };
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() { continue; }
        let Ok(row) = serde_json::from_slice::<Map<String, Value>>(line) else { continue };
        if let Some(helper) = row.get("helper").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            ids.insert(helper.to_string());
        }
    }
    ids
}

fn helper_lines_dir(store: &ChatStore, seat: &str, helper: &str) -> PathBuf {
    store.state_path("helper_line", &format!("{}.{}", seat_key(seat), helper))
}

pub fn helper_line(store: &ChatStore, seat: &str, helper: &str, key: &str, line: Option<&str>) -> std::io::Result<bool> {
    if !crate::delivery::valid_helper_id(helper) {
        return Err(std::io::Error::other("not a helper id"));
    }
    let dir = helper_lines_dir(store, seat, helper);
    let waits = dir.join(format!("{}.line", &fleetd_infra::crypto::sha256_hex(key.as_bytes())[..16]));
    if fs::remove_file(waits.with_extension("heard")).is_ok() {
        return Ok(true);
    }
    match line {
        // fail-open-allow: one not there, or not read, is written; the newest words stand
        Some(line) if !fs::read(&waits).is_ok_and(|there| there == line.as_bytes()) => fs::create_dir_all(&dir).and_then(|()| crate::store::atomic_write(&waits, line.as_bytes()).map_err(std::io::Error::other))?,
        Some(_) => {}
        None => drop(fs::remove_file(&waits)), // fail-open-allow: never offered, or just taken
    }
    Ok(false)
}

fn helper_lines_waiting(store: &ChatStore, seat: &str, helper: &str) -> Vec<PathBuf> {
    // fail-open-allow: a helper that was offered nothing has no folder; a line that is not read is taken back to the seat
    let listed = fs::read_dir(helper_lines_dir(store, seat, helper)).into_iter().flatten().flatten().map(|e| e.path());
    listed.filter(|p| p.extension().is_some_and(|x| x == "line")).collect()
}

/// The lines that wait for this helper, each said once.
fn take_helper_lines(store: &ChatStore, seat: &str, helper: &str) -> Option<String> {
    let take = |p: PathBuf| fleetd_infra::fs::read_regular(&p).ok().and_then(|t| String::from_utf8(t).ok()).filter(|_| fs::rename(&p, p.with_extension("heard")).is_ok());
    let said: Vec<String> = helper_lines_waiting(store, seat, helper).into_iter().filter_map(take).collect();
    (!said.is_empty()).then(|| said.join("\n"))
}

fn helper_to_row(store: &ChatStore, seat: &str, helper_to: &str) -> Option<String> {
    if let Some(lines) = take_helper_lines(store, seat, helper_to) {
        return Some(lines);
    }
    let path = store.room_path(&crate::store::dm_room(seat));
    let bytes = fleetd_infra::filecache::read_bounded(&path, 1 << 24).ok()?;
    let seen = helper_to_seen(store, seat, helper_to);
    let others = lane_helper_ids(&path);
    let mut last: Option<(String, String)> = None;
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() { continue; }
        let Ok(row) = serde_json::from_slice::<Map<String, Value>>(line) else { continue };
        let Some(id) = row.get("id").and_then(Value::as_str) else { continue };
        if row.get("helper_to").and_then(Value::as_str).is_some_and(|h| helper_addressed_to(h, seat, helper_to, &others))
            && !seen.contains(id) {
            let from = row.get("from").and_then(Value::as_str).unwrap_or("?").to_string();
            let helper = row.get("helper").and_then(Value::as_str).unwrap_or("?").to_string();
            last = Some((id.to_string(), format!("{from}/helper/{helper}")));
        }
    }
    let (id, sender) = last?;
    helper_to_mark_seen(store, seat, helper_to, &id);
    Some(format!("a row from {sender} reaches you: {id}"))
}

pub fn helper_line_waits(store: &ChatStore, seat: &str, agent: &str) -> bool {
    let agent = agent.trim();
    if agent.is_empty() { return false; }
    if !helper_lines_waiting(store, seat, agent).is_empty() { return true; }
    let path = store.room_path(&crate::store::dm_room(seat));
    let Ok(bytes) = fleetd_infra::filecache::read_bounded(&path, 1 << 24) else { return false };
    let seen = helper_to_seen(store, seat, agent);
    let others = lane_helper_ids(&path);
    bytes
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_slice::<Map<String, Value>>(line).ok())
        .filter(|row| row.get("id").and_then(Value::as_str).is_some_and(|id| !seen.contains(id)))
        .filter(|row| row.get("helper_to").and_then(Value::as_str).is_some_and(|h| helper_addressed_to(h, seat, agent, &others)))
        .count()
        > 0
}

pub fn pass_on(
    store: &ChatStore, plane: Option<&WakePlane>, watch: Option<&RoomWatch>, ask: &Ask<'_>, resting: bool,
    stamps: Option<&RoomStamps>,
) -> Pass {
    let seen = seen_path(store, ask.seat);
    let quiet = |outcome| Pass { outcome, seen: seen.clone(), moves: Vec::new(), quiet_until: None };
    if ask.sidechain {
        if let Some(helper_to) = ask.helper_to.filter(|h| !h.trim().is_empty()) {
            if let Some(line) = helper_to_row(store, ask.seat, helper_to) {
                return Pass { outcome: Outcome::Said(line), seen, moves: Vec::new(), quiet_until: None };
            }
        }
        return quiet(Outcome::Quiet);
    }
    let Some(session) = ask.session.filter(|s| !s.is_empty()) else { return quiet(Outcome::Quiet); };
    let key: Key = (store.chat_dir.clone(), ask.seat.to_string(), session.to_string());
    if !claim(&key) { return quiet(Outcome::Quiet); }
    let settings = store.settings();
    let (line, moves, quiet_until) = deliver(store, plane, watch, &settings, ask.seat, session, ask.primary, &key, resting, stamps);
    let moves: Vec<Value> = moves.into_iter().map(|m| m.to_value(ask.seat, session)).collect();
    if !moves.is_empty() { hold(key, &settings); }
    let quiet_until = (line.is_none() && moves.is_empty()).then_some(quiet_until).flatten();
    Pass { outcome: line.map_or(Outcome::Quiet, Outcome::Said), seen, moves, quiet_until }
}

/// The owner's unread rows of the seat's lane and room, for a prompt: a turn with no tool call reaches no boundary.
/// Moves as a boundary's, so each is said once; every other row stays owed.
pub fn his_words(store: &ChatStore, seat: &str, session: &str, primary: &str) -> (Vec<String>, Vec<Value>) {
    let (settings, sc) = (store.settings(), delivery::seat_scope(store, seat));
    let (names, lane) = (deliverable::seat_names(seat, &sc), crate::store::dm_room(seat));
    [lane.as_str(), primary].iter().filter(|room| owes(store, room, seat, session)).filter_map(|room| {
        match room_event(store, &settings, room, seat, session, &sc, &names, room.starts_with(DM_PREFIX), 0, true, false, true) {
            RoomCheck::Said(line, event) => Some((line, event.to_value(seat, session))),
            _ => None,
        }
    }).unzip()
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
           seat: &str, session: &str, primary: &str, key: &Key, resting: bool, stamps: Option<&RoomStamps>)
           -> (Option<String>, Vec<Move>, Option<f64>) {
    let give_up = Instant::now() + fleetd_infra::time::safe_duration_secs(BOUNDARY_BUDGET_MS.max(1) as f64 / 1000.0);
    let restart_hold = crate::look::restarting(store, seat);
    let hold = resting || restart_hold;
    let sc = delivery::seat_scope(store, seat);
    let names = deliverable::seat_names(seat, &sc);
    let mut tracked_cache: Option<bool> = None;
    let (rooms, size, probe) = rooms(store, plane, watch, settings, seat, primary, &sc, &names, key, stamps);
    let mut revisit = Vec::new();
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
        if i > 0 && Instant::now() > give_up {
            let mut left = rooms[i..].to_vec();
            left.extend(revisit);
            record(&newly_clean, &dirty_rooms, left);
            return (None, moves, None);
        }
        let rk = slug(room);
        let probing = probe.contains(&rk);
        // Release the process-wide guard before checking disk or retiring a spent floor.
        let saved = scans().lock().unwrap_or_else(|e| e.into_inner()).get(key).and_then(|s| s.recovered.get(&rk).copied());
        let mut floor = None;
        if let Some(rec) = saved {
            match recovered(store, room, seat, session, rec) {
                Recovered::Quiet => {
                    if let Some(Some(s)) = stamps.and_then(|st| st.get(&rk)) { newly_clean.push((rk, *s)); }
                    continue;
                }
                Recovered::Past => floor = Some(rec),
                Recovered::Gone => {
                    if let Some(scan) = scans().lock().unwrap_or_else(|e| e.into_inner()).get_mut(key) {
                        if scan.recovered.get(&rk) == Some(&rec) { scan.recovered.remove(&rk); }
                    }
                }
            }
        }
        if !hold && (probing || floor.is_some()) && owes(store, room, seat, session) {
            match recover_event(store, settings, room, seat, session, &sc, &names, floor) {
                Recover::Said(line, event) => {
                    dirty_rooms.push(rk);
                    let mut left = rooms[i + 1..].to_vec();
                    left.extend(revisit);
                    left.push(room.clone());
                    record(&newly_clean, &dirty_rooms, left);
                    moves.push(*event);
                    return (Some(line), moves, None);
                }
                Recover::Floor(f) => {
                    if let Some(scan) = scans().lock().unwrap_or_else(|e| e.into_inner()).get_mut(key) {
                        if let Some(rec) = scan.recovered.get_mut(&rk) {
                            if Some(*rec) == floor { rec.2 = rec.2.max(f); }
                        }
                    }
                    revisit.push(room.clone());
                    continue;
                }
                Recover::No => {}
            }
        }
        // A recovery answer above consumes its probe only on spend: a dropped move must retry.
        if !hold && probing {
            if let Some(scan) = scans().lock().unwrap_or_else(|e| e.into_inner()).get_mut(key) {
                scan.probe.remove(&rk);
            }
        }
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
        // Backfill sets the read position, not whether a row is addressed to us. Probe
        // from the carried position, join or room start even for tracked seats. Only a
        // complete, empty read can skip the mint; let room_event repair partial cursors.
        if !hold && probing && matches!(cursor::checked(store, room, seat, Some(session), false), (None, None))
            && matches!(cursor::checked(store, room, seat, Some(session), true), (None, None))
        {
            let (rows, whole) = pending_rows(store, settings, room, seat, session, &sc, None, None);
            if whole && rows.is_empty() {
                if let Some(Some(s)) = stamps.and_then(|st| st.get(&rk)) { newly_clean.push((rk, *s)); }
                continue;
            }
        }
        match room_event(store, settings, room, seat, session, &sc, &names, backfill, window_s, resting, restart_hold, false) {
            RoomCheck::Said(line, event) => {
                dirty_rooms.push(rk);
                // One wake can cover several rows. Recheck behind the unvisited rooms:
                // spend, not the notification token, proves how far this seat got.
                let mut left = rooms[i + 1..].to_vec();
                left.extend(revisit);
                left.push(room.clone());
                record(&newly_clean, &dirty_rooms, left);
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
            RoomCheck::RestHeld => {
                held_rooms.insert(rk.clone());
                dirty_rooms.push(rk);
                continue;
            }
            RoomCheck::Quiet => {
                if let Some(Some(s)) = stamps.and_then(|st| st.get(&rk)) { newly_clean.push((rk, *s)); }
                continue;
            }
            RoomCheck::Uncertain => {
                dirty_rooms.push(rk);
                uncertain = true;
            }
        }
        // A held row, a partial crossing, or a failed read needs no further write to be due.
        revisit.push(room.clone());
    }
    record(&newly_clean, &dirty_rooms, revisit);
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
                if !hold { scan.swept_once = true; }
            }
            let now = now_secs();
            let mut until = ripens.map_or(now + QUIET_TTL_S, |r| (now + QUIET_TTL_S).min(r));
            if resting {
                if let Some(ru) = crate::look::rest_of(store, seat, now).1 {
                    until = until.min(ru);
                }
            }
            (until > now).then_some(until)
        })
    } else {
        None
    };
    (None, moves, quiet_until)
}

#[allow(clippy::too_many_arguments)]
fn rooms(store: &ChatStore, plane: Option<&WakePlane>, watch: Option<&RoomWatch>, settings: &Settings,
         seat: &str, primary: &str, sc: &Scope, names: &[String], key: &Key, stamps: Option<&RoomStamps>)
         -> (Vec<String>, usize, BTreeSet<String>) {
    let mut out: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut fed: Vec<String> = Vec::new();
    let mut add = |room: &str, out: &mut Vec<String>| -> bool {
        if room.is_empty() || !seen.insert(slug(room)) { return false; }
        out.push(room.to_string());
        true
    };
    let watched = watch.is_some_and(RoomWatch::watched);
    let prev_tok = scans().lock().unwrap_or_else(|e| e.into_inner()).get(key).and_then(|s| s.token);
    if let Some(w) = watch.filter(|_| watched) { w.drain(); }
    let (mut next_tok, first, since) = match plane {
        Some(plane) => plane.boundary_since(prev_tok, seat),
        None => (None, true, BTreeSet::new()),
    };
    let listed: Vec<String> = if first || !watched {
        match stamps {
            Some(st) => st.keys().filter(|r| !r.starts_with(DM_PREFIX)).cloned().collect(),
            None if watched => {
                // A room born between watchers may be absent from the old TTL cache.
                let (mut names, skipped) = crate::readop::partial_rooms(store, false);
                if skipped != 0 { next_tok = None; }
                names.sort();
                names
            }
            None => listing(store, settings),
        }
    } else {
        Vec::new()
    };
    let size = if watched { 0 } else { store.boundary_rotate_rooms };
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
    // Both a budget cut and a one-event answer leave an unvisited suffix. Resume it first:
    // otherwise a fresh home event can preempt the same notified room on every boundary.
    for room in &left { add(room, &mut out); }
    let lane = crate::store::dm_room(seat);
    if store.room_path(&lane).exists() { add(&lane, &mut out); }
    add(primary, &mut out);
    for pin in [sc.home.as_deref(), Some("main")].into_iter().flatten() {
        if store.room_path(pin).exists() { add(pin, &mut out); }
    }
    // Even before the first token a notified, non-standing room can have an invite. With
    // rotation off, discarding that notification would leave it invisible until another write.
    for room in &since { add(room, &mut out); }
    if first {
        for room in standing_rooms(&listed, names) { add(&room, &mut out); }
        if watched {
            for room in &listed {
                if add(room, &mut out) { fed.push(slug(room)); }
            }
        }
    }
    for room in &changed { add(room, &mut out); }
    if !listed.is_empty() && size > 0 {
        let n = listed.len();
        for k in 0..size.min(n) { add(&listed[(at + k) % n], &mut out); }
    }
    let probe = {
        let mut all = scans().lock().unwrap_or_else(|e| e.into_inner());
        match all.get_mut(key) {
            Some(scan) => {
                for s in fed { scan.probe.insert(s); }
                scan.probe.clone()
            }
            None => BTreeSet::new(),
        }
    };
    (out, size, probe)
}

/// `_standing_rooms`: the listed standing rooms that may be this seat's (`meldstanding.room_for`): a name segment is
/// one of its names, as `room_for` cuts it.
pub(crate) fn standing_rooms(listed: &[String], names: &[String]) -> Vec<String> {
    let mut marks: Vec<String> = Vec::new();
    for n in names {
        let cut: String = n
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' { c } else { '-' })
            .collect();
        let full = cut.trim_matches('-');
        if full.is_empty() {
            continue;
        }
        marks.push(format!("-{full}-"));
        let part: String = full.chars().take(14).collect();
        let part = part.trim_matches('-');
        if !part.is_empty() && part != full {
            marks.push(format!("-{part}-"));
        }
    }
    listed
        .iter()
        .filter(|n| n.strip_prefix(crate::meld::standing::PREFIX).is_some_and(|rest| {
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
    match owed_window(store, settings, room, seat, session, sc, start, None) {
        Ok(owed) => {
            let rows = owed.entries.into_iter().filter(|(_, s, _)| keep.is_none_or(|k| k.contains(s))).map(|(r, _, _)| r).collect();
            (rows, owed.whole)
        }
        Err(()) => (Vec::new(), false),
    }
}

/// The rows one window past this session's position still owes, with their spans: [`pending_rows`] and the recovery read.
struct Owed {
    dev: u64,
    ino: u64,
    entries: Vec<(Row, u64, u64)>,
    /// Where the window's last complete row ends.
    end: u64,
    whole: bool,
}

#[allow(clippy::too_many_arguments)]
fn owed_window(store: &ChatStore, settings: &Settings, room: &str, seat: &str, session: &str, sc: &Scope,
               start: Option<Value>, floor: Option<(u64, u64, u64)>) -> Result<Owed, ()> {
    let (cur, fault) = cursor::checked(store, room, seat, Some(session), false);
    if fault.is_some() {
        return Err(());
    }
    // A spent recovery is a transient read position, not a fallback for a missing
    // session cursor. Resume one bounded window there even if the cursor still trails it.
    let cur = if let Some((dev, ino, off)) = floor {
        let resume = Value::Object(cursor::state(dev, ino, off, None, None, true, 0, Anchor::Unknown));
        cur.filter(|c| cursor::behind(at_of(c), at_of(&resume))).or(Some(resume))
    } else { cur };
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
                Err(_) => return Err(()),
            }
        }
    };
    let got = match delivery::window(store, room, &cur, None) {
        Ok(Some(got)) => got,
        Ok(None) => return Ok(Owed { dev: 0, ino: 0, entries: Vec::new(), end: 0, whole: true }),
        Err(_) => return Err(()),
    };
    let (dev, ino) = (got.dev.unwrap_or(0), got.ino.unwrap_or(0));
    let wake_cur = cursor::checked(store, room, seat, Some(session), true).0.unwrap_or(Value::Null);
    let mut size = None;
    if (wake_cur.get("dev").and_then(Value::as_u64), wake_cur.get("ino").and_then(Value::as_u64)) == (Some(dev), Some(ino)) {
        if let Ok(st) = fs::metadata(store.room_path(room)) {
            if (st.dev(), st.ino()) == (dev, ino) {
                size = Some(st.size());
            }
        }
    }
    let mut reach = Reaching::new(dev, ino, &wake_cur, seat, room, settings, sc, BTreeSet::new(), true, false, got.replaced, size, false);
    if got.entries.iter().any(|(row, start, end)| reach.needs_acked(row.as_ref(), *start, *end)) {
        reach.set_acked(delivery::acked_at(store, room, &got.entries, seat, &SessionKey::Of(Some(session.to_string()))));
    }
    let entries = got
        .entries
        .iter()
        .filter(|(row, start, end)| reach.reaches(row.as_ref(), *start, *end))
        .filter_map(|(row, start, end)| row.clone().map(|r| (r, *start, *end)))
        .collect();
    let end = got.entries.last().map_or(got.base, |e| e.2);
    Ok(Owed { dev, ino, entries, end, whole: !got.truncated })
}

/// What a room a recovery announced owes this pass.
enum Recovered {
    /// Nothing past the floor: the room is clean for this session.
    Quiet,
    /// The room grew past the floor.
    Past,
    /// The log was replaced or a read moved this session's cursor to the floor: the room is read as any other.
    Gone,
}

fn recovered(store: &ChatStore, room: &str, seat: &str, session: &str, (dev, ino, floor): (u64, u64, u64)) -> Recovered {
    let Ok(st) = fs::metadata(store.room_path(room)) else { return Recovered::Gone };
    if (st.dev(), st.ino()) != (dev, ino) {
        return Recovered::Gone;
    }
    if let (Some(cur), None) = cursor::checked(store, room, seat, Some(session), false) {
        let (d, i, off) = at_of(&cur);
        if (d, i) == (Some(dev), Some(ino)) && off.unwrap_or(0) >= floor {
            return Recovered::Gone;
        }
    }
    if st.size() <= floor { Recovered::Quiet } else { Recovered::Past }
}

/// What [`recover_event`] decided.
enum Recover {
    /// The line and the move that remembers the floor once spent.
    Said(String, Box<Move>),
    /// Nothing to say past the floor; it now stands here.
    Floor(u64),
    /// Not a recovery: the room is read as any other.
    No,
}

/// A room the restart snapshot fed (or one a recovery already announced, read past its `floor`): rows older than
/// `RECOVER_INLINE_MAX_AGE_S` (one day) are not said one a boundary; the first visit says ONE count line for them, and the
/// fresh rows ride inline beside it. No delivery or wake cursor moves, so an explicit read still lists every row; the
/// spent move keeps the floor in this session's scan, so nothing before it is said again. A first visit owing one row,
/// or no older row, is read as any other room.
#[allow(clippy::too_many_arguments)]
fn recover_event(store: &ChatStore, settings: &Settings, room: &str, seat: &str, session: &str, sc: &Scope, names: &[String],
                 floor: Option<(u64, u64, u64)>) -> Recover {
    let Ok(owed) = owed_window(store, settings, room, seat, session, sc, None, floor) else { return Recover::No };
    let cutoff = now_secs() - RECOVER_INLINE_MAX_AGE_S;
    let old = |row: &Row| row.get("ts").and_then(Value::as_str).and_then(crate::readop::parse_ts_epoch).is_some_and(|at| (at as f64) < cutoff);
    let olds: Vec<&Row> = owed.entries.iter().map(|(r, _, _)| r).filter(|r| old(r)).collect();
    if floor.is_none() && (owed.entries.len() < 2 || olds.is_empty()) {
        return Recover::No;
    }
    let fresh: Vec<&(Row, u64, u64)> = owed.entries.iter().filter(|(r, _, _)| !old(r)).collect();
    let cap = WAKE_BATCH_MAX;
    let shown = &fresh[..fresh.len().min(cap)];
    let to = if fresh.len() > cap { shown.last().map_or(owed.end, |e| e.2) } else { owed.end };
    if floor.is_some() && shown.is_empty() {
        return Recover::Floor(to);
    }
    let where_ = where_of(settings, room);
    let mut lines = Vec::new();
    let name = crate::roomname::shown(settings, room);
    if floor.is_none() {
        let since = olds.first().and_then(|r| r.get("ts")).and_then(Value::as_str).map_or("?", |t| t.get(..10).unwrap_or(t));
        lines.push(format!(
            "[fleet chat{where_} \u{2192} {seat}] {n}{more} older row{s} owed since {since}, not said inline (older than {} h); fleet chat read --room {name}",
            (RECOVER_INLINE_MAX_AGE_S as u64 / 3600),
            n = olds.len(),
            more = if owed.whole { "" } else { "+" },
            s = if olds.len() == 1 { "" } else { "s" },
        ));
    }
    let rows: Vec<Row> = shown.iter().map(|(r, _, _)| r.clone()).collect();
    let (rendered, complete) = render_group(&rows, &where_, seat, names, settings);
    let budget = crate::wake::seat_word(settings, "chat.broadcast_budget_bytes_by_seat", seat)
        .unwrap_or(BROADCAST_BUDGET_BYTES);
    let (kept, _, kept_ids) = broadcast_budget(settings, &rows, rendered, names, budget, room.starts_with(DM_PREFIX));
    lines.extend(kept);
    if fresh.len() > shown.len() {
        let behind = fresh[shown.len()..].iter().map(|(r, _, _)| r);
        let said = his_first(settings, behind, &where_, seat, names, lines.join("\n"));
        lines = vec![said];
        lines.push(format!("(+{} waiting \u{2014} fleet chat read --room {name})", fresh.len() - shown.len()));
    }
    Recover::Said(lines.join("\n"), Box::new(Move {
        room: room.to_string(),
        seat: String::new(),
        session: String::new(),
        from: Value::Null,
        wake: Value::Null,
        target: Map::new(),
        cleared: BTreeSet::new(),
        whole: kept_whole(&kept_ids, &complete),
        fresh: false,
        delivered: kept_ids,
        done: BTreeSet::new(),
        recover: Some((owed.dev, owed.ino, to)),
    }))
}

/// `_held_back`: if the rows owed in `room` are young enough that the coalesce window holds them back, return when the
/// eldest leaves the window.
#[allow(clippy::too_many_arguments)]
fn held_back(store: &ChatStore, settings: &Settings, room: &str, seat: &str, session: &str, sc: &Scope, names: &[String],
             _backfill: bool) -> Option<f64> {
    let (rows, read) = pending_rows(store, settings, room, seat, session, sc, None, None);
    read.then(|| hold_until(settings, &rows, names, now_secs())).flatten()
}

use fleetd_infra::time::now_epoch as now_secs;

/// `boundary.hold_until`: when the eldest of these all-FYI rows leaves `chat.wake_coalesce_s`, or None.
pub fn hold_until(settings: &Settings, rows: &[Row], names: &[String], now: f64) -> Option<f64> {
    let window_s = settings.int("chat.wake_coalesce_s");
    if window_s <= 0 || rows.is_empty() {
        return None;
    }
    let skew = WAKE_FUTURE_SKEW_S;
    let mut eldest: Option<f64> = None;
    for row in rows {
        // What fleet says of his own acts is heard at the next step.
        let his = ["TEAM", "OWNER"].iter().any(|tag| crate::needs_act::from_fleet(settings, row, tag));
        if his || crate::deliverable::landed_line(row) || crate::needs_act::needs_act(settings, row, names) {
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
    let cap = WAKE_BATCH_MAX;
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

/// `boundary.broadcast_budget`: (the lines that render, how many broadcast rows were held back, the row ids that rendered).
/// A DM, a row that names this seat and a row that needs its ACT are never budgeted; a row that does not fit makes no room for a later one.
fn broadcast_budget(settings: &Settings, rows: &[Row], lines: Vec<String>, names: &[String], budget: usize, dm: bool)
                    -> (Vec<String>, usize, Vec<String>) {
    let (mut out, mut held_back, mut left, mut kept_ids) = (Vec::new(), 0usize, budget, Vec::new());
    for (row, line) in rows.iter().zip(lines) {
        let rid = row_id(Some(row)).unwrap_or_else(|| delivery::row_key(row));
        let text = match row.get("text") {
            Some(v) if truthy(Some(v)) => py_str(v),
            _ => String::new(),
        };
        let mut stripped = row.clone();
        stripped.insert("text".into(), Value::String(strip_broadcast(&text)));
        if dm || crate::needs_act::addresses(settings, &stripped, names) || crate::needs_act::needs_act(settings, row, names) {
            out.push(line);
            kept_ids.push(rid);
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
        kept_ids.push(rid);
    }
    (out, held_back, kept_ids)
}

/// Previews belong in the trace, but only complete renders kept by the budget can settle asks.
fn render_group(rows: &[Row], where_: &str, seat: &str, names: &[String], settings: &Settings)
                -> (Vec<String>, BTreeSet<String>) {
    let mut complete = BTreeSet::new();
    let lines = rows.iter().map(|row| {
        let (line, whole) = crate::wake::render_delivery(row, where_, seat, names, settings);
        if whole {
            complete.extend(row_id(Some(row)));
        }
        line
    }).collect();
    (lines, complete)
}

/// Rows in the owner's name that wait behind this event, said before it: a repeat, so no cursor moves and no row is
/// marked shown; each still arrives in its own turn.
fn his_first<'a>(settings: &Settings, behind: impl Iterator<Item = &'a Row>, where_: &str, seat: &str, names: &[String], line: String) -> String {
    let owners = crate::needs_act::owner_names(settings);
    let mut out: Vec<String> = behind
        .filter(|row| crate::needs_act::bears_owner_name(row, &owners))
        .map(|row| crate::wake::render_delivery(row, where_, seat, names, settings).0)
        .collect();
    out.push(line);
    out.join("\n")
}

fn kept_whole(ids: &[String], complete: &BTreeSet<String>) -> Vec<String> {
    ids.iter().filter(|id| complete.contains(*id)).cloned().collect()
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

fn where_of(settings: &Settings, room: &str) -> String {
    if room.starts_with(DM_PREFIX) {
        " dm".to_string()
    } else if room == "main" {
        String::new()
    } else {
        format!(" #{}", crate::roomname::shown(settings, room))
    }
}

fn row_id(row: Option<&Row>) -> Option<String> {
    row.and_then(|r| r.get("id")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

enum RoomCheck {
    Said(String, Move),
    Crossed(Move),
    Held(f64),
    RestHeld,
    Quiet,
    Uncertain,
}

/// `boundary.room_event`: one pass over one room.
///
/// For cursored rooms (`delivery_cur` and `wake_cur` both present), evaluates `chat.wake_coalesce_s` directly on the
/// single `delivery::window` already read under the room lock instead of running a duplicate `pending_rows` pass.
#[allow(clippy::too_many_arguments)]
fn room_event(store: &ChatStore, settings: &Settings, room: &str, seat: &str, session: &str, sc: &Scope, names: &[String],
              backfill: bool, window_s: i64, resting: bool, restart_hold: bool, his: bool) -> RoomCheck {
    let now = now_secs();
    let hold = resting || restart_hold;
    // A move into another folder holds the owner's rows too, on the prompt's path as at a boundary.
    let moving = crate::look::moving(store, seat).is_some();
    let rest_admits = |r: &Row| {
        if moving { return crate::look::passes_restart(store, settings, seat, r, now); }
        if his { return crate::needs_act::bears_owner_name(r, &crate::needs_act::owner_names(settings)); }
        if restart_hold { return crate::look::passes_restart(store, settings, seat, r, now); }
        crate::needs_act::owner_message(r, settings) || crate::restroute::admits(store, settings, seat, r, now)
    };
    let delivery_cur = cursor::checked(store, room, seat, Some(session), false).0;
    let wake_cur = cursor::checked(store, room, seat, Some(session), true).0;
    let cursorless = delivery_cur.is_none() || wake_cur.is_none();
    let mut wrote_cursor = false;
    if cursorless {
        if hold {
            let (rows, whole) = pending_rows(store, settings, room, seat, session, sc, None, None);
            if !whole { return RoomCheck::Uncertain; }
            if rows.is_empty() { return RoomCheck::Quiet; }
            if !rows.iter().any(&rest_admits) { return RoomCheck::RestHeld; }
        } else if window_s > 0 {
            if let Some(until) = held_back(store, settings, room, seat, session, sc, names, backfill) {
                return RoomCheck::Held(until);
            }
        }
        if !hold && delivery_cur.is_none() && wake_cur.is_none() && crate::wake::quiet_since_join(store, room, seat, Some(session), None) {
            return RoomCheck::Quiet;
        }
        let at_start = backfill || (delivery_cur.is_none() && crate::wake::born_after_join(store, room, seat));
        let inherited = crate::wake::init_cursor(store, room, seat, Some(session), at_start, None).unwrap_or(false);
        wrote_cursor = true;
        if delivery_cur.is_none() && !inherited && !at_start {
            return RoomCheck::Uncertain;
        }
    }
    let Ok(_room_lock) = cursor::lock_room(store, room) else { return RoomCheck::Uncertain };
    let Some(delivery_cur) = cursor::checked(store, room, seat, Some(session), false).0 else { return RoomCheck::Uncertain };
    let Some(wake_cur) = cursor::checked(store, room, seat, Some(session), true).0 else { return RoomCheck::Uncertain };
    let got = match delivery::window(store, room, &delivery_cur, None) {
        Ok(Some(got)) => got,
        Ok(None) => return if wrote_cursor { RoomCheck::Uncertain } else { RoomCheck::Quiet },
        Err(_) => return RoomCheck::Uncertain,
    };
    let (dev, ino) = (got.dev.unwrap_or(0), got.ino.unwrap_or(0));
    let wake_past_eof_any = !hold && !cursorless && window_s > 0 && !got.truncated && got.file_size.is_some_and(|s| {
        (wake_cur.get("dev").and_then(Value::as_u64), wake_cur.get("ino").and_then(Value::as_u64)) == (Some(dev), Some(ino))
            && wake_cur.get("off").and_then(Value::as_u64).unwrap_or(0) > s
    });
    let mut reach = Reaching::new(dev, ino, &wake_cur, seat, room, settings, sc, BTreeSet::new(), true, false, got.replaced, None, false);
    let mut acked = if wake_past_eof_any || got.entries.iter().any(|(row, start, end)| reach.needs_acked(row.as_ref(), *start, *end)) {
        delivery::acked_at(store, room, &got.entries, seat, &SessionKey::Of(Some(session.to_string())))
    } else {
        BTreeSet::new()
    };
    // A row this seat's wait already printed is passed like an acked one. The owner's stays: the boundary says his whole.
    let handed = delivery::handed_ids(store, seat);
    if !handed.is_empty() {
        acked.extend(got.entries.iter().filter_map(|(row, start, _)| {
            let row = row.as_ref().filter(|r| !crate::needs_act::owner_message(r, settings))?;
            let id = row.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string);
            handed.contains(&id.unwrap_or_else(|| delivery::row_key(row))).then_some(*start)
        }));
    }
    reach.set_acked(acked.clone());
    let entries = &got.entries;
    let at = Stood { got: &got, from: &delivery_cur, wake: &wake_cur, reach: &reach, acked: &acked };
    let mut crossed: Vec<(Option<Row>, u64, u64)> = Vec::new();
    let mut last_end = got.base;
    let mut last_rid = got.ground.clone();
    let mut last_key = if got.anchor_unknown { Key2::Unknown } else { got.anchor.clone().map_or(Key2::Start, Key2::Row) };
    let mut saw_held = false;
    let mut hit = None;
    for (i, (row, start, end)) in entries.iter().enumerate() {
        if reach.reaches(row.as_ref(), *start, *end) {
            if !hold || row.as_ref().is_some_and(&rest_admits) {
                hit = Some(i);
                break;
            }
            saw_held = true;
            continue;
        }
        if !saw_held {
            crossed.push((row.clone(), *start, *end));
            last_end = *end;
            last_rid = row_id(row.as_ref()).or(last_rid);
            if let Some(r) = row {
                last_key = Key2::Row(delivery::row_key(r));
            }
        }
    }
    if !hold && !cursorless && window_s > 0 && !got.truncated {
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
            if let Some(until) = hold_until(settings, &pending, names, now) {
                return RoomCheck::Held(until);
            }
        }
    }
    let Some(hit) = hit else {
        if hold && (!got.truncated || saw_held) {
            return if got.truncated { RoomCheck::Uncertain } else { RoomCheck::RestHeld };
        }
        let active = truthy(delivery_cur.get("active")) || !entries.is_empty();
        return RoomCheck::Crossed(at.write(room, last_end, last_rid.as_deref(), &last_key, active, &crossed, got.skip.as_deref(), Vec::new()));
    };
    let (row, start, end) = (&entries[hit].0, entries[hit].1, entries[hit].2);
    let Some(first) = row.clone() else { return RoomCheck::Uncertain };
    let mut grouped = vec![first.clone()];
    let (mut last_i, mut cursor_end) = (hit, end);
    let mut cursor_rid = row_id(Some(&first));
    let mut cursor_key = Key2::Row(delivery::row_key(&first));
    let react = truthy(first.get("react"));
    if !saw_held {
        crossed.push((row.clone(), start, end));
    }
    if !hold {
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
    }
    let waiting = entries[last_i + 1..]
        .iter()
        .filter(|(r, s, e)| reach.reaches(r.as_ref(), *s, *e) && (!hold || r.as_ref().is_some_and(&rest_admits)))
        .count();
    let dm = room.starts_with(DM_PREFIX);
    let where_ = where_of(settings, room);
    let mut whole = Vec::new();
    let (mut line, delivered_ids) = if react {
        let ids: Vec<String> = grouped
            .iter()
            .map(|r| row_id(Some(r)).unwrap_or_else(|| delivery::row_key(r)))
            .collect();
        let ts = text_or(first.get("ts"), "?");
        let his = crate::ownerclock::OwnerClock::of(settings).beside(&ts);
        (
            format!("[fleet chat reaction{where_} \u{2192} {seat} {his}@{ts}] {}", reaction_body(&grouped)),
            ids,
        )
    } else {
        let budget = crate::wake::seat_word(settings, "chat.broadcast_budget_bytes_by_seat", seat)
            .unwrap_or(BROADCAST_BUDGET_BYTES);
        let owners = crate::needs_act::owner_names(settings);
        grouped.sort_by_key(|row| !crate::needs_act::bears_owner_name(row, &owners));
        let (rendered, complete) = render_group(&grouped, &where_, seat, names, settings);
        let (kept, held_back, kept_ids) = broadcast_budget(settings, &grouped, rendered, names, budget, dm);
        whole = kept_whole(&kept_ids, &complete);
        let mut line = kept.join("\n");
        if held_back > 0 {
            line.push_str(&format!(
                " (+{held_back} broadcast row{} held back \u{2014} broadcast budget {budget} B, setting chat.broadcast_budget_bytes_by_seat; fleet chat read --room {})",
                if held_back != 1 { "s" } else { "" },
                crate::roomname::shown(settings, room)
            ));
        }
        (line, kept_ids)
    };
    let behind = entries[last_i + 1..]
        .iter()
        .filter(|(r, s, e)| reach.reaches(r.as_ref(), *s, *e) && (!hold || r.as_ref().is_some_and(&rest_admits)))
        .filter_map(|(r, _, _)| r.as_ref());
    line = his_first(settings, behind, &where_, seat, names, line);
    if waiting > 0 {
        let read = if dm { " --dm".to_string() } else if room == "main" { String::new() } else { format!(" --room {}", crate::roomname::shown(settings, room)) };
        line.push_str(&format!(" (+{waiting} waiting \u{2014} fleet chat read{read})"));
    }
    let mut event = if saw_held {
        // Non-admitted rows precede this admitted row: keep delivery_cur before them and mark this row in wake.done.
        let active = truthy(delivery_cur.get("active")) || !entries.is_empty();
        let mut mv = at.write(room, last_end, last_rid.as_deref(), &last_key, active, &crossed, None, delivered_ids);
        let occ = cursor::occurrence(dev, ino, start);
        mv.cleared.insert(occ.clone());
        mv.done.insert(occ);
        mv
    } else {
        at.write(room, cursor_end, cursor_rid.as_deref(), &cursor_key, true, &crossed, None, delivered_ids)
    };
    event.whole = whole;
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
             skip: Option<&str>, delivered: Vec<String>) -> Move {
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
            whole: Vec::new(),
            fresh: self.got.replaced,
            delivered,
            done: BTreeSet::new(),
            recover: None,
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
    /// Kept, uncropped message IDs only; crossing a row does not imply showing it.
    whole: Vec<String>,
    fresh: bool,
    /// Row ids actually rendered into the boundary note (empty for `RoomCheck::Crossed`).
    delivered: Vec<String>,
    /// Occurrence tokens (`dev:ino:start`) delivered past an earlier held row without advancing `delivery_cur`.
    done: BTreeSet<String>,
    /// A recovery's (dev, ino, floor): spent, it is kept in the session's scan and no cursor moves.
    recover: Option<(u64, u64, u64)>,
}

impl Move {
    fn to_value(&self, seat: &str, session: &str) -> Value {
        let mut obj = json!({
            "room": self.room, "seat": seat, "session": session, "from": self.from, "wake": self.wake,
            "target": self.target, "cleared": self.cleared, "whole": self.whole, "fresh": self.fresh,
        });
        if !self.delivered.is_empty() {
            obj["delivered"] = json!(self.delivered);
        }
        if !self.done.is_empty() {
            obj["done"] = json!(self.done);
        }
        if let Some((dev, ino, floor)) = self.recover {
            obj["recover"] = json!([dev, ino, floor]);
        }
        obj
    }

    fn from_value(v: &Value) -> Option<Move> {
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let delivered = v
            .get("delivered")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let done = v
            .get("done")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        Some(Move {
            room: text("room")?,
            seat: text("seat")?,
            session: text("session")?,
            from: v.get("from")?.clone(),
            wake: v.get("wake")?.clone(),
            target: v.get("target")?.as_object()?.clone(),
            cleared: v.get("cleared")?.as_array()?.iter().filter_map(|t| t.as_str().map(str::to_string)).collect(),
            whole: match v.get("whole") {
                None => Vec::new(),
                Some(ids) => serde_json::from_value(ids.clone()).ok()?,
            },
            fresh: v.get("fresh")?.as_bool()?,
            delivered,
            done,
            recover: match v.get("recover") {
                None => None,
                Some(r) => Some(serde_json::from_value(r.clone()).ok()?),
            },
        })
    }

    /// `commit`: the delivery cursor to the target, the wake beside it (`_pair`), the seat's own cursor when the target
    /// is ahead of it. Nothing is written over a delivery cursor that moved since the pass read it.
    fn apply(&self, store: &ChatStore) -> crate::error::Result<()> {
        let (room, seat, session) = (self.room.as_str(), self.seat.as_str(), Some(self.session.as_str()));
        if let Some((dev, ino, floor)) = self.recover {
            let key: Key = (store.chat_dir.clone(), self.seat.clone(), self.session.clone());
            let mut all = scans().lock().unwrap_or_else(|e| e.into_inner());
            let scan = all.entry(key).or_default();
            scan.probe.remove(&slug(room));
            let at = scan.recovered.entry(slug(room)).or_insert((dev, ino, floor));
            *at = if (at.0, at.1) == (dev, ino) { (dev, ino, at.2.max(floor)) } else { (dev, ino, floor) };
            drop(all);
            return self.record_rendered(store);
        }
        let _held = cursor::moving(store, room, seat, session)?;
        let (now, fault) = cursor::checked(store, room, seat, session, false);
        match now {
            Some(now) if fault.is_none() && at_of(&now) == at_of(&self.from) => {}
            _ => {
                drop(_held);
                return self.record_rendered(store);
            }
        }
        let wake = cursor::checked(store, room, seat, session, true).0.unwrap_or_else(|| self.wake.clone());
        let paired = pair(&wake, &self.target, &self.cleared, &self.done, self.fresh);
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
        drop(_held);
        self.record_rendered(store)
    }

    /// The line was said once the spend runs, whether or not the cursor still stands where the pass read it.
    fn record_rendered(&self, store: &ChatStore) -> crate::error::Result<()> {
        if !self.delivered.is_empty() {
            let (room, seat, session) = (self.room.as_str(), self.seat.as_str(), Some(self.session.as_str()));
            delivery::record_deliveries(store, room, seat, session, &self.delivered, "boundary");
        }
        if self.whole.is_empty() {
            return Ok(());
        }
        delivery::record_whole(store, &self.room, &self.seat, &self.whole).map_err(crate::error::ChatError::UnknownStorage)
    }
}

/// `boundary._pair`: the wake cursor beside a delivery target. Hook-first aligns the wake when no hold remains.
fn pair(wake: &Value, target: &Map<String, Value>, cleared: &BTreeSet<String>, extra_done: &BTreeSet<String>, fresh: bool) -> Map<String, Value> {
    let int = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_u64);
    let file = (int(target, "dev"), int(target, "ino"));
    let on_file = |t: &str| cursor::occurrence_parts(t).map(|(d, i, _)| (Some(d), Some(i)) == file);
    let tokens = |k: &str| -> Vec<String> {
        wake.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
    };
    let held: BTreeSet<String> = tokens("held").into_iter().filter(|t| !cleared.contains(t)).collect();
    let mut done: BTreeSet<String> = tokens("done").into_iter().filter(|t| !fresh || on_file(t) != Some(true)).collect();
    done.extend(extra_done.iter().cloned());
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
        Ask { seat: SEAT, session: Some(SESSION), primary, sidechain: false, helper_to: None }
    }

    #[test]
    fn the_pass_matches_the_boundary_contract_expected_output() {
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
            let said = line.as_str().map_or(Value::Null, |l| Value::from(l.replace("Jan 1, 7:04 PM PT @", "@")));
            assert_eq!(said, want["line"], "{name}: the line said");
            assert_eq!(line.as_str().map(|l| l.contains("Jan 1, 7:04 PM PT @2026-01-02T03:04:05Z]")), want["line"].as_str().map(|_| true));
            assert_eq!(off, want["off"].as_u64(), "{name}: the delivery cursor after the pass's moves");
            assert_eq!(st.size(), want["size"].as_u64().unwrap(), "{name}: the planted room matches expected bytes");
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn whole_ids_follow_kept_lines_not_the_broadcast_budget_or_crop() {
        let (root, store) = scratch("whole-budget");
        let settings = store.settings();
        let names = vec![SEAT.to_string()];
        let rows = [
            plant(&store, "ops", "seat-b", "@all [FYI] quiet update", 600),
            plant(&store, "ops", "seat-b", &format!("@seat-a {}", "x".repeat(4096)), 600),
            plant(&store, "ops", "seat-b", "@seat-a whole…", 600),
        ];
        let (rendered, complete) = render_group(&rows, " #ops", SEAT, &names, &settings);
        let (lines, held, delivered) = broadcast_budget(&settings, &rows, rendered, &names, 0, false);
        let whole = kept_whole(&delivered, &complete);
        assert_eq!(held, 1);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains(rows[1]["id"].as_str().unwrap()));
        assert!(lines[1].ends_with("whole…"));
        assert_eq!(delivered, [rows[1]["id"].as_str().unwrap(), rows[2]["id"].as_str().unwrap()]);
        assert_eq!(whole, [rows[2]["id"].as_str().unwrap()]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn whole_move_excludes_crossed_rows_and_legacy_moves_prove_nothing() {
        let (root, store) = scratch("whole-crossed");
        plant(&store, "ops", SEAT, "my own row", 600);
        let row = json!({"ts":"2026-01-02T03:04:05Z", "from":"seat-b", "text":"@seat-a look", "id":"abc123abc123"});
        use std::io::Write;
        writeln!(fs::OpenOptions::new().append(true).open(store.room_path("ops")).unwrap(), "{row}").unwrap();
        let mut pass = pass(&store, &ask("ops"), false);
        assert!(matches!(pass.outcome, Outcome::Said(_)));
        let raw = pass.moves.last_mut().unwrap();
        assert_eq!(Move::from_value(raw).unwrap().whole, ["abc123abc123"]);
        raw.as_object_mut().unwrap().remove("whole");
        assert!(Move::from_value(raw).unwrap().whole.is_empty());
        spend(&store, &pass.moves).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_said_row_counts_whole_even_when_its_cursor_moved_before_the_spend() {
        let (root, store) = scratch("whole-moved");
        let row = plant(&store, "ops", "seat-b", "@seat-a the build is red", 600);
        let first = pass(&store, &ask("ops"), false);
        assert!(matches!(first.outcome, Outcome::Said(_)));
        let st = fs::metadata(store.room_path("ops")).unwrap();
        let end = cursor::state(st.dev(), st.ino(), st.size(), None, None, true, 0, Anchor::Unknown);
        {
            let _held = cursor::moving(&store, "ops", SEAT, Some(SESSION)).unwrap();
            cursor::commit(&store, "ops", SEAT, Some(SESSION), Some(end.clone()), Some(end)).unwrap();
        }
        spend(&store, &first.moves).unwrap();
        let mention = json!({"from":SEAT, "text":"@seat-b understood"});
        assert_eq!(delivery::shown_answers(&store, "ops", mention.as_object().unwrap()).unwrap(), json!([row["id"]]),
                   "the line was said whole; a cursor that moved meanwhile does not unsay it");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restart_snapshot_for_a_tracked_seat_leaves_unrelated_rooms_unpositioned() {
        let (root, store) = scratch("tracked-snapshot");
        fs::write(store.chat_dir.join(".roster.json"), json!({SEAT: {"home_room": "ops", "session": SESSION}}).to_string()).unwrap();
        assert!(delivery::seat_scope(&store, SEAT).tracked);
        // Both logs predate the watch. Unlike `plant`, neither has a cursor.
        for (room, text) in [("alpha", "@other-seat hello"), ("beta", "@seat-a during reload")] {
            let row = json!({"from":"seat-b", "text":text, "ts":"2026-01-02T03:04:05Z", "id":"abcd1234ef56"});
            fs::write(store.room_path(room), format!("{row}\n")).unwrap();
        }
        let duty = crate::ChatDuty::new(&store.chat_dir, &store.global_dir);
        let watch = duty.room_watch();
        assert!(watch.watched(), "{:?}", watch.watch_why());
        let call = || pass_on(&store, Some(duty.wake()), Some(watch), &ask("main"), false, None);
        let next = call();
        assert!(matches!(&next.outcome, Outcome::Said(line) if line.contains("during reload")), "{:?}", next.outcome);
        spend(&store, &next.moves).unwrap();
        assert_eq!(call().outcome, Outcome::Quiet);
        for wake in [false, true] {
            assert!(cursor::checked(&store, "alpha", SEAT, Some(SESSION), wake).0.is_none(), "unrelated cursor minted (wake={wake})");
        }
        drop(duty);
        let _ = fs::remove_dir_all(root);
    }

    /// A restart recovery in a room whose read position stands behind 30 rows written days ago and one fresh mention: the
    /// mention is said at the first boundary beside ONE count line for the older rows, the count is not said again, and no
    /// cursor moves, so an explicit read still lists all 31.
    #[test]
    fn restart_recovery_says_a_fresh_mention_first_and_counts_the_old_backlog_once() {
        restart_backlog(false);
    }

    #[test]
    fn restart_recovery_crosses_truncated_windows_without_moving_the_read_position() {
        restart_backlog(true);
    }

    fn restart_backlog(paged: bool) {
        let (root, store) = scratch("recover-inline");
        if paged {
            fs::create_dir_all(&store.global_dir).unwrap();
            fs::write(store.global_dir.join("settings.json"), br#"{"chat.scan_cap_bytes":4096}"#).unwrap();
        }
        fs::write(store.chat_dir.join(".roster.json"), json!({SEAT: {"home_room": "ops", "session": SESSION}}).to_string()).unwrap();
        let room = "meld-1797094988-converge";
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let line = |i: i64, age_s: i64, text: &str| {
            let ts = fleetd_infra::time::UtcTimestamp::from_unix_parts(now - age_s, 0).unwrap().format_utc_seconds();
            format!("{}\n", json!({"ts": ts, "from": "seat-b", "text": text, "id": format!("{:012x}", 0xe00000 + i)}))
        };
        let mut bytes = String::new();
        let n = if paged { 100 } else { 30 };
        for i in 0..n {
            bytes.push_str(&line(i, 5 * 86_400 - i * 60, &format!("@seat-a old ask {i}")));
        }
        if paged { assert!(bytes.len() > 2 * store.settings().usize("chat.scan_cap_bytes")); }
        bytes.push_str(&line(n, 600, "@seat-a the fresh mention"));
        fs::write(store.room_path(room), &bytes).unwrap();
        // The seat's own read position stands at the room's start; this session holds none (it carries the seat's).
        let st = fs::metadata(store.room_path(room)).unwrap();
        let at = cursor::state(st.dev(), st.ino(), 0, None, None, true, 0, Anchor::Start);
        {
            let _held = cursor::moving(&store, room, SEAT, None).unwrap();
            cursor::commit(&store, room, SEAT, None, Some(at.clone()), Some(at.clone())).unwrap();
            if paged {
                drop(_held);
                let _session = cursor::moving(&store, room, SEAT, Some(SESSION)).unwrap();
                cursor::commit(&store, room, SEAT, Some(SESSION), Some(at.clone()), Some(at)).unwrap();
            }
        }
        let before = |session| (cursor::checked(&store, room, SEAT, session, false).0, cursor::checked(&store, room, SEAT, session, true).0);
        let (seat_was, session_was) = (before(None), before(Some(SESSION)));
        let duty = crate::ChatDuty::new(&store.chat_dir, &store.global_dir);
        let watch = duty.room_watch();
        assert!(watch.watched(), "{:?}", watch.watch_why());
        let call = || pass_on(&store, Some(duty.wake()), Some(watch), &ask("main"), false, None);
        let mut said = Vec::new();
        for _ in 0..40 {
            let mut pass = call();
            if paged && matches!(pass.outcome, Outcome::Said(_)) {
                out().lock().unwrap().remove(&(store.chat_dir.clone(), SEAT.into(), SESSION.into()));
                let retry = call();
                assert_eq!(retry.outcome, pass.outcome);
                pass = retry;
            }
            spend(&store, &pass.moves).unwrap();
            if let Outcome::Said(line) = pass.outcome { said.push(line); }
        }
        if paged {
            assert_eq!(said.len(), 2, "one count then the fresh mention: {said:?}");
            assert!(said[0].contains("+ older rows") && said[1].contains("the fresh mention"), "{said:?}");
            assert_eq!((before(None), before(Some(SESSION))), (seat_was, session_was));
            drop(duty);
            let _ = fs::remove_dir_all(root);
            return;
        }
        let first = said.first().cloned().unwrap_or_default();
        assert!(first.contains("the fresh mention"), "the fresh mention is said at the first boundary: {said:?}");
        assert!(first.contains("30 older rows"), "one count line for the 30 older rows: {first}");
        assert!(!first.contains("old ask"), "no older row is said inline: {first}");
        assert_eq!(said.len(), 1, "the count line and the mention are said once: {said:?}");
        assert_eq!((before(None), before(Some(SESSION))), (seat_was, session_was), "no delivery or wake cursor moved");
        let sc = delivery::seat_scope(&store, SEAT);
        let (rows, whole) = pending_rows(&store, &store.settings(), room, SEAT, SESSION, &sc, None, None);
        assert!(whole);
        assert_eq!(rows.len(), 31, "an explicit read still lists every unread row");
        // plant commits both session positions through the explicit read and appends a mention.
        plant(&store, room, "seat-b", "@seat-a after the read", 600);
        assert_eq!(at_of(&before(Some(SESSION)).0.unwrap()).2, Some(st.size()));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let next = pass_on(&store, Some(duty.wake()), Some(duty.room_watch()), &ask("main"), false, None);
            spend(&store, &next.moves).unwrap();
            tx.send(next.outcome).unwrap();
        });
        let next = rx.recv_timeout(crate::testwait::HANG).expect("clearing the recovery floor stalled");
        assert!(matches!(&next, Outcome::Said(line) if line.contains("after the read")), "{next:?}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn watch_restart_recovers_a_mention_written_in_the_gap_only_once() {
        let (root, store) = scratch("watch-restart");
        fs::write(store.chat_dir.join(".roster.json"), json!({SEAT: {"home_room": "ops", "session": SESSION}}).to_string()).unwrap();
        let room = "meld-123-old";
        plant(&store, room, "seat-b", "@seat-a already spent", 600);
        let pass = pass(&store, &ask("main"), false);
        assert!(matches!(&pass.outcome, Outcome::Said(line) if line.contains("already spent")), "{:?}", pass.outcome);
        spend(&store, &pass.moves).unwrap();
        scans().lock().unwrap().remove(&(store.chat_dir.clone(), SEAT.into(), SESSION.into()));
        // The old front is gone. Neither watch observes this append. Only the cursor survives.
        use std::io::Write;
        let mut log = fs::OpenOptions::new().append(true).open(store.room_path(room)).unwrap();
        writeln!(log, "{}", json!({"from":"seat-b", "text":"@seat-a during reload", "ts":"2026-01-02T03:04:05Z", "id":"abcd1234ef56"})).unwrap();
        drop(log);
        let duty = crate::ChatDuty::new(&store.chat_dir, &store.global_dir);
        let watch = duty.room_watch();
        assert!(watch.watched(), "{:?}", watch.watch_why());
        let call = || pass_on(&store, Some(duty.wake()), Some(watch), &ask("main"), false, None);
        let next = call();
        assert!(matches!(&next.outcome, Outcome::Said(line) if line.contains("during reload") && !line.contains("already spent")), "{:?}", next.outcome);
        spend(&store, &next.moves).unwrap();
        assert_eq!(call().outcome, Outcome::Quiet);
        drop(duty);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn first_watched_pass_keeps_the_invite_written_before_its_first_token() {
        let (root, store) = scratch("first-notified");
        fs::write(store.chat_dir.join(".roster.json"), json!({SEAT: {"home_room": "ops", "session": SESSION}}).to_string()).unwrap();
        let duty = crate::ChatDuty::new(&store.chat_dir, &store.global_dir);
        let watch = duty.room_watch();
        assert!(watch.watched(), "{:?}", watch.watch_why());
        let call = || pass_on(&store, Some(duty.wake()), Some(watch), &ask("main"), false, None);
        plant(&store, "meld-123-other", "seat-b", "@seat-a join here", 600);
        watch.drain();
        duty.wake().notify_room("meld-123-other");
        plant(&store, "ops", "seat-b", "@seat-a home chatter", 600);
        watch.drain();
        for expected in ["home chatter", "join here"] {
            let pass = call();
            assert!(matches!(&pass.outcome, Outcome::Said(line) if line.contains(expected)),
                    "wanted {expected}, got {:?}", pass.outcome);
            spend(&store, &pass.moves).unwrap();
        }
        assert_eq!(call().outcome, Outcome::Quiet);
        // A non-room wake invalidates the incremental token but must not erase retained writes.
        plant(&store, "meld-456-other", "seat-b", "@seat-a second invite", 600);
        watch.drain();
        duty.wake().notify_room("meld-456-other");
        duty.wake().notify();
        let next = call();
        assert!(matches!(&next.outcome, Outcome::Said(line) if line.contains("second invite")), "{:?}", next.outcome);
        spend(&store, &next.moves).unwrap();
        assert_eq!(call().outcome, Outcome::Quiet);
        drop(duty);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn busy_home_cannot_starve_a_notified_room() {
        let (root, store) = scratch("busy-home");
        fs::write(store.chat_dir.join(".roster.json"), json!({SEAT: {"home_room": "ops", "session": SESSION}}).to_string()).unwrap();
        let duty = crate::ChatDuty::new(&store.chat_dir, &store.global_dir);
        let watch = duty.room_watch();
        assert!(watch.watched(), "{:?}", watch.watch_why());
        let call = || pass_on(&store, Some(duty.wake()), Some(watch), &ask("main"), false, None);
        assert_eq!(call().outcome, Outcome::Quiet);
        plant(&store, "meld-123-other", "seat-b", "@seat-a join here", 600);
        duty.wake().notify_room("meld-123-other");
        for expected in ["home chatter", "join here"] {
            plant(&store, "ops", "seat-b", "@seat-a home chatter", 600);
            let answer = call();
            assert!(matches!(&answer.outcome, Outcome::Said(line) if line.contains(expected)),
                    "wanted {expected}, got {:?}", answer.outcome);
            spend(&store, &answer.moves).unwrap();
        }
        let next = call();
        assert!(matches!(&next.outcome, Outcome::Said(line) if line.contains("home chatter")));
        spend(&store, &next.moves).unwrap();
        assert_eq!(call().outcome, Outcome::Quiet);
        drop(duty);
        let _ = fs::remove_dir_all(root);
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
        let mention = json!({"from":SEAT, "text":"@seat-b understood"});
        let answers = || delivery::shown_answers(&store, "ops", mention.as_object().unwrap()).unwrap();
        assert_eq!(answers(), json!([]));
        spend(&store, &first.moves).unwrap();
        assert_eq!(answers(), json!([row["id"]]));
        let moved = cursor::checked(&store, "ops", SEAT, Some(SESSION), false).0.unwrap();
        let size = fs::metadata(store.room_path("ops")).unwrap().size();
        assert_eq!(moved.get("off").and_then(Value::as_u64), Some(size), "spent, the cursor stands past the row said");
        assert_eq!(pass(&store, &ask("ops"), false).outcome, Outcome::Quiet, "a row said is not said again");
        let _ = fs::remove_dir_all(&root);
    }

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

    /// An order the owner sends from the page names nobody in its words: the next tool boundary says it whole.
    #[test]
    fn a_lane_row_that_names_nobody_is_said_at_the_next_boundary() {
        let (root, store) = scratch("order");
        crate::post::dm(&store, SEAT, "owner", "ship the short spout", &Default::default()).unwrap();
        let said = pass(&store, &ask("main"), false).outcome;
        assert!(matches!(&said, Outcome::Said(line) if line.contains("ship the short spout")), "{said:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// A subagent's boundary, a conversation with no chat session, and a resting seat with only non-admitted peer rows
    /// say nothing and move no cursor.
    #[test]
    fn the_boundaries_this_pass_does_not_answer() {
        let (root, store) = scratch("floors");
        plant(&store, "ops", "seat-b", "@seat-a look", 600);
        let side = Ask { sidechain: true, helper_to: None, ..ask("ops") };
        assert_eq!(pass(&store, &side, false).outcome, Outcome::Quiet);
        let none = Ask { session: None, helper_to: None, ..ask("ops") };
        assert_eq!(pass(&store, &none, false).outcome, Outcome::Quiet);
        let resting = pass(&store, &ask("ops"), true);
        assert_eq!(resting.outcome, Outcome::Quiet);
        assert!(resting.moves.is_empty());
        assert_eq!(pass(&store, &ask("ops"), false).seen, seen_path(&store, SEAT));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_helper_to_helper_row_is_said_once_and_not_repeated_at_the_next_call() {
        let (root, store) = scratch("helper_to_once");
        // Two helper-to-helper rows addressed to `to_id`, written into the seat's own DM lane.
        let lane = store.room_path(&crate::store::dm_room(SEAT));
        for (id, text) in [("aaaa00000001", "first ask"), ("bbbb00000002", "second ask")] {
            let row = json!({"ts": "2026-12-26T00:00:00Z", "from": "seat-a/helper/caller1", "helper": "caller1", "helper_to": "to_id", "text": text, "id": id});
            let mut line = serde_json::to_vec(&row).unwrap();
            line.push(b'\n');
            std::io::Write::write_all(&mut fs::OpenOptions::new().create(true).append(true).open(&lane).unwrap(), &line).unwrap();
        }
        let side = || Ask { seat: SEAT, session: Some(SESSION), primary: "ops", sidechain: true, helper_to: Some("to_id") };
        // First call: the newest un-seen row is said once.
        let first = pass(&store, &side(), false);
        let Outcome::Said(line) = &first.outcome else { panic!("the first un-seen row is owed: {:?}", first.outcome) };
        assert!(line.contains("bbbb00000002"), "the newest un-seen row is said: {line}");
        // Second call: NOT the last row again — the next un-seen row is said.
        let second = pass(&store, &side(), false);
        let Outcome::Said(line2) = &second.outcome else { panic!("the second un-seen row is owed: {:?}", second.outcome) };
        assert!(line2.contains("aaaa00000001"), "the older un-seen row is said next: {line2}");
        // Third call: every row is seen, so nothing is said again.
        assert_eq!(pass(&store, &side(), false).outcome, Outcome::Quiet, "a seen row is not said again");
        // The seen mark holds both rows.
        let seen = fs::read_to_string(helper_to_seen_path(&store, SEAT, "to_id")).unwrap();
        assert!(seen.contains("aaaa00000001") && seen.contains("bbbb00000002"), "both rows are marked seen: {seen}");
        let offer = |line| helper_line(&store, SEAT, "to_id", "k", line).unwrap();
        assert!(!offer(Some("not landed: x")) && helper_line_waits(&store, SEAT, "to_id") && !helper_line_waits(&store, SEAT, "other"));
        assert_eq!(pass(&store, &side(), false).outcome, Outcome::Said("not landed: x".into()));
        assert!(!helper_line_waits(&store, SEAT, "to_id") && offer(None), "heard");
        // A newer answer to the same question takes the place of the words that still wait.
        assert!(!offer(Some("not landed: x")) && !offer(Some("landed")));
        assert_eq!(pass(&store, &side(), false).outcome, Outcome::Said("landed".into()));
        assert!(offer(None), "heard");
        assert!(!offer(Some("late")) && !offer(None) && !helper_line_waits(&store, SEAT, "to_id"), "taken back unheard");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_helper_row_addressed_by_its_short_form_reaches_that_helper_alone() {
        let to = "agent-runner-of-the-long-night";
        let short = helper_short_id(SEAT, to);
        assert_eq!(short, "agent-runner", "the label a read prints is the first 12 characters: {short}");
        let lane_row = |store: &ChatStore, id: &str, helper_to: &str, helper: &str| {
            let lane = store.room_path(&crate::store::dm_room(SEAT));
            let body = json!({"ts": "2026-12-27T00:00:00Z", "from": "seat-a", "helper": helper, "helper_to": helper_to, "text": "come look", "id": id});
            let mut line = serde_json::to_vec(&body).unwrap();
            line.push(b'\n');
            std::io::Write::write_all(&mut fs::OpenOptions::new().create(true).append(true).open(&lane).unwrap(), &line).unwrap();
        };
        let (root, store) = scratch("helper_to_short");
        lane_row(&store, "cccc00000003", &short, "caller");
        let side = || Ask { seat: SEAT, session: Some(SESSION), primary: "ops", sidechain: true, helper_to: Some(to) };
        // The read the rule answers a helper's call from says a line waits, and says it before the pass marks it.
        assert!(helper_line_waits(&store, SEAT, to), "a short-form row waits for its helper");
        let Outcome::Said(line) = &pass(&store, &side(), false).outcome else {
            panic!("the short-form address must reach this helper: {:?}", pass(&store, &side(), false).outcome)
        };
        assert!(line.contains("cccc00000003"), "the row addressed by the short form is said: {line}");
        assert_eq!(pass(&store, &side(), false).outcome, Outcome::Quiet, "and only once");
        let _ = fs::remove_dir_all(&root);

        // The same address in a lane that also names a helper of the seat whose short form is the same: the stamp fits
        // two helpers, so it is no helper's alone and is said to neither.
        let (twin_root, twin_store) = scratch("helper_to_short_twin");
        let twin = "agent-runner-of-the-dawn";
        assert_eq!(helper_short_id(SEAT, twin), short, "the twin helper prints the same label");
        lane_row(&twin_store, "dddd00000004", &short, twin);
        assert_eq!(pass(&twin_store, &side(), false).outcome, Outcome::Quiet, "a stamp that fits two helpers is said to neither");
        assert!(!helper_line_waits(&twin_store, SEAT, to), "and the rule waits for nobody on it");
        let _ = fs::remove_dir_all(&twin_root);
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
                let mut team = row(1.0);
                team.extend([("from".into(), json!("bones")), ("text".into(), json!("[FYI] [TEAM] owner made bert the lead in kettles."))]);
                assert_eq!(hold_until(&settings, &[row(1.0), team], &names, now), None, "a changed team is heard at the next step");
            }
            assert_eq!(hold_until(&settings, &[row(window + 1.0)], &names, now), None);
        }
        assert_eq!(hold_until(&settings, &[], &names, now), None);
        let mut landed = row(1.0);
        landed.extend([("from".into(), json!("auto-land")), ("text".into(), json!(format!("@{SEAT} FYI, nothing to do: landed: lane/a as 0123456789ab, its tests run behind it")))]);
        assert!(!crate::needs_act::needs_act(&settings, &landed, &names) && deliverable::hold_row(&settings, &landed, "shop-room", &names), "it starts no idle seat by itself");
        assert_eq!(hold_until(&settings, &[landed], &names, now), None, "a landing is heard beside the author's next call");
        let _ = fs::remove_dir_all(&root);
    }

    /// The two tests that fill `OUT` by hand, past its cap, run one after the other.
    static OUT_ALONE: Mutex<()> = Mutex::new(());

    /// Expired `(chat_dir, seat, session)` entries in `OUT` must be swept when other sessions claim/hold,
    /// without dropping still-live holds.
    #[test]
    fn out_sweeps_expired_sessions_when_other_sessions_pass() {
        let _alone = OUT_ALONE.lock().unwrap_or_else(|e| e.into_inner());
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

        let _alone = OUT_ALONE.lock().unwrap_or_else(|e| e.into_inner());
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

    #[test]
    fn standing_room_discovery_matches_long_seat_names_above_14_chars() {
        let room = deliverable::room_for("seat-codex", "lead-claude-next");
        assert_eq!(room, "meld-0-standing-lead-claude-next-seat-codex");
        let (root, mut store) = scratch("long-standing");
        store.boundary_rotate_rooms = 0;
        fs::create_dir_all(&store.global_dir).unwrap();
        fs::write(store.global_dir.join("settings.json"), r#"{"chat.wake_coalesce_s":0}"#).unwrap();
        fs::write(store.chat_dir.join(".roster.json"), r#"{"lead-claude-next":{},"seat-codex":{}}"#).unwrap();
        let path = store.room_path(&room);
        let row = json!({
            "id": "65bf52d668d5", "ts": crate::store::now_ts(), "from": "seat-codex", "meld_marker": "YIELD",
            "text": "@lead-claude-next [STANDING] Self-check: aligned on task/25311. Can I take first response on waits? [YIELD]",
            "addressees": [{"canonical": "lead-claude-next", "raw": "lead-claude-next", "membership": "JOINED"}],
        });
        fs::write(&path, format!("{row}\n")).unwrap();
        let st = fs::metadata(&path).unwrap();
        let at = cursor::state(st.dev(), st.ino(), 0, None, None, true, 0, Anchor::Unknown);
        {
            let _held = cursor::moving(&store, &room, "lead-claude-next", Some("sess-15327")).unwrap();
            cursor::commit(&store, &room, "lead-claude-next", Some("sess-15327"), Some(at.clone()), Some(at)).unwrap();
        }
        let got = pass(&store, &Ask { seat: "lead-claude-next", session: Some("sess-15327"), primary: "team-room", sidechain: false, helper_to: None }, false);
        let _ = fs::remove_dir_all(&root);
        assert!(matches!(&got.outcome, Outcome::Said(s) if s.contains("Can I take first response")), "got: {:?}", got.outcome);
    }
}
