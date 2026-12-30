//! One Rust process serves N `front.route.owner.json` loopback listeners (`127.0.0.1:<port>` ->
//! `127.0.0.1:<upstream_port>`), holding dated quota walls across restarts via `<route>.hold.json`,
//! coordinating freeze custody under `<global>/.state/<freeze_record_dir>/<seat>.json`, serving
//! lock-free `GET /_fleet/wallhold` telemetry, and reloading specs dynamically without disturbing
//! unrelated listeners.

use crate::clock::SharedClock;
use crate::lifecycle::{read_freeze, FreezeRecord, FREEZE_RECORD_DIR};
use crate::record::enter_custody;
use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::json::{decode, encode};
use fleetd_infra::release_estate;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_HEADER_BYTES: usize = 65_536;
const MAX_DURATION_S: f64 = 86_400.0 * 365.0;

fn safe_duration_secs(secs: f64, lo: f64, hi: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(if secs.is_finite() { secs.clamp(lo, hi) } else { lo })
}
const SPEC_FILENAME: &str = "front.route.owner.json";
const UNREADABLE_HOLD: &str = "wall-hold deadline is unreadable; the gate cannot be reopened on a guess";
pub const FOLLOW_EXIT: i32 = 75;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrontSpec {
    pub seat: String,
    pub upstream_port: u16,
    pub port: u16,
    pub route: PathBuf,
    pub fleet_home: PathBuf,
    pub state_root: PathBuf,
    pub chat_dir: PathBuf,
    #[serde(default)]
    pub settings: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wait_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reprobe_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_settle_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_spread_s: Option<f64>,
}

impl FrontSpec {
    pub fn global_dir(&self) -> PathBuf { self.fleet_home.join("_global") }
    fn health_path(&self) -> String { "/_fleet/wallhold".to_owned() }
    fn upstream_timeout_s(&self) -> f64 { 900.0 }
    fn max_wait_s(&self) -> f64 { self.max_wait_s.filter(|v| v.is_finite()).unwrap_or(3900.0).max(0.0) }
    fn request_max_bytes(&self) -> usize { 67_108_864 }
    fn reprobe_s(&self) -> f64 { self.reprobe_s.filter(|v| v.is_finite()).unwrap_or(300.0).max(0.0) }
    /// Seconds the live link (`<estate>/live`) must be quiet after it last changed before this front re-execs onto it,
    /// each front then waiting its own stable share of the follow spread. Ships 600s.
    fn follow_settle_s(&self) -> f64 { self.follow_settle_s.filter(|v| v.is_finite()).unwrap_or(600.0).max(0.0) }
    /// How often the front asks whether its code is still the live release; 0 turns the follow off. Ships 60s.
    fn follow_s(&self) -> f64 {
        match self.follow_s {
            None => 60.0,
            Some(v) if v.is_finite() && v > 0.0 => v,
            Some(_) => 0.0,
        }
    }
    fn follow_deadline(&self, now: Instant) -> Option<Instant> {
        let every = self.follow_s();
        if every <= 0.0 { return None; }
        now.checked_add(safe_duration_secs(every, 0.0, MAX_DURATION_S))
    }
    /// The window after the settle across which each front waits its own stable share. Ships 600s.
    fn follow_spread_s(&self) -> f64 { self.follow_spread_s.filter(|v| v.is_finite()).unwrap_or(600.0).max(0.0) }
    fn estate_root(&self) -> PathBuf {
        let global = self.global_dir();
        let file = crate::duty::read_settings_cached(&global).unwrap_or_default();
        let word = crate::duty::fleet_setting(&file, release_estate::ESTATE_ROOT_KEY, &global).unwrap_or_default();
        release_estate::expand(word.as_str().unwrap_or_default(), &global)
    }
    pub fn freeze_record_dir(&self) -> String { FREEZE_RECORD_DIR.to_owned() }
    pub fn knobs(&self) -> crate::freezer::Knobs {
        let file = crate::duty::read_settings_map(&self.global_dir()).unwrap_or_default();
        crate::freezer::Knobs::of(&self.global_dir(), &|k| self.settings.get(k).or_else(|| file.get(k)).cloned())
    }
    fn seat_record(&self) -> Option<Map<String, Value>> {
        crate::record::record_read(&self.state_root, &self.seat).ok().flatten()
            .or_else(|| (self.global_dir() != self.state_root).then(|| crate::record::record_read(&self.global_dir(), &self.seat).ok().flatten()).flatten())
    }
    fn vendor_zone(&self) -> Option<String> {
        let words: Vec<String> = match crate::recipe::Settings::setting(&FrontSettings(self), "seats.vendor_reset_zone") {
            crate::recipe::Lookup::Value(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            _ => return None,
        };
        let rec = self.seat_record()?;
        ["cli", "provider", "family"].iter()
            .filter_map(|k| rec.get(*k).and_then(Value::as_str))
            .find_map(|p| crate::health::vendor_zone(p, &words))
    }
}

struct FrontSettings<'a>(&'a FrontSpec);

impl crate::recipe::Settings for FrontSettings<'_> {
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        if let Some(v) = self.0.settings.get(key) { return crate::recipe::Lookup::Value(v.clone()); }
        match read_regular(&self.0.global_dir().join("settings.json")) {
            Ok(bytes) => match decode::<Map<String, Value>>(&bytes) {
                // Through the key's `--until` deadline, as `fleet settings get` reads it (an expired dose is its prior).
                Ok(map) => fleetd_infra::settings_until::over(&map, key, fleetd_infra::time::UtcTimestamp::now().map_or(f64::NAN, fleetd_infra::time::UtcTimestamp::as_unix_f64))
                    .cloned().map_or(crate::recipe::Lookup::Absent, crate::recipe::Lookup::Value),
                Err(e) => crate::recipe::Lookup::Unreadable(e.to_string()),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => crate::recipe::Lookup::Absent,
            Err(e) => crate::recipe::Lookup::Unreadable(e.to_string()),
        }
    }
}

/// Resolve the seat's lead (`record["lead"]`, else `seats.integrator_seat`).
pub fn default_lead_for(spec: &FrontSpec, record: &Map<String, Value>) -> Option<String> {
    if let Some(lead) = record.get("lead").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(lead.to_owned());
    }
    match crate::recipe::Settings::setting(&FrontSettings(spec), "seats.integrator_seat") {
        crate::recipe::Lookup::Value(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HoldRecord {
    pub until: f64,
    pub frozen: bool,
    pub seat: String,
    pub freeze_token: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GateMetrics {
    pub passed: u64,
    pub wait_total_s: f64,
    pub wait_max_s: f64,
    pub wait_last_s: Option<f64>,
    pub held: u64,
    pub held_total_s: f64,
    pub awaiting_status: u64,
    pub awaiting_status_max: u64,
    pub connections: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthDoc {
    pub front: String,
    pub seat: String,
    pub upstream_port: u16,
    /// The release this front runs on: the live release's name when the follow check found the link moved, else the release this code tree runs from.
    pub follows: Option<String>,
    pub pid: u32,
    pub closed: bool,
    pub until: Option<f64>,
    pub reprobe_at: Option<f64>,
    pub gate: GateMetrics,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReloadReport {
    pub added: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub updated: Vec<PathBuf>,
    pub errors: Vec<(PathBuf, String)>,
}

/// Persisted hold file path alongside `route` (`<route>.hold.json`).
pub fn hold_path_for(route: &Path) -> PathBuf { PathBuf::from(format!("{}.hold.json", route.display())) }

pub fn saved_hold(path: &Path) -> Result<Option<HoldRecord>, String> {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNREADABLE_HOLD.into()),
    };
    let val: Value = decode(&bytes).map_err(|_| UNREADABLE_HOLD.to_owned())?;
    let obj = val.as_object().ok_or_else(|| UNREADABLE_HOLD.to_owned())?;
    let until = obj.get("until").and_then(|v| match v {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite() && *x > 0.0),
        _ => None,
    }).ok_or_else(|| UNREADABLE_HOLD.to_owned())?;
    let frozen = obj.get("frozen").and_then(Value::as_bool).ok_or_else(|| UNREADABLE_HOLD.to_owned())?;
    let seat = obj.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
    let freeze_token = obj.get("freeze_token").filter(|v| !v.is_null()).cloned();
    let since = obj.get("since").and_then(Value::as_f64).filter(|x| x.is_finite() && *x > 0.0);
    Ok(Some(HoldRecord { until, frozen, seat, freeze_token, since }))
}

/// Persisted owed-turn file alongside `route` (`<route>.owed.json`): a wall's continue turn still pending once its gate opened.
pub fn owed_path_for(route: &Path) -> PathBuf { PathBuf::from(format!("{}.owed.json", route.display())) }

/// `<route>.owed.json`: the seat, the stated reset its turn is owed at (its key), its next look and its misses so far.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwedRecord {
    pub seat: String,
    pub reset_at: f64,
    pub next_at: f64,
    pub misses: i64,
}

/// The most bytes an owed record may hold: four short fields, so anything larger is not one.
const OWED_MAX_BYTES: u64 = 4096;

#[derive(Deserialize)]
struct OwedOnDisk {
    seat: String,
    reset_at: f64,
    #[serde(default)]
    next_at: Option<f64>,
    #[serde(default)]
    misses: Option<i64>,
}

/// The owed turn `path` keeps, or None when there is none, it is larger than [`OWED_MAX_BYTES`], or it does not read: an
/// unreadable one types nothing. A two-field record is a turn with no look yet (its next look at reset + `skew_s`, no
/// misses); a record with half its retry state (next_at without misses, or the reverse) is refused, never completed.
pub fn saved_owed(path: &Path, skew_s: i64) -> Option<OwedRecord> {
    let disk = match fleetd_infra::fs::read_no_follow(path, OWED_MAX_BYTES, false) {
        Ok((bytes, false)) => decode::<OwedOnDisk>(&bytes).ok()?,
        Ok((_, true)) | Err(_) => return None,
    };
    let (next_at, misses) = match (disk.next_at, disk.misses) {
        (Some(next_at), Some(misses)) => (next_at, misses),
        (None, None) => (disk.reset_at + skew_s as f64, 0),
        _ => return None,
    };
    Some(OwedRecord { seat: disk.seat, reset_at: disk.reset_at, next_at, misses })
}

fn save_owed(path: &Path, owed: &OwedRecord) -> Result<(), String> {
    let mut bytes = encode(owed).map_err(|e| format!("owed encode: {e}"))?;
    bytes.push(b'\n');
    replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("owed write: {e}"))
}

fn forget_owed(path: &Path) { let _ = fs::remove_file(path); }

/// Whether a record saved for a route names the seat its spec now serves, so its wall's turn is this seat's to owe.
fn names_route_seat(named: &str, spec: &FrontSpec) -> bool { named.is_empty() || named == spec.seat }

/// Atomically persist `<route>.hold.json` with mode `0600` and trailing newline.
pub fn save_hold(path: &Path, hold: &HoldRecord) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dirs(parent).map_err(|e| format!("hold dir: {e}"))?;
    }
    let mut bytes = encode(hold).map_err(|e| format!("hold encode: {e}"))?;
    bytes.push(b'\n');
    replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("hold write: {e}"))
}

// -------------------------------------------------------------------------------------------------
// Freeze custody backend (cgroup v2 + `<global>/.state/<freeze_record_dir>/<seat>.json`).
// -------------------------------------------------------------------------------------------------

pub trait Freezer: Send + Sync {
    fn read(&self, global_dir: &Path, freeze_dir: &str, seat: &str) -> Result<Option<FreezeRecord>, String>;
    fn freeze(&self, spec: &FrontSpec, until: f64, reason: &str, now: f64) -> Result<Option<FreezeRecord>, String>;
    fn thaw(&self, spec: &FrontSpec, now: f64) -> Result<bool, String>;
}

const WALL_NOTE: crate::notes::Ask<'static> = crate::notes::Ask {
    by: "fleet's wall-hold front",
    asked: "to hold you at the dated quota wall a request of yours met",
    carry_on: "The request that met the wall is sent again once the wall resets; carry on with the work you had in hand.",
    session: None,
    freeze_until: None,
};

/// The native freezer: [`crate::freezer`]'s one writer, with the front's own deadman word (`pid:<pid>:wallfront`).
/// `proc_root` is where it reads which processes no freeze of this home may hold: `/proc`, or the duty's own.
pub struct NativeFreezer { pub proc_root: PathBuf }

