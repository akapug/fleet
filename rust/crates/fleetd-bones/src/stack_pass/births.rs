
use super::rise::{MinuteSample, Rise, RisePage, RiseSettings};
use super::{fmt_g, LayerState, StackItem};
use fleetd_infra::proc_events::ProcEvent;
use fleetd_infra::glob::fnmatch_case;
use crate::settings::value;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const NAME: &str = "task births";
pub const EFFECTS: [&str; 2] = ["load5 per core", "cpu pressure avg60"];
/// Slices that hold unrelated scopes and services side by side: a scope under one of these keeps its own name.
const SHARED: [&str; 6] = ["app.slice", "background.slice", "session.slice", "system.slice", "user.slice", "init.scope"];
const SHARED_PREFIX: [&str; 1] = ["orca_ptys_"];
pub const PANE_SCOPE: &str = "orca_pty_";
const ARGV_MAX: usize = 200;
const USER_HZ: f64 = 100.0;
const RESERVED_PIDS: u64 = 300;
const PID_MAX: u64 = 4_194_304;
/// One /proc/stat read is bounded at 1 MiB (its intr line grows with the interrupts); a task's own file at 4 KiB.
const STAT_MAX: u64 = 1 << 20;
const TASK_MAX: u64 = 4096;
/// Minimum seconds between attribution slices triggered solely by `stack.hub.births_parent_bar_per_s`, so ticks under the hub and whole-seat bars run the per-parent census at most once a minute.
pub const PARENT_CENSUS_INTERVAL_S: f64 = 60.0;

#[derive(Clone, Debug, PartialEq)]
pub struct BirthsSettings {
    pub look_s: f64,
    pub per_s_bar: f64,
    pub window_s: f64,
    pub storm_per_s: f64,
    pub storm_s: f64,
    pub gap_s: f64,
    pub slice_s: f64,
    pub poll_ms: f64,
    pub slice_cpu_ms: f64,
    pub top: usize,
    /// `stack.hub.births_seat_bar_per_s` (100): one seat cgroup's births/s bar; 0: no seat bar.
    pub seat_bar_per_s: f64,
    /// `stack.hub.births_seat_window_s` (60): how long a seat run must hold before the seat is asked.
    pub seat_window_s: f64,
    /// `stack.hub.births_seat_stop` (true): whether a run past the stop line has its spawner's tree SIGSTOPped.
    pub seat_stop: bool,
    /// `stack.hub.births_seat_stop_s` (180): how long a seat run must hold before the stop.
    pub seat_stop_s: f64,
    /// `stack.hub.births_seat_lead_s` (600): how long an ask may go unanswered before the seat's project lead is told.
    pub seat_lead_s: f64,
    /// `stack.hub.births_seat_spare`: globs a process is never stopped for (comm, argv[0], `-m` module, an
    /// interpreter's script, the executable's program — never a later argument).
    pub seat_spare: Vec<String>,
    /// `stack.hub.births_seat_cure`: the cure line the ask carries.
    pub seat_cure: String,
    /// `stack.hub.births_parent_bar_per_s` (12): one parent process's births/s bar inside a seat cgroup; 0: disabled.
    pub parent_bar_per_s: f64,
    /// `stack.hub.births_parent_stop` (false): whether a parent-bar run past `births_seat_stop_s` SIGSTOPs the
    /// spawner's tree; false runs tell-only and logs/counts who it would have stopped without sending SIGSTOP.
    pub parent_stop: bool,
    /// `stack.hub.births_parent_short_bar_per_s` (15): short-window per-parent births/s bar beside the 60 s long
    /// window inside a seat cgroup; 0: disabled.
    pub parent_short_bar_per_s: f64,
    /// `stack.hub.births_parent_short_window_s` (20): seconds one non-main parent must hold
    /// `births_parent_short_bar_per_s` before the short-window arm asks (ask/tell only; never stops).
    pub parent_short_window_s: f64,
    /// The rise over the trailing hour (rise.rs): `stack.hub.births_rise_*`.
    pub rise: RiseSettings,
}

pub type Kill = Arc<dyn Fn(u32, i32) -> Result<(), String> + Send + Sync>;

pub type SeatOf = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub type Mains = Arc<dyn Fn(&str) -> std::collections::BTreeSet<u64> + Send + Sync>;

#[derive(Clone, Default)]
pub struct SeatBar {
    pub kill: Option<Kill>,
    pub mains: Option<Mains>,
    pub leads: Option<Leads>,
}

/// The live seats a page about a seat goes to, best first (its project's lead, then the paging order's next names).
/// The seat itself may be one of them: the caller passes it over.
pub type Leads = Arc<dyn Fn(&str) -> Vec<String> + Send + Sync>;

/// A seat cgroup's births by what was started: child kind -> (count, one argv), over every spawner in it.
pub type Kinds = BTreeMap<String, (u64, Option<String>)>;

pub const SIGSTOP: i32 = 19;

pub fn live_kill() -> Kill {
    Arc::new(|pid, sig| {
        fleetd_infra::isolation::signal_pid(pid, sig).map_err(|e| format!("kill({pid}, {sig}): {e}"))
    })
}

impl BirthsSettings {
    pub fn read(values: &Map<String, Value>) -> Result<BirthsSettings, String> {
        let num = |key: &str| value(values, key).map(|v| v.as_f64().unwrap_or_default());
        let words = |key: &str| {
            value(values, key).map(|v| {
                v.as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<String>>())
                    .unwrap_or_default()
            })
        };
        Ok(BirthsSettings {
            look_s: num("stack.look_s")?,
            per_s_bar: num("stack.hub.births_per_s_bar")?,
            window_s: num("stack.hub.births_window_s")?,
            storm_per_s: num("stack.hub.births_storm_per_s")?,
            storm_s: num("stack.hub.births_storm_s")?,
            gap_s: num("stack.hub.births_gap_s")?,
            slice_s: num("stack.hub.births_slice_s")?,
            poll_ms: num("stack.hub.births_poll_ms")?,
            slice_cpu_ms: num("stack.hub.births_slice_cpu_ms")?,
            top: num("stack.hub.births_top")? as usize,
            seat_bar_per_s: num("stack.hub.births_seat_bar_per_s")?,
            seat_window_s: num("stack.hub.births_seat_window_s")?,
            seat_stop: value(values, "stack.hub.births_seat_stop")?.as_bool().unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool("stack.hub.births_seat_stop")),
            seat_stop_s: num("stack.hub.births_seat_stop_s")?,
            seat_lead_s: num("stack.hub.births_seat_lead_s")?,
            seat_spare: words("stack.hub.births_seat_spare")?,
            seat_cure: value(values, "stack.hub.births_seat_cure")?
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            parent_bar_per_s: num("stack.hub.births_parent_bar_per_s")?,
            parent_stop: value(values, "stack.hub.births_parent_stop")?.as_bool().unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool("stack.hub.births_parent_stop")),
            parent_short_bar_per_s: num("stack.hub.births_parent_short_bar_per_s")?,
            parent_short_window_s: num("stack.hub.births_parent_short_window_s")?,
            rise: RiseSettings {
                x: num("stack.hub.births_rise_x")?,
                minutes: num("stack.hub.births_rise_minutes")? as usize,
                trailing_min: num("stack.hub.births_rise_trailing_min")? as usize,
                cores_floor: num("stack.hub.births_rise_cores_floor")?,
            },
        })
    }

}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rates {
    /// The median of the rates of the looks that started inside the window.
    pub median: Option<f64>,
    /// The last look's rate.
    pub last: Option<f64>,
    /// Seconds from the first look inside the window to this one.
    pub span: f64,
    /// Looks inside the window.
    pub looks: usize,
    /// How long every look has run at or over the storm bar, no look spanning a gap.
    pub storm_s: f64,
}

/// One look's births: the counter ring and its rates (None with why when the counter did not read), and on a look over
/// the bar the slice that says where they came from. The hub look keeps the last one and hands it to the next.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Births {
    pub at: f64,
    /// (look time, /proc/stat processes) for the looks a window and a storm need.
    pub ring: Vec<(f64, u64)>,
    pub rates: Option<Rates>,
    pub why: Option<String>,
    pub from: Option<Slice>,
    pub seats: BTreeMap<String, SeatRun>,
    /// The minute buckets of the rise (rise.rs), carried look to look.
    pub rise: Rise,
    /// The rise pages this look owes (the stack look opens one obligation each).
    pub rise_pages: Vec<RisePage>,
    /// Instant (`at`) of the last look that took an attribution slice, carried look to look so `wanted` throttles
    /// per-parent-bar slices to at most once per `PARENT_CENSUS_INTERVAL_S` under the hub and whole-seat bars.
    pub last_slice_at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeatUnit {
    /// Births read in the cgroup this slice.
    pub n: u64,
    /// The process that spawned most of them (a thread's spawner is its own process).
    pub spawner: u64,
    pub spawner_n: u64,
    pub spawner_argv: Option<String>,
    /// The spawner's start time in ticks: the stop re-reads it (a moved one is a reused pid).
    pub spawner_start: Option<u64>,
    /// Its top child kind, that kind's count and one argv.
    pub kid: String,
    pub kid_n: u64,
    pub kid_argv: Option<String>,
    #[serde(default)]
    pub vendor: Option<String>,
}

/// One active over-bar spawner's continuous onset inside a seat cgroup run so concurrent loops trading #1/#2 across
/// slices keep their own hold windows instead of resetting each other to 0 s.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpawnerOnset {
    pub spawner: u64,
    pub spawner_start: u64,
    #[serde(default)]
    pub spawner_since: Option<f64>,
    #[serde(default)]
    pub parent_since: Option<f64>,
    #[serde(default)]
    pub parent_short_since: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeatRun {
    pub unit: String,
    /// The run's first look (whole seconds as read; a gap restarts it).
    pub since: f64,
    /// This look's instant.
    pub seen: f64,
    /// The cgroup's births/s this look, a lower bound.
    pub rate: f64,
    /// The seat the unit is, or None (UNKNOWN — the hub item names it and nobody is asked).
    pub seat: Option<String>,
    pub span_s: f64,
    /// The first look of those in a row, this one included, whose top spawner was this same process with its own births
    /// at or over `stack.hub.births_seat_bar_per_s`. None: it is under the seat bar itself, its start time did not
    /// read, or an earlier release wrote the row. `since` is the cgroup's and says nothing of any one process.
    #[serde(default)]
    pub spawner_since: Option<f64>,
    /// The first look of those in a row, this one included, whose top spawner was this same process with its own births
    /// at or over `stack.hub.births_parent_bar_per_s`. None: it is under the parent bar itself, the parent bar is 0, or
    /// its start time did not read.
    #[serde(default)]
    pub parent_since: Option<f64>,
    /// The first look of those in a row, this one included, whose top non-main spawner was this same process with its
    /// own births at or over `stack.hub.births_parent_short_bar_per_s`. None: it is under the short parent bar itself,
    /// the short bar is 0, or its start time did not read.
    #[serde(default)]
    pub parent_short_since: Option<f64>,
    /// Continuous per-spawner onsets for active over-bar spawners in this cgroup run (capped at 32).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spawner_onsets: Vec<SpawnerOnset>,
    #[serde(flatten)]
    pub read: SeatUnit,
}

impl SeatRun {
    /// Seconds the spawner has held the seat bar itself, None when it does not.
    pub fn spawner_held(&self) -> Option<f64> {
        self.spawner_since.map(|since| self.seen - since)
    }

    /// Seconds the spawner has held the parent bar itself, None when it does not.
    pub fn parent_held(&self) -> Option<f64> {
        self.parent_since.map(|since| self.seen - since)
    }

    /// Seconds the spawner has held the short-window per-parent bar itself, None when it does not.
    /// Includes the slice's own `span_s` when one slice already spans the short window (e.g. 372 births in a 20 s
    /// slice = 18.6/s over 20 s), while keeping multi-look elapsed seconds on normal 1 s slices.
    pub fn parent_short_held(&self) -> Option<f64> {
        self.parent_short_since.map(|since| (self.seen - since).max(self.span_s))
    }

    /// True when the spawner has held the short-window per-parent bar long enough to trip (`parent_short_window_s`).
    pub fn parent_short_due(&self, s: &BirthsSettings) -> bool {
        s.parent_short_bar_per_s > 0.0
            && self.parent_short_held().is_some_and(|held| held >= s.parent_short_window_s)
    }

