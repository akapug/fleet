//! What a project holds, what is asked of it, and what comes back.

use crate::rules::number_of;
use crate::{CarriedBy, Move, Moved, Moving};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// The version of these rules, written into every row, and the oldest a client may still speak. Raised only when an older
/// program would decide something wrongly, because a raised number shuts rooms on every step back, on a public home too.
pub const CORE: u64 = 2;
/// Projects that never opt into call restrictions stay writable by core 1.
pub(crate) const BASE_CORE: u64 = 1;
pub const OLDEST: u64 = 1;
/// The id this home's own Fleet stands under in its rooms; its agents win over outside Fleets on collision.
pub const LOCAL_FLEET_ID: &str = "local";

// ---- who speaks

/// Who a proven key says is calling. The home's door makes it; nothing of it is read from a request's body.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Caller {
    pub id: String,
    pub name: String,
    pub sort: Sort,
    pub by: By,
    pub via: Via,
    /// The outside name behind it: a Fleet's id, or a channel's name for the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// A Fleet that is here for a time, by the key it was let in with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit: Option<Visit>,
}

/// Another Fleet that is here for a time. On its [`Caller`] it says what that Fleet may; on each of its agents
/// ([`Agent::visit`]) it says to everybody else in which rooms they stand, and until when.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Visit {
    /// These rooms and no others.
    pub rooms: Vec<String>,
    /// The number of the last row before it came: it reads what came after.
    pub after: u64,
    /// When it is over (ms).
    pub until: u64,
    /// Its agents may call those of others here; else they answer who calls them.
    #[serde(default, deserialize_with = "only_true", skip_serializing_if = "std::ops::Not::not")]
    pub may_call: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    Person,
    /// Somebody from outside, let into single rooms by name.
    Guest,
    /// Another Fleet, speaking for its agents.
    Fleet,
    /// The platform itself: it says something in a room of the whole project, and reads nothing.
    Service,
}

/// Typed by a person, or sent with a key by a program.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum By {
    Typed,
    Key,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(into = "String", from = "String")]
pub enum Via {
    Page,
    Api,
    Fleet,
    /// A linked outside service, by its name ("discord"). In a row it is "channel:discord", so that a service that calls
    /// itself "page" does not read back as [`Via::Page`].
    Channel(String),
}

impl From<Via> for String {
    fn from(via: Via) -> String {
        match via {
            Via::Page => "page".to_owned(),
            Via::Api => "api".to_owned(),
            Via::Fleet => "fleet".to_owned(),
            Via::Channel(name) => format!("channel:{name}"),
        }
    }
}

impl From<String> for Via {
    fn from(word: String) -> Via {
        match (word.as_str(), word.strip_prefix("channel:")) {
            ("page", _) => Via::Page,
            ("api", _) => Via::Api,
            ("fleet", _) => Via::Fleet,
            (_, Some(name)) => Via::Channel(name.to_owned()),
            (_, None) => Via::Channel(word),
        }
    }
}

/// A caller's place in the project, asked again at every decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Owner,
    Member,
    /// Reads, and writes nothing.
    Viewer,
    Guest,
    Fleet,
    /// Writes messages, and reads nothing.
    Service,
}

// ---- a project

/// What a project is made of, as its home's own books say it. It stands whole in the project's first row.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Setup {
    pub id: String,
    pub name: String,
    pub audience: Audience,
    pub rooms: Part<Vec<Room>>,
    /// An id stands here once, whatever Fleet the agent runs on.
    pub agents: Part<Vec<Agent>>,
    /// Guest id to the rooms opened to him.
    pub guests: Part<BTreeMap<String, Vec<String>>>,
}

/// One part of a [`Setup`]. A word for it whose `version` is not above the one held changes nothing, so it may come
/// twice or late.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Part<T> {
    pub version: u64,
    pub list: T,
}

