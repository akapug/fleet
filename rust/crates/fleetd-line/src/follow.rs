
use crate::line::Line;
use crate::state::{Disk, State};
use crate::wire::Home;
use crate::{Curl, Join, SELF};
use fleetd_chat::fleets::LOCAL_FLEET_ID;
use fleetd_infra::crypto;
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// What the old home signed, as far as it is read here.
#[derive(Deserialize)]
struct Word {
    #[serde(default)]
    move_id: String,
    phase: String,
    old_project: String,
    old_address: String,
    new_address: String,
    new_project: String,
    follower: String,
    #[serde(default)]
    ids: BTreeMap<String, String>,
    owner_is: Option<String>,
    /// The computer of each Fleet the old room had let in, by its id there. Absent from an older keeper.
    #[serde(default)]
    computers: BTreeMap<String, String>,
}

impl Word {
    fn callers(&self) -> BTreeMap<String, String> {
        let mut callers = self.ids.clone();
        callers.remove(fleetd_chat::fleets::OWNER);
        if let Some(id) = &self.owner_is { callers.insert(fleetd_chat::fleets::OWNER.into(), id.clone()); }
        callers
    }
}

fn key_mark(key: &str) -> Result<String, String> {
    Curl { url: String::new(), key: key.trim().into() }.key_mark().ok_or_else(|| "The line has no key.".into())
}

fn signer(said: &Value, keys: &[String]) -> Result<Option<String>, String> {
    let signed = fleetd_infra::json::encode_compact_sorted(&said["word"]).map_err(|e| e.to_string())?;
    let signed = [b"fleet-room-move/1\n".as_slice(), signed.as_bytes()].concat();
    let sig: Option<[u8; 64]> = said["sig"].as_str().and_then(crypto::hex_decode_lower).and_then(|s| s.try_into().ok());
    let Some(sig) = sig else { return Ok(None) };
    Ok(keys.iter().find(|key| crypto::hex_decode_lower(&key.to_lowercase()).and_then(|k| <[u8; 32]>::try_from(k).ok())
        .is_some_and(|key| crypto::ed25519_verify(&key, &signed, &sig))).cloned())
}

/// Restoring a caller list from the id map would turn historical authors into callers. Instead
/// undo the exact word we published, and never overwrite an intervening edit (including a leave).
pub enum JoinChange<'a> {
    Forward(&'a BTreeMap<String, String>),
    Restore { site: &'a str, original: Option<&'a str> },
}

impl JoinChange<'_> {
    pub fn edit(&self, join: &Join, words: &[String], new: &str) -> Result<Option<(Option<String>, Option<String>)>, String> {
        match self {
            Self::Forward(ids) => Ok(join.rejoined(words, new, ids).map(|(was, now)| (was, Some(now)))),
            Self::Restore { site, original } => {
                let named: Vec<_> = words.iter().filter(|s| Join::read(s).is_ok_and(|j| j.name == join.name)).map(String::as_str).collect();
                if named.as_slice() == original.as_slice() { return Ok(None); }
                if named.as_slice() != [*site] { return Err("The line changed after the move. Its new settings stand.".into()); }
                Ok(Some((Some((*site).to_owned()), original.map(str::to_owned))))
            }
        }
    }
}

/// No bearer in the journal or state. The old address is from our own join, never from a site response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct WayBack {
    id: String,
    keeper: String,
    follower: String,
    project: String,
    address: String,
    from: String,
    original: Option<String>,
    site: String,
    old_mark: Option<String>,
    site_mark: String,
}

impl WayBack {
    fn restore(&self) -> JoinChange<'_> { JoinChange::Restore { site: &self.site, original: self.original.as_deref() } }
}

/// LINE.moving.json: the switch that is on its way.
#[derive(Serialize, Deserialize)]
pub(crate) struct Moving {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route: Option<WayBack>,
    /// The address the line had.
    pub(crate) old: String,
    said: Value,
    /// The exact owner-only replacement for an implicit SELF line, computed at signed move verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inbound_line: Option<String>,
    /// The key for the new home is in the vault.
    kept: bool,
    /// Until when the new home let us in, in milliseconds; 0: it did not say.
    until: u64,
}

impl Moving {
    pub(crate) fn leaves(&self, join: &Join) -> bool {
        self.old == join.url && self.target().is_some_and(|url| url != join.url)
    }

