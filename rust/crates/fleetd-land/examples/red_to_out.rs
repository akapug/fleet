//! How long a proven bad change stays on main: from its first red in the log to the commit that takes it out.
//!
//! The real engine stands over a toy main on a clock that runs 200 times as fast. Jobs take the minutes that fleet's take,
//! main moves all the while, and other changes go out. Every number is of the toy; only the difference between two commits of
//! the engine says something.
//!
//! cargo run --release -p fleetd-land --example red_to_out [SEEDS]
use fleetd_land::engine::{Conf, Engine};
use fleetd_land::kinds::*;
use fleetd_land::log::{Ending, Event, Log, Rows};
use fleetd_land::seams::{Ask, Enter, Listed, Run, Shop, Time};
use fleetd_land::take_out::{Made, Reach, Trees};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const FASTER: u64 = 200;
const BEGAN: u64 = 1_000_000_000;
/// The change that broke the test is the third to land.
const BAD: usize = 3;
const FILE: &str = "rust/one_copy.rs";
/// Nobody waits longer for one case.
const WALL_S: u64 = 5_400;

#[derive(Clone, Copy)]
struct Case {
    what: &'static str,
    lands_ms: u64,
    /// The words of the red name the file of the change behind it.
    named: bool,
    /// So many other changes that can reach the test go out while the first proof runs, one every so many seconds.
    others: usize,
}

struct Main {
    /// What landed, the oldest first: the change that each takes out, if it does.
    line: Vec<Landed>,
    out_at: BTreeMap<usize, usize>,
    /// Every commit: main up to this landing, without these changes.
    commits: Vec<(usize, BTreeSet<usize>)>,
}

struct Toy {
    case: Case,
    seed: u64,
    begun: Instant,
    log: Rows,
    main: Mutex<Main>,
    /// So many jobs asked this commit.
    jobs: Mutex<BTreeMap<usize, u64>>,
    core_s: AtomicU64,
    /// The first job without the bad change has begun, at this time.
    proving: AtomicU64,
    gone: AtomicUsize,
    out_ms: AtomicU64,
    ends: AtomicBool,
}

fn oid(n: usize) -> Oid {
    Oid::try_from(format!("{:040x}", n + 1)).expect("an id")
}
fn num(o: &Oid) -> usize {
    usize::from_str_radix(o.as_str(), 16).expect("a number") - 1
}
fn test(name: &str) -> TestId {
    TestId::try_from(["shop", "app", name].map(String::from)).expect("a test")
}
fn app() -> BTreeSet<String> {
    BTreeSet::from(["app".to_owned()])
}
fn dice(seed: u64, a: u64, b: u64) -> f64 {
    let mut z = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ a.wrapping_mul(0xD6E8_FEB8_6659_FD93) ^ b.wrapping_mul(0xA076_1D64_78BD_642F);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
}

