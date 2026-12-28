//! This module owns the DECISION half of the lifecycle verbs: the stop set (`stop_plan`), the liveness state
//! machine (`program`), the rest record and its hold, the freeze record read, the wall-park custody validation and
//! admission, and the entry shim's session question. The mutating half of add/launch/relaunch/
//! resume/park/thaw/freeze/stop/rehome/set/who/list — the process spawn, the pane, the cgroup freeze,
//! the store writes — is `recipe`/`host`/`sessions`/`fold` and the store layer; each is named under
//! "What this module deliberately does NOT cover" below, so a caller is never told a verb runs here
//! when only its gate does.
//!
//! ## THE THREE-WAY SPLIT — the property this module exists to hold
//!
//! **"This seat is not running" and "I could not determine whether this seat is running" are never
//! the same answer.** [`Liveness`] carries `Running`, `NotRunning` and `Unknown(why)` as three
//! distinct values. A pid absent from a census that did not read complete is
//! [`Liveness::Unknown`], never [`Liveness::NotRunning`]. No `unwrap_or` turns an unreadable read
//! into an ordinary one; the only way to ask "definitely not running" is to match `NotRunning`.
//!
//! ## What this module deliberately does NOT cover (named, so a caller is not lied to)
//!
//! ## Settings

use crate::wake::rest::{over, RestRecord};
use crate::{Fact, SeatRecord};
use serde_json::Value;
use std::io;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};


pub const RUNNING: &str = "running";
pub const NOT_RUNNING: &str = "gone";
pub const PROC_PREFIX: &str = "proc:";

pub const FREEZE_RECORD_DIR: &str = "freeze";
pub const REST_UNITS: [(&str, u64); 4] = [("s", 1), ("m", 60), ("h", 3600), ("d", 86400)];
pub const HARNESS_VENDOR_CLI: &str = "vendor-cli";
/// How many characters of an episode id fleet prints when it names one in a line.
pub const SHORT_ID: usize = 12;

/// An episode id as fleet prints it: its first [`SHORT_ID`] characters.
pub fn short_id(id: &str) -> String {
    id.chars().take(SHORT_ID).collect()
}

fn obj_str<'a>(m: &'a serde_json::Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }

pub use crate::sessions::is_valid_session_id as is_session_uuid;


pub fn epoch_ts(epoch: f64) -> Option<String> {
    if !epoch.is_finite() { return None; }
    let whole = epoch.floor();
    if !(-62_135_596_800.0..=253_402_300_799.0).contains(&whole) {
        return None;
    }
    Some(fleetd_infra::time::epoch_ts(whole as i64))
}

pub use fleetd_infra::time::parse_ts_epoch;


/// The two stat fields identity needs: the process start time, and the state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatBirth {
    pub starttime: u64,
}

/// What one stat read answered. `Gone` is a PROOF (no entry, or a zombie); `Unread` proves nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatRead {
    /// The process's birth, read.
    Read(StatBirth),
    /// The pid is proven gone (no entry, or a zombie only its parent's wait keeps).
    Gone,
    Unread,
}

/// A `/proc` stat reader. [`RealStat`] reads the real tree; a test one answers from memory, so every
/// identity decision is proven without a live process. This is the seam `census`'s `ProcFs` fills
/// when it lands; it is declared here only because that module is another lane's file.
pub trait StatSource {
    fn stat(&self, pid: i64) -> StatRead;
}

/// The most bytes one `/proc/<pid>/stat` read takes (a stat line is well under 1 KiB).
const STAT_READ_MAX_BYTES: u64 = 64 * 1024;

/// The real `/proc` reader. An I/O error that is not "not found" is [`StatRead::Unread`].
#[derive(Debug, Clone)]
pub struct RealStat {
    /// The procfs root (normally `/proc`); a test points it elsewhere.
    pub root: PathBuf,
    /// An in-memory override, keyed by pid: a test answers identity decisions without a live process,
    /// and a missing key falls through to the real tree. `None` in production.
    pub births: Option<std::collections::BTreeMap<i64, StatRead>>,
}

impl Default for RealStat {
    fn default() -> Self { Self { root: PathBuf::from("/proc"), births: None } }
}

