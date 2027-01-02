//! The book is one 0600 file, `shared-fleets.json` in the state root. It holds a token's hash and the one project it opens,
//! never the token: that stands once, in the file `admit` was given for it. Every request and every open line reads the book
//! again, so a Fleet that is dismissed is out at the next look.

use crate::names::is_seat_token;
use crate::ownerclock::OwnerClock;
use crate::settings::Settings;
use fleetd_infra::crypto::{ed25519_public_key, hex_encode, random_bytes, sha256_hex, token_equal};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_room::people;
use fleetd_room::wire::{machine_key, AgentName, AgentsView, MachineView};
use fleetd_room::{word_key, Agent, Answer, By, Caller, Entry, Home, Look, Op, OwnAgents, Page, Post, Refusal, Reply, Request, Sort, Speaker, Via, Visit};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the door and the verbs ask of the home of the shared rooms.
pub trait SharedHome: Send + Sync {
    /// The projects that have a shared room here.
    fn projects(&self) -> Vec<String>;
    /// The rooms configured for `project` (empty if unknown).
    fn rooms(&self, _project: &str) -> Vec<String> { Vec::new() }
    fn ask(&self, project: &str, request: &Request) -> Result<Reply, String>;
    /// Moves after every commit, in whatever project.
    fn change(&self) -> u64;
    /// Commit a signed local Fleet seat row when `room` belongs to this shared home, bumping [`Self::change`]. Answers
    /// the lines the poster is told (the names its words asked of that this home holds nobody of), the row, and whether it wrote.
    fn post_signed_row_for_room(
        &self,
        room: &str,
        signed_row: &serde_json::Map<String, Value>,
        caller: &crate::postop::Caller,
    ) -> Result<Option<(Vec<String>, serde_json::Map<String, Value>, bool)>, String>;
    /// Ends the questions here that nobody answered in their project's time (the rule `call_ends_after_hours`), one row for
    /// each room. No agent and no person is called by it.
    fn end_old_calls(&self, now: u64) -> Result<(), String> {
        let home = the_home();
        for project in self.projects() {
            loop {
                let request = Request { caller: home.clone(), op: Op::EndOldWork, now, fresh: Shared::fresh()? };
                if !matches!(self.ask(&project, &request)?, Reply::New(_)) {
                    break;
                }
            }
        }
        Ok(())
    }
    /// The signed address for an admitted follower. Called by Shared::move_poll after admission is rechecked.
    fn move_word(&self, _fleet: AdmittedFollower<'_>) -> Result<Option<serde_json::Value>, String> { Ok(None) }
    /// The sentence of a project that a newer Fleet keeps, of which nothing is written here.
    fn shut(&self, _project: &str) -> Option<String> { None }
    /// Register a non-blocking wake callback for committed rows whose `Commit.tell` names `OWNER`.
    fn bind_owner_tell(&self, _sink: Arc<dyn Fn(crate::shared_rooms::OwnerTell) + Send + Sync>) {}
    /// Pending `OwnerTell` rows persisted in shared project state (zero syscalls when no rooms are shared).
    fn pending_owner_tells(&self) -> Vec<crate::shared_rooms::OwnerTell> { Vec::new() }
    /// Mark `entry_ids` in `project_id` as durably told/settled so restarts never push them again.
    fn mark_owner_told(&self, _project_id: &str, _entry_ids: &[String]) -> Result<bool, String> { Ok(false) }
}

/// A home of shared rooms as the owner's own page reads it: the one beside us ([`Shared`]), and those far away that a line of
/// ours joined (fleetd-line).
pub trait ReadHome: Send + Sync {
    /// By these the page asks; no two homes have the same.
    fn projects(&self) -> Vec<String>;
    /// Whether `room` is one of this project's, also while its home does not answer.
    fn keeps(&self, project: &str, room: &str) -> bool;
    /// Moves when something to read has changed.
    fn change(&self) -> u64;
    fn ask(&self, project: &str, me: &Caller, op: Op) -> Result<Reply, String>;
    /// Where the room is when its home is far away; none beside us. He is nobody there by our key, so no word, answer or sign
    /// of his goes out that way.
    fn away(&self, _project: &str, _room: &str) -> Option<Away> { None }
    /// What is held in memory of a home far away, for a search of its words. What changed there is asked first, until
    /// `until` at the latest. Beside us the newest page of each room is read.
    fn memory(&self, _project: &str, _until: Instant) -> Option<Memory> { None }
    /// As [`SharedHome::shut`].
    fn shut(&self, _project: &str) -> Option<String> { None }
    /// A local room's confirmed SELF successor: line prefix and translated id. This only
    /// selects a target; `lent` still decides whether this turn may read it.
    fn successor(&self, _store: &crate::store::ChatStore, _seat: &str, _room: &str) -> Option<(String, String)> { None }
    /// What an agent of ours may read of a home far away, which is less than the line's key reads: the rooms that all of
    /// its project read and those whose own list holds it, as the home says now, and with `room` (its id or name there) the
    /// rows of that one. With `asked_by`, by what a member came in, only the rooms all of the project reads, and only of
    /// that line. None: the line brings no such agent there, or it may read no such room. Err: the home gave no
    /// answer and what is held may be old, or it does not say who reads its rooms. Beside us an agent reads the rooms of its
    /// own Fleet and none of these.
    /// No seat: the owner himself at his terminal, who reads what his own page shows: every room the line's key is shown.
    fn lent(&self, _project: &str, _seat: Option<&str>, _room: Option<&str>, _asked_by: Option<&fleetd_infra::outside::LetInBy>, _until: Instant) -> Result<Option<Lent>, String> { Ok(None) }
    /// One explicitly named joined room only. No fallback to searching under a different identity.
    fn search_room(&self, _query: RoomSearch<'_>) -> Result<Option<Lent>, String> { Err("joined search is unsupported".into()) }
}

/// One budget for the initial room list, all search pages and their permission rechecks.
/// The page and CLI share it; an earlier caller deadline still wins.
pub const JOINED_SEARCH_LIMIT: Duration = Duration::from_secs(15);

/// The caller of an ordinary joined read. Only the owner's page and terminal have no seat.
pub struct RoomSearch<'a> {
    pub meaning: bool,
    pub project: &'a str,
    pub room: &'a str,
    pub words: &'a str,
    pub seat: Option<&'a str>,
    pub asked_by: Option<&'a fleetd_infra::outside::LetInBy>,
    pub current: &'a dyn Fn() -> bool,
    pub until: Instant,
}

/// [`ReadHome::lent`]: the rooms by the name a read takes (`PROJECT:ID`) and their name there, and the rows asked for.
pub struct Lent {
    pub host: String,
    pub rooms: Vec<(String, String)>,
    pub rows: Vec<(Entry, Option<Look>)>,
}

/// How many newest rows of one room [`ReadHome::memory`] reads of a home beside us. The same number the page's note names.
pub const MEMORY_PAGE: u64 = 200;

/// [`ReadHome::memory`]: the home as it showed itself (none before it did), the rows held of its rooms, whether
/// something there is not in them, and whether a room's page stopped at its limit with older rows standing beyond it.
pub struct Memory {
    pub home: Option<Home>,
    pub rows: Vec<(Entry, Option<Look>)>,
    pub behind: bool,
    /// A room's page stopped at its limit: older messages of that room are not in `rows`.
    pub truncated: bool,
}

/// A room whose home is far away.
#[derive(Clone, Debug, PartialEq)]
pub struct Away {
    pub host: String,
    /// The room's own page there.
    pub page: String,
    /// The home has not answered since then (unix seconds).
    pub since: Option<f64>,
}

impl ReadHome for Shared {
    fn projects(&self) -> Vec<String> { self.home.projects() }
    fn shut(&self, project: &str) -> Option<String> { self.home.shut(project) }
    fn keeps(&self, project: &str, room: &str) -> bool { self.home.rooms(project).iter().any(|r| r == room) }
    fn change(&self) -> u64 { self.home.change() }
    fn ask(&self, project: &str, me: &Caller, op: Op) -> Result<Reply, String> { self.ask(project, me, op) }
    fn memory(&self, project: &str, _: Instant) -> Option<Memory> {
        self.memory_for(project, &owner(OWNER.into()), |_| true)
    }
}

impl Shared {
    /// Read the home and its pages as the same person, narrowing to their open rooms before asking for any rows.
    pub fn memory_for(&self, project: &str, me: &Caller, sees: impl Fn(&str) -> bool) -> Option<Memory> {
        let Ok(Reply::Said(Answer::Home(mut home))) = self.ask(project, me, Op::Home) else { return Some(Memory { home: None, rows: Vec::new(), behind: true, truncated: false }) };
        home.rooms.retain(|room| sees(&room.id));
        let (mut rows, mut behind, mut truncated) = (Vec::new(), false, false);
        for room in &home.rooms {
            match self.ask(project, me, Op::Page { room: Some(room.id.clone()), feed: false, page: Page { limit: Some(MEMORY_PAGE), from: None } }) {
                Ok(Reply::Said(Answer::Page(got))) => {
                    truncated |= got.more;
                    rows.extend(got.rows.into_iter().map(|e| { let look = got.looks.get(&e.n).cloned(); (e, look) }));
                }
                _ => behind = true,
            }
        }
        Some(Memory { home: Some(*home), rows, behind, truncated })
    }
}

/// What the book says of one token.
#[derive(Serialize, Deserialize)]
struct Key {
    /// Empty for a visitor: a program from before there were visits opens nothing to it, not everything for good.
    hash: String,
    /// The Fleet names its agents itself; else they are those `admit` named.
    #[serde(default)]
    own_agents: bool,
    /// The public key of its computer, as that Fleet said it itself: shown to the others here, believed by nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine: Option<String>,
    /// The [`Stay`] of a visitor as it was written. One that does not read, whatever of it, lets nobody in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stay: Option<Value>,
}

/// A visitor's token, and what it opens until when.
#[derive(Serialize, Deserialize)]
struct Stay {
    hash: String,
    visit: Visit,
}

impl Key {
    fn new(hash: String, own_agents: bool, visit: Option<&Visit>) -> Result<Key, String> {
        let Some(visit) = visit else { return Ok(Key { hash, own_agents, machine: None, stay: None }) };
        let stay = serde_json::to_value(Stay { hash, visit: visit.clone() }).map_err(|e| e.to_string())?;
        Ok(Key { hash: String::new(), own_agents, machine: None, stay: Some(stay) })
    }

