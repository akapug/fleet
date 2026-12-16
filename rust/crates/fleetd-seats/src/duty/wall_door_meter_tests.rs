//! The wall door rests a seat until its own pool's metered reset, not the page's rounded wait (task/13834 item 3). Each
//! tooth drives the door's own pass, `SeatsDuty::wall_door_turn`, with a recorded error page and a bound meter.
//!
//! THE INCIDENT (12-15): a seat at its weekly limit read "resets in 2 days" and was rested until 12-16T00:15Z. Its pool's
//! meter named 12-15T08:43Z, and the pool refilled then: fifteen hours lost but for a person who looked.
use super::*;
use crate::wake::{read, rest, Reader};
use crate::walldoor::{self, Door, Seams};
use std::cell::{Cell, RefCell};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

const SEAT: &str = "walled-seat";
const PAGE: &str = "API Error: 429 You hit your weekly limit. Resets in 2 days";
const GRACE: f64 = 60.0;

fn at(stamp: &str) -> f64 { crate::health::rfc3339(stamp).unwrap() }
/// When the page ended the seat's turn, the end its two days state, and the reset its pool's meter names.
fn ended() -> f64 { at("2026-12-14T00:15:10Z") }
fn stated() -> f64 { at("2026-12-16T00:15:10Z") }
fn metered() -> f64 { at("2026-12-15T08:43:00Z") }

struct Estate {
    root: PathBuf,
    global: PathBuf,
    duty: SeatsDuty,
    /// The newest error page: (when, its words). None: no error page is the seat's newest ending.
    page: RefCell<Option<(f64, String)>>,
    /// What the meter answers, and each (cli, window) it was asked for.
    meter: RefCell<Result<f64, String>>,
    asked: RefCell<Vec<(String, String)>>,
    told: RefCell<Vec<String>>,
    looks: Cell<u32>,
}

impl Drop for Estate {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

impl Estate {
    fn new(record: Value) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("gen5-wall-meter-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = global.join("front");
        for dir in [state.join("seats"), root.join("proc")] { fs::create_dir_all(dir).unwrap(); }
        fs::write(global.join("settings.json"), "{}").unwrap();
        let duty = SeatsDuty::new(&global, &state, None)
            .with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(vec![])));
        let mut rec = record.as_object().unwrap().clone();
        rec.extend([("v".to_owned(), json!(2)), ("seat".to_owned(), json!(SEAT)), ("worktree".to_owned(), json!("/w"))]);
        record::put_map(&duty.register(), SEAT, &mut rec).unwrap();
        Estate {
            root, global, duty, page: RefCell::new(Some((ended(), PAGE.to_owned()))), meter: RefCell::new(Ok(metered())),
            asked: RefCell::default(), told: RefCell::default(), looks: Cell::new(0),
        }
    }

    /// A Grok seat on this host's own login, its launch line the catalog's.
    fn grok() -> Self { Self::new(json!({"harness": "vendor-cli", "cli": "grok"})) }

    /// One pass of the door at `now`.
    fn look(&self, now: f64) -> Vec<String> {
        self.looks.set(self.looks.get() + 1);
        let (lanes, tickets) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None));
        let tell = |_: &str, text: &str, _: &str| self.told.borrow_mut().push(text.to_owned());
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: None, quiet: None, tell: &tell };
        let ending = |_: &Map<String, Value>| self.page.borrow().as_ref().map(|(at, text)| json!({"uuid": format!("p-{at}"), "at": at, "error": "rate_limit", "text": text}));
        let meter = |cli: &str, window: &str, _: f64| {
            self.asked.borrow_mut().push((cli.to_owned(), window.to_owned()));
            self.meter.borrow().clone()
        };
        self.duty.wall_door_turn(&Door::new(&self.global), &seams, &ending, &meter, now)
    }

    fn rest(&self) -> rest::RestRecord {
        match read::rest_record(&self.global, SEAT) {
            Reader::Read(r) => r,
            other => panic!("the wall door's rest does not read: {other:?}"),
        }
    }
    fn bytes(&self) -> Vec<u8> { fs::read(crate::lifecycle::rest_path(&self.global, SEAT)).unwrap() }
    fn entry(&self) -> Value { Value::Object(Door::new(&self.global).held().unwrap())[SEAT].clone() }
}

