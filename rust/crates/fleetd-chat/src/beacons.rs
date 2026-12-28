//! Two kinds of waiter wake a seat: one armed through this resident and still live (the owed index's
//! `owedindex.live_waiter`), and an OLD RELEASE's `fleet chat wait`, which registers `<casefold seat>.<pid>.json` under
//! `<global>/.state/beacons` and stamps `ended` on its own row when a one-shot rings (`end_wait`). A one-shot's exit IS
//! the wake, so a row that ended inside the re-arm grace reads WAKING, not dead, exactly as the census reads it.

use crate::error::{ChatError, Result};
use crate::store::ChatStore;
use crate::settings::Settings;
use crate::render::truthy as render_truthy;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const COVERED: &str = "covered";
pub const WAKING: &str = "WAKING";
pub const BUSY: &str = "BUSY";
pub const DEAF: &str = "DEAF";
pub const PANE: &str = "PANE";
/// `wake_path`'s word for a registered seat that has not begun: it holds no roster row, so no row can be owed by it and
/// the post door refuses one to it (postop.rs). It has no beacon because it has not started, not because it stopped.
pub const NOT_BEGUN: &str = "NOT-BEGUN";

pub const NOT_WAITING: &[&str] = &["arming", "deferring"];
/// The end causes a one-shot's or a WARM wait's exit records, after which it reads WAKING inside the re-arm grace.
pub const ONCE_HOWS: &[&str] = &["once", "warm-expiry"];

/// How long a seat must stand proven down before its open asks are told it has ended: ten minutes, so a seat whose
/// program is only restarting (its own relaunch already promised is a start pending, never read here) is never named
/// ended. A retired seat is an end at once and does not wait this out.
pub const ENDED_AFTER_S: f64 = 600.0;

pub const STOPPED_HOWS: &[&str] = &[
    "no_reader",
    "superseded",
    "error",
    "auth-failure",
    "cap-expiry",
    "warm-expiry",
    "lease-inferred",
    "unknown",
];
pub const STOPPED_TTL_S: f64 = 6.0 * 3600.0;

// ---------------------------------------------------------------------------
// The cross-duty readings — filled by the caller, Unknown where nothing is built.
// ---------------------------------------------------------------------------

/// A cross-duty reading the census cannot make itself. `Unknown` never denies a wake path: an unproven row is not DEAF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading<T> {
    Known(T),
    Unknown,
}

impl<T> Default for Reading<T> {
    /// The default reading is `Unknown`: a bare caller reads the registry half only.
    fn default() -> Self {
        Reading::Unknown
    }
}

impl<T> Reading<T> {
    pub fn known(value: T) -> Self {
        Reading::Known(value)
    }
}

pub type ProveFn = fn(u64, &Path) -> Option<Proven>;

/// A live pid's proof of what it waits for: the seat `waiters.prove` names, its start time, and whether `waiters.wakes`
/// found its output reaching a reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proven {
    pub seat: String,
    pub start: u64,
    pub wakes: bool,
}

/// What a caller supplies from the duties the census stands on. Every field defaults to unbound, so a bare caller reads
/// the registry half only and never fabricates a verdict from a reading it cannot make.
#[derive(Debug, Clone, Default)]
pub struct Readings {
    pub prove: Option<ProveFn>,
    pub pane_wakes: Reading<bool>,
    pub down: Reading<Option<String>>,
    /// `owedindex.live_waiter(seat)` (duty 09 data plane): the pid of a live wait armed through this resident, or `None`.
    pub live_waiter: Reading<Option<u64>>,
    /// [`busy_hook`] (duty 09 + roster + duty 2's hook record): whether the seat is in a turn inside the live-turn window.
    /// Unknown where the caller does not bind it; the post door and the meld invite bind it (`Poster::wake_verdict`).
    pub busy: Reading<bool>,
}

// ---------------------------------------------------------------------------
// The registry: where the rows live and how a name reads.
// ---------------------------------------------------------------------------

pub fn registry_key(seat: &str) -> String {
    seat.to_lowercase()
}

/// `<global>/.state/beacons`.
pub fn registry_dir(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("beacons")
}

pub fn row_name(name: &str) -> Option<(String, u64)> {
    let stem_ext = name.strip_suffix(".json")?;
    let (stem, pid) = stem_ext.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((stem.to_string(), pid.parse().ok()?))
}

/// Any process holds this pid.
pub fn pid_running(pid: u64, proc: &Path) -> bool {
    #[cfg(target_os = "macos")]
    if proc == Path::new("/proc") {
        return u32::try_from(pid).is_ok_and(fleetd_infra::proc::pid_alive);
    }
    proc.join(pid.to_string()).exists()
}

/// Streaming Monitor lease duration in seconds (prior default `beacons.lease_s`).
pub const LEASE_S: f64 = fleetd_seats::wake::waiters::LEASE_S as f64;
/// Seconds past a beacon's end during which a seat still counts as re-arming (`WAKING`; prior default `beacons.rearm_grace_s`).
pub const REARM_GRACE_S: f64 = 600.0;
/// Clock/timer skew margin in seconds around beacon expiry boundaries (prior default `beacons.expiry_skew_s`).
pub const EXPIRY_SKEW_S: f64 = 60.0;
/// Seconds ended beacon registry rows are retained for diagnostics before prune (prior default `beacons.history_s`).
pub const HISTORY_S: f64 = 86_400.0;
/// Maximum ended beacon registry rows retained per seat before oldest eviction (prior default `beacons.history_per_seat`).
pub const HISTORY_PER_SEAT: usize = 10;

pub fn horizon_s(_settings: &Settings) -> f64 {
    LEASE_S + REARM_GRACE_S + EXPIRY_SKEW_S
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegistryRow {
    pub name: String,
    pub stem: String,
    pub pid: u64,
    pub mtime: f64,
}

/// The knobs [`partition_seat_rows`] reads: when "now" is, where the procfs lives, and the three settings that decide
/// how old a row may be and how many ended rows a seat keeps.
#[derive(Clone, Copy)]
struct PartitionKnobs<'a> {
    now: f64,
    proc: &'a Path,
    floor: f64,
    history: f64,
    depth: usize,
}

pub fn select(
    where_: &Path,
    seat: Option<&str>,
    now: f64,
    proc: &Path,
    settings: &Settings,
) -> Result<(Vec<RegistryRow>, Vec<RegistryRow>)> {
    let names = match fs::read_dir(where_) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let key = seat.map(registry_key);
    let floor = horizon_s(settings);
    let history = HISTORY_S;
    let depth = HISTORY_PER_SEAT;

    let mut by_seat: BTreeMap<String, Vec<RegistryRow>> = BTreeMap::new();
    for entry in names.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((stem, pid)) = row_name(&name) else {
            continue;
        };
        if let Some(want) = &key {
            if stem.to_lowercase() != *want {
                continue;
            }
        }
        let mtime = match entry.metadata() {
            Ok(meta) => match meta.modified() {
                Ok(t) => t
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(now),
                Err(_) => now,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // pruned between listing and stat
            Err(_) => now, // unstatable: young until proven old, never dropped on a failed read
        };
        by_seat.entry(stem.to_lowercase()).or_default().push(RegistryRow {
            name,
            stem,
            pid,
            mtime,
        });
    }

    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    let knobs = PartitionKnobs { now, proc, floor, history, depth };
    for (_, mut rows) in by_seat {
        partition_seat_rows(&mut rows, knobs, &mut kept, &mut dropped);
    }
    Ok((kept, dropped))
}