/// What a project holds now. `work` and `cards` keep only what is still open.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Project {
    #[serde(flatten)]
    pub setup: Setup,
    /// Goes up by one with every change; a commit names the one it was decided on.
    pub rev: u64,
    /// The newest rules this project was decided under.
    pub core: u64,
    pub rules: RuleSet,
    #[serde(default)]
    pub work: BTreeMap<String, Work>,
    /// Imported questions with no proven follower yet. Not work and confer no access.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub waiting: BTreeMap<String, Waiting>,
    #[serde(default)]
    pub cards: BTreeMap<String, Card>,
    /// Something was said in a room, or carried in: no move comes in any more.
    #[serde(default)]
    pub talked: bool,
    /// A move that stands open: the project takes no other writing.
    #[serde(default)]
    pub moving: Option<Moving>,
    #[serde(default)]
    pub given_up: BTreeSet<String>,
    /// Two agents of a room to the calls between them in the last hour, whoever called: the number of each row, and when
    /// (ms). A person who speaks there empties them. Keys beginning `other:` instead hold
    /// per-agent (count, UTC reset ms) pairs for the day and week, across rooms.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub calls: BTreeMap<String, Vec<(u64, u64)>>,
    /// A room and an agent to until when (ms) that agent is quiet there.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub quiet: BTreeMap<String, u64>,
    /// Opening row id to advisory question. Results never enter the rule book.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub votes: BTreeMap<String, Vote>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Vote {
    pub n: u64,
    pub room_id: String,
    pub body: String,
    pub choices: Vec<String>,
    pub until: u64,
    pub mode: DecisionMode,
    pub opener: String,
    pub eligible: BTreeSet<String>,
    /// Person id to the index of their last choice.
    pub ballots: BTreeMap<String, usize>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct VoteView {
    pub vote_id: String,
    pub room_id: String,
    pub body: String,
    pub choices: Vec<String>,
    pub until: u64,
    pub mode: DecisionMode,
    pub eligible: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decider: Option<String>,
    pub can_vote: bool,
    /// In the order of `choices`.
    pub counts: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mine: Option<String>,
    pub status: VoteStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner: Option<String>,
    /// Who chose what, each person's last choice: ballots are visible in the room.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ballots: Vec<VoteBallot>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct VoteBallot {
    pub by: String,
    pub choice: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VoteStatus {
    Open,
    Winner,
    Tie,
    NoVotes,
    NoConsensus,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DecisionMode {
    One,
    Majority,
    Unanimous,
}

/// The four words a meld turn may carry (`Said::meld`). Any other word is shown as `"says"`.
pub const MELD_WORDS: [&str; 4] = ["in", "says", "agrees", "stops"];

/// A meld room's own header: its question and the agent ids taking part.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Meld {
    pub question: String,
    pub parties: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Room {
    pub id: String,
    pub name: String,
    /// A private talk: the ids of the people, guests and agents in it; none for the whole project. Nobody else reads it
    /// or hears of it, the project's owners neither. An agent's id is no person's id, so one list does for both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
    /// A meld room mirrored from a Fleet: its question and the agent ids taking part; none for an ordinary room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meld: Option<Meld>,
}

/// Each word that stands for an agent, in small letters, and the id it calls; None is a person's word.
pub type Calls = BTreeMap<String, Option<String>>;

/// `fleet_id` is the Fleet it runs on. `runs_on` and `paid_by` are plain words shown on what it says.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub fleet_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_by: Option<String>,
    /// It reads by itself what is answered to it, so an answer is no work for it ([`WorkItem::Told`]). The home says so
    /// of an agent that runs on no Fleet: a Fleet's agent hears an answer by that work alone.
    #[serde(default, deserialize_with = "only_true", skip_serializing_if = "std::ops::Not::not")]
    pub reads_answers: bool,
    /// Its Fleet is here for a time; none for one that belongs here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit: Option<Visit>,
}

/// The team that may read. `version` as in [`Part`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Audience {
    pub version: u64,
    pub team_id: String,
    pub owners: Vec<String>,
    pub members: Vec<String>,
    /// They read and write nothing.
    #[serde(default)]
    pub viewers: Vec<String>,
}

/// A question held until a roster proves the Fleet that owes it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Waiting {
    pub n: u64,
    pub message: String,
    pub room_id: String,
    pub agent_id: String,
    /// Only the question's own agent author, never an address from the pending row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asker: Option<String>,
}

/// One piece of work an agent owes, from row `n` on, until its Fleet replies or closes it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Work {
    pub n: u64,
    /// The id of the row that asked for it.
    pub message: String,
    pub room_id: String,
    pub agent_id: String,
    pub fleet_id: String,
    /// Its Fleet has it on its own disk.
    pub accepted: bool,
    /// When it was asked for, or accepted (ms); 0 on work from before this stood with it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub at: u64,
    /// How many agents called one another in a row up to this: 0 when a person called, or answered a card.
    #[serde(default)]
    pub steps: u32,
    /// The agents that wait for what comes of this, the nearest last. Each is told once, and that takes it off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub back: Vec<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A question that still waits for its answer; row `n` shows it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Card {
    pub n: u64,
    pub room_id: String,
    pub revision: u64,
    pub choices: Vec<String>,
    pub asker: Asker,
}