    /// The hash of its token, and of a visitor what it may. None: it does not read.
    fn read(&self) -> Option<(String, Option<Visit>)> {
        match &self.stay {
            None => Some((self.hash.clone(), None)),
            Some(stay) => Stay::deserialize(stay).ok().map(|stay| (stay.hash, Some(stay.visit))),
        }
    }

    /// [`Self::read`] of one that opens something now.
    fn opens(&self, now: u64) -> Option<(String, Option<Visit>)> {
        self.read().filter(|(hash, visit)| !hash.is_empty() && visit.as_ref().is_none_or(|visit| now < visit.until))
    }

    /// Of a visitor whose time is over: its token's hash and its visit.
    fn over(&self, now: u64) -> Option<(String, Visit)> {
        self.read().and_then(|(hash, visit)| Some((hash, visit.filter(|visit| visit.until <= now)?)))
    }
}

fn now_ms() -> u64 { (fleetd_infra::time::now_epoch() * 1000.0) as u64 }

/// The home itself, where it writes a row by its clock.
fn the_home() -> Caller {
    Caller { id: "fleet".into(), name: "Fleet".into(), sort: Sort::Service, by: By::Key, via: Via::Fleet, caller: None, visit: None }
}
/// By Fleet, then by the one project a token opens.
type Book = BTreeMap<String, BTreeMap<String, Key>>;

#[derive(Deserialize)]
struct OldFleet {
    hash: String,
    #[serde(default)]
    projects: BTreeSet<String>,
}
type OldBook = BTreeMap<String, OldFleet>;

/// The book lock is held while the keeper signs. Only Shared::move_poll can attest admission.
pub struct AdmittedFollower<'a> {
    peer: &'a Fleet,
    pub(crate) machine: Option<String>,
    pub(crate) can_return: bool,
    pub(crate) returning: Option<String>,
    pub(crate) book: &'a Path,
}

impl AdmittedFollower<'_> {
    pub(crate) fn fleet(&self) -> &Fleet { self.peer }
}

/// A Fleet as one token lets it in.
#[derive(Clone, Debug, PartialEq)]
pub struct Fleet {
    pub id: String,
    /// The one its token opens.
    pub project: String,
    own_agents: bool,
    hash: String,
    /// What it may, and until when, while it is here for a time.
    pub visit: Option<Visit>,
}

impl Fleet {
    /// A receipt belongs to this admission, not a later invitation with the same name and computer.
    pub(crate) fn move_mark(&self) -> String {
        sha256_hex(format!("room-return/1\0{}\0{}\0{}\0{}", self.project, self.id, self.own_agents, self.hash).as_bytes())
    }

    /// Whether it was here for a time, and that is over now.
    pub fn over(&self) -> bool { self.visit.as_ref().is_some_and(|visit| visit.until <= now_ms()) }
}

/// The book of admitted Fleets; none when there is no file. A file in the first shape reads as that shape and is
/// folded into this one: each project it opened gets the token's hash, and it named no agents itself.
fn read_book(book: &Path) -> Result<Book, String> {
    match read_no_follow(book, 1 << 20, false) {
        Ok((bytes, _)) => match serde_json::from_slice(&bytes) {
            Ok(book) => Ok(book),
            Err(_) => match serde_json::from_slice::<OldBook>(&bytes) {
                Ok(old) => Ok(old
                    .into_iter()
                    .map(|(fleet, held)| {
                        let keys = held
                            .projects
                            .into_iter()
                            .map(|project| (project, Key { hash: held.hash.clone(), own_agents: false, machine: None, stay: None }))
                            .collect();
                        (fleet, keys)
                    })
                    .collect()),
                Err(_) => Err("the book of admitted Fleets does not read".into()),
            },
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Book::new()),
        Err(e) => Err(format!("the book of admitted Fleets does not read: {e}")),
    }
}

/// The Fleets let into the rooms of `project` that this Fleet keeps, each with the hash of its token there.
pub fn admitted(state_root: &Path, project: &str) -> Result<Vec<(String, String)>, String> {
    let book = read_book(&state_root.join(BOOK))?;
    Ok(book.into_iter().filter_map(|(fleet, keys)| {
        let key = keys.into_iter().find(|(theirs, _)| theirs.eq_ignore_ascii_case(project))?.1;
        Some((fleet, key.read().map(|(hash, _)| hash).unwrap_or_default()))
    }).collect())
}

/// The computers of the Fleets let into `project`, as they named themselves. Offers alone: who knows one says so himself.
pub fn offered(state_root: &Path, project: &str) -> Result<Vec<MachineView>, String> {
    let book = read_book(&state_root.join(BOOK))?;
    Ok(book.into_iter().filter(|(fleet, _)| fleet != LOCAL_FLEET_ID).filter_map(|(fleet, keys)| {
        let its = keys.into_iter().find(|(theirs, _)| theirs.eq_ignore_ascii_case(project))?.1;
        // One whose visit is over has no computer here.
        let key = its.opens(now_ms()).and(its.machine)?;
        Some(MachineView { old_fleet: None, name: fleet.clone(), fleet, key })
    }).collect())
}

const BOOK: &str = "shared-fleets.json";

/// Where the book of admitted Fleets stands: whoever clears up after the visits looks again when it changes.
pub fn fleets_book_path(state_root: &Path) -> PathBuf { state_root.join(BOOK) }

/// Take-in can preserve permanent full-history readers; visits and incomplete entries are not such grants.
pub(crate) fn move_admissions(state_root: &Path, project: &str) -> Result<Vec<(String, Option<String>, bool)>, String> {
    Ok(move_peers(state_root, project)?.into_iter().map(|(peer, machine, full)| (peer.id, machine, full)).collect())
}

/// Include the exact admission for comparison with the poll, not just the public roster.
pub(crate) fn move_peers(state_root: &Path, project: &str) -> Result<Vec<(Fleet, Option<String>, bool)>, String> {
    Ok(read_book(&fleets_book_path(state_root))?.into_iter().filter_map(|(fleet, projects)| {
        let key = projects.get(project)?;
        let full_history = key.stay.is_none() && !key.hash.is_empty();
        let machine = key.machine.as_deref().and_then(machine_key).filter(|hex| {
            fleetd_infra::crypto::hex_decode_lower(hex).and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
                .is_some_and(|public| fleetd_infra::crypto::valid_public_key(&public))
        });
        let peer = Fleet { id: fleet, project: project.to_owned(), hash: key.hash.clone(), own_agents: key.own_agents, visit: None };
        Some((peer, machine, full_history))
    }).collect())
}

pub(crate) fn lock_move_admissions(state_root: &Path) -> Result<LockGuard, String> {
    book_lock(&fleets_book_path(state_root))
}

fn book_lock(book: &Path) -> Result<LockGuard, String> {
    LockGuard::exclusive_until(&book.with_extension("lock"), Instant::now() + Duration::from_secs(5), Duration::from_millis(50))
        .map_err(|e| format!("another change of the admitted Fleets is running ({e})"))
}

