//! Setting `chat.join_rooms` names the lines ([`Join`]); the front hands it to [`Lines::set`] when it starts and when a
//! setting changes. Empty: nothing of this crate runs.
//! One line: an event comes in (`wire`), what it asks of our agents is kept (`state`), the home hears that we have it, the
//! agent gets one row in our own chat (`rows`), and its answer goes back under an id that makes a repeat harmless (`line`).
//! A room that this Fleet keeps itself is no other case: [`Join::own`] is the line to our own console, so our own agents are
//! called there as every other Fleet's are.

mod far;
mod line;
mod open;
mod rows;
mod state;
mod wire;

pub use far::Joined;
pub use line::Line;
pub use open::open_questions;
pub use wire::{Curl, Home, Posted};

pub use state::{has_read, Disk};

use fleetd_room::ActorSort;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// One line, as a word of the setting says it: `PROJECT=URL`, and behind it `callers=IDS` ([`Callers`]), and `key=NAME` or
/// `room=ROOM` where the usual one does not fit. It joins one project of this Fleet to one home, for a key opens one project
/// there. NAME is what the line is called here: its key stands in the vault as `room-line-NAME`, its state in a file of that
/// name; as a rule it is PROJECT.
/// ROOM is the room of this Fleet where the questions arrive, as a rule `PROJECT-questions`.
/// `own=yes` says that this home is the project's own and this Fleet works for it: whom the home calls a member of the project
/// is one of ours here (`fleetd_infra::outside::who`). Without it everybody over the line is a guest.
#[derive(Clone, Debug, PartialEq)]
pub struct Join {
    pub name: String,
    pub url: String,
    pub project: String,
    pub room: String,
    pub callers: Callers,
    pub of_ours: bool,
}

/// Who over there may set an agent of this Fleet to work. The home has rules of its own for its room; this one is ours, and
/// whom it does not name is not let in, whatever that home says of him.
#[derive(Clone, Debug, PartialEq)]
pub enum Callers {
    /// Whom the home lets. For another home somebody has to say it: `callers=everyone`.
    Everyone,
    /// These and nobody else; empty is nobody. `callers=ID[,ID]`: an ID is a person's as the home writes it, and
    /// `agent/ID` an agent's.
    Named(Vec<(ActorSort, String)>),
}

const EVERYONE: &str = "everyone";
const AGENT: &str = "agent/";

impl Callers {
    fn read(list: &str) -> Option<Callers> {
        let ids: Vec<&str> = list.split(',').filter(|id| !id.is_empty()).collect();
        match ids.as_slice() {
            [EVERYONE] => Some(Callers::Everyone),
            ids if ids.contains(&EVERYONE) || ids.contains(&AGENT) => None,
            ids => Some(Callers::Named(ids.iter().map(|id| match id.strip_prefix(AGENT) {
                Some(agent) => (ActorSort::Agent, agent.to_owned()),
                None => (ActorSort::Person, (*id).to_owned()),
            }).collect())),
        }
    }

    /// The ONE place that decides it, by the sort and the id as the home wrote them, letter for letter. Who is not said, or
    /// has no id, is on no list.
    pub fn may_call(&self, sort: Option<&ActorSort>, id: &str) -> bool {
        match self {
            Callers::Everyone => true,
            Callers::Named(named) => !id.is_empty() && named.iter().any(|(is, named)| Some(is) == sort && named == id),
        }
    }

    pub fn nobody(&self) -> bool {
        matches!(self, Callers::Named(named) if named.is_empty())
    }
}

/// As the word of a line has it.
impl std::fmt::Display for Callers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Callers::Named(named) = self else { return f.write_str(EVERYONE) };
        let ids: Vec<String> = named.iter().map(|(sort, id)| format!("{}{id}", if *sort == ActorSort::Agent { AGENT } else { "" })).collect();
        f.write_str(&ids.join(","))
    }
}

/// How our room for the questions of a line is called, after the project, where its word names none.
const QUESTIONS: &str = "-questions";

