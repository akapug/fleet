//! THE INCIDENT: a rest was ended while the seat's pane stood on its CLI's own page, where Enter picks an option,
//! so the next typed wake could have pressed it; and the wall door's "RESTING until <date>" row stayed in the
//! seat's inbox, so the seat read it after the rest was over and rested again by itself.
use super::*;
use crate::cliprompt::tests::{CLAUDE_ACCOUNT, CLAUDE_BOX};
use crate::host::{Draft, HostError, Pane, PaneHost, Start};
use crate::wake::{read, rest, Reader};
use crate::walldoor::{self, Door, Seams, Wall};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SEAT: &str = "walled-seat";
const PANE: &str = "term_1";

/// One pane: its screen (None: it does not read), whether it lives, and every key typed into it.
struct Pty { screen: Option<String>, live: bool, writes: Vec<String> }

#[derive(Clone)]
struct Panes(Arc<Mutex<Pty>>);
impl PaneHost for Panes {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> {
        Ok(vec![Pane { handle: PANE.into(), alive: self.0.lock().unwrap().live, ..Pane::default() }])
    }
    fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no start") }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> {
        self.0.lock().unwrap().screen.clone().ok_or_else(|| HostError::unreadable("the fixture pane does not read"))
    }
    fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
    fn draft(&self, _: &str) -> Option<Draft> { None }
    fn send(&self, _: &str, text: &str, _: bool) -> Result<(), HostError> {
        self.0.lock().unwrap().writes.push(text.to_owned());
        Ok(())
    }
}

struct NoRoster;
impl fleetd_infra::duty::Roster for NoRoster {
    fn known(&self, _: &str) -> Option<bool> { Some(false) }
}

/// (to, text, key) of each row posted.
type Rows = Arc<Mutex<Vec<(String, String, String)>>>;

struct Estate { root: PathBuf, global: PathBuf, duty: SeatsDuty, pty: Arc<Mutex<Pty>>, rows: Rows, post_fails: Arc<AtomicBool> }

impl Drop for Estate {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

impl Estate {
    /// `SEAT` with its pane showing `screen`, and a chat door that records each row (or refuses it: `post_fails`).
    fn new(screen: Option<&str>) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-rest-end-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = global.join("front");
        for dir in [state.join("seats"), root.join("proc")] { fs::create_dir_all(dir).unwrap(); }
        // No Orca of the box the test runs on: the wall door binds a pane waker when `seats.orca_exe` is found, so its
        // tick read a node with Orca installed one way and a node without it another.
        fs::write(global.join("settings.json"), r#"{"seats.orca_exe": "/nonexistent/orca"}"#).unwrap();
        let pty = Arc::new(Mutex::new(Pty { screen: screen.map(str::to_owned), live: true, writes: vec![] }));
        let rows: Rows = Arc::default();
        let post_fails = Arc::new(AtomicBool::new(false));
        let (host, posted, fails) = (Panes(Arc::clone(&pty)), Arc::clone(&rows), Arc::clone(&post_fails));
        let mut duty = SeatsDuty::new(&global, &state, None)
            .with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(vec![])))
            .with_seat_tell(Arc::new(move |to: &str, text: &str, key: &str| {
                if fails.load(Ordering::SeqCst) { return Err("the fixture chat store refused".to_owned()); }
                posted.lock().unwrap().push((to.into(), text.into(), key.into()));
                Ok(())
            }));
        duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(host.clone()) as Box<dyn PaneHost>)));
        let mut rec = json!({"v": 2, "seat": SEAT, "harness": "claude-native", "pane_host": "orca", "handle": PANE});
        record::put_map(&duty.register(), SEAT, rec.as_object_mut().unwrap()).unwrap();
        Estate { root, global, duty, pty, rows, post_fails }
    }

    fn end(&self, words: &[&str]) -> (i64, String) {
        let all = [&["seat", "rest", SEAT, "--end"][..], words].concat();
        let req = json!({"op": WORDS_OP, "words": all});
        let caller = json!({"name": "lead-a", "capabilities": ["seats.manage"]});
        let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) };
        let ans = self.duty.call(&call).expect("SeatsDuty::call answered");
        let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
            .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        (ans["rc"].as_i64().unwrap_or(-1), text)
    }

    /// A rest a person set, with the note it leaves the seat.
    fn rest_by_hand(&self) {
        let now = record::now_epoch();
        rest::mark(&self.global, SEAT, "a pause", "lead-a", "owner", None, now).unwrap();
        crate::notes::leave_rest(&self.global, SEAT, "lead-a", "a pause", now).unwrap();
    }

    /// The wall door rests the seat until `until`, through its own door. -> what it said.
    fn walled(&self, until: f64) -> String {
        let wall = Wall { until, reading: "walled", since: until - 7200.0, meter: &|| Err("no meter is bound here".into()), login: None };
        seams(|s| Door::new(&self.global).enter(s, SEAT, &wall, record::now_epoch()))
    }

    fn record_bytes(&self) -> Vec<u8> { fs::read(crate::lifecycle::rest_path(&self.global, SEAT)).unwrap() }
    fn resting(&self) -> bool {
        match read::rest_record(&self.global, SEAT) {
            Reader::Read(r) => !rest::over(&r, record::now_epoch()),
            other => panic!("the rest record does not read: {other:?}"),
        }
    }
    fn entry(&self) -> Value { Value::Object(Door::new(&self.global).held().unwrap())[SEAT].clone() }
    fn rows(&self) -> Vec<(String, String, String)> { self.rows.lock().unwrap().clone() }
    fn writes(&self) -> Vec<String> { self.pty.lock().unwrap().writes.clone() }
}

