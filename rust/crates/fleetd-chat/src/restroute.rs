//! Where the row goes is [`target`] (duty 2's paging order through `fleetd_seats::lead::candidates`, then
//! `stack.lead_seat`; never the seat, never the sender, never a seat the census reads down). How it gets there depends on
//! the lane:
//!   * a ROOM row gains the target as an addressee stamped `routed_from` ([`route_caps`]): the target owes it now and
//!     the rested seat still owes it when its rest ends;
//!   * a DM-LANE row cannot name a third party (the owed index binds a DM lane's rows to that lane's own seat), so it is
//!     stamped `routed_to` and the target is handed a copy in its OWN lane ([`deliver`]), stamped `routed_from` and
//!     `routed_row`, written by the beacons sender and keyed by the original, so a retry writes it once.
//!
//! With no target (no rest, `seats.rest_rows_to` hold, no lead named but the seat and the sender) nothing changes: the
//! row waits for the seat's return, as before.

use serde_json::{json, Map, Value};

use crate::names::recipient_matches;
use crate::settings::Settings;
use crate::store::{dm_room, now_ts, ChatStore, DM_PREFIX};
use crate::types::ChatRow;

/// The stamp a DM-lane row carries naming the seat it was copied to.
pub const ROUTED_TO: &str = "routed_to";
/// The stamp a routed addressee (room row) or a routed copy (DM lane) carries naming the rested seat.
pub const ROUTED_FROM: &str = "routed_from";
/// The stamp a routed copy carries naming the original row's id.
pub const ROUTED_ROW: &str = "routed_row";
/// The stamp a copy shared by several originals carries: the digest of the text they share.
pub const ROUTED_DIGEST: &str = "routed_digest";
/// The machine sender a routed copy is written by: the one that pages a held seat's lead (deafwake.rs).
pub const SENDER: &str = crate::beaconcensus::SENDER;
/// The most characters of the original text a routed copy carries.
const COPY_TEXT_MAX: usize = 4000;

/// Where a row addressed to `seat` goes while `seat` rests: None when it is not resting (no rest record, or one
/// past its `until`, and no desired-down mark on its record), when `seats.rest_rows_to` is `hold`, when it rests
/// for pace only, or when no one but the seat and the sender is named. An unreadable rest record routes too: every
/// waker holds on it as a rest. The target is the first name of duty 2's paging order
/// (`fleetd_seats::lead::candidates`: the seat's room project's lead, the outbox project's lead, then
/// `seats.integrator_seat`, each through its stand-in when it rests), then `stack.lead_seat`; the seat itself, the
/// sender and a name `down` reads gone are passed over, so a lead never gets its own row back. `record` is the
/// seat's register record. The record names no successor of its own; a lead that has moved is followed through its
/// rename lineage by `candidates`.
pub(crate) fn target(store: &ChatStore, settings: &Settings, seat: &str, sender: &str, now: f64, record: &dyn Fn() -> Map<String, Value>, down: &dyn Fn(&str) -> bool) -> Option<String> {
    use fleetd_seats::duty::{ROWS_TO_DEFAULT, ROWS_TO_KEY};
    let mode = settings.foreign(ROWS_TO_KEY).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| ROWS_TO_DEFAULT.into());
    if mode.trim() != "lead" {
        return None;
    }
    // A stopped agent's rows wait for its start (`fleet stop`): nobody else acts on them.
    if matches!(crate::look::rest_record(store, settings, seat), fleetd_seats::wake::Reader::Read(rec) if rec.rest.contains_key(fleetd_seats::fleetdrain::STOP_REST_FIELD) && !fleetd_seats::wake::rest::over(&rec, now)) {
        return None;
    }
    let record = record();
    // A seat resting for pace answers its asks itself: nothing goes to another seat.
    if fleetd_seats::wake::rest::down_of(&record).is_none() && (!crate::look::rest_of(store, seat, now).0 || crate::look::answers_only(store, settings, seat, now)) {
        return None;
    }
    let lead = settings.foreign("stack.lead_seat").and_then(|v| v.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty());
    leads(store, settings, &record, now)
        .into_iter()
        .chain(lead)
        .find(|c| !recipient_matches(c, seat) && !recipient_matches(c, sender) && !down(c))
}

