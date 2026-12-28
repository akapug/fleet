//! What each part of the engine holds, with so many landings of a real log behind it: `heap_parts LOG 1000 5000 10000`.
//! LOG is the engine's own (`climb-out/toy0.jsonl` of real_climb, unpacked). Bytes as asked of the allocator, not the pages it keeps.

use fleetd_land::choose::{FromLog, Rules};
use fleetd_land::clocks::Clocks;
use fleetd_land::enter::{Door, Limits, Others};
use fleetd_land::heads::Reds;
use fleetd_land::joined::Builds;
use fleetd_land::kinds::*;
use fleetd_land::log::{Entry, Event, Log, Rows};
use fleetd_land::seams::{Ask, Choose, Listed, Past, Run, Shop, Time};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Instant;

struct Counts;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static HIGH: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is System's own; only two numbers are kept beside it.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counts {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        HIGH.fetch_max(LIVE.fetch_add(layout.size(), Relaxed) + layout.size(), Relaxed);
        // SAFETY: the caller's layout, passed through.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: the caller's pointer and layout, passed through.
        unsafe { System.dealloc(at, layout) }
    }
}
#[global_allocator]
static COUNTS: Counts = Counts;

/// What `make` gives, with the bytes that stay and the most it held meanwhile, in MB, and how long it took.
fn say<T>(landings: usize, part: &str, make: impl FnOnce() -> T) -> T {
    let (was, begun) = (LIVE.load(Relaxed), Instant::now());
    HIGH.store(was, Relaxed);
    let made = make();
    let ms = begun.elapsed().as_secs_f64() * 1000.0;
    let mb = |now: usize| now.saturating_sub(was) as f64 / 1e6;
    println!("PART {landings} | {part} | {:.1} MB stay | {:.1} MB at most | {ms:.1} ms", mb(LIVE.load(Relaxed)), mb(HIGH.load(Relaxed)));
    made
}