    /// True when this run is held only by the per-parent bar (long or short window; the cgroup itself is under the
    /// whole-seat bar).
    pub fn is_parent_bar(&self, s: &BirthsSettings) -> bool {
        (s.seat_bar_per_s <= 0.0 || self.rate < s.seat_bar_per_s)
            && (self.parent_since.is_some() || self.parent_short_since.is_some())
    }

    /// The spawner's own births/s this look: its share of the cgroup's.
    pub fn spawner_rate(&self) -> f64 {
        self.rate * self.read.spawner_n as f64 / self.read.n.max(1) as f64
    }
}

#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)] // at most one a look, moved once into the reading: boxing buys nothing and costs every match
pub enum Slice {
    Unread { why: String, cpu_ms: Option<f64> },
    Read(SliceRead),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SliceRead {
    pub span_s: f64,
    /// /proc/stat processes over the slice: the denominator of every share.
    pub births: u64,
    /// Where the slice read its births from.
    pub source: Source,
    /// Births attributed to a cgroup (the stream: whose root spawner was read).
    pub read: u64,
    /// Births no cgroup was read for (the sampler: gone before read; the stream: every ancestor gone before read).
    pub exited: u64,
    /// The sampler's ids that were occupied, no birth; 0 from the stream.
    pub skipped: u64,
    /// The sampler's ids a CPU-budget cut left unopened; 0 from the stream.
    pub unread: u64,
    pub cut: bool,
    pub budget_ms: f64,
    pub top: Vec<(String, u64)>,
    pub top_kid: Option<TopKid>,
    pub cpu_ms: f64,
    pub units: BTreeMap<String, SeatUnit>,
    /// Per seat cgroup, every root spawner observed this slice sorted by births descending (then smallest pid).
    /// `units[unit]` holds the overall top spawner; `seat_runs` consults this list so skipping a seat's own main
    /// process still catches a runaway child loop in the same cgroup.
    pub unit_spawners: BTreeMap<String, Vec<SeatUnit>>,
    /// Per seat cgroup, every child kind it started this slice (the lead's page sums them over the looks).
    pub kinds: BTreeMap<String, Kinds>,
    pub spawners: Vec<Spawner>,
    /// The stream's top root spawners by their reaped children's CPU over the slice; empty from the sampler.
    pub reapers: Vec<Spawner>,
    /// The cores every root's reaped children spent over the slice; None when coverage or the CPU endpoints are incomplete.
    pub short_lived_cores: Option<f64>,
    /// Processes born and gone inside the slice.
    pub short_lived: u64,
}

/// Where a slice read its births from.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// The kernel's fork stream: the FORK events read, and how many receives its queue overran (events dropped).
    Stream { forks: u64, lost: u64 },
    /// ns_last_pid and /proc; `fallback` says why the stream was not read, None for a /proc not the host's.
    Sampler { fallback: Option<String> },
}

impl Default for Source {
    fn default() -> Source {
        Source::Sampler { fallback: None }
    }
}

/// One root spawner the stream read: the process that kept spawning, with its births and its reaped children's CPU.
#[derive(Clone, Debug, PartialEq)]
pub struct Spawner {
    pub pid: u64,
    pub unit: String,
    pub argv: Option<String>,
    /// Births it (or a process it spawned inside the slice) made.
    pub n: u64,
    /// Processes it spawned that were born and gone inside the slice.
    pub short_lived: u64,
    /// Cores its reaped children spent over the slice (cutime+cstime), 0 when it did not read twice.
    pub child_cores: f64,
}

impl Spawner {
    /// "pid 4242 `python3 -I -` in agents-x.slice".
    pub fn label(&self) -> String {
        format!("pid {} `{}` in {}", self.pid, self.argv.as_deref().unwrap_or("argv unread"), self.unit)
    }
}

/// One cgroup's most-forked child kind: its comm, how many of the slice's births it was, and one of their argv.
#[derive(Clone, Debug, PartialEq)]
pub struct TopKid {
    pub kind: String,
    pub count: u64,
    pub sample_argv: Option<String>,
}

pub trait SliceClock {
    fn sleep(&mut self, d: Duration);
    fn wall(&mut self) -> f64;
    fn cpu(&mut self) -> Option<f64>;
}

/// The live clocks: a real sleep, a monotonic wall and duty 0's thread CPU clock.
pub struct RealClock(Instant);

impl RealClock {
    pub fn new() -> RealClock {
        RealClock(Instant::now())
    }
}

impl Default for RealClock {
    fn default() -> RealClock {
        RealClock::new()
    }
}

impl SliceClock for RealClock {
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    fn wall(&mut self) -> f64 {
        self.0.elapsed().as_secs_f64()
    }
    fn cpu(&mut self) -> Option<f64> {
        fleetd_infra::time::thread_cpu().map(|d| d.as_secs_f64())
    }
}

/// One procfs file through duty 0's no-follow reader; None when it does not read (the caller names it unread).
fn read(path: &Path, max: u64) -> Option<String> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, max, false).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The first `max` bytes of a procfs file however long it is. An argv is read this way: `read` refuses a file over its
/// bound, so a CLI launched with a 12 KB prompt in its argv read as "argv unread" and no spare glob saw its program.
fn head(path: &Path, max: u64) -> Option<String> {
    Some(String::from_utf8_lossy(&fleetd_infra::fs::read_head(path, max).ok()?).into_owned())
}

fn number(path: &Path) -> Option<u64> {
    read(path, 64)?.trim().parse().ok()
}

/// /proc/stat's `processes`: tasks created since boot, threads included; None when it does not read.
pub fn counter(proc: &Path) -> Option<u64> {
    let text = read(&proc.join("stat"), STAT_MAX)?;
    text.lines().find_map(|l| l.strip_prefix("processes "))?.trim().parse().ok()
}

/// The attribution denominator needs both endpoints; the look's independent host counter is not changed here.
fn slice_births(proc: &Path, first: u64) -> Result<u64, String> {
    let last = counter(proc).ok_or_else(|| format!("{}/stat processes stopped reading", proc.display()))?;
    last.checked_sub(first)
        .ok_or_else(|| format!("{}/stat processes went backward during the slice ({first} to {last})", proc.display()))
}

pub fn derive(at: f64, got: Result<u64, String>, before: Option<&Births>, s: &BirthsSettings) -> Births {
    let mut ring = before.map(|b| b.ring.clone()).unwrap_or_default();
    match &got {
        Ok(n) => {
            if ring.last().is_some_and(|&(t, c)| *n < c || at <= t) {
                ring.clear();
            }
            ring.push((at, *n));
        }
        Err(_) => ring.clear(),
    }
    let keep = s.window_s.max(s.storm_s) + 4.0 * s.look_s;
    ring.retain(|row| at - row.0 <= keep);
    let rates = got.as_ref().ok().map(|_| rates(&ring, s));
    let last_slice_at = if got.is_err() {
        None
    } else {
        before.and_then(|b| b.last_slice_at).filter(|&prev| at >= prev)
    };
    Births {
        at,
        ring,
        rates,
        why: got.err(),
        from: None,
        seats: before.map(|b| b.seats.clone()).unwrap_or_default(),
        rise: before.map(|b| b.rise.clone()).unwrap_or_default(),
        rise_pages: Vec::new(),
        last_slice_at,
    }
}

pub fn rates(ring: &[(f64, u64)], s: &BirthsSettings) -> Rates {
    let Some(&(now, _)) = ring.last().filter(|_| ring.len() >= 2) else {
        return Rates::default();
    };
    let looks: Vec<(f64, f64, f64)> = ring
        .windows(2)
        .map(|w| (w[0].0, w[1].0, w[1].1.saturating_sub(w[0].1) as f64 / (w[1].0 - w[0].0)))
        .collect();
    let inside: Vec<&(f64, f64, f64)> = looks.iter().filter(|r| r.0 >= now - s.window_s).collect();
    let mut values: Vec<f64> = inside.iter().map(|r| r.2).collect();
    values.sort_by(f64::total_cmp);
    let n = values.len();
    let median = match n {
        0 => None,
        _ if n % 2 == 1 => Some(values[n / 2]),
        _ => Some((values[n / 2 - 1] + values[n / 2]) / 2.0),
    };
    let mut run = None;
    for &(start, end, rate) in looks.iter().rev() {
        // A look over a long gap is one average over it: it neither starts nor carries a sustained run.
        if rate < s.storm_per_s || end - start > s.gap_s {
            break;
        }
        run = Some(start);
    }
    Rates {
        median,
        last: looks.last().map(|r| r.2),
        span: inside.first().map_or(0.0, |r| now - r.0),
        looks: n,
        storm_s: run.map_or(0.0, |start| now - start),
    }
}

pub fn storm(b: &Births, s: &BirthsSettings) -> Option<(f64, f64)> {
    let r = b.rates.as_ref()?;
    (r.storm_s > 0.0 && r.storm_s >= s.storm_s).then_some((b.at - r.storm_s, b.at))
}

/// Lowest enabled per-parent rate bar (long or short window), None when both are 0.
fn min_parent_bar(s: &BirthsSettings) -> Option<f64> {
    [s.parent_bar_per_s, s.parent_short_bar_per_s]
        .into_iter()
        .filter(|&v| v > 0.0)
        .min_by(f64::total_cmp)
}

/// True when this look must say where its births came from: the median or the last look at or over the hub bar, the last look at or over the seat bar, or — at most once per `PARENT_CENSUS_INTERVAL_S` (60 s), or `parent_short_window_s` while a short-window suspect parent is already active — the last look at or over the per-parent bar.
pub fn wanted(b: &Births, s: &BirthsSettings) -> bool {
    let Some(r) = &b.rates else { return false };
    if [r.median, r.last].into_iter().flatten().any(|v| v >= s.per_s_bar)
        || (s.seat_bar_per_s > 0.0 && r.last.is_some_and(|v| v >= s.seat_bar_per_s))
    {
        return true;
    }
    let Some(bar) = min_parent_bar(s) else {
        return false;
    };
    if !r.last.is_some_and(|v| v >= bar) {
        return false;
    }
    let has_short_candidate = s.parent_short_bar_per_s > 0.0
        && r.last.is_some_and(|v| v >= s.parent_short_bar_per_s)
        && b.seats.values().any(|run| run.parent_short_since.is_some());
    let interval = if has_short_candidate {
        s.parent_short_window_s.min(PARENT_CENSUS_INTERVAL_S)
    } else {
        PARENT_CENSUS_INTERVAL_S
    };
    b.last_slice_at.is_none_or(|prev| b.at < prev || b.at - prev >= interval)
}

pub type SliceFn = Arc<dyn Fn(&BirthsSettings, &Path) -> Slice + Send + Sync>;

pub fn look(proc: &Path, at: f64, before: Option<&Births>, s: &BirthsSettings) -> Births {
    look_with(proc, at, before, s, &|s, proc| attribute(s, proc, &mut RealClock::new()))
}

pub fn look_with(
    proc: &Path,
    at: f64,
    before: Option<&Births>,
    s: &BirthsSettings,
    slice: &dyn Fn(&BirthsSettings, &Path) -> Slice,
) -> Births {
    let got = counter(proc).ok_or_else(|| format!("{}/stat processes does not read", proc.display()));
    let mut b = derive(at, got, before, s);
    // The first look of a minute takes the slice too while the rise is on: the minute's short-lived cores and parents.
    let minute = s.rise.on() && b.rates.as_ref().is_some_and(|r| r.last.is_some()) && b.rise.due(at);
    if wanted(&b, s) || minute {
        b.from = Some(slice(s, proc));
        b.last_slice_at = Some(at);
    }
    if minute {
        let sample = minute_sample(&b);
        b.rise_pages = b.rise.observe(&sample, &s.rise);
    }
    b
}

/// This look's minute reading for the rise: the last look's births rate, and from a stream slice its short-lived cores
/// and the parents of both.
pub fn minute_sample(b: &Births) -> MinuteSample {
    let read = match &b.from {
        Some(Slice::Read(r)) => Some(r),
        _ => None,
    };
    let short_lived_cores = read.and_then(|r| r.short_lived_cores);
    MinuteSample {
        at: b.at,
        births_per_s: b.rates.as_ref().and_then(|r| r.last),
        short_lived_cores,
        births_parents: read.map_or_else(Vec::new, |r| r.spawners.iter().map(|s| (s.label(), s.n)).collect()),
        short_lived_parents: read.filter(|_| short_lived_cores.is_some())
            .map_or_else(Vec::new, |r| r.reapers.iter().map(|s| (s.label(), s.child_cores)).collect()),
    }
}