/// Duty 2's paging order for the seat of `record` (`fleetd_seats::lead::candidates`), read through chat's settings.
pub(crate) fn leads(store: &ChatStore, settings: &Settings, record: &Map<String, Value>, now: f64) -> Vec<String> {
    fleetd_seats::lead::candidates(store.settings_root(), Some(&store.chat_dir), record, &|key| settings.foreign(key), now)
}

/// Would `row` reach `seat` through its rest?
pub(crate) fn admits(store: &ChatStore, settings: &Settings, seat: &str, row: &Map<String, Value>, now: f64) -> bool {
    if credit_page_admits(store, settings, seat, row, now) {
        return true;
    }
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or("");
    let control = text.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| matches!(w, "HOLD" | "STOP"));
    if !control && !crate::address::declared_act(text) {
        return false;
    }
    let from = row.get("from").and_then(Value::as_str).unwrap_or("");
    !from.is_empty() && leads(store, settings, &record_of(store, seat), now).iter().any(|lead| recipient_matches(lead, from))
}

fn credit_page_admits(store: &ChatStore, settings: &Settings, seat: &str, row: &Map<String, Value>, now: f64) -> bool {
    let rec = match crate::look::rest_record(store, settings, seat) {
        fleetd_seats::wake::Reader::Read(rec) if !fleetd_seats::wake::rest::over(&rec, now) => rec,
        _ => return false,
    };
    let Some(key) = rec.rest.get(fleetd_seats::walldoor::CREDIT_ROW_FIELD).and_then(Value::as_str) else { return false };
    if !key.starts_with(fleetd_seats::walldoor::CREDIT_ROW_KEY_PREFIX) {
        return false;
    }
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or("");
    if !crate::address::declared_act(text) {
        return false;
    }
    let from = row.get("from").and_then(Value::as_str).unwrap_or("");
    let lane = crate::store::dm_room(seat);
    row.get("id").and_then(Value::as_str)
        .is_some_and(|id| id == crate::post::keyed_id_for_room(&lane, from, key))
}

/// The seat's register record where no seat side is bound (a machine writer, a front without duty 2): the chat store's
/// own read of it (`roster::register_record`), empty when it has none.
pub(crate) fn record_of(store: &ChatStore, seat: &str) -> Map<String, Value> {
    crate::roster::register_record(store, seat).unwrap_or_default()
}

