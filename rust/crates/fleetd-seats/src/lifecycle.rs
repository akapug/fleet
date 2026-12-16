//! `lifecycle` — B1 lifecycle verbs (MAP.md section 4, budget 2,800).
//!
//! This module owns the DECISION half of the lifecycle verbs: the start gate (`may_start`), the stop
//! set (`stop_plan`), the rebind verdict (`rebind_verdict`), the liveness state machine (`program`),
//! the rest record and its hold, the freeze record read, the wall-park custody validation and
//! admission, and the entry shim's session question. The mutating half of add/launch/relaunch/
//! resume/park/thaw/freeze/stop/rehome/set/who/list — the process spawn, the pane, the cgroup freeze,
//! the store writes — is `recipe`/`host`/`sessions`/`fold` and the store layer; each is named under
//! "What this module deliberately does NOT cover" below, so a caller is never told a verb runs here
//! when only its gate does.
//!
//! ## What is ported, with citations (gen3 `akapug/fleet-rebuild` @ `062f85248d`)
//!
//! Every expected value in `tests/lifecycle_cases.json` was produced by RUNNING the gen3 function
//! named here over the same input (DECISIONS.md: a black-box expected value comes from executing
//! gen3's own code or citing the line that decides it), never from reading its assertions.
//!
//! - **process identity** — `fleetd/seats/procs.py` `_read_stat` (103-121), `alive` (226-241),
//!   `birth_identity` (216-223). `alive` answers `Some(true)`, `Some(false)`, or `None`; `None` is
//!   "the stat would not read, which proves nothing", never "gone" (11-26: an unread stat read as
//!   gone let the gc census call a live seat's process dead).
//! - **the seat's own window** — `fleetd/seats/proctree.py` `windows` (164-172), `own_window`
//!   (175-229), `_row_session` (232-243). Two pieces of evidence (session, pid) are resolved
//!   SEPARATELY, never unioned: a union would hand the caller two windows and call it one, and the
//!   caller stops a pane.
//! - **rest records** — the record is `wake::rest` (gen3 `fleetd/seats/rest.py`, its one model); here
//!   `parse_until` (133), the path (`path` 32, the `seats.rest_dir` setting), and the hold
//!   `SeatVerbs._standing_rest` (`verbs.py:2303`), where a rest record that will not read HOLDS the seat.
//! - **timestamps** — `fleetd/pk.py` `epoch_ts` (98), `parse_ts_epoch` (327): three authored shapes
//!   (full seconds, omitted seconds, date only), a trailing `Z`, and `T24:00` meaning the next
//!   midnight.
//! - **freeze records** — `fleetd/seats/freezeverb.py` `record_dir` (67), `record_path` (71),
//!   `read` (81): a record that exists and will not read is UNKNOWN to its readers, never absent.
//! - **wall-park custody** — `fleetd/seats/wallpark.py` `PHASES` (23), `TERMINAL` (24),
//!   `IDENTITY` (25), `binding` (50), `_episode_id` (60), `episode` (78), `admission_reason` (140).
//!   A parked seat must not start, and a custody record that will not validate holds it too.
//! - **the entry shim's question** — `fleetd/seats/restorelaunch.py` `session_of` (47).
//! - **the start gate** — `fleetd/seats/verbs.py` `_refusal` (2254), `_standing_rest` (2303): the
//!   order parked -> down -> resting -> already-running, each read current custody.
//! - **the stop set** — `fleetd/seats/verbs.py` `_stop_pane` (3038): the seat's own window, never a
//!   sibling window on the same home; an ambiguous window refuses and names the door.
//! - **the rebind fast path** — `fleetd/seats/verbs.py` `_refresh_process` (3807), the 12-03
//!   hotfix after the 00:13 PT reboot: a live handle with a dead recorded process is NOT "current".
//! - **liveness** — `fleetd/seats/state.py` `_program` (846-927): the `running` / `gone` / UNKNOWN
//!   fact that `state`'s rule reads. `Unknown` is its own answer.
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
//! - **Starting a process, and its recipe.** env, argv, config-home render, MCP, sandbox and the
//!   proxy start are `recipe`'s; this module decides *whether* a start is admitted, not *how* it is
//!   built. `add`/`launch`/`resume`/`relaunch` therefore land here as admission decisions only.
//! - **Pane hosts.** Placement, reattach and the host inventory are `host`'s; this module reads a
//!   pane's liveness through [`PaneView`] and never dials a host.
//! - **The process census.** The walk, the harness classifier and the `Seats::Known/Unknown` shape
//!   are `census`'s. This module reads a [`ProcessRow`] projection and names the dependency rather
//!   than editing that module. `From<&census::Row> for ProcessRow` is the one adapter when it lands.
//! - **A vendor row's family session proof** (`_row_session`'s `harness.live_session` branch,
//!   `proctree.py:242-243`) is `recipe`/`sessions`'s; a vendor row with no session of its own reads
//!   as no session here, which is exactly what the fixture records for the non-vendor rows.
//! - **`succeed`** (succession, `succeed.py`) is a journaled multi-store transaction and is a later
//!   slice; this module carries none of it.
//! - **The proxy-start branch of `_refusal`** (`verbs.py:2270-2290`) is `recipe`'s, and is named as
//!   not covered rather than half-built here.
//! - **The freeze DEADMAN and the cgroup freezer** (`freezeverb.py:212-445`) belong to the host and
//!   cgroup layers; this module reads and writes the freeze RECORD only.
//!
//! ## Settings
//!
//! No limit is a literal: each default is a named constant carrying the gen3 setting key it mirrors,
//! and every function takes the value it needs as a parameter.

