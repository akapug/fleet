//! Each answer of a hunting round is logged and used as soon as its job ends, not when the slowest job ends;
//! once the answers in hand decide the question, remaining jobs are called off and count as no answer and no red.
use super::looked::{oid, place};
use super::tests::test_conf;
use super::*;
use crate::log::Rows;
use crate::seams::Listed;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

const NOW: u64 = 1_000_000_000;
const FILE: &str = "rust/one_copy.rs";
const WITHOUT_BAD: usize = 900;

fn tid() -> TestId {
    TestId::try_from(["pkg", "suite", "t1"].map(String::from)).unwrap()
}

fn land(n: usize, path: &str, undoes: Option<ChangeId>) -> Landed {
    let touched = crate::kinds::Touched { paths: [path.to_owned()].into(), ..Default::default() };
    Landed {
        change: ChangeId(format!("c{n}")),
        author: "ann".into(),
        place: place(n),
        touched,
        chosen: vec![],
        asked_at_ms: n as u64,
        waited: vec![],
        undoes,
        unread: false,
        none_owed: None,
        reader_ms: 0,
        lines: None,
        looked_at: None,
    }
}

struct Main {
    log: Rows,
    /// Commit index that broke the test.
    bad: usize,
    /// A guard makes this commit green, then the next change disables it.
    guarded: Option<usize>,
    /// Commits whose jobs wait for `off` (the slow neighbours in the hunting round).
    slow_commits: BTreeSet<Oid>,
    /// Whether `words()` names `FILE` so `settle` tries `without` in the opening round.
    named: bool,
    /// Number of slow jobs that observed `off == true` (called off).
    called_off: AtomicUsize,
    /// Number of slow jobs that timed out without ever seeing `off == true`.
    timed_out: AtomicUsize,
    /// Fast answers were already in `log` while a slow job was still blocked on `off`.
    fast_logged_before_slow_ended: AtomicBool,
    /// If set, this commit returns `NotAnswered` on its first run; other commits wait for that first run to finish first.
    not_answered_once: Option<(Oid, AtomicBool)>,
    jobs: AtomicU64,
    out: Mutex<Vec<String>>,
}

impl Main {
    fn proof(&self, ask: &Ask, runner: &str, job: String, answer: Answer) -> Proof {
        Proof {
            check: ask.check.clone(),
            place: ask.place.clone(),
            answer,
            inputs: None,
            runner: runner.into(),
            job,
            started_ms: NOW,
            ended_ms: NOW,
            core_ms: 1,
            tests_ms: 0,
        }
    }

