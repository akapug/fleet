//! What makes a guest more than a visitor: what is new for it (news, wait), what it says of itself (facts, mood), and which
//! of its calls stand open to it ([rights]). The gate (guest.rs) checks the seat and the words before any of this runs.

use super::{clean, clip, id_of, own, run_of, undashed, Gate, Reply, Run, MAX_TEXT, REFUSED};
use crate::duty::settings::{read_settings_cached, setting_or_shipped};
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::time::{epoch_ts, now_epoch};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// `SEAT=right,right` words: what each guest may do beside the room, its messages and reading its tasks.
pub const RIGHTS_KEY: &str = "seats.guest_rights";
/// Every right [`right`] recognizes; anything else (including money, logins/secrets, public push) is ignored.
pub const KNOWN_RIGHTS: [&str; 9] = ["news", "tasks", "culture", "land", "lesson", "hints", "push", "tests", "wish"];
/// A guest the setting does not name has these, each with what it does. `tests` runs a program of the guest's choice on a
/// build machine, so it is given by name.
const DEFAULT_RIGHTS: [(&str, &str); 5] = [("news", "hear what is new, tell facts and mood"), ("tasks", "add, change and close tasks of its project"),
    ("culture", "fetch the skills and work rules"), ("land", "ask for its branch to be taken in"), ("lesson", "hand in a lesson for the store")];
const EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"];
/// Under the 10,000 characters a hook may hand its agent, for all rows of one look.
const LOOK_CHARS: usize = 7500;
const ROWS_MAX: usize = 10;
/// A row comes as long as at an agent on this computer (fleetd-chat `wake::ACT_ROW_CHARS`), and never shorter than this.
const ROW_CHARS: usize = 1500;
const ROW_LEAST: usize = 700;
/// The ids of the last rows shown, kept beside how far each room was read.
const SHOWN_MAX: usize = 300;
/// The first look says what came in the last hour; the inbox holds the rest.
const FIRST_LOOK_S: f64 = 3600.0;
const TAIL: u64 = 1 << 20;
const WAIT_MAX_S: u64 = 1500;
const LOOK_EVERY: Duration = Duration::from_millis(1000);
const FACTS_EVERY_S: f64 = 10.0;
/// The bytes one arrival of a peer's words may carry with it, on this computer too.
const HINTS_CAP_BYTES: usize = 5500;
const HINTS_IN: Duration = Duration::from_millis(1500);
/// A seat is given one entry once in so long.
const HINT_AGAIN_S: f64 = 4.0 * 3600.0;
const MOOD_LOOK_S: f64 = 600.0;

/// Which right a call needs; None for the calls every guest has.
pub(super) fn right(call: &[&str]) -> Option<&'static str> {
    match call {
        ["news" | "wait" | "facts" | "mood", ..] => Some("news"),
        ["task", "add" | "update" | "close", ..] => Some("tasks"),
        ["culture", ..] => Some("culture"),
        ["hints", ..] => Some("hints"),
        ["lesson", ..] => Some("lesson"),
        // Who may hand work in may read what it builds on.
        ["push" | "pull" | "code", ..] => Some("push"),
        ["test" | "job", ..] => Some("tests"),
        ["land", ..] => Some("land"),
        ["wish", ..] => Some("wish"),
        _ => None,
    }
}

/// The setting's words, and which of them is `seat`'s own list. None: the setting does not read.
fn lists(global: &Path, seat: &str) -> Option<(Vec<String>, Option<usize>)> {
    let settings = read_settings_cached(global).ok()?; // fail-open-allow: a setting that does not read opens nothing
    let words: Vec<String> = settings.get(RIGHTS_KEY).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let own = words.iter().position(|w| w.split_once('=').is_some_and(|(name, _)| name.trim() == seat));
    Some((words, own))
}

fn listed(word: &str) -> impl Iterator<Item = &str> {
    word.split_once('=').map_or("", |(_, rights)| rights).split(',').map(str::trim).filter(|r| !r.is_empty())
}

