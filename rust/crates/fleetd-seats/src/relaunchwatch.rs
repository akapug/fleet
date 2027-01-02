//! Previously `seatmem.rs`, `harnessver.rs`, and `orcaroll.rs` each duplicated their register-scan
//! pass setup, `--expect-pid`/`--why` relaunch ask construction, escalation-seat resolution, and
//! `REUSED`-tolerant keyed chat delivery; and `seat-harness` and `orca-roll` had no `fleet q`
//! projection at all, leaving queued relaunches invisible to `fleet q seat-memory`.

#![forbid(unsafe_code)]

use crate::bodies::{read_record, text, PassCensus, PassGuard, Seams, Setting, Tell};
use crate::health_read::SeatPassCache;
use crate::{harnessver, orcaroll, relaunchqueue, seatmem, SeatsDuty};
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Unified `fleet q` projection reconciling every relaunch watchdog with `.relaunch.queued` files on disk.
pub const PROJECTION: &str = "relaunch-watch";
/// `fleet q` projection for the stale-binary watchdog (`seat-harness`).
pub const HARNESS_PROJECTION: &str = "seat-harness";
/// `fleet q` projection for the Orca daemon roll watchdog (`orca-roll`).
pub const ORCA_ROLL_PROJECTION: &str = "orca-roll";
/// Latch remedy's one-relaunch-per-window record under `<global>/.state/`.
pub const LATCH_RECORD: &str = "latch-relaunch.json";

/// Build the kernel relaunch arguments (`--expect-pid PID [--keep-rest] --why WHY`).
pub(crate) fn relaunch_args(pid: impl std::fmt::Display, keep_rest: bool, why: &str) -> Vec<String> {
    let mut args = vec!["--expect-pid".to_owned(), pid.to_string()];
    if keep_rest {
        args.push("--keep-rest".to_owned());
    }
    args.push("--why".to_owned());
    args.push(why.to_owned());
    args
}

/// Ask one idle-gated kernel relaunch of `seat` for `pid` through `seams`.
pub(crate) fn ask_relaunch(seams: &Seams, seat: &str, pid: impl std::fmt::Display, keep_rest: bool, why: &str) -> (Option<i32>, String) {
    let args = relaunch_args(pid, keep_rest, why);
    seams.relaunch(seat, &args)
}

pub(crate) fn escalation_seat(global: &Path, s: &Setting, extra_keys: &[&str], ask: &str) -> Option<String> {
    extra_keys
        .iter()
        .copied()
        .map(|k| text(s, k))
        .find(|t| !t.is_empty())
        .or_else(|| crate::realms::keeper_of(global, None, &[ask]))
        .or_else(|| ["seats.integrator_seat", "tasks.trunk_keeper.escalation_seat"].iter().map(|k| text(s, k)).find(|t| !t.is_empty()))
}

/// Deliver a keyed chat notice once, treating `REUSED` (already delivered by an earlier pass) as success.
/// Returns `Ok(true)` when the key was already delivered, `Ok(false)` when newly delivered, or `Err(why)`.
pub(crate) fn deliver_once(tell: &Tell, to: &str, body: &str, key: &str) -> Result<bool, String> {
    match tell(to, body, key) {
        Ok(()) => Ok(false),
        Err(why) if why.contains(fleetd_bones::bnw::REUSED) => Ok(true),
        Err(why) => Err(why),
    }
}

/// Shared `Live` census/cache plumbing embedded by both `seatmem::Live` and `harnessver::Live`.
pub(crate) struct LivePass {
    pub duty: Arc<SeatsDuty>,
    pub census: PassCensus,
    pub cache: SeatPassCache,
}

impl LivePass {
    pub(crate) fn new(duty: Arc<SeatsDuty>) -> Self {
        Self { duty, census: PassCensus::default(), cache: SeatPassCache::default() }
    }