    fn commit_is_red(&self, commit: &Oid) -> bool {
        if *commit == oid(WITHOUT_BAD) {
            return false;
        }
        let n = usize::from_str_radix(commit.as_str(), 16).unwrap_or(1) - 1;
        n >= self.bad && n < 50 && self.guarded != Some(n)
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
        self.run_until(asks, not_on, &AtomicBool::new(false))
    }
    fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
        let boxes: Vec<&str> = ["b1", "b2", "b3"].into_iter().filter(|b| !not_on.contains(*b)).collect();
        let at = &asks[0].place.commit;
        if let Some((target, fired)) = &self.not_answered_once {
            if at == target && !fired.swap(true, Ordering::SeqCst) {
                return asks.iter().enumerate().map(|(i, a)| self.proof(a, boxes[i % boxes.len()], format!("na{}", self.jobs.fetch_add(1, Ordering::SeqCst)), Answer::NotAnswered("transient".into()))).collect();
            }
            if at != target {
                let until = Instant::now() + Duration::from_secs(2);
                while !fired.load(Ordering::SeqCst) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
        if self.slow_commits.contains(at) {
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until {
                if self.log.after(0, usize::MAX).unwrap().iter().any(|e| {
                    matches!(
                        &e.event,
                        Event::Answered(p) if p.place.commit == oid(WITHOUT_BAD) && p.answer == Answer::Passed
                    )
                }) {
                    self.fast_logged_before_slow_ended.store(true, Ordering::SeqCst);
                }
                if off.load(Ordering::SeqCst) {
                    self.called_off.fetch_add(1, Ordering::SeqCst);
                    // Return a synthetic Failed proof to verify a called-off job is NEVER logged as an answer or red.
                    return asks
                        .iter()
                        .enumerate()
                        .map(|(i, a)| {
                            let job = format!("cancelled_job_{}", self.jobs.fetch_add(1, Ordering::SeqCst));
                            self.proof(a, boxes[i % boxes.len()], job, Answer::Failed)
                        })
                        .collect();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            self.timed_out.fetch_add(1, Ordering::SeqCst);
        }
        let red = self.commit_is_red(at);
        asks.iter()
            .enumerate()
            .map(|(i, a)| {
                let job = format!("job{}", self.jobs.fetch_add(1, Ordering::SeqCst));
                self.proof(a, boxes[i % boxes.len()], job, if red { Answer::Failed } else { Answer::Passed })
            })
            .collect()
    }
    fn words(&self, proof: &Proof) -> Option<String> {
        if proof.answer != Answer::Failed {
            return None;
        }
        let line = if self.named { format!("one_copy.rs:41: {FILE}: duplicate helper") } else { "boom".to_owned() };
        Some(format!("---- t1 stdout ----\nthread 't1' panicked at tests/t.rs:9:5:\n{line}\n\ntest result: FAILED. 0 passed"))
    }
}

impl Shop for Main {
    fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> {
        Ok(vec![Listed { test: tid(), reads: None, danger: false, door: false }])
    }
}

impl Trees for Main {
    fn place(&self, commit: &Oid) -> Result<Place, Fault> {
        Ok(Place { commit: commit.clone(), tree: commit.clone(), parent: commit.clone() })
    }
    fn without(&self, head: &Place, out: &[&Landed]) -> Result<Made, Fault> {
        let cures = |l: &&Landed| l.place.commit == oid(self.bad) || self.guarded.is_some_and(|n| l.place.commit == oid(n + 1));
        Ok(Made::Place(if out.iter().any(cures) { place(WITHOUT_BAD) } else { head.clone() }))
    }
    fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> {
        Ok(None)
    }
    fn lines(&self, change: &Landed) -> Option<String> {
        (self.named && change.change.0 == format!("c{}", self.bad)).then(|| "+    assert!(duplicate_helper);".to_owned())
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
        held(&self.out).push(change.0.clone());
        let undo = land(50, "undo", Some(change.clone()));
        self.log.append(NOW, Event::Landed(undo.clone())).unwrap();
        Ok(Entered::Landed(Box::new(undo)))
    }
}

/// danger: stuck: a slow neighbour in the opening round holds back already-deciding answers and is never called off;
/// danger: revert: a job called off is logged as an answer or red.
#[test]
fn a_deciding_answer_in_a_hunting_round_proceeds_and_calls_off_the_slow_neighbour() {
    let mut conf = test_conf();
    conf.out.red_runs = 6;
    conf.out.green_runs = 3;
    conf.out.cure_runs = 5;
    // c2 and c3 both touch FILE and c4 lands after them, so the opening round also asks main right after c2 (oid(2))
    // and right after c3 (oid(3)). Once without(c3) passes, oid(3) fails, and last_green passes, c3 is proven and the
    // slow neighbour oid(2) is called off without waiting.
    let main = Main {
        log: Rows::default(),
        bad: 3,
        guarded: None,
        slow_commits: BTreeSet::from([oid(2)]),
        named: true,
        called_off: AtomicUsize::new(0),
        timed_out: AtomicUsize::new(0),
        fast_logged_before_slow_ended: AtomicBool::new(false),
        not_answered_once: None,
        jobs: AtomicU64::new(0),
        out: Mutex::default(),
    };
    for (n, path) in [(0, "base"), (1, "a"), (2, FILE), (3, FILE), (4, "b")] {
        main.log.append(n as u64, Event::Landed(land(n, path, None))).unwrap();
    }
    main.log.append(5, Event::Listed { place: place(4), reads: vec![(tid(), None)], guards: vec![], gone: vec![] }).unwrap();
    // First red in log on c4 so `named()` sees the failure words naming `FILE`.
    main.log
        .append(
            6,
            Event::Answered(Proof {
                check: Check::Test(tid()),
                place: place(4),
                answer: Answer::Failed,
                inputs: None,
                runner: "b0".into(),
                job: "first_red".into(),
                started_ms: NOW.saturating_sub(1_000_000),
                ended_ms: NOW.saturating_sub(1_000_000),
                core_ms: 1, tests_ms: 0 }),
        )
        .unwrap();

    let engine = Engine {
        conf,
        enter: &main,
        follow: &|| Ok(()),
        shop: &main,
        types: &main,
        types_wall_ms: 60_000,
        lints: false,
        trees: &main,
        reach: &main,
        log: &main.log,
        time: &main,
        over: &|| false,
        say: &|_| {},
    };
    let board = Board::default();
    let broker = HuntBroker::new(&engine, &board, 4);
    let part = broker.register(1).pop().unwrap();
    let trees = SharedTrees::new(&main);
    let mark = |n: usize| crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 };
    let between = vec![land(1, "a", None), land(2, FILE, None), land(3, FILE, None), land(4, "b", None)];
    let red = Red { old_words: None, test: tid(), last_green: Some(mark(0)), first_red: mark(4), between };

    std::thread::scope(|s| {
        s.spawn(|| broker.dispatch_loop(s));
        let res = engine.hunt(&HuntCtx { board: &board, broker: &broker, trees: &trees }, &part, &red, None);
        drop(part);
        broker.stop();
        res
    })
    .unwrap();

    let rows = main.log.after(0, usize::MAX).unwrap();
    let end = rows.iter().rev().find_map(|e| if let Event::Hunted { end, .. } = &e.event { Some(*end) } else { None }).unwrap();
    assert_eq!((held(&main.out).clone(), end), (vec!["c3".to_owned()], Ending::TookOut));
    assert!(main.called_off.load(Ordering::SeqCst) >= 1, "slow neighbour job was never called off (timed_out={})", main.timed_out.load(Ordering::SeqCst));
    assert_eq!(main.timed_out.load(Ordering::SeqCst), 0, "slow job ran to timeout instead of being called off");
    assert!(main.fast_logged_before_slow_ended.load(Ordering::SeqCst), "fast answer was not logged before slow neighbour ended");
    // A job called off counts as no answer and no red.
    let cancelled_logged = rows.iter().any(|e| matches!(&e.event, Event::Answered(p) if p.job.starts_with("cancelled_job_") || p.place.commit == oid(2)));
    assert!(!cancelled_logged, "called-off job was logged as an answer or red");
}

/// danger: revert: red_again confirms a red from a failure on another commit or the same runner, skipping the second-box check.
#[test]
fn red_again_ignores_failures_on_other_commits_or_same_runner() {
    let mut conf = test_conf();
    conf.behind.reruns = 1;
    let main = Main {
        log: Rows::default(),
        bad: 99, // commit 3 passes when run on another box
        guarded: None,
        slow_commits: BTreeSet::new(),
        named: false,
        called_off: AtomicUsize::new(0),
        timed_out: AtomicUsize::new(0),
        fast_logged_before_slow_ended: AtomicBool::new(false),
        not_answered_once: None,
        jobs: AtomicU64::new(0),
        out: Mutex::default(),
    };
    let since = main.log.append(1, Event::Landed(land(3, "a", None))).unwrap();
    // Failure on a different commit and failure on the same runner must not confirm place(3).
    let fail = |n, r: &str| Event::Answered(Proof { check: Check::Test(tid()), place: place(n), answer: Answer::Failed, inputs: None, runner: r.into(), job: format!("j_{n}_{r}"), started_ms: NOW, ended_ms: NOW, core_ms: 1 , tests_ms: 0 });
    main.log.append(2, fail(2, "b2")).unwrap();
    main.log.append(3, fail(3, "b0")).unwrap();
    let engine = Engine { conf, enter: &main, follow: &|| Ok(()), shop: &main, types: &main, types_wall_ms: 60_000, lints: false, trees: &main, reach: &main, log: &main.log, time: &main, over: &|| false, say: &|_| {} };
    let board = Board::default();
    let broker = HuntBroker::new(&engine, &board, 2);
    let part = broker.register(1).pop().unwrap();
    let trees = SharedTrees::new(&main);
    let mark = |n: usize| crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 };
    let red = Red { old_words: None, test: tid(), last_green: Some(mark(0)), first_red: mark(3), between: vec![land(3, "a", None)] };
    let last = LastRed { head: 3, place: place(3), times: 1, runners: BTreeSet::from(["b0".to_owned()]), seq: since };
    let confirmed = std::thread::scope(|s| {
        s.spawn(|| broker.dispatch_loop(s));
        let res = engine.red_again(&HuntCtx { board: &board, broker: &broker, trees: &trees }, &part, &red, &last, 1, since);
        drop(part);
        broker.stop();
        res
    }).unwrap();
    assert!(!confirmed, "wrong-commit and same-runner failures must not confirm red_again");
    assert_eq!(main.jobs.load(Ordering::SeqCst), 1, "must run a second-box job");
}

/// danger: false-green: a transient NotAnswered on before_it makes confirm abort ask_stream early and skip ask_again retries.
#[test]
fn confirm_retries_transient_not_answered_instead_of_early_abort() {
    let mut conf = test_conf();
    conf.out.red_runs = 1; conf.out.green_runs = 1; conf.out.cure_runs = 1; conf.out.ask_again = 1;
    let main = Main {
        log: Rows::default(), bad: 1, guarded: None, slow_commits: BTreeSet::new(), named: false,
        called_off: AtomicUsize::new(0), timed_out: AtomicUsize::new(0),
        fast_logged_before_slow_ended: AtomicBool::new(false),
        not_answered_once: Some((oid(0), AtomicBool::new(false))),
        jobs: AtomicU64::new(0), out: Mutex::default(),
    };
    main.log.append(0, Event::Landed(land(0, "base", None))).unwrap();
    main.log.append(1, Event::Landed(land(1, "bad", None))).unwrap();
    main.log.append(2, Event::Listed { place: place(1), reads: vec![(tid(), None)], guards: vec![], gone: vec![] }).unwrap();
    let engine = Engine { conf, enter: &main, follow: &|| Ok(()), shop: &main, types: &main, types_wall_ms: 60_000, lints: false, trees: &main, reach: &main, log: &main.log, time: &main, over: &|| false, say: &|_| {} };
    let board = Board::default();
    let broker = HuntBroker::new(&engine, &board, 4);
    let part = broker.register(1).pop().unwrap();
    let trees = SharedTrees::new(&main);
    let mark = |n: usize| crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 };
    let red = Red { old_words: None, test: tid(), last_green: Some(mark(0)), first_red: mark(1), between: vec![land(1, "bad", None)] };
    std::thread::scope(|s| {
        s.spawn(|| broker.dispatch_loop(s));
        let res = engine.hunt(&HuntCtx { board: &board, broker: &broker, trees: &trees }, &part, &red, None);
        drop(part);
        broker.stop();
        res
    }).unwrap();
    let rows = main.log.after(0, usize::MAX).unwrap();
    let end = rows.iter().rev().find_map(|e| if let Event::Hunted { end, .. } = &e.event { Some(*end) } else { None }).unwrap();
    assert_eq!((held(&main.out).clone(), end), (vec!["c1".to_owned()], Ending::TookOut));
}