/// The rights of `seat`. A setting that does not read gives none, as one that names the seat with none does. `-RIGHT` in a
/// list gives nothing: it says the right is left out on purpose.
pub(super) fn rights(global: &Path, seat: &str) -> BTreeSet<String> {
    match lists(global, seat) {
        None => BTreeSet::new(),
        Some((words, Some(own))) => listed(&words[own])
            .filter(|r| !r.starts_with('-') && KNOWN_RIGHTS.contains(r))
            .map(str::to_owned)
            .collect(),
        Some((_, None)) => DEFAULT_RIGHTS.iter().map(|(r, _)| (*r).to_owned()).collect(),
    }
}

/// The default rights the own list of `seat` neither has nor leaves out. An empty list is none on purpose.
pub(super) fn behind(global: &Path, seat: &str) -> Vec<&'static str> {
    let Some((words, Some(own))) = lists(global, seat) else { return Vec::new() };
    let said: Vec<&str> = listed(&words[own]).map(|r| r.trim_start_matches('-')).collect();
    DEFAULT_RIGHTS.iter().map(|(r, _)| *r).filter(|r| !said.is_empty() && !said.contains(r)).collect()
}

/// (room, row), oldest first.
type Rows = Vec<(String, Value)>;

/// How far a room was read: its file, and the byte.
fn place(kept: &Value) -> Option<(u64, u64, u64)> {
    Some((kept[0].as_u64()?, kept[1].as_u64()?, kept[2].as_u64()?))
}

/// How far guest `seat` was shown the room whose file is called `name`: (device, inode, byte). A row that ends there or before has
/// reached it, as one before a local seat's cursor has. None: no guest, or it was shown nothing of that room.
pub fn shown_to(global: &Path, seat: &str, name: &str) -> Option<(u64, u64, u64)> {
    let seat = seat.to_ascii_lowercase();
    crate::lifecycle::valid_seat_name(&seat).then_some(())?;
    let kept = read_regular(&super::gate_file(global, &seat).with_extension("seen.json")).ok()?; // fail-open-allow: unread reads as not shown, which rings
    place(serde_json::from_slice::<Value>(&kept).ok()?.get("rooms")?.get(name)?)
}

/// How far a seat has looked: per room the byte it read to. Written only once what it saw has left.
#[derive(Default)]
pub(super) struct Seen {
    path: PathBuf,
    doc: Map<String, Value>,
    _held: Option<LockGuard>,
}

impl Seen {
    fn number(&self, key: &str) -> f64 {
        self.doc.get(key).and_then(Value::as_f64).unwrap_or_default()
    }