#[test]
fn a_weekly_rest_ends_at_the_pools_metered_reset_not_the_pages_rounded_wait() {
    let e = Estate::grok();
    e.look(ended() + 600.0);
    let rest = e.rest();
    assert_eq!((rest.by.as_str(), rest.until), (walldoor::BY, Some(metered() + GRACE)), "{}", rest.because);
    assert_eq!(e.asked.borrow().as_slice(), [("grok".to_owned(), "weekly".to_owned())], "the seat's own CLI and the page's own window");
    assert!(rest.because.contains("by its pool's meter") && rest.because.contains("2026-12-15T08:44:00Z"), "which was used: {}", rest.because);
    assert!(rest.because.contains("2026-12-16T00:15:10Z"), "what the page said: {}", rest.because);
    assert!(e.told.borrow().iter().any(|t| t.contains("RESTING until 2026-12-15T08:44:00Z")), "{:?}", e.told.borrow());
    assert_eq!(e.entry()["resume_at"], json!(metered() + GRACE), "the door resumes it at the rest's end: {}", e.entry());
}

/// Every look at one page is one wall, whatever the meter says by then: a few seconds' jitter, or nothing.
#[test]
fn a_later_look_at_the_same_wall_neither_rests_it_twice_nor_moves_its_date() {
    for later in [Ok(metered() + 7.0), Ok(metered() - 7.0), Err("the meter went unread".to_owned())] {
        let e = Estate::grok();
        e.look(ended() + 600.0);
        let (bytes, told) = (e.bytes(), e.told.borrow().len());
        *e.meter.borrow_mut() = later.clone();
        e.look(ended() + 660.0);
        assert_eq!((e.bytes(), e.told.borrow().len()), (bytes.clone(), told), "{later:?}");
        // The door itself, asked again for that wall, as a look that read the seat as not resting asks it.
        fs::remove_file(crate::lifecycle::rest_path(&e.global, SEAT)).unwrap();
        let lines = e.look(ended() + 720.0);
        assert!(lines.iter().any(|l| l.contains("already holds")), "{later:?}: {lines:?}");
        assert!(matches!(read::rest_record(&e.global, SEAT), Reader::Absent), "{later:?}: no second rest");
        assert_eq!(e.entry()["resume_at"], json!(metered() + GRACE), "{later:?}: the date stands");
        assert_eq!((e.asked.borrow().len(), e.told.borrow().len()), (1, told), "{later:?}: the meter is asked once a wall");
    }
}

/// The page is still the seat's newest ending when its rest ends, and its two days are still ahead.
#[test]
fn the_look_that_ends_the_rest_at_the_meters_reset_does_not_rest_it_again() {
    let e = Estate::grok();
    e.look(ended() + 600.0);
    *e.meter.borrow_mut() = Err("its weekly reset has passed".into());
    let end = metered() + GRACE;
    e.look(end - 1.0);
    assert!(!rest::over(&e.rest(), end - 1.0), "it rests until the date");
    let rested = e.bytes();
    let lines = e.look(end + 1.0);
    assert!(lines.iter().any(|l| l.contains("wall door typed its first line")), "{lines:?}");
    for now in [end + 1.0, end + 61.0, end + 3600.0] {
        let lines = e.look(now);
        assert!(rest::over(&e.rest(), now) && e.bytes() == rested, "at {now} it is not rested again: {lines:?} {:?}", e.rest());
    }
    assert!(e.entry()["resumed"].is_number(), "{}", e.entry());
    let Value::Object(entry) = e.entry() else { panic!("an entry") };
    let line = Door::first_line(&entry);
    assert!(line.contains("walled until 2026-12-15T08:44:00Z by your pool's meter"), "{line}");
    assert!(e.told.borrow().iter().any(|t| t.contains("wall passed at 2026-12-15T08:44:00Z")), "{:?}", e.told.borrow());
}

