//! THE REQUEST PATH SPAWNS NOTHING: one bounded no-follow file read, parsed once per written
//! `(path, mtime, len)`. A missing, corrupt, or stale reading is never reported as 0.

use crate::http::HttpResponse;
use crate::settings::ConsoleSettings;
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

pub const DATA_PATH: &str = "/node-history/box-kpis.json";
const DATA_FILE: &str = "box-kpis.json";
const SCHEMA: &str = "box-kpis/1";
pub(crate) const DEFAULT_STALE_S: f64 = 300.0;
pub(crate) const CLIMB_STALE_3H_S: f64 = 3.0 * 3600.0;
pub(crate) const CLIMB_STALE_3D_S: f64 = 3.0 * 86_400.0;
const MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Where the document is read from, under `console.node_history_dir`.
pub(crate) fn data_path(settings: &ConsoleSettings) -> PathBuf {
    crate::node_history::dir(settings).join(DATA_FILE)
}

fn read_bytes(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    match read_no_follow(path, cap, false) {
        Ok((_, true)) => Err(format!("{}: over the {cap}-byte bound", path.display())),
        Ok((bytes, false)) => Ok(bytes),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Serve `/node-history/box-kpis.json` as written (gated by `signed_in` in `crate::http`);
/// `None` for any other path.
pub(crate) fn serve(path: &str, settings: &ConsoleSettings, head_only: bool) -> Option<HttpResponse> {
    if path != DATA_PATH {
        return None;
    }
    let cap = (settings.node_history_max_bytes as u64).min(MAX_BYTES).max(65_536);
    let respond = |status, body: Vec<u8>| HttpResponse {
        status,
        content_type: "application/json".into(),
        body,
        extra_headers: String::new(),
        head_only,
    };
    Some(match read_bytes(&data_path(settings), cap) {
        Ok(b) => respond(200, b),
        Err(why) => respond(503, serde_json::json!({"state": "UNKNOWN", "why": why}).to_string().into_bytes()),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LoadErr {
    Missing,
    Unreadable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Tone {
    Green,
    Amber,
    Red,
    Neutral,
}

impl Tone {
    pub(crate) fn from_str_opt(s: Option<&str>) -> Self {
        match s.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("green" | "ok" | "good") => Self::Green,
            Some("amber" | "warn" | "yellow") => Self::Amber,
            Some("red" | "bad") => Self::Red,
            _ => Self::Neutral,
        }
    }

    pub(crate) fn class(self) -> &'static str {
        match self {
            Self::Green => "tone-green",
            Self::Amber => "tone-amber",
            Self::Red => "tone-red",
            Self::Neutral => "tone-neutral",
        }
    }
}

fn finite(v: f64) -> Option<f64> { v.is_finite().then_some(v) }

fn val_f64(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok()).and_then(finite)
}

fn parse_day_utc_end(s: &str) -> Option<f64> {
    let mut parts = s.trim().split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // End of that UTC calendar day, so a complete yesterday is not flagged stale prematurely.
    Some((fleetd_infra::time::days_from_civil(y, m, d) + 1) as f64 * 86_400.0)
}

fn parse_ts_str(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Ok(n) = s.parse::<f64>() {
        return finite(n);
    }
    if let Some(ts) = UtcTimestamp::parse_rfc3339(s) {
        return finite(ts.as_unix_f64());
    }
    parse_day_utc_end(s)
}

fn de_opt_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let v = Option::<Value>::deserialize(d)?;
    Ok(v.as_ref().and_then(val_f64))
}

fn de_opt_ts<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let Some(v) = Option::<Value>::deserialize(d)? else { return Ok(None) };
    if let Some(n) = v.as_f64().and_then(finite) {
        return Ok(Some(n));
    }
    Ok(v.as_str().and_then(parse_ts_str))
}

fn de_opt_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let Some(v) = Option::<Value>::deserialize(d)? else { return Ok(None) };
    if let Some(n) = v.as_u64() {
        return Ok(Some(n));
    }
    if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
        return Ok(Some(f.round() as u64));
    }
    Ok(None)
}

