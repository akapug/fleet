//! THE COUNT IS TAKEN WHEN IT CAN CHANGE. Each hook event a seat fires reaches `note` after its answer (duty 6's observer,
//! `fleetd_hooks::Observed`, bound by the front): a session start, a subagent start or stop, a spawn call and its return, a SendMessage's return,
//! a turn's end, or a seat this writer has no count for yet recounts that session's live subagents (the spawn door's own
//! count, census.rs `live`); the cap is the door's own authorization (`subagent_cap.limit`), and free = cap - running. A
//! memo is written when what it says moves, or when it is due for a fresh stamp (`stopguard.slots_memo_s`/2). A successful
//! spawn's call schedules a recount `SPAWN_RECOUNT_S` (2 s) later, for its own seat alone. Each event also files the
//! session its harness process holds (`<state>/harness-sessions/<pid>.json`), the census's only binding of a process to a
//! session (fleetd-seats `sessions::hook_session`).
//!
//! THE CLOCK (`tick`, every `bones.lanecap.sample_s`, at the latest each `stopguard.slots_memo_s`/2): every register seat whose one live Claude process is proved (its
//! record's `session_pid` while `session_pid_identity` names that process, else the census's one live row) and whose
//! session's transcript is under that process's home is adopted, so a seat idle across a resident restart is counted; every
//! known seat whose harness process still lives is recounted and re-stamped; one whose harness is gone is dropped, so its
//! memo ages out and reads UNKNOWN, never room that isn't there. A SessionEnd drops its seat at once.
//!
//! THE ONE COUNT. `alive` (written as `running` too, its first name, which readers and older releases ask), `working` and
//! `waiting` with their minute `at` are the published count of a seat's helpers: the board, the ladder, lane-fill, the
//! Utilization page, seat-facts.json and lane-capacity.jsonl read it and count nothing themselves. Only the spawn door and
//! a start of fleet's own count anew, through the same census (resident.rs `lanes_live`, `living`), at the moment of the
//! start. The clock counts every seat once a `bones.lanecap.sample_s`, reads the memo back as its readers read it, and a
//! memo this writer did not write, or could not, that says another number than the helpers just counted is told once and
//! written anew ([`SeatLive::differs`]). A count that moved since the last look is no difference: it is published.
//!
//! A RENAMED SEAT'S EVENTS COUNT THE SEAT IT IS NOW: a process started before its seat was renamed fires its hooks under the
//! old name, which no register record holds; the rename lineage (fleetd-seats record `lineage_name`) names the seat it is,
//! and its events count that seat's memo, never a memo under a name nobody reads.
//!
//! UNKNOWN, NEVER 0: an unread count writes no memo; a seat whose family custody does not read (FamilyUnknown) has its
//! memo removed.

use serde_json::{json, Map, Value};
use crate::census::LiveSplit;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

pub const WRITER: &str = "fleetd";
const MEMO_VERSION: i64 = 1;
/// The events after which a seat's running count can differ from what it was.
const COUNT_EVENTS: [&str; 5] = ["SessionStart", "SubagentStart", "SubagentStop", "Stop", "SessionEnd"];
/// The calls whose child exists only once they return.
const SPAWN_TOOLS: [&str; 3] = ["Agent", "Task", "invoke_subagent"];
/// The calls after whose answer a count moves with no event of its own (a spawn, a SendMessage resume, and agy's stop of a helper).
const SETTLE_TOOLS: [&str; 5] = ["Agent", "Task", "invoke_subagent", "SendMessage", "manage_subagents"];
/// The mark the front leaves on a Devin call that wakes a finished helper: its input is not handed over, and it starts none.
pub const WAKES: &str = "_fleet_wakes";
const DIFF_SETTLE_S: f64 = 30.0;
const OFFERS_WHY: &str = "fleetd's producer names no offer rows (offer fold is not carried in fleet 0.1)";
const GATE_EVENTS: [&str; 2] = ["PreToolUse", "Stop"];
const MEASURED: &str = ".measured";
/// The most event names the writer keeps a rename reading for; past it the readings are read again.
const RENAMES_MAX: usize = 256;
/// File identity and modification stamp: the canonical `FileStamp`.
type FileStamp = fleetd_infra::filecache::FileStamp;
/// Settled stamp of a proven-absent path: inode 0 never matches a real file.
const ABSENT_STAMP: FileStamp = fleetd_infra::filecache::FileStamp {
    dev: 0, ino: 0, len: 0, mtime: 0, mtime_nsec: 0, ctime: 0, ctime_nsec: 0,
};
/// Maximum entries kept in the process-incarnation proof cache (`proved`).
const PROVED_CACHE_MAX: usize = 256;
/// Maximum entries kept in the per-writer agy parent-transcript resolution cache.
const AGY_PARENTS_MAX: usize = 256;
/// Maximum entries kept in the settled idle-zero subagent count cache (`Wired::count`).
const IDLE_COUNT_CACHE_MAX: usize = 256;

fn settled_stamp_from_meta(st: &std::fs::Metadata) -> Option<FileStamp> {
    let stamp = fleetd_infra::filecache::FileStamp::from_meta(st);
    stamp.settled().then_some(stamp)
}

fn settled_file_or_absent(path: &Path) -> Option<FileStamp> {
    match std::fs::symlink_metadata(path) {
        Ok(st) if st.file_type().is_file() => settled_stamp_from_meta(&st),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(ABSENT_STAMP),
        _ => None,
    }
}

fn settled_dir_or_absent(path: &Path) -> Option<FileStamp> {
    match std::fs::symlink_metadata(path) {
        Ok(st) if st.file_type().is_dir() => settled_stamp_from_meta(&st),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(ABSENT_STAMP),
        _ => None,
    }
}

