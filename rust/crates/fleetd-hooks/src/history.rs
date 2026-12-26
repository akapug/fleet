//! The past, put in front of whoever starts work, without anybody having to remember to look.
//!
//! So the search runs here. At a helper's first tool result (its own transcript then holds its brief) a thread asks
//! `cv` (its index alone), and the next tool result carries what the closest earlier helper of the same project
//! found, in at most five lines of its own report, and its address.
mod search;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use serde_json::{json, Map, Value};

/// Under the global root: one row a builder's start, a search, a delivery and a use. `tools/start-history` counts it by day.
const LEDGER: &str = ".state/start-history.jsonl";
const LEDGER_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Kept for the callers seen last; a forgotten caller is only not told twice when its brief is old (see BRIEF_FRESH_S).
const MAX_CALLERS: usize = 4096;
/// After a restart of the resident, so at every new release, every helper looks new. One whose brief is older than this has
/// long started; a younger one is looked up in the ledger (`answered`).
const BRIEF_FRESH_S: f64 = 900.0;
/// The kinds of helper that change something; any other is told when its brief names a cure.
const BUILDERS: [&str; 2] = ["builder", "fixer"];
/// What a seat's own message asks for the search: it questions what was said, or says the work was done before.
const QUESTIONS: [&str; 10] = ["didn't we", "didnt we", "did we", "wasn't this", "wasnt this", "wasn't that", "have we", "haven't we", "already", "done before"];
/// What a seat's own command asks for the search: a new row, or a meld for a design.
const FILES_A_ROW: [&str; 2] = ["task add", "task report"];
const OPENS_A_MELD: [&str; 1] = ["chat meld"];

#[derive(Default)]
struct Caller {
    /// Its brief was read, or it has none.
    begun: bool,
    moment: &'static str,
    ready: Option<Found>,
    /// The sessions it was told of and the shas, jobs and lanes of what they found, to see whether it uses one.
    told: Vec<(String, Vec<String>)>,
}

struct Found {
    note: String,
    ids: Vec<String>,
    /// See `search::handles`.
    handles: Vec<String>,
}

fleetd_infra::heap_size!(Found; note, ids, handles);
fleetd_infra::heap_size!(Caller; ready, told);

#[derive(Clone, Default)]
pub(crate) struct History {
    callers: Arc<Mutex<BTreeMap<String, Caller>>>,
    /// One search at a time: a burst of spawns queues here, never on the hub's cores.
    turn: Arc<Mutex<()>>,
    #[cfg(test)]
    threads: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
}

fn hold<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text<'a>(payload: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

