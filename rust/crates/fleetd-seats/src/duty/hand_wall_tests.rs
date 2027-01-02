use super::*;
use crate::wake::{read, rest, Reader};
use crate::walldoor::{self, Door, Said, Seams};
use std::cell::{Cell, RefCell};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const SEAT: &str = "walled-devin";
const GRACE: f64 = 60.0;

struct NoRoster;
impl fleetd_infra::duty::Roster for NoRoster {
    fn known(&self, _: &str) -> Option<bool> { Some(false) }
}

/// An asleep Devin seat (no process in the census) on the host's own login, under `settings`.
struct Estate { root: PathBuf, global: PathBuf, duty: SeatsDuty }

impl Drop for Estate {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

impl Estate {
    fn new(settings: Value) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-hand-wall-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = global.join("front");
        for dir in [state.join("panes"), state.join("seats"), root.join("proc"), root.join("tree")] { fs::create_dir_all(dir).unwrap(); }
        let mut all = json!({"seats.pane_host": "headless", "bones.seathealth.dated_wait_grace_s": GRACE});
        for (key, value) in settings.as_object().unwrap() { all[key] = value.clone(); }
        fs::write(global.join("settings.json"), all.to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None)
            .with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(vec![])));
        let mut rec = json!({"seat": SEAT, "harness": "vendor-cli", "cli": "devin", "family": "devin",
            "agent_cmd": "devin --model swe-2-1-medium --permission-mode dangerous", "worktree": root.join("tree"), "pane_host": "headless"});
        record::put_map(&duty.register(), SEAT, rec.as_object_mut().unwrap()).unwrap();
        Estate { root, global, duty }
    }

    /// `fleet seat rest SEAT <words>` as lead-a. -> (rc, every line and note).
    fn rest(&self, words: &[&str]) -> (i64, String) { self.rest_as("lead-a", words) }

    fn rest_as(&self, by: &str, words: &[&str]) -> (i64, String) { self.seat_as(by, "rest", words) }

    fn seat_as(&self, by: &str, verb: &str, words: &[&str]) -> (i64, String) {
        let all = [&["seat", verb, SEAT][..], words].concat();
        let req = json!({"op": WORDS_OP, "words": all});
        let caller = json!({"name": by, "capabilities": ["seats.manage"]});
        let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) };
        let ans = self.duty.call(&call).expect("SeatsDuty::call answered");
        let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
            .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        (ans["rc"].as_i64().unwrap_or(-1), text)
    }

    fn record(&self) -> rest::RestRecord {
        match read::rest_record(&self.global, SEAT) {
            Reader::Read(r) => r,
            other => panic!("the rest record does not read: {other:?}"),
        }
    }
    fn entry(&self) -> Option<Value> { Door::new(&self.global).held().unwrap().get(SEAT).cloned() }
}

/// The door's pass with the pool's meter reading `spent` (the daily window's reset, or clear when None), and every resume and
/// page it asked for.
struct Pass { spent: Cell<Option<f64>>, resumed: RefCell<Vec<(String, String)>>, told: RefCell<Vec<(String, String)>>,
    /// The mode picture's reading of the seat's meter, (percent left, when), and who was told as a rest's setter.
    meter: Cell<Option<(f64, f64)>>, setters: Arc<std::sync::Mutex<Vec<String>>> }

impl Pass {
    fn new() -> Self { Pass { spent: Cell::new(None), resumed: RefCell::default(), told: RefCell::default(), meter: Cell::new(None), setters: Arc::default() } }

    fn tick(&self, estate: &Estate, now: f64) -> Vec<String> {
        let resume = |seat: &str, line: &str| {
            self.resumed.borrow_mut().push((seat.to_owned(), line.to_owned()));
            Ok(Said { ok: true, words: format!("fleet seat resume: {seat} resumed") })
        };
        let tell = |_: &str, text: &str, key: &str| self.told.borrow_mut().push((text.to_owned(), key.to_owned()));
        let (lanes, tickets) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None));
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: Some(&resume), waker: None, quiet: None, tell: &tell, hands: None, page: None };
        let meter = |cli: &str, window: &str, _: f64| -> Result<f64, String> {
            assert_eq!(cli, "devin", "the meter is asked for the login the seat's CLI draws");
            match (window, self.spent.get()) {
                ("daily", Some(reset)) => Ok(reset),
                _ => Err(format!("its {window} window reads 40% used")),
            }
        };
        let read: std::collections::BTreeMap<String, (f64, f64)> = self.meter.get().map(|r| (SEAT.to_owned(), r)).into_iter().collect();
        let setters = Arc::clone(&self.setters);
        let door = Door::new(&estate.global).with_meters(Arc::new(move |_| read.clone()), Arc::new(move |to, _, _| setters.lock().unwrap().push(to.to_owned())));
        estate.duty.wall_door_turn(&door, &seams, &|_| None, &meter, now)
    }

    fn feed_meters(&self, estate: &Estate, row: &str, readings: &[Option<(f64, f64)>], fallback_at: f64) -> Vec<String> {
        let mut lines = Vec::new();
        for reading in readings {
            assert!(self.resumed.borrow().is_empty(), "{row}: not before the last reading: {lines:?}");
            self.meter.set(*reading);
            lines.extend(self.tick(estate, reading.map_or(fallback_at, |r| r.1) + 30.0));
        }
        lines
    }
}

/// A hand's wall rest, then the door's ticks: nothing before T; at T with the meter clear exactly ONE resume, on the door's
/// first line naming the hand's rest; the rest ended and the entry closed, so no later tick resumes it again.
#[test]
fn a_hand_wall_rest_is_resumed_at_its_date_when_the_meter_is_clear() {
    let estate = Estate::new(json!({}));
    let (rc, said) = estate.rest(&["--until", "2h", "--wall", "--because", "daily quota exhausted; its page states no date"]);
    assert_eq!(rc, 0, "{said}");
    assert!(said.contains("is the wall door's"), "{said}");
    let rested = estate.record();
    let until = rested.until.expect("a dated rest");
    assert_eq!(rested.by, "lead-a");
    let entry = estate.entry().expect("the wall door holds the hand's rest");
    assert_eq!((entry["hand"].clone(), entry["resume_at"].clone(), entry["rest_at"].clone()), (json!("lead-a"), json!(until), json!(rested.at)));

    let pass = Pass::new();
    assert!(pass.tick(&estate, until - 1.0).is_empty());
    assert!(pass.resumed.borrow().is_empty(), "nothing is resumed before its date");
    assert_eq!(estate.record(), rested, "the hand's rest stands untouched before its date");

    let lines = pass.tick(&estate, until + 1.0);
    let resumed = pass.resumed.borrow().clone();
    assert_eq!(resumed.len(), 1, "exactly one resume at its date: {lines:?}");
    assert_eq!(resumed[0].0, SEAT);
    assert!(resumed[0].1.starts_with("[fleet wall door] You were walled until") && resumed[0].1.contains("the wall rest lead-a wrote"), "{resumed:?}");
    assert!(lines.iter().any(|l| l.contains("wall door resumed")), "{lines:?}");
    assert!(rest::over(&estate.record(), until + 1.0), "the hand's rest is over");
    let entry = estate.entry().unwrap();
    assert!(entry["resumed"].is_number() && entry["stopped"] == json!(true), "an asleep seat is resumed, never typed: {entry}");
    assert!(pass.tick(&estate, until + 120.0).is_empty());
    assert_eq!(pass.resumed.borrow().len(), 1, "a resumed wall is never resumed again");
}

