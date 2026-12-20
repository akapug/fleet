//! This module owns the DECISION half of the lifecycle verbs: the start gate (`may_start`), the stop
//! set (`stop_plan`), the rebind verdict (`rebind_verdict`), the liveness state machine (`program`),
//! the rest record and its hold, the freeze record read, the wall-park custody validation and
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
//! distinct values; [`Start`] refuses a running seat, admits a not-running one, and refuses-as-
//! unknown a seat it could not read. A pid absent from a census that did not read complete is
//! [`Liveness::Unknown`], never [`Liveness::NotRunning`]. No `unwrap_or` turns an unreadable read
//! into an ordinary one; the only way to ask "definitely not running" is to match `NotRunning`.
//!
//! ## What this module deliberately does NOT cover (named, so a caller is not lied to)
//!
//! ## Settings

use crate::wake::rest::{describe_down, over, phrase, RestRecord};
use crate::{Fact, SeatRecord};
use fleetd_infra::crypto::sha256_hex;
use serde::Serialize;
use serde_json::Value;
use std::io;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};


pub const RUNNING: &str = "running";
pub const NOT_RUNNING: &str = "gone";
pub const PROC_PREFIX: &str = "proc:";

pub const FREEZE_RECORD_DIR: &str = "freeze";
pub const EXIT_WAIT_S: u64 = 30;
pub const REST_UNITS: [(&str, u64); 4] = [("s", 1), ("m", 60), ("h", 3600), ("d", 86400)];
pub const PARK_PHASES: [&str; 7] = ["parking", "parked", "wake_due", "waking", "unknown", "woken", "cancelled"];
pub const PARK_TERMINAL: [&str; 2] = ["woken", "cancelled"];
pub const PARK_HOLDS: [&str; 3] = ["freeze", "stop", "watch"];
pub const PARK_IDENTITY: [&str; 7] = ["seat", "session", "config_home", "worktree", "harness", "pane_host", "handle"];
pub const PARK_VENDOR_IDENTITY: [&str; 13] = [
    "seat", "worktree", "harness", "pane_host", "handle", "agent_cmd", "cli",
    "process", "model", "repo", "require_cmd", "driver_state", "node",
];
pub const PARK_VENDOR_REQUIRED: [&str; 4] = ["seat", "harness", "pane_host", "handle"];
pub const PARK_VENDOR_COMMAND: [&str; 3] = ["agent_cmd", "cli", "process"];
pub const PARK_FIELD: &str = "wall_park";
pub const HARNESS_VENDOR_CLI: &str = "vendor-cli";
pub const PARK_UNKNOWN: &str = "wall park custody UNKNOWN";
pub const PARK_EPISODE_UNKNOWN: &str = "wall park episode identity UNKNOWN";
/// How many characters of an episode id fleet prints when it names one in a line (the agy pass's wall park line, the
/// autoswitch's `WOULD lift episode`). One spelling for the printed id and for the `--episode` word a reader copies back:
/// the verb takes what fleet showed it ([`crate::wallpark::names`]).
pub const SHORT_ID: usize = 12;

/// An episode id as fleet prints it: its first [`SHORT_ID`] characters.
pub fn short_id(id: &str) -> String {
    id.chars().take(SHORT_ID).collect()
}

fn obj_str<'a>(m: &'a serde_json::Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn val_str<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(Value::as_str) }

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

pub fn birth_identity(source: &dyn StatSource, pid: i64, expected: Option<u64>) -> Option<String> {
    if pid <= 0 { return None; }
    match source.stat(pid) {
        StatRead::Read(birth) if expected.is_none_or(|want| want == birth.starttime) => Some(proc_identity(birth.starttime)),
        _ => None,
    }
}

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
}

fn row_session(row: &ProcessRow) -> Option<&str> {
    if row.session.is_some() || row.cli != "vendor" { row.session.as_deref() } else { None }
}

