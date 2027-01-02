
mod changed;
pub(super) mod find;
pub(super) mod marks;
mod rules;

use super::*;
use fleetd_chat::fleets::{listed_person, owner, owner_unproven, Away, ReadHome, Shared, OWNER};
use fleetd_room::{call_word, called, Actor, ActorSort, Answer, By, Caller, CardAt, DecisionMode, Entry, Home, Kind, Look, Op, Page, Post, Refusal, Reply, Room, Speaker, Turn, VoteStatus, WorkItem};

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

/// Who reads a shared room: as whom its home is asked, by which names a word there is to him, and what everybody of this Fleet is
/// called by his id there.
pub(super) struct Reader { me: Caller, names: Vec<String>, people: BTreeMap<String, String> }

impl Reader {
    fn is_owner(&self) -> bool { self.me.id == OWNER }
    fn wrote(&self, e: &Entry) -> bool { e.actor.sort == ActorSort::Person && e.actor.id == self.me.id }
}

/// `news` by the room's id, with the project and the names of his they were read for; `reading` is held by the one who asks the
/// homes for them, so that no older answer is kept over a newer one and no draw waits at `news` for a home far away.
pub(crate) struct Rooms { shared: Arc<Shared>, homes: Vec<(Arc<dyn ReadHome>, Mutex<Held>)>, news: Mutex<BTreeMap<String, (Project, Vec<String>, News)>>, reading: Mutex<()> }

/// Him, as far as it is known: his own device types, the hub's own address may be any program there.
fn caller(name: String, from: &Sender) -> Caller { if from.from == SentFrom::Hub { owner_unproven(name) } else { owner(name) } }

fn fresh() -> Result<String, Refused> { Shared::fresh().map_err(|why| err_json(503, why)) }

