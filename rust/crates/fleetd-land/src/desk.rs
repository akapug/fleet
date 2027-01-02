//! Where authors hand in. One process holds one Desk, and the Desk holds one log and one object store per project, so two
//! callers never append to one file.
//!
//! A caller may die at any moment: its change is copied into the project's store and written to the log as asked before
//! anything else happens, and what became of it stands in the log. Asked again with the same tip, it gets that same answer.

use crate::kinds::{held, Because, Change, ChangeId, Entered, Fault, Landed, Oid, Proof, Project, ReadFirst, Refusal, Request, Through};
use crate::log::{Entry, Event, Log, Rows};
use crate::readers::{self, is_unknown, ReadSince, Reader};
use crate::right;
use crate::seams::{Enter, Time};
use crate::unread::Said;
use crate::words;
use fleetd_infra::child::{self, QUIET_GIT};
use fleetd_infra::fabhome;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// Under the fleet home: NAME.jsonl is the log of project NAME, NAME/ its object store.
pub const DIR: &str = "_global/land";

/// An ask by hand that ends within this is taken to have reached its author. It is set under the front's wait (the client's
/// 30 s less 2): one wrongly taken for lost is only said twice.
const HEARD_MS: u64 = 20_000;

/// So long a refusal that nobody heard waits for the next ask. After a restart nothing says which were heard, so none waits.
const UNHEARD_MS: u64 = 3_600_000;

/// Copying a whole repository in, the first time.
const FETCH_WALL: Duration = Duration::from_secs(600);

/// One `git config --get` of a folder's own setting: it answers at once or it does not answer.
const SETTING_WALL: Duration = Duration::from_secs(30);

/// Makes the part that merges and publishes, for one project over its store and log.
pub type Parts = dyn Fn(&Project, &Path, Arc<Rows>) -> Result<Arc<dyn Enter>, Fault> + Send + Sync;

/// One change as its author's folder shows it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asked {
    pub from: PathBuf,
    pub branch: String,
    pub tip: Oid,
    pub base: Oid,
    pub author: String,
    pub author_family: String,
    /// What `--message FILE` said, for a project that squashes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What `--because REASON` said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub because: Option<String>,
    /// The pull request that `--request N` named. Then `from` is the project's own url.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Request>,
    /// The author explicitly passed `fleet land enter --read-first`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_first: bool,
    /// What `fleet land enter --read-first --reader SEAT` named: the ONE seat that is asked to read this change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader: Option<String>,
}

impl Asked {
    /// Who asked, and so who is answered: of a request it can be another one than its author.
    pub fn by(&self) -> &str {
        self.request.as_ref().map_or(&self.author, |r| &r.by)
    }

    /// A change of the log, asked once more. Its commit is in the store already.
    pub fn again(c: Change, from: PathBuf) -> Self {
        Self { from, branch: branch_of(&c.id).to_owned(), tip: c.tip, base: c.base, author: c.author, author_family: c.author_family, message: c.message, because: c.because, request: c.request, read_first: c.read_first, reader: c.reader }
    }
}

/// A project's log, its store and the part that enters.
pub type Held = (Arc<Rows>, PathBuf, Arc<dyn Enter>);

/// The last row that was read of a project's log, and the refusals owed by then: when each was made, by change.
type Owed = (u64, BTreeMap<ChangeId, u64>);

pub struct Desk {
    dir: PathBuf,
    rooms: Mutex<BTreeMap<String, Arc<Room>>>,
    /// By project that was let go of with a refusal still owed: `Book::before` for when it is opened again.
    owed: Mutex<BTreeMap<String, Owed>>,
}

struct Room {
    /// The fleet home, whose `_global` holds the registry the project's registered checkout is read from.
    dir: PathBuf,
    log: Arc<Rows>,
    store: PathBuf,
    enter: Mutex<Option<(Project, Arc<dyn Enter>)>>,
    book: Mutex<Book>,
    left: Condvar,
    /// Whether this process has made the store ready. Once is enough, and two at once fight for the lock of its config.
    ready: Mutex<bool>,
}

impl Room {
    fn stand_ready(&self, project: &str, url: &str) -> Result<(), Fault> {
        let mut ready = held(&self.ready);
        if !*ready {
            unlock(&self.store);
            stand_ready(&self.store, url)?;
            *ready = true;
        }
        // The one key the landing copy takes from the project's registered checkout, at the start and whenever it changes.
        // fail-open-allow: a registry that names no checkout, and one whose config does not read, admit nothing, as they do
        // when nobody has set the key at all, so nothing here ever widens what is admitted.
        // The landing goes on whatever follows the key; the fault is surfaced, never dropped.
        if let Err(fault) = follow_registered_setting(&self.dir, &self.store, project) {
            eprintln!("land: {}", fault.0);
        }
        Ok(())
    }
}

/// The last change of every branch, what became of every landed one, and the branches somebody works on now.
#[derive(Default)]
struct Book {
    /// The fleet home, for rename-lineage checks when replaying hand beats.
    dir: PathBuf,
    read_to: u64,
    last: BTreeMap<String, (Change, State)>,
    landed: BTreeMap<ChangeId, (Landed, Option<Oid>)>,
    /// Who read which commit, and what lacked only that. One read before it came in may have its author's family among them.
    reads: ReadSince,
    past: BTreeMap<Oid, BTreeSet<String>>,
    /// By commit: who read the same change as an older commit, in the door's own words.
    read_as: BTreeMap<Oid, String>,
    /// By commit: what the project's judge said of it.
    judged: BTreeMap<Oid, String>,
    /// What went out and comes back with this commit.
    back: BTreeMap<Oid, String>,
    /// By commit: chosen tests that said themselves they could not tell and stay due behind main.
    could_not_tell: BTreeMap<Oid, String>,
    /// By commit: the files it puts back to an older main.
    put_back: BTreeMap<Oid, String>,
    /// By commit: what a merge of the lane set back on its way in.
    drops: BTreeMap<Oid, String>,
    inside: BTreeSet<String>,
    /// By change: when it was refused, while no ask by hand has been given that refusal. Kept in memory only.
    unheard: BTreeMap<ChangeId, u64>,
    /// Until the first read of the log has passed it: the row this process had read when it let go of the project, and what
    /// it owed then. Up to that row the read owes nothing else, for the log does not say which of its refusals were heard.
    before: Option<Owed>,
    /// The time of the newest row read.
    newest_ms: u64,
    /// Earliest `Event::Asked` timestamp by `(branch, tip)`, matching [`took_ms`].
    first_asked_ms: HashMap<(String, Oid), u64>,
    /// Latest non-undo `Event::Landed` timestamp by `ChangeId`, matching [`took_ms`].
    landed_at_ms: HashMap<ChangeId, u64>,
    /// Earliest `Event::Landed` timestamp (including undo landings) by landed commit `Oid`.
    landed_commit_at_ms: HashMap<Oid, u64>,
    /// Active cure hand per commit `Oid` (from `words::Hand` and `words::No`).
    hand: HashMap<Oid, String>,
    /// Maps `words::No::refusal()` to its holder so a blocking `--no` on an earlier `same_change` commit still names its hand.
    no_refusal_hand: HashMap<String, String>,
    /// Commits and tips that have landed (non-undo), so a post-land clean read never clears a finding hand.
    landed_tips: HashSet<Oid>,
    /// By lane: a lane whose author or lead gave up a tip that was handed in but not landed. A later yes of a reader on
    /// that lane's tip lands nothing, and the door says who gave it up and why; an enter afterwards counts anew.
    given_up: HashMap<String, words::GivenUp>,
}

#[derive(Clone)]
enum State {
    Open,
    Landed(Box<Landed>),
    Refused(Refusal),
    Out(Because),
}

/// Stands behind the name, or the reason, that an order by hand brings into the log.
pub const BY_HAND: &str = " (by hand, the name is not proved)";

/// The seat of a name in the log.
pub fn seat_of(name: &str) -> &str {
    name.strip_suffix(BY_HAND).unwrap_or(name)
}

fn seat_dirs(fleet_home: Option<&Path>) -> Option<(PathBuf, PathBuf)> {
    let global = fleet_home.filter(|dir| !dir.as_os_str().is_empty())?.join("_global");
    let front = global.join("fleetd-front");
    Some((global, front))
}

fn same_seat_in(seats: Option<&fleetd_seats::record::SameSeats<'_>>, a: &str, b: &str) -> bool {
    let (a, b) = (seat_of(a), seat_of(b));
    match seats {
        Some(s) => s.same(a, b),
        None => a.eq_ignore_ascii_case(b),
    }
}

/// Whether `a` and `b` name the same seat under `fleet_home`'s rename lineage (`_global/.state/actors.json` and live
/// records under `_global/fleetd-front/seats`), falling back to ASCII case-insensitive match when no fleet home is given.
fn same_seat(fleet_home: Option<&Path>, a: &str, b: &str) -> bool {
    let dirs = seat_dirs(fleet_home);
    let seats = dirs.as_ref().map(|(g, f)| fleetd_seats::record::SameSeats::new(g, f));
    same_seat_in(seats.as_ref(), a, b)
}

pub fn log_of(fleet_home: &Path, project: &str) -> PathBuf {
    fleet_home.join(DIR).join(format!("{project}.jsonl"))
}

/// The logs of the projects whose main is the origin of the checkout at repo, by the rows of land.next.projects. A log is there
/// once a project has entered by this system.
pub fn logs_at(fleet_home: &Path, projects: &[String], repo: &Path) -> Vec<PathBuf> {
    use fleetd_infra::routeread::{normalize_remote, project_identity};
    let here = project_identity(repo);
    let named = projects.iter().filter_map(|row| row.split_once('=')).map(|(name, _)| name.trim());
    named.filter(|name| crate::project::named(name, projects).is_ok_and(|p| normalize_remote(&p.url) == here))
        .map(|name| log_of(fleet_home, name))
        .filter(|log| log.is_file())
        .collect()
}

/// A project's store: a repository with no files checked out, which holds every tip handed in.
pub fn store_of(fleet_home: &Path, project: &str) -> PathBuf {
    fleet_home.join(DIR).join(project)
}

impl Desk {
    pub fn new(fleet_home: &Path) -> Self {
        Self { dir: fleet_home.to_owned(), rooms: Mutex::default(), owed: Mutex::default() }
    }

    /// Lets go of a project's log and store, unless another change of it is on its way here.
    pub fn leave(&self, project: &str) {
        let mut rooms = held(&self.rooms);
        if rooms.get(project).is_some_and(|room| Arc::strong_count(room) == 1) {
            if let Some(room) = rooms.remove(project) {
                let mut book = held(&room.book);
                // fail-open-allow: a row that is not read is owed to nobody, and its tip is checked anew
                let _ = book.read(&room.log);
                let (newest, mut owed) = (book.newest_ms, std::mem::take(&mut book.unheard));
                owed.retain(|_, at| newest.saturating_sub(*at) < UNHEARD_MS);
                if !owed.is_empty() {
                    held(&self.owed).insert(project.to_owned(), (book.read_to, owed));
                }
            }
        }
    }

    fn room(&self, project: &str) -> Result<Arc<Room>, Fault> {
        self.room_keeping(project, None)
    }

    fn room_keeping(&self, project: &str, keep_days: Option<u64>) -> Result<Arc<Room>, Fault> {
        let mut rooms = held(&self.rooms);
        if let Some(room) = rooms.get(project) {
            if let Some(days) = keep_days {
                room.log.set_keep_days(days);
            }
            return Ok(Arc::clone(room));
        }
        let path = log_of(&self.dir, project);
        std::fs::create_dir_all(self.dir.join(DIR)).map_err(|e| Fault(format!("{}: {e}", path.display())))?;
        let log = Arc::new(Rows::open_keeping(&path, keep_days)?);
        let book = Book { dir: self.dir.clone(), before: Some(held(&self.owed).remove(project).unwrap_or((u64::MAX, BTreeMap::new()))), ..Book::default() };
        let room = Arc::new(Room { dir: self.dir.clone(), log, store: store_of(&self.dir, project), enter: Mutex::default(), book: Mutex::new(book), left: Condvar::new(), ready: Mutex::default() });
        rooms.insert(project.to_owned(), Arc::clone(&room));
        Ok(room)
    }

    /// Was this very commit handed in before? Its branch then has an answer in the log.
    fn knows(&self, project: &Project, tip: &Oid) -> Result<bool, Fault> {
        let room = self.room_keeping(&project.name, Some(project.log_keep_days))?;
        let mut book = held(&room.book);
        book.read(&room.log)?;
        Ok(book.last.values().any(|(c, _)| c.tip == *tip))
    }

    /// The project's log, its store and the part that enters, for a process that runs the other parts over them too.
    pub fn hold(&self, project: &Project, parts: &Parts) -> Result<Held, Fault> {
        let room = self.room_keeping(&project.name, Some(project.log_keep_days))?;
        room.stand_ready(&project.name, &project.url)?;
        let enter = room.part(project, parts)?;
        Ok((Arc::clone(&room.log), room.store.clone(), enter))
    }

    /// Hands one change to the part that enters it, and answers what became of it.
    pub fn enter(&self, project: &Project, asked: Asked, parts: &Parts, time: &dyn Time) -> Result<(Change, Entered), Fault> {
        let began = time.now_ms();
        let (change, entered) = self.hand_in(project, asked, parts, time, false)?.ok_or_else(|| Fault("a newer commit of this branch is handed in".into()))?;
        if matches!(entered, Entered::Refused(_)) && time.now_ms().saturating_sub(began) <= HEARD_MS {
            let room = self.room(&project.name)?;
            let mut book = held(&room.book);
            book.read(&room.log)?;
            // A newer refusal of this id can stand in the log by now, and that one is still owed.
            if book.last.get(branch_of(&change.id)).is_some_and(|(c, _)| c.id == change.id && c.asked_at_ms == change.asked_at_ms) {
                book.unheard.remove(&change.id);
            }
        }
        Ok((change, entered))
    }

    /// See [took_ms].
    pub fn took_ms(&self, change: &Change, now_ms: u64) -> Result<u64, Fault> {
        let room = self.room(&change.project)?;
        let mut book = held(&room.book);
        book.read(&room.log)?;
        let first = book.first_asked_ms.get(&(branch_of(&change.id).to_owned(), change.tip.clone())).copied().unwrap_or(change.asked_at_ms);
        let landed = book.landed_at_ms.get(&change.id).copied().unwrap_or(now_ms);
        Ok(landed.saturating_sub(first))
    }

    /// The lines for an author that the log has beside the answer: what the change brings back, what the project's own judge
    /// said of it or what else on main its red speaks of, and by the read of which older commit it is in (`landed`).
    pub fn beside(&self, change: &Change, landed: bool) -> Result<Vec<String>, Fault> {
        let room = self.room(&change.project)?;
        let mut book = held(&room.book);
        book.read(&room.log)?;
        let judged = book.judged.get(&change.tip).cloned();
        let read_as = book.read_as.get(&change.tip).filter(|_| landed).cloned();
        let could_not_tell = book.could_not_tell.get(&change.tip).filter(|_| landed).cloned();
        let put_back = book.put_back.get(&change.tip).cloned();
        let drops = book.drops.get(&change.tip).filter(|_| landed).cloned();
        let past = book.past.get(&change.tip).into_iter().flatten().cloned();
        let no_hand = if !landed {
            book.last.get(branch_of(&change.id)).and_then(|(c, st)| match st {
                State::Refused(why @ Refusal::NotAllowed(said)) if c.tip == change.tip && words::is_no(why) => book
                    .hand
                    .get(&change.tip)
                    .or_else(|| {
                        // The refusal may go on behind the words of the no: the longest no it begins with is its own.
                        let own = book.no_refusal_hand.iter().filter(|(no, _)| said.starts_with(no.as_str()));
                        own.max_by_key(|(no, _)| no.len()).map(|(_, holder)| holder)
                    })
                    .map(|holder| words::say_finding_hand(holder, !same_seat(Some(&self.dir), holder, &change.author))),
                _ => None,
            })
        } else {
            None
        };
        Ok(book.back.get(&change.tip).cloned().into_iter().chain(drops).chain(judged).chain(read_as).chain(could_not_tell).chain(put_back).chain(past).chain(no_hand).collect())
    }

    /// The other reds of the batch that answered this change, which the part that entered it carries out of the pass that
    /// ran them: the log holds every lane's answers alike, so they cannot be read back from it. None of a landed change,
    /// of one no check refused, or where no part of this project stands here.
    pub fn batch_reds(&self, change: &Change, entered: &Entered) -> Vec<Proof> {
        let Entered::Refused(Refusal::Red(named)) = entered else {
            return Vec::new();
        };
        let room = match self.room(&change.project) {
            Ok(room) => room,
            Err(_) => return Vec::new(), // fail-open-allow: the answer stands without the other reds of the batch
        };
        let part = held(&room.enter);
        let Some((_, enter)) = part.as_ref() else {
            return Vec::new();
        };
        enter.batch_reds(change).into_iter().filter(|p| p.check != named.check).collect()
    }

    /// The end of an ask to read this commit: what the look names of files it puts back to an older main, or nothing.
    pub fn put_back(&self, project: &str, tip: &Oid) -> String {
        let read = || -> Result<Option<String>, Fault> {
            let room = self.room(project)?;
            let mut book = held(&room.book);
            book.read(&room.log)?;
            Ok(book.put_back.get(tip).cloned())
        };
        read().ok().flatten().map_or_else(String::new, |said| format!(" — {said}")) // fail-open-allow: the ask goes out without it
    }

    /// The change of this commit, if it was refused only for want of a reader and has been read since.
    pub fn read_since(&self, project: &str, tip: &str) -> Result<Option<Change>, Fault> {
        let room = self.room(project)?;
        let mut book = held(&room.book);
        book.read(&room.log)?;
        let found = book.reads.all().map(|(_, c)| c).find(|c| c.tip.as_str().starts_with(tip)).cloned();
        Ok(found)
    }

    /// The no that still holds `change`, asked of the part that enters, as the way in asks it.
    pub fn standing_no(&self, project: &Project, change: &Change, parts: &Parts) -> Result<Option<words::No>, Fault> {
        let room = self.room(&project.name)?;
        let part = room.part(project, parts)?;
        part.standing_no(change)
    }

    /// Where no record names the family of a change's author: who has read it, who may, and how long it waits; once it is in,
    /// who had read it. None: his family is known, or it did not wait for a reader. `may` are the project's seats that may read,
    /// each with its family by its record.
    pub fn guest(&self, project: &Project, change: &Change, entered: &Entered, may: &dyn Fn() -> Result<Vec<Reader>, Fault>, now_ms: u64) -> Result<Option<String>, Fault> {
        if !is_unknown(&change.author_family) {
            return Ok(None);
        }
        let (read, first) = {
            let room = self.room(&change.project)?;
            let mut book = held(&room.book);
            book.read(&room.log)?;
            let read: Vec<Reader> = book.reads.of(&change.tip).iter().filter(|(by, family)| family != readers::PERSON && readers::counts(by, family, &change.author, &change.author_family)).cloned().collect();
            (read, book.first_asked_ms.get(&(branch_of(&change.id).to_owned(), change.tip.clone())).copied().unwrap_or(change.asked_at_ms))
        };
        Ok(match entered {
            Entered::Landed(_) => readers::enough(&change.author, &change.author_family, &read).then(|| words::say_guest_in(change, &read)),
            Entered::Refused(Refusal::ReadFirst(_)) => Some(words::say_guest_waits(project, change, &read, may(), now_ms.saturating_sub(first))),
            Entered::Refused(_) => None,
        })
    }

    /// The same for a commit that nobody asks for now. None: its author has handed in another one of this branch since, and it
    /// goes in no more.
    pub fn enter_again(&self, project: &Project, asked: Asked, parts: &Parts, time: &dyn Time) -> Result<Option<(Change, Entered)>, Fault> {
        self.hand_in(project, asked, parts, time, true)
    }