fn partition_seat_rows(
    rows: &mut [RegistryRow],
    knobs: PartitionKnobs<'_>,
    kept: &mut Vec<RegistryRow>,
    dropped: &mut Vec<RegistryRow>,
) {
    rows.sort_by(|a, b| {
        b.mtime
            .partial_cmp(&a.mtime)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    let mut ended = 0usize;
    for row in rows.iter().cloned() {
        let age = knobs.now - row.mtime;
        if pid_running(row.pid, knobs.proc) || age <= knobs.floor {
            kept.push(row);
        } else if age <= knobs.history && ended < knobs.depth {
            ended += 1;
            kept.push(row);
        } else {
            dropped.push(row);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub kept: usize,
    pub dropped: usize,
    pub tmp: usize,
    pub stopped: usize,
    pub unproven: usize,
    pub skipped: usize,
}

pub fn prune(
    where_: &Path,
    now: f64,
    proc: &Path,
    settings: &Settings,
    apply: bool,
) -> Result<PruneReport> {
    let (kept, dropped) = select(where_, None, now, proc, settings)?;
    let mut out = PruneReport {
        kept: kept.len(),
        ..PruneReport::default()
    };
    let history = HISTORY_S;
    let names: Vec<String> = match fs::read_dir(where_) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(ChatError::Io(e)),
    };
    for name in names {
        let kind = if name.ends_with(".tmp") {
            "tmp"
        } else if name.ends_with(".stopped.json") {
            "stopped"
        } else if name.ends_with(".unproven.json") {
            "unproven"
        } else {
            continue;
        };
        let path = where_.join(&name);
        let age = match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() => match m.modified() {
                Ok(t) => now
                    - t.duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(now),
                Err(_) => continue,
            },
            _ => continue,
        };
        // The unproven arm record is history like an ended row: kept beacons.history_s after its last write.
        let limit = if kind == "stopped" { STOPPED_TTL_S } else { history };
        if age > limit {
            match kind {
                "tmp" => out.tmp += 1,
                "stopped" => out.stopped += 1,
                _ => out.unproven += 1,
            }
            if apply {
                let _ = fs::remove_file(&path);
            }
        }
    }
    for row in dropped {
        let path = where_.join(&row.name);
        // Re-prove gone and unchanged at the unlink: a waiter that registered on a reused pid in between keeps its row.
        let unchanged = fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .and_then(|m| m.modified().ok())
            .map(|t| {
                t.duration_since(std::time::UNIX_EPOCH)
                    .map(|d| (d.as_secs_f64() - row.mtime).abs() < 1e-6)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if pid_running(row.pid, proc) || !unchanged {
            out.skipped += 1;
            continue;
        }
        if apply {
            let _ = fs::remove_file(&path);
        }
        out.dropped += 1;
    }
    Ok(out)
}

pub fn entries(where_: &Path, seat: &str, now: f64, proc: &Path, settings: &Settings) -> (Vec<RegistryRow>, bool) {
    match select(where_, Some(seat), now, proc, settings) {
        Ok((kept, _dropped)) => (kept, false),
        Err(_) => (Vec::new(), true),
    }
}

pub fn row_body(where_: &Path, row: &RegistryRow) -> Option<serde_json::Value> {
    let bytes = match fleetd_infra::filecache::read_bounded(&where_.join(&row.name), 4 << 20) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(serde_json::json!({"pid": row.pid, "unreadable": true})),
    };
    let mut obj = match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(v) if v.is_object() => v,
        _ => serde_json::json!({"unreadable": true}),
    };
    if let Some(map) = obj.as_object_mut() {
        map.insert("pid".into(), serde_json::json!(row.pid));
        map.insert("written".into(), serde_json::json!(row.mtime));
    }
    Some(obj)
}

// ---------------------------------------------------------------------------
// Registration: persist a proven process incarnation across resident restarts.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct WaitArm<'a> {
    pub seat: &'a str,
    pub pid: u64,
    pub starttime: u64,
    pub session: Option<&'a str>,
    pub follow: bool,
    pub room: Option<&'a str>,
    pub arm: Option<serde_json::Map<String, serde_json::Value>>,
}

pub fn register_wait(global_dir: &Path, arm: &WaitArm<'_>, now: f64) -> Result<PathBuf> {
    if !valid_name(arm.seat) {
        return Ok(PathBuf::new());
    }
    let dir = registry_dir(global_dir);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.{}.json", registry_key(arm.seat), arm.pid));
    let mut armed = now;
    let existing = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(ChatError::Io(e)),
    };
    if let Some(old) = existing.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok()) {
        let same_start = old.get("starttime").and_then(serde_json::Value::as_u64) == Some(arm.starttime);
        let same_session = old.get("session").and_then(serde_json::Value::as_str) == arm.session;
        let ended = old.get("ended").is_some_and(|v| !v.is_null());
        if same_start && same_session && !ended {
            armed = old.get("armed").and_then(serde_json::Value::as_f64).unwrap_or(now);
        }
    }
    let mut waiter = serde_json::Map::new();
    waiter.insert("follow".into(), serde_json::json!(arm.follow));
    waiter.insert(
        "room".into(),
        arm.room.map(|r| serde_json::json!(r)).unwrap_or(serde_json::Value::Null),
    );
    if let Some(extra) = &arm.arm {
        for (k, v) in extra {
            waiter.insert(k.clone(), v.clone());
        }
    }
    let row = serde_json::json!({
        "seat": arm.seat,
        "pid": arm.pid,
        "starttime": arm.starttime,
        "session": arm.session,
        "armed": armed,
        "phase": "waiting",
        "waiter": serde_json::Value::Object(waiter),
    });
    crate::store::atomic_write(&path, &serde_json::to_vec(&row)?)?;
    Ok(path)
}

pub fn end_wait(global_dir: &Path, seat: &str, pid: u64, how: &str, now: f64) -> Result<()> {
    if !valid_name(seat) {
        return Ok(());
    }
    stamp_end(&registry_dir(global_dir).join(format!("{}.{}.json", registry_key(seat), pid)), how, now)
}

/// Stamp `ended` and `ended_how` on the record at `path`; a record that is gone is no fault.
fn stamp_end(path: &Path, how: &str, now: f64) -> Result<()> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let mut row = serde_json::from_slice::<serde_json::Value>(&bytes)?;
    if !row.is_object() {
        return Err(ChatError::UnknownStorage(format!(
            "beacon row {} is not a JSON object",
            path.display()
        )));
    }
    if let Some(map) = row.as_object_mut() {
        map.insert("ended".into(), serde_json::json!(now));
        map.insert("ended_how".into(), serde_json::json!(how));
    }
    crate::store::atomic_write(path, &serde_json::to_vec(&row)?)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The UNPROVEN arm: a wait whose process incarnation could not be proved.
// ---------------------------------------------------------------------------

/// `<global>/.state/beacons/<seat>.unproven.json`: the seat's one record of a wait that armed with no proved process
/// incarnation (the front named no kernel peer pid, or the pid's start time did not read). It is not a registry row:
/// `row_name` never lists it, so no liveness reader (`select`, `waking`, the census) takes it for a waiter or a wake
/// path, and its arm spends no stopped record. It exists so an arm is still an event: the Stop's beacon latch
/// (fleetd-hooks lane_stop.rs `newest_arm`) moves on it, where before such an arm left no trace and a re-stop passed.
pub fn unproven_path(global_dir: &Path, seat: &str) -> PathBuf {
    registry_dir(global_dir).join(format!("{}.unproven.json", registry_key(seat)))
}

/// Record a wait that armed unproven (`pid` the kernel's peer when one was named, its start time unread). The same
/// wait again (same pid or none, same session, not ended: a hold that expired re-arms from the same process) keeps its
/// `armed` stamp, as `register_wait` keeps a proved row's; otherwise the arm is fresh. Returns the path written.
#[allow(clippy::too_many_arguments)]
pub fn register_unproven(
    global_dir: &Path,
    seat: &str,
    pid: Option<u64>,
    session: Option<&str>,
    follow: bool,
    room: Option<&str>,
    why: &str,
    now: f64,
) -> Result<PathBuf> {
    if !valid_name(seat) {
        return Ok(PathBuf::new());
    }
    fs::create_dir_all(registry_dir(global_dir))?;
    let path = unproven_path(global_dir, seat);
    let mut armed = now;
    let existing = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(ChatError::Io(e)),
    };
    if let Some(old) = existing {
        let same_pid = old.get("pid").and_then(serde_json::Value::as_u64) == pid;
        let same_session = old.get("session").and_then(serde_json::Value::as_str) == session;
        let ended = old.get("ended").is_some_and(|v| !v.is_null());
        if same_pid && same_session && !ended {
            armed = old.get("armed").and_then(serde_json::Value::as_f64).unwrap_or(now);
        }
    }
    let row = serde_json::json!({
        "seat": seat,
        "pid": pid,
        "starttime": null,
        "session": session,
        "armed": armed,
        "proven": false,
        "why": why,
        "waiter": {"follow": follow, "room": room},
    });
    crate::store::atomic_write(&path, &serde_json::to_vec(&row)?)?;
    Ok(path)
}