use crate::wake::rest::{describe_down, over, phrase, RestRecord};
use crate::{Fact, SeatRecord};
use fleetd_infra::crypto::sha256_hex;
use serde::Serialize;
use serde_json::Value;
use std::io;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------------------------
// The words gen3 spells, kept exactly (a reader parses them).
// ---------------------------------------------------------------------------------------------

/// The liveness word a `state` fact carries (`state.py:32`).
pub const RUNNING: &str = "running";
/// The liveness word for a seat proven absent (`state.py:32`).
pub const NOT_RUNNING: &str = "gone";
/// The prefix of a recorded process identity (`procs.py:221`).
pub const PROC_PREFIX: &str = "proc:";

/// gen3 `freezeverb.py:292` `proxy.freeze_record_dir` default.
pub const FREEZE_RECORD_DIR: &str = "freeze";
/// gen3 `seats.exit_wait_s` default (`defaults.d/seats.json:1704`): seconds a stop waits on the
/// kernel for a process to go.
pub const EXIT_WAIT_S: u64 = 30;
/// gen3 `rest.py:27` `DURATION`.
pub const REST_UNITS: [(&str, u64); 4] = [("s", 1), ("m", 60), ("h", 3600), ("d", 86400)];
/// gen3 `wallpark.py:23` `PHASES`.
pub const PARK_PHASES: [&str; 7] = ["parking", "parked", "wake_due", "waking", "unknown", "woken", "cancelled"];
/// gen3 `wallpark.py:24` `TERMINAL`: phases that hold nothing.
pub const PARK_TERMINAL: [&str; 2] = ["woken", "cancelled"];
/// gen3 `wallpark.py` `HOLDS`: what a park holds. `watch` (gen3 b775eb6686ae, task/13161) holds nothing: a refused
/// freeze over a seat not proven between turns stays parked on its dated reset instead of closing cancelled.
pub const PARK_HOLDS: [&str; 3] = ["freeze", "stop", "watch"];
/// gen3 `wallpark.py:25` `IDENTITY`.
pub const PARK_IDENTITY: [&str; 7] = ["seat", "session", "config_home", "worktree", "harness", "pane_host", "handle"];
/// gen3 `wallpark.py:32` `VENDOR_IDENTITY`.
pub const PARK_VENDOR_IDENTITY: [&str; 13] = [
    "seat", "worktree", "harness", "pane_host", "handle", "agent_cmd", "cli",
    "process", "model", "repo", "require_cmd", "driver_state", "node",
];
/// gen3 `wallpark.py:34` `VENDOR_REQUIRED`.
pub const PARK_VENDOR_REQUIRED: [&str; 4] = ["seat", "harness", "pane_host", "handle"];
/// gen3 `wallpark.py:35` `VENDOR_COMMAND`.
pub const PARK_VENDOR_COMMAND: [&str; 3] = ["agent_cmd", "cli", "process"];
/// gen3 `wallpark.py:22` `FIELD`.
pub const PARK_FIELD: &str = "wall_park";
/// gen3 `harnesses.py:23` `VENDOR_CLI`.
pub const HARNESS_VENDOR_CLI: &str = "vendor-cli";
/// The refusal text `wallpark.py:99` raises for custody that will not validate.
pub const PARK_UNKNOWN: &str = "wall park custody UNKNOWN";
/// The refusal text `wallpark.py:103` raises for an id that does not match.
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