/// At T the pool's meter still reads its window spent: no resume, the rest carried to the meter's reset (plus the grace)
/// by the door, the lead told once; at that reset, the meter clear, exactly one resume naming the meter.
#[test]
fn a_hand_wall_rest_whose_pool_is_still_spent_is_carried_to_the_meters_reset() {
    let estate = Estate::new(json!({}));
    assert_eq!(estate.rest(&["--until", "2h", "--wall"]).0, 0);
    let until = estate.record().until.unwrap();
    let pass = Pass::new();
    let reset = until + 3600.0;
    pass.spent.set(Some(reset));
    let lines = pass.tick(&estate, until + 1.0);
    assert!(pass.resumed.borrow().is_empty(), "a still-spent pool is not resumed: {lines:?}");
    let carried = estate.record();
    assert_eq!((carried.by.as_str(), carried.until, carried.ended.is_none()), (walldoor::BY, Some(reset + GRACE), true), "{lines:?}");
    assert!(carried.because.contains("meter"), "{}", carried.because);
    let told = pass.told.borrow().clone();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].0.contains("still reads its window spent"), "{told:?}");
    assert_eq!(estate.entry().unwrap()["resume_at"], json!(reset + GRACE));
    assert!(pass.tick(&estate, until + 60.0).is_empty(), "the carried rest is not due yet");
    assert_eq!(pass.told.borrow().len(), 1, "the lead is told once");

    pass.spent.set(None);
    let lines = pass.tick(&estate, reset + GRACE + 1.0);
    let resumed = pass.resumed.borrow().clone();
    assert_eq!(resumed.len(), 1, "{lines:?}");
    assert!(resumed[0].1.contains("your pool's meter"), "{resumed:?}");
    assert!(rest::over(&estate.record(), reset + GRACE + 1.0));
    assert!(estate.entry().unwrap()["resumed"].is_number());
}

/// A rest with --until but no --wall, and an open-ended one, are never the door's: no entry, nothing resumed at any tick.
/// --wall with no --until is refused before anything is written.
#[test]
fn a_rest_without_wall_or_without_until_is_left_alone() {
    let estate = Estate::new(json!({}));
    let (rc, said) = estate.rest(&["--wall", "--because", "resting"]);
    assert_eq!(rc, 2, "{said}");
    assert!(said.contains("--wall needs --until"), "{said}");
    assert!(matches!(read::rest_record(&estate.global, SEAT), Reader::Absent), "a refused rest writes nothing");

    let pass = Pass::new();
    assert_eq!(estate.rest(&["--until", "2h"]).0, 0);
    let until = estate.record().until.unwrap();
    assert_eq!(estate.entry(), None, "a dated rest with no --wall is not the door's");
    assert!(pass.tick(&estate, until + 1.0).is_empty());
    assert!(estate.record().ended.is_none(), "the door ends no rest it does not hold");

    assert_eq!(estate.rest(&["--because", "resting"]).0, 0);
    assert_eq!(estate.entry(), None, "an owner's pause is never the door's");
    assert!(pass.tick(&estate, until + 86_400.0).is_empty());
    assert!(pass.resumed.borrow().is_empty() && pass.told.borrow().is_empty());
    assert_eq!(estate.record().because, "resting");
}

/// danger: refusal: without this a seat rests with no end and nothing asks what ends it, and the stand hides forever.
#[test]
fn a_rest_with_no_end_is_asked_what_ends_it_and_one_with_ends_is_not() {
    let estate = Estate::new(json!({}));
    // With --ends: recorded in the setter's words, and the answer does not ask.
    let (rc, said) = estate.rest(&["--ends", "when the review lands", "--because", "resting"]);
    assert_eq!(rc, 0, "{said}");
    assert!(!said.contains("what ends it?"), "a rest that names its end is not asked: {said}");
    assert_eq!(estate.record().rest.get("ends").and_then(Value::as_str), Some("when the review lands"), "the words are kept: {:?}", estate.record().rest);
    // With no --until and no --ends: asked what ends it, in the same words.
    let (rc, said) = estate.rest(&["--because", "resting"]);
    assert_eq!(rc, 0, "{said}");
    assert!(said.contains("what ends it?") && said.contains("--ends TEXT"), "{said}");
    assert!(!estate.record().rest.contains_key("ends"), "nothing was recorded: {:?}", estate.record().rest);
    // An owner's own pause stays as it is: never asked of.
    let owner = Estate::new(json!({"chat.owner_names": ["lead-a"]}));
    let (rc, said) = owner.rest(&["--because", "resting"]);
    assert_eq!(rc, 0, "{said}");
    assert!(!said.contains("what ends it?"), "an owner's pause is never asked of: {said}");
}

/// danger: reached-people: without this a hand's dated rest says nothing about who starts the agent, and the owner
/// rests a seat that never comes back.
#[test]
fn a_timed_rest_says_who_starts_the_agent_at_its_date() {
    let estate = Estate::new(json!({}));
    // --until without --wall: nobody starts it at T; the answer says so and names --wall.
    let (rc, said) = estate.rest(&["--until", "2h", "--because", "daily quota exhausted"]);
    assert_eq!(rc, 0, "{said}");
    let at = rest::epoch_ts(estate.record().until.expect("a dated rest"));
    assert!(said.contains(&format!("nobody starts it at {at}: say it again with --wall, if a limit is the reason, and Fleet starts it then.")), "{said}");
    // --until with --wall: the wall door holds it, and Fleet starts it at T.
    let estate = Estate::new(json!({}));
    let (rc, said) = estate.rest(&["--until", "2h", "--wall", "--because", "daily quota exhausted"]);
    assert_eq!(rc, 0, "{said}");
    let at = rest::epoch_ts(estate.record().until.expect("a dated rest"));
    assert!(said.contains(&format!("Fleet starts it at {at}.")), "{said}");
    assert!(estate.entry().is_some(), "the wall door holds it");
}

