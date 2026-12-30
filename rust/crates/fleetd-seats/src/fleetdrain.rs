//! Composes on duty 2's existing rest record (`crate::wake::rest`), process census (`crate::wake::relaunch`),
//! verdict classifier (`crate::state`), custody pane stop (`crate::relaunchstop`), and resume door (`crate::duty`),
//! keeping the canonical durable manifest `<global>/fleet_drain/<epoch>.json` + `latest.json` that
//! `crate::admission::fleet_held` already reads.
//!
//! Every wait, poll interval, concurrency bound, and held-reason width is read from the shipped catalog
//! (`fleet_drain.*` and `fleet_wake.*`) with strict fail-closed validation; all system I/O is behind
//! [`DrainPorts`] and [`WakePorts`] so unit and integration tests run deterministically with no wall-clock sleeps.

use crate::host::Settings;
use crate::wake::rest::RestRecord;
use crate::wake::Reader;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// The book of the agents a person stopped (`fleet stop`), beside the drain manifests and of their shape. Its own file:
/// `latest.json` holds the whole fleet's admission, and a stop of one agent holds no other.
const STOP_BOOK: &str = "stop.json";
const STOP_LOCK: &str = ".stop.lock";
/// The rest record's field a `fleet stop` leaves, beside [`DRAIN_REST_FIELD`].
pub const STOP_REST_FIELD: &str = "fleet_stop";
/// How long a stop or a start waits for the other one's short hold of the book.
const STOP_LOCK_WAIT_S: f64 = 20.0;
/// How long after its hold a cut that has not ended counts as left behind.
const STOP_FINISH_AFTER_S: f64 = 30.0;

/// Canonical whole-fleet drain manifest directory under `<global>` (shared with `crate::admission`).
pub const DIR: &str = "fleet_drain";
pub const MANIFEST_V: i64 = 1;
pub const STAYS_DOWN: &str = "stays-down";
/// The phase before a drain (`drain --soft-until`): no new helper starts, nothing else is touched.
pub const SOFT: &str = "soft";
/// A soft phase `fleet fleet wake` ended: nobody was rested or stopped.
pub const CALLED_OFF: &str = "called-off";
/// Past its time by this much, a soft phase refuses nobody and drains nobody: a seat waker that was away that long
/// does not stop the fleet by surprise, and no record can hold every helper start for ever.
pub const SOFT_LAPSE_S: f64 = 3600.0;

const RESOLVED_WAKES: [&str; 3] = ["woken", "kept-resting", "dormant"];
const TRANSITION_LOCK: &str = ".transition.lock";
/// Non-negative floor for remaining wait durations.
const WAIT_FLOOR_S: f64 = 0.0;
/// Minimum non-empty width for held-reason truncation bounds.
const MIN_TAIL_BOUND: usize = 1;
/// Minimum number of wake legs before spawning a concurrent worker pool.
const MIN_POOL_LEGS: usize = 2;

/// Shipped defaults for whole-fleet drain and wake.
pub const DEFAULT_BUSY_WAIT_S: f64 = 45.0;
pub const DEFAULT_EXIT_WAIT_S: f64 = 10.0;
pub const DEFAULT_DRAIN_POLL_S: f64 = 2.0;
pub const DEFAULT_VERIFY_WAIT_S: f64 = 300.0;
pub const DEFAULT_WAKE_POLL_S: f64 = 3.0;
pub const DEFAULT_RESUME_CONCURRENCY: usize = 8;
pub const DEFAULT_HELD_WHY_LINES: usize = 3;
pub const DEFAULT_HELD_WHY_CHARS: usize = 300;

/// Extra field stamped onto rest records written by `fleet fleet drain` (`{"epoch": ...}`).
pub const DRAIN_REST_FIELD: &str = "fleet_drain";

/// Validated settings for `fleet fleet drain`.
#[derive(Debug, Clone, PartialEq)]
pub struct DrainConfig {
    pub busy_wait_s: f64,
    pub exit_wait_s: f64,
    pub poll_s: f64,
}

impl DrainConfig {
    /// Shipped defaults for `fleet fleet drain`.
    pub fn read(_settings: &dyn Settings) -> Result<Self, String> {
        Ok(Self {
            busy_wait_s: DEFAULT_BUSY_WAIT_S,
            exit_wait_s: DEFAULT_EXIT_WAIT_S,
            poll_s: DEFAULT_DRAIN_POLL_S,
        })
    }
}

/// Validated settings for `fleet fleet wake`.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeConfig {
    pub verify_wait_s: f64,
    pub poll_s: f64,
    pub resume_concurrency: usize,
    pub held_why_lines: usize,
    pub held_why_chars: usize,
}

impl WakeConfig {
    /// Shipped defaults for `fleet fleet wake`.
    pub fn read(_settings: &dyn Settings) -> Result<Self, String> {
        Ok(Self {
            verify_wait_s: DEFAULT_VERIFY_WAIT_S,
            poll_s: DEFAULT_WAKE_POLL_S,
            resume_concurrency: DEFAULT_RESUME_CONCURRENCY,
            held_why_lines: DEFAULT_HELD_WHY_LINES,
            held_why_chars: DEFAULT_HELD_WHY_CHARS,
        })
    }
}

/// Scope filter for `--seat` or `--family` on `fleet fleet drain` / `fleet fleet wake`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Seat(Vec<String>),
    Family(Vec<String>),
}

impl Scope {
    fn field(&self) -> &'static str {
        match self {
            Scope::Seat(_) => "seat",
            Scope::Family(_) => "family",
        }
    }

    pub(crate) fn normalized(&self) -> Result<(&'static str, Vec<String>), String> {
        let raw = match self {
            Scope::Seat(v) | Scope::Family(v) => v,
        };
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for item in raw {
            let trimmed = item.trim();
            if trimmed.is_empty() || trimmed != item {
                return Err("whole-fleet scope identity is UNKNOWN".to_owned());
            }
            let folded = trimmed.to_ascii_lowercase();
            if seen.insert(folded.clone()) {
                out.push(folded);
            }
        }
        Ok((self.field(), out))
    }

    fn to_value(&self) -> Value {
        match self {
            Scope::Seat(v) => json!({"seat": v}),
            Scope::Family(v) => json!({"family": v}),
        }
    }
}

/// One held reason entry on a drain or wake report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldEntry {
    pub seat: Option<String>,
    pub why: String,
}

/// One seat entry in a whole-fleet drain manifest (compatible with `crate::admission::fleet_held`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub seat: String,
    /// Always serialized (null or string) to satisfy `crate::admission` membership validation.
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub live: bool,
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub was_resting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_why: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub wake_idle: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub idle: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stay_down_rest: Option<String>,
    /// How many helpers the seat runs, or "unknown": read for one `--dry-run` or `--status` answer, never kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helpers: Option<Value>,
    /// The helpers this drain's exit cut, by name and id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cut: Vec<String>,
    /// The date the rest it had before a `fleet stop` ended at, put back by the start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest_until_before: Option<f64>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Durable whole-fleet drain manifest written to `<global>/fleet_drain/<epoch>.json` and `latest.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub v: i64,
    pub epoch: String,
    pub by: String,
    pub because: String,
    pub until: Option<f64>,
    pub at: f64,
    pub kind: String,
    pub boot_id: Option<String>,
    pub phase: String,
    pub dry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Value>,
    pub members: Vec<Member>,
    #[serde(default)]
    pub held: Vec<HeldEntry>,
    #[serde(default)]
    pub retired: Vec<Value>,
    #[serde(default)]
    pub paused_units: Vec<String>,
    #[serde(default)]
    pub wake_units: BTreeMap<String, String>,
    #[serde(default)]
    pub resumed_units: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub woken_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wake_held: Vec<HeldEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recalls: Vec<Value>,
    /// When a soft phase becomes the drain at the latest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_until: Option<f64>,
}

impl Manifest {
    pub fn is_unresolved(&self) -> bool {
        self.woken_at.is_none()
            || !self.wake_held.is_empty()
            || self.members.iter().any(|m| m.wake.as_deref() == Some("admitting"))
    }

    /// A soft phase that still stands at `now`.
    pub fn soft_stands(&self, now: f64) -> bool {
        self.phase == SOFT && self.woken_at.is_none() && self.soft_until.is_some_and(|until| now <= until + SOFT_LAPSE_S)
    }

    /// Whether its drain runs at `now`. One that died on the way is over after [`SOFT_LAPSE_S`], as a soft phase is.
    fn runs(&self, now: f64) -> bool {
        matches!(self.phase.as_str(), "admitted" | "rests" | "exits") && self.woken_at.is_none() && now <= self.at + SOFT_LAPSE_S
    }

    /// Whether this finished, unwoken drain left `seat` mid-turn (`held-busy`) within [`SOFT_LAPSE_S`]:
    /// its rest stands for turn-end, so no new helper of `seat` may start while that turn finishes.
    fn held_busy(&self, seat: &str, now: f64) -> bool {
        self.phase == "done"
            && self.woken_at.is_none()
            && now <= self.at + SOFT_LAPSE_S
            && self.members.iter().any(|x| {
                x.seat.eq_ignore_ascii_case(seat)
                    && x.exit.as_deref() == Some("held-busy")
                    && x.wake.as_deref() != Some("woken")
            })
    }

