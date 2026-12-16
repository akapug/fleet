//! The beacon's look: one pass of a seat's doorbell over the rows a `chat.wait` found (gen3 `fleetd/chatread/wake.py`
//! `look` :1441-1522, with `wall_reset_at` :1408, `_rest_aside` :1525 and `turn_running` :1535).
//!
//! The scan (`wait.rs` `scan_unread_for_wait`) says WHICH rows are unread; the look says WHETHER they ring now. Every row
//! the scan found is recorded into the seat's doorbell state (`doorbell::record`), then, in gen3's order:
//! - a seat inside a live wall episode bound to this session holds every row until its reset (`wall_reset_at`);
//! - a RESTING seat sets aside every row its rest does not admit (`doorbell::rest_aside`), so only the owner's rows ring;
//! - a seat whose own turn is running is left to its tool-boundary hook (`turn_running`), and rung only when the hook
//!   misses a row past `beacon_doorbell.busy_hook_s` (`doorbell::due`'s `hook-missed`);
//! - otherwise `doorbell::due` decides (owner, DM, pointed and catch-up rows at once; the rest debounced under
//!   `beacon_doorbell.debounce_s` and `beacon_doorbell.rings_per_h`), and `doorbell::next_check` says when to look again.
//!
//! A held look answers no ring: the wait parks until its `recheck` (or a write) and looks again. The wire answer keeps
//! gen3's `hold` shape (`{ring, line, token, instance_id}`): gen3 returns the recheck and the held count to `hold`'s loop,
//! never to the client (wake.py:1514-1522, 1638-1666), and so does this.

use crate::doorbell::{self, Aside, WakeEvent};
use crate::error::Result;
use crate::render::Row;
use crate::store::{seat_key, ChatStore};
use serde_json::Value;
use std::collections::BTreeSet;

/// One row a wait's scan found, as the doorbell records it (gen3 `room_pass`'s event: room, rows, end position, start).
#[derive(Debug, Clone)]
pub struct Found {
    pub room: String,
    pub row: Row,
    /// `[dev, ino, end]` of the row in its room file: the doorbell's key.
    pub at: [u64; 3],
    pub start: u64,
    /// The row's delivery line (`wake::delivery_line`), the doorbell's headline source.
    pub line: String,
}

impl Found {
    /// The doorbell key this row is held under (`doorbell::record`'s `room|dev|ino|end`).
    pub fn key(&self) -> String {
        format!("{}|{}|{}|{}", self.room, self.at[0], self.at[1], self.at[2])
    }
}

/// What one look decided: gen3 `look`'s `(ring, line, recheck, more)` with `plane.look_held` (wake.py:1514-1522).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Look {
    /// Why the doorbell rings now (`doorbell::due`), or `None`: the wait holds.
    pub why: Option<&'static str>,
    /// The doorbell's offer id when it rings (`doorbell::offer`); `chat.rung` confirms it (`doorbell::rung`).
    pub offer: Option<String>,
    /// Epoch seconds at which the look can next change with no new row: a wall's reset, `doorbell::next_check`, or a
    /// rest's end, whichever is first. `None`: only a write changes it.
    pub recheck: Option<f64>,
    /// Rows the seat's doorbell holds after this look, set-aside rows included (`plane.look_held`).
    pub held: usize,
    /// The reset of the wall episode this look held for (`wall_reset_at`).
    pub wall: Option<f64>,
    /// The keys a rest set aside: a ring offers none of them and steps over none of them.
    pub aside: BTreeSet<String>,
}

/// gen3 wake.py:1408 `wall_reset_at`: the reset of a validated live wall episode belonging to this session, else `None`.
/// A native episode is bound to its session; a vendor-cli binding names none, so its episode holds whatever session the
/// look names (wake.py:1419-1423). The record is `<global>/seats/<seat>.json` (wake.py:1414, `machine_root` of the bound
/// global dir, which is this store's `global_dir`). Anything unread or invalid holds nothing (wake.py:1425).
pub fn wall_reset_at(store: &ChatStore, seat: &str, session: Option<&str>, now: f64) -> Option<f64> {
    use fleetd_seats::lifecycle::{episode, park_binding, PARK_FIELD, PARK_TERMINAL};
    if !fleetd_seats::record::valid_name(seat) {
        return None;
    }
    let path = store.global_dir.join("seats").join(format!("{seat}.json"));
    let bytes = fleetd_infra::fs::read_regular(&path).ok()?;
    let record: Value = serde_json::from_slice(&bytes).ok()?;
    episode(&record).ok()??;
    let held = record.get(PARK_FIELD)?.as_object()?;
    let phase = held.get("phase").and_then(Value::as_str)?;
    let bound = held.get("binding").and_then(Value::as_object)?;
    let reset_at = held.get("reset_at").and_then(Value::as_f64)?;
    let session_ok = match bound.get("session") {
        None => true,
        Some(named) => *named == session.map_or(Value::Null, |s| Value::String(s.to_owned())),
    };
    (!PARK_TERMINAL.contains(&phase) && *bound == park_binding(&record) && session_ok && now < reset_at).then_some(reset_at)
}

