
use super::*;
use crate::people::{person, someone, Listed};
use crate::registry::post as press;
use fleetd_chat::members::{by_a_person, mark, own_words, VISITOR};
use fleetd_infra::{outside, people_list};
use fleetd_room::people::{may, By, Of, Person, Right, To};

const TEXT_MAX: usize = 8_000;
pub(super) const TAKEN_BACK: &str = "This message was taken back.";

/// One place he may open: a room by the name of its file, or an agent. As `person`, who he is by his role there,
/// else by name.
#[derive(Clone)]
struct Place { room: String, open: Open, agent: Option<String>, person: Option<Person> }

/// Where two grants meet in one place, the one that lets him write counts, and he reads it as far back as either lets him.
fn one_each(all: Vec<Place>) -> Vec<Place> {
    let mut places: Vec<Place> = Vec::new();
    for place in all {
        match places.iter_mut().find(|stands| stands.room == place.room) {
            Some(stands) => {
                // None, all of it, is the least.
                let (since, named) = (stands.open.since.min(place.open.since), stands.open.named || place.open.named);
                if place.open.writes && !stands.open.writes { *stands = place; }
                (stands.open.since, stands.open.named) = (since, named);
            }
            None => places.push(place),
        }
    }
    places
}

fn opened(places: Vec<Place>) -> BTreeMap<String, Open> { places.into_iter().map(|place| (place.room, place.open)).collect() }

/// A row as somebody who is not the owner reads it, or None: what stands in a room for one agent alone or as a record is not the
/// room's talk, a message taken back says no more than that, and whose words these are its head says already. Of what was said
/// before he was let in he reads neither the row nor what a newer one bears of it (`Eyes::hears`).
pub(super) fn as_read(row: &Row, room: &str, by: &Eyes) -> Option<Row> {
    let heard = |ts: &str| by.hears(room, row.get(ts).and_then(Value::as_str).unwrap_or(""));
    if !room.starts_with(DM_PREFIX) && (truthy(row.get("dm")) || truthy(row.get("ambient"))) { return None; }
    if !heard("ts") || truthy(row.get("react")) && !heard("tts") { return None; }
    let mut row = row.clone();
    if !by.hears(room, row.get("rts").and_then(Value::as_str).unwrap_or("")) { for key in ["reply_to", "rts", "rfrom", "rtext"] { row.remove(key); } }
    if row.get("redacted").is_some_and(|r| !r.is_null()) {
        row.remove("redacted");
        row.insert("text".into(), json!(TAKEN_BACK));
        return Some(row);
    }
    if by_a_person(&row).is_some() {
        if let Some(said) = own_words(&row).map(|(_, said)| said.to_owned()) { row.insert("text".into(), json!(said)); }
        row.remove("foreign");
    }
    Some(row)
}

/// The word a person's rows stand under. A name with no letter of ours gives none, so it is his id that does.
pub(super) fn stands_as(who: &fleetd_room::people::Person) -> String {
    if who.name.contains(|c: char| c.is_ascii_alphanumeric()) { slug(&who.name) } else { format!("{PERSON}-{}", &fleetd_infra::crypto::sha256_hex(who.id.as_bytes())[..8]) }
}

/// Why nobody may come in under this name, or None. His words stand under it, so it may be nobody else's here.
pub(crate) fn name_taken(store: &ChatStore, settings: &ChatSettings, name: &str) -> Option<&'static str> {
    if fleetd_chat::needs_act::owner_names(settings).iter().any(|n| n.eq_ignore_ascii_case(name)) || name.eq_ignore_ascii_case(fleetd_chat::fleets::OWNER) || fleetd_chat::store::is_service_name(settings, name) {
        return Some("The name you were given is somebody else's here. Ask for another one.");
    }
    match fleetd_chat::roster::on_roster(store, name) {
        Some(false) => None,
        Some(true) => Some("The name you were given is an agent's here. Ask for another one."),
        None => Some("It can't be told now whose name this is. Try again in a moment."),
    }
}

/// The words of a message, or why it has none that go.
pub(super) fn his_text(fields: &Map<String, Value>) -> Result<&str, (u16, Value)> {
    let text = trimmed_str(fields, "text").ok_or_else(|| err_json(400, "Write something first."))?;
    if text.chars().count() > TEXT_MAX { return Err(err_json(413, format!("A message is at most {TEXT_MAX} letters. Nothing was sent."))); }
    Ok(text)
}

