//! An agent of ours speaks first in a room of a home that a line joined: `fleet chat post --room ROOM`, ROOM being one there or the
//! line's own here. The door writes the words beside the line's state; the line owes them like an answer, under an id made of
//! the row's, and drops the file once that is on disk. So a kill at any point leaves them to be sent, and the home keeps one.

use crate::line::Line;
use crate::state::{self, Owed, State, Stay};
use crate::wire::{self, Home};
use crate::{rows, Join, SELF};
use fleetd_chat::address::strip_code_spans;
use fleetd_chat::postop::Afar;
use fleetd_chat::store::{slug, ChatStore};
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::outside;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// What the work of such a post starts with in what a line owes: `say:SEAT:ID`.
pub(crate) const WORK: &str = "say:";
/// Between a room's name and its line's, where the name alone does not say which; and behind a name that means the room here.
const AT: &str = ".at.";

/// A joined line, what it knows of its home, and whether our agent is offered there.
type Known = (Join, State, bool);
/// A room there: its id and its name.
type Room<'a> = (&'a String, &'a String);

#[derive(Serialize, Deserialize)]
struct Said {
    id: String,
    seat: String,
    /// The room's id at `home`, and its name there.
    room: String,
    name: String,
    home: String,
    words: String,
    at: i64,
}

/// Posts and reads count even a namesake on a line that does not offer this seat.
fn known(global: &Path, store: &ChatStore, seat: &str, line: Option<&str>) -> Vec<Known> {
    let mut lines = Vec::new();
    for join in store.settings().words("chat.join_rooms").iter().filter_map(|w| Join::read(w).ok()) {
        if join.url == SELF || line.is_some_and(|line| line != join.name) {
            continue;
        }
        let Some(state) = state::written(global, &join.name).filter(|state| {
            state.home == join.url || crate::follow::publishing(global, &join, &state.home)
        }) else { continue };
        let offered = crate::offered(&store.global_dir, store.settings_root(), &join).is_some_and(|seats| seats.keys().any(|s| s.eq_ignore_ascii_case(seat)));
        let offered = offered && !state.left_out.iter().any(|s| s.eq_ignore_ascii_case(seat));
        lines.push((join, state, offered));
    }
    lines
}

/// A local binding yields only to one SELF successor. Check the configured URL before
/// publication can substitute the new address, and both records of the translated id.
pub(crate) fn successor(global: &Path, store: &ChatStore, seat: &str, name: &str) -> Option<(Join, String, String)> {
    fleetd_chat::shared_rooms::project_for(&store.settings(), name)?;
    let lines = known(global, store, seat, None);
    confirmed(&lines, store, name).map(|(join, project, id)| (join.clone(), project, id.clone()))
}

fn confirmed<'a>(lines: &'a [Known], store: &ChatStore, name: &str) -> Option<(&'a Join, String, &'a String)> {
    let mut matches = lines.iter().flat_map(|(join, state, offered)| {
        state.rooms.iter().filter(|(_, called)| slug(called) == name).map(move |(id, _)| (join, state, *offered, id))
    });
    let (join, state, true, id) = matches.next()? else { return None };
    if matches.next().is_some() || state.home != join.url { return None; }
    let came = state.came.as_ref()?;
    if came.from != SELF || came.ids.get(name) != Some(id) { return None; }
    let to = store.moved_room_destination(name, &join.project)?;
    (to.new_address.trim_end_matches('/') == join.url && to.ids.get(name) == Some(id)
        && state.opens.as_ref()?.0 == to.new_project).then_some((join, to.new_project, id))
}