impl Toy {
    fn new(case: Case, seed: u64) -> Self {
        let main = Main { line: vec![], out_at: BTreeMap::new(), commits: vec![] };
        let toy = Self { case, seed, begun: Instant::now(), log: Rows::default(), main: Mutex::new(main), jobs: Mutex::default(), core_s: AtomicU64::new(0), proving: AtomicU64::new(0), gone: AtomicUsize::new(0), out_ms: AtomicU64::new(0), ends: AtomicBool::new(false) };
        let first = toy.land(None).place;
        toy.log.append(BEGAN, Event::Listed { place: first.clone(), reads: ["bad", "good"].map(|n| (test(n), None)).into(), guards: vec![], gone: vec![] }).expect("a row");
        for check in [Check::Types(app().into()), Check::Test(test("bad")), Check::Test(test("good"))] {
            toy.log.append(BEGAN, Event::Answered(toy.proof(check, &first, "b0", "first", BEGAN))).expect("a row");
        }
        toy
    }
    fn main(&self) -> MutexGuard<'_, Main> {
        self.main.lock().expect("main")
    }
    fn land(&self, undoes: Option<usize>) -> Landed {
        let mut main = self.main();
        let n = main.line.len();
        let parent = main.line.last().map_or(0, |l| num(&l.place.commit));
        main.commits.push((n, BTreeSet::new()));
        let at = main.commits.len() - 1;
        let reaches = undoes.is_some() || self.case.others > 0 && [1, 2, 4].contains(&n) || dice(self.seed, n as u64, 1) < 0.2;
        let path = if n == BAD { FILE.to_owned() } else { format!("{}/{n}", if reaches { "near" } else { "far" }) };
        let l = Landed {
            change: ChangeId(format!("c{n}")),
            author: "ann".into(),
            place: Place { commit: oid(at), tree: oid(at), parent: oid(parent) },
            touched: Touched { paths: [path].into(), parts: app().into(), ..Touched::default() },
            chosen: vec![], asked_at_ms: 0, waited: vec![],
            undoes: undoes.map(|c| ChangeId(format!("c{c}"))),
            unread: false, none_owed: None,
            reader_ms: 0,
            lines: None,
            looked_at: None,
        };
        if let Some(c) = undoes {
            main.out_at.insert(c, n);
        }
        main.line.push(l.clone());
        self.log.append(self.now_ms(), Event::Landed(l.clone())).expect("a row");
        l
    }
    fn is_red(&self, at: usize) -> bool {
        let main = self.main();
        let (upto, away) = &main.commits[at];
        *upto >= BAD && !away.contains(&BAD) && main.out_at.get(&BAD).is_none_or(|n| n > upto)
    }
    fn proof(&self, check: Check, at: &Place, runner: &str, job: &str, started_ms: u64) -> Proof {
        let red = check == Check::Test(test("bad")) && self.is_red(num(&at.commit));
        Proof { check, place: at.clone(), answer: if red { Answer::Failed } else { Answer::Passed }, inputs: None, runner: runner.into(), job: job.into(), started_ms, ended_ms: self.now_ms(), core_ms: 1_000, tests_ms: 0 }
    }
    /// False: it was called off first.
    fn sleeps(&self, ms: u64, off: &AtomicBool) -> bool {
        let until = self.now_ms() + ms;
        while self.now_ms() < until {
            if off.load(Ordering::SeqCst) || self.ends.load(Ordering::SeqCst) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }
    /// A job waits its turn, builds and runs the test so often. One in ten takes three times as long.
    fn job_ms(&self, commit: usize, runs: usize) -> u64 {
        let n = { let mut jobs = self.jobs.lock().expect("jobs"); let n = jobs.entry(commit).or_default(); *n += 1; *n };
        let slow = if dice(self.seed, commit as u64, 100 + n) < 0.1 { 3.0 } else { 1.0 };
        let ms = 1000.0 * (8.0 + slow * (45.0 + 40.0 * dice(self.seed, commit as u64, 200 + n)) + 2.0 * runs as f64);
        self.core_s.fetch_add(ms as u64 / 1000, Ordering::SeqCst);
        ms as u64
    }
    fn main_moves(&self) {
        while !self.ends.load(Ordering::SeqCst) {
            // The others go out by their own clock, however seldom main moves else.
            if !self.sleeps(self.case.lands_ms.min(5_000), &self.ends) {
                return;
            }
            let due = ((self.now_ms() - BEGAN) / self.case.lands_ms) as usize;
            while self.main().line.len() < due {
                self.land(None);
            }
            let proving = self.proving.load(Ordering::SeqCst);
            let gone = self.gone.load(Ordering::SeqCst);
            if proving > 0 && gone < self.case.others && self.now_ms() >= proving + 15_000 + 45_000 * gone as u64 {
                // Some that landed before the bad one and some after it, all of them near.
                let which = [1, 4, 2][gone % 3];
                self.gone.fetch_add(1, Ordering::SeqCst);
                if self.main().line.len() > which {
                    self.land(Some(which));
                }
            }
        }
    }
}

