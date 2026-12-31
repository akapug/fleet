//! Work in flight after a seat's own hooks recorded its turn end: the signals a turn end does not stop.
//!
//! The one reader: [`crate::gather::session_hook_turn`] answers [`WORKING`] for a hook turn end with work in flight, and
//! [`crate::gather::LiveReads::turn`] (the walk and duty 2's facts, so `fleet seat state`, `fleet seat close`, the boards)
//! reads it as a turn in flight (`TURN_MID`, Working) with the signal named. Relaunch's resume, the rest door, goal-rearm,
//! the owner pause's freeze and the model switch read the same word and treat it as not ended.
//!
//! COST: per hook-ended seat, the hook record already read, one stat of the transcript (its tail read again only when it
//! changed), one directory listing of its subagents, and, for its live process, its fds and TCP table when it rides a
//! proxy plus its descendants' children lists and cmdlines. No /proc-wide walk.

use crate::pytext::clip;
use fleetd_infra::time::state_age as age;
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const WORKING: &str = "WORKING";
/// How recent a hook call or a subagent transcript write after the turn end must be to read as work (prior default of seats.working_write_s).
pub const WORKING_WRITE_DEFAULT_S: f64 = 300.0;
/// How a WORKING reason starts, so the state's reason names the signal ([`crate::state::Facts::classify`]).
pub const LEAD: &str = "work in flight after its turn ended";

/// The bars one read is judged by.
#[derive(Clone, Copy, Debug)]
pub struct Bars {
    pub write_s: f64,
    pub tail_bytes: u64,
}

/// Why the seat's session still works after its hook turn end at `ended`, or None when every signal holds still.
/// `record` is the seat's record (config_home, session_pid and its identity, harness, proxy directory); `proc_root` is
/// `/proc` (a test's fake tree).
pub fn in_flight(global: &Path, proc_root: &Path, record: &Map<String, Value>, session: &str, ended: f64, now: f64, bars: Bars) -> Option<String> {
    in_flight_with_counters(global, proc_root, record, session, ended, now, bars, None)
}

/// Same as [`in_flight`], reusing caller-loaded hook `counters` when already read so `hook_word`
/// never reads and parses `counters.json` twice per idle seat.
#[allow(clippy::too_many_arguments)]
pub(crate) fn in_flight_with_counters(
    global: &Path,
    proc_root: &Path,
    record: &Map<String, Value>,
    session: &str,
    ended: f64,
    now: f64,
    bars: Bars,
    preloaded_counters: Option<&Map<String, Value>>,
) -> Option<String> {
    let transcript = transcript_of(record, session);
    if let Some(why) = transcript.as_deref().and_then(|p| goes_on(p, ended, now, bars.tail_bytes)) { return Some(why); }
    if bars.write_s > 0.0 {
        if let Some(why) = hook_call_after(global, session, ended, now, bars.write_s, preloaded_counters) {
            return Some(why);
        }
        if let Some(why) = transcript.as_deref().and_then(|p| subagent_write_after(p, ended, now, bars.write_s)) {
            return Some(why);
        }
    }
    let pid = live_pid(proc_root, record)?;
    if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY) {
        if let Some(port) = crate::proxy::proxy_port(record).filter(|p| (1..=65535).contains(p)) {
            let open = open_requests(proc_root, pid, port as u16);
            if open > 0 {
                return Some(format!("{open} request(s) of its process are open at its proxy port {port}"));
            }
        }
    }
    tool_process(proc_root, pid).map(|(child, head)| format!("a live tool process of its own runs (pid {child}: {head})"))
}

fn transcript_of(record: &Map<String, Value>, session: &str) -> Option<PathBuf> {
    let home = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty())?;
    crate::facts::newest_transcript(home, session)
}

// -- what shows of its work at all --------------------------------------------------------------------------------------

/// Why an agent is silent, where that can be told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    NotRunning,
    ModelUnreachable,
    ModelFails,
    /// Words somebody left in its input line keep every message out, and fleet does not lift them ([`crate::host::leftwords`]).
    WordsInItsLine,
}

/// What shows of a seat's work ([`signs`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Signs {
    /// The newest second it did something: a tool call, words of its own, a turn that ended well.
    pub worked: Option<f64>,
    /// Something of its own runs now.
    pub busy: bool,
    pub why: Option<Why>,
    /// The second the model's own failure was written; an older one than the question says nothing of it.
    pub why_at: Option<f64>,
}

