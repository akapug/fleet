//! Who signed in with his project's site, and what that site said of him last. An answer is good for [FRESH_S] at most and only
//! for the projects the owner's list names at that moment; no answer is [Unanswered], never "still in". What he may do is
//! decided here, by [fleetd_room::people::may].

use super::{ask, KEY};
use crate::guards_page::{JOIN_KEY, MEMBERS_KEY};
use crate::http::Unanswered;
use crate::pages_b2::qenc;
use fleetd_infra::crypto::{ed25519_public_key, hex_decode_lower, hex_encode, random_bytes, sha256, sha256_hex, token_equal};
use fleetd_infra::time::now_epoch;
use fleetd_line::{Callers, Join, OwnHome};
use fleetd_room::people::{By, MayAsk, Of, Person, Role};
use fleetd_room::ActorSort;
use fleetd_store::settings::{catalog::Catalog, products::Product};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// Never the owner's file: a release that does not know these sessions would read each of its rows as the owner.
const SESSIONS_FILE: &str = "run/linked-sessions.json";
/// Seconds an answer of the site is good for, whatever longer time the site names.
const FRESH_S: u64 = 60;
/// Seconds after a question without an answer before it is asked again: a page of many requests waits once.
const AGAIN_S: u64 = 5;
/// Seconds the owner has to press again once he was shown whom a GitHub name is.
const SHOWN_S: f64 = 600.0;
/// Seconds that never go back, and seconds of the day: an answer is as old as the longer of the two says, so neither a
/// computer that slept nor a clock that was set makes it young.
pub type Clock = Arc<dyn Fn() -> [f64; 2] + Send + Sync>;

fn age(from: [f64; 2], now: [f64; 2]) -> f64 { (now[0] - from[0]).abs().max((now[1] - from[1]).abs()) }

/// One project of the list whose line opens that very project there now.
#[derive(Clone, Debug, PartialEq)]
struct LetIn {
    project: String,
    url: String,
    id: String,
    /// Whose questions there the owner's own lines let ask for work: none where he let members do no work.
    work: Vec<Callers>,
}

impl LetIn {
    /// As a question over that line: whom its list names, or without a list whom the site lets.
    fn works_for(&self, id: &str) -> bool { self.work.iter().any(|callers| *callers == Callers::Home || callers.may_call(Some(&ActorSort::Person), id)) }
}

/// One signed-in browser, as it is kept: the hash of its cookie, and what the site calls this sign-in.
#[derive(Clone, Serialize, Deserialize)]
struct Row {
    token: String,
    url: String,
    /// Where the site sent him back to; it answers for this sign-in only with it.
    address: String,
    #[serde(rename = "ref")]
    named: String,
    id: String,
    /// The number behind his login there, which nobody else ever gets; None where the site says none.
    #[serde(default)]
    number: Option<u64>,
    name: String,
    until: f64,
}

/// What the site said last, and for which projects it was asked.
struct Said { at: [f64; 2], good_s: f64, asked: Vec<String>, number: Option<u64>, places: Result<Vec<Place>, Unanswered> }

#[derive(Clone, Debug, PartialEq)]
struct Place { id: String, role: Role, work: bool }

struct Session { row: Row, said: Mutex<Option<Said>> }

/// Who holds a sign-in here now.
pub(crate) struct Signed {
    /// Same home as the line records for attributed work (`Join::host`), even without an account number.
    pub(crate) home: String,
    /// SITE#NUMBER, as `account=` names him on a line of the owner's list of people: the number behind his login, for a login can be
    /// given up and taken by another, and with the site, since every site answers for itself. None where the last answer has none.
    pub(crate) account: Option<String>,
    /// One person for each project let in where he has a place, all of one id.
    pub(crate) people: Vec<Person>,
}

/// What the browser holds between the start and the way back.
#[derive(Serialize, Deserialize)]
struct Started { state: String, verifier: String, url: String, address: String, projects: Vec<String> }

/// An answer of /auth/hub/token or /auth/hub/who.
struct Who { id: String, number: Option<u64>, name: String, places: Vec<Place>, named: String, good_s: f64 }