    /// Per seat how many helpers run, for the members a count was read for.
    pub fn helper_lines(&self) -> Vec<String> {
        let mut none = Vec::new();
        let mut lines = self.cut_lines();
        for m in self.members.iter().filter(|m| m.cut.is_empty()) {
            match m.helpers.as_ref().map(|h| h.as_u64()) {
                Some(Some(0)) => none.push(m.seat.as_str()),
                Some(Some(n)) => lines.push(format!("  {}: {n} helper(s) run", m.seat)),
                Some(None) => lines.push(format!("  {}: its helpers cannot be counted", m.seat)),
                None => {}
            }
        }
        if !none.is_empty() {
            lines.push(format!("  no helper runs: {}", none.join(", ")));
        }
        lines
    }

    /// Per seat the helpers the drain cut, and how the seat hears of them.
    pub fn cut_lines(&self) -> Vec<String> {
        self.members
            .iter()
            .filter(|m| !m.cut.is_empty())
            .map(|m| format!("  {}: the drain cut {} helper(s): {}; its first turn back names the call that continues each", m.seat, m.cut.len(), m.cut.join(", ")))
            .collect()
    }

    /// One-line human summary for `fleet fleet drain` (`fleetdrain.py:_summary`).
    pub fn drain_summary(&self) -> String {
        if self.dry {
            let would_rest = self.members.iter().filter(|m| m.rest.as_deref() == Some("would-rest")).count();
            let would_exit = self.members.iter().filter(|m| matches!(m.exit.as_deref(), Some("would-exit" | "would-self"))).count();
            let resting = self.members.iter().filter(|m| m.rest.as_deref() == Some("resting")).count();
            let no_session = self.members.iter().filter(|m| m.session.is_none()).count();
            let held_tail = if self.held.is_empty() {
                String::new()
            } else {
                let parts: Vec<String> = self.held.iter().map(|h| format!("{}: {}", h.seat.as_deref().unwrap_or("fleet"), h.why)).collect();
                format!(" - {}", parts.join("; "))
            };
            return format!(
                "fleet fleet drain: DRY epoch {} - would rest {} / would exit {} / already resting {} / no session {} / units {} / held {}{}",
                self.epoch, would_rest, would_exit, resting, no_session, self.paused_units.len(), self.held.len(), held_tail
            );
        }
        let rested: Vec<&str> = self.members.iter().filter(|m| m.rest.as_deref() == Some("rested")).map(|m| m.seat.as_str()).collect();
        let resting: Vec<&str> = self.members.iter().filter(|m| m.rest.as_deref() == Some("resting")).map(|m| m.seat.as_str()).collect();
        let held_str = if self.held.is_empty() {
            "-".to_owned()
        } else {
            self.held.iter().map(|h| format!("{}: {}", h.seat.as_deref().unwrap_or("fleet"), h.why)).collect::<Vec<_>>().join("; ")
        };
        format!(
            "fleet fleet drain: epoch {} - {} rested ({}), {} already resting ({}), {} held ({})",
            self.epoch,
            rested.len(),
            join_or_dash(&rested),
            resting.len(),
            join_or_dash(&resting),
            self.held.len(),
            held_str,
        )
    }

    /// Status summary lines for `--status`.
    pub fn status_lines(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "fleet drain epoch {} (phase {}, by {}, because {:?}, resolved: {})",
            self.epoch,
            self.phase,
            self.by,
            self.because,
            !self.is_unresolved()
        )];
        for m in &self.members {
            lines.push(format!(
                "  {}: rest={} exit={} wake={}{}",
                m.seat,
                m.rest.as_deref().unwrap_or("-"),
                m.exit.as_deref().unwrap_or("-"),
                m.wake.as_deref().unwrap_or("-"),
                m.wake_why.as_deref().map(|w| format!(" ({w})")).unwrap_or_default(),
            ));
        }
        lines.extend(self.helper_lines());
        lines
    }
}

/// Output of `fleet fleet wake`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WakeReport {
    pub epoch: String,
    pub woken: Vec<String>,
    pub woken_idle: Vec<String>,
    pub kept_resting: Vec<String>,
    pub dormant: Vec<String>,
    pub stayed_down: Vec<String>,
    pub dry: bool,
    pub would_wake: Vec<String>,
    pub would_wake_idle: Vec<String>,
    pub would_hold: Vec<String>,
    pub held: Vec<HeldEntry>,
    pub needs_click: Vec<String>,
    pub details: String,
    pub members: Vec<Member>,
}

impl WakeReport {
    /// One-line human summary applying `fleet_wake.held_why_lines` and `fleet_wake.held_why_chars`.
    pub fn summary_line(&self, cfg: &WakeConfig) -> String {
        if self.dry {
            let idle_note = if self.would_wake_idle.is_empty() {
                String::new()
            } else {
                format!(" of them idle (resting, no first turn) {}", self.would_wake_idle.join(", "))
            };
            return format!(
                "fleet fleet wake: DRY epoch {} - would wake {}{}, already woken {}, kept resting {}, dormant {}, would keep down {}, would hold {}",
                self.epoch,
                count_list(&self.would_wake),
                idle_note,
                count_list(&self.woken),
                count_list(&self.kept_resting),
                count_list(&self.dormant),
                count_list(&self.stayed_down),
                count_list(&self.would_hold),
            );
        }
        let held_str = if self.held.is_empty() {
            "-".to_owned()
        } else {
            self.held
                .iter()
                .map(|h| {
                    let who = h.seat.as_deref().unwrap_or("fleet");
                    let bounded = bounded_why(&h.why, h.seat.as_deref(), &self.details, cfg.held_why_lines, cfg.held_why_chars);
                    format!("{who}: {bounded}")
                })
                .collect::<Vec<_>>()
                .join("; ")
        };
        let clicks = if self.needs_click.is_empty() {
            String::new()
        } else {
            format!(" - NEEDS A CLICK: {}", self.needs_click.join(", "))
        };
        let idle = if self.woken_idle.is_empty() {
            String::new()
        } else {
            format!(" - back idle (resting, no first turn): {}", self.woken_idle.join(", "))
        };
        format!(
            "fleet fleet wake: epoch {} - {} woken ({}), {} kept resting ({}), {} dormant ({}), {} kept down ({}), {} held ({}){}{}",
            self.epoch,
            self.woken.len(),
            join_owned_or_dash(&self.woken),
            self.kept_resting.len(),
            join_owned_or_dash(&self.kept_resting),
            self.dormant.len(),
            join_owned_or_dash(&self.dormant),
            self.stayed_down.len(),
            join_owned_or_dash(&self.stayed_down),
            self.held.len(),
            held_str,
            clicks,
            idle,
        )
    }
}

fn join_or_dash(items: &[&str]) -> String {
    if items.is_empty() { "-".to_owned() } else { items.join(", ") }
}

fn join_owned_or_dash(items: &[String]) -> String {
    if items.is_empty() { "-".to_owned() } else { items.join(", ") }
}

fn count_list(items: &[String]) -> String {
    format!("{} ({})", items.len(), join_owned_or_dash(items))
}

pub fn tail_why(text: &str, max_lines: usize, max_chars: usize) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let keep = lines.len().saturating_sub(max_lines.max(MIN_TAIL_BOUND));
    let joined = lines[keep..].join(" | ");
    let max_chars = max_chars.max(MIN_TAIL_BOUND);
    let count = joined.chars().count();
    if count <= max_chars {
        joined
    } else {
        joined.chars().skip(count - max_chars).collect()
    }
}

pub fn bounded_why(why: &str, seat: Option<&str>, manifest_path: &str, max_lines: usize, max_chars: usize) -> String {
    let whole = why.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | ");
    let shown = tail_why(why, max_lines, max_chars);
    if shown == whole {
        return whole;
    }
    let where_str = match seat {
        Some(s) => format!("{manifest_path} members[{s}].wake_why"),
        None => format!("{manifest_path} wake_held"),
    };
    format!("...{shown} [whole reason: {where_str}]")
}

/// Directory `<global>/fleet_drain`.
pub fn drain_dir(global: &Path) -> PathBuf {
    global.join(DIR)
}

pub fn latest_path(global: &Path) -> PathBuf {
    drain_dir(global).join("latest.json")
}

pub fn epoch_path(global: &Path, epoch: &str) -> Option<PathBuf> {
    if !valid_epoch(epoch) {
        return None;
    }
    Some(drain_dir(global).join(format!("{epoch}.json")))
}

pub fn valid_epoch(epoch: &str) -> bool {
    !epoch.is_empty()
        && !matches!(epoch, "latest" | "." | "..")
        && !epoch.contains('/')
        && !epoch.contains('\\')
        && !epoch.contains("..")
        && epoch.trim() == epoch
}

fn slug_epoch(by: &str, now: f64) -> String {
    let clean: String = by
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let head = clean.trim_matches('-');
    let head = if head.is_empty() { "owner" } else { head };
    let secs = if now.is_finite() && now >= 0.0 { now as u64 } else { 0 };
    format!("{head}-{secs}")
}

#[cfg(test)]
#[path = "fleetdrain_stop_tests.rs"]
mod stop_tests;

/// Exclusive non-blocking transition lock for whole-fleet drain/wake mutations.
pub fn acquire_transition(global: &Path, verb: &str) -> Result<fleetd_infra::fs::LockGuard, String> {
    let dir = drain_dir(global);
    crate::home::create_private_dir(&dir).map_err(|e| format!("fleet {verb} arrival refused; custody held or UNKNOWN: {e}"))?;
    fleetd_infra::fs::LockGuard::try_exclusive(&dir.join(TRANSITION_LOCK)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            format!("fleet {verb} arrival refused; custody held or UNKNOWN: another drain or wake transition is in progress")
        } else {
            format!("fleet {verb} arrival refused; custody held or UNKNOWN: {e}")
        }
    })
}

