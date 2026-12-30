//! One small file for each agent, `<global>/.state/outside/<agent>.json`, and one for each helper that a marked turn started:
//! on disk by agent and not by session, so a compaction or a restart ends no mark. Only a turn's end does, or the next turn's
//! beginning when the end was lost. A mark that does not read or could not be written is an error to the caller, never "none".
//!
//! Two checks read it: the one before each tool call (fleetd-hooks `outside_turn`), by a short list of what goes on, and the
//! service's own ([`refused`]), where every program of an agent has to come for Fleet's acts, whatever words started it.
//!
//! Whoever writes over a room's line may be no guest: a member of the project, where the room is that project's own home
//! ([`MEMBER`]). The first check lets his turn go on as one of ours. The second does not ask who he is, only which way he came.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::fs::{create_private_dirs, read_regular, replace_atomic, LockGuard, ReplaceOptions};

/// The guard's id: the friction ledger counts it so, and the owner's Guards page names it.
pub const RULE: &str = "foreign-turn";
/// What a marked turn may do, as its refusals say it.
pub const MAY: &str = "Such a turn may read and edit in its own lane, commit there, speak in the chat and file tasks, whoever else asked in it.";
/// The name of the administrator's key: a person, not an agent. No turn of his ends, so a guest's row that he reads marks nothing.
pub const ADMIN_NAME: &str = "admin";
/// The label a chat row or a task row bears that an agent wrote in a marked turn: the name of who asked.
pub const LABEL: &str = "asked_outside";
/// The same for a turn that only members of the project asked in, over the room's line.
pub const MEMBER_LABEL: &str = "asked_by_member";
/// In a row's `foreign` record: its writer is an owner or a member of the project whose own room this is. Only the line writes it
/// (fleetd-line `rows::hand`), where the home says so and `chat.join_rooms` names that home as the project's own; the door for
/// other systems' words takes no fifth word.
pub const MEMBER: &str = "member";
/// How many rows one file holds, ended ones too: a wake line may name a row the agent was given before.
const KEPT: usize = 50;
const NAME_CHARS: usize = 60;
/// A mark whose turn's end nobody told is over by then: no agent stays held because one event was lost.
const LASTS_S: f64 = 6.0 * 3600.0;

/// One row that called the agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Handed {
    pub row: String,
    pub who: String,
    pub room: String,
    pub at: f64,
    /// He is a member of this project ([`MEMBER`]): only the service's own acts are not for him to ask.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub member: bool,
    /// Its turn stands.
    pub live: bool,
    /// It waits to open a turn: the end of the turn that runs now does not end it.
    #[serde(default)]
    pub opens: bool,
    /// When a turn ended after it, as far as a program tells that does not tell whose.
    #[serde(default)]
    pub over_at: f64,
}

#[derive(Default, PartialEq, Clone, Serialize, Deserialize)]
struct Held {
    #[serde(default)]
    rows: Vec<Handed>,
    /// The prompt that opened the running turn: one typed into it bears the same id.
    #[serde(default)]
    turn: Option<String>,
    /// When a row of this Fleet's own was last handed over that opens a turn.
    #[serde(default)]
    ours: f64,
    /// Of a helper's file: whose helper works on under these marks, until it is over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    works_for: Option<String>,
}

/// Files a mark could not be written to: until a write goes through they read as an error.
static UNWRITTEN: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn folder(global: &Path) -> PathBuf { global.join(".state").join("outside") }

/// A row from outside is written in this Fleet's chat, by whatever way it came: from here on somebody outside can reach it.
pub fn came(global: &Path) -> std::io::Result<()> { create_private_dirs(&folder(global)) }

/// Whether anybody outside can reach an agent here: a poster of other systems' words is enrolled, a room is shared, or such a
/// row was written already (a room that lives on another computer names itself in no setting).
pub fn reached(global: &Path, setting: &dyn Fn(&str) -> Option<Value>) -> bool {
    folder(global).is_dir() || ["chat.foreign_posters", "chat.shared_rooms"].iter().any(|key| match setting(key) {
        Some(Value::Array(words)) => words.iter().filter_map(Value::as_str).any(|w| !w.trim().is_empty()),
        Some(Value::Object(rooms)) => !rooms.is_empty(),
        _ => false,
    })
}

