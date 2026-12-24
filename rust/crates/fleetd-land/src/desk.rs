//! Where authors hand in. One process holds one Desk, and the Desk holds one log and one object store per project, so two
//! callers never append to one file.
//!
//! A caller may die at any moment: its change is copied into the project's store and written to the log as asked before
//! anything else happens, and what became of it stands in the log. Asked again with the same tip, it gets that same answer.

use crate::kinds::{Because, Change, ChangeId, Entered, Fault, Landed, Oid, Project, ReadFirst, Refusal, Through};
use crate::log::{Entry, Event, Log, Rows};
use crate::seams::{Enter, Time};
use crate::words;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Under the fleet home: NAME.jsonl is the log of project NAME, NAME/ its object store.
pub const DIR: &str = "_global/land";

/// Copying a whole repository in, the first time.
const FETCH_WALL: Duration = Duration::from_secs(600);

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
}

/// A project's log, its store and the part that enters.
pub type Held = (Arc<Rows>, PathBuf, Arc<dyn Enter>);

pub struct Desk {
    dir: PathBuf,
    rooms: Mutex<BTreeMap<String, Arc<Room>>>,
}

struct Room {
    log: Arc<Rows>,
    store: PathBuf,
    enter: Mutex<Option<(Project, Arc<dyn Enter>)>>,
    book: Mutex<Book>,
    left: Condvar,
    /// Whether this process has made the store ready. Once is enough, and two at once fight for the lock of its config.
    ready: Mutex<bool>,
}

impl Room {
    fn stand_ready(&self, url: &str) -> Result<(), Fault> {
        let mut ready = held(&self.ready);
        if !*ready {
            unlock(&self.store);
            stand_ready(&self.store, url)?;
            *ready = true;
        }
        Ok(())
    }
}

/// The last change of every branch, what became of every landed one, and the branches somebody works on now.
#[derive(Default)]
struct Book {
    read_to: u64,
    last: BTreeMap<String, (Change, State)>,
    landed: BTreeMap<ChangeId, (Landed, Option<Oid>)>,
    /// By commit: the families that read it. One that was read before it came in may have its author's among them.
    reads: BTreeMap<Oid, BTreeSet<String>>,
    /// By commit: who read the same change as an older commit, in the door's own words.
    read_as: BTreeMap<Oid, String>,
    inside: BTreeSet<String>,
    /// Earliest `Event::Asked` timestamp by `(branch, tip)`, matching [`took_ms`].
    first_asked_ms: HashMap<(String, Oid), u64>,
    /// Latest non-undo `Event::Landed` timestamp by `ChangeId`, matching [`took_ms`].
    landed_at_ms: HashMap<ChangeId, u64>,
    /// Earliest `Event::Landed` timestamp (including undo landings) by landed commit `Oid`.
    landed_commit_at_ms: HashMap<Oid, u64>,
    /// Incremental state for [`read_since`]: `(change, refused_read_first, first_other_family_read_ms)`.
    refused_read_first: BTreeMap<ChangeId, (Change, bool, u64)>,
}

#[derive(Clone)]
enum State {
    Open,
    Landed(Landed),
    Refused(Refusal),
    Out(Because),
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stands behind the name, or the reason, that an order by hand brings into the log.
pub const BY_HAND: &str = " (by hand, the name is not proved)";

/// The seat of a name in the log.
pub fn seat_of(name: &str) -> &str {
    name.strip_suffix(BY_HAND).unwrap_or(name)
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
        Self { dir: fleet_home.to_owned(), rooms: Mutex::default() }
    }

    fn room(&self, project: &str) -> Result<Arc<Room>, Fault> {
        let mut rooms = held(&self.rooms);
        if let Some(room) = rooms.get(project) {
            return Ok(Arc::clone(room));
        }
        let path = log_of(&self.dir, project);
        std::fs::create_dir_all(self.dir.join(DIR)).map_err(|e| Fault(format!("{}: {e}", path.display())))?;
        let log = Arc::new(Rows::open(&path)?);
        let room = Arc::new(Room { log, store: store_of(&self.dir, project), enter: Mutex::default(), book: Mutex::default(), left: Condvar::new(), ready: Mutex::default() });
        rooms.insert(project.to_owned(), Arc::clone(&room));
        Ok(room)
    }