fn devin_wal_path(store: &Path) -> PathBuf {
    let mut os = store.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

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

/// Seconds after an admitted spawn call or session end before recounting that session's delayed child birth.
const SPAWN_RECOUNT_S: f64 = 2.0;

pub trait Readers: Send + Sync {
    fn now(&self) -> f64;
    /// `stopguard.slots_memo_s`.
    fn number(&self, key: &str) -> f64;
    /// How many times a seat's width its working and parked helpers may reach together (`ceilings::parked_x`).
    fn parked_x(&self, _seat: &str) -> f64 {
        1.0
    }
    /// Where the memos are.
    fn state_dir(&self) -> PathBuf;
    fn sessions_dir(&self) -> PathBuf {
        self.state_dir()
    }
    /// The seat's cap as the spawn door admits it: a count, or for an uncapped word the declared width
    /// (`subagent_cap.declared_uncapped_width`); None only when no law names a width.
    fn limit(&self, seat: &str) -> Result<Option<i64>, Unread>;
    /// The seat's project and provider word, as its memo says them.
    fn project(&self, seat: &str) -> Value;
    fn provider(&self, seat: &str) -> Value;
    fn strength(&self, _seat: &str) -> Option<crate::board::Strength> {
        None
    }
    /// The session's live subagents (the spawn door's count), how many of them only wait for a machine and which have
    /// reported, or None when it did not read.
    fn count(&self, payload: &Map<String, Value>, now: f64) -> Option<LiveSplit>;
    /// The helpers fleet itself runs for the seat (`Resident::helpers`), or None when it did not read.
    fn helpers(&self, _seat: &str) -> Option<i64> {
        Some(0)
    }
    /// `seat`'s agent asked to start a helper and its answer has left: Door B's line of it is written (doorb.rs).
    fn agent_start(&self, _seat: &str, _n: &Note, _now: f64) {}
    /// The published count said another number than the living helpers: one line, once until they agree again.
    fn tell(&self, _seat: &str, _line: &str, _now: f64) {}
    /// Same as [`Self::tell`], carrying whether the writer actually replaced the stale memo so both sides now agree.
    fn tell_result(&self, seat: &str, line: &str, _rewritten: bool, now: f64) {
        self.tell(seat, line, now);
    }
    /// Saves what the counts have read of the transcripts for the next start, when a save is due.
    fn keep_followers(&self) {}
    /// Writes what the status line says of each pool's helpers (`pool-helpers.json` beside the memos).
    fn keep_pools(&self, _now: f64) {}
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
    /// The agy conversation process `pid` holds by its presence lock (census.rs `agy_session`), or None.
    fn agy_session(&self, _pid: i64) -> Option<Map<String, Value>> {
        None
    }
    /// The seat's register record, or None (a Devin seat is found by it).
    fn record(&self, _seat: &str) -> Option<Value> {
        None
    }
    /// The running helpers of a pi seat ([`crate::census::pi_count`]); None for a seat of another program.
    fn pi_helpers(&self, seat: &str) -> Option<Result<i64, String>> {
        crate::census::pi_count(self.record(seat).as_ref(), &self.proc_root())
    }
    /// Where the processes are read.
    fn proc_root(&self) -> PathBuf {
        PathBuf::from("/proc")
    }
    fn started_at(&self, _pid: i64) -> Option<f64> {
        None
    }
    /// The parent of `pid` (/proc/<pid>/stat field 4), or None when it is gone or does not read.
    fn parent_of(&self, _pid: i64) -> Option<i64> {
        None
    }
    /// The name a renamed seat's old name now is, by the rename lineage (fleetd-seats record `lineage_name`,
    /// `<global>/.state/actors.json`, the global dir being the memos' dir's parent), or None.
    fn renamed(&self, seat: &str) -> Option<String> {
        fleetd_seats::record::lineage_name(self.state_dir().parent()?, seat)
    }
}

/// Settled Devin store count cached per seat while both `sessions.db` and `sessions.db-wal` remain unchanged.
struct DevinCache {
    store: PathBuf,
    worktree: String,
    since_bits: u64,
    db_stamp: FileStamp,
    wal_stamp: FileStamp,
    running: i64,
    census_payload: Option<Value>,
}

/// Cached agy parent-transcript resolution keyed by normalized child/root transcript path.
struct CachedAgyParent {
    dev: u64,
    ino: u64,
    stamp: Option<FileStamp>,
    root: String,
    is_child: bool,
}

#[derive(Default)]
struct Seat {
    payload: Option<Map<String, Value>>,
    census_payload: Option<Value>,
    harness: Option<Harness>,
    running: Option<i64>,
    /// How many of `running` fleet itself started for the seat (`Resident::helpers`).
    helpers: i64,
    /// How many of `running` only wait for a machine; None where the count does not say.
    waiting: Option<i64>,
    /// Those that have reported and still count as open though nothing of their own runs.
    reported: Vec<Value>,
    /// The background tasks that have printed nothing for the quiet-task threshold (1800 s).
    quiet: Vec<Value>,
    /// The helpers that stand at a permission question.
    asked: Vec<Value>,
    doc: Option<Value>,
    written: f64,
    /// Its memo was told to differ from its living helpers, and has not agreed since.
    told: bool,
    diff_at: Option<f64>,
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
    /// Settled Devin count cache keyed by store/WAL stat stamps.
    devin_cache: Option<DevinCache>,
}

impl Seat {
    fn own(&self) -> Option<&Map<String, Value>> {
        self.own.as_ref().filter(|(h, _)| *h == self.harness).and_then(|(_, got)| got.as_ref())
    }
    fn own_unread(&self) -> bool {
        self.agy.is_some() && self.agy == self.harness && self.own().is_none()
    }
    /// Whether `doc` says the count last taken.
    fn same_count(&self, doc: &Value) -> bool {
        doc["running"] == json!(self.running) && doc["helpers"].as_i64().unwrap_or(0) == self.helpers && doc["waiting"] == json!(self.waiting) && doc["reported"] == json!(self.reported)
            && doc["quiet"].as_array().map(Vec::as_slice).unwrap_or_default() == self.quiet
            && doc["asked"].as_array().map(Vec::as_slice).unwrap_or_default() == self.asked
    }
    fn is_devin(&self) -> bool {
        matches!(self.devin, Some(Some(_)))
    }
}

fn devin_of(record: Option<&Value>) -> Option<(PathBuf, Option<String>)> {
    let record = record?.as_object()?;
    if record.get("harness").and_then(Value::as_str) != Some("vendor-cli")
        || !fleetd_seats::recipe::program_row(record).is_some_and(|f| f.name == "devin")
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

enum Found {
    Agy(Map<String, Value>),
    Devin((PathBuf, Option<String>)),
    Claude(Map<String, Value>),
}

/// The writer: each seat it knows, by name.
pub struct SeatLive<R: Readers> {
    pub readers: R,
    seats: Mutex<BTreeMap<String, Seat>>,
    /// Each event name no register record holds, with the seat the rename lineage says it is now and when that was read.
    renames: Mutex<BTreeMap<String, (f64, Option<String>)>>,
    /// Bounded agy transcript -> `(root, is_child)` cache validated by `(dev, ino)` and settled stamp.
    agy_parents: Mutex<BTreeMap<String, CachedAgyParent>>,
    /// Census rows read by the most recent `adopt()` call so `tick()` reuses them in the same pass.
    last_adopt_rows: Mutex<Option<BTreeMap<String, Vec<Value>>>>,
    /// How long a published-vs-living difference must persist across looks before it is told ([`DIFF_SETTLE_S`]).
    diff_settle_s: f64,
}

fn guard_of(err: &str) -> String {
    err.match_indices("[fleet ").find_map(|(i, m)| {
        let rest = &err[i + m.len()..];
        let n = rest.bytes().take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-').count();
        (n > 0 && rest.as_bytes().get(n) == Some(&b']')).then(|| rest[..n].to_owned())
    }).unwrap_or_else(|| "unnamed".into())
}

fn measure(refusals: &[(f64, String)], now: f64) -> Value {
    let mut by: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for (at, guard) in refusals {
        by.entry(guard.as_str()).or_default().push(*at);
    }
    let score = by.values().map(|v| fleetd_infra::MOOD_MEASURED_REFUSAL_PTS + fleetd_infra::MOOD_MEASURED_REPEAT_PTS * (v.len() as i64 - 1)).sum::<i64>().min(fleetd_infra::MOOD_MEASURED_POINTS_CAP);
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
        if guard == Some(g.as_str()) && last.is_some_and(|l| at - l <= fleetd_infra::MOOD_MEASURED_LOOP_GAP_S) {
            run += 1;
        } else {
            (run, guard) = (1, Some(g.as_str()));
        }
        last = Some(*at);
    }
    if run >= fleetd_infra::MOOD_MEASURED_LOOP_AT {
        return json!({"state": "stuck", "score": score, "reason": format!("{run} refusals in a row by {}", guard.unwrap_or_default()), "cause": "loop:refusal"});
    }
    let state = if score as f64 >= 60.0 { "stuck" } else if score as f64 >= 25.0 { "grinding" } else { "flowing" };
    json!({"state": state, "score": score, "cause": if why.is_some() { "refusals" } else { "none" },
           "reason": why.unwrap_or_else(|| "no refusal in the window".into())})
}

pub fn memo_path(dir: &Path, seat: &str) -> PathBuf {
    crate::reading::memo_path(dir, seat)
}

/// The session scope a Claude-shaped payload's census reads: `<session dir>.jsonl` named by the session dir.
fn census_identity(payload: &Map<String, Value>) -> Option<Value> {
    let dir = crate::census::session_dir(&Value::Object(payload.clone()))?;
    let name = dir.file_name()?.to_string_lossy().into_owned();
    Some(json!({"session_id": name, "transcript_path": format!("{}.jsonl", dir.to_string_lossy())}))
}

fn session_id_ok(session: &str) -> bool {
    fleetd_seats::sessions::is_valid_session_id(session)
}

impl<R: Readers> SeatLive<R> {
    pub fn new(readers: R) -> SeatLive<R> {
        SeatLive {
            readers,
            seats: Mutex::new(BTreeMap::new()),
            renames: Mutex::new(BTreeMap::new()),
            agy_parents: Mutex::new(BTreeMap::new()),
            last_adopt_rows: Mutex::new(None),
            diff_settle_s: DIFF_SETTLE_S,
        }
    }

    fn resolve_agy_parent(&self, tpath: &str, hint: Option<&str>) -> (String, bool) {
        let own = crate::census::agy_transcript_of(tpath).unwrap_or_else(|| tpath.to_owned());
        let norm_own = crate::census::normpath(&own);
        let meta = std::fs::symlink_metadata(&norm_own).ok().filter(|st| st.file_type().is_file());
        let settled = meta.as_ref().and_then(settled_stamp_from_meta);
        if let Some(ref st) = meta {
            let held = self.agy_parents.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = held.get(&norm_own) {
                if entry.dev == st.dev()
                    && entry.ino == st.ino()
                    && (entry.is_child || (settled.is_some() && entry.stamp == settled))
                {
                    return (entry.root.clone(), entry.is_child);
                }
            }
        }
        let root = crate::census::agy_parent_transcript(tpath, hint).unwrap_or_else(|| tpath.to_owned());
        let is_child = crate::census::normpath(&root) != norm_own;
        if let Some(st) = meta {
            if is_child || settled.is_some() {
                let mut held = self.agy_parents.lock().unwrap_or_else(|p| p.into_inner());
                if held.len() >= AGY_PARENTS_MAX && !held.contains_key(&norm_own) {
                    held.clear();
                }
                held.insert(
                    norm_own,
                    CachedAgyParent {
                        dev: st.dev(),
                        ino: st.ino(),
                        stamp: settled,
                        root: root.clone(),
                        is_child,
                    },
                );
            }
        }
        (root, is_child)
    }

    /// The seat an event's name counts: the name itself while a register record holds it; else, for a seat renamed while
    /// its process runs (whose hooks still name the old seat), the seat the rename lineage says it is now, when a record
    /// holds that one. A name no lineage resolves is read again no sooner than `stopguard.unread_recount_s` after.
    fn seat_now(&self, name: &str, now: f64) -> String {
        if self.readers.record(name).is_some() {
            return name.to_owned();
        }
        let mut renames = self.renames.lock().unwrap_or_else(|p| p.into_inner());
        let kept = renames.get(name).filter(|(at, to)| to.is_some() || now - at < 30.0);
        let to = match kept {
            Some((_, to)) => to.clone(),
            None => {
                let to = self.readers.renamed(name).filter(|to| self.readers.record(to).is_some());
                if renames.len() >= RENAMES_MAX {
                    renames.clear();
                }
                renames.insert(name.to_owned(), (now, to.clone()));
                to
            }
        };
        to.unwrap_or_else(|| name.to_owned())
    }

    fn half(&self) -> f64 {
        self.readers.number("stopguard.slots_memo_s") / 2.0
    }

    pub fn note(&self, n: &Note) {
        if n.seat.is_empty() {
            return;
        }
        let now = self.readers.now();
        let seat = self.seat_now(&n.seat, now);
        if n.payload.contains_key("_fleet_helper") {
            // A headless helper of the seat fired it: its session is not the seat's. Counted here it would stand in for the
            // seat's own lanes, and its end would drop the seat's memo. The process is still filed with its session, and
            // the helper itself is counted beside them (`recount`): at its start, and once its process has ended.
            if n.event == "SessionStart" {
                self.file_session(&seat, &mut Seat::default(), n.harness.as_ref(), n.payload.get("session_id").and_then(Value::as_str));
            }
            let mut seats = self.seats.lock().unwrap_or_else(|p| p.into_inner());
            match (n.event.as_str(), seats.get_mut(&seat)) {
                ("SessionStart", Some(rec)) => {
                    self.recount(&seat, rec, now);
                    self.write_slots(&seat, rec, now, true, false);
                }
                ("SessionEnd", Some(rec)) => rec.recounts.push_back(now + SPAWN_RECOUNT_S),
                _ => {}
            }
            return;
        }
        let mut seats = self.seats.lock().unwrap_or_else(|p| p.into_inner());
        let rec = seats.entry(seat.clone()).or_default();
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
                let hint = rec.payload.as_ref().and_then(|p| p.get("transcript_path")?.as_str().map(str::to_owned));
                let (root, is_child) = self.resolve_agy_parent(tpath, hint.as_deref());
                agy_child = is_child;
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
                rec.tried = 0.0;
                rec.running = None;
            }
        }
        let tool = n.payload.get("tool_name").and_then(Value::as_str).unwrap_or_default();
        let spawn = n.event == "PreToolUse" && SPAWN_TOOLS.contains(&tool);
        let settled = matches!(n.event.as_str(), "PostToolUse" | "PostToolUseFailure") && SETTLE_TOOLS.contains(&tool);
        let unread_due = rec.running.is_none() && now - rec.tried >= 30.0;
        let recount = unread_due || COUNT_EVENTS.contains(&n.event.as_str()) || spawn || settled;
        // The harness process's own agy record is read once per process, at a session start, and while unread.
        let read_own = recount && rec.harness.is_some()
            && (rec.own.as_ref().is_none_or(|(h, _)| *h != rec.harness) || n.event == "SessionStart" || rec.own_unread());
        self.readers.agent_start(&seat, n, now);
        if spawn && n.refused.is_none() {
            rec.recounts.push_back(now + SPAWN_RECOUNT_S);
        }
        if let Some(refused) = n.refused.as_deref().filter(|_| GATE_EVENTS.contains(&n.event.as_str())) {
            rec.refusals.push_back((now, guard_of(refused)));
        }
        if n.event == "SessionEnd" && !agy_child {
            seats.remove(&seat); // the session ended: its memo ages out, never a stale room
            return;
        }
        if rec.devin.is_none() {
            rec.devin = Some(devin_of(self.readers.record(&seat).as_ref()));
        }
        payload_changed = self.bind_own(rec, read_own) || payload_changed;
        let session = if rec.own().is_some() || agy_path { rec.payload.as_ref().and_then(|p| p.get("session_id")) } else { n.payload.get("session_id") };
        let session = session.and_then(Value::as_str).map(str::to_owned);
        self.file_session(&seat, rec, n.harness.as_ref(), session.as_deref());
        let prev_census = rec.census_payload.clone();
        if recount {
            self.recount(&seat, rec, now);
        }
        payload_changed = payload_changed || rec.census_payload != prev_census;
        self.write_slots(&seat, rec, now, recount, payload_changed);
        if n.event == "Stop" || n.refused.is_some() {
            self.write_mood(&seat, rec, now, n.event == "Stop");
        }
    }

    fn write_mood(&self, seat: &str, rec: &mut Seat, now: f64, force: bool) {
        const MEASURED_WINDOW_S: f64 = 3600.0;
        let window = MEASURED_WINDOW_S;
        while rec.refusals.front().is_some_and(|(at, _)| *at < now - window) {
            rec.refusals.pop_front();
        }
        let got = measure(rec.refusals.make_contiguous(), now);
        if !force && rec.mood.as_ref().is_some_and(|m| m["state"] == got["state"]) {
            return;
        }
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

    fn file_session(&self, seat: &str, rec: &mut Seat, harness: Option<&Harness>, session: Option<&str>) {
        let (Some(harness), Some(session)) = (harness, session) else { return };
        if rec.filed.as_ref().is_some_and(|(h, s)| h == harness && s == session) {
            return;
        }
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
        self.recount_with_rows(seat, rec, now, &mut None);
    }

    /// The seat's lanes in use: its own live subagents, and the helpers fleet runs for it. Either unread is UNKNOWN.
    fn recount_with_rows(
        &self,
        seat: &str,
        rec: &mut Seat,
        now: f64,
        tick_rows: &mut Option<BTreeMap<String, Vec<Value>>>,
    ) {
        self.recount_own(seat, rec, now, tick_rows);
        let helpers = rec.running.and_then(|_| self.readers.helpers(seat));
        rec.running = rec.running.zip(helpers).map(|(own, helpers)| own + helpers);
        rec.helpers = helpers.unwrap_or(0);
    }

    fn recount_own(
        &self,
        seat: &str,
        rec: &mut Seat,
        now: f64,
        tick_rows: &mut Option<BTreeMap<String, Vec<Value>>>,
    ) {
        // Only a count that was asked starts the retry clock: a seat whose first event named no transcript is not held off.
        if rec.payload.is_some() || rec.is_devin() || rec.own_unread() {
            rec.tried = now;
        }
        if let Some(Some((store, worktree))) = rec.devin.clone() {
            // A Devin seat's lanes are its store's, bound to its one live process's start and its own worktree; its count
            // says nothing of waits or reports, so a record that resolved to Devin after a transcript count must not keep
            // that count's parked helpers and reported rows on the memo.
            (rec.waiting, rec.reported, rec.quiet, rec.asked) = (None, Vec::new(), Vec::new(), Vec::new());
            let since = rec.harness.as_ref().and_then(|h| self.devin_since_with_rows(seat, h, tick_rows));
            let worktree = worktree.as_deref().filter(|w| w.starts_with('/'));
            let (Some(since), Some(worktree)) = (since, worktree) else {
                rec.devin_cache = None;
                (rec.running, rec.census_payload) = (None, None);
                return;
            };
            let since_bits = if since == 0.0 { 0.0_f64.to_bits() } else { since.to_bits() };
            let wal = devin_wal_path(&store);
            let before = settled_file_or_absent(&store).zip(settled_file_or_absent(&wal));
            let hit = before.and_then(|(db_s, wal_s)| {
                let cached = rec.devin_cache.as_ref()?;
                (cached.store == store
                    && cached.worktree == worktree
                    && cached.since_bits == since_bits
                    && cached.db_stamp == db_s
                    && cached.wal_stamp == wal_s)
                    .then(|| (cached.running, cached.census_payload.clone()))
            });
            if let Some((running, census_payload)) = hit {
                rec.running = Some(running);
                rec.census_payload = census_payload;
                return;
            }
            let state_dir = self.readers.state_dir();
            let (agents, session, _why) = crate::devin::running(&store, Some(worktree), Some(since), Some(&state_dir));
            let running = agents.map(|a| a.len() as i64);
            let census_payload = session.map(|s| json!({"session_id": format!("devin:{s}"), "store": store.to_string_lossy(), "since": since}));
            rec.running = running;
            rec.census_payload = census_payload.clone();
            if let (Some(count), Some((db_s, wal_s))) = (running, before) {
                let still_settled = settled_file_or_absent(&store) == Some(db_s)
                    && settled_file_or_absent(&wal) == Some(wal_s);
                if still_settled {
                    rec.devin_cache = Some(DevinCache {
                        store,
                        worktree: worktree.to_owned(),
                        since_bits,
                        db_stamp: db_s,
                        wal_stamp: wal_s,
                        running: count,
                        census_payload,
                    });
                    return;
                }
            }
            rec.devin_cache = None;
            return;
        }
        if let Some(count) = self.readers.pi_helpers(seat) {
            (rec.running, rec.waiting) = (count.ok(), None);
            (rec.reported, rec.quiet, rec.asked) = Default::default();
            return;
        }
        let got = if rec.own_unread() { None } else { rec.payload.as_ref().and_then(|p| self.readers.count(p, now)) };
        (rec.running, rec.waiting) = (got.as_ref().map(|n| n.live), got.as_ref().map(|n| n.waiting));
        (rec.reported, rec.quiet, rec.asked) = got.map(|n| (n.reported, n.quiet, n.asked)).unwrap_or_default();
    }

    /// Check both identities after reading the ancestry and epoch: either PID may have been reused since the hook or
    /// census. A stale main row contradicts the binding; it must not be filtered out into the no-census fallback.
    fn devin_since_with_rows(
        &self,
        seat: &str,
        harness: &Harness,
        tick_rows: &mut Option<BTreeMap<String, Vec<Value>>>,
    ) -> Option<f64> {
        let census = tick_rows.get_or_insert_with(|| self.readers.rows());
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

    fn write_slots(&self, seat: &str, rec: &mut Seat, now: f64, force: bool, payload_changed: bool) -> bool {
        let half = self.half();
        if !force && !payload_changed && rec.doc.as_ref().is_some_and(|d| rec.same_count(d)) && now - rec.written < half {
            return true; // nothing an event moved, and not yet due: a plain tool call costs no read at all
        }
        let cap = match self.readers.limit(seat) {
            Ok(cap) => cap,
            Err(Unread::FamilyUnknown) => {
                // No capacity offer from missing identity custody: remove a prior one rather than leave it valid until TTL.
                self.unlink(seat, rec);
                return false;
            }
            Err(Unread::Other(_)) => return false,
        };
        let Some(running) = rec.running else {
            if rec.is_devin() || (rec.own_unread() && rec.doc.is_some()) {
                self.unlink(seat, rec); // an unproved vendor count is withdrawn now, an inherited memo too
            }
            return false; // an unread count writes no memo: the reader then says UNKNOWN for this seat
        };
        let free = crate::ceilings::free_of(cap, Some(running), rec.waiting, self.readers.parked_x(seat));
        // A recount that moved neither the count nor the cap, on the same session and not yet due, writes nothing and
        // reads no roster.
        if !payload_changed
            && rec.doc.as_ref().is_some_and(|d| rec.same_count(d) && d["effective"] == json!(cap) && d["free"] == json!(free))
            && now - rec.written < half
        {
            return true;
        }
        let mut doc = json!({"seat": seat, "free": free, "running": running, "alive": running, "working": running - rec.waiting.unwrap_or(0), "waiting": rec.waiting, "reported": rec.reported, "effective": cap,
                             "subagents": rec.census_payload, "project": self.readers.project(seat),
                             "family": self.readers.provider(seat), "offers": [], "offers_why": OFFERS_WHY, "by": WRITER});
        if !rec.quiet.is_empty() {
            doc["quiet"] = json!(rec.quiet);
        }
        if !rec.asked.is_empty() {
            doc["asked"] = json!(rec.asked);
        }
        if rec.helpers > 0 {
            doc["helpers"] = json!(rec.helpers);
        }
        if let Some(strength) = self.readers.strength(seat) {
            doc["used_as"] = json!(strength.used_as.word());
            doc["used_as_why"] = json!(strength.why);
        }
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
        if Some(&doc) == rec.doc.as_ref() && now - rec.written < half {
            return true;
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
        written
    }

    /// `seat`'s memo as every reader reads it; None for a missing or old one, which reads UNKNOWN to everybody and so
    /// misleads nobody.
    fn published(&self, seat: &str, now: f64) -> Option<crate::reading::Memo> {
        let max = self.readers.number("planner.slots_memo_max_bytes").max(1.0) as u64;
        let memo = crate::reading::memo_at(&memo_path(&self.readers.state_dir(), seat), max).ok()??;
        (0.0..self.readers.number("stopguard.slots_memo_s")).contains(&(now - memo.at)).then_some(memo)
    }

    /// THE RED OF THE ONE COUNT: the memo `seat`'s readers see, against the helpers just counted, as the line `seat,
    /// published, living, which` when they say another number. A count that did not read is no difference.
    fn differs(&self, seat: &str, rec: &Seat, memo: &crate::reading::Memo, now: f64) -> Option<String> {
        let (alive, waiting) = (rec.running?, rec.waiting.unwrap_or(0));
        let (said, said_waiting) = (memo.running?, memo.waiting.unwrap_or(0));
        let which = match (said != alive, said_waiting != waiting) {
            (false, false) => return None,
            (true, false) => "alive",
            (false, true) => "waiting",
            (true, true) => "alive and waiting",
        };
        Some(format!("{seat}, published {said} alive ({said_waiting} waiting) {:.0} s ago, living {alive} alive ({waiting} waiting), which: {which}", now - memo.at))
    }

    pub fn tick(&self, due_only: bool) -> (u32, u32) {
        let now = self.readers.now();
        let mut tick_rows = if !due_only {
            let _ = self.adopt();
            self.last_adopt_rows.lock().unwrap_or_else(|p| p.into_inner()).take()
        } else {
            None
        };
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
            self.recount_with_rows(&seat, rec, now, &mut tick_rows);
            while rec.recounts.front().is_some_and(|t| *t <= now) {
                rec.recounts.pop_front();
            }
            // A memo that is not the one this writer last wrote is judged before the write that covers it, its own after.
            let own = |d: &Value, m: &crate::reading::Memo| (d["running"].as_i64(), d["waiting"].as_i64()) == (m.running, m.waiting);
            let foreign = self.published(&seat, now).filter(|m| rec.doc.as_ref().is_some_and(|d| !own(d, m)));
            let mut wrong = foreign.and_then(|m| self.differs(&seat, rec, &m, now));
            if wrong.is_some() {
                rec.doc = None; // what this writer thinks it wrote is not what stands there
            }
            let wrote = self.write_slots(&seat, rec, now, due_only, moved || rec.census_payload != prev_census);
            let after_memo = self.published(&seat, now);
            let after = after_memo.as_ref().and_then(|m| self.differs(&seat, rec, m, now));
            let both_agree = after_memo.as_ref().is_some_and(|m| m.running.is_some())
                && rec.running.is_some()
                && after.is_none();
            let rewritten = wrote && both_agree;
            wrong = wrong.or(after);
            if let Some(line) = wrong {
                let first = rec.diff_at.get_or_insert(now);
                if !rec.told && now - *first >= self.diff_settle_s {
                    rec.told = true;
                    self.readers.tell_result(&seat, &line, rewritten, now);
                }
            } else if both_agree {
                // Clear only after a look where both published and living read and agree, never on an unread look.
                rec.told = false;
                rec.diff_at = None;
            }
            stamped += 1;
        }
        drop(seats);
        if !due_only {
            self.readers.keep_followers();
            self.readers.keep_pools(now);
        }
        (stamped, dropped)
    }

    /// The next instant the clock is due: the periodic tick at `next_tick`, or a seat's spawn follow-up before it.
    pub fn due(&self, next_tick: f64) -> f64 {
        let seats = self.seats.lock().unwrap_or_else(|p| p.into_inner());
        seats.values().filter_map(|r| r.recounts.front().copied()).fold(next_tick, f64::min)
    }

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
        *self.last_adopt_rows.lock().unwrap_or_else(|p| p.into_inner()) = Some(census);
        out
    }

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
        // A packed one names no path its process writes: nothing to follow until it writes the plain file again.
        let path = fleetd_infra::transcript::newest_transcript(home, session).filter(|p| !fleetd_infra::transcript::is_packed(p))?.to_string_lossy().into_owned();
        let mut payload = Map::new();
        payload.insert("session_id".into(), json!(session));
        payload.insert("transcript_path".into(), json!(path));
        Some(((*pid, start.clone()), Found::Claude(payload)))
    }
}