/// `seat`'s rest record through the seat domain's one reader (fleetd-seats `wake::read::rest_record_in`: path, parse,
/// shape law), at `<fleet global>/<seats.rest_dir>/<seat>.json`. The fleet global dir is this store's settings root (the
/// front builds its chat store over `<global>/fleetd-front` with `<global>` as that root), and `seats.rest_dir` is read
/// from chat's cached settings, never from `settings.json` whole per call (`wait_reads_o_change`).
pub fn rest_record(store: &ChatStore, settings: &crate::settings::Settings, seat: &str) -> fleetd_seats::wake::Reader<fleetd_seats::wake::rest::RestRecord> {
    use fleetd_seats::lifecycle::{rest_dir_at, REST_DIR_KEY};
    let setting = settings.foreign(REST_DIR_KEY);
    fleetd_seats::wake::read::rest_record_in(&rest_dir_at(store.settings_root(), setting.as_ref().and_then(Value::as_str)), seat)
}

/// gen3 parts/pause.py:51 `rest_of` (`_rest_at` :32): `(holds, its end)` for `seat`'s rest record ([`rest_record`]).
/// An unreadable or invalid record holds as a rest with no end; an absent or ended one holds nothing.
pub fn rest_of(store: &ChatStore, seat: &str, now: f64) -> (bool, Option<f64>) {
    use fleetd_seats::wake::{rest, Reader};
    match rest_record(store, &store.settings(), seat) {
        Reader::Absent => (false, None),
        Reader::Unknown(_) => (true, None),
        Reader::Read(rec) if rest::over(&rec, now) => (false, None),
        Reader::Read(rec) => (true, rec.until),
    }
}

/// THE RESTING SEAT'S WAITER DOES NOT RE-ARM (owner 12-08: seat-a, fleet-codex, avocado-finance and builders-service
/// rested at 22:05Z and still worked hours later; each re-armed `fleet chat wait` beside a rest that held its rows, and its
/// harness's check-ins on that waiter task woke it). `Some(the refusal)` when `seat` rests past this wait's hold: an
/// open-ended rest, one whose `until` lies beyond `hold_s`, or a rest record that will not read (it holds as a rest with no
/// end, as every waker reads it). A rest that ends inside the hold arms as gen3's look does (hotfix 293f7f75fa: the wait
/// holds the rest's rows and rings them at its end), since that wait is how the seat comes back. The rest's own rows reach
/// its lead (`seats.rest_rows_to`); a waiter armed before the rest keeps holding what it holds.
pub fn rest_refusal(store: &ChatStore, seat: &str, now: f64, hold_s: f64) -> Option<String> {
    use fleetd_seats::wake::{rest, Reader};
    let held = match rest_record(store, &store.settings(), seat) {
        Reader::Absent => return None,
        Reader::Read(rec) if rest::over(&rec, now) || rec.until.is_some_and(|until| until <= now + hold_s) => return None,
        Reader::Read(rec) => rest::phrase(&rec),
        Reader::Unknown(why) => format!("held by a rest record that will not read ({why})"),
    };
    Some(format!("fleet chat wait for {seat}: {seat} is {held}, so its waiter does not re-arm and nothing was armed. Finish the step in hand, checkpoint, and end your turn; the rest's end (`fleet seat rest {seat} --end`) brings the seat back."))
}

/// gen3 wake.py:1525 `_rest_aside`: the entries a rest holds, taken out of `st`, and the rest's end. Nothing is taken
/// when `seat` is not resting.
fn rest_aside(store: &ChatStore, seat: &str, st: &mut doorbell::DoorbellState, now: f64) -> (Aside, Option<f64>) {
    match rest_of(store, seat, now) {
        (false, _) => (Aside::default(), None),
        (true, until) => (doorbell::rest_aside(st), until),
    }
}

/// gen3 wake.py:1535 `turn_running`: is this session's own turn running, so its tool-boundary hook is the one that hands it
/// a new row? A call or a turn start after its last turn end, within `beacon_doorbell.busy_hook_s`, read from the seat's
/// own hook record (`seats.state._hook_edges`). Anything unreadable, absent or older reads not running.
pub fn turn_running(store: &ChatStore, session: Option<&str>, now: f64) -> bool {
    session
        .filter(|s| !s.is_empty())
        .and_then(|s| fleetd_seats::gather::hook_edges(&store.global_dir, s, now))
        .is_some_and(|edges| edges_running(edges, now, store.settings().number("beacon_doorbell.busy_hook_s")))
}

