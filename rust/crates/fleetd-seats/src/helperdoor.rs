//! 1. ASKED ([`open`]): its one end is known and said ([`Door::end`]). A Claude Code seat works on till then and starts
//!    helpers; only in the last `seats.restart_helpers_cut_s` is a new one refused ([`pauses`], [`refusal`], the hooks'
//!    spawn gate). A counted vendor seat and a drain refuse from the ask on.
//! 2. LISTED ([`living`]) from Claude Code's own files, never from the seat's word: `agent-<id>.meta.json` is on disk from a
//!    helper's start, outlives a SIGKILL, and says `finished` once it ended by itself (taken back when a message continues
//!    it). So a crash without the door leaves the same list. Its transcript gives the brief, the folder and lane it works
//!    in, its last act, the call it was inside and the last fab job it named.
//! 3. WAITED FOR, at most `seats.restart_helpers_wait_s`, for those that end by themselves ([`step`]).
//! 4. TOLD at their next tool call to commit and leave a two-line note ([`tell`]), within
//!    `seats.restart_helpers_cut_s`; then a turn that still runs is ended between two tool calls
//!    (crate::relaunchqueue `ENDS_TURN`), the process ends, and what still ran is cut with it.
//! 5. CONTINUED: the seat's first turn carries one list with the exact calls ([`first_turn`]). A message to a cut helper's
//!    own id continues it with its context after a resume, from another home, folder or model too: measured on Claude Code
//!    2.1.357 and held by scripts/helper-resume-toy, which turns red on the version that changes it.
//!    UNKNOWN IS NEVER NOBODY: what does not read (a folder, a meta file, a transcript) is named in the record's `unread` and
//!    holds the restart; its running time cuts helpers that are known and no others. Only `--now` by the owner or the seat's
//!    lead goes past it, and the record names who did.
//! 6. COUNTED from the transcripts after the restart ([`count`]): before = finished + continued + restarted, lost 0. The count
//!    stands in the seat's relaunch log and in `fleet seat where`.
//!
//! One record per seat, `<seat>.helpers.json` beside its relaunch queue; at rest there is none and nothing is read.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::transcript::{in_folder, open_own};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use crate::atrest::HelperVerdict;

pub const WAIT_S: &str = "seats.restart_helpers_wait_s";
pub const CUT_S: &str = "seats.restart_helpers_cut_s";
pub const BACK_S: &str = "seats.restart_helpers_back_s";
/// Who fleet's own move of a seat off a walled account is by (fleetd-front `AUTOSWITCH_BY`): it goes past a count that does
/// not read, as the wall has stopped that seat's helpers already.
pub const WALL_SWITCH: &str = "fleet-autoswitch";
/// The record's file under the seat records directory: `<seat>.helpers.json`.
pub const FILE: &str = fleetd_infra::seat_name::HELPERS_FILE;
/// What one look reads of a helper's transcript end: its last acts. A record is one line of any length (a tool's result), so
/// an end that holds no whole one is read further back, to [`TAIL_MAX`]; past that the transcript did not read.
const TAIL_INITIAL_BYTES: u64 = 32 * 1024;
const TAIL_BYTES: u64 = 256 * 1024;
const TAIL_MAX: u64 = 64 * 1024 * 1024;
/// How many times wider the tail read goes on each miss: an end that holds no whole record is read four times further back,
/// up to [`TAIL_MAX`], so one very long line costs four readings and never an unbounded scan of the transcript.
const TAIL_GROWTH: u64 = 4;
/// What a look for the calls still running reads: a script of code mode stays open while the helper goes on, so the record
/// that started it is far behind the end.
const CALLS_BYTES: u64 = 8 * 1024 * 1024;
/// The code-mode tools: one answers `(dispatched #N)` at once and its script runs on until a `repl-eval` event says N ended.
const SCRIPT_TOOLS: [&str; 2] = ["REPL", "Eval"];
/// What one look reads of its start: the brief is its first message.
const HEAD_INITIAL_BYTES: u64 = 16 * 1024;
const HEAD_BYTES: u64 = 256 * 1024;
const BRIEF_MAX: usize = 60_000;
const DIGEST_CACHE_CAP: usize = 1024;
const DIGEST_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const META_CACHE_CAP: usize = 4096;
const META_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// The tools a helper is started with (fleetd-hooks holds::DELEGATION_TOOLS, and Devin's).
pub const SPAWNS: [&str; 4] = ["Agent", "Task", "Workflow", crate::seathooks::DEVIN_SPAWN];

/// The door's three bounds, in seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Knobs { pub wait_s: f64, pub cut_s: f64, pub back_s: f64 }

impl Knobs {
    /// An explicit force waits for a readable count, but gives no extra time to
    /// a helper first identified when a torn file becomes readable again.
    pub(crate) fn for_exit(self, force: bool) -> Self {
        if force { Self { wait_s: 0.0, cut_s: 0.0, ..self } } else { self }
    }

    pub fn read(settings: &dyn crate::host::Settings) -> Knobs { Knobs::of(&|key| settings.number(key).ok()) }

    pub fn of(setting: &dyn Fn(&str) -> Option<f64>) -> Knobs {
        let number = |key: &str, or: f64| setting(key).filter(|n| n.is_finite() && *n >= 0.0).unwrap_or(or);
        Knobs { wait_s: number(WAIT_S, 900.0), cut_s: number(CUT_S, 120.0), back_s: number(BACK_S, 1800.0) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Asked: no new helpers, and those that run may end by themselves until `until`.
    Wait,
    /// Each that still runs is told to commit and note where it is, until `until`.
    Cut,
    /// The process ended: the list is final.
    Stopped,
    /// The new process is proven: who came back is counted until `until`.
    Started,
    /// Counted.
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fate {
    Running, Finished, Cut, Continued, Restarted, Lost,
    /// Not seen back, but the files that would show it did not read.
    Unread,
}

/// How a helper runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runs {
    #[default]
    Working,
    /// Its turn ended and only its own background shell still runs, which dies with the process.
    Shell,
    /// It wrote nothing for `subagent_cap.live_max_age_s` (a permission question, a long call): the board leaves it out.
    Silent,
}

/// One helper, as Claude Code's own files name it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Helper {
    pub id: String,
    pub what: String,
    pub kind: String,
    pub model: String,
    /// The helper that started it, for one a helper started.
    pub parent: Option<String>,
    pub brief: String,
    pub folder: Option<String>,
    pub lane: Option<String>,
    /// Its last tool call.
    pub last_act: Option<String>,
    /// The calls that still run, newest last ([`running_calls`]).
    #[serde(default)]
    pub calls: Vec<String>,
    /// The last fab job its last acts name. It runs on its node whatever happens to the helper; the door never cancels it.
    pub job: Option<String>,
    /// The fab jobs of its lane that ran or had just ended when it was stopped ([`name_jobs`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<String>,
    /// Its last words.
    pub note: Option<String>,
    pub told_at: Option<f64>,
    #[serde(default)]
    pub runs: Runs,
    pub fate: Fate,
}

fn is_false(v: &bool) -> bool { !*v }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Door {
    pub seat: String,
    pub session: String,
    pub by: String,
    pub phase: Phase,
    pub asked_at: f64,
    /// The end of the phase it is in; of a stopped one, when it was stopped.
    pub until: f64,
    /// When the process that is being ended started: a helper that wrote nothing since is an earlier process's.
    pub since: f64,
    pub started_at: Option<f64>,
    /// Background work beside its helpers that held the restart (a shell), in the words it was read in.
    pub work: Option<String>,
    /// When a node's drain, which has no queue, last asked.
    #[serde(default)]
    pub drain_at: Option<f64>,
    /// What the last look could not read of its helpers' files: each may hide one that runs.
    #[serde(default)]
    pub unread: Vec<String>,
    pub helpers: Vec<Helper>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub counted: bool,
    /// Helper ids already told to commit during `Phase::Cut` on a counted vendor door.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub told_agents: Vec<String>,
    /// Live helpers read on the new process after a counted vendor restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_helpers: Option<usize>,
}

impl Door {
    /// A restart of the seat asked at `now`, taking over from `was` the helpers an earlier restart cut and still owes
    /// ([`owed`]). `dirs`: where the helpers of the process asked about stand ([`folders`]).
    #[allow(clippy::too_many_arguments)]
    fn asked(was: Option<Door>, seat: &str, session: &str, dirs: &[PathBuf], by: &str, since: f64, now: f64, counted: bool) -> Door {
        let helpers = if counted {
            Vec::new()
        } else {
            was.into_iter().filter(|d| !d.counted && d.phase != Phase::Done).flat_map(|d| {
                // Until its new process is proven, `until` is when it was stopped; an abandoned Wait/Cut ask uses when it began.
                let base = match d.phase {
                    Phase::Stopped | Phase::Started => d.started_at.unwrap_or(d.until),
                    Phase::Wait | Phase::Cut => d.asked_at,
                    Phase::Done => unreachable!(),
                };
                let coming = d.coming();
                d.helpers.into_iter().filter(move |h| {
                    let stop = if coming { h.told_at.map_or(base, |t| base.max(t)) } else { base };
                    h.fate == Fate::Cut && owed(dirs, &h.id, stop)
                })
            }).collect()
        };
        Door {
            seat: seat.to_owned(),
            session: session.to_owned(),
            by: by.to_owned(),
            phase: Phase::Cut,
            asked_at: now,
            until: now,
            since,
            started_at: None,
            work: None,
            drain_at: None,
            unread: Vec::new(),
            helpers,
            counted,
            told_agents: Vec::new(),
            after_helpers: None,
        }
    }
    /// Whether it has anything to say: helpers, or a count that did not read.
    pub fn speaks(&self) -> bool { !self.helpers.is_empty() || !self.unread.is_empty() }
    /// Whether it is of the process now on `session`, whose helpers stand in `dirs` ([`folders`]): a compaction or a fold in
    /// place moves a process to another session, and the one it left is named beside it.
    fn of(&self, session: &str, dirs: &[PathBuf]) -> bool {
        self.session == session || dirs.iter().any(|d| d.parent().and_then(Path::file_name).is_some_and(|left| left == self.session.as_str()))
    }
    pub fn coming(&self) -> bool { matches!(self.phase, Phase::Wait | Phase::Cut) }
    /// When both bounds of a door that is coming have passed: the one end its restart has.
    pub fn end(&self, knobs: Knobs) -> f64 { if self.phase == Phase::Wait { self.until + knobs.cut_s } else { self.until } }
    /// Whether the ask still stands: a relaunch that was dropped or refused has no queue and holds nothing.
    fn stands(&self, records_dir: &Path, now: f64) -> bool {
        self.coming() && (self.drain_at.is_some_and(|at| now - at <= DRAIN_ASK_S) || crate::relaunchqueue::promised(records_dir, &self.seat))
    }
}

/// Who asks for a restart, and how.
#[derive(Clone, Copy, Debug)]
pub struct Ask<'a> {
    pub by: &'a str,
    /// The background commands the seat's end would stop.
    pub work: Option<&'a str>,
    /// No wait is asked for.
    pub at_once: bool,
    /// A node's drain, which has no queue: it asks again at each of its own looks (crate::nodedrain).
    pub drain: bool,
}

/// How long a drain's ask stands without being asked again; its look comes every bones.seat_wake.look_s.
const DRAIN_ASK_S: f64 = 600.0;

/// What the seat's restart may do now.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Waits(String),
    Due,
    /// The time is up, and whether another helper runs is UNKNOWN: the restart stays asked.
    Unread(String),
}

// -- the record ----------------------------------------------------------------------------------------------------

pub fn path(records_dir: &Path, seat: &str) -> PathBuf { records_dir.join(format!("{seat}{FILE}")) }

/// The seat's record; None when it has none or it does not read as one of that seat's.
pub fn read(records_dir: &Path, seat: &str) -> Option<Door> {
    if !crate::record::valid_name(seat) { return None; }
    let bytes = fleetd_infra::fs::read_regular(&path(records_dir, seat)).ok()?;
    serde_json::from_slice::<Door>(&bytes).ok().filter(|d| d.seat == seat)
}

/// Change the seat's record under its lock: `f` is given what stands and answers what shall stand.
// writes: fleet's own
fn change<T>(records_dir: &Path, seat: &str, f: impl FnOnce(Option<Door>) -> (Option<Door>, T)) -> Result<T, String> {
    if !crate::record::valid_name(seat) { return Err(format!("{seat:?} is not a valid seat name")); }
    crate::home::create_private_dir(records_dir).map_err(|e| e.to_string())?;
    let at = path(records_dir, seat);
    let lock = records_dir.join(format!("{seat}{FILE}.lock"));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let _held = fleetd_infra::fs::LockGuard::exclusive_until(&lock, end, std::time::Duration::from_millis(10)).map_err(|e| format!("{seat}'s helper list lock: {e}"))?;
    let was = read(records_dir, seat);
    let (now, said) = f(was.clone());
    match now {
        now if now == was => {}
        Some(door) => crate::wake::write_atomic_json(&at, &serde_json::to_value(&door).map_err(|e| e.to_string())?)?,
        None => std::fs::remove_file(&at).map_err(|e| format!("{}: {e}", at.display()))?,
    }
    Ok(said)
}

// -- the list ------------------------------------------------------------------------------------------------------

/// The folder Claude Code keeps the helpers of `session` in, beside the newest transcript of it under the record's homes.
pub fn helpers_dir(record: &serde_json::Map<String, Value>, session: &str) -> Option<PathBuf> {
    let seconds = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    ["config_home", "launched_home", "rehomed_from"].iter()
        .filter_map(|k| record.get(*k).and_then(Value::as_str).filter(|h| !h.is_empty()))
        .filter_map(|home| crate::facts::newest_transcript(home, session))
        .max_by_key(|p| seconds(p))
        .map(|p| fleetd_infra::transcript::plain_name(&p).with_extension("").join("subagents"))
}

/// The folders the helpers of a process on `session` stand in: that session's own, then the one the process left in place
/// (a fold, a /clear): the record's session when it is another, else its `session_prev` when it was left since `since`.
pub fn folders(record: &serde_json::Map<String, Value>, session: &str, since: f64) -> Option<Vec<PathBuf>> {
    let word = |key: &str| record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty() && *s != session);
    let left = record.get("session_prev_at").and_then(Value::as_f64).is_some_and(|at| at >= since);
    let mut dirs = vec![helpers_dir(record, session)?];
    dirs.extend([word("session"), word("session_prev").filter(|_| left)].into_iter().flatten().filter_map(|s| helpers_dir(record, s)));
    Some(dirs)
}

fn epoch(record: &Value) -> Option<f64> {
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(record.get("timestamp")?.as_str()?).map(|t| t.as_unix_f64())
}

fn blocks(record: &Value) -> Vec<&Value> {
    record.pointer("/message/content").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default()
}

/// The words a person or a parent wrote in a user record, with no tool results.
fn said(record: &Value) -> String {
    if let Some(text) = record.pointer("/message/content").and_then(Value::as_str) { return text.to_owned(); }
    blocks(record).into_iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
}

/// The whole records of one end of `path`: its first `max` bytes, or its last `tail` bytes, and whether that was all of
/// it. A torn line is skipped. Uses `transcript::head`/`tail` so packed `.jsonl.zst` files stream in memory without
/// unpacking temp files to disk.
fn records(path: &Path, tail: Option<u64>, head_max: u64) -> io::Result<(Vec<Value>, bool)> {
    let (bytes, whole) = match tail {
        Some(size) => {
            let (bytes, cut) = fleetd_infra::transcript::tail(path, size)?;
            (bytes, !cut)
        }
        None => {
            let bytes = fleetd_infra::transcript::head(path, head_max)?;
            let whole = (bytes.len() as u64) < head_max;
            (bytes, whole)
        }
    };
    Ok((bytes.split(|b| *b == b'\n').filter_map(|line| serde_json::from_slice(line).ok()).collect(), whole))
}

/// The last records of `path`, a whole dated one among them unless it holds none at all.
fn last_records_from(path: &Path, initial: u64, require_spoke: bool) -> io::Result<Vec<Value>> {
    let mut size = initial;
    loop {
        let (bytes, cut) = fleetd_infra::transcript::tail(path, size)?;
        let whole = !cut;
        let found: Vec<Value> = bytes
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .collect();
        let dated = found.iter().any(|r| epoch(r).is_some());
        let spoke_ok = !require_spoke || size >= TAIL_BYTES || found.iter().any(is_spoke);
        if whole || (dated && spoke_ok) {
            return Ok(found);
        }
        if size >= TAIL_MAX {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("its last {TAIL_MAX} bytes hold no whole record")));
        }
        size = if size < TAIL_BYTES { TAIL_BYTES } else { (size * TAIL_GROWTH).min(TAIL_MAX) };
    }
}

fn is_spoke(r: &Value) -> bool {
    matches!(r.get("type").and_then(Value::as_str), Some("user" | "assistant"))
}

#[derive(Clone, Debug)]
struct HeadDigest {
    spoke: bool,
    first_epoch: Option<f64>,
    brief: String,
}

#[derive(Clone, Debug)]
struct HelperTailDigest {
    calls: Vec<String>,
    last_act: Option<String>,
    cwd: Option<String>,
    call_paths: Vec<String>,
    job: Option<String>,
    note: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Detail {
    /// Only identity, metadata (`what`, `kind`, `model`, `parent`), `runs`, `fate`, and `unread`.
    /// Never reads `head_digest` for `brief`, never walks `.git/HEAD`, and never reads `CALLS_BYTES` (8 MiB).
    Summary,
    /// Includes `brief`, `folder`, `lane`, `last_act`, `job`, and `note` from `TAIL_INITIAL_BYTES`/`TAIL_BYTES`,
    /// without reading `CALLS_BYTES` (8 MiB) or scanning `running_calls`.
    Brief,
    /// Full restart-door detail including open `calls` from `CALLS_BYTES` (8 MiB).
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TailMode {
    Basic,
    Brief,
    Full,
}

#[derive(Clone, Debug)]
struct TailDigest {
    mode: TailMode,
    tail_bytes: u64,
    spoke: bool,
    latest_epoch: Option<f64>,
    last_spoke_user_texts: Vec<String>,
    last_spoke_ended: Option<bool>,
    helper: Option<HelperTailDigest>,
}

impl TailDigest {
    fn interrupted(&self, marker: &str) -> Option<bool> {
        if !self.spoke {
            return None;
        }
        if marker.is_empty() {
            return Some(false);
        }
        Some(self.last_spoke_user_texts.iter().any(|t| t.starts_with(marker)))
    }
}

type TranscriptStampKey = (Option<FileStamp>, Option<FileStamp>);

struct DigestEntry {
    stamp: TranscriptStampKey,
    head: Option<HeadDigest>,
    tail: Option<TailDigest>,
    bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct DigestCache {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, DigestEntry>,
}

impl DigestCache {
    fn entry_bytes(path: &Path, head: &Option<HeadDigest>, tail: &Option<TailDigest>) -> usize {
        let head_b = head.as_ref().map_or(0, |h| h.brief.len() + 32);
        let tail_b = tail.as_ref().map_or(0, |t| {
            64 + t.last_spoke_user_texts.iter().map(|s| s.len() + 24).sum::<usize>()
                + t.helper.as_ref().map_or(0, |ht| {
                    ht.calls.iter().map(|c| c.len() + 24).sum::<usize>()
                        + ht.last_act.as_ref().map_or(0, String::len)
                        + ht.cwd.as_ref().map_or(0, String::len)
                        + ht.job.as_ref().map_or(0, String::len)
                        + ht.note.as_ref().map_or(0, String::len)
                        + ht.call_paths.iter().map(|p| p.len() + 24).sum::<usize>()
                        + 96
                })
        });
        path.as_os_str().len() + head_b + tail_b + 128
    }

    fn get_head(&mut self, path: &Path, stamp: TranscriptStampKey) -> Option<HeadDigest> {
        let tick = self.tick.wrapping_add(1);
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        self.tick = tick;
        entry.tick = tick;
        entry.head.clone()
    }

    fn get_tail(&mut self, path: &Path, stamp: TranscriptStampKey) -> Option<TailDigest> {
        let tick = self.tick.wrapping_add(1);
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        self.tick = tick;
        entry.tick = tick;
        entry.tail.clone()
    }

    fn upsert(&mut self, path: PathBuf, stamp: TranscriptStampKey, head: Option<HeadDigest>, tail: Option<TailDigest>) {
        let (merged_head, merged_tail) = match self.entries.remove(&path) {
            Some(old) => {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
                if old.stamp == stamp {
                    let merged_tail = match (tail, old.tail) {
                        (Some(new), Some(prev)) => Some(
                            if new.mode > prev.mode || (new.mode == prev.mode && new.tail_bytes >= prev.tail_bytes) {
                                new
                            } else {
                                prev
                            },
                        ),
                        (new, prev) => new.or(prev),
                    };
                    (head.or(old.head), merged_tail)
                } else {
                    (head, tail)
                }
            }
            None => (head, tail),
        };
        let bytes = Self::entry_bytes(&path, &merged_head, &merged_tail);
        if bytes > DIGEST_CACHE_MAX_BYTES {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(path, DigestEntry { stamp, head: merged_head, tail: merged_tail, bytes, tick });
        while self.entries.len() > DIGEST_CACHE_CAP || self.total_bytes > DIGEST_CACHE_MAX_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            if let Some(dropped) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(dropped.bytes);
            }
        }
    }
}

fn digest_cache() -> &'static Mutex<DigestCache> {
    static CACHE: OnceLock<Mutex<DigestCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "seats.helperdoor.digest",
                "helperdoor.rs:DIGEST_CACHE",
                "stat-keyed helper transcript head+tail digests",
            )
            .bound(DIGEST_CACHE_CAP)
            .bound_bytes(DIGEST_CACHE_MAX_BYTES as u64);
            Some(vec![r.read(digest_cache(), |r, c| r.entries(c.entries.len()).bytes(c.total_bytes as u64))])
        });
        Mutex::new(DigestCache::default())
    })
}

