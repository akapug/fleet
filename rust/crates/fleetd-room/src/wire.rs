//! The one place that reads and writes the JSON other programs see: requests, answers, places, open lines. Both ends use
//! it: the door that answers, and the line of another Fleet that asks.
//!
//! The door proves the key and makes the [`Caller`]; [`read`] says what is asked. The door knows in which projects the
//! caller has something; it asks each of them [`Asked::op`] and [`reply`] puts their answers together. For
//! [`Asked::Line`] it opens a [`Line`] instead.

use crate::types::*;
use crate::CarriedBy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// Project id to a number in it.
pub type Places = BTreeMap<String, u64>;

/// How long a line is quiet before it sends [`BEAT`]. That a reader has left shows at the second one after.
pub const BEAT_MS: u64 = 2_000;
pub const BEAT: &str = ":\n\n";

/// The rows of a page when nobody says how many.
const PAGE: u64 = 50;

// ---- what goes over the wire

/// A row as people and programs see it. A kind or a field these rules do not know is kept, never an error.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Shown {
    pub id: String,
    pub project_id: String,
    /// None for a row about the whole project.
    pub room_id: Option<String>,
    pub n: u64,
    pub kind: Kind,
    pub actor: Actor,
    #[serde(default, deserialize_with = "way_in")]
    pub origin: OriginView,
    pub at: u64,
    /// Words, or what a row about the project says ([`Fact`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thread: bool,
    /// The message whose thread this row is in. What stands in that thread, the root's `look` counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Map<String, Value>>,
    /// One of `"in"`, `"says"`, `"agrees"`, `"stops"` on a meld turn; missing on ordinary words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meld: Option<String>,
    /// What later rows did to this message; `body` holds the words it has now, and none once it is deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<Look>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work: Vec<WorkItem>,
    /// Cards that are over with this row, without an answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<Mark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_by: Option<String>,
    /// It came from another home, brought by this person: who said it is that home's word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried: Option<CarriedBy>,
    /// An owner or a member of the project wrote it ([`Adds::member`]).
    #[serde(default, deserialize_with = "only_true", skip_serializing_if = "std::ops::Not::not")]
    pub member: bool,
    /// What a person or a guest is in the project at the moment the row is handed over: owner, admin, member, viewer or guest;
    /// and what its members may ask its agents for: work or talk. A home that does not say it leaves it out, as ours does.
    #[serde(default, deserialize_with = "any_word", skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, deserialize_with = "any_word", skip_serializing_if = "Option::is_none")]
    pub may_ask: Option<String>,
    pub decided_by: DecidedBy,
    /// Where a reader goes on after this row. Nobody reads it or compares two.
    pub cursor: String,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// How the words came: a linked service stands under its bare name ("discord"), and only one that calls itself "page",
/// "api" or "fleet" as it is in the row ("channel:page").
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OriginView {
    #[serde(default = "by_key", deserialize_with = "typed_or_key")]
    pub by: By,
    pub via: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}
/// Where a home does not say how the words came, or in a word that does not read: as a program's, so that they are taken for
/// nobody's typing, and the row is not lost.
impl Default for OriginView {
    fn default() -> OriginView {
        OriginView { by: By::Key, via: Via::Api.into(), caller: None }
    }
}
fn by_key() -> By {
    By::Key
}
fn typed_or_key<'de, D: serde::Deserializer<'de>>(from: D) -> Result<By, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(from)?).unwrap_or(By::Key))
}
fn way_in<'de, D: serde::Deserializer<'de>>(from: D) -> Result<OriginView, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(from)?).unwrap_or_default())
}
/// What is no word stays as it is written, so that it is none of those a reader knows; null says nothing.
fn any_word<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(from)? {
        Value::Null => None,
        Value::String(word) => Some(word),
        other => Some(other.to_string()),
    })
}
fn bare(via: &Via) -> String {
    match via {
        Via::Channel(name) if Via::from(name.clone()) == *via => name.clone(),
        _ => via.clone().into(),
    }
}

/// What a caller sends to a room: its words, and what stands beside them.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PostBody {
    pub request_id: String,
    #[serde(flatten)]
    pub said: Said,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<Mark>,
}