/// The home that is this Fleet itself: its address and key are asked of [`Ground::own`], for both are new at each start.
pub const SELF: &str = "self";

impl Join {
    /// The word of the line to `project` in our own rooms; nobody has to write it into the setting.
    pub fn own(project: &str) -> String {
        let name: String = project.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(59).collect();
        format!("{project}={SELF} key={SELF}-{name}")
    }

    pub fn read(word: &str) -> Result<Join, String> {
        let bad = |why: &str| Err(format!("chat.join_rooms: {why}. A line is PROJECT=URL, who there may call our agents as callers=ID[,ID], and where they are not the usual ones key=NAME and room=ROOM; own=yes for the project's own home"));
        let mut parts = word.split_whitespace();
        let Some((project, url)) = parts.next().and_then(|first| first.split_once('=')).filter(|(project, _)| !project.is_empty()) else { return bad("a word without PROJECT=URL") };
        let (scheme, rest) = if url == SELF { ("https", SELF) } else { url.split_once("://").unwrap_or(("", "")) };
        // An address with a name and password in it is a secret in a setting.
        if rest.is_empty() || rest.contains(['@', '?', '#', '"', '\\']) {
            return bad("the URL is only a scheme, a host and a port");
        }
        if scheme != "https" && !(scheme == "http" && stays_near(rest)) {
            return bad("the key would go over an open network: https, or http to this computer or over the tailnet");
        }
        let (mut name, mut room, mut callers, mut of_ours) = (project.to_lowercase(), format!("{project}{QUESTIONS}"), None, false);
        for part in parts {
            match part.split_once('=') {
                Some(("key", given)) => name = given.to_owned(),
                Some(("room", given)) if !given.is_empty() => room = given.to_owned(),
                Some(("callers", given)) if callers.is_none() => match Callers::read(given) {
                    Some(read) => callers = Some(read),
                    None => return bad("callers=everyone stands alone, and agent/ID needs the ID"),
                },
                Some(("own", "yes")) => of_ours = true,
                _ => return bad("a part that is no key=NAME, no room=ROOM, no own=yes and no first callers=IDS"),
            }
        }
        // In the rooms this Fleet keeps itself its own rules hold. Nobody else is let in unless the word says so.
        let callers = callers.unwrap_or(if url == SELF { Callers::Everyone } else { Callers::Named(vec![]) });
        if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return bad("key=NAME, or the project's own name, is 1 to 64 small letters, digits and -");
        }
        if let Err(why) = fleetd_chat::postop::validate_room_name(&room) {
            return bad(&why);
        }
        if fleetd_chat::store::slug(&room).starts_with(fleetd_chat::store::DM_PREFIX) {
            return bad("ROOM cannot be a dm-* lane");
        }
        let room = room.strip_prefix('#').unwrap_or(&room).to_owned();
        Ok(Join { name, url: url.trim_end_matches('/').into(), project: project.into(), room, callers, of_ours })
    }
}

/// This computer, or a tailnet address (100.64.0.0/10), whose way is sealed already.
fn stays_near(rest: &str) -> bool {
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    host == "localhost" || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback() || (ip.octets()[0] == 100 && ip.octets()[1] & 0xC0 == 64))
}

/// Reads the key of one name from the vault.
pub type Key = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// Where our own console answers now, and the key this Fleet's line to one project there has. None: it does not answer yet.
pub type Own = Arc<dyn Fn(&str) -> Option<(String, String)> + Send + Sync>;

/// Rings an agent for a row that waits for its answer: seat, room, the row's id, when it was written, and whether that is just
/// now. It is asked again while the answer is out, and rings once in each run of the agent's program, for what a program was
/// told that then died was heard by nobody, and a few times more where an agent has forgotten it.
pub type Ring = Arc<dyn Fn(&str, &str, &str, i64, bool) + Send + Sync>;

/// What an agent's newest turn says of itself where its model refused it: the second that turn began, and the words that
/// say why. None: it ended well, still runs, will be tried again by itself, or this agent's program keeps no such account.
pub type Refused = Arc<dyn Fn(&str) -> Option<(i64, String)> + Send + Sync>;

