//! Setting `chat.join_rooms` names the lines ([`Join`]); the front hands it to [`Lines::set`] when it starts and when a
//! setting changes. Empty: nothing of this crate runs.
//! One line: an event comes in (`wire`), what it asks of our agents is kept (`state`), the home hears that we have it, the
//! agent gets one row in our own chat (`rows`), and its answer goes back under an id that makes a repeat harmless (`line`).
//! A room that this Fleet keeps itself is no other case: [`Join::own`] is the line to our own console, so our own agents are
//! called there as every other Fleet's are.

mod cards;
mod far;
mod line;
mod look;
mod named;
mod notes;
mod open;
mod own_talk;
mod rows;
mod say;
mod follow;
mod state;
mod speech;
mod wire;

pub use cards::Stands;
pub use far::Joined;
pub use follow::{replaces_self, JoinChange};
pub use line::Line;
pub use look::{look_missing, shown_to, Looks, Picture};
pub use named::{names, offered, said, Agents};
pub use notes::{Headline, MorningRead, MorningSource};
pub use open::open_questions;
pub use own_talk::{OwnTalks, OWN_TALK_KEY};
pub use rows::plain as plain_name;
pub use say::say;
pub use wire::{Curl, Home, Posted};

pub use state::{has_read, left_out, opened, standing_cards, writes_as, vouched, Disk};

use fleetd_room::ActorSort;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// One line, as a word of the setting says it: `PROJECT=URL`, and behind it `callers=IDS` ([`Callers`]), and `key=NAME` or
/// `room=ROOM` where the usual one does not fit. `agents=NAMES` offers agents of other projects of ours beside its own ([`named`]). It joins one project of this Fleet to one home, for a key opens one project
/// there. NAME is what the line is called here: its key stands in the vault as `room-line-NAME`, its state in a file of that
/// name; as a rule it is PROJECT.
/// ROOM is the room of this Fleet where the questions arrive, as a rule `PROJECT-questions`.
/// `notes=ROOM`, a room of the home by its name or id, gets the lead's away headline; without it none leaves.
/// Whether the home is the project's own is no word of it: [`OwnHome`]. Over every other line everybody is a guest, but for
/// the members that the owner lets in by naming the project over there ([`Join::pair`]) in `chat.members_may_ask`.
#[derive(Clone, Debug, PartialEq)]
pub struct Join {
    pub name: String,
    pub url: String,
    pub project: String,
    pub room: String,
    pub callers: Callers,
    pub agents: Vec<String>,
    pub notes: Option<String>,
}

/// The home that this Fleet works for: whom it lets work with its agents is one of ours here (`fleetd_infra::outside::who`),
/// and every member where it says no role. A box says it by how it starts its fleetd, and nobody by a setting: whoever may
/// write `chat.join_rooms` could make strangers ours. So no code here asks the environment; the serving fleetd reads
/// it once and hands it in, and a program that an agent starts has none, whatever its environment says.
#[derive(Clone, Debug, Default)]
pub struct OwnHome(Option<String>);

impl OwnHome {
    /// `url` as the fleetd was started with it; what is no address of a home names none.
    pub fn new(url: &str) -> OwnHome {
        OwnHome(address(url))
    }

    pub fn is(&self, join: &Join) -> bool {
        self.0.is_some() && self.0 == address(&join.url)
    }
}

/// An address of http or https in one spelling: small letters up to the path, no port that goes without saying, no slash at the end.
fn address(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim_end_matches('/').split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let usual = match scheme.as_str() { "https" => ":443", "http" => ":80", _ => return None };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix(usual).unwrap_or(&host);
    (!host.is_empty()).then(|| format!("{scheme}://{host}{path}"))
}

/// Who over there may set an agent of this Fleet to work, beside the rules that the home has for its room.
#[derive(Clone, Debug, PartialEq)]
pub enum Callers {
    /// The word has no list: the home says which PEOPLE may, beside each message (`Voice::may_ask`), and is believed only while
    /// `chat.members_may_ask` names that very project there. No agent, no guest and no program.
    Home,
    /// Whomever and whatever the home lets. For another home somebody has to say it: `callers=everyone`.
    Everyone,
    /// These and nobody else, whatever the home says of others; empty is nobody. `callers=ID[,ID]`: an ID is a person's as the home writes it, and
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