/// The answer of `GET /v1/home`. `after` is where one line over all of it starts; a guest has none.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HomeView {
    pub me: Me,
    pub projects: Vec<ProjectView>,
    pub cards: Vec<Shown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Where people read a room of this home: a path with `{project}` and `{room}` in it; [`PAGE_OF_A_ROOM`] when it says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    /// Of what a row's `mark` may say, the words this home acts on: "rung" is that it rings nobody whose own Fleet wrote the row,
    /// for that Fleet rings him itself. What is not in it is passed over.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads_marks: Vec<String>,
}
pub const PAGE_OF_A_ROOM: &str = "/chat/{project}/{room}";
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Me {
    pub id: String,
    pub name: String,
    pub sort: Sort,
    pub by: By,
    pub via: String,
    /// To a Fleet: the id of the person of this home whose Fleet it is; none when the home does not know. It says for whom
    /// a page is and is a right to nothing: his own words are drawn as his on his Chat page, and his open cards go into a room
    /// that he alone reads there, where a press counts that the home says is his (fleetd-line cards.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProjectView {
    pub id: String,
    /// A number (including zero) means the home itself ends old questions. Older homes omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_ends_after_hours: Option<u32>,
    pub team_id: String,
    pub name: String,
    pub rooms: Vec<RoomView>,
    pub agents: Vec<AgentView>,
    /// Whom an @word calls, by its id; null is a person's word.
    #[serde(default, skip_serializing_if = "Calls::is_empty")]
    pub calls: Calls,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub votes: Vec<VoteView>,
    /// To a Fleet: the computers of the others here, as they named themselves. A home that says none, as one from before this
    /// field, is like one where nobody did.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "those_that_read")]
    pub machines: Vec<MachineView>,
    /// Current, directional permissions for agents of a moved project. No grants on older homes.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "inbound_grants")]
    pub moved_inbound: Vec<MovedInbound>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MovedInbound {
    pub fleet: String,
    pub source: String,
    pub target: String,
    pub rooms: Vec<String>,
}

// Malformed authority grants nothing, but does not make the whole roster unavailable.
fn inbound_grants<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<MovedInbound>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(from)?).unwrap_or_default())
}
/// A computer behind the room, as the home passes it on. An OFFER and no more: the key is the home's word until a person has
/// compared it with that computer's owner, and nothing may use it before.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MachineView {
    /// As `origin.caller` stands in that Fleet's rows.
    pub fleet: String,
    /// Only for a current visit following a move. Not a pin: the receiver must already know that old Fleet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_fleet: Option<String>,
    pub name: String,
    /// Its public key, 64 hex letters.
    pub key: String,
}
/// One that does not read is left out: it takes neither the others nor the rooms along.
fn those_that_read<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<MachineView>, D::Error> {
    let all = Value::deserialize(from)?;
    let Some(rows) = all.as_array() else { return Ok(Vec::new()) };
    let mut machines: Vec<MachineView> = rows.iter().filter_map(|one| serde_json::from_value(one.clone()).ok()).collect();
    // Keep readable offers as before. A missing or malformed row could hide a second claim to the same visit.
    if machines.len() != rows.len() || machines.iter().any(|m| m.fleet.trim().is_empty() || m.name.trim().is_empty()
        || machine_key(&m.key).as_ref() != Some(&m.key) || m.old_fleet.as_ref().is_some_and(|id| id.trim().is_empty())) {
        for machine in &mut machines { machine.old_fleet = None; }
    }
    Ok(machines)
}
/// A machine's public key as it may be kept: 64 hex letters, small ones.
pub fn machine_key(said: &str) -> Option<String> {
    (said.len() == 64 && said.bytes().all(|b| b.is_ascii_hexdigit())).then(|| said.to_ascii_lowercase())
}
impl ProjectView {
    /// Whom an @word calls, also at a home from before it said so.
    pub fn who_is_called(&self) -> Calls {
        if self.calls.is_empty() {
            crate::calls(self.agents.iter().map(|a| (a.id.as_str(), a.name.as_str(), false)), &[])
        } else {
            self.calls.clone()
        }
    }
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RoomView {
    pub id: String,
    pub name: String,
    pub after: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meld: Option<Meld>,
    /// Since when (ms) its home has put it away; none for a room in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away: Option<u64>,
    /// Who alone reads it, as [`Room::only`]; none for the whole project, and to every caller but a Fleet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentView {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paid_by: Option<String>,
    /// Its Fleet is a visitor, until then (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit_until: Option<u64>,
}

/// One page of a room, of a thread, or of a Fleet's feed: oldest first. `older` is the `before` of the next page, `after`
/// where a line goes on.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PageView {
    /// The message the thread stands under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<Shown>,
    pub events: Vec<Shown>,
    pub older: Option<String>,
    pub after: String,
}

