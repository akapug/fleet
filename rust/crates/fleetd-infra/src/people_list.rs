
use crate::crypto::sha256_hex;
use serde_json::Value;
use std::fmt::Write as _;
use std::path::Path;

pub const KEY: &str = "console.visitors";
/// In the place of a login: he comes by a link of the owner's alone.
pub const NO_LOGIN: &str = "-";

/// The role he holds in one project of this Fleet (owner, admin, member, viewer), and whether his words may ask its agents for
/// work, which a viewer's never may.
#[derive(Clone, Debug, PartialEq)]
pub struct Grant { pub project: String, pub role: String, pub work: bool }

/// One person of the list, as his line stands at this request.
#[derive(Clone, Debug)]
pub struct Listed {
    /// Tailscale's login and stable node ID of the device he came from, or his browser's own; empty for a line
    /// read from the setting alone.
    pub binding: String,
    pub login: String,
    pub name: String,
    /// His for good: a new name or login leaves it, and what is his alone goes by it. A line without one is of the first form
    /// of this list, and has it from its login.
    pub id: String,
    /// The account of a linked site that is his too, as SITE#NUMBER: each site answers for itself, so a number without its site is
    /// nobody's. It ties him (fleetd-console http/linked_door.rs) while that site vouches the login was not taken over by another;
    /// empty for none. It never becomes his id here, and gives nothing of itself: what he holds there he holds beside this line,
    /// each grant whole.
    pub account: String,
    pub grants: Vec<Grant>,
    pub rooms: Vec<String>,
    pub agents: Vec<String>,
    /// Whether he may write in the rooms and to the agents named for him; without it he reads.
    pub talk: bool,
    /// When the owner let him into the rooms named for him, in epoch seconds: what was said there before is not his to read. A
    /// line that does not say it is as old as its first reading at the console, and never opens the whole past.
    pub since: Option<i64>,
    /// His last day or moment, as the owner wrote it; empty for none.
    pub until: String,
    ends: Option<f64>,
    /// Whether this console takes his writes at all.
    pub writes: bool,
}

/// Whether this is an id as a line of the list has it: nobody else's looks so.
pub fn is_id(id: &str) -> bool { id.split_once('-').is_some_and(|(sort, rest)| matches!(sort, "v" | "p") && rest.len() == 24 && rest.bytes().all(|b| b.is_ascii_hexdigit())) }

fn words(list: &str) -> Vec<String> { list.split(',').filter(|w| !w.is_empty()).map(str::to_owned).collect() }

impl Grant {
    /// `PROJECT:member:work`. Without the last word he talks and asks for no work.
    fn read(word: &str) -> Option<Self> {
        let mut parts = word.split(':');
        let (project, role) = (parts.next().filter(|p| !p.is_empty())?, parts.next().filter(|r| matches!(*r, "owner" | "admin" | "member" | "viewer"))?);
        let work = match parts.next() { None | Some("talk") => false, Some("work") => role != "viewer", Some(_) => return None };
        parts.next().is_none().then(|| Self { project: project.to_owned(), role: role.to_owned(), work })
    }

    fn line(&self) -> String { format!("{}:{}:{}", self.project, self.role, if self.work { "work" } else { "talk" }) }

    fn says(&self) -> String {
        format!("{} in {}{}", self.role, self.project, if self.role == "viewer" { "" } else if self.work { ", may ask its agents for work" } else { ", asks its agents for nothing" })
    }
}