struct Idle;
impl Run for Idle {
    fn run(&self, _: &[Ask]) -> Vec<Proof> {
        vec![]
    }
}
impl Shop for Idle {
    fn list(&self, _: &Place) -> Result<Vec<Listed>, Fault> {
        Err(Fault("nothing is listed here".into()))
    }
}
impl Time for Idle {
    fn now_ms(&self) -> u64 {
        u64::MAX / 2
    }
}
/// The rows, and nothing is written.
struct Kept(Rows);
impl Log for Kept {
    fn append(&self, _: u64, _: Event) -> Result<u64, Fault> {
        Ok(0)
    }
    fn after(&self, seq: u64, limit: usize) -> Result<Vec<Entry>, Fault> {
        self.0.after(seq, limit)
    }
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@localhost"]).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn main() {
    let mut args = fleetd_infra::argv::process_args().into_iter();
    let text = std::fs::read_to_string(args.next().expect("the engine's log")).unwrap();
    let dir = std::env::temp_dir().join(format!("heap-parts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "head"]);
    let head = git(&dir, &["rev-parse", "HEAD"]);
    for n in args.map(|n| n.parse::<usize>().unwrap()) {
        // The log until its n-th landing. That one is the head of the store here, so that a door opens on it.
        let lines: Vec<&str> = text.lines().collect();
        let landings: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| l.contains("\"event\":{\"landed\"")).map(|(at, _)| at).collect();
        let n = n.min(landings.len());
        let last = landings[n - 1];
        let mut row: serde_json::Value = serde_json::from_str(lines[last]).unwrap();
        row["event"]["landed"]["place"]["commit"] = head.as_str().into();
        let path = dir.join("log.jsonl");
        std::fs::write(&path, lines[..last].iter().map(|l| format!("{l}\n")).chain([format!("{row}\n")]).collect::<String>()).unwrap();
        println!("LOG {n} landings | {} rows | {:.1} MB in the file", last + 1, std::fs::metadata(&path).unwrap().len() as f64 / 1e6);

        let rows = say(n, "the log's own rows", || Arc::new(Kept(Rows::open(&path).unwrap())));
        let all = say(n, "one whole walk of the log (pointers)", || rows.after(0, usize::MAX).unwrap());
        drop(say(n, "every landing copied once", || all.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l.clone()) } else { None }).collect::<Vec<Landed>>()));
        drop(say(n, "Builds made anew (each look of a hunt; held by the door, behind, mend)", || {
            let mut b = Builds::default();
            b.read(&all);
            b
        }));
        let past = say(n, "every test's proof, folded (Book.past)", || {
            let mut past = Past::default();
            for e in &all {
                match &e.event {
                    Event::Answered(p) => {
                        if let Check::Test(t) = &p.check {
                            past.record(t, &p.place.commit, &p.answer, p.core_ms);
                        }
                    }
                    Event::PassedBatch(b) => {
                        for item in &b.tests {
                            past.record(&item.test, &b.place.commit, &Answer::Passed, item.core_ms.unwrap_or(b.core_ms));
                        }
                    }
                    _ => {}
                }
            }
            past
        });
        let choose = FromLog::new(Rules::default(), rows.clone());
        let touched = Touched { paths: ["a001/m.py".to_owned()].into(), parts: ["a001".to_owned()].into(), ..Touched::default() };
        let place = all.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { Some(l.place.clone()) } else { None }).unwrap();
        say(n, "the choice of tests, first time (FromLog)", || choose.choose(&place, &touched, &past, 1000));
        say(n, "the choice of tests, each later one", || choose.choose(&place, &touched, &past, 1000));
        drop((past, choose));
        drop(say(n, "heads cache", || fleetd_land::heads::main_snapshot(&path).unwrap()));
        drop(say(n, "heads cache, once more", || fleetd_land::heads::main_snapshot(&path).unwrap()));
        drop(say(n, "lifecycle rows", || { let mut l = fleetd_land::log::Lifecycle::default(); l.read(&path, false).unwrap(); l }));
        drop(say(n, "lifecycle rows as held", || all.iter().filter(|e| matches!(e.event, Event::Asked(_) | Event::Landed(_) | Event::Refused { .. } | Event::TakenOut { .. })).map(|e| (**e).clone()).collect::<Vec<_>>()));
        drop(say(n, "failed answers kept", || all.iter().filter(|e| matches!(&e.event, Event::Answered(Proof { answer: Answer::Failed, .. }))).map(|e| (**e).clone()).collect::<Vec<_>>()));
        drop(say(n, "lands of a tail", || { let mut l = fleetd_land::lands::Lands::default(); l.read(&path).unwrap(); l }));
        {
            let mut c = Clocks::default();
            c.read(&all);
            let tests = c.all().count();
            let all_reads: Vec<&fleetd_land::kinds::Digest> = c.listed().filter_map(|t| c.reads(t)?.as_ref()).collect();
            let (red, last_red) = (c.all().filter(|(_, k)| k.first_red().is_some()).count(), c.all().filter(|(_, k)| k.last_red.is_some()).count());
            println!("SIZES {tests} clocks, {} listed, digests {} of them {} different, open red {red}, last red {last_red}", c.listed().count(), all_reads.len(), all_reads.iter().collect::<BTreeSet<_>>().len());
        }
        println!("SIZES clock {} mark {} place {} tests {} of a clock", std::mem::size_of::<fleetd_land::clocks::Clock>(), std::mem::size_of::<fleetd_land::clocks::Mark>(), std::mem::size_of::<Place>(), { let mut c = Clocks::default(); c.read(&all); c.all().count() });
        say(n, "a tail alone", || { let mut t = fleetd_land::log::Tail::default(); t.fold(&path, |_| {}).unwrap(); Box::leak(Box::new(t)); });
        say(n, "Reds of a tail", || { let mut t = fleetd_land::log::Tail::default(); let mut r = Reds::default(); t.fold(&path, |e| r.read(std::slice::from_ref(&e))).unwrap(); Box::leak(Box::new((t, r))); });
        drop(say(n, "Clocks", || {
            let mut c = Clocks::default();
            c.read(&all);
            c
        }));
        drop(say(n, "Reds", || {
            let mut r = Reds::default();
            r.read(&all);
            r
        }));
        let settings: serde_json::Value = serde_json::from_str(include_str!("../scoreboard.json")).unwrap();
        let conf = serde_json::from_value(settings["engine"]["engine"]["behind"].clone()).unwrap();
        drop(say(n, "behind's state", || {
            let standing = fleetd_land::behind::Standing::new(conf, Idle);
            println!("  its round: {:?}", standing.round(&*rows, &Idle));
            standing
        }));
        let areas: String = (0..400).map(|a| format!("a{a:03}\n")).chain(["parts.txt\n".to_owned()]).collect();
        let parts = || areas.lines().map(|a| (a.to_owned(), BTreeSet::<String>::new())).collect::<BTreeMap<_, _>>();
        drop(say(n, "the lists of parts, one a commit, at most 4096 (Door.parts)", || (0..n.min(4096)).map(|_| parts()).collect::<Vec<_>>()));
        drop(all);
        let project: Project = serde_json::from_value(serde_json::json!({"name": "toy", "url": dir.display().to_string(), "trunk": "main", "secrets": [], "types": ["x"], "test": ["x"], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1})).unwrap();
        let limits: Limits = serde_json::from_value(serde_json::json!({"check_ms": 1000, "swaps": 5, "names": 5})).unwrap();
        let others = Others { run: Arc::new(Idle), beside: None, choose: Arc::new(FromLog::new(Rules::default(), rows.clone())), log: rows.clone(), time: Arc::new(Idle) };
        drop(say(n, "the door as it opens (Book: past, stays, stands, builds)", || Door::open(project, &dir, limits, others).unwrap()));
        drop(rows);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