    /// Was this very commit handed in before? Its branch then has an answer in the log.
    fn knows(&self, project: &Project, tip: &Oid) -> Result<bool, Fault> {
        let room = self.room(&project.name)?;
        let mut book = held(&room.book);
        book.read(&room.log)?;
        Ok(book.last.values().any(|(c, _)| c.tip == *tip))
    }

    /// The project's log, its store and the part that enters, for a process that runs the other parts over them too.
    pub fn hold(&self, project: &Project, parts: &Parts) -> Result<Held, Fault> {
        let room = self.room(&project.name)?;
        room.stand_ready(&project.url)?;
        let enter = room.part(project, parts)?;
        Ok((Arc::clone(&room.log), room.store.clone(), enter))
    }

    /// Hands one change to the part that enters it, and answers what became of it.
    pub fn enter(&self, project: &Project, asked: Asked, parts: &Parts, time: &dyn Time) -> Result<(Change, Entered), Fault> {
        self.hand_in(project, asked, parts, time, false)?.ok_or_else(|| Fault("a newer commit of this branch is handed in".into()))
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

    /// The line for an author whose change is in by the read of an older commit.
    pub fn read_as(&self, change: &Change) -> Result<Option<String>, Fault> {
        let room = self.room(&change.project)?;
        let mut book = held(&room.book);
        book.read(&room.log)?;
        Ok(book.read_as.get(&change.tip).cloned())
    }

    /// The change of this commit, if it was refused only for want of a reader and has been read since.
    pub fn read_since(&self, project: &str, tip: &str) -> Result<Option<Change>, Fault> {
        let room = self.room(project)?;
        let mut book = held(&room.book);
        book.read(&room.log)?;
        Ok(book
            .refused_read_first
            .values()
            .filter(|(c, refused, read)| *refused && *read > 0 && c.through.is_none())
            .map(|(c, _, _)| c)
            .find(|c| c.tip.as_str().starts_with(tip))
            .cloned())
    }

    /// The same for a commit that nobody asks for now. None: its author has handed in another one of this branch since, and it
    /// goes in no more.
    pub fn enter_again(&self, project: &Project, asked: Asked, parts: &Parts, time: &dyn Time) -> Result<Option<(Change, Entered)>, Fault> {
        self.hand_in(project, asked, parts, time, true)
    }

    fn hand_in(&self, project: &Project, asked: Asked, parts: &Parts, time: &dyn Time, by_itself: bool) -> Result<Option<(Change, Entered)>, Fault> {
        // One that was handed in and is on main already gets its answer again, or hears that it was taken out.
        let room = self.room(&project.name)?;
        if asked.tip == asked.base && !self.knows(project, &asked.tip)? {
            room.stand_ready(&project.url)?;
            if room.part(project, parts)?.brought(&asked.tip)?.is_none() {
                return Err(Fault(format!("{} holds nothing that {} has not. Next: commit the change", asked.branch, project.trunk)));
            }
        }
        let mut came = room.come_in(&asked, false, by_itself)?;
        room.stand_ready(&project.url)?;
        if matches!(came, Came::Answered(_, Entered::Landed(_))) {
            // It landed, and an older part of it can have gone out since. One that went only with another change comes in again.
            let lacks = room.part(project, parts)?.lacks(&asked.branch, &asked.tip)?;
            if let Some(why) = lacks.iter().find_map(|l| words::say_lack(l, &asked.tip, &asked.branch)) {
                return Err(Fault(why));
            }
            if !lacks.is_empty() {
                came = room.come_in(&asked, true, by_itself)?;
            }
        }
        let (inside, id) = match came {
            Came::In(inside, id) => (inside, id),
            Came::Answered(change, answer) => return Ok(Some((*change, answer))),
            Came::Replaced => return Ok(None),
        };
        keep(&room.store, &asked)?;
        let enter = room.part(project, parts)?;
        let Asked { tip, base, author, author_family, .. } = asked.clone();
        let mut change = Change { id, project: project.name.clone(), author, author_family, tip, base, asked_at_ms: 0, read: None, through: None };
        loop {
            let mut book = held(&room.book);
            book.read(&room.log)?;
            // The push of a process that died can end only now. That is its landing, and it gets no second row.
            if let Some((c, State::Landed(l))) = book.last.get(&asked.branch).filter(|(c, _)| c.id == change.id && c.tip == change.tip) {
                return Ok(Some((c.clone(), Entered::Landed(Box::new(l.clone())))));
            }
            change.read = book.reads.get(&change.tip).and_then(|all| all.iter().find(|f| !f.eq_ignore_ascii_case(&change.author_family))).map(|family| ReadFirst { family: family.clone(), tip: change.tip.clone() });
            change.asked_at_ms = time.now_ms();
            // Another branch can write that landing down after this look. Then it looks again, and for no other row.
            let its = |e: &Event| matches!(e, Event::Landed(l) if l.change == change.id);
            if room.log.append_unless(its, book.read_to, change.asked_at_ms, Event::Asked(change.clone()))? {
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
                Entered::Refused(why) => Event::Refused { change: change.id.clone(), author: change.author.clone(), why },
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
    ///
    /// The second says that the commit is on main already, so that nobody need enter it.
    pub fn read(&self, project: &Project, tip: &str, by: &str, family_of: &dyn Fn(&str) -> Option<String>, time: &dyn Time) -> Result<(Vec<String>, bool), Fault> {
        let room = self.room(&project.name)?;
        let (tip, said) = Self::reads(&room, project, tip, by, family_of, time)?;
        let part = held(&room.enter).as_ref().map(|(_, part)| Arc::clone(part));
        // fail-open-allow: a commit that is not here yet is on no main; the read counts, and this only adds a word to it
        let Some(l) = part.and_then(|p| p.brought(&tip).ok().flatten()) else { return Ok((vec![said], false)) };
        let at_ms = {
            let mut book = held(&room.book);
            book.read(&room.log)?;
            book.landed_commit_at_ms.get(&l.place.commit).copied().unwrap_or(l.asked_at_ms)
        };
        Ok((vec![said, format!("it is on {} since {} min as {} ({}): nothing to enter", project.trunk, time.now_ms().saturating_sub(at_ms) / 60_000, l.place.commit, l.change.0)], true))
    }

    fn reads(room: &Room, project: &Project, tip: &str, by: &str, family_of: &dyn Fn(&str) -> Option<String>, time: &dyn Time) -> Result<(Oid, String), Fault> {
        let mut book = held(&room.book);
        book.read(&room.log)?;
        let sha = tip.len() >= 7 && tip.bytes().all(|b| b.is_ascii_hexdigit());
        let mut found = book.last.values().map(|(c, _)| c).filter(|c| sha && c.tip.as_str().starts_with(tip));
        let family = |seat: &str| family_of(seat).ok_or_else(|| Fault(format!("no record names the model family of {seat}, so nothing says that two families saw this. Next: fleet seat set {seat} --family NAME")));
        let (Some(change), None) = (found.next(), found.next()) else {
            if let Some(tip) = Oid::try_from(tip.to_owned()).ok().filter(|_| sha) {
                let own = family(by)?;
                let said = format!("{by} ({own}) has read {tip}, which is not handed in yet: the door finds this when it comes from another family");
                room.log.append(time.now_ms(), Event::Read { tip: tip.clone(), by: by.to_owned(), family: own })?;
                return Ok((tip, said));
            }
            return Err(Fault(format!("{tip} is not the newest commit of one change handed in to {}. Next: name the whole commit, all 40 signs", project.name)));
        };
        let (theirs, own) = (family(&change.author)?, family(by)?);
        if by.eq_ignore_ascii_case(&change.author) || own.eq_ignore_ascii_case(&theirs) {
            return Err(Fault(format!("{} is {}'s ({theirs}) and {by} is {own}. Next: a seat of another family reads it", change.id.0, change.author)));
        }
        room.log.append(time.now_ms(), Event::Read { tip: change.tip.clone(), by: by.to_owned(), family: own })?;
        Ok((change.tip.clone(), format!("{by} has read {} ({}) of {}", change.id.0, change.tip, change.author)))
    }

    /// Takes one landed change out of main on a word. `name` is its id, or the start of its commit on main. The last of the
    /// answer are the changes that went with it.
    pub fn undo(&self, project: &Project, name: &str, because: &Because, parts: &Parts, time: &dyn Time) -> Result<(ChangeId, Entered, Vec<ChangeId>), Fault> {
        let room = self.room(&project.name)?;
        match only_through(&room.log.after(0, usize::MAX)?, name) {
            Some((by, None)) => return Err(Fault(words::say_through(name, &by))),
            Some((by, Some(out))) => return Err(Fault(words::say_gone(name, &by, &out))),
            None => {}
        }
        let (inside, id) = room.go_out(name, time)?;
        let undone = room.part(project, parts)?.undo(&id, because)?;
        let Entered::Landed(by) = &undone else { return Ok((id, undone, Vec::new())) };
        let mut book = held(&room.book);
        let from = book.read_to;
        book.read(&room.log)?;
        let rows = room.log.after(from, usize::MAX)?;
        if !rows.iter().any(|e| matches!(&e.event, Event::Landed(l) if l.place.commit == by.place.commit)) {
            room.log.append(time.now_ms(), Event::Landed(Landed { undoes: Some(id.clone()), ..(**by).clone() }))?;
        }
        if !rows.iter().any(|e| matches!(&e.event, Event::TakenOut { change, .. } if *change == id)) {
            room.log.append(time.now_ms(), Event::TakenOut { change: id.clone(), commit: by.place.commit.clone(), because: because.clone() })?;
        }
        drop((book, inside));
        let with = went_with(&rows, &id, &by.place.commit);
        Ok((id, undone, with))
    }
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
    /// `by_itself`: nobody asks for it now, so a newer commit of its branch ends it.
    fn come_in(&self, asked: &Asked, again: bool, by_itself: bool) -> Result<Came<'_>, Fault> {
        let mut book = held(&self.book);
        let mut waited = false;
        while book.inside.contains(&asked.branch) {
            waited = true;
            book = self.left.wait(book).unwrap_or_else(PoisonError::into_inner);
        }
        book.read(&self.log)?;
        let id = match book.last.get(&asked.branch) {
            None => ChangeId(asked.branch.clone()),
            Some((change, _)) if by_itself && change.tip != asked.tip => return Ok(Came::Replaced),
            Some((change, State::Landed(landed))) if change.tip == asked.tip && !again => return Ok(Came::Answered(Box::new(change.clone()), Entered::Landed(Box::new(landed.clone())))),
            Some((change, State::Refused(why))) if change.tip == asked.tip && waited && !again => return Ok(Came::Answered(Box::new(change.clone()), Entered::Refused(why.clone()))),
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
                return Err(Fault(format!("{} ({}) is out of main already, by {commit}", id.0, landed.place.commit)));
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
    Err(Fault(format!("{name} is on main by {} landings, newest first: {}. Nothing goes out. Next, for the newest: fleet land undo {} WHY; for another one: its commit in that place", all.len(), all.join("; "), &newest.place.commit.as_str()[..12])))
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
    fn read(&mut self, log: &Rows) -> Result<(), Fault> {
        for row in log.after(self.read_to, usize::MAX)? {
            let (seq, at_ms) = (row.seq, row.at_ms);
            self.read_to = seq;
            let (id, state) = match &row.event {
                Event::Asked(change) => {
                    self.first_asked_ms.entry((branch_of(&change.id).to_owned(), change.tip.clone())).or_insert(at_ms);
                    if change.through.is_none() {
                        self.refused_read_first.insert(change.id.clone(), (change.clone(), false, 0));
                    } else {
                        self.refused_read_first.remove(&change.id);
                    }
                    let by = change.through.as_ref().and_then(|t| self.landed.get(&t.change));
                    let state = by.map_or(State::Open, |(l, _)| State::Landed(l.clone()));
                    self.last.insert(branch_of(&change.id).to_owned(), (change.clone(), state));
                    continue;
                }
                Event::Landed(l) => {
                    self.landed_commit_at_ms.entry(l.place.commit.clone()).or_insert(at_ms);
                    self.refused_read_first.remove(&l.change);
                    if l.undoes.is_none() {
                        self.landed_at_ms.insert(l.change.clone(), at_ms);
                        self.landed.insert(l.change.clone(), (l.clone(), None));
                        (l.change.clone(), State::Landed(l.clone()))
                    } else {
                        continue;
                    }
                }
                Event::Read { tip, family, .. } => {
                    for r in self.refused_read_first.values_mut().filter(|r| r.0.tip == *tip && r.2 == 0 && !family.eq_ignore_ascii_case(&r.0.author_family)) {
                        r.2 = at_ms;
                    }
                    self.reads.entry(tip.clone()).or_default().insert(family.clone());
                    continue;
                }
                Event::Refused { change, why, .. } => {
                    if matches!(why, Refusal::ReadFirst(_)) {
                        if let Some(r) = self.refused_read_first.get_mut(change) {
                            r.1 = true;
                        }
                    } else {
                        self.refused_read_first.remove(change);
                    }
                    (change.clone(), State::Refused(why.clone()))
                }
                Event::TakenOut { change, commit, because } => {
                    if let Some(landed) = self.landed.get_mut(change) {
                        landed.1 = Some(commit.clone());
                    }
                    (change.clone(), State::Out(because.clone()))
                }
                Event::Beat { did, .. } => {
                    if let Some((tip, words)) = words::read_as(did) {
                        self.read_as.insert(tip, words.to_owned());
                    }
                    continue;
                }
                _ => continue,
            };
            if let Some(last) = self.last.get_mut(branch_of(&id)).filter(|(c, _)| c.id == id) {
                last.1 = state;
            }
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

/// Every change that was refused only because nobody of another family had read it, and has been read since: when, and the
/// change. A newer commit of its branch, or any other answer, ends that.
pub fn read_since(log: &[Entry]) -> Vec<(u64, Change)> {
    let mut refused: BTreeMap<ChangeId, (Change, bool, u64)> = BTreeMap::new();
    for e in log {
        match &e.event {
            Event::Asked(c) => drop(refused.insert(c.id.clone(), (c.clone(), false, 0))),
            Event::Refused { change, why: Refusal::ReadFirst(_), .. } => {
                if let Some(r) = refused.get_mut(change) {
                    r.1 = true;
                }
            }
            Event::Refused { change, .. } => drop(refused.remove(change)),
            Event::Landed(l) => drop(refused.remove(&l.change)),
            Event::Read { tip, family, .. } => {
                for r in refused.values_mut().filter(|r| r.0.tip == *tip && r.2 == 0 && !family.eq_ignore_ascii_case(&r.0.author_family)) {
                    r.2 = e.at_ms;
                }
            }
            _ => {}
        }
    }
    refused.into_values().filter(|(c, refused, read)| *refused && *read > 0 && c.through.is_none()).map(|(c, _, read)| (read, c)).collect()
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
    for (key, value) in [("core.fsync", "all"), ("core.fsyncMethod", "batch"), ("remote.origin.url", url)] {
        git(store, &["config".as_ref(), key.as_ref(), value.as_ref()])?;
    }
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
        }
    }

    fn sample_project() -> Project {
        Project {
            name: "p".into(),
            url: "/tmp/p".into(),
            trunk: "main".into(),
            secrets: Vec::new(),
            secrets_files: Vec::new(),
            types: Vec::new(),
            lints: Vec::new(),
            test: Vec::new(),
            proof: String::new(),
            tests: Vec::new(),
            parts: Vec::new(),
            dangers: BTreeMap::new(),
            guard: None,
            joins: BTreeMap::new(),
            publish_after: Default::default(),
            joined: Default::default(),
            readers: Default::default(),
            job: Vec::new(),
            jobs: Default::default(),
            door_core_ms: 0,
            chosen_core_ms: 0,
        }
    }

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-land-desk-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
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
            _ => None,
        };
        let (lines, on_main) = desk.read(&project, oid('a').as_str(), "bob", &family, &FixedTime(360_000)).unwrap();
        assert!(on_main);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("since 5 min"), "expected 5 min from first landed at 60_000, got: {}", lines[1]);
        // Desk::read appends Event::Read at last_seq + 1 and then refreshes room.book for at_ms.
        assert_eq!(held(&room.book).read_to, last_seq + 1, "Desk::read must refresh room.book incrementally instead of scanning log from 0");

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
        room.log.append(1_010, Event::Refused { change: c1.id.clone(), author: "ann".into(), why: read_first() }).unwrap();
        room.log.append(1_020, Event::Read { tip: c1.tip.clone(), by: "ann2".into(), family: "CLAUDE".into() }).unwrap();
        assert_eq!(desk.read_since("p", oid('a').as_str()).unwrap(), None);
        assert_matches(&oid('a').as_str()[..8]);

        room.log.append(1_030, Event::Read { tip: c1.tip.clone(), by: "bob".into(), family: "gemini".into() }).unwrap();
        assert_eq!(desk.read_since("p", &oid('a').as_str()[..8]).unwrap(), Some(c1.clone()));
        assert_matches(&oid('a').as_str()[..8]);

        room.log.append(1_040, Event::Asked(c5.clone())).unwrap();
        room.log.append(1_050, Event::Refused { change: c5.id.clone(), author: "ann".into(), why: read_first() }).unwrap();
        room.log.append(1_060, Event::Read { tip: c5.tip.clone(), by: "carl".into(), family: "openai".into() }).unwrap();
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
        room.log.append(2_010, Event::Read { tip: c2.tip.clone(), by: "bob".into(), family: "gemini".into() }).unwrap();
        assert_eq!(desk.read_since("p", oid('b').as_str()).unwrap(), None);
        room.log.append(2_020, Event::Refused { change: c2.id.clone(), author: "ann".into(), why: read_first() }).unwrap();
        assert_eq!(desk.read_since("p", oid('b').as_str()).unwrap(), Some(c2.clone()));
        assert_matches(oid('b').as_str());
        room.log.append(2_030, Event::Refused { change: c2.id.clone(), author: "ann".into(), why: Refusal::Hook("bad".into()) }).unwrap();
        assert_eq!(desk.read_since("p", oid('b').as_str()).unwrap(), None);
        assert_matches(oid('b').as_str());

        // 3. Change with through.is_some() is ignored even if refused + read.
        room.log.append(3_000, Event::Asked(c3.clone())).unwrap();
        room.log.append(3_010, Event::Refused { change: c3.id.clone(), author: "ann".into(), why: read_first() }).unwrap();
        room.log.append(3_020, Event::Read { tip: c3.tip.clone(), by: "bob".into(), family: "gemini".into() }).unwrap();
        assert_eq!(desk.read_since("p", oid('c').as_str()).unwrap(), None);
        assert_matches(oid('c').as_str());

        // 4. Re-asking same ChangeId with a new tip resets prior refused/read state.
        room.log.append(4_000, Event::Asked(c4.clone())).unwrap();
        room.log.append(4_010, Event::Refused { change: c4.id.clone(), author: "ann".into(), why: read_first() }).unwrap();
        room.log.append(4_020, Event::Read { tip: c4.tip.clone(), by: "bob".into(), family: "gemini".into() }).unwrap();
        assert_eq!(desk.read_since("p", oid('d').as_str()).unwrap(), Some(c4.clone()));
        let c4_new = sample_change("lane/d", 'e', 4_030, None);
        let last_seq = room.log.append(4_030, Event::Asked(c4_new)).unwrap();
        assert_eq!(desk.read_since("p", oid('d').as_str()).unwrap(), None);
        assert_matches(oid('d').as_str());
        assert_eq!(held(&room.book).read_to, last_seq);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
