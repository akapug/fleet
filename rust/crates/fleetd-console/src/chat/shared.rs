
mod changed;
pub(super) mod marks;

use super::*;
use fleetd_chat::fleets::{owner, owner_unproven, Away, ReadHome, Shared, OWNER};
use fleetd_room::{call_word, called, Actor, ActorSort, Answer, By, Caller, CardAt, Entry, Home, Kind, Look, Op, Page, Post, Refusal, Reply, Room, Speaker, Turn, WorkItem};

/// What an approved window, which reads his pages and is not his own device, is told.
const HIS_PAGE: &str = "Write in a shared room, and answer its cards, on your own phone or laptop. This window only reads them. Nothing was sent.";
/// Said where the rules refuse him what they would take from a device of his.
pub(crate) const HIS_DEVICE: &str = "The room does not take this from this computer: do it on your phone or another computer, signed in. Nothing was sent.";
/// The most new messages of a room that are counted.
const NEW: usize = 100;
/// A call without an end is said to have no answer from then on.
const NO_ANSWER_S: u64 = 300;
/// The most pages of a room one draw asks for.
const PAGES: usize = 10;
/// Before the project and the card in the id a card has among his own; those are plain hex.
const CARD: &str = "shared:";

type Project = Arc<(String, Home)>;
type Refused = (u16, Value);

/// The projects as the home last gave them. `at` is none when one of them did not answer, so it is asked again.
#[derive(Default)]
struct Held { at: Option<(u64, Vec<String>)>, projects: Vec<Project>, unread: usize }

/// How a room name stands with the shared-room home.
pub(super) enum SharedRoom {
    Open(Project, Room),
    NotRead(String),
    Refused,
    Ordinary,
}

/// What a room holds for him: its last words and when, and how much came since he read it.
#[derive(Clone, Default)]
struct News { read: bool, last: Option<(u64, String)>, unread: usize, mentions: usize, more: bool }

impl News {
    fn for_you(&self) -> Value { json!({"unread": self.unread, "mentions": self.mentions, "more": self.more}) }
}

/// `news` by the room's id, with the project and the names of his they were read for.
pub(crate) struct Rooms { shared: Arc<Shared>, homes: Vec<(Arc<dyn ReadHome>, Mutex<Held>)>, news: Mutex<BTreeMap<String, (Project, Vec<String>, News)>> }

/// Him, as far as it is known: his own device types, the hub's own address may be any program there.
fn caller(name: String, from: &Sender) -> Caller { if from.from == SentFrom::Hub { owner_unproven(name) } else { owner(name) } }

fn fresh() -> Result<String, Refused> { Shared::fresh().map_err(|why| err_json(503, why)) }

