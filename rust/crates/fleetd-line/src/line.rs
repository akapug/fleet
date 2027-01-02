//! One line at work: what it does at each turn, and the connection it keeps open meanwhile.

use crate::rows::{self, Handed, Names, Seen};
use crate::state::{shown, Answered, Disk, Holds, Item, Ours, Owed, State, Stay, Stood, Voice, AT_ONCE, LATE_S};
use crate::wire::{self, Came, Curl, Home, Reader};
use crate::cards::Desk;
use crate::say;
use crate::far::Far;
use crate::notes::{self, Headline, MorningSource};
use crate::{Keep, Rejoin, Agents, Callers, Console, Ground, Join, OwnHome, Refused, Ring, Watch, SELF};
use fleetd_chat::address::strip_code_spans;
use fleetd_chat::settings::Settings;
use fleetd_chat::store::ChatStore;
use fleetd_infra::outside::{site_allows, SitePart, MEMBERS_MAY_ASK, OWNER_WRITES_THERE};
use fleetd_infra::roommark::{self, Held, Known, FORGOTTEN};
use fleetd_infra::time::now_epoch;
use fleetd_seats::working::{Signs, Why};
use fleetd_room::wire::{AgentView, ProjectView, Shown};
use fleetd_room::{call_word, ActorSort, Kind, WorkItem, LOCAL_FLEET_ID};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "waiting.rs"]
mod waiting;

/// What the home says of a message that stands there still.
#[derive(Clone, Copy, PartialEq)]
struct Stands {
    /// He asks as ours do.
    member: bool,
    /// The owner of this Fleet typed it, signed in there.
    his: bool,
}

/// So long after its work was over what an agent writes to a question still goes out.
const FURTHER_S: i64 = 24 * 3600;
/// So long an agent that ended what came back to it may still write its words.
const WORDS_FOLLOW_S: i64 = 30;
/// So many tries to write one row into our chat, later and later: about ten minutes.
const HAND_TRIES: u32 = 12;
/// After so many tries, less than a minute, our own room hears that a question waits for the word of its home.
const LOOK_TRIES: u32 = 4;
/// So many open rows stand before one agent at a time, however many rooms they come from: a full room does not bury the
/// others. Among the ready ones the rooms take turns, and one room alone gets them all.
const AT_ONCE_ALL: usize = 6;
/// A home sends a sign of life every 15 s; after this long without one the connection is dead.
const SILENCE: Duration = Duration::from_secs(45);
/// How often a place that only moved over other people's rows is written down.
const PLACE_EVERY_S: i64 = 10;
/// How often an agent whose answer is out is rung for again; the ring itself says no more than once to one run of its program.
const RING_EVERY_S: i64 = 20;
/// A program that is being started again is away for some seconds, and that is no news to anybody.
const NOT_RUNNING_S: i64 = 60;

/// Seconds a question may stand with its agent showing no work before whoever asked hears that it is not answered.
const ANSWER_SILENT_S: i64 = 300;
/// How often our roster is read: who joins or leaves the project is there, or gone, within a minute.
const ROSTER_EVERY_S: i64 = 30;
/// How often what stands at the home as ours is held against what we said, and so how often a list of ours is said again.
const SAY_AGAIN_S: i64 = 600;
const LOOK: Duration = Duration::from_millis(300);

/// The wait after `tries` failures: twice as long each time up to a minute, half of it by chance, so that many Fleets cut
/// off at one moment do not all come back at one moment.
pub(crate) fn back_off(tries: u32) -> Duration {
    let span = 2000u64.saturating_mul(1 << tries.min(10)).min(60_000);
    let chance = fleetd_infra::crypto::random_bytes::<8>().map_or(0, u64::from_le_bytes);
    Duration::from_millis(span / 2 + chance % (span / 2))
}

fn now() -> i64 {
    now_epoch() as i64
}

/// How a connection ended.
enum End {
    /// The line has followed its room: the line of the new word takes over.
    Moved,
    /// We were told to stop.
    Stopped,
    /// The home took the right to listen away.
    NoRight,
    /// The home does not know our key.
    NoKey,
    /// All of the room was read again: go on from there at once.
    Read,
    /// Cut, or never open; and whether anything was heard.
    Cut(bool),
}

pub struct Line<'a, H: Home> {
    pub(crate) join: &'a Join,
    pub(crate) home: H,
    pub(crate) store: ChatStore,
    pub(crate) disk: Disk,
    pub(crate) state: State,
    /// Our project over there with its rooms and agents, as the home showed it last, and who of them is ours.
    pub(crate) view: Option<ProjectView>,
    pub(crate) ours: Ours,
    /// Our agents and our computer's key as the home was told of them, and when our roster was read last.
    pub(crate) told: Option<(Agents, Option<String>)>,
    looked: i64,
    pub(crate) keep: Option<Keep>,
    pub(crate) rejoin: Option<Rejoin>,
    pub(crate) back: Option<(crate::Key, crate::Own)>,
    /// The state is the new home's now.
    pub(crate) gone: bool,
    /// When the move endpoint was last read, and whether that was for a failed open or a moved reply.
    pub(crate) move_asked: Option<(i64, bool)>,
    move_wanted: bool,
    check_at: i64,
    seen: BTreeMap<String, Seen>,
    /// Posts that got no answer in a row, and no post before this second.
    pub(crate) unsent: u32,
    pub(crate) hold: i64,
    /// A room whose posts the home will not take now, until this second, and how many times that has cost. Kept in memory:
    /// a restart tries once more, which harms nothing.
    waiting: BTreeMap<String, (i64, u32)>,
    /// When the state was written last, and whether it has moved since.
    written: i64,
    pub(crate) moved: bool,
    /// What the home said of the owner's words counts no more, and that is not written down everywhere yet.
    pub(crate) void: bool,
    pub(crate) ring: Option<Ring>,
    pub(crate) console: Option<Console>,
    pub(crate) desk: Desk,
    /// The settings as this look read them; none where they do not read ([`Line::decided`]).
    pub(crate) yes: Option<Settings>,
    refused: Option<Refused>,
    watch: Option<Watch>,
    rung: i64,
    /// The rooms over there as the owner's own page reads them; it hears from here what changed.
    far: Option<Arc<Far>>,
    headline: Option<Headline>,
    morning: Option<MorningSource>,
    own_home: OwnHome,
    /// Words that are to go and did not yet: no try before this second, and how many there were.
    unblanked: (i64, u32),
}

impl<'a, H: Home> Line<'a, H> {
    pub fn open(join: &'a Join, home: H, global: &Path, store: ChatStore) -> std::io::Result<Line<'a, H>> {
        Ok(Line::over(Disk::open(global, &join.name)?, join, home, store))
    }

    pub(crate) fn said_dir(&self) -> std::path::PathBuf {
        self.disk.said_dir()
    }

    fn over(disk: Disk, join: &'a Join, home: H, store: ChatStore) -> Line<'a, H> {
        let mut state = disk.read();
        // A switch that was killed on its way explains a state of the new address.
        if state.home != join.url && !disk.moving().is_some_and(|m| m.explains(&join.url, &state.home)) {
            // Its place and its debts belong to another address. The room says again what is open.
            state = State { home: join.url.clone(), gone: state.gone, ..State::default() };
        }
        Line { join, home, store, disk, state, view: None, ours: Ours::default(), told: None, looked: 0, check_at: 0, seen: BTreeMap::new(), keep: None, rejoin: None, back: None, gone: false, move_asked: None, move_wanted: false, unsent: 0, hold: 0, waiting: BTreeMap::new(), written: 0, moved: false, void: false, ring: None, console: None, desk: Desk::default(), yes: None, refused: None, watch: None, rung: 0, unblanked: (0, 0), far: None, headline: None, morning: None, own_home: OwnHome::default() }
    }

    pub fn ringing(self, ring: Ring) -> Line<'a, H> {
        Line { ring: Some(ring), ..self }
    }

    /// Where the owner answers what waits for him, for a room to say.
    pub fn linking(self, console: Console) -> Line<'a, H> {
        Line { console: Some(console), ..self }
    }