/// The transcript id shape the shim accepts (`restorelaunch.py:41` `UUID`): the canonical lowercase UUID.
pub use crate::sessions::is_valid_session_id as is_session_uuid;

// ---------------------------------------------------------------------------------------------
// Timestamps: gen3 `pk.epoch_ts` (98) and `pk.parse_ts_epoch` (327).
// ---------------------------------------------------------------------------------------------

/// One UTC epoch -> Fleet's timestamp spelling (`pk.py:98` `epoch_ts`), or `None` for an instant the
/// reader could not render (gen3 raises `OverflowError`/`OSError` there, which callers refuse on).
pub fn epoch_ts(epoch: f64) -> Option<String> {
    if !epoch.is_finite() { return None; }
    let whole = epoch.floor();
    if !(-62_135_596_800.0..=253_402_300_799.0).contains(&whole) {
        return None;
    }
    Some(fleetd_infra::time::epoch_ts(whole as i64))
}

/// One Fleet timestamp -> UTC epoch seconds (`pk.py:327` `parse_ts_epoch`), or `None`.
pub use fleetd_infra::time::parse_ts_epoch;

// ---------------------------------------------------------------------------------------------
// Process identity: gen3 `procs.py` `_read_stat` (103), `alive` (226), `birth_identity` (216).
// ---------------------------------------------------------------------------------------------

/// The two stat fields identity needs: the process start time, and the state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatBirth {
    /// Field 22 of `/proc/<pid>/stat`, in clock ticks (`procs.py:120`).
    pub starttime: u64,
}

/// What one stat read answered. `Gone` is a PROOF (no entry, or a zombie); `Unread` proves nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatRead {
    /// The process's birth, read.
    Read(StatBirth),
    /// The pid is proven gone (no entry, or a zombie only its parent's wait keeps).
    Gone,
    /// The file would not open or parse: no answer, never the process's absence (`procs.py:99`).
    Unread,
}

/// A `/proc` stat reader. [`RealStat`] reads the real tree; a test one answers from memory, so every
/// identity decision is proven without a live process. This is the seam `census`'s `ProcFs` fills
/// when it lands; it is declared here only because that module is another lane's file.
pub trait StatSource {
    /// Read one pid's birth (`procs.py:103-121`).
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
        // No-follow and bounded: a link in the stat's place (dangling or not) is an error, never the process's absence
        // (seats-failopen r2: a headless pane whose stat will not read is UNKNOWN, never a dead one).
        let raw = match fleetd_infra::fs::read_no_follow(&self.root.join(pid.to_string()).join("stat"), STAT_READ_MAX_BYTES, false) {
            Ok((raw, _)) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) => return StatRead::Gone,
            Err(_) => return StatRead::Unread,
        };
        // One stat parser, the census's (gen3 procs.py `_read_stat`): a zombie is a process PROVEN gone, which only its
        // parent's wait keeps listed, and only a stat that will not parse is no answer. 12-10: this reader called a
        // zombie Unread, so a headless pane whose command exited before its start read the stat was refused as
        // UNKNOWN (fleetd-seats host_teeth::headless_tail_reads_the_recorded_log, red under a loaded suite).
        match crate::census::read_stat(&raw) {
            Some(Some(stat)) => StatRead::Read(StatBirth { starttime: stat.starttime }),
            Some(None) => StatRead::Gone,
            None => StatRead::Unread,
        }
    }
}

/// The canonical identity string for a birth (`procs.py:221`), `proc:<starttime>`.
pub fn proc_identity(starttime: u64) -> String { format!("{PROC_PREFIX}{starttime}") }

