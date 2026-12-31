
#![forbid(unsafe_code)]

use fleetd_infra::filecache::FileStamp;
use crate::seat_passes::{clock_day_hm, locked_write_json};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

// ============================================================================
// 2. Width, Width Reader & Width Resource (`width.py`, `widthread.py`, `widthresource.py`)
// ============================================================================

pub const UNDER_WIDTH_PREFIX: &str = "under-width/";
pub const LANE_OWING_PREFIX: &str = "lane-owing/";

/// Last matching `seat-glob=resource` wins (`widthresource.binding`).
pub fn width_resource_binding(rules: &[String], seat: &str) -> Option<String> {
    let seat_low = seat.to_lowercase();
    for word in rules.iter().rev() {
        let Some((pat, src)) = word.split_once('=') else { continue };
        if fleetd_infra::glob::fnmatch_case(&seat_low, &pat.to_lowercase()) {
            return Some(src.to_string());
        }
    }
    None
}

/// `running/effective`, `running/uncapped`, or `UNKNOWN` (`width.width_text`).
pub fn width_text(running: Option<i64>, effective: Option<i64>) -> String {
    match running {
        None => "UNKNOWN".into(),
        Some(r) => match effective {
            None => format!("{r}/uncapped"),
            Some(e) => format!("{r}/{e}"),
        },
    }
}

/// A seat's lanes as its board line says them: the working helpers of its width, the parked ones (each only waits for a machine
/// and fills no lane) apart, and the most it may have alive. With none parked, `width_text`.
pub fn lanes_text(running: Option<i64>, effective: Option<i64>, parked: Option<i64>, limit: Option<i64>) -> String {
    let Some(parked) = parked.filter(|p| *p > 0) else { return width_text(running, effective) };
    let limit = limit.map_or_else(String::new, |n| format!(" (limit {n})"));
    format!("{} working, {parked} parked{limit}", width_text(running.map(|r| r - parked), effective))
}

pub fn width_clause(
    under: bool,
    width: &str,
    held: Option<i64>,
    resource: Option<&str>,
) -> Option<String> {
    if !under {
        return None;
    }
    let h_str = held.map_or_else(|| "None".into(), |h| h.to_string());
    let plural = if held == Some(1) { "" } else { "s" };
    Some(format!(
        "width {width}, {h_str} row{plural} held; idle {}",
        resource.unwrap_or("None")
    ))
}

pub fn deficit_clause(width: &str, deficit: Option<&str>) -> Option<String> {
    let said = deficit.filter(|s| !s.is_empty())?;
    Some(format!("lanes {width}: {said} (fleet capacity board --mine)"))
}

