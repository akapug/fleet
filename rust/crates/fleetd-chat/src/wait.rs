//! Delivery/wake cursors (`chat.caught_up`, `chat.delivered`) and the live `WakePlane`
//! (`chat.wait`, `chat.rung`, `chat.wait_down`, `chat.wait_carry`).

use crate::duty::map_err;
use crate::error::{ChatError, Result};
use crate::nativejoin::{session_busy, WaitFence};
use crate::roster::aliases_for;
use crate::store::{agent_lane, slug, ChatStore, DM_PREFIX};
use crate::types::ChatRow;
use fleetd_infra::time::{instant_now, park_for};
use fleetd_infra::{crypto, duty::Refusal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod hand;

/// Maximum entries retained in `WakeState::scan_progress` across all seats/sessions/rooms.
/// Past it the seat longest unused goes, one with no wait parked first.
const MAX_SCAN_PROGRESS: usize = 16_384;

const MAX_REAP_MARKS: usize = 1024;

/// Maximum entries retained in each per-seat map on `WakeState` (`armed`/`armed_at`, `retired_gen`, `carried`).
/// Active parked waiters are never evicted; past the cap the oldest idle entry is dropped first.
const MAX_WAKE_SEAT_MAP: usize = 4096;

/// Idle TTL (24h) for inactive per-seat marks (`armed`/`armed_at`, `retired_gen`, `carried`): long enough that
/// same-day `waiter_epoch` (`fresh_evidence`, fleet/675) and carry/retire checks always see active seats while
/// dead/ephemeral seats are reaped during mutations and non-blocking census.
const WAKE_SEAT_IDLE_TTL_S: f64 = 24.0 * 3600.0;
/// The places the front's wait pool needs for each agent heard from (the front never holds fewer than its own floor).
const PLACES_PER_AGENT: usize = 4;
/// An agent is heard from while a wait of it asked within this long: a wait returns each hold, under a minute.
const AGENT_HEARD_S: f64 = 600.0;

/// One `fleet chat wait` command: the seat, the session it named, `--follow`, the room it named, `--ambient`.
pub(crate) type WaitCommand = (String, Option<String>, bool, Option<String>, bool);

pub const MAX_COUNT_BYTES: usize = 65536;
const CAUGHT_UP_COUNT_BYTES: usize = 16_777_216;
const WAKE_MIN_RECHECK_S: f64 = 0.05;
/// How long a printed ring holds back the wait standing behind it while its `chat.rung` has not landed.
const RING_UNCONFIRMED: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaughtUpReport {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub rc: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveredReport {
    pub room: String,
    pub seat: String,
    pub delivered: usize,
    pub notes: Vec<String>,
}

/// A mark written on another file (a state folder copied to another machine keeps the bytes and changes device and inode)
/// is counted from the end of the row it stands after, as `delivery::window` finds it. The last answer is true when that
/// row is no longer here: the count then starts at the room's oldest row.
pub fn passed(
    store: &ChatStore,
    room: &str,
    cur: Option<&Map<String, Value>>,
    end: &Map<String, Value>,
    seat: &str,
    sc: &crate::deliverable::Scope,
) -> (BTreeMap<String, usize>, usize, bool, bool) {
    let mut by: BTreeMap<String, usize> = BTreeMap::new();
    let mut addressed = 0usize;
    let mut lost = false;
    let Some(cur) = cur else { return (by, addressed, false, lost) };
    let path = store.room_path(room);
    let start = if cur.get("dev") == end.get("dev") && cur.get("ino") == end.get("ino") {
        int_off(cur)
    } else {
        let Ok(body) = fleetd_infra::fs::read_regular(&path) else { return (by, addressed, false, lost) };
        let cur = Value::Object(cur.clone());
        let (known, key) = crate::cursor::cursor_row(&cur);
        let text = |k: &str| cur.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        match text("skip").or(if known { key.clone() } else { text("rid") }) {
            Some(row) => match crate::rotate::said_rows(&body).iter().find(|r| r.key == row) {
                Some(said) => said.end,
                None => {
                    lost = true;
                    0
                }
            },
            None => {
                lost = !(known && key.is_none()) && cur.get("off").and_then(Value::as_u64) != Some(0);
                0
            }
        }
    };
    let stop = int_off(end);
    if stop <= start {
        return (by, addressed, true, lost);
    }
    let settings = store.settings().snapshot();
    let cap = CAUGHT_UP_COUNT_BYTES.min(MAX_COUNT_BYTES);
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    let mut fh = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
        Ok(f) => f,
        Err(_) => return (by, addressed, false, lost),
    };
    if !fh.metadata().is_ok_and(|m| m.is_file()) {
        return (by, addressed, false, lost);
    }
    use std::io::{Read, Seek};
    if fh.seek(std::io::SeekFrom::Start(start)).is_err() {
        return (by, addressed, false, lost);
    }
    let want = (stop - start).min(cap as u64) as usize;
    let mut data = Vec::with_capacity(want);
    if fh.take(want as u64).read_to_end(&mut data).is_err() {
        return (by, addressed, false, lost);
    }
    let complete = (stop - start) <= cap as u64;
    let pieces: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    let upto = if complete {
        pieces.len()
    } else {
        pieces.len().saturating_sub(1)
    };
    for chunk in &pieces[..upto] {
        if chunk.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<Value>(chunk) else {
            continue;
        };
        let Value::Object(row) = row else { continue };
        if crate::render::truthy(row.get("ack")) {
            continue;
        }
        let who = crate::render::py_str(row.get("from").unwrap_or(&Value::Null));
        let who = if who.is_empty() { "?".to_string() } else { who };
        *by.entry(who).or_default() += 1;
        if crate::deliverable::deliverable(&settings, &row, seat, room, sc, false, true) {
            addressed += 1;
        }
    }
    (by, addressed, complete, lost)
}

fn int_off(row: &Map<String, Value>) -> u64 {
    row.get("off").and_then(Value::as_u64).unwrap_or(0)
}

pub fn caught_up(
    store: &ChatStore,
    seat: &str,
    session: Option<&str>,
    room: Option<&str>,
) -> Result<CaughtUpReport> {
    let seat = seat.trim();
    if seat.is_empty() {
        return Err(ChatError::InvalidInput("seat cannot be empty".into()));
    }
    let sc = crate::delivery::seat_scope(store, seat);
    let primary = sc.home.clone().unwrap_or_else(|| "main".to_string());
    let rooms: Vec<String> = match room {
        Some(r) => vec![r.to_string()],
        None => crate::wake::scan_rooms(store, &primary, seat, sc.home.as_deref(), None),
    };
    let canonical_sid: Option<String> = {
        let rows = crate::roster::load_roster_shared(store);
        crate::roster::seat_row(seat, &rows)
            .and_then(|r| r.get("session").and_then(Value::as_str))
            .filter(|s| !s.is_empty() && Some(*s) != session)
            .map(str::to_string)
    };
    let mut total: BTreeMap<String, usize> = BTreeMap::new();
    let mut addressed = 0usize;
    let mut short: Vec<String> = Vec::new();
    let mut nomark: Vec<String> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let settings = store.settings();
    let later = crate::look::ForLater::of(store, &settings, seat).filter(|later| !later.moves());
    let mut waits: Vec<String> = Vec::new();
    for r in &rooms {
        let outcome: std::result::Result<(), String> = (|| {
            use std::os::unix::fs::MetadataExt;
            let Ok(st) = fs::metadata(store.room_path(r)) else { return Ok(()); };
            let (dev, ino, size) = (st.dev(), st.ino(), st.size());
            let at_end = |c: Option<Value>| -> bool {
                c.and_then(|v| v.as_object().cloned()).is_some_and(|m| {
                    m.get("dev").and_then(Value::as_u64) == Some(dev)
                        && m.get("ino").and_then(Value::as_u64) == Some(ino)
                        && m.get("off").and_then(Value::as_u64) == Some(size)
                })
            };
            let cur = crate::cursor::checked(store, r, seat, session, false).0;
            let seat_cur = session.and_then(|_| crate::cursor::checked(store, r, seat, None, false).0);
            let can_cur = canonical_sid.as_deref().and_then(|s| crate::cursor::checked(store, r, seat, Some(s), false).0);
            if at_end(cur) && (session.is_none() || at_end(seat_cur)) && (canonical_sid.is_none() || at_end(can_cur)) {
                return Ok(());
            }
            let _held = crate::cursor::moving(store, r, seat, session).map_err(|e| e.to_string())?;
            let end = crate::wake::baseline(store, r, false, None).map_err(|e| e.to_string())?;
            if end.get("dev").is_none_or(Value::is_null) { return Ok(()); }
            let cur = crate::cursor::checked(store, r, seat, session, false).0.and_then(|v| v.as_object().cloned());
            if later.as_ref().is_some_and(|later| crate::rows::read_checked_render(store, r).rows.iter().any(|row| later.keeps(row))) {
                waits.push(r.clone());
                return Ok(());
            }
            let (by, mine, whole, lost) = passed(store, r, cur.as_ref(), &end, seat, &sc);
            let commit_one = |sess: Option<&str>| {
                crate::cursor::commit(store, r, seat, sess, Some(end.clone()), Some(end.clone())).map_err(|e| e.to_string())
            };
            commit_one(session)?;
            if session.is_some() { commit_one(None)?; }
            if let Some(sid) = canonical_sid.as_deref() { commit_one(Some(sid))?; }
            for (who, n) in by { *total.entry(who).or_default() += n; }
            addressed += mine;
            if cur.is_none() {
                nomark.push(r.clone());
            } else if !whole {
                short.push(r.clone());
            }
            if lost { gone.push(r.clone()); }
            Ok(())
        })();
        if let Err(e) = outcome { failed.push(format!("{r} ({e})")); }
    }
    let count: usize = total.values().sum();
    let mut ranked: Vec<(String, usize)> = total.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let senders = ranked.iter().map(|(who, n)| format!("{who} {n}")).collect::<Vec<_>>().join(", ");
    let room_count = rooms.len().saturating_sub(failed.len() + waits.len());
    let plural = |n: usize, one: &str| if n == 1 { one.to_string() } else { format!("{one}s") };
    let tail = if senders.is_empty() { String::new() } else { format!(": {senders}") };
    let mut lines = vec![format!(
        "[fleet chat] caught up {seat} in {room_count} {}: passed over {}{count} {} ({addressed} addressed to you){tail}",
        plural(room_count, "room"),
        if short.is_empty() { "" } else { "at least " },
        plural(count, "row"),
    )];
    if !short.is_empty() {
        lines.push(format!(
            "[fleet chat] counted only the first {CAUGHT_UP_COUNT_BYTES} bytes past your old position in: {}",
            short.join(", ")
        ));
    }
    if !nomark.is_empty() {
        lines.push(format!(
            "[fleet chat] no earlier position in: {}; the rows there were passed over uncounted",
            nomark.join(", ")
        ));
    }
    if !gone.is_empty() {
        lines.push(format!(
            "[fleet chat] the row your mark stood after is gone, so the count starts at the oldest row and may hold rows you read, in: {}",
            gone.join(", ")
        ));
    }
    if !waits.is_empty() {
        lines.push(format!("[fleet chat] not passed over, for a question from outside waits there and comes in a turn of its own: {}", waits.join(", ")));
    }
    if !failed.is_empty() {
        lines.push(format!("[fleet chat] these rooms did not move and stay where they stood: {}", failed.join("; ")));
    }
    Ok(CaughtUpReport { lines, notes: Vec::new(), rc: i64::from(!failed.is_empty()) })
}

/// `chat.delivered`: the second half of a seat's read.
pub fn delivered(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    got: &Map<String, Value>,
    cut: Option<&str>,
    whole_ids: &[String],
) -> Result<DeliveredReport> {
    let seat = seat.trim();
    if seat.is_empty() {
        return Err(ChatError::InvalidInput("seat cannot be empty".into()));
    }
    let resolved = store.resolve_dm_target(room)?;
    let notes = crate::delivery::delivered(store, &resolved, seat, session, got, cut, whole_ids);
    let delivered = got
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    Ok(DeliveredReport {
        room: resolved,
        seat: seat.to_string(),
        delivered,
        notes,
    })
}

/// Request parameters for `WakePlane::wait`.
#[derive(Debug, Clone)]
pub struct WaitRequest {
    pub seat: String,
    pub session: Option<String>,
    pub primary: String,
    pub ambient: bool,
    pub follow: bool,
    pub kind: Option<String>,
    pub token: Option<String>,
    pub release: Option<String>,
    pub hold_ms: u64,
    pub pid: Option<u64>,
    pub start: Option<u64>,
    /// The unrung rings the plane holds (`WAIT_RINGS_MAX`): past it the oldest is evicted, and a
    /// `chat.rung` naming it is told so.
    pub rings_max: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitOutcome {
    pub ring: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    pub token: String,
    pub instance_id: String,
    pub superseded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<String>,
    pub timed_out: bool,
    pub rooms: Vec<String>,
    pub rows: Vec<ChatRow>,
    /// Why the wait fell back rather than refusing (an unreadable home checkout), when it did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl WaitOutcome {
    fn empty(token: String, instance_id: String, superseded: bool, moved: Option<String>, timed_out: bool) -> Self {
        Self { ring: None, line: None, digest: None, token, instance_id, superseded, moved, timed_out, rooms: Vec::new(), rows: Vec::new(), notes: Vec::new() }
    }
}

/// Exact file position of the last offered row in one room so `chat.rung` advances ONLY to what was offered.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OfferedPos {
    dev: u64,
    ino: u64,
    off: u64,
    ct: Option<i64>,
    rid: Option<String>,
    anchor: Option<String>,
    skip: Option<String>,
}

fn is_addressed_to_row(
    settings: &crate::settings::Settings,
    room: &str,
    row: &Map<String, Value>,
    my_names: &BTreeSet<String>,
) -> bool {
    let from = row.get("from").and_then(Value::as_str).unwrap_or("");
    if let Some(owner) = agent_lane(room).strip_prefix(DM_PREFIX) {
        if my_names.iter().any(|m| slug(m) == owner || crate::store::seat_key(m) == owner)
            && (!my_names.iter().any(|m| m.eq_ignore_ascii_case(from))
                || crate::deliverable::is_helper_dm(row))
        {
            return true;
        }
    }
    if row.get("to").and_then(Value::as_array).is_some_and(|rs| {
        rs.iter().filter_map(Value::as_str).any(|r| my_names.iter().any(|m| m.eq_ignore_ascii_case(r)))
    }) || row.get("rfrom").and_then(Value::as_str).is_some_and(|rf| my_names.iter().any(|m| m.eq_ignore_ascii_case(rf))) {
        return true;
    }
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    let name_vec: Vec<String> = my_names.iter().cloned().collect();
    // A pair's standing room is a conversation (chat.pair_room_addressed): the partner's row is addressed to this seat, @ or
    // not, as deliverable::deliverable reads it for the boundary; without it a --room wait stayed quiet on a meld turn.
    if crate::address::mentions_any(text, &name_vec) || crate::deliverable::pair_row(settings, row, room, &name_vec) {
        return true;
    }
    let owner = crate::needs_act::owner_message(row, settings);
    crate::address::broadcast(text, settings.flag("wake.broadcast_lead_only"), owner)
}

#[derive(Debug, Clone)]
struct ParkedWaiter {
    seat_lower: String,
    session: Option<String>,
    kind: Option<String>,
    room: String,
    ambient: bool,
    pid: Option<u64>,
    start: Option<u64>,
    retired: bool,
    carry_release: Option<String>,
    /// False while it stands behind another wait of the same session and command (`WakeState::taken`).
    front: bool,
    /// Fleet's own hook holds it ([`crate::look::Bundle::hook`]).
    hook: bool,
}

struct StaleCandidate {
    wid: u64,
    kind: Option<String>,
    room: String,
    ambient: bool,
    pid: u64,
    start: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingRing {
    seat_lower: String,
    session: Option<String>,
    // The older front advances `positions` even if it cannot find the offer. It must
    // decline a ring whose offer can be a draft, and scan again instead. Read both.
    #[serde(rename = "after_bell", alias = "positions")]
    positions: BTreeMap<String, OfferedPos>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    partial: bool,
    /// Bodies actually shown, independent of cursor positions (rest can hold a sibling in the same room).
    #[serde(default)]
    whole: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    seq: u64,
    /// When it was offered; None for one read back from disk.
    #[serde(skip)]
    at: Option<Instant>,
    bell: Option<String>,
    /// `(room, row_id)` pairs offered on this ring, logged to the delivery trace when `chat.rung` confirms it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    delivered: Vec<(String, String)>,
    /// Of a watch that follows: a helper's arm of one is refused (rules/sidechain_beacon.ts), so its confirmation is the seat's.
    #[serde(default)]
    follow: bool,
    /// Of the wait fleet's hook holds ([`crate::look::Bundle::hook`]).
    #[serde(default)]
    hook: bool,
}

#[derive(Debug)]
struct NextEvents {
    token: String,
    process: (Option<u64>, Option<u64>),
    after: Instant,
    offers: std::collections::VecDeque<(String, PendingRing)>,
}

/// One unrung ring per event. `chat.rung` of an event records its rows and moves a room's wake cursor only once that room has
/// no row left to print. An early room commit keeps its rows but only the last event spends the bell.
fn ring_offers(seat_lower: &str, session: Option<String>, events: Vec<Event>, room_rows: &[(String, Map<String, Value>)],
               mut positions: BTreeMap<String, OfferedPos>, bell: Option<String>)
               -> std::collections::VecDeque<(String, PendingRing)> {
    let mut left: BTreeMap<&str, usize> = BTreeMap::new();
    for (room, _) in room_rows { *left.entry(room.as_str()).or_default() += 1; }
    let n = events.len();
    events.into_iter().enumerate().map(|(k, event)| {
        let delivered = event.done.iter().map(|&i| {
            let (room, row) = &room_rows[i];
            if let Some(n) = left.get_mut(room.as_str()) { *n -= 1; }
            let rid = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
                .unwrap_or_else(|| crate::delivery::row_key(row));
            (room.clone(), rid)
        }).collect();
        let last = k + 1 == n;
        let (now, later): (BTreeMap<_, _>, _) = std::mem::take(&mut positions).into_iter()
            .partition(|(room, _)| last || left.get(room.as_str()) == Some(&0));
        positions = later;
        let partial = !last && !now.is_empty();
        let ring = PendingRing { seat_lower: seat_lower.to_string(), session: session.clone(), positions: now, partial, whole: event.whole,
            seq: 0, at: Some(instant_now()), bell: if last || partial { bell.clone() } else { None }, delivered, follow: false, hook: false };
        (event.line, ring)
    }).collect()
}

#[derive(Debug, Clone)]
struct ScanProgress {
    dev: u64,
    ino: u64,
    off: u64,
    ct: Option<i64>,
    rid: Option<String>,
    skip: Option<String>,
}

type HeldKey = (String, Option<String>, bool);
type ReapKey = (String, Option<String>, u64);

#[derive(Debug, Clone)]
struct CarriedEntry {
    release: String,
    seq: u64,
    at: f64,
}

#[derive(Debug, Default)]
struct WakeState {
    closing: bool,
    generation: u64,
    arm_seq: u64,
    carry_seq: u64,
    armed: BTreeMap<(String, Option<String>), u64>,
    /// The newest waiting process armed for each command, by `(start time, pid)`: an older one returns between two holds,
    /// when it is in no other table, and is told here.
    newest: BTreeMap<WaitCommand, (u64, u64)>,
    /// When (Unix seconds) a wait of each seat last asked for a place.
    heard: BTreeMap<String, f64>,
    armed_at: BTreeMap<(String, Option<String>), f64>,
    /// `(retired_generation, stamped_epoch_s)` per seat.
    retired_gen: BTreeMap<String, (u64, f64)>,
    carried: BTreeMap<String, CarriedEntry>,
    waiters: BTreeMap<u64, ParkedWaiter>,
    /// The line of Fleet's own on its way to each seat through the wait of its hook ([`hand`]).
    hands: BTreeMap<String, hand::Hand>,
    /// When each such wait last left the plane answered or spoke of a ring.
    hooked: BTreeMap<String, Instant>,
    reaped: BTreeMap<ReapKey, Option<u64>>,
    reaped_order: std::collections::VecDeque<ReapKey>,
    rings: BTreeMap<String, PendingRing>,
    /// The events of a follower's ring still to print, by (seat, session): in memory only, for nothing of theirs has moved.
    next_events: BTreeMap<(String, Option<String>), NextEvents>,
    ring_seq: u64,
    evicted: std::collections::VecDeque<(String, String)>,
    rings_max: usize,
    written: std::collections::VecDeque<(u64, String)>,
    forgot: u64,
    /// [`forgot`](Self::forgot) for one seat alone: its own act (an ack, a join, a catch-up) moved what it is owed in any room.
    seat_forgot: BTreeMap<String, u64>,
    seat_boundary_forgot: BTreeMap<String, u64>,
    /// How many room writes `written` keeps (chat.wake_answer_rooms); a wait whose token is older reads "any room may have
    /// moved". The plane starts at the shipped value and takes the setting's at each wait.
    answer_rooms: usize,
    /// How far each seat's waits have looked in each room, and the count it was last used at. A pass shares its seat's
    /// map.
    scan_progress: BTreeMap<HeldKey, (u64, Arc<BTreeMap<String, ScanProgress>>)>,
    scan_progress_seq: u64,
    held_rooms: BTreeMap<HeldKey, BTreeSet<String>>,
    // Keep the offered room/row pairs after chat.rung removes the pending ring. A different
    // post inside grace cannot borrow this one's wake. No message bodies are kept here.
    rang: BTreeMap<String, (f64, Vec<(String, String)>)>,
    /// The rooms each seat's last scans could not read past (`UnreadScan::blind`): a parked wait of that seat is no wake path for rows there, and the beacon census reads it so.
    blind: BTreeMap<String, BTreeSet<String>>,
    idle_seq: BTreeMap<String, u64>,
    /// Active parked `wait_idle` waiters per lowercase seat (test synchronization & observability).
    idle_waiters: BTreeMap<String, usize>,
}

fn parse_token_gen(instance: &str, token: Option<&str>) -> Option<(u64, bool)> {
    let mut parts = token?.split(':');
    let inst = parts.next()?;
    let gen = parts.next()?.parse::<u64>().ok()?;
    let partial = match parts.next() { None => false, Some("more") if parts.next().is_none() => true, _ => return None };
    (inst == instance).then_some((gen, partial))
}

impl WakeState {
    fn is_current(&self, seat_lower: &str, kind: &Option<String>, mark: u64) -> bool {
        self.armed.get(&(seat_lower.to_string(), kind.clone())).is_some_and(|&cur| cur == mark)
    }
    fn is_retired(&self, waiter_id: u64) -> bool {
        self.waiters.get(&waiter_id).is_some_and(|w| w.retired)
    }
    fn mark_reaped(&mut self, seat_lower: String, kind: Option<String>, pid: u64, start: Option<u64>) {
        let key = (seat_lower, kind, pid);
        if self.reaped.insert(key.clone(), start).is_none() {
            self.reaped_order.push_back(key);
        }
        while self.reaped.len() > MAX_REAP_MARKS {
            let Some(oldest) = self.reaped_order.pop_front() else { break };
            self.reaped.remove(&oldest);
        }
    }
    fn clear_stale_reap_mark(&mut self, seat_lower: &str, kind: &Option<String>, pid: Option<u64>, start: Option<u64>) {
        let (Some(pid), Some(start)) = (pid, start) else { return };
        let key = (seat_lower.to_string(), kind.clone(), pid);
        if self.reaped.get(&key).is_some_and(|marked| marked.is_some_and(|m| m != start)) {
            self.reaped.remove(&key);
            self.reaped_order.retain(|k| k != &key);
        }
    }
    fn is_reaped(&self, seat_lower: &str, kind: &Option<String>, pid: Option<u64>, start: Option<u64>) -> bool {
        let Some(pid) = pid else { return false };
        let key = (seat_lower.to_string(), kind.clone(), pid);
        let Some(&marked) = self.reaped.get(&key) else { return false };
        start.is_none() || marked.is_none() || marked == start
    }
    /// One front reader per session and audience. A follower can still replace a follower, but it and a one-shot
    /// would both print the same post. Only a reader that stood behind waits for `chat.rung`: a fresh retry after
    /// a lost answer must still get the row, and a dead client cannot hold the queue past `RING_UNCONFIRMED`.
    fn taken(&self, me: u64, seat_lower: &str, req: &WaitRequest, stood: bool) -> bool {
        if self.waiters.iter().any(|(&id, w)| {
            id != me && w.front && !w.retired && w.seat_lower == seat_lower && w.session == req.session
                && w.room == req.primary && w.ambient == req.ambient && (!req.follow || w.kind != req.kind)
        }) { return true; }
        if !stood { return false; }
        // Between events the previous ring is confirmed but the room cursor still awaits the last event.
        let continuing = !req.follow && self.next_events.get(&(seat_lower.to_string(), req.session.clone()))
            .is_some_and(|next| next.after.elapsed() < RING_UNCONFIRMED);
        continuing || self.rings.values().any(|r| {
            r.seat_lower == seat_lower && r.session == req.session && r.at.is_some_and(|t| t.elapsed() < RING_UNCONFIRMED)
        })
    }
    fn retired_before(&self, instance: &str, seat_lower: &str, token: Option<&str>) -> bool {
        let Some(&(ret_gen, _)) = self.retired_gen.get(seat_lower) else { return false };
        parse_token_gen(instance, token).is_some_and(|(tok_gen, _)| tok_gen < ret_gen)
    }
    fn moved_to(&self, seat_lower: &str, release: Option<&str>, waiter_id: u64) -> Option<String> {
        if let Some(rel) = self.waiters.get(&waiter_id).and_then(|w| w.carry_release.as_ref()) {
            if release != Some(rel.as_str()) { return Some(rel.clone()); }
        }
        let target = &self.carried.get(seat_lower)?.release;
        (release? != target.as_str()).then(|| target.clone())
    }
    fn has_active_waiter(&self, seat_lower: &str, kind: Option<&Option<String>>) -> bool {
        self.waiters.values().any(|w| {
            !w.retired
                && w.seat_lower == seat_lower
                && kind.is_none_or(|k| &w.kind == k)
        })
    }
    fn record_arm(&mut self, seat_lower: String, kind: Option<String>, mark: u64, now_s: f64) {
        let key = (seat_lower, kind);
        // A queued reader is visible to the census but cannot supersede the reader already at the front.
        self.armed.entry(key.clone()).or_insert(mark);
        self.armed_at.insert(key, now_s);
        self.prune_seats(now_s);
    }
    fn record_retired(&mut self, seat_lower: String, gen: u64, now_s: f64) {
        self.retired_gen.insert(seat_lower, (gen, now_s));
        self.prune_seats(now_s);
    }
    fn record_carried(&mut self, seat_lower: String, release: String, now_s: f64) {
        self.carry_seq = self.carry_seq.saturating_add(1);
        let seq = self.carry_seq;
        self.carried.insert(seat_lower, CarriedEntry { release, seq, at: now_s });
        self.prune_seats(now_s);
    }
    fn prune_seats(&mut self, now_s: f64) {
        self.prune_seats_with_limits(now_s, MAX_WAKE_SEAT_MAP, WAKE_SEAT_IDLE_TTL_S);
    }
    fn prune_seats_with_limits(&mut self, now_s: f64, cap: usize, idle_ttl_s: f64) {
        let cutoff = now_s - idle_ttl_s;
        let expired_arms: Vec<(String, Option<String>)> = self
            .armed_at
            .iter()
            .filter(|((s, k), &at)| at > 0.0 && at < cutoff && !self.has_active_waiter(s, Some(k)))
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired_arms {
            self.armed.remove(&k);
            self.armed_at.remove(&k);
        }
        while self.armed.len() > cap {
            let victim = self
                .armed
                .iter()
                .filter(|((s, k), _)| !self.has_active_waiter(s, Some(k)))
                .min_by_key(|(_, &mark)| mark)
                .map(|(k, _)| k.clone());
            let Some(k) = victim else { break };
            self.armed.remove(&k);
            self.armed_at.remove(&k);
        }
        self.retired_gen.retain(|_, &mut (_, at)| !(at > 0.0 && at < cutoff));
        while self.retired_gen.len() > cap {
            let Some(victim) = self
                .retired_gen
                .iter()
                .min_by_key(|(_, &(gen, _))| gen)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.retired_gen.remove(&victim);
        }
        let expired_carried: Vec<String> = self
            .carried
            .iter()
            .filter(|(s, e)| e.at > 0.0 && e.at < cutoff && !self.has_active_waiter(s, None))
            .map(|(s, _)| s.clone())
            .collect();
        for s in expired_carried {
            self.carried.remove(&s);
        }
        while self.carried.len() > cap {
            let victim = self
                .carried
                .iter()
                .filter(|(s, _)| !self.has_active_waiter(s, None))
                .min_by_key(|(_, e)| e.seq)
                .map(|(s, _)| s.clone());
            let Some(s) = victim else { break };
            self.carried.remove(&s);
        }
    }
    fn forgot_for(&self, seat_lower: &str) -> u64 {
        self.forgot.max(self.seat_forgot.get(seat_lower).copied().unwrap_or(0))
    }
    fn boundary_forgot_for(&self, seat_lower: &str) -> u64 {
        self.forgot.max(self.seat_boundary_forgot.get(seat_lower).copied().unwrap_or(0))
    }
    fn rooms_since_token(&self, instance: &str, token: Option<&str>, seat_lower: &str) -> Option<BTreeSet<String>> {
        let (gen, partial) = parse_token_gen(instance, token)?;
        if partial || gen > self.generation || gen < self.forgot_for(seat_lower) { return None; }
        Some(self.written.iter().filter(|(g, _)| *g > gen).map(|(_, r)| r.clone()).collect())
    }
    fn hold(&mut self, id: String, mut ring: PendingRing, max: usize) {
        self.ring_seq = self.ring_seq.saturating_add(1);
        ring.seq = self.ring_seq;
        self.rings_max = max.max(1);
        while self.rings.len() >= max.max(1) {
            let Some(oldest) = self.rings.iter().min_by_key(|(_, r)| r.seq).map(|(k, _)| k.clone()) else { break };
            if let Some(gone) = self.rings.remove(&oldest) { self.evicted.push_back((oldest, gone.seat_lower)); }
            while self.evicted.len() > max.max(1) { self.evicted.pop_front(); }
        }
        self.rings.insert(id, ring);
    }
    fn set_held_rooms(&mut self, key: HeldKey, rooms: BTreeSet<String>) {
        if rooms.is_empty() { self.held_rooms.remove(&key); return; }
        if self.held_rooms.len() > 4096 { self.held_rooms.clear(); }
        self.held_rooms.insert(key, rooms);
    }
    fn set_scan_progress(&mut self, key: &HeldKey, updates: BTreeMap<String, Option<ScanProgress>>, cap: usize) {
        self.scan_progress_seq += 1;
        let kept = self.scan_progress.entry(key.clone()).or_default();
        kept.0 = self.scan_progress_seq;
        let rooms = Arc::make_mut(&mut kept.1);
        for (room, upd) in updates {
            match upd {
                Some(prog) => { rooms.insert(room, prog); }
                None => { rooms.remove(&room); }
            }
        }
        if rooms.is_empty() { self.scan_progress.remove(key); }
        while self.scan_progress.values().map(|(_, rooms)| rooms.len()).sum::<usize>() > cap {
            let waits = |k: &HeldKey| self.waiters.values().any(|w| !w.retired && w.seat_lower == k.0 && w.session == k.1);
            let oldest = self.scan_progress.iter().filter(|(k, _)| *k != key).min_by_key(|(k, (seq, _))| (waits(k), *seq)).map(|(k, _)| k.clone());
            let Some(oldest) = oldest else { break };
            self.scan_progress.remove(&oldest);
        }
    }
}

/// In-process event notification plane for `chat.wait`, `chat.rung`, `chat.wait_down`,
/// and `chat.wait_carry`. Zero polling: waiters park on `Condvar` until
/// `notify_room` / `RoomWatch` / `notify` / `wait_down` / `wait_carry` / takeover or deadline.
#[derive(Debug)]
pub struct WakePlane {
    instance: String,
    state: Mutex<WakeState>,
    cond: Condvar,
}

impl Default for WakePlane {
    fn default() -> Self { Self::new() }
}

impl WakePlane {
    pub fn new() -> Self {
        let instance = crypto::hex_encode(&crypto::random_bytes::<16>().unwrap_or([0u8; 16]));
        /// Room writes remembered by the wake plane before a stale token re-reads every room.
        const WAKE_ANSWER_ROOMS: usize = 4_096;
        let state = WakeState { answer_rooms: WAKE_ANSWER_ROOMS, ..WakeState::default() };
        Self { instance, state: Mutex::new(state), cond: Condvar::new() }
    }

    /// End only the hold. Superseding would end the client too; a timeout makes it
    /// ask the successor, which also honors confirmations of rings already offered.
    pub(crate) fn close_waits(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closing = true;
        self.cond.notify_all();
    }

    fn rearm(&self, state: &WakeState) -> WaitOutcome {
        WaitOutcome::empty(format!("{}:{}:more", self.instance, state.generation), self.instance.clone(), false, None, true)
    }

    #[cfg(test)]
    pub(crate) fn wait_for_parked(&self, seat: &str) {
        let want = seat.trim().to_lowercase();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.waiters.values().any(|w| w.seat_lower == want && !w.retired) {
            guard = self.cond.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn parked(&self, seat: &str) -> bool {
        let want = seat.trim().to_lowercase();
        self.state.lock().map(|g| g.waiters.values().any(|w| w.seat_lower == want && !w.retired)).unwrap_or(true)
    }

    pub fn rang_within(&self, seat: &str, now: f64, grace: f64) -> bool {
        self.rang_for(seat, now, grace, None)
    }

    pub(crate) fn rang_for(&self, seat: &str, now: f64, grace: f64, post: Option<(&str, &str)>) -> bool {
        let want = seat.trim().to_lowercase();
        self.state.lock().map(|g| g.rang.get(&want).is_some_and(|(at, rows)| {
            now - at <= grace && post.is_none_or(|(room, id)| rows.iter().any(|(r, i)| r == room && i == id))
        })).unwrap_or(true)
    }

    /// The rooms the seat's parked waits cannot read past, by its last scan of each; empty when every room it scanned
    /// advanced. A wait parked over a blind room is parked, not a wake path (the beacon census's `nonwaking`).
    pub fn blind(&self, seat: &str) -> Vec<String> {
        let want = seat.trim().to_lowercase();
        self.state.lock().map(|g| g.blind.get(&want).map(|r| r.iter().cloned().collect()).unwrap_or_default()).unwrap_or_default()
    }

    pub fn waiter_epoch(&self, seat: &str) -> Option<f64> {
        let want = seat.trim().to_lowercase();
        let guard = self.state.lock().ok()?;
        guard.armed_at.iter()
            .filter(|((s, _), _)| s == &want)
            .map(|(_, &at)| at)
            .reduce(f64::max)
            .filter(|at| *at > 0.0)
    }

    pub fn notify_idle(&self, seat: &str) {
        let want = seat.trim().to_lowercase();
        if want.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.state.lock() {
            if guard.idle_seq.len() >= MAX_WAKE_SEAT_MAP && !guard.idle_seq.contains_key(&want) {
                if let Some(oldest) = guard.idle_seq.keys().next().cloned() {
                    guard.idle_seq.remove(&oldest);
                }
            }
            let seq = guard.idle_seq.entry(want).or_insert(0);
            *seq = seq.saturating_add(1);
            self.cond.notify_all();
        }
    }

    /// Park until `seat`'s active turn closes (or return immediately if already idle), bounded by `hold_ms` and `deadline`.
    pub fn wait_idle(
        &self,
        store: &ChatStore,
        seat: &str,
        hold_ms: u64,
        deadline: Instant,
    ) -> std::result::Result<IdleWaitOutcome, Refusal> {
        let seat = seat.trim();
        if seat.is_empty() {
            return Err(map_err(ChatError::InvalidInput("seat cannot be empty".into())));
        }
        let seat_lower = seat.to_lowercase();
        let seen_seq = {
            let guard = self.state.lock().map_err(|_| map_err(ChatError::UnknownStorage("wake plane lock poisoned".into())))?;
            guard.idle_seq.get(&seat_lower).copied().unwrap_or(0)
        };
        if !crate::beacons::busy_hook(store, seat, crate::readop::now_epoch_f64()) {
            return Ok(IdleWaitOutcome {
                idle: true,
                seat: seat.to_owned(),
                line: format!("fleet chat wait: {seat} is idle"),
            });
        }
        let until = deadline.min(Instant::now() + Duration::from_millis(hold_ms));
        let advanced = {
            let mut guard = self.state.lock().map_err(|_| map_err(ChatError::UnknownStorage("wake plane lock poisoned".into())))?;
            *guard.idle_waiters.entry(seat_lower.clone()).or_insert(0) += 1;
            self.cond.notify_all();
            let advanced = loop {
                if guard.idle_seq.get(&seat_lower).copied().unwrap_or(0) > seen_seq {
                    break true;
                }
                if guard.closing {
                    break false;
                }
                let now = Instant::now();
                if now >= until {
                    break false;
                }
                match self.cond.wait_timeout(guard, until - now) {
                    Ok((next, _)) => guard = next,
                    Err(_) => return Err(map_err(ChatError::UnknownStorage("wake plane lock poisoned".into()))),
                }
            };
            if let Some(n) = guard.idle_waiters.get_mut(&seat_lower) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    guard.idle_waiters.remove(&seat_lower);
                }
            }
            advanced
        };
        if advanced || !crate::beacons::busy_hook(store, seat, crate::readop::now_epoch_f64()) {
            Ok(IdleWaitOutcome {
                idle: true,
                seat: seat.to_owned(),
                line: format!("fleet chat wait: {seat} is idle"),
            })
        } else {
            Ok(IdleWaitOutcome {
                idle: false,
                seat: seat.to_owned(),
                line: String::new(),
            })
        }
    }

    /// A seat's own act changed what it is owed: its waits look through every room again, everybody else's through none.
    pub(crate) fn notify_seat(&self, names: BTreeSet<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.generation = guard.generation.saturating_add(1);
            let generation = guard.generation;
            if guard.seat_forgot.len() + names.len() > MAX_WAKE_SEAT_MAP {
                guard.seat_forgot.clear();
                guard.forgot = generation;
            }
            guard.seat_forgot.extend(names.into_iter().map(|n| (n, generation)));
            self.cond.notify_all();
        }
    }

    /// A seat joined or updated its roster aliases: invalidate both its wait scans and its boundary scan so any newly
    /// matching standing rooms are discovered on its next boundary.
    pub(crate) fn notify_seat_join(&self, names: BTreeSet<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.generation = guard.generation.saturating_add(1);
            let generation = guard.generation;
            if guard.seat_forgot.len() + names.len() > MAX_WAKE_SEAT_MAP {
                guard.seat_forgot.clear();
                guard.forgot = generation;
            }
            if guard.seat_boundary_forgot.len() + names.len() > MAX_WAKE_SEAT_MAP {
                guard.seat_boundary_forgot.clear();
                guard.forgot = generation;
            }
            for n in names {
                guard.seat_forgot.insert(n.clone(), generation);
                guard.seat_boundary_forgot.insert(n, generation);
            }
            self.cond.notify_all();
        }
    }

    /// Something moved and nothing says what: every wait looks through every room.
    pub fn notify(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.generation = guard.generation.saturating_add(1);
            guard.forgot = guard.generation;
            self.cond.notify_all();
        }
    }

    pub fn wait_down(&self, seat: &str, waiter: Option<(u64, u64)>) -> usize {
        let target = seat.trim().to_lowercase();
        let mut count = 0usize;
        if let Ok(mut guard) = self.state.lock() {
            let mut marks = Vec::new();
            for w in guard.waiters.values_mut() {
                if w.seat_lower != target || w.retired { continue; }
                if waiter.is_none_or(|(pid, start)| w.pid == Some(pid) && w.start == Some(start)) {
                    w.retired = true;
                    if let Some((pid, start)) = waiter {
                        marks.push((w.seat_lower.clone(), w.kind.clone(), pid, Some(start)));
                    }
                    count += 1;
                }
            }
            for (s, k, p, st) in marks {
                guard.mark_reaped(s, k, p, st);
            }
            if waiter.is_none() {
                guard.generation = guard.generation.saturating_add(1);
                let g = guard.generation;
                guard.armed.retain(|(s, _), _| s != &target);
                guard.rang.remove(&target);
                guard.armed_at.retain(|(s, _), _| s != &target);
                guard.record_retired(target.clone(), g, crate::readop::now_epoch_f64());
                self.cond.notify_all();
            } else if count > 0 {
                guard.generation = guard.generation.saturating_add(1);
                self.cond.notify_all();
            }
        }
        count
    }

    pub fn wait_carry(&self, seat: &str, release: Option<&str>) -> usize {
        let target = seat.trim().to_lowercase();
        let mut count = 0usize;
        if let Ok(mut guard) = self.state.lock() {
            match release {
                Some(rel) => { guard.record_carried(target.clone(), rel.to_string(), crate::readop::now_epoch_f64()); }
                None => { guard.carried.remove(&target); }
            }
            for w in guard.waiters.values_mut() {
                if w.seat_lower == target && !w.retired {
                    w.carry_release = release.map(str::to_owned);
                    count += 1;
                }
            }
            guard.generation = guard.generation.saturating_add(1);
            self.cond.notify_all();
        }
        count
    }

    /// Confirm a ring returned by `chat.wait`, advancing the wake cursor ONLY to the exact offered position
    /// (preserving held/done state and never jumping over rows that arrived after the offer).
    pub fn rung(&self, store: &ChatStore, seat: &str, ring: &str) -> Result<usize> {
        self.rung_handed(store, seat, ring, false)
    }

    /// [`rung`](Self::rung); with `handed`, the printed rows are in the agent's context and its boundary passes over them.
    pub fn rung_handed(&self, store: &ChatStore, seat: &str, ring: &str, handed: bool) -> Result<usize> {
        let seat_lower = seat.trim().to_lowercase();
        let pending = {
            let guard = self.state.lock().map_err(|_| ChatError::UnknownStorage("wake plane lock poisoned".into()))?;
            match guard.rings.get(ring) {
                Some(entry) if entry.seat_lower == seat_lower => Some(entry.clone()),
                Some(_) => return Err(ChatError::Unauthorized(format!("ring {ring} belongs to another seat"))),
                None if guard.evicted.iter().any(|(id, who)| id == ring && *who == seat_lower) => {
                    return Err(ChatError::NotFound(format!(
                        "ring {ring} was evicted unrung: the wait plane holds at most {} unrung rings; its rows stay unrung, and this seat's next wait rings them again",
                        guard.rings_max
                    )));
                }
                None => None,
            }
        };
        // The plane's own copy is gone after a front restart; peek the ring kept on disk without removing it
        // yet so an unplanned stop (SIGKILL/OOM) before commit_offered_wake finishes still leaves the ring on
        // disk for the client's retried chat.rung on the next front (ringkeep.rs).
        let entry = match pending {
            Some(entry) => entry,
            None => match crate::ringkeep::peek(store, &seat_lower, ring)
                .and_then(|v| serde_json::from_value::<PendingRing>(v).ok())
                .filter(|r| r.seat_lower == seat_lower)
            {
                Some(entry) => entry,
                None => return Ok(0),
            },
        };
        // A delegate of this session (a subagent or a Workflow agent) ran a chat call inside the mark, so the confirmation of a
        // one-shot wait may be the delegate's (delivery::delegate_marked); a follower's is the seat's. The wake cursor still moves: it only says "do not ring this
        // again" and records no delivery, and holding it re-rang the same rows at every wait of the mark. The doorbell's bell
        // is not rung: that would mark the offered rows shown, and the rows stay owed by the read cursor.
        let marked = !entry.follow && !entry.hook && crate::delivery::delegate_marked(&store.settings(), store, entry.session.as_deref());
        // A keeper pass can copy a wake cursor immediately. Commit the owed list first, never
        // advance past an offer lost with RAM or a failed disk write. A retry may rescan, not skip.
        let can_advance = match entry.bell.as_deref() {
            Some(bell) => {
                use crate::look::Confirmation;
                let how = if marked { Confirmation::Delegate } else if entry.partial {
                    Confirmation::Rooms(entry.positions.keys().map(String::as_str).collect())
                } else { Confirmation::Last };
                crate::look::confirm(store, seat, bell, crate::look::epoch_now(), how)?
            }
            None => true, // old rings already saved their offer on disk; hand lines have no positions
        };
        if can_advance {
            for (room, pos) in &entry.positions {
                let _held = crate::cursor::moving(store, room, seat, entry.session.as_deref())?;
                commit_offered_wake(store, room, seat, entry.session.as_deref(), pos)?;
                if entry.session.is_some() {
                    commit_offered_wake(store, room, seat, None, pos)?;
                }
            }
        }
        // Both the bell and the whole-body receipt count as evidence for the parent.
        if !marked {
            if !entry.delivered.is_empty() {
                let roster_sid: Option<String> = if entry.session.as_deref().is_none_or(str::is_empty) {
                    let rows = crate::roster::load_roster_shared(store);
                    crate::roster::seat_row(seat, &rows)
                        .and_then(|r| r.get("session").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                } else {
                    None
                };
                let sess = entry
                    .session
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or(roster_sid.as_deref());
                crate::delivery::record_room_deliveries(store, seat, sess, &entry.delivered, "wait");
                // What the hook's line shows whole is in the agent's context; an owner's row, which it only names, comes beside it.
                let shown: Vec<(String, String)> = if handed { entry.delivered.clone() } else if entry.hook {
                    entry.whole.iter().flat_map(|(room, ids)| ids.iter().map(move |id| (room.clone(), id.clone()))).collect()
                } else { Vec::new() };
                if !shown.is_empty() {
                    if let Err(e) = crate::delivery::record_handed(store, seat, &shown) {
                        eprintln!("fleetd: chat.rung: degraded: the rows handed to {seat} were not kept ({e}); its boundary says them again");
                    }
                }
            }
            for (room, ids) in &entry.whole {
                crate::delivery::record_whole(store, room, seat, ids).map_err(ChatError::UnknownStorage)?;
            }
        }
        // Remove from memory and disk only after wake cursors, doorbell, and whole-body receipts have committed.
        let removed_mem = {
            let mut guard = self.state.lock().map_err(|_| ChatError::UnknownStorage("wake plane lock poisoned".into()))?;
            guard.hand_shown(&seat_lower, ring);
            match guard.rings.get(ring) {
                Some(e) if e.seat_lower == seat_lower => guard.rings.remove(ring).is_some(),
                _ => false,
            }
        };
        let removed_disk = crate::ringkeep::take(store, &seat_lower, ring).is_some();
        if entry.hook { crate::boundary::landed(store, seat, entry.session.as_deref().unwrap_or("")); }
        self.cond.notify_all();
        Ok(usize::from(removed_mem || removed_disk))
    }

    pub(crate) fn carries_token(&self, token: Option<&str>, seat: &str) -> bool {
        token.is_some() && self.state.lock().is_ok_and(|g| g.rooms_since_token(&self.instance, token, &seat.trim().to_lowercase()).is_some())
    }

    /// Park on `Condvar` until a matching room write (`notify_room` / `RoomWatch`), retire/takeover/carry,
    /// or `hold_ms` / `deadline` expires. Never polls. When `watch` is absent or not holding, performs a
    /// bounded final scan before timing out.
    pub fn wait(
        &self,
        store: &ChatStore,
        req: &WaitRequest,
        deadline: Instant,
        watch: Option<&crate::wake::RoomWatch>,
    ) -> std::result::Result<WaitOutcome, Refusal> {
        self.wait_with_fence(store, req, deadline, watch, None, None)
    }

    pub(crate) fn wait_with_fence(
        &self,
        store: &ChatStore,
        req: &WaitRequest,
        deadline: Instant,
        watch: Option<&crate::wake::RoomWatch>,
        fence: Option<&WaitFence<'_>>,
        bundle: Option<crate::look::Bundle>,
    ) -> std::result::Result<WaitOutcome, Refusal> {
        let seat = req.seat.trim();
        if seat.is_empty() { return Err(map_err(ChatError::InvalidInput("seat cannot be empty".into()))); }
        let seat_lower = seat.to_lowercase();
        let cutoff = deadline.checked_sub(Duration::from_millis(200)).unwrap_or(deadline);
        let start = instant_now();
        let park_until = if fence.is_some() {
            const WAIT_FINAL_FENCE_RESERVE_MS: u64 = 1000;
            let reserve = Duration::from_millis(WAIT_FINAL_FENCE_RESERVE_MS);
            cutoff.checked_sub(reserve).unwrap_or(start).max(start)
        } else {
            cutoff
        };
        let end = park_until.min(start + fleetd_infra::time::safe_duration_secs(req.hold_ms as f64 / 1000.0));

        let waiter_id = {
            let mut guard = self.state.lock().map_err(|_| map_err(ChatError::UnknownStorage("wake plane lock poisoned".into())))?;
            guard.clear_stale_reap_mark(&seat_lower, &req.kind, req.pid, req.start);
            if guard.is_reaped(&seat_lower, &req.kind, req.pid, req.start) {
                let tok = format!("{}:{}", self.instance, guard.generation);
                return Ok(WaitOutcome::empty(tok, self.instance.clone(), true, None, false));
            }
            guard.arm_seq = guard.arm_seq.saturating_add(1);
            let id = guard.arm_seq;
            // A newer follower is over the older one at the front; it is so too over one that still stands behind, which
            // would else take the place after it and end the watch that was just renewed.
            for w in guard.waiters.values_mut().filter(|w| req.follow && !w.front && w.seat_lower == seat_lower
                && w.session == req.session && w.kind == req.kind && w.room == req.primary && w.ambient == req.ambient) { w.retired = true; }
            guard.waiters.insert(id, ParkedWaiter {
                seat_lower: seat_lower.clone(), session: req.session.clone(), kind: req.kind.clone(), room: req.primary.clone(),
                ambient: req.ambient, pid: req.pid, start: req.start, retired: false, carry_release: None, front: false,
                hook: bundle.is_some_and(|b| b.hook),
            });
            guard.record_arm(seat_lower.clone(), req.kind.clone(), id, crate::readop::now_epoch_f64());
            let mut stood = false;
            while !guard.is_retired(id) && guard.moved_to(&seat_lower, req.release.as_deref(), id).is_none()
                && (guard.closing || guard.taken(id, &seat_lower, req, stood))
            {
                stood = true;
                let left = end.saturating_duration_since(instant_now());
                if guard.closing || left.is_zero() {
                    guard.waiters.remove(&id);
                    return Ok(self.rearm(&guard));
                }
                guard = self.cond.wait_timeout(guard, park_for(left.min(Duration::from_secs(1))))
                    .map_err(|_| map_err(ChatError::UnknownStorage("wake plane condvar poisoned".into())))?.0;
            }
            if guard.is_retired(id) || guard.moved_to(&seat_lower, req.release.as_deref(), id).is_some() {
                let tok = format!("{}:{}", self.instance, guard.generation);
                let moved = guard.moved_to(&seat_lower, req.release.as_deref(), id);
                let retired = guard.is_retired(id);
                guard.waiters.remove(&id);
                return Ok(WaitOutcome::empty(tok, self.instance.clone(), retired, moved.filter(|_| !retired), false));
            }
            if let Some(w) = guard.waiters.get_mut(&id) { w.front = true; }
            guard.armed.insert((seat_lower.clone(), req.kind.clone()), id);
            self.cond.notify_all();
            id
        };

        let result = match self.next_event(store, req, &seat_lower, waiter_id) {
            Some(out) => Ok(out),
            None => self.wait_loop(store, req, &seat_lower, waiter_id, end, watch, fence, cutoff, bundle,
                || aliases_for(store, &req.seat)),
        };
        if let Ok(mut guard) = self.state.lock() {
            guard.waiters.remove(&waiter_id);
            self.cond.notify_all(); // one standing behind it takes the front
            if !guard.waiters.values().any(|w| w.seat_lower == seat_lower) {
                guard.blind.remove(&seat_lower);
            }
            if let Some(out) = result.as_ref().ok().filter(|o| !o.superseded) {
                if bundle.is_some_and(|b| b.hook) { guard.hook_spoke(&seat_lower); }
                if guard.rang.len() > 4096 { guard.rang.clear(); }
                let rows = out.ring.as_ref().and_then(|id| guard.rings.get(id)).map(|r| r.delivered.clone()).unwrap_or_default();
                guard.rang.insert(seat_lower, (crate::readop::now_epoch_f64(), rows));
            }
        }
        result
    }

    /// The next event of the ring this follower's last wait began, [`RING_APART`] behind it. Only the same watch, asking with
    /// that answer's token, gets it: any other look drops it, and its rows, still new, ring again.
    fn next_event(&self, store: &ChatStore, req: &WaitRequest, seat_lower: &str, waiter_id: u64) -> Option<WaitOutcome> {
        if !req.follow { return None; }
        let key = (seat_lower.to_string(), req.session.clone());
        let mut guard = self.state.lock().ok()?;
        let mut next = guard.next_events.remove(&key)?;
        if req.token.as_deref() != Some(next.token.as_str()) || next.process != (req.pid, req.start) {
            return None;
        }
        loop {
            if guard.is_retired(waiter_id) || !guard.is_current(seat_lower, &req.kind, waiter_id) { return None; }
            if guard.closing { return Some(self.rearm(&guard)); }
            let wait = next.after.saturating_duration_since(instant_now());
            if wait.is_zero() { break; }
            guard = self.cond.wait_timeout(guard, park_for(wait)).ok()?.0;
        }
        let (line, mut pending) = next.offers.pop_front()?;
        pending.at = Some(instant_now());
        drop(guard);
        let ring_id = crypto::hex_encode(&crypto::random_bytes::<12>().unwrap_or([0u8; 12]));
        crate::ringkeep::keep(store, seat_lower, &ring_id, serde_json::to_value(&pending).unwrap_or(Value::Null), req.rings_max);
        let marked = crate::delivery::offered(store, &req.seat, &pending.delivered);
        let mut guard = self.state.lock().ok()?;
        if guard.closing {
            let out = self.rearm(&guard);
            drop(guard);
            crate::delivery::not_offered(store, &req.seat, &marked);
            let _ = crate::ringkeep::take(store, seat_lower, &ring_id);
            return Some(out);
        }
        guard.hold(ring_id.clone(), pending, req.rings_max);
        let token = next.token.clone();
        if !next.offers.is_empty() {
            next.after = instant_now() + RING_APART;
            guard.next_events.insert(key, next);
        }
        let mut out = WaitOutcome::empty(token, self.instance.clone(), false, None, false);
        (out.ring, out.line) = (Some(ring_id), Some(line));
        Some(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_loop(
        &self,
        store: &ChatStore,
        req: &WaitRequest,
        seat_lower: &str,
        waiter_id: u64,
        end: Instant,
        watch: Option<&crate::wake::RoomWatch>,
        fence: Option<&WaitFence<'_>>,
        cutoff: Instant,
        bundle: Option<crate::look::Bundle>,
        mut read_names: impl FnMut() -> BTreeSet<String>,
    ) -> std::result::Result<WaitOutcome, Refusal> {
        // A bundle scans every row: an ask past the cap would wait out the window unseen.
        const WAIT_MAX_ROWS: usize = 5;
        let max_rows = (!req.follow && bundle.is_none()).then_some(WAIT_MAX_ROWS);
        let scan_cutoff = fence.map(|_| cutoff);
        let mut base_token = req.token.clone();
        let mut armed_pass = req.token.is_none();
        let mut final_pass = false;
        let mut final_guard = None;
        let held_key: HeldKey = (seat_lower.to_string(), req.session.clone(), req.ambient);
        let (mut catch_up, mut held_rooms) = self.state.lock().map(|g| (
            g.rooms_since_token(&self.instance, req.token.as_deref(), seat_lower).is_none(),
            g.held_rooms.get(&held_key).cloned().unwrap_or_default(),
        )).unwrap_or_else(|_| (true, BTreeSet::new()));
        let mut recheck_at: Option<Instant> = None;
        let mut off = false;
        let mut pending_more: BTreeSet<String> = BTreeSet::new();

        loop {
            // The seat's names, read each pass (the alias map is held per roster, renames and lineage stat): a rename while
            // this wait is parked (a `--follow` armed under the old name) adds the new name, so a row to it rings this waiter
            // without a re-arm. Read once at the arm, a renamed seat's follower stayed deaf to its new name.
            let my_names = read_names();
            let names_vec: Vec<String> = my_names.iter().cloned().collect();
            // Acquire before the final watch drain and scan, never while the waiter is parked. Keep it
            // across a retry of that look, so its negative answer and any offered ring use the same binding.
            if let Some(fence) = fence.filter(|_| final_guard.is_none() && instant_now() >= end) {
                final_guard = Some(fence.hold(store, cutoff)?);
            }
            if final_guard.is_some() && instant_now() >= cutoff {
                return Err(session_busy());
            }
            if let Some(w) = watch.filter(|w| w.watched()) {
                w.drain();
            }
            let (mine_gen, hint, saved_progress) = {
                let mut guard = self.state.lock().map_err(|_| map_err(ChatError::UnknownStorage("wake plane lock poisoned".into())))?;
                let tok = format!("{}:{}", self.instance, guard.generation);
                if guard.is_retired(waiter_id)
                    || guard.is_reaped(seat_lower, &req.kind, req.pid, req.start)
                    || !guard.is_current(seat_lower, &req.kind, waiter_id)
                    || guard.retired_before(&self.instance, seat_lower, base_token.as_deref())
                {
                    return Ok(WaitOutcome::empty(tok, self.instance.clone(), true, None, false));
                }
                if let Some(rel) = guard.moved_to(seat_lower, req.release.as_deref(), waiter_id) {
                    return Ok(WaitOutcome::empty(base_token.unwrap_or(tok), self.instance.clone(), false, Some(rel), false));
                }
                if guard.closing { return Ok(self.rearm(&guard)); }
                // Once it read what stood there before it: an answer then says how far, and nothing new is stepped over.
                if let (Some(b), Some(token), false, true) = (bundle.filter(|b| b.hook && !off), base_token.as_deref(), armed_pass, pending_more.is_empty()) {
                    if let Some(out) = guard.take_hand(&self.instance, seat_lower, req, b.inbox, token) { return Ok(out); }
                }
                guard.scan_progress_seq += 1;
                let used = guard.scan_progress_seq;
                let prog = guard.scan_progress.get_mut(&held_key).map(|kept| { kept.0 = used; Arc::clone(&kept.1) }).unwrap_or_default();
                (guard.generation, guard.rooms_since_token(&self.instance, base_token.as_deref(), seat_lower), prog)
            };
            let mut hint = hint.map(|mut h| {
                h.extend(held_rooms.iter().cloned());
                h.extend(pending_more.iter().cloned());
                h
            });
            if let Some(h) = hint.as_mut() {
                if let Ok(st) = crate::doorbell::load(store, &req.seat) {
                    for e in st.owed.iter().filter(|e| !crate::render::truthy(e.get("shown"))).chain(st.unrung.iter()) {
                        if let Some(room) = e.get("room").and_then(Value::as_str) {
                            h.insert(room.to_string());
                        }
                    }
                }
            }

            let tok = format!("{}:{mine_gen}", self.instance);
            if hint.as_ref().is_none_or(|h| !h.is_empty()) {
                let (is_arm, was_off) = (std::mem::replace(&mut armed_pass, false), std::mem::replace(&mut off, false));
                let scan = scan_unread_for_wait(
                    store, &req.seat, req.session.as_deref(), &req.primary, &my_names,
                    req.ambient, hint.as_ref(), &saved_progress, max_rows, scan_cutoff, is_arm,
                );
                crate::cursor::check_cutoff(scan_cutoff).map_err(|_| session_busy())?;
                let mut scan = scan.map_err(|err| match err {
                    ChatError::Io(e) if scan_cutoff.is_some() && e.kind() == std::io::ErrorKind::TimedOut => session_busy(),
                    err => map_err(err),
                })?;
                // The scan judged its rows by the names read at the top of this pass, and its progress passes every row it
                // judged not addressed. A rename landing between that read and the scan (the new name's row written right
                // after it) would be passed for good under the old names alone, so a pass whose names changed under it
                // keeps nothing it found and looks again with the new names.
                if read_names() != my_names {
                    // A follow has no fence cutoff. At the end of its hold, carry the incomplete
                    // scan to the next call instead of retrying past the deadline under churn.
                    if fence.is_none() && instant_now() >= end {
                        return Ok(WaitOutcome::empty(format!("{tok}:more"), self.instance.clone(), false, None, true));
                    }
                    armed_pass = is_arm;
                    continue;
                }
                if let Ok(mut guard) = self.state.lock() {
                    let rooms = guard.blind.entry(seat_lower.to_string()).or_default();
                    if scan.full { rooms.retain(|r| scan.blind.contains_key(r)); }
                    for (room, blind) in std::mem::take(&mut scan.blind) {
                        if blind { rooms.insert(room); } else { rooms.remove(&room); }
                    }
                    if rooms.is_empty() { guard.blind.remove(seat_lower); }
                    if guard.blind.len() > 4096 { guard.blind.clear(); }
                }
                if !scan.progress_updates.is_empty() {
                    if let Ok(mut guard) = self.state.lock() {
                        drop(saved_progress);
                        guard.set_scan_progress(&held_key, std::mem::take(&mut scan.progress_updates), MAX_SCAN_PROGRESS);
                    }
                }
                recheck_at = None;
                let mut held_now = false;
                if scan.rows.is_empty() {
                    if was_off { crate::boundary::landed(store, &req.seat, req.session.as_deref().unwrap_or("")); }
                    if !held_rooms.is_empty() {
                        held_rooms.clear();
                        if let Ok(mut guard) = self.state.lock() { guard.held_rooms.remove(&held_key); }
                    }
                } else {
                    let more = scan.has_more || scan.partial || scan.omitted > 0;
                    let settings = store.settings().snapshot();
                    let found: Vec<crate::look::Found> = scan.room_rows.iter().zip(&scan.found)
                        .map(|((room, row), (at, start))| crate::look::Found {
                            room: room.clone(), row: row.clone(), at: *at, start: *start,
                            line: crate::wake::delivery_line(row, &where_tag(room), &req.seat, &names_vec, &settings),
                        })
                        .collect();
                    let now_s = crate::look::epoch_now();
                    scan.at_once = bundle.map(|_| found.iter()
                        .filter(|f| crate::look::never_bundled(&store.settings(), &req.seat, &f.room, &f.row, &names_vec))
                        .map(crate::look::Found::key).collect());
                    let tells: BTreeSet<String> = bundle.iter().flat_map(|_| &found)
                        .filter(|f| crate::look::only_tells(&store.settings(), &f.row, &names_vec)).map(crate::look::Found::key).collect();
                    let look = crate::look::look_bundled(store, &req.seat, req.session.as_deref(), &names_vec, &found, catch_up && !more, !more, now_s,
                        bundle.zip(scan.at_once.as_ref()).map(|(b, at_once)| (b, at_once, &tells)))
                        .map_err(map_err)?;
                    if !more { catch_up = false; }
                    if look.why.is_some() {
                        scan.set_aside(&look.aside);
                    }
                    // A ring for the inbox leaves only when no boundary's line is on its way, and after one more look at what is
                    // unread: a row goes one way.
                    let clear = !bundle.is_some_and(|b| b.inbox) || was_off || {
                        off = look.why.is_some() && crate::boundary::takes_off(store, &req.seat, req.session.as_deref().unwrap_or(""));
                        if off { armed_pass = is_arm; continue; }
                        false
                    };
                    if clear && look.why.is_some() && !scan.rows.is_empty() {
                        let rest_held: BTreeSet<String> = found.iter().filter(|f| look.aside.contains(&f.key())).map(|f| f.room.clone()).collect();
                        return self.offer_ring(store, req, bundle, seat_lower, waiter_id, &my_names, scan, &tok, scan_cutoff, look.offer, rest_held);
                    }
                    if was_off { crate::boundary::landed(store, &req.seat, req.session.as_deref().unwrap_or("")); }
                    held_now = true;
                    // What a wait that ends with its line prints before that, nobody reads yet.
                    if req.follow && scan.digest.is_none() {
                        scan.digest = crate::boundary::watch_tells(store, &req.seat, &names_vec, found.iter().map(|f| (f.room.as_str(), &f.row)));
                    }
                    if scan.omitted == 0 { held_rooms.clear(); }
                    held_rooms.extend(found.iter().map(|f| f.room.clone()));
                    if let Ok(mut guard) = self.state.lock() { guard.set_held_rooms(held_key.clone(), held_rooms.clone()); }
                    let floor = fleetd_infra::time::safe_duration_secs(WAKE_MIN_RECHECK_S);
                    recheck_at = look.recheck.map(|r| instant_now() + fleetd_infra::time::safe_duration_secs((r - now_s).max(0.0)).max(floor));
                }
                if let Some(digest) = scan.digest {
                    // An unread window stays this seat's (:more walks every room again); held rooms persist on the plane
                    // so carrying bare `tok` still rechecks them without flipping `catch_up`.
                    let token = if scan.has_more { format!("{tok}:more") } else { tok };
                    return Ok(WaitOutcome {
                        ring: None, line: None, digest: Some(digest), token, instance_id: self.instance.clone(),
                        superseded: false, moved: None, timed_out: false, rooms: Vec::new(), rows: Vec::new(), notes: Vec::new(),
                    });
                }
                if !held_now && scan.has_more {
                    if instant_now() >= end && (fence.is_none() || final_guard.is_some()) {
                        return Ok(WaitOutcome::empty(format!("{tok}:more"), self.instance.clone(), false, None, true));
                    }
                    // Narrow the next chunk pass to the truncated/reset rooms plus any rooms
                    // written concurrently since `tok`, instead of re-walking every room.
                    base_token = Some(tok.clone());
                    pending_more = scan.more_rooms;
                    continue;
                }
                pending_more.clear();
            }

            base_token = Some(tok.clone());
            let now = instant_now();
            if now >= end {
                if fence.is_some() && final_guard.is_none() {
                    continue;
                }
                if !final_pass {
                    final_pass = true;
                    if watch.is_none_or(|w| !w.watched()) {
                        base_token = None;
                        continue;
                    }
                    if let Some(w) = watch { w.drain(); }
                    if self.token() != mine_gen {
                        continue;
                    }
                }
                if final_guard.is_some() && instant_now() >= cutoff {
                    return Err(session_busy());
                }
                return Ok(WaitOutcome::empty(tok, self.instance.clone(), false, None, true));
            }
            let guard = self.state.lock().map_err(|_| map_err(ChatError::UnknownStorage("wake plane lock poisoned".into())))?;
            let park_until = recheck_at.map_or(end, |r| r.min(end));
            let _ = self.cond.wait_timeout_while(guard, park_for(park_until.saturating_duration_since(now)), |g| {
                !g.closing && g.generation == mine_gen
                    && !(bundle.is_some_and(|b| b.hook) && g.hands.get(seat_lower).is_some_and(hand::Hand::waits))
                    && g.is_current(seat_lower, &req.kind, waiter_id)
                    && !g.is_retired(waiter_id)
                    && !g.is_reaped(seat_lower, &req.kind, req.pid, req.start)
                    && g.moved_to(seat_lower, req.release.as_deref(), waiter_id).is_none()
            }).map_err(|_| map_err(ChatError::UnknownStorage("wake plane condvar poisoned".into())))?;
        }
    }

    /// Offer the ring a look said is due: the rows the scan found, at the exact positions `chat.rung` advances to, carrying
    /// the doorbell's offer (`bell`) for `chat.rung` to confirm.
    #[allow(clippy::too_many_arguments)]
    fn offer_ring(
        &self,
        store: &ChatStore,
        req: &WaitRequest,
        bundle: Option<crate::look::Bundle>,
        seat_lower: &str,
        waiter_id: u64,
        my_names: &BTreeSet<String>,
        scan: UnreadScan,
        tok: &str,
        scan_cutoff: Option<Instant>,
        bell: Option<String>,
        remaining_held: BTreeSet<String>,
    ) -> std::result::Result<WaitOutcome, Refusal> {
        let events = format_ring_line(store, &req.seat, my_names, &scan, req.follow, bundle);
        let mut offers = ring_offers(seat_lower, req.session.clone(), events, &scan.room_rows, scan.positions, bell);
        offers.iter_mut().for_each(|(_, ring)| (ring.follow, ring.hook) = (req.follow, bundle.is_some_and(|b| b.hook)));
        let Some((ring_line, pending)) = offers.pop_front() else { return Err(map_err(ChatError::UnknownStorage("a ring with no event".into()))) };
        let ring_id = crypto::hex_encode(&crypto::random_bytes::<12>().unwrap_or([0u8; 12]));
        // Kept on disk before the answer leaves and outside the plane's lock, so a restart before chat.rung loses no ring.
        crate::ringkeep::keep(store, seat_lower, &ring_id, serde_json::to_value(&pending).unwrap_or(Value::Null), req.rings_max);
        let marked = crate::delivery::offered(store, &req.seat, &pending.delivered);
        let mut guard = self.state.lock().map_err(|_| map_err(ChatError::UnknownStorage("wake plane lock poisoned".into())))?;
        let current = crate::cursor::check_cutoff(scan_cutoff).is_ok()
            && !(guard.is_retired(waiter_id)
                || guard.is_reaped(seat_lower, &req.kind, req.pid, req.start)
                || !guard.is_current(seat_lower, &req.kind, waiter_id));
        if !current || guard.closing {
            let late = crate::cursor::check_cutoff(scan_cutoff).is_err();
            let out = if current { self.rearm(&guard) } else {
                WaitOutcome::empty(format!("{}:{}", self.instance, guard.generation), self.instance.clone(), true, None, false)
            };
            drop(guard);
            crate::delivery::not_offered(store, &req.seat, &marked);
            let _ = crate::ringkeep::take(store, seat_lower, &ring_id);
            if late { return Err(session_busy()); }
            return Ok(out);
        }
        guard.hold(ring_id.clone(), pending, req.rings_max);
        guard.set_held_rooms((seat_lower.to_string(), req.session.clone(), req.ambient), remaining_held);
        let out_tok = if scan.has_more || scan.partial || scan.omitted > 0 { format!("{tok}:more") } else { tok.to_string() };
        if !offers.is_empty() {
            let after = instant_now() + RING_APART;
            let key = (seat_lower.to_string(), req.session.clone());
            if guard.next_events.len() > 4096 { guard.next_events.clear(); }
            guard.next_events.insert(key, NextEvents { token: out_tok.clone(), process: (req.pid, req.start), after, offers });
        }
        Ok(WaitOutcome {
            ring: Some(ring_id), line: Some(ring_line), digest: scan.digest, token: out_tok, instance_id: self.instance.clone(),
            superseded: false, moved: None, timed_out: false, rooms: scan.rooms, rows: scan.rows, notes: Vec::new(),
        })
    }

    pub fn token(&self) -> u64 {
        self.state.lock().map(|g| g.generation).unwrap_or(0)
    }

    pub fn notify_room(&self, room: &str) {
        if let Ok(mut guard) = self.state.lock() {
            guard.generation = guard.generation.saturating_add(1);
            let generation = guard.generation;
            guard.written.push_back((generation, room.to_string()));
            while guard.written.len() > guard.answer_rooms {
                if let Some((gone, _)) = guard.written.pop_front() { guard.forgot = gone; }
            }
            self.cond.notify_all();
        }
    }

    pub fn changed(&self, token: u64, timeout: Duration) -> bool {
        let Ok(guard) = self.state.lock() else { return true };
        if guard.generation != token { return true; }
        match self.cond.wait_timeout_while(guard, timeout, |g| g.generation == token) {
            Ok((g, _)) => g.generation != token,
            Err(_) => true,
        }
    }

    /// A boundary can use the retained notifications even on a first look or after a gap.
    /// Snapshot the generation with the rooms so a concurrent append cannot fall between them.
    /// The caller still checks standing rooms on an incomplete history and pins its own DM.
    pub(crate) fn boundary_since(&self, token: Option<u64>, seat: &str) -> (Option<u64>, bool, BTreeSet<String>) {
        let Ok(state) = self.state.lock() else { return (None, true, BTreeSet::new()) };
        let gap = token.is_none_or(|t| t < state.boundary_forgot_for(&seat.trim().to_lowercase()) || t > state.generation);
        let after = token.filter(|t| *t <= state.generation).unwrap_or(0);
        let rooms = state.written.iter().rev().take_while(|(g, _)| *g > after)
            .filter(|(_, r)| !r.starts_with(DM_PREFIX)).map(|(_, r)| r.clone()).collect();
        (Some(state.generation), gap, rooms)
    }

    pub fn since(&self, token: u64) -> Option<BTreeSet<String>> {
        let guard = self.state.lock().ok()?;
        if guard.forgot > token { return None; }
        Some(guard.written.iter().filter(|(g, _)| *g > token).map(|(_, r)| r.clone()).collect())
    }

    pub(crate) fn parked_seats(&self) -> Vec<String> {
        let Ok(guard) = self.state.lock() else { return Vec::new() };
        let seats: BTreeSet<String> = guard
            .waiters
            .values()
            .filter(|w| !w.retired && w.pid.is_some())
            .map(|w| w.seat_lower.clone())
            .collect();
        seats.into_iter().collect()
    }

    /// End every parked wait of `seat` whose owning session is in `sessions` (its former sessions, no longer bound).
    pub(crate) fn reap_stale(
        &self,
        seat: &str,
        sessions: &BTreeSet<String>,
        proc_root: &Path,
    ) -> Vec<(Option<String>, String, bool, u64)> {
        let wanted: BTreeSet<&str> = sessions.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
        if wanted.is_empty() {
            return Vec::new();
        }
        let seat_lower = seat.trim().to_lowercase();
        let candidates: Vec<StaleCandidate> = {
            let Ok(guard) = self.state.lock() else { return Vec::new() };
            guard
                .waiters
                .iter()
                .filter_map(|(&wid, w)| {
                    if w.retired || w.seat_lower != seat_lower {
                        return None;
                    }
                    let sess = w.session.as_deref()?;
                    if !wanted.contains(sess) {
                        return None;
                    }
                    let pid = w.pid?;
                    Some(StaleCandidate {
                        wid,
                        kind: w.kind.clone(),
                        room: w.room.clone(),
                        ambient: w.ambient,
                        pid,
                        start: w.start,
                    })
                })
                .collect()
        };
        if candidates.is_empty() {
            return Vec::new();
        }
        let probed: Vec<(StaleCandidate, bool)> = candidates
            .into_iter()
            .map(|c| {
                let alive = crate::beacons::starttime(c.pid, proc_root);
                let matches_live = alive.is_some_and(|live| c.start.is_none_or(|s| s == live));
                (c, matches_live)
            })
            .collect();
        let mut out = Vec::new();
        let mut changed = false;
        if let Ok(mut guard) = self.state.lock() {
            for (c, matches_live) in probed {
                let Some(w) = guard.waiters.get_mut(&c.wid) else { continue };
                if w.retired || w.seat_lower != seat_lower || w.pid != Some(c.pid) || w.start != c.start {
                    continue;
                }
                if !w.session.as_deref().is_some_and(|s| wanted.contains(s)) {
                    continue;
                }
                w.retired = true;
                changed = true;
                if matches_live {
                    guard.mark_reaped(seat_lower.clone(), c.kind.clone(), c.pid, c.start);
                    out.push((c.kind, c.room, c.ambient, c.pid));
                }
            }
            if changed {
                guard.generation = guard.generation.saturating_add(1);
                self.cond.notify_all();
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    pub fn duplicate_waiter(&self, seat: &str, kind: Option<&str>, room: &str, ambient: bool, pid: u64, proc_root: &Path, readings: &crate::beacons::Readings) -> Option<(u64, u64)> {
        let seat_lower = seat.trim().to_lowercase();
        let candidates: Vec<(u64, u64, Option<u64>)> = self.state.lock().ok()?.waiters.iter().filter_map(|(&wid, w)| {
            let ok = !w.retired && w.seat_lower == seat_lower && w.kind.as_deref() == kind && w.room == room && w.ambient == ambient;
            let other = w.pid.filter(|&o| ok && o != pid)?;
            Some((wid, other, w.start))
        }).collect();
        for (wid, other, start) in candidates {
            let row = json!({ "pid": other, "starttime": start });
            if let Some(live_start) = crate::beacons::starttime(other, proc_root) {
                if start.is_none_or(|s| s == live_start) && crate::beacons::proven_wake(&row, seat, proc_root, readings) {
                    return Some((other, live_start));
                }
            }
            if let Ok(mut guard) = self.state.lock() {
                if let Some(w) = guard.waiters.get_mut(&wid) { w.retired = true; }
                guard.generation = guard.generation.saturating_add(1);
                self.cond.notify_all();
            }
        }
        None
    }

    pub(crate) fn outrun(&self, command: &WaitCommand, pid: u64, start: u64, proc_root: &Path) -> bool {
        let Some((newest_start, newest)) = self.state.lock().ok().and_then(|g| g.newest.get(command).copied()) else { return false };
        (newest_start, newest) > (start, pid)
            && crate::beacons::starttime(newest, proc_root) == Some(newest_start)
            && proc_unread(newest, command.2, proc_root).is_none()
    }

    /// A wait of this command armed: it is the newest unless a newer one lives ([`outrun`](Self::outrun), asked first).
    pub(crate) fn note_arm(&self, command: WaitCommand, pid: u64, start: u64) {
        let Ok(mut guard) = self.state.lock() else { return };
        if guard.newest.len() >= MAX_WAKE_SEAT_MAP { guard.newest.clear(); }
        guard.newest.insert(command, (start, pid));
    }

    /// The wait places the agents heard from lately need, `seat` among them.
    pub(crate) fn places(&self, seat: &str, now: f64) -> usize {
        let Ok(mut guard) = self.state.lock() else { return 0 };
        guard.heard.retain(|_, at| now - *at <= AGENT_HEARD_S);
        guard.heard.insert(seat.trim().to_lowercase(), now);
        guard.heard.len() * PLACES_PER_AGENT
    }

    /// The answer of a wait that a newer one took over.
    pub(crate) fn superseded_answer(&self) -> WaitOutcome {
        let generation = self.state.lock().map_or(0, |g| g.generation);
        WaitOutcome::empty(format!("{}:{generation}", self.instance), self.instance.clone(), true, None, false)
    }

    pub fn check_arm(&self, req: &WaitRequest, replace: bool, proc_root: &Path, readings: &crate::beacons::Readings, arm: &dyn Fn() -> String) -> std::result::Result<(), (&'static str, String)> {
        let Some(pid) = req.pid else { return Ok(()); };
        if let Some(why) = proc_unread(pid, req.follow, proc_root) { return Err(no_reader_refusal(&req.seat, &why, &arm())); }
        // Asked with `replace` too: it retires a parked wait nothing reads, which no later wait should stand behind.
        if let Some((live_pid, live_start)) = self.duplicate_waiter(&req.seat, req.kind.as_deref(), &req.primary, req.ambient, pid, proc_root, readings) {
            if !replace {
                return Err(duplicate_refusal(&req.seat, live_pid, live_start, req.kind.as_deref(), &req.primary, req.ambient));
            }
        }
        Ok(())
    }
}

/// `waiters.TERMINAL_MAJORS`: terminal character-device majors (tty, ttyS, pty slaves).
const TERMINAL_MAJORS: [u64; 10] = [4, 5, 136, 137, 138, 139, 140, 141, 142, 143];

pub fn proc_unread(pid: u64, follow: bool, proc_root: &Path) -> Option<String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    if pid < 1 { return None; }
    let base = proc_root.join(pid.to_string());
    if fs::metadata(&base).ok()?.uid() != fleetd_infra::peer::effective_uid() { return None; }
    let got = crate::beacons::proc_life_sid(pid, proc_root)?;
    let mode = match fs::metadata(base.join("fd").join("1")) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (base.join("fd").is_dir() && crate::beacons::proc_life_sid(pid, proc_root) == Some(got)).then(|| "its stdout is closed".to_string());
        }
        Err(_) => return None,
    };
    let ft = mode.file_type();
    if ft.is_fifo() || ft.is_socket() { return None; }
    if ft.is_char_device() {
        let dev = mode.rdev();
        let (major, minor) = (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff), (dev & 0xff) | ((dev >> 12) & !0xff));
        if TERMINAL_MAJORS.contains(&major) { return None; }
        return Some(format!("its stdout is {}", if (major, minor) == (1, 3) { "/dev/null" } else { "a device nobody reads" }));
    }
    if !ft.is_file() { return Some("its stdout is neither a pipe, a socket, a terminal nor a file".to_string()); }
    if follow { return Some("a --follow wait writes a file that is read only when it exits, which a follower never does".to_string()); }
    let sid = got.1;
    if sid == pid as i64 || (sid > 0 && proc_root.join(sid.to_string()).exists()) { return None; }
    Some("its stdout is a file whose launching call has ended (a shell `&` job outlives the tool call that started it)".to_string())
}

pub fn no_reader_refusal(seat: &str, why: &str, arm: &str) -> (&'static str, String) {
    ("no_reader", format!("fleet chat wait for {seat}: nothing reads this wait's output ({why}), so a row it rang would reach no one. fleetd holds no wait for it and leaves every row unread. Arm it as a tool call's own background task, never a shell `&`, `nohup` or a redirect: {arm}"))
}

pub fn duplicate_refusal(seat: &str, live_pid: u64, live_start: u64, kind: Option<&str>, primary: &str, ambient: bool) -> (&'static str, String) {
    let stop = format!("fleet chat wait --down --seat {seat} --waiter {live_pid}:{live_start}");
    let what = format!("{} wait, room {primary}{}", kind.unwrap_or("one-shot"), if ambient { ", ambient" } else { "" });
    ("duplicate_beacon", format!("fleet chat wait for {seat}: pid {live_pid} is ALREADY watching this seat on this exact command ({what}), so this arm is refused and nothing changed. A live beacon is the beacon: a persistent `--follow` wait re-arms itself and a wake is proof it is working, so re-arming on every wake is the bug that ran one seat to 58 beacons. If pid {live_pid} is not yours, `{stop}` retires it and arms nothing."))
}

fn commit_offered_wake(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, pos: &OfferedPos) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let (dev, ino, off, ct, rid, anchor_opt, skip_opt) = match fs::metadata(store.room_path(room)) {
        Ok(st) if (st.dev(), st.ino()) != (pos.dev, pos.ino) => {
            let (cut, mapped) = crate::rotate::carried_forward(store, room, pos.dev, pos.ino, pos.off, (st.dev(), st.ino()));
            let Some(new_off) = mapped.filter(|&o| cut && o <= st.size()) else { return Ok(()) };
            let live_ct = st.ctime() * 1_000_000_000 + st.ctime_nsec();
            (st.dev(), st.ino(), new_off, Some(live_ct), (new_off > 0).then(|| pos.rid.clone()).flatten(), None, None)
        }
        _ => (pos.dev, pos.ino, pos.off, pos.ct, pos.rid.clone(), pos.anchor.clone(), pos.skip.clone()),
    };
    let existing = crate::cursor::checked(store, room, seat, session, true).0.filter(|v| !crate::cursor::parked(v)).and_then(|v| v.as_object().cloned());
    if let Some(ref cur) = existing {
        if cur.get("dev").and_then(Value::as_u64) == Some(dev)
            && cur.get("ino").and_then(Value::as_u64) == Some(ino)
            && cur.get("off").and_then(Value::as_u64).is_some_and(|cur_off| cur_off >= off)
        {
            return Ok(());
        }
    }
    let base = existing.as_ref()
        .filter(|c| c.get("dev").and_then(Value::as_u64) == Some(dev) && c.get("ino").and_then(Value::as_u64) == Some(ino))
        .and_then(|c| c.get("base").and_then(Value::as_u64))
        .unwrap_or(0);
    let anchor = match anchor_opt.as_deref() {
        Some(k) if !k.is_empty() => crate::cursor::Anchor::Key(k),
        _ => crate::cursor::Anchor::Unknown,
    };
    let mut target = crate::cursor::state(dev, ino, off, rid.as_deref(), ct, true, base, anchor);
    if let Some(ref s) = skip_opt { target.insert("skip".into(), json!(s)); }
    if let Some(ref cur) = existing {
        for key in ["held", "done"] {
            if let Some(v) = cur.get(key).filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
                target.insert(key.into(), v.clone());
            }
        }
    }
    crate::cursor::commit(store, room, seat, session, None, Some(target))
}

