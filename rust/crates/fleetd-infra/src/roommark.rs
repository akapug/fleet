//! The mark a machine puts on what its agents say in a room whose home somebody else runs.
//!
//! Between a machine and its home the line is trusted already, and there a signature earns nothing. It earns something
//! where a home stands BETWEEN two people's machines: the second machine can see that the words are the ones the first
//! machine sent, without believing the home. The home carries the mark as it came and judges nothing.
//!
//! What a mark does not do: a home can still leave a row out, hold it back, or read it. Everything in an event that is
//! not in [`WORDS`] (its number, its time, names, `runs_on`, `paid_by`) stays the home's own word.
//!
//! The key is Fleet's machine key (fleetd-chat `machinekey.rs`), the bytes are laid out as Fleet's signed rows are
//! (`store.rs` `canonical_row_bytes`): one line that names the use, then JSON with sorted keys.

use crate::crypto;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const USE: &[u8] = b"fleet-room-mark/1\n";
/// Every field of a post that carries what the speaker said. One that stands in an event and not under its mark was
/// put there by somebody else.
pub const WORDS: [&str; 17] = ["kind", "body", "attachments", "meld", "reply_to", "thread", "mentions", "card_id", "choices", "revision", "choice", "work_id", "state", "agent_id", "target", "sign", "on"];

/// A card's number and revision are given by the home, like a row's number: they are not the speaker's words.
fn numbered_by_the_home(kind: &Value, field: &str) -> bool { kind == "card" && matches!(field, "card_id" | "revision") }

/// A machine somebody knows: the Fleet it speaks for, what they call it, and its public key. The key comes from that
/// person (an invitation, a call), never from the home, or the home could name its own.
#[derive(Clone, Debug)]
pub struct Known { pub fleet: String, pub name: String, pub key: String }

/// The Fleet a forgotten key is kept under. No Fleet is called so: such a word names nobody, it only keeps the word of an old
/// room's keeper from letting the key in again, until somebody here says yes to it.
pub const FORGOTTEN: &str = "-";

impl Known {
    /// The machines of one home's line, from the words of `chat.room_machines`: `LINE/FLEET=KEY NAME`, NAME to the end.
    /// A word that is none gives none: its machine stays unknown.
    pub fn of_line(line: &str, words: &[String]) -> Vec<Known> {
        let one = |word: &String| {
            let (whose, rest) = word.trim().split_once('=')?;
            let (at, fleet) = whose.split_once('/')?;
            let (key, name) = rest.split_once(' ')?;
            let (key, name) = (key.to_lowercase(), name.trim());
            let good = at == line && !fleet.is_empty() && !name.is_empty() && crypto::hex_decode_lower(&key).is_some_and(|k| k.len() == 32);
            good.then(|| Known { fleet: fleet.into(), name: name.into(), key })
        };
        words.iter().filter_map(one).collect()
    }

    /// What is held of the computer a home names `fleet`, before a move `old`, with `key`. One computer is one key, and
    /// both names are the same Fleet: a pin under either decides. `vouched` (old name to key, the keeper's signed word of a
    /// move) counts only for a computer of which no pin says anything. A forgotten key is kept under [`FORGOTTEN`], which
    /// is no Fleet's name: it never answers here, so a home cannot offer its way back in under it.
    pub fn held(known: &[Known], vouched: &BTreeMap<String, String>, fleet: &str, old: Option<&str>, key: &str) -> Held {
        let mut named = known.iter().filter(|k| k.fleet != FORGOTTEN && (k.fleet == fleet || Some(k.fleet.as_str()) == old));
        if let Some(pin) = named.clone().find(|k| k.key == key) {
            return Held::Known(pin.clone());
        }
        if let Some(pin) = named.next() {
            return Held::Other(pin.clone());
        }
        match old.filter(|old| vouched.get(*old).is_some_and(|k| k == key) && !known.iter().any(|k| k.key == key)) {
            Some(old) => Held::Known(Known { fleet: old.into(), name: old.into(), key: key.into() }),
            None => Held::Unknown,
        }
    }
}

/// [`Known::held`]: this very computer, another key under one of its names, or nothing.
#[derive(Debug)]
pub enum Held { Known(Known), Other(Known), Unknown }

/// A machine's key as two people compare it aloud: six groups of four digits, the same on every computer. They come from a
/// hash of the key and are worth 79 bits, so nobody finds a second key with the same groups.
pub fn spoken(key: &str) -> String {
    let hash = crypto::sha256(&[b"fleet-room-machine/1\n", key.trim().to_lowercase().as_bytes()]);
    let number = hash[..16].iter().fold(0u128, |number, byte| number << 8 | u128::from(*byte)) % 10u128.pow(24);
    let digits = format!("{number:024}");
    (0..6).map(|group| &digits[4 * group..4 * group + 4]).collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Debug, PartialEq)]