/// What the lines say to [`Afar`], which the post door asks. None: it is about no joined home, or this agent is not offered there
/// and the room here keeps its meaning. Ok: what the sender is told; with `post` the words are written down to go.
///
/// The line's own room here stands for the home's room where everybody named stands: a person who says "ask the agent over
/// there" names no room, and that one is all its agent sees of the line.
pub fn say(global: &Path, store: &ChatStore, afar: &Afar) -> Option<Result<String, String>> {
    let (seat, word) = (afar.seat, afar.room.unwrap_or_default());
    let refused = |why: String| Some(Err(format!("fleet chat: {why} Nothing was sent.")));
    // The address `fleet chat rooms` prints for a joined room: `LINE:ID`, the room by its id over there. It names one
    // room of one line, so it is looked up by that id on that line alone; a miss is a refusal, never a room here of the
    // same shape (a room name here never holds a colon, so this shape is always the address it reads as).
    let addr = word.split_once(':').filter(|(line, id)| !line.is_empty() && !id.is_empty());
    let line_hint = addr.map(|(line, _)| line);
    let mut lines = known(global, store, seat, line_hint.or_else(|| word.rsplit_once(AT).map(|(_, line)| line)));
    for (join, state, _) in &mut lines {
        // The state switches before the setting. A first post in that gap is already queued at the translated room.
        join.url.clone_from(&state.home);
    }
    let not_for = |what: &str, join: &Join| {
        if fleetd_chat::joined_reader(&store.settings(), seat).is_none() {
            return refused(format!("{what} at {}: you read it here, and you write there, on its own page (your Chat page's button `Write on {}`).", join.host(), join.host()));
        }
        let key = if join.name == join.project.to_lowercase() { String::new() } else { format!(" key={}", join.name) };
        refused(format!("{what} at {}, and {seat} is not offered there. Offer it: `fleet room agents {}{key} add {seat}`.", join.host(), join.project))
    };
    let (join, state, room) = if let Some((line, id)) = addr {
        let (join, state, offered) = match lines.as_slice() {
            [(join, state, offered)] => (join, state, *offered),
            [] => return refused(format!("{word} names no room of a line this Fleet joined")),
            _ => return refused(format!("{word} is not the address of one room of one line; say the address `fleet chat rooms` prints")),
        };
        match state.rooms.iter().find(|(rid, _)| rid.as_str() == id) {
            Some((_, called)) if !offered => return not_for(&format!("{} is a room", rows::plain(called)), join),
            Some((rid, called)) => (join, state, (rid, called)),
            None => return refused(format!("{} has no room {id} on the line {line}", join.host())),
        }
    } else {
        let (name, line) = word.rsplit_once(AT).map_or((word, None), |(name, line)| (name, Some(line)));
        let name = slug(name);
        let followed = afar.known && line.is_none() && confirmed(&lines, store, &name).is_some();
        let of_home = |(_, state, _): &&Known| state.rooms.values().any(|called| slug(called) == name);
        let (there, not_offered): (Vec<_>, Vec<_>) = lines.iter().filter(of_home).partition(|(_, _, offered)| *offered);
        match there.as_slice() {
            [] if not_offered.is_empty() || (afar.known && line.is_none()) => match over_there(&lines, afar, &name)? {
                Ok((line, room)) => (&line.0, &line.1, room),
                Err((join, None)) => return not_for("who you name is an agent", join),
                Err((_, Some(why))) => return refused(why),
            },
            [] => {
                let (join, state, _) = not_offered.first()?;
                let called = state.rooms.values().find(|called| slug(called) == name)?;
                return not_for(&format!("{} is a room", rows::plain(called)), join);
            }
            [(join, _, _), ..] if afar.known && line.is_none() && !followed => {
                return refused(format!("{word} names a room here and the room {name} at {}. Say which: --room {word}.here or --room {word}{AT}{}.", join.host(), join.name));
            }
            [(join, state, _)] => {
                let (rid, called) = state.rooms.iter().find(|(_, called)| slug(called) == name)?;
                (join, state, (rid, called))
            }
            several => {
                let each: Vec<String> = several.iter().map(|(join, ..)| format!("--room {name}{AT}{} ({})", join.name, join.host())).collect();
                return refused(format!("more than one joined home has a room {name}. Say which: {}.", each.join(" or ")));
            }
        }
    };
    let (room, called) = (room.0.clone(), rows::plain(room.1));
    // What a guest asks goes back to the room he asked in, and on to no third place.
    let came = |row: &str| state.items.iter().chain(state.answered.iter().map(|a| &a.item)).any(|i| i.room == room && [&i.row, &i.before].into_iter().any(|own| own.as_deref() == Some(row)));
    match outside::guests(global, seat, afar.helper) {
        Ok(marks) => if let Some(other) = marks.iter().find(|mark| !came(&mark.row)) {
            return refused(format!("{} asked in this turn, and not from {called} at {}: what a guest asks goes on to no other place. Answer where the question came from, and say there what you left undone.", outside::plain_name(&other.who), join.host()));
        },
        Err(why) => return refused(format!("it cannot be told whether a guest asked in this turn ({why}), so nothing goes to {}.", join.host())),
    }
    let shut = state.shut || state.stay == Stay::Over;
    if shut {
        return refused(format!("{called} is a room at {}, and the line there is closed: `fleet room join {} {}` with a key that holds opens it.", join.host(), join.url, join.project));
    }
    if let Some((id, words)) = afar.post {
        let said = Said { id: id.into(), seat: seat.into(), room, name: called.clone(), home: join.url.clone(), words: words.into(), at: fleetd_infra::time::now_epoch() as i64 };
        let dir = global.join(".state/room-line").join(format!("{}.say", join.name));
        let kept = create_private_dirs(&dir).map_err(|e| e.to_string()).and_then(|()| {
            let bytes = serde_json::to_vec(&said).map_err(|e| e.to_string())?;
            replace_atomic(&dir.join(format!("{id}.json")), &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
        });
        if let Err(why) = kept {
            return refused(format!("the words for {called} at {} were not written down: {why}.", join.host()));
        }
    }
    Some(Ok(format!("fleet chat: goes to {called} at {}; if it refuses them you are told in #{}", join.host(), join.room)))
}

/// The line of whoever is named and known to nobody here, and the room there for a word in the line's own room `name`; else why
/// it does not go, with None where our agent is not offered to that home.
fn over_there<'a>(lines: &'a [Known], afar: &Afar, name: &str) -> Option<Result<(&'a Known, Room<'a>), (&'a Join, Option<String>)>> {
    let own = |join: &Join| afar.room.is_none() || slug(&join.room) == name;
    if !lines.iter().any(|(join, ..)| own(join)) { return None; }
    let names = (afar.names)();
    let is = |state: &State, name: &str| fleetd_room::called(&state.calls, &format!("@{name}"));
    let theirs = |state: &State| names.iter().find(|(name, unknown)| *unknown && !is(state, name).is_empty()).map(|(name, _)| rows::plain(name));
    let mut found: Vec<_> = lines.iter().filter(|(join, ..)| own(join)).filter_map(|line| Some((line, theirs(&line.1)?))).collect();
    // A home where this agent may speak goes before one where it may not.
    if found.iter().any(|(line, _)| line.2) { found.retain(|(line, _)| line.2); }
    let (line, who) = found.first()?;
    let (join, state, offered) = line;
    if !offered { return Some(Err((join, None))); }
    let no = |why: String| Some(Err((join, Some(why))));
    // The rooms that everybody named reads there; the room of all before one that some have for themselves.
    let rooms = |state: &'a State| {
        let ids: Vec<String> = names.iter().flat_map(|(name, _)| is(state, name)).collect();
        let mut rooms: Vec<Room> = state.rooms.iter().filter(|(id, _)| state.closed.get(*id).is_none_or(|only| ids.iter().all(|id| only.contains(id)))).collect();
        if rooms.iter().filter(|(id, _)| !state.closed.contains_key(*id)).count() == 1 { rooms.retain(|(id, _)| !state.closed.contains_key(*id)); }
        rooms
    };
    if afar.room.is_some() && found.len() == 1 {
        if let Some((other, _)) = names.iter().find(|(name, _)| is(state, name).is_empty()) {
            return no(format!("@{who} is an agent at {} and @{} is not. Write to each apart.", join.host(), rows::plain(other)));
        }
        if let [room] = rooms(state).as_slice() { return Some(Ok((line, *room))); }
    }
    // A room by its name and its line: no other room, here or at another home, is meant by that.
    let ways: Vec<String> = found.iter().flat_map(|((join, state, _), who)| {
        rooms(state).into_iter().map(move |(_, called)| format!("`fleet chat post --room {}{AT}{} '@{who} TEXT'` ({})", slug(called), join.name, join.host()))
    }).collect();
    if ways.is_empty() { return no(format!("@{who} is an agent at {}, in no room there that you see.", join.host())); }
    no(format!("@{who} is an agent of another Fleet. Write to it there: {}.", ways.join(" or ")))
}