    fn target(&self) -> Option<String> {
        let word = self.word()?;
        if word.phase == "returned" { Some(self.route.as_ref()?.from.clone()) }
        else { Some(word.new_address.trim_end_matches('/').to_owned()) }
    }

    fn word(&self) -> Option<Word> {
        serde_json::from_value(self.said["word"].clone()).ok()
    }

    /// Whether the state of `home` is that of a line at `url` which this switch had written already.
    pub(crate) fn explains(&self, url: &str, home: &str) -> bool {
        self.old == url && self.target().as_deref() == Some(home)
    }
}

impl Disk {
    fn moving_path(&self) -> std::path::PathBuf {
        self.said_dir().with_extension("moving.json")
    }

    pub(crate) fn moving(&self) -> Option<Moving> {
        read_moving(&self.moving_path())
    }

    fn keep_moving(&self, moving: &Moving) -> Result<(), String> {
        let bytes = serde_json::to_vec(moving).map_err(|e| e.to_string())?;
        replace_atomic(&self.moving_path(), &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the move was not written down: {e}"))
    }

    fn moved_all(&self) -> Result<(), String> {
        std::fs::remove_file(self.moving_path()).map_err(|e| format!("the move stays written down: {e}"))
    }
}

fn read_moving(path: &std::path::Path) -> Option<Moving> {
    let (bytes, _) = read_no_follow(path, crate::state::BIGGEST, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn publishing(global: &std::path::Path, join: &Join, home: &str) -> bool {
    let path = global.join(".state/room-line").join(format!("{}.moving.json", join.name));
    read_moving(&path).is_some_and(|moving| moving.explains(&join.url, home))
}

/// Where the line stood before it followed, and what the old home's ids are at the new one: for words written down for the old.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Before {
    #[serde(skip_serializing_if = "Option::is_none")]
    route: Option<WayBack>,
    /// From the signed move, never a later roster (which can change `opens`). Absent on older lines.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) new_project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) inbound_line: Option<String>,
    pub from: String,
    pub ids: BTreeMap<String, String>,
    pub was_self: bool,
    /// Old agents absent from the receipt. Keep their local seats until registration identifies them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    waiting: BTreeMap<String, String>,
    /// Computers the old home vouched for in its signed word: the pin in this project of one about which nobody here says
    /// anything ([`fleetd_infra::roommark::Known::held`]). A pin of our own counts alone, and a key forgotten here stays out.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) computers: BTreeMap<String, String>,
}

impl Before {
    fn was_self(&self) -> bool { self.was_self || self.from == SELF }
}

/// The destination's durable state stands. The front must also have its settings word before it stops SELF.
pub fn replaces_self(global: &std::path::Path, join: &Join) -> bool {
    join.url != SELF && crate::state::written(global, &join.name).is_some_and(|state| {
        state.home == join.url && state.came.is_some_and(|came| came.was_self())
    })
}

/// The ids of the old home as the new one has them.
struct Ids<'a>(&'a BTreeMap<String, String>);

impl Ids<'_> {
    fn one(&self, id: &mut String) {
        if let Some(new) = self.0.get(id.as_str()) { id.clone_from(new); }
    }

    fn some(&self, id: &mut Option<String>) {
        if let Some(id) = id { self.one(id); }
    }

    /// `w-MESSAGE-AGENT`. Prefer the complete agent name over a shorter suffix. Only
    /// the receipt can also rename a message or a work id in some other form.
    fn work(&self, work: &mut String, agents_only: bool) {
        if let Some(rest) = work.strip_prefix("w-") {
            for (at, _) in rest.match_indices('-') {
                let Some(agent) = self.0.get(&rest[at + 1..]) else { continue };
                let mut message = rest[..at].to_owned();
                if !agents_only { self.one(&mut message); }
                *work = fleetd_room::work_id(&message, agent);
                return;
            }
        }
        if !agents_only { self.one(work); }
    }
}

impl State {
    pub(crate) fn can_return(&self) -> bool { self.came.as_ref().is_some_and(|c| c.route.is_some()) }

    pub(crate) fn waiting_agents(&self) -> bool {
        self.came.as_ref().is_some_and(|came| !came.waiting.is_empty())
    }

    pub(crate) fn waiting_for(&self, agent: &str) -> bool {
        self.came.as_ref().is_some_and(|came| came.waiting.contains_key(agent))
    }

    pub(crate) fn pending_speakers(&self) -> impl Iterator<Item = &str> {
        self.items.iter().map(|i| i.agent.as_str()).chain(self.owed.iter().map(|o| o.agent.as_str()))
    }