/// The wall door's seams with no lane, no ticket and no waker; its own pages go nowhere.
fn seams<T>(f: impl FnOnce(&Seams<'_>) -> T) -> T {
    let (lanes, tickets, tell) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None), |_: &str, _: &str, _: &str| {});
    f(&Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: None, quiet: None, tell: &tell, hands: None })
}

fn ahead() -> f64 { (record::now_epoch() + 7200.0).floor() }

#[test]
fn a_rest_is_not_ended_while_the_pane_is_at_its_clis_own_page() {
    for walled in [false, true] {
        let e = Estate::new(Some(CLAUDE_ACCOUNT));
        if walled { e.walled(ahead()); } else { e.rest_by_hand(); }
        let (before, notes) = (e.record_bytes(), crate::notes::peek(&e.global, SEAT).unwrap());
        let (rc, text) = e.end(&["--because", "the meter reset"]);
        assert_eq!(e.record_bytes(), before, "the rest record is byte-identical: {text}");
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("This session belongs to another account"), "it names the question: {text}");
        for way in ["fleet seat stop walled-seat", "fleet seat rest walled-seat --end", "fleet seat resume walled-seat"] {
            assert!(text.contains(way), "it names the way on, {way}: {text}");
        }
        assert_eq!(crate::notes::peek(&e.global, SEAT).unwrap(), notes, "the seat's unread note stays");
        assert!(e.writes().is_empty() && e.rows().is_empty(), "nothing is typed and nothing is posted: {:?} {:?}", e.writes(), e.rows());
        if walled { assert!(e.entry()["released"].is_null(), "the wall door still holds it: {}", e.entry()); }
    }
}

#[test]
fn a_rest_ends_as_before_at_the_input_box() {
    let e = Estate::new(Some(CLAUDE_BOX));
    e.rest_by_hand();
    assert_eq!(e.end(&[]), (0, "walled-seat: rest ended".to_owned()));
    assert!(!e.resting());
    // No rest stands now, so nothing is read and the answer is the old one, whatever the pane shows.
    e.pty.lock().unwrap().screen = Some(CLAUDE_ACCOUNT.into());
    assert_eq!(e.end(&[]), (0, "walled-seat: not resting".to_owned()));
    assert!(e.writes().is_empty());
}

#[test]
fn a_pane_that_does_not_read_never_holds_the_rest_and_the_answer_says_so() {
    let unread = Estate::new(None);
    // A pane its host lists as gone still shows its last screen: no wake types there.
    let gone = Estate::new(Some(CLAUDE_ACCOUNT));
    gone.pty.lock().unwrap().live = false;
    let none = Estate::new(Some(CLAUDE_ACCOUNT));
    let mut rec = none.duty.register().get_map(SEAT).unwrap().unwrap();
    rec.remove("handle");
    record::put_map(&none.duty.register(), SEAT, &mut rec).unwrap();
    for (case, e) in [("unread", unread), ("gone", gone), ("no pane", none)] {
        e.rest_by_hand();
        let (rc, text) = e.end(&[]);
        assert_eq!(rc, 0, "{case}: {text}");
        assert!(!e.resting(), "{case}: the rest ends");
        assert!(text.starts_with("walled-seat: rest ended\n") && text.contains("walled-seat's pane was not read"), "{case}: {text}");
    }
}

