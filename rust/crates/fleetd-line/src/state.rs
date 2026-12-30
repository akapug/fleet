//! What one line keeps on disk: how far it has read, what our agents owe the room, and what still has to go out. One small
//! file, written whole, so a kill leaves the old one or the new one: the place it has read to never stands ahead of the work
//! it took from there.
//!
//! The file is not the only witness. The home knows which work was taken and ended, and our chat knows by its row what an
//! agent was given. So a damaged file reads as empty and costs one reading of the room, not a second question.

use crate::wire;
use fleetd_chat::address::strip_code_spans;
use fleetd_chat::post;
use fleetd_chat::shared_rooms::newer_files;
use fleetd_infra::roommark::Seen;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_room::wire::{PostBody, Shown};
use fleetd_room::{called, Actor, ActorSort, Calls, Kind, WorkItem};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

/// After this long an answer is late.
pub(crate) const LATE_S: i64 = 5 * 60;
/// So many rows of one asker stand before one agent at a time; the next one waits until one is answered, or late.
pub(crate) const AT_ONCE: usize = 3;
/// Work that is over is remembered this long, in items.
const REMEMBERED: usize = 1000;
/// So many rows are remembered with the message whose words they hold: about 2,000 questions with their answers.
const STANDING: usize = 4000;
pub const BIGGEST: u64 = 64 << 20;

/// One piece of work: a question to one of our agents, until its answer has been written down to go out.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Item {
    pub work: String,
    /// The event that asks.
    pub event: String,
    pub project: String,
    pub room: String,
    pub agent: String,
    pub asker: String,
    /// Who that is by the home's own word, for [`crate::Callers::may_call`]; none in a file of before.
    pub sort: Option<ActorSort>,
    pub by: String,
    pub asked: String,
    /// The event it answers, and the one whose thread it is in; empty for none.
    pub answers: String,
    pub root: String,
    /// The machine the question came from, when that machine's mark on it is good (`roommark`); else empty.
    pub machine: String,
    /// The home says that a person who is an owner or a member of the project asks.
    pub member: bool,
    /// It is what came of the agent's own question, and names nobody.
    pub back: bool,
    /// Its message has other words now, and the agent has answered the old ones.
    pub changed: bool,
    /// Its message got other words before an answer to the old ones went out, and none to them will: our row that asked with
    /// them, or the answer that did not go.
    pub before: Option<String>,
    /// So many times it got other words while the home kept it the same piece of work: each wording has a row of its own.
    pub wording: u32,
    /// It is a message in a thread that names nobody, and the home's rule took it to speak to this agent because he spoke
    /// last in that thread. It is not a question for him: it may be read and left with an ack and no words.
    pub unnamed: bool,
    /// The second it was asked, as the home says, or came to us.
    pub since: i64,
    /// The home has said that it is ours.
    pub ours: bool,
    /// Our room and the row in it that asks the agent, who it asks, and when it was written: from then on an answer is
    /// waited for.
    pub place: String,
    pub row: Option<String>,
    pub seat: String,
    pub at: i64,
    /// The second its agent was done with it without a word; 0 for not yet.
    pub read: i64,
    /// The room has heard that its agent shows no work: said once a question, in whatever words it has later.
    pub quiet: bool,
    /// Tries that did not become a row, and no try before this second.
    pub tries: u32,
    pub not_before: i64,
}

impl Item {
    /// It follows on something the agent had here before, so it may be read and need no word.
    pub(crate) fn follows(&self) -> bool {
        self.back || self.changed || self.unnamed
    }

    /// The same question in the words that its message has now. Other words are a new question to its agent, in a row that is
    /// still to be written; what the agent writes to the row of before is not an answer to this one.
    fn in_words(self, words: &str, machine: String) -> Item {
        if self.asked == words {
            return self;
        }
        Item { asked: words.into(), machine, before: self.row.or(self.before), wording: self.wording + 1, row: None, at: 0, read: 0, tries: 0, not_before: 0, ..self }
    }

    /// The owner's own row, that may ask several agents, and not one of ours for this agent alone.
    fn is_his(&self, row: &str) -> bool {
        post::home_row_id(&self.asker, &self.event).is_some_and(|his| his == row)
    }

