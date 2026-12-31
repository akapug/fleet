//! The lane-capacity sample: one row a minute into `<global>/.state/lane-capacity.jsonl`, the ledger the console's
//! Utilization page draws.

use fleetd_infra::fs::{open_no_follow, LockGuard};
use fleetd_infra::outside::MEMBER_LABEL;

pub mod members;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

pub const LEDGER: &str = "lane-capacity.jsonl";

/// A memo older than this is a gone seat's (`SampleInput::gone_after_s`, and capacity.rs's sum of a word's agents).
pub const GONE_AFTER_S: f64 = 21_600.0;

/// One seat as a row counts it: the memo's fields, its age judged by the caller's `now`.
#[derive(Clone, Debug, PartialEq)]
pub struct SampleSeat {
    pub seat: String,
    /// The register's project, else the memo's own word, else `"-"`.
    pub project: String,
    /// The family the seat is charted under (the mode label when modes are joined).
    pub family: String,
    /// The subagent count from the memo, None when the memo does not count them.
    pub subs: Option<i64>,
    /// The subagent lanes the seat may run (the memo's `effective`), None when it does not say.
    pub effective: Option<i64>,
    /// The memo's write time (epoch seconds).
    pub at: f64,
}

/// One seat's waiting work at a sample. `rows` None: its rows did not read, which is never 0.
#[derive(Clone, Debug, PartialEq)]
pub struct SeatWaiting {
    pub project: String,
    pub rows: Option<i64>,
}

/// `("waiting", "waiting_seats")`: per project the sum of its seats' rows, and each seat's own. A zero is left out; a null
/// is unread: a seat with a free place that did not read, and its project when no seat of it counts a row.
fn waiting_maps(waiting: &BTreeMap<String, SeatWaiting>, sampled: &[Value]) -> (Map<String, Value>, Map<String, Value>) {
    let (mut sums, mut unread): (BTreeMap<String, i64>, Vec<String>) = Default::default();
    let mut seats = Map::new();
    // A sampled seat is counted under the project word its own entry carries: the one its free place stands under.
    let project_of = |seat: &str| sampled.iter().find(|e| e[0].as_str() == Some(seat)).and_then(|e| e[1].as_str());
    for (seat, w) in waiting {
        if let Some(n) = w.rows.filter(|n| *n > 0) {
            *sums.entry(project_of(seat).unwrap_or(&w.project).to_owned()).or_default() += n;
            seats.insert(seat.clone(), json!(n));
        }
    }
    for e in sampled {
        let (Some(seat), Some(project)) = (e[0].as_str(), e[1].as_str()) else { continue };
        let free = e[3].as_i64().zip(e[4].as_i64()).is_some_and(|(run, limit)| run < limit);
        if free && project != "-" && waiting.get(seat).and_then(|w| w.rows).is_none() {
            seats.insert(seat.to_owned(), Value::Null);
            unread.push(project.to_owned());
        }
    }
    let mut projects: Map<String, Value> = unread.into_iter().map(|p| (p, Value::Null)).collect();
    projects.extend(sums.into_iter().map(|(p, n)| (p, json!(n))));
    (projects, seats)
}

/// A project's waiting rows in a sample's `waiting` map: 0 for a project it does not name, None for one it names unread.
fn waiting_of(map: &Map<String, Value>, project: &str) -> Option<i64> {
    map.get(project).map_or(Some(0), Value::as_i64)
}

/// Whether one sample shows a free place beside waiting work of its own project (`project` narrows to one). None: it did
/// not read. The one judge of the console's page and [`free_beside`].
pub fn beside(seats: Option<&Value>, waiting: Option<&Value>, project: Option<&str>) -> Option<bool> {
    let map = waiting.and_then(Value::as_object)?;
    let free: std::collections::BTreeSet<&str> = seats.and_then(Value::as_array).into_iter().flatten()
        .filter(|s| s[3].as_i64().is_some_and(|run| run < s[4].as_i64().unwrap_or(i64::MAX)))
        .filter_map(|s| s.get(1).and_then(Value::as_str))
        .collect();
    let mut unread = false;
    for name in project.map_or_else(|| free.iter().copied().collect(), |p| vec![p]) {
        match waiting_of(map, name) {
            Some(n) if n > 0 && free.contains(name) => return Some(true),
            Some(_) => {}
            None => unread = true,
        }
    }
    (!unread).then_some(false)
}

