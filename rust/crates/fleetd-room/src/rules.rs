//! The rules themselves.

use crate::types::*;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) mod carry;
pub(crate) mod edit;
mod marks;
pub(crate) mod names;
pub(crate) mod owed;
mod quiet;
mod react;
pub(crate) mod tell;
mod thread;
mod visit;
mod vote;
pub(crate) mod words;

const PAGE: u64 = 50;
const PAGE_MAX: u64 = 200;
const BODY_MAX: usize = 64 * 1024;
/// Of an id, a choice, a request id.
const WORD_MAX: usize = 200;
/// Of an agent's or a room's own id: a work id is made of one.
const ID_MAX: usize = 100;
/// Of a name, and of a reason.
const SHORT_MAX: usize = 2 * 1024;
/// Of a name, in characters: one plain line, printed beside every message and in every row another Fleet gets.
const NAME_MAX: usize = 80;
const LIST_MAX: usize = 50;
const ATTACHMENTS_MAX: usize = 10;
/// Why a call to an agent of [`CallContext::personal`] is refused.
const PERSONAL: &str = "personal";
/// Of all attachments of a message together.
const ATTACHED_MAX: usize = 32 * 1024;

enum Stop {
    No(Refusal),
    Load(Need),
}
type Got<T> = Result<T, Stop>;

/// Not there and not for you are the same words.
fn unseen<T>() -> Got<T> {
    no(Refusal::NotFound)
}
fn no<T>(why: Refusal) -> Got<T> {
    Err(Stop::No(why))
}
fn bad<T>(why: &'static str) -> Got<T> {
    no(Refusal::Bad(why.into()))
}
fn check(ok: bool, why: &'static str) -> Got<()> {
    if ok {
        Ok(())
    } else {
        bad(why)
    }
}
fn say(answer: Answer) -> Got<Decision> {
    Ok(Decision::Say(answer))
}

impl CallContext {
    /// The one call. Same snapshot and request, same decision, wherever it runs, with the home's current admin ids and
    /// owners of its agents.
    pub fn decide(&self, snap: &Snapshot, ask: &Request) -> Decision {
        let decision = match (&snap.project, &ask.op) {
            (None, Op::Begin(setup)) => Rules {
                snap,
                ask,
                context: self,
                project: &start(setup),
            }
            .begin(setup),
            (Some(_), Op::Begin(_)) => say(Answer::Same),
            (None, Op::Pull { .. }) => say(Answer::Batch(Batch::Ended)),
            (None, _) => unseen(),
            (Some(project), _) => Rules { snap, ask, project, context: self }.run(),
        };
        let mut decision = match decision {
            Ok(decision) => decision,
            Err(Stop::No(why)) => Decision::Say(Answer::No(why)),
            Err(Stop::Load(need)) => Decision::Load(need),
        };
        if let Decision::Say(answer) = &mut decision {
            hide(snap, answer);
            if let Some(project) = &snap.project {
                visit::cover(project, &ask.caller, rows_of(answer));
                if ask.caller.sort == Sort::Fleet {
                    for row in rows_of(answer) {
                        carry::show_bound(project, &ask.caller, row);
                    }
                }
            }
        }
        decision
    }
}

/// Every row that is in this answer.
fn rows_of(answer: &mut Answer) -> Vec<&mut Entry> {
    use Refusal::{Closed, Decided, RequestConflict};
    match answer {
        Answer::Repeat(row)
        | Answer::No(RequestConflict(Some(row)) | Decided(row) | Closed(row)) => vec![row],
        Answer::Home(home) => home.cards.iter_mut().collect(),
        Answer::Page(page) | Answer::RuleBook { changes: page, .. } => {
            page.rows.iter_mut().collect()
        }
        Answer::Thread { root, answers } => answers.rows.iter_mut().chain([&mut **root]).collect(),
        Answer::Batch(Batch::Rows { rows, .. }) => rows.iter_mut().collect(),
        _ => vec![],
    }
}

/// The one place that covers words: those taken away are shown to nobody, and those that were changed only as they are
/// now, wherever their row or an edit of it turns up.
fn hide(snap: &Snapshot, answer: &mut Answer) {
    for row in rows_of(answer) {
        let Some(look) = snap.looks.get(&row.target().unwrap_or(row.n)) else {
            continue;
        };
        if look.deleted_by.is_some() {
            edit::take_words(row);
        } else if look.body.is_some() && matches!(row.said.kind, Kind::Message | Kind::Edit) {
            row.said.body = look.body.clone();
            if let Some(names) = &look.mentions {
                row.said.mentions = Some(names.clone());
            }
        }
    }
}

/// What is left of a post without what `hide` covers.
fn without_words(said: &Said) -> Said {
    Said {
        body: None,
        mentions: None,
        attachments: vec![],
        rest: Default::default(),
        ..said.clone()
    }
}

/// A project of which no row is committed yet.
fn start(setup: &Setup) -> Project {
    let rules = RuleSet {
        revision: 1,
        values: Default::default(),
    };
    Project {
        setup: setup.clone(),
        rev: 0,
        core: 0,
        rules,
        work: Default::default(),
        waiting: Default::default(),
        cards: Default::default(),
        talked: false,
        moving: None,
        given_up: Default::default(),
        calls: Default::default(),
        quiet: Default::default(),
        votes: Default::default(),
    }
}

/// The project after `entry`; none only before its first row.
pub fn fold(project: Option<Project>, entry: &Entry) -> Option<Project> {
    let change = entry.kept.change.clone();
    let mut project = change.begin.as_ref().map(start).or(project)?;
    if entry.kept.change.is_empty() {
        return Some(project);
    }
    fn set<T>(held: &mut T, new: Option<T>) {
        if let Some(new) = new {
            *held = new;
        }
    }
    set(&mut project.core, change.core);
    set(&mut project.setup.audience, change.audience);
    set(&mut project.setup.rooms, change.rooms);
    set(&mut project.setup.agents, change.agents);
    set(&mut project.setup.guests, change.guests);
    set(&mut project.rules, change.rules);
    project.talked |= change.talked;
    if change.moving_over {
        project.moving = None;
    }
    set(&mut project.moving, change.moving.map(Some));
    project.given_up.extend(change.given_up);
    for (id, waiting) in change.waiting {
        match waiting {
            Some(question) => project.waiting.insert(id, question),
            None => project.waiting.remove(&id),
        };
    }
    for (id, work) in change.work {
        match work {
            Some(open) => project.work.insert(id, open),
            None => project.work.remove(&id),
        };
    }
    for (id, card) in change.cards {
        match card {
            Some(open) => project.cards.insert(id, open),
            None => project.cards.remove(&id),
        };
    }
    for (pair, calls) in change.calls {
        match calls {
            Some(calls) => project.calls.insert(pair, calls),
            None => project.calls.remove(&pair),
        };
    }
    for (place, until) in change.quiet {
        match until {
            Some(until) => project.quiet.insert(place, until),
            None => project.quiet.remove(&place),
        };
    }
    for (id, vote) in change.votes {
        match vote {
            Some(vote) => project.votes.insert(id, vote),
            None => project.votes.remove(&id),
        };
    }
    if let Some((id, index)) = change.ballot {
        if let Some(vote) = project.votes.get_mut(&id) {
            vote.ballots.insert(entry.actor.id.clone(), index);
        }
    }
    project.rev += 1;
    Some(project)
}

/// How the message with number `n` looks after `entry`, a row that is about it: its own, or a later one about it or in its thread.
pub fn fold_message(n: u64, look: Option<Look>, entry: &Entry) -> Option<Look> {
    let (target, root) = (entry.target() == Some(n), entry.root() == Some(n));
    let held = || look.clone().unwrap_or_default();
    match entry.said.kind {
        Kind::Message if entry.n == n => carry::look(entry).or(look),
        Kind::Message if carry::look(entry).is_some_and(|own| own.deleted_by.is_some()) => look,
        Kind::Edit | Kind::Delete if target => Some(edit::fold(held(), entry)),
        Kind::React | Kind::Pin if target => Some(react::fold(held(), entry)),
        Kind::Message | Kind::Delete if root => Some(thread::fold(held(), entry)),
        _ => look,
    }
}

// ---- the words rows are found by: a home loads them, so what they are made of is told apart by its length

fn answer_word(card_id: &str) -> String {
    format!("answer/{card_id}")
}
fn accepted_word(work_id: &str) -> String {
    format!("accepted/{work_id}")
}
fn done_word(work_id: &str) -> String {
    format!("done/{work_id}")
}
/// The same agent, person or guest under the same request id. A Fleet's agents are callers of their own.
fn request_word(caller: &Caller, actor: &str, request_id: &str) -> String {
    let sort = match caller.sort {
        Sort::Person => "person",
        Sort::Guest => "guest",
        Sort::Fleet => "fleet",
        Sort::Service => "service",
    };
    format!(
        "req/{sort}/{}:{}/{}:{actor}/{request_id}",
        caller.id.len(),
        caller.id,
        actor.len()
    )
}

