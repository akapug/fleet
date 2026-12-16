//! The free-slots memo writer (gen3 fleetd/hooks/seatlive.py `SeatLive`, its memo half): what each seat's own hook events
//! say about its subagent room, written to `<state>/stopguard-slots-<seat>.json`, the record the capacity reading and the
//! plan-pace family census read (reading.rs, pace.rs `Census`).
//!
//! THE COUNT IS TAKEN WHEN IT CAN CHANGE. Each hook event a seat fires reaches `note` after its answer (duty 6's observer,
//! `fleetd_hooks::Observed`, bound by the front): a session start, a subagent start or stop, a spawn call and its return, a SendMessage's return,
//! a turn's end, or a seat this writer has no count for yet recounts that session's live subagents (the spawn door's own
//! count, census.rs `live`); the cap is the door's own authorization (`subagent_cap.limit`), and free = cap - running. A
//! memo is written when what it says moves, or when it is due for a fresh stamp (`stopguard.slots_memo_s`/2). A successful
//! spawn's call schedules a recount `stopguard.spawn_recount_s` later, for its own seat alone. Each event also files the
//! session its harness process holds (`<state>/harness-sessions/<pid>.json`), the census's only binding of a process to a
//! session (fleetd-seats `sessions::hook_session`).
//!
//! THE MEASURED MOOD (`<state>/seat-mood/<seat>.measured`, gen3 `measure`, `_write_mood`): each gate refusal (a PreToolUse or
//! Stop the answer refused) is kept by its `[fleet <guard>]` tag for `mood.measured_window_s`; the score, its grinding and
//! stuck bars and the refusal loop are gen 1's; the reading is written when its state changes and at each turn's end.
//!
//! THE CLOCK (`tick`, every `stopguard.slots_memo_s`/2): every register seat whose one live Claude process is proved (its
//! record's `session_pid` while `session_pid_identity` names that process, else the census's one live row) and whose
//! session's transcript is under that process's home is adopted, so a seat idle across a resident restart is counted; every
//! known seat whose harness process still lives is recounted and re-stamped; one whose harness is gone is dropped, so its
//! memo ages out and reads UNKNOWN, never room that isn't there. A SessionEnd drops its seat at once.
//!
//! AN AGY SEAT'S SESSION IS ITS PROCESS'S OWN WORD (gen3 `_bind_own`): a hook payload naming an agy transcript is counted as
//! its tree's top-level conversation (census.rs `agy_parent_transcript`), and the harness process's open presence lock
//! (`agy_session`), read once per process, at a session start and on the clock, names the conversation counted whatever a
//! payload says; a process proved agy whose lock no longer reads counts UNKNOWN and its memo is withdrawn. A DEVIN SEAT
//! (a vendor-cli record the Devin family serves) is counted from its own session store (devin.rs), bound to its one live
//! process's start and its worktree; unproved, its memo is withdrawn. The clock adopts an agy or Devin seat no hook reached
//! by its record's process (never probing a Claude record's process as agy).
//!
//! UNKNOWN, NEVER 0: an unread count writes no memo; a seat whose family custody does not read (FamilyUnknown) has its
//! memo removed.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

/// gen3 seatlive `WRITER` and `MEMO_VERSION`: who wrote a memo, and the version every reader checks.
pub const WRITER: &str = "fleetd";
const MEMO_VERSION: i64 = 1;
/// The events after which a seat's running count can differ from what it was.
const COUNT_EVENTS: [&str; 5] = ["SessionStart", "SubagentStart", "SubagentStop", "Stop", "SessionEnd"];
/// The calls whose child exists only once they return.
const SPAWN_TOOLS: [&str; 3] = ["Agent", "Task", "invoke_subagent"];
/// The calls after whose answer a count moves with no event of its own (a spawn, and a SendMessage resume).
const SETTLE_TOOLS: [&str; 4] = ["Agent", "Task", "invoke_subagent", "SendMessage"];
/// What the memo says of offers (gen 1's offer fold is not moved, as in gen3).
const OFFERS_WHY: &str = "fleetd's producer names no offer rows (offer fold is not carried in fleet 0.1)";
/// The events a refusal is counted at (gen3 `GATE_EVENTS`), and the measured mood's file suffix (gen 1 seatmood_surface).
const GATE_EVENTS: [&str; 2] = ["PreToolUse", "Stop"];
const MEASURED: &str = ".measured";

/// A harness process: its pid and its start ticks (/proc/<pid>/stat field 22).
pub type Harness = (i64, String);
/// What a harness process's own agy record said: the process, and its session or none.
type Own = (Option<Harness>, Option<Map<String, Value>>);

/// One hook event of a seat's, after its answer left: the harness is the hook process's parent, already proved a harness
/// program (or None).
#[derive(Clone, Debug)]
pub struct Note {
    pub seat: String,
    pub event: String,
    pub payload: Map<String, Value>,
    pub harness: Option<Harness>,
    /// The refusal's text on a gate the answer refused.
    pub refused: Option<String>,
}

/// Why a seat's cap did not read: its family custody (its memo is withdrawn), or anything else (nothing is written).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unread {
    FamilyUnknown,
    Other(String),
}

/// What the writer reads, each its own (gen3 SeatLive's injectable readers), so a test plants them.
pub trait Readers: Send + Sync {
    fn now(&self) -> f64;
    /// `stopguard.slots_memo_s` and `stopguard.spawn_recount_s`.
    fn number(&self, key: &str) -> f64;
    /// Where the memos are.
    fn state_dir(&self) -> PathBuf;
    /// Where each harness process's session is filed: the process census's own state dir (gen3 keeps both in one).
    fn sessions_dir(&self) -> PathBuf {
        self.state_dir()
    }
    /// The seat's cap: a count, None for uncapped.
    fn limit(&self, seat: &str) -> Result<Option<i64>, Unread>;
    /// The seat's project and provider word, as its memo says them.
    fn project(&self, seat: &str) -> Value;
    fn provider(&self, seat: &str) -> Value;
    /// The session's live subagents (the spawn door's count), or None when it did not read.
    fn count(&self, payload: &Map<String, Value>, now: f64) -> Option<i64>;
    /// The start ticks of `pid`, or None when it is gone or does not read.
    fn start_of(&self, pid: i64) -> Option<String>;
    /// The register's records, or why they did not read.
    fn members(&self) -> Result<BTreeMap<String, Value>, String>;
    /// The process census's live main rows by seat, `{pid, starttime, session, home, cli}` (one walk an adoption).
    fn rows(&self) -> BTreeMap<String, Vec<Value>>;
    /// The generation of what `members` reads (the held reading's instant): what the writer derived from the register
    /// is kept until it moves. None: never kept, read each time.
    fn generation(&self) -> Option<f64> {
        None
    }
    /// A words setting (`mood.measured_points`, `mood.measured_loop`); none reads gen3's own fallbacks.
    fn words(&self, _key: &str) -> Vec<String> {
        Vec::new()
    }
    /// The agy conversation process `pid` holds by its presence lock (census.rs `agy_session`), or None.
    fn agy_session(&self, _pid: i64) -> Option<Map<String, Value>> {
        None
    }
    /// The seat's register record, or None (a Devin seat is found by it).
    fn record(&self, _seat: &str) -> Option<Value> {
        None
    }
    /// The epoch `pid` started (gen3 vendorctx `started_at`), or None.
    fn started_at(&self, _pid: i64) -> Option<f64> {
        None
    }
    /// The parent of `pid` (/proc/<pid>/stat field 4), or None when it is gone or does not read.
    fn parent_of(&self, _pid: i64) -> Option<i64> {
        None
    }
}

#[derive(Default)]
struct Seat {
    payload: Option<Map<String, Value>>,
    census_payload: Option<Value>,
    harness: Option<Harness>,
    running: Option<i64>,
    doc: Option<Value>,
    written: f64,
    recounts: VecDeque<f64>,
    filed: Option<(Harness, String)>,
    /// When the count was last taken: an unread one is taken again no sooner than `stopguard.unread_recount_s` after it.
    tried: f64,
    /// The gate refusals in the mood's window, (instant, guard), and the last measured mood written.
    refusals: VecDeque<(f64, String)>,
    mood: Option<Value>,
    /// What the harness process's own agy record said last, and the harness once proved agy.
    own: Option<Own>,
    agy: Option<Harness>,
    /// A Devin seat's (store, worktree); Some(None): not a Devin seat; None: its record not read yet.
    devin: Option<Option<(PathBuf, Option<String>)>>,
}

impl Seat {
    /// The agy session the seat's harness holds by its own record (gen3 `_own`).
    fn own(&self) -> Option<&Map<String, Value>> {
        self.own.as_ref().filter(|(h, _)| *h == self.harness).and_then(|(_, got)| got.as_ref())
    }
    /// A process proved agy with no current reading of its own session: its count is UNKNOWN (gen3 `_own_unread`).
    fn own_unread(&self) -> bool {
        self.agy.is_some() && self.agy == self.harness && self.own().is_none()
    }
    fn is_devin(&self) -> bool {
        matches!(self.devin, Some(Some(_)))
    }
}

