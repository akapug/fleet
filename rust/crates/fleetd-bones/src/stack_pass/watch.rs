
use super::{fmt_g, LayerState, MeterReading, StackItem, RESIDENTS_RING_MAX};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::json::{decode, encode, py_eq_int};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;


pub const BREACH_PARTS: [&str; 2] = ["land", "release"];

#[derive(Clone, Debug)]
pub struct BreachSettings {
    pub lead_seat: String,
    pub meter_seat: String,
    pub land_path_seat: String,
    pub wake_min: f64,
    pub repeat_min: f64,
    pub escalate_after_repeats: usize,
    pub escalation_chain: Vec<String>,
    pub act_grace_min: f64,
    pub task_grace_max_h: f64,
    pub stop_guard_unanswered_min: f64,
    pub higher: Option<String>,
}

impl Default for BreachSettings {
    fn default() -> Self {
        Self {
            lead_seat: String::new(),
            meter_seat: String::new(),
            land_path_seat: String::new(),
            wake_min: 10.0,
            repeat_min: 30.0,
            escalate_after_repeats: 2,
            escalation_chain: Vec::new(),
            act_grace_min: 20.0,
            task_grace_max_h: 4.0,
            stop_guard_unanswered_min: 15.0,
            higher: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BreachDelivery {
    pub kind: String,
    pub target: String,
    pub key: String,
    pub text: String,
    #[serde(default)]
    pub at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BreachEpisode {
    pub id: String,
    pub owner: String,
    pub since: f64,
    pub sent: Vec<BreachDelivery>,
    #[serde(default)]
    pub receipt_at: f64,
    #[serde(default)]
    pub grace_until: f64,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub pending: Option<BreachDelivery>,
}

fn norm_seat(s: &str) -> String {
    s.trim().trim_start_matches('@').to_ascii_lowercase()
}

/// First choice for a land breach, before the ordinary stack lead (stack_breaches.py `_owner`).
pub(super) fn land_owner(path: &str, meter: &str) -> Option<String> {
    [path, meter].into_iter().map(norm_seat).find(|s| !s.is_empty())
}

pub struct BreachEpisodes {
    pub settings: BreachSettings,
    pub path: Option<PathBuf>,
    pub rows: BTreeMap<String, BreachEpisode>,
    pub clears: BTreeMap<String, BreachDelivery>,
    clear_cursor: String,
    pub view: BTreeMap<String, MeterReading>,
    pub lead: String,
    pub scores: BTreeMap<String, BTreeMap<String, f64>>,
    pub error: Option<String>,
    pub unread: bool,
}

impl BreachEpisodes {
    pub fn open(settings: BreachSettings, path: Option<PathBuf>) -> Self {
        let mut ep = Self {
            settings,
            path: path.clone(),
            rows: BTreeMap::new(),
            clears: BTreeMap::new(),
            clear_cursor: String::new(),
            view: BTreeMap::new(),
            lead: String::new(),
            scores: BTreeMap::new(),
            error: None,
            unread: false,
        };
        if let Some(p) = path {
            match read_regular(&p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    ep.unread = true;
                    ep.error = Some(format!("breach state unreadable: {e}"));
                }
                Ok(b) => match decode::<Value>(&b) {
                    Ok(doc) => {
                        if py_eq_int(doc.get("v"), 1) {
                            if let Ok(rows) = serde_json::from_value::<
                                BTreeMap<String, BreachEpisode>,
                            >(
                                doc.get("episodes").cloned().unwrap_or(json!({}))
                            ) {
                                if let Ok(clears) = serde_json::from_value::<
                                    BTreeMap<String, BreachDelivery>,
                                >(
                                    doc.get("clears").cloned().unwrap_or(json!({}))
                                ) {
                                    ep.rows = rows;
                                    ep.clears = clears;
                                    return ep;
                                }
                            }
                        }
                        ep.unread = true;
                        ep.error = Some("breach state unreadable: invalid v1 document".into());
                    }
                    Err(e) => {
                        ep.unread = true;
                        ep.error = Some(format!("breach state unreadable: {e}"));
                    }
                },
            }
        }
        ep
    }

    fn save(&mut self) -> bool {
        if self.unread {
            return false;
        }
        if let Some(p) = &self.path {
            let doc = json!({"v": 1, "episodes": self.rows, "clears": self.clears});
            match encode(&doc).map_err(|e| e.to_string()).and_then(|bytes| {
                replace_atomic(p, &bytes, ReplaceOptions { mode: 0o600 })
                    .map_err(|e| e.to_string())
            }) {
                Ok(()) => self.error = None,
                Err(e) => {
                    self.error = Some(format!("breach state not saved: {e}"));
                    return false;
                }
            }
        }
        true
    }

    fn owner_for(&self, part: &str, lead: &str) -> String {
        let path = if part == "land" { self.settings.land_path_seat.as_str() } else { "" };
        land_owner(path, &self.settings.meter_seat).unwrap_or_else(|| lead.to_owned())
    }

    fn targets(&self, owner: &str, lead: &str) -> Vec<String> {
        let repeats = self.settings.escalate_after_repeats.max(1);
        let mut out = vec![owner.to_string(); repeats.saturating_sub(1)];
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for cand in std::iter::once(lead.to_string())
            .chain(self.settings.escalation_chain.iter().map(|s| norm_seat(s)))
        {
            if !cand.is_empty() && cand != owner && seen.insert(cand.clone()) {
                out.push(cand);
            }
        }
        if let Some(h) = &self.settings.higher {
            if !h.is_empty() {
                out.push(h.clone());
            }
        }
        if out.is_empty() {
            out.push(owner.to_string());
        }
        out
    }

    fn recover(&mut self, part: &str, evidence: &str) -> bool {
        let Some(row) = self.rows.remove(part) else {
            return true;
        };
        let mut escalated: Vec<String> = Vec::new();
        for x in row.sent.iter().chain(row.pending.iter()) {
            if x.target != row.owner && !escalated.contains(&x.target) {
                escalated.push(x.target.clone());
            }
        }
        for (n, target) in escalated.into_iter().enumerate() {
            let key = format!("{}/clear/{n}", row.id);
            self.clears.insert(
                key.clone(),
                BreachDelivery {
                    kind: "clear".into(),
                    target,
                    key,
                    text: format!("{} cleared: {evidence}.", row.id),
                    at: 0.0,
                },
            );
        }
        if let Some(p) = row.pending {
            if p.kind == "clear" {
                self.clears.insert(p.key.clone(), p);
            }
        }
        self.save()
    }

    pub fn observe<S>(&mut self, readings: &BTreeMap<String, MeterReading>, now: f64, mut send: S)
    where
        S: FnMut(&BreachDelivery, f64) -> Option<String>,
    {
        let lead = {
            let l = norm_seat(&self.settings.lead_seat);
            if !l.is_empty() {
                l
            } else {
                norm_seat(&self.settings.meter_seat)
            }
        };
        self.view = readings.clone();
        self.lead = lead.clone();
        if self.unread {
            return;
        }
        for part in BREACH_PARTS {
            let reading = readings.get(part);
            if self.rows.contains_key(part) && reading.is_some_and(|r| r.state == LayerState::Ok) {
                let text = reading.map_or("", |r| r.text.as_str()).to_string();
                let _ = self.recover(part, &text);
            }
            let Some(reading) = reading.filter(|r| r.state == LayerState::Broken) else {
                continue;
            };
            if !self.rows.contains_key(part) {
                let owner = self.owner_for(part, &lead);
                if owner.is_empty() {
                    continue;
                }
                let id = format!("stack/breach/{part}/{}", (now * 1000.0).round() as i64);
                self.rows.insert(
                    part.to_string(),
                    BreachEpisode {
                        id,
                        owner,
                        since: now,
                        sent: Vec::new(),
                        receipt_at: 0.0,
                        grace_until: 0.0,
                        task: None,
                        pending: None,
                    },
                );
                if !self.save() {
                    continue;
                }
            }
            let pending = {
                let row = self.rows.get(part).expect("inserted");
                if let Some(p) = &row.pending {
                    Some(p.clone())
                } else {
                    let ready = match row.sent.last() {
                        Some(last) => last.at + self.settings.repeat_min * 60.0,
                        None => row.since + self.settings.wake_min * 60.0,
                    };
                    if now < ready.max(row.grace_until) {
                        None
                    } else {
                        let targets = self.targets(&row.owner, &lead);
                        if row.sent.len() >= targets.len() {
                            None
                        } else {
                            let n = row.sent.len() + 1;
                            let target = targets[n - 1].clone();
                            let esc = if target != row.owner {
                                format!(", escalated from {}", row.owner)
                            } else {
                                String::new()
                            };
                            let text = format!(
                                "{part}: {}; unresolved for {}m (notice {n}{esc}). Route a named cure or report its blocker; add a clocked task with `--ref {}`.",
                                reading.text,
                                ((now - row.since) / 60.0).floor() as i64,
                                row.id
                            );
                            Some(BreachDelivery {
                                kind: "ask".into(),
                                target,
                                key: format!("{}/{n}", row.id),
                                text,
                                at: 0.0,
                            })
                        }
                    }
                }
            };
            let Some(mut p) = pending else {
                continue;
            };
            if let Some(row) = self.rows.get_mut(part) {
                row.pending = Some(p.clone());
            }
            if !self.save() {
                continue;
            }
            if let Some(err) = send(&p, now) {
                self.error = Some(format!("{part} alarm: {err}"));
                continue;
            }
            p.at = now;
            if let Some(row) = self.rows.get_mut(part) {
                row.pending = None;
                row.sent.push(p);
            }
            let _ = self.save();
        }
        let next_key = self
            .clears
            .keys()
            .find(|k| k.as_str() > self.clear_cursor.as_str())
            .or_else(|| self.clears.keys().next())
            .cloned();
        if let Some(key) = next_key {
            self.clear_cursor = key.clone();
            if let Some(p) = self.clears.get(&key).cloned() {
                if let Some(err) = send(&p, now) {
                    self.error = Some(format!("{key}: {err}"));
                } else {
                    self.clears.remove(&key);
                    let _ = self.save();
                }
            }
        }
    }

    pub fn answer(
        &mut self,
        seat: &str,
        part: &str,
        eid: &str,
        receipt_at: f64,
        now: f64,
        task: Option<String>,
    ) -> bool {
        let seat = norm_seat(seat);
        let Some(row) = self.rows.get_mut(part) else {
            return false;
        };
        if row.owner != seat || row.sent.is_empty() || row.id != eid {
            return false;
        }
        let floor_after = row.sent[0].at.max(row.receipt_at);
        if !(floor_after < receipt_at && receipt_at <= now) {
            return false;
        }
        row.receipt_at = receipt_at;
        row.grace_until = receipt_at + self.settings.act_grace_min * 60.0;
        row.task = task;
        self.save()
    }

    pub fn stop_reason(&self, seat: &str, now: f64) -> Option<String> {
        if self.unread {
            return None;
        }
        let seat = norm_seat(seat);
        let mut due = Vec::new();
        let mut ids = Vec::new();
        for (part, row) in &self.rows {
            let Some(reading) = self.view.get(part) else {
                continue;
            };
            if row.owner == seat && !row.sent.is_empty() && reading.state == LayerState::Broken {
                let since = row.sent[0].at.max(row.receipt_at);
                let limit = (since + self.settings.stop_guard_unanswered_min * 60.0)
                    .max(row.grace_until);
                if now >= limit {
                    due.push(format!(
                        "{} unanswered {}m: {}",
                        row.id,
                        ((now - since) / 60.0).floor() as i64,
                        reading.text
                    ));
                    ids.push(row.id.clone());
                }
            }
        }
        if due.is_empty() {
            return None;
        }
        let refs = ids
            .iter()
            .map(|id| format!("--ref {id}"))
            .collect::<Vec<_>>()
            .join(" ");
        Some(format!(
            "{}. Before a quiet ending, route a named cure: `fab task add \"<cure>\" --act \"<next step>\" --due <when> --owner <seat> {refs}` (published by you, with the id as a --ref, not in the title); a row that already carries the ref answers when you hand it to another owner. A blocker statement does not answer this guard.",
            due.join("; ")
        ))
    }
}


const MB: f64 = 1024.0 * 1024.0;
/// Linux kernel `USER_HZ` (`sysconf(_SC_CLK_TCK)`): converts `/proc/<pid>/stat` start ticks to seconds.
const CLK_TCK: f64 = 100.0;

#[derive(Clone, Debug)]
pub struct ResidentSettings {
    pub read_window_s: f64,
    pub read_mbps: f64,
    /// `stack.hub.hook_start_grace_s` (default 420): kernel age of a resident unit's oldest live process before
    /// `resident read rate` is judged, keeping post-start warm-up bursts out of the window (0 = from start).
    pub read_warmup_s: f64,
    pub write_mbps: f64,
    pub growth_window_s: f64,
    pub growth_min_s: f64,
    pub growth_floor_s: f64,
    pub growth_mb_h: f64,
    pub growth_warmup_s: f64,
    pub call_cores_pct: f64,
}

impl Default for ResidentSettings {
    fn default() -> Self {
        super::look::LookSettings::defaults().residents
    }
}

/// One process's paired `(status VmRSS kB, smaps_rollup Rss kB)` read between two reads of its own start ticks.
type ResidentProcMem = (Option<u64>, Option<u64>);
/// One process's paired `(rchar, wchar)` from `/proc/<pid>/io` read between two reads of its own start ticks.
type ResidentProcIo = (Option<u64>, Option<u64>);
/// Per-process `(pid, start_ticks) -> (rchar, wchar)` map for one resident unit look.
type ResidentProcIoMap = BTreeMap<(u32, u64), ResidentProcIo>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentUnitSample {
    pub identity: Option<Vec<(u32, u64)>>,
    pub rchar: Option<u64>,
    pub rss_kb: Option<u64>,
    pub smaps_rss_kb: Option<u64>,
    pub wchar: Option<u64>,
    #[allow(clippy::type_complexity)]
    pub procs: Option<BTreeMap<(u32, u64), (Option<u64>, Option<u64>)>>,
    /// Per-process `(pid, start_ticks) -> (rchar, wchar)` read between two reads of that process's own start ticks so a
    /// short-lived helper churning in the unit never drops or resets a stable resident's IO counter series. `None` only
    /// for legacy struct literals.
    #[allow(clippy::type_complexity)]
    pub proc_io: Option<BTreeMap<(u32, u64), (Option<u64>, Option<u64>)>>,
}

#[derive(Clone, Debug)]
pub struct ResidentSnapshot {
    pub at: f64,
    pub cores: usize,
    pub residents: Option<BTreeMap<String, ResidentUnitSample>>,
    pub call_usec: Option<BTreeMap<String, u64>>,
    pub call_tracked: Option<Vec<String>>,
    pub uptime_s: Option<f64>,
}

/// Per-unit `(window_rate, short_or_smaps_rate, span_s)` derived by `ResidentState`.
pub type ResidentRateMap = BTreeMap<String, (Option<f64>, Option<f64>, f64)>;

#[derive(Clone, Debug, PartialEq)]
pub struct ResidentGrowth {
    pub mb_h: Option<f64>,
    pub smaps_mbh: Option<f64>,
    pub span: f64,
    pub pid: Option<u32>,
    pub floors: usize,
    pub peak_mb: Option<f64>,
}

/// Snapshot of cumulative isolated check-child counters (`fleetd_infra::child::check_children`) taken on one hub look.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckChildrenSample {
    pub runs: u64,
    pub rchar: u64,
    pub wchar: u64,
    pub unknown_io: u64,
    pub fallback_runs: u64,
    pub by_label: BTreeMap<String, u64>,
}

impl CheckChildrenSample {
    pub fn from_rows(rows: &[fleetd_infra::child::CheckChildIo]) -> Self {
        let mut out = Self::default();
        for row in rows {
            out.runs = out.runs.saturating_add(row.runs);
            out.rchar = out.rchar.saturating_add(row.rchar);
            out.wchar = out.wchar.saturating_add(row.wchar);
            out.unknown_io = out.unknown_io.saturating_add(row.unknown_io);
            out.fallback_runs = out.fallback_runs.saturating_add(row.fallback_runs);
            if row.runs > 0 {
                *out.by_label.entry(row.label.clone()).or_insert(0) += row.runs;
            }
        }
        out
    }
}

/// Windowed check-children I/O rate derived over the same `read_window_s` span as `resident read rate`.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckChildrenRate {
    pub read_mbps: f64,
    pub write_mbps: f64,
    pub span_s: f64,
    pub window_runs: u64,
    pub window_unknown_io: u64,
    pub window_fallback_runs: u64,
    pub window_by_label: BTreeMap<String, u64>,
    pub total_runs: u64,
    pub total_fallback_runs: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ResidentState {
    pub ring: Vec<(f64, BTreeMap<String, ResidentUnitSample>)>,
    pub last_call_at: Option<f64>,
    pub last_call_usec: Option<BTreeMap<String, u64>>,
    pub resident_read: Option<ResidentRateMap>,
    pub resident_write: Option<ResidentRateMap>,
    pub resident_growth: Option<BTreeMap<String, ResidentGrowth>>,
    pub call_cores: Option<(f64, Option<f64>, usize, Option<usize>)>,
    pub cores: usize,
    pub has_call_usec: bool,
    pub check_ring: Vec<(f64, CheckChildrenSample)>,
    pub check_io: Option<CheckChildrenRate>,
}

fn floor_slope_bounded(
    points: &[(f64, f64)],
    window: f64,
    min_x: f64,
    end: f64,
) -> (Option<f64>, usize, Option<f64>) {
    if points.is_empty() {
        return (None, 0, None);
    }
    let mut peak = f64::NEG_INFINITY;
    for &(_, y) in points {
        if !y.is_finite() {
            return (None, 0, None);
        }
        peak = peak.max(y);
    }
    if window <= 0.0 || !window.is_finite() || !end.is_finite() || !min_x.is_finite() || end <= min_x {
        return (None, 0, Some(peak));
    }
    let full = ((end - min_x) / window).floor() as i64;
    if full < 3 {
        return (None, 0, Some(peak));
    }
    let cutoff = (full as f64) * window;
    let mut least: BTreeMap<i64, f64> = BTreeMap::new();
    for &(x, y) in points {
        if !x.is_finite() {
            continue;
        }
        let dx = end - x;
        if dx >= 0.0 && dx < cutoff {
            let slot = (dx / window).floor() as i64;
            least
                .entry(slot)
                .and_modify(|cur| {
                    if y < *cur {
                        *cur = y;
                    }
                })
                .or_insert(y);
        }
    }
    let mut found: Vec<(f64, f64)> = least
        .into_iter()
        .map(|(slot, y)| (end - (slot as f64 + 0.5) * window, y))
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    let n = found.len();
    if n < 3 {
        return (None, n, Some(peak));
    }
    let nf = n as f64;
    let mx = found.iter().map(|(x, _)| *x).sum::<f64>() / nf;
    let my = found.iter().map(|(_, y)| *y).sum::<f64>() / nf;
    let sxx: f64 = found.iter().map(|(x, _)| (x - mx).powi(2)).sum();
    if sxx == 0.0 {
        return (None, n, Some(peak));
    }
    let sxy: f64 = found.iter().map(|(x, y)| (x - mx) * (y - my)).sum();
    (Some(sxy / sxx), n, Some(peak))
}

pub fn floor_slope(points: &[(f64, f64)], window: f64) -> (Option<f64>, usize, Option<f64>) {
    if points.is_empty() {
        return (None, 0, None);
    }
    let (mut min_x, mut end) = (f64::INFINITY, f64::NEG_INFINITY);
    for &(x, _) in points {
        min_x = min_x.min(x);
        end = end.max(x);
    }
    floor_slope_bounded(points, window, min_x, end)
}

fn sample_procs(s: &ResidentUnitSample) -> BTreeMap<(u32, u64), ResidentProcMem> {
    if let Some(m) = &s.procs {
        return m.clone();
    }
    let mut out = BTreeMap::new();
    if let Some(ids) = &s.identity {
        if ids.len() == 1 {
            out.insert(ids[0], (s.rss_kb, s.smaps_rss_kb));
        }
    }
    out
}

fn sample_proc_mem(s: &ResidentUnitSample, key: (u32, u64)) -> Option<ResidentProcMem> {
    if let Some(m) = &s.procs {
        return m.get(&key).copied();
    }
    if s.identity.as_deref() == Some(&[key]) {
        return Some((s.rss_kb, s.smaps_rss_kb));
    }
    None
}

fn rate_of(rows: &[(f64, Option<u64>)], since: f64) -> (Option<f64>, f64) {
    let use_rows: Vec<(f64, u64)> = rows
        .iter()
        .filter_map(|(at, v)| (*at >= since).then_some((*at, (*v)?)))
        .collect();
    if use_rows.len() < 2 {
        return (None, 0.0);
    }
    let first = use_rows[0];
    let last = *use_rows.last().expect("len >= 2");
    if last.0 <= first.0 {
        return (None, 0.0);
    }
    let span = last.0 - first.0;
    (Some((last.1 as f64 - first.1 as f64) / span), span)
}

fn mbps_of(rows: &[(f64, Option<u64>)], since: f64) -> (Option<f64>, Option<f64>, f64) {
    let (long, span) = rate_of(rows, since);
    let (short, _) = rate_of(&rows[rows.len().saturating_sub(2)..], since);
    (long.map(|v| v / MB), short.map(|v| v / MB), span)
}

/// Per-process monotonic counter rate over an unbroken unit episode at or after `since`: sums each `(pid, start_ticks)`
/// process's `last - first` delta across its observations in the window without letting transient child spawns/exits
/// wipe the series or introduce negative deltas. Returns `(bytes_per_s, max_individual_process_span_s)`.
fn rate_of_procs(
    rows: &[(f64, &ResidentProcIoMap)],
    since: f64,
    pick: fn(ResidentProcIo) -> Option<u64>,
) -> (Option<f64>, f64) {
    let mut bounds: BTreeMap<(u32, u64), (f64, u64, f64, u64)> = BTreeMap::new();
    for &(at, procs) in rows {
        if at < since {
            continue;
        }
        for (&key, &io) in procs {
            let Some(v) = pick(io) else { continue };
            bounds
                .entry(key)
                .and_modify(|entry| {
                    entry.2 = at;
                    entry.3 = v;
                })
                .or_insert((at, v, at, v));
        }
    }
    let mut min_at = f64::INFINITY;
    let mut max_at = f64::NEG_INFINITY;
    let mut max_proc_span = 0.0_f64;
    let mut total_bytes = 0.0_f64;
    for (first_at, first_v, last_at, last_v) in bounds.into_values() {
        if last_at <= first_at {
            continue;
        }
        min_at = min_at.min(first_at);
        max_at = max_at.max(last_at);
        max_proc_span = max_proc_span.max(last_at - first_at);
        total_bytes += last_v.saturating_sub(first_v) as f64;
    }
    let span = max_at - min_at;
    if max_proc_span <= 0.0 || span <= 0.0 || !span.is_finite() {
        return (None, 0.0);
    }
    (Some(total_bytes / span), max_proc_span)
}

fn mbps_of_procs(
    rows: &[(f64, &ResidentProcIoMap)],
    since: f64,
    pick: fn(ResidentProcIo) -> Option<u64>,
) -> (Option<f64>, Option<f64>, f64) {
    let (long, span) = rate_of_procs(rows, since, pick);
    let (short, _) = rate_of_procs(&rows[rows.len().saturating_sub(2)..], since, pick);
    (long.map(|v| v / MB), short.map(|v| v / MB), span)
}

/// Earliest wall timestamp whose read-rate samples count for `cur`: the kernel start of the unit's oldest live
/// process plus `warmup_s`. Using the oldest live process keeps a fresh resident's startup reads out of the window
/// without exempting short-lived or runaway children spawned inside an already-warmed resident. Returns
/// `f64::NEG_INFINITY` when `warmup_s <= 0` or kernel uptime is absent (synthetic snapshots).
fn unit_read_warm_from(cur: &ResidentUnitSample, uptime_s: Option<f64>, now: f64, warmup_s: f64) -> f64 {
    if warmup_s <= 0.0 {
        return f64::NEG_INFINITY;
    }
    let Some(up) = uptime_s.filter(|u| u.is_finite() && *u >= 0.0) else {
        return f64::NEG_INFINITY;
    };
    let oldest_start = cur
        .proc_io
        .as_ref()
        .and_then(|m| m.keys().map(|&(_, st)| st).min())
        .or_else(|| cur.identity.as_ref().and_then(|ids| ids.iter().map(|&(_, st)| st).min()));
    let Some(start_ticks) = oldest_start else {
        return f64::NEG_INFINITY;
    };
    let age_s = up - (start_ticks as f64 / CLK_TCK);
    if age_s >= 0.0 {
        (now - age_s) + warmup_s
    } else {
        f64::NEG_INFINITY
    }
}

impl ResidentState {
    pub fn derive(&mut self, snap: &ResidentSnapshot, settings: &ResidentSettings) {
        self.cores = snap.cores.max(1);
        self.has_call_usec = snap.call_usec.is_some();
        if let Some(res) = &snap.residents {
            self.ring.push((snap.at, res.clone()));
            let keep_s = settings.read_window_s.max(settings.growth_window_s);
            self.ring.retain(|(at, _)| snap.at - *at <= keep_s);
            if self.ring.len() > RESIDENTS_RING_MAX {
                let drop_n = self.ring.len() - RESIDENTS_RING_MAX;
                self.ring.drain(0..drop_n);
            }
            let now = snap.at;
            let mut read = BTreeMap::new();
            let mut write = BTreeMap::new();
            let mut growth = BTreeMap::new();
            for (unit, cur_sample) in res {
                let since = now - settings.read_window_s;
                let read_since = since.max(unit_read_warm_from(
                    cur_sample,
                    snap.uptime_s,
                    now,
                    settings.read_warmup_s,
                ));
                if cur_sample.proc_io.is_some() {
                    let mut series: Vec<(f64, &ResidentProcIoMap)> = Vec::new();
                    for (at, map) in &self.ring {
                        let Some(got) = map.get(unit).and_then(|s| s.proc_io.as_ref()) else {
                            series.clear();
                            continue;
                        };
                        if got.is_empty() {
                            series.clear();
                            continue;
                        }
                        if series
                            .last()
                            .is_some_and(|(_, prev)| !prev.keys().any(|k| got.contains_key(k)))
                        {
                            series.clear();
                        }
                        series.push((*at, got));
                    }
                    read.insert(unit.clone(), mbps_of_procs(&series, read_since, |(r, _)| r));
                    let current = series.last().is_some_and(|(_, cur)| {
                        if !cur.values().any(|&(_, w)| w.is_some()) {
                            return false;
                        }
                        let prior = &series[..series.len().saturating_sub(1)];
                        cur.iter().all(|(k, &(_, w))| {
                            w.is_some()
                                || !prior.iter().any(|(_, m)| m.get(k).is_some_and(|&(_, pw)| pw.is_some()))
                        })
                    });
                    write.insert(
                        unit.clone(),
                        if current {
                            mbps_of_procs(&series, since, |(_, w)| w)
                        } else {
                            (None, None, 0.0)
                        },
                    );
                } else {
                    let mut series: Vec<(f64, &ResidentUnitSample)> = Vec::new();
                    for (at, map) in &self.ring {
                        match map.get(unit) {
                            None => series.clear(),
                            Some(got) => {
                                if series
                                    .last()
                                    .is_some_and(|(_, prev)| prev.identity != got.identity)
                                {
                                    series.clear();
                                }
                                series.push((*at, got));
                            }
                        }
                    }
                    let column = |f: fn(&ResidentUnitSample) -> Option<u64>| -> Vec<(f64, Option<u64>)> {
                        series.iter().map(|(at, s)| (*at, f(s))).collect()
                    };
                    read.insert(unit.clone(), mbps_of(&column(|s| s.rchar), read_since));
                    let wchar_rows = column(|s| s.wchar);
                    let current = wchar_rows.last().is_some_and(|(_, w)| w.is_some());
                    write.insert(
                        unit.clone(),
                        if current { mbps_of(&wchar_rows, since) } else { (None, None, 0.0) },
                    );
                }

                let cur_procs = sample_procs(cur_sample);
                struct ProcGrowth {
                    pid: u32,
                    span_s: f64,
                    rss_mb_h: f64,
                    smaps_mb_h: Option<f64>,
                    floors: usize,
                    peak_mb: f64,
                }
                let mut qualified: Vec<ProcGrowth> = Vec::new();
                for (key @ (pid, start_ticks), (cur_rss, cur_smaps)) in cur_procs {
                    if cur_rss.is_none() {
                        continue;
                    }
                    let warm_from = if settings.growth_warmup_s <= 0.0 {
                        Some(f64::NEG_INFINITY)
                    } else if let Some(up) = snap.uptime_s.filter(|u| u.is_finite() && *u >= 0.0) {
                        let age_s = up - (start_ticks as f64 / CLK_TCK);
                        (age_s >= 0.0).then_some((now - age_s) + settings.growth_warmup_s)
                    } else {
                        None
                    };
                    let Some(warm_from) = warm_from else {
                        continue;
                    };
                    let g_since = (now - settings.growth_window_s).max(warm_from);
                    let mut pts_rss: Vec<(f64, f64)> = Vec::new();
                    let mut pts_smaps: Vec<(f64, f64)> = Vec::new();
                    for (at, map) in &self.ring {
                        if *at < g_since {
                            continue;
                        }
                        if let Some((r_opt, s_opt)) = map.get(unit).and_then(|s| sample_proc_mem(s, key)) {
                            if let Some(r) = r_opt {
                                pts_rss.push((*at, r as f64));
                            }
                            if let Some(sm) = s_opt {
                                pts_smaps.push((*at, sm as f64));
                            }
                        }
                    }
                    if pts_rss.len() < 2 {
                        continue;
                    }
                    let min_x = pts_rss[0].0;
                    let end_x = pts_rss.last().expect("len >= 2").0;
                    let span_s = end_x - min_x;
                    if span_s < settings.growth_min_s {
                        continue;
                    }
                    let (Some(rss_slope), floors, peak_kb) = floor_slope(&pts_rss, settings.growth_floor_s) else {
                        continue;
                    };
                    let smaps_mb_h = if cur_smaps.is_some() {
                        let (sm_slope, sm_floors, _) =
                            floor_slope_bounded(&pts_smaps, settings.growth_floor_s, min_x, end_x);
                        if sm_floors == floors {
                            sm_slope.map(|v| v * 3600.0 / 1024.0)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    qualified.push(ProcGrowth {
                        pid,
                        span_s,
                        rss_mb_h: rss_slope * 3600.0 / 1024.0,
                        smaps_mb_h,
                        floors,
                        peak_mb: peak_kb.unwrap_or(0.0) / 1024.0,
                    });
                }
                if qualified.is_empty() {
                    growth.insert(
                        unit.clone(),
                        ResidentGrowth {
                            mb_h: None,
                            smaps_mbh: None,
                            span: 0.0,
                            pid: None,
                            floors: 0,
                            peak_mb: None,
                        },
                    );
                } else {
                    let total_mb_h: f64 = qualified.iter().map(|p| p.rss_mb_h).sum();
                    let total_smaps_mb_h: Option<f64> = qualified.iter().map(|p| p.smaps_mb_h).sum();
                    let span = qualified.iter().map(|p| p.span_s).fold(0.0_f64, f64::max);
                    let peak_mb: f64 = qualified.iter().map(|p| p.peak_mb).sum();
                    let top = qualified
                        .iter()
                        .max_by(|a, b| {
                            a.rss_mb_h
                                .total_cmp(&b.rss_mb_h)
                                .then_with(|| a.span_s.total_cmp(&b.span_s))
                                .then_with(|| b.pid.cmp(&a.pid))
                        })
                        .expect("qualified non-empty");
                    growth.insert(
                        unit.clone(),
                        ResidentGrowth {
                            mb_h: Some(total_mb_h),
                            smaps_mbh: total_smaps_mb_h,
                            span,
                            pid: Some(top.pid),
                            floors: top.floors,
                            peak_mb: Some(peak_mb),
                        },
                    );
                }
            }
            self.resident_read = Some(read);
            self.resident_write = Some(write);
            self.resident_growth = Some(growth);
        } else {
            self.resident_read = None;
            self.resident_write = None;
            self.resident_growth = None;
        }
        self.call_cores = match (&snap.call_usec, &self.last_call_usec, self.last_call_at) {
            (Some(usec), Some(prev), Some(was)) if snap.at > was => {
                let gap = (snap.at - was) * 1e6;
                let mut spent: BTreeMap<&str, f64> = BTreeMap::new();
                for (path, &used) in usec {
                    if let Some(&p) = prev.get(path) {
                        spent.insert(path.as_str(), used.saturating_sub(p) as f64 / gap);
                    }
                }
                let walk: f64 = spent.values().sum();
                let watch = snap.call_tracked.as_ref().map(|tr| {
                    tr.iter()
                        .map(|p| spent.get(p.as_str()).copied().unwrap_or(0.0))
                        .sum()
                });
                Some((
                    walk,
                    watch,
                    usec.len(),
                    snap.call_tracked.as_ref().map(Vec::len),
                ))
            }
            _ => None,
        };
        self.last_call_at = Some(snap.at);
        self.last_call_usec = snap.call_usec.clone();
    }

    /// Fold one look's cumulative isolated check-child I/O counters over the same `read_window_s` span as
    /// `resident read rate`, so check I/O is surfaced on its own `check children io` line without altering resident bars.
    pub fn derive_check_children(&mut self, at: f64, sample: CheckChildrenSample, settings: &ResidentSettings) {
        self.check_ring.push((at, sample));
        self.check_ring.retain(|(t, _)| at - *t <= settings.read_window_s);
        if self.check_ring.len() > RESIDENTS_RING_MAX {
            let drop_n = self.check_ring.len() - RESIDENTS_RING_MAX;
            self.check_ring.drain(0..drop_n);
        }
        let Some((last_at, last)) = self.check_ring.last() else {
            self.check_io = None;
            return;
        };
        if last.runs == 0 && last.fallback_runs == 0 {
            self.check_io = None;
            return;
        }
        let Some((first_at, first)) = self.check_ring.first() else {
            self.check_io = None;
            return;
        };
        const MIN_RATE_SAMPLES: usize = 2;
        let span_s = last_at - first_at;
        if self.check_ring.len() >= MIN_RATE_SAMPLES && span_s > 0.0 && span_s.is_finite() {
            let delta_r = last.rchar.saturating_sub(first.rchar);
            let delta_w = last.wchar.saturating_sub(first.wchar);
            let window_runs = last.runs.saturating_sub(first.runs);
            let window_unknown_io = last.unknown_io.saturating_sub(first.unknown_io);
            let window_fallback_runs = last.fallback_runs.saturating_sub(first.fallback_runs);
            let mut window_by_label = BTreeMap::new();
            for (label, &count) in &last.by_label {
                let prev = first.by_label.get(label).copied().unwrap_or(0);
                let delta = count.saturating_sub(prev);
                if delta > 0 {
                    window_by_label.insert(label.clone(), delta);
                }
            }
            self.check_io = Some(CheckChildrenRate {
                read_mbps: delta_r as f64 / span_s / MB,
                write_mbps: delta_w as f64 / span_s / MB,
                span_s,
                window_runs,
                window_unknown_io,
                window_fallback_runs,
                window_by_label,
                total_runs: last.runs,
                total_fallback_runs: last.fallback_runs,
            });
        } else {
            self.check_io = Some(CheckChildrenRate {
                read_mbps: 0.0,
                write_mbps: 0.0,
                span_s: 0.0,
                window_runs: last.runs,
                window_unknown_io: last.unknown_io,
                window_fallback_runs: last.fallback_runs,
                window_by_label: last.by_label.clone(),
                total_runs: last.runs,
                total_fallback_runs: last.fallback_runs,
            });
        }
    }

    pub fn items(&self, settings: &ResidentSettings) -> Vec<StackItem> {
        let mut out = Vec::new();
        let need = settings.read_window_s / 2.0;
        let io_items = [
            ("resident read rate", &self.resident_read, settings.read_mbps, false),
            ("resident write rate", &self.resident_write, settings.write_mbps, true),
        ];
        for (name, table, bar_mbps, write) in io_items {
            let Some(table) = table else { continue };
            let measured: Vec<(&String, f64, f64)> = table
                .iter()
                .filter_map(|(u, (mbps, _, span))| (*span >= need).then_some((u, (*mbps)?, *span)))
                .collect();
            let bar = format!("< {} MB/s", fmt_g(bar_mbps));
            let worst = measured.iter().copied().reduce(|best, row| if row.1 > best.1 { row } else { best });
            let Some((unit, mbps, span)) = worst else {
                let msg = if !write && settings.read_warmup_s > 0.0 {
                    format!(
                        "{} resident(s), under {}s of counters yet (past {}s start warm-up)",
                        table.len(),
                        need as i64,
                        settings.read_warmup_s as i64
                    )
                } else {
                    format!("{} resident(s), under {}s of counters yet", table.len(), need as i64)
                };
                out.push(StackItem::new(name, LayerState::Unmeasured, msg, bar));
                continue;
            };
            let partial = write && measured.len() < table.len();
            let coverage = if partial {
                format!("{} of {} residents measured", measured.len(), table.len())
            } else {
                format!("worst of {}", table.len())
            };
            let state = if mbps >= bar_mbps {
                LayerState::Broken
            } else if partial {
                LayerState::Unmeasured
            } else {
                LayerState::Ok
            };
            out.push(StackItem::new(
                name,
                state,
                format!("{unit} {mbps:.1} MB/s over {}m ({coverage})", (span / 60.0) as i64),
                bar,
            ));
        }
        if let Some(ch) = &self.check_io {
            if ch.total_runs > 0 || ch.total_fallback_runs > 0 {
                let mut labels: Vec<(&String, &u64)> = ch.window_by_label.iter().collect();
                labels.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
                let breakdown = labels
                    .iter()
                    .map(|(l, n)| format!("{l} x{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let unmeasured = if ch.window_unknown_io > 0 {
                    format!(", {} unmeasured", ch.window_unknown_io)
                } else {
                    String::new()
                };
                let fallback = if ch.window_fallback_runs > 0 {
                    format!(", {} direct fallback (billed to resident)", ch.window_fallback_runs)
                } else {
                    String::new()
                };
                let detail = if breakdown.is_empty() {
                    format!("{} runs{unmeasured}{fallback}", ch.window_runs)
                } else {
                    format!("{} runs: {breakdown}{unmeasured}{fallback}", ch.window_runs)
                };
                const SECS_PER_MIN: f64 = 60.0;
                let reading = if ch.span_s > 0.0 {
                    let span_str = if ch.span_s >= SECS_PER_MIN {
                        format!("{}m", (ch.span_s / SECS_PER_MIN) as i64)
                    } else {
                        format!("{}s", ch.span_s.round() as i64)
                    };
                    format!(
                        "{:.1} MB/s read, {:.1} MB/s write over {span_str} ({detail})",
                        ch.read_mbps, ch.write_mbps
                    )
                } else {
                    format!("1 sample so far ({detail})")
                };
                out.push(StackItem::new(
                    "check children io",
                    LayerState::Ok,
                    reading,
                    "tracked separately from resident",
                ));
            }
        }
        if let Some(detail) = &self.resident_growth {
            let need = settings.growth_min_s;
            let bar = format!("< {} MB/h", fmt_g(settings.growth_mb_h));
            let measured: Vec<(&String, &ResidentGrowth)> = detail
                .iter()
                .filter(|(_, g)| g.mb_h.is_some() && g.span >= need)
                .collect();
            let short: Vec<&str> = detail
                .iter()
                .filter(|(_, g)| !(g.mb_h.is_some() && g.span >= need))
                .map(|(u, _)| u.as_str())
                .collect();
            let leaks: Vec<(&String, &ResidentGrowth)> = measured
                .iter()
                .copied()
                .filter(|(_, g)| g.mb_h.is_some_and(|v| v >= settings.growth_mb_h))
                .collect();
            let pool = if leaks.is_empty() { &measured } else { &leaks };
            let worst = pool
                .iter()
                .copied()
                .max_by(|a, b| a.1.mb_h.unwrap_or(0.0).total_cmp(&b.1.mb_h.unwrap_or(0.0)));
            match worst {
                None => {
                    let msg = if settings.growth_warmup_s > 0.0 {
                        format!(
                            "{} resident(s), under {}s of samples past a {}s warm-up",
                            detail.len(),
                            need as i64,
                            settings.growth_warmup_s as i64
                        )
                    } else {
                        format!(
                            "{} resident(s), under {}s of samples since a start",
                            detail.len(),
                            need as i64
                        )
                    };
                    out.push(StackItem::new("resident memory growth", LayerState::Unmeasured, msg, bar));
                }
                Some((unit, g)) => {
                    let state = if !leaks.is_empty() {
                        LayerState::Broken
                    } else if !short.is_empty() {
                        LayerState::Unmeasured
                    } else {
                        LayerState::Ok
                    };
                    let coverage = if !short.is_empty() {
                        format!(
                            "{} of {} residents measured; under {}s: {}",
                            measured.len(),
                            detail.len(),
                            need as i64,
                            short.join(", ")
                        )
                    } else {
                        format!("worst of {}", detail.len())
                    };
                    let raw = g.mb_h.unwrap_or(0.0);
                    let shown = if raw.abs() < 0.5 { 0.0 } else { raw };
                    let pid = g.pid.unwrap_or(0);
                    out.push(StackItem::new(
                        "resident memory growth",
                        state,
                        format!(
                            "{unit} pid {pid} floor {shown:+.0} MB/h RSS over {}m ({} sub-windows of {}s, peaks to {:.0} MB; {coverage})",
                            (g.span / 60.0) as i64,
                            g.floors,
                            settings.growth_floor_s as i64,
                            g.peak_mb.unwrap_or(0.0)
                        ),
                        bar,
                    ));
                }
            }
        }
        if self.has_call_usec {
            let bar_cores = self.cores as f64 * settings.call_cores_pct / 100.0;
            let bar = format!("< {:.1} cores", bar_cores);
            match self.call_cores {
                None => out.push(StackItem::new(
                    "call scopes cpu",
                    LayerState::Unmeasured,
                    "one walk of the call scopes so far",
                    bar,
                )),
                Some((walk, _, n, _)) => out.push(StackItem::new(
                    "call scopes cpu",
                    if walk >= bar_cores {
                        LayerState::Broken
                    } else {
                        LayerState::Ok
                    },
                    format!("{walk:.1} cores over {n} call scopes"),
                    bar,
                )),
            }
        }
        out
    }
}


#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustState {
    Unchecked,
    Staged,
    Trusted,
    Disagree,
}

impl TrustState {
    pub fn as_str(self) -> &'static str {
        match self {
            TrustState::Unchecked => "unchecked",
            TrustState::Staged => "staged",
            TrustState::Trusted => "trusted",
            TrustState::Disagree => "disagree",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowUnit {
    Calls,
    Seconds,
    Looks,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub unit: WindowUnit,
    pub span: Option<f64>,
}

pub fn window_words(w: Window) -> String {
    if w.unit == WindowUnit::Looks && w.span == Some(1.0) {
        return "the last look".into();
    }
    match w.unit {
        WindowUnit::Seconds => format!("the last {}s", w.span.map_or_else(|| "?".into(), fmt_g)),
        WindowUnit::Calls => format!("the last {} calls", w.span.map_or_else(|| "?".into(), fmt_g)),
        WindowUnit::Looks => format!("the last {} looks", w.span.map_or_else(|| "?".into(), fmt_g)),
    }
}

pub fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    out.trim_matches('_').to_string()
}

pub fn sensor_id(layer: &str, item: &str) -> String {
    format!("{layer}.{}", slug(item))
}

pub fn near(a: f64, b: f64, pct: f64) -> bool {
    (a - b).abs() <= a.abs().max(b.abs()) * pct / 100.0
}

pub fn two_agree(a: f64, b: f64, bar: f64, agree_pct: f64) -> bool {
    (a >= bar) == (b >= bar) || near(a, b, agree_pct)
}

#[derive(Clone, Debug, PartialEq)]
pub struct SensorTrust {
    pub version: String,
    pub state: TrustState,
    pub since: Option<f64>,
    pub agree: u64,
    pub disagree: u64,
    pub onset: Option<f64>,
    pub why: Option<String>,
    pub streak: u64,
    pub second: String,
    pub last: Option<f64>,
    pub measured_at: Option<f64>,
    pub agreement: Option<bool>,
}

impl SensorTrust {
    pub fn new(version: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            state: TrustState::Staged,
            since: None,
            agree: 0,
            disagree: 0,
            onset: None,
            why: None,
            streak: 0,
            second: String::new(),
            last: None,
            measured_at: None,
            agreement: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SensorJudgeConfig {
    pub stage_s: f64,
    pub min_looks: u64,
    pub disagree_looks: u64,
    pub max_gap_s: f64,
    pub one_window: bool,
}

pub fn judge_sensor(
    t: &mut SensorTrust,
    agree: Option<bool>,
    said: &str,
    now: f64,
    cfg: &SensorJudgeConfig,
) -> bool {
    let before = (
        t.version.clone(),
        t.state,
        t.since,
        t.agree,
        t.disagree,
        t.onset,
        t.why.clone(),
        t.last,
    );
    let last = t.last;
    t.second = said.to_string();
    t.measured_at = agree.map(|_| now);
    t.agreement = agree;
    let gap_ok = last.is_some_and(|l| {
        let d = now - l;
        d >= 0.0 && d <= cfg.max_gap_s
    });
    if !gap_ok || agree != Some(true) {
        t.since = None;
        t.agree = 0;
        if t.state != TrustState::Disagree {
            t.state = TrustState::Staged;
        }
    }
    t.last = if agree == Some(true) { Some(now) } else { None };
    match agree {
        None => {
            t.streak = 0;
        }
        Some(true) => {
            t.streak = 0;
            if t.state == TrustState::Disagree {
                t.state = TrustState::Staged;
                t.since = Some(now);
                t.agree = 0;
                t.onset = None;
            }
            if t.since.is_none() {
                t.since = Some(now);
            }
            if last != Some(now) {
                t.agree += 1;
            }
            if t.state == TrustState::Staged
                && t.since.is_some_and(|s| now - s >= cfg.stage_s)
                && t.agree >= cfg.min_looks
            {
                t.state = TrustState::Trusted;
            }
        }
        Some(false) if !cfg.one_window => {
            t.streak = 0;
        }
        Some(false) => {
            t.streak += 1;
            if t.streak >= cfg.disagree_looks && t.state != TrustState::Disagree {
                t.state = TrustState::Disagree;
                t.onset = Some(now);
                t.why = Some(said.to_string());
                t.disagree += 1;
            }
        }
    }
    let after = (
        t.version.clone(),
        t.state,
        t.since,
        t.agree,
        t.disagree,
        t.onset,
        t.why.clone(),
        t.last,
    );
    before != after
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardReading {
    pub layer: String,
    pub item: String,
    pub state: LayerState,
    pub reading: String,
    pub bar: String,
    pub trust: TrustState,
    pub second: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BoardRead {
    Ok(BoardReading),
    Stale { age_s: f64, reading: BoardReading },
    Unknown(String),
}

#[derive(Clone, Debug)]
pub struct SensorBoard {
    pub at: Option<f64>,
    pub max_age_s: f64,
    pub readings: BTreeMap<String, BoardReading>,
    pub trust: BTreeMap<String, SensorTrust>,
    pub distrusted: BTreeSet<String>,
}

impl SensorBoard {
    pub fn new(max_age_s: f64) -> Self {
        Self {
            at: None,
            max_age_s,
            readings: BTreeMap::new(),
            trust: BTreeMap::new(),
            distrusted: BTreeSet::new(),
        }
    }

    pub fn read(&self, sid: &str, now: f64) -> BoardRead {
        let (Some(at), Some(row)) = (self.at, self.readings.get(sid)) else {
            return BoardRead::Unknown("sensor missing from board".into());
        };
        let age = now - at;
        if age < 0.0 || age > self.max_age_s {
            return BoardRead::Stale {
                age_s: age,
                reading: row.clone(),
            };
        }
        if !matches!(row.state, LayerState::Ok | LayerState::Amber | LayerState::Broken)
            || row.trust != TrustState::Trusted
        {
            let why = if row.reading.is_empty() {
                "sensor not trusted".into()
            } else {
                row.reading.clone()
            };
            return BoardRead::Unknown(why);
        }
        BoardRead::Ok(row.clone())
    }

    pub fn distrust(&self, layer: &str, items: &[StackItem]) -> Vec<StackItem> {
        items
            .iter()
            .map(|item| {
                let sid = sensor_id(layer, &item.item);
                if self.distrusted.contains(&sid) && item.state != LayerState::Unmeasured {
                    let reading = self
                        .readings
                        .get(&sid)
                        .map(|r| r.reading.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "UNKNOWN (sensor comparison is being published)".into());
                    StackItem::new(
                        item.item.clone(),
                        LayerState::Unmeasured,
                        reading,
                        item.bar.clone(),
                    )
                } else {
                    item.clone()
                }
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) fn check_resident_growth(
    state: &ResidentState,
    settings: &ResidentSettings,
    agree_pct: f64,
) -> (Option<bool>, String) {
    let Some(detail) = &state.resident_growth else {
        return (None, "UNKNOWN (no resident memory growth samples)".into());
    };
    let mut compared = Vec::new();
    let mut diffs = Vec::new();
    for (unit, g) in detail {
        if g.span < settings.growth_min_s {
            continue;
        }
        let (Some(rss), Some(smaps)) = (g.mb_h, g.smaps_mbh) else {
            continue;
        };
        compared.push(format!("{unit}: status {rss:+.0} vs smaps {smaps:+.0} MB/h"));
        if !two_agree(rss, smaps, settings.growth_mb_h, agree_pct) {
            diffs.push(format!("{unit}: status {rss:+.0} vs smaps {smaps:+.0} MB/h"));
        }
    }
    if compared.is_empty() {
        return (
            None,
            format!(
                "UNKNOWN (no comparable status/smaps floor slope of {}s for any resident)",
                settings.growth_min_s as i64
            ),
        );
    }
    if diffs.is_empty() {
        (
            Some(true),
            format!(
                "status vs smaps_rollup agree on {} resident(s) ({})",
                compared.len(),
                compared.join("; ")
            ),
        )
    } else {
        (
            Some(false),
            format!("status vs smaps_rollup disagree ({})", diffs.join("; ")),
        )
    }
}

#[cfg(test)]
mod resident_growth_tests {
    use super::*;
    use crate::stack_pass::layer_state;
    use crate::stack_pass::look::{self, LookSettings};

    const FRONT: &str = "fleet-fleetd-resident.service";
    const RS: &str = "fleet-fleetd-peer.service";
    const STEP: f64 = 30.0;
    const T0: f64 = 10_000.0;
    const WARM_UPTIME: f64 = 10_000.0;

    fn parse_mb_h(reading: &str) -> Option<i64> {
        let idx = reading.find(" MB/h")?;
        let tok = reading[..idx].split_whitespace().last()?;
        tok.parse::<i64>().ok()
    }

    type TestProcRow = (u32, u64, Option<u64>, Option<u64>);

    fn push_look(
        st: &mut ResidentState,
        settings: &ResidentSettings,
        at: f64,
        uptime_s: Option<f64>,
        units: Vec<(&str, Vec<TestProcRow>)>,
    ) {
        let mut res = BTreeMap::new();
        for (unit, proc_list) in units {
            let mut ids: Vec<(u32, u64)> = proc_list.iter().map(|(p, s, _, _)| (*p, *s)).collect();
            ids.sort_unstable();
            let mut procs = BTreeMap::new();
            for &(p, start, r, sm) in &proc_list {
                procs.insert((p, start), (r, sm));
            }
            let rss_kb = proc_list.iter().map(|(_, _, r, _)| *r).sum::<Option<u64>>();
            let smaps_rss_kb = proc_list.iter().map(|(_, _, _, s)| *s).sum::<Option<u64>>();
            res.insert(
                unit.to_string(),
                ResidentUnitSample {
                    identity: Some(ids),
                    rchar: Some(0),
                    rss_kb,
                    smaps_rss_kb,
                    wchar: Some(0),
                    procs: Some(procs),
                    proc_io: None,
                },
            );
        }
        st.derive(
            &ResidentSnapshot {
                at,
                cores: 8,
                residents: Some(res),
                call_usec: None,
                call_tracked: None,
                uptime_s,
            },
            settings,
        );
    }

    fn growth_item(st: &ResidentState, settings: &ResidentSettings) -> StackItem {
        st.items(settings)
            .into_iter()
            .find(|i| i.item == "resident memory growth")
            .expect("resident memory growth item")
    }

    #[test]
    fn bb7f085da633_case0_tonights_samples_read_broken_naming_the_grower() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        for i in 0..=40u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            let front_kb = 1560 * 1024 + (3780 * 1024 * i * 30) / 3600;
            let rust_kb = 842 * 1024;
            let front_procs = vec![
                (3_432_835, 100, Some(front_kb), Some(front_kb)),
                (50_000 + i as u32, ((up - 1.0) * 100.0) as u64, Some(8_000), Some(8_000)),
            ];
            let mut rust_procs = vec![(3_429_074, 100, Some(rust_kb), Some(rust_kb))];
            if i.is_multiple_of(2) {
                rust_procs.push((60_000 + i as u32, ((up - 1.0) * 100.0) as u64, Some(4_000), Some(4_000)));
            }
            push_look(&mut st, &settings, at, Some(up), vec![(FRONT, front_procs), (RS, rust_procs)]);
        }
        let items = st.items(&settings);
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Broken, "{item:?}");
        assert!(item.reading.contains(FRONT), "{item:?}");
        assert!(item.reading.contains("pid 3432835"), "{item:?}");
        let rate = parse_mb_h(&item.reading).expect("rate in reading");
        assert!((3650..=3850).contains(&rate), "expected ~+3780 MB/h, got {rate}: {item:?}");
        assert_eq!(layer_state(&items), LayerState::Broken);
        let (agree, said) = check_resident_growth(&st, &settings, 25.0);
        assert_eq!(agree, Some(true), "{said}");

        // Also verify look::sample_residents reads per-process procs cleanly from planted procfs.
        let dir = std::env::temp_dir().join(format!("fleetd_bones_bb7f_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let manager = dir.join("sys/fs/cgroup/mgr");
        let unit = manager.join("fleet.slice").join(FRONT);
        let proc_root = dir.join("proc");
        std::fs::create_dir_all(&unit).unwrap();
        std::fs::write(unit.join("cgroup.procs"), "3432835\n50001\n").unwrap();
        for (pid, start, kb) in [(3_432_835u32, 100u64, 1_597_440u64), (50_001u32, 900_000u64, 8_000u64)] {
            let pdir = proc_root.join(pid.to_string());
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(
                pdir.join("stat"),
                format!("{pid} (fleetd) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0\n"),
            )
            .unwrap();
            std::fs::write(pdir.join("status"), format!("VmRSS:\t{kb} kB\n")).unwrap();
            std::fs::write(pdir.join("smaps_rollup"), format!("Rss:\t{kb} kB\n")).unwrap();
            std::fs::write(pdir.join("io"), "rchar: 100\nwchar: 50\n").unwrap();
        }
        std::fs::write(proc_root.join("uptime"), "12345.67 999.00\n").unwrap();
        let sampled = look::sample_residents(&manager, &proc_root, &LookSettings::defaults()).unwrap();
        let got_procs = sampled[FRONT].procs.as_ref().expect("per-process map populated");
        assert_eq!(got_procs.get(&(3_432_835, 100)), Some(&(Some(1_597_440), Some(1_597_440))));
        assert_eq!(got_procs.get(&(50_001, 900_000)), Some(&(Some(8_000), Some(8_000))));
        assert_eq!(look::sample_uptime(&proc_root), Some(12345.67));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bb7f085da633_case1_rust_resident_growing_beside_flat_front_reads_broken() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        for i in 0..=40u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            let rust_kb = 858 * 1024 + (770 * 1024 * i * 30) / 3600;
            let front_kb = 1500 * 1024;
            let front_procs = vec![
                (3_432_835, 100, Some(front_kb), Some(front_kb)),
                (50_000 + i as u32, ((up - 1.0) * 100.0) as u64, Some(8_000), Some(8_000)),
            ];
            let mut rust_procs = vec![(3_429_074, 100, Some(rust_kb), Some(rust_kb))];
            if i.is_multiple_of(2) {
                rust_procs.push((60_000 + i as u32, ((up - 1.0) * 100.0) as u64, Some(4_000), Some(4_000)));
            }
            push_look(&mut st, &settings, at, Some(up), vec![(FRONT, front_procs), (RS, rust_procs)]);
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Broken, "{item:?}");
        assert!(item.reading.contains(RS), "{item:?}");
        assert!(item.reading.contains("pid 3429074"), "{item:?}");
        let rate = parse_mb_h(&item.reading).expect("rate in reading");
        assert!((740..=800).contains(&rate), "expected ~+770 MB/h, got {rate}: {item:?}");
    }

    #[test]
    fn bb7f085da633_case2_resident_under_900s_reads_unknown_only_for_itself() {
        let settings = ResidentSettings::default();
        // Sub-case A: flat front (1200s) + short rust (600s) -> unmeasured naming partial coverage, front still compared.
        let mut st = ResidentState::default();
        for i in 0..=40u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            let mut units = vec![(FRONT, vec![(11, 100, Some(1024 * 1024), Some(1024 * 1024))])];
            if i >= 20 {
                units.push((RS, vec![(22, 100, Some(512 * 1024), Some(512 * 1024))]));
            }
            push_look(&mut st, &settings, at, Some(up), units);
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Unmeasured, "{item:?}");
        assert!(
            item.reading.contains("1 of 2 residents measured; under 900s: fleet-fleetd-peer.service"),
            "{item:?}"
        );
        let (agree, said) = check_resident_growth(&st, &settings, 25.0);
        assert_eq!(agree, Some(true), "front must still be compared: {said}");
        assert!(said.contains(FRONT), "{said}");

        // Sub-case B: breaching front (1200s, +400 MB/h) beside short rust (600s) -> reads Broken.
        let mut st_breach = ResidentState::default();
        for i in 0..=40u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            let front_kb = 1024 * 1024 + (400 * 1024 * i * 30) / 3600;
            let mut units = vec![(FRONT, vec![(11, 100, Some(front_kb), Some(front_kb))])];
            if i >= 20 {
                units.push((RS, vec![(22, 100, Some(512 * 1024), Some(512 * 1024))]));
            }
            push_look(&mut st_breach, &settings, at, Some(up), units);
        }
        let breach = growth_item(&st_breach, &settings);
        assert_eq!(breach.state, LayerState::Broken, "{breach:?}");
        assert!(breach.reading.contains(FRONT), "{breach:?}");

        // Sub-case C: lone resident under 900s -> unmeasured, second method UNKNOWN.
        let mut st_lone = ResidentState::default();
        for i in 0..=20u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            push_look(&mut st_lone, &settings, at, Some(up), vec![(RS, vec![(22, 100, Some(512 * 1024), Some(512 * 1024))])]);
        }
        assert_eq!(growth_item(&st_lone, &settings).state, LayerState::Unmeasured);
        let (lone_agree, lone_said) = check_resident_growth(&st_lone, &settings, 25.0);
        assert_eq!(lone_agree, None, "{lone_said}");
        assert!(lone_said.starts_with("UNKNOWN"), "{lone_said}");
    }

    #[test]
    fn bb7f085da633_case3_a_flat_fleet_reads_ok() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        for i in 0..=40u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            let front_procs = vec![
                (11, 100, Some(1024 * 1024), Some(1024 * 1024)),
                (50_000 + i as u32, ((up - 1.0) * 100.0) as u64, Some(8_000), Some(8_000)),
            ];
            let rust_procs = vec![
                (22, 100, Some(512 * 1024), Some(512 * 1024)),
                (60_000 + i as u32, ((up - 1.0) * 100.0) as u64, Some(4_000), Some(4_000)),
            ];
            push_look(&mut st, &settings, at, Some(up), vec![(FRONT, front_procs), (RS, rust_procs)]);
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Ok, "{item:?}");
        assert!(item.reading.contains("+0 MB/h"), "{item:?}");
        assert_eq!(layer_state(std::slice::from_ref(&item)), LayerState::Ok);
        let (agree, said) = check_resident_growth(&st, &settings, 25.0);
        assert_eq!(agree, Some(true), "{said}");
        let mut board = SensorBoard::new(120.0);
        let sid = sensor_id("hub", &item.item);
        board.at = Some(T0 + 40.0 * STEP);
        board.readings.insert(
            sid.clone(),
            BoardReading {
                layer: "hub".into(),
                item: item.item.clone(),
                state: item.state,
                reading: item.reading.clone(),
                bar: item.bar.clone(),
                trust: TrustState::Trusted,
                second: Some(said),
            },
        );
        match board.read(&sid, T0 + 40.0 * STEP + 5.0) {
            BoardRead::Ok(r) => assert_eq!(r.state, LayerState::Ok),
            other => panic!("expected BoardRead::Ok, got {other:?}"),
        }
        // An AMBER reading is a read, not Unknown: a trusted sensor over its soft bar still answers.
        board.readings.get_mut(&sid).unwrap().state = LayerState::Amber;
        match board.read(&sid, T0 + 40.0 * STEP + 5.0) {
            BoardRead::Ok(r) => assert_eq!(r.state, LayerState::Amber),
            other => panic!("expected BoardRead::Ok for an amber reading, got {other:?}"),
        }
    }

    #[test]
    fn bb7f085da633_case4_reused_pid_is_a_new_process_never_bridged() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        for i in 0..=120u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            let p11 = if i < 120 {
                (11, 100, Some(500 * 1024), Some(500 * 1024))
            } else {
                (11, ((up - 1.0) * 100.0) as u64, Some(1200 * 1024), Some(1200 * 1024))
            };
            let p12 = (12, 200, Some(600 * 1024), Some(600 * 1024));
            push_look(&mut st, &settings, at, Some(up), vec![(FRONT, vec![p11, p12])]);
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Ok, "{item:?}");
        assert!(item.reading.contains("pid 12"), "{item:?}");
        assert!(item.reading.contains("+0 MB/h"), "{item:?}");
        assert!(item.reading.contains("over 60m"), "{item:?}");
    }

    fn front_fill_kb(age_s: u64) -> u64 {
        let plateau = [2_780_580u64, 2_777_840, 2_786_620, 2_780_408, 2_772_984];
        if age_s <= 90 {
            1_560 * 1024
        } else if age_s <= 623 {
            1_560 * 1024 + (720 * 1024 * (age_s - 90)) / (623 - 90)
        } else if age_s <= 693 {
            2_280 * 1024 + (80 * 1024 * (age_s - 623)) / (693 - 623)
        } else if age_s <= 1294 {
            2_360 * 1024 + (420 * 1024 * (age_s - 693)) / (1294 - 693)
        } else {
            plateau[((age_s - 1294) / 30) as usize % plateau.len()]
        }
    }

    #[test]
    fn dc326d1ec627_case0_fresh_front_fill_that_plateaus_reads_ok_past_warmup() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        let start_ticks = 10_000u64; // process started at uptime = 100.0 s
        for age in (90..=2700u64).step_by(30) {
            let kb = front_fill_kb(age);
            let up = 100.0 + age as f64;
            push_look(
                &mut st,
                &settings,
                T0 + age as f64,
                Some(up),
                vec![(FRONT, vec![(2_159_767, start_ticks, Some(kb), Some(kb))])],
            );
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Ok, "{item:?}");
        assert!(item.reading.contains("over 15m"), "{item:?}");

        // Without warm-up (growth_warmup_s = 0), the same fill reads Broken.
        let no_warmup = ResidentSettings { growth_warmup_s: 0.0, ..settings };
        let mut st_no_warm = ResidentState::default();
        for age in (90..=2700u64).step_by(30) {
            let kb = front_fill_kb(age);
            let up = 100.0 + age as f64;
            push_look(
                &mut st_no_warm,
                &no_warmup,
                T0 + age as f64,
                Some(up),
                vec![(FRONT, vec![(2_159_767, start_ticks, Some(kb), Some(kb))])],
            );
        }
        assert_eq!(growth_item(&st_no_warm, &no_warmup).state, LayerState::Broken);
    }

    #[test]
    fn dc326d1ec627_case1_steady_300_mb_h_climb_past_warmup_reads_broken() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        let start_ticks = 10_000u64;
        for age in (90..=2700u64).step_by(30) {
            let kb = if age <= 1294 {
                front_fill_kb(age)
            } else {
                2_780 * 1024 + (300 * 1024 * (age - 1294)) / 3600
            };
            let up = 100.0 + age as f64;
            push_look(
                &mut st,
                &settings,
                T0 + age as f64,
                Some(up),
                vec![(FRONT, vec![(2_159_767, start_ticks, Some(kb), Some(kb))])],
            );
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Broken, "{item:?}");
        assert!(item.reading.contains(FRONT), "{item:?}");
        assert!(item.reading.contains("pid 2159767"), "{item:?}");
        let rate = parse_mb_h(&item.reading).expect("rate in reading");
        assert!((280..=320).contains(&rate), "expected ~+300 MB/h past warmup, got {rate}: {item:?}");
    }

    #[test]
    fn dc326d1ec627_case2_front_younger_than_warmup_reads_unmeasured() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        let start_ticks = 10_000u64;
        for age in (90..=1290u64).step_by(30) {
            let kb = front_fill_kb(age);
            let up = 100.0 + age as f64;
            push_look(
                &mut st,
                &settings,
                T0 + age as f64,
                Some(up),
                vec![(FRONT, vec![(2_159_767, start_ticks, Some(kb), Some(kb))])],
            );
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Unmeasured, "{item:?}");
        assert!(item.reading.contains("under 900s of samples past a 1800s warm-up"), "{item:?}");
    }

