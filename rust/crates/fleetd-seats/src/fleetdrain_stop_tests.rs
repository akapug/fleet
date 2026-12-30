
use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct Fake {
    global: PathBuf,
    rests: Mutex<BTreeMap<String, RestRecord>>,
    clock: Mutex<f64>,
    running: Mutex<BTreeSet<String>>,
    /// Stop this agent while its start resumes it.
    stop_during_resume: Option<String>,
    recut: Mutex<Vec<String>>,
    fail_once: Mutex<bool>,
}

impl Fake {
    fn new(tag: &str) -> Self {
        let global = std::env::temp_dir().join(format!("fleet-stop-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let mut fake = Fake::default();
        (fake.global, fake.clock) = (global, Mutex::new(1000.0));
        fake.running.lock().unwrap().extend(["a".to_owned(), "b".to_owned()]);
        fake
    }
    fn tick(&self) -> f64 {
        let mut now = self.clock.lock().unwrap();
        *now += 1.0;
        *now
    }
    fn mark(&self, seat: &str, because: &str, until: Option<f64>) -> RestRecord {
        let record = RestRecord { seat: seat.to_owned(), by: "me".to_owned(), because: because.to_owned(), at: self.tick(), until, ..Default::default() };
        self.rests.lock().unwrap().insert(seat.to_owned(), record.clone());
        record
    }
    fn stop(&self, seats: &[&str]) -> Vec<(String, StopSaid)> {
        let req = StopRequest { by: "me".to_owned(), because: "stopped by me".to_owned(), seats: seats.iter().map(|s| (*s).to_owned()).collect(), spare: None };
        stop(self, &self.global, &req).unwrap()
    }
    fn start(&self) -> WakeReport {
        let cfg = WakeConfig { verify_wait_s: 0.0, poll_s: 0.0, resume_concurrency: 1, held_why_lines: 3, held_why_chars: 300 };
        let req = WakeRequest { by: "me".to_owned(), epoch: None, scope: None, others_down: None, idle: Vec::new(), dry: false };
        start(self, &self.global, &req, &cfg).unwrap()
    }
    fn resting(&self, seat: &str) -> bool {
        self.rests.lock().unwrap().contains_key(seat)
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.global);
    }
}

impl DrainPorts for Fake {
    fn records(&self) -> Result<BTreeMap<String, Map<String, Value>>, String> {
        Ok(["a", "b"].into_iter().map(|s| (s.to_owned(), Map::new())).collect())
    }
    fn state(&self, _seat: &str) -> Result<SeatState, String> {
        Ok(SeatState { state: "Working".to_owned(), live: true, busy: true, retired: false })
    }
    fn rest(&self, seat: &str) -> Reader<RestRecord> {
        self.rests.lock().unwrap().get(seat).cloned().map_or(Reader::Absent, Reader::Read)
    }
    fn mark_rest(&self, seat: &str, because: &str, until: Option<f64>, _epoch: &str) -> Result<RestRecord, String> {
        Ok(self.mark(seat, because, until))
    }
    fn is_live(&self, seat: &str, _record: &Map<String, Value>) -> Option<bool> {
        Some(self.running.lock().unwrap().contains(seat))
    }
    fn send_exit(&self, _seat: &str, _record: &Map<String, Value>) -> Result<(), String> {
        Ok(())
    }
    fn cut_all(&self, seats: &[(String, Map<String, Value>)]) -> Vec<Cut> {
        seats.iter().map(|(seat, _)| Cut { seat: seat.clone(), had: Ok(self.running.lock().unwrap().remove(seat)), took_s: 1.0, doing: vec!["a build".to_owned()] }).collect()
    }
    fn boot_id(&self) -> Option<String> {
        None
    }
    fn now(&self) -> f64 {
        self.tick()
    }
    fn sleep(&self, _seconds: f64) {}
}

impl WakePorts for Fake {
    fn rest(&self, seat: &str) -> Reader<RestRecord> {
        DrainPorts::rest(self, seat)
    }
    fn mark_rest(&self, seat: &str, because: &str, until: Option<f64>) -> Result<RestRecord, String> {
        Ok(self.mark(seat, because, until))
    }
    fn end_rest(&self, seat: &str, _because: &str) -> Result<(), String> {
        self.rests.lock().unwrap().remove(seat);
        Ok(())
    }
    fn desired_down(&self, _seat: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn headless(&self, _seat: &str, _member: &Member) -> bool {
        false
    }
    fn is_live(&self, seat: &str) -> Option<bool> {
        Some(self.running.lock().unwrap().contains(seat))
    }
    fn resume(&self, seat: &str, _idle: bool) -> Result<String, String> {
        if std::mem::take(&mut *self.fail_once.lock().unwrap()) {
            return Err("no window".to_owned());
        }
        assert!(stopped_line(&self.global, seat).is_some_and(|line| line.contains("a build")), "its first turn says what it was doing");
        if self.stop_during_resume.as_deref() == Some(seat) {
            self.stop(&[seat]);
        }
        self.running.lock().unwrap().insert(seat.to_owned());
        Ok(String::new())
    }
    fn verify(&self, _seat: &str, _idle: bool) -> Result<(), String> {
        Ok(())
    }
    fn recut(&self, seat: &str) {
        self.recut.lock().unwrap().push(seat.to_owned());
        self.running.lock().unwrap().remove(seat);
    }
    fn now(&self) -> f64 {
        self.tick()
    }
    fn sleep(&self, _seconds: f64) {}
}

#[test]
fn a_second_stop_is_harmless_and_who_rested_before_rests_on() {
    let fake = Fake::new("twice");
    fake.mark("b", "enough", None);
    let first = fake.stop(&["a", "b"]);
    assert_eq!(first[0], ("a".to_owned(), StopSaid::Stopped(1.0)));
    let again = fake.stop(&["a", "b"]);
    assert_eq!(again, [("a".to_owned(), StopSaid::AtRest), ("b".to_owned(), StopSaid::AtRest)]);
    assert!(stop_unfinished(&fake.global, 1e9).is_none());
    let report = fake.start();
    assert_eq!((report.woken.clone(), report.kept_resting.clone()), (vec!["a".to_owned()], vec!["b".to_owned()]), "{:?}", report.held);
    assert!(!fake.resting("a") && fake.resting("b"));
}

#[test]
fn a_stop_that_died_between_hold_and_cut_is_finished() {
    let fake = Fake::new("died");
    fake.stop(&["a"]);
    // As the server that dies after the hold leaves it: held in the book, nothing cut.
    let Reader::Read(mut book) = read_stop(&fake.global) else { panic!("the book") };
    (book.phase, book.members[0].exit) = ("rests".to_owned(), None);
    write_stop(&fake.global, &book).unwrap();
    fake.running.lock().unwrap().insert("a".to_owned());
    assert!(stop_unfinished(&fake.global, 1000.0).is_none(), "not while the stop may still be at it");
    let req = stop_unfinished(&fake.global, 1e9).expect("unfinished");
    stop(&fake, &fake.global, &req).unwrap();
    assert!(!fake.running.lock().unwrap().contains("a") && fake.resting("a") && stop_unfinished(&fake.global, 1e9).is_none());
}

#[test]
fn an_agent_a_start_could_not_bring_back_is_brought_back_after_a_second_stop() {
    let fake = Fake::new("failed");
    fake.stop(&["a"]);
    *fake.fail_once.lock().unwrap() = true;
    assert_eq!(fake.start().held.len(), 1);
    fake.stop(&["a"]);
    assert_eq!(fake.start().woken, ["a"]);
}

#[test]
fn a_stop_asked_during_a_start_wins() {
    let mut fake = Fake::new("during");
    fake.stop(&["a"]);
    fake.stop_during_resume = Some("a".to_owned());
    fake.start();
    assert!(fake.resting("a") && !fake.running.lock().unwrap().contains("a"), "held and not running");
    assert_eq!(*fake.recut.lock().unwrap(), ["a"]);
    let Reader::Read(book) = read_stop(&fake.global) else { panic!("the book") };
    assert!(book.woken_at.is_none() && book.members[0].wake.is_none(), "still stopped: {book:?}");
}