pub fn nowork_clause(
    width: &str,
    state: &str,
    why: Option<&str>,
    rows: &[(String, String)],
) -> Option<String> {
    if state == "unknown" {
        return Some(format!(
            "lanes {width}: NO WORK UNKNOWN, {} (fleet capacity board --mine)",
            why.unwrap_or("unread")
        ));
    }
    if state == "proven" && !rows.is_empty() {
        let plural = if rows.len() == 1 { "" } else { "s" };
        let joined = rows
            .iter()
            .map(|(rid, w)| format!("{rid} {w}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Some(format!(
            "lanes {width}: PROVEN NO WORK, {} held row{plural}, none dispatchable: {joined} (fleet capacity board --mine)",
            rows.len()
        ));
    }
    None
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OwingRef {
    pub id: String,
    pub ts: f64,
    /// Every held, not-running row behind the deficit, oldest first (`id` is the first): the `width.owing` fact's `held`,
    /// which the owing stop names one unsaid row at a time. Empty only on an event older than the field.
    #[serde(default)]
    pub held: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct WidthRow {
    pub since: f64,
    pub at: f64,
    pub resource: Option<String>,
    pub ready: Option<i64>,
    pub valid_until: f64,
    pub width: Option<String>,
    pub held: Option<i64>,
    pub project: Option<String>,
    pub lead: Option<String>,
    pub owing: Option<OwingRef>,
    pub owing_until: Option<f64>,
    pub owing_since: Option<f64>,
}

impl WidthRow {
    pub fn owing_fresh(&self, now: f64) -> bool {
        self.owing.is_some()
            && self.owing_until.is_some_and(|u| u > now)
            && self.owing_since.is_some()
    }
}

#[derive(Clone, Debug, Default)]
pub struct WidthState {
    pub seats: BTreeMap<String, WidthRow>,
    pub clear: BTreeSet<String>,
}

impl WidthState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let owing = data.get("owing").and_then(|v| {
            let id = v.get("id")?.as_str().filter(|s| !s.is_empty())?.to_string();
            let ts = v.get("ts")?.as_f64().filter(|x| x.is_finite())?;
            let held: Vec<String> = v
                .get("held")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(String::from).collect())
                .unwrap_or_default();
            // An event older than `held` names only its oldest row: that row is the whole held set it knew.
            let held = if held.is_empty() { vec![id.clone()] } else { held };
            Some(OwingRef { id, ts, held })
        });
        let owing_until = data.get("owing_valid_until").and_then(Value::as_f64);
        let owing_fresh = owing.is_some() && owing_until.is_some_and(|u| u > ev_at);

        let held = self.seats.get(seat).cloned();
        let owing_since = if owing_fresh {
            // Stop needs the latest held list, but only the oldest row owns the grace clock.
            if held.as_ref().is_some_and(|h| {
                h.owing_fresh(ev_at)
                    && h.owing.as_ref().zip(owing.as_ref()).is_some_and(|(old, new)| old.id == new.id && old.ts == new.ts)
            }) {
                held.as_ref().and_then(|h| h.owing_since)
            } else {
                Some(ev_at)
            }
        } else {
            None
        };

        let under = data.get("under").and_then(Value::as_bool) == Some(true);
        let resource = data.get("resource").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
        let valid_until = data.get("valid_until").and_then(Value::as_f64);
        let width_str = data.get("width").and_then(Value::as_str).map(String::from);
        let held_cnt = data.get("held").and_then(Value::as_i64);
        let project = data.get("project").and_then(Value::as_str).map(String::from);
        let lead = data.get("lead").and_then(Value::as_str).map(String::from);

        if under && resource.is_some() && valid_until.is_some_and(|u| u > ev_at) {
            let carried = data.get("since").and_then(Value::as_f64);
            let same = held.as_ref().is_some_and(|h| {
                h.resource == resource && h.project == project && h.valid_until > ev_at
            });
            let start = if same {
                held.as_ref().map_or(ev_at, |h| h.since)
            } else if self.clear.contains(seat) {
                ev_at
            } else {
                carried.map_or(ev_at, |c| c.min(ev_at))
            };
            self.seats.insert(
                seat.to_string(),
                WidthRow {
                    since: start,
                    at: ev_at,
                    resource,
                    ready: data.get("ready").and_then(Value::as_i64),
                    valid_until: valid_until.unwrap_or(0.0),
                    width: width_str,
                    held: held_cnt,
                    project,
                    lead,
                    owing: None,
                    owing_until: None,
                    owing_since: None,
                },
            );
        } else if owing_fresh {
            self.seats.insert(
                seat.to_string(),
                WidthRow {
                    since: ev_at,
                    at: ev_at,
                    resource: None,
                    ready: None,
                    valid_until: 0.0,
                    width: width_str,
                    held: held_cnt,
                    project,
                    lead,
                    owing: None,
                    owing_until: None,
                    owing_since: None,
                },
            );
        } else {
            self.seats.remove(seat);
            self.clear.insert(seat.to_string());
            return;
        }

        if let Some(row) = self.seats.get_mut(seat) {
            if let Some(os) = owing_since {
                row.owing = owing;
                row.owing_until = owing_until;
                row.owing_since = Some(os);
            } else {
                row.owing = None;
                row.owing_until = None;
                row.owing_since = None;
            }
        }
    }

    pub fn query(&self, now: f64) -> Vec<String> {
        let live: Vec<(&String, &WidthRow)> = self
            .seats
            .iter()
            .filter(|(_, r)| r.valid_until > now || r.owing_fresh(now))
            .collect();
        if live.is_empty() {
            return vec!["width: no seat reads under its width".into()];
        }
        let under_count = live.iter().filter(|(_, r)| r.valid_until > now).count();
        let mut out = if under_count > 0 {
            vec![format!("width: {under_count} seat(s) under their width")]
        } else {
            vec![format!("width: {} seat(s) with idle lanes and owing work", live.len())]
        };
        for (seat, r) in live {
            if r.valid_until > now {
                let lead_note = r
                    .lead
                    .as_deref()
                    .map_or_else(String::new, |l| format!(" (lead {l})"));
                let ready_s = r.ready.map_or_else(|| "None".into(), |n| n.to_string());
                out.push(format!(
                    "  {seat:<20} {}, idle {}, {ready_s} ready rows, since {}{lead_note}",
                    r.width.as_deref().unwrap_or("UNKNOWN"),
                    r.resource.as_deref().unwrap_or("None"),
                    clock_day_hm(r.since)
                ));
            }
            if r.owing_fresh(now) {
                if let (Some(ref ow), Some(os)) = (&r.owing, r.owing_since) {
                    out.push(format!(
                        "  {seat:<20} owing {}, oldest not-running held row, since {}",
                        ow.id,
                        clock_day_hm(os)
                    ));
                }
            }
        }
        out
    }

    /// The open lane deficits as a hook rule reads them: each seat with idle lanes beside a held, not-running row, as
    /// `{seat, project, owes, task, since, held}` (`owes` the lanes it runs below its width, `task` its oldest such row,
    /// `held` every such row oldest first), oldest deficit first. The same rows `query` prints, so one measurement serves
    /// the lead's post, a spawn's note and the seat's own stop.
    pub fn owing_facts(&self, now: f64) -> Vec<Value> {
        let mut rows: Vec<(f64, Value)> = self.seats.iter().filter(|(_, r)| r.owing_fresh(now)).filter_map(|(seat, r)| {
            let (ow, since) = (r.owing.as_ref()?, r.owing_since?);
            let (run, cap) = r.width.as_deref()?.split_once('/')?;
            let owes = cap.parse::<i64>().ok()? - run.parse::<i64>().ok()?;
            (owes > 0).then(|| (since, json!({"seat": seat, "project": r.project, "owes": owes, "task": ow.id, "since": since, "held": ow.held})))
        }).collect();
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        rows.into_iter().map(|(_, v)| v).collect()
    }

    pub fn due(&self, wait_s: f64, now: f64) -> (Option<String>, Option<f64>) {
        let mut keys = Vec::new();
        let mut wake: Option<f64> = None;
        for (seat, row) in &self.seats {
            if now >= row.valid_until {
                continue;
            }
            let at = row.since + wait_s;
            if now >= at {
                keys.push(format!("{seat}@{}", (row.since * 1e6).round() as i64));
            } else if wake.is_none_or(|w| at < w) {
                wake = Some(at);
            }
        }
        ((!keys.is_empty()).then(|| keys.join(",")), wake)
    }

    pub fn owing_due(&self, grace_s: f64, now: f64) -> (Option<String>, Option<f64>) {
        let mut keys = Vec::new();
        let mut wake: Option<f64> = None;
        for (seat, row) in &self.seats {
            if !row.owing_fresh(now) {
                continue;
            }
            let os = row.owing_since.unwrap_or(now);
            let at = os + grace_s;
            if now >= at {
                keys.push(format!("{seat}@{}", (os * 1e6).round() as i64));
            } else if wake.is_none_or(|w| at < w) {
                wake = Some(at);
            }
        }
        ((!keys.is_empty()).then(|| keys.join(",")), wake)
    }
}

pub fn width_action_text(recipient: &str, seat: &str, row: &WidthRow, oid: &str) -> String {
    let actor = recipient.eq_ignore_ascii_case(seat);
    let tag = if actor { "[ACT]" } else { "[FYI]" };
    let must = if actor { String::new() } else { format!("{seat} must ") };
    let ready_s = row.ready.map_or_else(|| "None".into(), |n| n.to_string());
    format!(
        "{tag} @{recipient} {seat} has idle {} with {ready_s} ready rows ({} lanes) past capacity.under_width_obligation_s; {must}use that resource or hand back the ready work. {oid}",
        row.resource.as_deref().unwrap_or("None"),
        row.width.as_deref().unwrap_or("UNKNOWN")
    )
}

