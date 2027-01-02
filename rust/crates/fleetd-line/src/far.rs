//! The rooms a line of ours joined, as the owner's own page reads them: the newest pages of each, asked over the home's door
//! with the line's own key and kept in memory. A draw takes what is held; the home is asked again when the line hears of a
//! change, and while it does not answer the last good state stands. Nothing of his goes out: how far he has read is kept here.

use crate::wire::{self, enc, Curl, Got};
use crate::Join;
use fleetd_chat::fleets::{Away, Lent, Memory, ReadHome, OWNER};
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::outside::LetInBy;
use fleetd_infra::time::now_epoch;
use fleetd_room::wire::{HomeView, PageView, ProjectView, RoomView, Shown, PAGE_OF_A_ROOM};
use fleetd_room::{ActorSort, Agent, Answer, Caller, Entry, Home, Kind, Look, Op, Page, Reply, Room, Rows, Sort, VoteStatus};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Between a line's name and a room's id over there: no room of ours has it in its name, so neither can stand for the other.
const MARK: char = ':';
/// The file of his read marks ends so, beside the line's own.
pub(crate) const READ: &str = "read";
/// The rows asked for at once, and the most a home gives.
const PAGE: usize = 100;
const PAGE_MAX: usize = 200;
/// The rooms of one home that are shown, the threads that are held beside them, and the words of one page or thread.
const ROOMS: usize = 200;
const THREADS: usize = 32;
const WORDS: usize = 4 << 20;
/// How long a draw waits for what was never read.
const PATIENCE: Duration = Duration::from_secs(4);
/// A burst of changes is one question.
const BURST: Duration = Duration::from_millis(400);
/// Nobody looks when no page has asked for changes this long: then the next draw asks the home.
const LOOKED: Duration = Duration::from_secs(30);
/// How long between two questions for the end of a vote.
const VOTE_END: Duration = Duration::from_secs(5);
/// How often one question is put to a home that does not answer, later and later.
const TRIES: u32 = 8;

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> { held.lock().unwrap_or_else(PoisonError::into_inner) }

type Row = (Entry, Option<Look>);
/// A room over there, or the thread under a message of it.
type Place = (String, Option<String>);

/// Every room far away that a line of ours joined.
pub struct Joined {
    global: PathBuf,
    change: Arc<AtomicU64>,
    /// By the line's name with [`MARK`] behind it.
    homes: Mutex<BTreeMap<String, Arc<Far>>>,
}

impl Joined {
    pub fn new(global: &Path) -> Arc<Joined> {
        Arc::new(Joined { global: global.to_path_buf(), change: Arc::default(), homes: Mutex::default() })
    }

    pub(crate) fn begin(&self, join: &Join, own: bool) -> Arc<Far> {
        let far = Arc::new(Far {
            join: join.clone(),
            own,
            change: Arc::clone(&self.change),
            marks: self.global.join(".state/room-line").join(format!("{}.{READ}", join.name)),
            // A page drawn before this program began is another one than any drawn by it.
            held: Mutex::new(Held { reached: now_epoch(), moves: now_epoch() as u64 * 1000, ..Held::default() }),
            told: Condvar::new(),
        });
        lock(&self.homes).insert(far.key(), Arc::clone(&far));
        far
    }

    pub(crate) fn close(&self, name: &str) {
        if let Some(far) = lock(&self.homes).remove(&format!("{name}{MARK}")) {
            far.shut(true);
        }
        self.change.fetch_add(1, Ordering::Relaxed);
    }

    fn far(&self, project: &str) -> Option<Arc<Far>> { lock(&self.homes).get(project).cloned() }
}

impl ReadHome for Joined {
    fn projects(&self) -> Vec<String> { lock(&self.homes).iter().filter(|(_, far)| !lock(&far.held).ended).map(|(name, _)| name.clone()).collect() }
    fn keeps(&self, project: &str, room: &str) -> bool { room.starts_with(project) }
    fn change(&self) -> u64 {
        for far in lock(&self.homes).values() { lock(&far.held).looked = Some(Instant::now()); }
        self.change.load(Ordering::Relaxed)
    }
    fn ask(&self, project: &str, _: &Caller, op: Op) -> Result<Reply, String> {
        self.far(project).ok_or("no line of that name")?.ask(op)
    }
    fn away(&self, project: &str, room: &str) -> Option<Away> { Some(self.far(project)?.away(room)) }
    fn memory(&self, project: &str, until: Instant) -> Option<Memory> { Some(self.far(project)?.memory(until)) }
    fn successor(&self, store: &fleetd_chat::store::ChatStore, seat: &str, room: &str) -> Option<(String, String)> {
        let (join, project, id) = crate::say::successor(&self.global, store, seat, room)?;
        let key = format!("{}{MARK}", join.name);
        let far = self.far(&key)?;
        let held = lock(&far.held);
        if far.join != join || held.ended { return None; }
        let view = held.view.as_ref()?;
        let mut named = view.rooms.iter().filter(|r| fleetd_chat::store::slug(&r.name) == room);
        (view.id == project && named.next()?.id == id && named.next().is_none()).then_some((key, id))
    }
    fn lent(&self, project: &str, seat: Option<&str>, room: Option<&str>, asked_by: Option<&LetInBy>, until: Instant) -> Result<Option<Lent>, String> {
        let Some(far) = self.far(project) else { return Ok(None) };
        // Where two lines lead to the own home, no mark tells which of its projects he is of.
        if asked_by == Some(&LetInBy::OwnHome) && lock(&self.homes).values().filter(|far| far.own).count() != 1 { return Ok(None); }
        far.lent(seat, room, asked_by, until)
    }