/// Duty 2's process census as the clock's adoption reads it: each seat's live main rows (`fleetd_seats::SeatsDuty::live_rows`).
pub type RowsReader = Arc<dyn Fn() -> BTreeMap<String, Vec<Value>> + Send + Sync>;

pub struct Wired {
    pub resident: Arc<crate::resident::Resident>,
    pub root: PathBuf,
    pub rows: Option<RowsReader>,
    pub chat_dir: Option<PathBuf>,
    /// The process census's state dir, where it reads each harness's filed session; None: the memos' own dir.
    pub sessions_dir: Option<PathBuf>,
    /// Whom a published count that differs is told to, once the front has bound its doors (`Planner::bodies`).
    pub red: Red,
    /// The board's readers of the open rows and of the landing record, for each agent's line of its own work.
    pub tasks: Option<crate::board::TaskReader>,
    pub lands: Option<crate::board::LandsReader>,
}

/// The escalation seat, and the keyed row that tells it.
pub type Red = Arc<OnceLock<(crate::agentcost::Lead, crate::agentcost::Tell)>>;

impl Wired {
    fn settings(&self) -> crate::settings::Settings {
        self.resident.held().inputs.settings.clone().unwrap_or_else(|_| crate::settings::Settings::empty())
    }

    /// Each agent's own work: the open rows the board counts as its own, and what of its changes entered main and was
    /// taken out again since midnight Pacific, over every project. A source that did not read leaves its numbers null.
    fn work<'a>(&self, seats: impl Iterator<Item = &'a String>, now: f64) -> Map<String, Value> {
        let open = self.tasks.as_ref().and_then(|read| read(&|pick| pick(&crate::board::open_status)).ok());
        let finished = fleetd_tasks::finished::Finished::of(&self.root, open.iter().flatten().filter_map(Value::as_object), now,
            std::time::Duration::from_secs(10), None);
        let lands = self.lands.as_ref().and_then(|read| read().ok());
        let midnight_ms = fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").ok().map(|zone| {
            let t = now as i64;
            let local = t + zone.offset_at(t);
            let start = local - local.rem_euclid(86_400);
            (start - zone.offset_at(start - zone.offset_at(t))).max(0) as u64 * 1000
        });
        seats.map(|seat| {
            let rows = open.as_ref().map(|rows| {
                rows.iter().filter(|r| r["owner"].as_str() == Some(seat) && !r.as_object().is_some_and(|m| finished.row(m))).count()
            });
            let day = lands.as_ref().zip(midnight_ms).map(|(lands, from)| {
                let mine = lands.iter().filter(|l| l.author == *seat);
                let landed = mine.clone().filter(|l| l.out_at_ms.is_some() && l.at_ms >= from).count();
                (landed, mine.filter(|l| l.out_at_ms.is_some_and(|at| at > 0 && at >= from)).count())
            });
            (seat.clone(), json!({"open": rows, "landed": day.map(|d| d.0), "out": day.map(|d| d.1)}))
        }).collect()
    }
}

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
fn project_of(record: Option<&Value>, roster: Option<&Value>) -> Value {
    if let Some(own) = record.and_then(|r| r.get("project")).and_then(Value::as_str).filter(|p| !p.is_empty()) {
        return json!(own);
    }
    roster.and_then(|r| r.get("project")).cloned().unwrap_or(Value::Null)
}