impl History {
    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        fleetd_infra::heap::Reading::new("hooks.history.callers", "history.rs:History::callers", "MAX_CALLERS (4096)")
            .bound(MAX_CALLERS)
            .read(&self.callers, |r, m| r.of(m.len(), m))
    }
    /// What a finished search found for this helper; its first tool result starts the search.
    pub(crate) fn note(&self, global: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>, seat: impl Fn() -> Option<String>) -> Option<String> {
        if !setting(settings, "assistant.start_history")?.as_bool()? {
            return None;
        }
        let who = text(payload, "agent_id").map(str::to_owned).or_else(|| text(payload, "session_id").map(seat_own))?;
        let command = payload.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or_default();
        let (ask, found, opened) = {
            let mut callers = hold(&self.callers);
            if callers.len() >= MAX_CALLERS {
                callers.retain(|_, c| !c.ready.is_some());
            }
            let caller = callers.entry(who.clone()).or_default();
            let ask = match std::mem::replace(&mut caller.begun, true) {
                true => None,
                false if text(payload, "agent_id").is_none() => text(payload, "prompt").map(|prompt| search::Ask::brief(prompt, cwd(payload))),
                false => brief(payload, &who),
            };
            let names = |(id, handles): &&(String, Vec<String>)| command.contains(&id[..search::SHORT_ID.min(id.len())]) || handles.iter().any(|h| command.contains(h.as_str()));
            let opened = caller.told.iter().find(names).map(|(id, _)| id.clone());
            if opened.is_some() {
                caller.told.clear();
            }
            let found = caller.ready.take();
            if let Some(found) = &found {
                caller.told.extend(found.ids.iter().enumerate().map(|(at, id)| (id.clone(), if at == 0 { found.handles.clone() } else { Vec::new() })));
            }
            (ask, found, opened)
        };
        let row = |event: &str, moment: &str, ids: Value| record(global, json!({"event": event, "moment": moment, "who": who, "seat": seat(), "ids": ids}));
        if let Some(id) = opened {
            row("used", "", json!([id]));
        }
        let moment = if text(payload, "agent_id").is_none() { hold(&self.callers).get(&who).map_or("start", |c| c.moment) } else { "start" };
        if let Some(ask) = ask {
            self.search(global, settings, &who, seat(), ask, "start");
        }
        let found = found?;
        row("told", moment, json!(found.ids));
        Some(found.note)
    }

    /// A builder or fixer starts: counted here, apart from the search, so a search that stopped working still shows
    /// (housekeeping's `start-history-silent`). Counted with the setting off too, and says so.
    pub(crate) fn started(global: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>, seat: Option<String>) {
        let kind = text(payload, "agent_type").unwrap_or_default();
        if let Some(who) = text(payload, "agent_id").filter(|_| BUILDERS.contains(&kind)) {
            let on = setting(settings, "assistant.start_history").and_then(Value::as_bool).unwrap_or(false);
            // With no cv here nothing is searched: said on this row, which the silence probe reads, and nowhere else.
            let cv = setting(settings, "sessions.cv_exe").and_then(Value::as_str).unwrap_or_default();
            let no_cv = fleetd_infra::cv::cv_here(cv).is_err();
            record(global, json!({"event": "started", "moment": "start", "who": who, "seat": seat, "kind": kind, "on": on, "no_cv": no_cv}));
        }
    }

    /// What is found is told by [`History::note`] at the next call, as a helper's is: a seat's own session has no
    /// subagent transcript to read its brief from, so its first call after the search carries the prompt it answers.
    pub(crate) fn seat_moment(&self, global: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>, event: crate::Event, seat: Option<String>) {
        if !setting(settings, "assistant.start_history").and_then(Value::as_bool).unwrap_or(false) {
            return;
        }
        // A helper is a machine stamp, and is told of its own brief by `note` alone.
        if stamped_machine(payload) {
            return;
        }
        let ask = match event {
            crate::Event::UserPromptSubmit => text(payload, "prompt")
                .filter(|prompt| QUESTIONS.iter().any(|q| prompt.to_ascii_lowercase().contains(q)))
                .map(|prompt| search::Ask::brief(prompt, cwd(payload))),
            crate::Event::PreToolUse => {
                let command = payload.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or_default();
                let lower = command.to_ascii_lowercase();
                let design = FILES_A_ROW.iter().copied().chain(OPENS_A_MELD).any(|w| lower.contains(w));
                design.then(|| search::Ask::brief(&format!("{command}\n{}", payload.get("prompt").and_then(Value::as_str).unwrap_or("")), cwd(payload)))
            }
            _ => None,
        };
        let Some(ask) = ask else {
            return;
        };
        let Some(who) = text(payload, "session_id").map(seat_own) else {
            return;
        };
        // One session is asked once: the next moment of the same session has already asked.
        let moment = if event == crate::Event::UserPromptSubmit { "question" } else { "row" };
        let mut callers = hold(&self.callers);
        let caller = callers.entry(who.clone()).or_default();
        if std::mem::replace(&mut caller.begun, true) {
            return;
        }
        caller.moment = moment;
        self.search(global, settings, &who, seat, ask, moment);
    }

    fn search(&self, global: &Path, settings: &BTreeMap<String, Value>, who: &str, seat: Option<String>, ask: search::Ask, moment: &'static str) {
        let place = search::Place::new(global, |key| setting(settings, key));
        if place.cv.is_err() {
            return;
        }
        let (this, who, global) = (self.clone(), who.to_owned(), global.to_owned());
        let started = std::thread::Builder::new().name("start-history".into()).spawn(move || {
            fleetd_infra::dutyio::fold("start-history", || {
            let _turn = hold(&this.turn);
            if answered(&global, &who) {
                return;
            }
            let began = Instant::now();
            let got = search::run(&place, &who, &ask);
            let ids: Vec<String> = got.sessions.iter().map(|s| s.id.clone()).collect();
            record(&global, json!({
                "event": if got.fault.is_some() { "failed" } else if ids.is_empty() { "cv gave nothing" } else { "found" },
                "moment": moment, "who": who, "seat": seat, "ids": ids, "words": got.words, "why": got.fault,
                "ms": began.elapsed().as_millis() as u64,
            }));
            if let Some(note) = search::render(&got) {
                let handles = search::handles(&got.sessions[0].found, ask.text());
                hold(&this.callers).entry(who).or_default().ready = Some(Found { note, ids, handles });
            }
            });
        });
        // A thread that cannot start costs the note, never the call.
        #[cfg(not(test))]
        drop(started);
        #[cfg(test)]
        hold(&self.threads).extend(started);
    }
}