impl Default for NativeFreezer {
    fn default() -> Self { Self { proc_root: PathBuf::from("/proc") } }
}

impl Freezer for NativeFreezer {
    fn read(&self, global_dir: &Path, freeze_dir: &str, seat: &str) -> Result<Option<FreezeRecord>, String> {
        match read_freeze(global_dir, freeze_dir, seat) { (rec, None) => Ok(rec), (_, Some(why)) => Err(why) }
    }

    fn freeze(&self, spec: &FrontSpec, until: f64, reason: &str, now: f64) -> Result<Option<FreezeRecord>, String> {
        let deadman = format!("pid:{}:wallfront", std::process::id());
        let knobs = spec.knobs();
        // Read now, never from a held census: a process that joined the slice since would be frozen unseen.
        let foreign = if crate::freezer::has_slice(&knobs, &spec.seat) {
            let options = crate::duty::register_at(&spec.global_dir(), &spec.state_root).walk_options();
            crate::census::walk(&crate::census::RealProc { root: self.proc_root.clone() }, &options).untouchable()
        } else { Vec::new() };
        match crate::freezer::freeze_noted(&knobs, &spec.seat, until, reason, None, &deadman, &crate::freezer::Target::Slice { foreign: &foreign }, &WALL_NOTE, false, now)? {
            crate::freezer::Froze::Froze(rec) => Ok(Some(rec)),
            crate::freezer::Froze::NoTarget(_) => Ok(None),
        }
    }

    fn thaw(&self, spec: &FrontSpec, now: f64) -> Result<bool, String> {
        Ok(!matches!(crate::freezer::thaw(&spec.knobs(), &spec.seat, None, now)?, crate::freezer::Thawed::Unproven(_)))
    }
}

// -------------------------------------------------------------------------------------------------
// Quota headroom meter probe (`<global>/.state/even-pace.json`, fail-closed).
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadroomStatus { Available, Walled, Unknown }

pub trait HeadroomProbe: Send + Sync {
    fn check(&self, spec: &FrontSpec, hold_since: f64, now: f64) -> HeadroomStatus;
}

/// Fail-closed reader over `<global>/.state/even-pace.json`: returns `Available` only on a fresh
/// snapshot observed strictly after `hold_since` with positive headroom or a lifted wall.
pub struct MeterHeadroom;

const DEFAULT_PROVIDER_FAMILIES: &[&str] = &[
    "anthropic=claude", "codex=codex", "openai=codex", "devin=devin", "gemini-agy=antigravity",
];

fn seat_family_candidates(get: &dyn Fn(&str) -> Option<Value>, rec: &Map<String, Value>) -> (Vec<String>, Option<String>) {
    let mut out: Vec<String> = ["provider", "family"].iter()
        .filter_map(|k| rec.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)).collect();
    let words: Vec<String> = get("capacity.provider_families").as_ref().and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_else(|| DEFAULT_PROVIDER_FAMILIES.iter().map(|s| (*s).to_owned()).collect());
    for (p, f) in words.iter().filter_map(|w| w.split_once('=').map(|(a, b)| (a.trim(), b.trim()))) {
        if out.iter().any(|x| x == f) && !out.iter().any(|x| x == p) { out.push(p.to_owned()); }
        if out.iter().any(|x| x == p) && !out.iter().any(|x| x == f) { out.push(f.to_owned()); }
    }
    let explicit_agy = rec.get("antigravity_group").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let agy = explicit_agy.or_else(|| {
        out.iter().any(|f| f == "antigravity").then(|| {
            fleetd_infra::seatfamily::antigravity_model_group(rec, &[])
        }).flatten()
    });
    (out, agy)
}

fn finite_f64(v: Option<&Value>) -> Option<f64> { v.and_then(Value::as_f64).filter(|x| x.is_finite()) }

impl HeadroomProbe for MeterHeadroom {
    fn check(&self, spec: &FrontSpec, hold_since: f64, now: f64) -> HeadroomStatus {
        pool_headroom(&spec.global_dir(), &spec.state_root, &spec.seat, &|k| spec.settings.get(k).cloned(), hold_since, now)
    }
}

/// The meter's answer for one seat's pool: `Available` only on a fresh `<global>/.state/even-pace.json` whose reading of the
/// seat's one pool was taken strictly after `hold_since` and shows headroom (or a lifted wall); fail-closed otherwise.
/// The wall front's probe and [`crate::freezer::sweep`] read the same function.
pub fn pool_headroom(global: &Path, state_root: &Path, seat: &str, get: &dyn Fn(&str) -> Option<Value>, hold_since: f64, now: f64) -> HeadroomStatus {
    let Ok(bytes) = (if now.is_finite() { read_regular(&global.join(".state/even-pace.json")) } else { return HeadroomStatus::Unknown }) else { return HeadroomStatus::Unknown };
    let Ok(doc) = decode::<Value>(&bytes) else { return HeadroomStatus::Unknown };
    let (Some(ts), Some(fresh)) = (finite_f64(doc.get("ts")), finite_f64(doc.get("fresh_until"))) else { return HeadroomStatus::Unknown };
    if now > fresh { return HeadroomStatus::Unknown; }
    if hold_since.is_finite() && ts <= hold_since { return HeadroomStatus::Walled; }
    let rec = match crate::record::record_read(state_root, seat) {
        Ok(Some(m)) => m,
        Ok(None) if global != state_root => match crate::record::record_read(global, seat) { Ok(Some(m)) => m, _ => return HeadroomStatus::Unknown },
        _ => return HeadroomStatus::Unknown,
    };
    let (fams, agy) = seat_family_candidates(get, &rec);
    let Some(p) = matched_pool(&doc, &fams, agy.as_deref()) else { return HeadroomStatus::Unknown };
    if p.get("valid_until").or_else(|| p.get("fresh_until")).and_then(Value::as_f64).is_some_and(|u| !u.is_finite() || now > u) { return HeadroomStatus::Unknown; }
    let p_ts = finite_f64(p.get("fold").and_then(|f| f.get("readings_at"))).or_else(|| finite_f64(p.get("ts"))).unwrap_or(ts);
    if hold_since.is_finite() && p_ts <= hold_since { return HeadroomStatus::Walled; }
    let (state, act) = (p.get("state").and_then(Value::as_str).unwrap_or(""), p.get("act").and_then(Value::as_str).unwrap_or(""));
    if state == "SPENT" || act == "spent" { return HeadroomStatus::Walled; }
    if p.get("lifted_only") == Some(&Value::Bool(true)) || p.get("lifted").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) { return HeadroomStatus::Available; }
    if state == "UNKNOWN" || p.get("quota_known") == Some(&Value::Bool(false)) { return HeadroomStatus::Unknown; }
    let Some(left) = finite_f64(p.get("left_pct").or_else(|| p.get("remaining_pct")).or_else(|| p.get("remaining"))) else { return HeadroomStatus::Unknown };
    const HEADROOM_FLOOR_PCT: f64 = 5.0;
    if left >= HEADROOM_FLOOR_PCT { HeadroomStatus::Available } else { HeadroomStatus::Walled }
}

/// The one pool of `doc` the seat's family candidates name: family match plus the quota-group/scope rule
/// [`pool_headroom`] has always applied. None on zero or several matches — "unknown is never has room".
fn matched_pool<'a>(doc: &'a Value, fams: &[String], agy: Option<&str>) -> Option<&'a Value> {
    let pools = doc.get("pools").and_then(Value::as_array).filter(|_| !fams.is_empty())?;
    let matched: Vec<&Value> = pools.iter().filter(|p| {
        let qg = p.get("quota_group").and_then(Value::as_str).filter(|s| !s.is_empty());
        p.get("family").and_then(Value::as_str).is_some_and(|pf| fams.iter().any(|f| f == pf))
            && agy.map_or_else(|| qg.is_none() && p.get("scope").and_then(Value::as_str).unwrap_or("shared") == "shared", |w| qg.is_some_and(|g| g.eq_ignore_ascii_case(w)))
    }).collect();
    (matched.len() == 1).then(|| matched[0])
}

const POOL_ROOM_READING_S: f64 = 900.0;

/// One `fold.accounts` row reads as having room: not walled (state, a meter at its cap or no `left_pct`),
/// not excluded, takeable, fresh or aged, and its `read_at` inside [`POOL_ROOM_READING_S`]. The same
/// judgement `fleetd_planner::pools::wall_look_of` makes for `PoolLook::Room`, restated here because
/// fleetd-planner depends on this crate, never the reverse.
fn account_has_room(row: &Value, now: f64) -> bool {
    let num = |v: Option<&Value>| finite_f64(v);
    let walled = row.get("state").and_then(Value::as_str) == Some("walled")
        || row.get("meters").and_then(Value::as_array).into_iter().flatten()
            .any(|m| num(m.get("used_pct")).is_some_and(|u| u >= 100.0))
        || num(row.get("left_pct")).is_some_and(|l| l <= 0.0);
    !walled
        && row.get("excluded").is_none_or(Value::is_null)
        && row["takeable"] == true
        && matches!(row.get("state").and_then(Value::as_str), Some("fresh" | "aged"))
        && num(row.get("read_at")).is_some_and(|at| at <= now && now - at < POOL_ROOM_READING_S)
}

fn measured_key(name: &str) -> String {
    format!("m-{}", &fleetd_infra::crypto::sha256_hex(name.trim().to_lowercase().as_bytes())[..16])
}

pub(crate) fn seat_pool_room(global: &Path, record: &Map<String, Value>, get: &dyn Fn(&str) -> Option<Value>, failed: &std::collections::BTreeSet<String>, now: f64) -> bool {
    let word = get("planner.pace_record")
        .and_then(|v| v.as_str().map(str::to_owned))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".state/even-pace.json".to_owned());
    let Ok(bytes) = (if now.is_finite() { read_regular(&global.join(&word)) } else { return false }) else { return false };
    let Ok(doc) = decode::<Value>(&bytes) else { return false };
    let Some(fresh) = finite_f64(doc.get("fresh_until")) else { return false };
    if now > fresh { return false; }
    let (fams, agy) = seat_family_candidates(get, record);
    let Some(p) = matched_pool(&doc, &fams, agy.as_deref()) else { return false };
    if p.get("valid_until").or_else(|| p.get("fresh_until")).and_then(Value::as_f64).is_some_and(|u| !u.is_finite() || now > u) { return false; }
    let Some(accounts) = p.get("fold").and_then(|f| f.get("accounts")).and_then(Value::as_array) else { return false };
    accounts.iter().any(|row| {
        // The seat's own failed draws are not "another account": a row whose label or key names one never
        // counts, even when it still reads fresh (the wall it just hit has not folded yet).
        let label = row.get("label").and_then(Value::as_str).unwrap_or("").trim();
        let key = row.get("key").and_then(Value::as_str).unwrap_or("").trim();
        let is_failed = failed.iter().any(|f| {
            f.eq_ignore_ascii_case(label) || (!key.is_empty() && (f == key || measured_key(f) == key))
        });
        !is_failed && account_has_room(row, now)
    })
}

// -------------------------------------------------------------------------------------------------
// HTTP/1.x proxy primitives (buffered requests, streaming / SSE / chunked responses).
// -------------------------------------------------------------------------------------------------

type Headers = Vec<(String, String)>;
#[derive(Debug, Clone)]
struct HttpRequest { method: String, target: String, headers: Headers, body: Vec<u8> }

enum UpstreamAnswer {
    Buffered { status: u16, reason: String, headers: Vec<(String, String)>, body: Vec<u8> },
    Stream { status: u16, reason: String, headers: Vec<(String, String)>, is_chunked: bool, content_length: Option<u64>, reader: BufReader<TcpStream> },
}

fn is_hop_header(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(),
        "connection" | "keep-alive" | "proxy-authenticate" | "proxy-authorization" | "te" | "trailer" | "transfer-encoding" | "upgrade" | "host" | "content-length")
}