/// The session and the pid are resolved SEPARATELY and never unioned. Both resolve to the same row is that row;
/// both to different rows is `Err(why)` naming both; one resolves is that row; neither resolves is the seat's own
/// only when the home has exactly one window. `rows` is empty whenever `why` is set: a caller that ignores the
/// reason gets no window, never a guess.
pub fn own_window(record: &SeatRecord, rows: &[ProcessRow]) -> Result<Vec<i64>, String> {
    let evidence = WindowEvidence::of(record);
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
    crate::duty::read_settings_map(global_dir)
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
    let bytes = match fleetd_infra::fs::read_regular(&path) {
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


#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    /// `phase`.
    pub phase: String,
    /// `id`.
    pub id: String,
    /// `hold` — one of [`PARK_HOLDS`].
    pub hold: String,
}

pub fn park_binding(record: &Value) -> serde_json::Map<String, Value> {
    if val_str(record, "harness") == Some(HARNESS_VENDOR_CLI) {
        PARK_VENDOR_IDENTITY.iter().filter_map(|&k| {
            record.get(k).filter(|v| v.as_str().is_some_and(|t| !t.is_empty())).map(|v| (k.to_owned(), v.clone()))
        }).collect()
    } else {
        PARK_IDENTITY.iter().map(|&k| (k.to_owned(), record.get(k).cloned().unwrap_or(Value::Null))).collect()
    }
}

pub fn episode_id(binding: &Value, process: &Value, reset_at: &Value) -> Option<String> {
    let document = Value::Array(vec![binding.clone(), process.clone(), reset_at.clone()]);
    let bytes = python_json_bytes(&document)?;
    Some(sha256_hex(&bytes))
}

/// Serialize `value` to Python `json.dumps(..., sort_keys=True)` bytes, or `None` when a value cannot be
/// spelled byte-for-byte by [`PythonFormatter`].
fn python_json_bytes(value: &Value) -> Option<Vec<u8>> {
    ensure_python_spellable(value)?;
    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, PythonFormatter);
    value.serialize(&mut serializer).ok()?;
    Some(out)
}

/// Walk `value` and refuse anything [`PythonFormatter`] cannot reproduce as Python's `json.dumps` would:
/// a string with a non-ASCII character (Python escapes it, serde_json does not), or a float outside the
/// plain band or not finite. Integers, bools, null and nested arrays/objects are all fine.
fn ensure_python_spellable(value: &Value) -> Option<()> {
    match value {
        Value::String(text) => {
            if !text.is_ascii() {
                return None;
            }
        }
        Value::Number(number) => {
            if number.is_f64() {
                py_float(number.as_f64()?)?;
            }
        }
        Value::Array(items) => items.iter().try_for_each(ensure_python_spellable)?,
        Value::Object(map) => map.values().try_for_each(ensure_python_spellable)?,
        Value::Null | Value::Bool(_) => {}
    }
    Some(())
}

/// A `serde_json` formatter that writes Python's `json.dumps` default separators (`", "` between items,
/// `": "` after a key) and Python's `repr` for a finite float in its plain band. Everything else — string
/// escaping, the object/array grammar, integers — is `serde_json`'s own, so no JSON is hand-rolled.
struct PythonFormatter;

impl serde_json::ser::Formatter for PythonFormatter {
    fn begin_array_value<W>(&mut self, writer: &mut W, first: bool) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        if !first {
            writer.write_all(b", ")?;
        }
        Ok(())
    }

    fn begin_object_key<W>(&mut self, writer: &mut W, first: bool) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W>(&mut self, writer: &mut W) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        writer.write_all(b": ")
    }

    fn write_f64<W>(&mut self, writer: &mut W, value: f64) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        match py_float(value) {
            Some(text) => writer.write_all(text.as_bytes()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "float outside Python json's plain band",
            )),
        }
    }
}

/// Python's `repr` for a finite float, for the plain-decimal band Python prints without an exponent.
/// Outside that band (or for a non-finite value) this refuses, so an id is never hashed over
/// different bytes.
fn py_float(value: f64) -> Option<String> {
    if !value.is_finite() { return None; }
    if value == 0.0 { return Some(if value.is_sign_negative() { "-0.0" } else { "0.0" }.to_owned()); }
    if value.abs() >= 1e16 || value.abs() < 1e-4 { return None; }
    let rendered = format!("{value}");
    if rendered.contains(['e', 'E']) { return None; }
    Some(if rendered.contains('.') { rendered } else { format!("{rendered}.0") })
}

fn binding_ok(bound: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    bound.len() == keys.len() && keys.iter().all(|k| obj_str(bound, k).is_some_and(|t| !t.is_empty()))
}

pub fn vendor_binding_ok(bound: &serde_json::Map<String, Value>) -> bool {
    let has = |key: &str| bound.get(key).is_some_and(Value::is_string);
    PARK_VENDOR_REQUIRED.iter().all(|k| has(k))
        && PARK_VENDOR_COMMAND.iter().any(|k| has(k))
        && bound.values().all(|v| v.as_str().is_some_and(|t| !t.is_empty()))
}