/// Byte bound of one drain manifest read through the stat cache: past it the receipt is UNKNOWN, never cached.
const MANIFEST_READ_MAX: u64 = 8 << 20;

fn read_one_manifest(path: &Path) -> Reader<Manifest> {
    // Stat-keyed read (fleetd_infra::filecache): the /progress board reads the drain receipt on every draw, and an
    // unchanged receipt answers with zero read bytes while its settled stamp holds; a bound past any real manifest.
    let bytes = match fleetd_infra::filecache::read_bounded(path, MANIFEST_READ_MAX) {
        Ok(b) => b.to_vec(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                return Reader::Unknown(format!("{} is a dangling link", path.display()));
            }
            return Reader::Absent;
        }
        Err(e) => return Reader::Unknown(format!("{} unreadable ({e})", path.display())),
    };
    let val = match fleetd_infra::json::decode_strict(&bytes) {
        Ok(v) => v,
        Err(e) => return Reader::Unknown(format!("{} does not read as strict JSON ({e})", path.display())),
    };
    if let Err(why) = validate_raw_manifest(&val) {
        return Reader::Unknown(why);
    }
    match serde_json::from_value::<Manifest>(val) {
        Ok(m) => Reader::Read(m),
        Err(e) => Reader::Unknown(format!("{} is not a drain manifest ({e})", path.display())),
    }
}

fn validate_raw_manifest(val: &Value) -> Result<(), String> {
    let Some(obj) = val.as_object() else {
        return Err("drain manifest is not a JSON object".to_owned());
    };
    let v_ok = obj.get("v").is_some_and(|v| (v.is_i64() || v.is_u64()) && v.as_i64() == Some(MANIFEST_V));
    let epoch_ok = obj.get("epoch").and_then(Value::as_str).is_some_and(valid_epoch);
    let Some(members) = obj.get("members").and_then(Value::as_array).filter(|_| v_ok && epoch_ok) else {
        return Err("unknown drain schema/epoch".to_owned());
    };
    let mut seen = BTreeSet::new();
    for row in members {
        let ok = row.as_object().is_some_and(|r| {
            let seat = r.get("seat").and_then(Value::as_str).filter(|s| crate::record::valid_name(s));
            let session_ok = r.get("session").is_some_and(|s| s.is_null() || s.is_string());
            seat.is_some_and(|s| session_ok && seen.insert(s.to_ascii_lowercase()))
        });
        if !ok {
            return Err("unknown or repeated drain membership".to_owned());
        }
    }
    let units: Vec<&str> = match obj.get("paused_units") {
        None => Vec::new(),
        Some(Value::Array(arr)) => {
            let names: Option<Vec<&str>> = arr.iter().map(|u| u.as_str().filter(|s| !s.trim().is_empty() && s.trim() == *s)).collect();
            let names = names.ok_or_else(|| "unknown unit/restart custody".to_owned())?;
            if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
                return Err("unknown unit/restart custody".to_owned());
            }
            names
        }
        Some(_) => return Err("unknown unit/restart custody".to_owned()),
    };
    if let Some(wu) = obj.get("wake_units") {
        let ok = wu.as_object().is_some_and(|map| {
            map.iter().all(|(u, v)| units.contains(&u.as_str()) && matches!(v.as_str(), Some("admitting" | "started")))
        });
        if !ok {
            return Err("unknown unit/restart custody".to_owned());
        }
    }
    if obj.get("woken_at").is_some_and(|at| !at.is_null() && !at.as_f64().is_some_and(|n| n.is_finite() && n > 0.0)) {
        return Err("drain completion stamp is UNKNOWN".to_owned());
    }
    Ok(())
}

/// Read `<global>/fleet_drain/latest.json` and verify exact agreement with `<epoch>.json`.
pub fn read_latest(global: &Path) -> Reader<Manifest> {
    let latest = match read_one_manifest(&latest_path(global)) {
        Reader::Read(m) => m,
        other => return other,
    };
    let Some(ep) = epoch_path(global, &latest.epoch) else {
        return Reader::Unknown("unknown drain schema/epoch".to_owned());
    };
    match read_one_manifest(&ep) {
        Reader::Read(other) if other == latest => Reader::Read(latest),
        Reader::Read(_) | Reader::Absent => Reader::Unknown("latest and epoch custody disagree".to_owned()),
        Reader::Unknown(why) => Reader::Unknown(why),
    }
}

/// Read one explicit `<global>/fleet_drain/<epoch>.json`.
pub fn read_epoch(global: &Path, epoch: &str) -> Reader<Manifest> {
    let Some(ep) = epoch_path(global, epoch) else {
        return Reader::Unknown(format!("epoch {epoch:?} is invalid"));
    };
    read_one_manifest(&ep)
}

/// Write `<epoch>.json` first, then `latest.json` (when `update_latest` is true), atomically under 0700 dir.
pub fn write_manifest(global: &Path, manifest: &Manifest, update_latest: bool) -> Result<(), String> {
    let Some(ep) = epoch_path(global, &manifest.epoch) else {
        return Err("drain epoch is UNKNOWN".to_owned());
    };
    crate::home::create_private_dir(&drain_dir(global)).map_err(|e| format!("fleet_drain dir: {e}"))?;
    let doc = serde_json::to_value(manifest).map_err(|e| e.to_string())?;
    crate::wake::write_atomic_json(&ep, &doc)?;
    if update_latest {
        crate::wake::write_atomic_json(&latest_path(global), &doc)?;
    }
    Ok(())
}

pub fn stop_path(global: &Path) -> PathBuf {
    drain_dir(global).join(STOP_BOOK)
}

pub fn read_stop(global: &Path) -> Reader<Manifest> {
    read_one_manifest(&stop_path(global))
}

/// Whom a `fleet start` still has to bring back.
pub fn stopped(book: &Manifest) -> impl Iterator<Item = &Member> {
    book.members.iter().filter(|m| book.woken_at.is_none() && !matches!(m.wake.as_deref(), Some("woken" | "kept-resting" | "dormant")))
}

fn write_stop(global: &Path, book: &Manifest) -> Result<(), String> {
    crate::home::create_private_dir(&drain_dir(global)).map_err(|e| format!("fleet_drain dir: {e}"))?;
    crate::wake::write_atomic_json(&stop_path(global), &serde_json::to_value(book).map_err(|e| e.to_string())?)
}

fn acquire_stop(global: &Path) -> Result<fleetd_infra::fs::LockGuard, String> {
    let dir = drain_dir(global);
    crate::home::create_private_dir(&dir).map_err(|e| format!("fleet_drain dir: {e}"))?;
    let started = std::time::Instant::now();
    loop {
        match fleetd_infra::fs::LockGuard::try_exclusive(&dir.join(STOP_LOCK)) {
            Ok(guard) => return Ok(guard),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && started.elapsed().as_secs_f64() < STOP_LOCK_WAIT_S => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(format!("another stop or start holds the stop book ({e}); ask again")),
        }
    }
}

/// What the cut of one agent found: whether anything of it ran (and is gone now), or why it could not be ended.
#[derive(Debug, Clone)]
pub struct Cut {
    pub seat: String,
    pub had: Result<bool, String>,
    pub took_s: f64,
    /// What it had under way, as the start tells it.
    pub doing: Vec<String>,
}

/// Arguments for [`stop`].
#[derive(Debug, Clone)]
pub struct StopRequest {
    pub by: String,
    pub because: String,
    pub seats: Vec<String>,
    /// The asker's own seat: held now, cut by a second call once it has read the answer.
    pub spare: Option<String>,
}

/// One line of the stop's answer.
#[derive(Debug, Clone, PartialEq)]
pub enum StopSaid {
    Stopped(f64),
    AtRest,
    Failed(String),
    Later,
}

/// How an agent's line in the answer of a stop or a start opens, for the console, which counts them.
pub const STOPPED_IN: &str = "stopped in ";
pub const WAS_AT_REST: &str = "was at rest";
pub const STARTED: &str = "started";

impl StopSaid {
    pub fn words(&self) -> String {
        match self {
            StopSaid::Stopped(s) => format!("{STOPPED_IN}{} s", s.ceil().max(1.0) as u64),
            StopSaid::AtRest => WAS_AT_REST.to_owned(),
            StopSaid::Failed(why) => format!("could not be stopped: {why}"),
            StopSaid::Later => "held; your own turn ends right after this answer".to_owned(),
        }
    }
}

/// The rest that holds `seat` at `now`, if one does; Err when its record does not read.
pub fn standing_rest(ports: &dyn DrainPorts, seat: &str, now: f64) -> Result<Option<RestRecord>, String> {
    match ports.rest(seat) {
        Reader::Unknown(why) => Err(format!("its rest record does not read ({why})")),
        Reader::Read(r) if !crate::wake::rest::over(&r, now) => Ok(Some(r)),
        _ => Ok(None),
    }
}