    /// Only local speakers can acquire an id by registration. In older files their old id is
    /// the seat itself, unless the question records a different seat.
    fn waiting(&self, word: &Word) -> BTreeMap<String, String> {
        let mut seats = self.seats.clone();
        let items = self.items.iter().chain(self.answered.iter().map(|a| &a.item));
        for item in items.clone().filter(|i| i.project == word.old_project && !i.seat.is_empty()) {
            seats.insert(item.agent.clone(), item.seat.clone());
        }
        let mut waiting = BTreeMap::new();
        let speakers = items.filter(|i| i.project == word.old_project).map(|i| &i.agent)
            .chain(self.owed.iter().filter(|o| o.project == word.old_project).map(|o| &o.agent));
        for id in speakers.filter(|id| !id.is_empty() && !word.ids.contains_key(*id)) {
            waiting.insert(id.clone(), seats.get(id).unwrap_or(id).clone());
        }
        for (id, seat) in seats {
            let suffix = format!("-{id}");
            if !word.ids.contains_key(&id) && self.done.iter().chain(&self.asked).any(|w| w.starts_with("w-") && w.ends_with(&suffix)) {
                waiting.insert(id, seat);
            }
        }
        waiting
    }

    /// Everything that names something of the old home gets the new home's name for it. A post that is owed keeps its
    /// `request_id`, for the home finds a repeat by it, and loses its mark, for [`Line::save`] to sign it anew.
    fn follow(&mut self, old_project: &str, new_project: &str, ids: &BTreeMap<String, String>) {
        self.remap_queue(old_project, new_project, ids, false);
        let ids = Ids(ids);
        self.left_out.iter_mut().for_each(|id| ids.one(id));
        self.stood.iter_mut().chain(self.gone.iter_mut()).for_each(|row| ids.one(&mut row.event));
        self.rooms = std::mem::take(&mut self.rooms).into_iter().map(|(mut id, name)| { ids.one(&mut id); (id, name) }).collect();
        if let Some((id, _)) = &mut self.opens { new_project.clone_into(id); }
        self.cards.follow(&|id| ids.one(id), &|work| ids.work(work, false));
        ids.some(&mut self.note.id);
        ids.some(&mut self.morning.id);
        // Known again with the first look at the new home.
        (self.calls, self.closed, self.seats) = Default::default();
        (self.after, self.shut, self.took_list) = (None, false, false);
        self.stay = Default::default();
    }

    fn remap_queue(&mut self, old_project: &str, new_project: &str, ids: &BTreeMap<String, String>, agents_only: bool) {
        let ids = Ids(ids);
        let project = |p: &mut String| if p == old_project { *p = new_project.to_owned() };
        let item = |item: &mut crate::state::Item| {
            if agents_only && (item.project != old_project || ids.0.get(&item.agent).is_none_or(|id| id == &item.agent)) { return; }
            // Its row was written under the old names, and is found under them.
            if item.keyed.is_empty() { item.keyed = format!("{}/{}", item.project, item.work); }
            project(&mut item.project);
            ids.work(&mut item.work, agents_only);
            ids.one(&mut item.agent);
            if agents_only { return; }
            for id in [&mut item.event, &mut item.room, &mut item.by, &mut item.answers, &mut item.root] { ids.one(id); }
        };
        self.items.iter_mut().for_each(&item);
        self.answered.iter_mut().for_each(|a| item(&mut a.item));
        for owed in &mut self.owed {
            if agents_only && (owed.project != old_project || ids.0.get(&owed.agent).is_none_or(|id| id == &owed.agent)) { continue; }
            project(&mut owed.project);
            if !agents_only { ids.one(&mut owed.room); }
            ids.one(&mut owed.agent);
            ids.work(&mut owed.work, agents_only);
            let said = &mut owed.post.said;
            if let Some(work) = &mut said.work_id { ids.work(work, agents_only); }
            ids.some(&mut said.agent_id);
            owed.post.mark = None;
            if agents_only { continue; }
            for id in [&mut said.reply_to, &mut said.card_id, &mut said.target] { ids.some(id); }
            said.mentions.iter_mut().flatten().for_each(|id| ids.one(id));
            if let Some(from) = &mut owed.from { ids.one(&mut from.event); }
        }
        self.done.iter_mut().chain(self.asked.iter_mut()).for_each(|work| ids.work(work, agents_only));
    }

