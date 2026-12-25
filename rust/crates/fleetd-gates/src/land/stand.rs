//! `fleet-land`: the new landing system as one process that a person starts and stops by hand, one per project.
//!
//! The process holds the project's log and store and runs every part of the engine (fleetd-land engine.rs). Others hand it
//! orders as files in NAME.orders/ beside the log, and read the answer in a file beside the order. A process that died is
//! started again: what was asked and has no answer is entered again, the rest comes from the log.

use super::boxes::Boxes;
use super::next::{self, folder_head, ByFab};
use fleetd_infra::{crypto, fabhome};
use fleetd_land::areas::{Areas, Ask};
use fleetd_land::behind;
use fleetd_land::choose::{FromLog, Rules};
use fleetd_land::desk::{self, seat_of, Asked, Desk, BY_HAND};
use fleetd_land::engine::{self, is_own_out, Engine, Named, Order};
use fleetd_land::enter::{Door, Limits, Others};
use fleetd_land::enter_merge::{Merge, Merger, Repo, Take};
use fleetd_land::far::{self, Far};
use fleetd_land::kinds::{Answer, Because, Change, ChangeId, Check, Entered, Fault, Landed, Oid, Project, Proof, TestId, TestsBehind, Touched};
use fleetd_land::log::{Ending, Entry, Event, Log, Rows, HELD};
use fleetd_land::right::To;
use fleetd_land::seams::{Enter, Run, Time, Wall};
use fleetd_land::take_out::{self, has_said_all, Reach, Trees, BORN_RED, BY_ROW, GREEN_ON, SAYS};
use fleetd_land::hands::{Hands, Offer};
use fleetd_land::names::{self, Names};
use fleetd_land::unread_book::{self, Book};
use fleetd_land::{heads, project, right, unread, words};
use fleetd_store::settings::{catalog::Catalog, products::Product, val};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: fleet-land [--home DIR] run|stop|heads PROJECT
       fleet-land [--home DIR] enter PROJECT [DIR]
       fleet-land [--home DIR] undo PROJECT CHANGE|SHA WHY... [--preview]
       fleet-land [--home DIR] read PROJECT SHA [--area FOLDER]
       fleet-land [--home DIR] judge PROJECT CHANGE|SHA right|wrong WHY...
       fleet-land merge REPO.json TIP
       fleet-land --version
       fleet-land [--home DIR] unread PROJECT [--line | next | clean CHANGE | fix CHANGE COMMIT WHY...]
fleet land enter, undo, read and unread prove the key of the one who asks: use them. The same words here are the way out while the front is down; they carry the name of this shell, which nothing proves, and the log says so.
run stands in the foreground and lands what enter hands it, tests behind it and takes red changes out; ctrl-c or stop ends it. Its settings are _global/land/PROJECT.json under the fleet home, or under DIR for a private copy.
judge says whether the change that a red test found was the right one: so many right ones in a row, and red tests take changes out by themselves; a wrong one ends that.
unread lists what is on main owed a reading: the first rank to zero, and a sample of the day's other landings; next gives you one and keeps it for you a while; clean and fix say what you saw. A finding is a commit of your own.";

/// The settings of one standing process. There are no defaults here.
#[derive(Debug, Clone, Deserialize)]
struct Kept {
    /// Its url and trunk must be those of land.next.projects, unless the url is a folder of this machine: a private copy.
    project: Project,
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
        ByFab { fab: now.fab.clone(), repo: store.to_owned(), project: Arc::new(move || Arc::new(all.now().project.clone())), over: Arc::clone(over), lost: Arc::default() }
    }

    fn boxes(self: &Arc<Self>, store: &Path, over: &Arc<AtomicBool>) -> Boxes {
        let (now, all) = (self.now(), Arc::clone(self));
        let mut boxes = Boxes::new(self.jobs(store, over), Box::new(move || all.now().tests_jobs.clone()), now.list_wall_ms, now.tests_a_job, now.tests_first_ms);
        boxes.apart_ms = now.engine.out.apart_ms;
        boxes.estate = Some(self.home.clone());
        boxes
    }

    /// Where the chosen tests of a danger run beside its type check: one job builds them once.
    fn beside(self: &Arc<Self>, store: &Path, over: &Arc<AtomicBool>) -> Option<Arc<dyn Run>> {
        (!self.now().project.tests.is_empty()).then(|| Arc::new(self.boxes(store, over)) as _)
    }
}

/// How often a change left over from the process before is asked again after a fault, and how long after.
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
    /// The same of a pull request. Its own order, so that a process that does not know requests takes it for no push.
    Request { project: String, asked: Asked },
    Undo(desk::Undo),
    /// Drops an undo by name that is not out. Its own order, so that a process that does not know it takes it for no undo.
    Withdraw { project: String, name: String, by: String },
    Judge { project: String, name: String, by: String, right: bool, why: String },
    /// `by` has read exactly this commit.
    Read { project: String, tip: String, by: String },
    /// `by` says no to exactly this commit. Its own order, so that a process that does not know it takes it for no yes.
    No { project: String, tip: String, by: String, why: String },
    /// `by` has read one area of the project whole, as it stands at this commit of main.
    Reread { project: String, area: String, commit: String, by: String },
    /// The first of these that nobody has in hand.
    Next { project: String, offers: Vec<Offer>, by: String, family: String, hold_ms: u64 },
    ReadAfter { project: String, change: Oid, commits: Vec<Oid>, by: String, family: String, fix: Option<Oid>, why: String },
}

impl Asks {
    pub(super) fn enter(project: String, asked: Asked) -> Self {
        if asked.request.is_some() { Self::Request { project, asked } } else { Self::Enter { project, asked } }
    }

    /// The change that is handed in, if one is.
    fn change(&self) -> Option<&Asked> {
        if let Self::Enter { asked, .. } | Self::Request { asked, .. } = self { Some(asked) } else { None }
    }
}

/// What an order's file holds: an order the front signed after it proved the key of the one who asks, or one written by hand.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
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
    let order: Signed = serde_json::from_str(signed).map_err(|e| Fault(format!("a signed order does not read: {e}")))?;
    if Wall.now_ms().abs_diff(order.at_ms) > PATIENCE.as_millis() as u64 {
        return Err(Fault(format!("the order is of {}, longer ago than anybody waits. Next: ask again by fleet land", utc(order.at_ms))));
    }
    Ok(order)
}

/// An area by the folder the project gives it, and the landing whose commit begins like this. A row about any other would count
/// for nothing, and nobody would know.
fn area_at(rows: &[Entry], area: &str, commit: &str) -> Result<(String, Oid), Fault> {
    let landings = || rows.iter().rev().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None });
    let area = area.trim_end_matches('/');
    if !landings().any(|l| l.touched.parts.contains(area)) {
        return Err(Fault(format!("no change ever landed in an area {area:?}. Next: name the folder as fleet land heads prints it")));
    }
    let at = landings().map(|l| &l.place.commit).find(|c| commit.len() >= 7 && c.as_str().starts_with(commit));
    let at = at.ok_or_else(|| Fault(format!("{commit:?} is the commit of no landing. Next: name the commit of main you read, 7 signs or more")))?;
    Ok((area.to_owned(), at.clone()))
}

const LIFECYCLE_CACHE_MAX: usize = 32;

pub(crate) fn lifecycle_census() -> fleetd_infra::heap::Reading {
    fleetd_infra::heap::Reading::new("gates.land.lifecycle", "land/stand.rs:LIFECYCLE_CACHE", "shared with fleetd_land::heads::HEADS_CACHE")
        .bound(LIFECYCLE_CACHE_MAX)
        .entries(heads::cache_entries())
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
    !matches!(home.join(desk::DIR).join(format!("{name}.json")).try_exists(), Ok(false))
}