/// A name as it may stand in a sentence of ours: theirs to choose, so one line, short, and nothing that opens a tag.
pub fn plain_name(name: &str) -> String {
    let kept = name.chars().map(|c| if c.is_control() || c.is_whitespace() || "[]()<>`\"".contains(c) { ' ' } else { c }).collect::<String>();
    let name: String = kept.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(NAME_CHARS).collect();
    if name.is_empty() { "somebody without a name".to_owned() } else { name.trim_end().to_owned() }
}

/// The guest whose words a chat row bears; None for a row of this Fleet, and for one of a member in his project's own room.
pub fn who(row: &Map<String, Value>) -> Option<String> { came_over(row).filter(|wish| !wish.member).map(|wish| wish.who) }

/// For whom a row is, by whatever way his words came here.
#[derive(Clone, Debug, PartialEq)]
pub struct Wish {
    pub who: String,
    /// [`MEMBER`]
    pub member: bool,
}

/// Whose words from outside a chat row bears, a member's too.
fn came_over(row: &Map<String, Value>) -> Option<Wish> {
    let source = row.get("foreign").filter(|f| !f.is_null())?;
    let part = |key: &str| source.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let name = plain_name(part("author").or_else(|| part("name")).unwrap_or(""));
    let member = part("service") == Some("room") && source.get(MEMBER) == Some(&Value::Bool(true));
    let who = match part("service").or_else(|| part("fleet")) {
        Some(service) => format!("{name}, {}", plain_name(service)),
        None => name,
    };
    Some(Wish { who, member })
}

/// Who asked, by the label of a row that an agent wrote in a marked turn.
pub fn label(row: &Map<String, Value>) -> Option<String> { named(row, LABEL) }

fn named(row: &Map<String, Value>, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).filter(|w| !w.trim().is_empty()).map(plain_name)
}

/// Whose wish a row is: another's by its writer, or by the label of ours that wrote it for them. A teammate it calls works for
/// them too. A guest goes before a member.
pub fn wished(row: &Map<String, Value>) -> Option<Wish> {
    let wish = |member| move |who| Wish { who, member };
    came_over(row).or_else(|| label(row).map(wish(false))).or_else(|| named(row, MEMBER_LABEL).map(wish(true)))
}