    fn search_room(&self, q: fleetd_chat::fleets::RoomSearch<'_>) -> Result<Option<Lent>, String> {
        let Some(far) = self.far(q.project) else { return Ok(None) };
        let problem = |why: &str| format!("{}: {why}", far.host());
        // Reuse the ordinary fresh room list, including the single-own-home rule. Recheck after
        // every POST, even an empty or final page, before releasing any accumulated matches.
        let allowed = || -> Result<Option<(String, String)>, String> {
            if !(q.current)() { return Ok(None); }
            let Some(lent) = self.lent(q.project, q.seat, None, q.asked_by, q.until)? else { return Ok(None) };
            if !self.far(q.project).is_some_and(|now| Arc::ptr_eq(&now, &far)) || !(q.current)() { return Ok(None); }
            let marked = format!("{}{}", q.project, q.room);
            if let Some(exact) = lent.rooms.iter().find(|(id, _)| *id == marked) { return Ok(Some(exact.clone())); }
            let mut named = lent.rooms.into_iter().filter(|(_, name)| name == q.room);
            Ok(named.next().filter(|_| named.next().is_none()))
        };
        let Some(place) = allowed()? else { return Ok(None) };
        let Some(id) = place.0.strip_prefix(q.project) else { return Ok(None) };
        let snapshot = || {
            let held = lock(&far.held);
            let view = held.view.as_ref()?;
            if held.ended || held.dumb.is_some() { return None; }
            let open = match q.seat {
                Some(seat) => far.open_to(&held, seat, q.asked_by).iter().any(|r| r.id == id),
                None => view.rooms.iter().any(|r| r.id == id),
            };
            if !open { return None; }
            let after = view.rooms.iter().find(|r| r.id == id)?.after.clone();
            Some((held.curl.clone()?, view.id.clone(), held.person.clone(), after))
        };
        let Some((curl, project, person, _)) = snapshot() else { return Ok(None) };
        let same_reader = || {
            let (c, p, who, after) = snapshot()?;
            (c.key == curl.key && c.url == curl.url && p == project && who == person).then_some(after)
        };
        let mut left = WORDS;
        let mut cursors = std::collections::BTreeSet::new();
        let mut before = None;
        let mut rows = Vec::new();
        let mut last = u64::MAX;
        let words = fleetd_room::SearchWords::parse(q.words);
        let mut retried = false;
        loop {
            if same_reader().is_none() || !(q.current)() { return Ok(None); }
            let page = curl.search_room(id, q.words, q.meaning, before.as_deref(), q.until, &mut left).map_err(problem)?;
            if allowed()?.as_ref() != Some(&place) || same_reader().is_none() { return Ok(None); }
            if page.events.len() > PAGE_MAX || page.root.is_some() { return Err(problem("invalid search page")); }
            let mut events = page.events;
            if q.meaning {
                if events.len() > 20 || page.after.is_empty() || page.older.is_some() {
                    return Err(problem("invalid meaning search page"));
                }
            } else {
                events.reverse();
            }
            for event in events {
                if event.project_id != project || event.room_id.as_deref() != Some(id) || (!q.meaning && event.n >= last) {
                    return Err(problem("inconsistent search page"));
                }
                last = event.n;
                let (e, look) = far.row(&person, event);
                let body = look.as_ref().and_then(|l| l.body.as_deref()).or(e.said.body.as_deref());
                if e.said.kind != Kind::Message || look.as_ref().is_some_and(|l| l.deleted_by.is_some()) || body.is_none() {
                    if q.meaning { return Err(problem("invalid meaning search event")); }
                    continue;
                }
                if body.is_some_and(|body| q.meaning || words.matches(body)) { rows.push((e, look)); }
            }
            if Instant::now() >= q.until { return Err(problem("search incomplete: time limit reached")); }
            if q.meaning {
                // The opaque room cursor includes the whole project's head. A concurrent write
                // can age a valid ranking. Only after checking every row and the original reader
                // may we replace it once, spending the same deadline and remaining bytes.
                if !(q.current)() { return Ok(None); }
                let Some(after) = same_reader() else { return Ok(None) };
                if after.is_empty() { return Err(problem("invalid meaning search cursor")); }
                if after == page.after { break; }
                if retried { return Err(problem("Something was written there meanwhile. Ask again.")); }
                retried = true;
                rows.clear();
                continue;
            }
            let Some(next) = page.older else { break };
            if next.is_empty() || !cursors.insert(next.clone()) { return Err(problem("search incomplete: cursor did not progress")); }
            before = Some(next);
        }
        if !q.meaning && (!(q.current)() || same_reader().is_none()) { return Ok(None); }
        Ok(Some(Lent { host: far.host().to_owned(), rooms: vec![place], rows }))
    }
}