#[test]
fn a_rest_a_hand_ended_early_is_not_written_again_for_a_meter_seconds_apart() {
    let e = Estate::grok();
    e.look(ended() + 600.0);
    let was = e.rest();
    rest::end(&e.global, SEAT, "lead-a", "owner", None, ended() + 700.0).unwrap();
    Door::new(&e.global).release(SEAT, was.at, "lead-a ended its rest early", ended() + 700.0).unwrap();
    for later in [Ok(metered() + 7.0), Err("the meter went unread".to_owned())] {
        *e.meter.borrow_mut() = later;
        let lines = e.look(ended() + 760.0);
        assert!(e.rest().ended.is_some(), "{lines:?}");
    }
    // A later page is a new wall, and is rested until the meter's date again.
    *e.meter.borrow_mut() = Ok(metered());
    *e.page.borrow_mut() = Some((ended() + 1800.0, PAGE.to_owned()));
    e.look(ended() + 2400.0);
    assert_eq!((e.rest().ended, e.rest().until), (None, Some(metered() + GRACE)));
}

#[test]
fn a_meter_that_names_no_reset_to_come_keeps_the_stated_wait_and_says_why() {
    for (case, meter, why) in [
        ("unread", Err("pane host reading stale".to_owned()), "pane host reading stale"),
        ("already past", Ok(ended() - 3600.0), "has passed"),
        ("no number", Ok(f64::NAN), "has passed"),
    ] {
        let e = Estate::grok();
        *e.meter.borrow_mut() = meter;
        e.look(ended() + 600.0);
        let rest = e.rest();
        assert_eq!(rest.until, Some(stated()), "{case}: {}", rest.because);
        assert!(rest.because.starts_with("walled until 2026-12-16T00:15:10Z by its error's stated wait"), "{case}: {}", rest.because);
        assert!(rest.because.contains(why), "{case}: {}", rest.because);
        let Value::Object(entry) = e.entry() else { panic!("an entry") };
        assert!(Door::first_line(&entry).contains("walled until 2026-12-16T00:15:10Z by your error's stated wait"));
    }
}

#[test]
fn a_page_that_names_no_one_window_keeps_the_stated_wait_and_asks_no_meter() {
    for page in ["API Error: 429 usage limit reached. Resets in 2 days", "API Error: 429 your 5-hour or weekly limit. Resets in 2 days"] {
        let e = Estate::grok();
        *e.page.borrow_mut() = Some((ended(), page.to_owned()));
        e.look(ended() + 600.0);
        assert_eq!(e.rest().until, Some(stated()), "{page}");
        assert!(e.asked.borrow().is_empty() && e.rest().because.contains("names no one window"), "{page}: {}", e.rest().because);
    }
    for (text, window) in [
        ("You hit your weekly limit. Resets in 5 hours", Some("weekly")), ("Weekly usage limit reached", Some("weekly")),
        ("Your 5-hour limit", Some("5h")), ("daily limit", Some("daily")), ("MONTHLY cap", Some("monthly")),
        ("[Weekly/Monthly Limit Exhausted]", None), ("resets in 5 hours", None), ("biweekly", None), ("", None),
    ] {
        assert_eq!(crate::health::named_window(text), window, "{text:?}");
    }
}

#[test]
fn a_seat_not_proven_on_this_hosts_login_keeps_the_stated_wait_and_asks_no_meter() {
    let line = |cmd: &str| json!({"harness": "vendor-cli", "cli": "grok", "agent_cmd": cmd});
    for (case, record) in [
        ("another node", json!({"harness": "vendor-cli", "cli": "grok", "node": "node-a"})),
        ("its own credential home", json!({"harness": "vendor-cli", "cli": "grok", "cred_home": "/h/b"})),
        ("its own home", line("cd /w && HOME=/h/b exec grok --model m")),
        ("an exported home", line("export HOME=\"/h/b\" && cd /w && exec grok --model m")),
        ("a home set with no space before it", line("(cd /w;HOME=/h/b exec grok --model m)")),
        ("a key", line("cd /w && env XAI_API_KEY=k grok --model m")),
        ("no vendor CLI", json!({"harness": "claude-proxy"})),
    ] {
        let e = Estate::new(record);
        e.look(ended() + 600.0);
        assert_eq!(e.rest().until, Some(stated()), "{case}: {}", e.rest().because);
        assert!(e.asked.borrow().is_empty(), "{case}: {:?}", e.asked.borrow());
    }
}