/// `actor` is the agent when a Fleet asked, else the same as `id`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Asker {
    pub sort: Sort,
    pub id: String,
    pub actor: String,
}

// ---- a project's own rules

/// One rule a project's owner may set. A new rule is one line here and the place that asks for it.
pub struct Rule {
    pub name: &'static str,
    pub allowed: Allowed,
    pub default: &'static str,
}

pub enum Allowed {
    Callers,
    OtherCalls,
    Words(&'static [&'static str]),
    /// 0 to this, written in digits.
    UpTo(u32),
}

impl Allowed {
    pub(crate) fn holds(&self, value: &str) -> bool {
        match self {
            Allowed::Callers => matches!(value, "everyone" | "members" | "owner" | "admins" | "nobody") || named_people(value).is_some(),
            Allowed::OtherCalls => value == "none" || ceiling(value).is_some(),
            Allowed::Words(words) => words.contains(&value),
            Allowed::UpTo(most) => value
                .parse()
                .is_ok_and(|n: u32| n <= *most && n.to_string() == value),
        }
    }
}

/// The home supplies these facts with each snapshot, never from the message or a display name.
/// Missing facts confer neither admin rights nor an exemption from the ceiling.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct CallContext {
    #[serde(default)]
    pub admins: BTreeSet<String>,
    #[serde(default)]
    pub agent_owners: BTreeMap<String, String>,
    /// Agents that work for their owner alone: his word calls one, and that of his other agents. With no owner, nobody's.
    #[serde(default)]
    pub personal: BTreeSet<String>,
}

pub fn named_people(value: &str) -> Option<Vec<String>> {
    let ids: Vec<String> = serde_json::from_str(value.strip_prefix("named:")?).ok()?;
    (!ids.is_empty() && ids.iter().all(|id| !id.trim().is_empty())).then_some(ids)
}

pub(crate) fn ceiling(value: &str) -> Option<(&str, u32)> {
    let (period, digits) = value.split_once(':')?;
    let n = digits.parse::<u32>().ok()?;
    (matches!(period, "day" | "week") && n > 0 && n.to_string() == digits).then_some((period, n))
}

/// Whose mention of an agent is a call, one word for every room of the project. Each word: `everyone` — whoever may
/// write in the room, a guest too; `members` — owners and members, and the Fleets that speak for them, guests not;
/// `owner` — the owners alone; `nobody` — no person and no agent (an answer to an agent's card still reaches that
/// agent); `admins` — owners and admins; `named:` followed by a JSON array of person ids — only those people.
/// A viewer writes nothing under any word.
pub const WHO_MAY_CALL: Rule = Rule {
    name: "who_may_call",
    allowed: Allowed::Callers,
    default: "members",
};
/// `day:N` or `week:N` calls to each agent by others together. UTC weeks start Monday.
pub const OTHER_CALLS: Rule = Rule {
    name: "other_calls",
    allowed: Allowed::OtherCalls,
    default: "none",
};
/// How often agents may call one another before a person has to speak again (an answer that comes back to its asker is no call): in one chain of work and answers, and between
/// the same two within an hour, whoever calls. After an hour they may go on without a person.
pub const AGENT_CALLS_IN_A_ROW: Rule = Rule {
    name: "agent_calls_in_a_row",
    allowed: Allowed::UpTo(20),
    default: "6",
};
/// Whom a person's words in a thread call when they name nobody: `last_agent` — the agent that spoke last in it before him,
/// and nobody when that was a person; `named_only` — nobody.
pub const THREAD_REPLY: Rule = Rule {
    name: "thread_reply",
    allowed: Allowed::Words(&["last_agent", "named_only"]),
    default: "last_agent",
};
/// How many hours a call waits for its answer, from when it was asked or accepted. Then it is over, with a row that says so
/// and calls nobody ([`Op::EndOldWork`]). 0: it waits for good.
pub const CALL_ENDS_AFTER_HOURS: Rule = Rule {
    name: "call_ends_after_hours",
    allowed: Allowed::UpTo(8760),
    default: "168",
};
/// A vote takes this rule at opening. No result changes a rule or starts work.
pub const TEAM_DECISION: Rule = Rule {
    name: "team_decision",
    allowed: Allowed::Words(&["one", "majority", "unanimous"]),
    default: "one",
};
pub const RULES: &[Rule] = &[WHO_MAY_CALL, OTHER_CALLS, AGENT_CALLS_IN_A_ROW, THREAD_REPLY, CALL_ENDS_AFTER_HOURS, TEAM_DECISION];