/// What a Fleet that names its own agents sends to `POST /v1/fleet/agents`: all that stand now. Who is missing leaves, and its
/// open work is closed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentsBody {
    pub agents: Vec<AgentName>,
    /// The public key of the computer they run on, for the others in the room to compare ([`MachineView`]).
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "a_word")]
    pub machine: Option<String>,
}
/// What is no word is none: the list stands without it.
fn a_word<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    Ok(Value::deserialize(from)?.as_str().map(str::to_owned))
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentName {
    pub id: String,
    pub name: String,
}
/// How many of them stand now, and the ids that another Fleet's agents have.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentsView {
    pub agents: usize,
    pub left_out: Vec<String>,
}

#[derive(Deserialize)]
struct ReadBody {
    up_to: u64,
}
#[derive(Deserialize)]
struct SignalBody {
    what: Signal,
}
#[derive(Deserialize)]
struct RuleBody {
    request_id: String,
    rule: String,
    value: String,
    reason: String,
}

/// One HTTP answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Http {
    pub status: u16,
    pub body: Value,
}

fn value(what: impl Serialize) -> Value {
    serde_json::to_value(what).unwrap_or_default()
}

// ---- places: opaque to everybody else

fn seal(plain: &Value) -> String {
    plain.to_string().bytes().map(|b| format!("{b:02x}")).collect()
}
fn unseal(token: &str) -> Option<Value> {
    let (pairs, []) = token.as_bytes().as_chunks::<2>() else {
        return None;
    };
    let byte = |pair: &[u8; 2]| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok();
    serde_json::from_slice(&pairs.iter().map(byte).collect::<Option<Vec<u8>>>()?).ok()
}
fn room_place(room: &str, n: u64) -> String {
    seal(&json!(["r", room, n]))
}
fn feed_place(at: &Places) -> String {
    seal(&json!(["f", at]))
}
/// Where the next older page of this list begins: a room's, or a project's rules.
fn turn_place(list: &str, id: &str, turn: Turn) -> String {
    seal(&json!([list, id, turn.before, turn.head]))
}
fn turn(token: &str, list: &str, id: &str) -> Option<Turn> {
    let (held, of, before, head): (String, String, u64, u64) = serde_json::from_value(unseal(token)?).ok()?;
    (held == list && of == id).then_some(Turn { before, head })
}
const ROOM: &str = "p";
const THREAD: &str = "t";
const RULE_BOOK: &str = "b";

/// Where a line goes on: a room and a number, or a number in each of the caller's projects.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    Room(String, u64),
    Feed(Places),
}

fn place(token: &str) -> Option<Place> {
    let sealed = unseal(token)?;
    match sealed[0].as_str()? {
        "r" => Some(Place::Room(sealed[1].as_str()?.to_owned(), sealed[2].as_u64()?)),
        "f" => Some(Place::Feed(serde_json::from_value(sealed[1].clone()).ok()?)),
        _ => None,
    }
}

// ---- what is asked

/// What one address asks, and of which projects.
#[derive(Clone, Debug, PartialEq)]
pub enum Asked {
    /// Every project the caller has something in.
    Home,
    /// A Fleet's rows from all its projects.
    Feed {
        limit: Option<u64>,
        before: Places,
        heads: Places,
    },
    /// The project that holds this room.
    Room { room: String, op: Op },
    /// This project.
    Project { project: String, op: Op },
    /// An open line: over a room, or over all the caller's projects.
    Line(Place),
    /// These are the Fleet's agents now, and its computer's key; the door sets them and answers [`AgentsView`].
    Agents { agents: Vec<AgentName>, machine: Option<String> },
}