pub fn owing_action_text(recipient: &str, seat: &str, row: &WidthRow, oid: &str) -> String {
    let actor = recipient.eq_ignore_ascii_case(seat);
    let tag = if actor { "[ACT]" } else { "[FYI]" };
    let must = if actor { String::new() } else { format!("{seat} must ") };
    let (oid_row, ts) = row
        .owing
        .as_ref()
        .map_or(("?", 0.0), |o| (o.id.as_str(), o.ts));
    format!(
        "{tag} @{recipient} a lane deficit is measured at {seat} ({}): {oid_row} is the oldest not-running held row (since {}). {must}dispatch it or record a proven block with its reason (`fab task comment {oid_row} \"BLOCKED: <why>\"`, or `fab task standdown {oid_row} REASON --until WHEN`; a full house / own helper cap is no block). {oid}",
        row.width.as_deref().unwrap_or("UNKNOWN"),
        clock_day_hm(ts)
    )
}

/// Input parameters for updating durable width-resource continuity (`widthresource.continuity`).
#[derive(Clone, Copy, Debug)]
pub struct ContinuityInput<'a> {
    pub seat: &'a str,
    pub under: bool,
    pub project: Option<&'a str>,
    pub resource: Option<&'a str>,
    pub valid_until: Option<f64>,
}

const CONTINUITY_CACHE_MAX: usize = 256;
const CONTINUITY_RACY_S: f64 = 2.0;

struct ContinuityCacheEntry {
    tick: u64,
    stamp: FileStamp,
    value: Option<Value>,
}

#[derive(Default)]
struct ContinuityCache {
    tick: u64,
    entries: HashMap<PathBuf, ContinuityCacheEntry>,
}

impl ContinuityCache {
    fn get_matching(&mut self, path: &Path, stamp: FileStamp) -> Option<Option<Value>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        entry.tick = tick;
        Some(entry.value.clone())
    }

    fn insert(&mut self, path: PathBuf, stamp: FileStamp, value: Option<Value>) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if !self.entries.contains_key(&path) && self.entries.len() >= CONTINUITY_CACHE_MAX {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.tick)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(path, ContinuityCacheEntry { tick, stamp, value });
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }
}

fn continuity_cache() -> &'static Mutex<ContinuityCache> {
    static CACHE: OnceLock<Mutex<ContinuityCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn invalidate_width_continuity(path: &Path) {
    continuity_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(path);
}

use fleetd_infra::time::now_epoch as wall_now_s;

fn read_width_continuity_cached(path: &Path, now_wall: f64) -> (Option<Value>, u64) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m,
        _ => {
            invalidate_width_continuity(path);
            return (None, 0);
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    let settled = now_wall - stamp.changed_ns() as f64 * 1e-9 >= CONTINUITY_RACY_S;
    if settled {
        let hit = continuity_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_matching(path, stamp);
        if let Some(val) = hit {
            return (val, 0);
        }
    }
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(path, 1 << 20, false) else {
        invalidate_width_continuity(path);
        return (None, 0);
    };
    let read_bytes = bytes.len() as u64;
    let val: Option<Value> = json::decode(&bytes).ok();
    if settled {
        let still_same = std::fs::symlink_metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .is_some_and(|m| FileStamp::from_meta(&m) == stamp);
        if still_same {
            continuity_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path.to_path_buf(), stamp, val.clone());
        } else {
            invalidate_width_continuity(path);
        }
    } else {
        invalidate_width_continuity(path);
    }
    (val, read_bytes)
}

fn update_width_continuity_at(
    state_dir: &Path,
    input: &ContinuityInput<'_>,
    now: f64,
    lock_wait: Duration,
    now_wall: f64,
) -> (f64, u64) {
    let key = sha256_hex(input.seat.as_bytes());
    let path = state_dir.join(format!("width-resource-{key}.json"));
    let (prev, read_bytes) = read_width_continuity_cached(&path, now_wall);
    if !input.under {
        if prev.is_some_and(|v| !v.is_null()) {
            invalidate_width_continuity(&path);
            let _ = locked_write_json(&path, &Value::Null, lock_wait);
        }
        return (now, read_bytes);
    }
    let same = prev.as_ref().is_some_and(|p| {
        json::py_eq_int(p.get("v"), 1)
            && p.get("seat").and_then(Value::as_str) == Some(input.seat)
            && p.get("project").and_then(Value::as_str) == input.project
            && p.get("resource").and_then(Value::as_str) == input.resource
            && p.get("until").and_then(Value::as_f64).is_some_and(|u| u > now)
            && p.get("since").and_then(Value::as_f64).is_some_and(|s| s <= now)
    });
    let since = if same {
        prev.as_ref().and_then(|p| p.get("since")).and_then(Value::as_f64).unwrap_or(now)
    } else {
        now
    };
    let cur = json!({"v": 1, "seat": input.seat, "project": input.project, "resource": input.resource, "since": since, "until": input.valid_until});
    if prev.as_ref() != Some(&cur) {
        invalidate_width_continuity(&path);
        if locked_write_json(&path, &cur, lock_wait).is_err() {
            return (now, read_bytes);
        }
    }
    (since, read_bytes)
}

/// Update durable resource-idle continuity checkpoint (`widthresource.continuity`).
pub fn update_width_continuity(
    state_dir: &Path,
    input: &ContinuityInput<'_>,
    now: f64,
    lock_wait: Duration,
) -> f64 {
    update_width_continuity_at(state_dir, input, now, lock_wait, wall_now_s()).0
}

// ============================================================================
// 3. Lane Capacity (`lanecap.py`)
// ============================================================================

pub const LANECAP_SKIP_MODES: [&str; 2] = ["WALLED", "UNKNOWN"];

#[derive(Clone, Debug, PartialEq)]
pub struct IdleFamily {
    pub pct: f64,
    pub mode: Option<String>,
    pub seats: Vec<(String, String, i64, i64)>,
}

fn seat_rows_from_sample(row: &Value) -> Vec<(String, String, String, i64, i64)> {
    let Some(arr) = row.get("seats").and_then(Value::as_array) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in arr {
        let Some(items) = entry.as_array() else { continue };
        if items.len() < 5 {
            continue;
        }
        let seat = items[0].as_str().unwrap_or("").to_string();
        let proj = items[1].as_str().unwrap_or("").to_string();
        let fam = items[2].as_str().unwrap_or("").to_string();
        let Some(run) = items[3].as_i64() else { continue };
        let Some(eff) = items[4].as_i64() else { continue };
        out.push((seat, proj, fam, run, eff));
    }
    out
}

