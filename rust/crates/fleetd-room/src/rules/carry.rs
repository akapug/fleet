//! A room of another home comes over, in numbered parts, and can be written out again. The file is that home's dump,
//! `{channels, messages, reactions, pins, read_marks, inbox_pending, ...}`: ids, authors, times, words, order
//! (created_at, then id), who reacted, what was edited or deleted and how far each had read stay as they were.
//!
//! [`split`] makes the parts. Each is one [`Op::Move`] and may come twice. From the first to the last the project takes
//! no other writing and shows nothing of the move, and every open line stands before its first row; the last one opens its
//! rooms at once, and each line reads on from there. A move that is given up forgets
//! the rows it wrote: what stays is the hidden record of each part, which holds room names, rosters and ids, no words.
//! Nothing here calls anybody: only what was still owed is owed. [`back`] writes the file again for
//! `handleAdminImport` with `"authoritative": true`; what it cannot say is listed there.

use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// A part holds at most this many messages and about this many bytes of the file, so that neither it nor what it writes
/// passes the 32 MiB of one Cloudflare value.
pub const PART_MESSAGES: usize = 1000;
const PART_BYTES: usize = 4 * 1024 * 1024;
/// The room of the move's own rows: no room has an empty id, so nobody reads them.
const HIDDEN: &str = "";
/// Tables of the file whose rows go with one message, and the column that names it.
const BY_MESSAGE: [(&str, &str); 7] = [
    ("reactions", "message_id"),
    ("pins", "message_id"),
    ("inbox_pending", "message_id"),
    ("chain_cap_wakes", "message_id"),
    ("discord_threads", "root_id"),
    ("discord_posts", "message_id"),
    ("discord_origins", "message_id"),
];
/// What a row says itself; every other column of a message is kept beside it as it was.
const SAID: [&str; 6] = [
    "id",
    "channel_id",
    "author_id",
    "body",
    "reply_to",
    "created_at",
];

/// One step of a move, the owner's typed press. `part` counts from 1 to `of`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Move {
    Part {
        move_id: String,
        part: u32,
        of: u32,
        file: Value,
    },
    GiveUp {
        move_id: String,
    },
}

/// A move that stands open, as the project holds it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Moving {
    pub id: String,
    pub of: u32,
    /// The part that comes next.
    pub next: u32,
    /// Its first row, and the rows of each part, first and last.
    pub from: u64,
    pub spans: Vec<(u64, u64)>,
    pub rooms: Vec<Room>,
    pub work: BTreeMap<String, Work>,
    /// Room to person to the number read up to.
    pub reads: BTreeMap<String, BTreeMap<String, u64>>,
    /// Time and id of the last message taken.
    pub last: (u64, String),
    pub counts: BTreeMap<String, u64>,
}

/// On a row that was carried: when and by whom. It was not typed here.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CarriedBy {
    pub at: u64,
    pub id: String,
    pub name: String,
}

/// What a part writes beside its own row, in the same step.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Moved {
    /// The carried rows, numbered below the part's own row.
    pub rows: Vec<Entry>,
    pub looks: Vec<(u64, Look)>,
    /// Room, person, number: the home keeps each only upward, as for [`Op::Read`].
    pub reads: Vec<(String, String, u64)>,
    /// Rows a move that is given up takes away again, with their words and looks.
    pub forget: Vec<(u64, u64)>,
}

/// The word a carried row is found by: its old id does not say its number.
pub(super) fn id_word(id: &str) -> String {
    format!("id/{id}")
}
fn part_word(move_id: &str, part: u32) -> String {
    format!("move/{}:{move_id}/{part}", move_id.len())
}

fn list<'a>(file: &'a Value, field: &str) -> Result<&'a [Value], String> {
    match &file[field] {
        Value::Null => Ok(&[]),
        Value::Array(a) => Ok(a),
        _ => Err(format!("{field} is not a list")),
    }
}
fn word(v: &Value, field: &str, what: &str) -> Result<String, String> {
    let word = v[field].as_str().filter(|w| !w.is_empty());
    word.map(str::to_owned)
        .ok_or_else(|| format!("{what} without {field}"))
}
fn words_of<'a>(rows: &'a [Value], field: &'a str) -> impl Iterator<Item = &'a str> {
    rows.iter().filter_map(move |row| row[field].as_str())
}
/// A list that the old home keeps as text.
fn texts(v: &Value) -> Vec<String> {
    v.as_str()
        .and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or_default()
}
fn order(m: &Value) -> (u64, &str) {
    (
        m["created_at"].as_u64().unwrap_or(0),
        m["id"].as_str().unwrap_or(""),
    )
}