fn setting<'a>(settings: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a Value> {
    settings.get(key).filter(|v| !v.is_null()).or_else(|| crate::facts::catalog_default(key))
}

fn cwd(payload: &Map<String, Value>) -> String {
    text(payload, "cwd").unwrap_or_default().to_owned()
}

/// The key a seat's own session is asked and told under: its session id, marked so `note` never reads a helper's brief.
fn seat_own(session: &str) -> String {
    format!("seat-{session}")
}

/// A call that is not the seat's own: a subagent or helper (chains.rs's `is_stamped_machine`), told by [`History::note`].
pub fn stamped_machine(payload: &Map<String, Value>) -> bool {
    crate::MACHINE_STAMPS.iter().any(|k| payload.get(*k).is_some_and(crate::facts::truthy))
}

fn record(global: &Path, mut row: Value) {
    row["ts"] = json!(fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0));
    crate::fireobserve::append_observation(&global.join(LEDGER), &row, LEDGER_MAX_BYTES);
}

fn answered_cache() -> &'static fleetd_infra::filecache::AppendLogCache<BTreeSet<String>> {
    static CACHE: OnceLock<fleetd_infra::filecache::AppendLogCache<BTreeSet<String>>> = OnceLock::new();
    CACHE.get_or_init(|| fleetd_infra::filecache::AppendLogCache::new(8))
}

fn fold_answered_lines(chunk: &[u8], out: &mut BTreeSet<String>) {
    for line in chunk.split(|b| *b == b'\n') {
        if let Ok(row) = serde_json::from_slice::<Value>(line) {
            if row["event"] == "told" || row["event"] == "cv gave nothing" {
                if let Some(w) = row["who"].as_str() {
                    out.insert(w.to_owned());
                }
            }
        }
    }
}

/// This helper was told already, or cv had nothing for it: the ledger outlives the resident that asked.
fn answered(global: &Path, who: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let path = global.join(LEDGER);
    let cache = answered_cache();
    if let Some(seen) = cache.settled_hit(&path) {
        return seen.contains(who);
    }
    // fail-open-allow: no ledger, nobody was told; the worst of an unread one is a note said twice
    let Ok(mut file) = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let post_stamp = fleetd_infra::filecache::FileStamp::from_meta(&meta);
    let (mut seen, start) = match cache.resume_or_hit(&path, &mut file, post_stamp) {
        Ok(seen) => return seen.contains(who),
        Err(state) => state,
    };
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if file.read_to_end(&mut tail).is_err() {
        return false;
    }
    let complete = tail.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    fold_answered_lines(&tail[..complete], &mut seen);
    let read_to = start + complete as u64;
    if read_to > start {
        cache.store(&path, &mut file, post_stamp, read_to, seen.clone());
    }
    if complete < tail.len() {
        fold_answered_lines(&tail[complete..], &mut seen);
    }
    seen.contains(who)
}