#[test]
fn the_wall_doors_own_tick_ends_its_rest_whatever_the_pane_shows() {
    let e = Estate::new(Some(CLAUDE_ACCOUNT));
    // The door asks the machine for its pane host; this one names none, so no node's own host answers for the fixture. (With a
    // host and no live CLI the door resumes the seat instead: hand_wall_tests.)
    fs::write(e.global.join("settings.json"), json!({"seats.pane_host": "none"}).to_string()).unwrap();
    let until = ahead();
    e.walled(until);
    let lines = seams(|s| e.duty.wall_door_turn(&Door::new(&e.global), s, &|_| None, &|_, _, _| Err("no meter is bound here".into()), until + 1.0));
    let Reader::Read(held) = read::rest_record(&e.global, SEAT) else { panic!("the rest record reads") };
    assert!(held.by == walldoor::BY && rest::over(&held, until + 1.0), "{held:?}");
    assert!(lines.iter().any(|l| l.starts_with("walled-seat: wall door did not type")), "{lines:?}");
    assert!(e.entry()["resumed"].is_null() && e.entry()["released"].is_null() && e.entry()["resume_tries"] == json!(1), "nothing was typed, so its turn is still owed: {}", e.entry());
    assert!(e.rows().is_empty() && e.writes().is_empty(), "the tick says what it always said");
}

#[test]
fn ending_a_wall_door_rest_tells_the_seat_once_and_releases_the_door() {
    let e = Estate::new(Some(CLAUDE_BOX));
    let until = ahead();
    e.walled(until);
    let (rc, text) = e.end(&["--because", "the meter reset early"]);
    assert_eq!(rc, 0, "{text}");
    let rows = e.rows();
    assert_eq!(rows.len(), 1, "one row: {rows:?}");
    let (to, said, key) = &rows[0];
    assert_eq!(to, SEAT, "to the seat itself");
    assert!(said.contains("no longer applies") && said.contains(&rest::epoch_ts(until)), "it names the notice it takes back: {said}");
    assert!(said.contains("lead-a") && said.contains("the meter reset early"), "who ended it and why: {said}");
    assert!(key.starts_with("bones/wall-door/walled-seat@") && key.ends_with("/ended"), "{key}");
    assert!(!e.entry()["released"].is_null(), "the door's entry is released: {}", e.entry());
    assert!(e.entry()["release_why"].as_str().is_some_and(|w| w.contains("lead-a")), "{}", e.entry());

    assert_eq!(e.end(&[]).1, "walled-seat: not resting");
    assert_eq!(e.rows().len(), 1, "twice posts one");
    // The door's next look meets the same wall: the rest a person ended is not written again.
    let again = e.walled(until);
    assert!(!e.resting(), "{again}");
    // A later wall is a new one.
    e.walled(until + 3600.0);
    assert!(e.resting() && e.entry()["released"].is_null(), "{}", e.entry());
}

#[test]
fn ending_a_rest_a_person_set_posts_nothing() {
    let e = Estate::new(Some(CLAUDE_BOX));
    e.rest_by_hand();
    assert_eq!(e.end(&[]).0, 0);
    // A person's rest written over the wall door's is the person's.
    e.walled(ahead());
    e.rest_by_hand();
    assert_eq!(e.end(&[]).0, 0);
    assert!(!e.resting());
    assert_eq!(e.rows(), vec![]);
}

#[test]
fn a_row_that_does_not_post_still_ends_the_rest_and_the_answer_says_the_seat_was_not_told() {
    let e = Estate::new(Some(CLAUDE_BOX));
    e.walled(ahead());
    e.post_fails.store(true, Ordering::SeqCst);
    let (rc, text) = e.end(&["--because", "the meter reset early"]);
    assert_eq!(rc, 0, "{text}");
    assert!(!e.resting());
    assert!(text.contains("walled-seat was NOT told") && text.contains("the fixture chat store refused"), "{text}");
    assert!(!e.entry()["released"].is_null(), "{}", e.entry());
}