fn read_line_bounded<R: BufRead>(reader: &mut R, max_len: usize) -> io::Result<String> {
    let (mut buf, mut total) = (Vec::new(), 0usize);
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() { break; }
        let (take, done) = avail.iter().position(|&b| b == b'\n').map_or((avail.len(), false), |nl| (nl + 1, true));
        total += take;
        if total > max_len { return Err(io::Error::new(io::ErrorKind::InvalidData, "header line exceeds limit")); }
        buf.extend_from_slice(&avail[..take]);
        reader.consume(take);
        if done { break; }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn read_headers(reader: &mut BufReader<TcpStream>, start_len: usize, strict_cl: bool) -> io::Result<(Headers, Option<u64>, bool)> {
    let (mut headers, mut total, mut cl, mut chunked) = (Vec::new(), start_len, None, false);
    loop {
        let line = read_line_bounded(reader, MAX_HEADER_BYTES)?;
        if line.is_empty() || line == "\r\n" || line == "\n" { break; }
        total += line.len();
        // The whole header block is bounded, not each line alone (audit 12): a client or upstream that sends many
        // lines under the per-line cap still cannot grow the block past MAX_HEADER_BYTES. A content-length past it is
        // still read as a number when the caller is not strict (the wall-hold path), as before.
        if total > MAX_HEADER_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "headers exceed limit"));
        }
        if let Some((k, v)) = line.trim_end_matches(['\r', '\n']).split_once(':') {
            let (key, val) = (k.trim().to_owned(), v.trim().to_owned());
            if key.eq_ignore_ascii_case("content-length") {
                cl = match (val.parse::<u64>(), strict_cl) {
                    (Ok(n), _) => Some(n),
                    (Err(_), true) => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid content-length")),
                    (Err(_), false) => None,
                };
            } else if key.eq_ignore_ascii_case("transfer-encoding") && val.to_ascii_lowercase().contains("chunked") { chunked = true; }
            headers.push((key, val));
        }
    }
    Ok((headers, cl, chunked))
}

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Accept is fenced, but the kernel still admits connects. Check the whole backlog after the slow
/// release reads, and close here rather than leaving the sockets open until CLI shutdown.
fn close_if_quiet(sockets: &mut [MutexGuard<'_, Option<TcpListener>>]) -> bool {
    // An accept loop that already exited has no backlog. Its active handlers still count in idle().
    let fds: Vec<_> = sockets.iter().filter_map(|s| s.as_ref().map(AsRawFd::as_raw_fd)).collect();
    if !matches!(fleetd_infra::wait::readable(&fds, Some(Duration::ZERO)), Ok(ready) if ready.is_empty()) { return false; }
    for socket in sockets { socket.take(); }
    true
}

#[derive(Default)]
struct Follow {
    checking: Mutex<()>,
    pending: std::sync::OnceLock<String>,
}

/// A concurrent tick must see the decision, not just the next deadline stamped before drift reads.
/// Only other checks wait here. Accept and registration continue until the final membership check.
fn look_follow(fronts: &[Arc<Front>], listeners: &Mutex<BTreeMap<PathBuf, ListenerEntry>>, follow: &Follow) {
    let _check = lock_unpoison(&follow.checking);
    if follow.pending.get().is_some() { return; }
    let mut candidate = None;
    for f in fronts {
        let looked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.follow_check()));
        match looked {
            Ok(Some(live)) if candidate.is_none() => candidate = Some((f, live)),
            Ok(_) => {}
            Err(_) => eprintln!("wallfront: a follow check failed; this front stays on its release"),
        }
    }
    let Some((f, live)) = candidate else { return; };
    let current = lock_unpoison(listeners);
    if !current.get(&f.spec.route).is_some_and(|e| Arc::ptr_eq(&e.front, f)) { return; }
    // Follow replaces the whole process. Fence nonblocking accept + count through the last idle
    // check and stop, including listeners added since the tick took its snapshot.
    let mut sockets: Vec<_> = current.values().map(|e| lock_unpoison(&e.listener)).collect();
    let now = f.clock.monotonic();
    if !current.values().all(|e| e.front.first_follow.is_some_and(|at| now >= at) && e.front.idle()) { return; }
    if !close_if_quiet(&mut sockets) { return; }
    for e in current.values() {
        e.stop.store(true, Ordering::Release);
        e.front.gate.1.notify_all();
    }
    let _ = follow.pending.set(live);
}

fn drift(estate_root: &Path, here: &Path) -> Option<String> {
    let real_here = fs::canonicalize(here).ok()?;
    let real_estate = fs::canonicalize(estate_root).ok()?;
    // This code must run from a release directly under `<estate>/releases` (the door's live link names one).
    let releases = real_estate.join(release_estate::RELEASES_DIR);
    if !releases.is_dir() || real_here.parent()? != releases.as_path() { return None; }
    let resolved = fs::canonicalize(real_estate.join(release_estate::LIVE_LINK)).ok()?;
    if !resolved.is_dir() || resolved.parent()? != releases.as_path() { return None; }
    let live = resolved.file_name()?.to_string_lossy().to_string();
    let here_name = real_here.file_name()?.to_string_lossy().to_string();
    (live != here_name).then_some(live)
}

fn parse_chunk_size(line: &str, msg: &str) -> io::Result<usize> {
    usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, msg))
}

/// Reads exactly `len` bytes into `out`, growing it only as bytes arrive.
fn read_exact_incremental<R: Read>(reader: &mut R, len: usize, out: &mut Vec<u8>) -> io::Result<()> {
    let mut scratch = [0u8; 16_384];
    let mut remaining = len;
    while remaining > 0 {
        let want = remaining.min(scratch.len());
        let n = match reader.read(&mut scratch[..want]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected end of file")); }
        out.extend_from_slice(&scratch[..n]);
        remaining -= n;
    }
    Ok(())
}

fn read_chunked_into_vec(reader: &mut BufReader<TcpStream>, limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = read_line_bounded(reader, MAX_HEADER_BYTES)?;
        if line.is_empty() { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete chunk header")); }
        let size = parse_chunk_size(&line, "invalid chunk size")?;
        if size == 0 {
            // Trailers are bounded together, as one block (audit 12): each line is under the per-line cap, the sum is not.
            let mut trailers = 0usize;
            loop {
                let t = read_line_bounded(reader, MAX_HEADER_BYTES)?;
                if t == "\r\n" || t == "\n" { return Ok(out); }
                if t.is_empty() { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete chunk trailers")); }
                trailers += t.len();
                if trailers > MAX_HEADER_BYTES {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "chunk trailers exceed limit"));
                }
            }
        }
        if out.len().saturating_add(size) > limit { return Err(io::Error::new(io::ErrorKind::InvalidData, "wall-hold request body exceeds its bound")); }
        read_exact_incremental(reader, size, &mut out)?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" { return Err(io::Error::new(io::ErrorKind::InvalidData, "incomplete chunk")); }
    }
}

fn read_client_request(reader: &mut BufReader<TcpStream>, max_body: usize) -> io::Result<HttpRequest> {
    let req_line = read_line_bounded(reader, MAX_HEADER_BYTES)?;
    let mut parts = req_line.trim_end_matches(['\r', '\n']).splitn(3, ' ');
    let method = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad request line"))?.to_owned();
    let target = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad request target"))?.to_owned();
    let (headers, cl, chunked) = read_headers(reader, req_line.len(), true)?;
    let body = if let Some(len) = cl {
        let len = usize::try_from(len).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "wall-hold request body exceeds its bound"))?;
        if len > max_body { return Err(io::Error::new(io::ErrorKind::InvalidData, "wall-hold request body exceeds its bound")); }
        let mut buf = Vec::new();
        read_exact_incremental(reader, len, &mut buf)?;
        buf
    } else if chunked { read_chunked_into_vec(reader, max_body)? } else { Vec::new() };
    Ok(HttpRequest { method, target, headers, body })
}

fn forward_upstream(upstream_port: u16, timeout_s: f64, req: &HttpRequest) -> io::Result<UpstreamAnswer> {
    let timeout = safe_duration_secs(timeout_s, 0.001, MAX_DURATION_S);
    let mut stream = TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], upstream_port)), timeout.min(Duration::from_secs(10)))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut head = format!("{} {} HTTP/1.1\r\nHost: 127.0.0.1:{upstream_port}\r\nConnection: close\r\n", req.method, req.target);
    for (k, v) in &req.headers { if !is_hop_header(k) { head.push_str(&format!("{k}: {v}\r\n")); } }
    if !req.body.is_empty() || matches!(req.method.as_str(), "POST" | "PUT" | "PATCH") { head.push_str(&format!("Content-Length: {}\r\n", req.body.len())); }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !req.body.is_empty() { stream.write_all(&req.body)?; }
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let status_line = read_line_bounded(&mut reader, MAX_HEADER_BYTES)?;
    let mut parts = status_line.trim_end_matches(['\r', '\n']).splitn(3, ' ');
    let status = parts.nth(1).and_then(|s| s.parse::<u16>().ok()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed upstream status"))?;
    let reason = parts.next().unwrap_or("").to_owned();
    let (headers, content_length, is_chunked) = read_headers(&mut reader, status_line.len(), false)?;
    Ok(UpstreamAnswer::Stream { status, reason, headers, is_chunked, content_length, reader })
}