    fn hand_in(&self, project: &Project, asked: Asked, parts: &Parts, time: &dyn Time, by_itself: bool) -> Result<Option<(Change, Entered)>, Fault> {
        // One that was handed in and is on main already gets its answer again, or hears that it was taken out.
        let room = self.room_keeping(&project.name, Some(project.log_keep_days))?;
        if asked.tip == asked.base && !self.knows(project, &asked.tip)? {
            room.stand_ready(&project.name, &project.url)?;
            let part = room.part(project, parts)?;
            if part.brought(&asked.tip)?.is_none() {
                // Fast forwarded onto the commit that took its own landing out, it has that way back to hear of.
                return Err(Fault(match part.taken_back(&asked.branch, &asked.tip)? {
                    Some(out) => words::say_taken_back(&out),
                    None => format!("{} holds nothing that {} has not. Next: commit the change", asked.branch, project.trunk),
                }));
            }
        }
        let mut came = room.come_in(&asked, false, by_itself, time.now_ms())?;
        room.stand_ready(&project.name, &project.url)?;
        // Neither a cached answer nor Git ancestry proves the whole change stayed in.
        // A part that went out only with another change can come in again.
        let intact = |part: &dyn Enter| {
            let lacks = part.lacks(&asked.branch, &asked.tip)?;
            if let Some(why) = lacks.iter().find_map(|l| words::say_lack(l, &asked.tip, &asked.branch)) {
                return Err(Fault(why));
            }
            Ok(lacks.is_empty())
        };
        if matches!(came, Came::Answered(_, Entered::Landed(_))) && !intact(room.part(project, parts)?.as_ref())? {
            came = room.come_in(&asked, true, by_itself, time.now_ms())?;
        }
        let (inside, id) = match came {
            Came::In(inside, id) => (inside, id),
            Came::Answered(change, answer) => return Ok(Some((*change, answer))),
            Came::Replaced => return Ok(None),
        };
        keep(&room.store, &asked)?;
        let enter = room.part(project, parts)?;
        let Asked { tip, base, author, author_family, message, because, request, read_first, reader, .. } = asked.clone();
        let author_family = project.family_of(&author, &author_family);
        let change = Change { id, project: project.name.clone(), author, author_family, tip, base, asked_at_ms: 0, read: None, through: None, message, because, request, read_first, reader };
        // Before anything is written down: one that lacks its words was never asked.
        let mut change = enter.worded(&change)?;
        // An asked tip that main already holds is answered by the landing that brought it, and writes no ask of its own:
        // it stands in the lane's last row behind a newer commit, and its own row would take that one's place. A tip that
        // main has not is entered as any other ask, for its author may want exactly that one in.
        let last = held(&room.book).last.get(&asked.branch).map(|(c, _)| c.tip.clone()).filter(|t| *t != change.tip);
        let behind_a_newer = last.is_some_and(|newer| matches!(enter.under_tip(&change.tip, &newer), Ok(Some(None))));
        if behind_a_newer && intact(enter.as_ref())? {
            if let Some(l) = enter.brought(&change.tip)? {
                // Another lane may have brought this tip and then been taken out.
                let mut book = held(&room.book);
                book.read(&room.log)?;
                if matches!(book.landed.get(&l.change), Some((current, None)) if current.place.commit == l.place.commit) {
                    return Ok(Some((change, Entered::Landed(Box::new(l)))));
                }
            }
        }
        let same = |c: &Change| c.id == change.id && c.tip == change.tip && c.author == change.author && c.author_family == change.author_family && c.read_first == change.read_first && c.reader == change.reader;
        // When this tip already stands refused only for want of a reader, judge it anew before writing a second row:
        // only the duplicate log write is saved, never the judgment.
        let waiting = {
            let mut book = held(&room.book);
            book.read(&room.log)?;
            let reader = book.reads.of(&change.tip).iter().find(|(by, family)| !is_unknown(&change.author_family) && readers::counts(by, family, &change.author, &change.author_family));
            change.read = reader.map(|(_, family)| ReadFirst { family: family.clone(), tip: change.tip.clone() });
            book.last.get(&asked.branch).and_then(|(c, state)| match state {
                State::Refused(Refusal::ReadFirst(dangers)) if same(c) => Some((c.asked_at_ms, dangers.clone())),
                _ => None,
            })
        };
        if let Some((asked_at_ms, waiting)) = waiting {
            if enter.still_unread(&change)?.is_some_and(|now| now == waiting) {
                change.asked_at_ms = asked_at_ms;
                return Ok(Some((change, Entered::Refused(Refusal::ReadFirst(waiting)))));
            }
        }
        // It waits already, and whoever asks for all that wait has no new answer: no second row of its ask.
        let open = matches!(held(&room.book).last.get(&asked.branch), Some((c, State::Open)) if same(c));
        if let Some(why) = enter.blind(Some((&change.id, &change.tip))).filter(|_| open) {
            return Err(Fault(why));
        }
        loop {
            let mut book = held(&room.book);
            book.read(&room.log)?;
            // The push of a process that died can end only now. That is its landing, and it gets no second row.
            if let Some((c, State::Landed(l))) = book.last.get(&asked.branch).filter(|(c, _)| c.id == change.id && c.tip == change.tip) {
                return Ok(Some((c.clone(), Entered::Landed(l.clone()))));
            }
            // Beside an author of unknown family this one word can not say that two have read it: the door counts them itself.
            let reader = book.reads.of(&change.tip).iter().find(|(by, family)| !is_unknown(&change.author_family) && readers::counts(by, family, &change.author, &change.author_family));
            change.read = reader.map(|(_, family)| ReadFirst { family: family.clone(), tip: change.tip.clone() });
            // Replaying an open ask after restart writes a fresh row without restarting the reader's wait.
            let now = time.now_ms();
            change.asked_at_ms = match book.last.get(&asked.branch) {
                Some((c, State::Open)) if same(c) => c.asked_at_ms,
                _ => now,
            };
            // Another branch can write that landing down after this look. Then it looks again, and for no other row.
            let its = |e: &Event| matches!(e, Event::Landed(l) if l.change == change.id);
            if room.log.append_unless(its, book.read_to, now, Event::Asked(change.clone()))? {
                break;
            }
        }
        let entered = enter.enter(&change)?;
        // The part writes its own answer. One it left out is written here, for whoever asks again.
        let mut book = held(&room.book);
        book.read(&room.log)?;
        if matches!(book.last.get(&inside.branch), Some((c, State::Open)) if c.id == change.id) {
            let event = match entered.clone() {
                Entered::Landed(l) => Event::Landed(*l),
                Entered::Refused(why) => Event::Refused { change: change.id.clone(), author: change.author.clone(), why, legs: vec![] },
            };
            room.log.append(time.now_ms(), event)?;
        }
        drop((book, inside));
        // A part of it went out while it was checked: it is asked again at once, and comes in or is named.
        if matches!(entered, Entered::Landed(_)) && !enter.lacks(&asked.branch, &asked.tip)?.is_empty() {
            return self.hand_in(project, asked, parts, time, by_itself);
        }
        Ok(Some((change, entered)))
    }

    /// Writes down that `by` has read a commit, and answers what that means. One that is not handed in yet is named in full,
    /// and the door finds the word when it comes. `family_of` knows a seat's family, or not.
    pub fn read(&self, project: &Project, tip: &str, by: &str, family_of: &dyn Fn(&str) -> Option<String>, time: &dyn Time, evidence: (Option<Said>, Option<String>)) -> Result<(Vec<String>, bool), Fault> {
        let room = self.room(&project.name)?;
        let (tip, line) = Self::reads(&room, project, tip, by, family_of, time, evidence)?;
        let part = held(&room.enter).as_ref().map(|(_, part)| Arc::clone(part));
        // fail-open-allow: a commit that is not here yet is on no main; the read counts, and this only adds a word to it
        let Some(part) = part else { return Ok((vec![line], false)) };
        let brought = part.brought(&tip).ok().flatten();
        let over = Self::handed_over(&room, part.as_ref(), &tip, brought.as_ref())?;
        let family = family_of(by).filter(|f| !is_unknown(f) && f != readers::PERSON).unwrap_or_else(|| readers::UNKNOWN.into());
        if let Some((c, same)) = &over {
            // Never handed in itself: the door asks for the tip over it, and what is said here is about that tip.
            let (lane, x) = (&c.id.0, &c.tip);
            let start = format!("{by} ({family}) has read {tip}, an ancestor of tip {x} ({lane})");
            let theirs = family_of_author(project, c, family_of);
            let (said, settled) = match (&brought, same) {
                (Some(l), _) => (format!("{start}, landed on {} as {}: your read is kept for {tip} alone, not for that tip. Next: to read what landed, fleet land read {x} WORDS", project.trunk, l.place.commit), true),
                (None, Some(true)) if readers::counts(by, &family, &c.author, &theirs) => (format!("{start}, which makes the same change: your read is recorded on {tip}, and the door decides whether it counts for {x}. To read that tip itself: fleet land read {x} WORDS"), false),
                (None, Some(true)) => (format!("{start}, which makes the same change, and waits for a reader of another family: yours is not counted for it"), true),
                (None, _) => (format!("{start}, which changes more than it: your read is not kept for {x}. Next: fleet land read {x} WORDS"), true),
            };
            return Ok((vec![said], settled));
        }
        let Some(l) = brought else { return Ok((vec![line], false)) };
        let at_ms = {
            let mut book = held(&room.book);
            book.read(&room.log)?;
            book.landed_commit_at_ms.get(&l.place.commit).copied().unwrap_or(l.asked_at_ms)
        };
        let min = time.now_ms().saturating_sub(at_ms) / 60_000;
        let theirs = project.family_of(&l.author, &family_of(&l.author).unwrap_or_else(|| readers::UNKNOWN.into()));
        let done = readers::enough(&l.author, &theirs, held(&room.book).reads.of(&tip));
        let settled = if done { "its read is done" } else { "it still waits for a read by another family" };
        Ok((vec![format!("{by} ({family}) has read {tip}, on {} since {min} min as {} ({}): {settled}, nothing to enter", project.trunk, l.place.commit, l.change.0)], true))
    }

    /// The handed-in change whose tip holds `tip`, where `tip` itself was never handed in: of the landing that brought it,
    /// else the newest of those that main does not have yet. With it, what [Enter::under_tip] says of the two.
    fn handed_over(room: &Room, part: &dyn Enter, tip: &Oid, brought: Option<&Landed>) -> Result<Option<(Change, Option<bool>)>, Fault> {
        let mut handed: Vec<Change> = {
            let mut book = held(&room.book);
            book.read(&room.log)?;
            if book.last.values().any(|(c, _)| c.tip == *tip) {
                return Ok(None);
            }
            book.last.values().map(|(c, _)| c.clone()).collect()
        };
        if let Some(l) = brought {
            // The commit handed in for that landing: the name may have been handed in again since.
            let rows = room.log.after(0, usize::MAX)?;
            handed = rows.iter().rev().find_map(|e| match &e.event {
                Event::Asked(c) if c.id == l.change && c.asked_at_ms == l.asked_at_ms => Some(c.clone()),
                _ => None,
            }).into_iter().collect();
        }
        handed.sort_by_key(|c| std::cmp::Reverse(c.asked_at_ms));
        for c in handed.into_iter().take(HANDED_LOOKED_AT) {
            // fail-open-allow: a tip nobody can look into holds nothing that can be said of it, and the answer is as without
            match part.under_tip(tip, &c.tip).ok().flatten() {
                Some(same) if brought.is_some() || same.is_some() => return Ok(Some((c, same))),
                _ => {}
            }
        }
        Ok(None)
    }

    /// Writes down that `by` said yes to this exact commit, for a project where no second family can read it first. Who may
    /// say it, the caller has asked.
    pub fn yes(&self, project: &Project, tip: &Oid, by: &str, time: &dyn Time) -> Result<(), Fault> {
        let room = self.room(&project.name)?;
        // A tip of a lane given up after it was handed in but before it landed: the yes lands nothing, says who gave it
        // up and why, and the reader still asked is told once. An enter afterwards counts anew.
        {
            let mut book = held(&room.book);
            book.read(&room.log)?;
            book.not_given_up(tip)?;
        }
        room.log.append(time.now_ms(), Event::Read { tip: tip.clone(), by: by.to_owned(), family: readers::PERSON.into() , said: None, why: None }).map(drop)
    }

    /// Who said yes to this commit.
    pub fn said_yes(&self, project: &Project, tip: &Oid) -> Result<Option<String>, Fault> {
        let rows = self.room(&project.name)?.log.after(0, usize::MAX)?;
        Ok(rows.iter().rev().find_map(|e| match &e.event {
            Event::Read { tip: of, by, family , said: None, .. } if of == tip && family == readers::PERSON => Some(by.clone()),
            _ => None,
        }))
    }

    fn reads(room: &Room, project: &Project, tip: &str, by: &str, family_of: &dyn Fn(&str) -> Option<String>, time: &dyn Time, (said, why): (Option<Said>, Option<String>)) -> Result<(Oid, String), Fault> {
        if let Some(fault) = one_argument(tip, "fleet land read SHA WORDS") {
            return Err(fault);
        }
        let mut book = held(&room.book);
        book.read(&room.log)?;
        let sha = is_sha(tip);
        // One commit may be handed in under two names, and a short name may fit two commits.
        let tips = fits(tip, book.last.values().map(|(c, _)| &c.tip));
        let found = book.last.values().map(|(c, _)| c).filter(|c| tips.len() == 1 && tips.contains(&c.tip)).max_by_key(|c| c.asked_at_ms);
        let family = |seat: &str| {
            family_of(seat)
                .filter(|f| !is_unknown(f) && f != readers::PERSON)
                .ok_or_else(|| Fault(format!("no record names the model family of {seat}, so nothing says that two families saw this. Next: fleet seat set {seat} --family NAME")))
        };
        if tips.len() > 1 {
            return Err(two_fit(tip, &tips));
        }
        let Some(change) = found.cloned() else {
            // A short name of a landing commit is read as its full one, so the answer below says at once that it is the merge.
            let whole = Oid::try_from(tip.to_owned()).ok().filter(|_| sha).or_else(|| {
                let rows = room.log.after(0, usize::MAX).ok()?;
                let mut fit = fits(tip, rows.iter().filter_map(|e| match &e.event {
                    Event::Landed(l) if l.undoes.is_none() => Some(&l.place.commit),
                    _ => None,
                })).into_iter();
                fit.next().filter(|_| fit.next().is_none())
            });
            if let Some(tip) = whole {
                drop(book);
                let landed = room.log.after(0, usize::MAX).ok().and_then(|rows| {
                    rows.iter().rev().find_map(|e| match &e.event {
                        Event::Landed(l) if l.undoes.is_none() && l.place.commit == tip => Some((l.change.clone(), l.asked_at_ms, l.author.clone())),
                        _ => None,
                    })
                });
                if let Some((change, asked_at_ms, author)) = landed {
                    // The lane tip is the commit handed in for that landing: a name may be handed in again with another commit
                    // later, so the row is the one of the landing's own hour (book.last is keyed by branch, not change id).
                    let lane = room.log.after(0, usize::MAX).ok().and_then(|rows| {
                        rows.iter().rev().find_map(|e| match &e.event {
                            Event::Asked(c) if c.id == change && c.asked_at_ms == asked_at_ms => Some(c.tip.clone()),
                            _ => None,
                        })
                    });
                    let ps = parents(&room.store, &tip).ok();
                    match lane.or_else(|| ps.as_ref().and_then(|p| (p.len() >= 2).then(|| p[1].clone()))) {
                        Some(t) => return Err(Fault(format!(
                            "{tip} is the merge commit on {} that landed {}: this is the merge, the lane tip is {t}. Next: type that: fleet land read {t} WORDS",
                            project.trunk, change.0
                        ))),
                        None => {
                            // No second parent found: a squash merge (one parent) is stamped read; git gave nothing
                            // (no parents, or the read failed) keeps today's words.
                            match &ps {
                                Some(p) if p.len() == 1 => {
                                    let own = family(by)?;
                                    let theirs = project.family_of(&author, &family_of(&author).unwrap_or_else(|| "unknown".to_owned()));
                                    if is_unknown(&theirs) {
                                        return Err(Fault(format!("cannot verify a cross-family read of {} without {author}'s family. Next: fleet seat set {author} --family NAME", change.0)));
                                    }
                                    if !readers::counts(by, &own, &author, &theirs) {
                                        return Err(Fault(format!("{} is {author}'s ({theirs}) and {by} is {own}. Next: {}", change.0, who_reads(&cross_family_readers(&room.dir, project, &author, &theirs)))));
                                    }
                                    let line = format!("{by} ({own}) has read {tip}, the squash merge commit that landed {}: recorded", change.0);
                                    room.log.append(time.now_ms(), Event::Read { tip: tip.clone(), by: by.to_owned(), family: own.clone(), said: said.clone(), why: why.clone() })?;
                                    return Ok((tip, line));
                                }
                                _ => return Err(Fault(format!(
                                    "{tip} is the merge commit on {} that landed {}: this is the merge, and the lane tip is not in the log. Next: type the commit handed in for that change",
                                    project.trunk, change.0
                                ))),
                            }
                        }
                    }
                }
                let own = family(by)?;
                let line = format!("{by} ({own}) has read {tip}, which is not handed in yet: the door finds this when it comes from another family");
                room.log.append(time.now_ms(), Event::Read { tip: tip.clone(), by: by.to_owned(), family: own.clone(), said: said.clone(), why})?;
                return Ok((tip, line));
            }
            return Err(Fault(format!("{tip} is not the newest commit of one change handed in to {}. Next: name the whole commit, all 40 signs", project.name)));
        };
        book.not_given_up(&change.tip)?;
        let (theirs, own) = (family_of_author(project, &change, family_of), family(by)?);
        if !readers::counts(by, &own, &change.author, &theirs) {
            return Err(Fault(format!("{} is {}'s ({theirs}) and {by} is {own}. Next: {}", change.id.0, change.author, who_reads(&cross_family_readers(&room.dir, project, &change.author, &theirs)))));
        }
        let mut line = format!("{by} has read {} ({}) of {}", change.id.0, change.tip, change.author);
        let all = [book.reads.of(&change.tip), &[(by.to_owned(), own.clone())]].concat();
        if !readers::enough(&change.author, &theirs, &all) {
            line += &format!(". No record names the model family of {}, so one more seat, of another family than {own}, reads it too", change.author);
        }
        if why.as_deref().is_some_and(|w| !w.starts_with(words::NO_IS_WRONG)) {
            if let Some(no) = book.reads.no_of_another(&change, by) {
                return Err(Fault(words::say_yes_over_no(no)));
            }
        }
        room.log.append(time.now_ms(), Event::Read { tip: change.tip.clone(), by: by.to_owned(), family: own, said, why})?;
        Ok((change.tip.clone(), line))
    }