/// Each JOINED addressee in `caps` that `route` sends elsewhere gains that seat as a further addressee (`cap_of` its
/// capability), stamped `routed_from` with the rested seat. A target the row already addresses is not added twice.
/// `implied` is a seat the row is owed to without naming it (the other of a pair in its standing room, [`pair_partner`]):
/// when it rests, its own addressee is stamped too (so it still owes the row on its return) and then its route.
/// The rested seats routed, each with its target.
pub(crate) fn route_caps(caps: &mut Vec<Value>, implied: Option<&str>, route: &dyn Fn(&str) -> Option<String>, cap_of: &dyn Fn(&str) -> Map<String, Value>) -> Vec<(String, String)> {
    let named = |caps: &[Value], who: &str| caps.iter().any(|c| c.get("canonical").and_then(Value::as_str).is_some_and(|n| recipient_matches(n, who)));
    if let Some(partner) = implied.filter(|p| !named(caps, p)) {
        if route(partner).is_some() {
            caps.push(Value::Object(cap_of(partner)));
        }
    }
    let rested: Vec<String> = caps
        .iter()
        .filter(|c| c.get("error").is_none_or(Value::is_null) && c.get("membership").and_then(Value::as_str) == Some("JOINED"))
        .filter(|c| c.get(ROUTED_FROM).is_none())
        .filter_map(|c| c.get("canonical").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut routed = Vec::new();
    for seat in rested {
        let Some(to) = route(&seat) else { continue };
        let named = |c: &Value| c.get("canonical").and_then(Value::as_str).is_some_and(|n| recipient_matches(n, &to));
        if caps.iter().any(named) {
            continue;
        }
        let mut cap = cap_of(&to);
        cap.insert(ROUTED_FROM.into(), json!(seat));
        caps.push(Value::Object(cap));
        routed.push((seat, to));
    }
    routed
}

/// The other of the pair whose standing room `room` is, when `sender` is one of it (deliverable.rs `pair_row`: a row there is owed to the other with no @, under `chat.pair_room_addressed`).
pub(crate) fn pair_partner(store: &ChatStore, _settings: &Settings, room: &str, sender: &str) -> Option<String> {
    if !crate::deliverable::is_standing_room(room) || !crate::deliverable::PAIR_ROOM_ADDRESSED {
        return None;
    }
    let (rows, failed) = crate::roster::roster_checked_shared(store);
    if failed {
        return None;
    }
    rows.keys().find(|n| !recipient_matches(n, sender) && crate::deliverable::room_for(n, sender) == room).cloned()
}

/// Is `seat` down: its own record names a program the OS process table does not hold. The one proof duty 2's verdict
/// ladder stands on for a recorded process (`fleetd_seats::wake::rebind::pid_gone`, the reader of the record's
/// `session_pid`), reached here because no seat side is bound to a store writer. A record naming no process, a seat on
/// another node, or a process table that will not read answers NOTHING: a route never lets UNKNOWN stand in for Gone,
/// and a live seat is never passed over for a reading that did not read.
pub(crate) fn down(store: &ChatStore, seat: &str) -> bool {
    use fleetd_seats::wake::rebind;
    let record = record_of(store, seat);
    record.get("session_pid").and_then(Value::as_i64).is_some_and(|pid| pid > 0)
        && fleetd_seats::census::remote_node(&Value::Object(record.clone())).is_none()
        && rebind::pid_gone(std::path::Path::new("/proc"), &record).is_some()
}

/// The seat whose own DM lane `lane` is: the row's `dm`, one of its `to` names, or a roster seat whose lane it is.
fn lane_owner(store: &ChatStore, lane: &str, row: &ChatRow) -> Option<String> {
    let named = row.extra.get("dm").and_then(Value::as_str).map(str::to_owned).into_iter().chain(row.to.iter().flatten().cloned());
    let (rows, failed) = crate::roster::roster_checked_shared(store);
    let roster: Vec<String> = if failed { Vec::new() } else { rows.keys().cloned().collect() };
    named.chain(roster).find(|n| !n.trim().is_empty() && crate::store::is_lane_of(lane, n))
}

/// The store writer's routing, called on a row before it is signed and appended to `lane` (its resolved room).
pub(crate) fn stamp(store: &ChatStore, lane: &str, row: &mut ChatRow, now: f64) -> Vec<(String, String)> {
    let text = row.text.clone().unwrap_or_default();
    if text.trim().is_empty() || row.react.as_deref().is_some_and(|r| !r.is_empty()) || row.extra.contains_key(ROUTED_FROM)
        || row.extra.get("ambient").is_some_and(|a| a.as_bool() == Some(true)) || row.extra.contains_key("addressees")
    {
        return Vec::new();
    }
    let settings = store.settings();
    let sender = row.from.clone();
    let route = |seat: &str| target(store, &settings, seat, &sender, now, &|| record_of(store, seat), &|c| down(store, c));
    if lane.starts_with(DM_PREFIX) {
        let Some(seat) = lane_owner(store, lane, row).filter(|s| !recipient_matches(s, &sender)) else { return Vec::new() };
        if let Ok(Value::Object(shown)) = serde_json::to_value(&*row) {
            if credit_page_admits(store, &settings, &seat, &shown, now) {
                return Vec::new();
            }
        }
        let Some(to) = route(&seat) else { return Vec::new() };
        row.extra.insert(ROUTED_TO.into(), json!(to));
        return vec![(seat, to)];
    }
    let (rows, failed) = crate::roster::roster_checked_shared(store);
    let mut caps = crate::postop::Poster::addressee_caps(store, &text, row.to.as_deref().unwrap_or_default(), &rows, failed);
    let partner = pair_partner(store, &settings, lane, &sender);
    let routed = route_caps(&mut caps, partner.as_deref(), &route, &|to| crate::postop::Poster::recipient_capability(store, to, &rows, failed));
    if !routed.is_empty() {
        row.extra.insert("addressees".into(), Value::Array(caps));
    }
    routed
}

/// The key of `to`'s routed copy of the DM-lane row `original` in `lane`, which [`deliver`] writes under and the census (beaconcensus.rs) rebuilds as its proof.
pub(crate) fn copy_key<'a>(lane: &str, to: &str, original: &'a Map<String, Value>) -> (String, Option<(String, &'a str)>) {
    let word = |k: &str| original.get(k).and_then(Value::as_str).unwrap_or("");
    let to = to.to_lowercase();
    if word("origin") != "fleetd" {
        return (format!("rest-route:{lane}:{}:{to}", word("id")), None);
    }
    let text = word("text").trim_start();
    let said = text.strip_prefix('@').and_then(|t| t.split_once(char::is_whitespace)).map_or(text, |(_, rest)| rest.trim_start());
    let digest = fleetd_infra::crypto::sha256_hex(said.as_bytes())[..24].to_string();
    let hour = word("ts").get(..13).unwrap_or("");
    (format!("rest-route:shared:{to}:{}:{digest}:{hour}", word("from").to_lowercase()), Some((digest, said)))
}

/// The routed copy of a DM-lane row `stored` (as it was written to `lane`) that names a `routed_to` seat: one beacons
/// row in that seat's own lane, stamped `routed_from` (the lane's seat) and `routed_row`, keyed by [`copy_key`] so a
/// retry writes nothing new; a shared copy already there is the answer, naming its first original. None when the row
/// names no route.
pub(crate) fn deliver(store: &ChatStore, lane: &str, stored: &Map<String, Value>) -> Option<crate::error::Result<ChatRow>> {
    let to = stored.get(ROUTED_TO).and_then(Value::as_str).filter(|t| !t.trim().is_empty())?;
    if !lane.starts_with(DM_PREFIX) {
        return None;
    }
    let from = stored.get("from").and_then(Value::as_str).unwrap_or("?");
    let id = stored.get("id").and_then(Value::as_str).unwrap_or("");
    let seat = stored.get("dm").and_then(Value::as_str).map(str::to_owned)
        .or_else(|| {
            let row: ChatRow = serde_json::from_value(Value::Object(stored.clone())).ok()?;
            lane_owner(store, lane, &row)
        })
        .unwrap_or_else(|| lane.trim_start_matches(DM_PREFIX).to_owned());
    let original = stored.get("text").and_then(Value::as_str).unwrap_or("");
    let (key, shared) = copy_key(lane, to, stored);
    let said = shared.as_ref().map_or(original, |(_, said)| said);
    let mut quoted: String = said.chars().take(COPY_TEXT_MAX).collect();
    if quoted.len() < said.len() {
        quoted.push_str(" [clipped]");
    }
    // An order stays one in its copy's lead, or the copy counts as a report and gathers (21352655 waited six minutes).
    let to_act = if crate::address::declared_act(original) { format!("@{to} [ACT]") } else { format!("@{to}") };
    let text = match shared {
        Some(_) => format!("{to_act} routed to you: {from} wrote this to resting agents (first: @{seat}): {quoted}"),
        None => format!("{to_act} routed to you from @{seat}, which rests (seats.rest_rows_to is lead); {from} wrote to @{seat} (row {id}): {quoted}"),
    };
    let opts = crate::post::PostOptions {
        sign_seed: crate::agreement::load_machine_seed(store).ok().flatten(),
        origin: Some("fleetd".into()),
        row_key: Some(key.clone()),
        ..Default::default()
    };
    let copy_id = crate::post::keyed_id(SENDER, &key);
    // What a person wrote in his lane is copied to his lane with that agent: the agent's own is the owner's to read.
    let there_lane = fleetd_infra::text::person_lane(lane).map_or_else(|| dm_room(to), |(_, key)| format!("{}--{key}", dm_room(to)));
    let there = || crate::span_index::find_last_by_id(store, &there_lane, &copy_id).ok().flatten();
    if let Some(copy) = shared.as_ref().and_then(|_| there()) {
        return Some(Ok(copy));
    }
    let mut row = ChatRow::new(now_ts(), SENDER, text);
    row.id = Some(copy_id.clone());
    row.to = Some(vec![to.to_lowercase()]);
    row.origin = opts.origin.clone();
    row.extra.insert("dm".into(), json!(to));
    row.extra.insert(ROUTED_FROM.into(), json!(seat));
    row.extra.insert(ROUTED_ROW.into(), json!(id));
    let Some((digest, _)) = shared else { return Some(crate::post::commit_row(store, &there_lane, row, &opts)) };
    row.extra.insert(ROUTED_DIGEST.into(), json!(digest));
    // Two originals at once: the second finds the first's words under the key.
    Some(crate::post::commit_row(store, &there_lane, row, &opts).or_else(|e| there().ok_or(e)))
}