fn read_upstream_body(reader: &mut BufReader<TcpStream>, is_chunked: bool, content_length: Option<u64>, limit: usize) -> io::Result<Vec<u8>> {
    if is_chunked { return read_chunked_into_vec(reader, limit); }
    if let Some(len) = content_length {
        let mut buf = Vec::new();
        read_exact_incremental(reader, (len as usize).min(limit), &mut buf)?;
        return Ok(buf);
    }
    let mut buf = Vec::new();
    reader.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn stream_chunked_to_client<R: BufRead, W: Write>(reader: &mut R, client: &mut W) -> io::Result<()> {
    let mut scratch = vec![0u8; 16_384];
    loop {
        let line = read_line_bounded(reader, MAX_HEADER_BYTES)?;
        if line.is_empty() { break; }
        let mut rem = parse_chunk_size(&line, "invalid upstream chunk size")?;
        if rem == 0 { break; }
        while rem > 0 {
            let cap = scratch.len();
            let n = match reader.read(&mut scratch[..rem.min(cap)]) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated upstream chunk")); }
            client.write_all(&scratch[..n])?;
            client.flush()?;
            rem -= n;
        }
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
    }
    Ok(())
}

fn relay_body<R: Read, W: Write>(reader: &mut R, client: &mut W, mut remaining: Option<u64>) -> io::Result<()> {
    let mut buf = vec![0u8; 16_384];
    loop {
        let want = remaining.map_or(buf.len(), |r| (r as usize).min(buf.len()));
        if want == 0 { break; }
        let n = match reader.read(&mut buf[..want]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 { break; }
        client.write_all(&buf[..n])?;
        client.flush()?;
        if let Some(ref mut r) = remaining { *r = r.saturating_sub(n as u64); }
    }
    Ok(())
}

fn write_upstream_answer(client: &mut TcpStream, method: &str, answer: UpstreamAnswer) -> io::Result<()> {
    let build_head = |status: u16, reason: &str, headers: &[(String, String)], clen: Option<u64>| -> String {
        let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
        for (k, v) in headers { if !is_hop_header(k) { head.push_str(&format!("{k}: {v}\r\n")); } }
        head.push_str("Connection: close\r\n");
        if let Some(n) = clen { head.push_str(&format!("Content-Length: {n}\r\n")); }
        head.push_str("\r\n");
        head
    };
    match answer {
        UpstreamAnswer::Buffered { status, reason, headers, body } => {
            client.write_all(build_head(status, &reason, &headers, Some(body.len() as u64)).as_bytes())?;
            if method != "HEAD" && !body.is_empty() { client.write_all(&body)?; }
            client.flush()
        }
        UpstreamAnswer::Stream { status, reason, headers, is_chunked, content_length, mut reader } => {
            let clen = (!is_chunked).then_some(content_length).flatten();
            client.write_all(build_head(status, &reason, &headers, clen).as_bytes())?;
            client.flush()?;
            if method == "HEAD" || (100..200).contains(&status) || status == 204 || status == 304 { return Ok(()); }
            if is_chunked { return stream_chunked_to_client(&mut reader, client); }
            relay_body(&mut reader, client, content_length)
        }
    }
}


pub trait ContinueWaker: Send + Sync {
    fn resume(&self, spec: &FrontSpec, line: &str, key: &str, now: f64) -> Result<Option<(String, String)>, String>;
    fn typed_rows(&self, spec: &FrontSpec) -> BTreeMap<String, Value>;
}

pub trait LeadPager: Send + Sync {
    fn lead(&self, spec: &FrontSpec, record: &Map<String, Value>) -> Option<String>;
    fn deliver(&self, spec: &FrontSpec, to: &str, text: &str, key: &str) -> Result<(), String>;
}

pub struct CallbackPager<F>(pub F);

impl<F: Fn(&FrontSpec, &str, &str, &str) -> Result<(), String> + Send + Sync> LeadPager for CallbackPager<F> {
    fn lead(&self, spec: &FrontSpec, record: &Map<String, Value>) -> Option<String> { default_lead_for(spec, record) }
    fn deliver(&self, spec: &FrontSpec, to: &str, text: &str, key: &str) -> Result<(), String> { (self.0)(spec, to, text, key) }
}

pub struct NativeContinueWaker;

impl ContinueWaker for NativeContinueWaker {
    fn resume(&self, spec: &FrontSpec, line: &str, key: &str, now: f64) -> Result<Option<(String, String)>, String> {
        crate::SeatsDuty::new(&spec.global_dir(), &spec.state_root, Some(spec.chat_dir.clone()))
            .resume_wall_turn(&spec.seat, line, key, now)
    }

    fn typed_rows(&self, spec: &FrontSpec) -> BTreeMap<String, Value> {
        crate::SeatsDuty::new(&spec.global_dir(), &spec.state_root, Some(spec.chat_dir.clone()))
            .wall_turn_typed_rows(&spec.seat)
    }
}

// -------------------------------------------------------------------------------------------------
// Single Front Gate — holds quota walls, freeze custody, re-probe & non-blocking health telemetry.
// -------------------------------------------------------------------------------------------------

struct GateState {
    until: Option<f64>,
    hold_since: Option<f64>,
    frozen: bool,
    freeze_seat: String,
    freeze_token: Option<Value>,
    next_probe: Option<f64>,
    probing: bool,
    orphan: Option<HttpRequest>,
    metrics: GateMetrics,
}

impl GateState {
    fn schedule_probe(&mut self, now: f64, reprobe_s: f64) { self.next_probe = (reprobe_s > 0.0).then_some(now + reprobe_s); }
    fn probe_due(&self, now: f64) -> bool { !self.probing && self.next_probe.is_some_and(|at| now >= at) }
}

fn round4(v: f64) -> f64 { (v * 10_000.0).round() / 10_000.0 }

struct Front {
    spec: FrontSpec,
    hold_path: PathBuf,
    owed_path: PathBuf,
    clock: SharedClock,
    freezer: Arc<dyn Freezer>,
    headroom: Arc<dyn HeadroomProbe>,
    waker: Option<Arc<dyn ContinueWaker>>,
    pager: Option<Arc<dyn LeadPager>>,
    gate: (Mutex<GateState>, Condvar),
    custody: Mutex<()>,
    owing: Mutex<crate::walldoor::Owing>,
    stop: Arc<AtomicBool>,
    connections: Arc<AtomicIsize>,
    /// Maintenance runs beside accept, not on it. Give every new listener a full interval before
    /// even a sibling's check can retire it. None is off or an unrepresentable deadline.
    first_follow: Option<Instant>,
    follow_at: Mutex<Option<Instant>>,
}

impl Front {
    fn new(
        spec: FrontSpec, clock: SharedClock, freezer: Arc<dyn Freezer>, headroom: Arc<dyn HeadroomProbe>,
        waker: Option<Arc<dyn ContinueWaker>>, pager: Option<Arc<dyn LeadPager>>, stop: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let (hold_path, owed_path) = (hold_path_for(&spec.route), owed_path_for(&spec.route));
        let held = saved_hold(&hold_path)?;
        let now = clock.now();
        let mut state = GateState {
            until: None, hold_since: None, frozen: false, freeze_seat: spec.seat.clone(), freeze_token: None,
            next_probe: None, probing: false, orphan: None, metrics: GateMetrics::default(),
        };
        let mut owing = crate::walldoor::Owing::default();
        let knobs = crate::walldoor::Knobs::read(&FrontSettings(&spec));
        if let Some(h) = held {
            state.until = Some(h.until);
            state.frozen = h.frozen;
            // The thaw follows the seat the hold froze; the turn follows the seat the spec serves (names_route_seat).
            let ours = names_route_seat(&h.seat, &spec);
            state.freeze_seat = if h.seat.is_empty() { spec.seat.clone() } else { h.seat };
            state.freeze_token = h.freeze_token;
            state.hold_since = h.since
                .or_else(|| h.frozen.then(|| freezer.read(&spec.global_dir(), &spec.freeze_record_dir(), &state.freeze_seat).ok().flatten().and_then(|r| r.frozen_at)).flatten())
                .or(Some(now));
            state.schedule_probe(now, spec.reprobe_s());
            let key = format!("wallfront|{}", h.until.trunc() as i64);
            if !ours {
                // Another seat's wall: the gate keeps its until and opens at it, and no turn is owed here.
            } else if h.until.is_finite() && now.is_finite() && h.until > now {
                owing.owe(&spec.seat, &key, h.until, knobs.tolerance_s, now, &knobs);
            } else {
                // A front down across its wall's reset: the turn the closed wall owed is still pending, within its schedule.
                owing.restore(&spec.seat, &key, h.until, h.until + knobs.skew_s as f64, 0, now, &knobs);
            }
            forget_owed(&owed_path);
        } else if let Some(o) = saved_owed(&owed_path, knobs.skew_s).filter(|o| names_route_seat(&o.seat, &spec)) {
            if !owing.restore(&spec.seat, &format!("wallfront|{}", o.reset_at.trunc() as i64), o.reset_at, o.next_at, o.misses, now, &knobs) {
                forget_owed(&owed_path);
            }
        }
        let first_follow = spec.follow_deadline(clock.monotonic());
        Ok(Self { spec, hold_path, owed_path, clock, freezer, headroom, waker, pager, gate: (Mutex::new(state), Condvar::new()), custody: Mutex::new(()), owing: Mutex::new(owing), stop, connections: Arc::new(AtomicIsize::new(0)), first_follow, follow_at: Mutex::new(first_follow) })
    }

    fn owe_wall(&self, reset_at: f64, now: f64) {
        if !reset_at.is_finite() || !now.is_finite() || reset_at <= now { return; }
        let knobs = crate::walldoor::Knobs::read(&FrontSettings(&self.spec));
        lock_unpoison(&self.owing).owe(&self.spec.seat, &format!("wallfront|{}", reset_at.trunc() as i64), reset_at, knobs.tolerance_s, now, &knobs);
    }

    fn continue_owed(&self) {
        if self.is_closed() { return; }
        let now = self.clock.now();
        if !now.is_finite() { return; }
        let mut owing = lock_unpoison(&self.owing);
        if !owing.owed.get(&self.spec.seat).is_some_and(|o| o.due(now)) { return; }
        let knobs = crate::walldoor::Knobs::read(&FrontSettings(&self.spec));
        let record = self.spec.seat_record().unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("seat".into(), Value::String(self.spec.seat.clone()));
            m
        });
        struct SpecWaker<'a>(&'a dyn ContinueWaker, &'a FrontSpec, f64);
        impl crate::walldoor::Waker for SpecWaker<'_> {
            fn resume(&self, _seat: &str, line: &str, key: &str) -> Result<Option<(String, String)>, String> { self.0.resume(self.1, line, key, self.2) }
            fn typed_rows(&self, _seat: &str) -> BTreeMap<String, Value> { self.0.typed_rows(self.1) }
        }
        let waker_box = self.waker.as_deref().map(|w| SpecWaker(w, &self.spec, now));
        let waker_ref = waker_box.as_ref().map(|w| w as &dyn crate::walldoor::Waker);
        let lead_fn = |rec: &Map<String, Value>| self.pager.as_deref().and_then(|p| p.lead(&self.spec, rec));
        let deliver_fn = |to: &str, text: &str, key: &str| self.pager.as_deref().ok_or_else(|| "no pager bound".to_owned()).and_then(|p| p.deliver(&self.spec, to, text, key));
        let pager_box = self.pager.as_ref().map(|_| crate::walldoor::Pager { lead: &lead_fn, deliver: &deliver_fn });
        let _ = owing.continue_owed(&self.spec.seat, &record, now, &knobs, waker_ref, pager_box.as_ref());
        match self.pending(&owing) {
            Some(rec) => { let _ = save_owed(&self.owed_path, &rec); }
            None => forget_owed(&self.owed_path),
        }
    }

    /// This front's seat's turn while it is still pending, as [`OwedRecord`] keeps it.
    fn pending(&self, owing: &crate::walldoor::Owing) -> Option<OwedRecord> {
        owing.owed.get(&self.spec.seat).filter(|o| !o.done)
            .map(|o| OwedRecord { seat: self.spec.seat.clone(), reset_at: o.reset_at, next_at: o.next_at, misses: o.misses })
    }

    fn is_closed(&self) -> bool { lock_unpoison(&self.gate.0).until.is_some() }

    fn finish_probe(&self, reschedule: bool) {
        let mut g = lock_unpoison(&self.gate.0);
        g.probing = false;
        if reschedule && g.until.is_some() { g.schedule_probe(self.clock.now(), self.spec.reprobe_s()); }
        self.gate.1.notify_all();
    }

    fn running_root(&self) -> Option<PathBuf> {
        self.spec.release_root.clone().or_else(crate::identity::running_release_root)
    }

    fn release_on(&self) -> Option<String> {
        let here = self.running_root()?;
        here.file_name().map(|n| n.to_string_lossy().to_string())
    }

    fn health(&self) -> HealthDoc {
        let s = lock_unpoison(&self.gate.0);
        let mut m = s.metrics.clone();
        m.connections = i64::try_from(self.connections.load(Ordering::Acquire)).unwrap_or(i64::MAX);
        (m.wait_total_s, m.wait_max_s, m.wait_last_s, m.held_total_s) = (round4(m.wait_total_s), round4(m.wait_max_s), m.wait_last_s.map(round4), round4(m.held_total_s));
        HealthDoc {
            front: "wallhold".into(), seat: self.spec.seat.clone(), upstream_port: self.spec.upstream_port,
            follows: self.release_on(), pid: std::process::id(), closed: s.until.is_some(), until: s.until,
            reprobe_at: s.until.and(s.next_probe), gate: m,
        }
    }

    fn thaw_under_custody(&self, freeze_seat: &str, freeze_token: &Option<Value>) -> Result<(), String> {
        let _fence = enter_custody(&self.spec.chat_dir, freeze_seat).map_err(|e| format!("wall-hold custody refused: {e}"))?;
        if let Some(expected_tok) = freeze_token {
            let current = self.freezer.read(&self.spec.global_dir(), &self.spec.freeze_record_dir(), freeze_seat)
                .map_err(|_| "wall-hold freeze custody is unreadable".to_owned())?;
            let Some(rec) = current else { return Ok(()); };
            if &json!([rec.generation, rec.rest.get("deadman").cloned().unwrap_or(Value::Null)]) != expected_tok { return Ok(()); }
        }
        let mut thaw_spec = self.spec.clone();
        thaw_spec.seat = freeze_seat.to_owned();
        if !self.freezer.thaw(&thaw_spec, self.clock.now()).map_err(|w| format!("wall-hold thaw is unproven: {w}"))? {
            return Err("wall-hold thaw is unproven".into());
        }
        Ok(())
    }

    fn release_with_custody(&self) -> Result<(), String> {
        // An early lift (the meter's probe) opens the gate only: the owed turn still waits for its stated reset
        // ([`crate::walldoor::Owed::due`]), since the seat's own rest holds it until that instant. Any pending turn is
        // written to `<route>.owed.json` before the hold file goes, so a restart or a replaced listener still owes it.
        let _custody = lock_unpoison(&self.custody);
        let (until, frozen, freeze_seat, freeze_token) = {
            let s = lock_unpoison(&self.gate.0);
            (s.until, s.frozen, s.freeze_seat.clone(), s.freeze_token.clone())
        };
        if until.is_none() { return Ok(()); }
        if frozen { self.thaw_under_custody(&freeze_seat, &freeze_token)?; }
        let pending = self.pending(&lock_unpoison(&self.owing));
        if let Some(rec) = pending {
            save_owed(&self.owed_path, &rec)?;
        }
        match fs::remove_file(&self.hold_path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("wall-hold file would not unlink: {e}")),
        }
        let mut s = lock_unpoison(&self.gate.0);
        (s.until, s.hold_since, s.frozen, s.freeze_token, s.next_probe, s.orphan) = (None, None, false, None, None, None);
        self.gate.1.notify_all();
        Ok(())
    }

    fn release_if_due(&self) -> Result<(), String> {
        let now = self.clock.now();
        if lock_unpoison(&self.gate.0).until.is_some_and(|u| now >= u) { self.release_with_custody() } else { Ok(()) }
    }

    fn hold(&self, wall_at: f64) {
        let now = self.clock.now();
        if !wall_at.is_finite() || !now.is_finite() || wall_at <= now { return; }
        {
            let _custody = lock_unpoison(&self.custody);
            let (until, already_frozen, freeze_seat, freeze_token) = {
                let mut s = lock_unpoison(&self.gate.0);
                if s.until.is_none() { s.schedule_probe(now, self.spec.reprobe_s()); }
                // Nothing frozen means no thaw is owed to any other seat: this wall is the route's own seat's, and the
                // saved hold names it (a seat kept from a released foreign hold would owe its turn to nobody).
                if !s.frozen { s.freeze_seat = self.spec.seat.clone(); }
                s.hold_since = Some(now);
                let next_until = s.until.map_or(wall_at, |cur| cur.max(wall_at));
                s.until = Some(next_until);
                (next_until, s.frozen, s.freeze_seat.clone(), s.freeze_token.clone())
            };
            let _ = save_hold(&self.hold_path, &HoldRecord { until, frozen: already_frozen, seat: freeze_seat, freeze_token, since: Some(now) });
            forget_owed(&self.owed_path);
            if !already_frozen {
                if let Ok(_fence) = enter_custody(&self.spec.chat_dir, &self.spec.seat) {
                    if matches!(self.freezer.read(&self.spec.global_dir(), &self.spec.freeze_record_dir(), &self.spec.seat), Ok(None)) {
                        if let Ok(Some(rec)) = self.freezer.freeze(&self.spec, until, "wall-front dated quota hold", now) {
                            let tok = rec.generation.zip(rec.rest.get("deadman").cloned()).map(|(g, d)| json!([g, d]));
                            let mut s = lock_unpoison(&self.gate.0);
                            (s.frozen, s.freeze_seat, s.freeze_token) = (true, self.spec.seat.clone(), tok.clone());
                            let _ = save_hold(&self.hold_path, &HoldRecord { until, frozen: true, seat: self.spec.seat.clone(), freeze_token: tok, since: Some(now) });
                        }
                    }
                }
            }
        }
        self.owe_wall(wall_at, now);
    }

    fn request(&self, req: &HttpRequest, preclaimed_probe: bool) -> Result<Option<UpstreamAnswer>, String> {
        let deadline = self.clock.now() + self.spec.max_wait_s();
        loop {
            let (arrived, mut is_probe, mut held_s) = (Instant::now(), preclaimed_probe, 0.0);
            {
                let mut guard = lock_unpoison(&self.gate.0);
                let (mut counting, mut began) = (false, Instant::now());
                while !is_probe && guard.until.is_some() {
                    if self.stop.load(Ordering::Acquire) {
                        if counting { guard.metrics.held = guard.metrics.held.saturating_sub(1); }
                        return Err("wall-hold listener stopped".into());
                    }
                    if !counting { guard.metrics.held += 1; counting = true; began = Instant::now(); }
                    let now = self.clock.now();
                    let until = guard.until.unwrap_or(0.0);
                    if now >= until {
                        drop(guard);
                        if let Err(err) = self.release_if_due() {
                            let mut g2 = lock_unpoison(&self.gate.0);
                            g2.metrics.held = g2.metrics.held.saturating_sub(1);
                            return Err(err);
                        }
                        guard = lock_unpoison(&self.gate.0);
                        continue;
                    }
                    if guard.probe_due(now) {
                        guard.probing = true;
                        let since = guard.hold_since.unwrap_or(0.0);
                        drop(guard);
                        if self.headroom.check(&self.spec, since, now) == HeadroomStatus::Available {
                            let released = self.release_with_custody();
                            guard = lock_unpoison(&self.gate.0);
                            guard.probing = false;
                            if let Err(err) = released {
                                if guard.until.is_some() { guard.schedule_probe(self.clock.now(), self.spec.reprobe_s()); }
                                guard.metrics.held = guard.metrics.held.saturating_sub(1);
                                self.gate.1.notify_all();
                                return Err(err);
                            }
                            continue;
                        }
                        guard = lock_unpoison(&self.gate.0);
                        if guard.until.is_none() { guard.probing = false; continue; }
                        is_probe = true; break;
                    }
                    // A probe on its way says in a moment whether the gate opens: nobody gives up beside it.
                    if now >= deadline && !guard.probing {
                        if guard.next_probe.is_some() { guard.orphan = Some(req.clone()); }
                        guard.metrics.held = guard.metrics.held.saturating_sub(1);
                        guard.metrics.held_total_s += began.elapsed().as_secs_f64();
                        return Err("wall-hold request wait expired; the dated gate remains closed".into());
                    }
                    let mut end = until.min(deadline);
                    if let Some(np) = guard.next_probe { if !guard.probing { end = end.min(np); } }
                    guard = self.gate.1.wait_timeout(guard, safe_duration_secs(end - now, 0.005, 0.05)).unwrap_or_else(|e| e.into_inner()).0;
                }
                if counting {
                    guard.metrics.held = guard.metrics.held.saturating_sub(1);
                    held_s = began.elapsed().as_secs_f64();
                }
                if preclaimed_probe && guard.until.is_none() { guard.probing = false; return Ok(None); }
                let gate_s = (arrived.elapsed().as_secs_f64() - held_s).max(0.0);
                let m = &mut guard.metrics;
                (m.passed, m.wait_total_s, m.wait_max_s, m.wait_last_s, m.held_total_s) = (m.passed + 1, m.wait_total_s + gate_s, m.wait_max_s.max(gate_s), Some(gate_s), m.held_total_s + held_s);
                m.awaiting_status += 1;
                m.awaiting_status_max = m.awaiting_status_max.max(m.awaiting_status);
            }

            let forwarded = forward_upstream(self.spec.upstream_port, self.spec.upstream_timeout_s(), req);
            {
                let mut g = lock_unpoison(&self.gate.0);
                g.metrics.awaiting_status = g.metrics.awaiting_status.saturating_sub(1);
            }
            let done_probe = || if is_probe { self.finish_probe(true); };
            let answer = match forwarded {
                Ok(ans) => ans,
                Err(err) => { done_probe(); return Err(format!("upstream error: {err}")); }
            };
            let (status, reason, headers, is_chunked, content_length, mut reader) = match answer {
                UpstreamAnswer::Stream { status, reason, headers, is_chunked, content_length, reader } =>
                    (status, reason, headers, is_chunked, content_length, reader),
                other @ UpstreamAnswer::Buffered { .. } => { done_probe(); return Ok(Some(other)); }
            };
            if status != 429 && status != 503 {
                if is_probe {
                    let reopened = self.release_with_custody();
                    done_probe();
                    if let Err(err) = reopened { drop(reader); return Err(err); }
                }
                return Ok(Some(UpstreamAnswer::Stream { status, reason, headers, is_chunked, content_length, reader }));
            }
            let body = match read_upstream_body(&mut reader, is_chunked, content_length, self.spec.request_max_bytes()) {
                Ok(b) => b,
                Err(err) => { done_probe(); return Err(format!("upstream body read: {err}")); }
            };
            drop(reader);
            let now = self.clock.now();
            let text = String::from_utf8_lossy(&body);
            let parsed = crate::health::wall_of(&text, now, self.spec.vendor_zone().as_deref());
            if let Some(wall) = parsed {
                if now < wall {
                    self.hold(wall);
                    done_probe();
                    if preclaimed_probe { return Ok(None); }
                    continue;
                }
            }
            done_probe();
            return Ok(Some(UpstreamAnswer::Buffered { status, reason, headers, body }));
        }
    }

    fn handle_connection(self: &Arc<Self>, mut stream: TcpStream) {
        let timeout = safe_duration_secs(self.spec.upstream_timeout_s(), 0.5, MAX_DURATION_S);
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let Ok(cloned) = stream.try_clone() else { return };
        let Ok(req) = read_client_request(&mut BufReader::new(cloned), self.spec.request_max_bytes()) else { return };
        if matches!(req.method.as_str(), "GET" | "HEAD") && req.target == self.spec.health_path() {
            if let Ok(mut body) = encode(&self.health()) {
                body.push(b'\n');
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                if req.method != "HEAD" { let _ = stream.write_all(&body); }
                let _ = stream.flush();
            }
            return;
        }
        let answer = match self.request(&req, false) {
            Ok(Some(answer)) => answer,
            Ok(None) => return,
            Err(why) => UpstreamAnswer::Buffered {
                status: 503,
                reason: "Service Unavailable".into(),
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: json!({"type": "error", "error": {"type": "api_error", "message": format!("fleet wall front: {why}")}}).to_string().into_bytes(),
            },
        };
        let _ = write_upstream_answer(&mut stream, &req.method, answer);
    }

    fn tick(self: &Arc<Self>) {
        let _ = self.release_if_due();
        let now = self.clock.now();
        let due = {
            let mut g = lock_unpoison(&self.gate.0);
            (g.until.is_some() && g.probe_due(now)).then(|| { g.probing = true; (g.hold_since.unwrap_or(0.0), g.metrics.held, g.orphan.clone()) })
        };
        if let Some((since, held, orphan)) = due {
            if self.headroom.check(&self.spec, since, now) == HeadroomStatus::Available {
                let res = self.release_with_custody();
                self.finish_probe(res.is_err());
            } else if held == 0 {
                if let Some(req) = orphan {
                    let front = Arc::clone(self);
                    thread::spawn(move || { let _ = front.request(&req, true); });
                    return;
                }
                self.finish_probe(true);
            } else {
                self.finish_probe(false);
            }
        }
        self.continue_owed();
        self.gate.1.notify_all();
    }

    /// A candidate only: the manager checks all listeners again after the link reads.
    fn follow_check(&self) -> Option<String> {
        let now = self.clock.monotonic();
        {
            // Stamp the next due time before checking idle: even a busy check costs one interval.
            let mut at = lock_unpoison(&self.follow_at);
            if now < (*at)? { return None; }
            *at = self.spec.follow_deadline(now);
        }
        if !self.idle() { return None; }
        let estate_root = self.spec.estate_root();
        let here = self.running_root()?;
        let live = drift(&estate_root, &here)?;
        if !self.settled() { return None; }
        Some(live)
    }

    fn idle(&self) -> bool {
        if self.connections.load(Ordering::Acquire) != 0 { return false; }
        let g = lock_unpoison(&self.gate.0);
        if g.metrics.held != 0 || g.metrics.awaiting_status != 0 || g.probing || g.orphan.is_some() { return false; }
        drop(g);
        // A turn owed to this seat keeps the front from leaving: the owed turn is a request still to be sent.
        let owing = lock_unpoison(&self.owing);
        !owing.owed.get(&self.spec.seat).is_some_and(|o| !o.done)
    }

    fn settled(&self) -> bool {
        let link = self.spec.estate_root().join(release_estate::LIVE_LINK);
        let changed = match fs::symlink_metadata(&link) {
            Ok(md) => md.modified().ok().map(|t| t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(f64::NAN)).unwrap_or(f64::NAN),
            Err(_) => return false,
        };
        if !changed.is_finite() { return false; }
        let settle = self.spec.follow_settle_s();
        let wait = settle + self.spec.follow_spread_s() * crate::home::follow_share(&self.spec.route);
        crate::record::now_epoch() >= changed + wait
    }
}

