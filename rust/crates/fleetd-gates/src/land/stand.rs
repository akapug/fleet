//! `fleet-land`: the new landing system as one process that a person starts and stops by hand, one per project.
//!
//! The process holds the project's log and store and runs every part of the engine (fleetd-land engine.rs). Others hand it
//! orders as files in NAME.orders/ beside the log, and read the answer in a file beside the order. A process that died is
//! started again: what was asked and has no answer is entered again, the rest comes from the log.

use super::alone;
use super::keeper;
use super::boxes::Boxes;
use super::next::{self, folder_head, ByFab};
use super::shared;
use fleetd_infra::{child, crypto, fabhome};
use fleetd_land::areas::{Areas, Ask};
use fleetd_land::behind;
use fleetd_land::choose::{FromLog, Rules};
use fleetd_land::desk::{self, branch_of, seat_of, Asked, Desk, BY_HAND};
use fleetd_land::engine::{self, is_own_out, Engine, Named, Order};
use fleetd_land::unread::Said as WhatOpened;
use fleetd_land::enter::{Door, Limits, Others, TAKES_OUT};
use fleetd_land::enter_merge::{Merge, Merger, Repo, Take};
use fleetd_land::far::{self, Far};
use fleetd_land::kinds::{Answer, Because, Change, ChangeId, Check, Entered, Fault, Landed, Oid, Project, Proof, Refusal, TestId, TestsBehind, Touched};
use fleetd_land::log::{Ending, Entry, Event, Log, Rows, HELD};
use fleetd_land::right::To;
use fleetd_land::seams::{Enter, Run, Time, Wall};
use fleetd_land::take_out::{self, engine_still_proving, has_said_all, Reach, Trees, BORN_RED, BY_ROW, GREEN_ON, NOT_ALONE, SAYS};
use fleetd_land::hands::{Hands, Offer};
use fleetd_land::names::{self, Names};
use fleetd_land::unread_book::{self, Book};
use fleetd_land::{heads, lints, project, readers, right, unread, words};
use fleetd_release::export::{decide_manifest, ExportManifest, MANIFEST_PATH};
use fleetd_store::settings::{catalog::Catalog, products::Product};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: fleet-land [--home DIR] run|stop|heads|round PROJECT
       fleet-land [--home DIR] enter PROJECT [DIR]
       fleet-land [--home DIR] undo PROJECT CHANGE|SHA [--read-first] WHY... [--preview]
       fleet-land [--home DIR] giveup PROJECT LANE WHY...
       fleet-land [--home DIR] read PROJECT SHA [WHY...] [--area FOLDER] [--hand]
       fleet-land [--home DIR] judge PROJECT CHANGE|SHA right|wrong WHY...
       fleet-land merge REPO.json TIP
       fleet-land --version
       fleet-land [--home DIR] unread PROJECT [--line | next | clean CHANGE | fix CHANGE COMMIT WHY...]
fleet land enter, undo, read and unread prove the key of the one who asks: use them. The same words here are the way out while the front is down; they carry the name of this shell, which nothing proves, and the log says so.
run stands in the foreground and lands what enter hands it, tests behind it and takes red changes out; ctrl-c or stop ends it. It needs no file: the project is its row of land.next.projects, else what fleet projects add wrote. What differs from that or from the numbers it prints stands in _global/land/PROJECT.json under the fleet home, or under DIR for a private copy.
judge says whether the change that a red test found was the right one: so many right ones in a row, and red tests take changes out by themselves; a wrong one ends that.
unread lists what is on main owed a reading: the first rank to zero, and a sample of the day's other landings; next gives you one and keeps it for you a while; clean and fix say what you saw. A finding is a commit of your own.";

/// The settings of one standing process: its file, and under it [numbers] for each the file leaves out.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Kept {
    /// Its url and trunk must be those of land.next.projects, unless the url is a folder of this machine: a private copy.
    pub(crate) project: Project,
    log: PathBuf,
    /// The job client.
    fab: PathBuf,
    door: Limits,
    /// The warm rooms on another box for the checks before main; {store} in the start command is where the tips are. None, or
    /// no room free: a job for each check.
    #[serde(default)]
    rooms: Option<far::Conf>,
    engine: engine::Conf,
    /// The boxes with a warm place for the tests, each as the job client's words that send a job there. The parts of a head go
    /// one after the other on each. None: any box, as the project's other jobs.
    #[serde(default)]
    tests_jobs: Vec<Vec<String>>,
    list_wall_ms: u64,
    tests_a_job: usize,
    /// A job of tests that has not answered one after so long on its box is asked again on another one, and the first of the two
    /// counts. Its build is in this time, so it is longer than the slowest build. None: it has all of its time.
    #[serde(default)]
    tests_first_ms: Option<u64>,
    /// So many hours after it asked for one area to be read as a whole it asks for the next (areas.rs). None: it never asks.
    #[serde(default)]
    area_every_h: Option<u64>,
    /// All of it but the project, as it is run with, for whoever starts the process to read.
    #[serde(skip)]
    said: String,
}

/// What a small install, one machine to a few, runs with where its file does not say. A project whose one test is
/// its whole test command gives that test the command's own time. The two reds of a proof lie half a minute apart:
/// with a quick test that pause was nearly all the time a bad change stayed on main.
fn numbers(one_test_ms: u64) -> serde_json::Value {
    let wall_ms = one_test_ms.max(60_000);
    serde_json::json!({
        "door": {"check_ms": 600_000, "swaps": 50, "names": 200},
        "engine": {"look_ms": 5000, "again_ms": 120_000, "hunts_at_once": 1, "fall_with": 4,
            "behind": {"cores": 2, "round_ms": wall_ms.max(300_000), "longest_age_ms": 21_600_000, "keep_ms": 86_400_000, "guard_ms": 3_600_000,
                "reruns": 1, "wall_ms": wall_ms, "guess_core_ms": 500, "danger_weight": 4, "beat_ms": 60_000},
            "out": {"apart_ms": 30_000, "red_runs": 2, "green_runs": 2, "cure_runs": 2, "each_at_once": 2, "commits_a_round": 3, "ask_again": 1, "guilty_a_red": 2,
                "out_an_hour": 10, "core_ms_a_red": 600_000, "wall_ms": wall_ms}},
        "list_wall_ms": 600_000, "tests_a_job": 1000,
    })
}

/// Writes into `doc` what it lacks of `under`; what it says stays.
fn put_under(doc: &mut serde_json::Value, under: serde_json::Value) {
    let (Some(doc), serde_json::Value::Object(under)) = (doc.as_object_mut(), under) else { return };
    for (key, value) in under {
        match doc.get_mut(&key) {
            Some(said) => put_under(said, value),
            None => drop(doc.insert(key, value)),
        }
    }
}

/// The project by where Fleet knows it: its row of land.next.projects, else one made from what `fleet projects add` wrote,
/// with the time of its one test.
fn known_project(home: &Path, fab_home: &Path, name: &str, rows: &[String]) -> Result<(Project, u64), Fault> {
    if names_from(rows).iter().any(|named| named == name) {
        return Ok((project::named(name, rows)?, 0));
    }
    let unknown = |why: String| Fault(format!("{why}. No project {name} is registered. Next: fleet projects add CHECKOUT --name {name} --test COMMAND --apply"));
    let root = with_facts_in(home, fab_home, |facts| right::checkout(name, facts)).map_err(unknown)?;
    let (remote, branch) = shared::trunk_of(&root).map_err(Fault)?;
    let ran = super::git::run(&root, &["remote", "get-url", "--push", "--", &remote], Duration::from_secs(10), &[]);
    if !ran.ok() {
        return Err(Fault(format!("{}: the address of {remote} is not known: {}. Next: git -C {0} remote -v", root.display(), ran.said(200))));
    }
    let entry = right::Entry { project: Some(name.into()), lane: root.clone(), root, remote, branch, url: ran.out.trim().to_owned(), handed_row: None };
    with_facts_in(home, fab_home, |facts| super::alone::engine_project(name, &entry, home, facts))
}

/// Whether an engine stands, or stood, or is kept by fleetd, for this project with a row that nobody wrote: it has neither a row,
/// also not one that does not read, nor a file that names it.
pub(super) fn made(home: &Path, name: &str, rows: &[String]) -> bool {
    if names_from(rows).iter().any(|named| named == name) {
        return false;
    }
    let file = std::fs::read(home.join(desk::DIR).join(format!("{name}.json"))); // fail-open-allow: no file names no project, and one that does not read refuses at its engine
    let names = file.is_ok_and(|text| serde_json::from_slice::<serde_json::Value>(&text).map_or(true, |doc| doc.get("project").is_some()));
    !names && (stood(home, name) || keeper::keeps(home, name))
}

/// Where the engine of a project without a file keeps its log, and its trunk; or why none could start.
pub(crate) fn without_file(home: &Path, name: &str) -> Result<(PathBuf, String), Fault> {
    kept(home, name).map(|kept| (kept.log, kept.project.trunk))
}

impl Kept {
    /// These settings with the commands and the words for the jobs of the newer ones. None: they are the same.
    fn with_commands_of(&self, new: &Self) -> Result<Option<Self>, Fault> {
        let (old, new_) = (&self.project, &new.project);
        if [(&old.secrets, &new_.secrets), (&old.types, &new_.types), (&old.lints, &new_.lints), (&old.tests, &new_.tests)].iter().any(|(a, b)| a.is_empty() != b.is_empty()) {
            return Err(Fault("a kind of check came or went, and that counts from the next start".into()));
        }
        let Project { secrets, types, lints, test, proof, tests, tests_parts, job, jobs, .. } = new_.clone();
        let next = Self { project: Project { secrets, types, lints, test, proof, tests, tests_parts, job, jobs, ..old.clone() }, tests_jobs: new.tests_jobs.clone(), ..self.clone() };
        Ok((next.project != self.project || next.tests_jobs != self.tests_jobs).then_some(next))
    }
}

/// The settings while the process stands. Its commands and the words for their jobs are read again before each use, so a change
/// of them needs no other process; all else is as it was at the start.
struct Follows {
    home: PathBuf,
    name: String,
    /// And what was said last of settings that are not taken.
    now: Mutex<(Arc<Kept>, String)>,
}

impl Follows {
    fn now(&self) -> Arc<Kept> {
        let mut held = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        let (now, said) = &mut *held;
        match kept(&self.home, &self.name).and_then(|new| now.with_commands_of(&new)) {
            Ok(new) => {
                said.clear();
                if let Some(new) = new {
                    say("its settings have changed: the commands and the words for their jobs count from now, all else from the next start");
                    *now = Arc::new(new);
                }
            }
            Err(Fault(why)) if *said != why => {
                say(&format!("its settings are not taken, and the ones before go on: {why}"));
                *said = why;
            }
            Err(_) => {}
        }
        Arc::clone(now)
    }

    fn jobs(self: &Arc<Self>, store: &Path, over: &Arc<AtomicBool>) -> ByFab {
        let (now, all) = (self.now(), Arc::clone(self));
        ByFab { fab: now.fab.clone(), repo: store.to_owned(), fleet_home: self.home.clone(), fab_home: fabhome::beside(&self.home), project: Arc::new(move || Arc::new(all.now().project.clone())), over: Arc::clone(over), lost: Arc::default(), places: Arc::default() }
    }

    fn boxes(self: &Arc<Self>, store: &Path, over: &Arc<AtomicBool>) -> Boxes {
        let (now, all) = (self.now(), Arc::clone(self));
        let mut boxes = Boxes::new(self.jobs(store, over), Box::new(move || all.now().tests_jobs.clone()), now.list_wall_ms, now.tests_a_job, now.tests_first_ms);
        boxes.apart_ms = now.engine.out.apart_ms;
        // The GLOBAL folder, not the fleet home: `fleet q dead-parts` reads `<global>/dead-parts.json`
        // (fleetd-console/src/lib.rs dead_parts_answer), so a reading written to the home lands where nobody reads it.
        boxes.estate = Some(self.home.join("_global"));
        boxes
    }

    /// Where the chosen tests of a danger run beside its type check: one job builds them once.
    fn beside(self: &Arc<Self>, store: &Path, over: &Arc<AtomicBool>) -> Option<Arc<dyn Run>> {
        (!self.now().project.tests.is_empty()).then(|| Arc::new(self.boxes(store, over)) as _)
    }
}

/// How often a change left over from the process before is asked again after a fault, and how long after.
/// How often the changes that wait to be read first are looked at for a reader who has been silent.
const SILENT_EVERY_MS: u64 = 60_000;
const GIVEN_UP_MS: u64 = 600_000;
const AGAIN_TIMES: u32 = 10;
const AGAIN_MS: u64 = 60_000;
/// One that has passed is on main within seconds. After this long something holds the way.
const STALL_MS: u64 = 120_000;
fn mark(proved: bool) -> &'static str {
    if proved { "" } else { BY_HAND }
}
/// How many of a test's newest jobs its author hears of.
const JOBS_SHOWN: usize = 6;

/// One order, as its file holds it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Asks {
    Enter { project: String, asked: Asked },
    /// The same of a pull request. Its own order, so that a process that does not know requests takes it for no push. `asker`: who
    /// asks may by land.request_askers alone; a process that does not know the word judges the right to land, and refuses.
    Request { project: String, asked: Asked, #[serde(default, skip_serializing_if = "std::ops::Not::not")] asker: bool },
    Undo(desk::Undo),
    /// A distinct order: an older engine ignores extra fields on `undo` and would take it out without the hold.
    UndoReadFirst(desk::Undo),
    /// Drops an undo by name that is not out. Its own order, so that a process that does not know it takes it for no undo.
    Withdraw { project: String, name: String, by: String },
    /// Says that a refused change on `lane` is given up so nobody is rung about it any more.
    GiveUp { project: String, lane: String, by: String, why: String, is_lead: bool },
    Judge { project: String, name: String, by: String, right: bool, why: String },
    /// `by` has read exactly this commit.
    Read { project: String, tip: String, by: String, #[serde(default)] said: Option<WhatOpened>, #[serde(default, skip_serializing_if = "Option::is_none")] why: Option<String> },
    /// `by` says no to exactly this commit. Its own order, so that a process that does not know it takes it for no yes.
    No {
        project: String,
        tip: String,
        by: String,
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hand: Option<String>,
    },
    /// `by` claims the cure hand for findings on this commit (or asks who already holds it).
    Hand { project: String, tip: String, by: String },
    /// `by` has read one area of the project whole, as it stands at this commit of main.
    Reread { project: String, area: String, commit: String, by: String },
    /// The first of these that nobody has in hand.
    Next { project: String, offers: Vec<Offer>, by: String, family: String, hold_ms: u64 },
    ReadAfter { project: String, change: Oid, commits: Vec<Oid>, by: String, family: String, fix: Option<Oid>, why: String },
    /// Whether this commit of that folder builds on main as it is now. Nothing lands and no row is written.
    Try { project: String, tip: Oid, from: PathBuf, by: String },
    /// Ask the engine to begin the next full round behind main now without waiting out `apart_ms`.
    Round { project: String, by: String },
}

impl Asks {
    pub(super) fn enter(project: String, asked: Asked, asker: bool) -> Self {
        if asked.request.is_some() { Self::Request { project, asked, asker } } else { Self::Enter { project, asked } }
    }

    pub(super) fn undo(undo: desk::Undo, read_first: bool) -> Self {
        if read_first { Self::UndoReadFirst(undo) } else { Self::Undo(undo) }
    }

    /// The change that is handed in, if one is.
    fn change(&self) -> Option<&Asked> {
        if let Self::Enter { asked, .. } | Self::Request { asked, .. } = self { Some(asked) } else { None }
    }
}

/// What an order's file holds: an order the front signed after it proved the key of the one who asks, or one written by hand.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
// One order file is read at a time, on the ask that wrote it, and never held in bulk: the size the larger variant asks
// for is paid once per order. Boxing `Asks` would make the two halves of one file differ in cost for no gain.
#[allow(clippy::large_enum_variant, reason = "one order file at a time, never held in bulk")]
enum Paper {
    Signed { signed: String, sig: String },
    Hand(Asks),
}

/// Signs with the key the front holds; the signature in hex.
pub type Seal = dyn Fn(&[u8]) -> Result<String, String> + Send + Sync;
/// Stands before every signed order, so that nothing else this key signs is ever one.
const SEALED: &[u8] = b"fleet-land-order/1\n";
/// The front's own keys, public halves only, under the fleet home (fleetd-chat machinekey.rs).
const KEYS: &str = "_global/fleetd-front/machine-keys.json";

/// What the front signs. The signature proves that the order came through the front, which proved the caller's key and
/// asked the right before it signed: an accident, a copied variable and a file written by hand do not pass. It does not
/// stop a program of this machine's user that sets out to take the key, or that writes a key of its own into `KEYS`.
/// Only a front under a user of its own would.
///
/// A signed order is served once: the process keeps the ids it has seen, and one older than anybody
/// waits for is refused, so a copy of the file brings no change back and takes none out later.
#[derive(Debug, Serialize, Deserialize)]
struct Signed {
    id: String,
    at_ms: u64,
    ask: Asks,
}

/// Whether a key the front holds now signed this text.
fn holds_now(home: &Path, text: &[u8], sig: &str) -> Result<bool, Fault> {
    let path = home.join(KEYS);
    let held = std::fs::read(&path).map_err(io(&path))?; // fail-open-allow: the error goes out with its path
    let keys: serde_json::Value = serde_json::from_slice(&held).map_err(|e| Fault(format!("{}: {e}", path.display())))?;
    let sig: Option<[u8; 64]> = crypto::hex_decode_lower(sig).and_then(|s| s.try_into().ok());
    let holds = |key: &serde_json::Value| {
        let public: Option<[u8; 32]> = key["pk_hex"].as_str().and_then(crypto::hex_decode_lower).and_then(|k| k.try_into().ok());
        key["state"] == "current" && public.zip(sig).is_some_and(|(public, sig)| crypto::ed25519_verify(&public, text, &sig))
    };
    Ok(keys["keys"].as_array().is_some_and(|keys| keys.iter().any(holds)))
}

/// Why no order that this front signs now would be taken. The text it signs for that has not [SEALED] before it, so it is none.
pub(crate) fn cannot_sign(home: &Path, seal: &Seal) -> Option<String> {
    let look = b"fleet-land-look/1\n";
    match seal(look).map_err(Fault).and_then(|sig| holds_now(home, look, &sig)) {
        Ok(true) => None,
        Ok(false) => Some(format!("the key it signs with is not a current one in {}", home.join(KEYS).display())),
        Err(Fault(why)) => Some(why),
    }
}

/// A signature of no key the front holds now is refused, and never taken for an order by hand.
fn proven(home: &Path, signed: &str, sig: &str) -> Result<Signed, Fault> {
    if !holds_now(home, &[SEALED, signed.as_bytes()].concat(), sig)? {
        return Err(Fault("no key the front holds now signed this order. Next: ask again by fleet land".into()));
    }
    serde_json::from_str(signed).map_err(|e| Fault(format!("a signed order does not read: {e}")))
}

/// What a signed order, whose key the front proved, comes to at this time. One that is older than anybody waits is not served;
/// the seat in it stays, so its author hears so. One served already is refused.
fn came(order: Signed, now_ms: u64, seen: &Mutex<HashSet<String>>) -> Result<Came, Fault> {
    if now_ms.abs_diff(order.at_ms) > PATIENCE.as_millis() as u64 {
        return Ok(Came::Expired(order.ask, format!("the order is of {}, longer ago than anybody waits. Next: ask again by fleet land", utc(order.at_ms))));
    }
    if !seen.lock().unwrap_or_else(PoisonError::into_inner).insert(order.id) {
        return Err(Fault("this order has been served already. Next: ask again by fleet land".into()));
    }
    Ok(Came::Order(order.ask, true))
}

/// The most folders a wrong `--area` is answered with.
const AREAS_NAMED: usize = 20;

/// An area by the folder the project gives it, and the landing whose commit begins like this. A row about any other would count
/// for nothing, and nobody would know.
fn area_at(rows: &[Entry], area: &str, commit: &str) -> Result<(String, Oid), Fault> {
    let landings = || rows.iter().rev().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None });
    let area = area.trim_end_matches('/');
    if !landings().any(|l| l.touched.parts.contains(area)) {
        // The folders that do count, the newest landing's first: `land heads` prints only the most owed one.
        let mut seen = HashSet::new();
        let known: Vec<&str> = landings().flat_map(|l| l.touched.parts.iter().map(String::as_str)).filter(|p| seen.insert(*p)).take(AREAS_NAMED).collect();
        return Err(Fault(format!("no change ever landed in an area {area:?}. Next: name a folder a change landed in; the latest: {}", known.join(", "))));
    }
    let at = landings().map(|l| &l.place.commit).find(|c| commit.len() >= 7 && c.as_str().starts_with(commit));
    let at = at.ok_or_else(|| Fault(format!("{commit:?} is the commit of no landing. Next: name the commit of main you read, 7 signs or more")))?;
    Ok((area.to_owned(), at.clone()))
}

/// Incrementally reads the compact lifecycle entries (`Asked`, `Landed`, `Refused`, `TakenOut`, rewritten `Through`)
/// of a land log through `fleetd_land::heads`'s shared incremental cache, avoiding duplicate full scans across
/// `fleet land heads`, `enter`, `undo`, `unread`, and `fleet q stack`.
pub(super) fn with_lifecycle<T>(path: &Path, strict: bool, f: impl FnOnce(&[Entry]) -> T) -> Result<T, Fault> {
    heads::with_lifecycle(path, strict, f)
}

/// Whether the author heard before this row that this landing of the change brought a test that was never green.
fn told_born(rows: &[Entry], before: u64, change: &ChangeId) -> bool {
    let since = rows.iter().rev().filter(|e| e.seq < before).take_while(|e| !matches!(&e.event, Event::Landed(l) if l.change == *change && l.undoes.is_none()));
    since.into_iter().any(|e| matches!(&e.event, Event::Hunted { guilty: Some(c), why: Some(w), .. } if c == change && w.starts_with(BORN_RED)))
}

/// Whether a process of its own takes the orders of this project. Then nobody else opens its log.
pub(super) fn takes_orders(home: &Path, name: &str) -> bool {
    has_file(home, name) || stood(home, name) || keeper::keeps(home, name)
}

/// In the orders of a project: an engine has stood for it. The folder alone does not say so, for the way in writes there too.
pub(super) const STOOD: &str = "engine";

pub(crate) fn stood(home: &Path, name: &str) -> bool {
    orders_of(home, name).join(STOOD).exists()
}

/// Whether the project has, or may have, a file of its own.
pub(super) fn has_file(home: &Path, name: &str) -> bool {
    !matches!(home.join(desk::DIR).join(format!("{name}.json")).try_exists(), Ok(false))
}

/// Hands the standing process an order in the name of the one whose key the front proved, and waits so long for its answer.
/// One that comes later is told to its author ([untaken]).
pub(super) fn hand_over(home: &Path, name: &str, mut ask: Asks, seal: &Seal, wait: Duration) -> Result<(bool, Vec<String>), Fault> {
    if let Asks::Undo(undo) | Asks::UndoReadFirst(undo) = &mut ask {
        let change = &mut undo.name;
        // One landing goes out, not whatever has the lane's name when the order is read.
        let commit = with_lifecycle(&desk::log_of(home, name), true, |rows| {
            let name = desk::full_name(rows, change)?;
            // One that came in through another has no commit of its own: the engine says so.
            if desk::only_through(rows, &name).is_some() {
                return Ok(Some(name));
            }
            desk::to_undo(rows, &name, Wall.now_ms()).map(|found| found.map(|(_, l)| l.place.commit.to_string()))
        })??;
        let Some(commit) = commit else { return Err(unnamed(change, name)) };
        *change = commit;
    }
    let tip = ask.change().map(|asked| (asked.tip.clone(), asked.author.clone()));
    // A try is told to nobody who no longer waits.
    let next = if matches!(ask, Asks::Try { .. }) {
        "Next: ask again. That is a new try, on main as it is then; this one's answer is told to nobody"
    } else {
        "The work goes on, and the answer, landed or refused, comes by itself: do not ask again. A helper that has seen none 5 minutes after it was given runs the same `fleet land enter` once: it joins this one, nothing is done twice"
    };
    let signed = serde_json::to_string(&Signed { id: next_id(), at_ms: Wall.now_ms(), ask }).map_err(|e| Fault(e.to_string()))?;
    let sig = seal(&[SEALED, signed.as_bytes()].concat()).map_err(|e| Fault(format!("the order was not signed: {e}")))?;
    let paper = Paper::Signed { signed, sig };
    if let Some(said) = waited(home, name, &paper, wait)? {
        return Ok((said.done, said.lines));
    }
    let other = tip.and_then(|(tip, by)| carried(home, name, &tip, &by)).unwrap_or_default();
    Err(Fault(format!("{}{other}{}{next}", words::NOT_YET, waits_on(home, name, &paper))))
}

/// Whether `tip`, a commit of the folder `from` that may be on no branch, builds on main as it is now: asked by an order this
/// front signs, in the name of a seat that may land there and needs no key for it, as nothing lands. A fault is no answer.
pub fn try_out(home: &Path, name: &str, by: &str, (from, tip): (&Path, &Oid), seal: &Seal, wait: Duration) -> Result<words::Tried, Fault> {
    let ask = Asks::Try { project: name.to_owned(), tip: tip.clone(), from: from.to_owned(), by: by.to_owned() };
    hand_over(home, name, ask, seal, wait).map(|(_, lines)| words::read_tried(lines.first().map_or("", String::as_str)))
}

/// Says that somebody else has handed in this very commit, and no answer to it is in the log.
fn carried(home: &Path, name: &str, tip: &Oid, by: &str) -> Option<String> {
    let open = with_lifecycle(&desk::log_of(home, name), true, desk::open).ok()?; // fail-open-allow: it only adds a word to an answer that says to wait
    let c = open.iter().find(|c| c.tip == *tip && seat_of(&c.author) != by)?;
    Some(format!("another hand already carries this commit: {} by {}. ", c.id.0, c.author))
}

/// The answer beside it.
#[derive(Debug, Serialize, Deserialize)]
struct Said {
    done: bool,
    lines: Vec<String>,
}

impl Said {
    /// It waits for the push check to read, and goes on by itself: neither a no nor the end.
    fn waits(&self) -> bool {
        !self.done && self.lines.first().is_some_and(|l| l.starts_with(words::BLIND))
    }
}

/// What an answer's file holds. `to` is a seat that is told in the project's room when nobody takes the file.
#[derive(Debug, Serialize, Deserialize)]
struct Heard {
    #[serde(flatten)]
    said: Said,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<Whose>,
}

/// The seat, and what it asked about: two answers to the same question are one word to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Whose {
    pub(super) seat: String,
    pub(super) about: String,
}

/// Whose key the front proved for this order. One by hand is waited for by its shell.
fn whose(ask: &Result<Came, Fault>) -> Option<Whose> {
    let (seat, about) = match ask {
        // The front proved the key before the age was read, so the seat in it is the one that asked.
        Ok(Came::Expired(ask, _)) => return whose(&Ok(Came::Order(ask.clone(), true))),
        Ok(Came::Order(Asks::Enter { asked, .. } | Asks::Request { asked, .. }, true)) => (asked.by(), asked.tip.to_string()),
        Ok(Came::Again(asked)) if seat_of(asked.by()) == asked.by() => (asked.by(), asked.tip.to_string()),
        Ok(Came::Order(Asks::Undo(undo) | Asks::UndoReadFirst(undo), true)) => (undo.by.as_str(), format!("undo {}", undo.name)),
        Ok(Came::Order(Asks::Withdraw { name, by, .. }, true)) => (by.as_str(), format!("withdraw the undo of {name}")),
        Ok(Came::Order(Asks::GiveUp { lane, by, .. }, true)) => (by.as_str(), format!("give up {lane}")),
        Ok(Came::Order(Asks::Read { tip, by, .. }, true)) => (by.as_str(), format!("read {tip}")),
        Ok(Came::Order(Asks::No { tip, by, .. }, true)) => (by.as_str(), format!("read {tip} --no")),
        Ok(Came::Order(Asks::Hand { tip, by, .. }, true)) => (by.as_str(), format!("read {tip} --hand")),
        Ok(Came::Order(Asks::Reread { area, commit, by, .. }, true)) => (by.as_str(), format!("read {area} whole at {commit}")),
        Ok(Came::Order(Asks::Round { by, .. }, true)) => (by.as_str(), "round".into()),
        _ => return None,
    };
    (!seat.is_empty()).then(|| Whose { seat: seat.to_owned(), about })
}

/// Whoever waits for an answer looks every [LOOK]. One that lies there so long has nobody.
const UNTAKEN: Duration = Duration::from_secs(10);

/// Whether nobody has taken this answer for so long.
fn lies(said: &Path) -> bool {
    said.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > UNTAKEN))
}

/// An answer that nobody waits for any more, for the project's room. Its file goes when the room has it.
pub(super) struct Untaken {
    pub(super) project: String,
    pub(super) row: String,
    pub(super) key: String,
    pub(super) receipt: bool,
    pub(super) to: Whose,
    name: String,
    /// One question asked again and again has as many answers, and is told once, when all of them lie there.
    pub(super) files: Vec<PathBuf>,
    /// The seat and the helper of it that handed the change in: told in place of the room.
    pub(super) helper: Option<(String, String)>,
}

impl Untaken {
    /// Stable key for the helper's `.line`/`.heard` file: twin refusals of the same commit share `to.about`
    /// even when a newer `.said` file changes `self.key`.
    pub(super) fn helper_key(&self) -> String {
        if self.to.about.is_empty() { self.key.clone() } else { format!("land-told/{}/{}", self.project, self.to.about) }
    }
}

/// So long an answer waits for a call of the helper that handed in.
pub(super) const HELPER_HEARS: Duration = Duration::from_secs(300);

fn helper_record(home: &Path, project: &str, tip: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{project}.helpers")).join(tip)
}

/// Which helper handed this commit in last; none: the seat itself, or one that nothing names.
pub(super) fn keep_helper(home: &Path, project: &str, tip: &str, helper: Option<&str>) {
    let file = helper_record(home, project, tip);
    let Some(helper) = helper else {
        let _ = std::fs::remove_file(file); // fail-open-allow: there is mostly none
        return;
    };
    // One a day old is past: every answer comes within [NEWS].
    let old = |p: &PathBuf| p.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > Duration::from_secs(86_400)));
    file.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten().map(|e| e.path()).filter(old).for_each(|p| drop(std::fs::remove_file(p))); // fail-open-allow: tried again at the next hand-in
    let kept = file.parent().map(std::fs::create_dir_all).and_then(Result::ok).and_then(|()| shared::publish_state(&file, helper.as_bytes()).ok());
    if kept.is_none() {
        eprintln!("{}: the answer goes to the seat", file.display());
    }
}

fn helper_of(home: &Path, project: &str, tip: &str) -> Option<String> {
    let read = std::fs::read_to_string(helper_record(home, project, tip)).ok(); // fail-open-allow: none, or unread: the seat is told
    read.filter(|h| !h.is_empty())
}

/// A change that is on main, for the front to close the room's open [ACT] rows of its lane. Its file goes when they are.
pub(super) struct Landeds {
    pub(super) project: String,
    pub(super) lane: String,
    pub(super) sha: String,
    pub(super) by: String,
    pub(super) file: PathBuf,
}

/// A change of `lane` is on main at `sha`: a `landed-<id>` file in the project's orders dir, which the front's
/// land-told pass drains into the close of the room's open [ACT] rows of that lane. Written whole or not at all.
pub(super) fn note_landed(orders: &Path, lane: &str, sha: &str, by: &str, tip: &str) -> Result<(), String> {
    let _ = std::fs::create_dir_all(orders); // fail-open-allow: a project no standing process ever served has none yet
    let id = next_id();
    let there = orders.join(format!("landed-{id}"));
    serde_json::to_vec(&serde_json::json!({"lane": lane, "sha": sha, "by": seat_of(by), "tip": tip}))
        .map_err(|e| e.to_string())
        .and_then(|t| shared::publish_state(&there, &t).map_err(|e| e.to_string()))
}

/// A line of the front's own look for a change's author, else for whoever leads the land of the project, on the road of
/// every answer ([untaken]). `name` is its file's once: the room takes the same one a second time as none.
pub(crate) fn tell_from_here(home: &Path, project: &str, author: Option<&str>, name: String, line: &str) -> Result<(), String> {
    let seat = author.and_then(|a| active(home, a).map(str::to_owned)).or_else(|| lead_of(home, project)).unwrap_or_else(|| project.to_owned());
    let orders = orders_of(home, project);
    let _ = std::fs::create_dir_all(&orders); // fail-open-allow: the write below says it
    let there = orders.join(format!("{name}.said"));
    let heard = Heard { said: Said { done: false, lines: vec![line.replace('@', "(at)")] }, to: Some(Whose { seat, about: name }) };
    serde_json::to_vec(&heard).map_err(|e| e.to_string()).and_then(|t| shared::publish_state(&there, &t).map_err(|e| format!("{}: {e}", there.display())))
}

/// The seat of this author, where it is an active one of the fleet.
fn active<'a>(home: &Path, author: &'a str) -> Option<&'a str> {
    let seat = seat_of(author);
    with_facts(home, |facts| super::alone::is_seat_active(facts.global, seat) && right::family_of(seat, facts).is_some()).then_some(seat)
}

/// Who leads the land of this project.
fn lead_of(home: &Path, project: &str) -> Option<String> {
    let root = with_facts(home, |facts| right::checkout(project, facts)).ok()?;
    super::lead::land_told(home, &fabhome::beside(home), &root)
}

/// What the standing process said landed: one file a landing, named `landed-<id>` in the project's orders.
#[derive(Deserialize)]
struct LandedFile {
    lane: String,
    sha: String,
    #[serde(default)]
    by: String,
    #[serde(default)]
    tip: String,
}

/// Every landed change no front pass has closed its [ACT] rows for yet, project by project. A marker waits out UNTAKEN
/// first, so the refusal rows it closes — told only once their answers lie that long — are in the room before it is read.
pub(super) fn landed(home: &Path) -> Vec<Landeds> {
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let mut found = Vec::new();
    for (project, orders) in orders_dirs(home) {
        for file in listed(&orders).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("landed-") && !n.ends_with(".new"))) {
            if !lies(&file) { continue }
            let read = || serde_json::from_slice::<LandedFile>(&std::fs::read(&file).ok()?).ok(); // fail-open-allow: gone or half written, and looked at again
            let Some(LandedFile { lane, sha, by, .. }) = read() else { continue };
            found.push(Landeds { project: project.clone(), lane, sha, by, file });
        }
    }
    found
}

const TOGETHER: Duration = Duration::from_secs(20);

/// So many landings a line names by name; the rest go as a count, for a session shows about 170 letters of a row.
const NAMED_IN_A_LINE: usize = 6;

/// The line for each author of landings no line has told him of (`told-` markers), once the first of them lay [TOGETHER].
/// The room's long rows name their author and address nobody, so no session heard them: of 51 landings of one seat, 4.
pub(super) fn to_authors(home: &Path) -> Vec<Untaken> {
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let mut found = Vec::new();
    for (project, orders) in orders_dirs(home) {
        let mut by = std::collections::BTreeMap::<(String, Option<String>, Option<String>), Vec<(PathBuf, LandedFile)>>::new();
        for file in listed(&orders).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("told-"))) {
            let read = std::fs::read(&file).ok().and_then(|t| serde_json::from_slice::<LandedFile>(&t).ok()); // fail-open-allow: gone, and looked at again
            if let Some(one) = read {
                let helper = helper_of(home, &project, &one.tip);
                let each = helper.is_some().then(|| one.sha.clone());
                by.entry((one.by.clone(), helper, each)).or_default().push((file, one));
            }
        }
        for ((seat, helper, _), mut all) in by {
            if !all.iter().any(|(f, _)| f.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > TOGETHER))) {
                continue;
            }
            all.sort_by(|a, b| a.0.cmp(&b.0));
            let mut seen = std::collections::BTreeSet::new();
            let named: Vec<String> = all.iter().filter(|(_, l)| seen.insert(l.sha.as_str())).map(|(_, l)| format!("{} as {}", l.lane.rsplit('/').next().unwrap_or(&l.lane), l.sha.get(..12).unwrap_or(&l.sha))).collect();
            let what = match named.len() {
                0 => String::new(),
                n if n <= NAMED_IN_A_LINE => named.join(", "),
                n => format!("{} and {} more (fleet q lands {project})", named[..NAMED_IN_A_LINE].join(", "), n - NAMED_IN_A_LINE),
            };
            let behind = if seen.len() == 1 { "its tests run behind it" } else { "their tests run behind them" };
            found.push(Untaken {
                project: project.clone(),
                row: format!("@{seat} {}{what}, {behind}", fleetd_chat::deliverable::LANDED_LEAD),
                key: format!("land-author/{project}/{seat}/{}", &crypto::sha256_hex(what.as_bytes())[..16]),
                receipt: true,
                helper: helper.map(|h| (seat.clone(), h)),
                to: Whose { seat, about: String::new() },
                name: String::new(),
                files: all.into_iter().map(|(f, _)| f).collect(),
            });
        }
    }
    found
}

/// A shared folder that has not reached main since a landing of its project: `<project>.follow` beside the orders,
/// there until the folder is on main.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Behind {
    /// Times it was asked since the last landing.
    pub(super) tries: u32,
    /// Not asked before this.
    pub(super) next_s: f64,
    /// Since when main could not be fetched.
    pub(super) failing_since_s: Option<f64>,
    /// The key of the last row the room has of it.
    pub(super) told: String,
}

fn behind_file(home: &Path, project: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{project}.follow"))
}

/// Every folder that is still to follow. One whose file does not read is asked as a new one.
pub(super) fn behind(home: &Path) -> Vec<(String, Behind)> {
    let files = std::fs::read_dir(home.join(desk::DIR)).into_iter().flatten().flatten().map(|e| e.path());
    files
        .filter(|p| p.extension().is_some_and(|x| x == "follow"))
        .filter_map(|p| {
            let read = std::fs::read(&p).ok().and_then(|t| serde_json::from_slice(&t).ok()); // fail-open-allow: asked again from the start
            Some((p.file_stem()?.to_str()?.to_owned(), read.unwrap_or_default()))
        })
        .collect()
}

pub(super) fn keep_behind(home: &Path, project: &str, behind: &Behind) -> Result<(), String> {
    let file = behind_file(home, project);
    serde_json::to_vec(behind).map_err(|e| e.to_string()).and_then(|t| shared::publish_state(&file, &t).map_err(|e| format!("{}: {e}", file.display())))
}

/// Something landed: the folder is asked now, and what its room heard and since when it fails stay.
pub(super) fn follow_now(home: &Path, project: &str) -> Result<(), String> {
    let kept = std::fs::read(behind_file(home, project)).ok().and_then(|t| serde_json::from_slice::<Behind>(&t).ok()); // fail-open-allow: none yet
    keep_behind(home, project, &Behind { tries: 0, next_s: 0.0, ..kept.unwrap_or_default() })
}

pub(super) fn caught_up(home: &Path, project: &str) {
    let _ = std::fs::remove_file(behind_file(home, project)); // fail-open-allow: one that stays is asked once more
}

fn red_ask_file(home: &Path, project: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{project}.redask"))
}

pub(super) fn red_ask_seen(home: &Path, project: &str) -> Option<String> {
    // fail-open-allow: a marker that cannot be read says nothing, so the room is looked at again
    std::fs::read(red_ask_file(home, project)).ok().map(|t| String::from_utf8_lossy(&t).trim().to_owned()).filter(|s| !s.is_empty())
}

pub(super) fn keep_red_ask(home: &Path, project: &str, seen: &str) {
    // fail-open-allow: a marker that stays is looked at once more, and none at all is looked at too
    let _ = std::fs::write(red_ask_file(home, project), seen);
}

/// What lay longer than this is no news: the front was away, or its author has asked again long ago.
const NEWS: Duration = Duration::from_secs(1800);

/// Every project's orders folder of the landing processes, with the project's name.
fn orders_dirs(home: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    let dirs = std::fs::read_dir(home.join(desk::DIR)).into_iter().flatten().flatten().map(|e| e.path());
    dirs.filter(|p| p.extension().is_some_and(|x| x == "orders")).filter_map(|p| Some((p.file_stem()?.to_str()?.to_owned(), p)))
}

/// A no wakes its author; that a change landed after all is a plain row.
pub(super) fn untaken(home: &Path) -> Vec<Untaken> {
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let mut found = Vec::new();
    for (project, orders) in orders_dirs(home) {
        for file in listed(&orders).filter(|p| p.extension().is_some_and(|x| x == "said")) {
            if file.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > NEWS)) {
                let _ = std::fs::remove_file(&file); // fail-open-allow: looked at again
                continue;
            }
            let read = || serde_json::from_slice::<Heard>(&std::fs::read(&file).ok()?).ok(); // fail-open-allow: gone or half written, and looked at again
            let Some((Heard { said, to: Some(to) }, name)) = read().zip(file.file_stem()) else { continue };
            let name = name.to_string_lossy().into_owned();
            let twin = found.iter().position(|u: &Untaken| u.project == project && u.to == to);
            let mut files = vec![file];
            if let Some(at) = twin {
                if found[at].name > name {
                    found[at].files.append(&mut files);
                    continue;
                }
                files.append(&mut found.swap_remove(at).files);
            }
            let (seat, text) = (&to.seat, said.lines.join("\n"));
            let receipt = said.done || said.waits();
            let row = if receipt { format!("fleet land, {project}, for {seat}: {text}") } else { format!("[ACT] @{seat} fleet land, {project}: {text}") };
            let helper = helper_of(home, &project, &to.about).map(|h| (to.seat.clone(), h));
            found.push(Untaken { project: project.clone(), row, key: format!("land-told/{project}/{name}"), receipt, to, name, files, helper });
        }
    }
    found.retain(|u| u.files.iter().all(|f| lies(f)));
    found
}

/// The words of a line without its options: before a lone `--`, a word that begins with two dashes is an option and never
/// text. The second says that the one the verb has was there. None: there is one that it has not.
pub(super) fn plain<'a>(words: &[&'a str], has: Option<&str>) -> Option<(Vec<&'a str>, bool)> {
    let at = words.iter().position(|w| *w == "--").unwrap_or(words.len());
    let (mut left, mut found) = (Vec::new(), false);
    for &word in &words[..at] {
        match word.starts_with("--") {
            false => left.push(word),
            true if Some(word) == has => found = true,
            true => return None,
        }
    }
    left.extend(words.iter().skip(at + 1));
    Some((left, found))
}

/// Strips `--preview` and `--read-first` options before a lone `--`; refuses any other `--` option.
pub(super) fn plain_undo<'a>(words: &[&'a str]) -> Option<(Vec<&'a str>, bool, bool)> {
    let at = words.iter().position(|w| *w == "--").unwrap_or(words.len());
    let (mut left, mut preview, mut read_first) = (Vec::new(), false, false);
    for &word in &words[..at] {
        match word {
            "--preview" => preview = true,
            "--read-first" => read_first = true,
            w if w.starts_with("--") => return None,
            w => left.push(w),
        }
    }
    left.extend(words.iter().skip(at + 1));
    Some((left, preview, read_first))
}

/// The free text at the end of a line. None: there is none, or a word of it is an option.
fn reason(words: &[&str]) -> Option<String> {
    plain(words, None).map(|(words, _)| words.join(" ")).filter(|text| !text.is_empty())
}

/// What an undo of `name` would take out. It reads the log, the project's main and its store: nothing is ordered, no row
/// is written and main is not pushed to.
pub(super) fn preview(home: &Path, project: &Project, name: &str) -> Result<Vec<String>, Fault> {
    let rows = with_lifecycle(&desk::log_of(home, &project.name), true, <[Entry]>::to_vec)?;
    let name = &desk::full_name(&rows, name)?;
    match desk::only_through(&rows, name) {
        Some((by, None)) => return Err(Fault(words::say_through(name, &by))),
        Some((by, Some(out))) => return Ok(vec![words::say_gone(name, &by, &out)]),
        None => {}
    }
    let Some((at, one)) = desk::to_undo(&rows, name, Wall.now_ms())? else { return Err(unnamed(name, &project.name)) };
    let out = |from: usize, id: &ChangeId| rows[from..].iter().find_map(|e| match &e.event {
        Event::TakenOut { change, commit, .. } if change == id => Some(commit),
        _ => None,
    });
    if let Some(commit) = out(at, &one.change) {
        return Ok(vec![format!("out of main already: {} by {commit}", one.change.0)]);
    }
    let short = |commit: &Oid| commit.as_str()[..12].to_owned();
    let paths = |all: Vec<&String>| {
        let more = if all.len() > 10 { " ..." } else { "" };
        let shown: Vec<&str> = all.iter().take(10).map(|p| p.as_str()).collect();
        format!("{} file{}: {}{more}", all.len(), if all.len() == 1 { "" } else { "s" }, shown.join(" "))
    };
    let mut lines = vec![
        format!("preview, nothing changed: undo would take {} ({}) by {} out of {} of {}", one.change.0, short(&one.place.commit), one.author, project.trunk, project.name),
        paths(one.touched.paths.iter().collect()),
    ];
    let before = lines.len();
    for (from, e) in rows.iter().enumerate().skip(at + 1) {
        let Event::Landed(later) = &e.event else { continue };
        let shared: Vec<&String> = one.touched.paths.intersection(&later.touched.paths).collect();
        if later.undoes.is_none() && !shared.is_empty() && out(from, &later.change).is_none() {
            lines.push(format!("landed after it on the same files: {} by {} ({}), {}", later.change.0, later.author, short(&later.place.commit), paths(shared)));
        }
    }
    if lines.len() == before {
        lines.push("landed after it on the same files: nothing by this system".into());
    }
    // Main as it stands; where this store has not got that commit (a push beside the engine), as the log last has it.
    let store = desk::store_of(home, &project.name);
    let ask = |args: &[&str]| super::git::run(&store, args, PREVIEW_LOOK, &[]);
    let there = ask(&["ls-remote", &project.url, &format!("refs/heads/{}", project.trunk)]);
    let there = there.out.split_whitespace().next().filter(|head| there.ok() && ask(&["cat-file", "-e", &format!("{head}^{{commit}}")]).ok());
    let (head, seen) = match there.and_then(|head| Oid::try_from(head.to_owned()).ok()) {
        Some(head) => (head, ""),
        None => {
            let last = rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { Some(l.place.commit.clone()) } else { None });
            (last.unwrap_or_else(|| one.place.commit.clone()), " (main as the log last has it, which may be behind)")
        }
    };
    let git = Merger::new(Repo { store: store.join(".git"), remote: None, trunk: project.trunk.clone(), joins: project.joins.clone(), name: "landing".into(), email: "landing@localhost".into(), swaps: 1, guard: None });
    let take = Take { tip: one.place.parent.clone(), over: Some(one.place.commit.clone()), joins_history: false, message: format!("a look at taking out {}", one.change.0) };
    let on = format!("on {} at {}{seen}", project.trunk, short(&head));
    lines.push(match git.merge(&head, &take) {
        Merge::Clean(_) => format!("the revert applies cleanly {on}"),
        Merge::Conflict(clashes) => format!("the revert does NOT apply cleanly {on}: it clashes in {}", paths(clashes.keys().collect())),
        Merge::AlreadyIn => format!("nothing of it is left {on}"),
        Merge::Unknown(why) => format!("whether the revert applies cleanly {on} is not known: {why}"),
    });
    Ok(lines)
}

/// The three facts the reader pick reads off the fleet home and the seat records: where the memos are, the
/// `seats.role_traits` rows, and each seat's recorded role. Read once for a pass.
pub(super) struct Picker<'a> {
    /// Where the planner writes the memos, read once for the pass.
    slots: PathBuf,
    /// `stopguard.slots_memo_s`, read once for the pass.
    window_s: f64,
    pub(super) trait_rows: &'a [String],
    /// Each seat's front seat record (`fleetd-front/seats/<seat>.json`), read once for the pass: its `test` mark and
    /// its `role`. None when the record did not read.
    seat_record: &'a (dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync),
    home: PathBuf,
    /// What the seats and the planner say of a seat now ([hand_seat_reads]).
    seat_now: SeatReader<'a>,
    silent: HashSet<String>,
    /// The seats that HAVE said something of their own since their last claim ran out: asked before one that never did.
    answered: HashSet<String>,
}

/// What the seats and the planner say of one seat now, beside what its record and its rest say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatNow {
    /// Its engine holds its turn.
    pub held: bool,
    /// Its rest lets it answer asks: a read is one.
    pub answers_only: bool,
    /// The mode of the pool it draws. None: no meter reads it.
    pub mode: Option<String>,
    /// It runs on another computer: it can open only what is on the remote, so it is not asked to read before a landing.
    pub elsewhere: bool,
}

/// (seat, family, seat record).
pub type SeatReader<'a> = Box<dyn Fn(&str, &str, Option<&serde_json::Value>) -> SeatNow + 'a>;

/// A reader for one pass over the seats of the fleet at `home`.
pub type SeatReads = fn(&Path) -> SeatReader<'static>;

static SEAT_READS: OnceLock<SeatReads> = OnceLock::new();

/// The program that links the seats and the planner hands their word to the door, which links neither: a tie would put
/// the three one behind the other in every type check at the door. Where nobody hands it, as in the engine, the pick reads
/// what was last published ([published_reads]).
pub fn hand_seat_reads(reads: SeatReads) {
    let _ = SEAT_READS.set(reads); // fail-open-allow: the first hand stands, and there is one
}

/// What fleet last published of each seat's state, read once for the pass. It names no mode, so a meter reads as unread,
/// and no rest that answers asks. The words are fleetd-seats' state words, which the door does not link. A file that is
/// missing, unreadable or older than its own `max_age_s` says nothing of any seat.
fn published_reads(home: &Path) -> SeatReader<'static> {
    let now = Wall.now_ms() as f64 / 1000.0;
    let seats = fleetd_infra::filecache::read_bounded(&home.join("_global/.state/rulehost/seat-facts.json"), 8 << 20)
        .ok() // fail-open-allow: a file that does not read drops nobody from the pick
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok()) // fail-open-allow: nor does one that does not parse
        .filter(|doc| doc["at"].as_f64().zip(doc["max_age_s"].as_f64()).is_some_and(|(at, max)| now - at <= max))
        .and_then(|mut doc| match doc["seats"].take() { serde_json::Value::Object(seats) => Some(seats), _ => None })
        .unwrap_or_default();
    Box::new(move |seat, _, _| {
        let word = seats.get(seat).and_then(|row| row["live"].as_str()).unwrap_or_default();
        SeatNow {
            // Its turn is held or its account refuses it, or it is at rest.
            held: matches!(word, "Cut off" | "Paused" | "Asleep"),
            answers_only: false,
            // A wall park holds it.
            mode: (word == "Parked").then(|| "WALLED".to_owned()),
            elsewhere: word == "On another computer",
        }
    })
}

impl<'a> Picker<'a> {
    /// Reads the settings and the memo directory ONCE for the pass: neither is read per candidate.
    pub(super) fn new(home: &Path, trait_rows: &'a [String],
                      seat_record: &'a (dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync)) -> Self {
        let fleet = Product::fleet(&home.join("_global"), Some(&fabhome::beside(home)), Catalog::shipped_fleet_arc());
        let window_s = next::words_of(&fleet, "stopguard.slots_memo_s").ok()
            .and_then(|w| w.first().and_then(|v| v.trim().parse::<f64>().ok()))
            .unwrap_or(MEMO_WINDOW_DEFAULT);
        let seat_now: SeatReader<'a> = SEAT_READS.get().map_or_else(|| published_reads(home) as SeatReader<'a>, |reads| reads(home));
        Self { slots: slots_dir(home), window_s, trait_rows, seat_record, home: home.to_owned(), seat_now, silent: HashSet::new(), answered: HashSet::new() }
    }

    /// Hands in the seats that ran out two asks in a row and have said nothing of their own since ([silent_twice]). The
    /// claim rows come from what the caller already read of this project's log; nothing else is read here.
    pub(super) fn with_silent(mut self, rows: &[Entry]) -> Self {
        let (silent, answered) = silent_twice(rows);
        self.silent = silent;
        self.answered = answered;
        self
    }

    /// The planner's word for `seat`, out of the memo read once.
    fn word(&self, seat: &str) -> Option<String> {
        used_as_of_memo(&self.slots, seat, self.window_s, Wall.now_ms())
    }

    /// Whether `seat` is at work on another read: the memo's own `running` against its own `effective`. A seat on
    /// "answers only" has no building places and counts as one, so it is free while nothing runs.
    fn at_work(&self, seat: &str) -> Option<bool> {
        let doc = read_memo(&self.slots, seat)?;
        let n = |k: &str| doc.get(k).and_then(serde_json::Value::as_i64).unwrap_or(0);
        Some(n("running") >= n("effective").max(1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rule {
    Advisor,
    Pair,
}

impl Rule {
    /// The word the landing log's row names.
    pub(super) fn word(self) -> &'static str {
        match self {
            Rule::Advisor => "advisor",
            Rule::Pair => "pair",
        }
    }
}

/// Where the planner writes its free-slots memos: `_global` plus `planner.slots_dir` (`.state` when that word does not
/// read or is not a plain relative path). The planner resolves the same word against the same root
/// (`fleetd_planner::settings::Settings::path`), and the live memos are `_global/.state/stopguard-slots-SEAT.json`.
fn slots_dir(home: &Path) -> PathBuf {
    let global = home.join("_global");
    let path = global.join(PLANNER_SETTINGS);
    let word = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false).ok()
        .and_then(|(raw, _)| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|doc| doc.get(PLANNER_SLOTS_DIR).and_then(serde_json::Value::as_str).map(str::to_owned));
    // fail-open-allow: an override that does not read, is empty, or is not a plain relative path names the shipped `.state`.
    match word.filter(|w| !w.trim().is_empty() && !w.starts_with('/') && !w.contains("..")) {
        Some(w) => global.join(w.trim()),
        None => global.join(SLOTS_DIR_DEFAULT),
    }
}

/// One seat's memo as written, whatever its version or age: the words the door reads and the numbers it reads beside
/// them. None when the file is gone or does not read.
fn read_memo(slots: &Path, seat: &str) -> Option<serde_json::Value> {
    let path = slots.join(format!("stopguard-slots-{seat}.json"));
    // fail-open-allow: a memo that is gone or half written names no word, and the pair rule asks.
    let (raw, _) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// The planner's word for one seat, read from its free-slots memo (`stopguard-slots-SEAT.json`): "advisor", "builder"
/// or "none". None when there is no memo, its version is not the writer's, it is older than the window, or it names no
/// `used_as`: the door then asks by the pair rule as today. THE DOOR WORKS OUT NO CREDIT AND NO STRENGTH ITSELF: it
/// reads this one word and nothing else of it.
pub(super) fn used_as_of_memo(slots: &Path, seat: &str, window_s: f64, now_ms: u64) -> Option<String> {
    let doc = read_memo(slots, seat)?;
    if doc.get("v").and_then(serde_json::Value::as_i64) != Some(MEMO_VERSION) {
        return None;
    }
    let at = doc.get("at").and_then(serde_json::Value::as_f64)?;
    if !(0.0..window_s).contains(&(now_ms as f64 / 1000.0 - at)) {
        return None;
    }
    doc.get("used_as").and_then(serde_json::Value::as_str).map(str::to_owned)
}

/// Whether `seat` is one the door drops from every reader before either rule.
pub(super) fn is_no_candidate(pick: &Picker<'_>, seat: &str) -> bool {
    let rec = (pick.seat_record)(seat);
    let role = rec.as_ref().and_then(|r| r.get("role")).and_then(serde_json::Value::as_str);
    let t = fleetd_infra::role_traits::Traits::new(pick.trait_rows, seat, role);
    if !t.on(fleetd_infra::role_traits::REVIEWS) || rec.as_ref().is_some_and(|r| r.get("test").is_some()) {
        return true;
    }
    match pick.word(seat) {
        None => false,
        Some(word) => word == "none",
    }
}

/// What is said of `seat` now.
fn seat_now(pick: &Picker<'_>, seat: &str, family: &str) -> SeatNow {
    (pick.seat_now)(seat, family, (pick.seat_record)(seat).as_ref())
}

/// An ask counts when its time ran out and its change had NO answer of anybody's — another reader read it, an ask that
/// went through, or the change going in — so that a seat whose reading was never wanted is not called silent. Any word of
/// its own brings it back at once, and the name is compared through [desk::seat_of], so a word under a seat's helper is a
/// word of the seat: a reading ([`Event::Read`], [`Event::ReadAfter`], [`Event::Reread`]), a no of it ([`words::no`] in a
/// [`Event::Beat`]), or a change landed under its name.
///
/// Read from the rows the picker's caller already has ([`Rows::only`]), which must HOLD the claims: a lifecycle reading
/// ([`heads::with_lifecycle`]) keeps `Asked`, `Landed`, `Refused`, `TakenOut` and `Through` alone, and holds no `Reading`.
/// No file, no setting and no clock of its own. Who
/// MAY read is not changed by it: with nobody else left the picker asks the silent one all the same, and the pair rule
/// and the turn among those left stand as today.
pub(super) fn silent_twice(rows: &[Entry]) -> (HashSet<String>, HashSet<String>) {
    // A claim that ran out longer ago than this is nobody's news, as in silent_asks.
    const OLD_MS: u64 = 86_400_000;
    let now = rows.last().map_or(0, |e| e.at_ms);
    // One ask of a seat: the claim's own tip, its position in `rows`, when it was, and when its time ran out.
    struct Ask {
        change: Oid,
        idx: usize,
        at: u64,
        over: Option<u64>,
    }
    let mut asks: HashMap<String, Vec<Ask>> = HashMap::new();
    // Latest log index where a change went in (Through or Landed): only answers a claim that started BEFORE that index,
    // never a post-land flagged read ask that follows the landing itself.
    let mut answered: HashMap<Oid, usize> = HashMap::new();
    // Every reading of each tip: by whose seat, and when. A claim is answered by a word of ANOTHER's by the time its
    // ask ran out; the seat's own reading is its own word, and stands in `said` alone.
    let mut reads: HashMap<Oid, Vec<(String, u64)>> = HashMap::new();
    // The tips each change was asked at, by its change: a claim is keyed on the tip, a landing on the change.
    let mut asked_at: HashMap<ChangeId, Vec<Oid>> = HashMap::new();
    // The seat's last word of its own, by the time it was: a word BEFORE its last two asks is no word since them.
    let mut said: HashMap<String, u64> = HashMap::new();
    let speak = |said: &mut HashMap<String, u64>, seat: &str, at: u64| {
        let seat = seat.to_ascii_lowercase();
        said.entry(seat).and_modify(|last| *last = (*last).max(at)).or_insert(at);
    };
    for (idx, e) in rows.iter().enumerate() {
        match &e.event {
            Event::Reading { change, by, until_ms, .. } => {
                asks.entry(seat_of(by).to_owned()).or_default().push(Ask { change: change.clone(), idx, at: e.at_ms, over: (*until_ms > e.at_ms).then_some(*until_ms) });
            }
            Event::ReadingOver { by, .. } => {
                if let Some(last) = asks.get_mut(seat_of(by)).and_then(|all| all.last_mut()) {
                    last.over = Some(last.over.unwrap_or(e.at_ms).max(e.at_ms));
                }
            }
            // A change asked for: its tip is what a claim on it is keyed on, so the tip stands by its change and its
            // LANDING answers the claim through it — never the ask alone, which every flagged read follows.
            Event::Asked(c) => {
                asked_at.entry(c.id.clone()).or_default().push(c.tip.clone());
                // An ask rewritten from a `Through` went in already: it answers every earlier claim on it there and then.
                if c.through.is_some() {
                    answered.insert(c.tip.clone(), idx);
                }
            }
            // A change that went out or was sent back answers every earlier claim on it, and a landing is a word of its
            // author's own: it stands in `said` too, or the arm below never sees it.
            _ if e.event.answers().is_some() => {
                if let Event::Landed(l) = &e.event {
                    answered.insert(l.place.commit.clone(), idx);
                    for tip in asked_at.get(&l.change).into_iter().flatten() {
                        answered.insert(tip.clone(), idx);
                    }
                    speak(&mut said, seat_of(&l.author), e.at_ms);
                }
            }
            // A word of its own: a reading of a change answers the claim on it, whoever said it, and stands in `said`.
            // The tip stands by its time, so a seat that read only AFTER an ask ran out is not cleared of that ask.
            Event::Read { tip, by, .. } | Event::ReadAfter { change: tip, by, .. } | Event::Reread { commit: tip, by, .. } => {
                reads.entry(tip.clone()).or_default().push((seat_of(by).to_ascii_lowercase(), e.at_ms));
                speak(&mut said, seat_of(by), e.at_ms);
            }
            Event::Beat { did, .. } => {
                if let Some(no) = words::no(did) {
                    speak(&mut said, seat_of(&no.by), e.at_ms);
                }
            }
            _ => {}
        }
    }
    let mut out: HashSet<String> = HashSet::new();
    let mut spoke: HashSet<String> = HashSet::new();
    for (seat, all) in asks {
        let last_two: Vec<&Ask> = all.iter().rev().take(2).collect();
        let last_word = said.get(&seat.to_ascii_lowercase()).copied();
        let spoke_since = last_two.iter().any(|a| last_word.is_some_and(|at| at >= a.at));
        // A seat that said something of its own since them is asked before one that never did, whatever its claims did.
        if spoke_since {
            spoke.insert(seat);
            continue;
        }
        // Two asks in a row, each of the last day, each ran out, and none answered by another before its time ran out.
        let answered_in_time = |seat: &str, a: &Ask| {
            answered.get(&a.change).is_some_and(|&at_idx| at_idx > a.idx)
                || a.over.is_some_and(|over| reads.get(&a.change).is_some_and(|all| all.iter().any(|(who, at)| *at <= over && !who.eq_ignore_ascii_case(seat))))
        };
        if last_two.len() == 2 && last_two.iter().all(|a| !answered_in_time(&seat, a) && now.saturating_sub(a.at) < OLD_MS && a.over.is_some_and(|at| at <= now)) {
            out.insert(seat);
        }
    }
    (out, spoke)
}

/// Why nobody is to ask `seat` for a read now, in a word. Who MAY read is not changed by it: a read it says all the same
/// counts.
fn out_why(pick: &Picker<'_>, seat: &str, family: &str) -> Option<&'static str> {
    let rec = (pick.seat_record)(seat);
    let has = |key: &str| rec.as_ref().and_then(|r| r.get(key)).filter(|v| !v.is_null());
    if is_no_candidate(pick, seat) {
        return Some(if has("test").is_some() { "a test agent" } else if pick.word(seat).as_deref() == Some("none") { "takes no work" } else { "reviews off" });
    }
    let now = seat_now(pick, seat, family);
    // A record that names no process here: it ended, or it never began. One on another computer has its process there,
    // and one that answers at once when a word reaches it is not left out for where it stands. A name with NO record at
    // all never reaches here: the seats the picker is given come from `alone::may_read`, which keeps only a seat whose
    // own record reads and is neither retired nor archived (`is_seat_active` in rust/crates/fleetd-gates/src/land/alone.rs).
    if rec.is_some() && has("session_pid").is_none() && !now.elsewhere {
        return Some("not running");
    }
    if now.held {
        return Some("held");
    }
    // One that answers asks only rests from all else: a read is an ask (and the advisor recipe asks such a one first).
    if !now.answers_only && super::lead::resting(&pick.home, seat, Wall.now_ms() as f64 / 1000.0) {
        return Some("at rest");
    }
    (now.mode.as_deref() == Some("WALLED")).then_some("walled")
}

/// Each seat that may read the change and is not asked, with why: what is said where nobody is left.
pub(super) fn left_out(author: &str, author_fam: &str, seats: &[(String, String)], asked: &[String], pick: &Picker<'_>) -> Vec<String> {
    let mut all: Vec<String> = seats
        .iter()
        .filter(|(s, f)| fleetd_land::readers::counts(s, f, author, author_fam))
        .filter_map(|(s, f)| {
            let why = if asked.iter().any(|a| a.eq_ignore_ascii_case(s)) { Some("asked, silent") } else { out_why(pick, s, f) };
            why.map(|why| format!("{s} {why}"))
        })
        .collect();
    all.sort();
    all.dedup();
    all
}

/// Whether the seat a claim was made of can answer now ([out_why]).
fn reader_down(pick: &Picker<'_>, seat: &str, family: &str) -> bool {
    out_why(pick, seat, family).is_some()
}

/// Whether a claim of a reading is still running: its wait has not yet run out AND its seat can answer now.
fn claim_runs(pick: &Picker<'_>, by: &str, family: &str, until: u64, now_ms: u64) -> bool {
    until > now_ms && !reader_down(pick, seat_of(by), family)
}

/// Why nobody was asked, and who was told.
fn nobody_words(out: &[String], lead: Option<&str>) -> String {
    let out = if out.is_empty() { "no seat of another known family may read it".to_owned() } else { out.join(", ") };
    let told = lead.map_or_else(|| "no lead is named, so none was told".to_owned(), |lead| format!("the lead {lead} is told"));
    format!("nobody could be asked to read it ({out}); {told}")
}

/// A time on the Pacific clock.
fn pacific(ms: u64) -> String {
    let secs = i64::try_from(ms / 1000).unwrap_or_default();
    fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles")
        .map_or_else(|_| format!("{} UTC", fleetd_infra::time::Zone::utc().clock_12h(secs)), |z| format!("{} PT", z.clock_12h(secs)))
}

/// What became of the ask for a change that waits to be read first.
pub(super) struct FirstAsk {
    /// For its author, under the refusal.
    pub(super) said: String,
    /// The seat to tell, and the row for it: only when it is asked now. None for the seat: nobody is left, and the row
    /// is for the lead.
    pub(super) tell: Option<(Option<String>, String)>,
}

/// Leaves out of the ask each agent that wrote a commit of the change, and its whole family: `wrote` holds the commits'
/// `Fleet-Seat` words, one a line.
fn drop_part_authors(seats: &mut Vec<(String, String)>, wrote: &str, family: impl Fn(&str) -> Option<String>) {
    let wrote: Vec<&str> = wrote.lines().map(|s| seat_of(s.trim())).filter(|s| !s.is_empty()).collect();
    // A writer who may not read here still takes the family out.
    let families: Vec<String> = wrote.into_iter()
        .filter_map(|w| seats.iter().find(|(s, _)| w.eq_ignore_ascii_case(s)).map(|(_, f)| f.clone()).or_else(|| family(w)))
        .collect();
    seats.retain(|(_, f)| !families.iter().any(|w| fleetd_infra::seatfamily::same_eyes(w, f)));
}

const JOB_QUERY_WALL: Duration = Duration::from_secs(2);
const JOB_LIMIT: usize = 200;

pub(crate) fn tests_on_commit(fab: &Path, store: &Path, commits: &[&str], lane: &str) -> String {
    let prefix = "tests on this commit: ";
    let mut cmd = Command::new(fab);
    // Not --compact: compact_job_doc drops `tip`, and the newest job of this commit is picked by it.
    cmd.args(["job", "list", "--limit", &JOB_LIMIT.to_string(), "--json"]).current_dir(store);
    for name in super::git::SELECTION_ENV {
        cmd.env_remove(name);
    }
    let Ok(ran) = fleetd_infra::child::bounded(&mut cmd, None, JOB_QUERY_WALL) else {
        return format!("{prefix}not known");
    };
    let Some(jobs) = ran.ok().then(|| shared::last_json(&ran.out_text())).flatten()
        .and_then(|doc| doc.get("jobs").cloned())
        .and_then(|v| v.as_array().cloned()) else {
        return format!("{prefix}not known");
    };
    let word = |j: &serde_json::Value, key: &str| j.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
    // The words of a job are a list; those of a shell are its last one.
    let command = |j: &serde_json::Value| match j.get("command").and_then(serde_json::Value::as_array) {
        Some(all) => {
            let all: Vec<&str> = all.iter().filter_map(serde_json::Value::as_str).collect();
            if let ["sh" | "bash", "-c", said, ..] = all[..] { said.to_owned() } else { all.join(" ") }
        }
        None => word(j, "command"),
    };
    let exact = |j: &serde_json::Value| commits.contains(&word(j, "tip").as_str());
    let of_lane = |j: &serde_json::Value| j.pointer("/serves/lane").and_then(serde_json::Value::as_str).is_some_and(|l| !lane.is_empty() && l == lane);
    let newest = jobs.iter()
        .filter(|j| command(j).contains("test") && (exact(j) || of_lane(j)))
        .max_by_key(|j| (exact(j), j.get("created_ms").and_then(serde_json::Value::as_u64).unwrap_or(0)));
    let Some(job) = newest else {
        if jobs.len() >= JOB_LIMIT {
            let back = jobs.iter().filter_map(|j| j.get("created_ms").and_then(serde_json::Value::as_u64)).min();
            return match back {
                Some(ms) => format!("{prefix}not found among the newest {JOB_LIMIT} jobs (back to {})", pacific(ms)),
                None => format!("{prefix}not found among the newest {JOB_LIMIT} jobs"),
            };
        }
        return format!("{prefix}none found in fab");
    };
    let older = if exact(job) { String::new() } else { format!("none, but on {} of this lane ", word(job, "tip").chars().take(12).collect::<String>()) };
    let said: String = command(job).chars().take(60).collect();
    format!("{prefix}{older}{} ({}), {said}", word(job, "job_id"), word(job, "state"))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn ask_first_read(rows: &[Entry], log: &Rows, change: &Change, seats: &[(String, String)], pairs: &[String],
                             pick: &Picker<'_>, lead: Option<&str>, now_ms: u64, fab: &Path, store: &Path, home: &Path) -> Result<FirstAsk, Fault> {
    let claims: Vec<(&str, &str, u64, u64)> = rows.iter()
        .filter_map(|e| match &e.event { Event::Reading { change: at, by, family, until_ms, .. } if *at == change.tip => Some((by.as_str(), family.as_str(), e.at_ms, *until_ms)), _ => None })
        .collect();
    let asked: Vec<String> = claims.iter().map(|(by, ..)| seat_of(by).to_owned()).collect();
    // By the tip and not by a count of asks, so that who is named as next is who is asked next.
    let turn = change.tip.as_str().get(..8).and_then(|h| usize::from_str_radix(h, 16).ok()).unwrap_or(0);
    // A commit that waits to be read first may be nowhere but here; after a landing main reaches every seat.
    let far = |seat: &str, family: &str| seat_now(pick, seat, family).elsewhere;
    let named = change.reader.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let found = named.and_then(|seat| seats.iter().find(|(s, _)| seat_of(s).eq_ignore_ascii_case(seat)));
    let named_out = |asked: &[String]| found.as_ref()
        .filter(|(seat, _)| !asked.iter().any(|a| a.eq_ignore_ascii_case(seat)))
        .and_then(|(seat, family)| {
            let why = out_why(pick, seat, family)
                .or_else(|| far(seat, family).then_some("on another computer, reads after a landing only"))
                .or_else(|| (!fleetd_land::readers::counts(seat, family, &change.author, &change.author_family)).then_some("a seat of your family reads after a landing only"));
            why.map(|why| (seat.as_str().to_owned(), why))
        });
    let next = |asked: &[String]| {
        let rest: Vec<(String, String)> = seats.iter().filter(|(s, f)| !asked.iter().any(|a| a.eq_ignore_ascii_case(s)) && !far(s, f)).cloned().collect();
        if named_out(asked).is_none() {
            if let Some((seat, _)) = found.filter(|(seat, _)| !asked.iter().any(|a| a.eq_ignore_ascii_case(seat))) {
                return Some(seat.clone());
            }
        }
        pick_flagged_reader(&change.author, &change.author_family, &rest, pairs, turn, false, pick).map(|(seat, _)| seat)
    };
    let then = |asked: &[String], until: u64| next(asked).map_or_else(
        || format!("nobody else is left to ask after {}", pacific(until)),
        |seat| format!("if it is silent until {}, {seat} is asked next", pacific(until)));
    if let Some((by, _family, since, until)) = claims.iter().rev().find(|(by, family, _, until)| claim_runs(pick, by, family, *until, now_ms)) {
        return Ok(FirstAsk { said: format!("asked: {by}, since {}; {}", pacific(*since), then(&asked, *until)), tell: None });
    }
    if let Some(seat) = named.filter(|name| found.is_none() && !asked.iter().any(|s| s.eq_ignore_ascii_case(name))) {
        let told = lead.map_or_else(|| "no lead is named, so none was told".to_owned(), |lead| format!("the lead {lead} is told"));
        let said = format!("read first: {}, {} (tip {}) by {}: no seat named {seat} may read this change; nobody is asked and the change waits; {told}",
            change.project, change.id.0, change.tip, change.author);
        return Ok(FirstAsk { said: said.clone(), tell: Some((None, said)) });
    }
    let Some(seat) = next(&asked) else {
        let mut out = left_out(&change.author, &change.author_family, seats, &asked, pick);
        out.extend(seats.iter()
            .filter(|(s, f)| fleetd_land::readers::counts(s, f, &change.author, &change.author_family) && !asked.iter().any(|a| a.eq_ignore_ascii_case(s)) && out_why(pick, s, f).is_none() && far(s, f))
            .map(|(s, _)| format!("{s} on another computer, reads after a landing only")));
        out.sort();
        let said = match named_out(&asked) {
            Some((named_seat, why)) => format!("the reader you named, {named_seat}, is {why}; {}", nobody_words(&out, lead)),
            None => nobody_words(&out, lead),
        };
        let row = format!("read first: {}, {} (tip {}) by {}: {said}", change.project, change.id.0, change.tip, change.author);
        return Ok(FirstAsk { said, tell: Some((None, row)) });
    };
    let family = seats.iter().find(|(s, _)| *s == seat).map_or_else(|| fleetd_land::readers::UNKNOWN.to_owned(), |(_, f)| f.clone());
    let until = now_ms.saturating_add((DEFAULT_READ_DEADLINE_S * 1000.0) as u64);
    // Enter and the silent sweep can both have picked from the same snapshot. Only the writer asks.
    let same_tip = |e: &Event| matches!(e, Event::Reading { change: at, .. } if *at == change.tip);
    if !log.append_unless(same_tip, rows.last().map_or(0, |e| e.seq), now_ms,
        Event::Reading { change: change.tip.clone(), by: seat.clone(), family, until_ms: until })? {
        let current = log.only(same_tip);
        let mut asked = Vec::new();
        let mut winner = None;
        for e in &current {
            if let Event::Reading { by, until_ms, .. } = &e.event {
                asked.push(seat_of(by).to_owned());
                winner = Some((by, e.at_ms, *until_ms));
            }
        }
        let (by, since, until) = winner.ok_or_else(|| Fault("the concurrent reading is missing from the log".into()))?;
        let said = match named_out(&asked) {
            Some((named_seat, why)) => format!("the reader you named, {named_seat}, is {why}; asked instead: {by}, since {}; {}", pacific(since), then(&asked, until)),
            None => format!("asked: {by}, since {}; {}", pacific(since), then(&asked, until)),
        };
        return Ok(FirstAsk { said, tell: None });
    }
    let said = match named_out(&asked) {
        Some((named_seat, why)) => format!("the reader you named, {named_seat}, is {why}; asked instead: {seat}, since {}; {}", pacific(now_ms), then(&[asked, vec![seat.clone()]].concat(), until)),
        None => format!("asked: {seat}, since {}; {}", pacific(now_ms), then(&[asked, vec![seat.clone()]].concat(), until)),
    };
    let put_back = rows.iter().rev().find_map(|e| if let Event::Beat { did, .. } = &e.event { words::put_back(did).filter(|(tip, _)| *tip == change.tip) } else { None });
    let put_back = put_back.map_or_else(String::new, |(_, said)| format!(" — {said}"));
    let row = format!("read first: {}, {} (tip {}) by {} waits for your read until {} — {}",
        change.project, change.id.0, change.tip, change.author, pacific(until), look_of(home, &change.project, &change.base, &change.tip, &change.tip))
        + &format!(" (or --no WHY){put_back}")
        + &format!(" — {}", tests_on_commit(fab, store, &[change.tip.as_str()], branch_of(&change.id))) + words::READ_HOW;
    Ok(FirstAsk { said, tell: Some((Some(seat), row)) })
}

/// The changes that wait to be read first and whose reader has been silent past its time: the next one is owed an ask.
fn silent_asks(log: &Rows, now_ms: u64, pick: &Picker<'_>) -> Vec<Change> {
    /// A claim that ran out longer ago than this is nobody's news.
    const OLD_MS: u64 = 86_400_000;
    // The lifecycle reading does not hold the claims.
    let rows = &log.only(|e| matches!(e, Event::Reading { .. } | Event::Asked(_)) || e.answers().is_some());
    let mut until: HashMap<&Oid, u64> = HashMap::new();
    let mut reader: HashMap<&Oid, (String, String)> = HashMap::new();
    for e in rows {
        if let Event::Reading { change, by, family, until_ms, .. } = &e.event {
            until.insert(change, *until_ms);
            reader.insert(change, (seat_of(by).to_owned(), family.clone()));
        }
    }
    let mut lands = fleetd_land::lands::Lands::default();
    // Every tip that has a claim, and those of them whose time ran out. A claim is late when its wait ran out, OR its
    // reader cannot answer now: a reader that goes down after its ask costs no wait of its own.
    let claimed: HashSet<&Oid> = until.keys().copied().collect();
    // A claim is late when its wait ran out (and not longer ago than OLD_MS), OR it is still inside its wait but its
    // reader went down after its ask: then the next one who can answer is asked at once. ONE question with
    // [ask_first_read] ([claim_runs]). The chained part takes only claims STILL inside their wait, so an old expired
    // claim of a dead branch is never owed an ask again.
    let late: HashSet<&Oid> = until.iter()
        .filter(|(_, until)| **until <= now_ms && now_ms - **until < OLD_MS)
        .map(|(tip, _)| *tip)
        .chain(reader.iter().filter(|(tip, (seat, family))| until[*tip] > now_ms && reader_down(pick, seat, family)).map(|(tip, _)| *tip))
        .collect();
    lands.add(rows.iter().filter(|e| matches!(e.event, Event::Asked(_)) || e.event.answers().is_some()).cloned().collect());
    let mut held: HashSet<&Oid> = lands.held().filter(|tip| late.contains(tip)).collect();
    let waits: HashSet<&Oid> = lands.held().collect();
    let tip_of = |name: &str| rows.iter().rev().find_map(|e| match &e.event {
        Event::Asked(c) if c.through.is_none() && branch_of(&c.id) == name => Some(&c.tip),
        _ => None,
    });
    let owed_tips: Vec<&Oid> = rows.iter().filter(|e| matches!(e.event, Event::Refused { why: Refusal::ReadFirst(_), .. } if now_ms.saturating_sub(e.at_ms) < OLD_MS)).filter_map(|e| match &e.event {
        Event::Refused { change, .. } => Some(change),
        _ => None,
    }).filter_map(|change| tip_of(branch_of(change))).filter(|tip| !claimed.contains(tip) && waits.contains(tip)).collect();
    held.extend(owed_tips);
    if held.is_empty() { return Vec::new(); }
    // Only a standing no suspends replacement. Read the history of these late tips alone.
    let no = readers::standing_no(log.only(|e| match e {
        Event::Beat { did, .. } => words::no(did).is_some_and(|n| held.contains(&n.tip)),
        Event::Read { tip, .. } => held.contains(tip),
        _ => false,
    }));
    let mut out: Vec<Change> = Vec::new();
    for e in rows.iter().rev() {
        if let Event::Asked(c) = &e.event {
            if c.through.is_none() && held.contains(&c.tip) && !no(c) && !out.iter().any(|seen| seen.tip == c.tip) {
                out.push(c.clone());
            }
        }
    }
    out
}

/// Which of the changes owed an ask are due one now.
fn silent_due<'a>(given_up: &mut HashMap<Oid, u64>, before: &HashMap<Oid, u64>, asks: &'a [Change], now_ms: u64) -> Vec<&'a Change> {
    let owed: HashSet<&Oid> = asks.iter().map(|c| &c.tip).collect();
    given_up.retain(|tip, at| owed.contains(tip) || before.get(tip) != Some(at));
    asks.iter()
        .filter(|c| !given_up.get(&c.tip).is_some_and(|at| now_ms < *at))
        .collect()
}

pub(super) fn role_trait_rows(home: &Path) -> Vec<String> {
    let fleet = Product::fleet(&home.join("_global"), Some(&fabhome::beside(home)), Catalog::shipped_fleet_arc());
    next::words_of(&fleet, fleetd_infra::role_traits::KEY).unwrap_or_default()
}

/// Picks a cross-family reader for a flagged unread landing. The planner's word comes first: for a danger of veto rank
/// 0 or 1 (deletions, migrations, money, logins) an advisor who is not at work on another read is asked. Otherwise the
/// pair rule as today: it prefers the family named for `author_fam` in `land.read.pairs` (`from=to`), then round-robins
/// across eligible seats by `turn` so one seat is never flooded. The pick never becomes a wait: it asks and moves on.
///
/// There is no second ask when the advisor does not answer by half of `land.read.deadline_s`, and none is wanted: the
/// claim the ask writes ends by itself at `until_ms`, and `lanefill.unread_readers` then starts another reader.
///
/// Before BOTH rules, a seat that cannot answer now is no candidate ([out_why]: a `test` mark, `reviews:off`, a
/// planner word of `none`, no seat record of its own, not running, held, at rest, its pool walled). No fresh memo drops
/// nothing and the pair rule asks as today. The pair rule asks one whose pool no meter reads only where its preferred
/// seats hold no other.
pub(super) fn pick_flagged_reader(author: &str, author_fam: &str, seats: &[(String, String)], pairs: &[String], turn: usize,
                                  urgent: bool, pick: &Picker<'_>) -> Option<(String, Rule)> {
    let mut eligible: Vec<(&str, &str)> = seats
        .iter()
        .filter(|(s, f)| fleetd_land::readers::counts(s, f, author, author_fam))
        .map(|(s, f)| (s.as_str(), f.as_str()))
        .collect();
    eligible.sort_by(|a, b| a.0.cmp(b.0));
    eligible.dedup_by(|a, b| a.0.eq_ignore_ascii_case(b.0));
    eligible.retain(|(s, f)| out_why(pick, s, f).is_none());
    let silent_of = |seat: &str| pick.silent.iter().any(|one| one.eq_ignore_ascii_case(seat));
    let spoke = |seat: &str| pick.answered.iter().any(|one| one.eq_ignore_ascii_case(seat));
    eligible.retain(|(s, _)| !silent_of(s) || spoke(s));
    eligible.sort_by_key(|(s, _)| !spoke(s));
    if eligible.is_empty() {
        eligible = seats.iter()
            .filter(|(s, f)| fleetd_land::readers::counts(s, f, author, author_fam) && out_why(pick, s, f).is_none() && silent_of(s))
            .map(|(s, f)| (s.as_str(), f.as_str()))
            .collect();
    }
    if eligible.is_empty() {
        return None;
    }
    if urgent {
        // An advisor at work on another read is asked all the same: its memo's own numbers say whether it has a place.
        let advisor = eligible.iter()
            .find(|(s, _)| pick.word(s).as_deref() == Some("advisor") && pick.at_work(s) == Some(false));
        if let Some((seat, _)) = advisor {
            return Some((seat.to_string(), Rule::Advisor));
        }
    }
    let preferred = pairs
        .iter()
        .filter_map(|p| p.split_once('='))
        .find_map(|(from, to)| fleetd_infra::seatfamily::same_eyes(from.trim(), author_fam).then(|| to.trim()))
        .filter(|t| !t.is_empty());
    if let Some(pref) = preferred {
        if eligible.iter().any(|(_, f)| fleetd_infra::seatfamily::same_eyes(f, pref)) {
            eligible.retain(|(_, f)| fleetd_infra::seatfamily::same_eyes(f, pref));
        }
    }
    let metered: Vec<&str> = eligible.iter()
        .filter(|(s, f)| seat_now(pick, s, f).mode.is_some_and(|mode| mode != "UNKNOWN"))
        .map(|(s, _)| *s)
        .collect();
    let pool = if metered.is_empty() { eligible.iter().map(|(s, _)| *s).collect() } else { metered };
    Some((pool[turn % pool.len()].to_owned(), Rule::Pair))
}

const READERS_MAX: usize = 5;
const READERS_BUDGET: Duration = Duration::from_secs(5);
/// How many words of one change are looked for.
const READERS_WORDS: usize = 60;
/// How long the look of a change's own size may take before the ask says it did not measure it. One call, never a loop.
const LOOK_AT: Duration = Duration::from_secs(5);
/// Files that hold what a program once wrote and read nothing: results kept in a repository would fill every place.
const NO_READERS: [&str; 8] = [":!*.json", ":!*.jsonl", ":!*.log", ":!*.txt", ":!*.out", ":!*.stdout", ":!*.patch", ":!*.csv"];

/// What another repository can hold a copy of, out of a change's own diff: the setting keys (quoted, dotted) and the
/// `const`/`static` names on its changed lines, and `folder/name` of a file it adds, renames or takes out. Never the bare
/// name of a file it only touched: `next` alone stands on 40,000 lines of the other projects.
fn words_elsewhere(diff: &str) -> Vec<String> {
    let key = |w: &str| {
        w.len() >= 8 && w.contains('.')
            && w.split('.').all(|part| part.starts_with(|c: char| c.is_ascii_lowercase()) && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
            && !matches!(w.rsplit('.').next(), Some("rs" | "py" | "md" | "json" | "jsonl" | "toml" | "sh" | "js" | "ts" | "tsx" | "css" | "html" | "txt" | "yml" | "yaml" | "lock" | "go" | "log"))
    };
    let named = |path: &str| {
        let mut parts = path.rsplitn(3, '/');
        match (parts.next(), parts.next()) {
            (Some(name), Some(folder)) => format!("{folder}/{name}"),
            _ => path.to_owned(),
        }
    };
    let (mut words, mut path) = (BTreeSet::new(), "");
    for line in diff.lines() {
        if let Some(head) = line.strip_prefix("diff --git a/") {
            path = head.rsplit(" b/").next().unwrap_or(head);
        } else if line.starts_with("new file mode") || line.starts_with("deleted file mode") {
            words.insert(named(path));
        } else if let Some(from) = line.strip_prefix("rename from ") {
            words.insert(named(from));
        } else if (line.starts_with('+') || line.starts_with('-')) && !line.starts_with("+++ ") && !line.starts_with("--- ") {
            words.extend(line.split(['"', '\'', '`']).filter(|w| key(w)).map(String::from));
            let mut said = line[1..].split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty());
            if said.any(|w| w == "const" || w == "static") {
                words.extend(said.next().filter(|w| w.len() >= 8 && w.contains('_') && !w.contains(|c: char| c.is_ascii_lowercase())).map(String::from));
            }
        }
    }
    words.into_iter().take(READERS_WORDS).collect()
}

/// A guest needs the entire object name and cannot reply by direct message.
pub(super) fn flagged_tail() -> String {
    " — guests: answer in the room, not by DM".to_owned()
}

/// Where the words of a flagged change ([words_elsewhere]) stand in the OTHER projects that land here: one `git grep` per
/// project over its trunk, one line per file, at most [READERS_MAX] in all, as `project path:line` and nothing of their
/// text. The ask waits for the look, at most [READERS_BUDGET]: with nothing found by then, or where git refuses the diff,
/// `not looked at`.
pub(super) fn readers_elsewhere(home: &Path, own: &str, landed: &Landed) -> String {
    let (rows, others) = projects_words(home).map(|rows| {
        let all = names_from(&rows);
        (rows, all.into_iter().filter(|name| name.as_str() != own).collect::<Vec<String>>())
    }).unwrap_or_else(|_| (Vec::new(), Vec::new()));
    let others: Vec<&String> = others.iter().collect();
    if others.is_empty() {
        return "none found in 0 projects".to_owned();
    }
    let started = Instant::now();
    let checkout = |name: &str| with_facts(home, |facts| right::checkout_at(facts.global, facts.fab_home, name));
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let (from, to) = (landed.place.parent.as_str(), landed.place.commit.as_str());
    // fail-open-allow: without the change's own diff there is nothing to look for, and the ask says so and goes on.
    let Ok(at) = checkout(own) else { return "not looked at".to_owned() };
    let diff = super::git::run(&at, &["diff", "--no-color", "--no-ext-diff", "-U0", "-M", from, to], READERS_BUDGET, &plain);
    if diff.code != 0 {
        return "not looked at".to_owned();
    }
    let words = words_elsewhere(&diff.out);
    if words.is_empty() {
        return "no key or file to look for".to_owned();
    }
    let needle = words.join("\n").into_bytes();
    let mut hits: Vec<String> = Vec::new();
    let mut looked = 0;
    for name in &others {
        let left = READERS_BUDGET.saturating_sub(started.elapsed());
        if left.is_zero() || hits.len() == READERS_MAX {
            break;
        }
        let Ok(root) = checkout(name) else { continue };
        let trunk = project::named(name.as_str(), &rows).map(|p| p.trunk).unwrap_or_else(|_| "HEAD".to_owned());
        let mut args = vec!["grep", "-n", "-I", "-F", "--max-count=1", "-f", "-", trunk.as_str(), "--", "."];
        args.extend(NO_READERS);
        let ran = super::git::run_input(&root, &args, left, &plain, Some(&needle));
        // fail-open-allow: a project whose git refuses, or whose trunk is not there, is one not looked at, and the ask goes on.
        if ran.code != 0 && ran.code != 1 {
            continue;
        }
        looked += 1;
        for line in ran.out.lines() {
            if hits.len() == READERS_MAX {
                break;
            }
            // `rev:path:line:text`: only the project, the path and the line go out, never the text of the hit.
            let mut parts = line.splitn(4, ':');
            let (_rev, path, at) = (parts.next(), parts.next(), parts.next());
            if let (Some(path), Some(at)) = (path, at) {
                hits.push(format!("{name} {path}:{at}"));
            }
        }
    }
    if started.elapsed() >= READERS_BUDGET && hits.is_empty() {
        return "not looked at".to_owned();
    }
    if hits.is_empty() {
        format!("none found in {looked} projects")
    } else {
        format!("{}: {}", hits.len(), hits.join(", "))
    }
}

fn repository_of(home: &Path, name: &str) -> Option<PathBuf> {
    let named = reads(home, name).ok().and_then(|(_, s)| s.map(|s| s.repo));
    let listed = projects_words(home).ok()
        .and_then(|rows| project::named(name, &rows).ok())
        .map(|p| PathBuf::from(p.url));
    named.or(listed)
}

/// fail-open-allow: a repository that does not read, a commit that is not in it, or git that refuses says so in the ask and
/// the ask goes out with the rest of it; nothing waits on the look but [LOOK_AT].
fn is_shipped_catalog(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(|f| f.to_str())
        .is_some_and(|f| f.starts_with("shipped_") && f.ends_with(".json"))
}

fn empty_not_a_switch_entry(entry: &serde_json::Value) -> Option<(String, String)> {
    let nas = entry
        .get("not_a_switch")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let kind = entry.get("type").and_then(|v| v.as_str());
    let def_label = match entry.get("default") {
        None => "(none)".to_owned(),
        Some(serde_json::Value::Null) => "null".to_owned(),
        Some(serde_json::Value::Bool(false)) => "false".to_owned(),
        Some(serde_json::Value::String(s)) if s.is_empty() => "\"\"".to_owned(),
        Some(serde_json::Value::Array(a)) if a.is_empty() => "[]".to_owned(),
        Some(serde_json::Value::Object(m)) if m.is_empty() => "{}".to_owned(),
        Some(serde_json::Value::Number(n))
            if matches!(kind, Some("int" | "number"))
                && (n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0)) =>
        {
            "0".to_owned()
        }
        Some(serde_json::Value::String(s))
            if kind == Some("choice")
                && matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "off" | "none" | "disabled" | "never" | "no"
                ) =>
        {
            format!("{s:?}")
        }
        _ => return None,
    };
    Some((def_label, nas.to_owned()))
}

fn read_catalog_keys(repo: &Path, rev: &str, path: &str) -> serde_json::Map<String, serde_json::Value> {
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let shown = super::git::run(repo, &["show", &format!("{rev}:{path}")], LOOK_AT, &plain);
    if shown.code != 0 {
        return serde_json::Map::new();
    }
    serde_json::from_str::<serde_json::Value>(&shown.out)
        .ok()
        .and_then(|v| v.get("keys").and_then(|k| k.as_object()).cloned())
        .unwrap_or_default()
}

fn collect_empty_not_a_switch_hits(
    repo: &Path,
    parents: &[&str],
    end: &str,
    catalogs: &[&str],
    hits: &mut BTreeMap<(String, String), String>,
) {
    for &path in catalogs {
        let tip_keys = read_catalog_keys(repo, end, path);
        if tip_keys.is_empty() {
            continue;
        }
        let parent_maps: Vec<_> = parents.iter().map(|p| read_catalog_keys(repo, p, path)).collect();
        for (key, value) in &tip_keys {
            let Some((def_label, nas)) = empty_not_a_switch_entry(value) else {
                continue;
            };
            if parent_maps
                .iter()
                .any(|pm| pm.get(key).and_then(empty_not_a_switch_entry).is_some())
            {
                continue;
            }
            let short_nas: String = nas.chars().take(80).collect();
            hits.insert(
                (path.to_owned(), key.clone()),
                format!("{key} (default {def_label}, not_a_switch: {short_nas:?})"),
            );
        }
    }
}

fn format_empty_not_a_switch_note(hits: &BTreeMap<(String, String), String>) -> Option<String> {
    (!hits.is_empty()).then(|| {
        let mut by_key: BTreeMap<&str, &str> = BTreeMap::new();
        for ((_, key), line) in hits {
            by_key.insert(key.as_str(), line.as_str());
        }
        let joined: Vec<&str> = by_key.into_values().collect();
        format!(
            "empty-default not_a_switch: {} (verify whether this is a feature shipping off)",
            joined.join(", ")
        )
    })
}

/// Inspects `base..end` in `repo` for any newly added (or newly empty) catalog key carrying `not_a_switch` with an empty/falsy default (`[]`, `{}`, `""`, `0`, `false`, `null`, or off choice).
fn empty_not_a_switch_note(repo: &Path, base: &str, end: &str) -> Option<String> {
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let changed = super::git::run(repo, &["diff", "--name-only", base, end], LOOK_AT, &plain);
    if changed.code != 0 {
        return None;
    }
    let catalogs: Vec<&str> = changed
        .out
        .lines()
        .map(str::trim)
        .filter(|p| is_shipped_catalog(p))
        .collect();
    if catalogs.is_empty() {
        return None;
    }
    let mut hits = BTreeMap::new();
    collect_empty_not_a_switch_hits(repo, &[base], end, &catalogs, &mut hits);
    format_empty_not_a_switch_note(&hits)
}

/// Inspects each own commit in `commits` against its own parent(s) (never `first^..last`, which pulls in unrelated
/// switches merged from `main`), joining any newly added empty-default `not_a_switch` keys that still stand at the tip.
fn unread_empty_not_a_switch_note(repo: &Path, commits: &[&str]) -> Option<String> {
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let mut hits: BTreeMap<(String, String), String> = BTreeMap::new();
    for &commit in commits {
        // `-c` on a merge commit reports only paths differing from ALL parents, so a clean merge of main's catalog
        // change is skipped outright, while a conflict/evil merge still checks against every parent.
        let changed = super::git::run(
            repo,
            &["diff-tree", "--no-commit-id", "-r", "--name-only", "--root", "-c", commit],
            LOOK_AT,
            &plain,
        );
        if changed.code != 0 {
            continue;
        }
        let catalogs: Vec<&str> = changed
            .out
            .lines()
            .map(str::trim)
            .filter(|p| is_shipped_catalog(p))
            .collect();
        if catalogs.is_empty() {
            continue;
        }
        let rev = super::git::run(repo, &["rev-list", "--parents", "-n", "1", commit], LOOK_AT, &plain);
        if rev.code != 0 {
            continue;
        }
        let parents: Vec<&str> = rev.out.split_whitespace().skip(1).collect();
        collect_empty_not_a_switch_hits(repo, &parents, commit, &catalogs, &mut hits);
    }
    if !hits.is_empty() && commits.len() > 1 {
        if let Some(&last) = commits.last() {
            let paths: BTreeSet<String> = hits.keys().map(|(p, _)| p.clone()).collect();
            let tip_by_path: BTreeMap<String, serde_json::Map<String, serde_json::Value>> = paths
                .into_iter()
                .map(|p| {
                    let keys = read_catalog_keys(repo, last, &p);
                    (p, keys)
                })
                .collect();
            hits.retain(|(path, key), _| {
                tip_by_path
                    .get(path)
                    .and_then(|keys| keys.get(key))
                    .and_then(empty_not_a_switch_entry)
                    .is_some()
            });
        }
    }
    format_empty_not_a_switch_note(&hits)
}

fn holds_both(repo: &Path, base: &Oid, end: &Oid) -> bool {
    super::git::run(repo, &["rev-list", "--no-walk", base.as_str(), end.as_str()], LOOK_AT, &[]).code == 0
}

pub(super) fn look_of(home: &Path, name: &str, base: &Oid, end: &Oid, read_target: &Oid) -> String {
    let named = repository_of(home, name);
    let store = desk::store_of(home, name);
    let chosen = [named.as_deref(), Some(store.as_path())]
        .into_iter().flatten()
        .find(|repo| holds_both(repo, base, end));
    let Some(at) = chosen else {
        let where_ = match (&named, store.is_dir()) {
            (Some(p), _) => format!("{} holds no {end}", p.display()),
            (None, true) => format!("{} holds no {end}", store.display()),
            (None, false) => "no repository named".to_owned(),
        };
        return format!("look: not measured ({where_}); then say: fleet land read {read_target} WORDS");
    };
    let plain = [("GIT_CONFIG_GLOBAL", "/dev/null")];
    let count = super::git::run(at, &["rev-list", "--count", "--no-merges", &format!("{base}..{end}")], LOOK_AT, &plain);
    let size = super::git::run(at, &["diff", "--shortstat", "-M", base.as_str(), end.as_str()], LOOK_AT, &plain);
    let commits = (count.code == 0).then(|| count.out.trim().to_owned()).filter(|n| !n.is_empty());
    let files = (size.code == 0).then(|| size.out.trim().to_owned()).filter(|s| !s.is_empty());
    let size = match (commits, files) {
        (Some(n), Some(s)) => format!("{n} commits, {s}"),
        _ => "size not measured".to_owned(),
    };
    let nas = empty_not_a_switch_note(at, base.as_str(), end.as_str())
        .map_or_else(String::new, |n| format!("; {n}"));
    format!("look: git -C {} diff {base}..{end} ({size}){nas}; then say: fleet land read {read_target} WORDS", at.display())
}

/// The memo version the planner's writer stamps (`seatlive::MEMO_VERSION`), and the freshness window a memo reader takes
/// when `stopguard.slots_memo_s` does not read (the same 300 s the chat door's slot reader takes).
const MEMO_VERSION: i64 = 1;
const MEMO_WINDOW_DEFAULT: f64 = 300.0;
/// The planner's own settings file and the two words it reads out of it (`fleetd_planner::settings::{OVERRIDES}`, and
/// `planner.slots_dir`, whose shipped default is `.state`): gates does not depend on fleetd-planner, so it reads the
/// same file by its own name rather than through the planner's reader.
const PLANNER_SETTINGS: &str = "settings.json";
const PLANNER_SLOTS_DIR: &str = "planner.slots_dir";
const SLOTS_DIR_DEFAULT: &str = ".state";
/// `land.read.deadline_s` when it does not read, for the minutes the landing-log row names beside the rule.
const DEFAULT_READ_DEADLINE_S: f64 = 900.0;

const PREVIEW_LOOK: Duration = Duration::from_secs(30);
const NAMES_LOOK: Duration = Duration::from_secs(15);

pub fn cli(args: &[String]) -> i32 {
    let mut words: Vec<&str> = args.iter().map(String::as_str).collect();
    let named = if words.first() == Some(&"--home") { words.drain(..2.min(words.len())).nth(1).map(PathBuf::from) } else { None };
    let home = || named.clone().map_or_else(home, Ok);
    let got = match words.as_slice() {
        ["run", name] => home().and_then(|h| run(&h, name)).map(|()| Said { done: true, lines: vec!["ended".into()] }),
        ["enter", name] => home().and_then(|h| enter(&h, name, Path::new("."))),
        ["enter", name, dir] => home().and_then(|h| enter(&h, name, Path::new(dir))),
        ["undo", name, "--withdraw", change] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Withdraw { project: (*name).into(), name: (*change).into(), by: seat(&h) }), PATIENCE)),
        ["giveup", name, lane, why @ ..] if reason(why).is_some() => home().and_then(|h| {
            let ask = Asks::GiveUp { project: (*name).into(), lane: (*lane).into(), by: seat(&h), why: reason(why).unwrap_or_default(), is_lead: false };
            order(&h, name, &Paper::Hand(ask), PATIENCE)
        }),
        ["undo", name, said @ ..] => match plain_undo(said).as_ref().and_then(|(words, preview, rf)| Some((words.split_first()?, *preview, *rf))) {
            Some(((change, _), true, false)) => home().and_then(|h| preview(&h, &kept(&h, name)?.project, change)).map(|lines| Said { done: true, lines }),
            Some(((change, why), false, read_first)) if !why.is_empty() => home().and_then(|h| {
                let ask = Asks::undo(desk::Undo { project: (*name).into(), name: (*change).into(), by: seat(&h), why: why.join(" "), owner: false, asker: false }, read_first);
                order(&h, name, &Paper::Hand(ask), PATIENCE)
            }),
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        },
        ["read", name, tip] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Read { project: (*name).into(), tip: (*tip).into(), by: seat(&h), said: None, why: None }), PATIENCE)),
        ["read", name, tip, "--hand"] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Hand { project: (*name).into(), tip: (*tip).into(), by: seat(&h) }), PATIENCE)),
        ["judge", name, change, word @ ("right" | "wrong"), why @ ..] if reason(why).is_some() => home().and_then(|h| {
            let ask = Asks::Judge { project: (*name).into(), name: (*change).into(), by: seat(&h), right: *word == "right", why: reason(why).unwrap_or_default() };
            order(&h, name, &Paper::Hand(ask), PATIENCE)
        }),
        ["read", name, commit, "--area", area] => home().and_then(|h| {
            let ask = Asks::Reread { project: (*name).into(), area: (*area).into(), commit: (*commit).into(), by: seat(&h) };
            order(&h, name, &Paper::Hand(ask), PATIENCE)
        }),
        ["read", name, tip, why @ ..] if !why.iter().any(|word| word.starts_with("--")) => home().and_then(|h| {
            let why = why.join(" ");
            let why = why.chars().any(char::is_alphanumeric).then_some(why);
            order(&h, name, &Paper::Hand(Asks::Read { project: (*name).into(), tip: (*tip).into(), by: seat(&h), said: None, why }), PATIENCE)
        }),
        ["stop", name] => home().and_then(|h| stop(&h, name)),
        ["round", name] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Round { project: (*name).into(), by: seat(&h) }), PATIENCE)),
        ["--version"] => Ok(Said { done: true, lines: vec![format!("fleet-land {}", engine::built_from())] }),
        // A rehearsal: it moves nothing.
        ["merge", repo, tip] => fleetd_land::enter_merge::say(Path::new(repo), tip).map(|lines| Said { done: true, lines }),
        ["heads", name] => home().and_then(|h| next::page(&settings(&h), &heads::of(&h.join(desk::DIR), name))).map(|lines| Said { done: true, lines }),
        ["unread", name, rest @ ..] => home().and_then(|h| unread(&h, name, &seat(&h), rest, &|ask| order(&h, name, &Paper::Hand(ask), PATIENCE))),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match got {
        Ok(said) => {
            said.lines.iter().for_each(|l| println!("{l}"));
            i32::from(!said.done)
        }
        Err(Fault(why)) => {
            eprintln!("fleet-land: {why}");
            words::exit_code(&why)
        }
    }
}

fn home() -> Result<PathBuf, Fault> {
    fabhome::fleet_home_in(&|k| std::env::var(k).ok()).ok_or_else(|| Fault("no fleet home is known. Next: set FLEET_HOME".into()))
}

/// Hours, minutes and seconds of the day.
fn utc(ms: u64) -> String {
    let s = ms / 1000 % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

fn seat(home: &Path) -> String {
    seat_in(home, std::env::var("FLEET_CHAT_NAME").ok().as_deref())
}

fn seat_in(home: &Path, raw: Option<&str>) -> String {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else { return String::new() };
    let global = home.join("_global");
    fleetd_chat::current_seat_name(&global, &global.join("fleetd-front"), raw.to_owned())
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> Fault + '_ {
    move |e| Fault(format!("{}: {e}", path.display()))
}

pub(super) fn orders_of(home: &Path, name: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{name}.orders"))
}

/// A local folder as url: a private copy, from which nothing gets out.
fn private(project: &Project) -> bool {
    project.url.starts_with('/')
}

fn settings(home: &Path) -> Product {
    settings_in(home, &fabhome::beside(home))
}

fn settings_in(home: &Path, fab_home: &Path) -> Product {
    Product::fleet(&home.join("_global"), Some(fab_home), Catalog::shipped_fleet_arc())
}

/// Reads `land.next.projects` rows once through the stat-cached settings reader.
pub(crate) fn projects_words(home: &Path) -> Result<Vec<String>, Fault> {
    next::words_of(&settings(home), project::PROJECTS)
}

/// Extracts project names from already-read `land.next.projects` rows.
pub(crate) fn names_from(rows: &[String]) -> Vec<String> {
    rows.iter().filter_map(|row| Some(row.split_once('=')?.0.trim().to_string())).collect()
}

/// Whether an engine that starts now would take its settings; else its own words why not.
pub(crate) fn starts_with(home: &Path, name: &str, text: &[u8], projects: Result<&[String], &str>) -> Result<(), Fault> {
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    kept_from(home, &fabhome::beside(home), name, &path, Some(text), projects).map(drop)
}

/// The room of a project, by its name.
pub(crate) fn room_of(home: &Path, fab_home: &Path, name: &str) -> Result<String, String> {
    let root = with_facts(home, |facts| right::checkout(name, facts)).map_err(|e| format!("{name}: {e}"))?;
    super::lead::room_of(home, fab_home, &root)
}

pub(crate) fn kept(home: &Path, name: &str) -> Result<Kept, Fault> {
    kept_in(home, &fabhome::beside(home), name)
}

/// The duty knows both homes; only the standalone runner needs to infer its Fab home.
pub(super) fn kept_in(home: &Path, fab_home: &Path, name: &str) -> Result<Kept, Fault> {
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    let text = match std::fs::read(&path) { // fail-open-allow: only a file that is not there is passed over
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io(&path)(e)), // fail-open-allow: the error goes out with its path
    };
    let projects = next::words_of(&settings_in(home, fab_home), project::PROJECTS);
    let rows = projects.as_deref().map_err(|Fault(why)| why.as_str());
    kept_from(home, fab_home, name, &path, text.as_deref(), rows)
}

/// The settings that this text and this home give. None: the project has no file, and all comes from the home.
fn kept_from(home: &Path, fab_home: &Path, name: &str, path: &Path, text: Option<&[u8]>, projects: Result<&[String], &str>) -> Result<Kept, Fault> {
    let unread = |e: serde_json::Error| Fault(format!("{}: {e}", path.display()));
    let mut doc: serde_json::Value = text.map_or_else(|| Ok(serde_json::json!({})), serde_json::from_slice).map_err(unread)?;
    let made = doc.is_object() && doc.get("project").is_none();
    let mut one_test_ms = 0;
    if made {
        let rows = projects.map_err(|why| Fault(why.to_owned()))?;
        let (project, ms) = known_project(home, fab_home, name, rows)?;
        one_test_ms = ms;
        doc["project"] = serde_json::to_value(project).map_err(unread)?;
    }
    let mut under = numbers(one_test_ms);
    under["log"] = serde_json::json!(desk::log_of(home, name));
    // The job client of the release that runs for this home, else that of the release this program is of.
    let own = home.join("_global/artifacts/fleet/runtime/live/entry-points/fab");
    let fab = if own.exists() { Some(own) } else { crate::land::shared::release_fab() };
    under["fab"] = serde_json::json!(fab);
    // With no file the tests a change is taken for are those under tests/**; a file that leaves a number out gets the default.
    if text.is_none() {
        under["engine"]["out"]["tests_at"] = serde_json::json!(["tests/**"]);
    }
    put_under(&mut doc, under);
    let mut kept: Kept = serde_json::from_value(doc.clone()).map_err(unread)?;
    if let Some(all) = doc.as_object_mut() {
        all.remove("project");
    }
    kept.said = doc.to_string();
    if kept.project.name != name || kept.log != desk::log_of(home, name) {
        return Err(Fault(format!("{}: it must name project {name} and the log {}", path.display(), desk::log_of(home, name).display())));
    }
    if !made && !private(&kept.project) {
        let rows = projects.map_err(|why| Fault(why.to_owned()))?;
        if project::named(name, rows)? != kept.project {
            return Err(Fault(format!("{}: its project is not the row of {name} in {}. Next: make the two the same", path.display(), project::PROJECTS)));
        }
    }
    project::check_tests_parts(&kept.project.tests_parts)?;
    // Each of these ends a part for good while every beat goes on.
    let engine = &kept.engine;
    let runs_none = engine.behind.cores == 0 && kept.project.tests_behind == TestsBehind::Engine;
    for (zero, key, ends) in [(engine.out.out_an_hour == 0, "out.out_an_hour", "takes no red change out"), (engine.hunts_at_once == 0, "hunts_at_once", "hunts no red"), (runs_none, "behind.cores", "runs no test behind main")] {
        if zero {
            return Err(Fault(format!("{}: engine.{key} is 0, and with it the engine {ends}. Next: write 1 or more there", path.display())));
        }
    }
    Ok(kept)
}

/// A private copy under a home of its own, which has no projects and no teams: there is no right to ask. Under a home that
/// has them a local address is a project's like any other.
fn rehearsal(home: &Path, project: &Project) -> bool {
    private(project) && matches!(home.join("_global/registry.json").try_exists(), Ok(false))
}

/// The project's checkout behind this folder, when the team of now lets this seat put a change there.
fn judged(to: To, home: &Path, project: &Project, seat: &str, folder: &Path) -> Result<right::Entry, Fault> {
    // The project list refuses to name a project whose folder changed its time stamp while it was read.
    let mut left = 60;
    let entry = loop {
        let asked = with_facts(home, |facts| right::may(to, &right::Caller { name: seat, own: None, teams: true }, folder, facts));
        let unnamed = match &asked {
            Ok(entry) => entry.project.is_none(),
            Err(why) => why.contains("no registered project"),
        };
        if !unnamed || left == 0 {
            break asked.map_err(Fault)?;
        }
        left -= 1;
        eprintln!("the project list did not name {}; asked again in a second, {left} times more", folder.display());
        std::thread::sleep(Duration::from_secs(1));
    };
    if entry.project.as_deref() != Some(&project.name) {
        return Err(Fault(format!("{} belongs to the project {:?}, not {}", entry.lane.display(), entry.project, project.name)));
    }
    project::goes_where(project, &entry)?;
    Ok(entry)
}

/// What the right is judged by, as it is now.
pub(super) fn with_facts<T>(home: &Path, ask: impl FnOnce(&right::Facts) -> T) -> T {
    with_facts_in(home, &fabhome::beside(home), ask)
}

fn with_facts_in<T>(home: &Path, fab_home: &Path, ask: impl FnOnce(&right::Facts) -> T) -> T {
    let global = home.join("_global");
    let now = Wall.now_ms() as f64 / 1000.0;
    let handed = |seat: &str, project: &str, lane_top: &Path| {
        super::lanetask::handed_land_row(&global, None, seat, project, lane_top)
    };
    ask(&right::Facts { global: &global, fab_home, trunk: &super::shared::trunk_of, slug: &crate::commitguard::hostpath::github_slug, anon_probe: None, native: &|| next::native_family(&settings_in(home, fab_home)), handed_land: Some(&handed), now })
}

/// Asks the right first, then hands the change over.
fn enter(home: &Path, name: &str, dir: &Path) -> Result<Said, Fault> {
    let kept = kept(home, name)?;
    let dir = std::fs::canonicalize(dir).map_err(io(dir))?;
    let (entry, family) = if rehearsal(home, &kept.project) {
        let own = right::Entry { project: Some(name.into()), root: dir.clone(), lane: dir, remote: "origin".into(), branch: kept.project.trunk.clone(), url: kept.project.url.clone(), handed_row: None };
        (own, None)
    } else {
        if let Some(said) = next::off(&settings(home), name)? {
            return Err(Fault(said));
        }
        let seat = seat(home);
        let entry = judged(To::Land, home, &kept.project, &seat, &dir)?;
        (entry, with_facts(home, |facts| right::family_of(&seat, facts)))
    };
    let (branch, place, loose) = folder_head(&entry)?;
    for note in super::handed_in::ask(&home.join("_global"), &entry, &kept.project, &branch, &place, None, None)? {
        eprintln!("{note}");
    }
    if let Some(loose) = loose {
        eprintln!("{loose}");
    }
    let asked = Asked { from: entry.lane, branch, tip: place.commit, base: place.parent, author: seat(home), author_family: family.unwrap_or_else(|| "unknown".into()), message: None, because: None, request: None, read_first: false, reader: None };
    order(home, name, &Paper::Hand(Asks::Enter { project: name.into(), asked }), PATIENCE)
}

/// How long an order is waited for. It stays, and is answered, when nobody waits any more.
const PATIENCE: Duration = Duration::from_secs(3600);
const LOOK: Duration = Duration::from_millis(300);

/// A swap of the program leaves no process for some seconds. One that wrote so lately is being started again.
const STARTED_AGAIN: Duration = Duration::from_secs(120);

/// Whether the process of this log wrote a row, or what waits ([desk::NOW]), within [STARTED_AGAIN].
fn wrote_lately(log: &Path, orders: &Path) -> bool {
    [log.to_owned(), orders.join(desk::NOW)].iter().any(|file| {
        let age = std::fs::metadata(file).and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok()); // fail-open-allow: only the words of a wait
        age.is_some_and(|age| age < STARTED_AGAIN)
    })
}
/// How often the log is asked for changes whose author must hear of them, and how far back a new process begins.
const OUTS: Duration = Duration::from_secs(2);
const TOLD_MS: u64 = 600_000;
/// So long the log may be held when this process starts. Then another one stands.
const LOG_HELD_MS: u64 = 15_000;

fn unnamed(change: &str, project: &str) -> Fault {
    Fault(format!("{change} names no single change that landed by this system. Next: fleet land heads {project}"))
}

/// One front asks for many at once.
fn next_id() -> String {
    static NTH: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}-{}", Wall.now_ms(), std::process::id(), NTH.fetch_add(1, Ordering::Relaxed))
}

/// What the change of this order waits for now.
fn waits_on(home: &Path, name: &str, paper: &Paper) -> String {
    waits(home, name, paper).map_or(String::new(), |what| what + ". ")
}

/// Only a failed signed order can carry this diagnostic from proven. The expected variants
/// identify Asks, not an enum inside the order. Other answers can quote the same words.
fn unknown_word(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("not done: a signed order does not read: unknown variant ")?;
    let (quoted, _) = rest.split_once(", expected one of `enter`, ")?;
    let quote = quoted.chars().next()?;
    let word = quoted.strip_prefix(quote)?.strip_suffix(quote)?;
    (matches!(quote, '`' | '\'' | '"') && !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some(word)
}

/// A new order cannot be sent to an older engine. A plain read is a vote, not a claim.
fn older_engine(mut said: Said) -> Said {
    let (false, [line]) = (said.done, said.lines.as_mut_slice()) else { return said };
    if let Some(word) = unknown_word(line) {
        let advice = match word {
            "hand" => ". No claim was made. Coordinate with the author and wait for the engine upgrade to claim the cure.",
            _ => "",
        };
        *line = format!("the running engine is older than the word {word}; it comes with the engine's next program{advice}");
    }
    said
}

fn waits(home: &Path, name: &str, paper: &Paper) -> Option<String> {
    let ask = match paper {
        Paper::Signed { signed, .. } => serde_json::from_str::<Signed>(signed).ok()?.ask, // fail-open-allow: only the words of a wait
        Paper::Hand(ask) => ask.clone(),
    };
    let asked = ask.change()?;
    let id = with_lifecycle(&desk::log_of(home, name), false, |rows| {
        rows.iter().rev().find_map(|e| if let Event::Asked(c) = &e.event { (c.tip == asked.tip).then(|| c.id.clone()) } else { None })
    }).ok()?; // fail-open-allow: only the words of a wait
    let now = desk::waits_on(&desk::log_of(home, name));
    Some(match id.as_ref().and_then(|id| desk::waits_word(&now, &id.0, Wall.now_ms())) {
        Some(what) => what,
        None if id.is_some() => "it is being merged with main".into(),
        None => "the process has not begun with it".into(),
    })
}

fn order(home: &Path, name: &str, paper: &Paper, wait: Duration) -> Result<Said, Fault> {
    waited(home, name, paper, wait)?.ok_or_else(|| Fault(format!("{}{}The order stands. Next: ask the same again, it gets that answer", words::NOT_YET, waits_on(home, name, paper))))
}

/// None: the answer is not there yet, and the order stands.
fn waited(home: &Path, name: &str, paper: &Paper, wait: Duration) -> Result<Option<Said>, Fault> {
    waited_while(home, name, paper, wait, STARTED_AGAIN)
}

/// How often a wait looks whether a process still stands.
const STANDS_EVERY: Duration = Duration::from_secs(5);

/// [waited] that ends once no process has stood for "gone" at a stretch: an engine that died is not waited for.
fn waited_while(home: &Path, name: &str, paper: &Paper, wait: Duration, gone: Duration) -> Result<Option<Said>, Fault> {
    let dir = orders_of(home, name);
    std::fs::create_dir_all(&dir).map_err(io(&dir))?;
    let id = next_id();
    let (asked, said) = (dir.join(format!("{id}.order")), dir.join(format!("{id}.said")));
    let text = serde_json::to_vec(paper).map_err(|e| Fault(e.to_string()))?;
    shared::publish_state(&asked, &text).map_err(io(&asked))?;
    let log = desk::log_of(home, name);
    // Read before the lock is probed, for the probe makes a log that is not there.
    let started_again = wrote_lately(&log, &dir);
    let idle = match Rows::lock_free(&log) {
        false => String::new(),
        // What ended twice the same way is not "being started again".
        true if started_again && keeper::broken(home, name).is_none() => format!("the landing process of {name} is being started again: the order waits in {}, and nothing is to be done. ", asked.display()),
        true => match keeper::comes_back(home, name) {
            Some(said) => format!("the order waits in {}; {said}. ", asked.display()),
            None => format!("no process stands for {name}: the order waits in {}. ", asked.display()),
        },
    };
    let tell = || keeper::comes_back(home, name).unwrap_or_else(|| "Next: tell the seat that keeps the landing process".into());
    eprint!("{idle}");
    let from = Instant::now();
    let (mut free_since, mut looked) = ((!idle.is_empty()).then_some(from), from);
    while from.elapsed() < wait {
        if looked.elapsed() >= gone.min(STANDS_EVERY) {
            looked = Instant::now();
            free_since = Rows::lock_free(&log).then(|| free_since.unwrap_or(looked));
            if free_since.is_some_and(|since| since.elapsed() >= gone) {
                let (s, at) = (gone.as_secs(), asked.display());
                return Err(Fault(format!("{}no process has stood for {name} for {s} s: the order waits in {at}. {}", words::NOT_YET, tell())));
            }
        }
        if let Ok(text) = std::fs::read(&said) { // fail-open-allow: not there yet; the wait has an end that says so
            let answer: Heard = serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", said.display())))?;
            let _ = std::fs::remove_file(&said); // fail-open-allow: an answer that stays is told in the room as well
            // The same question of before, which nobody waited out, has the same answer. A younger one may have its own waiter.
            for twin in std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| answer.to.is_some() && p.extension().is_some_and(|x| x == "said") && lies(p)) {
                let same = std::fs::read(&twin).ok().and_then(|t| serde_json::from_slice::<Heard>(&t).ok()).is_some_and(|h| h.to == answer.to); // fail-open-allow: one that does not read is none of these
                if same {
                    let _ = std::fs::remove_file(&twin); // fail-open-allow: told in the room as well
                }
            }
            if answer.said.waits() {
                return Err(Fault(format!("{}{}", words::NOT_YET, answer.said.lines.join("\n"))));
            }
            return Ok(Some(older_engine(answer.said)));
        }
        std::thread::sleep(LOOK);
    }
    let next = if started_again || keeper::keeps(home, name) { String::new() } else { tell() };
    if idle.is_empty() { Ok(None) } else { Err(Fault(format!("{}{idle}{next}", words::NOT_YET))) }
}

/// The part of the settings that says how a project's landed changes are read. The count needs nothing else of them.
#[derive(Deserialize)]
struct Reads {
    unread: Option<unread::Settings>,
}

fn reads(home: &Path, name: &str) -> Result<(PathBuf, Option<unread::Settings>), Fault> {
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    let text = match std::fs::read(&path) { // fail-open-allow: only a file that is not there is passed over
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((path, None)),
        read => read.map_err(io(&path))?, // fail-open-allow: the error goes out with its path
    };
    let Reads { mut unread } = serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", path.display())))?;
    if let Some(s) = unread.as_mut() {
        records_in_front(s, home);
    }
    Ok((path, unread))
}

fn records_in_front(s: &mut unread::Settings, home: &Path) {
    let dir = home.join("_global").join("fleetd-front/seats");
    let seats: Vec<String> = std::fs::read_dir(&dir).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().into_string().ok().and_then(|n| n.strip_suffix(".json").map(str::to_owned)))
        .collect();
    let mut front: Vec<(String, String)> = with_facts(home, |facts| seats.iter().filter_map(|seat| {
        let family = right::family_of(seat, facts)?;
        let said = s.family(seat);
        (if family == "claude" { said != Some("claude") } else { said.is_none() }).then(|| (seat.clone(), family))
    }).collect());
    front.sort_by_key(|(seat, _)| std::cmp::Reverse(seat.len()));
    s.families.splice(0..0, front);
}

/// Opens the book, which keeps a count when the last is a beat old, and says when to look again. A project whose settings
/// say nothing of reading has no book.
fn count_unread(home: &Path, name: &str) -> Result<u64, Fault> {
    let now = Wall.now_ms();
    let Some(s) = reads(home, name)?.1 else { return Ok(now + unread_book::BEAT_MS) };
    let book = Book::open(&s, &desk::log_of(home, name), name, now)?;
    // With commits of main still to look at no count was kept: look again at once.
    Ok(book.counted_at().map_or(now, |at| now.max(at + unread_book::BEAT_MS)))
}

/// How many of the first rank nobody of another family has read: the count `fleet land unread` lists, by the same reading of the record and the log (`unread_book::kept_with_whole`, which asks no git and keeps nothing).
pub(super) fn first_rank_unread(home: &Path, name: &str) -> Result<Option<(usize, String)>, Fault> {
    let Some(s) = reads(home, name)?.1 else { return Ok(None) };
    let (log, now) = (desk::log_of(home, name), Wall.now_ms());
    let (count, counted_whole_ms) = unread_book::kept_with_whole(&s, &log, now)?;
    let whole = counted_whole_ms
        .map_or("main was never read whole, so it can be too low".to_owned(), |at| format!("main read whole {} min ago", now.saturating_sub(at) / 60_000));
    Ok(Some((count.unread.iter().filter(|c| c.rank == 0).count(), whole)))
}

/// The same words for a seat whose key the front proved.
pub(super) fn unread_signed(home: &Path, name: &str, by: &str, words: &[&str], seal: &Seal, wait: Duration) -> Result<(bool, Vec<String>), Fault> {
    let send = |ask| hand_over(home, name, ask, seal, wait).map(|(done, lines)| Said { done, lines });
    unread(home, name, by, words, &send).map(|said| (said.done, said.lines))
}

/// The list and the line read; the other words are orders, for the log has one writer.
fn unread(home: &Path, name: &str, by: &str, words: &[&str], send: &dyn Fn(Asks) -> Result<Said, Fault>) -> Result<Said, Fault> {
    let (path, s) = reads(home, name)?;
    let s = s.ok_or_else(|| Fault(format!("{}: missing field `unread`", path.display())))?;
    let now = Wall.now_ms();
    let book = Book::open(&s, &desk::log_of(home, name), name, now)?;
    if book.missing > 0 {
        eprintln!("{} commits of main are not looked at yet, so this is too low. Next: ask again", book.missing);
    }
    let count = book.count();
    let (by, project) = (by.to_owned(), name.to_owned());
    let family = || s.family(&by).map(str::to_owned).ok_or_else(|| Fault(format!("the family of {by:?} is not known. Next: name it in unread.families in {}", path.display())));
    let whole = |c: &unread::Change| {
        let commits: Vec<&str> = c.commits.iter().map(|o| &o.as_str()[..12]).collect();
        let kinds: Vec<&str> = c.dangers.iter().map(String::as_str).collect();
        format!("{} by {} {}: {} ({} lines{}{}) commits {}", &c.id.as_str()[..12], c.seat, utc_day(c.came_ms), c.subject, c.lines, if kinds.is_empty() { "" } else { ", touches " }, kinds.join("/"), commits.join(" "))
    };
    let answer = |c: unread::Change, fix: Option<Oid>, why: String| {
        let own = family()?;
        if s.family(&c.seat) == Some(&own) {
            return Err(Fault(format!("{by} and {} are both {own}: another family reads this change", c.seat)));
        }
        send(Asks::ReadAfter { project: project.clone(), change: c.id, commits: c.commits, by: by.clone(), family: own, fix, why })
    };
    match words {
        [] => {
            // What is owed: the first rank to zero, and the day's sample of the rest, each with who read it.
            // The rest of the unread is no debt and is not listed.
            let sample = unread::sample(count, &s, &project, now);
            let held: std::collections::HashMap<&str, &(String, u64)> =
                count.unread.iter().filter_map(|c| c.held.as_ref().map(|h| (c.id.as_str(), h))).collect();
            let in_hand = |id: &str| held.get(id).map_or(String::new(), |(who, until)| format!(" [{who} has it until {}]", utc_day(*until)));
            let drawn = |l: &unread::Landing| {
                let commits: Vec<&str> = l.commits.iter().map(|o| &o.as_str()[..12]).collect();
                let kinds: Vec<&str> = l.dangers.iter().map(String::as_str).collect();
                let seen = if l.read_by.is_empty() { "unread".to_owned() } else { format!("read by {}", l.read_by.join(", ")) };
                let found = l.found_ms.map_or(String::new(), |at| format!("; found {}", utc_day(at)));
                format!(
                    "{} by {} {}: {}{} commits {}; {seen}{}{}",
                    &l.id.as_str()[..12],
                    l.seat,
                    utc_day(l.came_ms),
                    l.subject,
                    if kinds.is_empty() { String::new() } else { format!(" (touches {})", kinds.join("/")) },
                    commits.join(" "),
                    in_hand(l.id.as_str()),
                    found
                )
            };
            let mut lines = vec![unread::line(count, &s, &project, now)];
            // Read with something found, and no cure committed yet: read, so asked of nobody again, and not clean.
            let found = book.found();
            if !found.is_empty() {
                let one = |n: usize, (c, by, why): &(unread::Change, String, String)| format!("  {}: {} by {}: {}", n + 1, &c.id.as_str()[..12], by, why.replace('\n', " "));
                lines.push(format!("found, cure under way: {}", found.len()));
                lines.extend(found.iter().enumerate().map(|(n, f)| one(n, f)));
                lines.push("fleet land unread fix CHANGE COMMIT WHY... ends one".into());
            }
            lines.extend(count.unread.iter().filter(|c| c.rank == 0).map(|c| whole(c) + &c.held.as_ref().map_or(String::new(), |(who, until)| format!(" [{who} has it until {}]", utc_day(*until)))));
            if s.sample_a_day > 0 {
                lines.push(format!("sample of today ({}):", sample.today.len()));
                lines.extend(sample.today.iter().map(|l| drawn(l)));
                lines.push(format!("sample of yesterday ({}):", sample.yesterday.len()));
                lines.extend(sample.yesterday.iter().map(|l| drawn(l)));
                lines.push(format!("sample, last 7 days: read {}, found {}", sample.week_read, sample.week_found));
            }
            let doubles = book.finding_doubles(now);
            lines.push(format!("findings, last 7 days: {} posted, {} double findings, {} double cures", doubles.findings, doubles.double_findings, doubles.double_cures));
            Ok(Said { done: true, lines })
        }
        ["--line"] => Ok(Said { done: true, lines: vec![unread::line(count, &s, &project, now)] }),
        ["next"] => {
            let offers = unread::offers(count, &s, &by)?;
            let mut said = send(Asks::Next { project: project.clone(), offers, by: by.clone(), family: family()?, hold_ms: s.hold_ms })?;
            if let Some(c) = said.lines.first().and_then(|id| count.unread.iter().find(|c| c.id.as_str() == id)) {
                let ids: Vec<&str> = c.commits.iter().map(Oid::as_str).collect();
                said.lines = vec![
                    whole(c),
                    format!("read: git -C {} show --remerge-diff {}", s.repo.display(), ids.join(" ")),
                    format!("then: fleet land unread clean {0}, or commit the cure, land it, and: fleet land unread fix {0} COMMIT WHY", &c.id.as_str()[..12]),
                    format!("it is yours for {} min", s.hold_ms / 60_000),
                ];
                if let Some(note) = unread_empty_not_a_switch_note(&s.repo, &ids) {
                    said.lines.push(note);
                }
                said.lines.extend(words::READ_HOW.trim_start().lines().map(String::from));
            }
            Ok(said)
        }
        ["clean", change] => {
            answer(book.named(change)?, None, String::new())
        }
        ["clean", change, why @ ..] if reason(why).is_some() => {
            let why = reason(why).unwrap_or_default();
            let file = fleetd_land::unread::names_file(&why);
            let named = book.named(change)?;
            let mut said = answer(named.clone(), None, String::new())?;
            if said.done {
                let words = why.chars().any(char::is_alphanumeric).then_some(why);
                let tip = named.id.as_str().to_owned();
                match send(Asks::Read { project: project.clone(), tip, by: by.clone(), said: None, why: words }) {
                    Ok(read) => said.lines.extend(read.lines),
                    Err(Fault(why)) => said.lines.push(why),
                }
            }
            if said.done && !file {
                said.lines.push(fleetd_land::words::READ_BARE.into());
            }
            Ok(said)
        }
        // Something was found and its cure is not a commit yet: the same ReadAfter row, with the why and no fix. It stands
        // under "found, cure under way" until `fix CHANGE COMMIT WHY` ends it, and never as clean.
        ["found", change, why @ ..] if reason(why).is_some() => {
            answer(book.named(change)?, None, reason(why).unwrap_or_default())
        }
        ["found", ..] => {
            Err(Fault("found owes a WHY that names the lane or seat that cures it. Next: fleet land unread found CHANGE WHY...".into()))
        }
        ["fix", change, commit, why @ ..] if reason(why).is_some() => {
            let named = book.found_named(change)?;
            answer(named, Some(book.commit(commit)?), reason(why).unwrap_or_default())
        }
        _ => Err(Fault(UNREAD.into())),
    }
}

pub(super) const UNREAD: &str = "usage: fleet land unread [--line | --in SHA | next | clean CHANGE | found CHANGE WHY... | fix CHANGE COMMIT WHY...] [--repo DIR]\nWhat is on main owed a reading: the first rank to zero, and a sample of the day's other landings. --in SHA lists flagged changes up to SHA that nobody of another family has read yet (exit 0 if none, exit 1 if any). next gives you one and keeps it for you a while; clean says nothing was found, found CHANGE WHY... says something was found and names the lane or seat that cures it, and fix CHANGE COMMIT WHY... ends it with the cure's commit. A finding is a commit of your own.";

/// Month, day, hour and minute.
fn utc_day(ms: u64) -> String {
    fleetd_infra::time::epoch_ts((ms / 1000) as i64).get(5..16).unwrap_or_default().replace('T', " ") + "Z"
}

fn stop(home: &Path, name: &str) -> Result<Said, Fault> {
    let mut lines = vec![format!("asked: {}", ask_stop(home, name)?.display())];
    if keeper::keeps(home, name) {
        lines.push(format!("fleetd keeps the engine of {name} and starts it again in a moment. For tests before main again: fleet projects add CHECKOUT --name {name} --tests before --apply"));
    }
    Ok(Said { done: true, lines })
}

/// The process that stood last as the engine of this project.
pub(super) fn stood_by(home: &Path, name: &str) -> Option<u32> {
    std::fs::read_to_string(orders_of(home, name).join(STOOD)).ok()?.trim().parse().ok() // fail-open-allow: not known, and then it is asked nothing
}

/// Asks the engine that stands to end.
pub(super) fn ask_stop(home: &Path, name: &str) -> Result<PathBuf, Fault> {
    let file = orders_of(home, name).join(STOP);
    std::fs::write(&file, seat(home)).map_err(io(&file))?;
    Ok(file)
}

pub(super) const STOP: &str = "stop";
/// The question for an area that is open, beside the orders.
const AREA_ASK: &str = "area-ask.json";
const AREA_LOOK_MS: u64 = 60_000;
/// How long the reader of an area has before the next one is asked.
const AREA_ANSWER_MS: u64 = 2 * 3_600_000;

/// A test reaches what its own part is built from. For any other it is unknown.
struct ByPart;
impl Reach for ByPart {
    fn reaches(&self, test: &TestId, touched: &Touched) -> Option<bool> {
        let [part, ..]: [String; 3] = test.clone().into();
        touched.parts.iter().any(|p| p.rsplit('/').next() == Some(&part)).then_some(true)
    }
}

fn merger(store: &Path, remote: Option<String>, kept: &Kept) -> Merger {
    let trunk = kept.project.trunk.clone();
    Merger::new(Repo { store: store.join(".git"), remote, trunk, joins: kept.project.joins.clone(), name: "landing".into(), email: "landing@localhost".into(), swaps: kept.door.swaps, guard: kept.project.guard.clone() })
}

/// How long the project's command may take to say what is live.
const LIVE_WALL: Duration = Duration::from_secs(20);

/// What a take-out's word says of the change that left: whether a commit that the project's command prints (one a line, where
/// it deploys more than one thing) has it, and not the take-out. No answer is said as such and stops nothing. Without a
/// command nothing is said.
fn live_says(argv: &[String], store: &Path, landed: &Oid, out: &Oid) -> String {
    let Some((program, args)) = argv.split_first() else { return String::new() };
    let unknown = || " Not known whether it is live.".to_owned();
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).current_dir(store);
    let (code, said, _) = super::git::bounded(cmd, "live_at", LIVE_WALL, None);
    let lives: Result<Vec<Oid>, _> = String::from_utf8_lossy(&said).split_whitespace().map(|s| Oid::try_from(s.to_owned())).collect();
    let Some(lives) = lives.ok().filter(|l| code == 0 && !l.is_empty()) else { return unknown() };
    let has = |live: &Oid, commit: &Oid| super::git::ancestor_with(commit.as_str(), live.as_str(), |args| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(store).args(args).env_remove("GIT_DIR");
        (super::git::bounded(cmd, "git", LIVE_WALL, None).0, ())
    });
    let mut answered = true;
    for live in &lives {
        match (has(live, landed), has(live, out)) {
            (Ok(true), Ok(false)) => return format!(" It is live already (production runs {}): taking it out of main does not take it off production.", &live.as_str()[..12]),
            (Ok(_), Ok(_)) => {}
            _ => answered = false,
        }
    }
    if answered { String::new() } else { unknown() }
}

/// A line of the standing process, with its time.
fn say(what: &str) {
    println!("{} {what}", utc(Wall.now_ms()));
}

fn run(home: &Path, name: &str) -> Result<(), Fault> {
    let mut kept = kept(home, name)?;
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    let row: serde_json::Value = std::fs::read(&path).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default(); // fail-open-allow: kept() has just read it; this only tells
    if row.pointer("/door/red_flows").is_some() {
        say(&format!("{}: door.red_flows is read no more and changes nothing. Next: take it out", path.display()));
    }
    if let Some(guard) = kept.project.guard.as_mut().filter(|g| g.is_relative()) {
        *guard = with_facts(home, |facts| right::checkout(name, facts)).map_err(Fault)?.join(&*guard);
    }
    let orders = orders_of(home, name);
    std::fs::create_dir_all(&orders).map_err(io(&orders))?;
    // One that fleetd started ends with it, however that ended: the next fleetd starts its own release's.
    let keeper = std::env::var(keeper::KEEPER).ok().and_then(|pid| pid.parse::<u32>().ok());
    let stop_file = orders.join(STOP);
    let desk = Desk::new(home);
    let over = Arc::new(AtomicBool::new(false));
    let wake = (Mutex::new(false), Condvar::new());
    let pause = |for_dur: Duration| {
        let g = wake.0.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = wake.1.wait_timeout_while(g, for_dur, |stopped| !*stopped);
    };
    let door: Arc<OnceLock<Opened>> = Arc::default();
    let follows = Arc::new(Follows { home: home.to_owned(), name: name.to_owned(), now: Mutex::new((Arc::new(kept.clone()), String::new())) });
    let parts = {
        let (door, kept, over, follows) = (Arc::clone(&door), kept.clone(), Arc::clone(&over), Arc::clone(&follows));
        move |project: &Project, store: &Path, log: Arc<Rows>| -> Result<Arc<dyn Enter>, Fault> {
            let jobs = follows.jobs(store, &over);
            let now = Arc::clone(&jobs.project);
            let jobs: Arc<dyn Run> = Arc::new(jobs);
            let run = match kept.rooms.clone() {
                None => jobs,
                Some(mut rooms) => {
                    rooms.start.iter_mut().for_each(|word| *word = word.replace("{store}", &store.display().to_string()));
                    let git = merger(store, Some(project.url.clone()), &kept);
                    let door = Arc::clone(&door);
                    let stands = Box::new(move || door.get().is_some_and(|(door, _)| door.waiting() > 0));
                    Arc::new(Far::open(rooms, now, Arc::new(git), far::Others { run: jobs, time: Arc::new(Wall), over: Arc::clone(&over), log: Arc::clone(&log), tell: Box::new(say), stands })?)
                }
            };
            let others = Others { run: Arc::clone(&run), beside: follows.beside(store, &over), choose: Arc::new(FromLog::new(Rules::default(), log.clone())), log, time: Arc::new(Wall) };
            let made = Arc::new(Door::open(project.clone(), store, kept.door.clone(), others)?.with_keeper(super::kept_main::asked(follows.home.clone(), fabhome::beside(&follows.home), follows.name.clone())).with_forge(super::github::of(project)?)?);
            let _ = door.set((Arc::clone(&made), run)); // fail-open-allow: one process has one project, so this is the first
            Ok(made)
        }
    };
    // Whoever gives an order looks for a moment whether a process stands, and holds the log for that long.
    let (since, mut told) = (Wall.now_ms(), false);
    let (log, store, way_in) = loop {
        match desk.hold(&kept.project, &parts) {
            Err(Fault(why)) if why.contains(HELD) && Wall.now_ms() < since + LOG_HELD_MS => {
                if !std::mem::replace(&mut told, true) {
                    println!("{} waits: {why}", utc(since));
                }
                std::thread::sleep(LOOK);
            }
            Err(Fault(why)) if why.contains(HELD) => {
                let who = fleetd_infra::fs::flock_holder(&kept.log).map_or("process unknown".into(), |pid| format!("process {pid}"));
                return Err(Fault(format!("another engine stands for {name}, {who}, so this one ends and has changed nothing. Next: stop that one first: fleet-land stop {name}")));
            }
            held => break held?,
        }
    };
    let stood = orders.join(STOOD);
    std::fs::write(&stood, std::process::id().to_string()).map_err(io(&stood))?;
    // Only now: a stop that was asked while another engine stands is for that one.
    let _ = std::fs::remove_file(&stop_file); // fail-open-allow: mostly there is none
    let (door, types) = door.get().ok_or_else(|| Fault("the door did not open".into()))?;
    let git = merger(&store, None, &kept);
    let shop = follows.boxes(&store, &over);

    let ends = || over.load(Ordering::SeqCst);
    let follow = || door.follow();
    let log: &Rows = &log;
    let engine = Engine {
        conf: engine::Conf { own_tests: kept.project.tests_behind == TestsBehind::Own, scans: !kept.project.secrets.is_empty(), ..kept.engine.clone() },
        enter: &*way_in,
        follow: &follow,
        shop: &shop,
        types: &**types,
        types_wall_ms: kept.door.check_ms,
        lints: !kept.project.lints.is_empty(),
        trees: &git,
        reach: &ByPart,
        log,
        time: &Wall,
        over: &ends,
        say: &say,
    };
    let (tell, hear) = channel();
    say(&format!("stands for {name}: {} {}, built from {}", kept.project.url, kept.project.trunk, engine::built_from()));
    say(&read_first_line(&kept.project));
    runs_with(&kept.said).iter().for_each(|line| say(line));
    if let Some(off) = next::off(&settings(home), name)? {
        say(&format!("!!!! fleet land enter does not come here: {off}"));
    }
    say(&Names::read(&log.after(0, usize::MAX)?).say()[0]);
    let jobs = follows.jobs(&store, &over);
    let words = |proof: &Proof| types.words(proof).or_else(|| jobs.words(proof));
    let tries = |tip: &Oid, from: &Path| -> Result<String, Fault> {
        desk::bring(&store, from, tip)?;
        let not = |why: String| Ok(format!("tried, and nothing is known of {tip}: {why}"));
        let ask = match door.to_try(tip) {
            Ok(ask) => ask,
            Err(why) => return not(why),
        };
        let by_part = follows.now().project.types.iter().any(|word| word.contains("{part}"));
        types.spare(&ask).map_or_else(|| not("this project has no warm rooms".into()), |proof| Ok(words::say_tried(tip, &proof, by_part)))
    };
    let rooms = kept.rooms.as_ref().map(|r| r.dir.as_path());
    let clerk = Clerk { home, fab: &kept.fab, project: &kept.project, desk: &desk, parts: &parts, words: &words, log, store: &store, rooms, orders: &orders, tell, say: &say, follow: &follow, hands: Mutex::default(), seen: Mutex::default(), reds: Mutex::new(RedSaid::open(&orders)), trees: &git, out: &kept.engine.out, tries: &tries, given_up: Mutex::default(), waiting_back: Mutex::default() };
    let left = clerk.left_over()?;
    let pool = OrderPool::new(MAX_ORDER_WORKERS, |work| clerk.run_work(work));
    // The process before this one wrote what a job that is taken over had told it.
    let mut known: HashMap<(String, Check), usize> = HashMap::new();
    for e in log.after(0, usize::MAX).unwrap_or_default() { // fail-open-allow: this log is in memory and always reads
        match &e.event {
            Event::Answered(p) => *known.entry((p.job.clone(), p.check.clone())).or_default() += 1,
            Event::PassedBatch(b) => {
                for item in &b.tests {
                    *known.entry((b.job.clone(), Check::Test(item.test.clone()))).or_default() += 1;
                }
            }
            _ => {}
        }
    }
    shop.logged(known);
    // The object store this engine rolls up: its own project's, and no other's.
    let own = store.join(".git");
    std::thread::scope(|s| {
        let (over, clerk, pool, wake, pause) = (&over, &clerk, &pool, &wake, &pause);
        for (path, ask) in left {
            pool.submit(s, Work::Finish(path, ask));
        }
        s.spawn(|| {
            shop.left(&|heard| {
                say(&format!("{} answers of tests that the process before this one asked", heard.len()));
                if let Err(Fault(why)) = log.append_all(Wall.now_ms(), heard.into_iter().map(Event::Answered).collect()) {
                    say(&why);
                }
            });
        });
        s.spawn(|| {
            let (mut told, mut last) = (0, None);
            while !ends() {
                pause(LOOK);
                let now: desk::Now = door.waits_on().into_iter().map(|(c, what)| (c.0, what)).collect();
                if last.as_ref() != Some(&now) {
                    let to = orders.join(desk::NOW);
                    let wrote = serde_json::to_vec(&now).map_err(std::io::Error::other).and_then(|t| shared::publish_state(&to, &t));
                    last = wrote.is_ok().then_some(now);
                }
                if Wall.now_ms().saturating_sub(told) > STALL_MS {
                    let stalls = door.stalls(STALL_MS);
                    if !stalls.is_empty() {
                        told = Wall.now_ms();
                        say(&format!("!!!! NOTHING GOES IN: {}", stalls.join("; ")));
                    }
                }
            }
        });
        s.spawn(|| {
            // What the process before this one wrote last may have been told to nobody. The room takes a word once.
            let since = Wall.now_ms().saturating_sub(TOLD_MS);
            let mut from = log.after(0, usize::MAX).map_or(0, |rows| rows.iter().rev().find(|e| e.at_ms < since).map_or(0, |e| e.seq));
            if let Err(Fault(why)) = clerk.wait_again(from, Wall.now_ms()) {
                say(&why);
            }
            while !ends() {
                match clerk.tell_outs(from) {
                    Ok(last) => from = last,
                    Err(Fault(why)) => say(&why),
                }
                pause(OUTS);
            }
        });
        s.spawn(|| {
            // One look for all that wait, by the engine's own clock for what is asked again. The take-outs wait for the same look.
            let mut told = HashSet::new();
            while !ends() {
                pause(OUTS);
                let blind = door.blind_since();
                clerk.tell_outs_that_wait(&blind, &mut told);
                if blind.is_empty() || !door.sees_again(kept.engine.again_ms) {
                    continue;
                }
                match clerk.those_that_wait() {
                    Ok(taken) => {
                        door.let_go();
                        for (path, ask) in taken {
                            pool.submit(s, Work::Finish(path, ask));
                        }
                    }
                    Err(Fault(why)) => say(&why),
                }
            }
        });
        if let Some(every_h) = kept.area_every_h {
            s.spawn(move || clerk.ask_for_readings(every_h.saturating_mul(3_600_000), over, pause));
        }
        s.spawn(|| {
            // The first words of a red, to the authors of its suspects, once for each red and each line. Its own thread:
            // reading a job's words can take a while, and what went out is never held up by it.
            let mut next_look = 0;
            while !ends() {
                if let Err(Fault(why)) = clerk.tell_red_lines() {
                    say(&why);
                }
                if Wall.now_ms() >= next_look {
                    next_look = Wall.now_ms() + SILENT_EVERY_MS;
                    if let Err(Fault(why)) = clerk.ask_silent(Wall.now_ms()) {
                        say(&why);
                    }
                }
                pause(OUTS);
            }
        });
        s.spawn(|| {
            // What is unread is counted by whoever opens the book (unread_book.rs), so the engine opens it each beat. Its
            // own thread: reading and git hold up nothing else.
            let (mut next, mut said) = (0, String::new());
            while !ends() {
                if Wall.now_ms() >= next {
                    next = match count_unread(home, name) {
                        Ok(next) => {
                            said.clear();
                            next
                        }
                        Err(Fault(why)) => {
                            if said != why {
                                say(&format!("what is unread is not counted: {why}"));
                                said = why;
                            }
                            Wall.now_ms() + unread_book::BEAT_MS
                        }
                    };
                }
                pause(OUTS);
            }
        });
        s.spawn(move || {
            while !stop_file.exists() {
                // The orders are found by name, and so is the log of whoever took this one's place: they are that one's now.
                if let Err(Fault(why)) = log.stands() {
                    say(&format!("!!!! {why}. This engine ends"));
                    break;
                }
                if keeper.is_some_and(|pid| pid != std::os::unix::process::parent_id()) {
                    say("the fleetd that kept this engine is gone. It ends, and the next fleetd starts its own");
                    break;
                }
                clerk.holds_over();
                for (path, ask) in clerk.new_orders() {
                    pool.submit(s, Work::Serve(path, ask));
                }
                std::thread::sleep(LOOK);
            }
            pool.close();
            // Only the word calls jobs off; one that ends because its log was taken leaves them to that one.
            if stop_file.exists() {
                next::stop_word();
            }
            over.store(true, Ordering::SeqCst);
            *wake.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
            wake.1.notify_all();
            say("stops: nothing new is asked, and what is asked is called off");
        });
        // Once an hour, nice, a thread of its own rolls up the object store of THIS project when its packs or loose
        // objects grew past their bound (fleetd-land rollup.rs); it holds no lock the door needs. Another project's
        // store is another engine's to roll, and this one standing for `name` has no say over it.
        fleetd_land::rollup::forever(s, &own, &ends, pause, &say);
        engine.run(&hear);
    });
    if let Some(jobs) = next::called_off_by_stop() {
        say(&format!("stopped: {} of its jobs called off{}{}", jobs.len(), if jobs.is_empty() { "" } else { ": " }, jobs.join(", ")));
    }
    log.stands()
}

/// What must be read first here, in plain words: the danger paths a change is flagged or held for, and what the judge adds.
fn read_first_line(project: &Project) -> String {
    let rules: Vec<String> = project.dangers.iter().filter(|(_, at)| !at.is_empty()).map(|(d, at)| format!("{} ({} {})", d.name(), at.len(), if at.len() == 1 { "path" } else { "paths" })).collect();
    let judge = if project.judge.is_empty() { String::new() } else { " (its judge can flag more)".into() };
    if rules.is_empty() && judge.is_empty() {
        return "!!!! has NO danger rules: every change enters unread".into();
    }
    let under = if rules.is_empty() { String::new() } else { format!(" under {}", rules.join(", ")) };
    match project.dangers_mode {
        fleetd_land::kinds::DangersMode::Flag => format!("changes{under} land flagged unread: another family's reader is asked first, and the owner can veto{judge}; changes to the landing door itself always wait for a read"),
        fleetd_land::kinds::DangersMode::ReadFirst => format!("changes{under} wait for another family to read them first{judge}"),
    }
}

/// The settings the engine starts with, one line a part, so a newcomer reads which numbers are whose without a wall of JSON.
/// What does not parse says itself whole.
fn runs_with(said: &str) -> Vec<String> {
    /// A value as a person reads it: a string without its quotes, anything else as its JSON.
    fn flat(v: &serde_json::Value) -> String {
        match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    }
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(said) else { return vec![format!("runs with: {said}")] };
    let Some(parts) = doc.as_object() else { return vec![format!("runs with: {said}")] };
    let mut lines = Vec::new();
    for (part, value) in parts {
        let Some(inner) = value.as_object() else {
            lines.push(format!("runs with: {part} {}", flat(value)));
            continue;
        };
        let mut own = String::new();
        let mut sub = Vec::new();
        for (key, v) in inner {
            if v.is_object() {
                sub.push(format!("runs with: {part}.{key} {}", flat(v)));
            } else {
                own += &format!(" {key}={}", flat(v));
            }
        }
        if !own.is_empty() {
            lines.push(format!("runs with: {part}{own}"));
        }
        lines.extend(sub);
    }
    lines
}

/// Maximum concurrent order worker threads kept warm by [`OrderPool`] (fuse, not a brake: 10k/hr holds hundreds of concurrent enters).
const MAX_ORDER_WORKERS: usize = 1024;

/// Bounded, lazily grown pool of reusable OS worker threads scoped to a [`std::thread::Scope`].
/// Reuses warm threads across orders instead of spawning a fresh OS thread (and glibc malloc arena) per order.
struct OrderPool<T, F> {
    state: Mutex<PoolState<T>>,
    wake: Condvar,
    #[cfg(test)]
    idle_cvar: Condvar,
    max_workers: usize,
    run: F,
}

struct PoolState<T> {
    queue: VecDeque<T>,
    idle: usize,
    workers: usize,
    closed: bool,
}

struct WorkerGuard<'a, T, F>(&'a OrderPool<T, F>);

impl<T, F> Drop for WorkerGuard<'_, T, F> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.workers = state.workers.saturating_sub(1);
    }
}

impl<T: Send, F: Fn(T) + Sync> OrderPool<T, F> {
    fn new(max_workers: usize, run: F) -> Self {
        Self {
            state: Mutex::new(PoolState { queue: VecDeque::new(), idle: 0, workers: 0, closed: false }),
            wake: Condvar::new(),
            #[cfg(test)]
            idle_cvar: Condvar::new(),
            max_workers: max_workers.max(1),
            run,
        }
    }

    fn submit<'scope, 'env>(&'env self, scope: &'scope std::thread::Scope<'scope, 'env>, job: T)
    where
        T: 'env,
        F: 'env,
    {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        state.queue.push_back(job);
        let spawn = state.queue.len() > state.idle && state.workers < self.max_workers;
        if spawn {
            state.workers += 1;
        }
        drop(state);
        if spawn {
            scope.spawn(move || self.worker());
        }
        self.wake.notify_one();
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        drop(state);
        self.wake.notify_all();
    }

    fn worker(&self) {
        let _guard = WorkerGuard(self);
        loop {
            let job = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                while state.queue.is_empty() && !state.closed {
                    state.idle += 1;
                    #[cfg(test)]
                    self.idle_cvar.notify_all();
                    state = self.wake.wait(state).unwrap_or_else(PoisonError::into_inner);
                    state.idle -= 1;
                }
                match state.queue.pop_front() {
                    Some(job) => job,
                    None => return,
                }
            };
            (self.run)(job);
        }
    }
}

enum Work {
    Finish(PathBuf, Result<Came, Fault>),
    Serve(PathBuf, Result<Came, Fault>),
}

/// What the process serves. Its own is no file's word, so nobody can write one.
#[derive(Debug, Clone)]
enum Came {
    /// With the name in it proved by the front, or not.
    Order(Asks, bool),
    /// A signed order, proved by the front, that is too old to serve, and why. Its author is told.
    Expired(Asks, String),
    /// A change that was handed in and judged before, and has no answer.
    Again(Asked),
}
/// An order that is served, by its file, and what it asks.
type Taken = (PathBuf, Result<Came, Fault>);
/// The way in, and what runs its checks.
type Opened = (Arc<Door<'static>>, Arc<dyn Run>);

/// What the first words of a red are owed: its own line, told once to the authors of its suspects. By test and the commit
/// it first ran red on.
#[derive(Default)]
struct RedSaid {
    /// The reds of the log folded so far.
    reader: heads::Reds,
    /// The last row it read.
    read_to: u64,
    /// The first failed answer of each test on each commit: the job whose words a red says.
    proofs: HashMap<(TestId, Oid), Proof>,
    /// Each change main has had but an undo, for the suspects of a red: who it names and what it touched.
    landeds: HashMap<ChangeId, Landed>,
    /// Every landing in the order it landed, with its row's time: a landing after a red's first-red head may have moved it on.
    moved: Vec<(u64, u64, Landed)>,
    /// The seq of each commit's landing, so the landings after a red's first-red head are known.
    landed_at: HashMap<Oid, u64>,
    /// The lines already told: two reds of one cause are one row.
    told: HashSet<String>,
    /// The reds this process has settled: told, wordless, or with nobody to tell.
    done: HashSet<(TestId, Oid)>,
    /// By the head a red first ran red on: the suspects a told line has named there.
    named: HashMap<Oid, BTreeSet<ChangeId>>,
    /// The lines of the reds that wait for the round's end, so that their jobs' words are read once.
    held: HashMap<(TestId, Oid), heads::RedWords>,
    /// How often a red whose job words could not be read was asked again.
    tries: HashMap<(TestId, Oid), u8>,
    /// Where the told lines and the settled reds are kept, so a start again tells nothing twice.
    ledger: PathBuf,
    /// The marks changed since the ledger was last written.
    dirty: bool,
}

/// The marks a start again must not lose: the lines told and the reds settled, kept beside the orders.
#[derive(Serialize, Deserialize)]
struct RedLedger {
    told: HashSet<String>,
    done: HashSet<(TestId, Oid)>,
    #[serde(default)]
    named: HashMap<Oid, BTreeSet<ChangeId>>,
}

impl RedSaid {
    /// The marks the process before this one left beside the orders; none yet is a first start, and one that cannot be
    /// read is passed over: the room takes a key once, so a mark lost tells once more there and nowhere else.
    fn open(orders: &Path) -> Self {
        let ledger = orders.join("red-lines.json");
        let read = std::fs::read(&ledger).ok().and_then(|t| serde_json::from_slice::<RedLedger>(&t).ok()); // fail-open-allow: a mark lost tells once more, and the room takes its key once
        let mut state = Self { ledger, ..Self::default() };
        if let Some(RedLedger { told, done, named }) = read {
            state.told = told;
            state.done = done;
            state.named = named;
        }
        state
    }

    /// The marks on disk when they changed, written whole beside the orders.
    fn flush(&mut self) -> Result<(), Fault> {
        if self.dirty {
            let text = serde_json::to_vec(&RedLedger { told: self.told.clone(), done: self.done.clone(), named: self.named.clone() }).map_err(|e| Fault(e.to_string()))?;
            shared::publish_state(&self.ledger, &text).map_err(io(&self.ledger))?;
            self.dirty = false;
        }
        Ok(())
    }
}

/// Whether this change touched the test's crate: a part ends in the test's part, or a path has it as a folder.
fn touches_crate(l: &Landed, test: &TestId) -> bool {
    let part = test.part();
    l.touched.parts.iter().any(|p| p.rsplit('/').next() == Some(part)) || l.touched.paths.iter().any(|p| p.split('/').any(|at| at == part))
}

/// At most this many suspects a red's line names.
const RED_NAMED: usize = 6;

/// How the suspects a red's line names were picked: its words named them, they touched its crate, or they are all it has.
#[derive(Clone, Copy)]
enum Picked {
    Words,
    Crate,
    /// Its words name no file and none touched its crate: the names `fleet land heads` gives it are all it has.
    Suspects,
}

/// The first landing after the red's first-red head that touched the file its line names or the test's own file, with
/// the file and when it landed: main has moved on, and the red's answer comes with the next round.
fn moved_on(state: &RedSaid, red: &heads::OpenRed, line: &str) -> Option<(Landed, String, u64)> {
    let after = *state.landed_at.get(&red.first_red)?;
    state
        .moved
        .iter()
        .filter(|(seq, ..)| *seq > after)
        .find_map(|(_, at_ms, l)| heads::moved_file(line, &red.test, l).map(|file| (l.clone(), file, *at_ms)))
}

/// Whether a suspect of the red has been taken out since it first ran red, and no head with that take-out has failed it:
/// the cause is gone, and nobody is called for it.
fn taken_out(state: &RedSaid, red: &heads::OpenRed) -> bool {
    let Some(&after) = state.landed_at.get(&red.first_red) else { return false };
    let out = state.moved.iter().find(|(seq, _, l)| *seq > after && l.undoes.as_ref().is_some_and(|c| red.suspects.contains(c)));
    out.is_some_and(|&(out, ..)| !state.proofs.keys().any(|(t, at)| *t == red.test && state.landed_at.get(at).is_some_and(|&seq| seq >= out)))
}

/// Serves an order of the process before this one until it is answered, at most `times`. Whether the order has its answer.
/// `serve` takes the order and whether a fault in it is to be asked again instead of answered.
fn serve_again(path: &Path, ask: &Result<Came, Fault>, times: u32, serve: &dyn Fn(Result<Came, Fault>, bool) -> bool, rest: &dyn Fn() -> bool) -> bool {
    // An order that does not read or is too old has its answer at once; no later try would change it.
    let settled = !matches!(ask, Ok(Came::Order(..) | Came::Again(_)));
    for at in 0..times {
        let last = at + 1 == times;
        let waits = path.with_extension("taken").exists();
        // Before the last try a fault is no answer: the order stays taken, and its author hears only of the last.
        if serve(ask.clone(), !last && !settled) || settled || (waits && last) {
            return true;
        }
        if !rest() {
            return true;
        }
    }
    false
}

/// The one end of an order's work: a panic is a fault like any other, and every fault names the next step.
fn ended(work: impl FnOnce() -> Result<Said, Fault>) -> Result<Said, Fault> {
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|panic| {
        let why = panic.downcast_ref::<String>().map(String::as_str).or_else(|| panic.downcast_ref::<&str>().copied()).unwrap_or("no words");
        Err(Fault(format!("the engine broke off: {why}")))
    });
    done.map_err(|Fault(why)| Fault(if why.contains("Next: ") || why.contains("Next, ") { why } else { format!("{why}. Next: ask the same again") }))
}

/// So many changes of one author in a row that nobody answered are told: one or two are a reader who is busy.
const UNREAD_IN_A_ROW: usize = 3;

/// How long `tell_outs` waits for the engine's one try to put an innocent change back before falling back to a notice.
const WAIT_BACK_MS: u64 = 15 * 60 * 1000;

struct WaitingBack {
    change: ChangeId,
    out: Oid,
    guilty: String,
    /// Later landing of the same lane as `guilty`: stays out if `guilty` goes out with its lane, else put back like `stood_on`.
    same_lane: Option<Because>,
    seq: u64,
    at_ms: u64,
    /// Since when it is waited for: that it went out, or that another one of the same fall was done. They go in one behind the other.
    since_ms: u64,
}

/// Whether `change` (taken out by `out` at `out_seq`) has already been put back or re-landed in `rows`, itself. A landing
/// of some other change says nothing about it, whoever wrote it and whatever files it touched: same author and same files
/// is no proof the work came back.
fn out_settled(rows: &[Entry], out_seq: u64, change: &ChangeId, out: &Oid) -> bool {
    rows.iter().filter(|r| r.seq > out_seq).any(|r| match &r.event {
        Event::Beat { did, .. } => words::reentered(did).is_some_and(|re| re.change == *change && re.out == *out),
        Event::Landed(l) => l.undoes.is_none() && l.change == *change,
        _ => false,
    })
}

/// Whether `change` stayed out with `guilty` after `out_seq`: `guilty` went out without an intervening
/// `lane_alone` beat and without `change` coming back (`Landed` or `reentered`) first.
fn lane_stayed_out(rows: &[Entry], out_seq: u64, change: &ChangeId, out: &Oid, guilty: &str) -> bool {
    let mut alone = false;
    for r in rows.iter().filter(|r| r.seq > out_seq) {
        match &r.event {
            Event::Beat { did, .. } if words::lane_alone(did) == Some(guilty) => alone = true,
            Event::Beat { did, .. } if words::reentered(did).is_some_and(|re| re.change == *change && re.out == *out) => return false,
            Event::Landed(l) if l.undoes.is_none() && l.change == *change => return false,
            Event::TakenOut { change: c, .. } if c.0 == guilty => return !alone,
            _ => {}
        }
    }
    false
}

struct Clerk<'a> {
    home: &'a Path,
    /// The job client the project's settings name: an engine's program stands in no release folder.
    fab: &'a Path,
    project: &'a Project,
    desk: &'a Desk,
    parts: &'a desk::Parts,
    /// What the job of a red check printed.
    words: &'a (dyn Fn(&Proof) -> Option<String> + Sync),
    log: &'a Rows,
    store: &'a Path,
    rooms: Option<&'a Path>,
    orders: &'a Path,
    tell: Sender<Order>,
    say: &'a (dyn Fn(&str) + Sync),
    follow: &'a (dyn Fn() -> Result<(), Fault> + Sync),
    hands: Mutex<Hands>,
    given_up: Mutex<HashMap<Oid, u64>>,
    /// The signed orders this process has read, by id.
    seen: Mutex<HashSet<String>>,
    /// The first words of each red, told once to the authors of its suspects.
    reds: Mutex<RedSaid>,
    /// The trees that say what lines a landed change touched, for the suspects a red's line names.
    trees: &'a dyn Trees,
    /// The row's limits on what goes out by itself, and its command that says what is live.
    out: &'a take_out::Settings,
    /// Whether a commit of a folder builds on main as it is now, in a line for whoever asked.
    tries: &'a (dyn Fn(&Oid, &Path) -> Result<String, Fault> + Sync),
    /// Innocent take-outs whose "went out" notice waits for the engine's one try to put them back.
    waiting_back: Mutex<Vec<WaitingBack>>,
}

impl Clerk<'_> {
    fn hands(&self) -> std::sync::MutexGuard<'_, Hands> {
        self.hands.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn holds_over(&self) {
        if let Err(Fault(why)) = self.hands().over(self.log, Wall.now_ms()) {
            (self.say)(&format!("who reads what: {why}"));
        }
    }

    /// What the process before this one took and did not answer. An order whose change has its answer in the log gets that
    /// one; a change nobody waits for any more goes in again the same way.
    fn left_over(&self) -> Result<Vec<Taken>, Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let mut open = desk::open(&rows);
        let mut left = Vec::new();
        for path in self.files("taken")? {
            let ask = self.read(&path);
            if let Some(asked) = if let Ok(Came::Order(order, _)) = &ask { order.change() } else { None } {
                open.retain(|c| c.tip != asked.tip || desk::branch_of(&c.id) != asked.branch);
                // One that went out since is not on main: whoever hands it in again wants it back.
                let went = |change: &ChangeId| rows.iter().rev().find_map(|e| match &e.event {
                    Event::TakenOut { change: c, .. } => (c == change).then_some(true),
                    Event::Landed(l) => (l.change == *change).then_some(false),
                    _ => None,
                });
                if let Some((change, entered)) = desk::answered(&rows, asked).filter(|(c, _)| went(&c.id) != Some(true)) {
                    if let Entered::Landed(l) = &entered {
                        self.landed(&change, &l.place.commit);
                    }
                    let also = self.desk.batch_reds(&change, &entered);
                    let (done, mut lines) = words::say(self.project, &change, &entered, desk::took_ms(&rows, &change, Wall.now_ms()), self.words, &also);
                    lines.extend(self.guest(&change, &entered)?);
                    lines.extend(self.desk.beside(&change, done)?);
                    if let Entered::Landed(l) = &entered {
                        lines.extend(self.landed_warnings(&change, l));
                        if l.change == change.id && l.undoes.is_none() {
                            lines.extend(private_names(self.home, self.store, l, &|| with_facts(self.home, |facts| right::checkout(&self.project.name, facts))));
                        }
                    }
                    self.answer(&path, Said { done, lines }, whose(&ask));
                    continue;
                }
                if desk::replaced(&rows, asked) {
                    self.answer(&path, Said { done: false, lines: vec![words::say_replaced(asked)] }, whose(&ask));
                    continue;
                }
                (self.say)(&format!("goes on: {} ({}) of {}", asked.branch, asked.tip, asked.author));
            }
            left.push((path, ask));
        }
        // One that was read a moment before the process ended. An older one has been left by its author since.
        let since = Wall.now_ms().saturating_sub(PATIENCE.as_millis() as u64);
        open.extend(desk::read_since(&rows).into_iter().filter(|(read, _)| *read >= since).map(|(_, c)| c));
        left.extend(open.into_iter().map(|c| self.again(c)));
        Ok(left)
    }

    /// The changes that wait only for the push check to read who can see the remote, to go in again.
    fn those_that_wait(&self) -> Result<Vec<Taken>, Fault> {
        Ok(desk::blind(&self.log.after(0, usize::MAX)?).into_iter().map(|c| self.again(c)).collect())
    }

    /// Whoever leads the land hears once of each take-out that waits: main keeps the mistake meanwhile.
    fn tell_outs_that_wait(&self, blind: &BTreeMap<ChangeId, u64>, told: &mut HashSet<ChangeId>) {
        for (id, _) in blind.iter().filter(|(id, _)| id.0.starts_with(TAKES_OUT)) {
            if told.insert(id.clone()) {
                let line = format!("!!!! MAIN KEEPS A MISTAKE: {} {}the push check cannot read who can see the remote. It goes out by itself as soon as that reads again. Next: look at `gh auth status` on the computer of the landing process", id.0, words::BLIND);
                self.tell_lead(format!("out-waits-{}", &crypto::sha256_hex(id.0.as_bytes())[..12]), &line);
            }
        }
    }

    /// A change that goes in again without an order.
    fn again(&self, c: Change) -> Taken {
        (self.say)(&format!("again: {} ({}) of {}", c.id.0, c.tip, c.author));
        let asked = Asked::again(c, self.store.to_owned());
        (self.orders.join(format!("again-{}", asked.tip)), Ok(Came::Again(asked)))
    }

    /// What an author hears whose family no record names, of who reads his change.
    fn guest(&self, change: &Change, entered: &Entered) -> Result<Option<String>, Fault> {
        self.desk.guest(self.project, change, entered, &|| with_facts(self.home, |facts| super::alone::may_read(self.project, facts)), Wall.now_ms())
    }

    /// The one reader of a change that waits to be read first, asked and told. What its author is told of it, or None:
    /// it does not wait, or no record names the author's family, and then [Self::guest] names who may.
    fn read_first(&self, change: &Change, entered: &Entered) -> Result<Option<String>, Fault> {
        if !matches!(entered, Entered::Refused(Refusal::ReadFirst(_))) || fleetd_land::readers::is_unknown(&change.author_family) {
            return Ok(None);
        }
        // An explicit re-entry always tries again, even inside the silent sweep's backoff.
        self.ask_reader(change, Wall.now_ms()).map(Some)
    }

    fn ask_reader(&self, change: &Change, now_ms: u64) -> Result<String, Fault> {
        let global = self.home.join("_global");
        let seat_role: &(dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync) = &|seat| alone::seat_record(&global, seat);
        let fab = Product::fab(&fabhome::beside(self.home), Some(&global), Catalog::shipped_fab());
        let pairs = next::words_of(&fab, "land.read.pairs").unwrap_or_default();
        let mut seats = with_facts(self.home, |facts| alone::may_read(self.project, facts))?;
        // fail-open-allow: commits that do not read name no second author, and the author's own family is out anyway
        let said = super::git::run(&desk::store_of(self.home, &self.project.name), &["log", "--no-merges", "--format=%(trailers:key=Fleet-Seat,valueonly,separator=%x0A)",
            change.tip.as_str(), "--not", change.base.as_str()], PREVIEW_LOOK, &[("GIT_CONFIG_GLOBAL", "/dev/null")]);
        with_facts(self.home, |facts| drop_part_authors(&mut seats, if said.ok() { &said.out } else { "" }, |w| right::family_of(w, facts)));
        let trait_rows = role_trait_rows(self.home);
        let claims = self.log.only(|e| matches!(e, Event::Reading { .. } | Event::ReadingOver { .. } | Event::Read { .. }
            | Event::ReadAfter { .. } | Event::Reread { .. } | Event::Asked(_) | Event::Landed(_))
            || matches!(e, Event::Beat { did, .. } if words::no(did).is_some())
            || e.answers().is_some());
        let pick = Picker::new(self.home, &trait_rows, seat_role).with_silent(&claims);
        let lead = self.lead();
        // Not [Log::after], which copies every row of a log of hundreds of megabytes.
        let rows = self.log.only(|e| matches!(e, Event::Reading { change: at, .. } if *at == change.tip) || matches!(e, Event::Beat { did, .. } if words::put_back(did).is_some()));
        let store_path = desk::store_of(self.home, &self.project.name);
        let ask = ask_first_read(&rows, self.log, change, &seats, &pairs, &pick, lead.as_deref(), now_ms,
            self.fab, &store_path, self.home)?;
        if let Some((seat, row)) = ask.tell {
            let tip = &change.tip.as_str()[..12];
            match seat {
                Some(seat) => {
                    let name = format!("read-first-{tip}-{seat}");
                    self.tell_seat(seat, name, &row);
                }
                None => {
                    // Claim the notice before sending it. Neither the pick nor delivery holds this lock.
                    let mut given_up = self.given_up.lock().unwrap_or_else(PoisonError::into_inner);
                    let next = now_ms.saturating_add(GIVEN_UP_MS);
                    let due = given_up.get(&change.tip).copied().unwrap_or_default().max(next);
                    let first = given_up.insert(change.tip.clone(), due).is_none();
                    drop(given_up);
                    if first { self.tell_lead(format!("read-first-none-{tip}"), &row); }
                }
            }
        }
        Ok(ask.said)
    }

    fn ask_silent(&self, now_ms: u64) -> Result<(), Fault> {
        // A refusal recorded while we read the log must not be cleared by an older sweep.
        let before = self.given_up.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let trait_rows = role_trait_rows(self.home);
        let seat_role: &(dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync) = &|seat| alone::seat_record(&self.home.join("_global"), seat);
        let pick = Picker::new(self.home, &trait_rows, seat_role);
        let asks = silent_asks(self.log, now_ms, &pick);
        let due = {
            let mut given_up = self.given_up.lock().unwrap_or_else(PoisonError::into_inner);
            silent_due(&mut given_up, &before, &asks, now_ms)
        };
        for change in due {
            self.ask_reader(change, now_ms)?;
        }
        Ok(())
    }

    /// The change of this commit, if it was refused only for want of a reader and has been read since.
    fn read_since(&self, tip: &str) -> Result<Option<Change>, Fault> {
        self.desk.read_since(&self.project.name, tip)
    }

    fn run_work(&self, work: Work) {
        match work {
            Work::Finish(path, ask) => self.finish(&path, ask),
            Work::Serve(path, ask) => {
                self.serve(&path, ask, false);
            }
        }
    }

    fn read(&self, path: &Path) -> Result<Came, Fault> {
        let text = std::fs::read(path).map_err(io(path))?; // fail-open-allow: the error goes out with its path
        match serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", path.display())))? {
            Paper::Signed { signed, sig } => came(proven(self.home, &signed, &sig)?, Wall.now_ms(), &self.seen),
            Paper::Hand(ask) => Ok(Came::Order(ask, false)),
        }
    }

    fn files(&self, kind: &str) -> Result<Vec<PathBuf>, Fault> {
        let listed = std::fs::read_dir(self.orders).map_err(io(self.orders))?;
        let mut found: Vec<PathBuf> = listed.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == kind)).collect();
        found.sort();
        Ok(found)
    }

    /// Every order is taken once: its file gets the name of one that is served. One this process never answered is asked by
    /// its author again, and the desk answers it from the log.
    fn new_orders(&self) -> Vec<Taken> {
        let found = self.files("order").unwrap_or_else(|Fault(why)| {
            (self.say)(&format!("no order can be read: {why}"));
            Vec::new()
        });
        found
            .into_iter()
            .filter_map(|path| {
                let taken = path.with_extension("taken");
                std::fs::rename(&path, &taken).ok()?; // fail-open-allow: not taken is asked again in the next look
                let ask = self.read(&taken);
                Some((path, ask))
            })
            .collect()
    }

    /// Serves an order of the process before this one. Nobody may wait for it any more, so where a fault keeps its change from
    /// its answer it is asked again, and not left to a person.
    fn finish(&self, path: &Path, ask: Result<Came, Fault>) {
        let rest = || {
            let until = Wall.now_ms() + AGAIN_MS;
            while Wall.now_ms() < until {
                if self.orders.join(STOP).exists() {
                    return false;
                }
                std::thread::sleep(LOOK);
            }
            true
        };
        if !serve_again(path, &ask, AGAIN_TIMES, &|ask, retry| self.serve(path, ask, retry), &rest) {
            (self.say)(&format!("!!!! {} still has no answer: enter it again", path.display()));
        }
    }

    /// Whether it has its answer; a refusal is one, a fault is none.
    /// With `retry` a fault is no answer: the order stays taken and the caller asks again.
    fn serve(&self, path: &Path, ask: Result<Came, Fault>, retry: bool) -> bool {
        let since = Wall.now_ms();
        let tip = match &ask {
            Ok(Came::Order(Asks::Read { tip, .. }, _)) => Some(tip.clone()),
            Ok(Came::Order(order, _)) => order.change().map(|asked| asked.tip.to_string()),
            _ => None,
        };
        let to = whose(&ask);
        let change = match &ask {
            Ok(Came::Order(order, _)) => order.change().cloned(),
            Ok(Came::Again(asked)) => Some(asked.clone()),
            _ => None,
        };
        let again = matches!(ask, Ok(Came::Again(_)));
        let done = ended(|| ask.and_then(|ask| match ask {
            Came::Expired(_, why) => Err(Fault(why)),
            Came::Again(asked) => self.enter(asked, true),
            Came::Order(Asks::Enter { asked, .. }, _) if asked.request.is_some() => Err(Fault("a request is asked for by fleet land enter --request alone".into())),
            Came::Order(Asks::Enter { project, mut asked }, proved) if project == self.project.name => {
                if !rehearsal(self.home, self.project) {
                    judged(To::Land, self.home, self.project, &asked.author, &asked.from)?;
                }
                asked.author.push_str(mark(proved));
                self.enter(asked, false)
            }
            // Who may ask for it, and whose it is, the front found out before it signed.
            Came::Order(Asks::Request { project, asked, asker }, true) if project == self.project.name => {
                self.may(if asker { To::Asks } else { To::Land }, asked.by())?;
                if asker && asked.because.is_some() {
                    return Err(Fault(next::ASKS_NO_BECAUSE.into()));
                }
                self.enter(Asked { from: self.project.url.clone().into(), ..asked }, false)
            }
            Came::Order(Asks::Request { .. }, false) => Err(Fault("a request is asked for by fleet land enter --request alone".into())),
            Came::Order(Asks::Read { project, tip, mut by, said, why }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let family = |name: &str| with_facts(self.home, |facts| right::family_of(seat_of(name), facts));
                let had_words = why.is_some();
                let (mut lines, on_main) = self.desk.read(self.project, &tip, &by, &family, &Wall, (said, why))?;
                if !on_main {
                    if let Some(change) = self.read_since(&tip)? {
                        match self.desk.standing_no(self.project, &change, self.parts)? {
                            Some(no) => {
                                lines.push(format!("read booked; the no of {} on {} still stands: a seat of a third family lifts it", no.by, &no.tip.as_str()[..12]));
                                if !had_words {
                                    lines.push(format!("it carried no words, so it does not lift that no. Next: fleet land read {} WHY the no was wrong", tip));
                                }
                            }
                            None => lines.push("it was refused only for want of this, and goes in by itself now".into()),
                        }
                    }
                }
                Ok(Said { done: true, lines })
            }
            Came::Order(Asks::No { project, tip, mut by, why, hand }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let family = |name: &str| with_facts(self.home, |facts| right::family_of(seat_of(name), facts));
                let (lines, done) = self.desk.no(self.project, &tip, &by, &why, hand.as_deref(), &family, &Wall)?;
                Ok(Said { done, lines })
            }
            Came::Order(Asks::Hand { project, tip, mut by }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let (lines, done) = self.desk.hand(self.project, &tip, &by, &Wall)?;
                Ok(Said { done, lines })
            }
            Came::Order(Asks::Reread { project, area, commit, mut by }, proved) if project == self.project.name => {
                if proved {
                    self.may(To::Land, &by)?;
                }
                by.push_str(mark(proved));
                let (area, commit) = area_at(&self.log.after(0, usize::MAX)?, &area, &commit)?;
                let line = format!("{by} has read {area} whole at {commit}");
                self.log.append(since, Event::Reread { area, commit, by })?;
                Ok(Said { done: true, lines: vec![line] })
            }
            Came::Order(Asks::Undo(u), proved) if u.project == self.project.name => {
                self.undo(u, proved, false)
            }
            Came::Order(Asks::UndoReadFirst(u), proved) if u.project == self.project.name => {
                self.undo(u, proved, true)
            }
            Came::Order(Asks::Withdraw { project, name, by }, proved) if project == self.project.name => {
                self.may(To::Land, &by)?;
                Ok(Said { done: true, lines: vec![desk::withdraw(self.log, &name, &(by + mark(proved)), since)?] })
            }
            Came::Order(Asks::GiveUp { project, lane, by, why, is_lead }, proved) if project == self.project.name => {
                let lead_proved = is_lead && proved;
                if !lead_proved {
                    self.may(To::Land, &by)?;
                }
                Ok(Said { done: true, lines: vec![self.desk.giveup(self.project, &lane, &(by + mark(proved)), lead_proved, &why, &Wall)?] })
            }
            // Whoever may take a change out by its name may say whether the engine found the right one.
            Came::Order(Asks::Judge { project, name, by, right, why }, proved) if project == self.project.name => {
                self.may(To::Land, &by)?;
                let line = names::judge(self.log, &name, &(by + mark(proved)), right, &why, since)?;
                Ok(Said { done: true, lines: vec![line] })
            }
            Came::Order(Asks::Next { project, offers, mut by, family, hold_ms }, proved) if project == self.project.name => {
                let family = self.reader(&by, family, proved)?;
                by.push_str(mark(proved));
                let got = self.hands().take(self.log, &offers, &by, &family, since.saturating_add(hold_ms), since)?;
                Ok(Said { done: got.is_some(), lines: vec![got.map_or("nothing is left to read for you now".into(), |c| c.as_str().to_owned())] })
            }
            Came::Order(Asks::ReadAfter { project, change, commits, mut by, family, fix, why }, proved) if project == self.project.name => {
                let family = self.reader(&by, family, proved)?;
                by.push_str(mark(proved));
                let line = format!(
                    "{by} ({family}) has read {}: {}",
                    change,
                    match fix.as_ref() {
                        Some(f) => format!("fixed by {f}: {why}"),
                        // A why with no cure committed yet is a finding, not a clean read.
                        None if !why.trim().is_empty() => format!("found, cure under way: {why}"),
                        None => "clean".into(),
                    }
                );
                self.log.append(since, Event::ReadAfter { change, commits, by, family, fix, why })?;
                Ok(Said { done: true, lines: vec![line] })
            }
            Came::Order(Asks::Try { project, tip, from, by }, true) if project == self.project.name => {
                self.may(To::Land, &by)?;
                Ok(Said { done: true, lines: vec![(self.tries)(&tip, &from)?] })
            }
            Came::Order(Asks::Round { project, by }, proved) if project == self.project.name => {
                if proved {
                    self.may(To::Land, &by)?;
                }
                self.round_now()
            }
            _ => Err(Fault(format!("this process stands for {}", self.project.name))),
        }));
        let answered = done.is_ok();
        // What the stop cut short is no answer: the order stays taken, and the next process gives its author one.
        if !answered && self.orders.join(STOP).exists() {
            return false;
        }
        // It waits, and goes in again when the push check reads again ([Self::those_that_wait]). Its author hears that once.
        if let (Err(Fault(why)), Some(asked)) = (&done, &change) {
            if why.starts_with(words::BLIND) {
                self.answer(path, Said { done: false, lines: vec![words::say_waits(asked, why)] }, to.filter(|_| !again));
                return true;
            }
        }
        if let (Err(Fault(why)), true) = (&done, retry) {
            (self.say)(&format!("!!!! a change is not done yet, and is asked again: {why}"));
            return false;
        }
        let said = done.unwrap_or_else(|Fault(why)| {
            (self.say)(&format!("!!!! a change is not done: {why}"));
            Said { done: false, lines: vec![format!("not done: {why}")] }
        });
        // A change that went in again by itself is asked once more after a fault, so that is no word for its author.
        self.answer(path, said, to.filter(|_| answered || !again));
        // Nobody has to ask again for a change that lacked only a reader, whether its reader or its refusal came last.
        match tip.map_or(Ok(None), |tip| self.read_since(&tip)) {
            Ok(None) => {}
            Ok(Some(change)) => {
                let (path, ask) = self.again(change);
                self.finish(&path, ask);
            }
            Err(Fault(why)) => (self.say)(&why),
        }
        answered
    }

    fn answer(&self, path: &Path, said: Said, to: Option<Whose>) {
        said.lines.iter().for_each(|l| (self.say)(l));
        // A change that went in again by itself has no order.
        if to.is_none() && !path.with_extension("taken").exists() {
            return;
        }
        let there = path.with_extension("said");
        let wrote = serde_json::to_vec(&Heard { said, to }).map_err(std::io::Error::other).and_then(|t| shared::publish_state(&there, &t));
        if let Err(e) = wrote {
            (self.say)(&format!("{}: {e}", there.display()));
        }
        let _ = std::fs::remove_file(path.with_extension("taken")); // fail-open-allow: a taken order that stays is served by nobody
    }

    /// The newest jobs up to that row which answered this test: what each run was, grouped by verdict, naming only its job and box.
    fn jobs(&self, test: &TestId, upto: u64, failed: &str, passed: &str) -> Result<String, Fault> {
        Ok(format_jobs(&self.log.after(0, usize::MAX)?, test, upto, failed, passed))
    }

    /// A line for one seat, by the name its file has once. A name in it wakes nobody but the seat it is for.
    fn tell_seat(&self, seat: String, name: String, line: &str) {
        let lines = vec![line.replace('@', "(at)")];
        self.answer(&self.orders.join(&name), Said { done: false, lines }, Some(Whose { seat, about: name }));
    }

    /// A line for whoever leads the land of this project, by the name its file has once.
    fn tell_lead(&self, name: String, line: &str) {
        let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
        self.tell_seat(seat, name, line);
    }

    /// A line for a change's author when that author is an active seat of the fleet, else whoever leads the land.
    fn tell_author_or_lead(&self, author: &str, name: String, line: &str) {
        match active(self.home, author) {
            Some(seat) => self.tell_seat(seat.to_owned(), name, line),
            None => self.tell_lead(name, line),
        }
    }

    /// Takes up what the process before this one held on its way back, by the rows up to `upto`, which [Self::tell_outs] reads
    /// no more: its author hears of it, or it is on main. The room takes a word once.
    fn wait_again(&self, upto: u64, now_ms: u64) -> Result<(), Fault> {
        const DAY_MS: u64 = 86_400_000;
        let rows = self.log.after(0, usize::MAX)?;
        let seen = &rows[..rows.partition_point(|r| r.seq <= upto)];
        let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
        for e in seen.iter().filter(|e| now_ms.saturating_sub(e.at_ms) < DAY_MS) {
            let Event::TakenOut { change, commit, because, .. } = &e.event else { continue };
            if let Some(guilty) = engine::stood_on(because) {
                // What is already back is not waited for, as the row this process reads for itself does not wait for it.
                if !out_settled(seen, e.seq, change, commit) {
                    waiting.push(WaitingBack { change: change.clone(), out: commit.clone(), guilty: guilty.to_owned(), same_lane: None, seq: e.seq, at_ms: e.at_ms, since_ms: e.at_ms });
                }
            } else if let Some(guilty) = engine::went_with_its_lane(because) {
                if !out_settled(seen, e.seq, change, commit) && !lane_stayed_out(seen, e.seq, change, commit, guilty) {
                    let alone = seen.iter().any(|r| r.seq > e.seq && matches!(&r.event, Event::Beat { did, .. } if words::lane_alone(did) == Some(guilty)));
                    waiting.push(WaitingBack { change: change.clone(), out: commit.clone(), guilty: guilty.to_owned(), same_lane: (!alone).then(|| because.clone()), seq: e.seq, at_ms: e.at_ms, since_ms: e.at_ms });
                }
            }
        }
        Ok(())
    }

    fn tell_taken_out(&self, change: &ChangeId, commit: &Oid, because: &Because, seq: u64, at_ms: u64) -> Result<(), Fault> {
        let named = |commit: &Oid, whose: &str, at_ms: u64| format!("{commit}-{at_ms}-{}", &crypto::sha256_hex(whose.as_bytes())[..12]);
        let (why, by) = match because {
            Because::Test(test) => {
                let runs = self.jobs(test, seq, "red with it", "green without it")?;
                let why = if runs.is_empty() { format!("the test {test} is red with it") } else { format!("the test {test} is {runs}") };
                (why, "")
            }
            Because::Word { by, why } => (format!("{by}: {why}"), seat_of(by)),
        };
        let or = if is_own_out(because) { " If it was the wrong one, enter it again as it is: that brings it back once" } else { "" };
        let rows = self.log.after(0, usize::MAX)?;
        let landed = rows.iter().rev().filter(|r| r.seq < seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| l.place.commit.clone()) } else { None });
        let live = landed.map_or_else(String::new, |landed| live_says(&self.out.live_at, self.store, &landed, commit));
        let author = rows.iter().rev().filter(|r| r.seq <= seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned()) } else { None });
        let Some(seat) = author.filter(|a| !a.is_empty() && a != by) else { return Ok(()) };
        let rf_note = if desk::undo_held_read_first(&rows, commit) { " Another family must read the new tip first (fleet land read SHA)." } else { "" };
        let name = named(commit, &change.0, at_ms);
        let line = format!("{} went out of {} by {commit}: {why}.{live} {}{or}{rf_note}", change.0, self.project.trunk, words::say_cure_next(desk::branch_of(change)));
        self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
        Ok(())
    }

    /// Tells the lead of an author whose reader hears nothing: his [UNREAD_IN_A_ROW]th change in a row went to main unanswered at
    /// the end of its wait ([Project::reader_wait_ms]). An answered one ends the row, landed or refused; one that something else
    /// let go is passed over. By the log alone, in one pass for all `new` rows, so a start again finds the same row and the same
    /// name, which the room takes once.
    fn tell_unread_in_a_row(&self, new: &[Entry]) {
        let wait = |author: &str| self.project.reader_wait_ms.get(seat_of(author).trim());
        let (Some(first), Some(last)) = (new.iter().find(|e| matches!(&e.event, Event::Landed(l) if wait(&l.author).is_some())), new.last()) else { return };
        let rows = self.log.only(|e| match e {
            Event::Asked(Change { author, .. }) | Event::Landed(Landed { author, .. }) | Event::Refused { author, .. } => wait(author).is_some(),
            Event::Beat { did, .. } => words::no(did).is_some(),
            _ => matches!(e, Event::Read { .. }),
        });
        let (mut open, mut answers, mut spells) = (HashMap::new(), HashMap::<Oid, Vec<_>>::new(), HashMap::<_, (_, Vec<_>)>::new());
        for e in rows.iter().take_while(|e| e.seq <= last.seq) {
            let asked: Option<&Change> = e.event.answers().and_then(|id| open.remove(id));
            match &e.event {
                Event::Asked(c) if c.through.is_none() => drop(open.insert(&c.id, c)),
                Event::Read { tip, by, family, .. } => answers.entry(tip.clone()).or_default().push((by.clone(), family.clone(), e.at_ms)),
                Event::Beat { did, .. } => words::no(did).into_iter().for_each(|no| answers.entry(no.tip).or_default().push((no.by, no.family, e.at_ms))),
                _ => {}
            }
            let Some((c, ms)) = asked.and_then(|c| Some((c, wait(&c.author)?))) else { continue };
            let author = seat_of(&c.author).trim();
            let (read, row) = spells.entry(author).or_insert((None, Vec::new()));
            if let Some((by, _, at_ms)) = answers.get(&c.tip).and_then(|all| all.iter().rev().find(|(by, family, _)| readers::answers(by, family, c))) {
                *read = Some((seat_of(by).to_owned(), *at_ms));
                row.clear();
            } else if let (Event::Landed(l), true) = (&e.event, e.at_ms >= c.asked_at_ms.saturating_add(*ms)) {
                row.push((e.at_ms, format!("{} ({})", l.change.0, &l.place.commit.as_str()[..12])));
                if row.len() != UNREAD_IN_A_ROW || e.seq < first.seq {
                    continue;
                }
                let read = read.as_ref().map_or_else(|| "nobody in this log ever read him before".to_owned(), |(by, at_ms)| format!("the last who read him in time was {by}, {}", pacific(*at_ms)));
                let names: Vec<&str> = row.iter().map(|(_, name)| name.as_str()).collect();
                let line = format!("{} changes of {author} in a row went to {} with nobody's answer at the end of their wait, since {}: {}; {read}. Next: ask that reader whether its bell runs, and have these read: fleet land read SHA",
                    row.len(), self.project.trunk, pacific(row[0].0), names.join(", "));
                self.tell_lead(format!("unread-in-a-row-{author}-{}", l.place.commit), &line);
            }
        }
    }

    /// Tells the author of a change that went out, or that a red test proves guilty: nobody waits for such a word.
    /// The number of the last row it looked at.
    /// And tells whoever leads the land of what came past the door and is red by the look for secrets.
    fn tell_outs(&self, from: u64) -> Result<u64, Fault> {
        self.tell_outs_at(from, Wall.now_ms())
    }

    fn tell_outs_at(&self, from: u64, now_ms: u64) -> Result<u64, Fault> {
        // By what a fold of the log leaves as it is. A row's number is not that: a process that begins right after a fold told twice.
        let named = |commit: &Oid, whose: &str, at_ms: u64| format!("{commit}-{at_ms}-{}", &crypto::sha256_hex(whose.as_bytes())[..12]);
        let new = self.log.after(from, usize::MAX)?;
        self.tell_unread_in_a_row(&new);
        let has_flagged = new.iter().any(|e| matches!(&e.event, Event::Landed(l) if l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty()));
        let global = self.home.join("_global");
        let seat_role: &(dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync) = &|seat| alone::seat_record(&global, seat);
        let (asked_tip, mut flagged_turn, pairs, seats, trait_rows, deadline_s) = if has_flagged {
            let all = self.log.after(0, usize::MAX)?;
            // Match Desk::reads: a lane name can be handed in again before this notice goes out.
            let mut tips = HashMap::new();
            let mut prior = 0usize;
            for row in &all {
                match &row.event {
                    Event::Asked(c) if c.through.is_none() => {
                        tips.insert((c.id.clone(), c.asked_at_ms), c.tip.clone());
                    }
                    Event::Landed(l) if row.seq <= from && l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty() => {
                        prior += 1;
                    }
                    _ => {}
                }
            }
            let fab = Product::fab(&fabhome::beside(self.home), Some(&global), Catalog::shipped_fab());
            let pairs = next::words_of(&fab, "land.read.pairs").unwrap_or_default();
            let deadline_s = DEFAULT_READ_DEADLINE_S;
            let seats = with_facts(self.home, |facts| super::alone::may_read(self.project, facts)).unwrap_or_default();
            (tips, prior, pairs, seats, role_trait_rows(self.home), deadline_s)
        } else {
            (HashMap::new(), 0, Vec::new(), Vec::new(), Vec::new(), DEFAULT_READ_DEADLINE_S)
        };
        let claims = self.log.only(|e| matches!(e, Event::Reading { .. } | Event::ReadingOver { .. } | Event::Read { .. }
            | Event::ReadAfter { .. } | Event::Reread { .. } | Event::Asked(_) | Event::Landed(_))
            || matches!(e, Event::Beat { did, .. } if words::no(did).is_some())
            || e.answers().is_some());
        let pick = Picker::new(self.home, &trait_rows, seat_role).with_silent(&claims);
        for e in &new {
            if let Event::Landed(l) = &e.event {
                if l.undoes.is_none() {
                    self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner).retain(|w| w.change != l.change);
                }
                if l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty() {
                    let author = seat_of(&l.author);
                    let author_fam = with_facts(self.home, |facts| right::family_of(author, facts))
                        .unwrap_or_else(|| self.project.family_of(author, fleetd_land::readers::UNKNOWN));
                    let dangers = l.touched.human_labels();
                    let urgent = if l.touched.dangers.iter().any(|d| d.veto_rank() == 0) { "URGENT (deletes/migration — read before live) " } else { "" };
                    let first_rank = l.touched.dangers.iter().any(|d| d.veto_rank() <= 1);
                    let picked = pick_flagged_reader(author, &author_fam, &seats, &pairs, flagged_turn, first_rank, &pick);
                    flagged_turn += 1;
                    let lead = self.lead();
                    let nobody = picked.is_none().then(|| format!(" — {}", nobody_words(&left_out(author, &author_fam, &seats, &[], &pick), lead.as_deref())));
                    let seat = picked.as_ref().map(|(s, _)| s.clone()).or(lead).unwrap_or_else(|| self.project.name.clone());
                    let tip = asked_tip.get(&(l.change.clone(), l.asked_at_ms));
                    let read_target = tip.or_else(|| (self.project.commits == fleetd_land::kinds::Commits::Squash).then_some(&l.place.commit));
                    let stem = format!("flagged-read-{}-{}", &l.place.commit.as_str()[..12], e.at_ms);
                    let reader_fam = seats.iter().find(|(s, _)| picked.as_ref().is_some_and(|(p, _)| p == s))
                        .map(|(_, f)| f.clone()).unwrap_or_else(|| fleetd_land::readers::UNKNOWN.to_owned());
                    let minutes = ((deadline_s / 60.0).ceil() as u64).max(1);
                    let line = format!(
                        "[ACT] {urgent}first-rank read ({}, {minutes} min to read), {}: {} (lane tip {}, landed {}) by {author} landed flagged unread ({}) — {} — readers elsewhere: {}",
                        picked.as_ref().map(|(_, r)| r.word().to_owned()).unwrap_or_else(|| "pair".to_owned()),
                        self.project.name,
                        l.change.0,
                        tip.map_or("unknown", Oid::as_str),
                        l.place.commit,
                        dangers.join(", "),
                        read_target.map_or_else(|| "lane tip missing: ask the author in the room, do not read the merge".to_owned(),
                            |t| look_of(self.home, &self.project.name, &l.place.parent, &l.place.commit, t) + &flagged_tail()),
                        readers_elsewhere(self.home, &self.project.name, l)
                    );
                    let store_path = desk::store_of(self.home, &self.project.name);
                    let put_back = read_target.map(|t| self.desk.put_back(&self.project.name, t)).unwrap_or_default();
                    let tests = read_target.map(|t| format!(" — {}", tests_on_commit(self.fab, &store_path, &[t.as_str(), l.place.commit.as_str()], branch_of(&l.change)))).unwrap_or_default();
                    let line = line + nobody.as_deref().unwrap_or_default() + &put_back + &tests + words::READ_HOW;
                    // ONE claim: the ask is written to the log too, so `lanefill.unread_readers` does not start a second
                    // reader beside it. Its count reads `Event::Reading` as a claim on the change (unread.rs:322) and
                    // looks it up by the group's LAST commit, not by the merge commit on main (unread.rs:526), so the
                    // claim is keyed on the tip the reader is told to read. `append_unless` keeps it to one however many
                    // rounds ask over it.
                    if let Some(read_target) = read_target.filter(|_| picked.is_some()) {
                        let _ = self.log.append_unless(
                            |e| matches!(e, Event::Reading { change, .. } if *change == *read_target),
                            from, e.at_ms,
                            Event::Reading { change: read_target.clone(), by: seat.clone(), family: reader_fam,
                                            until_ms: now_ms + (deadline_s * 1000.0) as u64 });
                    }
                    // Not done: the reader has something to do. Only such a said gets `@SEAT` from [untaken], and a row
                    // without it rings nobody while the claim above holds the automatic reader off.
                    self.answer(&self.orders.join(&stem), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: stem }));
                }
                continue;
            }
            if let Some(scan) = if let Event::Beat { did, .. } = &e.event { words::past_scan(did) } else { None } {
                let name = named(&scan.commit, words::PAST_SCAN, e.at_ms);
                let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
                // A name in it wakes nobody but the seat it is for.
                let lines = vec![scan.line().replace('@', "(at)")];
                self.answer(&self.orders.join(&name), Said { done: false, lines }, Some(Whose { seat, about: name }));
                continue;
            }
            if let Some(guilty) = if let Event::Beat { did, .. } = &e.event { words::lane_alone(did) } else { None } {
                self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner).iter_mut().filter(|w| w.guilty == guilty).for_each(|w| w.same_lane = None);
                continue;
            }
            if let Some(re) = if let Event::Beat { did, .. } = &e.event { words::reentered(did) } else { None } {
                {
                    let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
                    waiting.retain(|w| !(w.change == re.change && w.out == re.out));
                    waiting.iter_mut().filter(|w| w.guilty == re.guilty.0).for_each(|w| w.since_ms = w.since_ms.max(e.at_ms));
                }
                if let Some(line) = words::say_innocent_out(&self.project.trunk, &re) {
                    let rows = self.log.after(0, usize::MAX)?;
                    let author = rows.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| {
                        if let Event::Landed(l) = &r.event {
                            (l.change == re.change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned())
                        } else {
                            None
                        }
                    });
                    if let Some(seat) = author.filter(|a| !a.is_empty()) {
                        let name = named(&re.out, &re.change.0, e.at_ms);
                        self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
                    }
                }
                continue;
            }
            if let Some(none) = if let Event::Beat { did, .. } = &e.event { words::no_answer(did) } else { None } {
                let first = crypto::sha256_hex(none.tests.first().map(ToString::to_string).unwrap_or_default().as_bytes());
                let name = format!("no-answer-{}-{}", e.at_ms, &first[..12]);
                let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
                let job = if none.job.is_empty() { String::new() } else { format!("; fab job log {}", none.job) };
                let line = format!("no verdict is a red: two rounds in a row got no answer of {} on {}; its job says \"{}\"{job}. Nothing goes out for it", words::first_tests(&none.tests, none.of), self.project.trunk, none.words);
                self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
                continue;
            }
            // A row's limits name a change to its author when the author is an active seat of the fleet, else to whoever leads the land.
            match &e.event {
                Event::Stays { change, why, .. } if why.contains(BY_ROW) => {
                    let author = self.log.after(0, usize::MAX)?.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| l.author.clone()) } else { None }).unwrap_or_default();
                    let line = format!("{} stays on {}: {why}", change.0, self.project.trunk);
                    self.tell_author_or_lead(&author, format!("stays-{}", &crypto::sha256_hex(line.as_bytes())[..12]), &line);
                    continue;
                }
                Event::Hunted { test, first_red, guilty: Some(change), why: Some(why), .. } if why.contains(BY_ROW) => {
                    let rows = self.log.after(0, usize::MAX)?;
                    if rows.iter().any(|old| old.seq < e.seq && old.event == e.event) {
                        continue;
                    }
                    let author = rows.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| l.author.clone()) } else { None }).unwrap_or_default();
                    let runs = self.jobs(test, e.seq, "red with it", "green without it")?;
                    let runs = if runs.is_empty() { String::new() } else { format!(" ({runs})") };
                    let line = format!("{} by {author} makes the test {test} red and is still on {}: {why}{runs}", change.0, self.project.trunk);
                    self.tell_author_or_lead(&author, format!("stays-{first_red}-{}", &crypto::sha256_hex(format!("{test}{}", change.0).as_bytes())[..12]), &line);
                    continue;
                }
                // With limits on, whoever leads the land hears the shaky by name: a red that passed when it was asked again.
                Event::Hunted { test, first_red, end, guilty: None, why } if (self.out.only_asked || !self.out.leave.is_empty()) && (*end == Ending::Unsteady || why.as_deref().is_some_and(|w| w.starts_with(&format!("{GREEN_ON}{first_red}")))) => {
                    let runs = self.jobs(test, e.seq, "red", "green when asked again")?;
                    let runs = if runs.is_empty() { String::new() } else { format!(" ({runs})") };
                    let line = format!("shaky: {test} was red on {} and passed when it was asked again. Nothing was taken out{runs}", self.project.trunk);
                    self.tell_lead(format!("shaky-{first_red}-{}", &crypto::sha256_hex(test.to_string().as_bytes())[..12]), &line);
                    continue;
                }
                // A hunt that ends with no change to take out leaves the red standing on main: whoever leads the land
                // hears it once, with the job that showed it — its first-red line said only the start of it.
                Event::Hunted { test, first_red, end: Ending::NoChange, guilty: None, .. } => {
                    let runs = self.jobs(test, e.seq, "red", "green")?;
                    let runs = if runs.is_empty() { String::new() } else { format!(" ({runs})") };
                    let line = format!("the hunt of {test} on {} ended: no change turns it green{runs}. Main stays red; fleet land heads shows it", self.project.trunk);
                    self.tell_lead(format!("no-change-{first_red}-{}", &crypto::sha256_hex(test.to_string().as_bytes())[..12]), &line);
                    continue;
                }
                _ => {}
            }
            let (change, name, line, by, done) = match &e.event {
                Event::TakenOut { change, commit, because, .. } => {
                    let wait = engine::stood_on(because).map(|g| (g, None)).or_else(|| engine::went_with_its_lane(because).map(|g| (g, Some(because.clone()))));
                    if let Some((guilty, same_lane)) = wait {
                        let after = self.log.after(e.seq, usize::MAX)?;
                        let settled = out_settled(&after, e.seq, change, commit);
                        if !settled {
                            let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
                            if !waiting.iter().any(|w| w.change == *change && w.out == *commit) {
                                waiting.push(WaitingBack { change: change.clone(), out: commit.clone(), guilty: guilty.to_owned(), same_lane, seq: e.seq, at_ms: e.at_ms, since_ms: e.at_ms });
                            }
                        }
                        continue;
                    }
                    let stayed: Vec<WaitingBack> = {
                        let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
                        let mut out = Vec::new();
                        waiting.retain(|w| {
                            if w.same_lane.is_some() && w.guilty == change.0 {
                                out.push(WaitingBack { change: w.change.clone(), out: w.out.clone(), guilty: w.guilty.clone(), same_lane: w.same_lane.clone(), seq: w.seq, at_ms: w.at_ms, since_ms: w.since_ms });
                                false
                            } else {
                                true
                            }
                        });
                        out
                    };
                    for w in stayed {
                        if let Some(because) = w.same_lane {
                            self.tell_taken_out(&w.change, &w.out, &because, w.seq, w.at_ms)?;
                        }
                    }
                    self.tell_taken_out(change, commit, because, e.seq, e.at_ms)?;
                    continue;
                }
                // A hunt that comes to the same again has nothing new to tell.
                Event::Hunted { guilty: Some(_), .. } if self.log.after(0, usize::MAX)?.iter().any(|old| old.seq < e.seq && old.event == e.event) => continue,
                // The tests one change brought red are one thing to cure: the first of them is told.
                Event::Hunted { guilty: Some(change), why: Some(why), .. } if why.starts_with(BORN_RED) && told_born(&self.log.after(0, usize::MAX)?, e.seq, change) => continue,
                Event::Hunted { test, first_red, end, guilty: Some(change), why } => {
                    let proving = engine_still_proving(*end, why.as_deref());
                    // An undo cannot take out what does not come out alone, so it is not offered.
                    let next = if let Some(why) = why.as_deref().filter(|why| why.starts_with(NOT_ALONE)) {
                        let repairs = take_out::say_repairs("its author");
                        match why.split_once(SAYS) {
                            Some((files, line)) => format!(": {files} {repairs}.{SAYS}{line}"),
                            None => format!(": {why}. {repairs}"),
                        }
                    } else { match (proving, why.as_deref().filter(|why| has_said_all(*end, Some(why))), why.as_deref().and_then(|why| why.split_once(SAYS))) {
                        (true, _, Some((_, line))) => format!(".{SAYS}{line}. The engine is still proving it and takes it out by itself if it is proven"),
                        (true, _, None) => ". The engine is still proving it and takes it out by itself if it is proven".into(),
                        (false, Some(why), _) => format!(": {why}"),
                        (false, None, Some((_, line))) => format!(".{SAYS}{line}. Next: enter its cure, or fleet land undo {} WHY", change.0),
                        (false, None, None) => format!(". Next: enter its cure, or fleet land undo {} WHY", change.0),
                    } };
                    (change, named(first_red, &test.to_string(), e.at_ms), format!("{} makes the test {test} red and is still on {}{next}", change.0, self.project.trunk), "", proving)
                }
                _ => continue,
            };
            let rows = self.log.after(0, usize::MAX)?;
            let author = rows.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned()) } else { None });
            let Some(seat) = author.filter(|a| !a.is_empty() && a != by) else { continue };
            self.answer(&self.orders.join(&name), Said { done, lines: vec![line] }, Some(Whose { seat, about: name }));
        }
        let expired: Vec<WaitingBack> = {
            let mut waiting = self.waiting_back.lock().unwrap_or_else(PoisonError::into_inner);
            let mut due = Vec::new();
            waiting.retain(|w| {
                if now_ms.saturating_sub(w.since_ms) >= WAIT_BACK_MS {
                    due.push(WaitingBack { change: w.change.clone(), out: w.out.clone(), guilty: w.guilty.clone(), same_lane: w.same_lane.clone(), seq: w.seq, at_ms: w.at_ms, since_ms: w.since_ms });
                    false
                } else {
                    true
                }
            });
            due
        };
        if !expired.is_empty() {
            let rows = self.log.after(0, usize::MAX)?;
            for w in expired {
                let settled = (w.same_lane.is_some() && lane_stayed_out(&rows, w.seq, &w.change, &w.out, &w.guilty))
                    || out_settled(&rows, w.seq, &w.change, &w.out);
                if settled {
                    continue;
                }
                let author = rows.iter().rev().filter(|r| r.seq <= w.seq).find_map(|r| {
                    if let Event::Landed(l) = &r.event {
                        (l.change == w.change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned())
                    } else {
                        None
                    }
                });
                if let Some(seat) = author.filter(|a| !a.is_empty()) {
                    let name = named(&w.out, &w.change.0, w.at_ms);
                    // Told once for the take-out, however many processes begin after it: this notice falls back on what
                    // the engine did not finish, and a start again has nothing new of it to say.
                    let told_once = {
                        let mut reds = self.reds.lock().unwrap_or_else(PoisonError::into_inner);
                        let fresh = reds.told.insert(name.clone());
                        reds.dirty |= fresh;
                        fresh
                    };
                    if told_once {
                        let line = words::say_innocent_unfinished(&self.project.trunk, &w.change, &w.out, &w.guilty);
                        self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
                        // The ledger holds the marks of a start again: write it now, so a stop before the reds' own next
                        // round does not lose it and tell once more.
                        let mut reds = self.reds.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Err(Fault(why)) = reds.flush() {
                            (self.say)(&why);
                        }
                    }
                }
            }
        }
        Ok(new.last().map_or(from, |e| e.seq))
    }

    /// At the second failure of a red on one head, without a pass between, its own line is told once: to the authors of
    /// up to six suspects its words name, or of those who touched its crate when the words name none, and to the room's
    /// one line when nobody is left. It accuses nobody and takes nothing out; the hunt goes on as it did. A further red of
    /// the same head that shares a named suspect with a told one is one cause: it waits for the round's end, and all that
    /// wait there are one line.
    fn tell_red_lines(&self) -> Result<(), Fault> {
        /// So many looks a red whose job words could not be read has before it is settled without them.
        const TRIES: u8 = 5;
        let mut state = self.reds.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = self.log.after(state.read_to, usize::MAX)?;
        if rows.is_empty() {
            return state.flush();
        }
        state.read_to = rows.last().map_or(state.read_to, |e| e.seq);
        let mut round_ended = false;
        for e in &rows {
            match &e.event {
                // A round that asked is over, or nothing is open any more: what waits is told.
                Event::Beat { part, did, ended, tally, .. } if part == behind::PART => {
                    round_ended |= ended.is_some() || tally.clone().or_else(|| behind::tally(did)).is_some_and(|t| t.due == 0);
                }
                Event::Answered(p) if p.answer == Answer::Failed => {
                    if let Check::Test(test) = &p.check {
                        state.proofs.entry((test.clone(), p.place.commit.clone())).or_insert_with(|| p.clone());
                    }
                }
                Event::Landed(l) => {
                    state.landed_at.entry(l.place.commit.clone()).or_insert(e.seq);
                    state.moved.push((e.seq, e.at_ms, l.clone()));
                    if l.undoes.is_none() {
                        state.landeds.insert(l.change.clone(), l.clone());
                    }
                }
                _ => {}
            }
        }
        state.reader.read(&rows);
        // Reds whose line is settled and that main has not moved on: told one by one, or together when MANY REDS names
        // their head.
        let mut pending: Vec<(heads::OpenRed, heads::RedWords)> = Vec::new();
        // Read once each, however many reds are of one job.
        let mut printed: HashMap<String, Option<String>> = HashMap::new();
        let mut greens: Option<HashMap<TestId, Arc<fleetd_land::Green>>> = None;
        let open = state.reader.open();
        let tests: BTreeSet<TestId> = open.iter().map(|r| r.test.clone()).collect();
        for red in open {
            let of = (red.test.clone(), red.first_red.clone());
            // The first failure on a head may be a flake; the second, without a pass between, is the red confirmed.
            // Not settled: red again after the take-out, it is told.
            if state.done.contains(&of) || red.fails < 2 || taken_out(&state, &red) {
                continue;
            }
            if let Some(said) = state.held.get(&of) {
                pending.push((red, said.clone()));
                continue;
            }
            let Some(proof) = state.proofs.get(&of) else {
                state.done.insert(of);
                state.dirty = true;
                continue;
            };
            // The reds lock is held while the job's words are fetched: harmless with this its only taker; were that to
            // change, the words would be read before the lock is taken.
            let Some(words) = printed.entry(proof.job.clone()).or_insert_with(|| (self.words)(proof)) else {
                let tries = state.tries.entry(of.clone()).or_default();
                *tries += 1;
                if *tries >= TRIES {
                    state.done.insert(of);
                    state.dirty = true;
                }
                continue;
            };
            // fail-open-allow: without a green run the red keeps all its words
            let greens = greens.get_or_insert_with(|| heads::greens(&self.log.after(0, usize::MAX).unwrap_or_default(), &tests, &|p| (self.words)(p)));
            let green = greens.get(&red.test).cloned().unwrap_or_default();
            let Some(said) = heads::red_says(words, &green, &red.test) else {
                state.done.insert(of);
                state.dirty = true;
                continue;
            };
            if state.told.contains(&said.line) {
                state.done.insert(of);
                state.dirty = true;
                continue;
            }
            match moved_on(&state, &red, &said.line) {
                Some(moved) => self.tell_one(&mut state, &red, &said, Some(moved)),
                None => pending.push((red, said)),
            }
        }
        // Reds that first ran red on one head and are told together: MANY REDS names the head, so its singles are not told
        // one by one — one line says the commonest words, the suspects and how many.
        let mut groups: BTreeMap<Oid, Vec<(heads::OpenRed, heads::RedWords)>> = BTreeMap::new();
        for (red, said) in pending {
            groups.entry(red.first_red.clone()).or_default().push((red, said));
        }
        for (head, members) in groups {
            let (mut wait, fresh): (Vec<_>, Vec<_>) = members.into_iter().partition(|(red, said)| self.told_of(&state, red, said));
            if fresh.len() >= engine::many::MANY_REDS {
                self.tell_many(&mut state, &head, fresh);
            } else {
                for (red, said) in fresh {
                    if self.told_of(&state, &red, &said) {
                        wait.push((red, said));
                    } else {
                        self.tell_one(&mut state, &red, &said, None);
                    }
                }
            }
            if round_ended && !wait.is_empty() {
                self.tell_more(&mut state, &head, wait);
            } else {
                state.held.extend(wait.into_iter().map(|(red, said)| ((red.test, red.first_red), said)));
            }
        }
        state.flush()
    }

    /// Whom a red's line names: up to six suspects its words name, else those who touched its crate, else the suspects
    /// themselves newest first — the names `fleet land heads` gives it.
    fn suspects<'s>(&self, state: &'s RedSaid, red: &heads::OpenRed, said: &heads::RedWords) -> (Vec<&'s Landed>, Picked) {
        let all: Vec<&Landed> = red.suspects.iter().filter_map(|c| state.landeds.get(c)).collect();
        let named = heads::named_by(&said.line, &said.diff, &all, self.trees, RED_NAMED);
        if !named.is_empty() {
            return (named.into_iter().map(|n| all[n]).collect(), Picked::Words);
        }
        let touched: Vec<&Landed> = red.suspects.iter().rev().filter_map(|c| state.landeds.get(c)).filter(|l| touches_crate(l, &red.test)).take(RED_NAMED).collect();
        if !touched.is_empty() {
            return (touched, Picked::Crate);
        }
        (red.suspects.iter().rev().filter_map(|c| state.landeds.get(c)).take(RED_NAMED).collect(), Picked::Suspects)
    }

    /// Whether a suspect of this red is named already on its head.
    fn told_of(&self, state: &RedSaid, red: &heads::OpenRed, said: &heads::RedWords) -> bool {
        state.named.get(&red.first_red).is_some_and(|told| self.suspects(state, red, said).0.iter().any(|l| told.contains(&l.change)))
    }

    /// The reds of one head that waited because their suspects were named there already: one line for all of them.
    fn tell_more(&self, state: &mut RedSaid, head: &Oid, members: Vec<(heads::OpenRed, heads::RedWords)>) {
        /// At most this many tests the line names.
        const TESTS: usize = 10;
        let told = state.named.get(head);
        let mut shared: BTreeMap<&str, &Landed> = BTreeMap::new();
        for (red, said) in &members {
            for l in self.suspects(state, red, said).0.into_iter().filter(|l| told.is_some_and(|t| t.contains(&l.change))) {
                shared.insert(l.change.0.as_str(), l);
            }
        }
        let n = members.len();
        let lanes = shared.keys().copied().collect::<Vec<_>>().join(", ");
        let mut tests = members.iter().take(TESTS).map(|(red, _)| red.test.to_string()).collect::<Vec<_>>().join(", ");
        if n > TESTS {
            tests = format!("{tests} and {} more", n - TESTS);
        }
        let reds = if n == 1 { "red" } else { "reds" };
        let commit = head.as_str().get(..12).unwrap_or_default();
        let text = format!("{n} more {reds} on {commit} with the same suspect(s) {lanes}: {tests}");
        let mut seats: Vec<&str> = shared.values().map(|l| seat_of(&l.author)).filter(|s| !s.is_empty()).collect();
        seats.sort_unstable();
        seats.dedup();
        let seats = seats.join(", ");
        let stem = format!("redline-{}-{}", &crypto::sha256_hex(format!("{head}:{tests}").as_bytes())[..12], &crypto::sha256_hex(seats.as_bytes())[..12]);
        let seat = if seats.is_empty() { self.lead().unwrap_or_else(|| self.project.name.clone()) } else { seats };
        self.answer(&self.orders.join(&stem), Said { done: true, lines: vec![text] }, Some(Whose { seat, about: stem.clone() }));
        for (red, said) in members {
            state.told.insert(said.line);
            state.held.remove(&(red.test.clone(), red.first_red.clone()));
            state.done.insert((red.test, red.first_red));
        }
        state.dirty = true;
    }

    /// One red's own line, told once to the authors of its suspects — or to nobody when a landing after its first-red
    /// head already touched the file it names or the test's own: main has moved on, and its answer comes with the next
    /// round. It accuses nobody and takes nothing out; the hunt goes on as it did.
    fn tell_one(&self, state: &mut RedSaid, red: &heads::OpenRed, said: &heads::RedWords, moved: Option<(Landed, String, u64)>) {
        let line = said.line.as_str();
        let (picked, pick) = self.suspects(state, red, said);
        let ids: Vec<ChangeId> = picked.iter().map(|l| l.change.clone()).collect();
        let commit = red.first_red.as_str().get(..12).unwrap_or_default();
        let job = if red.job.is_empty() { String::new() } else { format!("; fab job log {}", red.job) };
        let first = crypto::sha256_hex(line.as_bytes());
        let head = format!("first red of {} on {} at {commit}: its job says \"{line}\"", red.test, self.project.trunk);
        let (mut text, stem, mut to) = self.red_said(&first[..12], head, &picked, pick, &job, false);
        if let Some((l, file, at_ms)) = moved {
            let landed = utc(at_ms);
            let file = file.rsplit('/').next().unwrap_or(file.as_str());
            text = format!("{text}; main has moved on: {}, landed {}, touches {}; its answer comes with the next round", l.change.0, &landed[..5], file);
            to = None;
        }
        self.answer(&self.orders.join(&stem), Said { done: true, lines: vec![text] }, to);
        state.named.entry(red.first_red.clone()).or_default().extend(ids);
        state.told.insert(line.to_owned());
        state.done.insert((red.test.clone(), red.first_red.clone()));
        state.dirty = true;
    }

    /// The reds of one head told as one line: the commonest of their own lines, how many share it, and the suspects it
    /// names — or those who touched a member's crate when it names none. It accuses nobody and takes nothing out.
    fn tell_many(&self, state: &mut RedSaid, head: &Oid, members: Vec<(heads::OpenRed, heads::RedWords)>) {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, said) in &members {
            *counts.entry(said.line.as_str()).or_default() += 1;
        }
        // The commonest line; of equals the first by name, so the same head says the same line every time.
        let Some((line, share)) = counts.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0))).map(|(l, c)| (*l, *c)) else { return };
        let key = format!("many:{}:{line}", head.as_str());
        if state.told.contains(&key) {
            for (red, _) in members {
                state.done.insert((red.test, red.first_red));
            }
            state.dirty = true;
            return;
        }
        let mut seen = HashSet::new();
        let suspects: Vec<ChangeId> = members
            .iter()
            .flat_map(|(red, _)| red.suspects.iter())
            .filter(|c| seen.insert((*c).clone()))
            .cloned()
            .collect();
        let held: Vec<&Landed> = suspects.iter().filter_map(|c| state.landeds.get(c)).collect();
        let diff: BTreeSet<String> = members
            .iter()
            .filter(|(_, said)| said.line == line)
            .flat_map(|(_, said)| said.diff.iter().cloned())
            .collect();
        let named = heads::named_by(line, &diff, &held, self.trees, RED_NAMED);
        let (picked, pick): (Vec<&Landed>, Picked) = if !named.is_empty() {
            (named.into_iter().map(|n| held[n]).collect::<Vec<_>>(), Picked::Words)
        } else {
            // The line's words name none of them: those who touched a member's crate, newest first; else all it has.
            let touched: Vec<&Landed> = suspects.iter().rev().filter_map(|c| state.landeds.get(c)).filter(|l| members.iter().any(|(red, _)| touches_crate(l, &red.test))).take(RED_NAMED).collect();
            if touched.is_empty() {
                (suspects.iter().rev().filter_map(|c| state.landeds.get(c)).take(RED_NAMED).collect(), Picked::Suspects)
            } else {
                (touched, Picked::Crate)
            }
        };
        let n = members.len();
        let commit = head.as_str().get(..12).unwrap_or_default();
        let first = crypto::sha256_hex(format!("{head}:{line}").as_bytes());
        let what = format!("first reds of {n} tests on {} at {commit}: their jobs' commonest says \"{line}\" ({share} of {n})", self.project.trunk);
        let (text, stem, to) = self.red_said(&first[..12], what, &picked, pick, "", true);
        let ids: Vec<ChangeId> = picked.iter().map(|l| l.change.clone()).collect();
        self.answer(&self.orders.join(&stem), Said { done: true, lines: vec![text] }, to);
        state.named.entry(head.clone()).or_default().extend(ids);
        state.told.insert(key);
        state.told.insert(line.to_owned());
        for (red, _) in members {
            state.done.insert((red.test, red.first_red));
        }
        state.dirty = true;
    }

    /// The line a red tell ends with, its order's name, and whom it is for: the suspects' seats, or the room's one line
    /// for the land's lead when none is known. `first` is the stem's first half; `many` says it or them; `pick` says how
    /// the suspects were chosen.
    fn red_said(&self, first: &str, what: String, picked: &[&Landed], pick: Picked, job: &str, many: bool) -> (String, String, Option<Whose>) {
        let (none, unnamed, suspects, alone) = if many {
            ("them", "Its words name none of its suspects; the ones who touched a member's crate are", "Its words name none of their suspects; they are", "for them alone")
        } else {
            ("it", "Its words name none of its suspects; the ones who touched its crate are", "Its words name none of its suspects; they are", "for it alone")
        };
        let mut seats: Vec<String> = picked.iter().map(|l| seat_of(&l.author).to_owned()).filter(|s| !s.is_empty()).collect();
        seats.sort();
        seats.dedup();
        let stem = format!("redline-{first}-{}", &crypto::sha256_hex(seats.join(", ").as_bytes())[..12]);
        let (text, to) = if seats.is_empty() {
            // None of its suspects is known: one line in the room, for the one who leads the land.
            let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
            (format!("{what}. No suspect of {none} is known{job}"), Some(Whose { seat, about: stem.clone() }))
        } else {
            let named = picked.iter().map(|l| l.change.0.as_str()).collect::<Vec<_>>().join(", ");
            let names = match pick {
                Picked::Words => "It names one of".to_owned(),
                Picked::Crate => unnamed.to_owned(),
                Picked::Suspects => suspects.to_owned(),
            };
            (format!("{what}. {names} {named} — not yet known which. Nobody is accused and nothing goes out {alone}{job}"), Some(Whose { seat: seats.join(", "), about: stem.clone() }))
        };
        (text, stem, to)
    }

    /// Who hears of this land where its suspects name nobody: the room's one line is addressed to it.
    fn lead(&self) -> Option<String> {
        lead_of(self.home, &self.project.name)
    }

    fn enter(&self, asked: Asked, by_itself: bool) -> Result<Said, Fault> {
        let (change, entered) = if by_itself {
            let ends = words::say_replaced(&asked);
            let Some(went) = self.desk.enter_again(self.project, asked, self.parts, &Wall)? else { return Ok(Said { done: false, lines: vec![ends] }) };
            went
        } else {
            self.desk.enter(self.project, asked, self.parts, &Wall)?
        };
        let also = self.desk.batch_reds(&change, &entered);
        let (done, mut lines) = words::say(self.project, &change, &entered, self.desk.took_ms(&change, Wall.now_ms())?, self.words, &also);
        lines.extend(self.guest(&change, &entered)?);
        // The answer stands whatever becomes of the ask.
        lines.extend(self.read_first(&change, &entered).unwrap_or_else(|Fault(why)| Some(format!("no reader was asked: {why}"))));
        lines.extend(self.desk.beside(&change, done)?);
        if let Entered::Landed(l) = &entered {
            lines.extend(self.landed_warnings(&change, l));
            self.landed(&change, &l.place.commit);
            if l.change == change.id && l.undoes.is_none() {
                lines.extend(private_names(self.home, self.store, l, &|| with_facts(self.home, |facts| right::checkout(&self.project.name, facts))));
            }
        }
        Ok(Said { done, lines })
    }

    /// Up to 3 short compiler-warning lines on files this landing touched, from the local warm-room type-check file.
    /// Absent or unreadable files say nothing and never wait.
    fn landed_warnings(&self, change: &Change, l: &Landed) -> Vec<String> {
        if l.change != change.id || l.undoes.is_some() || l.touched.paths.is_empty() {
            return Vec::new();
        }
        let fallback = self.store.join(".git/land-rooms");
        let dir = self.rooms.unwrap_or(&fallback);
        let mut out = Vec::new();
        for said in room_types_words(dir, &[&l.place.commit, &change.tip]) {
            touched_warnings(&said, &l.touched.paths, &mut out);
            if out.len() == 3 {
                break;
            }
        }
        out
    }

    /// One area at a time read as a whole, asked of one reader (areas.rs). The log is folded once and then as it grows; the
    /// question that is open is in a file, so a process that starts again asks it no second time.
    fn ask_for_readings(&self, every_ms: u64, over: &AtomicBool, pause: &(dyn Fn(Duration) + Sync)) {
        let (mut areas, mut from, file) = (Areas::default(), 0, self.orders.join(AREA_ASK));
        let mut last: Option<Ask> = std::fs::read(&file).ok().and_then(|t| serde_json::from_slice(&t).ok()); // fail-open-allow: none was ever asked, and the room takes a key once
        // A question is owed or not at a landing or a reading, and with time alone once in a while.
        let mut again_ms = 0;
        while !over.load(Ordering::SeqCst) {
            let mut new = false;
            loop {
                let page = match self.log.after(from, 1024) {
                    Ok(page) => page,
                    Err(Fault(why)) => break (self.say)(&why),
                };
                let Some(entry) = page.last() else { break };
                from = entry.seq;
                new |= page.iter().any(|e| matches!(e.event, Event::Landed(_) | Event::Reread { .. } | Event::Read { .. }));
                page.iter().for_each(|e| areas.take(e));
            }
            if new || Wall.now_ms() >= again_ms {
                again_ms = Wall.now_ms() + AREA_LOOK_MS;
                if let Err(Fault(why)) = self.ask_for_one(&areas, &mut last, every_ms, &file) {
                    (self.say)(&format!("no area is asked for: {why}"));
                }
            }
            pause(OUTS);
        }
    }

    fn ask_for_one(&self, areas: &Areas, last: &mut Option<Ask>, every_ms: u64, file: &Path) -> Result<(), Fault> {
        let fab = Product::fab(&fabhome::beside(self.home), Some(&self.home.join("_global")), Catalog::shipped_fab());
        // The window and the pairs of the other readings; formerly `land.read.deadline_s`.
        const LAND_READ_DEADLINE_S: u64 = 86_400;
        let deadline_ms = LAND_READ_DEADLINE_S.saturating_mul(1000);
        let pairs = next::words_of(&fab, "land.read.pairs")?;
        let now = Wall.now_ms();
        let family = |seat: &str| with_facts(self.home, |facts| right::family_of(seat, facts));
        let global = self.home.join("_global");
        let ask = areas.due(last.as_ref(), now, every_ms, deadline_ms.min(AREA_ANSWER_MS), &mut |area, passed| {
            let (trait_rows, seat_role) = (role_trait_rows(self.home), |seat: &str| alone::seat_record(&global, seat));
            let pick = Picker::new(self.home, &trait_rows, &seat_role);
            // Only one who can answer now, and may say "read" of an area, is asked for it.
            areas.readers(area, passed, now, deadline_ms, &family, &pairs).into_iter()
                .find(|seat| out_why(&pick, seat, &family(seat).unwrap_or_default()).is_none() && self.may(To::Land, seat).is_ok())
        });
        let Some(ask) = ask else { return Ok(()) };
        let Some(words) = areas.question(&ask) else { return Ok(()) };
        // Written before it is asked: a question lost goes to the next after the deadline, and none is asked twice.
        serde_json::to_vec(&ask).map_err(std::io::Error::other).and_then(|t| shared::publish_state(file, &t)).map_err(io(file))?;
        let stem = format!("area-ask-{}", ask.at_ms);
        let to = Whose { seat: ask.seat.clone(), about: stem.clone() };
        self.answer(&self.orders.join(stem), Said { done: false, lines: vec![words] }, Some(to));
        *last = Some(ask);
        Ok(())
    }

    /// A change is on main: a file the front's land-told pass turns into the close of the room's open [ACT] rows of
    /// its lane. It stays until that pass has it, so a close that fails is tried again.
    fn landed(&self, change: &Change, commit: &Oid) {
        if let Err(e) = note_landed(self.orders, &change.id.0, commit.as_str(), &change.author, change.tip.as_str()) {
            (self.say)(&format!("{}: {e}", self.orders.display()));
        }
    }

    /// The family of one who reads after the landing: of a proved seat that may read by its record, else as it was said.
    fn reader(&self, by: &str, said: String, proved: bool) -> Result<String, Fault> {
        if !proved {
            return Ok(said);
        }
        self.may(self.reads(), by)?;
        with_facts(self.home, |facts| right::family_of(by, facts)).ok_or_else(|| Fault(format!("no record names the model family of {by}. Next: fleet seat set {by} --family NAME")))
    }

    /// The right to enter, asked of the checkout: the one who names or reads a change need not have it in a folder.
    fn reads(&self) -> To {
        To::Read(self.project.readers)
    }

    fn may(&self, to: To, seat: &str) -> Result<(), Fault> {
        if rehearsal(self.home, self.project) {
            return Ok(());
        }
        let root = with_facts(self.home, |facts| right::checkout(&self.project.name, facts)).map_err(Fault)?;
        judged(to, self.home, self.project, seat, &root).map(drop)
    }

    /// The engine takes it out; the answer is the row it writes.
    /// The owner's, or an asker's, it is ONLY when the front verified that AND signed the order (`proved`).
    fn undo(&self, asked: desk::Undo, proved: bool, read_first: bool) -> Result<Said, Fault> {
        let desk::Undo { name, by, why, owner, asker, .. } = asked;
        let (by, why) = (Named::try_from(by).map_err(Fault)?, why + mark(proved));
        let asker = asker && proved;
        if !(owner && proved) {
            self.may(if asker { To::Asks } else { To::Land }, by.as_str())?;
        }
        let rows = self.log.after(0, usize::MAX)?;
        let name = &desk::full_name(&rows, &name)?;
        match desk::only_through(&rows, name) {
            Some((by, None)) => return Err(Fault(words::say_through(name, &by))),
            Some((by, Some(out))) => return Ok(Said { done: true, lines: vec![words::say_gone(name, &by, &out)] }),
            None => {}
        }
        let Some((at, landed)) = desk::to_undo(&rows, name, Wall.now_ms())? else { return Err(unnamed(name, &self.project.name)) };
        if asker {
            desk::asked_by(&rows, (at, landed), by.as_str(), self.home)?;
        }
        let change = &landed.change;
        if let Some((out_seq, commit, because)) = rows[at..].iter().find_map(|e| if let Event::TakenOut { change: c, commit, because, .. } = &e.event { (c == change).then_some((e.seq, commit, because)) } else { None }) {
            let mut lines = vec![format!("out of main already: {} by {commit}", change.0)];
            // The engine puts such a one back by itself, and reads by this row that a person wants it out.
            let may_return = engine::stood_on(because).is_some() || engine::went_with_its_lane(because).is_some_and(|g| !lane_stayed_out(&rows, out_seq, change, commit, g));
            if may_return {
                let now = Wall.now_ms();
                self.log.append(now, Event::Stays { change: change.clone(), by: by.as_str().to_owned(), since_ms: now, why, read_first })?;
                lines[0] += "; it only stood on one that went out, and is not put back";
                if read_first {
                    let asked = rows.iter().rev().find_map(|e| match &e.event {
                        Event::Asked(c) if c.id == *change => Some((c.tip.clone(), c.author.clone(), c.author_family.clone())),
                        _ => None,
                    });
                    let (tip, author, family) = asked.unwrap_or_else(|| {
                        let fam = self.project.family_of(&landed.author, fleetd_land::readers::UNKNOWN);
                        (landed.place.commit.clone(), landed.author.clone(), fam)
                    });
                    let rf = words::ReadFirstAsked { branch: desk::branch_of(change).to_owned(), tip, author, family, undo: Some(commit.clone()) };
                    self.log.append(now, Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_read_first_asked(&rf), ended: None })?;
                    lines.push(words::UNDO_READ_FIRST.into());
                }
            }
            return Ok(Said { done: true, lines });
        }
        let from = rows.last().map_or(0, |e| e.seq);
        self.tell.send(Order::Out { change: change.clone(), by, why, read_first }).map_err(|_| Fault("the engine has ended".into()))?;
        // Asked before, it is on its way.
        let mut bad = fleetd_land::bad::Bad::default();
        bad.read(&rows);
        wait_out(self.log, self.orders, change, from, bad.named().contains_key(change), PATIENCE)
    }

    /// Asks the engine to begin the next full round behind main without waiting out `apart_ms`, and says which head it will begin on.
    fn round_now(&self) -> Result<Said, Fault> {
        if self.project.tests_behind == TestsBehind::Own {
            return Err(Fault(format!("{} runs its own tests behind main ({})", self.project.name, behind::OWN)));
        }
        (self.follow)()?;
        let rows = self.log.after(0, usize::MAX)?;
        let mut builds = fleetd_land::joined::Builds::default();
        builds.read(&rows);
        let newest = rows.iter().rev().find_map(|e| match &e.event {
            Event::Landed(l) => Some(l.place.commit.clone()),
            _ => None,
        });
        let last_listed = rows.iter().rev().find_map(|e| match &e.event {
            Event::Listed { place, .. } => Some(place.commit.clone()),
            _ => None,
        });
        self.tell.send(Order::Round).map_err(|_| Fault("the engine has ended".into()))?;
        let line = match newest {
            Some(head) if last_listed.as_ref() == Some(&head) => {
                format!("round asked for {}: main at {head} is already listed; the next head will begin its round without waiting", self.project.name)
            }
            Some(head) if builds.good(&head) => {
                format!("round asked for {}: the round will begin on {head}", self.project.name)
            }
            Some(head) => {
                format!("round asked for {}: the round will begin on {head} once its type check passes", self.project.name)
            }
            None => {
                format!("round asked for {}: nothing has landed on {} yet", self.project.name, self.project.trunk)
            }
        };
        Ok(Said { done: true, lines: vec![line] })
    }
}

/// Where a landing put the name of a project registered here into a file the public copy ships, for its author: the
/// public release may stop on it. The release's own judge says so (scripts/public-release names, as main had it
/// before), on this machine, once the change is in and in the thread of its own order: it holds up this answer and
/// no other landing, and no name is in it.
fn private_names(home: &Path, store: &Path, l: &Landed, checkout: &dyn Fn() -> Result<PathBuf, String>) -> Vec<String> {
    let show = |commit: &Oid, path: &str| Some(super::git::run(store, &["show", &format!("{commit}:{path}")], PREVIEW_LOOK, &[])).filter(super::git::Ran::ok).map(|r| r.out);
    let Some(manifest) = show(&l.place.commit, MANIFEST_PATH) else { return Vec::new() }; // no public copy is made of it
    let judged = || -> Result<Vec<String>, String> {
        let manifest = ExportManifest::parse(&manifest).map_err(|_| format!("{MANIFEST_PATH} does not parse"))?;
        let paths: Vec<String> = l.touched.paths.iter().cloned().collect();
        let kept = decide_manifest(&manifest, &paths, &[], &[]).0;
        // A file that another one stands in for does not ship, and that other one does.
        let ships = |p: &String| manifest.replace.iter().find(|r| r.from == *p || r.path == *p).map_or_else(|| kept.get(p).is_some_and(|k| k.0), |r| r.from == *p);
        let shipped = paths.iter().filter(|p| ships(p)).cloned().collect::<Vec<_>>().join("\0");
        if shipped.is_empty() {
            return Ok(Vec::new());
        }
        let judge = show(&l.place.parent, "scripts/public-release").ok_or("main had no scripts/public-release")?;
        let script = home.join(desk::DIR).join("names-judge");
        fleetd_infra::fs::replace_atomic(&script, judge.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
        let mut cmd = std::process::Command::new("python3");
        cmd.arg("-I").arg(&script).arg("--repo").arg(checkout()?).arg("--seats").arg(home.join("_global/fleetd-front/seats"));
        cmd.arg("names").arg(store).args([l.place.parent.as_str(), l.place.commit.as_str()]);
        let ran = child::capped_and_ended(&mut cmd, Some(shipped.as_bytes()), NAMES_LOOK, 1 << 20).map_err(|e| e.to_string())?;
        // What it printed of a fault stays here: it could hold a name.
        let ended = ran.code().map_or_else(|| format!("no answer in {} s", NAMES_LOOK.as_secs()), |code| format!("the judge ended {code}"));
        if ran.ok() { Ok(ran.out_text().lines().map(|at| format!("{at}: a private project's name stands here; the public release may stop on it")).collect()) } else { Err(ended) }
    };
    judged().unwrap_or_else(|why| vec![format!("private projects' names not looked at: {why}")])
}

/// Local warm-room type-check outputs for the first matching commit (`<commit>.types.<n>.txt`), newest first.
fn room_types_words(dir: &Path, commits: &[&Oid]) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() }; // fail-open-allow: missing or unreadable room dir means no warning notice
    let mut found: Vec<(usize, std::time::SystemTime, u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((commit, tail)) = name.strip_suffix(".txt").and_then(|s| s.split_once(".types.")) else { continue };
        let Ok(seq) = tail.parse::<u64>() else { continue };
        let Some(rank) = commits.iter().position(|c| c.as_str() == commit) else { continue };
        let mtime = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH); // fail-open-allow: tie-break only
        found.push((rank, mtime, seq, entry.path()));
    }
    let Some(best_rank) = found.iter().map(|(r, _, _, _)| *r).min() else { return Vec::new() };
    found.retain(|(r, _, _, _)| *r == best_rank);
    found.sort_by_key(|(_, t, s, _)| (std::cmp::Reverse(*t), std::cmp::Reverse(*s)));
    found.into_iter().filter_map(|(_, _, _, p)| std::fs::read_to_string(p).ok()).collect() // fail-open-allow: unreadable room file means no warning notice
}

/// Up to 3 deduplicated `warning: FILE:LINE <words>` lines from `said` whose file matches `touched`.
fn touched_warnings(said: &str, touched: &BTreeSet<String>, out: &mut Vec<String>) {
    let touches = |file: &str| touched.iter().any(|p| p.strip_suffix(file).is_some_and(|before| before.is_empty() || before.ends_with('/')));
    let mut pending = None::<&str>;
    for raw in said.lines() {
        let line = raw.trim();
        let prev = pending.take();
        let found = if let Some(msg) = prev.filter(|_| line.starts_with("-->")) {
            line.strip_prefix("-->").and_then(|s| s.split_whitespace().next()).and_then(lints::named_file).map(|(f, n)| (f, n, msg))
        } else if let Some((head, msg)) = line.split_once(": warning:") {
            lints::named_file(head.trim()).map(|(f, n)| (f, n, msg.trim()))
        } else {
            if let Some(msg) = line.strip_prefix("warning:").map(str::trim).filter(|m| !m.is_empty() && !m.starts_with('`')) {
                pending = Some(msg);
            }
            None
        };
        let Some((file, Some(num), msg)) = found else { continue };
        if msg.is_empty() || !touches(file) {
            continue;
        }
        let msg: String = msg.chars().take(160).collect();
        let one = format!("warning: {file}:{num} {msg}");
        if !out.contains(&one) {
            out.push(one);
            if out.len() == 3 {
                break;
            }
        }
    }
}

/// Why a named change can not go out now: the engine's second row of one name ([fleetd_land::engine], `way_out`) carries the
/// reason in place of the words it was named with.
fn cannot_go<'a>(rows: &'a [Entry], change: &ChangeId) -> Option<&'a str> {
    let mut named = rows.iter().filter_map(|e| match &e.event {
        Event::Stays { change: c, since_ms, why, .. } if c == change => Some((*since_ms, why.as_str())),
        _ => None,
    });
    let mut first = named.next()?;
    named.find_map(|next| {
        let told = next.0 == first.0 && next.1 != first.1;
        first = next;
        told.then_some(next.1)
    })
}

/// Waits for the row that says an undo came to something: the change is out, or the engine took the name up. Whether `accepted`
/// is that it was before this wait began.
fn wait_out(log: &Rows, orders: &Path, change: &ChangeId, from: u64, mut accepted: bool, patience: Duration) -> Result<Said, Fault> {
    let from_then = Instant::now();
    // Bound by the patience alone: an engine that never writes a row for this name would else hold one order worker until the process stops.
    while from_then.elapsed() < patience {
        let new = log.after(from, usize::MAX)?;
        for e in &new {
            match &e.event {
                Event::TakenOut { change: c, commit, .. } if c == change => {
                    let with = desk::went_with(&new, change, commit);
                    let after = log.after(from, usize::MAX)?;
                    let back = words::brought_back(&after, commit);
                    let held_rf = desk::undo_held_read_first(&after, commit).then(|| words::UNDO_READ_FIRST.to_owned());
                    let lane = new.iter().filter(|r| r.seq < e.seq).filter_map(|r| match &r.event {
                        Event::TakenOut { change: l, commit: l_out, because, .. }
                            if engine::went_with_its_lane(because) == Some(&c.0)
                                && lane_stayed_out(&after, r.seq, l, l_out, &c.0)
                                && !out_settled(&after, e.seq, l, l_out) =>
                        {
                            Some(format!("with it went {} by {l_out}, a later landing of its lane; its author is told", l.0))
                        }
                        _ => None,
                    });
                    return Ok(Said {
                        done: true,
                        lines: std::iter::once(format!("out of main: {} by {commit}", c.0))
                            .chain(lane)
                            .chain(back)
                            .chain(held_rf)
                            .chain(words::say_with(&with))
                            .collect(),
                    });
                }
                Event::Stays { change: c, .. } if c == change => accepted = true,
                _ => {}
            }
        }
        if let Some(why) = cannot_go(&new, change) {
            return Ok(Said { done: false, lines: vec![
                format!("not out: {}: {why}", change.0),
                format!("next: it is asked again by itself. If later changes stand on it, undo those first; to leave it on main: fleet land undo --withdraw {}", change.0),
            ] });
        }
        if orders.join(STOP).exists() {
            return Err(Fault(format!("{} is not out yet and this process stops", change.0)));
        }
        std::thread::sleep(LOOK);
    }
    if !accepted {
        return Err(Fault(format!("{} is not out, and the engine has written no row of its undo in {} s. Next: fleet land heads shows whether it goes on; ask again if not", change.0, patience.as_secs())));
    }
    Err(Fault(format!("{} is not out yet; the engine goes on with it", change.0)))
}

fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

/// Formats up to `JOBS_SHOWN` newest answered runs for `test` through `upto`, grouped by verdict (failed before passed)
/// with job and box only — never synthetic comparison commits that exist in nobody's checkout.
fn format_jobs(rows: &[Entry], test: &TestId, upto: u64, failed: &str, passed: &str) -> String {
    let mut seen: Vec<(bool, String)> = Vec::new();
    let push = |seen: &mut Vec<(bool, String)>, is_failed: bool, job: &str, runner: &str| {
        let place = match (job.trim(), runner.trim()) {
            ("", "") => return,
            (j, "") => j.to_owned(),
            ("", r) => format!("on {r}"),
            (j, r) => format!("{j} on {r}"),
        };
        let key = (is_failed, place);
        if !seen.contains(&key) {
            seen.push(key);
        }
    };
    for e in rows.iter().rev().filter(|e| e.seq <= upto) {
        match &e.event {
            Event::Answered(p) if p.check == Check::Test(test.clone()) => match p.answer {
                Answer::Failed => push(&mut seen, true, &p.job, &p.runner),
                Answer::Passed => push(&mut seen, false, &p.job, &p.runner),
                Answer::NotAnswered(_) => continue,
            },
            Event::PassedBatch(b) if b.tests.iter().any(|item| item.test == *test) => {
                push(&mut seen, false, &b.job, &b.runner);
            }
            _ => continue,
        }
        if seen.len() == JOBS_SHOWN {
            break;
        }
    }
    let mut reds: Vec<String> = Vec::new();
    let mut greens: Vec<String> = Vec::new();
    for (is_failed, place) in seen.into_iter().rev() {
        if is_failed {
            reds.push(place);
        } else {
            greens.push(place);
        }
    }
    let mut parts = Vec::with_capacity(2);
    if !reds.is_empty() {
        parts.push(format!("{failed} in {}", join_and(&reds)));
    }
    if !greens.is_empty() {
        parts.push(format!("{passed} in {}", join_and(&greens)));
    }
    parts.join("; ")
}

// What the tests of this file set up alike.
#[cfg(test)]
mod test_bed {
    use super::*;
    use fleetd_land::kinds::Place;

    /// A folder of one test: empty when it begins, gone when it ends.
    pub(super) struct Scratch(PathBuf);
    impl std::ops::Deref for Scratch {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf { &self.0 }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    pub(super) fn scratch(name: &str) -> Scratch {
        let at = std::env::temp_dir().join(format!("g5-stand-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&at);
        std::fs::create_dir_all(&at).unwrap();
        Scratch(at)
    }

    /// git as a seat with no settings of its own; what it printed, trimmed.
    pub(super) fn git_at(at: &Path, args: &[&str]) -> String {
        let ran = Command::new("git").arg("-C").arg(at).args(["-c", "user.name=ann", "-c", "user.email=ann@localhost"]).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(ran.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&ran.stderr));
        String::from_utf8_lossy(&ran.stdout).trim().to_owned()
    }

    /// Adds and commits all that stands in `at`; the commit.
    pub(super) fn commit_all(at: &Path, message: &str) -> String {
        git_at(at, &["add", "-A"]);
        git_at(at, &["commit", "-qm", message]);
        git_at(at, &["rev-parse", "HEAD"])
    }

    pub(super) fn script(at: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(at, body).unwrap();
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub(super) fn oid(n: u64) -> Oid { Oid::try_from(format!("{:040x}", n + 1)).unwrap() }
    pub(super) fn same_oid(digit: &str) -> Oid { Oid::try_from(digit.repeat(40)).unwrap() }
    /// A place whose commit, tree and parent are one.
    pub(super) fn place(at: &Oid) -> Place { Place { commit: at.clone(), tree: at.clone(), parent: at.clone() } }

    /// A change of ann's in project p, asked at 1 and standing on its own base.
    pub(super) fn change(id: &str, tip: &Oid) -> Change {
        Change { id: ChangeId(id.into()), project: "p".into(), author: "ann".into(), author_family: "claude".into(), tip: tip.clone(), base: tip.clone(),
            asked_at_ms: 1, read: None, through: None, message: None, because: None, request: None, read_first: false, reader: None }
    }

    /// The row of a project that says nothing but its url; `over` says more.
    pub(super) fn project_row(url: &str) -> serde_json::Value {
        serde_json::json!({"url": url, "trunk": "main", "secrets": [], "types": [], "test": [], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1})
    }
    pub(super) fn toy_project(over: serde_json::Value) -> Project {
        let mut row = project_row("/x");
        row["name"] = "toy".into();
        row.as_object_mut().unwrap().extend(over.as_object().unwrap().clone());
        serde_json::from_value(row).unwrap()
    }

    pub(super) fn toy_out(only_asked: bool) -> take_out::Settings {
        serde_json::from_value(serde_json::json!({"red_runs": 1, "green_runs": 1, "cure_runs": 1, "each_at_once": 1, "commits_a_round": 1, "ask_again": 1, "guilty_a_red": 1, "out_an_hour": 5, "core_ms_a_red": 1, "wall_ms": 1, "only_asked": only_asked})).unwrap()
    }

    pub(super) fn all(log: &Rows) -> Vec<Entry> { log.after(0, usize::MAX).unwrap() }
    pub(super) fn last_seq(log: &Rows) -> u64 { all(log).last().unwrap().seq }
    pub(super) fn beat(part: &str, did: String) -> Event { Event::Beat { tally: None, part: part.into(), round: 0, did, ended: None } }
    pub(super) fn took_out(change: &str, commit: Oid, because: Because) -> Event {
        Event::TakenOut { change: ChangeId(change.into()), commit, because, reds: vec![] }
    }
    pub(super) fn by_the_system(why: &str) -> Because { Because::Word { by: "the landing system".into(), why: why.into() } }
    pub(super) fn falls_with_bad_a() -> Because { by_the_system("it stands on bad_a, which goes out: Test(t)") }
    pub(super) fn by_op() -> Because { Because::Word { by: "op".into(), why: "bad".into() } }

    pub(super) fn heard_at(at: &Path) -> Heard {
        serde_json::from_slice(&std::fs::read(at).unwrap_or_else(|e| panic!("{} must have been said: {e}", at.display()))).unwrap()
    }
    /// Every answer and ask written into `orders`, by the name of its file.
    pub(super) fn saids_in(orders: &Path) -> Vec<(String, Heard)> {
        std::fs::read_dir(orders).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "said"))
            .map(|p| (p.file_stem().unwrap().to_string_lossy().into_owned(), heard_at(&p))).collect()
    }

    /// A clerk with no fab, no rooms and no trees; `$say` takes each line it says.
    macro_rules! clerk {
        ($clerk:ident, $home:expr, $store:expr, $orders:expr, $log:expr, $project:expr, $out:expr, $say:expr) => {
            let desk = Desk::new($home);
            let (tell, _hear) = channel();
            let parts = |_: &Project, _: &Path, _: Arc<Rows>| -> Result<Arc<dyn Enter>, Fault> { Err(Fault("unused".into())) };
            let (words, follow, tries) = (|_: &Proof| None, || Ok(()), |_: &Oid, _: &Path| Err(Fault("unused".into())));
            let $clerk = Clerk { home: $home, fab: Path::new("no-fab-here"), project: $project, desk: &desk, parts: &parts, words: &words, log: $log, store: $store,
                rooms: None, orders: $orders, tell, say: $say, follow: &follow, hands: Mutex::default(), seen: Mutex::default(),
                reds: Mutex::new(RedSaid::open($orders)), trees: &NoTrees, out: $out, tries: &tries, given_up: Mutex::default(), waiting_back: Mutex::default() };
        };
    }
    pub(super) use clerk;

    pub(super) struct NoTrees;
    impl Trees for NoTrees {
        fn place(&self, c: &Oid) -> Result<Place, Fault> { Ok(place(c)) }
        fn without(&self, h: &Place, _: &[&Landed]) -> Result<fleetd_land::take_out::Made, Fault> { Ok(fleetd_land::take_out::Made::Place(h.clone())) }
        fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> { Ok(None) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::test_bed::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn tests_on_commit_names_the_job_none_or_not_known() {
        let root = scratch("tests-on-commit");
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let tip = "0".repeat(39) + "1";
        // A fake fab that answers `job list --limit 200 --compact --json` with the jobs it is told to hold.
        let fake = root.join("fab");
        let jobs = serde_json::json!({"jobs": [
            {"job_id": "job_old", "tip": "f".repeat(40), "state": "SUCCEEDED", "command": "cargo test old", "created_ms": 1},
            {"job_id": "job_named", "tip": tip, "state": "RUNNING", "command": ["bash", "-c", "cargo test --manifest-path rust/Cargo.toml -p fleetd-gates -p fleetd-land --lib and more beyond sixty"], "created_ms": 2},
            {"job_id": "job_lane", "tip": "a".repeat(40), "state": "FAILED", "command": ["cargo", "test"], "created_ms": 3, "serves": {"lane": "lane/x"}},
            {"job_id": "job_look", "tip": tip, "state": "SUCCEEDED", "command": ["cargo", "clippy"], "created_ms": 4, "serves": {"lane": "lane/x"}},
        ]});
        script(&fake, &format!("#!/bin/sh\nprintf '%s' '{}'\n", jobs));
        // The job whose tip is this commit, named with its state and its command cut to 60 characters.
        let named = tests_on_commit(&fake, &store, &[tip.as_str()], "lane/x");
        assert!(named.starts_with("tests on this commit: job_named (RUNNING), cargo test "), "{named}");
        assert_eq!(named.chars().count(), "tests on this commit: ".chars().count() + "job_named (RUNNING), ".chars().count() + 60, "{named}");
        // Only an older commit of the lane was tested: that job, and on which commit.
        let older = tests_on_commit(&fake, &store, &["e".repeat(40).as_str()], "lane/x");
        assert_eq!(older, "tests on this commit: none, but on aaaaaaaaaaaa of this lane job_lane (FAILED), cargo test");
        // No job of this commit: it says in words that there is none.
        let none = tests_on_commit(&fake, &store, &["e".repeat(40).as_str()], "lane/y");
        assert_eq!(none, "tests on this commit: none found in fab", "{none}");
        // A list cut at the limit reaches back only so far: a job of an older time is outside the look, not missing.
        let cut = root.join("fab-cut");
        let many: Vec<serde_json::Value> = (0..JOB_LIMIT)
            .map(|i| serde_json::json!({"job_id": format!("job_cut_{i}"), "tip": format!("{i:040x}"), "state": "SUCCEEDED", "command": "cargo test", "created_ms": 1_798_500_000_000 + i}))
            .collect();
        script(&cut, &format!("#!/bin/sh\nprintf '%s' '{}'", serde_json::json!({"jobs": many})));
        let cut_said = tests_on_commit(&cut, &store, &["e".repeat(40).as_str()], "lane/x");
        assert!(cut_said == format!("tests on this commit: not found among the newest {JOB_LIMIT} jobs (back to {})", pacific(1_798_500_000_000)), "{cut_said}");
        // fab that cannot be run at all: it is not known, and the ask still goes out.
        let missing = root.join("no-fab-here");
        let unknown = tests_on_commit(&missing, &store, &[tip.as_str()], "lane/x");
        assert_eq!(unknown, "tests on this commit: not known", "{unknown}");
        let refuses = root.join("fab-refuses");
        script(&refuses, "#!/bin/sh\nexit 2\n");
        let refused = tests_on_commit(&refuses, &store, &[tip.as_str()], "lane/x");
        assert_eq!(refused, "tests on this commit: not known", "{refused}");
    }

    #[test]
    fn the_ask_for_a_reading_begins_with_the_command_that_shows_the_whole_change() {
        let root = scratch("look-of");
        let home = root.join("home");
        // A repository of its own, as another project's is: the landing file names it under "unread"."repo".
        let repo = root.join("mains").join("toy.git");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| git_at(&repo, args);
        git(&["init", "-q", "-b", "main"]);
        let head = || Oid::try_from(git(&["rev-parse", "HEAD"])).unwrap();
        std::fs::write(repo.join("a"), "one\n").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-q", "-m", "first"]);
        let base = head();
        // The lane: TWO commits, each with its own file.
        std::fs::write(repo.join("b"), "two\n").unwrap();
        git(&["add", "b"]);
        git(&["commit", "-q", "-m", "second"]);
        std::fs::write(repo.join("c"), "three\n").unwrap();
        git(&["add", "c"]);
        git(&["commit", "-q", "-m", "third"]);
        let tip = head();
        assert_ne!(base, tip, "the lane is two commits: {base} {tip}");
        let landing = home.join(desk::DIR);
        std::fs::create_dir_all(&landing).unwrap();
        let unread = |repo: &Path| serde_json::json!({"repo": repo, "main": "main", "since_ms": 0, "first": [], "last": [],
            "families": [], "wide": 1, "hold_ms": 0, "due_ms": 0, "at_once": 1, "fill_ms": 0});
        std::fs::write(landing.join("toy.json"), serde_json::json!({"project": {"name": "toy", "url": "/nowhere", "trunk": "main", "secrets": []}, "unread": unread(&repo)}).to_string()).unwrap();

        // The command as it stands, run as it stands: it prints the files of BOTH commits, not the tip alone.
        let said = look_of(&home, "toy", &base, &tip, &tip);
        let argv: Vec<&str> = said.split_whitespace().collect();
        let named = repo.display().to_string();
        let after = format!("{base}..{tip}");
        let at_cmd = argv.iter().position(|w| *w == "-C").expect("the ask names a repository with -C: {said}");
        assert_eq!(argv[..at_cmd], ["look:", "git"], "{said}");
        assert_eq!(argv[at_cmd + 1], named.as_str(), "{said}");
        assert!(argv[at_cmd + 2..].contains(&after.as_str()), "{said}");
        let ran = Command::new("git").arg("-C").args(&argv[at_cmd + 1..at_cmd + 4]).output().unwrap();
        assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
        let diff = String::from_utf8_lossy(&ran.stdout);
        assert!(diff.contains("+++") && diff.contains("b") && diff.contains("c") && !diff.contains("/a"), "the whole change, not the tip: {diff}");
        assert!(said.contains(&format!("{after} (2 commits, 2 files changed, 2 insertions(+))")), "{said}");
        assert!(said.ends_with(&format!("; then say: fleet land read {tip} WORDS")), "{said}");

        // Post-land non-fast-forward merge where main moved ahead after the lane branched:
        // diff must compare parent..merge (not parent..lane_tip, which reverses main's commits),
        // while `fleet land read` must still name lane_tip (never the merge commit).
        git(&["checkout", "-q", "-b", "lane-branch", tip.as_str()]);
        git(&["checkout", "-q", "main"]);
        git(&["reset", "-q", "--hard", base.as_str()]);
        std::fs::write(repo.join("main_only"), "from main\n").unwrap();
        git(&["add", "main_only"]);
        git(&["commit", "-q", "-m", "main moved ahead"]);
        let main_parent = head();
        git(&["merge", "-q", "--no-ff", "-m", "merge lane-branch", "lane-branch"]);
        let merge_commit = head();
        let merged = look_of(&home, "toy", &main_parent, &merge_commit, &tip);
        assert!(merged.contains(&format!("diff {main_parent}..{merge_commit} (2 commits, 2 files changed, 2 insertions(+))")),
            "post-land look must diff parent..merge without reversing main_only: {merged}");
        assert!(merged.ends_with(&format!("; then say: fleet land read {tip} WORDS")),
            "post-land look must stamp the lane tip, never the merge commit: {merged}");
        assert!(!merged.ends_with(&format!("fleet land read {merge_commit} WORDS")), "{merged}");

        let stale = root.join("mains").join("stale.git");
        std::fs::create_dir_all(&stale).unwrap();
        let stale_git = |args: &[&str]| git_at(&stale, args);
        stale_git(&["init", "-q", "-b", "main"]);
        stale_git(&["commit", "-q", "--allow-empty", "-m", "an older checkout"]);
        let store = home.join(desk::DIR).join("toy");
        std::fs::create_dir_all(&store).unwrap();
        let bring = |args: &[&str]| git_at(&store, args);
        bring(&["init", "-q", "--bare"]);
        bring(&["fetch", "-q", repo.to_str().unwrap(), "+refs/heads/*:refs/heads/*"]);
        // The landing file names the working copy that has not fetched, as one of seconds ago does.
        std::fs::write(landing.join("toy.json"), serde_json::json!({"project": {"name": "toy", "url": "/nowhere", "trunk": "main", "secrets": []}, "unread": unread(&stale)}).to_string()).unwrap();
        let only_store = look_of(&home, "toy", &main_parent, &merge_commit, &tip);
        assert!(only_store.contains(&format!("-C {} diff {main_parent}..{merge_commit}", store.display())),
            "the ask must name the store's folder when the working copy holds neither commit: {only_store}");
        assert!(only_store.ends_with(&format!("; then say: fleet land read {tip} WORDS")), "{only_store}");
        // Neither holds it: the words of today, and they name the folder that was asked.
        let absent = same_oid("d");
        let nowhere = look_of(&home, "toy", &main_parent, &absent, &absent);
        assert!(nowhere == format!("look: not measured ({} holds no {absent}); then say: fleet land read {absent} WORDS",
            stale.display()), "{nowhere}");
        // No repository named and no store either: the same words of today, and the ask still goes out.
        let no_home = root.join("no-home");
        let unnamed = look_of(&no_home, "toy", &base, &tip, &tip);
        assert!(unnamed == format!("look: not measured (no repository named); then say: fleet land read {tip} WORDS"), "{unnamed}");
    }

    /// danger: refusal: the words of a reading are words, never another order of this shell
    #[test]
    fn read_with_a_flag_as_its_words_is_usage_and_not_a_yes() {
        let words = ["read", "shop", "0".repeat(40).as_str(), "--no", "it loses a row"].map(str::to_owned);
        assert_eq!(cli(&words), 2, "a flag among the words is usage, not a reading of {words:?}");
        let mut later = words;
        later.swap(3, 4);
        assert_eq!(cli(&later), 2, "a flag after words is not a yes either");
    }

    /// danger: refusal: a default stands in place of a number that a project's own file says
    #[test]
    fn a_file_that_says_every_number_gives_the_settings_it_says() {
        // Every number that has a default, each one unlike it.
        fn unlike(value: &mut serde_json::Value, n: &mut u64) {
            match value {
                serde_json::Value::Object(o) => o.values_mut().for_each(|v| unlike(v, n)),
                v => {
                    *n += 1;
                    *v = (*n).into();
                }
            }
        }
        let home = Path::new("/nobody");
        let mut doc = numbers(0);
        unlike(&mut doc, &mut 0);
        doc["project"] = serde_json::json!({"name": "shop", "url": "/shop.git", "trunk": "main", "secrets": [], "types": ["t"], "test": ["x"], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1});
        doc["log"] = serde_json::json!(desk::log_of(home, "shop"));
        doc["fab"] = "/fab".into();
        let as_written: Kept = serde_json::from_value(doc.clone()).unwrap();
        let mut got = kept_from(home, home, "shop", Path::new("/shop.json"), Some(doc.to_string().as_bytes()), Err("unread")).unwrap();
        got.said = String::new();
        assert_eq!(format!("{got:?}"), format!("{as_written:?}"));
        // A file that leaves apart_ms out runs with the same half minute as no file at all.
        let mut missing = doc.clone();
        missing["engine"]["out"].as_object_mut().unwrap().remove("apart_ms");
        let got = kept_from(home, home, "shop", Path::new("/shop.json"), Some(missing.to_string().as_bytes()), Err("unread")).unwrap();
        assert_eq!(got.engine.out.apart_ms, 30_000);
    }

    #[test]
    fn the_read_after_book_takes_a_familys_word_from_the_seat_record() {
        let home = scratch("family");
        let seats = home.join("_global/fleetd-front/seats");
        std::fs::create_dir_all(&seats).unwrap();
        for (seat, record) in [
            ("agy-x", serde_json::json!({"family": "gemini-agy", "model": "claude-opus-5-6"})),
            ("agy-y", serde_json::json!({"family": "gemini-agy", "model": "gemini-4"})),
            ("qwen-z", serde_json::json!({"family": "qwen4", "model": "qwen4-35b"})),
            ("new-one", serde_json::json!({"family": "deepseek", "model": "deepseek-v4"})),
        ] {
            std::fs::write(seats.join(format!("{seat}.json")), record.to_string()).unwrap();
        }
        let list = |words: serde_json::Value| -> unread::Settings {
            serde_json::from_value(serde_json::json!({"repo": home.as_path(), "main": "m", "since_ms": 0, "first": [], "last": [], "families": words, "wide": 9, "hold_ms": 1, "due_ms": 1, "at_once": 1, "fill_ms": 1})).unwrap()
        };
        let mut s = list(serde_json::json!([["agy", "gemini"], ["qwen", "qwen"]]));
        records_in_front(&mut s, &home);
        // The model of the record decides where it is a Claude, the record's word where the list has none, else the list.
        let got = ["agy-x", "agy-y", "qwen-z", "new-one", "nobody"].map(|seat| s.family(seat).map(str::to_owned));
        assert_eq!(got, [Some("claude".into()), Some("gemini".into()), Some("qwen".into()), Some("deepseek".into()), None]);
    }

    /// danger: false-green: a take-out or stays row emits synthetic comparison SHAs that exist in nobody's checkout
    #[test]
    fn format_jobs_groups_by_verdict_names_only_jobs_and_never_emits_comparison_shas() {
        let test = TestId::try_from(["shop", "suite", "one"].map(String::from)).unwrap();
        let other = TestId::try_from(["shop", "suite", "other"].map(String::from)).unwrap();
        let oid = |hex: &str| Oid::try_from(format!("{hex:0<40}")).unwrap();
        let red_sha = oid("1402754354abcdef");
        let green_sha = oid("9a39775766abcdef");
        let tree_sha = oid("deadbeef12345678");
        let parent_sha = oid("cafebabe87654321");
        let proof = |t: &TestId, commit: &Oid, answer: Answer, job: &str, runner: &str| {
            Event::Answered(Proof {
                check: Check::Test(t.clone()),
                place: fleetd_land::kinds::Place { commit: commit.clone(), tree: tree_sha.clone(), parent: parent_sha.clone() },
                answer,
                inputs: None,
                runner: runner.into(),
                job: job.into(),
                started_ms: 0,
                ended_ms: 0,
                core_ms: 1,
            tests_ms: 0 })
        };
        let rows = vec![
            Entry::new(1, 1, proof(&test, &red_sha, Answer::Failed, "job_A", "box-a")),
            Entry::new(2, 2, proof(&test, &red_sha, Answer::Failed, "job_B", "box-b")),
            Entry::new(3, 3, proof(&test, &green_sha, Answer::Passed, "job_C", "box-c")),
            Entry::new(4, 4, Event::PassedBatch(fleetd_land::log::PassedBatch {
                place: fleetd_land::kinds::Place { commit: green_sha.clone(), tree: tree_sha.clone(), parent: parent_sha.clone() },
                runner: "box-d".into(),
                job: "job_D".into(),
                started_ms: 0,
                ended_ms: 0,
                core_ms: 1,
                tests: vec![fleetd_land::log::PassedTest { test: test.clone(), inputs: None, core_ms: None }],
            })),
            // Duplicate of seq 4 must not double-count, unrelated test and seq > upto must be ignored.
            Entry::new(5, 5, proof(&test, &green_sha, Answer::Passed, "job_D", "box-d")),
            Entry::new(6, 6, proof(&other, &red_sha, Answer::Failed, "job_X", "box-x")),
            Entry::new(7, 7, proof(&test, &red_sha, Answer::Failed, "job_LATE", "box-z")),
        ];

        let line = format_jobs(&rows, &test, 6, "red with it", "green without it");
        assert_eq!(line, "red with it in job_A on box-a and job_B on box-b; green without it in job_C on box-c and job_D on box-d");
        for forbidden in ["14027543", "9a397757", "deadbeef", "cafebabe", "job_X", "job_LATE"] {
            assert!(!line.contains(forbidden), "must not contain {forbidden}: {line}");
        }

        // Shaky caller has no guilty change: says "red in ...", never "red with it".
        let shaky = format_jobs(&rows, &test, 3, "red", "green when asked again");
        assert_eq!(shaky, "red in job_A on box-a and job_B on box-b; green when asked again in job_C on box-c");
        assert!(!shaky.contains("red with it"), "{shaky}");

        // Three runs in one verdict use comma + " and "; empty runner omits " on ".
        let three = vec![
            Entry::new(1, 1, proof(&test, &red_sha, Answer::Failed, "job_1", "box-a")),
            Entry::new(2, 2, proof(&test, &red_sha, Answer::Failed, "job_2", "box-b")),
            Entry::new(3, 3, proof(&test, &red_sha, Answer::Failed, "job_3", "")),
        ];
        assert_eq!(format_jobs(&three, &test, 3, "red with it", "green without it"), "red with it in job_1 on box-a, job_2 on box-b and job_3");

        // Empty log yields empty string (caller falls back cleanly without dangling punctuation).
        assert_eq!(format_jobs(&[], &test, 10, "red with it", "green without it"), "");
    }

    /// danger: refusal: the start's own words said "owner veto + first-rank read (door stays read_first)" and every number on one line
    #[test]
    fn the_start_says_what_is_flagged_in_plain_words_and_one_line_a_part() {
        let project = |dangers: serde_json::Value, mode: &str| {
            toy_project(serde_json::json!({"dangers": dangers, "dangers_mode": mode}))
        };
        let flagged = project(serde_json::json!({"one_way_migration": ["db/**"], "guard": ["guard.py", "hooks/**"]}), "flag");
        assert_eq!(read_first_line(&flagged), "changes under one_way_migration (1 path), guard (2 paths) land flagged unread: another family's reader is asked first, and the owner can veto; changes to the landing door itself always wait for a read");
        let held = project(serde_json::json!({"guard": ["guard.py"]}), "read_first");
        assert_eq!(read_first_line(&held), "changes under guard (1 path) wait for another family to read them first");
        let none = project(serde_json::json!({}), "flag");
        assert_eq!(read_first_line(&none), "!!!! has NO danger rules: every change enters unread");
        let said = r#"{"door":{"check_ms":1},"engine":{"look_ms":2,"out":{"apart_ms":3}},"log":"/x.jsonl"}"#;
        assert_eq!(runs_with(said), [
            "runs with: door check_ms=1",
            "runs with: engine look_ms=2",
            "runs with: engine.out {\"apart_ms\":3}",
            "runs with: log /x.jsonl",
        ]);
        assert_eq!(runs_with("not json"), ["runs with: not json"]);
    }
    use std::sync::Barrier;
    use std::thread::ThreadId;

    #[test]
    fn order_pool_reuses_warm_threads_across_sequential_burst() {
        let seen = Mutex::new(HashSet::<ThreadId>::new());
        let done = AtomicUsize::new(0);
        let pool = OrderPool::new(MAX_ORDER_WORKERS, |tx: Sender<()>| {
            seen.lock().unwrap().insert(std::thread::current().id());
            done.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });
        let (tx, rx) = channel();

        std::thread::scope(|s| {
            let pool = &pool;
            for _ in 0..50usize {
                pool.submit(s, tx.clone());
                rx.recv().expect("sequential job completed");
                // An order that comes before its worker has gone back to wait starts one more thread, and may.
                let mut state = pool.state.lock().unwrap();
                while state.idle < state.workers {
                    state = pool.idle_cvar.wait(state).unwrap();
                }
            }
            pool.close();
        });

        assert_eq!(done.load(Ordering::SeqCst), 50);
        let distinct = seen.lock().unwrap().len();
        assert!(distinct <= 4, "expected warm thread reuse across 50 sequential orders, got {distinct} distinct threads");
    }

    #[test]
    fn order_pool_runs_concurrent_blocking_jobs_without_deadlock() {
        // Phase 1: warm up 1 idle worker, wait deterministically until it enters wait() (idle == 1),
        // then immediately submit 8 jobs synchronizing on a Barrier(8).
        // Proves concurrent bursts spawn additional workers even when an idle worker has not yet woken.
        enum Phase1 {
            Warm(Sender<()>),
            Wait(Arc<Barrier>),
        }
        let passed = AtomicUsize::new(0);
        let pool = OrderPool::new(8, |job: Phase1| match job {
            Phase1::Warm(tx) => {
                let _ = tx.send(());
            }
            Phase1::Wait(barrier) => {
                barrier.wait();
                passed.fetch_add(1, Ordering::SeqCst);
            }
        });
        let (warm_tx, warm_rx) = channel();
        let barrier = Arc::new(Barrier::new(8));

        std::thread::scope(|s| {
            let pool = &pool;
            pool.submit(s, Phase1::Warm(warm_tx));
            warm_rx.recv().expect("warmup completed");
            {
                let mut state = pool.state.lock().unwrap();
                while state.idle < 1 {
                    state = pool.idle_cvar.wait(state).unwrap();
                }
            }

            for _ in 0..8 {
                pool.submit(s, Phase1::Wait(Arc::clone(&barrier)));
            }
            pool.close();
        });
        assert_eq!(passed.load(Ordering::SeqCst), 8);

        // Phase 2: cap enforcement — 16 jobs on a pool of max_workers = 4 reach peak == 4 and never exceed 4 threads.
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let total = AtomicUsize::new(0);
        let seen = Mutex::new(HashSet::<ThreadId>::new());
        let entered = Arc::new(Barrier::new(5));
        let release = Arc::new(Barrier::new(5));
        let capped = OrderPool::new(4, |hold: bool| {
            seen.lock().unwrap().insert(std::thread::current().id());
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            if hold {
                entered.wait();
                release.wait();
            }
            active.fetch_sub(1, Ordering::SeqCst);
            total.fetch_add(1, Ordering::SeqCst);
        });
        std::thread::scope(|s| {
            let capped = &capped;
            for _ in 0..4 {
                capped.submit(s, true);
            }
            entered.wait();
            for _ in 0..12 {
                capped.submit(s, false);
            }
            capped.close();
            release.wait();
        });
        assert_eq!(total.load(Ordering::SeqCst), 16);
        assert_eq!(peak.load(Ordering::SeqCst), 4);
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn order_pool_drains_queued_work_and_exits_cleanly_on_close() {
        let started = Arc::new(Barrier::new(3));
        let release = Arc::new(Barrier::new(3));
        let done = AtomicUsize::new(0);
        let pool = OrderPool::new(2, |block: bool| {
            if block {
                started.wait();
                release.wait();
            }
            done.fetch_add(1, Ordering::SeqCst);
        });

        std::thread::scope(|s| {
            let pool = &pool;
            for _ in 0..2 {
                pool.submit(s, true);
            }
            // Wait until both workers are busy so the next 10 jobs sit in the queue.
            started.wait();
            for _ in 0..10 {
                pool.submit(s, false);
            }
            // Close while 2 jobs are running and 10 are queued, then release the blockers.
            pool.close();
            release.wait();
        });

        assert_eq!(done.load(Ordering::SeqCst), 12);
    }

    #[test]
    fn order_pool_serves_undo_behind_more_than_64_waiting_enters() {
        const WAITING_ENTERS: usize = 72;
        let all_waiting = Arc::new(Barrier::new(WAITING_ENTERS + 1));
        let release_enters = Arc::new(Barrier::new(WAITING_ENTERS + 1));
        let (undo_tx, undo_rx) = channel();
        enum Kind {
            Enter,
            Undo,
        }
        let pool = OrderPool::new(MAX_ORDER_WORKERS, |kind: Kind| match kind {
            Kind::Enter => {
                all_waiting.wait();
                release_enters.wait();
            }
            Kind::Undo => {
                let _ = undo_tx.send(());
            }
        });

        std::thread::scope(|s| {
            let pool = &pool;
            for _ in 0..WAITING_ENTERS {
                pool.submit(s, Kind::Enter);
            }
            all_waiting.wait();
            // All 72 enters (> 64) are blocked; an undo must still get a worker immediately.
            pool.submit(s, Kind::Undo);
            undo_rx.recv().expect("undo must get a worker behind > 64 waiting enters");
            pool.close();
            release_enters.wait();
        });
    }

    #[test]
    fn an_answer_of_an_engine_older_than_a_word_says_so_and_never_asks_the_same_again() {
        let said = |line: &str| Said { done: false, lines: vec![format!("not done: a signed order does not read: {line}. Next: ask the same again")] };
        for (line, want) in [
            (
                "unknown variant `hand`, expected one of `enter`, `request`, `undo` at line 1 column 9",
                "the running engine is older than the word hand; it comes with the engine's next program. No claim was made. Coordinate with the author and wait for the engine upgrade to claim the cure.",
            ),
            ("unknown variant 'reread', expected one of `enter`, `read`", "the running engine is older than the word reread; it comes with the engine's next program"),
            ("missing field `ask` at line 1 column 13", "not done: a signed order does not read: missing field `ask` at line 1 column 13. Next: ask the same again"),
        ] {
            let got = older_engine(said(line));
            assert!(!got.done);
            assert_eq!(got.lines, [want], "{line}");
            if want.starts_with("the running engine") {
                assert!(!got.lines.join(" ").contains("ask the same again"), "{line} must not say to ask the same again, got {:?}", got.lines);
            }
        }
        // Even an exact diagnostic can be quoted in a successful answer or an unrelated failure.
        let diagnostic = said("unknown variant `hand`, expected one of `enter`, `read`").lines.remove(0);
        for (done, line) in [
            (true, diagnostic.clone()),
            (false, format!("not done: the test quoted {diagnostic}")),
            (false, "not done: a signed order does not read: unknown variant `hand`, expected one of `open`, `closed`".into()),
            (false, "not done: a signed order does not read: invalid value: unknown variant `hand`".into()),
        ] {
            let got = older_engine(Said { done, lines: vec![line.clone()] });
            assert_eq!(got.done, done);
            assert_eq!(got.lines, [line]);
        }
    }

    /// danger: reached-people: first_rank_unread read unread.jsonl twice (kept + counted_whole_ms), splitting a stale
    /// count from a post-append freshness stamp and scanning the record twice for nothing.
    #[test]
    fn first_rank_unread_reads_unread_record_once_for_count_and_freshness() {
        use std::io::Write as _;
        let root = scratch("first-rank-single-read");
        let home = root.join("home");
        let landing = home.join(desk::DIR);
        std::fs::create_dir_all(&landing).unwrap();
        let unread_cfg = serde_json::json!({
            "repo": root.join("repo"), "main": "main", "since_ms": 0, "first": [{"core": ["src/**"]}], "last": [],
            "families": [["ann", "a"], ["bob", "b"]], "wide": 1, "hold_ms": 0, "due_ms": 0, "at_once": 1, "fill_ms": 0
        });
        std::fs::write(landing.join("toy.json"), serde_json::json!({"project": {"name": "toy", "url": "/nowhere", "trunk": "main", "secrets": []}, "unread": unread_cfg}).to_string()).unwrap();
        let record = unread_book::of(&desk::log_of(&home, "toy"));
        let now = Wall.now_ms();
        {
            let mut f = std::fs::File::create(&record).unwrap();
            let pad = "p".repeat(1024);
            for i in 1..=260u64 {
                let row = unread::Row::Commit(unread::Commit {
                    id: Oid::try_from(format!("{i:040x}")).unwrap(),
                    parents: if i == 1 { vec![] } else { vec![Oid::try_from(format!("{:040x}", i - 1)).unwrap()] },
                    came_ms: now.saturating_sub(60_000) + i,
                    seat: "ann".into(),
                    subject: format!("commit {i} {pad}").into(),
                    written: 1_700_000_000 + i,
                    files: vec![("src/lib.rs".into(), 5)],
                    reverts: None,
                    names: vec![],
                });
                writeln!(f, "{}", serde_json::to_string(&row).unwrap()).unwrap();
            }
            let counted = unread::Row::Counted {
                at_ms: now.saturating_sub(120_000),
                unread: 260,
                first: 260,
                oldest_ms: Some(now.saturating_sub(60_000)),
                oldest_first_ms: Some(now.saturating_sub(60_000)),
                read_bare: None,
                sample: None,
            };
            writeln!(f, "{}", serde_json::to_string(&counted).unwrap()).unwrap();
        }
        let file_len = std::fs::metadata(&record).unwrap().len();
        assert!(file_len > 250_000, "fixture should exceed 250 KiB, got {file_len}");

        #[cfg(target_os = "linux")]
        let rchar_now = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };

        #[cfg(target_os = "linux")]
        let before = rchar_now();
        let (n, whole) = first_rank_unread(&home, "toy").unwrap().expect("configured project");
        #[cfg(target_os = "linux")]
        let delta = rchar_now().saturating_sub(before);

        assert_eq!(n, 260);
        assert!(whole.contains("main read whole 2 min ago"), "{whole}");
        #[cfg(target_os = "linux")]
        assert!(
            delta < file_len + 64 * 1024,
            "first_rank_unread must read unread.jsonl once (<= {} B), read {delta} B",
            file_len + 64 * 1024
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod untaken_stale_tests {
    use super::*;
    use super::test_bed::*;
    use std::time::SystemTime;

    #[test]
    fn untaken_reaps_stale_said_files_without_rereading_them_on_every_tick() {
        let root = scratch("untaken-stale");
        let orders = orders_of(&root, "toy");
        std::fs::create_dir_all(&orders).unwrap();
        let pad = "x".repeat(2048);
        let stale_time = SystemTime::now() - NEWS - Duration::from_secs(600);
        for i in 0..200 {
            let p = orders.join(format!("stale-{i:04}.said"));
            let body = serde_json::json!({"done": true, "lines": [pad]}).to_string();
            let f = std::fs::File::create(&p).unwrap();
            std::io::Write::write_all(&mut &f, body.as_bytes()).unwrap();
            f.set_modified(stale_time).unwrap();
        }
        // Keep one fresh addressed .said file (waiting out UNTAKEN) untouched.
        let fresh = orders.join("fresh-1.said");
        std::fs::write(
            &fresh,
            serde_json::json!({"done": true, "lines": ["ok"], "to": {"seat": "s", "about": "a"}}).to_string(),
        )
        .unwrap();

        let _ = untaken(&root);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        for _ in 0..10 {
            let _ = untaken(&root);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 64 * 1024,
            "10 ticks of untaken() over 200 stale .said files read {warm_rchar} B (expected < 64 KiB)"
        );
        assert!(fresh.exists(), "fresh .said file must not be removed prematurely");
    }

    #[test]
    fn waited_lock_probe_does_not_read_large_land_log() {
        let root = scratch("waited-probe");
        let log_path = desk::log_of(&root, "toy");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        // Seed a ~3 MiB valid landing log so Rows::open() has to read megabytes if called as a lock probe.
        {
            let rows = Rows::open(&log_path).unwrap();
            let pad = "p".repeat(1024);
            let mut batch = Vec::with_capacity(2048);
            for i in 0..2048 {
                batch.push(Event::Beat { tally: None, part: "behind".into(), round: i, did: format!("tick-{i}-{pad}"), ended: None });
            }
            rows.append_all(1_700_000_000_000, batch).unwrap();
        }
        assert!(std::fs::metadata(&log_path).unwrap().len() > 2 * 1024 * 1024);
        // A process that wrote just now would be one that is being started again.
        let long_ago = std::time::SystemTime::now() - 2 * STARTED_AGAIN;
        std::fs::File::options().append(true).open(&log_path).unwrap().set_modified(long_ago).unwrap();

        let paper = Paper::Hand(Asks::Read {
            project: "toy".into(),
            tip: "a".repeat(40),
            by: "seat-a".into(),
            said: None,
            why: None,
        });

        // Case 1: no standing process holds the log lock -> waited() reports idle ("no process stands")
        // without reading or parsing the multi-MB landing log.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let err = waited(&root, "toy", &paper, Duration::from_millis(10)).unwrap_err();
        let unheld_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert!(
            err.0.contains("no process stands for toy"),
            "unheld log must still report idle process: {}",
            err.0
        );
        assert!(
            unheld_rchar < 64 * 1024,
            "waited() lock probe over >2 MiB unheld log read {unheld_rchar} B (expected < 64 KiB)"
        );

        // Case 2: a standing process holds the log lock -> waited() treats it as running (returns Ok(None))
        // and still reads < 64 KiB.
        let _held = Rows::open(&log_path).unwrap();
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let res = waited(&root, "toy", &paper, Duration::from_millis(10)).unwrap();
        let held_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r1);
        assert!(res.is_none(), "held log must return Ok(None) on timeout");
        assert!(
            held_rchar < 64 * 1024,
            "waited() lock probe over held log read {held_rchar} B (expected < 64 KiB)"
        );

        drop(_held);
    }

    #[test]
    fn a_wait_ends_when_no_process_has_stood_for_a_while() {
        let root = scratch("waited-gone");
        std::fs::create_dir_all(desk::log_of(&root, "toy").parent().unwrap()).unwrap();
        let paper = Paper::Hand(Asks::Read { project: "toy".into(), tip: "a".repeat(40), by: "seat-a".into(), said: None, why: None });
        // It comes back with these words and not with the "no process stands" of a wait that ran to its end.
        let err = waited_while(&root, "toy", &paper, Duration::from_secs(60), Duration::from_millis(500)).unwrap_err();
        assert!(err.0.starts_with(words::NOT_YET) && err.0.contains("no process has stood for toy"), "{}", err.0);
    }

    /// danger: stuck: flagged-read asks must honour land.read.pairs and rotate across eligible readers instead of flooding one seat
    #[test]
    fn pick_flagged_reader_uses_pairs_and_round_robins() {
        let seats = vec![
            ("ann".into(), "claude".into()),
            ("codex-a".into(), "codex".into()),
            ("codex-b".into(), "codex".into()),
            ("gem-a".into(), "gemini".into()),
        ];
        let pairs = vec!["claude=codex".to_owned()];
        let home = std::env::temp_dir(); // no memo of any seat is there: the pair rule as today
        let seat_role = |_: &str| None;
        let pick = Picker::new(&home, &[], &seat_role);
        // Prefers codex over gemini for claude author, and alternates codex-a / codex-b by turn.
        let at = |turn: usize| pick_flagged_reader("ann", "claude", &seats, &pairs, turn, false, &pick);
        assert_eq!(at(0).map(|(s, r)| (s, r.word())), Some(("codex-a".to_owned(), "pair")));
        assert_eq!(at(1).map(|(s, r)| (s, r.word())), Some(("codex-b".to_owned(), "pair")));
        assert_eq!(at(2).map(|(s, r)| (s, r.word())), Some(("codex-a".to_owned(), "pair")));
        // Without a matching pair, rotates across all cross-family readers (codex-a, codex-b, gem-a).
        let bare = |turn: usize| pick_flagged_reader("ann", "claude", &seats, &[], turn, false, &pick);
        assert_eq!(bare(0).map(|(s, _)| s), Some("codex-a".to_owned()));
        assert_eq!(bare(1).map(|(s, _)| s), Some("codex-b".to_owned()));
        assert_eq!(bare(2).map(|(s, _)| s), Some("gem-a".to_owned()));
    }

    #[test]
    fn a_reader_that_ran_out_two_asks_is_asked_last_and_one_word_brings_it_back() {
        let root = scratch("silent-reader");
        let seats: Vec<(String, String)> = ["sil_a", "free_a"].iter().map(|s| ((*s).to_owned(), "gemini".to_owned())).collect();
        // As `alone::seat_record` reads them: the picker is given no seat with no record of its own.
        let seat_role = |seat: &str| Some(serde_json::json!({"seat": seat, "session_pid": 7}));
        let tip = same_oid("a");
        let change = Change { asked_at_ms: 0, ..change("lane/silent", &tip) };
        let place = place(&tip);
        // Two claims of sil_a, each of which ran out, and nothing of its own since.
        let out_twice = |at: u64| vec![
            Entry::new(1, at, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: at + 60_000 }),
            Entry::new(2, at + 60_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
            Entry::new(3, at + 900_000, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: at + 960_000 }),
            Entry::new(4, at + 960_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
        ];
        let quiet = |rows: &[Entry]| Picker::new(&root, &[], &seat_role).with_silent(rows);
        let at = |pick: &Picker<'_>| pick_flagged_reader("ann", "claude", &seats, &[], 0, false, pick).map(|(s, _)| s);
        let ask = quiet(&out_twice(1_000_000));
        assert_eq!(at(&ask).as_deref(), Some("free_a"), "the third ask goes at once to one who can answer");
        assert!(ask.silent.iter().any(|s| s == "sil_a"), "sil_a ran out two asks with no word since");
        // A change read by ANOTHER in time does not count against the one asked: its reading was done, whoever did it.
        let read_by_other = |at: u64| {
            let mut rows = out_twice(1_000_000);
            rows.push(Entry::new(5, at, Event::ReadAfter { change: tip.clone(), commits: vec![tip.clone()], by: "free_a".into(), family: "gemini".into(), fix: None, why: "read it".into() }));
            quiet(&rows)
        };
        assert!(!read_by_other(1_050_000).silent.iter().any(|s| s == "sil_a"), "a change read by another in time is no silence");
        assert!(!read_by_other(1_900_000).silent.iter().any(|s| s == "sil_a"), "and a read after the second ask ran out still answers it");
        // A read of it only AFTER the last ask ran out answers nothing: the seat that never read is asked last all the
        // same. Its own seat is not cleared by a word of its own it said AFTER the asks, as the case below says too.
        let late = read_by_other(2_000_000);
        assert!(late.silent.iter().any(|s| s == "sil_a"), "a read after the ask ran out answers nothing");
        assert_eq!(at(&late).as_deref(), Some("free_a"), "and the ask goes to the one that never answered");
        let main_commit = same_oid("b");
        let landed = vec![
            Entry::new(1, 2_000_000, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 2_060_000 }),
            Entry::new(2, 2_060_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
            Entry::new(3, 2_800_000, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 2_860_000 }),
            Entry::new(4, 2_860_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
            Entry::new(5, 2_900_000, Event::Asked(change.clone())),
            Entry::new(6, 2_910_000, Event::Landed(Landed::plain(change.id.clone(), "sil_a".into(), fleetd_land::kinds::Place { commit: main_commit.clone(), tree: tip.clone(), parent: tip.clone() }, 0))),
        ];
        let on_main = quiet(&landed);
        assert!(!on_main.silent.iter().any(|s| s == "sil_a"), "a change that went in answers the claim on the tip it was asked at");
        assert_eq!(at(&on_main).as_deref(), Some("sil_a"), "and the seat whose change went in is asked ahead of the one that never answered");
        // A post-land flagged read ask happens AFTER Asked + Landed (even at the same timestamp as Landed): that earlier
        // Landed event must NOT mark the post-land read ask answered, or a seat ignoring flagged reads is never marked silent.
        let tip2 = same_oid("c");
        let mut change2 = change.clone();
        change2.id = ChangeId("lane/post2".into());
        change2.tip = tip2.clone();
        let post_land = vec![
            Entry::new(1, 2_000_000, Event::Asked(change.clone())),
            Entry::new(2, 2_000_000, Event::Landed(Landed::plain(change.id.clone(), "ann".into(), fleetd_land::kinds::Place { commit: main_commit.clone(), tree: tip.clone(), parent: tip.clone() }, 0))),
            Entry::new(3, 2_000_000, Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 2_060_000 }),
            Entry::new(4, 2_060_000, Event::ReadingOver { change: tip.clone(), by: "sil_a".into() }),
            Entry::new(5, 2_800_000, Event::Asked(change2.clone())),
            Entry::new(6, 2_800_000, Event::Landed(Landed::plain(change2.id.clone(), "ann".into(), fleetd_land::kinds::Place { commit: same_oid("d"), tree: tip2.clone(), parent: tip2.clone() }, 0))),
            Entry::new(7, 2_800_000, Event::Reading { change: tip2.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 2_860_000 }),
            Entry::new(8, 2_860_000, Event::ReadingOver { change: tip2.clone(), by: "sil_a".into() }),
        ];
        let ignored_post = quiet(&post_land);
        assert!(ignored_post.silent.iter().any(|s| s == "sil_a"), "ignoring two post-land flagged reads must mark sil_a silent");
        assert_eq!(at(&ignored_post).as_deref(), Some("free_a"), "and the next ask goes to free_a");
        // One word of its own, however its name says it, brings it back ahead of free_a.
        let no = words::No { tip: tip.clone(), by: "sil_a".into(), family: "gemini".into(), why: "check this".into(), hand: None };
        let words_of_itself = [
            // A word under a helper's name is a word of the seat (desk::seat_of).
            Event::Read { tip: tip.clone(), by: format!("sil_a{}", desk::BY_HAND), family: "gemini".into(), said: None, why: None },
            Event::ReadAfter { change: tip.clone(), commits: vec![tip.clone()], by: "sil_a".into(), family: "gemini".into(), fix: None, why: "read it".into() },
            Event::Reread { area: "app".into(), commit: tip.clone(), by: "sil_a".into() },
            beat("enter", words::say_no(&no)),
            Event::Landed(Landed::plain(change.id.clone(), "sil_a".into(), place.clone(), 0)),
        ];
        for word in words_of_itself {
            // A word SINCE the last ask (which ran out at 1_960_000) brings it back; one before them is no word since.
            let mut rows = out_twice(1_000_000);
            rows.push(Entry::new(5, 2_000_000, word.clone()));
            let back = quiet(&rows);
            assert!(!back.silent.iter().any(|s| s == "sil_a"), "one word of its own since the asks brings it back: {word:?}");
            assert!(!at(&back).as_deref().is_some_and(|s| s == "free_a"), "and it is asked ahead of the one that never answered: {word:?}");
        }
        // One word, THEN two asks run out: the word is before them, so it is no word since and the ask goes elsewhere.
        let mut word_then_two = out_twice(2_000_000);
        word_then_two.push(Entry::new(1, 1_000_000, Event::Read { tip: tip.clone(), by: "sil_a".into(), family: "gemini".into(), said: None, why: None }));
        word_then_two.sort_by_key(|e| e.at_ms);
        let down_again = quiet(&word_then_two);
        assert!(down_again.silent.iter().any(|s| s == "sil_a"), "a word before the asks is no word since them");
        assert_eq!(at(&down_again).as_deref(), Some("free_a"), "the next ask goes to one who can answer");
        // One claim that ran out is not two, and one whose change somebody answered first is no silence.
        assert!(!quiet(&out_twice(1_000_000)[..2]).silent.iter().any(|s| s == "sil_a"), "one ask that ran out is not two");
        let other = Landed::plain(change.id.clone(), "other".into(), place.clone(), 0);
        let mut answered = out_twice(1_000_000);
        answered.push(Entry::new(5, 1_010_000, Event::Landed(other)));
        assert!(!quiet(&answered).silent.iter().any(|s| s == "sil_a"), "a claim somebody else answered is not a silence");
        // Where nobody else is left, the silent one is asked all the same: an ask never waits.
        let alone = [("sil_a".to_owned(), "gemini".to_owned())];
        assert_eq!(pick_flagged_reader("ann", "claude", &alone, &[], 0, false, &ask).map(|(s, _)| s), Some("sil_a".to_owned()));
        // A seat that never claimed anything is not silent, whoever else is.
        assert!(!quiet(&[]).silent.iter().any(|s| s == "free_a"));
    }

    #[test]
    fn a_reader_who_cannot_answer_now_is_passed_over_and_the_author_hears_who_is_asked() {
        let root = scratch("who-reads");
        let rest = root.join("_global/.state/seat-rest");
        std::fs::create_dir_all(&rest).unwrap();
        std::fs::write(rest.join("rest-a.json"), r#"{"seat": "rest-a"}"#).unwrap();
        let seats: Vec<(String, String)> = ["gem-a", "gem-b", "off-a", "rest-a", "unread-a", "wall-a"].iter()
            .map(|s| ((*s).to_owned(), "gemini".to_owned())).collect();
        let seat_role = |_: &str| None;
        let traits = vec!["seat:off-a=reviews:off".to_owned()];
        let mut pick = Picker::new(&root, &traits, &seat_role);
        pick.seat_now = Box::new(|seat, _, _| SeatNow { held: false, answers_only: false, elsewhere: seat == "far-a", mode: match seat {
            "wall-a" => Some("WALLED".to_owned()),
            "unread-a" => None,
            _ => Some("MIDDLE".to_owned()),
        } });
        let at = |turn: usize| pick_flagged_reader("ann", "claude", &seats, &[], turn, false, &pick).map(|(s, _)| s);
        assert_eq!((0..4).filter_map(at).collect::<Vec<_>>(), ["gem-a", "gem-b", "gem-a", "gem-b"], "only the metered who can answer");
        let why = ["off-a reviews off", "rest-a at rest", "wall-a walled"];
        assert_eq!(left_out("ann", "claude", &seats, &[], &pick), why);

        let tip = Oid::try_from("0".repeat(39) + "1").unwrap();
        let change = Change { read_first: true, ..change("lane/x", &tip) };
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        log.append(1, Event::Asked(change.clone())).unwrap();
        log.append(2, Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] }).unwrap();
        log.append(3, beat("enter", format!("put-back: lane/x ({tip}): 1 file(s) as main held them; files: app/a"))).unwrap();
        let no_fab = root.join("no-fab");
        let no_store = root.join("no-store");
        let ask = |now_ms: u64| ask_first_read(&all(&log), &log, &change, &seats, &[], &pick, Some("lea"), now_ms, &no_fab, &no_store, &root).unwrap();
        // 1798351830 s is 10:10 PM on the Pacific clock.
        let t0 = 1_798_351_830_000;
        let first = ask(t0);
        assert_eq!(first.said, "asked: gem-a, since 10:10 PM PT; if it is silent until 10:25 PM PT, gem-b is asked next");
        let (seat, row) = first.tell.unwrap();
        assert!(seat.as_deref() == Some("gem-a") && row.contains(" — put-back: 1 file(s) as main held them; files: app/a"), "{row}");
        assert!(row.contains("read first: p, "), "the ask must name the project it reads: {row}");
        let want = format!("look: not measured (no repository named); then say: fleet land read {tip} WORDS (or --no WHY)");
        assert!(row.contains(&want), "the ask must begin with the command that shows the whole change and say how to pass it on: {row}");
        let again = ask(t0 + 60_000);
        assert_eq!((again.said.as_str(), again.tell.is_none()), (first.said.as_str(), true), "one ask while it runs");
        assert!(silent_asks(&log, t0 + 60_000, &pick).is_empty());
        assert_eq!(silent_asks(&log, t0 + 900_000, &pick).len(), 1, "its time is up");
        let then: Vec<String> = [900_000, 1_800_000, 2_700_000].iter().map(|after| ask(t0 + after).said).collect();
        assert!(then[0].starts_with("asked: gem-b,") && then[1].starts_with("asked: unread-a,"), "{then:?}");
        assert_eq!(then[2], "nobody could be asked to read it (gem-a asked, silent, gem-b asked, silent, off-a reviews off, rest-a at rest, unread-a asked, silent, wall-a walled); the lead lea is told");
        // One on another computer is not asked before a landing, where the commit may not have left this one; after it, it is.
        let far = [("far-a".to_owned(), "gemini".to_owned())];
        let said = ask_first_read(&all(&log), &log, &change, &far, &[], &pick, Some("lea"), t0 + 3_600_000, &no_fab, &no_store, &root).unwrap().said;
        assert_eq!(said, "nobody could be asked to read it (far-a on another computer, reads after a landing only); the lead lea is told");
        assert_eq!(pick_flagged_reader("ann", "claude", &far, &[], 0, false, &pick).map(|(s, _)| s), Some("far-a".to_owned()));
        let mut left = [("qwen-a", "qwen4"), ("qwen-b", "qwen4"), ("gem-a", "gemini")].map(|(s, f)| (s.to_owned(), f.to_owned())).to_vec();
        let elsewhere = |w: &str| (w == "gem-far").then(|| "gemini".to_owned());
        drop_part_authors(&mut left, "ann\n\nQwen-A\n", elsewhere);
        assert_eq!(left, [("gem-a".to_owned(), "gemini".to_owned())]);
        drop_part_authors(&mut left, "gem-far", elsewhere);
        assert!(left.is_empty(), "a writer who may not read here takes the family out too");
        // A record without a process, ended or never begun, is asked nothing; one on another computer is.
        let records = |seat: &str| Some(if seat == "up-a" { serde_json::json!({"session_pid": 7}) } else { serde_json::json!({"project": "p"}) });
        let mut up = Picker::new(&root, &[], &records);
        up.seat_now = Box::new(|seat, _, _| SeatNow { elsewhere: seat == "far-a", ..SeatNow::default() });
        let known = ["far-a", "never-a", "up-a"].map(|s| (s.to_owned(), "gemini".to_owned()));
        assert_eq!(left_out("ann", "claude", &known, &[], &up), ["never-a not running"]);
        // As the engine reads it, with no reads handed in: by what was last published, and by nothing once that is stale.
        let published = root.join("_global/.state/rulehost/seat-facts.json");
        std::fs::create_dir_all(published.parent().unwrap()).unwrap();
        let publish = |at: u64| std::fs::write(&published, serde_json::json!({"at": at, "max_age_s": 900.0, "seats": {"far-a": {"live": "On another computer"}, "held-a": {"live": "Cut off"}, "free-a": {"live": "Listening"}}}).to_string()).unwrap();
        let both = [("far-a".to_owned(), "gemini".to_owned()), ("held-a".to_owned(), "gemini".to_owned())];
        let three = [both[0].clone(), both[1].clone(), ("free-a".to_owned(), "gemini".to_owned())];
        publish(Wall.now_ms() / 1000);
        let pick = Picker::new(&root, &[], &seat_role);
        let first = |seats: &[(String, String)], pick: &Picker<'_>, ms: u64| ask_first_read(&all(&log), &log, &change, seats, &[], pick, Some("lea"), ms, &no_fab, &no_store, &root).unwrap().said;
        assert_eq!(first(&both, &pick, t0 + 4_500_000), "nobody could be asked to read it (far-a on another computer, reads after a landing only, held-a held); the lead lea is told");
        assert!(first(&three, &pick, t0 + 5_400_000).starts_with("asked: free-a,"));
        publish(Wall.now_ms() / 1000 - 2_000);
        let stale = Picker::new(&root, &[], &seat_role);
        assert_eq!(left_out("ann", "claude", &three, &[], &stale), Vec::<String>::new());

        // danger: stuck: a guest needs two families. One retracts its no, the second is silent.
        let guest = Rows::open(&root.join("guest.jsonl")).unwrap();
        let guest_pick = Picker::new(&root, &[], &|_: &str| None);
        let c = Change { author_family: readers::UNKNOWN.into(), ..change.clone() };
        guest.append(1, Event::Asked(c.clone())).unwrap();
        guest.append(2, Event::Refused { change: c.id.clone(), author: c.author.clone(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] }).unwrap();
        guest.append(3, Event::Reading { change: tip.clone(), by: "silent".into(), family: "blue".into(), until_ms: 100 }).unwrap();
        let no = words::No { tip: tip.clone(), by: "first".into(), family: "yellow".into(), why: "check this".into(), hand: None };
        let veto = || beat("enter", words::say_no(&no));
        guest.append(4, veto()).unwrap();
        assert!(silent_asks(&guest, 100, &guest_pick).is_empty(), "a standing no still holds it");
        guest.append(5, Event::Read { tip: tip.clone(), by: no.by.clone(), family: no.family.clone(), said: None, why: None }).unwrap();
        assert!(desk::read_since(&all(&guest)).is_empty(), "one family cannot admit the guest");
        assert_eq!(silent_asks(&guest, 100, &guest_pick), [c], "a retracted no must not suppress the replacement reader");
        guest.append(6, veto()).unwrap();
        assert!(silent_asks(&guest, 100, &guest_pick).is_empty(), "the earlier retraction cannot lift a later no");
    }

    #[test]
    fn a_named_reader_is_asked_alone_and_another_is_asked_when_it_cannot_answer() {
        let root = scratch("named-reader");
        let rest = root.join("_global/.state/seat-rest");
        std::fs::create_dir_all(&rest).unwrap();
        std::fs::write(rest.join("rest-a.json"), r#"{"seat": "rest-a"}"#).unwrap();
        let seats: Vec<(String, String)> = ["gem-a", "gem-b", "off-a", "rest-a", "wall-a"].iter()
            .map(|s| ((*s).to_owned(), "gemini".to_owned())).collect();
        let seat_role = |_: &str| None;
        let traits = vec!["seat:off-a=reviews:off".to_owned()];
        let mut pick = Picker::new(&root, &traits, &seat_role);
        pick.seat_now = Box::new(|seat, _, _| SeatNow { held: false, answers_only: false, elsewhere: false, mode: match seat {
            "wall-a" => Some("WALLED".to_owned()),
            _ => Some("MIDDLE".to_owned()),
        } });
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let tip = Oid::try_from("2".repeat(39) + "3").unwrap();
        let change = Change { read_first: true, ..change("lane/r", &tip) };
        log.append(1, Event::Asked(change.clone())).unwrap();
        let t0 = 1_798_351_830_000;
        let no_fab = root.join("no-fab");
        let no_store = root.join("no-store");
        let ask_named = |log: &Rows, reader: Option<&str>, now_ms: u64| ask_first_read(&all(&log), log, &Change { reader: reader.map(str::to_owned), ..change.clone() }, &seats, &[], &pick, Some("lea"), now_ms, &no_fab, &no_store, &root).unwrap();
        for (named_seat, why) in [("wall-a", "walled"), ("off-a", "reviews off"), ("rest-a", "at rest")] {
            let one = Rows::open(&root.join(format!("{named_seat}.jsonl"))).unwrap();
            one.append(1, Event::Asked(change.clone())).unwrap();
            let got = ask_named(&one, Some(named_seat), t0);
            assert!(got.said.starts_with(&format!("the reader you named, {named_seat}, is {why}; asked instead: gem-a, since 10:10 PM PT; if it is silent until 10:25 PM PT, gem-b is asked next")), "{}", got.said);
            let (seat, row) = got.tell.unwrap();
            assert_eq!(seat.as_deref(), Some("gem-a"), "the seat asked instead is the one told: {row}");
            assert!(row.contains(&format!("read first: p, lane/r (tip {tip}) by ann waits for your read until")), "{row}");
        }
        let only_wall = vec![seats[4].clone()];
        let wait_log = Rows::open(&root.join("wait.jsonl")).unwrap();
        wait_log.append(1, Event::Asked(change.clone())).unwrap();
        let wait = ask_first_read(&all(&wait_log), &wait_log,
            &Change { reader: Some("wall-a".into()), ..change.clone() }, &only_wall, &[], &pick, Some("lea"), t0, &no_fab, &no_store, &root).unwrap();
        assert_eq!(wait.said, "the reader you named, wall-a, is walled; nobody could be asked to read it (wall-a walled); the lead lea is told");
        assert!(matches!(&wait.tell, Some((None, _))), "the row goes to the lead, not to a seat: {:?}", wait.tell);
        let unknown_log = Rows::open(&root.join("unknown.jsonl")).unwrap();
        unknown_log.append(1, Event::Asked(change.clone())).unwrap();
        let unknown = ask_named(&unknown_log, Some("nobody-a"), t0);
        assert!(unknown.said.contains("no seat named nobody-a may read this change"), "{}", unknown.said);
        assert!(matches!(&unknown.tell, Some((None, _))), "{:?}", unknown.tell);
        // 2. The named one is asked alone: within its wait nobody else is asked, and the row names it.
        let before_claim = all(&log);
        let first = ask_named(&log, Some("gem-a"), t0);
        assert!(first.said.starts_with("asked: gem-a, since 10:10 PM PT; if it is silent until 10:25 PM PT, gem-b is asked next"), "{}", first.said);
        let (seat, row) = first.tell.unwrap();
        assert_eq!(seat.as_deref(), Some("gem-a"), "the named seat is the one told: {row}");
        assert!(row.contains(&format!("read first: p, lane/r (tip {tip}) by ann waits for your read until")), "{row}");
        // The sweep picked from the same pre-claim rows. It must report the winner, not ask a second reader.
        let racing = ask_first_read(&before_claim, &log, &Change { reader: Some("gem-b".into()), ..change.clone() },
            &seats, &[], &pick, Some("lea"), t0, &no_fab, &no_store, &root).unwrap();
        assert!(racing.tell.is_none() && racing.said.starts_with("asked: gem-a,"), "{}", racing.said);
        assert_eq!(log.only(|e| matches!(e, Event::Reading { .. })).len(), 1);
        let within = ask_named(&log, Some("gem-a"), t0 + 60_000);
        assert_eq!((within.said.as_str(), within.tell.is_none()), (first.said.as_str(), true), "one ask while it runs");
        // 3. Silent past the wait: the next one is asked, by the order of the asks after it.
        // The named reader retired after taking the first claim. Only gem-b remains eligible.
        let remaining = vec![seats[1].clone()];
        let next = ask_first_read(&all(&log), &log,
            &Change { reader: Some("gem-a".into()), ..change.clone() }, &remaining, &[], &pick, Some("lea"),
            t0 + 900_000, &no_fab, &no_store, &root).unwrap();
        assert!(next.said.starts_with("asked: gem-b, since 10:25 PM PT;"), "{}", next.said);
        // 4. A change refused for want of a reader and never claimed by one is owed an ask: nothing else would ask for it
        //    again, so it would wait for ever (a reader that cannot answer now leaves no claim on the tip).
        let refused = Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] };
        let unasked = Rows::open(&root.join("unasked.jsonl")).unwrap();
        unasked.append(t0, Event::Asked(change.clone())).unwrap();
        unasked.append(t0 + 1, refused.clone()).unwrap();
        let owed = silent_asks(&unasked, t0 + 60_000, &pick);
        assert_eq!(owed.len(), 1, "the change is owed an ask: {owed:?}");
        assert_eq!(owed[0].tip, tip);
        // One asked already, or refused longer than a day ago, is nobody's news: the wait ends with the patience.
        let claimed_tip = Oid::try_from("3".repeat(39) + "4").unwrap();
        let claimed = Rows::open(&root.join("claimed.jsonl")).unwrap();
        claimed.append(t0, Event::Asked(Change { tip: claimed_tip.clone(), ..change.clone() })).unwrap();
        claimed.append(t0 + 1, refused.clone()).unwrap();
        claimed.append(t0 + 2, Event::Reading { change: claimed_tip.clone(), until_ms: t0 + 500_000, by: "gem-a".into(), family: "gem".into() }).unwrap();
        assert!(silent_asks(&claimed, t0 + 60_000, &pick).is_empty(), "a tip a claim holds is not asked twice");
        let old = Rows::open(&root.join("old.jsonl")).unwrap();
        old.append(t0 - 100_000_000, Event::Asked(change.clone())).unwrap();
        old.append(t0 - 100_000_000 + 1, refused).unwrap();
        assert!(silent_asks(&old, t0, &pick).is_empty(), "a refusal older than a day asks nothing");
    }

    #[test]
    fn a_tip_that_found_nobody_is_looked_at_again_and_the_lead_told_once() {
        let t0 = 1_798_351_830_000;
        let tip = Oid::try_from("2".repeat(39) + "3").unwrap();
        let change = Change { read_first: true, ..change("lane/r", &tip) };
        let mut given_up = HashMap::new();
        let asks = [change];
        // The first look: nothing is held yet, so it is asked, and nobody is left — the lead is told then, not after.
        let first = silent_due(&mut given_up, &HashMap::new(), &asks, t0);
        assert_eq!((first.len(), given_up.contains_key(&tip)), (1, false), "asked the first time, the lead not told of it yet: {first:?}");
        given_up.insert(tip.clone(), t0 + GIVEN_UP_MS);
        assert!(silent_due(&mut given_up, &HashMap::new(), &[], t0).is_empty() && given_up.contains_key(&tip), "a stale sweep forgot the initial refusal");
        let before = given_up.clone();
        // The next look is one minute on, inside the ten: owed nothing, so nobody is asked twice in a minute.
        assert!(silent_due(&mut given_up, &before, &asks, t0 + SILENT_EVERY_MS).is_empty(), "looked at too soon");
        // The reader that was walled is back after twenty minutes: asked again, and the lead is told once only.
        let back = silent_due(&mut given_up, &before, &asks, t0 + 1_200_000);
        assert_eq!((back.len(), back[0].tip == tip, given_up.contains_key(&tip)), (1, true, true), "asked again, the lead not told twice: {back:?}");
        // Nothing waits any more: the tip leaves the hold, so a wait that begins again is told of anew.
        assert!(silent_due(&mut given_up, &before, &[], t0 + 1_260_000).is_empty() && given_up.is_empty(), "no longer owed");
    }

    #[test]
    fn an_owed_ask_is_held_against_what_still_waits() {
        let root = scratch("owed-waits");
        // No seat record stands here, so a claim's reader is not one that cannot answer now: the wait holds it.
        let pick = Picker::new(&root, &[], &|_: &str| None);
        let t0 = 1_798_351_830_000;
        let tip_a = Oid::try_from("2".repeat(39) + "3").unwrap();
        let tip_b = Oid::try_from("4".repeat(39) + "5").unwrap();
        let place = |tip: &Oid| place(&tip);
        let change = Change { read_first: true, ..change("lane/r", &tip_a) };
        let refused = Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] };
        // Asked A, refused for want of a reader, handed in again as B without the dangerous part, and B lands: nothing
        // waits, so nothing is owed. The same for B asked alone and still open.
        let again = Change { tip: tip_b.clone(), base: tip_b.clone(), ..change.clone() };
        let landed = Rows::open(&root.join("landed.jsonl")).unwrap();
        landed.append(t0, Event::Asked(change.clone())).unwrap();
        landed.append(t0 + 1, refused.clone()).unwrap();
        landed.append(t0 + 2, Event::Asked(again.clone())).unwrap();
        landed.append(t0 + 3, Event::Landed(Landed::plain(again.id.clone(), "ann".into(), place(&tip_b), t0 + 2))).unwrap();
        assert!(silent_asks(&landed, t0 + 60_000, &pick).is_empty(), "a tip that has landed is not owed an ask");
        let open = Rows::open(&root.join("open.jsonl")).unwrap();
        open.append(t0, Event::Asked(again.clone())).unwrap();
        assert!(silent_asks(&open, t0 + 60_000, &pick).is_empty(), "an ask of its own with no refusal owes nothing");
        // What still waits keeps it: refused for want of a reader and nothing since, the tip is owed an ask.
        let waits = Rows::open(&root.join("waits.jsonl")).unwrap();
        waits.append(t0, Event::Asked(change.clone())).unwrap();
        waits.append(t0 + 1, refused).unwrap();
        let owed = silent_asks(&waits, t0 + 60_000, &pick);
        assert_eq!(owed.len(), 1, "what still waits is owed an ask: {owed:?}");
        assert_eq!(owed[0].tip, tip_a);
    }

    #[test]
    fn pick_flagged_reader_asks_the_advisor_only_for_a_veto_rank_zero_or_one() {
        let root = scratch("prepaid-reader");
        let state = root.join("_global").join(".state");
        let seats_file = root.join("_global").join("fleetd-front").join("seats");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&seats_file).unwrap();
        // A wide memo window so the memos this test writes stay fresh, whatever the shipped default.
        std::fs::write(root.join("_global").join("settings.json"), r#"{"stopguard.slots_memo_s": 3600}"#).unwrap();
        let seats = vec![
            ("astra".into(), "openai-api-astra".into()),
            ("gem-a".into(), "gemini".into()),
        ];
        // The seat records as `alone::seat_record` reads them, from the same folder the door reads.
        let seat_record = |seat: &str| std::fs::read_to_string(seats_file.join(format!("{seat}.json"))).ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        let mut pick = Picker::new(&root, &[], &seat_record);
        let memo = |seat: &str, word: &str, running: i64, effective: i64| {
            serde_json::json!({"seat": seat, "v": 1, "at": Wall.now_ms() as f64 / 1000.0, "used_as": word,
                               "used_as_why": "test", "running": running, "effective": effective})
        };
        let put = |seat: &str| state.join(format!("stopguard-slots-{seat}.json"));
        std::fs::write(put("astra"), memo("astra", "advisor", 0, 2).to_string()).unwrap();
        std::fs::write(put("gem-a"), memo("gem-a", "builder", 0, 1).to_string()).unwrap();
        // An advisor whose pool is walled now is passed over, whatever its memo still says.
        pick.seat_now = Box::new(|seat, _, _| SeatNow { mode: (seat == "astra").then(|| "WALLED".to_owned()), ..SeatNow::default() });
        let walled = pick_flagged_reader("ann", "claude", &seats, &[], 0, true, &pick);
        assert_eq!(walled.map(|(s, r)| (s, r.word())), Some(("gem-a".to_owned(), "pair")));
        pick.seat_now = Box::new(|_, _, _| SeatNow::default());
        // A delete (veto_rank 0): the advisor is asked, and the row says which rule picked.
        let got = pick_flagged_reader("ann", "claude", &seats, &[], 0, true, &pick);
        assert_eq!(got.map(|(s, r)| (s, r.word())), Some(("astra".to_owned(), "advisor")));
        // A guard landing (veto_rank 2): the pair rule asks, as today.
        let guard = pick_flagged_reader("ann", "claude", &seats, &[], 0, false, &pick);
        assert_eq!(guard.map(|(s, r)| (s, r.word())), Some(("astra".to_owned(), "pair")));
        // Credit shut: the planner writes `none` for the advisor, and the door asks somebody else by the pair rule.
        std::fs::write(put("astra"), memo("astra", "none", 0, 2).to_string()).unwrap();
        let shut = pick_flagged_reader("ann", "claude", &seats, &[], 0, true, &pick);
        assert_eq!(shut.map(|(s, r)| (s, r.word())), Some(("gem-a".to_owned(), "pair")));
        // An advisor AT WORK on another read is not asked: its own memo says so, and the pair rule asks.
        std::fs::write(put("astra"), memo("astra", "advisor", 2, 2).to_string()).unwrap();
        let busy = pick_flagged_reader("ann", "claude", &seats, &["claude=gemini".to_owned()], 0, true, &pick);
        assert_eq!(busy.map(|(s, r)| (s, r.word())), Some(("gem-a".to_owned(), "pair")));
        // A seat whose record carries the `test` mark is no candidate whatever its memo says: judged FIRST, so with no
        // memo at all it still is not asked. The mark is the record's `"test"` key, never its recorded role.
        std::fs::remove_file(put("astra")).unwrap();
        std::fs::write(seats_file.join("astra.json"), serde_json::json!({"test": {"for": "task/1", "until": null}}).to_string()).unwrap();
        let marked = pick_flagged_reader("ann", "claude", &seats, &[], 0, true, &pick);
        assert_eq!(marked.map(|(s, r)| (s, r.word())), Some(("gem-a".to_owned(), "pair")));
    }

    #[test]
    fn is_no_candidate_drops_reviews_off_and_test_roles_even_without_a_memo() {
        let root = scratch("no-memo-cand");
        let seats_file = root.join("_global").join("fleetd-front").join("seats");
        std::fs::create_dir_all(&seats_file).unwrap();
        let put = |seat: &str, doc: serde_json::Value| {
            std::fs::write(seats_file.join(format!("{seat}.json")), doc.to_string()).unwrap()
        };
        let seat_record = |seat: &str| std::fs::read_to_string(seats_file.join(format!("{seat}.json"))).ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        let traits = vec!["front-door=reviews:off".to_owned()];
        let pick = Picker::new(&root, &traits, &seat_record);
        put("fd-qwen", serde_json::json!({"role": "front-door"}));
        put("test-seat", serde_json::json!({"test": {"for": "task/1", "until": Option::<u64>::None}}));
        put("gem-a", serde_json::json!({}));
        assert!(is_no_candidate(&pick, "fd-qwen"), "reviews:off drops it with no memo");
        assert!(is_no_candidate(&pick, "test-seat"), "the test mark drops it with no memo");
        assert!(!is_no_candidate(&pick, "gem-a"));
    }

    fn undo_by(by: &str) -> Asks {
        Asks::Undo(desk::Undo { project: "toy".into(), name: "c1".into(), by: by.into(), why: "red".into(), owner: false, asker: false })
    }

    /// PP-8, row 12: an undo that the engine never takes up (no `Stays`, no `TakenOut`) is answered once the patience is over; it
    /// does not hold its order worker until the process stops.
    #[test]
    fn an_undo_the_engine_never_takes_up_ends_with_the_patience() {
        let root = scratch("undo-patience");
        let log_path = desk::log_of(&root, "toy");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        let rows = Rows::open(&log_path).unwrap();
        let (tx, rx) = channel();
        let dir = root.clone();
        std::thread::spawn(move || {
            let waited = wait_out(&rows, &dir, &ChangeId("c1".into()), 0, false, Duration::from_millis(400));
            let _ = tx.send(waited.map(|said| said.done));
        });
        let ended = rx.recv_timeout(Duration::from_secs(15));
        let waited = ended.expect("an undo the engine never took up is still waiting long after its patience");
        let Fault(why) = waited.expect_err("an undo nobody took up is no success");
        assert!(why.contains("c1"), "the refusal names the change: {why}");
    }

    /// danger: refusal: an undo that can not go out is answered with the reason, not left waiting for an hour
    #[test]
    fn an_undo_that_a_later_change_stands_on_is_answered_with_the_reason() {
        let root = scratch("undo-clash");
        let log_path = desk::log_of(&root, "toy");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        let rows = Rows::open(&log_path).unwrap();
        let stays = |why: &str| Event::Stays { change: ChangeId("c1".into()), by: "ann".into(), since_ms: 7, why: why.into(), read_first: false };
        rows.append(7, stays("it is bad")).unwrap();
        rows.append(60_007, stays("later changes stand on it in [\"a.rs\"]")).unwrap();
        let said = wait_out(&rows, &root, &ChangeId("c1".into()), 0, false, Duration::from_millis(400));
        let said = said.expect("the reason is an answer");
        assert!(!said.done && said.lines[0].contains("later changes stand on it"), "{:?}", said.lines);
    }

    /// PP-9, row 13: a taken order that a fault keeps from its answer is asked again, and its author is told only by the last try.
    #[test]
    fn a_taken_order_lost_to_a_fault_is_asked_again_before_its_author_hears() {
        let root = scratch("taken-again");
        let path = root.join("1.order");
        std::fs::write(path.with_extension("taken"), "{}").unwrap();
        let calls = Mutex::new(Vec::<bool>::new());
        let ask = Ok(Came::Order(undo_by("ann"), true));
        // The first two tries meet a fault; the third has its answer.
        let serve = |_: Result<Came, Fault>, retry: bool| {
            let mut calls = calls.lock().unwrap();
            calls.push(retry);
            calls.len() == 3
        };
        let answered = serve_again(&path, &ask, 3, &serve, &|| true);
        let calls = calls.into_inner().unwrap();
        assert!(answered, "a taken order that came to its answer is done");
        assert_eq!(calls, vec![true, true, false], "a fault is asked again, not answered, until the last try");
    }

    /// The last try of a taken order is answered even when it is a fault, and an order that does not read is never asked again.
    #[test]
    fn a_taken_order_gets_an_answer_at_the_last_try_and_an_unreadable_one_at_once() {
        let root = scratch("taken-last");
        let path = root.join("2.order");
        std::fs::write(path.with_extension("taken"), "{}").unwrap();
        let calls = Mutex::new(Vec::<bool>::new());
        let serve = |_: Result<Came, Fault>, retry: bool| {
            calls.lock().unwrap().push(retry);
            false
        };
        assert!(serve_again(&path, &Ok(Came::Order(undo_by("ann"), true)), 3, &serve, &|| true));
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), vec![true, true, false]);
        assert!(serve_again(&path, &Err(Fault("does not read".into())), 3, &serve, &|| true));
        assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), vec![false]);
    }

    #[test]
    fn an_order_whose_work_panics_still_has_an_answer_with_a_next_step() {
        let Err(Fault(why)) = ended(|| panic!("broke at {}", 1)) else { panic!("a panic is no answer") };
        assert_eq!(why, "the engine broke off: broke at 1. Next: ask the same again");
    }

    /// PP-9, row 13: a signed order over an hour old is not served, but the seat that signed it is kept, so its author is told.
    #[test]
    fn an_order_over_an_hour_old_is_not_served_but_its_author_is_told() {
        let now = 1_800_000_000_000u64;
        let seen = Mutex::new(HashSet::new());
        let old = Signed { id: "old".into(), at_ms: now - 2 * PATIENCE.as_millis() as u64, ask: undo_by("ann") };
        let late = came(old, now, &seen);
        let to = whose(&late).expect("the author of an expired order is told");
        assert_eq!((to.seat.as_str(), to.about.as_str()), ("ann", "undo c1"));
        assert!(!matches!(late, Ok(Came::Order(..))), "an expired order is not served");
        // An order of now is served once.
        let fresh = || Signed { id: "new".into(), at_ms: now, ask: undo_by("ann") };
        assert!(matches!(came(fresh(), now, &seen), Ok(Came::Order(_, true))));
        assert!(came(fresh(), now, &seen).is_err(), "an order is served once");
    }

    #[test]
    fn a_claim_whose_reader_goes_down_after_its_ask_is_run_out_at_once() {
        let root = scratch("reader-down");
        let t0 = 1_798_351_830_000;
        let tip = Oid::try_from("2".repeat(39) + "3").unwrap();
        let change = Change { read_first: true, ..change("lane/r", &tip) };
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        log.append(1, Event::Asked(change.clone())).unwrap();
        // The claim: asked of gem-a, whose wait runs to t0 + 900 s.
        log.append(2, Event::Reading { change: tip.clone(), by: "gem-a".into(), family: "gemini".into(), until_ms: t0 + 900_000 }).unwrap();
        // Refused for want of a reader: the branch's tip is held (lands.rs:141), so the sweep looks at it.
        let refused = Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] };
        log.append(3, refused).unwrap();
        // gem-a can answer now: its record names a process, so the wait holds it and the sweep asks nobody.
        let up = Picker::new(&root, &[], &|seat: &str| (seat == "gem-a").then(|| serde_json::json!({"session_pid": 7})));
        let mut up_pick = up;
        up_pick.seat_now = Box::new(|_, _, _| SeatNow::default());
        assert!(silent_asks(&log, t0 + 60_000, &up_pick).is_empty(), "a reader that can answer holds its wait");
        // gem-a goes down after its ask: its record names no process, so it cannot answer now, and its claim is run out
        // at once — the sweep asks the next one who can, without the wait of its own.
        let down = Picker::new(&root, &[], &|seat: &str| (seat == "gem-a").then(|| serde_json::json!({})));
        let mut down_pick = down;
        down_pick.seat_now = Box::new(|_, _, _| SeatNow::default());
        assert_eq!(silent_asks(&log, t0 + 60_000, &down_pick).len(), 1, "a reader that went down costs no wait of its own");
        // The step through ask_first_read: gem-a's claim is no longer running, so the next seat is asked AT ONCE and told.
        let seats = [("gem-b".to_owned(), "gemini".to_owned())];
        let no_fab = root.join("no-fab");
        let no_store = root.join("no-store");
        let rows = all(&log);
        let ask = ask_first_read(&rows, &log, &change, &seats, &[], &down_pick, Some("lea"), t0 + 60_000, &no_fab, &no_store, &root).unwrap();
        assert!(ask.said.starts_with("asked: gem-b, since"), "the next one who can answer is asked at once: {}", ask.said);
        assert!(ask.tell.is_some() && ask.tell.as_ref().unwrap().0.as_deref() == Some("gem-b"), "and gem-b is told: {:?}", ask.tell);
        // A claim two days expired, its tip still held: nobody's news, so no ask is owed again (the OLD_MS bound).
        let stale = Rows::open(&root.join("stale.jsonl")).unwrap();
        let old_tip = Oid::try_from("5".repeat(39) + "6").unwrap();
        stale.append(t0, Event::Asked(Change { tip: old_tip.clone(), ..change.clone() })).unwrap();
        stale.append(t0 + 1, Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::new()), legs: vec![] }).unwrap();
        stale.append(t0 + 2, Event::Reading { change: old_tip.clone(), by: "gem-a".into(), family: "gemini".into(), until_ms: t0 + 900_000 }).unwrap();
        assert!(silent_asks(&stale, t0 + 2 * 86_400_000, &down_pick).is_empty(), "a claim two days expired owes no ask");
    }
}

#[cfg(test)]
mod private_names_tests {
    use super::*;
    use super::test_bed::*;

    /// danger: secret: a private project's name landed in a file that ships, and its author heard nothing until the
    /// release stopped
    #[test]
    fn an_author_hears_of_a_shipped_name_and_of_a_judge_that_did_not_look() {
        let home = &*scratch("names");
        let repo = home.join("repo");
        std::fs::create_dir_all(home.join(desk::DIR)).unwrap();
        // The judge's own reading is tested beside it (scripts/public-release-test). This one names every file it is given, the next breaks.
        let made = std::process::Command::new("sh").arg("-ec").arg(r#"git init -q "$0"; cd "$0"; mkdir scripts export; c() { git add -A; git -c user.name=t -c user.email=t@example.invalid commit -qm x; git rev-parse HEAD; }
            echo 1 > a; c; echo 'import sys; [print(p + ":7") for p in sys.stdin.read().split(chr(0))]' > scripts/public-release
            echo '{"author":{"name":"t","email":"t@example.invalid"},"max_file_bytes":9,"include":[{"path":"src/","why":"w"}],"exclude":[{"path":"ours/","why":"w"}]}' > export/manifest.json
            c; echo 'raise SystemExit("a name")' > scripts/public-release; c"#).arg(&repo).output().unwrap();
        let commits: Vec<Oid> = String::from_utf8(made.stdout).unwrap().lines().map(|c| Oid::try_from(c.to_owned()).unwrap()).collect();
        let said = |at: usize, paths: &[&str]| {
            let mut l = Landed::plain(ChangeId("c".into()), "ann".into(), fleetd_land::kinds::Place { commit: commits[at].clone(), tree: commits[at].clone(), parent: commits[at].clone() }, 1);
            l.touched.paths = paths.iter().map(|p| (*p).to_owned()).collect::<BTreeSet<_>>().into();
            private_names(home, &repo, &l, &|| Ok(repo.clone()))
        };
        assert_eq!(said(1, &["ours/b", "src/a"]), ["src/a:7: a private project's name stands here; the public release may stop on it"]);
        assert!(said(1, &["ours/b"]).is_empty() && said(0, &["src/a"]).is_empty());
        assert_eq!(said(2, &["src/a"]), ["private projects' names not looked at: the judge ended 1"]);
    }
}

/// The dead-parts reading the engine writes after a lints check behind main lands in the folder the page reads: `<fleet home>/_global/dead-parts.json`, which is `fleet q dead-parts`' own path.
#[cfg(test)]
mod dead_parts_reading_tests {
    use super::*;
    use super::test_bed::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn the_engine_writes_the_reading_where_the_page_reads_it() {
        let home = scratch("deadparts");
        std::fs::create_dir_all(home.join(desk::DIR)).unwrap();
        let project: Project = toy_project(serde_json::json!({"secrets": ["x"], "types": ["x"], "test": ["x"], "job": ["--small"]}));
        std::fs::write(
            home.join(desk::DIR).join("toy.json"),
            serde_json::to_vec(&serde_json::json!({"project": project, "log": desk::log_of(&home, "toy"), "fab": home.join("client"), "list_wall_ms": 1, "tests_a_job": 1, "door": {"check_ms": 1, "swaps": 1, "names": 1, "red_flows": {}}, "engine": {"behind": {"cores": 1, "round_ms": 1, "longest_age_ms": 1, "keep_ms": 1, "guard_ms": 1, "reruns": 1, "wall_ms": 1, "guess_core_ms": 1, "danger_weight": 1, "beat_ms": 1}, "out": {"red_runs": 1, "green_runs": 1, "cure_runs": 1, "each_at_once": 1, "commits_a_round": 1, "ask_again": 1, "guilty_a_red": 1, "out_an_hour": 1, "core_ms_a_red": 1, "wall_ms": 1, "tests_at": [], "apart_ms": 1, "leave": [], "only_asked": false, "live_at": []}, "look_ms": 1, "again_ms": 1, "hunts_at_once": 1, "fall_with": 1}})).unwrap(),
        )
        .unwrap();
        let kept = kept(&home, "toy").expect("the desk row reads");
        let follows = Arc::new(Follows { home: home.clone(), name: "toy".into(), now: Mutex::new((Arc::new(kept), String::new())) });
        let boxes = follows.boxes(&home, &Arc::new(AtomicBool::new(false)));
        assert_eq!(boxes.estate.as_deref(), Some(home.join("_global").as_path()), "the reading goes where `fleet q dead-parts` reads it");
    }
}

#[cfg(test)]
mod innocent_reenter_notice_tests {
    use super::*;
    use super::test_bed::*;
    use fleetd_infra::pyjson::PyJson;
    use fleetd_land::kinds::Place;

    /// danger: revert: an innocent change's author gets a premature "went out" notice or "commit the cure on THE SAME branch" instead of waiting for re-entry and hearing the clash file only on refusal
    #[test]
    fn innocent_went_out_notice_waits_for_reenter_and_only_tells_refused_with_clash_words() {
        let landed = |change: &str, author: &str, commit: u64, parent: u64, undoes: Option<&str>| Landed {
            undoes: undoes.map(|u| ChangeId(u.into())),
            ..Landed::plain(ChangeId(change.into()), author.into(), Place { commit: oid(commit), tree: oid(commit + 100), parent: oid(parent) }, 1_000)
        };
        let root = scratch("innocent-reenter");
        let orders = root.join("orders");
        std::fs::create_dir_all(&orders).unwrap();
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({}));
        let out_set: take_out::Settings = toy_out(false);
        // Every line the engine said, in the order it said it: what the standing process prints, which is what a journal
        // holds. The order files are one name per notice, so they cannot say how many times it was said.
        let spoken: Arc<Mutex<Vec<String>>> = Arc::default();
        let say_fn = { let spoken = Arc::clone(&spoken); move |l: &str| spoken.lock().unwrap_or_else(PoisonError::into_inner).push(l.to_owned()) };
        clerk!(clerk, &root, &root, &orders, &log, &project, &out_set, &say_fn);
                let said = || spoken.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let saids = || -> Vec<(String, String)> {
            saids_in(&orders).into_iter().map(|(_, h)| (h.to.map_or_else(String::new, |w| w.seat), h.said.lines.join("\n"))).collect()
        };
        let t0 = 10_000u64;
        log.append(t0, Event::Landed(landed("bad_a", "ann", 1, 0, None))).unwrap();
        log.append(t0 + 1, Event::Landed(landed("good_b", "bob", 2, 1, None))).unwrap();
        log.append(t0 + 2, Event::Landed(landed("needs_c", "cy", 3, 2, None))).unwrap();
        let falls = falls_with_bad_a();
        log.append(t0 + 10, Event::Landed(landed("undo c", "cy", 4, 3, Some("needs_c")))).unwrap();
        log.append(t0 + 10, took_out("needs_c", oid(4), falls.clone())).unwrap();
        log.append(t0 + 11, Event::Landed(landed("undo b", "bob", 5, 4, Some("good_b")))).unwrap();
        log.append(t0 + 11, took_out("good_b", oid(5), falls)).unwrap();
        log.append(t0 + 12, Event::Landed(landed("undo a", "ann", 6, 5, Some("bad_a")))).unwrap();
        log.append(t0 + 12, took_out("bad_a", oid(6), Because::Test(TestId::try_from(["lib", "suite", "t"].map(String::from)).unwrap()))).unwrap();

        // Tick 1: ONLY guilty ann hears; innocent bob and cy wait for re-entry tries.
        let seq = clerk.tell_outs_at(0, t0 + 20).unwrap();
        let s1 = saids();
        assert_eq!(s1.len(), 1, "only guilty ann must hear before re-entry: {s1:?}");
        assert!(s1[0].0 == "ann" && s1[0].1.contains("bad_a went out of main by "), "{s1:?}");

        // Tick 2: B lands back; C clashes in lib/a.
        log.append(t0 + 30, Event::Landed(landed("good_b", "bob", 7, 6, None))).unwrap();
        let beat_b = words::Reentered { change: ChangeId("good_b".into()), out: oid(5), guilty: ChangeId("bad_a".into()), end: words::ReenterEnd::Landed { commit: oid(7) } };
        log.append(t0 + 30, beat("take_out", words::say_reenter(&beat_b))).unwrap();
        let beat_c = words::Reentered { change: ChangeId("needs_c".into()), out: oid(4), guilty: ChangeId("bad_a".into()), end: words::ReenterEnd::Conflict { paths: vec!["lib/a".into()] } };
        log.append(t0 + 31, beat("take_out", words::say_reenter(&beat_c))).unwrap();

        let _ = clerk.tell_outs_at(seq, t0 + 40).unwrap();
        let s2 = saids();
        assert!(s2.iter().all(|(seat, _)| seat != "bob"), "innocent good_b put back must get no went-out notice: {s2:?}");
        let cy = s2.iter().find(|(seat, _)| seat == "cy").map(|(_, l)| l.as_str()).expect("needs_c must hear");
        assert!(cy.contains("nothing of yours was red; bad_a, which it stands on, is out; it clashes in lib/a"), "{cy}");
        assert!(!cy.contains("commit the cure on THE SAME branch") && cy.contains("fresh lane from main"), "{cy}");

        // danger: lost-data: the engine ends between a take-out and its put-back, and the author of what is out never hears.
        let out_at = t0 + 100;
        log.append(out_at, Event::Landed(landed("late_d", "dan", 8, 7, None))).unwrap();
        log.append(out_at, Event::Landed(landed("undo d", "dan", 9, 8, Some("late_d")))).unwrap();
        log.append(out_at, took_out("late_d", oid(9), falls_with_bad_a())).unwrap();
        let upto = last_seq(&log);
        // The next process begins later than what it reads again, and holds nothing of the one before it.
        let now = out_at + TOLD_MS + WAIT_BACK_MS;
        clerk.wait_again(upto, now).unwrap();
        clerk.tell_outs_at(upto, now).unwrap();
        let s3 = saids();
        assert!(s3.iter().any(|(seat, l)| seat == "dan" && l.contains("late_d went out of main by ") && l.contains("did not finish putting it back")), "{s3:?}");
        assert!(s3.iter().all(|(seat, _)| seat != "bob"), "what is back is nobody's news: {s3:?}");

        // danger: repeat: a process that begins again says nothing already said, and nothing of a take-out whose work stands on main by another lane.
        let with_paths = |l: &Landed, paths: &[&str]| Landed { touched: Touched { paths: paths.iter().map(|p| p.to_string()).collect(), ..Default::default() }, ..l.clone() };
        let unfinished = |change: &str| said().iter().filter(|l| l.contains(&format!("{change} went out of main by ")) && l.contains("did not finish putting it back")).count();
        // A process begins twice over what is still out: dan hears it once, not once for each start.
        let upto = last_seq(&log);
        clerk.wait_again(upto, now + WAIT_BACK_MS).unwrap();
        clerk.tell_outs_at(upto, now + WAIT_BACK_MS).unwrap();
        clerk.wait_again(upto, now + 2 * WAIT_BACK_MS).unwrap();
        clerk.tell_outs_at(upto, now + 2 * WAIT_BACK_MS).unwrap();
        assert_eq!(unfinished("late_d"), 1, "a notice already said is not said again after a restart: {:?}", said());
        // danger: lost-data: eve's lane A goes out as a passenger; ten minutes later eve lands lane B, other work on the
        // same file f. Same author and same files say nothing about A: eve still hears her own take-out, once.
        let stands = |change: &str, author: &str, commit: u64, parent: u64, paths: &[&str]| with_paths(&landed(change, author, commit, parent, None), paths);
        log.append(now + 3 * WAIT_BACK_MS, Event::Landed(stands("late_e", "eve", 90, 8, &["lib/b"]))).unwrap();
        log.append(now + 3 * WAIT_BACK_MS, took_out("late_e", oid(90), falls_with_bad_a())).unwrap();
        log.append(now + 3 * WAIT_BACK_MS, Event::Landed(stands("late_e-other", "eve", 91, 90, &["lib/b"]))).unwrap();
        let upto = last_seq(&log);
        let back = now + 3 * WAIT_BACK_MS + WAIT_BACK_MS;
        clerk.wait_again(upto, back).unwrap();
        clerk.tell_outs_at(upto, back).unwrap();
        assert_eq!(unfinished("late_e"), 1, "another lane of the same author on the same file is not the work coming back: {:?}", said());
        // A landing of another author over the same files is not the work coming back: eve's own neighbour still hears.
        log.append(back, Event::Landed(stands("late_f", "fran", 92, 91, &["lib/c"]))).unwrap();
        log.append(back, took_out("late_f", oid(92), falls_with_bad_a())).unwrap();
        log.append(back, Event::Landed(stands("late_f-again", "gus", 93, 92, &["lib/c"]))).unwrap();
        let upto = last_seq(&log);
        clerk.wait_again(upto, back + WAIT_BACK_MS).unwrap();
        clerk.tell_outs_at(upto, back + WAIT_BACK_MS).unwrap();
        assert_eq!(unfinished("late_f"), 1, "another author's landing is not the work coming back: {:?}", said());

        // Two that fell together, one check behind the other: while the first ones come back, the last one's author is not sent to a fresh lane.
        let upto = last_seq(&log);
        let falls = falls_with_bad_a();
        for (n, (change, author)) in [("slow_e", "eve"), ("slow_f", "fay")].into_iter().enumerate() {
            let n = 20 + 2 * n as u64;
            log.append(now, Event::Landed(landed(change, author, n, 0, None))).unwrap();
            log.append(now, Event::Landed(landed("undo", author, n + 1, n, Some(change)))).unwrap();
            log.append(now, took_out(change, oid(n + 1), falls.clone())).unwrap();
        }
        let upto = clerk.tell_outs_at(upto, now).unwrap();
        let slow = words::Reentered { change: ChangeId("slow_e".into()), out: oid(21), guilty: ChangeId("bad_a".into()), end: words::ReenterEnd::Landed { commit: oid(30) } };
        let came = now + WAIT_BACK_MS - 1;
        log.append(came, beat("take_out", words::say_reenter(&slow))).unwrap();
        let upto = clerk.tell_outs_at(upto, now + WAIT_BACK_MS + 1).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "fay"), "it is still on its way back: {:?}", saids());
        clerk.tell_outs_at(upto, came + WAIT_BACK_MS).unwrap();
        assert!(saids().iter().any(|(seat, _)| seat == "fay") && !saids().iter().any(|(_, l)| l.contains("slow_e went out of main by ")), "{:?}", saids());

        // danger: revert: the owner takes out what is on its way back, hears "out already", and it lands a minute later.
        let said = clerk.undo(desk::Undo { project: "shop".into(), name: "late_d".into(), by: "owner".into(), why: "not this one".into(), owner: true, asker: false }, true, false).unwrap();
        assert!(said.done && said.lines[0].contains("not put back"), "{:?}", said.lines);
        assert!(log.after(upto, usize::MAX).unwrap().iter().any(|e| matches!(&e.event, Event::Stays { change, by, .. } if change.0 == "late_d" && by == "owner")), "the engine reads by this row that a person wants it out");

        // danger: revert: a tentative same-lane follower put back after `lane_alone` must not tell its author or `wait_out` that it went out.
        let t1 = came + WAIT_BACK_MS + 100;
        let upto = last_seq(&log);
        log.append(t1, Event::Landed(landed("feat", "ann", 40, 30, None))).unwrap();
        log.append(t1 + 1, Event::Landed(landed("feat~3", "gus", 41, 40, None))).unwrap();
        let from_1 = last_seq(&log);
        let sl_feat = by_the_system("it is a later landing of the same lane as feat, which goes out: Word");
        log.append(t1 + 2, Event::Landed(landed("u3", "gus", 42, 41, Some("feat~3")))).unwrap();
        log.append(t1 + 2, took_out("feat~3", oid(42), sl_feat)).unwrap();
        let upto = clerk.tell_outs_at(upto, t1 + 3).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "gus"), "tentative same-lane follower must wait: {:?}", saids());
        log.append(t1 + 4, beat("take_out", words::say_lane_alone(&ChangeId("feat".into())))).unwrap();
        log.append(t1 + 5, Event::Landed(landed("uf", "ann", 43, 42, Some("feat")))).unwrap();
        log.append(t1 + 5, took_out("feat", oid(43), by_op())).unwrap();
        let upto = clerk.tell_outs_at(upto, t1 + 6).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "gus"), "gus must stay quiet after lane_alone: {:?}", saids());
        let waited = wait_out(&log, &orders, &ChangeId("feat".into()), from_1, true, Duration::from_millis(50)).unwrap();
        assert!(waited.lines.iter().all(|l| !l.contains("feat~3")), "wait_out must drop feat~3 after lane_alone: {:?}", waited.lines);
        log.append(t1 + 7, Event::Landed(landed("feat~3", "gus", 44, 43, None))).unwrap();
        let back = words::Reentered { change: ChangeId("feat~3".into()), out: oid(42), guilty: ChangeId("feat".into()), end: words::ReenterEnd::Landed { commit: oid(44) } };
        log.append(t1 + 7, beat("take_out", words::say_reenter(&back))).unwrap();
        let upto = clerk.tell_outs_at(upto, t1 + 8).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "gus"), "gus must stay quiet after put-back: {:?}", saids());

        // Normal same-lane take-out (no lane_alone): author hears once guilty goes out, and wait_out names it.
        log.append(t1 + 10, Event::Landed(landed("ok", "ann", 50, 44, None))).unwrap();
        log.append(t1 + 11, Event::Landed(landed("ok~2", "hal", 51, 50, None))).unwrap();
        let from_2 = last_seq(&log);
        let sl_ok = by_the_system("it is a later landing of the same lane as ok, which goes out: Word");
        log.append(t1 + 12, Event::Landed(landed("uo2", "hal", 52, 51, Some("ok~2")))).unwrap();
        log.append(t1 + 12, took_out("ok~2", oid(52), sl_ok)).unwrap();
        let upto = clerk.tell_outs_at(upto, t1 + 13).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "hal"), "hal waits for ok: {:?}", saids());
        log.append(t1 + 14, Event::Landed(landed("uo", "ann", 53, 52, Some("ok")))).unwrap();
        log.append(t1 + 14, took_out("ok", oid(53), by_op())).unwrap();
        let _ = clerk.tell_outs_at(upto, t1 + 15).unwrap();
        assert!(saids().iter().any(|(seat, l)| seat == "hal" && l.contains("ok~2 went out of main by ")), "hal must hear once ok goes out: {:?}", saids());
        let waited = wait_out(&log, &orders, &ChangeId("ok".into()), from_2, true, Duration::from_millis(50)).unwrap();
        assert!(waited.lines.iter().any(|l| l.contains("with it went ok~2 by ")), "wait_out must name ok~2: {:?}", waited.lines);

        // danger: lost-data: daemon restart with `upto` between follower take-out and guilty take-out must still tell follower's author.
        let t2 = t1 + 100;
        log.append(t2, Event::Landed(landed("rst", "ann", 60, 53, None))).unwrap();
        log.append(t2 + 1, Event::Landed(landed("rst~2", "ivy", 61, 60, None))).unwrap();
        let sl_rst = by_the_system("it is a later landing of the same lane as rst, which goes out: Word");
        log.append(t2 + 2, Event::Landed(landed("ur2", "ivy", 62, 61, Some("rst~2")))).unwrap();
        log.append(t2 + 2, took_out("rst~2", oid(62), sl_rst)).unwrap();
        let upto_mid = last_seq(&log);
        log.append(t2 + 4, Event::Landed(landed("ur", "ann", 63, 62, Some("rst")))).unwrap();
        log.append(t2 + 4, took_out("rst", oid(63), by_op())).unwrap();
        clerk.wait_again(upto_mid, t2 + 5).unwrap();
        let upto = clerk.tell_outs_at(upto_mid, t2 + 6).unwrap();
        assert!(saids().iter().any(|(seat, l)| seat == "ivy" && l.contains("rst~2 went out of main by ")), "ivy must hear across restart boundary: {:?}", saids());

        // danger: revert: follower put back without `lane_alone` (earlier attempt aborted) must not be claimed by `wait_out` or re-notified across restart.
        let t3 = t2 + 100;
        log.append(t3, Event::Landed(landed("ret", "ann", 70, 63, None))).unwrap();
        log.append(t3 + 1, Event::Landed(landed("ret~2", "jay", 71, 70, None))).unwrap();
        let from_3 = last_seq(&log);
        let sl_ret = by_the_system("it is a later landing of the same lane as ret, which goes out: Word");
        log.append(t3 + 2, Event::Landed(landed("uret2", "jay", 72, 71, Some("ret~2")))).unwrap();
        log.append(t3 + 2, took_out("ret~2", oid(72), sl_ret)).unwrap();
        log.append(t3 + 3, Event::Landed(landed("ret~2", "jay", 73, 72, None))).unwrap();
        let back_ret = words::Reentered { change: ChangeId("ret~2".into()), out: oid(72), guilty: ChangeId("ret".into()), end: words::ReenterEnd::Landed { commit: oid(73) } };
        log.append(t3 + 3, beat("take_out", words::say_reenter(&back_ret))).unwrap();
        let upto_ret = last_seq(&log);
        log.append(t3 + 5, Event::Landed(landed("uret", "ann", 74, 73, Some("ret")))).unwrap();
        log.append(t3 + 5, took_out("ret", oid(74), by_op())).unwrap();
        clerk.wait_again(upto_ret, t3 + 6).unwrap();
        let _ = clerk.tell_outs_at(upto_ret, t3 + 7).unwrap();
        assert!(saids().iter().all(|(seat, _)| seat != "jay"), "jay must stay quiet when ret~2 already came back before ret went out: {:?}", saids());
        let waited = wait_out(&log, &orders, &ChangeId("ret".into()), from_3, true, Duration::from_millis(50)).unwrap();
        assert!(waited.lines.iter().all(|l| !l.contains("ret~2")), "wait_out must drop ret~2 that already came back without lane_alone: {:?}", waited.lines);

        // Put-back failed with `reentered` (no Landed, no lane_alone): `wait_out` must still drop it.
        let t4 = t3 + 100;
        log.append(t4, Event::Landed(landed("retc", "ann", 80, 74, None))).unwrap();
        log.append(t4 + 1, Event::Landed(landed("retc~2", "kim", 81, 80, None))).unwrap();
        let from_4 = last_seq(&log);
        let sl_retc = by_the_system("it is a later landing of the same lane as retc, which goes out: Word");
        log.append(t4 + 2, Event::Landed(landed("uretc2", "kim", 82, 81, Some("retc~2")))).unwrap();
        log.append(t4 + 2, took_out("retc~2", oid(82), sl_retc)).unwrap();
        let fail_retc = words::Reentered { change: ChangeId("retc~2".into()), out: oid(82), guilty: ChangeId("retc".into()), end: words::ReenterEnd::Conflict { paths: vec!["lib/a".into()] } };
        log.append(t4 + 3, beat("take_out", words::say_reenter(&fail_retc))).unwrap();
        log.append(t4 + 4, Event::Landed(landed("uretc", "ann", 83, 82, Some("retc")))).unwrap();
        log.append(t4 + 4, took_out("retc", oid(83), by_op())).unwrap();
        let waited = wait_out(&log, &orders, &ChangeId("retc".into()), from_4, true, Duration::from_millis(50)).unwrap();
        assert!(waited.lines.iter().all(|l| !l.contains("retc~2")), "wait_out must drop retc~2 settled by reentered beat: {:?}", waited.lines);
        let all_rows = all(&log);
        let ret_out_seq = all_rows.iter().find(|e| matches!(&e.event, Event::TakenOut { change, .. } if change.0 == "ret~2")).unwrap().seq;
        assert!(!lane_stayed_out(&all_rows, ret_out_seq, &ChangeId("ret~2".into()), &oid(72), "ret"), "lane_stayed_out must be false when follower landed back");
        let retc_out_seq = all_rows.iter().find(|e| matches!(&e.event, Event::TakenOut { change, .. } if change.0 == "retc~2")).unwrap().seq;
        assert!(!lane_stayed_out(&all_rows, retc_out_seq, &ChangeId("retc~2".into()), &oid(82), "retc"), "lane_stayed_out must be false when follower settled by reentered beat");
        let rooms_dir = root.join(".git/land-rooms");
        std::fs::create_dir_all(&rooms_dir).unwrap();
        let mk_change = |id: &str, tip: Oid| Change { project: "toy".into(), base: oid(80), asked_at_ms: t4, ..change(id, &tip) };
        struct WarnCase<'a> {
            name: &'a str,
            commit: u64,
            tip: u64,
            undoes: Option<&'a str>,
            landed_id: &'a str,
            file: Option<(u64, &'a str)>,
            paths: &'a [&'a str],
            want: &'a [&'a str],
        }
        let warn_cases = [
            WarnCase {
                name: "short + human + untouched + dup + cap at 3",
                commit: 201, tip: 200, undoes: None, landed_id: "warn/a",
                file: Some((201, concat!(
                    "crates/a/src/lib.rs:12:5: warning: unused import: `Foo`\n",
                    "crates/a/src/lib.rs:12:5: warning: unused import: `Foo`\n",
                    "crates/b/src/other.rs:9:1: warning: unused variable: `other`\n",
                    "b.rs:4:1: warning: suffix trap\n",
                    "warning: `a` (lib) generated 4 warnings\n",
                    "warning: unused variable: `x`\n",
                    "  --> crates/a/src/lib.rs:30:9\n",
                    "crates/a/src/lib.rs:40:1: warning: dead code: `third`\n",
                    "crates/a/src/lib.rs:50:1: warning: dead code: `fourth`\n",
                ))),
                paths: &["rust/crates/a/src/lib.rs", "rust/crates/a/src/my_lib.rs"],
                want: &[
                    "warning: crates/a/src/lib.rs:12 unused import: `Foo`",
                    "warning: crates/a/src/lib.rs:30 unused variable: `x`",
                    "warning: crates/a/src/lib.rs:40 dead code: `third`",
                ],
            },
            WarnCase {
                name: "tip fallback when landed commit file is absent",
                commit: 203, tip: 202, undoes: None, landed_id: "warn/b",
                file: Some((202, "crates/a/src/tip.rs:7:2: warning: unused import: `Bar`\n")),
                paths: &["rust/crates/a/src/tip.rs"],
                want: &["warning: crates/a/src/tip.rs:7 unused import: `Bar`"],
            },
            WarnCase { name: "absent room file says nothing", commit: 205, tip: 204, undoes: None, landed_id: "warn/c", file: None, paths: &["rust/crates/a/src/lib.rs"], want: &[] },
            WarnCase { name: "undo says nothing", commit: 207, tip: 206, undoes: Some("warn/a"), landed_id: "undo/a", file: Some((207, "crates/a/src/lib.rs:1:1: warning: unused\n")), paths: &["rust/crates/a/src/lib.rs"], want: &[] },
            WarnCase { name: "through-landing says nothing", commit: 209, tip: 208, undoes: None, landed_id: "warn/other", file: Some((209, "crates/a/src/lib.rs:1:1: warning: unused\n")), paths: &["rust/crates/a/src/lib.rs"], want: &[] },
        ];
        // Multi-part type-check files for the same commit (e.g. {part} per crate) all contribute up to 3 lines.
        std::fs::write(rooms_dir.join(format!("{}.types.11.txt", oid(213))), "crates/a/src/one.rs:5:1: warning: first part\n").unwrap();
        std::fs::write(rooms_dir.join(format!("{}.types.12.txt", oid(213))), "crates/b/src/two.rs:8:1: warning: second part\n").unwrap();
        let multi = clerk.landed_warnings(&mk_change("warn/multi", oid(212)), &with_paths(&landed("warn/multi", "ann", 213, 83, None), &["rust/crates/a/src/one.rs", "rust/crates/b/src/two.rs"]));
        assert_eq!(multi.len(), 2, "both part files must contribute: {multi:?}");
        assert!(multi.iter().any(|l| l == "warning: crates/a/src/one.rs:5 first part") && multi.iter().any(|l| l == "warning: crates/b/src/two.rs:8 second part"), "got {multi:?}");
        for case in warn_cases {
            if let Some((key, body)) = case.file {
                std::fs::write(rooms_dir.join(format!("{}.types.7.txt", oid(key))), body).unwrap();
            }
            let c = mk_change(if case.landed_id == "warn/other" { "warn/through" } else { case.landed_id }, oid(case.tip));
            let l = with_paths(&landed(case.landed_id, "ann", case.commit, 83, case.undoes), case.paths);
            let got = clerk.landed_warnings(&c, &l);
            let want: Vec<String> = case.want.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(got, want, "case {}", case.name);
        }
        // End-to-end through Clerk::left_over: warning line rides behind the landed row in .said.
        let wc = mk_change("warn/left", oid(210));
        let wl = with_paths(&landed("warn/left", "ann", 211, 83, None), &["rust/crates/a/src/left.rs"]);
        std::fs::write(rooms_dir.join(format!("{}.types.9.txt", oid(211))), "crates/a/src/left.rs:18:5: warning: unused import: `Baz`\n").unwrap();
        log.append(t4 + 20, Event::Asked(wc.clone())).unwrap();
        log.append(t4 + 21, Event::Landed(wl)).unwrap();
        let asked = Asked { from: root.clone(), branch: "warn/left".into(), tip: oid(210), base: oid(80), author: "ann".into(), author_family: "claude".into(), message: None, because: None, request: None, read_first: false, reader: None };
        let taken = orders.join("warn-left.taken");
        std::fs::write(&taken, serde_json::to_vec(&Paper::Hand(Asks::Enter { project: "toy".into(), asked })).unwrap()).unwrap();
        clerk.left_over().unwrap();
        let heard = heard_at(&orders.join("warn-left.said"));
        assert!(heard.said.done && heard.said.lines.iter().any(|l| l == "warning: crates/a/src/left.rs:18 unused import: `Baz`"), "left_over must append warning behind landed row: {:?}", heard.said.lines);

        // One case beside the flagged reads this test already asks: a seat whose record carries the `test` mark is no
        // candidate (its mark is judged before the planner's word), so NOBODY is picked and the seat then falls back to
        // the lead or the project's own name. Then NO Reading claim may be written: a claim in that name would hold
        // `lanefill.unread_readers` off a change for a reader who does not exist. The ask row still goes out.
        let seats_dir = root.join("_global").join("fleetd-front").join("seats");
        std::fs::create_dir_all(&seats_dir).unwrap();
        std::fs::write(seats_dir.join("gem-a.json"),
                       serde_json::json!({"project": "toy", "test": {"for": "task/1", "until": Option::<u64>::None}}).to_string()).unwrap();
        let flagged = Landed {
            touched: Touched { dangers: [fleetd_land::kinds::Danger::Deletes].into_iter().collect(), ..Touched::default() },
            unread: true,
            ..Landed::plain(ChangeId("flag-1".into()), "ann".into(), Place { commit: oid(900), tree: oid(901), parent: oid(899) }, 1_000)
        };
        // The clerk last ran after the first ask. A later ask of the same name is not the tip to read.
        log.append(t4, Event::Asked(mk_change("flag-1", oid(898)))).unwrap();
        let upto2 = last_seq(&log);
        log.append(now + WAIT_BACK_MS + 2, Event::Landed(Landed { asked_at_ms: t4, ..flagged })).unwrap();
        log.append(now + WAIT_BACK_MS + 3, Event::Asked(Change { asked_at_ms: t4 + 1, ..mk_change("flag-1", oid(902)) })).unwrap();
        clerk.tell_outs_at(upto2, now + WAIT_BACK_MS + 20).unwrap();
        let named = orders.join(format!("flagged-read-{}-{}.said", &oid(900).as_str()[..12], now + WAIT_BACK_MS + 2));
        let heard = heard_at(&named);
        assert!(heard.said.lines[0].contains("first-rank read (pair,"), "the ask still goes out: {:?}", heard.said.lines);
        assert!(heard.said.lines[0].contains(&format!("fleet land read {} WORDS", oid(898))), "{}", heard.said.lines[0]);
        assert!(heard.said.lines[0].contains("answer in the room"));
        assert!(!heard.said.done, "a read ask wakes who it is for: [Self::untaken] writes the @ only for a said that is not done");
        let claims = all(&log).iter()
            .filter(|e| matches!(&e.event, Event::Reading { .. })).count();
        assert_eq!(claims, 0, "nobody was picked, so no Reading claim may be written");
        assert!(heard.said.lines[0].contains("readers elsewhere: not looked at"), "where the change's own diff cannot be read the ask says so and goes out all the same: {:?}", heard.said.lines);
        assert!(heard.said.lines[0].ends_with(fleetd_land::words::READ_HOW), "the ask ends with the three points: {:?}", heard.said.lines);

        let git = |args: &[&str]| git_at(Path::new("."), args);
        let (sib, global) = (root.join("sib"), root.join("_global"));
        std::fs::create_dir_all(sib.join("lib")).unwrap();
        std::fs::write(sib.join("lib/jobs.rs"), "// its own copy\nconst JOB_PATTERN: &str = \"ship_app\";\n").unwrap();
        std::fs::write(sib.join("lib/key.py"), "settings.get('jobs.ship_app')\n").unwrap();
        // The bare name of the touched file is no reader: `next` stands everywhere.
        std::fs::write(sib.join("lib/a.txt"), "the next next.rs\n").unwrap();
        // The change itself: its const and its setting key are written anew in a file that stands already.
        let own = root.join("toy-src");
        std::fs::create_dir_all(own.join("src")).unwrap();
        std::fs::write(own.join("src/next.rs"), "const JOB_PATTERN: &str = \"ship\";\n").unwrap();
        let (sib_at, own_at) = (sib.to_str().unwrap().to_owned(), own.to_str().unwrap().to_owned());
        let commit = |at: &str| Oid::try_from(commit_all(Path::new(at), "one")).unwrap();
        git(&["init", "-q", "-b", "main", sib_at.as_str()]);
        git(&["init", "-q", "-b", "main", own_at.as_str()]);
        commit(&sib_at);
        let before = commit(&own_at);
        std::fs::write(own.join("src/next.rs"), "const JOB_PATTERN: &str = \"ship_app\";\nfn on() { get(\"jobs.ship_app\") }\n").unwrap();
        let after = commit(&own_at);
        let row = |url: &str| project_row(url).to_string();
        let rows: Vec<String> = vec![format!("toy={}", row("/x")), format!("sib={}", row(&sib_at))];
        std::fs::write(global.join("settings.json"), serde_json::to_string(&serde_json::json!({"land.next.projects": rows})).unwrap()).unwrap();
        let sib_row = PyJson::obj([("path", PyJson::str(&sib_at))]);
        let own_row = PyJson::obj([("path", PyJson::str(&own_at))]);
        let projects = PyJson::obj([("sib", sib_row), ("toy", own_row)]);
        let registry = PyJson::obj([("version", PyJson::int(1)), ("projects", projects)]);
        std::fs::write(global.join("registry.json"), fleetd_infra::pyjson::dumps(&registry)).unwrap();
        // The registry a checkout is read from is the one beside this fleet home, under the fab home this process names.
        let authored = fleetd_infra::fabhome::beside(&root).join("_global").join("registry-authored.json");
        std::fs::create_dir_all(authored.parent().unwrap()).unwrap();
        std::fs::write(&authored, r#"{"version":1,"projects":{}}"#).unwrap();
        let flagged = Landed {
            touched: Touched { dangers: [fleetd_land::kinds::Danger::Deletes].into_iter().collect(), paths: ["src/next.rs".into()].into_iter().collect(), ..Touched::default() },
            unread: true,
            ..Landed::plain(ChangeId("flag-2".into()), "ann".into(), Place { commit: after.clone(), tree: oid(911), parent: before }, 1_000)
        };
        let upto3 = last_seq(&log);
        log.append(now + WAIT_BACK_MS + 30, Event::Landed(flagged)).unwrap();
        clerk.tell_outs_at(upto3, now + WAIT_BACK_MS + 40).unwrap();
        let named = orders.join(format!("flagged-read-{}-{}.said", &after.as_str()[..12], now + WAIT_BACK_MS + 30));
        let heard = heard_at(&named);
        assert!(heard.said.lines[0].contains("lane tip missing") && !heard.said.lines[0].contains("run: fleet land read "));
        assert!(heard.said.lines[0].contains("readers elsewhere: 2: sib lib/jobs.rs:2, sib lib/key.py:1 —"), "the readers of the const and of the key in the other project are named, and nobody else: {:?}", heard.said.lines);

        let _ = upto;
    }

    /// danger: reached-people: a BY_ROW held red from an active fleet seat pings only the lead or wakes an @mention, or routes an outside/gone author to a nonexistent seat
    #[test]
    fn by_row_tells_known_active_author_and_falls_back_to_lead_for_outside_or_gone() {
        let landed = |c: &str, a: &str, k: u64| Landed::plain(ChangeId(c.into()), a.into(), Place { commit: oid(k), tree: oid(k + 100), parent: oid(k - 1) }, 1_000);
        let root = scratch("by-row");
        let (fh, orders, checkout) = (root.join("fleet"), root.join("orders"), root.join("toy"));
        let (gl, seats, arch) = (fh.join("_global"), fh.join("_global/fleetd-front/seats"), fh.join("_global/.state/seat-archive"));
        for d in [&seats, &arch, &checkout, &orders] { std::fs::create_dir_all(d).unwrap(); }
        let put = |p: PathBuf, v: serde_json::Value| std::fs::write(p, v.to_string()).unwrap();
        put(gl.join("registry.json"), serde_json::json!({"version": 1, "projects": {"toy": {"path": checkout, "kind": "git"}}}));
        put(gl.join("registry-authored.json"), serde_json::json!({"version": 1, "projects": {"toy": {"path": checkout}}}));
        put(gl.join("settings.json"), serde_json::json!({"land.red_cap.lead": "lead-seat"}));
        put(seats.join("lead-seat.json"), serde_json::json!({"seat": "lead-seat", "family": "claude", "project": "toy", "role": "lead"}));
        for (s, f) in [("author-a", "claude"), ("author-b", "codex"), ("gone-arch", "claude")] { put(seats.join(format!("{s}.json")), serde_json::json!({"seat": s, "family": f})); }
        put(arch.join("gone-arch.json"), serde_json::json!({"seat": "gone-arch", "ended": null}));
        put(seats.join("gone-ret.json"), serde_json::json!({"seat": "gone-ret", "family": "claude", "retired": true}));

        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({"reader_wait_ms": {"waited": 75_000}}));
        let out_set: take_out::Settings = toy_out(true);
        clerk!(clerk, &fh, &root, &orders, &log, &project, &out_set, &|_: &str| {});

        let (t0, test) = (20_000u64, |n: &str| TestId::try_from(["lib", "suite", n].map(String::from)).unwrap());
        let stays = |c: &str, t: u64, w: String| Event::Stays { change: ChangeId(c.into()), by: "the landing system".into(), since_ms: t, why: w, read_first: false };
        let hunted = |n: &str, k: u64, c: &str, w: String| Event::Hunted { test: test(n), first_red: oid(k), end: Ending::Held, guilty: Some(ChangeId(c.into())), why: Some(w) };
        let ha = hunted("t_a", 1, "lane/a", format!("left {BY_ROW}leave) ping @other"));
        for (i, ev) in [
            Event::Landed(landed("lane/a", "author-a", 1)), ha.clone(), ha,
            Event::Landed(landed("lane/b", &format!("author-b{}", desk::BY_HAND), 2)), stays("lane/b", t0 + 4, format!("kept {BY_ROW}leave) cc @nobody")),
            Event::Landed(landed("ext/h", "Outsider <dev@example.com>", 3)), hunted("t_e", 3, "ext/h", format!("hand {BY_ROW}only_asked)")),
            Event::Landed(landed("ext/s", "outsider", 4)), stays("ext/s", t0 + 8, format!("hand {BY_ROW}only_asked)")),
            Event::Landed(landed("lane/arch", "gone-arch", 5)), hunted("t_ar", 5, "lane/arch", format!("left {BY_ROW}leave)")),
            Event::Landed(landed("lane/ret", "gone-ret", 6)), stays("lane/ret", t0 + 12, format!("left {BY_ROW}leave)")),
            stays("lane/unk", t0 + 13, format!("left {BY_ROW}leave)")),
            Event::Hunted { test: test("t_sh"), first_red: oid(6), end: Ending::Unsteady, guilty: None, why: None },
            // A hunt that ends with no change to take out: the lead hears it once, with the job that showed the red.
            Event::Answered(Proof { check: Check::Test(test("t_nc")), place: fleetd_land::kinds::Place { commit: oid(7), tree: oid(107), parent: oid(6) }, answer: Answer::Failed, inputs: None, runner: "box-nc".into(), job: "job_nc".into(), started_ms: 0, ended_ms: 0, core_ms: 1 , tests_ms: 0}),
            Event::Hunted { test: test("t_nc"), first_red: oid(7), end: Ending::NoChange, guilty: None, why: None },
            Event::Landed(landed("lane/once", "author-a", 8)), hunted("t_once", 8, "lane/once", format!("red at one time only, it is asked again.{SAYS}FAIL: test_answer")),
            Event::Landed(landed("lane/hour", "author-a", 9)), hunted("t_hour", 9, "lane/hour", "it waits, 5 went out within the hour".into()),
            Event::Landed(landed("lane/held", "author-a", 10)), hunted("t_held", 10, "lane/held", format!("it takes another change out itself.{SAYS}FAIL: still_red")),
            Event::Landed(landed("lane/alone", "author-a", 11)), hunted("t_alone", 11, "lane/alone", format!("it does not come out alone: a.rs b.rs.{SAYS}FAIL: clash_red")),
        ].into_iter().enumerate() { log.append(t0 + i as u64, ev).unwrap(); }

        clerk.tell_outs_at(0, t0 + 30).unwrap();
        let got: Vec<(String, String, bool, String)> = saids_in(&orders).into_iter().map(|(name, h)| (name, h.to.map_or_else(String::new, |w| w.seat), h.said.done, h.said.lines.join("\n"))).collect();
        let one = |needle: &str| { let m: Vec<_> = got.iter().filter(|(_, _, _, l)| l.contains(needle)).collect(); assert_eq!(m.len(), 1, "{needle:?}: {got:?}"); m[0] };
        let a = one("lane/a by author-a");
        assert!(a.1 == "author-a" && a.0.starts_with(&format!("stays-{}-", oid(1))) && !a.3.contains('@') && a.3.contains("(at)other"), "{a:?}");
        let b = one("lane/b stays on main");
        assert!(b.1 == "author-b" && b.0.starts_with("stays-") && !b.3.contains('@') && b.3.contains("(at)nobody"), "{b:?}");
        let eh = one("ext/h by Outsider");
        assert!(eh.1 == "lead-seat" && !eh.3.contains('@') && eh.3.contains("dev(at)example.com"), "{eh:?}");
        for n in ["ext/s stays on main", "lane/arch by gone-arch", "lane/ret stays on main", "lane/unk stays on main", "shaky: lib suite t_sh"] {
            assert_eq!(one(n).1, "lead-seat", "{n:?}: {got:?}");
        }
        let nc = one("no change turns it green");
        assert_eq!(nc.1, "lead-seat", "{nc:?}");
        assert!(nc.0.starts_with("no-change-") && nc.3.contains("lib suite t_nc") && nc.3.contains("job_nc"), "{nc:?}");
        let once = one("lane/once makes the test lib suite t_once red");
        assert!(once.1 == "author-a" && once.2 && once.3.contains("The engine is still proving it and takes it out by itself if it is proven") && once.3.contains("FAIL: test_answer") && !once.3.contains("enter its cure"), "{once:?}");
        let hour = one("lane/hour makes the test lib suite t_hour red");
        assert!(hour.1 == "author-a" && hour.2 && hour.3.contains("The engine is still proving it and takes it out by itself if it is proven") && !hour.3.contains("enter its cure"), "{hour:?}");
        let held = one("lane/held makes the test lib suite t_held red");
        assert!(held.1 == "author-a" && !held.2 && held.3.contains("Next: enter its cure, or fleet land undo lane/held WHY") && held.3.contains("FAIL: still_red"), "{held:?}");
        let alone = one("lane/alone makes the test lib suite t_alone red");
        assert!(alone.1 == "author-a" && alone.3.contains("it does not come out alone: a.rs b.rs.") && alone.3.contains("a cure on top of main") && alone.3.contains("FAIL: clash_red") && !alone.3.contains("fleet land undo"), "{alone:?}");

        // danger: reached-people: a reader who hears nothing: the lead is told at the third change in a row that nobody answered, once,
        // and again only after one was answered. One let in before its wait was over says nothing of the reader.
        let (mut at, mut n) = (t0 + 100, 20u64);
        let mut lands = |held_ms: u64, because: Option<&str>, by: Option<&str>| {
            (at, n) = (at + 1_000_000, n + 1);
            let c = Change { id: ChangeId(format!("lane/w{n}")), project: "toy".into(), author: "waited".into(), author_family: "claude".into(), tip: oid(n + 1_000), base: oid(0), asked_at_ms: at,
                read: None, through: None, message: None, because: because.map(Into::into), request: None, read_first: false, reader: None };
            let upto = log.append(at, Event::Asked(c.clone())).unwrap();
            if let Some(family) = by {
                log.append(at + 1, beat("door", words::say_no(&words::No { tip: c.tip.clone(), by: format!("by-{family}"), family: family.into(), why: "w".into(), hand: None }))).unwrap();
            }
            log.append(at + held_ms, Event::Landed(landed(&c.id.0, "waited", n))).unwrap();
            clerk.tell_outs_at(upto, at + held_ms).unwrap();
            std::fs::read_dir(&orders).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("unread-in-a-row-waited-")).map(|e| serde_json::from_slice::<Heard>(&std::fs::read(e.path()).unwrap()).unwrap()).collect::<Vec<_>>()
        };
        assert!(lands(80_000, None, Some("codex")).is_empty() && lands(80_000, None, None).is_empty() && lands(80_000, Some("urgent"), None).is_empty() && lands(20_000, None, None).is_empty());
        let told = lands(80_000, None, Some("claude"));
        assert_eq!(told.len(), 1, "the third, and a word of the author's own family is no answer");
        let line = &told[0].said.lines[0];
        assert!(told[0].to.as_ref().is_some_and(|w| w.seat == "lead-seat") && !told[0].said.done && line.contains("3 changes of waited in a row") && line.contains("lane/w22") && !line.contains("lane/w24") && line.contains("by-codex"), "{line}");
        assert_eq!((lands(80_000, None, None).len(), lands(80_000, None, None).len()), (1, 1), "once per spell");
        assert_eq!([Some("codex"), None, None, None].map(|by| lands(80_000, None, by).len()), [1, 1, 1, 2], "one that was read arms it again");
    }

    /// danger: reached-people: a first red whose words name no file and whose suspects touched no test crate said
    /// "No suspect of it is known" while `fleet land heads` named them.
    #[test]
    fn a_red_whose_words_and_crate_name_none_still_names_its_suspects() {
        let landed = |change: &str, author: &str, commit: u64, paths: &[&str]| Landed {
            touched: Touched { paths: paths.iter().map(|p| p.to_string()).collect(), ..Touched::default() },
            ..Landed::plain(ChangeId(change.into()), author.into(), Place { commit: oid(commit), tree: oid(commit + 100), parent: oid(commit - 1) }, 1_000)
        };
        let root = scratch("red-suspects");
        let (fh, orders) = (root.join("fleet"), root.join("orders"));
        for d in [&fh, &fh.join("_global"), &orders] { std::fs::create_dir_all(d).unwrap(); }
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({}));
        let out_set: take_out::Settings = toy_out(true);
        clerk!(clerk, &fh, &root, &orders, &log, &project, &out_set, &|_: &str| {});

        let test = |n: &str| TestId::try_from(["shop", "suite", n].map(String::from)).unwrap();
        let red = |n: &str, first_red: u64, suspects: Vec<ChangeId>, line: &str| (heads::OpenRed {
            test: test(n), first_red: oid(first_red), since_ms: 0, last_green: None, suspects, job: String::new(), ended: None, guilty: None, kept_by: None, fails: 2,
        }, heads::RedWords { line: line.into(), diff: Default::default() });
        let mut state = RedSaid::open(&orders);
        // bad touched only product code: the words name no file and it touched no test crate, yet it is a suspect.
        state.landeds.insert(ChangeId("bad".into()), landed("bad", "ann", 1, &["src/product.py"]));
        let (r1, s1) = red("one", 1, vec![ChangeId("bad".into())], "the answer is wrong");
        clerk.tell_one(&mut state, &r1, &s1, None);
        // gone is a suspect main has no landing of: there is still no name to give.
        let (r2, s2) = red("two", 2, vec![ChangeId("gone".into())], "another wrong");
        clerk.tell_one(&mut state, &r2, &s2, None);

        let saids: Vec<Heard> = saids_in(&orders).into_iter().map(|(_, h)| h).collect();
        assert_eq!(saids.len(), 2, "{saids:?}");
        let named = saids.iter().find(|h| h.said.lines.iter().any(|l| l.contains("they are bad"))).expect("the known suspect is named");
        assert!(named.to.as_ref().is_some_and(|w| w.seat == "ann"), "{named:?}");
        assert!(named.said.lines[0].contains("not yet known which"), "{named:?}");
        let none = saids.iter().find(|h| h.said.lines.iter().any(|l| l.contains("No suspect of it is known"))).expect("the unknown one still says so");
        assert!(none.to.as_ref().is_some_and(|w| w.seat == "toy"), "{none:?}");
    }

    #[test]
    fn a_start_again_answers_with_the_private_names_lines_too() {
        let root = scratch("left-names");
        // The store is a real repository: private_names reads the manifest out of the landing's own commit, and the
        // judge out of its parent's. This parent has no judge, so the line it leaves is the "not looked at" one —
        // still a line only private_names writes, which is what left_over must carry.
        let store = root.join("store");
        std::fs::create_dir_all(store.join("export")).unwrap();
        let git = |args: &[&str]| git_at(&store, args);
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(store.join("one.txt"), "one\n").unwrap();
        let parent = Oid::try_from(commit_all(&store, "one")).unwrap();
        std::fs::write(store.join("export/manifest.json"), r#"{"author":{"name":"t","email":"t@example.invalid"},"max_file_bytes":9,"include":[{"path":"src/","why":"w"}],"exclude":[{"path":"ours/","why":"w"}]}"#).unwrap();
        let commit = Oid::try_from(commit_all(&store, "two")).unwrap();

        let (fh, orders) = (root.join("fleet"), root.join("orders"));
        for d in [&fh, &fh.join(desk::DIR), &orders] { std::fs::create_dir_all(d).unwrap(); }
        let log = Rows::open(&root.join("log.jsonl")).unwrap();
        let project: Project = toy_project(serde_json::json!({}));
        let out_set: take_out::Settings = toy_out(false);
        clerk!(clerk, &fh, &store, &orders, &log, &project, &out_set, &|_: &str| {});

        // The change was handed in and judged before this process began: its answer is the start again's to write.
        let t0 = 10_000u64;
        let change = Change { project: "toy".into(), base: oid(80), asked_at_ms: t0, ..change("names/left", &oid(210)) };
        let landed = Landed {
            touched: Touched { paths: ["src/a".to_string()].into_iter().collect(), ..Touched::default() },
            ..Landed::plain(ChangeId("names/left".into()), "ann".into(), Place { commit: commit.clone(), tree: commit, parent }, 1_000)
        };
        log.append(t0, Event::Asked(change)).unwrap();
        log.append(t0 + 1, Event::Landed(landed)).unwrap();
        let asked = Asked { from: root.clone(), branch: "names/left".into(), tip: oid(210), base: oid(80), author: "ann".into(), author_family: "claude".into(), message: None, because: None, request: None, read_first: false, reader: None };
        let taken = orders.join("names-left.taken");
        std::fs::write(&taken, serde_json::to_vec(&Paper::Hand(Asks::Enter { project: "toy".into(), asked })).unwrap()).unwrap();
        clerk.left_over().unwrap();
        let heard = heard_at(&orders.join("names-left.said"));
        assert!(heard.said.done, "the start again answers the landed change: {:?}", heard.said.lines);
        assert!(heard.said.lines.iter().any(|l| l.contains("private projects' names")), "left_over must carry the private-names lines the live answer carries: {:?}", heard.said.lines);
    }

    #[test]
    fn look_of_shows_empty_default_not_a_switch_keys_to_land_reader() {
        let root = scratch("empty-nas");
        let repo = root.join("toy");
        let cat_dir = repo.join("rust/crates/fleetd-store/src/settings");
        std::fs::create_dir_all(&cat_dir).unwrap();
        let global = root.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        let row = project_row(repo.to_str().unwrap()).to_string();
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({ "land.next.projects": [format!("toy={row}")] }).to_string(),
        )
        .unwrap();
        let git = |args: &[&str]| git_at(&repo, args);
        git(&["init", "-q"]);
        let cat = cat_dir.join("shipped_fleet.json");
        std::fs::write(
            &cat,
            r#"{"keys":{"chat.already":{"type":"words","default":[],"not_a_switch":"already present"}}}"#,
        )
        .unwrap();
        let base = Oid::try_from(commit_all(&repo, "base")).unwrap();

        std::fs::write(
            &cat,
            r#"{"keys":{
                "chat.already":{"type":"words","default":[],"not_a_switch":"already present"},
                "chat.new_feature":{"type":"words","default":[],"not_a_switch":"empty joins no room"},
                "chat.non_empty":{"type":"int","default":5,"not_a_switch":"five seconds"}
            }}"#,
        )
        .unwrap();
        let tip = Oid::try_from(commit_all(&repo, "tip")).unwrap();

        let got = look_of(&root, "toy", &base, &tip, &tip);
        assert!(
            got.contains("chat.new_feature") && got.contains("empty joins no room"),
            "land reader look_of must surface newly added empty-default not_a_switch key: {got}"
        );
        assert!(!got.contains("chat.already"), "unchanged key must not repeat: {got}");
        assert!(!got.contains("chat.non_empty"), "non-empty default must not trigger: {got}");
    }

    #[test]
    fn unread_next_empty_not_a_switch_note_ignores_merged_main_keys() {
        let root = scratch("unread-empty-nas-merge");
        let repo = root.join("toy");
        let cat_dir = repo.join("rust/crates/fleetd-store/src/settings");
        std::fs::create_dir_all(&cat_dir).unwrap();
        let git = |args: &[&str]| git_at(&repo, args);
        git(&["init", "-q", "-b", "main"]);
        let cat = cat_dir.join("shipped_fleet.json");
        let foo = repo.join("foo.txt");
        std::fs::write(
            &cat,
            r#"{"keys":{"chat.already":{"type":"words","default":[],"not_a_switch":"already present"}}}"#,
        )
        .unwrap();
        std::fs::write(&foo, "base\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);

        // Lane branches off base and makes an unrelated commit A.
        git(&["checkout", "-qb", "lane"]);
        std::fs::write(&foo, "lane1\n").unwrap();
        let a = commit_all(&repo, "lane1");

        // Meanwhile main adds chat.join_rooms (empty default + not_a_switch).
        git(&["checkout", "-q", "main"]);
        std::fs::write(
            &cat,
            r#"{"keys":{
                "chat.already":{"type":"words","default":[],"not_a_switch":"already present"},
                "chat.join_rooms":{"type":"words","default":[],"not_a_switch":"empty joins no room"}
            }}"#,
        )
        .unwrap();
        let main1 = commit_all(&repo, "main-adds-switch");

        // Lane merges main (clean merge B) and makes another unrelated commit C.
        git(&["checkout", "-q", "lane"]);
        git(&["merge", "-q", "--no-edit", &main1]);
        let clean_merge = git(&["rev-parse", "HEAD"]);
        std::fs::write(&foo, "lane2\n").unwrap();
        let c = commit_all(&repo, "lane2");

        // Lane commits [A, C] (clean merge omitted as unread::count does) and [A, B, C] (merge included)
        // must NOT attribute main's chat.join_rooms to this lane's reader.
        let note_ac = unread_empty_not_a_switch_note(&repo, &[&a, &c]);
        assert!(
            note_ac.is_none(),
            "merged main switch must not be blamed on lane [A, C]: {note_ac:?}"
        );
        let note_abc = unread_empty_not_a_switch_note(&repo, &[&a, &clean_merge, &c]);
        assert!(
            note_abc.is_none(),
            "merged main switch must not be blamed on lane [A, merge, C]: {note_abc:?}"
        );

        // When the lane itself adds an empty-default not_a_switch key after merging main,
        // only the lane's own key is named, never main's chat.join_rooms.
        std::fs::write(
            &cat,
            r#"{"keys":{
                "chat.already":{"type":"words","default":[],"not_a_switch":"already present"},
                "chat.join_rooms":{"type":"words","default":[],"not_a_switch":"empty joins no room"},
                "lane.own_key":{"type":"words","default":[],"not_a_switch":"lane empty feature"}
            }}"#,
        )
        .unwrap();
        let c_own = commit_all(&repo, "lane-adds-own");
        let note_own = unread_empty_not_a_switch_note(&repo, &[&a, &c, &c_own]).expect("lane's own key must be surfaced");
        assert!(
            note_own.contains("lane.own_key") && note_own.contains("lane empty feature"),
            "lane's own key must appear: {note_own}"
        );
        assert!(
            !note_own.contains("chat.join_rooms"),
            "main's merged key must not appear alongside lane's own key: {note_own}"
        );

        // Conflict-resolving merge where both lane and main edited shipped_fleet.json:
        // lane's pre-merge key is reported, main's key is not.
        git(&["checkout", "-qb", "lane-conflict", &a]);
        std::fs::write(
            &cat,
            r#"{"keys":{
                "chat.already":{"type":"words","default":[],"not_a_switch":"already present"},
                "lane.before_merge":{"type":"words","default":[],"not_a_switch":"added before merge"}
            }}"#,
        )
        .unwrap();
        let a2 = commit_all(&repo, "lane-before-merge");
        let merge_run = std::process::Command::new("git")
            .arg("-C").arg(&repo).args(["-c", "user.name=ann", "-c", "user.email=ann@localhost", "merge", "--no-commit", "--no-ff", &main1])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        let _ = merge_run; // expected conflict on shipped_fleet.json
        std::fs::write(
            &cat,
            r#"{"keys":{
                "chat.already":{"type":"words","default":[],"not_a_switch":"already present"},
                "chat.join_rooms":{"type":"words","default":[],"not_a_switch":"empty joins no room"},
                "lane.before_merge":{"type":"words","default":[],"not_a_switch":"added before merge"}
            }}"#,
        )
        .unwrap();
        let b_conflict = commit_all(&repo, "resolve-merge");
        let note_conflict = unread_empty_not_a_switch_note(&repo, &[&a, &a2, &b_conflict])
            .expect("lane's pre-merge key must still be surfaced");
        assert!(
            note_conflict.contains("lane.before_merge"),
            "lane's own key must appear: {note_conflict}"
        );
        assert!(
            !note_conflict.contains("chat.join_rooms"),
            "main's key must not appear even after conflict merge: {note_conflict}"
        );
    }

    #[test]
    fn renamed_agent_stand_seat_resolves_old_chat_name() {
        let home = std::env::temp_dir().join(format!("stand-seat-renamed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("_global/.state")).unwrap();
        std::fs::write(
            home.join("_global/.state/actors.json"),
            r#"{"by_name":{"old-stand":"a1"},"actors":{"a1":{"canonical_name":"new-stand"}}}"#,
        ).unwrap();
        let got = seat_in(&home, Some("old-stand"));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(got, "new-stand", "stand::seat must resolve old FLEET_CHAT_NAME through lineage");
    }
}