/// `fleet stop`: HOLD every named agent first (its rest record, and its line in the stop book), then CUT what runs of
/// them all at once. An agent already held keeps what the book says of it, so a second stop changes nothing, and a stop
/// that died between hold and cut is finished by asking it again.
pub fn stop(ports: &dyn DrainPorts, global: &Path, req: &StopRequest) -> Result<Vec<(String, StopSaid)>, String> {
    let _guard = acquire_stop(global)?;
    let records = ports.records()?;
    let now = ports.now();
    let mut book = match read_stop(global) {
        Reader::Read(book) if book.woken_at.is_none() => book,
        Reader::Read(_) | Reader::Absent => Manifest { v: MANIFEST_V, epoch: slug_epoch("stop", now), at: now, kind: "stop".to_owned(), ..Default::default() },
        // Stop wins over a book that does not read: it is kept aside, never written over.
        Reader::Unknown(_) => {
            let path = stop_path(global);
            std::fs::rename(&path, path.with_extension(format!("unread-{}", now as u64))).map_err(|e| format!("the stop book does not read and would not move aside ({e}); nothing was stopped"))?;
            Manifest { v: MANIFEST_V, epoch: slug_epoch("stop", now), at: now, kind: "stop".to_owned(), ..Default::default() }
        }
    };
    book.by = req.by.clone();
    book.because = req.because.clone();
    book.boot_id = ports.boot_id();
    book.phase = "rests".to_owned();
    let mut said: Vec<(String, StopSaid)> = Vec::new();
    let mut to_cut: Vec<(String, Map<String, Value>)> = Vec::new();
    for seat in &req.seats {
        let Some(record) = records.get(seat) else {
            said.push((seat.clone(), StopSaid::Failed("it has no seat record".to_owned())));
            continue;
        };
        let state = ports.state(seat);
        if state.as_ref().is_ok_and(|s| s.retired) {
            continue;
        }
        let standing = match standing_rest(ports, seat, now) {
            Err(why) => {
                said.push((seat.clone(), StopSaid::Failed(why)));
                continue;
            }
            Ok(standing) => standing,
        };
        let held = book.members.iter().position(|m| &m.seat == seat);
        let ours_stands = held.is_some_and(|i| standing.as_ref().is_some_and(|r| Some(r.at) == book.members[i].rest_at));
        let mut member = match held {
            Some(i) if ours_stands => {
                let mut member = book.members.remove(i);
                member.exit = None;
                member.wake = None;
                member.wake_why = None;
                member
            }
            _ => {
                // One a start could not bring back has lost its rest but not what the first stop saw of it.
                let old = held.map(|i| book.members.remove(i)).filter(|m| !matches!(m.wake.as_deref(), Some("woken" | "kept-resting" | "dormant")));
                Member {
                    live: old.as_ref().is_some_and(|m| m.live),
                    cut: old.map(|m| m.cut).unwrap_or_default(),
                    seat: seat.clone(),
                    session: record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
                    harness: record.get("harness").and_then(Value::as_str).map(str::to_owned),
                    pane_host: record.get("pane_host").and_then(Value::as_str).map(str::to_owned),
                    ..Default::default()
                }
            }
        };
        member.busy = state.as_ref().is_ok_and(|s| s.busy);
        member.state = state.ok().map(|s| s.state);
        if !ours_stands {
            // A rest that lets asks or words through does not hold a stopped agent.
            let rested_before = standing.as_ref().filter(|r| !crate::wake::rest::answers_only(r) && !crate::wake::rest::any_word(r));
            member.was_resting = rested_before.is_some();
            member.rest_until_before = rested_before.and_then(|r| r.until);
            match rested_before {
                Some(r) if r.until.is_none() => {
                    member.rest = Some("resting".to_owned());
                    member.rest_at = Some(r.at);
                }
                _ => match ports.mark_rest(seat, &req.because, None, &book.epoch) {
                    Ok(mark) => {
                        member.rest = Some("rested".to_owned());
                        member.rest_at = Some(mark.at);
                    }
                    Err(why) => {
                        said.push((seat.clone(), StopSaid::Failed(format!("its hold was not written ({why}), so it was not cut"))));
                        continue;
                    }
                },
            }
        }
        book.members.push(member);
        write_stop(global, &book)?;
        if req.spare.as_deref().is_some_and(|own| own.eq_ignore_ascii_case(seat)) {
            said.push((seat.clone(), StopSaid::Later));
        } else {
            to_cut.push((seat.clone(), record.clone()));
        }
    }
    for cut in ports.cut_all(&to_cut) {
        let Some(member) = book.members.iter_mut().find(|m| m.seat == cut.seat) else { continue };
        let line = match cut.had {
            Ok(true) => {
                if !member.was_resting {
                    member.live = true;
                }
                if !cut.doing.is_empty() {
                    member.cut = cut.doing;
                }
                member.exit = Some("exited".to_owned());
                if member.was_resting && !member.busy { StopSaid::AtRest } else { StopSaid::Stopped(cut.took_s) }
            }
            Ok(false) => {
                member.exit = Some("not-running".to_owned());
                StopSaid::AtRest
            }
            Err(why) => {
                member.live = !member.was_resting;
                member.exit = Some("unverified".to_owned());
                StopSaid::Failed(why)
            }
        };
        said.push((cut.seat, line));
    }
    let all_cut = !said.iter().any(|(_, line)| *line == StopSaid::Later);
    book.phase = if all_cut { "done" } else { "exits" }.to_owned();
    if !book.members.is_empty() {
        write_stop(global, &book)?;
    }
    said.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(said)
}

/// A stop whose cut did not end (the server died between hold and cut), as the request that finishes it.
pub fn stop_unfinished(global: &Path, now: f64) -> Option<StopRequest> {
    let Reader::Read(book) = read_stop(global) else { return None };
    if book.woken_at.is_some() {
        return None;
    }
    // Not while the stop that held it may still be at its cut, or its asker still reads the answer.
    let due = |m: &&Member| m.wake.is_none() && m.exit.is_none() && m.rest_at.is_some_and(|at| now > at + STOP_FINISH_AFTER_S);
    let seats = book.members.iter().filter(due).map(|m| m.seat.clone()).collect::<Vec<_>>();
    (!seats.is_empty()).then(|| StopRequest { by: book.by, because: book.because, seats, spare: None })
}

/// The words the first turn of a start begins with, for an agent the start book is bringing back.
pub fn stopped_line(global: &Path, seat: &str) -> Option<String> {
    let Reader::Read(book) = read_stop(global) else { return None };
    let m = book.members.iter().find(|m| m.seat.eq_ignore_ascii_case(seat) && m.wake.as_deref() == Some("admitting"))?;
    let since = m.rest_at.and_then(crate::lifecycle::epoch_ts).unwrap_or_default();
    let doing = if m.cut.is_empty() { String::new() } else { format!(" When you were stopped you had under way: {}.", m.cut.join("; ")) };
    Some(format!("A person stopped you ({}, since {since}) and has now started you again.{doing} Go on with what you were doing. ", book.because))
}

/// Live state snapshot of one seat needed by `drain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatState {
    pub state: String,
    pub live: bool,
    pub busy: bool,
    pub retired: bool,
}

/// System operations required by [`drain`].
pub trait DrainPorts {
    fn records(&self) -> Result<BTreeMap<String, Map<String, Value>>, String>;
    fn state(&self, seat: &str) -> Result<SeatState, String>;
    fn rest(&self, seat: &str) -> Reader<RestRecord>;
    fn mark_rest(&self, seat: &str, because: &str, until: Option<f64>, epoch: &str) -> Result<RestRecord, String>;
    fn is_live(&self, seat: &str, record: &Map<String, Value>) -> Option<bool>;
    fn send_exit(&self, seat: &str, record: &Map<String, Value>) -> Result<(), String>;
    /// Confirm the harness's exit dialog ("Exit and stop tasks") if shown
    /// while waiting for exit. Returns true once confirmed so the loop answers at most once.
    fn confirm_exit_dialog(&self, _seat: &str, _record: &Map<String, Value>, _step_s: f64) -> bool {
        false
    }
    /// The helpers the exit of `seat` cut, as its list names them.
    fn cut_helpers(&self, _seat: &str) -> Vec<String> {
        Vec::new()
    }
    fn tell_cut(&self, _seat: &str, _record: &Map<String, Value>, _left: &[String]) {}
    /// [`stop`]'s cut: end at once everything that runs of each of these agents, all of them side by side.
    fn cut_all(&self, seats: &[(String, Map<String, Value>)]) -> Vec<Cut> {
        seats.iter().map(|(seat, _)| Cut { seat: seat.clone(), had: Err("this door cuts nothing".to_owned()), took_s: 0.0, doing: Vec::new() }).collect()
    }
    fn boot_id(&self) -> Option<String>;
    fn now(&self) -> f64;
    fn sleep(&self, seconds: f64);
}

/// System operations required by [`wake`] (`Sync` so `fleet_wake.resume_concurrency` runs legs in a scoped thread pool).
pub trait WakePorts: Sync {
    fn rest(&self, seat: &str) -> Reader<RestRecord>;
    fn mark_rest(&self, seat: &str, because: &str, until: Option<f64>) -> Result<RestRecord, String>;
    fn end_rest(&self, seat: &str, because: &str) -> Result<(), String>;
    fn desired_down(&self, seat: &str) -> Result<Option<String>, String>;
    fn headless(&self, seat: &str, member: &Member) -> bool;
    fn is_live(&self, seat: &str) -> Option<bool>;
    fn resume(&self, seat: &str, idle: bool) -> Result<String, String>;
    fn verify(&self, seat: &str, idle: bool) -> Result<(), String>;
    /// End again an agent a stop took back while this start was bringing it up.
    fn recut(&self, _seat: &str) {}
    fn now(&self) -> f64;
    fn sleep(&self, seconds: f64);
}

