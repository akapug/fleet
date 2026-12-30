//! One line at work: what it does at each turn, and the connection it keeps open meanwhile.

use crate::rows::{self, Handed, Names, Seen};
use crate::state::{shown, Disk, Holds, Item, Ours, Owed, State, Stood, AT_ONCE, LATE_S};
use crate::wire::{self, Came, Curl, Home, Reader};
use crate::far::Far;
use crate::{Callers, Ground, Join, Refused, Ring, Watch, SELF};
use fleetd_chat::address::strip_code_spans;
use fleetd_chat::store::ChatStore;
use fleetd_infra::roommark::{self, Known};
use fleetd_infra::time::now_epoch;
use fleetd_seats::working::{Signs, Why};
use fleetd_room::wire::{AgentView, ProjectView, Shown};
use fleetd_room::{call_word, Kind, WorkItem};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// So long after the agent got it the piece of work is over, with the reason. Until then it stays open, and the room shows it so.
pub const ANSWER_END_S: i64 = 7 * 24 * 3600;
/// So long an agent that ended what came back to it may still write its words.
const WORDS_FOLLOW_S: i64 = 30;
/// So many tries to write one row into our chat, later and later: about ten minutes.
const HAND_TRIES: u32 = 12;
/// So many open rows stand before one agent at a time, however many rooms they come from: a full room does not bury the
/// others. Among the ready ones the rooms take turns, and one room alone gets them all.
const AT_ONCE_ALL: usize = 6;
/// A home sends a sign of life every 15 s; after this long without one the connection is dead.
const SILENCE: Duration = Duration::from_secs(45);
/// How often a place that only moved over other people's rows is written down.
const PLACE_EVERY_S: i64 = 10;
/// How often an agent whose answer is out is rung for again; the ring itself says no more than once to one run of its program.
const RING_EVERY_S: i64 = 20;
/// A program that is being started again is away for some seconds, and that is no news to anybody.
const NOT_RUNNING_S: i64 = 60;
/// How often our roster is read: who joins or leaves the project is there, or gone, within a minute.
const ROSTER_EVERY_S: i64 = 30;
const LOOK: Duration = Duration::from_millis(300);

/// The wait after `tries` failures: twice as long each time up to a minute, half of it by chance, so that many Fleets cut
/// off at one moment do not all come back at one moment.
fn back_off(tries: u32) -> Duration {
    let span = 2000u64.saturating_mul(1 << tries.min(10)).min(60_000);
    let chance = fleetd_infra::crypto::random_bytes::<8>().map_or(0, u64::from_le_bytes);
    Duration::from_millis(span / 2 + chance % (span / 2))
}

fn now() -> i64 {
    now_epoch() as i64
}

/// How a connection ended.
enum End {
    /// We were told to stop.
    Stopped,
    /// The home took the right to listen away.
    NoRight,
    /// The home does not know our key.
    NoKey,
    /// All of the room was read again: go on from there at once.
    Read,
    /// Cut, or never open; and whether anything was heard.
    Cut(bool),
}

pub struct Line<'a, H: Home> {
    join: &'a Join,
    home: H,
    store: ChatStore,
    disk: Disk,
    state: State,
    /// Our project over there with its rooms and agents, as the home showed it last, and who of them is ours.
    view: Option<ProjectView>,
    ours: Ours,
    /// Our agents as the home was told of them, and when our roster was read last.
    told: Option<BTreeSet<String>>,
    looked: i64,
    seen: BTreeMap<String, Seen>,
    /// Posts that got no answer in a row, and no post before this second.
    unsent: u32,
    hold: i64,
    /// A room whose posts the home will not take now, until this second, and how many times that has cost. Kept in memory:
    /// a restart tries once more, which harms nothing.
    waiting: BTreeMap<String, (i64, u32)>,
    /// When the state was written last, and whether it has moved since.
    written: i64,
    moved: bool,
    ring: Option<Ring>,
    refused: Option<Refused>,
    watch: Option<Watch>,
    rung: i64,
    /// The rooms over there as the owner's own page reads them; it hears from here what changed.
    far: Option<Arc<Far>>,
    /// Words that are to go and did not yet: no try before this second, and how many there were.
    unblanked: (i64, u32),
}

impl<'a, H: Home> Line<'a, H> {
    pub fn open(join: &'a Join, home: H, global: &Path, store: ChatStore) -> std::io::Result<Line<'a, H>> {
        Ok(Line::over(Disk::open(global, &join.name)?, join, home, store))
    }

    fn over(disk: Disk, join: &'a Join, home: H, store: ChatStore) -> Line<'a, H> {
        let mut state = disk.read();
        if state.home != join.url {
            // Its place and its debts belong to another address. The room says again what is open.
            state = State { home: join.url.clone(), gone: state.gone, ..State::default() };
        }
        Line { join, home, store, disk, state, view: None, ours: Ours::default(), told: None, looked: 0, seen: BTreeMap::new(), unsent: 0, hold: 0, waiting: BTreeMap::new(), written: 0, moved: false, ring: None, refused: None, watch: None, rung: 0, unblanked: (0, 0), far: None }
    }

    pub fn ringing(self, ring: Ring) -> Line<'a, H> {
        Line { ring: Some(ring), ..self }
    }

    pub fn hearing(self, refused: Refused) -> Line<'a, H> {
        Line { refused: Some(refused), ..self }
    }

