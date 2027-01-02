//! It is the harness pass's other half, on the same worker every `seats.dot_look_s`, off the clock. A look reads the list
//! once, from the page's own function (fleetd-console, bound by the front through [`SeatsDuty::with_dots`]). It copies no
//! rule of that column: what the page leaves out (a standing choice, a waiter inside its grace) is no sign here, and what
//! the page puts in is one. A sign with a remedy gets it, what a start of that seat would write there, and the list is read
//! again. A sign still there after 2 tries is told ONCE; the same sign of the same seat is not
//! told again within a day, nor before it has been gone at a look.
//!
//! A sign a setting holds on purpose (the harness half's "not asked: ...") is told once with that reason, which names the
//! setting, and again only when the reason changes. Every other harness sign is left to the harness half, which asks and
//! pages by itself.
//!
//! Remedies: hooks and mcps, the start's own home writer ([`crate::seathooks::seat_hooks`]); rules, the
//! start's guide render; skills, the skills link sync over that one home; beacon and waiter, the beacon keeper (fleetd-chat
//! beaconpass `rearm_one`) asked for that one seat at once, with its own limits. A look at which the keeper only waits (the
//! seat is in a turn, or is arming itself) is no try. A face is the seat's own to invent: the seat is asked for it once,
//! with the command. Every other sign is a person's: two looks, then the page.
//!
//! A red sign is told for a seat in any live state; any other waits while a rest stands for the seat. A sign counts as gone
//! only at a look of a seat at work and not resting: the column says little of the others.
//! A sign that has not read once since this pass started is no sign of the agent and spends no try: the server reads slowly
//! just after a start. One still unread after [`FIRST_READ_S`] (900 s) is told in ONE line about the reader, never one per
//! agent.
//!
//! `seats.dot_remedies` off: nothing is written and nobody is paged; the page still shows every sign.

use crate::bodies::{keep_record, on, read_record, words, Emitted, Pass, Seams};
use crate::harnessver::MAX_ASKS;
use crate::seathooks::SeatHooks;
use crate::told::{CULTURE_SIGN, SILENT_SIGN};
use crate::SeatsDuty;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// The record this pass keeps under `<fleet global>/.state/`: each bad dot's tries, its last remedy and its page.
pub const RECORD: &str = "seat-dots.json";
/// The event every remedy and page is filed as.
pub const EVENT: &str = "seat.dot";
/// Seconds between two looks at the dots: two looks and the read between them fit in five minutes.
pub const LOOK_S: f64 = 120.0;
/// The act's switch.
pub const ENABLED_KEY: &str = "seats.dot_remedies";
pub const UNREAD_TELL_KEY: &str = "seats.dot_unread_tell";
/// Seconds a heard-from guest may run on out-of-step skills/rules before its keeper is paged.
const OUT_OF_STEP_S: f64 = 7200.0;
/// Seconds a sign may stay unread after a start before the reader is told of (900 s).
const FIRST_READ_S: f64 = 900.0;
/// Who hears of a dot, or a stale binary, that its remedy did not move.
pub const PAGE_SEAT_KEY: &str = "bones.seat_harness.page_seat";
/// Within this, the same sign of the same seat is not told twice.
const DAY_S: f64 = 86_400.0;
/// What stands before the reason in a reading a setting holds back (crate::harnessver).
const HELD: &str = "not asked: ";
/// How a seat with no face gets one.
const FACE_COMMAND: &str = "`fleet seat face '<glyph>'`";
/// The states of a live seat, gate 10's culture reading's and this pass's.
pub const LIVE_SEAT_STATES: [&str; 8] = ["Listening", "Working", "Paused", "Unattended", "Frozen", "Not listening", "Stuck", "Cut off"];
/// The states of a seat at work. Paused, Frozen and Cut off are a rest or a wall; every other state is a seat that does not run.
pub const AT_WORK: [&str; 5] = ["Listening", "Working", "Unattended", "Not listening", "Stuck"];

/// One seat as the Agents page draws it: its state, and each sign of its "Not all right" column as `{"color", "detail"}`,
/// red, yellow, or unknown for one that did not read. A key that is not here is all right.
#[derive(Clone, Debug)]
pub struct SeatDots {
    pub seat: String,
    pub state: String,
    pub dots: Map<String, Value>,
}

/// Every seat's dots, read now.
pub type DotsFn = Arc<dyn Fn() -> Result<Vec<SeatDots>, String> + Send + Sync>;
/// The beacon keeper asked for one seat, off its clock -> (whether that was a try, what it did and the command by hand).
/// fleetd-chat depends on this crate, so the front binds it ([`SeatsDuty::bind_keeper`]).
pub type KeeperFn = Arc<dyn Fn(&str) -> (bool, String) + Send + Sync>;