    pub(crate) fn enter_pass(&self) -> Option<PassGuard<'_>> {
        self.cache.clear_census();
        Some(self.census.enter())
    }

    pub(crate) fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        self.cache.seat_record(register, seat)
    }

    pub(crate) fn family(record: &Map<String, Value>) -> Option<String> {
        crate::recipe::program_row(record).map(|f| f.name.to_owned())
    }

    pub(crate) fn mains(&self, seat: &str) -> Vec<i64> {
        let Ok(Some(record)) = self.duty.seat_register().get(seat) else { return Vec::new() };
        crate::lifecycle::own_window(&record, &self.census.seat_process_rows(&self.duty, seat)).unwrap_or_default()
    }

    pub(crate) fn mains_for(&self, seat: &str, record: &Map<String, Value>) -> Vec<i64> {
        self.cache.mains_over(&self.duty, &self.census, seat, record)
    }

    pub(crate) fn set_pass_context(&self, vendored: BTreeSet<String>, state_root: PathBuf) {
        self.cache.set_pass_context(vendored, state_root);
    }

    pub(crate) fn read_state_record(&self, record_name: &str, path: &Path) -> Result<Option<Value>, String> {
        self.cache.state_record(record_name, path)
    }

    pub(crate) fn finish_pass(&self, active_seats: &BTreeSet<String>) {
        self.cache.finish_pass(active_seats);
    }

    pub(crate) fn starttime(&self, pid: i64) -> Option<u64> {
        self.cache.with_census(&self.duty, &self.census, |c| c.rows.iter().find(|r| i64::from(r.pid) == pid).map(|r| r.starttime))
    }
}

macro_rules! live_seat_readers {
    ($record:expr) => {
        impl SeatReaders for Live {
            fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> { self.pass.enter_pass() }
            fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> { self.pass.seat_record(register, seat) }
            fn family(&self, record: &Map<String, Value>) -> Option<String> { LivePass::family(record) }
            fn mains(&self, seat: &str) -> Vec<i64> { self.pass.mains(seat) }
            fn mains_for(&self, seat: &str, record: &Map<String, Value>) -> Vec<i64> { self.pass.mains_for(seat, record) }
            fn set_pass_context(&self, vendored: BTreeSet<String>, state_root: PathBuf) { self.pass.set_pass_context(vendored, state_root); }
            fn read_state_record(&self, path: &Path) -> Result<Option<Value>, String> { self.pass.read_state_record($record, path) }
            fn finish_pass(&self, active_seats: &BTreeSet<String>) { self.pass.finish_pass(active_seats); }
            fn starttime(&self, pid: i64) -> Option<u64> { self.pass.starttime(pid) }
        }
    };
}
pub(crate) use live_seat_readers;

/// Result of one register pass scan shared by `seatmem` and `harnessver`.
pub(crate) struct ScannedSeats<T> {
    pub active_seats: BTreeSet<String>,
    pub vendored: BTreeSet<String>,
    pub state_root: PathBuf,
    pub candidates: Vec<T>,
}

/// Scan every registered seat once, collecting active seat names, vendor binary names, state root,
/// and filtered watchdog candidates while skipping unreadable or errored seat records.
pub(crate) fn scan_seats<T>(
    duty: &SeatsDuty,
    why_out: &mut Option<String>,
    mut read_seat: impl FnMut(&crate::record::Register, &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error>,
    mut select: impl FnMut(String, Arc<Map<String, Value>>) -> Option<T>,
) -> Option<ScannedSeats<T>> {
    let register = duty.seat_register();
    let names = match register.names() {
        Ok(names) => names,
        Err(e) => {
            *why_out = Some(format!("the seat register did not read: {e}"));
            return None;
        }
    };
    let state_root = register
        .records_dir()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| duty.fleet_global().to_path_buf());
    let mut active_seats = BTreeSet::new();
    let mut vendored = BTreeSet::new();
    let mut candidates = Vec::new();
    for seat in names {
        active_seats.insert(seat.clone());
        let Ok(Some(record)) = read_seat(&register, &seat) else { continue };
        vendored.extend(crate::census::vendor_names(&record));
        if record.get("error").is_some_and(|v| !v.is_null()) {
            continue;
        }
        if let Some(item) = select(seat, record) {
            candidates.push(item);
        }
    }
    Some(ScannedSeats { active_seats, vendored, state_root, candidates })
}