/// `procs.py:216` `birth_identity`: the identity only while the observed birth still lives and
/// (when `expected` is given) matches.
pub fn birth_identity(source: &dyn StatSource, pid: i64, expected: Option<u64>) -> Option<String> {
    if pid <= 0 { return None; }
    match source.stat(pid) {
        StatRead::Read(birth) if expected.is_none_or(|want| want == birth.starttime) => Some(proc_identity(birth.starttime)),
        _ => None,
    }
}

/// `procs.py:226` `alive`: is this exact process still running?
///
/// `Some(true)` — a live process whose birth matches `identity`. `Some(false)` — proven gone (no
/// entry, or a zombie). `None` — no way to say: the stat would not read, the pid is not a live pid,
/// or the record names no identity. A well-formed pid whose stat would not read is `None`, NEVER
/// `Some(false)` (the 11-26 class).
pub fn alive(source: &dyn StatSource, pid: i64, identity: Option<&str>) -> Option<bool> {
    if pid <= 0 { return None; }
    match source.stat(pid) {
        StatRead::Read(birth) => Some(identity? == proc_identity(birth.starttime)),
        StatRead::Gone => Some(false),
        StatRead::Unread => None,
    }
}

// ---------------------------------------------------------------------------------------------
// The seat's own window: gen3 `proctree.py` `windows` (164) and `own_window` (175).
// ---------------------------------------------------------------------------------------------

/// One census row's projection: the fields `own_window` reads. The real `Row` (with comm, kind,
/// home, cwd) lives in `census`; this is the slice lifecycle needs, and the adapter is one `From`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessRow {
    /// The pid.
    pub pid: i64,
    /// The session the harness's own hook filed, when the row carries one (`procs.py:414`).
    pub session: Option<String>,
    /// The pane handle the process's environ names (`procs.py` `PANE_ENV`).
    pub pane: Option<String>,
    /// A harness started under another harness row (`procs.py:918`).
    pub child: bool,
    /// A print run, or a stdin proven not a terminal (`procs.py:821`).
    pub headless: bool,
    /// `cli`: claude / codex / vendor (`procs.py:28`). A vendor row's own word is `vendor`.
    pub cli: &'static str,
    /// The seat the process's own environ names (`procs.py:902`).
    pub seat: Option<String>,
    /// The config home its provider resolves to (`procs.py:868`).
    pub home: Option<String>,
    /// Its comm (`/proc/<pid>/comm`).
    pub comm: Option<String>,
}

/// `proctree.py:164` `windows`: the live windows a census files under a seat — its main rows, one
/// per process, in pid order. A child and a headless helper are not windows.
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

/// The row's own session word (`proctree.py:232` `_row_session`). A non-vendor row's session is its
/// own; a vendor row with none reads as no session here (its family's lock proof is `recipe`'s, and
/// is named as not covered).
fn row_session(row: &ProcessRow) -> Option<&str> {
    if row.session.is_some() || row.cli != "vendor" { row.session.as_deref() } else { None }
}

/// `proctree.py:175` `own_window`: the ONE window that is this seat's, and why it cannot be told.
///
/// The session and the pid are resolved SEPARATELY and never unioned (11-18). Both resolve to the
/// same row is that row; both to different rows is `Err(why)` naming both; one resolves is that row;
/// neither resolves is the seat's own only when the home has exactly one window. `rows` is empty
/// whenever `why` is set: a caller that ignores the reason gets no window, never a guess.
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

// ---------------------------------------------------------------------------------------------
// Rest records: gen3 `rest.py`.
// ---------------------------------------------------------------------------------------------

// The rest record itself — its type, shape law, reader and writers — is `wake::rest`, the one model of the file
// (gen3 `rest.py`); this module keeps the start gate's view of it (`RestReading`, `read_rest`), the one path every
// reader and writer names (`rest_path`) and `--until`'s grammar (`parse_until`).

/// `rest.py:133` `parse_until`: `--until` is an ISO-8601 UTC instant or `NNs/NNm/NNh/NNd`.
/// `(Some(epoch), None)` on success, `(None, why)` on refusal.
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
    // Refuse durations too large for the record's timestamp readers (gen3 calls `epoch_ts` here and
    // refuses on its OverflowError).
    let Some(spelled) = epoch_ts(epoch) else { return bad_fmt(); };
    if epoch <= now { return (None, Some(format!("--until {spelled} is not in the future"))); }
    (Some(epoch), None)
}

