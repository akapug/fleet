//! What waits for the owner on his own page (`fleetd_chat::owner_cards`), in a room of another computer: a card he can answer
//! there, or one line that something waits for him here. What he presses there comes back as his answer, once.
//!
//! It hangs on `chat.home_look`, his Yes to "Show this Fleet": while that names the project over there, the open cards of this
//! project's agents stand in it, and when it no longer does they go. Who he is over there the home says beside our key
//! (`fleetd_room::wire::Me::person`). Nothing of them goes anywhere but into a room of which the home says that nobody
//! but he and our own agents read it, and only while that home says that it does not ring him for what Fleet rings him for
//! (`HomeView::reads_marks`). What is kept for his own page ([`answered_from_afar`]) is one line with a link there.
//!
//! A card that its asker filed for the people of this project ([`Cards::people_of`]) stands in a room there that the whole project
//! reads instead, while the owner lets them answer (`chat.members_may_answer`): any owner, admin or member of the project, by the
//! home's word, answers it there with one typed press, and the record names him. Never as a line with a link, and only at a home
//! that says who is who, for at another nobody could answer it.
//!
//! These posts are not among the owed ones: each is made from the card as it reads now, under an id that says the same, so
//! one that got no answer is sent again as it was, or as the card reads by then.

use crate::line::{back_off, Line};
use crate::rows::plain;
use crate::state::{Owed, Voice};
use crate::wire::{self, enc, Home};
use crate::{LOOK_KEY, SELF};
use fleetd_chat::owner_cards::{answered_from_afar, back_at, card_rev, filed_by_owner, options, sk, sub, Cards, PressChat, Refused, Row, DECISIONS_LEDGER, EVERYDAY, FOR, PEOPLE_ANSWER, RIGHT};
use fleetd_chat::store::dm_room;
use fleetd_chat::{needs_act, ownerproof};
use fleetd_infra::{crypto, ledger::Bounds, outside, roommark};
use fleetd_seats::duty;
use fleetd_room::people::{By as Known, MayAsk, Person};
use fleetd_room::wire::{PostBody, RoomView, Shown};
use fleetd_room::{ActorSort, Kind, Said, WorkItem};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// How often the cards here are read.
const EVERY_S: i64 = 20;
/// How old the list of the rooms there, and of who reads them, may be while nothing is to be posted; for a post it is read anew.
const ROOMS_EVERY_S: i64 = 60;
/// So long a press that the home already has may take to come over the line.
const PRESS_COMES_S: i64 = 60;
/// A home that does not say whether a press stands there is asked so many times more, and then it counts as none.
const TRIES: u32 = 4;
/// So many pages of a room are looked through for a press.
const PAGES: usize = 5;
/// So many cards that are over there are remembered, for a press that comes after all; and what a card may say, in bytes.
const OVER: usize = 200;
const LONGEST: usize = 16_000;

/// What the state of a line keeps of them.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Kept {
    sent: Vec<Sent>,
    pressed: Vec<Pressed>,
}

impl Kept {
    pub fn none(&self) -> bool {
        self.sent.is_empty() && self.pressed.is_empty()
    }

    /// Those that stand there now, by their ids here.
    pub(crate) fn standing(self) -> BTreeMap<String, Stands> {
        self.sent.into_iter().filter(|s| s.over == 0).filter_map(|s| Some((s.id, Stands { room: s.room, card: s.at?, revision: s.revision, link: s.link }))).collect()
    }
}

impl Kept {
    /// The room has moved: its ids, and those of the pieces of work, are the new home's.
    pub(crate) fn follow(&mut self, id: &dyn Fn(&mut String), work: &dyn Fn(&mut String)) {
        for sent in &mut self.sent {
            id(&mut sent.id);
            id(&mut sent.room);
            id(&mut sent.agent);
        }
        for pressed in &mut self.pressed {
            for each in [&mut pressed.event, &mut pressed.card, &mut pressed.room, &mut pressed.agent, &mut pressed.by] { id(each); }
            work(&mut pressed.work);
        }
    }
}