fn transcript_stamps(path: &Path) -> Option<(PathBuf, TranscriptStampKey, bool)> {
    let plain = fleetd_infra::transcript::plain_name(path);
    let mut packed_os = plain.as_os_str().to_os_string();
    packed_os.push(".zst");
    let packed = PathBuf::from(packed_os);
    let stat_one = |p: &Path| -> Result<Option<FileStamp>, ()> {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.file_type().is_file() => Ok(Some(FileStamp::from_meta(&m))),
            Ok(_) => Err(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(()),
        }
    };
    let plain_st = stat_one(&plain).ok()?;
    let packed_st = stat_one(&packed).ok()?;
    if plain_st.is_none() && packed_st.is_none() {
        return None;
    }
    let settled = plain_st.is_none_or(|s| s.settled()) && packed_st.is_none_or(|s| s.settled());
    Some((plain, (plain_st, packed_st), settled))
}

fn head_digest(path: &Path) -> io::Result<HeadDigest> {
    let stamps = transcript_stamps(path);
    if let Some((plain, key, true)) = &stamps {
        if let Some(hit) = digest_cache().lock().unwrap_or_else(|e| e.into_inner()).get_head(plain, *key) {
            return Ok(hit);
        }
    }
    let (mut found, whole) = records(path, None, HEAD_INITIAL_BYTES)?;
    let has_user = found.iter().any(|r| r.get("type").and_then(Value::as_str) == Some("user"));
    let has_epoch = found.iter().any(|r| epoch(r).is_some());
    if (!has_user || !has_epoch) && !whole {
        found = records(path, None, HEAD_BYTES)?.0;
    }
    let spoke = found.iter().any(is_spoke);
    let first_epoch = found.iter().find_map(epoch);
    let brief: String = found
        .iter()
        .find(|r| r.get("type").and_then(Value::as_str) == Some("user"))
        .map(said)
        .unwrap_or_default()
        .chars()
        .take(BRIEF_MAX)
        .collect();
    let digest = HeadDigest { spoke, first_epoch, brief };
    if let Some((plain, key, true)) = stamps {
        if transcript_stamps(path).is_some_and(|(_, after, ok)| ok && after == key) {
            digest_cache().lock().unwrap_or_else(|e| e.into_inner()).upsert(plain, key, Some(digest.clone()), None);
        }
    }
    Ok(digest)
}

fn summarize_helper_tail(last: &[Value], include_calls: bool) -> HelperTailDigest {
    // An `api-request-blob` record holds a copy of messages already recorded.
    let own_records: Vec<&Value> = last.iter().filter(|r| r.get("type").and_then(Value::as_str) != Some("api-request-blob")).collect();
    let calls: Vec<&Value> = own_records.iter().flat_map(|r| blocks(r)).filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")).collect();
    let open_calls = if include_calls { running_calls(&own_records) } else { Vec::new() };
    let cwd = last.iter().rev().find_map(|r| r.get("cwd").and_then(Value::as_str)).map(str::to_owned);
    let mut seen = BTreeSet::new();
    let mut call_paths = Vec::new();
    'outer: for c in calls.iter().rev() {
        let given = c.get("input").map(Value::to_string).unwrap_or_default();
        for p in paths_in(&given) {
            if seen.insert(p.to_owned()) {
                call_paths.push(p.to_owned());
                if call_paths.len() >= 40 {
                    break 'outer;
                }
            }
        }
    }
    let note = last
        .iter()
        .rev()
        .filter(|r| r.get("type").and_then(Value::as_str) == Some("assistant"))
        .map(said)
        .find(|t| !t.trim().is_empty())
        .map(|t| crate::pytext::clip(t.trim(), 400));
    let job = calls.iter().rev().take(20).find_map(|c| job_in(&c.get("input").map(Value::to_string).unwrap_or_default()));
    let last_act = calls.last().map(|c| act(c));
    HelperTailDigest { calls: open_calls, last_act, cwd, call_paths, job, note }
}

fn user_text_heads(r: &Value) -> Vec<String> {
    if r.get("type").and_then(Value::as_str) != Some("user") {
        return Vec::new();
    }
    let Some(content) = r.pointer("/message/content") else { return Vec::new() };
    let clip = |s: &str| s.trim_start().chars().take(256).collect::<String>();
    match content {
        Value::String(s) => vec![clip(s)],
        Value::Array(arr) => arr
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .map(clip)
            .collect(),
        _ => Vec::new(),
    }
}

fn tail_digest(path: &Path, mode: TailMode) -> io::Result<TailDigest> {
    tail_digest_sized(path, mode, TAIL_INITIAL_BYTES)
}

fn tail_digest_sized(path: &Path, mode: TailMode, min_tail_bytes: u64) -> io::Result<TailDigest> {
    let want = if mode == TailMode::Full { CALLS_BYTES } else { min_tail_bytes.max(TAIL_INITIAL_BYTES) };
    let stamps = transcript_stamps(path);
    if let Some((plain, key, true)) = &stamps {
        if let Some(hit) = digest_cache().lock().unwrap_or_else(|e| e.into_inner()).get_tail(plain, *key) {
            if hit.mode >= mode && hit.tail_bytes >= want {
                return Ok(hit);
            }
        }
    }
    let require_spoke = mode != TailMode::Full;
    let found = match last_records_from(path, want, require_spoke) {
        Err(why) if why.kind() == io::ErrorKind::NotFound => Vec::new(),
        other => other?,
    };
    let spoke = found.iter().any(is_spoke);
    let latest_epoch = found.iter().filter_map(epoch).reduce(f64::max);
    let last_spoke = found.iter().rev().find(|r| is_spoke(r));
    let last_spoke_user_texts = last_spoke.map(user_text_heads).unwrap_or_default();
    let last_spoke_ended = last_spoke.map(|r| {
        if r.get("type").and_then(Value::as_str) != Some("assistant") {
            return false;
        }
        let Some(msg) = r.get("message") else { return false };
        let stop = msg.get("stop_reason").and_then(Value::as_str);
        if !matches!(stop, Some("end_turn" | "stop_sequence")) {
            return false;
        }
        let content = msg.get("content").and_then(Value::as_array);
        let thinking_only = content.is_some_and(|b| {
            !b.is_empty() && b.iter().all(|x| matches!(x.get("type").and_then(Value::as_str), Some("thinking" | "redacted_thinking")))
        });
        let has_tool = content.is_some_and(|b| b.iter().any(|x| x.get("type").and_then(Value::as_str) == Some("tool_use")));
        !thinking_only && !has_tool
    });
    let helper = match mode {
        TailMode::Basic => None,
        TailMode::Brief => Some(summarize_helper_tail(&found, false)),
        TailMode::Full => Some(summarize_helper_tail(&found, true)),
    };
    let digest = TailDigest {
        mode,
        tail_bytes: want,
        spoke,
        latest_epoch,
        last_spoke_user_texts,
        last_spoke_ended,
        helper,
    };
    if let Some((plain, key, true)) = stamps {
        if transcript_stamps(path).is_some_and(|(_, after, ok)| ok && after == key) {
            digest_cache().lock().unwrap_or_else(|e| e.into_inner()).upsert(plain, key, None, Some(digest.clone()));
        }
    }
    Ok(digest)
}

struct MetaEntry {
    stamp: FileStamp,
    val: Value,
    bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct MetaCache {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, MetaEntry>,
}

impl MetaCache {
    fn get(&mut self, path: &Path, stamp: FileStamp) -> Option<Value> {
        let tick = self.tick.wrapping_add(1);
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        self.tick = tick;
        entry.tick = tick;
        Some(entry.val.clone())
    }

    fn insert(&mut self, path: PathBuf, stamp: FileStamp, val: Value, raw_len: usize) {
        let bytes = path.as_os_str().len() + raw_len.saturating_mul(2) + 128;
        if bytes > META_CACHE_MAX_BYTES {
            return;
        }
        if let Some(old) = self.entries.remove(&path) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(path, MetaEntry { stamp, val, bytes, tick });
        while self.entries.len() > META_CACHE_CAP || self.total_bytes > META_CACHE_MAX_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            if let Some(dropped) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(dropped.bytes);
            }
        }
    }
}

fn meta_cache() -> &'static Mutex<MetaCache> {
    static CACHE: OnceLock<Mutex<MetaCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "seats.helperdoor.meta",
                "helperdoor.rs:META_CACHE",
                "stat-keyed settled helper meta.json cache",
            )
            .bound(META_CACHE_CAP)
            .bound_bytes(META_CACHE_MAX_BYTES as u64);
            Some(vec![r.read(meta_cache(), |r, c| r.entries(c.entries.len()).bytes(c.total_bytes as u64))])
        });
        Mutex::new(MetaCache::default())
    })
}

/// Read one `agent-<id>.meta.json`: hits the settled `FileStamp` cache for unchanged valid files, never caches torn or
/// unsettled files so live writes and corrupt JSON always fail closed on the next look.
fn read_meta_cached(path: &Path) -> io::Result<Option<Value>> {
    let pre = std::fs::symlink_metadata(path)?;
    let pre_stamp = pre.file_type().is_file().then(|| FileStamp::from_meta(&pre));
    if let Some(stamp) = pre_stamp.filter(FileStamp::settled) {
        if let Some(hit) = meta_cache().lock().unwrap_or_else(|e| e.into_inner()).get(path, stamp) {
            return Ok(Some(hit));
        }
    }
    let bytes = fleetd_infra::filecache::read_bounded(path, 1 << 20)?;
    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
    if let (Some(val), Some(stamp)) = (&parsed, pre_stamp.filter(FileStamp::settled)) {
        if std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| FileStamp::from_meta(&m))
            == Some(stamp)
        {
            meta_cache().lock().unwrap_or_else(|e| e.into_inner()).insert(
                path.to_path_buf(),
                stamp,
                val.clone(),
                bytes.len(),
            );
        }
    }
    Ok(parsed)
}

/// The helpers' meta files under `dir`, None for one that does not read. A folder that is not there holds none; one that
/// does not read, and each such file, is named in `unread` by whoever cannot do without it.
fn metas(dir: &Path, unread: &mut Vec<String>) -> Vec<(String, Option<Value>)> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(why) => {
            if why.kind() != io::ErrorKind::NotFound { unread.push(format!("{} ({why})", dir.display())); }
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = match entry { Ok(entry) => entry, Err(why) => { unread.push(format!("{} ({why})", dir.display())); continue } };
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_prefix("agent-")?.strip_suffix(".meta.json")) else { continue };
        match read_meta_cached(&entry.path()) {
            Err(why) if why.kind() == io::ErrorKind::NotFound => {}
            read => found.push((id.to_owned(), read.ok().flatten())),
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

fn finished(meta: &Value) -> bool { meta.get("finished").and_then(Value::as_bool) == Some(true) }

/// The git worktree the path stands in, and its branch, read from its own `.git` and HEAD.
fn worktree(path: &str) -> Option<(String, Option<String>)> {
    let root = Path::new(path).ancestors().take(24).find(|p| p.join(".git").exists())?;
    let git = root.join(".git");
    let dir = if git.is_dir() { git } else {
        PathBuf::from(String::from_utf8_lossy(&fleetd_infra::filecache::read_bounded(&git, 64 * 1024).ok()?).trim().strip_prefix("gitdir:")?.trim())
    };
    let head = fleetd_infra::filecache::read_bounded(&dir.join("HEAD"), 64 * 1024).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
    Some((root.to_string_lossy().into_owned(), head.and_then(|h| h.trim().strip_prefix("ref: refs/heads/").map(str::to_owned))))
}

/// The first git tree `text` names that is not on main.
pub(crate) fn tree_named(text: &str) -> Option<String> {
    paths_in(text).into_iter().rev().filter_map(worktree).find(|(_, lane)| lane.as_deref() != Some("main")).map(|(root, _)| root)
}

/// The absolute paths `text` names, last first.
fn paths_in(text: &str) -> Vec<&str> {
    let mut found: Vec<&str> = text.split(|c: char| !(c.is_ascii_alphanumeric() || "/._-+@".contains(c))).filter(|w| w.len() > 1 && w.starts_with('/')).collect();
    found.reverse();
    found
}

fn job_in(text: &str) -> Option<String> {
    text.rmatch_indices("job_").find_map(|(at, _)| {
        let id: String = text[at + 4..].chars().take_while(char::is_ascii_hexdigit).collect();
        (id.len() >= 12).then(|| format!("job_{id}"))
    })
}

/// A tool call in one line: its command, its file, else its input.
fn act(call: &Value) -> String {
    let name = call.get("name").and_then(Value::as_str).unwrap_or("a tool");
    let given = call.get("input").cloned().unwrap_or_default();
    let what = ["command", "file_path", "code", "description", "prompt"].iter().find_map(|k| given.get(*k).and_then(Value::as_str).map(str::to_owned)).unwrap_or_else(|| given.to_string());
    format!("{name}: {}", crate::pytext::clip(&what.split_whitespace().collect::<Vec<_>>().join(" "), 200))
}

/// The words of a tool's result.
fn answer(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect(),
        _ => String::new(),
    }
}

/// The numbers of the scripts `text` says have ended, by any status (a lost one is told so too). A script's own output
/// cannot open such a tag: the harness escapes its `<`.
fn ended_scripts(text: &str) -> impl Iterator<Item = &str> {
    text.split("<event ").skip(1).filter_map(|e| e.split_once('>')).filter(|(head, _)| head.contains("kind=\"repl-eval\""))
        .filter_map(|(head, _)| head.split_once(" eval=\"")?.1.split('"').next())
}

/// THE CALLS STILL RUNNING at the end of `records`, oldest first: a call with no answer, and a code-mode script
/// that was dispatched and whose end no event told yet. `Poll` only waits, so it is never named. An event counts
/// from a `Poll` or script tool's result and from the harness's `poll_events` record, never from other text.
fn running_calls(records: &[&Value]) -> Vec<String> {
    let mut names: BTreeMap<&str, &str> = BTreeMap::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    // (the call's id, its script's number once dispatched, what it does)
    let mut open: Vec<(&str, Option<String>, String)> = Vec::new();
    for record in records {
        let envelopes = record.pointer("/attachment/envelopes").and_then(Value::as_array);
        for text in envelopes.into_iter().flatten().filter_map(Value::as_str) {
            for n in ended_scripts(text) { open.retain(|c| c.1.as_deref() != Some(n)); }
        }
        for block in blocks(record) {
            let word = |key: &str| block.get(key).and_then(Value::as_str);
            match (word("type"), word("id"), word("tool_use_id")) {
                (Some("tool_use"), Some(id), _) if !names.contains_key(id) => {
                    let name = word("name").unwrap_or_default();
                    names.insert(id, name);
                    if name != "Poll" { open.push((id, None, act(block))); }
                }
                (Some("tool_result"), _, Some(id)) if seen.insert(id) => {
                    let name = names.get(id).copied().unwrap_or_default();
                    let (script, text) = (SCRIPT_TOOLS.contains(&name), answer(block));
                    let number = text.strip_prefix("(dispatched #").filter(|_| script).and_then(|s| s.split_once(')')).map(|(n, _)| n.to_owned());
                    match number {
                        Some(number) => for c in open.iter_mut().filter(|c| c.0 == id) { c.1 = Some(number.clone()); },
                        None => open.retain(|c| c.0 != id),
                    }
                    if script || name == "Poll" {
                        for n in ended_scripts(&text) { open.retain(|c| c.1.as_deref() != Some(n)); }
                    }
                }
                _ => {}
            }
        }
    }
    open.into_iter().map(|c| c.2).collect()
}

fn helper_with_detail(parts: &[PathBuf], id: &str, meta: &Value, detail: Detail, pre_tail: Option<&TailDigest>) -> Helper {
    let word = |key: &str| meta.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    if detail == Detail::Summary {
        return Helper {
            id: id.to_owned(),
            what: word("description").unwrap_or_else(|| "a helper".to_owned()),
            kind: word("agentType").unwrap_or_else(|| "general-purpose".to_owned()),
            model: word("model").unwrap_or_default(),
            parent: word("parentAgentId"),
            brief: String::new(),
            folder: None,
            lane: None,
            last_act: None,
            calls: Vec::new(),
            job: None,
            jobs: Vec::new(),
            note: None,
            told_at: None,
            runs: Runs::Working,
            fate: Fate::Running,
        };
    }
    let brief = parts.first().and_then(|p| head_digest(p).ok()).map(|d| d.brief).unwrap_or_default();
    let tail_mode = if detail == Detail::Full { TailMode::Full } else { TailMode::Brief };
    let tail = if parts.len() == 1 {
        pre_tail
            .filter(|d| d.mode >= tail_mode)
            .and_then(|d| d.helper.clone())
            .or_else(|| tail_digest(&parts[0], tail_mode).ok().and_then(|d| d.helper))
            .unwrap_or(HelperTailDigest {
                calls: Vec::new(), last_act: None, cwd: None, call_paths: Vec::new(), job: None, note: None,
            })
    } else {
        // A part that does not read is named by whoever asked (`unread`), and [`first_turn`] then says so to the helper.
        let initial = if detail == Detail::Full { CALLS_BYTES } else { TAIL_INITIAL_BYTES };
        let require_spoke = detail != Detail::Full;
        let last: Vec<Value> = parts.iter().filter_map(|p| last_records_from(p, initial, require_spoke).ok()).flatten().collect();
        summarize_helper_tail(&last, detail == Detail::Full)
    };
    let home = tail.cwd.as_deref().and_then(worktree);
    // Where it works: its own isolated tree, else the last tree its calls name that is not the seat's own.
    let own = word("worktreePath").and_then(|p| worktree(&p)).or_else(|| {
        tail.call_paths.iter().find_map(|p| worktree(p).filter(|w| home.as_ref().is_none_or(|h| h.0 != w.0)))
    }).or(home);
    Helper {
        id: id.to_owned(),
        what: word("description").unwrap_or_else(|| "a helper".to_owned()),
        kind: word("agentType").unwrap_or_else(|| "general-purpose".to_owned()),
        model: word("model").unwrap_or_default(),
        parent: word("parentAgentId"),
        brief,
        folder: own.as_ref().map(|(root, _)| root.clone()).or(tail.cwd),
        lane: own.and_then(|(_, lane)| lane),
        last_act: tail.last_act,
        calls: tail.calls,
        job: tail.job,
        jobs: Vec::new(),
        note: tail.note,
        told_at: None,
        runs: Runs::Working,
        fate: Fate::Running,
    }
}

/// The census reader `helperdoor::living_with` asks for each Claude `subagents/` folder (`fleetd_planner::census`).
pub type SubagentCensus = crate::atrest::ClaudeHelperRows;

/// THE ONE READER of the helpers of a session that have not ended. It answers two questions, by `census`:
/// - WHO RUNS NOW, of a live process: `census.rs` gives each folder's subagent verdicts (ordinary transcripts, Workflow
///   children, background-shell holders, `end_turn`, `<task-notification>`, interrupts), named from `agent-<id>.meta.json`;
///   any folder, transcript or meta file that does not read is UNKNOWN.
/// - WHO WAS CUT, of a process that is gone or about to be ([`ending`]; None): Claude Code's files alone, as a verdict made
///   from live processes calls everyone who waited for a shell ended.
pub fn living(dirs: &[PathBuf], since: f64, census: Option<&SubagentCensus>) -> Reading {
    living_with_detail(dirs, since, census, Detail::Full, &StopSettings::default())
}