impl RealStat {
    /// A reader over `root`.
    pub fn at(root: impl Into<PathBuf>) -> Self { Self { root: root.into(), births: None } }

    /// A reader whose answers are all given, so a decision is proven without a process: pids absent
    /// from `births` read [`StatRead::Gone`] (a synthetic tree with exactly these entries).
    pub fn synthetic(births: std::collections::BTreeMap<i64, StatRead>) -> Self { Self { root: PathBuf::new(), births: Some(births) } }
}

impl StatSource for RealStat {
    fn stat(&self, pid: i64) -> StatRead {
        if let Some(births) = &self.births { return births.get(&pid).copied().unwrap_or(StatRead::Gone); }
        #[cfg(target_os = "macos")]
        if self.root == Path::new("/proc") {
            let Ok(pid_u32) = u32::try_from(pid) else {
                return StatRead::Gone;
            };
            return match fleetd_infra::proc::macos_bsdinfo(pid_u32) {
                Ok(Some(info)) => StatRead::Read(StatBirth { starttime: info.starttime }),
                Ok(None) => StatRead::Gone,
                Err(_) => StatRead::Unread,
            };
        }
        // No-follow and bounded: a link in the stat's place (dangling or not) is an error, never the process's absence
        // (seats-failopen r2: a headless pane whose stat will not read is UNKNOWN, never a dead one).
        let raw = match fleetd_infra::fs::read_no_follow(&self.root.join(pid.to_string()).join("stat"), STAT_READ_MAX_BYTES, false) {
            Ok((raw, _)) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) => return StatRead::Gone,
            Err(_) => return StatRead::Unread,
        };
        match crate::census::read_stat(&raw) {
            Some(Some(stat)) => StatRead::Read(StatBirth { starttime: stat.starttime }),
            Some(None) => StatRead::Gone,
            None => StatRead::Unread,
        }
    }
}

pub fn proc_identity(starttime: u64) -> String { format!("{PROC_PREFIX}{starttime}") }

/// `Some(true)` — a live process whose birth matches `identity`. `Some(false)` — proven gone (no entry, or a
/// zombie). `None` — no way to say: the stat would not read, the pid is not a live pid, or the record names no
/// identity. A well-formed pid whose stat would not read is `None`, NEVER `Some(false)`.
pub fn alive(source: &dyn StatSource, pid: i64, identity: Option<&str>) -> Option<bool> {
    if pid <= 0 { return None; }
    match source.stat(pid) {
        StatRead::Read(birth) => Some(identity? == proc_identity(birth.starttime)),
        StatRead::Gone => Some(false),
        StatRead::Unread => None,
    }
}


/// One census row's projection: the fields `own_window` reads. The real `Row` (with comm, kind,
/// home, cwd) lives in `census`; this is the slice lifecycle needs, and the adapter is one `From`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessRow {
    /// The pid.
    pub pid: i64,
    pub session: Option<String>,
    /// The pane handle the process's environ names (`procs.py` `PANE_ENV`).
    pub pane: Option<String>,
    pub child: bool,
    pub headless: bool,
    pub cli: &'static str,
    pub seat: Option<String>,
    pub home: Option<String>,
    /// Its comm (`/proc/<pid>/comm`).
    pub comm: Option<String>,
}

pub fn windows(rows: &[ProcessRow]) -> Vec<&ProcessRow> {
    let mut out: Vec<&ProcessRow> = rows.iter().filter(|r| !r.child && !r.headless && r.pid > 0).collect();
    out.sort_by_key(|row| row.pid);
    out
}

/// The record's session and pid, the two pieces of evidence `own_window` resolves.
struct WindowEvidence<'a> {
    session: Option<&'a str>,
    pid: Option<i64>,
    handle: Option<&'a str>,
}

impl<'a> WindowEvidence<'a> {
    fn of(record: &'a SeatRecord) -> Self {
        Self {
            session: record.session.as_deref().filter(|s| !s.is_empty()),
            pid: record.session_pid.filter(|pid| *pid > 0),
            handle: obj_str(&record.rest, "handle"),
        }
    }