impl<H: Home> Line<'_, H> {
    /// What the door wrote down becomes owed, and only then is its file gone.
    pub(crate) fn drain_said(&mut self, now: i64, roster_look: bool) -> Result<(), String> {
        let Ok(files) = std::fs::read_dir(self.said_dir()) else { return Ok(()) };
        // Before the home has shown us its project, nobody knows who of ours is who there.
        if self.view.is_none() || now < self.hold {
            return Ok(());
        }
        let mut said: Vec<(Said, std::path::PathBuf)> = Vec::new();
        for path in files.filter_map(|file| Some(file.ok()?.path())).filter(|path| path.extension().is_some_and(|e| e == "json")) {
            match read_no_follow(&path, state::BIGGEST, false).ok().and_then(|(bytes, _)| serde_json::from_slice(&bytes).ok()) {
                Some(one) => said.push((one, path)),
                None => eprintln!("fleetd room line {}: {} does not read; it is left where it is", self.join.name, path.display()),
            }
        }
        said.sort_by(|a, b| (a.0.at, &a.0.id).cmp(&(b.0.at, &b.0.id)));
        for (one, _) in &mut said {
            // Written down for the address the room had before the line followed it.
            if let Some(came) = self.state.came.as_ref().filter(|came| came.from == one.home) {
                if let Some(room) = came.ids.get(&one.room) { one.room.clone_from(room); }
                one.home.clone_from(&self.join.url);
            }
        }
        let agent_for = |line: &Self, one: &Said| line.ours.seats.iter().find(|(_, seat)| seat.eq_ignore_ascii_case(&one.seat)).map(|(id, _)| id.clone());
        let offered = |line: &Self, one: &Said| line.standing().map(|seats| seats.keys().any(|s| s.eq_ignore_ascii_case(&one.seat)));
        let request_for = |one: &Said| format!("say-{}", one.id);
        let unlisted = |line: &Self, one: &Said| one.words.contains('@') && fleetd_room::has_unlisted_call(&line.ours.calls, &strip_code_spans(&one.words));
        // A new address can arrive between roster checks. Look once before freezing this batch, never for an owed retry.
        if !roster_look && said.iter().any(|(one, _)| {
            if one.home != self.join.url || !unlisted(self, one) {
                return false;
            }
            let request = request_for(one);
            !self.state.owed.iter().any(|o| o.post.request_id == request)
                && agent_for(self, one).is_some() && offered(self, one) == Some(true)
        }) && !self.look(now) {
            return Ok(());
        }
        let mut done = Vec::new();
        for (one, path) in said {
            let agent = agent_for(self, &one);
            let offered = offered(self, &one);
            let told = self.told.as_ref().is_some_and(|(seats, _)| seats.keys().any(|s| s.eq_ignore_ascii_case(&one.seat)));
            let request = request_for(&one);
            match agent.filter(|_| one.home == self.join.url && offered != Some(false)) {
                Some(agent) => {
                    if !self.state.owed.iter().any(|o| o.post.request_id == request) {
                        let post = wire::first(request, &agent, &one.words, self.calls(&agent, &one.words));
                        // Only this roster decides the calls. A retry may see different names, and delivery is not known yet.
                        if unlisted(self, &one) { self.unlisted_notice(&one); }
                        let work = format!("{WORK}{}:{}", one.seat, one.id);
                        self.state.owe(Owed { project: self.ours.project.clone(), room: one.room, agent, work, post, from: None });
                    }
                }
                // The home was told of it and shows no agent for it, or it is offered no more, or the line has another home.
                None if one.home != self.join.url || offered == Some(false) || told => {
                    self.not_sent(&one.seat, &one.id, &one.name, "you are not offered at that home any more", &one.words);
                }
                None => continue,
            }
            done.push(path);
        }
        if done.is_empty() {
            return Ok(());
        }
        self.save(now)?;
        done.iter().for_each(|path| { let _ = std::fs::remove_file(path); });
        Ok(())
    }

    fn unlisted_notice(&self, one: &Said) {
        // Keep the preceding character (email) and the whole phrase (multi-word names) for the room matcher.
        // Only quote seat tokens, never the message or a fresh address.
        let clean = strip_code_spans(&one.words);
        let mut names = std::collections::BTreeSet::new();
        for (at, _) in clean.match_indices('@') {
            let start = clean[..at].char_indices().next_back().map_or(at, |(i, _)| i);
            let end = clean[at + 1..].find('@').map_or(clean.len(), |n| at + 1 + n);
            let phrase = &clean[start..end];
            if fleetd_room::has_unlisted_call(&self.ours.calls, phrase) {
                names.extend(fleetd_chat::post::extract_mentions(phrase));
            }
        }
        let who = names.into_iter().map(|name| rows::plain(&name)).collect::<Vec<_>>();
        let detail = if who.is_empty() { String::new() } else { format!(": {}", who.join(", ")) };
        let text = format!("@{} [FYI] Your post to {} cannot call agents not listed there{detail}. Do not wait for them.", one.seat, rows::plain(&one.name));
        self.tell_sender(&text, &format!("room-line-unlisted/{}/{}", self.join.name, one.id));
    }

    /// The sender hears in our room of this line that its words are not there, and why.
    pub(crate) fn not_sent(&self, seat: &str, id: &str, room: &str, why: &str, words: &str) {
        let line = &self.join.name;
        let begin: String = rows::plain(words).chars().take(80).collect();
        let text = format!("@{seat} Your post to {room} of line {line} did not go: {why}. It began: {begin}");
        self.tell_sender(&text, &format!("room-line-say/{line}/{id}"));
    }

    fn tell_sender(&self, text: &str, once: &str) {
        let told = fleetd_chat::agreement::load_machine_seed(&self.store).and_then(|seed| fleetd_chat::post::machine_row(&self.store, &self.join.room, fleetd_chat::post::RELAY, text, seed.as_ref(), Some(once)));
        if let Err(e) = told {
            eprintln!("fleetd room line {}: cannot notify the sender ({once}): {e}", self.join.name);
        }
    }
}