/// Like [`living`], for callers that only need who runs (`id`, `what`, `kind`, `model`, `parent`, `runs`, `fate`)
/// and `unread`: never reads `brief`, `worktree()`, or `CALLS_BYTES` (8 MiB).
pub fn living_summary(dirs: &[PathBuf], since: f64, census: Option<&SubagentCensus>) -> Reading {
    living_with_detail(dirs, since, census, Detail::Summary, &StopSettings::default())
}

/// Like [`living`], for callers that need `brief`, `folder`, and `lane` without open `calls` (`CALLS_BYTES` = 8 MiB).
#[cfg(test)]
pub fn living_brief(dirs: &[PathBuf], since: f64, census: Option<&SubagentCensus>) -> Reading {
    living_with_detail(dirs, since, census, Detail::Brief, &StopSettings::default())
}

/// Like [`living_brief`], using explicit `subagent_cap.*` stop settings (`stop_statuses`, `waiting_marker`,
/// `interrupt_marker`, `notify_window_bytes`, `tail_bytes`, `count_budget_s`) when `census` is `None`.
pub fn living_brief_with(
    dirs: &[PathBuf],
    since: f64,
    census: Option<&SubagentCensus>,
    stop: &StopSettings,
) -> Reading {
    living_with_detail(dirs, since, census, Detail::Brief, stop)
}

fn living_with_detail(
    dirs: &[PathBuf],
    since: f64,
    census: Option<&SubagentCensus>,
    detail: Detail,
    stop: &StopSettings,
) -> Reading {
    fleetd_bones::clock::note_spent("helper_living", || living_with_detail_read(dirs, since, census, detail, stop))
}

fn living_with_detail_read(
    dirs: &[PathBuf],
    since: f64,
    census: Option<&SubagentCensus>,
    detail: Detail,
    stop: &StopSettings,
) -> Reading {
    let deadline = Some(budget_deadline(Instant::now(), stop.count_budget_s));
    let mut seen = BTreeSet::new();
    let mut found = Reading::default();
    for dir in dirs {
        let Some(reader) = census else {
            for (id, meta) in metas(dir, &mut found.unread) {
                if !seen.insert(id.clone()) || meta_finished_settled(dir, &id, meta.as_ref(), stop, deadline) { continue; }
                collect_meta_helper(dirs, dir, since, id, meta, None, detail, stop, deadline, &mut found);
            }
            continue;
        };
        let mut verdicts: std::collections::BTreeMap<String, (PathBuf, HelperVerdict)> = std::collections::BTreeMap::new();
        match reader(dir) {
            Ok(rows) => {
                for (id, path, running) in rows {
                    verdicts.insert(id, (path, running));
                }
            }
            Err(why) => {
                found.unread.push(format!("{} ({why})", dir.display()));
                continue;
            }
        }
        let mut dir_metas: std::collections::BTreeMap<String, Option<Value>> = std::collections::BTreeMap::new();
        for (id, meta) in metas(dir, &mut found.unread) {
            dir_metas.insert(id, meta);
        }
        for (id, (path, verdict)) in &verdicts {
            if !seen.insert(id.clone()) { continue; }
            if matches!(verdict, HelperVerdict::Ended) && !matches!(dir_metas.get(id), Some(None)) {
                continue;
            }
            let file = dir.join(format!("agent-{id}.meta.json"));
            match verdict {
                // One not written since this process began is an earlier process's, whatever it holds.
                HelperVerdict::Unread if modified(path).is_some_and(|at| at < since) => {}
                HelperVerdict::Unread => {
                    if never_began(&parts(dirs, id)) { continue; }
                    found.unread.push(format!("the transcript of {id} did not read"));
                }
                HelperVerdict::Ended => {
                    if never_began(&parts(dirs, id)) { continue; }
                    // Census proved it ended; a torn meta file for a recent helper is still unread (fail closed).
                    if matches!(dir_metas.get(id), Some(None)) {
                        let at = tail_digest(path, TailMode::Basic).ok().and_then(|d| d.latest_epoch);
                        if !at.is_some_and(|at| at < since) {
                            found.unread.push(file.display().to_string());
                        }
                    }
                }
                HelperVerdict::Runs(runs) => {
                    let raw_parts = parts(dirs, id);
                    let parts_vec = if raw_parts.is_empty() { vec![path.clone()] } else { raw_parts.clone() };
                    let tail_mode = if detail == Detail::Brief && parts_vec.len() == 1 { TailMode::Brief } else { TailMode::Basic };
                    let tails = match parts_vec.iter().map(|p| tail_digest(p, tail_mode)).collect::<io::Result<Vec<_>>>() {
                        Ok(all) => all,
                        Err(why) => { found.unread.push(format!("the transcript of {id} ({why})")); continue }
                    };
                    if !raw_parts.is_empty() && never_began_with(&raw_parts, &tails) { continue; }
                    let written = tails.iter().filter_map(|d| d.latest_epoch).reduce(f64::max);
                    let at = written.or_else(|| modified(&file).or_else(|| modified(path)));
                    // An earlier process's, and counted then.
                    if at.is_some_and(|at| at < since) { continue; }
                    let single_tail = (parts_vec.len() == 1).then(|| tails.into_iter().next()).flatten();
                    let named = |meta: &Value| Helper { runs: *runs, ..helper_with_detail(&parts_vec, id, meta, detail, single_tail.as_ref()) };
                    match dir_metas.get(id) {
                        Some(Some(meta)) => found.helpers.push(named(meta)),
                        Some(None) => found.unread.push(file.display().to_string()),
                        None => {
                            let side_meta = path.with_extension("meta.json");
                            let meta_val = match fleetd_infra::filecache::read_bounded(&side_meta, 1 << 20) {
                                Err(why) if why.kind() == io::ErrorKind::NotFound => Some(json!({})),
                                read => read.ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()),
                            };
                            match meta_val {
                                Some(meta) => found.helpers.push(named(&meta)),
                                None => found.unread.push(side_meta.display().to_string()),
                            }
                        }
                    }
                }
            }
        }
        // Handle metas not present in `verdicts`: torn metas, brand-new helpers whose .jsonl has not appeared yet,
        // or folded/copied sessions whose transcript stands in another session folder. An unfinished one whose transcript
        // stands here without a verdict is UNKNOWN, never nobody, unless an earlier process wrote it.
        for (id, meta) in dir_metas {
            if !seen.insert(id.clone()) || meta.as_ref().is_some_and(finished) { continue; }
            let own_transcript = dir.join(format!("agent-{id}.jsonl"));
            if let Ok(st) = std::fs::symlink_metadata(&own_transcript) {
                if st.file_type().is_file() {
                    let at = tail_digest(&own_transcript, TailMode::Basic).ok().and_then(|d| d.latest_epoch);
                    if !at.is_some_and(|at| at < since) {
                        found.unread.push(match meta {
                            Some(_) => format!("the census gave no verdict on {id}"),
                            None => dir.join(format!("agent-{id}.meta.json")).display().to_string(),
                        });
                    }
                    continue;
                }
            }
            collect_meta_helper(dirs, dir, since, id, meta, Some(reader), detail, stop, deadline, &mut found);
        }
    }
    found
}

/// How long a transcript nothing was ever said in may rest before it is no helper.
const NEVER_BEGAN_S: f64 = 3600.0;

/// A FILE NOBODY WAS EVER BRIEFED IN IS NO HELPER. It holds records, none a turn of the user or the helper, and the
/// newest is old; a file not there yet or not read is not judged by this.
fn never_began(parts: &[PathBuf]) -> bool {
    let Ok(tails) = parts.iter().map(|p| tail_digest(p, TailMode::Basic)).collect::<io::Result<Vec<_>>>() else { return false };
    never_began_with(parts, &tails)
}

fn never_began_with(parts: &[PathBuf], tails: &[TailDigest]) -> bool {
    if tails.iter().any(|t| t.spoke) { return false; }
    let newest = tails.iter().filter_map(|t| t.latest_epoch).reduce(f64::max);
    if !newest.is_some_and(|at| crate::record::now_epoch() - at > NEVER_BEGAN_S) { return false; }
    for part in parts {
        let Ok(head) = head_digest(part) else { return false };
        if head.spoke { return false; }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn collect_meta_helper(
    dirs: &[PathBuf],
    dir: &Path,
    since: f64,
    id: String,
    meta: Option<Value>,
    reader: Option<&SubagentCensus>,
    detail: Detail,
    stop: &StopSettings,
    deadline: Option<Instant>,
    found: &mut Reading,
) {
    let parts_vec = parts(dirs, &id);
    let tail_mode = if detail == Detail::Brief && parts_vec.len() == 1 { TailMode::Brief } else { TailMode::Basic };
    let tails = parts_vec
        .iter()
        .map(|p| tail_digest_sized(p, tail_mode, stop.tail_bytes))
        .collect::<io::Result<Vec<_>>>();
    if let Ok(all) = &tails {
        if never_began_with(&parts_vec, all) { return; }
    }
    let mut runs = Runs::Working;
    if let (Some(reader), Some(other_dir)) = (reader, parts_vec.last().and_then(|p| p.parent()).filter(|p| *p != dir)) {
        if let Ok(other_rows) = reader(other_dir) {
            if let Some((_, _, verdict)) = other_rows.into_iter().find(|(oid, _, _)| oid == &id) {
                match verdict {
                    HelperVerdict::Ended => return,
                    HelperVerdict::Unread => { found.unread.push(format!("the transcript of {id} did not read")); return }
                    HelperVerdict::Runs(how) => runs = how,
                }
            }
        }
    }
    let file = dir.join(format!("agent-{id}.meta.json"));
    let all = match tails {
        Ok(all) => all,
        Err(why) => { found.unread.push(format!("the transcript of {id} ({why})")); return }
    };
    let written = all.iter().filter_map(|d| d.latest_epoch).reduce(f64::max);
    let at = written.or_else(|| modified(&file));
    if at.is_some_and(|at| at < since) { return; }
    // Unified no-census verdict shared with `claude_helper_running_with`: checks interrupt_marker, tool-free
    // end_turn/stop_sequence (with incremental open background-command tracking via BgStartStore), and parent stops.
    match direct_helper_liveness(dirs, &id, &parts_vec, &all, stop, deadline) {
        DirectLiveness::Ended => return,
        DirectLiveness::Unread => { found.unread.push(format!("the transcript of {id} did not read")); return }
        DirectLiveness::Running | DirectLiveness::TimedOut => {}
    }
    let single_tail = (parts_vec.len() == 1).then(|| all.into_iter().next()).flatten();
    match meta {
        Some(meta) => found.helpers.push(Helper { runs, ..helper_with_detail(&parts_vec, &id, &meta, detail, single_tail.as_ref()) }),
        None => found.unread.push(file.display().to_string()),
    }
}

/// What one look found: the helpers known to run, and what did not read and so may hide one more.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading { pub helpers: Vec<Helper>, pub unread: Vec<String> }

impl Reading {
    /// Why it cannot say who runs, in the words every reader of a seat's background work holds on (crate::relaunchqueue).
    pub fn unknown(&self) -> Option<String> { unknown(&self.unread) }
    /// Every file read and none names a helper that runs.
    pub fn idle(&self) -> bool { self.helpers.is_empty() && self.unread.is_empty() }
}

fn modified(path: &Path) -> Option<f64> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

/// The helpers that are counted here and not on the board, in words; empty when there is none.
pub fn silent(helpers: &[Helper]) -> String {
    let quiet: Vec<String> = helpers.iter().filter(|h| h.fate == Fate::Running && h.runs == Runs::Silent).map(|h| format!("{} ({})", h.what, h.id)).collect();
    if quiet.is_empty() { String::new() } else { format!(", {} of them silent for longer than the board looks back (subagent_cap.live_max_age_s), so not counted there: {}", quiet.len(), quiet.join(", ")) }
}

fn unknown(unread: &[String]) -> Option<String> {
    (!unread.is_empty()).then(|| format!("{}: its helpers' files did not read: {}", crate::relaunchqueue::UNKNOWN, crate::pytext::clip(&unread.join("; "), 400)))
}

/// The helper's transcript, oldest part first: after a fold in place it stands in two ([`carry`]). A part that
/// cannot be looked at is named, so that reading it says why. A session made from another one can hold a helper's
/// meta alone: then it is the newest copy under the project's other sessions. Each is named as a plain file, also
/// one a cold-file cleaner has packed: every read here opens it by [`open_own`].
fn split_id(id: &str) -> (Option<&str>, &str) {
    id.split_once('/').map_or((None, id), |(flow, child)| (Some(flow), child))
}

fn helper_folder(dir: &Path, flow: Option<&str>) -> PathBuf {
    flow.map_or_else(|| dir.to_path_buf(), |flow| dir.join("workflows").join(flow))
}

fn parts(dirs: &[PathBuf], id: &str) -> Vec<PathBuf> {
    let (flow, child) = split_id(id);
    let (own, leaf) = (format!("agent-{child}"), format!("agent-{child}.jsonl"));
    let held = |dir: &Path| in_folder(dir, &own).is_some();
    let here: Vec<PathBuf> = dirs.iter().rev().map(|dir| helper_folder(dir, flow))
        .filter(|dir| dir.join(&leaf).try_exists().unwrap_or(true) || held(dir))
        .map(|dir| dir.join(&leaf)).collect();
    if !here.is_empty() { return here; }
    let project = dirs.first().and_then(|own| own.parent()?.parent());
    let others = project.and_then(|p| std::fs::read_dir(p).ok()).into_iter().flatten().flatten().map(|e| e.path());
    let a_session = |folder: &PathBuf| folder.parent().zip(folder.file_name().and_then(|n| n.to_str())).is_some_and(|(project, name)| in_folder(project, name).is_some());
    others.filter(a_session).map(|session| helper_folder(&session.join("subagents"), flow)).filter(|dir| held(dir)).map(|dir| dir.join(&leaf)).max_by(|a, b| wrote(a).ok().flatten().unwrap_or(0.0).total_cmp(&wrote(b).ok().flatten().unwrap_or(0.0))).into_iter().collect()
}

/// Whether a helper cut by the stop at `stop` is still to be continued. It is let go when its transcript took a
/// record since: it was answered, and it either ended or runs now, where [`living`] finds it. It is let go too when
/// neither the present conversation nor the one the process left in place holds a file of it, where a message to
/// its id finds no transcript. A folder or transcript that does not read lets nothing go.
fn owed(dirs: &[PathBuf], id: &str, stop: f64) -> bool {
    let (flow, child) = split_id(id);
    let here = |dir: &PathBuf| {
        let dir = helper_folder(dir, flow);
        in_folder(&dir, &format!("agent-{child}")).is_some() || dir.join(format!("agent-{child}.meta.json")).try_exists().unwrap_or(true)
    };
    (dirs.is_empty() || dirs.iter().any(here)) && !parts(dirs, id).iter().any(|part| wrote(part).ok().flatten().is_some_and(|at| at > stop))
}

/// The text the harness writes as the last user record of a helper that was stopped, where the subagent census reads it too
/// (fleetd-planner census.rs, `subagent_cap.interrupt_marker`). The end of its process writes none (scripts/helper-resume-toy).
pub const INTERRUPTED: &str = "[Request interrupted by user";

fn interrupted_digests(parts: &[TailDigest], marker: &str) -> bool {
    parts.iter().rev().find_map(|d| d.interrupted(marker)) == Some(true)
}

fn last_spoke_ended_digests(parts: &[TailDigest]) -> Option<bool> {
    parts.iter().rev().find(|d| d.spoke).and_then(|d| d.last_spoke_ended)
}

fn meta_finished_settled(dir: &Path, id: &str, meta: Option<&Value>, stop: &StopSettings, deadline: Option<Instant>) -> bool {
    if !meta.is_some_and(finished) {
        return false;
    }
    let meta_path = dir.join(format!("agent-{id}.meta.json"));
    let transcript = dir.join(format!("agent-{id}.jsonl"));
    meta_finished_at(&meta_path, &transcript)
        && !modified(&transcript).is_some_and(|at| paused_for_own_work(dir, id, at, stop, deadline))
}

/// Is the parent's newest word on helper `id`, last written at `at`, that it only paused for work of its own?
/// Claude Code writes `finished: true` at a pause as at an end, so the flag alone freed the row of one that goes on
/// when its background command ends. Bounded by `subagent_cap.live_max_age_s`: a pause whose process died is told
/// by nobody. A search out of time says no, and the flag is believed.
pub fn paused_for_own_work(dir: &Path, id: &str, at: f64, stop: &StopSettings, deadline: Option<Instant>) -> bool {
    paused_for_own_work_at(dir, id, at, crate::record::now_epoch(), stop, deadline)
}

/// Like [`paused_for_own_work`] at an explicit clock `now` (shared by `fleetd-planner::census::is_running_until`).
pub fn paused_for_own_work_at(
    dir: &Path,
    id: &str,
    at: f64,
    now: f64,
    stop: &StopSettings,
    deadline: Option<Instant>,
) -> bool {
    if stop.waiting_marker.is_empty() || now - at >= stop.live_max_age_s {
        return false;
    }
    match parent_stopped_at_with(dir, &pause_key(id), at - PAUSE_NOTE_SLACK_S, stop, deadline) {
        StopLookup::Stopped(Some(paused), _) => {
            matches!(parent_stopped_at_with(dir, id, paused, stop, deadline), StopLookup::NotStopped)
        }
        _ => false,
    }
}

fn meta_finished_at(meta_path: &Path, transcript: &Path) -> bool {
    let own_mtime = modified(transcript);
    let meta_mtime = modified(meta_path);
    own_mtime.zip(meta_mtime).is_none_or(|(o, m)| o <= m + META_FINISH_SLACK_S)
}

/// Default `<status>` words on a `<task-notification>` that prove a subagent stopped.
pub const DEFAULT_STOP_STATUSES: [&str; 4] = ["completed", "failed", "killed", "stopped"];
/// Default `<note>` substring meaning the agent only paused for its own background work.
pub const DEFAULT_WAITING_MARKER: &str = "background work of its own still running";
/// Default trailing bytes read from a child transcript.
pub const DEFAULT_TAIL_BYTES: u64 = 65_536;
/// Default max trailing bytes of the parent transcript searched for stop envelopes.
pub const DEFAULT_NOTIFY_WINDOW_BYTES: u64 = 67_108_864;
/// Default deadline budget in seconds for parent stop scans (`subagent_cap.count_budget_s`, the spawn door's budget).
pub const DEFAULT_STOP_BUDGET_S: f64 = 0.7;
/// Default `subagent_cap.live_max_age_s`.
pub const DEFAULT_LIVE_MAX_AGE_S: f64 = 14_400.0;
/// How far before a paused helper's last write its pause note may stand.
const PAUSE_NOTE_SLACK_S: f64 = 60.0;

const PARENT_STOP_CACHE_CAP: usize = 256;
const PARENT_STOP_MAX_ENTRIES: usize = 4096;
const PARENT_STOP_COLD_CHUNK: u64 = 256 << 10;
const PARENT_STOP_APPEND_CHUNK: u64 = 1 << 20;
const PARENT_STOP_WINDOW: u64 = 64 << 20;
const PARENT_STOP_PROOF: u64 = 64;
const PARENT_STOP_TS_MARGIN_S: f64 = 120.0;
const LINE_ALIGN_CHUNK: u64 = 4096;
const TS_SAMPLE_MAX: usize = 16;
const META_FINISH_SLACK_S: f64 = 2.0;

/// Stop-reading settings matching `subagent_cap.*` (formerly read only by `fleetd_planner::census::Knobs`).
#[derive(Clone, Debug, PartialEq)]
pub struct StopSettings {
    /// `<status>` words on a `<task-notification>` that prove a subagent stopped.
    pub stop_statuses: Vec<String>,
    /// `<note>` substring meaning the agent only paused for its own background work (empty = off).
    pub waiting_marker: String,
    /// `subagent_cap.interrupt_marker`: leading text of an interrupted child's last `user` record (empty = off).
    pub interrupt_marker: String,
    /// Max trailing bytes of the parent transcript searched for stop envelopes.
    pub notify_window_bytes: u64,
    /// Trailing bytes read from a child transcript to judge liveness / parked background shells.
    pub tail_bytes: u64,
    /// `subagent_cap.count_budget_s`: deadline budget in seconds for parent stop scans (default 0.7 s, the spawn door's budget).
    pub count_budget_s: f64,
    /// `subagent_cap.live_max_age_s`: a helper paused over its own work and silent for this long holds no longer.
    pub live_max_age_s: f64,
}

impl Default for StopSettings {
    fn default() -> Self {
        Self {
            stop_statuses: DEFAULT_STOP_STATUSES.iter().map(|s| (*s).to_owned()).collect(),
            waiting_marker: DEFAULT_WAITING_MARKER.to_owned(),
            interrupt_marker: INTERRUPTED.to_owned(),
            notify_window_bytes: PARENT_STOP_WINDOW,
            tail_bytes: DEFAULT_TAIL_BYTES,
            count_budget_s: DEFAULT_STOP_BUDGET_S,
            live_max_age_s: DEFAULT_LIVE_MAX_AGE_S,
        }
    }
}

/// Convert a budget in seconds into a monotonic [`Instant`] deadline (clamped to `0..=3600` s; non-finite -> immediate).
pub fn budget_deadline(start: Instant, budget_s: f64) -> Instant {
    let secs = if budget_s.is_finite() { budget_s.clamp(0.0, 3600.0) } else { 0.0 };
    start
        .checked_add(fleetd_infra::time::safe_duration_secs(secs))
        .unwrap_or(start)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else { return true };
    let mut off = 0;
    while off + needle.len() <= haystack.len() {
        let Some(rel) = haystack[off..].iter().position(|&b| b == first) else { return false };
        let at = off + rel;
        if at + needle.len() > haystack.len() {
            return false;
        }
        if &haystack[at + 1..at + needle.len()] == rest {
            return true;
        }
        off = at + 1;
    }
    false
}

/// Fast byte prefilter for a parent transcript line before JSON decoding: skips >99% of unrelated records.
pub fn line_may_hold_parent_stop(line: &[u8], has_pending_task_stops: bool) -> bool {
    contains_subslice(line, b"<task-id>")
        || contains_subslice(line, b"\"TaskStop\"")
        || (contains_subslice(line, b"\"toolUseResult\"")
            && (contains_subslice(line, b"\"task_id\"") || contains_subslice(line, b"\"shell_id\"")))
        || (has_pending_task_stops && contains_subslice(line, b"\"tool_result\""))
}

/// Record any `TaskStop` `tool_use` calls (`tool_use_id -> task_id`) on an assistant record so a matching non-error
/// `tool_result` without `toolUseResult` still proves the stop.
pub fn record_task_stop_calls(rec: &Value, calls: &mut HashMap<String, String>) {
    if rec.get("type").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    for block in blocks(rec) {
        if block.get("type").and_then(Value::as_str) != Some("tool_use")
            || block.get("name").and_then(Value::as_str) != Some("TaskStop")
        {
            continue;
        }
        let Some(call_id) = block.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let Some(tid) = block
            .get("input")
            .and_then(|i| i.get("task_id").or_else(|| i.get("shell_id")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !calls.contains_key(call_id) && calls.len() >= PARENT_STOP_MAX_ENTRIES {
            if let Some(oldest) = calls.keys().next().cloned() {
                calls.remove(&oldest);
            }
        }
        calls.insert(call_id.to_owned(), tid.to_owned());
    }
}

/// Whether `s` is a valid Claude Code background shell / task id (ASCII alphanumeric, `_`, `-`).
pub fn is_shell_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// The background shell id a legacy envelope names: `Command running in background with ID: X.` or `Command did not
/// complete within its Ns timeout and was moved to the background (ID: X).`, optionally `Output is being written to: ...`.
pub fn bg_start(body: &str) -> Option<String> {
    let rest = body.strip_prefix("Command ")?;
    let (id, after) = if let Some(r) = rest.strip_prefix("running in background with ID: ") {
        let end = r.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(r.len());
        (&r[..end], r[end..].strip_prefix('.')?)
    } else {
        let r = rest.strip_prefix("did not complete within its ")?;
        let digits = r.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(r.len());
        let num = &r[..digits];
        let ok_num = !num.is_empty()
            && num.split('.').count() <= 2
            && num.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        if !ok_num {
            return None;
        }
        let r = r[digits..].strip_prefix("s timeout and was moved to the background (ID: ")?;
        let end = r.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(r.len());
        (&r[..end], r[end..].strip_prefix(").")?)
    };
    if !is_shell_id(id) {
        return None;
    }
    let tail_ok = after.is_empty()
        || after
            .strip_prefix(" Output is being written to: ")
            .is_some_and(|p| !p.is_empty() && !p.contains(['\r', '\n']));
    tail_ok.then(|| id.to_owned())
}

pub fn background_starts(rec: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if rec.get("type").and_then(Value::as_str) != Some("user") {
        return out;
    }
    let results: Vec<&Value> = blocks(rec)
        .into_iter()
        .filter(|x| x.get("type").and_then(Value::as_str) == Some("tool_result"))
        .collect();
    if results.is_empty() {
        return out;
    }
    if let Some(result) = rec.get("toolUseResult") {
        if let Some(id) = result.get("backgroundTaskId").and_then(Value::as_str).filter(|s| is_shell_id(s)) {
            out.insert(id.to_owned());
        }
        return out;
    }
    for r in results {
        if let Some(id) = r.get("content").and_then(Value::as_str).and_then(bg_start) {
            out.insert(id);
        }
    }
    out
}

/// Every `<task-id>X</task-id>` in `text` (X of word characters, `/` and `-`).
pub fn task_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("<task-id>") {
        rest = &rest[at + 9..];
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '/' || c == '-')).unwrap_or(rest.len());
        if end > 0 && rest[end..].starts_with("</task-id>") {
            out.push(rest[..end].to_owned());
        }
    }
    out
}

fn xml_first_tag<'a>(text: &'a str, tag: &str, word: bool) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut rest = text;
    while let Some(at) = rest.find(&open) {
        let body = &rest[at + open.len()..];
        let end = body.find(&close)?;
        let inner = &body[..end];
        if !word || (!inner.is_empty() && inner.chars().all(|c| c.is_alphanumeric() || c == '_')) {
            return Some(inner);
        }
        rest = body;
    }
    None
}

