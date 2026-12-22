
#![forbid(unsafe_code)]

use crate::seat_passes::{clock_day_hm, locked_write_json, parse_ts_epoch};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

// ============================================================================
// Shared glob matcher (`fnmatch.fnmatchcase` parity for widthresource / lanefill)
// ============================================================================

/// Case-sensitive glob matching (`*` and `?`), matching Python `fnmatch.fnmatchcase` for seat/resource patterns.
pub fn fnmatch_case(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ============================================================================
// 1. Family Lanes (`familylanes.py`)
// ============================================================================

pub const FAMILY_REST_RECORD: &str = "family-rest.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopHolder {
    pub seat: Option<String>,
    pub row: Option<String>,
    pub title: Option<String>,
    pub priority: Option<String>,
    pub why: Option<String>,
}

fn priority_rank(p: Option<&str>) -> u8 {
    match p.map(str::trim).unwrap_or("").to_ascii_lowercase().as_str() {
        "p0" | "critical" => 0,
        "p1" | "high" => 1,
        "p2" | "medium" => 2,
        "p3" | "low" => 3,
        _ => 4,
    }
}

struct RankedRow {
    rank: u8,
    created: f64,
    rid: String,
    seat: String,
    title: Option<String>,
    priority: Option<String>,
}

/// Find the split seat holding the top-ranked open row (`claimed:<seat>` ref).
pub fn top_holder(records: &BTreeMap<String, Value>, seats: &[String]) -> TopHolder {
    let want: BTreeSet<String> = seats.iter().map(|s| s.to_lowercase()).collect();
    let mut best: Option<RankedRow> = None;
    for (rid, rec) in records {
        let st = rec.get("state").and_then(Value::as_str).unwrap_or("");
        if matches!(st, "done" | "abandoned") {
            continue;
        }
        let holder = rec
            .get("refs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find_map(|r| {
                let low = r.to_lowercase();
                low.strip_prefix("claimed:").map(|s| s.trim().to_string())
            })
            .filter(|h| want.contains(h));
        let Some(seat_lower) = holder else { continue };
        let seat_name = seats
            .iter()
            .find(|s| s.to_lowercase() == seat_lower)
            .cloned()
            .unwrap_or(seat_lower);
        let priority = rec.get("priority").and_then(Value::as_str).map(String::from);
        let rank = priority_rank(priority.as_deref());
        let created = rec.get("created").and_then(parse_ts_epoch).unwrap_or(f64::INFINITY);
        let title = rec.get("title").and_then(Value::as_str).map(String::from);
        let cand = RankedRow { rank, created, rid: rid.clone(), seat: seat_name, title, priority };
        let replace = match &best {
            None => true,
            Some(cur) => (cand.rank, cand.created, &cand.rid) < (cur.rank, cur.created, &cur.rid),
        };
        if replace {
            best = Some(cand);
        }
    }
    match best {
        None => TopHolder {
            seat: None,
            row: None,
            title: None,
            priority: None,
            why: Some("no split seat holds an open row".into()),
        },
        Some(r) => TopHolder {
            seat: Some(r.seat),
            row: Some(r.rid),
            title: r.title,
            priority: r.priority,
            why: None,
        },
    }
}