/// A Devin seat's (store, worktree) from its record (gen3 `_devin_of`), else None.
fn devin_of(record: Option<&Value>) -> Option<(PathBuf, Option<String>)> {
    let record = record?.as_object()?;
    if record.get("harness").and_then(Value::as_str) != Some("vendor-cli")
        || !fleetd_seats::recipe::family_of(record).is_some_and(|f| f.name == "devin")
    {
        return None;
    }
    let worktree = ["worktree", "cwd"].iter().find_map(|k| record.get(*k).and_then(Value::as_str).filter(|w| !w.is_empty()));
    Some((crate::devin::store_of(record)?, worktree.map(str::to_owned)))
}

/// The census carries process start ticks as either a string or an integer.
fn row_start_matches(row: &Value, start: &str) -> bool {
    match &row["starttime"] {
        Value::String(s) => s == start,
        Value::Number(n) => n.to_string() == start,
        _ => false,
    }
}

/// What adoption found a member's process to be (gen3 `_adoptable`).
enum Found {
    Agy(Map<String, Value>),
    Devin((PathBuf, Option<String>)),
    Claude(Map<String, Value>),
}

/// The writer: each seat it knows, by name.
pub struct SeatLive<R: Readers> {
    pub readers: R,
    seats: Mutex<BTreeMap<String, Seat>>,
}

/// The guard a refusal names in its `[fleet <guard>]` tag, else `unnamed` (gen3 `guard_of`).
fn guard_of(err: &str) -> String {
    err.match_indices("[fleet ").find_map(|(i, m)| {
        let rest = &err[i + m.len()..];
        let n = rest.bytes().take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-').count();
        (n > 0 && rest.as_bytes().get(n) == Some(&b']')).then(|| rest[..n].to_owned())
    }).unwrap_or_else(|| "unnamed".into())
}

/// gen3 seatlive `measure` (gen 1 seatmood `_refusal_part` and `_run`): {state, score, reason, cause} over the window's
/// refusals: `mood.measured_points` each and more per repeat of one guard, capped; a run of `mood.measured_loop` refusals
/// by one guard, each within its gap of the last, is stuck; else the score against `mood.measured_stuck_at` and
/// `mood.measured_grind_at`.
fn measure(refusals: &[(f64, String)], now: f64, words: impl Fn(&str) -> Vec<String>, number: impl Fn(&str) -> f64) -> Value {
    let read = |key: &str| -> BTreeMap<String, i64> {
        words(key).iter().filter_map(|w| w.split_once('=')).filter(|(_, v)| !v.trim().is_empty() && v.trim().bytes().all(|c| c.is_ascii_digit()))
            .filter_map(|(k, v)| Some((k.trim().to_owned(), v.trim().parse().ok()?))).collect()
    };
    let (points, looped) = (read("mood.measured_points"), read("mood.measured_loop"));
    let get = |m: &BTreeMap<String, i64>, k: &str, d: i64| m.get(k).copied().unwrap_or(d);
    let mut by: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for (at, guard) in refusals {
        by.entry(guard.as_str()).or_default().push(*at);
    }
    let score = by.values().map(|v| get(&points, "refusal", 6) + get(&points, "repeat", 10) * (v.len() as i64 - 1)).sum::<i64>().min(get(&points, "cap", 50));
    let mins = |at: f64| (((now - at) / 60.0).ceil() as i64).max(1);
    let why = by.iter().min_by_key(|(g, v)| (std::cmp::Reverse(v.len()), *g)).map(|(guard, ats)| {
        let (total, first) = (refusals.len(), ats.iter().copied().fold(f64::INFINITY, f64::min));
        if ats.len() == total {
            format!("{total} refusal{} by {guard} in {} min", if total == 1 { "" } else { "s" }, mins(first))
        } else {
            format!("{total} refusals in {} min, {} by {guard}", mins(refusals.iter().map(|r| r.0).fold(f64::INFINITY, f64::min)), ats.len())
        }
    });
    let (mut run, mut guard, mut last): (i64, Option<&str>, Option<f64>) = (0, None, None);
    for (at, g) in refusals {
        if guard == Some(g.as_str()) && last.is_some_and(|l| at - l <= get(&looped, "gap_s", 120) as f64) {
            run += 1;
        } else {
            (run, guard) = (1, Some(g.as_str()));
        }
        last = Some(*at);
    }
    if run >= get(&looped, "at", 4) {
        return json!({"state": "stuck", "score": score, "reason": format!("{run} refusals in a row by {}", guard.unwrap_or_default()), "cause": "loop:refusal"});
    }
    let state = if score as f64 >= number("mood.measured_stuck_at") { "stuck" } else if score as f64 >= number("mood.measured_grind_at") { "grinding" } else { "flowing" };
    json!({"state": state, "score": score, "cause": if why.is_some() { "refusals" } else { "none" },
           "reason": why.unwrap_or_else(|| "no refusal in the window".into())})
}

/// gen3 seatlive `memo_path` (pace.rs owns the rule both sides read).
pub fn memo_path(dir: &Path, seat: &str) -> PathBuf {
    crate::pace::memo_path(dir, seat)
}

/// The session scope a Claude-shaped payload's census reads: `<session dir>.jsonl` named by the session dir.
fn census_identity(payload: &Map<String, Value>) -> Option<Value> {
    let dir = crate::census::session_dir(&Value::Object(payload.clone()))?;
    let name = dir.file_name()?.to_string_lossy().into_owned();
    Some(json!({"session_id": name, "transcript_path": format!("{}.jsonl", dir.to_string_lossy())}))
}

/// gen3 procs `SESSION_ID`: the words a session may be.
fn session_id_ok(session: &str) -> bool {
    fleetd_seats::sessions::is_valid_session_id(session)
}

impl<R: Readers> SeatLive<R> {
    pub fn new(readers: R) -> SeatLive<R> {
        SeatLive { readers, seats: Mutex::new(BTreeMap::new()) }
    }

    fn half(&self) -> f64 {
        self.readers.number("stopguard.slots_memo_s") / 2.0
    }