    /// With these two a line follows its room to another home ([`crate::follow`]).
    pub fn following(self, keep: Keep, rejoin: Rejoin) -> Line<'a, H> {
        Line { keep: Some(keep), rejoin: Some(rejoin), ..self }
    }

    pub fn hearing(self, refused: Refused) -> Line<'a, H> {
        Line { refused: Some(refused), ..self }
    }

    pub fn watching(self, watch: Watch) -> Line<'a, H> {
        Line { watch: Some(watch), ..self }
    }

    pub fn saying(self, headline: Option<Headline>) -> Line<'a, H> {
        Line { headline, ..self }
    }

    pub fn noting(self, morning: Option<MorningSource>) -> Line<'a, H> {
        Line { morning, ..self }
    }

    pub fn with_own_home(self, own_home: OwnHome) -> Line<'a, H> {
        Line { own_home, ..self }
    }

    pub(crate) fn shown(self, far: Option<Arc<Far>>) -> Line<'a, H> {
        Line { far, ..self }
    }

    /// Our machine's mark goes on a post before it is written down, so that a repeat is sent with the same one.
    pub(crate) fn save(&mut self, now: i64) -> Result<(), String> {
        if self.state.owed.iter().any(|o| o.post.mark.is_none()) {
            match fleetd_chat::agreement::load_machine_seed(&self.store) {
                Ok(Some(seed)) => for owed in self.state.owed.iter_mut().filter(|o| o.post.mark.is_none()) {
                    // What is signed is what is sent.
                    if let Ok(Value::Object(post)) = serde_json::to_value(&owed.post) {
                        owed.post.mark = roommark::sign(&seed, &owed.project, &owed.room, &owed.agent, now.max(0) as u64 * 1000, &post).as_object().cloned();
                    }
                },
                // Whoever has our key sees that a mark is missing; nobody is told that one is there.
                Ok(None) => {}
                Err(e) => eprintln!("fleetd room line {}: our key does not read, so what goes out has no mark: {e}", self.join.name),
            }
        }
        self.disk.write(&self.state)?;
        (self.written, self.moved) = (now, false);
        Ok(())
    }

    /// Every event passes here: whether its message still stands and in which words, what its mark says, then what it asks.
    /// None: the roster could not be read. Leave the row and its cursor for the next connection.
    fn keep(&mut self, event: &Shown, now: i64) -> Option<bool> {
        let about = event.target.as_ref().filter(|_| matches!(event.kind, Kind::Edit | Kind::Delete)).unwrap_or(&event.id);
        // The home shows no words of a deleted message, in no row about it.
        let gone = event.kind == Kind::Delete || (event.kind == Kind::Edit && event.body.is_none()) || event.look.as_ref().is_some_and(|l| l.deleted_by.is_some());
        let edited = event.kind == Kind::Edit || event.look.as_ref().is_some_and(|l| l.edited_at.is_some());
        let new = event.body.as_ref().and_then(Value::as_str).filter(|_| edited && !gone && self.state.holds(about));
        let check = !event.work.is_empty() || new.is_some();
        let known = if check { self.known() } else { Vec::new() };
        // Resolve before touching cards, taking back words, or noting an edit. A readable
        // roster that no longer confirms the visit is a refusal, not a reason to retry.
        let visit = if check && self.moved_visitor(event, &known) {
            let (200, Some(view)) = self.home.names() else { return None };
            Some(view)
        } else { None };
        if let Some(new) = self.pressed(event) { return Some(new); }
        let kept = gone && self.state.take_back(about, self.unnoted(about));
        if !check { return Some(kept); }
        let mut row = serde_json::to_value(event).unwrap_or_default();
        let homes = visit.is_none() && self.homes(event, &known);
        if homes {
            row["origin"]["caller"] = LOCAL_FLEET_ID.into();
        }
        let mut inbound = BTreeSet::new();
        let seen = if let Some(view) = visit {
            // Unknown is deliverable for legacy machines. Never downgrade a failed visit check to Unknown.
            match self.visit_pin(event, now, &view) {
                Some((pin, project)) => {
                    let me = self.state.me.clone();
                    self.moved |= self.state.follow_asked(project, &me);
                    let seen = roommark::look(&row, &[pin]);
                    if matches!(seen, roommark::Seen::Unaltered { .. }) && self.inbound_line() {
                        for work in &event.work {
                            if let WorkItem::Queued { agent_id, .. } = work {
                                if self.granted(project, event, agent_id, now) { inbound.insert(agent_id.clone()); }
                            }
                        }
                    }
                    seen
                }
                None => roommark::Seen::Altered { why: "unconfirmed visit after a move" },
            }
        } else {
            roommark::look(&row, &known)
        };
        let fleet = row["origin"]["caller"].as_str().filter(|_| event.origin.via == "fleet");
        match (fleet, event.mark.as_ref().and_then(|mark| mark.get("key")).and_then(Value::as_str)) {
            (Some(fleet), Some(key)) => {
                // A row from before its owner changed the key says nothing of now.
                let stands = self.view.iter().flat_map(|v| &v.machines).any(|m| m.fleet == *fleet && known.iter().any(|k| k.fleet == *fleet && k.key == m.key));
                if !stands { self.tell_other_key(&known, fleet, Some(key)); }
            }
            // A home from before it marked what its own agents say, or one that takes the mark off.
            (Some(fleet), None) if homes && event.work.iter().any(|w| matches!(w, WorkItem::Queued { agent_id, .. } if self.ours.seats.contains_key(agent_id))) => {
                self.tell_other_key(&known, fleet, None);
            }
            _ => {}
        }
        if gone {
            // Nobody is asked by it any more; what it ended is over all the same.
            let mut event = event.clone();
            event.work.retain(|work| !matches!(work, WorkItem::Queued { .. }));
            return Some(self.state.keep(&event, &seen, &self.ours, now, &inbound) || kept);
        }
        if new.is_some() {
            self.note(about);
        }
        // What it asks anew first: an agent that still has the question owes one answer, to the words of now.
        let unnoted = if new.is_some() { self.unnoted(about) } else { vec![] };
        let kept = self.state.keep(event, &seen, &self.ours, now, &inbound);
        if let Some(words) = new {
            // Also where that home lets one change what another asked. A message as it is now does not say who changed it.
            let by = Item { sort: Some(event.actor.sort.clone()), by: event.actor.id.clone(), project: event.project_id.clone(), voice: Voice::of(event), ..Item::default() };
            if self.state.asks(about) && event.kind == Kind::Edit && !self.may_call(&by) {
                let view = self.view.as_ref();
                self.state.hold_back(about, unnoted, |item| not_known(view, item));
            } else {
                self.state.reword(about, words, &seen, &Voice::of(event), unnoted);
            }
        }
        Some(kept || new.is_some())
    }

    /// The last roster can require a check, never satisfy it. A mark under a different id can also
    /// arrive before the roster catches up. Neither is evidence for a new pin.
    fn moved_visitor(&self, event: &Shown, known: &[Known]) -> bool {
        if self.state.came.is_none() { return false; }
        let caller = event.origin.caller.as_deref();
        let key = event.mark.as_ref().and_then(|m| m.get("key")).and_then(Value::as_str);
        self.view.as_ref().is_some_and(|v| {
            v.agents.iter().any(|a| a.visit_until.is_some() && (a.id == event.actor.id || caller.is_some() && a.runs_on.as_deref() == caller))
                || v.machines.iter().any(|m| m.old_fleet.is_some() && Some(m.fleet.as_str()) == caller)
        }) || known.iter().any(|k| Some(k.key.as_str()) == key && Some(k.fleet.as_str()) != caller)
    }

    /// Resolve just this row at the authenticated destination of the signed move. Never cache the
    /// binding: the visit, registration or local pin can disappear between two messages.
    fn visit_pin<'v>(&self, event: &Shown, now: i64, view: &'v fleetd_room::wire::HomeView) -> Option<(Known, &'v ProjectView)> {
        let came = self.state.came.as_ref()?;
        let id = &came.new_project;
        let caller = event.origin.caller.as_deref()?;
        if event.actor.sort != ActorSort::Agent || event.origin.via != "fleet" || event.origin.by != fleetd_room::By::Key
            || id.is_empty() || id != &event.project_id || id != &self.ours.project || self.state.home != self.join.url
            || !self.join.url.starts_with("https://") || came.from.is_empty() || came.from == self.join.url
            || caller.is_empty() || caller == LOCAL_FLEET_ID || caller == FORGOTTEN || caller == self.state.me || event.actor.id.is_empty() { return None; }
        self.home.key_mark().filter(|mark| !mark.is_empty())?;
        if view.me.id.is_empty() || view.me.id != self.state.me || view.me.sort != fleetd_room::Sort::Fleet
            || view.me.by != fleetd_room::By::Key || view.me.via != "fleet" { return None; }
        let project = &view.projects[wire::joined(&view.projects, &self.join.project)?];
        if &project.id != id || view.projects.iter().filter(|p| &p.id == id).count() != 1 { return None; }
        Self::visiting_agent(project, &event.actor.id, caller, now)?;
        let machine = project.machines.iter().find(|m| m.fleet == caller)?;
        let old = machine.old_fleet.as_deref()?;
        // FORGOTTEN names no Fleet: a home that offers it as the old name of a move cannot pin a forgotten computer.
        if old == FORGOTTEN { return None; }
        let overlaps = |fleet: &str| fleet == old || fleet == caller;
        if old == caller || project.machines.iter().filter(|m| overlaps(&m.fleet)
            || m.old_fleet.as_deref().is_some_and(overlaps) || m.key == machine.key).count() != 1 { return None; }
        let known = self.known();
        // This key is pinned under no third name. Another key beside it is one its owner changes from.
        if known.iter().any(|k| k.key == machine.key && !overlaps(&k.fleet)) { return None; }
        // Nobody here ever said yes to this computer: then the word of the keeper that had let it in counts, in this project.
        let Held::Known(mut pin) = Known::held(&known, &came.computers, caller, Some(old), &machine.key) else { return None };
        caller.clone_into(&mut pin.fleet);
        Some((pin, project))
    }

    fn visiting_agent<'v>(project: &'v ProjectView, id: &str, fleet: &str, now: i64) -> Option<&'v AgentView> {
        let mut agents = project.agents.iter().filter(|a| a.id == id);
        let agent = agents.next()?;
        let now_ms = (now_epoch().max(now as f64) * 1000.0) as u64;
        (agents.next().is_none() && agent.runs_on.as_deref() == Some(fleet) && agent.visit_until? > now_ms).then_some(agent)
    }

    /// No alternate caller list. Only the unchanged, generated owner-only line from this SELF move.
    fn inbound_line(&self) -> bool {
        let Some(came) = self.state.came.as_ref().filter(|c| c.from == SELF) else { return false };
        let Some(word) = &came.inbound_line else { return false };
        if !matches!(&self.join.callers, Callers::Named(list) if matches!(list.as_slice(), [(ActorSort::Person, owner)] if !owner.is_empty()))
            || Join::read(word).as_ref().ok() != Some(self.join) { return false; }
        let Ok(settings) = self.store.settings().try_snapshot() else { return false };
        let words = settings.words("chat.join_rooms");
        let mut lines = words.iter().filter_map(|w| Join::read(w).ok()).filter(|j| j.name == self.join.name);
        lines.next().as_ref() == Some(self.join) && lines.next().is_none()
    }

    /// Called only with the very project and actor just verified by visit_pin. Neither a
    /// name in the room nor a permission in the opposite direction is a grant to this seat.
    fn granted(&self, project: &ProjectView, event: &Shown, target: &str, now: i64) -> bool {
        let (Some(room), Some(fleet), Some(seat)) = (&event.room_id, &event.origin.caller, self.ours.seats.get(target)) else { return false };
        if event.kind != Kind::Message || event.carried.is_some() || !Voice::of(event).first
            || event.id.is_empty() || room.is_empty() || target.is_empty()
            || !self.state.took_list || self.state.left_out.contains(seat)
            || !self.told.as_ref().is_some_and(|(list, _)| list.get(seat) == Some(&None)) { return false; }
        let mut rooms = project.rooms.iter().filter(|r| r.id == *room);
        let Some(here) = rooms.next() else { return false };
        if rooms.next().is_some() || here.away.is_some() || here.only.as_ref().is_some_and(|ids| !ids.iter().any(|id| id == target)) { return false; }
        let Some(agent) = Self::visiting_agent(project, target, &self.state.me, now) else { return false };
        // A changed placement must not redirect a grant to a different local seat. For an
        // opaque agent id, the registered name must still resolve uniquely as it did in look().
        if agent.id != *seat && (!agent.name.eq_ignore_ascii_case(seat) || project.agents.iter().any(|a|
            a.id != target && a.runs_on == agent.runs_on && (a.id == *seat || a.name.eq_ignore_ascii_case(seat)))) { return false; }
        let mut grants = project.moved_inbound.iter().filter(|g| g.fleet == *fleet && g.source == event.actor.id && g.target == target);
        let Some(grant) = grants.next() else { return false };
        grants.next().is_none() && grant.rooms.iter().filter(|id| *id == room).count() == 1
    }

    /// Revalidate waiting work (also after restart) with a new view, a current local pin,
    /// and the actual words about to be handed over. None means wait, never a cached yes.
    fn inbound_now(&self, item: &Item, now: i64) -> Option<bool> {
        let Some(proof) = &item.inbound else { return Some(false) };
        let (seat, event) = (&proof.seat, &proof.event);
        if item.sort != Some(ActorSort::Agent) || event.actor.id != item.by || event.id != item.event
            || item.voice != Voice::of(event) || item.typed_there || item.keeper_reply.is_some()
            || event.project_id != item.project || event.room_id.as_ref() != Some(&item.room) || !item.keyed.is_empty()
            || !event.work.iter().any(|w| matches!(w, WorkItem::Queued { id, agent_id } if id == &item.work && agent_id == &item.agent)) { return Some(false); }
        let named = event.mentions.as_ref().is_some_and(|ids| ids.contains(&item.agent));
        let back = item.back && event.work_id.as_ref().is_some_and(|over| self.state.asked.contains(over)
            && event.work.iter().any(|w| matches!(w, WorkItem::Closed { id, agent_id } if id == over && agent_id == &item.by)));
        if !named && !back { return Some(false); }
        if self.ours.project.is_empty() { return None; }
        let (200, Some(view)) = self.home.names() else { return None };
        let Some((pin, project)) = self.visit_pin(event, now, &view) else { return Some(false) };
        if !self.inbound_line() || !self.granted(project, event, &item.agent, now) || self.ours.seats.get(&item.agent) != Some(seat)
            || self.standing()?.get(seat) != Some(&None) { return Some(false); }
        let mut row = serde_json::to_value(event).unwrap_or_default();
        row["body"] = item.asked.clone().into();
        Some(matches!(roommark::look(&row, &[pin]), roommark::Seen::Unaltered { .. }))
    }

    pub(crate) fn known(&self) -> Vec<Known> {
        Known::of_line(&self.join.name, &self.store.settings().words("chat.room_machines"))
    }

    /// Whether an agent of the home said this, where we know the home's computer. A home from before it marked names as
    /// `origin.caller` the key that posted, so there the agent tells it.
    fn homes(&self, event: &Shown, known: &[Known]) -> bool {
        event.origin.via == "fleet" && known.iter().any(|k| k.fleet == LOCAL_FLEET_ID)
            && (event.origin.caller.as_deref() == Some(LOCAL_FLEET_ID)
                || self.view.iter().flat_map(|v| &v.agents).any(|a| a.id == event.actor.id && a.runs_on.as_deref() == Some(LOCAL_FLEET_ID)))
    }

    /// The home names another key for a computer somebody here said yes to, or sends what its own agents say without its mark
    /// (`key` none). Nothing is believed of it and its questions reach no agent ([`roommark::look`]); our room hears so once
    /// for the key that is known, also over a restart.
    fn tell_other_key(&self, known: &[Known], fleet: &str, key: Option<&str>) {
        let theirs: Vec<&Known> = known.iter().filter(|k| k.fleet == fleet).collect();
        let Some(first) = theirs.first().filter(|_| theirs.iter().all(|k| key.is_none_or(|key| !k.key.eq_ignore_ascii_case(key)))) else { return };
        let (line, project, name) = (&self.join.name, &self.join.project, rows::plain(&first.name));
        let (what, text) = match key {
            Some(_) => ("key", format!("The key of {name} (Fleet {fleet}) is not the one this Fleet said yes to: the home of its room names another now. No question with the new key reaches an agent here. Ask its owner by another way than the room. If he did change it, the owner here says `fleet room forgets {project} {fleet}`, and `fleet room knows {project}` shows the new one to compare.")),
            None => ("nomark", format!("A question from an agent of the room's home came without the mark of {name} (Fleet {fleet}), which this Fleet knows. No such question reaches an agent here. Ask its owner to update Fleet there; a home from before it marked sends none. Or the owner here says `fleet room forgets {project} {fleet}`, and its questions are handed on unmarked.")),
        };
        let once = format!("room-line-{what}/{line}/{fleet}/{}", &fleetd_infra::crypto::sha256_hex(first.key.as_bytes())[..16]);
        let told = fleetd_chat::agreement::load_machine_seed(&self.store).and_then(|seed| fleetd_chat::post::machine_row(&self.store, &self.join.room, fleetd_chat::post::RELAY, &text, seed.as_ref(), Some(&once)));
        if let Err(why) = told {
            eprintln!("fleetd room line {line}: the room does not hear that Fleet {fleet} is not believed: {why}");
        }
    }

    /// Notes the rows of the message `event` that stand, and that a kill kept from being noted.
    fn note(&mut self, event: &str) {
        for item in self.state.items.iter_mut().filter(|i| i.event == event && i.row.is_none()) {
            let Some(seat) = self.ours.seats.get(&item.agent) else { continue };
            let Some((row, at, let_in, typed_there)) = rows::standing(&self.store, &self.join.name, &self.join.room, item) else { continue };
            *item = Item { row: Some(row.clone()), at, let_in: (let_in || item.inbound.is_some() || self.join.callers == Callers::Home).then_some(at), typed_there, seat: seat.clone(), place: self.join.room.clone(), ..item.clone() };
            self.state.stood.push_back(Stood { event: event.into(), place: self.join.room.clone(), row, at, ..Stood::default() });
        }
    }

    /// The rows of the message `event` that a kill may have kept from being noted: written, and we do not know it.
    fn unnoted(&self, event: &str) -> Vec<Stood> {
        let unsure = self.state.items.iter().filter(|i| i.event == event && i.row.is_none());
        let ids = unsure.flat_map(|i| rows::ids(&self.store, self.join.url == SELF, &self.join.name, &self.join.room, i).into_iter().map(|row| (row, i.since)));
        ids.map(|(row, at)| Stood { event: event.into(), place: self.join.room.clone(), row, at, ..Stood::default() }).collect()
    }

    /// The words of deleted messages go from our chat, and those of changed ones give way to the new. What fails is tried
    /// again, later and later.
    fn follow_changes(&mut self, now: i64) -> Result<(), String> {
        if self.state.gone.is_empty() || now < self.unblanked.0 {
            return Ok(());
        }
        self.disk.drop_aside();
        let (name, tries) = (&self.join.name, self.unblanked.1);
        let store = &self.store;
        self.state.gone.retain(|row| match rows::change(store, row) {
            Ok(()) => false,
            Err(why) => {
                if tries == 0 {
                    eprintln!("fleetd room line {name}: row {} still holds words that were deleted or changed over there, it is tried again: {why}", row.row);
                }
                true
            }
        });
        self.unblanked = if self.state.gone.is_empty() { (0, 0) } else { (now + back_off(tries).as_secs().max(1) as i64, tries + 1) };
        self.save(now)
    }

    /// One event from the open connection. What it asks and the place after it are written down together.
    /// -> whether it asks something; None when that cannot be told now, and then it has to come again.
    pub fn take(&mut self, place: Option<String>, event: &Shown, now: i64) -> Result<Option<bool>, String> {
        // Record a new agent's question before advancing past it. Looking up the asker when the answer arrives is too late.
        let unknown = |id: &str| !self.ours.seats.contains_key(id) && !self.ours.others.contains(id);
        let new_asker = event.actor.sort == ActorSort::Agent && unknown(&event.actor.id);
        let new = |work: &WorkItem| matches!(work, WorkItem::Queued { agent_id, .. } if new_asker || unknown(agent_id));
        // Who of the home's agents speaks is told by the list of them; one that came since is read first.
        let unlisted = !event.work.is_empty() && event.origin.via == "fleet" && !self.view.iter().flat_map(|v| &v.agents).any(|a| a.id == event.actor.id)
            && self.known().iter().any(|k| k.fleet == LOCAL_FLEET_ID);
        if (event.work.iter().any(new) || unlisted) && !self.look(now) {
            return Ok(None);
        }
        if event.kind == Kind::Edit && !self.decided() {
            return Ok(None);
        }
        let Some(kept) = self.keep(event, now) else { return Ok(None) };
        self.moved |= place.is_some();
        self.state.after = place.or(self.state.after.take());
        if kept {
            self.save(now)?;
        }
        Ok(Some(kept))
    }

    /// The place is gone, or never was: all this Fleet may read, every page, oldest first. False: not read, try later.
    pub fn read_all(&mut self, history: &str, now: i64) -> Result<bool, String> {
        if !self.look(now) {
            return Ok(false);
        }
        let (mut pages, mut before, mut after) = (Vec::new(), None::<String>, None);
        loop {
            let (200, Some(page)) = self.home.page(history, before.as_deref()) else {
                self.move_wanted = true;
                return Ok(false);
            };
            after = after.or(Some(page.after));
            // Of a long history only what asks somebody something is held.
            pages.push(page.events.into_iter().filter(|e| !e.work.is_empty()).collect::<Vec<Shown>>());
            if page.older.is_none() || page.older == before {
                break;
            }
            before = page.older;
        }
        if !self.decided() {
            return Ok(false);
        }
        for event in pages.iter().rev().flatten() {
            if self.keep(event, now).is_none() { return Ok(false); }
        }
        self.state.after = after;
        // The line listens from after these pages on: what the rooms' own reads lack of them, nothing tells a second time.
        if let Some(far) = &self.far { far.heard(None); }
        self.save(now)?;
        Ok(true)
    }

    /// Everything that is due: send, hand over, look for answers, send them.
    pub fn turn(&mut self, now: i64) -> Result<(), String> {
        if self.gone || self.disk.moving().is_some() {
            return self.resume(now).map(drop);
        }
        let roster_due = now - self.looked >= ROSTER_EVERY_S;
        let mut roster_look = false;
        if roster_due {
            self.looked = now;
            roster_look = (self.view.is_none() && self.state.waiting_agents()) || self.listed().is_some_and(|listed| now >= self.check_at || Some(&listed) != self.told.as_ref());
            if roster_look {
                self.look(now);
            }
        }
        // A closed site cannot finish registering agents. Consult the old keeper before waiting on them.
        if self.state.can_return() {
            self.ask_moved(now, self.move_wanted)?;
            if self.gone { return Ok(()); }
        }
        // A successful look can leave only retired history unresolved. Pending speakers
        // still need their own binding, including after a failed look or restart.
        if self.state.waiting_agents() && (self.view.is_none() || self.state.pending_speakers().any(|id| self.state.waiting_for(id))) {
            return Ok(());
        }
        self.ask_moved(now, self.move_wanted)?;
        if self.gone { return Ok(()); }
        if roster_due { self.note_headline(now)?; }
        let decided = self.decided();
        if decided { self.turn_away(now)?; }
        self.ask_again(now)?;
        self.ask_in_turn(now)?;
        self.follow_changes(now)?;
        self.drain_said(now, roster_look)?;
        self.send(now)?;
        if self.gone { return Ok(()); }
        if decided {
            self.hand(now)?;
            self.answers(now)?;
        }
        if self.yes.is_some() { self.cards(now)?; }
        if now - self.rung >= RING_EVERY_S {
            self.rung = now;
            self.state.items.iter().for_each(|item| self.ring(item, false));
            self.tell_quiet(now)?;
        }
        self.send(now)?;
        if self.moved && now - self.written >= PLACE_EVERY_S {
            self.save(now)?;
        }
        Ok(())
    }

    /// The lead's headline and daily morning note, where the word names a room for them. The home is looked at first where it was not yet.
    fn note_headline(&mut self, now: i64) -> Result<(), String> {
        if self.headline.is_none() && self.morning.is_none() {
            return Ok(());
        }
        if self.join.notes.is_some() && self.view.is_none() && !self.look(now) {
            return Ok(());
        }
        let clock = fleetd_chat::ownerclock::OwnerClock::of(&self.store.settings());
        let mut changed = false;
        if let Some(headline) = self.headline.clone() {
            changed |= notes::due(&mut self.state, self.join, self.view.as_ref(), &self.ours, &headline, &clock, now);
        }
        if let Some(morning) = self.morning.clone() {
            changed |= notes::due_morning(&mut self.state, self.join, self.view.as_ref(), &self.ours, &morning, &self.store, &clock, now);
        }
        if changed {
            self.save(now)?;
        }
        Ok(())
    }

    /// Posts what is written down, in order within each room, until the home does not answer. Its id was born with it, so a
    /// home that has it already says so and keeps one. A room the home will not take now (as one whose project has rules
    /// newer than the home knows) waits its own back-off, and the other rooms go on.
    fn send(&mut self, now: i64) -> Result<(), String> {
        while now >= self.hold {
            let Some(at) = self.state.owed.iter().position(|owed| self.free(&owed.room, now)) else { break };
            let owed = self.state.owed[at].clone();
            let (status, posted, why) = self.home.post_said(&owed.room, &owed.post);
            if self.state.can_return() && (status == 410 || why.contains("went back to its original computer")) {
                // A closed site is not a refusal of the post. Keep its request id until the keeper answers.
                self.wait_a_while(&owed.room, status, now);
                self.move_wanted = true;
                self.ask_moved(now, true)?;
                break;
            }
            if status >= 400 && why.split(": ").any(|part| part.starts_with("moved to ") && part.contains(", not stored here")) {
                // A moved home did not store it. Only the signed word may change where this debt is sent.
                self.wait_a_while(&owed.room, status, now);
                self.ask_moved(now, true)?;
                break;
            }
            let refused = match status {
                200 | 201 => false,
                400..=499 if !matches!(status, 401 | 408 | 425 | 426 | 429) => true,
                0 | 401 | 408 | 425 | 426 | 429 => {
                    // The home itself is away, or will not take us: every room waits.
                    self.not_now(status, now);
                    break;
                }
                _ => {
                    self.wait_a_while(&owed.room, status, now);
                    continue;
                }
            };
            self.unsent = 0;
            self.waiting.remove(&owed.room);
            // A freeze can carry the question without its open work. Keep the same request and
            // parent, but name the speaking agent directly. Persist and sign before retrying;
            // without a work_id this branch cannot run again, even after a restart.
            let said = &owed.post.said;
            if status == 404 && self.state.came.is_some() && said.kind == Kind::Message
                && said.work_id.is_some() && said.reply_to.as_ref().is_some_and(|id| !id.trim().is_empty()) && !owed.agent.is_empty()
            {
                let post = &mut self.state.owed[at].post;
                post.said.work_id = None;
                post.said.agent_id = Some(owed.agent);
                post.mark = None;
                self.save(now)?;
                continue;
            }
            // Only now, with its answer in hand, does the post leave what is owed.
            self.state.owed.remove(at);
            if owed.work == notes::WORK {
                self.state.note.sent(&owed.post, refused, posted);
            } else if owed.work == notes::MORNING {
                self.state.morning.sent(refused, posted);
            } else if owed.post.said.state.as_deref() == Some(wire::ACCEPTED) {
                if status == 409 {
                    // Another Fleet has it, or it is over.
                    self.state.over(&owed.work);
                } else if refused {
                    // Not taken, and not over either: when the home shows it again it is asked for again.
                    eprintln!("fleetd room line {}: the home did not let us take work {:?} ({status}); no agent gets it", self.join.name, owed.work);
                    self.state.items.retain(|i| i.work != owed.work);
                } else if let Some(item) = self.state.items.iter_mut().find(|i| i.work == owed.work) {
                    item.ours = true;
                }
            } else if let Some((seat, id)) = owed.work.strip_prefix(say::WORK).and_then(|of| of.split_once(':')).filter(|_| refused) {
                let room = self.state.rooms.get(&owed.room).map_or_else(|| owed.room.clone(), |name| rows::plain(name));
                let why = if why.is_empty() { format!("the home refused it ({status})") } else {
                    // The wire already bounded the reason. Quote it without turning its examples into calls.
                    format!("the home says:\n{}\n({status})", rows::fenced(&why))
                };
                self.not_sent(seat, id, &room, &why, owed.post.said.body.as_deref().unwrap_or_default());
            } else if refused {
                eprintln!("fleetd room line {}: the home refused post {:?} ({status})", self.join.name, owed.post.request_id);
                // The room or the piece of work is gone (404, 409). Anything else is about the words of an answer.
                if !matches!(status, 404 | 409) && owed.post.said.kind == Kind::Message && owed.post.said.work_id.is_some() {
                    let post = wire::closed(&owed.work, "the agent has answered, but this room did not take the answer");
                    self.state.owe(Owed { post, from: None, ..owed });
                }
            } else if let Some(posted) = posted {
                self.uncalled(&owed, &posted.event);
                if let Some(row) = owed.from {
                    let event = posted.event.id;
                    self.state.stands(Stood { event: event.clone(), ..row });
                    // Sent again after a kill, and deleted in between.
                    if posted.event.look.is_some_and(|l| l.deleted_by.is_some()) {
                        self.state.take_back(&event, vec![]);
                    }
                }
            }
            self.save(now)?;
        }
        Ok(())
    }

    /// What an agent of ours wrote stands there, and a rule of the room let it call none of these: it hears so in the room's
    /// one sentence for it, once for each of its posts, or it waits for a word that never comes.
    fn uncalled(&self, owed: &Owed, stands: &Shown) {
        let Some(seat) = self.ours.seats.get(&owed.agent) else { return };
        let mut refused = stands.work.clone();
        for item in &mut refused {
            if let WorkItem::Refused { agent_id, rule, name, value, .. } = item {
                *name = Some(name.as_ref().map_or_else(|| name_of(self.view.as_ref(), agent_id), |name| rows::plain(name)));
                // Words of another computer, in a row that is ours.
                rule.retain(|c| c.is_ascii_alphanumeric() || c == '_');
                *value = value.take().map(|v| rows::plain(&v));
            }
        }
        if let Err(why) = rows::uncalled(&self.store, &self.join.room, seat, if owed.post.request_id.starts_with(wire::FURTHER) { &owed.post.request_id } else { &owed.work }, &refused) {
            eprintln!("fleetd room line {}: {seat} does not hear that its answer called nobody: {why}", self.join.name);
        }
    }

    fn ring(&self, item: &Item, new: bool) {
        if let (Some(ring), Some(row)) = (&self.ring, &item.row) {
            ring(&item.seat, &item.place, row, item.at, new);
        }
    }

    /// Nothing holds this room now: the line is not held whole, and the room is not waiting its own back-off.
    pub(crate) fn free(&self, room: &str, now: i64) -> bool {
        self.waiting.get(room).map_or(true, |(until, _)| now >= *until)
    }

    /// One room the home will not take now waits, later and later, as `back_off` does for the whole line, and holds nobody
    /// else's posts. Its posts stay in `state.owed` and keep their order.
    pub(crate) fn wait_a_while(&mut self, room: &str, status: u16, now: i64) {
        let tries = self.waiting.get(room).map_or(1, |(_, tries)| tries + 1);
        if tries == 1 {
            eprintln!("fleetd room line {}: the home does not take the posts of {} now ({status}); its posts wait", self.join.name, room);
        }
        self.waiting.insert(room.to_owned(), (now + back_off(tries - 1).as_secs().max(1) as i64, tries));
    }

    pub(crate) fn not_now(&mut self, status: u16, now: i64) {
        if self.unsent == 0 {
            eprintln!("fleetd room line {}: the home is not ready for us now ({status}); {} posts wait", self.join.name, self.state.owed.len());
        }
        self.hold = now + back_off(self.unsent).as_secs().max(1) as i64;
        self.unsent = self.unsent.saturating_add(1);
    }

    /// The ONE place that decides whether `item.by` sets `item.agent` to work, asked anew for every question at every look: a
    /// list in the line's word, or where it has none the home of a project that the owner said yes to. And the owner himself where he
    /// said that his own words from there count: what he typed there, and nothing else of his.
    fn may_call(&self, item: &Item) -> bool { self.lets_ask(item) || self.his_word(item).is_some() }

    fn lets_ask(&self, item: &Item) -> bool {
        self.join.callers.may_call(item.sort.as_ref(), &item.by) || self.home_decides(&item.project) && item.voice.may_ask(false)
    }

    /// The word of his setting by which `item` may be the owner's own: he bound to himself the account of who made the very key we ask
    /// with, for this key or explicitly across that home, and it is that account's own message, typed, first and unchanged. Whether that home says of this very message that
    /// it is the key's owner who signed in and typed it, [`Line::stands_there`] asks.
    fn his_word(&self, item: &Item) -> Option<String> {
        let (account, key) = self.state.made_by.as_ref()?;
        let him = self.join.url != SELF && item.sort == Some(ActorSort::Person) && *account == item.by && self.home.key_mark().as_ref() == Some(key);
        let typed = item.voice.first && item.voice.may_ask(false) && matches!(item.voice.via.as_str(), "page" | "discord");
        let here = !self.ours.project.is_empty() && item.project == self.ours.project;
        if !(him && typed && here) { return None; }
        let held = self.yes.as_ref()?.words(OWNER_WRITES_THERE);
        self.join.writes_there(&item.project, account, key).filter(|word| {
            (!self.own_home.is(self.join) || held.contains(word)) && site_allows(SitePart::Write, &self.join.pair(&item.project), Some(word), &|key| self.yes.as_ref()?.lookup(key))
        })
    }

    fn home_decides(&self, project: &str) -> bool {
        self.join.callers == Callers::Home && self.said_yes(MEMBERS_MAY_ASK, project)
    }

    /// The first and later answers finish one SELF handoff. Its author gains no right to ask.
    fn keeper_handoff(&self, item: &Item) -> bool {
        item.keeper_reply.as_ref().is_some_and(|(row, owner)| {
            item.ours && !item.keyed.is_empty() && item.row.as_ref() == Some(row) && item.place == self.join.room
                && self.state.came.as_ref().is_some_and(|c| c.from == SELF && c.new_project == item.project)
                && matches!(&self.join.callers, Callers::Named(list) if matches!(list.as_slice(), [(ActorSort::Person, id)] if id == owner))
        })
    }

    /// Whoever may not ask, or may no more: his question ends with one sentence, however it came, and its words go from our
    /// rows. Before our Fleet says that it has it, and before anybody is rung.
    fn turn_away(&mut self, now: i64) -> Result<(), String> {
        // Neither settings that do not read nor a home that has not told us our project yet is a No to him.
        let unsure = |i: &&Item| (self.yes.is_none() || self.ours.project.is_empty()) && i.voice.may_ask(false) && self.state.made_by.as_ref().is_some_and(|(who, _)| *who == i.by);
        let moved = self.state.items.iter().any(|i| i.inbound.is_some()) && self.inbound_line();
        let away: Vec<String> = self.state.items.iter().filter(|i| {
            if i.inbound.is_some() { !moved } else { !self.may_call(i) && !unsure(i) && !self.keeper_handoff(i) }
        }).map(|i| i.event.clone()).collect();
        for event in &away { self.turn_out(event); }
        if away.is_empty() { Ok(()) } else { self.save(now) }
    }

    /// Grants are per target. Unlike a rejection of the writer, losing one must not
    /// erase the other seats' questions (or their replies) from this same message.
    fn refuse_inbound(&mut self, item: &Item) {
        if item.row.is_none() { self.note(&item.event); }
        self.state.wait_again(&item.work);
        self.state.owed.retain(|o| o.work != item.work);
        self.state.over(&item.work);
        self.state.owe(item.says(wire::closed(&item.work, &not_known(self.view.as_ref(), item))));
    }

    fn turn_out(&mut self, event: &str) {
        let (maybe, view) = (self.unnoted(event), self.view.as_ref());
        self.state.hold_back(event, maybe, |item| not_known(view, item));
    }

    /// Gives each piece of work that is ours to its agent, as one row in our chat. The last place before that: who asked is
    /// looked at here once more.
    fn hand(&mut self, now: i64) -> Result<(), String> {
        let mut ready: Vec<Item> = self.state.items.iter().filter(|i| i.ours && !self.state.accept_owed(&i.work) && i.row.is_none() && i.not_before <= now).cloned().collect();
        if ready.is_empty() || (self.ours.project.is_empty() && !self.look(now)) {
            return Ok(());
        }
        let standing = self.standing();
        // The rooms take turns before one agent: next comes a question of the room that has the fewest open rows with that
        // agent, and at a tie the older one; among equals the one that came first. The order within a room stays, and a room
        // that is alone gets them all. A row whose answer is late no longer stands before the agent.
        let mut order: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
        for (came, item) in ready.iter().enumerate() {
            order.entry((item.agent.clone(), item.room.clone())).or_default().push(came);
        }
        // How many rows of this room this agent has been given here, so the turn does not shift back to a room while its rows go.
        let mut given: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut next: Vec<Item> = Vec::with_capacity(ready.len());
        loop {
            // Between agents they go as they came.
            let mut best: BTreeMap<&str, ((usize, i64, usize), &(String, String))> = BTreeMap::new();
            for (key, comes) in order.iter() {
                let Some(came) = comes.first() else { continue };
                let item = &ready[*came];
                let open = self.state.items.iter().filter(|o| o.row.is_some() && o.agent == key.0 && o.room == key.1 && now - o.at < LATE_S).count();
                let rank = (open + given.get(key).copied().unwrap_or(0), item.since, *came);
                if best.get(key.0.as_str()).is_none_or(|(before, _)| rank < *before) {
                    best.insert(&key.0, (rank, key));
                }
            }
            let Some(key) = best.values().min_by_key(|((_, _, came), _)| came).map(|(_, key)| (*key).clone()) else { break };
            let came = order.get_mut(&key).unwrap().remove(0);
            *given.entry(key).or_default() += 1;
            next.push(ready[came].clone());
        }
        ready = next;
        // The home did not answer in this round: the next question does not wait for it as well.
        let mut silent = false;
        for item in ready {
            let inbound = item.inbound.is_some();
            if !inbound && !self.may_call(&item) { continue; }
            let waiting = self.state.items.iter().filter(|o| o.row.is_some() && now - o.at < LATE_S && o.agent == item.agent && o.asker == item.asker).count();
            let his = self.ours.seats.get(&item.agent).and_then(|seat| rows::his(&self.store, self.join.url == SELF, seat, &item));
            // One asker has its own `AT_ONCE`; the agent as a whole has `AT_ONCE_ALL` open rows at a time, from every room.
            let open_all = self.state.items.iter().filter(|o| o.row.is_some() && o.agent == item.agent && now - o.at < LATE_S).count();
            if (waiting >= AT_ONCE || open_all >= AT_ONCE_ALL) && his.is_none() {
                continue;
            }
            // A home that is away is no failed hand-over.
            let Some(mut names) = self.called(&item, now) else { return Ok(()) };
            names.answers = his.as_ref().and_then(|_| self.answered(&item));
            let word = self.his_word(&item);
            let decides = !inbound && (self.home_decides(&item.project) || !self.lets_ask(&item));
            let could = !names.of_ours && item.voice.first && item.voice.may_ask(false) && item.project == self.ours.project;
            let member = could && self.said_yes(MEMBERS_MAY_ASK, &item.project);
            names.not_let_in = could && !member && his.is_none() && self.join.url != SELF;
            if his.is_none() && (decides || member || word.is_some()) {
                let stands = if silent { Err(0) } else { self.stands_there(&item) };
                silent |= stands == Err(0);
                match stands {
                    Ok(None) if decides => self.turn_out(&item.event),
                    Ok(stands) => {
                        names.may_ask = ((member || self.home_decides(&item.project)) && stands.is_some_and(|s| s.member)).then(|| {
                            let pair = self.join.pair(&item.project);
                            if self.yes.as_ref().is_some_and(|said| said.words(MEMBERS_MAY_ASK).contains(&pair)) { Some(pair) }
                            else { self.site_proof(&item.project).map(|word| format!("site-work {word}")) }
                        }).flatten();
                        names.typed_there = word.filter(|_| stands.is_some_and(|s| s.his));
                    }
                    // A list here lets him ask as a guest, and a home that says nothing takes nothing from him.
                    Err(_) if !decides && !member => {}
                    Err(status) => {
                        self.later(&item, &format!("the home does not say whether the message stands there ({status})"), now);
                        if let Some(held) = self.state.items.iter_mut().find(|i| i.work == item.work && i.tries > LOOK_TRIES) {
                            held.tries = LOOK_TRIES;
                            self.tell_it_waits(&item);
                        }
                    }
                }
                if stands.is_err() && (decides || member) || decides && stands == Ok(None) {
                    self.save(now)?;
                    continue;
                }
            }
            // In our own rooms somebody of the owner's list is one of ours by its word, as in every room of this console.
            if self.join.url == SELF && item.voice.first && item.voice.member && item.voice.typed {
                names.may_ask = self.on_his_list(&item);
            }
            if inbound {
                // The ready list predates any refusals or recovered rows in this pass.
                if !self.state.items.iter().any(|i| i.work == item.work && i.row.is_none()) { continue; }
                match self.inbound_now(&item, now) {
                    Some(true) => {}
                    Some(false) => { self.refuse_inbound(&item); self.save(now)?; continue; }
                    None => continue,
                }
            }
            let handed = match self.ours.seats.get(&item.agent).filter(|seat| standing.as_ref().is_none_or(|s| s.contains_key(*seat))) {
                None => Handed::Never("the agent is not in its Fleet any more"),
                Some(seat) => match rows::hand(&self.store, &self.join.name, &self.join.room, seat, &item, &names, his, self.state.local_limit_s().is_some_and(|limit| now - item.since > limit)) {
                    Handed::Row(id, at, let_in, typed_there) => {
                        self.seen.entry(self.join.room.clone()).or_default().await_from(at);
                        let stands = Item { row: Some(id), at, let_in: (let_in || decides || inbound).then_some(now), typed_there, seat: seat.clone(), place: self.join.room.clone(), ..item.clone() };
                        if let Some(held) = self.state.items.iter_mut().find(|i| i.work == item.work) {
                            *held = stands.clone();
                        }
                        let row = Stood { event: stands.event.clone(), place: stands.place.clone(), row: stands.row.clone().unwrap_or_default(), at, ..Stood::default() };
                        if names.answers.is_some() {
                            self.state.stands(Stood { event: stands.answers.clone(), holds: Holds::Quotes, ..row.clone() });
                        }
                        self.state.stands(row);
                        self.save(now)?;
                        self.ring(&stands, true);
                        continue;
                    }
                    other => other,
                },
            };
            let refusal;
            let never = match handed {
                Handed::Personal => {
                    refusal = self.personal_plan(&item, standing.as_ref());
                    Some(refusal.as_str())
                }
                Handed::Later(why) if item.tries < HAND_TRIES => {
                    self.later(&item, &why, now);
                    None
                }
                Handed::Never(why) => Some(why),
                _ => Some("its Fleet could not write the question down"),
            };
            if let Some(why) = never {
                self.state.owe(item.says(wire::closed(&item.work, why)));
                self.state.over(&item.work);
            }
            self.save(now)?;
        }
        Ok(())
    }

    /// Suggest only a callable agent of this project in this room, never a visitor or another Fleet's.
    fn personal_plan(&self, item: &Item, standing: Option<&Agents>) -> String {
        let view = self.view.as_ref().filter(|v| v.id == item.project);
        let asked = view.and_then(|v| v.agents.iter().find(|a| a.id == item.agent));
        let name = asked.map_or_else(|| "This agent".to_owned(), |a| rows::plain(&a.name));
        let mut why = format!("{name} {}", fleetd_infra::seatfamily::ONLY_ITS_OWNER);
        let Some((view, standing)) = view.zip(standing) else { return why };
        let Some(room) = view.rooms.iter().find(|r| r.id == item.room && r.away.is_none() && r.meld.is_none()) else { return why };
        let shared = fleetd_chat::roster::shared_plans(&self.store);
        if let Some(other) = view.agents.iter().find_map(|a| {
            let seat = self.ours.seats.get(&a.id)?;
            if a.id == item.agent || a.visit_until.is_some() || standing.get(seat)?.is_some() || room.only.as_ref().is_some_and(|only| !only.contains(&a.id)) { return None; }
            let word = call_word(&self.ours.calls, &a.id, &a.name)?;
            (rows::plain(word) == word && shared(seat)).then_some(word)
        }) {
            why.push_str(&format!("; ask {other}"));
        }
        why
    }

    fn later(&mut self, item: &Item, why: &str, now: i64) {
        eprintln!("fleetd room line {}: work {:?} not handed over, try {}: {why}", self.join.name, item.work, item.tries + 1);
        if let Some(item) = self.state.items.iter_mut().find(|i| i.work == item.work) {
            item.not_before = now + back_off(item.tries).as_secs() as i64;
            item.tries += 1;
        }
    }

    /// The answers that came, what came after them, and an end where none will.
    fn answers(&mut self, now: i64) -> Result<(), String> {
        let handed = self.state.items.iter().filter(|i| i.row.is_some()).chain(self.state.answered.iter().map(|a| &a.item));
        let places: BTreeSet<String> = handed.map(|i| i.place.clone()).collect();
        // Whom an answer calls is told by the names over there. Until they are known it stays in our chat, which loses nothing.
        if !places.is_empty() && self.view.is_none() && !self.look(now) {
            return Ok(());
        }
        let items = self.state.items.clone();
        let mut moved = false;
        for place in places {
            let here: Vec<&Item> = items.iter().filter(|i| i.row.is_some() && i.place == place).collect();
            // Whose message has other words now, and waits for an answer to those: what is written to its old rows is none to anything.
            let renewed = |s: &Stood| items.iter().any(|i| i.event == s.event && (i.changed || i.before.is_some()));
            let given: BTreeSet<&str> = self.state.stood.iter().filter(|s| s.place == place && s.holds == Holds::Asks && !renewed(s)).map(|s| s.row.as_str()).collect();
            let over: Vec<&Answered> = self.state.answered.iter().filter(|a| {
                a.item.place == place && !self.state.waiting_for(&a.item.agent)
                    && (self.may_call(&a.item) || (!a.rows.is_empty() && now - a.at < FURTHER_S && self.keeper_handoff(&a.item)))
            }).collect();
            for rows::Found { work, words, row, at } in rows::answers(&self.store, &place, &here, &over, &given, self.seen.entry(place.clone()).or_default())? {
                let from = Some(Stood { place: place.clone(), row: row.clone(), at, holds: Holds::Says, ..Stood::default() });
                if let Some(at) = self.state.answered.iter().position(|a| a.item.work == work) {
                    let item = &self.state.answered[at].item;
                    let said = item.says(wire::further(&work, &row, &item.event, &words, self.calls(&item.agent, &words)));
                    self.state.answered[at].rows.push(row);
                    self.state.owe(Owed { from, ..said });
                    moved = true;
                } else if let Some(item) = here.iter().find(|i| i.work == work) {
                    // Its words may still follow its ack.
                    if words.is_empty() {
                        if let Some(held) = self.state.items.iter_mut().find(|i| i.work == work && i.read == 0) {
                            held.read = now;
                            moved = true;
                        }
                        continue;
                    }
                    let said = item.says(wire::reply(&work, &item.event, &words, self.calls(&item.agent, &words)));
                    self.state.owe(Owed { from, ..said });
                    self.state.answered(&work, vec![row], now);
                    moved = true;
                }
            }
        }
        // An agent whose model refused the turn says nothing: the one who asked hears why from here. Only a turn that began
        // no earlier than the second the question was handed over can have been its own; it is often that same second.
        for item in self.state.items.clone().iter().filter(|i| i.row.is_some()) {
            let Some((_, why)) = self.refused.as_ref().and_then(|refused| refused(&item.seat)).filter(|(began, _)| *began >= item.at) else { continue };
            self.state.owe(item.says(wire::reply(&item.work, &item.event, &why, Vec::new())));
            self.state.answered(&item.work, vec![], now);
            moved = true;
        }
        for item in self.state.items.clone().iter().filter(|i| i.row.is_some()) {
            let why = match item.read {
                read if read > 0 && now - read >= WORDS_FOLLOW_S => format!("{} has read this and has nothing to add.", name_of(self.view.as_ref(), &item.agent)),
                _ if self.state.local_limit_s().is_some_and(|limit| now - item.at >= limit) => "no answer came within a week".to_owned(),
                _ => continue,
            };
            self.state.owe(item.says(wire::closed(&item.work, &why)));
            self.state.answered(&item.work, vec![], now);
            moved = true;
        }
        let held = self.state.answered.len();
        self.state.answered.retain(|a| now - a.at < FURTHER_S);
        moved |= self.state.answered.len() < held;
        if moved { self.save(now) } else { Ok(()) }
    }

    /// Whoever asked hears once, under the question, that it is not answered where its agent has shown no work for
    /// `ANSWER_SILENT_S`, or its program is known not to run, and why as far as that is known. The work stays open, and an
    /// answer goes as ever.
    fn tell_quiet(&mut self, now: i64) -> Result<(), String> {
        let limit = ANSWER_SILENT_S;
        let Some(watch) = self.watch.clone().filter(|_| limit > 0) else { return Ok(()) };
        // What may be left without a word is nobody's wait.
        let gone_after = limit.min(NOT_RUNNING_S);
        let due = |i: &&Item| i.row.is_some() && i.read == 0 && !i.quiet && !i.unnamed && !i.back && now - i.at >= gone_after;
        let due: Vec<Item> = self.state.items.iter().filter(due).cloned().collect();
        let mut signs: BTreeMap<&str, Option<Signs>> = BTreeMap::new();
        let mut said = false;
        for item in &due {
            // None: nothing of its work shows from here, and nobody guesses.
            let Some(seen) = *signs.entry(&item.seat).or_insert_with(|| watch(&item.seat)) else { continue };
            // No program runs: nothing it did before says that it is at it.
            let gone = seen.why == Some(Why::NotRunning);
            let since = seen.worked.filter(|_| !gone).map_or(item.at, |at| item.at.max(at as i64));
            // Words in its input line are the reason themselves, and known: nobody waits minutes to hear it.
            let known = gone || seen.why == Some(Why::WordsInItsLine);
            if seen.busy || now - since < if known { gone_after } else { limit } {
                continue;
            }
            // Fixed words only: whoever asked may be a guest, and an error names servers and paths.
            let older = !gone && seen.why_at.is_some_and(|at| (at as i64) < item.at);
            let why = match seen.why.filter(|_| !older) {
                Some(Why::NotRunning) => "its program is not running now, and the question waits for it".to_owned(),
                Some(Why::ModelUnreachable) => "its model cannot be reached".to_owned(),
                Some(Why::ModelFails) => "its model gives no answer".to_owned(),
                Some(Why::WordsInItsLine) => "somebody left words in its input line".to_owned(),
                None => format!("it has shown no work for {} min", (now - since) / 60),
            };
            let words = format!("Fleet: {} has not answered yet: {why}. An answer that comes later still arrives here.", name_of(self.view.as_ref(), &item.agent));
            self.state.owe(item.says(wire::meanwhile(&item.work, &item.agent, &item.event, &words)));
            if let Some(held) = self.state.items.iter_mut().find(|i| i.work == item.work) {
                held.quiet = true;
            }
            said = true;
        }
        if said { self.save(now) } else { Ok(()) }
    }

    /// The agents over there that run on other computers.
    fn others(&self) -> impl Iterator<Item = &AgentView> {
        self.view.iter().flat_map(|v| &v.agents).filter(|a| !self.ours.seats.contains_key(&a.id))
    }

    /// Whom an answer of `agent` calls with an @ before the name, a neighbour of ours too: here an answer wakes nobody. The
    /// home's rules say whether it may, and how often in a row.
    pub(crate) fn calls(&self, agent: &str, words: &str) -> Vec<String> {
        let mut ids = fleetd_room::called(&self.ours.calls, &strip_code_spans(words));
        ids.retain(|id| id != agent);
        ids
    }

    /// Who may be asked over there: the standing agents of our project as they are now, said to the home when they changed,
    /// and what the home makes of them. False while it does not answer, or shows us no project yet.
    pub(crate) fn look(&mut self, now: i64) -> bool {
        self.looked = now;
        let Some(listed) = self.listed().filter(|_| now >= self.hold) else { return false };
        let standing = &listed.0;
        if self.told.as_ref() != Some(&listed) {
            let mut said = self.home.agents(standing, listed.1.as_deref());
            if said.0 == 400 && listed.1.is_some() {
                // A home that takes no word it does not know.
                said = self.home.agents(standing, None);
            }
            match said {
                // 404: its owner named our agents, and the names are fixed.
                (status @ (200..=299 | 400 | 404 | 405), said) => {
                    self.told = Some(listed.clone());
                    self.check_at = now + SAY_AGAIN_S;
                    if let Some(said) = crate::said(&self.store.global_dir, self.store.settings_root(), self.join) { eprintln!("fleetd room line {}: {said}", self.join.name); }
                    if status == 400 {
                        eprintln!("fleetd room line {}: the home did not understand the list of our {} agents", self.join.name, standing.len());
                    }
                    let left_out = said.map(|said| said.left_out).unwrap_or_default();
                    if self.state.left_out != left_out {
                        eprintln!("fleetd room line {}: these of our agents did not get in, for another Fleet has one of that id there: {}", self.join.name, left_out.join(", "));
                        self.state.left_out = left_out;
                        self.moved = true;
                    }
                    // 2xx took the list: a whole Fleet's key. 400/404/405 did not — one agent's, its names fixed by its owner.
                    let took = (200..=299).contains(&status);
                    if self.state.took_list != took {
                        self.state.took_list = took;
                        self.moved = true;
                    }
                }
                (status, _) => {
                    self.move_wanted = true;
                    self.not_now(status, now);
                    return false;
                }
            }
        }
        let (status, view) = self.home.names();
        let (me, person, mut projects, marks) = view.map(|view| (view.me.id, view.me.person, view.projects, view.reads_marks)).unwrap_or_default();
        if self.state.waiting_agents() && (status != 200 || !self.state.took_list || me.is_empty()) {
            if status != 200 { self.not_now(status, now); }
            self.told = None;
            return false;
        }
        if !me.is_empty() && self.state.me != me {
            self.state.me.clone_from(&me);
            self.moved = true;
        }
        let Some(ours) = wire::joined(&projects, &self.join.project) else {
            self.move_wanted = true;
            self.not_now(status, now);
            return false;
        };
        self.move_wanted = false;
        let made_by = person.clone().zip(self.home.key_mark());
        if self.state.made_by != made_by {
            (self.state.made_by, self.moved) = (made_by, true);
            self.unbound();
        }
        self.desk.his = person;
        self.desk.quiet = marks.iter().any(|mark| mark == "rung");
        let project = projects.swap_remove(ours);
        if self.state.waiting_agents() && self.state.opens.as_ref().map(|o| &o.0) != Some(&project.id) {
            self.told = None;
            return false;
        }
        if self.state.call_ends_after_hours != project.call_ends_after_hours {
            self.state.call_ends_after_hours = project.call_ends_after_hours;
            self.moved = true;
        }
        let rooms: BTreeMap<String, String> = project.rooms.iter().map(|r| (r.id.clone(), r.name.clone())).collect();
        if self.state.rooms != rooms || self.state.shut {
            (self.state.rooms, self.state.shut, self.moved) = (rooms, false, true);
        }
        // Whom a first word can name, and where he reads it: for the post door, which asks no home.
        let closed: BTreeMap<String, Vec<String>> = project.rooms.iter().filter_map(|r| Some((r.id.clone(), if r.away.is_some() { Vec::new() } else { r.only.clone()? }))).collect();
        let calls = project.who_is_called();
        if self.state.calls != calls || self.state.closed != closed {
            (self.state.calls, self.state.closed, self.moved) = (calls, closed, true);
        }
        let opens = Some((project.id.clone(), project.name.clone()));
        if self.state.opens != opens {
            self.state.opens = opens;
            self.moved = true;
        }
        let visits = project.agents.iter().any(|a| a.visit_until.is_some() && a.runs_on.as_ref() == Some(&me));
        let stay = if visits { Stay::Visit } else { Stay::ForGood };
        if self.state.stay != stay {
            self.state.stay = stay;
            self.moved = true;
        }
        self.ours = Ours { project: project.id.clone(), calls: project.who_is_called(), ..Ours::default() };
        let alone = project.agents.iter().any(|a| a.id == me);
        let (others, here): (Vec<&AgentView>, Vec<&AgentView>) = project.agents.iter().partition(|a| match &a.runs_on {
            Some(on) => *on != me,
            // A website says of no agent where it runs, and gives each a key of its own: only that one is ours.
            None => alone && a.id != me,
        });
        self.ours.others.extend(others.iter().map(|a| a.id.clone()));
        let mut free = standing.clone();
        let renamed = fleetd_seats::record::current_names(self.store.settings_root());
        // The name a seat has now for a name the home says: the name itself, or the one the lineage gives a former name.
        let now_of = |name: &str| renamed.get(&name.to_lowercase()).cloned().unwrap_or_else(|| name.to_owned());
        let is_id = |a: &&AgentView| {
            standing.contains_key(&a.id)
                || (now_of(&a.id) != a.id && standing.keys().any(|seat| seat.eq_ignore_ascii_case(&now_of(&a.id))))
        };
        let (by_id, by_name): (Vec<&AgentView>, Vec<&AgentView>) = here.into_iter().partition(is_id);
        for agent in by_id {
            let now = now_of(&agent.id);
            let seat = standing
                .keys()
                .find(|seat| seat.as_str() == agent.id || (now != agent.id && seat.eq_ignore_ascii_case(&now)))
                .cloned()
                .unwrap_or_else(|| agent.id.clone());
            free.remove(&seat);
            self.ours.seats.insert(agent.id.clone(), seat);
        }
        for agent in by_name {
            let now = now_of(&agent.name);
            let seat = free
                .keys()
                .find(|s| s.eq_ignore_ascii_case(&agent.name) || (now != agent.name && s.eq_ignore_ascii_case(&now)))
                .cloned();
            if let Some(seat) = seat {
                free.remove(&seat);
                self.ours.seats.insert(agent.id.clone(), seat);
            }
        }
        if !self.registered(&project, &me, now) {
            self.ours = Ours::default();
            self.told = None;
            return false;
        }
        self.moved |= self.state.follow_asked(&project, &me);
        if self.state.seats != self.ours.seats {
            self.state.seats.clone_from(&self.ours.seats);
            self.moved = true;
        }
        // Whom the home does not say to run on us, and no seat of ours stands for, may be another Fleet's: its work is left alone.
        self.ours.others.extend(project.agents.iter().filter(|a| a.runs_on.is_none() && !self.ours.seats.contains_key(&a.id)).map(|a| a.id.clone()));
        // Whoever else has our key can say a list of his own, and ours only goes when it changes: so what stands there as ours
        // is held against it. Who does not say on which Fleet an agent runs shows none of another's list here.
        if now >= self.check_at {
            self.check_at = now + SAY_AGAIN_S;
            let missing = free.keys().any(|seat| !self.state.left_out.contains(seat));
            let more = project.agents.iter().any(|a| a.id != me && a.runs_on.as_ref() == Some(&me) && !self.ours.seats.contains_key(&a.id));
            // A home that did not take the list has its names fixed, and another one would change nothing.
            if self.state.took_list && (missing || more) {
                self.told = None;
            }
        }
        let known = Known::of_line(&self.join.name, &self.store.settings().words("chat.room_machines"));
        for machine in project.machines.iter().filter(|machine| machine.fleet != me) {
            self.tell_other_key(&known, &machine.fleet, Some(&machine.key));
        }
        (self.unsent, self.view) = (0, Some(project));
        if let Some(far) = &self.far {
            // Whom the line brings there: a seat of ours, by the agent of it that the home says runs on this Fleet.
            let ours = self.view.iter().flat_map(|v| &v.agents).filter(|a| a.id == me || a.runs_on.as_ref() == Some(&me));
            far.named(ours.filter_map(|a| Some((self.ours.seats.get(&a.id)?.clone(), a.id.clone()))).collect());
        }
        true
    }

    /// What the home is told: our agents, and the key of this computer for the others in the room to compare.
    fn listed(&self) -> Option<(Agents, Option<String>)> {
        let key = fleetd_chat::agreement::load_machine_seed(&self.store).ok().flatten().map(|seed| fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::ed25519_public_key(&seed)));
        self.standing().map(|standing| (standing, key))
    }

    /// The agents of our project that stand now, and those of others that our word names ([`crate::named`]). None: our own roster does not read, and that sends nobody away — nor
    /// where no register stands: `standing_seats_of` answers the empty set there, which is for `fleet room join` to say
    /// the project has no agent; a line tells its home of agents only where a register can say who they are, so an empty
    /// list never sends agents that stand away.
    pub(crate) fn standing(&self) -> Option<Agents> {
        let state_root = &self.store.global_dir;
        if !fleetd_seats::record::seat_register_stands(state_root) {
            return None;
        }
        crate::offered(state_root, self.store.settings_root(), self.join)
    }

    /// What the asker's room and its project are called over there, and who else can be asked. None while the home does not answer.
    fn called(&mut self, item: &Item, now: i64) -> Option<Names> {
        let room = |view: &Option<ProjectView>| view.iter().flat_map(|v| &v.rooms).find(|r| r.id == item.room).map(|r| r.name.clone());
        if room(&self.view).is_none() && !self.look(now) {
            return None;
        }
        // What an agent answers that is not let in would not come in either: it is not offered.
        let others = self.others().filter(|a| self.join.callers.may_call(Some(&ActorSort::Agent), &a.id));
        let works_for = self.ours.seats.get(&item.agent).and_then(|seat| self.told.as_ref()?.0.get(seat)?.clone()).filter(|of| !of.is_empty());
        let private_room = self.view.iter().flat_map(|v| &v.rooms).find(|r| r.id == item.room).and_then(|r| r.only.as_ref().map(|_| item.room.clone()));
        Some(Names { line: (self.join.project.clone(), self.join.host().to_owned()), works_for, call_ends_after_hours: self.state.call_ends_after_hours, room: room(&self.view).unwrap_or_else(|| item.room.clone()), project: self.view.as_ref().map_or_else(|| item.project.clone(), |v| v.name.clone()), others: others.filter_map(|a| call_word(&self.ours.calls, &a.id, &a.name)).map(str::to_owned).collect(), answers: None, of_ours: self.own_home.is(self.join), may_ask: None, typed_there: None, not_let_in: false, private_room })
    }

    /// The owner's yes to this very project at this very home, in the setting `key`, as the settings were read last.
    pub(crate) fn site_proof(&self, project: &str) -> Option<String> {
        if project.is_empty() || project != self.ours.project || self.own_home.is(self.join) { return None; }
        let (who, key) = self.state.made_by.as_ref()?;
        if self.home.key_mark().as_ref() != Some(key) { return None; }
        self.join.writes_there(project, who, key)
    }

    pub(crate) fn said_yes(&self, key: &str, project: &str) -> bool {
        let Some(said) = self.yes.as_ref().filter(|_| !project.is_empty()) else { return false };
        let part = match key {
            MEMBERS_MAY_ASK => SitePart::Ask,
            crate::LOOK_KEY => SitePart::Look,
            _ => return said.words(key).contains(&self.join.pair(project)),
        };
        site_allows(part, &self.join.pair(project), self.site_proof(project).as_deref(), &|k| crate::site_words(said, k))
    }

    /// Reads the settings, at every look, so that his press counts at once. -> whether it can be said now who may ask here:
    /// settings that do not read are no No, which would end every question that waits, and where the home decides nothing is
    /// opened, ended or sent on them.
    fn decided(&mut self) -> bool {
        let had = self.yes.take();
        match self.store.settings().try_snapshot() {
            Ok(said) => self.yes = Some(said),
            Err(why) if had.is_some() => eprintln!("fleetd room line {}: the settings do not read, so nobody is let in and nobody is turned away until they do: {why}", self.join.name),
            Err(_) => {}
        }
        self.yes.is_some() || self.join.callers != Callers::Home
    }

    /// The word of the owner's list of people that lets the writer of `item` ask for work in the project of our own rooms.
    pub(crate) fn on_his_list(&self, item: &Item) -> Option<String> { fleetd_chat::shared_rooms::lets_work(&self.store, &item.by, &self.join.project) }

    /// The home, asked for this message by its id, says again that this writer typed these words this way, and that he may still
    /// ask for work. None: no; so is a message it does not show us, and a refusal. Some: whether he asks as ours do, for he
    /// wrote it with these words; one that was changed, and a choice pressed on a card, is a guest's; and whether it is the owner's own:
    /// his Yes stands ([`Line::his_word`]), and the home says that the person who made our key is the one who typed it, signed in as himself. Err: it gave no answer, or
    /// none that is about the message, and that is no no.
    fn stands_there(&self, item: &Item) -> Result<Option<Stands>, u16> {
        let said = match self.home.message(&item.project, &item.event) {
            (200, Some(said)) => said,
            (status @ 400..=499, _) if !matches!(status, 408 | 425 | 429) => return Ok(None),
            (status, _) => return Err(status),
        };
        let is = |of: &Value, word: &str| of.as_str() == Some(word);
        Ok(said["messages"].as_array().into_iter().flatten().find(|m| is(&m["id"], &item.event)).filter(|m| {
            let typed = is(&m["origin"]["by"], "typed") && is(&m["origin"]["via"], &item.voice.via);
            let words = m["body"].as_str().filter(|b| !b.is_empty()).or(m["choice"].as_str());
            let same = is(&m["author_id"], &item.by) && is(&m["actor"]["sort"], "person") && words == Some(&item.asked);
            let now = |key: &str| (!m[key].is_null()).then(|| m[key].as_str().unwrap_or_default().to_owned());
            typed && same && m["deleted_at"].is_null() && Voice { role: now("role"), may_ask: now("may_ask"), ..item.voice.clone() }.may_ask(false)
        }).map(|m| {
            let (member, sign_in) = (item.voice.first && m["edited_at"].is_null(), &m["sign_in"]);
            let signed = sign_in["yours"] == true && is(&sign_in["way"], &item.voice.via) && sign_in["since"].as_f64().is_some_and(|since| since > 0.0);
            Stands { member, his: member && signed && self.his_word(item).is_some() }
        }).filter(|stands| stands.his || self.lets_ask(item)))
    }

    /// Our own room hears once of a question that waits because its home does not answer.
    fn tell_it_waits(&self, item: &Item) {
        let why = if self.yes.is_some() { format!("until its home answers: {} does not say now", self.join.url) } else { "until this Fleet's settings read again: they do not say now".into() };
        let text = format!("A question of {} to {} waits {why} whether he may ask. It is not lost and comes by itself.", rows::plain(&item.asker), name_of(self.view.as_ref(), &item.agent));
        let told = fleetd_chat::agreement::load_machine_seed(&self.store)
            .and_then(|seed| fleetd_chat::post::machine_row(&self.store, &self.join.room, fleetd_chat::post::RELAY, &text, seed.as_ref(), Some(&format!("room-line-waits/{}/{}", self.join.name, item.work))));
        if let Err(why) = told { eprintln!("fleetd room line {}: our room does not hear that work {:?} waits: {why}", self.join.name, item.work); }
    }

    /// Who said what this piece of work answers, and the words as they are now. None: it answers nothing, or the home does not
    /// show it, which holds nothing up.
    fn answered(&self, item: &Item) -> Option<(String, String)> {
        let under = [&item.root, &item.answers].into_iter().find(|id| !id.is_empty()).filter(|_| !item.answers.is_empty())?;
        let page = self.home.thread(&item.room, under).1?;
        let said = page.root.iter().chain(&page.events).find(|e| e.id == item.answers)?;
        Some((shown(&self.ours.calls, &said.actor), said.body.as_ref().and_then(Value::as_str).unwrap_or_default().to_owned()))
    }
}