/// The unit a task's cgroup line names: the leaf service or scope, or for a per-call scope the slice that owns it.
pub fn owner(line: &str) -> String {
    let line = line.trim();
    let path = line.rsplit_once("::").map_or(line, |(_, p)| p).trim_matches('/');
    if path.is_empty() {
        return "-.slice (root cgroup)".into();
    }
    let parts: Vec<&str> = path.split('/').collect();
    // Any unit inside a seat cgroup (e.g. headless `fleet-headless-pane_*.service`, `fleet-call-*.scope`, or nested
    // subcgroups under `agents-<seat>.slice` / `orca_pty_*.scope`) belongs to that seat cgroup.
    if let Some(unit) = parts.iter().rev().find(|p| seat_unit(p)) {
        return (*unit).into();
    }
    let leaf = parts[parts.len() - 1];
    if leaf.ends_with(".scope") && parts.len() > 1 {
        let parent = parts[parts.len() - 2];
        let user = parent
            .strip_prefix("user-")
            .and_then(|r| r.strip_suffix(".slice"))
            .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()));
        if parent.ends_with(".slice")
            && !SHARED.contains(&parent)
            && !SHARED_PREFIX.iter().any(|p| parent.starts_with(p))
            && !user
        {
            return parent.into();
        }
    }
    leaf.into()
}

/// The ids handed out after `lo` up to `hi` and how many, across a wrap at pid_max (lazy: a wide range costs nothing
/// until read).
fn ids(lo: u64, hi: u64, pid_max: u64) -> (Box<dyn Iterator<Item = u64>>, u64) {
    if hi >= lo {
        return (Box::new(lo + 1..=hi), hi - lo);
    }
    let n = pid_max.saturating_sub(lo + 1) + hi.saturating_sub(RESERVED_PIDS);
    (Box::new((lo + 1..pid_max).chain(RESERVED_PIDS + 1..=hi)), n)
}

/// A task's start time (USER_HZ ticks since boot, /proc/<id>/stat field 22) and its comm, None when it is gone.
fn task(proc: &Path, pid: u64) -> Option<(u64, String)> {
    task_row(proc, pid).map(|t| (t.start, t.comm))
}

/// One read of /proc/<id>/stat, its times in USER_HZ ticks: when the task started, its comm, the CPU it spent itself
/// (utime+stime) and the CPU of the children it reaped (cutime+cstime).
struct TaskRow {
    start: u64,
    comm: String,
    spent: u64,
    reaped: u64,
}

fn task_row(proc: &Path, pid: u64) -> Option<TaskRow> {
    let raw = read(&proc.join(pid.to_string()).join("stat"), TASK_MAX)?;
    let (head, rest) = raw.rsplit_once(')')?;
    let comm = head.split_once('(').map_or("", |(_, c)| c).to_string();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let tick = |i: usize| fields.get(i)?.parse::<u64>().ok();
    Some(TaskRow {
        start: tick(19)?,
        comm,
        spent: tick(11)?.saturating_add(tick(12)?),
        reaped: tick(13)?.saturating_add(tick(14)?),
    })
}

/// The `s.top` processes that spent the most CPU over `s.slice_s`, as "name pid cores", or why none was read: two reads
/// of every /proc/<id>/stat, the slice between them. The name is the kernel's comm, never the argv (it can hold a
/// key). A process born in the slice counts from its birth. It waits the slice out, so its caller is off the clock's
/// thread; the look takes it only while a CPU bar is broken.
pub(super) fn busiest(proc: &Path, s: &BirthsSettings) -> Result<String, String> {
    let read_all = || -> Result<BTreeMap<u64, TaskRow>, String> {
        let dir = std::fs::read_dir(proc).map_err(|e| format!("processes unread: {}", e.kind()))?;
        let pids = dir.flatten().filter_map(|e| e.file_name().to_str()?.parse::<u64>().ok());
        Ok(pids.filter_map(|pid| Some((pid, task_row(proc, pid)?))).collect())
    };
    let (from, before) = (Instant::now(), read_all()?);
    std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.slice_s));
    let (span, after) = (from.elapsed().as_secs_f64(), read_all()?);
    let mut spent: Vec<(u64, u64, String)> = after
        .into_iter()
        .map(|(pid, t)| {
            let had = before.get(&pid).filter(|b| b.start == t.start).map_or(0, |b| b.spent);
            (t.spent.saturating_sub(had), pid, t.comm)
        })
        .filter(|(ticks, ..)| *ticks > 0)
        .collect();
    if spent.is_empty() {
        return Err("no process seen using CPU".into());
    }
    spent.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let named = spent.iter().take(s.top).map(|(ticks, pid, comm)| {
        let name: String = comm.chars().filter(|c| !c.is_control()).collect();
        format!("{name} {pid} {:.1} cores", *ticks as f64 / USER_HZ / span)
    });
    Ok(named.collect::<Vec<_>>().join(", "))
}

/// A task's argv, its NULs read as spaces, empty when it reads none (a kernel thread, a task already gone).
fn argv(proc: &Path, pid: u64) -> Option<String> {
    let raw = head(&proc.join(pid.to_string()).join("cmdline"), TASK_MAX)?;
    let text = raw.split('\0').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

fn cgroup(proc: &Path, pid: u64) -> Option<String> {
    let raw = read(&proc.join(pid.to_string()).join("cgroup"), TASK_MAX)?;
    let line = raw.lines().find(|l| l.starts_with("0::")).or_else(|| raw.lines().next()).unwrap_or("");
    Some(owner(line))
}


/// Whether the seat bar judges this unit: an agents-*.slice or a pane host's per-pty scope.
fn seat_unit(unit: &str) -> bool {
    (unit.starts_with("agents-") && unit.ends_with(".slice"))
        || (unit.starts_with(PANE_SCOPE) && unit.ends_with(".scope"))
}

fn status(proc: &Path, pid: u64) -> Option<(String, u64, u64)> {
    let raw = read(&proc.join(pid.to_string()).join("status"), 1024)?;
    let mut got = std::collections::BTreeMap::new();
    for line in raw.lines() {
        if let Some((key, value)) = line.split_once(':') {
            if matches!(key, "Name" | "Tgid" | "PPid") {
                got.insert(key, value.trim().to_owned());
            }
        }
    }
    let name = got.get("Name")?.clone();
    let tgid = got.get("Tgid")?.parse().ok()?;
    let ppid = got.get("PPid")?.parse().ok()?;
    Some((name, tgid, ppid))
}

pub(super) fn seat_argv(proc: &Path, pid: u64) -> Option<String> {
    let raw = head(&proc.join(pid.to_string()).join("cmdline"), ARGV_MAX as u64 + 1)?;
    let line = raw
        .split('\0')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() {
        return None;
    }
    Some(if line.chars().count() > ARGV_MAX {
        let cut: String = line.chars().take(ARGV_MAX).collect();
        format!("{cut}...")
    } else {
        line
    })
}

/// Whether `arg` is a path under `.orca/agent-hooks/` (relative `.orca/agent-hooks/...` or containing
/// `/.orca/agent-hooks/...`, e.g. `/home/op/.orca/agent-hooks/claude-hook.sh` or `~/.orca/agent-hooks/x.sh`).
fn is_orca_hook_path(arg: &str) -> bool {
    let tail = arg
        .strip_prefix(".orca/agent-hooks/")
        .or_else(|| arg.split_once("/.orca/agent-hooks/").map(|(_, rest)| rest));
    tail.is_some_and(|rest| !rest.is_empty())
}

/// Whether `arg`'s basename is a Bourne-family shell that can run an Orca hook script file.
fn is_shell_bin(arg: &str) -> bool {
    let base = arg.rsplit('/').next().unwrap_or(arg);
    matches!(base, "sh" | "bash" | "dash" | "zsh" | "ash" | "ksh")
}

/// Whether `argv` executes a file under `.orca/agent-hooks/`.
///
/// - `argv[0]` itself is a path under `.orca/agent-hooks/`, OR
/// - optional `env` wrapper(s) (skipping `env`, flags like `-S`/`-i`/`-u NAME`, and `KEY=VAL` assignments) followed by
///   a direct `.orca/agent-hooks/` executable or a shell (`sh`, `bash`, `dash`, `zsh`, `ash`, `ksh`) whose first
///   non-option positional argument is a path under `.orca/agent-hooks/`.
///
/// A shell invoked with `-c` (including combined short flags like `-lc`/`-ec`/`-xc` or `--command`) or `-s` never
/// matches, even when its command text mentions `.orca/agent-hooks/`.
fn is_orca_agent_hook(argv: Option<&str>) -> bool {
    let Some(line) = argv else { return false };
    if !line.contains(".orca/agent-hooks/") {
        return false;
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        let base = words[i].rsplit('/').next().unwrap_or(words[i]);
        if base != "env" {
            break;
        }
        i += 1;
        let mut flags_done = false;
        while i < words.len() {
            let w = words[i];
            if !flags_done {
                if w == "--" {
                    flags_done = true;
                    i += 1;
                    continue;
                }
                if w == "-" || w == "-S" || w == "--split-string" {
                    i += 1;
                    continue;
                }
                if matches!(w, "--unset" | "--chdir" | "--argv0")
                    || (w.starts_with('-')
                        && !w.starts_with("--")
                        && (w.ends_with('u') || w.ends_with('C') || w.ends_with('a')))
                {
                    i += 2;
                    continue;
                }
                if w.starts_with('-') {
                    i += 1;
                    continue;
                }
            }
            if w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && !k.contains('/')) {
                i += 1;
                continue;
            }
            break;
        }
    }
    let Some(&cmd) = words.get(i) else { return false };
    if is_orca_hook_path(cmd) {
        return true;
    }
    if !is_shell_bin(cmd) {
        return false;
    }
    let mut j = i + 1;
    while j < words.len() {
        let w = words[j];
        if w == "--" || w == "-" {
            return words.get(j + 1).is_some_and(|arg| is_orca_hook_path(arg));
        }
        if w == "--command" || w.starts_with("--command=") {
            return false;
        }
        if matches!(w, "--rcfile" | "--init-file") {
            j += 2;
            continue;
        }
        if w.starts_with("--") {
            j += 1;
            continue;
        }
        if let Some(flags) = w.strip_prefix('-') {
            if flags.contains('c') || flags.contains('s') {
                return false;
            }
            j += if flags.ends_with('o') || flags.ends_with('O') { 2 } else { 1 };
            continue;
        }
        if let Some(flags) = w.strip_prefix('+') {
            if !flags.is_empty() {
                j += if flags.ends_with('o') || flags.ends_with('O') { 2 } else { 1 };
                continue;
            }
        }
        return is_orca_hook_path(w);
    }
    false
}

/// Fast `comm` pre-filter for `attribute_stream` `Exec` events so non-hook tools (`git`, `cargo`, `jq`, ...) do not
/// pay an extra `/proc/<pid>/cmdline` read just to test `is_orca_agent_hook`.
fn maybe_orca_hook_comm(comm: &str) -> bool {
    matches!(comm, "sh" | "bash" | "dash" | "zsh" | "ash" | "ksh" | "env")
        || comm.ends_with("-hook.sh")
        || comm.starts_with("antigravity-tui")
}

