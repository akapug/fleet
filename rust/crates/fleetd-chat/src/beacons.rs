//! The beacon registry and the seat wake-path census (gen3 `fleetd/chatread/beacons.py`, 501 normalized lines).
//!
//! Two kinds of waiter wake a seat: one armed through this resident and still live (the owed index's
//! `owedindex.live_waiter`), and an OLD RELEASE's `fleet chat wait`, which registers `<casefold seat>.<pid>.json` under
//! `<global>/.state/beacons` and stamps `ended` on its own row when a one-shot rings (`end_wait`). A one-shot's exit IS
//! the wake, so a row that ended inside the re-arm grace reads WAKING, not dead, exactly as the census reads it.
//!
//! THE BOUND (gen3 beacons.py:75-99, measured 11-23: 18,069 row files, 17,978 a pid that had exited, the oldest from
//! August). Every `fleet chat wait` is a row `<seat>.<pid>.json` (`register_wait`) and its end only stamps the row
//! (`end_wait`); nothing deleted one, so every reader paid for the whole history and `fleet beacons` ran past fleetd's
//! handler deadline. `select` keeps a row when its pid is running (never deleted, whoever runs it), when it was written
//! inside `horizon_s` (it may still read WAKING), or when it is among the seat's newest `beacons.history_per_seat` rows
//! written inside `beacons.history_s`. The rest is DROPPED. Ages are the file's own mtime: `register_wait` writes a row at
//! its arm and `end_wait` at its end, so the mtime is the row's last event, read with a stat, never a parse.
//!
//! WHAT THIS MODULE DOES NOT OWN. Three readings are another duty's, all still `status: rewrite` in `ledger/rows.jsonl`
//! (`fleetd/waiters.py` duty 01, `fleetd/hooks/seatwho.py` duty 06, `fleetd/chatread/liveness.py` + `fleetd/seats/state.py`
//! duty 02/09). They arrive through [`Readings`], filled by the caller from what is built and left [`Reading::Unknown`]
//! where nothing is: an unknown reading never denies a wake path (gen3 beacons.py:14-17, "a row a reader cannot prove is
//! never reported DEAF"). This is the seam, named, never a fabricated verdict.

use crate::error::{ChatError, Result};
use crate::settings::Settings;
use crate::render::truthy as render_truthy;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The verdict words gen3's census prints (beacons.py:35-36).
pub const COVERED: &str = "covered";
pub const WAKING: &str = "WAKING";
pub const BUSY: &str = "BUSY";
pub const DEAF: &str = "DEAF";
/// `wake_path`'s word for a seat only its pane wakes (gen3 beacons.py:39, `seatwho.pane_woken`): reachable by a line
/// typed into its pane, whatever wait it holds.
pub const PANE: &str = "PANE";

/// Phases in which a live wait is NOT waiting (gen3 beacons.py:41). A row in one of these is not a wake path.
pub const NOT_WAITING: &[&str] = &["arming", "deferring"];
/// The end causes a one-shot's or a WARM wait's exit records, after which it reads WAKING inside the re-arm grace.
pub const ONCE_HOWS: &[&str] = &["once", "warm-expiry"];

/// The causes a STOPPED beacon record may name (gen3 beacons.py:219). A record with any other `how` is not a record.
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
/// How long a STOPPED record stands before it is silence (gen3 beacons.py:222).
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

/// `fleetd/waiters.py` `prove(pid, proc)` (duty 01): the seat a live pid's argv proves it waits for, its start time, and
/// whether its output reaches a reader (`wakes`). `None` when the process has gone or its argv proves nothing.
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
    /// `fleetd/waiters.py` `prove` + `wakes` (duty 01), bound per pid. `None` where the waiters reader is not bound:
    /// no row is a PROVEN wake path, and none is called DEAF on that account either.
    pub prove: Option<ProveFn>,
    /// `fleetd/hooks/seatwho.py` `pane_woken(seat)` (duty 06): whether only this seat's pane wakes it. Unknown where
    /// seatwho is not bound.
    pub pane_wakes: Reading<bool>,
    /// `fleetd/chatread/liveness.py` `read(seat)` (duty 02/09): the recipient's measured DOWN state, or `None` when duty
    /// 2's census does not read it down. Unknown where no census is bound. The post door and the meld invite bind it from
    /// duty 2's census (`Poster::down_of`, `beaconcensus::SeatSide::down_verdict`); it vetoes [`Readings::busy`].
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