/// One home far away.
pub(crate) struct Far {
    join: Join,
    /// [`crate::OwnHome`]
    own: bool,
    change: Arc<AtomicU64>,
    marks: PathBuf,
    held: Mutex<Held>,
    /// Something was read, or could not be.
    told: Condvar,
}

/// The newest rows of a place without a gap between them.
#[derive(Default)]
struct Kept {
    top: Option<Row>,
    rows: Vec<Row>,
    older: Option<String>,
    old: bool,
    used: u64,
    /// Since when something over there is not in these rows.
    behind: Option<f64>,
}

#[derive(Clone, PartialEq)]
enum Want { Home, Newest(Place), Older(Place) }

enum Came { Home(Box<HomeView>), Page(Box<PageView>) }

#[derive(Default)]
struct Held {
    /// The line's own way there; none before it has its key, and after the home took the right away.
    curl: Option<Curl>,
    view: Option<ProjectView>,
    /// The seats that the line brings there, each with its id at that home; and whether the home says who reads a private
    /// room: it shows the line its rooms as to a Fleet, and says a mark that it reads, as homes do from when they name them.
    seats: BTreeMap<String, String>,
    says_who: bool,
    /// Where people read a room there, as the home says it.
    path: Option<String>,
    /// Who he is there, as the home says it. It is for the drawing alone.
    person: Option<String>,
    /// His cards there that wait, and whether the view has changed since.
    cards: Vec<Entry>,
    old: bool,
    /// When a vote's end was asked for last.
    ended_at: Option<Instant>,
    pages: BTreeMap<Place, Kept>,
    /// What is to be asked, since when, and what is asked now by the one that asks.
    wants: VecDeque<(Want, Instant)>,
    asking: Option<(Want, Instant)>,
    works: bool,
    /// The home closed the line for good, so none of its rooms is here.
    ended: bool,
    /// Some draw waits.
    waits: usize,
    /// When the home was last heard, since when the line is cut, and since when it gives no pages, with how many tries.
    reached: f64,
    cut: Option<f64>,
    dumb: Option<(f64, u32)>,
    looked: Option<Instant>,
    /// Up by one with everything new, and with every use.
    moves: u64,
    uses: u64,
    /// How far he has read each room, once that was read from the disk.
    read: Option<BTreeMap<String, u64>>,
}

impl Held {
    fn pending(&self, want: &Want) -> Option<Instant> {
        self.wants.iter().chain(&self.asking).find(|(w, _)| w == want).map(|(_, since)| *since)
    }
    fn want(&mut self, want: Want) {
        if !self.wants.iter().any(|(w, _)| *w == want) {
            self.wants.push_back((want, Instant::now()));
        }
    }
}

impl Far {
    /// What the page knows this home by.
    fn key(&self) -> String { format!("{}{MARK}", self.join.name) }
    /// Scheme and host, with nothing behind them.
    fn origin(&self) -> &str {
        let from = self.join.url.find("://").map_or(0, |at| at + 3);
        self.join.url[from..].find('/').map_or(&self.join.url, |end| &self.join.url[..from + end])
    }
    fn host(&self) -> &str { self.origin().rsplit('/').next().unwrap_or_default() }

    // ---- what the line tells

    /// The line has its key.
    pub(crate) fn open(&self, curl: Curl) { lock(&self.held).curl = Some(curl); }

    /// The home knows our agents, so it shows its rooms: what they hold is read before anybody looks.
    pub(crate) fn named(self: &Arc<Self>, seats: BTreeMap<String, String>) {
        let mut held = lock(&self.held);
        held.seats = seats;
        (held.old, held.dumb, held.ended) = (true, None, false);
        held.want(Want::Home);
        self.work(&mut held);
    }

    /// The home was heard just now.
    pub(crate) fn reached(&self) {
        let mut held = lock(&self.held);
        held.reached = now_epoch();
        if held.cut.take().is_some() {
            held.dumb = None;
            self.moved(&mut held);
        }
    }

    /// The line does not come through.
    pub(crate) fn cut(&self) {
        let mut held = lock(&self.held);
        if held.cut.is_none() {
            held.cut = Some(held.reached);
            self.moved(&mut held);
        }
    }

