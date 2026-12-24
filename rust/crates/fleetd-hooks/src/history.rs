//! The past, put in front of whoever starts work, without anybody having to remember to look.
//!
//! So the search runs here. At a helper's first tool result (its own transcript then holds its brief) a thread asks
//! `cv` (its index alone), and the next tool result carries what the closest earlier helper of the same project
//! found, in at most five lines of its own report, and its address.
//!
//! Only helpers' sessions are told, never a seat's own: a person talks to a seat, a helper gets a work brief. A call never
//! waits for the search. Every search leaves one row in [`LEDGER`], one that found nothing with the words it searched.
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

#[derive(Default)]
struct Caller {
    /// Its brief was read, or it has none.
    begun: bool,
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
    /// What a finished search found for this helper; its first tool result starts the search.
    pub(crate) fn note(&self, global: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>, seat: impl Fn() -> Option<String>) -> Option<String> {
        if !setting(settings, "assistant.start_history")?.as_bool()? {
            return None;
        }
        let who = text(payload, "agent_id")?.to_owned();
        let command = payload.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or_default();
        let (ask, found, opened) = {
            let mut callers = hold(&self.callers);
            if callers.len() >= MAX_CALLERS {
                callers.retain(|_, c| !c.ready.is_some());
            }
            let caller = callers.entry(who.clone()).or_default();
            let ask = if std::mem::replace(&mut caller.begun, true) { None } else { brief(payload, &who) };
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
        if let Some(ask) = ask {
            self.search(global, settings, &who, seat(), ask);
        }
        let found = found?;
        row("told", "start", json!(found.ids));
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

    fn search(&self, global: &Path, settings: &BTreeMap<String, Value>, who: &str, seat: Option<String>, ask: search::Ask) {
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
                "moment": "start", "who": who, "seat": seat, "ids": ids, "words": got.words, "why": got.fault,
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

/// What the harness keeps of one hook's added context; more is put in a file and only its head is shown.
const HOOK_CONTEXT_CHARS: usize = 9_500;

/// Whole when it fits in what `said` leaves of one hook's context, else its head and where it stands whole.
pub(crate) fn brief_again(payload: &Map<String, Value>, said: usize) -> Option<String> {
    let agent = text(payload, "agent_id")?;
    let path = transcript(payload, agent)?;
    let first = search::first_prompt(&path)?;
    if first.text.trim().is_empty() {
        return None;
    }
    let head = "Your brief, word for word as your caller gave it before your context was compacted:";
    let cut = format!("Your brief is cut here. It is whole in the first user record of {}: read it before you go on.", path.display());
    let room = HOOK_CONTEXT_CHARS.saturating_sub(said + head.len() + 2);
    if first.text.chars().count() <= room {
        return Some(format!("{head}\n{}", first.text));
    }
    let part: String = first.text.chars().take(room.saturating_sub(cut.len() + 1)).collect();
    Some(format!("{head}\n{part}\n{cut}"))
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