/// Arguments for [`drain`].
#[derive(Debug, Clone)]
pub struct DrainRequest {
    pub by: String,
    pub because: String,
    pub until: Option<f64>,
    pub scope: Option<Scope>,
    pub dry: bool,
}

/// Arguments for [`wake`].
#[derive(Debug, Clone)]
pub struct WakeRequest {
    pub by: String,
    pub epoch: Option<String>,
    pub scope: Option<Scope>,
    pub others_down: Option<String>,
    pub idle: Vec<String>,
    pub dry: bool,
}

/// Execute whole-fleet drain (`fleet fleet drain`).
pub fn drain(ports: &dyn DrainPorts, global: &Path, req: &DrainRequest, cfg: &DrainConfig) -> Result<Manifest, String> {
    drain_step(ports, global, req, cfg, Step::Now)
}

/// The soft phase (`drain --soft-until T`): the one drain manifest, written and nothing more. [`refusal`] holds new
/// helpers from it to the end of the drain, and the seat waker goes on with it ([`go_on`]).
pub fn soft(ports: &dyn DrainPorts, global: &Path, req: &DrainRequest, cfg: &DrainConfig, until: f64) -> Result<Manifest, String> {
    drain_step(ports, global, req, cfg, Step::Soft(until))
}

/// The drain the soft phase `epoch` was asked for, under its epoch and in its asker's words. The asker's own seat is
/// exited like any other: it is not in the middle of this call.
pub fn go_on(ports: &dyn DrainPorts, global: &Path, epoch: &str, cfg: &DrainConfig) -> Result<Manifest, String> {
    let Reader::Read(asked) = read_latest(global) else { return Err("the soft phase does not read".to_owned()) };
    let scope = asked.scope.clone().map(serde_json::from_value::<Scope>).transpose().map_err(|e| format!("the soft phase's scope does not read ({e})"))?;
    let req = DrainRequest { by: asked.by, because: asked.because, until: asked.until, scope, dry: false };
    drain_step(ports, global, &req, cfg, Step::GoOn(epoch))
}

/// The epoch of a soft phase whose drain is due at `now`: its time has come, or `none_runs` of its members.
pub fn soft_due(global: &Path, now: f64, none_runs: impl FnOnce(&[Member]) -> bool) -> Option<String> {
    let Reader::Read(m) = read_latest(global) else { return None };
    (m.soft_stands(now) && (m.soft_until.is_some_and(|until| now >= until) || none_runs(&m.members))).then_some(m.epoch)
}

/// Why a helper start of `seat` is refused, or None: from the soft phase until the drain is done, as a seat still in its
/// turn when the drain comes would start one that no rest holds. A wake ends it, and so does the lapse. A manifest that
/// does not read refuses nobody: it names no asker and no end, and would hold every seat's helpers until somebody mended a file.
pub fn refusal(global: &Path, seat: &str, tool: &str, now: f64) -> Option<String> {
    if !crate::helperdoor::SPAWNS.contains(&tool) {
        return None;
    }
    let Reader::Read(m) = read_latest(global) else { return None };
    let runs = m.runs(now);
    let held_busy = m.held_busy(seat, now);
    if !(runs || held_busy || m.soft_stands(now))
        || (m.scope.is_some() && !m.members.iter().any(|x| x.seat.eq_ignore_ascii_case(seat)))
    {
        return None;
    }
    if runs {
        return Some(format!("{}'s fleet drain ({}) is running, so no new helper of {seat} starts now: the drain would cut it. Commit what you have and end your turn; do not call the drain off.", m.by, m.because));
    }
    if held_busy {
        return Some(format!("{}'s fleet drain ({}) left {seat} mid-turn with a standing rest, so no new helper of {seat} starts now. Commit what you have and end your turn; do not call the drain off.", m.by, m.because));
    }
    let at = crate::helperdoor::clock(m.soft_until?);
    Some(format!("{} asked for a fleet drain ({}), so no new helper of {seat} starts now. Helpers that already run go on, and nothing of yours is stopped before the drain, which comes as soon as none runs in the seats it drains, and by {at} at the latest. Do this work yourself and commit it before then; do not call the drain off.", m.by, m.because))
}

/// `fleet fleet wake` over a soft phase: it is called off, under the transition lock. None when the manifest is none, so
/// that the wake of a drain goes on.
pub fn call_off(global: &Path, epoch: Option<&str>, scoped: bool, by: &str, now: f64, dry: bool) -> Result<Option<String>, String> {
    let soft = || match read_latest(global) {
        Reader::Read(m) if matches!(m.phase.as_str(), SOFT | CALLED_OFF) && epoch.is_none_or(|e| e == m.epoch) => Some(m),
        _ => None,
    };
    if soft().is_none() {
        return Ok(None);
    }
    if scoped {
        return Err("a soft phase ends whole: run it without --seat, --family, --idle or --others-stay-down".to_owned());
    }
    let _guard = if dry { None } else { Some(acquire_transition(global, "wake")?) };
    let Some(mut m) = soft() else { return Err("the soft phase became a drain meanwhile: ask the wake again".to_owned()) };
    let said = |how: &str| Ok(Some(format!("epoch {} - soft phase {how}; nobody was rested or stopped", m.epoch)));
    if m.phase == CALLED_OFF {
        return said("was called off before");
    }
    if dry {
        return said("would be called off");
    }
    let out = said("called off, new helpers start again");
    m.phase = CALLED_OFF.to_owned();
    m.woken_at = Some(now);
    m.recalls.push(json!({"by": by, "at": now}));
    write_manifest(global, &m, true)?;
    out
}

/// What [`drain_step`] does: the drain, the soft phase before it, or the drain a soft phase was asked for.
#[derive(Clone, Copy)]
enum Step<'a> {
    Now,
    Soft(f64),
    GoOn(&'a str),
}