/// What shows of `seat`'s work, for whoever waits on it: what it DID, never that a turn is open, for a turn whose model is
/// gone stays open and is written again at each try. None: nothing of it is seen here (it runs on another computer, or its
/// program leaves no account), and whoever asks guesses nothing.
pub fn signs(global: &Path, proc_root: &Path, seat: &str, record: &Map<String, Value>, now: f64) -> Option<Signs> {
    if crate::census::remote_node(&Value::Object(record.clone())).is_some() || crate::guest::gate_file(global, &seat.to_ascii_lowercase()).exists() {
        return None;
    }
    let session = record.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let mut signs = Signs::default();
    let store = crate::opencodestore::store_of(global, seat, record);
    // Whether this program leaves anything here to be seen at all. An OpenCode seat keeps its store; of another, its hooks
    // or its transcript.
    let mut seen = store.is_some();
    if let Some(session) = session {
        let hooked = crate::gather::hook_times(global, session, now);
        let wrote = transcript_of(record, session).and_then(|path| std::fs::metadata(path).ok()).map(|m| m.mtime() as f64);
        seen |= hooked.is_some() || wrote.is_some();
        let ended = crate::gather::hook_turn_ended(global, session, now);
        signs.worked = [hooked.and_then(|(call, ..)| call), ended, wrote].into_iter().flatten().reduce(f64::max);
        if let Some(said) = store.and_then(|store| crate::opencodestore::progress(&store, session, now).ok()) {
            signs.worked = [signs.worked, said.worked].into_iter().flatten().reduce(f64::max);
            (signs.busy, signs.why, signs.why_at) = (said.busy, said.why, said.why_at);
        }
    }
    // Proven gone, never guessed: also where the sweep has cleared the pid and left its note.
    if crate::duty::proven_ended(proc_root, record) {
        return Some(Signs { busy: false, why: Some(Why::NotRunning), ..signs });
    }
    if let Some(pid) = live_pid(proc_root, record) {
        signs.busy |= tool_process(proc_root, pid).is_some();
    }
    if record.get("handle").and_then(Value::as_str).is_some_and(crate::host::leftwords::stands) {
        return Some(Signs { why: Some(Why::WordsInItsLine), why_at: None, ..signs });
    }
    seen.then_some(signs)
}

/// Signal 1: the seat's own conversation went on after the turn end its hooks recorded.
fn goes_on(transcript: &Path, ended: f64, now: f64, tail_bytes: u64) -> Option<String> {
    // Only a mid-turn record dated after the turn end: a fold or a resume writes a prompt or a tool result the seat
    // never answers, and such a record is older than the turn end its hooks recorded since.
    match ending(transcript, tail_bytes)? {
        Ending::Mid(what, Some(at)) | Ending::ToolCall(what, Some(at)) if at > ended => Some(format!("its transcript's newest record, {} ago, is mid-turn ({what})", age(now.max(at) - at))),
        _ => None,
    }
}

/// Whether the seat's own conversation, helpers and background work aside, ran on after the turn end at `ended`.
pub(crate) fn own_work_after(record: &Map<String, Value>, session: &str, counters: &Map<String, Value>, ended: f64, now: f64, bars: Bars) -> bool {
    counters.get("call-at").and_then(Value::as_f64).is_some_and(|at| at > ended && now - at <= bars.write_s)
        || transcript_of(record, session).is_some_and(|p| goes_on(&p, ended, now, bars.tail_bytes).is_some())
}

/// Whether a turn of the seat ENDED after `after`, by the one record its family keeps: Claude Code's transcript
/// where the seat has one, else the turn end fleet's own hooks dated (agy, Devin:
/// [`crate::gather::hook_turn_ended`]). Neither read: None, which clears nothing. In a transcript, a main-chain
/// reply that stopped as a turn does, its own timestamp later than `after`; an API error ends a turn without
/// completing one, and a helper's reply is not the seat's.
pub(crate) fn turn_completed_after(global: &Path, record: &Map<String, Value>, session: &str, after: f64, now: f64, tail_bytes: u64) -> Option<f64> {
    let Some(transcript) = transcript_of(record, session) else {
        return crate::gather::hook_turn_ended(global, session, now).filter(|at| *at > after);
    };
    let lines = crate::gather::tail_lines(&transcript, tail_bytes)?;
    lines.iter().rev().filter_map(|line| serde_json::from_str::<Value>(line).ok()).find_map(|rec| {
        let flag = |k: &str| rec.get(k).and_then(Value::as_bool).unwrap_or(false);
        if rec.get("type").and_then(Value::as_str) != Some("assistant") || flag("isSidechain") || flag("isApiErrorMessage") { return None; }
        let stop = rec.get("message").and_then(|m| m.get("stop_reason")).and_then(Value::as_str);
        if !matches!(stop, Some("end_turn" | "stop_sequence" | "max_tokens")) { return None; }
        let at = rec.get("timestamp").and_then(Value::as_str).and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339)?.as_unix_f64();
        (at > after).then_some(at)
    })
}