/// What the owner set; a rule not named here holds its default.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RuleSet {
    pub revision: u64,
    #[serde(default)]
    pub values: BTreeMap<String, String>,
}

impl RuleSet {
    pub(crate) fn call_ends_after_hours(&self) -> u32 {
        self.value(&CALL_ENDS_AFTER_HOURS).parse().unwrap_or(0)
    }

    pub fn value(&self, rule: &Rule) -> &str {
        self.values
            .get(rule.name)
            .map_or(rule.default, String::as_str)
    }
}

// ---- a row

/// One committed row. The home stores it as it is, under its number, its [`Scope`] and its words. What newer rules put on
/// it that these do not know stays in `rest`, here and in its parts: kept and shown, never judged.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// The running number in the project, from 1.
    pub n: u64,
    pub id: String,
    pub project_id: String,
    /// None for a row about the whole project: its start, its setup, its rules.
    pub room_id: Option<String>,
    pub actor: Actor,
    pub origin: Origin,
    /// Milliseconds, for people only; `n` gives the order.
    pub at: u64,
    pub decided_by: DecidedBy,
    pub said: Said,
    #[serde(default)]
    pub adds: Adds,
    pub kept: Kept,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// The home's alone, never shown.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Kept {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Change::is_empty")]
    pub change: Change,
    /// The numbers of the rows it speaks of ([`Said::target`], [`Adds::root`]) whose id does not say its own;
    /// [`Entry::target`] and [`Entry::root`] read them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub numbers: BTreeMap<String, u64>,
    /// Of a carried row: what of the file the row does not say itself, for the way back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried: Option<Value>,
    /// The words this row is found by ([`Key::Word`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<String>,
}