fn drain_step(ports: &dyn DrainPorts, global: &Path, req: &DrainRequest, cfg: &DrainConfig, step: Step<'_>) -> Result<Manifest, String> {
    let _guard = if req.dry { None } else { Some(acquire_transition(global, "drain")?) };
    match read_latest(global) {
        Reader::Unknown(why) => return Err(format!("previous drain custody is UNKNOWN ({why}); nothing changed")),
        Reader::Read(prev) if matches!(step, Step::GoOn(epoch) if prev.epoch == epoch && prev.soft_stands(ports.now())) => {}
        _ if matches!(step, Step::GoOn(_)) => return Err("that soft phase no longer stands".to_owned()),
        Reader::Read(prev) if prev.soft_stands(ports.now()) => {
            return Err(format!("a soft phase stands (epoch {}, by {}); `fleet fleet wake` calls it off", prev.epoch, prev.by));
        }
        // A lapsed soft phase holds nothing.
        Reader::Read(prev) if prev.is_unresolved() && prev.phase != SOFT => {
            return Err("an unresolved drain already owns these seats; duplicate park refused".to_owned());
        }
        Reader::Read(_) | Reader::Absent => {}
    }
    let records = ports.records()?;
    let scope_norm = req.scope.as_ref().map(Scope::normalized).transpose()?;
    let mut selected: Vec<(&String, &Map<String, Value>)> = records.iter().collect();
    if let Some((field, wants)) = &scope_norm {
        selected.retain(|(seat, rec)| {
            let candidate = if *field == "seat" {
                seat.as_str()
            } else {
                rec.get("family").and_then(Value::as_str).unwrap_or("")
            };
            wants.iter().any(|w| w.eq_ignore_ascii_case(candidate))
        });
        if selected.is_empty() {
            return Err(format!(
                "no registered seat matches the scope {}={} - nothing was rested or written",
                field,
                wants.join(",")
            ));
        }
    }
    let started_at = ports.now();
    let epoch = match step { Step::GoOn(epoch) => epoch.to_owned(), _ => slug_epoch(&req.by, started_at) };
    let Some(ep_path) = epoch_path(global, &epoch) else {
        return Err("drain epoch is UNKNOWN".to_owned());
    };
    if !req.dry && !matches!(step, Step::GoOn(_)) && std::fs::symlink_metadata(&ep_path).is_ok() {
        return Err("this drain epoch already exists; duplicate park refused".to_owned());
    }
    let mut members: Vec<Member> = selected
        .iter()
        .map(|(seat, rec)| Member {
            seat: (*seat).clone(),
            session: rec.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            family: rec.get("family").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            harness: rec.get("harness").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            pane_host: rec.get("pane_host").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            handle: rec.get("handle").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            ..Default::default()
        })
        .collect();
    let mut manifest = Manifest {
        v: MANIFEST_V,
        epoch: epoch.clone(),
        by: req.by.clone(),
        because: req.because.clone(),
        until: req.until,
        at: started_at,
        kind: "drain".to_owned(),
        boot_id: ports.boot_id(),
        phase: "admitted".to_owned(),
        dry: req.dry,
        scope: req.scope.as_ref().map(Scope::to_value),
        members: members.clone(),
        held: Vec::new(),
        retired: Vec::new(),
        paused_units: Vec::new(),
        wake_units: BTreeMap::new(),
        resumed_units: Vec::new(),
        woken_at: None,
        wake_held: Vec::new(),
        recalls: Vec::new(),
        soft_until: None,
    };
    if let Step::Soft(until) = step {
        manifest.phase = SOFT.to_owned();
        manifest.soft_until = Some(until);
    }
    if !req.dry {
        write_manifest(global, &manifest, true)?;
    }
    if matches!(step, Step::Soft(_)) {
        return Ok(manifest);
    }

    // Phase RESTS: mark every member before stopping any seat, persisting after each rest
    // so crash recovery mid-drain knows every rest written so far.
    let mut held: Vec<HeldEntry> = Vec::new();
    for idx in 0..members.len() {
        let seat = members[idx].seat.clone();
        let mut st = match ports.state(&seat) {
            Ok(s) => s,
            Err(why) => {
                members[idx].rest = Some("held".to_owned());
                held.push(HeldEntry { seat: Some(seat), why: format!("state unreadable: {why}") });
                continue;
            }
        };
        members[idx].state = Some(st.state.clone());
        members[idx].live = st.live;
        members[idx].busy = st.busy;
        if st.retired {
            members[idx].rest = Some("retired".to_owned());
            continue;
        }
        let now = ports.now();
        match ports.rest(&seat) {
            Reader::Unknown(why) => {
                members[idx].rest = Some("held".to_owned());
                held.push(HeldEntry { seat: Some(seat), why: format!("standing rest custody is UNKNOWN: {why}") });
                continue;
            }
            Reader::Read(r) if !crate::wake::rest::over(&r, now) => {
                members[idx].was_resting = true;
                members[idx].rest = Some("resting".to_owned());
                members[idx].rest_at = Some(r.at);
                members[idx].rest_kind = r.kind;
                continue;
            }
            Reader::Read(_) | Reader::Absent => {}
        }
        if req.dry {
            members[idx].rest = Some("would-rest".to_owned());
            continue;
        }
        if st.busy {
            let deadline = ports.now() + cfg.busy_wait_s;
            let mut read_err = None;
            while st.busy && ports.now() < deadline {
                let step = cfg.poll_s.min((deadline - ports.now()).max(WAIT_FLOOR_S));
                if step > 0.0 {
                    ports.sleep(step);
                }
                match ports.state(&seat) {
                    Ok(next) => st = next,
                    Err(why) => {
                        read_err = Some(why);
                        break;
                    }
                }
            }
            if let Some(why) = read_err {
                members[idx].rest = Some("held".to_owned());
                held.push(HeldEntry { seat: Some(seat), why: format!("turn-end custody is UNKNOWN: {why}") });
                continue;
            }
            members[idx].state = Some(st.state.clone());
            members[idx].live = st.live;
            members[idx].busy = st.busy;
        }
        match ports.mark_rest(&seat, &req.because, req.until, &epoch) {
            Ok(marked) if marked.at.is_finite() && marked.at > 0.0 => {
                members[idx].rest = Some("rested".to_owned());
                members[idx].rest_at = Some(marked.at);
                members[idx].rest_epoch = Some(epoch.clone());
                if st.busy {
                    held.push(HeldEntry {
                        seat: Some(seat),
                        why: "mid-turn past the bound - its rest stands and takes effect when the turn ends".to_owned(),
                    });
                }
                manifest.phase = "rests".to_owned();
                manifest.members = members.clone();
                manifest.held = held.clone();
                write_manifest(global, &manifest, true)?;
            }
            Ok(_) => {
                members[idx].rest = Some("held".to_owned());
                held.push(HeldEntry {
                    seat: Some(seat),
                    why: "rest persistence acknowledgement is UNKNOWN".to_owned(),
                });
            }
            Err(why) => {
                members[idx].rest = Some("held".to_owned());
                let prefix = if st.busy { "mid-turn past the bound and rest refused" } else { "rest refused" };
                held.push(HeldEntry { seat: Some(seat), why: format!("{prefix}: {why}") });
            }
        }
    }
    let retired: Vec<Value> = members
        .iter()
        .filter(|m| m.rest.as_deref() == Some("retired"))
        .map(|m| json!({"seat": m.seat, "session": m.session, "tab": m.handle}))
        .collect();
    members.retain(|m| m.rest.as_deref() != Some("retired"));
    manifest.retired = retired;
    manifest.members = members.clone();
    manifest.held = held.clone();
    if !req.dry {
        manifest.phase = "rests".to_owned();
        write_manifest(global, &manifest, true)?;
    }

    // Phase EXITS: after every rest stands, re-reading busy state right before each exit.
    for idx in 0..members.len() {
        let seat = members[idx].seat.clone();
        if !matches!(members[idx].rest.as_deref(), Some("rested" | "resting" | "would-rest")) {
            continue;
        }
        if members[idx].busy && !req.dry {
            members[idx].exit = Some("held-busy".to_owned());
            continue;
        }
        if !matches!(step, Step::GoOn(_)) && seat.eq_ignore_ascii_case(&req.by) {
            members[idx].exit = Some(if req.dry { "would-self" } else { "self" }.to_owned());
            continue;
        }
        let Some(record) = records.get(&seat) else {
            members[idx].exit = Some("not-running".to_owned());
            continue;
        };
        match ports.is_live(&seat, record) {
            Some(false) => {
                members[idx].exit = Some("not-running".to_owned());
                continue;
            }
            None => {
                members[idx].exit = Some(if req.dry { "would-hold-pane" } else { "held-pane" }.to_owned());
                held.push(HeldEntry {
                    seat: Some(seat),
                    why: "whether its process runs is UNKNOWN; nothing was exited".to_owned(),
                });
                continue;
            }
            Some(true) => {}
        }
        if req.dry {
            members[idx].exit = Some("would-exit".to_owned());
            continue;
        }
        // Re-read live busy state right before sending exit: another seat's busy_wait_s
        // during the rest phase may have elapsed since this seat's rest-phase snapshot.
        match ports.state(&seat) {
            Ok(fresh) => {
                members[idx].state = Some(fresh.state);
                if fresh.live {
                    members[idx].live = true;
                }
                members[idx].busy = fresh.busy;
                if fresh.busy {
                    members[idx].exit = Some("held-busy".to_owned());
                    held.push(HeldEntry {
                        seat: Some(seat),
                        why: "mid-turn at exit - its rest stands and takes effect when the turn ends".to_owned(),
                    });
                    manifest.phase = "exits".to_owned();
                    manifest.members = members.clone();
                    manifest.held = held.clone();
                    write_manifest(global, &manifest, true)?;
                    continue;
                }
            }
            Err(why) => {
                members[idx].exit = Some("held-busy".to_owned());
                held.push(HeldEntry {
                    seat: Some(seat),
                    why: format!("state unreadable before exit: {why}"),
                });
                manifest.phase = "exits".to_owned();
                manifest.members = members.clone();
                manifest.held = held.clone();
                write_manifest(global, &manifest, true)?;
                continue;
            }
        }
        if let Err(why) = ports.send_exit(&seat, record) {
            members[idx].exit = Some("refused".to_owned());
            held.push(HeldEntry { seat: Some(seat), why: format!("/exit refused: {why}") });
            manifest.phase = "exits".to_owned();
            manifest.members = members.clone();
            manifest.held = held.clone();
            write_manifest(global, &manifest, true)?;
            continue;
        }
        let deadline = ports.now() + cfg.exit_wait_s;
        let mut gone = ports.is_live(&seat, record) == Some(false);
        let mut confirmed = false;
        while !gone && ports.now() < deadline {
            let left = (deadline - ports.now()).max(0.0);
            if !confirmed && left > 0.0 && ports.confirm_exit_dialog(&seat, record, cfg.poll_s.min(left)) {
                confirmed = true;
                gone = ports.is_live(&seat, record) == Some(false);
                if gone {
                    break;
                }
            }
            let step = cfg.poll_s.min((deadline - ports.now()).max(0.0));
            if step > 0.0 {
                ports.sleep(step);
            }
            gone = ports.is_live(&seat, record) == Some(false);
        }
        if gone {
            members[idx].exit = Some("exited".to_owned());
            members[idx].cut = ports.cut_helpers(&seat);
            ports.tell_cut(&seat, record, &members[idx].cut);
        } else {
            members[idx].exit = Some("unverified".to_owned());
            held.push(HeldEntry {
                seat: Some(seat.clone()),
                why: format!("exit UNVERIFIED: exit was requested but {seat} is still live past the {:.0}s exit wait bound", cfg.exit_wait_s),
            });
        }
        manifest.phase = "exits".to_owned();
        manifest.members = members.clone();
        manifest.held = held.clone();
        write_manifest(global, &manifest, true)?;
    }
    manifest.members = members;
    manifest.held = held;
    if !req.dry {
        manifest.phase = "done".to_owned();
        write_manifest(global, &manifest, true)?;
    }
    Ok(manifest)
}

/// End ONLY the rest record this drain wrote (`rest_at` exact match), never a newer owner hold.
fn end_drain_rest(ports: &dyn WakePorts, m: &Member, because: &str) -> Result<(), String> {
    let Some(stamp) = m.rest_at.filter(|t| t.is_finite() && *t > 0.0) else {
        return Err("drain rest identity is UNKNOWN".to_owned());
    };
    match ports.rest(&m.seat) {
        Reader::Unknown(why) => Err(format!("standing rest custody is UNKNOWN ({why})")),
        Reader::Absent => Ok(()),
        Reader::Read(cur) if cur.at != stamp => {
            Err("standing rest changed since the drain; its owner's hold stands".to_owned())
        }
        Reader::Read(_) => ports.end_rest(&m.seat, because),
    }
}

/// Execute whole-fleet wake (`fleet fleet wake`).
pub fn wake(ports: &dyn WakePorts, global: &Path, req: &WakeRequest, cfg: &WakeConfig) -> Result<WakeReport, String> {
    wake_book(ports, global, req, cfg, false)
}