/// End the seat's unproven arm (`once`: it rang; `superseded`), as `end_wait` ends a proved row.
pub fn end_unproven(global_dir: &Path, seat: &str, how: &str, now: f64) -> Result<()> {
    if !valid_name(seat) {
        return Ok(());
    }
    stamp_end(&unproven_path(global_dir, seat), how, now)
}

// ---------------------------------------------------------------------------
// The STOPPED record: a beacon that exited without waking its seat.
// ---------------------------------------------------------------------------

/// `<global>/.state/beacons/<seat>.stopped.json`.
pub fn stopped_path(global_dir: &Path, seat: &str) -> PathBuf {
    registry_dir(global_dir).join(format!("{}.stopped.json", registry_key(seat)))
}

#[allow(clippy::too_many_arguments)]
pub fn record_stopped(
    global_dir: &Path,
    seat: &str,
    pid: u64,
    how: &str,
    why: Option<&str>,
    by: Option<&str>,
    waiters: &[(u64, u64)],
    now: f64,
    agent: Option<bool>,
) -> Result<()> {
    if !valid_name(seat) || !STOPPED_HOWS.contains(&how) {
        return Ok(());
    }
    let judged: Vec<serde_json::Value> = waiters
        .iter()
        .map(|(p, s)| serde_json::json!([p, s]))
        .collect();
    let judged_value = if judged.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::Array(judged)
    };
    let dir = registry_dir(global_dir);
    fs::create_dir_all(&dir)?;
    let path = stopped_path(global_dir, seat);
    // This reading's proof about the program, applied to a record: a GONE proof (`Some(false)`) stamps `gone_at` once
    // and never moves it; an ALIVE proof (`Some(true)`) REMOVES it, for a gone proof the alive reading made stale (a
    // seat gone once, back but DEAF, then gone again waits its ten minutes from the new proof); an UNKNOWN proof
    // (`None`) never sets nor removes it. Returns whether the record changed.
    let apply_agent = |rec: &mut serde_json::Value| -> bool {
        let Some(map) = rec.as_object_mut() else { return false };
        match agent {
            Some(false) => {
                if map.get("gone_at").is_none() {
                    map.insert("gone_at".into(), serde_json::json!(now));
                    true
                } else {
                    false
                }
            }
            Some(true) => map.remove("gone_at").is_some(),
            None => false,
        }
    };
    if let Some(held) = read_stopped(global_dir, seat, now)? {
        let same_how = held.get("how").and_then(serde_json::Value::as_str) == Some(how);
        let same_by = match by {
            None => true,
            Some(b) => held.get("by").and_then(serde_json::Value::as_str) == Some(b),
        };
        if same_how && same_by {
            let same_waiters = held.get("waiters") == Some(&judged_value)
                || (held.get("waiters").map(serde_json::Value::is_null).unwrap_or(true) && judged_value.is_null());
            if by.is_none() || same_waiters {
                let mut updated = held;
                if apply_agent(&mut updated) {
                    crate::store::atomic_write(&path, &serde_json::to_vec(&updated)?)?;
                }
                return Ok(());
            }
            let mut updated = held;
            if let Some(map) = updated.as_object_mut() {
                map.insert("waiters".into(), judged_value);
            }
            apply_agent(&mut updated);
            crate::store::atomic_write(&path, &serde_json::to_vec(&updated)?)?;
            return Ok(());
        }
    }
    let mut row = serde_json::json!({
        "seat": seat,
        "pid": pid,
        "how": how,
        "at": now,
        "why": why.map(|w| w.chars().take(400).collect::<String>()),
        "by": by,
        "waiters": judged_value,
    });
    apply_agent(&mut row);
    crate::store::atomic_write(&path, &serde_json::to_vec(&row)?)?;
    Ok(())
}

pub fn clear_stopped(global_dir: &Path, seat: &str) {
    let _ = fs::remove_file(stopped_path(global_dir, seat));
}

fn read_stopped(global_dir: &Path, seat: &str, now: f64) -> Result<Option<serde_json::Value>> {
    let bytes = match fleetd_infra::filecache::read_bounded(&stopped_path(global_dir, seat), 1 << 20) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let Ok(row) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(None);
    };
    if !row.is_object() {
        return Ok(None);
    }
    if !row
        .get("how")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|h| STOPPED_HOWS.contains(&h))
    {
        return Ok(None);
    }
    // beacons.py stopped: `float(row.get("at"))`, Python's float().
    let Some(at) = fleetd_infra::json::py_float(row.get("at")) else {
        return Ok(None);
    };
    if (0.0..=STOPPED_TTL_S).contains(&(now - at)) {
        Ok(Some(row))
    } else {
        Ok(None)
    }
}

/// The seat's last STOPPED beacon inside `STOPPED_TTL_S`, or `None`.
pub fn stopped(global_dir: &Path, seat: &str, now: f64) -> Option<serde_json::Value> {
    read_stopped(global_dir, seat, now).ok().flatten()
}

// ---------------------------------------------------------------------------
// Liveness and the wake path.
// ---------------------------------------------------------------------------

pub fn alive(row: &serde_json::Value, proc: &Path) -> bool {
    let Some(pid) = row.get("pid").and_then(serde_json::Value::as_u64) else {
        return false;
    };
    let Some(now) = starttime(pid, proc) else {
        return false;
    };
    match row.get("starttime").and_then(serde_json::Value::as_u64) {
        None => true,
        Some(want) => want == now,
    }
}

/// The process's `(start time ticks, session id)` from `/proc/<pid>/stat` (or `libproc`/`getsid` on macOS when
/// `proc` is `/proc`), or `None` when gone or zombie/dead.
pub(crate) fn proc_life_sid(pid: u64, proc: &Path) -> Option<(u64, i64)> {
    #[cfg(target_os = "macos")]
    if proc == Path::new("/proc") {
        return u32::try_from(pid).ok().and_then(fleetd_infra::proc::process_life_sid);
    }
    let Ok(raw) = fleetd_infra::fs::read_regular(&proc.join(pid.to_string()).join("stat")) else {
        return None;
    };
    let rest = raw.get(raw.iter().rposition(|&b| b == b')')? + 1..)?;
    let fields: Vec<&[u8]> = rest.split(|b| b.is_ascii_whitespace()).filter(|s| !s.is_empty()).collect();
    // After ") ": field 3 is state (idx 0), field 6 is sid (idx 3), field 22 is starttime (idx 19).
    if matches!(*fields.first()?, b"Z" | b"X") { return None; }
    let sid = std::str::from_utf8(fields.get(3)?).ok()?.parse().ok()?;
    let start = std::str::from_utf8(fields.get(19)?).ok()?.parse().ok()?;
    Some((start, sid))
}

pub fn starttime(pid: u64, proc: &Path) -> Option<u64> { proc_life_sid(pid, proc).map(|(start, _)| start) }

fn phase_not_waiting(row: &serde_json::Value) -> bool {
    row.get("phase")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|p| NOT_WAITING.contains(&p))
}

pub fn proven_wake(row: &serde_json::Value, seat: &str, proc: &Path, readings: &Readings) -> bool {
    if phase_not_waiting(row) || !row.get("ended").map(serde_json::Value::is_null).unwrap_or(true) {
        return false;
    }
    if !row.get("pid").is_some_and(serde_json::Value::is_u64) || render_truthy(row.get("unreadable")) {
        return false;
    }
    if !alive(row, proc) {
        return false;
    }
    let Some(prove_fn) = readings.prove else {
        // No waiters reader bound: the process is alive and not ended, but its argv is unproven. Unknown, not a verdict:
        // the row is not a proven wake path, but nothing here calls the seat DEAF from it either (see `wake_path`).
        return false;
    };
    let pid = row.get("pid").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let Some(proof) = prove_fn(pid, proc) else { return false };
    if !proof.seat.eq_ignore_ascii_case(seat) {
        return false;
    }
    if let Some(want) = row.get("starttime").and_then(serde_json::Value::as_u64) {
        if want != proof.start {
            return false;
        }
    }
    proof.wakes
}


pub fn once_age(row: &serde_json::Value, now: f64, _settings: &Settings) -> Option<f64> {
    if phase_not_waiting(row) {
        return None;
    }
    if !row
        .get("ended_how")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|h| ONCE_HOWS.contains(&h))
    {
        return None;
    }
    let past = now - fleetd_infra::json::py_float(row.get("ended"))?;
    let grace = REARM_GRACE_S;
    let skew = EXPIRY_SKEW_S;
    if -skew <= past && past <= grace {
        Some(past)
    } else {
        None
    }
}