/// Persist the family-rest record atomically under its lock.
pub fn save_family_rest(
    state_dir: &Path,
    rested: &BTreeMap<String, Value>,
    lock_wait: Duration,
) -> Result<(), String> {
    let path = state_dir.join(FAMILY_REST_RECORD);
    let doc = json!({"v": 1, "seats": rested});
    locked_write_json(&path, &doc, lock_wait)
}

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
        if fnmatch_case(&pat.to_lowercase(), &seat_low) {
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

pub fn width_clause(
    under: bool,
    running: Option<i64>,
    effective: Option<i64>,
    held: Option<i64>,
    resource: Option<&str>,
) -> Option<String> {
    if !under {
        return None;
    }
    let h_str = held.map_or_else(|| "None".into(), |h| h.to_string());
    let plural = if held == Some(1) { "" } else { "s" };
    Some(format!(
        "width {}, {h_str} row{plural} held; idle {}",
        width_text(running, effective),
        resource.unwrap_or("None")
    ))
}

pub fn deficit_clause(running: Option<i64>, effective: Option<i64>, deficit: Option<&str>) -> Option<String> {
    let said = deficit.filter(|s| !s.is_empty())?;
    Some(format!("lanes {}: {said} (fleet capacity board)", width_text(running, effective)))
}

pub fn nowork_clause(
    running: Option<i64>,
    effective: Option<i64>,
    state: &str,
    why: Option<&str>,
    rows: &[(String, String)],
) -> Option<String> {
    if state == "unknown" {
        return Some(format!(
            "lanes {}: NO WORK UNKNOWN, {} (fleet capacity board)",
            width_text(running, effective),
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
            "lanes {}: PROVEN NO WORK, {} held row{plural}, none dispatchable: {joined} (fleet capacity board)",
            width_text(running, effective),
            rows.len()
        ));
    }
    None
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OwingRef {
    pub id: String,
    pub ts: f64,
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
            Some(OwingRef { id, ts })
        });
        let owing_until = data.get("owing_valid_until").and_then(Value::as_f64);
        let owing_fresh = owing.is_some() && owing_until.is_some_and(|u| u > ev_at);

        let held = self.seats.get(seat).cloned();
        let owing_since = if owing_fresh {
            if held
                .as_ref()
                .is_some_and(|h| h.owing == owing && h.owing_until.is_some_and(|u| u > ev_at))
            {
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
    /// `{seat, project, owes, task, since}` (`owes` the lanes it runs below its width, `task` its oldest such row), oldest
    /// deficit first. The same rows `query` prints, so one measurement serves the lead's post and a spawn's note.
    pub fn owing_facts(&self, now: f64) -> Vec<Value> {
        let mut rows: Vec<(f64, Value)> = self.seats.iter().filter(|(_, r)| r.owing_fresh(now)).filter_map(|(seat, r)| {
            let (ow, since) = (r.owing.as_ref()?, r.owing_since?);
            let (run, cap) = r.width.as_deref()?.split_once('/')?;
            let owes = cap.parse::<i64>().ok()? - run.parse::<i64>().ok()?;
            (owes > 0).then(|| (since, json!({"seat": seat, "project": r.project, "owes": owes, "task": ow.id, "since": since})))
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
        "{tag} @{recipient} a lane deficit is measured at {seat} ({}): {oid_row} is the oldest not-running held row (since {}). {must}dispatch it or record a proven block with its reason (`fab task comment {oid_row} \"BLOCKED: <why>\"`, or `fab task standdown {oid_row} REASON --until WHEN`). {oid}",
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct ContinuityStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl ContinuityStamp {
    fn from_meta(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }

    fn is_settled(self, now_wall: f64) -> bool {
        let mtime_s = self.mtime as f64 + self.mtime_nsec as f64 * 1e-9;
        let ctime_s = self.ctime as f64 + self.ctime_nsec as f64 * 1e-9;
        now_wall - mtime_s.max(ctime_s) >= CONTINUITY_RACY_S
    }
}

struct ContinuityCacheEntry {
    tick: u64,
    stamp: ContinuityStamp,
    value: Option<Value>,
}

#[derive(Default)]
struct ContinuityCache {
    tick: u64,
    entries: HashMap<PathBuf, ContinuityCacheEntry>,
}

impl ContinuityCache {
    fn get_matching(&mut self, path: &Path, stamp: ContinuityStamp) -> Option<Option<Value>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        entry.tick = tick;
        Some(entry.value.clone())
    }

    fn insert(&mut self, path: PathBuf, stamp: ContinuityStamp, value: Option<Value>) {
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

fn wall_now_s() -> f64 {
    fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9)
}

fn read_width_continuity_cached(path: &Path, now_wall: f64) -> (Option<Value>, u64) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m,
        _ => {
            invalidate_width_continuity(path);
            return (None, 0);
        }
    };
    let stamp = ContinuityStamp::from_meta(&meta);
    let settled = stamp.is_settled(now_wall);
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
            .is_some_and(|m| ContinuityStamp::from_meta(&m) == stamp);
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

/// Families whose measured per-minute share reached `line` in any sample (`lanecap.at_width`).
pub fn at_width(rows: &[Value], line: f64) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for r in rows {
        let Some(pace) = r.get("pace").and_then(Value::as_object) else { continue };
        for (fam, val) in pace {
            if let Some(got) = val.as_f64().filter(|&x| x >= line) {
                let entry = out.entry(fam.clone()).or_insert(0.0);
                if got > *entry {
                    *entry = got;
                }
            }
        }
    }
    out
}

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
    pace_line: Option<f64>,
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
    let full = pace_line.map(|line| {
        let owned: Vec<Value> = rows.iter().map(|r| (*r).clone()).collect();
        at_width(&owned, line)
    }).unwrap_or_default();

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
            || full.contains_key(&fam)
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
        "[ACT] @{seat} your lane {shown} ended with {row} still open: nothing dispatched it and no block is named on it. Dispatch it (`fab dispatch send <seat> <lane> ... --task {row}`), or name the proven block on the row (`fab task comment {row} 'BLOCKED: <what you measured>'`). `fleet q lane-end` names every such lane."
    )
}

// ============================================================================
// 5. Lane Fill (`lanefill.py`)
// ============================================================================

pub const LANE_FILL_PREFIX: &str = "lane-fill/";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaneFillDecision {
    Nudge(Vec<String>),
    Page(Vec<String>),
    Start(String),
    Skip(String),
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

// ============================================================================
// 5b. Auto-queue: a seat's pushed, green lane tip is queued for it (red teeth only; the pass is the builder's)
// ============================================================================
//
// Assumed interface, for the builder (the teeth do not change; see the head of `autoqueue_tests` for what moves):
// - The receipt is a fab job record as `fab job get` prints it: `kind`, `state`, `exit_code`, `tip`, `serves`.
//   Green for a tip = kind TEST, state SUCCEEDED, exit_code 0, `tip` that exact sha: the same test scripts/land's
//   builder_gate_check applies to a ticket's builder_gate (scripts/land:5615-5620).
// - Open tickets are `threads::Queued` (`queue_index` over the land queue's tickets/, threads.rs:407). An answered
//   ticket (withdrawn, red, pushed, conflict) is a `land_runs.jsonl` row `{tip, outcome}` (scripts/land:4111, 5462).
//   Any land_runs row for the tip means a ticket existed: never queue it again.
// - "Red teeth only": every commit over the lane's base is a test commit. A test commit is a conventional `test`
//   commit (`test:` or `test(...)`). The fixtures also make every test commit touch only test files and the cure
//   commit touch src, so a path rule reads them the same way.
// - The seat list is the setting `land.autoqueue_seats` (default `[]`: off).

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoQueueDecision {
    /// Queue this tip for this seat (then post the ticket in the seat's room).
    Queue { seat: String, lane: String, tip: String },
    Skip(String),
}

/// One commit of a lane over its base (`git log base..tip`): its subject and the paths it changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoQueueCommit {
    pub sha: String,
    pub subject: String,
    pub paths: Vec<String>,
}

/// Whether a commit is a conventional test commit: subject `test:` or `test(...)` with only test paths.
fn autoqueue_test_commit(c: &AutoQueueCommit) -> bool {
    let subj = c.subject.trim_start();
    let test_subject = subj.starts_with("test:") || subj.starts_with("test(");
    let test_path = |p: &str| {
        let low = p.to_ascii_lowercase();
        low.contains("/tests/") || low.contains("/test/") || low.ends_with("_test.rs") || low.ends_with("_tests.rs") || low.contains("test_")
    };
    test_subject || (!c.paths.is_empty() && c.paths.iter().all(|p| test_path(p)))
}

/// Whether `jobs` holds a green receipt on `tip` itself: a fab TEST job SUCCEEDED with exit code 0 on that exact sha
/// (the rule scripts/land's builder_gate_check applies to a ticket's builder_gate, scripts/land:5615-5620).
fn autoqueue_green_receipt(jobs: &[serde_json::Value], tip: &str) -> bool {
    jobs.iter().any(|j| {
        j.get("kind").and_then(serde_json::Value::as_str) == Some("TEST")
            && j.get("state").and_then(serde_json::Value::as_str) == Some("SUCCEEDED")
            && j.get("exit_code").and_then(serde_json::Value::as_i64) == Some(0)
            && j.get("tip").and_then(serde_json::Value::as_str) == Some(tip)
    })
}

/// Pure auto-queue policy for one seat's pushed lane tip: Queue only when the seat is listed in `land.autoqueue_seats`,
/// the tip has a green TEST receipt of its own, its commits over base are not red teeth only, and no ticket (open in
/// `queued`, or answered in `land_runs`) already holds the tip.
#[allow(clippy::too_many_arguments)]
pub fn autoqueue_decide(
    seat: &str,
    lane: &str,
    tip: &str,
    commits: &[AutoQueueCommit],
    jobs: &[serde_json::Value],
    queued: &crate::threads::Queued,
    land_runs: &[serde_json::Value],
    autoqueue_seats: &[String],
) -> AutoQueueDecision {
    if !autoqueue_seats.iter().any(|s| s.trim() == seat) {
        return AutoQueueDecision::Skip(format!("{seat} is not listed in land.autoqueue_seats"));
    }
    if commits.is_empty() {
        return AutoQueueDecision::Skip(format!("{tip} names no commit over its base"));
    }
    if commits.iter().all(autoqueue_test_commit) {
        return AutoQueueDecision::Skip(format!("{tip} is red teeth only (test commits): never queued"));
    }
    if !autoqueue_green_receipt(jobs, tip) {
        return AutoQueueDecision::Skip(format!("{tip} has no green TEST receipt of its own"));
    }
    let bare = lane.strip_prefix("lane/").unwrap_or(lane);
    if queued.tips.contains(tip) || queued.lanes.contains(lane) || queued.lanes.contains(&format!("lane/{bare}")) || queued.lanes.contains(bare) {
        return AutoQueueDecision::Skip(format!("{tip} already has a ticket open"));
    }
    if land_runs.iter().any(|r| r.get("tip").and_then(serde_json::Value::as_str) == Some(tip)) {
        return AutoQueueDecision::Skip(format!("{tip} already has an answered ticket in land_runs"));
    }
    AutoQueueDecision::Queue { seat: seat.to_owned(), lane: lane.to_owned(), tip: tip.to_owned() }
}

#[cfg(test)]
mod autoqueue_tests {
    use super::*;
    use crate::threads::Queued;

    // The pass's shapes, as the teeth assume them. The builder lifts these two types into the module beside
    // `LaneFillDecision` and writes `autoqueue_decide`; a pub item no duty calls is refused today
    // (REACH_CALLERS_DEAD), so they live here until the pass is mounted.
    const SEAT: &str = "demo-qwen-2";
    const LANE: &str = "lane/qwen2-14093-bones-clock-rchar";
    const RED: &str = "2222222222222222222222222222222222222222";
    const TIP: &str = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";

    fn commit(sha: &str, subject: &str, paths: &[&str]) -> AutoQueueCommit {
        AutoQueueCommit { sha: sha.into(), subject: subject.into(), paths: paths.iter().map(|p| p.to_string()).collect() }
    }

    /// The red parent: test commits only.
    fn red_teeth() -> AutoQueueCommit {
        commit(RED, "test(bones): red teeth for the clock rchar read", &["rust/crates/fleetd-bones/tests/clock.rs"])
    }

    /// The lane as qwen-2 left it: the cure over its red parent, newest first.
    fn cured() -> Vec<AutoQueueCommit> {
        vec![commit(TIP, "fix(bones): the clock reads rchar", &["rust/crates/fleetd-bones/src/clock.rs"]), red_teeth()]
    }

    /// A finished fab TEST job on `tip`, as `fab job get` prints it.
    fn job(tip: &str, state: &str, exit_code: i64) -> Value {
        json!({
            "job_id": format!("job_{}", &tip[..8]), "kind": "TEST", "state": state, "exit_code": exit_code, "tip": tip,
            "tree": "4d4fa698f2aeb0edf66895403373d6e918913140", "serves": {"lane": LANE, "seat": SEAT},
        })
    }

    fn seats_on() -> Vec<String> {
        vec![SEAT.to_string()]
    }

    fn decide(commits: &[AutoQueueCommit], tip: &str, jobs: &[Value], queued: &Queued, runs: &[Value], seats: &[String]) -> AutoQueueDecision {
        super::autoqueue_decide(SEAT, LANE, tip, commits, jobs, queued, runs, seats)
    }

    fn queues(d: &AutoQueueDecision) -> bool {
        matches!(d, AutoQueueDecision::Queue { .. })
    }

    /// Case 1 (RED on main: the pass does not exist, the stub skips).
    #[test]
    fn autoqueue_a_green_unqueued_tip_of_a_listed_seat_is_queued_exactly_once() {
        let jobs = [job(TIP, "SUCCEEDED", 0)];
        let d = decide(&cured(), TIP, &jobs, &Queued::default(), &[], &seats_on());
        assert_eq!(
            d,
            AutoQueueDecision::Queue { seat: SEAT.into(), lane: LANE.into(), tip: TIP.into() },
            "a listed seat's pushed tip, green on fab, with no ticket, is queued for it"
        );
        // The next pass sees the ticket this one made, open, then answered: it never queues the tip again.
        let mut open = Queued::default();
        open.lanes.insert(LANE.into());
        open.tips.insert(TIP.into());
        let again = decide(&cured(), TIP, &jobs, &open, &[], &seats_on());
        assert!(!queues(&again), "an open ticket holds the tip: {again:?}");
        let pushed = [json!({"tip": TIP, "outcome": "pushed", "seat": SEAT, "lane": LANE})];
        let after = decide(&cured(), TIP, &jobs, &Queued::default(), &pushed, &seats_on());
        assert!(!queues(&after), "an answered ticket holds the tip: {after:?}");
    }

    /// Case 2: red teeth only (test commits over the base, green or not): never queued.
    #[test]
    fn autoqueue_a_red_teeth_only_tip_is_not_queued() {
        let jobs = [job(RED, "SUCCEEDED", 0)];
        let d = decide(&[red_teeth()], RED, &jobs, &Queued::default(), &[], &seats_on());
        assert!(!queues(&d), "a tip with only test commits over its base is red teeth, never a land: {d:?}");
    }

    /// Case 3: the tip's ticket was withdrawn: no requeue.
    #[test]
    fn autoqueue_a_tip_whose_ticket_was_withdrawn_is_not_requeued() {
        let jobs = [job(TIP, "SUCCEEDED", 0)];
        let runs = [json!({"tip": TIP, "outcome": "withdrawn", "detail": "withdrawn by its seat", "seat": SEAT, "lane": LANE})];
        let d = decide(&cured(), TIP, &jobs, &Queued::default(), &runs, &seats_on());
        assert!(!queues(&d), "a withdrawn ticket is the seat's word on that tip: {d:?}");
    }

    /// Case 4: setting off (`land.autoqueue_seats` = []) or the seat not listed: nothing.
    #[test]
    fn autoqueue_a_seat_not_listed_is_never_queued() {
        let jobs = [job(TIP, "SUCCEEDED", 0)];
        let off = decide(&cured(), TIP, &jobs, &Queued::default(), &[], &[]);
        assert!(!queues(&off), "land.autoqueue_seats [] is off: {off:?}");
        let other = decide(&cured(), TIP, &jobs, &Queued::default(), &[], &["fleet-claude-8".to_string()]);
        assert!(!queues(&other), "a seat the setting does not name: {other:?}");
    }

    /// Case 5: no green receipt for that exact sha: green on the parent only, or the tip's own job failed or is running.
    #[test]
    fn autoqueue_a_tip_with_no_green_receipt_of_its_own_is_not_queued() {
        let parent_only = [job(RED, "SUCCEEDED", 0)];
        let d = decide(&cured(), TIP, &parent_only, &Queued::default(), &[], &seats_on());
        assert!(!queues(&d), "green on the parent says nothing of the tip: {d:?}");
        let failed = [job(RED, "SUCCEEDED", 0), job(TIP, "FAILED", 101)];
        let d = decide(&cured(), TIP, &failed, &Queued::default(), &[], &seats_on());
        assert!(!queues(&d), "the tip's own job is red: {d:?}");
        let mut running = job(TIP, "RUNNING", 0);
        running["exit_code"] = Value::Null;
        let d = decide(&cured(), TIP, &[running], &Queued::default(), &[], &seats_on());
        assert!(!queues(&d), "the tip's own job has not finished: {d:?}");
        let none = decide(&cured(), TIP, &[], &Queued::default(), &[], &seats_on());
        assert!(!queues(&none), "no receipt at all: {none:?}");
    }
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
    let due = row.get("due").and_then(Value::as_f64).or_else(|| {
        let recheck = row.get("recheck_s").and_then(Value::as_f64)?;
        let touched = row.get("touched").and_then(Value::as_f64)?;
        Some(touched + recheck)
    });
    due.is_some_and(|d| d > now)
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
    pub rows: Vec<String>,
    pub cap: Option<i64>,
    pub running: Option<i64>,
    pub why: Option<String>,
    pub queued_set: Option<String>,
    /// The seat allows headless helpers (`lanefill.headless_seats` names it `on`): an unanswered nudge Starts one.
    pub headless_helpers: bool,
}

#[derive(Clone, Debug, Default)]
pub struct LaneFillState {
    pub seats: BTreeMap<String, LaneFillRow>,
}

impl LaneFillState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let under = data.get("under").and_then(Value::as_bool).unwrap_or(false);
        let queued = data.get("queued").and_then(Value::as_bool).unwrap_or(false);
        if under && queued {
            let since = self.seats.get(seat).map_or(ev_at, |h| h.since);
            let rows = data
                .get("rows")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            self.seats.insert(
                seat.to_string(),
                LaneFillRow {
                    since,
                    at: ev_at,
                    rows,
                    cap: data.get("cap").and_then(Value::as_i64),
                    running: data.get("running").and_then(Value::as_i64),
                    why: data.get("why").and_then(Value::as_str).map(String::from),
                    queued_set: data.get("queued_set").and_then(Value::as_str).map(String::from),
                    headless_helpers: data.get("headless_helpers").and_then(Value::as_bool).unwrap_or(false),
                },
            );
        } else {
            self.seats.remove(seat);
        }
    }

    pub fn query(&self) -> Vec<String> {
        if self.seats.is_empty() {
            return vec!["lane-fill: no seat is under its lane budget with rows queued".into()];
        }
        let mut out = vec![format!(
            "lane-fill: {} seat(s) under their lane budget with owned rows queued",
            self.seats.len()
        )];
        for (seat, r) in &self.seats {
            let r_s = r.running.map_or_else(|| "None".into(), |n| n.to_string());
            let c_s = r.cap.map_or_else(|| "None".into(), |n| n.to_string());
            let why_s = r.why.as_deref().map_or_else(String::new, |w| format!(" ({w})"));
            out.push(format!(
                "  {seat:<20} {r_s}/{c_s} lanes, {} row(s) queued since {}{why_s}",
                r.rows.len(),
                clock_day_hm(r.since)
            ));
        }
        out
    }
}

