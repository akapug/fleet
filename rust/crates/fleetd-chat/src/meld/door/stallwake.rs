//! One clock pass looks at a room only when the room was written (the chat plane's stream, `wake.WakePlane::since`) or
//! its stall is due, so a quiet fleet costs one timer and no room reads. At the first stall it posts one row that wakes
//! the seat whose move it is with an addressed typed ask (meeting.lifecycle's `owed`); a seat that is resting or has no
//! live beacon isn't woken, and the wake goes to the other side instead, saying why. At the next stall it invites one
//! live seat with room from the capacity memos — a coordinate meld instead re-asks the seats still owing DONE, never
//! an outsider. The invited seat is always one of the meeting's own project, and a machine sender is never a party
//! whose move it is. The rows are the record (a sealed `meld-stall` fact plus one ask per
//! woken seat), so a restart reads its typed epoch/count and neither repeats nor forgets one.
//!
//! A seat whose registry record names a role in `STALL_SKIP_ROLES` (a representative: it takes only its own
//! person's work), or whose `seats.role_traits` answer `offers:off` (it takes no work fleet routes to it), is never
//! invited; the row then says so.
//!
//! The same pass reveals a converge meld's blind round when its entry window passes (parts/converge.py `look`).

use super::*;
use crate::beaconcensus::SeatSide;
use crate::postop::{Caller, Poster};
use crate::settings::Settings;
use crate::wait::WakePlane;
use std::collections::BTreeMap;

const STALL_LOOK_MAX_S: f64 = 60.0;
const SLOTS_PREFIX: &str = "stopguard-slots-";
const SLOTS_VERSION: i64 = 1;
const SLOTS_FRESH: &str = "stopguard.slots_memo_s";
/// How many wakes one stall gets from fleetd's timer before the meeting is left to read abandoned.
const STALL_WAKES: i64 = 2;
/// Minutes between stalled-meeting re-wakes.
const STALL_REWAKE_M: i64 = 30;
/// Seat roles skipped by stall wakes (representatives take only their own person's work).
const STALL_SKIP_ROLES: &[&str] = &["representative"];
/// The projects whose rows are fleet's own: their seats are one team (the planner's key, its default here).
const FLEET_PROJECTS: &str = "follow.ledger_seat_projects";
const FLEET_PROJECTS_DEFAULT: [&str; 3] = ["fleet", "arc", "fabric"];

/// The row key a `say --until` leaves: the instants its sayer says the meeting goes on at.
pub(crate) const UNTIL: &str = "meld_until";
/// An hour farther than this from the row that names it counts as this far, so no meeting is silenced for good.
pub(super) const HELD_MOST_S: i64 = 24 * 3600;

/// (the latest hour of this epoch's rows that has passed, the next one still to come).
fn hours_said(room: &Room, epoch: i64, now: i64) -> (Option<i64>, Option<i64>) {
    let hours = room.rows.iter().zip(&room.said).filter(|(_, s)| s.as_ref().is_some_and(|s| s.epoch == Some(epoch))).flat_map(|(m, _)| {
        let at = meeting::row_time(m.get("ts").and_then(Value::as_str));
        let named = m.get(UNTIL).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64);
        named.filter_map(move |h| at.map(|at| h.min(at + HELD_MOST_S)))
    });
    let (passed, ahead): (Vec<i64>, Vec<i64>) = hours.partition(|h| *h <= now);
    (passed.into_iter().max(), ahead.into_iter().min())
}

fn cap(_settings: &Settings) -> f64 {
    STALL_LOOK_MAX_S
}

/// `free_seats`: [(seat, memo)] with free slots in a fresh memo, freest first; (memos, why none) when none can be read.
/// Absent or stale is "can't see free seats", never a guessed list.
fn free_seats(store: &ChatStore, settings: &Settings, now: f64) -> (Vec<(String, Value)>, String) {
    let dir = store.fleet_global().join(".state");
    let Ok(read) = std::fs::read_dir(&dir) else { return (Vec::new(), "no capacity memos".into()) };
    let mut names: Vec<String> = read
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(SLOTS_PREFIX) && n.ends_with(".json"))
        .collect();
    names.sort();
    let window = settings.number(SLOTS_FRESH);
    let mut out: Vec<(String, Value)> = Vec::new();
    for name in names {
        let path = dir.join(&name);
        let doc: Option<Value> = fleetd_infra::fs::read_regular(&path).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let Some(doc) = doc else { continue };
        let at = if doc.get("v").and_then(Value::as_i64) == Some(SLOTS_VERSION) { doc.get("at").and_then(Value::as_f64) } else { None };
        let free = doc.get("free").and_then(Value::as_i64);
        let (Some(at), Some(_)) = (at, free.filter(|f| *f > 0)) else { continue };
        if !(0.0..window).contains(&(now - at)) {
            continue;
        }
        let seat = doc
            .get("seat")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| name[SLOTS_PREFIX.len()..name.len() - ".json".len()].to_string());
        out.push((seat, doc));
    }
    out.sort_by(|a, b| {
        let fa = a.1.get("free").and_then(Value::as_i64).unwrap_or(0);
        let fb = b.1.get("free").and_then(Value::as_i64).unwrap_or(0);
        fb.cmp(&fa).then_with(|| a.0.cmp(&b.0))
    });
    if out.is_empty() { (Vec::new(), "no fresh capacity memo shows a free slot".into()) } else { (out, String::new()) }
}

/// A room a meeting can live in: a minted meld room, a task's room or a pair room. A standing room holds no epochs.
fn is_meeting_room(room: &str) -> bool {
    !standing::is_standing_room(room) && (is_minted(room) || is_pair(room))
}

/// `meld._team_norms` / `_seed_norms` over duty 9's settings (the door's own reads, for a caller with no seat).
fn team_norms(settings: &Settings) -> meeting::Norms {
    meeting::Norms {
        style: Some(settings.text(meeting::STYLE)),
        stall_m: Some(settings.int(meeting::STALL)),
        abandon_h: Some(meeting::ABANDON_AFTER_H),
        quote: Some(meeting::QUOTE_RULE),
        ..meeting::Norms::default()
    }
}

fn seed_norms(seed: &str, settings: &Settings) -> meeting::Norms {
    let fallback = if meeting::norms_search(seed).is_some() { meeting::Norms::default() } else { team_norms(settings) };
    meeting::read_norms(seed, &fallback)
}

fn live_seat(store: &ChatStore, name: &str, now: i64, memo: &mut BTreeMap<String, String>) -> String {
    if let Some(hit) = memo.get(name) {
        return hit.clone();
    }
    let resolved = crate::roster::resolve_live_seat(store, name, now).unwrap_or_else(|| name.to_string());
    memo.insert(name.to_string(), resolved.clone());
    resolved
}

/// `meld.life_of`: (the lifecycle, its norms, the time of its last move or None, the seats that yielded) for one epoch, read from every row of it.
#[allow(clippy::too_many_arguments)]
fn life_of(
    store: &ChatStore,
    room: &Room,
    epoch: i64,
    seed: &str,
    convener: &str,
    invited: &[String],
    left: &BTreeSet<String>,
    now: i64,
    settings: &Settings,
    seat_memo: &mut BTreeMap<String, String>,
) -> (meeting::Life, meeting::Norms, Option<i64>, BTreeSet<String>) {
    let spoken: Vec<meeting::Spoken> = room
        .rows
        .iter()
        .zip(&room.said)
        .filter_map(|(m, s)| {
            let s = s.as_ref().filter(|s| s.epoch == Some(epoch))?;
            Some(meeting::Spoken {
                from: live_seat(store, &s.from, now, seat_memo),
                text: s.text.clone(),
                at: meeting::row_time(m.get("ts").and_then(Value::as_str)),
                marker: s.marker.map(str::to_string),
                ready: s.ready.map(i128::from),
            })
        })
        .collect();
    let n = seed_norms(seed, settings);
    let mut parties: BTreeSet<String> = invited.iter().map(|s| live_seat(store, s, now, seat_memo)).collect();
    parties.insert(live_seat(store, convener, now, seat_memo));
    if n.ask() == Some("help") {
        parties.extend(
            meeting::rescuers(&room.rows, epoch)
                .into_iter()
                .map(|s| live_seat(store, &s, now, seat_memo)),
        );
    }
    // A seat whose latest join/leave event in this epoch is its own [MELD-LEFT] is out of the meeting: the
    // lifecycle must neither owe it a turn nor name it in the stall's why (door.rs `left_seats`, last event wins).
    parties.retain(|p| !left.contains(p));
    let last = spoken.iter().filter_map(|r| r.at).max();
    let parties: Vec<String> = parties.into_iter().collect();
    (meeting::lifecycle(&spoken, &parties, now, &n, None), n, last, meeting::yielded(&spoken))
}

/// `meld.reach`: (Ok, "") when a wake can reach `seat`, else Err(why): resting (or an unreadable rest record, which
/// holds as resting), or no live beacon — the same two reads the ask door makes, through the post door's Poster.
fn reach(poster: &Poster, seat: &str, now: f64) -> Result<(), String> {
    if poster.rests_whole(seat, now) {
        return Err(format!("{seat} is resting"));
    }
    match poster.wake_verdict(seat, now) {
        Some((verdict, _)) if verdict == crate::beacons::DEAF => Err(format!("{seat} has no live beacon")),
        Some((verdict, _)) if verdict == crate::beacons::NOT_BEGUN => Err(format!("{seat} has not begun")),
        _ => Ok(()),
    }
}