    fn of_map(record: &'a serde_json::Map<String, Value>) -> Option<Self> {
        let session = match record.get("session") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => (!s.is_empty()).then_some(s.as_str()),
            _ => return None,
        };
        let pid = match record.get("session_pid") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => {
                let p = n.as_i64()?;
                (p > 0).then_some(p)
            }
            _ => return None,
        };
        Some(Self { session, pid, handle: obj_str(record, "handle") })
    }
}

fn row_session(row: &ProcessRow) -> Option<&str> {
    if row.session.is_some() || row.cli != "vendor" { row.session.as_deref() } else { None }
}

/// The session and the pid are resolved SEPARATELY and never unioned. Both resolve to the same row is that row;
/// both to different rows is `Err(why)` naming both; one resolves is that row; neither resolves is the seat's own
/// only when the home has exactly one window. `rows` is empty whenever `why` is set: a caller that ignores the
/// reason gets no window, never a guess.
pub fn own_window(record: &SeatRecord, rows: &[ProcessRow]) -> Result<Vec<i64>, String> {
    own_window_with(WindowEvidence::of(record), rows)
}

/// Zero-copy map variant of [`own_window`]: validates the typed fields `session` and `session_pid`
/// without cloning or deserializing the entire `SeatRecord`.
pub(crate) fn own_window_map(record: &serde_json::Map<String, Value>, rows: &[ProcessRow]) -> Option<Result<Vec<i64>, String>> {
    Some(own_window_with(WindowEvidence::of_map(record)?, rows))
}

fn own_window_with(evidence: WindowEvidence<'_>, rows: &[ProcessRow]) -> Result<Vec<i64>, String> {
    let live = windows(rows);
    let by_session: Vec<&ProcessRow> = live.iter().copied().filter(|r| evidence.session.is_some() && row_session(r) == evidence.session).collect();
    let by_pid: Vec<&ProcessRow> = live.iter().copied().filter(|r| evidence.pid.is_some() && Some(r.pid) == evidence.pid).collect();
    if !by_session.is_empty() && !by_pid.is_empty() {
        if by_session[0].pid == by_pid[0].pid { return Ok(vec![by_session[0].pid]); }
        return Err(format!(
            "its record's session {} and its recorded process {} name DIFFERENT live windows (pid {} and pid {}), \
             so which one is the seat is not proven",
            short(evidence.session.unwrap_or_default()), evidence.pid.unwrap_or_default(), by_session[0].pid, by_pid[0].pid
        ));
    }
    if let Some(row) = by_session.first().or_else(|| by_pid.first()) { return Ok(vec![row.pid]); }
    if evidence.session.is_some() || evidence.pid.is_some() { return Ok(Vec::new()); }
    let by_pane: Vec<&ProcessRow> = live.iter().copied().filter(|r| evidence.handle.is_some() && r.pane.as_deref() == evidence.handle).collect();
    match by_pane.len() {
        1 => Ok(vec![by_pane[0].pid]),
        0 if live.len() <= 1 => Ok(live.iter().map(|row| row.pid).collect()),
        0 => Err(format!(
            "{} live windows on this seat's config home ({}) and its record names no session or process to say which one is the seat",
            live.len(), pid_list(&live)
        )),
        n => Err(format!(
            "{n} live windows carry its record's pane {} in their environ ({}), so which one is the seat is not proven",
            evidence.handle.unwrap_or_default(), pid_list(&by_pane)
        )),
    }
}

fn short(session: &str) -> &str { session.get(..8).unwrap_or(session) }

fn pid_list(rows: &[&ProcessRow]) -> String { rows.iter().map(|row| format!("pid {}", row.pid)).collect::<Vec<_>>().join(", ") }



pub fn parse_until(text: &str, now: f64) -> (Option<f64>, Option<String>) {
    let raw = text.trim();
    let bad_fmt = || (None, Some(format!("--until is an ISO-8601 UTC instant or NNs/NNm/NNh/NNd (got '{raw}')")));
    let epoch = match parse_duration(&raw.to_ascii_lowercase()) {
        Some((count, factor)) => now + count as f64 * factor as f64,
        None => match parse_ts_epoch(raw) {
            Some(epoch) => epoch,
            None => return bad_fmt(),
        },
    };
    let Some(spelled) = epoch_ts(epoch) else { return bad_fmt(); };
    if epoch <= now { return (None, Some(format!("--until {spelled} is not in the future"))); }
    (Some(epoch), None)
}