    /// Whether a list lets him in, by the sort and the id as the home wrote them, letter for letter. Who is not said, or has no
    /// id, is on none.
    pub fn may_call(&self, sort: Option<&ActorSort>, id: &str) -> bool {
        match self {
            Callers::Home => false,
            Callers::Everyone => true,
            Callers::Named(named) => !id.is_empty() && named.iter().any(|(is, named)| Some(is) == sort && named == id),
        }
    }

    /// Whether anybody may call by this list who could not by `had`.
    pub fn widens(&self, had: &Callers) -> bool {
        match (self, had) {
            (_, Callers::Everyone) | (Callers::Home, Callers::Home) => false,
            (Callers::Named(now), Callers::Named(had)) => now.iter().any(|who| !had.contains(who)),
            (Callers::Named(now), Callers::Home) => !now.is_empty(),
            _ => true,
        }
    }
}

/// As the word of a line has it, with the space before it; nothing where it has no list.
impl std::fmt::Display for Callers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids = match self {
            Callers::Home => return Ok(()),
            Callers::Everyone => EVERYONE.to_owned(),
            Callers::Named(named) => named.iter().map(|(sort, id)| format!("{}{id}", if *sort == ActorSort::Agent { AGENT } else { "" })).collect::<Vec<_>>().join(","),
        };
        write!(f, " callers={ids}")
    }
}

/// How our room for the questions of a line is called, after the project, where its word names none.
const QUESTIONS: &str = "-questions";

/// The setting of his Yes to "Show this Fleet": one word of [`Join::pair`] for each project whose home gets the picture ([`Looks`])
/// and his own open cards. Only the owner's press writes it.
pub const LOOK_KEY: &str = "chat.home_look";
/// The setting of his Yes to "What I write there counts as typed here": exact keys, explicit home accounts and project exceptions.
pub use fleetd_infra::outside::OWNER_WRITES_THERE;

/// A malformed list might hide a refusal. Do not inherit by falling back to a shipped empty list.
fn site_words(said: &fleetd_chat::settings::Settings, key: &str) -> Option<serde_json::Value> {
    if let Some(raw) = said.try_foreign(key).ok()? {
        if !raw.as_array().is_some_and(|words| words.iter().all(serde_json::Value::is_string))
            && fleetd_infra::settings_keyed::parse_delta(&raw).is_none() { return None; }
    }
    said.lookup(key)
}


/// The home that is this Fleet itself: its address and key are asked of [`Ground::own`], for both are new at each start.
pub const SELF: &str = "self";

impl Join {
    /// The word of the line to `project` in our own rooms; nobody has to write it into the setting.
    pub fn own(project: &str) -> String {
        let name: String = project.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(59).collect();
        format!("{project}={SELF} key={SELF}-{name}")
    }

    /// The old setting word and its replacement. Re-read the old restrictions from the setting: the owner may have
    /// edited them since the line started. An implicit SELF word has no setting to remove.
    pub fn rejoined(&self, words: &[String], new: &str, ids: &BTreeMap<String, String>) -> Option<(Option<String>, String)> {
        let mut named = words.iter().filter_map(|word| {
            let join = Join::read(word).ok()?;
            (join.name == self.name).then_some((word, join))
        });
        let mut old = None;
        for (word, join) in &mut named {
            if join.project != self.project || (join.url != self.url && join.url != new) { return None; }
            if join.url == self.url { old = Some((word, join)); }
        }
        let (was, join) = match old {
            Some((word, join)) => (Some(word.clone()), join),
            None if self.url == SELF && !words.iter().any(|word| Join::read(word).is_ok_and(|join| join.name == self.name)) => (None, self.clone()),
            None => return None,
        };
        let callers = join.follow_callers(ids);
        let mut next = format!("{}={new}", join.project);
        if join.name != join.project.to_lowercase() { next.push_str(&format!(" key={}", join.name)); }
        if join.room != format!("{}{QUESTIONS}", join.project) { next.push_str(&format!(" room={}", join.room)); }
        next.push_str(&callers.to_string());
        if !join.agents.is_empty() { next.push_str(&format!(" agents={}", join.agents.join(","))); }
        if let Some(notes) = &join.notes { next.push_str(&format!(" notes={notes}")); }
        Some((was, next))
    }

