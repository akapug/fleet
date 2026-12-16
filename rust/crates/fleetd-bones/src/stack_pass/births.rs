//! The hub's task births per second, barred in the stack's hub layer with the cgroups they came from (gen3
//! fleetd/bones/births.py at a8e73dcfbc: hotfix 101e0cb2e15f and its Codex FIX 673018347891; docs/duty5-bones.md).
//!
//! Owner, 12-03 8:22pm PT: "set a standard for births". That evening births ran 126-324/s and nothing flagged it: the hub
//! had a reading and no bar, and a rate with no bar cannot page.
//!
//!   task births   /proc/stat `processes` (every fork and clone since boot, threads included) per look, as a per-look
//!                 rate; the median of those rates over `stack.hub.births_window_s` against `stack.hub.births_per_s_bar`.
//!                 At or over it the item reads broken; with under half a window of looks it reads unmeasured, never ok;
//!                 a counter that does not read is unmeasured with why, never 0 (gen3 returned no item for that case).
//!   storm         every look's rate at or over `stack.hub.births_storm_per_s` for at least `stack.hub.births_storm_s`
//!                 running, no two looks further apart than `stack.hub.births_gap_s` (one long gap is one average, never
//!                 a sustained run). A storm reads broken whatever the median says, and is held ONCE from its onset
//!                 (`hold`, gen3 stack.py `_storm`): a run resuming within `stack.hub.births_storm_s` of its last look is
//!                 the same storm, and the stack wake pages it at its onset with the item's reading and bar.
//!
//! FROM WHAT, FROM THE KERNEL'S FORK STREAM (gen3 76fc9ae2e988). A look over the bar takes its attribution the same look
//! (`look`) over a `stack.hub.births_slice_s` slice: the process events connector (fleetd-infra proc_events.rs) hands
//! the slice one FORK per task created, threads included, with its parent, one EXEC per exec (its new name is read then)
//! and one EXIT per task gone. So every birth has a parent even when the child is gone in a millisecond: a thread's
//! spawner is its own process, a process's its parent. A spawner born in the slice itself (a `bash -c` per call, a
//! short-lived `git` with threads) rolls up into the first ancestor that was not, the process that keeps spawning; that
//! root's cgroup, argv, start time and reaped children's CPU (cutime+cstime) are read from /proc once, at its first fork,
//! while it is alive, and its reaped CPU again at the slice's end. The reading names the top `stack.hub.births_top`
//! spawners and cgroups as shares of /proc/stat `processes` over the same slice, and the spawners whose reaped children
//! spent the most CPU (the short-lived cores rise.rs pages on). A birth whose every ancestor was gone before it could be
//! read is unowned, never dropped. The slice stops at `stack.hub.births_slice_cpu_ms` of its own thread CPU and says so.
//! An overrun or missing/regressed terminal birth counter leaves attribution unread, independently of the host rate.
//! A CPU-budget cut retains observed counts, but no aggregate reaped CPU is measured on a cut or without all roots' CPU
//! endpoints from the same task generations.
//! No process is started and /proc is never listed. Why not the sampler alone (gen3 12-05): a storm at 818/s read 70 of
//! 592 births by /proc and called 400 exited; a 500-child fixture named its parent for 25 of 500.
//!
//! THE FALLBACK. Where the connector does not open (a kernel before 6.6 without CAP_NET_ADMIN, a sandbox refusing
//! AF_NETLINK) the slice says why and reads the old way: /proc/sys/kernel/ns_last_pid every `stack.hub.births_poll_ms`
//! (PIDs are handed out in order, threads from the same allocator) and, for each id handed out since, /proc/<id>/stat (an
//! id whose task started before the slice was occupied and skipped, no birth) and /proc/<id>/cgroup; a task gone before it
//! is read counts as exited. A /proc that is not the host's (a fixture) reads that way too. A listener or a /proc whose
//! forks stand still while the counter moves is a pid namespace not the host's, and says it cannot see, never a share.
//! Measured on the gen3 hub 12-05: a 2 s stream slice over ~370 births/s cost 40 ms CPU; 12-03 the sampler cost 25 ms a
//! 1 s slice at ~130 births/s.
//!
//! The slice sleeps through its ticks on the caller's thread (gen3's hub look did the same); its wall is
//! `stack.hub.births_slice_s`, taken on a look over the bar and on the first look of each minute while the rise is on
//! (rise.rs: the minute's short-lived cores and its parents).
//!
//! THE SEAT BAR (gen3 hotfix bcf19ae19142, 12-04). The same slice, on the same look, also judges each SEAT cgroup
//! (`seat_unit`: agents-<seat>.slice, agents-lsp-<seat>.slice, or a pane host's per-pty orca_pty_*.scope) against
//! `stack.hub.births_seat_bar_per_s`: the fork stream, folded by the root spawner's cgroup, names the process that
//! spawned most of the cgroup's births with its argv, and that one's top child kind (its exec name, `thread <comm>`, or
//! `fork (no exec)`); the sampler reads /proc/<id>/status (Tgid, PPid, Name) and /proc/<id>/cmdline per task instead. `seat_runs`
//! folds a seat cgroup's looks at or over the bar into a run (no two looks further apart than `stack.hub.births_gap_s`).
//! At `stack.hub.births_seat_window_s` the stack asks THAT seat directly (look.rs opens `stack/seat-births/ask/...`,
//! wake.rs pages `ask_text`), once per run; past `stack.hub.births_seat_stop_s`, with `stack.hub.births_seat_stop` on,
//! `stop_tree` SIGSTOPs the spawner and its descendants and the seat is told the exact `kill -CONT`. `seat_of` names a
//! seat only when exactly one seat name folds to the unit's stem, or the pane map names the pane scope; anything else
//! reads UNKNOWN and DMs nobody. The stop re-reads the spawner first: a pid whose start time moved (reused), that left
//! the cgroup, or whose comm or argv matches a `stack.hub.births_seat_spare` glob is never stopped. Only the live
//! resident binds a signaller (`live_kill`).