fn parse_duration(lower: &str) -> Option<(u64, u64)> {
    if !lower.is_ascii() { return None; }
    let (digits, unit) = lower.split_at(lower.len().checked_sub(1)?);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let count: u64 = digits.parse().ok()?;
    let (_, factor) = REST_UNITS.iter().find(|(name, _)| *name == unit)?;
    Some((count, *factor))
}

pub fn down_of(record: &SeatRecord) -> Option<Value> {
    crate::wake::rest::down_of(&record.rest)
}

/// How a rest record read. `Absent` is an answer; `Unreadable` is not, and it HOLDS the seat.
#[derive(Debug, Clone, PartialEq)]
pub enum RestReading {
    /// The record read (possibly `None` for no rest at all).
    Read(Option<Box<RestRecord>>),
    /// The record would not read; a rest may stand, so the seat is held.
    Unreadable(String),
}

impl RestReading {
    /// The live rest this reading stands on today, if one does.
    pub fn standing(&self, now: f64) -> Option<&RestRecord> {
        match self {
            RestReading::Read(Some(rec)) if !over(rec, now) => Some(&**rec),
            _ => None,
        }
    }
}

/// The setting naming the directory, under the fleet global dir, that holds one rest record per seat.
pub const REST_DIR_KEY: &str = "seats.rest_dir";
pub const REST_DIR_DEFAULT: &str = ".state/seat-rest";

/// The directory of every seat's rest record: `<global>/<seats.rest_dir>`, the live value read on each call (never
/// cached, so a changed setting moves every reader and writer together). A caller that already holds its own cached
/// settings (chat's wait pass, the lander) resolves the same directory with [`rest_dir_at`] instead.
pub fn rest_dir(global_dir: &Path) -> PathBuf {
    rest_dir_at(global_dir, Some(&rest_dir_setting(global_dir)))
}

/// The rest directory for a `seats.rest_dir` value the caller has already read (`None`: the key is unset, or not
/// text). The one resolution of the setting: a value naming no relative path under the global dir (empty, absolute,
/// or climbing with `..`) reads as the default, the same for every caller.
pub fn rest_dir_at(global_dir: &Path, setting: Option<&str>) -> PathBuf {
    let raw = setting.unwrap_or(REST_DIR_DEFAULT);
    let rel = Path::new(raw);
    let under = !raw.is_empty() && rel.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    global_dir.join(if under { rel } else { Path::new(REST_DIR_DEFAULT) })
}

/// `seats.rest_dir` from the fleet host settings (`<global>/settings.json`), read the way every seat-domain setting is
/// (duty.rs `read_settings_map`): a key that is absent, not text, or in a file that will not read is the default.
/// fleetd-seats stays off the store's settings engine (duty2_naming_canon case 14: the crate stays light); the
/// store's catalog holds the key so `fleet settings` names and validates it.
fn rest_dir_setting(global_dir: &Path) -> String {
    crate::duty::read_settings_cached(global_dir)
        .ok()
        .and_then(|map| map.get(REST_DIR_KEY).and_then(serde_json::Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| REST_DIR_DEFAULT.to_owned())
}

pub fn rest_path(global_dir: &Path, seat: &str) -> PathBuf {
    rest_path_in(&rest_dir(global_dir), seat)
}

/// A seat's rest record path under a rest directory already resolved ([`rest_dir`] or [`rest_dir_at`]).
pub fn rest_path_in(dir: &Path, seat: &str) -> PathBuf {
    dir.join(format!("{}.json", seat.to_ascii_lowercase()))
}

impl From<crate::wake::Reader<RestRecord>> for RestReading {
    /// The start gate's two-way view of the one reader's three answers: absent is no rest; UNKNOWN holds.
    fn from(reading: crate::wake::Reader<RestRecord>) -> Self {
        match reading {
            crate::wake::Reader::Read(rec) => RestReading::Read(Some(Box::new(rec))),
            crate::wake::Reader::Absent => RestReading::Read(None),
            crate::wake::Reader::Unknown(why) => RestReading::Unreadable(why),
        }
    }
}

pub fn read_rest(global_dir: &Path, seat: &str) -> RestReading {
    crate::wake::read::rest_record(global_dir, seat).into()
}

pub fn valid_seat_name(seat: &str) -> bool {
    !matches!(seat, "." | "..")
        && (1..=64).contains(&seat.len())
        && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}


#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FreezeRecord {
    /// `seat`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// `frozen_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_at: Option<f64>,
    /// `until` — a finite epoch the readers refuse anything else for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<f64>,
    /// `reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `generation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// Every other field (`unit`, `units`, `cgroups`, `deadman`, `superseded`), carried unchanged.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, Value>,
}