    /// Writes down that `by` says no to a commit, and answers what that means. The second says that it holds
    /// (or, on an already-landed flagged change, was recorded as a finding): an ordinary landing already on main
    /// is not held, writes no row, and points the reader to a child commit or `fleet land unread fix`.
    /// Every recorded finding names its cure hand: the reader by default (or `requested_hand` when given), unless
    /// another seat — such as the author — already holds the hand on this change. The seat that holds it gives it on
    /// when it is itself the caller and `requested_hand` names another seat.
    #[allow(clippy::too_many_arguments)]
    pub fn no(
        &self,
        project: &Project,
        tip: &str,
        by: &str,
        why: &str,
        requested_hand: Option<&str>,
        family_of: &dyn Fn(&str) -> Option<String>,
        time: &dyn Time,
    ) -> Result<(Vec<String>, bool), Fault> {
        let room = self.room(&project.name)?;
        let rows = room.log.after(0, usize::MAX)?;
        let (tip, asked, landed_by_commit) = resolve_commit(&rows, project, tip, "fleet land unread found SHA WHY")?;
        let part = held(&room.enter).as_ref().map(|(_, part)| Arc::clone(part));
        let on_main = || -> Result<Option<Landed>, Fault> {
            // fail-open-allow: a commit that is not here yet is on no main
            let brought = part.as_ref().and_then(|p| p.brought(&tip).ok().flatten());
            let all = room.log.after(0, usize::MAX)?;
            let logged = answered_at(&all, &tip).or_else(|| landed_at(&all, &tip));
            Ok(brought.or(logged))
        };
        let is_flagged = |l: &Landed| l.unread && !l.touched.dangers.is_empty();
        let unflagged_on = |l: &Landed, existing: Option<&str>| {
            let mut lines = vec![format!(
                "it is on {} as {}; a finding about it goes as a child commit (or fleet land unread fix {} COMMIT WHY)",
                project.trunk,
                l.place.commit,
                &l.place.commit.as_str()[..12]
            )];
            if let Some(holder) = existing.filter(|h| !same_seat(Some(&self.dir), h, by)) {
                lines.push(words::say_finding_hand(holder, true));
            }
            (lines, false)
        };
        let flagged_on = |l: &Landed, no: &words::No, hand_line: String| {
            (
                vec![
                    format!("{}: {tip}", no.refusal()),
                    format!(
                        "it is on {} as {} ({}); recorded as a finding so it stays on console Work until KEEP or TAKE OUT (a finding about it goes as a child commit, or fleet land unread fix {} COMMIT WHY)",
                        project.trunk,
                        l.place.commit,
                        l.change.0,
                        &l.place.commit.as_str()[..12]
                    ),
                    hand_line,
                ],
                true,
            )
        };
        let family = |seat: &str| {
            family_of(seat)
                .filter(|f| !is_unknown(f) && f != readers::PERSON)
                .ok_or_else(|| Fault(format!("no record names the model family of {seat}, so this no does not count. Next: fleet seat set {seat} --family NAME")))
        };
        let pick_hand = |existing: Option<&str>| -> (String, String) {
            let caller = seat_of(by);
            let requested = requested_hand.map(seat_of).filter(|s| !s.is_empty());
            if let Some(holder) = existing {
                // The seat that holds the hand may give it on to the seat --hand names.
                if same_seat(Some(&self.dir), holder, caller) {
                    if let Some(other) = requested.filter(|s| !same_seat(Some(&self.dir), s, caller)) {
                        let line = words::say_finding_hand(other, false);
                        return (other.to_owned(), line);
                    }
                }
                let already = !same_seat(Some(&self.dir), holder, caller);
                (holder.to_owned(), words::say_finding_hand(holder, already))
            } else {
                let holder = requested.unwrap_or(caller);
                (holder.to_owned(), words::say_finding_hand(holder, false))
            }
        };
        let landed_now = on_main()?;
        let oids = change_oids(&rows, &tip, asked, landed_now.as_ref().or(landed_by_commit));
        let existing_hand = hand_of_change(&rows, &oids, &self.dir);
        if let Some(l) = landed_now {
            if !is_flagged(&l) {
                return Ok(unflagged_on(&l, existing_hand.as_deref()));
            }
            let own = family(by)?;
            let landed_asked = asked.or_else(|| {
                rows.iter().rev().find_map(|e| match &e.event {
                    Event::Asked(c) if c.id == l.change => Some(c),
                    _ => None,
                })
            });
            let theirs = match landed_asked {
                Some(c) => family_of_author(project, c, family_of),
                None => project.family_of(seat_of(&l.author), &family_of(seat_of(&l.author)).unwrap_or_default()),
            };
            if !readers::counts(by, &own, &l.author, &theirs) {
                return Err(Fault(format!("{} is {}'s ({theirs}) and {by} is {own}, so this no does not count. Next: a seat of another family says it, or its author gives it up: fleet land giveup {} WHY", l.change.0, l.author, branch_of(&l.change))));
            }
            let (holder, hand_line) = pick_hand(existing_hand.as_deref());
            let no = words::No { tip: tip.clone(), by: by.to_owned(), family: own, why: why.to_owned(), hand: Some(holder) };
            room.log.append(time.now_ms(), Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_no(&no), ended: None })?;
            return Ok(flagged_on(&l, &no, hand_line));
        }
        let own = family(by)?;
        if let Some(c) = asked {
            let theirs = family_of_author(project, c, family_of);
            if !readers::counts(by, &own, &c.author, &theirs) {
                return Err(Fault(format!("{} is {}'s ({theirs}) and {by} is {own}, so this no does not count. Next: a seat of another family says it, or its author gives it up: fleet land giveup {} WHY", c.id.0, c.author, branch_of(&c.id))));
            }
        }
        let (holder, hand_line) = pick_hand(existing_hand.as_deref());
        let no = words::No { tip: tip.clone(), by: by.to_owned(), family: own, why: why.to_owned(), hand: Some(holder) };
        room.log.append(time.now_ms(), Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_no(&no), ended: None })?;
        // It can have gone to main while this was asked.
        if let Some(l) = on_main()? {
            return Ok(if is_flagged(&l) { flagged_on(&l, &no, hand_line) } else { unflagged_on(&l, existing_hand.as_deref()) });
        }
        let held = format!("{}: {tip}", no.refusal());
        let next = match asked {
            Some(c) => format!("{} of {} is held, unless main takes it this moment", c.id.0, c.author),
            None => "it is not handed in yet: the door holds it when it comes, unless its author is of this family".into(),
        };
        Ok((vec![held, next, hand_line], true))
    }

    /// Claims the cure hand on `tip` (or its change/landing) for `by`. Returns `(lines, true)` when `by` holds the hand
    /// (first claim or idempotent re-claim), or `(vec![one line naming who has it], false)` when another seat already has it.
    pub fn hand(&self, project: &Project, tip: &str, by: &str, time: &dyn Time) -> Result<(Vec<String>, bool), Fault> {
        let room = self.room(&project.name)?;
        let part = held(&room.enter).as_ref().map(|(_, part)| Arc::clone(part));
        let _guard = held(&room.book);
        let rows = room.log.after(0, usize::MAX)?;
        let (tip, asked, landed_by_commit) = resolve_commit(&rows, project, tip, "fleet land read SHA --hand")?;
        let brought = part.as_ref().and_then(|p| p.brought(&tip).ok().flatten());
        let landed = brought.or_else(|| landed_by_commit.cloned()).or_else(|| answered_at(&rows, &tip)).or_else(|| landed_at(&rows, &tip));
        let oids = change_oids(&rows, &tip, asked, landed.as_ref());
        let label = change_name_of(asked, landed.as_ref(), &tip);
        let caller = seat_of(by);
        if let Some(holder) = hand_of_change(&rows, &oids, &self.dir) {
            if !same_seat(Some(&self.dir), &holder, caller) {
                return Ok((vec![format!("hand: {holder} already has {label}")], false));
            }
            return Ok((vec![format!("hand: {holder} cures findings on {label}")], true));
        }
        let claim = words::Hand { tip: tip.clone(), by: by.to_owned() };
        room.log.append(time.now_ms(), Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_hand(&claim), ended: None })?;
        Ok((vec![format!("hand: {caller} cures findings on {label}")], true))
    }

    pub fn not_mine(&self, project: &Project, tip: &str, by: &str, why: &str, family_of: &dyn Fn(&str) -> Option<String>, time: &dyn Time) -> Result<(Vec<String>, bool), Fault> {
        let room = self.room(&project.name)?;
        let rows = room.log.after(0, usize::MAX)?;
        let (tip, asked, _) = resolve_commit(&rows, project, tip, "fleet land read SHA --not-mine WHY")?;
        let Some(c) = asked else {
            return Err(Fault(format!("{tip} is no change handed in that a reader is asked of. Next: name the commit of a change that was asked")));
        };
        let family = |seat: &str| {
            family_of(seat)
                .filter(|f| !is_unknown(f) && f != readers::PERSON)
                .ok_or_else(|| Fault(format!("no record names the model family of {seat}, so this is no word of its reader. Next: fleet seat set {seat} --family NAME")))
        };
        let own = family(by)?;
        let theirs = family_of_author(project, c, family_of);
        if !readers::counts(by, &own, &c.author, &theirs) {
            return Err(Fault(format!("{} is {}'s ({theirs}) and {by} is {own}, so this is no word of its reader. Next: a seat of another family says it", c.id.0, c.author)));
        }
        let nm = words::NotMine { tip: c.tip.clone(), by: by.to_owned(), family: own.clone(), why: why.to_owned() };
        room.log.append(time.now_ms(), Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_not_mine(&nm), ended: None })?;
        let hold = if project.reader_ms(&c.author).is_some() { ", and the wait for its reader ends" } else { "" };
        Ok((vec![format!("{by} ({own}) gives no word on {} ({}): it is no read{hold}", &c.tip.as_str()[..12], c.id.0)], true))
    }

    pub fn retract(&self, project: &Project, tip: &str, by: &str, why: &str, family_of: &dyn Fn(&str) -> Option<String>, time: &dyn Time) -> Result<(Vec<String>, bool), Fault> {
        let room = self.room(&project.name)?;
        let rows = room.log.after(0, usize::MAX)?;
        let (tip, asked, landed_by_commit) = resolve_commit(&rows, project, tip, "fleet land read SHA --retract WHY")?;
        let landed = landed_by_commit.cloned().or_else(|| answered_at(&rows, &tip)).or_else(|| landed_at(&rows, &tip));
        let oids = change_oids(&rows, &tip, asked, landed.as_ref());
        let names = |o: &Oid| oids.contains(o);
        let seat = seat_of(by);
        // The newest first: a finding posted after the mark stands again and can be taken back again.
        let posted = rows.iter().rposition(|e| match &e.event {
            Event::Beat { did, .. } => words::no(did).is_some_and(|n| seat_of(&n.by).eq_ignore_ascii_case(seat) && names(&n.tip)),
            Event::ReadAfter { change, commits, by: finder, fix, why, .. } => {
                (fix.is_some() || !why.trim().is_empty())
                    && seat_of(finder).eq_ignore_ascii_case(seat)
                    && (names(change) || commits.iter().any(|c| names(c)))
            }
            _ => false,
        });
        let Some(posted) = posted else {
            return Err(Fault(format!("{seat} posted no finding on {}. Next: fleet land read SHA --retract WHY is for the seat that posted one; a finding of another seat is theirs to take back", &tip.as_str()[..12])));
        };
        let short = &tip.as_str()[..12];
        if landed.is_none() {
            return Err(Fault(format!("{short} is not on main, and the door holds it until you say yes. Next: fleet land read {short} WHY")));
        }
        let marked = rows[posted..].iter().any(|e| match &e.event {
            Event::Beat { did, .. } => words::retract(did).is_some_and(|r| {
                seat_of(&r.by).eq_ignore_ascii_case(seat) && (names(&r.tip) || r.commits.iter().any(|c| names(c)))
            }),
            _ => false,
        });
        if marked {
            let label = change_name_of(asked, landed.as_ref(), &tip);
            return Ok((vec![format!("{seat} already took its finding on {label} back")], true));
        }
        let family = family_of(by)
            .filter(|f| !is_unknown(f) && f != readers::PERSON)
            .ok_or_else(|| Fault(format!("no record names the model family of {seat}, so this retract does not count. Next: fleet seat set {seat} --family NAME")))?;
        let retract = words::Retract { tip: tip.clone(), commits: oids.iter().filter(|o| **o != tip).cloned().collect(), by: by.to_owned(), family, why: why.to_owned() };
        room.log.append(time.now_ms(), Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_retract(&retract), ended: None })?;
        let label = change_name_of(asked, landed.as_ref(), &tip);
        Ok((vec![format!("{seat} took its finding on {label} back: {why}")], true))
    }

    /// [withdraw], where no process stands for this project.
    pub fn withdraw(&self, project: &Project, name: &str, by: &str, time: &dyn Time) -> Result<String, Fault> {
        withdraw(&*self.room(&project.name)?.log, name, by, time.now_ms())
    }

    /// [giveup], and never beside a check of the same lane: that one would still land what was just said to be given up.
    pub fn giveup(&self, project: &Project, lane: &str, by: &str, is_lead: bool, why: &str, time: &dyn Time) -> Result<String, Fault> {
        let room = self.room(&project.name)?;
        let book = held(&room.book);
        if let Some(inside) = book.inside.iter().find(|branch| is_named(branch, lane)) {
            return Err(Fault(format!("{inside} is at work here at this moment and may land, so it is not given up. Next: fleet land where {inside}, then the same command again, or fleet land undo {inside} WHY once it is on main")));
        }
        giveup_in(&*room.log, Some(&self.dir), lane, by, is_lead, why, time.now_ms())
    }

    /// What the log says the take-out `commit` brought back.
    pub fn brought_back(&self, project: &Project, commit: &Oid) -> Result<Vec<String>, Fault> {
        Ok(words::brought_back(&self.room(&project.name)?.log.after(0, usize::MAX)?, commit))
    }

    /// The commit of the landing that `name` means, when `by` may take it out as its asker ([asked_by]).
    pub fn asked_by(&self, project: &Project, name: &str, by: &str, time: &dyn Time) -> Result<String, Fault> {
        let rows = self.room(&project.name)?.log.after(0, usize::MAX)?;
        let name = full_name(&rows, name)?;
        let found = to_undo(&rows, &name, time.now_ms())?.ok_or_else(|| Fault(format!("{name} names no landing of {}. Next: fleet land heads names the last ones", project.name)))?;
        asked_by(&rows, found, by, &self.dir).map(|()| found.1.place.commit.to_string())
    }

    /// Takes one landed change out of main on a word. `name` is its id, or the start of its commit on main. The last of the
    /// answer are the changes that went with it. When `read_first` is true holds the lane read-first until another family
    /// reads its next tip.
    pub fn undo_read_first(&self, project: &Project, name: &str, because: &Because, read_first: bool, parts: &Parts, time: &dyn Time) -> Result<(ChangeId, Entered, Vec<ChangeId>), Fault> {
        let room = self.room(&project.name)?;
        let rows = room.log.after(0, usize::MAX)?;
        let name = &full_name(&rows, name)?;
        match only_through(&rows, name) {
            Some((by, None)) => return Err(Fault(words::say_through(name, &by))),
            Some((by, Some(out))) => return Err(Fault(words::say_gone(name, &by, &out))),
            None => {}
        }
        let (inside, id) = room.go_out(name, time)?;
        let undone = room.part(project, parts)?.undo_read_first(&id, because, read_first)?;
        let Entered::Landed(by) = &undone else { return Ok((id, undone, Vec::new())) };
        let mut book = held(&room.book);
        let from = book.read_to;
        book.read(&room.log)?;
        let rows = room.log.after(from, usize::MAX)?;
        if !rows.iter().any(|e| matches!(&e.event, Event::Landed(l) if l.place.commit == by.place.commit)) {
            room.log.append(time.now_ms(), Event::Landed(Landed { undoes: Some(id.clone()), ..(**by).clone() }))?;
        }
        if !rows.iter().any(|e| matches!(&e.event, Event::TakenOut { change, .. } if *change == id)) {
            room.log.append(time.now_ms(), Event::TakenOut { change: id.clone(), commit: by.place.commit.clone(), because: because.clone(), reds: vec![] })?;
        }
        drop((book, inside));
        let with = went_with(&rows, &id, &by.place.commit);
        Ok((id, undone, with))
    }

    /// Whether the take-out `out_commit` held its lane read-first.
    pub fn undo_held_read_first(&self, project: &Project, out_commit: &Oid) -> Result<bool, Fault> {
        let rows = self.room(&project.name)?.log.after(0, usize::MAX)?;
        Ok(undo_held_read_first(&rows, out_commit))
    }
}

/// The family of a change's author now: by its record, else as it was handed in, else by the project's row.
fn family_of_author(project: &Project, change: &Change, family_of: &dyn Fn(&str) -> Option<String>) -> String {
    project.family_of(&change.author, &family_of(&change.author).filter(|f| !is_unknown(f)).unwrap_or_else(|| change.author_family.clone()))
}

/// Resolves a commit SHA or prefix against asked tips, landed commits, and finding/hand beats in `rows`.
fn resolve_commit<'a>(rows: &'a [Entry], project: &Project, tip: &str, cmd: &str) -> Result<(Oid, Option<&'a Change>, Option<&'a Landed>), Fault> {
    if let Some(fault) = one_argument(tip, cmd) {
        return Err(fault);
    }
    let sha = is_sha(tip);
    let mut known: Vec<Oid> = Vec::new();
    for e in rows {
        match &e.event {
            Event::Asked(c) => known.push(c.tip.clone()),
            Event::Landed(l) if l.undoes.is_none() => known.push(l.place.commit.clone()),
            Event::Beat { did, .. } => {
                if let Some(h) = words::hand(did) {
                    known.push(h.tip);
                } else if let Some(n) = words::no(did) {
                    known.push(n.tip);
                } else if let Some(r) = words::retract(did) {
                    known.push(r.tip);
                }
            }
            _ => {}
        }
    }
    let tips = fits(tip, known.iter());
    if tips.len() > 1 {
        return Err(two_fit(tip, &tips));
    }
    let asked = rows.iter().rev().find_map(|e| match &e.event {
        Event::Asked(c) if sha && c.tip.as_str().starts_with(tip) => Some(c),
        _ => None,
    });
    let landed_by_commit = rows.iter().rev().find_map(|e| match &e.event {
        Event::Landed(l) if sha && l.undoes.is_none() && l.place.commit.as_str().starts_with(tip) => Some(l),
        _ => None,
    });
    let beat_tip = if sha && asked.is_none() && landed_by_commit.is_none() {
        known.into_iter().rev().find(|o| o.as_str().starts_with(tip))
    } else {
        None
    };
    let Some(resolved) = asked
        .map(|c| c.tip.clone())
        .or_else(|| landed_by_commit.map(|l| l.place.commit.clone()))
        .or(beat_tip)
        .or_else(|| Oid::try_from(tip.to_owned()).ok().filter(|_| sha))
    else {
        return Err(Fault(format!("{tip} is no commit handed in to {}. Next: name the whole commit, all 40 signs", project.name)));
    };
    Ok((resolved, asked, landed_by_commit))
}

/// `SHA (change-id)` of a resolved commit, or the bare `SHA` when no change names it.
fn change_name_of(asked: Option<&Change>, landed: Option<&Landed>, tip: &Oid) -> String {
    let short = &tip.as_str()[..12];
    asked
        .map(|c| c.id.0.as_str())
        .or_else(|| landed.map(|l| l.change.0.as_str()))
        .map_or_else(|| short.to_owned(), |name| format!("{short} ({name})"))
}

/// Every commit OID belonging to the same change/landing as `tip` (both lane tip and landed merge commit).
fn change_oids(rows: &[Entry], tip: &Oid, asked: Option<&Change>, landed: Option<&Landed>) -> HashSet<Oid> {
    let mut oids = HashSet::from([tip.clone()]);
    let mut change_id: Option<&ChangeId> = None;
    if let Some(c) = asked {
        oids.insert(c.tip.clone());
        change_id = Some(&c.id);
    }
    if let Some(l) = landed {
        oids.insert(l.place.commit.clone());
        change_id = change_id.or(Some(&l.change));
    }
    if change_id.is_none() {
        change_id = rows.iter().rev().find_map(|e| match &e.event {
            Event::Landed(l) if l.undoes.is_none() && l.place.commit == *tip => Some(&l.change),
            Event::Asked(c) if c.tip == *tip => Some(&c.id),
            _ => None,
        });
    }
    if let Some(id) = change_id {
        for e in rows {
            match &e.event {
                Event::Asked(c) if c.id == *id => {
                    oids.insert(c.tip.clone());
                }
                Event::Landed(l) if l.undoes.is_none() && l.change == *id => {
                    oids.insert(l.place.commit.clone());
                }
                _ => {}
            }
        }
    }
    oids
}