/// The stop index's key for "`id` only paused for work of its own". No id holds a `:` ([`task_ids`]), so none is met by chance.
fn pause_key(id: &str) -> String {
    format!("paused:{id}")
}

/// THE ONE parent-transcript stop proof parser (shared by `helperdoor` and `fleetd-planner::census`):
/// returns subagent IDs proven stopped by `rec`, either by a harness `<task-notification>` (in `user`,
/// `queue-operation`, or `attachment.queued_command`) with a status in `stop_statuses` and without `waiting_marker`,
/// or by a successful (non-`is_error`) `TaskStop` tool result (`toolUseResult.task_id` or paired `TaskStop` call).
/// A notification WITH `waiting_marker` proves a pause, not a stop: its ids come back under [`pause_key`].
pub fn parent_stop_ids(
    rec: &Value,
    stop_statuses: &[String],
    waiting_marker: &str,
    task_stop_calls: &HashMap<String, String>,
) -> Vec<String> {
    let kind = rec.get("type").and_then(Value::as_str);
    let mut out = Vec::new();
    let note_body = match kind {
        Some("queue-operation") => rec.get("content"),
        Some("user") => rec.get("message").and_then(|m| m.get("content")),
        Some("attachment")
            if rec.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command") =>
        {
            rec.pointer("/attachment/prompt")
        }
        _ => None,
    };
    let note_str = match note_body {
        Some(Value::Array(arr)) => arr
            .iter()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str),
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    };
    if let Some(body) = note_str.filter(|s| s.trim_start().starts_with("<task-notification>")) {
        let head = body.split("<result>").next().unwrap_or_default();
        let waiting = !waiting_marker.is_empty()
            && (xml_first_tag(head, "note", false).is_some_and(|n| n.contains(waiting_marker))
                || xml_first_tag(head, "summary", false)
                    .is_some_and(|s| s.contains("waiting on its own background")));
        if let Some(status) = xml_first_tag(head, "status", true) {
            if stop_statuses.iter().any(|s| s == status) {
                let ids = task_ids(head).into_iter();
                if waiting {
                    out.extend(ids.map(|id| pause_key(&id)));
                } else {
                    out.extend(ids);
                }
            }
        }
    }
    if kind == Some("user") {
        let mut any_error = false;
        for block in blocks(rec) {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            if block.get("is_error").and_then(Value::as_bool) == Some(true) {
                any_error = true;
                continue;
            }
            if let Some(tid) = block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .and_then(|cid| task_stop_calls.get(cid))
            {
                let text = answer(block);
                let trimmed = text.trim_start();
                let refused = trimmed.starts_with("Permission denied")
                    || trimmed.starts_with("Error")
                    || trimmed.starts_with("No task found");
                if !refused && !out.iter().any(|existing| existing == tid) {
                    out.push(tid.clone());
                }
            }
        }
        if !any_error {
            if let Some(tur) = rec.get("toolUseResult").and_then(Value::as_object) {
                let tid = tur
                    .get("task_id")
                    .or_else(|| tur.get("shell_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let ok_shape = tur
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.contains("Successfully stopped"))
                    || tur
                        .get("task_type")
                        .and_then(Value::as_str)
                        .is_some_and(|t| !t.is_empty());
                if let Some(tid) = tid.filter(|_| ok_shape) {
                    if !out.iter().any(|existing| existing == tid) {
                        out.push(tid.to_owned());
                    }
                }
            }
        }
    }
    out
}

/// Read `[from, to)` from an open regular file, returning `None` on short read or I/O error.
pub fn read_at(f: &mut std::fs::File, from: u64, to: u64) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0u8; usize::try_from(to.saturating_sub(from)).ok()?];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// A slice of a file from the start of the line holding `from` to `to`, addressed in file offsets.
/// Shared by the parent stop index (`ParentStopStore`) and `fleetd_planner::census` shell-start follower.
pub struct Region {
    pub base: u64,
    pub bytes: Vec<u8>,
}

impl Region {
    pub fn load(f: &mut std::fs::File, from: u64, to: u64) -> Option<Region> {
        // Back to the start of the line holding `from`, so every record a search meets is whole. A cursor sits just past a
        // newline, and one byte proves it, never a page read back.
        let mut base = from;
        let at_line = base == 0 || read_at(f, base - 1, base)?.as_slice() == b"\n";
        while !at_line && base > 0 {
            let step = base.min(LINE_ALIGN_CHUNK);
            let chunk = read_at(f, base - step, base)?;
            if let Some(at) = chunk.iter().rposition(|&b| b == b'\n') {
                base = base - step + at as u64 + 1;
                break;
            }
            base -= step;
        }
        let bytes = read_at(f, base, to)?;
        Some(Region { base, bytes })
    }

    pub fn idx(&self, at: u64) -> usize {
        (at.saturating_sub(self.base) as usize).min(self.bytes.len())
    }

    pub fn rfind(&self, needle: &[u8], low: u64, end: u64) -> Option<u64> {
        let (lo, hi) = (self.idx(low), self.idx(end));
        if hi < lo + needle.len() {
            return None;
        }
        (lo..=hi - needle.len())
            .rev()
            .find(|&i| &self.bytes[i..i + needle.len()] == needle)
            .map(|i| self.base + i as u64)
    }

    pub fn slice(&self, a: u64, b: u64) -> &[u8] {
        &self.bytes[self.idx(a)..self.idx(b)]
    }
}

#[derive(serde::Deserialize)]
struct TsProbe<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    timestamp: Option<std::borrow::Cow<'a, str>>,
}

/// Upper-bound conversational wall-clock timestamp at the start of a scanned chunk: takes the maximum timestamp
/// across up to 16 non-attachment records near the chunk head, ignoring `attachment`/`progress`/
/// `file-history-snapshot`/`system` records whose timestamps can lag wall clock by minutes.
fn chunk_head_ts(bytes: &[u8]) -> Option<f64> {
    let mut max_ts: Option<f64> = None;
    let mut found = 0usize;
    for line in bytes.split(|&b| b == b'\n').take(64) {
        if line.is_empty() {
            continue;
        }
        let Ok(probe) = serde_json::from_slice::<TsProbe<'_>>(line) else {
            continue;
        };
        if matches!(
            probe.kind.as_deref(),
            Some("attachment" | "progress" | "file-history-snapshot" | "system")
        ) {
            continue;
        }
        let Some(ts_str) = probe.timestamp.as_deref() else {
            continue;
        };
        if let Some(ep) = fleetd_infra::time::UtcTimestamp::parse_iso_utc(ts_str).map(|t| t.as_unix_f64()) {
            max_ts = Some(max_ts.map_or(ep, |cur| cur.max(ep)));
            found += 1;
            if found >= TS_SAMPLE_MAX {
                break;
            }
        }
    }
    max_ts
}

/// Upper-bound conversational wall-clock timestamp near the end of a scanned chunk (mirror of [`chunk_head_ts`],
/// scanning backward from the chunk's tail). Used to verify that a transcript's JSON timestamps are calibrated to
/// filesystem `mtime` before pruning backward scans by timestamp.
fn chunk_tail_ts(bytes: &[u8]) -> Option<f64> {
    let mut max_ts: Option<f64> = None;
    let mut found = 0usize;
    for line in bytes.rsplit(|&b| b == b'\n').take(64) {
        if line.is_empty() {
            continue;
        }
        let Ok(probe) = serde_json::from_slice::<TsProbe<'_>>(line) else {
            continue;
        };
        if matches!(
            probe.kind.as_deref(),
            Some("attachment" | "progress" | "file-history-snapshot" | "system")
        ) {
            continue;
        }
        let Some(ts_str) = probe.timestamp.as_deref() else {
            continue;
        };
        if let Some(ep) = fleetd_infra::time::UtcTimestamp::parse_iso_utc(ts_str).map(|t| t.as_unix_f64()) {
            max_ts = Some(max_ts.map_or(ep, |cur| cur.max(ep)));
            found += 1;
            if found >= TS_SAMPLE_MAX {
                break;
            }
        }
    }
    max_ts
}

const BG_START_CACHE_CAP: usize = 512;
const BG_START_MAX_IDS: usize = 4096;
const BG_START_COLD_CHUNK: u64 = 256 << 10;
const BG_START_APPEND_CHUNK: u64 = 1 << 20;
const BG_START_PROOF: u64 = 64;
const BG_START_MARKS: [&[u8]; 3] = [
    b"backgroundTaskId",
    b"running in background with ID: ",
    b"moved to the background (ID: ",
];
const BG_NOTE_MARK: &[u8] = b"<task-notification>";

fn insert_bounded(set: &mut HashSet<String>, id: String) {
    if set.contains(&id) {
        return;
    }
    if set.len() >= BG_START_MAX_IDS {
        if let Some(oldest) = set.iter().next().cloned() {
            set.remove(&oldest);
        }
    }
    set.insert(id);
}

fn contains_subslice_at(haystack: &[u8], needle: &[u8], anchor: usize) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let anchor_byte = needle[anchor];
    let tail_len = needle.len() - anchor;
    let mut pos = anchor;
    while pos + tail_len <= haystack.len() {
        let Some(rel) = haystack[pos..=haystack.len() - tail_len]
            .iter()
            .position(|&b| b == anchor_byte)
        else {
            return false;
        };
        let at = pos + rel;
        let start = at - anchor;
        if &haystack[start..start + needle.len()] == needle {
            return true;
        }
        pos = at + 1;
    }
    false
}

/// Scan complete JSONL lines in `bytes` for background shell starts (`background_starts`) and `<task-notification>`
/// completions (`task_ids`).
fn scan_bg_bytes(bytes: &[u8], starts: &mut HashSet<String>, done: &mut HashSet<String>) {
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        // All three `BG_START_MARKS` contain `b"background"`; anchor on rare byte `b'k'` (index 3) so >99% of lines
        // skip the three separate `'b'`/`'r'`/`'m'` scans.
        if contains_subslice_at(line, b"background", 3)
            && BG_START_MARKS.iter().any(|m| contains_subslice(line, m))
        {
            if let Ok(rec) = serde_json::from_slice::<Value>(line) {
                for id in background_starts(&rec) {
                    insert_bounded(starts, id);
                }
            }
        }
        if contains_subslice(line, BG_NOTE_MARK) {
            if let Ok(text) = std::str::from_utf8(line) {
                for id in task_ids(text) {
                    insert_bounded(done, id);
                }
            }
        }
    }
}

fn meta_mtime_f64(st: &std::fs::Metadata) -> Option<f64> {
    st.modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

/// Outcome of querying [`BgStartStore::shell_started`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BgStartLookup {
    Found(bool),
    TimedOut,
    Unread,
}

/// Outcome of querying [`BgStartStore::open_bg_shells`] / [`open_bg_shells_with`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenBgLookup {
    Open(Vec<String>),
    TimedOut,
    Unread,
}

struct BgStartEntry {
    stamp: TranscriptStampKey,
    floor: u64,
    floor_ts: Option<f64>,
    cursor: u64,
    tail_complete: bool,
    proof: Vec<u8>,
    starts: HashSet<String>,
    done: HashSet<String>,
    tick: u64,
}

impl BgStartEntry {
    fn open_shells(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .starts
            .iter()
            .filter(|id| !self.done.contains(*id))
            .cloned()
            .collect();
        out.sort();
        out
    }
}

enum BgAdvance {
    Ready(PathBuf),
    TimedOut,
    Unread,
}

pub struct BgStartStore {
    cap: usize,
    tick: u64,
    entries: HashMap<PathBuf, BgStartEntry>,
}

impl Default for BgStartStore {
    fn default() -> Self {
        Self::new(BG_START_MAX_IDS)
    }
}