fn positive(value: Option<f64>) -> Option<f64> {
    let got = value?;
    (got.is_finite() && got > 0.0).then_some(got)
}

pub fn cap_deadline(row: &serde_json::Value, _settings: &Settings) -> Option<f64> {
    let waiter = row
        .get("waiter")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
    let armed = positive(fleetd_infra::json::py_float(row.get("armed")))?;
    if let Some(timeout) = positive(fleetd_infra::json::py_float(waiter.get("timeout"))) {
        return Some(armed + timeout);
    }
    if render_truthy(waiter.get("follow")) {
        return Some(armed + LEASE_S);
    }
    None
}

/// True when a capped watch with no recorded end was last written too long before its declared cap for the cap to have
/// ended it: every `chat.wait` hold rewrites its row (`written`, the file's mtime), so a running watch is never more than
/// `chat.wait_hold_ms` behind.
pub fn ended_early(row: &serde_json::Value, settings: &Settings) -> bool {
    let unrecorded = ["ended", "ended_how"].iter().all(|k| row.get(*k).is_none_or(serde_json::Value::is_null));
    let hold = settings.int("chat.wait_hold_ms").max(0) as f64 / 1000.0;
    let skew = EXPIRY_SKEW_S;
    unrecorded && cap_deadline(row, settings).zip(row.get("written").and_then(serde_json::Value::as_f64))
        .is_some_and(|(deadline, written)| written + hold + skew < deadline - skew)
}

pub fn cap_lapsed(row: &serde_json::Value, now: f64, settings: &Settings) -> bool {
    if phase_not_waiting(row)
        || row.get("ended_how").is_some_and(|v| !v.is_null())
        || row.get("ended").is_some_and(|v| !v.is_null())
        || ended_early(row, settings)
    {
        return false;
    }
    match cap_deadline(row, settings) {
        Some(deadline) => now >= deadline - EXPIRY_SKEW_S,
        None => false,
    }
}

pub fn cap_age(row: &serde_json::Value, now: f64, settings: &Settings) -> Option<f64> {
    if !cap_lapsed(row, now, settings) {
        return None;
    }
    let past = now - cap_deadline(row, settings)?;
    let grace = REARM_GRACE_S;
    let skew = EXPIRY_SKEW_S;
    if -skew <= past && past <= grace {
        Some(past)
    } else {
        None
    }
}

pub fn lease_age(row: &serde_json::Value, now: f64, settings: &Settings) -> Option<f64> {
    if phase_not_waiting(row)
        || row.get("ended_how").is_some_and(|v| !v.is_null())
        || row.get("ended").is_some_and(|v| !v.is_null())
    {
        return None;
    }
    if cap_deadline(row, settings).is_some() {
        return None;
    }
    let armed = fleetd_infra::json::py_float(row.get("armed"))?;
    let past = now - armed - LEASE_S;
    let grace = REARM_GRACE_S;
    let skew = EXPIRY_SKEW_S;
    if -skew <= past && past <= grace {
        Some(past)
    } else {
        None
    }
}

pub fn terminal_state(row: &serde_json::Value, now: f64, settings: &Settings) -> serde_json::Value {
    let how = row.get("ended_how").and_then(serde_json::Value::as_str);
    let capped = cap_lapsed(row, now, settings);
    let age = if how.is_some_and(|h| ONCE_HOWS.contains(&h)) {
        once_age(row, now, settings)
    } else if capped {
        cap_age(row, now, settings)
    } else {
        lease_age(row, now, settings)
    };
    let cause = how.map(str::to_string).unwrap_or_else(|| {
        if capped {
            "cap-expiry".into()
        } else if age.is_some() {
            "lease-inferred".into()
        } else {
            "unknown".into()
        }
    });
    let why = match how {
        Some("warm-expiry") => "WARM beacon reached its own expiry and exited".to_string(),
        Some("once") => "one-shot beacon delivered its wake and exited".to_string(),
        _ if cause == "cap-expiry" => "beacon reached its own declared cap and exited (cap expiry)".to_string(),
        _ if cause == "lease-inferred" => "beacon reached its lease and exited (expiry inferred)".to_string(),
        Some(h) => format!("beacon ended ({h})"),
        None if ended_early(row, settings) => "beacon last written before its cap; terminal cause UNKNOWN".to_string(),
        None => "beacon is gone; terminal cause UNKNOWN".to_string(),
    };
    let expired = how.is_some_and(|h| ONCE_HOWS.contains(&h))
        || cause == "cap-expiry"
        || cause == "lease-inferred";
    let mut out = row.clone();
    if let Some(map) = out.as_object_mut() {
        map.insert("state".into(), serde_json::json!(if expired { "EXPIRED" } else { "GONE" }));
        map.insert("cause".into(), serde_json::json!(cause));
        map.insert("why".into(), serde_json::json!(why));
        map.insert(
            "rearm_age".into(),
            age.map(|a| serde_json::json!(a)).unwrap_or(serde_json::Value::Null),
        );
    }
    out
}

pub fn terminal_reason(rows: &[serde_json::Value]) -> String {
    let mut seen = std::collections::BTreeSet::new();
    let mut ordered = Vec::new();
    for row in rows {
        if let Some(why) = row.get("why").and_then(serde_json::Value::as_str) {
            if seen.insert(why.to_string()) {
                ordered.push(why.to_string());
            }
        }
    }
    ordered.join("; ")
}

fn ago(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m", s / 60)
    }
}

/// A SEAT ONLY ITS PANE WAKES (`readings.pane_wakes`) reads PANE, or DEAF when its program is measured DOWN: never
/// COVERED or WAKING from a wait it armed, because no wait wakes it. A one-shot exits between its wake and the next arm,
/// even while the seat works: where no beacon is WAKING, first veto a measured DOWN, then read the one live-turn sensor
/// (BUSY). No edge, a stale edge, or a known dead program remains DEAF. The pane/program verdict belongs to `readings`,
/// not a second seat reader here.
pub fn wake_path(seat: &str, readings: &Readings, now: f64, proc: &Path, settings: &Settings, global_dir: &Path, store: &ChatStore) -> (String, String) {
    observed_wake_path(seat, readings, now, proc, settings, global_dir, store).unwrap_or_else(|| {
        (COVERED.to_string(), "the beacon registry could not be listed, so no absence is claimed".to_string())
    })
}

