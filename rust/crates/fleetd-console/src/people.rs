//! A line says who he is and what he was given, never how he may prove it anew: a role in a project of this Fleet, rooms and
//! agents by name for a friend, or both. Each grant is asked for itself, and [`fleetd_room::people::may`] alone answers.

use crate::decisions::DecisionStore;
use crate::guards_page::{press_key, presses, question, seen, Put, ROUTE};
use crate::owner_writes::{e400, e503, WriteRes};
use crate::press::{form, END};
use crate::render::esc;
use fleetd_chat::ownerproof::role_of;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
pub(crate) use fleetd_infra::people_list::{Listed, KEY};
use fleetd_infra::people_list::{lines, Grant, NO_LOGIN};
use fleetd_infra::time::{now_epoch, parse_ts_epoch, epoch_ts};
use fleetd_room::people::{By, MayAsk, Of, Person, Role};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// Before the line itself in the id a press sends; "add" alone is the form.
pub(crate) const ID: &str = "visitors:";
/// The id both forms send.
pub(crate) const ADD: &str = "visitors:add";

/// Who he is where a thing `of` a project is asked for: the role he holds there, and nobody anywhere else. He has nothing
/// of the computer itself, whatever his role.
pub(crate) fn person(one: &Listed, of: Of<'_>) -> Option<Person> {
    let Of::Project(project) = of else { return None };
    let grant = one.grants.iter().find(|grant| grant.project == project)?;
    let may_ask = Some(if grant.work { MayAsk::Work } else { MayAsk::Talk });
    Some(Person { id: one.id.clone(), name: one.name.clone(), role: role_of(&grant.role)?, by: By::LocalProject { project: grant.project.clone(), may_ask } })
}

/// The same person where nothing of a project is asked: his id and his name, and no role.
pub(crate) fn someone(one: &Listed) -> Person {
    Person { id: one.id.clone(), name: one.name.clone(), role: Role::Viewer, by: By::LocalProject { project: String::new(), may_ask: None } }
}

/// When the lines that do not say since when were read here first, by the hash of the line: whoever changes a line begins anew.
const FIRST_READ: &str = "run/friends-first-read.json";
static FIRST: Mutex<()> = Mutex::new(());

/// Since when he reads the rooms named for him: what his line says, else the moment this console read that very line first, which
/// is kept from then on. Where it can not be kept he hears from now on alone.
pub(crate) fn let_in_at(state_root: &Path, one: &Listed) -> i64 {
    if let Some(since) = one.since { return since; }
    let _held = FIRST.lock().unwrap_or_else(PoisonError::into_inner);
    let (path, line) = (state_root.join(FIRST_READ), sha256_hex(one.line().as_bytes()));
    let mut kept: BTreeMap<String, String> = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false).ok().and_then(|(bytes, _)| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    if let Some(at) = kept.get(&line).and_then(|at| parse_ts_epoch(at)) { return at as i64; }
    let now = now_epoch() as i64;
    kept.insert(line, epoch_ts(now));
    if let Err(why) = crate::sessions::write_private(&path, json!(kept).to_string().as_bytes()) { eprintln!("console: since when a friend reads was not kept: {why}"); }
    now
}

