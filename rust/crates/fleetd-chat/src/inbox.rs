
use crate::address;
use crate::names::{canonical, clip, names_match, one_line, recipient_matches, seat_label};
use crate::pending::{commit_key, epoch, fault_lines, fmt_age, is_ask, recipients, seat_keys, ConsumeMemo, Pending};
use crate::render::{display_note, foreign_note, launder, truthy, Line, Row, Verifier};
use crate::roster;
use crate::store::{dm_room, is_machine};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const INVITE_TAG: &str = "[MELD-INVITE e:";
const CLASSES: [&str; 5] = ["owner", "act", "seat", "service_act", "service"];
const TEXT: usize = 100;
/// The rows at the head of the inbox page that are printed up to a read's row cut, not [`TEXT`]: read in one call.
const WHOLE_ROWS: usize = 5;

struct Item {
    id: String,
    r#where: String,
    room: String,
    from: String,
    state: &'static str,
    ts: Option<Value>,
    text: String,
    next: String,
    row: Row,
    cls: &'static str,
    /// In the owner's name: listed first, whole, whatever the cap.
    his: bool,
    /// Printed to the seat: its cursor or its receipts say so. A row only its beat passed was not.
    shown: bool,
    folded: Option<&'static str>,
}

/// An ask that waits for a seat's answer: its row, the room it stands in, and who asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenAsk {
    pub id: String,
    pub room: String,
    pub from: String,
    /// When it was written, epoch seconds.
    pub at: Option<i64>,
    /// The seat has read it.
    pub seen: bool,
    /// Its row is marked [ACT] (`address::declared_act`): something to do, not only something to read.
    pub act: bool,
    pub start: u64,
}

/// One message a turn of a seat with no window could be started for ([`Pending::turn_rows`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnRow {
    pub id: String,
    pub room: String,
    pub from: String,
    /// Never shown to the seat, or an ask it read and has not answered.
    pub waits: bool,
}

/// The oldest owed row's time and id.
pub(crate) type Oldest = Option<(f64, String)>;

/// One seat's batch owed reading: its count, its oldest row, and — when asked — the rows themselves; or why it did not read.
type Batched = Result<(i64, Oldest, Vec<OwedRow>, i64), String>;

/// One seat's comms owed reading: how many addressed rows it owes and its oldest one's time and id; or why it did not read.
pub(crate) type CommsOwed = Result<Option<(i64, f64, String)>, String>;

/// What one batch pass owes its caller: which filter to run, and whether to hand the rows back too.
#[derive(Clone, Copy)]
struct BatchWant {
    /// Hand back the owed rows themselves (the INBOUND half of `fleet chat pending`), oldest first.
    rows: bool,
    /// A row with no readable timestamp is a fault, never a silent skip.
    require_age: bool,
    /// The Layer-7 comms filter: service senders, closed melds and seen non-ask mentions drop out.
    comms_liveness: bool,
}

/// One row a seat owes an answer to, as the comms batch read it: the id `fleet chat ack` ends it by, the room it stands
/// in, its sender, its stamp and its first line when the index loaded the row (every ask, and the edge cases the owed
/// index reads whole). `text` is None for a row the index counted without reading: the line still names its room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwedRow {
    pub id: String,
    pub room: String,
    pub from: String,
    /// The age clock this pass named for the row: the owed span for an ask, the row's own stamp otherwise, and None
    /// when neither reads (a fault the caller already carries when `require_age` stands).
    pub at: Option<i64>,
    pub text: Option<String>,
    /// In the owner's name: `fleet chat pending` prints it first and whole.
    pub his: bool,
}

/// Shared setup for owed_items and open_asks_at: names, lanes, keys, owed index query, DM filtering.
struct SeatSetup {
    names: Vec<String>,
    me: String,
    keys: BTreeMap<String, String>,
    failed: bool,
    seats: Option<BTreeSet<String>>,
    owners: Vec<String>,
    owes: Vec<crate::owedindex::OweMeta>,
    faults: Vec<crate::pending::Fault>,
    now: i64,
    rows: std::sync::Arc<crate::roster::Rows>,
}