/// The old registry's key: the casefolded seat, never the cursor key (gen3 beacons.py:45-47).
pub fn registry_key(seat: &str) -> String {
    seat.to_lowercase()
}

/// `<global>/.state/beacons`.
pub fn registry_dir(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("beacons")
}

/// `(stem, pid)` for a registry row's file name `<seat>.<pid>.json`, or `None` for anything else in the directory
/// (gen3 beacons.py:51-55).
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

/// Any process holds this pid. Deliberately WIDER than `alive` (no incarnation check): a row is never deleted while its
/// pid runs, whoever runs it, so a reused pid can only keep a row longer, never cost a live waiter its row
/// (gen3 beacons.py:58-62).
pub fn pid_running(pid: u64, proc: &Path) -> bool {
    proc.join(pid.to_string()).exists()
}

/// Seconds after its last write during which a pid-gone row can still be read WAKING: the harness lease (`lease_age`),
/// the re-arm grace (`once_age`, `cap_age`) and the recorded-end skew (gen3 beacons.py:65-69).
pub fn horizon_s(settings: &Settings) -> f64 {
    settings.number("beacons.lease_s")
        + settings.number("beacons.rearm_grace_s")
        + settings.number("beacons.expiry_skew_s")
}

/// One registry row as `select` returns it: its file name, the stem (the casefolded seat, as written), its pid and the
/// file's own mtime in Unix seconds (gen3 beacons.py:74-107).
#[derive(Debug, Clone, PartialEq)]
pub struct RegistryRow {
    pub name: String,
    pub stem: String,
    pub pid: u64,
    pub mtime: f64,
}

/// `(kept, dropped)`: the registry rows a reader needs and the rows nobody reads, kept newest first per seat
/// (gen3 beacons.py:75-107). A missing directory is an empty registry; any other listing failure is an error. `seat`
/// reads one seat's rows only.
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
    let history = settings.number("beacons.history_s");
    let depth = settings.usize("beacons.history_per_seat");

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
    for (_, mut rows) in by_seat {
        rows.sort_by(|a, b| {
            b.mtime
                .partial_cmp(&a.mtime)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut ended = 0usize;
        for row in rows {
            let age = now - row.mtime;
            if pid_running(row.pid, proc) || age <= floor {
                kept.push(row);
            } else if age <= history && ended < depth {
                ended += 1;
                kept.push(row);
            } else {
                dropped.push(row);
            }
        }
    }
    Ok((kept, dropped))
}

/// Delete the registry rows `select` drops, plus an atomic write's leftover `.tmp` and an unproven arm record past
/// `beacons.history_s`, and a stopped record past `STOPPED_TTL_S` (gen3 beacons.py:109-151). A pid is re-proved gone and the mtime unchanged at the unlink, so a waiter
/// that registered on a reused pid in between keeps its row. `apply=false` counts and deletes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub kept: usize,
    pub dropped: usize,
    pub tmp: usize,
    pub stopped: usize,
    pub unproven: usize,
    pub skipped: usize,
}

/// The pruning half of `prune` (gen3 beacons.py:109-151).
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
    let history = settings.number("beacons.history_s");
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

/// One row's parsed JSON body, with its pid from the file name merged in (gen3 beacons.py:153-171). An unreadable row
/// is `{}` with its pid: the name still speaks. `blind` is true when the registry could not be listed.
pub fn entries(where_: &Path, seat: &str, now: f64, proc: &Path, settings: &Settings) -> (Vec<RegistryRow>, bool) {
    match select(where_, Some(seat), now, proc, settings) {
        Ok((kept, _dropped)) => (kept, false),
        Err(_) => (Vec::new(), true),
    }
}

/// Read a registry row's JSON body, merging in the pid the file name carries (gen3 beacons.py:153-171). An unreadable
/// body is `{"unreadable": true}` with its pid: the pid in the name still speaks, and `proven_wake` refuses it.
/// `None` only when the row vanished between listing and read.
pub fn row_body(where_: &Path, row: &RegistryRow) -> Option<serde_json::Value> {
    let bytes = match fleetd_infra::fs::read_regular(&where_.join(&row.name)) {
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
    }
    Some(obj)
}

// ---------------------------------------------------------------------------
// Registration: persist a proven process incarnation across resident restarts.
// ---------------------------------------------------------------------------