/// An end added to a standing rest writes only the end: its reason, setter and start stay. A date an agent adds to
/// the owner's rest is refused: it would end it by itself. danger: lost-data: the recorded reason, setter and
/// since-date are overwritten and nothing else holds them.
#[test]
fn an_end_added_to_a_standing_rest_keeps_its_reason_setter_and_start() {
    let estate = Estate::new(json!({}));
    assert_eq!(estate.rest(&["--because", "waiting on the review"]).0, 0);
    let first = estate.record();
    let (rc, said) = estate.rest_as("seat-b", &["--ends", "when the review lands"]);
    assert_eq!(rc, 0, "{said}");
    let now = estate.record();
    assert_eq!((now.because.as_str(), now.by.as_str(), now.at, now.until), (first.because.as_str(), "lead-a", first.at, None), "{said}");
    assert_eq!(now.rest.get("ends").and_then(Value::as_str), Some("when the review lands"));
    assert_eq!(now.rest["end_added"]["by"], json!("seat-b"));

    let owner = Estate::new(json!({}));
    assert_eq!(owner.rest_as("owner", &["--because", "held"]).0, 0);
    let held = owner.record();
    let (rc, said) = owner.rest_as("seat-b", &["--until", "2h"]);
    assert_eq!((rc, owner.record()), (1, held.clone()), "{said}");

    // A freeze by a hand that may not end the turn dates a standing rest through the same question.
    let freeze = ["--until", "2h", "--because", "hold it"];
    let (rc, said) = owner.seat_as("seat-b", "freeze", &freeze);
    assert_eq!((rc, owner.record()), (1, held), "{said}");
    let other = Estate::new(json!({}));
    assert_eq!(other.rest(&["--because", "waiting on the review"]).0, 0);
    let first = other.record();
    let (rc, said) = other.seat_as("seat-b", "freeze", &freeze);
    assert_eq!(rc, 0, "{said}");
    let now = other.record();
    assert_eq!((now.because.as_str(), now.by.as_str(), now.at, now.until.is_some()), (first.because.as_str(), "lead-a", first.at, true), "{said}");

    // A close replaces the rest and keeps the one it replaced; the owner's stays his to date.
    let (rc, said) = owner.seat_as("seat-b", "close", &["--because", "consolidating", "--force"]);
    assert_eq!(rc, 0, "{said}");
    assert_eq!(owner.record().rest["rest_before"]["because"], json!("held"), "{said}");
    assert!(said.contains("rest_before") && said.contains("held"), "{said}");
    let closed = owner.record();
    let (rc, said) = owner.rest_as("seat-b", &["--until", "2h"]);
    assert_eq!((rc, owner.record()), (1, closed), "{said}");

    // A hand may describe the end, but a later close naming a wall cannot turn it into a date on the next pass.
    let (rc, said) = owner.rest_as("seat-b", &["--ends", "when the owner says so"]);
    assert_eq!(rc, 0, "{said}");
    let (rc, said) = owner.seat_as("seat-b", "close", &["--because", "429", "--force"]);
    assert_eq!(rc, 0, "{said}");
    let closed = owner.record();
    assert_eq!(closed.rest["ends"], json!("when the owner says so"));
    assert_eq!(closed.until, None);
    let lines = Pass::new().tick(&owner, closed.at + 60.0);
    assert_eq!((owner.record().until, owner.entry()), (None, None), "{lines:?}");
}

/// seats.wall_rest_resume off (the rollback): the verb says so and the door leaves the hand's wall rest alone at its date.
/// A hand that ends the rest early lets the door's entry go, so its date resumes nothing either.
#[test]
fn the_setting_off_or_an_early_end_resumes_nothing() {
    let estate = Estate::new(json!({(walldoor::HAND_KEY): false}));
    let (rc, said) = estate.rest(&["--until", "2h", "--wall"]);
    assert_eq!(rc, 0, "{said}");
    assert!(said.contains(walldoor::HAND_KEY), "{said}");
    let rested = estate.record();
    let pass = Pass::new();
    pass.spent.set(Some(rested.until.unwrap() + 3600.0));
    assert!(pass.tick(&estate, rested.until.unwrap() + 1.0).is_empty());
    assert!(pass.resumed.borrow().is_empty() && pass.told.borrow().is_empty());
    assert_eq!(estate.record(), rested, "the hand's rest is left to lapse on its own");
    let entry = estate.entry().unwrap();
    assert!(entry["resumed"].is_null() && entry["released"].is_null(), "{entry}");

    let estate = Estate::new(json!({}));
    assert_eq!(estate.rest(&["--until", "2h", "--wall"]).0, 0);
    let until = estate.record().until.unwrap();
    let (rc, said) = estate.rest(&["--end"]);
    assert_eq!(rc, 0, "{said}");
    assert!(estate.entry().unwrap()["released"].is_number(), "an early end lets the door's entry go: {said}");
    let pass = Pass::new();
    assert!(pass.tick(&estate, until + 1.0).is_empty());
    assert!(pass.resumed.borrow().is_empty());
}

/// A HAND REPLACES THE REST WHILE THE DOOR READS ITS METER: the door read the hand's wall rest as its own, then
/// spent its look on the pool's meter and the seat's process; meanwhile a hand wrote an open-ended owner pause.
/// Whether the meter then read spent (carry) or clear (end and resume), the pause must stand and nothing is
/// resumed: the door lets its entry go.
#[test]
fn a_rest_a_hand_replaces_during_the_doors_look_stands() {
    for spent in [true, false] {
        let estate = Estate::new(json!({}));
        let now = record::now_epoch();
        let walled = rest::mark(&estate.global, SEAT, "daily quota exhausted", "lead-a", "owner", Some(now + 7200.0), now).unwrap();
        Door::new(&estate.global).adopt(SEAT, &walled).unwrap();
        let until = walled.until.unwrap();
        let resumed = RefCell::new(Vec::<String>::new());
        let resume = |seat: &str, _: &str| {
            resumed.borrow_mut().push(seat.to_owned());
            Ok(Said { ok: true, words: "resumed".into() })
        };
        let global = estate.global.clone();
        let hands = move |seat: &str, at: f64| {
            rest::mark(&global, seat, "owner pause", "owner", "owner", None, at).unwrap();
            walldoor::HandLook { spent_until: spent.then_some(at + 3600.0), stopped: true }
        };
        let (lanes, tickets, tell) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None), |_: &str, _: &str, _: &str| {});
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: Some(&resume), waker: None, quiet: None, tell: &tell, hands: Some(&hands), page: None };
        let lines = Door::new(&estate.global).tick(&seams, until + 1.0);
        let pause = estate.record();
        assert_eq!((pause.by.as_str(), pause.because.as_str(), pause.until, pause.ended.is_none()), ("owner", "owner pause", None, true),
            "spent={spent}: the hand's pause stands: {lines:?}");
        assert!(resumed.borrow().is_empty(), "spent={spent}: nothing is resumed over a hand's pause: {lines:?}");
        assert!(estate.entry().unwrap()["released"].is_number(), "spent={spent}: the door lets its entry go: {lines:?}");
    }
}