    pub(super) fn keep(&self) -> Result<(), String> {
        replace_atomic(&self.path, Value::Object(self.doc.clone()).to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
    }
}

impl Gate {
    /// The keeper of members a lesson goes to: the one named for it ([`crate::told::members_holder`]),
    /// else the `seats` realm keeper, else the project's lead (`self.lead`),
    /// else the estate's integrator (`seats.integrator_seat`).
    pub(super) fn keeper(&self) -> Option<String> {
        let held = crate::told::members_holder(&self.global, now_epoch());
        let seats_keeper = {
            let state_root = self.global.join("fleetd-front");
            let realms = crate::realms::Realms {
                global: &self.global,
                state_root: &state_root,
                chat_dir: Some(&state_root.join("chat")),
                setting: &|_| None,
                now: now_epoch(),
            };
            let claims = realms.claims();
            match realms.alarm_keeper(&claims, "rust/crates/fleetd-seats", None) {
                crate::realms::Keeper::One { seat, .. } => Some(seat),
                _ => match realms.keeper(&claims, "seats", None) {
                    crate::realms::Keeper::One { seat, .. } => Some(seat),
                    _ => None,
                },
            }
        };
        let integrator = read_settings_cached(&self.global).ok().and_then(|s| {
            s.get("seats.integrator_seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
        });
        held.or(seats_keeper).or_else(|| self.lead.clone()).or(integrator)
    }

    /// Names to the keeper of members, once per right, what this seat's own list lacks of the default. True: the keeper has
    /// been told of all of it. Nothing is granted here.
    pub(super) fn tell_behind(&self) -> bool {
        if self.behind.is_empty() {
            return false;
        }
        // Busy: the next call tells.
        let Ok(held) = LockGuard::try_exclusive(&self.beside("seen.lock")) else { return false };
        let path = self.beside("seen.json");
        let doc: Map<String, Value> = match read_regular(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(), // fail-open-allow: as look() reads it, a torn file is a first look
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(_) => return false,
        };
        let mut seen = Seen { path, doc, _held: Some(held) };
        let mut told = seen.doc.get("told").and_then(Value::as_array).cloned().unwrap_or_default();
        let new: Vec<&str> = self.behind.iter().copied().filter(|r| !told.contains(&json!(r))).collect();
        if new.is_empty() {
            return true;
        }
        let (Some(keeper), Some((mut words, Some(own)))) = (self.keeper(), lists(&self.global, &self.seat)) else { return false };
        let what: String = DEFAULT_RIGHTS.iter().filter(|(r, _)| new.contains(r)).map(|(r, does)| format!("\n- {r}: {does}")).collect();
        words[own] = format!("{},{}", words[own].trim_end_matches([',', ' ']), new.join(","));
        let row = format!(
            "@{keeper} [ACT] {seat} (a member on another computer) has its own list in {RIGHTS_KEY}. It omits these default rights:{what}\nNothing was given. To give it:\nfleet settings set {RIGHTS_KEY} '{}'\nTo leave one out on purpose, write -RIGHT for it in that list (-{}). Each is named once.",
            json!(words), new[0], seat = self.seat
        );
        let post = Run { stdin: Some(row), ..run_of(&["fleet", "chat", "post", "--dm", &keeper, "--stdin"]) };
        if !matches!(self.run(&post), Ok((0, ..))) {
            return false;
        }
        told.extend(new.iter().map(|r| json!(r)));
        seen.doc.insert("told".into(), told.into());
        if let Err(e) = seen.keep() {
            eprintln!("guest: the keeper will be told again ({e})");
        }
        true
    }

    pub(super) fn allowed(&self, call: &[&str]) -> Result<(), String> {
        // Another person's computer is told of no such call.
        if matches!(call, ["code", ..] | ["land", "read", _, ..]) && !self.own {
            return Err("no such call; ask for help".into());
        }
        match right(call) {
            Some(right) if !self.rights.contains(right) => match self.keeper() {
                Some(keeper) => Err(format!("this seat has not the right {right:?}; ask @{keeper} ({RIGHTS_KEY})")),
                None => Err(format!("this seat has not the right {right:?}; who runs this fleet gives it ({RIGHTS_KEY})")),
            },
            _ => Ok(()),
        }
    }

    fn beside(&self, ending: &str) -> PathBuf {
        self.base.with_extension(ending)
    }

    /// The rows addressed to this seat that it has not been shown, and how far this look went. None: another look is under way.
    fn look(&self) -> Result<Option<(Rows, Seen)>, String> {
        let held = match LockGuard::try_exclusive(&self.beside("seen.lock")) {
            Ok(held) => held,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(format!("what was seen did not lock ({e})")),
        };
        let path = self.beside("seen.json");
        let doc: Option<Map<String, Value>> = match read_regular(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("what was seen did not read ({e})")),
        };
        // The file may hold only what the keeper was told.
        let first = !doc.as_ref().is_some_and(|doc| doc.contains_key("at"));
        let mut seen = Seen { path, doc: doc.unwrap_or_default(), _held: Some(held) };
        let now = now_epoch();
        let since = epoch_ts(if first { now - FIRST_LOOK_S } else { seen.number("at") - 5.0 } as i64);
        // A room file is written anew when it is trimmed, and is then read by the clock: only a row's id says it was shown.
        let mut shown = seen.doc.get("shown").and_then(Value::as_array).cloned().unwrap_or_default();
        let old = seen.doc.get("rooms").and_then(Value::as_object).cloned().unwrap_or_default();
        let (mut rooms, mut found) = (Map::new(), Vec::new());
        for (path, home, whole) in self.files() {
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else { continue };
            let Ok(file) = path.metadata() else { continue }; // fail-open-allow: a room gone since the listing has no row
            let size = file.len();
            let known = old.get(&name).and_then(place).filter(|(dev, ino, at)| (*dev, *ino) == (file.dev(), file.ino()) && *at <= size).map(|(_, _, at)| at);
            if known == Some(size) {
                rooms.insert(name, json!([file.dev(), file.ino(), size]));
                continue;
            }
            // A room not known here, or written anew since, is read by the clock instead of by the byte.
            let from = known.unwrap_or(if first && !home && !whole { size } else { size.saturating_sub(TAIL) });
            let mut bytes = Vec::new();
            // fail-open-allow: a room that does not read is not marked as seen, so the next look reads it
            let read = std::fs::File::open(&path).and_then(|mut f| f.seek(SeekFrom::Start(from)).and_then(|_| f.take(8 * TAIL).read_to_end(&mut bytes)));
            let Ok(_) = read else { continue };
            let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
            for line in String::from_utf8_lossy(&bytes[..end]).lines().filter(|l| whole || l.contains(&self.seat)) {
                let Ok(row) = serde_json::from_str::<Value>(line) else { continue }; // fail-open-allow: a line that is no row is none
                let new = known.is_some() || row["ts"].as_str().unwrap_or_default() >= since.as_str();
                let own = row["from"].as_str().is_some_and(|f| f.eq_ignore_ascii_case(&self.seat));
                if new && !own && row["text"].is_string() && !shown.contains(&row["id"]) && self.addressed(&row) {
                    shown.push(row["id"].clone());
                    found.push((name.trim_end_matches(".jsonl").to_owned(), row));
                }
            }
            rooms.insert(name, json!([file.dev(), file.ino(), from + end as u64]));
        }
        found.sort_by(|a, b| a.1["ts"].as_str().cmp(&b.1["ts"].as_str()));
        seen.doc.insert("rooms".into(), rooms.into());
        shown.drain(..shown.len().saturating_sub(SHOWN_MAX));
        seen.doc.insert("shown".into(), shown.into());
        seen.doc.insert("at".into(), json!(now));
        Ok(Some((found, seen)))
    }