/// True when `pid` or any ancestor of `pid` born in this slice (including its root) is in `hooks`.
fn under_hook(pid: u64, born: &BTreeMap<u64, u64>, hooks: &std::collections::BTreeSet<u64>) -> bool {
    if hooks.is_empty() {
        return false;
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut cur = pid;
    loop {
        if hooks.contains(&cur) {
            return true;
        }
        let Some(&parent) = born.get(&cur) else { return false };
        if !seen.insert(cur) {
            return false;
        }
        cur = parent;
    }
}

#[derive(Default)]
struct SpawnRow {
    n: u64,
    seat_n: u64,
    kids: BTreeMap<String, (u64, Option<String>)>,
}

/// One seat cgroup's births read in a slice: spawner -> its row, each process birth's parent (pid -> ppid) that
/// `seat_spawners` rolls short-lived spawners up through, and Orca agent-hook pids excluded from seat/parent counts.
#[derive(Default)]
struct SeatBirths {
    by: BTreeMap<u64, SpawnRow>,
    born: BTreeMap<u64, u64>,
    hooks: std::collections::BTreeSet<u64>,
    hook_n: u64,
}

fn count_spawned(proc: &Path, pid: u64, seat: &mut SeatBirths) {
    let Some((comm, tgid, ppid)) = status(proc, pid) else { return };
    if tgid == pid {
        seat.born.insert(pid, ppid);
        let pid_argv = seat_argv(proc, pid);
        if is_orca_agent_hook(pid_argv.as_deref()) {
            seat.hooks.insert(pid);
            seat.hook_n += 1;
            return;
        }
        let row = seat.by.entry(ppid).or_default();
        row.n += 1;
        row.seat_n += 1;
        let kid = row.kids.entry(comm).or_default();
        kid.0 += 1;
        if kid.1.is_none() {
            kid.1 = pid_argv;
        }
        return;
    }
    if seat.hooks.contains(&tgid) || is_orca_agent_hook(seat_argv(proc, tgid).as_deref()) {
        seat.hooks.insert(tgid);
        seat.hook_n += 1;
        return;
    }
    let row = seat.by.entry(tgid).or_default();
    row.n += 1;
    let kid = row.kids.entry(format!("thread {comm}")).or_default();
    kid.0 += 1;
}

fn root(pid: u64, born: &BTreeMap<u64, u64>) -> u64 {
    let mut seen = std::collections::BTreeSet::new();
    let mut pid = pid;
    while let Some(&parent) = born.get(&pid) {
        if !seen.insert(pid) {
            break;
        }
        pid = parent;
    }
    pid
}

fn seat_spawners(proc: &Path, mut seat: SeatBirths, total_n: u64) -> Vec<SeatUnit> {
    for &spawner in seat.by.keys() {
        if !seat.born.contains_key(&spawner) && is_orca_agent_hook(seat_argv(proc, spawner).as_deref()) {
            seat.hooks.insert(spawner);
        }
    }
    let mut rolled: BTreeMap<u64, SpawnRow> = BTreeMap::new();
    let mut excluded = seat.hook_n;
    for (spawner, row) in seat.by {
        if under_hook(spawner, &seat.born, &seat.hooks) {
            excluded += row.n;
            continue;
        }
        let into = rolled.entry(root(spawner, &seat.born)).or_default();
        into.n += row.n;
        for (kind, (count, sample)) in row.kids {
            let kid = into.kids.entry(kind).or_default();
            kid.0 += count;
            if kid.1.is_none() {
                kid.1 = sample;
            }
        }
    }
    let n = total_n.saturating_sub(excluded);
    let mut out: Vec<SeatUnit> = rolled
        .into_iter()
        .map(|(spawner, row)| {
            let (kind, (kid_n, kid_argv)) = row
                .kids
                .into_iter()
                .max_by(|a, b| a.1 .0.cmp(&b.1 .0).then_with(|| a.0.cmp(&b.0)))
                .expect("a spawner has a child kind");
            SeatUnit {
                n,
                spawner,
                spawner_n: row.n,
                spawner_argv: seat_argv(proc, spawner),
                spawner_start: task(proc, spawner).map(|(ticks, _)| ticks),
                kid: kind,
                kid_n,
                kid_argv,
                vendor: vendor_now(proc, spawner),
            }
        })
        .collect();
    out.sort_by(|a, b| b.spawner_n.cmp(&a.spawner_n).then_with(|| a.spawner.cmp(&b.spawner)));
    out
}

pub fn unit_rate(got: &SliceRead, unit: &str) -> f64 {
    let Some(row) = got.units.get(unit) else { return 0.0 };
    if got.span_s <= 0.0 {
        return 0.0;
    }
    let scale = match got.source {
        Source::Stream { forks, lost: 0 } if got.cut && forks > 0 && got.births > forks => got.births as f64 / forks as f64,
        Source::Stream { .. } => 1.0,
        Source::Sampler { .. } => {
            let opened = got.read + got.exited + got.skipped;
            if opened > 0 { (opened + got.unread) as f64 / opened as f64 } else { 1.0 }
        }
    };
    row.n as f64 * scale / got.span_s
}

pub fn fold(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

pub fn seat_of(
    unit: &str,
    names: &std::collections::BTreeSet<String>,
    panes: Option<&PaneCensus>,
    global: Option<&Path>,
) -> Option<String> {
    if unit.starts_with(PANE_SCOPE) {
        return pane_seat(unit, panes, global);
    }
    if !(unit.starts_with("agents-") && unit.ends_with(".slice")) {
        return None;
    }
    let stem = unit.strip_suffix(".slice").unwrap_or(unit);
    let stem = stem
        .strip_prefix("agents-lsp-")
        .or_else(|| stem.strip_prefix("agents-"))
        .unwrap_or(stem);
    let mut hits = names.iter().filter(|name| fold(name) == stem);
    match (hits.next(), hits.next()) {
        (Some(one), None) => Some(one.clone()),
        _ => None,
    }
}

/// Where the front records the seats a place belongs to (go/client/cmd/fleet/seatplace.go `seatPlaces`): a seat's own
/// shell, proving with its own key, writes one empty file `<global>/.state/seat-places/<place>/<seat>`, its place being
/// its cgroup leaf, so a pane scope's place is the scope itself.
pub const SEAT_PLACES: &str = ".state/seat-places";

/// A pane scope's seats as duty 2's census sees them: {scope: every seat whose live processes sit in it}.
pub type PaneCensus = BTreeMap<String, std::collections::BTreeSet<String>>;

/// The seat a pane scope is, or None (UNKNOWN), the one resolver every pane-scope owner reading goes through. The
/// census first: the one seat whose live processes sit in the scope; two seats there name neither. A scope the
/// census sees nobody in is the one seat its place records (`place_seat`).
pub fn pane_seat(unit: &str, census: Option<&PaneCensus>, global: Option<&Path>) -> Option<String> {
    if let Some(seats) = census.and_then(|c| c.get(unit)).filter(|s| !s.is_empty()) {
        let mut it = seats.iter();
        return match (it.next(), it.next()) {
            (Some(one), None) => Some(one.clone()),
            _ => None,
        };
    }
    place_seat(global?, unit)
}

/// The one seat `<global>/.state/seat-places/<place>` records that still has its own key file (`<global>/keys/<seat>.json`),
/// or None: the rule of seatplace.go `placeSeats`/`placeKey`. A place two such seats recorded names neither; a seat whose
/// key is gone no longer counts. One directory read, the place's own; the list of places is never walked.
pub fn place_seat(global: &Path, place: &str) -> Option<String> {
    if place.is_empty() || place.contains('/') || place == "." || place == ".." {
        return None;
    }
    let entries = std::fs::read_dir(global.join(SEAT_PLACES).join(place)).ok()?;
    let mut seats = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|seat| own_key(global, seat));
    match (seats.next(), seats.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    }
}

/// seatplace.go `ownKey`: a seat name (`[A-Za-z0-9._-]{1,64}`) whose `<global>/keys/<seat>.json` is a regular file.
fn own_key(global: &Path, seat: &str) -> bool {
    let named = (1..=64).contains(&seat.len())
        && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    named && std::fs::metadata(global.join("keys").join(format!("{seat}.json"))).is_ok_and(|m| m.is_file())
}

/// On a tick whose per-parent slice was throttled inside `PARENT_CENSUS_INTERVAL_S` while hub births remained at or
/// over `parent_bar_per_s`, active parent-bar runs within `gap_s` are carried unchanged (without advancing `seen`) so
/// intermediate skipped ticks do not reset the 60 s / 180 s timers.
pub fn seat_runs(
    b: &mut Births,
    before: Option<&Births>,
    s: &BirthsSettings,
    seat_of: Option<&SeatOf>,
    mains: Option<&Mains>,
) {
    let at = b.at;
    let prior = before.map(|p| p.seats.clone()).unwrap_or_default();
    let mut out = BTreeMap::new();
    let min_pbar = min_parent_bar(s);
    if let Some(Slice::Read(got)) = &b.from {
        for (unit, top_row) in &got.units {
            let rate = unit_rate(got, unit);
            let seat_over = s.seat_bar_per_s > 0.0 && rate >= s.seat_bar_per_s;
            let candidates: &[SeatUnit] = got
                .unit_spawners
                .get(unit)
                .filter(|v| !v.is_empty())
                .map_or(std::slice::from_ref(top_row), Vec::as_slice);
            let any_parent_candidate = min_pbar.is_some_and(|bar| {
                candidates.iter().any(|c| {
                    c.spawner_start.is_some()
                        && rate * c.spawner_n as f64 / c.n.max(1) as f64 >= bar
                })
            });
            if !seat_over && !any_parent_candidate {
                continue;
            }
            let run = prior.get(unit).filter(|r| 0.0 < at - r.seen && at - r.seen <= s.gap_s);
            let seat = run.map_or_else(|| seat_of.and_then(|f| f(unit)), |r| r.seat.clone());
            let seat_mains: std::collections::BTreeSet<u64> = if any_parent_candidate {
                seat.as_deref().and_then(|name| mains.map(|m| m(name))).unwrap_or_default()
            } else {
                std::collections::BTreeSet::new()
            };
            let parent_row = min_pbar.and_then(|bar| {
                candidates.iter().find(|c| {
                    c.spawner_start.is_some()
                        && !seat_mains.contains(&c.spawner)
                        && !is_orca_agent_hook(c.spawner_argv.as_deref())
                        && rate * c.spawner_n as f64 / c.n.max(1) as f64 >= bar
                })
            });
            let parent_over = parent_row.is_some();
            if !seat_over && !parent_over {
                continue;
            }
            let row = if seat_over {
                if seat_mains.contains(&top_row.spawner) {
                    parent_row.unwrap_or(top_row)
                } else {
                    top_row
                }
            } else {
                parent_row.expect("parent_over implies parent_row")
            };
            let prior_onset = |spawner: u64, start: u64| -> (Option<f64>, Option<f64>, Option<f64>) {
                if let Some(r) = run {
                    if let Some(found) = r.spawner_onsets.iter().find(|o| o.spawner == spawner && o.spawner_start == start) {
                        return (found.spawner_since, found.parent_since, found.parent_short_since);
                    }
                    if (r.read.spawner, r.read.spawner_start) == (spawner, Some(start)) {
                        return (r.spawner_since, r.parent_since, r.parent_short_since);
                    }
                }
                (None, None, None)
            };
            let onsets_for = |c: &SeatUnit| -> (Option<f64>, Option<f64>, Option<f64>) {
                let Some(start) = c.spawner_start else { return (None, None, None) };
                let c_rate = rate * c.spawner_n as f64 / c.n.max(1) as f64;
                let (prev_sp, prev_p, prev_ps) = prior_onset(c.spawner, start);
                let sp_s = if seat_over && c_rate >= s.seat_bar_per_s {
                    prev_sp.or(Some(at))
                } else {
                    None
                };
                let non_main_non_hook = !seat_mains.contains(&c.spawner) && !is_orca_agent_hook(c.spawner_argv.as_deref());
                let p_s = if s.parent_bar_per_s > 0.0 && non_main_non_hook && c_rate >= s.parent_bar_per_s {
                    prev_p.or(Some(at))
                } else {
                    None
                };
                let ps_s = if s.parent_short_bar_per_s > 0.0 && non_main_non_hook && c_rate >= s.parent_short_bar_per_s {
                    prev_ps.or(Some(at))
                } else {
                    None
                };
                (sp_s, p_s, ps_s)
            };
            let mut spawner_onsets = Vec::new();
            for c in candidates {
                if spawner_onsets.len() >= 32 {
                    break;
                }
                let Some(start) = c.spawner_start else { continue };
                let (sp_s, p_s, ps_s) = onsets_for(c);
                if sp_s.is_some() || p_s.is_some() || ps_s.is_some() {
                    spawner_onsets.push(SpawnerOnset {
                        spawner: c.spawner,
                        spawner_start: start,
                        spawner_since: sp_s,
                        parent_since: p_s,
                        parent_short_since: ps_s,
                    });
                }
            }
            let (spawner_since, parent_since, parent_short_since) = onsets_for(row);
            let since = if seat_over {
                run.map_or(at, |r| r.since)
            } else {
                parent_since.or(parent_short_since).unwrap_or(at)
            };
            let now = SeatRun {
                unit: unit.clone(),
                since,
                seen: at,
                rate,
                seat,
                span_s: got.span_s,
                spawner_since,
                parent_since,
                parent_short_since,
                spawner_onsets,
                read: row.clone(),
            };
            out.insert(unit.clone(), now);
        }
    } else if b.from.is_none()
        && min_pbar.is_some_and(|bar| b.rates.as_ref().and_then(|r| r.last).is_some_and(|v| v >= bar))
        && b.last_slice_at.is_some_and(|prev| at >= prev && at - prev < PARENT_CENSUS_INTERVAL_S)
    {
        for (unit, run) in prior {
            if run.is_parent_bar(s) && 0.0 < at - run.seen && at - run.seen <= s.gap_s {
                out.insert(unit, run);
            }
        }
    }
    b.seats = out;
}

fn seat_line(s: &BirthsSettings, b: &Births) -> String {
    let mut due: Vec<&SeatRun> = b
        .seats
        .values()
        .filter(|r| r.seen - r.since >= s.seat_window_s || r.parent_short_due(s))
        .collect();
    due.sort_by(|a, b| {
        b.rate
            .total_cmp(&a.rate)
            .then_with(|| b.spawner_rate().total_cmp(&a.spawner_rate()))
            .then_with(|| a.unit.cmp(&b.unit))
    });
    let mut out = String::new();
    for r in due {
        if r.is_parent_bar(s) {
            let (held, tag) = if r.parent_short_due(s) && r.parent_held().is_none_or(|h| h < s.seat_window_s) {
                (r.parent_short_held().unwrap_or(r.seen - r.since), "parent short bar")
            } else {
                (r.parent_held().unwrap_or(r.seen - r.since), "parent bar")
            };
            out.push_str(&format!(
                "; {tag}: {} ({}) pid {} {:.0}/s for {}s",
                r.seat.as_deref().unwrap_or("UNKNOWN"),
                r.unit,
                r.read.spawner,
                r.spawner_rate(),
                held as i64
            ));
        } else {
            out.push_str(&format!(
                "; seat bar: {} ({}) {:.0}/s for {}s",
                r.seat.as_deref().unwrap_or("UNKNOWN"),
                r.unit,
                r.rate,
                (r.seen - r.since) as i64
            ));
        }
    }
    out
}

pub fn ask_text(s: &BirthsSettings, run: &SeatRun, stop_on: bool) -> String {
    let stop_s = s.seat_stop_s as i64;
    if run.is_parent_bar(s) {
        let short_tripped = run.parent_short_due(s) && run.parent_held().is_none_or(|h| h < s.seat_window_s);
        let (held, bar, label) = if short_tripped {
            (
                run.parent_short_held().unwrap_or(run.seen - run.since),
                s.parent_short_bar_per_s,
                "short parent bar",
            )
        } else {
            (
                run.parent_held().unwrap_or(run.seen - run.since),
                s.parent_bar_per_s,
                "parent bar",
            )
        };
        let nxt = if stop_on {
            format!(
                "Past {stop_s}s over the bar the hub SIGSTOPs pid {} and its tree and tells you the SIGCONT.",
                run.read.spawner
            )
        } else {
            format!(
                "stack.hub.births_parent_stop is off (tell-only): nothing will be stopped; past {stop_s}s it logs would-stop."
            )
        };
        return format!(
            "@{} births {label}: pid {} `{}` in {} has spawned {:.0}/s itself ({label} {}, a lower bound; cgroup {:.0}/s) \
             for {}s; its top child `{}` x{} of {} it spawned in a {:.1}s slice. {} {nxt} Still over it in {} min, your project lead is told.",
            run.seat.as_deref().unwrap_or("UNKNOWN"),
            run.read.spawner,
            run.read.spawner_argv.as_deref().unwrap_or("argv unread"),
            run.unit,
            run.spawner_rate(),
            fmt_g(bar),
            run.rate,
            held as i64,
            run.read.kid_argv.as_deref().unwrap_or(&run.read.kid),
            run.read.kid_n,
            run.read.spawner_n,
            run.span_s,
            s.seat_cure,
            (s.seat_lead_s / 60.0) as i64,
        );
    }
    if let Some(program) = run.read.vendor.as_deref().filter(|_| run.spawner_held().is_some_and(|h| h >= s.seat_window_s))
    {
        return format!(
            "@{} births bar: the starts in your cgroup {} are `{}`'s own, {:.0}/s (bar {}, a lower bound) for {}s. \
             Nothing here is a command you chose to run, so none of it is asked of you. {nxt}",
            run.seat.as_deref().unwrap_or("UNKNOWN"),
            run.unit,
            program,
            run.rate,
            fmt_g(s.seat_bar_per_s),
            (run.seen - run.since) as i64,
            nxt = match stop_on {
                true => format!(
                    "Past {stop_s}s over the bar the hub SIGSTOPs pid {} (`{}`) and its tree, and tells you the SIGCONT.",
                    run.read.spawner,
                    run.read.spawner_argv.as_deref().unwrap_or("argv unread")
                ),
                false => "stack.hub.births_seat_stop is off: nothing will be stopped.".to_owned(),
            },
        );
    }
    let held = run.spawner_held().filter(|held| *held >= s.seat_window_s);
    let from = match held {
        Some(held) => format!(
            "Spawner pid {}: `{}`, {:.0}/s itself for {}s; its top child `{}` x{} of {} it spawned in a {:.1}s slice.",
            run.read.spawner,
            run.read.spawner_argv.as_deref().unwrap_or("argv unread"),
            run.spawner_rate(),
            held as i64,
            run.read.kid_argv.as_deref().unwrap_or(&run.read.kid),
            run.read.kid_n,
            run.read.spawner_n,
            run.span_s,
        ),
        None => format!(
            "No one process held the bar itself for {}s, so none is named: count all your calls.",
            s.seat_window_s as i64
        ),
    };
    let nxt = match held {
        _ if !stop_on => "stack.hub.births_seat_stop is off: nothing will be stopped.".to_owned(),
        Some(_) => format!(
            "Past {stop_s}s over the bar the hub SIGSTOPs pid {} and its tree and tells you the SIGCONT.",
            run.read.spawner
        ),
        None => format!("Nothing is stopped unless one process holds the bar itself for {stop_s}s."),
    };
    format!(
        "@{} births bar: your cgroup {} has spawned {:.0}/s (bar {}, a lower bound) for {}s. {from} {} {nxt} Still over it in \
         {} min, your project lead is told.",
        run.seat.as_deref().unwrap_or("UNKNOWN"),
        run.unit,
        run.rate,
        fmt_g(s.seat_bar_per_s),
        (run.seen - run.since) as i64,
        s.seat_cure,
        (s.seat_lead_s / 60.0) as i64,
    )
}

/// The base name of a path: the part after its last `/`.
fn base_name(w: &str) -> &str {
    w.rsplit('/').next().unwrap_or(w)
}

/// The names a process's identity gives, shared by `spared` and `vendor_word`: its comm, its argv[0]'s base name, and
/// the program names its executable gives (`program`).
fn identity_names(comm: Option<&str>, line: Option<&str>, exe: Option<&str>) -> Vec<String> {
    let words: Vec<&str> = line.unwrap_or("").split_whitespace().collect();
    let mut names = vec![comm.unwrap_or("").to_owned(), words.first().map(|w| base_name(w).to_owned()).unwrap_or_default()];
    names.extend(exe.into_iter().flat_map(program).map(str::to_owned));
    names
}

/// The stack.hub.births_seat_spare glob a process matches by what it runs: its comm, its argv[0]'s base name, or the module of a `-m <module>` (`python3.14 -m fleetd`), or the base name of its first non-flag argument (an interpreter's script: `python3.14 -I.../bin/fabd`).
pub fn spared(s: &BirthsSettings, comm: Option<&str>, line: Option<&str>, exe: Option<&str>) -> Option<String> {
    let words: Vec<&str> = line.unwrap_or("").split_whitespace().collect();
    // comm, argv[0] base and the executable's programs (identity_names), plus the `-m` module and the base of the first
    // non-flag argument (an interpreter's script). Order does not matter: the glob match is an `any` over the names.
    let mut names = identity_names(comm, line, exe);
    names.extend(words.windows(2).find(|w| w[0] == "-m").map(|w| w[1].to_owned()));
    names.extend(words.iter().skip(1).find(|w| !w.starts_with('-')).map(|w| base_name(w).to_owned()));
    s.seat_spare.iter().find(|glob| names.iter().any(|what| !what.is_empty() && fnmatch_case(what, glob))).cloned()
}

/// The names an executable's path gives its program: its base name, and the CLI whose release it is when it is
/// installed as `<cli>/versions/<release>`.
fn program(exe: &str) -> Vec<&str> {
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    let mut parts = exe.rsplit('/');
    let base = parts.next().unwrap_or(exe);
    let cli = parts.next().filter(|dir| *dir == "versions").and_then(|_| parts.next());
    std::iter::once(base).chain(cli).collect()
}

const VENDOR_WORDS: [&str; 9] = ["devin", "agy", "claude", "claude.exe", "codex", "opencode", "opencode2", "gemini", "cursor"];

fn vendor_word(comm: Option<&str>, line: Option<&str>, exe: Option<&str>) -> Option<String> {
    identity_names(comm, line, exe)
        .into_iter()
        .find(|what| !what.is_empty() && VENDOR_WORDS.contains(&what.as_str()))
}

fn vendor_now(proc: &Path, pid: u64) -> Option<String> {
    let exe = std::fs::read_link(proc.join(pid.to_string()).join("exe")).ok();
    let exe_str = exe.as_deref().and_then(Path::to_str);
    vendor_word(comm(proc, pid).as_deref(), seat_argv(proc, pid).as_deref(), exe_str)
}

/// The spare glob the live process `pid` matches (`spared`), its comm, argv and executable read now.
fn spared_now(s: &BirthsSettings, proc: &Path, pid: u64) -> Option<String> {
    let exe = std::fs::read_link(proc.join(pid.to_string()).join("exe")).ok();
    spared(s, comm(proc, pid).as_deref(), seat_argv(proc, pid).as_deref(), exe.as_deref().and_then(Path::to_str))
}

fn comm(proc: &Path, pid: u64) -> Option<String> {
    let raw = read(&proc.join(pid.to_string()).join("stat"), TASK_MAX)?;
    let inner = raw.split_once('(')?.1.rsplit_once(')')?.0;
    Some(inner.to_owned())
}

fn children(proc: &Path, pid: u64) -> Vec<u64> {
    let mut out = Vec::new();
    let Ok(tids) = std::fs::read_dir(proc.join(pid.to_string()).join("task")) else { return out };
    for tid in tids.flatten() {
        if let Some(text) = read(&tid.path().join("children"), TASK_MAX) {
            out.extend(text.split_whitespace().filter_map(|x| x.parse::<u64>().ok()));
        }
    }
    out
}

/// Add one reading's child kinds to a sum of them.
pub fn add_kinds(sum: &mut Kinds, read: &Kinds) {
    for (kind, (n, argv)) in read {
        let row = sum.entry(kind.clone()).or_default();
        row.0 += n;
        if row.1.is_none() {
            row.1.clone_from(argv);
        }
    }
}

/// The kinds started most, as one argv of each (its kind when none was read) and its count.
pub fn top_kinds(kinds: &Kinds, top: usize) -> Vec<(String, u64)> {
    let mut rows: Vec<(&String, &(u64, Option<String>))> = kinds.iter().collect();
    rows.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0.cmp(b.0)));
    rows.into_iter()
        .take(top)
        .map(|(kind, (n, argv))| (argv.as_ref().unwrap_or(kind).chars().take(ARGV_MAX).collect(), *n))
        .collect()
}