impl Entry {
    /// The number of the message this row is about.
    pub fn target(&self) -> Option<u64> {
        self.number(&self.said.target)
    }
    /// The number of the message whose thread this row is in; the home finds a thread's rows by it.
    pub fn root(&self) -> Option<u64> {
        self.number(&self.adds.root)
    }
    /// The numbers of the messages whose look it may change, its own among them: [`fold_message`](crate::fold_message).
    pub fn touches(&self) -> impl Iterator<Item = u64> {
        [Some(self.n), self.target(), self.root()]
            .into_iter()
            .flatten()
    }
    fn number(&self, id: &Option<String>) -> Option<u64> {
        let id = id.as_deref()?;
        self.kept.numbers.get(id).copied().or(number_of(id))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Actor {
    pub id: String,
    pub name: String,
    pub sort: ActorSort,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActorSort {
    Person,
    Agent,
    Guest,
    Service,
    /// Another Fleet by itself, where none of its agents speaks: it says which ones it has.
    Fleet,
    #[serde(untagged)]
    Other(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Origin {
    pub by: By,
    pub via: Via,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

/// Under which version of these rules, and which revision of the project's own.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DecidedBy {
    pub core: u64,
    pub rules: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Message,
    /// A question: words, choices, a revision.
    Card,
    /// Decides a card.
    Answer,
    /// A Fleet takes or closes a piece of work.
    Work,
    /// New words for a message, or none; a sign under it; its place at the top. The message is `target`.
    Edit,
    Delete,
    React,
    Pin,
    /// An agent is quiet in a room for a time, or no more: `agent_id`, and `until` (ms, 0 for now) beside it.
    Quiet,
    Vote,
    Ballot,
    /// The five below are rows about the project; nobody posts them.
    Begin,
    /// Its rooms, agents or guests changed.
    Setup,
    /// A step of a move from another home.
    Carried,
    Rule,
    Member,
    Moved,
    /// Written by newer rules than these: kept, shown and otherwise skipped.
    #[serde(untagged)]
    Other(String),
}

/// The caller's own words, all kinds in one form. The same request id with the same words is the same row.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Said {
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// This answer leaves the room's feed and is read with its root.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thread: bool,
    /// Agent ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<String>>,
    /// The revision of the card this answers or revises.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Which agent of a Fleet speaks, when no `work_id` says it; of a mute, which agent is quiet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The message an edit, a delete, a sign or a pin is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign: Option<String>,
    /// Set the sign or the pin, or take it away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    /// What a message carries beside its words: objects shown back as they came and never judged, at most 10, and 32 KB
    /// together.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Map<String, Value>>,
    /// One of `"in"`, `"says"`, `"agrees"`, `"stops"` on a meld turn; missing on ordinary words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meld: Option<String>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// What a Fleet may say of its work.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkState {
    Accepted,
    Closed,
}

/// What stands on a row beside the caller's words; it wins over a word of the same name.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Adds {
    /// The id of the message whose thread this row is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Fact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work: Vec<WorkItem>,
    /// Ids of cards that are over without an answer, because their room or their asker is gone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<String>,
    /// Why the project's setup changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_by: Option<String>,
    /// The row came from another home: when and by whom. It was not typed here, and it is no news: a home rings nobody
    /// for it, and a Fleet does only what stands in [`Adds::work`], which on such a row is what was still owed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried: Option<CarriedBy>,
    /// Carried as it came, at most 2 KB, never judged. No part of the words, so a repeat under a new mark is a repeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<Mark>,
    /// One of the project's owners or members wrote it, by the project's own list at that moment. Nobody says it of himself,
    /// and of a guest, an agent or a row that moved in it is not said. A Fleet whose own project this is may take him for one
    /// of its own people.
    #[serde(default, deserialize_with = "only_true", skip_serializing_if = "std::ops::Not::not")]
    pub member: bool,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// Every other word than `true` says nothing, and is no reason to lose the row.
pub(crate) fn only_true<'de, D: serde::Deserializer<'de>>(from: D) -> Result<bool, D::Error> {
    Ok(Value::deserialize(from)? == Value::Bool(true))
}

pub type Mark = Map<String, Value>;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkItem {
    Queued {
        id: String,
        agent_id: String,
    },
    Accepted {
        id: String,
        agent_id: String,
    },
    Closed {
        id: String,
        agent_id: String,
    },
    /// The answer to what this agent asked: it reads it by itself, and nothing is owed.
    Told {
        agent_id: String,
    },
    /// The project's rule did not let this caller call.
    Refused {
        agent_id: String,
        rule: String,
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// What the rule said then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        /// When the same call may go (ms), if no person speaks before; of a mute, when it ends.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
    },
    /// Written by newer rules than these.
    #[serde(untagged)]
    Other(Value),
}

impl WorkItem {
    /// What a caller is told whose call a rule refused; none for every other item. `when` writes a time (ms) as its reader's
    /// own clock has it.
    pub fn not_called(&self, when: impl Fn(u64) -> String) -> Option<String> {
        let WorkItem::Refused { agent_id, rule, name, value, until, .. } = self else {
            return None;
        };
        let name = name.as_ref().unwrap_or(agent_id);
        if rule == "quiet" {
            return until.map(|until| quiet_here(name, until, when));
        }
        let why = match (rule.as_str(), value.as_deref()) {
            ("who_may_call", Some("owner")) => "only the project's owner may call an agent here".into(),
            ("who_may_call", Some("members")) => {
                "only the project's own people and agents may call an agent here".into()
            }
            ("who_may_call", Some("admins")) => "only project owners and admins may call an agent here".into(),
            ("who_may_call", Some("named")) => "only people named by the project owner may call an agent here".into(),
            ("other_calls", Some(value)) => match (ceiling(value), until) {
                (Some((period, n)), Some(at)) => {
                    let calls = if n == 1 { "call" } else { "calls" };
                    format!("others have used the limit of {n} {calls} per {period}. Try again at {}", when(*at))
                }
                _ => "the project's call limit is invalid".into(),
            },
            ("who_may_call", _) => "this caller may not call an agent here".into(),
            ("personal", _) => "it works for its owner alone".into(),
            ("visit", _) => "a visitor answers here and calls no agent of its hosts".into(),
            ("agent_calls_in_a_row", Some("0")) => "agents may not call one another here".into(),
            ("agent_calls_in_a_row", times) => {
                let times = match times {
                    Some("1") => "once".to_owned(),
                    Some(n) => format!("{n} times in a row"),
                    None => "too often".to_owned(),
                };
                let or = until.map(|at| format!(", or wait until {}", minute(at, &when)));
                format!("agents have called one another {times} here. A person has to speak first{}", or.unwrap_or_default())
            }
            (other, _) => format!("the project's rule {other} does not let it"),
        };
        Some(format!("{name} was not called: {why}."))
    }
}

/// The first full minute at which a wait is over, as `when` writes it.
fn minute(at: u64, when: impl Fn(u64) -> String) -> String {
    when(at.div_ceil(60_000) * 60_000)
}

/// What is said of a quiet agent, to who calls it and to itself.
pub(crate) fn quiet_here(name: &str, until: u64, when: impl Fn(u64) -> String) -> String {
    format!("{name} is quiet here until {}.", minute(until, when))
}

/// The body of a row about the project.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum Fact {
    Rule {
        rule: String,
        from: String,
        to: String,
        reason: String,
        revision: u64,
    },
    Team(TeamChange),
    /// Written by newer rules than these.
    Other(Value),
}

/// Why the audience is another one.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
pub enum TeamChange {
    Member {
        team_id: String,
        person_id: String,
        on: bool,
    },
    /// The project went to another team: `from` and `to` are team ids. Its guests are out.
    Moved { from: String, to: String },
}

/// How a message looks now, after what later rows did to it; [`fold_message`](crate::fold_message) over those rows gives it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Look {
    /// The words it has now, when they were changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<u64>,
    /// Who the current edit names. An empty list explicitly replaces the original mentions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentions: Option<Vec<String>>,
    /// Who took it away. Its words are shown to nobody from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<u64>,
    /// Sign to the ids of those who set it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reactions: BTreeMap<String, Vec<String>>,
    /// The thread under it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies: Option<Replies>,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Replies {
    pub count: u64,
    pub last_at: u64,
    /// The last 5 who answered, the newest last.
    pub by: Vec<String>,
}

/// What a row changes in the project. An open thing set to none is over.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Change {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub begin: Option<Setup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<Audience>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Part<Vec<Room>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Part<Vec<Agent>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guests: Option<Part<BTreeMap<String, Vec<String>>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<RuleSet>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub work: BTreeMap<String, Option<Work>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub waiting: BTreeMap<String, Option<Waiting>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cards: BTreeMap<String, Option<Card>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub calls: BTreeMap<String, Option<Vec<(u64, u64)>>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub quiet: BTreeMap<String, Option<u64>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub votes: BTreeMap<String, Option<Vote>>,
    /// Question and choice index; the row's actor supplies the person id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ballot: Option<(String, usize)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub talked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving: Option<Moving>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moving_over: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub given_up: Option<String>,
}

impl Change {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Change::default()
    }
}