#[derive(Clone, Debug, PartialEq)]
pub enum Ending {
    Ended,
    /// What the record is, and its own timestamp (None when it carries none that reads).
    Mid(String, Option<f64>),
    /// Mid-turn and held by an OPEN TOOL CALL: the model asked for tools and one of them has no result yet.
    ToolCall(String, Option<f64>),
}

type Stamp = (i64, i64, u64);
type EndingMemo = HashMap<PathBuf, (Stamp, Option<Ending>)>;
static ENDINGS: OnceLock<Mutex<EndingMemo>> = OnceLock::new();
/// The most transcripts held; past it the memo starts over (a seat's transcript changes per session, so it only grows).
const ENDINGS_MAX: usize = 4096;

/// The ending of the transcript at `path`, or None when its tail holds no main-chain record that decides one.
pub fn ending(path: &Path, tail_bytes: u64) -> Option<Ending> {
    let st = std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file())?;
    let stamp = (st.mtime(), st.mtime_nsec(), st.size());
    let memo = ENDINGS.get_or_init(Mutex::default);
    if let Some((held, got)) = memo.lock().ok()?.get(path) {
        if *held == stamp {
            return got.clone();
        }
    }
    // The newest record that decides does so whatever stands above it; only after a tool's result the calls above count.
    let got = match main_ending(&crate::gather::tail_lines(path, tail_bytes.min(crate::gather::TAIL_NEAR))?) {
        Some(Ending::ToolCall(what, at)) if what.starts_with("a tool call") => Some(Ending::ToolCall(what, at)),
        Some(Ending::Ended) => Some(Ending::Ended),
        _ => main_ending(&crate::gather::tail_lines(path, tail_bytes)?),
    };
    let mut held = memo.lock().ok()?;
    if held.len() >= ENDINGS_MAX {
        held.clear();
    }
    held.insert(path.to_path_buf(), (stamp, got.clone()));
    got
}

/// The newest main-chain record that decides: an assistant message's stop reason (end_turn, stop_sequence, max_tokens,
/// refusal or an API error end a turn; tool_use or another reason is mid-turn; none decides nothing), a user record (a tool result or a prompt opens
/// work; an interruption notice ends it), Claude Code's own turn-end records (stop_hook_summary, turn_duration,
/// away_summary, a hook's hook_stopped_continuation). A sidechain, meta, local-command or compact-summary record, any other attachment and every bookkeeping type
/// (queue-operation, file-history-snapshot, ...) decide nothing.
pub fn main_ending(lines: &[String]) -> Option<Ending> {
    for line in lines.iter().rev() {
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else { continue };
        let flag = |k: &str| rec.get(k).and_then(Value::as_bool).unwrap_or(false);
        let at = rec.get("timestamp").and_then(Value::as_str).and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339).map(fleetd_infra::time::UtcTimestamp::as_unix_f64);
        if flag("isSidechain") || flag("isMeta") || flag("isCompactSummary") {
            continue;
        }
        match rec.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if flag("isApiErrorMessage") {
                    return Some(Ending::Ended);
                }
                let message = rec.get("message");
                return match message.and_then(|m| m.get("stop_reason")).and_then(Value::as_str) {
                    Some("end_turn" | "stop_sequence" | "max_tokens" | "refusal") => Some(Ending::Ended),
                    Some("tool_use") => Some(Ending::ToolCall(format!("a tool call{}", tool_names(message)), at)),
                    Some(other) => Some(Ending::Mid(format!("an assistant message that stopped on {other}"), at)),
                    None => continue,
                };
            }
            Some("user") => {
                let content = rec.get("message").and_then(|m| m.get("content"));
                let text = match content {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(blocks)) => {
                        if blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                            if let Some(what) = open_call(lines, rec.get("message").and_then(Value::as_object)) {
                                return Some(Ending::ToolCall(what, at));
                            }
                            return Some(Ending::Mid("a tool result the model has not answered".to_owned(), at));
                        }
                        blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(" ")
                    }
                    _ => String::new(),
                };
                let text = text.trim_start();
                if text.starts_with("[Request interrupted") {
                    return Some(Ending::Ended);
                }
                if text.starts_with("<local-command-") || text.starts_with("<command-name>") || text.starts_with("<command-message>") {
                    continue;
                }
                return Some(Ending::Mid("a prompt the model has not answered".to_owned(), at));
            }
            Some("system") => match rec.get("subtype").and_then(Value::as_str) {
                Some("stop_hook_summary" | "turn_duration" | "away_summary") => return Some(Ending::Ended),
                _ => continue,
            },
            // A hook's answer ended the turn between two tool calls: no reply follows the tool result before it.
            Some("attachment") if rec.get("attachment").and_then(|a| a.get("type")).and_then(Value::as_str) == Some("hook_stopped_continuation") => return Some(Ending::Ended),
            _ => continue,
        }
    }
    None
}

