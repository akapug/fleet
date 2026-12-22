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
    fn rest(&self, words: &[&str]) -> (i64, String) {
        let all = [&["seat", "rest", SEAT][..], words].concat();
        let req = json!({"op": WORDS_OP, "words": all});
        let caller = json!({"name": "lead-a", "capabilities": ["seats.manage"]});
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
struct Pass { spent: Cell<Option<f64>>, resumed: RefCell<Vec<(String, String)>>, told: RefCell<Vec<(String, String)>> }

impl Pass {
    fn new() -> Self { Pass { spent: Cell::new(None), resumed: RefCell::default(), told: RefCell::default() } }

    fn tick(&self, estate: &Estate, now: f64) -> Vec<String> {
        let resume = |seat: &str, line: &str| {
            self.resumed.borrow_mut().push((seat.to_owned(), line.to_owned()));
            Ok(Said { ok: true, words: format!("fleet seat resume: {seat} resumed") })
        };
        let tell = |_: &str, text: &str, key: &str| self.told.borrow_mut().push((text.to_owned(), key.to_owned()));
        let (lanes, tickets) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None));
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: Some(&resume), waker: None, quiet: None, tell: &tell, hands: None };
        let meter = |cli: &str, window: &str, _: f64| -> Result<f64, String> {
            assert_eq!(cli, "devin", "the meter is asked for the login the seat's CLI draws");
            match (window, self.spent.get()) {
                ("daily", Some(reset)) => Ok(reset),
                _ => Err(format!("its {window} window reads 40% used")),
            }
        };
        estate.duty.wall_door_turn(&Door::new(&estate.global), &seams, &|_| None, &meter, now)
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
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: Some(&resume), waker: None, quiet: None, tell: &tell, hands: Some(&hands) };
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
    for hands in [false, true] {
        let estate = Estate::new(json!({"seats.wall_rest_resume": hands}));
        let session = "sess-ran-past";
        let register = estate.duty.register();
        let mut rec = register.get_map(SEAT).unwrap().expect("the seat's record");
        rec.insert("session".into(), json!(session));
        record::put_map(&register, SEAT, &mut rec).unwrap();
        let (at, until) = (1_797_774_679.0, 1_797_811_236.0);
        let because = "walled until 2026-12-21T00:00:36Z by its error's stated wait (its pool's meter: no login on this host)";
        let rested = rest::mark(&estate.global, SEAT, because, walldoor::BY, walldoor::ROLE, Some(until), at).unwrap();
        fs::write(estate.global.join(".state").join(walldoor::RECORD), json!({SEAT: {
            "until": until, "since": at - 43.0, "rest_at": at, "resume_at": until, "resumed": until + 24.0, "released": null,
            "stopped": false, "rerouted": [], "source": "its error"}}).to_string()).unwrap();
        let hooks = crate::gather::counters_path(&estate.global, session);
        fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        let pass = Pass::new();
        if !hands {
            fs::write(&hooks, json!({"call-at": until - 100.0, "turn-ended-at": until - 90.0}).to_string()).unwrap();
            let lines = pass.tick(&estate, until + 600.0);
            assert_eq!(estate.record(), rested, "a seat that has not run since its wall's end keeps its rest: {lines:?}");
        }
        fs::write(&hooks, json!({"call-at": until + 300.0, "turn-opened-at": until + 290.0}).to_string()).unwrap();
        let lines = pass.tick(&estate, until + 600.0);
        let ended = estate.record().ended.unwrap_or_else(|| panic!("hands {hands}: a wall rest its seat ran past is ended: {lines:?}"));
        assert_eq!(ended.by, walldoor::BY, "hands {hands}");
        let why = ended.because.clone().unwrap_or_default();
        assert!(why.starts_with("wall over: its own hooks saw it run at"), "hands {hands}: {why}");
        assert!(pass.resumed.borrow().is_empty(), "hands {hands}: a seat that already ran is not resumed: {:?}", pass.resumed.borrow());
        let entry = estate.entry().expect("its entry");
        assert!(entry["released"].is_number() && entry["release_why"].as_str() == Some(why.as_str()), "hands {hands}: {entry}");
        assert!(lines.iter().any(|l| l.contains("ended its wall rest")), "hands {hands}: {lines:?}");
        let after = estate.record();
        assert!(pass.tick(&estate, until + 900.0).iter().all(|l| !l.contains("wall rest")));
        assert_eq!(estate.record(), after, "hands {hands}: a closed rest is not written again");
    }
}

/// A rest a person ordered (role `owner`) is never ended by its seat's run, even a wall's past its date with a call after it.
/// (With `seats.wall_rest_resume` on, a hand's wall rest is the door's to resume at its date: hand_wall's other teeth.)
#[test]
fn an_owner_rest_its_seat_ran_past_is_never_touched() {
    let estate = Estate::new(json!({"seats.wall_rest_resume": false}));
    let register = estate.duty.register();
    let mut rec = register.get_map(SEAT).unwrap().expect("the seat's record");
    rec.insert("session".into(), json!("sess-owner"));
    record::put_map(&register, SEAT, &mut rec).unwrap();
    let (at, until) = (1_797_774_679.0, 1_797_811_236.0);
    let rested = rest::mark(&estate.global, SEAT, "walled: the owner pauses it until the reset", "owner-a", "owner", Some(until), at).unwrap();
    let hooks = crate::gather::counters_path(&estate.global, "sess-owner");
    fs::create_dir_all(hooks.parent().unwrap()).unwrap();
    fs::write(&hooks, json!({"call-at": until + 300.0}).to_string()).unwrap();
    let lines = Pass::new().tick(&estate, until + 600.0);
    assert_eq!(estate.record(), rested, "an owner's rest is the owner's to end: {lines:?}");
}