// ---- the one call

/// One thing asked of one project. `now` (ms) and `fresh` (random, new for each request) are the home's.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Request {
    pub caller: Caller,
    pub op: Op,
    pub now: u64,
    pub fresh: String,
}

/// `Begin` and `Setup` are the home's own acts, never read from another program's request.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    /// The project's first row. Asked again it changes nothing.
    Begin(Setup),
    Setup(NewSetup),
    /// The home's own act too: one Fleet's agents, and nobody else's.
    Agents(OwnAgents),
    Home,
    /// One page of a room, newest page first; without a room all a Fleet may read, for a Fleet alone.
    Page {
        room: Option<String>,
        /// The room's feed: answers in threads are left out.
        #[serde(default)]
        feed: bool,
        page: Page,
    },
    /// One page of the thread under this message, newest page first.
    Thread {
        room: String,
        root: String,
        page: Page,
    },
    /// What an open line gets after number `after`; without a room all a Fleet or a person may read, guests not.
    Pull {
        room: Option<String>,
        after: u64,
    },
    Post {
        room: String,
        request_id: String,
        post: Post,
        /// An object of at most 2 KB, see [`Adds::mark`].
        mark: Option<Mark>,
    },
    /// The caller has read this room up to that number. The home keeps it, and only upward; it makes no row.
    Read {
        room: String,
        up_to: u64,
    },
    /// Kept nowhere: the answer says who may get it.
    Signal {
        room: String,
        what: Signal,
    },
    Move(Move),
    /// The home's own act, by its clock: ends what waited longer than [`CALL_ENDS_AFTER_HOURS`], for one room in one row.
    /// It asks again until it hears [`Answer::Same`].
    EndOldWork,
    RuleBook(Page),
    SetRule {
        request_id: String,
        rule: String,
        value: String,
        reason: String,
    },
}

/// `list` is all that stand on this Fleet from now on, or with `more` those beside the ones it has. An id that
/// another Fleet's agent has, in whatever letters, is left out unless `strict`, which refuses the whole change. It is put
/// together where it is decided, so of two at the same moment none is lost.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OwnAgents {
    pub fleet_id: String,
    pub list: Vec<Agent>,
    #[serde(default)]
    pub more: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict: bool,
    pub reason: String,
}

/// Something that is true only just now.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    Typing,
    Here,
}

