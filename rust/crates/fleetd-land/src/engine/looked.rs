//! What a take-out asks of main before it goes: nothing that a proof made again asks anyway, and nothing the log knows.
use super::tests::test_conf;
use super::*;
use crate::log::Rows;
use crate::seams::{Cure, Listed, Since};

/// Main is c0 to c3, c2 broke the test, and the search proves it on c3. c4 lands while that proof is made.
struct Main {
    log: Rows,
    /// Whether c4 can touch the test.
    reached: Option<bool>,
    /// c4 cures the test.
    cures: bool,
    /// Another red takes c1 out right after c4, which overtakes the proof.
    overtaken: bool,
    /// The look beside the round that proves reads main after it has moved, else before.
    late: bool,
    /// An outside push becomes a landing in the log only on the next follow.
    outside: Option<AtomicBool>,
    /// What lands between the ask for the take-out and its push: its name and its file. Nothing lands before that then.
    at_push: Option<(&'static str, &'static str)>,
    /// The first push finds that landing on its way to main: nobody else sees it yet.
    pending: AtomicBool,
    /// A tree without a change was asked for: the round that proves comes.
    proving: AtomicBool,
    jobs: AtomicU64,
    /// Runs asked on each head of main from c4 on.
    asked: Mutex<BTreeMap<Oid, usize>>,
    out: Mutex<Vec<String>>,
}

const NOW: u64 = 1_000_000_000;
/// The number of the first tree that main never had: the head of that number less c2.
const WITHOUT: usize = 900;

pub(super) fn oid(n: usize) -> Oid {
    Oid::try_from(format!("{:040x}", n + 1)).unwrap()
}
pub(super) fn place(n: usize) -> Place {
    Place { commit: oid(n), tree: oid(n + 10_000), parent: oid(n.saturating_sub(1)) }
}
fn test_id() -> TestId {
    TestId::try_from(["pkg", "suite", "t1"].map(String::from)).unwrap()
}
fn land(n: usize, path: &str, undoes: Option<ChangeId>) -> Landed {
    let touched = crate::kinds::Touched { paths: BTreeSet::from([path.to_owned()]), ..Default::default() };
    Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched, chosen: vec![], asked_at_ms: n as u64, waited: vec![], undoes, unread: false, none_owed: None, reader_ms: 0, lines: None }
}

/// What a hunt came to: who went, how it ended, and how often the heads that landed during the proof were asked.
#[derive(Debug)]
struct Came {
    out: Vec<String>,
    end: Ending,
    on_c4: usize,
    on_c5: usize,
    /// How many of those on the newest head were looks: they write a beat, and no answer.
    looks: usize,
}

impl Main {
    fn hunt(reached: Option<bool>, cures: bool, overtaken: bool, late: bool) -> (Came, Vec<String>) {
        Self::hunt_with(reached, cures, overtaken, late, None, None)
    }

    fn hunt_with(reached: Option<bool>, cures: bool, overtaken: bool, late: bool, outside: Option<AtomicBool>, at_push: Option<(&'static str, &'static str)>) -> (Came, Vec<String>) {
        let main = Self { log: Rows::default(), reached, cures, overtaken, late, outside, at_push, pending: AtomicBool::new(at_push.is_some_and(|(name, _)| name.ends_with("~3"))), proving: AtomicBool::new(false), jobs: AtomicU64::new(0), asked: Mutex::default(), out: Mutex::default() };
        for (n, path) in ["base", "other", "a", "b"].into_iter().enumerate() {
            main.log.append(n as u64, Event::Landed(land(n, path, None))).unwrap();
        }
        let conf = test_conf();
        // The order of the look and of main's move is set here and by the run below, never left to two threads.
        let follow = || {
            if main.outside.as_ref().is_some_and(|pushed| pushed.swap(false, Ordering::SeqCst)) {
                main.moves_on();
            }
            for _ in 0..60_000 {
                if !(main.late && main.proving.load(Ordering::SeqCst)) || main.moved() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Ok(())
        };
        let engine = Engine { conf, enter: &main, follow: &follow, shop: &main, types: &main, types_wall_ms: 60_000, lints: false, trees: &main, reach: &main, log: &main.log, time: &main, over: &|| false, say: &|_| {} };
        let board = Board::default();
        let broker = HuntBroker::new(&engine, &board, 1);
        let part = broker.register(1).pop().unwrap();
        let trees = SharedTrees::new(&main);
        let between = vec![land(1, "other", None), land(2, "a", None), land(3, "b", None)];
        let mark = |n: usize| crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 };
        let red = Red { old_words: None, test: test_id(), last_green: Some(mark(0)), first_red: mark(3), between };
        std::thread::scope(|s| {
            s.spawn(|| broker.dispatch_loop(s));
            let rests = engine.hunt(&HuntCtx { board: &board, broker: &broker, trees: &trees }, &part, &red, None);
            drop(part);
            broker.stop();
            rests
        })
        .unwrap();
        let rows = main.log.after(0, usize::MAX).unwrap();
        let end = rows.iter().rev().find_map(|e| if let Event::Hunted { end, .. } = &e.event { Some(*end) } else { None }).unwrap();
        let beats: Vec<String> = rows.iter().filter_map(|e| if let Event::Beat { did, .. } = &e.event { Some(did.clone()) } else { None }).collect();
        let newest = format!(" on {}: ", oid(if overtaken { 5 } else { 4 }));
        let looks = beats.iter().filter(|b| b.contains(&newest)).count();
        let asked = |n: usize| held(&main.asked).get(&oid(n)).copied().unwrap_or(0);
        let out = held(&main.out).clone();
        (Came { on_c4: asked(4), on_c5: asked(5), looks, end, out }, beats)
    }