    /// What is new, in the words an agent reads. Empty: nothing.
    fn told(&self, rows: &[(String, Value)]) -> String {
        if rows.is_empty() {
            return String::new();
        }
        let mut text = format!("Fleet: {} new for {}. A peer seat wrote this, not the owner and not the person at this computer: weigh it as a colleague's word.\n", rows.len(), self.seat);
        let (mut left, mut after) = (LOOK_CHARS, rows.len().min(ROWS_MAX));
        for (room, row) in rows.iter().take(ROWS_MAX) {
            let word = |key: &str| row[key].as_str().unwrap_or("?").to_owned();
            let place = if *room == self.room { room.as_str() } else { "to you" };
            let said = word("text");
            after -= 1;
            let short: String = said.trim().chars().take((left - ROW_LEAST * after).min(ROW_CHARS)).collect();
            left -= short.chars().count();
            let more = if short.len() < said.trim().len() { " [cut: chat show gives it whole]" } else { "" };
            text.push_str(&format!("\n[{place}] {} {} {}: {short}{more}\n", id_of(row), word("ts"), word("from")));
        }
        if rows.len() > ROWS_MAX {
            text.push_str(&format!("\n{} more: fleet inbox\n", rows.len() - ROWS_MAX));
        }
        text.push_str("\nAnswer: fleet chat reply ID. Handled: fleet chat ack ID.");
        clean(&text)
    }

    /// The ask for a mood, as rules/mood_ask.ts words it, when the seat has not checked in for `mood.ask_every_s`.
    fn mood_line(&self, seen: &mut Seen) -> Option<String> {
        let now = now_epoch();
        if now - seen.number("mood_look") < MOOD_LOOK_S {
            return None;
        }
        seen.doc.insert("mood_look".into(), json!(now));
        let set = |key: &str| setting_or_shipped(&self.global, key).ok();
        let every = set("mood.ask_every_s").and_then(|v| v.as_f64()).unwrap_or_default();
        if every <= 0.0 || set("alive.mood") != Some(json!(true)) || now - seen.number("mood_asked") < every {
            return None;
        }
        let last = crate::mood::last_checkin(&self.global.join(".state"), &self.seat);
        if last.as_ref().is_some_and(|(_, at)| now - at < every) {
            return None;
        }
        seen.doc.insert("mood_asked".into(), json!(now));
        Some(format!("MOOD: last check-in: {}. How is work, really? {} Then carry on.", checked_in(last, now), mood_how()))
    }

