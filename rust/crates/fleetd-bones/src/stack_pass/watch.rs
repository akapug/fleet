
use super::{fmt_g, LayerState, StackItem, RESIDENTS_RING_MAX};
use std::collections::BTreeMap;


const MB: f64 = 1024.0 * 1024.0;
/// Linux kernel `USER_HZ` (`sysconf(_SC_CLK_TCK)`): converts `/proc/<pid>/stat` start ticks to seconds.
const CLK_TCK: f64 = 100.0;

#[derive(Clone, Debug)]
pub struct ResidentSettings {
    pub read_window_s: f64,
    pub read_mbps: f64,
    /// `stack.hub.resident_cores`: the bar on the processor time of the resident itself, in cores.
    pub cores: f64,
    /// Kernel age of a resident unit's oldest live process before `resident read rate` is judged (420 s),
    /// keeping post-start warm-up bursts out of the window (0 = from start).
    pub read_warmup_s: f64,
    pub write_mbps: f64,
    pub growth_window_s: f64,
    pub growth_min_s: f64,
    pub growth_floor_s: f64,
    pub growth_mb_h: f64,
    pub growth_warmup_s: f64,
    pub call_cores_pct: f64,
    /// The 30-min window (1800 s) the front's own children's CPU is judged over.
    pub children_cpu_window_s: f64,
    /// `stack.hub.children_cpu_bars`: the per-script CPU-s/h bars, each word `script=number`, `*` the fallback.
    pub children_cpu_bars: Vec<(String, f64)>,
}

impl Default for ResidentSettings {
    fn default() -> Self {
        super::look::LookSettings::defaults().residents
    }
}

/// One process's paired `(status VmRSS kB, smaps_rollup Rss kB)` read between two reads of its own start ticks.
type ResidentProcMem = (Option<u64>, Option<u64>);
/// One process's paired disk `(read, written)` bytes from `/proc/<pid>/io` read between two reads of its own start ticks.
type ResidentProcIo = (Option<u64>, Option<u64>);
/// Per-process `(pid, start_ticks) -> (read, written)` map for one resident unit look.
type ResidentProcIoMap = BTreeMap<(u32, u64), ResidentProcIo>;
type ChildrenCpuLook = BTreeMap<(u32, u64), (String, Option<u64>)>;

/// Below this a difference between the two disk counts of a unit is noise and is not said.
const CGROUP_SAID_FROM_MBPS: f64 = 0.5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentUnitSample {
    pub identity: Option<Vec<(u32, u64)>>,
    pub read_bytes: Option<u64>,
    pub rss_kb: Option<u64>,
    pub smaps_rss_kb: Option<u64>,
    /// The resident's processes' summed disk writes, from the same /proc/<pid>/io read as `read_bytes`; None where it did not read, never a zero. The `resident write rate` item's counter.
    pub write_bytes: Option<u64>,
    /// Disk (read, written) bytes the unit's own cgroup counted (`io.stat`, every device): the kernel's second count beside
    /// the per-process one above, ended children included. None where it did not read.
    pub cgroup_io: Option<(u64, u64)>,
    #[allow(clippy::type_complexity)]
    pub procs: Option<BTreeMap<(u32, u64), (Option<u64>, Option<u64>)>>,
    /// Per-process `(pid, start_ticks) -> (read, written)` bytes read between two reads of that process's own start ticks so a
    /// short-lived helper churning in the unit never drops or resets a stable resident's IO counter series. `None` only
    /// for legacy struct literals.
    #[allow(clippy::type_complexity)]
    pub proc_io: Option<BTreeMap<(u32, u64), (Option<u64>, Option<u64>)>>,
    /// Per-process `(pid, start_ticks) -> (script, cpu ticks so far)` of every process of the unit's cgroup but the front itself: the utime+stime of the ONE `/proc/<pid>/stat` read the identity already takes, beside the script from `/proc/<pid>/cmdline`.
    #[allow(clippy::type_complexity)]
    pub proc_cpu: Option<BTreeMap<(u32, u64), (String, Option<u64>)>>,
    /// `(pid, start_ticks) -> (cpu ticks so far, None)` of the unit's processes whose parent is outside it.
    #[allow(clippy::type_complexity)]
    pub own_cpu: Option<BTreeMap<(u32, u64), (Option<u64>, Option<u64>)>>,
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
    /// (status VmRSS, `smaps_rollup` Rss) floor slopes over the looks that read both ([`ResidentState::smaps_due`]).
    pub checked: Option<(f64, f64)>,
    /// (older, newer) half's floor slope, MiB/h ([`floor_halves`]).
    pub halves: Option<(f64, f64)>,
    pub span: f64,
    pub pid: Option<u32>,
    pub floors: usize,
    pub peak_mb: Option<f64>,
}