/// The file as parts, in the order of its messages. Every part names every channel and every table of the file that
/// says something of a message, empty where it has nothing: the home that takes the way back leaves alone what a part
/// does not list. What belongs to no message goes with the first, and so does a row about a message the file does not
/// hold; `deleted_messages` goes with the last, after every row it could touch.
pub fn split(file: &Value, most: usize) -> Result<Vec<Value>, String> {
    let mut messages: Vec<&Value> = list(file, "messages")?.iter().collect();
    messages.sort_by(|a, b| order(a).cmp(&order(b)));
    let mut parts: Vec<Vec<&Value>> = vec![vec![]];
    let mut bytes = 0;
    for m in messages {
        let size = m.to_string().len();
        let full = parts.last().is_some_and(|p| {
            p.len() >= most.clamp(1, PART_MESSAGES) || (!p.is_empty() && bytes + size > PART_BYTES)
        });
        if full {
            parts.push(vec![]);
            bytes = 0;
        }
        bytes += size;
        if let Some(part) = parts.last_mut() {
            part.push(m);
        }
    }
    let part_of: BTreeMap<&str, usize> = parts
        .iter()
        .enumerate()
        .flat_map(|(i, p)| p.iter().filter_map(move |m| Some((m["id"].as_str()?, i))))
        .collect();
    let mut out: Vec<Value> = parts
        .iter()
        .map(|p| json!({ "channels": file["channels"], "messages": p }))
        .collect();
    for (field, value) in file.as_object().into_iter().flatten() {
        if field == "channels" || field == "messages" {
            continue;
        }
        // A mark may reach into any part, so each part has them all; and every part of the way back is a move's.
        if field == "read_marks" || field == "authoritative" {
            out.iter_mut().for_each(|part| part[field] = value.clone());
            continue;
        }
        let Some((_, column)) = BY_MESSAGE.iter().find(|(table, _)| table == field) else {
            let at = if field == "deleted_messages" {
                out.len() - 1
            } else {
                0
            };
            out[at][field] = value.clone();
            continue;
        };
        out.iter_mut().for_each(|part| part[field] = json!([]));
        for row in list(file, field)? {
            let at = row[*column]
                .as_str()
                .and_then(|id| part_of.get(id))
                .copied()
                .unwrap_or(0);
            if let Some(rows) = out[at][field].as_array_mut() {
                rows.push(row.clone());
            }
        }
    }
    Ok(out)
}

/// Enough to tell one part from another under the same number (FNV-1a).
fn mark(file: &Value) -> String {
    let hash = file
        .to_string()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        });
    format!("{hash:016x}")
}