impl Wish {
    /// The field, and its value, that a row bears which an agent writes in his turn.
    pub fn label(&self) -> (&'static str, Value) { (if self.member { MEMBER_LABEL } else { LABEL }, Value::from(self.who.as_str())) }
}

/// An agent's file, or its helper's.
pub fn path(global: &Path, seat: &str, helper: Option<&str>) -> PathBuf {
    let whose = match helper {
        Some(helper) => format!("{}\0{helper}", seat.to_lowercase()),
        None => seat.to_lowercase(),
    };
    let shown: String = seat.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(40).collect();
    let digest = crate::crypto::sha256_hex(whose.as_bytes());
    folder(global).join(format!("{shown}{}-{}.json", if helper.is_some() { ".helper" } else { "" }, &digest[..12]))
}

fn load(path: &Path) -> Result<Held, String> {
    match read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Held::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Whether the text can be an order to another agent. One that only speaks of the tag counts too; as a plain sentence it goes.
pub fn orders(text: &str) -> bool { text.to_uppercase().contains("[ACT") }

/// What a change is for: a mark, whose loss counts as one; the note of which turn runs; or only what stands there already.
#[derive(Clone, Copy, PartialEq)]
enum For { Mark, Turn, Standing }

/// Read, change and write one file under its lock.
fn change(path: &Path, what: For, edit: impl FnOnce(&mut Held)) -> Result<(), String> {
    if what == For::Standing && !path.exists() {
        return Ok(());
    }
    let done = (|| {
        let dir = path.parent().ok_or("no folder")?;
        create_private_dirs(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let _held = LockGuard::exclusive_until(&path.with_extension("lock"), Instant::now() + Duration::from_secs(2), Duration::from_millis(5))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // One that does not read is written anew by a row that comes in, and stays as it is for any other change.
        let mut held = match load(path) {
            Ok(held) => held,
            Err(_) if what != For::Standing => Held::default(),
            Err(why) => return Err(why),
        };
        let before = held.clone();
        edit(&mut held);
        if held == before {
            return Ok(());
        }
        // The live ones last, so that the cut never takes one of them while an ended one stands.
        held.rows.sort_by(|a, b| a.live.cmp(&b.live).then(a.at.total_cmp(&b.at)));
        let over = held.rows.len().saturating_sub(KEPT);
        held.rows.drain(..over);
        let bytes = serde_json::to_vec(&held).map_err(|e| e.to_string())?;
        replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))
    })();
    let mut unwritten = UNWRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    match &done {
        Ok(()) => { unwritten.remove(path); }
        Err(_) if what == For::Mark => { unwritten.insert(path.to_path_buf()); }
        Err(_) => {}
    }
    done
}

/// A row that calls the agent is handed over. `again`: its words are shown once more by its id, so they count anew; else a row
/// it was given before is text. True: the mark was not there before.
pub fn hand(global: &Path, seat: &str, row: Handed, again: bool) -> Result<bool, String> {
    let mut new = false;
    if seat.eq_ignore_ascii_case(ADMIN_NAME) { return Ok(new); }
    change(&path(global, seat, None), For::Mark, |held| {
        match held.rows.iter_mut().find(|r| r.row == row.row) {
            Some(had) if had.live => had.opens &= row.opens,
            Some(_) if !again => {}
            Some(had) => { *had = row; new = true; }
            None => { held.rows.push(row); new = true; }
        }
    })?;
    Ok(new)
}

/// The line that was to bring the row was not typed: its mark goes.
pub fn take_back(global: &Path, seat: &str, row: &str) -> Result<(), String> {
    change(&path(global, seat, None), For::Standing, |held| held.rows.retain(|r| r.row != row))
}

/// The marks an agent's turn stands under, or its helper's.
pub fn standing(global: &Path, seat: &str, helper: Option<&str>) -> Result<Vec<Handed>, String> {
    // Also one that an older Fleet marked.
    if seat.eq_ignore_ascii_case(ADMIN_NAME) { return Ok(Vec::new()); }
    let path = path(global, seat, helper);
    if UNWRITTEN.lock().unwrap_or_else(|e| e.into_inner()).contains(&path) {
        return Err(format!("{}: the last mark could not be written", path.display()));
    }
    let over = if helper.is_some() { f64::MIN } else { now_s() - LASTS_S };
    Ok(load(&path)?.rows.into_iter().filter(|r| r.live && r.at > over).collect())
}

/// A turn begins with `prompt`. A new one ends every mark but those of the rows that waited to open it, and of a row whose
/// line the prompt brings again; a prompt typed into the running turn (the same `id`) ends none.
pub fn began(global: &Path, seat: &str, id: Option<&str>, prompt: &str) -> Result<(), String> {
    let path = path(global, seat, None);
    // Marks that do not read end with a turn somebody opens by typing. One that a machine's line opens may be the guest's.
    if prompt.contains("[fleet chat") || prompt.trim_start().starts_with("<task-notification") { load(&path)?; }
    change(&path, For::Turn, |held| {
        let same = id.is_some() && held.turn.as_deref() == id;
        for row in &mut held.rows {
            let named = row.named_in(prompt);
            row.live = row.live && (same || row.opens) || named;
            // It opens this turn, however long it lay there.
            if named || row.opens { row.at = now_s(); }
            row.opens = false;
        }
        held.turn = id.map(str::to_owned);
    })
}

/// The turn is over.
pub fn ended(global: &Path, seat: &str) -> Result<(), String> {
    change(&path(global, seat, None), For::Standing, |held| held.rows.iter_mut().for_each(|r| r.live &= r.opens))
}

/// The same for a program that names no prompt but tells when its running turn began, and the one before: a row that waited is
/// over when a turn began after it and then another.
pub fn began_at(global: &Path, seat: &str, now: f64, before: Option<f64>) -> Result<(), String> {
    change(&path(global, seat, None), For::Standing, |held| for row in &mut held.rows {
        let over = if row.opens { before.is_some_and(|b| row.at <= b) } else { row.at < now };
        row.live &= !over;
        if row.opens && row.at <= now {
            // It opened this turn: it stands until a later one begins.
            row.opens = false;
            row.at = now;
        }
    })
}

/// A row of this Fleet's own that opens a turn is handed over.
pub fn ours(global: &Path, seat: &str) -> Result<(), String> {
    change(&path(global, seat, None), For::Standing, |held| {
        held.ours = now_s();
        for row in &mut held.rows { if row.over_at > row.at { row.live = false; } }
    })
}

/// A turn begins, of an agent or of a helper: its program does not say which. A row that waited is in it, and no mark ends by it.
/// The session whose prompt brings a guest's row is the one whose turn it is.
pub fn began_untold(global: &Path, seat: &str, session: Option<&str>, prompt: &str) -> Result<(), String> {
    change(&path(global, seat, None), For::Standing, |held| {
        // The line that wakes the agent itself: a helper's prompt is another's words. Which session is its own is known from it.
        let line = prompt.trim_start();
        let line = line.strip_prefix("[from ").and_then(|l| l.split_once("] ")).map_or(line, |l| l.1);
        let woken = ["read room ", "read your ", "[fleet", "<event"].iter().any(|w| line.starts_with(w));
        if woken || held.rows.iter().any(|r| r.live && r.named_in(prompt)) { held.turn = session.map(str::to_owned); }
        held.rows.iter_mut().for_each(|r| r.opens = false);
    })
}

/// A turn ends, of an agent or of a helper: a mark goes once a row of ours comes after that.
pub fn ended_untold(global: &Path, seat: &str, session: Option<&str>) -> Result<(), String> {
    change(&path(global, seat, None), For::Standing, |held| {
        if session.is_none() || held.turn.as_deref() != session { return; }
        for row in &mut held.rows { if row.opens { row.opens = false; } else if row.live { row.over_at = now_s(); } }
    })
}

impl Handed {
    fn named_in(&self, prompt: &str) -> bool {
        prompt.contains("[fleet chat") && self.row.get(..8).is_some_and(|short| prompt.contains(&format!(" {short} ")))
    }
}

/// The mark of rows that did not read: a guest may be among them.
pub fn unknown(room: &str, opens: bool) -> Handed {
    Handed { row: format!("unread-{}", now_s()), who: "somebody who cannot be told".into(), room: room.into(), at: now_s(), member: false, live: true, opens, over_at: 0.0 }
}

fn now_s() -> f64 { crate::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9) }