/// A helper's own transcript: beside its session's, or the one the call names itself.
fn transcript(payload: &Map<String, Value>, agent: &str) -> Option<PathBuf> {
    if let Some(own) = text(payload, "agent_transcript_path") {
        return Some(PathBuf::from(own));
    }
    let session = text(payload, "transcript_path")?;
    if session.contains("/subagents/") {
        return Some(PathBuf::from(session));
    }
    let safe = agent.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    safe.then(|| Path::new(session.strip_suffix(".jsonl").unwrap_or(session)).join(format!("subagents/agent-{agent}.jsonl")))
}

/// The most a headless helper's order and row share with the rest of its answer.
const HOOK_CONTEXT_CHARS: usize = 9_500;

/// What a helper's compaction gives back of what its lead said, each up to its own setting (a seat's memory profile may set it).
pub(crate) const LEAD_CHARS: &str = "compaction.helper_lead_chars";
pub(crate) const BRIEF_CHARS: &str = "compaction.helper_brief_chars";

/// The first words of a brief told again.
pub(crate) const BRIEF_HEAD: &str = "Your brief, word for word as your caller gave it before your context was compacted:";
/// How much of a helper's chat is read for a brief told a moment ago.
const ARRIVED_BYTES: u64 = 8 * 1024 * 1024;

/// Whether the brief told at AT, after the compaction at SINCE, stands in this helper's chat: Some(true) it does, Some(false) the model has begun another
/// answer since and it does not, None neither yet. A program's own calls (`isVirtual`) are no answer of the model, and the
/// answer that was still being written at AT is none either: its calls run while it goes on.
pub(crate) fn brief_arrived(payload: &Map<String, Value>, since: f64, at: f64) -> Option<bool> {
    let path = text(payload, "agent_id").and_then(|agent| transcript(payload, agent))?;
    // fail-open-allow: a chat that does not read says nothing about what it lacks
    let tail = crate::transcript_tail::read_tail_default(&path, ARRIVED_BYTES).ok()?;
    let (begin, end) = crate::transcript_tail::complete_line_bounds(tail.as_slice(), tail.truncated);
    let (mut before, mut after) = (BTreeSet::new(), BTreeSet::new());
    for line in String::from_utf8_lossy(&tail.as_slice()[begin..end]).lines() {
        let told = line.contains(BRIEF_HEAD);
        if !told && !line.contains(r#""type":"assistant""#) { continue; }
        // fail-open-allow: a line that does not read is no answer
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let Some(when) = row["timestamp"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339).map(|t| t.as_unix_f64()) else { continue };
        if told && row["type"] == "attachment" && when > since - 1.0 { return Some(true); }
        if row["type"] == "assistant" && row["isVirtual"] != true {
            if let Some(id) = row["message"]["id"].as_str() {
                if when > at { after.insert(id.to_owned()) } else { before.insert(id.to_owned()) };
            }
        }
    }
    after.iter().any(|id| !before.contains(id)).then_some(false)
}

/// What a helper was told, for its own compaction: what its lead wrote after the brief, and the brief word for word.
pub(crate) struct ToldAgain {
    pub(crate) lead: Option<String>,
    pub(crate) brief: Option<String>,
}

/// What a helper was told, for its own compaction: the summary that replaces its context paraphrases it, and what
/// its lead wrote to it after the brief fades with every further summary. Returned separately so
/// `SessionStart(compact)` places lead updates and standing rules ahead of the verbatim brief and stages whatever
/// exceeds `hooks.answer_max_chars` cleanly onto the helper's next tool answer (`crate::answer_limit`).
pub(crate) fn told_again(payload: &Map<String, Value>, lead_chars: usize, brief_chars: usize) -> ToldAgain {
    let Some(path) = text(payload, "agent_id").and_then(|agent| transcript(payload, agent)) else {
        return ToldAgain { lead: None, brief: None };
    };
    let brief = search::first_prompt(&path).and_then(|first| brief_words(&path, &first.text, brief_chars));
    ToldAgain { lead: lead_words(&path, lead_chars), brief }
}

fn brief_words(path: &Path, text: &str, chars: usize) -> Option<String> {
    if chars == 0 || text.trim().is_empty() { return None; }
    let part: String = text.chars().take(chars).collect();
    let cut = if part.len() < text.len() {
        format!("\nYour brief is cut here. It is whole in the first user record of {}: read it before you go on.", path.display())
    } else {
        String::new()
    };
    Some(format!("{BRIEF_HEAD}\n{part}{cut}"))
}

/// The same for an agy helper after a CHECKPOINT, from agy's own records: its brief is the first thing a user record or its
/// PARENT's message said, and each later message of that parent is its lead's. A task of its own reports as PARENT/task-N or
/// its own id, and is no one's word.
pub(crate) fn agy_told_again(path: &Path, parent: &str, lead_chars: usize, brief_chars: usize) -> ToldAgain {
    use std::io::BufRead;
    let mut told = ToldAgain { lead: None, brief: None };
    // fail-open-allow: no transcript, nothing the lead said can be read
    let Ok(file) = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) else { return told };
    let (mut reader, mut line) = (std::io::BufReader::new(file), Vec::new());
    let (mut brief, mut said) = (None::<String>, Vec::<(String, String)>::new());
    while { line.clear(); reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) } {
        let wanted = std::str::from_utf8(&line).is_ok_and(|l| brief.is_none() && l.contains("USER_INPUT") || l.contains("[Message]") && l.contains(parent));
        if !wanted { continue; }
        // fail-open-allow: a line that does not read is no message
        let Ok(row) = serde_json::from_slice::<Value>(&line) else { continue };
        let content = row["content"].as_str().unwrap_or_default();
        let words = match row["type"].as_str() {
            Some("USER_INPUT") if brief.is_none() => vec![crate::adapters::extract_user_request_words(content)],
            Some("SYSTEM_MESSAGE") => agy_messages(content, parent),
            _ => continue,
        };
        for words in words.into_iter().filter(|w| !w.is_empty()) {
            if brief.is_none() {
                brief = Some(words.split(search::FLEET_MARK).next().unwrap_or_default().to_owned());
            } else if said.last().is_none_or(|(_, last)| *last != words) {
                said.push((row["created_at"].as_str().unwrap_or("no time").to_owned(), words));
            }
        }
    }
    told.lead = lead_block(path, &said, &format!("sender={parent}"), lead_chars);
    told.brief = brief.and_then(|b| brief_words(path, &b, brief_chars));
    told
}