/// A blind registry is not evidence of a working wake path. Only the legacy absence alarm defaults to COVERED.
pub(crate) fn observed_wake_path(seat: &str, readings: &Readings, now: f64, proc: &Path, settings: &Settings, global_dir: &Path, store: &ChatStore) -> Option<(String, String)> {
    // 1. A seat only its pane wakes.
    if matches!(readings.pane_wakes, Reading::Known(true)) {
        if let Reading::Known(Some(_state)) = &readings.down {
            return Some((
                DEAF.to_string(),
                "the seat's program has no live pane or process, so a pane line cannot wake it".to_string(),
            ));
        }
        return Some((
            PANE.to_string(),
            "only its pane wakes it: a line typed into its pane".to_string(),
        ));
    }
    // 2. A wait parked on THIS resident.
    if let Reading::Known(Some(pid)) = &readings.live_waiter {
        return Some((COVERED.to_string(), format!("a wait is parked on this fleetd (pid {pid})")));
    }
    // 3. The registry rows.
    let where_ = registry_dir(global_dir);
    let (rows, blind) = entries(&where_, seat, now, proc, settings);
    if blind {
        return None;
    }
    let mut waking: Vec<serde_json::Value> = Vec::new();
    let mut terminal: Vec<serde_json::Value> = Vec::new();
    for row in &rows {
        let Some(body) = row_body(&where_, row) else { continue };
        if phase_not_waiting(&body) {
            continue;
        }
        let ended_null = body.get("ended").map(serde_json::Value::is_null).unwrap_or(true);
        if ended_null && alive(&body, proc) {
            return Some((COVERED.to_string(), format!("pid {} waits for it", row.pid)));
        }
        let item = terminal_state(&body, now, settings);
        let rearm = item.get("rearm_age").map(|v| !v.is_null()).unwrap_or(false);
        terminal.push(item.clone());
        if rearm {
            waking.push(item);
        }
    }
    if waking.is_empty() {
        // A hook counter is not proof of life on its own: a Gone/Crashed recipient can leave one fresh. Reuse the one
        // program verdict the post already reads, including its own fresh-beat veto.
        if let Reading::Known(Some(state)) = &readings.down {
            return Some((DEAF.to_string(), format!("no live beacon: program down ({state}), no live pane or process")));
        }
        if matches!(readings.busy, Reading::Known(true)) {
            let window = settings.number("beacon_doorbell.busy_hook_s");
            // The veto above read the program; say which way, so an unread census is never a silent BUSY.
            let program = match readings.down {
                Reading::Known(_) => "duty 2's census does not read its program down",
                Reading::Unknown => "duty 2's program census is UNKNOWN, so a down program is not ruled out",
            };
            return Some((
                BUSY.to_string(),
                format!("{MID_TURN} (its hooks or posts fired inside the configured {window}s live-turn window, after its last turn end; {program})"),
            ));
        }
        let why = terminal_reason(&terminal);
        let detail = if why.is_empty() { String::new() } else { format!(": {why}") };
        let (roster, failed) = crate::roster::roster_checked_shared(store);
        if !failed && !roster.is_empty() && !roster.keys().any(|k| k.to_lowercase() == seat.to_lowercase()) {
            return Some((NOT_BEGUN.to_string(), format!("{seat} has not begun (since {})", ago(now))));
        }
        return Some((DEAF.to_string(), format!("no live beacon{detail}")));
    }
    let row = waking
        .iter()
        .min_by(|a, b| {
            let av = a.get("rearm_age").and_then(serde_json::Value::as_f64).unwrap_or(f64::MAX);
            let bv = b.get("rearm_age").and_then(serde_json::Value::as_f64).unwrap_or(f64::MAX);
            av.partial_cmp(&bv).unwrap_or(std::cmp::Ordering::Equal)
        })
        .expect("waking is non-empty");
    let past = row.get("rearm_age").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
    let why_word = row.get("why").and_then(serde_json::Value::as_str).unwrap_or("");
    let grace = REARM_GRACE_S;
    Some((
        WAKING.to_string(),
        format!("{why_word} {} ago; re-arm expected within {}", ago(past), ago(grace - past)),
    ))
}

/// The BUSY verdict's lead: a seat in a turn is reachable by the doorbell its next tool-boundary hook rings, never
/// "no live beacon".
pub const MID_TURN: &str = "mid-turn: hears it at its next hook";

pub fn busy_hook(store: &crate::store::ChatStore, seat: &str, now: f64) -> bool {
    let window = store.settings().number("beacon_doorbell.busy_hook_s");
    crate::wake::seat_sessions(store, seat, None).into_iter().flatten().any(|session| {
        fleetd_seats::gather::hook_edges(&store.global_dir, &session, now).is_some_and(|edges| crate::look::edges_running(edges, now, window))
    })
}

pub fn registered_waits(
    where_: &Path,
    seat: &str,
    now: f64,
    proc: &Path,
    settings: &Settings,
) -> Vec<(u64, Option<u64>)> {
    let (rows, blind) = entries(where_, seat, now, proc, settings);
    if blind {
        return Vec::new();
    }
    let mut out = Vec::new();
    for row in rows {
        let Some(body) = row_body(where_, &row) else { continue };
        let ended_null = body.get("ended").map(serde_json::Value::is_null).unwrap_or(true);
        if ended_null && !phase_not_waiting(&body) && alive(&body, proc) {
            out.push((row.pid, body.get("starttime").and_then(serde_json::Value::as_u64)));
        }
    }
    out
}

fn row_armed_after(where_: &Path, proc: &Path, row: &RegistryRow, judged: f64) -> bool {
    row_body(where_, row).is_some_and(|body| {
        body.get("ended").is_none_or(serde_json::Value::is_null)
            && !phase_not_waiting(&body)
            && alive(&body, proc)
            && body.get("armed").and_then(serde_json::Value::as_f64).is_some_and(|at| at > judged)
    })
}

/// The pid of a watch of `seat` running now that was armed after `judged`, so no verdict of that time saw it. The
/// beacon pass writes one every `beacons.pass_every_s`: a verdict taken between two watches otherwise stands over
/// the new one that long. A watch the pass saw keeps the pass's word, which may know it wakes nobody. An unlistable
/// registry claims no watch.
pub fn armed_since(store: &crate::store::ChatStore, seat: &str, judged: f64, now: f64) -> Option<u64> {
    let (where_, proc) = (registry_dir(&store.global_dir), Path::new("/proc"));
    let (rows, blind) = entries(&where_, seat, now, proc, &store.settings());
    if blind { None } else { rows.iter().find(|row| row_armed_after(&where_, proc, row, judged)).map(|row| row.pid) }
}

/// The beacon registry index [`ListenSnapshot`] builds once: each seat's name, stem and pid rows.
type SeatRows = BTreeMap<String, Vec<(String, String, u64)>>;

/// Lazy single-scan snapshot of `<global>/.state/beacons` for batch [`listens`] queries (e.g., `/seats` roster
/// enrichment): lists the registry directory at most once on the first unsettled seat instead of calling
/// `fs::read_dir` once per seat (`O(seats * files)` -> `O(files)`), and stats only the queried seats' files.
pub struct ListenSnapshot {
    where_: PathBuf,
    proc: PathBuf,
    now: f64,
    floor: f64,
    history: f64,
    depth: usize,
    index: Option<std::result::Result<SeatRows, ()>>,
}

impl ListenSnapshot {
    /// Prepare a lazy snapshot over `store`'s beacon registry at `now`. No directory I/O happens until an unsettled
    /// seat is queried.
    pub fn new(store: &crate::store::ChatStore, now: f64) -> Self {
        let settings = store.settings();
        Self {
            where_: registry_dir(&store.global_dir),
            proc: PathBuf::from("/proc"),
            now,
            floor: horizon_s(&settings),
            history: HISTORY_S,
            depth: HISTORY_PER_SEAT,
            index: None,
        }
    }

    fn load_index(&mut self) -> Option<&SeatRows> {
        if self.index.is_none() {
            #[cfg(test)]
            TEST_BEACON_DIR_SCANS.with(|c| c.set(c.get() + 1));
            let built = match fs::read_dir(&self.where_) {
                Ok(rd) => {
                    let mut by_seat: SeatRows = BTreeMap::new();
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        let Some((stem, pid)) = row_name(&name) else {
                            continue;
                        };
                        by_seat.entry(stem.to_lowercase()).or_default().push((name, stem, pid));
                    }
                    Ok(by_seat)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
                Err(_) => Err(()),
            };
            self.index = Some(built);
        }
        self.index.as_ref().and_then(|res| res.as_ref().ok())
    }