/// The home, and who may come to it from outside.
pub struct Shared {
    pub home: Arc<dyn SharedHome>,
    /// The homes far away, for the owner's page alone: nothing of them is served at this home's door.
    pub joined: Option<Arc<dyn ReadHome>>,
    book: PathBuf,
    /// Of this are made the tokens of this Fleet's own line; it lives as long as this program, in no file. None when the
    /// computer gave nothing random: then nobody comes in as [`LOCAL_FLEET_ID`].
    secret: Option<String>,
}

/// The owner, on his own console's page.
pub fn owner(name: String) -> Caller {
    Caller { id: OWNER.into(), name, sort: Sort::Person, by: By::Typed, via: Via::Page, caller: None, visit: None }
}
/// The owner, from an address where no device of his is known. A word carries only what is known: this is a program's, not typed.
pub fn owner_unproven(name: String) -> Caller { Caller { by: By::Key, via: Via::Api, ..owner(name) } }
/// Somebody of the owner's list of people, on his own page of this console: the console says who he is, by his line, and the
/// project's team what he may there ([`crate::shared_rooms`] keeps it by that list). None for an id the list gives nobody, so for
/// the owner's and an agent's.
pub fn listed_person(id: &str, name: &str) -> Option<Caller> {
    fleetd_infra::people_list::is_id(id).then(|| Caller { id: id.to_owned(), ..owner(name.to_owned()) })
}
/// His id in every project this home begins.
pub const OWNER: &str = "owner";
/// The owner of this computer, as somebody signed in on it.
pub fn local_owner() -> people::Person {
    people::Person { id: OWNER.into(), name: OWNER.into(), role: people::Role::Owner, by: people::By::Local }
}
/// The id this Fleet's own agents stand under in the rooms it keeps. No other Fleet may have it.
pub use fleetd_room::LOCAL_FLEET_ID;

impl Shared {
    pub fn new(home: Arc<dyn SharedHome>, state_root: &Path) -> Shared {
        let secret = random_bytes::<32>().ok().map(|bytes| hex_encode(&bytes));
        Shared { home, joined: None, book: state_root.join(BOOK), secret }
    }

    pub fn with_joined(self, joined: Arc<dyn ReadHome>) -> Shared { Shared { joined: Some(joined), ..self } }

    /// The token of this Fleet's own line to one project, for that line alone: never into a file, a log or an answer.
    pub fn own_token(&self, project: &str) -> Option<String> {
        self.secret.as_ref().map(|secret| sha256_hex(format!("{secret} {project}").as_bytes()))
    }

    /// Every token that opens the door; this Fleet's own too, whatever the file says of its id.
    fn known(&self) -> Result<Vec<Fleet>, String> {
        let (projects, now) = (self.home.projects(), now_ms());
        let mut all = vec![];
        for (id, keys) in self.read()?.into_iter().filter(|(id, _)| id != LOCAL_FLEET_ID) {
            all.extend(
                keys.into_iter()
                    .filter(|(project, _)| projects.iter().any(|p| p == project))
                    .filter_map(|(project, key)| {
                        let (hash, visit) = key.opens(now)?;
                        Some(Fleet { id: id.clone(), project, own_agents: key.own_agents, hash, visit })
                    }),
            );
        }
        for project in projects {
            let Some(token) = self.own_token(&project) else { break };
            all.push(Fleet { id: LOCAL_FLEET_ID.into(), project, own_agents: true, hash: sha256_hex(token.as_bytes()), visit: None });
        }
        Ok(all)
    }

    /// One question to one project, now.
    pub fn ask(&self, project: &str, caller: &Caller, op: Op) -> Result<Reply, String> { self.ask_as(project, caller, op, Self::fresh()?) }

    /// What a new row's id ends with; nobody can know it before.
    pub fn fresh() -> Result<String, String> { random_bytes::<8>().map(|bytes| hex_encode(&bytes)).map_err(|e| e.to_string()) }

    /// [`Self::ask`] with a [`Self::fresh`] of the caller's own, who keeps something by it before the row stands.
    pub fn ask_as(&self, project: &str, caller: &Caller, op: Op, fresh: String) -> Result<Reply, String> {
        self.home.ask(project, &Request { caller: caller.clone(), op, now: now_ms(), fresh })
    }

    /// Whose this token is. Every one is compared, each in the same time.
    pub fn fleet(&self, token: &str) -> Result<Option<Fleet>, String> {
        let hash = sha256_hex(token.as_bytes());
        Ok(self.known()?.into_iter().fold(None, |found, fleet| if token_equal(&fleet.hash, &hash) { Some(fleet) } else { found }))
    }

    /// How this Fleet stands in its project now; none when it is out.
    pub fn entry(&self, held: &Fleet) -> Result<Option<Fleet>, String> {
        Ok(self.known()?.into_iter().find(|now| now.id == held.id && now.project == held.project))
    }

    /// Never sign for a name from the body, a dismissed Fleet, or an expired visit.
    pub fn move_poll(&self, fleet: &Fleet, follow: Option<&str>) -> Result<Option<serde_json::Value>, String> {
        let _held = self.lock()?;
        if self.entry(fleet)?.as_ref() != Some(fleet) { return Err("no longer admitted".into()); }
        // v2 keeps the old join until it can check a return signed by this keeper.
        let (version, rest) = follow.and_then(|s| s.split_once(' ')).unwrap_or_default();
        let (key, returning) = match (version, rest.split_once(' ')) {
            ("1" | "2", None) => (rest, None),
            ("2", Some((key, id))) if fleetd_infra::crypto::is_lower_hex(id, 32) => (key, Some(id.to_owned())),
            _ => ("", None),
        };
        let machine = machine_key(key);
        let can_return = version == "2" && machine.is_some();
        self.home.move_word(AdmittedFollower { peer: fleet, machine, can_return, returning, book: &self.book })
    }

    fn read(&self) -> Result<Book, String> { read_book(&self.book) }