/// The part of the Guards page. `sites`: those whose people may sign in here, where somebody of the list may have an account.
pub(crate) fn section(held: Option<&Value>, end: Option<f64>, press: bool, sites: &[String]) -> String {
    let lines = lines(held);
    if !press { return String::new(); }
    let mut out = r#"<h2>People of this Fleet</h2><details class="gd-run"><summary>What a person you let in may do, and what they may not</summary><p class="sub">Somebody you let in opens this console’s address on a phone or laptop signed in to your Tailscale network with their own login, or comes in by a link you make here, which works once. With a role in a project they see its rooms and have a room of their own with each of its agents; a friend sees the rooms and agents you name, and there only what is said from then on. They can call only agents of a kind named in <code>seat.shared_families</code>; an agent on a personal plan, such as Claude or Codex, refuses them. Nobody but you sees any other page, a setting or a key. Their words stand under their name and never count as yours. An agent they write to works on this computer and can read what lies on it.</p></details><div class="gds">"#.to_owned();
    let expected = seen(&lines.join("\n"), end);
    for line in &lines {
        let list = |names: &[String]| if names.is_empty() { "none".to_owned() } else { names.join(", ") };
        let (title, says) = match Listed::read(line) {
            Some(one) => {
                let mut says = if one.grants.is_empty() { String::new() } else { format!("Here as {}. ", one.says()) };
                if one.grants.is_empty() || !one.rooms.is_empty() || !one.agents.is_empty() {
                    let _ = write!(says, "Rooms: {}. Agents: {}. May {}. ", list(&one.rooms), list(&one.agents), if one.talk { "read and write" } else { "read" });
                }
                if let Some(since) = one.since.filter(|_| !one.rooms.is_empty()) { let _ = write!(says, "Reads what was said there since {}. ", crate::outward::pacific(since as f64)); }
                if let Some((site, _)) = one.account.rsplit_once('#') { let _ = write!(says, "Signs in with an account on {} too. ", home(site)); }
                if !one.until.is_empty() { let _ = write!(says, "Until {}{}.", end_of(&one), if one.over() { ", which is over" } else { "" }); }
                (format!("{} ({})", one.name, if one.login == NO_LOGIN { "by your link" } else { &one.login }), says)
            }
            None => ((*line).to_owned(), "This line does not read, so it lets nobody in.".to_owned()),
        };
        let id = format!("{ID}{line}");
        let _ = write!(out, r#"<article {} class="gd" data-visitor><h3>{}</h3><p class="gd-eg">{}</p>"#, question(&id, &title, "people of this Fleet visitor sign in"), esc(&title), esc(says.trim_end()));
        presses(&mut out, ROUTE, &id, &json!({"id": id, "expected": expected}), &[("link", "Make a link to come in"), ("no", "Take off the list")], "", None);
        out.push_str("</article>");
    }
    let typed = r#"autocapitalize="off" autocorrect="off" spellcheck="false""#;
    let who = format!(r#"<p class="sub">The same name or login again changes that person: what you leave empty stays.</p><label>Their name here, small letters and digits<input name="name" placeholder="mia" {typed}></label><label>Their Tailscale login, or nothing if they come by a link<input name="login" placeholder="mia@example.com" {typed}></label>{}"#, match sites {
        [] => String::new(),
        [one] => format!(r#"<label>Their GitHub name, if they sign in with {}<input name="github" {typed}></label>"#, esc(home(one))),
        all => format!(r#"<label>Their GitHub name, if they sign in with a project’s site<input name="github" {typed}></label><label>That site<select name="site">{}</select></label>"#, all.iter().map(|one| format!(r#"<option value="{}">{}</option>"#, esc(one), esc(home(one)))).collect::<String>()),
    });
    // Two kinds of people, each with its own fields; the answer stands in the form that was sent.
    for (at, title, fields) in [
        ("visitors:add", "Let in somebody who works on a project with you", format!(r#"<label>Project<input name="project" {typed}></label><label>Their role there<select name="role"><option>member</option><option>viewer</option><option>admin</option><option>owner</option><option value="none">none any more</option></select></label><label>Its agents<select name="ask"><option value="talk">do no work for them</option><option value="work">work for them when asked</option></select></label><label>Their last day, if there is one<input name="until" type="date"></label>"#)),
        ("visitors:friend", "Let in a friend who looks in", format!(r#"<label>Rooms, with commas<input name="rooms" {typed}></label><label>Agents, with commas<input name="agents" {typed}></label><label>There they may<select name="may"><option value="look">only read</option><option value="talk">read and write</option></select></label><label>Their last day<input name="until" type="date"></label>"#)),
    ] {
        let _ = write!(out, r#"<details><summary>{title}</summary>{}{who}{fields}<button name="mode" value="yes">Let them in</button>{END}</details>"#, form(ROUTE, at, &json!({"id": ADD, "expected": expected})));
    }
    out.push_str("</div>");
    out
}

fn home(site: &str) -> &str { site.split_once("://").map_or(site, |(_, host)| host) }

/// When his line ends, as the owner's clock says it: a day counts to its end in UTC, which is the afternoon of that day here.
pub(crate) fn end_of(one: &Listed) -> String { one.ends().map_or_else(|| one.until.clone(), crate::outward::pacific) }

/// One press: a person in, changed or out. `account` is what the site said to a GitHub name (http/linked_door.rs `with_account`).
pub(crate) fn post(store: &DecisionStore, what: &str, payload: &Map<String, Value>) -> WriteRes {
    let word = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("").trim();
    let (mode, expected) = (word("mode"), word("expected"));
    let held = |value: Option<&Value>| lines(value).join("\n");
    if mode == "no" {
        press_key(store, KEY, expected, |_, value| {
            if !lines(value).contains(&what) { return Err(e400("That person is not on the list; nothing was set.")); }
            Ok((held(value), Put::Drop(vec![what.to_owned()])))
        })?;
        return Ok(json!({"ok": true, "said": "Off the list. That page answers no more."}));
    }
    if (what, mode) != ("add", "yes") { return Err(e400("That is not a line of the list; nothing was set.")); }
    let list = |key: &str| word(key).split(',').map(|w| w.trim().trim_start_matches(['#', '@'])).filter(|w| !w.is_empty()).map(str::to_owned).collect::<Vec<_>>();
    let (login, name, project, rooms, agents) = (word("login"), word("name"), word("project"), list("rooms"), list("agents"));
    if [login, name, project, word("until")].into_iter().chain(rooms.iter().chain(&agents).map(String::as_str)).any(|w| w.contains(|c: char| c.is_whitespace() || c.is_control())) {
        return Err(e400("A login, a name, a project, a room and an agent hold no spaces. Nothing was set."));
    }
    if (login.is_empty() && name.is_empty()) || login == NO_LOGIN { return Err(e400("Give their login or their name. Nothing was set.")); }
    let chat = fleetd_chat::store::ChatStore::new(store.chat_dir(), store.state_root()).with_settings_root(store.global_dir());
    let settings = chat.settings();
    if !name.is_empty() && crate::chat::name_taken(&chat, &settings, name).is_some() {
        return Err(e400("That name is yours, an agent's or a service's here. Give another one. Nothing was set."));
    }
    let account = word("account");
    if !account.is_empty() && !account.rsplit_once('#').is_some_and(|(site, number)| site.contains("://") && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())) {
        return Err(e400("An account is known by its number at a site. Nothing was set."));
    }
    let known = fleetd_chat::readop::partial_rooms(&chat, false).0;
    if let Some(room) = rooms.iter().find(|room| !known.contains(&fleetd_chat::roomname::key(&settings, room))) { 
        // A shared room stands among the rooms, but it is its project's: who may read it is a role there.
        return Err(e400(fleetd_chat::shared_rooms::project_for(&settings, room).map_or_else(|| format!("There is no room {room} here. Nothing was set."),
            |project| format!("{room} is a shared room of the project {project}: give them a role in {project} instead. Nothing was set."))));
    }
    if let Some(agent) = agents.iter().find(|agent| fleetd_chat::roster::on_roster(&chat, agent) != Some(true)) { return Err(e400(format!("There is no agent {agent} here. Nothing was set."))); }
    let grant = match (project, word("role")) {
        ("", _) | (_, "none") => None,
        (_, role) => {
            if !fleetd_chat::owner_cards::registered_projects(store.global_dir()).is_some_and(|projects| projects.contains_key(project)) {
                return Err(e400(format!("There is no project {project} here. Nothing was set.")));
            }
            if role_of(role).is_none() { return Err(e400("A role is owner, admin, member or viewer. Nothing was set.")); }
            Some(Grant { project: project.to_owned(), role: role.to_owned(), work: word("ask") == "work" && role != "viewer" })
        }
    };
    let fresh = format!("p-{}", hex_encode(&random_bytes::<12>().map_err(|e| e503(format!("Not set: {e}.")))?));
    let said = std::cell::RefCell::new(String::new());
    press_key(store, KEY, expected, |_, value| {
        let all = lines(value);
        // His line is the one with his login; without one, or where he had none yet, the one with his name.
        let part = |line: &str, n: usize| line.split_whitespace().nth(n).unwrap_or("").to_owned();
        let mut his: Vec<&str> = all.iter().copied().filter(|line| !login.is_empty() && part(line, 0) == login).collect();
        if his.is_empty() { his = all.iter().copied().filter(|line| !name.is_empty() && part(line, 1) == name && (login.is_empty() || part(line, 0) == NO_LOGIN)).collect(); }
        let before = match his.as_slice() {
            [] => None,
            [line] => Some(Listed::read(line).ok_or_else(|| e400("The line of that person does not read: take it off first. Nothing was set."))?),
            _ => return Err(e400("That person stands in two lines: take one off first. Nothing was set.")),
        };
        let was = before.clone().filter(|one| !one.over());
        let mut one = match before {
            Some(one) => one,
            None => {
                let mut one = Listed::read(&format!("{} {name} until=2999-01-01", if login.is_empty() { NO_LOGIN } else { login })).ok_or_else(|| e400("Give them a name of up to 24 small letters and digits. Nothing was set."))?;
                one.id.clone_from(&fresh);
                one
            }
        };
        if !name.is_empty() { name.clone_into(&mut one.name); }
        if !login.is_empty() { login.clone_into(&mut one.login); }
        if !account.is_empty() { account.clone_into(&mut one.account); }
        if his.is_empty() || !word("until").is_empty() { one.until = word("until").to_owned(); }
        if !project.is_empty() { one.grants.retain(|held| held.project != project); }
        one.grants.extend(grant.clone());
        if !rooms.is_empty() { one.rooms.clone_from(&rooms); }
        if !agents.is_empty() { one.agents.clone_from(&agents); }
        if !rooms.is_empty() || !agents.is_empty() { one.talk = word("may") == "talk"; }
        // He was not in a room that is new to him, nor in any while his time was over: then it begins again.
        let stays = was.filter(|was| one.rooms.iter().all(|room| was.rooms.contains(room)));
        one.since = (!one.rooms.is_empty()).then(|| stays.map_or(now_epoch() as i64, |was| let_in_at(store.state_root(), &was)));
        if one.grants.is_empty() && one.rooms.is_empty() && one.agents.is_empty() { return Err(e400("Name a project, a room or an agent; to end it all, take them off the list. Nothing was set.")); }
        // What the reader at the door makes of it, not what was meant here.
        let line = one.line();
        let one = Listed::read(&line).ok_or_else(|| e400("The name is up to 24 small letters and digits, a friend has a last day, and it is a day. Nothing was set."))?;
        if one.over() { return Err(e400("That last day is over already. Nothing was set.")); }
        if all.iter().filter(|line| !his.contains(line)).filter_map(|line| Listed::read(line)).any(|other| other.name == one.name || other.id == one.id || (!account.is_empty() && other.account == one.account)) {
            return Err(e400("Somebody else on the list has that name or that account. Nothing was set."));
        }
        *said.borrow_mut() = format!("{} is on the list{}{}.", one.name, if one.grants.is_empty() { String::new() } else { format!(": {}", one.says()) }, if one.until.is_empty() { String::new() } else { format!(", until {}", end_of(&one)) });
        Ok((held(value), Put::Swap { out: his.iter().map(|line| (*line).to_owned()).filter(|old| *old != line).collect(), put: vec![line] }))
    })?;
    Ok(json!({"ok": true, "said": said.into_inner()}))
}