/// Every seat name whose cursors are this seat's own seen-position: itself, the names renamed into it, and the
/// name it was renamed to. A beacon armed before a rename keeps writing cursors under the name its start froze,
/// and reads under the new one move the new name's files, so "how far has it seen" reads the whole lineage —
/// a former name back on the roster is another seat's again and is in none of these (renamed()'s own rule).
fn seen_names(store: &ChatStore, seat: &str) -> Vec<String> {
    let renamed = crate::roster::renamed_here(store);
    let current = renamed.get(&seat.to_lowercase()).cloned().unwrap_or_else(|| seat.to_owned());
    let mut names = vec![seat.to_owned(), current.clone()];
    names.extend(renamed.iter().filter(|(_, now)| now.eq_ignore_ascii_case(&current)).map(|(old, _)| old.clone()));
    names.sort();
    names.dedup();
    names
}

/// Furthest clean cursor on the live room file across wake and delivery cursors (session and seat-wide), so rows already delivered by a hook or read count as seen and never re-wake `chat.wait`.
fn furthest_seen_cursor(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    st: &fs::Metadata,
) -> Option<Value> {
    use std::os::unix::fs::MetadataExt;
    let (dev, ino, size) = (st.dev(), st.ino(), st.size());
    let mut best: Option<(u64, Value)> = None;
    let mut consider = |name: &str, sess: Option<&str>, beacon: bool| {
        let Some(cur) = crate::cursor::checked(store, room, name, sess, beacon).0 else { return };
        if crate::cursor::parked(&cur)
            || crate::cursor::replaced_in_place(st, &cur)
            || cur.get("dev").and_then(Value::as_u64) != Some(dev)
            || cur.get("ino").and_then(Value::as_u64) != Some(ino)
        {
            return;
        }
        let Some(off) = cur.get("off").and_then(Value::as_u64).filter(|&o| o <= size) else { return };
        if best.as_ref().is_none_or(|(b, _)| off > *b) {
            best = Some((off, cur));
        }
    };
    for name in seen_names(store, seat) {
        if session.is_some() {
            consider(&name, session, true);
            consider(&name, session, false);
        }
        consider(&name, None, true);
        consider(&name, None, false);
    }
    best.map(|(_, v)| v)
}