/// `fleet start`: the wake over the stop book. It holds the book only while it writes, so that a stop asked during a
/// start is served at once and wins.
pub fn start(ports: &dyn WakePorts, global: &Path, req: &WakeRequest, cfg: &WakeConfig) -> Result<WakeReport, String> {
    wake_book(ports, global, req, cfg, true)
}

fn wake_book(ports: &dyn WakePorts, global: &Path, req: &WakeRequest, cfg: &WakeConfig, stops: bool) -> Result<WakeReport, String> {
    let mut guard = match (req.dry, stops) {
        (true, _) => None,
        (false, true) => Some(acquire_stop(global)?),
        (false, false) => Some(acquire_transition(global, "wake")?),
    };
    let write = |m: &Manifest, update_latest: bool| if stops { write_stop(global, m) } else { write_manifest(global, m, update_latest) };
    let latest_manifest = match if stops { read_stop(global) } else { read_latest(global) } {
        Reader::Read(m) => m,
        Reader::Absent if stops => return Err("nobody is stopped".to_owned()),
        Reader::Absent => return Err("no fleet drain manifest - nothing was drained, so there is nobody to wake".to_owned()),
        Reader::Unknown(why) => return Err(format!("the fleet drain manifest is UNKNOWN ({why}); waking nobody")),
    };
    let latest_epoch = latest_manifest.epoch.clone();
    let mut m = if let Some(asked) = req.epoch.as_deref().filter(|e| *e != latest_epoch) {
        match read_epoch(global, asked) {
            Reader::Read(found) if found.epoch == asked => found,
            Reader::Read(found) => {
                return Err(format!(
                    "--epoch {asked} names a different drain ({}) - waking against the wrong manifest resumes nobody it should",
                    found.epoch
                ));
            }
            Reader::Absent => {
                return Err(format!(
                    "--epoch {asked} names no recorded drain (latest is {latest_epoch}) - nothing was woken"
                ));
            }
            Reader::Unknown(why) => return Err(format!("the fleet drain manifest for epoch {asked} is UNKNOWN ({why}); waking nobody")),
        }
    } else {
        latest_manifest
    };
    if !matches!(m.phase.as_str(), "done" | "rests" | "exits") {
        return Err("drain custody is incomplete or UNKNOWN; reconcile before waking".to_owned());
    }
    let scope_norm = req.scope.as_ref().map(Scope::normalized).transpose()?;
    let others_down = req.others_down.as_deref().map(str::trim).map(str::to_owned);
    if let Some(words) = &others_down {
        if !matches!(&scope_norm, Some(("seat", _))) || words.is_empty() {
            return Err("--others-stay-down needs --seat naming who wakes and the owner's words for why the rest stay down".to_owned());
        }
    }
    let named_indices: BTreeSet<usize> = if let Some((field, wants)) = &scope_norm {
        let mut matched = BTreeSet::new();
        let mut found = BTreeSet::new();
        for (idx, rec) in m.members.iter().enumerate() {
            let candidate = if *field == "seat" {
                rec.seat.as_str()
            } else {
                rec.family.as_deref().unwrap_or("")
            };
            let folded = candidate.to_ascii_lowercase();
            if wants.contains(&folded) {
                matched.insert(idx);
                found.insert(folded);
            }
        }
        let missing: Vec<&str> = wants.iter().filter(|w| !found.contains(*w)).map(String::as_str).collect();
        if !missing.is_empty() {
            return Err(format!(
                "--{field} {} names no member of epoch {} - the manifest stands, nothing was woken",
                missing.join(", "),
                m.epoch
            ));
        }
        matched
    } else {
        (0..m.members.len()).collect()
    };
    let idle_wants: Vec<String> = {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for s in &req.idle {
            let folded = s.trim().to_ascii_lowercase();
            if !folded.is_empty() && seen.insert(folded.clone()) {
                out.push(folded);
            }
        }
        out
    };
    if !idle_wants.is_empty() {
        let wakeable: BTreeSet<String> = named_indices.iter().map(|&i| m.members[i].seat.to_ascii_lowercase()).collect();
        let stray: Vec<&str> = idle_wants.iter().filter(|s| !wakeable.contains(*s)).map(String::as_str).collect();
        if !stray.is_empty() {
            return Err(format!(
                "idle {} names no member this wake brings back (epoch {}) - nothing was woken",
                stray.join(", "),
                m.epoch
            ));
        }
    }
    for rec in &mut m.members {
        rec.wake_idle = idle_wants.contains(&rec.seat.to_ascii_lowercase());
    }
    let update_latest = m.epoch == latest_epoch;
    let fleet_wide = scope_norm.is_none() || others_down.is_some();
    let target_indices: Vec<usize> = if fleet_wide {
        (0..m.members.len()).collect()
    } else {
        named_indices.iter().copied().collect()
    };
    let details = epoch_path(global, &m.epoch).unwrap_or_else(|| latest_path(global)).display().to_string();

    let (mut woken, mut kept, mut dormant, mut stayed) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut would, mut would_idle, mut would_hold) = (Vec::new(), Vec::new(), Vec::new());
    let mut held: Vec<HeldEntry> = Vec::new();
    let mut legs: Vec<(usize, bool)> = Vec::new();

    // Member-order decisions before concurrent resumes.
    for &idx in &target_indices {
        let prior = m.members[idx].wake.clone();
        if let Some(p) = prior.as_deref() {
            if RESOLVED_WAKES.contains(&p) {
                let seat = m.members[idx].seat.clone();
                match p {
                    "woken" => woken.push(seat),
                    "kept-resting" => kept.push(seat),
                    _ => dormant.push(seat),
                }
                continue;
            }
            if p == "admitting" {
                let why = "prior resume admission is ambiguous; reconcile with the seat owner before retry".to_owned();
                m.members[idx].wake_why = Some(why.clone());
                held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why });
                continue;
            }
        }
        let mut idle = false;
        // A rest with a date that the stop wrote over: put back while the date still holds.
        if let Some(until) = m.members[idx].rest_until_before {
            if until > ports.now() {
                if !req.dry {
                    if let Err(why) = ports.mark_rest(&m.members[idx].seat, "the rest it had before it was stopped", Some(until)) {
                        held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why: format!("its earlier rest was not put back: {why}") });
                        continue;
                    }
                }
                m.members[idx].wake = Some("kept-resting".to_owned());
                kept.push(m.members[idx].seat.clone());
                continue;
            }
            m.members[idx].was_resting = false;
        }
        let is_resting = m.members[idx].was_resting || m.members[idx].rest.as_deref() == Some("resting");
        let headless = ports.headless(&m.members[idx].seat, &m.members[idx]);
        if is_resting {
            let owner_rest_now = matches!(
                ports.rest(&m.members[idx].seat),
                Reader::Read(r) if !crate::wake::rest::over(&r, ports.now()) && r.kind.is_none()
            );
            if !(m.members[idx].live && named_indices.contains(&idx) && owner_rest_now && !headless) {
                m.members[idx].wake = Some("kept-resting".to_owned());
                kept.push(m.members[idx].seat.clone());
                continue;
            }
            idle = true;
        }
        if m.members[idx].wake_idle && m.members[idx].live && !headless {
            idle = true;
        }
        if m.members[idx].rest.is_none() && !m.members[idx].live {
            // Drain crashed during `rests` before visiting this member: never rested or exited.
            let seat = m.members[idx].seat.clone();
            if ports.is_live(&seat) == Some(true) {
                m.members[idx].wake = Some("woken".to_owned());
                woken.push(seat);
            } else {
                m.members[idx].wake = Some("dormant".to_owned());
                dormant.push(seat);
            }
            continue;
        }
        if !m.members[idx].live {
            if m.members[idx].rest.as_deref() == Some("rested") && !req.dry {
                m.members[idx].wake = Some("admitting".to_owned());
                write(&m, update_latest)?;
                let because = format!("fleet fleet wake (epoch {})", m.epoch);
                if let Err(why) = end_drain_rest(ports, &m.members[idx], &because) {
                    let msg = format!("dormant, and its drain rest not ended: {why}");
                    m.members[idx].wake_why = Some(msg.clone());
                    held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why: msg });
                    continue;
                }
            }
            m.members[idx].wake = Some("dormant".to_owned());
            dormant.push(m.members[idx].seat.clone());
            continue;
        }
        if let Some(words) = &others_down {
            if !named_indices.contains(&idx) {
                stayed.push(m.members[idx].seat.clone());
                if req.dry {
                    m.members[idx].wake = Some("would-stay-down".to_owned());
                    continue;
                }
                let reason = format!("stays down after fleet drain (fleet fleet wake, epoch {}): {words}", m.epoch);
                match ports.mark_rest(&m.members[idx].seat, &reason, None) {
                    Ok(_) => {
                        m.members[idx].wake = Some(STAYS_DOWN.to_owned());
                        m.members[idx].stay_down_rest = Some("open-ended".to_owned());
                    }
                    Err(why) => {
                        let msg = format!("stays down, but its rest could not be extended past the drain window: {why}");
                        m.members[idx].wake = Some("held".to_owned());
                        m.members[idx].wake_why = Some(msg.clone());
                        m.members[idx].stay_down_rest = Some(format!("not extended: {why}"));
                        held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why: msg });
                    }
                }
                continue;
            }
        }
        if req.dry {
            match ports.desired_down(&m.members[idx].seat) {
                Ok(Some(desc)) => {
                    m.members[idx].wake = Some("would-hold".to_owned());
                    would_hold.push(m.members[idx].seat.clone());
                    held.push(HeldEntry {
                        seat: Some(m.members[idx].seat.clone()),
                        why: format!("would hold, not resumed: {desc}"),
                    });
                }
                Err(why) => {
                    m.members[idx].wake = Some("would-hold".to_owned());
                    would_hold.push(m.members[idx].seat.clone());
                    held.push(HeldEntry {
                        seat: Some(m.members[idx].seat.clone()),
                        why: format!("would hold, not resumed: {why}"),
                    });
                }
                Ok(None) => {
                    m.members[idx].wake = Some("would-wake".to_owned());
                    would.push(m.members[idx].seat.clone());
                    if idle {
                        m.members[idx].idle = true;
                        would_idle.push(m.members[idx].seat.clone());
                    }
                }
            }
            continue;
        }
        match ports.desired_down(&m.members[idx].seat) {
            Ok(Some(desc)) => {
                let msg = format!("desired-down record stands ({desc})");
                m.members[idx].wake = Some("held".to_owned());
                m.members[idx].wake_why = Some(msg.clone());
                held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why: msg });
                continue;
            }
            Err(why) => {
                m.members[idx].wake = Some("held".to_owned());
                m.members[idx].wake_why = Some(why.clone());
                held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why });
                continue;
            }
            Ok(None) => {}
        }
        m.members[idx].idle = idle;
        legs.push((idx, idle));
    }

    enum WakeStep {
        AlreadyLive,
        Resumed,
    }
    enum WakeErr {
        Held(String),
        Admitting(String),
    }

    // Concurrent resume legs governed by `fleet_wake.resume_concurrency`.
    let mut pending: Vec<(usize, bool)> = Vec::new();
    if !req.dry && !legs.is_empty() {
        for &(idx, _) in &legs {
            m.members[idx].wake = Some("admitting".to_owned());
        }
        write(&m, update_latest)?;
        if stops {
            guard = None;
        }
        let because = format!("fleet fleet wake (epoch {})", m.epoch);
        let run_one = |idx: usize, idle: bool| -> Result<WakeStep, WakeErr> {
            let member = &m.members[idx];
            let live = ports
                .is_live(&member.seat)
                .ok_or_else(|| WakeErr::Held("whether its process runs is UNKNOWN; nothing was resumed".to_owned()))?;
            if (!idle || member.wake_idle) && member.rest.as_deref() == Some("rested") {
                end_drain_rest(ports, member, &because)
                    .map_err(|e| WakeErr::Held(format!("rest not ended: {e}")))?;
            }
            if live {
                return Ok(WakeStep::AlreadyLive);
            }
            ports.resume(&member.seat, idle).map(|_| WakeStep::Resumed).map_err(WakeErr::Admitting)
        };
        let results: Vec<Result<WakeStep, WakeErr>> = if cfg.resume_concurrency <= 1 || legs.len() < MIN_POOL_LEGS {
            legs.iter().map(|&(idx, idle)| run_one(idx, idle)).collect()
        } else {
            let slots: Vec<Mutex<Option<Result<WakeStep, WakeErr>>>> = (0..legs.len()).map(|_| Mutex::new(None)).collect();
            let cursor = AtomicUsize::new(0);
            let workers = cfg.resume_concurrency.min(legs.len());
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| fleetd_infra::dutyio::fold("fleetdrain-resume", || loop {
                        let pos = cursor.fetch_add(1, Ordering::Relaxed);
                        if pos >= legs.len() {
                            break;
                        }
                        let (idx, idle) = legs[pos];
                        let res = run_one(idx, idle);
                        if let Ok(mut guard) = slots[pos].lock() {
                            *guard = Some(res);
                        }
                    }));
                }
            });
            slots
                .into_iter()
                .map(|slot| {
                    slot.into_inner()
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| Err(WakeErr::Admitting("wake worker dropped its result".to_owned())))
                })
                .collect()
        };
        for ((idx, idle), res) in legs.into_iter().zip(results) {
            match res {
                Ok(WakeStep::AlreadyLive) => {
                    m.members[idx].wake = Some("woken".to_owned());
                    m.members[idx].wake_why = None;
                    woken.push(m.members[idx].seat.clone());
                }
                Ok(WakeStep::Resumed) => pending.push((idx, idle)),
                Err(WakeErr::Held(why)) => {
                    m.members[idx].wake = Some("held".to_owned());
                    m.members[idx].wake_why = Some(why.clone());
                    held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why });
                }
                Err(WakeErr::Admitting(why)) => {
                    m.members[idx].wake = Some("admitting".to_owned());
                    m.members[idx].wake_why = Some(why.clone());
                    held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why });
                }
            }
        }
    }

    // Post-resume verification loop bounded by `fleet_wake.verify_wait_s` and polling every `fleet_wake.poll_s`.
    if !req.dry && !pending.is_empty() {
        let deadline = ports.now() + cfg.verify_wait_s;
        let mut remaining = pending;
        let mut last_err: BTreeMap<usize, String> = BTreeMap::new();
        loop {
            let mut still = Vec::new();
            for (idx, idle) in remaining {
                match ports.verify(&m.members[idx].seat, idle) {
                    Ok(()) => {
                        m.members[idx].wake = Some("woken".to_owned());
                        m.members[idx].wake_why = None;
                        woken.push(m.members[idx].seat.clone());
                    }
                    Err(why) => {
                        last_err.insert(idx, why);
                        still.push((idx, idle));
                    }
                }
            }
            if still.is_empty() {
                break;
            }
            let now = ports.now();
            if now >= deadline {
                for (idx, _) in still {
                    let why = last_err.remove(&idx).unwrap_or_else(|| "unverified past verify_wait_s".to_owned());
                    m.members[idx].wake = Some("held".to_owned());
                    m.members[idx].wake_why = Some(why.clone());
                    held.push(HeldEntry { seat: Some(m.members[idx].seat.clone()), why });
                }
                break;
            }
            let step = cfg.poll_s.min((deadline - now).max(WAIT_FLOOR_S));
            if step > 0.0 {
                ports.sleep(step);
            }
            remaining = still;
        }
    }

    // Preserve deterministic member order for woken and held lists.
    let order: BTreeMap<String, usize> = m.members.iter().enumerate().map(|(i, r)| (r.seat.clone(), i)).collect();
    woken.sort_by_key(|s| order.get(s).copied().unwrap_or(usize::MAX));
    held.sort_by_key(|h| h.seat.as_deref().and_then(|s| order.get(s).copied()).map(|i| i + 1).unwrap_or(0));

    let woken_idle: Vec<String> = m
        .members
        .iter()
        .filter(|r| r.idle && woken.contains(&r.seat))
        .map(|r| r.seat.clone())
        .collect();
    let needs_click: Vec<String> = target_indices
        .iter()
        .filter_map(|&idx| {
            let r = &m.members[idx];
            let ok = matches!(
                r.wake.as_deref(),
                Some("woken" | "kept-resting" | "dormant" | "would-wake" | "would-stay-down" | "would-hold" | STAYS_DOWN)
            );
            (!ok).then(|| r.seat.clone())
        })
        .collect();

    if !req.dry && !stayed.is_empty() {
        let at = ports.now();
        let why_words = others_down.clone().unwrap_or_default();
        for r in m.members.iter().filter(|r| r.wake.as_deref() == Some(STAYS_DOWN)) {
            m.retired.push(json!({
                "seat": r.seat,
                "session": r.session,
                "tab": r.handle,
                "why": why_words,
                "by": req.by,
                "at": at,
                "stays_down": true,
                "rest": r.stay_down_rest,
            }));
        }
        m.members.retain(|r| r.wake.as_deref() != Some(STAYS_DOWN));
    }
    if fleet_wide && !req.dry && held.is_empty() {
        let at = ports.now();
        if at.is_finite() && at > 0.0 {
            m.woken_at = Some(at);
        }
    }
    if let Some(scope) = &req.scope {
        if !req.dry {
            let mut rec = json!({"scope": scope.to_value(), "by": req.by, "at": ports.now()});
            if let Some(words) = &others_down {
                rec["others_stay_down"] = json!(words);
            }
            m.recalls.push(rec);
        }
    }
    m.wake_held = held.clone();
    if stops && !req.dry {
        // Read again under the book's lock: what a stop took back meanwhile keeps the stop's words.
        if guard.is_none() {
            guard = Some(acquire_stop(global)?);
        }
        if let Reader::Read(mut book) = read_stop(global) {
            for now_held in &mut book.members {
                match m.members.iter().find(|x| x.seat == now_held.seat) {
                    Some(x) if x.rest_at == now_held.rest_at => *now_held = x.clone(),
                    Some(x) if x.wake.is_some() => ports.recut(&now_held.seat),
                    _ => {}
                }
            }
            let resolved = book.members.iter().all(|x| x.wake.as_deref().is_some_and(|w| RESOLVED_WAKES.contains(&w)));
            book.woken_at = resolved.then(|| ports.now());
            book.wake_held = held.clone();
            write_stop(global, &book)?;
        }
    } else if !req.dry {
        write(&m, update_latest)?;
    }
    drop(guard);

    Ok(WakeReport {
        epoch: m.epoch,
        woken,
        woken_idle,
        kept_resting: kept,
        dormant,
        stayed_down: stayed,
        dry: req.dry,
        would_wake: would,
        would_wake_idle: would_idle,
        would_hold,
        held,
        needs_click,
        details,
        members: m.members,
    })
}