/// `core` is the `Fleet-Core` header, `target` the path with its query.
pub fn read(method: &str, target: &str, core: Option<&str>, body: &str, caller: &Caller) -> Result<Asked, Refusal> {
    if core.is_some_and(|speaks| speaks.trim().parse::<u64>().map_or(true, |v| v < OLDEST)) {
        return Err(Refusal::TooOld);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let ask = |name: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v);
    // What is no number is out of every bound, and the rules say so.
    let limit = ask("limit").map(|l| l.parse().unwrap_or(0));
    let page = |list: &str, id: &str| match ask("before") {
        None => Ok(Page { limit, from: None }),
        Some(token) => turn(token, list, id)
            .map(|from| Page { limit, from: Some(from) })
            .ok_or(bad("before is not a page of this")),
    };
    let fleet = caller.sort == Sort::Fleet;
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method, parts.as_slice()) {
        ("GET", ["v1", "home"]) => Ok(Asked::Home),
        ("GET", ["v1", "rooms", room, "events"]) => {
            let op = Op::Page { room: Some((*room).to_owned()), feed: ask("feed") == Some("1"), page: page(ROOM, room)? };
            Ok(Asked::Room { room: (*room).to_owned(), op })
        }
        ("GET", ["v1", "rooms", room, "events", root, "thread"]) => {
            let op = Op::Thread { room: (*room).to_owned(), root: (*root).to_owned(), page: page(THREAD, root)? };
            Ok(Asked::Room { room: (*room).to_owned(), op })
        }
        ("POST", ["v1", "rooms", room, "events"]) => {
            let sent = serde_json::from_str(body).map_err(|_| bad("a field is missing or has the wrong shape"))?;
            Ok(Asked::Room { room: (*room).to_owned(), op: post(room, sent)? })
        }
        ("POST", ["v1", "rooms", room, "read"]) => {
            let ReadBody { up_to } = serde_json::from_str(body).map_err(|_| bad("up_to is the number of a row"))?;
            Ok(Asked::Room { room: (*room).to_owned(), op: Op::Read { room: (*room).to_owned(), up_to } })
        }
        ("POST", ["v1", "rooms", room, "signal"]) => {
            let SignalBody { what } = serde_json::from_str(body).map_err(|_| bad("what is typing or here"))?;
            Ok(Asked::Room { room: (*room).to_owned(), op: Op::Signal { room: (*room).to_owned(), what } })
        }
        ("GET", ["v1", "fleet", "events"]) if fleet => {
            let (mut before, mut heads) = Default::default();
            if let Some(token) = ask("before") {
                let sealed = unseal(token).and_then(|sealed| serde_json::from_value::<(String, Places, Places)>(sealed).ok());
                let Some((_, at, first)) = sealed.filter(|(list, ..)| list == "q") else {
                    return Err(bad("before is not a page of this"));
                };
                (before, heads) = (at, first);
            }
            Ok(Asked::Feed { limit, before, heads })
        }
        ("POST", ["v1", "fleet", "agents"]) if fleet => {
            let sent: AgentsBody = serde_json::from_str(body).map_err(|_| bad("agents is a list of {id, name}"))?;
            Ok(Asked::Agents { agents: sent.agents, machine: sent.machine })
        }
        ("GET", ["v1", "stream"]) => match place(ask("after").unwrap_or("")) {
            Some(Place::Feed(_)) if caller.sort == Sort::Guest => Err(Refusal::NotFound),
            Some(place) => Ok(Asked::Line(place)),
            None => Err(bad("after is not a cursor")),
        },
        ("GET", ["v1", "projects", project, "rules"]) => {
            Ok(Asked::Project { project: (*project).to_owned(), op: Op::RuleBook(page(RULE_BOOK, project)?) })
        }
        ("POST", ["v1", "projects", project, "rules"]) => {
            let RuleBody { request_id, rule, value, reason } =
                serde_json::from_str(body).map_err(|_| bad("request_id, rule, value and reason are words"))?;
            Ok(Asked::Project { project: (*project).to_owned(), op: Op::SetRule { request_id, rule, value, reason } })
        }
        _ => Err(Refusal::NotFound),
    }
}

fn bad(why: &'static str) -> Refusal {
    Refusal::Bad(why.into())
}