// -------------------------------------------------------------------------------------------------
// Multi-listener WallfrontManager — ONE process serving N `front.route.owner.json` specs.
// -------------------------------------------------------------------------------------------------

struct ListenerEntry {
    listener: Arc<Mutex<Option<TcpListener>>>,
    spec: FrontSpec,
    port: u16,
    front: Arc<Front>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ListenerEntry {
    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.front.gate.1.notify_all();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.accept_thread.take() { let _ = h.join(); }
    }
}

pub struct WallfrontManager {
    clock: SharedClock,
    freezer: Arc<dyn Freezer>,
    headroom: Arc<dyn HeadroomProbe>,
    waker: Option<Arc<dyn ContinueWaker>>,
    pager: Option<Arc<dyn LeadPager>>,
    listeners: Arc<Mutex<BTreeMap<PathBuf, ListenerEntry>>>,
    stop_all: Arc<AtomicBool>,
    /// The maintenance thread records the chosen release after all listeners close quietly.
    follow: Arc<Follow>,
    maint_thread: Mutex<Option<JoinHandle<()>>>,
    sweep_thread: Mutex<Option<JoinHandle<()>>>,
}

impl WallfrontManager {
    pub fn new(clock: SharedClock, freezer: Arc<dyn Freezer>) -> Self { Self::with_headroom(clock, freezer, Arc::new(MeterHeadroom)) }