/// Inputs of one sample: what the caller read this minute.
pub struct SampleInput<'a> {
    pub now: f64,
    pub seats: &'a [SampleSeat],
    /// The seat verdict at the sample ("Working", "Cut off", or None when it did not read): the turn bit.
    pub verdict: &'a dyn Fn(&str) -> Option<String>,
    /// The capacity modes' rows in their own order, `(key, mode, lanes)`: a row keyed `base@project` is homed and only
    /// adds its lanes to `base`; a row keyed `base` sets `base`'s label and adds to whatever is held.
    pub families: &'a [(String, String, Option<i64>)],
    /// `stopguard.slots_memo_s`: a memo older than this is UNKNOWN.
    pub memo_s: f64,
    /// `bones.lanecap.gone_after_s`: a memo older than this is a gone seat, left out.
    pub gone_after_s: Option<f64>,
    /// The held rows that could start now, seat by seat, as the board counts them: None when no seat was read this
    /// minute, and then the row says none and [`free_beside`] counts the minute UNKNOWN.
    pub waiting: Option<&'a BTreeMap<String, SeatWaiting>>,
}

pub const WORKING: &str = "Working";

pub fn sample(input: &SampleInput<'_>) -> Value {
    let mut seats: Vec<Value> = Vec::new();
    let mut unknown: Vec<Value> = Vec::new();
    for m in input.seats {
        if input.gone_after_s.is_some_and(|g| input.now - m.at > g) {
            continue;
        }
        let fresh = m.at.is_finite() && (0.0..=input.memo_s).contains(&(input.now - m.at));
        let (Some(subs), Some(effective)) = (m.subs, m.effective) else {
            unknown.push(json!([m.seat, m.project, m.family]));
            continue;
        };
        if !fresh {
            unknown.push(json!([m.seat, m.project, m.family]));
            continue;
        }
        let state = (input.verdict)(&m.seat);
        let turn = i64::from(state.as_deref() == Some(WORKING));
        let turn_word = if turn == 1 { "1" } else if state.is_some() { "0" } else { "?" };
        let source = format!("turn {turn_word} + {subs} subagent{}", if subs == 1 { "" } else { "s" });
        seats.push(json!([m.seat, m.project, m.family, turn + subs, 1 + effective.max(subs), source, 1 + effective]));
    }
    let mut families: Vec<(String, Value)> = Vec::new();
    for (key, mode, lanes) in input.families {
        let base = key.split('@').next().unwrap_or(key);
        let homed = key.contains('@');
        let idx = families.iter().position(|(b, _)| b == base);
        match (idx, homed) {
            (None, _) | (Some(_), false) => {
                let had = idx.and_then(|i| families[i].1.as_array().and_then(|a| a.get(1)).and_then(Value::as_i64));
                let total = match (had, *lanes) {
                    (None, l) => json!(l),
                    (Some(h), Some(l)) => json!(h + l),
                    (Some(h), None) => json!(h),
                };
                let entry = json!([mode, total]);
                match idx {
                    Some(i) => families[i].1 = entry,
                    None => families.push((base.to_string(), entry)),
                }
            }
            (Some(i), true) => {
                if let Some(add) = *lanes {
                    let arr = families[i].1.as_array_mut().expect("two-field entry");
                    let had = arr[1].as_i64().unwrap_or(0);
                    arr[1] = json!(had + add);
                }
            }
        }
    }
    let families: Map<String, Value> = families.into_iter().collect();
    let mut out = Map::new();
    out.insert("at".into(), json!(round1(input.now)));
    out.insert("seats".into(), Value::Array(seats));
    out.insert("unknown".into(), Value::Array(unknown));
    out.insert("families".into(), Value::Object(families));
    if let Some(waiting) = input.waiting {
        let (projects, seats) = waiting_maps(waiting, out["seats"].as_array().map_or(&[], Vec::as_slice));
        out.insert("waiting".into(), Value::Object(projects));
        out.insert("waiting_seats".into(), Value::Object(seats));
    }
    Value::Object(out)
}