fn state_doc(global: &Path, file: &str) -> Result<Option<Value>, String> {
    read_record(&global.join(".state").join(file))
}

fn map_part<'a>(doc: &'a Value, key: &str) -> &'a Map<String, Value> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    doc.get(key).and_then(Value::as_object).unwrap_or_else(|| EMPTY.get_or_init(Map::new))
}

/// Attribute a `.relaunch.queued` sidecar to the watchdog that asked for it (or `"manual/other"`).
pub fn queue_source(seat: &str, doc: &Map<String, Value>, latch_seats: &BTreeSet<String>) -> &'static str {
    let args: Vec<String> = doc
        .get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if harnessver::asked(&args) {
        return HARNESS_PROJECTION;
    }
    if orcaroll::asked(&args) {
        return ORCA_ROLL_PROJECTION;
    }
    let why = args.windows(2).find_map(|w| (w[0] == "--why").then_some(w[1].as_str())).unwrap_or("");
    if why.starts_with("memory bound:") || why.contains(seatmem::CEILING_KEY) || why.contains(seatmem::NODES_KEY) {
        return crate::memoryproj::PROJECTION;
    }
    if why.starts_with("orca roll:") || why.contains(orcaroll::ENABLED_KEY) {
        return ORCA_ROLL_PROJECTION;
    }
    if latch_seats.contains(seat) {
        return "latch";
    }
    "other"
}

/// Format `fleet q seat-harness` from `.state/seat-harness.json` and live `.relaunch.queued` files.
pub fn query_harness(global: &Path, records_dir: &Path) -> Vec<String> {
    let doc = match state_doc(global, harnessver::RECORD) {
        Ok(Some(doc)) => doc,
        Ok(None) => Value::Null,
        Err(why) => return vec![format!("{HARNESS_PROJECTION}: UNKNOWN ({} {why})", harnessver::RECORD)],
    };
    let asked = map_part(&doc, "seats");
    let readings = map_part(&doc, "readings");
    let no_latch = BTreeSet::new();
    let mut harness_queues: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for seat in relaunchqueue::queued_seats(records_dir) {
        if let Some(q) = relaunchqueue::read(records_dir, &seat) {
            if queue_source(&seat, &q, &no_latch) == HARNESS_PROJECTION {
                harness_queues.insert(seat, q);
            }
        }
    }
    let mut behind_seats = Vec::new();
    let mut queued_count = 0usize;
    let mut alarmed_count = 0usize;
    let mut rows = Vec::new();
    let seats: BTreeSet<&str> = readings
        .keys()
        .chain(asked.keys())
        .chain(harness_queues.keys())
        .map(String::as_str)
        .collect();
    for seat in seats {
        let reading = readings.get(seat);
        let ask = asked.get(seat);
        let behind_state = reading.and_then(|r| r.get("behind")).and_then(Value::as_bool);
        let behind = behind_state == Some(true);
        // An alarm speaks of one move of a live seat: from a release it still runs onto the one still installed.
        let alarmed = behind && ask.filter(|a| a.get("alarmed").is_some_and(|v| !v.is_null()))
            .is_some_and(|a| reading.is_some_and(|r| a.get("running") == r.get("running") && a.get("target") == r.get("installed")));
        let harness_queue = harness_queues.get(seat);
        let has_queue = reading.and_then(|r| r.get(harnessver::QUEUED)).is_some() || harness_queue.is_some();
        if behind {
            behind_seats.push(seat);
        }
        if has_queue {
            queued_count += 1;
        }
        if alarmed {
            alarmed_count += 1;
        }
        if !behind && ask.is_none() && !has_queue {
            continue;
        }
        let running = reading.and_then(|r| r.get("running")).or_else(|| ask.and_then(|a| a.get("running"))).and_then(Value::as_str).unwrap_or("UNKNOWN");
        let installed = reading.and_then(|r| r.get("installed")).or_else(|| ask.and_then(|a| a.get("target"))).and_then(Value::as_str).unwrap_or("UNKNOWN");
        let asks = ask.and_then(|a| a.get("asks")).and_then(Value::as_u64).unwrap_or(0);
        let mut status = Vec::new();
        match behind_state {
            Some(true) => status.push(format!("runs {running}, installed {installed}")),
            Some(false) => status.push(format!("current ({running})")),
            None => {
                let why = reading.and_then(|r| r.get("why")).and_then(Value::as_str).filter(|w| !w.is_empty());
                status.push(match why {
                    Some(w) => format!("unknown ({w})"),
                    None => "unknown (no reading)".to_owned(),
                });
            }
        }
        if asks > 0 {
            status.push(format!("{asks} ask(s)"));
        } else if ask.is_some() {
            status.push("asked".to_owned());
        }
        if let Some(q) = reading.and_then(|r| r.get(harnessver::QUEUED)).and_then(Value::as_str) {
            status.push(q.to_owned());
        } else if let Some(q) = harness_queue {
            status.push(format!("queued: {}", relaunchqueue::phrase(q)));
        }
        if alarmed {
            status.push("ALARMED (stopped asking)".to_owned());
        }
        rows.push(format!("  {seat}: {}", status.join("; ")));
    }
    let mut out = vec![format!(
        "{HARNESS_PROJECTION}: {} seat(s) behind, {} asked, {queued_count} queued, {alarmed_count} alarmed ({})",
        behind_seats.len(),
        asked.len(),
        harnessver::ENABLED_KEY
    )];
    out.extend(rows);
    out
}