/// A WALL RUN PAST. The door resumed it at its date under the `rest::end` that skipped a lapsed rest (fault c), so
/// its entry reads resumed over an open rest, and the lapsed-wall look leaves a Working seat alone. Whatever path
/// resumed it, a derived wall rest whose date passed and whose seat's own hooks dated a call after it is ended by
/// the door as `wall over: <evidence>` and its entry released, with no resume typed; before the seat runs, the rest
/// stands.
#[test]
fn a_derived_wall_rest_its_seat_ran_past_is_ended_and_released() {
    let estate = Estate::new(json!({}));
    let session = "sess-ran-past";
    let register = estate.duty.register();
    let mut rec = register.get_map(SEAT).unwrap().expect("the seat's record");
    rec.insert("session".into(), json!(session));
    record::put_map(&register, SEAT, &mut rec).unwrap();
    let (at, until) = (1_797_774_679.0, 1_797_811_236.0);
    let because = "walled until 2026-12-21T00:00:36Z by its error's stated wait (its pool's meter: no login on this host)";
    let _rested = rest::mark(&estate.global, SEAT, because, walldoor::BY, walldoor::ROLE, Some(until), at).unwrap();
    fs::write(estate.global.join(".state").join(walldoor::RECORD), json!({SEAT: {
        "until": until, "since": at - 43.0, "rest_at": at, "resume_at": until, "resumed": until + 24.0, "released": null,
        "stopped": false, "rerouted": [], "source": "its error"}}).to_string()).unwrap();
    let hooks = crate::gather::counters_path(&estate.global, session);
    fs::create_dir_all(hooks.parent().unwrap()).unwrap();
    let pass = Pass::new();
    fs::write(&hooks, json!({"call-at": until + 300.0, "turn-opened-at": until + 290.0}).to_string()).unwrap();
    let lines = pass.tick(&estate, until + 600.0);
    let ended = estate.record().ended.unwrap_or_else(|| panic!("a wall rest its seat ran past is ended: {lines:?}"));
    assert_eq!(ended.by, walldoor::BY);
    let why = ended.because.clone().unwrap_or_default();
    assert!(why.starts_with("wall over: its own hooks saw it run at"), "{why}");
    assert!(pass.resumed.borrow().is_empty(), "a seat that already ran is not resumed: {:?}", pass.resumed.borrow());
    let entry = estate.entry().expect("its entry");
    assert!(entry["released"].is_number() && entry["release_why"].as_str() == Some(why.as_str()), "{entry}");
    assert!(lines.iter().any(|l| l.contains("ended its wall rest")), "{lines:?}");
    let after = estate.record();
    assert!(pass.tick(&estate, until + 900.0).iter().all(|l| !l.contains("wall rest")));
    assert_eq!(estate.record(), after, "a closed rest is not written again");
}

#[test]
fn an_owner_rest_its_seat_ran_past_is_ended_for_a_wall_and_kept_for_another_reason() {
    for (because, wall) in [("walled: the owner pauses it until the reset", true), ("on loan to another project until then", false)] {
        let estate = Estate::new(json!({"seats.wall_rest_resume": false}));
        let register = estate.duty.register();
        let mut rec = register.get_map(SEAT).unwrap().expect("the seat's record");
        rec.insert("session".into(), json!("sess-owner"));
        record::put_map(&register, SEAT, &mut rec).unwrap();
        let (at, until) = (1_797_774_679.0, 1_797_811_236.0);
        let rested = rest::mark(&estate.global, SEAT, because, "owner-a", "owner", Some(until), at).unwrap();
        let hooks = crate::gather::counters_path(&estate.global, "sess-owner");
        fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        fs::write(&hooks, json!({"call-at": until + 300.0}).to_string()).unwrap();
        let lines = Pass::new().tick(&estate, until + 600.0);
        if wall {
            let ended = estate.record().ended.unwrap_or_else(|| panic!("an owner's wall rest its seat ran past is ended: {lines:?}"));
            assert_eq!(ended.by, walldoor::BY);
        } else {
            assert_eq!(estate.record(), rested, "a rest for another reason is the owner's to end: {lines:?}");
        }
    }
}

/// THE STANDING ONES. A rest written before the wall door took hands' rests has no date, so nothing ever read it
/// again. The door dates it as `fleet seat rest` would have, and resumes its seat once. A loan or a consolidation
/// stays, whoever wrote it.
#[test]
fn a_standing_open_ended_wall_rest_is_dated_and_ended_whoever_set_it_and_another_reason_stays() {
    for (because, wall) in [
        ("the owner closed its pane himself, 12-16: its free limit is used up for a while still.", true),
        ("policy seat consolidation before the hub reboot: on loan from a colleague; closed until intentionally brought back", false),
    ] {
        let estate = Estate::new(json!({}));
        let at = 1_797_445_407.0;
        let rested = rest::mark(&estate.global, SEAT, because, "owner-a", "owner", None, at).unwrap();
        let pass = Pass::new();
        let early = pass.tick(&estate, at + 3600.0);
        assert!(pass.resumed.borrow().is_empty(), "nothing before its date: {early:?}");
        assert_eq!(estate.record().until, wall.then_some(at + 21_600.0), "{because}: {early:?}");
        let lines = pass.tick(&estate, at + 21_601.0);
        pass.tick(&estate, at + 21_700.0);
        assert_eq!(pass.resumed.borrow().len(), usize::from(wall), "{because}: {lines:?}");
        if wall {
            assert!(estate.record().ended.is_some(), "{lines:?}");
        } else {
            assert_eq!((estate.record(), estate.entry()), (rested, None), "{lines:?}");
        }
    }
}

#[test]
fn an_open_ended_rest_for_a_wall_is_a_wall_rest_the_door_ends() {
    let estate = Estate::new(json!({}));
    let at = record::now_epoch();
    // The seat is walled: the door holds its open entry, two hours ahead.
    let walled = rest::mark(&estate.global, SEAT, "daily quota exhausted", "lead-a", "owner", Some(at + 7200.0), at).unwrap();
    Door::new(&estate.global).adopt(SEAT, &walled).unwrap();
    let (rc, said) = estate.rest(&["--because", "its free messages for today are used up; it waits here for the owner to press Resume"]);
    assert_eq!(rc, 0, "{said}");
    assert!(said.contains("WALL rest") && said.contains("is the wall door's"), "{said}");
    let rested = estate.record();
    let until = rested.until.expect("a wall rest has its date, never an owner's open-ended pause");
    assert!((until - at - 7200.0).abs() < 1.0, "dated by the recorded wall: {rested:?}");
    assert_eq!(estate.entry().expect("the wall door holds it")["hand"], json!("lead-a"));
    let pass = Pass::new();
    assert!(pass.tick(&estate, until - 1.0).is_empty());
    let lines = pass.tick(&estate, until + 1.0);
    assert_eq!(pass.resumed.borrow().len(), 1, "one pass past its date resumes it, no person acting: {lines:?}");
    assert!(rest::over(&estate.record(), until + 1.0));

    for (tiers, table) in [(json!(["scheduled", "always-on"]), true), (json!([]), false)] {
        let estate = Estate::new(json!({"seats.wall_back_tiers": tiers}));
        if table {
            let board = estate.global.join("token-board");
            fs::create_dir_all(&board).unwrap();
            fs::write(board.join("tier-table.json"), json!({"meters": [{"match": {"pool": format!("seat {SEAT}")}, "tier": "paced"}]}).to_string()).unwrap();
        }
        let (rc, said) = estate.rest(&["--because", "at its weekly limit"]);
        assert_eq!(rc, 0, "{said}");
        let pause = estate.record();
        assert_eq!((pause.until, estate.entry()), (None, None), "tiers {tiers}, table {table}: an owner's pause stands: {said}");
    }
}