impl Rules<'_> {
    pub(super) fn take_move(&self, role: Role, step: &Move) -> Got<Decision> {
        if role != Role::Owner || !by_hand(&self.ask.caller) {
            return unseen();
        }
        self.may_decide()?;
        match step {
            Move::GiveUp { move_id } => self.give_up(move_id),
            Move::Part {
                move_id,
                part,
                of,
                file,
            } => self.take_part(move_id, *part, *of, file),
        }
    }

    fn give_up(&self, move_id: &str) -> Got<Decision> {
        let Some(moving) = self.project.moving.as_ref().filter(|m| m.id == move_id) else {
            return say(Answer::Same);
        };
        let mut entry = self.row(
            Some(HIDDEN),
            Said {
                kind: Kind::Carried,
                ..Said::default()
            },
        );
        entry.kept.change.moving_over = true;
        entry.kept.change.given_up = Some(move_id.to_owned());
        let moved = Moved {
            forget: moving.spans.clone(),
            ..Moved::default()
        };
        self.write_moved(entry, moved)
    }

    fn take_part(&self, move_id: &str, part: u32, of: u32, file: &Value) -> Got<Decision> {
        check(
            (1..=WORD_MAX).contains(&move_id.len()),
            "move_id is 1 to 200 bytes",
        )?;
        check(
            !self.project.given_up.contains(move_id),
            "this move was given up: take a new move_id",
        )?;
        let said = Said {
            kind: Kind::Carried,
            body: Some(mark(file)),
            ..Said::default()
        };
        let key = Key::Word(part_word(move_id, part));
        self.want(std::slice::from_ref(&key))?;
        if let Some(first) = self.found(&key) {
            if first.said == said {
                return say(Answer::Repeat(Box::new(first.clone())));
            }
            return no(Refusal::RequestConflict(None));
        }
        let moving = match &self.project.moving {
            Some(open) => {
                if open.id != move_id {
                    // Whoever lost its name could never end it.
                    return no(Refusal::Bad(
                        format!("another move stands open: {}", open.id).into(),
                    ));
                }
                check(
                    part == open.next && of == open.of,
                    "not the part that comes next",
                )?;
                open.clone()
            }
            None => {
                check(!self.project.talked, "this project has talk of its own")?;
                check(part == 1 && of >= 1, "a move begins with part 1")?;
                Moving {
                    id: move_id.to_owned(),
                    of,
                    next: 1,
                    from: self.snap.head + 1,
                    ..Moving::default()
                }
            }
        };
        self.carry(moving, said, file)
    }

    /// The rows of one part, and the move as it stands after them.
    fn carry(&self, mut moving: Moving, said: Said, file: &Value) -> Got<Decision> {
        let wrong = |why: String| Stop::No(Refusal::Bad(why.into()));
        let by = CarriedBy {
            at: self.ask.now,
            id: self.ask.caller.id.clone(),
            name: self.ask.caller.name.clone(),
        };
        let mut rooms = BTreeMap::new();
        for channel in list(file, "channels").map_err(wrong)? {
            let id = word(channel, "id", "a channel").map_err(wrong)?;
            check(
                id.len() <= ID_MAX && !id.chars().any(breaks_a_line),
                "a room id is one line of at most 100 bytes",
            )?;
            // A talk of named people only. A list that cannot be read lets nobody in, a word nobody knows opens nothing.
            let only = match channel["type"].as_str() {
                Some("dm" | "agent_dm") => Some(texts(&channel["roster"])),
                Some("public") => None,
                _ => return bad("a channel is of type public, dm or agent_dm"),
            };
            let held = self
                .project
                .setup
                .rooms
                .list
                .iter()
                .find(|room| room.id == id);
            let named = |only: &Option<Vec<String>>| only.clone().map(BTreeSet::from_iter);
            check(
                held.is_none_or(|room| named(&room.only) == named(&only)),
                "a room with this id is for other people here",
            )?;
            let room = Room {
                id: id.clone(),
                name: plain_name(&word(channel, "slug", "a channel").map_err(wrong)?, &id),
                only,
                meld: None,
            };
            check(rooms.insert(id, room).is_none(), "a channel stands twice")?;
        }
        let messages = list(file, "messages").map_err(wrong)?;
        check(
            messages.len() <= PART_MESSAGES,
            "a part holds at most 1000 messages",
        )?;

        let mut beside: BTreeMap<&str, BTreeMap<&str, Vec<&Value>>> = BTreeMap::new();
        for (table, column) in BY_MESSAGE {
            for row in list(file, table).map_err(wrong)? {
                let message = row[column].as_str().unwrap_or("");
                beside
                    .entry(message)
                    .or_default()
                    .entry(table)
                    .or_default()
                    .push(row);
            }
        }
        let marks = list(file, "read_marks").map_err(wrong)?;
        if moving.next == 1 && !marks.is_empty() {
            moving
                .counts
                .insert("read_marks".into(), marks.len() as u64);
        }

        // An id stands once in the whole move, whatever its time, and so does what somebody sent under one request id.
        let words: Vec<Key> = messages
            .iter()
            .flat_map(|m| [m["id"].as_str().map(id_word), sent_word(m)])
            .flatten()
            .map(Key::Word)
            .collect();
        let once = words.iter().collect::<BTreeSet<_>>().len() == words.len();
        check(once, "a message stands twice")?;
        self.want(&words)?;
        check(
            words.iter().all(|k| self.found(k).is_none()),
            "a message stands twice",
        )?;

        // A thread may begin in an earlier part: its root is loaded, with its look.
        let here: BTreeSet<&str> = words_of(messages, "id").collect();
        let roots: Vec<Key> = messages
            .iter()
            .filter(|m| m["reply_kind"] == "thread")
            .filter_map(|m| m["thread_root"].as_str())
            .filter(|root| !here.contains(root))
            .map(|root| Key::Word(id_word(root)))
            .collect();
        self.want(&roots)?;

        let mut moved = Moved::default();
        let mut looks: BTreeMap<u64, Look> = BTreeMap::new();
        // Of the messages that may have a thread under them: number and room.
        let mut numbers: BTreeMap<String, (u64, String)> = BTreeMap::new();
        let mut n = self.snap.head;
        // What belongs to no message: kept in a row of its own, for the way back.
        let mut tables = serde_json::Map::new();
        for (field, value) in file.as_object().into_iter().flatten() {
            let once = matches!(field.as_str(), "channels" | "read_marks");
            if field != "messages"
                && !BY_MESSAGE.iter().any(|(t, _)| t == field)
                && (!once || moving.next == 1)
            {
                tables.insert(field.clone(), value.clone());
            }
        }
        for (message, rows) in &beside {
            if !here.contains(message) {
                for (table, rows) in rows {
                    let all = tables
                        .entry(format!("{table}/without_message"))
                        .or_insert(json!([]));
                    if let Some(all) = all.as_array_mut() {
                        all.extend(rows.iter().map(|row| (*row).clone()));
                    }
                }
            }
        }
        if !tables.is_empty() {
            n += 1;
            let mut row = self.row(
                Some(HIDDEN),
                Said {
                    kind: Kind::Carried,
                    ..Said::default()
                },
            );
            (row.n, row.id) = (n, format!("e{n}-{}", self.ask.fresh));
            row.kept.change = Change::default();
            row.kept.carried = Some(Value::Object(tables));
            moved.rows.push(row);
        }

        for m in messages {
            let (at, id) = (
                m["created_at"].as_u64(),
                word(m, "id", "a message").map_err(wrong)?,
            );
            let Some(at) = at else {
                return bad("a message without created_at");
            };
            check(id.len() <= WORD_MAX, "a message id is at most 200 bytes")?;
            check(
                (at, &id) > (moving.last.0, &moving.last.1),
                "messages stand in the order of created_at then id, each once",
            )?;
            moving.last = (at, id.clone());
            let author = word(m, "author_id", "a message").map_err(wrong)?;
            check(
                !author.chars().any(breaks_a_line),
                "an author id is one line",
            )?;
            let room_id = word(m, "channel_id", "a message").map_err(wrong)?;
            let Some(room) = rooms.get(&room_id) else {
                return bad("a message is in no channel of the file");
            };
            let Some(body) = m["body"].as_str() else {
                return bad("a message has no body");
            };
            n += 1;
            let agents = &self.project.setup.agents.list;
            let name = m["author_label"].as_str().map_or_else(
                || {
                    agents
                        .iter()
                        .find(|a| a.id == author)
                        .map_or(author.clone(), |a| a.name.clone())
                },
                str::to_owned,
            );
            let mentions = Some(texts(&m["mentions"])).filter(|l| !l.is_empty());
            let reply_to = m["reply_to"].as_str().map(str::to_owned);
            let mut row = self.row(
                Some(&room_id),
                Said {
                    kind: Kind::Message,
                    body: Some(body.to_owned()),
                    reply_to,
                    mentions,
                    attachments: attached(m).unwrap_or_default(),
                    ..Said::default()
                },
            );
            (row.n, row.id, row.at) = (n, id.clone(), at);
            row.actor = Actor {
                id: author.clone(),
                name,
                sort: sort_of(&author),
            };
            row.origin = Origin {
                by: By::Key,
                via: Via::Channel(
                    m["source_provider"]
                        .as_str()
                        .unwrap_or("old-home")
                        .to_owned(),
                ),
                caller: None,
            };
            row.adds.carried = Some(by.clone());
            row.kept.change = Change::default();
            row.kept.words.push(id_word(&id));
            if let Some(word) = sent_word(m) {
                row.kept.request_id = m["request_id"].as_str().map(str::to_owned);
                row.kept.words.push(word);
            }
            let mine = beside.get(id.as_str());
            let of = |table: &str| {
                mine.and_then(|t| t.get(table))
                    .map_or(&[][..], Vec::as_slice)
            };

            let mut kept: serde_json::Map<String, Value> = m
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| !SAID.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (table, rows) in mine.into_iter().flatten() {
                kept.insert((*table).to_owned(), json!(rows));
            }
            let attachments = json!(row.said.attachments).to_string();
            let raw = kept.get(ATTACHED).and_then(Value::as_str);
            if !row.said.attachments.is_empty() && raw == Some(&attachments) {
                kept.remove(ATTACHED);
            }
            row.kept.carried = Some(Value::Object(kept));
            for reaction in of("reactions") {
                word(reaction, "emoji", "a reaction").map_err(wrong)?;
                word(reaction, "user_id", "a reaction").map_err(wrong)?;
                *moving.counts.entry("reactions".into()).or_default() += 1;
            }
            let look = look(&row).unwrap_or_default();
            for (name, hit) in [
                ("edited", look.edited_at.is_some()),
                ("deleted", look.deleted_by.is_some()),
                ("pins", look.pinned),
                ("messages", true),
            ] {
                if hit {
                    *moving.counts.entry(name.into()).or_default() += 1;
                }
            }
            if look != Look::default() {
                looks.insert(n, look.clone());
            }
            if let Some(root) = m["thread_root"]
                .as_str()
                .filter(|_| m["reply_kind"] == "thread")
            {
                let earlier = self.found(&Key::Word(id_word(root)));
                let earlier = earlier.filter(|row| {
                    row.room_id.as_ref() == Some(&room_id) && row.adds.root.is_none()
                });
                let here = numbers.get(root).filter(|(_, room)| *room == room_id);
                // Else it stays in its room's feed: a thread shows no words of another room, and hides none.
                match here.map(|(n, _)| *n).or(earlier.map(|row| row.n)) {
                    Some(root_n) => {
                        row.said.thread = true;
                        row.adds.root = Some(root.to_owned());
                        row.kept.numbers.insert(root.to_owned(), root_n);
                        let held = looks
                            .remove(&root_n)
                            .or_else(|| self.snap.looks.get(&root_n).cloned());
                        if let Some(look) = fold_message(root_n, held, &row) {
                            looks.insert(root_n, look);
                        }
                    }
                    None => *moving.counts.entry("thread_root_gone".into()).or_default() += 1,
                }
            }

            if row.adds.root.is_none() {
                numbers.insert(id.clone(), (n, room_id.clone()));
            }

            for owed in of("inbox_pending") {
                let agent_id = word(owed, "agent_id", "an owed row").map_err(wrong)?;
                let may = m["deleted_at"].is_null() && is_in(room, &agent_id);
                let Some(agent) = agents.iter().find(|a| a.id == agent_id).filter(|_| may) else {
                    *moving
                        .counts
                        .entry("owed_without_agent".into())
                        .or_default() += 1;
                    continue;
                };
                let work_id = format!("w-{id}-{agent_id}");
                row.adds.work.push(WorkItem::Queued {
                    id: work_id.clone(),
                    agent_id: agent_id.clone(),
                });
                let work = Work {
                    n,
                    message: id.clone(),
                    room_id: room_id.clone(),
                    agent_id,
                    fleet_id: agent.fleet_id.clone(),
                    accepted: false,
                    // It waits here from now on.
                    at: self.ask.now,
                    steps: 0,
                    back: vec![],
                };
                check(
                    moving.work.insert(work_id, work).is_none(),
                    "the same work is owed twice",
                )?;
                *moving.counts.entry("owed".into()).or_default() += 1;
            }

            for read in marks.iter().filter(|r| {
                r["channel_id"] == room_id.as_str()
                    && r["read_at"].as_u64().is_some_and(|t| t >= at)
            }) {
                let user = word(read, "user_id", "a read mark").map_err(wrong)?;
                moving
                    .reads
                    .entry(room_id.clone())
                    .or_default()
                    .insert(user, n);
            }

            moved.rows.push(row);
        }
        if moving.next == 1 {
            moving.rooms = rooms.into_values().collect();
        } else {
            check(
                rooms.len() == moving.rooms.len()
                    && moving.rooms.iter().all(|r| rooms.get(&r.id) == Some(r)),
                "the parts name other channels",
            )?;
        }

        moved.looks = looks.into_iter().collect();
        let mut entry = self.row(Some(HIDDEN), said);
        n += 1;
        (entry.n, entry.id) = (n, format!("e{n}-{}", self.ask.fresh));
        entry.kept.words.push(part_word(&moving.id, moving.next));
        if !moved.rows.is_empty() {
            moving.spans.push((self.snap.head + 1, n - 1));
        }
        if moving.next < moving.of {
            moving.next += 1;
            entry.kept.change.moving = Some(moving);
            return self.write_moved(entry, moved);
        }
        // The last part: its row is the whole project's to read, and everything opens with it.
        entry.room_id = None;
        entry.adds.body = Some(Fact::Other(
            json!({ "rooms": moving.rooms.len(), "counts": moving.counts }),
        ));
        let mut held = self.project.setup.rooms.clone();
        held.list
            .retain(|r| !moving.rooms.iter().any(|new| new.id == r.id));
        held.list.extend(moving.rooms.iter().cloned());
        entry.kept.change.rooms = Some(held);
        // Who was put out while the move came in is owed nothing.
        let stands = |w: &Work| {
            self.project
                .setup
                .agents
                .list
                .iter()
                .any(|a| a.id == w.agent_id && a.fleet_id == w.fleet_id)
        };
        entry.kept.change.work = moving
            .work
            .iter()
            .filter(|(_, w)| stands(w))
            .map(|(id, w)| (id.clone(), Some(w.clone())))
            .collect();
        entry.kept.change.moving_over = true;
        entry.kept.change.talked = true;
        moved.reads = moving
            .reads
            .iter()
            .flat_map(|(room, users)| {
                users
                    .iter()
                    .map(move |(user, n)| (room.clone(), user.clone(), *n))
            })
            .collect();
        self.write_moved(entry, moved)
    }

    fn write_moved(&self, entry: Entry, moved: Moved) -> Got<Decision> {
        let project = fold(self.snap.project.clone(), &entry);
        let rev = self.snap.project.as_ref().map_or(0, |p| p.rev);
        Ok(Decision::Write(Box::new(Commit {
            head: self.snap.head,
            rev,
            entry,
            tell: vec![],
            project,
            looks: vec![],
            moved: Some(Box::new(moved)),
        })))
    }
}