impl Time for Toy {
    fn now_ms(&self) -> u64 {
        BEGAN + u64::try_from(self.begun.elapsed().as_micros()).expect("a time") * FASTER / 1000
    }
}
impl Run for Toy {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_but(asks, &BTreeSet::new())
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.run_until(asks, not_on, &AtomicBool::new(false))
    }
    fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
        let began = self.now_ms();
        let mut heads: BTreeMap<usize, usize> = BTreeMap::new();
        for a in asks {
            *heads.entry(num(&a.place.commit)).or_default() += 1;
        }
        let types = asks.iter().all(|a| matches!(a.check, Check::Types(_)));
        let ms = heads.iter().map(|(at, runs)| if types { 35_000 } else { self.job_ms(*at, *runs) }).max().unwrap_or(0);
        let without = |at: &usize| self.main().commits[*at].1.contains(&BAD);
        if !types && heads.keys().any(without) {
            let _ = self.proving.compare_exchange(0, began, Ordering::SeqCst, Ordering::SeqCst);
        }
        let done = self.sleeps(ms, off);
        if std::env::var_os("SAY").is_some() && !types {
            let named = |at: &usize| { let main = self.main(); let (upto, away) = &main.commits[*at]; format!("c{upto} less {away:?}") };
            println!("{} {} {:>5} to {:>5}: {:?}{}", self.case.what, self.seed, (began - BEGAN) / 1000, (self.now_ms() - BEGAN) / 1000, heads.iter().map(|(at, n)| (named(at), n)).collect::<Vec<_>>(), if done { "" } else { ", called off" });
        }
        if !done {
            return Vec::new();
        }
        // As fleet's runner does it, the runs of one head go to two boxes.
        let boxes: Vec<String> = (0..9).map(|i| format!("b{}", (began + i) % 9)).filter(|b| !not_on.contains(b)).collect();
        let runner = |i: usize| &boxes[i % 2];
        asks.iter().enumerate().map(|(i, a)| self.proof(a.check.clone(), &a.place, runner(i), &format!("{} {began} {}", runner(i), a.place.commit), began)).collect()
    }
    fn words(&self, proof: &Proof) -> Option<String> {
        let line = if self.case.named { format!("one_copy.rs:41: {FILE}: duplicate helper") } else { "left is not right".to_owned() };
        (proof.answer == Answer::Failed).then(|| format!("---- bad stdout ----\nthread 'bad' panicked at tests/cart.rs:9:5:\n{line}\n\ntest result: FAILED. 0 passed"))
    }
}
impl Shop for Toy {
    fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> {
        self.sleeps(40_000, &self.ends);
        Ok(["bad", "good"].map(|n| Listed { test: test(n), reads: None, danger: false, door: false }).into())
    }
}
impl Trees for Toy {
    fn place(&self, commit: &Oid) -> Result<Place, Fault> {
        let main = self.main();
        let at = num(commit);
        let upto = main.commits[at].0;
        Ok(if main.line[upto].place.commit == *commit { main.line[upto].place.clone() } else { Place { commit: oid(at), tree: oid(at), parent: main.line[upto].place.commit.clone() } })
    }
    fn without(&self, head: &Place, out: &[&Landed]) -> Result<Made, Fault> {
        let mut main = self.main();
        let (upto, mut away) = main.commits[num(&head.commit)].clone();
        away.extend(out.iter().filter_map(|l| l.change.0[1..].parse::<usize>().ok()));
        let at = main.commits.iter().rposition(|c| *c == (upto, away.clone())).unwrap_or_else(|| {
            main.commits.push((upto, away));
            main.commits.len() - 1
        });
        Ok(Made::Place(Place { commit: oid(at), tree: oid(at), parent: head.commit.clone() }))
    }
    fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> {
        Ok(None)
    }
    fn lines(&self, change: &Landed) -> Option<String> {
        (self.case.named && change.change.0 == format!("c{BAD}")).then(|| "+    assert!(duplicate_helper);".to_owned())
    }
}
impl Reach for Toy {
    fn reaches(&self, _: &TestId, touched: &Touched) -> Option<bool> {
        Some(touched.paths.iter().any(|p| p == FILE || p.starts_with("near")))
    }
}
impl Enter for Toy {
    fn enter(&self, _: &Change) -> Result<Entered, Fault> {
        Err(Fault("not asked".into()))
    }
    fn undo(&self, change: &ChangeId, because: &Because) -> Result<Entered, Fault> {
        let c: usize = change.0[1..].parse().map_err(|_| Fault("no such change".into()))?;
        self.sleeps(35_000, &self.ends);
        let undo = self.land(Some(c));
        self.log.append(self.now_ms(), Event::TakenOut { change: change.clone(), commit: undo.place.commit.clone(), because: because.clone(), reds: vec![] })?;
        assert_eq!(c, BAD, "a good change went out");
        self.out_ms.store(self.now_ms(), Ordering::SeqCst);
        Ok(Entered::Landed(Box::new(undo)))
    }
}