/// The offset `cur` stands at in the room's LIVE file, as `delivery::window` reads it: its own offset when it was written in
/// this generation of the file and still fits it, else 0 (the window re-seeks a cursor of a replaced, rotated or shrunk file
/// from the start by its anchor).
fn live_offset(live: Option<&fs::Metadata>, cur: &Value) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let off = cur.get("off").and_then(Value::as_u64).unwrap_or(0);
    let Some(st) = live else { return off };
    let same = (cur.get("dev").and_then(Value::as_u64), cur.get("ino").and_then(Value::as_u64)) == (Some(st.dev()), Some(st.ino()));
    if same && off <= st.size() && !crate::cursor::replaced_in_place(st, cur) { off } else { 0 }
}

/// How far `seat` has seen `room`'s live file: `(dev, ino, off)` of its furthest clean wake or delivery cursor there, None when
/// it holds none on this generation of the file. A row ending at or before `off` has reached the seat (reach.rs).
pub(crate) fn seen_through(store: &ChatStore, room: &str, seat: &str) -> Option<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let st = fs::metadata(store.room_path(room)).ok()?;
    let own = furthest_seen_cursor(store, room, seat, None, &st).and_then(|cur| Some((cur.get("dev")?.as_u64()?, cur.get("ino")?.as_u64()?, cur.get("off")?.as_u64()?)));
    // A seat on another computer reads over its gate, which keeps how far it was shown each room.
    let path = store.room_path(room);
    let global = fleetd_infra::fs::effective_settings_root(store.settings_root());
    let far = path.file_name().and_then(|name| fleetd_seats::guest::shown_to(global, seat, name.to_str()?))
        .filter(|(dev, ino, off)| (*dev, *ino) == (st.dev(), st.ino()) && *off <= st.size());
    own.into_iter().chain(far).max_by_key(|(_, _, off)| *off)
}