    pub fn watching(self, watch: Watch) -> Line<'a, H> {
        Line { watch: Some(watch), ..self }
    }

    pub(crate) fn shown(self, far: Option<Arc<Far>>) -> Line<'a, H> {
        Line { far, ..self }
    }

    /// Our machine's mark goes on a post before it is written down, so that a repeat is sent with the same one.
    fn save(&mut self, now: i64) -> Result<(), String> {
        if self.state.owed.iter().any(|o| o.post.mark.is_none()) {
            match fleetd_chat::agreement::load_machine_seed(&self.store) {
                Ok(Some(seed)) => for owed in self.state.owed.iter_mut().filter(|o| o.post.mark.is_none()) {
                    // What is signed is what is sent.
                    if let Ok(Value::Object(post)) = serde_json::to_value(&owed.post) {
                        owed.post.mark = roommark::sign(&seed, &owed.project, &owed.room, &owed.agent, now.max(0) as u64 * 1000, &post).as_object().cloned();
                    }
                },
                // Whoever has our key sees that a mark is missing; nobody is told that one is there.
                Ok(None) => {}
                Err(e) => eprintln!("fleetd room line {}: our key does not read, so what goes out has no mark: {e}", self.join.name),
            }
        }
        self.disk.write(&self.state)?;
        (self.written, self.moved) = (now, false);
        Ok(())
    }

    /// Every event passes here: whether its message still stands and in which words, what its mark says, then what it asks.
    fn keep(&mut self, event: &Shown, now: i64) -> bool {
        let about = event.target.as_ref().filter(|_| matches!(event.kind, Kind::Edit | Kind::Delete)).unwrap_or(&event.id);
        // The home shows no words of a deleted message, in no row about it.
        let gone = event.kind == Kind::Delete || (event.kind == Kind::Edit && event.body.is_none()) || event.look.as_ref().is_some_and(|l| l.deleted_by.is_some());
        let edited = event.kind == Kind::Edit || event.look.as_ref().is_some_and(|l| l.edited_at.is_some());
        let new = event.body.as_ref().and_then(Value::as_str).filter(|_| edited && !gone && self.state.holds(about));
        let kept = gone && self.state.take_back(about, self.unnoted(about));
        if event.work.is_empty() && new.is_none() {
            return kept;
        }
        let known = Known::of_line(&self.join.name, &self.store.settings().words("chat.room_machines"));
        let seen = roommark::look(&serde_json::to_value(event).unwrap_or_default(), &known);
        if gone {
            // Nobody is asked by it any more; what it ended is over all the same.
            let mut event = event.clone();
            event.work.retain(|work| !matches!(work, WorkItem::Queued { .. }));
            return self.state.keep(&event, &seen, &self.ours, now) || kept;
        }
        if new.is_some() {
            self.note(about);
        }
        // What it asks anew first: an agent that still has the question owes one answer, to the words of now.
        let unnoted = if new.is_some() { self.unnoted(about) } else { vec![] };
        let kept = self.state.keep(event, &seen, &self.ours, now);
        if let Some(words) = new {
            // Also where that home lets one change what another asked.
            if self.state.asks(about) && !self.join.callers.may_call(Some(&event.actor.sort), &event.actor.id) {
                let view = self.view.as_ref();
                self.state.hold_back(about, unnoted, |item| not_known(view, item));
            } else {
                self.state.reword(about, words, &seen, unnoted);
            }
        }
        kept || new.is_some()
    }

    /// Notes the rows of the message `event` that stand, and that a kill kept from being noted.
    fn note(&mut self, event: &str) {
        for item in self.state.items.iter_mut().filter(|i| i.event == event && i.row.is_none()) {
            let Some(seat) = self.ours.seats.get(&item.agent) else { continue };
            let Some((row, at)) = rows::standing(&self.store, &self.join.name, &self.join.room, item) else { continue };
            *item = Item { row: Some(row.clone()), at, seat: seat.clone(), place: self.join.room.clone(), ..item.clone() };
            self.state.stood.push_back(Stood { event: event.into(), place: self.join.room.clone(), row, at, ..Stood::default() });
        }
    }

    /// The rows of the message `event` that a kill may have kept from being noted: written, and we do not know it.
    fn unnoted(&self, event: &str) -> Vec<Stood> {
        let unsure = self.state.items.iter().filter(|i| i.event == event && i.row.is_none());
        let ids = unsure.flat_map(|i| rows::ids(&self.store, self.join.url == SELF, &self.join.name, &self.join.room, i).into_iter().map(|row| (row, i.since)));
        ids.map(|(row, at)| Stood { event: event.into(), place: self.join.room.clone(), row, at, ..Stood::default() }).collect()
    }

    /// The words of deleted messages go from our chat, and those of changed ones give way to the new. What fails is tried
    /// again, later and later.
    fn follow_changes(&mut self, now: i64) -> Result<(), String> {
        if self.state.gone.is_empty() || now < self.unblanked.0 {
            return Ok(());
        }
        self.disk.drop_aside();
        let (name, tries) = (&self.join.name, self.unblanked.1);
        let store = &self.store;
        self.state.gone.retain(|row| match rows::change(store, row) {
            Ok(()) => false,
            Err(why) => {
                if tries == 0 {
                    eprintln!("fleetd room line {name}: row {} still holds words that were deleted or changed over there, it is tried again: {why}", row.row);
                }
                true
            }
        });
        self.unblanked = if self.state.gone.is_empty() { (0, 0) } else { (now + back_off(tries).as_secs().max(1) as i64, tries + 1) };
        self.save(now)
    }

    /// One event from the open connection. What it asks and the place after it are written down together.
    /// -> whether it asks something; None when that cannot be told now, and then it has to come again.
    pub fn take(&mut self, place: Option<String>, event: &Shown, now: i64) -> Result<Option<bool>, String> {
        let new = |work: &WorkItem| matches!(work, WorkItem::Queued { agent_id, .. } if !self.ours.seats.contains_key(agent_id) && !self.ours.others.contains(agent_id));
        if event.work.iter().any(new) && !self.look(now) {
            return Ok(None);
        }
        let kept = self.keep(event, now);
        self.moved |= place.is_some();
        self.state.after = place.or(self.state.after.take());
        if kept {
            self.save(now)?;
        }
        Ok(Some(kept))
    }

    /// The place is gone, or never was: all this Fleet may read, every page, oldest first. False: not read, try later.
    pub fn read_all(&mut self, history: &str, now: i64) -> Result<bool, String> {
        if !self.look(now) {
            return Ok(false);
        }
        let (mut pages, mut before, mut after) = (Vec::new(), None::<String>, None);
        loop {
            let (200, Some(page)) = self.home.page(history, before.as_deref()) else { return Ok(false) };
            after = after.or(Some(page.after));
            // Of a long history only what asks somebody something is held.
            pages.push(page.events.into_iter().filter(|e| !e.work.is_empty()).collect::<Vec<Shown>>());
            if page.older.is_none() || page.older == before {
                break;
            }
            before = page.older;
        }
        for event in pages.iter().rev().flatten() {
            self.keep(event, now);
        }
        self.state.after = after;
        self.save(now)?;
        Ok(true)
    }

    /// Everything that is due: send, hand over, look for answers, send them.
    pub fn turn(&mut self, now: i64) -> Result<(), String> {
        if now - self.looked >= ROSTER_EVERY_S {
            self.looked = now;
            if self.standing().is_some_and(|s| Some(&s) != self.told.as_ref()) {
                self.look(now);
            }
        }
        self.turn_away(now)?;
        self.follow_changes(now)?;
        self.send(now)?;
        self.hand(now)?;
        self.answers(now)?;
        if now - self.rung >= RING_EVERY_S {
            self.rung = now;
            self.state.items.iter().for_each(|item| self.ring(item, false));
            self.tell_quiet(now)?;
        }
        self.send(now)?;
        if self.moved && now - self.written >= PLACE_EVERY_S {
            self.save(now)?;
        }
        Ok(())
    }

    /// Posts what is written down, in order within each room, until the home does not answer. Its id was born with it, so a
    /// home that has it already says so and keeps one. A room the home will not take now (as one whose project has rules
    /// newer than the home knows) waits its own back-off, and the other rooms go on.
    fn send(&mut self, now: i64) -> Result<(), String> {
        while now >= self.hold {
            let Some(at) = self.state.owed.iter().position(|owed| self.free(&owed.room, now)) else { break };
            let owed = self.state.owed[at].clone();
            let (status, posted) = self.home.post(&owed.room, &owed.post);
            let refused = match status {
                200 | 201 => false,
                400..=499 if !matches!(status, 401 | 408 | 425 | 426 | 429) => true,
                0 | 401 | 408 | 425 | 426 | 429 => {
                    // The home itself is away, or will not take us: every room waits.
                    self.not_now(status, now);
                    break;
                }
                _ => {
                    self.wait_a_while(&owed.room, status, now);
                    continue;
                }
            };
            self.unsent = 0;
            self.waiting.remove(&owed.room);
            // Only now, with its answer in hand, does the post leave what is owed.
            self.state.owed.remove(at);
            if owed.post.said.state.as_deref() == Some(wire::ACCEPTED) {
                if status == 409 {
                    // Another Fleet has it, or it is over.
                    self.state.over(&owed.work);
                } else if refused {
                    // Not taken, and not over either: when the home shows it again it is asked for again.
                    eprintln!("fleetd room line {}: the home did not let us take work {:?} ({status}); no agent gets it", self.join.name, owed.work);
                    self.state.items.retain(|i| i.work != owed.work);
                } else if let Some(item) = self.state.items.iter_mut().find(|i| i.work == owed.work) {
                    item.ours = true;
                }
            } else if refused {
                eprintln!("fleetd room line {}: the home refused post {:?} ({status})", self.join.name, owed.post.request_id);
                // The room or the piece of work is gone (404, 409). Anything else is about the words of an answer.
                if !matches!(status, 404 | 409) && owed.post.said.kind == Kind::Message && owed.post.said.work_id.is_some() {
                    let post = wire::closed(&owed.work, "the agent has answered, but this room did not take the answer");
                    self.state.owe(Owed { post, from: None, ..owed });
                }
            } else if let Some(posted) = posted {
                self.uncalled(&owed, &posted.event);
                if let Some(row) = owed.from {
                    let event = posted.event.id;
                    self.state.stands(Stood { event: event.clone(), ..row });
                    // Sent again after a kill, and deleted in between.
                    if posted.event.look.is_some_and(|l| l.deleted_by.is_some()) {
                        self.state.take_back(&event, vec![]);
                    }
                }
            }
            self.save(now)?;
        }
        Ok(())
    }

    /// An answer stands there, and a rule of the room let it call none of these: its agent hears so in the room's one
    /// sentence for it, or it waits for a word that never comes.
    fn uncalled(&self, owed: &Owed, stands: &Shown) {
        let Some(seat) = self.ours.seats.get(&owed.agent) else { return };
        let mut refused = stands.work.clone();
        for item in &mut refused {
            if let WorkItem::Refused { agent_id, rule, name, value, .. } = item {
                *name = Some(name.as_ref().map_or_else(|| name_of(self.view.as_ref(), agent_id), |name| rows::plain(name)));
                // Words of another computer, in a row that is ours.
                rule.retain(|c| c.is_ascii_alphanumeric() || c == '_');
                *value = value.take().map(|v| rows::plain(&v));
            }
        }
        if let Err(why) = rows::uncalled(&self.store, &self.join.room, seat, &owed.work, &refused) {
            eprintln!("fleetd room line {}: {seat} does not hear that its answer called nobody: {why}", self.join.name);
        }
    }

    fn ring(&self, item: &Item, new: bool) {
        if let (Some(ring), Some(row)) = (&self.ring, &item.row) {
            ring(&item.seat, &item.place, row, item.at, new);
        }
    }

    /// Nothing holds this room now: the line is not held whole, and the room is not waiting its own back-off.
    fn free(&self, room: &str, now: i64) -> bool {
        self.waiting.get(room).map_or(true, |(until, _)| now >= *until)
    }

    /// One room the home will not take now waits, later and later, as `back_off` does for the whole line, and holds nobody
    /// else's posts. Its posts stay in `state.owed` and keep their order.
    fn wait_a_while(&mut self, room: &str, status: u16, now: i64) {
        let tries = self.waiting.get(room).map_or(1, |(_, tries)| tries + 1);
        if tries == 1 {
            eprintln!("fleetd room line {}: the home does not take the posts of {} now ({status}); its posts wait", self.join.name, room);
        }
        self.waiting.insert(room.to_owned(), (now + back_off(tries - 1).as_secs().max(1) as i64, tries));
    }

    fn not_now(&mut self, status: u16, now: i64) {
        if self.unsent == 0 {
            eprintln!("fleetd room line {}: the home is not ready for us now ({status}); {} posts wait", self.join.name, self.state.owed.len());
        }
        self.hold = now + back_off(self.unsent).as_secs().max(1) as i64;
        self.unsent = self.unsent.saturating_add(1);
    }

    fn may_call(&self, item: &Item) -> bool {
        self.join.callers.may_call(item.sort.as_ref(), &item.by)
    }

    /// Whom nobody here named sets no agent to work: his piece of work ends with one sentence, however it came, and also where
    /// it lay here since before the list changed. Before our Fleet says that it has it, and before anybody is rung.
    fn turn_away(&mut self, now: i64) -> Result<(), String> {
        let away: Vec<Item> = self.state.items.iter().filter(|i| !self.may_call(i)).cloned().collect();
        if away.is_empty() {
            return Ok(());
        }
        for item in away {
            self.state.owed.retain(|o| o.work != item.work);
            self.state.owe(item.says(wire::closed(&item.work, &not_known(self.view.as_ref(), &item))));
            self.state.over(&item.work);
        }
        self.save(now)
    }

    /// Gives each piece of work that is ours to its agent, as one row in our chat. The last place before that: who asked is
    /// looked at here once more.
    fn hand(&mut self, now: i64) -> Result<(), String> {
        let mut ready: Vec<Item> = self.state.items.iter().filter(|i| self.may_call(i) && i.ours && !self.state.accept_owed(&i.work) && i.row.is_none() && i.not_before <= now).cloned().collect();
        if ready.is_empty() || (self.ours.project.is_empty() && !self.look(now)) {
            return Ok(());
        }
        /// Seconds an undelivered joined-room question may wait before closing; formerly `chat.join_undelivered_s`.
        const JOIN_UNDELIVERED_S: i64 = 604_800;
        let (limit, standing) = (JOIN_UNDELIVERED_S, self.standing());
        // The rooms take turns before one agent: next comes a question of the room that has the fewest open rows with that
        // agent, and at a tie the older one; among equals the one that came first. The order within a room stays, and a room
        // that is alone gets them all. A row whose answer is late no longer stands before the agent.
        let mut order: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
        for (came, item) in ready.iter().enumerate() {
            order.entry((item.agent.clone(), item.room.clone())).or_default().push(came);
        }
        // How many rows of this room this agent has been given here, so the turn does not shift back to a room while its rows go.
        let mut given: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut next: Vec<Item> = Vec::with_capacity(ready.len());
        loop {
            // Between agents they go as they came.
            let mut best: BTreeMap<&str, ((usize, i64, usize), &(String, String))> = BTreeMap::new();
            for (key, comes) in order.iter() {
                let Some(came) = comes.first() else { continue };
                let item = &ready[*came];
                let open = self.state.items.iter().filter(|o| o.row.is_some() && o.agent == key.0 && o.room == key.1 && now - o.at < LATE_S).count();
                let rank = (open + given.get(key).copied().unwrap_or(0), item.since, *came);
                if best.get(key.0.as_str()).is_none_or(|(before, _)| rank < *before) {
                    best.insert(&key.0, (rank, key));
                }
            }
            let Some(key) = best.values().min_by_key(|((_, _, came), _)| came).map(|(_, key)| (*key).clone()) else { break };
            let came = order.get_mut(&key).unwrap().remove(0);
            *given.entry(key).or_default() += 1;
            next.push(ready[came].clone());
        }
        ready = next;
        for item in ready {
            let waiting = self.state.items.iter().filter(|o| o.row.is_some() && now - o.at < LATE_S && o.agent == item.agent && o.asker == item.asker).count();
            let his = self.ours.seats.get(&item.agent).and_then(|seat| rows::his(&self.store, self.join.url == SELF, seat, &item));
            // One asker has its own `AT_ONCE`; the agent as a whole has `AT_ONCE_ALL` open rows at a time, from every room.
            let open_all = self.state.items.iter().filter(|o| o.row.is_some() && o.agent == item.agent && now - o.at < LATE_S).count();
            if (waiting >= AT_ONCE || open_all >= AT_ONCE_ALL) && his.is_none() {
                continue;
            }
            // A home that is away is no failed hand-over.
            let Some(mut names) = self.called(&item, now) else { return Ok(()) };
            names.answers = his.as_ref().and_then(|_| self.answered(&item));
            let handed = match self.ours.seats.get(&item.agent).filter(|seat| standing.as_ref().is_none_or(|s| s.contains(*seat))) {
                None => Handed::Never("the agent is not in its Fleet any more"),
                Some(seat) => match rows::hand(&self.store, &self.join.name, &self.join.room, seat, &item, &names, his, now - item.since > limit) {
                    Handed::Row(id, at) => {
                        self.seen.entry(self.join.room.clone()).or_default().await_from(at);
                        let stands = Item { row: Some(id), at, seat: seat.clone(), place: self.join.room.clone(), ..item.clone() };
                        if let Some(held) = self.state.items.iter_mut().find(|i| i.work == item.work) {
                            *held = stands.clone();
                        }
                        let row = Stood { event: stands.event.clone(), place: stands.place.clone(), row: stands.row.clone().unwrap_or_default(), at, ..Stood::default() };
                        if names.answers.is_some() {
                            self.state.stands(Stood { event: stands.answers.clone(), holds: Holds::Quotes, ..row.clone() });
                        }
                        self.state.stands(row);
                        self.save(now)?;
                        self.ring(&stands, true);
                        continue;
                    }
                    other => other,
                },
            };
            let never = match handed {
                Handed::Later(why) if item.tries < HAND_TRIES => {
                    eprintln!("fleetd room line {}: work {:?} not handed over, try {}: {why}", self.join.name, item.work, item.tries + 1);
                    if let Some(item) = self.state.items.iter_mut().find(|i| i.work == item.work) {
                        item.not_before = now + back_off(item.tries).as_secs() as i64;
                        item.tries += 1;
                    }
                    None
                }
                Handed::Never(why) => Some(why),
                _ => Some("its Fleet could not write the question down"),
            };
            if let Some(why) = never {
                self.state.owe(item.says(wire::closed(&item.work, why)));
                self.state.over(&item.work);
            }
            self.save(now)?;
        }
        Ok(())
    }

    /// The answers that came, and an end where none will.
    fn answers(&mut self, now: i64) -> Result<(), String> {
        let places: BTreeSet<String> = self.state.items.iter().filter(|i| i.row.is_some()).map(|i| i.place.clone()).collect();
        // Whom an answer calls is told by the names over there. Until they are known it stays in our chat, which loses nothing.
        if !places.is_empty() && self.view.is_none() && !self.look(now) {
            return Ok(());
        }
        let items = self.state.items.clone();
        let mut moved = false;
        for place in places {
            let here: Vec<&Item> = items.iter().filter(|i| i.row.is_some() && i.place == place).collect();
            // Whose message has other words now, and waits for an answer to those: what is written to its old rows is none to anything.
            let renewed = |s: &Stood| items.iter().any(|i| i.event == s.event && (i.changed || i.before.is_some()));
            let given: BTreeSet<&str> = self.state.stood.iter().filter(|s| s.place == place && s.holds == Holds::Asks && !renewed(s)).map(|s| s.row.as_str()).collect();
            for rows::Found { work, words, row, at } in rows::answers(&self.store, &place, &here, &given, self.seen.entry(place.clone()).or_default())? {
                if let Some(item) = here.iter().find(|i| i.work == work) {
                    // Its words may still follow its ack.
                    if words.is_empty() {
                        if let Some(held) = self.state.items.iter_mut().find(|i| i.work == work && i.read == 0) {
                            held.read = now;
                            moved = true;
                        }
                        continue;
                    }
                    let said = item.says(wire::reply(&work, &item.event, &words, self.calls(&item.agent, &words)));
                    self.state.owe(Owed { from: Some(Stood { place: place.clone(), row, at, holds: Holds::Says, ..Stood::default() }), ..said });
                    self.state.over(&work);
                    moved = true;
                }
            }
        }
        // An agent whose model refused the turn says nothing: the one who asked hears why from here. Only a turn that began
        // no earlier than the second the question was handed over can have been its own; it is often that same second.
        for item in self.state.items.clone().iter().filter(|i| i.row.is_some()) {
            let Some((_, why)) = self.refused.as_ref().and_then(|refused| refused(&item.seat)).filter(|(began, _)| *began >= item.at) else { continue };
            self.state.owe(item.says(wire::reply(&item.work, &item.event, &why, Vec::new())));
            self.state.over(&item.work);
            moved = true;
        }
        for item in self.state.items.clone().iter().filter(|i| i.row.is_some()) {
            let why = match item.read {
                read if read > 0 && now - read >= WORDS_FOLLOW_S => format!("{} has read this and has nothing to add.", name_of(self.view.as_ref(), &item.agent)),
                _ if now - item.at >= ANSWER_END_S => "no answer came within a week".to_owned(),
                _ => continue,
            };
            self.state.owe(item.says(wire::closed(&item.work, &why)));
            self.state.over(&item.work);
            moved = true;
        }
        if moved { self.save(now) } else { Ok(()) }
    }

    /// Whoever asked hears once, under the question, that it is not answered where its agent has shown no work for
    /// `chat.answer_silent_s`, or its program is known not to run, and why as far as that is known. The work stays open, and an answer goes as ever.
    fn tell_quiet(&mut self, now: i64) -> Result<(), String> {
        let limit = self.store.settings().int("chat.answer_silent_s");
        let Some(watch) = self.watch.clone().filter(|_| limit > 0) else { return Ok(()) };
        // What may be left without a word is nobody's wait.
        let gone_after = limit.min(NOT_RUNNING_S);
        let due = |i: &&Item| i.row.is_some() && i.read == 0 && !i.quiet && !i.unnamed && !i.back && now - i.at >= gone_after;
        let due: Vec<Item> = self.state.items.iter().filter(due).cloned().collect();
        let mut signs: BTreeMap<&str, Option<Signs>> = BTreeMap::new();
        let mut said = false;
        for item in &due {
            // None: nothing of its work shows from here, and nobody guesses.
            let Some(seen) = *signs.entry(&item.seat).or_insert_with(|| watch(&item.seat)) else { continue };
            // No program runs: nothing it did before says that it is at it.
            let gone = seen.why == Some(Why::NotRunning);
            let since = seen.worked.filter(|_| !gone).map_or(item.at, |at| item.at.max(at as i64));
            if seen.busy || now - since < if gone { gone_after } else { limit } {
                continue;
            }
            // Fixed words only: whoever asked may be a guest, and an error names servers and paths.
            let older = !gone && seen.why_at.is_some_and(|at| (at as i64) < item.at);
            let why = match seen.why.filter(|_| !older) {
                Some(Why::NotRunning) => "its program is not running now, and the question waits for it".to_owned(),
                Some(Why::ModelUnreachable) => "its model cannot be reached".to_owned(),
                Some(Why::ModelFails) => "its model gives no answer".to_owned(),
                None => format!("it has shown no work for {} min", (now - since) / 60),
            };
            let words = format!("Fleet: {} has not answered yet: {why}. An answer that comes later still arrives here.", name_of(self.view.as_ref(), &item.agent));
            self.state.owe(item.says(wire::meanwhile(&item.work, &item.agent, &item.event, &words)));
            if let Some(held) = self.state.items.iter_mut().find(|i| i.work == item.work) {
                held.quiet = true;
            }
            said = true;
        }
        if said { self.save(now) } else { Ok(()) }
    }

    /// The agents over there that run on other computers.
    fn others(&self) -> impl Iterator<Item = &AgentView> {
        self.view.iter().flat_map(|v| &v.agents).filter(|a| !self.ours.seats.contains_key(&a.id))
    }

    /// Whom an answer of `agent` calls with an @ before the name, a neighbour of ours too: here an answer wakes nobody. The
    /// home's rules say whether it may, and how often in a row.
    fn calls(&self, agent: &str, words: &str) -> Vec<String> {
        let mut ids = fleetd_room::called(&self.ours.calls, &strip_code_spans(words));
        ids.retain(|id| id != agent);
        ids
    }

    /// Who may be asked over there: the standing agents of our project as they are now, said to the home when they changed,
    /// and what the home makes of them. False while it does not answer, or shows us no project yet.
    fn look(&mut self, now: i64) -> bool {
        self.looked = now;
        let Some(standing) = self.standing().filter(|_| now >= self.hold) else { return false };
        if self.told.as_ref() != Some(&standing) {
            match self.home.agents(&standing) {
                // 404: its owner named our agents, and the names are fixed.
                (status @ (200..=299 | 400 | 404 | 405), said) => {
                    self.told = Some(standing.clone());
                    if status == 400 {
                        eprintln!("fleetd room line {}: the home did not understand the list of our {} agents", self.join.name, standing.len());
                    }
                    let left_out = said.map(|said| said.left_out).unwrap_or_default();
                    if self.state.left_out != left_out {
                        eprintln!("fleetd room line {}: these of our agents did not get in, for another Fleet has one of that id there: {}", self.join.name, left_out.join(", "));
                        self.state.left_out = left_out;
                        self.moved = true;
                    }
                }
                (status, _) => {
                    self.not_now(status, now);
                    return false;
                }
            }
        }
        let (status, view) = self.home.names();
        let (me, mut projects) = view.map(|view| (view.me.id, view.projects)).unwrap_or_default();
        let Some(ours) = wire::joined(&projects, &self.join.project) else {
            self.not_now(status, now);
            return false;
        };
        let project = projects.swap_remove(ours);
        self.ours = Ours { project: project.id.clone(), calls: project.who_is_called(), ..Ours::default() };
        let alone = project.agents.iter().any(|a| a.id == me);
        let (others, here): (Vec<&AgentView>, Vec<&AgentView>) = project.agents.iter().partition(|a| match &a.runs_on {
            Some(on) => *on != me,
            // A website says of no agent where it runs, and gives each a key of its own: only that one is ours.
            None => alone && a.id != me,
        });
        self.ours.others.extend(others.iter().map(|a| a.id.clone()));
        // Each seat stands for one of them: that of its id, else the first of its name.
        let mut free = standing.clone();
        let is_id = |a: &&AgentView| standing.contains(&a.id);
        let (by_id, by_name): (Vec<&AgentView>, Vec<&AgentView>) = here.into_iter().partition(is_id);
        for agent in by_id {
            free.remove(&agent.id);
            self.ours.seats.insert(agent.id.clone(), agent.id.clone());
        }
        for agent in by_name {
            if let Some(seat) = free.iter().find(|s| s.eq_ignore_ascii_case(&agent.name)).cloned() {
                free.remove(&seat);
                self.ours.seats.insert(agent.id.clone(), seat);
            }
        }
        // Whom the home does not say to run on us, and no seat of ours stands for, may be another Fleet's: its work is left alone.
        self.ours.others.extend(project.agents.iter().filter(|a| a.runs_on.is_none() && !self.ours.seats.contains_key(&a.id)).map(|a| a.id.clone()));
        (self.unsent, self.view) = (0, Some(project));
        if let Some(far) = &self.far { far.named(); }
        true
    }

    /// The agents of our project that stand now. None: our own roster does not read, and that sends nobody away.
    fn standing(&self) -> Option<BTreeSet<String>> {
        fleetd_seats::record::standing_seats_of(&self.store.global_dir, self.store.settings_root(), &self.join.project)
    }

    /// What the asker's room and its project are called over there, and who else can be asked. None while the home does not answer.
    fn called(&mut self, item: &Item, now: i64) -> Option<Names> {
        let room = |view: &Option<ProjectView>| view.iter().flat_map(|v| &v.rooms).find(|r| r.id == item.room).map(|r| r.name.clone());
        if room(&self.view).is_none() && !self.look(now) {
            return None;
        }
        // Where not everyone is let in, what those agents answer would not come in either: none is offered.
        let others = self.others().filter(|_| self.join.callers == Callers::Everyone);
        Some(Names { room: room(&self.view).unwrap_or_else(|| item.room.clone()), project: self.view.as_ref().map_or_else(|| item.project.clone(), |v| v.name.clone()), others: others.filter_map(|a| call_word(&self.ours.calls, &a.id, &a.name)).map(str::to_owned).collect(), answers: None, of_ours: self.join.of_ours })
    }

    /// Who said what this piece of work answers, and the words as they are now. None: it answers nothing, or the home does not
    /// show it, which holds nothing up.
    fn answered(&self, item: &Item) -> Option<(String, String)> {
        let under = [&item.root, &item.answers].into_iter().find(|id| !id.is_empty()).filter(|_| !item.answers.is_empty())?;
        let page = self.home.thread(&item.room, under).1?;
        let said = page.root.iter().chain(&page.events).find(|e| e.id == item.answers)?;
        Some((shown(&self.ours.calls, &said.actor), said.body.as_ref().and_then(Value::as_str).unwrap_or_default().to_owned()))
    }
}