/// Deliver one answer at a time. Delay all but the first run on the head before the changes,
/// or all of them when `hold_all_before` is set.
struct InOrder<'a> {
    main: &'a Main,
    /// The test is red on the head before the changes too.
    red_before: bool,
    /// A later run on the head before contradicts the first pass.
    late_red: bool,
    /// Hold every run on `oid(0)` until after all other asks in the round have answered.
    hold_all_before: bool,
    /// The first run on this commit gets no answer.
    silent_once: Option<(Oid, AtomicBool)>,
    calls: Mutex<Vec<Vec<Oid>>>,
}

impl Run for InOrder<'_> {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        // One job an ask: `Main` answers a whole job by its first ask's commit.
        let mut proofs: Vec<Proof> = asks.iter().flat_map(|a| self.main.run_but(std::slice::from_ref(a), &BTreeSet::new())).collect();
        for (i, p) in proofs.iter_mut().enumerate() {
            // Two boxes: one box's word alone takes nobody out.
            p.runner = format!("b{}", 1 + i % 2);
            if self.red_before && p.place.commit == oid(0) {
                p.answer = Answer::Failed;
            }
            if self.silent_once.as_ref().is_some_and(|(at, done)| *at == p.place.commit && !done.swap(true, Ordering::SeqCst)) {
                p.answer = Answer::NotAnswered("no box".into());
            }
        }
        proofs
    }
    fn run_each(&self, asks: &[Ask], _: &BTreeSet<String>, _: bool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        held(&self.calls).push(asks.iter().map(|a| a.place.commit.clone()).collect());
        // Preserve commit order in a bisect round, so a fast red can precede a later green.
        let (mut before, mut rest): (Vec<_>, Vec<_>) = self.run(asks).into_iter().enumerate().partition(|(_, p)| p.place.commit == oid(0));
        if self.late_red && before.len() > 1 {
            before[1].1.answer = Answer::Failed;
        }
        if !self.hold_all_before && !before.is_empty() {
            rest.insert(0, before.remove(0));
        }
        for answer in rest.into_iter().chain(before) {
            if !said(vec![answer]) {
                break;
            }
        }
    }
    fn words(&self, proof: &Proof) -> Option<String> {
        self.main.words(proof)
    }
}