/// The number that an id made here begins with; none for one that came in with an older row.
pub(crate) fn number_of(id: &str) -> Option<u64> {
    let (number, _) = id.strip_prefix('e')?.split_once('-')?;
    number.parse().ok().filter(|n| *n > 0)
}
/// Where the row with this id may be found: under the number its id says, or under the id it came with from elsewhere.
fn keys_of(id: &str) -> Vec<Key> {
    let number = number_of(id).map(Key::Number);
    number
        .into_iter()
        .chain([Key::Word(carry::id_word(id))])
        .collect()
}
fn blank(words: &str) -> bool {
    words.trim().is_empty()
}
fn current(at: &CardAt, card: &Card) -> Got<()> {
    if at.revision == card.revision {
        Ok(())
    } else {
        no(Refusal::Stale(card.revision))
    }
}

/// Bounds every field a caller fills, so that a row has a largest size.
fn within_limits(said: &Said, mark: &Option<Mark>) -> Got<()> {
    let short = |word: &String| word.len() <= WORD_MAX;
    check(
        said.body.as_ref().is_none_or(|b| b.len() <= BODY_MAX),
        "too long",
    )?;
    let words = [
        &said.reply_to,
        &said.card_id,
        &said.work_id,
        &said.agent_id,
        &said.choice,
        &said.target,
        &said.sign,
        &said.meld,
    ];
    check(
        words.into_iter().flatten().all(short),
        "an id or a choice is at most 200 bytes",
    )?;
    for list in [&said.mentions, &said.choices].into_iter().flatten() {
        check(
            list.len() <= LIST_MAX && list.iter().all(short),
            "a list is at most 50 of 200 bytes each",
        )?;
    }
    let size = |object: &Mark| serde_json::to_vec(object).map_or(usize::MAX, |text| text.len());
    let attached = said
        .attachments
        .iter()
        .fold(0, |all: usize, one| all.saturating_add(size(one)));
    check(
        said.attachments.len() <= ATTACHMENTS_MAX && attached <= ATTACHED_MAX,
        "attachments are at most 10, and 32 KB together",
    )?;
    check(
        mark.as_ref().is_none_or(|m| size(m) <= SHORT_MAX),
        "a mark is at most 2 KB",
    )
}

impl Post {
    /// The words as a row keeps them.
    fn said(&self) -> Said {
        let list = |items: &Vec<String>| Some(items.clone()).filter(|l| !l.is_empty());
        let about = |kind, target, from: Speaker| Said {
            kind,
            target: Some(target),
            work_id: from.work_id,
            agent_id: from.agent_id,
            ..Said::default()
        };
        match self.clone() {
            Post::Message {
                body,
                mentions,
                reply_to,
                thread,
                attachments,
                meld,
                from,
            } => Said {
                kind: Kind::Message,
                thread,
                attachments,
                meld,
                body: Some(body),
                mentions: list(&mentions),
                reply_to,
                work_id: from.work_id,
                agent_id: from.agent_id,
                ..Said::default()
            },
            Post::Card {
                body,
                choices,
                revises,
                reply_to,
                from,
            } => Said {
                kind: Kind::Card,
                body: Some(body),
                choices: list(&choices),
                revision: revises.as_ref().map(|at| at.revision),
                card_id: revises.map(|at| at.card_id),
                reply_to,
                work_id: from.work_id,
                agent_id: from.agent_id,
                ..Said::default()
            },
            Post::Answer { card, choice, body } => Said {
                kind: Kind::Answer,
                body,
                card_id: Some(card.card_id),
                revision: Some(card.revision),
                choice: Some(choice),
                ..Said::default()
            },
            Post::Work {
                work_id,
                state,
                body,
                reply_to,
            } => Said {
                kind: Kind::Work,
                body,
                work_id: Some(work_id),
                state: Some(
                    if state == WorkState::Accepted {
                        "accepted"
                    } else {
                        "closed"
                    }
                    .to_owned(),
                ),
                reply_to,
                ..Said::default()
            },
            Post::Edit {
                target,
                body,
                mentions,
                from,
            } => Said {
                body: Some(body),
                mentions: list(&mentions),
                ..about(Kind::Edit, target, from)
            },
            Post::Delete { target, from } => about(Kind::Delete, target, from),
            Post::React {
                target,
                sign,
                on,
                from,
            } => Said {
                sign: Some(sign),
                on: Some(on),
                ..about(Kind::React, target, from)
            },
            Post::Pin { target, on, from } => Said {
                on: Some(on),
                ..about(Kind::Pin, target, from)
            },
            Post::Vote { body, choices, until } => Said {
                kind: Kind::Vote,
                body: Some(body),
                choices: Some(choices),
                rest: [("until".to_owned(), until.into())].into_iter().collect(),
                ..Said::default()
            },
            Post::Ballot { vote_id, choice } => Said {
                kind: Kind::Ballot,
                choice: Some(choice),
                rest: [("vote_id".to_owned(), vote_id.into())].into_iter().collect(),
                ..Said::default()
            },
            Post::Quiet { agent_id, until } => Said {
                kind: Kind::Quiet,
                agent_id: Some(agent_id),
                rest: [("until".to_owned(), until.into())].into_iter().collect(),
                ..Said::default()
            },
        }
    }
}

struct Rules<'a> {
    context: &'a CallContext,
    snap: &'a Snapshot,
    ask: &'a Request,
    project: &'a Project,
}

impl<'a> Rules<'a> {
    fn run(&self) -> Got<Decision> {
        match &self.ask.op {
            Op::Setup(new) => return self.set_up(new),
            Op::Agents(own) => return self.own_agents(own),
            Op::EndOldWork => return self.end_old_work(),
            _ => {}
        }
        let room = match &self.ask.op {
            Op::Page { room, .. } | Op::Pull { room, .. } => {
                // All rooms at once: a page is a Fleet's to read, a line also a person's.
                let line = matches!(self.ask.op, Op::Pull { .. });
                let whole = match self.ask.caller.sort {
                    Sort::Fleet => true,
                    Sort::Person => line,
                    Sort::Guest | Sort::Service => false,
                };
                if room.is_none() && !whole {
                    return self.shut_out();
                }
                room.as_deref()
            }
            Op::Post { room, .. }
            | Op::Thread { room, .. }
            | Op::Read { room, .. }
            | Op::Signal { room, .. } => Some(room.as_str()),
            _ => None,
        };
        let Some(role) = self.role(room) else {
            return self.shut_out();
        };
        // While a move comes in, only the move writes.
        if self.project.moving.is_some()
            && matches!(self.ask.op, Op::Post { .. } | Op::SetRule { .. })
        {
            return bad("this project is taking in a move");
        }
        if role == Role::Service && !matches!(self.ask.op, Op::Post { .. }) {
            return self.shut_out();
        }
        match &self.ask.op {
            // The project's rules are not in the rooms a visitor was let into.
            Op::RuleBook(_) | Op::SetRule { .. } if self.ask.caller.visit.is_some() => unseen(),
            Op::Move(step) => self.take_move(role, step),
            Op::Home => self.home(),
            Op::Page { room, feed, page } => {
                let scope = match room {
                    Some(room) if *feed => Scope::Feed(room.clone()),
                    _ => self.scope(room),
                };
                say(Answer::Page(self.page(scope, page)?))
            }
            Op::Thread { room, root, page } => thread::read(self, room, root, page),
            Op::Pull { room, after } => self.pull(self.scope(room), *after),
            Op::RuleBook(page) => {
                let changes = self.page(Scope::Rules, page)?;
                say(Answer::RuleBook {
                    rules: self.project.rules.clone(),
                    changes,
                })
            }
            Op::Read { up_to, .. } => marks::read(self, *up_to),
            Op::Signal { room, what } => marks::signal(self, role, room, *what),
            // A viewer reads.
            Op::Post { .. } | Op::SetRule { .. } if role == Role::Viewer => unseen(),
            Op::Post {
                room,
                request_id,
                post,
                mark,
            } => {
                self.may_decide()?;
                self.post(role, room, request_id, post, mark)
            }
            Op::SetRule {
                request_id,
                rule,
                value,
                reason,
            } => {
                self.may_decide()?;
                self.set_rule(role, request_id, rule, value, reason)
            }
            Op::Begin(_) | Op::Setup(_) | Op::Agents(_) | Op::EndOldWork => unseen(),
        }
    }

    // ---- who may do what

    fn shut_out(&self) -> Got<Decision> {
        match self.ask.op {
            Op::Pull { .. } => say(Answer::Batch(Batch::Ended)),
            _ => unseen(),
        }
    }