/// Whether `seat` of `family` is in an advisory mode under `ADVISORY_MODES` (`codex=SIP`): its family (or pool family
/// word) is named by a `<family>=<MODE>[+<MODE>]` rule AND the seat's actual measured pool mode matches one of those
/// modes. A family merely mentioned while running in another mode (e.g. `codex=SIP` while in `NORMAL` or
/// `BURN`) is NOT advisory.
const ADVISORY_MODES: [&str; 1] = ["codex=SIP"];

fn advisory_mode_for(
    advisory_words: &[&str],
    family: &str,
    pool_family: &str,
    seat_mode: Option<&str>,
) -> bool {
    let Some(mode) = seat_mode.map(str::trim).filter(|m| !m.is_empty()) else {
        return false;
    };
    advisory_words.iter().filter_map(|w| w.split_once('=')).any(|(f, modes)| {
        let f = f.trim();
        (f.eq_ignore_ascii_case(family) || f.eq_ignore_ascii_case(pool_family))
            && modes.split('+').map(str::trim).any(|m| !m.is_empty() && m.eq_ignore_ascii_case(mode))
    })
}

/// Whether `seat` (or its `family`) has a configured prepaid API-credit account that is NOT currently draining.
/// Resolves the same key `Credit::gate` uses (seat first, else family), so a family-keyed draining account (such as
/// `openai-api-astra` for `fleet-astra-demovb`) is never mistaken for non-draining prepaid credit.
fn prepaid_non_draining(credit: &crate::apicredit::Credit, seat: &str, family: Option<&str>) -> bool {
    let key = [Some(seat), family]
        .into_iter()
        .flatten()
        .find(|k| credit.accounts.contains_key(*k) || credit.broken.contains_key(*k));
    // A key that is the reserve of a family that has NOT walled (`fallback_of=<family>`, `apicredit::Fallback`) is held
    // at 0 lanes: it is not prepaid room for a first-rank read. Once that family walls, the key opens.
    let open_reserve = |k: &str| credit.fallbacks.get(k).is_none_or(|f| f.state() == "open");
    key.filter(|k| open_reserve(k))
        .and_then(|k| credit.accounts.get(k))
        .is_some_and(|a| a.as_ref().is_ok_and(|a| !a.is_draining()))
}

fn strength_for(held: &crate::resident::Held, root: &Path, seat: &str, now: f64) -> crate::board::Strength {
    let s = held.inputs.settings.clone().unwrap_or_else(|_| crate::settings::Settings::empty());
    let family = held.inputs.family_of(seat).ok();
    let rested = match fleetd_seats::wake::read::rest_record(root, seat) {
        fleetd_seats::wake::Reader::Read(rec) if !fleetd_seats::wake::rest::over(&rec, now) => Some(rec),
        _ => None,
    };
    let rest = |f: &dyn Fn(&fleetd_seats::wake::rest::RestRecord) -> bool| rested.as_ref().filter(|r| f(r)).is_some();
    let advisory_words = &ADVISORY_MODES;
    let advisory_mode = family.as_deref().is_some_and(|fam| {
        let pool_fam = crate::modes::family_word(fam, &s);
        let has_rule = advisory_words.iter().filter_map(|w| w.split_once('=')).any(|(f, _)| {
            let f = f.trim();
            f.eq_ignore_ascii_case(fam) || f.eq_ignore_ascii_case(&pool_fam)
        });
        if !has_rule {
            return false;
        }
        let project = held
            .inputs
            .register
            .as_ref()
            .ok()
            .and_then(|r| r.get(seat))
            .and_then(|r| r.project.as_deref());
        let mode = crate::reading::modes_sample_from_held(&held.inputs, &held.room, held.publication_fresh_until, now)
            .ok()
            .and_then(|(modes, _)| crate::modes::seat_mode(&modes, fam, project, seat, &s))
            .map(|(m, _)| m);
        advisory_mode_for(advisory_words, fam, &pool_fam, mode.as_deref())
    });
    let facts = crate::board::StrengthFacts {
        credit_shut: held.inputs.credit_gate(seat).is_some(),
        prepaid: prepaid_non_draining(&held.inputs.credit, seat, family.as_deref()),
        answers_only: rest(&|r| fleetd_seats::wake::rest::answers_only(r)),
        advisory_mode,
        rested: rest(&|r| !fleetd_seats::wake::rest::answers_only(r)),
        tier_briefs: s.words("tasks.tier_briefs"),
    };
    crate::board::used_as_of(family.as_deref(), &facts)
}