    /// One event of `seat`'s, after its answer left (gen3 `note`).
    pub fn note(&self, n: &Note) {
        if n.seat.is_empty() {
            return;
        }
        let now = self.readers.now();
        let mut seats = self.seats.lock().unwrap_or_else(|p| p.into_inner());
        let rec = seats.entry(n.seat.clone()).or_default();
        if n.harness.is_some() {
            rec.harness.clone_from(&n.harness);
        }
        let (mut payload_changed, mut agy_child) = (false, false);
        let agy_path = n.payload.get("transcript_path").and_then(Value::as_str).is_some_and(crate::census::is_agy_transcript);
        if let Some(tpath) = n.payload.get("transcript_path").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            let mut p = Map::new();
            p.insert("session_id".into(), n.payload.get("session_id").cloned().unwrap_or(Value::Null));
            p.insert("transcript_path".into(), json!(tpath));
            let identity = if agy_path {
                // An agy child's events count its tree's top-level conversation (gen3 `agy_parent_transcript`).
                let hint = rec.payload.as_ref().and_then(|p| p.get("transcript_path")?.as_str().map(str::to_owned));
                let root = crate::census::agy_parent_transcript(tpath, hint.as_deref()).unwrap_or_else(|| tpath.to_owned());
                let own = crate::census::agy_transcript_of(tpath).unwrap_or_else(|| tpath.to_owned());
                agy_child = crate::census::normpath(&root) != crate::census::normpath(&own);
                if let Some(cid) = crate::census::agy_conversation_id(&root) {
                    p.insert("session_id".into(), json!(cid));
                }
                p.insert("transcript_path".into(), json!(root));
                Some(Value::Object(p.clone()))
            } else {
                census_identity(&p)
            };
            rec.payload = Some(p);
            payload_changed = identity != rec.census_payload;
            rec.census_payload = identity;
            if payload_changed {
                rec.recounts.clear();
                // A new session is counted at once, whatever the last one's retry clock said, and never carries the last
                // session's count onto its memo (neon's read of d29c61ef6: a switch on a tool call stamped s1's count on s2).
                rec.tried = 0.0;
                rec.running = None;
            }
        }
        let tool = n.payload.get("tool_name").and_then(Value::as_str).unwrap_or_default();
        let spawn = n.event == "PreToolUse" && SPAWN_TOOLS.contains(&tool);
        let settled = matches!(n.event.as_str(), "PostToolUse" | "PostToolUseFailure") && SETTLE_TOOLS.contains(&tool);
        // An unread count (a harness layout this census does not read, a walk past its budget) is retried on its own
        // clock, never on every tool call: on 12-07 a seat whose count stayed unread recounted on each of its hook events
        // (meta b70cab24). An event that can move the count still recounts at once.
        let unread_due = rec.running.is_none() && now - rec.tried >= self.readers.number("stopguard.unread_recount_s");
        let recount = unread_due || COUNT_EVENTS.contains(&n.event.as_str()) || spawn || settled;
        // The harness process's own agy record is read once per process, at a session start, and while unread.
        let read_own = recount && rec.harness.is_some()
            && (rec.own.as_ref().is_none_or(|(h, _)| *h != rec.harness) || n.event == "SessionStart" || rec.own_unread());
        if spawn && n.refused.is_none() {
            rec.recounts.push_back(now + self.readers.number("stopguard.spawn_recount_s"));
        }
        if let Some(refused) = n.refused.as_deref().filter(|_| GATE_EVENTS.contains(&n.event.as_str())) {
            rec.refusals.push_back((now, guard_of(refused)));
        }
        if n.event == "SessionEnd" && !agy_child {
            seats.remove(&n.seat); // the session ended: its memo ages out, never a stale room
            return;
        }
        if rec.devin.is_none() {
            rec.devin = Some(devin_of(self.readers.record(&n.seat).as_ref()));
        }
        payload_changed = self.bind_own(rec, read_own) || payload_changed;
        let session = if rec.own().is_some() || agy_path { rec.payload.as_ref().and_then(|p| p.get("session_id")) } else { n.payload.get("session_id") };
        let session = session.and_then(Value::as_str).map(str::to_owned);
        self.file_session(&n.seat, rec, n.harness.as_ref(), session.as_deref());
        let prev_census = rec.census_payload.clone();
        if recount {
            self.recount(&n.seat, rec, now);
        }
        payload_changed = payload_changed || rec.census_payload != prev_census;
        self.write_slots(&n.seat, rec, now, recount, payload_changed);
        if n.event == "Stop" || n.refused.is_some() {
            self.write_mood(&n.seat, rec, now, n.event == "Stop");
        }
    }

    /// The seat's measured mood, written when its state changes and at each turn's end (gen3 `_write_mood`).
    fn write_mood(&self, seat: &str, rec: &mut Seat, now: f64, force: bool) {
        let window = self.readers.number("mood.measured_window_s");
        while rec.refusals.front().is_some_and(|(at, _)| *at < now - window) {
            rec.refusals.pop_front();
        }
        let got = measure(rec.refusals.make_contiguous(), now, |k| self.readers.words(k), |k| self.readers.number(k));
        if !force && rec.mood.as_ref().is_some_and(|m| m["state"] == got["state"]) {
            return;
        }
        // gen3 mood `_file`: the seat casefolded, when it is a seat token; none is no file.
        let key = seat.to_lowercase();
        let token = key.len() <= 64 && key.bytes().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && key.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c));
        if !token {
            return;
        }
        let path = self.readers.state_dir().join("seat-mood").join(format!("{key}{MEASURED}"));
        let mut doc = got.clone();
        (doc["seat"], doc["at"], doc["by"]) = (json!(seat), json!(now), json!(WRITER));
        let text = serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n";
        let written = path.parent().is_some_and(|d| fleetd_infra::fs::create_private_dirs(d).is_ok())
            && fleetd_infra::fs::replace_atomic(&path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).is_ok();
        if written {
            rec.mood = Some(got);
        }
    }

    /// The session the seat's harness process holds, filed for the census once per change (gen3 `_file_session`,
    /// procs `note_hook_session`).
    fn file_session(&self, seat: &str, rec: &mut Seat, harness: Option<&Harness>, session: Option<&str>) {
        let (Some(harness), Some(session)) = (harness, session) else { return };
        if rec.filed.as_ref().is_some_and(|(h, s)| h == harness && s == session) {
            return;
        }
        // Words that do not read are no filing, and are not retried (gen3 `note_hook_session` answers False, `rec.filed` is set).
        let Ok(pid) = i32::try_from(harness.0) else { return };
        let Ok(start) = harness.1.parse::<u64>() else { return };
        if pid <= 0 || !session_id_ok(session) {
            rec.filed = Some((harness.clone(), session.to_owned()));
            return;
        }
        let dir = self.readers.sessions_dir();
        let filed = fleetd_seats::sessions::hook_session(&dir, pid.unsigned_abs(), &start.to_string(), &fleetd_seats::sessions::SessionConfig::default());
        if matches!(&filed, fleetd_seats::sessions::SessionLookup::Found(info) if info.session_id == session) {
            rec.filed = Some((harness.clone(), session.to_owned()));
            return;
        }
        let folder = dir.join("harness-sessions");
        let doc = json!({"pid": harness.0, "start": harness.1, "session": session, "seat": seat, "at": self.readers.now()});
        let written = std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(&folder).is_ok()
            && fleetd_infra::fs::replace_atomic(&folder.join(format!("{}.json", harness.0)), doc.to_string().as_bytes(),
                                                fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
                .is_ok();
        if written {
            rec.filed = Some((harness.clone(), session.to_owned()));
        }
    }

    /// With `read`, the harness process's own agy record is read; while it names a session, that is the one counted (gen3
    /// `_bind_own`). -> True when the counted session moved.
    fn bind_own(&self, rec: &mut Seat, read: bool) -> bool {
        if read {
            let got = rec.harness.as_ref().and_then(|h| self.readers.agy_session(h.0));
            if got.is_some() {
                rec.agy.clone_from(&rec.harness);
            }
            rec.own = Some((rec.harness.clone(), got));
        }
        let Some(own) = rec.own().cloned() else { return false };
        let moved = rec.census_payload.as_ref() != Some(&Value::Object(own.clone()));
        (rec.payload, rec.census_payload) = (Some(own.clone()), Some(Value::Object(own)));
        if moved {
            rec.recounts.clear();
            rec.tried = 0.0;
            rec.running = None;
        }
        moved
    }

    fn recount(&self, seat: &str, rec: &mut Seat, now: f64) {
        // Only a count that was asked starts the retry clock: a seat whose first event named no transcript is not held off.
        if rec.payload.is_some() || rec.is_devin() || rec.own_unread() {
            rec.tried = now;
        }
        if let Some(Some((store, worktree))) = rec.devin.clone() {
            // A Devin seat's lanes are its store's, bound to its one live process's start and its own worktree.
            let since = rec.harness.as_ref().and_then(|h| self.devin_since(seat, h));
            let worktree = worktree.as_deref().filter(|w| w.starts_with('/'));
            let (Some(since), Some(worktree)) = (since, worktree) else {
                (rec.running, rec.census_payload) = (None, None);
                return;
            };
            let state_dir = self.readers.state_dir();
            let (agents, session, _why) = crate::devin::running(&store, Some(worktree), Some(since), Some(&state_dir));
            rec.running = agents.map(|a| a.len() as i64);
            rec.census_payload = session.map(|s| json!({"session_id": format!("devin:{s}"), "store": store.to_string_lossy()}));
            return;
        }
        rec.running = if rec.own_unread() { None } else { rec.payload.as_ref().and_then(|p| self.readers.count(p, now)) };
    }

    /// Check both identities after reading the ancestry and epoch: either PID may have been reused since the hook or
    /// census. A stale main row contradicts the binding; it must not be filtered out into the no-census fallback.
    fn devin_since(&self, seat: &str, harness: &Harness) -> Option<f64> {
        let census = self.readers.rows();
        let rows = census.get(seat).map(Vec::as_slice).unwrap_or_default();
        let pids = rows.iter().filter_map(|r| r["pid"].as_i64().filter(|p| *p > 0)).collect();
        let main = self.census_main(harness.0, &pids)?;
        let since = self.readers.started_at(main)?;
        let start = self.readers.start_of(harness.0)?;
        if start != harness.1 {
            return None;
        }
        let main_start = if main == harness.0 { start } else { self.readers.start_of(main)? };
        rows.iter().filter(|r| r["pid"].as_i64() == Some(main)).all(|r| row_start_matches(r, &main_start)).then_some(since)
    }

    /// The seat's one live process for a hook's harness `pid`: the harness itself when the census names it alone or names
    /// none (gen3 `_recount`), else the census's one main process when the harness runs beneath it. A Devin CLI that speaks
    /// ACP (3000.15, recipe `acp: true`) runs its agent, and so its tools and hooks, in a `devin acp` child of the pane's
    /// process, while the census keeps main rows only (fleetd-seats duty `rows_of`): the hook's harness is that child, so
    /// a one-pid match withdrew every Devin memo (12-14: devin-pro-dsflash and fleet-rebuild-devin-swe21 read "running
    /// unread" with their stores' subagents working). Two main rows, or a harness outside the main's tree, prove nothing.
    fn census_main(&self, pid: i64, pids: &BTreeSet<i64>) -> Option<i64> {
        if pids.is_empty() || pids.len() == 1 && pids.contains(&pid) {
            return Some(pid);
        }
        let main = match pids.iter().collect::<Vec<_>>()[..] {
            [main] => *main,
            _ => return None,
        };
        let mut seen = BTreeSet::new();
        let mut at = pid;
        while at > 1 && seen.insert(at) {
            at = self.readers.parent_of(at)?;
            if at == main {
                return Some(main);
            }
        }
        None
    }

    fn unlink(&self, seat: &str, rec: &mut Seat) {
        let _ = std::fs::remove_file(memo_path(&self.readers.state_dir(), seat));
        (rec.doc, rec.written) = (None, 0.0);
    }

    /// Write the seat's memo when it moved or is due (gen3 `_write_slots`).
    fn write_slots(&self, seat: &str, rec: &mut Seat, now: f64, force: bool, payload_changed: bool) {
        let half = self.half();
        if !force && !payload_changed && rec.doc.as_ref().is_some_and(|d| d["running"] == json!(rec.running)) && now - rec.written < half {
            return; // nothing an event moved, and not yet due: a plain tool call costs no read at all
        }
        let cap = match self.readers.limit(seat) {
            Ok(cap) => cap,
            Err(Unread::FamilyUnknown) => {
                // No capacity offer from missing identity custody: remove a prior one rather than leave it valid until TTL.
                self.unlink(seat, rec);
                return;
            }
            Err(Unread::Other(_)) => return,
        };
        let Some(running) = rec.running else {
            if rec.is_devin() || (rec.own_unread() && rec.doc.is_some()) {
                self.unlink(seat, rec); // an unproved vendor count is withdrawn now, an inherited memo too
            }
            return; // an unread count writes no memo: the reader then says UNKNOWN for this seat
        };
        // A recount that moved neither the count nor the cap, on the same session and not yet due, writes nothing and reads
        // no roster (12-07: each turn end read the chat roster to build a memo it then found unchanged).
        if !payload_changed
            && rec.doc.as_ref().is_some_and(|d| d["running"] == json!(running) && d["effective"] == json!(cap))
            && now - rec.written < half
        {
            return;
        }
        let mut doc = json!({"seat": seat, "free": cap.map(|c| (c - running).max(0)), "running": running, "effective": cap,
                             "subagents": rec.census_payload, "project": self.readers.project(seat),
                             "family": self.readers.provider(seat), "offers": [], "offers_why": OFFERS_WHY, "by": WRITER});
        // `since`: when this running count and cap began, carried from the memo on disk across a resident restart.
        let path = memo_path(&self.readers.state_dir(), seat);
        let prior = rec.doc.clone().or_else(|| {
            let real = std::fs::canonicalize(&path).ok()?;
            let max = self.readers.number("planner.slots_memo_max_bytes");
            let max = if max.is_finite() && max >= 1.0 { max as u64 } else { 1 << 20 };
            let (bytes, _) = fleetd_infra::fs::read_no_follow(&real, max, false).ok()?;
            fleetd_infra::json::decode::<Value>(&bytes).ok()
        });
        let same = prior.as_ref().is_some_and(|p| {
            p["seat"] == json!(seat) && p["running"] == doc["running"] && p["effective"] == doc["effective"] && p["since"].is_number()
        });
        doc["since"] = if same { prior.map(|p| p["since"].clone()).unwrap_or_default() } else { json!(now) };
        // The same memo, not yet due for a fresh stamp, is not written again: a recount that moved nothing is no write
        // (each write is a resident round and a reader's wake; 12-07, meta b70cab24).
        if Some(&doc) == rec.doc.as_ref() && now - rec.written < half {
            return;
        }
        let mut out = doc.clone();
        out["v"] = json!(MEMO_VERSION);
        out["at"] = json!(now);
        let text = serde_json::to_string_pretty(&out).unwrap_or_default() + "\n";
        let written = path.parent().is_some_and(|d| fleetd_infra::fs::create_private_dirs(d).is_ok())
            && fleetd_infra::fs::replace_atomic(&path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).is_ok();
        if written {
            (rec.doc, rec.written) = (Some(doc), now);
        }
    }

    /// Recount live seats, or only those with a due spawn follow-up; drop dead harnesses (gen3 `tick`). -> (stamped,
    /// dropped).
    pub fn tick(&self, due_only: bool) -> (u32, u32) {
        let now = self.readers.now();
        if !due_only {
            self.adopt();
        }
        let mut seats = self.seats.lock().unwrap_or_else(|p| p.into_inner());
        let names: Vec<String> = seats
            .iter()
            .filter(|(_, r)| !due_only || r.recounts.front().is_some_and(|t| *t <= now))
            .map(|(n, _)| n.clone())
            .collect();
        let (mut stamped, mut dropped) = (0, 0);
        for seat in names {
            let alive = seats[&seat].harness.as_ref().is_some_and(|h| self.readers.start_of(h.0).as_deref() == Some(h.1.as_str()));
            if !alive {
                seats.remove(&seat);
                dropped += 1;
                continue;
            }
            let rec = seats.get_mut(&seat).expect("named above");
            let prev_census = rec.census_payload.clone();
            // An agy process may have moved to another conversation since: its own record is re-read on the clock.
            let mut moved = false;
            if !due_only && rec.agy.is_some() && rec.agy == rec.harness {
                moved = self.bind_own(rec, true);
            }
            self.recount(&seat, rec, now);
            while rec.recounts.front().is_some_and(|t| *t <= now) {
                rec.recounts.pop_front();
            }
            self.write_slots(&seat, rec, now, due_only, moved || rec.census_payload != prev_census);
            stamped += 1;
        }
        (stamped, dropped)
    }

    /// The next instant the clock is due: the periodic tick at `next_tick`, or a seat's spawn follow-up before it.
    pub fn due(&self, next_tick: f64) -> f64 {
        let seats = self.seats.lock().unwrap_or_else(|p| p.into_inner());
        seats.values().filter_map(|r| r.recounts.front().copied()).fold(next_tick, f64::min)
    }

    /// A seat no hook reached this writer (gen3 `adopt`): each register member not known here whose live process is proved
    /// (its record's `session_pid` while `session_pid_identity` names that process, else the census's live rows) is taken
    /// in with that process as its harness: an agy seat by the process's presence lock, a Devin seat by its store, a
    /// Claude-shaped seat by the session its one live process holds and that session's transcript under its home. -> the
    /// seats adopted.
    pub fn adopt(&self) -> Vec<String> {
        let Ok(members) = self.readers.members() else { return Vec::new() };
        let known: Vec<String> = self.seats.lock().unwrap_or_else(|p| p.into_inner()).keys().cloned().collect();
        let members: Vec<(String, Value)> = members.into_iter().filter(|(s, r)| !known.contains(s) && r.is_object()).collect();
        if members.is_empty() {
            return Vec::new();
        }
        let census = self.readers.rows();
        let mut out = Vec::new();
        for (seat, record) in members {
            let rows = census.get(&seat).map(Vec::as_slice).unwrap_or_default();
            let Some((harness, found)) = self.adoptable(rows, &record) else { continue };
            let mut rec = Seat { harness: Some(harness.clone()), devin: Some(None), ..Seat::default() };
            match found {
                Found::Agy(got) => {
                    (rec.own, rec.agy) = (Some((Some(harness), Some(got.clone()))), rec.harness.clone());
                    (rec.payload, rec.census_payload) = (Some(got.clone()), Some(Value::Object(got)));
                }
                Found::Devin(store) => rec.devin = Some(Some(store)),
                Found::Claude(payload) => (rec.census_payload, rec.payload) = (census_identity(&payload), Some(payload)),
            }
            let mut seats = self.seats.lock().unwrap_or_else(|p| p.into_inner());
            if seats.contains_key(&seat) {
                continue;
            }
            seats.insert(seat.clone(), rec);
            out.push(seat);
        }
        out
    }

    /// (the seat's live process, what it is) when proved (gen3 `_adoptable`, `_claude_session`): a non-Claude record's
    /// candidates are read as agy, else as its Devin store; a Claude record's one live process by its own session.
    fn adoptable(&self, rows: &[Value], record: &Value) -> Option<(Harness, Found)> {
        let mut candidates: Vec<Harness> = Vec::new();
        if let (Some(pid), Some(ident)) = (record["session_pid"].as_i64().filter(|p| *p > 0 && record["session_pid"].is_i64()),
                                           record["session_pid_identity"].as_str()) {
            if let Some(start) = self.readers.start_of(pid).filter(|s| ident == format!("proc:{s}")) {
                candidates.push((pid, start));
            }
        }
        let devin = devin_of(Some(record));
        if candidates.is_empty() {
            for row in rows {
                if let Some(pid) = row["pid"].as_i64().filter(|p| *p > 0) {
                    // A replacement adopted here could outlive the stale row and then pass the empty-census fallback.
                    if let Some(start) = self.readers.start_of(pid).filter(|s| devin.is_none() || row_start_matches(row, s)) {
                        candidates.push((pid, start));
                    }
                }
            }
        }
        if !record["harness"].as_str().unwrap_or_default().starts_with("claude-") {
            for (pid, start) in &candidates {
                if let Some(got) = self.readers.agy_session(*pid) {
                    return Some(((*pid, start.clone()), Found::Agy(got)));
                }
                if let Some(store) = devin.clone() {
                    return Some(((*pid, start.clone()), Found::Devin(store)));
                }
            }
        }
        let [(pid, start)] = candidates.as_slice() else { return None };
        let row = rows.iter().find(|r| r["pid"].as_i64() == Some(*pid))?;
        if row["cli"] != "claude" || !row_start_matches(row, start) {
            return None;
        }
        let session = row["session"].as_str().filter(|s| !s.is_empty())?;
        let home = row["home"].as_str().filter(|h| !h.is_empty())?;
        // One transcript reader below every seat reader (fleetd-infra transcript.rs), so adoption and the model column agree.
        let path = fleetd_infra::transcript::newest_transcript(home, session)?.to_string_lossy().into_owned();
        let mut payload = Map::new();
        payload.insert("session_id".into(), json!(session));
        payload.insert("transcript_path".into(), json!(path));
        Some(((*pid, start.clone()), Found::Claude(payload)))
    }
}