/// The turn a hook record's (call, opened, ended) edges describe is running: a call or a turn start after its last turn
/// end, inside `window` seconds. The one reading `turn_running` and the beacon reader's `busy_hook` share.
pub fn edges_running((call, opened, ended): (Option<f64>, Option<f64>, Option<f64>), now: f64, window: f64) -> bool {
    let Some(active) = [call, opened].into_iter().flatten().reduce(f64::max) else {
        return false;
    };
    ended.is_none_or(|e| e < active) && now - active < window
}

fn open_doorbell(store: &ChatStore, seat: &str) -> Result<(crate::store::RoomLockGuard, doorbell::DoorbellState)> {
    let lock = store.named_lock(&format!("seat.{}.lock", seat_key(seat)))?;
    let st = doorbell::load(store, seat)?;
    Ok((lock, st))
}

/// One look for one seat over the rows a wait found (gen3 wake.py:1441 `look`, from its `on_event` record :1454 to its
/// recheck :1519). `catch_up` is the wait's first look (no token this plane minted) over a complete scan.
pub fn look(
    store: &ChatStore,
    seat: &str,
    session: Option<&str>,
    names: &[String],
    found: &[Found],
    catch_up: bool,
    now: f64,
) -> Result<Look> {
    let settings = store.settings();
    let (_lock, mut st) = open_doorbell(store, seat)?;
    let mut stale = false;
    for f in found {
        let ev = WakeEvent { room: f.room.clone(), rows: vec![f.row.clone()], at: f.at, start: f.start, line: f.line.clone() };
        if doorbell::record(&settings, &mut st, &ev, seat, names, now) {
            if !st.unrung.is_empty() && st.since.is_none() {
                st.since = Some(now);
            }
            stale = true;
        }
    }
    // wake.py:1483-1488: a walled seat's look answers no ring and looks again at the reset; what it recorded stands.
    if let Some(reset) = wall_reset_at(store, seat, session, now) {
        if stale {
            keep(store, seat, &st);
        }
        let held = st.owed.len() + st.unrung.len();
        return Ok(Look { recheck: Some(reset), held, wall: Some(reset), ..Look::default() });
    }
    // wake.py:1489-1492: a RESTING seat rings only what its rest admits; the rest stays held, unrung, until it ends.
    let (aside, rest_until) = rest_aside(store, seat, &mut st, now);
    let held = st.owed.len() + st.unrung.len();
    let moved = doorbell::forget_read(store, &settings, &mut st, seat, session, now);
    stale |= moved || st.owed.len() + st.unrung.len() != held;
    if !st.owed.is_empty() && st.last.is_none() {
        st.last = Some(now);
        stale = true;
    }
    // wake.py:1500-1511: a running turn's hook hands it the row; the doorbell rings only for a row the hook missed.
    let busy = turn_running(store, session, now);
    let why = doorbell::due(&settings, &st, now, catch_up, busy);
    let offer = why.map(|w| doorbell::offer(store, &settings, &mut st, seat, w, session).0);
    let aside_keys = aside.keys();
    if let Some(rid) = offer.as_deref() {
        let carried: BTreeSet<String> = found.iter().map(Found::key).filter(|k| !aside_keys.contains(k)).collect();
        doorbell::narrow_offer(&mut st, rid, &carried);
    }
    stale |= offer.is_some();
    let mut recheck = doorbell::next_check(&settings, &st, now, busy);
    if let Some(until) = rest_until {
        recheck = Some(recheck.map_or(until, |r| r.min(until)));
    }
    let whole = doorbell::with_aside(st, aside);
    if stale {
        keep(store, seat, &whole);
    }
    Ok(Look { why, offer, recheck, held: whole.owed.len() + whole.unrung.len(), wall: None, aside: aside_keys })
}

/// `chat.rung`'s doorbell half (gen3 wake.py:1554 `rung`): the client printed the ring, so the offered rows move to owed
/// once, and a repeat finds nothing to move.
pub fn rung(store: &ChatStore, seat: &str, offer: &str, now: f64) -> Result<bool> {
    let settings = store.settings();
    let (_lock, mut st) = open_doorbell(store, seat)?;
    let moved = doorbell::rung(&settings, &mut st, offer, now);
    if moved {
        keep(store, seat, &st);
    }
    Ok(moved)
}

/// Save the doorbell, and a save that fails degrades the look, never the wait: the look still answers from what it holds
/// and the failure goes to the front's log (12-07: one failed save turned every `chat.wait` of a seat into exit 2, so no
/// seat could be woken). Nothing is lost by going on unsaved: the wake cursor moves only at `chat.rung`, so a held row
/// the scan found is found again, and a rung offer that was never saved moves nothing.
fn keep(store: &ChatStore, seat: &str, st: &doorbell::DoorbellState) {
    if let Err(e) = doorbell::save(store, seat, st) {
        eprintln!("fleetd: chat.wait: degraded: the doorbell of {seat} was not saved ({e}); the wait goes on from memory");
    }
}

/// Epoch seconds now, as the doorbell keeps time.
pub fn epoch_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}