#[test]
fn a_written_rest_that_only_mentions_a_limit_gets_no_end_date_without_a_wall() {
    // A reason that only mentions a limit, no wall recorded and no wall rest standing: the pause keeps no date, and
    // no later wall pass gives it one (the read-after: the record says its end was decided when it was written).
    let estate = Estate::new(json!({}));
    let (rc, said) = estate.rest(&["--because", "audit the weekly limit reports"]);
    assert_eq!(rc, 0, "{said}");
    let pause = estate.record();
    assert_eq!(pause.until, None, "a pause whose reason only mentions a limit keeps no date of its own: {said}");
    assert_eq!(estate.entry(), None, "and the wall door holds nothing over it: {said}");
    let lines = Pass::new().tick(&estate, record::now_epoch() + 86_400.0);
    let after = estate.record();
    assert_eq!(after.until, None, "no wall pass dates a pause written over no wall: {lines:?}");
    assert!(after.ended.is_none(), "no wall pass ends or resumes it either: {lines:?}");
    assert_eq!(estate.entry(), None, "and the door holds nothing over it after the pass: {lines:?}");

    // A recorded wall (the door's open entry) still dates the rest written over it.
    let estate = Estate::new(json!({}));
    let now = record::now_epoch();
    let walled = rest::mark(&estate.global, SEAT, "weekly limit reached", "lead-a", "owner", Some(now + 7200.0), now).unwrap();
    Door::new(&estate.global).adopt(SEAT, &walled).unwrap();
    let (rc, said) = estate.rest(&["--because", "audit the weekly limit reports"]);
    assert_eq!(rc, 0, "{said}");
    let rested = estate.record();
    assert!(rested.until.is_some_and(|at| at > now), "the recorded wall dates the rest written over it: {said}");
    assert!(estate.entry().is_some(), "the rest stays the wall door's: {said}");
}

/// BREAK 1 tooth: non-wall owner pauses mentioning "limit", "firewall", or a negated "wall" must remain owner pauses
/// (never converted to 6h WALL rests or adopted by `lapsed_walls`), while explicit quota/rate wall phrases still match on
/// the reading of an OLD record without a kind (item 209: a rest being WRITTEN takes its date only from a recorded wall).
#[test]
fn non_wall_owner_pauses_with_limit_or_firewall_or_negated_wall_stay_owner_pauses() {
    for reason in [
        "limit concurrency while hub is loaded",
        "memory limit",
        "firewall maintenance",
        "not a wall — owner paused",
        "no wall; owner paused",
        "not walled, manual hold",
        "non-wall pause",
    ] {
        let estate = Estate::new(json!({}));
        let (rc, said) = estate.rest(&["--because", reason]);
        assert_eq!(rc, 0, "{reason}: {said}");
        let pause = estate.record();
        assert_eq!(
            (pause.until, estate.entry()),
            (None, None),
            "non-wall owner pause {reason:?} must stay open-ended with no wall-door entry: {said}"
        );

        // A dated owner rest (no --wall) with the same non-wall wording must not be adopted as a lapsed wall rest.
        let now = record::now_epoch();
        rest::mark(&estate.global, SEAT, reason, "owner-a", "owner", Some(now - 60.0), now - 3600.0).unwrap();
        let pass = Pass::new();
        let lines = pass.tick(&estate, now);
        assert_eq!(estate.entry(), None, "dated non-wall rest {reason:?} must not be adopted: {lines:?}");
        assert!(pass.resumed.borrow().is_empty(), "dated non-wall rest {reason:?} must not resume: {lines:?}");
    }

    // An OLD record without a kind whose reason names a wall is still dated by its words and handed to the wall door
    // (item 209 keeps that reading); a rest being written over no wall takes no date from the same words.
    for wall_reason in [
        "at its weekly limit",
        "hit rate limit",
        "daily usage limit reached",
        "walled until reset",
        "hit a wall on this account",
        "API Error (429)",
        "daily quota exhausted",
        "free messages for today are used up",
    ] {
        let estate = Estate::new(json!({}));
        let at = record::now_epoch();
        let standing = rest::mark(&estate.global, SEAT, wall_reason, "lead-a", "owner", None, at).unwrap();
        assert_eq!(standing.until, None, "{wall_reason}: the old record stands open-ended as written");
        let pass = Pass::new();
        pass.tick(&estate, at + 3600.0);
        let dated = estate.record();
        assert!(dated.until.is_some_and(|end| (end - at - 21_600.0).abs() < 1.0), "old record {wall_reason:?} keeps its words reading: {dated:?}");
        assert!(estate.entry().is_some(), "old record {wall_reason:?} is handed to wall door");

        // The same words on a rest being WRITTEN over no wall take no date (item 209).
        let estate = Estate::new(json!({}));
        let (rc, said) = estate.rest(&["--because", wall_reason]);
        assert_eq!(rc, 0, "{wall_reason}: {said}");
        let rested = estate.record();
        assert_eq!(rested.until, None, "a written rest takes no date from words alone ({wall_reason:?}): {said}");
        assert_eq!(estate.entry(), None, "and the wall door holds nothing over it: {said}");
    }
}