fn mode_of(families: Option<&serde_json::Map<String, Value>>, family: &str) -> Option<String> {
    let map = families?;
    let val = map
        .get(family)
        .or_else(|| (family == "anthropic").then(|| map.get("claude")).flatten())?;
    val.as_array()?.first()?.as_str().map(String::from)
}

/// Identify families idle through `window_s` under `share` (`lanecap.idle_families`).
pub fn idle_families(
    recent: &[Value],
    window_s: f64,
    share: f64,
    now: f64,
) -> BTreeMap<String, IdleFamily> {
    let rows: Vec<&Value> = recent
        .iter()
        .filter(|r| r.get("at").and_then(Value::as_f64).is_some_and(|at| now - at <= window_s))
        .collect();
    let Some(first_at) = rows.first().and_then(|r| r.get("at")).and_then(Value::as_f64) else {
        return BTreeMap::new();
    };
    if now - first_at < 0.9 * window_s {
        return BTreeMap::new();
    }
    let mut per: BTreeMap<String, Vec<(i64, i64)>> = BTreeMap::new();
    for r in &rows {
        let mut sums: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        for (_, _, fam, run, eff) in seat_rows_from_sample(r) {
            let e = sums.entry(fam).or_insert((0, 0));
            e.0 = e.0.saturating_add(run);
            e.1 = e.1.saturating_add(eff);
        }
        for (fam, pair) in sums {
            per.entry(fam).or_default().push(pair);
        }
    }
    let last = *rows.last().expect("non-empty rows");
    let last_fams = last.get("families").and_then(Value::as_object);
    let last_seats = seat_rows_from_sample(last);
    let mut out = BTreeMap::new();
    for (fam, samples) in per {
        if samples.len() < rows.len()
            || samples.iter().any(|&(r, e)| e <= 0 || (r as f64) >= share * (e as f64))
        {
            continue;
        }
        let mode = mode_of(last_fams, &fam);
        if mode.as_deref().is_some_and(|m| LANECAP_SKIP_MODES.contains(&m)) {
            continue;
        }
        let seats: Vec<(String, String, i64, i64)> = last_seats
            .iter()
            .filter(|(_, _, f, r, e)| f == &fam && r < e)
            .map(|(s, p, _, r, e)| (s.clone(), p.clone(), *r, *e))
            .collect();
        let run: i64 = samples.iter().fold(0i64, |acc, &(r, _)| acc.saturating_add(r));
        let avail: i64 = samples.iter().fold(0i64, |acc, &(_, e)| acc.saturating_add(e));
        let pct = if avail > 0 { ((100.0 * run as f64 / avail as f64) * 10.0).round() / 10.0 } else { 0.0 };
        out.insert(fam, IdleFamily { pct, mode, seats });
    }
    out
}

/// Stable 12-hex-char dedup signature for an offer row-set using `fleetd_infra::crypto::sha256_hex`.
pub fn offer_sig(rows: &[String]) -> String {
    sha256_hex(rows.join("\n").as_bytes())[..12].to_string()
}

/// Parameters for formatting an idle-lane offer message (`lanecap.offer_text`).
#[derive(Clone, Copy, Debug)]
pub struct LaneCapOffer<'a> {
    pub seat: &'a str,
    pub fam: &'a str,
    pub pct: f64,
    pub mode: Option<&'a str>,
    pub running: i64,
    pub effective: i64,
    pub rows: &'a [String],
    pub window_s: u64,
    pub escalate_s: u64,
}

pub fn lanecap_offer_text(offer: &LaneCapOffer<'_>) -> String {
    let preview: Vec<&str> = offer.rows.iter().take(8).map(String::as_str).collect();
    format!(
        "[ACT] @{} idle-lane offer: {} ran {}% of its lanes for the last {} min with budget to draw (mode {}); you have {} idle lane(s) beside {} unclaimed row(s) of your project. Take one through the claim door — `fab task claim <id>` refuses a row another seat holds: {}. Your project lead sees this offer; fleet escalates once if it sits unclaimed past {} min. `fleet q idle-seat` lists every empty Listening seat.",
        offer.seat,
        offer.fam,
        offer.pct,
        offer.window_s / 60,
        offer.mode.unwrap_or("metered, no mode row"),
        offer.effective.saturating_sub(offer.running),
        offer.rows.len(),
        preview.join(", "),
        offer.escalate_s / 60
    )
}

// ============================================================================
// 4. Lane End & Reader (`laneend.py` + `laneendread.py`)
// ============================================================================

pub const LANE_END_PREFIX: &str = "lane-end/";

#[derive(Clone, Debug)]
pub struct FinishedLane {
    pub seat: String,
    pub row: Option<String>,
    pub label: Option<String>,
    pub state: Option<String>,
    pub why: Option<String>,
    pub ended_at: Option<f64>,
    pub at: f64,
}

#[derive(Clone, Debug, Default)]
pub struct LaneEndState {
    pub lanes: BTreeMap<String, FinishedLane>,
}

impl LaneEndState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(lane_id) = data.get("lane").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let seat = data.get("seat").and_then(Value::as_str).unwrap_or("");
        let key = format!("{seat}/{lane_id}");
        if data.get("finished").and_then(Value::as_bool) != Some(true) {
            self.lanes.remove(&key);
            return;
        }
        self.lanes.insert(
            key,
            FinishedLane {
                seat: seat.to_string(),
                row: data.get("row").and_then(Value::as_str).map(String::from),
                label: data.get("label").and_then(Value::as_str).map(String::from),
                state: data.get("state").and_then(Value::as_str).map(String::from),
                why: data.get("why").and_then(Value::as_str).map(String::from),
                ended_at: data.get("ended_at").and_then(Value::as_f64),
                at: ev_at,
            },
        );
    }

    pub fn query(&self) -> Vec<String> {
        if self.lanes.is_empty() {
            return vec!["lane-end: no finished lane names a task row".into()];
        }
        let mut out = vec![format!("lane-end: {} finished lane(s) with a named row", self.lanes.len())];
        for r in self.lanes.values() {
            let suffix = r.why.as_deref().map_or_else(String::new, |w| format!(": {w}"));
            out.push(format!(
                "  {:<20} {:<10} {}{suffix}",
                r.seat,
                r.state.as_deref().unwrap_or("None"),
                r.row.as_deref().unwrap_or("None")
            ));
        }
        out
    }

    pub fn due(&self) -> Option<String> {
        let keys: Vec<&str> = self
            .lanes
            .iter()
            .filter(|(_, r)| r.state.as_deref() == Some("open"))
            .map(|(k, _)| k.as_str())
            .collect();
        (!keys.is_empty()).then(|| keys.join(","))
    }
}