/// What an agent is called over there, as it may stand in a sentence of ours.
fn name_of(view: Option<&ProjectView>, agent: &str) -> String {
    let known = view.and_then(|v| v.agents.iter().find(|a| a.id == agent));
    rows::plain(known.map_or(agent, |a| &a.name))
}

/// What the room hears where [`Line::may_call`] said no: neither whose agent it is nor who may.
fn not_known(view: Option<&ProjectView>, item: &Item) -> String {
    format!("{} takes questions here only from people its computer knows. Its owner can let you in.", name_of(view, &item.agent))
}

impl Line<'_, Curl> {
    /// Waits, and does what is due meanwhile: our agents work on while the home is away.
    fn rest(&mut self, span: Duration, stop: &AtomicBool) -> Result<(), String> {
        let end = Instant::now() + span;
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            self.turn(now())?;
            std::thread::sleep(LOOK);
        }
        Ok(())
    }

    fn follow(&mut self, after: &str, stop: &AtomicBool) -> Result<End, String> {
        let speech = crate::speech::Relay::enabled(self.join, &self.home, self.store.settings());
        let stream = self.home.follow_stream(after, speech.is_some()).map_err(|e| format!("curl did not start: {e}"))?;
        let (mut reader, mut heard, mut last, mut turned) = (Reader::default(), false, Instant::now(), Instant::now());
        loop {
            if stop.load(Ordering::Relaxed) {
                self.save(now())?;
                return Ok(End::Stopped);
            }
            let came = match stream.lines.recv_timeout(LOOK) {
                Ok(line) => {
                    last = Instant::now();
                    heard |= reader.open();
                    let came = reader.line(&line);
                    if let Some(far) = self.far.as_ref().filter(|_| reader.open()) { far.reached(); }
                    came
                }
                Err(RecvTimeoutError::Timeout) if last.elapsed() < SILENCE => None,
                Err(_) => return Ok(End::Cut(heard)),
            };
            let mut asked = false;
            match came {
                Some(Came::Refused(status)) => {
                    self.move_wanted = true;
                    self.ask_moved(now(), true)?;
                    if self.gone { return Ok(End::Moved); }
                    if status == 401 { return Ok(End::NoKey); }
                    eprintln!("fleetd room line {}: the home does not open the line ({status})", self.join.name);
                    // A home whose computer restarted holds no agent of ours and shows us no project: it hears our list again.
                    if status == 404 && self.state.took_list { self.told = None; self.look(now()); }
                    return Ok(End::Cut(false));
                }
                Some(Came::Frame { id, event, data }) => match event.as_str() {
                    "voice" => {
                        if let (Some(relay), Some(project)) = (&speech, &self.view) {
                            relay.offer(project, data);
                        }
                    }
                    "row" => match serde_json::from_value(data) {
                        Ok(row) => {
                            let Some(kept) = self.take(id, &row, now())? else { return Ok(End::Cut(false)) };
                            if let Some(far) = &self.far { far.heard(Some(&row)); }
                            asked = kept;
                        }
                        // Asked for again it would read no better, and what comes after it is held up by nothing.
                        Err(why) => {
                            eprintln!("fleetd room line {}: a row of the home does not read ({why}): passed over", self.join.name);
                            (self.state.after, self.moved) = (id.or(self.state.after.take()), true);
                        }
                    },
                    "resync" => {
                        let history = data["history"].as_str().filter(|h| h.starts_with("/v1/")).unwrap_or(wire::HISTORY);
                        return Ok(if self.read_all(history, now())? { End::Read } else { End::Cut(false) });
                    }
                    "ended" if data["why"] == "access" => return Ok(End::NoRight),
                    "ended" => return Ok(End::Cut(true)),
                    _ => {}
                },
                None => {}
            }
            if asked || turned.elapsed() >= LOOK {
                self.turn(now())?;
                if self.gone { return Ok(End::Moved); }
                turned = Instant::now();
            }
        }
    }

    /// Until we are told to stop, the home takes our right, or does not know our key.
    fn stay(&mut self, stop: &AtomicBool) -> Result<End, String> {
        let (mut deaf, mut read) = (0, false);
        if self.resume(now())? { return Ok(End::Moved); }
        // A yes from before we were away opens no turn while the home is still being reached.
        self.decided();
        self.ask_again(now())?;
        self.follow_changes(now())?;
        loop {
            if self.gone { return Ok(End::Moved); }
            let end = match self.state.after.clone() {
                Some(after) => self.follow(&after, stop)?,
                None if self.read_all(wire::HISTORY, now())? => End::Read,
                None => End::Cut(false),
            };
            match end {
                // A home that sends us back to the start again and again is asked no faster than one that is away.
                End::Read if !read => {
                    read = true;
                    continue;
                }
                End::Read => deaf += 1,
                End::Cut(heard) => (deaf, read) = (if heard { 0 } else { deaf + 1 }, false),
                end => return Ok(end),
            }
            if let Some(far) = self.far.as_ref().filter(|_| deaf > 0) { far.cut(); }
            self.rest(back_off(deaf), stop)?;
            if stop.load(Ordering::Relaxed) {
                return Ok(End::Stopped);
            }
        }
    }
}

