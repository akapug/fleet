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
    Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched: Default::default(), chosen: vec![], asked_at_ms: n as u64, waited: vec![], undoes, unread: false, none_owed: None, reader_ms: 0, lines: None }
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
        Proof { check: ask.check.clone(), place: ask.place.clone(), answer, inputs: None, runner: runner.into(), job, started_ms: now, ended_ms: now, core_ms: 1, tests_ms: 0 }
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

fn mk_proof(check: Check, place: &Place, answer: Answer, runner: &str, job: String, started_ms: u64, ended_ms: u64) -> Proof {
    Proof { check, place: place.clone(), answer, inputs: None, runner: runner.into(), job, started_ms, ended_ms, core_ms: 1, tests_ms: 0 }
}

/// danger: revert: a change goes out without both greens on `last_green` and a look at main, or for a test main has cured.
///
/// One look that says red is enough.
#[test]
fn one_look_after_the_proof_and_the_change_goes() {
    /// Three more that can reach the test land while c2 is looked at, and c2 is red.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Busy {
        No,
        /// The look answers before the proof ends, and they land behind it before that.
        Answered,
        /// They land before the proof ends, and the look is still out then.
        Before,
        /// They land after the proof has ended, and the look is still out.
        After,
    }
    struct W {
        log: Rows, cured: bool, second_fails: bool, c2_landed: AtomicBool,
        jobs: AtomicU64, out: Mutex<Vec<String>>,
        // And the heads that were looked at.
        busy: Busy, on: Mutex<Vec<Oid>>, proof_over: AtomicBool,
    }
    impl Time for W { fn now_ms(&self) -> u64 { NOW } }
    impl Shop for W { fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> { Ok(vec![]) } }
    impl Reach for W {
        // Asked first when the round that proves is over, whether what landed meanwhile can reach the test.
        fn reaches(&self, _: &TestId, _: &crate::kinds::Touched) -> Option<bool> { self.proof_over.store(true, Ordering::SeqCst); Some(true) }
    }
    impl Trees for W {
        fn place(&self, c: &Oid) -> Result<Place, Fault> { Ok(Place { commit: c.clone(), tree: c.clone(), parent: c.clone() }) }
        fn without(&self, _: &Place, out: &[&Landed]) -> Result<Made, Fault> {
            Ok(Made::Place(if out.iter().any(|l| l.change.0 == "c1") { place(900) } else { place(1) }))
        }
        fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> { Ok(None) }
    }
    impl Enter for W {
        fn enter(&self, _: &Change) -> Result<Entered, Fault> { Err(Fault("unused".into())) }
        fn undo(&self, c: &ChangeId, _: &Because) -> Result<Entered, Fault> {
            held(&self.out).push(c.0.clone());
            let undo = land(50, Some(c.clone()));
            self.log.append(NOW, Event::Landed(undo.clone())).unwrap();
            Ok(Entered::Landed(Box::new(undo)))
        }
    }
    impl Run for W {
        fn run(&self, asks: &[Ask]) -> Vec<Proof> { self.run_but(asks, &BTreeSet::new()) }
        fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
            // As fleet's runner does it, the runs of one head go to two boxes, so the round is the whole proof.
            let r = |a: &Ask| if not_on.contains("b1") || !not_on.contains("b2") && !std::ptr::eq(a, &asks[0]) { "b2" } else { "b1" };
            let at = &asks[0].place.commit;
            let p = |a: &Ask, ans| mk_proof(a.check.clone(), &a.place, ans, r(a), format!("j{}", self.jobs.fetch_add(1, Ordering::SeqCst)), NOW, NOW);
            if *at == oid(900) {
                if !self.c2_landed.swap(true, Ordering::SeqCst) { self.log.append(NOW, Event::Landed(land(2, None))).unwrap(); }
                return asks.iter().map(|a| p(a, Answer::Passed)).collect();
            }
            if (2..=5).any(|n| *at == oid(n)) {
                let first = { let mut on = held(&self.on); on.push(at.clone()); on.len() == 1 };
                let behind = self.busy != Busy::No && *at == oid(2);
                let proof_ends = || assert!(crate::testwait::seen(|| self.proof_over.load(Ordering::SeqCst)).is_some(), "the proof has no end");
                if behind && self.busy == Busy::After { proof_ends(); }
                for n in 3..=5 {
                    if behind && first { self.log.append(NOW, Event::Landed(land(n, None))).unwrap(); }
                }
                if behind && self.busy == Busy::Before { proof_ends(); }
                let ans = if self.cured && !behind { Answer::Passed } else { Answer::Failed };
                return asks.iter().map(|a| p(a, ans.clone())).collect();
            }
            if *at == oid(0) {
                let came = || self.log.after(0, usize::MAX).unwrap().iter().any(|e| match &e.event {
                    Event::Beat { part, .. } => self.busy == Busy::Answered && part == LOOK,
                    Event::Landed(l) => self.busy == Busy::Before && l.place.commit == oid(5),
                    _ => false,
                });
                let ready = || self.busy == Busy::No || came() || self.busy == Busy::After && !held(&self.on).is_empty();
                assert!(crate::testwait::seen(ready).is_some(), "c2 was not looked at beside the proof");
                return asks.iter().enumerate().map(|(i, a)| p(a, if i > 0 && self.second_fails { Answer::Failed } else { Answer::Passed })).collect();
            }
            asks.iter().map(|a| p(a, Answer::Failed)).collect()
        }
    }

    for (cured, second_fails, busy, want_end, want_out, want_on) in [
        (true, false, Busy::Before, Ending::Cured, vec![], vec![oid(2), oid(5)]),
        (false, false, Busy::After, Ending::TookOut, vec!["c1".to_owned()], vec![oid(2)]),
        (true, false, Busy::Answered, Ending::Cured, vec![], vec![oid(2), oid(5)]),
        (false, false, Busy::No, Ending::TookOut, vec!["c1".to_owned()], vec![oid(2)]),
        (true, false, Busy::No, Ending::Cured, vec![], vec![oid(2)]),
        (false, true, Busy::No, Ending::Unsteady, vec![], vec![]),
    ] {
        let test = TestId::try_from(["pkg", "suite", "t1"].map(String::from)).unwrap();
        let w = W { log: Rows::default(), cured, second_fails, c2_landed: false.into(), jobs: 0.into(), out: Mutex::default(), busy, on: Mutex::default(), proof_over: false.into() };
        // On a busy main c2 is there before the round that proves on c1, and the look beside that round reads it.
        w.c2_landed.store(busy != Busy::No, Ordering::SeqCst);
        for n in 0..=1 + usize::from(busy != Busy::No) { w.log.append(n as u64, Event::Landed(land(n, None))).unwrap(); }
        w.log.append(2, Event::Listed { place: place(1), reads: vec![(test.clone(), None)], guards: vec![], gone: vec![] }).unwrap();
        let mut conf = test_conf();
        (conf.out.red_runs, conf.out.green_runs, conf.out.cure_runs) = (2, 2, 2);
        let engine = Engine { conf, enter: &w, follow: &|| Ok(()), shop: &w, types: &w, types_wall_ms: 60_000, lints: false, trees: &w, reach: &w, log: &w.log, time: &w, over: &|| false, say: &|_| {} };
        let (board, trees) = (Board::default(), SharedTrees::new(&w));
        let broker = HuntBroker::new(&engine, &board, 4);
        let part = broker.register(1).pop().unwrap();
        let mark = |n: usize| crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 };
        let red = Red { old_words: None, test, last_green: Some(mark(0)), first_red: mark(1), between: vec![land(1, None)] };
        std::thread::scope(|s| {
            s.spawn(|| broker.dispatch_loop(s));
            let r = engine.hunt(&HuntCtx { board: &board, broker: &broker, trees: &trees }, &part, &red, None);
            drop(part); broker.stop(); r
        }).unwrap();
        let end = w.log.after(0, usize::MAX).unwrap().iter().rev().find_map(|e| if let Event::Hunted { end, .. } = &e.event { Some(*end) } else { None }).unwrap();
        let mut on = held(&w.on).clone();
        on.dedup();
        // An unsteady red is searched again alone, and what is looked at then is not asked here.
        if second_fails { on.clear(); }
        assert_eq!((held(&w.out).clone(), end, on), (want_out, want_end, want_on), "cured={cured} second_fails={second_fails} busy={busy:?}");
    }
}