impl BgStartStore {
    fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), tick: 0, entries: HashMap::new() }
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn store_entry(&mut self, key: PathBuf, mut ix: BgStartEntry, max_entries: usize) {
        let bound = max_entries.max(1);
        while self.entries.len() >= bound && !self.entries.contains_key(&key) {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        ix.tick = self.tick;
        self.entries.insert(key.clone(), ix);
        while self.entries.len() > bound {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(k, _)| *k != &key)
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_and_scan(
        &mut self,
        path: &Path,
        window: u64,
        target_shell: Option<&str>,
        started: Option<f64>,
        slack_s: f64,
        max_entries: usize,
        deadline: Option<Instant>,
    ) -> BgAdvance {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return BgAdvance::TimedOut;
        }
        let Some((plain, stamp_key, settled)) = transcript_stamps(path) else {
            return BgAdvance::Unread;
        };

        // Packed .jsonl.zst fallback: stream/unpack once per settled stamp.
        if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
            if settled {
                let tick = self.tick.wrapping_add(1);
                let hit = self
                    .entries
                    .get_mut(&plain)
                    .filter(|e| e.tail_complete && e.stamp == stamp_key)
                    .is_some_and(|e| {
                        let covered = target_shell.is_some_and(|s| e.starts.contains(s))
                            || e.floor == 0
                            || started.zip(e.floor_ts).is_some_and(|(se, ft)| ft + slack_s < se);
                        if covered {
                            e.tick = tick;
                            true
                        } else {
                            false
                        }
                    });
                if hit {
                    self.tick = tick;
                    return BgAdvance::Ready(plain);
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return BgAdvance::TimedOut;
            }
            let Ok(mut f) = open_own(path) else { return BgAdvance::Unread };
            let Ok(st) = f.metadata() else { return BgAdvance::Unread };
            let end = st.len();
            let window_floor = end.saturating_sub(window);
            let (mut starts, mut done) = (HashSet::new(), HashSet::new());
            let mut floor = 0;
            let mut floor_ts = None;
            let mut cursor = 0;
            let mut timed_out = false;
            if end > 0 {
                let first_want = if started.is_some() || deadline.is_some() {
                    end.saturating_sub(BG_START_COLD_CHUNK).max(window_floor)
                } else {
                    window_floor
                };
                let Some(region) = Region::load(&mut f, first_want, end) else { return BgAdvance::Unread };
                let whole = region.rfind(b"\n", region.base, end).map_or(region.base, |at| at + 1);
                let slice = region.slice(region.base, whole);
                scan_bg_bytes(slice, &mut starts, &mut done);
                let calibrated = meta_mtime_f64(&st)
                    .zip(chunk_tail_ts(slice))
                    .is_some_and(|(mt, tt)| (mt - tt).abs() <= slack_s);
                floor = region.base;
                floor_ts = calibrated.then(|| chunk_head_ts(slice)).flatten();
                cursor = whole;
                let mut chunk_size = BG_START_COLD_CHUNK.saturating_mul(4);
                while floor > window_floor {
                    if target_shell.is_some_and(|s| starts.contains(s)) {
                        break;
                    }
                    if started.zip(floor_ts).is_some_and(|(se, ft)| ft + slack_s < se) {
                        break;
                    }
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        timed_out = true;
                        break;
                    }
                    let old_floor = floor;
                    let want = old_floor.saturating_sub(chunk_size).max(window_floor);
                    let Some(region) = Region::load(&mut f, want, old_floor) else { return BgAdvance::Unread };
                    scan_bg_bytes(&region.bytes, &mut starts, &mut done);
                    floor = region.base;
                    floor_ts = calibrated.then(|| chunk_head_ts(&region.bytes)).flatten();
                    if floor >= old_floor {
                        break;
                    }
                    chunk_size = chunk_size.saturating_mul(4);
                }
            }
            let found_target = target_shell.is_some_and(|s| starts.contains(s));
            self.store_entry(
                plain.clone(),
                BgStartEntry {
                    stamp: stamp_key,
                    floor,
                    floor_ts,
                    cursor,
                    tail_complete: !timed_out,
                    proof: Vec::new(),
                    starts,
                    done,
                    tick: 0,
                },
                max_entries,
            );
            return if timed_out && !found_target { BgAdvance::TimedOut } else { BgAdvance::Ready(plain) };
        }

        // Fast path: settled unchanged plain file whose cached floor already covers this query needs no open().
        if settled {
            let tick = self.tick.wrapping_add(1);
            let window_floor = stamp_key.0.map_or(0, |s| s.len.saturating_sub(window));
            let hit = self
                .entries
                .get_mut(&plain)
                .filter(|e| e.tail_complete && e.stamp == stamp_key)
                .is_some_and(|e| {
                    let covered = target_shell.is_some_and(|s| e.starts.contains(s))
                        || e.floor <= window_floor
                        || started.zip(e.floor_ts).is_some_and(|(se, ft)| ft + slack_s < se);
                    if covered {
                        e.tick = tick;
                        true
                    } else {
                        false
                    }
                });
            if hit {
                self.tick = tick;
                return BgAdvance::Ready(plain);
            }
        }

        if deadline.is_some_and(|d| Instant::now() >= d) {
            return BgAdvance::TimedOut;
        }
        let mut f = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(_) => return BgAdvance::Unread,
        };
        let Ok(st) = f.metadata() else { return BgAdvance::Unread };
        if !st.file_type().is_file() {
            return BgAdvance::Unread;
        }
        let fstamp = FileStamp::from_meta(&st);
        let end = st.len();
        let window_floor = end.saturating_sub(window);
        let cur_key = (Some(fstamp), stamp_key.1);

        let prev = self.entries.remove(&plain);
        let kept = prev.filter(|ix| {
            let same_ino = ix.stamp.0.is_some_and(|p| (p.dev, p.ino) == (fstamp.dev, fstamp.ino));
            let within_window = window == u64::MAX || end.saturating_sub(ix.cursor) <= window;
            same_ino
                && ix.cursor <= end
                && within_window
                && ((ix.stamp == cur_key && fstamp.settled())
                    || ((end > ix.stamp.0.map_or(0, |p| p.len) || ix.stamp == cur_key)
                        && read_at(&mut f, ix.cursor.saturating_sub(BG_START_PROOF), ix.cursor).as_deref()
                            == Some(ix.proof.as_slice())))
        });

        let mut timed_out = false;
        let mut ix = match kept {
            Some(mut ix) => {
                if ix.cursor < end {
                    let mut append_chunk = BG_START_APPEND_CHUNK;
                    ix.tail_complete = false;
                    while ix.cursor < end {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            timed_out = true;
                            break;
                        }
                        let chunk_end = end.min(ix.cursor.saturating_add(append_chunk));
                        let Some(region) = Region::load(&mut f, ix.cursor, chunk_end) else {
                            return BgAdvance::Unread;
                        };
                        let whole = region.rfind(b"\n", region.base, chunk_end).map_or(region.base, |at| at + 1);
                        if whole > ix.cursor {
                            scan_bg_bytes(region.slice(region.base, whole), &mut ix.starts, &mut ix.done);
                            ix.cursor = whole;
                            ix.proof = read_at(&mut f, whole.saturating_sub(BG_START_PROOF), whole).unwrap_or_default();
                            append_chunk = BG_START_APPEND_CHUNK;
                            if chunk_end == end {
                                ix.tail_complete = true;
                                break;
                            }
                        } else if chunk_end == end {
                            ix.tail_complete = true;
                            break;
                        } else {
                            append_chunk = append_chunk.saturating_mul(4);
                        }
                    }
                } else {
                    ix.tail_complete = true;
                }
                ix
            }
            None => {
                let (mut starts, mut done) = (HashSet::new(), HashSet::new());
                if end == 0 {
                    BgStartEntry {
                        stamp: cur_key,
                        floor: 0,
                        floor_ts: None,
                        cursor: 0,
                        tail_complete: true,
                        proof: Vec::new(),
                        starts,
                        done,
                        tick: 0,
                    }
                } else {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return BgAdvance::TimedOut;
                    }
                    let first_want = if started.is_some() || deadline.is_some() {
                        end.saturating_sub(BG_START_COLD_CHUNK).max(window_floor)
                    } else {
                        window_floor
                    };
                    let Some(region) = Region::load(&mut f, first_want, end) else {
                        return BgAdvance::Unread;
                    };
                    let whole = region.rfind(b"\n", region.base, end).map_or(region.base, |at| at + 1);
                    let slice = region.slice(region.base, whole);
                    scan_bg_bytes(slice, &mut starts, &mut done);
                    let calibrated = meta_mtime_f64(&st)
                        .zip(chunk_tail_ts(slice))
                        .is_some_and(|(mt, tt)| (mt - tt).abs() <= slack_s);
                    let floor_ts = calibrated.then(|| chunk_head_ts(slice)).flatten();
                    let proof = read_at(&mut f, whole.saturating_sub(BG_START_PROOF), whole).unwrap_or_default();
                    BgStartEntry {
                        stamp: cur_key,
                        floor: region.base,
                        floor_ts,
                        cursor: whole,
                        tail_complete: true,
                        proof,
                        starts,
                        done,
                        tick: 0,
                    }
                }
            }
        };

        let calibrated = ix.floor_ts.is_some();
        let mut chunk_size = BG_START_COLD_CHUNK.saturating_mul(4);
        while !timed_out && ix.floor > window_floor {
            if target_shell.is_some_and(|s| ix.starts.contains(s)) {
                break;
            }
            if started.zip(ix.floor_ts).is_some_and(|(se, ft)| ft + slack_s < se) {
                break;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                break;
            }
            let old_floor = ix.floor;
            let want = old_floor.saturating_sub(chunk_size).max(window_floor);
            let Some(region) = Region::load(&mut f, want, old_floor) else {
                return BgAdvance::Unread;
            };
            scan_bg_bytes(&region.bytes, &mut ix.starts, &mut ix.done);
            ix.floor = region.base;
            ix.floor_ts = calibrated.then(|| chunk_head_ts(&region.bytes)).flatten();
            if ix.floor >= old_floor {
                break;
            }
            chunk_size = chunk_size.saturating_mul(4);
        }

        let found_target = target_shell.is_some_and(|s| ix.starts.contains(s));
        ix.stamp = cur_key;
        self.store_entry(plain.clone(), ix, max_entries);
        if timed_out && !found_target {
            BgAdvance::TimedOut
        } else {
            BgAdvance::Ready(plain)
        }
    }

    /// Did `path` start background shell `shell` within `window` bytes (optionally pruned backward by `started`
    /// epoch within `slack_s`), respecting `max_entries` and `deadline`?
    #[allow(clippy::too_many_arguments)]
    pub fn shell_started(
        &mut self,
        path: &Path,
        window: u64,
        shell: &str,
        started: Option<f64>,
        slack_s: f64,
        max_entries: usize,
        deadline: Option<Instant>,
    ) -> BgStartLookup {
        match self.advance_and_scan(path, window, Some(shell), started, slack_s, max_entries, deadline) {
            BgAdvance::Ready(plain) => {
                BgStartLookup::Found(self.entries.get(&plain).is_some_and(|e| e.starts.contains(shell)))
            }
            BgAdvance::TimedOut => BgStartLookup::TimedOut,
            BgAdvance::Unread => BgStartLookup::Unread,
        }
    }

    /// All open background shell IDs in `path` (started anywhere in the transcript without a matching
    /// `<task-notification>` completion), incrementally following appends from the cached cursor and failing safe
    /// (`TimedOut` / `Unread`) on deadline expiry or unreadable files.
    pub fn open_bg_shells(&mut self, path: &Path, deadline: Option<Instant>) -> OpenBgLookup {
        let cap = self.cap;
        match self.advance_and_scan(path, u64::MAX, None, None, 0.0, cap, deadline) {
            BgAdvance::Ready(plain) => match self.entries.get(&plain) {
                Some(entry) => OpenBgLookup::Open(entry.open_shells()),
                None => OpenBgLookup::Unread,
            },
            BgAdvance::TimedOut => OpenBgLookup::TimedOut,
            BgAdvance::Unread => OpenBgLookup::Unread,
        }
    }

    /// Open background shell IDs across one or more transcript parts (oldest first, e.g. across a fold in place):
    /// unions starts and completions across parts so a background start before a fold completed after it settles cleanly.
    fn open_bg_shells_parts(&mut self, paths: &[PathBuf], deadline: Option<Instant>) -> OpenBgLookup {
        match paths {
            [] => OpenBgLookup::Open(Vec::new()),
            [single] => self.open_bg_shells(single, deadline),
            many => {
                let cap = self.cap;
                let mut keys = Vec::with_capacity(many.len());
                for p in many {
                    match self.advance_and_scan(p, u64::MAX, None, None, 0.0, cap, deadline) {
                        BgAdvance::Ready(plain) => keys.push(plain),
                        BgAdvance::TimedOut => return OpenBgLookup::TimedOut,
                        BgAdvance::Unread => return OpenBgLookup::Unread,
                    }
                }
                let mut starts = BTreeSet::new();
                let mut done = BTreeSet::new();
                for key in keys {
                    let Some(entry) = self.entries.get(&key) else { return OpenBgLookup::Unread };
                    starts.extend(entry.starts.iter().cloned());
                    done.extend(entry.done.iter().cloned());
                }
                OpenBgLookup::Open(starts.difference(&done).cloned().collect())
            }
        }
    }
}

fn bg_start_cache() -> &'static Mutex<BgStartStore> {
    static CACHE: OnceLock<Mutex<BgStartStore>> = OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "seats.helperdoor.bg_starts",
                "helperdoor.rs:BG_START_CACHE",
                "incremental helper transcript background-start/completion index",
            )
            .bound(BG_START_CACHE_CAP);
            Some(vec![r.read(bg_start_cache(), |r, c| r.entries(c.len()))])
        });
        Mutex::new(BgStartStore::new(BG_START_CACHE_CAP))
    })
}

fn open_bg_shells_parts_with(parts: &[PathBuf], deadline: Option<Instant>) -> OpenBgLookup {
    bg_start_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .open_bg_shells_parts(parts, deadline)
}

/// Shared process-wide [`BgStartStore::open_bg_shells`] lookup backed by `BG_START_CACHE`,
/// so `fleetd-planner::census::Census` and `helperdoor` share one warm index per helper transcript.
pub fn open_bg_shells_cached(path: &Path, deadline: Option<Instant>) -> OpenBgLookup {
    bg_start_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .open_bg_shells(path, deadline)
}

/// Lower bound for a parent-transcript stop lookup.
#[derive(Clone, Copy, Debug)]
pub enum StopSince<'a> {
    /// Scan the full window and return the newest stop timestamp (census `stop_ts`).
    Any,
    /// Stop at or after this RFC3339 timestamp string (census `notified`).
    Timestamp(&'a str),
    /// Stop at or after this Unix epoch in seconds (`helperdoor::parent_stopped_at`).
    Epoch(f64),
}

impl<'a> StopSince<'a> {
    fn epoch(&self) -> Option<f64> {
        match *self {
            StopSince::Any => None,
            StopSince::Timestamp(s) => fleetd_infra::time::UtcTimestamp::parse_iso_utc(s).map(|t| t.as_unix_f64()),
            StopSince::Epoch(e) => Some(e),
        }
    }

    fn matches(&self, entry: &(Option<f64>, String)) -> bool {
        match *self {
            StopSince::Any => true,
            StopSince::Timestamp(s) => entry.1.as_str() >= s,
            StopSince::Epoch(se) => entry.0.is_some_and(|at| at >= se),
        }
    }
}

/// Outcome of one parent-transcript stop lookup.
#[derive(Clone, Debug, PartialEq)]
pub enum StopLookup {
    /// Proven stopped at `(epoch, raw_timestamp)`.
    Stopped(Option<f64>, String),
    /// No stop proven within the window / since `since` (or parent absent/unreadable).
    NotStopped,
    /// Deadline expired before the stop could be proven: fail safe ("holds").
    TimedOut,
}

fn stop_newer(new_ep: Option<f64>, new_ts: &str, old: &(Option<f64>, String)) -> bool {
    match (new_ep, old.0) {
        (Some(a), Some(b)) if a != b => a > b,
        _ => new_ts > old.1.as_str(),
    }
}

fn scan_parent_stop_bytes(
    bytes: &[u8],
    stop_statuses: &[String],
    waiting_marker: &str,
    task_stops: &mut HashMap<String, String>,
    stops: &mut HashMap<String, (Option<f64>, String)>,
) {
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() || !line_may_hold_parent_stop(line, !task_stops.is_empty()) {
            continue;
        }
        let Ok(rec) = serde_json::from_slice::<Value>(line) else { continue };
        record_task_stop_calls(&rec, task_stops);
        let Some(ts) = rec.get("timestamp").and_then(Value::as_str) else { continue };
        let at = fleetd_infra::time::UtcTimestamp::parse_iso_utc(ts).map(|t| t.as_unix_f64());
        for id in parent_stop_ids(&rec, stop_statuses, waiting_marker, task_stops) {
            if let Some(existing) = stops.get_mut(&id) {
                if stop_newer(at, ts, existing) {
                    *existing = (at, ts.to_owned());
                }
            } else {
                if stops.len() >= PARENT_STOP_MAX_ENTRIES {
                    if let Some(oldest) = stops.keys().next().cloned() {
                        stops.remove(&oldest);
                    }
                }
                stops.insert(id, (at, ts.to_owned()));
            }
        }
    }
}

struct ParentStopEntry {
    stamp: TranscriptStampKey,
    stop_statuses: Vec<String>,
    waiting_marker: String,
    floor: u64,
    floor_ts: Option<f64>,
    cursor: u64,
    tail_complete: bool,
    proof: Vec<u8>,
    task_stops: HashMap<String, String>,
    stops: HashMap<String, (Option<f64>, String)>,
    tick: u64,
}

/// THE ONE incremental, bounded, deadline-aware parent-transcript stop index (shared by `helperdoor` and
/// `fleetd_planner::census::Census`). Advances forward from `cursor` on appends (0 B when unchanged and settled;
/// appends larger than `window` are read as cold), expands backward from EOF in 4x chunks on cold starts up to
/// `window`, stops as soon as `id`'s stop at/after `since` is found or `floor_ts + 120s < since`, and respects
/// `deadline` (saving partial progress and returning [`StopLookup::TimedOut`] so callers fail safe as "holds").
pub(crate) struct ParentStopStore {
    cap: usize,
    tick: u64,
    entries: HashMap<PathBuf, ParentStopEntry>,
}

impl Default for ParentStopStore {
    fn default() -> Self {
        Self::new(PARENT_STOP_MAX_ENTRIES)
    }
}

impl ParentStopStore {
    pub(crate) fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), tick: 0, entries: HashMap::new() }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn store_entry(&mut self, key: PathBuf, mut ix: ParentStopEntry) {
        if !self.entries.contains_key(&key) && self.entries.len() >= self.cap {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        ix.tick = self.tick;
        self.entries.insert(key, ix);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lookup_stop(
        &mut self,
        parent_path: &Path,
        id: &str,
        since: StopSince<'_>,
        stop_statuses: &[String],
        waiting_marker: &str,
        window: u64,
        deadline: Option<Instant>,
    ) -> StopLookup {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return StopLookup::TimedOut;
        }
        let Some((plain, stamp_key, settled)) = transcript_stamps(parent_path) else {
            return StopLookup::NotStopped;
        };
        let since_epoch = since.epoch();
        let rules_match = |e: &ParentStopEntry| {
            e.stop_statuses.as_slice() == stop_statuses && e.waiting_marker.as_str() == waiting_marker
        };

        // Packed .jsonl.zst fallback (rare for live sessions): stream tail once per settled stamp.
        if fleetd_infra::transcript::is_packed(parent_path) || fleetd_infra::transcript::partly_packed(parent_path) {
            if settled {
                let tick = self.tick.wrapping_add(1);
                if let Some(found) = self
                    .entries
                    .get_mut(&plain)
                    .filter(|e| e.stamp == stamp_key && rules_match(e))
                    .map(|e| {
                        e.tick = tick;
                        e.stops.get(id).filter(|v| since.matches(v)).cloned()
                    })
                {
                    self.tick = tick;
                    return match found {
                        Some((ep, ts)) => StopLookup::Stopped(ep, ts),
                        None => StopLookup::NotStopped,
                    };
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return StopLookup::TimedOut;
            }
            let Ok((bytes, _)) = fleetd_infra::transcript::tail(parent_path, window.min(PARENT_STOP_COLD_CHUNK * 4)) else {
                return StopLookup::NotStopped;
            };
            let (mut task_stops, mut stops) = (HashMap::new(), HashMap::new());
            scan_parent_stop_bytes(&bytes, stop_statuses, waiting_marker, &mut task_stops, &mut stops);
            let hit = stops.get(id).filter(|v| since.matches(v)).cloned();
            if settled && transcript_stamps(parent_path).is_some_and(|(_, after, ok)| ok && after == stamp_key) {
                self.store_entry(
                    plain,
                    ParentStopEntry {
                        stamp: stamp_key,
                        stop_statuses: stop_statuses.to_vec(),
                        waiting_marker: waiting_marker.to_owned(),
                        floor: 0,
                        floor_ts: None,
                        cursor: 0,
                        tail_complete: true,
                        proof: Vec::new(),
                        task_stops,
                        stops,
                        tick: 0,
                    },
                );
            }
            return match hit {
                Some((ep, ts)) => StopLookup::Stopped(ep, ts),
                None => StopLookup::NotStopped,
            };
        }

        // Fast path: settled unchanged plain parent whose cached floor already covers `since` needs no open().
        if settled {
            let tick = self.tick.wrapping_add(1);
            let window_floor = stamp_key.0.map_or(0, |s| s.len.saturating_sub(window));
            if let Some(hit) = self
                .entries
                .get_mut(&plain)
                .filter(|e| e.tail_complete && e.stamp == stamp_key && rules_match(e))
                .and_then(|e| {
                    let matched = e.stops.get(id).filter(|v| since.matches(v)).cloned();
                    let covered = matched.is_some()
                        || e.floor <= window_floor
                        || since_epoch.zip(e.floor_ts).is_some_and(|(se, ft)| ft + PARENT_STOP_TS_MARGIN_S < se);
                    if covered {
                        e.tick = tick;
                        Some(matched)
                    } else {
                        None
                    }
                })
            {
                self.tick = tick;
                return match hit {
                    Some((ep, ts)) => StopLookup::Stopped(ep, ts),
                    None => StopLookup::NotStopped,
                };
            }
        }

        if deadline.is_some_and(|d| Instant::now() >= d) {
            return StopLookup::TimedOut;
        }
        let mut f = match fleetd_infra::fs::open_no_follow(parent_path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(_) => return StopLookup::NotStopped,
        };
        let Ok(st) = f.metadata() else { return StopLookup::NotStopped };
        if !st.file_type().is_file() {
            return StopLookup::NotStopped;
        }
        let fstamp = FileStamp::from_meta(&st);
        let end = st.len();
        let window_floor = end.saturating_sub(window);
        let cur_key = (Some(fstamp), stamp_key.1);

        let prev = self.entries.remove(&plain);
        let kept = prev.filter(|ix| {
            let same_ino = ix.stamp.0.is_some_and(|p| (p.dev, p.ino) == (fstamp.dev, fstamp.ino));
            // The window bounds an append too: one larger than it is read as cold.
            same_ino
                && rules_match(ix)
                && ix.cursor <= end
                && end - ix.cursor <= window
                && ((ix.stamp == cur_key && fstamp.settled())
                    || ((end > ix.stamp.0.map_or(0, |p| p.len) || ix.stamp == cur_key)
                        && read_at(&mut f, ix.cursor.saturating_sub(PARENT_STOP_PROOF), ix.cursor).as_deref()
                            == Some(ix.proof.as_slice())))
        });

        let mut timed_out = false;
        let mut ix = match kept {
            Some(mut ix) => {
                if ix.cursor < end {
                    let mut append_chunk = PARENT_STOP_APPEND_CHUNK;
                    ix.tail_complete = false;
                    while ix.cursor < end {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            timed_out = true;
                            break;
                        }
                        let chunk_end = end.min(ix.cursor.saturating_add(append_chunk));
                        let Some(region) = Region::load(&mut f, ix.cursor, chunk_end) else {
                            return StopLookup::NotStopped;
                        };
                        let whole = region.rfind(b"\n", region.base, chunk_end).map_or(region.base, |at| at + 1);
                        if whole > ix.cursor {
                            scan_parent_stop_bytes(
                                region.slice(region.base, whole),
                                stop_statuses,
                                waiting_marker,
                                &mut ix.task_stops,
                                &mut ix.stops,
                            );
                            ix.cursor = whole;
                            ix.proof = read_at(&mut f, whole.saturating_sub(PARENT_STOP_PROOF), whole).unwrap_or_default();
                            append_chunk = PARENT_STOP_APPEND_CHUNK;
                            if chunk_end == end {
                                ix.tail_complete = true;
                                break;
                            }
                        } else if chunk_end == end {
                            ix.tail_complete = true;
                            break;
                        } else {
                            append_chunk = append_chunk.saturating_mul(4);
                        }
                    }
                } else {
                    ix.tail_complete = true;
                }
                ix
            }
            None => {
                let (mut task_stops, mut stops) = (HashMap::new(), HashMap::new());
                if end == 0 {
                    ParentStopEntry {
                        stamp: cur_key,
                        stop_statuses: stop_statuses.to_vec(),
                        waiting_marker: waiting_marker.to_owned(),
                        floor: 0,
                        floor_ts: None,
                        cursor: 0,
                        tail_complete: true,
                        proof: Vec::new(),
                        task_stops,
                        stops,
                        tick: 0,
                    }
                } else {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return StopLookup::TimedOut;
                    }
                    let first_want = if since_epoch.is_some() || deadline.is_some() {
                        end.saturating_sub(PARENT_STOP_COLD_CHUNK).max(window_floor)
                    } else {
                        window_floor
                    };
                    let Some(region) = Region::load(&mut f, first_want, end) else {
                        return StopLookup::NotStopped;
                    };
                    let whole = region.rfind(b"\n", region.base, end).map_or(region.base, |at| at + 1);
                    let slice = region.slice(region.base, whole);
                    scan_parent_stop_bytes(slice, stop_statuses, waiting_marker, &mut task_stops, &mut stops);
                    let floor_ts = chunk_head_ts(slice);
                    let proof = read_at(&mut f, whole.saturating_sub(PARENT_STOP_PROOF), whole).unwrap_or_default();
                    ParentStopEntry {
                        stamp: cur_key,
                        stop_statuses: stop_statuses.to_vec(),
                        waiting_marker: waiting_marker.to_owned(),
                        floor: region.base,
                        floor_ts,
                        cursor: whole,
                        tail_complete: true,
                        proof,
                        task_stops,
                        stops,
                        tick: 0,
                    }
                }
            }
        };

        let mut chunk_size = PARENT_STOP_COLD_CHUNK.saturating_mul(4);
        while !timed_out && ix.floor > window_floor {
            if ix.stops.get(id).is_some_and(|v| since.matches(v)) {
                break;
            }
            if since_epoch.zip(ix.floor_ts).is_some_and(|(se, ft)| ft + PARENT_STOP_TS_MARGIN_S < se) {
                break;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                break;
            }
            let old_floor = ix.floor;
            let want = old_floor.saturating_sub(chunk_size).max(window_floor);
            let Some(region) = Region::load(&mut f, want, old_floor) else { break };
            scan_parent_stop_bytes(&region.bytes, stop_statuses, waiting_marker, &mut ix.task_stops, &mut ix.stops);
            ix.floor = region.base;
            ix.floor_ts = chunk_head_ts(&region.bytes);
            if ix.floor >= old_floor {
                break;
            }
            chunk_size = chunk_size.saturating_mul(4);
        }

        let matched = ix.stops.get(id).filter(|v| since.matches(v)).cloned();
        ix.stamp = cur_key;
        self.store_entry(plain, ix);
        match matched {
            Some((ep, ts)) => StopLookup::Stopped(ep, ts),
            None if timed_out => StopLookup::TimedOut,
            None => StopLookup::NotStopped,
        }
    }
}