/// The words as one of the things a caller may post.
fn post(room: &str, sent: PostBody) -> Result<Op, Refusal> {
    let PostBody { request_id, said, mark } = sent;
    let given = |word: Option<String>| word.filter(|w| !w.is_empty());
    let owed = |word: Option<String>, why| word.filter(|w| !w.is_empty()).ok_or(bad(why));
    let card_at = |card_id, revision: Option<u64>| {
        Ok(CardAt { card_id, revision: revision.ok_or(bad("revision: which one of the card"))? })
    };
    let from = Speaker { work_id: given(said.work_id.clone()), agent_id: given(said.agent_id) };
    let target = || owed(said.target.clone(), "target: which message");
    let on = said.on.ok_or(bad("on is true or false"));
    let post = match said.kind {
        Kind::Message => Post::Message {
            body: said.body.unwrap_or_default(),
            mentions: said.mentions.unwrap_or_default(),
            reply_to: given(said.reply_to),
            thread: said.thread,
            attachments: said.attachments,
            meld: given(said.meld),
            from,
        },
        Kind::Card => Post::Card {
            body: said.body.unwrap_or_default(),
            choices: said.choices.unwrap_or_default(),
            revises: given(said.card_id).map(|card| card_at(card, said.revision)).transpose()?,
            reply_to: given(said.reply_to),
            from,
        },
        Kind::Answer => Post::Answer {
            card: card_at(owed(said.card_id, "card_id: which card")?, said.revision)?,
            choice: owed(said.choice, "choice: which one")?,
            body: said.body,
        },
        Kind::Work => Post::Work {
            work_id: owed(said.work_id, "work_id: which work")?,
            state: match said.state.as_deref() {
                Some("accepted") => WorkState::Accepted,
                Some("closed") => WorkState::Closed,
                _ => return Err(bad("state is accepted or closed")),
            },
            body: said.body,
            reply_to: given(said.reply_to),
        },
        Kind::Edit => Post::Edit {
            target: target()?,
            body: said.body.unwrap_or_default(),
            mentions: said.mentions.unwrap_or_default(),
            from,
        },
        Kind::Delete => Post::Delete { target: target()?, from },
        Kind::React => Post::React { target: target()?, sign: owed(said.sign, "sign: which one")?, on: on?, from },
        Kind::Pin => Post::Pin { target: target()?, on: on?, from },
        Kind::Vote | Kind::Ballot if said.mentions.is_some() || !said.attachments.is_empty()
            || from.agent_id.is_some() || from.work_id.is_some() || said.reply_to.is_some() || said.thread => {
            return Err(bad("a vote is a person’s own post without calls or attachments"))
        }
        Kind::Vote => Post::Vote {
            body: said.body.unwrap_or_default(),
            choices: said.choices.unwrap_or_default(),
            until: said.rest.get("until").and_then(Value::as_u64).ok_or(bad("until: a time in ms"))?,
        },
        Kind::Ballot => Post::Ballot {
            vote_id: said.rest.get("vote_id").and_then(Value::as_str).ok_or(bad("vote_id: which vote"))?.to_owned(),
            choice: owed(said.choice, "choice: which one")?,
        },
        Kind::Quiet if said.body.is_some() || said.mentions.is_some() || !said.attachments.is_empty() => {
            return Err(bad("a mute has no words"))
        }
        Kind::Quiet => Post::Quiet {
            agent_id: from.agent_id.ok_or(bad("agent_id: which agent"))?,
            until: said.rest.get("until").and_then(Value::as_u64).ok_or(bad("until: a time in ms, or 0"))?,
        },
        _ => return Err(bad("kind is message, card, answer, work, edit, delete, react, pin, quiet, vote or ballot")),
    };
    Ok(Op::Post { room: room.to_owned(), request_id, post, mark })
}

impl Asked {
    /// The question to one project; none for a line and for a list of agents.
    pub fn op(&self, project: &str) -> Option<Op> {
        match self {
            Asked::Home => Some(Op::Home),
            Asked::Feed { limit, before, heads } => {
                let from = before.get(project).zip(heads.get(project)).map(|(before, head)| Turn { before: *before, head: *head });
                Some(Op::Page { room: None, feed: false, page: Page { limit: *limit, from } })
            }
            Asked::Room { op, .. } | Asked::Project { op, .. } => Some(op.clone()),
            Asked::Line(_) | Asked::Agents { .. } => None,
        }
    }
}

// ---- what is answered

/// The projects' answers, each under its project's id, as one answer.
pub fn reply(asked: &Asked, caller: &Caller, answers: &[(String, Reply)]) -> Http {
    match asked {
        Asked::Home => home(caller, answers),
        Asked::Feed { limit, before, .. } => feed(limit.unwrap_or(PAGE), before, answers),
        Asked::Room { .. } | Asked::Project { .. } | Asked::Line(_) | Asked::Agents { .. } => {
            answers.first().map_or_else(|| refuse(&Refusal::NotFound), |(project, said)| one(asked, project, said))
        }
    }
}

/// The same answer to a post, and beside it whom it called and a rule refused, in words, or why a quiet agent may not
/// say it. `when` writes a time (ms).
pub fn with_not_called(mut said: Http, answers: &[(String, Reply)], when: &dyn Fn(u64) -> String) -> Http {
    if let [(_, Reply::New(entry) | Reply::Said(Answer::Repeat(entry)))] = answers {
        let why: Vec<String> = entry.adds.work.iter().filter_map(|item| item.not_called(when)).collect();
        if !why.is_empty() {
            said.body["not_called"] = json!(why);
        }
    }
    if let [(_, Reply::Said(Answer::No(Refusal::Quiet { name, until })))] = answers {
        said.body["why"] = json!(quiet_here(name, *until, when));
    }
    said
}

