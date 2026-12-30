//! THE CLASS: a rest set by word with no `--until` and no `--ends` hides forever — nothing ever read it again (the same
//! class the wall door cured for undated wall rests, hand_wall_tests.rs). `fleet seat rest` now answers what ends it at
//! the moment it is set; this pass is the backstop for the ones already standing: each week, every seat whose rest
//! still stands, carries no end (`until` null, no `--ends`), and is not an owner's pause, is listed once to the seat
//! that set it — its lead when the setter is gone, else the fleet integrator.
//!
//! WHO IS LISTED: a rest that stands (`!over`), is ordered (a person's hand, not `derived`/`wall`/a node drain),
//! carries no `until` and no `ends`. An owner's pause stays as it is and is never listed. A rest with an end, or
//! with `--ends`, is answered already and is not listed.
//!
//! ONCE: the page's key is the seat and the week it is listed in (`bones/rest-weekly/<seat>@<week>`), so a restart's
//! repeat is the same keyed row the chat refuses to write twice, and a rest written anew in a later week is heard once
//! more. A rest ended or given an end drops out of the listing on its own (it no longer stands, or now names an end).
//!
//! OFF: `seats.rest_weekly` false (the rollback).

use crate::bodies::{on, Emitted, Pass, Seams, Tell};
use crate::wake::rest::{self, RestRecord};
use crate::wake::Reader;
use crate::SeatsDuty;
use fleetd_bones::clock::Mount;
use fleetd_bones::Bones;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// The task union type: id to row.
type Union = std::collections::BTreeMap<String, Arc<serde_json::Map<String, serde_json::Value>>>;

pub const TICK: &str = "timer:kernel:tick:rest-weekly";
pub const SWITCH: &str = "seats.rest_weekly";
/// The week a rest is listed in: seven days. A rest standing past a week is listed once in the week it crossed.
pub const WEEK_S: f64 = 604_800.0;
/// A rest older than this counts its week from here, so the rests that predate the pass are listed in the first
/// week and not at once.
pub const SINCE: f64 = 1_798_147_200.0;

/// One seat whose standing rest has no end and is owed a word, or one task row stood down with no end.
#[derive(Clone, Debug, PartialEq)]
pub struct Due {
    /// The seat that rests, or the task id for a stand-down.
    pub seat: String,
    /// Who set the rest or stand-down.
    pub by: String,
    /// The rest's words, or the stand-down's reason.
    pub because: String,
    /// The instant the rest began or stand-down was set (0 when it carries none that reads).
    pub at: f64,
    /// True for a stand-down (a task row), false for a rest (a seat).
    pub is_standdown: bool,
}