    /// `post`, said about this piece of work.
    pub fn says(&self, post: PostBody) -> Owed {
        Owed { project: self.project.clone(), room: self.room.clone(), agent: self.agent.clone(), work: self.work.clone(), post, from: None }
    }
}

/// A post that goes to the home, in this order, until the home has answered it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Owed {
    pub project: String,
    pub room: String,
    pub agent: String,
    pub work: String,
    pub post: PostBody,
    /// The row of ours whose words these are; its message has no id before the home has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Stood>,
}

/// How a row of ours has the words of a message.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub enum Holds {
    /// The question that our agent was given.
    #[default]
    Asks,
    /// What our agent wrote, and what stands there is a copy of it.
    Says,
    /// A row of the owner's that shows what he answered there.
    Quotes,
}

/// A row in our chat that holds the words of `event`: when that message is deleted or changed over there, they go here too.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Stood {
    pub event: String,
    pub place: String,
    pub row: String,
    pub at: i64,
    pub holds: Holds,
    /// The words it has now, until the row has them; None: it is deleted, or the row asks nothing any more.
    pub words: Option<String>,
    /// Agents that still owed an answer to it at that moment.
    pub waits: Vec<String>,
}

/// Whom a home may ask over this line: the standing agents of one project of ours, by the id each has there.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ours {
    /// The one project over there.
    pub project: String,
    /// Id there, and seat here.
    pub seats: BTreeMap<String, String>,
    /// Agents that run on other Fleets.
    pub others: BTreeSet<String>,
    /// Whom an @word calls there.
    pub calls: Calls,
}

