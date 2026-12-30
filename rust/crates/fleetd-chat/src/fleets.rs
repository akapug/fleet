//! The book is one 0600 file, `shared-fleets.json` in the state root. It holds a token's hash and the one project it opens,
//! never the token: that stands once, in the file `admit` was given for it. Every request and every open line reads the book
//! again, so a Fleet that is dismissed is out at the next look.

use crate::names::is_seat_token;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex, token_equal};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_room::wire::{AgentName, AgentsView};
use fleetd_room::{word_key, Agent, Answer, By, Caller, Home, Op, OwnAgents, Refusal, Reply, Request, Sort, Via};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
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
        let home = Caller { id: "fleet".into(), name: "Fleet".into(), sort: Sort::Service, by: By::Key, via: Via::Fleet, caller: None };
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
    /// As [`SharedHome::shut`].
    fn shut(&self, _project: &str) -> Option<String> { None }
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
}

/// What the book says of one token.
#[derive(Serialize, Deserialize)]
struct Key {
    hash: String,
    /// The Fleet names its agents itself; else they are those `admit` named.
    #[serde(default)]
    own_agents: bool,
}
/// By Fleet, then by the one project a token opens.
type Book = BTreeMap<String, BTreeMap<String, Key>>;

/// A Fleet as one token lets it in.
#[derive(Clone, Debug, PartialEq)]
pub struct Fleet {
    pub id: String,
    /// The one its token opens.
    pub project: String,
    own_agents: bool,
    hash: String,
}

/// The book of admitted Fleets; none when there is no file.
fn read_book(book: &Path) -> Result<Book, String> {
    match read_no_follow(book, 1 << 20, false) {
        Ok((bytes, _)) => serde_json::from_slice(&bytes).map_err(|_| "the book of admitted Fleets does not read".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Book::new()),
        Err(e) => Err(format!("the book of admitted Fleets does not read: {e}")),
    }
}

/// The Fleets let into the rooms of `project` that this Fleet keeps, each with the hash of its token there.
pub fn admitted(state_root: &Path, project: &str) -> Result<Vec<(String, String)>, String> {
    let book = read_book(&state_root.join(BOOK))?;
    Ok(book.into_iter().filter_map(|(fleet, keys)| {
        let key = keys.into_iter().find(|(theirs, _)| theirs.eq_ignore_ascii_case(project))?.1;
        Some((fleet, key.hash))
    }).collect())
}