pub fn laneend_wake_text(seat: &str, row: &str, label: Option<&str>, lane: &str) -> String {
    let shown = label.filter(|s| !s.is_empty()).unwrap_or(lane);
    format!(
        "[ACT] @{seat} your lane {shown} ended with {row} still open: nothing dispatched it and no block is named on it. Dispatch it (`fab dispatch send <seat> <lane> ... --task {row}`), or name the proven block on the row (`fab task comment {row} 'BLOCKED: <what you measured>'`; a full house / own helper cap is no block). `fleet q lane-end` names every such lane."
    )
}

// ============================================================================
// 5. Lane Fill (`lanefill.py`)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaneFillDecision {
    Nudge(Vec<String>),
    Page(Vec<String>),
    Start(String),
    Skip(String),
}

/// What a lane-fill or under-cap nudge is meant to change: `[running, queued_set or sorted unique rows]`.
pub fn lanefill_seat_state(running: Option<i64>, queued_set: Option<&str>, rows: &[String]) -> Value {
    let mut named: Vec<&String> = rows.iter().collect();
    named.sort();
    named.dedup();
    json!([running, queued_set.map_or_else(|| json!(named), |q| json!(q))])
}

/// Pure lane-fill policy (`lanefill.decide`).
#[allow(clippy::too_many_arguments)]
pub fn lanefill_decide(
    cap: Option<i64>,
    running: Option<i64>,
    rows: &[String],
    last_at: Option<f64>,
    now: f64,
    window_s: f64,
    unchanged: u64,
    stop_after: u64,
    headless_helpers: bool,
) -> LaneFillDecision {
    let (Some(c), Some(r)) = (cap.filter(|&c| c > 0), running) else {
        return LaneFillDecision::Skip("its budget or its lane count did not read".into());
    };
    if r >= c {
        return LaneFillDecision::Skip("it is at its lane budget".into());
    }
    if rows.is_empty() {
        return LaneFillDecision::Skip("it owns no queued row".into());
    }
    if let Some(last) = last_at {
        if now - last < window_s {
            return LaneFillDecision::Skip(format!("nudged {}s ago", ((now - last).max(0.0)) as i64));
        }
    }
    if stop_after > 0 && unchanged >= stop_after {
        if headless_helpers {
            return LaneFillDecision::Start(rows[0].clone());
        }
        return LaneFillDecision::Page(rows.to_vec());
    }
    LaneFillDecision::Nudge(rows.to_vec())
}

/// RED TEETH for lanefill's fourth decision, Start: an always-on local seat (demo-qwen-2, Qwen4 on a B70) reads the
/// Nudge and the Page and does not act, so 17 held rows waited with 7 subagents free. A seat whose record allows
/// headless helpers, once its nudges go unanswered (`unchanged` at or past `stop_after`, the count the pass already
/// keeps), gets one helper started on the head row instead of a page.
///
/// Assumed, for the builder: a bool `headless_helpers` on the seat record (the record `fleetd-front` lib.rs's lane-fill
/// `names` closure already reads for `family`), carried in the seat's sample and passed into `lanefill_decide`. Rewire
/// `decide` below to pass it; until then it is dropped, which is the red. `Start`'s payload shape is the builder's: the
/// teeth read it through `Debug` so they compile today. "Oldest" is the head of `rows`, in the order the reader gives
/// them (`lanefill_read_seat` ranks queued rows by `rank_key`, then id).
#[cfg(test)]
mod lanefill_start_tests {
    use super::*;

    const NOW: f64 = 10_000.0;
    const WINDOW: f64 = 1200.0;
    const STOP_AFTER: u64 = 2;

    /// The decision for a seat with or without the headless-helpers record bit. Today the bit has nowhere to go.
    #[allow(clippy::too_many_arguments)]
    fn decide(
        headless_helpers: bool,
        cap: Option<i64>,
        running: Option<i64>,
        rows: &[String],
        last_at: Option<f64>,
        unchanged: u64,
    ) -> LaneFillDecision {
        lanefill_decide(cap, running, rows, last_at, NOW, WINDOW, unchanged, STOP_AFTER, headless_helpers)
    }

    fn rows() -> Vec<String> {
        vec!["task/old".into(), "task/new".into()]
    }

    fn is_start(d: &LaneFillDecision) -> bool {
        format!("{d:?}").starts_with("Start")
    }

    #[test]
    fn lanefill_start_an_unanswered_nudge_to_a_headless_seat_starts_the_oldest_row() {
        let d = decide(true, Some(16), Some(4), &rows(), Some(NOW - WINDOW - 1.0), STOP_AFTER);
        let shown = format!("{d:?}");
        assert!(is_start(&d), "a headless-helpers seat whose nudges went unanswered starts a helper, got {shown}");
        assert!(shown.contains("task/old") && !shown.contains("task/new"), "Start names only the oldest row: {shown}");
    }

    #[test]
    fn lanefill_start_a_headless_seat_not_yet_nudged_is_nudged_first() {
        assert_eq!(decide(true, Some(16), Some(4), &rows(), None, 0), LaneFillDecision::Nudge(rows()));
        assert_eq!(decide(true, Some(16), Some(4), &rows(), Some(NOW - WINDOW - 1.0), 1), LaneFillDecision::Nudge(rows()));
    }