pub fn episode(record: &Value) -> Result<Option<Episode>, String> {
    let Some(held) = record.get(PARK_FIELD) else { return Ok(None); };
    let object = held.as_object().ok_or_else(|| PARK_UNKNOWN.to_owned())?;
    let vendor = val_str(record, "harness") == Some(HARNESS_VENDOR_CLI);
    let phase = obj_str(object, "phase");
    let id = obj_str(object, "id").filter(|id| !id.is_empty());
    let bound = object.get("binding").and_then(Value::as_object);
    let schema: &[&str] = if vendor { &PARK_VENDOR_IDENTITY } else { &PARK_IDENTITY };
    let bound_ok = bound.is_some_and(|b| {
        b.keys().all(|k| schema.contains(&k.as_str())) && if vendor { vendor_binding_ok(b) } else { binding_ok(b, &PARK_IDENTITY) }
    });
    let process_ok = object.get("process").and_then(Value::as_object).is_some_and(|p| {
        p.get("pid").and_then(Value::as_i64).is_some_and(|pid| pid > 0)
            && p.get("starttime").and_then(Value::as_i64).is_some_and(|start| start >= 0)
    });
    let reset_ok = object.get("reset_at").and_then(Value::as_f64).is_some_and(|r| r > 0.0 && r.is_finite());
    let hold = obj_str(object, "hold");
    let hold_ok = hold.is_some_and(|h| PARK_HOLDS.contains(&h));
    let seat_ok = bound.is_some_and(|b| obj_str(b, "seat") == val_str(record, "seat"));
    if phase.is_none_or(|p| !PARK_PHASES.contains(&p)) || id.is_none() || !bound_ok || !seat_ok || !process_ok || !reset_ok || !hold_ok {
        return Err(PARK_UNKNOWN.to_owned());
    }
    let computed = episode_id(
        object.get("binding").unwrap_or(&Value::Null),
        object.get("process").unwrap_or(&Value::Null),
        object.get("reset_at").unwrap_or(&Value::Null),
    );
    if computed.as_deref() != id { return Err(PARK_EPISODE_UNKNOWN.to_owned()); }
    Ok(Some(Episode {
        phase: phase.unwrap_or_default().to_owned(),
        id: id.unwrap_or_default().to_owned(),
        hold: hold.unwrap_or_default().to_owned(),
    }))
}

/// The record's wall episode with one binding word re-spelled, its id re-hashed over the moved binding, so the episode still reads as this seat's after the record moves: `fleet seat set --cwd` moves `worktree`, `fleet seat rename` moves `seat` (which [`episode`] holds to the record's own `seat`; a rename that left it on the old name read as custody UNKNOWN).
pub fn rebind_episode(
    record: &serde_json::Map<String, Value>,
    key: &str,
    to: &str,
) -> Result<Option<serde_json::Map<String, Value>>, String> {
    let Some(held) = episode(&Value::Object(record.clone()))? else { return Ok(None) };
    if !PARK_TERMINAL.contains(&held.phase.as_str()) && !matches!(held.phase.as_str(), "parked" | "wake_due") {
        return Err(format!("its wall episode is {}, an in-flight effect that needs reconciliation before its seat moves", held.phase));
    }
    let mut park = record.get(PARK_FIELD).and_then(Value::as_object).cloned().unwrap_or_default();
    let mut bound = park.get("binding").and_then(Value::as_object).cloned().unwrap_or_default();
    bound.insert(key.to_owned(), Value::String(to.to_owned()));
    let bound = Value::Object(bound);
    let id = episode_id(&bound, park.get("process").unwrap_or(&Value::Null), park.get("reset_at").unwrap_or(&Value::Null))
        .ok_or_else(|| "wall park episode identity cannot be spelled".to_owned())?;
    park.insert("binding".into(), bound);
    park.insert("id".into(), Value::String(id));
    Ok(Some(park))
}

/// A wall episode a rename left behind, re-bound: an ENDED episode (`woken`/`cancelled`) whose `binding.seat` is a name
/// `is_former` owns as THIS seat's former name, re-bound to the record's own `seat` through [`rebind_episode`] (judged as
/// the episode validated under that name, so a binding that drifted in any other key stays a fault). Renames before
/// the rename re-bound the episode left exactly this shape, and [`episode`] reads it UNKNOWN. -> (the former name, the
/// healed episode); None for a record that validates, has no episode, holds a live or in-flight one, or names a seat
/// `is_former` does not own, all of which stay as they are. `is_former` is asked only for the one name, and only after
/// every cheaper test passed.
pub fn heal_renamed_episode(
    record: &serde_json::Map<String, Value>,
    is_former: &mut dyn FnMut(&str) -> bool,
) -> Option<(String, serde_json::Map<String, Value>)> {
    let park = record.get(PARK_FIELD)?.as_object()?;
    if !obj_str(park, "phase").is_some_and(|p| PARK_TERMINAL.contains(&p)) { return None; }
    let current = obj_str(record, "seat")?;
    let bound = park.get("binding").and_then(Value::as_object).and_then(|b| obj_str(b, "seat"))?;
    if bound.eq_ignore_ascii_case(current) || episode(&Value::Object(record.clone())).is_ok() || !is_former(bound) { return None; }
    let mut then = record.clone();
    then.insert("seat".into(), Value::String(bound.to_owned()));
    rebind_episode(&then, "seat", current).ok().flatten().map(|held| (bound.to_owned(), held))
}