/// `tags.ask`: one sealed ask's text (its field is the text's own `sealed_of`, carried on the row it joins).
fn ask_text(of: &str, wants: &str, body: &str, id: Option<&str>) -> String {
    let attrs: Vec<(&str, String)> = [
        ("id", id.unwrap_or("").to_string()),
        ("of", of.to_string()),
        ("wants", wants.to_string()),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .collect();
    crate::tags::render("ask", &attrs, Some(body))
}

/// `_first`: the first wake's words and seats — the seats whose move it is, or the other side when none of them can be
/// reached.
fn first(c: &[(&str, String)], owed: &[String], parties: &[String], poster: &Poster, now: f64) -> (String, Vec<String>) {
    let got: Vec<(&String, Result<(), String>)> = owed.iter().map(|s| (s, reach(poster, s, now))).collect();
    let to: Vec<String> = got.iter().filter(|(_, r)| r.is_ok()).map(|(s, _)| (*s).clone()).collect();
    let skipped: Vec<String> = got.iter().filter_map(|(_, r)| r.as_ref().err().cloned()).collect();
    if !to.is_empty() {
        let skip = if skipped.is_empty() { String::new() } else { t("stall_skipped", &[kv("who", skipped.join("; "))]) };
        let mut kw = c.to_vec();
        kw.push(kv("skipped", skip));
        return (t("stall_wake", &kw), to);
    }
    let others: Vec<(&String, Result<(), String>)> = parties.iter().filter(|s| !owed.iter().any(|o| o == *s)).map(|s| (s, reach(poster, s, now))).collect();
    let to: Vec<String> = others.iter().filter(|(_, r)| r.is_ok()).map(|(s, _)| (*s).clone()).collect();
    if !to.is_empty() {
        let who = if skipped.is_empty() { "nobody owes the move".to_string() } else { skipped.join("; ") };
        let mut kw = c.to_vec();
        kw.push(kv("who", who));
        return (t("stall_routed", &kw), to);
    }
    let mut who = skipped;
    who.extend(others.iter().filter_map(|(_, r)| r.as_ref().err().cloned()));
    let mut kw = c.to_vec();
    kw.push(kv("who", who.join("; ")));
    (t("stall_nobody", &kw), Vec::new())
}

/// The one team a project is: fleet's own projects read as "fleet".
fn team_of(project: &str, fleet: &[String]) -> String {
    if fleet.iter().any(|p| p == project) { "fleet".to_string() } else { project.to_string() }
}

/// The meeting's team: the convener's, else the one team its other seats share (a machine that opened it has none).
/// None when no seat's record names a project, or the seats without the convener's name differ.
fn meeting_team(convener: &str, parties: &[String], roster: &crate::roster::Rows, fleet: &[String]) -> Option<String> {
    let team = |seat: &str| {
        crate::roster::seat_row(seat, roster)?.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).map(|p| team_of(p, fleet))
    };
    if let Some(own) = team(convener).filter(|_| !crate::store::is_machine(convener)) {
        return Some(own);
    }
    let teams: BTreeSet<String> = parties.iter().filter_map(|p| team(p)).collect();
    if teams.len() == 1 { teams.into_iter().next() } else { None }
}

/// `_invite`: a later wake's words and seat — one live seat with room, outside the meeting and not asked by an earlier
/// wake, of the meeting's own project; a meeting whose project cannot be read invites nobody.
#[allow(clippy::too_many_arguments)]
fn invite(
    c: &[(&str, String)],
    parties: &[String],
    left: &BTreeSet<String>,
    convener: &str,
    rows: &[Row],
    epoch: i64,
    poster: &Poster,
    now: f64,
    n: &meeting::Norms,
    store: &ChatStore,
    settings: &Settings,
) -> (String, Vec<String>) {
    let (seats, why) = free_seats(store, settings, now);
    let asked: BTreeSet<String> = rows
        .iter()
        .filter(|r| r.get("from").and_then(Value::as_str) == Some(meeting::WAKE_SENDER))
        .filter_map(|r| crate::tags::form(r))
        .flatten()
        .filter(|item| item.get("tag").and_then(Value::as_str) == Some("ask"))
        .filter_map(|item| item.get("attrs").and_then(Value::as_object).and_then(|a| a.get("of")).and_then(Value::as_str).map(cf))
        .collect();
    let (roster_rows, _failed) = crate::roster::roster_checked_shared(store);
    let fleet: Vec<String> = settings
        .foreign(FLEET_PROJECTS)
        .and_then(|v| {
            let base = fleetd_infra::settings_read::fleet_default_words(FLEET_PROJECTS);
            fleetd_infra::settings_keyed::resolve_delta(&base, &v)
                .or_else(|| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()))
        })
        .unwrap_or_else(|| FLEET_PROJECTS_DEFAULT.map(str::to_string).to_vec());
    let team = meeting_team(convener, parties, &roster_rows, &fleet);
    // A seat that left the meeting is outside it, not an outsider to rescue: it stays taken, never invited back.
    let taken: BTreeSet<String> = parties.iter().map(|p| cf(p)).chain(left.iter().map(|p| cf(p))).chain(asked.iter().cloned()).collect();
    let skip_roles: BTreeSet<String> = STALL_SKIP_ROLES.iter().map(|r| cf(r)).collect();
    let traits = settings.role_traits();
    let mut own_work: Vec<String> = Vec::new();
    let mut no_offers: Vec<String> = Vec::new();
    for (seat, memo) in seats {
        if taken.contains(&cf(&seat)) {
            continue;
        }
        let theirs = memo
            .get("project")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .or_else(|| {
                crate::roster::seat_row(&seat, &roster_rows)
                    .and_then(|r| r.get("project"))
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty())
            })
            .map(|p| team_of(p, &fleet));
        if team.is_none() || theirs != team {
            continue;
        }
        let role = poster.seat_role(&seat);
        if let Some(name) = role.as_deref().filter(|r| skip_roles.contains(&cf(r))) {
            own_work.push(format!("{seat} is a {name}"));
            continue;
        }
        if poster.is_test_seat(&seat)
            || !fleetd_infra::role_traits::Traits::new(&traits, &seat, role.as_deref()).on(fleetd_infra::role_traits::OFFERS)
        {
            no_offers.push(seat.clone());
            continue;
        }
        if reach(poster, &seat, now).is_ok() {
            let key = if n.ask() == Some("help") { "stall_invite_help" } else { "stall_invite" };
            let mut kw = c.to_vec();
            kw.push(kv("free", memo.get("free").and_then(Value::as_i64).unwrap_or(0)));
            kw.push(kv("parties", parties.join(", ")));
            kw.push(kv("epoch", epoch));
            let words = t(key, &kw);
            return (words, vec![seat]);
        }
    }
    let mut reason = if team.is_none() {
        "the meeting's project cannot be read, so no other seat is asked".to_string()
    } else if why.is_empty() {
        "every seat with room is in it, resting, deaf or on another team".to_string()
    } else {
        why
    };
    if !own_work.is_empty() {
        reason = format!("{reason}, or takes only its own person's work: {}", own_work.join(", "));
    }
    if !no_offers.is_empty() {
        reason = format!("{reason}, or takes no offers: {}", no_offers.join(", "));
    }
    let mut kw = c.to_vec();
    kw.push(kv("reason", reason));
    kw.push(kv("abandon", n.abandon_h()));
    (t("stall_noroom", &kw), Vec::new())
}

/// Whether the meeting's lead (`convener`) has posted its outcome in `epoch`: closed its side with `[DONE]` carrying a
/// valid outcome block (or a plain design close where no block is owed), excluding coordinate rooms, help asks, machine
/// openers, and a solo author `MELD SUBMIT` on a code tip still waiting for its first reviewer.
#[allow(clippy::too_many_arguments)]
fn lead_posted_outcome(
    store: &ChatStore,
    room: &Room,
    epoch: i64,
    seed: &str,
    convener: &str,
    closed: &BTreeSet<String>,
    n: &meeting::Norms,
    now_i: i64,
    seat_memo: &mut BTreeMap<String, String>,
) -> bool {
    if coordinate::is_coordinate(seed) || n.ask() == Some("help") || crate::store::is_machine(convener) || !closed.contains(convener) {
        return false;
    }
    let Some(last_done) = room
        .said()
        .filter(|s| s.epoch == Some(epoch) && s.marker == Some("DONE") && live_seat(store, &s.from, now_i, seat_memo) == convener)
        .last()
    else {
        return false;
    };
    match meldblock::parse_outcome(&last_done.text) {
        (Some(block), _) => {
            let solo_author_submit = last_done.text.contains(SUBMIT)
                && meldblock::code_tip(block.get("tip").map(String::as_str)).is_some()
                && closed.len() <= 1;
            !solo_author_submit
        }
        (None, Some(why)) => why == meldblock::NO_BLOCK && !converge::is_converge(seed) && n.tip.is_none(),
        (None, None) => false,
    }
}

fn nobody_objects(
    store: &ChatStore,
    room: &Room,
    epoch: i64,
    convener: &str,
    n: &meeting::Norms,
    now_i: i64,
    seat_memo: &mut BTreeMap<String, String>,
) -> bool {
    let said: Vec<(String, &Said)> =
        room.said().filter(|s| s.epoch == Some(epoch)).map(|s| (live_seat(store, &s.from, now_i, seat_memo), s)).collect();
    let Some(close) = said.iter().rposition(|(from, s)| from == convener && s.marker == Some("DONE")) else { return false };
    let agreed = meldblock::parse_outcome(&said[close].1.text).0.is_some_and(|b| {
        b.get("outcome").is_some_and(|o| o == "AGREED") && meldblock::code_tip(b.get("tip").map(String::as_str)).is_none()
    });
    if !agreed || n.tip.is_some() {
        return false;
    }
    let agrees = |text: &str| meldblock::reported_outcome(text).is_none_or(|b| b.get("outcome").is_some_and(|o| o == "AGREED"));
    let (mut marked, mut outcome, mut last) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    for (i, (from, s)) in said.iter().enumerate().filter(|(_, (from, s))| from != convener && s.from != meeting::WAKE_SENDER && s.ready.is_none()) {
        if i > close && s.marker.is_some_and(|m| m != "DONE") {
            return false;
        }
        last.insert(from, s.text.as_str());
        if let Some(mk) = s.marker {
            marked.insert(from, mk == "HOLD" && !converge::opens_sealed(&s.text));
        }
        if meldblock::reported_outcome(&s.text).is_some() {
            outcome.insert(from, agrees(&s.text));
        }
    }
    !marked.values().any(|held| *held) && outcome.values().all(|ok| *ok) && !last.values().any(|text| crate::holdguard::verdict_leads(text))
}