/// The path of a seat's freeze record: `<global>/.state/<freeze dir>/<seat>.json`.
pub fn freeze_path(global_dir: &Path, dir: &str, seat: &str) -> PathBuf {
    global_dir
        .join(".state")
        .join(dir)
        .join(format!("{seat}.json"))
}

pub fn read_freeze(
    global_dir: &Path,
    dir: &str,
    seat: &str,
) -> (Option<FreezeRecord>, Option<String>) {
    if !valid_seat_name(seat) {
        return (None, Some(format!("invalid freeze seat name {seat:?}")));
    }
    let path = freeze_path(global_dir, dir, seat);
    let why = |what: &str| (None, Some(format!("the freeze record {} {what}", path.display())));
    let bytes = match fleetd_infra::filecache::read_bounded(&path, 1 << 20) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return (None, None),
        Err(_) => return why("will not read (OSError)"),
    };
    let value: Value = match fleetd_infra::json::decode(&bytes) {
        Ok(value) => value,
        Err(_) => return why("will not read (JSONDecodeError)"),
    };
    let rec: Option<FreezeRecord> = value.is_object().then(|| serde_json::from_value(value).ok()).flatten();
    match rec {
        Some(rec) if rec.seat.as_deref() == Some(seat) => match rec.until {
            Some(until) if until.is_finite() => (Some(rec), None),
            _ => why("has no finite until"),
        },
        _ => why("is not a freeze record"),
    }
}


/// The answer `session_of` gives: the session id this argv resumes, and the words other than the
/// resume pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimQuestion {
    /// The resumed session, when the words are an interactive resume of a well-formed id.
    pub session: Option<String>,
    /// The words other than the resume pair (and the program name).
    pub other: Vec<String>,
}

pub fn session_of(words: &[String]) -> ShimQuestion {
    let mut session: Option<String> = None;
    let mut other = Vec::new();
    let mut at = 0;
    while at < words.len() {
        let word = words[at].as_str();
        at += 1;
        if matches!(word, "-p" | "--print" | "--fork-session") {
            return ShimQuestion {
                session: None,
                other: Vec::new(),
            };
        }
        if matches!(word, "--resume" | "-r") {
            if at < words.len() && !words[at].starts_with('-') {
                session = Some(words[at].clone());
                at += 1;
            }
            continue;
        }
        if let Some(value) = word.strip_prefix("--resume=") {
            session = Some(value.to_owned());
            continue;
        }
        other.push(word.to_owned());
    }
    let session = session.filter(|id| is_session_uuid(id));
    ShimQuestion { session, other }
}


/// THE THREE-WAY LIVENESS ANSWER. This is the property the module exists to hold: a seat that is
/// NOT RUNNING and a seat whose liveness COULD NOT BE READ are never the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    /// A measured live process or pane.
    Running {
        /// The measured reason.
        why: String,
    },
    /// Proven absent: a complete census and its pane host find no process under the seat.
    NotRunning {
        /// The measured reason.
        why: String,
    },
    /// Could not be determined; the reason is carried. NEVER folded into `NotRunning`.
    Unknown {
        /// What could not be read.
        why: String,
    },
}