impl Pending<'_> {
    /// Build the shared setup for a seat: resolve names, query the owed index, filter DM lanes,
    /// collect keys and owners, and gather faults. Returns None if the roster failed.
    fn seat_setup(&self, seat: &str) -> SeatSetup {
        let (rows, failed) = roster::roster_checked_shared(self.store);
        let now = crate::readop::now_epoch();
        let mut names = vec![seat.to_string()];
        for a in roster::aliases_for(self.store, seat).into_iter().chain(roster::alias_names(seat, &rows, now)) {
            if !names.iter().any(|n| recipient_matches(n, &a)) {
                names.push(a);
            }
        }
        let me = canonical(seat).unwrap_or_else(|| seat.to_string());
        let my_lanes: BTreeSet<String> = names.iter().map(|n| dm_room(n)).collect();
        let mut faults = Vec::new();
        if failed {
            faults.push(crate::pending::Fault { kind: "roster".into(), r#where: "the seat roster".into(), reason: "unreadable".into() });
        }
        let mut query_names: BTreeSet<String> = names.iter().filter_map(|n| canonical(n)).collect();
        for lane in &my_lanes {
            if crate::readop::dm_lane_allowed_for(self.store, &my_lanes, lane) {
                query_names.insert(format!("room:{lane}"));
            }
        }
        let raw_owes = crate::owedindex::query_batch_meta_with(
            self.store,
            &[crate::owedindex::Query::To { names: query_names, only_from_fold: None }],
            false,
            false,
            &mut faults,
        )
        .pop()
        .unwrap_or_default();
        let mut dm_allowed_memo: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        let owes: Vec<_> = raw_owes
            .into_iter()
            .filter(|o| {
                let s = crate::store::slug(&o.room);
                if !s.starts_with(crate::store::DM_PREFIX) {
                    return true;
                }
                *dm_allowed_memo
                    .entry(s.clone())
                    .or_insert_with(|| crate::readop::dm_lane_allowed_for(self.store, &my_lanes, &s))
            })
            .collect();
        let touched_rooms: BTreeSet<String> = owes.iter().map(|o| crate::store::slug(&o.room)).collect();
        crate::readop::filter_dm_faults(self.store, &mut faults, &my_lanes, &touched_rooms, false);
        let mut keys = seat_keys(self.store, &rows);
        let seats: Option<BTreeSet<String>> = (!failed).then(|| keys.keys().cloned().collect());
        // An agent that has not used chat yet has no roster row: a room row that names it is its own all the same.
        keys.entry(me.clone()).or_insert_with(|| me.clone());
        let owners = self.owner_names();
        SeatSetup { names, me, keys, failed, seats, owners, owes, faults, now, rows }
    }

    /// For one owe: skip own-sender/marker, resolve recipient, read acks, judge consume state.
    /// Returns Some((recipient, state)) if the row should be kept, None if acted/baselined/seen+declared_fyi_only.
    fn judge_one_owe(
        &self,
        setup: &SeatSetup,
        owe: &crate::owedindex::OweMeta,
        acks_by_room: &mut std::collections::HashMap<String, (std::sync::Arc<crate::pending::AckMap>, Option<String>)>,
        memo: &mut ConsumeMemo<'_>,
        faults: &mut Vec<crate::pending::Fault>,
    ) -> Option<(String, &'static str)> {
        let room = &owe.room;
        let is_dm = crate::store::slug(room).starts_with(crate::store::DM_PREFIX);
        if names_match(&owe.frm, &setup.names) && !owe.helper_dm || is_dm && is_marker(&owe.rid, room) {
            return None;
        }
        // What a person said to this agent alone is no ask by its words, and its reply ends it all the same.
        if crate::store::is_person_lane(room) && setup.names.iter().any(|name| crate::owedindex::answered(self.store, name, &owe.rid)) {
            return None;
        }
        let rc = if let Some(m) = &owe.row {
            recipient_for(m, is_dm, &setup.me, &setup.names, &setup.keys)
        } else if is_dm {
            if owe.has_dm {
                owe.to.iter().find(|c| names_match(c, &setup.names)).cloned()
            } else {
                Some(setup.me.clone())
            }
        } else {
            owe.to
                .iter()
                .find_map(|c| names_match(c, &setup.names).then(|| setup.keys.get(c)).flatten().cloned())
        };
        let rc = rc.map(|rc| on_roster(rc, &setup.me, &setup.keys))?;
        let (acks, ack_fault) = acks_by_room
            .entry(room.clone())
            .or_insert_with(|| crate::pending::ack_map_shared(self.store, room));
        if let Some(why) = ack_fault {
            faults.push(crate::pending::Fault { kind: "acks".into(), r#where: room.clone(), reason: why.clone() });
        }
        let mut row_faults = Vec::new();
        let st = self.consume_state_meta(
            room,
            owe.dev,
            owe.ino,
            owe.end,
            &owe.rid,
            &owe.frm,
            owe.ts_epoch,
            &rc,
            acks,
            memo,
            setup.failed,
            &mut row_faults,
        );
        faults.extend(row_faults);
        if st == "acted" || st == "baselined" || (st == "seen" && owe.declared_fyi_only) {
            return None;
        }
        Some((rc, st))
    }
}

/// A name of this seat the roster no longer holds (its DM lane from before a rename) is this seat: judged under the old name
/// it has no cursor and no last beat, so no read ever discharged its rows.
fn on_roster(rc: String, me: &str, keys: &BTreeMap<String, String>) -> String {
    canonical(&rc).and_then(|c| keys.get(&c).cloned()).unwrap_or_else(|| me.to_string())
}

fn recipient_for(
    m: &Row,
    is_dm: bool,
    me: &str,
    names: &[String],
    keys: &BTreeMap<String, String>,
) -> Option<String> {
    if is_dm {
        if let Some(dm) = m.get("dm").filter(|v| truthy(Some(v))) {
            let dm_s = crate::render::py_str(dm);
            canonical(&dm_s)
                .filter(|c| names_match(c, names))
                .map(|_| {
                    let shown = m
                        .get("dm_display")
                        .filter(|v| truthy(Some(v)))
                        .map(crate::render::py_str)
                        .unwrap_or_else(|| dm_s.clone());
                    let trimmed = shown.trim().trim_start_matches('@');
                    if crate::names::is_seat_token(trimmed) {
                        trimmed.to_string()
                    } else {
                        dm_s.trim().trim_start_matches('@').to_string()
                    }
                })
        } else if !(truthy(m.get("ack")) || truthy(m.get("react")) || truthy(m.get("ambient"))) {
            Some(me.to_string())
        } else {
            None
        }
    } else {
        recipients(m, keys, false)
            .into_iter()
            .find(|(c, _)| names_match(c, names))
            .map(|(_, shown)| shown)
    }
}

fn get<'a>(row: &'a Row, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).unwrap_or("")
}

fn mention_in(lead: &str, names: &[String]) -> bool {
    let t: Vec<char> = lead.chars().collect();
    names.iter().filter(|n| !n.is_empty()).any(|n| {
        let n: Vec<char> = n.to_lowercase().chars().collect();
        (0..t.len()).any(|i| {
            if t[i] != '@' || (i > 0 && (t[i - 1].is_ascii_alphanumeric() || "._\u{60}-".contains(t[i - 1]))) || i + 1 + n.len() > t.len() {
                return false;
            }
            let word: String = t[i + 1..i + 1 + n.len()].iter().collect::<String>().to_lowercase();
            if word.chars().collect::<Vec<_>>() != n {
                return false;
            }
            let after = &t[i + 1 + n.len()..];
            match after.first() {
                None => true,
                Some('/') => after.get(1).is_some_and(|c| c.is_ascii_alphanumeric()),
                Some('.') => !after.get(1).is_some_and(|c| c.is_ascii_alphanumeric() || "_\u{60}-".contains(*c)),
                Some(&c) => !(c.is_ascii_alphanumeric() || "_/\u{60}-".contains(c)),
            }
        })
    })
}

/// pendingview.is_invite.
pub(crate) fn is_invite(row: &Row, names: &[String]) -> bool {
    if truthy(row.get("react")) || truthy(row.get("ack")) {
        return false;
    }
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or("");
    if !text.contains(INVITE_TAG) || names_match(get(row, "from"), names) {
        return false;
    }
    if truthy(row.get("dm")) && !names_match(get(row, "dm"), names) {
        return false;
    }
    let lead = address::lead_tokens(text);
    lead.contains(INVITE_TAG) && mention_in(&lead, names)
}

impl Pending<'_> {
    pub(crate) fn owner_names(&self) -> Vec<String> {
        crate::needs_act::owner_names(&self.settings)
    }

    /// inbox._next: the one step that clears a row from the list.
    fn next_step(&self, m: &Row, room: &str, own: &str, names: &[String], v: &Verifier) -> String {
        let rid = get(m, "id");
        if let Some(own_next) = m.get("next").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if is_machine(get(m, "from")) && v.verify(m).0 == "VERIFIED" {
                return launder(own_next);
            }
        }
        if room.starts_with("meld-") && !room.starts_with("meld-0-standing-") {
            return format!("fleet chat meld recv {room}");
        }
        // From a shared room, where they see no answer but one to this row.
        if m.contains_key("shared") {
            return format!("answer it: fleet chat post --room {room} --reply-to {rid} 'your answer'");
        }
        // A person has no lane of his own to be written to: the answer to his row goes where the row is, and whatever he says to an
        // agent alone waits for one.
        if crate::store::is_person_lane(room) {
            return format!("your text on the next lines, EOF alone on the last; answer it: {}", crate::render::reply_header(rid));
        }
        if is_ask(m, names) {
            if room == own || room.starts_with(crate::store::DM_PREFIX) || room.starts_with("meld-0-standing-") {
                return format!("answer it: fleet chat dm {} 'your answer'", seat_label(get(m, "from")));
            }
            return format!("answer it: fleet chat post --room {room} --reply-to {rid} 'your answer'");
        }
        "none; answer only if it asks something".to_owned()
    }

    /// inbox._class.
    fn class_of(&self, m: &Row, names: &[String], seats: Option<&BTreeSet<String>>, owners: &[String], v: &Verifier) -> &'static str {
        let frm = get(m, "from").trim();
        if owners.contains(&frm.to_lowercase()) {
            return "owner";
        }
        let service = seats.is_some_and(|s| is_machine(frm) || !s.contains(&canonical(frm).unwrap_or_default()));
        let act = address::declared_act(fleetd_infra::chat_lead::heard(m).unwrap_or("")) || is_ask(m, names) || is_invite(m, names)
            || (service && crate::store::is_verify_sender(frm) && v.verify(m).0 == "VERIFIED");
        match (service, act) {
            (true, true) => "service_act",
            (true, false) => "service",
            (false, true) => "act",
            (false, false) => "seat",
        }
    }

    fn owed_items(&self, seat: &str, lane_shown: &BTreeMap<String, Line>, v: &Verifier, shut: &dyn Fn(&str) -> bool) -> (Vec<Item>, Vec<crate::pending::Fault>, i64, i64) {
        let setup = self.seat_setup(seat);
        let own = dm_room(seat);
        let mut memo = ConsumeMemo::new(&setup.rows);
        let mut faults = setup.faults.clone();
        let dropped_before = crate::rotate_flush::dropped_before(self.store, self.settings, setup.now);
        let mut items: Vec<Item> = Vec::new();
        let mut unjudged = 0i64;
        let mut acks_by_room: std::collections::HashMap<String, (std::sync::Arc<crate::pending::AckMap>, Option<String>)> =
            std::collections::HashMap::new();
        let mut lazy_files = crate::owedindex::OpenFiles::default();
        let whole = crate::delivery::whole_ids(self.store, seat).unwrap_or_default();
        for owe in setup.owes.iter().filter(|owe| !shut(&owe.room)) {
            let Some((rc, st)) = self.judge_one_owe(&setup, owe, &mut acks_by_room, &mut memo, &mut faults) else { continue };
            let room = &owe.room;
            let is_dm = crate::store::slug(room).starts_with(crate::store::DM_PREFIX);
            if dropped_before.is_some_and(|cut| owe.ts_epoch.is_some_and(|ts| ts < cut)) && !setup.owners.contains(&owe.frm) {
                unjudged += 1;
                continue;
            }
            let loaded;
            let m = match &owe.row {
                Some(row) => row,
                None => match crate::owedindex::load_meta_row(self.store, &mut lazy_files, owe) {
                    Ok(row) => {
                        loaded = row;
                        &loaded
                    }
                    Err(why) => {
                        faults.push(crate::pending::Fault { kind: "row".into(), r#where: room.clone(), reason: why.to_owned() });
                        continue;
                    }
                },
            };
            let text = crate::render::shown(self.settings, m);
            if st == "seen" && address::declared_fyi_for(fleetd_infra::chat_lead::heard(m).unwrap_or(""), &setup.names) {
                continue;
            }
            let id = get(m, "id").to_string();
            let shown = if is_dm { lane_shown.get(&id) } else { None };
            let his = crate::needs_act::bears_owner_name(m, &setup.owners);
            let body = match shown {
                _ if his => one_line(&text),
                Some(line) => {
                    let whole = one_line(&text);
                    if line.partial {
                        at_read_cut(whole, &id)
                    } else {
                        whole
                    }
                }
                None => {
                    let whole = one_line(&text);
                    let shown = clip(&whole, TEXT);
                    if shown != whole {
                        format!("{shown} [\u{60}{}\u{60} prints it whole]", crate::render::whole_command(&id))
                    } else {
                        shown
                    }
                }
            };
            let state = match st {
                "seen" => "read",
                "unknown" => "unknown",
                _ => "unread",
            };
            items.push(Item {
                id: id.clone(),
                r#where: if is_dm { "dm".into() } else { format!("#{room}") },
                from: format!("← {}", crate::render::helper_sender_label(m).unwrap_or_else(|| seat_label(get(m, "from")))),
                state,
                ts: m.get("ts").cloned(),
                text: body,
                next: self.next_step(m, room, &own, &setup.names, v),
                room: room.clone(),
                cls: self.class_of(m, &setup.names, setup.seats.as_ref(), &setup.owners, v),
                row: m.clone(),
                his,
                shown: whole.contains(&owe.rid) || memo.cursor_past(room, &rc, owe.dev, owe.ino, owe.end),
                folded: None,
            });
        }
        faults.retain(|fault| !shut(&fault.r#where));
        (items, faults, setup.now, unjudged)
    }
    /// or absent from the seat roster — matching [`Self::class_of`]).
    fn is_service_sender(&self, frm: &str, keys: &BTreeMap<String, String>, owners: &[String]) -> bool {
        let frm = frm.trim();
        if frm.is_empty() {
            return true;
        }
        if owners.contains(&frm.to_lowercase()) {
            return false;
        }
        crate::store::is_service_name(self.settings, frm)
            || !keys.contains_key(&canonical(frm).unwrap_or_default())
    }

    /// Batch pass over `owedindex::query_batch` returning `(count, oldest_epoch)` per seat, or `Err(why)` on any fault.
    /// `rows` also hands back the owed rows themselves, oldest first, and asks the index to load each row's text.
    fn owed_batch(&self, seats: &[String], want: BatchWant) -> BTreeMap<String, Batched> {
        let BatchWant { rows: want_rows, require_age, comms_liveness } = want;
        if seats.is_empty() {
            return BTreeMap::new();
        }
        let (rows, failed) = roster::roster_checked_shared(self.store);
        if failed {
            return seats.iter().map(|s| (s.clone(), Err("chat roster did not read".into()))).collect();
        }
        let now = crate::readop::now_epoch();
        let alias_map = roster::load_alias_map(self.store);
        let mut seat_meta: Vec<(String, Vec<String>, BTreeSet<String>)> = Vec::with_capacity(seats.len());
        let mut queries: Vec<crate::owedindex::Query<'_>> = Vec::with_capacity(seats.len());
        for seat in seats {
            let mut names = vec![seat.clone()];
            let norm = seat.trim().to_lowercase();
            let mut seat_aliases = alias_map.get(&norm).cloned().unwrap_or_default();
            seat_aliases.insert(norm);
            for a in seat_aliases.into_iter().chain(roster::alias_names(seat, &rows, now)) {
                if !names.iter().any(|n| recipient_matches(n, &a)) {
                    names.push(a);
                }
            }
            let my_lanes: BTreeSet<String> = names.iter().map(|n| dm_room(n)).collect();
            let mut query_names: BTreeSet<String> = names.iter().filter_map(|n| canonical(n)).collect();
            for lane in &my_lanes {
                if crate::readop::dm_lane_allowed_for(self.store, &my_lanes, lane) {
                    query_names.insert(format!("room:{lane}"));
                }
            }
            queries.push(crate::owedindex::Query::To { names: query_names, only_from_fold: None });
            seat_meta.push((seat.clone(), names, my_lanes));
        }
        if want_rows {
            for (_, names, _) in &seat_meta {
                queries.push(crate::owedindex::Query::LaneAsks(names.iter().filter_map(|n| canonical(n)).collect()));
            }
        }
        let mut batch_faults = Vec::new();
        let mut owed_batches =
            crate::owedindex::query_batch_meta_with(self.store, &queries, comms_liveness, false, &mut batch_faults);
        let mut lane_asks = owed_batches.split_off(seat_meta.len()).into_iter();
        let keys = seat_keys(self.store, &rows);
        let owners = self.owner_names();
        let dropped_before = crate::rotate_flush::dropped_before(self.store, self.settings, now);
        const OWED_ASK_AFTER_S: i64 = 1_800;
        let ask_after = OWED_ASK_AFTER_S;
        const OWED_ASK_SEEN_AFTER_S: i64 = 7_200;
        let ask_seen_after = OWED_ASK_SEEN_AFTER_S;
        let ask_zone = crate::askdue::zone(self.settings);
        let mut memo = ConsumeMemo::new(&rows);
        // Each recipient's newest hook edge, read once per batch: the seat-activity half of "engaged".
        let mut work_edges: std::collections::HashMap<String, Option<f64>> = std::collections::HashMap::new();
        let mut acks_by_room: std::collections::HashMap<String, (std::sync::Arc<crate::pending::AckMap>, Option<String>)> =
            std::collections::HashMap::new();
        let mut lazy_row_files = crate::owedindex::OpenFiles::default();
        // The reminder says an ask for this long, wherever the seat's cursor was armed.
        let said_since = now - crate::owedasks::Settings::of(self.store).horizon_s;
        let mut out = BTreeMap::new();
        for ((seat, names, my_lanes), raw_owes) in seat_meta.into_iter().zip(owed_batches) {
            let mut dm_allowed_memo: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
            // An index room is its own slug (`scan_rooms_into` lists no other): none of the many owes is slugged again.
            let mut owes: Vec<_> = raw_owes
                .into_iter()
                .filter(|o| !o.room.starts_with(crate::store::DM_PREFIX) || dm_allowed_memo.get(&o.room).copied().unwrap_or_else(|| {
                    let ok = crate::readop::dm_lane_allowed_for(self.store, &my_lanes, &o.room);
                    dm_allowed_memo.insert(o.room.clone(), ok);
                    ok
                }))
                .collect();
            let mut seat_faults = batch_faults.clone();
            let me = canonical(&seat).unwrap_or_else(|| seat.clone());
            let mut paged: BTreeSet<String> = BTreeSet::new();
            let mut gate = None;
            let mut own_ids = crate::span_index::RoomIdBatch::new(self.store);
            for mut owe in lane_asks.next().unwrap_or_default() {
                if owe.rid.is_empty() || paged.contains(&owe.rid) || !owe.ts_epoch.is_some_and(|at| at >= said_since) {
                    continue;
                }
                let gate = gate.get_or_insert_with(|| crate::ackop::AckGate::for_seat(self.store, &seat));
                if !crate::owedasks::in_anothers_lane(&mut own_ids, self.store, gate, &owe) {
                    continue;
                }
                match crate::owedindex::load_meta_row(self.store, &mut lazy_row_files, &owe) {
                    Ok(row) if (is_ask(&row, &names) || crate::pending::is_invite(&row, &names)) && gate.allows(&owe.room, &row) => {
                        owe.row = Some(row);
                        paged.insert(owe.rid.clone());
                        owes.push(owe);
                    }
                    Ok(_) => {}
                    Err(why) => seat_faults.push(crate::pending::Fault { kind: "row".into(), r#where: owe.room.clone(), reason: why.to_owned() }),
                }
            }
            if !seat_faults.is_empty() {
                let touched_rooms: BTreeSet<String> = owes.iter().map(|o| o.room.clone()).collect();
                crate::readop::filter_dm_faults(self.store, &mut seat_faults, &my_lanes, &touched_rooms, false);
            }
            let mut count = 0i64;
            let mut unjudged = 0i64;
            let mut oldest: Option<(f64, &str)> = None;
            let mut owed: Vec<OwedRow> = Vec::new();
            for owe in &owes {
                let room = &owe.room;
                let is_dm = room.starts_with(crate::store::DM_PREFIX);
                if names_match(&owe.frm, &names) && !owe.helper_dm {
                    continue;
                }
                if comms_liveness && (owe.closed_meld_outcome || owe.room_meld_closed) {
                    continue;
                }
                // The reminder says a fleet service's [ACT] ask, so the rows list it; its plain rows and the Layer 7 count do not.
                let service = comms_liveness && self.is_service_sender(&owe.frm, &keys, &owners);
                let recent = want_rows && owe.ts_epoch.is_some_and(|at| at >= said_since);
                // The ask horizon binds both arms: inside it the count says a baselined or seen ask as the rows do.
                let recent_ask = owe.ts_epoch.is_some_and(|at| at >= said_since);
                if service && !(recent && owe.explicit_ask) {
                    continue;
                }
                // A paged row's lane is another's, so its lane names no recipient: the ask itself put it to this seat.
                let rc = if paged.contains(&owe.rid) {
                    Some(me.clone())
                } else if let Some(m) = &owe.row {
                    recipient_for(m, is_dm, &me, &names, &keys)
                } else if is_dm {
                    if owe.has_dm {
                        owe.to.iter().find(|c| names_match(c, &names)).cloned()
                    } else {
                        Some(me.clone())
                    }
                } else {
                    owe.to
                        .iter()
                        .find_map(|c| names_match(c, &names).then(|| keys.get(c)).flatten().cloned())
                };
                let Some(rc) = rc.map(|rc| on_roster(rc, &me, &keys)) else { continue };
                let too_old = dropped_before.is_some_and(|cut| owe.ts_epoch.is_some_and(|ts| ts < cut)) && !owners.contains(&owe.frm);
                // Comms rows no consume state can count go before the dear step, a cursor file read per room and seat: an
                // [FYI] row; a row asking nothing that its seat was seen after; and, where only the count is asked, one
                // too old to judge.
                if comms_liveness
                    && (owe.declared_fyi_only
                        || (too_old && !want_rows)
                        || (!owe.explicit_ask && self.seen_since(&rc, owe.ts_epoch, &mut memo)))
                {
                    continue;
                }
                let (acks, ack_fault) = acks_by_room
                    .entry(room.clone())
                    .or_insert_with(|| crate::pending::ack_map_shared(self.store, room));
                if let Some(why) = ack_fault {
                    seat_faults.push(crate::pending::Fault { kind: "acks".into(), r#where: room.clone(), reason: why.clone() });
                }
                let mut row_faults = Vec::new();
                let st = self.consume_state_meta(
                    room,
                    owe.dev,
                    owe.ino,
                    owe.end,
                    &owe.rid,
                    &owe.frm,
                    owe.ts_epoch,
                    &rc,
                    acks,
                    &mut memo,
                    false,
                    &mut row_faults,
                );
                seat_faults.extend(row_faults);
                // A cursor armed past an unanswered ask reads it as seen, not as paid.
                let st = if recent_ask && owe.explicit_ask && st == "baselined" { "seen" } else { st };
                if st == "acted" || st == "baselined" || (st == "seen" && owe.declared_fyi_only) {
                    continue;
                }
                let lazy_row = if owe.row.is_none() && comms_liveness && owe.explicit_ask {
                    match crate::owedindex::load_meta_row(self.store, &mut lazy_row_files, owe) {
                        Ok(row) => Some(row),
                        Err(why) => {
                            seat_faults.push(crate::pending::Fault {
                                kind: "row".into(),
                                r#where: room.clone(),
                                reason: why.to_owned(),
                            });
                            continue;
                        }
                    }
                } else {
                    None
                };
                let row_ref = owe.row.as_ref().or(lazy_row.as_ref());
                if service && !row_ref.is_some_and(|m| crate::pending::is_named_ask(m, &names) || crate::pending::is_invite(m, &names)) {
                    continue;
                }
                // An invite to a meeting that has ended is owed by nobody, as the reminder has it.
                if row_ref.is_some_and(|m| crate::pending::is_invite(m, &names) && crate::owedasks::invite_over(self.store, &seat, get(m, "text"), room, now as f64)) {
                    continue;
                }
                let fyi_for_me = owe.declared_fyi_only
                    || row_ref.is_some_and(|m| address::declared_fyi_for(fleetd_infra::chat_lead::heard(m).unwrap_or(""), &names));
                if st == "seen" && fyi_for_me {
                    continue;
                }
                if comms_liveness && fyi_for_me {
                    continue;
                }
                if comms_liveness && st == "seen" {
                    if !owe.explicit_ask {
                        continue;
                    }
                    if let Some(m) = row_ref {
                        let is_dm_act = is_dm && !owe.has_dm && address::declared_act(fleetd_infra::chat_lead::heard(m).unwrap_or(""));
                        // A seen [ASK] with no [ACT] is owed only as long as the other asks are said.
                        let named = recent_ask && crate::pending::is_named_ask(m, &names);
                        if !(named || is_ask(m, &names) || crate::pending::is_invite(m, &names) || is_dm_act) {
                            continue;
                        }
                    }
                }
                if too_old {
                    unjudged += 1;
                    continue;
                }
                count += 1;
                let at = match (row_ref, owe.ts_epoch) {
                    (Some(m), Some(ts)) if is_ask(m, &names) => {
                        let engaged = st == "seen" && {
                            let edge = *work_edges
                                .entry(rc.clone())
                                .or_insert_with(|| roster::seat_work_edge(self.store, &rc, now as f64));
                            edge.is_some_and(|e| e > ts as f64)
                        };
                        Some((crate::askdue::owed_from_engaged(
                            get(m, "text"), ts, ask_after, ask_seen_after, &ask_zone, engaged,
                        ) - ask_after) as f64)
                    }
                    (_, ts) => ts.map(|s| s as f64),
                };
                if let Some(at) = at {
                    if oldest.is_none_or(|(prev, _)| at < prev) {
                        oldest = Some((at, &owe.rid));
                    }
                } else if require_age {
                    seat_faults.push(crate::pending::Fault { kind: "timestamp".into(), r#where: room.clone(), reason: "owed row has no readable timestamp".into() });
                }
                if want_rows {
                    let display_loaded = if row_ref.is_none() {
                        match crate::owedindex::load_meta_row(self.store, &mut lazy_row_files, owe) {
                            Ok(row) => Some(row),
                            Err(why) => {
                                seat_faults.push(crate::pending::Fault {
                                    kind: "row".into(),
                                    r#where: room.clone(),
                                    reason: why.to_owned(),
                                });
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let display_row = row_ref.or(display_loaded.as_ref());
                    owed.push(OwedRow {
                        id: owe.rid.clone(),
                        room: room.clone(),
                        from: display_row
                            .and_then(crate::render::helper_sender_label)
                            .unwrap_or_else(|| owe.frm.clone()),
                        at: at.map(|a| a as i64).or(owe.ts_epoch),
                        text: display_row.map(|m| get(m, "text").to_string()),
                        his: display_row.is_some_and(|m| crate::needs_act::bears_owner_name(m, &owners)),
                    });
                }
            }
            if want_rows {
                owed.sort_by_key(|r| (r.at.unwrap_or(i64::MAX), r.id.clone()));
            }
            let res = if seat_faults.is_empty() {
                Ok((count, oldest.map(|(at, id)| (at, id.to_string())), owed, unjudged))
            } else {
                Err(seat_faults.iter().map(|f| format!("{}: {}", f.r#where, f.reason)).collect::<Vec<_>>().join("; "))
            };
            out.insert(seat, res);
        }
        out
    }

    /// Count owed inbox rows per seat in one batch pass over `owedindex::query_batch`, matching
    /// [`Self::owed_items`]'s recipient, DM-privacy, ack, and seen-FYI rules. Returns `None` for any
    /// seat whose roster, owed index, ack file, or cursor read hit a fault (fail-closed: never `Some(0)`).
    pub fn owed_counts(&self, seats: &[String]) -> BTreeMap<String, Option<i64>> {
        let want = BatchWant { rows: false, require_age: false, comms_liveness: false };
        self.owed_batch(seats, want).into_iter().map(|(s, r)| (s, r.ok().map(|(c, ..)| c))).collect()
    }

    /// Oldest unanswered owed inbox row timestamp (epoch seconds) per seat in one batch pass, or `Err(why)` on fault.
    #[cfg(test)]
    pub(crate) fn oldest_owed_at(&self, seats: &[String]) -> BTreeMap<String, Result<Option<f64>, String>> {
        let want = BatchWant { rows: false, require_age: true, comms_liveness: false };
        self.owed_batch(seats, want).into_iter().map(|(s, r)| (s, r.map(|(_, oldest, ..)| oldest.map(|(at, _)| at)))).collect()
    }

    /// How many addressed rows each seat owes, and its oldest one's time and id, in one batch pass, or `Err(why)` on fault.
    /// Excludes baselined rows, machine/service broadcasts, closed melds, and already-seen non-ask mentions, while keeping
    /// unread (`sent`) peer/owner addressed rows and unanswered peer/owner `[ACT]`/`[MELD-INVITE]` rows. Layer 7 names this
    /// count and that age; `fleet chat pending` lists the rows [`Self::comms_owed_rows`] reads from the same pass.
    pub fn comms_owed(&self, seats: &[String]) -> BTreeMap<String, CommsOwed> {
        let want = BatchWant { rows: false, require_age: true, comms_liveness: true };
        self.owed_batch(seats, want)
            .into_iter()
            .map(|(s, r)| (s, r.map(|(count, oldest, ..)| oldest.map(|(at, id)| (count, at, id)))))
            .collect()
    }

    /// The rows `seat` owes an answer to, oldest first: the INBOUND half of `fleet chat pending`. The count and the rows
    /// come from ONE pass under [`Self::comms_owed`]'s filter, plus what the reminder names and Layer 7 does not count: a
    /// service's explicit ask, and an ask put to the seat in another's DM lane. The last
    /// number is the asks too old to judge (`rotate_flush::dropped_before`): neither counted nor listed.
    pub fn comms_owed_rows(&self, seat: &str) -> Result<(i64, Vec<OwedRow>, i64), String> {
        self.comms_owed_rows_of(std::slice::from_ref(&seat.to_string())).remove(seat).unwrap_or_else(|| Err("the owed rows did not read".into()))
    }

    /// [`Self::comms_owed_rows`] of many seats, by seat, in one pass.
    #[allow(clippy::type_complexity)]
    pub fn comms_owed_rows_of(&self, seats: &[String]) -> BTreeMap<String, Result<(i64, Vec<OwedRow>, i64), String>> {
        let want = BatchWant { rows: true, require_age: true, comms_liveness: true };
        self.owed_batch(seats, want).into_iter().map(|(seat, read)| (seat, read.map(|(count, _, rows, unjudged)| (count, rows, unjudged)))).collect()
    }

    /// The asks another seat or the owner put to `seat` that it has neither answered nor acked, the owner's first, then the
    /// newest: inside `chat.owed_ask_horizon_s` a row put to it and marked [ACT] or [ASK], a meld invite or a sealed `<ask>`
    /// (`pending::waits_for_answer`); inside `chat.read_ask_horizon_s` a plain or [STANDING] row that asks for a read, names a
    /// commit or asks a question (`pending::waits_for_read`). The owner marks nothing, so his rows count by the ask heuristic
    /// (`needs_act::asks`). Never a machine's row, an [FYI], a plain report, or one in a closed meld. The pace pass puts them to
    /// a seat past its pace (fleetd-planner autoswitch/pace.rs). `Err` when none was found and a read met a fault.
    pub fn open_asks(&self, seat: &str) -> Result<Vec<OpenAsk>, String> {
        self.open_asks_at(seat, crate::readop::now_epoch())
    }

    /// Whether `row`, just written, is an ask of `seat` ([`Self::open_asks`]'s test, without its clocks): what rings a seat that
    /// answers asks only. A machine's row is none; an owner's rings by its own mark.
    pub(crate) fn asks_seat(&self, row: &Row, names: &[String]) -> bool {
        let asks = |text: &str| crate::needs_act::asks(self.settings, text);
        if !crate::pending::waits_for_answer(row, names) && !crate::pending::waits_for_read(row, names, &asks) {
            return false;
        }
        let (rows, failed) = roster::roster_checked_shared(self.store);
        failed || !self.is_service_sender(get(row, "from"), &seat_keys(self.store, &rows), &self.owner_names())
    }

    fn open_asks_at(&self, seat: &str, now: i64) -> Result<Vec<OpenAsk>, String> {
        let setup = self.seat_setup(seat);
        let ask_names: Vec<String> = std::iter::once(seat.to_string()).chain(roster::aliases_for(self.store, seat)).collect();
        const OWED_ASK_HORIZON_S: i64 = 86_400;
        let horizon = OWED_ASK_HORIZON_S;
        let read_horizon = crate::pending::READ_ASK_HORIZON_S;
        let asks = |text: &str| crate::needs_act::asks(self.settings, text);
        let mut memo = ConsumeMemo::new(&setup.rows);
        let mut faults = setup.faults.clone();
        let mut acks_by_room: std::collections::HashMap<String, (std::sync::Arc<crate::pending::AckMap>, Option<String>)> =
            std::collections::HashMap::new();
        let mut candidates: Vec<(&crate::owedindex::OweMeta, &'static str)> = Vec::new();
        for owe in &setup.owes {
            // Horizon filter in RAM first: skips historical rows without touching acks, cursors, or row spans.
            if !owe.ts_epoch.is_some_and(|at| (0..=horizon).contains(&(now - at))) {
                continue;
            }
            // Service-sender filter in RAM matching class_of (owner/act/seat only).
            if !setup.failed && !owe.frm.is_empty() && !setup.owners.contains(&owe.frm) && (is_machine(&owe.frm) || !setup.keys.contains_key(&owe.frm)) {
                continue;
            }
            let Some((_rc, st)) = self.judge_one_owe(&setup, owe, &mut acks_by_room, &mut memo, &mut faults) else { continue };
            candidates.push((owe, st));
        }
        // Check closed minted melds ONCE per candidate room using owedindex's cached RoomState::meld_closed
        // (never calling rows::read_checked_render per item!).
        let candidate_rooms: BTreeSet<&str> = candidates.iter().map(|(o, _)| o.room.as_str()).collect();
        let closed_melds = crate::owedindex::closed_melds(self.store, candidate_rooms);
        let v = Verifier::new(self.store);
        let mut lazy_files = crate::owedindex::OpenFiles::default();
        let mut matched: Vec<(bool, Option<i64>, OpenAsk)> = Vec::new();
        for (owe, st) in candidates {
            if closed_melds.contains(owe.room.as_str()) {
                continue;
            }
            let loaded;
            let m = match &owe.row {
                Some(row) => row,
                None => match crate::owedindex::load_meta_row(self.store, &mut lazy_files, owe) {
                    Ok(row) => {
                        loaded = row;
                        &loaded
                    }
                    Err(why) => {
                        faults.push(crate::pending::Fault { kind: "row".into(), r#where: owe.room.clone(), reason: why.to_owned() });
                        continue;
                    }
                },
            };
            let text = get(m, "text");
            if st == "seen" && address::declared_fyi_for(text, &setup.names) {
                continue;
            }
            let cls = self.class_of(m, &setup.names, setup.seats.as_ref(), &setup.owners, &v);
            let at = epoch(m.get("ts"));
            let ok = matches!(cls, "owner" | "act" | "seat")
                && at.is_some_and(|at| (0..=horizon).contains(&(now - at)))
                && !crate::pending::says_no_reply(m)
                && (crate::pending::waits_for_answer(m, &ask_names)
                    || (at.is_some_and(|at| now - at < read_horizon) && crate::pending::waits_for_read(m, &ask_names, &asks))
                    || (cls == "owner" && crate::pending::names_seat(m, text, &ask_names)
                        && !address::declared_fyi(text) && asks(text)));
            if ok {
                matched.push((
                    cls != "owner",
                    at,
                    OpenAsk {
                        id: get(m, "id").to_string(),
                        room: owe.room.clone(),
                        from: get(m, "from").to_string(),
                        at,
                        seen: st == "seen",
                        act: address::declared_act(text),
                        start: owe.start,
                    },
                ));
            }
        }
        matched.sort_by_key(|(not_owner, at, _)| (*not_owner, std::cmp::Reverse(*at)));
        let open: Vec<OpenAsk> = matched.into_iter().map(|(_, _, a)| a).collect();
        if open.is_empty() && !faults.is_empty() {
            return Err(faults.iter().map(|f| format!("{}: {}", f.r#where, f.reason)).collect::<Vec<_>>().join("; "));
        }
        Ok(open)
    }

    /// The rows the inbox lists UNREAD for `seat`, newest first, each with its room (None for its DM lane) and its stamp: what the beacon pass types a pane seat's read for (beaconpass `rearm_pass`), so the pane wake and `fleet chat read --dm` name one set.
    pub(crate) fn unread_newest_first(&self, seat: &str, held: &BTreeSet<String>, may: &dyn Fn(&Row, Option<&str>, &Verifier) -> bool) -> Vec<(Row, Option<String>, f64)> {
        let v = Verifier::new(self.store);
        let (items, _faults, _now, _unjudged) = self.owed_items(seat, &BTreeMap::new(), &v, &|_| false);
        let mut items: Vec<_> = items
            .into_iter()
            .filter(|it| (it.state == "unread" || it.state == "read" && !it.shown && held.contains(&it.id)) && may(&it.row, it.r#where.strip_prefix('#'), &v))
            .rev()
            .collect();
        items.sort_by_cached_key(|it| {
            let proven_console = crate::wake::speaker_header(&it.row, self.settings).starts_with(crate::names::OWNER_HEADER);
            let is_dm = it.r#where.strip_prefix('#').is_none();
            std::cmp::Reverse((proven_console, proven_console && is_dm, commit_key(&it.row).unwrap_or(0)))
        });
        items.into_iter().map(|it| {
            let room = it.r#where.strip_prefix('#').map(str::to_owned);
            let at = epoch(it.ts.as_ref()).map_or(0.0, |s| s as f64);
            (it.row, room, at)
        }).collect()
    }

    /// Whether a row of `room` other than `id` waits for `seat` that it was never shown; also when that did not read.
    pub(crate) fn others_wait(&self, seat: &str, room: &str, id: &str) -> bool {
        let (items, faults, ..) = self.owed_items(seat, &BTreeMap::new(), &Verifier::new(self.store), &|_| false);
        !faults.is_empty() || items.iter().any(|it| !it.shown && it.id != id && crate::store::slug(&it.room) == crate::store::slug(room))
    }

    /// The messages a turn of `seat` could be started for, oldest first: every row addressed to it that it has neither
    /// answered nor acked, with whether it still waits. A row only the seat's own beat passed was never shown, so it waits.
    pub(crate) fn turn_rows(&self, seat: &str) -> Vec<TurnRow> {
        let v = Verifier::new(self.store);
        let names: Vec<String> = std::iter::once(seat.to_string()).chain(roster::aliases_for(self.store, seat)).collect();
        let asks: BTreeSet<String> = self.open_asks(seat).unwrap_or_default().into_iter().map(|ask| ask.id).collect();
        let (mut items, ..) = self.owed_items(seat, &BTreeMap::new(), &v, &|_| false);
        items.retain(|it| matches!(it.state, "unread" | "read") && !address::declared_fyi_for(get(&it.row, "text"), &names));
        items.sort_by_key(|it| commit_key(&it.row).unwrap_or(0));
        items.into_iter().map(|it| TurnRow {
            waits: it.state == "unread" || !it.shown || asks.contains(&it.id),
            from: get(&it.row, "from").to_string(),
            room: it.room,
            id: it.id,
        }).collect()
    }

    /// The inbox replaces the raw DM page. Only bodies surviving its own fold, cap
    /// and preview budget were actually shown. Keep the room for each receipt.
    pub(crate) fn inbox_shown(&self, seat: &str, lane_shown: &BTreeMap<String, Line>, unfold: bool, limit: Option<i64>, spell: &str, for_later: Option<&crate::look::ForLater<'_>>, shut: &dyn Fn(&str) -> bool)
        -> (Vec<String>, BTreeMap<String, Vec<String>>) {
        let mut whole = BTreeMap::<String, Vec<String>>::new();
        let mut listed: Vec<(String, String, usize)> = Vec::new();
        let v = Verifier::new(self.store);
        let (mut items, faults, now, unjudged) = self.owed_items(seat, lane_shown, &v, shut);
        let found = items.len();
        items.retain(|it| !for_later.is_some_and(|kept| kept.keeps(&it.row)));
        let waiting = for_later.and_then(|kept| kept.said(found - items.len()));
        let unjudged_note = if unjudged > 0 {
            format!(
                "; {unjudged} older {} not judged: after 7 days an answer can have left memory.",
                if unjudged == 1 { "row" } else { "rows" }
            )
        } else {
            String::new()
        };
        const INBOX_ORDER: [&str; 5] = ["owner", "act", "seat", "service_act", "service"];
        let mut order: Vec<String> = Vec::new();
        for c in INBOX_ORDER.iter().chain(CLASSES.iter()).map(|c| c.to_string()) {
            if !order.contains(&c) {
                order.push(c);
            }
        }
        let all = items.len();
        let mut settled = 0usize;
        if !unfold {
            // What was shown to the seat and what `fleet chat pending` says it owes are one answer: a row it was shown and
            // owes nothing for is counted, never listed. A row its last beat alone passed was never shown to it. What a person
            // said to it alone stands until it answers: nobody else sees that it did not.
            if let Ok((_, owed, _)) = self.comms_owed_rows(seat) {
                let owed: BTreeSet<&str> = owed.iter().map(|r| r.id.as_str()).collect();
                items.retain(|it| it.his || crate::store::is_person_lane(&it.room) || it.state != "read" || !it.shown || owed.contains(it.id.as_str()));
                settled = all - items.len();
                for it in items.iter_mut().filter(|it| it.state == "read" && !owed.contains(it.id.as_str())) {
                    it.state = "unread";
                }
            }
        }
        let settled_line = (settled > 0).then(|| {
            let (rows, ask) = if settled == 1 { ("row", "asks") } else { ("rows", "ask") };
            format!("  not listed: {settled} {rows} you were shown that {ask} nothing of you now; all of them: {spell} --full --last {all}")
        });
        let rank = |c: &str| order.iter().position(|o| o == c).unwrap_or(CLASSES.len());
        items.sort_by_key(|x| (!x.his, rank(x.cls), -(commit_key(&x.row).unwrap_or(0))));
        let (items, folded) = if unfold { (items, Vec::new()) } else { self.fold(items, now) };
        if items.is_empty() && faults.is_empty() && folded.is_empty() {
            let head = format!("fleet chat inbox (as {}): nothing waits for you: no row in your DM lane or a room is new to you or owes your answer, and no ask, decision or task of yours waits{unjudged_note}; what you sent is \u{60}fleet chat pending --outbound\u{60}", seat_label(seat));
            return (waiting.into_iter().chain([head]).chain(settled_line).collect(), whole);
        }
        const INBOX_ROWS: usize = 20;
        let cap = limit.filter(|l| *l > 0).map(|l| l as usize).unwrap_or(INBOX_ROWS);
        let total = items.len() + folded.len();
        let his = items.iter().take_while(|x| x.his).count();
        let cap = cap.max(his);
        let more = if items.len() > cap { format!(" — showing {cap}; {} more not listed (\u{60}{spell} --last {total}\u{60} lists them)", items.len() - cap) } else { String::new() };
        let folded_note = if folded.is_empty() { String::new() } else { format!("; {} folded below", folded.len()) };
        let mut out: Vec<String> = waiting.into_iter().collect();
        // Each row printed: its line, the row, and what stands before and after its text there.
        let mut printed: Vec<(usize, &Item, String, String)> = Vec::new();
        out.push(format!("fleet chat inbox (as {}): {total} waiting{more}{folded_note}{unjudged_note}", seat_label(seat)));
        if !items.is_empty() {
            let mut count: BTreeMap<&str, usize> = BTreeMap::new();
            for it in &items {
                *count.entry(it.state).or_default() += 1;
            }
            let words = [("unread", "UNREAD"), ("read", "READ, not answered"), ("unknown", "UNKNOWN"), ("waiting", "WAITING on someone else")];
            let counted = words.iter().filter_map(|(k, w)| count.get(k).map(|n| format!("{n} {w}"))).collect::<Vec<_>>().join(", ");
            let sent = format!("sent to you, in your DM lane and rooms: {counted}");
            out.push(if his > 0 { format!("In the owner's name: {his}") } else { sent.clone() });
            for (n, it) in items.iter().take(cap).enumerate() {
                if his > 0 && n == his {
                    out.push(sent.clone());
                }
                let age = epoch(it.ts.as_ref()).map(|s| fmt_age(now - s)).unwrap_or_else(|| "?".into());
                let tags = format!("{}{}{}{}", display_note(&it.row), foreign_note(&it.row), crate::render::shared_note(&it.row), v.tag(&it.row));
                let word = it.state.to_uppercase();
                let id8: String = it.id.chars().take(8).collect();
                let head = format!("  {word:<8} {id8:<8} {:<16} {:<30} {age:>4}  ", it.from, it.r#where);
                out.push(format!("{head}{}{tags}", it.text));
                printed.push((out.len() - 1, it, head, tags));
                out.push(format!("           next: {}", it.next));
            }
        }
        out.extend(self.folds(&folded, now, spell, all));
        out.extend(settled_line);
        out.extend(fault_lines(&faults));
        out.push("  what you sent and whether it was read or answered: fleet chat pending --outbound".into());
        // A waiting row is read in one call: the head of the page is printed up to a read's row cut, each row as long as the
        // page stays one a harness shows whole.
        let mut bytes: usize = out.iter().map(|l| l.len() + 1).sum();
        for (n, (at, it, head, tags)) in printed.into_iter().enumerate() {
            let full = one_line(&crate::render::shown(self.settings, &it.row));
            let mut whole_here = it.text == full;
            if n < WHOLE_ROWS && !whole_here {
                let longer = at_read_cut(full.clone(), &it.id);
                let line = format!("{head}{longer}{tags}");
                let grown = bytes - out[at].len() + line.len();
                if grown <= crate::render::FULL_BYTES {
                    (bytes, out[at], whole_here) = (grown, line, longer == full);
                }
            }
            if whole_here && !it.id.is_empty() {
                // The item's last line is its `next:` line, just below.
                listed.push((it.room.clone(), it.id.clone(), at + 1));
            }
        }
        // A harness shows a long answer only from its head (render::whole), as a page read's receipt counts it.
        let seen = crate::render::whole(&out.iter().map(|l| Some(l.as_str())).collect::<Vec<_>>());
        for (room, id, last) in listed {
            if last < seen {
                whole.entry(room).or_default().push(id);
            }
        }
        (out, whole)
    }

    /// inbox._fold.
    fn fold(&self, items: Vec<Item>, now: i64) -> (Vec<Item>, Vec<Item>) {
        const INBOX_FOLD_AFTER_S: i64 = 86_400;
        const INBOX_FOLD_KEEP: i64 = 1;
        let after = INBOX_FOLD_AFTER_S;
        let keep = INBOX_FOLD_KEEP;
        let (mut listed, mut folded) = (Vec::new(), Vec::new());
        let mut seen: BTreeMap<(String, String), i64> = BTreeMap::new();
        for mut it in items {
            if it.cls != "service" || it.r#where == "dm" {
                listed.push(it);
                continue;
            }
            let place = (get(&it.row, "from").to_string(), it.r#where.clone());
            let n = seen.entry(place).or_default();
            *n += 1;
            let stamp = epoch(it.ts.as_ref());
            let why = if keep > 0 && *n > keep {
                Some("superseded")
            } else if after > 0 && stamp.is_some_and(|s| now - s > after) {
                Some("old")
            } else {
                None
            };
            match why {
                Some(w) => {
                    it.folded = Some(w);
                    folded.push(it);
                }
                None => listed.push(it),
            }
        }
        (listed, folded)
    }

    /// inbox._folds.
    fn folds(&self, folded: &[Item], now: i64, spell: &str, total: usize) -> Vec<String> {
        if folded.is_empty() {
            return Vec::new();
        }
        struct Who {
            n: usize,
            r#where: BTreeMap<String, usize>,
            why: BTreeMap<&'static str, usize>,
            ages: Vec<i64>,
        }
        let mut per: BTreeMap<String, Who> = BTreeMap::new();
        for it in folded {
            let who = per.entry(seat_label(get(&it.row, "from"))).or_insert(Who { n: 0, r#where: BTreeMap::new(), why: BTreeMap::new(), ages: Vec::new() });
            who.n += 1;
            *who.r#where.entry(it.r#where.clone()).or_default() += 1;
            *who.why.entry(it.folded.unwrap_or("old")).or_default() += 1;
            if let Some(s) = epoch(it.ts.as_ref()) {
                who.ages.push(now - s);
            }
        }
        const INBOX_FOLD_AFTER_S: i64 = 86_400;
        let after = INBOX_FOLD_AFTER_S;
        let age_word = if after > 0 { fmt_age(after) } else { "?".into() };
        let bound = if after > 0 { fmt_age(after) } else { "no age bound".into() };
        let mut out = vec![format!(
            "folded, not listed: {} service rows from {} sender{} (a service row superseded by a newer one from its sender in its room, or older than {bound}; an ACT, an owner row or a row in your DM lane never folds); every row unfolded: {spell} --full --last {total}",
            folded.len(),
            per.len(),
            if per.len() != 1 { "s" } else { "" }
        )];
        let mut senders: Vec<(&String, &Who)> = per.iter().collect();
        senders.sort_by(|a, b| b.1.n.cmp(&a.1.n).then(a.0.cmp(b.0)));
        for (frm, who) in senders {
            let mut rooms: Vec<(&String, &usize)> = who.r#where.iter().collect();
            rooms.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            let rooms = rooms.iter().map(|(w, n)| format!("{w} {n}")).collect::<Vec<_>>().join(", ");
            let why = who
                .why
                .iter()
                .map(|(k, n)| format!("{n} {}", if *k == "superseded" { "superseded by a newer row from the same sender".to_string() } else { format!("older than {age_word}") }))
                .collect::<Vec<_>>()
                .join(", ");
            let span = match (who.ages.iter().min(), who.ages.iter().max()) {
                (Some(lo), Some(hi)) => format!("; newest {}, oldest {}", fmt_age(*lo), fmt_age(*hi)),
                _ => String::new(),
            };
            out.push(format!("  FOLDED   {frm:<24} {} ({rooms}): {why}{span}", who.n));
        }
        out
    }
}

/// `whole`, cut where a read cuts a row, naming the read that prints all of it.
fn at_read_cut(whole: String, id: &str) -> String {
    let (kept, dropped, unit) = crate::render::clip(&whole, Some(crate::render::READ_ROW_CHARS), None);
    if dropped == 0 {
        return whole;
    }
    format!("{kept} … [+{dropped} {unit} cut; {} prints it whole]", crate::render::whole_command(id))
}

/// The line a restore closes its rows with: in a DM lane every row from another is owed to its seat, and this one is nobody's.
fn is_marker(rid: &str, room: &str) -> bool {
    rid == crate::wake::marker_id(&crate::store::slug(room))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use crate::store::ChatStore;
    use serde_json::json;

    #[test]
    fn oldest_owed_at_and_owed_counts_avoid_disk_span_reads_with_exact_parity() {
        let root = std::env::temp_dir().join(format!(
            "fleetd-chat-owed-batch-span-{}",
            fleetd_infra::time::unix_now_ns().unwrap()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let chat = root.join("chat");
        let global = root.join("global");
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&global);

        let seat_names: Vec<String> = (0..8).map(|i| format!("seat-{i}")).collect();
        let mut roster = serde_json::Map::new();
        for s in &seat_names {
            roster.insert(s.clone(), json!({"last_seen": 1_797_100_000.0}));
        }
        roster.insert("sender-a".into(), json!({"last_seen": 1_797_100_000.0}));
        std::fs::write(chat.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        // Populate 2 rooms + DM lanes with 160 owed rows across all 8 seats, including:
        // - standard @mentions (with older & newer timestamps)
        // - [FYI]-only rows already seen by last_seen (must be excluded!)
        // - [FYI] + [ACT] rows already seen by last_seen (must stay owed!)
        // - DM rows (with and without explicit `dm` field, and 1 custom `dm_display`)
        // - withdrawn and done acks
        // - 1 missing-ts row for seat-7 (must fail closed on require_age=true, count on require_age=false)
        let mut main_lines = String::new();
        for i in 0..80u64 {
            let target = &seat_names[(i % 7) as usize];
            let ts = format!("2026-12-10T00:{:02}:{:02}Z", (i / 60) % 60, i % 60);
            let row = json!({
                "id": format!("main-{i:04}"),
                "from": "sender-a",
                "ts": ts,
                "text": format!("@{target} please check item {i} {}", "x".repeat(256)),
            });
            main_lines.push_str(&row.to_string());
            main_lines.push('\n');
        }
        // FYI-only seen row for seat-0
        main_lines.push_str(&json!({
            "id": "fyi-only-0",
            "from": "sender-a",
            "ts": "2026-12-01T00:00:00Z",
            "text": "@seat-0 [FYI] informational update only",
        }).to_string());
        main_lines.push('\n');
        // FYI + ACT seen row for seat-1
        main_lines.push_str(&json!({
            "id": "fyi-act-1",
            "from": "sender-a",
            "ts": "2026-12-02T00:00:00Z",
            "text": "@seat-1 [FYI] [ACT] action needed despite fyi",
        }).to_string());
        main_lines.push('\n');
        // Self-sent row for seat-2 (older timestamp, must be ignored!)
        main_lines.push_str(&json!({
            "id": "self-2",
            "from": "seat-2",
            "ts": "2026-12-01T00:00:00Z",
            "text": "@seat-2 self note",
        }).to_string());
        main_lines.push('\n');
        // Row with missing ts for seat-7 (must fail closed on oldest_owed_at, count=1 on owed_counts)
        main_lines.push_str(&json!({
            "id": "no-ts-7",
            "from": "sender-a",
            "text": "@seat-7 missing timestamp row",
        }).to_string());
        main_lines.push('\n');
        std::fs::write(chat.join("main.jsonl"), &main_lines).unwrap();
        // Done ack clearing main-0000 for seat-0
        crate::pending::record(&store, "main", &crate::pending::Act { seat: "seat-0", keys: &["main-0000".into()], state: "done", session: None, note: None, evidence: None }).unwrap();

        // DM lane for seat-3 with an older DM row
        let dm3 = dm_room("seat-3");
        let dm3_path = store.room_path(&dm3);
        if let Some(p) = dm3_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(
            &dm3_path,
            format!(
                "{}\n",
                json!({
                    "id": "dm-3-old",
                    "from": "sender-a",
                    "dm": "seat-3",
                    "ts": "2026-12-05T00:00:00Z",
                    "text": "direct message to seat-3",
                })
            ),
        )
        .unwrap();

        // Warm the owed index once (matching resident steady state).
        crate::owedindex::warm_index(&store);

        let pending = Pending { store: &store, settings: &settings };
        let spans_before = crate::owedindex::ROW_SPAN_READS.with(std::cell::Cell::get);
        let oldest = pending.oldest_owed_at(&seat_names);
        let counts = pending.owed_counts(&seat_names);
        let spans_after = crate::owedindex::ROW_SPAN_READS.with(std::cell::Cell::get);
        let span_delta = spans_after - spans_before;

        // Exact semantic assertions:
        let ts_2026_12_02 = fleetd_infra::time::strict_ts_epoch("2026-12-02T00:00:00Z").unwrap();
        let ts_2026_12_05 = fleetd_infra::time::strict_ts_epoch("2026-12-05T00:00:00Z").unwrap();
        let ts_main_7 = fleetd_infra::time::strict_ts_epoch("2026-12-10T00:00:07Z").unwrap();
        // seat-0: main-0000 was acked, fyi-only-0 was seen+FYI-only -> oldest is main-0007 (i=7)
        assert_eq!(oldest.get("seat-0"), Some(&Ok(Some(ts_main_7))), "seat-0 oldest: {oldest:?}");
        assert_eq!(counts.get("seat-0"), Some(&Some(11)), "seat-0 count (12 - 1 acked, fyi-only excluded)");
        // seat-1: fyi-act-1 has declared_act so it stays owed
        assert_eq!(oldest.get("seat-1"), Some(&Ok(Some(ts_2026_12_02))), "seat-1 oldest: {oldest:?}");
        assert_eq!(counts.get("seat-1"), Some(&Some(13)), "seat-1 count (12 + fyi-act-1)");
        assert_eq!(oldest.get("seat-3"), Some(&Ok(Some(ts_2026_12_05))), "seat-3 oldest: {oldest:?}");
        // seat-7: missing timestamp fails closed on oldest_owed_at, counts 1 on owed_counts
        assert!(matches!(oldest.get("seat-7"), Some(Err(_))), "seat-7 missing ts must fail closed: {oldest:?}");
        assert_eq!(counts.get("seat-7"), Some(&Some(1)), "seat-7 count");

        // Zero-span-read perf bound: standard owed_batch calls must read 0 row spans from disk!
        assert_eq!(
            span_delta, 0,
            "steady-state oldest_owed_at + owed_counts over 80+ owed rows must read 0 row spans from disk (read {span_delta})"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_held_message_is_offered_until_the_agent_was_shown_it() {
        use std::os::unix::fs::MetadataExt;
        let now = crate::readop::now_epoch();
        // The agent's roster row, the age of the message, whether its read passed it -> is it offered.
        for (tag, beat, age, read, want) in [
            ("no roster row", None, 60, false, true),
            ("a roster row, not seen since", Some(now - 120), 60, false, true),
            ("shown", Some(now), 60, true, false),
        ] {
            let root = std::env::temp_dir().join(format!("fleetd-chat-held-row-{}", fleetd_infra::time::unix_now_ns().unwrap()));
            let (chat, global) = (root.join("chat"), root.join("global"));
            let store = ChatStore::new(&chat, &global);
            store.ensure_dirs().unwrap();
            let settings = Settings::new(&global);
            let mut roster = serde_json::Map::new();
            for peer in ["admin", "box-qwen-2"] { roster.insert(peer.into(), json!({"last_seen": now as f64})); }
            if let Some(beat) = beat { roster.insert("box-qwen".into(), json!({"last_seen": beat as f64})); }
            std::fs::write(chat.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();
            let room = store.room_path("box");
            std::fs::write(&room, format!("{}\n{}\n",
                json!({"id": "asked1", "from": "admin", "ts": fleetd_infra::time::epoch_ts(now - age), "text": "@box-qwen What is 17 times 3?"}),
                json!({"id": "other1", "from": "box-qwen-2", "ts": fleetd_infra::time::epoch_ts(now - age + 20), "reply_to": "asked1", "text": "51"}))).unwrap();
            if read {
                let meta = std::fs::metadata(&room).unwrap();
                let cursor = crate::cursor::cursor_path(&store, "box", "box-qwen", None, false);
                std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
                std::fs::write(&cursor, json!({"dev": meta.dev(), "ino": meta.ino(), "off": meta.len(), "base": 0}).to_string()).unwrap();
            }
            let offered = Pending { store: &store, settings: &settings }.unread_newest_first("box-qwen", &BTreeSet::new(), &|_, _, _| true).into_iter().next().map(|(row, room, _)| (get(&row, "id").to_owned(), room));
            let _ = std::fs::remove_dir_all(&root);
            assert_eq!(offered, want.then(|| ("asked1".to_owned(), Some("box".to_owned()))), "{tag}");
        }
    }

    #[test]
    fn baselined_rows_are_excluded_from_owed_inbox() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!(
            "fleetd-chat-baselined-owed-{}",
            fleetd_infra::time::unix_now_ns().unwrap()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let chat = root.join("chat");
        let global = root.join("global");
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&global);

        let mut roster = serde_json::Map::new();
        roster.insert("seat-a".into(), json!({"last_seen": 1_797_100_000.0}));
        roster.insert("peer-b".into(), json!({"last_seen": 1_797_100_000.0}));
        std::fs::write(chat.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        let dm = dm_room("seat-a");
        let dm_path = store.room_path(&dm);
        if let Some(p) = dm_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        let line = format!(
            "{}\n",
            json!({
                "id": "dm-old-base",
                "from": "peer-b",
                "dm": "seat-a",
                "ts": "2026-12-01T00:00:00Z",
                "text": "[ACT] pre-join dm row",
            })
        );
        std::fs::write(&dm_path, &line).unwrap();
        let meta = std::fs::metadata(&dm_path).unwrap();
        let cur_path = crate::cursor::cursor_path(&store, &dm, "seat-a", None, false);
        if let Some(p) = cur_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(
            &cur_path,
            json!({
                "dev": meta.dev(),
                "ino": meta.ino(),
                "off": meta.len(),
                "base": meta.len(),
            })
            .to_string(),
        )
        .unwrap();

        let pending = Pending { store: &store, settings: &settings };
        let seats = vec!["seat-a".to_string()];
        let oldest = pending.oldest_owed_at(&seats);
        let counts = pending.owed_counts(&seats);
        let v = Verifier::new(&store);
        let (items, faults, _, _) = pending.owed_items("seat-a", &BTreeMap::new(), &v, &|_| false);

        let _ = std::fs::remove_dir_all(&root);

        assert!(faults.is_empty(), "unexpected faults: {faults:?}");
        assert_eq!(oldest.get("seat-a"), Some(&Ok(None)), "baselined row must not be owed in oldest_owed_at: {oldest:?}");
        assert_eq!(counts.get("seat-a"), Some(&Some(0)), "baselined row must not count in owed_counts: {counts:?}");
        assert!(items.is_empty(), "baselined row must not appear in owed_items: {}", items.len());
    }

    /// A row the seat was shown and owes nothing for is counted in one line; an ask it owes and a row it was never
    /// shown are listed.
    #[test]
    fn the_inbox_lists_what_is_new_and_what_is_owed_and_counts_the_rest() {
        let (root, store, settings) = comms_fixture("owes-as-pending", &["lead", "peer-a"]);
        // Older than the fixture's last beat, so each row reads as seen.
        let ts = fleetd_infra::time::epoch_ts(1_795_990_000);
        std::fs::write(
            store.room_path("team"),
            format!(
                "{}\n{}\n{}\n",
                json!({"id": "plain1", "from": "peer-a", "ts": ts, "text": "@lead the report is on main"}),
                json!({"id": "owed1", "from": "peer-a", "ts": ts, "text": "@lead [ACT] land the cure"}),
                json!({"id": "never1", "from": "peer-a", "ts": ts, "text": "@lead a second report"}),
            ),
        )
        .unwrap();
        crate::delivery::record_whole(&store, "team", "lead", &["plain1".into(), "owed1".into()]).unwrap();
        // An answer that names its sender settles it; it was shown all the same.
        crate::delivery::retire_whole(&store, "lead", Some(&json!(["plain1"])));
        let pending = Pending { store: &store, settings: &settings };
        let page = |full| pending.inbox_shown("lead", &BTreeMap::new(), full, None, "fleet chat read --dm", None, &|_| false).0.join("\n");
        let (short, full) = (page(false), page(true));
        let _ = std::fs::remove_dir_all(&root);
        assert!(short.contains("2 waiting") && short.contains("1 UNREAD, 1 READ, not answered"), "{short}");
        assert!(short.contains("land the cure") && short.contains("a second report") && !short.contains("the report is on main"), "{short}");
        assert!(short.contains("not listed: 1 row you were shown that asks nothing of you now; all of them: fleet chat read --dm --full --last 3"), "{short}");
        assert!(full.contains("3 waiting") && full.contains("the report is on main"), "{full}");
    }

    #[test]
    fn the_first_five_waiting_rows_stand_whole_and_count_as_shown() {
        let (root, store, settings) = comms_fixture("rows-whole", &["lead", "peer-a"]);
        let ts = fleetd_infra::time::epoch_ts(1_795_990_000);
        let pending = Pending { store: &store, settings: &settings };
        // One stamp for all six, so the page lists them as they stand in the file: row 6 is the sixth.
        let page = |body: String| {
            let rows: String = (1..=6).map(|i| format!("{}\n", json!({"id": format!("long{i}"), "from": "peer-a", "ts": ts, "text": format!("@lead [ACT] {body} END-{i}")}))).collect();
            std::fs::write(store.room_path("team"), rows).unwrap();
            pending.inbox_shown("lead", &BTreeMap::new(), false, None, "fleet chat read --dm", None, &|_| false)
        };
        let (lines, whole) = page("x".repeat(600));
        let (big, big_whole) = page("é".repeat(3000));
        let _ = std::fs::remove_dir_all(&root);
        let said = lines.join("\n");
        assert!((1..=5).all(|i| said.contains(&format!("END-{i}"))) && !said.contains("END-6"), "{said}");
        assert!(said.contains("`fleet chat read --id long6 --full` prints it whole"), "{said}");
        let mut shown = whole["team"].clone();
        shown.sort();
        assert_eq!(shown, ["long1", "long2", "long3", "long4", "long5"], "{said}");
        let all: Vec<Option<&str>> = big.iter().map(|l| Some(l.as_str())).collect();
        assert_eq!(crate::render::whole(&all), big.len(), "the page is one a harness shows whole: {} bytes", big.join("\n").len());
        assert!(big_whole.is_empty(), "a row cut at the read's row cut is not shown whole: {big_whole:?}");
    }

    #[test]
    fn owed_items_leaves_out_an_ask_whose_answer_can_have_left_memory() {
        let root = std::env::temp_dir().join(format!("fleetd-chat-inbox-old-ask-{}", fleetd_infra::time::unix_now_ns().unwrap()));
        let _ = std::fs::remove_dir_all(&root);
        let chat = root.join("chat");
        let global = root.join("global");
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        std::fs::write(global.join("settings.json"), r#"{"chat.owner_names": ["boss"]}"#).unwrap();
        let settings = Settings::new(&global);
        std::fs::create_dir_all(store.journal_dir()).unwrap();
        std::fs::write(store.journal_dir().join(crate::rotate_flush::FLUSH_MARKS_FILE), "{}").unwrap();
        let mut roster = serde_json::Map::new();
        roster.insert("lead".into(), json!({"last_seen": 1_797_100_000.0}));
        roster.insert("peer-a".into(), json!({"last_seen": 1_797_100_000.0}));
        std::fs::write(chat.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();
        let now = crate::readop::now_epoch();
        let (y, m, d) = fleetd_infra::time::civil_from_days((now - 5 * 86400).div_euclid(86400));
        let young = format!("{y:04}-{m:02}-{d:02}T12:00:00Z");
        std::fs::write(
            store.room_path("meld-0-standing-lead-peer-a"),
            format!(
                "{}\n{}\n{}\n",
                json!({"id": "boss1", "from": "boss", "ts": "2026-01-01T09:00:00Z", "text": "@lead [ACT] the owner's word"}),
                json!({"id": "old1", "from": "peer-a", "ts": "2026-01-01T10:00:00Z", "text": "@lead [ACT] answered in the big room"}),
                json!({"id": "young1", "from": "peer-a", "ts": young, "text": "@lead [ACT] still open"}),
            ),
        )
        .unwrap();
        let pending = Pending { store: &store, settings: &settings };
        let v = Verifier::new(&store);
        let (items, faults, _, unjudged) = pending.owed_items("lead", &BTreeMap::new(), &v, &|_| false);
        let (page, _whole) = pending.inbox_shown("lead", &BTreeMap::new(), false, None, "fleet chat inbox", None, &|_| false);
        let _ = std::fs::remove_dir_all(&root);
        assert!(faults.is_empty(), "unexpected faults: {faults:?}");
        let ids: Vec<&str> = items.iter().map(|it| it.id.as_str()).collect();
        assert!(
            ids.contains(&"boss1") && ids.contains(&"young1") && !ids.contains(&"old1"),
            "the inbox page leaves out the ask whose answer can have left memory alone: {ids:?}"
        );
        assert_eq!(unjudged, 1, "exactly the one old ask is counted as not judged: {unjudged}");
        assert!(page[0].contains("1 older row not judged"), "the page names what it left out: {}", page[0]);
        assert!(!page[0].contains("chat.room_window_s"), "a setting that is gone is not named: {}", page[0]);
        assert!(!page.iter().any(|l| l.contains("old1")), "old1 stands nowhere on the page: {page:?}");
    }

    #[test]
    fn comms_owed_filters_noise_and_catches_real_a2a_breaks() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!(
            "fleetd-chat-comms-owed-{}",
            fleetd_infra::time::unix_now_ns().unwrap()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let chat = root.join("chat");
        let global = root.join("global");
        let store = ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&global);

        let mut roster = serde_json::Map::new();
        for s in ["renamed", "renamed-asked", "clean-seat", "unread-peer", "seen-act", "seen-invite", "cc-only", "peer-a", "reported", "pointed", "reader", "sealed",
                  "read-a", "read-b", "read-c", "read-d", "standing", "asked", "rest-well", "no-reply", "given", "landed"] {
            roster.insert(s.into(), json!({"last_seen": 1_797_150_000.0}));
        }
        roster.insert("unread-peer".into(), json!({"last_seen": 1_796_000_000.0}));
        std::fs::write(chat.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        // Noise for clean-seat:
        // - machine/service senders (`bones`, `beacons`, `fab-queue-alarm-native`)
        // - seen plain @mention from peer-a
        // - closed meld outcome row (`MELD OUTCOME: ... [DONE]`)
        // - seen [ACT] addressed to someone else (cc @cc-only)
        // Real breaks:
        // - unread ("sent") plain @mention to unread-peer
        // - seen [ACT] to seen-act
        // - seen [MELD-INVITE e:1] to seen-invite in an OPEN room
        std::fs::write(
            store.room_path("main"),
            format!(
                "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
                json!({"id": "m1", "from": "bones", "ts": "2026-12-10T00:00:00Z", "text": "@clean-seat [ACT] bones alert"}),
                json!({"id": "m2", "from": "beacons", "ts": "2026-12-10T00:01:00Z", "text": "@clean-seat beacon wake"}),
                json!({"id": "m3", "from": "fab-queue-alarm-native", "ts": "2026-12-10T00:02:00Z", "text": "@clean-seat queue alarm"}),
                json!({"id": "m4", "from": "peer-a", "ts": "2026-12-10T00:03:00Z", "text": "@clean-seat plain seen mention"}),
                json!({"id": "m5", "from": "peer-a", "ts": "2026-12-10T00:04:00Z", "text": "@clean-seat MELD OUTCOME: AGREED | BAR: green | FINDINGS: none | TIP: design | NEXT: none [DONE]"}),
                json!({"id": "m6", "from": "peer-a", "ts": "2026-12-11T00:00:00Z", "text": "@seen-act [ACT] please fix this (cc @cc-only)"}),
                json!({"id": "m7", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@unread-peer please look"}),
                json!({"id": "m8", "from": "peer-a", "ts": "2026-12-11T01:00:00Z", "text": "@seen-invite [MELD-INVITE e:1] join open meld"}),
                json!({"id": "r1", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@reported task/24447 counts are GATHERED, detail file /work/counts/findings.md. YOUR THREE ASKS, answered. (1) DIRECT ANSWERS TO THE OWNER as a separate duty: MEASURED, and it is a ZERO. Mark it UNKNOWN as you said."}),
                json!({"id": "r2", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@pointed I asked you something in meld-0-standing-peer-a-pointed, a room you haven't read yet: fleet chat read --room meld-0-standing-peer-a-pointed"}),
                json!({"id": "r3", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@reader READ FIRST requested on lane/x at 9dea238e3458"}),
                json!({"id": "r4", "from": "peer-a", "ts": "2026-12-12T00:00:01Z", "text": "@reader READ FIRST AGREED 9dea238e3458, nothing needed"}),
                json!({"id": "r5", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@sealed <ask of=\"sealed\" wants=\"verdict:tip:9dea238e3458\">go</ask>", "tagged": [{"tag": "ask", "attrs": {"of": "sealed", "wants": "verdict:tip:9dea238e3458"}}]}),
                json!({"id": "w1", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@read-a [STANDING] 2 of 2. [STANDING] READ, task/23828: 689f0fb732..c0fbff3c30b1 on lane/x, cures of a fresh read. Please attack:"}),
                json!({"id": "w2", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@read-b [STANDING] READ REQUEST (one read, advisor): lane/guards, tip 50cde61afdad, base 917abc858a41."}),
                json!({"id": "w3", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@read-c [STANDING] CONSENSUS AND MONEY RULE, READ FIRST, task/24409: 9227395422c4 on lane/rule, ONE commit on main."}),
                json!({"id": "w4", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@read-d [STANDING] URGENT, before the other reads. RELEASE REQUEST hotfix 1223d. GO on packet 64b785eee30d, source e0d0159080?"}),
                json!({"id": "w5", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@rest-well [STANDING] task/24360: your rows 7163696f2310 and 5e61b75a8b85 are taken. I bring one composed tip after your rest. Rest well. [HOLD]"}),
                json!({"id": "w6", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@no-reply [STANDING] 1223d is live, by your GO 78e70ede19fe. No reply needed."}),
                json!({"id": "w7", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@given [STANDING] READ FIRST given, AGREED on 9dea238e3458, nothing needed"}),
                json!({"id": "w8", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@standing [STANDING] SUCCESSOR for your NOT AGREED (row c05875ef4bbd): lane/gate-scope 5eca0608b088, one commit"}),
                json!({"id": "w9", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@asked which of the two rollback images ships first?"}),
                json!({"id": "w10", "from": "peer-a", "ts": "2026-12-12T00:00:00Z", "text": "@landed 9dea238e3458 is on main, all green"}),
            ),
        )
        .unwrap();

        // Closed minted meld room with an unread [MELD-INVITE] to clean-seat (must be excluded!).
        std::fs::write(
            store.room_path("meld-1797000001-closed"),
            format!(
                "{}\n{}\n{}\n",
                json!({"id": "cm1", "from": "peer-a", "ts": "2026-12-10T00:00:00Z", "text": "@clean-seat [MELD-INVITE e:1] [MELD-SEED e:1] topic: closed [HOLD]"}),
                json!({"id": "cm2", "from": "peer-a", "ts": "2026-12-10T00:05:00Z", "meld_marker": "DONE", "text": "[MELD e:1] MELD OUTCOME: AGREED | BAR: green | FINDINGS: none | TIP: design | NEXT: none [DONE]"}),
                json!({"id": "cm3", "from": "clean-seat", "ts": "2026-12-10T00:06:00Z", "meld_marker": "DONE", "text": "[MELD e:1] MELD OUTCOME: AGREED | BAR: green | FINDINGS: none | TIP: design | NEXT: none [DONE]"}),
            ),
        )
        .unwrap();

        // Two renamed seats, each with a row left in the DM lane of its old name: a plain one, read by now, and an ask.
        for (old, new, text) in [("old-plain", "renamed", "a correction, no ask"), ("old-asked", "renamed-asked", "[ACT] do this")] {
            let rename = json!({"schema": "native-identity-rename/1", "old_seat": old, "new_seat": new, "ts": "2026-12-11T00:00:00Z",
                "dm_redirect_from": dm_room(old), "dm_redirect_to": dm_room(new)});
            let renames = store.state_path("roster", "renames.jsonl");
            std::fs::create_dir_all(renames.parent().unwrap()).unwrap();
            let mut log = std::fs::OpenOptions::new().create(true).append(true).open(&renames).unwrap();
            std::io::Write::write_all(&mut log, format!("{rename}\n").as_bytes()).unwrap();
            let lane = store.room_path(&dm_room(old));
            std::fs::create_dir_all(lane.parent().unwrap()).unwrap();
            std::fs::write(&lane, format!("{}\n", json!({"id": old, "from": "peer-a", "dm": old, "ts": "2026-12-12T00:00:00Z", "text": text}))).unwrap();
        }

        // Baselined DM row to clean-seat (must be excluded!).
        let dm = dm_room("clean-seat");
        let dm_path = store.room_path(&dm);
        if let Some(p) = dm_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(
            &dm_path,
            format!(
                "{}\n",
                json!({"id": "dm-b", "from": "peer-a", "dm": "clean-seat", "ts": "2026-12-09T00:00:00Z", "text": "[ACT] pre-join dm"})
            ),
        )
        .unwrap();
        let meta = std::fs::metadata(&dm_path).unwrap();
        let cur_path = crate::cursor::cursor_path(&store, &dm, "clean-seat", None, false);
        if let Some(p) = cur_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(
            &cur_path,
            json!({"dev": meta.dev(), "ino": meta.ino(), "off": meta.len(), "base": meta.len()}).to_string(),
        )
        .unwrap();

        let pending = Pending { store: &store, settings: &settings };
        let seats: Vec<String> = ["clean-seat", "unread-peer", "seen-act", "seen-invite", "cc-only"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let got = pending.comms_owed(&seats);
        let renamed = pending.comms_owed(&["renamed".to_string(), "renamed-asked".to_string()]);
        // The ask the pace pass puts to a seat at its pace rest: the same rows, named, and none once it is past the horizon.
        let noon = fleetd_infra::time::strict_ts_epoch("2026-12-12T00:00:30Z").unwrap() as i64;
        let ask = |seat: &str, now: i64| pending.open_asks_at(seat, now).unwrap().into_iter().next().map(|a| (a.id, a.from));
        let asks: Vec<_> = seats.iter().map(|s| ask(s, noon)).collect();
        let peer = |id: &str| Some((id.to_string(), "peer-a".to_string()));
        assert_eq!(asks, [None, None, None, peer("m8"), None], "clean, an unmarked row, an [ACT] past the horizon, an invite, a bystander");
        let marked: Vec<_> = ["reported", "pointed", "reader", "sealed"].iter().map(|s| ask(s, noon)).collect();
        assert_eq!(marked, [None, None, peer("r3"), peer("r5")], "a finished report, a pointer, a READ FIRST above its verdict, a sealed ask");
        let reads = |now: i64| ["read-a", "read-b", "read-c", "read-d", "standing", "asked", "rest-well", "no-reply", "given", "landed"].map(|s| ask(s, now));
        assert_eq!(reads(noon), [peer("w1"), peer("w2"), peer("w3"), peer("w4"), peer("w8"), peer("w9"), None, None, None, None], "a commit put to it and a question wait; thanks, a report and a verdict do not");
        assert_eq!(reads(noon + 6 * 3600), [const { None }; 10], "past chat.read_ask_horizon_s no plain row waits");
        assert_eq!(ask("sealed", noon + 6 * 3600), peer("r5"), "a marked ask keeps its day");
        assert_eq!(ask("seen-act", noon - 3600), peer("m6"), "the [ACT] inside the horizon");
        let _ = std::fs::remove_dir_all(&root);

        let ts_act = fleetd_infra::time::strict_ts_epoch("2026-12-11T00:00:00Z").unwrap();
        let ts_invite = fleetd_infra::time::strict_ts_epoch("2026-12-11T01:00:00Z").unwrap();
        let ts_unread = fleetd_infra::time::strict_ts_epoch("2026-12-12T00:00:00Z").unwrap();

        assert_eq!(got.get("clean-seat"), Some(&Ok(None)), "clean-seat must have no comms debt: {got:?}");
        assert_eq!(got.get("cc-only"), Some(&Ok(None)), "seen CC bystander on another seat's [ACT] must not owe: {got:?}");
        let of = |map: &BTreeMap<String, CommsOwed>, seat: &str| {
            map.get(seat).map(|r| r.clone().map(|o| o.map(|(n, at, id)| (n, at as i64, id))))
        };
        let want = |n: i64, at: i64, id: &str| Some(Ok(Some((n, at, id.to_string()))));
        assert_eq!(of(&got, "unread-peer"), want(1, ts_unread as i64, "m7"), "unread peer row must break Layer 7: {got:?}");
        assert_eq!(of(&got, "seen-act"), want(1, ts_act as i64, "m6"), "seen peer [ACT] must break Layer 7: {got:?}");
        assert_eq!(of(&got, "seen-invite"), want(1, ts_invite as i64, "m8"), "seen peer [MELD-INVITE] in open room must break Layer 7: {got:?}");
        assert_eq!(of(&renamed, "renamed"), Some(Ok(None)), "a plain row in the old name's lane, read since, is no debt: {renamed:?}");
        assert_eq!(of(&renamed, "renamed-asked"), want(1, ts_unread as i64, "old-asked"), "an ask left in the old name's lane stays owed: {renamed:?}");
    }

    #[test]
    fn comms_owed_counts_the_armed_past_ask_the_reminder_still_says() {
        use std::os::unix::fs::MetadataExt;
        let (root, store, settings) = comms_fixture("armed-past", &["lead", "peer-a"]);
        let now = crate::readop::now_epoch();
        // "gate": two [ACT] asks; the seat's cursor stands past both, so each reads baselined. Only the one
        // inside the horizon is still said.
        crate::testkit::write_room_rows(&store, "gate", &[
            json!({"id": "old9", "from": "peer-a", "ts": fleetd_infra::time::epoch_ts(now - 3 * 86_400), "text": "@lead [ACT] answered long ago"}),
            json!({"id": "new9", "from": "peer-a", "ts": fleetd_infra::time::epoch_ts(now - 3_600), "text": "@lead [ACT] enter the cure"}),
        ]);
        // "gate2": a seen [ASK] (the seat's last_seen is past it) inside the horizon.
        crate::testkit::write_room_rows(&store, "gate2", &[
            json!({"id": "ask9", "from": "peer-a", "ts": fleetd_infra::time::epoch_ts(now - 3_600), "text": "@lead [ASK] which door?"}),
        ]);
        crate::testkit::write_roster(&store, json!({
            "lead": {"last_seen": now as f64},
            "peer-a": {"last_seen": now as f64},
        }));
        crate::owedindex::warm_index(&store);
        let meta = std::fs::metadata(store.room_path("gate")).unwrap();
        let cursor = crate::cursor::cursor_path(&store, "gate", "lead", None, false);
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        std::fs::write(&cursor, json!({"dev": meta.dev(), "ino": meta.ino(), "off": meta.len(), "base": meta.len()}).to_string()).unwrap();

        let pending = Pending { store: &store, settings: &settings };
        let got = pending.comms_owed(&["lead".to_string()]);
        let (n, rows, unjudged) = pending.comms_owed_rows("lead").expect("the rows read");
        let mut ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        ids.sort_unstable();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((n, ids.as_slice(), unjudged), (2, ["ask9", "new9"].as_slice(), 0), "the reminder lists the two asks inside the horizon alone");
        let count = got.get("lead").and_then(|r| r.as_ref().ok()).and_then(|o| o.as_ref().map(|x| x.0));
        assert_eq!(count, Some(2), "Layer 7 names the same count the reminder's rows do: {got:?}");
    }

    /// The chat/global fixture the comms `comms_owed` tests share: catalog-default settings and a
    /// `.roster.json` whose `last_seen` predates the rows each test writes, so every seat's consume state is
    /// "sent". Callers write room rows, `warm_index`, then read.
    fn comms_fixture(tag: &str, seats: &[&str]) -> (std::path::PathBuf, ChatStore, Settings) {
        let root = std::env::temp_dir().join(format!("fleetd-chat-comms-{tag}-{}", fleetd_infra::time::unix_now_ns().unwrap()));
        let _ = std::fs::remove_dir_all(&root);
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        store.ensure_dirs().unwrap();
        let mut roster = serde_json::Map::new();
        for s in seats {
            roster.insert((*s).into(), json!({"last_seen": 1_796_000_000.0}));
        }
        std::fs::write(store.chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();
        let settings = Settings::new(&root.join("global"));
        (root, store, settings)
    }

    #[test]
    fn draft_comms_batch_reads_the_alias_estate_once_not_once_per_seat() {
        let root = std::env::temp_dir().join(format!("fleetd-chat-alias-once-{}", fleetd_infra::time::unix_now_ns().unwrap()));
        let _ = std::fs::remove_dir_all(&root);
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&root.join("global"));

        let mut roster = serde_json::Map::new();
        roster.insert(
            "alias-seat".into(),
            json!({"last_seen": 1_796_000_000.0, "aliases": ["alias-old"]}),
        );
        roster.insert("direct-seat".into(), json!({"last_seen": 1_796_000_000.0}));
        roster.insert("peer-a".into(), json!({"last_seen": 1_796_000_000.0}));
        std::fs::write(store.chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();

        std::fs::write(
            store.room_path("main"),
            format!(
                "{}\n{}\n",
                json!({"id": "a1", "from": "peer-a", "ts": "2026-12-23T13:28:51Z", "text": "@alias-seat [ACT] owed through the old name"}),
                json!({"id": "d1", "from": "peer-a", "ts": "2026-12-23T13:29:51Z", "text": "@direct-seat [ACT] owed to its own name"}),
            ),
        )
        .unwrap();

        // Settle past the 2s racy window so the alias stamp is settled and the cache can hit.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        crate::owedindex::warm_index(&store);

        let pending = Pending { store: &store, settings: &settings };
        let before = crate::roster::ALIAS_MAP_ASKS.with(std::cell::Cell::get);
        let got = pending.comms_owed(&["alias-seat".to_string(), "direct-seat".to_string()]);
        let after = crate::roster::ALIAS_MAP_ASKS.with(std::cell::Cell::get);
        let asks = after - before;
        eprintln!("MEASURE draft_alias_asks_two_seats={asks}");
        let _ = std::fs::remove_dir_all(&root);

        let of = |seat: &str| got.get(seat).map(|r| r.clone().map(|o| o.map(|(n, at, id)| (n, at as i64, id))));
        let ts_a = fleetd_infra::time::strict_ts_epoch("2026-12-23T13:28:51Z").unwrap() as i64;
        let ts_d = fleetd_infra::time::strict_ts_epoch("2026-12-23T13:29:51Z").unwrap() as i64;
        assert_eq!(of("alias-seat"), Some(Ok(Some((1, ts_a, "a1".to_string())))), "the alias must still owe: {got:?}");
        assert_eq!(of("direct-seat"), Some(Ok(Some((1, ts_d, "d1".to_string())))), "the direct seat must still owe: {got:?}");
        assert_eq!(
            asks, 2,
            "one batch over two seats reads the alias estate twice at most — once for the batch's own checked map, \
             once for OwedIndex's catch-up — never once per seat (asked {asks} times)"
        );
    }

    /// A row that declares itself [FYI] is no comms debt in ANY consume state — unread ("sent") included.
    #[test]
    fn comms_owed_never_counts_a_declared_fyi_row() {
        let (root, store, settings) = comms_fixture("fyi", &["fyi-seat", "act-seat", "peer-a"]);

        std::fs::write(
            store.room_path("main"),
            format!(
                "{}\n{}\n",
                json!({"id": "f1", "from": "peer-a", "ts": "2026-12-23T13:27:51Z", "text": "@fyi-seat [FYI] copied for all of us: nothing to do"}),
                json!({"id": "a1", "from": "peer-a", "ts": "2026-12-23T13:28:51Z", "text": "@act-seat [ACT] please fix the thing"}),
            ),
        )
        .unwrap();

        crate::owedindex::warm_index(&store);
        let pending = Pending { store: &store, settings: &settings };
        let got = pending.comms_owed(&["fyi-seat".to_string(), "act-seat".to_string()]);
        let _ = std::fs::remove_dir_all(&root);

        let of = |seat: &str| got.get(seat).map(|r| r.clone().map(|o| o.map(|(n, at, id)| (n, at as i64, id))));
        assert_eq!(of("fyi-seat"), Some(Ok(None)), "an old [FYI] row alone is no comms debt, unread included: {got:?}");
        let ts_act = fleetd_infra::time::strict_ts_epoch("2026-12-23T13:28:51Z").unwrap() as i64;
        assert_eq!(of("act-seat"), Some(Ok(Some((1, ts_act, "a1".to_string())))), "an old [ACT] row stays red: {got:?}");
    }

    #[test]
    fn comms_owed_measures_a_due_named_ask_from_its_due() {
        let (root, store, settings) = comms_fixture("due", &["seat-due", "seat-plain", "peer-a"]);

        std::fs::write(
            store.room_path("main"),
            format!(
                "{}\n{}\n",
                json!({"id": "d1", "from": "peer-a", "ts": "2026-12-24T08:33:27Z", "text": "@seat-due [ACT] by 12-24 6 PM PT, small: ship it"}),
                json!({"id": "p1", "from": "peer-a", "ts": "2026-12-24T09:00:00Z", "text": "@seat-plain [ACT] answer me"}),
            ),
        )
        .unwrap();

        crate::owedindex::warm_index(&store);
        let pending = Pending { store: &store, settings: &settings };
        let got = pending.comms_owed(&["seat-due".to_string(), "seat-plain".to_string()]);
        let _ = std::fs::remove_dir_all(&root);

        let of = |seat: &str| got.get(seat).map(|r| r.clone().map(|o| o.map(|(n, at, id)| (n, at as i64, id))));
        let want_due = fleetd_infra::time::strict_ts_epoch("2026-12-25T02:00:00Z").unwrap() as i64 - 1800;
        assert_eq!(of("seat-due"), Some(Ok(Some((1, want_due, "d1".to_string())))),
            "a due-named ask's comms clock must start at its due, not 30 minutes after send: {got:?}");
        let ts_plain = fleetd_infra::time::strict_ts_epoch("2026-12-24T09:00:00Z").unwrap() as i64;
        assert_eq!(of("seat-plain"), Some(Ok(Some((1, ts_plain, "p1".to_string())))),
            "a due-less ask keeps its send ts: {got:?}");
    }

    #[test]
    fn comms_owed_gives_a_seen_worked_ask_the_seen_span() {
        let (root, store, settings) = comms_fixture("seen", &["seat-engaged", "seat-idle", "seat-unseen", "peer-a"]);

        let ts = fleetd_infra::time::strict_ts_epoch("2026-12-24T08:33:27Z").unwrap() as i64;
        crate::testkit::write_room_rows(&store, "main", &[
            json!({"id": "e1", "from": "peer-a", "ts": "2026-12-24T08:33:27Z", "text": "@seat-engaged [ACT] answer me"}),
            json!({"id": "i1", "from": "peer-a", "ts": "2026-12-24T08:33:27Z", "text": "@seat-idle [ACT] answer me"}),
            json!({"id": "u1", "from": "peer-a", "ts": "2026-12-24T08:33:27Z", "text": "@seat-unseen [ACT] answer me"}),
        ]);
        // seat-engaged and seat-idle read the row (last_seen past its ts); only seat-engaged's hook
        // record dates work after it. seat-unseen never read it. ("peer-a" is the fixture's sender.)
        crate::testkit::write_seen_world(&store, "peer-a", ts);

        crate::owedindex::warm_index(&store);
        let pending = Pending { store: &store, settings: &settings };
        let got = pending.comms_owed(&["seat-engaged".to_string(), "seat-idle".to_string(), "seat-unseen".to_string()]);
        let _ = std::fs::remove_dir_all(&root);

        let of = |seat: &str| got.get(seat).map(|r| r.clone().map(|o| o.map(|(n, at, id)| (n, at as i64, id))));
        // owed_from(e1) = ts + 7200; minus 1800 s so needs.rs's 1800 s bar
        // breaks exactly at ts + 2 h — pending's OWED instant for the same ask.
        let want_eng = ts + 5400;
        assert_eq!(of("seat-engaged"), Some(Ok(Some((1, want_eng, "e1".to_string())))),
            "a seen ask its seat worked past must carry the 2 h span: {got:?}");
        assert_eq!(of("seat-idle"), Some(Ok(Some((1, ts, "i1".to_string())))),
            "a seen ask whose seat stands still keeps the 30-minute span: {got:?}");
        assert_eq!(of("seat-unseen"), Some(Ok(Some((1, ts, "u1".to_string())))),
            "an unseen ask keeps the 30-minute span: {got:?}");
    }

    #[test]
    fn fourth_case_8d00371cdd8b_act_vs_fyi_scope_both_orders() {
        let (root, store, settings) = comms_fixture("actfyi", &["seat-orca", "seat-meta", "seat-claude", "peer-a"]);
        let rows = [
            json!({"id": "8d00371cdd8b", "from": "peer-a", "ts": "2026-12-24T08:00:00Z",
                   "text": "@seat-orca [ACT] @seat-meta @seat-claude [FYI] ready for READ FIRST"}),
            json!({"id": "8d00371cdd8c", "from": "peer-a", "ts": "2026-12-24T08:01:00Z",
                   "text": "[ACT] @seat-orca [FYI] @seat-meta @seat-claude ready in prefix order"}),
            json!({"id": "8d00371cdd8d", "from": "peer-a", "ts": "2026-12-24T08:02:00Z",
                   "text": "@seat-meta @seat-claude [FYI] @seat-orca [ACT] reversed postfix"}),
            json!({"id": "8d00371cdd8e", "from": "peer-a", "ts": "2026-12-24T08:03:00Z",
                   "text": "[FYI] @seat-meta @seat-claude [ACT] @seat-orca reversed prefix"}),
        ];
        for r in &rows {
            let m = r.as_object().unwrap();
            assert!(crate::pending::is_ask(m, &["seat-orca".into()]), "orca must owe {r}");
            assert!(!crate::pending::is_ask(m, &["seat-meta".into()]), "meta is FYI only: {r}");
            assert!(!crate::pending::is_ask(m, &["seat-claude".into()]), "claude is FYI only: {r}");
        }
        crate::testkit::write_room_rows(&store, "main", &rows);
        crate::owedindex::warm_index(&store);
        let pending = Pending { store: &store, settings: &settings };
        let seats = ["seat-orca".to_string(), "seat-meta".to_string(), "seat-claude".to_string()];
        // Unread ("sent") comms liveness: FYI addressees owe 0; [ACT] addressee owes all 4.
        let got = pending.comms_owed(&seats);
        assert_eq!(got.get("seat-orca").and_then(|r| r.as_ref().ok()).and_then(|o| o.as_ref().map(|x| x.0)), Some(4), "{got:?}");
        assert_eq!(got.get("seat-meta"), Some(&Ok(None)), "FYI seat-meta must owe 0 (sent): {got:?}");
        assert_eq!(got.get("seat-claude"), Some(&Ok(None)), "FYI seat-claude must owe 0 (sent): {got:?}");
        // Seen comms liveness + owed_counts: FYI addressees still owe 0; [ACT] addressee owes 4.
        let seen_ts = fleetd_infra::time::strict_ts_epoch("2026-12-24T09:00:00Z").unwrap();
        crate::testkit::write_roster(&store, json!({
            "seat-orca": {"last_seen": seen_ts}, "seat-meta": {"last_seen": seen_ts},
            "seat-claude": {"last_seen": seen_ts}, "peer-a": {"last_seen": seen_ts},
        }));
        let got_seen = pending.comms_owed(&seats);
        assert_eq!(got_seen.get("seat-orca").and_then(|r| r.as_ref().ok()).and_then(|o| o.as_ref().map(|x| x.0)), Some(4), "{got_seen:?}");
        assert_eq!(got_seen.get("seat-meta"), Some(&Ok(None)), "FYI seat-meta must owe 0 (seen): {got_seen:?}");
        assert_eq!(got_seen.get("seat-claude"), Some(&Ok(None)), "FYI seat-claude must owe 0 (seen): {got_seen:?}");
        let counts = pending.owed_counts(&seats);
        assert_eq!(counts.get("seat-orca"), Some(&Some(4)), "{counts:?}");
        assert_eq!(counts.get("seat-meta"), Some(&Some(0)), "FYI seat-meta owed_counts must be 0: {counts:?}");
        assert_eq!(counts.get("seat-claude"), Some(&Some(0)), "FYI seat-claude owed_counts must be 0: {counts:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: Layer-7 comms_owed must not re-read historical acted/baselined [ACT] spans from disk and starve the bones clock.
    #[test]
    fn comms_owed_skips_disk_span_reads_for_acted_explicit_asks() {
        let (root, store, settings) = comms_fixture(
            "comms-owed-lazy-span",
            &["worker-0", "worker-1", "worker-2", "worker-3", "lead-a"],
        );
        let seats: Vec<String> = (0..4).map(|i| format!("worker-{i}")).collect();
        let mut rows = Vec::new();
        for i in 0..20 {
            let rid = format!("hist-act-{i:04}");
            rows.push(json!({
                "id": rid,
                "from": "lead-a",
                "ts": format!("2026-12-24T08:00:{:02}Z", i),
                "text": format!("[ACT] @worker-0 @worker-1 @worker-2 @worker-3 historical ask {i}"),
            }));
            // Service-sender [ACT] rows are ignored by comms_owed and must never trigger eager disk row reads.
            rows.push(json!({
                "id": format!("svc-act-{i:04}"),
                "from": "fleetd",
                "ts": format!("2026-12-24T08:01:{:02}Z", i),
                "text": format!("[ACT] @worker-0 @worker-1 @worker-2 @worker-3 service alert {i}"),
            }));
        }
        rows.push(json!({
            "id": "open-act-live",
            "from": "lead-a",
            "ts": "2026-12-24T08:02:00Z",
            "text": "[ACT] @worker-0 still needs an answer",
        }));
        crate::testkit::write_room_rows(&store, "main", &rows);
        for i in 0..20 {
            for s in &seats {
                crate::pending::record(&store, "main", &crate::pending::Act { seat: s, keys: &[format!("hist-act-{i:04}")], state: "done", session: None, note: None, evidence: None }).unwrap();
            }
        }
        crate::owedindex::warm_index(&store);

        let pending = Pending { store: &store, settings: &settings };
        let spans_before = crate::owedindex::ROW_SPAN_READS.with(std::cell::Cell::get);
        let got = pending.comms_owed(&seats);
        let spans_after = crate::owedindex::ROW_SPAN_READS.with(std::cell::Cell::get);
        let span_delta = spans_after - spans_before;

        assert!(
            matches!(got.get("worker-0"), Some(Ok(Some((1, _, id)))) if id == "open-act-live"),
            "worker-0 must still see the 1 open [ACT] row: {got:?}"
        );
        for s in &seats[1..] {
            assert_eq!(got.get(s), Some(&Ok(None)), "{s} has no open owed rows: {got:?}");
        }
        assert!(
            span_delta <= 1,
            "comms_owed over 20 already-acted [ACT] rows x 4 seats + 1 open [ACT] must read at most 1 row span (read {span_delta})"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn standing_room_self_check_with_question_counts_as_open_ask_while_plain_self_check_does_not() {
        let (root, store, settings) = comms_fixture("standing-selfcheck", &["lead-claude-next", "seat-codex"]);
        let room = crate::deliverable::room_for("seat-codex", "lead-claude-next");
        let ts = crate::store::now_ts();
        let addr = json!([{"canonical": "lead-claude-next", "raw": "lead-claude-next", "membership": "JOINED"}]);
        crate::testkit::write_room_rows(&store, &room, &[
            json!({"id": "65bf52d668d5", "ts": ts, "from": "seat-codex", "meld_marker": "YIELD", "addressees": addr,
                   "text": "@lead-claude-next [STANDING] Self-check: aligned on task/25311. Can I take first response on long placement waits for 24 h? [YIELD]"}),
            json!({"id": "5b8c3be8ce83", "ts": ts, "from": "seat-codex", "meld_marker": "YIELD", "addressees": addr,
                   "text": "@lead-claude-next [STANDING] Self-check: aligned, no owner grant discrepancy. Existing waiter verified. [YIELD]"}),
        ]);
        let asks = Pending { store: &store, settings: &settings }.open_asks("lead-claude-next").unwrap();
        let ids: Vec<&str> = asks.iter().map(|a| a.id.as_str()).collect();
        let _ = std::fs::remove_dir_all(&root);
        assert!(ids.contains(&"65bf52d668d5"), "standing-room Self-check with '?' must count: {ids:?}");
        assert!(!ids.contains(&"5b8c3be8ce83"), "plain Self-check without question must NOT count: {ids:?}");
    }

    #[test]
    fn a_row_ending_no_reply_is_no_open_ask_while_a_plain_act_is() {
        let (root, store, _settings) = comms_fixture("no-reply", &["seat-codex", "peer-a"]);
        let owner = std::env::var("LOGNAME").unwrap_or_else(|_| "owner".into()).to_lowercase();
        std::fs::write(
            store.global_dir.join("settings.json"),
            json!({"chat.owner_names": [owner]}).to_string(),
        )
        .unwrap();
        let settings = crate::settings::Settings::new(&root.join("global"));
        let ts = crate::store::now_ts();
        crate::testkit::write_room_rows(&store, "main-room", &[
            json!({"id": "nr1", "ts": ts, "from": "peer-a", "text": "@seat-codex [ACT] land it and tell me when it is live? [NO REPLY]"}),
            json!({"id": "nr2", "ts": ts, "from": "peer-a", "text": "@seat-codex [ACT] land it and tell me when it is live"}),
            json!({"id": "nr3", "ts": ts, "from": owner, "text": "@seat-codex [ACT] land it and tell me when it is live? [NO REPLY]"}),
        ]);
        let asks = Pending { store: &store, settings: &settings }.open_asks("seat-codex").unwrap();
        let ids: Vec<&str> = asks.iter().map(|a| a.id.as_str()).collect();
        let _ = std::fs::remove_dir_all(&root);
        assert!(!ids.contains(&"nr1"), "a row ending [NO REPLY] is no open ask whatever its tags say: {ids:?}");
        assert!(ids.contains(&"nr2"), "a plain [ACT] naming the seat is an open ask: {ids:?}");
        assert!(!ids.contains(&"nr3"), "the owner's ask heuristic must not bypass the [NO REPLY] cut either: {ids:?}");
    }
}