/// What shows of the work of an agent here, asked once a question to it has waited. None: nothing of it can be seen.
pub type Watch = Arc<dyn Fn(&str) -> Option<fleetd_seats::working::Signs> + Send + Sync>;

/// Where this Fleet keeps its things.
#[derive(Clone)]
pub struct Ground {
    pub global: PathBuf,
    pub state_root: PathBuf,
    pub chat_dir: PathBuf,
    pub key: Key,
    pub own: Own,
    pub ring: Ring,
    pub refused: Refused,
    pub watch: Watch,
}

/// The lines that run now, by the word that asked for each.
pub struct Lines {
    ground: Ground,
    joined: Option<Arc<Joined>>,
    running: BTreeMap<String, Arc<AtomicBool>>,
}

impl Lines {
    pub fn new(ground: Ground) -> Lines {
        Lines { ground, joined: None, running: BTreeMap::new() }
    }

    /// The rooms these lines join are shown there too, but for those of [`SELF`], which are read beside us.
    pub fn showing(mut self, joined: Arc<Joined>) -> Lines {
        self.joined = Some(joined);
        self
    }

    /// Makes what runs what `words` say: ends a line whose word is gone, starts one that is new. A line that is ending
    /// holds its lock until it has ended, and a new one of that name waits for it.
    /// -> whether something changed, or the first word that is no line; the others run.
    pub fn set(&mut self, words: &[String]) -> Result<bool, String> {
        let before = self.running.len();
        self.running.retain(|word, stop| {
            let stays = words.contains(word);
            stop.store(!stays, Ordering::Relaxed);
            if let (false, Some(joined), Ok(join)) = (stays, &self.joined, Join::read(word)) { joined.close(&join.name); }
            stays
        });
        let (mut changed, mut wrong) = (self.running.len() != before, None);
        for word in words {
            if self.running.contains_key(word) {
                continue;
            }
            let started = Join::read(word).and_then(|join| {
                if self.running.keys().any(|other| Join::read(other).is_ok_and(|o| o.name == join.name)) {
                    return Err(format!("chat.join_rooms: two lines are called {}; give the second one a key=NAME of its own", join.name));
                }
                let (stop, ground) = (Arc::new(AtomicBool::new(false)), self.ground.clone());
                let seen = Arc::clone(&stop);
                let far = self.joined.as_ref().filter(|_| join.url != SELF).map(|joined| joined.begin(&join));
                let run = move || fleetd_infra::dutyio::fold("fleetd-room-line", || {
                    if join.callers.nobody() {
                        eprintln!("fleetd room line {}: nobody there can call an agent here, for its word in chat.join_rooms names nobody. callers=ID[,ID] in that word lets these in, as callers=github:mia (an agent there: agent/ID); callers=everyone lets in whom that home lets", join.name);
                    }
                    // A fault of ours in one event must not end the line without a word.
                    while std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| line::keep_open(&join, &ground, far.as_ref(), &seen))).is_err() {
                        eprintln!("fleetd room line {}: it broke off and starts again in a minute", join.name);
                        std::thread::sleep(std::time::Duration::from_secs(60));
                    }
                });
                std::thread::Builder::new().name("fleetd-room-line".into()).spawn(run).map_err(|e| format!("room line: no thread: {e}"))?;
                Ok(stop)
            });
            match started {
                Ok(stop) => {
                    self.running.insert(word.clone(), stop);
                    changed = true;
                }
                Err(why) => wrong = wrong.or(Some(why)),
            }
        }
        wrong.map_or(Ok(changed), Err)
    }
}

impl Drop for Lines {
    fn drop(&mut self) {
        for (word, stop) in &self.running {
            stop.store(true, Ordering::Relaxed);
            if let (Some(joined), Ok(join)) = (&self.joined, Join::read(word)) { joined.close(&join.name); }
        }
    }
}