    fn write(&self, book: &Book) -> Result<(), String> {
        let bytes = serde_json::to_vec(book).map_err(|e| e.to_string())?;
        replace_atomic(&self.book, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the book of admitted Fleets: {e}"))
    }

    /// One change of the book and of the agents at a time.
    fn lock(&self) -> Result<LockGuard, String> { book_lock(&self.book) }

    /// The project as its owner sees it.
    fn look(&self, project: &str) -> Result<Home, String> {
        match self.ask(project, &owner(OWNER.into()), Op::Home)? {
            Reply::Said(Answer::Home(home)) => Ok(*home),
            _ => Err(format!("{project} did not say what stands in it")),
        }
    }

    /// The agents that run on this Fleet are `theirs` from now on, for the time of its `visit` when it is on one. -> the ids that are another Fleet's, left out; or why the rules refuse.
    fn set_agents(
        &self,
        by: &Caller,
        project: &str,
        fleet: &str,
        (theirs, visit): (&[AgentName], Option<&Visit>),
        why: &str,
        strict: bool,
    ) -> Result<Result<Vec<String>, Refusal>, String> {
        let list = theirs.iter().map(|a| Agent { id: a.id.clone(), name: a.name.clone(), fleet_id: fleet.into(), runs_on: Some(fleet.into()), paid_by: None, reads_answers: false, visit: visit.cloned() }).collect();
        match self.ask(project, by, Op::Agents(OwnAgents { fleet_id: fleet.into(), list, more: false, strict, reason: why.into() }))? {
            Reply::New(_) | Reply::Said(Answer::Same) => {
                let held = self.look(project)?.agents;
                let stands = |a: &AgentName| held.iter().any(|h| h.fleet_id == fleet && word_key(&a.id) == word_key(&h.id));
                Ok(Ok(theirs.iter().filter(|a| !stands(a)).map(|a| a.id.clone()).collect()))
            }
            Reply::Said(Answer::No(why)) => Ok(Err(why)),
            _ => Err(format!("{project} did not take the change of its agents")),
        }
    }

    /// Those of these agents whose id, in whatever letters, an agent of another Fleet has.
    fn others(&self, project: &str, fleet: &str, agents: &[AgentName]) -> Result<Vec<String>, String> {
        let held = self.look(project)?.agents;
        Ok(agents
            .iter()
            .filter(|a| held.iter().any(|h| h.fleet_id != fleet && word_key(&a.id) == word_key(&h.id)))
            .map(|a| a.id.clone())
            .collect())
    }

    /// The computers behind the project of `fleet` that are not its own: those of the others, and this one.
    pub fn machines(&self, fleet: &Fleet) -> Result<Vec<MachineView>, String> {
        let root = self.book.parent().unwrap_or(Path::new("."));
        // Read alone: whoever asks what stands here makes no key.
        let seed = crate::machinekey::seed(root).map_err(|e| format!("the machine key does not read: {e}"))?;
        let mut all = offered(root, &fleet.project)?;
        all.extend(seed.map(|seed| MachineView { old_fleet: None, fleet: LOCAL_FLEET_ID.into(), name: fleet.project.clone(), key: hex_encode(&ed25519_public_key(&seed)) }));
        all.retain(|machine| machine.fleet != fleet.id);
        Ok(all)
    }

    /// What a Fleet says of its computer with its list of agents, for as long as it has one here. The list goes on without it.
    fn keep_machine(&self, fleet: &Fleet, machine: Option<&str>) {
        let machine = machine.and_then(machine_key);
        let keep = || -> Result<(), String> {
            let mut book = self.read()?;
            match book.get_mut(&fleet.id).and_then(|keys| keys.get_mut(&fleet.project)).filter(|key| key.machine != machine) {
                Some(key) => key.machine = machine,
                None => return Ok(()),
            }
            self.write(&book)
        };
        if let Err(why) = keep() { eprintln!("shared rooms: the key of {}'s computer was not kept: {why}", fleet.id); }
    }

    /// `agents` are all that stand on this Fleet now, in the project its token opens; for one admitted with names there is no such
    /// thing. `machine` is the key of its computer, which counts for both.
    pub fn name_agents(&self, fleet: &Fleet, by: &Caller, agents: &[AgentName], machine: Option<&str>) -> Result<Result<AgentsView, Refusal>, String> {
        let machine = machine.filter(|_| !agents.is_empty());
        if !fleet.own_agents {
            // Its answer is the same whether its key was kept or not.
            let held = self.lock();
            if held.is_ok() && self.entry(fleet).is_ok_and(|now| now.as_ref() == Some(fleet)) { self.keep_machine(fleet, machine); }
            return Ok(Err(Refusal::NotFound));
        }
        let distinct = agents.iter().enumerate().all(|(i, a)| {
            agents[i + 1..].iter().all(|b| word_key(&a.id) != word_key(&b.id))
        });
        if agents.len() > AGENTS_MAX || !distinct || !agents.iter().all(sound) {
            return Ok(Err(Refusal::Bad("at most 200 agents, each once: an id as a seat's name, a name of 1 to 80 signs in one line".into())));
        }
        let _held = self.lock()?;
        // Dismissed just now: its agents are out, and stay out.
        if self.entry(fleet)?.as_ref() != Some(fleet) { return Ok(Err(Refusal::SignIn)); }
        self.keep_machine(fleet, machine);
        let done = self.set_agents(by, &fleet.project, &fleet.id, (agents, fleet.visit.as_ref()), &format!("{} named the agents it has now", fleet.id), false)?;
        Ok(done.map(|left_out| AgentsView { agents: agents.len() - left_out.len(), left_out }))
    }

    fn admit(&self, by: &Caller, ask: Admit<'_>, settings: &Settings) -> Result<Vec<String>, String> {
        let Admit { fleet, project, agents, token_file, visit } = ask;
        if fleet.eq_ignore_ascii_case(LOCAL_FLEET_ID) {
            return Err(format!("{LOCAL_FLEET_ID} is this Fleet's own id in its rooms; nothing was changed"));
        }
        if fleet.eq_ignore_ascii_case(OWNER) {
            return Err(format!("{OWNER} is the owner's id in its rooms; nothing was changed"));
        }
        let projects = self.home.projects();
        if !projects.iter().any(|p| p == project) {
            return Err(format!("no room of {project} is shared; chat.shared_rooms names rooms of: {}", projects.join(", ")));
        }
        let _held = self.lock()?;
        if let Some(taken) = self.others(project, fleet, &agents)?.first() {
            return Err(format!("{taken} is already the id of another agent in {project}"));
        }
        let mut book = self.read()?;
        // One whose time is over has no token any more.
        let held = book.get_mut(fleet).and_then(|keys| keys.remove(project));
        let machine = held.as_ref().and_then(|key| key.machine.clone());
        let known = held.and_then(|key| key.opens(now_ms()));
        let home = self.look(project)?;
        let visit = visit.map(|ask| ask.of(&home, known.as_ref().and_then(|(_, visit)| visit.as_ref()), settings)).transpose()?;
        let token = match (token_file, &known) {
            (Some(path), _) => {
                let key = crate::machinekey::public_hex(self.book.parent().unwrap_or(Path::new("."))).map_err(|e| format!("the machine key does not read ({e}); nothing was changed"))?;
                Some((path, new_token(path, &format!("machine {LOCAL_FLEET_ID}={key} {project}"))?))
            }
            (None, Some(_)) => None,
            (None, None) => return Err(format!("{fleet} has no token for {project} yet: --token-file PATH says where it goes, a file that does not exist yet")),
        };
        // One that names them itself keeps those it has until it does, on the terms it is here on now.
        let stand: Vec<AgentName> = if agents.is_empty() {
            home.agents.iter().filter(|a| a.fleet_id == fleet).map(|a| AgentName { id: a.id.clone(), name: a.name.clone() }).collect()
        } else {
            agents.clone()
        };
        // Also none: what a visit left there that is over goes now.
        let set = self.set_agents(by, project, fleet, (&stand, visit.as_ref()), &format!("{fleet} was let in"), true)
            .and_then(|done| done.map(|_| ()).map_err(refusal_text));
        let done = set.and_then(|()| {
            // A new token may go to another computer.
            let (hash, machine) = token.as_ref().map_or_else(|| (known.map(|(hash, _)| hash).unwrap_or_default(), machine), |(_, token)| (sha256_hex(token.as_bytes()), None));
            let key = Key { machine, ..Key::new(hash, agents.is_empty(), visit.as_ref())? };
            book.entry(fleet.to_owned()).or_default().insert(project.to_owned(), key);
            self.write(&book)
        });
        if let Err(why) = done {
            if let Some((path, _)) = token { let _ = std::fs::remove_file(path); }
            return Err(why);
        }
        let names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
        let with = if names.is_empty() { "and names its agents itself".into() } else { format!("with {}", names.join(", ")) };
        let mut lines = vec![format!("fleet room: {fleet} is let into {project} {with}")];
        if let Some(visit) = &visit { lines.push(format!("  {}; then its token opens nothing and its agents leave", visit_words(visit, settings))); }
        match token {
            Some((path, _)) => lines.extend([
                format!("  its token for {project} is in {} and nowhere else: give it to that Fleet by a way only it reads, then delete the file", path.display()),
                "  the file also tells the other side how to know this computer: `fleet room join` reads both from it".into(),
            ]),
            None => lines.push("  it keeps the token it has".into()),
        }
        Ok(lines)
    }

    /// The book first: from then on the token opens nothing, and an open line ends at its next look. Without a project, all of them.
    fn dismiss(&self, by: &Caller, fleet: &str, only: Option<&str>) -> Result<Vec<String>, String> {
        let _held = self.lock()?;
        let mut book = self.read()?;
        let mut keys = book.remove(fleet).unwrap_or_default();
        let (known, now, mut visits) = (keys.len(), now_ms(), vec![]);
        let mut out = BTreeMap::new();
        for (project, key) in std::mem::take(&mut keys) {
            if only.is_some_and(|only| only != project) { keys.insert(project, key); continue; }
            // A visit is over now, and stands so until its rooms have heard it.
            if let Some((hash, Some(visit))) = key.read() {
                let visit = Visit { until: now.min(visit.until), ..visit };
                out.insert(project.clone(), Key::new(hash.clone(), key.own_agents, Some(&visit))?);
                visits.push((project, hash, visit));
            }
        }
        let known = known - keys.len();
        let over: Vec<String> = out.keys().cloned().collect();
        keys.extend(out);
        let out = known;
        if !keys.is_empty() { book.insert(fleet.into(), keys); }
        if out > 0 { self.write(&book)?; }
        let mut agents = 0;
        for project in self.home.projects().iter().filter(|p| only.is_none_or(|only| only == *p)) {
            // Also what an earlier try left there.
            let theirs = self.look(project).map_err(|why| half(fleet, &why))?.agents.iter().filter(|a| a.fleet_id == fleet).count();
            // Those of a visit whose time is over stand in no list, and leave all the same.
            if theirs == 0 && !visits.iter().any(|(visited, ..)| visited == project) { continue; }
            self.set_agents(by, project, fleet, (&[], None), &format!("{fleet} was dismissed"), false)
                .and_then(|done| done.map(|_| ()).map_err(refusal_text))
                .map_err(|why| half(fleet, &why))?;
            agents += theirs;
        }
        for (project, hash, visit) in &visits { self.say_over(project, fleet, hash, visit).map_err(|why| half(fleet, &why))?; }
        if !over.is_empty() {
            forget(&mut book, fleet, |project| over.iter().any(|p| p == project));
            self.write(&book)?;
        }
        let place = only.unwrap_or("every project");
        if out == 0 && agents == 0 { return Err(format!("no Fleet {fleet} is let into {}", only.unwrap_or("any project"))); }
        Ok(vec![format!("fleet room: {fleet} is out of {place}: its token there opens nothing, its open lines end, and {agents} of its agents left the rooms")])
    }

    /// Says once in each room of a visit that it is over.
    fn say_over(&self, project: &str, fleet: &str, hash: &str, visit: &Visit) -> Result<(), String> {
        if !self.home.projects().iter().any(|p| p == project) { return Ok(()); }
        let first = format!("visit-over-{}", &sha256_hex(format!("{hash} over").as_bytes())[..16]);
        for (n, room) in visit.rooms.iter().enumerate() {
            let request_id = if n == 0 { first.clone() } else { format!("{first}-{}", &sha256_hex(room.as_bytes())[..16]) };
            let post = Post::Message { body: format!("{fleet}'s visit is over."), mentions: vec![], reply_to: None, thread: false, attachments: vec![], meld: None, from: Speaker::default() };
            match self.ask(project, &the_home(), Op::Post { room: room.clone(), request_id, post, mark: None })? {
                Reply::New(_) | Reply::Said(Answer::Repeat(_) | Answer::No(Refusal::NotFound)) => {}
                Reply::Said(Answer::No(why)) => return Err(refusal_text(why)),
                _ => return Err(format!("{project} did not take the end of the visit")),
            }
        }
        Ok(())
    }

    /// Clears up after the visits that are over: their agents leave, one line in each of their rooms says so, and the book
    /// forgets them. Nobody waits for it: their tokens open nothing from the end on. -> when the next one ends (ms).
    pub fn end_visits(&self) -> Result<Option<u64>, String> {
        let projects = self.home.projects();
        let here = |project: &String| projects.iter().any(|p| p == project);
        let over = |book: &Book| -> Vec<(String, String, String, Visit)> {
            let now = now_ms();
            let keys = book.iter().flat_map(|(fleet, keys)| keys.iter().map(move |(project, key)| (fleet, project, key)));
            keys.filter(|(_, project, _)| here(project)).filter_map(|(fleet, project, key)| key.over(now).map(|(hash, visit)| (fleet.clone(), project.clone(), hash, visit))).collect()
        };
        let mut book = self.read()?;
        let mut failed = None;
        if !over(&book).is_empty() {
            let _held = self.lock()?;
            book = self.read()?;
            for (fleet, project, hash, visit) in over(&book) {
                let done = self.set_agents(&the_home(), &project, &fleet, (&[], None), &format!("{fleet}'s visit is over"), false)
                    .and_then(|done| done.map(|_| ()).map_err(refusal_text))
                    .and_then(|()| self.say_over(&project, &fleet, &hash, &visit));
                match done {
                    Ok(()) => {
                        forget(&mut book, &fleet, |p| p == project);
                        self.write(&book)?;
                    }
                    // The others are cleared up all the same.
                    Err(why) => failed = failed.or(Some(format!("{fleet} in {project}: {why}"))),
                }
            }
        }
        if let Some(why) = failed { return Err(why); }
        Ok(book.values().flatten().filter(|(project, _)| here(project)).filter_map(|(_, key)| key.read()?.1).map(|visit| visit.until).min())
    }

    fn fleets(&self, settings: &Settings) -> Result<Vec<String>, String> {
        let book = self.read()?;
        let mut lines = vec![];
        for project in self.home.projects() {
            let home = self.look(&project)?;
            lines.push(format!("{project}: {}", home.rooms.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")));
            for (fleet, key) in book.iter().filter_map(|(fleet, keys)| Some((fleet, keys.get(&project)?))) {
                let agents: Vec<String> = home.agents.iter().filter(|a| a.fleet_id == *fleet).map(|a| format!("{} ({})", a.name, a.id)).collect();
                let agents = if agents.is_empty() { "no agent".into() } else { agents.join(", ") };
                let stay = match key.read() {
                    None => "; how long it may stay does not read, so nobody is let in: dismiss it, then let it in again".to_owned(),
                    Some((_, Some(visit))) if visit.until <= now_ms() => "; its visit is over".to_owned(),
                    Some((_, Some(visit))) => format!("; {}", visit_words(&visit, settings)),
                    Some((_, None)) => String::new(),
                };
                lines.push(format!("  Fleet {fleet}: {agents}{}{stay}", if key.own_agents { "; it names them itself" } else { "" }));
            }
        }
        if lines.is_empty() { lines.push("no room is shared".into()); }
        Ok(lines)
    }
}

/// Takes from the book what `fleet` has in these projects.
fn forget(book: &mut Book, fleet: &str, of: impl Fn(&str) -> bool) {
    let Some(keys) = book.get_mut(fleet) else { return };
    keys.retain(|project, _| !of(project));
    if keys.is_empty() { book.remove(fleet); }
}

/// Until when, where and with what right somebody visits, on the owner's clock.
fn visit_words(visit: &Visit, settings: &Settings) -> String {
    let until = OwnerClock::of(settings).when_epoch(visit.until.div_ceil(1000) as i64);
    let calls = if visit.may_call { "may call our agents" } else { "answers who calls it" };
    format!("it visits {} until {until}, reads what is said there from its coming on, and {calls}", visit.rooms.join(", "))
}

/// How many agents one Fleet may have in a project.
const AGENTS_MAX: usize = 200;
fn refusal_text(why: Refusal) -> String {
    match why {
        Refusal::Bad(why) => why.into_owned(),
        Refusal::NotFound => "project is not shared".into(),
        Refusal::NewerRules => "this project was written under newer rules".into(),
        other => format!("{other:?}"),
    }
}
/// Whether an agent can stand under this: an id that can be called, a name that is one plain line.
fn sound(agent: &AgentName) -> bool {
    let name = agent.name.as_str();
    is_seat_token(&agent.id) && !name.trim().is_empty() && name.chars().count() <= 80 && !name.chars().any(fleetd_room::breaks_a_line)
}

fn half(fleet: &str, why: &str) -> String {
    format!("{fleet}'s token opens nothing any more, but its agents still stand in the record ({why}); run it again")
}

/// A new token, in a new file that its owner alone reads. An existing file, a link too, is left as it is.
fn new_token(path: &Path, after: &str) -> Result<String, String> {
    let token = hex_encode(&random_bytes::<32>().map_err(|e| e.to_string())?);
    let mut file = open_no_follow(path, std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| format!("the token file {} was not made: {e}", path.display()))?;
    writeln!(file, "{token}\n{after}").and_then(|()| file.sync_all()).map_err(|e| { let _ = std::fs::remove_file(path); format!("the token file {}: {e}", path.display()) })?;
    Ok(token)
}

struct Admit<'a> {
    fleet: &'a str,
    project: &'a str,
    /// None: the Fleet names them itself.
    agents: Vec<AgentName>,
    token_file: Option<&'a Path>,
    /// None: it is let in for good.
    visit: Option<Asked<'a>>,
}

/// A visit as it was typed.
struct Asked<'a> {
    until: &'a str,
    /// None named: the one room of the project.
    rooms: Vec<&'a str>,
    may_call: bool,
}

impl Asked<'_> {
    /// The visit from now on. One that runs goes on where it began, unless it comes into a room it was not in.
    fn of(&self, home: &Home, runs: Option<&Visit>, settings: &Settings) -> Result<Visit, String> {
        let now = fleetd_infra::time::now_epoch() as i64;
        let until = if self.until == "tomorrow" { Some(now + 86_400) } else { crate::askdue::hour_at(self.until, now, &crate::askdue::zone(settings)) };
        let until = until.filter(|until| *until > now);
        if until.is_some_and(|until| until - now > 30 * 86_400) {
            return Err("a visit can last at most 30 days; nothing was changed".into());
        }
        let until = until.and_then(|until| u64::try_from(until).ok()?.checked_mul(1000));
        let until = until.ok_or_else(|| format!("--until {} is no time ahead: tomorrow (this hour), 3h, 2d, \"6 PM\" or 2027-01-02T18:00:00Z; nothing was changed", self.until))?;
        let there: Vec<&str> = home.rooms.iter().map(|room| room.id.as_str()).collect();
        let named: Vec<&str> = self.rooms.iter().map(|room| room.trim_start_matches('#')).collect();
        let rooms: BTreeSet<&str> = match (named.is_empty(), there.as_slice()) {
            (true, [one]) => [*one].into(),
            (true, _) => return Err(format!("into which room: --room ROOM, one of {}; nothing was changed", there.join(", "))),
            (false, _) => named.into_iter().collect(),
        };
        if let Some(room) = rooms.iter().find(|room| !there.contains(room)) {
            return Err(format!("no room {room} is shared there: {}; nothing was changed", there.join(", ")));
        }
        let after = runs.filter(|visit| rooms.iter().all(|room| visit.rooms.iter().any(|r| r == room))).map_or(home.head, |visit| visit.after);
        Ok(Visit { rooms: rooms.into_iter().map(str::to_owned).collect(), after, until, may_call: self.may_call })
    }
}