fn parent_stop_cache() -> &'static Mutex<ParentStopStore> {
    static CACHE: OnceLock<Mutex<ParentStopStore>> = OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "seats.helperdoor.parent_stops",
                "helperdoor.rs:PARENT_STOP_CACHE",
                "incremental parent transcript TaskStop/task-notification stop index",
            )
            .bound(PARENT_STOP_CACHE_CAP);
            Some(vec![r.read(parent_stop_cache(), |r, c| r.entries(c.len()))])
        });
        Mutex::new(ParentStopStore::new(PARENT_STOP_CACHE_CAP))
    })
}

fn parent_transcript_of(subagents_dir: &Path) -> Option<PathBuf> {
    let sub = if subagents_dir.file_name().is_some_and(|n| n == "subagents") {
        subagents_dir
    } else {
        subagents_dir.ancestors().find(|a| a.file_name().is_some_and(|n| n == "subagents"))?
    };
    let session = sub.parent()?;
    let project = session.parent()?;
    let sid = session.file_name()?.to_str()?;
    in_folder(project, sid).map(|(p, _)| p)
}

/// Shared process-wide [`ParentStopStore::lookup_stop`] backed by `PARENT_STOP_CACHE`,
/// so `fleetd-planner::census::Census` (`notified_until` / `stop_ts`), `paused_for_own_work_at`,
/// and fresh `Census::default()` callers (`lane-fill-nudge`, `lane-end`, `helper_census`) share
/// one incremental parent-transcript index instead of double-scanning up to 64 MiB per seat.
#[allow(clippy::too_many_arguments)]
pub fn lookup_parent_stop(
    parent_path: &Path,
    id: &str,
    since: StopSince<'_>,
    stop_statuses: &[String],
    waiting_marker: &str,
    window: u64,
    deadline: Option<Instant>,
) -> StopLookup {
    parent_stop_cache().lock().unwrap_or_else(|e| e.into_inner()).lookup_stop(
        parent_path,
        id,
        since,
        stop_statuses,
        waiting_marker,
        window,
        deadline,
    )
}

/// Look up whether the parent session transcript beside `subagents_dir` proves that helper `id` was stopped at or
/// after `since_epoch`, honoring `settings` (`stop_statuses`, `waiting_marker`, `notify_window_bytes`) and `deadline`
/// (returning [`StopLookup::TimedOut`] so callers fail safe as "holds" when time runs out).
pub fn parent_stopped_at_with(
    subagents_dir: &Path,
    id: &str,
    since_epoch: f64,
    settings: &StopSettings,
    deadline: Option<Instant>,
) -> StopLookup {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return StopLookup::TimedOut;
    }
    let Some(parent_path) = parent_transcript_of(subagents_dir) else {
        return StopLookup::NotStopped;
    };
    parent_stop_cache().lock().unwrap_or_else(|e| e.into_inner()).lookup_stop(
        &parent_path,
        id,
        StopSince::Epoch(since_epoch),
        &settings.stop_statuses,
        &settings.waiting_marker,
        settings.notify_window_bytes,
        deadline,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectLiveness {
    Running,
    Ended,
    TimedOut,
    Unread,
}

/// THE ONE no-census liveness verdict shared by [`claude_helper_running_with`] (used by
/// `lane_census::running_helper_rows`) and [`collect_meta_helper`] (used by `living*` /
/// `lane_census::living_in_app_helper_rows_in`): checks `interrupt_marker`, tool-free `end_turn`/`stop_sequence`
/// guarded by the shared incremental [`BgStartStore`] (so older >64 KiB background starts still hold until their
/// `<task-notification>` arrives), and parent `TaskStop` / `<task-notification>` stops via [`parent_stopped_at_with`].
fn direct_helper_liveness(
    dirs: &[PathBuf],
    id: &str,
    parts_vec: &[PathBuf],
    tails: &[TailDigest],
    settings: &StopSettings,
    deadline: Option<Instant>,
) -> DirectLiveness {
    if interrupted_digests(tails, &settings.interrupt_marker) {
        return DirectLiveness::Ended;
    }
    if last_spoke_ended_digests(tails) == Some(true) {
        let written = parts_vec.iter().filter_map(|p| modified(p)).reduce(f64::max);
        if written.is_some_and(|at| dirs.iter().any(|dir| paused_for_own_work(dir, id, at, settings, deadline))) {
            return DirectLiveness::Running;
        }
        match open_bg_shells_parts_with(parts_vec, deadline) {
            OpenBgLookup::Open(open) if open.is_empty() => return DirectLiveness::Ended,
            OpenBgLookup::Open(_) => {}
            OpenBgLookup::TimedOut => return DirectLiveness::TimedOut,
            OpenBgLookup::Unread => return DirectLiveness::Unread,
        }
    }
    if let Some(at) = tails.iter().filter_map(|d| d.latest_epoch).reduce(f64::max) {
        let mut timed_out = false;
        for dir in dirs {
            match parent_stopped_at_with(dir, id, at, settings, deadline) {
                StopLookup::Stopped(..) => return DirectLiveness::Ended,
                StopLookup::TimedOut => timed_out = true,
                StopLookup::NotStopped => {}
            }
        }
        if timed_out {
            return DirectLiveness::TimedOut;
        }
    }
    DirectLiveness::Running
}

/// THE ONE direct Claude subagent liveness check (used by `lane_census::running_helper_rows` and unified with
/// `living_brief_with` / `lane_census::living_in_app_helper_rows_in` when no planner census callback is bound):
/// checks `meta.json` `finished: true`, `subagent_cap.interrupt_marker`, tool-free `end_turn`/`stop_sequence`
/// (unless a newer `user` message followed it OR the helper has an uncompleted background command anywhere in its
/// transcript via the shared incremental [`BgStartStore`]), and parent `TaskStop` / `<task-notification>` stop
/// records via [`parent_stopped_at_with`]. Returns `None` (fail closed / holds) on unreadable files, torn files, or
/// deadline expiry.
pub fn claude_helper_running_with(
    subagents_dir: &Path,
    id: &str,
    transcript: &Path,
    settings: &StopSettings,
    deadline: Option<Instant>,
) -> Option<bool> {
    let plain = fleetd_infra::transcript::plain_name(transcript);
    let meta_path = plain.with_extension("meta.json");
    match read_meta_cached(&meta_path) {
        Ok(Some(meta)) => {
            if finished(&meta)
                && meta_finished_at(&meta_path, transcript)
                && !modified(transcript).is_some_and(|at| paused_for_own_work(subagents_dir, id, at, settings, deadline))
            {
                return Some(false);
            }
        }
        Ok(None) => return None,
        Err(why) if why.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let digest = tail_digest_sized(transcript, TailMode::Basic, settings.tail_bytes).ok()?;
    let dir_buf = subagents_dir.to_path_buf();
    let tx_buf = transcript.to_path_buf();
    match direct_helper_liveness(
        std::slice::from_ref(&dir_buf),
        id,
        std::slice::from_ref(&tx_buf),
        std::slice::from_ref(&digest),
        settings,
        deadline,
    ) {
        DirectLiveness::Ended => Some(false),
        DirectLiveness::Running => Some(true),
        DirectLiveness::TimedOut | DirectLiveness::Unread => None,
    }
}

#[cfg(test)]
fn claude_helper_running(subagents_dir: &Path, id: &str, transcript: &Path) -> Option<bool> {
    let settings = StopSettings::default();
    let deadline = Some(budget_deadline(Instant::now(), settings.count_budget_s));
    claude_helper_running_with(subagents_dir, id, transcript, &settings, deadline)
}

/// A FOLD MOVES THE SEAT, NOT ITS HELPERS: `/resume` onto another session leaves a running helper's meta and what
/// it wrote until then under the session that began it, and what it writes from then on goes under the new one,
/// with no meta; a process resumed there answers "No transcript found for agent ID". With its meta and both parts
/// in one file beside the new session it is continued. So each one still open (including an earlier stop's
/// still-owed cut helper) is joined there before the next process starts. The folder it leaves is not written.
// writes: <the agent's claude home>/projects/*/<its session>/subagents, its own cut helpers only; asked fleet seat relaunch
fn carry_ids<'a>(dirs: &[PathBuf], ids: impl IntoIterator<Item = &'a str>) -> std::io::Result<()> {
    let Some((own, left)) = dirs.split_first() else { return Ok(()) };
    for id in ids {
        let (flow, child) = split_id(id);
        let own_dir = helper_folder(own, flow);
        let meta = own_dir.join(format!("agent-{child}.meta.json"));
        let whole = own_dir.join(format!("agent-{child}.jsonl"));
        let parts = parts(dirs, id);
        std::fs::create_dir_all(&own_dir)?;
        // Its own folder's transcript is whole when it begins as the oldest part does: never left, copied whole, or joined
        // already. Its meta there proves nothing: a session made from another one can hold the metas alone.
        let oldest = parts.first().map(|p| first_line(p)).transpose()?;
        if oldest.is_some() && !(whole.is_file() && Some(first_line(&whole)?) == oldest) {
            let joined = own_dir.join(format!(".agent-{child}.joining"));
            let mut out = std::fs::File::create(&joined)?;
            for part in parts {
                let mut from = open_own(&part)?;
                std::io::copy(&mut from, &mut out)?;
            }
            std::fs::rename(&joined, &whole)?;
        }
        if meta.exists() { continue; }
        if let Some(from) = left.iter().filter_map(|d| Some(helper_folder(d, flow).join(meta.file_name()?))).find(|p| p.exists()) {
            std::fs::copy(from, &meta)?;
        }
    }
    Ok(())
}

#[cfg(test)]
fn carry(dirs: &[PathBuf], since: f64) -> std::io::Result<()> {
    let live = living_summary(dirs, since, None).helpers;
    carry_ids(dirs, live.iter().map(|h| h.id.as_str()))
}

/// What [`bring`] did: the files it brought, their bytes, and what it left out and why.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Brought { pub files: Vec<String>, pub bytes: u64, pub left: Vec<String> }

/// A session's helper folder, itself and the session's own folder no link: (its project's folder, the session, whether it is there).
fn own_folder(dir: &Path) -> io::Result<(PathBuf, String, bool)> {
    let refuse = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("{} {why}", dir.display()));
    if dir.file_name().is_none_or(|n| n != "subagents") { return Err(refuse("is no helper folder")); }
    let session = dir.parent().ok_or_else(|| refuse("has no session"))?;
    let id = session.file_name().and_then(|n| n.to_str()).filter(|id| fleetd_infra::transcript::session_id(id)).ok_or_else(|| refuse("names no session"))?;
    let stands = |at: &Path| match std::fs::symlink_metadata(at) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(refuse("is a link or no folder")),
        Err(why) if why.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(why) => Err(why),
    };
    Ok((std::fs::canonicalize(session.parent().ok_or_else(|| refuse("has no project"))?)?, id.to_owned(), stands(session)? && stands(dir)?))
}

/// The helper files in `dir` by the plain name Claude Code gives them: `agent-<id>.jsonl`, one a cold-file cleaner packed too,
/// and `agent-<id>.meta.json`.
fn helper_files(dir: &Path) -> io::Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        let plain = name.strip_suffix(".zst").filter(|n| n.ends_with(".jsonl")).unwrap_or(name);
        let id = plain.strip_prefix("agent-").and_then(|n| n.strip_suffix(".jsonl").or_else(|| n.strip_suffix(".meta.json")));
        if id.is_some_and(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) { found.insert(plain.to_owned()); }
    }
    Ok(found)
}

pub fn stands_in(dir: &Path, name: &str) -> bool {
    std::fs::symlink_metadata(dir.join(name)).is_ok() || name.strip_suffix(".jsonl").is_some_and(|stem| in_folder(dir, stem).is_some())
}

/// Whether Claude Code has ended its own copy of `old`'s helpers into `new`: every meta file came along, and it
/// writes those of the oldest helpers last.
pub fn copy_ended(old: &Path, new: &Path) -> bool {
    helper_files(old).is_ok_and(|names| names.iter().filter(|n| n.ends_with(".meta.json")).all(|n| stands_in(new, n)))
}

/// A COPIED SESSION LEAVES MOST OF ITS HELPERS BEHIND: Claude Code takes every helper's meta along and of the
/// transcripts only what fits in about 50 MiB, newest first, so 19 of 24 stayed, and a message to one whose meta
/// came and whose transcript did not answers "No transcript found for agent ID". The caller proved that `new`'s
/// session was copied from `old`'s. What `new` lacks is brought beside it: whole regular files, between two
/// sessions of one project folder, no link followed, never over a name that is there. `old` is only read.
// writes: <the agent's claude home>/projects/*/<its session>/subagents, helper files of the session it was copied from that are not there yet; named autoswitch.account_copy_auto_send
pub fn bring(old: &Path, new: &Path) -> io::Result<Brought> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let ((project, from, there), (beside, to, made)) = (own_folder(old)?, own_folder(new)?);
    if project != beside || from == to {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "they are not two sessions of one project folder"));
    }
    let mut done = Brought::default();
    if !there { return Ok(done); }
    if !made { std::fs::create_dir_all(new)?; }
    for name in helper_files(old)? {
        if stands_in(new, &name) { continue; }
        let part = new.join(format!(".{name}.bringing"));
        let one = || -> io::Result<Option<u64>> {
            let mut from = open_own(&old.join(&name))?;
            let meta = from.metadata()?;
            if !meta.is_file() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")); }
            // Only what stood whole when it was looked at: a helper may write on meanwhile.
            let mut whole = meta.len();
            if name.ends_with(".jsonl") {
                let mut end = [0u8];
                whole = from.seek(SeekFrom::End(-1))? + 1;
                from.read_exact(&mut end)?;
                if end != *b"\n" { return Err(io::Error::new(io::ErrorKind::InvalidData, "its last record is not whole")); }
                from.rewind()?;
            }
            let _ = std::fs::remove_file(&part); // an earlier try's, cut off
            let mut out = {
                use std::os::unix::fs::OpenOptionsExt as _;
                std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)? // fail-open-allow: a new file is made to write to, and its error is carried out
            };
            let bytes = io::copy(&mut (&mut from).take(whole), &mut out)?;
            if bytes != whole { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "it became shorter while it was read")); }
            if let Ok(at) = meta.modified() { out.set_modified(at)?; }
            // A link takes the name only when nobody has it, so a helper that went on meanwhile keeps its file.
            match std::fs::hard_link(&part, new.join(&name)) {
                Err(why) if why.kind() == io::ErrorKind::AlreadyExists => Ok(None),
                made => made.map(|()| Some(bytes)),
            }
        };
        let took = one();
        let _ = std::fs::remove_file(&part);
        match took {
            Ok(Some(bytes)) => { done.bytes += bytes; done.files.push(name); }
            Ok(None) => {}
            Err(why) => done.left.push(format!("{name} ({why})")),
        }
    }
    Ok(done)
}

/// Whether helper `id` can be continued from `dir`: its meta and its transcript stand there.
pub fn continues_in(dir: &Path, id: &str) -> bool {
    stands_in(dir, &format!("agent-{id}.meta.json")) && in_folder(dir, &format!("agent-{id}")).is_some()
}

/// The helper `id` as its files in `dirs` name it, ended or not.
pub fn named(dirs: &[PathBuf], id: &str) -> Option<Helper> {
    let read = |dir: &PathBuf| fleetd_infra::filecache::read_bounded(&dir.join(format!("agent-{id}.meta.json")), 1 << 20).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    dirs.iter().find_map(read).map(|meta| helper_with_detail(&parts(dirs, id), id, &meta, Detail::Full, None))
}

/// Like [`named`], without open `calls` (`CALLS_BYTES` = 8 MiB).
pub fn named_brief(dirs: &[PathBuf], id: &str) -> Option<Helper> {
    let read = |dir: &PathBuf| fleetd_infra::filecache::read_bounded(&dir.join(format!("agent-{id}.meta.json")), 1 << 20).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    dirs.iter().find_map(read).map(|meta| helper_with_detail(&parts(dirs, id), id, &meta, Detail::Brief, None))
}

/// A helper whose own files say it ENDED WITH ITS NOTE: its last call has an answer, and it wrote after it. None when its
/// files say nothing of the kind, so that it was cut where it stood and its last call's outcome is UNKNOWN.
fn ended(dirs: &[PathBuf], id: &str) -> Option<Helper> {
    named(dirs, id).filter(|h| h.calls.is_empty() && h.note.is_some())
}

fn first_line(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::BufRead as _;
    let mut line = Vec::new();
    io::BufReader::new(open_own(path)?).read_until(b'\n', &mut line)?;
    Ok(line)
}

