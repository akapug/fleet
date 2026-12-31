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
    /// What that undo, c5, does to the test.
    undo: Undo,
    /// The look beside the round that proves reads main after it has moved, else before.
    late: bool,
    /// c4 is an outside push in the test's own file: git has it at once, and the log only on the next follow.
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

/// The test is red on c5 as before; c1 and c2 were a pair, c4 takes c3 out, and c1 goes out only while c4 is looked at; or c4
/// breaks the test for another reason, and the red on c5 says so or has no words.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Undo {
    Same,
    Pair,
    Another,
    Silent,
}

const NOW: u64 = 1_000_000_000;
/// The number of the first tree that main never had: the head of that number less c2.
const WITHOUT: usize = 900;
/// The file of the test itself: what lands in it may be the cure by name.
const OWN_FILE: &str = "pkg/tests/suite.rs";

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
    let touched = crate::kinds::Touched { paths: [path.to_owned()].into(), ..Default::default() };
    Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched, chosen: vec![], asked_at_ms: n as u64, waited: vec![], undoes, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None }
}

/// What main took after this head, less what was taken out of it, as the door says it at a push.
pub(super) fn since(log: &Rows, head: &Oid) -> Vec<Since> {
    let rows = log.after(0, usize::MAX).unwrap();
    let landed = rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None });
    let since = landed.skip_while(|l| l.place.commit != *head).skip(1).filter(|l| l.undoes.is_none());
    since.map(|l| Since { change: Some(l.change.clone()), commit: l.place.commit.clone(), paths: l.touched.paths.clone(), author: Some(l.author.clone()) }).collect()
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
        Self::hunt_with(reached, cures, overtaken, late, None, None, Undo::Same)
    }

    fn hunt_with(reached: Option<bool>, cures: bool, overtaken: bool, late: bool, outside: Option<AtomicBool>, at_push: Option<(&'static str, &'static str)>, undo: Undo) -> (Came, Vec<String>) {
        let main = Self { log: Rows::default(), reached, cures, overtaken, undo, late, outside, at_push, pending: AtomicBool::new(at_push.is_some_and(|(name, _)| name.ends_with("~3"))), proving: AtomicBool::new(false), jobs: AtomicU64::new(0), asked: Mutex::default(), out: Mutex::default() };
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

    fn has(&self, n: usize) -> bool {
        self.log.after(0, usize::MAX).unwrap().iter().any(|e| matches!(&e.event, Event::Landed(l) if l.place == place(n)))
    }

    /// Main moves on once, while the take-out is proven.
    fn moves_on(&self) {
        if self.has(4) || self.at_push.is_some() {
            // With both, c4 lands in the red's own file while the take-out is proven, cures nothing, and c5 comes at the push
            // after c4 was looked at.
            if self.overtaken && !self.has(4) {
                self.log.append(NOW, Event::Landed(land(4, OWN_FILE, None))).unwrap();
            }
            return;
        }
        let c4 = if self.undo == Undo::Pair { land(4, "b", Some(ChangeId("c3".into()))) } else { land(4, if self.outside.is_some() { OWN_FILE } else { "cure" }, None) };
        self.log.append(NOW, Event::Landed(c4)).unwrap();
        if self.overtaken && self.undo != Undo::Pair {
            self.undoes_c1();
        }
    }

    fn undoes_c1(&self) {
        self.log.append(NOW, Event::Landed(land(5, "other", Some(ChangeId("c1".into()))))).unwrap();
    }

    /// Main moves on as the take-out is about to be pushed.
    fn lands_at_push(&self) {
        let Some((name, path)) = self.at_push.filter(|(name, _)| !name.ends_with("~5")) else { return };
        let n = if self.overtaken { 5 } else { 4 };
        if !self.has(n) && (n == 4 || held(&self.asked).contains_key(&oid(4))) {
            self.log.append(NOW, Event::Landed(Landed { change: ChangeId(name.into()), ..land(n, path, None) })).unwrap();
        }
    }

    fn says(&self, at: &Oid) -> Answer {
        let on = |n: usize| *at == oid(n);
        if (WITHOUT..WITHOUT + 10).any(on) {
            if self.late {
                self.moves_on();
            }
            return if on(WITHOUT + 5) && matches!(self.undo, Undo::Another | Undo::Silent) { Answer::Failed } else { Answer::Passed };
        }
        if on(4) || on(5) {
            *held(&self.asked).entry(at.clone()).or_default() += 1;
        }
        if self.undo == Undo::Pair && on(4) && !self.has(5) {
            self.undoes_c1();
        }
        let red = on(2) || on(3) || on(4) && self.overtaken && self.at_push.is_some() || (!self.cures && (on(4) || on(5) && self.undo != Undo::Pair));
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
            Proof { check: ask.check.clone(), place: ask.place.clone(), answer: self.says(&ask.place.commit), inputs: None, runner: runner.into(), job, started_ms: NOW, ended_ms: NOW, core_ms: 1 , tests_ms: 0 }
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
    fn words(&self, proof: &Proof) -> Option<String> {
        let c5 = proof.place.commit == oid(5);
        let line = if self.undo == Undo::Another && c5 { "the page is blank" } else { "left is not right" };
        (proof.answer == Answer::Failed && !(self.undo == Undo::Silent && c5)).then(|| format!("---- t1 stdout ----\nthread 't1' panicked at tests/cart.rs:9:5:\n{line}\n\ntest result: FAILED. 0 passed"))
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
        let refused = self.at_push.is_some_and(|(name, _)| name.ends_with("~5"));
        if refused || self.at_push.is_some_and(|(name, _)| name.ends_with("~4")) || self.pending.swap(false, Ordering::SeqCst) {
            let coming = Since { change: self.at_push.map(|(name, _)| ChangeId(name.into())), commit: oid(4), paths: Default::default(), author: Some("ann".into()) };
            assert!((cure.stops)(&oid(4), &[coming]));
            return if refused { self.undo(change, because).map(Some) } else { Ok(None) };
        }
        self.lands_at_push();
        // The door reads main from git, not from the log.
        let outside = self.outside.iter().filter(|pushed| pushed.load(Ordering::SeqCst)).map(|_| Since { change: None, commit: oid(4), paths: [OWN_FILE.to_owned()].into(), author: None });
        let since: Vec<Since> = since(&self.log, cure.red_on).into_iter().chain(outside).collect();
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

/// danger: revert: an outside cure pushed during the proof has not reached the log when the change is to go.
#[test]
fn a_cure_seen_only_on_follow_spares_the_change() {
    let (came, _) = Main::hunt_with(None, true, false, false, Some(AtomicBool::new(false)), None, Undo::Same);
    assert!(came.out.is_empty() && came.end == Ending::Cured && came.on_c4 > 0, "{came:?}");
}

/// danger: reached-people: a proven bad change stays on main for a whole new proof because another one went out.
///
/// danger: revert: of a pair one went out while main was looked at, and the other half goes on that look, from before it went.
#[test]
fn one_that_went_out_behind_the_proof_owes_a_look_without_it() {
    for late in [false, true] {
        let (came, _) = Main::hunt(Some(true), false, true, late);
        assert_eq!((came.out.clone(), came.end, came.looks), (vec!["c2".to_owned()], Ending::TookOut, 1), "{late} {came:?}");
        // One that runs beside the round may have been sent there just as it was called off.
        assert!((1..=1 + usize::from(late)).contains(&came.on_c5), "asked again there: {late} {came:?}");
    }
    let (came, beats) = Main::hunt_with(Some(true), false, true, false, None, None, Undo::Pair);
    assert_eq!((came.out.clone(), came.end, came.on_c4), (Vec::new(), Ending::Cured, 1), "{came:?} {beats:?}");
    // Red there with other words, or with none that anybody knows, may be another one's: the proof made again shows that it is.
    for undo in [Undo::Another, Undo::Silent] {
        let (came, _) = Main::hunt_with(Some(true), false, true, false, None, None, undo);
        assert!(came.out.is_empty() && came.looks == 1 && came.on_c5 > 1, "{undo:?} {came:?}");
    }
    // The cure landed meanwhile: the look sees it, and nobody goes.
    let (came, _) = Main::hunt(Some(true), true, true, false);
    assert_eq!((came.out.clone(), came.end), (Vec::new(), Ending::Cured), "{came:?}");
}

/// danger: revert: the cure landed while the take-out was proven, and good work goes out of main.
///
/// danger: reached-people: a proven bad change stays on main while main is asked about landings that have nothing to do with it.
#[test]
fn only_what_may_be_the_cure_by_name_is_asked_before_going() {
    // c4 can reach the test, and that is all: the proof is enough. Nobody waits for the look beside the round, which may be there.
    for reached in [Some(true), None] {
        for late in [false, true] {
            let (came, _) = Main::hunt(reached, false, false, late);
            assert_eq!((came.out.clone(), came.end), (vec!["c2".to_owned()], Ending::TookOut), "{reached:?} {late} {came:?}");
            assert!(came.on_c4 <= usize::from(late), "{reached:?} {late} {came:?}");
        }
    }
    // It is asked there and stays. A landing that has nothing to do with it stops nothing and costs no ask.
    for (cures, lands, out, end) in [(true, ("c2~2", OWN_FILE), vec![], Ending::Cured), (false, ("c4", "elsewhere"), vec!["c2".to_owned()], Ending::TookOut), (true, ("c2~3", "elsewhere"), vec![], Ending::Cured), (false, ("c2~4", "elsewhere"), vec![], Ending::NoAnswer)] {
        let (came, beats) = Main::hunt_with(None, cures, false, false, None, Some(lands), Undo::Same);
        assert_eq!((came.out.clone(), came.end, came.on_c4 > 0), (out, end, cures), "{lands:?} {came:?} {beats:?}");
    }
    // In the test's own file, and no cure: it is asked once, and that is written down: which test, on which head, what it said,
    // how long it took. Then the change goes.
    let (came, beats) = Main::hunt_with(None, false, false, false, None, Some(("c4", OWN_FILE)), Undo::Same);
    assert_eq!((came.out.clone(), came.end, came.on_c4), (vec!["c2".to_owned()], Ending::TookOut, 1), "{came:?} {beats:?}");
    let looked = format!("{} on {}: red, 0 s", test_id(), oid(4));
    assert!(beats.contains(&looked), "{looked:?} {beats:?}");
}

/// danger: revert: what stopped the push was refused and the change went, and then main, green for that, is taken for cured by it.
#[test]
fn a_change_that_went_after_all_is_out() {
    let (came, beats) = Main::hunt_with(None, false, false, false, None, Some(("c2~5", OWN_FILE)), Undo::Same);
    assert_eq!((came.out.clone(), came.end), (vec!["c2".to_owned()], Ending::TookOut), "{came:?} {beats:?}");
    assert!(!beats.iter().any(|b| b.contains("which cured it") || b.contains("landed since it was last red")), "{beats:?}");
}

/// danger: revert: a look said red on c4 after the proof was made on c3. That answers for c4 and not for what lands behind it.
#[test]
fn a_push_is_held_against_the_newest_head_seen_red() {
    for (cures, lands, out, end) in [(false, ("c5", "elsewhere"), vec!["c2".to_owned()], Ending::TookOut), (true, ("c5", OWN_FILE), vec![], Ending::Cured)] {
        let (came, beats) = Main::hunt_with(None, cures, true, false, None, Some(lands), Undo::Same);
        assert_eq!((came.out.clone(), came.end, came.on_c4, came.on_c5 > 0), (out, end, 1, cures), "{lands:?} {came:?} {beats:?}");
    }
}