use super::rise::{MinuteSample, Rise, RisePage, RiseSettings};
use super::{fmt_g, LayerState, StackItem};
use fleetd_infra::proc_events::ProcEvent;
use crate::lane_passes::fnmatch_case;
use crate::settings::value;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The hub layer item (gen3 `births.NAME`).
pub const NAME: &str = "task births";
/// The hub items whose bars say whether births over their own bar did harm (gen3 32983a417bb1 `births.EFFECTS`): over
/// the births bar the item breaks only with one of these past its bar, or unread.
pub const EFFECTS: [&str; 2] = ["load5 per core", "cpu pressure avg60"];
/// Slices that hold unrelated scopes and services side by side: a scope under one of these keeps its own name.
const SHARED: [&str; 6] = ["app.slice", "background.slice", "session.slice", "system.slice", "user.slice", "init.scope"];
/// A pane host's slice holds one scope per pane, each its own seat or the owner's shell: a scope under it keeps its
/// own name (gen3 `_SHARED_PREFIX`).
const SHARED_PREFIX: [&str; 1] = ["orca_ptys_"];
/// A pane host's per-pty scope (fleetd/seats/freezeverb.py), which a seat's processes sit in when the host started it.
pub const PANE_SCOPE: &str = "orca_pty_";
/// How many argv samples one spawner's child kind keeps reading for: the first that reads is the one named (gen3
/// `_ARGV_MAX`; an argv line is cut at this many characters).
const ARGV_MAX: usize = 200;
/// procfs gives a task's start time in USER_HZ ticks, 100 for every userspace reader (Linux's ABI; gen3
/// `os.sysconf("SC_CLK_TCK")`).
const USER_HZ: f64 = 100.0;
/// After a wrap at pid_max the kernel hands ids out again from above 300 (its RESERVED_PIDS; gen3 `_ids`).
const RESERVED_PIDS: u64 = 300;
/// The kernel's ceiling, read when pid_max does not (gen3 `_pid_max`).
const PID_MAX: u64 = 4_194_304;
/// One /proc/stat read is bounded at 1 MiB (its intr line grows with the interrupts); a task's own file at 4 KiB.
const STAT_MAX: u64 = 1 << 20;
const TASK_MAX: u64 = 4096;

/// The births keys, read from the live settings at each look (settings.rs specs: gen3's keys, defaults and bounds).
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
    /// `stack.hub.births_seat_spare`: globs a process is never stopped for (comm, argv[0], `-m` module, an
    /// interpreter's script — never a later argument).
    pub seat_spare: Vec<String>,
    /// `stack.hub.births_seat_cure`: the cure line the ask carries.
    pub seat_cure: String,
    /// The rise over the trailing hour (rise.rs): `stack.hub.births_rise_*`.
    pub rise: RiseSettings,
}

/// The signaller the seat bar's stop uses (gen3 `kill`, `os.kill`): only the live resident binds one
/// (`live_kill`); a built or test kernel stops nothing and says so.
pub type Kill = Arc<dyn Fn(u32, i32) -> Result<(), String> + Send + Sync>;

