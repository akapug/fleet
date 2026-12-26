//! The look at main goes beside a round of the search, on a clock that only the two of them move.
use super::looked::{oid, place};
use super::tests::test_conf;
use super::*;
use crate::log::Rows;
use crate::seams::Listed;
use std::sync::atomic::AtomicUsize;

/// Main is c0 to c4. c2 broke the test, c3 is the first red head and the newest that was listed, c4 landed since.
struct Main {
    log: Rows,
    /// The test passes on c4.
    cured: bool,
    now: AtomicU64,
    /// The look on c4 and the round on c3 that were sent: when each was.
    look: Mutex<Option<u64>>,
    round: Mutex<Option<u64>>,
    /// Jobs of the round that were called off.
    off: AtomicUsize,
    jobs: AtomicU64,
    /// Who went, and when.
    out: Mutex<Vec<(String, u64)>>,
}

const NOW: u64 = 1_000_000_000;
const LOOK_MS: u64 = 100_000;
const ROUND_MS: u64 = 200_000;

fn land(n: usize, undoes: Option<ChangeId>) -> Landed {
    Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched: Default::default(), chosen: vec![], asked_at_ms: n as u64, waited: vec![], undoes, unread: false, none_owed: None }
}

impl Main {
    fn hunt(cured: bool, places: usize) -> (Self, Ending) {
        let test = TestId::try_from(["pkg", "suite", "t1"].map(String::from)).unwrap();
        let main = Self { log: Rows::default(), cured, now: AtomicU64::new(NOW), look: Mutex::default(), round: Mutex::default(), off: AtomicUsize::new(0), jobs: AtomicU64::new(0), out: Mutex::default() };
        for n in 0..5 {
            main.log.append(n as u64, Event::Landed(land(n, None))).unwrap();
        }
        main.log.append(5, Event::Listed { place: place(3), reads: vec![(test.clone(), None)], guards: vec![], gone: vec![] }).unwrap();
        let engine = Engine { conf: test_conf(), enter: &main, follow: &|| Ok(()), shop: &main, types: &main, types_wall_ms: 60_000, lints: false, trees: &main, reach: &main, log: &main.log, time: &main, over: &|| false, say: &|_| {} };
        let board = Board::default();
        let broker = HuntBroker::new(&engine, &board, places);
        let part = broker.register(1).pop().unwrap();
        let trees = SharedTrees::new(&main);
        let mark = |n: usize| crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 };
        let between = vec![land(1, None), land(2, None), land(3, None)];
        let red = Red { old_words: None, test, last_green: Some(mark(0)), first_red: mark(3), between };
        std::thread::scope(|s| {
            s.spawn(|| broker.dispatch_loop(s));
            let rests = engine.hunt(&HuntCtx { board: &board, broker: &broker, trees: &trees }, &part, &red, None);
            drop(part);
            broker.stop();
            rests
        })
        .unwrap();
        let end = main.log.after(0, usize::MAX).unwrap().iter().rev().find_map(|e| if let Event::Hunted { end, .. } = &e.event { Some(*end) } else { None }).unwrap();
        (main, end)
    }

    /// The first job of the look and of the round: each says when it was sent, waits until the other is sent too, and takes
    /// its own time from then.
    fn sent(&self, mine: &Mutex<Option<u64>>, other: &Mutex<Option<u64>>, takes_ms: u64) -> bool {
        let at = self.now.load(Ordering::SeqCst);
        let mut first = held(mine);
        if first.is_some() {
            return false;
        }
        *first = Some(at);
        drop(first);
        crate::testwait::seen(|| held(other).is_some());
        self.now.fetch_max(at + takes_ms, Ordering::SeqCst);
        true
    }

    fn proof(&self, ask: &Ask, runner: &str, answer: Answer) -> Proof {
        let now = self.now.load(Ordering::SeqCst);
        let job = format!("job{}", self.jobs.fetch_add(1, Ordering::SeqCst));
        Proof { check: ask.check.clone(), place: ask.place.clone(), answer, inputs: None, runner: runner.into(), job, started_ms: now, ended_ms: now, core_ms: 1 }
    }
}