/// What the lead is told when a seat's ask went unanswered: the seat, its rate and what its cgroup started most since.
pub fn lead_text(s: &BirthsSettings, run: &SeatRun, lead: &str, asked: f64, looks: u64, commands: &[(String, u64)]) -> String {
    let named: Vec<String> = commands.iter().map(|(what, n)| format!("`{what}` x{n}")).collect();
    let (rate, bar) = if run.is_parent_bar(s) {
        let bar = if run.parent_short_due(s) && run.parent_since.is_none() {
            s.parent_short_bar_per_s
        } else {
            s.parent_bar_per_s
        };
        (run.spawner_rate(), bar)
    } else {
        (run.rate, s.seat_bar_per_s)
    };
    format!(
        "@{lead} births bar: {} ({}) was asked {} min ago to batch its process starts and still spawns {:.0}/s (bar {}, a \
         lower bound). What it started most, over {looks} slice(s) of {:.1}s since the ask: {}. Take it up with that seat: \
         {}. This ask is reported once.",
        run.seat.as_deref().unwrap_or("UNKNOWN"),
        run.unit,
        ((run.seen - asked) / 60.0) as i64,
        rate,
        fmt_g(bar),
        run.span_s,
        if named.is_empty() { "unread".to_owned() } else { named.join(", ") },
        s.seat_cure,
    )
}