fn de_spark<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Option<f64>>, D::Error> {
    let Some(arr) = Option::<Vec<Value>>::deserialize(d)? else { return Ok(Vec::new()) };
    Ok(arr.into_iter().map(|item| {
        if item.is_null() { return None; }
        if let Some(n) = val_f64(&item) { return Some(n); }
        let obj = item.as_object()?;
        for k in ["v", "value", "pct", "value_pct", "p50_s", "gb_per_land", "y"] {
            if let Some(n) = obj.get(k).and_then(val_f64) {
                return Some(n);
            }
        }
        None
    }).collect())
}

fn de_string_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let Some(v) = Option::<Value>::deserialize(d)? else { return Ok(Vec::new()) };
    match v {
        Value::Array(items) => Ok(items.into_iter().filter_map(|i| i.as_str().map(str::to_owned)).collect()),
        Value::String(s) if !s.trim().is_empty() => Ok(vec![s]),
        _ => Ok(Vec::new()),
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct BusyNowKpi {
    #[serde(alias = "value", alias = "pct", alias = "busy_pct", deserialize_with = "de_opt_f64")]
    pub value_pct: Option<f64>,
    #[serde(alias = "busy_threads", deserialize_with = "de_opt_f64")]
    pub used_threads: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub total_threads: Option<f64>,
    #[serde(alias = "yesterday", deserialize_with = "de_opt_f64")]
    pub yesterday_pct: Option<f64>,
    #[serde(alias = "delta", alias = "delta_vs_yesterday", deserialize_with = "de_opt_f64")]
    pub delta_pct: Option<f64>,
    #[serde(alias = "goal", deserialize_with = "de_opt_f64")]
    pub goal_pct: Option<f64>,
    #[serde(alias = "spark7d", alias = "series_7d", alias = "trend_7d", deserialize_with = "de_spark")]
    pub spark_7d: Vec<Option<f64>>,
    #[serde(deserialize_with = "de_opt_ts")]
    pub read_at: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub stale_s: Option<f64>,
    pub status: Option<String>,
    pub better: Option<String>,
    pub why: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct IdleWhileWaitedKpi {
    #[serde(alias = "value", alias = "pct", deserialize_with = "de_opt_f64")]
    pub value_pct: Option<f64>,
    #[serde(deserialize_with = "de_opt_ts")]
    pub at: Option<f64>,
    #[serde(alias = "yesterday", deserialize_with = "de_opt_f64")]
    pub yesterday_pct: Option<f64>,
    #[serde(alias = "delta", alias = "delta_vs_yesterday", deserialize_with = "de_opt_f64")]
    pub delta_pct: Option<f64>,
    #[serde(alias = "goal", deserialize_with = "de_opt_f64")]
    pub goal_pct: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub red_at: Option<f64>,
    #[serde(alias = "spark7d", alias = "series_7d", alias = "trend_7d", deserialize_with = "de_spark")]
    pub spark_7d: Vec<Option<f64>>,
    pub status: Option<String>,
    pub better: Option<String>,
    pub why: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Wait1hKpi {
    #[serde(alias = "p50", deserialize_with = "de_opt_f64")]
    pub p50_s: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub value: Option<f64>,
    #[serde(alias = "p90", deserialize_with = "de_opt_f64")]
    pub p90_s: Option<f64>,
    #[serde(alias = "yesterday", alias = "yesterday_p50", deserialize_with = "de_opt_f64")]
    pub yesterday_p50_s: Option<f64>,
    #[serde(alias = "delta", alias = "delta_s", alias = "delta_vs_yesterday", deserialize_with = "de_opt_f64")]
    pub delta_p50_s: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub goal_p50_s: Option<f64>,
    #[serde(alias = "goal_s", deserialize_with = "de_opt_f64")]
    pub goal: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub goal_p90_s: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub red_p90_s: Option<f64>,
    #[serde(deserialize_with = "de_opt_u64")]
    pub queued_now: Option<u64>,
    #[serde(alias = "spark7d", alias = "series_7d", alias = "trend_7d", deserialize_with = "de_spark")]
    pub spark_7d: Vec<Option<f64>>,
    #[serde(deserialize_with = "de_spark")]
    pub spark_p50_7d: Vec<Option<f64>>,
    pub status: Option<String>,
    pub better: Option<String>,
    pub why: Option<String>,
}

impl Wait1hKpi {
    pub(crate) fn p50(&self) -> Option<f64> { self.p50_s.or(self.value) }
    pub(crate) fn goal_p50(&self) -> Option<f64> { self.goal_p50_s.or(self.goal) }
    pub(crate) fn spark(&self) -> &[Option<f64>] {
        if !self.spark_p50_7d.is_empty() { &self.spark_p50_7d } else { &self.spark_7d }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CoreHoursKpi {
    #[serde(alias = "core_hours", alias = "ch_per_land", deserialize_with = "de_opt_f64")]
    pub value: Option<f64>,
    #[serde(deserialize_with = "de_opt_ts")]
    pub at: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub yesterday: Option<f64>,
    #[serde(alias = "delta_vs_yesterday", deserialize_with = "de_opt_f64")]
    pub delta: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub goal: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub red_at: Option<f64>,
    #[serde(alias = "spark7d", alias = "series_7d", alias = "trend_7d", deserialize_with = "de_spark")]
    pub spark_7d: Vec<Option<f64>>,
    pub status: Option<String>,
    pub better: Option<String>,
    pub why: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WorstDriveRef {
    pub host: Option<String>,
    #[serde(alias = "device", alias = "drive")]
    pub dev: Option<String>,
    #[serde(alias = "days", deserialize_with = "de_opt_f64")]
    pub days_left: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct DriveWearKpi {
    #[serde(alias = "written_gb_per_land", deserialize_with = "de_opt_f64")]
    pub gb_per_land: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub value: Option<f64>,
    #[serde(deserialize_with = "de_opt_ts")]
    pub at: Option<f64>,
    pub latest_day: Option<String>,
    pub pending_day: Option<String>,
    #[serde(deserialize_with = "de_string_vec")]
    pub pending_missing: Vec<String>,
    #[serde(alias = "min_days", alias = "worst_drive_days", alias = "min_days_left", deserialize_with = "de_opt_f64")]
    pub worst_days_left: Option<f64>,
    #[serde(alias = "worst_drive_host")]
    pub worst_host: Option<String>,
    #[serde(alias = "worst_drive_dev")]
    pub worst_dev: Option<String>,
    pub worst_drive: Option<WorstDriveRef>,
    #[serde(alias = "yesterday", deserialize_with = "de_opt_f64")]
    pub yesterday_gb_per_land: Option<f64>,
    #[serde(alias = "delta", alias = "delta_vs_yesterday", deserialize_with = "de_opt_f64")]
    pub delta_gb_per_land: Option<f64>,
    #[serde(alias = "goal", deserialize_with = "de_opt_f64")]
    pub goal_gb_per_land: Option<f64>,
    #[serde(alias = "goal_days", alias = "warn_days", alias = "min_days_goal", deserialize_with = "de_opt_f64")]
    pub goal_days_left: Option<f64>,
    #[serde(alias = "spark7d", alias = "series_7d", alias = "trend_7d", deserialize_with = "de_spark")]
    pub spark_7d: Vec<Option<f64>>,
    pub status: Option<String>,
    pub better: Option<String>,
    pub why: Option<String>,
}

impl DriveWearKpi {
    pub(crate) fn gb(&self) -> Option<f64> { self.gb_per_land.or(self.value) }
    pub(crate) fn worst_days(&self) -> Option<f64> {
        self.worst_days_left.or_else(|| self.worst_drive.as_ref()?.days_left)
    }
    pub(crate) fn worst_label(&self) -> Option<String> {
        let host = self.worst_host.as_deref().or_else(|| self.worst_drive.as_ref()?.host.as_deref());
        let dev = self.worst_dev.as_deref().or_else(|| self.worst_drive.as_ref()?.dev.as_deref());
        match (host, dev) {
            (Some(h), Some(d)) if !h.is_empty() && !d.is_empty() => Some(format!("{h} {d}")),
            (Some(h), _) if !h.is_empty() => Some(h.to_owned()),
            (_, Some(d)) if !d.is_empty() => Some(d.to_owned()),
            _ => None,
        }
    }
    /// Reading timestamp for 3-day staleness check (`at`, else end of `latest_day`).
    pub(crate) fn reading_at(&self) -> Option<f64> {
        self.at.or_else(|| self.latest_day.as_deref().and_then(parse_day_utc_end))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Kpis {
    pub busy_now: BusyNowKpi,
    pub idle_while_waited: IdleWhileWaitedKpi,
    pub wait_1h: Wait1hKpi,
    pub core_hours_per_land: CoreHoursKpi,
    pub drive_wear: DriveWearKpi,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct BoxDetail {
    #[serde(alias = "reserved_threads", deserialize_with = "de_opt_f64")]
    pub reserved_cores: Option<f64>,
    #[serde(alias = "admitted_threads", deserialize_with = "de_opt_f64")]
    pub admitted_cores: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub free_cores: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub fab_used_cores: Option<f64>,
    #[serde(alias = "running_jobs", deserialize_with = "de_opt_u64")]
    pub jobs: Option<u64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub load_1m: Option<f64>,
    #[serde(alias = "cpu_pressure_pct", deserialize_with = "de_opt_f64")]
    pub psi_cpu: Option<f64>,
    #[serde(alias = "io_pressure_pct", deserialize_with = "de_opt_f64")]
    pub psi_io: Option<f64>,
    #[serde(alias = "mem_pressure_pct", deserialize_with = "de_opt_f64")]
    pub psi_mem: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub ram_free_gb: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub ram_total_gb: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub mem_room_gb: Option<f64>,
    pub stalled: Option<Value>,
    pub holds: Vec<Value>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub temp_c: Option<f64>,
}

/// One box entry in `box-kpis/1`: accepts both flat live fields (`reserved_threads`, `cpu_pressure_pct`,
/// `running_jobs`, `load_1m`, `temp_c`, `mem_room_gb`) and nested `detail.{...}`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct BoxEntry {
    pub host: String,
    pub state: String,
    #[serde(deserialize_with = "de_opt_f64")]
    pub threads: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub busy_pct: Option<f64>,
    pub busy_source: Option<String>,
    #[serde(deserialize_with = "de_opt_ts")]
    pub read_at: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub stale_s: Option<f64>,
    pub holds_back: Option<String>,
    pub holds_back_why: Option<String>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub reserved_threads: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub admitted_threads: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub cpu_pressure_pct: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub io_pressure_pct: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub mem_pressure_pct: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub mem_room_gb: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub load_1m: Option<f64>,
    #[serde(deserialize_with = "de_opt_f64")]
    pub temp_c: Option<f64>,
    #[serde(deserialize_with = "de_opt_u64")]
    pub running_jobs: Option<u64>,
    pub detail: BoxDetail,
}

impl BoxEntry {
    /// Merged detail combining flat top-level `box-kpis/1` fields with any nested `detail` fields.
    pub(crate) fn merged_detail(&self) -> BoxDetail {
        let d = &self.detail;
        BoxDetail {
            reserved_cores: self.reserved_threads.or(d.reserved_cores),
            admitted_cores: self.admitted_threads.or(d.admitted_cores),
            free_cores: d.free_cores,
            fab_used_cores: d.fab_used_cores,
            jobs: self.running_jobs.or(d.jobs),
            load_1m: self.load_1m.or(d.load_1m),
            psi_cpu: self.cpu_pressure_pct.or(d.psi_cpu),
            psi_io: self.io_pressure_pct.or(d.psi_io),
            psi_mem: self.mem_pressure_pct.or(d.psi_mem),
            ram_free_gb: d.ram_free_gb,
            ram_total_gb: d.ram_total_gb,
            mem_room_gb: self.mem_room_gb.or(d.mem_room_gb),
            stalled: d.stalled.clone(),
            holds: d.holds.clone(),
            temp_c: self.temp_c.or(d.temp_c),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct RawBoxKpis {
    schema: String,
    #[serde(default, alias = "generated", alias = "at", deserialize_with = "de_opt_ts")]
    generated_at: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_ts")]
    generated_iso: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    stale_after_s: Option<f64>,
    #[serde(default)]
    kpis: Option<Kpis>,
    #[serde(default)]
    busy_now: Option<BusyNowKpi>,
    #[serde(default)]
    idle_while_waited: Option<IdleWhileWaitedKpi>,
    #[serde(default)]
    wait_1h: Option<Wait1hKpi>,
    #[serde(default)]
    core_hours_per_land: Option<CoreHoursKpi>,
    #[serde(default)]
    drive_wear: Option<DriveWearKpi>,
    #[serde(default)]
    boxes: Vec<BoxEntry>,
}

#[derive(Clone, Debug)]
pub(crate) struct BoxKpis {
    pub generated_at: f64,
    pub stale_after_s: f64,
    pub kpis: Kpis,
    pub boxes: Vec<BoxEntry>,
}

impl BoxKpis {
    /// Age of the whole document in seconds, clamped to >= 0.
    pub(crate) fn age_s(&self, now: f64) -> f64 { (now - self.generated_at).max(0.0) }

    /// What a reader without a session gets: names, states and numbers, no words the document
    /// or a box wrote (the rule of `crate::signed`; this file is not part of the page's data).
    pub(crate) fn unsigned(&self) -> Self {
        fn word(s: &mut Option<String>) { if s.as_deref().is_some_and(crate::signed::is_text) { *s = None; } }
        let mut doc = self.clone();
        let k = &mut doc.kpis;
        for why in [&mut k.busy_now.why, &mut k.idle_while_waited.why, &mut k.wait_1h.why, &mut k.core_hours_per_land.why, &mut k.drive_wear.why] {
            *why = None;
        }
        let w = &mut k.drive_wear;
        for s in [&mut w.latest_day, &mut w.pending_day, &mut w.worst_host, &mut w.worst_dev] { word(s); }
        if let Some(d) = &mut w.worst_drive { word(&mut d.host); word(&mut d.dev); }
        for b in &mut doc.boxes {
            b.holds_back_why = None;
            word(&mut b.busy_source);
            if b.holds_back.as_deref().is_some_and(|s| s.starts_with("not read")) { b.holds_back = Some("not read".into()); }
            b.detail.stalled = b.detail.stalled.take().filter(|v| match v {
                Value::String(s) => !crate::signed::is_text(s),
                Value::Array(a) => !a.iter().filter_map(Value::as_str).any(crate::signed::is_text),
                _ => true,
            });
        }
        doc
    }

    /// Whether the whole document has outlived its staleness threshold.
    pub(crate) fn is_stale(&self, now: f64) -> bool { self.age_s(now) > self.stale_after_s }
}

fn parse(bytes: &[u8]) -> Result<BoxKpis, String> {
    let raw: RawBoxKpis = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if raw.schema != SCHEMA {
        return Err(format!("schema is {}, not {SCHEMA}", raw.schema));
    }
    let generated_at = raw.generated_at.or(raw.generated_iso).ok_or_else(|| "missing generated".to_owned())?;
    let stale_after_s = raw.stale_after_s.filter(|s| *s > 0.0).unwrap_or(DEFAULT_STALE_S);
    let mut kpis = raw.kpis.unwrap_or_default();
    if let Some(k) = raw.busy_now { kpis.busy_now = k; }
    if let Some(k) = raw.idle_while_waited { kpis.idle_while_waited = k; }
    if let Some(k) = raw.wait_1h { kpis.wait_1h = k; }
    if let Some(k) = raw.core_hours_per_land { kpis.core_hours_per_land = k; }
    if let Some(k) = raw.drive_wear { kpis.drive_wear = k; }
    Ok(BoxKpis { generated_at, stale_after_s, kpis, boxes: raw.boxes })
}

type Held = (PathBuf, SystemTime, u64, Result<Arc<BoxKpis>, LoadErr>);
static HELD: Mutex<Option<Held>> = Mutex::new(None);

/// Load `box-kpis.json` once per `(path, mtime, len)`, spawning nothing on the request path.
pub(crate) fn load(settings: &ConsoleSettings) -> Result<Arc<BoxKpis>, LoadErr> {
    let path = data_path(settings);
    let meta = std::fs::symlink_metadata(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => LoadErr::Missing,
        _ => LoadErr::Unreadable,
    })?;
    let (at, len) = (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len());
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((p, t, n, doc)) = held.as_ref() {
        if *p == path && *t == at && *n == len {
            return doc.clone();
        }
    }
    let cap = (settings.node_history_max_bytes as u64).min(MAX_BYTES).max(65_536);
    let doc = read_bytes(&path, cap)
        .and_then(|bytes| parse(&bytes))
        .map(Arc::new)
        .map_err(|_| LoadErr::Unreadable);
    *held = Some((path, at, len, doc.clone()));
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-box-kpis-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn settings(dir: &Path) -> ConsoleSettings {
        ConsoleSettings { node_history_dir: dir.to_string_lossy().into_owned(), ..Default::default() }
    }

    #[test]
    fn parses_live_flat_and_nested_box_kpis_documents() {
        let d = scratch("parse");
        let s = settings(&d);
        assert_eq!(load(&s).unwrap_err(), LoadErr::Missing);

        std::fs::write(d.join(DATA_FILE), "{").unwrap();
        assert_eq!(load(&s).unwrap_err(), LoadErr::Unreadable);

        std::fs::write(d.join(DATA_FILE), json!({"schema": "other/1", "generated": 100.0}).to_string()).unwrap();
        assert_eq!(load(&s).unwrap_err(), LoadErr::Unreadable);

        let live_flat = json!({
            "schema": "box-kpis/1", "generated": 1_798_600_000.0, "generated_iso": "2026-12-30T11:20:00Z", "errors": [],
            "busy_now": {"value": 74.5, "unit": "%", "goal": null, "status": "ok", "busy_threads": 218.0, "total_threads": 292.0, "yesterday": 70.0, "delta": 4.5, "arrow": "up", "spark_7d": [60.0, null, 74.5]},
            "idle_while_waited": {"value": 12.0, "unit": "%", "goal": 5.0, "red_at": 20.0, "status": "amber", "spark_7d": [10.0, 12.0]},
            "wait_1h": {"value": 14.0, "p50_s": 14.0, "p90_s": 90.0, "goal": 30.0, "goal_p50_s": 30.0, "goal_p90_s": 180.0, "red_p90_s": 600.0, "status": "green", "spark_7d": [20.0, 14.0], "spark_p50_7d": [20.0, 14.0]},
            "core_hours_per_land": {"value": 0.49, "at": "2026-12-30T11:10:00Z", "goal": 0.5, "red_at": 2.0, "status": "green", "spark_7d": [0.6, 0.49]},
            "drive_wear": {"value": 5.2, "gb_per_land": 5.2, "goal": 5.6, "goal_days": 90, "min_days": 96.0, "worst_drive": {"host": "box-mem", "dev": "nvme0n1", "days": 96.0}, "latest_day": "2026-12-29", "status": "green"},
            "boxes": [{"host": "box-mem", "state": "UP", "threads": 124, "busy_pct": 55.0, "stale_s": 12.0, "cpu_pressure_pct": 1.0, "io_pressure_pct": 0.3, "mem_pressure_pct": 6.2, "mem_room_gb": 2.5, "reserved_threads": 137.0, "admitted_threads": 124.0, "load_1m": 71.0, "temp_c": 64.0, "running_jobs": 14, "holds_back": "waits for memory set aside"}]
        });
        std::fs::write(d.join(DATA_FILE), live_flat.to_string()).unwrap();
        let doc = load(&s).expect("valid flat box-kpis/1");
        assert_eq!(doc.kpis.busy_now.value_pct, Some(74.5));
        assert_eq!(doc.kpis.busy_now.used_threads, Some(218.0));
        assert_eq!(doc.kpis.busy_now.spark_7d, vec![Some(60.0), None, Some(74.5)]);
        assert_eq!(doc.kpis.drive_wear.worst_days(), Some(96.0));
        assert_eq!(doc.kpis.drive_wear.goal_days_left, Some(90.0));
        assert_eq!(doc.kpis.drive_wear.worst_label().as_deref(), Some("box-mem nvme0n1"));
        let det = doc.boxes[0].merged_detail();
        assert_eq!((det.reserved_cores, det.admitted_cores, det.jobs, det.psi_mem, det.temp_c), (Some(137.0), Some(124.0), Some(14), Some(6.2), Some(64.0)));

        let resp = serve(DATA_PATH, &s, false).unwrap();
        assert_eq!(resp.status, 200);
        assert!(serve("/node-history/history.json", &s, false).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