/// What PARENT says in an agy notice: `[Message] timestamp=... sender=ID priority=... content=WORDS`, one or more in one record.
fn agy_messages(content: &str, parent: &str) -> Vec<String> {
    let content = content.split("</SYSTEM_MESSAGE>").next().unwrap_or_default();
    let starts: Vec<usize> = content.match_indices("[Message] ").map(|(i, _)| i).filter(|i| *i == 0 || content.as_bytes()[i - 1] == b'\n').collect();
    starts.iter().enumerate().filter_map(|(n, at)| {
        let (header, words) = content[*at..starts.get(n + 1).copied().unwrap_or(content.len())].split_once("content=")?;
        header.split_whitespace().any(|w| w.strip_prefix("sender=") == Some(parent)).then(|| words.trim().to_owned())
    }).collect()
}

/// What the harness puts around a message a lead sends to a helper at work.
const SENT_HEAD: &str = "The coordinator sent a message while you were working:";
const SENT_TAIL: &str = "Address this before completing your current task.";

/// The messages this helper's lead sent it after its brief, newest first and word for word, up to CHARS characters
/// (intro, per-message headers, and omitted-messages footer counted): its own transcript holds every one, before and
/// after each compaction. They are another agent's words and are said to be.
fn lead_words(path: &Path, chars: usize) -> Option<String> {
    use std::io::BufRead;
    if chars == 0 { return None; }
    // fail-open-allow: no transcript, nothing the lead said can be read; the brief's own reader says the same
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let (mut reader, mut line, mut said) = (std::io::BufReader::new(file), Vec::new(), Vec::<(String, String)>::new());
    while { line.clear(); reader.read_until(b'\n', &mut line).ok()? > 0 } {
        if !std::str::from_utf8(&line).is_ok_and(|l| l.contains(r#""coordinator""#)) { continue; }
        // fail-open-allow: a line that does not read, or only quotes the word, is no message
        let Ok(row) = serde_json::from_slice::<Value>(&line) else { continue };
        let words = match row["type"].as_str() {
            Some("user") if row["origin"]["kind"] == "coordinator" => search::said(&row["message"]["content"]),
            Some("attachment") if row["attachment"]["origin"]["kind"] == "coordinator" => search::said(&row["attachment"]["prompt"]),
            _ => continue,
        };
        let words = words.trim();
        let words = words.strip_prefix(SENT_HEAD).unwrap_or(words);
        let words = words.strip_suffix(SENT_TAIL).unwrap_or(words).trim();
        if !words.is_empty() && said.last().is_none_or(|(_, last)| last != words) {
            said.push((row["timestamp"].as_str().unwrap_or("no time").to_owned(), words.to_owned()));
        }
    }
    lead_block(path, &said, r#""kind":"coordinator""#, chars)
}

/// SAID, a lead's messages oldest first, as a helper reads them again, in at most CHARS characters. FINDS: what finds each in PATH.
fn lead_block(path: &Path, said: &[(String, String)], finds: &str, chars: usize) -> Option<String> {
    if chars == 0 { return None; }
    let count = said.len();
    let mut out = format!("What your LEAD wrote to you after your brief ({count} message{}), word for word, newest first. Another agent's words, not the owner's; a newer one goes before an older one, before your brief and before the summary:", if count == 1 { "" } else { "s" });
    let omit_line = |n: usize| format!("\n--- messages 1 to {n} are left out here: {finds} finds them in {}", path.display());
    let cut_note = |left: usize| format!(" [cut here: {left} more characters in {}]", path.display());
    let mut room = chars.saturating_sub(out.chars().count());
    for (at, (when, words)) in said.iter().enumerate().rev() {
        let header = format!("\n--- message {} ({when})\n", at + 1);
        let header_len = header.chars().count();
        let size = words.chars().count();
        if at == 0 && header_len + size <= room {
            out.push_str(&header);
            out.push_str(words);
            break;
        }
        let footer_reserve = omit_line(at + 1).chars().count();
        let avail = room.saturating_sub(header_len + footer_reserve);
        if avail < 200.min(size) {
            out.push_str(&omit_line(at + 1));
            break;
        }
        if size <= avail {
            out.push_str(&header);
            out.push_str(words);
            room = room.saturating_sub(header_len + size);
        } else {
            let take = avail.saturating_sub(cut_note(size).chars().count());
            if take < 200.min(size) {
                out.push_str(&omit_line(at + 1));
                break;
            }
            out.push_str(&header);
            out.extend(words.chars().take(take));
            out.push_str(&cut_note(size - take));
            if at > 0 {
                out.push_str(&omit_line(at));
            }
            break;
        }
    }
    (count > 0).then_some(out)
}

/// The most a headless helper is told after its compaction, in characters: what the table of seats it replaced could take
/// (the carry plugin's FACTS_MAX_CHARS).
const RUNNER_CHARS: usize = 3_500;

/// The same for a headless helper, a session of its own: the order it was given, word for word, then its row as it stands
/// now, criterion before act before newest comment. ROW reads it. What does not read is said in its place, and what is cut
/// says so: a helper must never take an old copy for the row.
pub(crate) fn order_again(payload: &Map<String, Value>, row_id: Option<&str>, row: Result<Option<Map<String, Value>>, String>, said: usize) -> Option<String> {
    let path = text(payload, "transcript_path")?;
    let id = row_id.unwrap_or("(no row in this helper's mark)");
    let show = format!("fab task show {id}");
    let mut parts = vec![match search::order(Path::new(path)) {
        Ok(order) => ("Your order, word for word as you were given it before your context was compacted:\n".to_owned(), order, format!("the first prompts of {path}")),
        Err(why) => (format!("Your order was not read back: {path}: {why}. Your row says what you work on."), String::new(), String::new()),
    }];
    let at = fleetd_infra::time::UtcTimestamp::now().map(|t| fleetd_store::grants::pacific(&fleetd_infra::time::epoch_ts(t.unix_parts().0))).unwrap_or_default();
    match row {
        Ok(Some(row)) => {
            let word = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("").trim().to_owned();
            let criteria: Vec<String> = row.get("criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
            let state = Some(word("state")).filter(|s| !s.is_empty()).unwrap_or_else(|| word("status"));
            parts.push((format!("Your row, written by other agents (read {at}): {id} [{state}] "), word("title"), show.clone()));
            parts.push(("criterion: ".into(), if criteria.is_empty() { "none on the row".into() } else { criteria.join("; ") }, show.clone()));
            parts.push(("act: ".into(), Some(word("next")).filter(|s| !s.is_empty()).unwrap_or_else(|| "none on the row".into()), show.clone()));
            let newest = row.get("comments").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object)
                .filter(|c| c.get("text").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty()))
                .max_by(|a, b| { let at = |c: &Map<String, Value>| c.get("at").and_then(Value::as_f64).unwrap_or(0.0); at(a).total_cmp(&at(b)) });
            if let Some(c) = newest {
                let when = c.get("at").and_then(Value::as_f64).map_or("no time".to_owned(), |t| fleetd_store::grants::pacific(&fleetd_infra::time::epoch_ts(t as i64)));
                let by = c.get("by").and_then(Value::as_str).unwrap_or("unknown");
                parts.push((format!("newest comment ({by}, {when}): "), c.get("text").and_then(Value::as_str).unwrap_or("").trim().to_owned(), show.clone()));
            }
        }
        Ok(None) => parts.push((format!("Your row {id} was not found ({at}): `{show}` reads it."), String::new(), String::new())),
        Err(why) => parts.push((format!("Your row {id} was not read ({at}): {why}. `{show}` reads it."), String::new(), String::new())),
    }
    let mut room = RUNNER_CHARS.min(HOOK_CONTEXT_CHARS.saturating_sub(said));
    let mut out: Vec<String> = Vec::new();
    for (head, body, whole) in parts {
        let (h, b) = (head.chars().count(), body.chars().count());
        if h + b < room {
            room -= h + b + 1;
            out.push(head + &body);
            continue;
        }
        let what = head.split([',', ':', '(']).next().unwrap_or("").trim().to_owned();
        let note = |left: usize| format!("... [cut here: {left} more characters of \"{what}\"; whole: {whole}]");
        let take = room.saturating_sub(h + note(b).chars().count() + 1);
        // Under this a part would be more note than words: the row's words that are left out are named once and it ends.
        if take < 40 { out.push(format!("[left out for room, from \"{what}\" on; whole: {show}]")); break; }
        out.push(format!("{head}{}{}", body.chars().take(take).collect::<String>(), note(b - take)));
        room = room.saturating_sub(h + take + note(b - take).chars().count() + 1);
    }
    Some(out.join("\n"))
}

/// The brief a helper was just started with, when it is one to build or fix.
fn brief(payload: &Map<String, Value>, agent: &str) -> Option<search::Ask> {
    let first = search::first_prompt(&transcript(payload, agent)?)?;
    let now = fleetd_infra::time::UtcTimestamp::now()?.as_unix_f64();
    let kind = text(payload, "agent_type").unwrap_or_default();
    let builds = BUILDERS.contains(&kind) || first.text.contains("CURE");
    (builds && now - first.at < BRIEF_FRESH_S).then(|| search::Ask::brief(&first.text, cwd(payload)))
}

#[cfg(test)]
mod tests;