/// Resolve the processes `stop_tree` would SIGSTOP for `run`: Ok(pids) or Err(why not). Shared by `stop_tree` and
/// tell-only `would_stop_tree` so dry-run counts obey the exact same identity, cgroup, seat-main and spare checks.
fn stop_targets(
    s: &BirthsSettings,
    run: &SeatRun,
    proc: &Path,
    mains: Option<&Mains>,
    me: u64,
    require_parent_stop_on: bool,
) -> Result<Vec<u64>, String> {
    let pid = run.read.spawner;
    if pid <= 1 || pid == me || pid > i32::MAX as u64 {
        return Err(format!("pid {pid} is init or this resident"));
    }
    let seat_held = run.spawner_held().is_some_and(|held| held >= s.seat_stop_s);
    let parent_held =
        (!require_parent_stop_on || s.parent_stop) && run.parent_held().is_some_and(|held| held >= s.seat_stop_s);
    if !seat_held && !parent_held {
        return Err(format!("pid {pid} did not hold the bar itself for {}s", s.seat_stop_s as i64));
    }
    let seat_mains: std::collections::BTreeSet<u64> =
        run.seat.as_deref().and_then(|seat| mains.map(|m| m(seat))).unwrap_or_default();
    if seat_mains.contains(&pid) {
        return Err(format!("pid {pid} is the seat's own main process"));
    }
    if run.read.spawner_start.is_none() || task(proc, pid).map(|(ticks, _)| ticks) != run.read.spawner_start {
        return Err(format!("pid {pid} is gone or reused since the slice read it"));
    }
    if cgroup(proc, pid).as_deref() != Some(run.unit.as_str()) {
        return Err(format!("pid {pid} has left {}", run.unit));
    }
    if is_orca_agent_hook(seat_argv(proc, pid).as_deref()) {
        return Err(format!("pid {pid} is an Orca agent hook"));
    }
    if let Some(glob) = spared_now(s, proc, pid) {
        return Err(format!("pid {pid} matches stack.hub.births_seat_spare '{glob}'"));
    }
    let mut order = vec![pid];
    let mut seen = std::collections::BTreeSet::from([pid]);
    let mut i = 0;
    while i < order.len() {
        for kid in children(proc, order[i]) {
            if seen.insert(kid) {
                order.push(kid);
            }
        }
        i += 1;
    }
    Ok(order
        .into_iter()
        .filter(|&p| {
            p == pid
                || !(p <= 1
                    || p == me
                    || p > i32::MAX as u64
                    || cgroup(proc, p).as_deref() != Some(run.unit.as_str())
                    || is_orca_agent_hook(seat_argv(proc, p).as_deref())
                    || spared_now(s, proc, p).is_some()
                    || seat_mains.contains(&p))
        })
        .collect())
}

/// SIGSTOP a seat's spawner and its descendants: (stopped pids, None), or ([], why not). The spawner must have held the
/// bar itself for the stop line (`spawner_held` for the seat bar, or `parent_held` with `parent_stop` on), never only
/// its cgroup. It is re-read first: its start time must be the slice's (no reused pid), it must still sit in the run's
/// cgroup, it must not be the seat's own main process (`mains`), and neither it nor this process may be spared; a
/// descendant that is spared, has left the cgroup or is a seat main is skipped.
pub fn stop_tree(
    s: &BirthsSettings,
    run: &SeatRun,
    proc: &Path,
    kill: Option<&Kill>,
    mains: Option<&Mains>,
    me: u64,
) -> (Vec<u64>, Option<String>) {
    let Some(kill) = kill else {
        return (Vec::new(), Some("no signaller is bound (only the live resident binds one)".into()));
    };
    let targets = match stop_targets(s, run, proc, mains, me, true) {
        Ok(targets) => targets,
        Err(why) => return (Vec::new(), Some(why)),
    };
    let pid = run.read.spawner;
    let mut stopped = Vec::new();
    for p in targets {
        match kill(p as u32, SIGSTOP) {
            Ok(()) => stopped.push(p),
            Err(e) => {
                if p == pid {
                    return (Vec::new(), Some(format!("SIGSTOP pid {pid}: {e}")));
                }
            }
        }
    }
    (stopped, None)
}

/// Tell-only dry-run of `stop_tree` for `stack.hub.births_parent_stop = false`: checks the same identity, cgroup,
/// seat-main and `stack.hub.births_seat_spare` guards without sending SIGSTOP.
pub fn would_stop_tree(
    s: &BirthsSettings,
    run: &SeatRun,
    proc: &Path,
    mains: Option<&Mains>,
    me: u64,
) -> (Vec<u64>, Option<String>) {
    match stop_targets(s, run, proc, mains, me, false) {
        Ok(targets) => (targets, None),
        Err(why) => (Vec::new(), Some(why)),
    }
}

pub fn stop_text(s: &BirthsSettings, run: &SeatRun, stopped: &[u64], why: Option<&str>) -> String {
    let held_s = run.spawner_held().or_else(|| run.parent_held()).unwrap_or(0.0) as i64;
    let head = format!(
        "@{} births bar: {} ran {:.0}/s for {}s, its spawner {:.0}/s itself for {}s, past the {}s stop line.",
        run.seat.as_deref().unwrap_or("UNKNOWN"),
        run.unit,
        run.rate,
        (run.seen - run.since) as i64,
        run.spawner_rate(),
        held_s,
        s.seat_stop_s as i64
    );
    let argv = run.read.spawner_argv.as_deref().unwrap_or("argv unread");
    match why {
        Some(why) => format!("{head} Spawner pid {} `{argv}` was not stopped: {why}. Stop it yourself and batch it.", run.read.spawner),
        None => format!(
            "{head} Stopped (SIGSTOP) spawner pid {} `{argv}` and {} descendant(s). Resume, after you batch it: kill -CONT {}",
            run.read.spawner,
            stopped.len().saturating_sub(1),
            stopped.iter().map(u64::to_string).collect::<Vec<_>>().join(" ")
        ),
    }
}

/// What the seat is told in tell-only mode (`stack.hub.births_parent_stop = false`) when a single parent reaches the
/// stop line: names the pids that would have been SIGSTOPped (or why spared) without sending SIGSTOP.
pub fn would_stop_text(s: &BirthsSettings, run: &SeatRun, would: &[u64], why: Option<&str>) -> String {
    let held_s = run.parent_held().or_else(|| run.spawner_held()).unwrap_or(0.0) as i64;
    let argv = run.read.spawner_argv.as_deref().unwrap_or("argv unread");
    let head = format!(
        "@{} births parent bar (tell-only): {} ran {:.0}/s, spawner pid {} `{argv}` ran {:.0}/s itself (parent bar {}) for {}s, past the {}s stop line.",
        run.seat.as_deref().unwrap_or("UNKNOWN"),
        run.unit,
        run.rate,
        run.read.spawner,
        run.spawner_rate(),
        fmt_g(s.parent_bar_per_s),
        held_s,
        s.seat_stop_s as i64
    );
    match why {
        Some(why) => format!("{head} Would not have stopped: {why}. Nothing was stopped (stack.hub.births_parent_stop is off)."),
        None => format!(
            "{head} Would have stopped (SIGSTOP) pid {} and {} descendant(s) ({}). Nothing was stopped (stack.hub.births_parent_stop is off). {}",
            run.read.spawner,
            would.len().saturating_sub(1),
            would.iter().map(u64::to_string).collect::<Vec<_>>().join(" "),
            s.seat_cure,
        ),
    }
}

/// The fork stream a slice reads: the live connector (fleetd-infra `ForkStream`) or a recorded one in a test.
pub trait ForkEvents {
    /// Every event queued since the last call, appended to `out`, never waiting; Ok(how many receives overran).
    fn drain(&mut self, out: &mut Vec<ProcEvent>) -> Result<u64, String>;
}

#[cfg(target_os = "linux")]
impl ForkEvents for fleetd_infra::proc_events::ForkStream {
    fn drain(&mut self, out: &mut Vec<ProcEvent>) -> Result<u64, String> {
        fleetd_infra::proc_events::ForkStream::drain(self, out).map_err(|e| e.to_string())
    }
}

/// How long the stream slice sleeps between two drains: the kernel queues the events meanwhile, so one wakeup reads a batch.
const STREAM_TICK: Duration = Duration::from_millis(20);
#[cfg(target_os = "linux")]
const STREAM_RCVBUF: usize = 4 << 20;

/// Whether `proc` is this host's own /proc: only there do the stream's pids name the tasks a /proc read finds.
fn host_proc(proc: &Path) -> bool {
    std::fs::canonicalize(proc).is_ok_and(|p| p == Path::new("/proc"))
}

pub fn attribute(s: &BirthsSettings, proc: &Path, clock: &mut dyn SliceClock) -> Slice {
    if s.slice_s <= 0.0 {
        return Slice::Unread { why: "stack.hub.births_slice_s is 0: no slice taken".into(), cpu_ms: None };
    }
    if !host_proc(proc) {
        return sample_ids(s, proc, clock, None);
    }
    #[cfg(target_os = "linux")]
    return {
        // The connector names tasks by host PID, which names the wrong task under a sandbox's /proc.
        if let Err(why) = require_initial_pid_namespace(std::fs::read_link(proc.join("self/ns/pid"))) {
            return Slice::Unread { why, cpu_ms: None };
        }
        match fleetd_infra::proc_events::ForkStream::open(STREAM_RCVBUF) {
            Ok(mut stream) => attribute_stream(s, proc, clock, &mut stream),
            Err(e) => sample_ids(s, proc, clock, Some(format!("the kernel's fork stream did not open: {e}"))),
        }
    };
    #[cfg(not(target_os = "linux"))]
    return sample_ids(s, proc, clock, Some("no fork stream off Linux".into()));
}

/// The initial pid namespace's inode (the kernel's PROC_PID_INIT_INO), the namespace the fork stream's pids are in.
#[cfg(target_os = "linux")]
const INIT_PID_NS: &str = "pid:[4026531836]";