/// A sampled seat's helpers: the count its `source` word names ("turn T + S subagents"), else its running total.
pub fn helpers_of(entry: &Value) -> Option<i64> {
    let said = entry.get(5).and_then(Value::as_str)
        .and_then(|src| src.split_once('+')?.1.split_whitespace().next()?.parse::<i64>().ok());
    said.or_else(|| entry.get(3).and_then(Value::as_i64)).map(|n| n.max(0))
}

/// One seat's use of its width over the samples that counted it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HelperUse {
    pub samples: u64,
    pub helpers: i64,
    pub width: i64,
    pub at_none: u64,
    pub at_width: u64,
}

/// Each seat's helpers against its width in the ledger's rows from `since` on: the ONE per-seat reading of how full a seat
/// kept its lanes. A row that does not parse, and a seat a row could not count, count nothing.
pub fn helper_use(ledger: &str, since: f64) -> BTreeMap<String, HelperUse> {
    let mut out: BTreeMap<String, HelperUse> = BTreeMap::new();
    for row in ledger.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        if row["at"].as_f64().is_none_or(|at| at < since) {
            continue;
        }
        for entry in row["seats"].as_array().into_iter().flatten() {
            let (Some(seat), Some(helpers), Some(lanes)) = (entry[0].as_str(), helpers_of(entry), entry[4].as_i64()) else { continue };
            let width = (lanes - 1).max(0); // its own lane is not a helper's
            let u = out.entry(seat.to_owned()).or_default();
            u.samples += 1;
            u.helpers += helpers;
            u.width += width;
            u.at_none += u64::from(helpers == 0);
            u.at_width += u64::from(width > 0 && helpers >= width);
        }
    }
    out
}

/// A seat allowed this many lanes or more has no real limit (an override such as 400 means "do not cap").
pub const NO_LIMIT_LANES: i64 = 100;

/// A sampled seat's own limit, its own lane counted: the seventh field, else (a row older than it) the fifth, where that
/// field cannot be what the seat ran instead. None is a limit the row does not say.
pub fn limit_of(entry: &Value) -> Option<i64> {
    if let Some(limit) = entry.get(6).and_then(Value::as_i64) {
        return Some(limit);
    }
    let (allowed, helpers) = (entry.get(4).and_then(Value::as_i64)?, helpers_of(entry)?);
    (allowed > 1 + helpers || helpers == 0).then_some(allowed)
}

/// The roll-up beside the ring: one row a half hour, kept [`HALF_HOURS_KEPT`] long, so a page can draw a week without
/// the ring's megabytes (which hold two to five days).
pub const HALF_HOURS: &str = "lane-half-hours.jsonl";
pub const HALF_HOUR_S: i64 = 1800;
/// Eight days: the week a page shows, and room before the next trim.
pub const HALF_HOURS_KEPT: usize = 8 * 48;

/// The start of the half hour a moment is in.
pub fn half_hour_of(at: f64) -> i64 { (at as i64).div_euclid(HALF_HOUR_S) * HALF_HOUR_S }

/// One seat's samples in a half hour, as sums: a mean is taken once, by who draws it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeatHalf {
    pub project: String,
    pub family: String,
    /// The samples that counted the seat.
    pub seen: i64,
    pub running: i64,
    /// The samples whose row says the seat's own limit, and those limits' sum; one with no real limit is in neither.
    pub limits: i64,
    pub limit: i64,
    /// The samples at which the seat had no real limit ([`NO_LIMIT_LANES`]).
    pub free: i64,
}