    /// A row came, or none that can be named: then everything may be another one.
    pub(crate) fn heard(self: &Arc<Self>, row: Option<&Shown>) {
        let mut held = lock(&self.held);
        let room = row.and_then(|row| row.room_id.as_ref());
        let known = held.view.iter().flat_map(|v| &v.rooms).any(|r| Some(&r.id) == room);
        // Deleted words are drawn no more, also when the home does not answer again.
        if let Some(gone) = row.filter(|r| r.kind == Kind::Delete).and_then(|r| r.target.as_ref()) {
            held.cards.retain(|e| e.id != *gone);
            held.pages.retain(|(_, root), _| root.as_ref() != Some(gone));
            // What is on its way may hold them still: it is asked for once more.
            if let Some(asked) = held.asking.take() { held.wants.push_front(asked); }
            held.pages.values_mut().for_each(|kept| kept.rows.retain(|(e, _)| e.id != *gone && e.said.target.as_ref() != Some(gone)));
        }
        // Cards, ballot counts and names stand in the view.
        held.old |= !known || row.is_none_or(|r| matches!(r.kind, Kind::Card | Kind::Answer | Kind::Vote | Kind::Ballot) || !r.cards.is_empty());
        let mut wants: Vec<Want> = if held.old { vec![Want::Home] } else { vec![] };
        for (place, kept) in held.pages.iter_mut().filter(|(place, _)| room.is_none_or(|room| place.0 == *room)) {
            kept.old = true;
            kept.behind.get_or_insert_with(now_epoch);
            wants.push(Want::Newest(place.clone()));
        }
        // A first read under way has no rows to mark yet, and what it brings may be from before this: asked once more.
        if let Some((Want::Newest(place), _)) = &held.asking {
            if !held.pages.contains_key(place) && room.is_none_or(|room| place.0 == *room) {
                let again = Want::Newest(place.clone());
                held.want(again);
            }
        }
        if held.looked.is_some_and(|at| at.elapsed() < LOOKED) {
            wants.into_iter().for_each(|want| held.want(want));
            self.work(&mut held);
        } else {
            self.moved(&mut held);
        }
    }

    /// We are let in no more: nothing of the home is kept, and when the line has `ended` for good, no room of it is there.
    pub(crate) fn shut(&self, ended: bool) {
        let mut held = lock(&self.held);
        *held = Held { ended, reached: held.reached, moves: held.moves, works: held.works, waits: held.waits, ..Held::default() };
        self.moved(&mut held);
    }

    fn moved(&self, held: &mut Held) {
        held.moves += 1;
        self.change.fetch_add(1, Ordering::Relaxed);
        self.told.notify_all();
    }

    // ---- what a page asks

    fn ask(self: &Arc<Self>, op: Op) -> Result<Reply, String> {
        let place = |room: String, root| (room.strip_prefix(&self.key()).unwrap_or_default().to_owned(), root);
        Ok(Reply::Said(match op {
            Op::Home => Answer::Home(Box::new(self.home()?)),
            Op::Page { room: Some(room), page, .. } => Answer::Page(self.page(place(room, None), page)?.1),
            Op::Thread { room, root, page } => {
                let (top, answers) = self.page(place(room, Some(root)), page)?;
                Answer::Thread { root: Box::new(top.ok_or("no such message")?), answers }
            }
            Op::Read { room, up_to } => Answer::Read { up_to: self.read(place(room, None), up_to)? },
            _ => return Err("the rooms of another home are only read here".into()),
        }))
    }

    /// While the home does not answer: since when, or since when the rows drawn last of this room lack something, if that is longer.
    fn away(&self, room: &str) -> Away {
        let held = lock(&self.held);
        let room = room.strip_prefix(&self.key()).unwrap_or_default();
        // A path on that host and nothing else, whatever the home says.
        let path = held.path.as_deref().filter(|p| p.starts_with('/')).unwrap_or(PAGE_OF_A_ROOM);
        let page = held.view.as_ref().map(|view| path.replace("{project}", &enc(&view.id)).replace("{room}", &enc(room)));
        let page = format!("{}{}", self.origin(), page.unwrap_or_default());
        let drawn = held.pages.iter().filter(|(place, _)| place.0 == room).max_by_key(|(_, kept)| kept.used);
        let behind = drawn.and_then(|(_, kept)| kept.behind);
        let since = held.cut.or(held.dumb.map(|(since, _)| since)).map(|since| behind.map_or(since, |behind| behind.min(since)));
        Away { host: self.host().to_owned(), page, since }
    }