/// Names the seat a seat cgroup is, or None (UNKNOWN — never a guess); gen3 `births.resolver`'s `seat_of`.
pub type SeatOf = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The seat's own live main-process pids (gen3 `_seat_mains`, `seatwho.seat_pids`): a spawner or descendant that is
/// one is never stopped — stopping it would stop the reader of its own SIGCONT. Bound by the live resident's seat
/// census; unbound, nothing is spared by it (the spare globs still hold).
pub type Mains = Arc<dyn Fn(&str) -> std::collections::BTreeSet<u64> + Send + Sync>;

/// The seat bar's stop arm as the wake binds it (gen3 stack.py `_mount_wake`'s `kill` and `births.stop_tree`'s
/// `mains`): only the live resident fills them, so a built or test kernel reads and asks but stops nothing.
#[derive(Clone, Default)]
pub struct SeatBar {
    pub kill: Option<Kill>,
    pub mains: Option<Mains>,
}

/// SIGSTOP, the stop's one signal (gen3 `signal.SIGSTOP`).
pub const SIGSTOP: i32 = 19;

/// The live signaller (gen3 live.py binds `os.kill` only in the live mount): duty 0's kill(2).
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
            seat_stop: value(values, "stack.hub.births_seat_stop")?.as_bool().unwrap_or(true),
            seat_stop_s: num("stack.hub.births_seat_stop_s")?,
            seat_spare: words("stack.hub.births_seat_spare")?,
            seat_cure: value(values, "stack.hub.births_seat_cure")?
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            rise: RiseSettings {
                x: num("stack.hub.births_rise_x")?,
                minutes: num("stack.hub.births_rise_minutes")? as usize,
                trailing_min: num("stack.hub.births_rise_trailing_min")? as usize,
                cores_floor: num("stack.hub.births_rise_cores_floor")?,
            },
        })
    }

}

/// The per-look rates of the ring, folded (gen3 `rates`).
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
    /// The seat bar's runs (gen3 `reading["births_seats"]`): {seat cgroup: its spawner row + the run}, folded by
    /// `seat_runs` each look.
    pub seats: BTreeMap<String, SeatRun>,
    /// The minute buckets of the rise (rise.rs), carried look to look.
    pub rise: Rise,
    /// The rise pages this look owes (the stack look opens one obligation each).
    pub rise_pages: Vec<RisePage>,
}

/// What one seat cgroup's slice read of who spawned its births (gen3 `_spawner`'s row).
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
}

/// A seat cgroup's run at or over the seat bar (gen3 `seat_runs`' row + run fields).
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
    #[serde(flatten)]
    pub read: SeatUnit,
}

/// One attribution slice (gen3 `attribute`'s dict).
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
    /// The child kind the top cgroup forked most this slice, by the task's comm (gen3 d93c491d4895 `_top_kid`).
    pub top_kid: Option<TopKid>,
    pub cpu_ms: f64,
    /// Per seat cgroup, who spawned its births (gen3 `attribute`'s "units"); empty when no seat unit read.
    pub units: BTreeMap<String, SeatUnit>,
    /// The stream's top `stack.hub.births_top` root spawners by births (gen3 76fc9ae2e988 "spawners"); empty from the
    /// sampler.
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

/// The slice's clocks (gen3 passes `sleep`, `clock` and `cpu`): the poll's sleep, a wall clock in seconds, and the
/// calling thread's CPU in seconds (None: it does not read).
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

/// Fold this look's counter into the ring (gen3 `derive`). A counter that went back (a reboot, a fixture), a look not
/// after the last, or a counter that did not read starts the ring again.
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
    Births {
        at,
        ring,
        rates,
        why: got.err(),
        from: None,
        // gen3 keeps births_seats on the reading until seat_runs folds this look's; carried until then.
        seats: before.map(|b| b.seats.clone()).unwrap_or_default(),
        rise: before.map(|b| b.rise.clone()).unwrap_or_default(),
        rise_pages: Vec::new(),
    }
}

/// The per-look rates of the ring: the median over the window, the last look's, and how long every look has been at
/// or over the storm bar (gen3 `rates`).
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

/// (the storm's first look, this look) when this look reads a storm (gen3 `storm`).
pub fn storm(b: &Births, s: &BirthsSettings) -> Option<(f64, f64)> {
    let r = b.rates.as_ref()?;
    (r.storm_s > 0.0 && r.storm_s >= s.storm_s).then_some((b.at - r.storm_s, b.at))
}