    pub fn with_headroom(clock: SharedClock, freezer: Arc<dyn Freezer>, headroom: Arc<dyn HeadroomProbe>) -> Self {
        let (listeners, stop_all) = (Arc::new(Mutex::new(BTreeMap::<PathBuf, ListenerEntry>::new())), Arc::new(AtomicBool::new(false)));
        let follow = Arc::new(Follow::default());
        let (l_bg, s_bg, f_bg) = (Arc::clone(&listeners), Arc::clone(&stop_all), Arc::clone(&follow));
        let maint = thread::spawn(move || while !s_bg.load(Ordering::Acquire) {
            let fronts: Vec<Arc<Front>> = lock_unpoison(&l_bg).values().map(|e| Arc::clone(&e.front)).collect();
            let mut closed = false;
            for f in &fronts {
                f.tick();
                closed |= f.is_closed();
            }
            look_follow(&fronts, &l_bg, &f_bg);
            thread::sleep(Duration::from_millis(if closed { 10 } else { 50 }));
        });
        // The sweep has its own thread: a thaw the kernel is slow to settle waits up to FREEZE_VERIFY_S, and the
        // fronts' gates must keep ticking meanwhile.
        let (l_sw, s_sw, c_sw, h_sw) = (Arc::clone(&listeners), Arc::clone(&stop_all), Arc::clone(&clock), Arc::clone(&headroom));
        let sweeper = thread::spawn(move || {
            let mut swept = Instant::now();
            while !s_sw.load(Ordering::Acquire) {
                if swept.elapsed() >= Duration::from_secs_f64(SWEEP_EVERY_S) { // duration-secs-f64-allow: compile-time constant SWEEP_EVERY_S
                    swept = Instant::now();
                    sweep_log(&sweep_listeners(&l_sw, &c_sw, &h_sw));
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        Self { clock, freezer, headroom, waker: None, pager: None, listeners, stop_all, follow, maint_thread: Mutex::new(Some(maint)), sweep_thread: Mutex::new(Some(sweeper)) }
    }

    pub fn with_continue(mut self, waker: Option<Arc<dyn ContinueWaker>>, pager: Option<Arc<dyn LeadPager>>) -> Self {
        self.waker = waker;
        self.pager = pager;
        self
    }

    pub fn native(pager: Option<Arc<dyn LeadPager>>) -> Self {
        Self::new(crate::clock::system(), Arc::new(NativeFreezer::default()))
            .with_continue(Some(Arc::new(NativeContinueWaker)), pager)
    }

    pub fn add_spec(&self, spec: FrontSpec) -> Result<u16, String> {
        let key = spec.route.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let front = Arc::new(Front::new(spec.clone(), Arc::clone(&self.clock), Arc::clone(&self.freezer), Arc::clone(&self.headroom), self.waker.clone(), self.pager.clone(), Arc::clone(&stop))?);
        // Serialize bind and registration with the final follow decision, never with the drift reads.
        let mut guard = lock_unpoison(&self.listeners);
        if self.follow.pending.get().is_some() { return Err("wallfront is following the live release".into()); }
        let listener = TcpListener::bind(("127.0.0.1", spec.port)).map_err(|e| format!("bind 127.0.0.1:{} for {}: {e}", spec.port, spec.seat))?;
        let bound_port = listener.local_addr().map_err(|e| format!("local_addr: {e}"))?.port();
        listener.set_nonblocking(true).map_err(|e| format!("nonblocking: {e}"))?;
        let listener = Arc::new(Mutex::new(Some(listener)));
        let socket = Arc::clone(&listener);
        let (front_bg, stop_bg) = (Arc::clone(&front), Arc::clone(&stop));
        let accept_thread = thread::spawn(move || {
            let mut last_emfile_log: Option<std::time::Instant> = None;
            while !stop_bg.load(Ordering::Acquire) {
                let accepted = {
                    let guard = lock_unpoison(&socket);
                    let Some(listener) = guard.as_ref() else { break; };
                    if stop_bg.load(Ordering::Acquire) { break; }
                    let result = listener.accept();
                    if result.is_ok() { front_bg.connections.fetch_add(1, Ordering::AcqRel); }
                    result
                };
                match accepted {
                    Ok((stream, _)) => {
                        last_emfile_log = None;
                        let f = Arc::clone(&front_bg);
                        thread::spawn(move || {
                            f.handle_connection(stream);
                            f.connections.fetch_sub(1, Ordering::AcqRel);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                    Err(e) if fleetd_infra::nofile::is_fd_exhausted(&e) => {
                        if last_emfile_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                            eprintln!("{}", fleetd_infra::nofile::format_accept_emfile("wallfront", &e));
                            last_emfile_log = Some(std::time::Instant::now());
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break,
                }
            }
            lock_unpoison(&socket).take();
        });
        if let Some(mut old) = guard.remove(&key) { old.stop_and_join(); }
        guard.insert(key, ListenerEntry { listener, spec, port: bound_port, front, stop, accept_thread: Some(accept_thread) });
        Ok(bound_port)
    }

    pub fn remove_route(&self, route: &Path) -> bool {
        let removed = lock_unpoison(&self.listeners).remove(route);
        if let Some(mut entry) = removed { entry.stop_and_join(); true } else { false }
    }

    /// Reconcile active listeners against `spec_paths` without restarting unchanged listeners.
    pub fn reload_specs(&self, spec_paths: &[PathBuf]) -> ReloadReport {
        let mut report = ReloadReport::default();
        let mut desired: BTreeMap<PathBuf, (PathBuf, FrontSpec)> = BTreeMap::new();
        for path in spec_paths {
            match read_spec_file(path) {
                Ok(spec) => { desired.insert(spec.route.clone(), (path.clone(), spec)); }
                Err(err) => report.errors.push((path.clone(), err)),
            }
        }
        let existing: Vec<(PathBuf, FrontSpec)> = lock_unpoison(&self.listeners).iter().map(|(k, v)| (k.clone(), v.spec.clone())).collect();
        for (route, _) in &existing {
            if !desired.contains_key(route) && self.remove_route(route) { report.removed.push(route.clone()); }
        }
        for (route, (path, spec)) in desired {
            let prev = existing.iter().find(|(r, _)| r == &route).map(|(_, s)| s);
            if prev == Some(&spec) { continue; }
            let was_present = prev.is_some();
            if was_present { self.remove_route(&route); }
            match self.add_spec(spec) {
                Ok(_) => if was_present { report.updated.push(path); } else { report.added.push(path); },
                Err(err) => report.errors.push((path, err)),
            }
        }
        report
    }

    /// One [`crate::freezer::sweep`] over the fleet homes this manager's specs name (see [`sweep_listeners`]).
    pub fn sweep_freezes(&self) -> crate::freezer::Swept { sweep_listeners(&self.listeners, &self.clock, &self.headroom) }

    pub fn tick_all(&self) {
        let fronts: Vec<Arc<Front>> = lock_unpoison(&self.listeners).values().map(|e| Arc::clone(&e.front)).collect();
        for f in &fronts { f.tick(); }
        // The follow check runs once per follow interval inside `tick`'s cadence; `tick_all` calls it too
        // so a test's explicit tick observes the decision without waiting on the maint thread.
        look_follow(&fronts, &self.listeners, &self.follow);
    }

    pub fn follow_pending(&self) -> Option<String> { self.follow.pending.get().cloned() }

    pub fn health_all(&self) -> Vec<HealthDoc> {
        lock_unpoison(&self.listeners).values().map(|e| e.front.health()).collect()
    }

    pub fn shutdown(&self) {
        self.stop_all.store(true, Ordering::Release);
        for slot in [&self.maint_thread, &self.sweep_thread] {
            if let Some(h) = lock_unpoison(slot).take() { let _ = h.join(); }
        }
        let entries: Vec<ListenerEntry> = std::mem::take(&mut *lock_unpoison(&self.listeners)).into_values().collect();
        for mut entry in entries { entry.stop_and_join(); }
    }
}

impl Drop for WallfrontManager {
    fn drop(&mut self) { self.shutdown(); }
}

/// How often the manager sweeps the freeze records (seconds). The pool's re-probe inside a sweep still follows each
/// spec's `reprobe_s` (0 turns it off, leaving the horizon).
const SWEEP_EVERY_S: f64 = 60.0;

/// The freeze records of every fleet home the listeners' specs name, released through [`crate::freezer::sweep`] even when
/// no front here holds the seat (its front died, moved, or never existed): a record past its horizon, or a dated hold
/// whose pool reads headroom on a reading after the freeze (this manager's own probe, over the seat's record). A seat
/// whose front here holds its gate closed is left to that front, whose probe and dated reset release gate and freeze
/// together.
fn sweep_listeners(listeners: &Mutex<BTreeMap<PathBuf, ListenerEntry>>, clock: &SharedClock, headroom: &Arc<dyn HeadroomProbe>) -> crate::freezer::Swept {
    let (homes, by_seat, held) = {
        let g = lock_unpoison(listeners);
        let mut homes: BTreeMap<PathBuf, (PathBuf, PathBuf, PathBuf)> = BTreeMap::new();
        let mut by_seat: BTreeMap<(PathBuf, String), FrontSpec> = BTreeMap::new();
        for e in g.values() {
            let global = e.spec.global_dir();
            homes.entry(global.clone()).or_insert_with(|| (e.spec.fleet_home.clone(), e.spec.state_root.clone(), e.spec.chat_dir.clone()));
            by_seat.entry((global, e.spec.seat.clone())).or_insert_with(|| e.spec.clone());
        }
        let held: BTreeSet<String> = g.values().filter(|e| e.front.is_closed()).map(|e| e.spec.seat.clone()).collect();
        (homes, by_seat, held)
    };
    let now = clock.now();
    let mut all = crate::freezer::Swept::default();
    for (global, (fleet_home, state_root, chat_dir)) in homes {
        let home_settings: BTreeMap<String, Value> = crate::duty::read_settings_map(&global).unwrap_or_default().into_iter().collect();
        let knobs = crate::freezer::Knobs::of(&global, &|k| home_settings.get(k).cloned());
        let probe = |seat: &str, since: f64| {
            let mut one = match by_seat.get(&(global.clone(), seat.to_owned())) {
                Some(own) => {
                    let mut s = own.clone();
                    let mut merged = home_settings.clone();
                    merged.extend(s.settings);
                    s.settings = merged;
                    s
                }
                None => FrontSpec { seat: seat.to_owned(), upstream_port: 0, port: 0, route: PathBuf::new(), fleet_home: fleet_home.clone(), state_root: state_root.clone(), chat_dir: chat_dir.clone(), settings: home_settings.clone(), release_root: None, max_wait_s: None, reprobe_s: None, follow_s: None, follow_settle_s: None, follow_spread_s: None },
            };
            one.seat = seat.to_owned();
            if one.reprobe_s() <= 0.0 { return HeadroomStatus::Unknown; }
            headroom.check(&one, since, now)
        };
        let got = crate::freezer::sweep(&knobs, &chat_dir, now, &held, &probe);
        all.thawed.extend(got.thawed.into_iter().map(|l| format!("{}: {l}", global.display())));
        all.failed.extend(got.failed.into_iter().map(|l| format!("{}: {l}", global.display())));
    }
    all
}

fn sweep_log(swept: &crate::freezer::Swept) {
    for line in &swept.thawed { eprintln!("wallfront: freeze sweep: {line}"); }
    for line in &swept.failed { eprintln!("wallfront: freeze sweep: not released: {line}"); }
}

fn read_spec_file(path: &Path) -> Result<FrontSpec, String> {
    let bytes = read_regular(path).map_err(|e| format!("read spec {}: {e}", path.display()))?;
    decode(&bytes).map_err(|e| format!("parse spec {}: {e}", path.display()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidatedSpec {
    pub path: PathBuf,
    pub seat: String,
    pub port: u16,
    pub upstream_port: u16,
    pub route: PathBuf,
    pub health_path: String,
    pub held: bool,
}

/// Fail-closed preflight validation of a set of `front.route.owner.json` spec paths without binding ports.
pub fn validate_specs(spec_paths: &[PathBuf]) -> Result<Vec<ValidatedSpec>, Vec<(PathBuf, String)>> {
    if spec_paths.is_empty() {
        return Err(vec![(PathBuf::new(), "no front.route.owner.json specs found".into())]);
    }
    let (mut ok, mut errs) = (Vec::with_capacity(spec_paths.len()), Vec::new());
    let (mut seen_ports, mut seen_routes) = (BTreeMap::<u16, PathBuf>::new(), BTreeMap::<PathBuf, PathBuf>::new());
    for path in spec_paths {
        let spec = match read_spec_file(path) {
            Ok(s) => s,
            Err(why) => { errs.push((path.clone(), why)); continue; }
        };
        let bad = if spec.seat.trim().is_empty() {
            Some("empty seat name".into())
        } else if spec.route.as_os_str().is_empty() {
            Some("empty route path".into())
        } else if spec.port == 0 || spec.upstream_port == 0 || spec.port == spec.upstream_port {
            Some(format!("invalid port pair {} -> {}", spec.port, spec.upstream_port))
        } else if let Some(prev) = seen_ports.get(&spec.port) {
            Some(format!("duplicate port {} (also in {})", spec.port, prev.display()))
        } else if let Some(prev) = seen_routes.get(&spec.route) {
            Some(format!("duplicate route {} (also in {})", spec.route.display(), prev.display()))
        } else {
            None
        };
        if let Some(why) = bad { errs.push((path.clone(), why)); continue; }
        let held = match saved_hold(&hold_path_for(&spec.route)) {
            Ok(h) => h.is_some(),
            Err(why) => { errs.push((path.clone(), why)); continue; }
        };
        seen_ports.insert(spec.port, path.clone());
        seen_routes.insert(spec.route.clone(), path.clone());
        let health_path = spec.health_path();
        ok.push(ValidatedSpec { path: path.clone(), seat: spec.seat, port: spec.port, upstream_port: spec.upstream_port, route: spec.route, health_path, held });
    }
    if errs.is_empty() { Ok(ok) } else { Err(errs) }
}

/// Discover `front.route.owner.json` files under `<seats_dir>/*/` and `<seats_dir>/*/instances/*/`.
pub fn discover_specs(seats_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(seats_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(format!("read seats dir {}: {e}", seats_dir.display())),
    };
    let is_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let is_file = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
    for dir in entries.flatten().map(|e| e.path()).filter(|p| is_dir(p)) {
        let top = dir.join(SPEC_FILENAME);
        if is_file(&top) { out.push(top); }
        if let Ok(insts) = fs::read_dir(dir.join("instances")) {
            out.extend(insts.flatten().map(|e| e.path()).filter(|p| is_dir(p)).map(|ip| ip.join(SPEC_FILENAME)).filter(|c| is_file(c)));
        }
    }
    out.sort();
    Ok(out)
}

// -------------------------------------------------------------------------------------------------
// CLI entry point (`fleetd wallfront [--check] (--spec PATH... | --seats-dir DIR) [--reload-s S]`).
// -------------------------------------------------------------------------------------------------

pub mod cli {
    use super::*;
    use fleetd_infra::signals::{ControlSignal, ControlSignals};

    const USAGE: &str = "usage: fleetd wallfront [--check] (--spec PATH... | --seats-dir DIR) [--reload-s SECONDS]";

    pub fn run(args: &[String], pager: Option<Arc<dyn LeadPager>>) -> i32 {
        let (mut out, mut err) = (io::stdout().lock(), io::stderr().lock());
        // Preflight and help never have authority to replace the process.
        if args.iter().any(|arg| matches!(arg.as_str(), "--check" | "--help" | "-h")) {
            return run_with_io(args, &mut out, &mut err, pager);
        }
        serve(args, &mut out, &mut err, pager, true)
    }

    pub fn run_with_io(args: &[String], out: &mut dyn Write, err: &mut dyn Write, pager: Option<Arc<dyn LeadPager>>) -> i32 {
        serve(args, out, err, pager, false)
    }

    // The spec can request a follow, never choose an executable. Reconstruct the installed
    // launch from the process itself; only the live link may redirect within this estate.
    fn follow_command(live: &str, args: &[String]) -> io::Result<std::process::Command> {
        use std::env;
        use std::os::unix::process::CommandExt;

        let here = env::current_dir()?;
        let exe = env::current_exe()?;
        let releases = here.parent().ok_or_else(|| io::Error::other("no releases directory"))?;
        let estate = releases.parent().ok_or_else(|| io::Error::other("no release estate"))?;
        let link = estate.join(release_estate::LIVE_LINK);
        let launcher = link.join("bin/fleetd");
        let full_sha = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if releases != estate.join(release_estate::RELEASES_DIR)
            || !here.file_name().and_then(|s| s.to_str()).is_some_and(full_sha)
            || exe != here.join("bin/fleetd") || exe.canonicalize()? != exe
        {
            return Err(io::Error::other("not running from an installed fleetd release"));
        }
        // Compare the original bytes too: process_args drops argv[0] and decodes lossily.
        use std::os::unix::ffi::OsStrExt;
        let mut expected = launcher.as_os_str().as_bytes().to_vec();
        expected.extend_from_slice(b"\0wallfront\0");
        for arg in args {
            expected.extend_from_slice(arg.as_bytes());
            expected.push(0);
        }
        let (argv, _) = fleetd_infra::fs::read_no_follow(Path::new("/proc/self/cmdline"), expected.len() as u64, false)?;
        if argv != expected {
            return Err(io::Error::other("not the installed live wallfront invocation"));
        }
        // After parsing, every serving option has one value. Check even superseded directories.
        let (options, rest) = args.as_chunks::<2>();
        if !rest.is_empty() || options.iter().any(|[flag, value]| flag != "--reload-s" && !Path::new(value).is_absolute()) {
            return Err(io::Error::other("relative wallfront path would change with the release"));
        }
        if !full_sha(live) || here == releases.join(live) {
            return Err(io::Error::other("follow requires a different full release SHA"));
        }
        let target = releases.join(live);
        let program = target.join("bin/fleetd");
        if program.canonicalize()? != program || !program.is_file() || link.canonicalize()? != target {
            return Err(io::Error::other("live release changed or fleetd escapes its release"));
        }
        // Pin the checked program, not the moving link. Keep argv[0] for the next flip.
        let mut cmd = std::process::Command::new(program);
        cmd.arg0(launcher).arg("wallfront").args(args).current_dir(target)
            .envs(fleetd_infra::alloc::own_words().iter().map(|(k, v)| (*k, v)))
            .env_remove("FLEET_RELEASE_ROOT");
        Ok(cmd)
    }

    fn serve(args: &[String], out: &mut dyn Write, err: &mut dyn Write, pager: Option<Arc<dyn LeadPager>>, installed_cli: bool) -> i32 {
        let (mut specs, mut seats_dir, mut reload_s, mut check_only, mut i) = (Vec::new(), None, 5.0f64, false, 0usize);
        while i < args.len() {
            match args[i].as_str() {
                "--check" => { check_only = true; i += 1; }
                "--spec" => if let Some(v) = args.get(i + 1) { specs.push(PathBuf::from(v)); i += 2; } else { let _ = writeln!(err, "wallfront: --spec requires a path\n{USAGE}"); return 2; }
                "--seats-dir" => if let Some(v) = args.get(i + 1) { seats_dir = Some(PathBuf::from(v)); i += 2; } else { let _ = writeln!(err, "wallfront: --seats-dir requires a path\n{USAGE}"); return 2; }
                "--reload-s" => if let Some(v) = args.get(i + 1).and_then(|s| s.parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0) { reload_s = v; i += 2; } else { let _ = writeln!(err, "wallfront: --reload-s requires a non-negative number\n{USAGE}"); return 2; }
                "-h" | "--help" => { let _ = writeln!(out, "{USAGE}"); return 0; }
                other => { let _ = writeln!(err, "wallfront: unknown argument {other:?}\n{USAGE}"); return 2; }
            }
        }
        if specs.is_empty() && seats_dir.is_none() { let _ = writeln!(err, "{USAGE}"); return 2; }
        let collect = |fixed: &[PathBuf], dir: &Option<PathBuf>| -> Vec<PathBuf> {
            let mut all = fixed.to_vec();
            if let Some(d) = dir { if let Ok(found) = discover_specs(d) { all.extend(found); } }
            all.sort(); all.dedup(); all
        };
        if check_only {
            return match validate_specs(&collect(&specs, &seats_dir)) {
                Ok(valid) if valid.is_empty() => {
                    let _ = writeln!(err, "wallfront: --check validated 0 specs; a check that checked nothing does not pass");
                    1
                }
                Ok(valid) => {
                    let doc = json!({ "ok": true, "count": valid.len(), "specs": valid });
                    if let Ok(mut bytes) = encode(&doc) { bytes.push(b'\n'); let _ = out.write_all(&bytes); let _ = out.flush(); }
                    0
                }
                Err(errs) => {
                    for (p, why) in errs { let _ = writeln!(err, "wallfront: {}: {why}", p.display()); }
                    1
                }
            };
        }
        let Ok(mut sigs) = ControlSignals::block_before_threads() else { let _ = writeln!(err, "wallfront: failed to block control signals"); return 1; };
        let mgr = Arc::new(WallfrontManager::native(pager));
        for (p, why) in &mgr.reload_specs(&collect(&specs, &seats_dir)).errors { let _ = writeln!(err, "wallfront: {}: {why}", p.display()); }
        mgr.tick_all();
        sweep_log(&mgr.sweep_freezes());
        let _ = writeln!(out, "wallfront: serving {} front(s)", mgr.health_all().len());
        let _ = out.flush();
        let stop_reload = Arc::new(AtomicBool::new(false));
        let reload_handle = (reload_s > 0.0).then(|| {
            let (m, s, fixed, dir) = (Arc::clone(&mgr), Arc::clone(&stop_reload), specs.clone(), seats_dir.clone());
            thread::spawn(move || {
                let (interval, mut slept) = (safe_duration_secs(reload_s, 0.25, MAX_DURATION_S), Duration::ZERO);
                while !s.load(Ordering::Acquire) {
                    let chunk = Duration::from_millis(50).min(interval.saturating_sub(slept));
                    thread::sleep(chunk); slept += chunk;
                    if slept >= interval && !s.load(Ordering::Acquire) { slept = Duration::ZERO; let _ = m.reload_specs(&collect(&fixed, &dir)); }
                }
            })
        });
        let follow = loop {
            let signal = match sigs.wait_timeout(Duration::from_millis(250)) {
                Ok(s) => s,
                Err(e) => { let _ = writeln!(err, "wallfront: signals: {e}; stopping"); break None; }
            };
            if matches!(signal, ControlSignal::Terminate) { break None; }
            if let Some(live) = mgr.follow_pending() { break Some(live); }
            if matches!(signal, ControlSignal::Reload) {
                for (p, why) in &mgr.reload_specs(&collect(&specs, &seats_dir)).errors { let _ = writeln!(err, "wallfront: reload {}: {why}", p.display()); }
                mgr.tick_all();
            }
        };
        stop_reload.store(true, Ordering::Release);
        mgr.shutdown();
        if let Some(h) = reload_handle { let _ = h.join(); }
        let Some(live) = follow else { return 0; };
        // A planned follow must not spend the unit's crash backoff. No sockets cross exec.
        let next = installed_cli.then(|| follow_command(&live, args));
        // A stop may have arrived while joining workers. Ignore queued reloads on the way out.
        loop {
            match sigs.wait_timeout(Duration::ZERO) {
                Ok(ControlSignal::Terminate) => return 0,
                Ok(ControlSignal::Reload) => continue,
                Ok(ControlSignal::Timeout) => break,
                Err(e) => { let _ = writeln!(err, "wallfront: signals: {e}; stopping"); return 0; }
            }
        }
        if let Some(command) = next {
            use std::os::unix::process::CommandExt;
            let why = match command {
                Ok(mut cmd) => {
                    let _ = writeln!(err, "wallfront: following release {} in place", live.chars().take(12).collect::<String>());
                    cmd.exec()
                }
                Err(e) => e,
            };
            let _ = writeln!(err, "wallfront: cannot exec live release: {why}");
        }
        let _ = writeln!(err, "wall-hold front: release {} is live; exiting {} for the manager to restart it there",
            live.chars().take(12).collect::<String>(), FOLLOW_EXIT);
        FOLLOW_EXIT
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn forward_upstream_and_spec_timeout_guard_huge_and_non_finite_floats() {
        let req = HttpRequest {
            method: "GET".to_owned(),
            target: "/health".to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        for bad in [-1.0, f64::NAN, f64::INFINITY, 1e30] {
            let res = forward_upstream(0, bad, &req);
            assert!(res.is_err(), "expected io error (not panic) for timeout_s={bad}");
        }

        let settings = BTreeMap::new();
        let spec = FrontSpec {
            seat: "seat-a".to_owned(),
            upstream_port: 0,
            port: 0,
            route: PathBuf::from("/tmp/route.json"),
            fleet_home: PathBuf::from("/tmp/fleet"),
            state_root: PathBuf::from("/tmp/fleet/_global/.state"),
            chat_dir: PathBuf::from("/tmp/fleet/_global/.state/chat"),
            settings,
            release_root: None,
            max_wait_s: None,
            reprobe_s: None,
            follow_s: None,
            follow_settle_s: None,
            follow_spread_s: None,
        };
        let timeout_s = spec.upstream_timeout_s();
        assert!(Duration::try_from_secs_f64(timeout_s).is_ok(), "upstream_timeout_s must fit Duration: {timeout_s}");
    }

    // danger: release: closing an apparently idle relay resets a request queued during the release check
    #[test]
    fn follow_preserves_a_request_queued_after_an_empty_accept() {
        let idle = Mutex::new(Some(TcpListener::bind(("127.0.0.1", 0)).unwrap()));
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.write_all(b"POST").unwrap();
        let queued = Mutex::new(Some(listener));
        let exited = Mutex::new(None);
        let mut sockets = [lock_unpoison(&idle), lock_unpoison(&queued), lock_unpoison(&exited)];
        assert!(!close_if_quiet(&mut sockets));
        assert!(sockets[0].is_some(), "the idle sibling must stay open too");
        let (mut accepted, _) = sockets[1].as_ref().unwrap().accept().unwrap();
        let mut body = [0; 4];
        accepted.read_exact(&mut body).unwrap();
        assert_eq!(&body, b"POST");
        drop(accepted);
        assert!(close_if_quiet(&mut sockets));
        assert!(sockets.iter().all(|socket| socket.is_none()));
    }

    struct EintrOnceReader {
        interrupted: bool,
        rest: &'static [u8],
        pos: usize,
    }

    impl EintrOnceReader {
        fn new(rest: &'static [u8]) -> Self {
            Self { interrupted: false, rest, pos: 0 }
        }
    }

    impl Read for EintrOnceReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.interrupted {
                self.interrupted = true;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let avail = &self.rest[self.pos..];
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    struct ChunkStepReader {
        step: usize,
    }

    impl Read for ChunkStepReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let chunk: &[u8] = match self.step {
                0 => { self.step = 1; b"5\r\n" }
                1 => { self.step = 2; return Err(io::Error::from(io::ErrorKind::Interrupted)); }
                2 => { self.step = 3; b"hello" }
                3 => { self.step = 4; b"\r\n0\r\n" }
                _ => return Ok(0),
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            Ok(n)
        }
    }

    #[test]
    fn read_line_bounded_retries_eintr() {
        let mut reader = BufReader::new(EintrOnceReader::new(b"HTTP/1.1 200 OK\r\n"));
        let line = read_line_bounded(&mut reader, 1024).expect("read_line_bounded must retry EINTR");
        assert_eq!(line, "HTTP/1.1 200 OK\r\n");
    }

    #[test]
    fn stream_chunked_to_client_retries_eintr() {
        let mut reader = BufReader::with_capacity(3, ChunkStepReader { step: 0 });
        let mut out = Vec::new();
        stream_chunked_to_client(&mut reader, &mut out).expect("chunked relay must retry EINTR");
        assert_eq!(out, b"hello");
    }

    #[test]
    fn relay_body_retries_eintr() {
        let mut reader = EintrOnceReader::new(b"payload");
        let mut out = Vec::new();
        relay_body(&mut reader, &mut out, Some(7)).expect("body relay must retry EINTR");
        assert_eq!(out, b"payload");
    }

    #[test]
    fn audit12_upstream_headers_exceeding_max_header_bytes_are_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local_addr").port();
        let srv = thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let mut req_reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut line = String::new();
            loop {
                line.clear();
                match req_reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) if line == "\r\n" || line == "\n" => break,
                    Ok(_) => {}
                }
            }
            if stream.write_all(b"HTTP/1.1 200 OK\r\n").is_err() { return; }
            let pad = "a".repeat(4000);
            for i in 0..20 {
                let hdr = format!("X-Pad-{i:02}: {pad}\r\n");
                if stream.write_all(hdr.as_bytes()).is_err() { return; }
            }
            let _ = stream.write_all(b"Content-Length: 0\r\n\r\n");
            let _ = stream.flush();
        });
        let req = HttpRequest {
            method: "GET".to_owned(),
            target: "/v1/messages".to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        let res = forward_upstream(port, 2.0, &req);
        let err = match res {
            Ok(_) => {
                let _ = srv.join();
                panic!("upstream response headers exceeding MAX_HEADER_BYTES ({MAX_HEADER_BYTES}) must be rejected, got Ok");
            }
            Err(err) => err,
        };
        let _ = srv.join();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "expected InvalidData for oversized upstream headers, got: {err}");
    }

    #[test]
    fn audit12_chunked_trailers_exceeding_max_header_bytes_are_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let srv = thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            if stream.write_all(b"5\r\nhello\r\n0\r\n").is_err() { return; }
            let pad = "t".repeat(4000);
            for i in 0..20 {
                let trailer = format!("X-Trailer-{i:02}: {pad}\r\n");
                if stream.write_all(trailer.as_bytes()).is_err() { return; }
            }
            let _ = stream.write_all(b"\r\n");
            let _ = stream.flush();
        });
        let stream = TcpStream::connect(addr).expect("connect loopback");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut reader = BufReader::new(stream);
        let res = read_chunked_into_vec(&mut reader, 4096);
        drop(reader);
        let _ = srv.join();
        let err = res.expect_err("chunked trailers exceeding MAX_HEADER_BYTES must be rejected, got Ok");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "expected InvalidData for oversized chunked trailers, got: {err}");
    }

    const DECLARED: usize = 256 * 1024 * 1024;
    const HEAP_BOUND: u64 = 64 * 1024 * 1024;

    /// Whether this is the child process that runs only the test `name`: its parent runs that child here and fails with it.
    fn alone(name: &str) -> bool {
        const CHILD: &str = "FLEET_TEST_WALLFRONT_HEAP_ALONE";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let test = format!("{}::{name}", module_path!().split_once("::").expect("a module of the crate").1);
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .expect("the child test runs");
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && said.contains("1 passed"), "{test} alone: {said}");
        false
    }

    fn heap_bytes() -> u64 {
        fleetd_infra::heap::mallinfo().map(|m| m.in_use + m.mmap).unwrap_or(0)
    }

    /// Runs `f` on a thread while looking at the process heap; returns f's result and the peak heap delta. The look
    /// waits the event itself (`rust/testsupport/wait.rs` `until`, one look every 2 ms), never a wall-clock guess of how
    /// long the read needs (checks/wallclock.go).
    fn heap_peak_while<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> (R, u64) {
        let base = heap_bytes();
        let handle = thread::spawn(f);
        let mut peak = base;
        crate::testwait::until("the read thread ends", || {
            peak = peak.max(heap_bytes());
            handle.is_finished()
        });
        (handle.join().expect("read thread panicked"), peak.saturating_sub(base))
    }

    /// A peer that writes `head`, then holds the connection open without a body until the client goes
    /// away — the read under test blocks on its socket timeout with the declared length already in
    /// hand, which is exactly the window an up-front allocation would sit in.
    fn held_stream(head: Vec<u8>) -> (BufReader<TcpStream>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let writer = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                if s.write_all(&head).is_ok() {
                    let _ = s.flush();
                    let mut sink = [0u8; 1];
                    let _ = s.read(&mut sink);   // returns when the client closes, or the timeout
                }
            }
        });
        let client = TcpStream::connect(addr).expect("connect loopback");
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        (BufReader::new(client), writer)
    }