/// Hands the standing process an order in the name of the one whose key the front proved, and waits so long for its answer.
/// One that comes later is told to its author ([untaken]).
pub(super) fn hand_over(home: &Path, name: &str, mut ask: Asks, seal: &Seal, wait: Duration) -> Result<(bool, Vec<String>), Fault> {
    if let Asks::Undo(desk::Undo { name: change, .. }) = &mut ask {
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
    let signed = serde_json::to_string(&Signed { id: next_id(), at_ms: Wall.now_ms(), ask }).map_err(|e| Fault(e.to_string()))?;
    let sig = seal(&[SEALED, signed.as_bytes()].concat()).map_err(|e| Fault(format!("the order was not signed: {e}")))?;
    let paper = Paper::Signed { signed, sig };
    if let Some(said) = waited(home, name, &paper, wait)? {
        return Ok((said.done, said.lines));
    }
    let other = tip.and_then(|(tip, by)| carried(home, name, &tip, &by)).unwrap_or_default();
    Err(Fault(format!("{}{other}{}The work goes on, and its answer comes to you in the project's room. Asked again it is not done twice", words::NOT_YET, waits_on(home, name, &paper))))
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
struct Whose {
    seat: String,
    about: String,
}

/// Whose key the front proved for this order. One by hand is waited for by its shell.
fn whose(ask: &Result<Came, Fault>) -> Option<Whose> {
    let (seat, about) = match ask {
        Ok(Came::Order(Asks::Enter { asked, .. } | Asks::Request { asked, .. }, true)) => (asked.by(), asked.tip.to_string()),
        Ok(Came::Again(asked)) if seat_of(asked.by()) == asked.by() => (asked.by(), asked.tip.to_string()),
        Ok(Came::Order(Asks::Undo(desk::Undo { name, by, .. }), true)) => (by.as_str(), format!("undo {name}")),
        Ok(Came::Order(Asks::Withdraw { name, by, .. }, true)) => (by.as_str(), format!("withdraw the undo of {name}")),
        Ok(Came::Order(Asks::Read { tip, by, .. }, true)) => (by.as_str(), format!("read {tip}")),
        Ok(Came::Order(Asks::Reread { area, commit, by, .. }, true)) => (by.as_str(), format!("read {area} whole at {commit}")),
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
    to: Whose,
    name: String,
    /// One question asked again and again has as many answers, and is told once, when all of them lie there.
    pub(super) files: Vec<PathBuf>,
}

/// A change that is on main, for the front to close the room's open [ACT] rows of its lane. Its file goes when they are.
pub(super) struct Landeds {
    pub(super) project: String,
    pub(super) lane: String,
    pub(super) sha: String,
    pub(super) file: PathBuf,
}

/// A change of `lane` is on main at `sha`: a `landed-<id>` file in the project's orders dir, which the front's
/// land-told pass drains into the close of the room's open [ACT] rows of that lane. Written whole or not at all.
pub(super) fn note_landed(orders: &Path, lane: &str, sha: &str) -> Result<(), String> {
    let _ = std::fs::create_dir_all(orders); // fail-open-allow: a project no standing process ever served has none yet
    let id = next_id();
    let (new, there) = (orders.join(format!("landed-{id}.new")), orders.join(format!("landed-{id}")));
    serde_json::to_vec(&serde_json::json!({"lane": lane, "sha": sha}))
        .map_err(|e| e.to_string())
        .and_then(|t| std::fs::write(&new, t).map_err(|e| e.to_string()))
        .and_then(|()| std::fs::rename(&new, &there).map_err(|e| e.to_string()))
}

/// What the standing process said landed: one file a landing, named `landed-<id>` in the project's orders.
#[derive(Deserialize)]
struct LandedFile {
    lane: String,
    sha: String,
}

/// Every landed change no front pass has closed its [ACT] rows for yet, project by project. A marker waits out UNTAKEN
/// first, so the refusal rows it closes — told only once their answers lie that long — are in the room before it is read.
pub(super) fn landed(home: &Path) -> Vec<Landeds> {
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let mut found = Vec::new();
    for orders in listed(&home.join(desk::DIR)).filter(|p| p.extension().is_some_and(|x| x == "orders")) {
        let Some(project) = orders.file_stem().and_then(|s| s.to_str()) else { continue };
        for file in listed(&orders).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("landed-") && !n.ends_with(".new"))) {
            if !lies(&file) { continue }
            let read = || serde_json::from_slice::<LandedFile>(&std::fs::read(&file).ok()?).ok(); // fail-open-allow: gone or half written, and looked at again
            let Some(LandedFile { lane, sha }) = read() else { continue };
            found.push(Landeds { project: project.into(), lane, sha, file });
        }
    }
    found
}

/// What lay longer than this is no news: the front was away, or its author has asked again long ago.
const NEWS: Duration = Duration::from_secs(1800);

/// A no wakes its author; that a change landed after all is a plain row.
pub(super) fn untaken(home: &Path) -> Vec<Untaken> {
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let mut found = Vec::new();
    for orders in listed(&home.join(desk::DIR)).filter(|p| p.extension().is_some_and(|x| x == "orders")) {
        let Some(project) = orders.file_stem().and_then(|s| s.to_str()) else { continue };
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
            let row = if said.done { format!("fleet land, {project}, for {seat}: {text}") } else { format!("[ACT] @{seat} fleet land, {project}: {text}") };
            found.push(Untaken { project: project.into(), row, key: format!("land-told/{project}/{name}"), to, name, files });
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

/// Picks a cross-family reader for a flagged unread landing: prefers the family named for `author_fam`
/// in `land.read.pairs` (`from=to`), then round-robins across eligible seats by `turn` so one seat is never flooded.
pub(super) fn pick_flagged_reader(author: &str, author_fam: &str, seats: &[(String, String)], pairs: &[String], turn: usize) -> Option<String> {
    let mut eligible: Vec<(&str, &str)> = seats
        .iter()
        .filter(|(s, f)| fleetd_land::readers::counts(s, f, author, author_fam))
        .map(|(s, f)| (s.as_str(), f.as_str()))
        .collect();
    eligible.sort_by(|a, b| a.0.cmp(b.0));
    eligible.dedup_by(|a, b| a.0.eq_ignore_ascii_case(b.0));
    if eligible.is_empty() {
        return None;
    }
    let preferred = pairs
        .iter()
        .filter_map(|p| p.split_once('='))
        .find_map(|(from, to)| fleetd_infra::seatfamily::same_eyes(from.trim(), author_fam).then(|| to.trim()))
        .filter(|t| !t.is_empty());
    let pool: Vec<&str> = match preferred {
        Some(pref) => {
            let matched: Vec<&str> = eligible
                .iter()
                .filter(|(_, f)| fleetd_infra::seatfamily::same_eyes(f, pref))
                .map(|(s, _)| *s)
                .collect();
            if matched.is_empty() { eligible.iter().map(|(s, _)| *s).collect() } else { matched }
        }
        None => eligible.iter().map(|(s, _)| *s).collect(),
    };
    Some(pool[turn % pool.len()].to_owned())
}

const PREVIEW_LOOK: Duration = Duration::from_secs(30);

pub fn cli(args: &[String]) -> i32 {
    let mut words: Vec<&str> = args.iter().map(String::as_str).collect();
    let named = if words.first() == Some(&"--home") { words.drain(..2.min(words.len())).nth(1).map(PathBuf::from) } else { None };
    let home = || named.clone().map_or_else(home, Ok);
    let got = match words.as_slice() {
        ["run", name] => home().and_then(|h| run(&h, name)).map(|()| Said { done: true, lines: vec!["ended".into()] }),
        ["enter", name] => home().and_then(|h| enter(&h, name, Path::new("."))),
        ["enter", name, dir] => home().and_then(|h| enter(&h, name, Path::new(dir))),
        ["undo", name, "--withdraw", change] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Withdraw { project: (*name).into(), name: (*change).into(), by: seat() }), PATIENCE)),
        ["undo", name, said @ ..] => match plain(said, Some("--preview")).as_ref().and_then(|(words, asks)| Some((words.split_first()?, *asks))) {
            Some(((change, _), true)) => home().and_then(|h| preview(&h, &kept(&h, name)?.project, change)).map(|lines| Said { done: true, lines }),
            Some(((change, why), false)) if !why.is_empty() => home().and_then(|h| {
                let ask = Asks::Undo(desk::Undo { project: (*name).into(), name: (*change).into(), by: seat(), why: why.join(" "), owner: false });
                order(&h, name, &Paper::Hand(ask), PATIENCE)
            }),
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        },
        ["read", name, tip] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Read { project: (*name).into(), tip: (*tip).into(), by: seat() }), PATIENCE)),
        ["judge", name, change, word @ ("right" | "wrong"), why @ ..] if reason(why).is_some() => home().and_then(|h| {
            let ask = Asks::Judge { project: (*name).into(), name: (*change).into(), by: seat(), right: *word == "right", why: reason(why).unwrap_or_default() };
            order(&h, name, &Paper::Hand(ask), PATIENCE)
        }),
        ["read", name, commit, "--area", area] => home().and_then(|h| {
            let ask = Asks::Reread { project: (*name).into(), area: (*area).into(), commit: (*commit).into(), by: seat() };
            order(&h, name, &Paper::Hand(ask), PATIENCE)
        }),
        ["stop", name] => home().and_then(|h| stop(&h, name)),
        ["--version"] => Ok(Said { done: true, lines: vec![format!("fleet-land {}", engine::built_from())] }),
        // A rehearsal: it moves nothing.
        ["merge", repo, tip] => fleetd_land::enter_merge::say(Path::new(repo), tip).map(|lines| Said { done: true, lines }),
        ["heads", name] => home().and_then(|h| next::page(&settings(&h), &heads::of(&h.join(desk::DIR), name))).map(|lines| Said { done: true, lines }),
        ["unread", name, rest @ ..] => home().and_then(|h| unread(&h, name, &seat(), rest, &|ask| order(&h, name, &Paper::Hand(ask), PATIENCE))),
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