/// The samples of one half hour. `samples` 0 is a half hour nobody sampled, never one in which nothing ran.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HalfHour {
    pub at: i64,
    pub samples: i64,
    pub seats: BTreeMap<String, SeatHalf>,
    /// One board sample belongs to at most one asker. Not on old records.
    pub members: members::BySeat,
    /// Every recorded sample had a successful member scan. Does not assert continuous sampling.
    pub member_scan_complete: bool,
}

impl HalfHour {
    fn add(&mut self, row: &Value) {
        self.member_scan_complete = (self.samples == 0 || self.member_scan_complete)
            && row[members::COMPLETE] == true && row[MEMBER_LABEL].is_object() && row["seats"].is_array();
        self.samples += 1;
        let mut named = 0;
        for entry in row["seats"].as_array().into_iter().flatten() {
            let (Some(seat), Some(running)) = (entry[0].as_str(), entry[3].as_i64()) else {
                self.member_scan_complete = false;
                continue;
            };
            let s = self.seats.entry(seat.to_owned()).or_default();
            let project = entry[1].as_str().unwrap_or("");
            if s.seen > 0 && s.project != project {
                // A reassigned seat must not take members of the old project into the new one.
                self.members.remove(seat);
                self.member_scan_complete = false;
            }
            let raw = row[MEMBER_LABEL].get(seat);
            named += usize::from(raw.is_some());
            self.member_scan_complete &= members::fold(&mut self.members, seat, raw, running) && running >= 0 && entry[1].is_string();
            s.project = project.to_owned();
            s.family = entry[2].as_str().unwrap_or("").to_owned();
            s.seen += 1;
            s.running += running.max(0);
            match limit_of(entry) {
                Some(limit) if limit >= NO_LIMIT_LANES => s.free += 1,
                Some(limit) => {
                    s.limits += 1;
                    s.limit += limit.max(0);
                }
                None => {}
            }
        }
        self.member_scan_complete &= row[MEMBER_LABEL].as_object().is_some_and(|map| map.len() == named);
    }

    fn row(&self) -> Value {
        let seats: Vec<Value> = self.seats.iter().map(|(seat, s)| json!([seat, s.project, s.family, s.seen, s.running, s.limits, s.limit, s.free])).collect();
        let mut row = json!({"at": self.at, "samples": self.samples, "seats": seats});
        if self.member_scan_complete || !self.members.is_empty() { row[MEMBER_LABEL] = json!(self.members); }
        if self.member_scan_complete { row[members::COMPLETE] = Value::Bool(true); }
        row
    }

    fn read(row: &Value) -> Option<HalfHour> {
        let mut out = HalfHour { at: row["at"].as_i64()?, samples: row["samples"].as_i64()?, ..HalfHour::default() };
        out.member_scan_complete = out.samples > 0 && row[members::COMPLETE] == true && row[MEMBER_LABEL].is_object();
        for e in row["seats"].as_array()? {
            let n = |i: usize| e[i].as_i64().unwrap_or(0);
            let seat = SeatHalf {
                project: e[1].as_str()?.to_owned(),
                family: e[2].as_str()?.to_owned(),
                seen: n(3),
                running: n(4),
                limits: n(5),
                limit: n(6),
                free: n(7),
            };
            let name = e[0].as_str()?;
            out.member_scan_complete &= members::fold(&mut out.members, name, row[MEMBER_LABEL].get(name), seat.running)
                && e[4].is_i64() && seat.running >= 0 && seat.seen > 0 && seat.seen <= out.samples;
            if out.seats.insert(name.to_owned(), seat).is_some() { out.member_scan_complete = false; }
        }
        out.member_scan_complete &= row[MEMBER_LABEL].as_object().is_some_and(|map| map.keys().all(|k| out.seats.contains_key(k)));
        Some(out)
    }
}