/// The tool call of the reply above `result` that no record answered: Claude Code writes one record per tool_use, so
/// a reply that called two tools in parallel and had one answered leaves the other running. The ids this result
/// answers stand in the `tool_result` blocks of its OWN `content` — never on its message; the reply they belong to is
/// every record under the same `message.id`, and a call is held when ANY id it asked for has no result of its own.
/// None decides nothing, as this crate's gauges always do: no result that reads, no call that reads, or every call
/// answered (the hung request after a tool result, which must still read jammed).
fn open_call(lines: &[String], msg: Option<&Map<String, Value>>) -> Option<String> {
    let ids: BTreeSet<String> = msg.and_then(|m| m.get("content")).and_then(Value::as_array).map(|blocks| blocks.iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        .filter_map(|b| b.get("tool_use_id").and_then(Value::as_str).map(str::to_owned)).collect()).unwrap_or_default();
    if ids.is_empty() {
        return None;
    }
    let parsed: Vec<Value> = lines.iter().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect();
    // ONE REPLY: every record under the `message.id` those results answer, not only the newest — Claude Code writes
    // one record per tool_use, so a reply that called two tools in parallel is several records under one `message.id`.
    let replies: BTreeSet<String> = parsed.iter().filter(|r| crate::fold::uses(r).iter().any(|id| ids.contains(id)))
        .filter_map(|r| r.get("message").and_then(|m| m.get("id")).and_then(Value::as_str).map(str::to_owned)).collect();
    let asked: BTreeSet<String> = parsed.iter()
        .filter(|r| r.get("message").and_then(|m| m.get("id")).and_then(Value::as_str).is_some_and(|id| replies.contains(id)))
        .flat_map(crate::fold::uses).collect();
    let answered: BTreeSet<String> = parsed.iter().flat_map(crate::fold::results).collect();
    let held = asked.iter().filter(|id| !answered.contains(*id)).count();
    (held > 0).then(|| format!("{held} of its {} tool calls with no result yet", asked.len()))
}

fn tool_names(message: Option<&Value>) -> String {
    let names: Vec<&str> = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")).filter_map(|b| b.get("name").and_then(Value::as_str)).collect())
        .unwrap_or_default();
    if names.is_empty() { String::new() } else { format!(": {}", names.join(", ")) }
}

// -- 2. writes after the turn end ------------------------------------------------------------------------------------

/// A hook call of the session (its own `call-at` or a subagent's `helper-call-at`) after its turn end and within `window`.
fn hook_call_after(
    global: &Path,
    session: &str,
    ended: f64,
    now: f64,
    window: f64,
    preloaded_counters: Option<&Map<String, Value>>,
) -> Option<String> {
    let owned;
    let counters = match preloaded_counters {
        Some(c) => c,
        None => {
            owned = crate::gather::hook_record(global, Some(session)).0?;
            &owned
        }
    };
    let at = |key: &str| counters.get(key).filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|t| *t <= now + 60.0);
    [("call-at", "its own"), ("helper-call-at", "a subagent's")]
        .into_iter()
        .filter_map(|(key, whose)| at(key).map(|t| (t, whose)))
        .filter(|(t, _)| *t > ended && now - *t <= window)
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(t, whose)| format!("its hooks saw {whose} call {} ago, after its turn end (working window {} s)", age((now - t).max(0.0)), window as i64))
}

/// A subagent transcript (`<project>/<session>/subagents/*.jsonl`) written after the turn end and within `window`.
fn subagent_write_after(transcript: &Path, ended: f64, now: f64, window: f64) -> Option<String> {
    let session = transcript.file_name()?.to_str().and_then(fleetd_infra::transcript::stem)?;
    let folder = transcript.with_file_name(session).join("subagents");
    let mut newest: Option<(f64, String)> = None;
    for entry in std::fs::read_dir(&folder).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".jsonl") {
            continue;
        }
        let Ok(st) = entry.metadata() else { continue };
        let at = st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9;
        if newest.as_ref().is_none_or(|(best, _)| at > *best) {
            newest = Some((at, name));
        }
    }
    let (at, name) = newest?;
    (at > ended && now - at <= window).then(|| format!("its subagent transcript {name} was written {} ago, after its turn end (working window {} s)", age((now - at).max(0.0)), window as i64))
}

