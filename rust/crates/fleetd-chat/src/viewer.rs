//! The owner's marks and lanes stand where they always stood, without a word of whose they are. Another person's carry his key,
//! and his key comes from his id and from nothing else.

use crate::store::{agent_lane, is_person_lane, slug, ChatStore, DM_PREFIX};
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::text::person_lane;
use fleetd_infra::time::parse_ts_epoch;
use fleetd_room::people::{may, Of, Person, Right, To};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;

/// Whose marks and lanes these are: the owner's, or those of the person with this key.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Viewer(Option<String>);

impl Viewer {
    /// The owner of this computer.
    pub const OWNER: Viewer = Viewer(None);

    /// The one place a person becomes a key. The owner is who holds this computer (`people::may`) under the owner's own id:
    /// somebody else with the same right reads and marks for himself. A key goes by the id alone, so that whoever signs in here
    /// and later through a linked home under one id is one person with one set of marks, and a name he changes or shares with
    /// somebody changes nothing. The id's letters are there to be read; its hash tells apart ids that share them.
    pub fn of(who: &Person) -> Viewer {
        if who.id == crate::fleets::OWNER && may(who, Right { to: To::SetSetting, of: Of::Computer }) { return Self::OWNER; }
        Viewer(Some(key_of(&who.id)))
    }

    pub fn is_owner(&self) -> bool { self.0.is_none() }

    /// What tells his files from everybody else's; nothing for the owner.
    pub fn key(&self) -> Option<&str> { self.0.as_deref() }

    /// The lane an agent keeps with him, from the agent's own (`store::dm_room`).
    pub fn lane(&self, agent: &str) -> String {
        self.key().map_or_else(|| agent.to_owned(), |key| slug(&format!("{agent}--{key}")))
    }

    /// Where `asked` leads for him, or None for a lane that is somebody else's. An ordinary room is one place for everybody, and
    /// an agent's lane named by its own address is the one it keeps with him.
    pub fn place(&self, asked: &str) -> Option<String> {
        let room = slug(asked);
        if !room.starts_with(DM_PREFIX) { return Some(asked.to_owned()); }
        if !is_person_lane(&room) { return Some(self.lane(asked)); }
        self.sees(&room).then_some(room)
    }

    /// Whether `room`, by the name of its file, is one he may be shown: of the private lanes only those kept with him.
    pub fn sees(&self, room: &str) -> bool {
        !room.starts_with(DM_PREFIX) || person_lane(room).map(|(_, key)| key) == self.key()
    }

}

/// How far one place is open to him: whether he writes there, and for a friend the moment (epoch seconds) since which he reads
/// it. What was said before he was let in was said without him; None is all of it. `named`: it stands on his list before its first
/// word, and before its file: his project's own room, or a room named for him. `kept`: a room of his project that this Fleet keeps
/// for several ([`crate::shared_rooms`]), whose home judges what he does there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Open { pub writes: bool, pub since: Option<i64>, pub named: bool, pub kept: bool }

/// By whose eyes a room is read: his marks, the names he is called by, and what is open to him.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Eyes {
    pub whose: Viewer,
    pub names: Vec<String>,
    /// The rooms open to him by the names of their files, an agent by its own lane (`store::dm_room`), and how far; None is all
    /// of this computer's, which only the owner has.
    pub open: Option<BTreeMap<String, Open>>,
}

impl Eyes {
    /// The owner's, under his names (`needs_act::owner_names`).
    pub fn owner(names: Vec<String>) -> Eyes { Eyes { whose: Viewer::OWNER, names, open: None } }

    /// Whether `room`, by the name of its file, is one he may be shown: open to him, and no private lane but his own.
    pub fn sees(&self, room: &str) -> bool {
        self.whose.sees(room) && self.open.as_ref().is_none_or(|open| open.contains_key(agent_lane(room)))
    }

    /// Whether he may write in `room`, by the name of its file.
    pub fn writes(&self, room: &str) -> bool {
        self.whose.sees(room) && self.open.as_ref().is_none_or(|open| open.get(agent_lane(room)).is_some_and(|open| open.writes))
    }

    /// Since when he reads `room`, by the name of its file; None is from its first row.
    pub fn since(&self, room: &str) -> Option<i64> { self.open.as_ref()?.get(agent_lane(room))?.since }

    /// Whether what was said in `room` at `ts` is his to read. The one question about it, asked wherever rows are gathered:
    /// the page, the last word of a list, a parent that a newer row answers, a count, a search. A row's time is of whole
    /// seconds, so what was said within the second he was let in is left out, and so is what has no time that reads.
    pub fn hears(&self, room: &str, ts: &str) -> bool { self.since(room).is_none_or(|since| parse_ts_epoch(ts).is_some_and(|at| at.floor() as i64 > since)) }

    /// [`Viewer::place`], or None too for what is not open to him. No name asked is the list of what is, open to everybody.
    pub fn place(&self, asked: &str) -> Option<String> { self.whose.place(asked).filter(|place| place.is_empty() || self.open.is_none() || self.sees(&slug(place))) }

    /// Whether `row` is his own. The owner's rows go by his doors and his names; another person's say who wrote them
    /// (`ownerproof::person`), under whatever name he has.
    pub fn wrote(&self, row: &crate::render::Row) -> bool {
        match self.whose.key() {
            None => crate::needs_act::owner_message_with_names(row, &self.names),
            Some(key) => row.get("foreign").and_then(|f| f.get("person")?.get("id")?.as_str()).is_some_and(|id| key_of(id) == key),
        }
    }
}

/// `text::is_person_key` reads it back.
fn key_of(id: &str) -> String {
    let letters: String = id.chars().filter(char::is_ascii_alphanumeric).take(16).collect::<String>().to_ascii_lowercase();
    let letters = if letters.is_empty() { "p" } else { &letters };
    format!("{letters}-{}", &fleetd_infra::crypto::sha256_hex(id.as_bytes())[..12])
}

/// The lanes of the chat folder that are kept with a person, held while the folder's own time stands: a line written into a
/// lane does not change it, a new lane does.
static HELD: Mutex<Option<HashMap<PathBuf, (FileStamp, Vec<String>)>>> = Mutex::new(None);

/// The lanes `seat` keeps with people, under its former names too. Read at every tool boundary of every agent, so a home with
/// one person pays one look at the folder's time for it.
pub fn people_lanes(store: &ChatStore, seat: &str) -> Vec<String> {
    let dir = store.chat_dir.join("dm");
    let Ok(meta) = std::fs::symlink_metadata(&dir) else { return Vec::new() };
    let stamp = FileStamp::from_meta(&meta);
    let known = HELD.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|held| held.get(&dir).filter(|(at, _)| *at == stamp).map(|(_, lanes)| lanes.clone()));
    let all = match known {
        Some(lanes) => lanes,
        None => {
            let lanes: Vec<String> = crate::readop::partial_rooms(store, true).0.into_iter().filter(|lane| is_person_lane(lane)).collect();
            // A lane made within the clock's own step would leave the folder's time as it was read.
            if stamp.settled() { HELD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(dir, (stamp, lanes.clone())); }
            lanes
        }
    };
    if all.is_empty() { return all; }
    let own = crate::readop::own_dm_lanes(store, seat);
    all.into_iter().filter(|lane| own.contains(agent_lane(lane))).collect()
}