impl Listed {
    /// A day counts to its end, UTC. A line with a word that is not one of these is nobody's. A "-" stands for no
    /// login.
    pub fn read(line: &str) -> Option<Self> {
        let mut words_of = line.split_whitespace();
        let (login, name) = (words_of.next()?, words_of.next()?);
        // No dash: his rooms with agents are named by it (chat/visitor.rs).
        if !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) || name.len() > 24 { return None; }
        let mut one = Self {
            binding: String::new(), login: login.to_owned(), name: name.to_owned(), id: format!("v-{}", &sha256_hex(login.as_bytes())[..24]),
            account: String::new(), grants: Vec::new(), rooms: Vec::new(), agents: Vec::new(), talk: false, since: None, until: String::new(), ends: None, writes: true,
        };
        for word in words_of {
            match word.split_once('=') {
                Some(("id", id)) if is_id(id) => one.id = id.to_owned(),
                Some(("account", id)) if !id.is_empty() && one.account.is_empty() => one.account = id.to_owned(),
                Some(("role", held)) => one.grants = words(held).iter().map(|word| Grant::read(word)).collect::<Option<_>>()?,
                Some(("rooms", names)) => one.rooms = words(names),
                Some(("agents", names)) => one.agents = words(names),
                Some(("since", from)) => one.since = Some(crate::time::parse_ts_epoch(from)?.floor() as i64),
                Some(("until", end)) => one.until = end.to_owned(),
                None if word == "talk" => one.talk = true,
                None if word == "look" => one.talk = false,
                _ => return None,
            }
        }
        if one.grants.iter().enumerate().any(|(n, grant)| one.grants[..n].iter().any(|other| other.project == grant.project)) { return None; }
        one.ends = match one.until.as_str() {
            "" if !one.grants.is_empty() => None,
            end => Some(crate::time::parse_ts_epoch(end)? + if end.contains(['T', 't']) { 0.0 } else { 86_400.0 }),
        };
        Some(one)
    }

    pub fn line(&self) -> String {
        let mut out = format!("{} {} id={}", self.login, self.name, self.id);
        if !self.account.is_empty() { let _ = write!(out, " account={}", self.account); }
        if !self.grants.is_empty() { let _ = write!(out, " role={}", self.grants.iter().map(Grant::line).collect::<Vec<_>>().join(",")); }
        if !self.rooms.is_empty() || !self.agents.is_empty() {
            let _ = write!(out, " rooms={} agents={} {}", self.rooms.join(","), self.agents.join(","), if self.talk { "talk" } else { "look" });
        }
        if let Some(since) = self.since { let _ = write!(out, " since={}", crate::time::epoch_ts(since)); }
        if !self.until.is_empty() { let _ = write!(out, " until={}", self.until); }
        out
    }

    /// The moment his line ends; none for one without an end.
    pub fn ends(&self) -> Option<f64> { self.ends }

    pub fn over(&self) -> bool { self.ends.is_some_and(|end| crate::time::now_epoch() >= end) }

    /// Everybody the list lets in now. A login, a name, an id or an account that stands in a second line is nobody's, and so is a line
    /// whose last day is over.
    pub fn standing(list: Option<&Value>) -> Vec<Self> {
        let read: Vec<Self> = lines(list).into_iter().filter_map(Self::read).collect();
        let meets = |one: &Self, other: &Self| (other.login == one.login && one.login != NO_LOGIN) || other.name == one.name || other.id == one.id || (other.account == one.account && !one.account.is_empty());
        read.iter().enumerate().filter(|(n, one)| !one.over() && !read.iter().enumerate().any(|(m, other)| m != *n && meets(one, other))).map(|(_, one)| one.clone()).collect()
    }

    /// Whoever's device Tailscale says it is by this login.
    pub fn find(list: Option<&Value>, login: &str, binding: &str) -> Option<Self> {
        let one = Self::standing(list).into_iter().find(|one| one.login == login && login != NO_LOGIN)?;
        Some(one.at(binding))
    }

    pub fn at(self, binding: &str) -> Self { Self { binding: binding.to_owned(), ..self } }

    /// What he is here, for his own page and for the owner's.
    pub fn says(&self) -> String { self.grants.iter().map(Grant::says).collect::<Vec<_>>().join("; ") }
}

pub fn lines(held: Option<&Value>) -> Vec<&str> { held.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect() }

/// The word that lets the person `id` ask the agents of `project` for work, as his rows and an agent's turn bear it. It names him
/// and the project, not his line: a new name or room of his ends no turn.
pub fn word(id: &str, project: &str) -> String { format!("{KEY}={id}#{project}") }

/// Whether `said` is such a word.
pub fn is_word(said: &str) -> bool { said.strip_prefix(KEY).is_some_and(|rest| rest.starts_with('=')) }

/// Whether the list lets him ask now, as [`word`] says it.
pub fn stands(list: Option<&Value>, said: &str) -> bool {
    Listed::standing(list).iter().any(|one| one.grants.iter().any(|grant| grant.work && word(&one.id, &grant.project) == said))
}

/// The list of the Fleet at `global` as it stands now; None where it does not read, which lets nobody in.
pub fn now(global: &Path) -> Option<Value> {
    let read = crate::settings_read::ShippedSettings::load(global);
    read.broken().is_none().then(|| read.value(KEY))
}
