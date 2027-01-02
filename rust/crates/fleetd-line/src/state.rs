//! What one line keeps on disk: how far it has read, what our agents owe the room, and what still has to go out. One small
//! file, written whole, so a kill leaves the old one or the new one: the place it has read to never stands ahead of the work
//! it took from there.
//!
//! The file is not the only witness. The home knows which work was taken and ended, and our chat knows by its row what an
//! agent was given. So a damaged file reads as empty and costs one reading of the room, not a second question.

use crate::{wire, Join};
use fleetd_chat::address::strip_code_spans;
use fleetd_chat::post;
use fleetd_chat::shared_rooms::newer_files;
use fleetd_infra::roommark::Seen;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_room::wire::{PostBody, Shown};
use fleetd_room::{called, Actor, ActorSort, By, Calls, Kind, WorkItem};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

pub(crate) use fleetd_infra::outside::LATE_S;
/// So many rows of one asker stand before one agent at a time; the next one waits until one is answered, or late.
pub(crate) const AT_ONCE: usize = 3;
/// Work that is over is remembered this long, in items.
const REMEMBERED: usize = 1000;
/// So many rows are remembered with the message whose words they hold: about 2,000 questions with their answers.
const STANDING: usize = 4000;
pub const BIGGEST: u64 = 64 << 20;

/// Whose voice the words of an [`Item`] are, as the home says it of the row that brought them: words that were changed have that
/// of their change. What is not said, here or in a file of before, is a guest's.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Voice {
    /// A person's, who was an owner or a member of the project when he wrote.
    pub member: bool,
    /// He typed it, signed in on that home's page or as himself in a linked chat; no program sent it with his key.
    pub typed: bool,
    pub via: String,
    /// It is a message, and was written with these words. A choice pressed on a card, a sign, a pin and a change are none.
    pub first: bool,
    /// What he is in the project when the row is handed to us, and what its members may ask its agents for.
    pub role: Option<String>,
    pub may_ask: Option<String>,
}

impl Voice {
    pub fn of(event: &Shown) -> Voice {
        // The row of a message has the words of its last change, and not who changed them, nor how.
        let changed = event.kind != Kind::Edit && event.look.as_ref().is_some_and(|l| l.edited_at.is_some());
        Voice {
            member: event.member && event.actor.sort == ActorSort::Person,
            typed: event.origin.by == By::Typed && !changed,
            via: event.origin.via.clone(),
            first: event.kind == Kind::Message && !changed,
            role: event.role.clone(),
            may_ask: event.may_ask.clone(),
        }
    }

    /// Whether the home lets him ask the project's agents for work: it says so in one word, and he typed it himself. A home that
    /// says no role (the rooms a Fleet keeps itself, which also call what an owner writes on his own page a key's) has that word
    /// not either: where it is the project's `own` ([`crate::OwnHome`]) its members may, or he would be a guest in his own box.
    pub fn may_ask(&self, own: bool) -> bool {
        self.member && match self.role {
            None => own && self.may_ask.is_none(),
            Some(_) => self.typed && self.may_ask.as_deref() == Some("work"),
        }
    }
}

/// Evidence for a fresh check, not permission. The signed body lives only in Item::asked,
/// so changing the queued words invalidates the mark and forgetting them leaves no copy.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Inbound {
    pub seat: String,
    pub event: Shown,
}