/// Add ring rows to the half hours they fall in.
pub fn fold<'a>(halves: &mut BTreeMap<i64, HalfHour>, rows: impl IntoIterator<Item = &'a Value>) {
    for row in rows {
        let Some(at) = row["at"].as_f64().filter(|at| at.is_finite()) else { continue };
        let at = half_hour_of(at);
        halves.entry(at).or_insert_with(|| HalfHour { at, ..HalfHour::default() }).add(row);
    }
}

/// The roll-up's half hours; none where no roll-up was written yet.
pub fn half_hours(state_dir: &Path) -> std::io::Result<BTreeMap<i64, HalfHour>> {
    let text = match fleetd_infra::fs::read_regular(&state_dir.join(HALF_HOURS)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e),
    };
    // A broken line has no trustworthy timestamp. Keep the board's readable counts but
    // do not certify a scan from a damaged batch, even when other rows have valid marks.
    let mut damaged = false;
    let mut halves = BTreeMap::new();
    for line in text.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let Some(half) = serde_json::from_slice(line).ok().and_then(|row| HalfHour::read(&row)) else {
            damaged = true;
            continue;
        };
        damaged |= halves.insert(half.at, half).is_some();
    }
    if damaged { for half in halves.values_mut() { half.member_scan_complete = false; } }
    Ok(halves)
}

/// The ring's rows from `since` on, read back from its end as far as they reach, and the offset after the last whole one.
/// `file` is the opened ring, `len` its length then.
pub fn rows_since(file: &mut std::fs::File, len: u64, since: i64) -> std::io::Result<(Vec<Value>, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let at_of = |row: &Value| row["at"].as_f64().map(half_hour_of);
    let mut back = 512 << 10;
    loop {
        let start = len.saturating_sub(back);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        Read::by_ref(file).take(len - start).read_to_end(&mut bytes)?;
        let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let first = if start == 0 { 0 } else { bytes[..end].iter().position(|b| *b == b'\n').map_or(end, |i| i + 1) };
        let oldest = bytes[first..end].split(|b| *b == b'\n').find_map(|l| at_of(&serde_json::from_slice(l).ok()?));
        if start > 0 && oldest.is_none_or(|at| at >= since) {
            back *= 4;
            continue;
        }
        let mut damaged = false;
        let mut rows = Vec::new();
        for line in bytes[first..end].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(row) = serde_json::from_slice::<Value>(line) else { damaged = true; continue };
            let Some(at) = at_of(&row) else { damaged = true; continue };
            if at >= since { rows.push(row); }
        }
        if damaged {
            for row in &mut rows {
                if let Some(map) = row.as_object_mut() { map.remove(members::COMPLETE); }
            }
        }
        return Ok((rows, start + end as u64));
    }
}