/// `rest.py:27` `DURATION` = `\A(\d+)([smhd])\Z`, over the lowercased word -> `(count, factor_seconds)`.
fn parse_duration(lower: &str) -> Option<(u64, u64)> {
    if !lower.is_ascii() { return None; }
    let (digits, unit) = lower.split_at(lower.len().checked_sub(1)?);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let count: u64 = digits.parse().ok()?;
    let (_, factor) = REST_UNITS.iter().find(|(name, _)| *name == unit)?;
    Some((count, *factor))
}

/// `rest.py:335` `down_of` over a seat record (`wake::rest::down_of` is the law).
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

/// The setting naming the directory, under the fleet global dir, that holds one rest record per seat. Every
/// reader and writer of a rest record (the seat verbs, the wake census, the hooks' prompt hold, chat's held
/// line) resolves it through [`rest_dir`]; gen3 holds the same directory as a constant (`seats/rest.py:21`
/// `SUBDIR`, `hooks/hold.py` `_SUBDIR`), which is this key's shipped default.
pub const REST_DIR_KEY: &str = "seats.rest_dir";
/// gen3's rest directory, the shipped default of [`REST_DIR_KEY`].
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

/// The path of a seat's rest record: `<rest_dir>/<seat>.json` (`rest.py:32` `path`). The one path every rest
/// reader and writer names.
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

/// The seat's rest record as the start gate reads it (`verbs.py:2303` `_standing_rest`), through the one reader
/// (`wake::read::rest_record`, rest.py:94 `read`): UNREADABLE OWNER INTENT HOLDS WAKERS; it never becomes an expired rest.
pub fn read_rest(global_dir: &Path, seat: &str) -> RestReading {
    crate::wake::read::rest_record(global_dir, seat).into()
}

/// The seat-name grammar (`patterns.py:2` `SEAT_NAME_PATTERN`), never `.` or `..`.
pub fn valid_seat_name(seat: &str) -> bool {
    !matches!(seat, "." | "..")
        && (1..=64).contains(&seat.len())
        && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

// ---------------------------------------------------------------------------------------------
// Freeze records: gen3 `freezeverb.py` `read` (81).
// ---------------------------------------------------------------------------------------------

/// A freeze record, as its readers parse it (`freezeverb.py:39-40`).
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

/// `freezeverb.py:81` `read`: `(record, why)`. A record that exists and will not read is UNKNOWN to
/// its readers, never absent: a seat a deadman will thaw must never read as unfrozen (or the
/// reverse) from a broken read.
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
    // `pk.read_json(strict=True)` decodes JSON first and the shape law reads the value (`freezeverb.py:88`):
    // a document that parses but is not an object is "not a freeze record", never "will not read".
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

// ---------------------------------------------------------------------------------------------
// Wall-park custody: gen3 `wallpark.py`.
// ---------------------------------------------------------------------------------------------

/// A validated wall-park episode (`wallpark.py:78`).
#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    /// `phase`.
    pub phase: String,
    /// `id`.
    pub id: String,
    /// `hold` — one of [`PARK_HOLDS`].
    pub hold: String,
}

/// `wallpark.py:50` `binding`: the episode's identity words for this record's harness. A vendor CLI gets
/// the present non-empty string fields of [`PARK_VENDOR_IDENTITY`]; any other harness gets every
/// [`PARK_IDENTITY`] key with the value the record carries (`null` included) — gen3 writes
/// `{key: record.get(key) for key in IDENTITY}`.
pub fn park_binding(record: &Value) -> serde_json::Map<String, Value> {
    if val_str(record, "harness") == Some(HARNESS_VENDOR_CLI) {
        PARK_VENDOR_IDENTITY.iter().filter_map(|&k| {
            record.get(k).filter(|v| v.as_str().is_some_and(|t| !t.is_empty())).map(|v| (k.to_owned(), v.clone()))
        }).collect()
    } else {
        PARK_IDENTITY.iter().map(|&k| (k.to_owned(), record.get(k).cloned().unwrap_or(Value::Null))).collect()
    }
}