fn in_order(main: &Main, red_before: bool, silent_once: Option<usize>) -> InOrder<'_> {
    InOrder {
        main,
        red_before,
        late_red: false,
        hold_all_before: false,
        silent_once: silent_once.map(|n| (oid(n), AtomicBool::new(false))),
        calls: Mutex::default(),
    }
}

fn plain_main(bad: usize, named: bool, lands: usize) -> Main {
    let main = Main {
        log: Rows::default(),
        bad,
        guarded: None,
        slow_commits: BTreeSet::new(),
        named,
        called_off: AtomicUsize::new(0),
        timed_out: AtomicUsize::new(0),
        fast_logged_before_slow_ended: AtomicBool::new(false),
        not_answered_once: None,
        jobs: AtomicU64::new(0),
        out: Mutex::default(),
    };
    for n in 0..=lands {
        let path = if named && n == bad { FILE.to_owned() } else { format!("p{n}") };
        main.log.append(n as u64, Event::Landed(land(n, &path, None))).unwrap();
    }
    if named {
        // The first red's own words name the change.
        let ask = Ask { check: Check::Test(tid()), place: place(lands), why: For::Blame, change: None, wall_ms: 1 };
        let first = main.proof(&ask, "b0", "first_red".into(), Answer::Failed);
        main.log.append(lands as u64 + 1, Event::Answered(first)).unwrap();
    }
    main
}