    #[test]
    fn bounded_body_client_request_allocates_only_arrivals() {
        if !alone("bounded_body_client_request_allocates_only_arrivals") { return; }
        let head = format!("POST /v1 HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {DECLARED}\r\n\r\n").into_bytes();
        let (mut reader, writer) = held_stream(head);
        let (err, peak) = heap_peak_while(move || {
            read_client_request(&mut reader, DECLARED).expect_err("a peer that never sends the body must fail")
        });
        let _ = writer.join();
        assert!(matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof),
            "expected a read-side failure, got {err}");
        assert!(peak < HEAP_BOUND, "a {DECLARED}-byte declared body with none delivered took the heap up {peak} bytes");
    }

    #[test]
    fn bounded_body_upstream_allocates_only_arrivals() {
        if !alone("bounded_body_upstream_allocates_only_arrivals") { return; }
        let (mut reader, writer) = held_stream(Vec::new());
        let (err, peak) = heap_peak_while(move || {
            read_upstream_body(&mut reader, false, Some(DECLARED as u64), DECLARED)
                .expect_err("a peer that never sends the body must fail")
        });
        let _ = writer.join();
        assert!(matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof),
            "expected a read-side failure, got {err}");
        assert!(peak < HEAP_BOUND, "a {DECLARED}-byte upstream body with none delivered took the heap up {peak} bytes");
    }

    #[test]
    fn bounded_body_chunked_allocates_only_arrivals() {
        if !alone("bounded_body_chunked_allocates_only_arrivals") { return; }
        let head = b"10000000\r\n".to_vec();   // one 256 MiB chunk, the limit allows it exactly
        let (mut reader, writer) = held_stream(head);
        let (err, peak) = heap_peak_while(move || {
            read_chunked_into_vec(&mut reader, DECLARED).expect_err("a peer that never sends the chunk must fail")
        });
        let _ = writer.join();
        assert!(matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof),
            "expected a read-side failure, got {err}");
        assert!(peak < HEAP_BOUND, "a 256 MiB declared chunk with none delivered took the heap up {peak} bytes");
    }

    #[test]
    fn seat_family_candidates_derives_agy_quota_group_from_running_model() {
        let opus = serde_json::json!({"family": "gemini-agy", "model": "claude-opus-5-5-medium"})
            .as_object()
            .unwrap()
            .clone();
        let (_, agy) = seat_family_candidates(&|_| None, &opus);
        assert_eq!(agy.as_deref(), Some("claude and gpt models"));

        let neon = serde_json::json!({"family": "gemini-agy", "model": "gemini-4-neon-high"})
            .as_object()
            .unwrap()
            .clone();
        let (_, agy) = seat_family_candidates(&|_| None, &neon);
        assert_eq!(agy.as_deref(), Some("gemini models"));

        let claude = serde_json::json!({"family": "claude", "model": "claude-opus-4-6"})
            .as_object()
            .unwrap()
            .clone();
        let (_, agy) = seat_family_candidates(&|_| None, &claude);
        assert_eq!(agy, None);
    }

    /// The estate under `dir`: `releases/stale`, the release this front runs from, and the door's `live` link pointing at `target`, named relative to the estate.
    fn drift_estate(dir: &Path, target: &str, staged: bool) -> (PathBuf, PathBuf) {
        let here = if staged { dir.join(release_estate::RELEASES_DIR).join("stale") } else { dir.join("build") };
        fs::create_dir_all(&here).unwrap();
        let t = dir.join(target);
        if target.ends_with('/') { fs::create_dir_all(&t).unwrap(); } else { fs::write(&t, b"not a release").unwrap(); }
        std::os::unix::fs::symlink(target, dir.join(release_estate::LIVE_LINK)).unwrap();
        (dir.to_path_buf(), here)
    }

    #[test]
    fn drift_names_a_release_only_when_both_sides_stand_in_releases() {
        // (label, whether the estate is staged, what `live` resolves to, the answer drift owes). The first case sits
        // where the fault would be: a door-staged estate where drift owes a NAME, so `None` from the code cannot pass.
        let cases = [
            ("the door staged a newer release", true, "releases/fresh/", Some("fresh")),
            ("this front is the live release", true, "releases/stale/", None),
            ("live is a plain file", true, "plain", None),
            ("estate holds no releases", false, "plain", None),
        ];
        for (label, staged, target, want) in cases {
            let dir = std::env::temp_dir().join(format!("wallfront-drift-{}-{}", label.replace(' ', "-"), std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let (estate, here) = drift_estate(&dir, target, staged);
            assert_eq!(drift(&estate, &here).as_deref(), want, "{label}");
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