impl Readers for Wired {
    fn now(&self) -> f64 {
        fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64())
    }
    fn number(&self, key: &str) -> f64 {
        self.settings().number(key).unwrap_or_default()
    }
    fn parked_x(&self, seat: &str) -> f64 {
        let held = self.resident.held();
        let s = held.inputs.settings.clone().unwrap_or_else(|_| crate::settings::Settings::empty());
        let family = held.inputs.family_of(seat).ok();
        crate::ceilings::parked_x(&s, Some(seat), family.as_deref())
    }
    fn state_dir(&self) -> PathBuf {
        self.settings().path(&self.root, "planner.slots_dir")
    }
    fn sessions_dir(&self) -> PathBuf {
        self.sessions_dir.clone().unwrap_or_else(|| self.state_dir())
    }
    fn limit(&self, seat: &str) -> Result<Option<i64>, Unread> {
        use crate::capacity::Limit;
        let held = self.resident.held();
        let s = held.inputs.settings.as_ref().map_err(|why| Unread::Other(format!("the settings did not read ({why})")))?;
        // The door's own question, so the free places the note offers are places a spawn gets.
        match held.inputs.spawn_limit(seat) {
            Ok(cap) => match cap.limit {
                Limit::Lanes(n) => Ok(Some(n as i64)),
                // An uncapped word is judged at the width the door admits at (capacity.rs Inputs::word_width): the
                // same law every other surface reads, never a None that reads as an unread cap.
                Limit::Uncapped => held
                    .inputs
                    .word_width(s, -1)
                    .map(|w| Some(w as i64))
                    .ok_or_else(|| Unread::Other(format!("{}: subagent_cap.declared_uncapped_width is no count", cap.source))),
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
    fn helpers(&self, seat: &str) -> Option<i64> {
        self.resident.helpers(seat).ok()
    }
    fn strength(&self, seat: &str) -> Option<crate::board::Strength> {
        let held = self.resident.held();
        let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
        Some(strength_for(&held, &self.root, seat, now))
    }
    fn agent_start(&self, seat: &str, n: &Note, now: f64) {
        let tool = n.payload.get("tool_name").and_then(Value::as_str).unwrap_or_default();
        let starts = SPAWN_TOOLS.contains(&tool) || (tool == fleetd_seats::seathooks::DEVIN_SPAWN && !n.payload.contains_key(WAKES));
        // Another rule's refusal is no answer of the door: that call asked for no place.
        let the_doors = n.refused.as_deref().is_none_or(|why| why.contains("subagent cap ("));
        if n.event != "PreToolUse" || !starts || !the_doors {
            return;
        }
        let held = self.resident.held();
        if held.inputs.door_mode(seat) == crate::doorb::Mode::Off {
            return;
        }
        let taken = self.resident.taken_before(&held, seat, &Value::Object(n.payload.clone()), now);
        crate::doorb::StartSample {
            root: self.root.clone(), seat: seat.to_owned(), now, held, row: None, taken: Some(taken),
            started: n.refused.clone().map_or(Ok(()), Err), admitted: n.refused.is_none(),
        }
        .record();
    }
    fn tell(&self, seat: &str, line: &str, now: f64) {
        self.tell_result(seat, line, true, now);
    }
    fn tell_result(&self, seat: &str, line: &str, rewritten: bool, now: f64) {
        let Some((lead, tell)) = self.red.get() else { return };
        let to = fleetd_seats::realms::keeper_of(&self.root, None, &[fleetd_seats::here!()]).or_else(|| lead());
        let Some(to) = to else { return };
        let outcome = if rewritten { "it is written anew now" } else { "it could not be written anew" };
        let text = format!("[FYI] @{to} one count of helpers: {line}. The board, lane-fill and the pages read the published one; {outcome}. Told once until both agree.");
        let _ = tell(&to, &text, &format!("one-count/{seat}/{}", now as i64));
    }
    fn count(&self, payload: &Map<String, Value>, _now: f64) -> Option<LiveSplit> {
        wired_count_cached(idle_count_cache(), &self.root, payload, || {
            self.resident.live_split(&Value::Object(payload.clone()))
        })
    }
    fn keep_followers(&self) {
        self.resident.keep_followers();
    }
    /// The helpers working on each pool's seats, by their fresh memos, and the lanes in force for that pool
    /// (`modes::family_width`: a family word, else its mode's lanes). Read by `fleetc statusline`.
    fn keep_pools(&self, now: f64) {
        let held = self.resident.held();
        let Ok(s) = held.inputs.settings.as_ref() else { return };
        let Ok(memos) = held.room.fresh(s, now) else { return };
        let modes = crate::reading::modes_sample_from_held(&held.inputs, &held.room, held.publication_fresh_until, now)
            .map(|(modes, _)| modes).unwrap_or_default();
        let (mut seats, mut pools) = (Map::new(), BTreeMap::<String, (i64, Option<i64>, i64)>::new());
        // Every agent of a pool has a say in what it may reach, resting ones too.
        let mut members = BTreeMap::<String, Vec<&str>>::new();
        for (name, seat) in held.inputs.register.iter().flatten().filter(|(_, seat)| seat.gone.is_none()) {
            if let Ok(family) = seat.family.as_deref() {
                members.entry(crate::doorb::pool_of(family, seat.project.as_deref(), s)).or_default().push(name);
            }
        }
        for m in &memos {
            let (Some(family), Some(running)) = (m.family.as_deref(), m.running) else { continue };
            let pool = crate::doorb::pool_of(family, m.project.as_deref(), s);
            let in_budget = |b: &crate::words::Budget| held.inputs.members(b).iter().any(|(n, _)| *n == m.name);
            let (lanes, _, _) = crate::modes::family_width(family, m.project.as_deref(), Some(&m.name), in_budget, &held.inputs.budgets, &modes, s);
            let (working, of, awake) = pools.entry(pool.clone()).or_default();
            *working += running - m.waiting.unwrap_or(0);
            *of = of.or(lanes);
            *awake += m.cap.as_i64().unwrap_or(0).max(0);
            seats.insert(m.name.clone(), json!(pool));
        }
        let pools: Map<String, Value> = pools.into_iter().map(|(pool, (working, lanes, awake))| {
            let of = held.inputs.pool_limit(members.get(&pool).map_or(&[][..], Vec::as_slice), pool.contains('@'), lanes, awake);
            (pool, json!({"working": working, "of": of}))
        }).collect();
        let work = self.work(seats.keys(), now);
        let text = json!({"at": now, "seats": seats, "pools": pools, "work": work}).to_string();
        let _ = fleetd_infra::fs::replace_unsynced(&self.state_dir().join("pool-helpers.json"), text.as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o644 });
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
    fn renamed(&self, seat: &str) -> Option<String> {
        fleetd_seats::record::lineage_name(&self.root, seat)
    }
    fn started_at(&self, pid: i64) -> Option<f64> {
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

pub fn harness_of(hook_pid: i32) -> Option<Harness> {
    use fleetd_seats::census::ProcFs;
    let proc = fleetd_seats::census::RealProc::default();
    let parent = proc.stat(hook_pid).ok().flatten()?.ppid;
    let start = proc.stat(parent).ok().flatten()?.starttime;
    Some((i64::from(parent), start.to_string()))
}

/// Settled stat stamps for all files/dirs observed for one idle-zero count.
#[derive(PartialEq, Eq)]
struct IdleStamps(Vec<(PathBuf, FileStamp)>);

/// Bounded cache of settled idle-zero subagent counts keyed by `(state_root, transcript_path)`.
/// Only `Some(0)` is cached: when zero children and zero live background shells exist and every watched
/// transcript, subagent directory, and settings file stays at the same settled stat stamp, no child can appear.
type IdleCountCache = Mutex<BTreeMap<(PathBuf, PathBuf), IdleStamps>>;

fn idle_count_cache() -> &'static IdleCountCache {
    static CACHE: OnceLock<IdleCountCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn idle_count_stamps(root: &Path, payload: &Map<String, Value>) -> Option<(PathBuf, IdleStamps)> {
    let tpath = payload.get("transcript_path").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let settings_path = root.join("settings.json");
    let settings_stamp = settled_file_or_absent(&settings_path)?;
    let transcript = PathBuf::from(tpath);
    let transcript_stamp = settled_file_or_absent(&transcript).filter(|s| *s != ABSENT_STAMP)?;
    let mut stamps = vec![(settings_path, settings_stamp), (transcript.clone(), transcript_stamp)];
    if crate::census::is_agy_transcript(tpath) {
        let sub_dir = transcript.parent()?.parent()?.join("subagents");
        let sub_stamp = settled_dir_or_absent(&sub_dir)?;
        stamps.push((sub_dir, sub_stamp));
    } else {
        let sess = crate::census::session_dir(&Value::Object(payload.clone()))?;
        let sub_dir = sess.join("subagents");
        let wf_dir = sub_dir.join("workflows");
        let sub_stamp = settled_dir_or_absent(&sub_dir)?;
        let wf_stamp = settled_dir_or_absent(&wf_dir)?;
        stamps.push((sub_dir, sub_stamp));
        stamps.push((wf_dir, wf_stamp));
    }
    Some((transcript, IdleStamps(stamps)))
}

fn wired_count_cached<T: Default + PartialEq>(
    cache: &IdleCountCache,
    root: &Path,
    payload: &Map<String, Value>,
    fetch: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let before = idle_count_stamps(root, payload);
    if let Some((ref transcript, ref stamps)) = before {
        let key = (root.to_path_buf(), transcript.clone());
        let hit = cache.lock().unwrap_or_else(|p| p.into_inner()).get(&key) == Some(stamps);
        if hit {
            return Some(T::default());
        }
    }
    let got = fetch();
    if let Some((transcript, stamps)) = before {
        let key = (root.to_path_buf(), transcript);
        if got == Some(T::default()) && idle_count_stamps(root, payload).as_ref().is_some_and(|(_, after)| after == &stamps) {
            let mut held = cache.lock().unwrap_or_else(|p| p.into_inner());
            if held.len() >= IDLE_COUNT_CACHE_MAX && !held.contains_key(&key) {
                held.clear();
            }
            held.insert(key, stamps);
        } else {
            cache.lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
        }
    } else if let Some(tpath) = payload.get("transcript_path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        cache.lock().unwrap_or_else(|p| p.into_inner()).remove(&(root.to_path_buf(), PathBuf::from(tpath)));
    }
    got
}

struct ProvedEntry {
    comm: String,
    vendored: BTreeSet<String>,
    ok: bool,
}

type ProvedCache = Mutex<BTreeMap<(i32, String), ProvedEntry>>;

fn proved_cache() -> &'static ProvedCache {
    static CACHE: OnceLock<ProvedCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn proved_with_cache<P: fleetd_seats::census::ProcFs>(
    proc: &P,
    cache: &ProvedCache,
    harness: Option<&Harness>,
    vendored: &BTreeSet<String>,
) -> Option<Harness> {
    use fleetd_seats::census::{classify, Kind};
    let (pid, start) = harness?;
    let pid32 = i32::try_from(*pid).ok().filter(|p| *p > 1)?;
    let key = (pid32, start.clone());
    let Some(st) = proc.stat(pid32).ok().flatten() else {
        cache.lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
        return None;
    };
    if st.starttime.to_string() != *start {
        cache.lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
        return None;
    }
    {
        let held = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = held.get(&key) {
            if entry.comm == st.comm && entry.vendored == *vendored {
                return entry.ok.then(|| (*pid, start.clone()));
            }
        }
    }
    let exe = proc.link(pid32, "exe").ok();
    let argv0 = proc.file(pid32, "cmdline").ok().and_then(|raw| {
        raw.split(|b| *b == 0).next().filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned())
    });
    let ok = matches!(
        classify(&st.comm, exe.as_deref(), argv0.as_deref(), vendored),
        Kind::Anthropic | Kind::Codex | Kind::Vendor
    );
    {
        let mut held = cache.lock().unwrap_or_else(|p| p.into_inner());
        if held.len() >= PROVED_CACHE_MAX && !held.contains_key(&key) {
            held.clear();
        }
        held.insert(key, ProvedEntry { comm: st.comm, vendored: vendored.clone(), ok });
    }
    ok.then(|| (*pid, start.clone()))
}

pub fn proved(harness: Option<&Harness>, vendored: &BTreeSet<String>) -> Option<Harness> {
    proved_with_cache(&fleetd_seats::census::RealProc::default(), proved_cache(), harness, vendored)
}

/// Bounded hand-over queue for `Clock::note`: full queues drop notes rather than growing unboundedly (healed on next tick).
const CLOCK_QUEUE_BOUND: usize = 256;

enum Msg {
    Note(Note),
    Stop,
}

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
        const LANECAP_SAMPLE_S: f64 = 60.0;
        let sample = LANECAP_SAMPLE_S;
        let half = live.readers.number("stopguard.slots_memo_s") / 2.0;
        let p = if sample >= 1.0 { half.min(sample) } else { half };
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
            fleetd_infra::dutyio::fold("planner-seatlive", || live.tick(!periodic));
            continue;
        }
        match rx.recv_timeout(wait_duration(due - now)) {
            Ok(Msg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Ok(Msg::Note(mut n)) => {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                fleetd_infra::dutyio::fold("planner-seatlive", || {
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
                });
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
                fleetd_infra::dutyio::fold("planner-seatlive", || live.tick(!periodic));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct CountSync {
        entered: usize,
        exited: usize,
    }

    struct FakeState {
        now: Mutex<f64>,
        dir: PathBuf,
        log: Mutex<Vec<&'static str>>,
        gate: Mutex<()>,
        count_sync: (Mutex<CountSync>, std::sync::Condvar),
    }

    impl FakeState {
        fn new(now: f64, dir: PathBuf) -> Arc<Self> {
            Arc::new(Self {
                now: Mutex::new(now),
                dir,
                log: Mutex::new(Vec::new()),
                gate: Mutex::new(()),
                count_sync: (Mutex::new(CountSync::default()), std::sync::Condvar::new()),
            })
        }

        /// Wait for the worker thread to enter `FakeReaders::count()` and reach `state.gate`
        /// (caller holds `state.gate`, so `entered > exited` holds iff the worker is paused inside `count()`).
        fn wait_paused_in_count(&self, min_entered: usize) {
            let deadline = std::time::Instant::now() + crate::testwait::HANG;
            let (lock, cv) = &self.count_sync;
            let mut sync = lock.lock().unwrap();
            while !(sync.entered >= min_entered && sync.entered > sync.exited) {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    panic!(
                        "hung: worker did not enter count() (entered={}, exited={}, min_entered={min_entered})",
                        sync.entered, sync.exited
                    );
                };
                let (next, _) = cv.wait_timeout(sync, rem).unwrap();
                sync = next;
            }
        }
    }

    struct FakeReaders(Arc<FakeState>);

    impl Readers for FakeReaders {
        fn now(&self) -> f64 {
            *self.0.now.lock().unwrap()
        }
        fn number(&self, key: &str) -> f64 {
            match key {
                "stopguard.slots_memo_s" => 4.0,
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
        fn count(&self, _payload: &Map<String, Value>, _now: f64) -> Option<LiveSplit> {
            {
                let (lock, cv) = &self.0.count_sync;
                let mut sync = lock.lock().unwrap();
                sync.entered += 1;
                cv.notify_all();
            }
            let _g = self.0.gate.lock().unwrap();
            self.0.log.lock().unwrap().push("count");
            {
                let (lock, cv) = &self.0.count_sync;
                let mut sync = lock.lock().unwrap();
                sync.exited += 1;
                cv.notify_all();
            }
            Some(LiveSplit { live: 1, ..LiveSplit::default() })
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

    #[test]
    fn the_memo_project_is_the_records_and_a_differing_cwd_never_wins() {
        let record = json!({"project": "fleet-main", "role": "lead", "cwd": "/work/somewhere-else"});
        let roster = json!({"project": "dev", "cwd": "/work/somewhere-else"});
        assert_eq!(project_of(Some(&record), Some(&roster)), json!("fleet-main"),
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
        let state = FakeState::new(
            1000.0,
            std::env::temp_dir().join(format!("g5-clock-drop-{}", std::process::id())),
        );
        let clock = Clock::start_with(SeatLive::new(FakeReaders(Arc::clone(&state))), 4, |h, _| h.cloned());
        assert_eq!(Arc::strong_count(&state), 2, "worker thread holds its own Arc<FakeState>");
        drop(clock);
        assert_eq!(Arc::strong_count(&state), 1, "Drop joined the worker thread and released FakeState");
    }

    #[test]
    fn due_tick_runs_before_draining_queued_notes_and_stop_succeeds_when_full() {
        let dir = std::env::temp_dir().join(format!("g5-clock-starve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = FakeState::new(1000.0, dir.clone());
        let clock = Clock::start_with(SeatLive::new(FakeReaders(Arc::clone(&state))), 4, |h, _| h.cloned());
        // Hold the gate so the worker blocks inside `count()` on the first note while we fill the channel and advance `now`.
        let hold = state.gate.lock().unwrap();
        clock.note(fake_note("seat-a", "SessionStart"));
        // Wait until the worker has initialized `next_tick` at now=1000.0 and entered `count()` before advancing `now`.
        state.wait_paused_in_count(1);
        for _ in 0..16 {
            clock.note(fake_note("seat-a", "SubagentStart"));
        }
        *state.now.lock().unwrap() = 1010.0;
        drop(hold);
        // After the first note finishes (`log[0] == "count"`), `now >= due` must run `tick` (`log[1] == "tick"`)
        // BEFORE draining any of the queued `SubagentStart` notes.
        crate::testwait::until("the first note and the due tick", || state.log.lock().unwrap().len() >= 2);
        {
            let log = state.log.lock().unwrap();
            assert_eq!(log[0], "count", "first note ran: {log:?}");
            assert_eq!(log[1], "tick", "due tick ran before queued notes: {log:?}");
        }
        // Now pause inside `count()`, fill the bounded channel to capacity, and verify `stop()` exits promptly.
        let hold2 = state.gate.lock().unwrap();
        clock.note(fake_note("seat-a", "SubagentStart"));
        state.wait_paused_in_count(2);
        for _ in 0..16 {
            clock.note(fake_note("seat-a", "SubagentStart"));
        }
        drop(hold2);
        clock.stop();
        assert_eq!(Arc::strong_count(&state), 1, "stop() joined the worker even with a full channel");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dc75601a838c_the_clock_arms_and_a_note_lands_its_memo() {
        let dir = std::env::temp_dir().join(format!("fleet-dc75601a838c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let memo = memo_path(&dir, "seat-a");
        let (done_tx, done_rx) = mpsc::channel();
        struct NotifyOnMemo {
            inner: FakeReaders,
            memo: PathBuf,
            done: Mutex<Option<mpsc::Sender<()>>>,
        }
        impl Readers for NotifyOnMemo {
            fn now(&self) -> f64 {
                if self.memo.exists() {
                    if let Some(tx) = self.done.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }
                self.inner.now()
            }
            fn number(&self, key: &str) -> f64 { self.inner.number(key) }
            fn state_dir(&self) -> PathBuf { self.inner.state_dir() }
            fn limit(&self, seat: &str) -> Result<Option<i64>, Unread> { self.inner.limit(seat) }
            fn project(&self, seat: &str) -> Value { self.inner.project(seat) }
            fn provider(&self, seat: &str) -> Value { self.inner.provider(seat) }
            fn count(&self, payload: &Map<String, Value>, now: f64) -> Option<LiveSplit> { self.inner.count(payload, now) }
            fn start_of(&self, pid: i64) -> Option<String> { self.inner.start_of(pid) }
            fn members(&self) -> Result<BTreeMap<String, Value>, String> { self.inner.members() }
            fn rows(&self) -> BTreeMap<String, Vec<Value>> { self.inner.rows() }
        }
        let state = FakeState::new(1000.0, dir.clone());
        let readers = NotifyOnMemo {
            inner: FakeReaders(Arc::clone(&state)),
            memo: memo.clone(),
            done: Mutex::new(Some(done_tx)),
        };
        let clock = Clock::start_with(SeatLive::new(readers), 4, |h, _| h.cloned());
        clock.note(fake_note("seat-a", "SessionStart"));
        done_rx.recv_timeout(Duration::from_secs(5)).expect("the armed clock's note must land its memo");
        clock.stop();
        let doc: Value = std::fs::read_to_string(&memo)
            .ok()
            .and_then(|t| fleetd_infra::json::decode::<Value>(t.as_bytes()).ok())
            .expect("the armed clock's note must land its memo");
        assert_eq!(doc["seat"], json!("seat-a"), "{doc}");
        assert_eq!(doc["running"], json!(1), "{doc}");
        assert_eq!(doc["effective"], json!(4), "{doc}");
        assert_eq!(doc["free"], json!(3), "{doc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reader that counts what the writer asks of it.
    struct Counting {
        now: Mutex<f64>,
        dir: PathBuf,
        unread: bool,
        counts: std::sync::atomic::AtomicUsize,
        members: std::sync::atomic::AtomicUsize,
        waiting: std::sync::atomic::AtomicI64,
        told: Mutex<Vec<String>>,
    }

    impl Counting {
        fn new(tag: &str, unread: bool) -> Arc<Counting> {
            let dir = std::env::temp_dir().join(format!("g5-seatlive-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Arc::new(Counting { now: Mutex::new(1000.0), dir, unread, counts: Default::default(), members: Default::default(), waiting: Default::default(), told: Default::default() })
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
        fn count(&self, payload: &Map<String, Value>, _now: f64) -> Option<LiveSplit> {
            self.counts.fetch_add(1, Ordering::SeqCst);
            let s2 = payload.get("session_id") == Some(&json!("s2"));
            (!self.unread).then_some(LiveSplit { live: if s2 { 0 } else { 1 }, waiting: self.waiting.load(Ordering::SeqCst), ..LiveSplit::default() })
        }
        fn tell(&self, _seat: &str, line: &str, _now: f64) {
            self.told.lock().unwrap().push(line.to_owned());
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
    /// not on each of its N tool calls.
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

    // danger: stuck: every reader takes the published count, so a wrong one stops or doubles every agent at once.
    #[test]
    fn a_published_count_that_differs_from_the_living_is_told_once_and_written_anew() {
        let r = Counting::new("red", false);
        let mut live = SeatLive::new(Arc::clone(&r));
        live.diff_settle_s = 2.0;
        live.note(&fake_note("seat-a", "SessionStart"));
        let path = memo_path(&r.dir, "seat-a");
        let read = || -> Value { fleetd_infra::json::decode(&std::fs::read(&path).unwrap()).unwrap() };
        r.waiting.store(1, Ordering::SeqCst);
        r.at(1000.5);
        live.tick(false);
        let memo = read();
        assert_eq!((&memo["alive"], &memo["working"], &memo["waiting"]), (&json!(1), &json!(0), &json!(1)), "{memo}");
        assert!(r.told.lock().unwrap().is_empty(), "a count that moved is no difference: {:?}", r.told.lock().unwrap());
        let plant = || {
            let mut planted = read();
            planted["running"] = json!(3);
            planted["waiting"] = json!(1); // published waits where the living count does not: "alive and waiting"
            std::fs::write(&path, planted.to_string()).unwrap();
        };
        plant();
        live.tick(false);
        assert!(r.told.lock().unwrap().is_empty(), "a first sighting is publish lag, not yet a divergence: {:?}", r.told.lock().unwrap());
        assert_eq!(read()["running"], json!(1), "the count is written anew");
        plant();
        r.at(1001.5);
        live.tick(false);
        assert!(r.told.lock().unwrap().is_empty(), "a difference inside the settle interval still tells nobody: {:?}", r.told.lock().unwrap());
        plant();
        r.at(1003.5);
        live.tick(false);
        assert_eq!(*r.told.lock().unwrap(), ["seat-a, published 3 alive (1 waiting) 2 s ago, living 1 alive (1 waiting), which: alive"]);
        assert_eq!(read()["running"], json!(1), "the count is written anew");
        plant();
        live.tick(false);
        assert_eq!(r.told.lock().unwrap().len(), 1, "told once while it persists");
        live.tick(false);
        r.waiting.store(0, Ordering::SeqCst);
        plant();
        r.at(1004.5);
        live.tick(false);
        assert_eq!(r.told.lock().unwrap().len(), 1, "a new difference inside the settle interval tells nobody yet");
        plant();
        r.at(1006.5);
        live.tick(false);
        assert_eq!(r.told.lock().unwrap()[1..], ["seat-a, published 3 alive (1 waiting) 2 s ago, living 1 alive (0 waiting), which: alive and waiting"], "a new one is told again once it persists, also when the count moves at that look");
        assert_eq!((&read()["running"], &read()["waiting"]), (&json!(1), &json!(0)));
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    #[test]
    fn a_count_difference_that_clears_before_the_settle_interval_tells_nobody() {
        let r = Counting::new("lag", false);
        let mut live = SeatLive::new(Arc::clone(&r));
        live.diff_settle_s = 2.0;
        live.note(&fake_note("seat-a", "SessionStart"));
        let path = memo_path(&r.dir, "seat-a");
        let plant = || {
            let mut planted: Value = fleetd_infra::json::decode(&std::fs::read(&path).unwrap()).unwrap();
            planted["running"] = json!(3);
            std::fs::write(&path, planted.to_string()).unwrap();
        };
        r.waiting.store(1, Ordering::SeqCst);
        r.at(1000.5);
        live.tick(false);
        plant();
        live.tick(false);
        plant();
        r.at(1001.0);
        live.tick(false);
        assert!(r.told.lock().unwrap().is_empty(), "a difference seen on two looks inside the settle interval tells nobody: {:?}", r.told.lock().unwrap());
        r.at(1003.5);
        live.tick(false);
        assert!(r.told.lock().unwrap().is_empty(), "once the published count agrees again the episode ends having told nobody: {:?}", r.told.lock().unwrap());
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    // danger: stuck: when write_slots could not write (e.g. Unread::Other limit), the red claimed "it is written anew now" while the stale memo remained on disk.
    #[test]
    fn a_stale_memo_when_write_slots_cannot_write_does_not_claim_written_anew() {
        let root = std::env::temp_dir().join(format!("g5-seatlive-unwritten-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (slots, seats, chat) = (root.join("slots"), root.join("seats"), root.join("chat"));
        for d in [&slots, &seats, &chat] { std::fs::create_dir_all(d).unwrap(); }
        // Malformed seat-catalog.json forces Wired::limit() -> Err(Unread::Other).
        std::fs::write(root.join("settings.json"), json!({
            "planner.slots_dir": slots, "subagent_cap.by_family": ["claude=1"],
        }).to_string()).unwrap();
        std::fs::write(root.join("seat-catalog.json"), "{").unwrap();
        std::fs::write(chat.join(".roster.json"), r#"{"seat-a": {}}"#).unwrap();
        std::fs::write(seats.join("seat-a.json"), json!({
            "v": 1, "seat": "seat-a", "harness": "claude-proxy", "directory": "/tmp", "family": "claude",
            "project": "p", "pane_host": "fleet-panes", "imported_from": "roster",
            "minted": "2026-11-20T10:00:00Z", "updated": "2026-12-02T23:00:00Z"
        }).to_string()).unwrap();
        let now = fleetd_infra::time::now_epoch();
        let memo_file = memo_path(&slots, "seat-a");
        std::fs::write(&memo_file, json!({"v": 1, "seat": "seat-a", "at": now - 1.0, "running": 3, "waiting": 0}).to_string()).unwrap();
        let front = root.join("fleetd-front");
        std::fs::create_dir_all(front.join("seats")).unwrap();
        std::fs::create_dir_all(front.join("chat")).unwrap();
        std::fs::write(front.join("seats/seat-a.json"), std::fs::read(seats.join("seat-a.json")).unwrap()).unwrap();
        std::fs::write(front.join("seats/seat-keeper.json"), json!({"v": 2, "seat": "seat-keeper", "area": "rust/crates/fleetd-planner | planner"}).to_string()).unwrap();
        std::fs::write(front.join("chat/.roster.json"), r#"{"seat-keeper": {}}"#).unwrap();
        let posted: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&posted);
        let red: Red = Red::default();
        let _ = red.set((
            Arc::new(|| Some("lead-a".to_owned())),
            Arc::new(move |to: &str, text: &str, _key: &str| { sink.lock().unwrap().push((to.to_owned(), text.to_owned())); Ok(()) }),
        ));
        let transcript = root.join("s1.jsonl");
        std::fs::write(&transcript, format!("{}\n", json!({"type": "assistant", "message": {"stop_reason": "end_turn"}}))).unwrap();
        let resident = Arc::new(crate::resident::Resident::start(&root));
        let wired = Wired { resident, root: root.clone(), rows: None, chat_dir: Some(chat), sessions_dir: None, red, tasks: None, lands: None };
        let mut live = SeatLive::new(wired);
        live.diff_settle_s = 0.0; // this test reads the first sighting; the settle interval has its own tests
        let mut start = fake_note("seat-a", "SessionStart");
        start.payload.insert("transcript_path".into(), json!(transcript));
        start.harness = Some((std::process::id() as i64, start_ticks(std::process::id() as i64).unwrap()));
        live.note(&start);
        live.tick(false);
        {
            let msgs = posted.lock().unwrap();
            assert_eq!(msgs.len(), 1, "expected one red alert for stale memo: {msgs:?}");
            assert!(!msgs[0].1.contains("it is written anew now"), "must not claim written anew when write_slots failed: {}", msgs[0].1);
            assert!(msgs[0].1.contains("could not be written anew"), "must state it could not be written anew: {}", msgs[0].1);
            assert_eq!(msgs[0].0, "seat-keeper", "the area's keeper is told, not the lead: {msgs:?}");
            assert!(msgs[0].1.starts_with("[FYI] @seat-keeper one count of helpers:"), "an [FYI], not an [ACT]: {}", msgs[0].1);
        }
        // An unread look (missing memo) must NOT clear `told`, so a following disagreeing look does not re-ring.
        let _ = std::fs::remove_file(&memo_file);
        live.tick(false);
        std::fs::write(&memo_file, json!({"v": 1, "seat": "seat-a", "at": fleetd_infra::time::now_epoch(), "running": 3, "waiting": 0}).to_string()).unwrap();
        live.tick(false);
        assert_eq!(posted.lock().unwrap().len(), 1, "unread look must not clear told");
        // Only a look where both sides read and agree clears `told`, allowing a later new divergence to ring.
        std::fs::write(&memo_file, json!({"v": 1, "seat": "seat-a", "at": fleetd_infra::time::now_epoch(), "running": 0, "waiting": 0}).to_string()).unwrap();
        live.tick(false);
        std::fs::write(&memo_file, json!({"v": 1, "seat": "seat-a", "at": fleetd_infra::time::now_epoch(), "running": 3, "waiting": 0}).to_string()).unwrap();
        live.tick(false);
        assert_eq!(posted.lock().unwrap().len(), 2, "an agreeing look clears told so a later divergence rings again");
        let _ = std::fs::remove_dir_all(&root);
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

    /// The clock reads the register once a generation, never once a note.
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
            red: Red::default(),
            tasks: None,
            lands: None,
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

    #[test]
    fn strength_prepaid_checks_family_key_draining_and_advisory_checks_live_mode() {
        let mut credit = crate::apicredit::Credit::default();
        let cycle = crate::apicredit::Cycle { start: 0.0, end: 86_400.0, usd: 200.0, stage: "cycle" };
        let acct = |drain_usd: f64| crate::apicredit::Account {
            key: "openai-api-astra".into(),
            cycle: cycle.clone(),
            spent: 10.0,
            remaining: 190.0,
            banked: 50.0,
            daily: 10.0,
            reserve: 8.0,
            days_left: 5,
            drain_usd,
            orchestration_usd: 0.0,
            drain_campaign_usd: drain_usd,
            empty_since: None,
            rest: None,
            refused_at: None,
            requests: 1,
            unread: 0,
            gated: None,
        };
        credit.accounts.insert("openai-api-astra".into(), Ok(acct(0.0)));
        assert!(prepaid_non_draining(&credit, "fleet-astra-demovb", Some("openai-api-astra")));
        // Family-keyed account actively draining must NOT count as non-draining prepaid credit.
        credit.accounts.insert("openai-api-astra".into(), Ok(acct(40.0)));
        assert!(!prepaid_non_draining(&credit, "fleet-astra-demovb", Some("openai-api-astra")));
        // Advisory order must match the seat's actual mode, not merely name the family.
        let rules = ["codex=SIP"];
        assert!(advisory_mode_for(&rules, "codex", "codex", Some("SIP")));
        assert!(!advisory_mode_for(&rules, "codex", "codex", Some("NORMAL")));
        assert!(!advisory_mode_for(&rules, "codex", "codex", Some("BURN")));
        assert!(!advisory_mode_for(&rules, "codex", "codex", None));
    }
}

/// The Devin family's running count through an ACP child.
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
        fn count(&self, _payload: &Map<String, Value>, _now: f64) -> Option<LiveSplit> {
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

    #[test]
    fn devin_recount_cache_skips_unchanged_store_and_invalidates_on_db_write() {
        let (readers, memo) = acp("cache-hit", &[(11, 10), (10, 1)]);
        let dir = readers.dir.clone();
        let db_path = dir.join("data/devin/cli/sessions.db");
        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let live = SeatLive::new(readers);
        live.note(&hook(11));
        let doc1: Value = serde_json::from_slice(&std::fs::read(&memo).unwrap()).unwrap();
        assert_eq!(doc1["running"], json!(1), "cold recount reads one running subagent: {doc1}");

        // Warm tick with unchanged DB + WAL hits devin_cache and avoids re-reading SQLite pages.
        let r0 = fleetd_infra::proc::thread_read_bytes();
        let (stamped, dropped) = live.tick(false);
        let r1 = fleetd_infra::proc::thread_read_bytes();
        assert_eq!((stamped, dropped), (1, 0));
        if let (Some(a), Some(b)) = (r0, r1) {
            assert!(b.saturating_sub(a) < 4096, "warm devin tick must not re-read SQLite DB (delta {})", b.saturating_sub(a));
        }

        // Updating sessions.db (with a padded payload so file size strictly grows even inside one coarse mtime tick)
        // invalidates devin_cache immediately on the next recount.
        let con = rusqlite::Connection::open(&db_path).unwrap();
        let completed = json!({
            "role": "tool",
            "content": "Subagent agent_id=a1 completed",
            "pad": "z".repeat(8192),
        })
        .to_string();
        con.execute(
            "insert into message_nodes (session_id, node_id, chat_message) values ('s1', 2, ?1)",
            [completed],
        )
        .unwrap();
        drop(con);
        live.note(&hook(11));
        let doc2: Value = serde_json::from_slice(&std::fs::read(&memo).unwrap()).unwrap();
        assert_eq!(doc2["running"], json!(0), "DB update must invalidate devin_cache and report 0 running: {doc2}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod cache_perf_tests {
    use super::*;
    use fleetd_seats::census::{FdKind, ProcFs, Stat};
    use std::io;
    use std::sync::atomic::AtomicUsize;

    struct CountingProc {
        stat_val: Mutex<Option<Stat>>,
        exe: Mutex<String>,
        cmdline: Mutex<Vec<u8>>,
        stat_calls: AtomicUsize,
        exe_calls: AtomicUsize,
        cmdline_calls: AtomicUsize,
    }

    impl ProcFs for CountingProc {
        fn list(&self) -> io::Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn stat(&self, _pid: i32) -> io::Result<Option<Stat>> {
            self.stat_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.stat_val.lock().unwrap().clone())
        }
        fn link(&self, _pid: i32, _name: &str) -> io::Result<String> {
            self.exe_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.exe.lock().unwrap().clone())
        }
        fn file(&self, _pid: i32, _name: &str) -> io::Result<Vec<u8>> {
            self.cmdline_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.cmdline.lock().unwrap().clone())
        }
        fn fd_kind(&self, _pid: i32, _fd: u32) -> io::Result<FdKind> {
            Ok(FdKind::Other)
        }
        fn exists(&self, _pid: i32) -> bool {
            self.stat_val.lock().unwrap().is_some()
        }
        fn owned(&self, _pid: i32) -> io::Result<bool> {
            Ok(true)
        }
    }

    #[test]
    fn proved_cache_skips_exe_and_cmdline_reads_and_invalidates_on_change_or_exit() {
        let proc = CountingProc {
            stat_val: Mutex::new(Some(Stat { comm: "claude".into(), ppid: 1, starttime: 500, session: 42 })),
            exe: Mutex::new("/opt/claude/bin/claude".into()),
            cmdline: Mutex::new(b"/opt/claude/bin/claude\0--seat\0seat-a\0".to_vec()),
            stat_calls: AtomicUsize::new(0),
            exe_calls: AtomicUsize::new(0),
            cmdline_calls: AtomicUsize::new(0),
        };
        let cache = ProvedCache::default();
        let harness = (42i64, "500".to_owned());
        let vendored = BTreeSet::new();

        // Cold call reads stat + exe + cmdline.
        assert_eq!(proved_with_cache(&proc, &cache, Some(&harness), &vendored), Some(harness.clone()));
        assert_eq!(proc.exe_calls.load(Ordering::SeqCst), 1);
        assert_eq!(proc.cmdline_calls.load(Ordering::SeqCst), 1);

        // Repeated calls with same (pid, start, comm, vendored) skip exe and cmdline completely.
        for _ in 0..5 {
            assert_eq!(proved_with_cache(&proc, &cache, Some(&harness), &vendored), Some(harness.clone()));
        }
        assert_eq!(proc.exe_calls.load(Ordering::SeqCst), 1, "warm calls must not re-read exe");
        assert_eq!(proc.cmdline_calls.load(Ordering::SeqCst), 1, "warm calls must not re-read cmdline");

        // Changing comm (e.g. execve) invalidates immediately and reclassifies.
        proc.stat_val.lock().unwrap().as_mut().unwrap().comm = "bash".into();
        *proc.exe.lock().unwrap() = "/bin/bash".into();
        *proc.cmdline.lock().unwrap() = b"/bin/bash\0".to_vec();
        assert_eq!(proved_with_cache(&proc, &cache, Some(&harness), &vendored), None);
        assert_eq!(proc.cmdline_calls.load(Ordering::SeqCst), 2, "comm change must invalidate cache");

        // Adding a vendored comm invalidates immediately.
        let mut with_vendor = BTreeSet::new();
        with_vendor.insert("bash".to_owned());
        assert_eq!(proved_with_cache(&proc, &cache, Some(&harness), &with_vendor), Some(harness.clone()));
        assert_eq!(proc.cmdline_calls.load(Ordering::SeqCst), 3, "vendored change must invalidate cache");

        // Process exit immediately returns None without reading exe/cmdline.
        *proc.stat_val.lock().unwrap() = None;
        assert_eq!(proved_with_cache(&proc, &cache, Some(&harness), &with_vendor), None);
        assert_eq!(proc.cmdline_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn wired_idle_count_cache_skips_recount_and_invalidates_on_append_subagent_and_rotation() {
        let dir = std::env::temp_dir().join(format!("seatlive-idle-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sess_dir = dir.join("sess-1");
        let sub_dir = sess_dir.join("subagents");
        let transcript = dir.join("sess-1.jsonl");
        std::fs::create_dir_all(&sess_dir).unwrap();
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();

        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let mut payload = Map::new();
        payload.insert("session_id".into(), json!("sess-1"));
        payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));

        let cache = IdleCountCache::default();
        let calls = AtomicUsize::new(0);
        let fetch_zero = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(0)
        };

        // Cold count calls fetch once and populates cache (with subagents dir absent).
        assert_eq!(wired_count_cached(&cache, &dir, &payload, fetch_zero), Some(0));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Repeated calls with unchanged settled files skip fetch completely.
        for _ in 0..4 {
            assert_eq!(wired_count_cached(&cache, &dir, &payload, fetch_zero), Some(0));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "unchanged idle session must hit cache");

        // Appending to the parent transcript invalidates immediately.
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n").unwrap();
        assert_eq!(wired_count_cached(&cache, &dir, &payload, fetch_zero), Some(0));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "transcript append must invalidate cache");

        // Creating the subagents directory and a subagent transcript changes ABSENT_STAMP -> real dir inode and invalidates.
        assert_eq!(wired_count_cached(&cache, &dir, &payload, fetch_zero), Some(0));
        let before_sub = calls.load(Ordering::SeqCst);
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(sub_dir.join("agent-1.jsonl"), b"{\"type\":\"assistant\"}\n").unwrap();
        assert_eq!(wired_count_cached(&cache, &dir, &payload, fetch_zero), Some(0));
        assert_eq!(calls.load(Ordering::SeqCst), before_sub + 1, "new subagent dir/file must invalidate cache");

        // Rotating (replacing inode of) the transcript invalidates immediately.
        let _ = wired_count_cached(&cache, &dir, &payload, fetch_zero);
        let before_rot = calls.load(Ordering::SeqCst);
        let tmp = dir.join("sess-1.jsonl.new");
        std::fs::write(&tmp, b"{\"type\":\"user\",\"rotated\":true}\n").unwrap();
        std::fs::rename(&tmp, &transcript).unwrap();
        assert_eq!(wired_count_cached(&cache, &dir, &payload, fetch_zero), Some(0));
        assert_eq!(calls.load(Ordering::SeqCst), before_rot + 1, "transcript rotation must invalidate cache");

        // A non-zero running count is never cached so live subagents/shells are always recounted.
        let nonzero_cache = IdleCountCache::default();
        let before_nonzero = calls.load(Ordering::SeqCst);
        let fetch_one = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(1)
        };
        assert_eq!(wired_count_cached(&nonzero_cache, &dir, &payload, fetch_one), Some(1));
        assert_eq!(wired_count_cached(&nonzero_cache, &dir, &payload, fetch_one), Some(1));
        assert_eq!(calls.load(Ordering::SeqCst), before_nonzero + 2, "non-zero count must never be cached");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
