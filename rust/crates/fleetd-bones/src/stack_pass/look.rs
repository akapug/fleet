//! The stack look: the hub layer's per-look readings of the residents and the pane slices, and the pane-weigh remedy that acts on them.

use super::births::{self, Births, BirthsSettings, SeatOf, Storm};
use super::layers::{timed, SourceCost};
use super::hub::{
    self, Bars, ConsolePageSample, ConsolePagesRead, CostRead, CostSettings, CostWindow, DiscardProbe, HookCalls,
    HubReading, PhoneDoorRead, PhoneDoorStatus, ServiceSliceReading, SkillsRead, SkillsSnapshot, TimedPass,
    TimedPassesRead,
};
use super::rise::{RiseKind, RisePage};
use super::{
    boxweight_judge, boxweight_line_state, evaluate_weigh, judged_rows, p99, pane_judged, pane_slice_items,
    tool_judged, tool_scope_items, unread_files, CheckChildrenSample, JudgedProp, LayerState, PaneSliceReading,
    PropJudge, PropValue, ResidentSettings, ResidentSnapshot, ResidentState, ResidentUnitSample, StackItem,
    toolcall, ToolScopeReading, WeighDecision,
};
use crate::health_passes::andon::{
    Andon, AndonConfig, DeliveryOutcome, HookReading, RecentHookReading, OVER, UNDER,
};
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::{clock_hm, secs, Answer, Breach, Obligation};
use fleetd_infra::glob::fnmatch_case;
use fleetd_infra::helperplaces::helper_short_id as short_helper_id;
use crate::settings::{file_values, value};
use crate::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// The ledger registration the look is mounted on (ledger/duty5.jsonl, interval `stack.look_s`).
pub const LOOK: &str = "timer:kernel:tick:stack-hub";
pub const REMEDY: &str = "pane-weigh";
pub const TOOL_REMEDY: &str = "tool-weigh";
const TOOL_DEPTH: usize = 3;
const WAKE_REMEDY: &str = "stack-wake";
const READ_MAX: u64 = 1 << 16;
const PASS_FLOOR: Duration = Duration::from_millis(50);
const SAID_MAX: usize = 200;
const CHILDREN_CPU_BARS: &[(&str, f64)] = &[("*", 600.0)];
/// Resident systemd user unit patterns read on each hub look.
const RESIDENT_UNITS: &[&str] = &["fleet-fleetd-*.service"];
/// Front run-directory socket names whose kernel accept queue is sampled each look.
pub const ACCEPT_SOCKETS: [&str; 2] = ["fleetd.sock", "fleetd-seat.sock"];
/// Seconds of resident kernel age before memory growth is judged.
const RESIDENT_GROWTH_WARMUP_S: f64 = 1800.0;
/// GiB of MemoryHigh set on weighed pane slices, at most.
const PANE_MEMORY_HIGH_GB: u64 = 32;
/// The same on this computer: three eighths of its memory where that is less, or 32 GB would be all a computer of
/// 32 GB has, and no limit.
pub fn pane_memory_high_gb() -> u64 {
    static HERE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *HERE.get_or_init(|| pane_high_of(fleetd_infra::fs::read_regular(Path::new("/proc/meminfo")).ok()))
}

fn pane_high_of(meminfo: Option<Vec<u8>>) -> u64 {
    let kb = meminfo.and_then(|b| String::from_utf8_lossy(&b).lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok()));
    // As sold: what reads as 31.2 is 32.
    kb.map_or(PANE_MEMORY_HIGH_GB, |kb| (kb.div_ceil(4 << 20) * 4 * 3 / 8).clamp(1, PANE_MEMORY_HIGH_GB))
}
/// Seconds between two accept-queue reads before the queue trend is judged.
const ACCEPT_TREND_S: f64 = 30.0;
/// Seconds one stack pass may spend setting pane slices' weights.
const PANE_PASS_S: f64 = 5.0;
/// Globs of systemd scope names that carry the tool-call cgroup line.
const TOOL_SCOPES: [&str; 2] = ["fleet-call-*.scope", "fleet-escape-run-*.scope"];
/// Memory pressure `full` percent threshold for stalled tool calls.
const TOOL_STALL_PCT: f64 = 20.0;
/// Seconds a tool call must stand at its memory line before its seat is told.
const TOOL_STALL_S: f64 = 300.0;
/// Consecutive slow hub looks before ANDON is pulled.
const ANDON_READINGS: usize = 20;