/// The thread of one line, until `stop`. A visit that is over closes the line, and leaves it waiting for a new key: the same
/// friend may come again.
pub(crate) fn keep_open(join: &Join, ground: &Ground, far: Option<&Arc<Far>>, headline: Option<&Headline>, morning: Option<&MorningSource>, stop: &AtomicBool) {
    let store = || ChatStore::new(&ground.chat_dir, &ground.state_root).with_settings_root(&ground.global);
    let mut tries = 0;
    while !stop.load(Ordering::Relaxed) {
        let began = Instant::now();
        let opened = match Disk::open(&ground.global, &join.name) {
            Ok(disk) => {
                // An old worker may have waited on Disk while the replacement finished publishing.
                if disk.moving().is_none() && crate::state::written(&ground.global, &join.name)
                    .is_some_and(|s| s.home != join.url && s.came.is_some_and(|came| came.from == join.url)) { return; }
                // A switch on its way needs no key of the old home, and the vault may hold the new one already.
                let home = if disk.moving().is_some_and(|moving| moving.leaves(join)) {
                    Ok((join.url.clone(), String::new()))
                } else if join.url == SELF {
                    (ground.own)(&join.project).ok_or_else(|| "our own console does not answer yet".to_owned())
                } else {
                    (ground.key)(&format!("room-line-{}", join.name)).map(|key| (join.url.clone(), key)).map_err(|why| format!("its key does not read: {why}"))
                };
                match home {
                    Ok((url, key)) => {
                        let home = Curl { url, key: key.trim().to_owned() };
                        if let Some(far) = far { far.open(home.clone()); }
                        Ok(Line::over(disk, join, home, store()).ringing(ground.ring.clone()).linking(ground.console.clone()).hearing(ground.refused.clone()).watching(ground.watch.clone()).following(ground.keep.clone(), ground.rejoin.clone()).returning(ground.key.clone(), ground.own.clone()).shown(far.cloned()).saying(headline.cloned()).noting(morning.cloned()).with_own_home(ground.own_home.clone()))
                    }
                    Err(why) => {
                        Line::over(disk, join, Curl { url: join.url.clone(), key: String::new() }, store()).none_opens(now());
                        Err(why)
                    }
                }
            }
            // The one before us, of the version that is going, still holds it.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(LOOK);
                continue;
            }
            // Only the start of the newer version changes this, so it is said once and the line stays shut.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return eprintln!("fleetd room line {}: {e}", join.name),
            Err(e) => Err(format!("its folder does not open: {e}")),
        };
        let mut over = false;
        let ended = match opened {
            Ok(mut line) => {
                let ended = line.stay(stop);
                // Until the home shows us its project again, nobody is told that his words go there.
                if matches!(ended, Ok(End::NoRight | End::NoKey)) {
                    line.state.shut = true;
                    if let Err(why) = line.save(now()) { eprintln!("fleetd room line {}: {why}", join.name); }
                }
                if line.gone { line.unbound(); } else if !matches!(ended, Ok(End::Stopped)) || !line.stands() { line.none_opens(now()); }
                over = matches!(ended, Ok(End::NoRight | End::NoKey)) && line.state.stay != Stay::ForGood;
                if over && line.state.stay == Stay::Visit {
                    tell_the_end(join, &line.store, true);
                    line.state.stay = Stay::Over;
                    if let Err(why) = line.save(now()) { eprintln!("fleetd room line {}: {why}", join.name); }
                }
                ended
            }
            Err(why) => Err(why),
        };
        // Whoever is let in no more keeps none of what he read.
        if let Some(far) = far.filter(|_| matches!(ended, Ok(End::NoRight | End::NoKey))) { far.shut(over || matches!(ended, Ok(End::NoRight))); }
        let why = match ended {
            Ok(End::Stopped | End::Moved) => return,
            Ok(_) if over => "the visit there is over".to_owned(),
            Ok(End::NoRight) => return tell_the_end(join, &store(), false),
            Ok(_) => "the home does not know its key".to_owned(),
            Err(why) => why,
        };
        eprintln!("fleetd room line {}: {why}; it tries again later", join.name);
        tries = if began.elapsed() > Duration::from_secs(600) { 0 } else { tries + 1 };
        // Somebody has to put this right here, so it asks ever more rarely: at last every five minutes.
        let end = Instant::now() + back_off(tries) * 5;
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(LOOK);
        }
    }
}