/// Seconds from the first red to out, what the jobs of the tests took, how hunts ended else, and how many others went out.
fn run(case: Case, seed: u64) -> (Option<u64>, u64, String, usize) {
    let toy = Toy::new(case, seed);
    // The numbers that fleet runs with.
    let conf: Conf = serde_json::from_value(serde_json::json!({
        "look_ms": 15_000, "again_ms": 1_800_000, "hunts_at_once": 4, "fall_with": 4,
        "behind": {"cores": 12, "round_ms": 1_800_000, "longest_age_ms": 21_600_000, "keep_ms": 86_400_000, "reruns": 1, "wall_ms": 3_600_000, "guess_core_ms": 500, "danger_weight": 4, "beat_ms": 60_000, "guard_ms": 3_600_000},
        "out": {"red_runs": 6, "green_runs": 3, "cure_runs": 5, "each_at_once": 4, "commits_a_round": 3, "ask_again": 1, "guilty_a_red": 2, "out_an_hour": 30, "core_ms_a_red": 20_000_000, "wall_ms": 2_400_000, "tests_at": ["tests/**"], "apart_ms": 120_000}
    }))
    .expect("settings");
    let over = || {
        let ends = self::ends(&toy);
        toy.ends.fetch_or(ends, Ordering::SeqCst);
        ends
    };
    let (_tell, hear) = channel();
    std::thread::scope(|s| {
        s.spawn(|| toy.main_moves());
        Engine { conf, enter: &toy, follow: &|| Ok(()), shop: &toy, types: &toy, types_wall_ms: 1_800_000, lints: false, trees: &toy, reach: &toy, log: &toy.log, time: &toy, over: &over, say: &|what| if std::env::var_os("SAY").is_some() { println!("{} {seed} {:>5} {what}", case.what, (toy.now_ms() - BEGAN) / 1000) } }.run(&hear);
    });
    let rows = toy.log.after(0, usize::MAX).expect("rows");
    let first = rows.iter().find_map(|e| if let Event::Answered(p) = &e.event { (p.answer == Answer::Failed && matches!(p.check, Check::Test(_))).then_some(e.at_ms) } else { None });
    let out = toy.out_ms.load(Ordering::SeqCst);
    let ends: Vec<String> = rows.iter().filter_map(|e| if let Event::Hunted { end, why, .. } = &e.event { (*end != Ending::TookOut).then(|| format!("{end:?} {}", why.clone().unwrap_or_default())) } else { None }).collect();
    (first.filter(|_| out > 0).map(|first| out.saturating_sub(first) / 1000), toy.core_s.load(Ordering::SeqCst), ends.join(" | "), toy.gone.load(Ordering::SeqCst))
}

fn ends(toy: &Toy) -> bool {
    toy.out_ms.load(Ordering::SeqCst) > 0 || toy.now_ms() > BEGAN + WALL_S * 1000
}

fn main() {
    let seeds: u64 = fleetd_infra::argv::process_args().first().and_then(|n| n.parse().ok()).unwrap_or(48);
    let cases = [
        Case { what: "every 90 s, named", lands_ms: 90_000, named: true, others: 0 },
        Case { what: "every 90 s, searched", lands_ms: 90_000, named: false, others: 0 },
        Case { what: "every 0.4 s, named", lands_ms: 400, named: true, others: 0 },
        Case { what: "every 0.4 s, searched", lands_ms: 400, named: false, others: 0 },
        Case { what: "every 90 s, named, three others go out", lands_ms: 90_000, named: true, others: 3 },
        Case { what: "every 0.4 s, named, three others go out", lands_ms: 400, named: true, others: 3 },
    ];
    println!("| case | middle s | nine of ten s | not out | jobs' seconds, middle | others out, all runs |\n|---|---|---|---|---|---|");
    for case in cases {
        // A few at a time: each is a dozen threads that mostly sleep.
        let mut came = Vec::new();
        for some in (0..seeds).collect::<Vec<_>>().chunks(12) {
            std::thread::scope(|s| {
                let runs: Vec<_> = some.iter().map(|&seed| s.spawn(move || run(case, seed))).collect();
                came.extend(runs.into_iter().map(|r| r.join().expect("a run")));
            });
        }
        for (_, _, ends, _) in came.iter().filter(|c| !c.2.is_empty()) {
            eprintln!("{}: {ends}", case.what);
        }
        let mut took: Vec<u64> = came.iter().map(|c| c.0.unwrap_or(WALL_S)).collect();
        let mut cost: Vec<u64> = came.iter().map(|c| c.1).collect();
        took.sort_unstable();
        cost.sort_unstable();
        let at = |v: &[u64], p: usize| v[(v.len() - 1) * p / 10];
        println!("| {} | {} | {} | {} | {} | {} |", case.what, at(&took, 5), at(&took, 9), came.iter().filter(|c| c.0.is_none()).count(), at(&cost, 5), came.iter().map(|c| c.3).sum::<usize>());
    }
}