impl Time for Main {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}
impl Run for Main {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_but(asks, &BTreeSet::new())
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.run_until(asks, not_on, &AtomicBool::new(false))
    }
    fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
        let runner = if not_on.contains("b1") { "b2" } else { "b1" };
        let at = &asks[0].place.commit;
        if *at == oid(4) {
            self.sent(&self.look, &self.round, LOOK_MS);
        } else if *at == oid(3) && self.sent(&self.round, &self.look, ROUND_MS) && self.cured {
            // Nobody needs this answer: the job ends when it is told so.
            if crate::testwait::seen(|| off.load(Ordering::SeqCst)).is_some() {
                self.off.fetch_add(1, Ordering::SeqCst);
                return asks.iter().map(|a| self.proof(a, runner, Answer::NotAnswered("called off".into()))).collect();
            }
        }
        let red = |c: &Oid| *c == oid(2) || *c == oid(3) || (!self.cured && *c == oid(4));
        asks.iter().map(|a| self.proof(a, runner, if red(&a.place.commit) { Answer::Failed } else { Answer::Passed })).collect()
    }
}
impl Shop for Main {
    fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> {
        Err(Fault("not asked".into()))
    }
}
impl Trees for Main {
    fn place(&self, commit: &Oid) -> Result<Place, Fault> {
        Ok(Place { commit: commit.clone(), tree: commit.clone(), parent: commit.clone() })
    }
    fn without(&self, head: &Place, out: &[&Landed]) -> Result<Made, Fault> {
        Ok(Made::Place(if out.iter().any(|l| l.change.0 == "c2") { place(900) } else { head.clone() }))
    }
    fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> {
        Ok(None)
    }
}
impl Reach for Main {
    fn reaches(&self, _: &TestId, _: &crate::kinds::Touched) -> Option<bool> {
        Some(true)
    }
}
impl Enter for Main {
    fn enter(&self, _: &Change) -> Result<Entered, Fault> {
        Err(Fault("not asked".into()))
    }
    fn undo(&self, change: &ChangeId, _: &Because) -> Result<Entered, Fault> {
        held(&self.out).push((change.0.clone(), self.now.load(Ordering::SeqCst)));
        let undo = land(50, Some(change.clone()));
        self.log.append(NOW, Event::Landed(undo.clone())).unwrap();
        Ok(Entered::Landed(Box::new(undo)))
    }
}

/// danger: stuck: every take-out waits for a build of the newest head before its search asks anything.
#[test]
fn the_look_at_main_is_asked_beside_the_first_round_and_calls_it_off_where_the_red_is_cured() {
    let (main, end) = Main::hunt(false, 3);
    assert_eq!((*held(&main.look), *held(&main.round)), (Some(NOW), Some(NOW)), "both are sent before either has answered");
    // One after the other it went out a look later.
    assert_eq!((held(&main.out).clone(), end), (vec![("c2".to_owned(), NOW + ROUND_MS)], Ending::TookOut));
    let (main, end) = Main::hunt(true, 3);
    assert_eq!((held(&main.out).clone(), end, main.off.load(Ordering::SeqCst)), (Vec::new(), Ending::Cured, 1));
}

/// danger: stuck: a look that compiles for six minutes holds a place, and the round it goes beside waits for that place.
#[test]
fn a_look_at_main_takes_no_search_place() {
    let (main, end) = Main::hunt(false, 1);
    assert_eq!((*held(&main.look), *held(&main.round)), (Some(NOW), Some(NOW)), "with one search place both are sent at once");
    assert_eq!((held(&main.out).clone(), end), (vec![("c2".to_owned(), NOW + ROUND_MS)], Ending::TookOut));
}