    /// What our agents asked of another Fleet's before the move: its answer names the agent as the new home does, and the
    /// receipt knows none that registered there after it. Only an agent whose computer that home says came along
    /// (`old_fleet`), and by its own full name: every other name stands for itself, so that no shorter one takes its work.
    /// -> whether something was renamed.
    pub(crate) fn follow_asked(&mut self, project: &fleetd_room::wire::ProjectView, me: &str) -> bool {
        let Some(came) = self.came.as_ref().filter(|c| c.new_project == project.id && !self.asked.is_empty()) else { return false };
        let names = project.agents.iter().flat_map(|a| [&a.id, &a.name]).chain(came.waiting.keys());
        let mut ids: BTreeMap<String, String> = names.map(|name| (name.clone(), name.clone())).collect();
        for agent in project.agents.iter().filter(|a| a.id != a.name) {
            let theirs = agent.runs_on.as_deref().is_some_and(|on| on != me && project.machines.iter().any(|m| m.fleet == on && m.old_fleet.is_some()));
            let alone = !came.waiting.contains_key(&agent.name) && project.agents.iter().filter(|a| a.name == agent.name || a.id == agent.name).count() == 1;
            if theirs && alone { ids.insert(agent.name.clone(), agent.id.clone()); }
        }
        let (ids, before) = (Ids(&ids), self.asked.clone());
        self.asked.iter_mut().for_each(|work| ids.work(work, true));
        self.asked != before
    }
}