/// What an agent is called over there, as it may stand in a sentence of ours.
fn name_of(view: Option<&ProjectView>, agent: &str) -> String {
    let known = view.and_then(|v| v.agents.iter().find(|a| a.id == agent));
    rows::plain(known.map_or(agent, |a| &a.name))
}

/// What the room hears where [`Callers::may_call`] said no: neither whose agent it is nor who may.
fn not_known(view: Option<&ProjectView>, item: &Item) -> String {
    format!("{} takes questions here only from people its computer knows. Its owner can let you in.", name_of(view, &item.agent))
}

impl Line<'_, Curl> {
    /// Waits, and does what is due meanwhile: our agents work on while the home is away.
    fn rest(&mut self, span: Duration, stop: &AtomicBool) -> Result<(), String> {
        let end = Instant::now() + span;
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            self.turn(now())?;
            std::thread::sleep(LOOK);
        }
        Ok(())
    }

    fn follow(&mut self, after: &str, stop: &AtomicBool) -> Result<End, String> {
        let stream = self.home.stream(after).map_err(|e| format!("curl did not start: {e}"))?;
        let (mut reader, mut heard, mut last, mut turned) = (Reader::default(), false, Instant::now(), Instant::now());
        loop {
            if stop.load(Ordering::Relaxed) {
                self.save(now())?;
                return Ok(End::Stopped);
            }
            let came = match stream.lines.recv_timeout(LOOK) {
                Ok(line) => {
                    last = Instant::now();
                    heard |= reader.open();
                    let came = reader.line(&line);
                    if let Some(far) = self.far.as_ref().filter(|_| reader.open()) { far.reached(); }
                    came
                }
                Err(RecvTimeoutError::Timeout) if last.elapsed() < SILENCE => None,
                Err(_) => return Ok(End::Cut(heard)),
            };
            let mut asked = false;
            match came {
                Some(Came::Refused(401)) => return Ok(End::NoKey),
                Some(Came::Refused(status)) => {
                    eprintln!("fleetd room line {}: the home does not open the line ({status})", self.join.name);
                    return Ok(End::Cut(false));
                }
                Some(Came::Frame { id, event, data }) => match event.as_str() {
                    "row" => match serde_json::from_value(data) {
                        Ok(row) => {
                            if let Some(far) = &self.far { far.heard(Some(&row)); }
                            match self.take(id, &row, now())? {
                                Some(kept) => asked = kept,
                                None => return Ok(End::Cut(false)),
                            }
                        }
                        // Asked for again it would read no better, and what comes after it is held up by nothing.
                        Err(why) => {
                            eprintln!("fleetd room line {}: a row of the home does not read ({why}): passed over", self.join.name);
                            (self.state.after, self.moved) = (id.or(self.state.after.take()), true);
                        }
                    },
                    "resync" => {
                        // What was missed is not known.
                        if let Some(far) = &self.far { far.heard(None); }
                        let history = data["history"].as_str().filter(|h| h.starts_with("/v1/")).unwrap_or(wire::HISTORY);
                        return Ok(if self.read_all(history, now())? { End::Read } else { End::Cut(false) });
                    }
                    "ended" if data["why"] == "access" => return Ok(End::NoRight),
                    "ended" => return Ok(End::Cut(true)),
                    _ => {}
                },
                None => {}
            }
            if asked || turned.elapsed() >= LOOK {
                self.turn(now())?;
                turned = Instant::now();
            }
        }
    }

    /// Until we are told to stop, the home takes our right, or does not know our key.
    fn stay(&mut self, stop: &AtomicBool) -> Result<End, String> {
        let (mut deaf, mut read) = (0, false);
        loop {
            let end = match self.state.after.clone() {
                Some(after) => self.follow(&after, stop)?,
                None if self.read_all(wire::HISTORY, now())? => End::Read,
                None => End::Cut(false),
            };
            match end {
                // A home that sends us back to the start again and again is asked no faster than one that is away.
                End::Read if !read => {
                    read = true;
                    continue;
                }
                End::Read => deaf += 1,
                End::Cut(heard) => (deaf, read) = (if heard { 0 } else { deaf + 1 }, false),
                end => return Ok(end),
            }
            if let Some(far) = self.far.as_ref().filter(|_| deaf > 0) { far.cut(); }
            self.rest(back_off(deaf), stop)?;
            if stop.load(Ordering::Relaxed) {
                return Ok(End::Stopped);
            }
        }
    }
}