    pub(crate) fn follow_callers(&self, ids: &BTreeMap<String, String>) -> Callers {
        fn valid(sort: &ActorSort, id: &str) -> bool {
            !id.is_empty() && !id.contains(|c: char| c == ',' || c.is_control() || c.is_whitespace())
                && (*sort == ActorSort::Agent || (id != EVERYONE && !id.starts_with(AGENT)))
        }
        let named = match &self.callers {
            Callers::Named(named) => named,
            _ if self.url == SELF => {
                let owner = ids.get(fleetd_chat::fleets::OWNER).filter(|id| valid(&ActorSort::Person, id));
                return Callers::Named(owner.map(|id| (ActorSort::Person, id.clone())).into_iter().collect());
            }
            other => return other.clone(),
        };
        Callers::Named(named.iter().filter_map(|(sort, old)| {
            let id = if old == fleetd_chat::fleets::OWNER {
                if *sort == ActorSort::Person { ids.get(old)? } else { old }
            } else { ids.get(old).unwrap_or(old) };
            valid(sort, id).then(|| (sort.clone(), id.clone()))
        }).collect())
    }

    /// PROJECT=URL#ID, as `chat.members_may_ask` names one project over there and who writes that setting writes it: ID is that
    /// home's own for the project its key opened, letter for letter, so a key for another one there does not stand for it.
    pub fn pair(&self, id: &str) -> String {
        format!("{}={}#{id}", self.project, self.url)
    }

    /// [`Join::pair`], the account there that he said is his, and the mark of the key that this account made for our line
    /// ([`Home::key_mark`]), even under a home-wide Yes: another key or account always needs its own proof. None where one of them is no single word.
    pub fn writes_there(&self, id: &str, account: &str, key: &str) -> Option<String> {
        let one = |word: &str| !word.is_empty() && !word.contains(|c: char| c.is_whitespace() || c.is_control());
        [id, account, key].into_iter().all(one).then(|| format!("{} person={account} key={key}", self.pair(id)))
    }

    /// The home as the records name it: its address without the scheme.
    pub(crate) fn host(&self) -> &str {
        self.url.split_once("://").map_or(self.url.as_str(), |(_, host)| host)
    }

    /// PROJECT, URL and ID of such a word; no PROJECT has a = in it and no URL a # ([`Join::read`]).
    pub fn apart(word: &str) -> Option<(&str, &str, &str)> {
        let (project, rest) = word.split_once('=')?;
        let (url, id) = rest.split_once('#')?;
        Some((project, url, id))
    }

    pub fn read(word: &str) -> Result<Join, String> {
        let bad = |why: &str| Err(format!("chat.join_rooms: {why}. A line is PROJECT=URL, who alone there may call our agents as callers=ID[,ID], agents of other projects of ours beside its own as agents=NAME[,NAME], and where they are not the usual ones key=NAME and room=ROOM"));
        let mut parts = word.split_whitespace();
        let Some((project, url)) = parts.next().and_then(|first| first.split_once('=')).filter(|(project, _)| !project.is_empty()) else { return bad("a word without PROJECT=URL") };
        let (scheme, rest) = if url == SELF { ("https", SELF) } else { url.split_once("://").unwrap_or(("", "")) };
        // An address with a name and password in it is a secret in a setting.
        if rest.is_empty() || rest.contains(['@', '?', '#', '"', '\\']) {
            return bad("the URL is only a scheme, a host and a port");
        }
        if scheme != "https" && !(scheme == "http" && stays_near(rest)) {
            return bad(&open_network(rest));
        }
        let (mut name, mut room, mut callers, mut agents, mut notes) = (project.to_lowercase(), format!("{project}{QUESTIONS}"), None, vec![], None);
        for part in parts {
            match part.split_once('=') {
                Some(("key", given)) => name = given.to_owned(),
                Some(("room", given)) if !given.is_empty() => room = given.to_owned(),
                Some(("callers", given)) if callers.is_none() => match Callers::read(given) {
                    Some(read) => callers = Some(read),
                    None => return bad("callers=everyone stands alone, and agent/ID needs the ID"),
                },
                Some(("agents", given)) if agents.is_empty() => match named::names(given) {
                    Some(read) => agents = read,
                    None => return bad("agents=NAME[,NAME] names agents of this Fleet as their seats are called"),
                },
                // A box of before wrote it. Its line still reads, and the word makes nobody ours ([`OwnHome`]).
                Some(("own", "yes")) => {}
                Some(("notes", given)) if !given.is_empty() => notes = Some(given.trim_start_matches('#').to_owned()),
                _ => return bad("a part that is no key=NAME, no room=ROOM, no notes=ROOM and no first callers=IDS or agents=NAMES"),
            }
        }
        // In the rooms this Fleet keeps itself its own rules hold.
        let callers = callers.unwrap_or(if url == SELF { Callers::Everyone } else { Callers::Home });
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
        Ok(Join { name, url: url.trim_end_matches('/').into(), project: project.into(), room, callers, agents, notes })
    }
}