/// BREAK 2 tooth: `seats.wall_back_tiers` must resolve real board pool names (`claude max pool`, `codex pool`,
/// `gemini models pool`, `copilot pool`, `zai pool`, `grok+cursor pool`, `qwen4 pool (unmetered)`) and fail closed
/// when `tier-table.json` is present and a seat's tier is unknown.
#[test]
fn wall_back_tiers_excludes_paced_board_pools_and_fails_closed_on_unknown_tier() {
    let estate = Estate::new(json!({
        "seats.wall_back_tiers": ["scheduled", "always-on"]
    }));
    let board = estate.global.join("token-board");
    fs::create_dir_all(&board).unwrap();
    fs::write(board.join("tier-table.json"), json!({
        "meters": [
            {"match": {"pool": "claude max pool"}, "tier": "paced"},
            {"match": {"pool": "claude and gpt models pool"}, "tier": "marginal"},
            {"match": {"pool": "codex pool"}, "tier": "paced"},
            {"match": {"pool": "gemini models pool"}, "tier": "paced"},
            {"match": {"pool": "gemini models pool acct1"}, "tier": "paced"},
            {"match": {"pool": "copilot pool"}, "tier": "marginal"},
            {"match": {"pool": "zai pool"}, "tier": "scheduled"},
            {"match": {"pool": "grok+cursor pool"}, "tier": "scheduled"},
            {"match": {"pool": "opencodeGo pool"}, "tier": "scheduled"},
            {"match": {"pool": "qwen4 pool (unmetered)"}, "tier": "always-on"}
        ]
    }).to_string()).unwrap();

    let register = estate.duty.register();
    let rest_seat = |seat: &str| {
        let req = json!({"op": WORDS_OP, "words": ["seat", "rest", seat, "--because", "at its weekly limit"]});
        let caller = json!({"name": "lead-a", "capabilities": ["seats.manage"]});
        let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) };
        let ans = estate.duty.call(&call).expect("SeatsDuty::call answered");
        let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
            .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        (ans["rc"].as_i64().unwrap_or(-1), text)
    };

    // Seats that MUST stay open-ended owner pauses (paced, marginal, or unknown tier while tier-table.json exists).
    let excluded = [
        ("demo-claude", json!({"seat": "demo-claude", "harness": "claude-native", "family": "claude", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
        ("native-no-family", json!({"seat": "native-no-family", "harness": "claude-native", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
        ("demo-codex", json!({"seat": "demo-codex", "harness": "claude-proxy", "family": "codex", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
        ("gem-1", json!({"seat": "gem-1", "harness": "vendor-cli", "family": "gemini", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
        ("cop-1", json!({"seat": "cop-1", "harness": "vendor-cli", "family": "copilot", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
        ("unlisted-1", json!({"seat": "unlisted-1", "harness": "vendor-cli", "family": "unlisted-new", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
    ];
    for (seat, mut rec) in excluded {
        record::put_map(&register, seat, rec.as_object_mut().unwrap()).unwrap();
        let (rc, said) = rest_seat(seat);
        assert_eq!(rc, 0, "{seat}: {said}");
        let Reader::Read(pause) = read::rest_record(&estate.global, seat) else { panic!("{seat}: rest did not read") };
        let entry = Door::new(&estate.global).held().unwrap().get(seat).cloned();
        assert_eq!(
            (pause.until, entry),
            (None, None),
            "{seat} must NOT auto-convert to a WALL rest when excluded or unknown in tier-table.json: {said}"
        );
    }

    // Seats in allowed tiers (scheduled / always-on) whose wall is RECORDED (the door holds its open entry) still get a
    // WALL rest at the wall's date: the date comes from the recorded wall, never from the reason's words (item 209).
    let allowed = [
        ("zai-1", json!({"seat": "zai-1", "harness": "claude-proxy", "family": "zai", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
        ("grok-1", json!({"seat": "grok-1", "harness": "vendor-cli", "family": "grok", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
        ("ocgo-1", json!({"seat": "ocgo-1", "harness": "claude-proxy", "family": "opencode-go", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
        ("qwen-local", json!({"seat": "qwen-local", "harness": "claude-proxy", "family": "qwen4", "worktree": estate.root.join("tree"), "pane_host": "headless"})),
    ];
    for (seat, mut rec) in allowed {
        record::put_map(&register, seat, rec.as_object_mut().unwrap()).unwrap();
        let now = record::now_epoch();
        let walled = rest::mark(&estate.global, seat, "weekly limit reached", "lead-a", "owner", Some(now + 7200.0), now).unwrap();
        Door::new(&estate.global).adopt(seat, &walled).unwrap();
        let (rc, said) = rest_seat(seat);
        assert_eq!(rc, 0, "{seat}: {said}");
        let Reader::Read(rested) = read::rest_record(&estate.global, seat) else { panic!("{seat}: rest did not read") };
        let entry = Door::new(&estate.global).held().unwrap().get(seat).cloned();
        assert!(rested.until.is_some() && entry.is_some(), "{seat} in allowed tier over a recorded wall must become a WALL rest: {said}");
    }
}

/// Bonus tooth: `Door::adopt` replacing an open existing `wall-door.json` entry preserves `home`, `account`, and `rerouted`.
#[test]
fn door_adopt_preserves_home_account_and_rerouted_from_open_entry() {
    let estate = Estate::new(json!({}));
    let now = record::now_epoch();
    let until = now + 3600.0;
    let home = json!(estate.global.join("claude-home-a"));
    let derived = rest::mark(&estate.global, SEAT, "walled until reset", walldoor::BY, walldoor::ROLE, Some(until), now - 60.0).unwrap();
    fs::write(estate.global.join(".state").join(walldoor::RECORD), json!({
        SEAT: {
            "until": until,
            "since": now - 120.0,
            "rest_at": derived.at,
            "resume_at": until,
            "resumed": null,
            "released": null,
            "stopped": false,
            "rerouted": ["lane/carried-work (tip abcdef123456, worktree /tmp/wt)"],
            "home": home,
            "account": "acct-a@example.invalid",
            "source": "its error"
        }
    }).to_string()).unwrap();

    let adopted_rest = rest::mark(&estate.global, SEAT, "hand rest over wall", "lead-a", "owner", Some(until), now).unwrap();
    Door::new(&estate.global).adopt(SEAT, &adopted_rest).unwrap();
    let adopted_entry = estate.entry().expect("adopted entry");
    assert_eq!(adopted_entry["home"], home, "adopt must preserve home: {adopted_entry}");
    assert_eq!(adopted_entry["account"], json!("acct-a@example.invalid"), "adopt must preserve account: {adopted_entry}");
    assert_eq!(
        adopted_entry["rerouted"],
        json!(["lane/carried-work (tip abcdef123456, worktree /tmp/wt)"]),
        "adopt must preserve rerouted: {adopted_entry}"
    );
}

/// BREAK 3 tooth: a closed-pane seat that kept its stale `handle` with `stopped == false` must fall through
/// `DutyWaker::resume -> Ok(None)` to `resume()` instead of logging `busy (no live CLI process of this seat)`
/// and permanently marking `resumed`.
#[test]
fn paneless_resume_fires_for_closed_pane_seat_with_stale_handle_when_stopped_false() {
    let estate = Estate::new(json!({}));
    let register = estate.duty.register();
    let mut rec = register.get_map(SEAT).unwrap().unwrap();
    rec.insert("handle".into(), json!("pane_stale_closed"));
    rec.insert("pane_host".into(), json!("headless"));
    record::put_map(&register, SEAT, &mut rec).unwrap();

    let now = record::now_epoch();
    let until = now + 3600.0;
    let derived = rest::mark(&estate.global, SEAT, "walled until reset", walldoor::BY, walldoor::ROLE, Some(until), now + 1.0).unwrap();
    fs::write(estate.global.join(".state").join(walldoor::RECORD), json!({
        SEAT: {
            "until": until,
            "since": now - 120.0,
            "rest_at": derived.at,
            "resume_at": until,
            "resumed": null,
            "released": null,
            "stopped": false,
            "rerouted": [],
            "source": "its error"
        }
    }).to_string()).unwrap();

    let pass = Pass::new();
    let lines = pass.tick(&estate, until + 1.0);
    let resumed = pass.resumed.borrow().clone();
    let entry = estate.entry().expect("closed entry");
    assert_eq!(
        resumed.len(),
        1,
        "closed-pane seat with stale handle and stopped=false must fall through to resume(): lines={lines:?} entry={entry}"
    );
    assert_eq!(resumed[0].0, SEAT);
    let said = entry["resume_said"].as_str().unwrap_or("");
    assert!(
        said.contains("found no pane to type into, so it was resumed instead"),
        "expected paneless resume fallback, got: {said:?} (lines={lines:?})"
    );
}

#[test]
fn a_dated_rest_the_owner_wrote_for_a_wall_brings_the_seat_back_at_its_date() {
    let estate = Estate::new(json!({}));
    assert_eq!(estate.rest(&["--until", "2h", "--because", "used up for today"]).0, 0);
    let rested = estate.record();
    let until = rested.until.expect("a dated rest");
    assert_eq!((rested.role.as_deref(), rested.kind.as_deref()), (Some("owner"), None), "{rested:?}");
    let pass = Pass::new();
    pass.tick(&estate, until - 1.0);
    assert!(pass.resumed.borrow().is_empty(), "nothing before its date");
    assert!(estate.entry().is_some(), "the door holds it from its first pass, so a full account can end it early");
    let lines = pass.tick(&estate, until + 1.0);
    pass.tick(&estate, until + 60.0);
    assert_eq!(pass.resumed.borrow().len(), 1, "{lines:?}");
}

#[test]
fn a_later_rest_for_another_reason_over_a_wall_rest_is_no_wall_rest() {
    for first in [&["--until", "2h", "--because", "weekly limit for now"][..], &["--until", "2h", "--wall", "--because", "weekly limit for now"][..]] {
        let estate = Estate::new(json!({}));
        assert_eq!(estate.rest(first).0, 0);
        let until = estate.record().until.expect("a dated wall rest");
        let (rc, said) = estate.rest(&["--because", "on loan to another project"]);
        assert_eq!(rc, 0, "{said}");
        assert!(!said.contains("WALL rest") && estate.record().until.is_none(), "{first:?}: {said}");
        let pass = Pass::new();
        let lines = pass.tick(&estate, until + 1.0);
        assert!(pass.resumed.borrow().is_empty(), "{first:?}: the loan stays past the wall's end: {lines:?}");
        assert!(estate.record().ended.is_none(), "{lines:?}");

        let estate = Estate::new(json!({}));
        assert_eq!(estate.rest(first).0, 0);
        let rested = estate.record();
        let (rc, said) = estate.rest(&[]);
        assert_eq!(rc, 0, "{said}");
        assert_eq!(estate.record(), rested, "{first:?}: {said}");
        let pass = Pass::new();
        pass.tick(&estate, rested.until.expect("a dated wall rest") + 1.0);
        assert_eq!(pass.resumed.borrow().len(), 1, "{first:?}: the wall's end still brings it back");
    }
}

/// The two halves of one wall: the door stops the seat at it, and whoever's rest stands at its end brings it back, once. A
/// rest that says no reason keeps the wall's end and its one wake; one for another reason is that reason's, and nothing wakes it.
#[test]
fn a_seat_the_door_stopped_is_woken_once_at_its_reset_and_never_out_of_another_reasons_rest() {
    for (over, wakes) in [(None, 1), (Some(&[][..]), 1), (Some(&["--because", "on loan to another project"][..]), 0)] {
        let estate = Estate::new(json!({}));
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let page = json!({"uuid": "p-1", "at": now - 600.0, "error": "rate_limit", "text": "API Error: 429 You hit your weekly limit. Resets in 2 days"});
        let answer = Arc::new(std::sync::Mutex::new(walldoor::Answer::Not("no turn of its own ran".into())));
        let read = Arc::clone(&answer);
        let door = Door::new(&estate.global).with_answered(Arc::new(move |_, _, _| read.lock().unwrap().clone()));
        let (stops, resumes) = (Cell::new(0), Cell::new(0));
        let tick = |now: f64| {
            let stop = |_: &str, _: &str| { stops.set(stops.get() + 1); Ok(Said { ok: true, words: "stopped".into() }) };
            let resume = |_: &str, _: &str| { resumes.set(resumes.get() + 1); Ok(Said { ok: true, words: "resumed".into() }) };
            let (lanes, tickets) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None));
            let seams = Seams { lanes: &lanes, tickets: &tickets, stop: Some(&stop), resume: Some(&resume), waker: None, quiet: None, tell: &|_, _, _| {}, hands: None, page: None };
            estate.duty.wall_door_turn(&door, &seams, &|_| Some(page.clone()), &|_, _, _| Err("no meter".into()), now)
        };
        let lines = tick(now);
        assert_eq!((stops.get(), estate.entry().unwrap()["stopped"].clone()), (1, json!(true)), "{lines:?}");
        let until = estate.record().until.expect("the wall's end");
        if let Some(words) = over {
            let (rc, said) = estate.rest(words);
            assert_eq!(rc, 0, "{said}");
        }
        tick(until - 5.0);
        assert_eq!(resumes.get(), 0, "{over:?}: nothing before the reset");
        let lines = tick(until + 1.0);
        assert_eq!(resumes.get(), wakes, "{over:?}: {lines:?}");
        assert_eq!(estate.record().ended.is_some(), wakes == 1, "{over:?}: only the wall's own rest ends");
        tick(until + 60.0);
        *answer.lock().unwrap() = walldoor::Answer::Answered("a turn of its own".into());
        for later in [130.0, 300.0, 86_400.0] { tick(until + later); }
        assert_eq!((resumes.get(), stops.get()), (wakes, 1), "{over:?}: woken once, stopped once: {}", estate.entry().unwrap());
    }
}

#[test]
fn a_dated_hand_rest_for_a_used_up_account_ends_when_its_meter_reads_room_twice() {
    const DEVIN: &str = "Devin weekly paid quota used up; its own status now names the reset, 2026-12-27T08:00Z (Sun 12:00 AM PT), read 3:16 PM PT 12-24, instead of the estimate 19:30Z. Tier 2, comes back by itself then";
    let (at, until) = (1_798_155_141.464147_f64, 1_798_358_700.0_f64);
    let (empty, first, second) = ((0.0, 1_798_215_780.0), (100.0, 1_798_217_580.0), (100.0, 1_798_219_380.0));
    for (row, by, because, readings, back) in [
        ("the live case", "fleet-demokd-expert", DEVIN, vec![Some(empty), Some(first), Some(first), Some(second)], true),
        ("one good reading, read twice", "fleet-demokd-expert", DEVIN, vec![Some(empty), Some(first), Some(first)], false),
        ("an empty reading between two", "fleet-demokd-expert", DEVIN, vec![Some(empty), Some(first), Some((0.0, first.1 + 60.0)), Some(second)], false),
        ("never seen at its end", "fleet-demokd-expert", DEVIN, vec![Some(first), Some(second)], false),
        ("no reading", "fleet-demokd-expert", DEVIN, vec![Some(empty), None, None], false),
        ("on the owner's word", "owner-a", DEVIN, vec![Some(empty), Some(first), Some(second)], false),
        ("another reason", "lead-a", "stand-down: quiet by order until the review is read", vec![Some(empty), Some(first), Some(second)], false),
    ] {
        let estate = Estate::new(json!({"chat.owner_names": ["owner-a"]}));
        rest::mark(&estate.global, SEAT, because, by, "owner", Some(until), at).unwrap();
        let pass = Pass::new();
        let lines = pass.feed_meters(&estate, row, &readings, second.1);
        assert_eq!(pass.resumed.borrow().len(), usize::from(back), "{row}: {lines:?}");
        assert_eq!(estate.record().ended.is_some(), back, "{row}: {lines:?}");
        let told: Vec<String> = pass.told.borrow().iter().map(|t| t.0.clone()).filter(|t| t.contains("early resume requested")).collect();
        if back {
            assert!(pass.resumed.borrow()[0].1.contains("your meter reads 100 percent left"), "{:?}", pass.resumed.borrow());
            assert_eq!((told.len(), pass.setters.lock().unwrap().clone()), (1, vec![by.to_owned()]), "{told:?}");
            assert!(told[0].contains("100 percent left"), "{told:?}");
        } else {
            assert!(told.is_empty() && estate.record().until == Some(until), "{row}: the date stands: {told:?}");
        }
    }
    let estate = Estate::new(json!({"chat.owner_names": ["owner-a"]}));
    let (rc, said) = estate.rest_as("fleet-demokd-expert", &["--until", "2h", "--because", DEVIN]);
    assert_eq!(rc, 0, "{said}");
    let rested = estate.record();
    let until = rested.until.expect("a dated rest");
    let (empty, first) = ((0.0, until - 400.0), (100.0, until - 300.0));
    let lines = Pass::new().feed_meters(&estate, "the verb's live case", &[Some(empty), Some(first), Some(first), Some((100.0, until - 100.0))], until + 30.0);
    let ended = estate.record();
    assert!(ended.ended.is_some(), "the refilled meter ends the verb's dated rest early: {lines:?} {ended:?}");
    assert!(!rested.rest.contains_key(rest::ENDED_AT_WRITE), "a dated rest has its end already, so the pass must not pass it by: {rested:?} {said}");
}

#[test]
fn a_wall_door_rest_ends_early_when_its_meter_refills_and_stays_fail_closed() {
    let (at, until) = (1_798_155_141.0_f64, 1_798_358_700.0_f64);
    let (empty, first, second) = ((0.0, 1_798_215_780.0), (100.0, 1_798_217_580.0), (100.0, 1_798_219_380.0));
    for (row, watch_only, hands_on, pooled, replace_owner, readings, back) in [
        ("wall-door stopped seat refills", false, true, false, false, vec![Some(empty), Some(first), Some(first), Some(second)], true),
        ("wall-door watch-only seat refills", true, true, false, false, vec![Some(empty), Some(first), Some(second)], true),
        ("wall-door seat with unreadable meter stays", false, true, false, false, vec![Some(empty), None, None], false),
        ("wall-door seat with one room reading read twice stays", false, true, false, false, vec![Some(empty), Some(first), Some(first)], false),
        ("wall-door seat never seen empty stays", false, true, false, false, vec![Some(first), Some(second)], false),
        ("wall-door pooled seat stays for pool_end/moved_off", false, true, true, false, vec![Some(empty), Some(first), Some(second)], false),
        ("wall-door rest replaced by owner pause stays", false, true, false, true, vec![Some(empty), Some(first), Some(second)], false),
    ] {
        let estate = Estate::new(json!({"seats.wall_rest_resume": hands_on, "chat.owner_names": ["owner-a"]}));
        let door = Door::new(&estate.global);
        let (lanes, tickets, tell) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None), |_: &str, _: &str, _: &str| {});
        let stop = |_: &str, _: &str| Ok(Said { ok: true, words: "stopped".into() });
        let wall = walldoor::Wall { until, reading: "Your usage quota has been exhausted.", since: at, meter: &|| Ok(until), login: None, refused_at: None };
        if watch_only {
            let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: None, quiet: None, tell: &tell, hands: None, page: None };
            door.enter_pane(&seams, SEAT, &wall, at, Some("daily|1798358700"));
        } else {
            let seams = Seams { lanes: &lanes, tickets: &tickets, stop: Some(&stop), resume: None, waker: None, quiet: None, tell: &tell, hands: None, page: None };
            door.enter(&seams, SEAT, &wall, at);
        }
        if pooled {
            let path = estate.global.join(".state").join(walldoor::RECORD);
            let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            doc[SEAT]["pooled"] = json!(true);
            fs::write(&path, doc.to_string()).unwrap();
        }
        if replace_owner {
            rest::mark(&estate.global, SEAT, "paused by owner", "owner-a", "owner", None, at + 60.0).unwrap();
        }
        let pass = Pass::new();
        let lines = pass.feed_meters(&estate, row, &readings, second.1);
        assert_eq!(pass.resumed.borrow().len(), usize::from(back), "{row}: {lines:?}");
        assert!(pass.setters.lock().unwrap().is_empty(), "{row}: wall-door rest has no hand setter: {:?}", pass.setters.lock().unwrap());
        let told: Vec<String> = pass.told.borrow().iter().map(|t| t.0.clone()).filter(|t| t.contains("early resume requested")).collect();
        if back {
            assert!(estate.record().ended.is_some(), "{row}: rest ended: {lines:?}");
            let first_line = &pass.resumed.borrow()[0].1;
            assert!(first_line.contains("your meter reads 100 percent left"), "{row}: {first_line}");
            assert_eq!(first_line.contains("Monitors and background commands ended"), !watch_only, "{row}: {first_line}");
            assert_eq!(told.len(), 1, "{row}: lead gets one line: {told:?}");
            assert!(told[0].contains("100 percent left"), "{row}: {told:?}");
            let resumed_at = estate.entry().expect("entry")["resumed"].as_f64().expect("resumed");
            let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: None, quiet: None, tell: &tell, hands: None, page: None };
            assert!(door.enter(&seams, SEAT, &wall, resumed_at + 60.0).contains("not rested again"), "{row}: old refusal must not re-enter");
            let next = walldoor::Wall { until, reading: "new refusal after refill", since: resumed_at + 120.0, meter: &|| Ok(until), login: None, refused_at: None };
            assert!(door.enter(&seams, SEAT, &next, resumed_at + 120.0).contains("is RESTING until"), "{row}: new refusal with same reset must enter");
            assert!(estate.record().ended.is_none(), "{row}: new rest must stand");
        } else {
            assert!(told.is_empty(), "{row}: must not tell lead: {told:?}");
            if replace_owner {
                assert_eq!((estate.record().by.as_str(), estate.record().until), ("owner-a", None), "{row}");
            } else {
                assert!(estate.record().ended.is_none() && estate.record().until == Some(until), "{row}: date stands");
            }
        }
    }
}

/// danger: reached-people: without this the weekly list asks the setter what ends a test agent that is already over.
#[test]
fn a_close_on_a_test_seat_writes_that_end_itself() {
    let estate = Estate::new(json!({}));
    // Mark the seat a test seat (role: "test").
    let mut rec = estate.duty.register().get_map(SEAT).ok().flatten().unwrap_or_default();
    rec.insert("role".into(), json!("test"));
    record::put_map(&estate.duty.register(), SEAT, &mut rec).unwrap();
    let (rc, said) = estate.seat_as("lead-a", "close", &["--because", "consolidating", "--force"]);
    assert_eq!(rc, 0, "{said}");
    let rest = estate.record();
    assert_eq!(rest.rest.get("ends").and_then(Value::as_str), Some("over, a test agent"), "the close writes the test seat's end: {rest:?} {said}");
}

/// danger: reached-people: without this a close over a closed agent writes a new rest whose end is gone, and the weekly
/// list asks what ends it again.
#[test]
fn a_second_close_keeps_the_end_that_stands() {
    let estate = Estate::new(json!({}));
    // Rest it with an end (the setter's words).
    let (rc, said) = estate.rest_as("lead-a", &["--ends", "when the review lands"]);
    assert_eq!(rc, 0, "{said}");
    assert_eq!(estate.record().rest.get("ends").and_then(Value::as_str), Some("when the review lands"), "{said}");
    // A second close: the new rest keeps the standing end.
    let (rc, said) = estate.seat_as("lead-a", "close", &["--because", "consolidating", "--force"]);
    assert_eq!(rc, 0, "{said}");
    let rest = estate.record();
    assert_eq!(rest.rest.get("ends").and_then(Value::as_str), Some("when the review lands"), "the second close keeps the end: {rest:?} {said}");
}