impl Rooms {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        let homes = [Some(Arc::clone(&shared) as Arc<dyn ReadHome>), shared.joined.clone()];
        Self { homes: homes.into_iter().flatten().map(|home| (home, Mutex::default())).collect(), shared, news: Mutex::default() }
    }

    /// The home that has this project: here is the one place where the two kinds part.
    fn home(&self, project: &str) -> Option<&dyn ReadHome> { self.homes.iter().map(|(home, _)| &**home).find(|home| home.projects().iter().any(|p| p == project)) }

    fn ask(&self, project: &str, me: &Caller, op: Op) -> Result<Reply, String> { self.home(project).ok_or("no such project")?.ask(project, me, op) }

    fn away(&self, project: &str, room: &str) -> Option<Away> { self.home(project)?.away(project, room) }

    fn shut(&self, project: &str) -> Option<String> { self.home(project)?.shut(project) }

    /// What he is told who writes, answers or sets a sign in a room whose home is far away.
    fn there(&self, (p, room): &(Project, Room)) -> Option<(u16, Value)> {
        self.away(&p.0, &room.id).map(|away| err_json(409, format!("This room is on {}: write there. Nothing was sent.", away.host)))
    }

    /// Whether any room is shared now: the settings may name none.
    pub(super) fn any(&self) -> bool { self.homes.iter().any(|(home, _)| !home.projects().is_empty()) }

    /// Every room configured in `chat.shared_rooms`, whether or not its home answered.
    pub(super) fn configured(&self) -> BTreeSet<String> {
        self.shared.home.projects().into_iter().flat_map(|p| self.shared.home.rooms(&p)).collect()
    }

    /// Whether `room` belongs to the shared-room home (configured or open).
    pub(super) fn owns(&self, room: &str) -> bool { !matches!(self.lookup(room), SharedRoom::Ordinary) }

    /// Every project he reads, asked for again only after the home moved, those that did not answer, and how many failed.
    fn projects(&self) -> (Vec<Project>, BTreeSet<String>, usize) {
        let (mut projects, mut failed, mut unread) = (vec![], BTreeSet::new(), 0);
        for (home, held) in &self.homes {
            let of = Self::projects_of(&**home, held);
            projects.extend(of.0);
            failed.extend(of.1);
            unread += of.2;
        }
        (projects, failed, unread)
    }

    fn projects_of(home: &dyn ReadHome, held: &Mutex<Held>) -> (Vec<Project>, BTreeSet<String>, usize) {
        // Before the rows: what is committed meanwhile is asked for once more.
        let at = (home.change(), home.projects());
        let mut held = lock_unpoison(held);
        if held.at.as_ref() == Some(&at) { return (held.projects.clone(), BTreeSet::new(), 0); }
        let (mut projects, mut failed, mut unread) = (vec![], BTreeSet::new(), 0);
        for name in &at.1 {
            match home.ask(name, &owner(OWNER.into()), Op::Home) {
                Ok(Reply::Said(Answer::Home(home))) => projects.push(Arc::new((name.clone(), home))),
                Ok(Reply::Said(Answer::No(Refusal::NotFound | Refusal::SignIn))) => {}
                other => {
                    if held.unread == 0 {
                        match other {
                            // The home has said why in the log.
                            Ok(Reply::Said(Answer::No(Refusal::NewerRules))) => {}
                            Ok(other) => eprintln!("console: a shared room gave an unexpected answer: {other:?}"),
                            Err(why) => eprintln!("console: a shared room did not answer: {why}"),
                        }
                    }
                    unread += 1;
                    failed.insert(name.clone());
                    projects.extend(held.projects.iter().find(|p| p.0 == *name).cloned());
                }
            }
        }
        *held = Held { at: (unread == 0).then_some(at), projects: projects.clone(), unread };
        (projects, failed, unread)
    }

    pub(super) fn lookup(&self, room: &str) -> SharedRoom {
        let (projects, failed, _) = self.projects();
        let owner_project = self.homes.iter().find_map(|(home, _)| home.projects().into_iter().find(|p| home.keeps(p, room)));
        if let Some(project) = owner_project.as_deref().filter(|p| failed.contains(*p)) {
            return SharedRoom::NotRead(project.to_owned());
        }
        if let Some((p, r)) = projects.into_iter().find_map(|p| { let r = p.1.rooms.iter().find(|r| r.id == room)?.clone(); Some((p, r)) }) {
            if failed.contains(&p.0) { return SharedRoom::NotRead(p.0.clone()); }
            return SharedRoom::Open(p, r);
        }
        if owner_project.is_some() { return SharedRoom::Refused; }
        SharedRoom::Ordinary
    }

    fn find(&self, room: &str) -> Option<(Project, Room)> {
        match self.lookup(room) { SharedRoom::Open(p, r) => Some((p, r)), _ => None }
    }

    /// Every room with its news, asked for again after its project moved or he read it, and how many projects did not answer.
    fn news(&self, names: &[String]) -> (Vec<(Project, Room, News)>, usize) {
        let (projects, _, unread) = self.projects();
        let mut held = lock_unpoison(&self.news);
        held.retain(|id, _| projects.iter().any(|p| p.1.rooms.iter().any(|room| room.id == *id)));
        let rooms = projects.iter().flat_map(|p| p.1.rooms.iter().map(move |room| (p, room))).map(|(p, room)| {
            let news = held.get(&room.id).filter(|h| Arc::ptr_eq(&h.0, p) && h.1 == names).map(|h| h.2.clone()).or_else(|| {
                let news = self.read_news(p, room, names)?;
                held.insert(room.id.clone(), (Arc::clone(p), names.to_vec(), news.clone()));
                Some(news)
            });
            (Arc::clone(p), room.clone(), news.unwrap_or_default())
        }).collect();
        (rooms, unread)
    }

    fn read_news(&self, p: &Project, room: &Room, names: &[String]) -> Option<News> {
        let me = owner(OWNER.into());
        let read = self.read(p, room, &me, 0)?;
        let mut got = self.rows(p, room, &me, 1, None).ok()?;
        // Whether something he has not read stands before these rows.
        let before = |(rows, _, more): &(Vec<Entry>, BTreeMap<u64, Look>, bool)| *more && rows.first().is_some_and(|e| e.n > read);
        if before(&got) { got = self.rows(p, room, &me, NEW, None).ok()?; }
        let (rows, looks, _) = &got;
        let new: Vec<String> = rows.iter().filter(|e| e.n > read && !his(e)).filter_map(|e| words(e, looks)).collect();
        Some(News {
            read: true, last: rows.iter().rev().find_map(|e| Some((e.at, line(e, &shown(p, names, &e.actor), &words(e, looks)?)))),
            unread: new.len(), mentions: new.iter().filter(|said| fleetd_chat::address::mentions_any(said, names)).count(), more: before(&got),
        })
    }

    /// How far he has read the room, moved on to `up_to` when that is further.
    fn read(&self, p: &Project, room: &Room, me: &Caller, up_to: u64) -> Option<u64> {
        match self.ask(&p.0, me, Op::Read { room: room.id.clone(), up_to }) { Ok(Reply::Said(Answer::Read { up_to })) => Some(up_to), _ => None }
    }

    /// He has read the room up to that row, on a device of his own.
    fn seen(&self, (p, room): &(Project, Room), me: &Caller, up_to: u64, names: &[String]) -> bool {
        let done = self.read(p, room, me, up_to).is_some();
        self.news(names);
        done
    }

    /// What was counted last, at once: nobody is asked.
    pub(super) fn counted(&self) -> UnreadSummary {
        lock_unpoison(&self.news).values().fold(UnreadSummary::default(), |sum, (.., n)| UnreadSummary { unread: sum.unread + n.unread, mentions: sum.mentions + n.mentions, more: sum.more || n.more, not_read: 0 })
    }

    /// Each room as a row of the list, and how many projects did not answer.
    pub(super) fn listed(&self, names: &[String]) -> (Vec<Map<String, Value>>, usize) {
        let (rooms, unread) = self.news(names);
        (rooms.into_iter().map(|(p, room, news)| {
            let age = news.last.as_ref().map(|(at, _)| (now_s() - *at as f64 / 1000.0).max(0.0) as i64);
            json_map(json!({"room": room.id, "title": title(&p, &room), "rows": null, "owner_unread": false, "age_s": age, "spoke_s": age, "marked": true,
                "for_you": news.for_you(), "spoke": news.last.map_or_else(|| if news.read { "Nobody has written here yet" } else { "Not read yet" }.to_owned(), |(_, said)| said)}))
        }).collect(), unread)
    }

    /// The newest rows of a room, oldest first, with at least `count` that say something in it if it has them; and whether older
    /// ones stand before them. With `thread`, those under that message, after it. Answers in threads come too: they end calls.
    fn rows(&self, p: &Project, room: &Room, me: &Caller, count: usize, thread: Option<&str>) -> Result<(Vec<Entry>, BTreeMap<u64, Look>, bool), String> {
        let (mut rows, mut looks, mut from, mut top) = (Vec::<Entry>::new(), BTreeMap::new(), None, None);
        for _ in 0..PAGES {
            let (limit, id) = (Some((count as u64 * 2).clamp(10, 200)), room.id.clone());
            let op = match thread {
                Some(root) => Op::Thread { room: id, root: root.to_owned(), page: Page { limit, from } },
                None => Op::Page { room: Some(id), feed: false, page: Page { limit, from } },
            };
            let (got_top, got) = match self.ask(&p.0, me, op)? {
                Reply::Said(Answer::Page(got)) => (None, got),
                Reply::Said(Answer::Thread { root, answers }) => (Some(*root), answers),
                _ => return Err("no page".into()),
            };
            if got_top.is_some() { top = got_top; }
            from = got.rows.first().map(|first| Turn { before: first.n, head: got.head });
            looks.extend(got.looks);
            rows.splice(0..0, got.rows);
            let enough = rows.iter().filter(|e| (thread.is_some() || e.adds.root.is_none()) && words(e, &looks).is_some()).count() >= count;
            if !got.more || from.is_none() || enough {
                rows.splice(0..0, top);
                return Ok((rows, looks, got.more));
            }
        }
        rows.splice(0..0, top);
        Ok((rows, looks, true))
    }

    /// A configured shared room whose home did not answer (`Op::Home` failed).
    pub(super) fn unopened(&self, project: &str, room: &str, names: &[String], count: usize, (full, tome): (bool, bool), thread: Option<&str>) -> Value {
        let away = self.away(project, room);
        let title = away.as_ref().map_or_else(|| if room == project { room.to_owned() } else { format!("{project} \u{b7} {room}") }, |away| format!("A room on {}", away.host));
        with_away(away, json!({"name": room, "title": title, "shared": true, "total": 0, "last": count, "for_you": News::default().for_you(), "up_to": Value::Null, "not_read": true, "not_read_why": self.shut(project), "calls": [],
            "lines": [], "kinds": [], "who": [], "ts": [], "ids": [], "reply_to": [], "quotes": [], "about": [], "reacts": [], "reactors": [], "under": [],
            "owner_names": names, "full": full, "tome": tome, "thread": thread, "dm": false, "marked": true, "seat": null}))
    }

    /// An opened room as `room_view` gives one, with what only a shared room has beside each row: `who` says it, `about` them,
    /// and what stands `under` it.
    pub(super) fn opened(&self, (p, room): &(Project, Room), me: &str, names: &[String], count: usize, (full, tome): (bool, bool), thread: Option<&str>) -> Value {
        let for_you = if thread.is_some() { News::default() } else { self.news(names).0.into_iter().find(|n| n.1.id == room.id).map(|n| n.2).unwrap_or_default() }.for_you();
        let (read, away) = (self.rows(p, room, &owner(me.to_owned()), count, thread), self.away(&p.0, &room.id));
        let not_read = read.is_err();
        let (rows, looks, more) = read.unwrap_or_default();
        let agents: BTreeMap<&str, String> = p.1.agents.iter().map(|a| (a.id.as_str(), fleetd_room::shown(&p.1.calls, names, &ActorSort::Agent, &a.id, &a.name))).collect();
        let name_of = |id: &str| agents.get(id).map(String::as_str);
        let who = |e: &Entry| shown(p, names, &e.actor);
        let mut under = calls(&rows, &name_of);
        let mut drawn: Vec<(&Entry, String, &str)> = rows.iter().filter(|e| thread.is_some() || e.adds.root.is_none()).filter_map(|e| Some((e, words(e, &looks)?))).map(|(e, said)| {
            let kind = if his(e) { "mine" } else if fleetd_chat::address::mentions_any(&said, names) { "you to-owner" } else { "" };
            (e, said, kind)
        }).filter(|(.., kind)| !tome || *kind == "you to-owner").collect();
        // A thread keeps its root message at index 0 and bounds only the replies behind it.
        let head = usize::from(drawn.first().is_some_and(|(e, ..)| Some(e.id.as_str()) == thread));
        let replies = drawn.len() - head;
        let total = replies.max(if more { count + 1 } else { 0 });
        drawn.drain(head..head + replies.saturating_sub(count));
        for (e, ..) in &drawn {
            let answers = looks.get(&e.n).and_then(|l| l.replies.as_ref()).filter(|r| thread.is_none() && r.count > 0);
            // A card far away is answered there: here its choices are words.
            let card = card_under(e, &rows, p).map(|card| match card["options"].as_array().filter(|_| away.is_some()) {
                Some(options) => json!({"note": format!("Waits for an answer: {}", options.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))}),
                None => card,
            });
            let more = card.into_iter().chain(answers.map(|r| json!({"thread": e.id, "count": r.count})));
            for one in more { under.entry(e.n).or_default().push(one); }
        }
        let each = |of: &dyn Fn(&Entry) -> Value| drawn.iter().map(|(e, ..)| of(e)).collect::<Vec<_>>();
        let parent = |e: &Entry| rows.iter().find(|r| match &e.said.card_id {
            Some(card) if e.said.kind == Kind::Answer => r.adds.card_id.as_ref() == Some(card) && r.said.kind == Kind::Card,
            _ => e.said.reply_to.as_ref() == Some(&r.id),
        });
        let anyone = |id: &str| rows.iter().map(|r| &r.actor).find(|a| a.id == id).map(|a| shown(p, names, a)).or_else(|| name_of(id).map(str::to_owned)).unwrap_or_else(|| id.to_owned());
        let signs = |e: &Entry| marks::signs(looks.get(&e.n), &|id| if id == OWNER { me.to_owned() } else { anyone(id) });
        // What to write to call each of them.
        let mut calls: Vec<String> = p.1.agents.iter().filter_map(|a| call_word(&p.1.calls, &a.id, &a.name)).map(|word| word.replace(' ', "\u{a0}")).collect();
        calls.sort();
        with_away(away, json!({"name": room.id, "title": title(p, room), "shared": true, "total": total, "last": count, "for_you": for_you, "up_to": rows.last().map(|e| e.n), "not_read": not_read, "calls": calls,
            "lines": drawn.iter().map(|(e, said, _)| line(e, &who(e), said)).collect::<Vec<_>>(), "kinds": drawn.iter().map(|d| d.2).collect::<Vec<_>>(),
            "who": each(&|e| json!(who(e))), "ts": each(&|e| json!(stamp(e))), "ids": each(&|e| json!(e.id)),
            "reply_to": each(&|e| json!(parent(e).map(|r| &r.id))),
            // Under its own message an answer need not repeat it.
            "quotes": each(&|e| parent(e).filter(|r| thread.is_none_or(|root| r.id != root)).map_or(Value::Null, |r| json!([who(r), clip(&words(r, &looks).unwrap_or_default())]))),
            "about": each(&|e| json!(about(e, looks.get(&e.n), parent(e).and_then(|r| looks.get(&r.n))))), "reacts": each(&|e| signs(e).0), "reactors": each(&|e| signs(e).1), "under": each(&|e| json!(under.get(&e.n))),
            "owner_names": names, "full": full, "tome": tome, "thread": thread, "dm": false, "marked": true, "seat": null}))
    }

    /// The open cards of agents in these rooms, as the cards of his own agents are read; those of a home far away are answered there.
    pub(crate) fn cards(&self) -> Vec<Value> {
        self.projects().0.iter().filter(|p| self.away(&p.0, "").is_none()).flat_map(|p| p.1.cards.iter().filter(|e| e.actor.sort == ActorSort::Agent).filter_map(|e| {
            let (at, room) = (card_at(e)?, p.1.rooms.iter().find(|r| Some(&r.id) == e.room_id.as_ref())?);
            let options: Vec<Value> = e.said.choices.iter().flatten().map(|c| json!({"key": c, "label": c})).collect();
            let asker = shown(p, &[], &e.actor);
            // The title is read by whoever opens the page: names, and none of the words.
            Some(json!({"id": card_id(p, e, &at), "rev": at.revision, "ts": stamp(e), "status": "open", "asker": asker,
                "title": format!("{asker} asks in the room {}", room.name), "context": e.said.body, "options": options,
                "project": p.1.name, "shared": true, "device_required": true}))
        }).collect::<Vec<_>>()).collect()
    }

    /// His answer to one of [`Self::cards`]; none for any other card. The same answer pressed again is the same answer.
    pub(crate) fn answer(&self, id: &str, choice: &str, comment: &str, rev: Option<u64>, me: &str, from: Option<&Sender>) -> Option<(u16, Value)> {
        let (at, card) = id.strip_prefix(CARD)?.rsplit_once(':')?;
        let (project, room) = at.split_once(':')?;
        let done = || {
            let me = caller(me.to_owned(), from.ok_or_else(|| err_json(403, HIS_PAGE))?);
            let card = CardAt { card_id: card.to_owned(), revision: rev.ok_or_else(|| err_json(400, "Reload the page, then answer."))? };
            let body = Some(comment.trim().to_owned()).filter(|c| !c.is_empty());
            let request_id = format!("answer-{}", fleetd_infra::crypto::sha256_hex(json!([card, choice, body]).to_string().as_bytes()));
            self.post(project, &me, Op::Post { room: room.to_owned(), request_id, post: Post::Answer { card, choice: choice.to_owned(), body }, mark: None })
        };
        Some(match done() {
            Ok(_) => (200, json!({"ok": true, "id": id, "choice": choice, "label": choice, "status": "answered", "delivered": true})),
            Err(refused) => refused,
        })
    }

    /// The row that stands now, written by this press or by an earlier one of the same.
    fn post(&self, project: &str, me: &Caller, op: Op) -> Result<Entry, Refused> { self.post_as(project, me, op, fresh()?) }

    fn post_as(&self, project: &str, me: &Caller, op: Op, fresh: String) -> Result<Entry, Refused> {
        let why = match self.shared.ask_as(project, me, op, fresh) {
            Ok(Reply::New(entry) | Reply::Said(Answer::Repeat(entry))) => return Ok(*entry),
            Ok(Reply::Said(Answer::No(why))) => why,
            _ => return Err((503, json!({"error": "The room did not answer. Look whether it is there before you send it again.", "code": "unknown"}))),
        };
        Err(match why {
            Refusal::Bad(why) => err_json(400, why),
            Refusal::Decided(by) => err_json(409, format!("{} answered it already: {}.", by.actor.name, by.said.choice.unwrap_or_default())),
            Refusal::Closed(_) => err_json(409, "This card is closed without an answer."),
            Refusal::Stale(_) => err_json(409, "The question was changed meanwhile. Read it again, then answer."),
            Refusal::RequestConflict(_) => err_json(409, "This was sent before with other words. Look at the room."),
            Refusal::NewerRules => err_json(503, self.shut(project).unwrap_or_else(|| "This Fleet is older than the room, so it only reads it. Update it, then write.".into())),
            _ if me.by == By::Key => err_json(403, HIS_DEVICE),
            _ => err_json(404, "This room is not open to you now."),
        })
    }
}