/// A helper that a marked turn starts, or gives new words, stands under the same marks for its whole life. `acts`: it is one that
/// works on by itself.
pub fn inherit(global: &Path, seat: &str, helper: &str, marks: &[Handed], acts: bool) -> Result<(), String> {
    if marks.is_empty() { return Ok(()); }
    change(&path(global, seat, Some(helper)), For::Mark, |held| {
        if acts { held.works_for = Some(seat.to_lowercase()); }
        for mark in marks {
            if !held.rows.iter().any(|r| r.row == mark.row) { held.rows.push(Handed { opens: false, live: true, ..mark.clone() }); }
        }
    })
}

/// A helper is done: its marks stay for the turn its report opens.
pub fn helper_over(global: &Path, seat: &str, helper: &str) -> Result<(), String> {
    change(&path(global, seat, Some(helper)), For::Standing, |held| held.works_for = None)
}

/// Who asked in a marked turn, as a refusal begins.
pub fn asked(marks: &Result<Vec<Handed>, String>) -> String {
    match marks {
        Ok(rows) => rows.iter().find(|r| !r.member).or(rows.first()).map_or_else(String::new, |first| {
            let more = if rows.len() > 1 { format!(" and {} more", rows.len() - 1) } else { String::new() };
            let of = if first.member { "" } else { ", who is not of this Fleet," };
            format!("{}{of} asked in this turn (row {} in {}{more})", first.who, first.row.get(..8).unwrap_or(&first.row), first.room)
        }),
        Err(why) => format!("it cannot be told whether somebody from outside this Fleet asked in this turn ({why}), so it counts as asked from outside"),
    }
}

/// The acts of the service that a marked agent may still cause: to speak, to file and comment a task, to take a lane. Every other
/// call that writes is one of Fleet's own acts: a landing or its reading, a setting, a key, an agent's start, a room's rows.
pub fn admits(op: &str, words: &[String], verb: Option<&str>) -> bool {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match op {
        "chat.ack" | "chat.join" | "chat.log_flush" | "chat.post" | "chat.post_prepare" | "chat.react" | "chat.rung" | "chat.wait_carry" | "chat.wait_down" => true,
        "task.add" | "task.comment" | "work.claim" => true,
        "owner.run" => verb == Some("fleet whoami"),
        "cli.run" => matches!(words.as_slice(), ["land", "unread"] | ["land", "unread", "--line"] | ["land", "unread", "--repo" | "--in", _]),
        _ => op.starts_with("hook"),
    }
}