    #[test]
    fn c57407c49026_case0_sawtooth_over_flat_floor_reads_ok() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        for i in 0..=60u64 {
            let phase = i % 5; // 150s cycle: 0, 30, 60, 90, 120s
            let mut kb = 1024 * 1024 + phase * 70 * 1024;
            if i == 60 {
                kb = 1024 * 1024 + 280 * 1024; // end near peak, 20s before drop
            }
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            push_look(&mut st, &settings, at, Some(up), vec![(RS, vec![(1_379_380, 100, Some(kb), Some(kb))])]);
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Ok, "{item:?}");
        assert!(item.reading.contains("floor "), "{item:?}");
        assert!(item.reading.contains("6 sub-windows of 300s, peaks to "), "{item:?}");
    }

    #[test]
    fn c57407c49026_case1_rising_floor_under_same_sawtooth_reads_broken() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        for i in 0..=60u64 {
            let cycle = i / 5; // 150s per cycle
            let phase = i % 5;
            let floor_mb = 1024 + cycle * 20; // +20 MB per 150s = +480 MB/h
            let kb = (floor_mb + phase * 70) * 1024;
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            push_look(&mut st, &settings, at, Some(up), vec![(RS, vec![(1_379_380, 100, Some(kb), Some(kb))])]);
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Broken, "{item:?}");
        assert!(item.reading.contains(RS), "{item:?}");
        assert!(item.reading.contains("pid 1379380"), "{item:?}");
        assert!(item.reading.contains("floor "), "{item:?}");
        let rate = parse_mb_h(&item.reading).expect("rate in reading");
        assert!((450..=510).contains(&rate), "expected ~+480 MB/h, got {rate}: {item:?}");
    }

    #[test]
    fn c57407c49026_case2_plain_monotonic_rise_reads_broken() {
        let settings = ResidentSettings::default();
        let mut st = ResidentState::default();
        for i in 0..=60u64 {
            let kb = 1024 * 1024 + (300 * 1024 * i * 30) / 3600;
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            push_look(&mut st, &settings, at, Some(up), vec![(RS, vec![(1_379_380, 100, Some(kb), Some(kb))])]);
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Broken, "{item:?}");
        assert!(item.reading.contains(RS), "{item:?}");
        assert!(item.reading.contains("pid 1379380"), "{item:?}");
        assert!(item.reading.contains("floor +300 MB/h"), "{item:?}");
    }

    #[test]
    fn c57407c49026_case3_under_window_unread_or_under_three_floors_stays_unmeasured() {
        let settings = ResidentSettings::default();
        // Arm 1: 570s of samples
        let mut st1 = ResidentState::default();
        for i in 0..=19u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            push_look(&mut st1, &settings, at, Some(up), vec![(RS, vec![(42, 100, Some(1024 * 1024), Some(1024 * 1024))])]);
        }
        assert_eq!(growth_item(&st1, &settings).state, LayerState::Unmeasured);
        assert_eq!(check_resident_growth(&st1, &settings, 25.0).0, None);

        // Arm 2: newest look without VmRSS
        let mut st2 = ResidentState::default();
        for i in 0..=60u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            let rss = if i == 60 { None } else { Some(1024 * 1024) };
            push_look(&mut st2, &settings, at, Some(up), vec![(RS, vec![(42, 100, rss, Some(1024 * 1024))])]);
        }
        assert_eq!(growth_item(&st2, &settings).state, LayerState::Unmeasured);
        assert_eq!(check_resident_growth(&st2, &settings, 25.0).0, None);

        // Arm 3: 60 looks 30s apart (1770s span >= min_s 900s) with growth_floor_s = 600s -> only 2 full sub-windows (< 3).
        let wide_floor = ResidentSettings { growth_floor_s: 600.0, ..settings };
        let mut st3 = ResidentState::default();
        for i in 0..60u64 {
            let at = T0 + (i as f64) * STEP;
            let up = WARM_UPTIME + (i as f64) * STEP;
            push_look(&mut st3, &wide_floor, at, Some(up), vec![(RS, vec![(42, 100, Some(1024 * 1024), Some(1024 * 1024))])]);
        }
        assert_eq!(growth_item(&st3, &wide_floor).state, LayerState::Unmeasured);
        assert_eq!(check_resident_growth(&st3, &wide_floor, 25.0).0, None);
    }

    #[test]
    fn breach_episodes_open_refuses_symlink_dangling_symlink_and_directory() {
        use std::os::unix::fs::symlink;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!(
            "fleetd-bones-watch-breach-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Live symlink to valid v1 JSON must be refused (unread = true).
        let target = tmp.join("outside.json");
        std::fs::write(&target, r#"{"v": 1, "episodes": {}, "clears": {}}"#).unwrap();
        let link = tmp.join("breaches-live.json");
        symlink(&target, &link).unwrap();
        let ep_live = BreachEpisodes::open(BreachSettings::default(), Some(link));
        assert!(ep_live.unread, "live symlink must mark breach state unread");
        assert!(ep_live.error.is_some(), "live symlink must record error");

        // Dangling symlink must be refused (unread = true), never silently treated as absent.
        let dangling = tmp.join("breaches-dangling.json");
        symlink(tmp.join("does-not-exist.json"), &dangling).unwrap();
        let ep_dangling = BreachEpisodes::open(BreachSettings::default(), Some(dangling));
        assert!(
            ep_dangling.unread,
            "dangling symlink must mark breach state unread"
        );
        assert!(
            ep_dangling.error.is_some(),
            "dangling symlink must record error"
        );

        // Directory at state path must be refused (unread = true).
        let dir_path = tmp.join("breaches-dir.json");
        std::fs::create_dir(&dir_path).unwrap();
        let ep_dir = BreachEpisodes::open(BreachSettings::default(), Some(dir_path));
        assert!(ep_dir.unread, "directory path must mark breach state unread");
        assert!(ep_dir.error.is_some(), "directory path must record error");

        // Genuinely absent path stays clean (unread = false, error = None).
        let absent = tmp.join("breaches-absent.json");
        let ep_absent = BreachEpisodes::open(BreachSettings::default(), Some(absent));
        assert!(!ep_absent.unread, "absent path must stay clean");
        assert!(ep_absent.error.is_none(), "absent path must have no error");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn check_children_io_surfaces_on_own_line_without_altering_resident_rate() {
        let settings = ResidentSettings {
            read_window_s: 600.0,
            read_mbps: 2.0,
            read_warmup_s: 0.0,
            write_mbps: 2.0,
            growth_window_s: 3600.0,
            growth_min_s: 900.0,
            growth_floor_s: 300.0,
            growth_mb_h: 200.0,
            growth_warmup_s: 0.0,
            call_cores_pct: 50.0,
        };
        let mut st = ResidentState::default();
        let make_res = |at: f64, rchar: u64, wchar: u64| ResidentSnapshot {
            at,
            cores: 4,
            residents: Some(BTreeMap::from([(
                FRONT.to_string(),
                ResidentUnitSample {
                    identity: Some(vec![(10, 100)]),
                    rchar: Some(rchar),
                    wchar: Some(wchar),
                    rss_kb: Some(100_000),
                    smaps_rss_kb: Some(100_000),
                    procs: Some(BTreeMap::from([((10, 100), (Some(100_000), Some(100_000)))])),
                    proc_io: Some(BTreeMap::from([((10, 100), (Some(rchar), Some(wchar)))])),
                },
            )])),
            call_usec: None,
            call_tracked: None,
            uptime_s: Some(5000.0),
        };
        let mb = 1024 * 1024u64;
        // t=1000: resident starts at 0, check children start at 0 runs (must not emit item yet).
        st.derive(&make_res(1000.0, 0, 0), &settings);
        st.derive_check_children(1000.0, CheckChildrenSample::default(), &settings);
        assert!(
            st.items(&settings).iter().all(|i| i.item != "check children io"),
            "zero-run check children should not emit an item"
        );

        // t=1600 (10m later): resident read 300 MiB (0.5 MB/s) & wrote 60 MiB (0.1 MB/s);
        // isolated checks read 1800 MiB (3.0 MB/s) & wrote 600 MiB (1.0 MB/s) across 5 runs.
        st.derive(&make_res(1600.0, 300 * mb, 60 * mb), &settings);
        st.derive_check_children(
            1600.0,
            CheckChildrenSample {
                runs: 5,
                rchar: 1800 * mb,
                wchar: 600 * mb,
                unknown_io: 1,
                fallback_runs: 0,
                by_label: BTreeMap::from([
                    ("editcheck".to_string(), 3),
                    ("tick-release-export-check".to_string(), 2),
                ]),
            },
            &settings,
        );
        let items = st.items(&settings);
        let read_idx = items.iter().position(|i| i.item == "resident read rate").unwrap();
        let write_idx = items.iter().position(|i| i.item == "resident write rate").unwrap();
        let check_idx = items.iter().position(|i| i.item == "check children io").unwrap();
        assert_eq!(check_idx, write_idx + 1, "check children io must sit right under resident write rate");
        assert_eq!(items[read_idx].state, LayerState::Ok);
        assert!(items[read_idx].reading.contains("0.5 MB/s"), "{:?}", items[read_idx]);
        assert_eq!(items[write_idx].state, LayerState::Ok);
        assert!(items[write_idx].reading.contains("0.1 MB/s"), "{:?}", items[write_idx]);
        assert_eq!(items[check_idx].state, LayerState::Ok);
        assert_eq!(items[check_idx].bar, "tracked separately from resident");
        assert_eq!(
            items[check_idx].reading,
            "3.0 MB/s read, 1.0 MB/s write over 10m (5 runs: editcheck x3, tick-release-export-check x2, 1 unmeasured)"
        );
    }

    #[test]
    fn check_children_io_surfaces_direct_fallback_runs_without_hiding_them() {
        let settings = ResidentSettings {
            read_window_s: 600.0,
            read_mbps: 2.0,
            read_warmup_s: 0.0,
            write_mbps: 2.0,
            growth_window_s: 3600.0,
            growth_min_s: 900.0,
            growth_floor_s: 300.0,
            growth_mb_h: 200.0,
            growth_warmup_s: 0.0,
            call_cores_pct: 50.0,
        };
        let mb = 1024 * 1024u64;

        // Case 1: pure fallback (0 isolated runs, 3 direct fallbacks) must still surface on check children io.
        let mut st = ResidentState::default();
        st.derive_check_children(1000.0, CheckChildrenSample::default(), &settings);
        st.derive_check_children(
            1600.0,
            CheckChildrenSample::from_rows(&[fleetd_infra::child::CheckChildIo {
                label: "editcheck".into(),
                runs: 0,
                rchar: 0,
                wchar: 0,
                unknown_io: 0,
                fallback_runs: 3,
                last_fallback_reason: Some("no_user_bus"),
            }]),
            &settings,
        );
        let fallback_only = st
            .items(&settings)
            .into_iter()
            .find(|i| i.item == "check children io")
            .expect("fallback-only runs must surface check children io");
        assert_eq!(
            fallback_only.reading,
            "0.0 MB/s read, 0.0 MB/s write over 10m (0 runs, 3 direct fallback (billed to resident))"
        );

        // Case 2: mixed isolated + fallback runs report both cleanly without inflating isolated MB/s.
        let mut st2 = ResidentState::default();
        st2.derive_check_children(1000.0, CheckChildrenSample::default(), &settings);
        st2.derive_check_children(
            1600.0,
            CheckChildrenSample::from_rows(&[fleetd_infra::child::CheckChildIo {
                label: "editcheck".into(),
                runs: 2,
                rchar: 600 * mb,
                wchar: 120 * mb,
                unknown_io: 0,
                fallback_runs: 4,
                last_fallback_reason: Some("unit_not_started"),
            }]),
            &settings,
        );
        let mixed = st2
            .items(&settings)
            .into_iter()
            .find(|i| i.item == "check children io")
            .expect("mixed runs surface check children io");
        assert_eq!(
            mixed.reading,
            "1.0 MB/s read, 0.2 MB/s write over 10m (2 runs: editcheck x2, 4 direct fallback (billed to resident))"
        );
    }
}