    /// The caller's place in the project now, and in this room; none when he has none. What a guest is elsewhere does not
    /// count: he is never a member.
    fn role(&self, room: Option<&str>) -> Option<Role> {
        let (setup, me, now) = (&self.project.setup, &self.ask.caller.id, self.ask.now);
        if !visit::runs(&self.ask.caller.visit, now) {
            return None;
        }
        let team = &setup.audience;
        let role = match self.ask.caller.sort {
            Sort::Person if team.owners.contains(me) => Role::Owner,
            Sort::Person if team.members.contains(me) => Role::Member,
            Sort::Person if team.viewers.contains(me) => Role::Viewer,
            Sort::Guest if setup.guests.list.contains_key(me) => Role::Guest,
            Sort::Fleet if setup.agents.list.iter().any(|a| a.fleet_id == *me && visit::runs(&a.visit, now)) => Role::Fleet,
            // The home says who is one.
            Sort::Service => Role::Service,
            _ => return None,
        };
        let here = |id| setup.rooms.list.iter().any(|r| r.id == id && self.reads(r));
        room.is_none_or(here).then_some(role)
    }

    fn reads(&self, room: &Room) -> bool {
        // Nothing of a move shows before its last part.
        let moving = self.project.moving.as_ref();
        if moving.is_some_and(|m| m.rooms.iter().any(|r| r.id == room.id)) {
            return false;
        }
        let caller = &self.ask.caller;
        caller.visit.as_ref().is_none_or(|visit| visit.has(&room.id))
            && reads(&self.project.setup, room, caller.sort, &caller.id, self.ask.now)
    }

    /// The number of the last row the caller has no place in: of one who belongs here none, of a visitor the last before it came.
    fn came(&self) -> u64 {
        self.ask.caller.visit.as_ref().map_or(0, |visit| visit.after)
    }

    fn scope(&self, room: &Option<String>) -> Scope {
        let all = || {
            self.project
                .setup
                .rooms
                .list
                .iter()
                .filter(|r| self.reads(r))
                .map(|r| r.id.clone())
                .collect()
        };
        room.clone()
            .map_or_else(|| Scope::Rooms(all()), Scope::Room)
    }

    /// A home whose project was already decided under newer rules than these reads on and decides nothing.
    fn may_decide(&self) -> Got<()> {
        if self.project.core <= CORE {
            Ok(())
        } else {
            no(Refusal::NewerRules)
        }
    }

    // ---- what the home is asked to load