/// Active cure holder for `oids` in log order: first `words::Hand` or `words::No` wins, and a later `words::No` moves it
/// only when its seat IS the holder and gives it on; a pre-land clean `Event::Read`
/// clears a pre-land hold, and a post-land `Event::ReadAfter` with `fix: Some(_)` closes the finding hand.
fn hand_of_change(rows: &[Entry], oids: &HashSet<Oid>, fleet_home: &Path) -> Option<String> {
    let dirs = seat_dirs(Some(fleet_home));
    let seats = dirs.as_ref().map(|(g, f)| fleetd_seats::record::SameSeats::new(g, f));
    let mut holder: Option<String> = None;
    let mut landed_seen = false;
    for e in rows {
        match &e.event {
            Event::Landed(l) if l.undoes.is_none() && oids.contains(&l.place.commit) => {
                landed_seen = true;
            }
            Event::Beat { did, .. } if words::retract(did).is_some_and(|r| (oids.contains(&r.tip) || r.commits.iter().any(|c| oids.contains(c))) && holder.as_ref().is_some_and(|h| same_seat_in(seats.as_ref(), h, seat_of(&r.by)))) => {
                holder = None;
            }
            Event::Beat { did, .. } => {
                if let Some(h) = words::hand(did) {
                    if oids.contains(&h.tip) && holder.is_none() {
                        holder = Some(seat_of(&h.by).to_owned());
                    }
                } else if let Some(no) = words::no(did) {
                    if oids.contains(&no.tip) {
                        let seat = seat_of(&no.by).to_owned();
                        // Only the first no fixes a hand; the seat that holds it may then give it on.
                        if holder.as_ref().is_none_or(|h| same_seat_in(seats.as_ref(), h, &seat)) {
                            holder = Some(no.holder().to_owned());
                        }
                    }
                }
            }
            Event::Read { tip,.. } if oids.contains(tip) && !landed_seen => {
                holder = None;
            }
            Event::ReadAfter { change, commits, fix: Some(_), .. }
                if oids.contains(change) || commits.iter().any(|c| oids.contains(c)) =>
            {
                holder = None;
            }
            _ => {}
        }
    }
    holder
}

enum Came<'a> {
    In(Inside<'a>, ChangeId),
    Answered(Box<Change>, Entered),
    /// By a newer commit of its branch.
    Replaced,
}

/// Holds a branch while its change is on its way; leaves on every way out, a panic included.
struct Inside<'a> {
    room: &'a Room,
    branch: String,
}

impl Drop for Inside<'_> {
    fn drop(&mut self) {
        held(&self.room.book).inside.remove(&self.branch);
        self.room.left.notify_all();
    }
}

impl Room {
    /// Waits for nobody but the same branch. A branch keeps its change's id until that change is on main. `again`: the same
    /// commit goes in though it has landed, as a new change. One that waited for the same commit takes its answer, a refusal too.
    /// A refusal that no ask by hand was given answers the next such ask of the same words, with no new check.
    /// `by_itself`: nobody asks for it now, so a newer commit of its branch ends it, and it takes no refusal from a person.
    fn come_in(&self, asked: &Asked, again: bool, by_itself: bool, now_ms: u64) -> Result<Came<'_>, Fault> {
        let mut book = held(&self.book);
        let mut waited = false;
        while book.inside.contains(&asked.branch) {
            waited = true;
            book = self.left.wait(book).unwrap_or_else(PoisonError::into_inner);
        }
        book.read(&self.log)?;
        let id = match book.last.get(&asked.branch) {
            None => ChangeId(asked.branch.clone()),
            Some((change, _)) if by_itself && (change.tip != asked.tip || book.given_up.contains_key(&asked.branch)) => return Ok(Came::Replaced),
            Some((change, State::Landed(landed))) if change.tip == asked.tip && !again => return Ok(Came::Answered(Box::new(change.clone()), Entered::Landed(landed.clone()))),
            Some((change, State::Refused(why))) if change.tip == asked.tip && !again && (!asked.read_first || change.read_first) && (waited || !by_itself && book.owes(change, asked, now_ms)) => {
                let (change, why) = (change.clone(), why.clone());
                // Taken under the same lock that found it, so no second ask finds it too. One that waited may be gone
                // itself by now: for it the time it took decides, in `enter`.
                if !by_itself && !waited {
                    book.unheard.remove(&change.id);
                }
                return Ok(Came::Answered(Box::new(change), Entered::Refused(why)));
            }
            // One that went out only with another has no fault of its own, and comes in as it is. So does once what no person took
            // out, for its author may know that it was the wrong one. The second time it does not.
            Some((change, State::Out(because))) if change.tip == asked.tip && change.through.is_none() && !(crate::engine::is_own_out(because) && times_out(&self.log.after(0, usize::MAX)?, change) < 2) => {
                return Err(Fault(format!("{} was taken out of main {because}, and this is the same commit. {}", change.id.0, words::say_cure_next(&asked.branch))));
            }
            Some((change, State::Landed(_))) => next(&change.id),
            Some((change, _)) => change.id.clone(),
        };
        book.inside.insert(asked.branch.clone());
        drop(book);
        Ok(Came::In(Inside { room: self, branch: asked.branch.clone() }, id))
    }

    /// The landed change of this name, held so that its branch neither enters nor goes out twice meanwhile.
    fn go_out(&self, name: &str, time: &dyn Time) -> Result<(Inside<'_>, ChangeId), Fault> {
        let mut book = held(&self.book);
        loop {
            book.read(&self.log)?;
            let rows = self.log.after(0, usize::MAX)?;
            let Some((id, (landed, out))) = to_undo(&rows, name, time.now_ms())?.and_then(|(_, l)| book.landed.get_key_value(&l.change)) else {
                return Err(Fault(format!("{name} names no single change that landed by this system. Next: fleet land heads names the last ones")));
            };
            if let Some(commit) = out {
                return Err(Fault(format!("{} ({}) is out of main already, by {commit}. Next: nothing, main is without it", id.0, landed.place.commit)));
            }
            let (id, branch) = (id.clone(), branch_of(id).to_owned());
            if book.inside.insert(branch.clone()) {
                drop(book);
                return Ok((Inside { room: self, branch }, id));
            }
            book = self.left.wait(book).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The part that enters, made once and again when the project's settings changed.
    fn part(&self, project: &Project, parts: &Parts) -> Result<Arc<dyn Enter>, Fault> {
        let mut enter = held(&self.enter);
        if let Some((_, part)) = enter.as_ref().filter(|(of, _)| of == project) {
            return Ok(Arc::clone(part));
        }
        let part = parts(project, &self.store, Arc::clone(&self.log))?;
        *enter = Some((project.clone(), Arc::clone(&part)));
        Ok(part)
    }
}

/// How often this very commit of the change went out.
fn times_out(rows: &[Entry], change: &Change) -> usize {
    let (mut same, mut times) = (false, 0);
    for e in rows {
        match &e.event {
            Event::Asked(c) if c.id == change.id => same = c.tip == change.tip,
            Event::TakenOut { change: c, .. } if same && *c == change.id => times += 1,
            _ => {}
        }
    }
    times
}

/// What a name means that somebody types, for every place that reads one: itself, where something that landed has it or it holds a
/// "/"; else the one lane that ends in "/name". What is out counts in both like what is on main: the same word said twice never
/// goes on to another lane. Where several end so, nobody can know which. A name that no lane ends in comes back as typed.
pub fn full_name(rows: &[Entry], name: &str) -> Result<String, Fault> {
    if name.contains('/') {
        return Ok(name.to_owned());
    }
    // Each change that landed, or came in through one, and whether it is out again.
    let mut out: BTreeMap<&ChangeId, bool> = BTreeMap::new();
    for e in rows {
        match &e.event {
            Event::Landed(l) if l.undoes.is_none() => drop(out.insert(&l.change, false)),
            Event::Asked(c) if c.through.is_some() => drop(out.insert(&c.id, false)),
            Event::TakenOut { change, .. } => drop(out.get_mut(change).map(|o| *o = true)),
            _ => {}
        }
    }
    let sha = name.len() >= 7 && name.bytes().all(|b| b.is_ascii_hexdigit());
    let commit = sha && rows.iter().any(|e| matches!(&e.event, Event::Landed(l) if l.place.commit.as_str().starts_with(name)));
    let numbered = name.contains('~');
    let of = |id: &'_ ChangeId| if numbered { id.0.clone() } else { branch_of(id).to_owned() };
    if commit || out.keys().any(|id| of(id) == name) {
        return Ok(name.to_owned());
    }
    let end = format!("/{name}");
    let mut lanes: Vec<String> = out.keys().map(|id| of(id)).filter(|lane| lane.ends_with(&end)).collect::<BTreeSet<String>>().into_iter().collect();
    // The next step names one that is on main.
    lanes.sort_by_key(|lane| !out.iter().any(|(id, gone)| !gone && of(id) == *lane));
    match lanes.as_slice() {
        [] => Ok(name.to_owned()),
        [one] => Ok(one.clone()),
        [first, ..] => Err(Fault(format!("{name} is the end of {} lanes' names: {}. Nothing goes out. Next, with the whole name: fleet land undo {first} WHY", lanes.len(), lanes.join(", ")))),
    }
}

/// Drops the undo that was asked of `name` by name and is not out: it is asked no more, after a restart either. A try that
/// runs now may still finish. Nothing else is touched: a red test's own hunt goes its way.
pub fn withdraw(log: &dyn Log, name: &str, by: &str, now_ms: u64) -> Result<String, Fault> {
    let rows = log.after(0, usize::MAX)?;
    let name = full_name(&rows, name)?;
    let change = to_undo(&rows, &name, now_ms)?.map_or_else(|| ChangeId(name.clone()), |(_, l)| l.change.clone());
    let mut bad = crate::bad::Bad::default();
    bad.read(&rows);
    let Some((asker, ..)) = bad.named().get(&change) else {
        return Err(Fault(format!("{} is not named to go out, so there is no undo of it to withdraw. Next: nothing, no undo of it waits", change.0)));
    };
    log.append(now_ms, Event::Stays { change: change.clone(), by: crate::engine::FALL_WORD.into(), since_ms: now_ms, why: format!("{}{by}", crate::bad::WITHDRAWN), read_first: false })?;
    Ok(format!("withdrawn: the undo of {} that {asker} asked is not asked again, and it stays on main. A try that runs now may still finish", change.0))
}

/// Whether somebody who says `lane` means this branch: its whole name, or its end.
fn is_named(branch: &str, lane: &str) -> bool {
    let wanted = lane.split('~').next().unwrap_or(lane);
    branch == wanted || !wanted.contains('/') && branch.ends_with(&format!("/{wanted}"))
}

/// Records that a refused change on `lane` is given up so nobody is rung about it any more.
/// Only its author or the project's lead may say so. Written as an `Event::Beat` so older engines
/// read the log all the same; a later `fleet land enter` on `lane` starts a new ask.
pub fn giveup(log: &dyn Log, lane: &str, by: &str, is_lead: bool, why: &str, now_ms: u64) -> Result<String, Fault> {
    giveup_in(log, None, lane, by, is_lead, why, now_ms)
}

fn giveup_in(log: &dyn Log, fleet_home: Option<&Path>, lane: &str, by: &str, is_lead: bool, why: &str, now_ms: u64) -> Result<String, Fault> {
    let why = why.trim();
    if !why.chars().any(char::is_alphanumeric) {
        return Err(Fault("fleet land giveup needs WHY in words. Next: fleet land giveup LANE WHY".into()));
    }
    let rows = log.after(0, usize::MAX)?;
    let mut state = crate::watch::LeftState::default();
    for row in &rows {
        state.take(row);
    }
    let wanted = lane.split('~').next().unwrap_or(lane);
    let is = |c: &Change| is_named(branch_of(&c.id), lane);
    let refused = state.open_refusal(lane)?;
    // One that waits has no refusal yet. This is its answer, so that it goes in no more.
    let mut waiting: Vec<Change> = blind(&rows).into_iter().filter(is).chain(refused.map(|(_, c)| c)).collect();
    if let Some(whole) = waiting.iter().position(|c| branch_of(&c.id) == wanted) {
        waiting = vec![waiting.swap_remove(whole)];
    }
    if waiting.len() > 1 {
        let all: Vec<&str> = waiting.iter().map(|c| branch_of(&c.id)).collect();
        return Err(Fault(format!("{lane} is the end of several that wait or were refused: {}. Next: the whole name of one", all.join(", "))));
    }
    let Some((branch, change)) = waiting.pop().map(|c| (branch_of(&c.id).to_owned(), c)) else {
        return Err(Fault(format!("{lane} has no refused change waiting to be given up. Next: nothing, or look at the name: it is the whole one of the lane, as in lane/NAME")));
    };
    let author = seat_of(&change.author);
    let caller = seat_of(by);
    if !is_lead && !same_seat(fleet_home, caller, author) {
        return Err(Fault(format!("{branch} is {author}'s, and only its author or the project's lead may give it up. Next: ask {author}")));
    }
    // Its last answer, so that no later yes lets it in, no reader is asked for it again, and the same commit entered again
    // is a new ask.
    log.append(now_ms, Event::Refused { change: change.id.clone(), author: change.author.clone(), why: Refusal::NotAllowed(format!("given up by {by} while it waited: {why}")), legs: vec![] })?;
    let record = words::GivenUp { lane: branch.clone(), by: by.to_owned(), why: why.to_owned() };
    log.append(now_ms, Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_giveup(&record), ended: None })?;
    Ok(format!("given up: {branch} (by {by}): {why}"))
}

/// The landing somebody means who wants `name` out, a change, a branch or a commit on main, and where its row stands. A branch
/// that landed more than once means the one of its changes that is on main. Where several are, nobody can know which: that is
/// refused with all of them. None: nothing landed by this name.
pub fn to_undo<'a>(rows: &'a [Entry], name: &str, now_ms: u64) -> Result<Option<(usize, &'a Landed)>, Fault> {
    let sha = name.len() >= 7 && name.bytes().all(|b| b.is_ascii_hexdigit());
    let landings = || rows.iter().enumerate().filter_map(|(at, e)| if let Event::Landed(l) = &e.event { l.undoes.is_none().then_some((at, l)) } else { None });
    let named: Vec<_> = landings().filter(|(_, l)| l.change.0 == name || sha && l.place.commit.as_str().starts_with(name)).collect();
    // One id can land again after it went out: its newest landing is meant.
    let one = named.last().filter(|(_, last)| named.iter().all(|(_, l)| l.change == last.change)).copied();
    let of_branch: BTreeMap<&ChangeId, (usize, &Landed)> = landings().filter(|(_, l)| branch_of(&l.change) == name).map(|(at, l)| (&l.change, (at, l))).collect();
    let is_in = |(at, l): &(usize, &Landed)| !rows[*at..].iter().any(|e| matches!(&e.event, Event::TakenOut { change, .. } if *change == l.change));
    let mut on_main: Vec<_> = of_branch.into_values().filter(is_in).collect();
    on_main.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let [(_, newest), _, ..] = on_main.as_slice() else { return Ok(on_main.first().copied().or(one)) };
    let line = |(at, l): &(usize, &Landed)| {
        let paths: Vec<&str> = l.touched.paths.iter().take(3).map(String::as_str).collect();
        format!("{} by {}, {} min ago, {} files: {}", l.change.0, &l.place.commit.as_str()[..12], now_ms.saturating_sub(rows[*at].at_ms) / 60_000, l.touched.paths.len(), paths.join(" "))
    };
    let all: Vec<String> = on_main.iter().map(line).collect();
    Err(Fault(format!("{name} is on main by {} landings, newest first: {}. Nothing goes out. Next, for the newest: fleet land undo {} WHY; for another one: its commit in that place, and the later ones of its lane go out with it where they are few", all.len(), all.join("; "), &newest.place.commit.as_str()[..12])))
}

/// No branch name holds a "~", so branch~2 is the second change of that branch and nothing else.
pub fn branch_of(id: &ChangeId) -> &str {
    id.0.split('~').next().unwrap_or_default()
}

fn next(id: &ChangeId) -> ChangeId {
    let n = id.0.split_once('~').and_then(|(_, n)| n.parse::<u64>().ok()).unwrap_or(1);
    ChangeId(format!("{}~{}", branch_of(id), n + 1))
}

impl Book {
    /// Whether this ask is the one to hear the refusal of `change`. Other words (--because, --message, --reader) are a new question.
    fn owes(&self, change: &Change, asked: &Asked, now_ms: u64) -> bool {
        self.unheard.get(&change.id).is_some_and(|at| now_ms.saturating_sub(*at) < UNHEARD_MS)
            && change.because == asked.because
            && change.read_first == asked.read_first
            && change.reader == asked.reader
            && (asked.message.is_none() || change.message == asked.message)
    }

    /// No to a yes for a commit whose every lane was given up: who did, and why.
    fn not_given_up(&self, tip: &Oid) -> Result<(), Fault> {
        let lanes: Vec<_> = self.last.iter().filter(|(_, (c, _))| c.tip == *tip).map(|(lane, _)| self.given_up.get(lane)).collect();
        match lanes.first() {
            Some(Some(g)) if lanes.iter().all(Option::is_some) => Err(Fault(format!("{tip} was given up by {}: {}; this yes lands nothing. Next: its author enters it again, or lets it be", g.by, g.why))),
            _ => Ok(()),
        }
    }