fn room_quiet(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    progress: Option<&ScanProgress>,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(st) = fs::metadata(store.room_path(room)) else { return false };
    let size = st.size();
    if let Some(p) = progress {
        if p.skip.is_none()
            && (p.dev, p.ino) == (st.dev(), st.ino())
            && p.off == size
            && p.off > 0
        {
            let live_ct = st.ctime() * 1_000_000_000 + st.ctime_nsec();
            if p.ct.is_none_or(|ct| ct == live_ct) {
                return true;
            }
        }
    }
    furthest_seen_cursor(store, room, seat, session, &st)
        .and_then(|c| c.get("off").and_then(Value::as_u64))
        .is_some_and(|off| off >= size)
}

pub(crate) fn is_service_sender(settings: &crate::settings::Settings, row: &Map<String, Value>) -> bool {
    let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
    if from.is_empty() {
        return false;
    }
    crate::store::is_service_name(settings, from) || row.get("closes").is_some_and(|v| !v.is_null())
}

fn classify_wake_kind(settings: &crate::settings::Settings, room: &str, row: &Map<String, Value>, names: &[String]) -> &'static str {
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    let lead = crate::address::lead_tokens(text);
    let origin = row.get("origin").and_then(Value::as_str).unwrap_or("");
    let service = is_service_sender(settings, row);
    if crate::needs_act::owner_message(row, settings)
        || crate::address::has_tag(&lead, "LOCK")
        // Legacy consoles can use an unconfigured name. Never extend that fallback to windows.
        || (crate::owneraway::OWNER_RAILS.contains(&origin) && row.get("foreign").is_none_or(Value::is_null) && !service)
    {
        return "owner";
    }
    if crate::address::declared_act(text) {
        return "act";
    }
    if crate::address::has_tag(&lead, "ASK")
        || crate::needs_act::sealed_form(settings, row, names) == Some(crate::needs_act::RING)
    {
        return "ask";
    }
    let fyi = crate::address::declared_fyi(text);
    if crate::post::brings_a_person(row) {
        return "ask";
    }
    if service {
        let urgent = if fyi { crate::needs_act::urgent_over_fyi(settings, row) } else { crate::needs_act::urgent(settings, row) };
        return if urgent { "act" } else { "service" };
    }
    if room.starts_with(DM_PREFIX) || crate::render::truthy(row.get("dm")) {
        return if fyi && crate::needs_act::urgent_over_fyi(settings, row) { "act" } else { "dm" };
    }
    if crate::deliverable::pair_row(settings, row, room, names) && crate::needs_act::has_question_or_ask(text) {
        return "ask";
    }
    if fyi {
        return if crate::needs_act::urgent_over_fyi(settings, row) { "act" } else { "fyi" };
    }
    if crate::needs_act::asks(settings, text) {
        return "ask";
    }
    "mention"
}