/// The fields `register_wait` records with a row (gen3 beacons.py:173-198). `arm` is an opaque record of what the wait
/// will look at, merged as items under `waiter`; evidence, never a decision.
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

/// Persist a proven process incarnation (gen3 beacons.py:173-198). A row already carrying the same start, session and no
/// end keeps its `armed` stamp; otherwise a fresh one. Returns the path written.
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
        // "the two are merged as items: the record's own value wins, nothing collides" (gen3 beacons.py:196).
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

/// Keep the explicit terminal cause for the census and re-arm grace (gen3 beacons.py:200-214).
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

/// Record that this seat's beacon STOPPED without delivering a row (gen3 beacons.py:230-273). ONE STOP, ONE RECORD: a
/// record already standing for the same `how` (and `by`) is left alone, so its `at` never moves forward and re-nags the
/// seat. The census's record replaces a wait's exit record of the same `how`, and an exit record never replaces the
/// census's (11-26). `waiters` is `[[pid, start], ...]`, refreshed in place when a pass judges the same spell again.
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
                return Ok(());
            }
            let mut updated = held;
            if let Some(map) = updated.as_object_mut() {
                map.insert("waiters".into(), judged_value);
            }
            crate::store::atomic_write(&path, &serde_json::to_vec(&updated)?)?;
            return Ok(());
        }
    }
    let row = serde_json::json!({
        "seat": seat,
        "pid": pid,
        "how": how,
        "at": now,
        "why": why.map(|w| w.chars().take(400).collect::<String>()),
        "by": by,
        "waiters": judged_value,
    });
    crate::store::atomic_write(&path, &serde_json::to_vec(&row)?)?;
    Ok(())
}

/// A beacon armed again: the seat is covered, so the stopped record is spent (gen3 beacons.py:275-281).
pub fn clear_stopped(global_dir: &Path, seat: &str) {
    let _ = fs::remove_file(stopped_path(global_dir, seat));
}