/// Our own room hears that the home closed the line. Nothing is thrown away. What ended it is the home's: our visit is
/// `over`, or the key was replaced or taken back there; the way on is the join line again, with the key the home knows now.
fn tell_the_end(join: &Join, store: &ChatStore, over: bool) {
    let mut again = format!("fleet room join {} {}{}", join.url, join.project, join.callers);
    if join.name != join.project.to_lowercase() {
        again.push_str(&format!(" key={}", join.name));
    }
    if join.room != format!("{}-questions", join.project) {
        again.push_str(&format!(" room={}", join.room));
    }
    let text = if over {
        format!("The visit there is over and the line {} is closed. What our agents still owed there stays here. To come again, run the join line with the new key (`{again}`): the line opens by itself.", join.name)
    } else {
        format!("The line {} has ended: its home took away the right to listen. Its key was replaced or taken back there: run the join line again with the new key (`{again}`). What our agents still owed there stays here. It starts again when fleetd starts or its word in chat.join_rooms changes.", join.name)
    };
    let told = fleetd_chat::agreement::load_machine_seed(store)
        .and_then(|seed| fleetd_chat::post::machine_row(store, &join.room, fleetd_chat::post::RELAY, &text, seed.as_ref(), None));
    eprintln!("fleetd room line {}: {}{}", join.name, text, told.err().map(|e| format!(" (not told in the room: {e})")).unwrap_or_default());
}