/// Where a card of his stands at a home, in the ids of that home.
pub struct Stands {
    pub room: String,
    pub card: String,
    pub revision: u64,
    /// One line without choices, that something waits.
    pub link: bool,
}

/// One card of his as it stands over there.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Sent {
    /// Its id and revision here.
    id: String,
    rev: i64,
    room: String,
    agent: String,
    /// One line without choices.
    link: bool,
    /// Which one of this card it is there: one whose press did not count is over, and the next takes its place.
    n: u32,
    /// Its id there and its revision; none while it is still to go out.
    at: Option<String>,
    revision: u64,
    /// What stands there, in short.
    says: String,
    /// The second it was over there, or no longer waited here; 0 while it stands.
    over: i64,
    /// Refused so many times, and no try before this second.
    tries: u32,
    not_before: i64,
}

/// A choice pressed on one of them.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Pressed {
    /// Its own id, the card's and its revision, all as they are there.
    event: String,
    card: String,
    revision: u64,
    choice: String,
    sort: Option<ActorSort>,
    by: String,
    name: String,
    #[serde(flatten)]
    voice: Voice,
    room: String,
    /// The piece of work the room made of it, for the agent that asked.
    work: String,
    agent: String,
    tries: u32,
    not_before: i64,
}

impl Pressed {
    fn of(event: &Shown) -> Option<Pressed> {
        let (id, agent) = event.work.iter().find_map(|w| match w {
            WorkItem::Queued { id, agent_id } => Some((id.clone(), agent_id.clone())),
            _ => None,
        }).unwrap_or_default();
        (event.kind == Kind::Answer).then_some(())?;
        Some(Pressed {
            event: event.id.clone(), card: event.card_id.clone()?, revision: event.revision?, choice: event.choice.clone()?,
            sort: Some(event.actor.sort.clone()), by: event.actor.id.clone(), name: plain(&event.actor.name), voice: Voice::of(event),
            room: event.room_id.clone()?, work: id, agent, tries: 0, not_before: 0,
        })
    }

    /// He typed it as a person, and what the home says of him there now lets him ask for work.
    fn typed_by(&self, owner: &str) -> bool {
        self.sort == Some(ActorSort::Person) && self.by == owner && self.voice.may_ask(false)
    }

    /// He typed it as a person, and what he is in `project` by the word of its home, which says it of its own people alone. What
    /// that lets him do is no matter of this.
    fn person_of(&self, project: &str) -> Option<Person> {
        let role = self.voice.role.as_deref().and_then(ownerproof::role_of)?;
        let may_ask = match self.voice.may_ask.as_deref() { Some("work") => Some(MayAsk::Work), Some("talk") => Some(MayAsk::Talk), _ => None };
        (self.sort == Some(ActorSort::Person) && self.voice.member && self.voice.typed)
            .then(|| Person { id: self.by.clone(), name: self.name.clone(), role, by: Known::Linked { project: project.to_owned(), may_ask } })
    }

    fn same(&self, other: &Pressed) -> bool {
        (&self.card, self.revision, &self.choice, &self.by) == (&other.card, other.revision, &other.choice, &other.by)
    }
}

/// How a card is to stand over there.
struct Want {
    id: String,
    rev: i64,
    room: String,
    agent: String,
    link: bool,
    body: String,
    choices: Vec<String>,
    /// Both in short.
    says: String,
}

impl Want {
    /// It stands there as it is to stand.
    fn is(&self, sent: &Sent) -> bool {
        sent.at.is_some() && (&self.room, self.link) == (&sent.room, sent.link) && (sent.link || (self.rev, &self.says) == (sent.rev, &sent.says))
    }
}