    fn read(&mut self, log: &Rows) -> Result<(), Fault> {
        let dirs = seat_dirs(Some(&self.dir));
        let seats = dirs.as_ref().map(|(g, f)| fleetd_seats::record::SameSeats::new(g, f));
        for row in log.after(self.read_to, usize::MAX)? {
            let (seq, at_ms) = (row.seq, row.at_ms);
            self.read_to = seq;
            self.newest_ms = self.newest_ms.max(at_ms);
            // A row newer than what was read before the project was let go of is owed like any.
            if let Some((_, owed)) = self.before.take_if(|(left, _)| seq > *left) {
                self.unheard = owed;
            }
            self.reads.take(&row);
            let (id, state) = match &row.event {
                Event::Asked(change) => {
                    self.first_asked_ms.entry((branch_of(&change.id).to_owned(), change.tip.clone())).or_insert(at_ms);
                    let by = change.through.as_ref().and_then(|t| self.landed.get(&t.change));
                    let state = by.map_or(State::Open, |(l, _)| State::Landed(Box::new(l.clone())));
                    self.unheard.remove(&change.id);
                    let lane = branch_of(&change.id).to_owned();
                    self.last.insert(lane.clone(), (change.clone(), state));
                    // An enter after a giveup counts anew: the lane is no longer given up.
                    self.given_up.remove(lane.as_str());
                    continue;
                }
                Event::Landed(l) => {
                    self.landed_commit_at_ms.entry(l.place.commit.clone()).or_insert(at_ms);
                    if l.undoes.is_none() {
                        self.landed_tips.insert(l.place.commit.clone());
                        if let Some((c, _)) = self.last.get(branch_of(&l.change)) {
                            self.landed_tips.insert(c.tip.clone());
                        }
                        self.landed_at_ms.insert(l.change.clone(), at_ms);
                        self.landed.insert(l.change.clone(), (l.clone(), None));
                        (l.change.clone(), State::Landed(Box::new(l.clone())))
                    } else {
                        continue;
                    }
                }
                Event::Read { tip,.. } => {
                    if !self.landed_tips.contains(tip) {
                        self.hand.remove(tip);
                    }
                    continue;
                }
                Event::ReadAfter { change, commits, fix: Some(_), .. } => {
                    self.hand.remove(change);
                    for c in commits {
                        self.hand.remove(c);
                    }
                    continue;
                }
                Event::Refused { change, why, .. } => {
                    // One for want of a reader is judged anew at every ask (hand_in), which costs no check.
                    if !matches!(why, Refusal::ReadFirst(_)) {
                        self.unheard.insert(change.clone(), at_ms);
                    }
                    (change.clone(), State::Refused(why.clone()))
                }
                Event::TakenOut { change, commit, because, .. } => {
                    if let Some(landed) = self.landed.get_mut(change) {
                        landed.1 = Some(commit.clone());
                    }
                    (change.clone(), State::Out(because.clone()))
                }
                Event::Beat { did, .. } => {
                    if let Some((tip, words)) = words::past(did) {
                        self.past.entry(tip).or_default().insert(words.to_owned());
                    }
                    if let Some((tip, words)) = words::against(did) {
                        self.judged.insert(tip, words.to_owned());
                    }
                    if let Some((tip, words)) = words::judged(did) {
                        self.judged.insert(tip, format!("the project's own judge: {words}"));
                    }
                    if let Some((tip, words)) = words::back(did) {
                        self.back.insert(tip, words.to_owned());
                    }
                    if let Some((tip, _, words)) = words::proof_again(did) {
                        if let Some(back) = self.back.get_mut(&tip) {
                            *back += &format!("; {words}");
                        }
                    }
                    if let Some((tip, words)) = words::read_as(did) {
                        self.read_as.insert(tip, words.to_owned());
                    }
                    if let Some((tip, words)) = words::put_back(did) {
                        self.put_back.insert(tip, words);
                    }
                    if let Some((tip, words)) = words::drops(did) {
                        self.drops.insert(tip, words.to_owned());
                    }
                    if let Some((tip, words)) = words::could_not_tell(did) {
                        self.could_not_tell.insert(tip, words.to_owned());
                    }
                    if let Some(h) = words::hand(did) {
                        self.hand.entry(h.tip).or_insert_with(|| seat_of(&h.by).to_owned());
                    }
                    if let Some(no) = words::no(did) {
                        let holder = no.holder().to_owned();
                        self.no_refusal_hand.insert(no.refusal(), holder.clone());
                        self.no_refusal_hand.insert(no.refusal_before(), holder.clone());
                        // As in hand_of_change: only the seat that holds the hand gives it on.
                        let hand = self.hand.entry(no.tip).or_insert_with(|| holder.clone());
                        if same_seat_in(seats.as_ref(), hand, &no.by) {
                            *hand = holder;
                        }
                    }
                    // A lane given up after it was handed in but before it landed: remember it so a later yes lands
                    // nothing, and the door says who gave it up and why. An enter afterwards clears it (counts anew).
                    if let Some(g) = words::giveup(did) {
                        let id = crate::kinds::ChangeId(g.lane.clone());
                        let lane = branch_of(&id).to_owned();
                        if let Some((c, _)) = self.last.get(&lane).filter(|(_, st)| matches!(st, State::Refused(_) | State::Open)) {
                            // Whoever gave it up has heard that, so it answers no later enter.
                            self.unheard.remove(&c.id);
                            self.given_up.insert(lane, g);
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            if let Some(last) = self.last.get_mut(branch_of(&id)).filter(|(c, _)| c.id == id) {
                last.1 = state;
            }
        }
        if let Some((_, owed)) = self.before.take() {
            self.unheard = owed;
        }
        Ok(())
    }
}

/// The order to take a change out: a file in NAME.orders beside the log, there until it has its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Undo {
    pub project: String,
    /// The change, or the beginning of its commit on main.
    pub name: String,
    pub by: String,
    pub why: String,
    /// Set ONLY by the front when the caller is the owner (`identity.add`, no seat), and honoured by the standing engine
    /// ONLY when the order carries the front's verified signature (`proved`). Hand orders and seats never carry this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owner: bool,
    /// Only land.request_askers lets `by` in ([right::To::Asks]): what goes out is a landing it asked for itself ([asked_by]).
    /// An engine that does not know the word judges the right to land, and refuses.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asker: bool,
}

/// No to `by`, unless it asked for the request that landed as row `at`, and for every later landing of its lane that is on main:
/// those go out with it.
pub fn asked_by(rows: &[Entry], (at, landed): (usize, &Landed), by: &str, fleet_home: &Path) -> Result<(), Fault> {
    let dirs = seat_dirs(Some(fleet_home));
    let seats = dirs.as_ref().map(|(g, f)| fleetd_seats::record::SameSeats::new(g, f));
    let its_own = |l: &Landed| {
        let asked = rows.iter().rev().find_map(|e| match &e.event {
            Event::Asked(c) if c.id == l.change && c.asked_at_ms == l.asked_at_ms => Some(c),
            _ => None,
        });
        asked.and_then(|c| c.request.as_ref()).is_some_and(|r| same_seat_in(seats.as_ref(), &r.by, by))
    };
    let later = rows[at..].iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None });
    let with = later.filter(|l| l.undoes.is_none() && branch_of(&l.change) == branch_of(&landed.change) && !crate::take_out::is_gone(rows, l));
    match std::iter::once(landed).chain(with).find(|l| !its_own(l)) {
        None => Ok(()),
        Some(l) => Err(Fault(format!("{by} did not ask for {} ({}), and may take out only what it brought in by fleet land enter --request. Next: its author {} or the project's lead runs fleet land undo {} WHY", l.change.0, l.place.commit, l.author, landed.place.commit))),
    }
}

/// Whether the take-out commit `out_commit` held its lane read-first (via `--read-first` or a standing `--no`).
pub fn undo_held_read_first(rows: &[Entry], out_commit: &Oid) -> bool {
    rows.iter().any(|e| match &e.event {
        Event::Beat { did, .. } => words::read_first_asked(did).is_some_and(|rf| rf.undo.as_ref() == Some(out_commit)),
        _ => false,
    })
}

/// What each change on its way waits for, by its id, in words and since when: a file beside the orders, written anew by the
/// process that stands whenever it changes.
pub const NOW: &str = "now.json";
pub type Now = BTreeMap<String, (String, u64)>;

/// By the log's path. Empty where nobody wrote it: these are only the words of a wait.
pub fn waits_on(log: &Path) -> Now {
    let text = std::fs::read(log.with_extension("orders").join(NOW)).unwrap_or_default(); // fail-open-allow: only the words of a wait
    serde_json::from_slice(&text).unwrap_or_default()
}

/// What the engine says a change on its way stands at, in the words `fleet land heads` gives it: what it waits for, and
/// how long so far. None: the engine's now does not hold this change, so nothing is said of a wait.
pub fn waits_word(now: &Now, id: &str, now_ms: u64) -> Option<String> {
    now.get(id).map(|(what, since)| format!("{what}, {} s so far", now_ms.saturating_sub(*since) / 1000))
}

/// From the first ask of this very commit to its landing, or to now when it is not in. Its author can have asked many times.
pub fn took_ms(log: &[Entry], change: &Change, now_ms: u64) -> u64 {
    let first = log.iter().find(|e| matches!(&e.event, Event::Asked(c) if c.tip == change.tip && branch_of(&c.id) == branch_of(&change.id)));
    let landed = log.iter().rev().find(|e| matches!(&e.event, Event::Landed(l) if l.change == change.id && l.undoes.is_none()));
    landed.map_or(now_ms, |e| e.at_ms).saturating_sub(first.map_or(change.asked_at_ms, |e| e.at_ms))
}

/// Every change that was asked and has no answer: on its way now, or its process died.
pub fn open(log: &[Entry]) -> Vec<Change> {
    let mut open: BTreeMap<ChangeId, Change> = BTreeMap::new();
    for e in log {
        if let Some(id) = e.event.answers() {
            open.remove(id);
        } else if let Event::Asked(c) = &e.event {
            open.insert(c.id.clone(), c.clone());
        }
    }
    open.into_values().collect()
}

/// Those of them that wait only for the push check to read who can see the remote.
pub fn blind(log: &[Entry]) -> Vec<Change> {
    let told: BTreeMap<ChangeId, u64> = log.iter().filter_map(|e| if let Event::Beat { did, .. } = &e.event { Some((crate::watch::blind_of(did)?, e.at_ms)) } else { None }).collect();
    open(log).into_iter().filter(|c| told.get(&c.id).is_some_and(|at| *at >= c.asked_at_ms)).collect()
}

/// The landing of the change that was last asked with this commit, if it is on main.
fn answered_at(log: &[Entry], tip: &Oid) -> Option<Landed> {
    let c = log.iter().rev().find_map(|e| if let Event::Asked(c) = &e.event { (c.tip == *tip).then_some(c) } else { None })?;
    let Some((change, Entered::Landed(l))) = answered(log, &Asked::again(c.clone(), PathBuf::new())) else { return None };
    let out = log.iter().any(|e| matches!(&e.event, Event::TakenOut { change: gone, .. } if *gone == change.id));
    (!out).then_some(*l)
}

/// The non-undo landing whose commit on main is `commit`, if it has not been taken out since.
fn landed_at(log: &[Entry], commit: &Oid) -> Option<Landed> {
    let (at, l) = log.iter().enumerate().rev().find_map(|(i, e)| match &e.event {
        Event::Landed(l) if l.undoes.is_none() && l.place.commit == *commit => Some((i, l)),
        _ => None,
    })?;
    let out = log[at + 1..].iter().any(|e| matches!(&e.event, Event::TakenOut { change, .. } if *change == l.change));
    (!out).then(|| l.clone())
}

/// Every change that was refused only because too few had read it, and has been read since: when, and the change. A newer
/// commit of its branch, or any other answer, ends that.
pub fn read_since(log: &[Entry]) -> Vec<(u64, Change)> {
    let mut since = ReadSince::default();
    log.iter().for_each(|e| since.take(e));
    let all = since.all().map(|(read, c)| (read, c.clone())).collect();
    all
}

pub(crate) fn is_sha(name: &str) -> bool {
    name.len() >= 7 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The commits among these whose id begins so.
fn fits<'a>(name: &str, tips: impl Iterator<Item = &'a Oid>) -> BTreeSet<Oid> {
    tips.filter(|t| is_sha(name) && t.as_str().starts_with(name)).cloned().collect()
}

pub(crate) fn two_fit(name: &str, tips: &BTreeSet<Oid>) -> Fault {
    let all: Vec<&str> = tips.iter().map(Oid::as_str).collect();
    Fault(format!("{name} fits {} commits that were handed in: {}. Next: name the one that is meant", all.len(), all.join(", ")))
}

fn one_argument(tip: &str, cmd: &str) -> Option<Fault> {
    tip.trim().chars().any(char::is_whitespace).then(|| Fault(format!("the commit and the words came as one argument: {cmd}")))
}

/// Whether `seat` has a standing (non-ended) record in `<global>/.state/seat-archive/<seat>.json`.
pub fn is_archived(global: &Path, seat: &str) -> bool {
    let path = global.join(".state/seat-archive").join(format!("{}.json", seat.to_lowercase()));
    // fail-open-allow: a missing or unreadable archive file is not a standing archive
    let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) else { return false };
    let Ok(serde_json::Value::Object(doc)) = serde_json::from_slice(&raw) else { return false };
    matches!(doc.get("ended"), None | Some(serde_json::Value::Null))
}

fn cross_family_readers(dir: &Path, project: &Project, author: &str, theirs: &str) -> Vec<String> {
    let Some((global, _)) = seat_dirs(Some(dir)) else { return Vec::new() };
    let seats_dir = global.join("fleetd-front/seats");
    let Ok(names) = fleetd_seats::record::read_dir_names(&seats_dir) else { return Vec::new() };
    names.into_iter().filter(|seat| !is_archived(&global, seat)).filter_map(|seat| {
        let Ok(Some(record)) = fleetd_seats::record::record_read_in_dir(&seats_dir, &seat) else { return None };
        let inactive = |k: &str| match record.get(k) {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
            Some(serde_json::Value::String(s)) => !s.trim().is_empty(),
            Some(_) => true,
        };
        if inactive("retired") || inactive("archived") { return None; }
        let belongs = record.get("project").and_then(serde_json::Value::as_str).is_some_and(|p| p.trim().eq_ignore_ascii_case(project.name.trim()));
        belongs.then(|| seat).and_then(|seat| {
            let family = fleetd_infra::seatfamily::reading_family(&seat, &record)?;
            (!is_unknown(family) && readers::counts(&seat, family, author, theirs)).then_some(seat)
        })
    }).collect()
}

/// The named seats that may read, or that there is none. The base phrase stays so the refusal keeps its object and stays
/// one line; the named seats follow when there are any.
fn who_reads(readers: &[String]) -> String {
    if readers.is_empty() {
        "a seat of another family reads it, but none in this project: fleet dm the project's lead".to_owned()
    } else {
        format!("a seat of another family reads it: {}", readers.join(", "))
    }
}

/// Whether another commit of this branch was asked for after this one was last.
pub fn replaced(log: &[Entry], asked: &Asked) -> bool {
    let of = log.iter().rev().find_map(|e| if let Event::Asked(c) = &e.event { (branch_of(&c.id) == asked.branch).then_some(&c.tip) } else { None });
    let known = |e: &Entry| matches!(&e.event, Event::Asked(c) if c.tip == asked.tip && branch_of(&c.id) == asked.branch);
    of.is_some_and(|tip| *tip != asked.tip) && log.iter().any(known)
}

/// What became of exactly this commit of this branch when it was last asked. None: it was never asked, or is still open.
pub fn answered(log: &[Entry], asked: &Asked) -> Option<(Change, Entered)> {
    let is = |e: &Entry| if let Event::Asked(c) = &e.event { c.tip == asked.tip && branch_of(&c.id) == asked.branch } else { false };
    let at = log.iter().rposition(is)?;
    let Event::Asked(change) = &log[at].event else { return None };
    let through = |t: &Through| log[..at].iter().rev().find_map(|e| match &e.event {
        Event::Landed(l) if l.change == t.change && l.place.commit == t.commit => Some(Entered::Landed(Box::new(l.clone()))),
        _ => None,
    });
    let entered = change.through.as_ref().and_then(through).or_else(|| log[at..].iter().find_map(|e| match &e.event {
        Event::Landed(l) if l.change == change.id && l.undoes.is_none() => Some(Entered::Landed(Box::new(l.clone()))),
        Event::Refused { change: c, why, .. } if *c == change.id => Some(Entered::Refused(why.clone())),
        _ => None,
    }))?;
    Some((change.clone(), entered))
}

/// The landing by which alone this change is on main, or was: then with the commit that took both out.
pub fn only_through(log: &[Entry], change: &str) -> Option<(Through, Option<Oid>)> {
    let mut by = None;
    for e in log {
        match &e.event {
            Event::Asked(c) if c.id.0 == change => by = c.through.clone().map(|t| (t, None)),
            Event::TakenOut { change: c, commit, .. } if c.0 == change => by = by.map(|(t, _)| (t, Some(commit.clone()))),
            _ => {}
        }
    }
    by
}

/// The changes that went out with `change` by this commit, because they were in only through it.
pub fn went_with(log: &[Entry], change: &ChangeId, by: &Oid) -> Vec<ChangeId> {
    let with = |e: &Entry| match &e.event {
        Event::TakenOut { change: c, commit, .. } if commit == by && c != change => Some(c.clone()),
        _ => None,
    };
    log.iter().filter_map(with).collect()
}

/// Another git in the store holds one of its locks for a moment: that is waited for, and is never an answer to an author.
const LOCKED_TIMES: u32 = 60;
const LOCKED_PAUSE: Duration = Duration::from_millis(500);

/// Copies the tip into the project's store, so that it outlives the author's folder.
fn keep(store: &Path, asked: &Asked) -> Result<(), Fault> {
    let to = format!("+{0}:refs/asked/{0}", asked.tip);
    git(store, &["fetch".as_ref(), "--quiet".as_ref(), "--no-tags".as_ref(), "--no-write-fetch-head".as_ref(), "--".as_ref(), asked.from.as_os_str(), to.as_ref()])
}

/// Copies a commit into the project's store under no name: it is tried, and nobody hands it in.
pub fn bring(store: &Path, from: &Path, tip: &Oid) -> Result<(), Fault> {
    git(store, &["fetch".as_ref(), "--quiet".as_ref(), "--no-tags".as_ref(), "--no-write-fetch-head".as_ref(), "--".as_ref(), from.as_os_str(), tip.as_str().as_ref()])
}

/// A git that died with its box, or was killed, leaves its lock, and every later one stops at it. Whoever holds the log is the
/// only one who writes the store, so a lock counts only while a git that names this store still runs.
fn unlock(store: &Path) {
    let runs = |p: std::fs::DirEntry| {
        let line = std::fs::read(p.path().join("cmdline")).unwrap_or_default(); // fail-open-allow: it has ended, or is no process
        let words = String::from_utf8_lossy(&line);
        words.split('\0').next().is_some_and(|program| program.ends_with("git")) && words.contains(&*store.to_string_lossy())
    };
    let Ok(all) = std::fs::read_dir("/proc") else { return }; // fail-open-allow: where nobody says what runs a lock stays
    if all.flatten().any(runs) {
        return;
    }
    let mut dirs = vec![store.join(".git")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() { // fail-open-allow: the store is not there yet
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) && entry.file_name() != "objects" {
                dirs.push(path);
            } else if path.extension().is_some_and(|x| x == "lock") {
                let _ = std::fs::remove_file(&path); // fail-open-allow: git says so itself when it stays
            }
        }
    }
    drop_emptied(&store.join(".git"));
}

/// A box that dies leaves the files it wrote last empty. Git takes such an object for one it has, and fetches nothing while a
/// ref names it. So they go, and all refs with them: the next fetch brings main whole, and an open change is copied again.
fn drop_emptied(git: &Path) {
    let list = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>(); // fail-open-allow: the store is not there yet
    let objects = list(&git.join("objects")).into_iter().filter(|dir| dir.file_name().is_some_and(|n| n.len() == 2)).flat_map(|dir| list(&dir));
    let emptied: Vec<PathBuf> = objects.filter(|file| file.metadata().is_ok_and(|m| m.len() == 0)).collect();
    if emptied.is_empty() {
        return;
    }
    let refs = git.join("refs");
    // What stays of these is named by the next git, which stops at it.
    let _ = emptied.iter().try_for_each(std::fs::remove_file).and_then(|()| std::fs::write(git.join("HEAD"), "ref: refs/heads/none\n")); // fail-open-allow: as said above
    let _ = std::fs::remove_file(git.join("packed-refs")); // fail-open-allow: mostly there is none
    let _ = std::fs::remove_dir_all(&refs).and_then(|()| std::fs::create_dir_all(&refs)); // fail-open-allow: as said above
}

/// The store is there. Its address says whose repository this is to whoever runs a check in it.
fn stand_ready(store: &Path, url: &str) -> Result<(), Fault> {
    std::fs::create_dir_all(store).map_err(|e| Fault(format!("{}: {e}", store.display())))?;
    if !store.join(".git").exists() {
        git(store, &["init".as_ref(), "--quiet".as_ref()])?;
    }
    // Git leaves single objects and references to the disk's own time, and a box that is lost keeps them as empty files.
    // No git that works here starts a clean-up by itself: it would drop what a merge under check has not named yet.
    for (key, value) in [("core.fsync", "all"), ("core.fsyncMethod", "batch"), ("gc.auto", "0"), ("maintenance.auto", "false"), ("remote.origin.url", url)] {
        git(store, &["config".as_ref(), key.as_ref(), value.as_ref()])?;
    }
    Ok(())
}

/// The ONE git setting the landing copy takes from the project's registered checkout: the repository's own allow file, which
/// `checks` reads at the commit and at the push (`checks/pushed.go hostAllowKey`), only from the repository's own config, so a name a project's
/// checkout admits is lost where the landing runs unless its copy holds the key too. No other key is taken.
const REGISTERED_SETTING: &str = "fab.privateNamesAllow";