/// True when this look must say where its births came from: the median or the last look at or over the bar, or the
/// last look at or over the seat bar (one seat cannot pass it while the whole hub is under it; gen3 bcf19ae19142).
pub fn wanted(b: &Births, s: &BirthsSettings) -> bool {
    let Some(r) = &b.rates else { return false };
    [r.median, r.last].into_iter().flatten().any(|v| v >= s.per_s_bar)
        || (s.seat_bar_per_s > 0.0 && r.last.is_some_and(|v| v >= s.seat_bar_per_s))
}

/// The attribution slice a look takes (gen3 stack.mount's `births_slice`): the default is `attribute` over `proc`;
/// a test binds a canned reading. Only called on a look `wanted` says must attribute.
pub type SliceFn = Arc<dyn Fn(&BirthsSettings, &Path) -> Slice + Send + Sync>;

/// One look of the live hub: the counter under `proc`, folded into `before`'s ring, and on a look over the bar the
/// slice, taken the same look (gen3 stack.py hub_tick: "a look over the births bar says where they came from").
pub fn look(proc: &Path, at: f64, before: Option<&Births>, s: &BirthsSettings) -> Births {
    look_with(proc, at, before, s, &|s, proc| attribute(s, proc, &mut RealClock::new()))
}

/// The same over a slice reader of the caller's (gen3 `(births_slice or births.attribute)(setting, proc)`).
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
    task_row(proc, pid).map(|(start, comm, _)| (start, comm))
}

/// A task's start time (USER_HZ ticks), comm and its reaped children's CPU (cutime+cstime, ticks) from its one stat read.
fn task_row(proc: &Path, pid: u64) -> Option<(u64, String, u64)> {
    let raw = read(&proc.join(pid.to_string()).join("stat"), TASK_MAX)?;
    let (head, rest) = raw.rsplit_once(')')?;
    let comm = head.split_once('(').map_or("", |(_, c)| c).to_string();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let tick = |i: usize| fields.get(i)?.parse::<u64>().ok();
    Some((tick(19)?, comm, tick(13)?.saturating_add(tick(14)?)))
}