/// An old send that comes again finds its row by the one who sent it and its request id.
pub(super) fn was_word(sort: &ActorSort, actor: &str, request_id: &str) -> String {
    let sort = match sort {
        ActorSort::Agent => "agent",
        ActorSort::Guest => "guest",
        ActorSort::Service => "service",
        _ => "person",
    };
    format!("was/{sort}/{}:{actor}/{request_id}", actor.len())
}
fn sent_word(message: &Value) -> Option<String> {
    let request = message["request_id"]
        .as_str()
        .filter(|request| !request.is_empty())?;
    let author = message["author_id"].as_str()?;
    Some(was_word(&sort_of(author), author, request))
}
fn sort_of(author: &str) -> ActorSort {
    match author.split_once(':') {
        Some(("agent", _)) => ActorSort::Agent,
        Some(("guest", _)) => ActorSort::Guest,
        _ => ActorSort::Person,
    }
}

/// The column with what a message carries beside its words, as text.
const ATTACHED: &str = "proof_attachments_json";
fn attached(message: &Value) -> Option<Vec<serde_json::Map<String, Value>>> {
    serde_json::from_str(message[ATTACHED].as_str()?).ok()
}

/// The columns beside a carried message that say something of its words.
pub(super) fn take_words(row: &mut Entry) {
    if let Some(Value::Object(kept)) = &mut row.kept.carried {
        for field in [ATTACHED, "mentions", "intent"] {
            kept.remove(field);
        }
    }
}