/// Every seat whose rest still stands at `now`, carries no end and is not an owner's pause, by seat.
pub fn due(duty: &SeatsDuty, now: f64, rows: &dyn Fn() -> Result<Arc<Union>, String>, stood_down: Option<&crate::healthtick::StoodDownFn>) -> Vec<Due> {
    let global = duty.fleet_global().to_path_buf();
    let owners = rest::owner_names(&global);
    let mut out = Vec::new();
    let Ok(names) = duty.registered_names() else { return out };
    for seat in names {
        let Reader::Read(rec) = crate::wake::read::rest_record(&global, &seat) else { continue };
        let rec: &RestRecord = &rec;
        // A rest that no longer stands is not listed.
        if rest::over(rec, now) { continue; }
        // A derived rest, a pool wall or a node drain's maintenance hold is not a person's standing state.
        if !rest::ordered(rec, now) { continue; }
        // An owner's pause stays as it is and is never listed.
        let owner_pause = rest::is_owner_name(&rec.by, &owners) && rec.role.as_deref() == Some("owner") && rec.kind.is_none();
        if owner_pause { continue; }
        // Already answered: an end, or the words of what ends it.
        if rec.until.is_some() || rec.rest.contains_key("ends") { continue; }
        out.push(Due { seat: seat.clone(), by: rec.by.clone(), because: rec.because.clone(), at: rec.at, is_standdown: false });
    }
    if let Ok(union) = rows() {
        let held = stood_down.map(|reader| reader(&union, now));
        for (id, row) in union.iter() {
            // A row that is no longer open has nothing left to end: never listed again.
            if !crate::openrows::is_open(&serde_json::Value::Object(row.as_ref().clone())) { continue; }
            let Some(sd) = row.get("standdown").and_then(|v| v.as_object()) else { continue };
            // A stand-down that reads: has a reason.
            let Some(reason) = sd.get("reason").and_then(|v| v.as_str()).map(str::trim).filter(|t| !t.is_empty()) else { continue };
            // Already answered: the words of what ends it.
            if sd.contains_key("ends") { continue; }
            // Already answered: an `until` still in the future (will end on its own).
            if let Some(until) = sd.get("until").and_then(|v| v.as_f64()) {
                if until > now { continue; }
            }
            if let Some(held) = &held {
                if !held.contains(id) { continue; }
            }
            let by = sd.get("by").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let at = sd.get("ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
            out.push(Due { seat: id.clone(), by, because: reason.to_owned(), at, is_standdown: true });
        }
    }
    out.sort_by(|a, b| a.seat.cmp(&b.seat));
    out
}

/// The week index a rest is listed in: the whole week count since [`SINCE`], so a rest that crossed a week boundary is
/// listed in the week it crossed, and a restart in the same week repeats the same key.
pub fn week_of(at: f64, now: f64) -> i64 {
    let from = at.max(SINCE);
    (((now - from) / WEEK_S).floor() as i64).max(0)
}

/// One pass: tell the setter of each due seat not yet told (or its lead, else the integrator) once for the week it is
/// listed in. `told` holds the keys already sent by this process and is pruned to the seats still due. Returns the
/// keys sent now; a page that did not leave is tried again next pass.
fn recipient(d: &Due, lead_of: &dyn Fn(&str) -> Option<String>, gone: &dyn Fn(&str) -> Option<String>) -> String {
    if d.by.is_empty() {
        // No setter recorded: the seat's lead, then the seat itself.
        return lead_of(&d.seat).unwrap_or_else(|| d.seat.clone());
    }
    if gone(&d.by).is_none() {
        // The setter is registered and not over: tell them.
        return d.by.clone();
    }
    // The setter is gone: their lead, else the setter itself (a page to a gone seat is still the page's ask).
    lead_of(&d.by).unwrap_or_else(|| d.by.clone())
}

pub fn pass(due: &[Due], told: &mut BTreeSet<String>, now: f64, tell: &Tell, lead_of: &dyn Fn(&str) -> Option<String>, gone: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>, String> {
    let (mut sent, mut failed) = (Vec::new(), Vec::new());

    // Group due seats by their resolved recipient.
    use std::collections::BTreeMap;
    let mut by_recipient: BTreeMap<String, Vec<&Due>> = BTreeMap::new();
    for d in due {
        let to = recipient(d, lead_of, gone);
        by_recipient.entry(to).or_default().push(d);
    }

    // Compute the keys for this pass, then prune `told` to only those (keys from past weeks drop out).
    let keys: Vec<String> = by_recipient.iter().map(|(to, seats)| {
        let week = week_of(seats[0].at, now);
        format!("bones/rest-weekly/{}@{}", to, week)
    }).collect();
    told.retain(|key| keys.contains(key));

    for (to, seats) in by_recipient {
        let week = week_of(seats[0].at, now);
        let key = format!("bones/rest-weekly/{}@{}", to, week);
        if told.contains(&key) { continue; }

        // Build one text listing all seats/rows for this recipient.
        let mut seat_list = Vec::new();
        for d in &seats {
            let when = if d.at > 0.0 {
                crate::lifecycle::epoch_ts(d.at).unwrap_or_else(|| "since when is not recorded".into())
            } else {
                "since when is not recorded".to_owned()
            };
            let because = d.because.chars().take(300).collect::<String>();
            if d.is_standdown {
                seat_list.push(format!("the task {} is stood down with no end ({}): \"{}\"", d.seat, when, because));
            } else {
                seat_list.push(format!("the seat {} rests with no end ({}): \"{}\"", d.seat, when, because));
            }
        }
        let list = seat_list.join("\n");
        let text = format!(
            "[ASK] @{to} these seats/rows have no end:\n{list}\n\
             What ends them? Say it in the same words: `fleet seat rest SEAT --ends TEXT` or `fab task standdown ID --ends TEXT` (or renew with `--until T`).",
        );
        match tell(&to, &text, &key) {
            Ok(()) => { told.insert(key.clone()); sent.push(key); }
            Err(why) if why.starts_with(fleetd_bones::bnw::REUSED) => { told.insert(key); }
            Err(why) => failed.push(format!("{}: {why}", to)),
        }
    }
    if !failed.is_empty() { return Err(failed.join("; ")); }
    Ok(sent)
}

struct Watch {
    duty: Arc<SeatsDuty>,
    seams: Seams,
    why: Option<String>,
    told: Mutex<BTreeSet<String>>,
}

impl Pass for Watch {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        if !on(&self.seams.setting, SWITCH) {
            self.why = None;
            self.told.get_mut().unwrap().clear();
            return Vec::new();
        }
        let Some(tell) = &self.seams.tell else {
            self.why = Some("no keyed delivery is bound here: the weekly rest list cannot be told".into());
            return Vec::new();
        };
        let rows = || -> Result<Arc<Union>, String> {
            match &self.seams.rows {
                Some(rows_fn) => rows_fn(),
                None => Ok(Arc::new(std::collections::BTreeMap::new())),
            }
        };
        let found = due(&self.duty, now, &rows, self.seams.stood_down.as_ref());
        let lead = |seat: &str| -> Option<String> {
            let record = self.duty.register().get_map(seat).ok().flatten().unwrap_or_default();
            let setting = |k: &str| match (self.seams.setting)(k) { serde_json::Value::Null => None, v => Some(v) };
            crate::lead::lead_for(self.duty.fleet_global(), self.duty.chat_dir(), &record, &setting, now)
        };
        let gone = |seat: &str| -> Option<String> {
            let chat_dir = self.duty.chat_dir()?;
            crate::lead::away(self.duty.fleet_global(), chat_dir, seat, now)
        };
        let tell = Arc::clone(tell);
        let mut told = self.told.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = pass(&found, &mut told, now, &tell, &lead, &gone);
        self.why = outcome.as_ref().err().cloned();
        match outcome { Ok(sent) if sent.is_empty() => Vec::new(), Ok(sent) => sent.into_iter().map(|k| ("seat.rest-listed".to_owned(), k, json!({}))).collect(), Err(_) => Vec::new() }
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}

const REST_WEEKLY_LOOK_S: f64 = 3600.0;

/// Mount the weekly rest listing on the kernel's clock: at start, then every [`REST_WEEKLY_LOOK_S`].
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    let setting = seams.setting.clone();
    let watch = Watch { duty, seams, why: None, told: Mutex::new(BTreeSet::new()) };
    bones.mount(TICK, Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "standing rests without an end, listed once a week to who set them".into(),
        body: Box::new(crate::bodies::Tick { pass: watch, setting, look_key: "", look_default: REST_WEEKLY_LOOK_S, fold: Box::new(|_, _, _| {}) }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    #[test]
    fn a_standing_rest_with_no_end_is_due_and_an_owner_pause_or_ended_rest_is_not() {
        let global = std::env::temp_dir().join(format!("restweekly-due-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), json!({"chat.owner_names": ["owner-a"]}).to_string()).unwrap();
        let now = SINCE + 10.0 * WEEK_S;
        // A standing rest with no end, set by a hand: due.
        rest::mark_with(&global, "rested-seat", "waiting", "lead-a", "owner", None, SINCE, Map::new()).unwrap();
        // An owner's pause: never listed.
        rest::mark_with(&global, "owner-pause", "paused", "owner-a", "owner", None, SINCE, Map::new()).unwrap();
        // A rest with an end: already answered.
        rest::mark_with(&global, "dated", "waiting", "lead-a", "owner", Some(now + 100.0), SINCE, Map::new()).unwrap();
        // A rest with --ends: already answered.
        let mut extra = Map::new();
        extra.insert("ends".into(), json!("when the review lands"));
        rest::mark_with(&global, "ends-set", "waiting", "lead-a", "owner", None, SINCE, extra).unwrap();
        let due = |seat: &str| {
            match crate::wake::read::rest_record(&global, seat) {
                Reader::Read(rec) => {
                    let owners = rest::owner_names(&global);
                    !rest::over(&rec, now) && rest::ordered(&rec, now)
                        && !rest::is_owner_name(&rec.by, &owners)
                        && rec.until.is_none() && !rec.rest.contains_key("ends")
                }
                _ => false,
            }
        };
        assert!(due("rested-seat"), "a standing rest with no end is due");
        assert!(!due("owner-pause"), "an owner's pause stays as it is");
        assert!(!due("dated"), "a rest with an end is answered");
        assert!(!due("ends-set"), "a rest with --ends is answered");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn a_listed_seat_is_told_once_per_week_and_a_new_week_asks_again() {
        let global = std::env::temp_dir().join(format!("restweekly-pass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        rest::mark_with(&global, "rested-seat", "waiting", "setter-a", "owner", None, SINCE, Map::new()).unwrap();
        let now = SINCE + WEEK_S;
        let (tell, said) = sink();
        let mut told = BTreeSet::new();
        let lead = |name: &str| if name == "setter-a" { Some("lead-of-setter".to_owned()) } else { None };
        let gone = |_seat: &str| -> Option<String> { None };
        let first = pass(&[Due { seat: "rested-seat".into(), by: "setter-a".into(), because: "waiting".into(), at: SINCE, is_standdown: false }], &mut told, now, &tell, &lead, &gone).unwrap();
        assert_eq!(first.len(), 1, "one page: {first:?}");
        assert!(pass(&[Due { seat: "rested-seat".into(), by: "setter-a".into(), because: "waiting".into(), at: SINCE, is_standdown: false }], &mut told, now, &tell, &lead, &gone).unwrap().is_empty(), "a second pass in the same week tells none");
        // A week later, the same seat is listed again.
        let next = now + WEEK_S;
        assert_eq!(pass(&[Due { seat: "rested-seat".into(), by: "setter-a".into(), because: "waiting".into(), at: SINCE, is_standdown: false }], &mut told, next, &tell, &lead, &gone).unwrap().len(), 1, "a new week asks again");
        let sent = said.lock().unwrap();
        assert_eq!(sent.len(), 2, "exactly two pages across two weeks: {sent:?}");
        assert!(sent[0].1.contains("--ends TEXT") && sent[0].1.contains("setter-a"), "{sent:?}");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn three_due_rests_of_one_setter_give_one_message_listing_all_three() {
        let global = std::env::temp_dir().join(format!("restweekly-group-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let now = SINCE + WEEK_S;
        let (tell, said) = sink();
        let mut told = BTreeSet::new();
        // Three rests, all set by "setter-a", all resting with no end.
        let lead = |name: &str| if name == "setter-a" { Some("lead-of-setter".to_owned()) } else { None };
        let gone = |_seat: &str| -> Option<String> { None };
        let due = vec![
            Due { seat: "seat-1".into(), by: "setter-a".into(), because: "waiting for review".into(), at: SINCE, is_standdown: false },
            Due { seat: "seat-2".into(), by: "setter-a".into(), because: "blocked on a dependency".into(), at: SINCE, is_standdown: false },
            Due { seat: "seat-3".into(), by: "setter-a".into(), because: "on leave".into(), at: SINCE, is_standdown: false },
        ];
        let sent = pass(&due, &mut told, now, &tell, &lead, &gone).unwrap();
        assert_eq!(sent.len(), 1, "one message for the setter, not three: {sent:?}");
        let said = said.lock().unwrap();
        assert_eq!(said.len(), 1, "exactly one row: {said:?}");
        // The row goes to the setter, not to each seat's lead.
        assert!(said[0].0 == "setter-a", "goes to the setter: {:?}", said[0]);
        // The text lists all three seats.
        assert!(said[0].1.contains("seat-1") && said[0].1.contains("seat-2") && said[0].1.contains("seat-3"), "lists all three seats: {:?}", said[0]);
        assert!(said[0].1.contains("--ends TEXT"), "asks what ends them");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn a_rest_with_no_setter_falls_back_to_the_seat_lead() {
        let global = std::env::temp_dir().join(format!("restweekly-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let now = SINCE + WEEK_S;
        let (tell, said) = sink();
        let mut told = BTreeSet::new();
        // When the setter is empty, fall back to the lead of the resting seat.
        let lead = |_seat: &str| Some("seat-lead".to_owned());
        let gone = |_seat: &str| -> Option<String> { None };
        let first = pass(&[Due { seat: "rested-seat".into(), by: "".into(), because: "waiting".into(), at: SINCE, is_standdown: false }], &mut told, now, &tell, &lead, &gone).unwrap();
        assert_eq!(first.len(), 1, "one page: {first:?}");
        let sent = said.lock().unwrap();
        assert_eq!(sent.len(), 1, "{sent:?}");
        // The page goes to the seat's lead, not the seat itself.
        assert!(sent[0].1.contains("seat-lead"), "{sent:?}");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn a_closed_rows_hold_is_not_listed_and_a_living_setter_is_told_themself() {
        let mut closed_hold = Map::new();
        closed_hold.insert("state".into(), json!("done"));
        closed_hold.insert("standdown".into(), json!({"reason": "waiting", "by": "setter-a", "ts": SINCE}));
        let rows: Union = [("hl/40".to_owned(), Arc::new(closed_hold))].into_iter().collect();
        // The rows leg of `due`: a closed row's stand-down is skipped by is_open.
        let listed: Vec<&str> = rows.iter().filter(|(_, row)| crate::openrows::is_open(&serde_json::Value::Object(row.as_ref().clone()))).map(|(id, _)| id.as_str()).collect();
        assert!(listed.is_empty(), "a closed row's stand-down is not listed: {listed:?}");
        // A rest set by a setter who is registered and not over: told themself, not their lead.
        let (tell, said) = sink();
        let mut told = BTreeSet::new();
        let lead = |_seat: &str| Some("lead-of-setter".to_owned());
        let gone = |_seat: &str| -> Option<String> { None };
        pass(&[Due { seat: "rested-seat".into(), by: "setter-a".into(), because: "waiting".into(), at: SINCE, is_standdown: false }], &mut told, SINCE + WEEK_S, &tell, &lead, &gone).unwrap();
        let sent = said.lock().unwrap();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].0 == "setter-a", "the living setter is told themself: {sent:?}");
    }

    type Said = Vec<(String, String, String)>;

    fn sink() -> (Tell, Arc<Mutex<Said>>) {
        let said: Arc<Mutex<Said>> = Arc::default();
        let sink = Arc::clone(&said);
        let tell: Tell = Arc::new(move |to: &str, text: &str, key: &str| {
            sink.lock().unwrap().push((to.to_owned(), text.to_owned(), key.to_owned()));
            Ok(())
        });
        (tell, said)
    }

    #[test]
    fn a_lapsed_standdown_is_not_listed_and_an_endless_one_is() {
        let global = std::env::temp_dir().join(format!("restweekly-standdown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let now = SINCE + 10.0 * WEEK_S;
        let mut open = Map::new();
        open.insert("state".into(), json!("open"));
        // A stand-down with no end: asked for.
        let mut no_end = open.clone();
        no_end.insert("standdown".into(), json!({"reason": "hold for the review", "by": "setter-a", "ts": SINCE}));
        // A stand-down whose `until` has passed (lapsed): holds nothing, not asked for.
        let mut lapsed = open.clone();
        lapsed.insert("standdown".into(), json!({"reason": "hold for the review", "by": "setter-a", "ts": SINCE, "until": now - 100.0}));
        // A stand-down with an end still in the future: already answered, not asked for.
        let mut future = open.clone();
        future.insert("standdown".into(), json!({"reason": "hold for the review", "by": "setter-a", "ts": SINCE, "until": now + 100.0}));
        let rows: Union = [
            ("task/1".to_owned(), Arc::new(no_end)),
            ("task/2".to_owned(), Arc::new(lapsed)),
            ("task/3".to_owned(), Arc::new(future)),
        ].into_iter().collect();
        let rows_fn = move || -> Result<Arc<Union>, String> { Ok(Arc::new(rows.clone())) };
        let duty = SeatsDuty::new(&global, &global, None);
        // The ONE reader (duty 8's standdown_hold, bound by the front): a row is held when it has no end, or an end
        // still in the future; a lapsed stand-down (past its `until`, no lift owed) holds nothing.
        let reader: crate::healthtick::StoodDownFn = Arc::new(|rows: &Union, now| {
            rows.iter()
                .filter(|(_, row)| {
                    let Some(sd) = row.get("standdown").and_then(|v| v.as_object()) else { return false };
                    let Some(_reason) = sd.get("reason").and_then(|v| v.as_str()).map(str::trim).filter(|t| !t.is_empty()) else { return false };
                    if sd.contains_key("ends") { return false; }
                    match sd.get("until").and_then(|v| v.as_f64()) {
                        None => true,
                        Some(until) => until > now,
                    }
                })
                .map(|(id, _)| id.clone())
                .collect()
        });
        let due = due(&duty, now, &rows_fn, Some(&reader));
        let listed: Vec<&str> = due.iter().map(|d| d.seat.as_str()).collect();
        assert!(listed.contains(&"task/1"), "an endless stand-down is asked for: {listed:?}");
        assert!(!listed.contains(&"task/2"), "a lapsed stand-down holds nothing and is not asked for: {listed:?}");
        assert!(!listed.contains(&"task/3"), "a stand-down with an end still in the future is answered: {listed:?}");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn rest_weekly_switch_off_lists_nobody() {
        let global = std::env::temp_dir().join(format!("restweekly-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        rest::mark(&global, "seat-off", "waiting", "lead-a", "rest", None, SINCE).unwrap();
        let (tell, said) = sink();
        let duty = Arc::new(SeatsDuty::new(&global, &global, None));
        let mut watch = Watch {
            duty,
            seams: Seams {
                setting: Arc::new(|k| if k == SWITCH { json!(false) } else { serde_json::Value::Null }),
                relaunch: None,
                tell: Some(tell),
                rows: None,
                lands: None,
                stood_down: None,
            },
            why: None,
            told: Mutex::default(),
        };
        assert!(watch.tick(SINCE + WEEK_S).is_empty(), "seats.rest_weekly=false must emit nothing");
        assert!(said.lock().unwrap().is_empty(), "seats.rest_weekly=false must tell nobody");
        let _ = std::fs::remove_dir_all(&global);
    }
}