impl Inbound {
    fn of(event: &Shown, work: &str, seat: &str) -> Box<Self> {
        let mut proof = event.clone();
        proof.body = None;
        proof.rest.clear();
        proof.look = None;
        proof.cards.clear();
        proof.work.retain(|w| matches!(w, WorkItem::Queued { id, .. } if id == work)
            || matches!(w, WorkItem::Closed { id, .. } if Some(id) == event.work_id.as_ref()));
        Box::new(Self { seat: seat.into(), event: proof })
    }
}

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
    /// Who that is by the home's own word, for [`crate::Callers`]; none in a file of before.
    pub sort: Option<ActorSort>,
    pub by: String,
    pub asked: String,
    /// The event it answers, and the one whose thread it is in; empty for none.
    pub answers: String,
    pub root: String,
    /// The machine the question came from, when that machine's mark on it is good (`roommark`); else empty.
    pub machine: String,
    /// Only for work received after an implicit SELF move.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) inbound: Option<Box<Inbound>>,
    #[serde(flatten)]
    pub voice: Voice,
    /// It is what came of the agent's own question, and names nobody.
    pub back: bool,
    /// Its message has other words now, and the agent has answered the old ones.
    pub changed: bool,
    /// Its message got other words before an answer to the old ones went out, and none to them will: our row that asked with
    /// them, or the answer that did not go.
    pub before: Option<String>,
    /// So many times it got other words while the home kept it the same piece of work: each wording has a row of its own.
    pub wording: u32,
    /// `PROJECT/WORK` as they were when its row was first named, where the line has followed its room since; else empty.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub keyed: String,
    /// Only this already handed row can finish under the owner-only list made by the SELF move.
    /// Neither a different wording nor a new question gets that row and its original work key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keeper_reply: Option<(String, String)>,
    /// It is a message in a thread that names nobody, and the home's rule took it to speak to this agent because he spoke
    /// last in that thread. It is not a question for him: it may be read and left with an ack and no words.
    pub unnamed: bool,
    /// Discord's Reply button supplied the mention. Unlike an unnamed thread turn, this still expects an
    /// answer unless the agent explicitly finishes this row; never borrow an answer to an earlier row.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub discord_reply: bool,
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
    /// Its row waits for its turn, and that hangs on his home's word: the second of its last clear yes (`waiting`).
    pub let_in: Option<i64>,
    /// Its row says that the owner of this Fleet typed it there himself; what that is worth hangs on his home's word once the row
    /// has opened a turn (`waiting`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub typed_there: bool,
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
    fn in_words(self, words: &str, machine: String, voice: Voice) -> Item {
        if self.asked == words {
            return self;
        }
        Item { inbound: None, discord_reply: false, asked: words.into(), machine, voice, before: self.row.or(self.before), wording: self.wording + 1, row: None, at: 0, read: 0, tries: 0, not_before: 0, ..self }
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

/// A question whose work is over. What its agent still writes to it goes out too, for a day.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Answered {
    /// Without the words that asked.
    pub item: Item,
    /// The rows of ours whose words went out.
    pub rows: Vec<String>,
    /// The second its work was over.
    pub at: i64,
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

/// For how long a home let us in, as it said when it knew our key last.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stay {
    #[default]
    ForGood,
    /// Until a time that it keeps.
    Visit,
    /// The visit is over, and our own room has heard it.
    Over,
}
impl Stay {
    fn is_for_good(&self) -> bool { *self == Stay::ForGood }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct State {
    /// Whose room this is about.
    pub home: String,
    /// The home's own word for how far we have read.
    pub after: Option<String>,
    /// Last successful project view, also for the post door while the home is away.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_ends_after_hours: Option<u32>,
    pub items: Vec<Item>,
    pub owed: VecDeque<Owed>,
    pub done: VecDeque<String>,
    #[serde(skip_serializing_if = "VecDeque::is_empty")]
    pub answered: VecDeque<Answered>,
    /// Work that came of what an agent of ours asked, here or at another Fleet, by its id: what ends it may come back to ours.
    pub asked: VecDeque<String>,
    /// Agents of ours that the home did not let in, for another Fleet has one of that id there.
    pub left_out: Vec<String>,
    /// The home took our list of agents (a 2xx of `/v1/fleet/agents`): its key is a whole Fleet's, though its view may
    /// show the key's own name among agents. A website's one agent's key answers 404/405 and stays false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub took_list: bool,
    /// The project that our key opened there last: that home's id for it, and its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opens: Option<(String, String)>,
    /// Whose key that home says ours is: the account of the person who made it, as it said last, and the mark of the key it said it
    /// of ([`crate::Home::key_mark`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_by: Option<(String, String)>,
    /// What the home calls us, as it said last.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub me: String,
    /// Where the line stood before it followed its room ([`crate::follow`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub came: Option<crate::follow::Before>,
    /// Whether we are there for a time.
    #[serde(default, skip_serializing_if = "Stay::is_for_good")]
    pub stay: Stay,
    /// The rows that hold what a message there says, the newest last; and those whose message is deleted or has other words
    /// now, until the old ones are gone.
    pub stood: VecDeque<Stood>,
    pub gone: Vec<Stood>,
    /// The owner's cards that stand there.
    #[serde(default, skip_serializing_if = "crate::cards::Kept::none")]
    pub cards: crate::cards::Kept,
    /// What of the lead's headline went ([`crate::notes`]).
    #[serde(default, skip_serializing_if = "crate::notes::Note::none")]
    pub note: crate::notes::Note,
    /// What of the lead's daily morning note went ([`crate::notes`]).
    #[serde(default, skip_serializing_if = "crate::notes::Morning::none")]
    pub morning: crate::notes::Morning,
    /// The rooms of that project, id and name, as the home showed them last, for [`crate::say`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub rooms: BTreeMap<String, String>,
    /// Whom an @ calls there, as the home showed it last, for [`crate::say`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub calls: Calls,
    /// Last roster's own agent ids and local seats, even when a closed keeper no longer lists the project.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub seats: BTreeMap<String, String>,
    /// Of those rooms the ones that not everybody reads, and who does: nobody where the home has put one away.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub closed: BTreeMap<String, Vec<String>>,
    /// The home took our right away or did not know our key, and has not shown us its project since.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shut: bool,
    /// The rules and the version of the Fleet that wrote the file last; [`Disk::write`] puts them there.
    pub core: u64,
    pub fleet: String,
    /// What a newer program wrote beside these, kept as it is.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

impl State {
    /// Only a home from before the rule needs a local clock.
    pub fn local_limit_s(&self) -> Option<i64> {
        self.call_ends_after_hours.is_none().then_some(7 * 24 * 3600)
    }

    /// EVERY event that comes in passes here, and leaves what it asks of `ours`: the one place where a row of another
    /// computer enters. `seen` is what its mark says; words that were changed on the way reach no agent. -> whether it
    /// left something.
    pub fn keep(&mut self, event: &Shown, seen: &Seen, ours: &Ours, now: i64, inbound: &BTreeSet<String>) -> bool {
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
        let is_closing = event.work.iter().any(|w| matches!(w, WorkItem::Closed { .. }));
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
                        voice: Voice::of(event), answers: event.reply_to.clone().unwrap_or_default(), root: event.root.clone().unwrap_or_default(),
                        since: now.min((event.at / 1000) as i64), ..Item::default()
                    };
                    // The home says who is called; a good mark says whom its writer called.
                    let named = event.mentions.as_ref().is_some_and(|m| m.contains(agent_id));
                    let back = of_ours && !named;
                    let mut no_seat = false;
                    let machine = match seen {
                        Seen::Altered { .. } => Err("this arrived changed and was not handed on"),
                        Seen::Unaltered { .. } if !named && !back => Err("its writer did not call this agent, so it was not handed on"),
                        // Nobody else would ever answer it, and the asker would wait for good.
                        _ if !ours.seats.contains_key(agent_id) => {
                            no_seat = true;
                            Err("its Fleet has no agent of that name in this project")
                        }
                        // A message can call several of our agents. A refusal for one must
                        // not withdraw the same message from a different, permitted seat.
                        Seen::Unaltered { .. } if !inbound.is_empty() && !inbound.contains(agent_id) =>
                            Err("its writer may not call this agent in this room"),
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
                    // A linked person's Discord Reply routes to the author even outside a thread. Only the
                    // gateway's single mention can be implicit; a typed address still asks for words.
                    let discord_reply = item.voice.first && item.voice.member && item.voice.typed && item.voice.via == "discord"
                        && !item.answers.is_empty() && named && event.mentions.as_ref().is_some_and(|m| m.len() == 1)
                        && !said.trim().is_empty() && !strip_code_spans(said).contains('@');
                    let item = Item { machine: machine.clone().unwrap_or_default(), back, unnamed: speaks, discord_reply, ..item };
                    if let Err(why) = machine {
                        if !(is_closing && (event.kind == Kind::Work || (no_seat && !named))) {
                            self.owe(item.says(wire::closed(&item.work, why)));
                        }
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
                        let old = old.in_words(&item.asked, item.machine, item.voice.clone());
                        // Its row has the name of its own piece of work.
                        item = Item { inbound: None, work: item.work, keyed: item.keyed, since: item.since, sort: item.sort, by: item.by, voice: item.voice, ours: false, wording: 0, unnamed, ..old };
                    } else if let Some(at) = self.owed.iter().position(|o| o.agent == item.agent && o.from.is_some() && o.post.said.reply_to.as_ref() == Some(&item.event)) {
                        // The old words are answered, and that did not get there in time.
                        item = Item { changed: false, before: self.owed.remove(at).and_then(|o| o.from).map(|from| from.row), ..item };
                    }
                    if inbound.contains(agent_id) && item.wording == 0 && item.row.is_none() && item.keyed.is_empty() {
                        item.inbound = ours.seats.get(agent_id).map(|seat| Inbound::of(event, id, seat));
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
    /// nothing any more. `voice` is that of the new words. `maybe` are rows that a kill may have kept from being noted.
    pub fn reword(&mut self, event: &str, words: &str, seen: &Seen, voice: &Voice, maybe: Vec<Stood>) {
        if matches!(seen, Seen::Altered { .. }) {
            return self.hold_back(event, maybe, |_| "this arrived changed and was not handed on".into());
        }
        let machine = if let Seen::Unaltered { machine, .. } = seen { machine.clone() } else { String::new() };
        self.answered.retain(|a| a.item.event != event);
        self.items = std::mem::take(&mut self.items).into_iter().map(|i| if i.event == event { i.in_words(words, machine.clone(), voice.clone()) } else { i }).collect();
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

    /// The row of `work` asks nothing any more, and the question waits for another one.
    pub fn wait_again(&mut self, work: &str) {
        let Some(item) = self.items.iter_mut().find(|i| i.work == work) else { return };
        let row = item.row.take();
        *item = Item { at: 0, read: 0, let_in: None, typed_there: false, wording: item.wording + 1, not_before: 0, ..item.clone() };
        let (gone, stood) = std::mem::take(&mut self.stood).into_iter().partition(|s| Some(&s.row) == row.as_ref());
        self.stood = stood;
        for row in gone { self.to_change(row, &[]); }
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
        self.answered.retain(|a| a.item.event != event);
        let ended: Vec<Item> = self.items.iter().filter(|i| i.event == event).cloned().collect();
        let had = !(gone.is_empty() && ended.is_empty());
        // Also whose newer words are not in a row yet: it is still at work on the old ones. Not whose turn did not come yet.
        let waits: Vec<(String, String)> = ended.iter().filter(|i| i.let_in.is_none()).filter_map(|i| Some((i.row.clone().or(i.before.clone())?, i.seat.clone()))).collect();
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

    /// The same, after the words of `rows` or a word of ours: what the agent writes to the question later goes out as well.
    pub fn answered(&mut self, work: &str, rows: Vec<String>, now: i64) {
        if let Some(item) = self.items.iter().find(|i| i.work == work) {
            self.answered.push_back(Answered { item: Item { asked: String::new(), inbound: None, ..item.clone() }, rows, at: now });
        }
        while self.answered.len() > REMEMBERED {
            self.answered.pop_front();
        }
        self.over(work);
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

    /// Where the post door leaves what our agents say first ([`crate::say`]).
    pub fn said_dir(&self) -> PathBuf {
        self.path.with_extension("say")
    }

    /// A damaged file put aside may hold words that are to go.
    pub fn drop_aside(&self) {
        let _ = std::fs::remove_file(self.path.with_extension("damaged"));
    }

    /// Nothing of the line is left.
    pub fn forget(self) -> std::io::Result<()> {
        let _ = std::fs::remove_file(self.path.with_extension(crate::far::READ));
        let _ = std::fs::remove_dir_all(self.said_dir());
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

/// Whether the line of this name has read its room; then those of our agents that the home did not let in, and whether
/// the home took our list of them.
pub fn has_read(global: &Path, name: &str) -> Option<(Vec<String>, bool)> {
    let state = written(global, name)?;
    state.after.map(|_| (state.left_out, state.took_list))
}

/// The agents of ours the home last said it would not let in, read or not: a Fleet's home that lets none in shows no
/// project, so [`has_read`] never answers there.
pub fn left_out(global: &Path, name: &str) -> Vec<String> {
    written(global, name).map(|state| state.left_out).unwrap_or_default()
}

/// The project that the key of this line opened at its home: its id there as that home writes it, and its name there as it may
/// stand in a sentence of ours. None: the line has not reached this address yet, or it was another one that it reached.
pub fn opened(global: &Path, join: &Join) -> Option<(String, String)> {
    let (id, name) = opened_state(global, join)?.opens?;
    Some((id, crate::rows::plain(&name)))
}

fn opened_state(global: &Path, join: &Join) -> Option<State> {
    // Until the move is complete the vault and the state may name different homes.
    if global.join(".state/room-line").join(format!("{}.moving.json", join.name)).try_exists().unwrap_or(true) { return None; }
    written(global, &join.name).filter(|s| s.home == join.url && s.opens.as_ref().is_some_and(|(id, _)| !id.is_empty()))
}

/// The full candidate to check against [`crate::OWNER_WRITES_THERE`], not consent, and the project name to show.
/// Take the home, project and maker from one snapshot even if the key changes while the page is being read.
pub fn writes_as(global: &Path, join: &Join) -> Option<(String, String)> {
    let state = opened_state(global, join)?;
    let (project, name) = state.opens?;
    let (who, key) = state.made_by?;
    Some((join.writes_there(&project, &who, &key)?, crate::rows::plain(&name)))
}

/// The owner's cards that stand at the home of this line now, by their ids here, as the line wrote it down last.
pub fn standing_cards(global: &Path, join: &Join) -> BTreeMap<String, crate::Stands> {
    written(global, &join.name).filter(|state| state.home == join.url).map(|state| state.cards.standing()).unwrap_or_default()
}

/// The computers the keeper of the line's old home vouched for when it moved, by their names there. None: this line did not
/// move to the home it has now, into `project`, so what that home says of old names counts for nothing.
pub fn vouched(global: &Path, join: &Join, project: &str) -> Option<BTreeMap<String, String>> {
    let came = written(global, &join.name).filter(|state| state.home == join.url)?.came?;
    (!came.from.is_empty() && came.from != join.url && came.new_project == project).then_some(came.computers)
}

pub(crate) fn written(global: &Path, name: &str) -> Option<State> {
    let (bytes, _) = read_no_follow(&global.join(".state/room-line").join(format!("{name}.json")), BIGGEST, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}