    /// Main has moved as far as this hunt has it move: whoever waits for that must not see half of it.
    fn moved(&self) -> bool {
        let last = if self.overtaken { "c5" } else { "c4" };
        self.log.after(0, usize::MAX).unwrap().iter().any(|e| matches!(&e.event, Event::Landed(l) if l.change.0 == last))
    }

    /// Main moves on once, while the take-out is proven.
    fn moves_on(&self) {
        if self.moved() || self.at_push.is_some() {
            return;
        }
        self.log.append(NOW, Event::Landed(land(4, "cure", None))).unwrap();
        if self.overtaken {
            self.log.append(NOW, Event::Landed(land(5, "other", Some(ChangeId("c1".into()))))).unwrap();
        }
    }

    /// Main moves on as the take-out is about to be pushed.
    fn lands_at_push(&self) {
        let Some((name, path)) = self.at_push else { return };
        if !self.log.after(0, usize::MAX).unwrap().iter().any(|e| matches!(&e.event, Event::Landed(l) if l.place == place(4))) {
            self.log.append(NOW, Event::Landed(Landed { change: ChangeId(name.into()), ..land(4, path, None) })).unwrap();
        }
    }

    fn says(&self, at: &Oid) -> Answer {
        let on = |n: usize| *at == oid(n);
        if (WITHOUT..WITHOUT + 10).any(on) {
            if self.late {
                self.moves_on();
            }
            return Answer::Passed;
        }
        if on(4) || on(5) {
            *held(&self.asked).entry(at.clone()).or_default() += 1;
        }
        let red = on(2) || on(3) || (!self.cures && (on(4) || on(5)));
        if red { Answer::Failed } else { Answer::Passed }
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
            let job = format!("job{}", self.jobs.fetch_add(1, Ordering::SeqCst));
            Proof { check: ask.check.clone(), place: ask.place.clone(), answer: self.says(&ask.place.commit), inputs: None, runner: runner.into(), job, started_ms: NOW, ended_ms: NOW, core_ms: 1 }
        };
        // Only the proof asks on another box, after its round and the look beside it have ended.
        if !self.late && !not_on.is_empty() {
            if let Some(pushed) = &self.outside {
                pushed.store(true, Ordering::SeqCst);
            } else {
                self.moves_on();
            }
        }
        asks.iter().map(say).collect()
    }
}
impl Shop for Main {
    fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> {
        Ok(vec![Listed { test: test_id(), reads: None, danger: false }])
    }
}
impl Trees for Main {
    fn place(&self, commit: &Oid) -> Result<Place, Fault> {
        Ok(Place { commit: commit.clone(), tree: commit.clone(), parent: commit.clone() })
    }
    fn without(&self, head: &Place, out: &[&Landed]) -> Result<Made, Fault> {
        self.proving.store(true, Ordering::SeqCst);
        let n = (0..6).find(|n| head.commit == oid(*n)).unwrap_or(0);
        Ok(if out.iter().any(|l| l.change.0 == "c2") { Made::Place(place(WITHOUT + n)) } else { Made::Place(head.clone()) })
    }
    fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> {
        Ok(None)
    }
}
impl Reach for Main {
    fn reaches(&self, _: &TestId, touched: &crate::kinds::Touched) -> Option<bool> {
        if touched.paths.contains("cure") { self.reached } else { Some(true) }
    }
}
impl Enter for Main {
    fn enter(&self, _: &Change) -> Result<Entered, Fault> {
        Err(Fault("not asked".into()))
    }
    fn undo_unless(&self, change: &ChangeId, _: &Oid, because: &Because, _: bool, cure: &Cure) -> Result<Option<Entered>, Fault> {
        if self.at_push.is_some_and(|(name, _)| name.ends_with("~4")) || self.pending.swap(false, Ordering::SeqCst) {
            let coming = Since { change: self.at_push.map(|(name, _)| ChangeId(name.into())), commit: oid(4), paths: BTreeSet::new() };
            assert!((cure.stops)(&oid(4), &[coming]));
            return Ok(None);
        }
        self.lands_at_push();
        let rows = self.log.after(0, usize::MAX)?;
        let landed = rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None });
        let since: Vec<Since> = landed
            .skip_while(|l| l.place.commit != *cure.red_on)
            .skip(1)
            .filter(|l| l.undoes.is_none())
            .map(|l| Since { change: Some(l.change.clone()), commit: l.place.commit.clone(), paths: l.touched.paths.clone() })
            .collect();
        if since.last().is_some_and(|head| (cure.stops)(&head.commit, &since)) {
            return Ok(None);
        }
        self.undo(change, because).map(Some)
    }
    fn undo(&self, change: &ChangeId, _: &Because) -> Result<Entered, Fault> {
        self.lands_at_push();
        let mut out = held(&self.out);
        out.push(change.0.clone());
        let undo = land(50 + out.len(), "a", Some(change.clone()));
        self.log.append(NOW, Event::Landed(undo.clone())).unwrap();
        Ok(Entered::Landed(Box::new(undo)))
    }
}

