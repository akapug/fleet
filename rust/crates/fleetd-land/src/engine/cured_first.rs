//! What a cure on main does to a take-out that is already proven, asked through the door that takes a group.
use super::tests::test_conf;
use super::*;
use crate::log::{PassedBatch, PassedTest, Rows};
use crate::seams::{Cure, Listed};

/// Main is c0 to c3. c1 broke the test, c2 stands on c1, and the proof is made on c3. While it is made, c4 lands.
struct Main {
    log: Rows,
    /// c4 lands in the file that c1 broke the test in, so it may be the cure by name. Else all that is known of it is that it
    /// can reach the test.
    named: bool,
    /// What the test says on c4.
    on_c4: Answer,
    /// The round behind main has that answer in the log before the proof is whole.
    told: bool,
    jobs: AtomicU64,
    asked_c4: AtomicU64,
    out: Mutex<Vec<String>>,
    /// The head that each push that went is held against.
    against: Mutex<BTreeSet<Oid>>,
}

const NOW: u64 = 1_000_000_000;

fn oid(n: usize) -> Oid {
    Oid::try_from(format!("{:040x}", n + 1)).unwrap()
}
fn place(n: usize) -> Place {
    Place { commit: oid(n), tree: oid(n + 10_000), parent: oid(n.saturating_sub(1)) }
}
fn test_id() -> TestId {
    TestId::try_from(["pkg", "suite", "t1"].map(String::from)).unwrap()
}
fn land(n: usize, path: &str, undoes: Option<ChangeId>) -> Landed {
    let touched = crate::kinds::Touched { paths: [path.to_owned()].into(), ..Default::default() };
    Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched, chosen: vec![], asked_at_ms: n as u64, waited: vec![], undoes, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None }
}
fn proof(check: Check, at: &Place, answer: Answer, runner: &str, job: String, started_ms: u64) -> Proof {
    Proof { check, place: at.clone(), answer, inputs: None, runner: runner.into(), job, started_ms, ended_ms: started_ms, core_ms: 1, tests_ms: 0 }
}

impl Main {
    fn new(named: bool, on_c4: Answer, told: bool) -> Self {
        let main = Self { log: Rows::default(), named, on_c4, told, jobs: AtomicU64::new(0), asked_c4: AtomicU64::new(0), out: Mutex::default(), against: Mutex::default() };
        for (n, path) in ["base", "a", "a", "b"].into_iter().enumerate() {
            main.log.append(n as u64, Event::Landed(land(n, path, None))).unwrap();
        }
        for (n, runner) in [(2, "b1"), (3, "b2")] {
            main.log.append(n, Event::Answered(proof(Check::Test(test_id()), &place(n as usize), Answer::Failed, runner, format!("first{n}"), n))).unwrap();
        }
        main
    }

    /// c4 lands while the proof is made, once.
    fn moves_on(&self) {
        if self.log.after(0, usize::MAX).unwrap().iter().any(|e| matches!(&e.event, Event::Landed(l) if l.change.0 == "c4")) {
            return;
        }
        self.log.append(NOW, Event::Landed(land(4, if self.named { "a" } else { "cure" }, None))).unwrap();
        if self.told {
            let tests = vec![PassedTest { test: test_id(), inputs: None, core_ms: None }];
            self.log.append(NOW, Event::PassedBatch(PassedBatch { place: place(4), runner: "b3".into(), job: "round".into(), started_ms: NOW, ended_ms: NOW, core_ms: 1, tests })).unwrap();
        }
    }

    /// c1 is known to be guilty and does not come out without c2. How long the red rests then, and the last word on it.
    fn goes(&self) -> (Result<u64, Fault>, Option<(Ending, String)>) {
        let conf = test_conf();
        let engine = Engine {
            conf, enter: self, follow: &|| Ok(()), shop: self, types: self, types_wall_ms: 60_000, lints: false,
            trees: self, reach: self, log: &self.log, time: self, over: &|| false, say: &|what| println!("{what}"),
        };
        let (board, trees) = (Board::default(), SharedTrees::new(self));
        let broker = HuntBroker::new(&engine, &board, 2);
        let part = broker.register(1).pop().unwrap();
        let between: Vec<Landed> = [(1, "a"), (2, "a"), (3, "b")].map(|(n, path)| land(n, path, None)).into();
        let known = between[0].clone();
        let red = Red { old_words: None, test: test_id(), last_green: None, first_red: crate::clocks::Mark { head: 1, commit: oid(1), at_ms: 1 }, between };
        let rests = std::thread::scope(|s| {
            s.spawn(|| broker.dispatch_loop(s));
            let rests = engine.hunt(&HuntCtx { board: &board, broker: &broker, trees: &trees }, &part, &red, Some(&known));
            drop(part);
            broker.stop();
            rests
        });
        let last = self.log.after(0, usize::MAX).unwrap().into_iter().rev().find_map(|e| if let Event::Hunted { end, why, .. } = &e.event { Some((*end, why.clone().unwrap_or_default())) } else { None });
        (rests, last)
    }
    fn went(&self) -> Vec<String> {
        held(&self.out).clone()
    }
}

