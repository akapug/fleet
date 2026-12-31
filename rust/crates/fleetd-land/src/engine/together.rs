//! What one job turns red is asked again together.
use super::looked::{oid, place};
use super::tests::test_conf;
use super::*;
use crate::log::Rows;
use crate::seams::Listed;
use std::sync::atomic::AtomicUsize;

const NOW: u64 = 1_000_000_000;

fn test_id(n: usize) -> TestId {
    TestId::try_from(["pkg".to_owned(), "suite".to_owned(), format!("t{n}")]).unwrap()
}

/// Main is c0 to c2, and c1 was listed. One job on c1 prints reds, all of which pass on c2: its box had failed it.
#[derive(Default)]
struct Main {
    log: Rows,
    /// The tests of each job sent.
    sent: Mutex<Vec<usize>>,
    /// Printed while the first job is out.
    more: std::ops::Range<usize>,
    /// How often the hunts looked round.
    turns: AtomicUsize,
    /// Reds the engine has said are closed or not.
    said: AtomicUsize,
}

impl Main {
    fn new(reds: std::ops::Range<usize>, more: std::ops::Range<usize>) -> Self {
        let main = Self { more, ..Self::default() };
        for n in 0..3 {
            let landed = Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched: Default::default(), chosen: vec![], asked_at_ms: n as u64, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None };
            main.log.append(NOW, Event::Landed(landed)).unwrap();
            main.log.append(NOW, Event::Answered(main.proof(Check::Types(["app".into()].into()), &place(n), Answer::Passed))).unwrap();
        }
        let reads = (reds.start..reds.end.max(main.more.end)).map(|n| (test_id(n), None)).collect();
        main.log.append(NOW, Event::Listed { place: place(1), reads, guards: vec![], gone: vec![] }).unwrap();
        main.print(reds);
        main
    }

    fn print(&self, reds: std::ops::Range<usize>) {
        for n in reds {
            self.log.append(NOW, Event::Answered(self.proof(Check::Test(test_id(n)), &place(1), Answer::Failed))).unwrap();
        }
    }

    fn proof(&self, check: Check, place: &Place, answer: Answer) -> Proof {
        Proof { check, place: place.clone(), answer, inputs: None, runner: "b1".into(), job: "round".into(), started_ms: NOW, ended_ms: NOW, core_ms: 1, tests_ms: 0 }
    }

    fn engine<'a>(&'a self, follow: &'a (dyn Fn() -> Result<(), Fault> + Sync), over: &'a (dyn Fn() -> bool + Sync), say: &'a (dyn Fn(&str) + Sync)) -> Engine<'a> {
        Engine { conf: test_conf(), enter: self, follow, shop: self, types: self, types_wall_ms: 60_000, lints: false, trees: self, reach: self, log: &self.log, time: self, over, say }
    }
}

impl Time for Main {
    fn now_ms(&self) -> u64 {
        NOW
    }
}
impl Run for Main {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        let first = {
            let mut sent = held(&self.sent);
            sent.push(asks.len());
            sent.len() == 1
        };
        if first && !self.more.is_empty() {
            self.print(self.more.clone());
            // Two turns of the hunts from here: one of them began after the print.
            let seen = self.turns.load(Ordering::SeqCst);
            assert!(crate::testwait::seen(|| self.turns.load(Ordering::SeqCst) > seen + 2).is_some(), "the hunts do not turn");
        }
        asks.iter().map(|a| self.proof(a.check.clone(), &a.place, if asks.len() == 1 && a.check == Check::Test(test_id(0)) { Answer::Failed } else { Answer::Passed })).collect()
    }
    fn run_but(&self, asks: &[Ask], _: &BTreeSet<String>) -> Vec<Proof> {
        self.run(asks)
    }
}
impl Shop for Main {
    fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> {
        Ok(vec![])
    }
}
impl Trees for Main {
    fn place(&self, c: &Oid) -> Result<Place, Fault> {
        Ok(Place { commit: c.clone(), tree: c.clone(), parent: c.clone() })
    }
    fn without(&self, head: &Place, _: &[&Landed]) -> Result<Made, Fault> {
        Ok(Made::Place(head.clone()))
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
    fn undo(&self, _: &ChangeId, _: &Because) -> Result<Entered, Fault> {
        Err(Fault("not asked".into()))
    }
}

/// danger: reached-people: one job with a full temp folder printed 130 false reds, and each was asked again in jobs of its own
#[test]
fn reds_of_one_job_are_asked_again_together_drop_by_drop_too() {
    let main = Main::new(0..6, 6..12);
    let follow = || Ok(());
    let over = || {
        main.turns.fetch_add(1, Ordering::SeqCst);
        main.said.load(Ordering::SeqCst) >= 12
    };
    let say = |line: &str| {
        if let Some((_, rest)) = line.split_once(" of ").filter(|(_, rest)| rest.contains("reds pass")) {
            main.said.fetch_add(rest.split(' ').next().unwrap().parse().unwrap(), Ordering::SeqCst);
        }
    };
    let engine = main.engine(&follow, &over, &say);
    engine.hunts(&Board::default()).unwrap();
    // Each lot together, and once more together: never a job a red.
    assert_eq!(*held(&main.sent), [6, 6, 6, 6]);

    // A lone red is asked as it always was: there, and twice more alone.
    // Not t0, which this main turns red where it is asked alone.
    let main = Main::new(1..2, 0..0);
    let engine = main.engine(&follow, &|| false, &|_| {});
    let board = Board::default();
    let broker = HuntBroker::new(&engine, &board, 2);
    let part = broker.register(1).pop().unwrap();
    let red = Red { old_words: None, test: test_id(1), last_green: None, first_red: crate::clocks::Mark { head: 1, commit: oid(1), at_ms: NOW }, between: vec![] };
    std::thread::scope(|s| {
        s.spawn(|| broker.dispatch_loop(s));
        let looked = engine.look(&board, &broker, &part, std::slice::from_ref(&red), Pace::Now);
        broker.stop();
        looked.map(|_| ())
    })
    .unwrap();
    assert_eq!(*held(&main.sent), [1, 1, 1]);
}

/// danger: revert: a neighbor in one job hides a red that fails alone, it closes, and the bad change stays on main
#[test]
fn a_neighbor_cannot_hide_a_real_red() {
    let main = Main::new(0..2, 0..0);
    let engine = main.engine(&|| Ok(()), &|| false, &|_| {});
    let board = Board::default();
    let broker = HuntBroker::new(&engine, &board, 2);
    let part = broker.register(1).pop().unwrap();
    let reds: Vec<_> = (0..2).map(|n| Red { old_words: None, test: test_id(n), last_green: None, first_red: crate::clocks::Mark { head: 1, commit: oid(1), at_ms: NOW }, between: vec![] }).collect();
    let asked = |r: &Red| Ask { check: Check::Test(r.test.clone()), place: place(2), why: For::Blame, change: None, wall_ms: engine.conf.out.wall_ms };
    assert_eq!(main.run(&[asked(&reds[0])])[0].answer, Answer::Failed);
    held(&main.sent).clear();
    let result = std::thread::scope(|s| {
        s.spawn(|| broker.dispatch_loop(s));
        let answer = engine.look(&board, &broker, &part, &reds, Pace::Now);
        broker.stop();
        answer
    }).unwrap();
    let Look::Checked(result) = result else { panic!("no result") };
    assert!(!matches!(result.get(&test_id(0)), Some(Now::Green(_, true))), "closed a solo failure after batches {:?}", *held(&main.sent));
}