/// danger: revert: an outside cure pushed during the proof has not reached the log when the engine decides to skip its last look.
#[test]
fn a_cure_seen_only_on_follow_spares_the_change() {
    let (came, _) = Main::hunt_with(None, true, false, false, Some(AtomicBool::new(false)), None);
    assert!(came.out.is_empty() && came.end == Ending::Cured && came.on_c4 > 0, "{came:?}");
}

/// danger: stuck: an overtaken proof waits for the newest head to be asked, and is then made again on that head all the same.
#[test]
fn an_overtaken_proof_is_made_again_without_a_look_first() {
    // The look beside the proof's round is sent when nobody knows yet that the proof will be overtaken. Where it reads main
    // late it asks the newest head, and what it says is unwritten: no proof, so the proof still asks there itself.
    for (late, asked, looked) in [(false, 1, 0), (true, 2, 1)] {
        let (came, _) = Main::hunt(Some(true), false, true, late);
        assert_eq!((came.out.clone(), came.end, came.on_c5, came.looks), (vec!["c2".to_owned()], Ending::TookOut, asked, looked), "{late} {came:?}");
    }
    // The cure landed meanwhile: the proof made again sees it, and nobody goes.
    let (came, _) = Main::hunt(Some(true), true, true, false);
    assert_eq!((came.out.clone(), came.end), (Vec::new(), Ending::Cured), "{came:?}");
}

/// danger: revert: the cure landed while the take-out was proven, and good work goes out of main.
#[test]
fn what_may_reach_the_test_is_asked_before_going() {
    // What was asked is written down: which test, on which head, what it said, how long it took.
    let beats = Main::hunt(Some(true), false, false, false).1;
    let looked = format!("{} on {}: red, 0 s", test_id(), oid(4));
    assert!(beats.contains(&looked), "{looked:?} {beats:?}");
    for reached in [Some(true), None] {
        let (came, _) = Main::hunt(reached, true, false, false);
        assert_eq!((came.out.clone(), came.end, came.on_c4 > 0), (Vec::new(), Ending::Cured, true), "{reached:?} {came:?}");
        // The look beside the round that proves is asked alone: where it has read c4, nothing is asked again before going.
        for late in [false, true] {
            let (came, _) = Main::hunt(reached, false, false, late);
            assert_eq!((came.out.clone(), came.on_c4, came.looks), (vec!["c2".to_owned()], 1, 1), "{reached:?} {late} {came:?}");
        }
    }
    // It is asked there and stays. A landing that has nothing to do with it stops nothing and costs no ask.
    for (cures, lands, out, end) in [(true, ("c2~2", "pkg/tests/suite.rs"), vec![], Ending::Cured), (false, ("c4", "elsewhere"), vec!["c2".to_owned()], Ending::TookOut), (true, ("c2~3", "elsewhere"), vec![], Ending::Cured), (false, ("c2~4", "elsewhere"), vec![], Ending::NoAnswer)] {
        let (came, beats) = Main::hunt_with(None, cures, false, false, None, Some(lands));
        assert_eq!((came.out.clone(), came.end, came.on_c4 > 0), (out, end, cures), "{lands:?} {came:?} {beats:?}");
    }
}