impl Time for Main {
    fn now_ms(&self) -> u64 {
        NOW
    }
}
impl Run for Main {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_but(asks, &BTreeSet::new())
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        let runner = if not_on.contains("b1") { "b2" } else { "b1" };
        let say = |ask: &Ask| {
            let commit = &ask.place.commit;
            let answer = if (0..4).any(|n| *commit == oid(n)) {
                self.moves_on();
                Answer::Failed
            } else if *commit == oid(4) {
                self.asked_c4.fetch_add(1, Ordering::SeqCst);
                self.on_c4.clone()
            } else {
                Answer::Passed
            };
            proof(ask.check.clone(), &ask.place, answer, runner, format!("job{}", self.jobs.fetch_add(1, Ordering::SeqCst)), NOW)
        };
        asks.iter().map(say).collect()
    }
}
impl Shop for Main {
    fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> {
        Ok(vec![Listed { test: test_id(), reads: None, danger: false, door: false }])
    }
}
impl Trees for Main {
    fn place(&self, commit: &Oid) -> Result<Place, Fault> {
        Ok(Place { commit: commit.clone(), tree: commit.clone(), parent: commit.clone() })
    }
    fn without(&self, _: &Place, out: &[&Landed]) -> Result<Made, Fault> {
        Ok(if out.iter().any(|l| l.change.0 == "c2") { Made::Place(place(900)) } else { Made::Clash(vec!["a".into()]) })
    }
    fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> {
        Ok(None)
    }
}
impl Reach for Main {
    fn reaches(&self, _: &TestId, _: &crate::kinds::Touched) -> Option<bool> {
        None
    }
}
impl Enter for Main {
    fn enter(&self, _: &Change) -> Result<Entered, Fault> {
        Err(Fault("not asked".into()))
    }
    fn undo_unless(&self, change: &ChangeId, _: &Oid, because: &Because, _: bool, cure: &Cure) -> Result<Option<Entered>, Fault> {
        let since = super::looked::since(&self.log, cure.red_on);
        if since.last().is_some_and(|head| (cure.stops)(&head.commit, &since)) {
            return Ok(None);
        }
        held(&self.against).insert(cure.red_on.clone());
        self.undo(change, because).map(Some)
    }
    fn undo(&self, change: &ChangeId, _: &Because) -> Result<Entered, Fault> {
        let mut out = held(&self.out);
        out.push(change.0.clone());
        let undo = land(50 + out.len(), "a", Some(change.clone()));
        self.log.append(NOW, Event::Landed(undo.clone())).unwrap();
        Ok(Entered::Landed(Box::new(undo)))
    }
}

/// The log had it green before the last one went.
///
/// danger: revert: the log has the cure of a red already, and the change that was named for it and all that stand on it go out of main
#[test]
fn a_pass_on_a_newer_main_in_the_log_keeps_every_change_in() {
    let main = Main::new(false, Answer::Passed, true);
    let (rests, last) = main.goes();
    assert_eq!(main.went(), Vec::<String>::new(), "{last:?}");
    let (end, why) = last.unwrap();
    assert!(rests == Ok(0) && end == Ending::Cured && why.contains(oid(4).as_str()), "{rests:?} {end:?} {why}");
    // No answer there, and what landed since is not the cure by name: the guilty one goes, and nothing more is asked for it.
    let main = Main::new(false, Answer::Failed, false);
    let (_, last) = main.goes();
    assert_eq!((main.went(), last.map(|l| l.0)), (vec!["c2".to_owned(), "c1".into()], Some(Ending::TookOut)));
    assert_eq!(main.asked_c4.load(Ordering::SeqCst), 0);
}

/// danger: revert: the cure landed while the take-out was proven, nobody has asked main since, and good work goes out of main
#[test]
fn what_may_be_the_cure_is_asked_before_a_group_goes() {
    let main = Main::new(true, Answer::Passed, false);
    let (rests, last) = main.goes();
    assert_eq!(main.went(), Vec::<String>::new(), "{last:?}");
    let (end, why) = last.unwrap();
    assert!(rests == Ok(0) && end == Ending::Cured && why.contains(oid(4).as_str()), "{rests:?} {end:?} {why}");
    // Test gone on c4 (deleted, renamed, or skipped): ends Cured with the engine.rs:392 words and closes the red in Clocks.
    let main = Main::new(true, Answer::NotAnswered(crate::project::NO_SUCH_TEST.into()), false);
    let (rests, last) = main.goes();
    assert_eq!(main.went(), Vec::<String>::new(), "{last:?}");
    let (end, why) = last.unwrap();
    assert!(rests == Ok(0) && end == Ending::Cured && why.starts_with("no such test ran on ") && why.contains(oid(4).as_str()), "{rests:?} {end:?} {why}");
    let mut clocks = crate::clocks::Clocks::default();
    clocks.read(&main.log.after(0, usize::MAX).unwrap());
    assert!(clocks.red_tests().is_empty(), "gone test must close the open red in Clocks: {:?}", clocks.red_tests());
    // Unanswered (cut, lost, or did not build): nothing goes on that, and the change stays named and is asked for again.
    for why in ["the box was lost", "job job_1 did not answer it"] {
        let main = Main::new(true, Answer::NotAnswered(why.into()), false);
        let (rests, last) = main.goes();
        assert!(main.went().is_empty() && rests.as_ref().is_ok_and(|ms| *ms > 0) && last.is_none(), "{why}: {:?} {rests:?} {last:?}", main.went());
    }
    // Red there too: it goes, after that one question.
    let main = Main::new(true, Answer::Failed, false);
    let (_, last) = main.goes();
    assert_eq!((main.went(), last.map(|l| l.0)), (vec!["c2".to_owned(), "c1".into()], Some(Ending::TookOut)));
    assert_eq!(main.asked_c4.load(Ordering::SeqCst), 1);
    // The look said red on c4: that is what the pushes are held against, not the head of the proof.
    assert_eq!(*held(&main.against), BTreeSet::from([oid(4)]));
}