fn seat() -> String {
    std::env::var("FLEET_CHAT_NAME").unwrap_or_default()
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> Fault + '_ {
    move |e| Fault(format!("{}: {e}", path.display()))
}

fn orders_of(home: &Path, name: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{name}.orders"))
}

/// A local folder as url: a private copy, from which nothing gets out.
fn private(project: &Project) -> bool {
    project.url.starts_with('/')
}

fn settings(home: &Path) -> Product {
    Product::fleet(&home.join("_global"), Some(&fabhome::beside(home)), Catalog::shipped_fleet_arc())
}

/// Whether an engine that starts now would take its settings; else its own words why not.
pub(crate) fn starts(home: &Path, name: &str) -> Result<(), Fault> {
    kept(home, name).map(drop)
}

/// The room of a project, by its name.
pub(crate) fn room_of(home: &Path, fab_home: &Path, name: &str) -> Result<String, String> {
    let root = with_facts(home, |facts| right::checkout(name, facts)).map_err(|e| format!("{name}: {e}"))?;
    super::lead::room_of(home, fab_home, &root)
}

/// The projects this home's settings know. Settings that do not read are said by whoever starts, not here.
pub(crate) fn names(home: &Path) -> Vec<String> {
    let rows = next::words_of(&settings(home), project::PROJECTS).unwrap_or_default();
    rows.iter().filter_map(|row| Some(row.split_once('=')?.0.trim().to_string())).collect()
}

fn kept(home: &Path, name: &str) -> Result<Kept, Fault> {
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    let text = std::fs::read(&path).map_err(io(&path))?; // fail-open-allow: the error goes out with its path
    let kept: Kept = serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", path.display())))?;
    if kept.project.name != name || kept.log != desk::log_of(home, name) {
        return Err(Fault(format!("{}: it must name project {name} and the log {}", path.display(), desk::log_of(home, name).display())));
    }
    if !private(&kept.project) && project::named(name, &next::words_of(&settings(home), project::PROJECTS)?)? != kept.project {
        return Err(Fault(format!("{}: its project is not the row of {name} in {}. Next: make the two the same", path.display(), project::PROJECTS)));
    }
    project::check_tests_parts(&kept.project.tests_parts)?;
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
    let (global, fab_home) = (home.join("_global"), fabhome::beside(home));
    let now = Wall.now_ms() as f64 / 1000.0;
    ask(&right::Facts { global: &global, fab_home: &fab_home, trunk: &super::shared::trunk_of, slug: &crate::commitguard::hostpath::github_slug, anon_probe: None, native: &|| next::native_family(&settings(home)), now })
}

/// Asks the right first, then hands the change over.
fn enter(home: &Path, name: &str, dir: &Path) -> Result<Said, Fault> {
    let kept = kept(home, name)?;
    let dir = std::fs::canonicalize(dir).map_err(io(dir))?;
    let (entry, family) = if rehearsal(home, &kept.project) {
        let own = right::Entry { project: Some(name.into()), root: dir.clone(), lane: dir, remote: "origin".into(), branch: kept.project.trunk.clone(), url: kept.project.url.clone() };
        (own, None)
    } else {
        if let Some(said) = next::off(&settings(home), name)? {
            return Err(Fault(said));
        }
        let seat = seat();
        let entry = judged(To::Land, home, &kept.project, &seat, &dir)?;
        (entry, with_facts(home, |facts| right::family_of(&seat, facts)))
    };
    let (branch, place, loose) = folder_head(&entry)?;
    for note in super::handed_in::ask(&home.join("_global"), &entry, &kept.project, &branch, &place, None, None)? {
        eprintln!("{note}");
    }
    if loose > 0 {
        eprintln!("{loose} changed files of {} are not committed and stay here", entry.lane.display());
    }
    let asked = Asked { from: entry.lane, branch, tip: place.commit, base: place.parent, author: seat(), author_family: family.unwrap_or_else(|| "unknown".into()), message: None, because: None, request: None, read_first: false };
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
    Some(match id.as_ref().and_then(|id| now.get(&id.0)) {
        Some((what, since)) => format!("{what}, {} s so far", Wall.now_ms().saturating_sub(*since) / 1000),
        None if id.is_some() => "it is being merged with main".into(),
        None => "the process has not begun with it".into(),
    })
}

fn order(home: &Path, name: &str, paper: &Paper, wait: Duration) -> Result<Said, Fault> {
    waited(home, name, paper, wait)?.ok_or_else(|| Fault(format!("{}{}The order stands. Next: ask the same again, it gets that answer", words::NOT_YET, waits_on(home, name, paper))))
}

/// None: the answer is not there yet, and the order stands.
fn waited(home: &Path, name: &str, paper: &Paper, wait: Duration) -> Result<Option<Said>, Fault> {
    let dir = orders_of(home, name);
    std::fs::create_dir_all(&dir).map_err(io(&dir))?;
    let id = next_id();
    let (new, asked, said) = (dir.join(format!("{id}.new")), dir.join(format!("{id}.order")), dir.join(format!("{id}.said")));
    let text = serde_json::to_vec(paper).map_err(|e| Fault(e.to_string()))?;
    std::fs::write(&new, text).and_then(|()| std::fs::rename(&new, &asked)).map_err(io(&asked))?;
    let log = desk::log_of(home, name);
    // Read before the lock is probed, for the probe makes a log that is not there.
    let started_again = wrote_lately(&log, &dir);
    let idle = match Rows::lock_free(&log) {
        false => String::new(),
        true if started_again => format!("the landing process of {name} is being started again: the order waits in {}, and nothing is to be done. ", asked.display()),
        true => format!("no process stands for {name}: the order waits in {}. ", asked.display()),
    };
    eprint!("{idle}");
    let from = Instant::now();
    while from.elapsed() < wait {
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
            return Ok(Some(answer.said));
        }
        std::thread::sleep(LOOK);
    }
    let next = if started_again { "" } else { "Next: tell the seat that keeps the landing process" };
    if idle.is_empty() { Ok(None) } else { Err(Fault(format!("{}{idle}{next}", words::NOT_YET))) }
}

/// The part of the settings that says how a project's landed changes are read. The count needs nothing else of them.
#[derive(Deserialize)]
struct Reads {
    unread: Option<unread::Settings>,
}