pub(super) fn safe_duration_secs(secs: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

fn is_safe_rel_path(raw: &str) -> bool {
    !raw.is_empty()
        && Path::new(raw)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Where the look reads: procfs and sysfs (a test passes a planted tree).
#[derive(Clone, Debug)]
pub struct Roots {
    pub proc: PathBuf,
    pub sys: PathBuf,
}

impl Roots {
    pub fn live() -> Roots {
        Roots {
            proc: PathBuf::from("/proc"),
            sys: PathBuf::from("/sys"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct LookSettings {
    pub look_s: f64,
    pub slice_cpu_weight: u64,
    pub resident_slice: String,
    pub resident_units: Vec<String>,
    pub residents: ResidentSettings,
    pub pane_slices: Vec<String>,
    pub weight: u64,
    pub pane_high: Option<u64>,
    pub pane_watch: bool,
    pub pane_pass_s: f64,
    pub tool_scopes: Vec<String>,
    pub tool_memory_high_mb: u64,
    pub tool_io_weight: u64,
    pub tool_watch: bool,
    pub tool_pass_s: f64,
    pub tool_call: toolcall::CallSettings,
    /// The hub's bars and readers and the bars of the layers above it (hub.rs).
    pub bars: Bars,
    /// The bones clock's own cost budgets (hub.rs `clock_items`).
    pub cost: CostSettings,
    /// The task births bars (births.rs).
    pub births: BirthsSettings,
    pub accept_sockets: Vec<String>,
    pub accept_queue_floor: f64,
    pub accept_trend_s: f64,
    pub accept_start_grace_s: f64,
    pub attempt_age_max_s: f64,
    pub deadline_window_s: f64,
    pub deadline_share_pct: f64,
    pub deadline_min_count: f64,
    pub store_open_steps_max_pct: f64,
    pub store_pages_max_pct: f64,
    pub hook_recent_window_s: f64,
    pub hook_recent_min_calls: u64,
    pub stall: super::stall::StallSettings,
    pub discard_guard_enabled: bool,
    pub discard: crate::work_passes::checks::DiscardConfig,
    pub discard_probe_timeout_s: u64,
    pub andon: AndonConfig,
    /// Trigger names skipped by the dead-trigger guard (`hub.dead_trigger_ignore`).
    pub dead_trigger_ignore: Vec<String>,
}

/// Named hub-look defaults replacing untouched `stack.hub.*` settings.
/// Resident systemd service slice watched for CPU/IO readings.
const RESIDENT_SLICE: &str = "fleet.slice";
/// Rolling window in seconds for resident read-rate readings.
const RESIDENT_READ_WINDOW_S: f64 = 600.0;
/// Resident CPU cores threshold before flagging broken.
const RESIDENT_CORES: f64 = 1.5;
/// Minimum span in seconds before resident memory growth is judged.
const RESIDENT_GROWTH_MIN_S: f64 = 900.0;
/// Share of hub cores allowed to seat call scopes before flagging broken.
const CALL_CORES_PCT: f64 = 50.0;
/// Warm-up grace in seconds after front start before accept-queue backlog breaks.
const ACCEPT_START_GRACE_S: f64 = 120.0;
/// Rolling window in seconds for front deadline-exceeded share.
const DEADLINE_WINDOW_S: f64 = 600.0;
/// Share of front calls exceeding deadline that breaks the item.
const DEADLINE_SHARE_PCT: f64 = 5.0;
/// Minimum front calls in window before deadline share is judged.
const DEADLINE_MIN_COUNT: f64 = 3.0;
/// Open-steps share cap for store readings.
const STORE_OPEN_STEPS_MAX_PCT: f64 = 50.0;
/// Sustained seconds of discard I/O before discard guard trips.
const DISCARD_SUSTAINED_S: f64 = 300.0;
/// IO PSI percent bar for discard guard.
const DISCARD_PSI_PCT: f64 = 30.0;
/// Sustained seconds of fstrim before discard guard trips.
const FSTRIM_SUSTAINED_S: f64 = 600.0;
/// Probe timeout in seconds for discard/fstrim checks.
const DISCARD_PROBE_TIMEOUT_S: u64 = 3;
/// Default CPUWeight / IOWeight for a box_weight.units entry that names no `=N`.
const DEFAULT_BOX_WEIGHT: u64 = 40;
/// Expected `cpu.weight` on the fleet service slice (`fleet.slice`).
const SLICE_CPU_WEIGHT: u64 = 100;

impl LookSettings {
    pub fn read(values: &Map<String, Value>) -> Result<LookSettings, String> {
        let get = |key: &str| value(values, key);
        let num = |key: &str| get(key).map(|v| v.as_f64().unwrap_or_default());
        let words = |key: &str| {
            get(key).map(|v| {
                v.as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            })
        };
        Ok(LookSettings {
            look_s: num("stack.look_s")?,
            slice_cpu_weight: SLICE_CPU_WEIGHT,
            resident_slice: RESIDENT_SLICE.to_owned(),
            resident_units: RESIDENT_UNITS.iter().map(|s| (*s).to_owned()).collect(),
            residents: ResidentSettings {
                read_window_s: RESIDENT_READ_WINDOW_S,
                read_mbps: 2.0,
                cores: RESIDENT_CORES,
                read_warmup_s: hub::HOOK_START_GRACE_S,
                write_mbps: 2.0,
                growth_window_s: 3600.0,
                growth_min_s: RESIDENT_GROWTH_MIN_S,
                growth_floor_s: 300.0,
                growth_mb_h: 200.0,
                growth_warmup_s: RESIDENT_GROWTH_WARMUP_S,
                call_cores_pct: CALL_CORES_PCT,
                children_cpu_window_s: 1800.0,
                children_cpu_bars: CHILDREN_CPU_BARS.iter().map(|&(pat, bar)| (pat.to_owned(), bar)).collect(),
            },
            pane_slices: words("box_weight.pane_slices")?.unwrap_or_default(),
            weight: DEFAULT_BOX_WEIGHT,
            pane_high: Some(pane_memory_high_gb() << 30),
            pane_watch: true,
            pane_pass_s: PANE_PASS_S,
            tool_scopes: TOOL_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
            tool_memory_high_mb: get("box_weight.tool_memory_high_mb")?.as_u64().unwrap_or_default(),
            tool_io_weight: get("box_weight.tool_io_weight")?.as_u64().unwrap_or_default(),
            tool_watch: true,
            tool_pass_s: 5.0,
            tool_call: toolcall::CallSettings {
                pct: TOOL_STALL_PCT,
                held_s: TOOL_STALL_S,
                look_s: num("stack.look_s")?,
            },
            bars: Bars::read(values)?,
            cost: CostSettings::read(values)?,
            births: BirthsSettings::read(values)?,
            accept_sockets: ACCEPT_SOCKETS.iter().map(|s| (*s).to_owned()).collect(),
            accept_queue_floor: 100.0,
            accept_trend_s: ACCEPT_TREND_S,
            accept_start_grace_s: ACCEPT_START_GRACE_S,
            attempt_age_max_s: {
                const ATTEMPT_AGE_MAX_S: f64 = 1800.0;
                ATTEMPT_AGE_MAX_S
            },
            deadline_window_s: DEADLINE_WINDOW_S,
            deadline_share_pct: DEADLINE_SHARE_PCT,
            deadline_min_count: DEADLINE_MIN_COUNT,
            store_open_steps_max_pct: STORE_OPEN_STEPS_MAX_PCT,
            store_pages_max_pct: {
                const STORE_PAGES_MAX_PCT: f64 = 80.0;
                STORE_PAGES_MAX_PCT
            },
            hook_recent_window_s: super::hook_bar::HOOK_RECENT_WINDOW_S,
            hook_recent_min_calls: 100,
            stall: super::stall::StallSettings::read(values)?,
            discard_guard_enabled: get("stack.hub.discard_guard_enabled")?.as_bool().unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool("stack.hub.discard_guard_enabled")),
            discard: crate::work_passes::checks::DiscardConfig {
                sustained_s: DISCARD_SUSTAINED_S,
                psi_pct: DISCARD_PSI_PCT,
                fstrim_sustained_s: FSTRIM_SUSTAINED_S,
            },
            discard_probe_timeout_s: DISCARD_PROBE_TIMEOUT_S,
            andon: AndonConfig {
                enabled: {
                    /// Whether the stack hook-regression andon stop is enabled.
                    const STACK_ANDON_ENABLED: bool = true;
                    STACK_ANDON_ENABLED
                },
                readings: ANDON_READINGS,
                lift_s: 60.0,
                look_s: num("stack.look_s")?,
                rooms: words("stack.andon.rooms")?.unwrap_or_default(),
                exempt_seats: words("stack.andon.exempt_seats")?.unwrap_or_default(),
                integrator_seat: crate::settings::timed_value(
                    values,
                    "seats.integrator_seat",
                    crate::settings::now_secs(),
                )?
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            },
            dead_trigger_ignore: words(crate::dead_trigger::DEAD_TRIGGER_IGNORE_KEY)?.unwrap_or_default(),
        })
    }

    /// Every named default.
    pub fn defaults() -> LookSettings {
        LookSettings::read(&Map::new()).expect("the named defaults are within their own bounds")
    }

    /// The settings file under `state_root` as it reads now (a whole file that does not read is every default, as at start);
    /// only the look's own keys are judged, so a bad value of another duty's key never stops the look.
    pub fn load(state_root: &Path) -> Result<LookSettings, String> {
        LookSettings::read(&file_values(state_root))
    }

    fn pane_rules(&self) -> Vec<(&str, u64)> {
        self.pane_slices
            .iter()
            .filter_map(|entry| {
                let (pattern, n) = entry.split_once('=').unwrap_or((entry.as_str(), ""));
                let weight = if n.is_empty() { self.weight } else { n.parse().ok()? };
                (pattern.ends_with(".slice")
                    && !pattern.contains('/')
                    && !pattern.starts_with('-')
                    && (1..=10_000).contains(&weight))
                    .then_some((pattern, weight))
            })
            .collect()
    }

    fn pane_want(&self, slice: &str) -> Option<(u64, Option<u64>)> {
        (slice.ends_with(".slice") && !slice.contains('/') && !slice.starts_with('-'))
            .then(|| self.pane_rules().into_iter().find(|(p, _)| fnmatch_case(slice, p)).map(|(_, w)| (w, self.pane_high)))
            .flatten()
    }

    fn named(&self, slice: &str) -> bool {
        self.pane_want(slice).is_some()
    }

    /// (memory.high bytes or None, io weight or None) from `box_weight.tool_memory_high_mb` and `box_weight.tool_io_weight`.
    pub fn tool_want(&self) -> (Option<u64>, Option<u64>) {
        let high = (self.tool_memory_high_mb > 0).then(|| self.tool_memory_high_mb.saturating_mul(1_048_576));
        let io = (self.tool_io_weight > 0).then_some(self.tool_io_weight);
        (high, io)
    }

    /// Whether a unit name is a tool call's scope (`TOOL_SCOPES` globs, rejecting path traversal or leading `-`).
    pub fn is_tool_scope(&self, name: &str) -> bool {
        name.ends_with(".scope")
            && !name.contains('/')
            && !name.starts_with('-')
            && self.tool_scopes.iter().any(|g| !g.is_empty() && fnmatch_case(name, g))
    }
}

// -- Readers ----------------------------------------------------------------------------------------------------------

pub(super) fn read(path: &Path) -> io::Result<String> {
    fleetd_infra::fs::read_no_follow(path, READ_MAX, false).map(|(b, _)| String::from_utf8_lossy(&b).into_owned())
}

/// A file's text, or None when it does not read: UNKNOWN to every caller.
pub(super) fn text(path: &Path) -> Option<String> {
    read(path).ok()
}

pub fn user_manager(roots: &Roots) -> Option<PathBuf> {
    let raw = text(&roots.proc.join("self").join("cgroup"))?;
    let unified: Vec<&str> = raw.lines().filter_map(|l| l.strip_prefix("0::")).collect();
    let [line] = unified.as_slice() else { return None };
    let line = line.strip_prefix('/')?;
    let parts: Vec<&str> = line.split('/').filter(|p| !p.is_empty()).collect();
    let manager = |p: &&str| {
        p.strip_prefix("user@")
            .and_then(|r| r.strip_suffix(".service"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let end = match parts.iter().position(|p| *p == "agents.slice") {
        Some(at) => at,
        None => parts.iter().position(manager)? + 1,
    };
    if parts[..end].iter().any(|&p| p == "." || p == "..") {
        return None;
    }
    Some(
        parts[..end]
            .iter()
            .fold(roots.sys.join("fs").join("cgroup"), |d, p| d.join(p)),
    )
}

fn pids(unit: &Path) -> Option<Vec<u32>> {
    let mut got = text(&unit.join("cgroup.procs"))?
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<Vec<u32>, _>>()
        .ok()?;
    got.sort_unstable();
    Some(got)
}

/// Disk (read, written) bytes of one process from ONE read of its io file, each None where it does not read.
fn io_counters(proc: &Path, pid: u32) -> (Option<u64>, Option<u64>) {
    let raw = text(&proc.join(pid.to_string()).join("io")).unwrap_or_default();
    fleetd_infra::proc::disk_io(&raw)
}

fn kb(proc: &Path, pid: u32, leaf: &str, key: &str) -> Option<u64> {
    let raw = text(&proc.join(pid.to_string()).join(leaf))?;
    let line = raw
        .lines()
        .find(|l| l.strip_prefix(key).is_some_and(|r| r.starts_with(':')))?;
    match line.split_whitespace().collect::<Vec<_>>().as_slice() {
        [_, n, "kB"] => n.parse().ok(),
        _ => None,
    }
}

fn start_ticks_of(proc: &Path, pid: u32) -> Option<u64> {
    stat_fields_of(proc, pid).map(|f| f.0)
}

/// `(start ticks, utime+stime ticks)` of one process from the ONE `/proc/<pid>/stat` read: field 22 beside fields 14 and 15.
fn stat_fields_of(proc: &Path, pid: u32) -> Option<(u64, Option<u64>, Option<u64>)> {
    let raw = text(&proc.join(pid.to_string()).join("stat"))?;
    let fields = raw.rsplit_once(')')?.1.split_whitespace().collect::<Vec<_>>();
    let tick = |nth: usize| fields.get(nth).and_then(|v| v.parse::<u64>().ok());
    let start = tick(19)?;
    let cpu = match (tick(11), tick(12)) {
        (Some(u), Some(s)) => Some(u.saturating_add(s)),
        _ => None,
    };
    Some((start, cpu, tick(1)))
}

/// The script one process runs: argv[1] of `/proc/<pid>/cmdline` when the process is given a path, else its own program.
fn script_of(proc: &Path, pid: u32) -> Option<String> {
    let raw = text(&proc.join(pid.to_string()).join("cmdline")).unwrap_or_default();
    let argv: Vec<&str> = raw.split('\0').filter(|a| !a.is_empty()).collect();
    let base = |p: &str| {
        std::path::Path::new(p)
            .file_name()
            .map_or_else(|| p.to_owned(), |n| n.to_string_lossy().into_owned())
    };
    argv.get(1)
        .filter(|p| p.starts_with('/'))
        .map(|p| base(p))
        .or_else(|| argv.first().map(|p| base(p)))
}

pub(crate) fn sample_uptime(proc: &Path) -> Option<f64> {
    text(&proc.join("uptime"))?
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn identities(proc: &Path, pids: &[u32]) -> Option<Vec<(u32, u64)>> {
    pids.iter()
        .map(|&pid| Some((pid, start_ticks_of(proc, pid)?)))
        .collect()
}

/// (read, written) bytes of a cgroup's `io.stat`, summed over its devices; None when it does not read.
fn cgroup_io(unit: &Path) -> Option<(u64, u64)> {
    let raw = text(&unit.join("io.stat"))?;
    let of = |key: &str| raw.split_whitespace().filter_map(|w| w.strip_prefix(key)?.parse::<u64>().ok()).sum();
    Some((of("rbytes="), of("wbytes=")))
}

fn sum(parts: &[Option<u64>], stable: bool) -> Option<u64> {
    stable.then(|| parts.iter().copied().sum::<Option<u64>>()).flatten()
}

pub fn sample_residents(
    manager: &Path,
    proc: &Path,
    look: &LookSettings,
    smaps: bool,
) -> Option<BTreeMap<String, ResidentUnitSample>> {
    if !is_safe_rel_path(&look.resident_slice) {
        return None;
    }
    let slice = manager.join(&look.resident_slice);
    let mut names: Vec<String> = std::fs::read_dir(&slice)
        .ok()?
        .filter_map(|e| e.ok().filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))?.file_name().into_string().ok())
        .collect();
    names.sort();
    let mut out = BTreeMap::new();
    for name in names
        .into_iter()
        .filter(|n| look.resident_units.iter().any(|p| fnmatch_case(n, p)))
    {
        let unit = slice.join(&name);
        let Some(ps) = pids(&unit) else {
            out.insert(
                name,
                ResidentUnitSample {
                    identity: None,
                    read_bytes: None,
                    rss_kb: None,
                    smaps_rss_kb: None,
                    write_bytes: None,
                    cgroup_io: cgroup_io(&unit),
                    procs: Some(BTreeMap::new()),
                    proc_io: Some(BTreeMap::new()),
                    own_cpu: Some(BTreeMap::new()),
                    proc_cpu: Some(BTreeMap::new()),
                },
            );
            continue;
        };
        if ps.is_empty() {
            continue;
        }
        let identity = identities(proc, &ps);
        let mut procs = BTreeMap::new();
        let mut proc_io = BTreeMap::new();
        let mut proc_cpu = BTreeMap::new();
        let mut own_cpu = BTreeMap::new();
        let mut read_bytes = Vec::with_capacity(ps.len());
        let mut write_bytes = Vec::with_capacity(ps.len());
        let mut rss = Vec::with_capacity(ps.len());
        let mut smaps_rows = Vec::with_capacity(ps.len());
        for (idx, &p) in ps.iter().enumerate() {
            let before = identity
                .as_ref()
                .and_then(|ids| ids.get(idx).map(|&(_, start)| start))
                .or_else(|| start_ticks_of(proc, p));
            // Off this process the kernel's sum with its finished children comes: they have their own line. Read before the sum,
            // so a child that ends in between never takes the counter back.
            let kids = if p == std::process::id() && proc == Path::new("/proc") { fleetd_infra::child::reaped_io() } else { (0, 0) };
            let (rc, wc) = io_counters(proc, p);
            let (rc, wc) = (rc.map(|v| v.saturating_sub(kids.0)), wc.map(|v| v.saturating_sub(kids.1)));
            let vmrss = kb(proc, p, "status", "VmRSS");
            let smaps_rss = if smaps { kb(proc, p, "smaps_rollup", "Rss") } else { None };
            read_bytes.push(rc);
            write_bytes.push(wc);
            rss.push(vmrss);
            smaps_rows.push(smaps_rss);
            if let Some(start) = before {
                let seen = stat_fields_of(proc, p);
                if seen.map(|f| f.0) == Some(start) {
                    procs.insert((p, start), (vmrss, smaps_rss));
                    proc_io.insert((p, start), (rc, wc));
                    // A parent outside the unit: the resident itself, not one of its children.
                    if let Some((_, cpu, Some(parent))) = seen {
                        if !ps.iter().any(|&q| u64::from(q) == parent) {
                            own_cpu.insert((p, start), (cpu, None));
                        }
                    }
                    // The process that takes this look is the front itself, never one of its own children.
                    if p != std::process::id() {
                        if let Some(script) = script_of(proc, p) {
                            proc_cpu.insert((p, start), (script, seen.and_then(|f| f.1)));
                        }
                    }
                }
            }
        }
        let stable = identity.is_some() && pids(&unit).as_ref() == Some(&ps) && identities(proc, &ps) == identity;
        out.insert(
            name,
            ResidentUnitSample {
                identity: identity.filter(|_| stable),
                read_bytes: sum(&read_bytes, stable),
                rss_kb: sum(&rss, stable),
                smaps_rss_kb: sum(&smaps_rows, stable),
                write_bytes: sum(&write_bytes, stable),
                cgroup_io: cgroup_io(&unit),
                procs: Some(procs),
                proc_io: Some(proc_io),
                proc_cpu: Some(proc_cpu),
                own_cpu: Some(own_cpu),
            },
        );
    }
    Some(out)
}

pub fn sample_service_slice(manager: Option<&Path>, look: &LookSettings) -> ServiceSliceReading {
    let slice = look.resident_slice.clone();
    if !is_safe_rel_path(&slice) {
        return ServiceSliceReading {
            slice,
            cpu_idle: None,
            cpu_weight: None,
            why: Some("resident slice is not a valid relative cgroup path".into()),
        };
    }
    let Some(manager) = manager else {
        return ServiceSliceReading {
            slice,
            cpu_idle: None,
            cpu_weight: None,
            why: Some("user manager cgroup unreadable (/proc/self/cgroup)".into()),
        };
    };
    let dir = manager.join(&slice);
    let cpu_idle = text(&dir.join("cpu.idle")).and_then(|t| t.trim().parse::<u64>().ok());
    let cpu_weight = text(&dir.join("cpu.weight")).and_then(|t| t.trim().parse::<u64>().ok());
    let why = match (cpu_idle, cpu_weight) {
        (Some(_), Some(_)) => None,
        (None, None) => Some(format!("{slice} cpu.idle and cpu.weight unreadable")),
        (None, Some(_)) => Some(format!("{slice} cpu.idle unreadable")),
        (Some(_), None) => Some(format!("{slice} cpu.weight unreadable")),
    };
    ServiceSliceReading { slice, cpu_idle, cpu_weight, why }
}

pub fn pane_line(path: &Path) -> (PropValue, PropValue, PropValue) {
    let cpu = text(&path.join("cpu.weight"))
        .and_then(|t| t.trim().parse().ok())
        .map_or(PropValue::Unread, PropValue::Num);
    let io = match read(&path.join("io.weight")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => PropValue::Absent,
        Err(_) => PropValue::Unread,
        Ok(t) => t
            .lines()
            .find_map(|l| match l.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["default", n] => n.parse().ok(),
                _ => None,
            })
            .map_or(PropValue::Unread, PropValue::Num),
    };
    let high = match text(&path.join("memory.high")).as_deref().map(str::trim) {
        Some("max") => PropValue::Max,
        Some(w) => w.parse().map_or(PropValue::Unread, PropValue::Num),
        None => PropValue::Unread,
    };
    (cpu, io, high)
}

pub fn sample_pane_slices(manager: &Path, look: &LookSettings) -> Vec<PaneSliceReading> {
    let rules = look.pane_rules();
    let Ok(dir) = std::fs::read_dir(manager) else {
        return Vec::new();
    };
    let mut names: Vec<String> = dir
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".slice") && !n.starts_with('-'))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|name| {
            let &(_, want) = rules.iter().find(|(p, _)| fnmatch_case(&name, p))?;
            let (cpu, io, memory_high) = pane_line(&manager.join(&name));
            Some(PaneSliceReading {
                name,
                want,
                cpu,
                io,
                memory_high,
                want_high: look.pane_high,
            })
        })
        .collect()
}

fn judged(s: &PaneSliceReading) -> Vec<JudgedProp> {
    pane_judged(
        (s.want, s.want_high),
        (s.cpu.clone(), s.io.clone(), s.memory_high.clone()),
    )
}

pub fn tool_line(path: &Path) -> (PropValue, PropValue) {
    let high = match text(&path.join("memory.high")).as_deref().map(str::trim) {
        Some("max") => PropValue::Max,
        Some(w) => w.parse().map_or(PropValue::Unread, PropValue::Num),
        None => PropValue::Unread,
    };
    let io = match read(&path.join("io.weight")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => PropValue::Absent,
        Err(_) => PropValue::Unread,
        Ok(t) => t
            .lines()
            .find_map(|l| match l.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["default", n] => n.parse().ok(),
                _ => None,
            })
            .map_or(PropValue::Unread, PropValue::Num),
    };
    (high, io)
}

/// True when a directory entry is provably empty of child directories (`st_nlink == 2`: only `.` and `..`).
/// Filesystems that do not track subdir link counts report `st_nlink < 2` (e.g. 1) and are never skipped;
/// unreadable metadata is never skipped.
pub(super) fn slice_has_no_children(entry: &std::fs::DirEntry) -> bool {
    use std::os::unix::fs::MetadataExt;
    entry.metadata().ok().is_some_and(|m| m.is_dir() && m.nlink() == 2)
}

pub fn sample_tool_scopes(manager: &Path, look: &LookSettings) -> Vec<ToolScopeReading> {
    sample_agents_scopes(manager, look, false).0
}

/// Single-pass walk of `<manager>/agents.slice` (up to `TOOL_DEPTH` slices deep) collecting both tool call scope lines
/// (`sample_tool_scopes`) and `fleet-call-*.scope` `cpu.stat` (`hub::sample_calls`) while pruning empty sub-slices
/// (`st_nlink == 2`). Halves cgroup traversal on every `stack-hub` look and skips idle seat slices with 0 child scopes.
fn sample_agents_scopes(
    manager: &Path,
    look: &LookSettings,
    walk_calls: bool,
) -> (Vec<ToolScopeReading>, Option<BTreeMap<String, u64>>) {
    let want_tools = !look.tool_scopes.is_empty();
    if !want_tools && !walk_calls {
        return (Vec::new(), None);
    }
    let agents = manager.join("agents.slice");
    if !agents.is_dir() {
        return (Vec::new(), None);
    }
    let mut tools = Vec::new();
    let mut usec = walk_calls.then(BTreeMap::new);
    let mut stack = vec![(agents, 0usize)];
    while let Some((at, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let raw_name = entry.file_name();
            let lossy = raw_name.to_string_lossy();
            if lossy.ends_with(".scope") {
                let p = entry.path();
                if let Some(name) = want_tools
                    .then(|| raw_name.to_str())
                    .flatten()
                    .filter(|n| look.is_tool_scope(n))
                {
                    let (high, io) = tool_line(&p);
                    tools.push(ToolScopeReading {
                        name: name.to_owned(),
                        path: p.to_string_lossy().into_owned(),
                        high,
                        io,
                    });
                }
                if let Some(map) = usec.as_mut().filter(|_| lossy.starts_with("fleet-call-")) {
                    let used = text(&p.join("cpu.stat")).and_then(|t| {
                        t.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse::<u64>().ok())
                    });
                    if let Some(n) = used {
                        map.insert(p.to_string_lossy().into_owned(), n);
                    }
                }
            } else if lossy.ends_with(".slice") && depth < TOOL_DEPTH && !slice_has_no_children(&entry) {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    tools.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    (tools, usec)
}

// -- The held reading -------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeatMark {
    pub since: f64,
    pub ask: bool,
    pub stop: bool,
    pub asked_spawners: BTreeSet<(u64, u64)>,
    pub stopped_spawners: BTreeSet<(u64, u64)>,
}

/// A seat cgroup's births ask that is not answered yet, over however many runs: when it was asked, its last look at or
/// over the bar, whether its lead was told, and what it started over the looks at or over the bar since.
#[derive(Clone, Debug, Default)]
pub struct SeatAsk {
    pub at: f64,
    pub over: f64,
    pub told: bool,
    pub looks: u64,
    pub kinds: births::Kinds,
}

/// Debug-printable wrapper around `births::Mains` so `Hub` keeps `#[derive(Debug)]` (matching `LandRoutes`).
#[derive(Clone)]
struct SeatMains(births::Mains);

impl std::fmt::Debug for SeatMains {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SeatMains(..)")
    }
}

/// What the latest look read, for the items, the obligations' discharges and the remedy.
#[derive(Debug, Default)]
pub struct Hub {
    /// The latest look's instant (seconds since the epoch) and the settings it read under; None before the first.
    pub at: Option<f64>,
    pub settings: Option<LookSettings>,
    pub residents: ResidentState,
    pub manager: Option<PathBuf>,
    pub panes: Vec<PaneSliceReading>,
    pub tools: Vec<ToolScopeReading>,
    /// The machine's reading: load, pressure, memory, disk, the hook p99 (hub.rs).
    pub reading: HubReading,
    /// The fleet service slice's live `cpu.idle` and `cpu.weight` (`fleet service slice class`).
    pub service_slice: ServiceSliceReading,
    /// Mounted periodic passes on the bones clock (`timed passes`); `None` when unbound.
    pub timed_passes: Option<Vec<TimedPass>>,
    /// Console tailnet ("phone") listener status (`phone door`); `None` when unbound.
    pub phone_door: Option<PhoneDoorStatus>,
    /// Console page warm draw timings & overweight entries (`console pages`); `None` when unbound.
    pub console_pages: Option<Vec<ConsolePageSample>>,
    /// Latest discard/fstrim guard sample and verdict (`discard/fstrim activity`); `None` when unbound or off.
    pub discard_sample: Option<crate::work_passes::checks::DiscardSample>,
    pub discard_verdict: Option<crate::work_passes::checks::DiscardVerdict>,
    /// Selected-culture skills coverage reading (`skills`); `None` when unbound.
    pub skills: Option<SkillsSnapshot>,
    /// Why the latest look did not read, or an obligation it could not open.
    pub error: Option<String>,
    /// The bones clock's own cost over `bones.cost.window_s` as the latest look read it (hub.rs `clock_cost`).
    pub clock: Option<CostWindow>,
    pub wake_error: Option<String>,
    /// The latest look's task births: the counter ring, its rates and the slice a look over the bar took (births.rs).
    pub births: Option<Births>,
    pub storm: Option<Storm>,
    /// What the look read at the held storm's first look: its onset, the births item and the slice that look took.
    pub storm_read: Option<(i64, StackItem, Option<births::Slice>)>,
    pub seat_births: BTreeMap<String, SeatMark>,
    /// The seat bar's unanswered asks by seat cgroup. In memory only: a restart asks again and waits again.
    pub seat_asks: BTreeMap<String, SeatAsk>,
    last: Option<BTreeMap<String, ResidentUnitSample>>,
    onsets: BTreeMap<String, i64>,
    /// The weight and memory.high the remedy set under a slice's onset: one that wants another starts a new onset (offs).
    weighed: BTreeMap<String, (u64, Option<u64>)>,
    /// One look's remedy writes share the 5 s pane pass budget: (the look, what its writes have left).
    pass: Option<(f64, Duration)>,
    /// Each off tool scope's onset: one episode keeps one `tool-weigh` obligation.
    tool_onsets: BTreeMap<String, i64>,
    /// What each live tool scope's seat was told of its memory line (toolcall.rs).
    tool_calls: BTreeMap<String, toolcall::CallMark>,
    /// One look's `tool-weigh` writes share `box_weight.tool_pass_s`: (the look, what its writes have left).
    tool_pass: Option<(f64, Duration)>,
    /// Live reader for the front's oldest running write attempt, bound once the front starts.
    attempt_reader: Option<super::deadlines::AttemptRead>,
    /// Whether a cited task holds a land breach's next notice (wake.rs), bound by the front over duty 8's record.
    pub(super) land_routes: Option<super::wake::LandRoutes>,
    /// Live seat-main PID reader (duty 2's seat census) so `births::seat_runs` excludes a seat's own main harness process from being flagged as a per-parent loop.
    seat_mains: Option<SeatMains>,
    pub accept: super::acceptq::AcceptState,
    pub deadlines: super::deadlines::DeadlineState,
    /// What each part of the latest look spent of its thread, CPU-dearest first, as the layers look says of its own.
    pub costs: Vec<SourceCost>,
    /// The layers above the hub as the layers look last read them (layers.rs, on `timer:kernel:tick:stack-fab`).
    pub layers: super::layers::LayerReads,
    /// Desktop-stall receipt reading (`timer-wake p99`, `keystroke echo`; stall.rs).
    pub(crate) stall: super::stall::StallReading,
    /// The front's store opening recorded at start (`store_items`, mod.rs).
    pub store_opening: Option<super::StoreOpening>,
    /// Sole native front's hook tail summary (`hook_bar`, hook_bar.rs).
    pub hook_tail: Option<super::NativeFronts>,
    pub andon: Option<AndonHeld>,
}

pub type Held = Arc<Mutex<Hub>>;

pub type AndonHeld = Arc<Mutex<Andon>>;

/// Bind the live front's oldest-running-attempt reader so each hub look judges `running attempts`
/// against the 1800 s hung-attempt age bar.
pub fn bind_attempt_reader(hub: &Held, reader: super::deadlines::AttemptRead) {
    hold(hub).attempt_reader = Some(reader);
}

/// Bind the reader of the tasks that answer a land breach, so the stack wake waits for a routed cure.
pub fn bind_land_routes(hub: &Held, routes: super::wake::LandRoutes) {
    hold(hub).land_routes = Some(routes);
}

/// Bind the live seat-main PID reader (duty 2's seat census) so the per-parent births brake excludes each seat's own
/// main harness process from being flagged as a loop while still catching child loops beneath it.
pub fn bind_seat_mains(hub: &Held, mains: births::Mains) {
    hold(hub).seat_mains = Some(SeatMains(mains));
}

impl Hub {
    /// The measured land legs as the layers look last read them ([`super::layers::land_measures`]).
    pub(super) fn land_measures(&self) -> BTreeMap<String, f64> {
        super::layers::land_measures(&self.layers)
    }

    pub fn items(&self, now: f64) -> Vec<StackItem> {
        let (Some(at), Some(look)) = (self.at, &self.settings) else {
            return vec![StackItem::new(
                "hub reading",
                LayerState::Unmeasured,
                "no reading yet (the stack-hub look has not run)",
                "-",
            )];
        };
        let mut out = if now - at > 4.0 * look.look_s {
            vec![StackItem::new(
                "hub reading",
                LayerState::Broken,
                format!(
                    "last read {} ago: the stack-hub look has not run since",
                    fleetd_infra::time::ago_words(now - at)
                ),
                format!("read within {}s (4 x stack.look_s)", super::fmt_g(4.0 * look.look_s)),
            )]
        } else {
            let mut items = hub::hub_items(&look.bars, &self.reading);
            if let Some(native) = &self.hook_tail {
                let hbs = super::HookBarSettings {
                    recent_window_s: look.hook_recent_window_s,
                    recent_min_calls: look.hook_recent_min_calls,
                    steady_min_calls: look.bars.hook_min_calls as u64,
                    bar_ms: look.bars.hook_p99_ms,
                };
                if let Some(bar) = super::hook_bar(&hbs, &super::HookReading { tail: None, native: Some(native) }) {
                    if let Some(legacy) = items.iter_mut().find(|i| i.item == "hook p99") {
                        legacy.reading.push_str(" (legacy call-count ring)");
                    }
                    items.push(StackItem::new(
                        "hook steady-state p99",
                        bar.state,
                        bar.text,
                        format!("< {}ms", super::fmt_g(bar.bar_ms)),
                    ));
                }
            }
            items.extend(hub::discard_guard_item(
                look.discard_guard_enabled,
                &look.discard,
                self.discard_sample.as_ref(),
                self.discard_verdict.as_ref(),
            ));
            items.extend(super::stall::items(&look.stall, &self.stall, now));
            items.extend(super::store_items(
                self.store_opening,
                look.store_open_steps_max_pct,
                look.store_pages_max_pct,
            ));
            items.extend(self.residents.items(&look.residents));
            if let Some(b) = &self.births {
                let born = births::items(&look.births, b, &items);
                items.extend(born);
            }
            let mut clock = hub::clock_items(self.clock.as_ref(), &look.cost);
            if let Some(job) = clock.iter_mut().find(|i| i.reading.starts_with(super::layers::LOOK)) {
                if !self.layers.costs.is_empty() {
                    let dear: Vec<String> = self.layers.costs.iter().take(5).map(|c| format!("{} {:.0}ms", c.source, c.cpu_ms)).collect();
                    let mut readers: Vec<(&'static str, u64)> = self.layers.costs.iter()
                        .filter_map(|c| c.read_bytes.map(|b| (c.source, b)))
                        .collect();
                    readers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
                    let mut suffix = format!("; its latest look: {}", dear.join(", "));
                    if !readers.is_empty() {
                        let reads = readers.iter().take(5)
                            .map(|(s, b)| format!("{s} {}", super::hub::fmt_read_bytes(*b)))
                            .collect::<Vec<_>>()
                            .join(", ");
                        suffix.push_str(&format!("; reads {reads}"));
                    }
                    job.reading.push_str(&suffix);
                }
            }
            if let Some(row) = clock.iter_mut().find(|i| i.reading.contains(LOOK)) {
                if !self.costs.is_empty() {
                    let dear: Vec<String> = self.costs.iter().take(5).map(|c| format!("{} {:.0}ms", c.source, c.cpu_ms)).collect();
                    row.reading.push_str(&format!("; {LOOK} latest look: {}", dear.join(", ")));
                }
            }
            items.extend(clock);
            items.push(hub::service_slice_item(look.slice_cpu_weight, &self.service_slice));
            items.push(hub::timed_passes_item(&look.bars, self.timed_passes.as_deref(), at));
            items.push(hub::phone_door_item(self.phone_door.as_ref()));
            items.push(hub::console_pages_item(&look.bars, self.console_pages.as_deref()));
            items.push(hub::skills_item(look.look_s, self.skills.as_ref(), now));
            items.extend(super::layers::seat_memory_leg(&self.layers, now));
            items
        };
        out.extend(pane_slice_items(look.look_s, at, &self.panes, now));
        let (want_high, want_io) = look.tool_want();
        out.extend(tool_scope_items(look.look_s, at, want_high, want_io, &self.tools, now));
        out.extend(super::acceptq::items(&self.accept, look, at));
        out.extend(super::deadlines::items(&self.deadlines, look, at));
        out
    }

    /// The hub under pressure as of `now`: its load, cpu, memory-pressure and free-memory items at or past their own
    /// `stack.hub.*` bars, as [`Hub::items`] judged them. None is a hub with room; Err names what did not read.
    pub fn pressure(&self, now: f64) -> Result<Option<String>, String> {
        const PRESSURE: [&str; 4] = ["load5 per core", "cpu pressure avg60", "memory pressure avg60", "memory available"];
        let items = self.items(now);
        if let Some(unread) = items.iter().find(|i| i.item == "hub reading") {
            return Err(format!("hub pressure: {}", unread.reading));
        }
        let gauges = || items.iter().filter(|i| PRESSURE.contains(&i.item.as_str()));
        if let Some(over) = gauges().find(|i| i.state == LayerState::Broken) {
            return Ok(Some(format!("the hub is under pressure: {} {} (bar {})", over.item, over.reading, over.bar)));
        }
        match gauges().find(|i| i.state == LayerState::Unmeasured) {
            Some(unread) => Err(format!("hub pressure: {} {}", unread.item, unread.reading)),
            None => Ok(None),
        }
    }

    /// Fold one look's `sample`, taken at `at` under `look`; true when what it read moved.
    pub fn absorb(&mut self, at: f64, look: LookSettings, sample: Sample) -> bool {
        let cores = sample
            .reading
            .cores
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
        let snap = ResidentSnapshot {
            at,
            cores,
            residents: sample.residents,
            call_usec: sample.call_usec,
            call_tracked: None,
            uptime_s: sample.uptime_s,
        };
        let check_changed = self.residents.check_ring.last().map(|(_, c)| c) != Some(&sample.check_children);
        let changed = self.at.is_none()
            || self.last != snap.residents
            || self.panes != sample.panes
            || self.tools != sample.tools
            || self.manager != sample.manager
            || self.reading != sample.reading
            || self.service_slice != sample.service_slice
            || self.stall != sample.stall
            || snap.call_usec.is_some()
            || check_changed;
        self.residents.derive(&snap, &look.residents);
        self.residents.derive_check_children(at, sample.check_children, &look.residents);
        self.last = snap.residents;
        self.at = Some(at);
        self.manager = sample.manager;
        self.panes = sample.panes;
        self.tools = sample.tools;
        self.reading = sample.reading;
        self.service_slice = sample.service_slice;
        self.stall = sample.stall;
        self.error = None;
        self.settings = Some(look);
        changed
    }

    fn state(&self, slice: &str) -> Option<PropJudge> {
        self.panes
            .iter()
            .find(|s| s.name == slice)
            .map(|s| boxweight_line_state(&judged(s)))
    }

    /// The slices to open an obligation for: each off one with its onset, while the watch is on.
    fn offs(&mut self, now: i64, watch: bool) -> Vec<(PaneSliceReading, i64)> {
        let held: BTreeMap<String, PropJudge> = self
            .panes
            .iter()
            .map(|s| (s.name.clone(), boxweight_line_state(&judged(s))))
            .collect();
        self.onsets
            .retain(|n, _| held.get(n).is_some_and(|s| *s != PropJudge::Ok));
        self.weighed.retain(|n, _| self.onsets.contains_key(n));
        if !watch {
            return Vec::new();
        }
        let off: Vec<PaneSliceReading> = self
            .panes
            .iter()
            .filter(|s| held.get(&s.name) == Some(&PropJudge::Off))
            .cloned()
            .collect();
        off.into_iter()
            .map(|s| {
                let at = self.onsets.entry(s.name.clone()).or_insert(now);
                // Set already, and now wanted otherwise: an obligation opens once per name, so under the old onset nothing would
                // set it again.
                if self.weighed.get(&s.name).is_some_and(|had| *had != (s.want, s.want_high)) {
                    self.weighed.remove(&s.name);
                    *at = now.max(*at + 1);
                }
                (s, *at)
            })
            .collect()
    }

    fn tool_state(&self, scope: &str) -> Option<PropJudge> {
        let (want_high, want_io) = self.settings.as_ref()?.tool_want();
        self.tools
            .iter()
            .find(|s| s.name == scope)
            .map(|s| boxweight_line_state(&tool_judged(want_high, want_io, s.high.clone(), s.io.clone())))
    }

    /// The tool scopes to open a `tool-weigh` obligation for: each off one with its onset, while `tool_watch` is on.
    fn tool_offs(&mut self, now: i64, watch: bool) -> Vec<(ToolScopeReading, i64)> {
        let Some((want_high, want_io)) = self.settings.as_ref().map(LookSettings::tool_want) else {
            return Vec::new();
        };
        let held: BTreeMap<String, PropJudge> = self
            .tools
            .iter()
            .map(|s| {
                (
                    s.name.clone(),
                    boxweight_line_state(&tool_judged(want_high, want_io, s.high.clone(), s.io.clone())),
                )
            })
            .collect();
        self.tool_onsets
            .retain(|n, _| held.get(n).is_some_and(|s| *s != PropJudge::Ok));
        if !watch {
            return Vec::new();
        }
        let off: Vec<ToolScopeReading> = self
            .tools
            .iter()
            .filter(|s| held.get(&s.name) == Some(&PropJudge::Off))
            .cloned()
            .collect();
        off.into_iter()
            .map(|s| {
                let at = *self.tool_onsets.entry(s.name.clone()).or_insert(now);
                (s, at)
            })
            .collect()
    }
}

// -- The look ---------------------------------------------------------------------------------------------------------

/// What one look read, before it is folded (`Hub::absorb`).
#[derive(Debug)]
pub struct Sample {
    pub manager: Option<PathBuf>,
    pub residents: Option<BTreeMap<String, ResidentUnitSample>>,
    pub panes: Vec<PaneSliceReading>,
    pub tools: Vec<ToolScopeReading>,
    pub call_usec: Option<BTreeMap<String, u64>>,
    pub reading: HubReading,
    pub service_slice: ServiceSliceReading,
    pub uptime_s: Option<f64>,
    pub(crate) stall: super::stall::StallReading,
    pub check_children: CheckChildrenSample,
}

pub fn sample(roots: &Roots, look: &LookSettings, hook: Option<&HookCalls>) -> Sample {
    sample_in(roots, look, hook, None, None, None, true, &mut Vec::new())
}

fn sample_in(
    roots: &Roots,
    look: &LookSettings,
    hook: Option<&HookCalls>,
    release_root: Option<&Path>,
    global_dir: Option<&Path>,
    state_root: Option<&Path>,
    smaps: bool,
    costs: &mut Vec<SourceCost>,
) -> Sample {
    let manager = user_manager(roots);
    let residents = match (&manager, look.resident_units.is_empty()) {
        (Some(m), false) => timed(costs, "residents", || sample_residents(m, &roots.proc, look, smaps)),
        _ => None,
    };
    let panes = timed(costs, "pane slices", || manager.as_deref().map(|m| sample_pane_slices(m, look)).unwrap_or_default());
    let (tools, call_usec) = timed(costs, "call scopes", || manager.as_deref().map_or((Vec::new(), None), |m| {
        if look.bars.call_walk {
            sample_agents_scopes(m, look, true)
        } else {
            (sample_tool_scopes(m, look), None)
        }
    }));
    let service_slice = sample_service_slice(manager.as_deref(), look);
    let uptime_s = sample_uptime(&roots.proc);
    let stall = timed(costs, "stall receipts", || super::stall::sample(&look.stall, release_root, global_dir, state_root));
    let mut check_children = CheckChildrenSample::from_rows(&fleetd_infra::child::check_children());
    check_children.own = fleetd_infra::child::reaped_io();
    Sample {
        reading: timed(costs, "machine gauges", || hub::sample_hub(roots, &look.bars, hook)),
        service_slice,
        manager,
        residents,
        panes,
        tools,
        call_usec,
        uptime_s,
        stall,
        check_children,
    }
}

/// Callback returning the front's store opening once the identity store has opened.
pub type StoreOpeningRead = Arc<dyn Fn() -> Option<super::StoreOpening> + Send + Sync>;

/// Callback returning the sole native front's hook tail reading for `hook steady-state p99`.
pub type HookTailRead = Arc<dyn Fn() -> super::NativeFronts + Send + Sync>;

pub fn andon_reading(reading: &HubReading, hook: Option<&HookCalls>, bars: &Bars, lift_s: f64) -> HookReading {
    let mut out = HookReading { bar_ms: Some(bars.hook_p99_ms), ..HookReading::default() };
    if let Some(p99_ms) = reading.hook_p99_ms {
        out.p99_ms = Some(p99_ms);
        out.state = Some(if p99_ms >= bars.hook_p99_ms { OVER } else { UNDER }.to_owned());
    }
    let walls = hook.map(|h| {
        let (age_now, calls) = h();
        calls
            .iter()
            .filter(|(at, _)| *at >= bars.hook_start_grace_s && age_now - *at <= lift_s)
            .map(|(_, w)| *w)
            .collect::<Vec<f64>>()
    });
    out.recent = Some(match walls {
        None => RecentHookReading::default(),
        Some(walls) => {
            let recent_p99 = p99(&walls);
            RecentHookReading {
                state: recent_p99.map(|p| if p >= bars.hook_p99_ms { OVER } else { UNDER }.to_owned()),
                window_s: Some(lift_s),
                p99_ms: recent_p99,
                count: walls.len(),
            }
        }
    });
    out
}

/// Reads the dead-trigger guard's verdicts for the hub layer: given the look's `hub.dead_trigger_ignore` list and the
/// bounded `systemctl --user` read timeout, returns `Ok(verdicts)` or `Err(why)` when the listing/show failed.
pub type DeadTriggersRead = Arc<
    dyn Fn(&[String], Duration) -> Result<Vec<crate::dead_trigger::TriggerVerdict>, String> + Send + Sync,
>;

/// The live user-manager dead-trigger reader, bound only on a live installed resident front.
pub fn live_dead_triggers() -> DeadTriggersRead {
    Arc::new(|ignore: &[String], timeout: Duration| crate::dead_trigger::read_live(ignore, timeout))
}

#[derive(Default)]
pub struct FrontRead {
    pub root: PathBuf,
    pub deadline_folder: Option<PathBuf>,
    pub listeners: Option<Arc<dyn Fn() -> io::Result<super::acceptq::ListenerTable> + Send + Sync>>,
    pub global_dir: Option<PathBuf>,
    pub release_root: Option<PathBuf>,
    pub store_opening: Option<StoreOpeningRead>,
    pub hook_tail: Option<HookTailRead>,
    pub phone_door: Option<PhoneDoorRead>,
    pub console_pages: Option<ConsolePagesRead>,
    pub discard_probe: Option<DiscardProbe>,
    pub skills_read: Option<SkillsRead>,
    pub dead_triggers: Option<DeadTriggersRead>,
    pub door_notes: Option<hub::DoorNotesRead>,
    /// The hook host's facts that passed their byte cap since it started.
    pub guard_facts_over: Option<Arc<dyn Fn() -> Vec<hub::GuardFactOver> + Send + Sync>>,
    /// Test-only override for resident unit patterns (`None` uses [`RESIDENT_UNITS`]).
    pub resident_units: Option<Vec<String>>,
    /// Test-only override for front accept-queue socket names (`None` uses [`ACCEPT_SOCKETS`]).
    pub accept_sockets: Option<Vec<String>>,
    /// Test-only override for accept-queue trend seconds (`None` uses [`ACCEPT_TREND_S`]).
    pub accept_trend_s: Option<f64>,
    /// Test-only override for ANDON consecutive slow readings (`None` uses [`ANDON_READINGS`]).
    pub andon_readings: Option<usize>,
    /// Test-only override for hub free-inode bar percent (`None` uses `INODES_FREE_MIN_PCT`).
    pub inodes_free_min_pct: Option<f64>,
    /// Test-only override for tool stall hold seconds (`None` uses [`TOOL_STALL_S`]).
    pub tool_stall_s: Option<f64>,
    /// Test-only override for seat births ask window seconds (`None` uses `BIRTHS_SEAT_WINDOW_S`).
    pub births_seat_window_s: Option<f64>,
    /// Test-only override for seat births stop seconds (`None` uses `BIRTHS_SEAT_STOP_S`).
    pub births_seat_stop_s: Option<f64>,
    /// Test-only override for seat births lead escalation seconds (`None` uses `BIRTHS_SEAT_LEAD_S`).
    pub births_seat_lead_s: Option<f64>,
}

type SettingsStamp = fleetd_infra::filecache::FileStamp;

fn settings_file_stamp(path: &Path) -> Option<SettingsStamp> {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| fleetd_infra::filecache::FileStamp::from_meta(&m))
}

/// Stat-keyed cache of parsed `<state_root>/settings.json` values so unchanged `stack-hub` looks skip
/// re-reading and parsing `settings.json` while `LookSettings::read` still evaluates live timed overrides.
#[derive(Default)]
struct SettingsCache {
    entry: Option<(SettingsStamp, Map<String, Value>)>,
}

impl SettingsCache {
    fn load(&mut self, state_root: &Path) -> Result<LookSettings, String> {
        let path = state_root.join("settings.json");
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => {
                let stamp = fleetd_infra::filecache::FileStamp::from_meta(&m);
                if let Some((_, values)) = self.entry.as_ref().filter(|(s, _)| *s == stamp) {
                    return LookSettings::read(values);
                }
                let values = file_values(state_root);
                let got = LookSettings::read(&values);
                self.entry = (settings_file_stamp(&path) == Some(stamp)).then_some((stamp, values));
                got
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.entry = None;
                LookSettings::read(&Map::new())
            }
            _ => {
                self.entry = None;
                LookSettings::load(state_root)
            }
        }
    }
}

struct Look {
    state_root: PathBuf,
    roots: Roots,
    hub: Held,
    hook: Option<HookCalls>,
    /// The clock's own cost (hub.rs `clock_cost` over `Bones::job_costs`); None reads no clock item.
    cost: Option<CostRead>,
    /// Mounted periodic passes off the bones clock book (`Bones::timed_passes`).
    passes: Option<TimedPassesRead>,
    seat_of: Option<SeatOf>,
    births_slice: Option<births::SliceFn>,
    opener: Opener,
    duties: crate::holder::Duties,
    pending_rises: PendingRises,
    /// The guard facts over their cap whose page is opened.
    told_facts: std::collections::BTreeSet<String>,
    open: Option<Opener>,
    front: Option<FrontRead>,
    andon: AndonHeld,
    /// Stat-keyed parsed `settings.json` cache so unchanged looks skip re-reading/parsing `settings.json`.
    settings_cache: SettingsCache,
    /// The read of the busiest processes a look over a CPU bar started, on its own thread (births.rs `busiest`).
    busiest: Option<std::thread::JoinHandle<()>>,
    hook_state_root: Option<PathBuf>,
    helper_line: Option<HelperLine>,
}

/// Offers one helper of `seat` a line under `key` (the scope's obligation id), or takes it back with `None`.
pub type HelperLine = Arc<dyn Fn(&str, &str, &str, Option<&str>) -> io::Result<bool> + Send + Sync>;

impl Look {
    /// Starts one read of the busiest processes; its names land in the held reading while that is still broken. One
    /// read at a time: a look that finds the last one unfinished starts none.
    fn read_busiest(&mut self, s: &BirthsSettings) {
        if s.slice_s <= 0.0 || self.busiest.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let (proc, held, s) = (self.roots.proc.clone(), Arc::clone(&self.hub), s.clone());
        let started = std::thread::Builder::new().name("stack-busiest".into()).spawn(move || {
            fleetd_infra::dutyio::fold("stack-busiest", || {
                let got = births::busiest(&proc, &s);
                let mut hub = hold(&held);
                if hub.settings.as_ref().is_some_and(|l| hub::cpu_broken(&l.bars, &hub.reading)) {
                    hub.reading.busiest = Some(got);
                }
            });
        });
        match started {
            Ok(thread) => self.busiest = Some(thread),
            Err(e) => hold(&self.hub).reading.busiest = Some(Err(format!("no thread to read them on: {e}"))),
        }
    }
}

impl Body for Look {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let mut look = match self.settings_cache.load(&self.state_root) {
            Ok(l) => l,
            Err(why) => {
                let held = hold(&self.hub)
                    .settings
                    .as_ref()
                    .map_or(LookSettings::defaults().look_s, |s| s.look_s);
                ctx.wake_in(safe_duration_secs(held));
                hold(&self.hub).error = Some(why.clone());
                return Outcome::Failed(why);
            }
        };
        if let Some(front) = &self.front {
            if let Some(units) = &front.resident_units {
                look.resident_units = units.clone();
            }
            if let Some(sockets) = &front.accept_sockets {
                look.accept_sockets = sockets.clone();
            }
            if let Some(trend) = front.accept_trend_s {
                look.accept_trend_s = trend;
            }
            if let Some(readings) = front.andon_readings {
                look.andon.readings = readings;
            }
            if let Some(inodes) = front.inodes_free_min_pct {
                look.bars.inodes_free_min_pct = inodes;
            }
            if let Some(stall_s) = front.tool_stall_s {
                look.tool_call.held_s = stall_s;
            }
            if let Some(w) = front.births_seat_window_s {
                look.births.seat_window_s = w;
            }
            if let Some(s) = front.births_seat_stop_s {
                look.births.seat_stop_s = s;
            }
            if let Some(l) = front.births_seat_lead_s {
                look.births.seat_lead_s = l;
            }
        }
        ctx.wake_in(safe_duration_secs(look.look_s));
        let at = secs(ctx.now);
        let release_root = self.front.as_ref().and_then(|f| f.release_root.as_deref());
        let global_dir = self.front.as_ref().and_then(|f| f.global_dir.as_deref());
        let smaps = hold(&self.hub).residents.smaps_due(at, &look.residents);
        let mut costs = Vec::new();
        let mut got = sample_in(&self.roots, &look, self.hook.as_ref(), release_root, global_dir, Some(&self.state_root), smaps, &mut costs);
        got.reading.disk_runways = timed(&mut costs, "disk runways", || global_dir.and_then(|g| super::runway::read(g, &look.bars.disk_paths, at)));
        if let Some(read) = self.front.as_ref().and_then(|f| f.dead_triggers.as_ref()) {
            got.reading.dead_triggers = Some(timed(&mut costs, "dead triggers", || read(&look.dead_trigger_ignore, crate::settings::UNITS_READ_TIMEOUT)));
        }
        got.reading.door_notes = timed(&mut costs, "door notes", || self.front.as_ref().and_then(|f| f.door_notes.as_ref()).map(|read| read()));
        got.reading.guard_facts_over = timed(&mut costs, "guard facts", || self.front.as_ref().and_then(|f| f.guard_facts_over.as_ref()).map(|read| read()));
        // A fact over its cap is one guard gone blind: its keeper hears of it once per fact and live release. The key
        // carries both, so a restart of one release says nothing twice.
        let version = release_root.and_then(Path::file_name).map_or_else(|| "unreleased".into(), |n| n.to_string_lossy().into_owned());
        let mut untold = Vec::new();
        for over in got.reading.guard_facts_over.iter().flatten().filter(|o| !self.told_facts.contains(&o.fact)) {
            let lead = || super::wake::WakeSettings::load(&self.state_root).seat().map(str::to_owned);
            match over.keeper.clone().or_else(lead) {
                Some(seat) => untold.push((over.fact.clone(), guard_fact_page(over, &seat, &version, ctx.now))),
                None => hold(&self.hub).error = Some(format!("{}: over its cap, and no keeper or lead seat is named", over.fact)),
            }
        }
        for (fact, ob) in untold {
            match self.opener.obligate(ob) {
                Ok(_) => _ = self.told_facts.insert(fact),
                Err(e) => hold(&self.hub).error = Some(format!("{fact}: {e}")),
            }
        }
        let store_opening = self.front.as_ref().and_then(|f| f.store_opening.as_ref()).and_then(|r| r());
        let hook_tail = self.front.as_ref().and_then(|f| f.hook_tail.as_ref()).map(|r| r());
        let phone_door = self.front.as_ref().and_then(|f| f.phone_door.as_ref()).and_then(|r| r());
        let console_pages = self.front.as_ref().and_then(|f| f.console_pages.as_ref()).and_then(|r| r());
        let before_discard = hold(&self.hub).discard_sample.clone();
        let next_discard = if look.discard_guard_enabled {
            self.front.as_ref().and_then(|f| f.discard_probe.as_ref()).map(|probe| {
                let mut sample = hub::sample_discards(&self.roots, at, Some(probe), look.discard_probe_timeout_s);
                let verdict = crate::work_passes::checks::discard_item(
                    &look.discard,
                    before_discard.as_ref(),
                    &mut sample,
                );
                (sample, verdict)
            })
        } else {
            None
        };
        let next_skills = self
            .front
            .as_ref()
            .and_then(|f| f.skills_read.as_ref())
            .map(|r| SkillsSnapshot { at, reading: timed(&mut costs, "skills", || r()) });
        let timed_passes = timed(&mut costs, "timed passes", || self.passes.as_ref().map(|read| read()));
        let clock = timed(&mut costs, "clock cost", || self.cost.as_ref().and_then(|read| read(at, look.cost.window_s)));
        let (before, seat_mains) = {
            let h = hold(&self.hub);
            (h.births.clone(), h.seat_mains.clone())
        };
        let mut born = timed(&mut costs, "births", || match &self.births_slice {
            Some(slice) => {
                births::look_with(&self.roots.proc, at, before.as_ref(), &look.births, slice.as_ref())
            }
            None => births::look(&self.roots.proc, at, before.as_ref(), &look.births),
        });
        timed(&mut costs, "seat births", || births::seat_runs(
            &mut born,
            before.as_ref(),
            &look.births,
            self.seat_of.as_ref(),
            seat_mains.as_ref().map(|m| &m.0),
        ));
        let births_s = look.births.clone();
        let watch = look.pane_watch;
        let tool_watch = look.tool_watch;
        let tool_want = look.tool_want();
        let tool_call = look.tool_call.clone();
        let stalled = toolcall::stalls(&got.tools, tool_want.0);
        let mut front_reads = None;
        let front_from = fleetd_infra::proc::thread_cpu();
        if let Some(front) = self.front.as_ref().filter(|f| !f.root.as_os_str().is_empty()) {
            let reader: &dyn Fn() -> io::Result<super::acceptq::ListenerTable> = match front.listeners.as_deref() {
                Some(f) => f,
                None => &super::acceptq::unix_listeners,
            };
            let sample = super::acceptq::sample(&look, &front.root, reader);
            let phase_pid = sample.as_ref().and_then(|s| s.phase.as_ref()).map(|p| p.pid);
            let mut candidates: Vec<(Option<String>, u32)> = Vec::new();
            if let Some(res) = &got.residents {
                for (unit, s) in res {
                    if let Some(ids) = &s.identity {
                        for &(pid, _) in ids {
                            candidates.push((Some(unit.clone()), pid));
                        }
                    }
                }
            }
            if let Some(pid) = phase_pid {
                if !candidates.iter().any(|(_, p)| *p == pid) {
                    candidates.push((None, pid));
                }
            }
            front_reads = Some((sample, phase_pid, candidates));
        }
        if let (Some(from), Some(to)) = (front_from, fleetd_infra::proc::thread_cpu()) {
            costs.push(SourceCost { source: "accept queue", cpu_ms: 1000.0 * to.saturating_sub(from).as_secs_f64(), read_bytes: None });
        }
        let attempt_reader = hold(&self.hub).attempt_reader.clone();
        let attempt_sample = attempt_reader.as_ref().map(|r| r.read());
        {
            let mut andon = hold(&self.andon);
            andon.cfg = look.andon.clone();
            andon.observe(
                Some(&andon_reading(&got.reading, self.hook.as_ref(), &look.bars, look.andon.lift_s)),
                at,
                |_| DeliveryOutcome::Skipped("no andon delivery door is bound on this mount".into()),
            );
        }
        let mut hub = hold(&self.hub);
        let was_accept = hub.accept.last.clone();
        let was_deadlines = (
            hub.deadlines.seen,
            hub.deadlines.revision,
            hub.deadlines.start,
            hub.deadlines.attempt_bound,
            hub.deadlines.oldest_attempt.clone(),
        );
        if let (Some(front), Some((sample, phase_pid, candidates))) = (&self.front, front_reads) {
            super::acceptq::derive(&mut hub.accept, sample, at, &look, &candidates, &self.roots.proc);
            timed(&mut costs, "handler deadlines", || super::deadlines::derive(
                &mut hub.deadlines,
                at,
                &look,
                front.deadline_folder.as_deref(),
                &self.roots.proc,
                phase_pid,
            ));
        }
        if let Some(sample) = attempt_sample {
            super::deadlines::derive_attempts(&mut hub.deadlines, sample);
        }
        // The front reads move the held reading when the sample or the window's calls do (the cursor's offsets alone
        // never do: an unchanged journal is no change).
        let health_changed = hub.accept.last != was_accept
            || hub.deadlines.seen != was_deadlines.0
            || hub.deadlines.revision != was_deadlines.1
            || hub.deadlines.start != was_deadlines.2
            || hub.deadlines.attempt_bound != was_deadlines.3
            || hub.deadlines.oldest_attempt != was_deadlines.4;
        let (next_discard_sample, next_discard_verdict) = match next_discard {
            Some((s, v)) => (Some(s), v),
            None => (None, None),
        };
        let moved = hub.clock.as_ref().map(|c| c.share_pct) != clock.as_ref().map(|c| c.share_pct)
            || before.as_ref().map(|b| (&b.rates, &b.why)) != Some((&born.rates, &born.why))
            || hub.store_opening != store_opening
            || hub.timed_passes != timed_passes
            || hub.phone_door != phone_door
            || hub.console_pages != console_pages
            || hub.discard_verdict != next_discard_verdict
            || hub.skills.as_ref().map(|s| &s.reading) != next_skills.as_ref().map(|s| &s.reading)
            || hub.hook_tail.as_ref().map(|t| (t.answered.count, t.handed_back.count, t.window.as_ref().map(|w| w.answered.count)))
                != hook_tail.as_ref().map(|t| (t.answered.count, t.handed_back.count, t.window.as_ref().map(|w| w.answered.count)));
        // Over a CPU bar the names the last look's read left stand until this look's read lands.
        let cpu_broken = hub::cpu_broken(&look.bars, &got.reading);
        if cpu_broken {
            got.reading.busiest = hub.reading.busiest.clone();
        }
        let changed = hub.absorb(at, look, got) || moved || health_changed;
        costs.sort_by(|a, b| b.cpu_ms.total_cmp(&a.cpu_ms));
        hub.costs = costs;
        hub.clock = clock;
        hub.timed_passes = timed_passes;
        hub.phone_door = phone_door;
        hub.console_pages = console_pages;
        hub.discard_sample = next_discard_sample;
        hub.discard_verdict = next_discard_verdict;
        hub.skills = next_skills;
        hub.store_opening = store_opening;
        hub.hook_tail = hook_tail;
        if let Some(storm) = births::hold(hub.storm.as_ref(), &born, &births_s) {
            if hub.storm_read.as_ref().is_none_or(|r| r.0 != storm.at) {
                let item = births::items(&births_s, &born, &[]).into_iter().next();
                hub.storm_read = item.map(|i| (storm.at, i, born.from.clone()));
            }
            hub.storm = Some(storm);
        }
        let seat_obs = seat_births(&mut hub, &born, &births_s);
        self.pending_rises.remember(&born.rise_pages);
        hub.births = Some(born);
        let offs = if self.open.is_some() {
            hub.offs(at as i64, watch)
        } else {
            Vec::new()
        };
        let tool_offs = if self.open.is_some() {
            hub.tool_offs(at as i64, tool_watch)
        } else {
            Vec::new()
        };
        let tools = hub.tools.clone();
        let words = toolcall::words(&mut hub.tool_calls, &tools, &stalled, tool_want.0, &tool_call, at);
        let manager = hub.manager.clone();
        drop(hub);
        for word in words {
            self.tell_call_seat(word, ctx.now);
        }
        if cpu_broken {
            self.read_busiest(&births_s);
        }
        for ob in seat_obs {
            let id = ob.id.clone();
            if let Err(e) = self.opener.obligate(ob) {
                hold(&self.hub).error = Some(format!("{id}: {e}"));
            }
        }
        if !self.pending_rises.0.is_empty() {
            let route = super::wake::WakeSettings::load(&self.state_root);
            let asked = route.ask("hub", &self.duties);
            let whose = self.seat_of.clone();
            let whose = |unit: &str| whose.as_ref().and_then(|of| of(unit));
            if let Some(why) = self.pending_rises.open(asked.as_ref().map(|a| a.seat.as_str()), ctx.now, whose, |ob| self.opener.obligate(ob)) {
                hold(&self.hub).error = Some(why);
            }
        }
        if let (Some(open), Some(manager)) = (&self.open, &manager) {
            for (slice, onset) in offs {
                let ob = obligation(&self.hub, manager, &slice, onset, ctx.now);
                if let Err(e) = open.obligate(ob) {
                    hold(&self.hub).error = Some(format!("{REMEDY} {}: {e}", slice.name));
                }
            }
            for (scope, onset) in tool_offs {
                let ob = tool_obligation(&self.hub, &scope, tool_want, onset, ctx.now);
                if let Err(e) = open.obligate(ob) {
                    hold(&self.hub).error = Some(format!("{TOOL_REMEDY} {}: {e}", scope.name));
                }
            }
        }
        if changed {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

/// The seat resolver bound when none is: no unit is anyone's seat, so only the record can name a word's owner.
fn no_seat(_unit: &str) -> Option<String> {
    None
}

impl Look {
    /// One word about a tool call's memory line, to the seat whose slice holds it; a scope no seat is named for goes to
    /// who holds the hub layer, so it always has a reader where one is named at all.
    fn tell_call_seat(&self, word: toolcall::Word, now: SystemTime) {
        let toolcall::Word { step, scope, path, text } = word;
        let resolver: &dyn Fn(&str) -> Option<String> = match &self.seat_of {
            Some(of) => of.as_ref(),
            None => &no_seat,
        };
        let (owner, agent) =
            toolcall::word_owner(self.hook_state_root.as_deref(), &self.roots.proc, &path, &scope, resolver);
        let Some(owner) = owner.or_else(|| {
            super::wake::WakeSettings::load(&self.state_root).ask("hub", &self.duties).map(|asked| asked.seat)
        }) else {
            return;
        };
        let runs = toolcall::runs(&self.roots, &path).map_or_else(String::new, |line| format!(" It runs {line}."));
        let id = format!("stack/tool-call/{step}/{scope}");
        let offer_helper = |line: Option<&str>| {
            let routed_to_agent = agent.as_deref().is_some_and(|a| *a == owner);
            if let (Some(helper_line), Some(agent)) = (self.helper_line.as_ref(), agent.as_deref()) {
                if !routed_to_agent {
                    let _ = helper_line(&owner, agent, &id, line);
                }
            }
        };
        let agent_named = match &agent {
            Some(a) if a != &owner => format!(" (helper {})", short_helper_id(&owner, a)),
            _ => String::new(),
        };
        let owner_for_ob = owner.clone();
        let ob = Obligation {
            id: id.clone(),
            args: json!({"tool_call": format!("@{owner}{agent_named} {text}.{runs}")}),
            why: format!("tool call {scope}: {step}"),
            owner: owner_for_ob,
            deadline: now,
            remedy: WAKE_REMEDY.into(),
            keep_breached: false,
            revisable: None,
            inputs: Vec::new(),
            discharge: Box::new(|_| Ok(None)),
        };
        if let Err(e) = self.opener.obligate(ob) {
            hold(&self.hub).error = Some(format!("{id}: {e}"));
            return;
        }
        // Offer the helper its words now. No take-back is made here: the helper's held call may already have ended by
        // the next look, so retracting the line would leave it unheard. The boundary layer keeps it until the helper's
        // next call reads it (boundary.rs `helper_line` writes, `take_helper_lines` says and retires it).
        if agent.is_some() {
            offer_helper(Some(&text));
        }
    }
}

/// Confirmed gone ONLY on `NotFound`; any other stat error (`EACCES`/`EIO`/`ELOOP`) or non-dir is UNKNOWN.
fn slice_gone(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(format!("{} ({e})", path.display())),
        Ok(m) if m.is_dir() => Ok(false),
        Ok(_) => Err(format!("{} is not a directory", path.display())),
    }
}

fn obligation(
    hub: &Held,
    manager: &Path,
    slice: &PaneSliceReading,
    onset: i64,
    now: std::time::SystemTime,
) -> Obligation {
    let (name, path) = (slice.name.clone(), manager.join(&slice.name));
    let high = slice.want_high.map_or_else(|| "unset".into(), |h| h.to_string());
    let why = format!(
        "pane slice {name} off its line (weight {}, memory.high {high} when opened) since {}; discharged when it reads the current one",
        slice.want,
        clock_hm(Some(onset as f64))
    );
    let (held, at) = (Arc::clone(hub), path.clone());
    Obligation {
        id: format!("{REMEDY}/{name}/{onset}"),
        owner: "fleetd".into(),
        deadline: now,
        remedy: REMEDY.into(),
        args: json!({"unit": name, "at": onset, "path": path.to_string_lossy()}),
        why,
        keep_breached: false,
        revisable: None,
        inputs: vec![Input::Job(LOOK.into())],
        discharge: Box::new(move |_| {
            if slice_gone(&at)? {
                return Ok(Some(format!("{name} is gone ({})", at.display())));
            }
            Ok((hold(&held).state(&name) == Some(PropJudge::Ok)).then(|| format!("{name} reads its line")))
        }),
    }
}

fn tool_obligation(
    hub: &Held,
    scope: &ToolScopeReading,
    want: (Option<u64>, Option<u64>),
    onset: i64,
    now: std::time::SystemTime,
) -> Obligation {
    let name = scope.name.clone();
    let path = PathBuf::from(&scope.path);
    let high = want.0.map_or_else(|| "-".into(), |h| h.to_string());
    let io = want.1.map_or_else(|| "-".into(), |i| i.to_string());
    let why = format!(
        "tool scope {name} off its line (memory.high {high} io.weight {io}) since {}; discharged when it reads it or ends",
        clock_hm(Some(onset as f64))
    );
    let (held, at) = (Arc::clone(hub), path.clone());
    Obligation {
        id: format!("{TOOL_REMEDY}/{name}/{onset}"),
        owner: "fleetd".into(),
        deadline: now,
        remedy: TOOL_REMEDY.into(),
        args: json!({"unit": name, "at": onset, "path": scope.path}),
        why,
        keep_breached: false,
        revisable: None,
        inputs: vec![Input::Job(LOOK.into())],
        discharge: Box::new(move |_| {
            if slice_gone(&at)? {
                return Ok(Some(format!("{name} is gone ({})", at.display())));
            }
            Ok((hold(&held).tool_state(&name) == Some(PropJudge::Ok)).then(|| format!("{name} reads its line")))
        }),
    }
}

/// An ask is answered when the seat then stays under the bar for `s.seat_lead_s` (600 s); runs that break and
/// start again inside that are the same unanswered ask. One still over the bar for the seat window that long after its
/// ask opens `stack/seat-births/lead/<unit>/<asked>`, once: the wake tells the seat's project lead.
pub fn seat_births(hub: &mut Hub, born: &Births, s: &BirthsSettings) -> Vec<Obligation> {
    let runs = &born.seats;
    hub.seat_births.retain(|unit, _| runs.contains_key(unit));
    hub.seat_asks.retain(|_, ask| born.at - ask.over < s.seat_lead_s);
    let mut obs = Vec::new();
    // Order largest loop first (rate desc, spawner rate desc, then unit name) so the biggest offender is always first.
    let mut ordered: Vec<(&String, &births::SeatRun)> = runs.iter().collect();
    ordered.sort_by(|a, b| {
        b.1.rate
            .total_cmp(&a.1.rate)
            .then_with(|| b.1.spawner_rate().total_cmp(&a.1.spawner_rate()))
            .then_with(|| a.0.cmp(b.0))
    });
    for (unit, run) in ordered {
        let held = hub.seat_births.entry(unit.clone()).or_insert(SeatMark { since: run.since, ..SeatMark::default() });
        if held.since != run.since {
            *held = SeatMark { since: run.since, ..SeatMark::default() };
        }
        let Some(seat) = run.seat.clone() else { continue };
        let ran = run.seen - run.since;
        let parent_only = run.is_parent_bar(s);
        let short_due = run.parent_short_due(s);
        let spawner_id = run.read.spawner_start.map(|st| (run.read.spawner, st));
        let spawner_ask_due = spawner_id.is_some()
            && (run.spawner_held().is_some_and(|h| h >= s.seat_window_s)
                || run.parent_held().is_some_and(|h| h >= s.seat_window_s)
                || short_due);
        let first_ask = (ran >= s.seat_window_s || short_due) && !held.ask;
        let new_spawner_ask = held.ask
            && (held.stop
                || !held.asked_spawners.is_empty()
                || hub.seat_asks.get(unit).is_some_and(|a| a.told))
            && spawner_ask_due
            && spawner_id.is_some_and(|sp| !held.asked_spawners.contains(&sp));
        let ask = first_ask || new_spawner_ask;
        let seat_stop_due = s.seat_stop && run.spawner_held().is_some_and(|own| own >= s.seat_stop_s);
        let parent_held_stop = s.seat_stop && run.parent_held().is_some_and(|own| own >= s.seat_stop_s);
        let first_stop = (seat_stop_due || parent_held_stop) && !held.stop;
        let new_spawner_stop =
            held.stop && (seat_stop_due || parent_held_stop) && spawner_id.is_some_and(|sp| !held.stopped_spawners.contains(&sp));
        let stop = first_stop || new_spawner_stop;
        held.ask |= ask;
        held.stop |= stop;
        if let Some(sp) = spawner_id {
            if ask && spawner_ask_due {
                held.asked_spawners.insert(sp);
            }
            if stop {
                held.stopped_spawners.insert(sp);
            }
        }
        if ask {
            if new_spawner_ask && hub.seat_asks.get(unit).is_some_and(|a| a.told) {
                hub.seat_asks.insert(unit.clone(), SeatAsk { at: run.seen, over: run.seen, ..SeatAsk::default() });
            } else {
                hub.seat_asks.entry(unit.clone()).or_insert(SeatAsk { at: run.seen, ..SeatAsk::default() });
            }
        }
        // The ask still unanswered this look: when it was made, and what its page says.
        let mut unanswered: Option<(f64, Value)> = None;
        if let Some(ask) = hub.seat_asks.get_mut(unit) {
            ask.over = run.seen;
            if let Some(read) = born.from.as_ref().and_then(|from| match from {
                births::Slice::Read(read) => read.kinds.get(unit),
                _ => None,
            }) {
                births::add_kinds(&mut ask.kinds, read);
            }
            if born.from.is_some() {
                ask.looks += 1;
            }
            if (ran >= s.seat_window_s || short_due) && run.seen - ask.at >= s.seat_lead_s && !ask.told {
                ask.told = true;
                let commands = births::top_kinds(&ask.kinds, s.top);
                unanswered = Some((ask.at, json!({"asked": ask.at, "looks": ask.looks, "commands": commands})));
            }
        }
        let sp_since = run.spawner_since.or(run.parent_since).or(run.parent_short_since).unwrap_or(run.since);
        let sp_tag = format!("{}-p{}", sp_since as i64, run.read.spawner);
        let steps = [
            ("ask", ask.then_some((if new_spawner_ask { sp_since } else { run.since }, Value::Null, new_spawner_ask))),
            ("stop", stop.then_some((if new_spawner_stop { sp_since } else { run.since }, Value::Null, new_spawner_stop))),
            ("lead", unanswered.map(|(at, lead)| (at, lead, false))),
        ];
        for (step, due) in steps {
            if let Some((at, lead, per_spawner)) = due {
                let since = at as i64;
                let tag = if per_spawner { sp_tag.clone() } else { since.to_string() };
                let bar_name = if parent_only { "births parent bar" } else { "births seat bar" };
                let mut args = json!({"seat": seat, "seat_births": step, "run": run, "lead": lead});
                if per_spawner {
                    args["key_tag"] = json!(tag);
                }
                obs.push(Obligation {
                    id: format!("stack/seat-births/{step}/{unit}/{tag}"),
                    owner: seat.clone(),
                    deadline: crate::clock::safe_system_time(run.seen.max(0.0)),
                    remedy: WAKE_REMEDY.into(),
                    args,
                    why: format!(
                        "{unit} over the {bar_name} since {}: {step}",
                        clock_hm(Some(at))
                    ),
                    keep_breached: false,
                    revisable: None,
                    inputs: Vec::new(),
                    discharge: Box::new(|_| Ok(None)),
                });
            }
        }
    }
    obs
}

/// `stack/guard-fact/<fact>/<release>`, due at once: one page to the guard's keeper in the hub item's words.
fn guard_fact_page(over: &hub::GuardFactOver, seat: &str, version: &str, now: SystemTime) -> Obligation {
    let fact = over.fact.as_str();
    let text = format!("[ACT] @{seat} guard fact over its cap: {}. Make the fact answer within its cap. fleet q stack", hub::over_said(over));
    Obligation {
        id: format!("stack/guard-fact/{fact}/{version}"),
        owner: seat.to_owned(),
        deadline: now,
        remedy: WAKE_REMEDY.into(),
        args: json!({"seat": seat, "guard_fact": fact, "text": text}),
        why: format!("{fact} passed its byte cap: page its keeper once"),
        keep_breached: false,
        revisable: None,
        inputs: Vec::new(),
        discharge: Box::new(|_| Ok(None)),
    }
}

/// One as-yet unregistered rise per kind. Keep the first minute and text while the route or registry is unavailable.
/// After acceptance the kernel owns the delivery retry; the look never opens another obligation for that page.
#[derive(Default)]
struct PendingRises(BTreeMap<RiseKind, RisePage>);

impl PendingRises {
    fn remember(&mut self, pages: &[RisePage]) {
        for page in pages {
            self.0.entry(page.kind).or_insert_with(|| page.clone());
        }
    }

    fn open(
        &mut self,
        seat: Option<&str>,
        now: SystemTime,
        whose: impl Fn(&str) -> Option<String>,
        mut open: impl FnMut(Obligation) -> Result<bool, String>,
    ) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let Some(seat) = seat else {
            return Some("a births rise is pending: no stack.lead_seat, integrator or escalation seat is named".into());
        };
        let mut error = None;
        self.0.retain(|_, page| {
            let (kind, minute) = (page.kind.as_str(), page.minute);
            let id = format!("stack/births-rise/{kind}/{minute}");
            let mut args = json!({"seat": seat, "births_rise": kind, "minute": minute, "text": page.text});
            // The seat whose unit holds the top spawner: the wake tells its project's lead instead of the hub's.
            if let Some(about) = page.unit.as_deref().and_then(&whose) {
                args["about"] = about.into();
            }
            let ob = Obligation {
                id: id.clone(),
                owner: seat.to_owned(),
                deadline: now,
                remedy: WAKE_REMEDY.into(),
                args,
                why: format!("a births rise ({kind}) since {}: page once", clock_hm(Some(minute as f64 * 60.0))),
                keep_breached: false,
                revisable: None,
                inputs: Vec::new(),
                discharge: Box::new(|_| Ok(None)),
            };
            match open(ob) {
                Ok(_) => false, // Ok(false) means this exact id is already registered.
                Err(why) => {
                    error.get_or_insert_with(|| format!("{id}: {why}"));
                    true
                }
            }
        });
        error
    }
}

#[cfg(test)]
mod rise_tests {
    use super::*;

    #[test]
    fn a_rise_waits_for_a_route_and_registry_acceptance_with_its_original_key() {
        let mut pending = PendingRises::default();
        let original = RisePage { kind: RiseKind::Births, minute: 51, text: "original births reading".into(), unit: None };
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        pending.remember(std::slice::from_ref(&original));

        let no_route = pending.open(None, now, |_| None, |_| panic!("no recipient, so do not open"));
        assert!(no_route.is_some_and(|why| why.contains("no stack.lead_seat")));

        let id = "stack/births-rise/births/51";
        let mut attempted = Vec::new();
        let mut check = |ob: Obligation| {
            assert_eq!(ob.id, id);
            assert_eq!(ob.owner, "lead-a");
            assert_eq!(ob.deadline, now);
            assert_eq!(ob.remedy, WAKE_REMEDY);
            assert_eq!(ob.args, json!({
                "seat": "lead-a", "births_rise": "births", "minute": 51, "text": "original births reading"
            }));
            attempted.push(ob.id);
        };
        let failed = pending.open(Some("lead-a"), now, |_| None, |ob| {
            check(ob);
            Err("registry did not accept it".into())
        });
        assert_eq!(failed.as_deref(), Some("stack/births-rise/births/51: registry did not accept it"));
        pending.remember(&[RisePage { minute: 60, text: "a later rise".into(), ..original }]);
        assert_eq!(pending.0.len(), 1);

        let accepted = pending.open(Some("lead-a"), now, |_| None, |ob| {
            check(ob);
            Ok(true)
        });
        assert!(accepted.is_none());
        assert_eq!(attempted, [id, id]);
        assert!(pending.open(Some("lead-a"), now, |_| None, |_| panic!("accepted pages are not reopened")).is_none());
    }

    #[test]
    fn an_already_registered_rise_is_done_and_does_not_block_the_other_kind() {
        let mut pending = PendingRises::default();
        pending.remember(&[
            RisePage { kind: RiseKind::Births, minute: 11, text: "births".into(), unit: None },
            RisePage { kind: RiseKind::ShortLivedCores, minute: 11, text: "CPU".into(), unit: None },
        ]);
        let mut attempted = Vec::new();
        assert!(pending.open(Some("lead-a"), SystemTime::UNIX_EPOCH, |_| None, |ob| {
            let newly_registered = ob.args["births_rise"].as_str() == Some("short-lived-cores");
            attempted.push(ob.id);
            Ok(newly_registered)
        }).is_none());
        assert_eq!(attempted, ["stack/births-rise/births/11", "stack/births-rise/short-lived-cores/11"]);
        assert!(pending.0.is_empty(), "Ok(false) also transfers ownership to the registry");
    }
}

// -- The remedy -------------------------------------------------------------------------------------------------------

/// The one runtime writer: an argv and the longest it may take; Err says why it was not set.
pub type Run = Arc<dyn Fn(&[String], Duration) -> Result<(), String> + Send + Sync>;

pub fn set_property_argv(unit: &str, assignments: &[String]) -> Vec<String> {
    ["systemctl", "--user", "set-property", "--runtime", unit]
        .iter()
        .map(|s| s.to_string())
        .chain(assignments.iter().cloned())
        .collect()
}

/// The live runner: duty 0's bounded child, its group killed at the timeout.
pub fn systemctl() -> Run {
    Arc::new(|argv: &[String], timeout: Duration| {
        let (bin, args) = argv.split_first().ok_or("no argv")?;
        let mut cmd = Command::new(bin);
        cmd.args(args);
        match fleetd_infra::child::bounded(&mut cmd, None, timeout) {
            Err(e) => Err(e.to_string()),
            Ok(b) if b.ok() => Ok(()),
            Ok(b) if !b.finished() => Err(format!("timed out after {}s", super::fmt_g(timeout.as_secs_f64()))),
            Ok(b) => {
                let said = if b.err.is_empty() { b.out_text() } else { b.err_text() };
                Err(said.trim().chars().take(SAID_MAX).collect())
            }
        }
    })
}

/// Run one write of the latest look inside its pass budget: `budget` is what that look's writes may take in all, each at
/// most an equal share for the `offs` lines that read off. None: under PASS_FLOOR is left, so nothing is written. A write is
/// charged all the time it ran, its spawn and its kill past the share included, so the writes take the budget in all; the
/// time between two writes is free: an end on the clock charged the pass for whatever a busy box did there, so a slice
/// after a hung one got no try at that look.
fn write_in_pass(
    hub: &Held,
    pass: fn(&mut Hub) -> &mut Option<(f64, Duration)>,
    budget: Duration,
    offs: usize,
    run: &Run,
    argv: &[String],
) -> Option<Result<(), String>> {
    let (at, left) = {
        let mut held = hold(hub);
        let at = held.at.unwrap_or_default();
        match *pass(&mut held) {
            Some((look_at, left)) if look_at == at => (at, left),
            _ => *pass(&mut held).insert((at, budget)),
        }
    };
    if left <= PASS_FLOOR {
        return None;
    }
    let share = left.min(budget / u32::try_from(offs.max(1)).unwrap_or(u32::MAX));
    let began = fleetd_infra::time::instant_now();
    let ran = run(argv, share);
    let took = fleetd_infra::time::instant_now().saturating_duration_since(began);
    if let Some((_, left)) = pass(&mut hold(hub)).as_mut().filter(|(look_at, _)| *look_at == at) {
        *left = left.saturating_sub(took);
    }
    Some(ran)
}

pub fn pane_weigh(state_root: PathBuf, hub: Held, run: Run) -> crate::kernel::RemedyFn {
    Box::new(move |b: &Breach| {
        let look = match LookSettings::load(&state_root) {
            Ok(l) => l,
            Err(why) => return Answer::Retry { why, after: safe_duration_secs(LookSettings::defaults().look_s) },
        };
        let retry = |why: String| Answer::Retry { why, after: safe_duration_secs(look.look_s) };
        let name = b.args["unit"].as_str().unwrap_or_default().to_owned();
        let path = b.args["path"].as_str().map(PathBuf::from);
        if let Some(p) = path.as_ref() {
            match slice_gone(p) {
                Ok(true) => return Answer::Done(format!("box weight: {name} is gone ({})", p.display())),
                Ok(false) => {}
                Err(why) => return retry(format!("box weight: {name} unreadable: {why}")),
            }
        }
        if !look.pane_watch {
            return retry("pane watch is off".into());
        }
        if !look.named(&name) {
            return Answer::Done(format!("box weight: {name} is no longer named by box_weight.pane_slices"));
        }
        // The latest look's reading, taken and let go: no lock is held across a read or the write (rule 10).
        let (manager, seen, offs) = {
            let held = hold(&hub);
            let offs = held.panes.iter().filter(|s| boxweight_line_state(&judged(s)) == PropJudge::Off).count();
            (held.manager.clone(), held.panes.iter().any(|s| s.name == name), offs)
        };
        if manager.is_none() {
            return retry("no user manager read yet".into());
        }
        let (true, Some(path), Some(want)) = (seen, path, look.pane_want(&name)) else {
            return retry(format!("the latest look did not read {name}, and it is not confirmed gone"));
        };
        let was = pane_judged(want, pane_line(&path));
        let writes = match evaluate_weigh(&name, &was) {
            WeighDecision::Ok => {
                hold(&hub).weighed.insert(name.clone(), want);
                return Answer::Done(format!("box weight: pane slice {name} says CPUWeight={}", want.0))
            }
            WeighDecision::RetryUnknown(why) => return retry(why),
            WeighDecision::WriteOff(w) => w,
        };
        let argv = set_property_argv(&name, &writes);
        let Some(ran) = write_in_pass(&hub, |h| &mut h.pass, safe_duration_secs(look.pane_pass_s), offs, &run, &argv) else {
            return retry(format!(
                "this pass spent its pane pass budget {}s on other pane slices",
                super::fmt_g(look.pane_pass_s)
            ));
        };
        if let Err(e) = ran {
            return retry(format!("pane slice line not set: {name}: {e}"));
        }
        let got = pane_judged(want, pane_line(&path));
        let wrote = was
            .iter()
            .filter(|j| boxweight_judge(j.want, &j.now) == PropJudge::Off)
            .map(|j| format!("{}={} -> {}", j.property, j.now.show(), j.want.unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(", ");
        let still: Vec<JudgedProp> = got
            .iter()
            .filter(|j| boxweight_judge(j.want, &j.now) == PropJudge::Off)
            .cloned()
            .collect();
        if !still.is_empty() {
            return retry(format!(
                "{name} set {}, but it reads {}",
                writes.join(" "),
                judged_rows(&name, &still, PropJudge::Off).join("; ")
            ));
        }
        if boxweight_line_state(&got) != PropJudge::Ok {
            return retry(format!(
                "box weight: pane slice {name} weighed {wrote}; {}, UNKNOWN, so the duty stays open",
                unread_files(&got)
            ));
        }
        hold(&hub).weighed.insert(name.clone(), want);
        Answer::Done(format!("box weight: pane slice {name} weighed {wrote}"))
    })
}

pub fn tool_weigh(state_root: PathBuf, hub: Held, run: Run) -> crate::kernel::RemedyFn {
    Box::new(move |b: &Breach| {
        let look = match LookSettings::load(&state_root) {
            Ok(l) => l,
            Err(why) => return Answer::Retry { why, after: safe_duration_secs(LookSettings::defaults().look_s) },
        };
        let retry = |why: String| Answer::Retry { why, after: safe_duration_secs(look.look_s) };
        let name = b.args["unit"].as_str().unwrap_or_default().to_owned();
        let path = b.args["path"].as_str().map(PathBuf::from);
        if let Some(p) = path.as_ref() {
            match slice_gone(p) {
                Ok(true) => return Answer::Done(format!("box weight: {name} is gone ({})", p.display())),
                Ok(false) => {}
                Err(why) => return retry(format!("box weight: {name} unreadable: {why}")),
            }
        }
        if !look.tool_watch {
            return retry("tool watch is off".into());
        }
        if !look.is_tool_scope(&name) {
            return Answer::Done(format!(
                "box weight: {name} is no longer a tool scope the look reads or has ended"
            ));
        }
        let (want_high, want_io) = look.tool_want();
        let (manager, seen, offs) = {
            let held = hold(&hub);
            let offs = held
                .tools
                .iter()
                .filter(|s| {
                    boxweight_line_state(&tool_judged(want_high, want_io, s.high.clone(), s.io.clone()))
                        == PropJudge::Off
                })
                .count();
            (held.manager.clone(), held.tools.iter().any(|s| s.name == name), offs)
        };
        if manager.is_none() {
            return retry("no user manager read yet".into());
        }
        let (true, Some(path)) = (seen, path) else {
            return retry(format!("the latest look did not read {name}, and it is not confirmed gone"));
        };
        let (was_high, was_io) = tool_line(&path);
        let was = tool_judged(want_high, want_io, was_high, was_io);
        let writes = match evaluate_weigh(&name, &was) {
            WeighDecision::Ok => {
                let h = want_high.map_or_else(|| "-".into(), |v| v.to_string());
                let i = want_io.map_or_else(|| "-".into(), |v| v.to_string());
                return Answer::Done(format!("box weight: tool scope {name} says memory.high {h} io.weight {i}"));
            }
            WeighDecision::RetryUnknown(why) => return retry(why),
            WeighDecision::WriteOff(w) => w,
        };
        let argv = set_property_argv(&name, &writes);
        let Some(ran) = write_in_pass(&hub, |h| &mut h.tool_pass, safe_duration_secs(look.tool_pass_s), offs, &run, &argv) else {
            return retry(format!(
                "this pass spent its box_weight.tool_pass_s {}s on other tool scopes",
                super::fmt_g(look.tool_pass_s)
            ));
        };
        if let Err(e) = ran {
            return retry(format!("tool scope line not set: {name}: {e}"));
        }
        let (got_high, got_io) = tool_line(&path);
        let got = tool_judged(want_high, want_io, got_high, got_io);
        let wrote = was
            .iter()
            .filter(|j| boxweight_judge(j.want, &j.now) == PropJudge::Off)
            .map(|j| format!("{}={} -> {}", j.property, j.now.show(), j.want.unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(", ");
        let still: Vec<JudgedProp> = got
            .iter()
            .filter(|j| boxweight_judge(j.want, &j.now) == PropJudge::Off)
            .cloned()
            .collect();
        if !still.is_empty() {
            return retry(format!(
                "{name} set {}, but it reads {}",
                writes.join(" "),
                judged_rows(&name, &still, PropJudge::Off).join("; ")
            ));
        }
        if boxweight_line_state(&got) != PropJudge::Ok {
            return retry(format!(
                "box weight: tool scope {name} weighed {wrote}; {}, UNKNOWN, so the duty stays open",
                unread_files(&got)
            ));
        }
        Answer::Done(format!("box weight: tool scope {name} weighed {wrote}"))
    })
}

pub fn mount(
    bones: &Bones,
    roots: Roots,
    run: Option<Run>,
    hook: Option<HookCalls>,
    front: Option<FrontRead>,
) -> Result<Held, String> {
    mount_with(bones, roots, run, hook, Some(hub::clock_cost(bones.job_costs())), front)
}

/// The same over a clock cost read of the caller's (None: no clock item).
pub fn mount_with(
    bones: &Bones,
    roots: Roots,
    run: Option<Run>,
    hook: Option<HookCalls>,
    cost: Option<CostRead>,
    front: Option<FrontRead>,
) -> Result<Held, String> {
    mount_seat(bones, roots, run, hook, cost, None, None, front, None, None)
}

#[allow(clippy::too_many_arguments, reason = "the look's bindings, each its own door the composition binds or leaves None")]
pub fn mount_seat(
    bones: &Bones,
    roots: Roots,
    run: Option<Run>,
    hook: Option<HookCalls>,
    cost: Option<CostRead>,
    seat_of: Option<SeatOf>,
    births_slice: Option<births::SliceFn>,
    front: Option<FrontRead>,
    hook_state_root: Option<PathBuf>,
    helper_line: Option<HelperLine>,
) -> Result<Held, String> {
    let hub = Held::default();
    let andon: AndonHeld = Arc::new(Mutex::new(Andon::open(
        AndonConfig::default(),
        bones.state_root().join(".state"),
    )));
    hold(&hub).andon = Some(Arc::clone(&andon));
    let open = run.as_ref().map(|_| bones.opener());
    if let Some(run) = run {
        bones.remedy(
            REMEDY,
            true,
            pane_weigh(bones.state_root().to_path_buf(), Arc::clone(&hub), Arc::clone(&run)),
        )?;
        bones.remedy(
            TOOL_REMEDY,
            true,
            tool_weigh(bones.state_root().to_path_buf(), Arc::clone(&hub), run),
        )?;
    }
    let body = Look {
        state_root: bones.state_root().to_path_buf(),
        roots,
        hub: Arc::clone(&hub),
        hook,
        cost,
        passes: Some(Arc::new(bones.timed_passes())),
        seat_of,
        births_slice,
        opener: bones.opener(),
        duties: bones.duties(),
        pending_rises: PendingRises::default(),
        told_facts: Default::default(),
        open,
        front,
        andon,
        settings_cache: SettingsCache::default(),
        busiest: None,
        hook_state_root,
        helper_line,
    };
    bones.mount(
        LOOK,
        Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: true,
            doc: "the hub layer's look: load, pressure, memory, disk, hook p99, each resident's /proc io, status and \
                  smaps, each call scope's cpu.stat, each pane slice's cgroup line"
                .into(),
            body: Box::new(body),
        },
    )?;
    super::view::mount(bones, &hub)?;
    Ok(hub)
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    /// danger: refusal: all windows of agents together may take a whole small computer, and it answers nobody.
    #[test]
    fn the_windows_never_have_all_the_memory_of_a_small_computer() {
        let of = |gb: f64| pane_high_of(Some(format!("MemTotal: {} kB\n", (gb * 1_048_576.0) as u64).into_bytes()));
        assert_eq!([15.5, 31.2, 46.9, 62.7, 125.6].map(of), [6, 12, 18, 24, 32]);
        assert_eq!(pane_high_of(None), 32);
    }

    #[test]
    fn user_manager_rejects_dotdot_cgroup_traversal() {
        let dir = std::env::temp_dir().join(format!("g5-look-cg-trav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proc/self")).unwrap();
        std::fs::write(dir.join("proc/self/cgroup"), "0::/../../escape/agents.slice\n").unwrap();
        let roots = Roots { proc: dir.join("proc"), sys: dir.join("sys") };
        let got = user_manager(&roots);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, None, "user_manager must reject '..' traversal in /proc/self/cgroup");
    }

    #[test]
    fn sample_residents_rejects_traversal_resident_slice() {
        let dir = std::env::temp_dir().join(format!("g5-look-res-trav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let manager = dir.join("cgroup/manager");
        let escape = dir.join("cgroup/escape/fleetd.service");
        std::fs::create_dir_all(&manager).unwrap();
        std::fs::create_dir_all(&escape).unwrap();
        let mut look = LookSettings::defaults();
        look.resident_slice = "../escape".into();
        look.resident_units = vec!["*.service".into()];
        let got = sample_residents(&manager, &dir.join("proc"), &look, true);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, None, "sample_residents must reject traversal in resident_slice");
    }

    #[test]
    fn pane_want_rejects_leading_dash_option_injection() {
        let mut look = LookSettings::defaults();
        look.pane_slices = vec!["*.slice=50".into()];
        assert_eq!(
            look.pane_want("--host=evil.slice"),
            None,
            "pane_want must reject leading-dash slice names that inject systemctl options"
        );
    }

    #[test]
    fn andon_reading_judges_steady_and_recent_windows_against_hook_bar() {
        let bars = LookSettings::defaults().bars;
        let unmeasured = andon_reading(&HubReading::default(), None, &bars, 60.0);
        assert_eq!(unmeasured.state, None);
        assert_eq!(unmeasured.bar_ms, Some(bars.hook_p99_ms));
        assert_eq!(unmeasured.recent.as_ref().and_then(|r| r.window_s), None);

        let mut reading = HubReading { hook_p99_ms: Some(1500.0), ..HubReading::default() };
        // Calls during start grace (at < hook_start_grace_s) and older than lift_s are excluded from recent.
        let hook: HookCalls = Arc::new(|| (1000.0, vec![(10.0, 50.0), (900.0, 50.0), (980.0, 1200.0)]));
        let over = andon_reading(&reading, Some(&hook), &bars, 60.0);
        assert_eq!(over.state.as_deref(), Some(OVER));
        let rec = over.recent.expect("recent");
        assert_eq!(rec.window_s, Some(60.0));
        assert_eq!(rec.count, 1);
        assert_eq!(rec.p99_ms, Some(1200.0));
        assert_eq!(rec.state.as_deref(), Some(OVER));

        reading.hook_p99_ms = Some(250.0);
        let fast: HookCalls = Arc::new(|| (1000.0, vec![(980.0, 200.0)]));
        let under = andon_reading(&reading, Some(&fast), &bars, 60.0);
        assert_eq!(under.state.as_deref(), Some(UNDER));
        assert_eq!(under.recent.and_then(|r| r.state).as_deref(), Some(UNDER));
    }

    #[test]
    fn unmeasured_andon_observe_writes_no_state_file_at_rest() {
        let dir = std::env::temp_dir().join(format!("g5-andon-quiet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join(".state");
        let mut andon = Andon::open(AndonConfig::default(), &state_dir);
        let bars = LookSettings::defaults().bars;
        let unmeasured = andon_reading(&HubReading::default(), None, &bars, 60.0);
        andon.observe(Some(&unmeasured), 1000.0, |_| DeliveryOutcome::Delivered);
        assert!(
            !state_dir.join(crate::health_passes::andon::STATE_FILE).exists(),
            "unmeasured look at rest must not create andon.json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sample_agents_scopes_matches_separate_walks_and_picks_up_new_child_in_previously_empty_slice() {
        let dir = std::env::temp_dir().join(format!("g5-look-agents-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let agents = dir.join("agents.slice");
        for i in 0..30 {
            std::fs::create_dir_all(agents.join(format!("agents-empty_{i:02}.slice"))).unwrap();
        }
        let active_call = agents.join("agents-seat_a.slice/fleet-call-101.scope");
        let active_tool = agents.join("agents-seat_a.slice/fleet-tool-202.scope");
        let nested_call = agents.join("agents-seat_b.slice/sub.slice/fleet-call-303.scope");
        for d in [&active_call, &active_tool, &nested_call] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(active_call.join("memory.high"), "2147483648\n").unwrap();
        std::fs::write(active_call.join("io.weight"), "default 1\n").unwrap();
        std::fs::write(active_call.join("cpu.stat"), "usage_usec 123456\n").unwrap();
        std::fs::write(active_tool.join("memory.high"), "1073741824\n").unwrap();
        std::fs::write(nested_call.join("memory.high"), "max\n").unwrap();
        std::fs::write(nested_call.join("cpu.stat"), "usage_usec 654321\n").unwrap();

        let mut look = LookSettings::defaults();
        look.tool_scopes = vec!["fleet-*.scope".into()];

        let (tools, calls) = sample_agents_scopes(&dir, &look, true);
        let calls = calls.expect("agents.slice exists");
        assert_eq!(tools, sample_tool_scopes(&dir, &look));
        assert_eq!(Some(calls.clone()), hub::sample_calls(&dir));
        assert_eq!(tools.len(), 3);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls.get(&active_call.to_string_lossy().into_owned()), Some(&123_456));
        assert_eq!(calls.get(&nested_call.to_string_lossy().into_owned()), Some(&654_321));

        // Verify empty slice pruning on filesystems that track subdir link counts (st_nlink >= 2).
        use std::os::unix::fs::MetadataExt;
        let mut saw_empty = false;
        let mut saw_active = false;
        for entry in std::fs::read_dir(&agents).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "agents-empty_00.slice" {
                if entry.metadata().unwrap().nlink() >= 2 {
                    assert!(slice_has_no_children(&entry), "empty slice must prune");
                }
                saw_empty = true;
            } else if name == "agents-seat_a.slice" {
                assert!(!slice_has_no_children(&entry), "slice with child scopes must not prune");
                saw_active = true;
            }
        }
        assert!(saw_empty && saw_active);

        // Adding a scope inside a previously empty slice immediately bumps st_nlink > 2 and is discovered.
        let newly_active = agents.join("agents-empty_00.slice/fleet-call-999.scope");
        std::fs::create_dir_all(&newly_active).unwrap();
        std::fs::write(newly_active.join("memory.high"), "2147483648\n").unwrap();
        std::fs::write(newly_active.join("cpu.stat"), "usage_usec 777\n").unwrap();
        let (tools2, calls2) = sample_agents_scopes(&dir, &look, true);
        let calls2 = calls2.expect("agents.slice exists");
        assert_eq!(tools2.len(), 4);
        assert_eq!(calls2.get(&newly_active.to_string_lossy().into_owned()), Some(&777));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn look_settings_cache_skips_unchanged_rereads_and_invalidates_on_change_or_removal() {
        let dir = std::env::temp_dir().join(format!("g5-look-settings-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pad = "x".repeat(64 * 1024);
        let settings_path = dir.join("settings.json");
        std::fs::write(&settings_path, json!({"stack.look_s": 45, "pad": pad}).to_string()).unwrap();

        let mut cache = SettingsCache::default();

        // Cold load reads 64+ KiB settings.json and caches parsed values.
        let s1 = cache.load(&dir).expect("cold load");
        assert_eq!(s1.look_s, 45.0);
        assert!(cache.entry.is_some());

        // 5 unchanged loads must read 0 bytes from settings.json.
        let before = fleetd_infra::proc::thread_read_bytes();
        for _ in 0..5 {
            let s = cache.load(&dir).expect("warm load");
            assert_eq!(s.look_s, 45.0);
        }
        if let (Some(b), Some(a)) = (before, fleetd_infra::proc::thread_read_bytes()) {
            let steady_read = a.saturating_sub(b);
            assert!(steady_read < 4096, "5 cached SettingsCache::load calls read {steady_read} B");
        }

        // Atomic replacement invalidates immediately.
        let tmp = dir.join("settings.json.tmp");
        std::fs::write(&tmp, json!({"stack.look_s": 75}).to_string()).unwrap();
        std::fs::rename(&tmp, &settings_path).unwrap();
        assert_eq!(cache.load(&dir).expect("after replace").look_s, 75.0);

        // Truncation / invalid JSON falls back cleanly and invalidates.
        std::fs::write(&settings_path, b"").unwrap();
        assert_eq!(cache.load(&dir).expect("after truncate").look_s, LookSettings::defaults().look_s);

        // Removal falls back cleanly to defaults and clears cache.
        std::fs::remove_file(&settings_path).unwrap();
        assert_eq!(cache.load(&dir).expect("after remove").look_s, LookSettings::defaults().look_s);
        assert!(cache.entry.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_headless_helpers_of_one_seat_are_distinguishable_and_opaque_ids_are_untouched() {
        let seat = "fleet-demobc-codex";
        let one = format!("helper-{seat}-task-1");
        let two = format!("helper-{seat}-task-2");
        let a = short_helper_id(seat, &one);
        let b = short_helper_id(seat, &two);
        assert_ne!(a, b, "two helpers of one seat must not print the same label: {a} vs {b}");
        assert_eq!(a, "task-1");
        assert_eq!(b, "task-2");
        // An opaque id (no matching owner prefix) keeps the first-12 form the page has always used.
        assert_eq!(short_helper_id(seat, "abcdef123456789"), "abcdef123456");
    }
}