/// Unread row count at which a fresh `chat.wait` arm folds ambient wake-kind rows into a backlog digest.
const BACKLOG_DIGEST_MIN_ROWS: usize = 6;

/// The shipped row kinds that wake a parked `chat.wait`, the default of `chat.wait.wake_kinds`.
const WAKE_KINDS: [&str; 5] = ["owner", "act", "ask", "dm", "mention"];

/// Which row kinds may wake a parked `chat.wait` (`chat.wait.wake_kinds`, read at every wait). Nothing stored: the
/// shipped five. A stored list: those kinds, however few. `*` / `all`, or an empty list: the rollback, every row wakes.
fn wake_kinds(settings: &crate::settings::Settings) -> Vec<String> {
    let kinds = settings.words("chat.wait.wake_kinds");
    if settings.foreign("chat.wait.wake_kinds").is_none() {
        return WAKE_KINDS.iter().map(|k| (*k).to_owned()).collect();
    }
    if kinds.is_empty() || kinds.iter().any(|k| matches!(k.trim().to_ascii_lowercase().as_str(), "*" | "all")) { Vec::new() } else { kinds }
}

/// Whether a row's kind may wake a parked `chat.wait` (`chat.wait.wake_kinds`, [`WAKE_KINDS`]).
pub(crate) fn wake_kind_allowed(settings: &crate::settings::Settings, room: &str, row: &Map<String, Value>, names: &[String]) -> bool {
    let kind = classify_wake_kind(settings, room, row, names);
    let kinds = wake_kinds(settings);
    kinds.is_empty() || kinds.iter().any(|k| k.trim().eq_ignore_ascii_case(kind))
}

fn format_backlog_digest(seat: &str, by: &BTreeMap<String, usize>, partial: bool) -> String {
    let total: usize = by.values().sum();
    let mut ranked: Vec<(&str, usize)> = by.iter().map(|(k, &n)| (k.as_str(), n)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut parts: Vec<String> = ranked.iter().take(12).map(|(w, n)| format!("{w} {n}")).collect();
    if ranked.len() > 12 {
        parts.push(format!("+{} others", ranked.len() - 12));
    }
    let at_least = if partial { "at least " } else { "" };
    let word = if total == 1 { "row" } else { "rows" };
    format!(
        "[fleet chat] backlog for {seat}: {at_least}{total} unread {word} before arm ({}) \u{2014} fleet chat wait --seat {seat} --caught-up",
        parts.join(", ")
    )
}

#[derive(Default)]
struct UnreadScan {
    rooms: Vec<String>,
    rows: Vec<ChatRow>,
    room_rows: Vec<(String, Map<String, Value>)>,
    /// `([dev, ino, end], start)` of each of `room_rows`, in step: where the doorbell holds it (`look::Found`).
    found: Vec<([u64; 3], u64)>,
    positions: BTreeMap<String, OfferedPos>,
    has_more: bool,
    /// Rooms whose window was truncated or reset and must be revisited on the next `has_more` pass.
    more_rooms: BTreeSet<String>,
    omitted: usize,
    omitted_rooms: BTreeSet<String>,
    partial: bool,
    digest: Option<String>,
    progress_updates: BTreeMap<String, Option<ScanProgress>>,
    /// Each room this pass read, and whether it was BLIND: the window offered nothing, moved the scan nowhere, and the live
    /// file holds bytes past where it stopped, so a row written there can never ring (`WakePlane::blind`).
    blind: BTreeMap<String, bool>,
    /// This pass looked at every room the seat reads (no write hint): a blind room it did not look at is gone.
    full: bool,
    /// The keys (`look::Found::key`) a bundling watch prints whole; every other row is only named, in the ring's last event.
    /// None: the watch does not bundle.
    at_once: Option<BTreeSet<String>>,
}

impl UnreadScan {
    /// The key the doorbell holds row `i` under (`look::Found::key`).
    fn key(&self, i: usize) -> String {
        let at = self.found[i].0;
        format!("{}|{}|{}|{}", self.room_rows[i].0, at[0], at[1], at[2])
    }

    fn set_aside(&mut self, aside: &BTreeSet<String>) {
        if aside.is_empty() {
            return;
        }
        let keys: Vec<String> = (0..self.room_rows.len()).map(|i| self.key(i)).collect();
        let held: Vec<bool> = keys.iter().map(|k| aside.contains(k)).collect();
        let mut it = held.iter();
        self.room_rows.retain(|_| !*it.next().unwrap_or(&false));
        let mut it = held.iter();
        self.rows.retain(|_| !*it.next().unwrap_or(&false));
        let mut it = held.iter();
        self.found.retain(|_| !*it.next().unwrap_or(&false));
        for (key, _) in keys.iter().zip(&held).filter(|(_, h)| **h) {
            if let Some(room) = key.rsplitn(4, '|').nth(3) {
                self.positions.remove(room);
            }
        }
        let live: BTreeSet<&str> = self.room_rows.iter().map(|(r, _)| r.as_str()).collect();
        self.rooms.retain(|r| live.contains(r.as_str()));
        self.positions.retain(|r, _| live.contains(r.as_str()));
    }
}

/// The room tag a delivery line names (`` for main, ` dm` for a DM lane, ` #room` otherwise).
fn where_tag(room: &str) -> String {
    if room.starts_with(DM_PREFIX) { " dm".into() } else if room == "main" { String::new() } else { format!(" #{room}") }
}

fn follow_lead_index(room_rows: &[(String, Map<String, Value>)], settings: &crate::settings::Settings) -> usize {
    let names = crate::needs_act::owner_names(settings);
    fn rank<'a>(i: usize, room: &str, row: &'a Map<String, Value>, settings: &crate::settings::Settings) -> (bool, bool, bool, &'a str, usize) {
        let proven = crate::ownerproof::typed_record(settings, row).is_some();
        let dm = room.starts_with(DM_PREFIX);
        let ts = row.get("ts").and_then(Value::as_str).unwrap_or("");
        (proven, crate::needs_act::owner_message(row, settings), dm, ts, i)
    }
    room_rows
        .iter()
        .enumerate()
        .filter(|(_, (_, row))| crate::needs_act::bears_owner_name(row, &names))
        .max_by(|(i1, (r1, row1)), (i2, (r2, row2))| rank(*i1, r1, row1, settings).cmp(&rank(*i2, r2, row2, settings)))
        .map_or(0, |(i, _)| i)
}

/// Characters a bundle's line has at most: Claude Code cuts a longer event, and the ids with it.
const BUNDLE_CHARS: usize = 480;
/// Events one ring prints at most: the rows past them are named by a read.
const RING_EVENTS: usize = 3;
const ONCE_ROW_BYTES: usize = crate::render::FULL_BYTES;
/// What the wait of fleet's own hook hands over at once, in bytes. 12,000 characters came whole both ways (Claude Code 2.1.358).
const HOOK_BYTES: usize = 3 * crate::render::FULL_BYTES;

#[derive(Debug, Clone, Serialize)]
pub struct IdleWaitOutcome {
    pub idle: bool,
    pub seat: String,
    pub line: String,
}
/// Claude Code joins lines a monitor prints within 200 ms into one event, and would cut that again.
const RING_APART: Duration = Duration::from_secs(1);

/// One event of a ring: its words, the rows of the scan it finishes with (printed to their end, or named by its pointer),
/// and those among them it showed whole (`chat.rung` records exactly those).
struct Event {
    line: String,
    done: Vec<usize>,
    whole: BTreeMap<String, Vec<String>>,
}

/// The one line that hands on the rows a bundling watch held: how many, then each row's whole id and sender while the line
/// stays under [`BUNDLE_CHARS`], and for the others their number and the command that lists them. What room the ids leave
/// goes to the rows' first words, up to 80 characters each: whoever reads them knows which row to open.
fn bundle_event(seat: &str, room_rows: &[(String, Map<String, Value>)], held: Vec<usize>, beside: bool) -> Event {
    // `beside`: the turn this line opens begins with the rows themselves (`boundary::wake_rows`).
    let how = if beside { "they come whole with this line; only for one that does not" } else { "read with" };
    let mut line = format!("[fleet chat \u{2192} {seat}] {} held rows, {how} fleet chat read --full --id ID[,ID]:", held.len());
    let more = |n: usize| format!("; +{n} more: fleet chat read --dm");
    let said = |i: usize, key: &str| room_rows[i].1.get(key).and_then(Value::as_str).unwrap_or("");
    let rows: Vec<(String, usize)> = held.iter().filter(|&&i| !said(i, "id").is_empty())
        .map(|&i| (format!(" {} {}", said(i, "id"), crate::render::launder(said(i, "from"))), i)).collect();
    let bare: usize = rows.iter().map(|(row, _)| row.chars().count() + 1).sum();
    let words = (BUNDLE_CHARS.saturating_sub(line.chars().count() + bare + more(held.len()).len()) / held.len().max(1)).min(85);
    let mut named = 0;
    for (row, i) in rows {
        let mut next = format!("{}{row}", if named == 0 { "" } else { "," });
        // 5 of them are the quotes, the space and the cut's sign.
        if words >= 25 { next.push_str(&format!(" \"{}\"", crate::names::clip(&crate::names::one_line(said(i, "text")), words - 5))); }
        if line.chars().count() + next.chars().count() + more(held.len()).len() > BUNDLE_CHARS { break; }
        line.push_str(&next);
        named += 1;
    }
    if named < held.len() { line.push_str(&more(held.len() - named)); }
    Event { line, done: held, whole: BTreeMap::new() }
}

/// The words a wait prints for what its scan found. A follower's reader is Claude Code's Monitor, so its ring is up to
/// [`RING_EVENTS`] events ([`crate::wake::event_ring`]): each row whole, wrapped, and a read named only for rows that did not
/// fit the last one. An owner's row leads on one line as it was: the prompt hook knows it by its cut and brings it whole.
/// The wait of fleet's own hook is cut nowhere, so its line holds every row whole. An owner's row it only names: Claude Code
/// calls what it shows there another program's words, and his come from the prompt's own hook (`boundary::his_words`).
fn format_ring_line(store: &ChatStore, seat: &str, my_names: &BTreeSet<String>, scan: &UnreadScan, follow: bool, bundle: Option<crate::look::Bundle>) -> Vec<Event> {
    let (settings, hook) = (store.settings(), bundle.is_some_and(|b| b.hook));
    let pull_ids_cap: usize = 24;
    let room_rows = &scan.room_rows;
    let names_vec: Vec<String> = my_names.iter().cloned().collect();
    let owners = crate::needs_act::owner_names(&settings);
    let his = |i: usize| crate::needs_act::owner_message(&room_rows[i].1, &settings);
    let note_whole = |whole: &mut BTreeMap<String, Vec<String>>, i: usize| {
        let (room, row) = &room_rows[i];
        if let Some(id) = row.get("id").and_then(Value::as_str).filter(|id| !id.is_empty() && !crate::render::truthy(row.get("react"))) {
            whole.entry(room.clone()).or_default().push(id.to_string());
        }
    };
    let pull = |of: &[usize]| {
        let ids: Vec<&str> = of.iter().rev()
            .filter_map(|&i| room_rows[i].1.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()))
            .take(pull_ids_cap).collect();
        let room = &room_rows[of[0]].0;
        if !ids.is_empty() {
            format!("fleet chat read --id {}", ids.join(","))
        } else if room.starts_with(DM_PREFIX) {
            format!("fleet chat read --dm --seat {seat} --limit {}", of.len())
        } else {
            format!("fleet chat read --room {room} --limit {}", of.len())
        }
    };
    // The one-line form: `shown` on a line each, then a count and the read of them and of those `behind`.
    let one_line = |shown: Vec<usize>, behind: &[usize]| {
        let mut whole = BTreeMap::new();
        let mut in_order = shown.clone();
        in_order.sort_by_key(|&i| !crate::needs_act::bears_owner_name(&room_rows[i].1, &owners));
        let (mut left, each) = if hook { (HOOK_BYTES, HOOK_BYTES) } else { (if follow { 0 } else { crate::render::FULL_BYTES }, ONCE_ROW_BYTES) };
        let mut cut = scan.omitted > 0 || scan.partial;
        let body = in_order.into_iter().map(|i| {
            let (room, row) = &room_rows[i];
            let at = where_tag(room);
            if hook && his(i) {
                let said = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
                return format!("[fleet chat{at} \u{2192} {seat}] {}: wrote to you \u{2014} his words come beside this line; if they do not, fleet chat read --id {}", crate::render::launder(said("from")), said("id"));
            }
            let roomy = crate::wake::render_delivery_to(row, &at, seat, &names_vec, &settings, Some(each));
            let (line, complete) = if roomy.1 && roomy.0.len() <= left { roomy } else { crate::wake::render_delivery(row, &at, seat, &names_vec, &settings) };
            left = left.saturating_sub(line.len());
            if complete { note_whole(&mut whole, i); } else { cut = true; }
            line
        }).collect::<Vec<_>>().join("\n");
        let mut all: Vec<usize> = shown.iter().chain(behind).copied().collect();
        all.sort_unstable();
        let total = all.len() + scan.omitted;
        let waiting = if follow { total - 1 } else { scan.omitted };
        let (waiting, total) = if scan.partial {
            (format!("at least {waiting} waiting; scan incomplete"), format!("at least {total} new"))
        } else {
            (format!("+{waiting} waiting"), format!("{total} new"))
        };
        let line = if hook && !cut { body } else { format!("{body} ({waiting} \u{2014} {} \u{00b7} {total}; all: fleet store get hook:doorbell)", pull(&all)) };
        let done = shown.into_iter().chain(behind.iter().copied()).collect();
        Event { line, done, whole }
    };
    let (mut queue, held): (Vec<usize>, Vec<usize>) = (0..room_rows.len())
        .partition(|&i| scan.at_once.as_ref().is_none_or(|keys| keys.contains(&scan.key(i))));
    if !follow {
        let all: Vec<usize> = queue.into_iter().chain(held).collect();
        return (!all.is_empty()).then(|| one_line(all, &[])).map(|mut said| {
            if bundle.is_some_and(|b| b.inbox) { said.line = format!("{}\n{}", crate::wake::inbox_lead(seat), said.line); }
            said
        }).into_iter().collect();
    }
    let held = (!held.is_empty()).then(|| bundle_event(seat, room_rows, held, crate::boundary::gets_whole_rows(&settings, seat)));
    let lead = follow_lead_index(room_rows, &settings);
    queue.sort_by_key(|&i| (i != lead, !his(i)));
    let (mut events, mut carry, mut split) = (Vec::<Event>::new(), Vec::new(), None);
    while !queue.is_empty() || !carry.is_empty() {
        let last = events.len() + 1 == RING_EVENTS;
        if carry.is_empty() && his(queue[0]) {
            let i = queue.remove(0);
            events.push(one_line(vec![i], if last { &queue } else { &[] }));
            if last { break; }
            continue;
        }
        let wheres: Vec<String> = queue.iter().map(|&i| where_tag(&room_rows[i].0)).collect();
        let rows: Vec<(&str, &Map<String, Value>)> = queue.iter().zip(&wheres).map(|(&i, w)| (w.as_str(), &room_rows[i].1)).collect();
        let (mut lines, shown, rest) = crate::wake::event_ring(std::mem::take(&mut carry), &rows, seat, &names_vec, &settings, last);
        let (mut done, mut whole, mut left) = (Vec::new(), BTreeMap::new(), Vec::new());
        if let Some(i) = split.take() {
            done.push(i);
            note_whole(&mut whole, i);
        }
        for (&i, shown) in queue.iter().zip(shown) {
            match shown {
                crate::wake::Shown::Not => left.push(i),
                crate::wake::Shown::Split => {
                    split = Some(i);
                    let id = room_rows[i].1.get("id").and_then(Value::as_str).unwrap_or_default();
                    carry.push(format!("[fleet chat {} \u{2192} {seat}] the rest of that row:", crate::ackop::short_id(id)));
                }
                how => {
                    done.push(i);
                    if how == crate::wake::Shown::Whole { note_whole(&mut whole, i); }
                }
            }
        }
        carry.extend(rest);
        queue = left;
        if last && !queue.is_empty() {
            let mut left = queue.clone();
            left.sort_unstable();
            lines.push(format!("(+{} waiting \u{2014} {})", left.len(), pull(&left)));
            done.append(&mut queue);
        }
        events.push(Event { line: lines.join("\n"), done, whole });
        if last { break; }
    }
    events.extend(held);
    events
}

struct WakeCand {
    /// Addressed to the seat, or an owner row: never folded into the arm digest.
    keep: bool,
    his: bool,
    room: String,
    row: Map<String, Value>,
    chat_row: ChatRow,
    pos: OfferedPos,
    /// `([dev, ino, end], start)`: where the doorbell holds the row (`UnreadScan::found`).
    at: ([u64; 3], u64),
    sender: String,
}

impl UnreadScan {
    /// Offer one wake candidate on the ring, or count it omitted past `max_rows` without moving its room's offer.
    /// Rows in the owner's name are always offered so his message arrives on turn 1; if an earlier row in
    /// the same room was omitted, keep that room's cursor at its pre-omission position so no earlier row is skipped.
    fn offer(&mut self, cand: WakeCand, max_rows: Option<usize>) {
        if max_rows.is_some_and(|max| self.rows.len() >= max) && !cand.his {
            self.omitted += 1;
            self.omitted_rooms.insert(cand.room);
            return;
        }
        if !self.rooms.contains(&cand.room) {
            self.rooms.push(cand.room.clone());
        }
        if !self.omitted_rooms.contains(&cand.room) {
            self.positions.insert(cand.room.clone(), cand.pos);
        }
        self.room_rows.push((cand.room, cand.row));
        self.found.push(cand.at);
        self.rows.push(cand.chat_row);
    }
}

struct RoomScan {
    room: String,
    start_off: u64,
    /// The pass began at the place the plane kept for this room, not at the seat's cursor.
    kept: bool,
    end_prog: ScanProgress,
    truncated: bool,
    had_non_wake: bool,
    /// The live file's size when its window was read.
    file_size: u64,
    /// The window's park reached EOF without its anchor and reset to zero (`delivery::Window::reset`).
    reset: bool,
}