pub const PAGE_WORDS: &str = "sign(s) on the Agents page are still there after";

/// Whether `after` — the words after `[ACT] @<seat> ` — open this pass's stuck-sign page: the sign count leads,
/// then [`PAGE_WORDS`]. The close door finds its asks by this alone, so no other pass's or sender's row is touched.
pub fn stuck_page(after: &str) -> bool {
    after
        .trim_start()
        .split_once(' ')
        .is_some_and(|(count, rest)| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()) && rest.starts_with(PAGE_WORDS))
}
/// Why the ask with these words is over, or `None` while it stands: the row's text and its chat stamp.
pub type Over<'a> = dyn Fn(&str, &str) -> Option<String> + 'a;
/// Ack, in `to`'s DM, each open ask of this pass that `over` says is over, with its why.
pub type CloseAsks = Arc<dyn Fn(&str, &Over<'_>) -> Result<(), String> + Send + Sync>;

fn page_seat(global: &Path, s: &crate::bodies::Setting) -> Option<String> {
    crate::relaunchwatch::escalation_seat(global, s, &[PAGE_SEAT_KEY], crate::here!())
}

/// One [ACT] row to that seat, under `key`, which says it once: who was paged, or why nobody was.
pub(crate) fn page(global: &Path, seams: &Seams, said: &str, key: &str) -> Result<String, String> {
    let (Some(tell), Some(to)) = (&seams.tell, page_seat(global, &seams.setting)) else {
        return Err(format!("no page target ({PAGE_SEAT_KEY}, the keeper of {}, seats.integrator_seat, tasks.trunk_keeper.escalation_seat) or no delivery is bound", crate::here!()));
    };
    tell(&to, &format!("[ACT] @{to} {said}"), key).map_err(|e| format!("page to {to} not delivered ({e})"))?;
    Ok(to)
}

/// One [FYI] row to that seat, under `key`.
pub(crate) fn tell_recovered(global: &Path, seams: &Seams, said: &str, key: &str) -> Result<String, String> {
    let (Some(tell), Some(to)) = (&seams.tell, page_seat(global, &seams.setting)) else {
        return Err(format!("no page target ({PAGE_SEAT_KEY}, the keeper of {}, seats.integrator_seat, tasks.trunk_keeper.escalation_seat) or no delivery is bound", crate::here!()));
    };
    tell(&to, &format!("[FYI] @{to} {said}"), key).map_err(|e| format!("word to {to} not delivered ({e})"))?;
    Ok(to)
}

pub struct Watch {
    duty: Arc<SeatsDuty>,
    seams: Seams,
    why: Option<String>,
    /// When this pass first looked.
    started: Option<f64>,
    never_read: NeverRead,
}

/// Each seat looked at since the start, with the signs that have not read once: since when, and whether the line about the
/// reader has said them.
type NeverRead = BTreeMap<String, BTreeMap<String, Unread>>;

struct Unread {
    since: f64,
    why: String,
    told: bool,
}

/// One sign a look reads.
struct Bad {
    seat: String,
    dot: String,
    color: String,
    detail: String,
}

impl Bad {
    fn red(&self) -> bool { self.color == "red" }
    fn unreadable(&self) -> bool { self.color == "unknown" }
}

/// A told sign that is gone.
struct Recovered {
    key: String,
    seat: String,
    dot: String,
    paged: f64,
}

struct Paged {
    to: String,
    key: String,
    text: String,
}

fn signs(rows: &[SeatDots], unread_tell: bool) -> BTreeMap<String, Bad> {
    let mut out = BTreeMap::new();
    for row in rows {
        // A seat on another computer has no program here: of it only its silence and its skills out of step are told.
        let far = row.state == crate::state::ELSEWHERE;
        if !far && !LIVE_SEAT_STATES.contains(&row.state.as_str()) {
            continue;
        }
        for (dot, sign) in row.dots.iter().filter(|(dot, _)| !far || of_a_guest(dot)) {
            let text = |k: &str| sign.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("");
            let color = match text("color") { "red" => "red", "yellow" => "yellow", _ => "unknown" };
            if color == "unknown" && !unread_tell {
                continue;
            }
            out.insert(format!("{}/{dot}", row.seat), Bad { seat: row.seat.clone(), dot: dot.clone(), color: color.into(), detail: text("detail").to_owned() });
        }
    }
    out
}

/// The signs of a seat on another computer: nothing here mends them, and its keeper hears of them.
fn of_a_guest(dot: &str) -> bool { matches!(dot, SILENT_SIGN | CULTURE_SIGN) }

/// Whether this row is an active seat at work (not Unattended, resting/walled, or stopped).
fn active_row(row: &SeatDots) -> bool {
    AT_WORK.contains(&row.state.as_str()) && row.state != "Unattended"
}

/// When the pass last looked and how many seconds it was to wait for the next; None: it never has, or its record does
/// not read.
pub fn looked(global: &Path) -> Option<(f64, f64)> {
    let record = read_record(&global.join(".state").join(RECORD)).ok().flatten()?;
    Some((record.get("looked")?.as_f64()?, record.get("every")?.as_f64()?))
}

impl Watch {
    pub fn new(duty: Arc<SeatsDuty>, seams: Seams) -> Self {
        Self { duty, seams, why: None, started: None, never_read: NeverRead::new() }
    }

    fn look(&mut self, read: &DotsFn, now: f64) -> Result<Vec<Emitted>, String> {
        let s = self.seams.setting.clone();
        let (tries, look_s) = (MAX_ASKS, LOOK_S);
        let unread_tell = on(&s, UNREAD_TELL_KEY);
        let path = self.duty.fleet_global().join(".state").join(RECORD);
        let (mut book, mut asks, mut unread_told): (Map<String, Value>, Map<String, Value>, Map<String, Value>) = match read_record(&path).map_err(|e| format!("{RECORD} {e}"))? {
            None => (Map::new(), Map::new(), Map::new()),
            Some(doc) => (
                doc.get("dots").and_then(Value::as_object).cloned().ok_or_else(|| format!("{RECORD} is not a seat-dots record"))?,
                doc.get("asks").and_then(Value::as_object).cloned().unwrap_or_default(),
                doc.get("unread").and_then(Value::as_object).cloned().unwrap_or_default(),
            ),
        };
        let mut out = Vec::new();
        match self.duty.keep_face_names() {
            Ok(moved) => out.extend(moved.into_iter().map(|(seat, said)| (EVENT.to_owned(), format!("{seat}/face"), json!({"seat": seat, "dot": "face", "action": "remedy", "said": said})))),
            Err(why) => self.why = Some(format!("the faces' names were not checked: {why}")),
        }
        let rows = read()?;
        let mut bad = signs(&rows, unread_tell);
        let started = *self.started.get_or_insert(now);
        let first_read = FIRST_READ_S;
        if unread_tell && first_read > 0.0 {
            self.hold_back(&rows, &mut bad, now);
            self.tell_unread(&rows, started, first_read, now, &mut unread_told);
        }
        let readings = crate::harnessver::readings(self.duty.fleet_global());
        let held = |dot: &Bad| {
            (dot.dot == "harness").then(|| readings.get(&dot.seat).and_then(|r| r["why"].as_str()?.split_once(HELD)).map(|(_, why)| why.to_owned())).flatten()
        };
        // A sign that is gone ends its count. A told one is kept for a day, so that it is not told twice within it, and is
        // told once more as gone. Gone is said only of a seat at work and not resting.
        let mut recovered: Vec<Recovered> = Vec::new();
        for (key, e) in &mut book {
            if bad.contains_key(key) {
                if let Some(entry) = e.as_object_mut() { entry.remove("gone"); }
                continue;
            }
            let (Some(seat), Some(dot), Some(paged)) = (e["seat"].as_str(), e["dot"].as_str(), e["paged"].as_f64()) else { continue };
            if e["gone"].is_null() && self.looked_over(&rows, seat, dot, now) {
                recovered.push(Recovered { key: key.clone(), seat: seat.to_owned(), dot: dot.to_owned(), paged });
            }
        }
        let mut told_gone = true;
        // A guest's sign ends by what it does itself (it speaks, it fetches), and nobody needs a row for that.
        let new: Vec<&Recovered> = recovered.iter().filter(|dot| !of_a_guest(&dot.dot) && book[&dot.key]["cured"] != json!(true)).collect();
        if unread_tell && !new.is_empty() {
            match self.page_recovered(&new) {
                Ok(to) => for dot in &new {
                    out.push((EVENT.to_owned(), dot.key.clone(), json!({"seat": dot.seat, "dot": dot.dot, "action": "recovered", "color": "green", "to": to})));
                },
                Err(why) => {
                    self.why = Some(why);
                    told_gone = false;
                }
            }
        }
        if told_gone {
            for dot in &recovered {
                book[&dot.key]["gone"] = json!(now);
                book[&dot.key]["cured"] = json!(true);
            }
        }
        // The gone marks of this look, kept for the ask close below even where `retain` drops the entry.
        let gone: BTreeMap<String, f64> = book.iter().filter_map(|(key, e)| Some((key.clone(), e["gone"].as_f64()?))).collect();
        book.retain(|key, e| {
            bad.contains_key(key)
                || match e["paged"].as_f64() {
                    Some(paged) => e["gone"].is_null() || now - paged < DAY_S,
                    None => !self.looked_over(&rows, e["seat"].as_str().unwrap_or(""), e["dot"].as_str().unwrap_or(""), now),
                }
        });

        let mut acted = false;
        // The keeper is asked once a look for a seat, whether one of its two signs is out or both.
        let mut keeper: BTreeMap<String, (bool, String)> = BTreeMap::new();
        // Share one loaded GuideRender (settings, culture, constitution, pinned rules) across all `rules` remedies in this pass.
        let mut guide_render: Option<crate::duty::GuideRender> = None;
        for (key, dot) in &bad {
            if !dot.red() && self.at_rest(&dot.seat, now) {
                continue;
            }
            let entry = book.entry(key.clone()).or_insert_with(|| json!({"seat": dot.seat, "dot": dot.dot, "since": now, "tries": 0}));
            entry["color"] = json!(dot.color);
            entry["detail"] = json!(dot.detail);
            let tried = entry["tries"].as_u64().unwrap_or(0);
            // A front that restarts looks at once: two looks close together are one try.
            let fresh = entry["at"].as_f64().is_some_and(|at| now - at < look_s / 2.0);
            if !entry["paged"].is_null() || tried >= tries || fresh {
                continue;
            }
            let (counts, wrote, said) = if dot.unreadable() {
                (true, false, "the sign could not be read; looked again without writing".into())
            } else if matches!(dot.dot.as_str(), "beacon" | "waiter") {
                let (counts, said) = keeper.entry(dot.seat.clone()).or_insert_with(|| self.ask_keeper(&dot.seat)).clone();
                (counts, false, said)
            } else {
                let (wrote, said) = self.remedy(dot, tried == 0, &mut guide_render);
                (true, wrote, said)
            };
            acted |= wrote;
            let tried = tried + u64::from(counts);
            entry["tries"] = json!(tried);
            entry["at"] = json!(now);
            entry["said"] = json!(said);
            out.push((EVENT.to_owned(), key.clone(), json!({"seat": dot.seat, "dot": dot.dot, "action": if wrote { "remedy" } else { "look" },
                "color": dot.color, "detail": dot.detail, "try": tried, "said": said})));
        }
        if acted {
            match read() {
                Ok(rows) => {
                    bad = signs(&rows, unread_tell);
                    bad.retain(|_, dot| !self.never_read.get(&dot.seat).is_some_and(|unread| unread.contains_key(&dot.dot)));
                }
                Err(why) => self.why = Some(format!("the signs did not read after the remedies: {why}")),
            }
        }
        // What has had its tries: held signs by their reason, told once a reason; every other once.
        let mut stuck: Vec<&Bad> = Vec::new();
        let mut on_purpose: BTreeMap<String, Vec<&Bad>> = BTreeMap::new();
        for (key, dot) in &bad {
            let Some(e) = book.get(key).filter(|e| e["tries"].as_u64().unwrap_or(0) >= tries) else { continue };
            match held(dot) {
                Some(why) if e["held"] != json!(why) => on_purpose.entry(why).or_default().push(dot),
                Some(_) => {}
                None if e["paged"].is_null() && (dot.dot != "harness" || dot.unreadable()) => stuck.push(dot),
                None => {}
            }
        }
        let mut told: Vec<(&Bad, &str, Option<&String>, String)> = Vec::new();
        let (guests, stuck): (Vec<&Bad>, Vec<&Bad>) = stuck.into_iter().partition(|dot| of_a_guest(&dot.dot));
        // A member fetches new skills by itself: its keeper hears only of one heard from and out of step for this long.
        let behind_s = OUT_OF_STEP_S;
        let too_soon = |dot: &&Bad| dot.dot == CULTURE_SIGN && book[&format!("{}/{}", dot.seat, dot.dot)]["since"].as_f64().is_some_and(|at| now - at < behind_s);
        let guests: Vec<&Bad> = guests.into_iter().filter(|dot| !too_soon(dot)).collect();
        for dot in guests {
            match self.tell_keeper(dot, now) {
                Ok(to) => told.push((dot, "page", None, to)),
                Err(why) => self.why = Some(why),
            }
        }
        if !stuck.is_empty() {
            match self.page(&stuck, &book, tries) {
                Ok(paged) => {
                    told.extend(stuck.iter().map(|dot| (*dot, "page", None, paged.to.clone())));
                    asks.insert(paged.key, json!({"to": paged.to, "text": paged.text, "since": now,
                        "signs": stuck.iter().map(|dot| format!("{}/{}", dot.seat, dot.dot)).collect::<Vec<_>>()}));
                }
                Err(why) => self.why = Some(why),
            }
        }
        for (reason, dots) in &on_purpose {
            match self.tell_held(reason, dots, &book) {
                Ok(to) => told.extend(dots.iter().map(|dot| (*dot, "held", Some(reason), to.clone()))),
                Err(why) => self.why = Some(why),
            }
        }
        for (dot, action, reason, to) in told {
            let key = format!("{}/{}", dot.seat, dot.dot);
            book[&key]["paged"] = json!(now);
            if let Some(reason) = reason { book[&key]["held"] = json!(reason); }
            out.push((EVENT.to_owned(), key, json!({"seat": dot.seat, "dot": dot.dot, "action": action, "color": dot.color, "detail": dot.detail, "to": to})));
        }
        self.close_asks(&asks, &book, &gone);
        asks.retain(|_, a| now - a["since"].as_f64().unwrap_or(now) < DAY_S);
        keep_record(&path, &json!({"v": 1, "looked": now, "every": look_s, "dots": book, "asks": asks, "unread": unread_told})).map_err(|e| format!("{RECORD} not written ({e})"))?;
        Ok(out)
    }

    /// Take out of `bad` every sign that has not read once since the start: those of a seat's first look at work that did
    /// not read, until a look reads them.
    fn hold_back(&mut self, rows: &[SeatDots], bad: &mut BTreeMap<String, Bad>, now: f64) {
        self.never_read.retain(|seat, _| rows.iter().any(|r| r.seat == *seat));
        for row in rows.iter().filter(|r| active_row(r)) {
            let unread = |dot: &String| bad.get(&format!("{}/{dot}", row.seat)).filter(|b| b.unreadable());
            match self.never_read.get_mut(&row.seat) {
                Some(never) => never.retain(|dot, u| match unread(dot) {
                    Some(b) => {
                        u.why.clone_from(&b.detail);
                        true
                    }
                    None => false,
                }),
                None => {
                    let first = row.dots.keys().filter_map(|dot| Some((dot.clone(), Unread { since: now, why: unread(dot)?.detail.clone(), told: false }))).collect();
                    self.never_read.insert(row.seat.clone(), first);
                }
            }
        }
        bad.retain(|_, dot| !self.never_read.get(&dot.seat).is_some_and(|unread| unread.contains_key(&dot.dot)));
    }

    /// ONE row about the reader for every sign it has not read once in `first_read` seconds.
    fn tell_unread(&mut self, rows: &[SeatDots], started: f64, first_read: f64, now: f64, told: &mut Map<String, Value>) {
        let still_unread = |seat: &str, dot: &str| self.never_read.get(seat).is_some_and(|never| never.contains_key(dot));
        told.retain(|key, at| match key.split_once('/') {
            Some((seat, dot)) => still_unread(seat, dot) && at.as_f64().is_some_and(|t| now - t < DAY_S),
            None => false,
        });
        let mut reasons: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut due: Vec<(String, String)> = Vec::new();
        for (seat, never) in &self.never_read {
            if !rows.iter().any(|r| r.seat == *seat && active_row(r)) || self.at_rest(seat, now) {
                continue;
            }
            for (dot, unread) in never.iter().filter(|(_, u)| !u.told && now - u.since >= first_read) {
                if told.contains_key(&format!("{seat}/{dot}")) {
                    continue;
                }
                reasons.entry(unread.why.clone()).or_default().insert(dot.clone());
                due.push((seat.clone(), dot.clone()));
            }
        }
        if due.is_empty() {
            return;
        }
        let agents: BTreeSet<&String> = due.iter().map(|(seat, _)| seat).collect();
        let why: Vec<String> = reasons.iter().map(|(why, dots)| format!("{}: {why}", dots.iter().cloned().collect::<Vec<_>>().join(", "))).collect();
        let body = format!("{} sign(s) of {} agent(s) on the Agents page have not been read once in {} minutes, so nothing is known of them. What did not read: {}",
                           due.len(), agents.len(), (first_read / 60.0).round(), why.join(" | "));
        match page(self.duty.fleet_global(), &self.seams, &body, &format!("bones/seat-dots/unread/{}/{}", started as i64, now as i64)) {
            Ok(_) => {
                for (seat, dot) in due {
                    if let Some(unread) = self.never_read.get_mut(&seat).and_then(|never| never.get_mut(&dot)) {
                        unread.told = true;
                    }
                    told.insert(format!("{seat}/{dot}"), json!(now));
                }
            }
            Err(why) => self.why = Some(why),
        }
    }

    /// Whether this look would have seen that sign of that seat: the seat was at work, not resting, and had none of it.
    fn looked_over(&self, rows: &[SeatDots], seat: &str, dot: &str, now: f64) -> bool {
        rows.iter().any(|r| r.seat == seat && (active_row(r) || (of_a_guest(dot) && r.state == crate::state::ELSEWHERE)) && !r.dots.contains_key(dot))
            && !self.at_rest(seat, now)
    }

    /// A guest's sign goes to the keeper of members ([`crate::told::members_holder`]), else whoever let it in, else its
    /// project's lead. Never the page seat first.
    fn tell_keeper(&self, dot: &Bad, now: f64) -> Result<String, String> {
        let global = self.duty.fleet_global();
        let tell = self.seams.tell.as_ref().ok_or("no delivery is bound, so no keeper heard of its guest")?;
        let register = self.duty.seat_register();
        let record = register.get_map(&dot.seat).map_err(|e| format!("{}'s record did not read: {e}", dot.seat))?.unwrap_or_default();
        let other = |name: &String| !name.eq_ignore_ascii_case(&dot.seat);
        let setting = |key: &str| Some((self.seams.setting)(key)).filter(|v| !v.is_null());
        let to = [crate::told::members_holder(global, now), crate::told::added_by(global, &dot.seat)].into_iter().flatten()
            .filter(|by| register.get_map(by).ok().flatten().is_some())
            .filter_map(|by| crate::lead::reached(global, self.duty.chat_dir(), &by, now))
            .find(other)
            .or_else(|| self.duty.lead_candidates(&record, &setting).into_iter().find(other))
            .or_else(|| page_seat(global, &self.seams.setting))
            .ok_or_else(|| format!("{} has a sign and no keeper: nobody who let it in, no lead", dot.seat))?;
        let seat = &dot.seat;
        let (what, then) = if dot.dot == CULTURE_SIGN {
            ("works by other skills than today's", "look what `fleet seat-sync` answers there")
        } else {
            ("is not heard from", "look whether its computer and its session are up")
        };
        let body = format!("[ACT] @{to} the guest {seat} {what}: {}. Please {then} (`fleet seat check {seat}`); this ends by itself.", dot.detail);
        tell(&to, &body, &format!("bones/seat-dots/{}/{seat}", dot.dot)).map_err(|e| format!("{to} not reached about {seat} ({e})"))?;
        Ok(to)
    }

    /// Whether a rest stands for this seat, or its rest record does not read: either way it is left alone.
    fn at_rest(&self, seat: &str, now: f64) -> bool {
        match crate::wake::read::rest_record(self.duty.fleet_global(), seat) {
            crate::wake::Reader::Absent => false,
            crate::wake::Reader::Read(rest) => !crate::wake::rest::over(&rest, now),
            crate::wake::Reader::Unknown(_) => true,
        }
    }

    /// One dot's remedy, and what it said. False: nothing here can write it, so the look only reads it again.
    /// `first`: this dot's first try.
    fn remedy(&self, bad: &Bad, first: bool, guide_render: &mut Option<crate::duty::GuideRender>) -> (bool, String) {
        let (seat, dot) = (bad.seat.as_str(), bad.dot.as_str());
        match dot {
            "rules" if bad.detail.contains(crate::guide::CUT_GUIDE_WORDS) => {
                return (false, "its guide is over what its program reads: written again it is the same file, so the culture's guide text has to be denser".into())
            }
            "rules" if bad.detail.contains(crate::guide::NEXT_START_WORDS) => return (false, "its file is already written: the agent reads it at its next start".into()),
            "hooks" | "mcps" | "rules" | "skills" => {}
            SILENT_SIGN => return (false, "it ends by itself when the agent speaks".into()),
            CULTURE_SIGN => return (false, "the guest fetches today's bundle itself (its call \"culture\")".into()),
            "harness" => return (false, "the seat-harness half of this pass asks a seat to relaunch, and pages one it cannot move".into()),
            "face" => return (false, if first { self.ask_face(seat) } else { format!("the seat claims its own: {FACE_COMMAND}") }),
            _ => return (false, "no command of fleet's mends this dot".into()),
        }
        match self.duty.seat_register().get_map(seat) {
            Ok(Some(record)) => (true, self.mend(seat, dot, &record, guide_render).unwrap_or_else(|why| format!("the remedy failed: {why}"))),
            Ok(None) => (false, "it has no record".into()),
            Err(e) => (false, format!("its record did not read: {e}")),
        }
    }

    /// The beacon keeper asked for this one seat: the remedy of its beacon and its waiter.
    fn ask_keeper(&self, seat: &str) -> (bool, String) {
        match self.duty.keeper() {
            Some(keeper) => keeper(seat),
            None => {
                let record = self.duty.seat_register().get_map(seat).ok().flatten();
                let arm = crate::wake::waiters::seat_arm(self.duty.fleet_global(), record.as_ref(), seat);
                let said = if arm.by_hook { "fleet chat read".to_owned() } else { format!("arm your inbox beacon now: {}", arm.call) };
                (true, format!("no beacon keeper is bound; by hand: fleet seat type {seat} --text '{said}'"))
            }
        }
    }

    /// Ask a seat with no face for one. Its start brief asks too, but a seat that passes over that line is asked
    /// nothing more until its next start. Fleet names no face: the seat invents it. A seat whose key wears one is not
    /// asked, whatever the dot says.
    fn ask_face(&self, seat: &str) -> String {
        match self.duty.face_worn(seat) {
            Ok(None) => {}
            Ok(Some(face)) => return format!("its key wears {face}, so it was asked nothing: the page does not show it"),
            Err(why) => return format!("whether it wears a face is not known, so it was asked nothing: {why}"),
        }
        let Some(tell) = &self.seams.tell else { return format!("no delivery is bound; the seat claims its own: {FACE_COMMAND}") };
        let body = format!("[ACT] @{seat} you wear no face yet. Invent one kaomoji of your own and claim it, once: {FACE_COMMAND}");
        match tell(seat, &body, &format!("bones/seat-dots/face/{seat}")) {
            Ok(()) => format!("the seat was asked to claim its own: {FACE_COMMAND}"),
            Err(e) => format!("the seat was not reached ({e}); it claims its own: {FACE_COMMAND}"),
        }
    }

    /// Write one dot's file again as a start of this seat writes it.
    fn mend(&self, seat: &str, dot: &str, record: &Map<String, Value>, guide_render: &mut Option<crate::duty::GuideRender>) -> Result<String, String> {
        let global = self.duty.fleet_global();
        match dot {
            "rules" => Ok(match crate::duty::render_guide_with(&self.duty, guide_render, seat, record, true)? {
                Some(path) => format!("its guide was rendered again into {}", path.display()),
                None => "its program gets no guide from fleet".into(),
            }),
            "skills" => self.skills(global, seat, record),
            _ => {
                let settings = crate::duty::hook_settings(global);
                let fleet_home = global.parent().unwrap_or(global);
                match crate::seathooks::seat_hooks(seat, record, &global.join("seats"), fleet_home, &settings, true)? {
                    SeatHooks::Hookless => Err("its program has no hook file that fleet writes".into()),
                    SeatHooks::Unnamed => Err("its record names no folder for its hook file".into()),
                    SeatHooks::Stale => Ok("its hook file was written again, as a start writes it".into()),
                    SeatHooks::Current => Ok("its hook file is already what a start writes".into()),
                }
            }
        }
    }

    /// The skills link of this seat's own home, as the release's flip puts every home's right: a missing link is made, one of
    /// fleet's own or a broken one is pointed at the hub, and one of the user's is left.
    fn skills(&self, global: &Path, seat: &str, record: &Map<String, Value>) -> Result<String, String> {
        let hub = crate::duty::skills_hub_dir(global).ok_or("this estate has no skills hub")?;
        let fleet_home = global.parent().unwrap_or(global);
        let field = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
        let (mut homes, mut vendor) = (Vec::new(), Vec::new());
        if field("harness").as_deref() == Some(crate::recipe::VENDOR_CLI) {
            let cli = field("cli").or_else(|| crate::recipe::program_row(record).and_then(|f| f.cli).map(str::to_owned)).unwrap_or_default();
            vendor = words(&self.seams.setting, crate::home::VENDOR_SKILLS_KEY);
            vendor.retain(|w| w.split_once('=').is_some_and(|(name, _)| name.trim() == cli));
        } else {
            homes.push((seat.to_owned(), field("config_home").ok_or("its record names no config home")?.into()));
        }
        let lines = crate::home::sync_skills_homes(&homes, &BTreeMap::new(), &vendor, fleet_home.parent().unwrap_or(fleet_home), &hub, fleet_home, true)
            .map_err(|e| e.to_string())?;
        Ok(if lines.is_empty() { "its skills link is already fleet's".into() } else { lines.iter().map(|l| l.trim()).collect::<Vec<_>>().join("; ") })
    }

    /// ONE row for every dot this look gave up on, so a break that takes a dot off every seat is one page.
    fn page(&self, stuck: &[&Bad], book: &Map<String, Value>, tries: u64) -> Result<Paged, String> {
        let entry = |dot: &Bad| &book[&format!("{}/{}", dot.seat, dot.dot)];
        let lines: Vec<String> = stuck.iter().map(|dot| {
            format!("{} {} is {}: {} (tried: {})", dot.seat, dot.dot, dot.color, dot.detail, entry(dot)["said"].as_str().unwrap_or("nothing"))
        }).collect();
        let body = format!("{} sign(s) on the Agents page are still there after {tries} tries, and are not tried again until they have been gone: {}",
                           stuck.len(), lines.join(" | "));
        let first = stuck[0];
        let key = format!("bones/seat-dots/stuck/{}/{}/{}/{}", first.seat, first.dot, entry(first)["since"].as_f64().unwrap_or(0.0) as i64, stuck.len());
        let to = page(self.duty.fleet_global(), &self.seams, &body, &key).map_err(|why| format!("{} seat dot(s) stay bad, and {why}", stuck.len()))?;
        Ok(Paged { text: format!("[ACT] @{to} {body}"), to, key })
    }

    fn close_asks(&mut self, asks: &Map<String, Value>, book: &Map<String, Value>, gone: &BTreeMap<String, f64>) {
        let Some(close) = self.duty.ask_close().cloned() else { return };
        let mut tos: BTreeSet<String> = asks.values().filter_map(|a| a["to"].as_str().map(str::to_owned)).collect();
        if let Some(to) = page_seat(self.duty.fleet_global(), &self.seams.setting) {
            tos.insert(to);
        }
        let mut failed = Vec::new();
        for to in tos {
            let over = |text: &str, _stamp: &str| ask_over(asks, book, gone, text);
            if let Err(why) = close(&to, &over) {
                failed.push(format!("{to}: {why}"));
            }
        }
        if !failed.is_empty() {
            self.why = Some(format!("a sign ask that is over did not close ({})", failed.join("; ")));
        }
    }
    /// ONE row for the signs a setting holds back for one reason.
    fn tell_held(&self, reason: &str, dots: &[&Bad], book: &Map<String, Value>) -> Result<String, String> {
        let lines: Vec<String> = dots.iter().map(|dot| format!("{} {}", dot.seat, dot.dot)).collect();
        let body = format!("{} sign(s) on the Agents page are held on purpose, not asked: {reason}: {}. Said again only when the reason changes.",
                           dots.len(), lines.join(", "));
        let since = book[&format!("{}/{}", dots[0].seat, dots[0].dot)]["since"].as_f64().unwrap_or(0.0) as i64;
        tell_recovered(self.duty.fleet_global(), &self.seams, &body, &format!("bones/seat-dots/held/{}/{}/{since}/{reason}", dots[0].seat, dots[0].dot))
    }
    /// ONE row for every previously-paged dot that returned to green on this look.
    fn page_recovered(&self, recovered: &[&Recovered]) -> Result<String, String> {
        let lines: Vec<String> = recovered.iter().map(|dot| {
            format!("{} {} is good again", dot.seat, dot.dot)
        }).collect();
        let body = format!("{} sign(s) on the Agents page are good again: {}", recovered.len(), lines.join(" | "));
        let first = recovered[0];
        let key = format!("bones/seat-dots/green/{}/{}/{}/{}", first.seat, first.dot, first.paged as i64, recovered.len());
        tell_recovered(self.duty.fleet_global(), &self.seams, &body, &key).map_err(|why| format!("{} seat dot(s) returned to green, and {why}", recovered.len()))
    }
}

fn ask_over(asks: &Map<String, Value>, book: &Map<String, Value>, gone: &BTreeMap<String, f64>, text: &str) -> Option<String> {
    let recorded = asks
        .values()
        .find(|a| a["text"].as_str() == Some(text))
        .and_then(|a| a["signs"].as_array())
        .map(|list| list.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>())
        .filter(|signs| !signs.is_empty());
    let signs = match recorded {
        Some(signs) => signs,
        None => named_in(text).into_iter().filter(|key| book.contains_key(key)).collect(),
    };
    if signs.is_empty() {
        return None;
    }
    let mut said = Vec::with_capacity(signs.len());
    for key in &signs {
        said.push(format!("{key} since {}", fleetd_infra::time::clock_hm(*gone.get(key)?)));
    }
    Some(format!("bones: every sign this ask names is gone ({})", said.join(", ")))
}

/// The `seat/dot` keys an ask's own lines name: each ` | ` part leads with `<seat> <dot> is <color>:`, the rest of
/// its words being the sign's detail and what was tried.
fn named_in(text: &str) -> Vec<String> {
    let Some((_, lines)) = text.split_once("until they have been gone: ") else { return Vec::new() };
    lines
        .split(" | ")
        .filter_map(|line| {
            let mut words = line.split(" is ").next().unwrap_or("").split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some(seat), Some(dot), None) => Some(format!("{seat}/{dot}")),
                _ => None,
            }
        })
        .collect()
}

impl Pass for Watch {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        self.why = None;
        let Some(read) = self.duty.dots_reader().filter(|_| on(&self.seams.setting, ENABLED_KEY)) else { return Vec::new() };
        self.look(&read, now).unwrap_or_else(|why| {
            self.why = Some(why);
            Vec::new()
        })
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}