/// `wallpark.py:60` `_episode_id`: one hash of the binding, process and reset_at, used identically at
/// every site. The bytes are gen3's `json.dumps([binding, process, reset_at], sort_keys=True)`; a
/// record gen3 wrote must validate here at cutover, so the encoding is reproduced exactly. The JSON
/// grammar is `serde_json`'s (its `Map` is a sorted `BTreeMap`, == `sort_keys=True`, and its string
/// escaping matches Python's for ASCII); [`PythonFormatter`] sets only the two things Python's default
/// differs in — the separators `", "`/`": "` and the float repr. A value this cannot spell byte-for-byte
/// (a non-ASCII string, a float outside Python's plain band, a float that is not finite) refuses with
/// `None` rather than hash different bytes; the canonical encoder for hashed records belongs in the
/// base crate (`fleetd-infra` `json.rs` names that it does not do it yet), and is named as a dependency.
pub fn episode_id(binding: &Value, process: &Value, reset_at: &Value) -> Option<String> {
    let document = Value::Array(vec![binding.clone(), process.clone(), reset_at.clone()]);
    let bytes = python_json_bytes(&document)?;
    Some(sha256_hex(&bytes))
}

/// Serialize `value` to Python `json.dumps(..., sort_keys=True)` bytes, or `None` when a value cannot be
/// spelled byte-for-byte by [`PythonFormatter`].
///
/// DELIBERATELY NOT `fleetd_infra::json::encode_canonical`. gen3's `_episode_id`
/// (`fleetd/seats/wallpark.py:62`) is `sha256(json.dumps([binding, process, reset_at], sort_keys=True))`
/// with CPython's DEFAULT separators (`", "` / `": "`), not the compact form (`","` / `":"`).
/// `encode_canonical` is the compact primitive; swapping it here would change every `episode_id` in the
/// tree (measured: 0 of 3 fixture hashes match the compact form, all 3 match this encoder). Two encoders
/// can share grammar, float handling and key order and still be different primitives — "canonical JSON"
/// is per-call-site, not one function.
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

/// `wallpark.py:70` `_vendor_binding_ok`.
fn vendor_binding_ok(bound: &serde_json::Map<String, Value>) -> bool {
    let has = |key: &str| bound.get(key).is_some_and(Value::is_string);
    PARK_VENDOR_REQUIRED.iter().all(|k| has(k))
        && PARK_VENDOR_COMMAND.iter().any(|k| has(k))
        && bound.values().all(|v| v.as_str().is_some_and(|t| !t.is_empty()))
}

/// `wallpark.py:78` `episode`: the validated episode, `None` when no field stands, or `Err(why)` when
/// custody will not validate. A custody record that will not read is UNKNOWN and HOLDS the seat.
pub fn episode(record: &Value) -> Result<Option<Episode>, String> {
    let Some(held) = record.get(PARK_FIELD) else { return Ok(None); };
    let object = held.as_object().ok_or_else(|| PARK_UNKNOWN.to_owned())?;
    let vendor = val_str(record, "harness") == Some(HARNESS_VENDOR_CLI);
    let phase = obj_str(object, "phase");
    let id = obj_str(object, "id").filter(|id| !id.is_empty());
    let bound = object.get("binding").and_then(Value::as_object);
    let schema: &[&str] = if vendor { &PARK_VENDOR_IDENTITY } else { &PARK_IDENTITY };
    // `wallpark.py:86-89`: the binding's key set is within the schema, and for a non-vendor exactly
    // equal to `IDENTITY` with every value a non-empty string; for a vendor [`vendor_binding_ok`].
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

/// `wallpark.py:140` `admission_reason`: the common launch boundary reads CURRENT custody. `None`
/// admits; a phase that holds (or custody that will not validate) refuses with its reason.
pub fn admission_reason(record: &Value) -> Result<Option<String>, String> {
    let Some(held) = episode(record)? else { return Ok(None); };
    if PARK_TERMINAL.contains(&held.phase.as_str()) { return Ok(None); }
    Ok(Some(format!("seat wall park {} is {}; unpark releases only this machine hold", held.id, held.phase)))
}

// ---------------------------------------------------------------------------------------------
// The entry shim's question: gen3 `restorelaunch.py` `session_of` (47).
// ---------------------------------------------------------------------------------------------

/// The answer `session_of` gives: the session id this argv resumes, and the words other than the
/// resume pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimQuestion {
    /// The resumed session, when the words are an interactive resume of a well-formed id.
    pub session: Option<String>,
    /// The words other than the resume pair (and the program name).
    pub other: Vec<String>,
}