// -- a pane-read seat (a vendor CLI: pi, Devin, OpenCode) ---------------------------------------------------------

/// Why a seat whose turn is read from its pane (crate::gather::LiveReads::turn's driver branch) is working although its pane says quiet or stalled, or None.
pub fn pane_in_flight(global: &Path, proc_root: &Path, record: &Map<String, Value>, leader: Option<i64>, chat_seen: Option<f64>, now: f64, window: f64) -> Option<String> {
    if window > 0.0 {
        if let Some(at) = chat_seen.filter(|at| *at <= now + 60.0 && now - *at <= window) {
            return Some(format!("it was active in chat {} ago (working window {} s)", age((now - at).max(0.0)), window as i64));
        }
        // A named run directory wins even if its ledger is absent: an old default ledger is not this turn.
        let dir = crate::recipe::pi_run_dir(record).map(PathBuf::from).or_else(|| {
            let seat = record.get("seat").and_then(Value::as_str).filter(|s| crate::record::valid_name(s));
            record.get("directory").and_then(Value::as_str).filter(|d| !d.is_empty()).map(PathBuf::from)
                .or_else(|| seat.map(|s| crate::record::kept_dir(global, &global.join("seats"), s, "pi"))).map(|d| d.join("pi"))
        });
        let ledger = dir.map(|d| d.join("pi-local-ledger.jsonl"));
        if let Some((ledger, st)) = ledger.and_then(|l| std::fs::metadata(&l).ok().map(|st| (l, st))) {
            let at = st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9;
            if now - at <= window && !pi_turn_ended(&ledger) {
                return Some(format!("its pi ledger recorded a model call {} ago (working window {} s)", age((now - at).max(0.0)), window as i64));
            }
        }
    }
    let pid = live_pid(proc_root, record).or_else(|| leader.filter(|l| *l > 1 && proc_root.join(l.to_string()).is_dir()))?;
    tool_process(proc_root, pid).map(|(child, head)| format!("a live tool process of its own runs (pid {child}: {head})"))
}

/// The tail of a pi ledger one look reads. Its longest row of 3,938 was 5.7 KB.
const PI_LEDGER_TAIL_BYTES: u64 = 64 * 1024;

/// Whether the newest record of a pi ledger that decides leaves no turn running: a `Stop` hook that held nothing, or a session start nothing has followed (a new agent's first words waited out the working window).
fn pi_turn_ended(ledger: &Path) -> bool {
    let lines = crate::gather::tail_lines(ledger, PI_LEDGER_TAIL_BYTES).unwrap_or_default();
    lines.iter().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find_map(|r| {
        match (r.get("ev").and_then(Value::as_str)?, r.get("event").and_then(Value::as_str)) {
            ("request" | "response", _) => Some(false),
            ("hook", Some("Stop")) => Some(!crate::pytext::py_truthy(r.get("blocked"))),
            ("hook", Some("SessionStart")) => Some(true),
            ("hook", Some("UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure")) => Some(false),
            _ => None,
        }
    }) == Some(true)
}

/// The chat presence beats under a chat dir (fleetd-chat `touch_seen`: `<chat>/state/seen/.seen.<key>`, then the legacy
/// `<chat>/.seen.<key>`), for a reader that holds no chat store (duty 2's facts pass).
pub struct BeatChat(pub PathBuf);