/// The owner's cards here, when they were read last, when the rooms there were, and the person over there whose Fleet this is.
#[derive(Default)]
pub struct Desk {
    book: Option<Cards>,
    at: i64,
    rooms: i64,
    pub(crate) his: Option<String>,
    /// The home reads the mark that Fleet rings for a row, and then does not (`HomeView::reads_marks`).
    pub(crate) quiet: bool,
}

impl<H: Home> Line<'_, H> {
    /// A press on a card of his is kept for [`Line::cards`] and is no question to an agent. -> whether it is new here; None: it
    /// is no such press.
    pub(crate) fn pressed(&mut self, event: &Shown) -> Option<bool> {
        // Its asker left, and the room put it away with him: where it still waits here, another takes its place.
        for sent in self.state.cards.sent.iter_mut().filter(|s| s.over == 0 && s.at.as_ref().is_some_and(|at| event.cards.contains(at))) {
            *sent = Sent { at: None, n: sent.n + 1, says: String::new(), ..sent.clone() };
        }
        let press = Pressed::of(event).filter(|p| event.project_id == self.ours.project && self.state.cards.sent.iter().any(|s| s.at.as_ref() == Some(&p.card)))?;
        let kept = &mut self.state.cards.pressed;
        let new = !(self.state.done.contains(&press.work) || kept.iter().any(|p| p.event == press.event));
        if new { kept.push(press); }
        Some(new)
    }

    fn line_answers(&self, book: &mut Cards) -> bool {
        use fleetd_infra::outside::{site_allows, SitePart, OWNER_WRITES_THERE};
        let pair = self.join.pair(&self.ours.project);
        let proof = self.site_proof(&self.ours.project);
        let (people, admins) = self.store.settings().try_snapshot().ok().and_then(|said| {
            let held: Vec<String> = serde_json::from_value(crate::site_words(&said, OWNER_WRITES_THERE)?).ok()?;
            let no = held.contains(&format!("{pair} answers no"));
            let admins = site_allows(SitePart::Answer, &pair, proof.as_deref(), &|key| crate::site_words(&said, key));
            Some((said.flag(PEOPLE_ANSWER) && !no, admins))
        }).unwrap_or_default();
        book.set_line_answers(people, admins.then(|| self.project_here()));
        people || admins
    }

    /// Everything that is due of his cards: the presses that came, then what waits here as it is to stand there.
    pub(crate) fn cards(&mut self, now: i64) -> Result<(), String> {
        let due = now - self.desk.at >= EVERY_S || self.state.cards.pressed.iter().any(|p| p.not_before <= now);
        if !due || self.join.url == SELF || self.view.is_none() || now < self.hold {
            return Ok(());
        }
        self.desk.at = now;
        let may = self.said_yes(LOOK_KEY, &self.ours.project);
        let mut book = self.desk.book.take().unwrap_or_else(|| Cards::new(self.store.fleet_global().join(DECISIONS_LEDGER), Bounds::default()));
        if !self.line_answers(&mut book) && !may && self.state.cards.none() {
            self.desk.book = Some(book);
            return Ok(());
        }
        book.set_owner_names(needs_act::owner_names(&self.store.settings()));
        let done = match book.book.read() {
            Ok(()) => self.presses(&mut book, may, now).and_then(|()| self.stand(&mut book, now)),
            // What waits is not known, so nothing there changes.
            Err(why) => { eprintln!("fleetd room line {}: the owner's cards do not read: {why}", self.join.name); Ok(()) }
        };
        self.desk.book = Some(book);
        done
    }

    fn presses(&mut self, book: &mut Cards, may: bool, now: i64) -> Result<(), String> {
        for press in self.state.cards.pressed.clone().into_iter().filter(|p| p.not_before <= now) {
            let sent = self.state.cards.sent.iter().find(|s| s.at.as_ref() == Some(&press.card)).cloned().unwrap_or_default();
            let said = match self.counts(book, &press, &sent, may, now) {
                Ok(said) => said,
                Err(why) if press.tries < TRIES => {
                    eprintln!("fleetd room line {}: the press {:?} is looked at again: {why}", self.join.name, press.event);
                    for held in self.state.cards.pressed.iter_mut().filter(|p| p.event == press.event) {
                        (held.tries, held.not_before) = (press.tries + 1, now + back_off(press.tries).as_secs().max(1) as i64);
                    }
                    self.save(now)?;
                    continue;
                }
                Err(_) => "Your own Fleet could not make sure of this press, so it changed nothing.".into(),
            };
            if !press.work.is_empty() {
                let post = wire::closed(&press.work, &said);
                self.state.owe(Owed { project: self.ours.project.clone(), room: press.room.clone(), agent: press.agent.clone(), work: press.work.clone(), post, from: None });
                self.state.over(&press.work);
            }
            self.state.cards.pressed.retain(|p| p.event != press.event);
            // That one is over there. Where the card still waits here, the next one takes its place.
            for held in self.state.cards.sent.iter_mut().filter(|s| s.at.as_ref() == Some(&press.card)) {
                // Later each time, so that presses that do not count, one after the other, fill no room with cards.
                *held = Sent { at: None, over: 0, n: held.n + 1, says: String::new(), not_before: now + back_off(held.n).as_secs() as i64, ..held.clone() };
            }
            self.save(now)?;
        }
        Ok(())
    }

    /// This project as this Fleet's list of projects has it, which is what a card is filed for.
    fn project_here(&self) -> String {
        duty::project_key_from_global(self.store.fleet_global(), &self.join.project).ok().flatten().unwrap_or_else(|| self.join.project.clone())
    }

    /// The one place where a press over there becomes an answer here: of one of the project's people to a card that is theirs too,
    /// and to any other his alone. -> what the room hears of it. Err: it cannot be told now.
    fn counts(&self, book: &mut Cards, press: &Pressed, sent: &Sent, may: bool, now: i64) -> Result<String, String> {
        let nothing = |why: &str| Ok(format!("{why} Nothing changed in Fleet."));
        let project = self.project_here();
        let card = sub_row(book, &sent.id);
        let theirs = card.contains_key(FOR) && !self.his_rooms().iter().any(|(room, _)| room.id == press.room);
        let his = self.desk.his.as_deref().filter(|his| may && !theirs && press.typed_by(his));
        if theirs && press.person_of(&project).is_none() {
            return nothing("Only people of this project answer a card here, by their own press while they are signed in.");
        }
        if !theirs && his.is_none() {
            return nothing("Only the owner of this Fleet answers its cards, by his own press while he is signed in here.");
        }
        if sent.link || sent.id.is_empty() || press.revision != sent.revision {
            return nothing("This card reads differently by now.");
        }
        // Who he is and what he is there is what the home says now.
        let again = self.pressed_there(press).map_err(|status| format!("the home does not say whether it stands there ({status})"))?;
        let who = again.as_ref().filter(|_| theirs).and_then(|again| again.person_of(&project));
        if who.is_none() && !his.is_some_and(|his| again.is_some_and(|again| again.typed_by(his))) {
            return nothing(if theirs { "The room does not show this press as a member's any more." } else { "The room does not show this press as his any more." });
        }
        if theirs && !self.line_answers(book) { return nothing("This project may no longer answer here."); }
        // Before anything is written, so that a refusal after it is only ever that the asker was not told.
        let seed = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| e.to_string())?.ok_or("this Fleet has no machine key yet")?;
        let home = self.join.host();
        let answer = match &who {
            Some(who) => book.answer_from_person(&sent.id, &press.choice, sent.rev, who, Some((home, &press.event))),
            None => book.answer_from_afar(&sent.id, &press.choice, sent.rev, home, &press.event),
        };
        let row = match answer {
            Ok(row) => row,
            Err(Refused::Unavailable(why)) => return Err(why),
            Err(Refused::Stale(..)) => return nothing("This card reads differently by now."),
            // Two pressed, here and there or both there: the second hears whose answer stands.
            Err(_) => return nothing(&book.first_answer(&sub_row(book, &sent.id)).unwrap_or_else(|| "This card does not wait for an answer from here any more.".into())),
        };
        let mut foreign = json!({"service": "room", "channel": home, "author": press.name, "remote_id": press.event, outside::MEMBER: true});
        if let Some(who) = &who { (foreign["person"], foreign["project"], foreign["home"]) = (ownerproof::person(who), json!(project), json!(home)); }
        let told = PressChat { store: &self.store, seed, who: press.name.clone(), place: home.to_owned(), key: format!("room-line-card/{}/{}", self.join.name, press.event), foreign, label: sk(&sub(&row, "verdict"), "label"), row: Mutex::default() };
        match book.deliver(&told, &sent.id) {
            Ok(_) => if let (Some(row), Some(ring)) = (told.row.into_inner().ok().flatten(), &self.ring) {
                let asker = sk(&sub_row(book, &sent.id), "asker");
                ring(&asker, &dm_room(&asker), &row, now, true);
            },
            Err(why) if press.tries < TRIES => return Err(why.text().to_owned()),
            // It is answered; his page says that its asker was not told, and sends it again.
            Err(why) => eprintln!("fleetd room line {}: {}", self.join.name, why.text()),
        }
        Ok(format!("Answered in Fleet: {}", sk(&sub(&row, "verdict"), "label")))
    }

    /// This very press as the room, asked again, shows it, with what it says of him now; None: it shows none such.
    fn pressed_there(&self, press: &Pressed) -> Result<Option<Pressed>, u16> {
        let (path, mut before) = (format!("/v1/rooms/{}/events", enc(&press.room)), None::<String>);
        for _ in 0..PAGES {
            let page = match self.home.page(&path, before.as_deref()) {
                (200, Some(page)) => page,
                (status @ 400..=499, _) if !matches!(status, 408 | 425 | 429) => return Ok(None),
                (status, _) => return Err(status),
            };
            if let Some(event) = page.events.iter().find(|e| e.id == press.event) {
                return Ok(Pressed::of(event).filter(|now| now.same(press)));
            }
            before = page.older;
            if before.is_none() { break; }
        }
        Ok(None)
    }

    /// Makes what stands there what waits here.
    fn stand(&mut self, book: &mut Cards, now: i64) -> Result<(), String> {
        let Some(mut want) = self.wanted(book) else { return Ok(()) };
        let sent = &self.state.cards.sent;
        let same = want.iter().all(|w| sent.iter().any(|s| s.id == w.id && s.over == 0 && w.is(s))) && sent.iter().all(|s| s.over > 0 || want.iter().any(|w| w.id == s.id));
        if !same || now - self.desk.rooms >= ROOMS_EVERY_S {
            // Who reads a room may have changed since the home last said so.
            if !self.look(now) { return Ok(()); }
            self.desk.rooms = now;
            self.line_answers(book);
            let Some(anew) = self.wanted(book) else { return Ok(()) };
            want = anew;
        }
        for sent in std::mem::take(&mut self.state.cards.sent) {
            let waits = want.iter().find(|w| w.id == sent.id);
            let again = Sent { at: None, over: 0, n: sent.n + 1, says: String::new(), ..sent.clone() };
            let stays = match waits {
                Some(_) if sent.over > 0 => if now - sent.over < PRESS_COMES_S { Some(sent) } else { Some(again) },
                Some(w) if sent.at.is_none() || (&w.room, &w.agent, w.link) == (&sent.room, &sent.agent, sent.link) => Some(sent),
                None if sent.at.is_none() => None,
                None if sent.over > 0 => Some(sent),
                _ if now < sent.not_before || !self.free(&sent.room, now) => Some(sent),
                _ => match self.end(&sent, waits.is_none().then(|| sub_row(book, &sent.id)), book, now) {
                    true if waits.is_some() => Some(again),
                    true => Some(Sent { over: now, ..sent }),
                    false => Some(sent),
                },
            };
            self.state.cards.sent.extend(stays);
        }
        let over = self.state.cards.sent.iter().filter(|s| s.over > 0).count().saturating_sub(OVER);
        let mut n = 0;
        self.state.cards.sent.retain(|s| s.over == 0 || { n += 1; n > over });
        for w in want {
            let at = self.state.cards.sent.iter().position(|s| s.id == w.id).unwrap_or_else(|| {
                self.state.cards.sent.push(Sent { id: w.id.clone(), ..Sent::default() });
                self.state.cards.sent.len() - 1
            });
            let sent = self.state.cards.sent[at].clone();
            if sent.over > 0 || sent.not_before > now || !self.free(&w.room, now) || w.is(&sent) {
                continue;
            }
            let said = Said {
                kind: if w.link { Kind::Message } else { Kind::Card }, body: Some(w.body.clone()), choices: (!w.link).then(|| w.choices.clone()),
                card_id: sent.at.clone(), revision: sent.at.as_ref().map(|_| sent.revision), agent_id: Some(w.agent.clone()), ..Said::default()
            };
            let next = match self.put(&w.room, &sent, said, now) {
                Ok(event) => Sent { rev: w.rev, room: w.room.clone(), agent: w.agent.clone(), link: w.link, at: sent.at.clone().or(Some(event.id)), revision: event.revision.unwrap_or(1), says: w.says, tries: 0, not_before: 0, ..sent },
                // He pressed, and that is on its way here.
                Err(409) if sent.at.is_some() => Sent { over: now, ..sent },
                Err(_) => Sent { tries: sent.tries + 1, not_before: now + back_off(sent.tries).as_secs().max(1) as i64, ..sent },
            };
            self.state.cards.sent[at] = next;
            self.save(now)?;
            if now < self.hold { break; }
        }
        self.moved = true;
        Ok(())
    }

    /// The rooms there, in the order they were opened, that he reads and otherwise only agents of ours: his direct room with one,
    /// or a private one with some.
    fn his_rooms(&self) -> Vec<(&RoomView, &Vec<String>)> {
        let (Some(his), Some(view)) = (&self.desk.his, &self.view) else { return vec![] };
        let ours = |id: &String| self.ours.seats.contains_key(id) || view.agents.iter().any(|a| a.id == *id) && !self.ours.others.contains(id);
        let alone = |only: &Vec<String>| only.iter().any(|id| id == his) && only.iter().all(|id| id == his || ours(id));
        view.rooms.iter().filter(|r| r.away.is_none() && r.meld.is_none()).filter_map(|r| Some((r, r.only.as_ref().filter(|only| alone(only))?))).collect()
    }

    /// The room there that the whole project reads: the one every project begins with, else the first; none at a home that does
    /// not say who is who, or that would ring him beside Fleet.
    fn open_room(&self) -> Option<&RoomView> {
        self.desk.his.as_ref().filter(|_| self.desk.quiet)?;
        let mut open = self.view.as_ref()?.rooms.iter().filter(|r| r.away.is_none() && r.meld.is_none() && r.only.is_none());
        let first = open.clone().next();
        open.find(|r| r.name == "general").or(first)
    }

    /// The open cards that wait for the people of this project, in its open room; and those that its agents filed for him, each
    /// in a room of his and in the form that fits it, none where he has no such room, or the setting names the project no more.
    /// None: who they are is not known now.
    fn wanted(&self, book: &Cards) -> Option<Vec<Want>> {
        let may = self.said_yes(LOOK_KEY, &self.ours.project);
        let (standing, rooms, global) = (self.standing()?, if may && self.desk.quiet { self.his_rooms() } else { vec![] }, self.store.fleet_global());
        let (open, project) = (self.open_room(), self.project_here());
        let lead = duty::project_key_from_global(global, &self.join.project).ok().flatten().and_then(|key| duty::project_lead(global, &key).ok().flatten());
        let mut want: Vec<Want> = book.book.rows.values().filter(|r| sk(r, "status") == "open" && !filed_by_owner(r)).filter_map(|row| {
            let (id, asker) = (sk(row, "id"), sk(row, "asker"));
            if let Some(room) = open.filter(|_| book.people_of(row).as_ref() == Some(&project)) {
                let of = |seat: &str| self.ours.seats.iter().find(|(_, s)| s.eq_ignore_ascii_case(seat)).map(|(id, _)| id);
                // Only who asked it there may change it there.
                let stays = self.state.cards.sent.iter().find(|s| s.id == id && s.at.is_some() && s.room == room.id).and_then(|s| self.ours.seats.get_key_value(&s.agent)).map(|(id, _)| id);
                let (agent, (body, choices)) = (stays.or_else(|| of(&asker)).or_else(|| lead.as_deref().and_then(of)).or_else(|| self.ours.seats.keys().next()), words(row, &asker));
                if let Some(agent) = agent.filter(|_| body.len() <= LONGEST) {
                    let says = crypto::sha256_hex(json!([body, choices]).to_string().as_bytes());
                    return Some(Want { id, rev: card_rev(row).unwrap_or(0), room: room.id.clone(), agent: agent.clone(), link: false, body, choices, says });
                }
            }
            back_at(row).is_none().then_some(())?;
            standing.iter().any(|(seat, lent)| lent.is_none() && seat.eq_ignore_ascii_case(&asker)).then_some(())?;
            let stands = self.state.cards.sent.iter().find(|s| s.id == id);
            // His room with the lead goes first, then the one the card is in, then one with who asks. There the asker itself
            // speaks, or else an agent that is in it.
            let (_, room, agent) = rooms.iter().filter_map(|(room, only)| {
                let of = |seat: &str| self.ours.seats.iter().find(|(id, s)| only.contains(id) && s.eq_ignore_ascii_case(seat)).map(|(id, _)| id);
                // Only who asked it there may change it there.
                let stays = stands.filter(|s| s.at.is_some() && s.room == room.id && only.contains(&s.agent)).and_then(|s| self.ours.seats.get_key_value(&s.agent));
                let agent = stays.map(|(id, _)| id).or_else(|| of(&asker)).or_else(|| self.ours.seats.keys().find(|id| only.contains(id)))?;
                let last = (lead.as_deref().and_then(of).is_none(), stands.is_none_or(|s| s.room != room.id), of(&asker).is_none());
                Some((last, room.id.clone(), agent.clone()))
            }).min_by_key(|(last, ..)| *last)?;
            let whole = answered_from_afar(row).then(|| words(row, &asker)).filter(|(body, _)| body.len() <= LONGEST);
            let (link, (body, choices)) = (whole.is_none(), whole.unwrap_or_else(|| (self.waits(&id), vec![])));
            let says = crypto::sha256_hex(json!([body, choices]).to_string().as_bytes());
            Some(Want { id, rev: card_rev(row).unwrap_or(0), room, agent, link, body, choices, says })
        }).collect();
        want.sort_by(|a, b| a.id.cmp(&b.id));
        Some(want)
    }

    /// Nothing of the card, only that it waits, and where.
    fn waits(&self, id: &str) -> String {
        let page = self.console.as_ref().and_then(|console| console());
        format!("Something waits for you in your own Fleet{}", page.map_or(".".into(), |page| format!(": {}/on-you?card={}", page.trim_end_matches('/'), enc(id))))
    }

    /// The card is over there, or moves. `row`: how it stands here, when it does not wait any more; what it was answered is said
    /// only while the room is still his. -> false: not yet.
    fn end(&mut self, sent: &Sent, row: Option<Row>, book: &Cards, now: i64) -> bool {
        // Where the whole project reads it, the room hears of a card that is still for that project, and who answered it.
        let theirs = |row: &Row| sk(row, FOR) == self.project_here() && sk(row, RIGHT) == EVERYDAY && self.open_room().is_some_and(|room| room.id == sent.room);
        let row = row.filter(|row| theirs(row) || self.his_rooms().iter().any(|(room, _)| room.id == sent.room));
        let why = match row.as_ref().map(|row| (sk(row, "status"), sk(&sub(row, "verdict"), "label"))) {
            Some((status, label)) if !sent.link && matches!(status.as_str(), "decided" | "delivered") && !label.is_empty() => match row.as_ref().filter(|row| theirs(row)) {
                Some(row) => format!("Answered in Fleet by {}: {label}", book.answered_by(&sub(row, "verdict")).unwrap_or_else(|| "the owner of this computer".into())),
                None => format!("Answered in Fleet: {label}"),
            },
            _ => "This does not wait here any more.".to_owned(),
        };
        let said = Said { body: Some(why), agent_id: Some(sent.agent.clone()), ..Said::default() };
        let ends = if sent.link { Said { kind: Kind::Edit, target: sent.at.clone(), ..said } } else { Said { kind: Kind::Card, card_id: sent.at.clone(), revision: Some(sent.revision), ..said } };
        match self.put(&sent.room, sent, ends, now) {
            // Pressed already, or gone with its room. Where one stays open all the same, a press on it changes nothing here.
            Err(400..=499) => true,
            said => said.is_ok(),
        }
    }

    /// A retry has the same id, but another card with the same words does not. The local id goes only into the hash.
    /// Err: the home's status; 0 also when it is not asked now.
    fn put(&mut self, room: &str, sent: &Sent, said: Said, now: i64) -> Result<Shown, u16> {
        if now < self.hold { return Err(0); }
        let agent = said.agent_id.clone().unwrap_or_default();
        let what = json!([self.ours.project, room, sent.id, sent.n, said]).to_string();
        let mut post = PostBody { request_id: format!("card-{}", &crypto::sha256_hex(what.as_bytes())[..32]), said, mark: None };
        let seed = fleetd_chat::agreement::load_machine_seed(&self.store).ok().flatten();
        let signed = serde_json::to_value(&post).ok().zip(seed).and_then(|(sent, seed)| roommark::sign(&seed, &self.ours.project, room, &agent, now.max(0) as u64 * 1000, sent.as_object()?).as_object().cloned());
        let mut mark = signed.unwrap_or_default();
        mark.insert("rung".into(), true.into());
        post.mark = Some(mark);
        match self.home.post(room, &post) {
            (200 | 201, Some(posted)) => { self.unsent = 0; Ok(posted.event) }
            (200 | 201, None) => Err(0),
            (status @ (0 | 401 | 408 | 425 | 426 | 429), _) => { self.not_now(status, now); Err(0) }
            (status, _) => {
                if status >= 500 { self.wait_a_while(room, status, now); }
                Err(status)
            }
        }
    }
}

fn sub_row(book: &Cards, id: &str) -> Row {
    book.book.rows.get(id).cloned().unwrap_or_default()
}

/// A card as he reads it on his own page, and its choices.
fn words(row: &Row, asker: &str) -> (String, Vec<String>) {
    let mut said = vec![sk(row, "title"), format!("{asker} asks. {}", sk(row, "context"))];
    said.extend(fleetd_infra::owner_wait::CARD_ANSWERS.iter().map(|(key, _)| (key.replace('_', " "), sk(row, key))).filter(|(_, v)| !v.is_empty()).map(|(key, v)| format!("{key}: {v}")));
    let choices: Vec<(String, String)> = options(row).iter().map(|o| (sk(o, "label").trim().to_owned(), sk(o, "consequence"))).collect();
    said.push(choices.iter().filter(|(_, then)| !then.is_empty()).map(|(label, then)| format!("{label}: {then}")).collect::<Vec<_>>().join("\n"));
    said.retain(|part| !part.trim().is_empty());
    (said.join("\n\n"), choices.into_iter().map(|(label, _)| label).collect())
}