pub(super) fn not_his_to_call(other: &str, agents: &[String]) -> (u16, Value) {
    let agents = if agents.is_empty() { "nobody by name".to_owned() } else { format!("@{}", agents.join(", @")) };
    err_json(403, format!("You can't call @{other} here, you can call {agents}. Nothing was sent."))
}

/// The first name `text` calls that is not in `may`. Wider than every reader of an address, code spans and emails
/// after a sign included: a refusal here costs him one more try, a miss wakes somebody who was not named for him.
fn calls_other<'t>(text: &'t str, may: &[String]) -> Option<&'t str> {
    text.match_indices('@').find_map(|(at, _)| {
        if text[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric()) { return None; }
        let rest = &text[at + 1..];
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))).unwrap_or(rest.len());
        let name = rest[..end].trim_end_matches('.');
        (!name.is_empty() && !may.iter().any(|m| m.eq_ignore_ascii_case(name))).then_some(name)
    })
}

/// Adds to a row's `foreign` record the project in which its writer holds his role. Whom the owner lets ask for work there is one of
/// ours in the turn it opens, for as long as that stands on the list.
pub(crate) fn of_project(who: &Person, foreign: &mut Value) {
    let By::LocalProject { project, .. } = &who.by else { return };
    if project.is_empty() { return; }
    foreign["project"] = project.as_str().into();
    if may(who, Right { to: To::AskAgent, of: Of::Project(project) }) {
        foreign[outside::MEMBER] = true.into();
        foreign[outside::LET_IN] = people_list::word(&who.id, project).into();
    }
}

impl ChatPage {
    /// [`name_taken`] by this page's own store.
    pub(crate) fn name_taken(&self, name: &str) -> Option<&'static str> { name_taken(&self.store, &self.settings, name) }