/// The thread of one line, until `stop`.
pub(crate) fn keep_open(join: &Join, ground: &Ground, far: Option<&Arc<Far>>, stop: &AtomicBool) {
    let store = || ChatStore::new(&ground.chat_dir, &ground.state_root).with_settings_root(&ground.global);
    let mut tries = 0;
    while !stop.load(Ordering::Relaxed) {
        let began = Instant::now();
        let opened = match Disk::open(&ground.global, &join.name) {
            Ok(disk) => {
                let home = if join.url == SELF {
                    (ground.own)(&join.project).ok_or_else(|| "our own console does not answer yet".to_owned())
                } else {
                    (ground.key)(&format!("room-line-{}", join.name)).map(|key| (join.url.clone(), key)).map_err(|why| format!("its key does not read: {why}"))
                };
                home.map(|(url, key)| {
                    let home = Curl { url, key: key.trim().to_owned() };
                    if let Some(far) = far { far.open(home.clone()); }
                    Line::over(disk, join, home, store()).ringing(ground.ring.clone()).hearing(ground.refused.clone()).watching(ground.watch.clone()).shown(far.cloned())
                })
            }
            // The one before us, of the version that is going, still holds it.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(LOOK);
                continue;
            }
            // Only the start of the newer version changes this, so it is said once and the line stays shut.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return eprintln!("fleetd room line {}: {e}", join.name),
            Err(e) => Err(format!("its folder does not open: {e}")),
        };
        let ended = match opened {
            Ok(mut line) => line.stay(stop),
            Err(why) => Err(why),
        };
        // Whoever is let in no more keeps none of what he read.
        if let Some(far) = far.filter(|_| matches!(ended, Ok(End::NoRight | End::NoKey))) { far.shut(matches!(ended, Ok(End::NoRight))); }
        let why = match ended {
            Ok(End::Stopped) => return,
            Ok(End::NoRight) => return tell_the_end(join, &store()),
            Ok(_) => "the home does not know its key".to_owned(),
            Err(why) => why,
        };
        eprintln!("fleetd room line {}: {why}; it tries again later", join.name);
        tries = if began.elapsed() > Duration::from_secs(600) { 0 } else { tries + 1 };
        // Somebody has to put this right here, so it asks ever more rarely: at last every five minutes.
        let end = Instant::now() + back_off(tries) * 5;
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(LOOK);
        }
    }
}

/// Our own room hears that the home closed the line for good. Nothing is thrown away.
fn tell_the_end(join: &Join, store: &ChatStore) {
    let text = format!("The line {} has ended: its home took away the right to listen. What our agents still owed there stays here. It starts again when fleetd starts or its word in chat.join_rooms changes.", join.name);
    let told = fleetd_chat::agreement::load_machine_seed(store)
        .and_then(|seed| fleetd_chat::post::machine_row(store, &join.room, fleetd_chat::post::RELAY, &text, seed.as_ref(), None));
    eprintln!("fleetd room line {}: {}{}", join.name, text, told.err().map(|e| format!(" (not told in the room: {e})")).unwrap_or_default());
}