/// Only a positive `/proc/self/ns/pid` match establishes that connector PIDs may be used for attribution.
#[cfg(target_os = "linux")]
fn require_initial_pid_namespace(ns: std::io::Result<std::path::PathBuf>) -> Result<(), String> {
    match ns {
        Ok(ns) if ns.as_os_str() == INIT_PID_NS => Ok(()),
        Ok(ns) => Err(format!(
            "this process is in pid namespace {}: this /proc is not the host's pid namespace, so the fork stream's pids \
             would name the wrong tasks",
            ns.display()
        )),
        Err(e) => Err(format!("cannot verify the initial pid namespace: /proc/self/ns/pid did not read: {e}")),
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn the_native_stream_requires_a_positive_initial_pid_namespace() {
    assert!(require_initial_pid_namespace(Ok("pid:[4026531836]".into())).is_ok());
    assert!(require_initial_pid_namespace(Ok("pid:[4026531837]".into())).is_err());
    assert!(require_initial_pid_namespace(Ok("./pid:[4026531836]".into())).is_err());
    assert!(require_initial_pid_namespace(Err(std::io::ErrorKind::PermissionDenied.into())).is_err());
}

/// One root spawner as the slice read it at its first fork.
struct Who {
    unit: Option<String>,
    argv: Option<String>,
    start: Option<u64>,
    reaped: Option<u64>,
    vendor: Option<String>,
}

/// Split per-unit ranked spawner lists into `(units, unit_spawners)` with `units[u] = unit_spawners[u][0]`.
fn split_unit_spawners(
    ranked: impl IntoIterator<Item = (String, Vec<SeatUnit>)>,
) -> (BTreeMap<String, SeatUnit>, BTreeMap<String, Vec<SeatUnit>>) {
    let mut units = BTreeMap::new();
    let mut unit_spawners = BTreeMap::new();
    for (unit, list) in ranked {
        if let Some(top) = list.first() {
            units.insert(unit.clone(), top.clone());
            unit_spawners.insert(unit, list);
        }
    }
    (units, unit_spawners)
}

pub fn attribute_stream(s: &BirthsSettings, proc: &Path, clock: &mut dyn SliceClock, events: &mut dyn ForkEvents) -> Slice {
    let unread = |why: String, cpu_ms: Option<f64>| Slice::Unread { why, cpu_ms };
    if s.slice_s <= 0.0 {
        return unread("stack.hub.births_slice_s is 0: no slice taken".into(), None);
    }
    let Some(cpu0) = clock.cpu() else {
        return unread("the thread CPU clock does not read: a slice it cannot bound is not taken".into(), None);
    };
    let t0 = clock.wall();
    let Some(first) = counter(proc) else {
        return unread(format!("{}/stat processes unreadable", proc.display()), None);
    };
    // by: raw spawner tgid -> its row; born: a process born in the slice -> its parent's tgid; who: a spawner not born in
    // the slice, read at its first fork; names: tgid -> comm; pending: a process born in the slice -> its spawner, until
    // its exec names it; gone: processes born in the slice that exited in it.
    let mut by: BTreeMap<u64, SpawnRow> = BTreeMap::new();
    let mut born: BTreeMap<u64, u64> = BTreeMap::new();
    let mut who: BTreeMap<u64, Who> = BTreeMap::new();
    let mut names: BTreeMap<u64, String> = BTreeMap::new();
    let mut pending: BTreeMap<u64, u64> = BTreeMap::new();
    let mut gone: Vec<u64> = Vec::new();
    let mut orca_hooks: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    let mut hook_forks: BTreeMap<u64, u64> = BTreeMap::new();
    let mut hook_kids: BTreeMap<(u64, String), u64> = BTreeMap::new();
    let (mut forks, mut cut) = (0u64, false);
    let mut batch: Vec<ProcEvent> = Vec::new();
    let end = t0 + s.slice_s;
    loop {
        let last = clock.wall() >= end;
        batch.clear();
        match events.drain(&mut batch) {
            Ok(0) => {}
            Ok(n) => {
                return unread(
                    format!("the kernel's fork stream dropped events ({n} buffer overrun(s))"),
                    Some(spent(clock, cpu0)),
                );
            }
            Err(e) => return unread(format!("the kernel's fork stream broke: {e}"), Some(spent(clock, cpu0))),
        }
        for (i, ev) in batch.iter().enumerate() {
            if i % 32 == 0 && spent(clock, cpu0) >= s.slice_cpu_ms {
                cut = true;
                break;
            }
            match *ev {
                ProcEvent::Fork { parent_tgid, child_pid, child_tgid, .. } => {
                    forks += 1;
                    let (ptgid, cpid, ctgid) = (u64::from(parent_tgid), u64::from(child_pid), u64::from(child_tgid));
                    let thread = cpid != ctgid;
                    let spawner = if thread { ctgid } else { ptgid };
                    if !thread {
                        born.insert(cpid, ptgid);
                        pending.insert(cpid, ptgid);
                    }
                    if !born.contains_key(&spawner) && !who.contains_key(&spawner) {
                        let stat = task_row(proc, spawner);
                        let argv = seat_argv(proc, spawner);
                        let exe = std::fs::read_link(proc.join(spawner.to_string()).join("exe")).ok();
                        let exe_str = exe.as_deref().and_then(Path::to_str);
                        let vendor = vendor_word(stat.as_ref().map(|r| r.comm.as_str()), argv.as_deref(), exe_str);
                        who.insert(
                            spawner,
                            Who {
                                unit: cgroup(proc, spawner),
                                argv,
                                start: stat.as_ref().map(|r| r.start),
                                reaped: stat.map(|r| r.reaped),
                                vendor,
                            },
                        );
                    }
                    let row = by.entry(spawner).or_default();
                    row.n += 1;
                    if !thread {
                        row.seat_n += 1;
                    }
                    if thread {
                        let name = names.entry(ctgid).or_insert_with(|| comm(proc, ctgid).unwrap_or_else(|| "?".into()));
                        row.kids.entry(format!("thread {name}")).or_default().0 += 1;
                    }
                }
                ProcEvent::Exec { pid, tgid } => {
                    if let Some(spawner) = pending.remove(&u64::from(pid)) {
                        // Its new name, read now: a child gone in a millisecond keeps its parent and loses only its name.
                        let name = comm(proc, u64::from(tgid)).unwrap_or_else(|| "exited before its name was read".into());
                        names.insert(u64::from(tgid), name.clone());
                        let hook_argv = if maybe_orca_hook_comm(&name) {
                            seat_argv(proc, u64::from(pid))
                        } else {
                            None
                        };
                        let is_hook = is_orca_agent_hook(hook_argv.as_deref());
                        if is_hook {
                            orca_hooks.insert(u64::from(pid));
                            *hook_forks.entry(spawner).or_default() += 1;
                            *hook_kids.entry((spawner, name.clone())).or_default() += 1;
                        }
                        let kid = by.entry(spawner).or_default().kids.entry(name).or_default();
                        kid.0 += 1;
                        if is_hook {
                            if kid.1.is_none() {
                                kid.1 = hook_argv;
                            }
                        } else if kid.1.is_none() || is_orca_agent_hook(kid.1.as_deref()) {
                            kid.1 = hook_argv.or_else(|| seat_argv(proc, u64::from(pid)));
                        }
                    }
                }
                ProcEvent::Exit { pid, tgid, .. } => {
                    if pid == tgid && born.contains_key(&u64::from(pid)) {
                        gone.push(u64::from(pid));
                    }
                }
            }
        }
        if cut || last {
            break;
        }
        let left = (end - clock.wall()).max(0.0);
        clock.sleep(STREAM_TICK.min(fleetd_infra::time::safe_duration_secs(left)));
    }
    let span = clock.wall() - t0;
    let births = match slice_births(proc, first) {
        Ok(n) => n,
        Err(why) => return unread(why, Some(spent(clock, cpu0))),
    };
    if !cut && forks.saturating_mul(2) < births {
        // /proc/stat counts the host's births; the connector reports only to a listener in the host's pid namespace (and
        // a kernel before 6.6 drops a filtered subscribe): it cannot say where the host's came from.
        let why = format!(
            "the kernel's fork stream delivered {forks} forks while /proc/stat counted {births} births: this listener does \
             not see the host's forks"
        );
        return unread(why, Some(spent(clock, cpu0)));
    }
    for spawner in pending.values() {
        by.entry(*spawner).or_default().kids.entry("fork (no exec)".into()).or_default().0 += 1;
    }
    for (&pid, w) in &who {
        if is_orca_agent_hook(w.argv.as_deref()) {
            orca_hooks.insert(pid);
        }
    }
    let mut rolled: BTreeMap<u64, SpawnRow> = BTreeMap::new();
    let mut seat_rolled: BTreeMap<u64, SpawnRow> = BTreeMap::new();
    for (spawner, row) in by {
        let root_pid = root(spawner, &born);
        let into = rolled.entry(root_pid).or_default();
        into.n += row.n;
        for (kind, (count, sample)) in &row.kids {
            let kid = into.kids.entry(kind.clone()).or_default();
            kid.0 += count;
            if kid.1.is_none() {
                kid.1 = sample.clone();
            }
        }
        if under_hook(spawner, &born, &orca_hooks) {
            continue;
        }
        let seat_n = row.seat_n.saturating_sub(hook_forks.get(&spawner).copied().unwrap_or(0));
        if seat_n == 0 {
            continue;
        }
        let seat_into = seat_rolled.entry(root_pid).or_default();
        seat_into.n += seat_n;
        for (kind, (count, sample)) in row.kids {
            let rem = count.saturating_sub(hook_kids.get(&(spawner, kind.clone())).copied().unwrap_or(0));
            if rem == 0 {
                continue;
            }
            let kid = seat_into.kids.entry(kind).or_default();
            kid.0 += rem;
            if kid.1.is_none() {
                kid.1 = sample.filter(|a| !is_orca_agent_hook(Some(a.as_str())));
            }
        }
    }
    let mut short: BTreeMap<u64, u64> = BTreeMap::new();
    for pid in &gone {
        *short.entry(root(*pid, &born)).or_default() += 1;
    }
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut seat_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut owned = 0u64;
    let mut roots: Vec<Spawner> = Vec::new();
    let mut seat_rows: BTreeMap<String, BTreeMap<u64, &SpawnRow>> = BTreeMap::new();
    let mut kinds: BTreeMap<String, Kinds> = BTreeMap::new();
    let measure_cores = !cut && span > 0.0;
    let mut total_cores = measure_cores.then_some(0.0);
    for (pid, row) in &rolled {
        let Some((w, unit)) = who.get(pid).and_then(|w| w.unit.as_ref().map(|unit| (w, unit))) else {
            // No ancestor could be read: the births remain unowned and the CPU sum would be partial.
            total_cores = None;
            continue;
        };
        owned += row.n;
        *counts.entry(unit.clone()).or_default() += row.n;
        if seat_unit(unit) {
            if let Some(srow) = seat_rolled.get(pid) {
                *seat_counts.entry(unit.clone()).or_default() += srow.n;
                seat_rows.entry(unit.clone()).or_default().insert(*pid, srow);
                add_kinds(kinds.entry(unit.clone()).or_default(), &srow.kids);
            }
        }
        let child_cores = if measure_cores {
            task_row(proc, *pid).and_then(|t| {
                if w.start != Some(t.start) {
                    return None;
                }
                Some(t.reaped.checked_sub(w.reaped?)? as f64 / USER_HZ / span)
            })
        } else {
            None
        };
        total_cores = total_cores.zip(child_cores).map(|(total, child)| total + child);
        roots.push(Spawner {
            pid: *pid,
            unit: unit.clone(),
            argv: w.argv.clone(),
            n: row.n,
            short_lived: short.get(pid).copied().unwrap_or(0),
            child_cores: child_cores.unwrap_or_default(),
        });
    }
    if forks > 0 && owned == 0 && who.values().all(|w| w.unit.is_none()) {
        // Not one spawner it heard reads under this /proc: its pids are not this /proc's. A share of nothing is no
        // reading.
        let why = format!(
            "the kernel's fork stream delivered {forks} forks and not one spawner read under {}: its pids are not this /proc's",
            proc.display()
        );
        return unread(why, Some(spent(clock, cpu0)));
    }
    let (units, unit_spawners) = split_unit_spawners(seat_rows.into_iter().map(|(unit, rows)| {
        let n = seat_counts.get(&unit).copied().unwrap_or(0);
        let mut list: Vec<SeatUnit> = rows
            .into_iter()
            .map(|(spawner, row)| {
                let (kid, (kid_n, kid_argv)) = row
                    .kids
                    .iter()
                    .max_by(|a, b| a.1 .0.cmp(&b.1 .0).then_with(|| a.0.cmp(b.0)))
                    .map_or(("?".to_owned(), (0, None)), |(k, v)| (k.clone(), v.clone()));
                let w = who.get(&spawner);
                SeatUnit {
                    n,
                    spawner,
                    spawner_n: row.n,
                    spawner_argv: w.and_then(|w| w.argv.clone()),
                    spawner_start: w.and_then(|w| w.start),
                    kid,
                    kid_n,
                    kid_argv,
                    vendor: w.and_then(|w| w.vendor.clone()),
                }
            })
            .collect();
        list.sort_by(|a, b| b.spawner_n.cmp(&a.spawner_n).then_with(|| a.spawner.cmp(&b.spawner)));
        (unit, list)
    }));
    let mut ranked: Vec<(String, u64)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(s.top);
    // The top cgroup's most-forked child kind, over every root in it.
    let top_kid = ranked.first().and_then(|(unit, _)| {
        let mut kinds: BTreeMap<&str, (u64, Option<&String>)> = BTreeMap::new();
        for r in roots.iter().filter(|r| &r.unit == unit) {
            for (kind, (count, sample)) in &rolled[&r.pid].kids {
                let k = kinds.entry(kind.as_str()).or_default();
                k.0 += count;
                k.1 = k.1.or(sample.as_ref());
            }
        }
        kinds
            .into_iter()
            .max_by(|a, b| a.1 .0.cmp(&b.1 .0).then_with(|| b.0.cmp(a.0)))
            .map(|(kind, (count, sample))| TopKid { kind: kind.to_owned(), count, sample_argv: sample.cloned() })
    });
    let mut reapers: Vec<Spawner> = roots.iter().filter(|r| r.child_cores > 0.0).cloned().collect();
    reapers.sort_by(|a, b| b.child_cores.total_cmp(&a.child_cores).then_with(|| a.pid.cmp(&b.pid)));
    reapers.truncate(s.top);
    roots.sort_by(|a, b| b.n.cmp(&a.n).then_with(|| a.pid.cmp(&b.pid)));
    roots.truncate(s.top);
    Slice::Read(SliceRead {
        span_s: span,
        births,
        source: Source::Stream { forks, lost: 0 },
        read: owned,
        exited: forks.saturating_sub(owned),
        skipped: 0,
        unread: 0,
        cut,
        budget_ms: s.slice_cpu_ms,
        top: ranked,
        top_kid,
        cpu_ms: spent(clock, cpu0),
        units,
        unit_spawners,
        kinds,
        spawners: roots,
        reapers,
        short_lived_cores: total_cores,
        short_lived: gone.len() as u64,
    })
}

fn sample_ids(s: &BirthsSettings, proc: &Path, clock: &mut dyn SliceClock, fallback: Option<String>) -> Slice {
    let unread = |why: String, cpu_ms: Option<f64>| Slice::Unread { why, cpu_ms };
    if s.slice_s <= 0.0 {
        return unread("stack.hub.births_slice_s is 0: no slice taken".into(), None);
    }
    let Some(cpu0) = clock.cpu() else {
        return unread("the thread CPU clock does not read: a slice it cannot bound is not taken".into(), None);
    };
    let t0 = clock.wall();
    let first = counter(proc);
    let uptime = read(&proc.join("uptime"), 64).and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok());
    let last = number(&proc.join("sys/kernel/ns_last_pid"));
    let (Some(first), Some(uptime), Some(mut last)) = (first, uptime, last) else {
        let what = match (first, uptime) {
            (None, _) => "stat processes",
            (_, None) => "uptime",
            _ => "sys/kernel/ns_last_pid",
        };
        return unread(format!("{}/{what} unreadable", proc.display()), None);
    };
    // A start time is whole ticks; a task of this tick is still the slice's.
    let born = ((uptime * USER_HZ) as u64).saturating_sub(1);
    let pid_max = number(&proc.join("sys/kernel/pid_max")).unwrap_or(PID_MAX);
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut kids: BTreeMap<(String, String), (u64, Option<String>)> = BTreeMap::new();
    let mut spawned: BTreeMap<String, SeatBirths> = BTreeMap::new();
    let (mut read_n, mut exited, mut skipped, mut unread_n, mut cut, mut handed) = (0, 0, 0, 0, false, 0);
    loop {
        clock.sleep(fleetd_infra::time::safe_duration_secs(s.poll_ms / 1000.0));
        let Some(now) = number(&proc.join("sys/kernel/ns_last_pid")) else {
            return unread(format!("{}/sys/kernel/ns_last_pid stopped reading", proc.display()), None);
        };
        let (each, n) = ids(last, now, pid_max);
        handed += n;
        let mut seen = 0;
        for pid in each {
            if cut || spent(clock, cpu0) >= s.slice_cpu_ms {
                cut = true;
                break;
            }
            seen += 1;
            match task(proc, pid) {
                None => exited += 1,
                Some((start, _)) if start < born => skipped += 1, // occupied when the allocator passed it: an old task
                Some((_, comm)) => match cgroup(proc, pid) {
                    None => exited += 1,
                    Some(name) => {
                        if seat_unit(&name) {
                            count_spawned(proc, pid, spawned.entry(name.clone()).or_default());
                        }
                        let kid = kids.entry((name.clone(), comm)).or_default();
                        kid.0 += 1;
                        if kid.1.is_none() {
                            kid.1 = argv(proc, pid);
                        }
                        *counts.entry(name).or_default() += 1;
                        read_n += 1;
                    }
                },
            }
        }
        unread_n += n - seen;
        last = now;
        if cut || clock.wall() - t0 >= s.slice_s {
            break;
        }
    }
    let births = match slice_births(proc, first) {
        Ok(n) => n,
        Err(why) => return unread(why, Some(spent(clock, cpu0))),
    };
    if handed.saturating_mul(2) < births {
        // /proc/stat counts the host's births; ns_last_pid is this pid namespace's. A process in a namespace of its own
        // (a fab job, a container) sees the counter move and its own ids stand still: it cannot say where they came from.
        let why = format!(
            "ns_last_pid handed out {handed} ids while /proc/stat counted {births} births: this /proc is not the host's pid namespace"
        );
        return unread(why, Some(spent(clock, cpu0)));
    }
    let (units, unit_spawners) = split_unit_spawners(
        spawned
            .into_iter()
            .filter(|(_, seat)| !seat.by.is_empty())
            .map(|(unit, seat)| {
                let n = counts.get(&unit).copied().unwrap_or(0);
                (unit, seat_spawners(proc, seat, n))
            }),
    );
    let mut ranked: Vec<(String, u64)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(s.top);
    let top_kid = ranked.first().and_then(|(unit, _)| {
        kids.iter()
            .filter(|((u, _), _)| u == unit)
            .max_by(|((_, ka), (ca, _)), ((_, kb), (cb, _))| ca.cmp(cb).then_with(|| kb.cmp(ka)))
            .map(|((_, kind), (count, sample_argv))| TopKid { kind: kind.clone(), count: *count, sample_argv: sample_argv.clone() })
    });
    let mut kinds: BTreeMap<String, Kinds> = BTreeMap::new();
    for ((unit, kind), row) in kids.into_iter().filter(|((unit, _), _)| seat_unit(unit)) {
        kinds.entry(unit).or_default().insert(kind, row);
    }
    Slice::Read(SliceRead {
        span_s: clock.wall() - t0,
        births,
        source: Source::Sampler { fallback },
        read: read_n,
        exited,
        skipped,
        unread: unread_n,
        cut,
        budget_ms: s.slice_cpu_ms,
        top: ranked,
        top_kid,
        cpu_ms: spent(clock, cpu0),
        units,
        unit_spawners,
        kinds,
        spawners: Vec::new(),
        reapers: Vec::new(),
        short_lived_cores: None,
        short_lived: 0,
    })
}

/// The slice's own thread CPU since §cpu0§, in ms; a clock that stops reading spends nothing more.
fn spent(clock: &mut dyn SliceClock, cpu0: f64) -> f64 {
    (clock.cpu().unwrap_or(cpu0) - cpu0) * 1000.0
}

/// "fleet-fabd.service 42%, ... (best-effort over 4.0s: 9 of 12 births read, 3 exited before read; 25 ms CPU)".
pub fn from_what(got: Option<&Slice>) -> String {
    let r = match got {
        None => return "from what: not read this look".into(),
        Some(Slice::Unread { why, .. }) => return format!("from what: unread ({why})"),
        Some(Slice::Read(r)) => r,
    };
    let forks = match r.source {
        Source::Stream { forks, .. } => forks,
        Source::Sampler { .. } => 0,
    };
    if r.births == 0 && forks == 0 && !r.cut {
        return format!("from what: no birth in a {:.1}s slice", r.span_s);
    }
    let whole = r.births.max(forks) as f64;
    let child = r.top_kid.as_ref().map_or_else(String::new, |k| {
        let argv = k.sample_argv.as_deref().filter(|a| *a != k.kind).map_or_else(String::new, |a| format!(": `{a}`"));
        format!(" (top child `{}` x{}{argv})", k.kind, k.count)
    });
    let named: Vec<String> = r
        .top
        .iter()
        .enumerate()
        .map(|(i, (unit, n))| format!("{unit} {:.0}%{}", 100.0 * *n as f64 / whole, if i == 0 { child.as_str() } else { "" }))
        .collect();
    let named = if named.is_empty() { "none named".into() } else { named.join(", ") };
    let (lead, tail) = match &r.source {
        Source::Stream { forks, lost } => {
            let lead = r.spawners.first().map_or_else(String::new, |s| {
                format!("{} {:.0}%; by cgroup: ", s.label(), 100.0 * s.n as f64 / whole)
            });
            let mut tail = format!(
                "the kernel's fork stream over {:.1}s: {} births, {forks} forks, {} with no live ancestor",
                r.span_s, r.births, r.exited
            );
            if *lost > 0 {
                tail.push_str(&format!(", {lost} buffer overrun(s) dropped events"));
            }
            if r.cut {
                tail.push_str(&format!(", cut at the {} ms CPU budget", fmt_g(r.budget_ms)));
            }
            if let Some(cores) = r.short_lived_cores {
                tail.push_str(&format!("; {} short-lived, reaped children {cores:.1} cores", r.short_lived));
            } else {
                tail.push_str(&format!("; {} short-lived observed, reaped children's CPU unread", r.short_lived));
            }
            (lead, tail)
        }
        Source::Sampler { fallback } => {
            let mut tail = format!(
                "best-effort over {:.1}s: {} of {} births read, {} exited before read",
                r.span_s, r.read, r.births, r.exited
            );
            if r.cut {
                tail.push_str(&format!(", cut at the {} ms CPU budget with {} ids unread", fmt_g(r.budget_ms), r.unread));
            }
            if let Some(why) = fallback {
                tail.push_str(&format!(" ({why}: ns_last_pid sampled instead)"));
            }
            (String::new(), tail)
        }
    };
    format!("{lead}{named} ({tail}; {:.0} ms CPU)", r.cpu_ms)
}

fn effect_gate(effects: &[StackItem]) -> (LayerState, String) {
    let (mut past, mut unread, mut ok) = (Vec::new(), Vec::new(), Vec::new());
    for name in EFFECTS {
        match effects.iter().find(|i| i.item == name) {
            Some(r) if r.state == LayerState::Broken => past.push(format!("{} {} (bar {})", r.item, r.reading, r.bar)),
            Some(r) if r.state == LayerState::Ok => ok.push(format!("{name} {} {}", r.reading, r.bar)),
            _ => unread.push(name),
        }
    }
    if !past.is_empty() {
        (LayerState::Broken, past.join("; "))
    } else if !unread.is_empty() {
        (LayerState::Unmeasured, unread.join(", "))
    } else {
        (LayerState::Ok, ok.join(", "))
    }
}

pub fn items(s: &BirthsSettings, b: &Births, effects: &[StackItem]) -> Vec<StackItem> {
    let bar = format!("< {}/s (storm >= {}/s for {}s)", fmt_g(s.per_s_bar), fmt_g(s.storm_per_s), fmt_g(s.storm_s));
    let item = |state, reading: String| vec![StackItem::new(NAME, state, reading, bar.clone())];
    let Some(r) = &b.rates else {
        return item(LayerState::Unmeasured, b.why.clone().unwrap_or_else(|| "/proc/stat processes unread".into()));
    };
    if storm(b, s).is_some() {
        let text = format!(
            "STORM {:.0}/s (threads incl.), at or over {}/s for {}s: {}{}",
            r.last.unwrap_or_default(),
            fmt_g(s.storm_per_s),
            r.storm_s as i64,
            from_what(b.from.as_ref()),
            seat_line(s, b)
        );
        return item(LayerState::Broken, text);
    }
    let Some(median) = r.median.filter(|_| r.span >= s.window_s / 2.0) else {
        let text = format!(
            "{} look(s), under {}s of counters yet{}",
            r.looks,
            (s.window_s / 2.0) as i64,
            seat_line(s, b)
        );
        return item(LayerState::Unmeasured, text);
    };
    let head = format!("{median:.0}/s (threads incl.) median over {}m", (s.window_s / 60.0) as i64);
    let seats = seat_line(s, b);
    if median >= s.per_s_bar {
        let source = from_what(b.from.as_ref());
        return match effect_gate(effects) {
            (LayerState::Ok, words) => item(
                LayerState::Ok,
                format!("{head}, over the {}/s bar with no effect past its own ({words}): a cause, not a breach: {source}{seats}", fmt_g(s.per_s_bar)),
            ),
            (LayerState::Broken, words) => item(LayerState::Broken, format!("{head}: {source}{seats}; effect past its bar: {words}")),
            (_, words) => item(LayerState::Broken, format!("{head}: {source}{seats}; effects unread ({words}): a breach until they read")),
        };
    }
    item(LayerState::Ok, format!("{head} (last look {:.0}/s){seats}", r.last.unwrap_or_default()))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Storm {
    pub at: i64,
    pub seen: f64,
    #[serde(default)]
    pub paged: bool,
}

pub fn hold(held: Option<&Storm>, b: &Births, s: &BirthsSettings) -> Option<Storm> {
    let (start, at) = storm(b, s)?;
    Some(match held {
        Some(h) if start - h.seen <= s.storm_s => Storm { seen: at, ..h.clone() },
        _ => Storm { at: start as i64, seen: at, paged: false },
    })
}