impl ResidentGrowth {
    /// Whether the floor rose at `bar` MiB/h or more in both halves of the window, not in one of them alone.
    fn held(&self, bar: f64) -> bool {
        self.halves.is_some_and(|(older, newer)| older >= bar && newer >= bar)
    }
}

/// Snapshot of cumulative isolated check-child counters (`fleetd_infra::child::check_children`) taken on one hub look.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckChildrenSample {
    pub runs: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub unknown_io: u64,
    pub fallback_runs: u64,
    pub by_label: BTreeMap<String, u64>,
    /// Disk (read, written) bytes of the commands this process itself ran to their end (`fleetd_infra::child::reaped_io`).
    pub own: (u64, u64),
}

impl CheckChildrenSample {
    pub fn from_rows(rows: &[fleetd_infra::child::CheckChildIo]) -> Self {
        let mut out = Self::default();
        for row in rows {
            out.runs = out.runs.saturating_add(row.runs);
            out.read_bytes = out.read_bytes.saturating_add(row.read_bytes);
            out.write_bytes = out.write_bytes.saturating_add(row.write_bytes);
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

#[derive(Clone, Debug, PartialEq)]
pub struct ChildrenCpu {
    /// The script this row is: the argv[1] of `/proc/<pid>/cmdline` when the process runs a script, else its own
    /// program name.
    pub script: String,
    /// CPU seconds this script's processes spent per hour over `span_s`.
    pub cpu_s_h: f64,
    pub span_s: f64,
    /// Processes of this script counted in the delta (a script can run several at once).
    pub procs: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ResidentState {
    pub ring: Vec<(f64, BTreeMap<String, ResidentUnitSample>)>,
    pub last_call_at: Option<f64>,
    pub last_call_usec: Option<BTreeMap<String, u64>>,
    pub resident_read: Option<ResidentRateMap>,
    pub resident_write: Option<ResidentRateMap>,
    pub resident_cpu: Option<ResidentRateMap>,
    pub resident_growth: Option<BTreeMap<String, ResidentGrowth>>,
    pub call_cores: Option<(f64, Option<f64>, usize, Option<usize>)>,
    pub cores: usize,
    pub has_call_usec: bool,
    pub check_ring: Vec<(f64, CheckChildrenSample)>,
    pub check_io: Option<CheckChildrenRate>,
    pub children_ring: Vec<(f64, ChildrenCpuLook)>,
    /// Each script's CPU-s/h over the judged window: the `children cpu` item's reading.
    pub children_cpu: Option<Vec<ChildrenCpu>>,
}

fn floors_bounded(points: &[(f64, f64)], window: f64, min_x: f64, end: f64) -> Option<(Vec<(f64, f64)>, f64)> {
    if points.is_empty() {
        return None;
    }
    let mut peak = f64::NEG_INFINITY;
    for &(_, y) in points {
        if !y.is_finite() {
            return None;
        }
        peak = peak.max(y);
    }
    if window <= 0.0 || !window.is_finite() || !end.is_finite() || !min_x.is_finite() || end <= min_x {
        return Some((Vec::new(), peak));
    }
    let full = ((end - min_x) / window).floor() as i64;
    if full < 3 {
        return Some((Vec::new(), peak));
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
    Some((found, peak))
}

/// The least-squares slope through `points`; None under two places in time.
fn slope_of(points: &[(f64, f64)]) -> Option<f64> {
    let n = points.len() as f64;
    let mx = points.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let my = points.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let sxx: f64 = points.iter().map(|(x, _)| (x - mx).powi(2)).sum();
    (sxx > 0.0).then(|| points.iter().map(|(x, y)| (x - mx) * (y - my)).sum::<f64>() / sxx)
}

fn floor_slope_bounded(points: &[(f64, f64)], window: f64, min_x: f64, end: f64) -> (Option<f64>, usize, Option<f64>) {
    let Some((found, peak)) = floors_bounded(points, window, min_x, end) else { return (None, 0, None) };
    let n = found.len();
    (slope_of(&found).filter(|_| n >= 3), n, Some(peak))
}

/// The slopes of the older and the newer half of the floors, which share the middle floor and no step between two.
/// A cache that filled once lifts one half; what keeps growing lifts both.
fn floor_halves(points: &[(f64, f64)], window: f64, min_x: f64, end: f64) -> Option<(f64, f64)> {
    let (found, _) = floors_bounded(points, window, min_x, end)?;
    let mid = found.len().checked_sub(1)? / 2;
    slope_of(&found[..=mid]).zip(slope_of(&found[mid..]))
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

/// Unbroken per-unit episode of a per-process map (`proc_io` or `own_cpu`): resets on missing/empty looks or a full
/// process-set turnover so a restarted or temporarily unreadable resident never inherits a dead or stale PID's rate.
fn unbroken_proc_series<'a>(
    ring: &'a [(f64, BTreeMap<String, ResidentUnitSample>)],
    unit: &str,
    pick: fn(&ResidentUnitSample) -> Option<&ResidentProcIoMap>,
) -> Vec<(f64, &'a ResidentProcIoMap)> {
    let mut series: Vec<(f64, &ResidentProcIoMap)> = Vec::new();
    for (at, map) in ring {
        let Some(got) = map.get(unit).and_then(pick) else {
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
    series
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

/// The bar one script is judged on: the last word of `stack.hub.children_cpu_bars` whose pattern fnmatches the
/// script's basename, `*` standing for "any script no word names". `None` when no word matches and no `*` is set.
fn children_bar<'a>(script: &str, bars: &'a [(String, f64)]) -> Option<(f64, &'a str)> {
    let name = script.rsplit('/').next().unwrap_or(script);
    let mut named = None;
    let mut fallback = None;
    for (pat, bar) in bars {
        if pat == "*" {
            fallback = Some((*bar, pat.as_str()));
        } else if fleetd_infra::glob::fnmatch_case(name, pat) {
            named = Some((*bar, pat.as_str()));
        }
    }
    named.or(fallback)
}

/// A span in whole minutes, as the readings print it: `19m`.
fn mins_words(span_s: f64) -> String {
    format!("{}m", (span_s / 60.0).round() as i64)
}

/// The CPU seconds per hour of a script's processes over the minutes it was measured: `3600 * delta / span`, or None
/// where nothing was measured between two looks (a zero span). A child that joined mid-window is judged over the
/// minutes it was there, never refused for being shorter than the whole window: `children_cpu_window_s` bounds how
/// far back the looks reach, not how long a script must have been live to have a rate.
fn children_cpu_s_h(delta_s: f64, span_s: f64) -> Option<f64> {
    (span_s > 0.0).then(|| 3600.0 * delta_s / span_s)
}

/// A bar is crossed only by CPU really spent: a span shorter than this is judged as if it were this long (600 at 600 s: 100 CPU-s).
const CHILDREN_CPU_FAIR_SPAN_S: f64 = 600.0;

impl ResidentState {
    /// Whether this look reads `smaps_rollup` too. The kernel walks every page of the process for it, and it only
    /// checks the growth slope: twice a floor sub-window is enough.
    pub(crate) fn smaps_due(&self, now: f64, settings: &ResidentSettings) -> bool {
        let read = |s: &ResidentUnitSample| s.procs.iter().flatten().any(|(_, mem)| mem.1.is_some());
        let last = self.ring.iter().rev().find(|(_, units)| units.values().any(read));
        last.is_none_or(|(at, _)| !(0.0..settings.growth_floor_s / 2.0).contains(&(now - at)))
    }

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
            let mut cpu = BTreeMap::new();
            for (unit, cur_sample) in res {
                let since = now - settings.read_window_s;
                let read_since = since.max(unit_read_warm_from(
                    cur_sample,
                    snap.uptime_s,
                    now,
                    settings.read_warmup_s,
                ));
                if cur_sample.proc_io.is_some() {
                    let series = unbroken_proc_series(&self.ring, unit, |s| s.proc_io.as_ref());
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
                    read.insert(unit.clone(), mbps_of(&column(|s| s.read_bytes), read_since));
                    let write_rows = column(|s| s.write_bytes);
                    let current = write_rows.last().is_some_and(|(_, w)| w.is_some());
                    write.insert(
                        unit.clone(),
                        if current { mbps_of(&write_rows, since) } else { (None, None, 0.0) },
                    );
                }

                if cur_sample.own_cpu.is_some() {
                    let own = unbroken_proc_series(&self.ring, unit, |s| s.own_cpu.as_ref());
                    let (ticks, span) = rate_of_procs(&own, read_since.max(now - settings.read_window_s), |(t, _)| t);
                    cpu.insert(unit.clone(), (ticks.map(|t| t / CLK_TCK), None, span));
                }

                let cur_procs = sample_procs(cur_sample);
                struct ProcGrowth {
                    pid: u32,
                    span_s: f64,
                    rss_mb_h: f64,
                    checked: Option<(f64, f64)>,
                    halves: (f64, f64),
                    floors: usize,
                    peak_mb: f64,
                }
                let mut qualified: Vec<ProcGrowth> = Vec::new();
                for (key @ (pid, start_ticks), (cur_rss, _)) in cur_procs {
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
                    let (mut both_rss, mut both_smaps) = (Vec::new(), Vec::new());
                    for (at, map) in &self.ring {
                        if *at < g_since {
                            continue;
                        }
                        if let Some((r_opt, s_opt)) = map.get(unit).and_then(|s| sample_proc_mem(s, key)) {
                            if let Some(r) = r_opt {
                                pts_rss.push((*at, r as f64));
                            }
                            if let (Some(r), Some(sm)) = (r_opt, s_opt) {
                                both_rss.push((*at, r as f64));
                                both_smaps.push((*at, sm as f64));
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
                    // Compared only where both read in every sub-window the judged slope was fit on.
                    let slope = |points: &[(f64, f64)]| {
                        let (slope, n, _) = floor_slope_bounded(points, settings.growth_floor_s, min_x, end_x);
                        slope.filter(|_| n == floors).map(|v| v * 3600.0 / 1024.0)
                    };
                    let checked = slope(&both_rss).zip(slope(&both_smaps));
                    let Some((older, newer)) = floor_halves(&pts_rss, settings.growth_floor_s, min_x, end_x) else {
                        continue;
                    };
                    qualified.push(ProcGrowth {
                        pid,
                        span_s,
                        rss_mb_h: rss_slope * 3600.0 / 1024.0,
                        checked,
                        halves: (older * 3600.0 / 1024.0, newer * 3600.0 / 1024.0),
                        floors,
                        peak_mb: peak_kb.unwrap_or(0.0) / 1024.0,
                    });
                }
                if qualified.is_empty() {
                    growth.insert(
                        unit.clone(),
                        ResidentGrowth {
                            mb_h: None,
                            checked: None,
                            halves: None,
                            span: 0.0,
                            pid: None,
                            floors: 0,
                            peak_mb: None,
                        },
                    );
                } else {
                    let total_mb_h: f64 = qualified.iter().map(|p| p.rss_mb_h).sum();
                    let checked = qualified.iter().try_fold((0.0, 0.0), |sum, p| p.checked.map(|c| (sum.0 + c.0, sum.1 + c.1)));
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
                            checked,
                            halves: Some(qualified.iter().fold((0.0, 0.0), |sum, p| (sum.0 + p.halves.0, sum.1 + p.halves.1))),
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
            self.resident_cpu = (!cpu.is_empty()).then_some(cpu);
            self.resident_growth = Some(growth);
            self.derive_children_cpu(snap.at, res, settings);
        } else {
            self.resident_read = None;
            self.resident_write = None;
            self.resident_cpu = None;
            self.resident_growth = None;
            self.children_cpu = None;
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

    pub fn derive_children_cpu(
        &mut self,
        at: f64,
        res: &BTreeMap<String, ResidentUnitSample>,
        settings: &ResidentSettings,
    ) {
        let cur: ChildrenCpuLook = res
            .values()
            .filter_map(|s| s.proc_cpu.as_ref())
            .flatten()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        if cur.is_empty() {
            self.children_cpu = None;
            return;
        }
        self.children_ring.push((at, cur));
        let keep = settings.children_cpu_window_s;
        self.children_ring.retain(|(t, _)| at - *t <= keep);
        if self.children_ring.len() > RESIDENTS_RING_MAX {
            let drop_n = self.children_ring.len() - RESIDENTS_RING_MAX;
            self.children_ring.drain(0..drop_n);
        }
        // Walk the looks backwards from the newest, charging each script the CPU its processes spent between two
        // looks that both read the same `(pid, start_ticks)`. A script's span is the time since it last contributed,
        // so a child that joined mid-window is judged over the minutes it was actually there, never over the whole
        // window, and a front restart (a new pid, or a reused pid with new start ticks) simply stops contributing
        // instead of charging a negative delta.
        let newest = self.children_ring.last().expect("pushed above");
        let mut delta: BTreeMap<String, f64> = BTreeMap::new();
        let mut oldest: BTreeMap<String, f64> = BTreeMap::new();
        let mut chain: Option<(ChildrenCpuLook, f64)> = None;
        let mut measured = false;
        for look in self.children_ring.iter().rev() {
            let cur = look.1.clone();
            let Some((prev, _)) = &chain else {
                chain = Some((cur, look.0));
                continue;
            };
            let mut contributed = false;
            for (key, (script, last)) in &cur {
                let Some((_, first)) = prev.get(key) else {
                    continue;
                };
                let (Some(f), Some(l)) = (*first, *last) else {
                    continue;
                };
                // `f` is the newer look's counter and `l` the older one's: the walk runs backwards, so the spend is
                // the newer less the older, never the other way (which saturates to zero and reads a quiet front).
                *delta.entry(script.clone()).or_insert(0.0) += f.saturating_sub(l) as f64 / CLK_TCK;
                // The walk runs from the newest look back, so the last write is the oldest look this script spent
                // on: `or_insert` would keep the newest, and a script whose spend ran the whole window would be
                // judged over one interval and read a rate of nothing.
                oldest.insert(script.clone(), look.0);
                contributed = true;
            }
            if !contributed {
                // No process of this look was measured on the look after it: the population changed underneath
                // (a restart, or every child gone), so the episode ends here.
                break;
            }
            measured = true;
            chain = Some((cur, look.0));
        }
        if !measured {
            self.children_cpu = None;
            return;
        }
        let live = newest.1.clone();
        let rows: Vec<ChildrenCpu> = delta
            .keys()
            .map(|script| ChildrenCpu {
                span_s: newest.0 - oldest.get(script).copied().unwrap_or(newest.0),
                cpu_s_h: children_cpu_s_h(
                    *delta.get(script).unwrap_or(&0.0),
                    newest.0 - oldest.get(script).copied().unwrap_or(newest.0),
                )
                .unwrap_or(0.0),
                procs: live.values().filter(|(s, _)| s == script).count(),
                script: script.clone(),
            })
            .collect();
        self.children_cpu = (!rows.is_empty()).then_some(rows);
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
            let delta_r = last.read_bytes.saturating_sub(first.read_bytes);
            let delta_w = last.write_bytes.saturating_sub(first.write_bytes);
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

    /// `unit`'s cgroup disk rate over the newest `span` seconds of the ring, MB/s; None where either end did not read.
    fn cgroup_mbps(&self, unit: &str, span: f64, write: bool) -> Option<f64> {
        let of = |units: &BTreeMap<String, ResidentUnitSample>| {
            units.get(unit)?.cgroup_io.map(|(read, written)| if write { written } else { read })
        };
        let (end, last) = self.ring.last().and_then(|(at, units)| Some((*at, of(units)?)))?;
        let (start, first) = self.ring.iter().filter(|(at, _)| end - at <= span + 1.0).find_map(|(at, units)| Some((*at, of(units)?)))?;
        (end > start).then(|| last.checked_sub(first).map(|bytes| bytes as f64 / (end - start) / MB))?
    }

    pub fn items(&self, settings: &ResidentSettings) -> Vec<StackItem> {
        let mut out = Vec::new();
        let need = settings.read_window_s / 2.0;
        let io_items: [(&str, &Option<ResidentRateMap>, f64, bool, &str, Option<f64>); 3] = [
            ("resident read rate", &self.resident_read, settings.read_mbps, false, "MB/s", Some(need)),
            ("resident write rate", &self.resident_write, settings.write_mbps, true, "MB/s", Some(need)),
            ("resident processor time", &self.resident_cpu, settings.cores, false, "cores", None),
        ];
        for (name, table, bar_mbps, write, of, need) in io_items {
            let Some(table) = table else { continue };
            let measured: Vec<(&String, f64, f64)> = table
                .iter()
                .filter_map(|(u, (mbps, _, span))| {
                    need.map_or(true, |need| *span >= need).then_some((u, (*mbps)?, *span))
                })
                .collect();
            let bar = format!("< {} {of}", fmt_g(bar_mbps));
            let worst = measured.iter().copied().reduce(|best, row| if row.1 > best.1 { row } else { best });
            let Some((unit, mbps, span)) = worst else {
                let msg = match (need, !write && settings.read_warmup_s > 0.0) {
                    (Some(need), true) => format!(
                        "{} resident(s), under {}s of counters yet (past {}s start warm-up)",
                        table.len(),
                        need as i64,
                        settings.read_warmup_s as i64
                    ),
                    (Some(need), false) => {
                        format!("{} resident(s), under {}s of counters yet", table.len(), need as i64)
                    }
                    (None, _) => format!("{} resident(s), no two looks of its own counters yet", table.len()),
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
            let system = if of == "MB/s" { self.cgroup_mbps(unit, span, write) } else { None };
            let parted = system
                .filter(|cg| (cg - mbps).abs() > cg.max(mbps) / 3.0 && cg.max(mbps) >= CGROUP_SAID_FROM_MBPS)
                .map_or_else(String::new, |cg| format!("; the system counted {cg:.1} {of} for its cgroup, commands included"));
            out.push(StackItem::new(
                name,
                state,
                format!("{unit} {mbps:.1} {of} over {}m ({coverage}){parted}", (span / 60.0) as i64),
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
                    format!(", {} direct fallback (billed to the front's children)", ch.window_fallback_runs)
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
        if let Some(rows) = &self.children_cpu {
            let mut sorted: Vec<&ChildrenCpu> = rows.iter().collect();
            sorted.sort_by(|a, b| b.cpu_s_h.total_cmp(&a.cpu_s_h).then_with(|| a.procs.cmp(&b.procs)));
            let bar_of = |c: &ChildrenCpu| children_bar(&c.script, &settings.children_cpu_bars).map(|(b, _)| b);
            let crossed = |c: &ChildrenCpu| {
                bar_of(c).filter(|b| c.cpu_s_h * (c.span_s / CHILDREN_CPU_FAIR_SPAN_S).min(1.0) >= *b)
            };
            let over = sorted.iter().filter(|c| crossed(c).is_some()).count();
            let span_str = mins_words(sorted.iter().map(|c| c.span_s).fold(0.0, f64::max));
            let rows_txt = sorted
                .iter()
                .map(|c| match crossed(c) {
                    Some(b) => {
                        format!("{} {:.0} CPU-s/h over its {:.0}", c.script, c.cpu_s_h, b)
                    }
                    _ => format!(
                        "{} {:.0} CPU-s/h over {} x{}",
                        c.script,
                        c.cpu_s_h,
                        mins_words(c.span_s),
                        c.procs
                    ),
                })
                .collect::<Vec<_>>();
            let head = rows_txt.iter().take(5).cloned().collect::<Vec<_>>().join("; ");
            let named = if rows_txt.len() > 5 {
                format!("{head} and {} more", rows_txt.len() - 5)
            } else {
                head
            };
            let bar = if settings.children_cpu_bars.is_empty() {
                "no per-script bar is set".to_string()
            } else {
                "each script under its stack.hub.children_cpu_bars bar".to_string()
            };
            let (state, reading) = if over == 0 {
                (
                    LayerState::Ok,
                    format!("{} script(s) over {span_str}: {named}", sorted.len()),
                )
            } else {
                (
                    LayerState::Broken,
                    format!(
                        "{} of {} script(s) over their bar in {span_str}: {named}",
                        over,
                        sorted.len()
                    ),
                )
            };
            out.push(
                StackItem::new("children cpu", state, reading, bar).from_source(
                    "fleet.slice cgroup.procs; /proc/<pid>/stat utime+stime; /proc/<pid>/cmdline",
                ),
            );
        }
        if let (Some((from, first)), Some((to, last))) = (self.check_ring.first(), self.check_ring.last()) {
            if to > from && last.own != (0, 0) {
                let mbps = |a: u64, b: u64| b.saturating_sub(a) as f64 / (to - from) / MB;
                out.push(StackItem::new(
                    "front children io",
                    LayerState::Ok,
                    format!("{:.1} MB/s read, {:.1} MB/s write over {}m (git and the other commands the front ran to their end)",
                        mbps(first.own.0, last.own.0), mbps(first.own.1, last.own.1), ((to - from) / 60.0) as i64),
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
                .filter(|(_, g)| g.mb_h.is_some_and(|v| v >= settings.growth_mb_h) && g.held(settings.growth_mb_h))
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
                    let rise = match g.halves {
                        Some((older, newer)) if raw >= settings.growth_mb_h && !g.held(settings.growth_mb_h) => {
                            format!("; not held: older half {older:+.0}, newer half {newer:+.0} MB/h")
                        }
                        _ => String::new(),
                    };
                    out.push(StackItem::new(
                        "resident memory growth",
                        state,
                        format!(
                            "{unit} pid {pid} floor {shown:+.0} MB/h RSS over {}m ({} sub-windows of {}s, peaks to {:.0} MB; {coverage}){rise}",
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

#[cfg(test)]
mod resident_growth_tests {
    use super::*;
    use crate::sensors::check_resident_growth;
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
                    read_bytes: Some(0),
                    rss_kb,
                    smaps_rss_kb,
                    write_bytes: Some(0), cgroup_io: None,
                    procs: Some(procs),
                    proc_io: None,
                    proc_cpu: None,
                    own_cpu: None,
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
            std::fs::write(pdir.join("io"), "read_bytes: 100\nwchar: 50\n").unwrap();
        }
        std::fs::write(proc_root.join("uptime"), "12345.67 999.00\n").unwrap();
        let sampled = look::sample_residents(&manager, &proc_root, &LookSettings::defaults(), true).unwrap();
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
        let mut walks = 0;
        for i in 0..=40u64 {
            let at = T0 + (i as f64) * STEP;
            // The page walk is taken as the look takes it, and the check still compares the two methods.
            let due = st.smaps_due(at, &settings);
            let smaps = |kb: u64| due.then_some(kb);
            walks += u32::from(due);
            let up = WARM_UPTIME + (i as f64) * STEP;
            let rust_kb = 858 * 1024 + (770 * 1024 * i * 30) / 3600;
            let front_kb = 1500 * 1024;
            let front_procs = vec![
                (3_432_835, 100, Some(front_kb), smaps(front_kb)),
                (50_000 + i as u32, ((up - 1.0) * 100.0) as u64, Some(8_000), smaps(8_000)),
            ];
            let mut rust_procs = vec![(3_429_074, 100, Some(rust_kb), smaps(rust_kb))];
            if i.is_multiple_of(2) {
                rust_procs.push((60_000 + i as u32, ((up - 1.0) * 100.0) as u64, Some(4_000), smaps(4_000)));
            }
            push_look(&mut st, &settings, at, Some(up), vec![(FRONT, front_procs), (RS, rust_procs)]);
        }
        let item = growth_item(&st, &settings);
        assert_eq!(item.state, LayerState::Broken, "{item:?}");
        assert!(item.reading.contains(RS), "{item:?}");
        assert!(item.reading.contains("pid 3429074"), "{item:?}");
        let rate = parse_mb_h(&item.reading).expect("rate in reading");
        assert!((740..=800).contains(&rate), "expected ~+770 MB/h, got {rate}: {item:?}");
        let (agree, said) = check_resident_growth(&st, &settings, 25.0);
        assert_eq!((agree, walks), (Some(true), 9), "41 looks of 30 s, a walk each 150 s: {said}");
        assert!(said.contains("agree on 2 resident(s)"), "{said}");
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

        // Without warm-up (growth_warmup_s = 0), the same fill reads Broken while it runs.
        let no_warmup = ResidentSettings { growth_warmup_s: 0.0, ..settings };
        let mut st_no_warm = ResidentState::default();
        for age in (90..=1290u64).step_by(30) {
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
    fn a_fill_that_came_once_reads_ok_and_a_leak_in_steps_reads_broken() {
        let settings = ResidentSettings::default();
        // One floor per 300 s window, oldest first, MiB.
        let read = |floors: [u64; 6]| {
            let mut st = ResidentState::default();
            for i in 0..=60u64 {
                let kb = floors[(i.saturating_sub(1) / 10) as usize] * 1024;
                let at = T0 + (i as f64) * STEP;
                let up = WARM_UPTIME + (i as f64) * STEP;
                push_look(&mut st, &settings, at, Some(up), vec![(RS, vec![(42, 100, Some(kb), Some(kb))])]);
            }
            growth_item(&st, &settings)
        };
        let fill = read([1315, 1321, 1341, 1352, 1406, 1397]);
        assert_eq!(fill.state, LayerState::Ok, "{fill:?}");
        assert!(fill.reading.contains("not held"), "{fill:?}");
        // A planted leak of 300 MB/h that comes in uneven steps.
        let leak = read([1315, 1346, 1361, 1392, 1412, 1441]);
        assert_eq!(leak.state, LayerState::Broken, "{leak:?}");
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
    fn check_children_io_surfaces_on_own_line_without_altering_resident_rate() {
        let settings = ResidentSettings {
            read_window_s: 600.0,
            read_mbps: 2.0,
            cores: 1.5,
            read_warmup_s: 0.0,
            write_mbps: 2.0,
            growth_window_s: 3600.0,
            growth_min_s: 900.0,
            growth_floor_s: 300.0,
            growth_mb_h: 200.0,
            growth_warmup_s: 0.0,
            call_cores_pct: 50.0,
            children_cpu_window_s: 1800.0,
            children_cpu_bars: vec![("*".to_string(), 600.0)],
        };
        let mut st = ResidentState::default();
        let make_res = |at: f64, rchar: u64, wchar: u64| ResidentSnapshot {
            at,
            cores: 4,
            residents: Some(BTreeMap::from([(
                FRONT.to_string(),
                ResidentUnitSample {
                    identity: Some(vec![(10, 100)]),
                    read_bytes: Some(rchar),
                    write_bytes: Some(wchar), cgroup_io: None,
                    rss_kb: Some(100_000),
                    smaps_rss_kb: Some(100_000),
                    procs: Some(BTreeMap::from([((10, 100), (Some(100_000), Some(100_000)))])),
                    proc_io: Some(BTreeMap::from([((10, 100), (Some(rchar), Some(wchar)))])),
                    proc_cpu: None,
                    own_cpu: None,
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
                read_bytes: 1800 * mb,
                write_bytes: 600 * mb,
                unknown_io: 1,
                fallback_runs: 0,
                by_label: BTreeMap::from([
                    ("editcheck".to_string(), 3),
                    ("tick-release-export-check".to_string(), 2),
                ]),
                own: (0, 0),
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
    fn a_resident_disk_line_says_the_cgroups_count_when_the_two_part() {
        let settings = ResidentSettings {
            read_window_s: 600.0,
            read_mbps: 2.0,
            cores: 1.5,
            read_warmup_s: 0.0,
            write_mbps: 2.0,
            growth_window_s: 3600.0,
            growth_min_s: 900.0,
            growth_floor_s: 300.0,
            growth_mb_h: 200.0,
            growth_warmup_s: 0.0,
            call_cores_pct: 50.0,
            children_cpu_window_s: 1800.0,
            children_cpu_bars: vec![],
        };
        let mb = 1024 * 1024u64;
        let written = |cgroup_per_s: u64| {
            let mut st = ResidentState::default();
            for (at, n) in [(1000.0, 0u64), (1600.0, 600 * mb)] {
                let sample = ResidentUnitSample {
                    identity: Some(vec![(10, 100)]),
                    read_bytes: Some(0),
                    write_bytes: Some(n),
                    cgroup_io: Some((0, n * cgroup_per_s)),
                    rss_kb: None,
                    smaps_rss_kb: None,
                    procs: None,
                    proc_io: Some(BTreeMap::from([((10, 100), (Some(0), Some(n)))])),
                    proc_cpu: None,
                    own_cpu: None,
                };
                let snap = ResidentSnapshot {
                    at,
                    cores: 4,
                    residents: Some(BTreeMap::from([("fleet-fleetd-dev.service".to_string(), sample)])),
                    call_usec: None,
                    call_tracked: None,
                    uptime_s: Some(5000.0),
                };
                st.derive(&snap, &settings);
            }
            let items = st.items(&settings);
            items.into_iter().find(|i| i.item == "resident write rate").map(|i| i.reading).unwrap_or_default()
        };
        assert!(
            written(4).contains("1.0 MB/s over 10m (worst of 1); the system counted 4.0 MB/s for its cgroup"),
            "{}",
            written(4)
        );
        assert!(!written(1).contains("system counted"), "{}", written(1));
    }

    #[test]
    fn check_children_io_surfaces_direct_fallback_runs_without_hiding_them() {
        let settings = ResidentSettings {
            read_window_s: 600.0,
            read_mbps: 2.0,
            cores: 1.5,
            read_warmup_s: 0.0,
            write_mbps: 2.0,
            growth_window_s: 3600.0,
            growth_min_s: 900.0,
            growth_floor_s: 300.0,
            growth_mb_h: 200.0,
            growth_warmup_s: 0.0,
            call_cores_pct: 50.0,
            children_cpu_window_s: 1800.0,
            children_cpu_bars: vec![("*".to_string(), 600.0)],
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
                read_bytes: 0,
                write_bytes: 0,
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
            "0.0 MB/s read, 0.0 MB/s write over 10m (0 runs, 3 direct fallback (billed to the front's children))"
        );

        // Case 2: mixed isolated + fallback runs report both cleanly without inflating isolated MB/s.
        let mut st2 = ResidentState::default();
        st2.derive_check_children(1000.0, CheckChildrenSample::default(), &settings);
        st2.derive_check_children(
            1600.0,
            CheckChildrenSample::from_rows(&[fleetd_infra::child::CheckChildIo {
                label: "editcheck".into(),
                runs: 2,
                read_bytes: 600 * mb,
                write_bytes: 120 * mb,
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
            "1.0 MB/s read, 0.2 MB/s write over 10m (2 runs: editcheck x2, 4 direct fallback (billed to the front's children))"
        );
    }
}