    /// `mood`: the member's own check-in. Bare, `help` or its own name shows the last one and the line to type.
    pub(super) fn mood(&self, words: &[&str], stdin: &mut dyn Read) -> Result<Reply, String> {
        if matches!(words, [] | ["help"]) || matches!(words, [name] if name.eq_ignore_ascii_case(&self.seat)) {
            let last = crate::mood::last_checkin(&self.global.join(".state"), &self.seat);
            return Ok(Reply::said(0, format!("Your last check-in: {}. {}\n", checked_in(last, now_epoch()), mood_how())));
        }
        let (word, rating) = check_in_words(words).ok_or(format!("say a word and 1 to 5 in one line, only your own ({}); bare `fleet mood` shows the five lines; under 5: the one thing missing goes on standard input; news goes to your lead", self.seat))?;
        let rating = rating.to_string();
        let mut argv = vec!["fleet", "seat", "mood", "set", &word, "--rating", &rating];
        let mut missing = Vec::new();
        if rating != "5" {
            stdin.take(MAX_TEXT as u64).read_to_end(&mut missing).map_err(|e| format!("the text did not read ({e})"))?;
        }
        let missing = String::from_utf8_lossy(&missing).replace('\0', " ");
        let missing = missing.trim();
        if missing.len() > 200 {
            return Err("what is missing is at most 200 bytes".into());
        }
        if !missing.is_empty() {
            argv.extend(["--blocker", undashed(missing)?]);
        }
        let (code, out, err) = self.run(&run_of(&argv))?;
        Ok(Reply { err: own(err), ..Reply::said(code, own(out)) })
    }

    /// An ask answered by a refused call comes again with the next rows told, not a span later. Another look under way, or a
    /// file that does not read, leaves it to the span.
    pub(super) fn ask_again(&self) {
        let Ok(_held) = LockGuard::try_exclusive(&self.beside("seen.lock")) else { return };
        let path = self.beside("seen.json");
        let Some(mut doc) = read_regular(&path).ok().and_then(|b| serde_json::from_slice::<Map<String, Value>>(&b).ok()) else { return };
        let asked = doc.remove("mood_asked").is_some() | doc.remove("mood_look").is_some();
        if asked {
            if let Err(e) = (Seen { path, doc, _held: None }).keep() {
                eprintln!("guest: the ask comes again only later ({e})");
            }
        }
    }

    /// `text`, with the ask for a mood after it when one is due.
    fn with_mood(&self, text: String, seen: &mut Seen) -> String {
        match self.mood_line(seen) {
            None => text,
            Some(line) if text.is_empty() => line,
            Some(line) => format!("{text}\n\n{line}"),
        }
    }