/// Close a stalled meeting whose lead already posted an outcome: one ambient sealed row from `meetings` saying why in
/// `words`, inviting and waking nobody. `last` keys the row, so a meeting a late turn opened again can close again.
fn auto_close(
    store: &ChatStore,
    plane: &WakePlane,
    room_name: &str,
    epoch: i64,
    last: Option<i64>,
    words: &str,
) -> Result<(Option<crate::types::ChatRow>, Option<f64>), String> {
    let fact = crate::tags::render(
        "fact",
        &[
            ("kind", "meld-stall".to_string()),
            ("about", format!("meld:{epoch}")),
            ("is", "closed".to_string()),
            ("by", meeting::WAKE_SENDER.to_string()),
        ],
        None,
    );
    let text = format!("[MELD e:{epoch}] {fact} {}", crate::tags::render("say", &[], Some(words)));
    let seed_key = agreement::load_machine_seed(store).ok().flatten();
    let key = format!("meld-closed:{}:{epoch}:{}", slug(room_name), last.unwrap_or(0));
    let row = crate::post::machine_row_sealed(
        store,
        room_name,
        meeting::WAKE_SENDER,
        &text,
        seed_key.as_ref(),
        Some(&key),
        crate::tags::sealed_of(&text),
        true,
    )
    .map_err(|e| e.to_string())?;
    plane.notify_room(room_name);
    Ok((Some(row), None))
}

/// `look`: (the wake row posted or None, when to look again or None) for the newest meeting in `room`.
#[allow(clippy::too_many_arguments)]
fn stall_look_room(
    store: &ChatStore,
    settings: &Settings,
    plane: &WakePlane,
    poster: &Poster,
    room_name: &str,
    room: &Room,
    now: f64,
    seat_memo: &mut BTreeMap<String, String>,
) -> Result<(Option<crate::types::ChatRow>, Option<f64>), String> {
    let now_i = now as i64;
    let Some(epoch) = room.seeds().iter().map(|s| s.0).max().or_else(|| room.said().filter_map(|s| s.epoch).max()) else { return Ok((None, None)) };
    let (Some(_), Some(convener), Some(seed)) = room.seed_at(epoch) else { return Ok((None, None)) };
    let convener = live_seat(store, &convener, now_i, seat_memo);
    let invited: Vec<String> = invited(&seed).into_iter().map(|s| live_seat(store, &s, now_i, seat_memo)).collect();
    // The seats whose latest join/leave event in this epoch is their own [MELD-LEFT], resolved the way the
    // parties below are: a stall notice never names one, owes it a turn, or invites it back.
    let left: BTreeSet<String> = left_seats(room, epoch).into_keys().map(|s| live_seat(store, &s, now_i, seat_memo)).collect();
    let (life, n, last, yielded) = life_of(store, room, epoch, &seed, &convener, &invited, &left, now_i, settings, seat_memo);
    // Before an hour a party named nobody is late; after it the quiet counts from that hour.
    let (passed, ahead) = hours_said(room, epoch, now_i);
    if let Some(hour) = ahead {
        return Ok((None, Some(hour as f64)));
    }
    let last = last.max(passed);
    let wakes = meeting::wakes_of(&room.rows, epoch, last);
    let (stage, again) = meeting::next_wake(&life, last, &wakes, now_i, &n, STALL_WAKES, STALL_REWAKE_M);
    let Some(stage) = stage else { return Ok((None, again)) };
    // Asked only when a wake is due: an ended meeting would refuse the answer the wake asks for.
    if ended(store, room, epoch) {
        return Ok((None, None));
    }
    let mut parties: Vec<String> = std::iter::once(convener.clone()).chain(invited.iter().cloned()).collect();
    parties.retain(|p| !crate::store::is_machine(p) && !left.contains(p));
    parties.sort();
    parties.dedup();
    let c = [kv("via", "meld"), kv("room", room_name), kv("idle", life.idle_m), kv("why", life.why.as_str())];
    let closed: BTreeSet<String> = room
        .said()
        .filter(|s| s.epoch == Some(epoch) && s.marker == Some("DONE"))
        .map(|s| live_seat(store, &s.from, now_i, seat_memo))
        .collect();
    // A seat that closed or yielded is never the one a wake routes to: when nobody else can take it, nobody is woken.
    // A coordinate meld counts only DONE as an answer, so a YIELD or HOLD excuses nobody there.
    let open_parties: Vec<String> = if coordinate::is_coordinate(&seed) {
        parties.iter().filter(|p| !closed.contains(*p)).cloned().collect()
    } else {
        parties.iter().filter(|p| !closed.contains(*p) && !yielded.contains(*p)).cloned().collect()
    };
    // A meeting whose lead posted an outcome closes by itself, asking and inviting nobody, when it waits only for
    // resting seat(s) or when nobody objects and no party named an hour it goes on at.
    if lead_posted_outcome(store, room, epoch, &seed, &convener, &closed, &n, now_i, seat_memo) {
        let resting = !life.owed.is_empty()
            && life.owed.iter().all(|s| poster.rests_known(s, now))
            && open_parties.iter().all(|s| poster.rests_known(s, now));
        let words = if resting {
            Some(t("stall_closed_resting", &[kv("room", room_name), kv("lead", &convener), kv("who", life.owed.join(", "))]))
        } else if passed.is_none() && nobody_objects(store, room, epoch, &convener, &n, now_i, seat_memo) {
            Some(t("stall_closed_silent", &[kv("room", room_name), kv("lead", &convener)]))
        } else {
            None
        };
        if let Some(words) = words {
            return auto_close(store, plane, room_name, epoch, last, &words);
        }
    }
    // A coordinate room closes on its parties' own DONES, so every stall wake — not only the first — asks the seats
    // still owing one; the outsider invite is the rescue for meetings, never for this kind.
    let (words, to) = if stage == 1 || coordinate::is_coordinate(&seed) {
        first(&c, &life.owed, &open_parties, poster, now)
    } else {
        invite(&c, &parties, &left, &convener, &room.rows, epoch, poster, now, &n, store, settings)
    };
    let words = format!("{words} {}", t("stall_until", &c));
    let fact = crate::tags::render(
        "fact",
        &[
            ("kind", "meld-stall".to_string()),
            ("about", format!("meld:{epoch}")),
            ("is", stage.to_string()),
            ("by", meeting::WAKE_SENDER.to_string()),
        ],
        None,
    );
    let asks: Vec<String> = to
        .iter()
        .map(|seat| {
            let wants = format!("verdict:meld:{epoch}");
            let id = format!("meld-stall:{epoch}:{stage}");
            ask_text(seat, &wants, &words, Some(id.as_str()))
        })
        .collect();
    let asks = if asks.is_empty() { vec![crate::tags::render("say", &[], Some(&words))] } else { asks };
    let mut parts: Vec<String> = Vec::new();
    if !to.is_empty() {
        parts.push(to.iter().map(|s| format!("@{s}")).collect::<Vec<_>>().join(" "));
    }
    parts.push(fact);
    parts.extend(asks);
    let text = parts.join(" ");
    let seed_key = agreement::load_machine_seed(store).ok().flatten();
    let row = crate::post::machine_row_sealed(store, room_name, meeting::WAKE_SENDER, &text, seed_key.as_ref(), None, crate::tags::sealed_of(&text), false)
        .map_err(|e| e.to_string())?;
    plane.notify_room(room_name);
    Ok((Some(row), again))
}

/// `converge.look`: reveal a converge epoch whose window passed, or whose every required diagnosis is in with no reveal
/// yet (a race between two last says). -> (when to look again or None, whether a reveal row was posted).
fn converge_look_room(
    store: &ChatStore,
    plane: &WakePlane,
    poster: &Poster,
    room_name: &str,
    room: &Room,
    now: f64,
) -> Result<(Option<f64>, bool), String> {
    let (epoch, convener, seed) = room.seed(None, false);
    let Some(w) = seed.as_deref().and_then(converge::blind_window) else { return Ok((None, false)) };
    let (Some(epoch), Some(convener)) = (epoch, convener) else { return Ok((None, false)) };
    if ended(store, room, epoch) {
        return Ok((None, false));
    }
    let invited = invited(seed.as_deref().unwrap_or(""));
    let (parties, req) = blind_parties_of(room, epoch, Some(convener.as_str()), &invited);
    // The timer's own party read takes the same seats out as the door's `blind_parties`: a seat whose latest
    // join/leave event is its own [MELD-LEFT] is out of the round — not required, not @-named by the REVEAL.
    let left: BTreeSet<String> = left_seats(room, epoch).into_keys().collect();
    let live = |v: Vec<String>| -> Vec<String> { v.into_iter().filter(|p| !left.contains(p)).collect() };
    let (parties, req) = (live(parties), live(req));
    let review_fn = |_: &str, _: &[String]| BTreeMap::<String, Value>::new();
    let door = Door {
        store,
        poster,
        seat: meeting::WAKE_SENDER.to_string(),
        via: "meld".to_string(),
        client: Value::Null,
        session: None,
        review: &review_fn,
    };
    let (sealed, revealed) = converge::state(&door.converge_rows(room), epoch, &parties);
    if revealed {
        return Ok((None, false));
    }
    let due = epoch + w;
    let sealed_low: BTreeSet<String> = sealed.iter().map(|s| cf(s)).collect();
    let req_low: BTreeSet<String> = req.iter().map(|p| cf(p)).collect();
    let every = req_low.iter().all(|p| sealed_low.contains(p));
    if !every && (now as i64) < due {
        return Ok((Some(due as f64), false));
    }
    let in_n = req_low.intersection(&sealed_low).count();
    let why = if every {
        "every invited party is in".to_string()
    } else {
        format!("the {w}s entry window passed; {in_n} of {} in", req_low.len())
    };
    let got = door.diagnoses(room_name, epoch, &sealed, None);
    let text = door.reveal_with_pack(room_name, epoch, &got, &parties, meeting::WAKE_SENDER, &why, &room.rows, &[]);
    let seed_key = agreement::load_machine_seed(store).ok().flatten();
    let row = crate::post::machine_row(store, room_name, meeting::WAKE_SENDER, &text, seed_key.as_ref(), None).map_err(|e| e.to_string())?;
    if let Ok(Value::Object(map)) = serde_json::to_value(&row) {
        mirror_row(store, &store.settings(), room_name, &map);
    }
    plane.notify_room(room_name);
    Ok((None, true))
}