/// Format `fleet q orca-roll` from `.state/orca-roll.json`.
pub fn query_orca_roll(global: &Path) -> Vec<String> {
    let doc = match state_doc(global, orcaroll::RECORD) {
        Ok(Some(doc)) => doc,
        Ok(None) => return vec![format!("{ORCA_ROLL_PROJECTION}: 0 in flight, 0 waiting on drain, 0 stuck, 0 rolled ({})", orcaroll::ENABLED_KEY)],
        Err(why) => return vec![format!("{ORCA_ROLL_PROJECTION}: UNKNOWN ({} {why})", orcaroll::RECORD)],
    };
    let inflight = map_part(&doc, "inflight");
    let waiting = map_part(&doc, "waiting");
    let stuck = map_part(&doc, "stuck");
    let rolled = map_part(&doc, "rolled");
    let stalled = map_part(&doc, "stalled");
    let mut out = vec![format!(
        "{ORCA_ROLL_PROJECTION}: {} in flight, {} waiting on drain, {} stuck, {} rolled ({})",
        inflight.len(),
        waiting.len(),
        stuck.len(),
        rolled.len(),
        orcaroll::ENABLED_KEY
    )];
    for (seat, row) in inflight {
        let pid = row.get("pid").and_then(Value::as_u64).map_or_else(|| "?".into(), |p| p.to_string());
        let ver = row.get("daemon_version").and_then(Value::as_str).unwrap_or("UNKNOWN");
        out.push(format!("  {seat}: in flight (pid {pid}, old daemon {ver})"));
    }
    for (seat, row) in waiting {
        let pid = row.get("pid").and_then(Value::as_u64).map_or_else(|| "?".into(), |p| p.to_string());
        let ver = row.get("daemon_version").and_then(Value::as_str).unwrap_or("UNKNOWN");
        out.push(format!("  {seat}: waiting on drain (pid {pid}, old daemon {ver})"));
    }
    for (seat, row) in stuck {
        let pid = row.get("pid").and_then(Value::as_u64).map_or_else(|| "?".into(), |p| p.to_string());
        out.push(format!("  {seat}: stuck on old daemon (pid {pid})"));
    }
    if let Some(seats) = stalled.get("seats").and_then(Value::as_array).filter(|s| !s.is_empty()) {
        let names: Vec<&str> = seats.iter().filter_map(Value::as_str).collect();
        out.push(format!("  stalled: {}", names.join(", ")));
    }
    out
}