fn read_stopped(global_dir: &Path, seat: &str, now: f64) -> Result<Option<serde_json::Value>> {
    let bytes = match fleetd_infra::fs::read_regular(&stopped_path(global_dir, seat)) {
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

/// The seat's last STOPPED beacon inside `STOPPED_TTL_S`, or `None`. A record older than the TTL, or one that will not
/// read, is not a claim (gen3 beacons.py:283-299).
pub fn stopped(global_dir: &Path, seat: &str, now: f64) -> Option<serde_json::Value> {
    read_stopped(global_dir, seat, now).ok().flatten()
}

// ---------------------------------------------------------------------------
// Liveness and the wake path.
// ---------------------------------------------------------------------------

/// The row's own process is still running, and is the same incarnation when the row names one (gen3 beacons.py:311-317).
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

/// The process's `(start time ticks, session id)` from `/proc/<pid>/stat`, or `None` when gone or zombie/dead.
pub(crate) fn proc_life_sid(pid: u64, proc: &Path) -> Option<(u64, i64)> {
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

/// The process's start time from its one stat file, or `None` when it has gone or is a zombie (gen3 beacons.py:301-309).
pub fn starttime(pid: u64, proc: &Path) -> Option<u64> { proc_life_sid(pid, proc).map(|(start, _)| start) }

fn phase_not_waiting(row: &serde_json::Value) -> bool {
    row.get("phase")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|p| NOT_WAITING.contains(&p))
}

/// Whether one registry row is a wake path for `seat` by the census's own reads (gen3 beacons.py:320-340): the wait still
/// waiting, its process running in the incarnation the row names, proved by its argv to be this seat's waiter, and its
/// output reaching a reader. A reading the caller could not supply (`Reading::Unknown`) never denies the row.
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
    // `waiters.wakes`: the row's output reaches a reader (`waiters.py:171`). A proof whose fd 1 reaches no reader is not
    // a wake path (11-09: a `--seat S &` job whose output file outlived its Bash call woke nobody).
    proof.wakes
}

/// `[pid]` of the seat's registered waits that can wake it now, for `session` alone when named (gen3 beacons.py:342-358).
pub fn waking(
    where_: &Path,
    seat: &str,
    session: Option<&str>,
    now: f64,
    proc: &Path,
    settings: &Settings,
    readings: &Readings,
) -> Vec<u64> {
    let (rows, blind) = entries(where_, seat, now, proc, settings);
    if blind {
        return Vec::new();
    }
    let mut out = Vec::new();
    for row in rows {
        let Some(body) = row_body(where_, &row) else { continue };
        // gen3: `row.get("session") in (None, session)` — a null session row waits for any session.
        let session_ok = match session {
            None => true,
            Some(s) => match body.get("session") {
                None => true,
                Some(v) if v.is_null() => true,
                Some(v) => v.as_str() == Some(s),
            },
        };
        if session_ok && proven_wake(&body, seat, proc, readings) {
            out.push(row.pid);
        }
    }
    out
}

/// Seconds since a one-shot rang or a WARM wait expired, while inside the re-arm grace, else `None`
/// (gen3 beacons.py:423-432).
pub fn once_age(row: &serde_json::Value, now: f64, settings: &Settings) -> Option<f64> {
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
    let grace = settings.number("beacons.rearm_grace_s");
    let skew = settings.number("beacons.expiry_skew_s");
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

/// The instant this row's OWN declared cap ends its watch, or `None` when nothing declared one (gen3 beacons.py:443-461).
pub fn cap_deadline(row: &serde_json::Value, settings: &Settings) -> Option<f64> {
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
        return Some(armed + settings.number("beacons.lease_s"));
    }
    None
}

/// True when a capped watch's own declared deadline has passed (gen3 beacons.py:463-473).
pub fn cap_lapsed(row: &serde_json::Value, now: f64, settings: &Settings) -> bool {
    if phase_not_waiting(row)
        || row.get("ended_how").is_some_and(|v| !v.is_null())
        || row.get("ended").is_some_and(|v| !v.is_null())
    {
        return false;
    }
    match cap_deadline(row, settings) {
        Some(deadline) => now >= deadline - settings.number("beacons.expiry_skew_s"),
        None => false,
    }
}

/// Seconds past a capped watch's declared deadline, inside the re-arm grace (gen3 beacons.py:475-486).
pub fn cap_age(row: &serde_json::Value, now: f64, settings: &Settings) -> Option<f64> {
    if !cap_lapsed(row, now, settings) {
        return None;
    }
    let past = now - cap_deadline(row, settings)?;
    let grace = settings.number("beacons.rearm_grace_s");
    let skew = settings.number("beacons.expiry_skew_s");
    if -skew <= past && past <= grace {
        Some(past)
    } else {
        None
    }
}

/// Seconds past the row's harness lease deadline, when its death has the lease's shape, else `None`
/// (gen3 beacons.py:488-503).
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
    let past = now - armed - settings.number("beacons.lease_s");
    let grace = settings.number("beacons.rearm_grace_s");
    let skew = settings.number("beacons.expiry_skew_s");
    if -skew <= past && past <= grace {
        Some(past)
    } else {
        None
    }
}

/// Project an already-ended/gone row without discarding its cause at the grace boundary (gen3 beacons.py:505-527).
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

/// Name observed ends, not an invented cause for every absent waiter (gen3 beacons.py:529-532).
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

/// `(verdict, why)`: covered, WAKING, BUSY, DEAF or PANE (gen3 beacons.py:558-608). An unreadable registry never claims
/// absence.
///
/// A SEAT ONLY ITS PANE WAKES (`readings.pane_wakes`) reads PANE, or DEAF when its program is measured DOWN: never
/// COVERED or WAKING from a wait it armed, because no wait wakes it. A one-shot exits between its wake and the next arm,
/// even while the seat works: where no beacon is WAKING, first veto a measured DOWN, then read the one live-turn sensor
/// (BUSY). No edge, a stale edge, or a known dead program remains DEAF. The pane/program verdict belongs to `readings`,
/// not a second seat reader here.
pub fn wake_path(seat: &str, readings: &Readings, now: f64, proc: &Path, settings: &Settings, global_dir: &Path) -> (String, String) {
    // 1. A seat only its pane wakes.
    if matches!(readings.pane_wakes, Reading::Known(true)) {
        if let Reading::Known(Some(_state)) = &readings.down {
            return (
                DEAF.to_string(),
                "the seat's program has no live pane or process, so a pane line cannot wake it".to_string(),
            );
        }
        return (
            PANE.to_string(),
            "only its pane wakes it: a line typed into its idle pane".to_string(),
        );
    }
    // 2. A wait parked on THIS resident.
    if let Reading::Known(Some(pid)) = &readings.live_waiter {
        return (COVERED.to_string(), format!("a wait is parked on this fleetd (pid {pid})"));
    }
    // 3. The registry rows.
    let where_ = registry_dir(global_dir);
    let (rows, blind) = entries(&where_, seat, now, proc, settings);
    if blind {
        return (
            COVERED.to_string(),
            "the beacon registry could not be listed, so no absence is claimed".to_string(),
        );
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
            return (COVERED.to_string(), format!("pid {} waits for it", row.pid));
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
            return (DEAF.to_string(), format!("no live beacon: program down ({state}), no live pane or process"));
        }
        if matches!(readings.busy, Reading::Known(true)) {
            let window = settings.number("beacon_doorbell.busy_hook_s");
            // The veto above read the program; say which way, so an unread census is never a silent BUSY.
            let program = match readings.down {
                Reading::Known(_) => "duty 2's census does not read its program down",
                Reading::Unknown => "duty 2's program census is UNKNOWN, so a down program is not ruled out",
            };
            return (
                BUSY.to_string(),
                format!("{MID_TURN} (its hooks or posts fired inside the configured {window}s live-turn window, after its last turn end; {program})"),
            );
        }
        let why = terminal_reason(&terminal);
        let detail = if why.is_empty() { String::new() } else { format!(": {why}") };
        return (DEAF.to_string(), format!("no live beacon{detail}"));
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
    let grace = settings.number("beacons.rearm_grace_s");
    (
        WAKING.to_string(),
        format!("{why_word} {} ago; re-arm expected within {}", ago(past), ago(grace - past)),
    )
}