pub enum Seen {
    /// These words left that machine like this. `once` is the same for the same post: a second event with it is the
    /// same post shown twice.
    Unaltered { machine: String, once: String, at: u64 },
    /// Not what that machine sent, or not from the machine it is said to be from.
    Altered { why: &'static str },
    /// Nothing to go by: a person's own words, or a machine nobody here knows.
    Unknown,
}

impl Seen {
    /// What a person reads. Never "verified", "proven", "trusted" or "secure": a mark says where words come from, not
    /// that they are right.
    pub fn words(&self) -> String {
        match self {
            Seen::Unaltered { machine, .. } => format!("unaltered and from {machine}"),
            Seen::Altered { why } => format!("not as it was sent: {why}"),
            Seen::Unknown => "the room's own word for who said this".into(),
        }
    }
}

/// Nothing said. A home may keep an empty list or word, or a "thread" that is off, as no field at all, and that changes no words.
fn empty(field: &str, value: &Value) -> bool {
    value.is_null() || value == "" || value.as_array().is_some_and(Vec::is_empty) || (field == "thread" && value == false)
}

fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(map.iter().collect::<BTreeMap<_, _>>().into_iter().map(|(k, v)| (k.clone(), sorted(v))).collect()),
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// The signed bytes: where it goes, which post it is, who speaks, which fields it has, and the fields.
fn bytes(project: &str, room: &str, agent: &str, request: &str, at: u64, over: &[String], from: &Map<String, Value>) -> Vec<u8> {
    let said: Map<String, Value> = over.iter().filter_map(|f| Some((f.clone(), from.get(f).filter(|v| !empty(f, v))?.clone()))).collect();
    let whole = json!({ "project_id": project, "room_id": room, "agent": agent, "request_id": request, "at": at, "over": over, "said": said });
    [USE, sorted(&whole).to_string().as_bytes()].concat()
}

/// The `mark` for `post`, the body that goes to `POST /v1/rooms/ROOM/events`. `agent` is the id of the one who speaks,
/// `at` this machine's clock in ms.
pub fn sign(seed: &[u8; 32], project: &str, room: &str, agent: &str, at: u64, post: &Map<String, Value>) -> Value {
    let request = post.get("request_id").and_then(Value::as_str).unwrap_or("");
    let mut over: Vec<String> = post.iter().filter(|(f, v)| !matches!(f.as_str(), "request_id" | "mark") && !empty(f, v) && !(*f == "revision" && post.get("kind").is_some_and(|k| k == "card"))).map(|(f, _)| f.clone()).collect();
    over.sort();
    let sig = crypto::ed25519_sign(seed, &bytes(project, room, agent, request, at, &over, post));
    json!({ "v": 1, "key": crypto::hex_encode(&crypto::ed25519_public_key(seed)), "request_id": request, "at": at, "over": over, "sig": crypto::hex_encode(&sig) })
}

/// What can be said of an event that came through a home. `known` are the machines this side has a key of.
pub fn look(event: &Value, known: &[Known]) -> Seen {
    let fleet = (event["origin"]["via"] == "fleet").then(|| event["origin"]["caller"].as_str()).flatten();
    let theirs: Vec<&Known> = known.iter().filter(|k| Some(k.fleet.as_str()) == fleet).collect();
    let mark = &event["mark"];
    if mark.is_null() {
        // A mark that is missing where one is due is as loud as a wrong one, or the home could simply take it off.
        return if theirs.is_empty() { Seen::Unknown } else { Seen::Altered { why: "its mark is gone" } };
    }
    let key = mark["key"].as_str().unwrap_or("");
    let Some(signer) = theirs.iter().find(|k| k.fleet != FORGOTTEN && k.key == key) else {
        let elsewhere = !theirs.is_empty() || known.iter().any(|k| k.key == key);
        return if elsewhere { Seen::Altered { why: "another machine's mark" } } else { Seen::Unknown };
    };
    let broken = Seen::Altered { why: "the words and the mark do not fit" };
    let over: Option<Vec<String>> = mark["over"].as_array().and_then(|a| a.iter().map(|f| f.as_str().map(str::to_owned)).collect());
    let (Some(over), Some(row), Some(1), Some(at), Some(request)) = (over, event.as_object(), mark["v"].as_u64(), mark["at"].as_u64(), mark["request_id"].as_str()) else { return broken };
    if WORDS.iter().any(|f| row.get(*f).is_some_and(|v| !empty(f, v)) && !over.iter().any(|o| o == f) && !numbered_by_the_home(&event["kind"], f)) {
        return Seen::Altered { why: "something was added" };
    }
    let place = |f: &str| event[f].as_str().unwrap_or("");
    let said = bytes(place("project_id"), place("room_id"), event["actor"]["id"].as_str().unwrap_or(""), request, at, &over, row);
    let public = crypto::hex_decode_lower(key).and_then(|k| <[u8; 32]>::try_from(k).ok());
    let sig = mark["sig"].as_str().and_then(crypto::hex_decode_lower).and_then(|s| <[u8; 64]>::try_from(s).ok());
    match (public, sig) {
        (Some(public), Some(sig)) if crypto::ed25519_verify(&public, &said, &sig) =>
            Seen::Unaltered { machine: signer.name.clone(), once: json!([signer.fleet, place("project_id"), event["actor"]["id"], request]).to_string(), at },
        _ => broken,
    }
}