impl crate::gather::ChatReads for BeatChat {
    fn roster(&self) -> Result<Map<String, Value>, String> {
        Err("this reader holds no roster".to_owned())
    }
    fn last_seen(&self, seat: &str, _row: &Map<String, Value>) -> Result<Option<f64>, String> {
        let key = crate::gather::seat_key(seat);
        let mut best: Option<f64> = None;
        for beat in [self.0.join("state").join("seen").join(format!(".seen.{key}")), self.0.join(format!(".seen.{key}"))] {
            match std::fs::metadata(&beat) {
                Ok(st) => best = Some(best.unwrap_or(0.0).max(st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("presence beat {} would not stat: {e}", beat.display())),
            }
        }
        Ok(best)
    }
}

// -- 3 and 4. its live process ----------------------------------------------------------------------------------------

/// The seat's recorded process when it is still that process (its pid and start identity), else None.
pub fn live_pid(proc_root: &Path, record: &Map<String, Value>) -> Option<i64> {
    let pid = record.get("session_pid").filter(|v| !v.is_boolean()).and_then(Value::as_i64).filter(|p| *p > 0)?;
    let identity = record.get("session_pid_identity").and_then(Value::as_str);
    (crate::lifecycle::alive(&crate::lifecycle::RealStat::at(proc_root), pid, identity) == Some(true)).then_some(pid)
}

/// Short-lived per-thread snapshot of ESTABLISHED `(remote_port, inode)` pairs from `/proc/<pid>/net/{tcp,tcp6}`,
/// keyed by `(proc_root, ns/net target)`. Within a single census pass (~20-70 ms across all proxy seats), seats
/// sharing a Linux network namespace reuse the first read instead of re-reading ~134 KB of procfs per seat.
/// Fake `/proc` trees without `ns/net` bypass the snapshot and read directly.
struct NetTcpSnap {
    proc_root: PathBuf,
    net_ns: std::ffi::OsString,
    at: std::time::Instant,
    established: Vec<(u16, u64)>,
}

const NET_TCP_SNAP_TTL: std::time::Duration = std::time::Duration::from_millis(500);

static NET_TCP_SNAP: OnceLock<Mutex<Option<NetTcpSnap>>> = OnceLock::new();

fn parse_established_tcp(table: &str, out: &mut Vec<(u16, u64)>) {
    for row in table.lines().skip(1) {
        let mut fields = row.split_whitespace();
        let Some(rem_addr) = fields.nth(2) else { continue };
        let Some(st) = fields.next() else { continue };
        if st != "01" {
            continue;
        }
        let Some(inode_str) = fields.nth(5) else { continue };
        let Some(port_hex) = rem_addr.rsplit(':').next() else { continue };
        let (Ok(port), Ok(inode)) = (u16::from_str_radix(port_hex, 16), inode_str.parse::<u64>()) else {
            continue;
        };
        out.push((port, inode));
    }
}

fn read_established_tcp(dir: &Path) -> Vec<(u16, u64)> {
    let mut out = Vec::new();
    for t in ["tcp", "tcp6"] {
        // fail-open-allow: a TCP table that will not read (the process ended, or no tcp6) shows no open request; the hook record still decides
        if let Ok(table) = std::fs::read_to_string(dir.join("net").join(t)) {
            parse_established_tcp(&table, &mut out);
        }
    }
    out
}

fn read_established_tcp_for_ns(proc_root: &Path, dir: &Path, net_ns: &std::ffi::OsStr) -> Vec<(u16, u64)> {
    if proc_root == Path::new("/proc") {
        let same_ns = std::fs::read_link("/proc/self/ns/net")
            .ok()
            .is_some_and(|mine| mine.as_os_str() == net_ns);
        if same_ns {
            if let Some(sockets) = fleetd_infra::proc::established_tcp_sockets() {
                return sockets;
            }
        }
    }
    read_established_tcp(dir)
}

/// How many of `pid`'s sockets are ESTABLISHED to `port` (its own view of the TCP tables).
pub fn open_requests(proc_root: &Path, pid: i64, port: u16) -> usize {
    let dir = proc_root.join(pid.to_string());
    let Ok(fds) = std::fs::read_dir(dir.join("fd")) else { return 0 };
    let mut inodes: Vec<u64> = fds
        .flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter_map(|link| {
            link.to_str()
                .and_then(|l| l.strip_prefix("socket:["))
                .and_then(|l| l.strip_suffix(']'))
                .and_then(|s| s.parse::<u64>().ok())
        })
        .collect();
    if inodes.is_empty() {
        return 0;
    }
    inodes.sort_unstable();
    inodes.dedup();
    let count_matching = |established: &[(u16, u64)]| -> usize {
        established
            .iter()
            .filter(|&&(p, ino)| p == port && inodes.binary_search(&ino).is_ok())
            .count()
    };
    if let Ok(net_ns) = std::fs::read_link(dir.join("ns").join("net")) {
        let net_ns = net_ns.into_os_string();
        let now = std::time::Instant::now();
        let lock = NET_TCP_SNAP.get_or_init(|| Mutex::new(None));
        if let Ok(slot) = lock.lock() {
            if let Some(s) = slot.as_ref() {
                if s.proc_root == proc_root && s.net_ns == net_ns && now.duration_since(s.at) < NET_TCP_SNAP_TTL {
                    return count_matching(&s.established);
                }
            }
        }
        let established = read_established_tcp_for_ns(proc_root, &dir, &net_ns);
        let ans = count_matching(&established);
        if let Ok(mut slot) = lock.lock() {
            *slot = Some(NetTcpSnap {
                proc_root: proc_root.to_path_buf(),
                net_ns,
                at: now,
                established,
            });
        }
        return ans;
    }
    count_matching(&read_established_tcp(&dir))
}

/// How deep and how wide a seat's process tree is read.
const TREE_HOPS: usize = 64;
const TREE_MAX: usize = 4096;

/// The kernel's own children of `pid` (every thread's `task/<tid>/children` on Linux; `proc_listchildpids` on macOS).
fn children(proc_root: &Path, pid: i64) -> Vec<i64> {
    #[cfg(target_os = "macos")]
    if proc_root == Path::new("/proc") {
        let Ok(pid_u32) = u32::try_from(pid) else { return Vec::new() };
        return fleetd_infra::proc::children_of(pid_u32).into_iter().map(i64::from).collect();
    }
    let Ok(tasks) = std::fs::read_dir(proc_root.join(pid.to_string()).join("task")) else { return Vec::new() };
    let mut found: Vec<i64> = tasks
        .flatten()
        // fail-open-allow: a thread that ended between the listing and the read has no children to show
        .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|text| text.split_whitespace().filter_map(|w| w.parse().ok()).collect::<Vec<i64>>())
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

fn argv(proc_root: &Path, pid: i64) -> Vec<String> {
    #[cfg(target_os = "macos")]
    if proc_root == Path::new("/proc") {
        let Ok(pid_u32) = u32::try_from(pid) else { return Vec::new() };
        return fleetd_infra::proc::macos_procargs2(pid_u32)
            .map(|a| a.argv.into_iter().map(|w| String::from_utf8_lossy(&w).into_owned()).collect())
            .unwrap_or_default();
    }
    // fail-open-allow: gather::proc_cmdline's rule: an unread cmdline (a process gone mid-walk) is no tool shell
    std::fs::read(proc_root.join(pid.to_string()).join("cmdline"))
        .map(|raw| raw.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect())
        .unwrap_or_default()
}

/// A tool shell: Claude Code's Bash tool runs each command under its shell snapshot, and the hub-cost hook wraps it in
/// a `call_<hex>.sh` or `repl_<uuid>.sh` script.
pub(crate) fn tool_shell(command: &str) -> bool {
    command.contains("/shell-snapshots/snapshot-") || command.contains("/hub-cost/scripts/") || crate::wake::waiters::wrapper_end(command).is_some()
}

/// Every tool shell under `pid` and each process below it, with its start time. Claude Code ends them itself on /exit and
/// SIGTERM; a SIGKILL of it leaves them running with nobody to read them (scripts/helper-resume-toy).
pub fn tool_trees(proc_root: &Path, pid: i64) -> Vec<(i32, u64)> {
    below(proc_root, pid, &|_| false).into_iter().filter(|(_, _, tool)| *tool).map(|(pid, born, _)| (pid, born)).collect()
}

/// Every process below `pid`, with its start time and whether it is, or runs under, a tool shell. One `stop_at` names is
/// listed and nothing below it is read.
pub(crate) fn below(proc_root: &Path, pid: i64, stop_at: &dyn Fn(i32) -> bool) -> Vec<(i32, u64, bool)> {
    let (mut todo, mut seen, mut found) = (vec![(pid, false)], BTreeSet::from([pid]), Vec::new());
    while let Some((at, inside)) = todo.pop() {
        if seen.len() > TREE_MAX { break; }
        for child in children(proc_root, at) {
            if !seen.insert(child) { continue; }
            let inside = inside || tool_shell(&argv(proc_root, child).join(" "));
            let Ok(pid) = i32::try_from(child) else { continue };
            if let Ok((_, born)) = crate::wake::relaunch::stat_info(proc_root, pid) { found.push((pid, born, inside)); }
            if !stop_at(pid) { todo.push((child, inside)); }
        }
    }
    found
}

/// The first live tool process under any of `pids` (the seat's processes), or Err when one of them is not in the process
/// table, so no absence is proven. The relaunch guard asks it of a shell its transcript launched and never saw end.
pub fn tool_process_of(proc_root: &Path, pids: &[i64]) -> Result<Option<(i64, String)>, String> {
    if pids.is_empty() {
        return Err("no process of the seat is named".to_owned());
    }
    if let Some(gone) = pids.iter().find(|p| !proc_exists(proc_root, **p)) {
        return Err(format!("process {gone} is not in the process table"));
    }
    Ok(pids.iter().find_map(|pid| tool_process(proc_root, *pid)))
}

/// The background tasks of Claude Code whose output file (`tasks/<id>.output`, a background shell's stdout) a process in
/// or below `pids` holds open, and whether some working tool tree there holds none, so that it cannot be told whose it is.
pub(crate) fn held_tasks(proc_root: &Path, pids: &[i64]) -> (BTreeSet<String>, bool) {
    let held = |pid: i64| -> Vec<String> {
        let Ok(fds) = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")) else { return Vec::new() };
        fds.flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .filter(|to| to.parent().and_then(Path::file_name).is_some_and(|d| d == "tasks"))
            .filter_map(|to| {
                let name = to.file_name()?.to_string_lossy();
                let clean = fleetd_infra::proc::strip_deleted(&name);
                clean.strip_suffix(".output").filter(|s| !s.is_empty()).map(str::to_owned)
            })
            .collect()
    };
    let (mut ids, mut unmatched) = (BTreeSet::new(), false);
    ids.extend(pids.iter().copied().flat_map(held));
    let mut todo: Vec<(i64, usize)> = pids.iter().map(|p| (*p, 0)).collect();
    let mut seen: BTreeSet<i64> = pids.iter().copied().collect();
    while let Some((at, depth)) = todo.pop() {
        if depth >= TREE_HOPS || seen.len() > TREE_MAX {
            return (ids, true);
        }
        for child in children(proc_root, at) {
            if !seen.insert(child) { continue; }
            let words = argv(proc_root, child);
            if tool_shell(&words.join(" ")) {
                if working_tree(proc_root, child, words).is_some() {
                    let below_it = below(proc_root, child, &|_| false).into_iter().map(|(pid, _, _)| i64::from(pid));
                    let own: Vec<String> = std::iter::once(child).chain(below_it).flat_map(held).collect();
                    unmatched |= own.is_empty();
                    ids.extend(own);
                }
                continue;
            }
            ids.extend(held(child));
            todo.push((child, depth + 1));
        }
    }
    (ids, unmatched)
}

fn proc_exists(proc_root: &Path, pid: i64) -> bool {
    #[cfg(target_os = "macos")]
    if proc_root == Path::new("/proc") {
        return u32::try_from(pid).is_ok_and(fleetd_infra::proc::macos_pid_exists);
    }
    proc_root.join(pid.to_string()).join("task").is_dir()
}

/// The first live tool process tree under `pid` that is not a waiter's: (its pid, what it runs).
pub fn tool_process(proc_root: &Path, pid: i64) -> Option<(i64, String)> {
    let mut todo = vec![(pid, 0usize)];
    let mut seen = BTreeSet::from([pid]);
    while let Some((at, depth)) = todo.pop() {
        if depth >= TREE_HOPS || seen.len() > TREE_MAX {
            break;
        }
        for child in children(proc_root, at) {
            if !seen.insert(child) {
                continue;
            }
            let words = argv(proc_root, child);
            if tool_shell(&words.join(" ")) {
                if let Some(head) = working_tree(proc_root, child, words) {
                    return Some((child, head));
                }
                continue;
            }
            todo.push((child, depth + 1));
        }
    }
    None
}

/// The index just past a hook tool script in `command`: a hub-cost `call_`/`repl_` wrapper, else any
/// `hub-cost/scripts/<name>.sh` (pi's `chatcmpl-tool-<id>.sh`): the command it runs begins there.
pub(crate) fn script_end(command: &str) -> Option<usize> {
    crate::wake::waiters::wrapper_end(command).or_else(|| {
        let at = command.find("/hub-cost/scripts/")?;
        command[at..].find(".sh").map(|end| at + end + 3)
    })
}

/// The tool tree at `root`: None when any process of it is a `fleet chat wait` (the seat's waiter), else the command it runs.
fn working_tree(proc_root: &Path, root: i64, root_words: Vec<String>) -> Option<String> {
    let mut todo = vec![(root, root_words, 0usize)];
    let mut head: Option<String> = None;
    let mut count = 0usize;
    while let Some((at, words, depth)) = todo.pop() {
        count += 1;
        if crate::wake::waiters::words(&words).is_some() {
            return None;
        }
        let command = words.join(" ");
        if head.is_none() {
            if let Some(end) = script_end(&command) {
                head = Some(command[end..].trim().to_owned()).filter(|h| !h.is_empty());
            }
        }
        if depth < TREE_HOPS && count < TREE_MAX {
            for child in children(proc_root, at) {
                todo.push((child, argv(proc_root, child), depth + 1));
            }
        }
    }
    let head = head.unwrap_or_else(|| argv(proc_root, root).join(" "));
    Some(clip(&head, 160))
}
