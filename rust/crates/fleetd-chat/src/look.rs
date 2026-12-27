
use crate::doorbell::{self, Aside, WakeEvent};
use crate::error::Result;
use crate::render::Row;
use crate::store::{seat_key, ChatStore};
use serde_json::Value;
use std::collections::BTreeSet;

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

/// The reset of a standing `walldoor` wall for `seat`, else `None`.
/// Anything unread or already passed holds nothing.
pub fn wall_reset_at(store: &ChatStore, seat: &str, _session: Option<&str>, now: f64) -> Option<f64> {
    if !fleetd_seats::record::valid_name(seat) {
        return None;
    }
    fleetd_seats::walldoor::Door::new(store.settings_root())
        .wall_end_of(seat)
        .filter(|&reset_at| reset_at.is_finite() && now < reset_at)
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

pub fn rest_of(store: &ChatStore, seat: &str, now: f64) -> (bool, Option<f64>) {
    use fleetd_seats::wake::{rest, Reader};
    match rest_record(store, &store.settings(), seat) {
        Reader::Absent => (false, None),
        Reader::Unknown(_) => (true, None),
        Reader::Read(rec) if rest::over(&rec, now) || rest::any_word(&rec) => (false, None),
        Reader::Read(rec) => (true, rec.until),
    }
}

/// Whether `seat` stands at a rest for pace, which leaves it open for asks ([`fleetd_seats::wake::rest::ANSWERS_ONLY`]), and
/// for them alone: one at rest because nothing is left to do is rung by any message, as if it did not rest.
pub fn answers_only(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, now: f64) -> bool {
    use fleetd_seats::wake::{rest, Reader};
    matches!(rest_record(store, settings, seat), Reader::Read(rec) if !rest::over(&rec, now) && rest::answers_only(&rec) && !rest::any_word(&rec))
}

pub fn rest_refusal(store: &ChatStore, seat: &str, now: f64) -> Option<String> {
    let mut held = rest_holds_waits(store, seat, now)?;
    let register = fleetd_seats::record::Register::new(store.global_dir.join("seats"), store.settings_root().join("seats"));
    if let Ok(Some(record)) = register.get_map(seat) {
        if let Some(Ok(_)) = fleetd_seats::served::end_by_served_turn(store.settings_root(), seat, &record, now) {
            held = rest_holds_waits(store, seat, now)?;
        }
    }
    Some(format!("fleet chat wait for {seat}: {seat} is {held}, so its waiter does not re-arm and nothing was armed. Finish the step in hand, checkpoint, and end your turn; the rest's end (`fleet seat rest {seat} --end`) brings the seat back."))
}

/// The one rest test both of a resting seat's doors ask: `Some(the rest's phrase)` when `seat` rests past a wait's hold, `chat.wait_hold_ms` as read here and nowhere else for this test (an open-ended rest, an `until` beyond the hold, or a record that will not read), else None.
pub fn rest_holds_waits(store: &ChatStore, seat: &str, now: f64) -> Option<String> {
    use fleetd_seats::wake::{rest, Reader};
    let settings = store.settings();
    let hold_s = settings.int("chat.wait_hold_ms").max(0) as f64 / 1000.0;
    match rest_record(store, &settings, seat) {
        Reader::Absent => None,
        // A seat that rests for pace answers asks: its watch stays armed, and [`look`] rings it for those alone.
        Reader::Read(rec) if rest::over(&rec, now) || rest::answers_only(&rec) || rec.until.is_some_and(|until| until <= now + hold_s) => None,
        // The wall door's own rest is an account's, and the seat that reads this is running: no date of it is said here.
        Reader::Read(rec) if rec.by == fleetd_seats::walldoor::BY && rec.role.as_deref() == Some(fleetd_seats::walldoor::ROLE) => {
            Some("RESTING (its last turn was refused at a limit; fleet ends this rest itself at the first turn a model answers)".into())
        }
        Reader::Read(rec) => Some(rest::phrase_named(&rec, &rest::owner_names(store.settings_root()))),
        Reader::Unknown(why) => Some(format!("held by a rest record that will not read ({why})")),
    }
}

/// How soon a parked waiter rechecks rows set aside for a queued restart, so a call-off or taken-back promise rings them
/// promptly even if no new row arrives.
const RESTART_RECHECK_S: f64 = 15.0;

pub fn restarting(store: &ChatStore, seat: &str) -> bool {
    let primary = store.global_dir.join("seats");
    if fleetd_seats::relaunchqueue::promised(&primary, seat) {
        return true;
    }
    let fallback = store.settings_root().join("fleetd-front").join("seats");
    fallback != primary && fleetd_seats::relaunchqueue::promised(&fallback, seat)
}

/// Whether `row` is fleet's own notice telling a long-running turn to end for its queued restart (`tell_long_turn`).
fn restart_tell(row: &Row) -> bool {
    let from = row.get("from").and_then(Value::as_str).unwrap_or("");
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    from == "bones" && crate::address::declared_act(text) && text.contains("waits for the end of this turn")
}

/// Whether `row` is a direct order (lead control / `[ACT]`, or fleet's own long-turn restart notice) that still arrives
/// while a seat's own restart is asked; owner messages pass by their own mark (`owner_message`).
pub fn direct_order(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, row: &Row, now: f64) -> bool {
    crate::restroute::admits(store, settings, seat, row, now) || restart_tell(row)
}

fn rest_aside(store: &ChatStore, seat: &str, st: &mut doorbell::DoorbellState, now: f64) -> (Aside, Option<f64>) {
    match rest_of(store, seat, now) {
        (false, _) => (Aside::default(), None),
        (true, until) => (doorbell::rest_aside(st), until),
    }
}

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

#[allow(clippy::too_many_arguments)]
pub fn look(
    store: &ChatStore,
    seat: &str,
    session: Option<&str>,
    names: &[String],
    found: &[Found],
    catch_up: bool,
    whole_scan: bool,
    now: f64,
) -> Result<Look> {
    let settings = store.settings();
    let (_lock, mut st) = open_doorbell(store, seat)?;
    let mut stale = false;
    let pace_rest = answers_only(store, &settings, seat, now);
    for f in found {
        let ev = WakeEvent { room: f.room.clone(), rows: vec![f.row.clone()], at: f.at, start: f.start, line: f.line.clone() };
        if doorbell::record(&settings, &mut st, &ev, seat, names, now) {
            // An answer this seat waits on is not held by the gap between wakes, else two seats each wait it out.
            if crate::delivery::answers_ask_of(store, &f.room, &f.row, seat) {
                if let Some(entry) = st.unrung.last_mut() {
                    entry.insert("nowait".into(), Value::Bool(true));
                }
            }
            let order = direct_order(store, &settings, seat, &f.row, now);
            let pace_ask = pace_rest && crate::pending::Pending { store, settings: &settings }.asks_seat(&f.row, names);
            if order || pace_ask {
                if let Some(entry) = st.unrung.last_mut() {
                    // Stamped once at record, so a look under a rest or queued restart needs no row.
                    if order {
                        entry.insert("order_pass".into(), Value::Bool(true));
                    }
                    entry.insert("rest_pass".into(), Value::Bool(true));
                }
            }
            if !st.unrung.is_empty() && st.since.is_none() {
                st.since = Some(now);
            }
            stale = true;
        }
    }
    if let Some(reset) = wall_reset_at(store, seat, session, now) {
        if stale {
            keep(store, seat, &st);
        }
        let held = st.owed.len() + st.unrung.len();
        return Ok(Look { recheck: Some(reset), held, wall: Some(reset), ..Look::default() });
    }
    if st.since.is_none() && !st.unrung.is_empty() {
        st.since = Some(now);
        stale = true;
    }
    let since = st.since;
    let (mut aside, mut rest_until) = rest_aside(store, seat, &mut st, now);
    if restarting(store, seat) {
        let held_for_restart = doorbell::restart_aside(&mut st, !pace_rest);
        if !held_for_restart.is_empty() {
            let recheck_at = now + RESTART_RECHECK_S;
            rest_until = Some(rest_until.map_or(recheck_at, |r| r.min(recheck_at)));
            aside.extend(held_for_restart);
        }
    }
    let held = st.owed.len() + st.unrung.len();
    let moved = doorbell::forget_read(store, &settings, &mut st, seat, session, now);
    stale |= moved || st.owed.len() + st.unrung.len() != held;
    let aside_keys = aside.keys();
    let carried: BTreeSet<String> = found.iter().map(Found::key).filter(|k| !aside_keys.contains(k)).collect();
    stale |= doorbell::settle_uncarried(store, &settings, &mut st, &carried, whole_scan);
    if !st.owed.is_empty() && st.last.is_none() {
        st.last = Some(now);
        stale = true;
    }
    let busy = turn_running(store, session, now);
    let why = doorbell::due(&settings, &st, now, catch_up, busy);
    let offer = why.map(|w| doorbell::offer(store, &settings, &mut st, seat, w, session).0);
    if let Some(rid) = offer.as_deref() {
        doorbell::narrow_offer(&mut st, rid, &carried);
    }
    stale |= offer.is_some();
    let mut recheck = doorbell::next_check(&settings, &st, now, busy);
    if let Some(until) = rest_until {
        recheck = Some(recheck.map_or(until, |r| r.min(until)));
    }
    let mut whole = doorbell::with_aside(st, aside);
    // What stood without the rows set aside reads as nothing held: the time those wait since stays theirs.
    if whole.since.is_none() && !whole.unrung.is_empty() {
        whole.since = since;
    }
    if stale {
        keep(store, seat, &whole);
    }
    Ok(Look { why, offer, recheck, held: whole.owed.len() + whole.unrung.len(), wall: None, aside: aside_keys })
}

pub fn rung(store: &ChatStore, seat: &str, offer: &str, now: f64) -> Result<bool> {
    let settings = store.settings();
    let (_lock, mut st) = open_doorbell(store, seat)?;
    let moved = doorbell::rung(&settings, &mut st, offer, now);
    if moved {
        keep(store, seat, &st);
    }
    Ok(moved)
}

/// Save the doorbell, and a save that fails degrades the look, never the wait: the look still answers from what it
/// holds and the failure goes to the front's log. Nothing is lost by going on unsaved: the wake cursor moves only
/// at `chat.rung`, so a held row the scan found is found again, and a rung offer that was never saved moves
/// nothing.
fn keep(store: &ChatStore, seat: &str, st: &doorbell::DoorbellState) {
    if let Err(e) = doorbell::save(store, seat, st) {
        eprintln!("fleetd: chat.wait: degraded: the doorbell of {seat} was not saved ({e}); the wait goes on from memory");
    }
}

pub use fleetd_infra::time::now_epoch as epoch_now;