    #[test]
    fn lanefill_start_a_seat_without_the_bit_is_never_started() {
        assert_eq!(decide(false, Some(16), Some(4), &rows(), None, 0), LaneFillDecision::Nudge(rows()));
        let d = decide(false, Some(16), Some(4), &rows(), Some(NOW - WINDOW - 1.0), STOP_AFTER);
        assert!(!is_start(&d), "{d:?}");
        assert_eq!(d, LaneFillDecision::Page(rows()));
    }

    #[test]
    fn lanefill_start_a_headless_seat_with_no_free_lane_is_skipped() {
        let d = decide(true, Some(16), Some(16), &rows(), Some(NOW - WINDOW - 1.0), STOP_AFTER);
        assert_eq!(d, LaneFillDecision::Skip("it is at its lane budget".into()));
    }

    #[test]
    fn lanefill_start_a_headless_seat_with_no_held_row_is_skipped() {
        let d = decide(true, Some(16), Some(4), &[], Some(NOW - WINDOW - 1.0), STOP_AFTER);
        assert_eq!(d, LaneFillDecision::Skip("it owns no queued row".into()));
    }
}

pub fn waits_on_own_clock(row: &Value, now: f64) -> bool {
    let Some(mv) = row.get("clock_move").and_then(Value::as_object) else { return false };
    let because = mv.get("because").and_then(Value::as_str).unwrap_or("").trim();
    if because.is_empty() {
        return false;
    }
    let due = row.get("due").and_then(Value::as_f64).filter(|d| d.is_finite());
    let recheck = row
        .get("recheck_s")
        .and_then(Value::as_f64)
        .filter(|r| r.is_finite() && *r > 0.0)
        .zip(row.get("touched").and_then(Value::as_f64).filter(|t| t.is_finite()))
        .map(|(r, t)| t + r);
    due.is_some_and(|d| d > now) || recheck.is_some_and(|d| d > now)
}

pub fn lanefill_stopped_line(
    seat: &str,
    running: Option<i64>,
    cap: Option<i64>,
    rows: &[String],
    count: u64,
) -> String {
    let r_s = running.map_or_else(|| "None".into(), |n| n.to_string());
    let c_s = cap.map_or_else(|| "None".into(), |n| n.to_string());
    format!(
        "the lane-fill nudge to {seat} has stopped: it was sent {count} time(s) and nothing changed ({r_s}/{c_s} lanes; queued: {}). It is sent again only when the seat's lanes or rows change. Read the seat: its turn may be hung, or its rows wait on someone (`fab task comment <id> 'BLOCKED: <why>'` takes a row out of the nudge).",
        rows.join(", ")
    )
}

#[derive(Clone, Debug)]
pub struct LaneFillRow {
    pub since: f64,
    pub at: f64,
    /// The rows a telling names, best first.
    pub rows: Vec<String>,
    /// How many owned rows are queued in all; a sample without it reads the count of `rows`.
    pub queued_n: usize,
    pub owed_at: Option<f64>,
    /// How long after a telling a look finds it unanswered (`bones.lanefill.answer_looks`); 0 never does.
    pub answer_s: f64,
    pub cap: Option<i64>,
    /// The places its helpers take; one that only waits for a machine takes none.
    pub running: Option<i64>,
    /// Its living helpers, waiting ones too: only a start or an end moves it. A sample without it reads `running`.
    pub alive: Option<i64>,
    /// How many of `alive` are helpers fleet itself started; a sample without it reads none.
    pub helpers: i64,
    pub why: Option<String>,
    pub queued_set: Option<String>,
    /// The seat allows headless helpers (`lanefill.headless_seats` names it `on`): an unanswered nudge Starts one.
    pub headless_helpers: bool,
    /// The lanes free for a helper, parked ones aside; a sample without it reads the cap less the running count.
    pub free: Option<i64>,
    /// The most helpers started at one look (4); a sample without it reads 1.
    pub headless_per_look: usize,
    /// The queued rows a helper past the first may take, best first: startable now, with a done criterion. None: unread.
    pub startable: Option<Vec<String>>,
    /// The revision of each row in `rows` and `startable`: a started row waits for it to move.
    pub revs: BTreeMap<String, String>,
    /// How many helpers in a row may end with nothing moved before refilling stops (3).
    pub headless_fail_stop: u64,
    /// The computer this seat runs on when it is a guest (`seats.guest_sessions` or its gate file stands); None here.
    pub far: Option<String>,
}

/// Default per-section seat limit for `fleet q lane-fill` (with `(+N more)` for the rest).
pub const LANEFILL_SHOWN: usize = 20;

/// A sampled seat where the filler starts no helper (e.g. unread lanes/budget/tasks, held-out rows, finish-first,
/// or seat hold) while not at full budget: kept with its first-seen instant and whole reason for `fleet q lane-fill`.
#[derive(Clone, Debug)]
pub struct LaneFillBlocked {
    pub since: f64,
    pub at: f64,
    pub cap: Option<i64>,
    pub running: Option<i64>,
    pub queued_n: usize,
    pub why: String,
}

#[derive(Clone, Debug, Default)]
pub struct LaneFillState {
    pub seats: BTreeMap<String, LaneFillRow>,
    /// Seats where nothing starts and a reason was recorded (unread lanes/budget/tasks, held-out rows, etc.).
    pub blocked: BTreeMap<String, LaneFillBlocked>,
    /// Every sampled seat's last living count that read, at its full width too.
    pub running: BTreeMap<String, i64>,
}