    fn want(&self, keys: &[Key]) -> Got<()> {
        let keys: Vec<Key> = keys
            .iter()
            .filter(|k| !self.snap.found.contains_key(*k))
            .cloned()
            .collect();
        if keys.is_empty() {
            Ok(())
        } else {
            Err(Stop::Load(Need { keys, range: None }))
        }
    }
    fn found(&self, key: &Key) -> Option<&'a Entry> {
        self.snap.found.get(key)?.as_ref()
    }
    /// The loaded row of this id in this room; the id may have come in with it, and then says no number. An older one than a
    /// visitor is there for it only while it owes an answer to it.
    fn message(&self, id: &str, room: Option<&str>) -> Option<&'a Entry> {
        let owed = || self.project.work.values().any(|w| w.fleet_id == self.ask.caller.id && w.message == id);
        let here = |row: &&Entry| row.id == id && row.room_id.as_deref() == room && (row.n > self.came() || owed());
        keys_of(id)
            .iter()
            .filter_map(|key| self.found(key))
            .find(here)
    }
    fn word(&self, key: String) -> Option<&'a Entry> {
        self.found(&Key::Word(key))
    }
    fn rows(&self, range: Range) -> Got<&'a [Entry]> {
        match &self.snap.rows {
            Some(rows) => Ok(rows),
            None => Err(Stop::Load(Need {
                keys: vec![],
                range: Some(range),
            })),
        }
    }

    // ---- reads

    /// The newest row a reader may stand at. While a move comes in that is the row before its first: its rows are hidden
    /// until the last part, and whoever had gone past them would never see them.
    fn head(&self) -> u64 {
        let moving = self.project.moving.as_ref();
        moving.map_or(self.snap.head, |moving| moving.from - 1)
    }

    fn home(&self) -> Got<Decision> {
        let (setup, me) = (&self.project.setup, &self.ask.caller);
        let rooms: Vec<Room> = setup
            .rooms
            .list
            .iter()
            .filter(|r| self.reads(r))
            .cloned()
            .collect();
        let mine = |c: &&Card| c.n > self.came() && rooms.iter().any(|r| r.id == c.room_id);
        let cards: Vec<Key> = self
            .project
            .cards
            .values()
            .filter(mine)
            .map(|c| Key::Number(c.n))
            .collect();
        self.want(&cards)?;
        let mut cards: Vec<Entry> = cards
            .iter()
            .filter_map(|k| self.found(k))
            .cloned()
            .collect();
        cards.sort_by_key(|c| c.n);
        // A Fleet starts before the oldest work it still owes, not at the newest row.
        let owed = self
            .project
            .work
            .values()
            .filter(|w| me.sort == Sort::Fleet && w.fleet_id == me.id)
            .map(|w| w.n)
            .min();
        let quiet = quiet::standing(self, &rooms);
        // A visitor hears of who is in its rooms; one whose time is over is in no list.
        let mut agents = setup.agents.list.clone();
        agents.retain(|a| {
            visit::runs(&a.visit, self.ask.now)
                && (me.visit.is_none() || rooms.iter().any(|r| visit::stands(a, r, self.ask.now)))
        });
        let calls = setup.calls_for(&agents);
        say(Answer::Home(Box::new(Home {
            call_ends_after_hours: Some(self.project.rules.call_ends_after_hours()),
            id: setup.id.clone(),
            team_id: setup.audience.team_id.clone(),
            name: setup.name.clone(),
            votes: vote::standing(self, &rooms),
            rooms,
            agents,
            calls,
            cards,
            quiet,
            head: self.head(),
            start: owed.map_or(self.head(), |n| n - 1),
        })))
    }

    fn page(&self, scope: Scope, page: &Page) -> Got<Rows> {
        let limit = page.limit.unwrap_or(PAGE);
        check((1..=PAGE_MAX).contains(&limit), "limit is 1 to 200")?;
        let Turn { before, head } = page.from.unwrap_or(Turn {
            before: self.head() + 1,
            head: self.head(),
        });
        let rows = self.rows(Range {
            scope,
            after: self.came(),
            before,
            limit: limit + 1,
            back: true,
        })?;
        let mut rows = rows.iter();
        let mut rows_here: Vec<Entry> = rows.by_ref().take(limit as usize).cloned().collect();
        rows_here.reverse();
        Ok(Rows {
            looks: self.looks(&rows_here),
            rows: rows_here,
            more: rows.next().is_some(),
            head,
        })
    }

    fn looks(&self, rows: &[Entry]) -> BTreeMap<u64, Look> {
        rows.iter()
            .filter_map(|row| Some((row.n, self.snap.looks.get(&row.n)?.clone())))
            .collect()
    }

    /// What an open line gets next. The right to read was asked again just now, on the same snapshot as the rows.
    fn pull(&self, scope: Scope, after: u64) -> Got<Decision> {
        if after < self.snap.floor || after > self.head() {
            return say(Answer::Batch(Batch::Resync));
        }
        let rows = self.rows(Range {
            scope,
            after: after.max(self.came()),
            before: self.head() + 1,
            limit: PAGE,
            back: false,
        })?;
        let more = rows.len() as u64 == PAGE;
        // With nothing left the line stands at the head, so that a quiet room's place does not grow old.
        let after = rows.last().filter(|_| more).map_or(self.head(), |r| r.n);
        say(Answer::Batch(Batch::Rows {
            rows: rows.to_vec(),
            looks: self.looks(rows),
            after,
            more,
        }))
    }

    // ---- writes

    /// The one place a row is made: its number, its id, who says it, under which rules and which audience.
    fn row(&self, room: Option<&str>, said: Said) -> Entry {
        let (project, caller, n) = (self.project, &self.ask.caller, self.snap.head + 1);
        // Another Fleet's post gets the agent that speaks; the home's own acts are its owner's.
        let sort = match caller.sort {
            Sort::Guest => ActorSort::Guest,
            Sort::Service => ActorSort::Service,
            Sort::Fleet => ActorSort::Fleet,
            Sort::Person => ActorSort::Person,
        };
        let mut entry = Entry {
            n,
            id: format!("e{n}-{}", self.ask.fresh),
            project_id: project.setup.id.clone(),
            room_id: room.map(str::to_owned),
            actor: Actor {
                id: caller.id.clone(),
                name: caller.name.clone(),
                sort,
            },
            origin: Origin {
                by: caller.by,
                via: caller.via.clone(),
                caller: caller.caller.clone(),
            },
            at: self.ask.now,
            decided_by: DecidedBy {
                core: project.core.max(BASE_CORE),
                rules: project.rules.revision,
            },
            said,
            adds: Adds::default(),
            kept: Kept::default(),
            rest: Default::default(),
        };
        entry.kept.change.talked = room.is_some_and(|r| !r.is_empty()) && !project.talked;
        // The first row under newer rules marks the project, so that an older home stops deciding.
        entry.kept.change.core = (project.core < BASE_CORE).then_some(BASE_CORE);
        entry
    }

    fn write(&self, entry: Entry) -> Got<Decision> {
        let project = if entry.kept.change.is_empty() {
            None
        } else {
            fold(self.snap.project.clone(), &entry)
        };
        let rev = self.snap.project.as_ref().map_or(0, |p| p.rev);
        let mut looks = vec![];
        for n in entry.touches() {
            let held = self.snap.looks.get(&n);
            let look = fold_message(n, held.cloned(), &entry);
            looks.extend(look.filter(|look| Some(look) != held).map(|look| (n, look)));
        }
        let tell = tell::tell(self, &entry)?;
        Ok(Decision::Write(Box::new(Commit {
            head: self.snap.head,
            rev,
            entry,
            tell,
            project,
            looks,
            moved: None,
        })))
    }

    /// Whether what this row said stands no more: it was taken away, or other words stand in its place.
    fn words_gone(&self, row: &Entry) -> bool {
        let look = self.snap.looks.get(&row.target().unwrap_or(row.n));
        let other = |look: &Look| look.body.is_some() && look.body != row.said.body;
        matches!(row.said.kind, Kind::Message | Kind::Edit)
            && look.is_some_and(|look| look.deleted_by.is_some() || other(look))
    }

    /// Seen before? Asked ahead of every rule but the right to read: the same caller, project and request id is the same
    /// row for good, whatever has changed since. Else `entry` carries the request from here on.
    fn once(
        &self,
        entry: &mut Entry,
        request_id: &str,
        more: Vec<Key>,
        same: impl Fn(&Entry) -> bool,
    ) -> Got<Option<Decision>> {
        check(
            (1..=WORD_MAX).contains(&request_id.len()),
            "request_id is 1 to 200 bytes",
        )?;
        let word = request_word(&self.ask.caller, &entry.actor.id, request_id);
        let key = Key::Word(word.clone());
        // A send from before a move: the old home knew who and which request id, so that names the row.
        let was = Key::Word(carry::was_word(
            &entry.actor.sort,
            &entry.actor.id,
            request_id,
        ));
        self.want(&[vec![key.clone(), was.clone()], more].concat())?;
        let Some(first) = self.found(&key).or(self.found(&was)) else {
            entry.kept.request_id = Some(request_id.to_owned());
            entry.kept.words.push(word);
            return Ok(None);
        };
        let here = first.room_id == entry.room_id;
        // Where the first words were taken away or changed since, nobody can compare them: who sent it says it is the same.
        let by_him = (&first.actor.sort, &first.actor.id, &first.origin)
            == (&entry.actor.sort, &entry.actor.id, &entry.origin);
        let said_again = by_him
            && self.words_gone(first)
            && without_words(&first.said) == without_words(&entry.said);
        // The old home kept no more of an edited message than its last words.
        let edited = |look: &Look| look.edited_at.is_some() || look.deleted_by.is_some();
        let same = if first.kept.carried.is_some() {
            first.said.body == entry.said.body || self.snap.looks.get(&first.n).is_some_and(edited)
        } else {
            said_again || same(first)
        };
        if here && same {
            return say(Answer::Repeat(Box::new(first.clone()))).map(Some);
        }
        // He may not read the other room the first one went to.
        let there = first.room_id.as_deref();
        let may_see = here
            || there.map_or(self.ask.caller.sort != Sort::Guest, |r| {
                self.role(Some(r)).is_some()
            });
        no(Refusal::RequestConflict(
            may_see.then(|| Box::new(first.clone())),
        ))
    }

    fn post(
        &self,
        role: Role,
        room: &str,
        request_id: &str,
        post: &Post,
        mark: &Option<Mark>,
    ) -> Got<Decision> {
        let decides = crate::people::may_answer(role);
        // An agent and a guest see a card and cannot decide it. Work is a Fleet's to speak of.
        match post {
            Post::Vote { .. } | Post::Ballot { .. } if !decides || !by_hand(&self.ask.caller) => return unseen(),
            Post::Answer { .. } | Post::Quiet { .. } if !decides => return unseen(),
            Post::Work { .. } if role != Role::Fleet => return unseen(),
            Post::Message { .. } | Post::Edit { .. } | Post::Delete { .. } => {}
            _ if role == Role::Service => return unseen(),
            _ => {}
        }
        visit::refuse(self, post)?;
        let said = post.said();
        if said.work_id.is_some() && role != Role::Fleet {
            return unseen();
        }
        let about = [&said.reply_to, &said.target].into_iter().flatten();
        let mut keys: Vec<Key> = about.flat_map(|id| keys_of(id)).collect();
        keys.extend(said.card_id.iter().flat_map(|id| {
            keys_of(id)
                .into_iter()
                .chain([Key::Word(answer_word(id))])
        }));
        keys.extend(
            said.work_id
                .iter()
                .flat_map(|id| [Key::Word(done_word(id)), Key::Word(accepted_word(id))]),
        );

        let mut entry = self.row(Some(room), said.clone());
        entry.adds.member = decides;
        let mut open = None;
        if role == Role::Fleet {
            self.want(&keys)?;
            let (agent, work) = self.speaker(room, &said)?;
            open = work;
            entry.actor = Actor {
                id: agent.id.clone(),
                name: agent.name.clone(),
                sort: ActorSort::Agent,
            };
            (entry.adds.runs_on, entry.adds.paid_by) =
                (agent.runs_on.clone(), agent.paid_by.clone());
        }
        if let Some(repeat) = self.once(&mut entry, request_id, keys, |first| first.said == said)? {
            return Ok(repeat);
        }
        quiet::refuse_new(self, room, post, open.is_some(), &entry.actor)?;
        within_limits(&said, mark)?;
        entry.adds.mark = mark.clone();
        if let Some(target) = self.relate(&mut entry)? {
            match post {
                Post::Edit { .. } | Post::Delete { .. } => {
                    edit::decide(self, role, post, target, &mut entry)?
                }
                _ => react::decide(self, role, post, target.n)?,
            }
        }
        match post {
            // Decided with their target.
            Post::Edit { .. } | Post::Delete { .. } | Post::React { .. } | Post::Pin { .. } => {}
            Post::Vote { body, choices, until } => vote::open(self, room, body, choices, *until, &mut entry)?,
            Post::Ballot { vote_id, choice } => vote::cast(self, room, vote_id, choice, &mut entry)?,
            Post::Quiet { agent_id, until } => quiet::decide(self, room, agent_id, *until, &mut entry)?,
            Post::Message {
                body,
                mentions,
                reply_to,
                attachments,
                ..
            } => {
                check(!blank(body) || !attachments.is_empty(), "an empty message")?;
                // Its parties call each other in the meld; a turn shown here is no call, and counts in no circle.
                check(said.meld.is_none() || mentions.is_empty(), "a turn of a meld calls nobody")?;
                let heard = thread::speaks_to(self, role, &entry);
                let calls = heard.as_ref().map_or(&mentions[..], std::slice::from_ref);
                self.call_agents(role, calls, room, open.map(|(_, work)| work), &mut entry);
                // The reply ends the work, in the same commit.
                if let Some((id, work)) = open {
                    let answers = reply_to.as_ref() == Some(&work.message);
                    check(
                        answers,
                        "a reply to work answers the message that asked for it",
                    )?;
                    end_work(id, work, &mut entry);
                    self.tell_back(work, &mut entry);
                }
            }
            Post::Work {
                work_id,
                state,
                body,
                ..
            } => match (state, open) {
                (_, None) => {
                    let done = self.word(done_word(work_id));
                    return done
                        .map_or_else(unseen, |row| no(Refusal::Closed(Box::new(row.clone()))));
                }
                (WorkState::Accepted, Some((_, work))) if work.accepted => {
                    let first = self.word(accepted_word(work_id));
                    return first
                        .map_or_else(unseen, |row| say(Answer::Repeat(Box::new(row.clone()))));
                }
                (WorkState::Accepted, Some((id, work))) => {
                    let item = WorkItem::Accepted {
                        id: id.clone(),
                        agent_id: work.agent_id.clone(),
                    };
                    entry.adds.work.push(item);
                    entry.kept.change.work.insert(
                        id.clone(),
                        Some(Work {
                            accepted: true,
                            at: entry.at,
                            ..work.clone()
                        }),
                    );
                    entry.kept.words.push(accepted_word(id));
                }
                (WorkState::Closed, Some((id, work))) => {
                    check(
                        !blank(body.as_deref().unwrap_or("")),
                        "say why nothing is owed",
                    )?;
                    end_work(id, work, &mut entry);
                    self.tell_back(work, &mut entry);
                }
            },
            Post::Card {
                body,
                choices,
                revises,
                ..
            } => {
                let ends = revises.is_some() && choices.is_empty();
                let whole = role != Role::Guest && (ends || (2..=10).contains(&choices.len())) && !blank(body);
                check(whole, "a card has words and 2 to 10 choices")?;
                let me = &self.ask.caller;
                let asker = Asker {
                    sort: me.sort,
                    id: me.id.clone(),
                    actor: entry.actor.id.clone(),
                };
                let (id, revision) = match revises {
                    None => (entry.id.clone(), 1),
                    Some(at) => {
                        let old = self.open_card(room, &at.card_id)?;
                        if old.asker != asker {
                            return unseen();
                        }
                        current(at, old)?;
                        (at.card_id.clone(), old.revision + 1)
                    }
                };
                (entry.adds.card_id, entry.adds.revision) = (Some(id.clone()), Some(revision));
                let card = Card {
                    n: entry.n,
                    room_id: room.to_owned(),
                    revision,
                    choices: choices.clone(),
                    asker,
                };
                if ends {
                    end_card(&id, &mut entry);
                    entry.adds.cards.push(id);
                } else {
                    entry.kept.change.cards.insert(id, Some(card));
                }
            }
            Post::Answer {
                card: at, choice, ..
            } => {
                let card = self.open_card(room, &at.card_id)?;
                current(at, card)?;
                check(card.choices.contains(choice), "not one of the choices")?;
                end_card(&at.card_id, &mut entry);
                self.person_spoke(room, &mut entry);
                // The agent that asked is owed the answer as it is owed a mention: once, also when its Fleet was away.
                if card.asker.sort == Sort::Fleet {
                    queue_work(&card.asker.actor, &card.asker.id, room, 0, vec![], &mut entry);
                }
            }
        }
        self.write(entry)
    }

    /// What the row speaks of is of its own room, and one that is in a thread takes what is about it along. Gives the message
    /// it is about.
    fn relate(&self, entry: &mut Entry) -> Got<Option<&'a Entry>> {
        let room = entry.room_id.clone();
        let find = |id: &Option<String>, why| match id {
            None => Ok(None),
            Some(id) => self
                .message(id, room.as_deref())
                .map_or_else(|| bad(why), |row| Ok(Some(row))),
        };
        let answers = find(&entry.said.reply_to, "reply_to is not in this room")?;
        let target = find(&entry.said.target, "target is not in this room")?;
        if let Some(target) = target {
            check(target.said.kind == Kind::Message, "target is not a message")?;
            let look = self.snap.looks.get(&target.n);
            check(
                look.is_none_or(|look| look.deleted_by.is_none()),
                "this message was taken away",
            )?;
        }
        let root = answers
            .or(target)
            .and_then(|row| match (&row.adds.root, row.root()) {
                (Some(id), Some(n)) => Some((id.clone(), n)),
                _ => entry.said.thread.then(|| (row.id.clone(), row.n)),
            });
        check(
            !entry.said.thread || root.is_some(),
            "thread: say with reply_to what it answers",
        )?;
        // An id that came in does not say its number, so the row keeps it.
        let mut says = |id: &String, n| {
            if number_of(id) != Some(n) {
                entry.kept.numbers.insert(id.clone(), n);
            }
        };
        if let Some(target) = target {
            says(&target.id, target.n);
        }
        if let Some((id, n)) = root.filter(|_| entry.said.kind == Kind::Message || target.is_some())
        {
            self.want(&[Key::Number(n)])?;
            says(&id, n);
            entry.adds.root = Some(id);
        }
        Ok(target)
    }

    /// The card while it waits for its answer. One answer stands; whoever comes later is shown it.
    fn open_card(&self, room: &str, id: &str) -> Got<&'a Card> {
        if let Some(over) = self.word(answer_word(id)) {
            let row = Box::new(over.clone());
            return match &over.room_id {
                None if self
                    .message(id, Some(room))
                    .is_some_and(|c| c.said.kind == Kind::Card) =>
                {
                    no(Refusal::Closed(row))
                }
                Some(there) if there == room => no(Refusal::Decided(row)),
                _ => unseen(),
            };
        }
        self.project
            .cards
            .get(id)
            .filter(|c| c.room_id == room)
            .map_or_else(unseen, Ok)
    }

    /// Which agent of this Fleet speaks, and the work it speaks of while that is open.
    fn speaker(&self, room: &str, said: &Said) -> Got<(&'a Agent, Option<(&'a String, &'a Work)>)> {
        let me = &self.ask.caller.id;
        let mut mine = self
            .project
            .setup
            .agents
            .list
            .iter()
            .filter(|a| a.fleet_id == *me && self.in_room(room, &a.id));
        let (mut named, mut open) = (said.agent_id.as_deref(), None);
        if let Some(id) = &said.work_id {
            open = self
                .project
                .work
                .get_key_value(id)
                .filter(|(_, w)| w.room_id == room);
            named = match (open, self.word(done_word(id))) {
                (Some((_, work)), _) if work.accepted && work.fleet_id != *me => {
                    return no(Refusal::Taken(work.fleet_id.clone()));
                }
                (Some((_, work)), _) => Some(&work.agent_id),
                (None, Some(done)) if done.room_id.as_deref().is_none_or(|r| r == room) => {
                    done.adds.work.iter().find_map(|item| ended(item, id))
                }
                _ => None,
            };
            if named.is_none() {
                return unseen();
            }
        }
        let agent = match named {
            Some(id) => mine.find(|a| a.id == id).map_or_else(unseen, Ok)?,
            None => match (mine.next(), mine.next()) {
                (Some(only), None) => only,
                _ => return bad("agent_id: which of your agents says this"),
            },
        };
        Ok((agent, open))
    }

    fn in_room(&self, room: &str, id: &str) -> bool {
        let setup = &self.project.setup;
        let agent = setup.agents.list.iter().find(|a| a.id == id);
        let here = |r: &Room| agent.map_or_else(|| is_in(r, id), |a| visit::stands(a, r, self.ask.now));
        setup.rooms.list.iter().any(|r| r.id == room && here(r))
    }

    fn may_call(&self, role: Role) -> bool {
        let id = &self.ask.caller.id;
        crate::people::may_call(self.project.rules.value(&WHO_MAY_CALL), role, self.context.admins.contains(id), id)
    }

    /// A personal agent, and neither its owner nor an agent of his calls it.
    fn anothers(&self, agent: &Agent, speaker: &str) -> bool {
        let CallContext { agent_owners, personal, .. } = self.context;
        personal.contains(&agent.id)
            && agent_owners.get(&agent.id).is_none_or(|owner| match self.ask.caller.sort {
                Sort::Person => *owner != self.ask.caller.id,
                _ => agent_owners.get(speaker) != Some(owner),
            })
    }

    /// Reserve only an otherwise accepted call. The same commit advances both buckets, so
    /// changing the limit or period doesn't buy another allowance. A retry reuses the row.
    fn count_other(&self, agent: &Agent, entry: &mut Entry) -> Result<(), Option<u64>> {
        let value = self.project.rules.value(&OTHER_CALLS);
        let caller = &self.ask.caller;
        if value == OTHER_CALLS.default || (caller.sort == Sort::Person
            && self.context.agent_owners.get(&agent.id) == Some(&caller.id)) {
            return Ok(());
        }
        let (period, limit) = ceiling(value).ok_or(None)?;
        const DAY: u64 = 24 * HOUR_MS;
        let now = self.ask.now;
        let day = now / DAY;
        // 1970-01-01 was Thursday. A backwards clock never reopens a spent bucket.
        let tomorrow = (day + 1).saturating_mul(DAY);
        let monday = (day + 7 - (day + 3) % 7).saturating_mul(DAY);
        let key = format!("other:{}", agent.id);
        let mut counts = self.project.calls.get(&key).cloned().unwrap_or_else(|| vec![(0, tomorrow), (0, monday)]);
        let [daily, weekly] = counts.as_mut_slice() else { return Err(None) };
        if now >= daily.1 { *daily = (0, tomorrow); }
        if now >= weekly.1 { *weekly = (0, monday); }
        let (used, reset) = if period == "day" { *daily } else { *weekly };
        if used >= u64::from(limit) { return Err(Some(reset)); }
        daily.0 = daily.0.saturating_add(1);
        weekly.0 = weekly.0.saturating_add(1);
        entry.kept.change.calls.insert(key, Some(counts));
        Ok(())
    }

    /// A mention of an agent that is in the room is a piece of work it owes, or, when a rule of the project does not let
    /// the caller, a plain message that says so. `open` is the work the caller speaks of. How often agents call one another
    /// is counted twice, and the greater counts: along the work each owes, and between the same two, so that it also ends
    /// when one of them begins again without owing anything.
    fn call_agents(
        &self,
        role: Role,
        mentions: &[String],
        room: &str,
        open: Option<&Work>,
        entry: &mut Entry,
    ) {
        let rules = &self.project.rules;
        let speaker = entry.actor.id.clone();
        let now = self.ask.now;
        let lately = |calls: &Vec<(u64, u64)>| -> Vec<(u64, u64)> {
            let young = calls.iter().filter(|(_, at)| now < at + HOUR_MS);
            young.copied().collect()
        };
        let held: BTreeMap<&String, Vec<(u64, u64)>> =
            self.project.calls.iter().filter(|(key, _)| !key.starts_with("other:"))
                .map(|(pair, calls)| (pair, lately(calls))).collect();
        // An agent that does not name its work is taken to speak of the newest an agent asked of it here within the hour.
        let owed = self.project.work.values().filter(|w| {
            w.agent_id == speaker
                && w.room_id == room
                && held.values().flatten().any(|(n, _)| *n == w.n)
        });
        let chain = open.or(owed.max_by_key(|w| w.n)).map_or(0, |w| w.steps);
        let limit: u32 = rules.value(&AGENT_CALLS_IN_A_ROW).parse().unwrap_or(0);
        let may_call = self.may_call(role);
        if may_call && role != Role::Fleet {
            self.person_spoke(room, entry);
        }
        for agent in &self.project.setup.agents.list {
            if !mentions.contains(&agent.id)
                || agent.id == speaker
                || !self.in_room(room, &agent.id)
            {
                continue;
            }
            let pair = pair_of(room, &speaker, &agent.id);
            let mut calls = held.get(&pair).cloned().unwrap_or_default();
            let steps = match role {
                Role::Fleet => 1 + chain.max(calls.len() as u32),
                _ => 0,
            };
            let ruled = |rule: &Rule, until| (rule.name, Some(rules.value(rule).to_owned()), until);
            let against = if !may_call {
                // A refusal can reach guests. Do not publish the list of people in it.
                if rules.value(&WHO_MAY_CALL).starts_with("named:") {
                    Some((WHO_MAY_CALL.name, Some("named".into()), None))
                } else {
                    Some(ruled(&WHO_MAY_CALL, None))
                }
            } else if visit::may_not_call(self, agent) {
                Some((visit::RULE, None, None))
            } else if self.anothers(agent, &speaker) {
                Some((PERSONAL, None, None))
            } else if let Some(until) = quiet::until(self, room, &agent.id) {
                Some((quiet::RULE, None, Some(until)))
            } else if steps > limit {
                // One more may go when so many are over an hour old that it is one of `limit` again.
                let last = calls.len().checked_sub(limit as usize).and_then(|i| calls.get(i));
                let from = if chain >= limit { Some(now) } else { last.map(|(_, at)| *at) };
                Some(ruled(&AGENT_CALLS_IN_A_ROW, from.filter(|_| limit > 0).map(|at| at + HOUR_MS)))
            } else if let Err(until) = self.count_other(agent, entry) {
                Some(ruled(&OTHER_CALLS, until))
            } else {
                None
            };
            if let Some((rule, value, until)) = against {
                entry.adds.work.push(WorkItem::Refused {
                    agent_id: agent.id.clone(),
                    rule: rule.to_owned(),
                    revision: rules.revision,
                    name: Some(agent.name.clone()),
                    value,
                    until,
                });
                continue;
            }
            let mut back = open.map_or_else(Vec::new, |work| work.back.clone());
            if role == Role::Fleet && back.last() == Some(&agent.id) {
                back.pop();
            } else if role == Role::Fleet {
                back.push(speaker.clone());
            }
            queue_work(&agent.id, &agent.fleet_id, room, steps, back, entry);
            if role == Role::Fleet {
                calls.push((entry.n, now));
                entry.kept.change.calls.insert(pair, Some(calls));
            }
        }
        if !entry.kept.change.calls.is_empty() && role == Role::Fleet {
            for (pair, _) in held.iter().filter(|(_, calls)| calls.is_empty()) {
                entry.kept.change.calls.entry((*pair).clone()).or_insert(None);
            }
        }
    }

    /// What an agent asked for comes back to it, though the answer names nobody: a piece of work for the nearest that waits.
    /// An answer that asks somebody further is none yet, and theirs comes back the same way. It is no call, so the rules for
    /// calls do not hold it up; each return takes one off `back` and adds none, so it ends by itself. An agent that reads its
    /// answers itself is only told of it, and who waits for that agent gets it now: nothing of its own would bring it on.
    fn tell_back(&self, work: &Work, entry: &mut Entry) {
        // Where a rule refused a call, agents have come to rest until a person speaks; a mute or an agent of somebody else's is
        // no such rest.
        let on = |item: &WorkItem| match item {
            WorkItem::Queued { .. } => true,
            WorkItem::Refused { rule, .. } => rule != quiet::RULE && rule != PERSONAL,
            _ => false,
        };
        if entry.adds.work.iter().any(on) {
            return;
        }
        let mut back = work.back.clone();
        while let Some(id) = back.pop() {
            let agent = self.project.setup.agents.list.iter().find(|a| a.id == id && id != work.agent_id);
            if let Some(agent) = agent.filter(|a| self.in_room(&work.room_id, &a.id)) {
                if agent.reads_answers {
                    entry.adds.work.push(WorkItem::Told { agent_id: agent.id.clone() });
                    continue;
                }
                queue_work(&agent.id, &agent.fleet_id, &work.room_id, work.steps, back, entry);
                return;
            }
        }
    }

    /// What nobody answered in the project's time is over, with a row in its room. It is no answer: nobody is called or
    /// told by it, and what comes later is a message as any other.
    fn end_old_work(&self) -> Got<Decision> {
        let hours = u64::from(self.project.rules.call_ends_after_hours());
        if hours == 0 || self.project.moving.is_some() {
            return say(Answer::Same);
        }
        self.may_decide()?;
        let mut open: Vec<(&String, &Work)> = self.project.work.iter().collect();
        open.sort_by_key(|(_, work)| work.n);
        // The row says when, for work from before its time stood with it. The oldest first: when none of these is over, none is.
        let unsaid = open.iter().filter(|(_, work)| work.at == 0).take(LIST_MAX);
        let rows: Vec<Key> = unsaid.map(|(_, work)| Key::Number(work.n)).collect();
        self.want(&rows)?;
        let over = |work: &Work| {
            let asked = match work.at {
                0 if rows.contains(&Key::Number(work.n)) => self.found(&Key::Number(work.n)).map_or(0, |row| row.at),
                0 => return false,
                at => at,
            };
            asked.saturating_add(hours * HOUR_MS) <= self.ask.now
        };
        let old: Vec<(&String, &Work)> = open.into_iter().filter(|(_, work)| over(work)).collect();
        let Some((_, first)) = old.first() else {
            return say(Answer::Same);
        };
        let time = match hours {
            1 => "an hour".to_owned(),
            24 => "a day".to_owned(),
            hours if hours % 24 == 0 => format!("{} days", hours / 24),
            hours => format!("{hours} hours"),
        };
        let said = Said {
            kind: Kind::Work,
            state: Some("closed".to_owned()),
            body: Some(format!("nobody answered within {time}")),
            ..Said::default()
        };
        let mut entry = self.row(Some(&first.room_id), said);
        for (id, work) in old.iter().filter(|(_, work)| work.room_id == first.room_id).take(LIST_MAX) {
            end_work(id, work, &mut entry);
        }
        self.write(entry)
    }

    /// The agents of this room start fresh, and so does what they still owe here: the count along it goes on from nothing.
    fn person_spoke(&self, room: &str, entry: &mut Entry) {
        let here = pairs_in(room);
        let pairs = self.project.calls.keys().filter(|pair| pair.starts_with(&here));
        entry.kept.change.calls.extend(pairs.map(|pair| (pair.clone(), None)));
        let chains = |w: &Work| w.room_id == room && w.steps > 0;
        for (id, work) in self.project.work.iter().filter(|(_, w)| chains(w)) {
            let fresh = Work { steps: 0, ..work.clone() };
            entry.kept.change.work.entry(id.clone()).or_insert(Some(fresh));
        }
    }

    // ---- the project itself: its own rules, and what it is made of

    fn set_rule(
        &self,
        role: Role,
        request_id: &str,
        name: &str,
        value: &str,
        reason: &str,
    ) -> Got<Decision> {
        if role != Role::Owner || !by_hand(&self.ask.caller) {
            return unseen();
        }
        let mut entry = self.row(
            None,
            Said {
                kind: Kind::Rule,
                ..Said::default()
            },
        );
        let same = |first: &Entry| {
            matches!(&first.adds.body, Some(Fact::Rule { rule, to, reason: why, .. })
                if rule == name && to == value && why == reason)
        };
        if let Some(repeat) = self.once(&mut entry, request_id, vec![], same)? {
            return Ok(repeat);
        }
        let Some(rule) = RULES
            .iter()
            .find(|r| r.name == name && r.allowed.holds(value))
        else {
            return bad("no such rule or value");
        };
        if name == WHO_MAY_CALL.name {
            if let Some(ids) = named_people(value) {
                let team = &self.project.setup.audience;
                check(ids.iter().all(|id| team.owners.contains(id) || team.members.contains(id)), "name people in this project")?;
            }
        }
        // Core 1 treats unfamiliar caller words as members and ignores unfamiliar rules.
        // Fence it in the very row which first needs the new decision, not on unrelated writes.
        if (name == WHO_MAY_CALL.name && (value == "admins" || value.starts_with("named:")))
            || (name == OTHER_CALLS.name && value != OTHER_CALLS.default) {
            entry.decided_by.core = CORE;
            entry.kept.change.core = Some(CORE);
        }
        check(!blank(reason), "a change of a rule says why")?;
        check(reason.len() <= SHORT_MAX, "a reason is at most 2 KB")?;
        let mut rules = self.project.rules.clone();
        rules.revision += 1;
        entry.adds.body = Some(Fact::Rule {
            rule: name.to_owned(),
            from: rules.value(rule).to_owned(),
            to: value.to_owned(),
            reason: reason.to_owned(),
            revision: rules.revision,
        });
        rules.values.insert(name.to_owned(), value.to_owned());
        entry.kept.change.rules = Some(rules);
        self.write(entry)
    }

    fn begin(&self, setup: &Setup) -> Got<Decision> {
        check(
            self.snap.head == 0,
            "rows without their project: fold them first",
        )?;
        each_id_once(setup)?;
        names_are_plain(setup)?;
        let mut entry = self.row(
            None,
            Said {
                kind: Kind::Begin,
                ..Said::default()
            },
        );
        entry.kept.change.begin = Some(setup.clone());
        self.write(entry)
    }

    fn own_agents(&self, own: &OwnAgents) -> Got<Decision> {
        let (caller, held) = (&self.ask.caller, &self.project.setup.agents);
        let theirs = caller.sort == Sort::Fleet && caller.id != own.fleet_id;
        if theirs || !visit::runs(&caller.visit, self.ask.now) {
            return unseen();
        }
        self.may_decide()?;
        let is_local = own.fleet_id == LOCAL_FLEET_ID;
        let of_it = |a: &Agent| a.fleet_id == own.fleet_id;
        let (mut mine, mut list): (Vec<Agent>, Vec<Agent>) =
            held.list.iter().cloned().partition(of_it);
        let people = people_keys(&self.project.setup);
        let fleet_key = norm_key(&own.fleet_id);
        if people.contains(&fleet_key) {
            return bad("a Fleet has the id of a person");
        }
        let hits_person = |a: &Agent| people.contains(&norm_key(&a.id));
        let other_count = list.len();
        if is_local {
            // The home's own Fleet always wins over outside Fleets; people still win over all agents.
            if own.list.iter().any(hits_person) {
                return bad("an agent has the id of a person");
            }
            list.retain(|b| !own.list.iter().any(|a| same_id(a, b)));
        } else if own.strict {
            if let Some(taken) = own
                .list
                .iter()
                .find(|a| list.iter().any(|b| same_id(a, b)) || hits_person(a))
            {
                return no(Refusal::Bad(
                    format!("{} is already the id of another agent", taken.id).into(),
                ));
            }
        } else if own.list.iter().any(hits_person) {
            return bad("an agent has the id of a person");
        }
        let evicted = list.len() != other_count;
        // Those it has stay as they are when more of them come; other Fleets' remaining agents always stay.
        let free = |a: &&Agent| {
            !list.iter().any(|b| same_id(a, b))
                && (!own.more || !mine.iter().any(|b| same_id(a, b)))
        };
        let mut new: Vec<Agent> = if own.more { mine.clone() } else { vec![] };
        new.extend(own.list.iter().filter(free).map(|a| Agent {
            fleet_id: own.fleet_id.clone(),
            visit: caller.visit.clone().or(a.visit.clone()),
            ..a.clone()
        }));
        for agents in [&mut mine, &mut new] {
            agents.sort_by(|a, b| a.id.cmp(&b.id));
        }
        if !evicted && new == mine {
            return say(Answer::Same);
        }
        list.extend(new);
        let version = held.version + 1;
        self.set_up(&NewSetup {
            agents: Some(Part { version, list }),
            reason: Some(own.reason.clone()),
            ..NewSetup::default()
        })
    }

    /// Ids, rows and duplicate protection stay; who may read is the new audience from this row on.
    fn set_up(&self, new: &NewSetup) -> Got<Decision> {
        self.may_decide()?;
        let held = &self.project.setup;
        let team = new
            .audience
            .as_ref()
            .filter(|(audience, _)| audience.version > held.audience.version);
        let rooms = newer(&new.rooms, &held.rooms);
        let agents = newer(&new.agents, &held.agents).map(|part| Part {
            list: first_come(&held.agents.list, part.list),
            ..part
        });
        let mut guests = newer(&new.guests, &held.guests);
        let unchanged = team.is_none() && rooms.is_none() && agents.is_none() && guests.is_none();
        // Only the home's roster can carry evidence, never OwnAgents. An exact retry
        // can supply it later; stale or conflicting rosters cannot speak for this one.
        let evidence = !self.project.waiting.is_empty()
            && !new.follower_fleets.is_empty()
            && self.ask.caller.sort != Sort::Guest
            && (agents.is_some() || new.agents.as_ref() == Some(&held.agents));
        if unchanged && !evidence {
            return say(Answer::Same);
        }
        let kind = match team {
            Some((_, TeamChange::Member { .. })) => Kind::Member,
            Some((_, TeamChange::Moved { .. })) => Kind::Moved,
            None => Kind::Setup,
        };
        if kind == Kind::Moved && guests.is_none() {
            guests = Some(Part {
                version: held.guests.version,
                list: Default::default(),
            });
        }
        let mut entry = self.row(
            None,
            Said {
                kind,
                ..Said::default()
            },
        );
        entry.adds.body = team.map(|(_, change)| Fact::Team(change.clone()));
        entry.kept.change.audience = team.map(|(audience, _)| audience.clone());
        (
            entry.kept.change.rooms,
            entry.kept.change.agents,
            entry.kept.change.guests,
        ) = (rooms, agents, guests);

        let after =
            fold(Some(self.project.clone()), &entry).map_or_else(|| held.clone(), |p| p.setup);
        each_id_once(&after)?;
        names_are_plain(&after)?;
        let stands = |room: &str, agent: Option<(&str, &str)>| {
            let room = after.rooms.list.iter().find(|r| r.id == room);
            room.is_some_and(|room| {
                agent.is_none_or(|(id, fleet)| {
                    is_in(room, id)
                        && after
                            .agents
                            .list
                            .iter()
                            .any(|a| a.id == id && a.fleet_id == fleet && a.visit.as_ref().is_none_or(|v| v.has(&room.id)))
                })
            })
        };
        // This row is read by the whole project, so what ends in a private talk is not told in it.
        let private = |room: &str| {
            held.rooms
                .list
                .iter()
                .any(|r| r.id == room && r.only.is_some())
        };
        for (id, work) in &self.project.work {
            if !stands(&work.room_id, Some((&work.agent_id, &work.fleet_id))) {
                end_work(id, work, &mut entry);
                if private(&work.room_id) {
                    entry.adds.work.pop();
                }
            }
        }
        for (id, card) in &self.project.cards {
            let asker = Some((card.asker.actor.as_str(), card.asker.id.as_str()));
            if !stands(
                &card.room_id,
                asker.filter(|_| card.asker.sort == Sort::Fleet),
            ) {
                end_card(id, &mut entry);
                if !private(&card.room_id) {
                    entry.adds.cards.push(id.clone());
                }
            }
        }
        let ends = !entry.kept.change.work.is_empty() || !entry.kept.change.cards.is_empty();
        check(
            !ends || !blank(new.reason.as_deref().unwrap_or("")),
            "work or a card ends with this: say why",
        )?;
        check(
            new.reason.as_ref().is_none_or(|r| r.len() <= SHORT_MAX),
            "a reason is at most 2 KB",
        )?;
        if evidence {
            for (id, question) in &self.project.waiting {
                let Some(room) = after.rooms.list.iter().find(|r| r.id == question.room_id) else { continue };
                let follower = after.agents.list.iter().find(|a| {
                    a.id == question.agent_id && !blank(&a.fleet_id)
                        && new.follower_fleets.contains(&a.fleet_id)
                        && a.visit.as_ref().is_some_and(|v| question.n > v.after)
                        && visit::stands(a, room, self.ask.now)
                });
                if let Some(agent) = follower {
                    entry.kept.change.waiting.insert(id.clone(), None);
                    entry.kept.change.work.insert(id.clone(), Some(question.bind(agent, self.ask.now)));
                }
            }
        }
        if unchanged && entry.kept.change.waiting.is_empty() {
            return say(Answer::Same);
        }
        entry.adds.reason = new.reason.clone();
        quiet::drop_gone(self, &after, &mut entry);
        vote::drop_gone(self, &after, &mut entry);
        self.write(entry)
    }
}