/// What a caller may post.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Post {
    Message {
        body: String,
        /// Agent ids.
        mentions: Vec<String>,
        reply_to: Option<String>,
        /// It answers in the thread of `reply_to`. An answer to one that is in a thread is in that thread anyway.
        #[serde(default)]
        thread: bool,
        /// See [`Said::attachments`].
        #[serde(default)]
        attachments: Vec<Map<String, Value>>,
        /// See [`Said::meld`].
        #[serde(default)]
        meld: Option<String>,
        from: Speaker,
    },
    /// A question, or with `revises` a new wording of one; that without choices ends it, and `body` says why.
    Card {
        body: String,
        choices: Vec<String>,
        revises: Option<CardAt>,
        reply_to: Option<String>,
        from: Speaker,
    },
    Answer {
        card: CardAt,
        choice: String,
        body: Option<String>,
    },
    Work {
        work_id: String,
        state: WorkState,
        body: Option<String>,
        reply_to: Option<String>,
    },
    /// `target` is a message of the same room, here and below.
    Edit {
        target: String,
        body: String,
        mentions: Vec<String>,
        from: Speaker,
    },
    Delete {
        target: String,
        from: Speaker,
    },
    React {
        target: String,
        sign: String,
        on: bool,
        from: Speaker,
    },
    Pin {
        target: String,
        on: bool,
        from: Speaker,
    },
    /// A public, advisory question, identified by the opening row's id.
    Vote {
        body: String,
        choices: Vec<String>,
        until: u64,
    },
    Ballot {
        vote_id: String,
        choice: String,
    },
    /// An owner's or a member's: the agent says nothing new in this room until then (ms); 0 ends it.
    Quiet {
        agent_id: String,
        until: u64,
    },
}

/// Which of a Fleet's agents speaks: the one this work is for, else the one named, else its only one. Empty for a person.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Speaker {
    pub work_id: Option<String>,
    pub agent_id: Option<String>,
}

/// One revision of a card.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CardAt {
    pub card_id: String,
    pub revision: u64,
}

/// Some parts of a project are other ones now. Work and cards that lose their room or their agent end in the same row,
/// and then `reason` is owed. A move to another team puts the guests out.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct NewSetup {
    /// The home's current follower Fleet ids, attested only alongside this agent roster.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follower_fleets: Vec<String>,
    pub audience: Option<(Audience, TeamChange)>,
    pub rooms: Option<Part<Vec<Room>>>,
    pub agents: Option<Part<Vec<Agent>>>,
    pub guests: Option<Part<BTreeMap<String, Vec<String>>>>,
    pub reason: Option<String>,
}

/// `limit` none is 50. A later page of one walk carries where the last one ended and the head of the first.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub limit: Option<u64>,
    pub from: Option<Turn>,
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Turn {
    pub before: u64,
    pub head: u64,
}

/// One consistent look at a project.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Snapshot {
    /// None when there is no such project here.
    pub project: Option<Project>,
    /// The number of its last row, 0 for none.
    pub head: u64,
    /// Rows up to this number may be gone: a line that stands before it starts again. The home's own fact, like `head`,
    /// and no part of the project; 0 for a home that keeps every row.
    pub floor: u64,
    /// Answers `Need::keys`, with none for a key that no row has.
    pub found: BTreeMap<Key, Option<Entry>>,
    /// Answers `Need::range`.
    pub rows: Option<Vec<Entry>>,
    /// By their numbers, the looks of all rows in `found` and `rows` and of the messages those are about
    /// ([`Entry::target`]), of each that has one.
    pub looks: BTreeMap<u64, Look>,
}

/// Finds one row. As text a number is "#12".
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(into = "String", from = "String")]
pub enum Key {
    Number(u64),
    /// The row that was committed with this among its [`Kept::words`]; there is at most one.
    Word(String),
}

impl From<Key> for String {
    fn from(key: Key) -> String {
        match key {
            Key::Number(n) => format!("#{n}"),
            Key::Word(word) => word,
        }
    }
}
impl From<String> for Key {
    fn from(text: String) -> Key {
        match text.strip_prefix('#').and_then(|n| n.parse().ok()) {
            Some(n) => Key::Number(n),
            None => Key::Word(text),
        }
    }
}

/// What the home loads before it asks again.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Need {
    pub keys: Vec<Key>,
    pub range: Option<Range>,
}

/// Rows of `scope` with `after < n < before`, at most `limit`, from the highest number down when `back`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Range {
    pub scope: Scope,
    pub after: u64,
    pub before: u64,
    pub limit: u64,
    pub back: bool,
}