pub struct Linked {
    global: PathBuf,
    state_root: PathBuf,
    own_home: OwnHome,
    ttl_s: u64,
    max: usize,
    clock: Clock,
    /// So many ways back are asked about at once: whoever sends more, signed in or not, holds none of this console's other doors.
    turns: [Mutex<()>; 4],
    /// The account the owner was shown last, and when.
    shown: Mutex<Option<(String, [f64; 2])>>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
}

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> { held.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }

fn secret() -> Option<String> { random_bytes::<32>().ok().map(|bytes| crate::door::base64_url(&bytes)) }

impl Linked {
    pub fn open(global: &Path, state_root: &Path, ttl_s: u64, max: usize) -> Self {
        let rows: Vec<Row> = fleetd_infra::fs::read_no_follow(&state_root.join(SESSIONS_FILE), 4 << 20, false).ok()
            .and_then(|(bytes, _)| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|mut doc| serde_json::from_value(doc["people"].take()).ok()).unwrap_or_default();
        let sessions = rows.into_iter().filter(|row| row.until > now_epoch()).map(|row| (row.token.clone(), Arc::new(Session { row, said: Mutex::new(None) }))).collect();
        let start = Instant::now();
        let clock: Clock = Arc::new(move || [start.elapsed().as_secs_f64(), now_epoch()]);
        Self { global: global.to_path_buf(), state_root: state_root.to_path_buf(), own_home: OwnHome::default(), ttl_s: ttl_s.max(1), max: max.max(1), clock, turns: Default::default(), shown: Mutex::new(None), sessions: Mutex::new(sessions) }
    }

    /// The members of this home may ask for work here without a word in `chat.members_may_ask`.
    #[must_use]
    pub fn with_own_home(self, own_home: OwnHome) -> Self { Self { own_home, ..self } }

    /// Another clock, for a test. A name of its own: live.rs calls a `with_clock` in every build, and the save-time check
    /// would then compile the library and its tests one after the other.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_test_clock(mut self, clock: Clock) -> Self { self.clock = clock; self }

    /// The projects let in, read anew at each question. A setting that does not read lets nobody in and ends nobody.
    fn let_in(&self) -> Result<Vec<LetIn>, Unanswered> {
        let held = match crate::backing::read_cached_bounded_bytes(&self.global.join("settings.json"), 8 << 20) {
            Ok(bytes) => bytes,
            Err(crate::backing::ReadError::NotFound) => return Ok(Vec::new()),
            Err(_) => return Err(Unanswered),
        };
        if !held.windows(KEY.len()).any(|at| at == KEY.as_bytes()) { return Ok(Vec::new()); }
        let product = Product::fleet(&self.global, None, Catalog::shipped_fleet_arc());
        let list = |key: &str| -> Result<Vec<String>, Unanswered> {
            match product.lookup_strict(key, None) {
                Ok(Value::Array(words)) => words.into_iter().map(|word| match word { Value::String(word) => Ok(word), _ => Err(Unanswered) }).collect(),
                _ => Err(Unanswered),
            }
        };
        let (words, lines, members) = (list(KEY)?, list(JOIN_KEY)?, list(MEMBERS_KEY)?);
        let mut out: Vec<LetIn> = Vec::new();
        for join in lines.iter().filter_map(|line| Join::read(line).ok()).filter(|join| join.url != fleetd_line::SELF) {
            let Some((id, _)) = fleetd_line::opened(&self.global, &join) else { continue };
            let word = join.pair(&id);
            if !words.contains(&word) { continue; }
            let work = (self.own_home.is(&join) || members.contains(&word)).then_some(join.callers);
            match out.iter_mut().find(|one| one.project == join.project && one.url == join.url && one.id == id) {
                Some(one) => one.work.extend(work),
                None => out.push(LetIn { project: join.project, url: join.url, id, work: work.into_iter().collect() }),
            }
        }
        Ok(out)
    }

    /// The sites whose people may sign in here now, as the owner's list has them; none where it is empty or does not read.
    pub(crate) fn homes(&self) -> Vec<String> {
        let mut homes: Vec<String> = self.let_in().unwrap_or_default().into_iter().map(|one| one.url).collect();
        homes.sort();
        homes.dedup();
        homes
    }