impl Liveness {
    pub fn fact(&self) -> Fact {
        match self {
            Liveness::Running { .. } => Fact::word(RUNNING),
            Liveness::NotRunning { .. } => Fact::word(NOT_RUNNING),
            Liveness::Unknown { .. } => Fact::Unknown,
        }
    }

    /// The reason beside the fact.
    pub fn why(&self) -> &str {
        match self {
            Liveness::Running { why }
            | Liveness::NotRunning { why }
            | Liveness::Unknown { why } => why,
        }
    }

    /// Is this seat definitely not running? Only `NotRunning` answers true; `Unknown` does not.
    pub fn definitely_not_running(&self) -> bool {
        matches!(self, Liveness::NotRunning { .. })
    }
}

/// The pane's liveness as a host answered it: live, proven gone, or a host that would not answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneView {
    /// The pane is live or orphaned on its host.
    pub live: bool,
    /// The handle, for the reason.
    pub handle: Option<String>,
    /// The host's error, when it did not answer. An unanswering host is UNKNOWN, not absence.
    pub error: Option<String>,
}

/// The process census as lifecycle reads it: the rows filed under this seat, whether the pass was
/// complete, and the reason it was not.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessView {
    /// Every row the census filed under this seat.
    pub rows: Vec<ProcessRow>,
    /// The pass read every source and skipped nothing.
    pub complete: bool,
    /// The reason the pass was not complete, when it was not.
    pub unreadable: Option<String>,
}

pub fn recorded_identity(record: &SeatRecord) -> Option<&str> {
    record
        .rest
        .get("session_pid_identity")
        .and_then(Value::as_str)
}

pub struct ProgramInputs<'a> {
    /// The seat's name.
    pub seat: &'a str,
    /// Its record.
    pub record: &'a SeatRecord,
    /// The rows the census filed under this seat, and whether the pass was whole.
    pub processes: &'a ProcessView,
    /// EVERY row of the same pass: a session holder with no seat name, and a main no seat names, are found here.
    pub everyone: &'a [ProcessRow],
    /// The census's read of the seat's live session (`Seats._session`).
    pub session: Option<&'a str>,
    /// The pane binding.
    pub pane: &'a PaneView,
    /// The stat reader for the recorded process.
    pub source: &'a dyn StatSource,
    /// The coordinator's state: None when the record names no `driver_state`, Err(why) when it will not read.
    pub driver: Option<Result<(), String>>,
    /// The sessions the chat roster's rows claim; None when the roster did not read (then a Claude main no seat names
    /// blinds a proof of absence).
    pub claimed: Option<&'a BTreeSet<String>>,
    /// The process names a vendor seat's CLI runs under ([`crate::census::vendor_names`]); none when it names no program.
    pub vendor_names: Vec<String>,
}

static NO_SESSIONS: BTreeSet<String> = BTreeSet::new();

impl<'a> ProgramInputs<'a> {
    /// The inputs a caller holding only this seat's rows has: no other row, no session read, no coordinator, an
    /// empty roster claim.
    pub fn of(record: &'a SeatRecord, processes: &'a ProcessView, pane: &'a PaneView, source: &'a dyn StatSource) -> Self {
        Self {
            seat: record.seat.as_deref().unwrap_or_default(),
            record,
            processes,
            everyone: &[],
            session: None,
            pane,
            source,
            driver: None,
            claimed: Some(&NO_SESSIONS),
            vendor_names: Vec::new(),
        }
    }
}

fn may_be(row: &ProcessRow, record: &SeatRecord) -> bool {
    if record.harness.as_deref() == Some(HARNESS_VENDOR_CLI) {
        return false;
    }
    let mine = record.rest.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty());
    match (mine, row.home.as_deref().filter(|h| !h.is_empty())) {
        (Some(mine), Some(theirs)) => realpath(mine) == realpath(theirs),
        _ => true,
    }
}

/// `os.path.realpath` for the comparison: a path that does not resolve compares as written.
fn realpath(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
}