/// The setting [REGISTERED_SETTING] of a folder's own git config: None when it says nothing (exit 1), Err when it cannot be read.
fn own_setting(at: &Path) -> Result<Option<String>, String> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(QUIET_GIT).arg("-C").arg(at).args(["config", "--local", "--get", REGISTERED_SETTING]);
    // Only --local is read, so neither GIT_CONFIG nor a user-wide setting speaks for the repository.
    cmd.env_remove("GIT_CONFIG");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE"] {
        cmd.env_remove(name);
    }
    let ran = child::bounded(&mut cmd, None, SETTING_WALL).map_err(|e| format!("git: {e}"))?;
    match ran.code() {
        Some(0) => Ok(Some(ran.out_text().trim().to_owned())),
        Some(1) => Ok(None),
        _ => Err("the folder's git config cannot be read".to_owned()),
    }
}

/// Puts [REGISTERED_SETTING] of the project's registered checkout (`fleet projects`' record of it) into the landing copy's own
/// config, and takes it out of the copy again when the checkout says it no more. Asked whenever the store is stood ready: at the
/// engine's start, and again with every change handed in, so a value that changed there is followed here.
///
/// fail-open-allow: the copy is left as it stands when the registry names no checkout of the project, when that checkout does
/// not read, or when its config says nothing at all. Every one of those admits nothing, which is what the landing already does
/// with no key of its own, so nothing here ever widens what is admitted. The value is never written down and never said.
fn follow_registered_setting(dir: &Path, store: &Path, project: &str) -> Result<(), Fault> {
    let global = dir.join("_global");
    let asked = right::checkout_at(&global, &fabhome::beside(dir), project);
    let asked = asked.map_err(|why| Fault(format!("the landing copy keeps {} of the project's registered checkout: {why}", REGISTERED_SETTING)))?;
    let value = match own_setting(&asked) {
        Ok(value) => value,
        // A checkout whose own config does not read keeps what the copy already has, so a lost setting is never the loss of it.
        Err(_) => return Ok(()),
    };
    let now = own_setting(store).map_err(|why| Fault(format!("the landing copy's own git config: {why}")))?;
    if value == now {
        return Ok(());
    }
    match &value {
        Some(value) => git(store, &["config".as_ref(), REGISTERED_SETTING.as_ref(), value.as_ref()])?,
        None => {
            let _ = git(store, &["config".as_ref(), "--unset-all".as_ref(), REGISTERED_SETTING.as_ref()]);
            // Read the key back: an unset that did not take would leave the checkout's removal unheeded here, so it must be said.
            // Only whether the key is still present is reported; its value never is.
            if let Ok(Some(_)) = own_setting(store) {
                eprintln!("land: the landing copy's {REGISTERED_SETTING} is STILL PRESENT after unset; the checkout removed it but the copy keeps it");
                return Err(Fault(format!("the landing copy's {REGISTERED_SETTING} is still present after unset")));
            }
        }
    }
    // One line that it changed, never what changed: not the value, and never a row of the list.
    eprintln!("land: the landing copy's {REGISTERED_SETTING} now stands as the project's registered checkout has it");
    Ok(())
}

fn git(store: &Path, args: &[&std::ffi::OsStr]) -> Result<(), Fault> {
    let mut tries = 0;
    loop {
        match git_once(store, args) {
            Err(Fault(why)) if tries < LOCKED_TIMES && (why.contains(".lock") || why.contains("could not lock")) => std::thread::sleep(LOCKED_PAUSE),
            said => return said,
        }
        tries += 1;
    }
}

fn git_once(store: &Path, args: &[&std::ffi::OsStr]) -> Result<(), Fault> {
    use fleetd_infra::child::{bounded, QUIET_GIT};
    let mut cmd = std::process::Command::new("git");
    cmd.args(QUIET_GIT).arg("-C").arg(store).args(args);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"] {
        cmd.env_remove(name);
    }
    let ran = bounded(&mut cmd, None, FETCH_WALL).map_err(|e| Fault(format!("git: {e}")))?;
    if ran.ok() { Ok(()) } else { Err(Fault(format!("the change could not be copied into {}: {}", store.display(), ran.err_text().trim()))) }
}