pub fn admission_reason(record: &Value) -> Result<Option<String>, String> {
    let Some(held) = episode(record)? else { return Ok(None); };
    if PARK_TERMINAL.contains(&held.phase.as_str()) { return Ok(None); }
    Ok(Some(format!("seat wall park {} is {}; unpark releases only this machine hold", held.id, held.phase)))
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


/// The start gate's answer. `Admitted` is the ONLY value that starts a seat; every other value names
/// what stopped it, and `Unknown` is distinct from `AlreadyRunning` and from `Held`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// The seat may start.
    Admitted {
        /// The measured reason (a complete census found nothing running).
        why: String,
    },
    /// A measured live process or pane holds the seat.
    AlreadyRunning {
        /// The measured reason.
        why: String,
    },
    /// Could not be determined whether the seat runs; a start would risk a second process.
    Unknown {
        /// What could not be read.
        why: String,
    },
    /// A policy hold stands (a park, a desired-down mark, a rest).
    Held {
        /// The hold, in words.
        why: String,
    },
}

/// Everything the start gate reads. Each field is current custody, read at the boundary.
#[derive(Debug, Clone)]
pub struct StartInputs<'a> {
    /// The seat's record. A record that will not read refuses the start.
    pub record: Result<&'a SeatRecord, String>,
    /// The rest reading.
    pub rest: &'a RestReading,
    /// The wall-park admission reason (`Ok(None)` admits).
    pub park: Result<Option<String>, String>,
    /// The liveness answer.
    pub liveness: Liveness,
    /// `now`, for the rest horizon.
    pub now: f64,
}

pub fn may_start(inputs: &StartInputs<'_>) -> Start {
    let record = match &inputs.record {
        Ok(record) => *record,
        Err(why) => return Start::Unknown { why: format!("seat record UNKNOWN at launch boundary: {why}") },
    };
    match &inputs.park {
        Ok(None) => {}
        Ok(Some(reason)) => return Start::Held { why: reason.clone() },
        Err(why) => return Start::Unknown { why: why.clone() },
    }
    let seat = record.seat.as_deref().unwrap_or_default();
    if let Some(down) = down_of(record) {
        return Start::Held { why: format!("{seat} is {}; `fleet seat up {seat}` clears it", describe_down(&down)) };
    }
    match inputs.rest {
        RestReading::Unreadable(why) => return Start::Held { why: format!("the rest record for {seat} will not read ({why})") },
        RestReading::Read(Some(rest)) if !over(rest, inputs.now) => {
            return Start::Held { why: format!("{seat} is {}; `fleet seat rest {seat} --end` ends it", phrase(rest)) };
        }
        RestReading::Read(_) => {}
    }
    match &inputs.liveness {
        Liveness::Running { why } => Start::AlreadyRunning { why: why.clone() },
        Liveness::Unknown { why } => Start::Unknown { why: why.clone() },
        Liveness::NotRunning { why } => Start::Admitted { why: why.clone() },
    }
}


/// What a stop ends: the pids it proved are the seat's, and whether it had anything at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopPlan {
    /// The pids the kernel is waited on for.
    pub pids: Vec<i64>,
    /// Whether the seat had a pane or a process at all.
    pub had: bool,
}

pub fn stop_plan(record: &SeatRecord, processes: &ProcessView, pane_live: bool) -> Result<StopPlan, String> {
    if !processes.complete {
        return Err(format!(
            "the process set of {} is UNKNOWN: {}",
            record.seat.as_deref().unwrap_or_default(),
            processes.unreadable.as_deref().unwrap_or("the process census did not read whole")
        ));
    }
    let mine = own_window(record, &processes.rows)?;
    Ok(StopPlan { had: pane_live || !mine.is_empty(), pids: mine })
}


/// What a rebind of a seat whose recorded handle is live should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rebind {
    /// The handle is live AND the recorded process is the same process (or none recorded).
    Current {
        /// The live handle.
        handle: String,
    },
    /// The handle is live but the recorded process is gone: a stale process, NOT "current".
    Stale {
        /// The live handle.
        handle: String,
        /// Why the recorded process is not the seat's.
        why: String,
    },
    /// The recorded process could not be judged; write nothing.
    Unknown {
        /// What could not be read.
        why: String,
    },
}

pub fn rebind_verdict(record: &SeatRecord, handle: &str, source: &dyn StatSource) -> Rebind {
    let Some(pid) = record.session_pid else { return Rebind::Current { handle: handle.to_owned() }; };
    match alive(source, pid, recorded_identity(record)) {
        Some(true) => Rebind::Current { handle: handle.to_owned() },
        None => Rebind::Unknown { why: format!("its recorded process {pid}'s stat would not read") },
        Some(false) => Rebind::Stale { handle: handle.to_owned(), why: format!("its recorded process {pid} is gone") },
    }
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