/// `restorelaunch.py:47` `session_of`: `None` session for a print run, a fork, no `--resume`, or a
/// value that is no session id (claude reads it as the picker's search text).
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

// ---------------------------------------------------------------------------------------------
// Liveness: gen3 `state.py` `_program` (846-927), the three-way `running`/`gone`/UNKNOWN fact.
// ---------------------------------------------------------------------------------------------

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
    /// The `state` fact this answer hands to the rule (`state.py:32`): `running`, `gone`, or `Unknown`.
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

/// The seat's recorded process identity, from the fields the spine models and the ones it carries in
/// `rest` (DECISIONS.md "Unknown fields round-trip": `session_pid_identity` is not modelled).
pub fn recorded_identity(record: &SeatRecord) -> Option<&str> {
    record
        .rest
        .get("session_pid_identity")
        .and_then(Value::as_str)
}

/// Everything `program` reads (gen3 `Seats._program`, state.py:896-977 @ 4c3f308854), passed in.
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

/// `_may_be` (state.py:1982): could this live Claude main no seat names be the seat? Not a vendor seat's, and not one on a
/// different config home.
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

/// gen3 `Seats._program` (state.py:896-977 @ 4c3f308854) for a hub seat: `Running`, `NotRunning` or `Unknown`.
///
/// In gen3's order: the recorded process (alive is `Running`; a well-formed pid whose stat would not read is `Unknown`,
/// never gone); the seat's own window among the rows filed under it; a row of ANY seat name holding the seat's own
/// session (with no seat name: it runs outside its fleet start); a live or orphaned pane; a coordinator whose state will
/// not read (`Unknown`). Only then is absence weighed, and it is `NotRunning` only when the pane host answered, the pass
/// was whole, no Claude main no seat names could be this seat (`may_be`, against the roster's claims), and no seatless main
/// of a vendor seat's CLI is running. A vendor process's own session proof (`harnesses.held_session`) is not read here, so
/// such a process always blocks the proof (named in `crate::gather`). A node seat is its caller's (`crate::gather` reads none).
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

// ---------------------------------------------------------------------------------------------
// The start gate: gen3 `verbs.py` `_refusal` (2254) and `_standing_rest` (2303).
// ---------------------------------------------------------------------------------------------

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

/// `verbs.py:2254` `_refusal`: why `seat` may not start now, in gen3's order. Parked -> down ->
/// resting -> already-running. A record or custody that will not read refuses as UNKNOWN; a rest
/// record that will not read HOLDS (`_standing_rest`, `verbs.py:2303`).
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

// ---------------------------------------------------------------------------------------------
// The stop set: gen3 `verbs.py` `_stop_pane` (3038).
// ---------------------------------------------------------------------------------------------

/// What a stop ends: the pids it proved are the seat's, and whether it had anything at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopPlan {
    /// The pids the kernel is waited on for.
    pub pids: Vec<i64>,
    /// Whether the seat had a pane or a process at all.
    pub had: bool,
}

/// `verbs.py:3038` `_stop_pane`, the decision half. ONE WINDOW, NOT EVERY WINDOW ON THE HOME (11-18):
/// the set ended is the window the record names. An ambiguous window refuses and names them; a census
/// that did not read complete refuses, because an unreadable process set never proves a process is
/// not the seat's.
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

// ---------------------------------------------------------------------------------------------
// Rebind: gen3 `verbs.py` `_refresh_process` (3807), the 12-03 hotfix.
// ---------------------------------------------------------------------------------------------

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

/// `verbs.py:3807` `_refresh_process`, the decision half. THE 12-03 CLASS: after a reboot a seat may
/// come back on a reused pane, its record's `session_pid` stale from before the boot. The handle is
/// live, so the naive rebind said `current` and wrote nothing, and every pane wake refused. A live
/// handle with a dead recorded process is [`Rebind::Stale`], never `Current`; a stat that would not
/// read is [`Rebind::Unknown`], never `Stale`.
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