impl LaneFillState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let under = data.get("under").and_then(Value::as_bool).unwrap_or(false);
        let queued = data.get("queued").and_then(Value::as_bool).unwrap_or(false);
        let cap = data.get("cap").and_then(Value::as_i64);
        let running = data.get("running").and_then(Value::as_i64);
        let alive = running.and_then(|taken| data.get("alive").and_then(Value::as_i64).or(Some(taken)));
        let was = alive.and_then(|n| self.running.insert(seat.to_string(), n));
        if under && queued {
            self.blocked.remove(seat);
            let since = self.seats.get(seat).map_or(ev_at, |h| h.since);
            let owed_at = if was > alive || data["freed"] == true { Some(ev_at) } else { self.seats.get(seat).and_then(|h| h.owed_at) };
            let words = |key: &str| -> Vec<String> {
                data.get(key)
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                    .unwrap_or_default()
            };
            let rows = words("rows");
            self.seats.insert(
                seat.to_string(),
                LaneFillRow {
                    since,
                    at: ev_at,
                    queued_n: data.get("queued_n").and_then(Value::as_u64).map_or(rows.len(), |n| n as usize),
                    rows,
                    owed_at,
                    answer_s: data.get("answer_s").and_then(Value::as_f64).unwrap_or(0.0),
                    free: data.get("free").and_then(Value::as_i64),
                    headless_per_look: data.get("headless_per_look").and_then(Value::as_u64).map_or(1, |n| n.max(1) as usize),
                    startable: data.get("startable").filter(|v| v.is_array()).map(|_| words("startable")),
                    revs: data.get("revs").and_then(Value::as_object).into_iter().flatten()
                        .filter_map(|(row, rev)| Some((row.clone(), rev.as_str()?.to_owned()))).collect(),
                    headless_fail_stop: data.get("headless_fail_stop").and_then(Value::as_u64).unwrap_or(3),
                    far: data.get("far").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
                    cap,
                    running,
                    alive,
                    helpers: data.get("helpers").and_then(Value::as_i64).unwrap_or(0),
                    why: data.get("why").and_then(Value::as_str).map(String::from),
                    queued_set: data.get("queued_set").and_then(Value::as_str).map(String::from),
                    headless_helpers: data.get("headless_helpers").and_then(Value::as_bool).unwrap_or(false),
                },
            );
        } else {
            self.seats.remove(seat);
            let free = data
                .get("free")
                .and_then(Value::as_i64)
                .or_else(|| Some(cap? - running?));
            let why = data
                .get("why")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    data.get("unread")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
            if let Some(why) = why.filter(|_| free.is_none_or(|n| n > 0)) {
                let since = self.blocked.get(seat).map_or(ev_at, |h| h.since);
                let queued_n = data
                    .get("queued_n")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or_else(|| data.get("rows").and_then(Value::as_array).map_or(0, Vec::len));
                self.blocked.insert(
                    seat.to_string(),
                    LaneFillBlocked {
                        since,
                        at: ev_at,
                        cap,
                        running,
                        queued_n,
                        why: why.to_owned(),
                    },
                );
            } else {
                self.blocked.remove(seat);
            }
        }
    }

    pub fn query(&self) -> Vec<String> {
        self.query_capped(LANEFILL_SHOWN)
    }

    pub fn query_capped(&self, limit: usize) -> Vec<String> {
        if self.seats.is_empty() && self.blocked.is_empty() {
            return vec!["lane-fill: no seat is under its lane budget with rows queued".into()];
        }
        let flat = |s: &str| s.replace(['\r', '\n'], " ");
        let mut out = Vec::new();
        if !self.seats.is_empty() {
            let startable_n = self.seats.values().filter(|r| r.queued_n > 0).count();
            let room_n = self.seats.len() - startable_n;
            let head = if startable_n == 0 {
                format!(
                    "lane-fill: no seat is under its lane budget with rows queued; {} seat(s) have room and nothing to start",
                    room_n
                )
            } else if room_n > 0 {
                format!(
                    "lane-fill: {} seat(s) under their lane budget with owned rows queued, {} more with room and nothing to start",
                    startable_n, room_n
                )
            } else {
                format!(
                    "lane-fill: {} seat(s) under their lane budget with owned rows queued",
                    startable_n
                )
            };
            out.push(head);
            let mut ranked: Vec<(&String, &LaneFillRow)> = self.seats.iter().collect();
            ranked.sort_by(|(sa, a), (sb, b)| a.since.total_cmp(&b.since).then_with(|| sa.cmp(sb)));
            for (seat, r) in ranked.iter().take(limit) {
                let r_s = r.running.map_or_else(|| "UNKNOWN".into(), |n| n.to_string());
                let c_s = r.cap.map_or_else(|| "UNKNOWN".into(), |n| n.to_string());
                let why_s = r.why.as_deref().map_or_else(String::new, |w| format!(" ({})", flat(w)));
                out.push(format!(
                    "  {seat:<20} {r_s}/{c_s} lanes, {} row(s) queued since {}{why_s}",
                    r.queued_n,
                    clock_day_hm(r.since)
                ));
            }
            if ranked.len() > limit {
                out.push(format!("  (+{} more)", ranked.len() - limit));
            }
        }
        if !self.blocked.is_empty() {
            let head = if self.seats.is_empty() {
                format!(
                    "lane-fill: no seat is under its lane budget with rows queued; {} seat(s) not starting",
                    self.blocked.len()
                )
            } else {
                format!("lane-fill: {} seat(s) not starting", self.blocked.len())
            };
            out.push(head);
            let mut ranked: Vec<(&String, &LaneFillBlocked)> = self.blocked.iter().collect();
            ranked.sort_by(|(sa, a), (sb, b)| a.since.total_cmp(&b.since).then_with(|| sa.cmp(sb)));
            for (seat, b) in ranked.iter().take(limit) {
                let r_s = b.running.map_or_else(|| "UNKNOWN".into(), |n| n.to_string());
                let c_s = b.cap.map_or_else(|| "UNKNOWN".into(), |n| n.to_string());
                let queued_s = if b.queued_n > 0 { format!("{} row(s) queued ", b.queued_n) } else { String::new() };
                out.push(format!(
                    "  {seat:<20} {r_s}/{c_s} lanes, {queued_s}since {}: {}",
                    clock_day_hm(b.since),
                    flat(&b.why)
                ));
            }
            if ranked.len() > limit {
                out.push(format!("  (+{} more)", ranked.len() - limit));
            }
        }
        out
    }
}

#[cfg(test)]
mod lane_fill_head_tests {
    use super::*;

    fn sample(seat: &str, rows: &[&str]) -> Value {
        json!({
            "seat": seat, "under": true, "queued": true, "cap": 12, "running": 0,
            "rows": rows, "why": null,
        })
    }

    #[test]
    fn head_counts_only_seats_with_a_row_to_start_and_names_the_rest() {
        let mut lf = LaneFillState::default();
        lf.apply(100.0, &sample("seat-busy", &["task/1", "task/2"]));
        lf.apply(101.0, &sample("seat-idle", &[]));
        let out = lf.query_capped(LANEFILL_SHOWN);
        assert_eq!(
            out.first().map(String::as_str),
            Some("lane-fill: 1 seat(s) under their lane budget with owned rows queued, 1 more with room and nothing to start"),
            "head must count only seats with a row to start, and name the rest: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.contains("seat-busy")),
            "the seat lines stay: {out:?}"
        );
    }