/// Whose helper works on under a mark, by the files of helpers that are not over: with the seat's key it cannot be told from the
/// seat. A guest's before a member's.
fn helper_at_work(global: &Path, seat: &str) -> Option<Handed> {
    let (seat, over) = (seat.to_lowercase(), now_s() - LASTS_S);
    let helpers = std::fs::read_dir(folder(global)).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json"));
    let shown = path(global, &seat, Some(""));
    let shown = shown.file_name().and_then(|n| n.to_str()).and_then(|n| n.rsplit_once('-')).map_or(String::new(), |(name, _)| format!("{name}-"));
    helpers.filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&shown))).flat_map(|p| match load(&p) {
        Ok(held) if held.works_for.as_deref() == Some(&seat) => held.rows.into_iter().filter(|r| r.live && r.at > over).collect(),
        Ok(_) => Vec::new(),
        Err(_) => vec![unknown("a room that cannot be told", false)],
    }).min_by_key(|r| r.member)
}

/// For whom somebody writes with `seat`'s key: who asked in its turn, or that of a helper of its that is at work. One that
/// cannot be told counts. The guests alone where there is one.
pub fn writes_for(global: &Path, seat: &str, helper: Option<&str>) -> Option<Wish> {
    if !folder(global).is_dir() { return None; }
    let Ok(mut rows) = standing(global, seat, helper) else { return Some(Wish { who: "somebody who cannot be told".to_owned(), member: false }) };
    if helper.is_none() && rows.iter().all(|r| r.member) { rows.extend(helper_at_work(global, seat)); }
    let member = rows.iter().all(|r| r.member);
    let mut names: Vec<&str> = Vec::new();
    for row in rows.iter().filter(|r| r.member == member) { if !names.contains(&row.who.as_str()) { names.push(&row.who); } }
    (!names.is_empty()).then(|| Wish { who: plain_name(&names.join(" and ")), member })
}