fn one(asked: &Asked, project: &str, said: &Reply) -> Http {
    let (status, body) = match said {
        Reply::New(entry) => (201, json!({ "event": event(entry) })),
        Reply::Said(Answer::Repeat(entry)) => (200, json!({ "event": event(entry), "repeat": true })),
        Reply::Said(Answer::Page(page)) => {
            let Asked::Room { room, .. } = asked else { return refuse(&Refusal::NotFound) };
            (200, value(page_of(ROOM, room, room, page, None)))
        }
        Reply::Said(Answer::Thread { root, answers }) => {
            let Asked::Room { room, .. } = asked else { return refuse(&Refusal::NotFound) };
            let shown = looking(root, answers.looks.get(&root.n));
            (200, value(page_of(THREAD, &root.id, room, answers, Some(shown))))
        }
        Reply::Said(Answer::RuleBook { rules, changes }) => {
            let values: BTreeMap<&str, &str> = 
                RULES.iter().map(|rule| (rule.name, rules.values.get(rule.name).map_or(rule.default, String::as_str))).collect();
            let mut book = json!({ "revision": rules.revision, "values": values, "changes": events(changes) });
            if let Some(turn) = older(changes) {
                book["older"] = json!(turn_place(RULE_BOOK, project, turn));
            }
            (200, book)
        }
        Reply::Said(Answer::No(why)) => return refuse(why),
        Reply::Said(Answer::Read { up_to }) => (200, json!({ "up_to": up_to })),
        Reply::Said(Answer::Same | Answer::Signal { .. }) => (200, json!({})),
        // Not an answer to anything an address asks.
        Reply::Said(Answer::Home(_) | Answer::Batch(_)) => return refuse(&Refusal::NotFound),
    };
    Http { status, body }
}

/// `list` and `id` say of what it is a page: the room itself, or a thread in it.
fn page_of(list: &str, id: &str, room: &str, page: &Rows, root: Option<Shown>) -> PageView {
    PageView {
        root,
        events: events(page),
        older: older(page).map(|turn| turn_place(list, id, turn)),
        after: room_place(room, page.head),
    }
}
impl Shown {
    /// The row it shows, and how the message looks now, for a reader that draws from rows: [`event`] turned round. What a
    /// home never shows is empty.
    pub fn row(self) -> (Entry, Option<Look>) {
        let (body, fact) = match self.body {
            Some(Value::String(words)) => (Some(words), None),
            Some(raw) => {
                // Untagged facts can match a known shape while silently dropping newer fields.
                let fact = Fact::deserialize(&raw).ok().filter(|fact| value(fact) == raw).unwrap_or(Fact::Other(raw));
                (None, Some(fact))
            }
            None => (None, None),
        };
        let entry = Entry {
            n: self.n,
            id: self.id,
            project_id: self.project_id,
            room_id: self.room_id,
            actor: self.actor,
            origin: Origin { by: self.origin.by, via: self.origin.via.into(), caller: self.origin.caller },
            at: self.at,
            decided_by: self.decided_by,
            said: Said {
                kind: self.kind,
                body,
                reply_to: self.reply_to,
                thread: self.thread,
                mentions: self.mentions,
                card_id: self.card_id.clone(),
                choices: self.choices,
                choice: self.choice,
                work_id: self.work_id,
                state: self.state,
                agent_id: self.agent_id,
                target: self.target,
                sign: self.sign,
                on: self.on,
                attachments: self.attachments,
                meld: self.meld,
                ..Said::default()
            },
            adds: Adds {
                root: self.root,
                body: fact,
                card_id: self.card_id,
                revision: self.revision,
                work: self.work,
                cards: self.cards,
                reason: self.reason,
                mark: self.mark,
                carried: self.carried,
                runs_on: self.runs_on,
                paid_by: self.paid_by,
                member: self.member,
                ..Adds::default()
            },
            kept: Kept::default(),
            rest: self.rest,
        };
        (entry, self.look)
    }
}
fn events(page: &Rows) -> Vec<Shown> {
    page.rows.iter().map(|row| looking(row, page.looks.get(&row.n))).collect()
}
fn older(page: &Rows) -> Option<Turn> {
    page.rows.first().filter(|_| page.more).map(|row| Turn { before: row.n, head: page.head })
}