fn reads(home: &Path, name: &str) -> Result<(PathBuf, Option<unread::Settings>), Fault> {
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    let text = std::fs::read(&path).map_err(io(&path))?; // fail-open-allow: the error goes out with its path
    let Reads { unread } = serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", path.display())))?;
    Ok((path, unread))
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
    let count = book.count(now);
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
            let sample = unread::sample(&count, &s, &project, now);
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
            let mut lines = vec![unread::line(&count, &s, &project, now)];
            lines.extend(count.unread.iter().filter(|c| c.rank == 0).map(|c| whole(c) + &c.held.as_ref().map_or(String::new(), |(who, until)| format!(" [{who} has it until {}]", utc_day(*until)))));
            if s.sample_a_day > 0 {
                lines.push(format!("sample of today ({}):", sample.today.len()));
                lines.extend(sample.today.iter().map(|l| drawn(l)));
                lines.push(format!("sample of yesterday ({}):", sample.yesterday.len()));
                lines.extend(sample.yesterday.iter().map(|l| drawn(l)));
                lines.push(format!("sample, last 7 days: read {}, found {}", sample.week_read, sample.week_found));
            }
            Ok(Said { done: true, lines })
        }
        ["--line"] => Ok(Said { done: true, lines: vec![unread::line(&count, &s, &project, now)] }),
        ["next"] => {
            let offers = unread::offers(&count, &s, &by)?;
            let mut said = send(Asks::Next { project: project.clone(), offers, by: by.clone(), family: family()?, hold_ms: s.hold_ms })?;
            if let Some(c) = said.lines.first().and_then(|id| count.unread.iter().find(|c| c.id.as_str() == id)) {
                let ids: Vec<&str> = c.commits.iter().map(Oid::as_str).collect();
                said.lines = vec![
                    whole(c),
                    format!("read: git -C {} show --remerge-diff {}", s.repo.display(), ids.join(" ")),
                    format!("then: fleet land unread clean {0}, or commit the cure, land it, and: fleet land unread fix {0} COMMIT WHY", &c.id.as_str()[..12]),
                    format!("it is yours for {} min", s.hold_ms / 60_000),
                ];
            }
            Ok(said)
        }
        ["clean", change] => {
            answer(book.named(change, now)?, None, String::new())
        }
        ["fix", change, commit, why @ ..] if reason(why).is_some() => {
            answer(book.named(change, now)?, Some(book.commit(commit)?), reason(why).unwrap_or_default())
        }
        _ => Err(Fault(UNREAD.into())),
    }
}

pub(super) const UNREAD: &str = "usage: fleet land unread [--line | --in SHA | next | clean CHANGE | fix CHANGE COMMIT WHY...] [--repo DIR]\nWhat is on main owed a reading: the first rank to zero, and a sample of the day's other landings. --in SHA lists flagged changes up to SHA that nobody of another family has read yet (exit 0 if none, exit 1 if any). next gives you one and keeps it for you a while; clean and fix say what you saw. A finding is a commit of your own.";

/// Month, day, hour and minute.
fn utc_day(ms: u64) -> String {
    fleetd_infra::time::epoch_ts((ms / 1000) as i64).get(5..16).unwrap_or_default().replace('T', " ") + "Z"
}

fn stop(home: &Path, name: &str) -> Result<Said, Fault> {
    let file = orders_of(home, name).join(STOP);
    std::fs::write(&file, seat()).map_err(io(&file))?;
    Ok(Said { done: true, lines: vec![format!("asked: {}", file.display())] })
}