const USAGE: &str = "usage: fleet room admit FLEET --project P --agent SEAT[=NAME] [--agent SEAT[=NAME] ...] [--token-file PATH]
       fleet room admit FLEET --project P --own-agents [--token-file PATH]
       fleet room admit FLEET --project P --until WHEN [--room ROOM ...] [--may-call] --own-agents|--agent SEAT ... [--token-file PATH]
       fleet room dismiss FLEET [--project P]
       fleet room fleets
       fleet room join HOME-URL PROJECT [callers=ID,...]  our PROJECT joins a room that another Fleet keeps, and these alone there may call its agents
       fleet room agents PROJECT [add|drop NAME,...]  agents of our other projects that can be called there too
       fleet room leave PROJECT
       fleet room move PROJECT --to URL [--apply | --give-up | --back]  offline only; without a flag, look without writing
       fleet room knows PROJECT  the computers behind PROJECT's room, known and new; the six groups of a new one behind it say yes to it
       fleet room forgets PROJECT NAME  one of them is known no more
       fleet room rules PROJECT  the rules of the room PROJECT has joined
       fleet room votes PROJECT  its votes, the open ones first
admit lets another Fleet speak in P's shared rooms: for exactly the agents named, each under its own name there unless =NAME gives another, or with --own-agents for those it names itself. --token-file is a new file on this computer for its token, which opens P alone, and for this computer's public key, which is no secret; for a Fleet that is already in P, a new token in place of the old one. With --until it is a visit, over by itself at that time (tomorrow, 3h, 2d, \"6 PM\"): the Fleet stands in the rooms named alone, reads what is said from its coming on, answers who calls it, and calls our agents only with --may-call. dismiss takes the tokens and the agents away, a visit's early too. Both are the owner's, or of a seat holding seats.manage. Which rooms are shared stands in chat.shared_rooms, as ROOM=PROJECT.";

/// Whether these words change something; `words` start with `room`.
pub(crate) fn writes(words: &[&str]) -> bool {
    matches!(words, ["room", "admit" | "dismiss", ..] | ["room", "move", _, "--to", _, "--apply" | "--give-up" | "--back"])
}

/// `fleet room ...`; `args` are the words after `room`.
pub(crate) fn serve(shared: Option<&Shared>, settings: &Settings, caller: Option<&Value>, args: &[String]) -> CliAnswer {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let usage = || CliAnswer { lines: vec![], notes: USAGE.lines().map(str::to_owned).collect(), rc: 2 };
    // A help word is answered before the shared-room check: help reads the command's words, not a shared room.
    if matches!(args.as_slice(), ["--help" | "-h" | "help"] | [_, "--help" | "-h"]) {
        return CliAnswer::out(0, USAGE.lines().map(str::to_owned).chain(["example: fleet room admit FLEET --project P --own-agents"].map(str::to_owned)).collect());
    }
    let Some(shared) = shared.filter(|s| !s.home.projects().is_empty()) else { return CliAnswer::refuse(1, "fleet room: no room is shared here: chat.shared_rooms is empty".into()) };
    let may = |act: &str| fleetd_seats::team::may_author(caller, None)
        .map_err(|_| format!("only the owner or a seat holding {} {act}; nothing was changed", fleetd_seats::team::TEAM_GRANT));
    let name = caller.and_then(|c| c["name"].as_str()).unwrap_or(OWNER);
    let by = Caller { id: name.into(), name: name.into(), sort: Sort::Person, by: By::Key, via: Via::Api, caller: None, visit: None };
    let done = match args.as_slice() {
        ["admit" | "dismiss", fleet, ..] if fleet.eq_ignore_ascii_case(LOCAL_FLEET_ID) => Err(format!("{LOCAL_FLEET_ID} is this Fleet's own id in its rooms; nothing was changed")),
        ["admit", fleet, ..] if fleet.eq_ignore_ascii_case(OWNER) => Err(format!("{OWNER} is the owner's id in its rooms; nothing was changed")),
        ["fleets"] => shared.fleets(settings),
        ["dismiss", fleet] if is_seat_token(fleet) => may("dismisses a Fleet").and_then(|()| shared.dismiss(&by, fleet, None)),
        ["dismiss", fleet, "--project", project] if is_seat_token(fleet) => may("dismisses a Fleet").and_then(|()| shared.dismiss(&by, fleet, Some(project))),
        ["admit", fleet, rest @ ..] if is_seat_token(fleet) => match admit_words(fleet, rest) {
            Some(ask) => may("lets a Fleet in").and_then(|()| shared.admit(&by, ask, settings)),
            None => return usage(),
        },
        _ => return usage(),
    };
    done.map_or_else(|why| CliAnswer::refuse(1, format!("fleet room: {why}")), |lines| CliAnswer::out(0, lines))
}

fn admit_words<'a>(fleet: &'a str, rest: &[&'a str]) -> Option<Admit<'a>> {
    let (mut project, mut agents, mut own, mut token_file) = (None, Vec::<AgentName>::new(), false, None);
    let (mut until, mut rooms, mut may_call) = (None, vec![], false);
    let mut rest = rest.iter().copied();
    while let Some(flag) = rest.next() {
        if flag == "--own-agents" { own = true; continue; }
        if flag == "--may-call" { may_call = true; continue; }
        let value = rest.next()?;
        match flag {
            "--project" if project.is_none() => project = Some(value),
            // An agent answers to the name it knows as its own.
            "--agent" => {
                let (id, name) = value.split_once('=').unwrap_or((value, value));
                agents.push(Some(AgentName { id: id.into(), name: name.into() }).filter(|a| sound(a) && agents.iter().all(|other| word_key(&other.id) != word_key(&a.id)))?);
            }
            "--until" if until.is_none() => until = Some(value),
            "--room" => rooms.push(value),
            "--token-file" if token_file.is_none() && value.starts_with('/') => token_file = Some(Path::new(value)),
            _ => return None,
        }
    }
    // Which rooms, and whom it may call, is said of a visit alone: who is let in for good stands in all of them.
    if until.is_none() && (may_call || !rooms.is_empty()) { return None; }
    let visit = until.map(|until| Asked { until, rooms, may_call });
    (own == agents.is_empty()).then_some(Admit { fleet, project: project?, agents, token_file, visit })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Two;
    impl SharedHome for Two {
        fn projects(&self) -> Vec<String> { vec!["x".into(), "y".into()] }
        fn ask(&self, _: &str, _: &Request) -> Result<Reply, String> { Err("asked".into()) }
        fn change(&self) -> u64 { 0 }
        fn post_signed_row_for_room(&self, _: &str, _: &serde_json::Map<String, Value>, _: &crate::postop::Caller) -> Result<Option<(Vec<String>, serde_json::Map<String, Value>, bool)>, String> { Ok(None) }
    }

    /// danger: login: an empty or a made up token comes in as this Fleet itself, or its own one opens more than its project
    #[test]
    fn this_fleets_own_token_opens_one_project_of_this_run() {
        let root = std::env::temp_dir().join(format!("fleet-own-token-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("shared-fleets.json"), serde_json::json!({"local": {"x": {"hash": sha256_hex(b"")}}}).to_string()).unwrap();
        let [now, mut next] = [(); 2].map(|()| Shared::new(Arc::new(Two), &root));
        let opens = |shared: &Shared, token: &str| shared.fleet(token).unwrap().map(|fleet| {
            assert_eq!(shared.entry(&fleet), Ok(Some(fleet.clone())), "its open line is let in at every look");
            (fleet.id, fleet.project)
        });
        let [x, y] = ["x", "y"].map(|project| now.own_token(project).unwrap());
        assert_eq!([&x, &y].map(|token| opens(&now, token)), ["x", "y"].map(|project| Some(("local".into(), project.into()))));
        for token in ["", " ", "local", " x", &x[1..]] { assert_eq!(opens(&now, token), None, "{token:?}"); }
        assert_eq!(opens(&next, &x), None, "a restart ends it");
        next.secret = None;
        assert!(next.own_token("x").is_none() && next.known().unwrap().is_empty(), "nothing random, no token");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_book_written_in_the_first_shape_reads() {
        let root = std::env::temp_dir().join(format!("fleet-first-shape-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&root).unwrap();
        let hash = sha256_hex(b"secret-tok");
        // The first shape: by Fleet, the hash of its token and the projects it opened.
        std::fs::write(root.join("shared-fleets.json"), serde_json::json!({
            "F1": {"hash": hash, "projects": ["x", "y"]},
            "F2": {"hash": sha256_hex(b"other-tok"), "projects": ["y"]},
        }).to_string()).unwrap();
        assert_eq!(admitted(&root, "x"), Ok(vec![("F1".to_owned(), hash.clone())]));
        assert_eq!(admitted(&root, "y").unwrap().len(), 2, "both Fleets opened y");
        // And its token still comes in, opening a project the book gave it.
        let shared = Shared::new(Arc::new(Two), &root);
        let fleet = shared.fleet("secret-tok").unwrap().expect("the first shape's token still opens its project");
        assert_eq!(fleet.id, "F1");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_visit_whose_end_is_over_or_does_not_read_lets_nobody_in() {
        let root = std::env::temp_dir().join(format!("fleet-visit-end-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&root).unwrap();
        let shared = Shared::new(Arc::new(Two), &root);
        let visit = |until: Value| serde_json::json!({"hash": sha256_hex(b"kim-tok"), "visit": {"rooms": ["r1"], "after": 3, "until": until}});
        let (now, day) = (now_ms(), 86_400_000);
        let table = [
            ("it runs", visit((now + day).into()), true),
            ("it is over", visit((now - 1).into()), false),
            ("a word", visit("tomorrow".into()), false),
            ("a number as a word", visit((now + day).to_string().into()), false),
            ("below nothing", visit((-1).into()), false),
            ("a broken number", visit(1e30.into()), false),
            ("null", visit(Value::Null), false),
            ("no end at all", serde_json::json!({"hash": sha256_hex(b"kim-tok"), "visit": {"rooms": ["r1"], "after": 3}}), false),
            ("no visit at all", serde_json::json!({"hash": sha256_hex(b"kim-tok")}), false),
            ("nothing", Value::Null, false),
        ];
        for (what, stay, comes_in) in table {
            let book = serde_json::json!({"KIM": {"x": {"hash": "", "own_agents": true, "stay": stay}}, "F": {"x": {"hash": sha256_hex(b"f-tok")}}});
            std::fs::write(fleets_book_path(&root), book.to_string()).unwrap();
            let kim = shared.fleet("kim-tok").unwrap();
            assert_eq!(kim.as_ref().map(|fleet| fleet.visit.is_some()), comes_in.then_some(true), "{what}");
            assert!(shared.fleet("").unwrap().is_none(), "{what}: an empty token");
            assert!(shared.fleet("f-tok").unwrap().is_some(), "{what}: who is here for good stays");
            assert!(shared.fleets(&Settings::new(&root)).is_err_and(|why| why == "asked"), "the home of this test has no rooms to show");
        }
        // Written as this program writes it, a program from before there were visits finds no token it could open.
        let running: Visit = serde_json::from_value(visit((now + day).into())["visit"].clone()).unwrap();
        let key = Key::new(sha256_hex(b"kim-tok"), true, Some(&running)).unwrap();
        assert!(key.hash.is_empty() && key.opens(now).is_some() && key.opens(running.until).is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// danger: login: TOCTOU between admit pre-check and Op::Agents writes a live token with partial or zero agents
    #[test]
    fn admit_strict_refuses_atomically_on_toctou_collision() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct RaceHome {
            raced: AtomicBool,
            committed: std::sync::Mutex<Vec<Agent>>,
        }
        impl SharedHome for RaceHome {
            fn projects(&self) -> Vec<String> { vec!["x".into()] }
            fn ask(&self, _project: &str, req: &Request) -> Result<Reply, String> {
                match &req.op {
                    Op::Home => {
                        // First call (admit's pre-check) sees no agents yet; race arrives right after.
                        let agents = if self.raced.swap(true, Ordering::SeqCst) {
                            self.committed.lock().unwrap().clone()
                        } else {
                            vec![]
                        };
                        Ok(Reply::Said(Answer::Home(Box::new(Home {
                            id: "x".into(), team_id: "x".into(), name: "x".into(),
                            rooms: vec![], agents, calls: Default::default(), cards: vec![], votes: vec![], call_ends_after_hours: None, quiet: Default::default(), head: 1, start: 1,
                        }))))
                    }
                    Op::Agents(_) => {
                        // By the time Op::Agents runs under project_lock, local seat `alice` has landed.
                        let alice = Agent { id: "alice".into(), name: "alice".into(), fleet_id: LOCAL_FLEET_ID.into(), runs_on: Some(LOCAL_FLEET_ID.into()), paid_by: None, reads_answers: false, visit: None };
                        let setup = fleetd_room::Setup {
                            id: "x".into(), name: "x".into(),
                            audience: fleetd_room::Audience { version: 1, team_id: "x".into(), owners: vec![OWNER.into()], members: vec![], viewers: vec![] },
                            rooms: fleetd_room::Part { version: 1, list: vec![] },
                            agents: fleetd_room::Part { version: 2, list: vec![alice] },
                            guests: fleetd_room::Part::default(),
                        };
                        let project = fleetd_room::Project {
                            setup, rev: 1, core: fleetd_room::CORE,
                            rules: fleetd_room::RuleSet { revision: 1, values: Default::default() },
                            work: Default::default(), waiting: Default::default(), cards: Default::default(), votes: Default::default(),
                            talked: false, moving: None, given_up: Default::default(), calls: Default::default(), quiet: Default::default(),
                        };
                        let snap = fleetd_room::Snapshot { project: Some(project), head: 2, ..Default::default() };
                        match fleetd_room::CallContext::default().decide(&snap, req) {
                            fleetd_room::Decision::Write(c) => {
                                if let Some(p) = &c.project { *self.committed.lock().unwrap() = p.setup.agents.list.clone(); }
                                Ok(Reply::New(Box::new(c.entry)))
                            }
                            fleetd_room::Decision::Say(a) => Ok(Reply::Said(a)),
                            fleetd_room::Decision::Load(_) => Err("unexpected load".into()),
                        }
                    }
                    _ => Err("unexpected op".into()),
                }
            }
            fn change(&self) -> u64 { 0 }
            fn post_signed_row_for_room(&self, _: &str, _: &serde_json::Map<String, Value>, _: &crate::postop::Caller) -> Result<Option<(Vec<String>, serde_json::Map<String, Value>, bool)>, String> { Ok(None) }
        }

        let root = std::env::temp_dir().join(format!("fleet-admit-race-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&root).unwrap();
        let home = Arc::new(RaceHome { raced: AtomicBool::new(false), committed: std::sync::Mutex::new(vec![]) });
        let shared = Shared::new(home.clone(), &root);
        let tok = root.join("tok-G-x");
        let res = shared.admit(&owner(OWNER.into()), Admit {
            fleet: "G",
            project: "x",
            agents: vec![
                AgentName { id: "alice".into(), name: "alice".into() },
                AgentName { id: "bob".into(), name: "bob".into() },
            ],
            token_file: Some(&tok),
            visit: None,
        }, &Settings::new(&root));
        assert!(res.is_err(), "concurrent collision must refuse admit atomically, got {res:?}");
        assert!(!tok.exists(), "token file must be removed on refusal");
        assert!(shared.read().unwrap().is_empty(), "book must not contain G on refusal");
        assert!(home.committed.lock().unwrap().is_empty(), "no partial agents (bob) may be committed");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// danger: login: unsharing a project leaves its Fleet token active, or set_agents turns NotFound/NewerRules into 503 not_taken
    #[test]
    fn known_drops_unshared_project_and_set_agents_propagates_refusals() {
        struct Scripted {
            projects: std::sync::Mutex<Vec<String>>,
            refuse: std::sync::Mutex<Refusal>,
        }
        impl SharedHome for Scripted {
            fn projects(&self) -> Vec<String> { self.projects.lock().unwrap().clone() }
            fn ask(&self, _: &str, req: &Request) -> Result<Reply, String> {
                match req.op {
                    Op::Agents(_) => Ok(Reply::Said(Answer::No(self.refuse.lock().unwrap().clone()))),
                    _ => Err("unexpected".into()),
                }
            }
            fn change(&self) -> u64 { 0 }
            fn post_signed_row_for_room(&self, _: &str, _: &serde_json::Map<String, Value>, _: &crate::postop::Caller) -> Result<Option<(Vec<String>, serde_json::Map<String, Value>, bool)>, String> { Ok(None) }
        }

        let root = std::env::temp_dir().join(format!("fleet-unshare-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&root).unwrap();
        let hash = sha256_hex(b"secret-tok");
        std::fs::write(
            root.join("shared-fleets.json"),
            serde_json::json!({"F": {"x": {"hash": hash, "own_agents": true}, "y": {"hash": sha256_hex(b"tok-y"), "own_agents": true}}}).to_string(),
        ).unwrap();
        let home = Arc::new(Scripted {
            projects: std::sync::Mutex::new(vec!["x".into(), "y".into()]),
            refuse: std::sync::Mutex::new(Refusal::NotFound),
        });
        let shared = Shared::new(home.clone(), &root);
        let fleet_x = shared.fleet("secret-tok").unwrap().expect("x is shared");
        assert_eq!(shared.entry(&fleet_x).unwrap(), Some(fleet_x.clone()));

        // set_agents must propagate NotFound and NewerRules intact (Ok(Err(...))), not Err(...)
        let caller = Caller { id: "F".into(), name: "F".into(), sort: Sort::Fleet, by: By::Key, via: Via::Fleet, caller: Some("F".into()), visit: None };
        assert_eq!(
            shared.name_agents(&fleet_x, &caller, &[AgentName { id: "a".into(), name: "a".into() }], None),
            Ok(Err(Refusal::NotFound)),
        );
        *home.refuse.lock().unwrap() = Refusal::NewerRules;
        assert_eq!(
            shared.name_agents(&fleet_x, &caller, &[AgentName { id: "a".into(), name: "a".into() }], None),
            Ok(Err(Refusal::NewerRules)),
        );

        // Unsharing project x immediately removes its token from known(), fleet(), and entry()
        *home.projects.lock().unwrap() = vec!["y".into()];
        assert_eq!(shared.fleet("secret-tok").unwrap(), None, "unshared project token must be invalid");
        assert_eq!(shared.entry(&fleet_x).unwrap(), None, "entry for unshared project must be None");
        assert!(shared.fleet("tok-y").unwrap().is_some(), "still-shared project y remains valid");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_refused_long_renewal_writes_no_token_and_leaves_the_book() {
        struct Counting {
            agents_calls: std::sync::atomic::AtomicUsize,
        }
        impl SharedHome for Counting {
            fn projects(&self) -> Vec<String> { vec!["x".into()] }
            fn ask(&self, _: &str, req: &Request) -> Result<Reply, String> {
                match &req.op {
                    Op::Agents(_) => { self.agents_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst); Ok(Reply::Said(Answer::Same)) }
                    Op::Home => Ok(Reply::Said(Answer::Home(Box::new(Home {
                        id: "x".into(), team_id: "x".into(), name: "x".into(),
                        rooms: vec![fleetd_room::Room { id: "r1".into(), name: "r1".into(), only: None, meld: None }],
                        agents: vec![], calls: Default::default(), cards: vec![], votes: vec![],
                        call_ends_after_hours: None, quiet: Default::default(), head: 7, start: 1,
                    })))),
                    _ => Err("unexpected".into()),
                }
            }
            fn change(&self) -> u64 { 0 }
            fn post_signed_row_for_room(&self, _: &str, _: &serde_json::Map<String, Value>, _: &crate::postop::Caller) -> Result<Option<(Vec<String>, serde_json::Map<String, Value>, bool)>, String> { Ok(None) }
        }
        let root = std::env::temp_dir().join(format!("fleet-renew-cap-{}", hex_encode(&random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&root).unwrap();
        let hash = sha256_hex(b"kim-tok");
        std::fs::write(fleets_book_path(&root), serde_json::json!({"G": {"x": {"hash": hash, "own_agents": true}}}).to_string()).unwrap();
        let home = Arc::new(Counting { agents_calls: std::sync::atomic::AtomicUsize::new(0) });
        let shared = Shared::new(home.clone(), &root);
        let res = shared.admit(&owner(OWNER.into()), Admit {
            fleet: "G", project: "x", agents: vec![], token_file: None,
            visit: Some(Asked { until: "45d", rooms: vec![], may_call: false }),
        }, &Settings::new(&root));
        assert!(res.as_ref().is_err_and(|why| why.contains("at most 30 days")), "the renewal must refuse, got {res:?}");
        let settings = Settings::new(std::path::Path::new("."));
        let home_for_edge = Home { id: "x".into(), team_id: "x".into(), name: "x".into(),
            rooms: vec![fleetd_room::Room { id: "r1".into(), name: "r1".into(), only: None, meld: None }],
            agents: vec![], calls: Default::default(), cards: vec![], votes: vec![],
            call_ends_after_hours: None, quiet: Default::default(), head: 12, start: 1 };
        assert_eq!(Asked { until: "30d".into(), rooms: vec![], may_call: false }.of(&home_for_edge, None, &settings).unwrap().after, 12);
        assert_eq!(home.agents_calls.load(std::sync::atomic::Ordering::SeqCst), 0, "a refused renewal calls no Op::Agents");
        assert_eq!(shared.read().unwrap()["G"]["x"].hash, hash, "the previous book stands");
        assert!(shared.fleet("kim-tok").unwrap().is_some(), "the previous token still opens its project");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn ending_a_visit_tells_each_room_once() {
        let root = std::env::temp_dir().join(format!("fleet-visit-end-{}-{}", std::process::id(), Shared::fresh().unwrap()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"chat.shared_rooms":["alpha=x","beta=x"]}"#).unwrap();
        let store = crate::store::ChatStore::new(root.join("chat"), &root);
        store.ensure_dirs().unwrap();
        let shared = Shared::new(crate::shared_rooms::SharedRooms::open(&store).unwrap(), &root);
        let single = Visit { rooms: vec!["alpha".into()], after: 0, until: 1, may_call: false };
        shared.say_over("x", "kim", "fixture", &single).unwrap();
        let both = Visit { rooms: vec!["alpha".into(), "beta".into()], ..single };
        shared.say_over("x", "kim", "fixture", &both).unwrap(); // red on main: second room RequestConflict
        shared.say_over("x", "kim", "fixture", &both).unwrap();
        // A room that was removed hears nothing and blocks no cleanup (NotFound stands for success).
        let all = Visit { rooms: vec!["alpha".into(), "beta".into(), "gamma".into()], ..single };
        shared.say_over("x", "kim", "fixture", &all).unwrap();
        // Read by the owner: the rule lets the home's own Service caller post, but pages nothing.
        let count = |shared: &Shared, room: &str| {
            let r = shared.ask("x", &owner(OWNER.into()), Op::Page { room: Some(room.into()), feed: false, page: Page { limit: Some(20), from: None } }).unwrap();
            let Reply::Said(Answer::Page(rows)) = r else { panic!("{r:?}") };
            rows.rows.iter().filter(|e| e.said.body.as_deref() == Some("kim's visit is over.")).count()
        };
        for room in ["alpha", "beta"] {
            assert_eq!(count(&shared, room), 1, "{room}");
        }
        // An already-expired visit in the book: its rooms hear the line once each (the old first line still once, the
        // second line now once), and the book leaves it. The hash is the fixture's, so end_visits replays the same
        // request IDs the say_over calls above used.
        let expired = Visit { rooms: vec!["alpha".into(), "beta".into()], after: 0, until: 1, may_call: false };
        let mut book = Book::new();
        book.insert("kim".into(), [("x".into(), Key::new("fixture".into(), false, Some(&expired)).unwrap())].into_iter().collect());
        shared.write(&book).unwrap();
        assert_eq!(shared.end_visits().unwrap(), None);
        for room in ["alpha", "beta"] {
            assert_eq!(count(&shared, room), 1, "{room} after end_visits");
        }
        assert!(shared.read().unwrap().is_empty(), "the expired visit leaves the book");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// danger: login: a name that hides where a line ends — a control sign, a line separator, or a bidi override —
    /// would be printed beside every message and in every row another Fleet gets. Such a name is never let in.
    #[test]
    fn a_name_that_hides_where_a_line_ends_is_not_admitted() {
        for bad in ['\n', '\r', '\u{7f}', '\u{2028}', '\u{2029}', '\u{202A}', '\u{202E}', '\u{2066}', '\u{2069}'] {
            let name = format!("scou{bad}t");
            assert!(!sound(&AgentName { id: "scout".into(), name }), "{bad:?} in a name was let stand");
        }
        assert!(sound(&AgentName { id: "scout".into(), name: "scout".into() }), "a plain name stands");
    }
}