impl ChatPage {
    pub(crate) fn bind_shared(&self, rooms: Arc<Rooms>) { crate::bound_once(&self.shared, rooms, "the shared rooms"); }

    pub(super) fn shared_lookup(&self, room: &str) -> Option<(&Rooms, SharedRoom)> {
        let rooms = self.shared.get()?;
        Some((rooms, rooms.lookup(room)))
    }

    fn shared_write(&self, room: &str, from: Option<&Sender>, unavailable: Refused) -> Option<Result<(&Rooms, (Project, Room)), Refused>> {
        let (rooms, found) = self.shared_lookup(room)?;
        Some(match found {
            SharedRoom::Open(p, r) => Ok((rooms, (p, r))),
            SharedRoom::NotRead(project) => Err(if from.is_none() { err_json(403, HIS_PAGE) } else { rooms.shut(&project).map_or(unavailable, |why| err_json(503, why)) }),
            SharedRoom::Refused => Err(if from.is_none() { err_json(403, HIS_PAGE) } else { err_json(404, "This room is not open to you now.") }),
            SharedRoom::Ordinary => return None,
        })
    }

    /// His press on a sign in a shared room; none when the room is not shared.
    pub(super) fn react_shared(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> Option<(u16, Value)> {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        let (rooms, at) = match self.shared_write(&room, from, err_json(503, "The room did not answer."))? {
            Ok(open) => open,
            Err(refused) => return Some(refused),
        };
        let Some(from) = from else { return Some(err_json(403, HIS_PAGE)) };
        if let Some(there) = rooms.there(&at) { return Some(there); }
        Some(rooms.press(&at, &caller(self.owner_name(), from), &trimmed_field(payload, "id"), &trimmed_field(payload, "emoji")))
    }

    /// His read mark in a shared room, moved over the rows his page had; none when the room is not shared. Only a device of his
    /// own moves it: at the hub's own address any program may have opened the page.
    pub(super) fn read_shared(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> Option<(u16, Value)> {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        let (rooms, at) = match self.shared_write(&room, from, err_json(503, "The room did not answer. Nothing was marked."))? {
            Ok(open) => open,
            Err(refused) => return Some(refused),
        };
        let up_to = payload.get("rows").and_then(Value::as_u64).unwrap_or(at.0.1.head);
        let Some(from) = from.filter(|f| f.from != SentFrom::Hub) else { return Some((200, json!({"ok": true, "said": "It stays new until you read it on your phone or laptop, signed in.", "room": at.1.id}))) };
        let done = rooms.seen(&at, &caller(self.owner_name(), from), up_to, &self.owner_names());
        Some(if done { (200, json!({"ok": true, "said": format!("Marked {} read.", title(&at.0, &at.1)), "room": at.1.id, "read": up_to})) } else { err_json(503, "The room did not answer. Nothing was marked.") })
    }

    /// Every shared room `which` names, read up to its last row at `drawn` (ms), on a device of his own. -> their titles.
    pub(super) fn read_shared_tab(&self, drawn: f64, from: Option<&Sender>, which: impl Fn(&str, &Map<String, Value>) -> bool) -> Vec<String> {
        let (Some(rooms), Some(from)) = (self.shared.get(), from.filter(|f| f.from != SentFrom::Hub)) else { return vec![] };
        let (names, me) = (self.owner_names(), caller(self.owner_name(), from));
        rooms.listed(&names).0.iter().filter_map(|row| {
            let id = row["room"].as_str().filter(|id| which(id, row))?;
            let at = rooms.find(id)?;
            let last = rooms.rows(&at.0, &at.1, &me, NEW, None).ok()?.0.iter().rev().find(|e| e.at as f64 <= drawn)?.n;
            rooms.seen(&at, &me, last, &names).then(|| title(&at.0, &at.1))
        }).collect()
    }

    /// His words in a shared room, as an answer to the row `to` if he gave one; none when the room is not shared. `from` none is an
    /// approved window, which does not speak for him here.
    pub(super) fn say_shared(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> Option<(u16, Value)> {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        let unavailable = (503, json!({"error": "The room did not answer. Look whether it is there before you send it again.", "code": "unknown"}));
        let (rooms, open) = match self.shared_write(&room, from, unavailable)? {
            Ok(open) => open,
            Err(refused) => return Some(refused),
        };
        let Some(from) = from else { return Some(err_json(403, HIS_PAGE)) };
        if let Some(there) = rooms.there(&open) { return Some(there); }
        let (p, at) = open;
        let Some(text) = trimmed_str(payload, "text").map(|t| t.replace('\u{a0}', " ")) else { return Some(err_json(400, "text is required")) };
        let request_id = match once_of(payload) {
            Some(once) => once.to_owned(),
            None => match fleetd_infra::crypto::random_bytes::<16>() { Ok(b) => fleetd_infra::crypto::hex_encode(&b), Err(e) => return Some(err_json(503, e.to_string())) },
        };
        let mentions = called(&p.1.calls, &fleetd_chat::address::strip_code_spans(&text));
        let post = Post::Message { body: text.clone(), mentions, reply_to: trimmed_str(payload, "to").map(str::to_owned), thread: false, attachments: vec![], meld: None, from: Speaker::default() };
        let (me, fresh) = (self.owner_name(), match fresh() { Ok(fresh) => fresh, Err(refused) => return Some(refused) });
        let typed = Typed { to: None, from: from.clone() };
        let said = fleetd_chat::post::typed_at_home(&self.store, &me, &at.id, &text, &typed, &fresh, || {
            let said = rooms.post_as(&p.0, &caller(me.clone(), from), Op::Post { room, request_id, post, mark: None }, fresh.clone());
            // No answer: it may stand. A second press finds the row of the first, which has a record of its own.
            let stands = match &said { Ok(entry) => entry.id.ends_with(&format!("-{fresh}")), Err(refused) => refused.0 == 503 };
            (said, stands)
        });
        Some(match said {
            Err(refused) => refused,
            Ok(entry) => {
                let row = ChatRow { id: fleetd_chat::post::home_row_id(&me, &entry.id), ..ChatRow::new(stamp(&entry), me, text.clone()) };
                let note = self.keep_typed(&row, &at.id, &text, Some(&typed)) + &self.posture_of(&text, Some(&typed));
                (200, noted(json!({"ok": true, "said": format!("Posted in {}.", title(&p, &at)), "room": at.id, "id": entry.id}), note))
            }
        })
    }
}

/// The room, and where it is when its home is far away; one beside us says nothing of that.
fn with_away(away: Option<Away>, mut room: Value) -> Value {
    if let Some(away) = away { room["away"] = json!({"host": away.host, "page": away.page, "since": away.since.map(crate::outward::pacific)}); }
    room
}

/// What stands around a room whose home is far away: where it is, since when that does not answer, and the way to write there.
pub(super) struct There { pub(super) on: String, pub(super) late: String, pub(super) write: String }

pub(super) fn there_html(away: &Value) -> Option<There> {
    let (host, page) = (esc(away["host"].as_str()?), esc(away["page"].as_str()?));
    Some(There {
        on: format!(" <small>on {host}</small>"),
        late: away["since"].as_str().map_or_else(String::new, |since| format!(r#"<p class="notice">No news from {host} since {}. This is how the room stood then.</p>"#, esc(since))),
        write: format!(r#"<p class="readonly"><a class="button" href="{page}" target="_blank" rel="noopener noreferrer">Write on {host}</a></p>"#),
    })
}

fn his(e: &Entry) -> bool { e.actor.sort == ActorSort::Person && e.actor.id == OWNER }

fn card_at(e: &Entry) -> Option<CardAt> { Some(CardAt { card_id: e.adds.card_id.clone().filter(|_| e.said.kind == Kind::Card)?, revision: e.adds.revision? }) }

fn card_id(p: &Project, e: &Entry, at: &CardAt) -> String { format!("{CARD}{}:{}:{}", p.0, e.room_id.as_deref().unwrap_or(""), at.card_id) }

fn words(e: &Entry, looks: &BTreeMap<u64, Look>) -> Option<String> { changed::words(e, looks.get(&e.n)) }

fn stamp(e: &Entry) -> String {
    let at = fleetd_infra::time::UtcTimestamp::from_unix_parts((e.at / 1000) as i64, (e.at % 1000) as u32 * 1_000_000);
    at.map_or_else(String::new, |at| at.to_string())
}

/// A row as a read line holds it ([`split_line`]); `who` beside it says where a name of two words ends.
fn line(e: &Entry, who: &str, said: &str) -> String { format!("{}Z {who}: {said}", stamp(e).get(11..16).unwrap_or("--:--")) }

/// Who said it, as the pages write him: never an agent as if it were a person, or another agent.
fn shown(p: &Project, names: &[String], actor: &Actor) -> String { fleetd_room::shown(&p.1.calls, names, &actor.sort, &actor.id, &actor.name) }

fn title((_, home): &(String, Home), room: &Room) -> String {
    if room.name == home.name { room.name.clone() } else { format!("{} \u{b7} {}", home.name, room.name) }
}

fn clip(text: &str) -> String { crate::look_home::clipped(&text.split_whitespace().collect::<Vec<_>>().join(" "), 60) }

/// Whose computer an agent runs on, who pays for it, and what became of the row since, and of the message it `answers`.
fn about(e: &Entry, look: Option<&Look>, answers: Option<&Look>) -> Option<String> {
    let on = e.adds.runs_on.as_ref().map(|on| format!("on {on}"));
    let paid = e.adds.paid_by.as_ref().map(|by| format!("paid by {by}"));
    Some([on, paid, changed::before(e, answers), changed::note(look), marks::note(look)].into_iter().flatten().collect::<Vec<_>>().join(", ")).filter(|words| !words.is_empty())
}

/// What stands under each row that called an agent, by the row's number: how the call stands while it has no end, or that a rule
/// of the project refused it. An agent that left the project owes nothing.
fn calls<'a>(rows: &'a [Entry], name_of: &impl Fn(&str) -> Option<&'a str>) -> BTreeMap<u64, Vec<Value>> {
    let (mut open, mut under) = (BTreeMap::new(), BTreeMap::<u64, Vec<Value>>::new());
    for e in rows {
        // New words for a message may call an agent more: the call stands under the message.
        let at = e.said.target.as_ref().and_then(|t| rows.iter().find(|r| r.id == *t)).unwrap_or(e);
        for item in &e.adds.work {
            match item {
                WorkItem::Queued { id, agent_id } => { if let Some(name) = name_of(agent_id) { open.insert(id, (at.n, e.at, name, None)); } }
                WorkItem::Accepted { id, .. } => { if let Some(call) = open.get_mut(id) { call.3 = Some(e.said.body.as_deref().map(clip).filter(|b| !b.is_empty())); } }
                WorkItem::Closed { id, .. } => {
                    // The kind of the row that closes tells the two cases apart, never its words: an agent that answered
                    // leaves the call as it is; one that closed it without an answer is said to have not answered here.
                    if let Some((n, _, name, _)) = open.remove(id) {
                        if !matches!(e.said.kind, Kind::Message | Kind::Answer) {
                            under.entry(n).or_default().push(json!({"note": format!("{name} did not answer")}));
                        }
                    }
                }
                WorkItem::Refused { .. } => {
                    let note = item.not_called(|ms| crate::outward::pacific(ms as f64 / 1000.0));
                    under.entry(at.n).or_default().push(json!({ "note": note }));
                }
                WorkItem::Told { .. } | WorkItem::Other(_) => {}
            }
        }
    }
    for (n, at, name, taken) in open.values() {
        let several = open.values().filter(|other| other.0 == *n).count() > 1;
        let waits = if several { format!("waiting for {name}") } else { "waiting".to_owned() };
        under.entry(*n).or_default().push(json!({"note": match taken { Some(Some(why)) => format!("taken by {name}, {why}"), Some(None) => format!("taken by {name}"), None => waits }, "since": at,
            "no": if several { format!("no answer from {name} for ") } else { "no answer for ".to_owned() }}));
    }
    under
}

/// Under a card: its choices while it is open, else what became of it.
fn card_under(e: &Entry, rows: &[Entry], p: &Project) -> Option<Value> {
    let at = card_at(e)?;
    let now = p.1.cards.iter().filter_map(card_at).find(|card| card.card_id == at.card_id);
    let answer = rows.iter().find(|r| r.said.kind == Kind::Answer && r.said.card_id.as_ref() == Some(&at.card_id));
    Some(match (now, answer) {
        (_, Some(r)) => json!({"note": format!("{} answered: {}", if his(r) { "You" } else { &r.actor.name }, r.said.choice.as_deref().unwrap_or("?"))}),
        (Some(now), None) if now == at => json!({"id": card_id(p, e, &at), "rev": at.revision, "who": shown(p, &[], &e.actor), "options": e.said.choices}),
        (Some(_), None) => json!({"note": "The question was changed since."}),
        (None, None) => json!({"note": "Closed."}),
    })
}

/// What stands `under` a row. Its page counts on by itself between two draws (console_shared.js). `may`: he answers a card here.
pub(super) fn under_html(under: &Value, may: bool) -> String {
    let parts: String = under.as_array().into_iter().flatten().map(|part| {
        if let (Some(root), Some(n)) = (part["thread"].as_str(), part["count"].as_u64()) {
            return format!(r#"<a data-thread href="?thread={}">{n} answer{}</a>"#, esc(root), if n == 1 { "" } else { "s" });
        }
        let Some(options) = part["options"].as_array() else {
            let since = part["since"].as_u64().map(|at| (at, ((now_s() - at as f64 / 1000.0).max(0.0) as u64)));
            let (note, no) = (part["note"].as_str().unwrap_or(""), part["no"].as_str().unwrap_or(""));
            return match since {
                Some((at, age)) => format!(r#"<small data-since="{at}" data-no="{}">{}</small>"#, esc(no), esc(&if age < NO_ANSWER_S { note.to_owned() } else { format!("{no}{}", span(age / 60)) })),
                None => format!("<small>{}</small>", esc(note)),
            };
        };
        let options: String = options.iter().filter_map(Value::as_str).map(|c| {
            let c = esc(c);
            if may { format!(r#"<li><button type="button" data-decide="verdict" data-choice="{c}">{c}</button></li>"#) } else { format!("<li>{c}</li>") }
        }).collect();
        format!(r#"<div class="card" data-id="{}" data-rev="{}" data-who="{}"><ul class="opts">{options}</ul></div>"#, esc(part["id"].as_str().unwrap_or("")), part["rev"], esc(part["who"].as_str().unwrap_or("")))
    }).collect();
    parts
}

/// As console_shared.js says it.
fn span(minutes: u64) -> String {
    match minutes { m if m < 120 => format!("{m} minutes"), m if m < 2880 => format!("{} hours", m / 60), m => format!("{} days", m / 1440) }
}