    /// Whom the site `url` knows by a GitHub name, of those in a project the owner's list lets in: SITE#NUMBER. The first time it
    /// says who that is there, and the same press again within [SHOWN_S] takes it: the owner has read whom he lets in. `url` empty is
    /// the one site there is; `address` is the one this computer is recorded with. Else why not, as the owner reads it.
    pub(crate) fn account_of(&self, url: &str, login: &str, address: &str) -> Result<String, String> {
        let let_in = self.let_in().map_err(|_| "The list of who may sign in here does not read just now. Nothing was set.")?;
        let homes = self.homes();
        let url = match homes.as_slice() { [one] if url.is_empty() => one, all => all.iter().find(|one| *one == url).ok_or("No site by that address signs people in here. Nothing was set.")? };
        let home = url.split_once("://").map_or(url.as_str(), |(_, host)| host);
        if login.is_empty() || login.len() > 39 || !login.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') { return Err("A GitHub name is letters, digits and dashes. Nothing was set.".into()); }
        let mut projects: Vec<String> = let_in.into_iter().filter(|one| one.url == *url).map(|one| one.id).collect();
        projects.sort();
        projects.dedup();
        let (status, answer) = self.ask(url, "/auth/hub/person", &json!({"login": login, "redirect_uri": address, "projects": projects}));
        let answer = match (status, answer) {
            (200, Some(answer)) => answer,
            (404, _) => return Err(format!("{home} does not tell this computer yet whose name that is. Nothing was set.")),
            _ => return Err(format!("{home} does not answer just now. Nothing was set.")),
        };
        if answer["none"] == true { return Err(format!("{home} names nobody for {login}. It names who is in a project there that this Fleet has joined and lets sign in here, and nobody where two accounts have had that name. Nothing was set.")); }
        let said = |key: &str| answer["person"][key].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(80).collect::<String>();
        let (id, name) = (said("id"), said("name"));
        let number = answer["person"]["github_id"].as_u64().ok_or_else(|| format!("{home} knows {login} as {name} ({id}) and has no GitHub number for that account, so it cannot be told from whoever takes the name next. They get one there when they sign in with GitHub again. Nothing was set."))?;
        let (account, now) = (format!("{url}#{number}"), (self.clock)());
        let mut shown = lock(&self.shown);
        if shown.as_ref().is_some_and(|(of, at)| *of == account && age(*at, now) < SHOWN_S) { return Ok(account); }
        *shown = Some((account, now));
        Err(format!("Not set yet. At their last sign-in on {home}, {login} was {name} ({id}). If that is who you mean, press again."))
    }

    fn find(&self, token: &str) -> Option<Arc<Session>> {
        if token.is_empty() { return None; }
        lock(&self.sessions).get(&sha256_hex(token.as_bytes())).filter(|session| session.row.until > now_epoch()).cloned()
    }

    /// Whether this cookie is somebody's sign-in here. Asks nobody.
    pub(crate) fn holds(&self, token: &str) -> bool { self.find(token).is_some() }

    /// Change the table only once its file holds the change.
    fn change<T>(&self, by: impl FnOnce(&mut BTreeMap<String, Arc<Session>>) -> T) -> std::io::Result<T> {
        let mut held = lock(&self.sessions);
        let mut next = held.clone();
        next.retain(|_, session| session.row.until > now_epoch());
        let out = by(&mut next);
        let rows: Vec<&Row> = next.values().map(|session| &session.row).collect();
        crate::sessions::write_private(&self.state_root.join(SESSIONS_FILE), json!({"v": 1, "people": rows}).to_string().as_bytes())?;
        *held = next;
        Ok(out)
    }

    /// End this sign-in here; it asks nobody. True when it stood and is gone.
    pub(crate) fn sign_out(&self, token: &str) -> bool { self.end(&sha256_hex(token.as_bytes())) }

    /// A file that cannot be written ends it all the same until the next start of fleetd.
    fn end(&self, hash: &str) -> bool {
        match self.change(|table| table.remove(hash).is_some()) {
            Ok(stood) => stood,
            Err(_) => { lock(&self.sessions).remove(hash); false }
        }
    }