    #[test]
    fn unread_counts_print_unknown_not_none() {
        let mut lf = LaneFillState::default();
        lf.apply(
            100.0,
            &json!({"seat": "seat-unread", "under": true, "queued": true, "rows": ["task/1"], "why": null}),
        );
        lf.apply(
            101.0,
            &json!({"seat": "seat-blocked", "under": false, "queued": false, "cap": 12, "why": "unread lanes"}),
        );
        let out = lf.query_capped(LANEFILL_SHOWN);
        assert!(
            out.iter().any(|l| l.contains("seat-unread") && l.contains("UNKNOWN/UNKNOWN lanes")),
            "a seat line without a read count must print UNKNOWN: {out:?}"
        );
        assert!(
            out.iter().any(|l| l.contains("seat-blocked") && l.contains("UNKNOWN/12 lanes")),
            "a blocked line without a running count must print UNKNOWN: {out:?}"
        );
        assert!(!out.iter().any(|l| l.contains("None")), "None must not print: {out:?}");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn update_width_continuity_refuses_symlink_checkpoint() {
        let dir = std::env::temp_dir().join(format!("g5-lane-cont-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat = "seat-sym";
        let key = sha256_hex(seat.as_bytes());
        let outside = dir.join("outside.json");
        let doc = json!({
            "v": 1,
            "seat": seat,
            "project": "p",
            "resource": "claude",
            "since": 50.0,
            "until": 200.0,
        });
        std::fs::write(&outside, doc.to_string()).unwrap();
        let link = dir.join(format!("width-resource-{key}.json"));
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let input = ContinuityInput {
            seat,
            under: true,
            project: Some("p"),
            resource: Some("claude"),
            valid_until: Some(200.0),
        };
        let since = update_width_continuity(&dir, &input, 100.0, Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(since, 100.0, "symlink checkpoint must not be followed to carry old since");
    }

    #[test]
    fn idle_families_and_offer_text_saturate_i64_overflow() {
        let rows = vec![
            json!({"at": 100.0, "seats": [["s1", "p", "claude", 0, i64::MAX], ["s2", "p", "claude", 0, 1]]}),
            json!({"at": 200.0, "seats": [["s1", "p", "claude", 0, i64::MAX], ["s2", "p", "claude", 0, 1]]}),
        ];
        let idle = idle_families(&rows, 100.0, 0.5, 200.0);
        assert!(idle.contains_key("claude"));
        let offer = LaneCapOffer {
            seat: "s1",
            fam: "claude",
            pct: 0.0,
            mode: None,
            running: -1,
            effective: i64::MAX,
            rows: &[],
            window_s: 600,
            escalate_s: 300,
        };
        let text = lanecap_offer_text(&offer);
        assert!(text.contains("idle lane(s)"));
    }

    fn settled_wall(path: &Path) -> f64 {
        let changed = FileStamp::from_meta(&std::fs::symlink_metadata(path).unwrap()).changed_ns();
        changed as f64 * 1e-9 + CONTINUITY_RACY_S + 10.0
    }

    #[test]
    fn update_width_continuity_stat_cache_hits_and_invalidates_deterministically() {
        let dir = std::env::temp_dir().join(format!("g5-lane-cont-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seat = "seat-cache-test";
        let key = sha256_hex(seat.as_bytes());
        let path = dir.join(format!("width-resource-{key}.json"));

        // Missing file with under=false performs 0 file reads.
        let idle = ContinuityInput {
            seat,
            under: false,
            project: None,
            resource: None,
            valid_until: None,
        };
        let (since0, read0) = update_width_continuity_at(&dir, &idle, 100.0, Duration::ZERO, 1000.0);
        assert_eq!(since0, 100.0);
        assert_eq!(read0, 0);

        // Seed checkpoint on disk and verify warm settled repeat performs 0 file reads.
        let under = ContinuityInput {
            seat,
            under: true,
            project: Some("proj"),
            resource: Some("claude"),
            valid_until: Some(500.0),
        };
        let (since1, _) = update_width_continuity_at(&dir, &under, 100.0, Duration::from_secs(1), 1000.0);
        assert_eq!(since1, 100.0);
        let wall = settled_wall(&path);

        // First settled read warms the cache.
        let (since2, read2) = update_width_continuity_at(&dir, &under, 120.0, Duration::from_secs(1), wall);
        assert_eq!(since2, 100.0);
        assert!(read2 > 0, "cold settled read must read checkpoint");

        // Second settled read with identical stat stamp performs 0 file reads.
        let (since3, read3) = update_width_continuity_at(&dir, &under, 130.0, Duration::from_secs(1), wall);
        assert_eq!(since3, 100.0);
        assert_eq!(read3, 0, "warm settled hit must read 0 bytes");

        // External file rewrite (different size) invalidates cache and reflects updated since.
        let external = json!({
            "v": 1,
            "seat": seat,
            "project": "proj",
            "resource": "claude",
            "since": 42.5,
            "until": 500.0,
            "extra": "bump-size-for-stamp-invalidation",
        });
        std::fs::write(&path, external.to_string()).unwrap();
        let wall2 = settled_wall(&path);
        let (since4, read4) = update_width_continuity_at(&dir, &under, 140.0, Duration::from_secs(1), wall2);
        assert_eq!(since4, 42.5, "rewritten checkpoint must invalidate cache");
        assert!(read4 > 0);

        // Clearing via under=false writes null and invalidates cache cleanly.
        let _ = update_width_continuity_at(&dir, &idle, 150.0, Duration::from_secs(1), wall2);
        let wall3 = settled_wall(&path);
        let (since5, read5) = update_width_continuity_at(&dir, &idle, 160.0, Duration::ZERO, wall3);
        assert_eq!(since5, 160.0);
        assert!(read5 > 0, "post-clear read warms null checkpoint");
        let (since6, read6) = update_width_continuity_at(&dir, &idle, 170.0, Duration::ZERO, wall3);
        assert_eq!(since6, 170.0);
        assert_eq!(read6, 0, "warm settled null checkpoint must read 0 bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