fn parents(store: &Path, commit: &Oid) -> Result<Vec<Oid>, Fault> {
    let out = std::process::Command::new("git")
        .args(QUIET_GIT)
        .arg("-C").arg(store)
        .args(["rev-list", "--parents", "-n", "1", commit.as_str()])
        .output()
        .map_err(|e| Fault(format!("git: {e}")))?;
    if !out.status.success() {
        return Err(Fault(format!("git rev-list --parents failed: {}", String::from_utf8_lossy(&out.stderr))));
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<&str> = line.split_whitespace().collect();
    // parts[0] is the commit itself; parts[1..] are the parents.
    let parents: Vec<Oid> = parts.iter().skip(1).filter_map(|s| Oid::try_from(s.to_string()).ok()).collect();
    Ok(parents)
}

/// So many of the newest handed-in tips are asked whether they hold a commit that somebody read and nobody handed in.
const HANDED_LOOKED_AT: usize = 64;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{Danger, Place, Touched};

    struct FixedTime(u64);
    impl Time for FixedTime {
        fn now_ms(&self) -> u64 {
            self.0
        }
    }

    struct StubEnter {
        brought: Option<Landed>,
    }
    impl Enter for StubEnter {
        fn enter(&self, _: &Change) -> Result<Entered, Fault> {
            unreachable!()
        }
        fn undo(&self, _: &ChangeId, _: &Because) -> Result<Entered, Fault> {
            unreachable!()
        }
        fn brought(&self, _: &Oid) -> Result<Option<Landed>, Fault> {
            Ok(self.brought.clone())
        }
    }

    fn oid(c: char) -> Oid {
        Oid::try_from(c.to_string().repeat(40)).unwrap()
    }

    fn sample_change(id: &str, tip: char, asked_at_ms: u64, through: Option<Through>) -> Change {
        Change {
            id: ChangeId(id.into()),
            project: "p".into(),
            author: "ann".into(),
            author_family: "claude".into(),
            tip: oid(tip),
            base: oid('1'),
            asked_at_ms,
            read: None,
            through,
            message: None,
            because: None,
            request: None,
            read_first: false, reader: None,
        }
    }

    fn sample_landed(id: &str, commit: char, asked_at_ms: u64, undoes: Option<&str>) -> Landed {
        Landed {
            change: ChangeId(id.into()),
            author: "ann".into(),
            place: Place { commit: oid(commit), tree: oid('d'), parent: oid('1') },
            touched: Touched::default(),
            chosen: Vec::new(),
            asked_at_ms,
            waited: Vec::new(),
            undoes: undoes.map(|u| ChangeId(u.into())),
            unread: false,
            none_owed: None,
            reader_ms: 0,
            lines: None,
            looked_at: None,
        }
    }

    fn sample_project() -> Project {
        Project {
            name: "p".into(),
            url: "/tmp/p".into(),
            trunk: "main".into(),
            secrets: Vec::new(),
            secrets_files: Vec::new(),
            tests_whole_on: vec![],
            types: Vec::new(),
            lints: Vec::new(),
            test: Vec::new(),
            proof: String::new(),
            tests: Vec::new(),
            tests_parts: Vec::new(),
            parts: Vec::new(),
            dangers: BTreeMap::new(),
            dangers_mode: Default::default(),
            guard: None,
            joins: BTreeMap::new(),
            publish_after: Default::default(),
            reader_wait_ms: Default::default(),
            joined: Default::default(),
            readers: Default::default(),
            families: BTreeMap::new(),
            commits: Default::default(),
            tests_behind: Default::default(),
            judge: vec![],
            person: None,
            requests: None,
            job: Vec::new(),
            jobs: Default::default(),
            door_core_ms: 0,
            chosen_core_ms: 0,
            log_keep_days: crate::kinds::DEFAULT_LOG_KEEP_DAYS,
        }
    }

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-land-desk-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// danger: lost-data: the end of a lane's name takes out the lane that was not meant, or the answer names no next step
    #[test]
    fn the_end_of_a_lanes_name_means_the_one_lane_that_ends_so() {
        let log = Rows::default();
        let say = |e: Event| { log.append(1, e).unwrap(); };
        let land = |id: &str, commit: char| say(Event::Landed(sample_landed(id, commit, 1, None)));
        let out = |id: &str| say(Event::TakenOut { change: ChangeId(id.into()), commit: oid('9'), because: Because::Word { by: "ann".into(), why: "w".into() }, reds: vec![] });
        let meant = |name: &str| full_name(&log.after(0, usize::MAX).unwrap(), name).map_err(|e| e.0);
        let is = |name: &str, lane: &str| assert_eq!(meant(name).unwrap(), lane, "{name}");
        land("lane/g4", '2');
        land("lane/g4~2", '3');
        is("g4", "lane/g4");
        is("g4~2", "lane/g4~2");
        is("lane/g4", "lane/g4");
        is("4", "4");
        // Out: the word still means it, so that the answer is that it is out.
        out("lane/g4");
        out("lane/g4~2");
        is("g4", "lane/g4");
        // The same word again never goes on to another lane that ends so.
        land("other/g4", '4');
        let no = meant("g4").unwrap_err();
        assert!(no.starts_with("g4 is the end of 2 lanes' names: other/g4, lane/g4. ") && no.ends_with("fleet land undo other/g4 WHY"), "{no}");
        land("lane/g4~3", '5');
        let no = meant("g4").unwrap_err();
        assert!(no.starts_with("g4 is the end of 2 lanes' names: lane/g4, other/g4. ") && no.ends_with("fleet land undo lane/g4 WHY"), "{no}");
        // A lane of this very name is the one meant, on main and out.
        land("g4", '6');
        land("g4~2", '7');
        is("g4", "g4");
        out("g4");
        out("g4~2");
        is("g4", "g4");
        is("g4~2", "g4~2");
        let rows = log.after(0, usize::MAX).unwrap();
        assert_eq!(to_undo(&rows, "g4", 1).unwrap().unwrap().1.change.0, "g4");
        assert_eq!(to_undo(&rows, "g4~2", 1).unwrap().unwrap().1.change.0, "g4~2");
    }

    #[test]
    fn desk_took_ms_uses_incremental_book_and_matches_full_log() {
        let dir = temp_home("took-ms");
        let desk = Desk::new(&dir);
        let room = desk.room("p").unwrap();

        let c1 = sample_change("lane/a", 'a', 999, None);
        let c1_reasked = sample_change("lane/a", 'a', 1500, None);
        let c1_next = sample_change("lane/a~2", 'a', 2000, None);

        // Unasked change falls back to change.asked_at_ms and now_ms.
        let rows = room.log.after(0, usize::MAX).unwrap();
        assert_eq!(desk.took_ms(&c1, 5_000).unwrap(), took_ms(&rows, &c1, 5_000));

        // Multiple asks of same (branch, tip) use the FIRST ask timestamp.
        room.log.append(1_000, Event::Asked(c1.clone())).unwrap();
        room.log.append(2_000, Event::Asked(c1_reasked.clone())).unwrap();
        let seq = room.log.append(3_000, Event::Asked(c1_next.clone())).unwrap();
        let rows = room.log.after(0, usize::MAX).unwrap();
        assert_eq!(desk.took_ms(&c1, 8_000).unwrap(), 7_000);
        assert_eq!(desk.took_ms(&c1, 8_000).unwrap(), took_ms(&rows, &c1, 8_000));
        assert_eq!(desk.took_ms(&c1_next, 8_000).unwrap(), took_ms(&rows, &c1_next, 8_000));
        assert_eq!(held(&room.book).read_to, seq, "Desk::took_ms must advance room.book incrementally");

        // Landed at 4_500 -> uses landing timestamp, not now_ms.
        room.log.append(4_500, Event::Landed(sample_landed("lane/a", '2', 1_000, None))).unwrap();
        let rows = room.log.after(0, usize::MAX).unwrap();
        assert_eq!(desk.took_ms(&c1, 9_000).unwrap(), 3_500);
        assert_eq!(desk.took_ms(&c1, 9_000).unwrap(), took_ms(&rows, &c1, 9_000));

        // Taken out and re-landed with same ChangeId -> uses newest non-undo landing.
        room.log.append(5_000, Event::TakenOut {
            change: ChangeId("lane/a".into()),
            commit: oid('3'),
            because: Because::Word { by: "bob".into(), why: "oops".into() },
            reds: vec![],
        }).unwrap();
        room.log.append(6_500, Event::Landed(sample_landed("lane/a", '4', 1_000, None))).unwrap();
        // Undo landing with undoes: Some(...) must NOT overwrite landed_at_ms.
        let last_seq = room.log.append(7_500, Event::Landed(sample_landed("lane/a", '5', 1_000, Some("lane/a")))).unwrap();
        let rows = room.log.after(0, usize::MAX).unwrap();
        assert_eq!(desk.took_ms(&c1, 9_000).unwrap(), 5_500);
        assert_eq!(desk.took_ms(&c1, 9_000).unwrap(), took_ms(&rows, &c1, 9_000));
        assert_eq!(held(&room.book).read_to, last_seq);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desk_read_uses_incremental_book_for_landed_commit_at_ms() {
        let dir = temp_home("read-at-ms");
        let desk = Desk::new(&dir);
        let project = sample_project();
        let room = desk.room("p").unwrap();
        let c1 = sample_change("lane/a", 'a', 1_000, None);
        let first_landed = sample_landed("lane/a", '2', 1_000, Some("lane/prev"));
        room.log.append(1_000, Event::Asked(c1)).unwrap();
        // First Landed for commit '2' is at 60_000 (even with undoes: Some), second is at 180_000.
        // Desk::read must match the FIRST Event::Landed for that commit.
        room.log.append(60_000, Event::Landed(first_landed.clone())).unwrap();
        let last_seq = room.log.append(180_000, Event::Landed(sample_landed("lane/other", '2', 1_000, None))).unwrap();

        *held(&room.enter) = Some((project.clone(), Arc::new(StubEnter { brought: Some(first_landed) })));
        let family = |seat: &str| match seat {
            "ann" => Some("claude".into()),
            "bob" => Some("gemini".into()),
            "carl" => Some("openai".into()),
            _ => None,
        };
        let (lines, on_main) = desk.read(&project, oid('a').as_str(), "bob", &family, &FixedTime(360_000), (None, None)).unwrap();
        assert!(on_main);
        let s = &lines[0];
        assert!(s.starts_with("bob (gemini) has read "), "missing reader: {s}");
        assert!(s.contains(oid('a').as_str()), "missing tip: {s}");
        assert!(s.contains("on main since 5 min as "), "expected 5 min from first landed at 60_000, got: {s}");
        assert!(s.contains(oid('2').as_str()), "missing landed commit: {s}");
        assert!(s.contains("(lane/a)"), "missing branch: {s}");
        assert!(s.ends_with(": its read is done, nothing to enter") || s.ends_with(": it still waits for a read by another family, nothing to enter"), "missing settled answer: {s}");
        // Desk::read appends Event::Read at last_seq + 1 and then refreshes room.book for at_ms.
        assert_eq!(held(&room.book).read_to, last_seq + 1, "Desk::read must refresh room.book incrementally instead of scanning log from 0");
        let (lines, _) = desk.read(&project, oid('a').as_str(), "carl", &family, &FixedTime(370_000), (None, Some("the row is proved".into()))).unwrap();
        assert!(!lines.is_empty(), "a reading of a commit on main says something: {lines:?}");
        let row = room.log.after(0, usize::MAX).unwrap().iter().rev()
            .find_map(|e| match &e.event { Event::Read { by, why: Some(w), .. } if by.starts_with("carl") => Some(w.clone()), _ => None });
        assert_eq!(row.as_deref(), Some("the row is proved"), "the words of the reading stand beside its row");
        // danger: refusal: a yes written before another reader's no takes that no back unseen, and the fault goes in
        let no = words::No { tip: oid('a'), by: "eve".into(), family: "blue".into(), why: "it loses a row".into(), hand: None };
        let at = room.log.append(190_000, Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_no(&no), ended: None }).unwrap();
        let carl = |why: &str| desk.read(&project, oid('a').as_str(), "carl", &family, &FixedTime(371_000), (None, Some(why.into())));
        let said = carl("both older faults are cured").unwrap_err().0;
        assert!(said.starts_with("not booked: eve said no") && said.contains("it loses a row") && room.log.after(at, 9).unwrap().is_empty(), "{said}");
        carl("the no is wrong: the row is proved").unwrap();
        carl("and once more").unwrap();
        room.log.append(200_000, Event::Landed(sample_landed("lane/a", '3', 1_000, None))).unwrap();
        // The name handed in again with another commit, after it landed: the answer still names the one that landed.
        room.log.append(210_000, Event::Asked(sample_change("lane/a", 'c', 205_000, None))).unwrap();
        let before = room.log.after(0, usize::MAX).unwrap().len();
        let why = desk.read(&project, oid('3').as_str(), "bob", &family, &FixedTime(360_000), (None, None)).unwrap_err().0;
        assert!(why.contains("this is the merge") && why.contains("lane/a") && why.contains(&format!("Next: type that: fleet land read {} WORDS", oid('a').as_str())), "{why}");
        assert_eq!(room.log.after(0, usize::MAX).unwrap().len(), before, "a merge commit's read writes nothing");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_squash_merged_commit_can_be_stamped_read() {
        let dir = temp_home("squash-read");
        let desk = Desk::new(&dir);
        let project = sample_project();
        let room = desk.room("p").unwrap();

        // Create a real git repo with a squash commit (one parent) and a true merge (two parents).
        let store = room.store.clone();
        std::fs::create_dir_all(&store).unwrap();
        let s = |args: &[&str]| -> Result<(), Fault> { git(&store, &args.iter().map(|s| s.as_ref()).collect::<Vec<_>>()) };
        s(&["init", "-q"]).unwrap();
        s(&["config", "user.email", "test@example.com"]).unwrap();
        s(&["config", "user.name", "Test"]).unwrap();
        std::fs::write(store.join("file.txt"), "content\n").unwrap();
        s(&["add", "."]).unwrap();
        s(&["commit", "-q", "-m", "initial"]).unwrap();

        // Squash commit: one parent.
        std::fs::write(store.join("file.txt"), "content2\n").unwrap();
        s(&["add", "."]).unwrap();
        s(&["commit", "-q", "-m", "squash"]).unwrap();
        let squash = Oid::try_from(String::from_utf8_lossy(
            &std::process::Command::new("git").args(["-C", store.to_str().unwrap(), "rev-parse", "HEAD"]).output().unwrap().stdout
        ).trim().to_owned()).unwrap();

        // True merge: two parents.
        s(&["checkout", "-q", "-b", "branch"]).unwrap();
        std::fs::write(store.join("file.txt"), "branch\n").unwrap();
        s(&["add", "."]).unwrap();
        s(&["commit", "-q", "-m", "branch"]).unwrap();
        s(&["checkout", "-q", "master"]).unwrap();
        s(&["merge", "--no-ff", "-q", "-m", "merge", "branch"]).unwrap();
        let merge = Oid::try_from(String::from_utf8_lossy(
            &std::process::Command::new("git").args(["-C", store.to_str().unwrap(), "rev-parse", "HEAD"]).output().unwrap().stdout
        ).trim().to_owned()).unwrap();

        // Log: both commits landed with their real OIDs, but no Asked row names their lane tips.
        let squash_landed = Landed {
            change: ChangeId("lane/a".into()),
            author: "ann".into(),
            place: Place { commit: squash.clone(), tree: oid('d'), parent: oid('1') },
            touched: Touched::default(),
            chosen: Vec::new(),
            none_owed: None,
            asked_at_ms: 1_000,
            waited: Vec::new(),
            undoes: None,
            unread: false,
            lines: None,
            reader_ms: 0,
            looked_at: None,
        };
        room.log.append(1_000, Event::Landed(squash_landed)).unwrap();

        let merge_landed = Landed {
            change: ChangeId("lane/a".into()),
            author: "ann".into(),
            place: Place { commit: merge.clone(), tree: oid('d'), parent: oid('1') },
            touched: Touched::default(),
            chosen: Vec::new(),
            none_owed: None,
            asked_at_ms: 2_000,
            waited: Vec::new(),
            undoes: None,
            unread: false,
            lines: None,
            reader_ms: 0,
            looked_at: None,
        };
        room.log.append(2_000, Event::Landed(merge_landed)).unwrap();

        let family = |seat: &str| Some(if seat == "bob" { "gemini" } else { "claude" }.to_owned());

        // Nobody of the author's own family stamps it, the author least.
        for own in ["ann", "cat"] {
            let why = desk.read(&project, squash.as_str(), own, &family, &FixedTime(2_500), (None, None)).unwrap_err().0;
            assert!(why.contains("a seat of another family reads it"), "{why}");
        }

        // Without the author's family, one reader cannot clear the squash landing.
        let bob_only = |seat: &str| (seat == "bob").then(|| "gemini".to_owned());
        let why = desk.read(&project, squash.as_str(), "bob", &bob_only, &FixedTime(2_750), (None, None)).unwrap_err().0;
        assert!(why.contains("fleet seat set ann --family NAME"), "{why}");
        assert!(!room.log.after(0, usize::MAX).unwrap().iter().any(|e| matches!(&e.event, Event::Read { tip,.. } if tip == &squash)));

        // Squash commit (one parent): stamped read.
        let (said, _) = desk.read(&project, squash.as_str(), "bob", &family, &FixedTime(3_000), (None, None)).unwrap();
        assert!(said[0].contains("the squash merge commit"), "{:?}", said);

        let second_parent = Oid::try_from(String::from_utf8_lossy(
            &std::process::Command::new("git").args(["-C", store.to_str().unwrap(), "rev-parse", "HEAD^2"]).output().unwrap().stdout
        ).trim().to_owned()).unwrap();
        let why = desk.read(&project, merge.as_str(), "bob", &family, &FixedTime(4_000), (None, None)).unwrap_err().0;
        assert!(why.contains("this is the merge") && why.contains(&format!("lane tip is {}", second_parent.as_str())), "{why}");
        assert!(why.contains(&format!("fleet land read {} WORDS", second_parent.as_str())), "{why}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_whose_commit_argument_holds_a_blank_is_refused_with_one_line_that_names_the_call() {
        let dir = temp_home("blank-commit");
        let desk = Desk::new(&dir);
        let project = sample_project();
        let room = desk.room("p").unwrap();
        let c1 = sample_change("lane/a", 'a', 1_000, None);
        room.log.append(1_000, Event::Asked(c1)).unwrap();
        let family = |_seat: &str| Some("claude".to_owned());
        // The commit and the words came as one argument: the sha is whole, but the blank makes it one argument.
        let why = desk.read(&project, "abc1234 the row is proved", "bob", &family, &FixedTime(2_000), (None, None)).unwrap_err().0;
        assert!(why.contains("the commit and the words came as one argument"), "{why}");
        assert!(why.contains("fleet land read SHA WORDS"), "{why}");
        // One line, and it names the call: the usage block is not printed under it.
        assert!(!why.contains("usage"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_same_family_read_names_the_agents_of_another_family_that_can_read() {
        let dir = temp_home("cross-family-names");
        let desk = Desk::new(&dir);
        let project = sample_project();
        let room = desk.room("p").unwrap();
        let seats = dir.join("_global/fleetd-front/seats");
        std::fs::create_dir_all(&seats).unwrap();
        // zed reads with gemini, a family of another family than ann's claude, and belongs to project p.
        std::fs::write(seats.join("zed.json"), r#"{"seat":"zed","project":"p","family":"gemini"}"#).unwrap();
        let c1 = sample_change("lane/a", 'a', 1_000, None);
        room.log.append(1_000, Event::Asked(c1.clone())).unwrap();
        let family = |_seat: &str| Some("claude".to_owned());
        // cat (claude) reads ann's claude change: same family, refused, and now the line names zed.
        let why = desk.read(&project, c1.tip.as_str(), "cat", &family, &FixedTime(2_000), (None, None)).unwrap_err().0;
        assert!(why.contains("a seat of another family reads it"), "{why}");
        assert!(why.contains("zed"), "names the agent of another family that can read: {why}");
        // An archived seat reads nothing: the line says there is none and points to the lead.
        std::fs::create_dir_all(dir.join("_global/.state/seat-archive")).unwrap();
        std::fs::write(dir.join("_global/.state/seat-archive/zed.json"), "{}").unwrap();
        let why = desk.read(&project, c1.tip.as_str(), "cat", &family, &FixedTime(3_000), (None, None)).unwrap_err().0;
        assert!(why.contains("none in this project"), "says there is none: {why}");
        assert!(why.contains("fleet dm the project's lead"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_short_name_is_the_one_handed_in_commit_that_it_fits() {
        let dir = temp_home("short-name");
        let desk = Desk::new(&dir);
        let room = desk.room("p").unwrap();
        let project = sample_project();
        let ask = |id: &str, tip: &Oid, at: u64| {
            let c = Change { tip: tip.clone(), ..sample_change(id, 'a', at, None) };
            room.log.append(at, Event::Asked(c)).unwrap();
        };
        let family = |seat: &str| Some(if seat == "bob" { "gpt" } else { "claude" }.to_owned());
        let read = |tip: &str| desk.read(&project, tip, "bob", &family, &FixedTime(9_000), (None, None));
        let tip = Oid::try_from("ab".repeat(20)).unwrap();
        ask("lane/one", &tip, 1_000);
        ask("lane/one-again", &tip, 2_000);
        let (lines, _) = read("abababa").unwrap();
        assert!(lines[0].contains(&format!("lane/one-again ({tip})")), "one commit under two names is one: {lines:?}");
        let other = Oid::try_from("ab".repeat(19) + "cd").unwrap();
        ask("lane/two", &other, 3_000);
        let rows = room.log.after(0, usize::MAX).unwrap().len();
        let no = desk.no(&project, "abababa", "bob", "wrong", None, &family, &FixedTime(9_000));
        for why in [read("abababa").unwrap_err().0, no.unwrap_err().0] {
            assert!(why.contains(tip.as_str()) && why.contains(other.as_str()), "{why}");
        }
        assert_eq!(room.log.after(0, usize::MAX).unwrap().len(), rows, "nothing is written for either");
        assert!(read(other.as_str()).unwrap().0[0].contains("lane/two"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desk_read_since_uses_incremental_book_and_matches_full_log() {
        let dir = temp_home("read-since");
        let desk = Desk::new(&dir);
        let room = desk.room("p").unwrap();
        let assert_matches = |tip: &str| {
            let rows = room.log.after(0, usize::MAX).unwrap();
            let expected = read_since(&rows).into_iter().map(|(_, c)| c).find(|c| c.tip.as_str().starts_with(tip));
            assert_eq!(desk.read_since("p", tip).unwrap(), expected, "mismatch for tip {tip}");
        };

        let read_first = || Refusal::ReadFirst(BTreeSet::from([Danger::Guard]));
        let c1 = sample_change("lane/a", 'a', 1_000, None);
        let c2 = sample_change("lane/b", 'b', 1_100, None);
        let c3 = sample_change("lane/c", 'c', 1_200, Some(Through { change: ChangeId("lane/z".into()), commit: oid('9') }));
        let c4 = sample_change("lane/d", 'd', 1_300, None);
        let c5 = sample_change("lane/e", 'a', 1_400, None);

        // 1. ReadFirst refusal + same-family read (case-insensitive) ignored + other-family read activates.
        room.log.append(1_000, Event::Asked(c1.clone())).unwrap();
        room.log.append(1_010, Event::Refused { change: c1.id.clone(), author: "ann".into(), why: read_first(), legs: vec![] }).unwrap();
        room.log.append(1_020, Event::Read { tip: c1.tip.clone(), by: "ann2".into(), family: "CLAUDE".into() , said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", oid('a').as_str()).unwrap(), None);
        assert_matches(&oid('a').as_str()[..8]);

        room.log.append(1_030, Event::Read { tip: c1.tip.clone(), by: "bob".into(), family: "gemini".into() , said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", &oid('a').as_str()[..8]).unwrap(), Some(c1.clone()));
        assert_matches(&oid('a').as_str()[..8]);

        room.log.append(1_040, Event::Asked(c5.clone())).unwrap();
        room.log.append(1_050, Event::Refused { change: c5.id.clone(), author: "ann".into(), why: read_first(), legs: vec![] }).unwrap();
        room.log.append(1_060, Event::Read { tip: c5.tip.clone(), by: "carl".into(), family: "openai".into() , said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", oid('a').as_str()).unwrap(), Some(c1.clone()));
        assert_matches(oid('a').as_str());

        room.log.append(1_070, Event::Landed(sample_landed("lane/a", '2', 1_000, None))).unwrap();
        assert_eq!(desk.read_since("p", oid('a').as_str()).unwrap(), Some(c5.clone()));
        assert_matches(oid('a').as_str());

        room.log.append(1_080, Event::Landed(sample_landed("lane/e", '3', 1_400, Some("lane/a")))).unwrap();
        assert_eq!(desk.read_since("p", oid('a').as_str()).unwrap(), None);
        assert_matches(oid('a').as_str());

        // 2. Read BEFORE Refused(ReadFirst) still activates once Refused(ReadFirst) arrives,
        // and a subsequent non-ReadFirst refusal clears it.
        room.log.append(2_000, Event::Asked(c2.clone())).unwrap();
        room.log.append(2_010, Event::Read { tip: c2.tip.clone(), by: "bob".into(), family: "gemini".into() , said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", oid('b').as_str()).unwrap(), None);
        room.log.append(2_020, Event::Refused { change: c2.id.clone(), author: "ann".into(), why: read_first(), legs: vec![] }).unwrap();
        assert_eq!(desk.read_since("p", oid('b').as_str()).unwrap(), Some(c2.clone()));
        assert_matches(oid('b').as_str());
        room.log.append(2_030, Event::Refused { change: c2.id.clone(), author: "ann".into(), why: Refusal::Hook("bad".into()), legs: vec![] }).unwrap();
        assert_eq!(desk.read_since("p", oid('b').as_str()).unwrap(), None);
        assert_matches(oid('b').as_str());

        // 3. Change with through.is_some() is ignored even if refused + read.
        room.log.append(3_000, Event::Asked(c3.clone())).unwrap();
        room.log.append(3_010, Event::Refused { change: c3.id.clone(), author: "ann".into(), why: read_first(), legs: vec![] }).unwrap();
        room.log.append(3_020, Event::Read { tip: c3.tip.clone(), by: "bob".into(), family: "gemini".into() , said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", oid('c').as_str()).unwrap(), None);
        assert_matches(oid('c').as_str());

        // 4. Re-asking same ChangeId with a new tip resets prior refused/read state.
        room.log.append(4_000, Event::Asked(c4.clone())).unwrap();
        room.log.append(4_010, Event::Refused { change: c4.id.clone(), author: "ann".into(), why: read_first(), legs: vec![] }).unwrap();
        room.log.append(4_020, Event::Read { tip: c4.tip.clone(), by: "bob".into(), family: "gemini".into() , said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", oid('d').as_str()).unwrap(), Some(c4.clone()));
        let c4_new = sample_change("lane/d", 'e', 4_030, None);
        let last_seq = room.log.append(4_030, Event::Asked(c4_new)).unwrap();
        assert_eq!(desk.read_since("p", oid('d').as_str()).unwrap(), None);
        assert_matches(oid('d').as_str());
        assert_eq!(held(&room.book).read_to, last_seq);
        // 5. A --no of another family stands on the commit: a bare yes does not let it in, a yes with words of its own does.
        let c6 = sample_change("lane/f", 'f', 5_000, None);
        room.log.append(5_000, Event::Asked(c6.clone())).unwrap();
        room.log.append(5_010, Event::Refused { change: c6.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(BTreeSet::from([Danger::Guard])), legs: vec![] }).unwrap();
        let no = words::No { tip: c6.tip.clone(), by: "eve".into(), family: "blue".into(), why: "it loses a row".into(), hand: None };
        room.log.append(5_020, Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_no(&no), ended: None }).unwrap();
        room.log.append(5_030, Event::Read { tip: c6.tip.clone(), by: "bob".into(), family: "gemini".into(), said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", oid('f').as_str()).unwrap(), None, "a bare yes does not lift a no of another family");
        assert_matches(oid('f').as_str());
        room.log.append(5_040, Event::Read { tip: c6.tip.clone(), by: "bob".into(), family: "gemini".into(), said: None, why: Some("the row is proved".into()) }).unwrap();
        assert_eq!(desk.read_since("p", oid('f').as_str()).unwrap(), Some(c6.clone()), "a yes with words of its own lifts it");
        assert_matches(oid('f').as_str());
        // The very seat that said the no takes it back with a bare yes, as it does at the door.
        let c7 = sample_change("lane/g", '7', 6_000, None);
        room.log.append(6_000, Event::Asked(c7.clone())).unwrap();
        room.log.append(6_010, Event::Refused { change: c7.id.clone(), author: "ann".into(), why: read_first(), legs: vec![] }).unwrap();
        let no2 = words::No { tip: c7.tip.clone(), by: "eve".into(), family: "blue".into(), why: "it loses a row".into(), hand: None };
        room.log.append(6_020, Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_no(&no2), ended: None }).unwrap();
        room.log.append(6_030, Event::Read { tip: c7.tip.clone(), by: "eve".into(), family: "blue".into(), said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", oid('7').as_str()).unwrap(), Some(c7.clone()), "a bare yes of the seat that said the no takes it back");
        assert_matches(oid('7').as_str());

        // A fresh pair of refusals: a bare retraction only answers its own seat.
        let other = words::No { by: "bob".into(), family: "gemini".into(), ..no2.clone() };
        room.log.append(6_040, Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_no(&other), ended: None }).unwrap();
        room.log.append(6_050, Event::Beat { tally: None, part: "enter".into(), round: 0, did: words::say_no(&no2), ended: None }).unwrap();
        room.log.append(6_060, Event::Refused { change: c7.id.clone(), author: "ann".into(), why: Refusal::NotAllowed(no2.refusal_of(&c7.tip)), legs: vec![] }).unwrap();
        room.log.append(6_070, Event::Read { tip: c7.tip.clone(), by: "eve".into(), family: "blue".into(), said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", c7.tip.as_str()).unwrap(), None, "the other seat's no still stands");
        assert_matches(c7.tip.as_str());
        room.log.append(6_080, Event::Read { tip: c7.tip.clone(), by: "bob".into(), family: "gemini".into(), said: None, why: None }).unwrap();
        assert_eq!(desk.read_since("p", c7.tip.as_str()).unwrap(), Some(c7.clone()), "both seats took back their own no");
        assert_matches(c7.tip.as_str());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: `Desk::no` on an already-landed flagged change must record a `words::No`
    /// finding (for both lane tip and landed merge commit) while rejecting same-family `--no`, and
    /// on an unflagged landed change must still return `done = false` and name `fleet land unread fix`.
    #[test]
    fn desk_no_on_flagged_landed_commit_records_finding_and_unflagged_names_unread_fix() {
        let dir = temp_home("no-flagged-landed");
        let desk = Desk::new(&dir);
        let project = sample_project();
        let room = desk.room("p").unwrap();
        let family = |seat: &str| match seat {
            "ann" | "ann2" => Some("claude".into()),
            "bob" => Some("gemini".into()),
            "carl" => Some("gpt".into()),
            _ => None,
        };

        // 1. Flagged unread landing on main: tip = 'a', merge commit = '2'.
        let c1 = sample_change("lane/flagged", 'a', 1_000, None);
        let mut l1 = sample_landed("lane/flagged", '2', 1_000, None);
        l1.unread = true;
        l1.touched.dangers.insert(Danger::Guard);
        room.log.append(1_000, Event::Asked(c1)).unwrap();
        room.log.append(2_000, Event::Landed(l1)).unwrap();

        // Same-family --no on a flagged landed change is refused.
        let err = desk.no(&project, oid('a').as_str(), "ann2", "same fam", None, &family, &FixedTime(3_000)).unwrap_err();
        assert!(err.0.contains("this no does not count"), "{err:?}");

        // Cross-family --no by lane tip records a words::No finding and returns done = true.
        let (lines, done) = desk.no(&project, oid('a').as_str(), "bob", "breaks guard", None, &family, &FixedTime(4_000)).unwrap();
        assert!(done, "flagged landed --no by tip must succeed: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("fleet land unread fix")), "must name unread fix: {lines:?}");
        assert!(lines.iter().any(|l| l == "hand: bob cures this finding"), "first finding must name reader as hand: {lines:?}");

        // Cross-family --no by landed merge commit prefix (12 hex chars) ALSO records a finding,
        // and tells the second reader in one line that bob already holds the hand.
        let (lines2, done2) = desk.no(&project, &oid('2').as_str()[..12], "carl", "merge breaks X", None, &family, &FixedTime(5_000)).unwrap();
        assert!(done2, "flagged landed --no by landed commit prefix must succeed: {lines2:?}");
        assert!(lines2.iter().any(|l| l == "hand: bob already has this finding"), "second reader must be told bob has it: {lines2:?}");

        let nos: Vec<words::No> = room
            .log
            .after(0, usize::MAX)
            .unwrap()
            .into_iter()
            .filter_map(|e| match &e.event {
                Event::Beat { did, .. } => words::no(did),
                _ => None,
            })
            .collect();
        assert_eq!(nos.len(), 2, "expected 2 recorded findings: {nos:?}");
        assert_eq!(nos[0].by, "bob");
        assert_eq!(nos[0].tip, oid('a'));
        assert_eq!(nos[0].hand.as_deref(), Some("bob"));
        assert_eq!(nos[1].by, "carl");
        assert_eq!(nos[1].tip, oid('2'));
        assert_eq!(nos[1].hand.as_deref(), Some("bob"));

        // 2. Ordinary unflagged landing on main: tip = 'b', merge commit = '3'.
        let c2 = sample_change("lane/plain", 'b', 6_000, None);
        let l2 = sample_landed("lane/plain", '3', 6_000, None);
        room.log.append(6_000, Event::Asked(c2)).unwrap();
        room.log.append(7_000, Event::Landed(l2)).unwrap();
        for target in [oid('b').as_str(), &oid('3').as_str()[..12]] {
            let (lines, done) = desk.no(&project, target, "bob", "late", None, &family, &FixedTime(8_000)).unwrap();
            assert!(!done, "unflagged landed --no ({target}) stays done=false: {lines:?}");
            let joined = lines.join(" ");
            assert!(joined.contains("a finding about it goes as a child commit"), "{joined}");
            assert!(joined.contains("fleet land unread fix"), "must also name unread fix: {joined}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desk_retract_marks_only_the_finders_own_finding() {
        let dir = temp_home("retract");
        let desk = Desk::new(&dir);
        let project = sample_project();
        let room = desk.room("p").unwrap();
        let family = |seat: &str| match seat {
            "ann" => Some("claude".into()),
            "bob" => Some("gemini".into()),
            "gem" => Some("gemini".into()),
            "carl" => Some("gpt".into()),
            _ => None,
        };

        // A flagged unread landing on main: tip 'a', merge commit '2'; bob posted a --no on the tip.
        let c1 = sample_change("lane/flagged", 'a', 1_000, None);
        let mut l1 = sample_landed("lane/flagged", '2', 1_000, None);
        l1.unread = true;
        l1.touched.dangers.insert(Danger::Guard);
        room.log.append(1_000, Event::Asked(c1)).unwrap();
        room.log.append(2_000, Event::Landed(l1)).unwrap();
        desk.no(&project, oid('a').as_str(), "bob", "breaks guard", None, &family, &FixedTime(3_000)).unwrap();

        // carl posted nothing: its retract is refused and writes nothing.
        let err = desk.retract(&project, oid('2').as_str(), "carl", "not mine", &family, &FixedTime(4_000)).unwrap_err();
        assert!(err.0.contains("posted no finding"), "{err:?}");

        // bob takes its finding back through the merge commit's prefix: one words::Retract names the
        // change's commits, and a second ask is told it already stands taken back.
        let (lines, done) = desk.retract(&project, &oid('2').as_str()[..12], "bob", "looked again: nothing there", &family, &FixedTime(5_000)).unwrap();
        assert!(done && lines.iter().any(|l| l.contains("took its finding")), "{lines:?}");
        let retracts: Vec<words::Retract> = room.log.after(0, usize::MAX).unwrap().into_iter().filter_map(|e| match &e.event {
            Event::Beat { did, .. } => words::retract(did),
            _ => None,
        }).collect();
        assert_eq!(retracts.len(), 1);
        assert_eq!(retracts[0].by, "bob");
        assert_eq!(retracts[0].tip, oid('2'));
        assert!(retracts[0].commits.contains(&oid('a')), "the change's other commits are named too: {:?}", retracts[0].commits);
        let (lines, done) = desk.retract(&project, oid('a').as_str(), "bob", "again", &family, &FixedTime(6_000)).unwrap();
        assert!(done && lines.iter().any(|l| l.contains("already took")), "{lines:?}");
        // A finding it posts after that stands again, and it can take that one back too.
        desk.no(&project, oid('a').as_str(), "bob", "it does break", None, &family, &FixedTime(6_100)).unwrap();
        let (lines, done) = desk.retract(&project, oid('a').as_str(), "bob", "wrong twice", &family, &FixedTime(6_200)).unwrap();
        assert!(done && lines.iter().any(|l| l.contains("took its finding on")), "{lines:?}");
        assert_eq!(desk.hand(&project, oid('a').as_str(), "carl", &FixedTime(6_300)).unwrap().1, true, "who took it back holds its cure no more");

        // A ReadAfter finding is the same: gem's finding on a second landing is gem's alone to take back.
        let c2 = sample_change("lane/readafter", 'b', 7_000, None);
        let l2 = sample_landed("lane/readafter", '3', 7_000, None);
        room.log.append(7_000, Event::Asked(c2)).unwrap();
        room.log.append(8_000, Event::Landed(l2)).unwrap();
        room.log.append(9_000, Event::ReadAfter { change: oid('3'), commits: vec![oid('b')], by: "gem".into(), family: "gemini".into(), fix: None, why: "suspect".into() }).unwrap();
        let err = desk.retract(&project, oid('b').as_str(), "carl", "not the finder", &family, &FixedTime(10_000)).unwrap_err();
        assert!(err.0.contains("posted no finding"), "{err:?}");
        let (lines, done) = desk.retract(&project, oid('b').as_str(), "gem", "false alarm", &family, &FixedTime(11_000)).unwrap();
        assert!(done, "{lines:?}");
        let retracts: Vec<words::Retract> = room.log.after(0, usize::MAX).unwrap().into_iter().filter_map(|e| match &e.event {
            Event::Beat { did, .. } => words::retract(did),
            _ => None,
        }).collect();
        assert_eq!(retracts.len(), 3);
        assert_eq!(retracts[2].tip, oid('b'));
        assert!(retracts[2].commits.contains(&oid('3')), "the landed commit is named too: {:?}", retracts[2].commits);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: a finding posted through `fleet land read` must name one cure hand
    /// (reader by default, unless the author claimed it first), a second seat starting on it must
    /// be told in one line who has it, and a blocking refusal must tell the author who has the hand.
    #[test]
    fn finding_has_one_hand_author_first_reader_first_second_seat_told_and_release() {
        let dir = temp_home("finding-hand");
        let (desk, project) = (Desk::new(&dir), sample_project());
        let room = desk.room("p").unwrap();
        let family = |s: &str| match s { "ann" => Some("claude".into()), "bob" => Some("gemini".into()), "carl" => Some("gpt".into()), _ => None };

        // 1. Reader-first: bob posts --no -> bob holds hand; carl/ann refused in 1 line; blocking refusal names bob; pre-land clean read releases.
        let c1 = sample_change("lane/r1", 'a', 1_000, None);
        room.log.append(1_000, Event::Asked(c1.clone())).unwrap();
        let (l, ok) = desk.no(&project, oid('a').as_str(), "bob", "breaks", None, &family, &FixedTime(1_100)).unwrap();
        assert!(ok && l.iter().any(|x| x == "hand: bob cures this finding"), "{l:?}");
        for who in ["carl", "ann"] {
            let (l, ok) = desk.hand(&project, oid('a').as_str(), who, &FixedTime(1_200)).unwrap();
            assert!(!ok && l.len() == 1 && l[0].contains("bob already has"), "{who}: {l:?}");
        }
        let r1 = words::No { tip: oid('a'), by: "bob".into(), family: "gemini".into(), why: "breaks".into(), hand: Some("bob".into()) }.refusal();
        room.log.append(1_300, Event::Refused { change: c1.id.clone(), author: "ann".into(), why: Refusal::NotAllowed(r1), legs: vec![] }).unwrap();
        assert!(desk.beside(&c1, false).unwrap().iter().any(|x| x == "hand: bob already has this finding"));
        room.log.append(1_400, Event::Read { tip: oid('a'), by: "bob".into(), family: "gemini".into() , said: None, why: None }).unwrap();
        assert!(desk.hand(&project, oid('a').as_str(), "carl", &FixedTime(1_500)).unwrap().1);

        // 2. Author-first: ann claims --hand before bob posts --no -> ann keeps hand; blocking refusal names ann.
        let c2 = sample_change("lane/a1", 'b', 2_000, None);
        room.log.append(2_000, Event::Asked(c2.clone())).unwrap();
        assert!(desk.hand(&project, oid('b').as_str(), "ann", &FixedTime(2_100)).unwrap().1);
        let (l, ok) = desk.no(&project, oid('b').as_str(), "bob", "misses", None, &family, &FixedTime(2_200)).unwrap();
        assert!(ok && l.iter().any(|x| x == "hand: ann already has this finding"), "{l:?}");
        let r2 = words::No { tip: oid('b'), by: "bob".into(), family: "gemini".into(), why: "misses".into(), hand: Some("ann".into()) }.refusal();
        room.log.append(2_300, Event::Refused { change: c2.id.clone(), author: "ann".into(), why: Refusal::NotAllowed(r2), legs: vec![] }).unwrap();
        assert!(desk.beside(&c2, false).unwrap().iter().any(|x| x == "hand: ann cures this finding"));

        // 3. Post-land tip + merge commit share one hand; ReadAfter fix releases; weekly doubles count collisions.
        let (c3, l3) = (sample_change("lane/p1", 'c', 3_000, None), sample_landed("lane/p1", '4', 3_000, None));
        room.log.append(3_000, Event::Asked(c3)).unwrap();
        room.log.append(3_100, Event::Landed(l3)).unwrap();
        assert!(desk.hand(&project, oid('c').as_str(), "bob", &FixedTime(3_200)).unwrap().1);
        let (l, ok) = desk.hand(&project, &oid('4').as_str()[..12], "carl", &FixedTime(3_300)).unwrap();
        assert!(!ok && l.len() == 1 && l[0].contains("bob already has"), "{l:?}");
        room.log.append(3_400, Event::ReadAfter { change: oid('4'), commits: vec![oid('c')], by: "bob".into(), family: "gemini".into(), fix: Some(oid('9')), why: "cured".into() }).unwrap();
        assert!(desk.hand(&project, &oid('4').as_str()[..12], "carl", &FixedTime(3_500)).unwrap().1);

        let (mut l4, mut l5) = (sample_landed("lane/ca", '5', 4_000, None), sample_landed("lane/cb", '6', 5_000, None));
        (l4.author, l5.author) = ("bob".into(), "carl".into());
        l4.touched.paths = ["src/a.rs".into()].into();
        l5.touched.paths = ["src/a.rs".into()].into();
        room.log.append(4_000, Event::Landed(l4)).unwrap();
        room.log.append(4_500, Event::Landed(l5)).unwrap();
        assert!(desk.no(&project, oid('b').as_str(), "carl", "dup", None, &family, &FixedTime(4_600)).unwrap().1);
        let d = words::finding_doubles_in_week(&room.log.after(0, usize::MAX).unwrap(), 5_000);
        assert_eq!((d.findings, d.double_findings, d.double_cures), (4, 1, 1), "{d:?}");

        // 4. The hand may be given on: the holder passing --hand SEAT hands it to that seat and the log follows, the very
        //    holder handing it back takes it, and a seat that does not hold it hands it to nobody.
        let c4 = sample_change("lane/hand", 'e', 5_000, None);
        room.log.append(5_000, Event::Asked(c4.clone())).unwrap();
        assert!(desk.hand(&project, oid('e').as_str(), "bob", &FixedTime(5_100)).unwrap().1);
        let (l, ok) = desk.no(&project, oid('e').as_str(), "bob", "gives on", Some("carl"), &family, &FixedTime(5_200)).unwrap();
        assert!(ok && l.iter().any(|x| x == "hand: carl cures this finding"), "the holder gives it on: {l:?}");
        assert!(desk.hand(&project, oid('e').as_str(), "carl", &FixedTime(5_300)).unwrap().1, "carl holds what bob gave on");
        let r4 = words::No { tip: oid('e'), by: "bob".into(), family: "gemini".into(), why: "gives on".into(), hand: Some("carl".into()) }.refusal();
        room.log.append(5_350, Event::Refused { change: c4.id.clone(), author: "ann".into(), why: Refusal::NotAllowed(r4), legs: vec![] }).unwrap();
        let l = desk.beside(&c4, false).unwrap();
        assert!(l.iter().any(|x| x == "hand: carl already has this finding"), "the author is told who has it now: {l:?}");
        let (l, ok) = desk.no(&project, oid('e').as_str(), "carl", "takes it back", Some("bob"), &family, &FixedTime(5_400)).unwrap();
        assert!(ok && l.iter().any(|x| x == "hand: bob cures this finding"), "the holder takes it back: {l:?}");
        assert!(!desk.hand(&project, oid('e').as_str(), "carl", &FixedTime(5_500)).unwrap().1, "bob holds it again");
        let (l, _) = desk.no(&project, oid('e').as_str(), "carl", "not the holder", Some("ann"), &family, &FixedTime(5_600)).unwrap();
        assert!(l.iter().any(|x| x == "hand: bob already has this finding"), "a seat that is not the holder gives it on to nobody: {l:?}");
        assert!(desk.hand(&project, oid('e').as_str(), "bob", &FixedTime(5_700)).unwrap().1, "bob still holds");
        assert!(!desk.hand(&project, oid('e').as_str(), "ann", &FixedTime(5_800)).unwrap().1, "ann never held it");

        // 5. The no was said of an older commit, and the refusal goes on behind its words: the author still hears whose it is.
        let c5 = sample_change("lane/hand", 'f', 6_000, None);
        room.log.append(6_000, Event::Asked(c5.clone())).unwrap();
        let r5 = words::No { tip: oid('e'), by: "bob".into(), family: "gemini".into(), why: "gives on".into(), hand: None }.refusal_of(&c5.tip);
        let why = Refusal::NotAllowed(format!("{r5} (the reason names web/gone.rs, which this tip does not hold)"));
        room.log.append(6_100, Event::Refused { change: c5.id.clone(), author: "ann".into(), why, legs: vec![] }).unwrap();
        let l = desk.beside(&c5, false).unwrap();
        assert!(l.iter().any(|x| x == "hand: carl already has this finding"), "{l:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }


    /// danger: revert: "given up" is answered while the same lane is checked, and a moment later it is on main all the same.
    #[test]
    fn a_lane_that_is_being_checked_is_not_given_up() {
        let dir = std::env::temp_dir().join(format!("desk-giveup-inside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (desk, project) = (Desk::new(&dir), sample_project());
        let room = desk.room(&project.name).unwrap();
        let change = sample_change("lane/drop", 'a', 1, None);
        room.log.append(1, Event::Asked(change.clone())).unwrap();
        room.log.append(2, Event::Refused { change: change.id.clone(), author: "ann".into(), why: Refusal::ReadFirst(Default::default()), legs: vec![] }).unwrap();
        let giveup = || desk.giveup(&project, "drop", "ann", false, "not wanted", &FixedTime(3));
        held(&room.book).inside.insert("lane/drop".into());
        assert!(giveup().is_err_and(|e| e.0.contains("may land")));
        held(&room.book).inside.clear();
        // Its short name fits another one that waits for the sign-in.
        let other = sample_change("wip/drop", 'b', 1, None);
        let blind = format!("{}: wip/drop: {}", crate::watch::NOT_IN, words::say_blind("the sign-in is lost"));
        room.log.append(2, Event::Asked(other)).unwrap();
        room.log.append(2, Event::Beat { tally: None, part: "enter".into(), round: 0, did: blind, ended: None }).unwrap();
        assert!(giveup().is_err_and(|e| e.0.contains("lane/drop") && e.0.contains("wip/drop")));
        let giveup = || desk.giveup(&project, "lane/drop", "ann", false, "not wanted", &FixedTime(3));
        assert!(giveup().is_ok_and(|said| said.starts_with("given up: lane/drop")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn giveup_and_hand_accept_renamed_author_and_refuse_other_seat() {
        let dir = temp_home("giveup-renamed-author");
        let state = dir.join("_global/.state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("actors.json"),
            r#"{"by_name":{"old-ann":"a1","old-bob":"a2"},"actors":{"a1":{"canonical_name":"new-ann"},"a2":{"canonical_name":"new-bob"}}}"#,
        )
        .unwrap();
        let seats = dir.join("_global/fleetd-front/seats");
        std::fs::create_dir_all(&seats).unwrap();
        std::fs::write(seats.join("old-bob.json"), r#"{"seat":"old-bob"}"#).unwrap();

        let (desk, project) = (Desk::new(&dir), sample_project());
        let room = desk.room(&project.name).unwrap();

        let mut c1 = sample_change("lane/drop", 'a', 1, None);
        c1.author = "old-ann".into();
        room.log.append(1, Event::Asked(c1.clone())).unwrap();
        room.log
            .append(2, Event::Refused { change: c1.id.clone(), author: "old-ann".into(), why: Refusal::ReadFirst(Default::default()), legs: vec![] })
            .unwrap();

        // Sibling hand check: old-ann holds the hand; new-ann is the same seat, cy is not.
        let (_, ok) = desk.hand(&project, c1.tip.as_str(), "old-ann", &FixedTime(2)).unwrap();
        assert!(ok);
        let (lines, ok) = desk.hand(&project, c1.tip.as_str(), "cy", &FixedTime(2)).unwrap();
        assert!(!ok && lines.iter().any(|l| l.contains("old-ann already has")), "{lines:?}");
        let (lines, ok) = desk.hand(&project, c1.tip.as_str(), "new-ann", &FixedTime(2)).unwrap();
        assert!(ok, "renamed holder should keep its own hand: {lines:?}");

        // Another seat is refused for giveup; renamed author succeeds.
        let err = desk.giveup(&project, "lane/drop", "cy", false, "not mine", &FixedTime(3)).unwrap_err().0;
        assert!(err.contains("old-ann's"), "expected author refusal: {err}");
        let ok = desk.giveup(&project, "lane/drop", "new-ann", false, "superseded", &FixedTime(4)).unwrap();
        assert!(ok.starts_with("given up: lane/drop"), "{ok}");

        // Fail-closed: a live seat record still holding old-bob blocks new-bob from acting as old-bob.
        let mut c2 = sample_change("lane/bob", 'b', 1, None);
        c2.author = "old-bob".into();
        room.log.append(5, Event::Asked(c2.clone())).unwrap();
        room.log
            .append(6, Event::Refused { change: c2.id.clone(), author: "old-bob".into(), why: Refusal::ReadFirst(Default::default()), legs: vec![] })
            .unwrap();
        let err = desk.giveup(&project, "lane/bob", "new-bob", false, "not live owner", &FixedTime(7)).unwrap_err().0;
        assert!(err.contains("old-bob's"), "live seat record must fail closed: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_merge_read_after_restart_names_the_second_parent() {
        let dir = temp_home("merge-read-after-restart");
        let desk = Desk::new(&dir);
        let project = sample_project();
        let room = desk.room("p").unwrap();

        // Create a real git repo with a merge commit (two parents).
        let store = room.store.clone();
        std::fs::create_dir_all(&store).unwrap();
        let s = |args: &[&str]| -> Result<(), Fault> { git(&store, &args.iter().map(|s| s.as_ref()).collect::<Vec<_>>()) };
        s(&["init", "-q"]).unwrap();
        s(&["config", "user.email", "test@example.com"]).unwrap();
        s(&["config", "user.name", "Test"]).unwrap();
        std::fs::write(store.join("file.txt"), "initial\n").unwrap();
        s(&["add", "."]).unwrap();
        s(&["commit", "-q", "-m", "initial"]).unwrap();

        // Branch and commit.
        s(&["checkout", "-q", "-b", "lane/a"]).unwrap();
        std::fs::write(store.join("file.txt"), "lane\n").unwrap();
        s(&["add", "."]).unwrap();
        s(&["commit", "-q", "-m", "lane"]).unwrap();
        let lane_tip = Oid::try_from(String::from_utf8_lossy(
            &std::process::Command::new("git").args(["-C", store.to_str().unwrap(), "rev-parse", "HEAD"]).output().unwrap().stdout
        ).trim().to_owned()).unwrap();

        // Merge back to main (default branch).
        s(&["checkout", "-q", "master"]).unwrap();
        s(&["merge", "--no-ff", "-q", "-m", "merge", "lane/a"]).unwrap();
        let merge_commit = Oid::try_from(String::from_utf8_lossy(
            &std::process::Command::new("git").args(["-C", store.to_str().unwrap(), "rev-parse", "HEAD"]).output().unwrap().stdout
        ).trim().to_owned()).unwrap();

        // Log: the merge landed, but no Asked row names the lane tip (as after a restart or rotated log).
        let merge_landed = Landed {
            change: ChangeId("lane/a".into()),
            author: "ann".into(),
            place: Place { commit: merge_commit.clone(), tree: oid('d'), parent: oid('1') },
            touched: Touched::default(),
            chosen: Vec::new(),
            none_owed: None,
            asked_at_ms: 2_000,
            waited: Vec::new(),
            undoes: None,
            unread: false,
            lines: None,
            reader_ms: 0,
            looked_at: None,
        };
        room.log.append(2_000, Event::Landed(merge_landed)).unwrap();

        // Read the merge commit: the answer should name the second parent (lane tip), not say "not in the log".
        let family = |seat: &str| Some(if seat == "bob" { "gemini" } else { "claude" }.to_owned());
        let why = desk.read(&project, merge_commit.as_str(), "bob", &family, &FixedTime(4_000), (None, None)).unwrap_err().0;

        // The answer should name the lane tip (second parent) and give a typeable command.
        assert!(why.contains("this is the merge"), "expected merge refusal: {why}");
        assert!(why.contains(&format!("lane tip is {}", lane_tip.as_str())), "expected lane tip {lane_tip} in answer: {why}");
        assert!(why.contains(&format!("fleet land read {} WORDS", lane_tip.as_str())), "expected typeable command: {why}");
        // Nothing is stamped on the merge.
        assert!(!room.log.after(0, usize::MAX).unwrap().iter().any(|e| matches!(&e.event, Event::Read { tip,.. } if tip == &merge_commit)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