    /// Equivalent to [`armed_since`] for `seat`, backed by this snapshot's single directory listing.
    pub fn armed_since(&mut self, seat: &str, judged: f64) -> Option<u64> {
        let key = registry_key(seat);
        let where_ = self.where_.clone();
        let proc = self.proc.clone();
        let (now, floor, history, depth) = (self.now, self.floor, self.history, self.depth);
        let candidates = self.load_index()?.get(&key)?;
        let mut rows = Vec::with_capacity(candidates.len());
        for (name, stem, pid) in candidates {
            let mtime = match fs::symlink_metadata(where_.join(name)) {
                Ok(meta) => match meta.modified() {
                    Ok(t) => t
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(now),
                    Err(_) => now,
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => now,
            };
            rows.push(RegistryRow {
                name: name.clone(),
                stem: stem.clone(),
                pid: *pid,
                mtime,
            });
        }
        let mut kept = Vec::new();
        let mut dropped = Vec::new();
        let knobs = PartitionKnobs { now, proc: &proc, floor, history, depth };
        partition_seat_rows(&mut rows, knobs, &mut kept, &mut dropped);
        kept.iter().find(|row| row_armed_after(&where_, &proc, row, judged)).map(|row| row.pid)
    }

    /// Equivalent to [`listens`] for `seat` and its stored `attendance`, backed by this snapshot.
    pub fn listens(&mut self, seat: &str, attendance: Option<&serde_json::Value>) -> Option<Listen> {
        listens_with(attendance, |t| self.armed_since(seat, t))
    }
}

fn listens_with(
    attendance: Option<&serde_json::Value>,
    check_armed: impl FnOnce(f64) -> Option<u64>,
) -> Option<Listen> {
    let att = attendance.filter(|a| a.is_object())?;
    let word = att.get("state").and_then(serde_json::Value::as_str).unwrap_or("unknown").to_owned();
    let at = fleetd_infra::json::py_float(att.get("at"));
    let since = fleetd_infra::json::py_float(att.get("since"));
    let why = att.get("why").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    // The stored words that need no registry read: a claimed wake path, or a fact a watch does not change.
    let settled = matches!(word.as_str(), "covered" | "WAKING" | "DEAF-IN-EFFECT" | "VACANT");
    let armed = if settled { None } else { at.and_then(check_armed) };
    Some(match armed {
        Some(pid) => Listen { word: COVERED.to_owned(), armed: Some(pid), at, since, why },
        None => Listen { word, armed: None, at, since, why },
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Listen {
    /// The verdict word that stands: the stored `state`, or [`COVERED`] when a newer watch carries it.
    pub word: String,
    /// `Some(pid)` when a watch armed after the stored verdict is alive now and carries the answer.
    pub armed: Option<u64>,
    /// When the pass judged the stored verdict (`attendance.at`).
    pub at: Option<f64>,
    /// When the stored verdict's word began (`attendance.since`).
    pub since: Option<f64>,
    /// The stored verdict's own `why`, for a reader that prints it.
    pub why: Option<String>,
}

impl Listen {
    /// Whether the agent listens: the word that stands claims a live wake path — covered, WAKING, or BUSY (mid-turn it
    /// hears a row at its next hook) — or a watch armed after the pass carries it.
    pub fn listens(&self) -> bool {
        self.armed.is_some() || matches!(self.word.as_str(), "covered" | "WAKING" | "BUSY")
    }
}

/// The living answer to "does this agent listen", off the beacon pass's stored `attendance` (`state` judged at `at`, begun at `since`) — see [`Listen`].
pub fn listens(store: &crate::store::ChatStore, seat: &str, attendance: Option<&serde_json::Value>, now: f64) -> Option<Listen> {
    listens_with(attendance, |t| armed_since(store, seat, t, now))
}

#[cfg(test)]
thread_local! {
    static TEST_BEACON_DIR_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub use fleetd_seats::record::valid_name;


#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-beacons-{tag}-{}",
            crate::store::slug(&format!("{:?}", std::time::SystemTime::now()))
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn settings_at(global: &Path) -> Settings {
        Settings::new(global)
    }

    /// beacons.py: `float(row.get("at"))`, `float(row.get("ended"))` and `_seconds(row.get("armed"))`, Python's float().
    #[test]
    fn beacon_times_read_as_python_float() {
        let global = tmpdir("pyfloat");
        let settings = settings_at(&global);
        let path = stopped_path(&global, "alice");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::json!({"how": STOPPED_HOWS[0], "at": "995"}).to_string()).unwrap();
        assert!(stopped(&global, "alice", 1000.0).is_some(), "a string time float() reads");
        let capped = serde_json::json!({"phase": "waiting", "armed": "1000", "waiter": {"timeout": "50"}});
        assert_eq!(cap_deadline(&capped, &settings), Some(1050.0));
        let once = serde_json::json!({"phase": "waiting", "ended": "100", "ended_how": "once"});
        assert_eq!(once_age(&once, 100.0, &settings), Some(0.0));
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn row_name_reads_only_the_registry_shape() {
        assert_eq!(row_name("alice.4242.json"), Some(("alice".into(), 4242)));
        assert_eq!(row_name("alice.bob.7.json"), Some(("alice.bob".into(), 7)));
        assert_eq!(row_name("alice.stopped.json"), None); // non-numeric pid
        assert_eq!(row_name("alice.unproven.json"), None); // the unproven arm record is no row
        assert_eq!(row_name("alice.4242.tmp"), None); // not .json
        assert_eq!(row_name(".4242.json"), None); // empty stem
        assert_eq!(row_name("garbage"), None);
    }

    #[test]
    fn select_keeps_live_rows_and_drops_a_dead_pid_past_the_horizon() {
        let global = tmpdir("select");
        let beacons = registry_dir(&global);
        fs::create_dir_all(&beacons).unwrap();
        let settings = settings_at(&global);
        // Both rows are too old for history. Only the fixture's process table can save one;
        // PID 1 is deliberately absent here even though it exists on the host.
        let proc = global.join("proc");
        fs::create_dir_all(proc.join("4242")).unwrap();
        let now = horizon_s(&settings).max(HISTORY_S) + 1.0;
        for name in ["live.4242.json", "dead.1.json"] {
            let path = beacons.join(name);
            fs::write(&path, b"{}").unwrap();
            fs::File::open(path).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        }
        let (kept, dropped) = select(&beacons, None, now, &proc, &settings).unwrap();
        let kept_names: Vec<&str> = kept.iter().map(|r| r.name.as_str()).collect();
        let dropped_names: Vec<&str> = dropped.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(kept_names, ["live.4242.json"]);
        assert_eq!(dropped_names, ["dead.1.json"]);
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn a_missing_registry_is_an_empty_read_not_a_fault() {
        let global = tmpdir("missing");
        let settings = settings_at(&global);        let (kept, dropped) =
            select(&registry_dir(&global), Some("alice"), 0.0, Path::new("/proc"), &settings).unwrap();
        assert!(kept.is_empty() && dropped.is_empty());
        let (rows, blind) = entries(&registry_dir(&global), "alice", 0.0, Path::new("/proc"), &settings);
        assert!(rows.is_empty() && !blind, "a missing dir is empty, never blind");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn register_then_end_wait_stamps_the_same_row() {
        let global = tmpdir("register");
        let arm = WaitArm {
            seat: "alice",
            pid: 4242,
            starttime: 99,
            session: Some("s1"),
            follow: false,
            room: Some("room"),
            arm: None,
        };
        let path = register_wait(&global, &arm, 1000.0).unwrap();
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), "alice.4242.json");
        let body: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(body["seat"], "alice");
        assert_eq!(body["phase"], "waiting");
        assert_eq!(body["waiter"]["room"], "room");
        // Re-registering the same incarnation keeps the original `armed` stamp.
        register_wait(&global, &arm, 2000.0).unwrap();
        let again: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(again["armed"].as_f64(), Some(1000.0));
        end_wait(&global, "alice", 4242, "once", 3000.0).unwrap();
        let ended: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(ended["ended"].as_f64(), Some(3000.0));
        assert_eq!(ended["ended_how"], "once");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn an_unproven_record_is_no_row_and_is_pruned_as_history() {
        let global = tmpdir("unproven");
        let path = register_unproven(&global, "Alice", None, Some("s1"), false, Some("room"), "why", 1000.0).unwrap();
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), "alice.unproven.json");
        let settings = settings_at(&global);
        let (kept, dropped) = select(&registry_dir(&global), None, 1000.0, Path::new("/proc"), &settings).unwrap();
        assert!(kept.is_empty() && dropped.is_empty(), "no reader lists it as a row: {kept:?} {dropped:?}");
        end_unproven(&global, "alice", "once", 1001.0).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(body["ended_how"], "once");
        let fresh = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let kept_now = prune(&registry_dir(&global), fresh, Path::new("/proc"), &settings, true).unwrap();
        assert_eq!(kept_now.unproven, 0, "a record inside beacons.history_s stays");
        let later = fresh + HISTORY_S + 10.0;
        let report = prune(&registry_dir(&global), later, Path::new("/proc"), &settings, true).unwrap();
        assert_eq!(report.unproven, 1, "{report:?}");
        assert!(!path.exists(), "pruned past beacons.history_s");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn register_refuses_an_invalid_seat_name() {
        let global = tmpdir("badname");
        let arm = WaitArm {
            seat: "bad name!",
            pid: 1,
            starttime: 0,
            session: None,
            follow: false,
            room: None,
            arm: None,
        };
        let path = register_wait(&global, &arm, 0.0).unwrap();
        assert!(path.as_os_str().is_empty(), "an invalid name writes nothing");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn a_stopped_record_stands_once_per_how() {
        let global = tmpdir("stopped");
        let now = 5000.0;
        record_stopped(&global, "alice", 7, "no_reader", Some("why"), None, &[], now, None).unwrap();
        let first = stopped(&global, "alice", now).unwrap();
        assert_eq!(first["how"], "no_reader");
        assert_eq!(first["at"].as_f64(), Some(now));
        // A second record for the same how leaves the stamp alone (no re-nag).
        record_stopped(&global, "alice", 7, "no_reader", Some("why"), None, &[], now + 900.0, None).unwrap();
        let held = stopped(&global, "alice", now + 900.0).unwrap();
        assert_eq!(held["at"].as_f64(), Some(now), "the first pass owns the stamp");
        // The census's record (by=Some) replaces a wait's exit record of the same how; an exit record never replaces it.
        record_stopped(&global, "alice", 7, "no_reader", None, Some("census"), &[(7, 99)], now + 1000.0, None).unwrap();
        let census = stopped(&global, "alice", now + 1000.0).unwrap();
        assert_eq!(census["by"], "census");
        record_stopped(&global, "alice", 7, "no_reader", None, None, &[], now + 1100.0, None).unwrap();
        let still = stopped(&global, "alice", now + 1100.0).unwrap();
        assert_eq!(still["by"], "census", "a wait's exit never replaces the census's word");
        clear_stopped(&global, "alice");
        assert!(stopped(&global, "alice", now).is_none());
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn a_stopped_record_past_its_ttl_is_silence() {
        let global = tmpdir("stoppedttl");
        record_stopped(&global, "alice", 7, "error", None, None, &[], 1000.0, None).unwrap();
        assert!(stopped(&global, "alice", 1000.0 + STOPPED_TTL_S + 1.0).is_none());
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn terminal_state_names_a_recorded_once_as_expired_and_an_unexplained_end_unknown() {
        let global = tmpdir("terminal");
        let settings = settings_at(&global);
        let once = serde_json::json!({ "phase": "waiting", "ended": 100.0, "ended_how": "once", "armed": 40.0 });
        let state = terminal_state(&once, 105.0, &settings);
        assert_eq!(state["state"], "EXPIRED");
        assert_eq!(state["cause"], "once");
        assert!(state["rearm_age"].as_f64().is_some(), "inside the grace a once has a rearm age");
        let gone = serde_json::json!({ "phase": "waiting" });
        let state = terminal_state(&gone, 105.0, &settings);
        assert_eq!(state["cause"], "unknown");
        assert!(state["state"] == "GONE");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn a_capped_watch_names_its_own_deadline() {
        let global = tmpdir("cap");
        let settings = settings_at(&global);
        let row = serde_json::json!({ "phase": "waiting", "armed": 1000.0, "waiter": { "timeout": 50.0 } });
        assert_eq!(cap_deadline(&row, &settings), Some(1050.0));
        // `cap_lapsed` allows `expiry_skew_s` early (default 60): a row stamped after the harness starts its wait lands a
        // little before its deadline. So an instant well before deadline-skew is not lapsed; at the deadline it is.
        let skew = EXPIRY_SKEW_S;
        assert!(!cap_lapsed(&row, 1050.0 - skew - 5.0, &settings));
        assert!(cap_lapsed(&row, 1051.0, &settings));
        // A follower with no timeout declares the lease as its cap.
        let follower = serde_json::json!({ "phase": "waiting", "armed": 1000.0, "waiter": { "follow": true } });
        assert_eq!(cap_deadline(&follower, &settings), Some(1000.0 + LEASE_S));
        // A plain one-shot declares no cap.
        let plain = serde_json::json!({ "phase": "waiting", "armed": 1000.0, "waiter": {} });
        assert_eq!(cap_deadline(&plain, &settings), None);
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn wake_path_names_a_seat_with_no_roster_row_as_not_begun_and_keeps_deaf_for_one_that_joined() {
        let global = tmpdir("notbegun");
        let store = crate::store::ChatStore::new(global.join("chat"), &global);
        let settings = settings_at(&global);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let readings = Readings::default();
        let _ = fs::create_dir_all(store.chat_dir.join(".roster.json"));
        let unreadable = wake_path("demodd-codex", &readings, now, Path::new("/proc"), &settings, &global, &store).0;
        assert_ne!(unreadable, NOT_BEGUN, "an unreadable roster claims nothing: {unreadable}");
        let _ = fs::remove_dir_all(store.chat_dir.join(".roster.json"));
        let (verdict, why) = wake_path("demodd-codex", &readings, now, Path::new("/proc"), &settings, &global, &store);
        assert_eq!(verdict, DEAF, "a roster that reads empty knows no seat yet: {why}");
        let mut rows = serde_json::Map::new();
        rows.insert("alice".to_string(), serde_json::json!({}));
        crate::roster::publish(&store, &rows).unwrap();
        assert_eq!(wake_path("alice", &readings, now, Path::new("/proc"), &settings, &global, &store).0, DEAF,
            "a seat that DID join keeps its DEAF verdict");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn wake_path_reads_a_live_registry_row_as_covered() {
        let global = tmpdir("wakecovered");
        let beacons = registry_dir(&global);
        fs::create_dir_all(&beacons).unwrap();
        let settings = settings_at(&global);
        // A live pid with a real stat file (our own process): alive, ended null -> COVERED by a waiting pid.
        let pid = std::process::id() as u64;
        assert!(starttime(pid, Path::new("/proc")).is_some(), "the test process has a stat");
        let mut f = fs::File::create(beacons.join(format!("alice.{pid}.json"))).unwrap();
        f.write_all(br#"{"seat":"alice","phase":"waiting","ended":null}"#).unwrap();
        drop(f);
        let readings = Readings::default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let store = crate::store::ChatStore::new(global.join("chat"), &global);
        crate::testkit::write_roster(&store, serde_json::json!({"alice": {}}));
        let (verdict, why) = wake_path("alice", &readings, now, Path::new("/proc"), &settings, &global, &store);
        assert_eq!(verdict, COVERED, "{why}");
        assert!(why.contains("waits for it"), "{why}");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn wake_path_never_claims_absence_from_an_unreadable_registry() {
        // A registry path that exists but is a FILE, not a directory: listing it fails, so entries is blind -> COVERED.
        let global = tmpdir("wakeblind");
        fs::create_dir_all(global.join(".state")).unwrap();
        fs::write(global.join(".state").join("beacons"), b"not a dir").unwrap();
        let settings = settings_at(&global);
        let store = crate::store::ChatStore::new(global.join("chat"), &global);
        fs::create_dir_all(store.chat_dir.join(".roster.json")).unwrap();
        let readings = Readings::default();
        let (verdict, why) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global, &store);
        assert_eq!(verdict, COVERED, "an unreadable registry never claims absence: {why}");
        assert!(observed_wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global, &store).is_none());
        assert!(why.contains("could not be listed"), "{why}");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn wake_path_reads_a_pane_only_seat_as_pane_or_deaf() {
        let global = tmpdir("wakepane");
        let settings = settings_at(&global);
        let store = crate::store::ChatStore::new(global.join("chat"), &global);
        crate::testkit::write_roster(&store, serde_json::json!({"alice": {}}));
        let mut readings = Readings {
            pane_wakes: Reading::known(true),
            down: Reading::Unknown,
            ..Readings::default()
        };
        let (verdict, _) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global, &store);
        assert_eq!(verdict, PANE);
        // A measured-DOWN pane-only seat is DEAF: a pane line cannot wake a program with no pane.
        readings.down = Reading::known(Some("Crashed".into()));
        let (verdict, why) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global, &store);
        assert_eq!(verdict, DEAF);
        assert!(why.contains("no live pane or process"), "{why}");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn wake_path_reads_no_rows_as_deaf_and_a_busy_hook_as_busy() {
        let global = tmpdir("wakebusy");
        fs::create_dir_all(registry_dir(&global)).unwrap();
        let settings = settings_at(&global);
        let store = crate::store::ChatStore::new(global.join("chat"), &global);
        crate::testkit::write_roster(&store, serde_json::json!({"alice": {}}));
        let mut readings = Readings {
            busy: Reading::known(true),
            ..Readings::default()
        };
        let (verdict, why) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global, &store);
        assert_eq!(verdict, BUSY);
        assert!(why.starts_with(MID_TURN) && why.contains(" 300s live-turn window"), "{why}");
        // No busy edge and no rows: DEAF, with the one tool-boundary sensor read and stale.
        readings.busy = Reading::known(false);
        let (verdict, why) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global, &store);
        assert_eq!(verdict, DEAF);
        assert!(why.starts_with("no live beacon"), "{why}");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn proc_life_sid_matches_infra_process_life_sid_and_synthetic_stat() {
        let pid = std::process::id();
        let infra = fleetd_infra::proc::process_life_sid(pid).expect("infra process_life_sid must read");
        assert_eq!(proc_life_sid(u64::from(pid), Path::new("/proc")), Some(infra));

        let fake = tmpdir("darwin-stat-seam");
        let pdir = fake.join("4242");
        fs::create_dir_all(&pdir).unwrap();
        let line = fleetd_infra::proc::format_synthetic_stat(4242, "fleet (wait)", 10, 4242, 88, 1_700_000_123_456_789);
        fs::write(pdir.join("stat"), line).unwrap();
        assert_eq!(proc_life_sid(4242, &fake), Some((1_700_000_123_456_789, 88)));
        assert_eq!(starttime(4242, &fake), Some(1_700_000_123_456_789));
        let _ = fs::remove_dir_all(&fake);
    }

    /// danger: reached-people: without the armed-since count a live watch reads as no listener, so the down-note and resting readers page and skip a seat that is in fact reachable.
    #[test]
    fn listens_counts_a_watch_armed_since_the_pass() {
        let global = tmpdir("listens");
        let store = crate::store::ChatStore::new(global.join("chat"), &global);
        let beacons = registry_dir(&global);
        fs::create_dir_all(&beacons).unwrap();
        let pid = std::process::id() as u64;
        assert!(starttime(pid, Path::new("/proc")).is_some(), "the test process has a stat");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let judged = now - 60.0;
        let attendance = |state: &str| {
            serde_json::json!({"state": state, "at": judged, "since": judged - 100.0, "why": "no live beacon"})
        };
        let arm = |at: f64| {
            fs::write(
                beacons.join(format!("alice.{pid}.json")),
                serde_json::json!({"seat": "alice", "pid": pid, "phase": "waiting", "armed": at, "waiter": {"follow": true}}).to_string(),
            )
            .unwrap();
        };

        // A watch armed after the judgment, alive now (our own pid): every word that claims no live beacon yields.
        arm(now - 30.0);
        for state in ["DEAF", "BUSY", "RESTING", "no-beacon", "UNPROVEN"] {
            let l = listens(&store, "alice", Some(&attendance(state)), now).unwrap();
            assert_eq!(l.word, COVERED, "{state}: a watch armed since the pass is the living answer");
            assert_eq!(l.armed, Some(pid), "{state}");
            assert!(l.listens(), "{state}");
        }
        // Pinned words keep the pass's word even over the living watch: an undrained alarm row, and a live path
        // with nobody home, are facts a watch does not change.
        for state in ["DEAF-IN-EFFECT", "VACANT"] {
            let l = listens(&store, "alice", Some(&attendance(state)), now).unwrap();
            assert_eq!(l.word, state, "{state} is pinned");
            assert_eq!(l.armed, None, "{state}");
            assert!(!l.listens(), "{state}");
        }
        // A word that claims the path needs no registry read.
        let l = listens(&store, "alice", Some(&attendance("covered")), now).unwrap();
        assert_eq!(l.word, "covered");
        assert_eq!(l.armed, None);
        assert!(l.listens());

        // A watch the pass saw keeps the pass's word: armed before the judgment, the stored DEAF stands.
        arm(judged - 30.0);
        let l = listens(&store, "alice", Some(&attendance("DEAF")), now).unwrap();
        assert_eq!(l.word, "DEAF");
        assert_eq!(l.armed, None);
        assert!(!l.listens());
        assert_eq!(l.since, Some(judged - 100.0));
        assert_eq!(l.why.as_deref(), Some("no live beacon"));

        // No attendance object: no stored verdict to read.
        assert!(listens(&store, "alice", None, now).is_none());
        assert!(listens(&store, "alice", Some(&serde_json::json!("DEAF")), now).is_none());
        let _ = fs::remove_dir_all(&global);
    }

    /// danger: stuck: uncached row_body re-reads every beacon registry file on every beacon pass
    #[test]
    fn row_body_caches_settled_beacon_rows() {
        let global = tmpdir("row-body-cache");
        let dir = registry_dir(&global);
        fs::create_dir_all(&dir).unwrap();
        let pad = "b".repeat(8000);
        let mut rows = Vec::new();
        for i in 0..16 {
            let stem = format!("seat-{i}");
            let name = format!("{stem}.{}.json", 1000 + i);
            let doc = serde_json::json!({"seat": stem, "pid": 1000 + i, "pad": pad});
            fs::write(dir.join(&name), doc.to_string()).unwrap();
            rows.push(RegistryRow { name, stem, pid: 1000 + i, mtime: 100.0 });
        }
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        for r in &rows {
            assert_eq!(row_body(&dir, r).unwrap()["pid"], r.pid);
        }
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            for r in &rows {
                assert_eq!(row_body(&dir, r).unwrap()["pid"], r.pid);
            }
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
        assert!(delta < 4096, "10 warm row_body sweeps over 16 settled 8 KiB rows must hit filecache (< 4 KiB), read {delta} B");
        let _ = fs::remove_dir_all(&global);
    }

    /// danger: stuck: enrich_roster calling listens per seat scanned the entire .state/beacons directory once per unsettled seat (~27,720 dir entries per /seats build).
    #[test]
    fn listen_snapshot_matches_listens_and_scans_registry_once() {
        let global = tmpdir("listen-snapshot");
        let chat = global.join("chat");
        fs::create_dir_all(&chat).unwrap();
        let store = crate::store::ChatStore::new(&chat, &global);
        let dir = registry_dir(&global);
        fs::create_dir_all(&dir).unwrap();

        let pid = u64::from(std::process::id());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let judged = now - 60.0;

        // Populate 200 unrelated rows plus live/stale rows for test seats.
        for i in 0..200 {
            fs::write(
                dir.join(format!("other-{i:03}.{}.json", 900_000 + i)),
                serde_json::json!({"seat": format!("other-{i:03}"), "pid": 900_000 + i, "phase": "waiting", "armed": judged - 10.0, "ended": judged - 5.0}).to_string(),
            )
            .unwrap();
        }
        fs::write(
            dir.join(format!("alice.{pid}.json")),
            serde_json::json!({"seat": "alice", "pid": pid, "phase": "waiting", "armed": now - 15.0, "waiter": {"follow": true}}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.join(format!("bob.{pid}.json")),
            serde_json::json!({"seat": "bob", "pid": pid, "phase": "waiting", "armed": judged - 30.0, "waiter": {"follow": true}}).to_string(),
        )
        .unwrap();

        let att = |state: &str| {
            serde_json::json!({"state": state, "at": judged, "since": judged - 100.0, "why": "no live beacon"})
        };

        // Settled words alone must trigger zero directory scans.
        TEST_BEACON_DIR_SCANS.with(|c| c.set(0));
        let mut settled_snap = ListenSnapshot::new(&store, now);
        for state in ["covered", "WAKING", "DEAF-IN-EFFECT", "VACANT"] {
            let a = att(state);
            assert_eq!(settled_snap.listens("alice", Some(&a)), listens(&store, "alice", Some(&a), now), "{state}");
        }
        assert_eq!(TEST_BEACON_DIR_SCANS.with(|c| c.get()), 0, "settled words must not scan .state/beacons");

        // 40 unsettled seats must scan .state/beacons exactly once and match listens() verbatim.
        TEST_BEACON_DIR_SCANS.with(|c| c.set(0));
        let mut snap = ListenSnapshot::new(&store, now);
        let cases: Vec<(String, Option<serde_json::Value>)> = vec![
            ("alice".into(), Some(att("DEAF"))),
            ("alice".into(), Some(att("BUSY"))),
            ("alice".into(), Some(att("RESTING"))),
            ("alice".into(), Some(att("DEAF-IN-EFFECT"))),
            ("bob".into(), Some(att("DEAF"))),
            ("nobody".into(), Some(att("DEAF"))),
            ("nobody".into(), None),
        ]
        .into_iter()
        .chain((0..35).map(|i| (format!("unsettled-{i:02}"), Some(att("BUSY")))))
        .collect();
        for (seat, a) in &cases {
            let got = snap.listens(seat, a.as_ref());
            let expected = listens(&store, seat, a.as_ref(), now);
            assert_eq!(got, expected, "snapshot parity mismatch for seat={seat}");
        }
        let scans = TEST_BEACON_DIR_SCANS.with(|c| c.get());
        assert_eq!(scans, 1, "ListenSnapshot must scan .state/beacons once across 40 unsettled seats (scanned {scans} times)");
        let _ = fs::remove_dir_all(&global);
    }
}