/// danger: reached-people: main's red stays for minutes after its cure landed, because no look at main asks or answers.
/// Replays S5, S6, S12, S14, S19 from journal/2026-12-26-red-spells.md under the < 3 min (2 min build) bar.
#[test]
fn open_red_immediate_newest_head_look_replays_red_spells() {
    struct W {
        log: Rows, now: AtomicU64, cure_head: usize,
        hold: Option<Oid>, hold_started: AtomicBool, hold_off: AtomicUsize,
        built: Mutex<BTreeSet<Oid>>, dispatched: Mutex<Vec<(Oid, usize)>>, jobs: AtomicU64,
        // The held job answers once this is set, not only when it is called off.
        release: AtomicBool,
        // On the head of the cure no run answers before there are two.
        pair: bool,
    }
    impl W {
        fn new(cure_head: usize, hold: Option<Oid>) -> Self {
            Self { log: Rows::default(), now: NOW.into(), cure_head, hold, hold_started: false.into(), hold_off: 0.into(), built: Mutex::default(), dispatched: Mutex::default(), jobs: 0.into(), release: false.into(), pair: false }
        }
        fn land_touch(&self, n: usize, path: &str, undoes: Option<ChangeId>) {
            let mut l = land(n, undoes);
            l.touched.paths = [path.to_owned()].into();
            self.log.append(self.now.load(Ordering::SeqCst), Event::Landed(l)).unwrap();
        }
    }
    impl Time for W { fn now_ms(&self) -> u64 { self.now.load(Ordering::SeqCst) } }
    impl Shop for W { fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> { Ok(vec![]) } }
    impl Trees for W {
        fn place(&self, c: &Oid) -> Result<Place, Fault> { Ok(Place { commit: c.clone(), tree: c.clone(), parent: c.clone() }) }
        fn without(&self, h: &Place, _: &[&Landed]) -> Result<Made, Fault> { Ok(Made::Place(h.clone())) }
        fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> { Ok(None) }
    }
    impl Reach for W { fn reaches(&self, _: &TestId, t: &crate::kinds::Touched) -> Option<bool> { Some(!t.paths.contains("unrelated")) } }
    impl Enter for W {
        fn enter(&self, _: &Change) -> Result<Entered, Fault> { Err(Fault("unused".into())) }
        fn undo(&self, _: &ChangeId, _: &Because) -> Result<Entered, Fault> { Err(Fault("unused".into())) }
    }
    impl Run for W {
        fn run(&self, asks: &[Ask]) -> Vec<Proof> { self.run_but(asks, &BTreeSet::new()) }
        fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> { self.run_until(asks, not_on, &AtomicBool::new(false)) }
        fn run_until(&self, asks: &[Ask], _: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
            let at = asks[0].place.commit.clone();
            held(&self.dispatched).push((at.clone(), asks.len()));
            if self.hold.as_ref() == Some(&at) {
                self.hold_started.store(true, Ordering::SeqCst);
                let came = crate::testwait::seen(|| off.load(Ordering::SeqCst) || self.release.load(Ordering::SeqCst)).is_some();
                if off.load(Ordering::SeqCst) || !came {
                    self.hold_off.fetch_add(usize::from(came), Ordering::SeqCst);
                    return asks.iter().map(|a| mk_proof(a.check.clone(), &a.place, Answer::NotAnswered("called off".into()), "b1", format!("c{}", self.jobs.fetch_add(1, Ordering::SeqCst)), NOW, NOW)).collect();
                }
            }
            if self.pair && at == oid(self.cure_head) && crate::testwait::seen(|| held(&self.dispatched).iter().filter(|(c, _)| *c == at).count() > 1).is_none() {
                return asks.iter().map(|a| mk_proof(a.check.clone(), &a.place, Answer::NotAnswered("asked one after the other".into()), "b1", "p".into(), NOW, NOW)).collect();
            }
            let dur = if held(&self.built).insert(at.clone()) { 120_000 } else { 20_000 };
            let ended = self.now.fetch_add(dur, Ordering::SeqCst) + dur;
            let cured = (self.cure_head..=5).any(|n| at == oid(n));
            let ans = if cured { Answer::Passed } else { Answer::Failed };
            asks.iter().map(|a| mk_proof(a.check.clone(), &a.place, ans.clone(), "b1", format!("j{}", self.jobs.fetch_add(1, Ordering::SeqCst)), ended - dur, ended)).collect()
        }
    }
    let mk_tests = |n: usize| (0..n).map(|i| TestId::try_from(["pkg", "suite", &format!("t{i}")].map(String::from)).unwrap()).collect::<Vec<_>>();
    let open_count = |log: &Rows| { let mut r = crate::reds::Reds::default(); r.follow(log).unwrap(); r.open().len() };
    let run_hunts = |w: &W, slots: usize, mid: &dyn Fn(&Board)| {
        let done = AtomicBool::new(false);
        let over = || done.load(Ordering::SeqCst);
        let mut conf = test_conf();
        (conf.look_ms, conf.hunts_at_once) = (5, slots);
        // The engine gives a look `out.wall_ms` before a hunt goes beside it, and no order after that. This clock adds up what
        // runs side by side, so a look of 200 s was past the 60 s of `test_conf` while it still ran.
        conf.out.wall_ms = 86_400_000;
        let engine = Engine { conf, enter: w, follow: &|| Ok(()), shop: w, types: w, types_wall_ms: 60_000, lints: false, trees: w, reach: w, log: &w.log, time: w, over: &over, say: &|_| {} };
        let board = Board::default();
        let broker = HuntBroker::new(&engine, &board, slots);
        struct DoneOnDrop<'a>(&'a AtomicBool);
        impl Drop for DoneOnDrop<'_> { fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); } }
        std::thread::scope(|s| {
            let _stop = DoneOnDrop(&done);
            let h = s.spawn(|| engine.hunts_with(&board, &broker));
            mid(&board);
            assert!(crate::testwait::seen(|| open_count(&w.log) == 0).is_some(), "open reds did not close");
            done.store(true, Ordering::SeqCst);
            h.join().unwrap().unwrap();
        });
    };

    // Table replay: S5, S6, S12, S14, S19, and a main that lands faster than a look answers.
    for (label, n_reds, mode, want_grouped) in [
        ("S5", 1usize, "post_takeout", false),
        ("S6", 2, "post_takeout", true),
        ("S12", 6, "pre_word", true),
        ("S14", 7, "post_takeout", true),
        ("S19", 2, "mid_hunt", true),
        ("busy_main", 1, "busy", false),
        ("cure_beside", 1, "beside", false),
    ] {
        let tests = mk_tests(n_reds);
        let cure_head = if mode == "mid_hunt" { 4 } else { 3 };
        let cure_head = if matches!(mode, "busy" | "beside") { 4 } else { cure_head };
        let hold = match mode { "mid_hunt" => Some(oid(0)), "busy" | "beside" => Some(oid(2)), _ => None };
        let w = W { pair: mode == "beside", ..W::new(cure_head, hold) };
        w.land_touch(0, "inputs", None);
        w.log.append(0, Event::Listed { place: place(0), reads: tests.iter().map(|t| (t.clone(), None)).collect(), guards: vec![], gone: vec![] }).unwrap();
        for t in &tests { w.log.append(0, Event::Answered(mk_proof(Check::Test(t.clone()), &place(0), Answer::Passed, "b0", "g0".into(), 0, 0))).unwrap(); }
        w.land_touch(1, "inputs", None);
        if mode == "pre_word" {
            w.land_touch(2, "unrelated", None);
            w.land_touch(cure_head, "inputs", Some(ChangeId("c1".into())));
            for t in &tests { w.log.append(NOW, Event::Answered(mk_proof(Check::Test(t.clone()), &place(1), Answer::Failed, "b0", "r1".into(), NOW, NOW))).unwrap(); }
        } else {
            for t in &tests {
                for r in ["b0", "b1"] { w.log.append(NOW, Event::Answered(mk_proof(Check::Test(t.clone()), &place(1), Answer::Failed, r, format!("r_{r}"), NOW, NOW))).unwrap(); }
            }
            if matches!(mode, "post_takeout" | "busy" | "beside") {
                for t in &tests { w.log.append(NOW, Event::Hunted { test: t.clone(), first_red: oid(1), end: Ending::TookOut, guilty: Some(ChangeId("c1".into())), why: None }).unwrap(); }
                if mode == "post_takeout" {
                    w.land_touch(2, "unrelated", None);
                    w.land_touch(cure_head, "inputs", Some(ChangeId("c1".into())));
                } else {
                    w.land_touch(2, "elsewhere", None);
                }
            } else {
                w.land_touch(2, "inputs", None);
                w.log.append(NOW, Event::Listed { place: place(2), reads: tests.iter().map(|t| (t.clone(), None)).collect(), guards: vec![], gone: vec![] }).unwrap();
                for t in &tests {
                    for r in ["b0", "b1"] { w.log.append(NOW, Event::Answered(mk_proof(Check::Test(t.clone()), &place(2), Answer::Failed, r, format!("r2_{r}"), NOW, NOW))).unwrap(); }
                }
            }
        }
        let cure_at_ms = AtomicU64::new(NOW);
        run_hunts(&w, if mode == "busy" { 1 } else { 4 }, &|board| {
            if mode == "mid_hunt" {
                assert!(crate::testwait::seen(|| w.hold_started.load(Ordering::SeqCst)).is_some(), "{label}: held job never started");
                // The red's own look at c2 takes two minutes of this clock, which adds up what runs side by side: it is over before the cure lands.
                assert!(crate::testwait::seen(|| held(&w.built).contains(&oid(2))).is_some(), "{label}: c2 was never looked at");
                w.land_touch(3, "unrelated", None);
                cure_at_ms.store(w.now.load(Ordering::SeqCst), Ordering::SeqCst);
                w.land_touch(cure_head, "inputs", None);
                board.hunts_nudge.store(true, Ordering::SeqCst);
            }
            if mode == "busy" {
                // While c2 is looked at, a landing that can reach the test comes every 60 s of a 200 s look.
                assert!(crate::testwait::seen(|| w.hold_started.load(Ordering::SeqCst)).is_some(), "{label}: c2 was never asked");
                for n in 3..=5 {
                    w.now.fetch_add(60_000, Ordering::SeqCst);
                    w.land_touch(n, "elsewhere", None);
                }
                // Two wakes taken: the hunter has been all the way round with them.
                for _ in 0..2 {
                    board.hunts_nudge.store(true, Ordering::SeqCst);
                    assert!(crate::testwait::seen(|| !board.hunts_nudge.load(Ordering::SeqCst)).is_some(), "{label}: the hunter did not wake");
                }
                w.release.store(true, Ordering::SeqCst);
            }
            if mode == "beside" {
                assert!(crate::testwait::seen(|| w.hold_started.load(Ordering::SeqCst)).is_some(), "{label}: c2 was never asked");
                w.land_touch(3, "elsewhere", None);
                for _ in 0..2 {
                    board.hunts_nudge.store(true, Ordering::SeqCst);
                    assert!(crate::testwait::seen(|| !board.hunts_nudge.load(Ordering::SeqCst)).is_some(), "{label}: the hunter did not wake");
                }
                w.land_touch(cure_head, "inputs", None);
                board.hunts_nudge.store(true, Ordering::SeqCst);
                assert!(crate::testwait::seen(|| open_count(&w.log) == 0).is_some(), "{label}: closed while the look on c2 was out");
                w.release.store(true, Ordering::SeqCst);
            }
        });
        let rows = w.log.after(0, usize::MAX).unwrap();
        if mode == "busy" {
            // The look on c2 is never called off; the next one is asked on the newest head, whose look holds the cure.
            let mut on: Vec<Oid> = held(&w.dispatched).iter().map(|(c, _)| c.clone()).collect();
            on.dedup();
            assert_eq!((on, w.hold_off.load(Ordering::SeqCst)), (vec![oid(2), oid(5)], 0), "{label}: the looks");
            continue;
        }
        if mode == "beside" {
            // c4 touches what the guilty change touched: it is asked while the look on c2 is out, both runs at once, and closes the red.
            let on: Vec<Oid> = held(&w.dispatched).iter().map(|(c, _)| c.clone()).collect();
            assert_eq!(on, vec![oid(2), oid(4), oid(4)], "{label}: the looks");
            continue;
        }
        let first_green_ms = rows.iter().filter_map(|e| match &e.event {
            Event::Answered(p) if p.answer == Answer::Passed && p.place.commit == oid(cure_head) => Some(p.ended_ms),
            _ => None,
        }).min().expect("green pass logged on cure head");
        assert!(first_green_ms.saturating_sub(cure_at_ms.load(Ordering::SeqCst)) < 180_000, "{label}: >= 3 min bar");
        let on_cure: Vec<usize> = held(&w.dispatched).iter().filter(|(c, _)| *c == oid(cure_head)).map(|(_, n)| *n).collect();
        let max_batch = on_cure.iter().copied().max().unwrap_or(0);
        assert_eq!(max_batch, if want_grouped { n_reds } else { 1 }, "{label}: batching {on_cure:?}");
        let skip = oid(if mode == "mid_hunt" { 3 } else { 2 });
        assert!(!held(&w.dispatched).iter().any(|(c, _)| *c == skip), "{label}: unrelated landing triggered look");
        if mode == "post_takeout" {
            assert!(!rows.iter().any(|e| matches!(&e.event, Event::Hunted { end: Ending::Cured, .. })), "{label}: overwrote TookOut");
        }
        if mode == "mid_hunt" {
            assert!(w.hold_off.load(Ordering::SeqCst) >= 1, "{label}: the hunt's job was not called off");
        }
    }
}