    /// Who holds this cookie now. None: nobody.
    pub(crate) fn signed(&self, token: &str) -> Result<Option<Signed>, Unanswered> {
        let Some(session) = self.find(token) else { return Ok(None) };
        let row = &session.row;
        // One question at a time for each sign-in, held by no other: whoever waits here reads what the first one heard.
        let mut said = lock(&session.said);
        let let_in: Vec<LetIn> = self.let_in()?.into_iter().filter(|one| one.url == row.url).collect();
        let mut ids: Vec<String> = let_in.iter().map(|one| one.id.clone()).collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() { self.end(&row.token); return Ok(None); }
        let now = (self.clock)();
        if !said.as_ref().is_some_and(|held| held.asked == ids && age(held.at, now) < held.good_s) {
            let (status, answer) = self.ask(&row.url, "/auth/hub/who", &json!({"ref": row.named, "redirect_uri": row.address, "projects": ids}));
            if status == 200 && answer.as_ref().is_some_and(|a| a["gone"] == true) { self.end(&row.token); return Ok(None); }
            let who = answer.filter(|_| status == 200).and_then(|answer| read(&answer, &ids));
            // Another person's answer is no answer about him.
            if who.as_ref().is_some_and(|who| who.id != row.id || who.number.zip(row.number).is_some_and(|(now, then)| now != then) || who.places.is_empty()) { self.end(&row.token); return Ok(None); }
            *said = Some(match who {
                Some(who) => Said { at: now, good_s: who.good_s, asked: ids, number: who.number, places: Ok(who.places) },
                None => Said { at: now, good_s: AGAIN_S as f64, asked: ids, number: None, places: Err(Unanswered) },
            });
        }
        // Signed out while this waited.
        if !lock(&self.sessions).contains_key(&row.token) { return Ok(None); }
        let held = said.as_ref().ok_or(Unanswered)?;
        let places = held.places.clone()?;
        let account = held.number.filter(|number| Some(*number) == row.number).map(|number| format!("{}#{number}", row.url));
        let people = let_in.iter().filter_map(|one| {
            let place = places.iter().find(|place| place.id == one.id)?;
            let may_ask = if place.work && one.works_for(&row.id) { MayAsk::Work } else { MayAsk::Talk };
            Some(Person { id: row.id.clone(), name: row.name.clone(), role: place.role, by: By::Linked { project: one.project.clone(), may_ask: Some(may_ask) } })
        }).collect();
        let home = row.url.split_once("://").ok_or(Unanswered)?.1.to_owned();
        Ok(Some(Signed { home, account, people }))
    }

    /// The person a thing `of` this computer or a project is asked for. Of the computer itself he is somebody, whom
    /// [fleetd_room::people::may] then gives nothing.
    pub(crate) fn person(&self, token: &str, of: Of<'_>) -> Result<Option<Person>, Unanswered> {
        let Some(signed) = self.signed(token)? else { return Ok(None) };
        Ok(signed.people.into_iter().find(|person| match (of, &person.by) {
            (Of::Computer, _) => true,
            (Of::Project(asked), By::Linked { project, .. }) => project == asked,
            _ => false,
        }))
    }