/// Write the half hours that ended since the roll-up's last row; the first time, every one the ring still holds. The
/// half hour before this one always gets its row, with no samples when there were none, so each is read back once.
fn roll_up(state_dir: &Path, now: f64) -> std::io::Result<()> {
    let open = half_hour_of(now);
    let path = state_dir.join(HALF_HOURS);
    let last = match fleetd_infra::fs::read_no_follow(&path, 64 << 10, true) {
        Ok((tail, _)) => tail.split(|b| *b == b'\n').rev().find_map(|l| serde_json::from_slice::<Value>(l).ok()?["at"].as_i64()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if last.is_some_and(|at| at >= open - HALF_HOUR_S) {
        return Ok(());
    }
    let since = last.map_or(i64::MIN, |at| at + HALF_HOUR_S);
    let mut ring = open_no_follow(&state_dir.join(LEDGER), std::fs::OpenOptions::new().read(true), true)?;
    let len = ring.metadata()?.len();
    let (rows, _) = rows_since(&mut ring, len, since)?;
    let mut ended = BTreeMap::new();
    fold(&mut ended, rows.iter().filter(|r| r["at"].as_f64().is_some_and(|at| half_hour_of(at) < open)));
    ended.entry(open - HALF_HOUR_S).or_insert_with(|| HalfHour { at: open - HALF_HOUR_S, ..HalfHour::default() });
    let mut kept = half_hours(state_dir)?;
    kept.extend(ended);
    let text: String = kept.values().skip(kept.len().saturating_sub(HALF_HOURS_KEPT)).map(|h| format!("{}\n", h.row())).collect();
    fleetd_infra::fs::replace_atomic(&path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| std::io::Error::other(e.to_string()))
}

fn round1(x: f64) -> f64 { (x * 10.0).round() / 10.0 }

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Hour {
    /// The hour's own start, as the ledger's `at` reads it.
    pub at: f64,
    /// Minutes with a free place beside a ready row.
    pub count: u64,
    /// Minutes the hour holds.
    pub minutes: u64,
    /// Minutes whose waiting did not read: unknown, never counted as 0.
    pub unknown: u64,
    /// The hour's own wall clock in the zone the number is drawn in (`6 PM`): the reader draws what the number says.
    pub when: String,
    /// Why minutes went unknown, when any did.
    pub why: String,
}

pub fn free_beside(rows: &[&Value], project: Option<&str>, from: f64, span: f64, zone: &fleetd_infra::time::Zone) -> Vec<Hour> {
    let mut out: Vec<Hour> = Vec::new();
    for row in rows {
        let Some(at) = row.get("at").and_then(Value::as_f64) else { continue };
        if !(from..from + span).contains(&at) {
            continue;
        }
        // One hour per ledger row: the local hour that contains the minute, in the zone the number is drawn in.
        // `at` is a UTC second; the wall clock it names is `at + offset`, and the hour's own start converts back.
        let at_i = at as i64;
        let at = zone.wall_to_utc((at_i + zone.offset_at(at_i)).div_euclid(3600) * 3600) as f64;
        let hour = out.iter().position(|h| h.at == at).unwrap_or_else(|| {
            out.push(Hour { at, ..Hour::default() });
            out.len() - 1
        });
        let hour = &mut out[hour];
        hour.minutes += 1;
        if hour.when.is_empty() {
            hour.when = zone.clock_12h(at as i64);
        }
        match beside(row.get("seats"), row.get("waiting"), project) {
            Some(counted) => hour.count += u64::from(counted),
            None => {
                hour.unknown += 1;
                if hour.why.is_empty() {
                    hour.why = "the waiting rows did not read on these minutes".into();
                }
            }
        }
    }
    out.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
    out
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectHour {
    /// UTC hour start (epoch seconds, multiple of 3600).
    pub at: i64,
    pub project: String,
    /// Sampled minutes in this hour with ready rows (`waiting[project] > 0`) beside a free place (`running < available`).
    pub ready_beside_free_min: u64,
    /// Largest ready-row count seen beside a free place in this hour.
    pub peak_ready: i64,
    /// Longest consecutive run of sampled minutes in this hour with ready rows beside a free place.
    pub longest_wait_min: u64,
    /// Total sampled minutes in this hour.
    pub minutes: u64,
    /// Sampled minutes whose `waiting` map did not read (UNKNOWN, never 0).
    pub unknown: u64,
}

/// Per-hour, per-project ready rows beside a free place and longest consecutive wait from `lane-capacity.jsonl`
/// (`at >= since`). One pass over the ledger; unread `waiting` minutes count as `unknown`, never 0.
pub fn free_beside_hours(ledger: &str, since: f64) -> Vec<ProjectHour> {
    let mut by_hour: BTreeMap<i64, Vec<(f64, Value)>> = BTreeMap::new();
    for row in ledger.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        let Some(at) = row.get("at").and_then(Value::as_f64).filter(|a| a.is_finite() && *a >= since) else {
            continue;
        };
        let hour = (at as i64).div_euclid(3600) * 3600;
        by_hour.entry(hour).or_default().push((at, row));
    }
    let mut out = Vec::new();
    for (hour, mut rows) in by_hour {
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut projects: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (_, row) in &rows {
            for entry in row["seats"].as_array().into_iter().flatten() {
                if let Some(p) = entry.get(1).and_then(Value::as_str).filter(|p| !p.is_empty()) {
                    projects.insert(p.to_owned());
                }
            }
        }
        if projects.is_empty() {
            continue;
        }
        let mut acc: BTreeMap<String, (ProjectHour, u64)> = projects
            .into_iter()
            .map(|p| (p.clone(), (ProjectHour { at: hour, project: p, ..ProjectHour::default() }, 0)))
            .collect();
        for (_, row) in &rows {
            let mut free_proj: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
            for entry in row["seats"].as_array().into_iter().flatten() {
                if entry[3].as_i64().zip(entry[4].as_i64()).is_some_and(|(run, avail)| run < avail) {
                    if let Some(p) = entry.get(1).and_then(Value::as_str).filter(|p| !p.is_empty()) {
                        free_proj.insert(p);
                    }
                }
            }
            let waiting = row.get("waiting").and_then(Value::as_object);
            for (proj, (ph, streak)) in &mut acc {
                ph.minutes += 1;
                match waiting.and_then(|m| waiting_of(m, proj)) {
                    Some(ready) => {
                        if ready > 0 && free_proj.contains(proj.as_str()) {
                            ph.ready_beside_free_min += 1;
                            ph.peak_ready = ph.peak_ready.max(ready);
                            *streak += 1;
                            ph.longest_wait_min = ph.longest_wait_min.max(*streak);
                        } else {
                            *streak = 0;
                        }
                    }
                    None => {
                        ph.unknown += 1;
                        *streak = 0;
                    }
                }
            }
        }
        out.extend(acc.into_values().map(|(ph, _)| ph));
    }
    out
}

pub fn record(state_dir: &Path, row: &Value, max_bytes: u64) -> bool {
    let path = state_dir.join(LEDGER);
    let lock_path = state_dir.join(format!("{LEDGER}.lock"));
    let Ok(_guard) = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(5), Duration::from_millis(20)) else {
        return false;
    };
    let named = members::sample(state_dir, row);
    let mut line = serde_json::to_string(named.as_ref().unwrap_or(row)).unwrap_or_default();
    line.push('\n');
    let wrote = (|| -> std::io::Result<()> {
        let mut f = open_no_follow(&path, std::fs::OpenOptions::new().create(true).append(true), false)?;
        f.write_all(line.as_bytes())?;
        drop(f);
        if std::fs::metadata(&path)?.len() > max_bytes {
            trim(&path, max_bytes / 2)?;
        }
        Ok(())
    })();
    // A roll-up that did not write is tried again by the next sample; the sample itself stands.
    if let Some(at) = row["at"].as_f64().filter(|_| wrote.is_ok()) {
        let _ = roll_up(state_dir, at);
    }
    wrote.is_ok()
}

/// Rewrite the ledger keeping its newest whole lines within `keep_bytes` (a new file renamed over the old, so a reader's
/// fold sees the new inode and reads its bound from the end).
fn trim(path: &Path, keep_bytes: u64) -> std::io::Result<()> {
    let data = fleetd_infra::fs::read_regular(path)?;
    let keep = keep_bytes.min(data.len() as u64) as usize;
    let mut tail = &data[data.len() - keep..];
    if keep < data.len() && !tail.is_empty() {
        tail = match tail.iter().position(|b| *b == b'\n') {
            Some(cut) => &tail[cut + 1..],
            None => &[],
        };
    }
    fleetd_infra::fs::replace_atomic(path, tail, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| std::io::Error::other(e.to_string()))
}