const STOP: &str = "stop";
/// The question for an area that is open, beside the orders.
const AREA_ASK: &str = "area-ask.json";
const AREA_LOOK_MS: u64 = 60_000;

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
    let has = |live: &Oid, commit: &Oid| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(store).args(["merge-base", "--is-ancestor", commit.as_str(), live.as_str()]).env_remove("GIT_DIR");
        match super::git::bounded(cmd, "git", LIVE_WALL, None).0 {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    };
    let mut answered = true;
    for live in &lives {
        match (has(live, landed), has(live, out)) {
            (Some(true), Some(false)) => return format!(" It is live already (production runs {}): taking it out of main does not take it off production.", &live.as_str()[..12]),
            (Some(_), Some(_)) => {}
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
    let stop_file = orders.join(STOP);
    let desk = Desk::new(home);
    let over = Arc::new(AtomicBool::new(false));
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
            let made = Arc::new(Door::open(project.clone(), store, kept.door.clone(), others)?.with_forge(super::github::of(project)?)?);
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
    say(&Names::read(&log.after(0, usize::MAX)?).say()[0]);
    let jobs = follows.jobs(&store, &over);
    let words = |proof: &Proof| types.words(proof).or_else(|| jobs.words(proof));
    let clerk = Clerk { home, project: &kept.project, desk: &desk, parts: &parts, words: &words, log, store: &store, orders: &orders, tell, say: &say, hands: Mutex::default(), seen: Mutex::default(), reds: Mutex::new(RedSaid::open(&orders)), trees: &git, out: &kept.engine.out };
    let left = clerk.left_over()?;
    let pool = OrderPool::new(MAX_ORDER_WORKERS, |work| clerk.run_work(work));
    std::thread::scope(|s| {
        let (over, clerk, pool) = (&over, &clerk, &pool);
        for (path, ask) in left {
            pool.submit(s, Work::Finish(path, ask));
        }
        s.spawn(|| {
            // The process before this one wrote what such a job had told it, and a red told twice would pass for two.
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
            let known = Mutex::new(known);
            shop.left(&|mut heard| {
                {
                    let mut known = known.lock().unwrap_or_else(PoisonError::into_inner);
                    heard.retain(|p| known.get_mut(&(p.job.clone(), p.check.clone())).filter(|n| **n > 0).map(|n| *n -= 1).is_none());
                }
                if heard.is_empty() {
                    return;
                }
                say(&format!("{} answers of tests that the process before this one asked", heard.len()));
                if let Err(Fault(why)) = log.append_all(Wall.now_ms(), heard.into_iter().map(Event::Answered).collect()) {
                    say(&why);
                }
            });
        });
        s.spawn(|| {
            let (mut told, mut last) = (0, None);
            while !ends() {
                std::thread::sleep(LOOK);
                let now: desk::Now = door.waits_on().into_iter().map(|(c, what)| (c.0, what)).collect();
                if last.as_ref() != Some(&now) {
                    let (new, to) = (orders.join("now.new"), orders.join(desk::NOW));
                    let wrote = serde_json::to_vec(&now).map_err(std::io::Error::other).and_then(|t| std::fs::write(&new, t)).and_then(|()| std::fs::rename(&new, &to));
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
            while !ends() {
                match clerk.tell_outs(from) {
                    Ok(last) => from = last,
                    Err(Fault(why)) => say(&why),
                }
                std::thread::sleep(OUTS);
            }
        });
        if let Some(every_h) = kept.area_every_h {
            s.spawn(move || clerk.ask_for_readings(every_h.saturating_mul(3_600_000), over));
        }
        s.spawn(|| {
            // The first words of a red, to the authors of its suspects, once for each red and each line. Its own thread:
            // reading a job's words can take a while, and what went out is never held up by it.
            while !ends() {
                if let Err(Fault(why)) = clerk.tell_red_lines() {
                    say(&why);
                }
                std::thread::sleep(OUTS);
            }
        });
        s.spawn(|| {
            // What is unread is counted by whoever opens the book (unread_book.rs), so the engine opens it each beat. Its
            // own thread: the wait for the book's lock and git hold up nothing else.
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
                std::thread::sleep(OUTS);
            }
        });
        s.spawn(move || {
            while !stop_file.exists() {
                // The orders are found by name, and so is the log of whoever took this one's place: they are that one's now.
                if let Err(Fault(why)) = log.stands() {
                    say(&format!("!!!! {why}. This engine ends"));
                    break;
                }
                clerk.holds_over();
                for (path, ask) in clerk.new_orders() {
                    pool.submit(s, Work::Serve(path, ask));
                }
                std::thread::sleep(LOOK);
            }
            pool.close();
            over.store(true, Ordering::SeqCst);
            say("stops: nothing new is asked, and what is asked is called off");
        });
        // Once an hour, nice, a thread of its own rolls up the object store of every project whose packs or loose
        // objects grew past their bound (fleetd-land rollup.rs); it holds no lock the door needs.
        fleetd_land::rollup::forever(s, home, &ends, &say);
        engine.run(&hear);
    });
    log.stands()
}

/// What must be read first here, by the settings this process runs with: one without rules shows by itself.
fn read_first_line(project: &Project) -> String {
    let rules: Vec<String> = project.dangers.iter().filter(|(_, at)| !at.is_empty()).map(|(d, at)| format!("{} {}", format!("{d:?}").to_lowercase(), at.len())).collect();
    let judge = if project.judge.is_empty() { "" } else { ", and what its judge says of the lines" };
    if rules.is_empty() && judge.is_empty() {
        return "!!!! has NO danger rules: every change enters unread".into();
    }
    let how = match project.dangers_mode {
        fleetd_land::kinds::DangersMode::Flag => "lands flagged for owner veto + first-rank read (door stays read_first)",
        fleetd_land::kinds::DangersMode::ReadFirst => "is read first",
    };
    format!("{how}, by its paths: {}{judge}", if rules.is_empty() { "none".into() } else { rules.join(", ") })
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
    held: HashMap<(TestId, Oid), String>,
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
            let (new, there) = (self.ledger.with_extension("new"), self.ledger.clone());
            let text = serde_json::to_vec(&RedLedger { told: self.told.clone(), done: self.done.clone(), named: self.named.clone() }).map_err(|e| Fault(e.to_string()))?;
            std::fs::write(&new, text).map_err(io(&new))?;
            std::fs::rename(&new, &there).map_err(io(&there))?;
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

struct Clerk<'a> {
    home: &'a Path,
    project: &'a Project,
    desk: &'a Desk,
    parts: &'a desk::Parts,
    /// What the job of a red check printed.
    words: &'a (dyn Fn(&Proof) -> Option<String> + Sync),
    log: &'a Rows,
    store: &'a Path,
    orders: &'a Path,
    tell: Sender<Order>,
    say: &'a (dyn Fn(&str) + Sync),
    hands: Mutex<Hands>,
    /// The signed orders this process has read, by id.
    seen: Mutex<HashSet<String>>,
    /// The first words of each red, told once to the authors of its suspects.
    reds: Mutex<RedSaid>,
    /// The trees that say what lines a landed change touched, for the suspects a red's line names.
    trees: &'a dyn Trees,
    /// The row's limits on what goes out by itself, and its command that says what is live.
    out: &'a take_out::Settings,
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
                        self.landed(&change.id, &l.place.commit);
                    }
                    let (done, mut lines) = words::say(self.project, &change, &entered, desk::took_ms(&rows, &change, Wall.now_ms()), self.words);
                    lines.extend(self.guest(&change, &entered)?);
                    lines.extend(self.desk.beside(&change, done)?);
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

    /// The change of this commit, if it was refused only for want of a reader and has been read since.
    fn read_since(&self, tip: &str) -> Result<Option<Change>, Fault> {
        self.desk.read_since(&self.project.name, tip)
    }

    fn run_work(&self, work: Work) {
        match work {
            Work::Finish(path, ask) => self.finish(&path, ask),
            Work::Serve(path, ask) => {
                self.serve(&path, ask);
            }
        }
    }

    fn read(&self, path: &Path) -> Result<Came, Fault> {
        let text = std::fs::read(path).map_err(io(path))?; // fail-open-allow: the error goes out with its path
        let order = match serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", path.display())))? {
            Paper::Signed { signed, sig } => proven(self.home, &signed, &sig)?,
            Paper::Hand(ask) => return Ok(Came::Order(ask, false)),
        };
        if !self.seen.lock().unwrap_or_else(PoisonError::into_inner).insert(order.id) {
            return Err(Fault("this order has been served already. Next: ask again by fleet land".into()));
        }
        Ok(Came::Order(order.ask, true))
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
        for _ in 0..AGAIN_TIMES {
            let again = ask.clone();
            let waits = path.with_extension("taken").exists();
            if self.serve(path, again) || waits || ask.is_err() {
                return;
            }
            let until = Wall.now_ms() + AGAIN_MS;
            while Wall.now_ms() < until {
                if self.orders.join(STOP).exists() {
                    return;
                }
                std::thread::sleep(LOOK);
            }
        }
        (self.say)(&format!("!!!! {} still has no answer: enter it again", path.display()));
    }

    /// Whether it has its answer; a refusal is one, a fault is none.
    fn serve(&self, path: &Path, ask: Result<Came, Fault>) -> bool {
        let since = Wall.now_ms();
        let tip = match &ask {
            Ok(Came::Order(Asks::Read { tip, .. }, _)) => Some(tip.clone()),
            Ok(Came::Order(order, _)) => order.change().map(|asked| asked.tip.to_string()),
            _ => None,
        };
        let to = whose(&ask);
        let again = matches!(ask, Ok(Came::Again(_)));
        let done = ask.and_then(|ask| match ask {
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
            Came::Order(Asks::Request { project, asked }, true) if project == self.project.name => {
                self.may(To::Land, asked.by())?;
                self.enter(Asked { from: self.project.url.clone().into(), ..asked }, false)
            }
            Came::Order(Asks::Request { .. }, false) => Err(Fault("a request is asked for by fleet land enter --request alone".into())),
            Came::Order(Asks::Read { project, tip, mut by }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let family = |name: &str| with_facts(self.home, |facts| right::family_of(seat_of(name), facts));
                let (mut lines, on_main) = self.desk.read(self.project, &tip, &by, &family, &Wall)?;
                if !on_main && self.read_since(&tip)?.is_some() {
                    lines.push("it was refused only for want of this, and goes in by itself now".into());
                }
                Ok(Said { done: true, lines })
            }
            Came::Order(Asks::No { project, tip, mut by, why }, proved) if project == self.project.name => {
                if proved {
                    self.may(self.reads(), &by)?;
                }
                by.push_str(mark(proved));
                let family = |name: &str| with_facts(self.home, |facts| right::family_of(seat_of(name), facts));
                let (lines, done) = self.desk.no(self.project, &tip, &by, &why, &family, &Wall)?;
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
            Came::Order(Asks::Undo(desk::Undo { project, name, by, why, owner }), proved) if project == self.project.name => {
                self.undo(&name, by, why + mark(proved), owner && proved)
            }
            Came::Order(Asks::Withdraw { project, name, by }, proved) if project == self.project.name => {
                self.may(To::Land, &by)?;
                Ok(Said { done: true, lines: vec![desk::withdraw(self.log, &name, &(by + mark(proved)), since)?] })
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
                let line = format!("{by} ({family}) has read {}: {}", change, fix.as_ref().map_or("clean".into(), |f| format!("fixed by {f}: {why}")));
                self.log.append(since, Event::ReadAfter { change, commits, by, family, fix, why })?;
                Ok(Said { done: true, lines: vec![line] })
            }
            _ => Err(Fault(format!("this process stands for {}", self.project.name))),
        });
        let answered = done.is_ok();
        // What the stop cut short is no answer: the order stays taken, and the next process gives its author one.
        if !answered && self.orders.join(STOP).exists() {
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
        let (new, there) = (path.with_extension("answer"), path.with_extension("said"));
        let wrote = serde_json::to_vec(&Heard { said, to }).map_err(std::io::Error::other).and_then(|t| std::fs::write(&new, t)).and_then(|()| std::fs::rename(&new, &there));
        if let Err(e) = wrote {
            (self.say)(&format!("{}: {e}", there.display()));
        }
        let _ = std::fs::remove_file(path.with_extension("taken")); // fail-open-allow: a taken order that stays is served by nobody
    }

    /// The newest jobs up to that row which answered this test, each with its answer and its commit.
    fn jobs(&self, test: &TestId, upto: u64) -> Result<String, Fault> {
        let mut jobs: Vec<String> = Vec::new();
        for e in self.log.after(0, usize::MAX)?.iter().rev().filter(|e| e.seq <= upto) {
            let push = |jobs: &mut Vec<String>, said: &str, commit: &Oid, job: &str, runner: &str| {
                let line = format!("{said} at {} in {job} on {runner}", commit.as_str().get(..10).unwrap_or_default());
                if !jobs.contains(&line) {
                    jobs.push(line);
                }
            };
            match &e.event {
                Event::Answered(p) => {
                    let said = match p.answer {
                        Answer::Passed => "green",
                        Answer::Failed => "red",
                        Answer::NotAnswered(_) => continue,
                    };
                    if p.check == Check::Test(test.clone()) {
                        push(&mut jobs, said, &p.place.commit, &p.job, &p.runner);
                    }
                }
                Event::PassedBatch(b) => {
                    if b.tests.iter().any(|item| item.test == *test) {
                        push(&mut jobs, "green", &b.place.commit, &b.job, &b.runner);
                    }
                }
                _ => continue,
            }
            if jobs.len() == JOBS_SHOWN {
                break;
            }
        }
        Ok(jobs.join("; "))
    }

    /// A line for whoever leads the land of this project, by the name its file has once.
    fn tell_lead(&self, name: String, line: &str) {
        let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
        // A name in it wakes nobody but the seat it is for.
        let lines = vec![line.replace('@', "(at)")];
        self.answer(&self.orders.join(&name), Said { done: false, lines }, Some(Whose { seat, about: name }));
    }

    /// Tells the author of a change that went out, or that a red test proves guilty: nobody waits for such a word.
    /// The number of the last row it looked at.
    /// And tells whoever leads the land of what came past the door and is red by the look for secrets.
    fn tell_outs(&self, from: u64) -> Result<u64, Fault> {
        // By what a fold of the log leaves as it is. A row's number is not that: a process that begins right after a fold told twice.
        let named = |commit: &Oid, whose: &str, at_ms: u64| format!("{commit}-{at_ms}-{}", &crypto::sha256_hex(whose.as_bytes())[..12]);
        let new = self.log.after(from, usize::MAX)?;
        let has_flagged = new.iter().any(|e| matches!(&e.event, Event::Landed(l) if l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty()));
        let (mut asked_tip, mut flagged_turn, pairs, seats) = if has_flagged {
            let all = self.log.after(0, usize::MAX)?;
            let mut tips: HashMap<ChangeId, Oid> = HashMap::new();
            let mut prior = 0usize;
            for row in &all {
                match &row.event {
                    Event::Asked(c) if c.through.is_none() => {
                        tips.insert(c.id.clone(), c.tip.clone());
                    }
                    Event::Landed(l) if row.seq <= from && l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty() => {
                        prior += 1;
                    }
                    _ => {}
                }
            }
            let fab = Product::fab(&fabhome::beside(self.home), Some(&self.home.join("_global")), Catalog::shipped_fab());
            let pairs = next::words_of(&fab, "land.read.pairs").unwrap_or_default();
            let seats = with_facts(self.home, |facts| super::alone::may_read(self.project, facts)).unwrap_or_default();
            (tips, prior, pairs, seats)
        } else {
            (HashMap::new(), 0, Vec::new(), Vec::new())
        };
        for e in &new {
            if let Event::Asked(c) = &e.event {
                if c.through.is_none() {
                    asked_tip.insert(c.id.clone(), c.tip.clone());
                }
            }
            if let Event::Landed(l) = &e.event {
                if l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty() {
                    let author = seat_of(&l.author);
                    let author_fam = with_facts(self.home, |facts| right::family_of(author, facts))
                        .unwrap_or_else(|| self.project.family_of(author, fleetd_land::readers::UNKNOWN));
                    let reader = pick_flagged_reader(author, &author_fam, &seats, &pairs, flagged_turn);
                    flagged_turn += 1;
                    let seat = reader.or_else(|| self.lead()).unwrap_or_else(|| self.project.name.clone());
                    let read_target = asked_tip.get(&l.change).unwrap_or(&l.place.commit);
                    let dangers: Vec<String> = l.touched.dangers.iter().map(|d| format!("{d:?}").to_lowercase()).collect();
                    let urgent = if l.touched.dangers.iter().any(|d| d.veto_rank() == 0) { "URGENT (deletes/migration — read before live) " } else { "" };
                    let stem = format!("flagged-read-{}-{}", &l.place.commit.as_str()[..12], e.at_ms);
                    let line = format!(
                        "[ACT] {urgent}first-rank read, {}: {} (lane tip {}, landed {}) by {author} landed flagged unread ({}) — run: fleet land read {} WORDS",
                        self.project.name,
                        l.change.0,
                        read_target,
                        l.place.commit,
                        dangers.join(", "),
                        read_target
                    );
                    self.answer(&self.orders.join(&stem), Said { done: true, lines: vec![line] }, Some(Whose { seat, about: stem }));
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
            if let Some(none) = if let Event::Beat { did, .. } = &e.event { words::no_answer(did) } else { None } {
                let first = crypto::sha256_hex(none.tests.first().map(ToString::to_string).unwrap_or_default().as_bytes());
                let name = format!("no-answer-{}-{}", e.at_ms, &first[..12]);
                let seat = self.lead().unwrap_or_else(|| self.project.name.clone());
                let job = if none.job.is_empty() { String::new() } else { format!("; fab job log {}", none.job) };
                let line = format!("no verdict is a red: two rounds in a row got no answer of {} on {}; its job says \"{}\"{job}. Nothing goes out for it", words::first_tests(&none.tests, none.of), self.project.trunk, none.words);
                self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
                continue;
            }
            // A row's limits name a change to whoever leads the land: its author may be nobody we know.
            match &e.event {
                Event::Stays { change, why, .. } if why.contains(BY_ROW) => {
                    let line = format!("{} stays on {}: {why}", change.0, self.project.trunk);
                    self.tell_lead(format!("stays-{}", &crypto::sha256_hex(line.as_bytes())[..12]), &line);
                    continue;
                }
                Event::Hunted { test, first_red, guilty: Some(change), why: Some(why), .. } if why.contains(BY_ROW) => {
                    if self.log.after(0, usize::MAX)?.iter().any(|old| old.seq < e.seq && old.event == e.event) {
                        continue;
                    }
                    let author = self.log.after(0, usize::MAX)?.iter().rev().find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| l.author.clone()) } else { None }).unwrap_or_default();
                    let line = format!("{} by {author} makes the test {test} red and is still on {}: {why} ({})", change.0, self.project.trunk, self.jobs(test, e.seq)?);
                    self.tell_lead(format!("stays-{first_red}-{}", &crypto::sha256_hex(format!("{test}{}", change.0).as_bytes())[..12]), &line);
                    continue;
                }
                // With limits on, whoever leads the land hears the shaky by name: a red that passed when it was asked again.
                Event::Hunted { test, first_red, end, guilty: None, why } if (self.out.only_asked || !self.out.leave.is_empty()) && (*end == Ending::Unsteady || why.as_deref().is_some_and(|w| w.starts_with(&format!("{GREEN_ON}{first_red}")))) => {
                    let line = format!("shaky: {test} was red on {} and passed when it was asked again. Nothing was taken out ({})", self.project.trunk, self.jobs(test, e.seq)?);
                    self.tell_lead(format!("shaky-{first_red}-{}", &crypto::sha256_hex(test.to_string().as_bytes())[..12]), &line);
                    continue;
                }
                _ => {}
            }
            let (change, name, line, by) = match &e.event {
                Event::TakenOut { change, commit, because, .. } => {
                    let (why, by) = match because {
                        Because::Test(test) => (format!("the test {test} is red with it ({})", self.jobs(test, e.seq)?), ""),
                        Because::Word { by, why } => (format!("{by}: {why}"), seat_of(by)),
                    };
                    let or = if is_own_out(because) { " If it was the wrong one, enter it again as it is: that brings it back once" } else { "" };
                    let landed = self.log.after(0, usize::MAX)?.iter().rev().filter(|r| r.seq < e.seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| l.place.commit.clone()) } else { None });
                    let live = landed.map_or_else(String::new, |landed| live_says(&self.out.live_at, self.store, &landed, commit));
                    (change, named(commit, &change.0, e.at_ms), format!("{} went out of {} by {commit}: {why}.{live} {}{or}", change.0, self.project.trunk, words::say_cure_next(desk::branch_of(change))), by)
                }
                // A hunt that comes to the same again has nothing new to tell.
                Event::Hunted { guilty: Some(_), .. } if self.log.after(0, usize::MAX)?.iter().any(|old| old.seq < e.seq && old.event == e.event) => continue,
                // The tests one change brought red are one thing to cure: the first of them is told.
                Event::Hunted { guilty: Some(change), why: Some(why), .. } if why.starts_with(BORN_RED) && told_born(&self.log.after(0, usize::MAX)?, e.seq, change) => continue,
                Event::Hunted { test, first_red, end, guilty: Some(change), why } => {
                    let next = match (why.as_deref().filter(|why| has_said_all(*end, Some(why))), why.as_deref().and_then(|why| why.split_once(SAYS))) {
                        (Some(why), _) => format!(": {why}"),
                        (None, Some((_, line))) => format!(".{SAYS}{line}. Next: enter its cure, or fleet land undo {} WHY", change.0),
                        (None, None) => format!(". Next: enter its cure, or fleet land undo {} WHY", change.0),
                    };
                    (change, named(first_red, &test.to_string(), e.at_ms), format!("{} makes the test {test} red and is still on {}{next}", change.0, self.project.trunk), "")
                }
                _ => continue,
            };
            let rows = self.log.after(0, usize::MAX)?;
            let author = rows.iter().rev().filter(|r| r.seq <= e.seq).find_map(|r| if let Event::Landed(l) = &r.event { (l.change == *change && l.undoes.is_none()).then(|| seat_of(&l.author).to_owned()) } else { None });
            let Some(seat) = author.filter(|a| !a.is_empty() && a != by) else { continue };
            self.answer(&self.orders.join(&name), Said { done: false, lines: vec![line] }, Some(Whose { seat, about: name }));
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
                Event::Beat { part, did, ended, .. } if part == behind::PART => {
                    round_ended |= ended.is_some() || behind::tally(did).is_some_and(|t| t.due == 0);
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
        let mut pending: Vec<(heads::OpenRed, String)> = Vec::new();
        for red in state.reader.open() {
            let of = (red.test.clone(), red.first_red.clone());
            // The first failure on a head may be a flake; the second, without a pass between, is the red confirmed.
            // Not settled: red again after the take-out, it is told.
            if state.done.contains(&of) || red.fails < 2 || taken_out(&state, &red) {
                continue;
            }
            if let Some(line) = state.held.get(&of) {
                pending.push((red, line.clone()));
                continue;
            }
            let Some(proof) = state.proofs.get(&of) else {
                state.done.insert(of);
                state.dirty = true;
                continue;
            };
            // The reds lock is held while the job's words are fetched: harmless with this its only taker; were that to
            // change, the words would be read before the lock is taken.
            let Some(words) = (self.words)(proof) else {
                let tries = state.tries.entry(of.clone()).or_default();
                *tries += 1;
                if *tries >= TRIES {
                    state.done.insert(of);
                    state.dirty = true;
                }
                continue;
            };
            let Some(line) = heads::red_says(&words, &red.test) else {
                state.done.insert(of);
                state.dirty = true;
                continue;
            };
            if state.told.contains(&line) {
                state.done.insert(of);
                state.dirty = true;
                continue;
            }
            match moved_on(&state, &red, &line) {
                Some(moved) => self.tell_one(&mut state, &red, &line, Some(moved)),
                None => pending.push((red, line)),
            }
        }
        // Reds that first ran red on one head and are told together: MANY REDS names the head, so its singles are not told
        // one by one — one line says the commonest words, the suspects and how many.
        let mut groups: BTreeMap<Oid, Vec<(heads::OpenRed, String)>> = BTreeMap::new();
        for (red, line) in pending {
            groups.entry(red.first_red.clone()).or_default().push((red, line));
        }
        for (head, members) in groups {
            let (mut wait, fresh): (Vec<_>, Vec<_>) = members.into_iter().partition(|(red, line)| self.told_of(&state, red, line));
            if fresh.len() >= engine::many::MANY_REDS {
                self.tell_many(&mut state, &head, fresh);
            } else {
                for (red, line) in fresh {
                    if self.told_of(&state, &red, &line) {
                        wait.push((red, line));
                    } else {
                        self.tell_one(&mut state, &red, &line, None);
                    }
                }
            }
            if round_ended && !wait.is_empty() {
                self.tell_more(&mut state, &head, wait);
            } else {
                state.held.extend(wait.into_iter().map(|(red, line)| ((red.test, red.first_red), line)));
            }
        }
        state.flush()
    }

    /// Whom a red's line names: up to six suspects its words name (true), else those who touched its crate, newest first.
    fn suspects<'s>(&self, state: &'s RedSaid, red: &heads::OpenRed, line: &str) -> (Vec<&'s Landed>, bool) {
        let all: Vec<&Landed> = red.suspects.iter().filter_map(|c| state.landeds.get(c)).collect();
        let named = heads::named_by(line, &all, self.trees, RED_NAMED);
        if named.is_empty() {
            (red.suspects.iter().rev().filter_map(|c| state.landeds.get(c)).filter(|l| touches_crate(l, &red.test)).take(RED_NAMED).collect(), false)
        } else {
            (named.into_iter().map(|n| all[n]).collect(), true)
        }
    }

    /// Whether a suspect of this red is named already on its head.
    fn told_of(&self, state: &RedSaid, red: &heads::OpenRed, line: &str) -> bool {
        state.named.get(&red.first_red).is_some_and(|told| self.suspects(state, red, line).0.iter().any(|l| told.contains(&l.change)))
    }

    /// The reds of one head that waited because their suspects were named there already: one line for all of them.
    fn tell_more(&self, state: &mut RedSaid, head: &Oid, members: Vec<(heads::OpenRed, String)>) {
        /// At most this many tests the line names.
        const TESTS: usize = 10;
        let told = state.named.get(head);
        let mut shared: BTreeMap<&str, &Landed> = BTreeMap::new();
        for (red, line) in &members {
            for l in self.suspects(state, red, line).0.into_iter().filter(|l| told.is_some_and(|t| t.contains(&l.change))) {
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
        for (red, line) in members {
            state.told.insert(line);
            state.held.remove(&(red.test.clone(), red.first_red.clone()));
            state.done.insert((red.test, red.first_red));
        }
        state.dirty = true;
    }

    /// One red's own line, told once to the authors of its suspects — or to nobody when a landing after its first-red
    /// head already touched the file it names or the test's own: main has moved on, and its answer comes with the next
    /// round. It accuses nobody and takes nothing out; the hunt goes on as it did.
    fn tell_one(&self, state: &mut RedSaid, red: &heads::OpenRed, line: &str, moved: Option<(Landed, String, u64)>) {
        let (picked, by_line) = self.suspects(state, red, line);
        let ids: Vec<ChangeId> = picked.iter().map(|l| l.change.clone()).collect();
        let commit = red.first_red.as_str().get(..12).unwrap_or_default();
        let job = if red.job.is_empty() { String::new() } else { format!("; fab job log {}", red.job) };
        let first = crypto::sha256_hex(line.as_bytes());
        let head = format!("first red of {} on {} at {commit}: its job says \"{line}\"", red.test, self.project.trunk);
        let (mut text, stem, mut to) = self.red_said(&first[..12], head, &picked, by_line, &job, false);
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
    fn tell_many(&self, state: &mut RedSaid, head: &Oid, members: Vec<(heads::OpenRed, String)>) {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, line) in &members {
            *counts.entry(line.as_str()).or_default() += 1;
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
        let named = heads::named_by(line, &held, self.trees, RED_NAMED);
        let (picked, by_line): (Vec<&Landed>, bool) = if named.is_empty() {
            // The line's words name none of them: those who touched a member's crate, newest first.
            (suspects.iter().rev().filter_map(|c| state.landeds.get(c)).filter(|l| members.iter().any(|(red, _)| touches_crate(l, &red.test))).take(RED_NAMED).collect::<Vec<_>>(), false)
        } else {
            (named.into_iter().map(|n| held[n]).collect::<Vec<_>>(), true)
        };
        let n = members.len();
        let commit = head.as_str().get(..12).unwrap_or_default();
        let first = crypto::sha256_hex(format!("{head}:{line}").as_bytes());
        let what = format!("first reds of {n} tests on {} at {commit}: their jobs' commonest says \"{line}\" ({share} of {n})", self.project.trunk);
        let (text, stem, to) = self.red_said(&first[..12], what, &picked, by_line, "", true);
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
    /// for the land's lead when none is known. `first` is the stem's first half; `many` says it or them.
    fn red_said(&self, first: &str, what: String, picked: &[&Landed], by_line: bool, job: &str, many: bool) -> (String, String, Option<Whose>) {
        let (none, unnamed, alone) = if many {
            ("them", "Its words name none of its suspects; the ones who touched a member's crate are", "for them alone")
        } else {
            ("it", "Its words name none of its suspects; the ones who touched its crate are", "for it alone")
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
            let suspects = picked.iter().map(|l| l.change.0.as_str()).collect::<Vec<_>>().join(", ");
            let names = if by_line { "It names one of".to_owned() } else { unnamed.to_owned() };
            (format!("{what}. {names} {suspects} — not yet known which. Nobody is accused and nothing goes out {alone}{job}"), Some(Whose { seat: seats.join(", "), about: stem.clone() }))
        };
        (text, stem, to)
    }

    /// The seat that leads this land, for a red whose suspects name nobody: the room's one line is addressed to it.
    fn lead(&self) -> Option<String> {
        let root = with_facts(self.home, |facts| right::checkout(&self.project.name, facts)).ok()?;
        let at = Wall.now_ms() as f64 / 1000.0;
        super::lead::land_lead(self.home, &fabhome::beside(self.home), &root, at).map(|(seat, _)| seat)
    }

    fn enter(&self, asked: Asked, by_itself: bool) -> Result<Said, Fault> {
        let (change, entered) = if by_itself {
            let ends = words::say_replaced(&asked);
            let Some(went) = self.desk.enter_again(self.project, asked, self.parts, &Wall)? else { return Ok(Said { done: false, lines: vec![ends] }) };
            went
        } else {
            self.desk.enter(self.project, asked, self.parts, &Wall)?
        };
        let (done, mut lines) = words::say(self.project, &change, &entered, self.desk.took_ms(&change, Wall.now_ms())?, self.words);
        lines.extend(self.guest(&change, &entered)?);
        lines.extend(self.desk.beside(&change, done)?);
        if let Entered::Landed(l) = &entered {
            self.landed(&change.id, &l.place.commit);
        }
        Ok(Said { done, lines })
    }

    /// One area at a time read as a whole, asked of one reader (areas.rs). The log is folded once and then as it grows; the
    /// question that is open is in a file, so a process that starts again asks it no second time.
    fn ask_for_readings(&self, every_ms: u64, over: &AtomicBool) {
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
            std::thread::sleep(OUTS);
        }
    }

    fn ask_for_one(&self, areas: &Areas, last: &mut Option<Ask>, every_ms: u64, file: &Path) -> Result<(), Fault> {
        let fab = Product::fab(&fabhome::beside(self.home), Some(&self.home.join("_global")), Catalog::shipped_fab());
        // The deadline and the pairs of the other readings.
        let deadline_ms = fab.lookup("land.read.deadline_s", None).and_then(|(v, _)| val::to_serde(&v).as_u64()).ok_or_else(|| Fault("the setting land.read.deadline_s does not read".into()))?.saturating_mul(1000);
        let pairs = next::words_of(&fab, "land.read.pairs")?;
        let now = Wall.now_ms();
        let family = |seat: &str| with_facts(self.home, |facts| right::family_of(seat, facts));
        let ask = areas.due(last.as_ref(), now, every_ms, deadline_ms, &mut |area, passed| {
            // Only one who may say "read" of an area is asked for it.
            areas.readers(area, passed, now, deadline_ms, &family, &pairs).into_iter().find(|seat| self.may(To::Land, seat).is_ok())
        });
        let Some(ask) = ask else { return Ok(()) };
        let Some(words) = areas.question(&ask) else { return Ok(()) };
        // Written before it is asked: a question lost goes to the next after the deadline, and none is asked twice.
        let new = file.with_extension("new");
        serde_json::to_vec(&ask).map_err(std::io::Error::other).and_then(|t| std::fs::write(&new, t)).and_then(|()| std::fs::rename(&new, file)).map_err(io(file))?;
        let stem = format!("area-ask-{}", ask.at_ms);
        let to = Whose { seat: ask.seat.clone(), about: stem.clone() };
        self.answer(&self.orders.join(stem), Said { done: false, lines: vec![words] }, Some(to));
        *last = Some(ask);
        Ok(())
    }

    /// A change is on main: a file the front's land-told pass turns into the close of the room's open [ACT] rows of
    /// its lane. It stays until that pass has it, so a close that fails is tried again.
    fn landed(&self, change: &ChangeId, commit: &Oid) {
        if let Err(e) = note_landed(self.orders, &change.0, commit.as_str()) {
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
    /// `owner_proved` is true ONLY when the front verified the owner (`identity.add`, no seat) AND signed the order.
    fn undo(&self, name: &str, by: String, why: String, owner_proved: bool) -> Result<Said, Fault> {
        let by = Named::try_from(by).map_err(Fault)?;
        if !owner_proved {
            self.may(To::Land, by.as_str())?;
        }
        let rows = self.log.after(0, usize::MAX)?;
        let name = &desk::full_name(&rows, name)?;
        match desk::only_through(&rows, name) {
            Some((by, None)) => return Err(Fault(words::say_through(name, &by))),
            Some((by, Some(out))) => return Ok(Said { done: true, lines: vec![words::say_gone(name, &by, &out)] }),
            None => {}
        }
        let Some((at, Landed { change, .. })) = desk::to_undo(&rows, name, Wall.now_ms())? else { return Err(unnamed(name, &self.project.name)) };
        if let Some(commit) = rows[at..].iter().find_map(|e| if let Event::TakenOut { change: c, commit, .. } = &e.event { (c == change).then_some(commit) } else { None }) {
            return Ok(Said { done: true, lines: vec![format!("out of main already: {} by {commit}", change.0)] });
        }
        let from = rows.last().map_or(0, |e| e.seq);
        self.tell.send(Order::Out { change: change.clone(), by, why }).map_err(|_| Fault("the engine has ended".into()))?;
        let from_then = Instant::now();
        // Asked before, it is on its way.
        let mut bad = fleetd_land::bad::Bad::default();
        bad.read(&rows);
        let mut accepted = bad.named().contains_key(change);
        // Until the name is in the log this order's file is all that says it: so an order that is not accepted yet has no answer, and the next process serves it again.
        while from_then.elapsed() < PATIENCE || !accepted {
            let new = self.log.after(from, usize::MAX)?;
            for e in &new {
                match &e.event {
                    Event::TakenOut { change: c, commit, .. } if c == change => {
                        let with = desk::went_with(&new, change, commit);
                        let back = words::brought_back(&self.log.after(from, usize::MAX)?, commit);
                        return Ok(Said { done: true, lines: std::iter::once(format!("out of main: {} by {commit}", c.0)).chain(back).chain(words::say_with(&with)).collect() });
                    }
                    Event::Stays { change: c, .. } if c == change => accepted = true,
                    _ => {}
                }
            }
            if self.orders.join(STOP).exists() {
                return Err(Fault(format!("{} is not out yet and this process stops", change.0)));
            }
            std::thread::sleep(LOOK);
        }
        Err(Fault(format!("{} is not out yet; the engine goes on with it", change.0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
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
}

#[cfg(all(test, target_os = "linux"))]
mod untaken_stale_tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn untaken_reaps_stale_said_files_without_rereading_them_on_every_tick() {
        let root = std::env::temp_dir().join(format!("g5-stand-untaken-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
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
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn waited_lock_probe_does_not_read_large_land_log() {
        let root = std::env::temp_dir().join(format!("g5-stand-waited-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let log_path = desk::log_of(&root, "toy");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        // Seed a ~3 MiB valid landing log so Rows::open() has to read megabytes if called as a lock probe.
        {
            let rows = Rows::open(&log_path).unwrap();
            let pad = "p".repeat(1024);
            let mut batch = Vec::with_capacity(2048);
            for i in 0..2048 {
                batch.push(Event::Beat { part: "behind".into(), round: i, did: format!("tick-{i}-{pad}"), ended: None });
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
        let _ = std::fs::remove_dir_all(&root);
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
        // Prefers codex over gemini for claude author, and alternates codex-a / codex-b by turn.
        assert_eq!(pick_flagged_reader("ann", "claude", &seats, &pairs, 0).as_deref(), Some("codex-a"));
        assert_eq!(pick_flagged_reader("ann", "claude", &seats, &pairs, 1).as_deref(), Some("codex-b"));
        assert_eq!(pick_flagged_reader("ann", "claude", &seats, &pairs, 2).as_deref(), Some("codex-a"));
        // Without a matching pair, rotates across all cross-family readers (codex-a, codex-b, gem-a).
        assert_eq!(pick_flagged_reader("ann", "claude", &seats, &[], 0).as_deref(), Some("codex-a"));
        assert_eq!(pick_flagged_reader("ann", "claude", &seats, &[], 1).as_deref(), Some("codex-b"));
        assert_eq!(pick_flagged_reader("ann", "claude", &seats, &[], 2).as_deref(), Some("gem-a"));
    }
}