    /// Where his browser goes to sign in at `url`, one of [Self::homes], and what it holds meanwhile.
    pub(crate) fn begin(&self, url: &str, address: &str) -> Result<(String, String), &'static str> {
        let let_in = self.let_in().map_err(|_| "The list of who may sign in here does not read just now. Try again in a moment.")?;
        let mut projects: Vec<String> = let_in.into_iter().filter(|one| one.url == url).map(|one| one.id).collect();
        projects.sort();
        projects.dedup();
        if projects.is_empty() { return Err("Nobody signs in here with that site."); }
        let broken = "This computer could not start a sign-in. Try again in a moment.";
        let seed = fleetd_chat::machinekey::ensure(&self.state_root).map_err(|_| broken)?;
        let (state, verifier) = (secret().ok_or(broken)?, secret().ok_or(broken)?);
        let to = format!("{url}/auth/hub/authorize?key={}&redirect_uri={}&state={state}&code_challenge={}&code_challenge_method=S256",
            hex_encode(&ed25519_public_key(&seed)), qenc(address), crate::door::base64_url(&sha256(&[verifier.as_bytes()])));
        let started = serde_json::to_string(&Started { state, verifier, url: url.to_owned(), address: address.to_owned(), projects }).map_err(|_| broken)?;
        // A browser keeps no longer cookie.
        if started.len() > 1900 { return Err("Too many projects are let in here for one sign-in."); }
        Ok((to, hex_encode(started.as_bytes())))
    }

    /// He is back from the site: the cookie of his new session, or why there is none and with which status. `started` is what
    /// this browser held; the projects are those it was started for that the list still names.
    pub(crate) fn finish(&self, started: &str, state: &str, code: &str, address: &str) -> Result<(String, String), (u16, &'static str)> {
        let started: Started = hex_decode_lower(started).and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or((400, "This sign-in was not started in this browser, or it took longer than 10 minutes."))?;
        if state.is_empty() || !token_equal(state, &started.state) || address != started.address { return Err((400, "This is the way back of another sign-in.")); }
        if code.len() != 64 || !code.bytes().all(|b| b.is_ascii_hexdigit()) { return Err((400, "The site sent no sign-in along.")); }
        let silent = (503, "That site does not answer just now, so nobody is signed in. Try again in a moment.");
        let let_in = self.let_in().map_err(|_| silent)?;
        let mut projects: Vec<String> = let_in.into_iter().filter(|one| one.url == started.url && started.projects.contains(&one.id)).map(|one| one.id).collect();
        projects.sort();
        projects.dedup();
        if projects.is_empty() { return Err((403, "The owner of this computer no longer lets that project in.")); }
        let _turn = self.turns.iter().find_map(|turn| turn.try_lock().ok()).ok_or((503, "Others are signing in just now. Start again in a moment."))?;
        let at = (self.clock)();
        let (status, answer) = self.ask(&started.url, "/auth/hub/token", &json!({"code": code, "code_verifier": started.verifier, "redirect_uri": address, "projects": projects}));
        if status == 400 { return Err((403, "That site did not accept this sign-in. Start it again.")); }
        let who = answer.filter(|_| status == 200).and_then(|answer| read(&answer, &projects)).filter(|who| !who.places.is_empty() && !who.named.is_empty()).ok_or(silent)?;
        let broken = (503, "This computer could not keep the sign-in, so nobody is signed in. Try again in a moment.");
        let token = secret().ok_or(broken)?;
        let row = Row { token: sha256_hex(token.as_bytes()), url: started.url, address: address.to_owned(), named: who.named, id: who.id.clone(), number: who.number, name: who.name, until: now_epoch() + self.ttl_s as f64 };
        let session = Arc::new(Session { said: Mutex::new(Some(Said { at, good_s: who.good_s, asked: projects, number: who.number, places: Ok(who.places) })), row });
        self.change(|table| {
            while table.len() >= self.max {
                let Some(oldest) = table.iter().min_by(|a, b| a.1.row.until.total_cmp(&b.1.row.until)).map(|(hash, _)| hash.clone()) else { break };
                table.remove(&oldest);
            }
            table.insert(session.row.token.clone(), session);
        }).map_err(|_| broken)?;
        // Lax: he comes from another site, and a start from a phone's home screen counts as such too.
        Ok((format!("{}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}", crate::door::SESSION_COOKIE, self.ttl_s), who.id))
    }

    fn ask(&self, url: &str, path: &str, body: &Value) -> (u16, Option<Value>) {
        // Made at the owner's first press; without it nobody could have recorded this computer.
        match fleetd_chat::machinekey::seed(&self.state_root) { Ok(Some(seed)) => ask(&seed, url, path, body), _ => (0, None) }
    }
}

/// Who the site says he is, and his places in the projects `asked` for and no other. None: it does not read.
fn read(answer: &Value, asked: &[String]) -> Option<Who> {
    let id = answer["person"]["id"].as_str().filter(|id| !id.is_empty() && id.len() <= 200 && !id.contains(|c: char| c.is_whitespace() || c.is_control()))?;
    let places = answer["projects"].as_array()?.iter().filter_map(|place| {
        let role = match place["role"].as_str()? { "owner" => Role::Owner, "admin" => Role::Admin, "member" => Role::Member, "viewer" => Role::Viewer, _ => return None };
        let id = place["project"].as_str().filter(|id| asked.iter().any(|one| one == id))?;
        Some(Place { id: id.to_owned(), role, work: place["may_ask"] == "work" })
    }).collect();
    let name: String = answer["person"]["name"].as_str().unwrap_or(id).chars().filter(|c| !c.is_control()).take(80).collect();
    Some(Who { id: id.to_owned(), number: answer["person"]["github_id"].as_u64(), name, places, named: answer["ref"].as_str().unwrap_or("").to_owned(), good_s: answer["fresh_s"].as_u64().unwrap_or(FRESH_S).min(FRESH_S) as f64 })
}