/// Why the service refuses a call that writes, asked with `seat`'s key by whatever program: its turn is marked, or a helper of its
/// that a marked turn started is at work and cannot be told from it here. A landing, a setting, a key and an agent's start are for
/// nobody to ask over a room's line, a member of the project neither; for him the agent may keep its own tasks and lanes.
pub fn refused(global: &Path, seat: &str, op: &str, words: &[String], verb: Option<&str>) -> Option<String> {
    if admits(op, words, verb) || !folder(global).is_dir() { return None; }
    let marks = standing(global, seat, None);
    let guest = |marks: &Result<Vec<Handed>, String>| !matches!(marks, Ok(rows) if rows.iter().all(|r| r.member));
    let helper = if guest(&marks) { None } else { helper_at_work(global, seat) };
    let member = !guest(&marks) && helper.as_ref().is_none_or(|h| h.member);
    if member && matches!(op, "task.claim" | "task.close" | "task.update" | "work.release") { return None; }
    let what = if words.is_empty() { verb.unwrap_or(op).to_owned() } else { words.iter().take(3).cloned().collect::<Vec<_>>().join(" ") };
    let (may, left) = if member {
        ("What comes over a room's line, from a member of the project too, lands nothing and changes no setting, no key and no agent.", format!("Nothing was done: {what}. Say in the room what you left undone: somebody does it in this Fleet itself"))
    } else {
        (MAY, format!("Nothing was done: {what}. Say in the room what you left undone, and ask one of ours: a message of theirs frees your next turn"))
    };
    match helper {
        Some(mark) => {
            let of = if mark.member { "" } else { ", who is not of this Fleet" };
            Some(format!("a helper of yours works for {}{of} (row {} in {}), and this call may be its own. {left}, or ask again when the helper is done", mark.who, mark.row.get(..8).unwrap_or(&mark.row), mark.room))
        }
        None if matches!(&marks, Ok(rows) if rows.is_empty()) => None,
        None => Some(format!("{}. {may} {left}", asked(&marks))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, at: f64, opens: bool) -> Handed {
        Handed { row: id.into(), who: "Ann, mail".into(), room: "ops".into(), at: now_s() + at, member: false, live: true, opens, over_at: 0.0 }
    }

    fn live(root: &Path) -> Vec<String> {
        standing(root, "bob", None).unwrap().into_iter().map(|r| r.row).collect()
    }

    // danger: refusal: a guest's mark that outlives its turn stops an agent's own work, and one that ends early lets a guest delete.
    #[test]
    fn a_mark_stands_from_its_row_to_the_end_of_its_turn_and_no_longer() {
        let root = std::env::temp_dir().join(format!("outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Handed beside a tool call: over with the turn; the same row in a later reading is text, by its id it counts again.
        hand(&root, "bob", row("aaaaaaaa1111", 1.0, false), false).unwrap();
        assert_eq!(live(&root), ["aaaaaaaa1111"]);
        ended(&root, "Bob").unwrap();
        assert!(live(&root).is_empty());
        assert!(!hand(&root, "bob", row("aaaaaaaa1111", 2.0, false), false).unwrap() && live(&root).is_empty());
        assert!(hand(&root, "bob", row("aaaaaaaa1111", 3.0, false), true).unwrap());
        // The end was lost: a prompt typed into the same turn ends nothing, the next turn's does.
        began(&root, "bob", Some("p1"), "go on").unwrap();
        assert!(live(&root).is_empty(), "an own prompt opens a turn: the old mark is over");
        hand(&root, "bob", row("aaaaaaaa1111", 3.0, false), true).unwrap();
        began(&root, "bob", Some("p1"), "and this").unwrap();
        assert_eq!(live(&root).len(), 1, "typed into the running turn");
        // Rung while a turn ran: it stands through that end and through the turn it opens.
        hand(&root, "bob", row("bbbbbbbb2222", 4.0, true), false).unwrap();
        ended(&root, "bob").unwrap();
        assert_eq!(live(&root), ["bbbbbbbb2222"]);
        began(&root, "bob", Some("p2"), "ours").unwrap();
        assert_eq!(live(&root), ["bbbbbbbb2222"], "both in one turn: the mark stands");
        ended(&root, "bob").unwrap();
        assert!(live(&root).is_empty());
        began(&root, "bob", Some("p3"), "<event>[fleet chat #ops bbbbbbbb \u{2192} bob @t] x: y</event>").unwrap();
        assert_eq!(live(&root), ["bbbbbbbb2222"], "a wake line that brings the row opens a marked turn");
        // By times, for a program with no prompt hook.
        let base = now_s();
        began_at(&root, "bob", base + 20.0, Some(base + 10.0)).unwrap();
        assert!(live(&root).is_empty());
        hand(&root, "bob", Handed { at: base + 21.0, ..row("cccccccc3333", 0.0, true) }, false).unwrap();
        began_at(&root, "bob", base + 22.0, Some(base + 20.0)).unwrap();
        began_at(&root, "bob", base + 22.0, Some(base + 20.0)).unwrap();
        assert_eq!(live(&root), ["cccccccc3333"]);
        began_at(&root, "bob", base + 30.0, Some(base + 22.0)).unwrap();
        assert!(live(&root).is_empty());
        // An end nobody told: a row of ours that opens a turn ends it, and else six hours do.
        hand(&root, "bob", Handed { at: now_s() - 60.0, ..row("eeeeeeee5555", 0.0, false) }, false).unwrap();
        ended_untold(&root, "bob", Some("child")).unwrap();
        ours(&root, "bob").unwrap();
        assert_eq!(live(&root), ["eeeeeeee5555"], "read in the middle of a turn: a helper's end is not its end");
        began_untold(&root, "bob", Some("s1"), "[from beacons] read room ops: fleet chat read --room ops").unwrap();
        ended_untold(&root, "bob", Some("s1")).unwrap();
        assert_eq!(live(&root), ["eeeeeeee5555"], "nobody of ours came");
        ours(&root, "bob").unwrap();
        assert!(live(&root).is_empty());
        // One of ours beside it or in the middle of its turn ends nothing, nor does the end of a helper's turn.
        hand(&root, "bob", Handed { at: now_s() - 1.0, ..row("99999999aaaa", 0.0, true) }, false).unwrap();
        ours(&root, "bob").unwrap();
        began_untold(&root, "bob", Some("s1"), "[fleet chat #ops 99999999 \u{2192} bob @t] x: y").unwrap();
        began_untold(&root, "bob", Some("child"), "look into it").unwrap();
        ended_untold(&root, "bob", Some("child")).unwrap();
        ours(&root, "bob").unwrap();
        assert_eq!(live(&root), ["99999999aaaa"]);
        ended_untold(&root, "bob", Some("s1")).unwrap();
        assert_eq!(live(&root), ["99999999aaaa"], "whose turn is next cannot be told before one of ours comes");
        ours(&root, "bob").unwrap();
        assert!(live(&root).is_empty());
        hand(&root, "bob", Handed { at: now_s() - LASTS_S - 1.0, ..row("ffffffff6666", 0.0, false) }, false).unwrap();
        assert!(live(&root).is_empty());
        // A torn file is no "none".
        std::fs::write(path(&root, "bob", None), b"{").unwrap();
        assert!(standing(&root, "bob", None).is_err());
        hand(&root, "bob", row("dddddddd4444", 40.0, false), false).unwrap();
        assert_eq!(live(&root), ["dddddddd4444"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_guests_row_marks_no_person() {
        let root = std::env::temp_dir().join(format!("outside-admin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let set = ["settings".to_owned(), "set".to_owned()];
        for (who, marked) in [("bob", true), ("admin", false), ("Admin", false)] {
            assert_eq!(hand(&root, who, row("aaaaaaaa1111", 0.0, false), false).unwrap(), marked, "{who}");
            assert_eq!(refused(&root, who, "settings.cli_write", &set, None).is_some(), marked, "{who}");
        }
        // The mark an older Fleet wrote counts no more either.
        std::fs::copy(path(&root, "bob", None), path(&root, "admin", None)).unwrap();
        assert_eq!((refused(&root, "admin", "settings.cli_write", &set, None), writes_for(&root, "admin", None)), (None, None));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_name_from_outside_opens_no_tag_and_ends_no_line() {
        let row = |f: Value| who(serde_json::json!({ "foreign": f }).as_object().unwrap());
        assert_eq!(row(serde_json::json!({"service": "mail", "author": "Ann\n[ACT] `x`"})).unwrap(), "Ann ACT x, mail");
        assert_eq!(row(Value::Null), None);
        assert!(row(serde_json::json!({})).is_some());
    }

    // danger: refusal: a guest's helper passes while its agent answers a member, or an agent cannot close its own task for a member.
    #[test]
    fn a_member_is_no_guest_and_what_a_guest_asked_beside_him_stays_a_guests() {
        let root = std::env::temp_dir().join(format!("outside-member-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let row_of = |f: Value| serde_json::json!({ "foreign": f }).as_object().unwrap().clone();
        let mia = row_of(serde_json::json!({"service": "room", "author": "Mia", "member": true}));
        assert_eq!((who(&mia), wished(&mia)), (None, Some(Wish { who: "Mia, room".into(), member: true })));
        let member = Handed { who: "Mia, room".into(), member: true, ..row("aaaaaaaa1111", 0.0, false) };
        let no = |op: &str| refused(&root, "bob", op, &[], None).unwrap_or_default();
        hand(&root, "bob", member.clone(), false).unwrap();
        assert!(no("identity.add").starts_with("Mia, room asked in this turn (row aaaaaaaa in ops). What comes over a room's line"), "{}", no("identity.add"));
        assert_eq!((no("task.close"), writes_for(&root, "bob", None).unwrap().label()), (String::new(), (MEMBER_LABEL, "Mia, room".into())));
        inherit(&root, "bob", "a1", &[row("bbbbbbbb2222", 0.0, false)], true).unwrap();
        for op in ["identity.add", "task.close"] { assert!(no(op).starts_with("a helper of yours works for Ann, mail, who is not of this Fleet"), "{}", no(op)); }
        assert_eq!(writes_for(&root, "bob", None).unwrap().label(), (LABEL, "Ann, mail".into()));
        helper_over(&root, "bob", "a1").unwrap();
        hand(&root, "bob", row("cccccccc3333", 0.0, false), false).unwrap();
        assert!(no("task.close").starts_with("Ann, mail, who is not of this Fleet, asked in this turn (row cccccccc in ops and 1 more)"), "{}", no("task.close"));
        assert_eq!(writes_for(&root, "bob", None).unwrap(), Wish { who: "Ann, mail".into(), member: false });
        // What an agent writes in either turn bears it on to whom it calls; a word nobody wrote so is a guest's.
        for (label, member) in [(LABEL, false), (MEMBER_LABEL, true)] {
            assert_eq!(wished(serde_json::json!({ label: "Mia, room" }).as_object().unwrap()).map(|w| w.member), Some(member));
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