#[cfg(test)]
thread_local! {
    /// Rooms this thread's waits have looked into.
    static WALKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[allow(clippy::too_many_arguments)]
fn scan_unread_for_wait(
    store: &ChatStore, seat: &str, session: Option<&str>, primary: &str,
    my_names: &BTreeSet<String>, ambient: bool,
    hint: Option<&BTreeSet<String>>, saved_progress: &BTreeMap<String, ScanProgress>, max_rows: Option<usize>,
    cutoff: Option<Instant>, is_arm: bool,
) -> Result<UnreadScan> {
    crate::cursor::check_cutoff(cutoff)?;
    let rooms: Vec<String> = {
        let sc = crate::delivery::seat_scope(store, seat);
        let hint_vec: Option<Vec<String>> = hint.map(|h| h.iter().cloned().collect());
        let mut list = crate::wake::scan_rooms(store, primary, seat, sc.home.as_deref(), hint_vec.as_deref());
        if hint.is_none() {
            for r in crate::read::list_room_names(store, false)? {
                if !list.contains(&r) { list.push(r); }
            }
        }
        list
    };
    let settings = store.settings().snapshot();
    let names_vec: Vec<String> = my_names.iter().cloned().collect();
    let mut backlog_by_sender: BTreeMap<String, usize> = BTreeMap::new();
    let mut wake_cands: Vec<WakeCand> = Vec::new();
    let mut room_metas: Vec<RoomScan> = Vec::new();
    // A room this pass found nothing unread in (quiet, or a window with nothing past the cursor) is read to its end: any
    // blind verdict an earlier pass left on it ends here (a read or a hook delivery caught the cursor up).
    let mut caught_up: Vec<String> = Vec::new();
    for r in rooms {
        #[cfg(test)]
        WALKED.with(|n| n.set(n.get() + 1));
        crate::cursor::check_cutoff(cutoff)?;
        if room_quiet(store, &r, seat, session, saved_progress.get(&r)) {
            caught_up.push(r);
            continue;
        }
        let _room_lock = crate::cursor::lock_room_until(store, &r, cutoff)?;
        let live_meta = fs::metadata(store.room_path(&r)).ok();
        let cur_val = live_meta
            .as_ref()
            .and_then(|st| furthest_seen_cursor(store, &r, seat, session, st))
            .or_else(|| crate::cursor::checked(store, &r, seat, session, true).0)
            .or_else(|| crate::cursor::checked(store, &r, seat, None, true).0)
            .or_else(|| crate::cursor::checked(store, &r, seat, session, false).0)
            .or_else(|| crate::cursor::checked(store, &r, seat, None, false).0)
            .unwrap_or_else(|| Value::Object(crate::wake::baseline(store, &r, true, None).unwrap_or_default()));
        let live_gen = live_meta.as_ref().map(|st| { use std::os::unix::fs::MetadataExt; (st.dev(), st.ino()) });
        let cur_off = if crate::cursor::parked(&cur_val) { 0 } else { live_offset(live_meta.as_ref(), &cur_val) };
        let mut kept = false;
        let scan_cur = match saved_progress.get(&r) {
            Some(p) if live_gen == Some((p.dev, p.ino))
                // The kept reset (a park that reached EOF without its anchor) replays this generation from its start.
                && (p.off > cur_off || (cur_off == 0 && p.skip.is_none() && p.rid.is_none())) =>
            {
                kept = true;
                let mut m = crate::cursor::state(p.dev, p.ino, p.off, p.rid.as_deref(), p.ct, true, 0, crate::cursor::Anchor::Unknown);
                if let Some(ref s) = p.skip { m.insert("skip".into(), json!(s)); }
                Value::Object(m)
            }
            _ => cur_val,
        };
        let start_off = live_offset(live_meta.as_ref(), &scan_cur);
        let Some(win) = crate::delivery::window(store, &r, &scan_cur, None)? else { caught_up.push(r); continue; };
        let file_size = win.file_size.unwrap_or(0);
        let (Some(dev), Some(ino)) = (win.dev, win.ino) else { continue; };
        let seat_canon = crate::names::canonical(seat);
        let mut ack_map: Option<std::sync::Arc<crate::pending::AckMap>> = None;
        let next_off = win.entries.last().map(|(_, _, end)| *end).unwrap_or(win.base);
        let mut had_non_wake = false;
        let shown_past = crate::delivery::shown_past(store, &settings, &r, seat, session);
        for (maybe_row, start, end) in win.entries {
            let Some(row) = maybe_row else { continue; };
            if shown_past.contains(&crate::cursor::occurrence(dev, ino, start)) { continue; }
            if crate::render::truthy(row.get("ack"))
                || crate::render::truthy(row.get("ambient"))
                || crate::render::truthy(row.get("restored"))
            {
                continue;
            }
            let from = row.get("from").and_then(Value::as_str).unwrap_or("");
            if my_names.iter().any(|m| m.eq_ignore_ascii_case(from)) && !crate::deliverable::is_helper_dm(&row) { continue; }
            let addressed = is_addressed_to_row(&settings, &r, &row, my_names);
            if !(ambient || addressed) { continue; }
            let rid = row.get("id").and_then(Value::as_str).map(str::to_string);
            if let (Some(id), Some(canon)) = (rid.as_deref(), seat_canon.as_deref()) {
                let map = ack_map.get_or_insert_with(|| crate::pending::ack_map_shared(store, &r).0);
                if map.get(id).is_some_and(|set| set.contains_str(canon)) {
                    continue;
                }
            }
            let sender = if from.trim().is_empty() { "?".to_string() } else { from.trim().to_string() };
            let row_text = fleetd_infra::chat_lead::heard(&row).unwrap_or("");
            let no_turn = !wake_kind_allowed(&settings, &r, &row, &names_vec)
                || (crate::deliverable::is_helper_dm(&row) && !crate::address::declared_act(row_text));
            if no_turn {
                if is_arm {
                    *backlog_by_sender.entry(sender).or_default() += 1;
                    had_non_wake = true;
                }
                continue;
            }
            if let Ok(chat_row) = serde_json::from_value::<ChatRow>(Value::Object(row.clone())) {
                let anchor = Some(crate::delivery::row_key(&row));
                let pos = OfferedPos { dev, ino, off: end, ct: win.ct, rid, anchor, skip: win.skip.clone() };
                let keep = addressed || (is_arm && classify_wake_kind(&settings, &r, &row, &names_vec) == "owner");
                let his = crate::needs_act::bears_owner_name(&row, &crate::needs_act::owner_names(&settings));
                wake_cands.push(WakeCand { keep, his, room: r.clone(), row, chat_row, pos, at: ([dev, ino, end], start), sender });
            }
        }
        let end_prog = ScanProgress { dev, ino, off: next_off, ct: win.ct, rid: win.ground.clone(), skip: win.skip.clone() };
        room_metas.push(RoomScan { room: r, start_off, kept, end_prog, truncated: win.truncated, had_non_wake, file_size, reset: win.reset });
    }

    let mut scan = UnreadScan { full: hint.is_none(), ..UnreadScan::default() };
    scan.blind.extend(caught_up.into_iter().map(|r| (r, false)));
    let total_unread = backlog_by_sender.values().sum::<usize>() + wake_cands.len();
    let min_rows = BACKLOG_DIGEST_MIN_ROWS;
    // An arm over a backlog of BACKLOG_DIGEST_MIN_ROWS folds only the rows that reach this wait ambiently into
    // the digest. A row addressed to the seat (an owner row, an ACT, an ask, a DM, an @, a reply, its standing-meld
    // partner's turn) never folds: the inbox's fold law (inbox.rs: an ACT, an owner row or a DM-lane row never folds), and
    // a folded address is a wait that stays quiet on a row its seat owes, the silent failure. It rings on arm, the digest
    // beside it, and past WAIT_MAX_ROWS it stays counted and unpassed (+N waiting).
    let mut folded_rooms: BTreeSet<String> = BTreeSet::new();
    if is_arm && min_rows > 0 && total_unread >= min_rows {
        let (kept, folded): (Vec<WakeCand>, Vec<WakeCand>) = wake_cands.into_iter().partition(|c| c.keep);
        for c in folded {
            folded_rooms.insert(c.room);
            *backlog_by_sender.entry(c.sender).or_default() += 1;
        }
        wake_cands = kept;
    }
    if max_rows.is_some_and(|max| wake_cands.len() > max) {
        let owner_rooms: BTreeSet<String> = wake_cands.iter().filter(|c| c.his).map(|c| c.room.clone()).collect();
        if !owner_rooms.is_empty() {
            let (mut prioritized, rest): (Vec<WakeCand>, Vec<WakeCand>) =
                wake_cands.into_iter().partition(|c| owner_rooms.contains(&c.room));
            prioritized.extend(rest);
            wake_cands = prioritized;
        }
    }
    let mut matched_rooms: BTreeSet<String> = BTreeSet::new();
    for cand in wake_cands {
        matched_rooms.insert(cand.room.clone());
        scan.offer(cand, max_rows);
    }
    // Scan progress passes only the window this pass read: a room's unread tail (a truncated window) is scanned on the next
    // pass, never jumped to its end, so a row past the window is still looked at.
    let mut digest_partial = false;
    for rm in room_metas {
        digest_partial |= rm.truncated && (rm.had_non_wake || folded_rooms.contains(&rm.room));
        let matched = matched_rooms.contains(&rm.room);
        if rm.reset && !matched {
            scan.blind.insert(rm.room.clone(), false);
            scan.more_rooms.insert(rm.room.clone());
            scan.progress_updates.insert(rm.room, Some(ScanProgress { off: 0, rid: None, skip: None, ..rm.end_prog }));
            scan.has_more = true;
            continue;
        }
        scan.blind.insert(rm.room.clone(), !matched && rm.start_off < rm.file_size && rm.end_prog.off <= rm.start_off && rm.end_prog.off < rm.file_size);
        if matched {
            scan.partial |= max_rows.is_some() && rm.truncated;
            if rm.truncated {
                scan.has_more = true;
                scan.more_rooms.insert(rm.room.clone());
            }
            if !rm.kept {
                scan.progress_updates.insert(rm.room, None);
            }
        } else if rm.end_prog.off > rm.start_off {
            if rm.truncated {
                scan.has_more = true;
                scan.more_rooms.insert(rm.room.clone());
            }
            scan.progress_updates.insert(rm.room, Some(rm.end_prog));
        }
    }
    if is_arm && !backlog_by_sender.is_empty() {
        scan.digest = Some(format_backlog_digest(seat, &backlog_by_sender, digest_partial));
    }
    Ok(scan)
}


impl WakePlane {
    /// Drops the marks of seats that have not waited for a day. A parked call holding the plane is not waited on.
    pub(crate) fn sweep_idle(&self) {
        if let Some(mut s) = fleetd_infra::heap::free(&self.state) {
            s.prune_seats(crate::readop::now_epoch_f64());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_wait_req(seat: &str, primary: &str, follow: bool, kind: Option<&str>) -> WaitRequest {
        WaitRequest {
            seat: seat.into(),
            session: None,
            primary: primary.into(),
            ambient: false,
            follow,
            kind: kind.map(str::to_owned),
            token: None,
            release: None,
            hold_ms: 0,
            pid: None,
            start: None,
            rings_max: 64,
        }
    }

    #[test]
    fn a_row_the_wait_handed_over_is_not_said_again_by_the_boundary() {
        use crate::boundary::{self, Ask, Outcome};
        let dir = std::env::temp_dir().join(format!("fleetd-handed-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        fs::write(store.global_dir.join("settings.json"), r#"{"chat.wake_coalesce_s":0}"#).unwrap();
        let said = |seat: &str| {
            let ask = Ask { seat, session: Some(seat), primary: "ops", sidechain: false, helper_to: None , owner_opened: false};
            let pass = boundary::pass_on(&store, None, None, &ask, false, None);
            boundary::spend(&store, &pass.moves).unwrap();
            match pass.outcome { Outcome::Said(line) => line, _ => String::new() }
        };
        let plane = WakePlane::new();
        // (seat, confirmed, agy, the boundary says the row after the wait); "other" is every other harness, as before.
        for (seat, confirmed, agy, again) in [("neon", true, true, false), ("other", true, false, true), ("failed", false, true, true)] {
            crate::roster::join(&store, seat, "ops").unwrap();
            // A seat that has had a row before: it holds a read position in its lane.
            crate::post::machine_row(&store, &crate::store::dm_room(seat), "bones", &format!("@{seat} [ACT] first"), None, None).unwrap();
            assert!(said(seat).contains("first"));
            // agy's `fleet chat wait` names no conversation; its boundary does.
            let mut req = test_wait_req(seat, "ops", false, None);
            req.token = Some(plane.wait(&store, &req, Instant::now(), None).unwrap().token);
            let text = format!("@{seat} [ACT] row for {seat}");
            crate::post::machine_row(&store, &crate::store::dm_room(seat), "bones", &text, None, None).unwrap();
            plane.notify_room(&crate::store::dm_room(seat));
            let woke = plane.wait(&store, &req, crate::testwait::deadline(), None).unwrap();
            assert_eq!(woke.rows.len(), 1, "the idle wait of {seat} still wakes: {woke:?}");
            if confirmed { plane.rung_handed(&store, seat, woke.ring.as_deref().unwrap(), agy).unwrap(); }
            let line = said(seat);
            assert_eq!(line.contains("row for"), again, "{seat}: {line:?}");
        }
        // The other way round: what the boundary said does not ring the wait.
        crate::post::machine_row(&store, &crate::store::dm_room("neon"), "bones", "@neon [ACT] second", None, None).unwrap();
        assert!(said("neon").contains("second"), "a row no wait printed is still said");
        let req = test_wait_req("neon", "ops", false, None);
        let quiet = plane.wait(&store, &req, Instant::now(), None).unwrap();
        assert!(quiet.rows.is_empty(), "{quiet:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_reaches_the_agent_by_the_hooks_wait_or_by_its_boundary_and_once() {
        use crate::boundary::{self, Ask, Outcome};
        for inbox in [false, true] {
            let dir = std::env::temp_dir().join(format!("fleetd-hookwait-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
            let store = ChatStore::new(dir.join("chat"), &dir);
            store.ensure_dirs().unwrap();
            fs::write(store.global_dir.join("settings.json"), json!({"chat.wake_coalesce_s": 0}).to_string()).unwrap();
            crate::roster::join(&store, "neon", "ops").unwrap();
            let lane = crate::store::dm_room("neon");
            let plane = WakePlane::new();
            let put = |text: &str| {
                crate::post::machine_row(&store, &lane, "goal-steps", &format!("@neon [ACT] {text}"), None, None).unwrap();
                plane.notify_room(&lane);
            };
            let beside = || {
                let ask = Ask { seat: "neon", session: Some("s-1"), primary: "ops", sidechain: false, helper_to: None, owner_opened: false };
                let pass = boundary::pass_on(&store, None, None, &ask, false, None);
                boundary::spend(&store, &pass.moves).unwrap();
                match pass.outcome { Outcome::Said(line) => line, _ => String::new() }
            };
            let turn = |edges: Value| crate::testkit::write_hook_edges(&store, "s-1", edges);
            let mut req = test_wait_req("neon", "ops", false, Some("once"));
            req.session = Some("s-1".into());
            let mut wait = |hold_ms: u64| {
                req.hold_ms = hold_ms;
                let bundle = crate::look::Bundle { every: 600.0, flush: None, hook: true, inbox };
                let out = plane.wait_with_fence(&store, &req, crate::testwait::deadline(), None, None, Some(bundle)).unwrap();
                req.token = Some(out.token.clone());
                (out.line.unwrap_or_default(), out.ring)
            };
            let shown = |ring: Option<String>| plane.rung(&store, "neon", &ring.expect("a ring")).unwrap();
            put("the row before all");
            assert!(beside().contains("before all"));
            let now = crate::look::epoch_now();
            turn(json!({"turn-opened-at": now - 5.0, "call-at": now - 1.0}));
            put("the one within the turn");
            let (line, ring) = wait(0);
            assert_eq!(line.contains("within the turn"), inbox, "only the inbox shows a row within a turn: {line}");
            if inbox {
                assert_eq!(beside(), "", "it is on its way into the inbox");
                shown(ring);
                assert!(!beside().contains("within the turn"), "and was shown there");
            } else {
                assert!(beside().contains("within the turn"));
            }
            put("the one beside the call");
            assert!(beside().contains("beside the call"));
            turn(json!({"turn-opened-at": now - 5.0, "call-at": now - 1.0, "turn-ended-at": now}));
            assert_eq!(wait(0).0, "", "the turn is over and the row was seen");
            put("the one that wakes");
            let (line, ring) = wait(5000);
            assert!(line.contains("the one that wakes") && !line.contains("beside the call"), "{line}");
            shown(ring);
            assert!(!beside().contains("the one that wakes"), "it is in the agent's context");
            assert_eq!(wait(0).0, "", "and wakes nobody twice");
            put("the one whose waiter died");
            assert!(wait(5000).0.contains("waiter died"));
            boundary::landed(&store, "neon", "s-1");
            assert!(beside().contains("waiter died"), "no row is lost with a waiter");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn rename_during_final_follow_scan_times_out_without_skipping_the_row() {
        let dir = std::env::temp_dir().join(format!("fleetd-rename-follow-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        crate::roster::join(&store, "alice", "main").unwrap();
        let plane = WakePlane::new();
        let mut req = test_wait_req("alice", "main", true, Some("follow"));
        plane.state.lock().unwrap().record_arm(req.seat.clone(), req.kind.clone(), 1, crate::readop::now_epoch_f64());
        let row = json!({"id":"aaaa00000001", "ts":"2026-12-19T05:20:00Z", "from":"lead",
            "addressees":[{"canonical":"bob", "raw":"bob"}], "text":"@bob your row"});
        fs::write(store.room_path("main"), format!("{row}\n")).unwrap();
        let end = Instant::now();
        let mut reads = 0;
        let out = plane.wait_loop(&store, &req, "alice", 1, end, None, None, end, None, || {
            reads += 1;
            assert!(reads <= 2, "a changing alias set restarted an expired follow scan");
            if reads == 2 { crate::roster::rename(&store, "alice", "bob").unwrap(); }
            aliases_for(&store, "alice")
        }).unwrap();
        assert!(out.timed_out && out.rows.is_empty() && out.token.ends_with(":more"), "{out:?}");
        req.token = Some(out.token);
        let next = plane.wait(&store, &req, Instant::now() + Duration::from_secs(5), None).unwrap();
        assert_eq!(next.rows.len(), 1, "the next wait must still see the row: {next:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_position_kept_under_aformer_name_is_the_seats_own() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("fleetd-seen-rename-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        crate::roster::join(&store, "old", "ops").unwrap();
        // The lineage the seats half writes at rename: old's actor is now called new.
        let state = dir.join(".state");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("actors.json"), json!({"by_name": {"old": "a1"}, "actors": {"a1": {"canonical_name": "new"}}}).to_string()).unwrap();
        let cursor_at_end = |room: &str, seat: &str| {
            fs::write(store.room_path(room), "{\"id\":\"r1\"}\n{\"id\":\"r2\"}\n").unwrap();
            let st = fs::metadata(store.room_path(room)).unwrap();
            let cur = crate::cursor::state(st.dev(), st.ino(), st.size(), None, None, false, 0, crate::cursor::Anchor::Unknown);
            let path = crate::cursor::cursor_path(&store, room, seat, None, false);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{}", Value::Object(cur))).unwrap();
            st.size()
        };
        crate::roster::rename(&store, "old", "new").unwrap();
        // After the rename the frozen beacon writes under OLD (its armed name), past everything.
        let end = cursor_at_end("ops", "old");
        let seen = seen_through(&store, "ops", "new").expect("the lineage's position reads for the new name");
        assert_eq!(seen.2, end, "the position the frozen beacon kept under the old name is the seat's own: {seen:?}");
        // And the other way: what a read under the new name wrote is the old-armed wait's own position too.
        let end = cursor_at_end("alerts", "new");
        let seen = seen_through(&store, "alerts", "old").expect("the new name's position reads for the old one");
        assert_eq!(seen.2, end, "a position under the new name is the renamed seat's own either way: {seen:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bundle_holds_plain_rows_and_never_the_owners_a_dm_or_an_ask() {
        let dir = std::env::temp_dir().join(format!("fleetd-bundle-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        crate::roster::join(&store, "alice", "ops").unwrap();
        let owner = crate::needs_act::owner_names(&store.settings())[0].clone();
        let plane = WakePlane::new();
        let mut req = test_wait_req("alice", "ops", true, Some("follow"));
        let put = |room: &str, id: &str, from: &str, text: &str| {
            use std::io::Write;
            let mut row = json!({"id": id, "ts": "2026-12-28T05:20:00Z", "from": from, "text": text, "addressees": [{"canonical": "alice", "raw": "alice"}]});
            // As fleetd-line writes a person's question from a room elsewhere.
            if from == crate::post::RELAY { row["foreign"] = json!({"service": "room", "author": "Mia", "channel": "shelf", "remote_id": "e1"}); }
            let mut file = fs::OpenOptions::new().create(true).append(true).open(store.room_path(room)).unwrap();
            writeln!(file, "{row}").unwrap();
            plane.notify_room(room);
        };
        let mut look = |bundle: crate::look::Bundle, hold_ms: u64| {
            req.hold_ms = hold_ms;
            let out = plane.wait_with_fence(&store, &req, crate::testwait::deadline(), None, None, Some(bundle)).unwrap();
            req.token = Some(out.token.clone());
            if let Some(ring) = out.ring.as_deref() { plane.rung(&store, "alice", ring).unwrap(); }
            out.line
        };
        let hour = crate::look::Bundle { every: 3600.0, flush: None, hook: false, inbox: false };
        let dm = crate::store::dm_room("alice");
        for (n, (room, from, text)) in [("ops", owner.as_str(), "@alice hm"), (dm.as_str(), "bob", "a word"), ("ops", "bob", "@alice [ASK] is it up?"), ("ops", "bob", "@alice [ANSWER] it is up [NO REPLY]"),
            (dm.as_str(), "bob", "[FYI] [ACT] look"), ("ops", crate::post::RELAY, "@alice From Mia, in shelf: is the lamp out?")].into_iter().enumerate() {
            let (plain, urgent) = (format!("aaaa0000000{n}"), format!("bbbb0000000{n}"));
            put("ops", &plain, "carol", "@alice the owner wrote, P0, urgent: a report");
            assert_eq!(look(hour, 0), None, "a plain row waits");
            put(room, &urgent, from, text);
            let first = look(hour, 5000).expect("it rings at once");
            assert!(first.contains(text.trim_start_matches("@alice ")) && !first.contains(&plain), "{first}");
            let held = look(hour, 5000).expect("the held row goes out behind it");
            assert!(held.contains("1 held rows") && held.contains(&format!("{plain} carol \"@alice the owner wrote, P0, urgent: a report\"")), "{held}");
        }
        for (n, text) in ["[FYI] it is up", "FYI, nothing to do: landed: a", "it is up [NO REPLY]"].into_iter().enumerate() {
            put(dm.as_str(), &format!("dddd0000000{n}"), "bob", text);
            assert_eq!(look(hour, 0), None, "a DM that wants nothing waits: {text}");
        }
        put(dm.as_str(), "eeee00000000", &owner, "[FYI] hm");
        assert!(look(hour, 5000).expect("the owner's rings").contains("hm"));
        assert!(look(hour, 5000).expect("behind it").contains("3 held rows"));
        let brief = crate::look::Bundle { every: 1e-9, flush: Some(crate::look::epoch_now()), hook: false, inbox: false };
        put("ops", "ffff00000000", "carol", "@alice landed, all green");
        for _ in 0..2 { assert_eq!(look(brief, 0), None, "a row that only tells wakes nobody"); }
        put("ops", "ffff00000001", "carol", "@alice which of the two is right?");
        let line = look(brief, 5000).expect("a question rings after its window");
        assert!(line.contains("ffff00000000") && line.contains("ffff00000001"), "both in one wake: {line}");
        for n in 0..40 { put("ops", &format!("cccc000000{n:02}"), "carol", "@alice a report, is it right?"); }
        assert_eq!(look(hour, 0), None);
        let ending = crate::look::Bundle { flush: Some(crate::look::epoch_now()), ..hour };
        let line = look(ending, 5000).expect("the watch is about to end");
        assert!(line.contains("40 held rows") && line.contains("cccc00000000 carol, cccc00000001 carol") && line.chars().count() < 500, "{line}");
        assert!(line.contains(" more: fleet chat read --dm"), "{line}");
        assert_eq!(look(ending, 0), None, "each row once");
        // An idle agent of fleet's own wait hears a question at once, tag or none, also right behind another wake (the question
        // of scripts/reboot-acceptance waited ten minutes after a power cut); a row that only tells still gathers.
        let idle = crate::look::Bundle { hook: true, ..hour };
        put("ops", "abab00000000", "carol", "@alice landed, all green");
        assert_eq!(look(idle, 0), None, "a row that only tells");
        // A chore of Fleet's keeper waits for company too, and comes with the next ring; one that tells of a red does not wait.
        put(dm.as_str(), "acac00000000", "bones", "@alice [ACT] 1 look owed (check in one turn): task/1");
        for _ in 0..2 { assert_eq!(look(idle, 0), None, "a chore opens no turn of its own"); }
        put(dm.as_str(), "acac00000001", "bones", "@alice [ACT] main is red, 11:02: a test of yours");
        let rang: Vec<String> = (0..3).filter_map(|_| look(idle, 500)).collect();
        assert!(rang[0].contains("main is red") && rang.iter().any(|line| line.contains("1 look owed")), "{rang:?}");
        for n in 1..3 {
            put("ops", &format!("abab0000000{n}"), "carol", &format!("@alice [STANDING] [reboot-acceptance {n}] Reply to me in this DM with exactly one line: ACK {n}"));
            assert!(look(idle, 5000).expect("it stands idle").contains(&format!("abab0000000{n}")));
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rows_a_rest_holds_all_ring_when_it_ends() {
        let dir = std::env::temp_dir().join(format!("fleetd-held-once-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        fs::write(dir.join("settings.json"), r#"{"beacon_doorbell.debounce_s": 0, "beacon_doorbell.min_gap_s": 0}"#).unwrap();
        for seat in ["alice", "bob"] { crate::roster::join(&store, seat, "main").unwrap(); }
        let plane = WakePlane::new();
        let mut req = WaitRequest {
            seat: "alice".into(), session: None, primary: "main".into(), ambient: false, follow: false, kind: None,
            token: None, release: None, hold_ms: 0, pid: None, start: None, rings_max: 64,
        };
        let mut n = 0;
        let mut post = |to: &str| {
            use std::io::Write;
            n += 1;
            let row = json!({"id": format!("{n:012x}"), "ts": "2026-12-23T23:00:00Z", "from": "lead", "text": format!("@{to} row {n}?")});
            let mut f = fs::OpenOptions::new().create(true).append(true).open(store.room_path("main")).unwrap();
            writeln!(f, "{row}").unwrap();
            plane.notify_room("main");
        };
        let mut wait = || {
            let out = plane.wait(&store, &req, Instant::now() + Duration::from_secs(5), None).unwrap();
            req.token = Some(out.token.clone());
            out
        };
        assert!(wait().timed_out);
        let rest = dir.join(".state/seat-rest/alice.json");
        fs::create_dir_all(rest.parent().unwrap()).unwrap();
        let now = crate::readop::now_epoch_f64();
        fs::write(&rest, json!({"v": 1, "seat": "alice", "by": "owner", "because": "pace", "at": now - 10.0, "until": now + 3600.0}).to_string()).unwrap();
        for _ in 0..20 { post("alice"); }
        assert!(wait().timed_out, "the rest holds them");
        for _ in 0..3 {
            post("bob");
            assert!(wait().timed_out);
        }
        post("alice");
        assert!(wait().timed_out);
        fs::remove_file(&rest).unwrap();
        let (mut out, mut rang) = (wait(), Vec::new());
        while let Some(ring) = out.ring.take() {
            rang.extend(out.rows.iter().filter_map(|r| r.id.clone()));
            assert_eq!(plane.rung(&store, "alice", &ring).unwrap(), 1);
            out = wait();
        }
        assert_eq!((rang.len(), rang.iter().collect::<BTreeSet<_>>().len()), (21, 21), "every held row rings, each once: {rang:?}");
        assert!(wait().rows.is_empty(), "what rang is not held");
        post("alice");
        assert_eq!(wait().rows.len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn one_seats_act_sends_no_other_seat_through_the_rooms() {
        let dir = std::env::temp_dir().join(format!("fleetd-seat-act-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        fs::write(dir.join("settings.json"), r#"{"beacon_doorbell.debounce_s": 0}"#).unwrap();
        for seat in ["alice", "bob"] { crate::roster::join(&store, seat, "main").unwrap(); }
        for n in 0..30 { fs::write(store.room_path(&format!("side-{n}")), "").unwrap(); }
        let plane = Arc::new(WakePlane::new());
        let watch = crate::wake::RoomWatch::new(&store.chat_dir, Arc::new(crate::wake::PlaneSink(Arc::clone(&plane))));
        assert!(watch.start());
        let mut token: BTreeMap<&str, String> = BTreeMap::new();
        let mut walked = |seat: &'static str| {
            let req = WaitRequest {
                seat: seat.into(), session: None, primary: "main".into(), ambient: false, follow: false, kind: None,
                token: token.get(seat).cloned(), release: None, hold_ms: 0, pid: None, start: None, rings_max: 64,
            };
            WALKED.with(|n| n.set(0));
            let out = plane.wait(&store, &req, Instant::now() + Duration::from_secs(5), Some(&watch)).unwrap();
            token.insert(seat, out.token.clone());
            (WALKED.with(std::cell::Cell::get), out.rows.len())
        };
        for seat in ["alice", "bob"] { assert!(walked(seat).0 > 30, "a first look reads every room"); }
        for _ in 0..50 { plane.notify_seat(BTreeSet::from(["bob".to_string()])); }
        assert_eq!(walked("alice").0, 0, "bob's acts are not hers");
        assert!(walked("bob").0 > 30, "his own act sends him through every room");
        let row = json!({"id": "00000000000a", "ts": "2026-12-23T23:00:00Z", "from": "lead", "text": "@alice now"});
        fs::write(store.room_path("side-7"), format!("{row}\n")).unwrap();
        plane.notify_room("side-7");
        plane.notify_seat(BTreeSet::from(["bob".to_string()]));
        assert_eq!(walked("alice").1, 1, "a row for her beside his act still rings");
        plane.notify();
        assert!(walked("alice").0 > 30, "a lost watch still sends everybody through every room");
        drop(watch);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn only_confirmed_ring_bodies_count_not_follow_pulls_holds_or_crops() {
        let dir = std::env::temp_dir().join(format!("fleetd-ring-whole-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        let plane = WakePlane::new();
        let names = BTreeSet::from(["alice".to_string()]);
        let mut scan = UnreadScan::default();
        let mut log = String::new();
        for (i, text) in ["held", "first", "second", &"x ".repeat(2048)].iter().enumerate() {
            let row = json!({"from":"bob", "text":format!("@alice {text}"), "id":format!("{i:012x}")});
            log.push_str(&format!("{row}\n"));
            scan.room_rows.push(("ops".into(), row.as_object().unwrap().clone()));
            scan.found.push(([1, 2, i as u64 + 1], 0));
        }
        fs::write(store.room_path("ops"), log).unwrap();
        // A row in the owner's name leads a follower's ring with no origin to prove it.
        let his = json!({"from": crate::needs_act::owner_names(&store.settings())[0], "text": "hm"});
        let rows = [scan.room_rows[0].clone(), ("ops".into(), his.as_object().unwrap().clone())];
        assert_eq!(follow_lead_index(&rows, &store.settings()), 1);
        // Fleet's own hook names the owner's row alone: his words come from the prompt's hook, as his.
        let mut his = his.as_object().unwrap().clone();
        his.extend([("id".into(), json!("0000000000dd")), ("text".into(), json!("sell it")), ("origin".into(), json!(crate::needs_act::PHONE_ORIGIN))]);
        let scanned = UnreadScan { room_rows: vec![scan.room_rows[0].clone(), ("ops".into(), his)], ..Default::default() };
        let hooked = crate::look::Bundle { every: 600.0, flush: None, hook: true, inbox: true };
        let ring = format_ring_line(&store, "alice", &names, &scanned, false, Some(hooked)).remove(0);
        assert!(!ring.line.contains("sell it") && ring.line.contains("chat read --id 0000000000dd") && ring.whole["ops"] == ["000000000000"], "{}", ring.line);
        scan.set_aside(&BTreeSet::from(["ops|1|2|1".into()]));
        let huge = json!({"from":"bob", "text":format!("@alice {}", "x ".repeat(ONCE_ROW_BYTES / 2 + 256)), "id":"0000000000dd"});
        scan.room_rows.push(("ops".into(), huge.as_object().unwrap().clone()));
        scan.found.push(([1, 2, 99], 0));
        let all = format_ring_line(&store, "alice", &names, &scan, false, None).remove(0).whole;
        scan.room_rows.pop();
        scan.found.pop();
        assert_eq!(all["ops"], ["000000000001", "000000000002", "000000000003"]);
        let long = json!({"from": "bob", "text": format!("@alice {}", "x ".repeat(1500)), "id": "0000000000cc"});
        let once = UnreadScan { room_rows: vec![("ops".into(), long.as_object().unwrap().clone())], ..Default::default() };
        assert_eq!(format_ring_line(&store, "alice", &names, &once, false, None).remove(0).whole["ops"], ["0000000000cc"]);
        // A follower gets the long row too, over further events. Its room's cursor moves with the last row of the room,
        // so a watch that ends between two events rings the rest again, and each row is said whole only once it is out.
        let events = format_ring_line(&store, "alice", &names, &scan, true, None);
        assert!(events.len() == 3 && events.iter().all(|e| !e.line.contains("waiting")), "{}", events.len());
        assert!(events[0].line.contains("@alice first") && events[0].line.contains("@alice second"), "{}", events[0].line);
        assert!(events[2].line.starts_with("[fleet chat 00000000") && events[2].line.contains("the rest of that row"), "{}", events[2].line);
        let at = OfferedPos { dev: 1, ino: 2, off: 3, ct: None, rid: None, anchor: None, skip: None };
        // A stop between events in different rooms: only the first room has advanced,
        // and its owed row must already be in the file a rollback reads.
        let rows = [("west".to_string(), scan.room_rows[0].1.clone()), ("east".to_string(), scan.room_rows[1].1.clone())];
        let lines = (0..2).map(|i| Event { line: "line".into(), done: vec![i], whole: BTreeMap::new() }).collect();
        let positions = rows.iter().map(|(room, _)| (room.clone(), at.clone())).collect();
        let mut st = crate::doorbell::DoorbellState::default();
        for (room, row) in &rows {
            st.unrung.push(json!({"room":room,"key":room,"kind":"addressed","owner":false,"id":row["id"],"at":[1,2,3]}).as_object().unwrap().clone());
        }
        let bell = crate::doorbell::offer(&store, &store.settings(), &mut st, "ann", "direct", None).0;
        crate::doorbell::save_look(&store, "ann", &st, crate::statkey::ABSENT).unwrap();
        let parts = ring_offers("ann", None, lines, &rows, positions, Some(bell));
        for (i, (_, part)) in parts.into_iter().enumerate() {
            assert_eq!(part.partial, i == 0);
            assert_eq!(part.positions.len(), 1);
            let rooms = part.partial.then(|| part.positions.keys().map(String::as_str).collect());
            let how = rooms.map_or(crate::look::Confirmation::Last, crate::look::Confirmation::Rooms);
            assert!(crate::look::confirm(&store, "ann", part.bell.as_deref().unwrap(), 10.0, how).unwrap());
            let disk: Value = serde_json::from_slice(&fs::read(crate::doorbell::state_path(&store, "ann")).unwrap()).unwrap();
            assert_eq!(disk["owed"].as_array().unwrap().len(), i + 1);
            assert_eq!(disk["owed"][i]["room"], rows[i].0);
            assert_eq!(disk["unrung"].as_array().unwrap().len(), 1 - i);
        }
        let offers = ring_offers("alice", None, events, &scan.room_rows, BTreeMap::from([("ops".into(), at)]), Some("bell".into()));
        assert_eq!(offers.iter().map(|(_, r)| (r.positions.len(), r.bell.is_some(), r.delivered.len())).collect::<Vec<_>>(),
            [(0, false, 2), (0, false, 0), (1, true, 1)]);
        assert_eq!(offers.iter().map(|(_, r)| r.whole.get("ops").map_or(0, Vec::len)).collect::<Vec<_>>(), [2, 0, 1]);
        let ring = PendingRing { seat_lower: "alice".into(), session: None, positions: scan.positions, whole: all,
            seq: 0, at: None, bell: None, partial: false, delivered: vec![("ops".into(), "000000000001".into())], follow: false, hook: false };
        let mut saved = serde_json::to_value(&ring).unwrap();
        plane.state.lock().unwrap().hold("offer".into(), serde_json::from_value(saved.clone()).unwrap(), 3);
        saved.as_object_mut().unwrap().remove("whole");
        assert!(serde_json::from_value::<PendingRing>(saved).unwrap().whole.is_empty());
        let reply = json!({"from":"alice", "text":"@bob done"});
        let shown = || crate::delivery::shown_answers(&store, "ops", reply.as_object().unwrap()).unwrap();
        assert!(plane.rung(&store, "eve", "offer").is_err());
        assert_eq!(shown(), json!([]));
        // Confirm the same body first as a helper. Moving its wake cursor must
        // not give a later plain mention evidence that the parent saw the ask.
        crate::delivery::mark_delegate(&store, "helper-session").unwrap();
        let delegated = PendingRing { session: Some("helper-session".into()), ..ring };
        plane.state.lock().unwrap().hold("helper".into(), delegated, 3);
        assert_eq!(plane.rung(&store, "alice", "helper").unwrap(), 1);
        assert_eq!(shown(), json!([]), "helper ring must not count as a parent delivery");
        assert_eq!(plane.rung(&store, "alice", "offer").unwrap(), 1);
        assert_eq!(shown(), json!(["000000000001", "000000000002", "000000000003"]), "each row the ring showed whole, and not the cropped one it left out");
        // A follower's wait, as the watch asks it: the row past one event comes by itself, and a watch that ends between the
        // two events leaves both new, so the next watch brings them again and nothing is lost.
        fs::write(dir.join("settings.json"), r#"{"beacon_doorbell.debounce_s": 0}"#).unwrap();
        let store = ChatStore::new(dir.join("follow"), &dir);
        store.ensure_dirs().unwrap();
        crate::roster::join(&store, "carol", "main").unwrap();
        let rows: String = ["0000000000a1", "0000000000b2"].iter().map(|id| {
            format!("{}\n", json!({"id": id, "ts": "2026-12-28T12:00:00Z", "from": "bob", "text": format!("@carol {id} {}", "w ".repeat(900))}))
        }).collect();
        fs::write(store.room_path("main"), rows).unwrap();
        let plane = WakePlane::new();
        let ask = |token: Option<String>| {
            let req = WaitRequest {
                seat: "carol".into(), session: None, primary: "main".into(), ambient: false, follow: true, kind: None,
                token, release: None, hold_ms: 1, pid: None, start: None, rings_max: 8,
            };
            let out = plane.wait(&store, &req, Instant::now() + Duration::from_secs(5), None).unwrap();
            let line = out.line.unwrap_or_default();
            if let Some(ring) = &out.ring { plane.rung(&store, "carol", ring).unwrap(); }
            (out.token, ["0000000000a1", "0000000000b2"].map(|id| line.contains(&format!("@carol {id}"))), line)
        };
        let (_, first, line) = ask(None);
        assert_eq!(first, [true, false], "{line}");
        // The first event was confirmed, but the room's mark still stands before both rows. The waiting one-shot
        // must not print them between the two events. A fresh retry, by contrast, can recover an abandoned watch.
        let once = test_wait_req("carol", "main", false, Some("once"));
        {
            let guard = plane.state.lock().unwrap();
            assert!(guard.taken(0, "carol", &once, true), "a follower still has an event to print");
            assert!(!guard.taken(0, "carol", &once, false));
        }
        // That watch ended here. The next one has no token.
        let (token, again, line) = ask(None);
        assert_eq!(again, [true, false], "{line}");
        let asked = Instant::now();
        let (token, rest, line) = ask(Some(token));
        assert!(rest == [false, true] && asked.elapsed() >= Duration::from_millis(900), "{line}");
        let (_, none, line) = ask(Some(token));
        assert_eq!(none, [false, false], "{line}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wait_bounds_how_many_written_rooms_the_plane_remembers() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-answer-rooms-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let store = ChatStore::new(dir.join("chat"), &dir);
        let plane = WakePlane::new();
        for n in 0..5 { plane.notify_room(&format!("before-{n}")); }
        assert_eq!(plane.state.lock().unwrap().written.len(), 5, "the shipped count holds more than 5");
        plane.state.lock().unwrap().answer_rooms = 2;
        let req = WaitRequest {
            seat: "alice".into(), session: None, primary: "main".into(), ambient: false, follow: false, kind: None,
            token: None, release: None, hold_ms: 1, pid: None, start: None, rings_max: 8,
        };
        plane.wait(&store, &req, Instant::now() + Duration::from_millis(400), None).unwrap();
        plane.notify_room("after");
        let guard = plane.state.lock().unwrap();
        assert_eq!(guard.written.iter().map(|(_, r)| r.as_str()).collect::<Vec<_>>(), ["before-4", "after"]);
        assert_eq!(guard.forgot, 4, "a token older than what is remembered must read every room");
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_ring_map_is_bounded_and_an_evicted_ring_is_reported() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-rings-{}",
            crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())
        ));
        let store = ChatStore::new(dir.join("chat"), &dir);
        let plane = WakePlane::new();
        {
            let mut guard = plane.state.lock().unwrap();
            for n in 0..5 {
                let ring = PendingRing {
                    seat_lower: "alice".into(),
                    session: None,
                    positions: BTreeMap::new(),
                    whole: BTreeMap::new(),
                    seq: 0, at: None,
                    bell: None,
                    partial: false,
                    delivered: Vec::new(), follow: false, hook: false,
                };
                guard.hold(format!("ring:{n}"), ring, 3);
            }
            assert_eq!(
                guard.rings.len(),
                3,
                "the plane holds at most rings_max unrung rings"
            );
            assert!(
                guard.rings.contains_key("ring:4") && !guard.rings.contains_key("ring:0"),
                "the oldest go first"
            );
        }
        let err = plane.rung(&store, "alice", "ring:0").unwrap_err();
        assert!(
            err.to_string().contains("evicted"),
            "an evicted ring is reported: {err}"
        );
        assert!(
            plane.rung(&store, "bob", "ring:0").is_ok_and(|n| n == 0),
            "another seat learns nothing of it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TOOTH 3 (POSITIVE CONTROL for a gate-like check): `caught_up`'s per-room skip is a gate, so prove it OPENS as well as
    /// closes. On the first call the cursor is behind the file, so the room moves and one row is counted; on an identical
    /// second call (nothing written) the skip closes it and the pass is empty. A gate that only ever closes would pass the
    /// second assertion alone.
    #[test]
    fn tooth3_caught_up_gate_opens_then_closes() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-gate-{}",
            crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())
        ));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        let room = "ops";
        let row = json!({"id": "abcd0001", "ts": "2026-12-03T01:00:00Z", "from": "alice", "text": "hello", "to": ["bob"]});
        let mut body = serde_json::to_vec(&row).unwrap();
        body.push(b'\n');
        std::fs::write(store.room_path(room), &body).unwrap();

        let first = caught_up(&store, "bob", None, Some(room)).unwrap();
        let first_line = first.lines[0].as_str();
        assert!(
            first_line.contains("caught up bob in 1 room:"),
            "the gate OPENED for a cursor behind the file: {:?}",
            first.lines
        );
        assert!(
            first_line.contains("passed over 0 rows") && !first_line.contains("at least"),
            "an absent cursor counts no rows and hits no cap, so it claims neither: {:?}",
            first.lines
        );
        assert!(
            first.lines.iter().any(|l| l.contains("no earlier position in: ops")),
            "the room with no old position says its rows went uncounted, not the byte cap's line: {:?}",
            first.lines
        );

        // Now write the cursor at the file's end so the skip's own condition holds, then a repeat must skip.
        {
            let _held = crate::cursor::moving(&store, room, "bob", None).unwrap();
            let end = crate::wake::baseline(&store, room, false, None).unwrap();
            crate::cursor::commit(&store, room, "bob", None, Some(end.clone()), Some(end)).unwrap();
        }
        let second = caught_up(&store, "bob", None, Some(room)).unwrap();
        assert_eq!(second.rc, 0);
        assert!(
            second.lines[0]
                .as_str()
                .contains("caught up bob in 1 room: passed over 0 rows"),
            "the gate CLOSED on an unchanged room: {:?}",
            second.lines
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reap_stale_retires_live_drops_dead_or_reused_and_bounds_marks() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-reap-stale-{}",
            crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())
        ));
        let proc_root = dir.join("proc");
        let plant = |pid: u64, start: u64| {
            let p = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("stat"),
                format!("{pid} (fleet) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0\n"),
            )
            .unwrap();
        };
        plant(51001, 9001); // live matching incarnation
        plant(51002, 9999); // pid reused with a different start time
        // 51003 absent -> dead process
        plant(51004, 9004); // live current session

        let plane = WakePlane::new();
        {
            let mut g = plane.state.lock().unwrap();
            for (wid, seat, sess, kind, pid, start) in [
                (1_u64, "alice", "s-old", Some("once"), 51001_u64, 9001_u64),
                (2, "alice", "s-old", Some("follow"), 51002, 9002),
                (3, "alice", "s-old", Some("once"), 51003, 9003),
                (4, "alice", "s-cur", Some("once"), 51004, 9004),
                (5, "bob", "s-old", Some("once"), 51005, 9005),
            ] {
                g.waiters.insert(
                    wid,
                    ParkedWaiter {
                        seat_lower: seat.to_owned(),
                        session: Some(sess.to_owned()),
                        kind: kind.map(str::to_owned),
                        room: "main".to_owned(),
                        ambient: false,
                        pid: Some(pid),
                        start: Some(start),
                        retired: false,
                        carry_release: None, front: true, hook: false,
                    },
                );
            }
        }
        assert_eq!(plane.parked_seats(), vec!["alice".to_owned(), "bob".to_owned()]);

        let former = BTreeSet::from(["s-old".to_owned()]);
        let reaped = plane.reap_stale("alice", &former, &proc_root);
        assert_eq!(reaped, vec![(Some("once".to_owned()), "main".to_owned(), false, 51001)]);

        {
            let mut g = plane.state.lock().unwrap();
            assert!(g.waiters[&1].retired, "live former waiter must be retired");
            assert!(g.waiters[&2].retired, "reused-pid former waiter must be dropped");
            assert!(g.waiters[&3].retired, "dead former waiter must be dropped");
            assert!(!g.waiters[&4].retired, "current-session waiter must stand");
            assert!(!g.waiters[&5].retired, "other seat's waiter must stand");

            assert!(g.is_reaped("alice", &Some("once".to_owned()), Some(51001), Some(9001)));
            assert!(!g.is_reaped("alice", &Some("once".to_owned()), Some(51001), Some(9002)));
            assert!(!g.is_reaped("alice", &Some("follow".to_owned()), Some(51002), Some(9002)));
            assert!(!g.is_reaped("alice", &Some("once".to_owned()), Some(51003), Some(9003)));

            // A new incarnation wearing the reaped pid clears the stale mark.
            g.clear_stale_reap_mark("alice", &Some("once".to_owned()), Some(51001), Some(9099));
            assert!(!g.is_reaped("alice", &Some("once".to_owned()), Some(51001), Some(9001)));

            // Reap mark table stays bounded at MAX_REAP_MARKS, evicting oldest first.
            for i in 0..(MAX_REAP_MARKS as u64 + 16) {
                g.mark_reaped("alice".to_owned(), Some("once".to_owned()), 60000 + i, Some(i));
            }
            assert_eq!(g.reaped.len(), MAX_REAP_MARKS);
            assert!(!g.is_reaped("alice", &Some("once".to_owned()), Some(60000), Some(0)));
            assert!(g.is_reaped("alice", &Some("once".to_owned()), Some(60000 + MAX_REAP_MARKS as u64 + 15), Some(MAX_REAP_MARKS as u64 + 15)));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_seats_bounded_under_churn_preserves_active_waiters() {
        let plane = WakePlane::new();
        let now = crate::readop::now_epoch_f64();

        // Park one active waiter for `active-seat` and record its arm + carry so we prove
        // sustained churn past MAX_WAKE_SEAT_MAP NEVER evicts an active parked waiter.
        {
            let mut g = plane.state.lock().unwrap();
            g.waiters.insert(
                1,
                ParkedWaiter {
                    seat_lower: "active-seat".into(),
                    session: Some("sess-active".into()),
                    kind: Some("once".into()),
                    room: "main".into(),
                    ambient: false,
                    pid: Some(4242),
                    start: Some(100),
                    retired: false,
                    carry_release: None, front: true, hook: false,
                },
            );
            g.arm_seq = 1;
            g.record_arm("active-seat".into(), Some("once".into()), 1, now);
            g.record_carried("active-seat".into(), "rel-live".into(), now);
        }

        // Churn MAX_WAKE_SEAT_MAP + 500 distinct inactive seats through armed, retired_gen, and carried.
        let churn = MAX_WAKE_SEAT_MAP + 500;
        {
            let mut g = plane.state.lock().unwrap();
            for i in 0..churn {
                let seat = format!("ephemeral-{i:05}");
                g.arm_seq = g.arm_seq.saturating_add(1);
                let mark = g.arm_seq;
                g.record_arm(seat.clone(), Some("once".into()), mark, now);
                g.generation = g.generation.saturating_add(1);
                let gen = g.generation;
                g.record_retired(seat.clone(), gen, now);
                g.record_carried(seat, format!("rel-{i:05}"), now);
            }
            assert_eq!(g.armed.len(), MAX_WAKE_SEAT_MAP);
            assert_eq!(g.armed_at.len(), MAX_WAKE_SEAT_MAP);
            assert_eq!(g.retired_gen.len(), MAX_WAKE_SEAT_MAP);
            assert_eq!(g.carried.len(), MAX_WAKE_SEAT_MAP);

            // Active parked waiter must survive intact despite having the oldest arm_seq / carry_seq!
            assert!(g.is_current("active-seat", &Some("once".into()), 1));
            assert_eq!(g.moved_to("active-seat", Some("rel-old"), 999), Some("rel-live".into()));
            // Oldest inactive seats were evicted; newest survive.
            assert!(!g.armed.contains_key(&("ephemeral-00000".into(), Some("once".into()))));
            assert!(g.armed.contains_key(&(format!("ephemeral-{:05}", churn - 1), Some("once".into()))));
            assert!(!g.retired_gen.contains_key("ephemeral-00000"));
            assert!(g.retired_gen.contains_key(&format!("ephemeral-{:05}", churn - 1)));
            assert!(!g.carried.contains_key("ephemeral-00000"));
            assert!(g.carried.contains_key(&format!("ephemeral-{:05}", churn - 1)));
        }

        // Active seat's waiter_epoch and newest seat's waiter_epoch both resolve accurately.
        assert!(plane.waiter_epoch("active-seat").is_some());
        assert!(plane.waiter_epoch(&format!("ephemeral-{:05}", churn - 1)).is_some());
        assert!(plane.waiter_epoch("ephemeral-00000").is_none());
    }

    #[test]
    fn wake_seats_idle_ttl_reaps_stale_inactive_seats() {
        let plane = WakePlane::new();
        let now = crate::readop::now_epoch_f64();
        let stale = now - WAKE_SEAT_IDLE_TTL_S - 60.0;

        {
            let mut g = plane.state.lock().unwrap();
            // Stale inactive seat across all 3 maps -> must be reaped by the sweep.
            g.armed.insert(("stale-seat".into(), Some("once".into())), 1);
            g.armed_at.insert(("stale-seat".into(), Some("once".into())), stale);
            g.retired_gen.insert("stale-seat".into(), (1, stale));
            g.carried.insert(
                "stale-seat".into(),
                CarriedEntry { release: "rel-old".into(), seq: 1, at: stale },
            );

            // Stale but actively parked waiter -> must NOT be reaped!
            g.waiters.insert(
                7,
                ParkedWaiter {
                    seat_lower: "parked-long".into(),
                    session: None,
                    kind: Some("once".into()),
                    room: "main".into(),
                    ambient: false,
                    pid: None,
                    start: None,
                    retired: false,
                    carry_release: None, front: true, hook: false,
                },
            );
            g.armed.insert(("parked-long".into(), Some("once".into())), 2);
            g.armed_at.insert(("parked-long".into(), Some("once".into())), stale);
            g.carried.insert(
                "parked-long".into(),
                CarriedEntry { release: "rel-parked".into(), seq: 2, at: stale },
            );

            // Fresh inactive seat -> must remain intact (waiter_epoch / fresh_evidence preserved).
            g.armed.insert(("fresh-seat".into(), Some("once".into())), 3);
            g.armed_at.insert(("fresh-seat".into(), Some("once".into())), now);
            g.retired_gen.insert("fresh-seat".into(), (3, now));
            g.carried.insert(
                "fresh-seat".into(),
                CarriedEntry { release: "rel-fresh".into(), seq: 3, at: now },
            );
        }

        plane.sweep_idle();
        // Left: parked-long (armed, carried) and fresh-seat (armed, retired, carried).
        {
            let g = plane.state.lock().unwrap();
            assert_eq!((g.armed.len(), g.retired_gen.len(), g.carried.len()), (2, 1, 2));
        }
        assert!(plane.waiter_epoch("stale-seat").is_none());
        assert!(plane.waiter_epoch("parked-long").is_some());
        assert!(plane.waiter_epoch("fresh-seat").is_some());
    }

    #[test]
    fn passed_refuses_symlinked_room_file_wave6() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-wait-w6-{}",
            crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())
        ));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        let real_room = dir.join("real-ops.jsonl");
        let body = format!(
            "{}\n",
            json!({"id": "bb0000000001", "ts": "2026-12-17T00:00:00Z", "from": "alice", "text": "hello"})
        );
        fs::write(&real_room, &body).unwrap();
        let link = store.room_path("ops");
        std::os::unix::fs::symlink(&real_room, &link).unwrap();
        let st = fs::metadata(&link).unwrap();
        let cur = json!({"dev": st.dev(), "ino": st.ino(), "off": 0})
            .as_object()
            .unwrap()
            .clone();
        let end = json!({"dev": st.dev(), "ino": st.ino(), "off": st.len()})
            .as_object()
            .unwrap()
            .clone();
        let (by, addressed, complete, _) = passed(
            &store,
            "ops",
            Some(&cur),
            &end,
            "bob",
            &crate::deliverable::Scope::default(),
        );
        assert!(
            !complete && by.is_empty() && addressed == 0,
            "passed must refuse a symlinked room file fail-closed: by={by:?} addressed={addressed} complete={complete}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ambient_machine_dm_row_does_not_wake_waiter_while_non_ambient_does() {
        let tag = crypto::hex_encode(&crypto::random_bytes::<6>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-wait-ambient-dm-{tag}"));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        let seed = crate::machinekey::ensure(&store.global_dir).unwrap();
        crate::roster::join(&store, "alice", "ops").unwrap();
        let dm = crate::store::dm_room("alice");
        let plane = WakePlane::new();
        let mut req = test_wait_req("alice", "ops", false, None);
        let arm = plane.wait(&store, &req, Instant::now() + Duration::from_millis(50), None).unwrap();
        assert!(arm.timed_out);
        req.token = Some(arm.token);

        crate::post::machine_row_sealed(
            &store,
            &dm,
            "bones",
            "recovery: obligation stack/hub/100 is overdue (layer 1 hub broken)",
            Some(&seed),
            Some("recovery/stack/hub/100"),
            None,
            true,
        )
        .unwrap();
        plane.notify_room(&dm);
        let quiet = plane.wait(&store, &req, Instant::now() + Duration::from_millis(120), None).unwrap();
        assert!(
            quiet.timed_out && quiet.rows.is_empty(),
            "ambient:true recovery row in DM lane must not wake waiter: {quiet:?}"
        );
        req.token = Some(quiet.token);

        crate::post::machine_row(
            &store,
            &dm,
            "bones",
            "recovery: obligation stack/routes/200 is overdue (first ring never delivered)",
            Some(&seed),
            Some("recovery/stack/routes/200"),
        )
        .unwrap();
        plane.notify_room(&dm);
        // Waits for the row itself; the limit is the one wait for an event, not two seconds of a crowded box.
        let woke = plane.wait(&store, &req, crate::testwait::deadline(), None).unwrap();
        assert!(
            !woke.timed_out && woke.rows.len() == 1,
            "non-ambient recovery row must still wake waiter: {woke:?}"
        );
        assert!(woke.rows[0].text.as_deref().unwrap_or("").contains("stack/routes/200"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_progress_lru_evicts_unparked_first_and_never_clears_whole() {
        let mut st = WakeState::default();
        st.waiters.insert(
            1,
            ParkedWaiter {
                seat_lower: "alice".into(),
                session: Some("s-live".into()),
                kind: None,
                room: "main".into(),
                ambient: false,
                pid: None,
                start: None,
                retired: false,
                carry_release: None, front: true, hook: false,
            },
        );
        let mk = |off: u64| Some(ScanProgress { dev: 1, ino: 2, off, ct: None, rid: None, skip: None });
        let live: HeldKey = ("alice".into(), Some("s-live".into()), false);
        let (dead, old): (HeldKey, HeldKey) = (("bob".into(), Some("s-dead".into()), false), ("alice".into(), Some("s-old".into()), false));
        // The parked seat is the longest unused; the room past the cap still takes the oldest seat nobody waits for, whole.
        for (key, room) in [(&live, "r1"), (&live, "r2"), (&dead, "r1"), (&old, "r3"), (&old, "r4")] {
            st.set_scan_progress(key, BTreeMap::from([(room.to_string(), mk(100))]), 4);
        }
        assert_eq!(st.scan_progress.keys().collect::<Vec<_>>(), [&live, &old]);
        assert_eq!(st.scan_progress[&live].1.len(), 2);
    }

    /// danger: reached-people: scan_unread_for_wait and delivery::owed eagerly read multi-megabyte .ack.jsonl tails even when no new room row is addressed to the waiting seat
    #[test]
    fn wait_and_delivery_skip_ack_tail_read_when_no_row_addresses_seat() {
        let dir = std::env::temp_dir().join(format!("chat-lazy-ack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let chat_dir = dir.join("chat");
        fs::create_dir_all(&chat_dir).unwrap();
        let store = ChatStore::new(&chat_dir, &dir);
        let room = "busy-room";
        let seat = "our-seat";
        let sess = "sess1234";

        // Build a ~1.2 MiB ack file so an eager ack_map_shared / ack_view_compact read is unmistakable.
        let mut ack_buf = String::with_capacity(1_300_000);
        let pad = "a".repeat(90);
        for i in 0..7500usize {
            let row = json!({
                "ts": "2026-12-25T09:00:00Z", "seat": "other-seat",
                "row": format!("old-row-{i:05}"), "state": "done", "session": "other123", "note": pad
            });
            ack_buf.push_str(&row.to_string());
            ack_buf.push('\n');
        }
        let acked_id = "acked-for-us-1";
        ack_buf.push_str(&json!({
            "ts": "2026-12-25T10:00:30Z", "seat": seat,
            "row": acked_id, "state": "done", "session": sess
        }).to_string());
        ack_buf.push('\n');
        let ack_path = store.ack_path(room);
        fs::create_dir_all(ack_path.parent().unwrap()).unwrap();
        fs::write(&ack_path, &ack_buf).unwrap();

        // One new room row addressed only to peer-b (not our-seat).
        let unaddressed = json!({
            "v": 1, "id": "peer-only-1", "ts": "2026-12-25T10:00:00Z",
            "from": "peer-a", "to": "peer-b", "text": "[FYI] @peer-b unrelated update"
        });
        fs::write(store.room_path(room), format!("{unaddressed}\n")).unwrap();
        let meta = fs::metadata(store.room_path(room)).unwrap();
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        let cur = Value::Object(crate::cursor::state(dev, ino, 0, None, None, false, 0, crate::cursor::Anchor::Start));
        let cp0 = crate::cursor::cursor_path(&store, room, seat, Some(sess), false);
        let cp1 = crate::cursor::cursor_path(&store, room, seat, Some(sess), true);
        fs::create_dir_all(cp0.parent().unwrap()).unwrap();
        std::fs::write(&cp0, format!("{cur}\n")).unwrap();
        std::fs::write(&cp1, format!("{cur}\n")).unwrap();

        let my_names: BTreeSet<String> = [seat.to_string()].into_iter().collect();
        let hint: BTreeSet<String> = [room.to_string()].into_iter().collect();
        let scope = crate::delivery::seat_scope(&store, seat);
        let settings = store.settings().snapshot();
        let law = crate::needs_act::Law::of(&settings);

        let mark = fleetd_infra::proc::thread_read_mark();
        let scan = scan_unread_for_wait(
            &store, seat, Some(sess), room, &my_names, false, Some(&hint), &BTreeMap::new(), None, None, false,
        ).unwrap();
        let owed = crate::delivery::owed(&store, &law, room, seat, Some(sess), &scope).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("thread_read_delta");

        assert!(scan.rows.is_empty(), "unrelated row must not ring our-seat");
        assert!(owed.is_empty(), "unrelated row must not be owed to our-seat");

        // Now append a row addressed to our-seat that IS already acked in .ack.jsonl: both paths must load acks and suppress it.
        let addressed_acked = json!({
            "v": 1, "id": acked_id, "ts": "2026-12-25T10:01:00Z",
            "from": "peer-a", "to": seat, "text": format!("[ACT] @{seat} already handled")
        });
        let mut f = fs::OpenOptions::new().append(true).open(store.room_path(room)).unwrap();
        use std::io::Write as _;
        writeln!(f, "{addressed_acked}").unwrap();
        let scan2 = scan_unread_for_wait(
            &store, seat, Some(sess), room, &my_names, false, Some(&hint), &BTreeMap::new(), None, None, false,
        ).unwrap();
        let owed2 = crate::delivery::owed(&store, &law, room, seat, Some(sess), &scope).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(scan2.rows.is_empty(), "acked row addressed to our-seat must still be suppressed by scan_unread_for_wait");
        assert!(owed2.is_empty(), "acked row addressed to our-seat must still be suppressed by delivery::owed");
        assert!(
            delta < 64 * 1024,
            "wait + delivery over non-addressed room row must skip reading 1.2 MiB .ack.jsonl (< 64 KiB), read {delta} B"
        );
    }

    #[test]
    fn one_shot_wait_delivers_long_and_held_rows_whole_without_monitor_bundle_clip() {
        let dir = std::env::temp_dir().join(format!("fleetd-once-whole-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        crate::roster::join(&store, "neon", "ops").unwrap();
        let plane = WakePlane::new();
        let mut req = test_wait_req("neon", "ops", false, Some("once"));
        let long_body = format!("@neon HEAD_MARK {} TAIL_MARK", "x".repeat(5200));
        let held_body = format!("@neon HELD_HEAD {} HELD_TAIL", "y".repeat(700));
        let mut f = fs::OpenOptions::new().create(true).append(true).open(store.room_path("ops")).unwrap();
        use std::io::Write as _;
        writeln!(f, "{}", json!({"id": "aaaa00000001", "ts": "2027-01-01T12:00:00Z", "from": "bob", "text": held_body, "addressees": [{"canonical": "neon", "raw": "neon"}]})).unwrap();
        writeln!(f, "{}", json!({"id": "aaaa00000002", "ts": "2027-01-01T12:00:01Z", "from": "bob", "text": format!("[ACT] {long_body}"), "addressees": [{"canonical": "neon", "raw": "neon"}]})).unwrap();
        req.hold_ms = 0;
        let bundle = crate::look::Bundle { every: 3600.0, flush: None, hook: false, inbox: false };
        let out = plane.wait_with_fence(&store, &req, crate::testwait::deadline(), None, None, Some(bundle)).unwrap();
        let line = out.line.expect("one-shot wait must ring");
        assert!(line.contains("HEAD_MARK") && line.contains("TAIL_MARK"), "5.2 KB row must arrive whole: {line}");
        assert!(line.contains("HELD_HEAD") && line.contains("HELD_TAIL"), "held row on !follow must arrive whole, not 480-char bundle_event: {line}");
        assert!(!line.contains("held rows, read with"), "one-shot wait must not emit Claude Monitor bundle_event: {line}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_idle_returns_immediately_when_idle_and_wakes_on_notify_idle_when_busy() {
        let dir = std::env::temp_dir().join(format!("fleetd-wait-idle-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        let now = crate::readop::now_epoch_f64();
        let sess = "sess-idle-watch";
        let roster = json!({"worker": {"seat": "worker", "session": sess}});
        fs::write(store.chat_dir.join(".roster.json"), roster.to_string()).unwrap();
        let cdir = store.fleet_global().join(".state").join("reflex-state").join(sess);
        fs::create_dir_all(&cdir).unwrap();
        // Idle: turn-ended-at is newer than call-at.
        fs::write(cdir.join("counters.json"), json!({"call-at": now - 40.0, "turn-ended-at": now - 10.0}).to_string()).unwrap();
        let plane = WakePlane::new();
        let got = plane.wait_idle(&store, "worker", 5_000, Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(got.idle && got.line.contains("worker is idle"), "{got:?}");

        // Busy: call-at is newer than turn-ended-at -> hold_ms 0 returns idle=false.
        fs::write(cdir.join("counters.json"), json!({"call-at": now - 5.0, "turn-opened-at": now - 20.0, "turn-ended-at": now - 900.0}).to_string()).unwrap();
        let busy = plane.wait_idle(&store, "worker", 0, Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(!busy.idle, "mid-turn seat must not report idle: {busy:?}");

        // Wakes immediately when notify_idle fires from another thread (simulating settle::turn_close).
        std::thread::scope(|s| {
            let h = s.spawn(|| plane.wait_idle(&store, "worker", 10_000, Instant::now() + Duration::from_secs(10)).unwrap());
            crate::testwait::until("idle wait parked", || {
                plane.state.lock().unwrap().idle_waiters.get("worker").copied().unwrap_or(0) > 0
            });
            plane.notify_idle("worker");
            let woke = h.join().unwrap();
            assert!(woke.idle && woke.line.contains("worker is idle"), "{woke:?}");
        });
        let _ = fs::remove_dir_all(&dir);
    }
}