/// Whether somebody who has a place in the project has one in the room. The one place that says so.
fn reads(setup: &Setup, room: &Room, sort: Sort, id: &str, now: u64) -> bool {
    match sort {
        Sort::Person => is_in(room, id),
        Sort::Service => room.only.is_none(),
        // Only what was opened to him by name.
        Sort::Guest => {
            is_in(room, id)
                && setup
                    .guests
                    .list
                    .get(id)
                    .is_some_and(|rooms| rooms.contains(&room.id))
        }
        Sort::Fleet => setup
            .agents
            .list
            .iter()
            .any(|a| a.fleet_id == id && visit::stands(a, room, now)),
    }
}

/// Typed by a person on the page, not sent by a program or a channel.
fn by_hand(caller: &Caller) -> bool {
    caller.sort == Sort::Person && caller.by == By::Typed && caller.via == Via::Page
}

fn is_in(room: &Room, id: &str) -> bool {
    room.only
        .as_ref()
        .is_none_or(|only| only.iter().any(|named| named == id))
}
fn newer<T: Clone>(new: &Option<Part<T>>, held: &Part<T>) -> Option<Part<T>> {
    new.clone().filter(|part| part.version > held.version)
}

fn norm_key(word: &str) -> String {
    word.trim().to_lowercase()
}