fn home(caller: &Caller, answers: &[(String, Reply)]) -> Http {
    let homes: Vec<&Home> = answers
        .iter()
        .filter_map(|(_, said)| match said {
            Reply::Said(Answer::Home(home)) => Some(home.as_ref()),
            _ => None,
        })
        .collect();
    let project = |home: &&Home| ProjectView {
        call_ends_after_hours: home.call_ends_after_hours,
        id: home.id.clone(),
        team_id: home.team_id.clone(),
        name: home.name.clone(),
        rooms: home
            .rooms
            .iter()
            .map(|r| RoomView { id: r.id.clone(), name: r.name.clone(), after: room_place(&r.id, home.head), meld: r.meld.clone(), away: None, only: r.only.clone().filter(|_| caller.sort == Sort::Fleet) })
            .collect(),
        agents: home
            .agents
            .iter()
            .map(|a| AgentView { id: a.id.clone(), name: a.name.clone(), runs_on: a.runs_on.clone(), paid_by: a.paid_by.clone(), visit_until: a.visit.as_ref().map(|visit| visit.until) })
            .collect(),
        calls: home.calls.clone(),
        votes: home.votes.clone(),
        // The door knows them, not the rows.
        machines: vec![],
        moved_inbound: vec![],
    };
    let starts = || homes.iter().map(|home| (home.id.clone(), home.start)).collect();
    let view = HomeView {
        me: Me { id: caller.id.clone(), name: caller.name.clone(), sort: caller.sort, by: caller.by, via: bare(&caller.via), person: None },
        projects: homes.iter().map(project).collect(),
        cards: homes.iter().flat_map(|home| &home.cards).map(event).collect(),
        after: (caller.sort != Sort::Guest).then(|| feed_place(&starts())),
        page: None,
        reads_marks: vec![],
    };
    Http { status: 200, body: value(view) }
}

/// Several projects have no common order. A page takes the newest rows by the clock and keeps each project's own order;
/// nobody may read more into it.
fn feed(limit: u64, before: &Places, answers: &[(String, Reply)]) -> Http {
    let (mut at, mut heads, mut more) = (Places::new(), Places::new(), false);
    let mut left: BTreeMap<&str, Vec<Shown>> = BTreeMap::new();
    for (project, said) in answers {
        match said {
            Reply::Said(Answer::Page(page)) => {
                heads.insert(project.clone(), page.head);
                at.insert(project.clone(), before.get(project).copied().unwrap_or(page.head + 1));
                more |= page.more;
                left.insert(project, events(page));
            }
            Reply::Said(Answer::No(why @ Refusal::Bad(_))) => return refuse(why),
            _ => {}
        }
    }
    let mut chosen = vec![];
    while (chosen.len() as u64) < limit {
        let newest = left.iter_mut().filter(|(_, rows)| !rows.is_empty()).max_by_key(|(_, rows)| rows.last().map(|row| row.at));
        let Some((id, row)) = newest.and_then(|(id, rows)| Some((*id, rows.pop()?))) else { break };
        at.insert(id.to_owned(), row.n);
        // Alone it says nothing of the other projects: who resumes from it gets their rows again, never a hole.
        let cursor = feed_place(&Places::from([(id.to_owned(), row.n)]));
        chosen.push(Shown { cursor, ..row });
    }
    chosen.reverse();
    more |= left.values().any(|rows| !rows.is_empty());
    let older = more.then(|| seal(&json!(["q", at, heads])));
    Http { status: 200, body: value(PageView { root: None, events: chosen, older, after: feed_place(&heads) }) }
}

pub fn refuse(why: &Refusal) -> Http {
    let (status, body) = match why {
        Refusal::NotFound => (404, json!({ "error": "not_found" })),
        Refusal::Bad(why) => (400, json!({ "error": "bad_request", "why": why })),
        Refusal::RequestConflict(Some(first)) => (409, json!({ "error": "request_conflict", "event": event(first) })),
        Refusal::RequestConflict(None) => (409, json!({ "error": "request_conflict" })),
        Refusal::Decided(answer) => (409, json!({ "error": "decided", "event": event(answer) })),
        Refusal::Closed(end) => (409, json!({ "error": "closed", "event": event(end) })),
        Refusal::Stale(revision) => (409, json!({ "error": "stale", "revision": revision })),
        Refusal::Taken(by) => (409, json!({ "error": "taken", "by": by })),
        Refusal::Quiet { until, .. } => (409, json!({ "error": "quiet", "until": until })),
        Refusal::NewerRules => (503, json!({ "error": "newer_rules", "core": CORE })),
        Refusal::TooOld => (426, json!({ "error": "too_old", "oldest": OLDEST, "newest": CORE })),
        Refusal::SignIn => (401, json!({ "error": "sign_in" })),
    };
    Http { status, body }
}

/// A row as people and programs see it, with the place of its room. What the rules put beside the words wins over them.
pub fn event(entry: &Entry) -> Shown {
    looking(entry, None)
}