    /// Asks for what is wanted, and waits a little when a draw has nothing to show without it.
    fn get<'a>(self: &'a Arc<Self>, mut held: MutexGuard<'a, Held>, want: Want, wait: bool) -> MutexGuard<'a, Held> {
        held.want(want.clone());
        let since = held.pending(&want).unwrap_or_else(Instant::now);
        held.waits += usize::from(wait);
        self.work(&mut held);
        if wait {
            let left = PATIENCE.saturating_sub(since.elapsed());
            let going = |held: &mut Held| held.pending(&want).is_some() && held.dumb.is_none() && held.curl.is_some();
            held = self.told.wait_timeout_while(held, left, going).unwrap_or_else(PoisonError::into_inner).0;
            held.waits = held.waits.saturating_sub(1);
        }
        held
    }

    fn home(self: &Arc<Self>) -> Result<Home, String> {
        let mut held = lock(&self.held);
        // No row tells the end of a vote. A home whose clock is behind ours still says it is open: it is asked again, not at once.
        let now = (now_epoch() * 1000.0) as u64;
        if held.view.iter().flat_map(|v| &v.votes).any(|v| v.status == VoteStatus::Open && v.until <= now) && held.ended_at.is_none_or(|at| at.elapsed() >= VOTE_END) {
            (held.old, held.ended_at) = (true, Some(Instant::now()));
        }
        if held.old || held.view.is_none() {
            let wait = held.view.is_none();
            held = self.get(held, Want::Home, wait);
        }
        let view = held.view.as_ref().ok_or_else(|| format!("{} has not shown its rooms yet", self.host()))?;
        Ok(self.as_home(&held, view))
    }

    fn as_home(&self, held: &Held, view: &ProjectView) -> Home {
        let mark = self.key();
        Home {
            id: view.id.clone(), team_id: view.team_id.clone(), name: view.name.clone(),
            rooms: view.rooms.iter().map(|r| Room { id: format!("{mark}{}", r.id), name: r.name.clone(), only: None, meld: r.meld.clone() }).collect(),
            agents: view.agents.iter().map(|a| Agent { id: a.id.clone(), name: a.name.clone(), fleet_id: a.runs_on.clone().unwrap_or_default(), runs_on: a.runs_on.clone(), paid_by: a.paid_by.clone(), reads_answers: false, visit: None }).collect(),
            calls: view.who_is_called(), cards: held.cards.clone(),
            call_ends_after_hours: view.call_ends_after_hours,
            votes: view.votes.iter().cloned().map(|mut vote| {
                vote.room_id.insert_str(0, &mark);
                vote
            }).collect(),
            // A home far away says nothing of it, and his page draws no mute there.
            quiet: Default::default(),
            head: held.moves, start: 0,
        }
    }

    /// The rows held now. The places that changed there since they were read are asked for first.
    fn memory(self: &Arc<Self>, until: Instant) -> Memory {
        let mut held = lock(&self.held);
        let mut stale: Vec<Want> = held.pages.iter().filter(|(_, kept)| kept.old).map(|(place, _)| Want::Newest(place.clone())).collect();
        if held.old || held.view.is_none() { stale.push(Want::Home); }
        for want in stale { held.want(want); }
        held.waits += 1;
        self.work(&mut held);
        // keep(Home) queues the first pages of newly visible rooms after the search has started.
        // Follow those reads through the same deadline, not a snapshot of the original requests.
        let pending = |h: &Held| h.asking.iter().chain(&h.wants).any(|(w, _)| matches!(w, Want::Home | Want::Newest(_)));
        let going = |h: &mut Held| h.works && h.dumb.is_none() && h.curl.is_some() && pending(h);
        held = self.told.wait_timeout_while(held, until.saturating_duration_since(Instant::now()), going).unwrap_or_else(PoisonError::into_inner).0;
        held.waits = held.waits.saturating_sub(1);
        // The worker can also give up and clear the queue. A thread is not its room's first page.
        let missing = held.view.iter().flat_map(|v| &v.rooms).any(|r| !held.pages.contains_key(&(r.id.clone(), None)));
        let behind = held.cut.is_some() || held.dumb.is_some() || pending(&held) || missing;
        let rows = held.pages.values().flat_map(|kept| kept.top.iter().chain(&kept.rows).cloned()).collect();
        // The page's own note of a far home already says only its newest messages are searched; `truncated` stands for
        // what the held rows left out beside it.
        let truncated = held.pages.values().any(|kept| kept.older.is_some());
        Memory { home: held.view.as_ref().map(|view| self.as_home(&held, view)), rows, behind, truncated }
    }