fn same_id(a: &Agent, b: &Agent) -> bool {
    norm_key(&a.id) == norm_key(&b.id)
}

/// Who came first stands first, for a word calls the first that bears it: those that stood already keep their order, and
/// behind them come the new ones and who takes a name now that was another's id or name.
fn first_come(held: &[Agent], mut list: Vec<Agent>) -> Vec<Agent> {
    let stood = |a: &Agent| {
        let name = norm_key(&a.name);
        let bears = |b: &Agent| norm_key(&b.id) == name || norm_key(&b.name) == name;
        let took = |old: &Agent| norm_key(&old.name) != name && held.iter().any(|b| b.id != a.id && bears(b));
        let place = held.iter().position(|b| b.id == a.id);
        place.filter(|at| !took(&held[*at])).unwrap_or(held.len())
    };
    list.sort_by_cached_key(stood);
    list
}

fn people_keys(setup: &Setup) -> Vec<String> {
    let team = &setup.audience;
    [&team.owners, &team.members, &team.viewers]
        .into_iter()
        .flatten()
        .chain(setup.guests.list.keys())
        .map(|id| norm_key(id))
        .collect()
}

/// Work, cards, mentions and rows are told apart by these ids alone, whatever Fleet an agent runs on and however an id is
/// written. A name may stand twice: whom it calls says [`Setup::calls`].
fn each_id_once(setup: &Setup) -> Got<()> {
    let sound = |mut ids: Vec<String>, lens_ok: bool| {
        let all = ids.len();
        ids.sort();
        ids.dedup();
        ids.len() == all && lens_ok
    };
    let agents = sound(
        setup
            .agents
            .list
            .iter()
            .map(|a| norm_key(&a.id))
            .collect(),
        setup
            .agents
            .list
            .iter()
            .all(|a| (1..=ID_MAX).contains(&a.id.len())),
    );
    check(agents, "an agent id stands twice, or is not 1 to 100 bytes")?;
    let people = people_keys(setup);
    let hits_person = setup.agents.list.iter().any(|a| {
        people.contains(&norm_key(&a.id)) || people.contains(&norm_key(&a.fleet_id))
    });
    check(!hits_person, "an agent or Fleet has the id of a person")?;
    let rooms = sound(
        setup.rooms.list.iter().map(|r| r.id.clone()).collect(),
        setup
            .rooms
            .list
            .iter()
            .all(|r| (1..=ID_MAX).contains(&r.id.len())),
    );
    check(rooms, "a room id stands twice, or is not 1 to 100 bytes")?;
    for meld in setup.rooms.list.iter().filter_map(|r| r.meld.as_ref()) {
        check(
            meld.question.len() <= BODY_MAX
                && meld.parties.len() <= LIST_MAX
                && meld.parties.iter().all(|p| (1..=ID_MAX).contains(&p.len())),
            "a meld question is at most 64 KB and has at most 50 parties of 1 to 100 bytes each",
        )?;
    }
    Ok(())
}