/// This computer, or a tailnet address (100.64.0.0/10), whose way is sealed already.
fn stays_near(rest: &str) -> bool {
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    host == "localhost" || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback() || (ip.octets()[0] == 100 && ip.octets()[1] & 0xC0 == 64))
}

/// A name is not looked up here: what to type instead of one that is not a number of the tailnet.
fn open_network(rest: &str) -> String {
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    let why = "the key would go over an open network: https, or http to this computer or over the tailnet".to_owned();
    let lower = host.to_ascii_lowercase();
    let tailnet = lower.strip_suffix(".net").and_then(|h| h.strip_suffix(".ts")).is_some_and(|name| !name.is_empty());
    let plain = !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    if tailnet && plain { format!("{why}; a name is not looked up here: give its https address, or its number (tailscale ip -4 {host})") } else { why }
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

/// The address of our own console, as the owner opens it; None: it does not answer yet.
pub type Console = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub type Keep = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

/// Gives the word of a line in `chat.join_rooms` the new address of its room ([`Join::rejoined`]); done already is done.
pub type Rejoin = Arc<dyn Fn(&Join, &str, JoinChange<'_>) -> Result<(), String> + Send + Sync>;

/// Where this Fleet keeps its things.
#[derive(Clone)]
pub struct Ground {
    pub global: PathBuf,
    pub state_root: PathBuf,
    pub chat_dir: PathBuf,
    pub key: Key,
    pub own: Own,
    pub console: Console,
    pub ring: Ring,
    pub refused: Refused,
    pub watch: Watch,
    pub keep: Keep,
    pub rejoin: Rejoin,
    pub own_home: OwnHome,
}

impl Ground {
    /// Check the current home and permission while holding the same lock as key publication.
    /// Return a snapshot: no lock is held over the network.
    fn permitted_key(&self, join: &Join, may: &dyn Fn() -> bool) -> Option<String> {
        let _publication = fleetd_infra::fs::LockGuard::try_exclusive(&self.global.join("room-join.lock")).ok()?;
        if !may() { return None; }
        (self.key)(&format!("room-line-{}", join.name)).ok().map(|key| key.trim().to_owned())
    }
}

/// The lines that run now, by the word that asked for each.
pub struct Lines {
    ground: Ground,
    joined: Option<Arc<Joined>>,
    headline: Option<Headline>,
    morning: Option<MorningSource>,
    running: BTreeMap<String, Arc<AtomicBool>>,
}

impl Lines {
    pub fn new(ground: Ground) -> Lines {
        Lines { ground, joined: None, headline: None, morning: None, running: BTreeMap::new() }
    }

    /// Where the lines read what a lead's away headline says.
    pub fn saying(mut self, headline: Headline) -> Lines {
        self.headline = Some(headline);
        self
    }

    pub fn noting(mut self, morning: MorningSource) -> Lines {
        self.morning = Some(morning);
        self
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
                let (seen, headline, morning) = (Arc::clone(&stop), self.headline.clone(), self.morning.clone());
                let far = self.joined.as_ref().filter(|_| join.url != SELF).map(|joined| joined.begin(&join, ground.own_home.is(&join)));
                let run = move || fleetd_infra::dutyio::fold("fleetd-room-line", || {
                    // A fault of ours in one event must not end the line without a word.
                    while std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| line::keep_open(&join, &ground, far.as_ref(), headline.as_ref(), morning.as_ref(), &seen))).is_err() {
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