// ============================================================================
// 6. Lane Slots (`laneslots.py`)
// ============================================================================

const NOT_ON_DUTY: [&str; 8] = [
    "asleep", "crashed", "down", "gone", "parked", "paused", "resting", "retired",
];

#[derive(Clone, Debug)]
pub struct EmptySlot {
    pub slot: i64,
    pub since: f64,
}

#[derive(Clone, Debug, Default)]
pub struct LaneSlotRow {
    pub at: f64,
    pub why: Option<String>,
    pub cap: Option<i64>,
    pub empty: Vec<EmptySlot>,
    pub top: Option<String>,
    pub pages: Option<bool>,
    pub seat_state: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct LaneSlotsState {
    pub seats: BTreeMap<String, LaneSlotRow>,
}

impl LaneSlotsState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        if let Some(why) = data.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.seats.insert(
                seat.to_string(),
                LaneSlotRow {
                    at: ev_at,
                    why: Some(why.to_string()),
                    ..Default::default()
                },
            );
            return;
        }
        let empty = data
            .get("empty")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some(EmptySlot {
                    slot: e.get("slot")?.as_i64()?,
                    since: e.get("since")?.as_f64()?,
                })
            })
            .collect();
        self.seats.insert(
            seat.to_string(),
            LaneSlotRow {
                at: ev_at,
                why: None,
                cap: data.get("cap").and_then(Value::as_i64),
                empty,
                top: data.get("top").and_then(Value::as_str).map(String::from),
                pages: data.get("pages").and_then(Value::as_bool),
                seat_state: data.get("seat_state").and_then(Value::as_str).map(String::from),
            },
        );
    }

    pub fn query(&self, now: f64) -> Vec<String> {
        if self.seats.is_empty() {
            return vec!["lane-slots: no seat read yet".into()];
        }
        let plural = if self.seats.len() == 1 { "" } else { "s" };
        let mut out = vec![format!("lane-slots: {} seat{plural}", self.seats.len())];
        for (seat, row) in &self.seats {
            if let Some(ref why) = row.why {
                out.push(format!("  {seat:<24} UNKNOWN ({why})"));
                continue;
            }
            let cap_s = row.cap.map_or_else(|| "uncapped".into(), |c| c.to_string());
            let e_plural = if row.empty.len() == 1 { "" } else { "s" };
            let oldest = row
                .empty
                .iter()
                .map(|e| now - e.since)
                .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))));
            let oldest_s = oldest.map_or_else(String::new, |o| format!(", oldest {}m", (o / 60.0).floor() as i64));
            let top_s = row.top.as_deref().map_or_else(String::new, |t| format!(", top {t}"));
            out.push(format!(
                "  {seat:<24} cap {cap_s}, {} EMPTY slot{e_plural}{oldest_s}{top_s}",
                row.empty.len()
            ));
        }
        out
    }

    pub fn due(&self, empty_page_s: f64, lead_page_s: f64, now: f64) -> (Option<String>, Option<f64>) {
        let mut keys = Vec::new();
        let mut wake: Option<f64> = None;
        for (seat, row) in &self.seats {
            if row.why.is_some() || row.pages == Some(false) || row.top.is_none() {
                continue;
            }
            let st_low = row.seat_state.as_deref().unwrap_or("").trim().to_ascii_lowercase();
            if NOT_ON_DUTY.contains(&st_low.as_str()) {
                continue;
            }
            let (mut seat_min, mut lead_min): (Option<f64>, Option<f64>) = (None, None);
            for e in &row.empty {
                let age = now - e.since;
                let mut at = None;
                if age >= lead_page_s {
                    lead_min = Some(lead_min.map_or(e.since, |m| m.min(e.since)));
                } else if age >= empty_page_s {
                    seat_min = Some(seat_min.map_or(e.since, |m| m.min(e.since)));
                    at = Some(e.since + lead_page_s);
                } else {
                    at = Some(e.since + empty_page_s);
                }
                if let Some(a) = at {
                    if wake.is_none_or(|w| a < w) {
                        wake = Some(a);
                    }
                }
            }
            if let Some(m) = seat_min {
                keys.push(format!("{seat}@seat@{}", (m * 1e6) as i64));
            }
            if let Some(m) = lead_min {
                keys.push(format!("{seat}@lead@{}", (m * 1e6) as i64));
            }
        }
        ((!keys.is_empty()).then(|| keys.join(",")), wake)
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
        let idle = idle_families(&rows, 100.0, 0.5, 200.0, None);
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
        let m = std::fs::symlink_metadata(path).unwrap();
        let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
            .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
        changed + CONTINUITY_RACY_S + 10.0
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