/// When the helper's transcript last took a record, by the record's own time (a copied file keeps it).
fn wrote(transcript: &Path) -> io::Result<Option<f64>> { tail_digest(transcript, TailMode::Basic).map(|d| d.latest_epoch) }

// -- the steps -----------------------------------------------------------------------------------------------------

pub fn counted_reading(family: &str, count: Result<usize, String>) -> Reading {
    match count {
        Ok(n) => Reading {
            helpers: (1..=n)
                .map(|i| Helper {
                    id: format!("{family}-helper-{i}"),
                    what: format!("{family} helper #{i}"),
                    kind: family.to_owned(),
                    model: String::new(),
                    parent: None,
                    brief: String::new(),
                    folder: None,
                    lane: None,
                    last_act: None,
                    calls: Vec::new(),
                    job: None,
                    jobs: Vec::new(),
                    note: None,
                    told_at: None,
                    runs: Runs::Working,
                    fate: Fate::Running,
                })
                .collect(),
            unread: Vec::new(),
        },
        Err(why) => Reading { helpers: Vec::new(), unread: vec![why] },
    }
}

/// [`counted_reading`] by the census's own lines of an agy seat (`fleetd_planner::census::helpers_of`): each running helper
/// by the id agy knows it by, with its job, its folder and, in `brief`, the file its brief stands in.
pub fn named_reading(family: &str, lines: Result<Vec<Value>, String>) -> Reading {
    let lines = match lines { Ok(lines) => lines, Err(why) => return Reading { helpers: Vec::new(), unread: vec![why] } };
    let mut reading = counted_reading(family, Ok(lines.len()));
    for (helper, line) in reading.helpers.iter_mut().zip(&lines) {
        let word = |key: &str| line.get(key).and_then(Value::as_str).filter(|w| !w.is_empty()).map(str::to_owned);
        if let Some(id) = word("id") { helper.id = id; }
        if let Some(label) = word("label") { helper.what = label; }
        helper.brief = word("brief").unwrap_or_default();
        helper.folder = word("folder");
    }
    reading
}

/// The restart of `seat` is asked: its record stands from here, and no new helper starts. Asking again keeps the first
/// ask's clock and who was told, in another session of the same process too. A record of an earlier restart is replaced, its helpers that never came back carried into
/// this one.
#[allow(clippy::too_many_arguments)] // the seat, its session's folder, who asks, the bounds, clock and census
pub fn open(records_dir: &Path, seat: &str, session: &str, dirs: &[PathBuf], since: f64, ask: Ask<'_>, knobs: Knobs, now: f64, census: Option<&SubagentCensus>) -> Result<Door, String> {
    open_with(records_dir, seat, session, dirs, living(dirs, since, census), since, ask, knobs, now, false)
}

/// [`open`] for a counted vendor seat (`devin`, `agy`) whose live helpers come from [`counted_reading`] / `helper_census`.
#[allow(clippy::too_many_arguments)]
pub fn open_counted(records_dir: &Path, seat: &str, session: &str, running: Reading, since: f64, ask: Ask<'_>, knobs: Knobs, now: f64) -> Result<Door, String> {
    open_with(records_dir, seat, session, &[], running, since, ask, knobs, now, true)
}

#[allow(clippy::too_many_arguments)]
fn open_with(records_dir: &Path, seat: &str, session: &str, dirs: &[PathBuf], running: Reading, since: f64, ask: Ask<'_>, knobs: Knobs, now: f64, counted: bool) -> Result<Door, String> {
    change(records_dir, seat, |was| {
        // An ask whose queue is gone was dropped: the next one starts its own clock.
        let stands = was.as_ref().is_some_and(|d| d.counted == counted && d.of(session, dirs) && d.stands(records_dir, now));
        let mut door = match was {
            Some(d) if stands => d,
            was => {
                let mut d = Door::asked(was, seat, session, dirs, ask.by, since, now, counted);
                (d.phase, d.until) = (Phase::Wait, now + knobs.wait_s);
                d
            }
        };
        door.session = session.to_owned();
        door.work = ask.work.map(str::to_owned);
        door.drain_at = ask.drain.then_some(now);
        merge_waiting(&mut door, dirs, running, knobs, now, false);
        if ask.at_once { (door.phase, door.until) = (Phase::Cut, now); }
        (Some(door.clone()), door)
    })
}

/// A helper already starting when the door closed may first appear just before or after the cut expires. Give it a full
/// stretch to commit without reopening the door to new helpers. `merge_with` keeps finished helpers, so a repeated
/// reading of the same ids never extends it.
fn merge_waiting(door: &mut Door, dirs: &[PathBuf], running: Reading, knobs: Knobs, now: f64, summary_only: bool) {
    let known = door.helpers.len();
    merge_with(door, dirs, running, summary_only);
    if !door.counted && door.phase == Phase::Cut && door.drain_at.is_none() && door.helpers.len() > known {
        door.until = door.until.max(now + knobs.cut_s);
    }
}

/// Take a fresh reading into the record: one no longer running has finished by itself, unless it had been told to
/// stop AND its own files do not say it ended. One that ended keeps what it really did last, so that a list never
/// calls it cut inside a call whose answer it did get. While anything does not read, one that is missing may be
/// what did not, so it still counts as running.
fn merge(door: &mut Door, dirs: &[PathBuf], running: Reading) {
    merge_with(door, dirs, running, false);
}

fn merge_with(door: &mut Door, dirs: &[PathBuf], Reading { helpers: running, unread }: Reading, summary_only: bool) {
    door.unread = unread;
    for old in &mut door.helpers {
        if door.unread.is_empty() && old.fate == Fate::Running && !running.iter().any(|h| h.id == old.id) {
            if door.counted {
                old.fate = Fate::Finished;
                continue;
            }
            let told = old.told_at.is_some();
            match ended(dirs, &old.id) {
                // Its own files say it ended with its note: it is named with that note and the call that got its answer.
                Some(helper) => { *old = helper; old.fate = Fate::Finished; }
                None if told => old.fate = Fate::Cut,
                None => old.fate = Fate::Finished,
            }
        }
    }
    for mut new in running {
        match door.helpers.iter_mut().find(|h| h.id == new.id) {
            Some(old) if summary_only => {
                old.what = new.what;
                old.kind = new.kind;
                old.model = new.model;
                old.parent = new.parent;
                old.runs = new.runs;
                old.fate = new.fate;
            }
            Some(old) => { new.told_at = old.told_at; *old = new; }
            None => door.helpers.push(new),
        }
    }
}

/// The door's look: `Due` once none runs or both bounds are past, else what it waits on; `Unread` when they are past and its
/// helpers' files did not all read. `busy`: other background work of the seat still runs (a shell); it is waited for by the
/// first bound alone, as nobody can be told.
pub fn step(records_dir: &Path, seat: &str, dirs: &[PathBuf], busy: bool, knobs: Knobs, now: f64, census: Option<&SubagentCensus>) -> Result<Step, String> {
    // Poll uses `living_summary` (skipping 8 MiB `CALLS_BYTES` per active helper on every 30s seat-wake tick);
    // full detail is already captured at `open` and refreshed once at `ending` when the process stops.
    step_with(records_dir, seat, dirs, |since| living_summary(dirs, since, census), busy, knobs, now)
}

/// [`step`] for a counted vendor seat (`devin`, `agy`) using its [`counted_reading`] from `helper_census`.
pub fn step_counted(records_dir: &Path, seat: &str, running: Reading, busy: bool, knobs: Knobs, now: f64) -> Result<Step, String> {
    step_with(records_dir, seat, &[], |_| running, busy, knobs, now)
}

fn step_with(records_dir: &Path, seat: &str, dirs: &[PathBuf], read_live: impl FnOnce(f64) -> Reading, busy: bool, knobs: Knobs, now: f64) -> Result<Step, String> {
    change(records_dir, seat, |was| {
        let Some(mut door) = was else { return (None, Step::Due) };
        if !door.coming() { return (Some(door), Step::Due); }
        if door.drain_at.is_some() { door.drain_at = Some(now); }
        let running = read_live(door.since);
        merge_waiting(&mut door, dirs, running, knobs, now, true);
        let left = door.helpers.iter().filter(|h| h.fate == Fate::Running).count();
        if left > 0 && door.phase == Phase::Wait && now >= door.until {
            // By the clock of the ask, so a look that comes late moves the end by half the stretch at most.
            (door.phase, door.until) = (Phase::Cut, (door.until + knobs.cut_s).max(now + knobs.cut_s / 2.0));
        }
        let end = if door.counted || door.drain_at.is_some() { String::new() } else { format!("; it restarts by {} at the latest", owner_clock(door.end(knobs))) };
        let (unread, quiet) = (unknown(&door.unread), silent(&door.helpers));
        let step = match door.phase {
            _ if left == 0 && now < door.until && (unread.is_some() || busy && door.phase == Phase::Wait) => Step::Waits(format!("{}it is waited for until {} ({WAIT_S}){end}", unread.map(|why| format!("{why}; ")).unwrap_or_default(), clock(door.until))),
            _ if left == 0 && unread.is_none() => Step::Due,
            _ if left == 0 => Step::Unread(unread.unwrap_or_default()),
            Phase::Wait => Step::Waits(format!("{left} helper(s) of it run{quiet}; they may end by themselves until {} ({WAIT_S}){end}", clock(door.until))),
            _ if now < door.until => Step::Waits(format!("{left} helper(s) of it run{quiet}; each is told to commit and note where it is, until {} ({CUT_S})", clock(door.until))),
            _ => unread.map_or(Step::Due, Step::Unread),
        };
        (Some(door), step)
    })
}

/// The list as the seat's end leaves it, writing nothing: what still ran is cut with the process. With no record standing
/// (a crash, `fleet seat stop`, a drain of the whole fleet) it is made from the same files, so no end needs its own list.
/// It is asked when the process is gone, so it takes no census ([`living`]). What the last look saw run and the files cannot
/// show stays on it: one that waited for its own shell, and a Workflow's child, which has no meta in the folder.
pub fn ending(was: Option<Door>, seat: &str, session: &str, dirs: &[PathBuf], since: f64, now: f64) -> Door {
    let mut door = match was {
        Some(d) if d.session == session && d.phase == Phase::Stopped || d.of(session, dirs) && d.coming() => Door { session: session.to_owned(), ..d },
        was => Door::asked(was, seat, session, dirs, "the end of its process", since, now, false),
    };
    if door.phase != Phase::Stopped {
        let mut cut = living(dirs, door.since, None);
        let seen = |h: &&Helper| h.fate == Fate::Running && !cut.helpers.iter().any(|c| c.id == h.id) && (h.runs == Runs::Shell || !judged(dirs, &h.id));
        let kept: Vec<Helper> = door.helpers.iter().filter(seen).cloned().map(|h| {
            if h.brief.is_empty() && h.calls.is_empty() {
                if let Some(mut full) = named(dirs, &h.id) {
                    full.runs = h.runs;
                    full.told_at = h.told_at;
                    return full;
                }
            }
            h
        }).collect();
        cut.helpers.extend(kept);
        merge(&mut door, dirs, cut);
        for h in &mut door.helpers { if h.fate == Fate::Running { h.fate = Fate::Cut; } }
        (door.phase, door.until) = (Phase::Stopped, now);
    }
    door
}

/// [`ending`] for a counted vendor seat (`devin`, `agy`): finalizes the record written while its process lived, turning
/// remaining `Running` helpers into `Cut`. Once the process has exited, no per-helper transcript exists to scan afresh.
pub fn ending_counted(was: Option<Door>, seat: &str, session: &str, since: f64, now: f64) -> Door {
    let mut door = match was {
        Some(d) if d.counted && (d.session == session && d.phase == Phase::Stopped || d.of(session, &[]) && d.coming()) => Door { session: session.to_owned(), ..d },
        was => Door::asked(was, seat, session, &[], "the end of its process", since, now, true),
    };
    if door.phase != Phase::Stopped {
        for h in &mut door.helpers {
            if h.fate == Fate::Running {
                h.fate = Fate::Cut;
            }
        }
        (door.phase, door.until) = (Phase::Stopped, now);
    }
    door
}

/// Whether the files alone say that `id`, which [`living`] did not find running, has ended: its meta was there to be read, or
/// a Workflow's child (`<flow>/<id>`) is finished or interrupted by its own.
fn judged(dirs: &[PathBuf], id: &str) -> bool {
    let Some((flow, child)) = id.split_once('/') else { return dirs.iter().any(|dir| dir.join(format!("agent-{id}.meta.json")).exists()) };
    dirs.iter().map(|dir| dir.join("workflows").join(flow)).any(|dir| {
        let meta = fleetd_infra::filecache::read_bounded(&dir.join(format!("agent-{child}.meta.json")), 1 << 20).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        meta.as_ref().is_some_and(finished) || tail_digest(&dir.join(format!("agent-{child}.jsonl")), TailMode::Basic).is_ok_and(|d| d.interrupted(INTERRUPTED) == Some(true))
    })
}

/// The queued restart was taken back: its record goes, unless a node's drain still asks. -> the helpers that were told to stop
/// for it, or that an earlier restart cut and nobody continued: what the seat must continue itself.
pub fn called_off(records_dir: &Path, seat: &str, now: f64) -> Result<Vec<String>, String> {
    if !path(records_dir, seat).exists() { return Ok(Vec::new()); }
    change(records_dir, seat, |was| {
        let Some(door) = was.clone().filter(|d| d.coming() && !d.stands(records_dir, now)) else { return (was, Vec::new()) };
        let left = door.helpers.iter().filter(|h| h.fate == Fate::Cut || h.fate == Fate::Running && h.told_at.is_some());
        (None, left.map(|h| format!("{} ({})", h.what, h.id)).collect())
    })
}

/// An end that did not come: `was`, the record that stood before it was asked, stands again. One whose process did end stays.
pub fn kept(records_dir: &Path, seat: &str, was: Option<Door>) -> Result<(), String> {
    change(records_dir, seat, |now| if now.as_ref().is_some_and(Door::coming) { (was, ()) } else { (now, ()) })
}

/// The process ended (or was found gone): the list is final and stands ([`ending`]).
pub fn stopped(records_dir: &Path, seat: &str, session: &str, dirs: &[PathBuf], since: f64, now: f64) -> Result<Door, String> {
    let door = change(records_dir, seat, |was| {
        let door = ending(was, seat, session, dirs, since, now);
        (Some(door.clone()), door)
    })?;
    let carried = carry_ids(dirs, door.helpers.iter().filter(|h| h.fate == Fate::Cut).map(|h| h.id.as_str()));
    carried.map(|()| door).map_err(|why| format!("a helper's files did not reach the session it moved to: {why}"))
}

/// [`stopped`] for a counted vendor seat (`devin`, `agy`): finalizes the door written while the process lived.
pub fn stopped_counted(records_dir: &Path, seat: &str, session: &str, since: f64, now: f64) -> Result<Door, String> {
    change(records_dir, seat, |was| {
        let door = ending_counted(was, seat, session, since, now);
        (Some(door.clone()), door)
    })
}

/// The new process is proven: who comes back is counted from here. `now` is when it started: a start whose fleetd ended
/// before it said so is said at the next look, by the seat's own record ([`counting`]).
pub fn started(records_dir: &Path, seat: &str, knobs: Knobs, now: f64) -> Result<Option<Door>, String> {
    change(records_dir, seat, |was| {
        let Some(mut door) = was else { return (None, None) };
        if door.phase == Phase::Stopped { (door.phase, door.started_at, door.until) = (Phase::Started, Some(now), now + knobs.back_s); }
        (Some(door.clone()), Some(door))
    })
}

/// Settle a counted vendor door (`devin`, `agy`) after the new process starts, recording the post-restart helper count.
/// Returns the tally line once when settled (or `None` while waiting for a readable count or when 0 helpers ran before).
pub fn count_counted(records_dir: &Path, seat: &str, after: Result<usize, String>, now: f64) -> Result<Option<String>, String> {
    change(records_dir, seat, |was| {
        let Some(mut door) = was else { return (None, None) };
        if !door.counted || door.phase != Phase::Started {
            return (Some(door), None);
        }
        if !door.speaks() {
            door.phase = Phase::Done;
            return (Some(door), None);
        }
        match after {
            Ok(n) => {
                door.after_helpers = Some(n);
                door.phase = Phase::Done;
                let line = tally(&door);
                (Some(door), Some(line))
            }
            Err(_) if now >= door.until => {
                door.after_helpers = None;
                door.phase = Phase::Done;
                let line = tally(&door);
                (Some(door), Some(line))
            }
            Err(_) => (Some(door), None),
        }
    })
}

/// THE COUNT, from the transcripts and never the seat's word: a cut helper is continued when its own transcript took a
/// record after the restart, restarted when a helper begun after it carries its id in its brief, and lost when neither
/// happened within `seats.restart_helpers_back_s`, or unread when the files that would show it did not read. -> the line to say, once, when none is open any more.
pub fn count(records_dir: &Path, seat: &str, dirs: &[PathBuf], now: f64) -> Result<Option<String>, String> {
    change(records_dir, seat, |was| {
        let Some(mut door) = was else { return (None, None) };
        let (Phase::Started, Some(at)) = (door.phase, door.started_at) else { return (Some(door), None) };
        let known: BTreeSet<String> = door.helpers.iter().map(|h| h.id.clone()).collect();
        let open = door.helpers.iter().any(|h| h.fate == Fate::Cut);
        let mut unread = Vec::new();
        let fresh: Vec<String> = if !open { Vec::new() } else {
            let begun: Vec<PathBuf> = dirs.iter().flat_map(|dir| {
                metas(dir, &mut unread).into_iter().filter(|(id, _)| !known.contains(id)).map(|(id, _)| dir.join(format!("agent-{id}.jsonl"))).collect::<Vec<_>>()
            }).collect();
            begun.iter().filter_map(|path| {
                let head = match head_digest(path) {
                    Ok(head) => head,
                    Err(why) => { if why.kind() != io::ErrorKind::NotFound { unread.push(format!("{} ({why})", path.display())); } return None }
                };
                (head.first_epoch? >= at).then_some(head.brief)
            }).collect()
        };
        for h in door.helpers.iter_mut().filter(|h| h.fate == Fate::Cut) {
            let wrote: Vec<_> = dirs.iter().map(|dir| wrote(&dir.join(format!("agent-{}.jsonl", h.id)))).collect();
            if wrote.iter().any(|w| matches!(w, Ok(Some(t)) if *t >= at)) { h.fate = Fate::Continued; }
            else if fresh.iter().any(|brief| brief.contains(&h.id)) { h.fate = Fate::Restarted; }
            else if now >= door.until { h.fate = if unread.is_empty() && wrote.iter().all(Result::is_ok) { Fate::Lost } else { Fate::Unread }; }
        }
        let over = !door.helpers.iter().any(|h| h.fate == Fate::Cut);
        if over {
            door.phase = Phase::Done;
            // Counted: the briefs were kept for a helper that could not be continued.
            for h in door.helpers.iter_mut().filter(|h| !matches!(h.fate, Fate::Lost | Fate::Unread)) { h.brief.clear(); }
        }
        let line = (over && !door.helpers.is_empty()).then(|| tally(&door));
        (Some(door), line)
    })
}

pub(crate) fn owner_clock(at: f64) -> String { format!("{} PT", fleetd_infra::stepins::owner_zone(None).1.clock_12h(at.ceil() as i64)) }

pub(crate) fn clock(at: f64) -> String { crate::record::epoch_ts(at).unwrap_or_else(|| "UNKNOWN".to_owned()) }