impl<H: Home> Line<'_, H> {
    /// Publish the whole translation and fresh marks together before reading or sending anything.
    pub(crate) fn registered(&mut self, project: &fleetd_room::wire::ProjectView, me: &str, now: i64) -> bool {
        let Some(came) = self.state.came.as_ref().filter(|c| !c.waiting.is_empty()) else { return true };
        let mut ids = BTreeMap::new();
        let Some((standing, _)) = &self.told else { return false };
        for (old, seat) in &came.waiting {
            // Retired seats can still have finished work in answered/done/asked. Keep the
            // binding for replay if they return, but never waive a live item or post.
            if !standing.contains_key(seat) && !self.state.pending_speakers().any(|id| id == old) { continue; }
            // A follower can speak as its own agents even when it can only call other Fleets.
            let mut matches = project.agents.iter().filter(|a| a.runs_on.as_deref() == Some(me)
                && (a.id == *seat || a.name.eq_ignore_ascii_case(seat)));
            let Some(id) = matches.next().map(|a| &a.id) else { return false };
            if matches.next().is_some() || id.is_empty() || self.ours.seats.get(id) != Some(seat)
                || self.state.left_out.contains(seat) { return false; }
            ids.insert(old.clone(), id.clone());
        }
        if ids.is_empty() { return true; }
        let mut waiting = came.waiting.clone();
        waiting.retain(|old, _| !ids.contains_key(old));
        if ids.values().any(|id| waiting.contains_key(id)) { return false; }
        // Already translated agents can share a suffix with one that registered late.
        // Keep their full work suffixes so that a shorter name cannot claim their work.
        for id in came.ids.values() {
            if ids.contains_key(id) { return false; }
        }
        for id in came.ids.values().chain(waiting.keys()).filter(|id| id.contains('-')) {
            ids.insert(id.clone(), id.clone());
        }
        let before = self.state.clone();
        self.state.remap_queue(&project.id, &project.id, &ids, true);
        if let Some(came) = &mut self.state.came {
            if came.route.is_some() {
                for old in came.waiting.keys().filter(|old| !waiting.contains_key(*old)) {
                    came.ids.insert(old.clone(), ids[old].clone());
                }
            }
            came.waiting = waiting;
        }
        if let Err(why) = self.save(now) {
            self.state = before;
            eprintln!("fleetd room line {}: {why}", self.join.name);
            return false;
        }
        true
    }

    pub fn returning(mut self, read: crate::Key, own: crate::Own) -> Self {
        self.back = Some((read, own));
        self
    }

    fn publication(&self) -> Result<LockGuard, String> {
        LockGuard::try_exclusive(&self.store.settings_root().join("room-join.lock"))
            .map_err(|e| format!("the line cannot publish its move: {e}"))
    }

    fn join_words(&self) -> Result<Vec<String>, String> {
        Ok(self.store.settings().try_snapshot().map_err(|e| e.to_string())?.words("chat.join_rooms"))
    }

    fn old_home(&self, route: &WayBack) -> Result<Curl, String> {
        let (read, own) = self.back.as_ref().ok_or("The line cannot read the old home.")?;
        let (url, key) = if route.from == SELF {
            own(&self.join.project).ok_or("The local keeper is not ready.")?
        } else {
            let key = read(&format!("room-back-{}", self.join.name))?;
            if Some(key_mark(&key)?) != route.old_mark { return Err("The old line key changed.".into()); }
            (route.from.clone(), key)
        };
        Ok(Curl { url, key: key.trim().to_owned() })
    }

    fn return_proof(&self, route: &WayBack, project: &str) -> Result<Option<Value>, String> {
        let Some(seed) = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| e.to_string())? else { return Ok(None) };
        let machine = crypto::ed25519_public_key(&seed);
        let trusted = if route.from == SELF { route.keeper == crypto::hex_encode(&machine) } else {
            self.known().iter().any(|k| k.fleet == LOCAL_FLEET_ID && k.key.eq_ignore_ascii_case(&route.keeper))
        };
        if !trusted { return Ok(None); }
        let old = self.old_home(route)?;
        let (200, Some(said)) = self.home.returned(&old, &machine, &route.id) else { return Ok(None) };
        let w = &said["word"];
        if said["v"] != 1 || w["phase"] != "returned" || w["move_id"] != route.id || w["follower"] != route.follower
            || w["old_project"] != route.project || w["old_address"] != route.address || w["new_project"] != project
            || w["new_address"].as_str().map(|url| url.trim_end_matches('/')) != Some(Join::read(&route.site)?.url.as_str())
            || signer(&said, std::slice::from_ref(&route.keeper))?.is_none() { return Ok(None); }
        Ok(Some(said))
    }

    fn ask_back(&mut self, route: WayBack, now: i64) -> Result<(), String> {
        let Some(came) = &self.state.came else { return Ok(()) };
        if self.join.url != Join::read(&route.site)?.url || came.from != route.from { return Ok(()); }
        // Checking the old home is optional. Once a signed return starts, journal or vault
        // failures must still stop the line rather than send under a half-published join.
        let said = match self.return_proof(&route, &came.new_project) {
            Ok(Some(said)) => said,
            Ok(None) => return Ok(()),
            Err(_) => {
                let text = format!("Line {} cannot check whether the room went back. It will keep using the current site and check again later.", self.join.name);
                if self.tell_once(&format!("room-line-back/{}/{}", self.join.name, route.id), &text).is_err() {
                    eprintln!("{text}");
                }
                return Ok(());
            }
        };
        let moving = Moving { old: self.join.url.clone(), said, route: Some(route), kept: false, until: 0, inbound_line: None };
        self.restore(moving, now)
    }

    /// Reverse the live queue, not a backup of it: work answered during the move keeps its request id.
    fn restore(&mut self, mut moving: Moving, now: i64) -> Result<(), String> {
        let route = moving.route.as_ref().ok_or("No way back for this move.")?;
        let site = Join::read(&route.site)?;
        let change = route.restore();
        let rejoin = self.rejoin.clone().ok_or("No settings writer for the return.")?;
        if self.state.home != route.from {
            let _hold = self.publication()?;
            if change.edit(&site, &self.join_words()?, &route.from)?.is_none() { return Err("The line is no longer at the site.".into()); }
            let mut state = self.state.clone();
            let came = state.came.take().filter(|c| c.route.as_ref() == Some(route)).ok_or("The move changed.")?;
            let ids: BTreeMap<_, _> = came.ids.iter().map(|(a,b)| (b.clone(), a.clone())).collect();
            if ids.len() != came.ids.len() { return Err("The receipt maps two old names to one.".into()); }
            let (read, _) = self.back.as_ref().ok_or("No vault for the return.")?;
            let name = format!("room-line-{}", self.join.name);
            let current = key_mark(&read(&name)?)?;
            if current != route.site_mark && Some(&current) != route.old_mark.as_ref() { return Err("The line key changed after the move.".into()); }
            self.disk.keep_moving(&moving)?;
            if route.from != SELF && current == route.site_mark {
                self.keep.as_ref().ok_or("No vault writer for the return.")?(&name, &self.old_home(route)?.key)?;
            }
            moving.kept = true;
            self.disk.keep_moving(&moving)?;
            for item in &mut state.items { item.inbound = None; item.keeper_reply = None; }
            state.follow(&came.new_project, &route.project, &ids);
            state.made_by = None;
            state.home.clone_from(&route.from);
            state.me.clone_from(&route.follower);
            state.came = Some(Before { from: site.url.clone(), ids, ..Before::default() });
            let previous = std::mem::replace(&mut self.state, state);
            if let Err(why) = self.save(now) { self.state = previous; return Err(why); }
        }
        self.gone = self.join.url != route.from;
        rejoin(&site, &route.from, change)?;
        self.disk.moved_all()
    }

    /// An ordinary line looks hourly. A failed open or a moved post gets a look promptly, then at most every 30 s.
    pub(crate) fn ask_moved(&mut self, now: i64, recovering: bool) -> Result<(), String> {
        if self.keep.is_none() || self.rejoin.is_none() || self.gone {
            return Ok(());
        }
        if self.move_asked.is_some_and(|(at, was_recovering)| {
            (now == at) || now.saturating_sub(at) < if !recovering { 3600 } else if was_recovering { 30 } else { 0 }
        }) {
            return Ok(());
        }
        // Only a previously opened project can follow. The roster look also fills in `me`
        // for older lines, even when the home has stopped listing the project.
        if !self.state.can_return() && self.state.opens.as_ref().is_none_or(|(id, _)| id.is_empty()) { return Ok(()); }
        self.move_asked = Some((now, recovering));
        // A follower must also be able to sign its rejoin request. Without a machine
        // identity it cannot follow or post a signed recovery notice.
        let Some(seed) = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| e.to_string())? else { return Ok(()) };
        if let Some(route) = self.state.came.as_ref().and_then(|c| c.route.clone()) {
            return self.ask_back(route, now);
        }
        let keys: Vec<String> = if self.join.url == SELF {
            vec![crypto::hex_encode(&crypto::ed25519_public_key(&seed))]
        } else {
            self.known().into_iter().filter(|k| k.fleet == LOCAL_FLEET_ID).map(|k| k.key).collect()
        };
        if keys.is_empty() {
            if recovering {
                let text = format!("Line {} cannot check for a move without its home's trusted identity. `fleet room knows {}` shows the key to compare with its owner and say yes to.", self.join.name, self.join.project);
                self.tell_once(&format!("room-line-move-nokey/{}", self.join.name), &text)?;
            }
            return Ok(());
        }
        if self.state.me.is_empty() {
            if recovering {
                self.tell_once(&format!("room-line-move-noidentity/{}", self.join.name), &format!("Line {} cannot check for a move because this Fleet cannot prove who it is there: join it anew.", self.join.name))?;
            }
            return Ok(());
        }
        let (200, Some(said)) = self.home.moved(&crypto::ed25519_public_key(&seed)) else { return Ok(()) };
        let Some((word, keeper)) = self.believed(&said, &keys)? else { return Ok(()) };
        // Later again where the new home has no key for us yet.
        let Some((key, until)) = self.new_key(&word)? else { return Ok(()) };
        let inbound_line = self.implicit_replacement(&word);
        let mut moving = Moving { old: self.join.url.clone(), said, kept: false, until, inbound_line, route: None };
        {
            let _hold = self.publication()?;
            if let Some((read, _)) = &self.back {
                let words = self.join_words()?;
                let (original, site) = self.join.rejoined(&words, word.new_address.trim_end_matches('/'), &word.callers())
                    .ok_or("The line changed while following the room.")?;
                if !crypto::is_lower_hex(&word.move_id, 32) { return Err("The move has no return id.".into()); }
                let old_mark = if self.join.url == SELF { None } else {
                    let old = read(&format!("room-line-{}", self.join.name))?;
                    let mark = key_mark(&old)?;
                    if self.home.key_mark().is_some_and(|m| m != mark) { return Err("The line key changed during the move.".into()); }
                    self.keep.as_ref().unwrap()(&format!("room-back-{}", self.join.name), &old)?;
                    Some(mark)
                };
                moving.route = Some(WayBack { id: word.move_id, keeper, follower: word.follower, project: word.old_project,
                    address: word.old_address, from: self.join.url.clone(), original, site, old_mark, site_mark: key_mark(&key)? });
            }
            self.disk.keep_moving(&moving)?;
        }
        self.switch(moving, Some(key), now)
    }

    /// Only an automatic SELF line had implicit Everyone. An explicit line, even one that
    /// looks identical, must not acquire a second way in. Use the signed approver, not ids[owner].
    fn implicit_replacement(&self, word: &Word) -> Option<String> {
        if self.state.home != SELF || self.join.callers != crate::Callers::Everyone
            || self.join != &Join::read(&Join::own(&self.join.project)).ok()? { return None; }
        let owner = word.owner_is.as_ref()?;
        let ids = BTreeMap::from([(fleetd_chat::fleets::OWNER.to_owned(), owner.clone())]);
        let words = self.store.settings().try_snapshot().ok()?.words("chat.join_rooms");
        if words.iter().any(|word| Join::read(word).is_ok_and(|j| j.url == SELF && j.project == self.join.project)) { return None; }
        let (None, line) = self.join.rejoined(&words, word.new_address.trim_end_matches('/'), &ids)? else { return None };
        matches!(Join::read(&line).ok()?.callers, crate::Callers::Named(list)
            if matches!(list.as_slice(), [(fleetd_room::ActorSort::Person, id)] if id == owner)).then_some(line)
    }

    /// A switch that was killed on its way goes on. -> whether the line has left this home.
    pub(crate) fn resume(&mut self, now: i64) -> Result<bool, String> {
        let Some(moving) = self.disk.moving() else { return Ok(self.gone) };
        let new = moving.target();
        // A person gave the line another address in between: his word stands.
        if self.join.url != moving.old && Some(&self.join.url) != new.as_ref() {
            self.disk.moved_all()?;
            return Ok(false);
        }
        self.switch(moving, None, now)?;
        Ok(self.gone)
    }

    /// Bind the word to the trusted home and the project and follower we already know.
    fn believed(&mut self, said: &Value, keys: &[String]) -> Result<Option<(Word, String)>, String> {
        let Ok(word) = serde_json::from_value::<Word>(said["word"].clone()) else { return Ok(None) };
        let old = self.join.url.as_str();
        // One address and nothing behind it that the word of the line would take for a part of its own.
        let near = !word.new_address.contains(|c: char| c.is_whitespace() || c.is_control()) && Join::read(&format!("{}={}", self.join.project, word.new_address)).is_ok_and(|to| to.url != SELF && to.url != old);
        // SELF is bound to our machine key and old project, not the console's changeable listen address.
        let ours = old == SELF || word.old_address.trim_end_matches('/') == old;
        if said["v"] != 1 || word.phase != "moved" || word.follower.is_empty()
            || word.old_project.is_empty() || word.new_project.is_empty() || !near
        {
            return Ok(None);
        }
        let Some(keeper) = signer(said, keys)? else { return Ok(None) };
        if word.follower != self.state.me || self.state.opens.as_ref().is_none_or(|(id, _)| *id != word.old_project) {
            return Ok(None);
        }
        if !ours {
            self.tell_once(&format!("room-line-move-address/{}", self.join.name), &format!("The room of line {} has moved, but its signed old address differs from the address you joined. Nothing was moved. Check with its owner and join it anew.", self.join.name))?;
            return Ok(None);
        }
        Ok(Some((word, keeper)))
    }

    /// A key of our own at the new home, and until when; none while it gives none.
    fn new_key(&self, word: &Word) -> Result<Option<(String, u64)>, String> {
        let Some(seed) = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| e.to_string())? else { return Ok(None) };
        let (200, Some(got)) = self.home.follow_key(word.new_address.trim_end_matches('/'), &word.new_project, &seed) else { return Ok(None) };
        if got["project"].as_str() != Some(word.new_project.as_str()) { return Ok(None); }
        let key = got["key"].as_str().filter(|key| key.len() >= 8 && key.bytes().all(|b| b.is_ascii_graphic()));
        Ok(key.map(|key| (key.to_owned(), got["until"].as_u64().unwrap_or(0))))
    }

    /// The steps after the word is written down: the vault, the state in one write, the word of the setting, and the end.
    fn switch(&mut self, mut moving: Moving, mut key: Option<String>, now: i64) -> Result<(), String> {
        let (Some(word), Some(keep), Some(rejoin)) = (moving.word(), self.keep.clone(), self.rejoin.clone()) else { return Ok(()) };
        if word.phase == "returned" { return self.restore(moving, now); }
        let new = word.new_address.trim_end_matches('/').to_owned();
        if self.join.url == new && !moving.kept {
            return Err("the replacement line stands before its key was kept".into());
        }
        if self.state.home != new {
            if !moving.kept && key.is_none() {
                // A kill may have come after vault replacement but before its journal write.
                if let (Some(route), Some((read, _))) = (&moving.route, &self.back) {
                    if self.join.url != SELF && key_mark(&read(&format!("room-line-{}", self.join.name))?)? == route.site_mark {
                        moving.kept = true;
                        self.disk.keep_moving(&moving)?;
                    }
                }
                if !moving.kept {
                    let Some((again, until)) = self.new_key(&word)? else {
                        if let Some(route) = &moving.route {
                            if self.return_proof(route, &word.new_project)?.is_some() { return self.disk.moved_all(); }
                        }
                        return Err("the new home gives no key yet".into());
                    };
                    if let Some(route) = &mut moving.route { route.site_mark = key_mark(&again)?; self.disk.keep_moving(&moving)?; }
                    (key, moving.until) = (Some(again), until);
                }
            }
            // Share the join/leave hold with side senders. The journal fences them even after a kill
            // between vault replacement and state publication. Rejoin takes this hold itself later.
            let _publication = self.publication()?;
            if !moving.kept {
                keep(&format!("room-line-{}", self.join.name), key.as_deref().unwrap_or_default())?;
                moving.kept = true;
                self.disk.keep_moving(&moving)?;
            }
            let mut state = self.state.clone();
            // SELF let the old room decide. Its automatic owner-only replacement must not
            // cancel an answer already requested here. Bind it to that row, not to an actor
            // id (historical authors need not be callers at the destination).
            for item in &mut state.items {
                item.inbound = None;
                item.keeper_reply = None;
                if state.home == SELF && self.join.callers == crate::Callers::Everyone && item.ours
                    && item.project == word.old_project && word.ids.contains_key(&item.room)
                    && item.let_in.is_none() && !item.typed_there {
                    item.keeper_reply = item.row.clone().zip(word.owner_is.clone());
                }
            }
            let waiting = state.waiting(&word);
            let mut ids = word.ids.clone();
            // Split work ids even when only their message is in the receipt.
            ids.extend(waiting.keys().map(|id| (id.clone(), id.clone())));
            state.follow(&word.old_project, &word.new_project, &ids);
            let was_self = state.home == SELF || state.came.as_ref().is_some_and(Before::was_self);
            // Recheck under the publication hold. An older journal or a later move cannot inherit this.
            let inbound_line = moving.inbound_line.clone().filter(|line| self.implicit_replacement(&word).as_ref() == Some(line));
            let mut computers = word.computers.clone();
            computers.retain(|_, key| fleetd_room::wire::machine_key(key).as_ref() == Some(key));
            state.came = Some(Before { route: moving.route.clone(), computers, inbound_line, new_project: word.new_project.clone(), from: state.home.clone(), ids: word.ids.clone(), was_self, waiting });
            state.home = new.clone();
            state.me.clear();
            let before = std::mem::replace(&mut self.state, state);
            if let Err(why) = self.save(now) {
                self.state = before;
                return Err(why);
            }
        }
        // Only the old worker is finished. If the setting already changed when it died, the new worker cleans up and serves.
        self.gone = self.join.url != new;
        let old = Join { url: moving.old, ..self.join.clone() };
        // Only the caller list uses the person who pressed Allow. Historical authors (including
        // the old owner) and queued posts retain the ordinary ids translation above.
        let callers = word.callers();
        rejoin(&old, &new, JoinChange::Forward(&callers))?;
        let mut text = if old.url == SELF {
            let room = self.state.opens.as_ref().map_or(old.project.as_str(), |(_, name)| name);
            format!("Your room {room} is on {new} now.")
        } else {
            let mut text = format!("Line {} followed its room to {new}.", old.name);
            if moving.until != 0 {
                let until = fleetd_infra::time::epoch_ts((moving.until / 1000) as i64);
                text.push_str(&format!(" You are in there until {until}, sign in to stay."));
            }
            text
        };
        let allowed = if self.gone { old.follow_callers(&callers) } else { self.join.callers.clone() };
        if allowed == crate::Callers::Named(Vec::new()) {
            text.push_str(&format!(" Nobody can call its agents until the owner adds their new caller id to `callers=` on line {}.", old.name));
        }
        self.tell_once(&format!("room-line-moved/{}/{new}", old.name), &text)?;
        self.disk.moved_all()
    }

    /// One row of this Fleet in the line's room, said once under `once`.
    fn tell_once(&self, once: &str, text: &str) -> Result<(), String> {
        let seed = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| e.to_string())?;
        fleetd_chat::post::machine_row(&self.store, &self.join.room, fleetd_chat::post::RELAY, text, seed.as_ref(), Some(once)).map(|_| ()).map_err(|e| e.to_string())
    }
}