fn hunted(main: &Main, run: &InOrder<'_>, lands: usize, named: bool) -> crate::take_out::Hunt {
    let mut set = test_conf().out;
    (set.red_runs, set.green_runs, set.cure_runs, set.each_at_once, set.commits_a_round) = (2, 3, 2, 0, 3);
    let mark = |n: usize| crate::clocks::Mark { head: n as u64, commit: oid(n), at_ms: n as u64 };
    let between = (1..=lands).map(|n| land(n, &if named && n == main.bad { FILE.to_owned() } else { format!("p{n}") }, None)).collect();
    let red = Red { old_words: None, test: tid(), last_green: Some(mark(0)), first_red: mark(lands), between };
    let going = Default::default();
    crate::take_out::Blame { set, run, has: &|_, _| Ok(true), trees: main, reach: main, enter: main, log: &main.log, time: main, going: &going }.hunt(&red).unwrap()
}

/// danger: revert: one red on the head before the change is in hand, its other runs are called off, and the change goes.
#[test]
fn a_red_before_the_change_in_hand_holds_the_take_out_until_all_answered() {
    let main = plain_main(1, false, 1);
    let end = hunted(&main, &in_order(&main, true, None), 1, false).end;
    assert_eq!((held(&main.out).clone(), end), (vec![], crate::take_out::End::NoChange));
}

/// danger: revert: the same in the opening round, where the red's own words name a change.
#[test]
fn a_red_on_the_last_green_in_hand_holds_a_named_take_out_until_all_answered() {
    let main = plain_main(2, true, 2);
    let end = hunted(&main, &in_order(&main, true, None), 2, true).end;
    assert_eq!((held(&main.out).clone(), end), (vec![], crate::take_out::End::NoChange));
}

/// danger: stuck: in a multi-commit round one with no answer counted as answered, and it was never asked again.
#[test]
fn a_bisect_run_nobody_answered_is_asked_again() {
    let main = plain_main(2, false, 8);
    let run = in_order(&main, false, Some(2));
    hunted(&main, &run, 8, false);
    let calls = held(&run.calls);
    let at = calls.iter().position(|c| *c == vec![oid(2), oid(4), oid(6)]).expect("a round of three commits");
    assert_eq!(calls[at + 1], vec![oid(2)]);
}

/// danger: revert: a fast red hides a later green and takes out the innocent feature instead of the guard removal.
#[test]
fn wide_bisect_waits_for_a_later_green_before_taking_out_a_change() {
    // c1 enables A (red), c2 guards it (green), c3 disables the guard (red).
    // Removing either c1 or c3 passes confirmation, so only c2 separates them.
    let mut main = plain_main(1, false, 3);
    main.guarded = Some(2);
    let run = in_order(&main, false, None);
    let end = hunted(&main, &run, 3, false).end;
    assert!(held(&run.calls).contains(&vec![oid(1), oid(2)]));
    assert_eq!(held(&main.out).as_slice(), ["c3"]);
    assert_eq!(end, crate::take_out::End::Out { changes: vec![ChangeId("c3".into())], together: vec![] });
}

/// danger: revert: one pass on the head before the change hides a later failure in the same round.
#[test]
fn a_late_red_after_a_pass_prevents_both_single_and_named_take_outs() {
    for (lands, named) in [(1, false), (2, true)] {
        for (red_before, expected) in [(true, crate::take_out::End::NoChange), (false, crate::take_out::End::Unsteady)] {
            let main = plain_main(lands, named, lands);
            let mut run = in_order(&main, red_before, None);
            run.hold_all_before = true;
            run.late_red = true;
            let end = hunted(&main, &run, lands, named).end;
            assert_eq!((held(&main.out).clone(), end), (vec![], expected));
        }
    }
}