/// The door in one line, for `fleet seat where` and the relaunch log.
pub fn tally(door: &Door) -> String {
    let n = |fate: Fate| door.helpers.iter().filter(|h| h.fate == fate).count();
    let all = door.helpers.len();
    let names = |fate: Fate| door.helpers.iter().filter(|h| h.fate == fate).map(|h| format!("{} ({})", h.what, h.id)).collect::<Vec<_>>().join(", ");
    let line = match door.phase {
        Phase::Wait | Phase::Cut => format!("restart asked at {} by {}: {all} helper(s), {} finished, {} still run{}; no new one starts until it is back", clock(door.asked_at), door.by, n(Fate::Finished), n(Fate::Running), silent(&door.helpers)),
        Phase::Stopped if door.counted => format!("stopped with {all} helper(s): {} finished, {} cut", n(Fate::Finished), n(Fate::Cut)),
        Phase::Stopped => format!("stopped with {all} helper(s): {} finished, {} cut, to be continued when it is back", n(Fate::Finished), n(Fate::Cut)),
        Phase::Started if door.counted => format!("restarted {}: {all} helper(s) before ({} finished, {} cut); counting helpers after restart", clock(door.started_at.unwrap_or(door.asked_at)), n(Fate::Finished), n(Fate::Cut)),
        Phase::Done if door.counted => match door.after_helpers {
            Some(after) => format!("restarted {}: {all} helper(s) before ({} finished, {} cut), {after} running after", clock(door.started_at.unwrap_or(door.asked_at)), n(Fate::Finished), n(Fate::Cut)),
            None => format!("restarted {}: {all} helper(s) before ({} finished, {} cut); whether helpers run after is UNKNOWN", clock(door.started_at.unwrap_or(door.asked_at)), n(Fate::Finished), n(Fate::Cut)),
        },
        Phase::Started | Phase::Done => {
            let (open, lost) = (n(Fate::Cut), n(Fate::Lost));
            let mut line = format!("restarted {}: {all} helper(s) before = {} finished + {} continued + {} restarted, lost {lost}", clock(door.started_at.unwrap_or(door.asked_at)), n(Fate::Finished), n(Fate::Continued), n(Fate::Restarted));
            if open > 0 { line.push_str(&format!("; {open} not back yet, counted until {}: {}", clock(door.until), names(Fate::Cut))); }
            if lost > 0 { line.push_str(&format!(": {}", names(Fate::Lost))); }
            if n(Fate::Unread) > 0 { line.push_str(&format!("; whether {} came back is UNKNOWN: {}", n(Fate::Unread), names(Fate::Unread))); }
            line
        }
    };
    unknown(&door.unread).map_or(line.clone(), |why| format!("{line}; {why}"))
}

// -- what a running seat meets ---------------------------------------------------------------------------------------

/// Whether the seat's queued restart holds new work off it now. One of a Claude Code seat does so only in its door's last
/// stretch and once its exit is typed; a fresh start, a vendor seat, a drain and a queue with no door from the ask on.
pub fn pauses(records_dir: &Path, seat: &str) -> bool {
    let Some(doc) = crate::relaunchqueue::read(records_dir, seat).filter(|d| !d.contains_key(crate::relaunchqueue::TAKEN_BACK)) else { return false };
    if doc.contains_key(crate::relaunchqueue::TYPED_AT) && doc.get(crate::relaunchqueue::TURN_END).and_then(Value::as_bool) != Some(true) { return true; }
    crate::relaunchqueue::is_fresh_start(&doc) || !read(records_dir, seat).is_some_and(|d| d.phase == Phase::Wait && !d.counted && d.drain_at.is_none())
}

/// Why this tool call of `seat` is refused, or None: a new helper while its restart is asked and holds them off ([`pauses`]).
pub fn refusal(records_dir: &Path, seat: &str, tool: &str, now: f64, knobs: Knobs) -> Option<String> {
    if !SPAWNS.contains(&tool) || !path(records_dir, seat).exists() { return None; }
    let door = read(records_dir, seat).filter(|d| d.stands(records_dir, now) && (d.drain_at.is_some() || pauses(records_dir, seat)))?;
    let end = door.end(knobs).max(now);
    let last = unknown(&door.unread).map_or_else(|| format!("by {} at the latest waits on none", clock(end)), |why| format!("not before their files read ({why})"));
    let tail = if door.counted {
        "every helper that runs now is waited for within the door's bounds and told to commit before the restart fires."
    } else {
        "every helper that runs now is listed by fleet and your first turn back names how to continue it."
    };
    Some(format!("{seat} is being restarted (asked by {} at {}), so no new helper starts now: it would be cut. The restart comes at your turn's end once your helpers have ended, and {last}. Do this yourself, or start it after the restart; {tail}", door.by, clock(door.asked_at)))
}

/// What the helper `agent` of `seat` is told at its next tool call once its time is up, one time.
pub fn tell(records_dir: &Path, seat: &str, agent: &str, now: f64) -> Option<String> {
    if !path(records_dir, seat).exists() { return None; }
    let due = |d: &Door| {
        if d.phase != Phase::Cut {
            return false;
        }
        if d.counted {
            !d.told_agents.iter().any(|a| a == agent)
        } else {
            !d.helpers.iter().any(|h| h.id == agent && h.told_at.is_some())
        }
    };
    let door = read(records_dir, seat).filter(|d| due(d) && d.stands(records_dir, now))?;
    change(records_dir, seat, |was| {
        let Some(mut d) = was else { return (None, false) };
        if !due(&d) { return (Some(d), false); }
        if d.counted {
            d.told_agents.push(agent.to_owned());
            if let Some(h) = d.helpers.iter_mut().find(|h| h.fate == Fate::Running && h.told_at.is_none()) {
                h.told_at = Some(now);
            }
            return (Some(d), true);
        }
        match d.helpers.iter_mut().find(|h| h.id == agent) {
            Some(h) => { h.told_at = Some(now); (Some(d), true) }
            None => (Some(d), false),
        }
    }).ok().filter(|told| *told)?;
    if door.counted {
        return Some(format!("Your seat {seat} restarts at {}. Commit and push what you have on your lane now, broken or not, then end your turn with a two-line note: what is done, and the very next step (name any fab job you wait for; it keeps running).", clock(door.until)));
    }
    Some(format!("Your seat {seat} restarts at {}. Commit what you have on your lane now, broken or not, then end your turn with a two-line note: what is done, and the very next step (name any fab job you wait for; it keeps running). You are continued with your context right after the restart.", clock(door.until)))
}

/// How long before its stop an ended fab job is still named to the helper that comes back.
const JOBS_FRESH_S: f64 = 900.0;

/// NAMES TO EACH CUT HELPER THE FAB JOBS OF ITS LANE that run, or ended within [`JOBS_FRESH_S`], from fab's own list (newest
/// first, a page at a time) and in fab's words for them, never a job's argv. Err says why the list did not read.
pub fn name_jobs(records_dir: &Path, door: &mut Door, path: &std::ffi::OsStr, now: f64) -> Result<(), String> {
    let on_a_lane = |h: &Helper| h.fate == Fate::Cut && h.lane.as_deref().is_some_and(|l| l != "main");
    let Some(folder) = door.helpers.iter().filter(|h| on_a_lane(h)).find_map(|h| h.folder.clone()) else { return Ok(()) };
    let fab = std::env::split_paths(path).map(|dir| dir.join("fab")).find(|p| p.is_file()).ok_or("no fab on the PATH")?;
    let (mut rows, mut before) = (Vec::<Value>::new(), None::<i64>);
    // Four pages at most, back to the jobs made an hour ago.
    for _ in 0..4 {
        let mut list = std::process::Command::new(&fab);
        list.args(["job", "list", "--limit", "200"]).current_dir(&folder);
        if let Some(rid) = before { list.args(["--before", &rid.to_string()]); }
        let got = fleetd_infra::child::capped(&mut list, None, std::time::Duration::from_secs(10), 16 << 20).map_err(|why| why.to_string())?;
        if !got.finished() || got.code() != Some(0) { return Err("fab job list did not answer".into()); }
        let page: Vec<Value> = serde_json::from_slice(&got.out).map_err(|why| why.to_string())?;
        let oldest = page.last().map(|job| (job["rid"].as_i64(), job["created_ms"].as_f64()));
        rows.extend(page);
        match oldest {
            Some((Some(rid), Some(made))) if made / 1000.0 >= now - 3600.0 => before = Some(rid),
            _ => break,
        }
    }
    let fresh = |job: &&Value| job["finished_ms"].as_f64().is_none_or(|ms| ms / 1000.0 >= now - JOBS_FRESH_S);
    let line = |job: &Value| {
        let word = |key: &str| job[key].as_str().unwrap_or_default();
        format!("{} {} tree {:.12}: {}", word("id"), word("state"), word("tree"), job["tests_of"].as_str().unwrap_or_else(|| word("family")))
    };
    for h in door.helpers.iter_mut().filter(|h| on_a_lane(h)) {
        h.jobs = rows.iter().filter(|job| job["serves"]["lane"].as_str() == h.lane.as_deref()).filter(fresh).take(8).map(line).collect();
    }
    change(records_dir, &door.seat, |was| {
        let was = was.map(|mut d| {
            for h in &mut d.helpers { if let Some(named) = door.helpers.iter().find(|n| n.id == h.id) { h.jobs.clone_from(&named.jobs); } }
            d
        });
        (was, ())
    })
}

/// The one list a seat's first turn carries after its restart, with the exact calls, and who finished before it; None when
/// no helper ran at the ask.
pub fn first_turn(door: &Door, records_dir: &Path) -> Option<String> {
    let cut: Vec<&Helper> = door.helpers.iter().filter(|h| h.fate == Fate::Cut || h.fate == Fate::Running).collect();
    let work = door.work.as_ref().map(|w| format!("The old process also ended other background work of yours, which does not come back by itself: {w}."));
    let unread = unknown(&door.unread).map(|why| format!("Who else ran when it ended is not known ({why}): look there yourself."));
    let work = match (work, unread) { (Some(work), Some(unread)) => Some(format!("{work}\n{unread}")), (work, unread) => work.or(unread) };
    if door.counted {
        let finished = door.helpers.iter().filter(|h| h.fate == Fate::Finished).count();
        let summary = if cut.is_empty() {
            (finished > 0).then(|| format!("This restart cut none of your {} helper(s); all {finished} finished before it.", door.helpers.len()))
        } else {
            Some(format!(
                "This restart ended {} of your {} helper(s) that were still running ({finished} finished before it). Check git status and your open rows for work those helpers left behind.",
                cut.len(),
                door.helpers.len(),
            ))
        };
        // An agy helper outlives its parent's process: a message to its id wakes it in the same conversation. One with no
        // brief on record (Devin's, by count alone) is not named.
        let named = cut.iter().filter(|h| !h.brief.is_empty()).map(|h| format!(
            "\n- {} [{}]{}: send_message with Recipient \"{}\" and a Message that says it was cut by your restart, to check git status and go on with its brief. In another conversation than {}, or if it does not answer, start it again with invoke_subagent; its brief is the [Message] near the start of {}.",
            h.what, h.id, h.folder.as_ref().map(|f| format!(" in {f}")).unwrap_or_default(), h.id, door.session, h.brief,
        )).collect::<String>();
        let summary = summary.map(|s| if named.is_empty() { s } else { format!("{s} Do this once for each:{named}") });
        return match (summary, work) {
            (Some(s), Some(w)) => Some(format!("{s}\n{w}")),
            (s, w) => s.or(w),
        };
    }
    // What one that ended did last: its words, and the call that had its answer. One told of the restart and ended with its
    // note is named here with them, never as cut inside a call (helperdoor::merge).
    let last = |h: &Helper| match (&h.note, &h.last_act) { (Some(note), Some(act)) => format!("; its note: {}; its last call: {act}", note.trim()), _ => String::new() };
    let done: Vec<String> = door.helpers.iter().filter(|h| h.fate == Fate::Finished).map(|h| format!("{} ({}){}", h.what, h.id, last(h))).collect();
    let done = (!done.is_empty()).then(|| format!("Finished by themselves before it: {}.", done.join(", ")));
    if cut.is_empty() {
        let done = done.map(|done| format!("This restart cut none of your {} helper(s). {done}", door.helpers.len()));
        return match (done, work) { (Some(done), Some(work)) => Some(format!("{done}\n{work}")), (done, work) => done.or(work) };
    }
    let mut out = vec![format!("This restart cut {} of your {} helper(s). Fleet listed them and counts from their transcripts who is back. Continue each now, with exactly these calls; each keeps its id and its context:", cut.len(), door.helpers.len())];
    for h in cut.iter().filter(|h| !h.parent.as_ref().is_some_and(|p| cut.iter().any(|o| o.id == *p))) {
        let mut message = "Your seat was restarted and you were cut. Read your files again before you edit them.".to_owned();
        if let Some(folder) = &h.folder { message.push_str(&format!(" You work in {folder}{}: check git status there first.", h.lane.as_ref().map(|l| format!(" (branch {l})")).unwrap_or_default())); }
        match h.calls.as_slice() {
            [] => {}
            [call] => message.push_str(&format!(" You were inside this call, its outcome is unknown, so check what it did before you run it again: {call}")),
            calls => message.push_str(&format!(" You were inside these {} calls, newest last, their outcomes are unknown, so check what each did before you run it again: {}", calls.len(), calls.join(" | "))),
        }
        if door.unread.iter().any(|why| why.contains(&h.id)) {
            message.push_str(" Your transcript did not read, so what you were running is not known: check what your last calls did before you run anything again.");
        }
        if let Some(job) = &h.job { message.push_str(&format!(" The restart did not cancel your fab job {job}: fab job get {job} says where it is.")); }
        if !h.jobs.is_empty() { message.push_str(&format!(" Fab jobs of your lane that ran or had ended in the 15 minutes before the stop: {}. Do not start these again, read them: fab job get JOB, fab job log JOB.", h.jobs.join("; "))); }
        for child in door.helpers.iter().filter(|c| c.parent.as_deref() == Some(h.id.as_str()) && cut.iter().any(|o| o.id == c.id)) {
            message.push_str(&format!(" Your own helper {} ({}) was cut too: continue it the same way.", child.id, child.what));
        }
        message.push_str(" Then go on with your brief.");
        out.push(format!("- {} [{}]: SendMessage({})", h.what, h.model, serde_json::json!({"to": h.id, "summary": "continue after the restart", "message": message})));
    }
    out.push(format!("Only if a call answers that the agent cannot be resumed, start a fresh one with Agent: its brief, last words and folder are under its id in {}; put the old id in the new prompt, so that it is counted.", path(records_dir, &door.seat).display()));
    out.extend(done);
    out.extend(work);
    Some(out.join("\n"))
}

/// The Claude Code seat whose record names pane `handle` and how many helpers it runs, or None when it runs none: a verb
/// that ends a pane by its bare handle refuses it, as it could neither wait for them nor tell them. Err says what did not
/// read, so that whether helpers run there is UNKNOWN: it refuses that too.
pub fn in_pane(records_dir: &Path, handle: &str, census: Option<&SubagentCensus>) -> Result<Option<(String, usize)>, String> {
    let entries = match std::fs::read_dir(records_dir) {
        Ok(entries) => entries,
        Err(why) if why.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(why) => return Err(format!("the seat records did not read: {} ({why})", records_dir.display())),
    };
    let mut unread = None;
    for entry in entries {
        let entry = match entry { Ok(entry) => entry, Err(why) => { unread = Some(format!("a seat record did not read ({why})")); continue } };
        let Some(seat) = entry.file_name().to_str().and_then(|n| n.strip_suffix(".json")).filter(|n| crate::record::valid_name(n)).map(str::to_owned) else { continue };
        let record = match fleetd_infra::fs::read_regular(&entry.path()) {
            Ok(bytes) => serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes).map_err(|why| why.to_string()),
            Err(why) if why.kind() == io::ErrorKind::NotFound => continue,
            Err(why) => Err(why.to_string()),
        };
        let record = match record { Ok(record) => record, Err(why) => { unread = Some(format!("the record of {seat} did not read ({why}), and it may name this pane")); continue } };
        let word = |key: &str| record.get(key).and_then(Value::as_str);
        if word("handle") != Some(handle) || !crate::duty::claude_harness(&record) || crate::census::remote_node(&Value::Object(record.clone())).is_some() { continue; }
        let since = record.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
        let Some(dirs) = word("session").and_then(|s| folders(&record, s, since)) else {
            unread = Some(format!("the pane is seat {seat}'s, and its record names no session whose transcript is found"));
            continue;
        };
        let found = living_summary(&dirs, since, census);
        if !found.helpers.is_empty() { return Ok(Some((seat, found.helpers.len()))); }
        if let Some(why) = found.unknown() { unread = Some(format!("the pane is seat {seat}'s: {why}")); }
    }
    unread.map_or(Ok(None), Err)
}

/// A seat whose asked restart still waits: how many helpers run, since when, and whether the door is past its own bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Waiting { pub running: usize, pub since: f64, pub late: bool }

/// What a pass says of a restart that waits: the words, its reading for the next look, and the rows it writes.
pub struct Told { pub said: String, pub reading: Value, pub rows: Vec<Value> }

impl Waiting {
    /// One row when the helpers it waits for changed since `was`, the last look's reading, and one page once it is late.
    pub fn told(&self, seat: &str, pid: i64, was: Option<&Value>, page: impl Fn(&str, &str) -> String) -> Told {
        let was = was.filter(|d| d["since"] == json!(self.since));
        let paged = was.and_then(|d| d["paged"].as_bool()).unwrap_or(false);
        let since = crate::record::epoch_ts(self.since).unwrap_or_default();
        let said = format!("{seat} waits for {} helper(s), by the door, since {since}", self.running);
        let mut rows = Vec::new();
        if was.is_none_or(|d| d["helpers"] != json!(self.running)) {
            rows.push(json!({"seat": seat, "action": "waits", "pid": pid, "helpers": self.running, "said": said}));
        }
        if self.late && !paged {
            let page = page(&format!("{said}, past the door's own bounds, and it has not restarted: `fleet seat status {seat}` names what holds it."), &format!("bones/seat-harness/door/{seat}/{since}"));
            rows.push(json!({"seat": seat, "action": "alarm", "pid": pid, "said": said, "page": page}));
        }
        Told { said, reading: json!({"helpers": self.running, "since": self.since, "paged": paged || self.late}), rows }
    }
}

/// The restart of `seat` that is asked and has not come yet, for a pass that would ask for it again; None when none is. Late
/// is two minutes past the last bound, so a look that comes just as the exit is typed calls nothing late.
pub fn waiting(records_dir: &Path, seat: &str, now: f64) -> Option<Waiting> {
    let door = read(records_dir, seat).filter(|d| d.stands(records_dir, now))?;
    let running = door.helpers.iter().filter(|h| h.fate == Fate::Running).count();
    Some(Waiting { running, since: door.asked_at, late: door.phase == Phase::Cut && now > door.until + 120.0 })
}

/// The lead or expert whose restart goes before `seat`'s, one of them too: asked and coming, or ended and not yet counted back.
/// One that never comes back holds the others no longer than `back_s` past its door's last bound, or past its end.
pub fn lead_ahead(records_dir: &Path, seat: &str, is_lead: &dyn Fn(&str) -> bool, back_s: f64, now: f64) -> Result<Option<String>, String> {
    let entries = std::fs::read_dir(records_dir).map_err(|why| format!("{}: {why}", records_dir.display()))?;
    let mut others: Vec<String> = entries.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(FILE).map(str::to_owned)).filter(|other| other != seat).collect();
    others.sort();
    Ok(others.into_iter().find(|other| read(records_dir, other).is_some_and(|d| match d.phase {
        Phase::Wait | Phase::Cut => d.stands(records_dir, now) && now - d.until < back_s,
        // Only a restart is coming back: a stop, a close, a drain or an end nobody asked for holds nobody.
        Phase::Stopped => !NO_RESTART.contains(&d.by.as_str()) && now - d.until < back_s,
        Phase::Started => now < d.until,
        Phase::Done => false,
    }) && is_lead(other)))
}

/// The [`Door::by`] of an end that no new process follows.
const NO_RESTART: [&str; 4] = ["fleet seat stop", "fleet seat close", "fleet fleet drain", "the end of its process"];

/// Held while a lead's door is looked at and opened, so that two never open at once.
pub fn leads_lock(records_dir: &Path) -> Result<fleetd_infra::fs::LockGuard, String> {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    fleetd_infra::fs::LockGuard::exclusive_until(&records_dir.join("leads.restart.lock"), end, std::time::Duration::from_millis(10)).map_err(|e| format!("the leads' restart lock: {e}"))
}

/// The seats whose helpers are being counted, or were cut and not seen started yet, by one listing; a record that did not change since is not read again.
pub fn counting(records_dir: &Path) -> Vec<String> {
    type Seen = std::collections::BTreeMap<PathBuf, (Option<std::time::SystemTime>, u64, bool)>;
    static SEEN: std::sync::Mutex<Seen> = std::sync::Mutex::new(Seen::new());
    let Ok(entries) = std::fs::read_dir(records_dir) else { return Vec::new() };
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.flatten().filter_map(|e| {
        let seat = e.file_name().to_str()?.strip_suffix(FILE)?.to_owned();
        let (meta, at) = (e.metadata().ok()?, e.path());
        let stamp = (meta.modified().ok(), meta.len());
        let open = match seen.get(&at) {
            Some((when, len, open)) if (*when, *len) == stamp => *open,
            _ => read(records_dir, &seat).is_some_and(|d| matches!(d.phase, Phase::Stopped | Phase::Started)),
        };
        seen.insert(at, (stamp.0, stamp.1, open));
        open.then_some(seat)
    }).collect()
}

#[cfg(test)]
#[path = "helperdoor_tests.rs"]
mod tests;