/// Who said it, for our agents: never an agent as if it were a person, or another agent.
pub fn shown(calls: &Calls, actor: &Actor) -> String {
    fleetd_room::shown(calls, &[], &actor.sort, &actor.id, &actor.name)
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct State {
    /// Whose room this is about.
    pub home: String,
    /// The home's own word for how far we have read.
    pub after: Option<String>,
    pub items: Vec<Item>,
    pub owed: VecDeque<Owed>,
    pub done: VecDeque<String>,
    /// Work that came of what an agent of ours asked, here or at another Fleet, by its id: what ends it may come back to ours.
    pub asked: VecDeque<String>,
    /// Agents of ours that the home did not let in, for another Fleet has one of that id there.
    pub left_out: Vec<String>,
    /// The rows that hold what a message there says, the newest last; and those whose message is deleted or has other words
    /// now, until the old ones are gone.
    pub stood: VecDeque<Stood>,
    pub gone: Vec<Stood>,
    /// The rules and the version of the Fleet that wrote the file last; [`Disk::write`] puts them there.
    pub core: u64,
    pub fleet: String,
    /// What a newer program wrote beside these, kept as it is.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

impl State {
    /// EVERY event that comes in passes here, and leaves what it asks of `ours`: the one place where a row of another
    /// computer enters. `seen` is what its mark says; words that were changed on the way reach no agent. -> whether it
    /// left something.
    pub fn keep(&mut self, event: &Shown, seen: &Seen, ours: &Ours, now: i64) -> bool {
        let mut kept = false;
        // Its writer ended this piece of work, by the word of its mark.
        let ended = event.work_id.as_ref().filter(|over| event.work.iter().any(|w| matches!(w, WorkItem::Closed { id, .. } if id == *over)));
        let of_ours = ended.is_some_and(|id| self.asked.contains(id));
        if event.project_id == ours.project && (of_ours || ours.seats.contains_key(&event.actor.id)) {
            for work in &event.work {
                if let WorkItem::Queued { id, .. } = work {
                    if !self.asked.contains(id) {
                        self.asked.push_back(id.clone());
                        kept = true;
                    }
                }
            }
            while self.asked.len() > REMEMBERED {
                self.asked.pop_front();
            }
        }
        // What is asked anew before what ends by it: the old words may still be with their agent.
        let (anew, rest): (Vec<&WorkItem>, Vec<&WorkItem>) = event.work.iter().filter(|_| event.project_id == ours.project).partition(|w| matches!(w, WorkItem::Queued { .. }));
        for work in anew.into_iter().chain(rest) {
            let (WorkItem::Queued { id, agent_id } | WorkItem::Accepted { id, agent_id } | WorkItem::Closed { id, agent_id }) = work else { continue };
            if ours.others.contains(agent_id) || self.done.contains(id) {
                continue;
            }
            let held = self.items.iter_mut().find(|i| i.work == *id);
            match (work, held) {
                (WorkItem::Queued { .. }, None) => {
                    // An answer to a question of the agent's own is work too, and may carry only a choice.
                    let words = event.body.as_ref().and_then(|b| b.as_str()).filter(|b| !b.is_empty());
                    // New words ask for the message they change, and the answer stands under that.
                    let asks = event.target.as_ref().filter(|_| event.kind == Kind::Edit).unwrap_or(&event.id);
                    let item = Item {
                        work: id.clone(), agent: agent_id.clone(), asked: words.or(event.choice.as_deref()).unwrap_or_default().into(), event: asks.clone(),
                        changed: *asks != event.id && self.done.contains(&format!("w-{asks}-{agent_id}")),
                        project: event.project_id.clone(), room: event.room_id.clone().unwrap_or_default(), asker: shown(&ours.calls, &event.actor),
                        sort: Some(event.actor.sort.clone()), by: event.actor.id.clone(),
                        member: event.member && event.actor.sort == ActorSort::Person, answers: event.reply_to.clone().unwrap_or_default(), root: event.root.clone().unwrap_or_default(),
                        since: now.min((event.at / 1000) as i64), ..Item::default()
                    };
                    // The home says who is called; a good mark says whom its writer called.
                    let named = event.mentions.as_ref().is_some_and(|m| m.contains(agent_id));
                    let back = of_ours && !named;
                    let machine = match seen {
                        Seen::Altered { .. } => Err("this arrived changed and was not handed on"),
                        Seen::Unaltered { .. } if !named && !back => Err("its writer did not call this agent, so it was not handed on"),
                        // Nobody else would ever answer it, and the asker would wait for good.
                        _ if !ours.seats.contains_key(agent_id) => Err("its Fleet has no agent of that name in this project"),
                        Seen::Unaltered { machine, .. } => Ok(machine.clone()),
                        Seen::Unknown => Ok(String::new()),
                    };
                    // A message in a thread that names nobody may be the home's rule taking a person's words to this agent
                    // because he spoke last in that thread. Then the words mean nobody in particular, and may be read and
                    // left with an ack. A message that does call this agent by its words stays a question.
                    let said = event.body.as_ref().and_then(Value::as_str).unwrap_or_default();
                    let speaks = event.kind == Kind::Message
                        && event.root.as_ref().is_some_and(|root| !root.is_empty())
                        && event.mentions.as_ref().is_some_and(|named| !named.iter().any(|id| id == agent_id))
                        && !called(&ours.calls, &strip_code_spans(said)).iter().any(|id| id == agent_id);
                    let item = Item { machine: machine.clone().unwrap_or_default(), back, unnamed: speaks, ..item };
                    if let Err(why) = machine {
                        self.owe(item.says(wire::closed(&item.work, why)));
                        self.over(&item.work);
                        kept = true;
                        continue;
                    }
                    // One question of a message stands before an agent at a time: the newer words take the place of the older.
                    let mut item = item;
                    if let Some(at) = self.items.iter().position(|i| i.event == item.event && i.agent == item.agent) {
                        let old = self.items.remove(at);
                        self.owed.retain(|o| o.work != old.work);
                        self.over(&old.work);
                        let unnamed = old.unnamed && !called(&ours.calls, &strip_code_spans(said)).iter().any(|id| id == agent_id);
                        let old = old.in_words(&item.asked, item.machine);
                        // Its row has the name of its own piece of work.
                        item = Item { work: item.work, since: item.since, sort: item.sort, by: item.by, member: item.member, ours: false, wording: 0, unnamed, ..old };
                    } else if let Some(at) = self.owed.iter().position(|o| o.agent == item.agent && o.from.is_some() && o.post.said.reply_to.as_ref() == Some(&item.event)) {
                        // The old words are answered, and that did not get there in time.
                        item = Item { changed: false, before: self.owed.remove(at).and_then(|o| o.from).map(|from| from.row), ..item };
                    }
                    // Who asks more than an agent gets at once is told that this one waits. An agent is not told: it cannot stop.
                    let before = self.items.iter().filter(|i| i.agent == item.agent && i.asker == item.asker && (i.row.is_none() || now - i.at < LATE_S)).count();
                    let tell = before >= AT_ONCE && matches!(event.actor.sort, ActorSort::Person | ActorSort::Guest);
                    self.owe(item.says(wire::accept(&item.work, if tell { before } else { 0 })));
                    self.items.push(item);
                }
                (WorkItem::Closed { .. }, Some(_)) => {
                    self.owed.retain(|o| o.work != *id);
                    self.over(id);
                }
                _ => continue,
            }
            kept = true;
        }
        kept
    }

    /// Whether something here has the words of the message `event`.
    pub fn holds(&self, event: &str) -> bool {
        self.items.iter().any(|i| i.event == event) || self.stood.iter().any(|s| s.event == event)
    }

    /// The message `event` has these words now: they are what an agent that did not answer it yet will read, in a row of their
    /// own, and they take the place of the old ones in every row. A row that waited for an answer to the old ones asks
    /// nothing any more. `maybe` are rows that a kill may have kept from being noted.
    pub fn reword(&mut self, event: &str, words: &str, seen: &Seen, maybe: Vec<Stood>) {
        if matches!(seen, Seen::Altered { .. }) {
            return self.hold_back(event, maybe, |_| "this arrived changed and was not handed on".into());
        }
        let machine = if let Seen::Unaltered { machine, .. } = seen { machine.clone() } else { String::new() };
        self.items = std::mem::take(&mut self.items).into_iter().map(|i| if i.event == event { i.in_words(words, machine.clone()) } else { i }).collect();
        let rows: Vec<Stood> = self.stood.iter().filter(|s| s.event == event).cloned().chain(maybe).collect();
        for row in rows {
            let asks_no_more = self.items.iter().any(|i| i.event == event && i.before.as_ref() == Some(&row.row) && !i.is_his(&row.row))
                || self.gone.iter().any(|g| g.row == row.row && g.holds == Holds::Asks && g.words.is_none());
            self.to_change(Stood { words: (!asks_no_more).then(|| words.into()), ..row }, &[]);
        }
    }

    /// The words that the message `event` has now are for no agent here: what stood of it goes from every row, and who waits
    /// for an answer hears `why`. `maybe` as in [`State::reword`].
    pub fn hold_back(&mut self, event: &str, maybe: Vec<Stood>, why: impl Fn(&Item) -> String) {
        let asked: Vec<Item> = self.items.iter().filter(|i| i.event == event).cloned().collect();
        self.take_back(event, maybe);
        for item in asked {
            self.owe(item.says(wire::closed(&item.work, &why(&item))));
        }
    }

    /// Whether an agent here has the message `event` as a question, or is to get it.
    pub fn asks(&self, event: &str) -> bool {
        self.items.iter().any(|i| i.event == event) || self.stood.iter().any(|s| s.event == event && s.holds == Holds::Asks)
    }

    /// The last word on a row is the one that counts.
    fn to_change(&mut self, row: Stood, waits: &[(String, String)]) {
        self.gone.retain(|g| (&g.row, g.holds) != (&row.row, row.holds));
        let waits = waits.iter().filter(|(asks, _)| row.holds == Holds::Asks && *asks == row.row).map(|(_, seat)| seat.clone()).collect();
        self.gone.push(Stood { waits, ..row });
    }

    /// A row stands that has the words of a message there: one of the owner's may ask several.
    pub fn stands(&mut self, row: Stood) {
        if !self.stood.contains(&row) {
            self.stood.push_back(row);
        }
        while self.stood.len() > STANDING {
            self.stood.pop_front();
        }
    }

    /// The message `event` is deleted there: nobody owes it anything, and its words go from every row. `maybe` as in
    /// [`State::reword`]. -> whether there was anything of it here.
    pub fn take_back(&mut self, event: &str, maybe: Vec<Stood>) -> bool {
        let (gone, stood): (VecDeque<Stood>, VecDeque<Stood>) = std::mem::take(&mut self.stood).into_iter().chain(maybe).partition(|s| s.event == event);
        self.stood = stood;
        let ended: Vec<Item> = self.items.iter().filter(|i| i.event == event).cloned().collect();
        let had = !(gone.is_empty() && ended.is_empty());
        // Also whose newer words are not in a row yet: it is still at work on the old ones.
        let waits: Vec<(String, String)> = ended.iter().filter_map(|i| Some((i.row.clone().or(i.before.clone())?, i.seat.clone()))).collect();
        for row in gone {
            self.to_change(row, &waits);
        }
        for item in ended {
            self.owed.retain(|o| o.work != item.work);
            self.over(&item.work);
        }
        had
    }

    /// Whether our own `accept` post for `work` is still waiting to be answered by the home.
    pub fn accept_owed(&self, work: &str) -> bool {
        self.owed.iter().any(|o| o.work == work && o.post.said.state.as_deref() == Some(wire::ACCEPTED))
    }

    /// EVERY post that goes out is written down here first: the one place where our words leave.
    pub fn owe(&mut self, owed: Owed) {
        self.owed.push_back(owed);
    }

    /// This piece of work is over; it never comes back.
    pub fn over(&mut self, work: &str) {
        self.items.retain(|i| i.work != work);
        if !self.done.iter().any(|d| d == work) {
            self.done.push_back(work.to_owned());
        }
        while self.done.len() > REMEMBERED {
            self.done.pop_front();
        }
    }
}

/// The file, held by one line at a time.
pub struct Disk {
    path: PathBuf,
    _one: LockGuard,
}

impl Disk {
    /// WouldBlock: another line of this name still runs, as at a change of version. InvalidData: a newer Fleet keeps the
    /// file under rules this program does not have, and the words say so; nothing of it is touched.
    pub fn open(global: &Path, name: &str) -> std::io::Result<Disk> {
        let dir = global.join(".state").join("room-line");
        create_private_dirs(&dir)?;
        let _one = LockGuard::try_exclusive(&dir.join(format!("{name}.lock")))?;
        let path = dir.join(format!("{name}.json"));
        if let Some(why) = read_no_follow(&path, BIGGEST, false).ok().and_then(|(bytes, _)| newer_files(&bytes, "/core")) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, why));
        }
        Ok(Disk { path, _one })
    }

    /// Absent, damaged and unreadable all read as empty. A damaged one is put aside, so it can be looked at.
    pub fn read(&self) -> State {
        let read = read_no_follow(&self.path, BIGGEST, false).map(|(bytes, _)| serde_json::from_slice(&bytes));
        match read {
            Ok(Ok(state)) => state,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            bad => {
                let aside = self.path.with_extension("damaged");
                let _ = std::fs::rename(&self.path, &aside);
                let why = match bad { Ok(Err(e)) => e.to_string(), Err(e) => e.to_string(), _ => String::new() };
                eprintln!("fleetd room line: its state did not read ({why}); put aside as {}, and the room is read again", aside.display());
                State::default()
            }
        }
    }

    /// The next line of this name reads the room again from its start; what is owed there stays.
    /// -> whether there was anything of an earlier line here.
    pub fn read_anew(&self) -> Result<bool, String> {
        let mut state = self.read();
        if state.after.take().is_some() {
            self.write(&state)?;
        }
        Ok(State { core: 0, fleet: String::new(), ..state } != State::default())
    }

    /// A damaged file put aside may hold words that are to go.
    pub fn drop_aside(&self) {
        let _ = std::fs::remove_file(self.path.with_extension("damaged"));
    }

    /// Nothing of the line is left.
    pub fn forget(self) -> std::io::Result<()> {
        let _ = std::fs::remove_file(self.path.with_extension(crate::far::READ));
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn write(&self, state: &State) -> Result<(), String> {
        let kept = State { core: fleetd_room::CORE, fleet: env!("CARGO_PKG_VERSION").to_owned(), ..state.clone() };
        let bytes = serde_json::to_vec(&kept).map_err(|e| e.to_string())?;
        replace_atomic(&self.path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("its state was not written: {e}"))
    }
}

/// Whether the line of this name has read its room; then those of our agents that the home did not let in.
pub fn has_read(global: &Path, name: &str) -> Option<Vec<String>> {
    let (bytes, _) = read_no_follow(&global.join(".state/room-line").join(format!("{name}.json")), BIGGEST, false).ok()?;
    let state: State = serde_json::from_slice(&bytes).ok()?;
    state.after.map(|_| state.left_out)
}