/// Format `fleet q relaunch-watch`: one unified view of every `.relaunch.queued` file on disk
/// alongside all four automated relaunch watchdogs (`seat-memory`, `seat-harness`, `orca-roll`, `latch`).
pub fn query_unified(global: &Path, records_dir: &Path) -> Vec<String> {
    let mem_doc = state_doc(global, seatmem::RECORD).ok().flatten().unwrap_or(Value::Null);
    let har_doc = state_doc(global, harnessver::RECORD).ok().flatten().unwrap_or(Value::Null);
    let roll_doc = state_doc(global, orcaroll::RECORD).ok().flatten().unwrap_or(Value::Null);
    let latch_doc = state_doc(global, LATCH_RECORD).ok().flatten().unwrap_or(Value::Null);

    let mem_seats: BTreeSet<String> = map_part(&mem_doc, "seats")
        .keys()
        .chain(map_part(&mem_doc, "unchanged").keys())
        .chain(map_part(&mem_doc, "busy").keys())
        .cloned()
        .collect();
    let har_seats: BTreeSet<String> = map_part(&har_doc, "seats")
        .keys()
        .cloned()
        .chain(
            map_part(&har_doc, "readings")
                .iter()
                .filter(|(_, r)| r.get("behind").and_then(Value::as_bool) == Some(true))
                .map(|(s, _)| s.clone()),
        )
        .collect();
    let roll_seats: BTreeSet<String> = map_part(&roll_doc, "inflight")
        .keys()
        .chain(map_part(&roll_doc, "waiting").keys())
        .chain(map_part(&roll_doc, "stuck").keys())
        .cloned()
        .collect();
    let latch_map = latch_doc.as_object();
    let latch_seats: BTreeSet<String> = latch_map.into_iter().flatten().map(|(s, _)| s.clone()).collect();

    let queued_names = relaunchqueue::queued_seats(records_dir);
    let mut queued_rows: BTreeMap<String, (&'static str, String)> = BTreeMap::new();
    for seat in &queued_names {
        if let Some(doc) = relaunchqueue::read(records_dir, seat) {
            let source = queue_source(seat, &doc, &latch_seats);
            queued_rows.insert(seat.clone(), (source, relaunchqueue::phrase(&doc)));
        }
    }

    let mut out = vec![format!(
        "{PROJECTION}: {} queued on disk | seat-memory: {} | seat-harness: {} | orca-roll: {} | latch: {}",
        queued_rows.len(),
        mem_seats.len(),
        har_seats.len(),
        roll_seats.len(),
        latch_seats.len(),
    )];
    for (seat, (source, phrase)) in &queued_rows {
        out.push(format!("  queued {seat} [{source}]: {phrase}"));
    }
    for seat in &mem_seats {
        if !queued_rows.contains_key(seat) {
            out.push(format!("  seat-memory {seat}: tracked in {}", seatmem::RECORD));
        }
    }
    for seat in &har_seats {
        if !queued_rows.contains_key(seat) {
            out.push(format!("  seat-harness {seat}: tracked in {}", harnessver::RECORD));
        }
    }
    for seat in &roll_seats {
        let state = if map_part(&roll_doc, "inflight").contains_key(seat) {
            "in flight"
        } else if map_part(&roll_doc, "waiting").contains_key(seat) {
            "waiting on drain"
        } else {
            "stuck"
        };
        out.push(format!("  orca-roll {seat}: {state}"));
    }
    for seat in &latch_seats {
        let pid = latch_map.and_then(|m| m.get(seat)).and_then(|v| v.get("pid")).and_then(Value::as_u64);
        let pid_str = pid.map_or_else(|| "?".into(), |p| p.to_string());
        out.push(format!("  latch {seat}: relaunch recorded (pid {pid_str})"));
    }
    out
}

/// Mount `fleet q seat-harness` (read on demand, zero idle clock wakeups).
pub fn mount_harness_projection(bones: &Bones, global: PathBuf, records_dir: PathBuf) -> Result<(), String> {
    let state = Arc::new(Mutex::new((global, records_dir)));
    crate::bodies::project(
        bones,
        HARNESS_PROJECTION,
        "seats behind the installed harness release, asked or queued to relaunch (seats.stale_binary_relaunch)",
        state,
        |paths, _args, _now| query_harness(&paths.0, &paths.1),
    )
}

/// Mount `fleet q orca-roll` (read on demand, zero idle clock wakeups).
pub fn mount_orca_roll_projection(bones: &Bones, global: PathBuf) -> Result<(), String> {
    let state = Arc::new(Mutex::new(global));
    crate::bodies::project(
        bones,
        ORCA_ROLL_PROJECTION,
        "seats rolling off an old Orca daemon (orca.roll_old_daemon_seats)",
        state,
        |global, _args, _now| query_orca_roll(global),
    )
}

/// Mount `fleet q relaunch-watch` (unified view across all four relaunch watchdogs and `.relaunch.queued` files).
pub fn mount_unified_projection(bones: &Bones, global: PathBuf, records_dir: PathBuf) -> Result<(), String> {
    let state = Arc::new(Mutex::new((global, records_dir)));
    crate::bodies::project(
        bones,
        PROJECTION,
        "all automated seat-relaunch watchdogs (seat-memory, seat-harness, orca-roll, latch) reconciled with .relaunch.queued files",
        state,
        |paths, _args, _now| query_unified(&paths.0, &paths.1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A scratch dir and the fleet global under it, emptied first; the caller removes `dir` at the end.
    fn scratch(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("g5-relaunch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        (dir, global)
    }

    fn records(global: &Path, seats: &[(&str, &str)]) {
        let records = global.join("fleetd-front").join("seats");
        std::fs::create_dir_all(&records).unwrap();
        for (seat, area) in seats {
            std::fs::write(records.join(format!("{seat}.json")), json!({"v": 2, "seat": seat, "area": area}).to_string()).unwrap();
        }
    }

    /// A Setting over `settings`.
    fn setting(settings: Map<String, Value>) -> Setting {
        let settings = Arc::new(settings);
        Arc::new(move |k: &str| settings.get(k).cloned().unwrap_or(Value::Null))
    }

    #[test]
    fn escalation_seat_is_the_areas_keeper_before_the_configured_seats() {
        let (dir, global) = scratch("keeper");
        let ask = "rust/crates/fleetd-seats/src/seatmem.rs";
        records(&global, &[("keeper-seat", "rust/crates/fleetd-seats/ | the seats crates")]);
        let s = setting(Map::from_iter([
            ("seats.integrator_seat".to_owned(), json!("integrator-seat")),
            ("tasks.trunk_keeper.escalation_seat".to_owned(), json!("trunk-seat")),
            ("bones.seat_harness.page_seat".to_owned(), json!("page-seat")),
        ]));
        assert_eq!(escalation_seat(&global, &s, &[], ask).as_deref(), Some("keeper-seat"), "the area's keeper answers before the configured seats");
        assert_eq!(
            escalation_seat(&global, &s, &["bones.seat_harness.page_seat"], ask).as_deref(),
            Some("page-seat"),
            "the caller's own key still wins over the keeper"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escalation_seat_falls_back_to_the_configured_seats_when_nobody_or_two_keep_the_area() {
        let (dir, global) = scratch("nokeep");
        let ask = "rust/crates/fleetd-seats/src/seatmem.rs";
        let s = setting(Map::from_iter([
            ("seats.integrator_seat".to_owned(), json!("integrator-seat")),
            ("tasks.trunk_keeper.escalation_seat".to_owned(), json!("trunk-seat")),
        ]));
        assert_eq!(escalation_seat(&global, &s, &[], ask).as_deref(), Some("integrator-seat"), "nobody claims it: the integrator stands");
        let s = setting(Map::from_iter([("tasks.trunk_keeper.escalation_seat".to_owned(), json!("trunk-seat"))]));
        assert_eq!(escalation_seat(&global, &s, &[], ask).as_deref(), Some("trunk-seat"), "no integrator: the trunk keeper's escalation seat stands");
        let s = setting(Map::new());
        assert_eq!(escalation_seat(&global, &s, &[], ask), None, "no key and no keeper: no target");
        // Two claims of the area name nobody: the configured seats answer the tie.
        records(&global, &[("keeper-a", ask), ("keeper-b", ask)]);
        let s = setting(Map::from_iter([("seats.integrator_seat".to_owned(), json!("integrator-seat"))]));
        assert_eq!(escalation_seat(&global, &s, &[], ask).as_deref(), Some("integrator-seat"), "two keepers: the configured seat settles it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