pub fn program(inputs: &ProgramInputs<'_>) -> Liveness {
    let record = inputs.record;
    let seat = inputs.seat;
    if let (Some(pid), Some(identity)) = (record.session_pid.filter(|pid| *pid > 0), recorded_identity(record)) {
        match alive(inputs.source, pid, Some(identity)) {
            Some(true) => return Liveness::Running { why: format!("its recorded process {pid} is alive and is the same process") },
            None => {
                return Liveness::Unknown {
                    why: format!("its recorded process {pid}'s stat would not read, which proves nothing about it"),
                }
            }
            Some(false) => {}
        }
    }
    if !inputs.processes.rows.is_empty() {
        match own_window(record, &inputs.processes.rows) {
            Err(ambiguous) => return Liveness::Unknown { why: format!("{ambiguous}; `fleet seat where {seat}` lists them") },
            Ok(mine) if !mine.is_empty() => {
                return Liveness::Running { why: "the process census finds a live process under this seat".to_owned() }
            }
            Ok(_) => {}
        }
    }
    let own = record.session.as_deref().filter(|s| !s.is_empty()).or(inputs.session.filter(|s| !s.is_empty()));
    let holding: Vec<&ProcessRow> = inputs
        .everyone
        .iter()
        .filter(|row| !row.child && !row.headless && row.session.is_some() && row.session.as_deref() == own)
        .collect();
    if let Some(outside) = holding.iter().find(|row| row.seat.as_deref().is_none_or(str::is_empty)) {
        return Liveness::Running {
            why: format!(
                "it runs outside its fleet start (session matches): process {} resumes session {} with no seat name; adopt with `fleet seat rebind {seat} --apply`, or `fleet seat relaunch {seat}` restarts it as the seat",
                outside.pid,
                outside.session.as_deref().unwrap_or_default()
            ),
        };
    }
    if !holding.is_empty() {
        return Liveness::Running { why: "the process census finds a live process holding this seat's session".to_owned() };
    }
    if inputs.pane.live {
        return Liveness::Running {
            why: format!("its pane {} is live on its host", inputs.pane.handle.as_deref().unwrap_or("None")),
        };
    }
    if let Some(Err(why)) = &inputs.driver {
        return Liveness::Unknown { why: why.clone() };
    }
    let mains: Vec<&ProcessRow> = inputs
        .everyone
        .iter()
        .filter(|row| row.cli == "claude" && row.seat.as_deref().is_none_or(str::is_empty) && !row.child && !row.headless)
        .collect();
    let blind = !mains.is_empty() && inputs.claimed.is_none();
    let claimed = inputs.claimed.unwrap_or(&NO_SESSIONS);
    let mut unattributed = if blind {
        0
    } else {
        mains
            .iter()
            .filter(|row| row.session.as_deref().is_none_or(|s| s.is_empty() || !claimed.contains(s)))
            .filter(|row| may_be(row, record))
            .count()
    };
    if record.harness.as_deref() == Some(HARNESS_VENDOR_CLI) {
        let names = &inputs.vendor_names;
        unattributed += inputs
            .everyone
            .iter()
            .filter(|row| {
                row.cli == "vendor"
                    && row.seat.as_deref().is_none_or(str::is_empty)
                    && !row.child
                    && !row.headless
                    && (names.is_empty() || row.comm.as_ref().is_some_and(|c| names.contains(c)))
            })
            .count();
    }
    if let Some(error) = &inputs.pane.error {
        return Liveness::Unknown { why: error.clone() };
    }
    if !inputs.processes.complete || unattributed > 0 || blind {
        let why = if unattributed > 0 {
            "a process no seat names may be this seat".to_owned()
        } else {
            inputs.processes.unreadable.clone().unwrap_or_else(|| "the process census was incomplete".to_owned())
        };
        return Liveness::Unknown { why };
    }
    Liveness::NotRunning { why: "a complete process census and its pane host find no process under this seat".to_owned() }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn parse_until_rejects_multibyte_utf8_suffix_without_panicking() {
        for bad in ["5é", "10⏱", "é", "30μ"] {
            let (epoch, why) = parse_until(bad, 1_700_000_000.0);
            assert!(epoch.is_none(), "expected refusal for {bad:?}, got {epoch:?}");
            assert!(why.is_some(), "expected refusal message for {bad:?}");
        }
    }
}