impl Rooms {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        let homes = [Some(Arc::clone(&shared) as Arc<dyn ReadHome>), shared.joined.clone()];
        Self { homes: homes.into_iter().flatten().map(|home| (home, Mutex::default())).collect(), shared, news: Mutex::default(), reading: Mutex::default() }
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
        let now = (fleetd_infra::time::now_epoch() * 1000.0) as u64;
        let expired = held.projects.iter().any(|p| p.1.votes.iter().any(|v| v.status == VoteStatus::Open && v.until <= now));
        if held.at.as_ref() == Some(&at) && !expired { return (held.projects.clone(), BTreeSet::new(), 0); }
        let (mut projects, mut failed, mut unread) = (vec![], BTreeSet::new(), 0);
        for name in &at.1 {
            match home.ask(name, &owner(OWNER.into()), Op::Home) {
                Ok(Reply::Said(Answer::Home(home))) => projects.push(Arc::new((name.clone(), *home))),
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

    /// [`Self::lookup`] of somebody else than the owner: his own rooms are those that the home beside us shows him, now and as
    /// himself, with his votes in them. One far away knows the owner alone.
    fn lookup_for(&self, me: &Caller, room: &str) -> SharedRoom {
        if matches!(self.lookup(room), SharedRoom::Ordinary) { return SharedRoom::Ordinary; }
        let Some(project) = self.shared.home.projects().into_iter().find(|p| ReadHome::keeps(&*self.shared, p, room)) else { return SharedRoom::Refused };
        match self.shared.ask(&project, me, Op::Home) {
            Ok(Reply::Said(Answer::Home(home))) => match home.rooms.iter().find(|r| r.id == room).cloned() {
                Some(r) => SharedRoom::Open(Arc::new((project, *home)), r),
                None => SharedRoom::Refused,
            },
            Ok(Reply::Said(Answer::No(Refusal::NotFound | Refusal::SignIn))) => SharedRoom::Refused,
            _ => SharedRoom::NotRead(project),
        }
    }

    /// The rooms of `project`, by its name at the home beside us, that this person may open there.
    fn rooms_for(&self, me: &Caller, project: &str) -> Vec<(Project, Room)> {
        if !self.shared.home.projects().iter().any(|p| p == project) { return Vec::new(); }
        let Ok(Reply::Said(Answer::Home(home))) = self.shared.ask(project, me, Op::Home) else { return Vec::new() };
        let p: Project = Arc::new((project.to_owned(), *home));
        p.1.rooms.iter().filter(|room| ReadHome::keeps(&*self.shared, project, &room.id)).map(|room| (Arc::clone(&p), room.clone())).collect()
    }

    /// Every room with its news, asked for again after its project moved or he read it, and how many projects did not answer.
    fn news(&self, names: &[String]) -> (Vec<(Project, Room, News)>, usize) {
        let (projects, _, unread) = self.projects();
        let _one = lock_unpoison(&self.reading);
        let held = {
            let mut held = lock_unpoison(&self.news);
            held.retain(|id, _| projects.iter().any(|p| p.1.rooms.iter().any(|room| room.id == *id)));
            held.clone()
        };
        let rooms = projects.iter().flat_map(|p| p.1.rooms.iter().map(move |room| (p, room))).map(|(p, room)| {
            let news = held.get(&room.id).filter(|h| Arc::ptr_eq(&h.0, p) && h.1 == names).map(|h| h.2.clone()).or_else(|| {
                let news = self.read_news(p, room, &owner(OWNER.into()), names)?;
                lock_unpoison(&self.news).insert(room.id.clone(), (Arc::clone(p), names.to_vec(), news.clone()));
                Some(news)
            });
            (Arc::clone(p), room.clone(), news.unwrap_or_default())
        }).collect();
        (rooms, unread)
    }

    fn read_news(&self, p: &Project, room: &Room, me: &Caller, names: &[String]) -> Option<News> {
        let read = self.read(p, room, me, 0)?;
        let mut got = self.rows(p, room, me, 1, None).ok()?;
        // Whether something he has not read stands before these rows.
        let before = |(rows, _, more): &(Vec<Entry>, BTreeMap<u64, Look>, bool)| *more && rows.first().is_some_and(|e| e.n > read);
        if before(&got) { got = self.rows(p, room, me, NEW, None).ok()?; }
        let (rows, looks, _) = &got;
        let new: Vec<String> = rows.iter().filter(|e| e.n > read && !(e.actor.sort == ActorSort::Person && e.actor.id == me.id)).filter_map(|e| words(e, looks)).collect();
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
        if me.id == OWNER { self.news(names); }
        done
    }

    /// What was counted last, at once: nobody is asked.
    pub(super) fn counted(&self) -> UnreadSummary {
        lock_unpoison(&self.news).values().fold(UnreadSummary::default(), |sum, (.., n)| UnreadSummary { unread: sum.unread + n.unread, mentions: sum.mentions + n.mentions, more: sum.more || n.more, not_read: 0 })
    }

    /// Each room as a row of the list, and how many projects did not answer.
    pub(super) fn listed(&self, names: &[String]) -> (Vec<Map<String, Value>>, usize) {
        let (rooms, unread) = self.news(names);
        (Self::as_listed(rooms), unread)
    }

    fn as_listed(rooms: Vec<(Project, Room, News)>) -> Vec<Map<String, Value>> {
        rooms.into_iter().map(|(p, room, news)| {
            let age = news.last.as_ref().map(|(at, _)| (now_s() - *at as f64 / 1000.0).max(0.0) as i64);
            json_map(json!({"room": room.id, "title": title(&p, &room), "rows": null, "owner_unread": false, "age_s": age, "spoke_s": age, "marked": true,
                "for_you": news.for_you(), "spoke": news.last.map_or_else(|| if news.read { "Nobody has written here yet" } else { "Not read yet" }.to_owned(), |(_, said)| said)}))
        }).collect()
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
            "votes": [], "vote_write": false,
            "lines": [], "kinds": [], "who": [], "ts": [], "ids": [], "reply_to": [], "quotes": [], "about": [], "reacts": [], "reactors": [], "under": [], "take_back": [],
            "owner_names": names, "full": full, "tome": tome, "thread": thread, "dm": false, "marked": true, "seat": null}))
    }

    /// An opened room as `room_view` gives one, with what only a shared room has beside each row: `who` says it, `about` them,
    /// and what stands `under` it.
    pub(super) fn opened(&self, (p, room): &(Project, Room), reader: &Reader, count: usize, (full, tome): (bool, bool), thread: Option<&str>) -> Value {
        let names = reader.names.as_slice();
        let news = || if reader.is_owner() { self.news(names).0.into_iter().find(|n| n.1.id == room.id).map(|n| n.2) } else { self.read_news(p, room, &reader.me, names) };
        let for_you = if thread.is_some() { News::default() } else { news().unwrap_or_default() }.for_you();
        let (read, away) = (self.rows(p, room, &reader.me, count, thread), self.away(&p.0, &room.id));
        let not_read = read.is_err();
        let (rows, looks, more) = read.unwrap_or_default();
        let agents: BTreeMap<&str, String> = p.1.agents.iter().map(|a| (a.id.as_str(), fleetd_room::shown(&p.1.calls, names, &ActorSort::Agent, &a.id, &a.name))).collect();
        let name_of = |id: &str| agents.get(id).map(String::as_str);
        let who = |e: &Entry| shown(p, names, &e.actor);
        let mut under = calls(&rows, &name_of);
        let mut drawn: Vec<(&Entry, String, &str)> = rows.iter().filter(|e| thread.is_some() || e.adds.root.is_none()).filter_map(|e| Some((e, words(e, &looks)?))).map(|(e, said)| {
            let kind = if reader.wrote(e) { "mine" } else if fleetd_chat::address::mentions_any(&said, names) { "you to-owner" } else { "" };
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
            let card = card_under(e, &rows, p, reader).map(|card| match card["options"].as_array().filter(|_| away.is_some()) {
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
        let person = |id: &str| reader.people.get(id).cloned().unwrap_or_else(|| Some(anyone(id)).filter(|name| name != id || !fleetd_infra::people_list::is_id(id)).unwrap_or_else(|| "somebody who left".to_owned()));
        let signs = |e: &Entry| marks::signs(looks.get(&e.n), &|id| person(id));
        // A message he may take back: one he wrote, or any that stands in a room that is not a private talk when he is the
        // owner — the room's rules judge the press again, as they do his words.
        let take_back = |e: &Entry| {
            e.said.kind == Kind::Message
                && looks.get(&e.n).is_none_or(|look| look.deleted_by.is_none())
                && (reader.wrote(e) || (reader.is_owner() && room.only.is_none()))
        };
        // What to write to call each of them.
        let mut calls: Vec<String> = p.1.agents.iter().filter_map(|a| call_word(&p.1.calls, &a.id, &a.name)).map(|word| word.replace(' ', "\u{a0}")).collect();
        calls.sort();
        // Each agent of this room, and until when it is quiet; none of a home far away, which may not know the word.
        let now = (fleetd_infra::time::now_epoch() * 1000.0) as u64;
        let quiet = |id: &str| p.1.quiet.get(&room.id).and_then(|q| q.get(id)).filter(|until| **until > now);
        let mute: Vec<Value> = p.1.agents.iter().filter(|a| reader.is_owner() && away.is_none() && room.only.as_ref().is_none_or(|only| only.contains(&a.id)))
            .map(|a| json!([a.id, agents[a.id.as_str()], quiet(&a.id).map(|until| crate::outward::pacific(*until as f64 / 1000.0))])).collect();
        let votes: Vec<Value> = p.1.votes.iter().filter(|v| v.room_id == room.id).map(|v| {
            let status = match v.status {
                VoteStatus::Open => "open",
                VoteStatus::Winner => "winner",
                VoteStatus::Tie => "tie",
                VoteStatus::NoVotes => "no_votes",
                VoteStatus::NoConsensus => "no_consensus",
            };
            let decides = match v.mode {
                DecisionMode::One => format!("{} decides: that choice wins.", v.decider.as_deref().map_or_else(|| "Who asked".to_owned(), person)),
                DecisionMode::Majority => format!("Wins with more than half of {}.", v.eligible),
                DecisionMode::Unanimous => format!("Wins when all {} choose it.", v.eligible),
            };
            let choices: Vec<Value> = v.choices.iter().enumerate().map(|(i, c)| {
                let who: Vec<String> = v.ballots.iter().filter(|b| b.choice == *c).map(|b| person(&b.by)).collect();
                json!({"choice": c, "count": v.counts.get(i).copied().unwrap_or(0), "who": who})
            }).collect();
            json!({
                "id": v.vote_id,
                "body": v.body,
                "choices": choices,
                "until": v.until,
                "until_text": crate::outward::pacific(v.until as f64 / 1000.0),
                "status": status,
                "winner": v.winner,
                "mine": v.mine,
                "can_vote": away.is_none() && v.can_vote,
                "decides": decides,
            })
        }).collect();
        let vote_write = away.is_none();
        with_away(away, json!({"mute": mute, "votes": votes, "vote_write": vote_write, "name": room.id, "title": title(p, room), "shared": true, "total": total, "last": count, "for_you": for_you, "up_to": rows.last().map(|e| e.n), "not_read": not_read, "calls": calls,
            "lines": drawn.iter().map(|(e, said, _)| line(e, &who(e), said)).collect::<Vec<_>>(), "kinds": drawn.iter().map(|d| d.2).collect::<Vec<_>>(),
            "who": each(&|e| json!(who(e))), "ts": each(&|e| json!(stamp(e))), "ids": each(&|e| json!(e.id)),
            "reply_to": each(&|e| json!(parent(e).map(|r| &r.id))),
            // Under its own message an answer need not repeat it.
            "quotes": each(&|e| parent(e).filter(|r| thread.is_none_or(|root| r.id != root)).map_or(Value::Null, |r| json!([who(r), clip(&words(r, &looks).unwrap_or_default())]))),
            "about": each(&|e| json!(about(e, looks.get(&e.n), parent(e).and_then(|r| looks.get(&r.n))))), "reacts": each(&|e| signs(e).0), "reactors": each(&|e| signs(e).1), "under": each(&|e| json!(under.get(&e.n))),
            "take_back": each(&|e| json!(take_back(e))),
            "owner_names": names, "full": full, "tome": tome, "thread": thread, "dm": false, "marked": true, "seat": null}))
    }

    /// Only the local home knows this console's owner.
    pub(crate) fn unanswered(&self) -> (Vec<Value>, usize) {
        let me = owner(OWNER.into());
        let (mut found, mut unread) = (Vec::new(), 0);
        let mut left = PAGES;
        for project in self.shared.home.projects().into_iter().take(PAGES) {
            let home = match self.shared.ask(&project, &me, Op::Home) {
                Ok(Reply::Said(Answer::Home(home))) => home,
                // Not there, or not for him: nothing waits there this sweep could see.
                Ok(Reply::Said(Answer::No(Refusal::NotFound | Refusal::SignIn))) => continue,
                _ => {
                    unread += 1;
                    continue;
                }
            };
            let p = Arc::new((project, *home));
            for room in &p.1.rooms {
                if room.only.as_ref().is_some_and(|ids| !ids.contains(&me.id)) { continue; }
                if left == 0 { break; }
                left -= 1;
                let op = Op::Page { room: Some(room.id.clone()), feed: false, page: Page { limit: Some(200), from: None } };
                let page = match self.shared.ask(&p.0, &me, op) {
                    Ok(Reply::Said(Answer::Page(page))) => page,
                    Ok(Reply::Said(Answer::No(Refusal::NotFound | Refusal::SignIn))) => continue,
                    _ => {
                        unread += 1;
                        continue;
                    }
                };
                for row in fleetd_room::owed(room, &me.id, &page).into_iter().rev().take(NEW) {
                    let Some(text) = words(row, &page.looks) else { continue };
                    found.push((row.at, row.n, json!({
                        "href": find::href(&room.id, &row.id, row.adds.root.as_deref()),
                        "title": clip(&text), "room": title(&p, room), "by": shown(&p, &[], &row.actor),
                    })));
                }
            }
            if left == 0 { break; }
        }
        found.sort_by_key(|(at, n, _)| std::cmp::Reverse((*at, *n)));
        (found.into_iter().take(NEW).map(|(_, _, item)| item).collect(), unread)
    }

    /// The open cards of agents in these rooms, as the cards of his own agents are read; those of a home far away are answered there.
    pub(crate) fn cards(&self) -> Vec<Value> {
        self.projects().0.iter().filter(|p| self.away(&p.0, "").is_none()).flat_map(|p| p.1.cards.iter().filter_map(|e| agent_card(p, e))).collect()
    }

    /// His answer to one of [`Self::cards`]; none for any other card. The same answer pressed again is the same answer.
    pub(crate) fn answer(&self, id: &str, choice: &str, comment: &str, rev: Option<u64>, me: &str, from: Option<&Sender>) -> Option<(u16, Value)> {
        self.answer_as(id, choice, comment, rev, |_, _| Ok(caller(me.to_owned(), from.ok_or_else(|| err_json(403, HIS_PAGE))?)))
    }

    fn answer_as(&self, id: &str, choice: &str, comment: &str, rev: Option<u64>, who: impl FnOnce(&str, &str) -> Result<Caller, Refused>) -> Option<(u16, Value)> {
        let (at, card) = id.strip_prefix(CARD)?.rsplit_once(':')?;
        let (project, room) = at.split_once(':')?;
        let done = || {
            let me = who(project, room)?;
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

    /// `me` asks a vote in this room, or presses one choice of it, or another one until its end: what this Fleet's console says he is.
    fn vote(&self, at: &(Project, Room), me: &Caller, payload: &Map<String, Value>) -> (u16, Value) {
        let request_id = match once_of(payload) {
            Some(once) => once.to_owned(),
            None => match fresh() { Ok(id) => id, Err(refused) => return refused },
        };
        if let Some(vote_id) = trimmed_str(payload, "vote_id") {
            let Some(choice) = trimmed_str(payload, "choice") else { return err_json(400, "choice is required") };
            let post = Post::Ballot { vote_id: vote_id.to_owned(), choice: choice.to_owned() };
            if let Err(refused) = self.post(&at.0.0, me, Op::Post { room: at.1.id.clone(), request_id, post, mark: None }) { return refused; }
            return (200, json!({"ok": true, "said": format!("Voted for {choice}."), "vote_id": vote_id, "choice": choice}));
        }
        let Some(body) = trimmed_str(payload, "body") else { return err_json(400, "body is required") };
        let choices = match parse_vote_choices(payload.get("choices")) {
            Ok(choices) => choices,
            Err(why) => return err_json(400, why),
        };
        let now = (fleetd_infra::time::now_epoch() * 1000.0) as u64;
        let until = match (payload.get("until").and_then(Value::as_u64), payload.get("for").and_then(Value::as_u64)) {
            (Some(until), _) => until,
            (None, Some(minutes)) => now.saturating_add(minutes.saturating_mul(60_000)),
            _ => return err_json(400, "Say how long the vote stays open."),
        };
        let post = Post::Vote { body: body.to_owned(), choices, until };
        let entry = match self.post(&at.0.0, me, Op::Post { room: at.1.id.clone(), request_id, post, mark: None }) {
            Ok(entry) => entry,
            Err(refused) => return refused,
        };
        let until_text = crate::outward::pacific(until as f64 / 1000.0);
        (200, json!({"ok": true, "said": format!("Vote opened until {until_text}."), "vote_id": entry.id}))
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
            Refusal::Bad(why) if why == "voting has ended" => err_json(409, "This vote has ended. Nothing was sent."),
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

    fn caller(&self, from: &Sender) -> Result<Caller, Refused> { Ok(caller(self.signs(Some(from))?, from)) }

    /// Who reads the shared rooms by these eyes: the owner, or whoever the list gives this id now; None for anybody else.
    pub(super) fn reader(&self, by: &Eyes) -> Option<Reader> {
        let listed = self.listed_people();
        let me = if by.whose.is_owner() { owner(self.owner_name()) } else {
            let one = listed.iter().find(|one| Viewer::of(&crate::people::someone(one)) == by.whose)?;
            listed_person(&one.id, &one.name)?
        };
        let people = listed.into_iter().map(|one| (one.id, one.name)).chain([(OWNER.to_owned(), self.owner_name())]).collect();
        Some(Reader { me, names: by.names.clone(), people })
    }

    /// The rooms this Fleet itself keeps of the project in which `who` holds his role, for as far as the home lets him in.
    pub(super) fn kept_rooms(&self, who: &fleetd_room::people::Person, project: &str) -> Vec<String> {
        let Some(rooms) = self.shared.get().filter(|rooms| !rooms.shared.home.projects().is_empty()) else { return Vec::new() };
        let kept = || fleetd_chat::shared_rooms::kept_as(&fleetd_chat::owner_cards::registered_projects(self.store.fleet_global())?, project);
        let (Some(project), Some(me)) = (kept(), listed_person(&who.id, &who.name)) else { return Vec::new() };
        rooms.rooms_for(&me, &project).into_iter().map(|(_, room)| room.id).collect()
    }

    /// How `room` stands for whoever reads by these eyes; one that is not open to him is refused.
    pub(super) fn shared_at(&self, by: &Eyes, room: &str) -> Option<(&Rooms, SharedRoom)> {
        if by.whose.is_owner() { return self.shared_lookup(room); }
        let rooms = self.shared.get()?;
        let found = match self.reader(by).filter(|_| by.sees(room)) {
            Some(reader) => rooms.lookup_for(&reader.me, room),
            None if matches!(rooms.lookup(room), SharedRoom::Ordinary) => SharedRoom::Ordinary,
            None => SharedRoom::Refused,
        };
        Some((rooms, found))
    }

    /// The shared rooms as rows of the list, and how many projects did not answer.
    pub(super) fn shared_listed(&self, by: &Eyes) -> (Vec<Map<String, Value>>, usize) {
        let Some(rooms) = self.shared.get() else { return (Vec::new(), 0) };
        if by.whose.is_owner() { return rooms.listed(&by.names); }
        let Some(reader) = self.reader(by) else { return (Vec::new(), 0) };
        let open = by.open.iter().flatten().filter(|(_, open)| open.kept).filter_map(|(room, _)| match rooms.lookup_for(&reader.me, room) {
            SharedRoom::Open(p, r) => Some((rooms.read_news(&p, &r, &reader.me, &reader.names).unwrap_or_default(), p, r)),
            _ => None,
        });
        (Rooms::as_listed(open.map(|(news, p, r)| (p, r, news)).collect()), 0)
    }

    /// The room a press of somebody else than the owner is for, where it is one this Fleet keeps and open to him, and he in it.
    fn person_at(&self, room: &str, from: &Sender) -> Result<(&Rooms, (Project, Room), Eyes, Caller), Refused> {
        let by = self.eyes(&from.who);
        let not_his = || err_json(403, "This is not open to you. Nothing was sent.");
        let me = self.reader(&by).ok_or_else(not_his)?.me;
        match self.shared_at(&by, room) {
            Some((rooms, SharedRoom::Open(p, r))) => Ok((rooms, (p, r), by, me)),
            Some((_, SharedRoom::NotRead(_))) => Err(err_json(503, "The room did not answer. Nothing was sent.")),
            _ => Err(not_his()),
        }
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

    /// A person's choice on a current question, read from the home under his own name. Ordinary cards stay with DecisionStore.
    pub(super) fn answer_shared(&self, payload: &Row, from: &Sender) -> Option<(u16, Value)> {
        let id = trimmed_field(payload, "id");
        if !id.starts_with(CARD) { return None; }
        let refused = || err_json(403, "This does not wait for an answer of yours. Nothing was answered.");
        let Some(rooms) = self.shared.get() else { return Some(refused()) };
        let rev = payload.get("rev").and_then(Value::as_u64);
        let who = |project: &str, room: &str| {
            let (_, (p, r), by, me) = self.person_at(room, from)?;
            if p.0 != project || !self.may_answer_here(&by, room) { return Err(refused()); }
            let open = p.1.cards.iter().find(|e| e.room_id.as_ref() == Some(&r.id) && card_at(e).is_some_and(|at| card_id(&p, e, &at) == id));
            let Some(e) = open.filter(|e| everyday(&p, e)) else { return Err(refused()) };
            if rev != e.adds.revision { return Err(err_json(409, "Read the current question, then answer.")); }
            Ok(me)
        };
        Some(rooms.answer_as(&id, &trimmed_field(payload, "choice"), &trimmed_field(payload, "comment"), rev, who).unwrap_or_else(refused))
    }

    /// His press on a sign in a shared room; none when the room is not shared.
    pub(super) fn react_shared(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> Option<(u16, Value)> {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        let (rooms, at, me) = if let Some(from) = from.filter(|from| !from.is_his()) {
            let (rooms, at, by, me) = match self.person_at(&room, from) { Ok(at) => at, Err(refused) => return Some(refused) };
            if !by.writes(&room) { return Some(err_json(403, NOT_YOURS)); }
            (rooms, at, me)
        } else {
            let (rooms, at) = match self.shared_write(&room, from, err_json(503, "The room did not answer."))? {
                Ok(open) => open,
                Err(refused) => return Some(refused),
            };
            let Some(from) = from else { return Some(err_json(403, HIS_PAGE)) };
            let me = match self.caller(from) { Ok(me) => me, Err(refused) => return Some(refused) };
            (rooms, at, me)
        };
        if let Some(there) = rooms.there(&at) { return Some(there); }
        Some(rooms.press(&at, &me, &trimmed_field(payload, "id"), &trimmed_field(payload, "emoji")))
    }

    /// His press that keeps one agent quiet in a shared room `for` so many minutes, or with 0 lets it speak again. Who may
    /// write there is asked as for his words. The rules ask only who he is, so here his own device is asked for: at the hub's
    /// own address any program may press.
    pub(crate) fn quiet(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        let (rooms, at) = match self.shared_write(&room, from, err_json(503, "The room did not answer. Nothing was changed.")) {
            Some(Ok(open)) => open,
            Some(Err(refused)) => return refused,
            None => return err_json(404, "Only a shared room has this. Nothing was changed."),
        };
        let Some(from) = from else { return err_json(403, HIS_PAGE) };
        if let Some(there) = rooms.there(&at) { return there; }
        let me = match self.caller(from) { Ok(me) => me, Err(refused) => return refused };
        if from.from == SentFrom::Hub { return err_json(403, HIS_DEVICE); }
        let (Some(agent), Some(minutes)) = (trimmed_str(payload, "agent"), payload.get("for").and_then(Value::as_u64)) else { return err_json(400, "Say which agent, and for how many minutes.") };
        let now = (fleetd_infra::time::now_epoch() * 1000.0) as u64;
        let until = if minutes == 0 { 0 } else { now.saturating_add(minutes.saturating_mul(60_000)) };
        let request_id = match fresh() { Ok(id) => id, Err(refused) => return refused };
        let post = Post::Quiet { agent_id: agent.to_owned(), until };
        if let Err(refused) = rooms.post(&at.0.0, &me, Op::Post { room: at.1.id.clone(), request_id, post, mark: None }) { return refused; }
        let name = at.0.1.agents.iter().find(|a| a.id == agent).map_or_else(|| agent.to_owned(), |a| fleetd_room::shown(&at.0.1.calls, &self.owner_names(), &ActorSort::Agent, &a.id, &a.name));
        let said = if until == 0 { format!("{name} may speak again.") } else { format!("{name} is quiet here until {}.", crate::outward::pacific(until as f64 / 1000.0)) };
        (200, json!({"ok": true, "said": said}))
    }

    /// His press that takes back one message of a shared room: its author, or the owner where the room's rules let him keep
    /// order — the same judgment its words are posted under. Like a mute, his own device is asked for: at the hub's own
    /// address any program may press, and a person of the list takes back only in a room that is open to him to write.
    pub(crate) fn take_back(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        let (rooms, at, me) = if let Some(from) = from.filter(|from| !from.is_his()) {
            let (rooms, at, by, me) = match self.person_at(&room, from) { Ok(at) => at, Err(refused) => return refused };
            if !by.writes(&room) { return err_json(403, NOT_YOURS); }
            (rooms, at, me)
        } else {
            let (rooms, at) = match self.shared_write(&room, from, err_json(503, "The room did not answer. Nothing was taken back.")) {
                Some(Ok(open)) => open,
                Some(Err(refused)) => return refused,
                None => return err_json(404, "Only a shared room has this. Nothing was taken back."),
            };
            let Some(from) = from else { return err_json(403, HIS_PAGE) };
            let me = match self.caller(from) { Ok(me) => me, Err(refused) => return refused };
            if from.from == SentFrom::Hub { return err_json(403, HIS_DEVICE); }
            (rooms, at, me)
        };
        if let Some(there) = rooms.there(&at) { return there; }
        let Some(id) = trimmed_str(payload, "id") else { return err_json(400, "id is required") };
        let request_id = match fresh() { Ok(id) => id, Err(refused) => return refused };
        let post = Post::Delete { target: id.to_owned(), from: Speaker::default() };
        match rooms.post(&at.0.0, &me, Op::Post { room: at.1.id.clone(), request_id, post, mark: None }) {
            Ok(_) => (200, json!({"ok": true, "said": "Taken back.", "room": at.1.id})),
            Err(refused) => refused,
        }
    }

    /// His press to ask a vote or cast/change a ballot in a shared room. Strictly his own signed-in device (`by_hand`). Somebody
    /// else presses as himself: who he is says the list, never what was sent, and whether he may vote the room's home.
    pub(crate) fn vote(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        if let Some(from) = from.filter(|from| !from.is_his()) {
            let (rooms, at, by, me) = match self.person_at(&room, from) { Ok(at) => at, Err(refused) => return refused };
            if !by.writes(&room) { return err_json(403, "You can read here. Voting was not given to you. Nothing was sent."); }
            return rooms.vote(&at, &me, payload);
        }
        let (rooms, at) = match self.shared_write(&room, from, err_json(503, "The room did not answer. Nothing was sent.")) {
            Some(Ok(open)) => open,
            Some(Err(refused)) => return refused,
            None => return err_json(404, "Only a shared room has this. Nothing was sent."),
        };
        let Some(from) = from else { return err_json(403, HIS_PAGE) };
        if let Some(there) = rooms.there(&at) { return there; }
        let me = match self.caller(from) { Ok(me) => me, Err(refused) => return refused };
        if from.from == SentFrom::Hub { return err_json(403, HIS_DEVICE); }
        rooms.vote(&at, &me, payload)
    }

    /// His read mark in a shared room, moved over the rows his page had; none when the room is not shared. Only a device of his
    /// own moves it: at the hub's own address any program may have opened the page.
    pub(super) fn read_shared(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> Option<(u16, Value)> {
        let room = roomname::key(&self.settings, &trimmed_field(payload, "room"));
        if let Some(from) = from.filter(|from| !from.is_his()) {
            if matches!(self.shared_lookup(&room)?.1, SharedRoom::Ordinary) { return None; }
            let (rooms, (p, r), _, me) = match self.person_at(&room, from) { Ok(at) => at, Err(refused) => return Some(refused) };
            let up_to = payload.get("rows").and_then(Value::as_u64).unwrap_or(p.1.head);
            return Some(match rooms.read(&p, &r, &me, up_to) {
                Some(read) => (200, json!({"ok": true, "said": format!("Marked {} read.", title(&p, &r)), "room": r.id, "read": read})),
                None => err_json(503, "The room did not answer. Nothing was marked."),
            });
        }
        let (rooms, at) = match self.shared_write(&room, from, err_json(503, "The room did not answer. Nothing was marked."))? {
            Ok(open) => open,
            Err(refused) => return Some(refused),
        };
        let up_to = payload.get("rows").and_then(Value::as_u64).unwrap_or(at.0.1.head);
        let Some(from) = from.filter(|f| f.from != SentFrom::Hub) else { return Some((200, json!({"ok": true, "said": "It stays new until you read it on your phone or laptop, signed in.", "room": at.1.id}))) };
        let me = match self.caller(from) { Ok(me) => me, Err(refused) => return Some(refused) };
        let done = rooms.seen(&at, &me, up_to, &self.owner_names());
        Some(if done { (200, json!({"ok": true, "said": format!("Marked {} read.", title(&at.0, &at.1)), "room": at.1.id, "read": up_to})) } else { err_json(503, "The room did not answer. Nothing was marked.") })
    }

    /// Every shared room `which` names, read up to its last row at `drawn` (ms), on a device of his own. -> their titles.
    pub(super) fn read_shared_tab(&self, by: &Eyes, drawn: f64, from: Option<&Sender>, which: impl Fn(&str, &Map<String, Value>) -> bool) -> Vec<String> {
        if self.shared.get().is_none() || from.is_none_or(|f| f.from == SentFrom::Hub) { return vec![]; }
        let Some(reader) = self.reader(by) else { return vec![] };
        self.shared_listed(by).0.iter().filter_map(|row| {
            let id = row["room"].as_str().filter(|id| which(id, row))?;
            let (rooms, SharedRoom::Open(p, r)) = self.shared_at(by, id)? else { return None };
            let at = (p, r);
            let last = rooms.rows(&at.0, &at.1, &reader.me, NEW, None).ok()?.0.iter().rev().find(|e| e.at as f64 <= drawn)?.n;
            rooms.seen(&at, &reader.me, last, &reader.names).then(|| title(&at.0, &at.1))
        }).collect()
    }

    /// The words of somebody the owner's list gives a role in the project, in a room this Fleet keeps for it, as himself. He calls
    /// `agents`, as in an ordinary room; whom he may not is told before anything is kept, and the home judges the call again.
    pub(super) fn person_writes(&self, room: &str, agents: &[String], payload: &Map<String, Value>, from: &Sender) -> (u16, Value) {
        let (rooms, (p, at), _, me) = match self.person_at(room, from) { Ok(open) => open, Err(refused) => return refused };
        let text = match visitor::his_text(payload) { Ok(text) => text.replace('\u{a0}', " "), Err(refused) => return refused };
        let post = message(&self.store, &p, &text, payload);
        let Post::Message { mentions, .. } = &post else { return err_json(400, "text is required") };
        if agents.is_empty() && !mentions.is_empty() { return visitor::not_his_to_call(&mentions[0], agents); }
        if let Some(refused) = self.on_his_own_plan(&from.who, agents, &agents.iter().filter(|seat| mentions.contains(seat)).collect::<Vec<_>>()) { return refused; }
        let request_id = match once_of(payload).map_or_else(fresh, |once| Ok(once.to_owned())) { Ok(id) => id, Err(refused) => return refused };
        match rooms.post(&p.0, &me, Op::Post { room: at.id.clone(), request_id, post, mark: None }) {
            Ok(entry) => (200, json!({"ok": true, "said": format!("Posted in {}.", title(&p, &at)), "room": at.id, "id": entry.id})),
            Err(refused) => refused,
        }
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
        let post = message(&self.store, &p, &text, payload);
        let (me, fresh) = match self.signs(Some(from)).and_then(|me| Ok((me, fresh()?))) { Ok(both) => both, Err(refused) => return Some(refused) };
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
                let note = self.keep_typed(&row, &at.id, &text, Some(&typed));
                (200, noted(json!({"ok": true, "said": format!("Posted in {}.", title(&p, &at)), "room": at.id, "id": entry.id}), note))
            }
        })
    }
}

/// `text` as a message of this room, an answer to the row `to` if one is given, with the agents it calls.
fn message(store: &ChatStore, p: &Project, text: &str, payload: &Map<String, Value>) -> Post {
    let mentions = called(&calls_now(store, p), &fleetd_chat::address::strip_code_spans(text));
    Post::Message { body: text.to_owned(), mentions, reply_to: trimmed_str(payload, "to").map(str::to_owned), thread: false, attachments: vec![], meld: None, from: Speaker::default() }
}

/// The words this home's agents answer to.
fn calls_now(store: &ChatStore, p: &Project) -> fleetd_room::Calls {
    let mut calls = p.1.calls.clone();
    for agent in p.1.agents.iter().filter(|a| a.fleet_id == fleetd_room::LOCAL_FLEET_ID) {
        for word in [&agent.id, &agent.name] {
            let now = fleetd_seats::record::current_name(store.fleet_global(), &store.global_dir, (*word).to_owned());
            if now != *word {
                calls.entry(fleetd_room::word_key(&now)).or_insert(Some(agent.id.clone()));
            }
        }
    }
    calls
}

/// The room, and where it is when its home is far away; one beside us says nothing of that.
fn with_away(away: Option<Away>, mut room: Value) -> Value {
    if let Some(away) = away { room["away"] = json!({"host": away.host, "page": away.page, "since": away.since.map(crate::outward::pacific)}); }
    room
}

/// What stands around a room whose home is far away: where it is, since when that does not answer, and the way to write there.
pub(super) struct There { pub(super) on: String, pub(super) late: String, pub(super) write: String }

/// Validates an external page URL: only `http://` or `https://`, with no whitespace or control characters.
fn http_url(url: &str) -> Option<&str> {
    let ok = (url.starts_with("http://") || url.starts_with("https://"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace());
    ok.then_some(url)
}

fn parse_vote_choices(raw: Option<&Value>) -> Result<Vec<String>, &'static str> {
    let list: Vec<String> = match raw {
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else { return Err("choices must be strings"); };
                out.push(s.trim().to_owned());
            }
            out
        }
        Some(Value::String(s)) => {
            let sep = if s.contains('\n') { '\n' } else { ',' };
            s.split(sep).map(|c| c.trim().to_owned()).filter(|c| !c.is_empty()).collect()
        }
        _ => return Err("choices is required: 2 to 10 choices"),
    };
    if list.len() < 2 { return Err("a vote has 2 to 10 distinct, nonempty choices"); }
    Ok(list)
}

pub(super) fn there_html(away: &Value) -> Option<There> {
    let (host, page) = (esc(away["host"].as_str()?), esc(away["page"].as_str().and_then(http_url)?));
    Some(There {
        on: format!(" <small>on {host}</small>"),
        late: away["since"].as_str().map_or_else(String::new, |since| format!(r#"<p class="notice">No news from {host} since {}. This is how the room stood then.</p>"#, esc(since))),
        write: format!(r#"<p class="readonly"><a class="button" href="{page}" target="_blank" rel="noopener noreferrer">Write on {host}</a></p>"#),
    })
}

/// The vote cards of a shared room: local interactive presses when open and `may_write`, read-only with final counts when
/// closed, and read-only with a "vote there" link when kept by another home.
pub(super) fn votes_html(room: &Value, may_write: bool) -> String {
    let votes = room["votes"].as_array().map_or(&[][..], Vec::as_slice);
    if votes.is_empty() { return String::new(); }
    let away = room["away"].is_object();
    let away_page = room["away"]["page"].as_str().and_then(http_url);
    let interactive = may_write && !away && truthy(room.get("vote_write"));
    let room_name = room["name"].as_str().unwrap_or("");
    let mut ordered: Vec<&Value> = votes.iter().collect();
    ordered.reverse();
    ordered.sort_by_key(|v| v["status"].as_str() != Some("open"));
    let mut cards = String::new();
    for v in ordered {
        let id = v["id"].as_str().unwrap_or("");
        let body = v["body"].as_str().unwrap_or("");
        let status = v["status"].as_str().unwrap_or("open");
        let until_text = v["until_text"].as_str().unwrap_or("");
        let mine = v["mine"].as_str();
        let winner = v["winner"].as_str();
        // In the words of the site's own card of a vote.
        let meta = match status {
            "open" => match mine {
                Some(m) => format!("Open until {} \u{b7} Your choice: {}", esc(until_text), esc(m)),
                None => format!("Open until {}", esc(until_text)),
            },
            "winner" => format!("Ended: {} won.", esc(winner.unwrap_or("?"))),
            "tie" => "Ended in a tie.".to_owned(),
            "no_votes" => "Ended: nobody voted.".to_owned(),
            _ => "Ended without a decision.".to_owned(),
        };
        let who = |c: &Value| c["who"].as_array().filter(|who| !who.is_empty()).map_or_else(String::new, |who| format!(r#" <small class="vote-who">{}</small>"#, esc(&who.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))));
        let choices = v["choices"].as_array().map_or(&[][..], Vec::as_slice);
        let can_press = interactive && status == "open" && truthy(v.get("can_vote"));
        let body_html = if can_press {
            let btns: String = choices.iter().map(|c| {
                let text = c["choice"].as_str().unwrap_or("");
                let count = c["count"].as_u64().unwrap_or(0);
                let pressed = if mine == Some(text) { r#" aria-pressed="true""# } else { "" };
                format!(r#"<button name="choice" value="{}"{pressed} data-busy="Voting…">{} <small>({count})</small>{}</button>"#, esc(text), esc(text), who(c))
            }).collect();
            format!("{}{btns}{}", crate::press::form("/api/owner/chat/vote", &format!("vote-{id}"), &json!({"room": room_name, "vote_id": id})), crate::press::END)
        } else {
            let items: String = choices.iter().map(|c| {
                let text = c["choice"].as_str().unwrap_or("");
                let count = c["count"].as_u64().unwrap_or(0);
                let cls = if winner == Some(text) { r#" class="win""# } else if mine == Some(text) { r#" class="mine""# } else { "" };
                format!("<li{cls}><span>{}</span> <small>({count})</small>{}</li>", esc(text), who(c))
            }).collect();
            let there = away_page.map_or_else(String::new, |page| format!(r#"<p class="vote-there"><a class="button" href="{}" target="_blank" rel="noopener noreferrer">vote there</a></p>"#, esc(page)));
            format!(r#"<ul class="vote-opts">{items}</ul>{there}"#)
        };
        cards += &format!(r#"<div class="vote-card" data-vote="{}" data-status="{}"><p class="vote-q"><b>{}</b> <small class="vote-meta">{meta}</small></p>{body_html}<small class="vote-meta">{} Everybody in the room sees who chose what. A vote grants no right by itself.</small></div>"#, esc(id), esc(status), esc(body), esc(v["decides"].as_str().unwrap_or("")));
    }
    format!(r#"<div class="votes" data-v="{}">{cards}</div>"#, esc(&room["votes"].to_string()))
}

/// The form to open a new vote in a shared room that this Fleet keeps, for the owner beside his writing box, and for whoever else may.
pub(super) fn ask_vote_html(room: &Value, may_write: bool) -> String {
    if !may_write || !truthy(room.get("shared")) || room["away"].is_object() || !truthy(room.get("vote_write")) {
        return String::new();
    }
    let room_name = room["name"].as_str().unwrap_or("");
    format!(
        r#"<details class="ask-vote"><summary>Ask a vote</summary>{}<label>Question <input name="body" required placeholder="Which name?"></label><label>Choices <textarea name="choices" rows="2" required placeholder="One choice per line (2 to 10)"></textarea></label><label>Open for <select name="for" data-as="number"><option value="15">15 minutes</option><option value="60" selected>1 hour</option><option value="240">4 hours</option><option value="1440">1 day</option><option value="4320">3 days</option><option value="10080">7 days</option></select></label><button data-busy="Opening…">Ask vote</button>{}</details>"#,
        crate::press::form("/api/owner/chat/vote", "ask-vote", &json!({"room": room_name})),
        crate::press::END,
    )
}

/// The same open agent card for the owner's list and for the check of its words before another person answers.
fn agent_card(p: &Project, e: &Entry) -> Option<Value> {
    if e.actor.sort != ActorSort::Agent { return None; }
    let (at, room) = (card_at(e)?, p.1.rooms.iter().find(|r| Some(&r.id) == e.room_id.as_ref())?);
    let options: Vec<Value> = e.said.choices.iter().flatten().map(|c| json!({"key": c, "label": c})).collect();
    let asker = shown(p, &[], &e.actor);
    // The title is read by whoever opens the page: names, and none of the words.
    Some(json!({"id": card_id(p, e, &at), "rev": at.revision, "ts": stamp(e), "status": "open", "asker": asker,
        "title": format!("{asker} asks in the room {}", room.name), "context": e.said.body, "options": options,
        "project": p.1.name, "shared": true, "device_required": true}))
}

fn everyday(p: &Project, e: &Entry) -> bool {
    agent_card(p, e).is_some_and(|card| card.as_object().is_some_and(fleetd_chat::owner_cards::answered_from_afar))
}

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
                    // New words for the question, or none, end the call too: that is the asker's doing.
                    if let Some((n, _, name, _)) = open.remove(id) {
                        if !matches!(e.said.kind, Kind::Message | Kind::Answer | Kind::Edit | Kind::Delete) {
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
fn card_under(e: &Entry, rows: &[Entry], p: &Project, reader: &Reader) -> Option<Value> {
    let at = card_at(e)?;
    let now = p.1.cards.iter().filter_map(card_at).find(|card| card.card_id == at.card_id);
    let answer = rows.iter().find(|r| r.said.kind == Kind::Answer && r.said.card_id.as_ref() == Some(&at.card_id));
    Some(match (now, answer) {
        (_, Some(r)) => json!({"note": format!("{} answered: {}", if reader.wrote(r) { "You" } else { &r.actor.name }, r.said.choice.as_deref().unwrap_or("?"))}),
        (Some(now), None) if now == at => json!({"id": card_id(p, e, &at), "rev": at.revision, "who": shown(p, &[], &e.actor), "options": e.said.choices, "read_only": !reader.is_owner() && !everyday(p, e)}),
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
        let may = may && !truthy(part.get("read_only"));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ask_by_the_new_name_calls_the_agent_the_home_still_lists_under_the_old_one() {
        let dir = std::env::temp_dir().join(format!("shared-calls-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (global, front) = (dir.join("global"), dir.join("front"));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(front.join("seats")).unwrap();
        std::fs::write(
            global.join(".state/actors.json"),
            r#"{"by_name":{"old-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}"#,
        )
        .unwrap();
        let store = ChatStore::new(dir.join("chat"), &front).with_settings_root(&global);
        let home: Home = serde_json::from_value(json!({
            "id": "home", "team_id": "t", "name": "home", "rooms": [],
            "agents": [{"id": "old-seat", "name": "old-seat", "fleet_id": "local"}],
            "calls": {"old-seat": "old-seat"}, "cards": [], "head": 0, "start": 0,
        }))
        .unwrap();
        let p: Project = Arc::new(("home".to_owned(), home));
        let Post::Message { mentions, .. } = message(&store, &p, "@new-seat how goes it?", &Map::new()) else { panic!("a message") };
        assert_eq!(mentions, vec!["old-seat".to_owned()], "the ask by the new name calls the agent the project lists");
        let Post::Message { mentions, .. } = message(&store, &p, "@ghost-seat how goes it?", &Map::new()) else { panic!("a message") };
        assert!(mentions.is_empty(), "a name nobody holds calls nobody");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vote_there_link_only_accepts_http_or_https_urls() {
        assert_eq!(http_url("https://home.example/chat/r1"), Some("https://home.example/chat/r1"));
        assert_eq!(http_url("http://127.0.0.1:7433/chat/r1"), Some("http://127.0.0.1:7433/chat/r1"));
        for bad in ["javascript:alert(1)", "data:text/html,<script>", "ftp://example.com/r1", "//evil.test/chat/r1", "https://bad url/x", "http://bad\nurl"] {
            assert_eq!(http_url(bad), None, "must reject {bad:?}");
            let room = json!({
                "name": "lantern:r1",
                "away": {"host": "evil.test", "page": bad},
                "votes": [{"id": "v1", "body": "Q?", "choices": [{"choice": "A", "count": 1}], "until": 0, "until_text": "1 PM", "status": "open", "can_vote": false}]
            });
            let html = votes_html(&room, true);
            assert!(!html.contains("vote there") && !html.contains("href="), "unsafe url rendered: {html}");
        }
    }
}