/// Duty 2's process census as the clock's adoption reads it: each seat's live main rows (`fleetd_seats::SeatsDuty::live_rows`).
pub type RowsReader = Arc<dyn Fn() -> BTreeMap<String, Vec<Value>> + Send + Sync>;

/// The readers a running front binds (gen3 SeatLive's defaults): the resident's held settings, register and door cap, its
/// live census for the count, duty 2's process census for adoption, the chat roster for a memo's project, and /proc.
pub struct Wired {
    pub resident: Arc<crate::resident::Resident>,
    pub root: PathBuf,
    pub rows: Option<RowsReader>,
    /// The chat store, whose roster names a seat's project (gen3 `seatwho.roster`); None: no project.
    pub chat_dir: Option<PathBuf>,
    /// The process census's state dir, where it reads each harness's filed session; None: the memos' own dir.
    pub sessions_dir: Option<PathBuf>,
}

impl Wired {
    fn settings(&self) -> crate::settings::Settings {
        self.resident.held().inputs.settings.clone().unwrap_or_else(|_| crate::settings::Settings::empty())
    }
}

/// gen3 tokensource `_provider_word`: the provider word a family's seats spend, the FIRST pair naming the family.
pub fn provider_word(family: &str, s: &crate::settings::Settings) -> String {
    let ok = family.len() <= 32
        && family.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && family.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'));
    if !ok {
        return "UNKNOWN".into();
    }
    s.words("capacity.provider_families")
        .iter()
        .filter_map(|w| w.split_once('=').map(|(p, f)| (p.trim().to_owned(), f.trim().to_owned())))
        .find(|(p, f)| !p.is_empty() && f == family)
        .map_or_else(|| family.to_owned(), |(p, _)| p)
}