    /// `want`, asked of the home from now on and waited for. Err: it gave no answer, and what is held may be old.
    fn fresh<'a>(self: &'a Arc<Self>, mut held: MutexGuard<'a, Held>, want: Want, until: Instant) -> Result<MutexGuard<'a, Held>, String> {
        held.want(want.clone());
        held.waits += 1;
        self.work(&mut held);
        let going = |held: &mut Held| held.pending(&want).is_some() && held.curl.is_some();
        held = self.told.wait_timeout_while(held, until.saturating_duration_since(Instant::now()), going).unwrap_or_else(PoisonError::into_inner).0;
        held.waits = held.waits.saturating_sub(1);
        if held.curl.is_none() || held.dumb.is_some() || held.pending(&want).is_some() {
            return Err(format!("{} does not answer now, and what was held may be old, so nothing is shown", self.host()));
        }
        Ok(held)
    }

    /// The rooms there that this seat may read, as the home says who reads them.
    fn open_to<'h>(&self, held: &'h Held, seat: &str, asked_by: Option<&LetInBy>) -> Vec<&'h RoomView> {
        let Some((view, agent)) = held.view.as_ref().zip(held.seats.get(seat)).filter(|_| held.says_who) else { return Vec::new() };
        if !view.agents.iter().any(|a| a.id == *agent) || asked_by.is_some_and(|by| match by { LetInBy::Word(word) => *word != self.join.pair(&view.id), LetInBy::OwnHome => !self.own }) { return Vec::new(); }
        view.rooms.iter().filter(|r| r.only.as_ref().is_none_or(|only| asked_by.is_none() && only.contains(agent))).collect()
    }

    /// [`ReadHome::lent`]. Who reads what is asked anew each time: a name taken out of a room writes no row that would tell.
    fn lent(self: &Arc<Self>, seat: Option<&str>, room: Option<&str>, asked_by: Option<&LetInBy>, until: Instant) -> Result<Option<Lent>, String> {
        let held = lock(&self.held);
        if seat.is_some_and(|seat| !held.seats.contains_key(seat)) { return Ok(None); }
        let mut held = self.fresh(held, Want::Home, until)?;
        if seat.is_some() && !held.says_who { return Err(format!("{}: this home does not say yet who may read its rooms, so none of them is shown", self.host())); }
        let mark = self.key();
        let open_to = |held: &Held| -> Vec<(String, String)> {
            let rooms = match seat {
                Some(seat) => self.open_to(held, seat, asked_by),
                None => held.view.iter().flat_map(|view| &view.rooms).collect(),
            };
            rooms.into_iter().map(|r| (r.id.clone(), r.name.clone())).collect()
        };
        let open = open_to(&held);
        let Some(room) = room else {
            let rooms = open.into_iter().map(|(id, name)| (format!("{mark}{id}"), name)).collect();
            return Ok(Some(Lent { host: self.host().to_owned(), rooms, rows: Vec::new() }));
        };
        let named = |by_id: bool| open.iter().filter(move |(id, name)| if by_id { id == room } else { name == room });
        // Its id there, or a name that one room alone has.
        let Some(id) = named(true).next().or_else(|| named(false).next().filter(|_| named(false).count() == 1)).map(|(id, _)| id.clone()) else { return Ok(None) };
        let place = (id.clone(), None);
        held = self.fresh(held, Want::Newest(place.clone()), until)?;
        // The view may be another one by now.
        let Some(name) = open_to(&held).into_iter().find(|r| r.0 == id).map(|r| r.1) else { return Ok(None) };
        let rows = held.pages.get(&place).map(|kept| kept.rows.clone()).unwrap_or_default();
        Ok(Some(Lent { host: self.host().to_owned(), rooms: vec![(format!("{mark}{id}"), name)], rows }))
    }

    /// Of a thread the message it stands under comes first.
    fn page(self: &Arc<Self>, place: Place, page: Page) -> Result<(Option<Entry>, Rows), String> {
        let mut held = lock(&self.held);
        if held.pages.get(&place).is_none_or(|kept| kept.old) {
            let wait = !held.pages.contains_key(&place);
            held = self.get(held, Want::Newest(place.clone()), wait);
        }
        let before = page.from.map_or(u64::MAX, |from| from.before);
        if held.pages.get(&place).is_some_and(|kept| kept.older.is_some() && kept.rows.first().is_none_or(|(e, _)| e.n >= before)) {
            held = self.get(held, Want::Older(place.clone()), true);
        }
        held.uses += 1;
        let (uses, head) = (held.uses, held.moves);
        let kept = held.pages.get_mut(&place).ok_or_else(|| format!("{} has not shown this room yet", self.host()))?;
        kept.used = uses;
        let there = kept.rows.partition_point(|(e, _)| e.n < before);
        let from = there.saturating_sub(page.limit.unwrap_or(50) as usize);
        let shown = &kept.rows[from..there];
        let looks = shown.iter().chain(&kept.top).filter_map(|(e, look)| Some((e.n, look.clone()?))).collect();
        let rows = Rows { rows: shown.iter().map(|(e, _)| e.clone()).collect(), looks, more: from > 0 || kept.older.is_some(), head };
        Ok((kept.top.as_ref().map(|(e, _)| e.clone()), rows))
    }

    /// How far he has read the room, moved on to `up_to` when that is further; never past the newest row held.
    fn read(&self, place: Place, up_to: u64) -> Result<u64, String> {
        let mut held = lock(&self.held);
        let newest = held.pages.get(&place).and_then(|kept| kept.rows.last()).map_or(0, |(e, _)| e.n);
        let was = held.read.get_or_insert_with(|| self.marks_on_disk()).get(&place.0).copied().unwrap_or(0);
        let up_to = up_to.min(newest);
        if up_to <= was { return Ok(was); }
        // Another program of this Fleet may have written meanwhile, as at a change of version.
        let mut marks = self.marks_on_disk();
        let mark = marks.entry(place.0).or_default();
        *mark = up_to.max(*mark);
        let up_to = *mark;
        let kept = json!({"home": self.join.url, "read": marks}).to_string();
        let not_kept = |why: String| format!("the read mark was not kept: {why}");
        self.marks.parent().map_or(Ok(()), create_private_dirs).map_err(|e| not_kept(e.to_string()))?;
        replace_atomic(&self.marks, kept.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| not_kept(e.to_string()))?;
        held.read = Some(marks);
        self.moved(&mut held);
        Ok(up_to)
    }

    /// Those of another address are none here.
    fn marks_on_disk(&self) -> BTreeMap<String, u64> {
        #[derive(serde::Deserialize)]
        struct Marks { home: String, read: BTreeMap<String, u64> }
        let read = read_no_follow(&self.marks, 1 << 20, false).ok().and_then(|(bytes, _)| serde_json::from_slice::<Marks>(&bytes).ok());
        read.filter(|marks| marks.home == self.join.url).map(|marks| marks.read).unwrap_or_default()
    }

    // ---- the one that asks the home

    /// One at a time; it ends when nothing is wanted.
    fn work(self: &Arc<Self>, held: &mut Held) {
        if !held.works && held.curl.is_some() && !held.wants.is_empty() {
            let far = Arc::clone(self);
            held.works = std::thread::Builder::new().name("fleetd-room-page".into()).spawn(move || far.serve()).is_ok();
        }
        self.told.notify_all();
    }

    fn serve(self: Arc<Self>) {
        // What came with a change waits for the rest of its burst, but never while a draw waits.
        let pause = |held, span, stay: &dyn Fn(&mut Held) -> bool| self.told.wait_timeout_while(held, span, |h| stay(h)).unwrap_or_else(PoisonError::into_inner).0;
        let mut held = lock(&self.held);
        if held.view.is_some() { held = pause(held, BURST, &|h| h.waits == 0 && h.curl.is_some()); }
        loop {
            let (Some(curl), Some((want, since))) = (held.curl.clone(), held.wants.pop_front()) else { break };
            held.asking = Some((want.clone(), since));
            // What changes from here on is asked for once more.
            let mut limit = PAGE;
            let mut before = None;
            match &want {
                Want::Home => held.old = false,
                Want::Newest(place) => if let Some(kept) = held.pages.get_mut(place) {
                    kept.old = false;
                    limit = kept.rows.len().clamp(PAGE, PAGE_MAX);
                },
                Want::Older(place) => match held.pages.get(place).and_then(|kept| kept.older.clone()) {
                    Some(older) => (before, limit) = (Some(older), PAGE_MAX),
                    None => { held.asking = None; self.told.notify_all(); continue }
                },
            }
            drop(held);
            let came = match &want {
                Want::Home => { let (status, home) = wire::Home::names(&curl); (status, home.map(|home| Came::Home(Box::new(home)))) }
                Want::Newest(place) | Want::Older(place) => {
                    let (status, page) = curl.rows(&place.0, place.1.as_deref(), before.as_deref(), limit);
                    (status, page.map(|page| Came::Page(Box::new(page))))
                }
            };
            held = lock(&self.held);
            // Shut meanwhile, or older than words that were deleted: what came is nobody's.
            if held.asking.take().is_none() { continue; }
            let status = match self.keep(&mut held, &want, before, came) {
                Ok(()) => {
                    (held.reached, held.dumb) = (now_epoch(), None);
                    self.moved(&mut held);
                    continue;
                }
                Err(status) => status,
            };
            let (since, tries) = held.dumb.unwrap_or((held.reached, 0));
            if tries == 0 { eprintln!("fleetd room line {}: its home does not show the rooms now ({status}); the page keeps what it has", self.join.name); }
            held.dumb = Some((since, tries + 1));
            match &want {
                Want::Home => held.old = true,
                Want::Newest(place) => if let Some(kept) = held.pages.get_mut(place) { kept.old = true },
                Want::Older(_) => {}
            }
            if tries == 0 { self.moved(&mut held); }
            if tries >= TRIES { held.wants.clear(); break; }
            // An older page is asked for by a press; whether the home answers again, its rooms say.
            held.want(if matches!(want, Want::Older(_)) { Want::Home } else { want });
            let span = Duration::from_secs(2 << tries.min(5));
            held = pause(held, span, &|h| h.dumb.is_some() && h.curl.is_some());
        }
        held.works = false;
        self.told.notify_all();
    }

    /// What came, put where a draw finds it; or the status of a home that did not give it.
    fn keep(&self, held: &mut Held, want: &Want, before: Option<String>, (status, came): Got<Came>) -> Result<(), u16> {
        let place = match want { Want::Newest(place) | Want::Older(place) => Some(place), Want::Home => None };
        match (place, status, came) {
            (None, 200, Some(Came::Home(mut view))) => {
                // It knows our key, and none of our agents yet.
                let mut project = wire::joined(&view.projects, &self.join.project).map(|at| view.projects.swap_remove(at)).ok_or(404u16)?;
                project.rooms.retain(|r| r.away.is_none());
                project.rooms.truncate(ROOMS);
                held.says_who = view.me.sort == Sort::Fleet && view.reads_marks.iter().any(|mark| mark == "rung");
                if held.person != view.me.person {
                    // What is held was read as if he were another one.
                    held.person = view.me.person.take();
                    held.pages.clear();
                }
                held.cards = view.cards.into_iter().filter(|c| c.project_id == project.id).map(|c| self.row(&held.person, c).0).collect();
                held.pages.retain(|place, _| project.rooms.iter().any(|r| r.id == place.0));
                for room in &project.rooms {
                    let place = (room.id.clone(), None);
                    if !held.pages.contains_key(&place) { held.want(Want::Newest(place)); }
                }
                (held.view, held.path) = (Some(project), view.page);
                Ok(())
            }
            (Some(place), 200, Some(Came::Page(page))) => {
                let mut rows: Vec<Row> = page.events.into_iter().map(|e| self.row(&held.person, e)).collect();
                if before.is_some() {
                    // The place was read again meanwhile, and begins elsewhere.
                    let Some(kept) = held.pages.get_mut(place).filter(|kept| kept.older == before) else { return Ok(()) };
                    rows.append(&mut kept.rows);
                    (kept.rows, kept.older) = (rows, page.older);
                    short(kept);
                    return Ok(());
                }
                held.uses += 1;
                let used = held.pages.get(place).map_or(held.uses, |kept| kept.used);
                let old = held.pages.get(place).is_some_and(|kept| kept.old);
                // What came while it was asked may be missing.
                let behind = old.then(now_epoch);
                let mut kept = Kept { top: page.root.map(|e| self.row(&held.person, e)), rows, older: page.older, old, used, behind };
                short(&mut kept);
                held.pages.insert(place.clone(), kept);
                let threads = || held.pages.iter().filter(|(place, _)| place.1.is_some());
                if threads().count() > THREADS {
                    let least = threads().min_by_key(|(_, kept)| kept.used).map(|(place, _)| place.clone());
                    least.and_then(|place| held.pages.remove(&place));
                }
                Ok(())
            }
            // A room or a message that is there no more, or not for us.
            (Some(place), 404, _) => {
                held.pages.remove(place);
                if let (None, Some(view)) = (&place.1, &mut held.view) { view.rooms.retain(|r| r.id != place.0); }
                Ok(())
            }
            _ => Err(status),
        }
    }

    /// A row of theirs, for the page. What he wrote there himself is his here too, under the name that home gives him; any
    /// other who is called as our owner is, is somebody else and is not drawn as him.
    fn row(&self, person: &Option<String>, shown: Shown) -> Row {
        let (mut entry, mut look) = shown.row();
        let here = |id: &mut String, him: bool| if him { *id = OWNER.into() } else if id == OWNER { *id = format!("{OWNER} at {}", self.host()) };
        let him = entry.actor.sort == ActorSort::Person && person.as_ref() == Some(&entry.actor.id);
        here(&mut entry.actor.id, him);
        look.iter_mut().flat_map(|look| look.reactions.values_mut()).flatten().for_each(|id| { let him = person.as_ref() == Some(&*id); here(id, him) });
        if let Some(room) = &mut entry.room_id { room.insert_str(0, &self.key()); }
        (entry, look)
    }
}

/// Of a place whose words are too many the newest rows stay, and the older ones are read over there.
fn short(kept: &mut Kept) {
    let mut left = WORDS;
    let fit = kept.rows.iter().rev().take_while(|(e, _)| {
        let size = 512 + e.said.body.as_ref().map_or(0, String::len) + e.said.choices.iter().flatten().map(String::len).sum::<usize>();
        let fits = size <= left;
        left = left.saturating_sub(size);
        fits
    }).count();
    if fit < kept.rows.len() {
        kept.rows.drain(..kept.rows.len() - fit);
        kept.older = None;
    }
}