/// Which rows: one room's; those of these rooms and those of no room; or those that changed the project's rules.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Room(String),
    /// One room's without those in a thread ([`Entry::root`]).
    Feed(String),
    /// Those in the thread under the message with this number.
    Thread {
        room: String,
        root: u64,
    },
    Rooms(Vec<String>),
    Rules,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Load this into the same snapshot and ask again.
    Load(Need),
    /// Write this; once it stands, its row is the answer.
    Write(Box<Commit>),
    /// Nothing to write.
    Say(Answer),
}

/// Written in one step, or not at all, and only while the project still stands at `head` and `rev`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Commit {
    pub head: u64,
    /// 0 when there was no project yet.
    pub rev: u64,
    pub entry: Entry,
    /// Who should hear of this row now, each person once; no part of the row.
    #[serde(default)]
    pub tell: Vec<Told>,
    /// The project after it, when it changed.
    pub project: Option<Project>,
    /// How the messages with these numbers look after it: those whose look changed.
    pub looks: Vec<(u64, Look)>,
    /// What a part of a move writes beside `entry`, or takes away.
    pub moved: Option<Box<Moved>>,
}

/// One person to be told of a row, and why.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Told {
    pub person: String,
    pub why: Why,
}

/// Why he hears of it. The first of these that fits him stands; a home never weighs them again.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// His id stands among the mentions.
    Called,
    /// An answer to his words or in a thread he wrote in.
    Answered,
    /// The room is a private talk, and he is in it.
    Private,
    /// It is a question, and he is an owner or a member.
    Card,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    /// The same request was committed before.
    Repeat(Box<Entry>),
    /// Nothing to do: the project already stands so.
    Same,
    Home(Box<Home>),
    Page(Rows),
    /// The look of the root stands with those of its answers.
    Thread {
        root: Box<Entry>,
        answers: Rows,
    },
    RuleBook {
        rules: RuleSet,
        changes: Rows,
    },
    Batch(Batch),
    /// The home keeps this as how far the caller has read, if it is more than it held, and gives back what it holds then: who
    /// asks with 0 learns where he stands.
    Read {
        up_to: u64,
    },
    /// The callers who may get the signal, with their [`Sort`] so ids never collide across sorts.
    Signal {
        to: Vec<(Sort, String)>,
    },
    No(Refusal),
}

/// What a home gives back: the row it wrote, once that stands, or what the rules said without one.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    New(Box<Entry>),
    Said(Answer),
}

/// One project as its caller sees it. `start` is where a Fleet's first line begins.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Home {
    pub id: String,
    /// A number (including zero) means the home itself ends old questions. Older homes omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_ends_after_hours: Option<u32>,
    pub team_id: String,
    pub name: String,
    pub rooms: Vec<Room>,
    pub agents: Vec<Agent>,
    /// Whom an @word calls. A home that knows its people's names calls [`crate::leave_to_people`] before it gives this out.
    #[serde(default)]
    pub calls: Calls,
    pub cards: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub votes: Vec<VoteView>,
    /// Of the rooms it reads: the agents that are quiet there now, each to until when (ms).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub quiet: BTreeMap<String, BTreeMap<String, u64>>,
    pub head: u64,
    pub start: u64,
}

/// A page, oldest first; `more` when older ones stand before it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Rows {
    pub rows: Vec<Entry>,
    /// By their numbers, the looks of those rows that have one.
    pub looks: BTreeMap<u64, Look>,
    pub more: bool,
    pub head: u64,
}

/// What an open line gets.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Batch {
    /// The line stands at `after` now; ask again at once when there is `more`.
    Rows {
        rows: Vec<Entry>,
        looks: BTreeMap<u64, Look>,
        after: u64,
        more: bool,
    },
    /// Its place is gone: it reads the pages and starts again.
    Resync,
    /// The right to read was taken away.
    Ended,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// Not there, or not for this caller: the same words for both.
    NotFound,
    Bad(Cow<'static, str>),
    /// The same request id with other words; the row only when the caller may read it.
    RequestConflict(Option<Box<Entry>>),
    /// The card has its answer: this one.
    Decided(Box<Entry>),
    /// The work, or the card without an answer, is over: this row ended it.
    Closed(Box<Entry>),
    /// The card stands at this revision.
    Stale(u64),
    /// The Fleet that has the work.
    Taken(String),
    /// The agent is quiet in this room until then (ms).
    Quiet { name: String, until: u64 },
    /// This home is older than the rules the project was last decided under. It still reads.
    NewerRules,
    /// The client is older than these rules answer.
    TooOld,
    /// No key, or one the door does not know. Only the door says it.
    SignIn,
}