    /// The rooms of a project by their names, each with whether it is the project's own, which is there before anybody wrote in it:
    /// that one, and each that begins with its name and a dash.
    fn project_rooms(&self, project: &str, rooms: &[String]) -> Vec<(String, bool)> {
        let global = self.store.fleet_global();
        let Some(projects) = fleetd_chat::owner_cards::registered_projects(global) else { return Vec::new() };
        let names: Vec<(String, &str)> = projects.iter().map(|(key, entry)| (slug(entry.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key)), key.as_str())).collect();
        let own: Vec<&String> = names.iter().filter(|(_, key)| *key == project).map(|(name, _)| name).collect();
        let missing = own.iter().filter(|name| !rooms.contains(name) && !self.store.room_path(name).exists()).copied();
        rooms.iter().chain(missing).filter(|room| {
            let of = fleetd_seats::record::room_project(room, names.iter().map(|(name, _)| name.as_str()));
            // A name two projects have says of neither.
            let mut keys = names.iter().filter(|(name, _)| Some(name) == of.as_ref()).map(|(_, key)| *key);
            keys.next() == Some(project) && keys.next().is_none()
        }).map(|room| (room.clone(), own.contains(&room))).collect()
    }

    /// The agents of a project he may write to; none while the records of the agents do not read.
    fn project_agents(&self, project: &str) -> Vec<String> {
        let agents = fleetd_seats::record::standing_seats_of(&self.store.global_dir, self.store.fleet_global(), project, &[]).unwrap_or_default();
        agents.into_keys().filter(|seat| self.reads(seat) && fleetd_chat::roster::on_roster(&self.store, seat) == Some(true)).collect()
    }

    /// What a role opens (`people::may`): the rooms of its project, those too that this Fleet keeps for several, each with whether
    /// he may write there, and the agents he may ask. A linked home's project opens nothing by its own name, which somebody else chose: here a project of another people
    /// may be called so. What is his here stands on the owner's list.
    fn by_role(&self, person: &Person, rooms: &[String]) -> Vec<Place> {
        let By::LocalProject { project, .. } = &person.by else { return Vec::new() };
        let can = |to| may(person, Right { to, of: Of::Project(project) });
        let rooms = if can(To::ReadPage) { self.project_rooms(project, rooms) } else { Vec::new() };
        let agents = if can(To::AskAgent) { self.project_agents(project) } else { Vec::new() };
        let kept = if can(To::ReadPage) { self.kept_rooms(person, project) } else { Vec::new() };
        rooms.into_iter().filter(|(room, _)| self.ordinary(room)).map(|(room, named)| Place { room, open: Open { writes: can(To::Chat), named, ..Open::default() }, agent: None, person: Some(person.clone()) })
            .chain(kept.into_iter().map(|room| Place { room, open: Open { writes: can(To::Chat), named: true, kept: true, since: None }, agent: None, person: Some(person.clone()) }))
            .chain(agents.into_iter().map(|seat| Place { room: dm_room(&seat), open: Open { writes: true, ..Open::default() }, agent: Some(seat), person: Some(person.clone()) })).collect()
    }

    /// Everything open to somebody who is not the owner, by the role with which he is signed in and by the line of the owner's list
    /// with his id, and that line. Nothing where neither says so, and nothing while the list does not read.
    fn open_to(&self, who: &Person) -> (Vec<Place>, Option<Listed>) {
        let listed = self.listed_people().into_iter().find(|one| one.id == who.id);
        let named = listed.as_ref().map_or_else(Vec::new, |one| self.places(one));
        (one_each(self.by_role(who, &partial_rooms(&self.store, false).0).into_iter().chain(named).collect()), listed)
    }

    pub(super) fn listed_people(&self) -> Vec<Listed> { Listed::standing(people_list::now(self.store.settings_root()).as_ref()) }

    /// By whose eyes somebody reads who is signed in here and is not the owner.
    pub(super) fn eyes_of_person(&self, who: &Person) -> Eyes {
        let (places, listed) = self.open_to(who);
        Eyes { whose: Viewer::of(who), names: vec![listed.map_or_else(|| stands_as(who), |one| one.name)], open: Some(opened(places)) }
    }

    /// Whether a person wrote the row at this console, where his session vouches for him as an agent's signature does for it.
    pub(super) fn by_a_person(&self, row: &Row) -> bool { by_a_person(row).is_some() || fleetd_chat::needs_act::owner_message(row, &self.settings) }

    /// By whose eyes somebody of the owner's list reads here.
    pub(crate) fn eyes_of_listed(&self, who: &Listed) -> Eyes { Eyes { whose: Viewer::of(&someone(who)), names: vec![who.name.clone()], open: Some(opened(self.places(who))) } }

    fn ordinary(&self, room: &str) -> bool {
        !room.starts_with(DM_PREFIX) && self.shared_lookup(room).is_none_or(|(_, found)| matches!(found, shared::SharedRoom::Ordinary))
    }

    /// What the owner's list opens to one person of it: by each role he holds in a project, and by name, where a room is his from
    /// the moment he was let in. A private lane of the owner's is never his by this list, and a shared room by his role alone.
    fn places(&self, who: &Listed) -> Vec<Place> {
        let rooms = partial_rooms(&self.store, false).0;
        let mut all: Vec<Place> = who.grants.iter().filter_map(|grant| person(who, Of::Project(&grant.project))).flat_map(|person| self.by_role(&person, &rooms)).collect();
        let named: Vec<String> = who.rooms.iter().map(|name| roomname::key(&self.settings, name)).filter(|room| rooms.contains(room) && self.ordinary(room)).collect();
        if !named.is_empty() {
            let since = Some(crate::people::let_in_at(&self.store.global_dir, who));
            all.extend(named.into_iter().map(|room| Place { room, open: Open { writes: who.talk, since, named: true, kept: false }, agent: None, person: None }));
        }
        all.extend(who.agents.iter().filter(|seat| self.reads(seat) && fleetd_chat::roster::on_roster(&self.store, seat) == Some(true)).map(|seat| Place { room: dm_room(seat), open: Open { writes: who.talk, ..Open::default() }, agent: Some(seat.clone()), person: None }));
        let mut places = one_each(all);
        for place in &mut places { place.open.writes &= who.writes; }
        places
    }

    /// A kept room gets its project from the role that opened it, not from a card id or a room name.
    pub(super) fn may_answer_here(&self, by: &Eyes, room: &str) -> bool {
        if !by.writes(room) || !self.settings.try_snapshot().is_ok_and(|s| s.flag(fleetd_chat::owner_cards::PEOPLE_ANSWER)) { return false; }
        let Some(one) = self.listed_people().into_iter().find(|one| Viewer::of(&someone(one)) == by.whose) else { return false };
        self.places(&one).into_iter().find(|p| p.room == room && p.open.kept && p.open.writes).and_then(|p| p.person).is_some_and(|me| {
            let By::LocalProject { project, .. } = &me.by else { return false };
            may(&me, Right { to: To::AnswerCard, of: Of::Project(project) })
        })
    }

    /// What somebody who is not the owner does on the Chat page, by the address the page presses; None for a press that is not his.
    /// With `listed` he came by the owner's list, else he is signed in here as `from` says.
    pub(crate) fn person_presses(&self, path: &str, fields: &Map<String, Value>, from: &Sender, listed: Option<&Listed>) -> Option<(u16, Value)> {
        Some(match path {
            press::CHAT_FIND => self.find_words(fields, Some(from)),
            press::CHAT_READ => self.mark_read(fields, Some(from)),
            press::REACT => self.react_shared(fields, Some(from))?,
            press::CHAT_TAKE_BACK => self.take_back(fields, Some(from)),
            press::VERDICT => self.answer_shared(fields, from)?,
            press::CHAT_VOTE => self.vote(fields, Some(from)),
            press::PROJECTS_RULE => self.set_rule(fields, Some(from)),
            press::CHAT | press::REPLY | press::DM => self.person_says(path, fields, from, listed),
            _ => return None,
        })
    }

    /// [`Self::person_presses`] of somebody of the owner's list.
    pub(crate) fn listed_presses(&self, who: &Listed, path: &str, fields: &Map<String, Value>) -> Option<(u16, Value)> {
        self.person_presses(path, fields, &Sender { who: someone(who), from: SentFrom::Device, name: None }, Some(who))
    }

    /// His message in a room of his, or to an agent in the lane it keeps with him. By a role in a project it bears that role and
    /// calls that project's agents, as far as he may ask them; in a room named for him it calls those named for him.
    pub(super) fn person_says(&self, path: &str, fields: &Map<String, Value>, from: &Sender, listed: Option<&Listed>) -> (u16, Value) {
        let (places, line) = listed.map_or_else(|| self.open_to(&from.who), |one| (self.places(one), Some(one.clone())));
        let (name, named) = line.map_or_else(|| (stands_as(&from.who), Vec::new()), |one| (one.name, one.agents));
        if let Some(why) = self.name_taken(&name) { return err_json(403, why); }
        let (seat, room) = (trimmed_field(fields, "seat"), roomname::key(&self.settings, &trimmed_field(fields, "room")));
        let his = |place: &Place| match &place.agent { Some(agent) => path == press::DM && *agent == seat, None => path != press::DM && place.room == room };
        let Some(place) = places.into_iter().find(his) else { return err_json(403, "This is not open to you. Nothing was sent."); };
        if !place.open.writes { return err_json(403, "You can read here. Writing was not given to you."); }
        if path == press::REPLY && trimmed_str(fields, "to").is_none() { return err_json(400, "to and text are required"); }
        let agents = match place.person.as_ref().map(|person| (person, &person.by)) {
            None => named,
            Some((person, By::LocalProject { project, .. })) if may(person, Right { to: To::AskAgent, of: Of::Project(project) }) => self.project_agents(project),
            Some(_) => Vec::new(),
        };
        let from = Sender { who: place.person.clone().unwrap_or_else(|| from.who.clone()), ..from.clone() };
        if place.open.kept { return self.person_writes(&place.room, &agents, fields, &from); }
        self.from_outside(&place, &agents, &name, fields, &from)
    }

    /// Whom somebody who is not the owner may name in `room`: the agents that are his to call, and who else reads there, which wakes
    /// nobody. His page writes no other name before an answer (console_chat.js), and [`Self::from_outside`] takes no other.
    pub(super) fn named_here(&self, room: &str, agents: &[String]) -> Vec<String> {
        let people = self.listed_people().into_iter().filter(|one| self.places(one).iter().any(|other| other.room == room && other.agent.is_none())).map(|one| one.name);
        agents.iter().cloned().chain(self.owner_names()).chain(people).collect()
    }

    /// What `who` hears where he calls an agent on the owner's own plan, and whom of `agents` he can ask instead.
    pub(super) fn on_his_own_plan(&self, who: &Person, agents: &[String], called: &[&String]) -> Option<(u16, Value)> {
        if called.is_empty() { return None; }
        let shared = fleetd_chat::roster::shared_plans(&self.store);
        let allowed = |seat: &str| fleetd_room::people::plan_allows(who, shared(seat));
        let seat = called.iter().find(|seat| !allowed(seat))?;
        let instead = agents.iter().find(|other| allowed(other)).map_or_else(String::new, |other| format!(" Ask @{other} instead."));
        Some(err_json(403, format!("@{seat} {}.{instead} Nothing was sent.", fleetd_infra::seatfamily::ONLY_ITS_OWNER)))
    }

    /// One message of somebody who is not the owner: under `name`, marked as from outside (`foreign`) and with who he is, so no
    /// reader takes it for an agent's or the owner's word, its tags count for nothing, and no away state or read mark of the
    /// owner's is touched. It calls the agent whose lane with him this is, and of `agents` those it names. By a role in a project
    /// his words are kept beside the record of the owner's, never in it.
    fn from_outside(&self, place: &Place, agents: &[String], name: &str, fields: &Map<String, Value>, from: &Sender) -> (u16, Value) {
        let (agent, whose) = (place.agent.as_deref(), from.viewer());
        let room = &agent.map_or_else(|| place.room.clone(), |_| whose.lane(&place.room));
        let text = match his_text(fields) { Ok(text) => text, Err(refused) => return refused };
        let named = self.named_here(&place.room, agents);
        if let Some(other) = calls_other(text, &named) { return not_his_to_call(other, agents); }
        let project = match &from.who.by { By::LocalProject { project, .. } => Some(project.as_str()), _ => None };
        // A friend holds no role.
        let service = if project == Some("") { VISITOR } else { PERSON };
        // Of words from outside only the names at their head are heard (`chat_lead::foreign_lead`).
        let called = agents.iter().filter(|seat| agent == Some(seat.as_str()) || fleetd_chat::address::mentions(text, seat));
        let called: Vec<_> = called.collect();
        if let Some(refused) = self.on_his_own_plan(&from.who, agents, &called) { return refused; }
        let line = format!("{}{}{text}", called.into_iter().map(|seat| format!("@{seat} ")).collect::<String>(), mark(service, name));
        let mut foreign = json!({"service": service, "channel": room, "author": name, "person": fleetd_chat::ownerproof::person(&from.who)});
        of_project(&from.who, &mut foreign);
        let opts = PostOptions {
            origin: Some(service.into()), idem_key: once_of(fields).map(|once| format!("{service}/{}/{once}", from.who.id)), foreign: Some(foreign),
            whose, ..PostOptions::default()
        };
        let to = trimmed_field(fields, "to");
        let written = match agent {
            Some(seat) => chat_dm(&self.store, seat, name, &line, &opts),
            None if to.is_empty() => post(&self.store, room, name, &line, &opts).map(|row| (room.clone(), row)),
            None => chat_reply(&self.store, room, name, &to, &line, &opts).map(|row| (room.clone(), row)),
        };
        let (room, row) = match written {
            Ok(written) => written,
            Err(e) => {
                eprintln!("console: a {service}'s message was not written: {e}");
                return err_json(503, "The message was not written. Try again.");
            }
        };
        if service == PERSON {
            let typed = Typed { to: agent.map(str::to_owned), from: from.clone() };
            if let Err(why) = fleetd_chat::ownerproof::keep_typed(&self.store, &self.settings, &row, &room, text, &typed) {
                eprintln!("console: a person's message {} stands, and the record of it does not: {why}", row.id.as_deref().unwrap_or("?"));
            }
        }
        let said = agent.map_or_else(|| format!("Posted in {}.", roomname::shown(&self.settings, &room)), |seat| format!("Sent to {seat}."));
        (200, json!({"ok": true, "said": said, "room": room, "id": row.id}))
    }
}