/// Whether a sign ends a line or hides where it ends: a control sign, U+2028/U+2029, or a bidi override.
pub fn breaks_a_line(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// The name of a room that comes in from another home, which had other rules for it: made plain, never refused. That
/// home gets its own word back.
fn plain_name(given: &str, id: &str) -> String {
    let name: String = given
        .chars()
        .filter(|c| !breaks_a_line(*c))
        .take(NAME_MAX)
        .collect();
    if blank(&name) {
        return id.to_owned();
    }
    name
}

/// A name is printed beside every message and in every row another Fleet gets, so it may hold no line break, no
/// control sign and no sign that hides where a line ends; any language and any sign else is kept. Checked where a
/// name comes in, never on reads: a name that stands already is not checked again.
fn names_are_plain(setup: &Setup) -> Got<()> {
    let plain = |name: &str| {
        (1..=NAME_MAX).contains(&name.chars().count())
            && !blank(name)
            && !name.chars().any(breaks_a_line)
    };
    let name = |names: Vec<&str>| names.into_iter().all(plain);
    check(
        plain(&setup.name),
        "a name is one line of 1 to 80 characters",
    )?;
    check(
        name(setup.rooms.list.iter().map(|r| r.name.as_str()).collect()),
        "a name is one line of 1 to 80 characters",
    )?;
    check(
        name(setup.agents.list.iter().map(|a| a.name.as_str()).collect()),
        "a name is one line of 1 to 80 characters",
    )?;
    check(
        setup
            .agents
            .list
            .iter()
            .filter_map(|a| a.runs_on.as_deref())
            .all(plain),
        "a name is one line of 1 to 80 characters",
    )?;
    check(
        setup
            .agents
            .list
            .iter()
            .filter_map(|a| a.paid_by.as_deref())
            .all(plain),
        "a name is one line of 1 to 80 characters",
    )
}

/// How long a call between two agents counts.
const HOUR_MS: u64 = 3_600_000;

/// Where the calls of two agents in a room stand in [`Project::calls`]: the same place for both.
fn pair_of(room: &str, one: &str, other: &str) -> String {
    let (one, other) = (one.min(other), one.max(other));
    format!("{}{}:{one}/{other}", pairs_in(room), one.len())
}
fn pairs_in(room: &str) -> String {
    format!("{}:{room}/", room.len())
}

/// The id of one piece of work: the message that asks, and the agent it asks.
pub fn work_id(message: &str, agent_id: &str) -> String {
    format!("w-{message}-{agent_id}")
}

/// One piece of work for an agent, owed from this row on. An edit asks for its message: the answer stands under that.
fn queue_work(agent_id: &str, fleet_id: &str, room: &str, steps: u32, back: Vec<String>, entry: &mut Entry) {
    let id = work_id(&entry.id, agent_id);
    entry.adds.work.push(WorkItem::Queued {
        id: id.clone(),
        agent_id: agent_id.to_owned(),
    });
    let work = Work {
        n: entry.n,
        message: entry.said.target.as_ref().unwrap_or(&entry.id).clone(),
        room_id: room.to_owned(),
        agent_id: agent_id.to_owned(),
        fleet_id: fleet_id.to_owned(),
        accepted: false,
        at: entry.at,
        steps,
        back,
    };
    entry.kept.change.work.insert(id, Some(work));
}

fn end_work(id: &str, work: &Work, entry: &mut Entry) {
    entry.adds.work.push(WorkItem::Closed {
        id: id.to_owned(),
        agent_id: work.agent_id.clone(),
    });
    entry.kept.change.work.insert(id.to_owned(), None);
    entry.kept.words.push(done_word(id));
}

fn end_card(id: &str, entry: &mut Entry) {
    entry.kept.change.cards.insert(id.to_owned(), None);
    entry.kept.words.push(answer_word(id));
}

/// The agent whose work `id` this item ends.
fn ended<'a>(item: &'a WorkItem, id: &str) -> Option<&'a str> {
    match item {
        WorkItem::Closed { id: over, agent_id } if over == id => Some(agent_id),
        _ => None,
    }
}