fn looking(entry: &Entry, look: Option<&Look>) -> Shown {
    let (said, adds) = (entry.said.clone(), entry.adds.clone());
    let mut look = look.cloned();
    if let Some(look) = &mut look {
        // The rules put them into the row.
        look.body = None;
        look.mentions = None;
    }
    Shown {
        id: entry.id.clone(),
        project_id: entry.project_id.clone(),
        room_id: entry.room_id.clone(),
        n: entry.n,
        kind: said.kind,
        actor: entry.actor.clone(),
        origin: OriginView { by: entry.origin.by, via: bare(&entry.origin.via), caller: entry.origin.caller.clone() },
        at: entry.at,
        body: adds.body.map(value).or(said.body.map(Value::String)),
        reply_to: said.reply_to,
        thread: said.thread,
        root: adds.root,
        mentions: said.mentions,
        card_id: adds.card_id.or(said.card_id),
        choices: said.choices,
        revision: adds.revision.or(said.revision),
        choice: said.choice,
        work_id: said.work_id,
        state: said.state,
        agent_id: said.agent_id,
        target: said.target,
        sign: said.sign,
        on: said.on,
        attachments: said.attachments,
        meld: said.meld.map(|word| if MELD_WORDS.contains(&word.as_str()) { word } else { "says".to_owned() }),
        look,
        work: adds.work,
        cards: adds.cards,
        reason: adds.reason,
        mark: adds.mark,
        runs_on: adds.runs_on,
        paid_by: adds.paid_by,
        carried: adds.carried,
        member: adds.member,
        role: None,
        may_ask: None,
        decided_by: entry.decided_by.clone(),
        cursor: room_place(entry.room_id.as_deref().unwrap_or(""), entry.n),
        rest: entry.rest.clone().into_iter().chain(said.rest).chain(adds.rest).collect(),
    }
}

// ---- open lines

/// An open line: whose, over which room (none for all the caller's projects), and the last number sent for each project.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub caller: Caller,
    pub room: Option<String>,
    pub at: Places,
}

/// What goes out now.
pub struct Frames {
    pub send: String,
    pub end: bool,
    /// Ask again at once.
    pub more: bool,
}

impl Line {
    /// `projects` is the room's one project, or all of the caller's; one that the place does not name starts at its beginning.
    pub fn open(caller: Caller, place: Place, projects: &[String]) -> Line {
        let (room, number): (_, Box<dyn Fn(&String) -> u64>) = match place {
            Place::Room(room, n) => (Some(room), Box::new(move |_| n)),
            Place::Feed(at) => (None, Box::new(move |project| at.get(project).copied().unwrap_or(0))),
        };
        Line { caller, room, at: projects.iter().map(|p| (p.clone(), number(p))).collect() }
    }

    pub fn op(&self, project: &str) -> Op {
        Op::Pull { room: self.room.clone(), after: self.at.get(project).copied().unwrap_or(0) }
    }

    /// What this line hears of somebody who types or is here, when it is over that room and its caller is one of `to`. It
    /// has no place: a line that goes on later never hears it again.
    pub fn signal(&self, room: &str, from: &Caller, what: Signal, to: &[(Sort, String)]) -> Option<String> {
        let hears = self.room.as_deref().is_none_or(|r| r == room)
            && (self.caller.sort, self.caller.id.as_str()) != (from.sort, from.id.as_str())
            && to.iter().any(|(sort, id)| *sort == self.caller.sort && id == &self.caller.id);
        let said = json!({ "room_id": room, "who": { "sort": from.sort, "id": from.id, "name": from.name }, "what": what });
        hears.then(|| format!("event: signal\ndata: {said}\n\n"))
    }

    /// What one project's batch puts on the line. A first batch that says [`Batch::Ended`] is a line that never opens:
    /// the door answers [`refuse`] of [`Refusal::NotFound`].
    pub fn frames(&mut self, project: &str, batch: &Batch) -> Frames {
        let end = |send: String| Frames { send, end: true, more: false };
        match batch {
            Batch::Resync => {
                let history = match &self.room {
                    Some(room) => format!("/v1/rooms/{room}/events"),
                    None if self.caller.sort == Sort::Fleet => "/v1/fleet/events".to_owned(),
                    // His rooms have their own pages, and it says where a line over all of them starts.
                    None => "/v1/home".to_owned(),
                };
                end(format!("event: resync\ndata: {}\n\n", json!({ "history": history })))
            }
            Batch::Ended => end(format!("event: ended\ndata: {}\n\n", json!({ "why": "access" }))),
            Batch::Rows { rows, looks, after, more } => {
                let mut send = String::new();
                for row in rows {
                    self.at.insert(project.to_owned(), row.n);
                    let mut row = looking(row, looks.get(&row.n));
                    if self.room.is_none() {
                        row.cursor = feed_place(&self.at);
                    }
                    send.push_str(&format!("id: {}\nevent: row\ndata: {}\n\n", row.cursor, value(&row)));
                }
                self.at.insert(project.to_owned(), *after);
                Frames { send, end: false, more: *more }
            }
        }
    }
}