/// The BUSY verdict's lead: a seat in a turn is reachable by the doorbell its next tool-boundary hook rings, never "no live
/// beacon" (12-08: a one-shot exits between its wake and the next arm, even while the seat works).
pub const MID_TURN: &str = "mid-turn: hears it at its next hook";

/// `busy_hook` (gen3 chatread/beacons.py:544-552): whether `seat` is in a turn whose next tool-boundary hook hands it an
/// addressed row, the [`Readings::busy`] a post or invite binds. gen3's one sensor: a session of the seat's roster row
/// whose own hook record (fleetd-seats `gather::hook_edges`, duty 2's reader) has a call or a turn start after its last
/// turn end, inside `beacon_doorbell.busy_hook_s` (`look::edges_running`). A presence beat alone is not read: gen3 prints
/// "no live beacon" for a seat whose only evidence is its own chat calls (chat_contract oracles job_c209aee8bf709cfc78ab3beb,
/// job_ea231d3cb95049fc5a39d9c1), so the rescued lane's beat reading, which gen3 never had, is not carried.
///
/// Unread or stale reads not busy, as gen3's does: this never claims a wake path it did not read.
pub fn busy_hook(store: &crate::store::ChatStore, seat: &str, now: f64) -> bool {
    let window = store.settings().number("beacon_doorbell.busy_hook_s");
    crate::wake::seat_sessions(store, seat, None).into_iter().flatten().any(|session| {
        fleetd_seats::gather::hook_edges(&store.global_dir, &session, now).is_some_and(|edges| crate::look::edges_running(edges, now, window))
    })
}

/// [[pid, start], ...] of the waits of `seat` that are registered and running now, whatever they are proved to be
/// (gen3 beacons.py:387-399). What a census record's `waiters` is held against.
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

