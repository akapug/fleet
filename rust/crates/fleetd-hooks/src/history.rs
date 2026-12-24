//! The past, put in front of whoever starts work, without anybody having to remember to look.
//!
//! So the search runs here. At a helper's first tool result (its own transcript then holds its brief) a thread asks
//! `cv` (its index alone), and the next tool result carries what the closest earlier helper of the same project
//! found, in at most five lines of its own report, and its address.
//!
//! Only helpers' sessions are told, never a seat's own: a person talks to a seat, a helper gets a work brief. A call never
//! waits for the search. Every search leaves one row in [`LEDGER`], one that found nothing with the words it searched.
mod search;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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
            record(global, json!({"event": "started", "moment": "start", "who": who, "seat": seat, "kind": kind, "on": on}));
        }
    }

    fn search(&self, global: &Path, settings: &BTreeMap<String, Value>, who: &str, seat: Option<String>, ask: search::Ask) {
        let place = search::Place::new(global, |key| setting(settings, key));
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

/// This helper was told already, or cv had nothing for it: the ledger outlives the resident that asked.
fn answered(global: &Path, who: &str) -> bool {
    // fail-open-allow: no ledger, nobody was told; the worst of an unread one is a note said twice
    let ledger = std::fs::read(global.join(LEDGER)).unwrap_or_default();
    ledger.rsplit(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<Value>(l).ok()).any(|row| row["who"] == who && (row["event"] == "told" || row["event"] == "cv gave nothing"))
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