/// A task's argv, its NULs read as spaces, empty when it reads none (a kernel thread, a task already gone).
fn argv(proc: &Path, pid: u64) -> Option<String> {
    let raw = read(&proc.join(pid.to_string()).join("cmdline"), TASK_MAX)?;
    let text = raw.split('\0').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

fn cgroup(proc: &Path, pid: u64) -> Option<String> {
    let raw = read(&proc.join(pid.to_string()).join("cgroup"), TASK_MAX)?;
    let line = raw.lines().find(|l| l.starts_with("0::")).or_else(|| raw.lines().next()).unwrap_or("");
    Some(owner(line))
}

// -- the seat bar (gen3 bcf19ae19142) ------------------------------------------------------------------------------------

/// Whether the seat bar judges this unit: an agents-*.slice or a pane host's per-pty scope. A service, the desktop or a
/// session is never a seat's, and is never asked or stopped (gen3 `seat_unit`).
fn seat_unit(unit: &str) -> bool {
    (unit.starts_with("agents-") && unit.ends_with(".slice"))
        || (unit.starts_with(PANE_SCOPE) && unit.ends_with(".scope"))
}

/// (Name, Tgid, PPid) from /proc/<id>/status, or None when it is gone (gen3 `_status`).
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

/// A process's argv as one line (cut at ARGV_MAX), or None when it is gone or has none (a kernel thread) — gen3
/// `argv`.
fn seat_argv(proc: &Path, pid: u64) -> Option<String> {
    let raw = read(&proc.join(pid.to_string()).join("cmdline"), ARGV_MAX as u64 + 1)?;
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

/// One spawner's count and its child kinds (gen3 `_spawned`'s row): kind -> (count, one argv).
#[derive(Default)]
struct SpawnRow {
    n: u64,
    kids: BTreeMap<String, (u64, Option<String>)>,
}

/// One seat cgroup's births read in a slice: spawner -> its row, and each process birth's parent (pid -> ppid), the
/// map `seat_spawner` rolls a short-lived spawner up through (gen3 `_spawned`'s unit {"by", "born"}).
type SeatBirths = (BTreeMap<u64, SpawnRow>, BTreeMap<u64, u64>);

/// Count one birth read in a seat cgroup under the process that spawned it: a thread's own process, else its parent
/// (gen3 `_spawned`).
fn count_spawned(proc: &Path, pid: u64, by: &mut BTreeMap<u64, SpawnRow>, born: &mut BTreeMap<u64, u64>) {
    let Some((comm, tgid, ppid)) = status(proc, pid) else { return };
    let (spawner, kind) = if tgid != pid { (tgid, format!("thread {comm}")) } else { (ppid, comm) };
    if tgid == pid {
        born.insert(pid, ppid);
    }
    let row = by.entry(spawner).or_default();
    row.n += 1;
    let kid = row.kids.entry(kind).or_default();
    kid.0 += 1;
    if kid.1.is_none() && tgid == pid {
        kid.1 = seat_argv(proc, pid);
    }
}

/// The seat cgroup's reading: its top spawner with its argv and start time (the stop re-reads both), and that one's top
/// child kind with its count and one argv (gen3 `_spawner`).
/// The first ancestor of `pid` that was not itself born in the slice: the process that keeps spawning (gen3 `_root`).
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

fn seat_spawner(proc: &Path, by: BTreeMap<u64, SpawnRow>, born: &BTreeMap<u64, u64>, n: u64) -> SeatUnit {
    // Roll a spawner that was itself born in the slice (a short-lived git/fab/gh whose threads are births too, or a
    // bash -c per call) up into the process that spawned it, so a storm of short-lived children names their long-lived
    // parent, not one of them (gen3 hotfix 20ff9a6563da).
    let mut rolled: BTreeMap<u64, SpawnRow> = BTreeMap::new();
    for (spawner, row) in by {
        let into = rolled.entry(root(spawner, born)).or_default();
        into.n += row.n;
        for (kind, (count, sample)) in row.kids {
            let kid = into.kids.entry(kind).or_default();
            kid.0 += count;
            if kid.1.is_none() {
                kid.1 = sample;
            }
        }
    }
    let by = rolled;
    // max n, then the smallest pid (gen3 `max(by.items(), key=(n, -pid))`).
    let (spawner, row) = by
        .into_iter()
        .max_by(|a, b| a.1.n.cmp(&b.1.n).then_with(|| b.0.cmp(&a.0)))
        .expect("a non-empty seat unit");
    // max count, then the largest kind name (gen3 `max(kids, key=(n, kind))`).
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
    }
}

/// A seat cgroup's births per second in one slice (gen3 `unit_rate`). From the stream: its births, scaled up only for
/// the forks a CPU-budget cut left unread. From the sampler: those read, scaled up for ids a cut left unopened, a lower
/// bound (a task gone before it was read is counted as exited, no one's).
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

/// A seat family as its slice name spells it: `fleet-rebuild-morph-ultra-ds41f` -> `fleet_rebuild_morph_ultra_ds41f`
/// (gen3 seatlines.py `fold`).
pub fn fold(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

/// The seat a unit is, or None (UNKNOWN), never a guess: agents-<fold>.slice or agents-lsp-<fold>.slice whose fold
/// names exactly one of `names`; a pane scope that `panes` ({scope: seat}) names (gen3 `seat_of`).
pub fn seat_of(unit: &str, names: &std::collections::BTreeSet<String>, panes: Option<&BTreeMap<String, String>>) -> Option<String> {
    if unit.starts_with(PANE_SCOPE) {
        return panes.and_then(|p| p.get(unit)).cloned();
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

/// Fold this look's seat cgroups at or over `stack.hub.births_seat_bar_per_s` into `b.seats` (gen3 `seat_runs`):
/// {unit: the slice's spawner row + {since, seen, rate, seat}}. A look that took no slice, or a unit under the bar,
/// ends its run; a look further than `stack.hub.births_gap_s` from the run's last one starts it again. `seat_of` names
/// the seat when a run starts (None: every unit reads UNKNOWN).
pub fn seat_runs(b: &mut Births, before: Option<&Births>, s: &BirthsSettings, seat_of: Option<&SeatOf>) {
    let at = b.at;
    let prior = before.map(|p| p.seats.clone()).unwrap_or_default();
    let mut out = BTreeMap::new();
    if let Some(Slice::Read(got)) = &b.from {
        for (unit, row) in &got.units {
            let rate = unit_rate(got, unit);
            if s.seat_bar_per_s <= 0.0 || rate < s.seat_bar_per_s {
                continue;
            }
            let run = prior.get(unit);
            let continuing = run.is_some_and(|r| 0.0 < at - r.seen && at - r.seen <= s.gap_s);
            let since = if continuing { run.unwrap().since } else { at };
            let seat = if continuing {
                run.unwrap().seat.clone()
            } else {
                seat_of.and_then(|f| f(unit))
            };
            out.insert(
                unit.clone(),
                SeatRun {
                    unit: unit.clone(),
                    since,
                    seen: at,
                    rate,
                    seat,
                    span_s: got.span_s,
                    read: row.clone(),
                },
            );
        }
    }
    b.seats = out;
}

/// "; seat bar: morph-x (agents-morph_x.slice) 160/s for 60s" for each run held the seat window, else "" (gen3
/// `seat_line`).
fn seat_line(s: &BirthsSettings, b: &Births) -> String {
    let mut out = String::new();
    for r in b.seats.values().filter(|r| r.seen - r.since >= s.seat_window_s) {
        out.push_str(&format!(
            "; seat bar: {} ({}) {:.0}/s for {}s",
            r.seat.as_deref().unwrap_or("UNKNOWN"),
            r.unit,
            r.rate,
            (r.seen - r.since) as i64
        ));
    }
    out
}

/// The direct ask a seat over its bar gets: what spawns, what it spawns, the cure, and what comes next (gen3
/// `ask_text`).
pub fn ask_text(s: &BirthsSettings, run: &SeatRun, stop_on: bool) -> String {
    let nxt = if stop_on {
        format!(
            "Past {}s over the bar the hub SIGSTOPs pid {} and its tree and tells you the SIGCONT.",
            s.seat_stop_s as i64, run.read.spawner
        )
    } else {
        "stack.hub.births_seat_stop is off: nothing will be stopped.".to_owned()
    };
    format!(
        "@{} births bar: your cgroup {} has spawned {:.0}/s (bar {}, a lower bound) for {}s. Spawner pid {}: `{}`; \
         its top child `{}` x{} of {} it spawned in a {:.1}s slice. {} {}",
        run.seat.as_deref().unwrap_or("UNKNOWN"),
        run.unit,
        run.rate,
        fmt_g(s.seat_bar_per_s),
        (run.seen - run.since) as i64,
        run.read.spawner,
        run.read.spawner_argv.as_deref().unwrap_or("argv unread"),
        run.read.kid_argv.as_deref().unwrap_or(&run.read.kid),
        run.read.kid_n,
        run.read.spawner_n,
        run.span_s,
        s.seat_cure,
        nxt
    )
}

/// The stack.hub.births_seat_spare glob a process matches by what it runs: its comm, its argv[0]'s base name, or the
/// module of a `-m <module>` (`python3.14 -m fleetd`), or the base name of its first non-flag argument (an
/// interpreter's script: `python3.14 -I .../bin/fabd`). Never a later argument: `git show sha:fleetd/x.py` is a git,
/// not fleetd (gen3 `_spared`).
pub fn spared(s: &BirthsSettings, comm: Option<&str>, line: Option<&str>) -> Option<String> {
    let words: Vec<&str> = line.unwrap_or("").split_whitespace().collect();
    fn base(w: &str) -> &str {
        w.rsplit('/').next().unwrap_or(w)
    }
    let mut names: Vec<String> = vec![comm.unwrap_or("").to_owned(), words.first().map(|w| base(w).to_owned()).unwrap_or_default()];
    names.extend(words.windows(2).find(|w| w[0] == "-m").map(|w| w[1].to_owned()));
    names.extend(words.iter().skip(1).find(|w| !w.starts_with('-')).map(|w| base(w).to_owned()));
    s.seat_spare.iter().find(|glob| names.iter().any(|what| !what.is_empty() && fnmatch_case(glob, what))).cloned()
}

/// A process's comm from /proc/<id>/stat (between the parens), or None when it is gone (gen3 `_comm`).
fn comm(proc: &Path, pid: u64) -> Option<String> {
    let raw = read(&proc.join(pid.to_string()).join("stat"), TASK_MAX)?;
    let inner = raw.split_once('(')?.1.rsplit_once(')')?.0;
    Some(inner.to_owned())
}

/// The live children of every thread of one process (/proc/<id>/task/<tid>/children) (gen3 `_children`).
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

/// SIGSTOP a seat's spawner and its descendants: (stopped pids, None), or ([], why not). The spawner is re-read
/// first: its start time must be the slice's (no reused pid), it must still sit in the run's cgroup, it must not be the
/// seat's own main process (`mains`), and neither it nor this process may be spared; a descendant that is spared, has
/// left the cgroup or is a seat main is skipped (gen3 `stop_tree`).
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
    let pid = run.read.spawner;
    if pid <= 1 || pid == me || pid > i32::MAX as u64 {
        return (Vec::new(), Some(format!("pid {pid} is init or this resident")));
    }
    let seat_mains: std::collections::BTreeSet<u64> =
        run.seat.as_deref().and_then(|seat| mains.map(|m| m(seat))).unwrap_or_default();
    if seat_mains.contains(&pid) {
        return (Vec::new(), Some(format!("pid {pid} is the seat's own main process")));
    }
    if run.read.spawner_start.is_none() || task(proc, pid).map(|(ticks, _)| ticks) != run.read.spawner_start {
        return (Vec::new(), Some(format!("pid {pid} is gone or reused since the slice read it")));
    }
    if cgroup(proc, pid).as_deref() != Some(run.unit.as_str()) {
        return (Vec::new(), Some(format!("pid {pid} has left {}", run.unit)));
    }
    if let Some(glob) = spared(s, comm(proc, pid).as_deref(), seat_argv(proc, pid).as_deref()) {
        return (Vec::new(), Some(format!("pid {pid} matches stack.hub.births_seat_spare '{glob}'")));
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
    let mut stopped = Vec::new();
    for p in order {
        if p != pid
            && (p <= 1
                || p == me
                || p > i32::MAX as u64
                || cgroup(proc, p).as_deref() != Some(run.unit.as_str())
                || spared(s, comm(proc, p).as_deref(), seat_argv(proc, p).as_deref()).is_some()
                || seat_mains.contains(&p))
        {
            continue;
        }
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

/// What the seat is told at the stop: the exact SIGCONT, or why nothing was stopped (gen3 `stop_text`).
pub fn stop_text(s: &BirthsSettings, run: &SeatRun, stopped: &[u64], why: Option<&str>) -> String {
    let head = format!(
        "@{} births bar: {} ran {:.0}/s for {}s, past the {}s stop line.",
        run.seat.as_deref().unwrap_or("UNKNOWN"),
        run.unit,
        run.rate,
        (run.seen - run.since) as i64,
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

/// How long the stream slice sleeps between two drains: the kernel queues the events meanwhile, so one wakeup reads a
/// batch (gen3 `_TICK_S`, 12-05 on the hub: a receive per event cost ~70 us of thread CPU a birth, a drain every 20 ms a
/// few).
const STREAM_TICK: Duration = Duration::from_millis(20);
/// The receive queue the stream asks for (gen3 `_RCVBUF`): an overrun past it says so as lost.
const STREAM_RCVBUF: usize = 4 << 20;

/// Whether `proc` is this host's own /proc: only there do the stream's pids name the tasks a /proc read finds.
fn host_proc(proc: &Path) -> bool {
    std::fs::canonicalize(proc).is_ok_and(|p| p == Path::new("/proc"))
}

/// One attribution slice (gen3 `attribute`): over the host's /proc, the kernel's fork stream, and the ns_last_pid
/// sampler only when the stream does not open (it says why); over any other /proc (a fixture), the sampler.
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
}

/// One slice of the fork stream `events` (gen3 76fc9ae2e988 `attribute`), its spawners' /proc read under `proc`.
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
                        who.insert(
                            spawner,
                            Who {
                                unit: cgroup(proc, spawner),
                                argv: seat_argv(proc, spawner),
                                start: stat.as_ref().map(|r| r.0),
                                reaped: stat.map(|r| r.2),
                            },
                        );
                    }
                    let row = by.entry(spawner).or_default();
                    row.n += 1;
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
                        let kid = by.entry(spawner).or_default().kids.entry(name).or_default();
                        kid.0 += 1;
                        if kid.1.is_none() {
                            kid.1 = seat_argv(proc, u64::from(pid));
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
    let mut rolled: BTreeMap<u64, SpawnRow> = BTreeMap::new();
    for (spawner, row) in by {
        let into = rolled.entry(root(spawner, &born)).or_default();
        into.n += row.n;
        for (kind, (count, sample)) in row.kids {
            let kid = into.kids.entry(kind).or_default();
            kid.0 += count;
            if kid.1.is_none() {
                kid.1 = sample;
            }
        }
    }
    let mut short: BTreeMap<u64, u64> = BTreeMap::new();
    for pid in &gone {
        *short.entry(root(*pid, &born)).or_default() += 1;
    }
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut owned = 0u64;
    let mut roots: Vec<Spawner> = Vec::new();
    let mut seat_rows: BTreeMap<String, BTreeMap<u64, &SpawnRow>> = BTreeMap::new();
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
            seat_rows.entry(unit.clone()).or_default().insert(*pid, row);
        }
        let child_cores = if measure_cores {
            task_row(proc, *pid).and_then(|(start, _, after)| {
                if w.start != Some(start) {
                    return None;
                }
                Some(after.checked_sub(w.reaped?)? as f64 / USER_HZ / span)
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
        // Not one spawner it heard reads under this /proc: its pids are not this /proc's (a sandbox whose pid namespace
        // is not the connector's, measured on a fab node 12-12). A share of nothing is no reading.
        let why = format!(
            "the kernel's fork stream delivered {forks} forks and not one spawner read under {}: its pids are not this /proc's",
            proc.display()
        );
        return unread(why, Some(spent(clock, cpu0)));
    }
    let units: BTreeMap<String, SeatUnit> = seat_rows
        .into_iter()
        .map(|(unit, rows)| {
            let n = counts.get(&unit).copied().unwrap_or(0);
            let (&spawner, row) = rows
                .iter()
                .max_by(|a, b| a.1.n.cmp(&b.1.n).then_with(|| b.0.cmp(a.0)))
                .expect("a seat unit has a row");
            let (kid, (kid_n, kid_argv)) = row
                .kids
                .iter()
                .max_by(|a, b| a.1 .0.cmp(&b.1 .0).then_with(|| a.0.cmp(b.0)))
                .map_or(("?".to_owned(), (0, None)), |(k, v)| (k.clone(), v.clone()));
            let w = who.get(&spawner);
            let read = SeatUnit {
                n,
                spawner,
                spawner_n: row.n,
                spawner_argv: w.and_then(|w| w.argv.clone()),
                spawner_start: w.and_then(|w| w.start),
                kid,
                kid_n,
                kid_argv,
            };
            (unit, read)
        })
        .collect();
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
        spawners: roots,
        reapers,
        short_lived_cores: total_cores,
        short_lived: gone.len() as u64,
    })
}

/// One ns_last_pid slice (gen3 `attribute` before 76fc9ae2e988): the fallback where the fork stream does not open
/// (`fallback` says why), and the reader of a /proc that is not the host's.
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
    // Per seat cgroup, the births read under the process that spawned them (gen3 `_spawned`): unit -> (spawner -> row, born).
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
                            let (by, born) = spawned.entry(name.clone()).or_default();
                            count_spawned(proc, pid, by, born);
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
    // Per seat cgroup, its top spawner with argv and start time, and that one's top child kind (gen3 `_spawner`).
    let units: BTreeMap<String, SeatUnit> = spawned
        .into_iter()
        .filter(|(_, (by, _))| !by.is_empty())
        .map(|(unit, (by, born))| {
            let n = counts.get(&unit).copied().unwrap_or(0);
            (unit.clone(), seat_spawner(proc, by, &born, n))
        })
        .collect();
    let mut ranked: Vec<(String, u64)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(s.top);
    let top_kid = ranked.first().and_then(|(unit, _)| {
        kids.iter()
            .filter(|((u, _), _)| u == unit)
            .max_by(|((_, ka), (ca, _)), ((_, kb), (cb, _))| ca.cmp(cb).then_with(|| kb.cmp(ka)))
            .map(|((_, kind), (count, sample_argv))| TopKid { kind: kind.clone(), count: *count, sample_argv: sample_argv.clone() })
    });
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
    // The top cgroup names the child kind it forked most (gen3 d93c491d4895): " (top child `git` x4: `git cat-file`)".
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
            // The spawner that kept spawning leads (gen3 76fc9ae2e988): "pid 4242 `python3 -I -` in agents-x.slice 61%".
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

/// Over the births bar, the effect gauges' word (gen3 32983a417bb1 `_effect`): Broken naming each past its bar, else
/// Unmeasured naming each unread, else Ok with their readings.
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

/// The hub layer's `task births` item (gen3 `items`, with 32983a417bb1's effect gate): `effects` are the hub items
/// this look read beside it. Births over the bar are a cause, not a breach: the item breaks only when an effect gauge is
/// past its own bar or unread. A storm breaks whatever the effects read.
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

/// The births storm the hub look holds (gen3 stack.py `holder.storm`, kept in the stack onset file): its onset (whole
/// seconds, the page's key), its last look, and whether its one page went.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Storm {
    pub at: i64,
    pub seen: f64,
    #[serde(default)]
    pub paged: bool,
}

/// This look's storm folded into the one held (gen3 stack.py `_storm`): None when this look reads none, so the held one
/// stands; else the held storm carried on (its onset and `paged` kept) when the run resumed within
/// `stack.hub.births_storm_s` of its last look, or a new storm owed its page.
pub fn hold(held: Option<&Storm>, b: &Births, s: &BirthsSettings) -> Option<Storm> {
    let (start, at) = storm(b, s)?;
    Some(match held {
        Some(h) if start - h.seen <= s.storm_s => Storm { seen: at, ..h.clone() },
        _ => Storm { at: start as i64, seen: at, paged: false },
    })
}