/// How a carried message looked when it came, from what its row keeps of the file. Its words are the ones it had then.
pub(super) fn look(entry: &Entry) -> Option<Look> {
    let kept = entry.kept.carried.as_ref()?;
    let rows = |table: &str| kept[table].as_array().map_or(&[][..], Vec::as_slice);
    let mut look = Look {
        edited_at: kept["edited_at"].as_u64(),
        pinned: !rows("pins").is_empty(),
        ..Look::default()
    };
    if !kept["deleted_at"].is_null() {
        (look.deleted_by, look.deleted_at) = (Some("old-home".into()), kept["deleted_at"].as_u64());
    }
    for reaction in rows("reactions") {
        if let (Some(sign), Some(user)) = (reaction["emoji"].as_str(), reaction["user_id"].as_str())
        {
            let who = look.reactions.entry(sign.to_owned()).or_default();
            if !who.iter().any(|held| held == user) {
                who.push(user.to_owned());
            }
        }
    }
    Some(look).filter(|look| *look != Look::default())
}

/// The file as `handleAdminImport` takes it with `"authoritative": true`, from all rows of the project in their order,
/// their looks, and how far each has read (room, person, number).
///
/// Named differences to the file that came in: messages stand by created_at then id. What was made here and has no place
/// there is counted under `left_behind` (cards, answers, work notes). A room made here is a channel as old as the row
/// that first listed it.
/// A chain count stays as it came. A message deleted here keeps its row, without words, while its thread has an answer;
/// else it is left out and named in `deleted_messages`, as that home deletes for good what nothing hangs on. The
/// deletions are read from the `Delete` rows, so a home keeps no other record of them. [`split`] cuts the file into
/// the parts that home takes one by one.
///
/// A home too small to hold all rows calls this once per `window` of row numbers, `(0, u64::MAX)` being all: the file
/// then holds the messages of those rows alone, and every other table whole. It gives `rows` that are the window's
/// messages, the thread answers under them, every row that is no message, and the rows `reads` names.
pub fn back(
    project: &Project,
    rows: &[Entry],
    looks: &BTreeMap<u64, Look>,
    reads: &[(String, String, u64)],
    window: (u64, u64),
) -> Value {
    let mut file = serde_json::Map::new();
    // These change here, so they are said even when empty: a table the file lacks is one the import leaves alone.
    let mut tables: BTreeMap<String, Vec<Value>> = ["reactions", "pins", "inbox_pending"]
        .into_iter()
        .map(|t| (t.to_owned(), vec![]))
        .collect();
    let mut left: BTreeMap<String, u64> = BTreeMap::new();
    let mut messages = vec![];
    let mut deleted_at = BTreeMap::new();
    // When a sign or a pin made here was made, and by whom the pin.
    let mut marked: BTreeMap<(&str, &str, &str), &Entry> = BTreeMap::new();
    for row in rows {
        let target = row.said.target.as_deref().unwrap_or_default();
        match row.said.kind {
            Kind::Delete => _ = deleted_at.insert(target.to_owned(), row.at),
            Kind::React => {
                _ = marked.insert(
                    (
                        target,
                        row.said.sign.as_deref().unwrap_or_default(),
                        &row.actor.id,
                    ),
                    row,
                )
            }
            Kind::Pin => _ = marked.insert((target, "", ""), row),
            _ => {}
        }
    }
    // By root: the answers that stay and the newest of them, and the roots whose answers changed here.
    let mut threads: BTreeMap<&str, (u64, Option<u64>)> = BTreeMap::new();
    let mut touched = BTreeSet::new();
    for row in rows.iter().filter(|r| r.said.kind == Kind::Message) {
        let Some(root) = row.adds.root.as_deref() else {
            continue;
        };
        let gone = deleted_at.contains_key(&row.id);
        if gone || row.kept.carried.is_none() {
            touched.insert(root);
        }
        if !gone {
            let (count, last) = threads.entry(root).or_default();
            (*count, *last) = (*count + 1, (*last).max(Some(row.at)));
        }
    }
    let mut taken = vec![];
    for row in rows {
        if row.said.kind == Kind::Carried {
            for (field, value) in row
                .kept
                .carried
                .iter()
                .filter_map(Value::as_object)
                .flatten()
            {
                let table = field.trim_end_matches("/without_message");
                match value.as_array() {
                    Some(a) => tables
                        .entry(table.to_owned())
                        .or_default()
                        .extend(a.iter().cloned()),
                    None => _ = file.insert(table.to_owned(), value.clone()),
                }
            }
            continue;
        }
        let Some(room) = row.room_id.as_deref() else {
            continue;
        };
        match row.said.kind {
            Kind::Message => {}
            Kind::Edit | Kind::Delete | Kind::React | Kind::Pin => continue,
            _ => {
                *left
                    .entry(format!("{:?}", row.said.kind).to_lowercase())
                    .or_default() += 1;
                continue;
            }
        }
        if !(window.0..=window.1).contains(&row.n) {
            continue;
        }
        let carried = row.kept.carried.as_ref();
        let mut m = serde_json::Map::new();
        for (field, value) in carried.and_then(Value::as_object).into_iter().flatten() {
            if !BY_MESSAGE.iter().any(|(t, _)| t == field) {
                m.insert(field.clone(), value.clone());
            }
        }
        if carried.is_none() {
            let mentions = json!(row.said.mentions.clone().unwrap_or_default()).to_string();
            for (field, value) in [
                ("mentions", json!(mentions)),
                ("request_id", json!(row.kept.request_id)),
                ("edited_at", Value::Null),
                ("deleted_at", Value::Null),
            ] {
                m.insert(field.into(), value);
            }
        }
        // Every answer says how it answers: the importer sorts one that does not only after it has taken the deletions,
        // and a deleted root would then go whole with its answers standing.
        if let Some(root) = &row.adds.root {
            m.insert("thread_root".into(), json!(root));
            m.insert("reply_kind".into(), json!("thread"));
        } else if row.said.reply_to.is_some() && m.get("reply_kind").is_none_or(Value::is_null) {
            m.insert("reply_kind".into(), json!("inline"));
        }
        let look = looks.get(&row.n).cloned().unwrap_or_default();
        let changed_here = deleted_at.contains_key(&row.id) || touched.contains(row.id.as_str());
        if look.deleted_by.is_some() && changed_here && !threads.contains_key(row.id.as_str()) {
            let at = deleted_at.get(&row.id).copied();
            let at = at.or_else(|| m.get("deleted_at").and_then(Value::as_u64));
            taken.push(json!({ "id": row.id, "deleted_at": at.unwrap_or(row.at) }));
            continue;
        }
        if touched.contains(row.id.as_str()) {
            let (count, last) = threads.get(row.id.as_str()).copied().unwrap_or_default();
            m.insert("reply_count".into(), json!(count));
            m.insert("last_reply_at".into(), json!(last));
        }
        let body = look
            .body
            .clone()
            .or_else(|| row.said.body.clone())
            .unwrap_or_default();
        for (field, value) in [
            ("id", json!(row.id)),
            ("channel_id", json!(room)),
            ("author_id", json!(row.actor.id)),
            ("body", json!(body)),
            ("reply_to", json!(row.said.reply_to)),
            ("created_at", json!(row.at)),
        ] {
            m.insert(field.into(), value);
        }
        if !row.said.attachments.is_empty() && !m.contains_key(ATTACHED) {
            m.insert(
                ATTACHED.into(),
                json!(json!(row.said.attachments).to_string()),
            );
        }
        if let Some(at) = look.edited_at {
            m.insert("edited_at".into(), json!(at));
        }
        if look.deleted_by.is_some() && m.get("deleted_at").is_none_or(Value::is_null) {
            m.insert(
                "deleted_at".into(),
                json!(deleted_at.get(&row.id).copied().unwrap_or(row.at)),
            );
            m.insert("body".into(), json!(""));
            if m.contains_key("intent") {
                m.insert("intent".into(), Value::Null);
            }
            m.insert(ATTACHED.into(), json!("[]"));
            m.insert("mentions".into(), json!("[]"));
        }
        messages.push(Value::Object(m));

        // Its signs and its pin, as they stand now; the old row of each where there is one.
        let old = |table: &str| {
            carried
                .and_then(|c| c[table].as_array())
                .cloned()
                .unwrap_or_default()
        };
        for (sign, users) in &look.reactions {
            for user in users {
                let held = old("reactions")
                    .into_iter()
                    .find(|r| r["emoji"] == sign.as_str() && r["user_id"] == user.as_str());
                let at = marked
                    .get(&(row.id.as_str(), sign.as_str(), user.as_str()))
                    .map_or(row.at, |r| r.at);
                let made = || json!({ "message_id": row.id, "emoji": sign, "user_id": user, "created_at": at });
                tables
                    .entry("reactions".into())
                    .or_default()
                    .push(held.unwrap_or_else(made));
            }
        }
        if look.pinned {
            let held = old("pins").into_iter().next();
            let pin = marked
                .get(&(row.id.as_str(), "", ""))
                .copied()
                .unwrap_or(row);
            let made =
                || json!({ "message_id": row.id, "pinned_by": pin.actor.id, "pinned_at": pin.at });
            tables
                .entry("pins".into())
                .or_default()
                .push(held.unwrap_or_else(made));
        }
        // What is still owed for it.
        let open: Vec<&Work> = project
            .work
            .values()
            .filter(|w| w.message == row.id)
            .collect();
        let mut listed = BTreeSet::new();
        for owed in old("inbox_pending") {
            let agent = owed["agent_id"].as_str().unwrap_or("").to_owned();
            let was_work = row
                .adds
                .work
                .iter()
                .any(|w| matches!(w, WorkItem::Queued { agent_id, .. } if *agent_id == agent));
            if !was_work || open.iter().any(|w| w.agent_id == agent) {
                listed.insert(agent);
                tables.entry("inbox_pending".into()).or_default().push(owed);
            }
        }
        for work in open.iter().filter(|w| !listed.contains(&w.agent_id)) {
            let owed = json!({ "message_id": row.id, "agent_id": work.agent_id, "channel_id": room, "created_at": row.at, "last_sent_at": row.at, "redelivered": 0, "offline_project": null });
            tables.entry("inbox_pending".into()).or_default().push(owed);
        }
        for table in [
            "chain_cap_wakes",
            "discord_threads",
            "discord_posts",
            "discord_origins",
        ] {
            tables.entry(table.into()).or_default().extend(old(table));
        }
    }
    messages.sort_by(|a, b| order(a).cmp(&order(b)));

    let channels = tables.entry("channels".into()).or_default();
    for room in &project.setup.rooms.list {
        if !channels.iter().any(|c| c["id"] == room.id.as_str()) {
            let kind = if room.only.is_some() { "dm" } else { "public" };
            let roster = room.only.as_ref().map(|only| json!(only).to_string());
            let listed = |r: &&Entry| {
                let change = &r.kept.change;
                let begun = change.begin.as_ref().map(|s| &s.rooms);
                [change.rooms.as_ref(), begun]
                    .into_iter()
                    .flatten()
                    .any(|p| p.list.iter().any(|x| x.id == room.id))
            };
            let born = rows.iter().find(listed).map_or(0, |r| r.at);
            channels.push(json!({ "id": room.id, "slug": room.name, "type": kind, "created_at": born, "roster": roster }));
        }
    }
    // A mark moves only upward: the old one, unless somebody has read on since.
    let marks = tables.entry("read_marks".into()).or_default();
    let at_of = |n: u64| rows.iter().find(|r| r.n == n).map(|r| r.at);
    for (room, user, n) in reads {
        let Some(at) = at_of(*n) else { continue };
        match marks
            .iter_mut()
            .find(|m| m["channel_id"] == room.as_str() && m["user_id"] == user.as_str())
        {
            Some(mark) if mark["read_at"].as_u64().is_some_and(|t| t < at) => {
                (mark["read_at"], mark["updated_at"]) = (json!(at), json!(at))
            }
            Some(_) => {}
            None => marks.push(
                json!({ "user_id": user, "channel_id": room, "read_at": at, "updated_at": at }),
            ),
        }
    }
    file.extend(
        tables
            .into_iter()
            .map(|(table, rows)| (table, Value::Array(rows))),
    );
    file.insert("messages".into(), Value::Array(messages));
    file.insert("deleted_messages".into(), Value::Array(taken));
    file.insert("left_behind".into(), json!(left));
    file.insert("authoritative".into(), json!(true));
    Value::Object(file)
}