const BOOK: &str = "shared-fleets.json";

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
    Caller { id: OWNER.into(), name, sort: Sort::Person, by: By::Typed, via: Via::Page, caller: None }
}
/// The owner, from an address where no device of his is known. A word carries only what is known: this is a program's, not typed.
pub fn owner_unproven(name: String) -> Caller { Caller { by: By::Key, via: Via::Api, ..owner(name) } }
/// His id in every project this home begins.
pub const OWNER: &str = "owner";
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
        let projects = self.home.projects();
        let mut all = vec![];
        for (id, keys) in self.read()?.into_iter().filter(|(id, _)| id != LOCAL_FLEET_ID) {
            all.extend(
                keys.into_iter()
                    .filter(|(project, _)| projects.iter().any(|p| p == project))
                    .map(|(project, key)| Fleet { id: id.clone(), project, own_agents: key.own_agents, hash: key.hash }),
            );
        }
        for project in projects {
            let Some(token) = self.own_token(&project) else { break };
            all.push(Fleet { id: LOCAL_FLEET_ID.into(), project, own_agents: true, hash: sha256_hex(token.as_bytes()) });
        }
        Ok(all)
    }

    /// One question to one project, now.
    pub fn ask(&self, project: &str, caller: &Caller, op: Op) -> Result<Reply, String> { self.ask_as(project, caller, op, Self::fresh()?) }

    /// What a new row's id ends with; nobody can know it before.
    pub fn fresh() -> Result<String, String> { random_bytes::<8>().map(|bytes| hex_encode(&bytes)).map_err(|e| e.to_string()) }

    /// [`Self::ask`] with a [`Self::fresh`] of the caller's own, who keeps something by it before the row stands.
    pub fn ask_as(&self, project: &str, caller: &Caller, op: Op, fresh: String) -> Result<Reply, String> {
        let now = (fleetd_infra::time::now_epoch() * 1000.0) as u64;
        self.home.ask(project, &Request { caller: caller.clone(), op, now, fresh })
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

    fn read(&self) -> Result<Book, String> { read_book(&self.book) }

    fn write(&self, book: &Book) -> Result<(), String> {
        let bytes = serde_json::to_vec(book).map_err(|e| e.to_string())?;
        replace_atomic(&self.book, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the book of admitted Fleets: {e}"))
    }

    /// One change of the book and of the agents at a time.
    fn lock(&self) -> Result<LockGuard, String> {
        LockGuard::exclusive_until(&self.book.with_extension("lock"), Instant::now() + Duration::from_secs(5), Duration::from_millis(50))
            .map_err(|e| format!("another change of the admitted Fleets is running ({e})"))
    }

    /// The project as its owner sees it.
    fn look(&self, project: &str) -> Result<Home, String> {
        match self.ask(project, &owner(OWNER.into()), Op::Home)? {
            Reply::Said(Answer::Home(home)) => Ok(home),
            _ => Err(format!("{project} did not say what stands in it")),
        }
    }

    /// The agents that run on this Fleet are `theirs` from now on. -> the ids another Fleet has, left out; or why the rules refuse.
    fn set_agents(
        &self,
        by: &Caller,
        project: &str,
        fleet: &str,
        theirs: &[AgentName],
        why: &str,
        strict: bool,
    ) -> Result<Result<Vec<String>, Refusal>, String> {
        let list = theirs.iter().map(|a| Agent { id: a.id.clone(), name: a.name.clone(), fleet_id: fleet.into(), runs_on: Some(fleet.into()), paid_by: None, reads_answers: false }).collect();
        match self.ask(project, by, Op::Agents(OwnAgents { fleet_id: fleet.into(), list, more: false, strict, reason: why.into() }))? {
            Reply::New(_) | Reply::Said(Answer::Same) => Ok(Ok(self.others(project, fleet, theirs)?)),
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

    /// `agents` are all that stand on this Fleet now, in the project its token opens; for one admitted with names there is no such thing.
    pub fn name_agents(&self, fleet: &Fleet, by: &Caller, agents: &[AgentName]) -> Result<Result<AgentsView, Refusal>, String> {
        if !fleet.own_agents { return Ok(Err(Refusal::NotFound)); }
        let distinct = agents.iter().enumerate().all(|(i, a)| {
            agents[i + 1..].iter().all(|b| word_key(&a.id) != word_key(&b.id))
        });
        if agents.len() > AGENTS_MAX || !distinct || !agents.iter().all(sound) {
            return Ok(Err(Refusal::Bad("at most 200 agents, each once: an id as a seat's name, a name of 1 to 80 signs in one line".into())));
        }
        let _held = self.lock()?;
        // Dismissed just now: its agents are out, and stay out.
        if self.entry(fleet)?.as_ref() != Some(fleet) { return Ok(Err(Refusal::SignIn)); }
        let done = self.set_agents(by, &fleet.project, &fleet.id, agents, &format!("{} named the agents it has now", fleet.id), false)?;
        Ok(done.map(|left_out| AgentsView { agents: agents.len() - left_out.len(), left_out }))
    }

    fn admit(&self, by: &Caller, ask: Admit<'_>) -> Result<Vec<String>, String> {
        let Admit { fleet, project, agents, token_file } = ask;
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
        let known = book.get_mut(fleet).and_then(|keys| keys.remove(project));
        let token = match (token_file, &known) {
            (Some(path), _) => {
                let key = crate::machinekey::public_hex(self.book.parent().unwrap_or(Path::new("."))).map_err(|e| format!("the machine key does not read ({e}); nothing was changed"))?;
                Some((path, new_token(path, &format!("machine {LOCAL_FLEET_ID}={key} {project}"))?))
            }
            (None, Some(_)) => None,
            (None, None) => return Err(format!("{fleet} has no token for {project} yet: --token-file PATH says where it goes, a file that does not exist yet")),
        };
        // One that names them itself keeps those it has until it does.
        let set = if agents.is_empty() { Ok(()) } else {
            self.set_agents(by, project, fleet, &agents, &format!("{fleet} was let in"), true)
                .and_then(|done| done.map(|_| ()).map_err(refusal_text))
        };
        let done = set.and_then(|()| {
            let hash = token.as_ref().map_or_else(|| known.map(|key| key.hash).unwrap_or_default(), |(_, token)| sha256_hex(token.as_bytes()));
            book.entry(fleet.to_owned()).or_default().insert(project.to_owned(), Key { hash, own_agents: agents.is_empty() });
            self.write(&book)
        });
        if let Err(why) = done {
            if let Some((path, _)) = token { let _ = std::fs::remove_file(path); }
            return Err(why);
        }
        let names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
        let with = if names.is_empty() { "and names its agents itself".into() } else { format!("with {}", names.join(", ")) };
        let mut lines = vec![format!("fleet room: {fleet} is let into {project} {with}")];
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
        let known = keys.len();
        keys.retain(|project, _| only.is_some_and(|only| only != project));
        let out = known - keys.len();
        if !keys.is_empty() { book.insert(fleet.into(), keys); }
        if out > 0 { self.write(&book)?; }
        let mut agents = 0;
        for project in self.home.projects().iter().filter(|p| only.is_none_or(|only| only == *p)) {
            // Also what an earlier try left there.
            let theirs = self.look(project).map_err(|why| half(fleet, &why))?.agents.iter().filter(|a| a.fleet_id == fleet).count();
            if theirs == 0 { continue; }
            self.set_agents(by, project, fleet, &[], &format!("{fleet} was dismissed"), false)
                .and_then(|done| done.map(|_| ()).map_err(refusal_text))
                .map_err(|why| half(fleet, &why))?;
            agents += theirs;
        }
        let place = only.unwrap_or("every project");
        if out == 0 && agents == 0 { return Err(format!("no Fleet {fleet} is let into {}", only.unwrap_or("any project"))); }
        Ok(vec![format!("fleet room: {fleet} is out of {place}: its token there opens nothing, its open lines end, and {agents} of its agents left the rooms")])
    }

    fn fleets(&self) -> Result<Vec<String>, String> {
        let book = self.read()?;
        let mut lines = vec![];
        for project in self.home.projects() {
            let home = self.look(&project)?;
            lines.push(format!("{project}: {}", home.rooms.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")));
            for (fleet, key) in book.iter().filter_map(|(fleet, keys)| Some((fleet, keys.get(&project)?))) {
                let agents: Vec<String> = home.agents.iter().filter(|a| a.fleet_id == *fleet).map(|a| format!("{} ({})", a.name, a.id)).collect();
                let agents = if agents.is_empty() { "no agent".into() } else { agents.join(", ") };
                lines.push(format!("  Fleet {fleet}: {agents}{}", if key.own_agents { "; it names them itself" } else { "" }));
            }
        }
        if lines.is_empty() { lines.push("no room is shared".into()); }
        Ok(lines)
    }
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
    is_seat_token(&agent.id) && !name.trim().is_empty() && name.chars().count() <= 80 && !name.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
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
}

const USAGE: &str = "usage: fleet room admit FLEET --project P --agent SEAT[=NAME] [--agent SEAT[=NAME] ...] [--token-file PATH]
       fleet room admit FLEET --project P --own-agents [--token-file PATH]
       fleet room dismiss FLEET [--project P]
       fleet room fleets
       fleet room join HOME-URL PROJECT [callers=ID,...]  our PROJECT joins a room that another Fleet keeps, and these there may call its agents
       fleet room leave PROJECT
       fleet room knows PROJECT FLEET=KEY NAME  this Fleet knows the computer of a Fleet in PROJECT's room
admit lets another Fleet speak in P's shared rooms: for exactly the agents named, each under its own name there unless =NAME gives another, or with --own-agents for those it names itself. --token-file is a new file on this computer for its token, which opens P alone, and for this computer's public key, which is no secret; for a Fleet that is already in P, a new token in place of the old one. dismiss takes the tokens and the agents away. Both are the owner's, or of a seat holding seats.manage. Which rooms are shared stands in chat.shared_rooms, as ROOM=PROJECT.";

/// Whether these words change something; `words` start with `room`.
pub(crate) fn writes(words: &[&str]) -> bool { matches!(words, ["room", "admit" | "dismiss", ..]) }

/// `fleet room ...`; `args` are the words after `room`.
pub(crate) fn serve(shared: Option<&Shared>, caller: Option<&Value>, args: &[String]) -> CliAnswer {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let usage = || CliAnswer { lines: vec![], notes: USAGE.lines().map(str::to_owned).collect(), rc: 2 };
    // A help word is answered before the shared-room check: help reads the command's words, not a shared room.
    if matches!(args.as_slice(), ["--help" | "-h" | "help"]) {
        return CliAnswer::out(0, USAGE.lines().map(str::to_owned).chain(["example: fleet room admit FLEET --project P --own-agents"].map(str::to_owned)).collect());
    }
    let Some(shared) = shared.filter(|s| !s.home.projects().is_empty()) else { return CliAnswer::refuse(1, "fleet room: no room is shared here: chat.shared_rooms is empty".into()) };
    let may = |act: &str| fleetd_seats::team::may_author(caller, None)
        .map_err(|_| format!("only the owner or a seat holding {} {act}; nothing was changed", fleetd_seats::team::TEAM_GRANT));
    let name = caller.and_then(|c| c["name"].as_str()).unwrap_or(OWNER);
    let by = Caller { id: name.into(), name: name.into(), sort: Sort::Person, by: By::Key, via: Via::Api, caller: None };
    let done = match args.as_slice() {
        ["admit" | "dismiss", fleet, ..] if fleet.eq_ignore_ascii_case(LOCAL_FLEET_ID) => Err(format!("{LOCAL_FLEET_ID} is this Fleet's own id in its rooms; nothing was changed")),
        ["admit", fleet, ..] if fleet.eq_ignore_ascii_case(OWNER) => Err(format!("{OWNER} is the owner's id in its rooms; nothing was changed")),
        ["fleets"] => shared.fleets(),
        ["dismiss", fleet] if is_seat_token(fleet) => may("dismisses a Fleet").and_then(|()| shared.dismiss(&by, fleet, None)),
        ["dismiss", fleet, "--project", project] if is_seat_token(fleet) => may("dismisses a Fleet").and_then(|()| shared.dismiss(&by, fleet, Some(project))),
        ["admit", fleet, rest @ ..] if is_seat_token(fleet) => match admit_words(fleet, rest) {
            Some(ask) => may("lets a Fleet in").and_then(|()| shared.admit(&by, ask)),
            None => return usage(),
        },
        _ => return usage(),
    };
    done.map_or_else(|why| CliAnswer::refuse(1, format!("fleet room: {why}")), |lines| CliAnswer::out(0, lines))
}

fn admit_words<'a>(fleet: &'a str, rest: &[&'a str]) -> Option<Admit<'a>> {
    let (mut project, mut agents, mut own, mut token_file) = (None, Vec::<AgentName>::new(), false, None);
    let mut rest = rest.iter().copied();
    while let Some(flag) = rest.next() {
        if flag == "--own-agents" { own = true; continue; }
        let value = rest.next()?;
        match flag {
            "--project" if project.is_none() => project = Some(value),
            // An agent answers to the name it knows as its own.
            "--agent" => {
                let (id, name) = value.split_once('=').unwrap_or((value, value));
                agents.push(Some(AgentName { id: id.into(), name: name.into() }).filter(|a| sound(a) && agents.iter().all(|other| word_key(&other.id) != word_key(&a.id)))?);
            }
            "--token-file" if token_file.is_none() && value.starts_with('/') => token_file = Some(Path::new(value)),
            _ => return None,
        }
    }
    (own == agents.is_empty()).then_some(Admit { fleet, project: project?, agents, token_file })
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
                        Ok(Reply::Said(Answer::Home(Home {
                            id: "x".into(), team_id: "x".into(), name: "x".into(),
                            rooms: vec![], agents, calls: Default::default(), cards: vec![], head: 1, start: 1,
                        })))
                    }
                    Op::Agents(_) => {
                        // By the time Op::Agents runs under project_lock, local seat `alice` has landed.
                        let alice = Agent { id: "alice".into(), name: "alice".into(), fleet_id: LOCAL_FLEET_ID.into(), runs_on: Some(LOCAL_FLEET_ID.into()), paid_by: None, reads_answers: false };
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
                            work: Default::default(), cards: Default::default(),
                            talked: false, moving: None, given_up: Default::default(), calls: Default::default(),
                        };
                        let snap = fleetd_room::Snapshot { project: Some(project), head: 2, ..Default::default() };
                        match fleetd_room::decide(&snap, req) {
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
        });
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
        let caller = Caller { id: "F".into(), name: "F".into(), sort: Sort::Fleet, by: By::Key, via: Via::Fleet, caller: Some("F".into()) };
        assert_eq!(
            shared.name_agents(&fleet_x, &caller, &[AgentName { id: "a".into(), name: "a".into() }]),
            Ok(Err(Refusal::NotFound)),
        );
        *home.refuse.lock().unwrap() = Refusal::NewerRules;
        assert_eq!(
            shared.name_agents(&fleet_x, &caller, &[AgentName { id: "a".into(), name: "a".into() }]),
            Ok(Err(Refusal::NewerRules)),
        );

        // Unsharing project x immediately removes its token from known(), fleet(), and entry()
        *home.projects.lock().unwrap() = vec!["y".into()];
        assert_eq!(shared.fleet("secret-tok").unwrap(), None, "unshared project token must be invalid");
        assert_eq!(shared.entry(&fleet_x).unwrap(), None, "entry for unshared project must be None");
        assert!(shared.fleet("tok-y").unwrap().is_some(), "still-shared project y remains valid");
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod help_draft {
    use super::*;

    #[test]
    fn help_of_room_is_answered_where_no_room_is_shared() {
        for word in ["--help", "-h", "help"] {
            let said = serve(None, None, &[word.to_owned()]);
            assert_eq!(said.rc, 0, "{word}: {:?}", said.notes);
            assert!(said.lines.join("\n").starts_with("usage: fleet room"), "{word}: {:?}", said.lines);
        }
        assert_eq!(serve(None, None, &["fleets".to_owned()]).rc, 1, "a real act still says no room is shared");
    }
}