/// The seat-name rule (gen3 fleetd/seats/patterns.py:3-11), the one `fleetd_seats::record::valid_name` owns.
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
        let now = 1_000_000.0;
        // A row whose pid is running (pid 1 always exists under /proc here) is kept however old.
        fs::write(beacons.join("live.1.json"), b"{}").unwrap();
        // A dead-pid row far past the horizon with no history budget is dropped.
        fs::write(beacons.join("dead.999999.json"), b"{}").unwrap();
        // Force the mtime of the dead row far in the past so age > horizon and > history.
        let dead = beacons.join("dead.999999.json");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs((now as u64).saturating_sub(10_000_000));
        let f = fs::OpenOptions::new().write(true).open(&dead).unwrap();
        f.set_modified(old).unwrap();
        drop(f);
        let (kept, dropped) = select(&beacons, None, now, Path::new("/proc"), &settings).unwrap();
        let kept_names: Vec<&str> = kept.iter().map(|r| r.name.as_str()).collect();
        let dropped_names: Vec<&str> = dropped.iter().map(|r| r.name.as_str()).collect();
        assert!(kept_names.contains(&"live.1.json"), "a running pid keeps its row: {kept_names:?}");
        assert!(dropped_names.contains(&"dead.999999.json"), "a dead pid past the horizon is dropped: {dropped_names:?}");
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
        let later = fresh + settings.number("beacons.history_s") + 10.0;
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
        record_stopped(&global, "alice", 7, "no_reader", Some("why"), None, &[], now).unwrap();
        let first = stopped(&global, "alice", now).unwrap();
        assert_eq!(first["how"], "no_reader");
        assert_eq!(first["at"].as_f64(), Some(now));
        // A second record for the same how leaves the stamp alone (no re-nag).
        record_stopped(&global, "alice", 7, "no_reader", Some("why"), None, &[], now + 900.0).unwrap();
        let held = stopped(&global, "alice", now + 900.0).unwrap();
        assert_eq!(held["at"].as_f64(), Some(now), "the first pass owns the stamp");
        // The census's record (by=Some) replaces a wait's exit record of the same how; an exit record never replaces it.
        record_stopped(&global, "alice", 7, "no_reader", None, Some("census"), &[(7, 99)], now + 1000.0).unwrap();
        let census = stopped(&global, "alice", now + 1000.0).unwrap();
        assert_eq!(census["by"], "census");
        record_stopped(&global, "alice", 7, "no_reader", None, None, &[], now + 1100.0).unwrap();
        let still = stopped(&global, "alice", now + 1100.0).unwrap();
        assert_eq!(still["by"], "census", "a wait's exit never replaces the census's word");
        clear_stopped(&global, "alice");
        assert!(stopped(&global, "alice", now).is_none());
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn a_stopped_record_past_its_ttl_is_silence() {
        let global = tmpdir("stoppedttl");
        record_stopped(&global, "alice", 7, "error", None, None, &[], 1000.0).unwrap();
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
        let skew = settings.number("beacons.expiry_skew_s");
        assert!(!cap_lapsed(&row, 1050.0 - skew - 5.0, &settings));
        assert!(cap_lapsed(&row, 1051.0, &settings));
        // A follower with no timeout declares the lease as its cap.
        let follower = serde_json::json!({ "phase": "waiting", "armed": 1000.0, "waiter": { "follow": true } });
        assert_eq!(cap_deadline(&follower, &settings), Some(1000.0 + settings.number("beacons.lease_s")));
        // A plain one-shot declares no cap.
        let plain = serde_json::json!({ "phase": "waiting", "armed": 1000.0, "waiter": {} });
        assert_eq!(cap_deadline(&plain, &settings), None);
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
        let (verdict, why) = wake_path("alice", &readings, now, Path::new("/proc"), &settings, &global);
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
        let readings = Readings::default();
        let (verdict, why) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global);
        assert_eq!(verdict, COVERED, "an unreadable registry never claims absence: {why}");
        assert!(why.contains("could not be listed"), "{why}");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn wake_path_reads_a_pane_only_seat_as_pane_or_deaf() {
        let global = tmpdir("wakepane");
        let settings = settings_at(&global);
        let mut readings = Readings {
            pane_wakes: Reading::known(true),
            down: Reading::Unknown,
            ..Readings::default()
        };
        let (verdict, _) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global);
        assert_eq!(verdict, PANE);
        // A measured-DOWN pane-only seat is DEAF: a pane line cannot wake a program with no pane.
        readings.down = Reading::known(Some("Crashed".into()));
        let (verdict, why) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global);
        assert_eq!(verdict, DEAF);
        assert!(why.contains("no live pane or process"), "{why}");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn wake_path_reads_no_rows_as_deaf_and_a_busy_hook_as_busy() {
        let global = tmpdir("wakebusy");
        fs::create_dir_all(registry_dir(&global)).unwrap();
        let settings = settings_at(&global);
        let mut readings = Readings {
            busy: Reading::known(true),
            ..Readings::default()
        };
        let (verdict, why) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global);
        assert_eq!(verdict, BUSY);
        assert!(why.starts_with(MID_TURN) && why.contains(" 300s live-turn window"), "{why}");
        // No busy edge and no rows: DEAF, with the one tool-boundary sensor read and stale.
        readings.busy = Reading::known(false);
        let (verdict, why) = wake_path("alice", &readings, 1000.0, Path::new("/proc"), &settings, &global);
        assert_eq!(verdict, DEAF);
        assert!(why.starts_with("no live beacon"), "{why}");
        let _ = fs::remove_dir_all(&global);
    }
}