/// The project a seat's memo carries: the register record's OWN `project`, else the roster row's, else UNKNOWN (Null).
///
/// gen3 `_place` keys on the register's canonical project, and the FLEET FACTS card hands this value to every seat as
/// "computed by fleet, not assumed" — so it must be the field the lead reader uses, never a directory a seat happens to
/// be in. The roster row is a fallback for a seat the register does not carry; it also carries `cwd`, which is why a
/// seat whose cwd differs from its project (a worktree, an ad-hoc checkout) read the wrong one (12-12, meta 73aedfda:
/// cred-steward-seat-next's card said `dev` while its record says `fleet-rebuild`).
fn project_of(record: Option<&Value>, roster: Option<&Value>) -> Value {
    if let Some(own) = record.and_then(|r| r.get("project")).and_then(Value::as_str).filter(|p| !p.is_empty()) {
        return json!(own);
    }
    roster.and_then(|r| r.get("project")).cloned().unwrap_or(Value::Null)
}

impl Readers for Wired {
    fn now(&self) -> f64 {
        fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64())
    }
    fn number(&self, key: &str) -> f64 {
        self.settings().number(key).unwrap_or_default()
    }
    fn words(&self, key: &str) -> Vec<String> {
        self.settings().words(key)
    }
    fn state_dir(&self) -> PathBuf {
        self.settings().path(&self.root, "planner.slots_dir")
    }
    fn sessions_dir(&self) -> PathBuf {
        self.sessions_dir.clone().unwrap_or_else(|| self.state_dir())
    }
    fn limit(&self, seat: &str) -> Result<Option<i64>, Unread> {
        use crate::capacity::Limit;
        match self.resident.held().inputs.limit(seat) {
            Ok(cap) => match cap.limit {
                Limit::Lanes(n) => Ok(Some(n as i64)),
                Limit::Uncapped => Ok(None),
                Limit::Unknown => Err(Unread::Other(cap.source)),
            },
            Err(raised) if raised.kind == "FamilyUnknown" => Err(Unread::FamilyUnknown),
            Err(raised) => Err(Unread::Other(raised.text)),
        }
    }
    fn project(&self, seat: &str) -> Value {
        let record = self.record(seat);
        let own = project_of(record.as_ref(), None);
        if !own.is_null() {
            return own;
        }
        let roster = self.chat_dir.as_ref().and_then(|dir| {
            crate::reading::roster_rows(dir, crate::reading::roster_max(&self.settings())).ok().and_then(|r| r.get(seat).cloned())
        });
        project_of(record.as_ref(), roster.as_ref())
    }
    fn provider(&self, seat: &str) -> Value {
        let held = self.resident.held();
        let s = held.inputs.settings.clone().unwrap_or_else(|_| crate::settings::Settings::empty());
        json!(match held.inputs.family_of(seat) {
            Ok(family) => provider_word(&family, &s),
            Err(_) => "UNKNOWN".to_owned(),
        })
    }
    fn count(&self, payload: &Map<String, Value>, _now: f64) -> Option<i64> {
        self.resident.live_count(&Value::Object(payload.clone()))
    }
    fn start_of(&self, pid: i64) -> Option<String> {
        start_ticks(pid)
    }
    fn members(&self) -> Result<BTreeMap<String, Value>, String> {
        match &self.resident.held().inputs.register {
            Ok(seats) => Ok(seats.iter().filter_map(|(n, s)| Some((n.clone(), s.record.clone()?))).collect()),
            Err(why) => Err(why.clone()),
        }
    }
    fn rows(&self) -> BTreeMap<String, Vec<Value>> {
        self.rows.as_ref().map(|r| r()).unwrap_or_default()
    }
    fn generation(&self) -> Option<f64> {
        Some(self.resident.held().at)
    }
    fn agy_session(&self, pid: i64) -> Option<Map<String, Value>> {
        crate::census::agy_session(pid, Path::new("/proc"))
    }
    fn record(&self, seat: &str) -> Option<Value> {
        self.resident.held().inputs.register.as_ref().ok()?.get(seat)?.record.clone()
    }
    fn started_at(&self, pid: i64) -> Option<f64> {
        // gen3 vendorctx `started_at`: the boot time plus the process's start ticks over the clock's rate.
        let boot = boot_time_epoch()?;
        Some(boot + start_ticks(pid)?.parse::<f64>().ok()? / crate::census::clock_ticks()?)
    }
    fn parent_of(&self, pid: i64) -> Option<i64> {
        use fleetd_seats::census::ProcFs;
        let pid = i32::try_from(pid).ok().filter(|p| *p > 0)?;
        fleetd_seats::census::RealProc::default().stat(pid).ok().flatten().map(|st| i64::from(st.ppid))
    }
}

fn boot_time_epoch() -> Option<f64> {
    static BOOT_TIME: OnceLock<Option<f64>> = OnceLock::new();
    *BOOT_TIME.get_or_init(|| {
        // fail-open-allow: gen3 vendorctx.py started_at answers None on an OSError; no start reads no Devin count (its memo withdrawn)
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()
    })
}

/// A live process's start ticks (/proc/<pid>/stat field 22), or None when it is gone or does not read.
fn start_ticks(pid: i64) -> Option<String> {
    use fleetd_seats::census::ProcFs;
    let pid = i32::try_from(pid).ok().filter(|p| *p > 0)?;
    fleetd_seats::census::RealProc::default().stat(pid).ok().flatten().map(|st| st.starttime.to_string())
}

/// gen3 seatlive `harness_of`: (pid, start ticks) of the process that ran the hook command (the hook process's parent),
/// or None when /proc won't say. Not yet a harness: `proved` decides that.
pub fn harness_of(hook_pid: i32) -> Option<Harness> {
    use fleetd_seats::census::ProcFs;
    let proc = fleetd_seats::census::RealProc::default();
    let parent = proc.stat(hook_pid).ok().flatten()?.ppid;
    let start = proc.stat(parent).ok().flatten()?.starttime;
    Some((i64::from(parent), start.to_string()))
}

/// gen3 seatlive `proved`: `harness` when that very process runs a harness program by the census's one classifier
/// (fleetd-seats census `classify`), else None: a hook orphaned as its harness exited has the user's subreaper for a
/// parent, which must never become a seat's harness (it never dies, so its seat would read alive forever).
pub fn proved(harness: Option<&Harness>, vendored: &BTreeSet<String>) -> Option<Harness> {
    use fleetd_seats::census::{classify, Kind, ProcFs};
    let (pid, start) = harness?;
    let pid32 = i32::try_from(*pid).ok().filter(|p| *p > 1)?;
    let proc = fleetd_seats::census::RealProc::default();
    let st = proc.stat(pid32).ok().flatten()?;
    if st.starttime.to_string() != *start {
        return None;
    }
    let exe = proc.link(pid32, "exe").ok();
    let argv0 = proc.file(pid32, "cmdline").ok().and_then(|raw| {
        raw.split(|b| *b == 0).next().filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned())
    });
    match classify(&st.comm, exe.as_deref(), argv0.as_deref(), vendored) {
        Kind::Anthropic | Kind::Codex | Kind::Vendor => Some((*pid, start.clone())),
        Kind::Other | Kind::Unread => None,
    }
}