/// The timer.
#[derive(Default)]
pub struct Watch {
    due: BTreeMap<String, f64>,
    token: Option<u64>,
}

impl Watch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every meeting room that moved inside the abandon window: the first
    /// pass, or one after the plane lost track.
    fn candidates(&self, store: &ChatStore, _settings: &Settings, now: f64) -> Vec<String> {
        let since = now - meeting::ABANDON_AFTER_H as f64 * 3600.0;
        let mut out = Vec::new();
        let Ok(names) = crate::read::list_room_names(store, true) else { return out };
        for room in names {
            if !is_meeting_room(&room) {
                continue;
            }
            let mtime = std::fs::metadata(store.room_path(&room))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64());
            if mtime.is_some_and(|m| m >= since) {
                out.push(room);
            }
        }
        out
    }

    /// Look at each meeting room written since the last pass and each whose stall is due. -> seconds until the next look.
    pub fn pass_once(&mut self, store: &ChatStore, settings: &Settings, plane: &WakePlane, seats: Option<&dyn SeatSide>, now: f64) -> f64 {
        let written = self.token.and_then(|t| plane.since(t));
        self.token = Some(plane.token());
        let mut rooms: BTreeSet<String> = match written {
            None => self.candidates(store, settings, now).into_iter().collect(),
            Some(w) => w.into_iter().filter(|r| is_meeting_room(r)).collect(),
        };
        rooms.extend(self.due.iter().filter(|(_, at)| **at <= now).map(|(r, _)| r.clone()));
        let wakes = STALL_WAKES > 0;
        let caller = Caller { name: meeting::WAKE_SENDER.to_string(), public_key_hex: String::new(), principal_id: None, project_id: None };
        let poster = Poster::new(store, settings, plane, caller).with_seats(seats);
        let mut seat_memo: BTreeMap<String, String> = BTreeMap::new();
        for room in rooms {
            self.due.remove(&room);
            let checked = read_checked(store, &room);
            if checked.fault.as_deref() == Some("unreadable") {
                continue;
            }
            let mut due: Vec<f64> = Vec::new();
            let mut failed = false;
            if is_meeting_room(&room) {
                let mut parsed_room = Room::of(checked.rows.clone());
                // A converge meld's REVEAL is due whether or not stalls wake; the reveal is read before the
                // stall, which then sees it.
                let converge_posted = match converge_look_room(store, plane, &poster, &room, &parsed_room, now) {
                    Ok((v, posted)) => {
                        due.extend(v);
                        posted
                    }
                    Err(_) => {
                        failed = true;
                        false
                    }
                };
                if !failed && wakes {
                    if converge_posted {
                        match Room::read(store, &room) {
                            Ok(fresh) => parsed_room = fresh,
                            Err(_) => continue,
                        }
                    }
                    match stall_look_room(store, settings, plane, &poster, &room, &parsed_room, now, &mut seat_memo) {
                        Ok((_, v)) => due.extend(v),
                        Err(_) => failed = true,
                    }
                }
            }
            if failed {
                due.push(now + cap(settings));
            }
            if let Some(next) = due.iter().copied().reduce(f64::min) {
                self.due.insert(room, next);
            }
        }
        let nxt = self.due.values().copied().reduce(f64::min);
        match nxt {
            None => cap(settings),
            Some(n) => (0.0f64).max(cap(settings).min(n - now)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn scratch() -> (std::path::PathBuf, ChatStore, Settings, WakePlane) {
        let dir = std::env::temp_dir().join(format!("fleet-stallwake-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let chat = dir.join("chat");
        let global = dir.join("global");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({
                "meeting.stall_look_max_s": 60,
            })
            .to_string(),
        )
        .unwrap();
        let store = ChatStore::new(&chat, &global);
        let settings = Settings::new(&global);
        (dir, store, settings, WakePlane::new())
    }

    /// A stamped meld room: convener's PROBLEM seed inviting `peer`, then `peer`'s READY — every row `age_s` old.
    fn meeting_room(store: &ChatStore, room: &str, epoch: i64, age_s: i64) {
        let ts = |e: i64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
        let seed = format!("[MELD e:{epoch}] PROBLEM: settle the thing | convener=alice invited=bob | NORMS: style=pair stall=1m abandon=24h quote=off");
        let ready = format!("@alice [MELD e:{epoch}] READY:{epoch} (bob joined the meld)");
        let rows = [
            serde_json::json!({"ts": ts(epoch - age_s), "from": "alice", "text": seed, "id": "r1"}),
            serde_json::json!({"ts": ts(epoch - age_s + 30), "from": "bob", "text": ready, "id": "r2"}),
        ];
        let mut text = String::new();
        for r in rows {
            text.push_str(&serde_json::to_string(&r).unwrap());
            text.push('\n');
        }
        std::fs::write(store.room_path(room), text).unwrap();
    }

    /// A live beacon row for `seat`: our own pid waits, so `beacons::wake_path` reads COVERED and reach() passes.
    fn beacon(store: &ChatStore, seat: &str) {
        let dir = crate::beacons::registry_dir(&store.global_dir);
        std::fs::create_dir_all(&dir).unwrap();
        let body = serde_json::json!({"seat": seat, "phase": "waiting", "ended": null}).to_string();
        std::fs::write(dir.join(format!("{}.{:016}.json", seat, std::process::id())), body).unwrap();
    }

    fn room_rows(store: &ChatStore, room: &str) -> Vec<Row> {
        crate::rows::read_checked(store, room).rows.clone()
    }

    #[test]
    fn a_seedless_higher_stamp_does_not_seize_the_meeting() {
        let (_dir, store, settings, plane) = scratch();
        let now = real_now();
        let e = (now as i64) - 3600;
        let room = "meld-1-seize";
        write_rows(
            &store,
            room,
            now as i64,
            &[
                (3600, "alice", seed_text(e, "bob")),
                (3590, "bob", ready_text("bob", e)),
                (60, "carol", format!("@carol [MELD e:{}] drifting into other talk", e + 500)),
            ],
        );
        beacon(&store, "bob");
        let mut watch = Watch::new();
        watch.pass_once(&store, &settings, &plane, None, now);
        let (text, at) = the_wake(&store, room);
        assert!(at.contains("bob"), "the owed seat keeps the wake: {text}");
        assert!(text.contains(&format!("meld:{e}")), "the wake names the seeded meeting's epoch: {text}");
    }

    #[test]
    fn a_meeting_past_its_stall_bar_wakes_the_owed_seat_once() {
        let (dir, store, settings, plane) = scratch();
        // Real now: the wake row's own ts is the post's clock, and the rewake is measured from it.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let epoch = now as i64;
        meeting_room(&store, "meld-1-settle", epoch, 600);
        beacon(&store, "bob");
        let mut watch = Watch::new();
        // First pass: the room is inside the abandon window by mtime; its stall fell due 9 minutes ago.
        let wait = watch.pass_once(&store, &settings, &plane, None, now);
        assert!(wait > 0.0 && wait <= 60.0, "wait {wait}");
        let rows = room_rows(&store, "meld-1-settle");
        let wakes: Vec<&Row> = rows.iter().filter(|r| r.get("from").and_then(Value::as_str) == Some("meetings")).collect();
        assert_eq!(wakes.len(), 1, "one stall wake row: {rows:?}");
        let text = wakes[0].get("text").and_then(Value::as_str).unwrap_or("");
        assert!(text.contains("<fact kind=\"meld-stall\""), "{text}");
        assert!(text.contains("<ask"), "{text}");
        // A second pass inside the rewake window looks again only at the cap and posts nothing new.
        let wait2 = watch.pass_once(&store, &settings, &plane, None, now + 10.0);
        assert!(wait2 > 0.0);
        let rows2 = room_rows(&store, "meld-1-settle");
        let wakes2: Vec<&Row> = rows2.iter().filter(|r| r.get("from").and_then(Value::as_str) == Some("meetings")).collect();
        assert_eq!(wakes2.len(), 1, "no second wake inside the rewake window");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Rows for one room, each `(seconds before now, from, text)`.
    fn write_rows(store: &ChatStore, room: &str, now: i64, rows: &[(i64, &str, String)]) {
        let ts = |e: i64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
        let mut text = String::new();
        for (i, (ago, from, body)) in rows.iter().enumerate() {
            let mut row = serde_json::json!({"ts": ts(now - ago), "from": from, "text": body, "id": format!("r{i}")});
            // The door seals each marked chunk with its marker (a DONE counts only so).
            if let Some(mk) = MARKERS.iter().find(|mk| body.ends_with(&format!("[{mk}]"))) {
                row["meld_marker"] = Value::from(*mk);
            }
            text.push_str(&serde_json::to_string(&row).unwrap());
            text.push('\n');
        }
        std::fs::write(store.room_path(room), text).unwrap();
    }

    /// The one stall wake row's text and the seats it addresses (its leading @names and its asks' `of`).
    fn the_wake(store: &ChatStore, room: &str) -> (String, BTreeSet<String>) {
        let rows = room_rows(store, room);
        let wakes: Vec<&Row> = rows.iter().filter(|r| r.get("from").and_then(Value::as_str) == Some("meetings")).collect();
        assert_eq!(wakes.len(), 1, "one stall wake row: {rows:?}");
        let text = wakes[0].get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let head = text.split("<fact").next().unwrap_or("");
        let at: BTreeSet<String> = head.split_whitespace().filter_map(|w| w.strip_prefix('@')).map(str::to_string).collect();
        let of: BTreeSet<String> = text.split("of=\"").skip(1).filter_map(|s| s.split('"').next()).map(str::to_string).collect();
        assert_eq!(at, of, "the @names and the asks name the same seats: {text}");
        (text, at)
    }

    fn real_now() -> f64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
    }

    fn seed_text(epoch: i64, invited: &str) -> String {
        format!("[MELD e:{epoch}] PROBLEM: keep the queue moving | convener=alice invited={invited} | NORMS: style=pair stall=1m abandon=24h quote=off")
    }

    fn ready_text(seat: &str, epoch: i64) -> String {
        format!("@alice [MELD e:{epoch}] READY:{epoch} ({seat} joined the meld)")
    }

    fn chunk(epoch: i64, words: &str, marker: &str) -> String {
        format!("[MELD e:{epoch}] {words} [{marker}]")
    }

    fn seats(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_stall_goes_to_the_convener_alone_once_every_joiner_has_yielded_or_closed() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-1-open";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", seed_text(e, "bob,carol,dave")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (3570, "dave", ready_text("dave", e)),
                (1800, "bob", chunk(e, "my leg landed; closing", "DONE")),
                (1200, "carol", chunk(e, "my leg is clear", "YIELD")),
                (600, "dave", chunk(e, "unchanged, nothing queued", "YIELD")),
            ],
        );
        for s in ["alice", "bob", "carol", "dave"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert_eq!(to, seats(&["alice"]), "only the silent convener owes the outcome: {text}");
        assert!(text.contains("bob closed; carol, dave yielded; waiting on alice"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: the stall pass read the invite's party list, not the room's leaves, so a seat that had
    // stepped out was still owed a turn — the notice woke it and named it.
    #[test]
    fn a_seat_that_left_is_not_named_by_the_stall_notice() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-7-left";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", seed_text(e, "bob,carol")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (1200, "bob", "@bob [MELD-LEFT] seat=bob".to_string()),
                (600, "carol", chunk(e, "my leg is clear", "YIELD")),
            ],
        );
        // bob keeps a live beacon: the wake could reach it — the exclusion is the leave, not reachability.
        for s in ["alice", "bob", "carol"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert!(!to.contains("bob"), "the seat that left is never the wake's seat: {text}");
        assert!(!text.contains("bob"), "the stall notice never names the seat that left: {text}");
        assert!(text.contains("alice") || text.contains("carol"), "the notice still names the seats still in the meeting: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: a leave that a later READY row supersedes is no leave — last event wins, so the seat
    // that stepped back in is owed its turn and named like any member still in the meeting.
    #[test]
    fn a_seat_that_joins_again_after_leaving_is_named_by_the_stall_notice() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-7-rejoin";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", seed_text(e, "bob,carol")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (1200, "bob", "@bob [MELD-LEFT] seat=bob".to_string()),
                // bob's READY lands after its leave: last event wins and the seat is back in the meeting.
                (1100, "bob", ready_text("bob", e)),
                (600, "carol", chunk(e, "my leg is clear", "YIELD")),
            ],
        );
        for s in ["alice", "bob", "carol"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert!(to.contains("bob"), "the seat that joined again owes its turn: {text}");
        assert!(text.contains("bob"), "the stall notice names the seat that joined again: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What `alice` posts through the door: the row the client would commit appended to the room, or the refusal.
    fn alice_says(store: &ChatStore, settings: &Settings, plane: &WakePlane, args: &[&str]) -> String {
        let poster = Poster::new(store, settings, plane, Caller { name: "alice".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let request = crate::meld::door::Request { via: "meld", args: args.iter().map(|a| a.to_string()).collect(), body: None, client: serde_json::json!({}), session: None };
        let out = crate::meld::door::answer(store, &poster, request, &|_: &str, _: &[String]| BTreeMap::new());
        let out: Value = serde_json::from_str(&fleetd_infra::pyjson::dumps(&out)).unwrap();
        for post in out["posts"].as_array().into_iter().flatten() {
            let path = store.room_path(post["room"].as_str().unwrap());
            let mut text = std::fs::read_to_string(&path).unwrap();
            text.push_str(&format!("{}\n", post["row"]));
            std::fs::write(path, text).unwrap();
        }
        out.to_string()
    }

    // danger: reached-people: without it a meeting whose lead said its hours wakes members and pulls in an outsider early.
    #[test]
    fn nobody_is_woken_or_asked_before_the_hour_the_lead_said_it_goes_on_at() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-6-hours";
        write_rows(&store, room, n, &[(3600, "alice", seed_text(e, "bob")), (3590, "bob", ready_text("bob", e)), (1800, "bob", chunk(e, "my leg is clear", "YIELD"))]);
        roster(&store, &[("alice", "fleet"), ("bob", "fleet"), ("dave", "fleet")]);
        for s in ["alice", "bob", "dave"] {
            beacon(&store, s);
        }
        let said = alice_says(&store, &settings, &plane, &["say", room, "--marker", "YIELD", "--until", "3h", "--until", "2h", "the hunt goes on at its hours"]);
        assert!(said.contains("wakes and asks nobody before"), "{said}");
        let free = [("dave", "fleet", 3)];
        for at in [now + 60.0, now + 5400.0, now + 8700.0 - 1900.0] { // two_stalls looks again 1900 s later: past the 2h hour, short of the 3h one
            let wakes = two_stalls(&store, &settings, &plane, room, &free, at);
            assert!(wakes.is_empty(), "nobody is late before the hour: {wakes:?}");
        }
        let wakes = two_stalls(&store, &settings, &plane, room, &free, now + 3.0 * 3600.0 + 120.0);
        assert!(wakes.first().is_some_and(|w| w.contains("--until")), "quiet past its last hour is a stall again, and the row names the form: {wakes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stall_wakes_nobody_when_every_joiner_yielded_and_the_convener_cannot_be_woken() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-5-open";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", seed_text(e, "bob,carol")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (1200, "bob", chunk(e, "my leg is clear", "YIELD")),
                (600, "carol", chunk(e, "unchanged", "YIELD")),
            ],
        );
        // alice has no live beacon and no roster row: she has not begun, and the wake says so instead of paging her.
        // The yielders did join, so they keep their own verdicts and still are not the ones the wake goes to.
        roster(&store, &[("bob", "fleet"), ("carol", "fleet")]);
        for s in ["bob", "carol"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert!(to.is_empty(), "nobody is woken: {text}");
        assert!(text.contains("No one in it can be woken (alice has not begun)"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stall_still_wakes_a_joiner_that_has_not_yielded_and_spares_the_ones_that_did() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-2-open";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", seed_text(e, "bob,carol,eve")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (3570, "eve", ready_text("eve", e)),
                (1200, "bob", chunk(e, "my leg is clear", "YIELD")),
                (600, "carol", chunk(e, "unchanged", "YIELD")),
            ],
        );
        for s in ["alice", "bob", "carol", "eve"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert_eq!(to, seats(&["eve"]), "the joiner that never yielded is woken, the yielders and the convener are not: {text}");
        assert!(text.contains("bob, carol yielded; waiting on eve"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_yield_from_an_older_epoch_does_not_excuse_a_joiner() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let n = now as i64;
        let (old, e) = (n - 7200, n - 3600);
        let room = "meld-3-reopened";
        write_rows(
            &store,
            room,
            n,
            &[
                (7200, "alice", seed_text(old, "bob,carol")),
                (7190, "bob", ready_text("bob", old)),
                (7000, "bob", chunk(old, "my take on the first round", "YIELD")),
                (3600, "alice", seed_text(e, "bob,carol")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (600, "carol", chunk(e, "my take", "YIELD")),
            ],
        );
        for s in ["alice", "bob", "carol"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert_eq!(to, seats(&["bob"]), "bob yielded only in the older epoch, so this one still waits on him: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pair_meld_still_hands_the_floor_back_and_forth() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-4-pair";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", seed_text(e, "bob")),
                (3590, "bob", ready_text("bob", e)),
                (1800, "bob", chunk(e, "here is my read", "YIELD")),
                (600, "alice", chunk(e, "and my answer", "YIELD")),
            ],
        );
        for s in ["alice", "bob"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert_eq!(to, seats(&["bob"]), "the convener's later YIELD hands bob the floor again: {text}");
        assert!(text.contains("alice yielded; waiting on bob"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A coordinate seed: the same NORMS stamp plus ` kind=coordinate`.
    fn coordinate_seed_text(epoch: i64, invited: &str) -> String {
        format!("[MELD e:{epoch}] PROBLEM: keep the queue moving | convener=alice invited={invited} | NORMS: style=pair stall=1m abandon=24h quote=off kind=coordinate")
    }

    #[test]
    fn a_coordinate_stall_wakes_only_the_seats_still_owing_done() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-6-coordinate";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", coordinate_seed_text(e, "bob,carol")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (1800, "alice", chunk(e, "my part is done", "DONE")),
                (1200, "bob", chunk(e, "mine too", "DONE")),
                // carol never answers; bob even yields later and still owes DONE — a yield excuses nobody here.
                (600, "bob", chunk(e, "passing the floor", "YIELD")),
            ],
        );
        for s in ["alice", "bob", "carol"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert_eq!(to, seats(&["carol"]), "only the seat still owing DONE is woken: {text}");
        assert!(text.contains("alice, bob closed; waiting on carol"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_coordinate_second_stall_still_asks_the_owing_seat_never_a_free_outsider() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-8-coordinate";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", coordinate_seed_text(e, "bob,carol")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (1800, "alice", chunk(e, "my part is done", "DONE")),
                (1200, "bob", chunk(e, "mine too", "DONE")),
                (600, "bob", chunk(e, "passing the floor", "YIELD")),
            ],
        );
        for s in ["alice", "bob", "carol", "dave"] {
            beacon(&store, s);
        }
        // dave is a free outsider — a fresh slots memo and a live beacon — the seat a later stall's invite() would pick.
        let slots = store.fleet_global().join(".state").join("stopguard-slots-dave.json");
        let memo = |at: f64| {
            std::fs::write(
                &slots,
                serde_json::json!({"v": 1, "seat": "dave", "at": at, "free": 3, "running": 0, "effective": 3}).to_string(),
            )
            .unwrap();
        };
        memo(now);
        let mut watch = Watch::new();
        watch.pass_once(&store, &settings, &plane, None, now);
        // The rewake falls due rewake_m after the first wake's row; restamp dave's memo so it is fresh for that pass.
        let later = now + 1900.0;
        memo(later);
        watch.pass_once(&store, &settings, &plane, None, later);

        let wakes: Vec<String> = room_rows(&store, room)
            .iter()
            .filter(|r| r.get("from").and_then(Value::as_str) == Some("meetings"))
            .map(|r| r.get("text").and_then(Value::as_str).unwrap_or("").to_string())
            .collect();
        assert_eq!(wakes.len(), 2, "the first stall and its rewake each post one wake: {wakes:?}");
        for text in &wakes {
            let head = text.split("<fact").next().unwrap_or("");
            let to: BTreeSet<String> = head.split_whitespace().filter_map(|w| w.strip_prefix('@')).map(str::to_string).collect();
            assert_eq!(to, seats(&["carol"]), "every coordinate stall wake asks only the seat still owing DONE: {text}");
            assert!(text.contains("of=\"carol\""), "{text}");
            assert!(!text.contains("dave"), "the free outsider is never asked: {text}");
        }
        assert!(wakes[1].contains("is=\"2\""), "the second wake is the rewake's: {}", wakes[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The seat registry alone: each seat's record names its role.
    struct Roles(BTreeMap<String, &'static str>);

    impl SeatSide for Roles {
        fn procs(&self) -> crate::beaconcensus::Procs { crate::beaconcensus::Procs { complete: true, ..Default::default() } }
        fn record(&self, seat: &str) -> serde_json::Map<String, Value> {
            self.0.get(seat).map(|r| serde_json::Map::from_iter([("role".to_string(), Value::from(*r))])).unwrap_or_default()
        }
        fn facts(&self, _: &str) -> crate::beaconcensus::SeatFacts { crate::beaconcensus::SeatFacts { agent: Some(true), ..Default::default() } }
        fn prove(&self, _: u64) -> Option<crate::beaconcensus::Proof> { None }
        fn alive(&self, _: &Value) -> bool { true }
        fn rest(&self, _: &str, _: f64) -> (&'static str, String) { ("", String::new()) }
        fn hookless(&self, _: &serde_json::Map<String, Value>) -> bool { false }
        fn last_turn(&self, _: Option<&str>, _: f64) -> Option<f64> { None }
        fn turn_opened(&self, _: &str, _: f64) -> Result<Option<f64>, String> { Ok(None) }
        fn process_start(&self, _: &str, _: &serde_json::Map<String, Value>) -> Result<f64, String> { Err("unused".into()) }
    }

    #[test]
    fn a_later_stall_never_invites_a_representative_and_says_why() {
        for (role, asked) in [("representative", false), ("worker", true)] {
            let (dir, store, settings, plane) = scratch();
            let now = real_now();
            let (n, e) = (now as i64, now as i64 - 3600);
            let room = "meld-9-open";
            write_rows(&store, room, n, &[(3600, "alice", seed_text(e, "bob")), (3590, "bob", ready_text("bob", e))]);
            for s in ["alice", "bob", "dave"] {
                beacon(&store, s);
            }
            let slots = store.fleet_global().join(".state").join("stopguard-slots-dave.json");
            let later = now + 1900.0;
            std::fs::write(&slots, serde_json::json!({"v": 1, "seat": "dave", "at": later, "free": 3, "running": 0, "effective": 3}).to_string()).unwrap();
            roster(&store, &[("alice", "fleet"), ("bob", "fleet"), ("dave", "fleet")]);
            let side = Roles(BTreeMap::from([("dave".to_string(), role)]));
            let mut watch = Watch::new();
            watch.pass_once(&store, &settings, &plane, Some(&side), now);
            watch.pass_once(&store, &settings, &plane, Some(&side), later);
            let wakes: Vec<String> = room_rows(&store, room)
                .into_iter()
                .filter_map(|r| (r.get("from").and_then(Value::as_str) == Some("meetings")).then(|| r.get("text").and_then(Value::as_str).unwrap_or("").to_owned()))
                .collect();
            assert_eq!(wakes.len(), 2, "{role}: the first stall and its rewake each post one row: {wakes:?}");
            assert_eq!(wakes[1].contains("of=\"dave\""), asked, "{role}: {}", wakes[1]);
            if !asked {
                assert!(!wakes[1].contains('@') && wakes[1].contains("takes only its own person's work: dave is a representative"), "{}", wakes[1]);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // danger: reached-people: without this test, a stalled meeting invites a seat marked takes-no-work
    // (seats.role_traits offers:off) — a wake reaching a seat fleet never routes work to.
    #[test]
    fn a_later_stall_never_invites_a_seat_whose_traits_take_no_offers() {
        for (rows, asked) in [
            (vec!["seat:dave=offers:off"], false),
            (vec!["worker=offers:off"], false),
            (vec!["seat:dave=offers:on"], true),
            (Vec::new(), true),
        ] {
            let (dir, store, settings, plane) = scratch();
            if !rows.is_empty() {
                let path = store.global_dir.join("settings.json");
                let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                doc["seats.role_traits"] = Value::from(rows.clone());
                std::fs::write(&path, doc.to_string()).unwrap();
            }
            let now = real_now();
            let (n, e) = (now as i64, now as i64 - 3600);
            let room = "meld-9-traits";
            write_rows(&store, room, n, &[(3600, "alice", seed_text(e, "bob")), (3590, "bob", ready_text("bob", e))]);
            for s in ["alice", "bob", "dave"] {
                beacon(&store, s);
            }
            let slots = store.fleet_global().join(".state").join("stopguard-slots-dave.json");
            let later = now + 1900.0;
            std::fs::write(&slots, serde_json::json!({"v": 1, "seat": "dave", "at": later, "free": 3, "running": 0, "effective": 3}).to_string()).unwrap();
            roster(&store, &[("alice", "fleet"), ("bob", "fleet"), ("dave", "fleet")]);
            let side = Roles(BTreeMap::from([("dave".to_string(), "worker")]));
            let mut watch = Watch::new();
            watch.pass_once(&store, &settings, &plane, Some(&side), now);
            watch.pass_once(&store, &settings, &plane, Some(&side), later);
            let wakes: Vec<String> = room_rows(&store, room)
                .into_iter()
                .filter_map(|r| (r.get("from").and_then(Value::as_str) == Some("meetings")).then(|| r.get("text").and_then(Value::as_str).unwrap_or("").to_owned()))
                .collect();
            assert_eq!(wakes.len(), 2, "{rows:?}: the first stall and its rewake each post one row: {wakes:?}");
            assert_eq!(wakes[1].contains("of=\"dave\""), asked, "{rows:?}: {}", wakes[1]);
            if !asked {
                assert!(!wakes[1].contains('@') && wakes[1].contains("takes no offers: dave"), "{rows:?}: {}", wakes[1]);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// The roster alone: each seat's project.
    fn roster(store: &ChatStore, seats: &[(&str, &str)]) {
        let rows: serde_json::Map<String, Value> = seats
            .iter()
            .map(|(s, p)| (s.to_string(), serde_json::json!({"project": p, "home_room": "ops", "last_seen": real_now()})))
            .collect();
        std::fs::write(store.chat_dir.join(".roster.json"), Value::Object(rows).to_string()).unwrap();
    }

    /// Two passes, at the first stall and at its rewake, with each `free` seat's memo fresh: the `meetings` rows posted.
    fn two_stalls(store: &ChatStore, settings: &Settings, plane: &WakePlane, room: &str, free: &[(&str, &str, i64)], now: f64) -> Vec<String> {
        let mut watch = Watch::new();
        for at in [now, now + 1900.0] {
            for (seat, project, n) in free {
                let memo = serde_json::json!({"v": 1, "seat": seat, "project": project, "at": at, "free": n});
                std::fs::write(store.fleet_global().join(".state").join(format!("stopguard-slots-{seat}.json")), memo.to_string()).unwrap();
            }
            watch.pass_once(store, settings, plane, None, at);
        }
        room_rows(store, room)
            .iter()
            .filter(|r| r.get("from").and_then(Value::as_str) == Some("meetings"))
            .map(|r| r.get("text").and_then(Value::as_str).unwrap_or("").to_string())
            .collect()
    }

    // danger: stuck: a misread or unbounded hour would silence a stalled meeting for good.
    /// `--until` reads one hour or instant ahead, and no hour holds a meeting past a day from the row naming it.
    #[test]
    fn an_until_hour_reads_on_the_owners_clock_and_holds_at_most_a_day() {
        let zone = crate::askdue::zone(&scratch().2);
        let at = |w: &str| crate::askdue::hour_at(w, 1_798_202_520, &zone);
        assert_eq!((at("7:00 AM PT"), at("7:00"), at("15:00 UTC")), (Some(1_798_210_800), Some(1_798_210_800), Some(1_798_210_800)));
        assert_eq!(at("2 PM"), Some(1_798_236_000));
        assert_eq!((at("7"), at("at its hours"), at("7:00 then 9:00"), at("2026-12-25T01:00:00Z")), (None, None, None, None));
        let row = serde_json::json!({"ts": "2026-12-25T12:00:00Z", "from": "alice", "text": "[MELD e:5] later [YIELD]", "meld_until": [1_798_200_000_i64 + 30 * 86_400]});
        let room = Room::of(vec![row.as_object().unwrap().clone()]);
        assert_eq!(hours_said(&room, 5, 1_798_200_000), (None, Some(1_798_200_000 + HELD_MOST_S)));
    }

    #[test]
    fn a_machine_opener_is_never_waited_for_once_the_real_seat_closed() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-10-machine";
        let seed = seed_text(e, "bob").replace("convener=alice", "convener=auto-meld");
        write_rows(&store, room, n, &[(3600, "auto-meld", seed), (3590, "bob", ready_text("bob", e)), (1800, "bob", chunk(e, "my outcome", "DONE"))]);
        roster(&store, &[("bob", "fleet"), ("dave", "fleet")]);
        for s in ["bob", "dave"] {
            beacon(&store, s);
        }
        let wakes = two_stalls(&store, &settings, &plane, room, &[("dave", "fleet", 3)], now);
        assert!(wakes.is_empty(), "every real seat closed, so nobody is woken: {wakes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only the meeting's own project is asked; a meeting whose project cannot be read asks nobody.
    #[test]
    fn a_later_stall_invites_only_the_meetings_own_project() {
        for (convener, listed, asked) in [("alice", true, Some("dave")), ("auto-meld", true, Some("dave")), ("auto-meld", false, None)] {
            let (dir, store, settings, plane) = scratch();
            let now = real_now();
            let (n, e) = (now as i64, now as i64 - 3600);
            let room = "meld-11-projects";
            let seed = seed_text(e, "bob").replace("convener=alice", &format!("convener={convener}"));
            write_rows(&store, room, n, &[(3600, convener, seed), (3590, "bob", ready_text("bob", e))]);
            let mut known = vec![("carol", "other"), ("dave", "fleet")];
            if listed {
                known.extend([("alice", "fleet"), ("bob", "fleet")]);
            }
            roster(&store, &known);
            for s in ["alice", "bob", "carol", "dave"] {
                beacon(&store, s);
            }
            let wakes = two_stalls(&store, &settings, &plane, room, &[("carol", "other", 400), ("dave", "fleet", 3)], now);
            assert_eq!(wakes.len(), 2, "{convener}: {wakes:?}");
            assert!(!wakes[1].contains("carol"), "another project's seat is never asked: {}", wakes[1]);
            match asked {
                Some(seat) => assert!(wakes[1].contains(&format!("of=\"{seat}\"")), "{convener}: {}", wakes[1]),
                None => assert!(!wakes[1].contains('@') && wakes[1].contains("project cannot be read"), "{}", wakes[1]),
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // danger: stuck: live slots memos carry `"project": null`, which short-circuited the roster fallback and skipped valid seats.
    #[test]
    fn a_later_stall_falls_back_to_roster_when_slots_memo_project_is_null_or_empty() {
        for raw_proj in [Value::Null, Value::String(String::new())] {
            let (dir, store, settings, plane) = scratch();
            let now = real_now();
            let (n, e) = (now as i64, now as i64 - 3600);
            let room = "meld-12-null-project";
            write_rows(&store, room, n, &[(3600, "alice", seed_text(e, "bob")), (3590, "bob", ready_text("bob", e))]);
            roster(&store, &[("alice", "fleet"), ("bob", "fleet"), ("dave", "fleet")]);
            for s in ["alice", "bob", "dave"] {
                beacon(&store, s);
            }
            let mut watch = Watch::new();
            for at in [now, now + 1900.0] {
                let memo = serde_json::json!({"v": 1, "seat": "dave", "project": raw_proj, "at": at, "free": 3});
                std::fs::write(store.fleet_global().join(".state/stopguard-slots-dave.json"), memo.to_string()).unwrap();
                watch.pass_once(&store, &settings, &plane, None, at);
            }
            let wakes: Vec<String> = room_rows(&store, room)
                .into_iter()
                .filter_map(|r| (r.get("from").and_then(Value::as_str) == Some("meetings")).then(|| r.get("text").and_then(Value::as_str).unwrap_or("").to_owned()))
                .collect();
            assert_eq!(wakes.len(), 2, "{raw_proj:?}: {wakes:?}");
            assert!(wakes[1].contains("of=\"dave\""), "memo project={raw_proj:?} must fall back to roster: {}", wakes[1]);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_coordinate_room_with_every_done_never_wakes() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-7-coordinate";
        write_rows(
            &store,
            room,
            n,
            &[
                (3600, "alice", coordinate_seed_text(e, "bob,carol")),
                (3590, "bob", ready_text("bob", e)),
                (3580, "carol", ready_text("carol", e)),
                (1800, "alice", chunk(e, "my part is done", "DONE")),
                (1200, "bob", chunk(e, "mine too", "DONE")),
                (600, "carol", chunk(e, "and mine", "DONE")),
            ],
        );
        for s in ["alice", "bob", "carol"] {
            beacon(&store, s);
        }
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let rows = room_rows(&store, room);
        let wakes: Vec<&Row> = rows.iter().filter(|r| r.get("from").and_then(Value::as_str) == Some("meetings")).collect();
        assert!(wakes.is_empty(), "a closed coordinate room wakes nobody: {rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_rest(store: &ChatStore, seat: &str, until: f64) {
        let dir = store.settings_root().join(".state").join("seat-rest");
        std::fs::create_dir_all(&dir).unwrap();
        let rec = serde_json::json!({"v": 1, "seat": seat, "by": "owner", "because": "resting", "at": 100, "until": until});
        std::fs::write(dir.join(format!("{seat}.json")), rec.to_string()).unwrap();
    }

    fn research_done(epoch: i64) -> String {
        chunk(epoch, "MELD OUTCOME: RESEARCH | BAR: landings scale | FALSIFIERS: whole tests in front | FINDINGS: old-lander=note | TIP: design | NEXT: continues in summit meld", "DONE")
    }

    // danger: reached-people: without this test, a meeting whose lead already posted an outcome and that waits only on
    // a resting seat invites an uninvolved outsider (meld-1797997029, 3:29 AM: orca-expert pulled in as the tenth).
    #[test]
    fn a_meeting_whose_lead_posted_an_outcome_and_waits_only_for_a_resting_seat_closes_by_itself_and_invites_nobody() {
        let (dir, store, settings, plane) = scratch();
        let (now, n, e) = (real_now(), real_now() as i64, real_now() as i64 - 3600);
        let room = "meld-12-resting-autoclose";
        write_rows(&store, room, n, &[
            (3600, "alice", seed_text(e, "bob,carol,dave")), (3590, "bob", ready_text("bob", e)),
            (3580, "carol", ready_text("carol", e)), (3570, "dave", ready_text("dave", e)),
            (1800, "alice", research_done(e)), (1700, "bob", research_done(e)), (1600, "carol", chunk(e, "nothing held", "YIELD")),
        ]);
        roster(&store, &[("alice", "fleet"), ("bob", "fleet"), ("carol", "fleet"), ("dave", "fleet"), ("orca", "fleet")]);
        for s in ["alice", "bob", "carol", "orca"] { beacon(&store, s); }
        write_rest(&store, "dave", now + 86_400.0);
        std::fs::write(store.chat_dir.join(format!("{room}.meldread.{}.json", crate::store::seat_key("dave"))), serde_json::json!({"room": room}).to_string()).unwrap();

        let wakes = two_stalls(&store, &settings, &plane, room, &[("orca", "fleet", 3)], now);
        assert_eq!(wakes.len(), 1, "one auto-close row, never a second wake or invite: {wakes:?}");
        assert!(wakes[0].contains("is=\"closed\"") && wakes[0].contains("dave") && wakes[0].contains("resting"), "{}", wakes[0]);
        assert!(!wakes[0].contains('@') && !wakes[0].contains("<ask") && !wakes[0].contains("orca"), "{}", wakes[0]);
        assert!(finished(room_rows(&store, room)));
        assert_eq!(meeting_ended(&store, &settings, "dave", room, Some(e), n), Some(true));
        assert!(owed_melds(&store, &settings, "dave", 600, n).0.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: stuck: without these guards, auto-close would prematurely kill meetings still waiting on an awake seat,
    // meetings whose lead never posted an outcome, or solo code-review MELD SUBMITs waiting for their first reviewer.
    #[test]
    fn resting_autoclose_guards_awake_no_outcome_desired_down_and_review_submit() {
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);

        // (1) Awake participant still owes -> normal wake, no auto-close.
        let (dir, store, settings, plane) = scratch();
        let room = "meld-13-awake";
        write_rows(&store, room, n, &[(3600, "alice", seed_text(e, "bob,dave")), (3590, "bob", ready_text("bob", e)), (3580, "dave", ready_text("dave", e)), (1800, "alice", research_done(e))]);
        for s in ["alice", "bob"] { beacon(&store, s); }
        write_rest(&store, "dave", now + 86_400.0);
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let (text, to) = the_wake(&store, room);
        assert_eq!(to, seats(&["bob"]));
        assert!(text.contains("Not woken: dave is resting.") && !text.contains("is=\"closed\"") && !finished(room_rows(&store, room)));
        let _ = std::fs::remove_dir_all(&dir);

        // (2) Lead posted NO outcome -> does not auto-close; stage 2 still rescues.
        let (dir, store, settings, plane) = scratch();
        let room = "meld-14-no-outcome";
        write_rows(&store, room, n, &[(3600, "alice", seed_text(e, "bob,dave")), (3590, "bob", ready_text("bob", e)), (3580, "dave", ready_text("dave", e)), (1800, "alice", chunk(e, "still looking", "YIELD")), (1200, "bob", chunk(e, "clear", "YIELD"))]);
        roster(&store, &[("alice", "fleet"), ("bob", "fleet"), ("dave", "fleet"), ("orca", "fleet")]);
        beacon(&store, "orca");
        write_rest(&store, "dave", now + 86_400.0);
        let wakes = two_stalls(&store, &settings, &plane, room, &[("orca", "fleet", 3)], now);
        assert_eq!(wakes.len(), 2, "{wakes:?}");
        assert!(wakes[1].contains("of=\"orca\"") && wakes.iter().all(|w| !w.contains("is=\"closed\"")) && !finished(room_rows(&store, room)));
        let _ = std::fs::remove_dir_all(&dir);

        // (3) desired_down seat with lead outcome -> auto-closes and invites nobody.
        let (dir, store, settings, plane) = scratch();
        let room = "meld-15-desired-down";
        write_rows(&store, room, n, &[(3600, "alice", seed_text(e, "dave")), (3590, "dave", ready_text("dave", e)), (1800, "alice", research_done(e))]);
        roster(&store, &[("alice", "fleet"), ("dave", "fleet"), ("orca", "fleet")]);
        for s in ["alice", "orca"] { beacon(&store, s); }
        let seats_dir = store.global_dir.join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        let reg = fleetd_seats::record::Register::new(seats_dir.clone(), seats_dir)
            .with_global_dir(store.global_dir.clone());
        let serde_json::Value::Object(mut rec) = serde_json::json!({"seat": "dave", "desired_down": {"at": "2026-12-23T00:00:00Z", "by": "owner", "reason": "down"}}) else { unreachable!() };
        fleetd_seats::record::put_map(&reg, "dave", &mut rec).unwrap();
        let wakes = two_stalls(&store, &settings, &plane, room, &[("orca", "fleet", 3)], now);
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(wakes[0].contains("is=\"closed\"") && !wakes[0].contains("orca"));
        let _ = std::fs::remove_dir_all(&dir);

        // (4) Solo author MELD SUBMIT on a code tip -> does not auto-close; stage 2 still rescues review.
        let (dir, store, settings, plane) = scratch();
        let tip = "0123456789abcdef0123456789abcdef01234567";
        let room = "meld-16-review-submit";
        let seed = format!("[MELD e:{e}] PROBLEM: review fix | convener=alice invited=dave | NORMS: style=pair stall=1m abandon=24h quote=off tip={tip}");
        let submit = chunk(e, &format!("MELD SUBMIT {tip} MELD OUTCOME: AGREED | BAR: main green | FALSIFIERS: unit tests | FINDINGS: none | TIP: {tip} | NEXT: dave reads {tip}"), "DONE");
        write_rows(&store, room, n, &[(3600, "alice", seed), (3590, "dave", ready_text("dave", e)), (1800, "alice", submit)]);
        roster(&store, &[("alice", "fleet"), ("dave", "fleet"), ("orca", "fleet")]);
        for s in ["alice", "orca"] { beacon(&store, s); }
        write_rest(&store, "dave", now + 86_400.0);
        let wakes = two_stalls(&store, &settings, &plane, room, &[("orca", "fleet", 3)], now);
        assert_eq!(wakes.len(), 2, "{wakes:?}");
        assert!(wakes[1].contains("of=\"orca\"") && wakes.iter().all(|w| !w.contains("is=\"closed\"")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: stuck: a silence read as consent over an open objection, a missing review countersign or a said hour
    // would end a meeting that still waits for its answer.
    #[test]
    fn a_meeting_its_convener_closed_ends_at_the_stall_when_nobody_objects() {
        let outcome = |e: i64, word: &str, tip: &str| {
            chunk(e, &format!("MELD OUTCOME: {word} | BAR: main green | FALSIFIERS: unit tests | FINDINGS: none | TIP: {tip} | NEXT: go on"), "DONE")
        };
        let tip = "0123456789abcdef0123456789abcdef01234567";
        // (case, the convener's words, bob's row after them or before them, NORMS extra, an hour said, closes)
        for (case, word, code, before, after, norms_tip, hour, closes) in [
            ("silent", "AGREED", "design", None, None, false, false, true),
            ("a late DONE", "AGREED", "design", None, Some(("fine", "DONE")), false, false, true),
            ("open hold", "AGREED", "design", Some(("not yet", "HOLD")), None, false, false, false),
            ("a later take", "AGREED", "design", None, Some(("another thing", "YIELD")), false, false, false),
            ("a party's split", "AGREED", "design", None, Some(("MELD OUTCOME: SPLIT | BAR: main green | FINDINGS: none | TIP: design | NEXT: talk", "DONE")), false, false, false),
            ("a refute", "AGREED", "design", None, Some(("REFUTE: the count is wrong", "DONE")), false, false, false),
            ("convener split", "SPLIT", "design", None, None, false, false, false),
            ("outcome on a commit", "AGREED", tip, None, None, false, false, false),
            ("review room", "AGREED", "design", None, None, true, false, false),
            ("said hour", "AGREED", "design", None, None, false, true, false),
        ] {
            let (dir, store, settings, plane) = scratch();
            let now = real_now();
            let (n, e) = (now as i64, now as i64 - 3600);
            let room = "meld-17-closed-talk";
            let mut seed = seed_text(e, "bob,carol");
            if norms_tip {
                seed = format!("{seed} tip={tip}");
            }
            let mut rows = vec![(3600, "alice", seed), (3590, "bob", ready_text("bob", e)), (3580, "carol", ready_text("carol", e))];
            rows.extend(before.map(|(w, m)| (2400, "bob", chunk(e, w, m))));
            rows.push((1800, "alice", outcome(e, word, code)));
            rows.extend(after.map(|(w, m)| (1200, "bob", chunk(e, w, m))));
            write_rows(&store, room, n, &rows);
            if hour {
                let text = std::fs::read_to_string(store.room_path(room)).unwrap();
                let mut lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
                lines.last_mut().unwrap()[UNTIL] = serde_json::json!([n - 600]);
                std::fs::write(store.room_path(room), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
            }
            for s in ["alice", "bob", "carol"] {
                beacon(&store, s);
            }
            std::fs::write(store.chat_dir.join(format!("{room}.meldread.{}.json", crate::store::seat_key("carol"))), serde_json::json!({"room": room}).to_string()).unwrap();
            Watch::new().pass_once(&store, &settings, &plane, None, now);
            let mine = |store: &ChatStore| -> Vec<String> {
                room_rows(store, room)
                    .iter()
                    .filter(|r| r.get("from").and_then(Value::as_str) == Some("meetings"))
                    .map(|r| r.get("text").and_then(Value::as_str).unwrap_or("").to_string())
                    .collect()
            };
            let said = mine(&store);
            assert_eq!(said.len(), 1, "{case}: {said:?}");
            assert_eq!(said[0].contains("is=\"closed\""), closes, "{case}: {}", said[0]);
            assert_eq!(said[0].contains("<ask"), !closes, "{case}: {}", said[0]);
            assert_eq!(finished(room_rows(&store, room)), closes, "{case}");
            if closes {
                assert!(!said[0].contains('@') && said[0].contains("closed by its convener alice, nobody objected"), "{}", said[0]);
                assert!(owed_melds(&store, &settings, "carol", 600, n).0.is_empty(), "{case}: carol still owes");
                // A late objection opens it again, and the next stall calls for it.
                let row = serde_json::json!({"ts": fleetd_infra::time::epoch_ts(n + 1), "from": "bob", "text": chunk(e, "one thing is wrong", "HOLD"), "meld_marker": "HOLD", "id": "late"});
                let mut log = std::fs::OpenOptions::new().append(true).open(store.room_path(room)).unwrap();
                std::io::Write::write_all(&mut log, format!("{row}\n").as_bytes()).unwrap();
                assert!(!finished(room_rows(&store, room)), "{case}: a HOLD opens the meeting again");
                Watch::new().pass_once(&store, &settings, &plane, None, now + 600.0);
                let said = mine(&store);
                assert!(said.len() == 2 && said[1].contains("<ask") && !said[1].contains("is=\"closed\""), "{case}: {said:?}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_quoted_stamp_in_a_plain_row_is_no_seed_of_the_room() {
        let (dir, store, settings, plane) = scratch();
        let now = real_now();
        let (n, e) = (now as i64, now as i64 - 3600);
        let room = "meld-17-quoted-stamp";
        let mut rows = vec![
            (3600, "alice", seed_text(e, "bob")),
            (3590, "bob", ready_text("bob", e)),
            (1800, "alice", chunk(e, "MELD OUTCOME: AGREED | BAR: main green | FALSIFIERS: unit tests | FINDINGS: none | TIP: design | NEXT: go on", "DONE")),
        ];
        // A plain row quoting another meeting's stamp: no marker of its own, so before the anchor fix it read as
        // epoch 200's row and became the seed the stall pass picked up.
        rows.push((3500, "bob", "@alice see [MELD e:200] in the other room, same shape".to_string()));
        write_rows(&store, room, n, &rows);
        for s in ["alice", "bob"] {
            beacon(&store, s);
        }
        std::fs::write(store.chat_dir.join(format!("{room}.meldread.{}.json", crate::store::seat_key("bob"))), serde_json::json!({"room": room}).to_string()).unwrap();
        Watch::new().pass_once(&store, &settings, &plane, None, now);
        let said: Vec<String> = room_rows(&store, room)
            .iter()
            .filter(|r| r.get("from").and_then(Value::as_str) == Some("meetings"))
            .map(|r| r.get("text").and_then(Value::as_str).unwrap_or("").to_string())
            .collect();
        // The stall pass stayed at e: it closed the meeting (one record row, nobody called) instead of chasing the
        // quoted stamp's epoch.
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("is=\"closed\"") && said[0].contains("closed by its convener alice, nobody objected"), "{said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