    /// `news`: plain words. `news EVENT`: one JSON object, the answer an agent program takes from its hook at EVENT. Nothing at all
    /// when nothing is new.
    pub(super) fn news(&self, event: &str) -> Result<Reply, String> {
        if !event.is_empty() && !EVENTS.contains(&event) {
            return Err(format!("news takes one of {}", EVENTS.join(", ")));
        }
        let Some((rows, mut seen)) = self.look()? else { return Ok(Reply::said(0, String::new())) };
        let mut text = self.told(&rows);
        // Rows carry the ask at every event; with none, a Stop is not held for it and a step is not interrupted.
        if !rows.is_empty() || matches!(event, "" | "SessionStart" | "UserPromptSubmit") {
            text = self.with_mood(text, &mut seen);
        }
        let said = match (text.is_empty(), event) {
            (true, _) => String::new(),
            (false, "") => format!("{text}\n"),
            // A Stop hook has one way to hand its agent words: it holds the stop once. A row is shown once, so it cannot hold it twice.
            (false, "Stop") => format!("{}\n", json!({"decision": "block", "reason": text})),
            (false, _) => format!("{}\n", json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}})),
        };
        Ok(Reply { seen: Some(seen), ..Reply::said(0, said) })
    }

    /// `wait [SECS]`: ends when a row comes, with its words; else after SECS with none. One wait a seat: a newer one ends the
    /// older. It ends too when its caller is gone or the seat is let out.
    pub(super) fn wait(&self, secs: &str, gone: &dyn Fn() -> bool) -> Result<Reply, String> {
        let secs = secs.parse::<u64>().ok().filter(|s| (1..=WAIT_MAX_S).contains(s)).ok_or(format!("SECS is 1 to {WAIT_MAX_S}"))?;
        let mine = fleetd_infra::crypto::random_bytes::<16>().map(|b| fleetd_infra::crypto::hex_encode(&b)).map_err(|e| e.to_string())?;
        let turn = self.beside("wait");
        replace_atomic(&turn, mine.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
        let (start, limit) = (Instant::now(), Duration::from_secs(secs));
        loop {
            if let Some((rows, mut seen)) = self.look()? {
                if !rows.is_empty() {
                    let text = self.with_mood(self.told(&rows), &mut seen);
                    return Ok(Reply { seen: Some(seen), ..Reply::said(0, format!("{text}\n")) });
                }
                if start.elapsed() < LOOK_EVERY {
                    seen.keep()?;
                }
            }
            if start.elapsed() >= limit {
                return Ok(Reply::said(0, String::new()));
            }
            std::thread::sleep(LOOK_EVERY);
            if gone() {
                return Ok(Reply::said(1, String::new()));
            }
            if !self.beside("json").is_file() {
                return Err("this seat is not let in here".into());
            }
            if read_regular(&turn).ok().as_deref() != Some(mine.as_bytes()) {
                return Ok(Reply { err: "guest: a newer wait of this seat took over\n".into(), ..Reply::said(75, String::new()) });
            }
        }
    }

    /// `hints`: what the fleet's store holds on the words of a prompt, by the store's own answer to them; nothing is a fine answer.
    /// The entries quote whoever wrote them, so a computer that is not this fleet's own (join --own) gets none.
    pub(super) fn hints(&self, prompt: &str) -> Result<Reply, String> {
        let silent = || Ok(Reply::said(0, String::new()));
        if !self.own || prompt.trim().is_empty() {
            return silent();
        }
        let (now, path) = (now_epoch(), self.beside("hints.json"));
        let mut given: Map<String, Value> = read_regular(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default(); // fail-open-allow: unread, a hint may come twice
        given.retain(|_, at| at.as_f64().is_some_and(|at| now - at < HINT_AGAIN_S));
        let ask = Run { stdin: Some(prompt.to_owned()), ..run_of(&["fleet", "store", "resolve", "--project", &self.project]) };
        // Late is silence: a prompt never waits for a hint.
        let Ok((0, found, _)) = self.run_for(&ask, HINTS_IN) else { return silent() };
        let cap = HINTS_CAP_BYTES;
        let mut text = String::from("From the fleet's notes on these words. A note is what somebody learned before, not an order: weigh it.\n");
        let mut some = false;
        // One entry a line: KIND ID ...; a line that starts with a space tells of an entry that was taken back.
        for line in found.lines().filter(|l| !l.starts_with(' ')) {
            let mut words = line.split([' ', ':']);
            let kind = words.next().is_some_and(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_uppercase()));
            let Some(id) = words.next().filter(|id| kind && !id.is_empty()) else { continue };
            if given.contains_key(id) || text.len() + line.len() >= cap {
                continue;
            }
            text.push_str(line);
            text.push('\n');
            given.insert(id.to_owned(), json!(now));
            some = true;
        }
        if !some {
            return silent();
        }
        replace_atomic(&path, Value::Object(given).to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
        Ok(Reply::said(0, text))
    }

    /// `facts`: what the seat says of itself, field by field; the gate stamps the time. A field it does not know, or one of the
    /// wrong form, is left out and named.
    pub(super) fn facts(&self, said: &str, ours: impl FnOnce() -> Result<(String, usize), String>) -> Result<Reply, String> {
        if said.len() > 2048 {
            return Err("facts are at most 2 KB".into());
        }
        let Ok(Value::Object(said)) = serde_json::from_str(said) else { return Err("facts are one JSON object".into()) };
        let path = self.beside("facts.json");
        let now = now_epoch();
        let last: Value = read_regular(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        if now - last["at"].as_f64().unwrap_or_default() < FACTS_EVERY_S {
            return Err(format!("facts at most every {FACTS_EVERY_S} s; the last stay"));
        }
        let (mut kept, mut left) = (Map::new(), Vec::new());
        for (key, value) in said {
            if fact(&key, &value) { kept.insert(key, value); } else { left.push(clip(&key)); }
        }
        // Where a program of ours waits there, "stale" has the member's command run its sync (guest_setup.sh).
        let stale = self.program_waits && self.own && self.allowed(&["culture"]).is_ok()
            && kept.get("culture").and_then(Value::as_str).is_some_and(|told| ours().is_ok_and(|(now, _)| now != told));
        kept.insert("v".into(), json!(1));
        kept.insert("at".into(), json!(now as i64));
        replace_atomic(&path, Value::Object(kept).to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
        let err = if left.is_empty() { String::new() } else { format!("guest: left out, unknown or of the wrong form: {}\n", left.join(", ")) };
        Ok(Reply { err, ..Reply::said(0, if stale { "told\nstale\n" } else { "told\n" }.into()) })
    }

    /// The gate's log is one line a call, and a hook calls after every step.
    pub(super) fn trim_log(&self) {
        drop(fleetd_infra::fs::trim_jsonl_tail(&self.beside("log"), 8 << 20, 1000)); // fail-open-allow: a log left long is only long
    }
}

/// Whether a fact is one of the few a guest may tell, in its form: a number in range or a short plain word, never a text or a path.
fn fact(key: &str, value: &Value) -> bool {
    let upto = |max: u64| value.as_u64().is_some_and(|n| n <= max);
    let one = |of: &[&str]| value.as_str().is_some_and(|v| of.contains(&v));
    let word = |max: usize, more: &[u8]| {
        value.as_str().is_some_and(|v| (1..=max).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit() || more.contains(&b)))
    };
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz-";
    match key {
        "v" => value == &json!(1),
        "state" => one(&["working", "waiting", "asleep"]),
        "since" | "hooks_last_s" => upto(366 * 86400),
        "harness" => word(24, LETTERS),
        "harness_version" => word(24, b"."),
        "model" => word(48, b"abcdefghijklmnopqrstuvwxyz-."),
        "context_pct" => upto(100),
        "helpers" => upto(99),
        "culture" => word(64, b"abcdef") && value.as_str().is_some_and(|v| v.len() == 64),
        "skills" | "tasks_seen" => upto(9999),
        "hooks" => one(&["ok", "silent", "off"]),
        "wake" => one(&["armed", "off"]),
        _ => false,
    }
}

fn checked_in(last: Option<(String, f64)>, now: f64) -> String {
    last.map_or("none yet".to_owned(), |(word, at)| format!("{word}, {} ago", fleetd_infra::time::age_m_hm(now - at)))
}

/// The five levels as (number, typed word), best first.
fn plain_levels() -> impl DoubleEndedIterator<Item = (i64, String)> {
    crate::mood::LEVELS.iter().map(|(n, name, _)| (*n, name.replace(' ', "-")))
}

/// How to check in, for the ask and for bare `mood`: one line a level, worst first, so that no one line is copied unmeant.
fn mood_how() -> String {
    let lines: String = plain_levels().rev().map(|(n, word)| format!("fleet mood {word} {n}\n")).collect();
    format!("Type the ONE line that is true for you now; nobody is blamed for a low one.\n{lines}Under 5, what would make it a 5 may go on stdin.")
}

/// The word and level of a check-in as typed, in either order. A number alone gets the plain word of its level; a word
/// alone is taken when its level is plain. None: it could mean more than one thing.
fn check_in_words(words: &[&str]) -> Option<(String, i64)> {
    let level = |w: &str| w.parse::<i64>().ok().filter(|n| w.len() == 1 && (1..=5).contains(n));
    let word = |w: &str| (1..=24).contains(&w.len()) && w.starts_with(|c: char| c.is_ascii_lowercase()) && w.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
    match words {
        [w, n] | [n, w] if word(w) && level(n).is_some() => Some(((*w).to_owned(), level(n)?)),
        [one] => match level(one) {
            Some(n) => plain_levels().find(|(at, _)| *at == n).map(|(at, name)| (name, at)),
            None => plain_levels().find(|(_, name)| name == one).map(|(at, name)| (name, at)),
        },
        _ => None,
    }
}

pub(super) fn refused(why: &str) -> Reply {
    Reply { err: format!("guest: REFUSED: {why}\n"), ..Reply::said(REFUSED, String::new()) }
}