/// Bounded hand-over queue for `Clock::note`: full queues drop notes rather than growing unboundedly (healed on next tick).
const CLOCK_QUEUE_BOUND: usize = 256;

enum Msg {
    Note(Note),
    Stop,
}

/// The writer on its own thread: each event's note after its answer has left, and the clock (gen3 `arm`/`_fire`): a
/// periodic recount every `stopguard.slots_memo_s`/2 (at least a second), and each seat's due spawn follow-up alone.
pub struct Clock {
    tx: mpsc::SyncSender<Msg>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Clock {
    pub fn start(live: SeatLive<Wired>) -> Clock {
        Self::start_with(live, CLOCK_QUEUE_BOUND, proved)
    }

    fn start_with<R: Readers + 'static>(
        live: SeatLive<R>,
        bound: usize,
        prove: fn(Option<&Harness>, &BTreeSet<String>) -> Option<Harness>,
    ) -> Clock {
        let (tx, rx) = mpsc::sync_channel(bound.max(1));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("planner-seatlive".into())
            .spawn(move || run(&live, &rx, &stop_flag, prove))
            .ok();
        Clock { tx, stop, thread: Mutex::new(thread) }
    }

    /// One seat's event, handed over: its harness is proved and its memo written on the clock's thread, never the call's.
    pub fn note(&self, n: Note) {
        let _ = self.tx.try_send(Msg::Note(n));
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.try_send(Msg::Stop);
        if let Some(t) = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = t.join();
        }
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Safe bounded wait for `recv_timeout`: non-finite or non-positive values never panic `Duration::from_secs_f64`.
fn wait_duration(wait: f64) -> Duration {
    if wait.is_finite() && wait > 0.0 {
        fleetd_infra::time::safe_duration_secs(wait.min(3600.0))
    } else if wait.is_finite() {
        Duration::ZERO
    } else {
        Duration::from_secs(1)
    }
}

fn run<R: Readers>(
    live: &SeatLive<R>,
    rx: &mpsc::Receiver<Msg>,
    stop: &AtomicBool,
    prove: fn(Option<&Harness>, &BTreeSet<String>) -> Option<Harness>,
) {
    let period = || {
        let p = live.readers.number("stopguard.slots_memo_s") / 2.0;
        if p.is_finite() && p >= 1.0 { p } else { 1.0 }
    };
    let mut next_tick = live.readers.now() + period();
    let mut vendored: Option<(f64, BTreeSet<String>)> = None;
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let now = live.readers.now();
        let due = live.due(next_tick);
        if now.is_finite() && due.is_finite() && now >= due {
            let periodic = now >= next_tick;
            if periodic {
                next_tick = now + period();
            }
            live.tick(!periodic);
            continue;
        }
        match rx.recv_timeout(wait_duration(due - now)) {
            Ok(Msg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Ok(Msg::Note(mut n)) => {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                // The register's vendor comms, kept for the held reading's generation: never a copy of every record a
                // note (12-07, meta b70cab24: a 100-seat register cloned on each hook event).
                let generation = live.readers.generation();
                if generation.is_none() || vendored.as_ref().is_none_or(|(g, _)| Some(*g) != generation) {
                    let set: BTreeSet<String> = live
                        .readers
                        .members()
                        .map(|m| m.values().filter_map(Value::as_object).flat_map(fleetd_seats::census::vendor_names).collect())
                        .unwrap_or_default();
                    vendored = Some((generation.unwrap_or(f64::NAN), set));
                }
                n.harness = prove(n.harness.as_ref(), vendored.as_ref().map(|(_, v)| v).expect("set above"));
                live.note(&n);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let now = live.readers.now();
                let periodic = now >= next_tick;
                if periodic {
                    next_tick = now + period();
                }
                live.tick(!periodic);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeState {
        now: Mutex<f64>,
        dir: PathBuf,
        log: Mutex<Vec<&'static str>>,
        gate: Mutex<()>,
    }

    struct FakeReaders(Arc<FakeState>);

    impl Readers for FakeReaders {
        fn now(&self) -> f64 {
            *self.0.now.lock().unwrap()
        }
        fn number(&self, key: &str) -> f64 {
            match key {
                "stopguard.slots_memo_s" => 4.0,
                "stopguard.spawn_recount_s" => 2.0,
                "planner.slots_memo_max_bytes" => 65536.0,
                _ => 0.0,
            }
        }
        fn state_dir(&self) -> PathBuf {
            self.0.dir.clone()
        }
        fn limit(&self, _seat: &str) -> Result<Option<i64>, Unread> {
            Ok(Some(4))
        }
        fn project(&self, _seat: &str) -> Value {
            Value::Null
        }
        fn provider(&self, _seat: &str) -> Value {
            json!("claude")
        }
        fn count(&self, _payload: &Map<String, Value>, _now: f64) -> Option<i64> {
            let _g = self.0.gate.lock().unwrap();
            self.0.log.lock().unwrap().push("count");
            Some(1)
        }
        fn start_of(&self, _pid: i64) -> Option<String> {
            self.0.log.lock().unwrap().push("tick");
            Some("100".into())
        }
        fn members(&self) -> Result<BTreeMap<String, Value>, String> {
            Ok(BTreeMap::new())
        }
        fn rows(&self) -> BTreeMap<String, Vec<Value>> {
            BTreeMap::new()
        }
    }

    fn fake_note(seat: &str, event: &str) -> Note {
        let mut payload = Map::new();
        payload.insert("session_id".into(), json!("s1"));
        payload.insert("transcript_path".into(), json!("/tmp/s1.jsonl"));
        Note {
            seat: seat.into(),
            event: event.into(),
            payload,
            harness: Some((42, "100".into())),
            refused: None,
        }
    }

    /// The card's project is the seat RECORD's, never the roster row's, and the control is a seat whose cwd would
    /// answer something else: a roster row carrying `cwd` beside a differing `project` is the live shape that made
    /// cred-steward-seat-next's card read `dev` while its record says `fleet-rebuild` (12-12, meta 73aedfda).
    #[test]
    fn the_memo_project_is_the_records_and_a_differing_cwd_never_wins() {
        let record = json!({"project": "fleet-rebuild", "role": "lead", "cwd": "/work/somewhere-else"});
        let roster = json!({"project": "dev", "cwd": "/work/somewhere-else"});
        assert_eq!(project_of(Some(&record), Some(&roster)), json!("fleet-rebuild"),
                   "the record's project wins; a roster row whose cwd differs from the project must not");
        // A seat the register does not carry falls back to its roster row.
        assert_eq!(project_of(None, Some(&roster)), json!("dev"), "no record: the roster row answers");
        // A record with no project is not a record with project Null: the roster row still answers.
        assert_eq!(project_of(Some(&json!({"role": "lead"})), Some(&roster)), json!("dev"), "a record without a project falls back");
        // Neither source names one: UNKNOWN (Null), never a guessed word.
        assert_eq!(project_of(Some(&json!({"role": "lead"})), None), Value::Null, "no source: UNKNOWN, not a guess");
        assert_eq!(project_of(None, None), Value::Null);
        // An empty project on the record is no answer (it would otherwise beat the roster with an empty word).
        assert_eq!(project_of(Some(&json!({"project": ""})), Some(&roster)), json!("dev"), "an empty record project is no answer");
    }

    #[test]
    fn dropping_clock_stops_and_joins_worker_thread() {
        let state = Arc::new(FakeState {
            now: Mutex::new(1000.0),
            dir: std::env::temp_dir().join(format!("g5-clock-drop-{}", std::process::id())),
            log: Mutex::new(Vec::new()),
            gate: Mutex::new(()),
        });
        let clock = Clock::start_with(SeatLive::new(FakeReaders(Arc::clone(&state))), 4, |h, _| h.cloned());
        assert_eq!(Arc::strong_count(&state), 2, "worker thread holds its own Arc<FakeState>");
        drop(clock);
        assert_eq!(Arc::strong_count(&state), 1, "Drop joined the worker thread and released FakeState");
    }

    #[test]
    fn due_tick_runs_before_draining_queued_notes_and_stop_succeeds_when_full() {
        let dir = std::env::temp_dir().join(format!("g5-clock-starve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = Arc::new(FakeState {
            now: Mutex::new(1000.0),
            dir: dir.clone(),
            log: Mutex::new(Vec::new()),
            gate: Mutex::new(()),
        });
        let clock = Clock::start_with(SeatLive::new(FakeReaders(Arc::clone(&state))), 4, |h, _| h.cloned());
        // Hold the gate so the worker blocks inside `count()` on the first note while we fill the channel and advance `now`.
        let hold = state.gate.lock().unwrap();
        clock.note(fake_note("seat-a", "SessionStart"));
        std::thread::sleep(Duration::from_millis(20));
        for _ in 0..16 {
            clock.note(fake_note("seat-a", "SubagentStart"));
        }
        *state.now.lock().unwrap() = 1010.0;
        drop(hold);
        // After the first note finishes (`log[0] == "count"`), `now >= due` must run `tick` (`log[1] == "tick"`)
        // BEFORE draining any of the queued `SubagentStart` notes.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while state.log.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        {
            let log = state.log.lock().unwrap();
            assert!(log.len() >= 2, "expected first note + due tick: {log:?}");
            assert_eq!(log[0], "count", "first note ran: {log:?}");
            assert_eq!(log[1], "tick", "due tick ran before queued notes: {log:?}");
        }
        // Now pause inside `count()`, fill the bounded channel to capacity, and verify `stop()` exits promptly.
        let hold2 = state.gate.lock().unwrap();
        clock.note(fake_note("seat-a", "SubagentStart"));
        std::thread::sleep(Duration::from_millis(10));
        for _ in 0..16 {
            clock.note(fake_note("seat-a", "SubagentStart"));
        }
        drop(hold2);
        clock.stop();
        assert_eq!(Arc::strong_count(&state), 1, "stop() joined the worker even with a full channel");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// gen3 hotfix dc75601a838c (duty 06-hooks-rulehost): gen3's seatlive reached `pk.timer` through the hooks pk shim
    /// (`fleetd/hooks/pk.py`) whose fixed re-export list lacked `timer`, so the clock raised AttributeError at compose
    /// and no memo was ever written. Gen5 has no Python shim: the clock is `Clock` (its `planner-seatlive` thread) and
    /// a note lands its memo on that thread. This pins the arm-and-deliver half of that behaviour; the shim itself
    /// cannot exist in Rust (a missing re-export is a compile error, not an AttributeError).
    #[test]
    fn gen3_dc75601a838c_the_clock_arms_and_a_note_lands_its_memo() {
        let dir = std::env::temp_dir().join(format!("g5-dc75601a838c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = Arc::new(FakeState {
            now: Mutex::new(1000.0),
            dir: dir.clone(),
            log: Mutex::new(Vec::new()),
            gate: Mutex::new(()),
        });
        let clock = Clock::start_with(SeatLive::new(FakeReaders(Arc::clone(&state))), 4, |h, _| h.cloned());
        clock.note(fake_note("seat-a", "SessionStart"));
        let memo = memo_path(&dir, "seat-a");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !memo.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        clock.stop();
        let doc: Value = std::fs::read_to_string(&memo)
            .ok()
            .and_then(|t| fleetd_infra::json::decode::<Value>(t.as_bytes()).ok())
            .expect("the armed clock's note must land its memo (gen3 dc75601a838c: the arm raised AttributeError instead)");
        assert_eq!(doc["seat"], json!("seat-a"), "{doc}");
        assert_eq!(doc["running"], json!(1), "{doc}");
        assert_eq!(doc["effective"], json!(4), "{doc}");
        assert_eq!(doc["free"], json!(3), "{doc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reader that counts what the writer asks of it (12-07, meta b70cab24: the writer's work per hook event).
    struct Counting {
        now: Mutex<f64>,
        dir: PathBuf,
        unread: bool,
        counts: std::sync::atomic::AtomicUsize,
        members: std::sync::atomic::AtomicUsize,
    }

    impl Counting {
        fn new(tag: &str, unread: bool) -> Arc<Counting> {
            let dir = std::env::temp_dir().join(format!("g5-seatlive-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Arc::new(Counting { now: Mutex::new(1000.0), dir, unread, counts: Default::default(), members: Default::default() })
        }
        fn at(&self, t: f64) {
            *self.now.lock().unwrap() = t;
        }
        fn counts(&self) -> usize {
            self.counts.load(Ordering::SeqCst)
        }
    }

    impl Readers for Arc<Counting> {
        fn now(&self) -> f64 {
            *self.now.lock().unwrap()
        }
        fn number(&self, key: &str) -> f64 {
            match key {
                "stopguard.slots_memo_s" => 4.0,
                "stopguard.spawn_recount_s" => 2.0,
                "stopguard.unread_recount_s" => 30.0,
                "planner.slots_memo_max_bytes" => 65536.0,
                _ => 0.0,
            }
        }
        fn state_dir(&self) -> PathBuf {
            self.dir.clone()
        }
        fn limit(&self, _seat: &str) -> Result<Option<i64>, Unread> {
            Ok(Some(4))
        }
        fn project(&self, _seat: &str) -> Value {
            Value::Null
        }
        fn provider(&self, _seat: &str) -> Value {
            json!("claude")
        }
        fn count(&self, payload: &Map<String, Value>, _now: f64) -> Option<i64> {
            self.counts.fetch_add(1, Ordering::SeqCst);
            let s2 = payload.get("session_id") == Some(&json!("s2"));
            (!self.unread).then_some(if s2 { 0 } else { 1 })
        }
        fn start_of(&self, _pid: i64) -> Option<String> {
            Some("100".into())
        }
        fn members(&self) -> Result<BTreeMap<String, Value>, String> {
            self.members.fetch_add(1, Ordering::SeqCst);
            Ok(BTreeMap::new())
        }
        fn rows(&self) -> BTreeMap<String, Vec<Value>> {
            BTreeMap::new()
        }
        fn generation(&self) -> Option<f64> {
            Some(1.0)
        }
    }

    fn memo_at(dir: &Path, seat: &str) -> Option<f64> {
        let text = std::fs::read_to_string(memo_path(dir, seat)).ok()?;
        fleetd_infra::json::decode::<Value>(text.as_bytes()).ok()?["at"].as_f64()
    }

    /// Work per event is bounded: a seat whose count does not read is recounted once per `stopguard.unread_recount_s`,
    /// not on each of its N tool calls (12-07: every hook event of such a seat walked its transcripts and /proc).
    #[test]
    fn an_unread_count_is_retried_on_its_clock_not_on_every_tool_call() {
        let r = Counting::new("unread", true);
        let live = SeatLive::new(Arc::clone(&r));
        for i in 0..200 {
            r.at(1000.0 + f64::from(i) * 0.1);
            live.note(&fake_note("seat-a", "PreToolUse"));
        }
        assert_eq!(r.counts(), 1, "200 tool calls inside unread_recount_s recount an unread seat once");
        r.at(1031.0);
        live.note(&fake_note("seat-a", "PreToolUse"));
        assert_eq!(r.counts(), 2, "past unread_recount_s the unread count is tried again");
        live.note(&fake_note("seat-a", "Stop"));
        assert_eq!(r.counts(), 3, "an event that can move the count still recounts at once");
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    /// A recount that moves nothing writes no memo until it is due for a fresh stamp: N turn ends are one write, so the
    /// resident watching the memos is not woken N times.
    #[test]
    fn a_recount_that_moves_nothing_writes_no_memo() {
        let r = Counting::new("nowrite", false);
        let live = SeatLive::new(Arc::clone(&r));
        live.note(&fake_note("seat-a", "SessionStart"));
        let first = memo_at(&r.dir, "seat-a").expect("the first count lands a memo");
        for i in 1..=100 {
            r.at(1000.0 + f64::from(i) * 0.01);
            live.note(&fake_note("seat-a", "Stop"));
        }
        assert_eq!(r.counts(), 101, "each turn end recounts");
        assert_eq!(memo_at(&r.dir, "seat-a"), Some(first), "an unmoved count rewrote the memo");
        r.at(1003.0);
        live.note(&fake_note("seat-a", "Stop"));
        assert_eq!(memo_at(&r.dir, "seat-a"), Some(1003.0), "past slots_memo_s/2 the memo is stamped afresh");
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    /// A seat that moves to a new session on a plain tool call is counted afresh: its memo never carries the last
    /// session's count under the new session's name.
    #[test]
    fn a_session_switch_on_a_tool_call_never_carries_the_last_count() {
        let r = Counting::new("switch", false);
        let live = SeatLive::new(Arc::clone(&r));
        live.note(&fake_note("seat-a", "SessionStart"));
        let mut next = fake_note("seat-a", "PreToolUse");
        next.payload.insert("session_id".into(), json!("s2"));
        next.payload.insert("transcript_path".into(), json!("/tmp/s2.jsonl"));
        r.at(1000.5);
        live.note(&next);
        let memo: Value = fleetd_infra::json::decode(std::fs::read_to_string(memo_path(&r.dir, "seat-a")).unwrap().as_bytes()).unwrap();
        assert_eq!(memo["running"], json!(0), "the new session's memo carries the old session's count: {memo}");
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    /// The clock reads the register once a generation, never once a note (12-07: a 100-seat register cloned per event).
    #[test]
    fn the_register_is_read_once_a_generation_not_once_a_note() {
        let r = Counting::new("members", false);
        let clock = Clock::start_with(SeatLive::new(Arc::clone(&r)), 256, |h, _| h.cloned());
        for _ in 0..50 {
            clock.note(fake_note("seat-a", "SessionStart"));
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while r.counts() < 50 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        clock.stop();
        assert_eq!(r.counts(), 50, "every note was taken");
        assert_eq!(r.members.load(Ordering::SeqCst), 1, "50 notes in one generation read the register once");
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    #[test]
    fn wait_duration_handles_non_finite_and_non_positive_values() {
        assert_eq!(wait_duration(f64::NAN), Duration::from_secs(1));
        assert_eq!(wait_duration(f64::INFINITY), Duration::from_secs(1));
        assert_eq!(wait_duration(f64::NEG_INFINITY), Duration::from_secs(1));
        assert_eq!(wait_duration(0.0), Duration::ZERO);
        assert_eq!(wait_duration(-5.0), Duration::ZERO);
        assert_eq!(wait_duration(2.5), Duration::from_secs_f64(2.5));
        assert_eq!(wait_duration(999_999.0), Duration::from_secs(3600));
    }

    #[test]
    fn wired_project_skips_roster_when_record_has_project_and_falls_back_when_missing() {
        let dir = std::env::temp_dir().join(format!("g5-wired-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(dir.join("seats/has-proj.json"), br#"{"family":"claude","project":"from-record"}"#).unwrap();
        std::fs::write(dir.join("seats/no-proj.json"), br#"{"family":"claude"}"#).unwrap();
        // Large padded .roster.json (~120 KiB) so reading it shows up unmistakably in rchar.
        let roster = json!({
            "has-proj": {"project": "from-roster", "pad": "r".repeat(60_000)},
            "no-proj": {"project": "fallback-proj", "pad": "r".repeat(60_000)},
        });
        std::fs::write(chat.join(".roster.json"), roster.to_string()).unwrap();

        let resident = Arc::new(crate::resident::Resident::start(&dir));
        let wired = Wired {
            resident: Arc::clone(&resident),
            root: dir.clone(),
            rows: None,
            chat_dir: Some(chat),
            sessions_dir: None,
        };

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };

        // Seat with `project` in register record returns it WITHOUT reading .roster.json.
        let b0 = rchar();
        for _ in 0..5 {
            assert_eq!(wired.project("has-proj"), json!("from-record"));
        }
        let delta = rchar().saturating_sub(b0);
        assert!(delta < 10_000, "Wired::project should skip .roster.json when record has project (read {delta} B)");

        // Seat lacking `project` in register record falls back to .roster.json.
        assert_eq!(wired.project("no-proj"), json!("fallback-proj"));

        resident.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The Devin family's running count through an ACP child (12-14, Fleet RSH `cap-reader-meta-1214`).
#[cfg(test)]
mod devin_acp_tests {
    use super::*;

    /// A Devin seat whose pane process (pid 10) runs the agent in an ACP child (pid 11), as Devin 3000.15 does: the
    /// census row is the main process alone, the hook's harness is the child.
    struct Acp {
        dir: PathBuf,
        record: Value,
        rows: Vec<Value>,
        parents: BTreeMap<i64, i64>,
    }

    impl Readers for Acp {
        fn now(&self) -> f64 {
            2_000_000_100.0
        }
        fn number(&self, key: &str) -> f64 {
            match key {
                "stopguard.slots_memo_s" => 4.0,
                "planner.slots_memo_max_bytes" => 65536.0,
                _ => 0.0,
            }
        }
        fn state_dir(&self) -> PathBuf {
            self.dir.clone()
        }
        fn limit(&self, _seat: &str) -> Result<Option<i64>, Unread> {
            Ok(Some(4))
        }
        fn project(&self, _seat: &str) -> Value {
            Value::Null
        }
        fn provider(&self, _seat: &str) -> Value {
            json!("devin")
        }
        fn count(&self, _payload: &Map<String, Value>, _now: f64) -> Option<i64> {
            None
        }
        fn start_of(&self, pid: i64) -> Option<String> {
            Some((pid * 10).to_string())
        }
        fn members(&self) -> Result<BTreeMap<String, Value>, String> {
            Ok(BTreeMap::new())
        }
        fn rows(&self) -> BTreeMap<String, Vec<Value>> {
            BTreeMap::from([("dv".to_owned(), self.rows.clone())])
        }
        fn record(&self, _seat: &str) -> Option<Value> {
            Some(self.record.clone())
        }
        fn started_at(&self, pid: i64) -> Option<f64> {
            (pid == 10 || pid == 11).then_some(2_000_000_000.0)
        }
        fn parent_of(&self, pid: i64) -> Option<i64> {
            self.parents.get(&pid).copied()
        }
    }

    /// A store in the CLI's own shape: one session in `/w` active after the process started, one subagent head working.
    fn store(data: &Path) {
        let path = data.join("devin/cli/sessions.db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let con = rusqlite::Connection::open(&path).unwrap();
        con.execute_batch(
            "create table sessions (id text primary key, last_activity_at real, working_directory text);
             create table subagent_heads (session_id text not null, agent_id text not null, chain_node_id integer not null,
                 updated_at real not null, primary key (session_id, agent_id));
             create table message_nodes (row_id integer primary key autoincrement, session_id text not null,
                 node_id integer not null, chat_message text not null, unique (session_id, node_id));
             insert into sessions values ('s1', 2000000050.0, '/w');
             insert into subagent_heads values ('s1', 'a1', 1, 2000000060.0);",
        )
        .unwrap();
    }

    fn acp(name: &str, parents: &[(i64, i64)]) -> (Acp, PathBuf) {
        let dir = std::env::temp_dir().join(format!("g5devinacp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        store(&data);
        let record = json!({"seat": "dv", "harness": "vendor-cli", "cli": "devin", "worktree": "/w",
                            "agent_cmd": format!("env XDG_DATA_HOME={} devin --model swe", data.display())});
        let memo = memo_path(&dir, "dv");
        let rows = vec![json!({"pid": 10, "starttime": "100", "cli": "vendor", "child": false})];
        (Acp { dir, record, rows, parents: parents.iter().copied().collect() }, memo)
    }

    fn hook(harness: i64) -> Note {
        let harness = Some((harness, (harness * 10).to_string()));
        Note { seat: "dv".into(), event: "Stop".into(), payload: Map::new(), harness, refused: None }
    }

    /// RED on origin/main 5466d03688: the hook's harness (the ACP child, 11) is not the census's one main row (10), so the
    /// recount withdrew the count and no memo was written: the board read "devin-pro-dsflash running unread".
    #[test]
    fn a_devin_seat_whose_hooks_fire_from_its_acp_child_reads_its_running_subagents() {
        let (readers, memo) = acp("child", &[(11, 10), (10, 1)]);
        let dir = readers.dir.clone();
        let live = SeatLive::new(readers);
        live.note(&hook(11));
        let doc: Value = serde_json::from_slice(&std::fs::read(&memo).expect("a Devin seat with a proved process writes its memo"))
            .unwrap();
        assert_eq!(doc["running"], json!(1), "the store's one working subagent is the seat's running count: {doc}");
        assert_eq!(doc["effective"], json!(4), "{doc}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reused_main_pid_cannot_supply_a_devin_count_or_be_adopted() {
        let (readers, memo) = acp("reused-main", &[(11, 10)]);
        let mut live = SeatLive::new(readers);
        live.readers.rows[0]["starttime"] = json!(100);
        live.note(&hook(10));
        assert!(memo.exists(), "a matching numeric main start proves a direct hook");
        live.readers.rows[0]["starttime"] = json!(99);
        live.note(&hook(11));
        assert!(!memo.exists(), "even a live child cannot prove a reused main PID");
        live.note(&hook(10));
        assert!(!memo.exists(), "matching the main PID alone cannot restore the memo");
        assert!(live.adoptable(&live.readers.rows, &live.readers.record).is_none());
        let _ = std::fs::remove_dir_all(live.readers.dir);
    }

    #[test]
    fn reused_harness_pid_withdraws_the_devin_count_even_without_a_census() {
        let (readers, memo) = acp("reused-child", &[(11, 10)]);
        let mut live = SeatLive::new(readers);
        let stale = Note { harness: Some((11, "109".into())), ..hook(11) };
        live.note(&hook(11));
        assert!(memo.exists());
        live.note(&stale);
        assert!(!memo.exists(), "ancestry cannot prove a reused child PID");
        live.readers.rows.clear();
        live.note(&hook(11));
        assert!(memo.exists(), "no main row still permits the live harness itself");
        live.note(&stale);
        assert!(!memo.exists(), "the fallback must prove the harness start too");
        let _ = std::fs::remove_dir_all(live.readers.dir);
    }

    /// The control: a harness outside the main row's tree proves nothing, so no count is written (UNKNOWN, never 0).
    #[test]
    fn a_harness_outside_the_census_main_tree_writes_no_devin_count() {
        let (readers, memo) = acp("stranger", &[(12, 7), (7, 1)]);
        let dir = readers.dir.clone();
        let live = SeatLive::new(readers);
        live.note(&hook(12));
        assert!(!memo.exists(), "a process the census does not prove the seat's must not carry its count");
        let _ = std::fs::remove_dir_all(dir);
    }
}
