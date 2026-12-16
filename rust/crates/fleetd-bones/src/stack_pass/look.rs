//! The stack look: the hub layer's per-look readings of the residents and the pane slices, and the pane-weigh remedy
//! that acts on them. Gen3 fleetd/bones/stack.py's `stack-hub` Tick read both every `stack.look_s` (residents.py
//! `sample_residents`, stack.py `sample_pane_slices` over boxweight.py `pane_slices` and `pane_line`); the remedy is
//! stack.py `_mount_weigh` with PANE_WEIGH and boxweight.py `set_unit` (gen3 b7427c4a1cf0, 2b303514a63e, eab40443b498).
//!
//! The look is the registration `timer:kernel:tick:stack-hub`: it runs at its mount, then at the deadline
//! `stack.look_s` names (a reading with no change signal, docs/duty5-bones.md rule 3), and its result is changed
//! only when what it read moved. Every file is read through duty 0's no-follow reader; a file that does not read is
//! UNKNOWN (None, `PropValue::Unread`), never 0. Every bound is read from the live settings at each look and at each
//! remedy run (settings.rs), never at start. A slice the look reads off its line opens `pane-weigh/<slice>/<onset>`,
//! due at once and settled by the next look that reads it on its line or gone; the remedy writes only the properties that
//! read off, through the runner the composition binds. Only a front running from an installed release binds the
//! systemctl runner (gen3 live.py binds `weigh_run` in the live mount only), so a test front reads and sets nothing.

use super::births::{self, Births, BirthsSettings, SeatOf, Storm};
use super::hub::{
    self, Bars, ConsolePageSample, ConsolePagesRead, CostRead, CostSettings, CostWindow, DiscardProbe, HookCalls,
    HubReading, PhoneDoorRead, PhoneDoorStatus, ServiceSliceReading, SkillsRead, SkillsSnapshot, TimedPass,
    TimedPassesRead,
};
use super::rise::{RiseKind, RisePage};
use super::{
    boxweight_judge, boxweight_line_state, evaluate_weigh, judged_rows, p99, pane_judged, pane_slice_items,
    tool_judged, tool_scope_items, unread_files, JudgedProp, LayerState, PaneSliceReading, PropJudge, PropValue,
    ResidentSettings, ResidentSnapshot, ResidentState, ResidentUnitSample, StackItem, ToolScopeReading, WeighDecision,
};
use crate::health_passes::andon::{
    Andon, AndonConfig, DeliveryOutcome, HookReading, RecentHookReading, OVER, UNDER,
};
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::{clock_hm, secs, Answer, Breach, Obligation};
use crate::lane_passes::fnmatch_case;
use crate::settings::{file_values, value};
use crate::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// The ledger registration the look is mounted on (ledger/duty5.jsonl, interval `stack.look_s`).
pub const LOOK: &str = "timer:kernel:tick:stack-hub";
/// The remedy that sets a pane slice's line (gen3 stack.py PANE_WEIGH).
pub const REMEDY: &str = "pane-weigh";
/// The remedy that sets a tool call scope's line (gen3 stack.py TOOL_WEIGH, 21c0fa5171).
pub const TOOL_REMEDY: &str = "tool-weigh";
/// How deep under agents.slice a tool scope sits (gen3 boxweight.py TOOL_DEPTH).
const TOOL_DEPTH: usize = 3;
/// The remedy the seat bar's ask and stop obligations run (gen3 stack.py's "stack-wake").
const WAKE_REMEDY: &str = "stack-wake";
/// gen3 residents.py `_text`: one procfs or cgroup file read is bounded at 64 KiB.
const READ_MAX: u64 = 1 << 16;
/// gen3 stack.py `weigh`: a pass with under 50 ms of its budget left writes nothing more.
const PASS_FLOOR: Duration = Duration::from_millis(50);
/// gen3 boxweight.py `set_unit`: a refusal names at most 200 characters of what systemctl said.
const SAID_MAX: usize = 200;

pub(super) fn safe_duration_secs(secs: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

fn add_instant(base: Instant, dur: Duration) -> Instant {
    base.checked_add(dur)
        .or_else(|| base.checked_add(Duration::from_secs(86_400 * 365)))
        .unwrap_or(base)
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

/// The look's settings, read from the live settings at each look (settings.rs specs, gen3's keys and defaults).
#[derive(Clone, Debug)]
pub struct LookSettings {
    pub look_s: f64,
    pub slice_cpu_weight: u64,
    pub resident_slice: String,
    pub resident_units: Vec<String>,
    pub residents: ResidentSettings,
    pub pane_slices: Vec<String>,
    pub weight: u64,
    /// gen3 boxweight.py `pane_high`: `box_weight.pane_memory_high_gb` GiB as bytes, None at 0 (no line is set).
    pub pane_high: Option<u64>,
    pub pane_watch: bool,
    pub pane_pass_s: f64,
    /// gen3 boxweight.py tool scope settings (`21c0fa5171`): globs, MemoryHigh MiB, IOWeight, watch switch, pass budget.
    pub tool_scopes: Vec<String>,
    pub tool_memory_high_mb: u64,
    pub tool_io_weight: u64,
    pub tool_watch: bool,
    pub tool_pass_s: f64,
    /// The hub's bars and readers and the bars of the layers above it (hub.rs).
    pub bars: Bars,
    /// The bones clock's own cost budgets (hub.rs `clock_items`).
    pub cost: CostSettings,
    /// The task births bars (births.rs).
    pub births: BirthsSettings,
    // The outside-in front health reads (gen3 acceptq.py/deadlines.py, hotfix 6b1d8bf74fa0): the hub layer's
    // `accept queue <socket>` and `handler deadlines` rows.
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
    /// Discard/fstrim guard settings (gen3 `discards.py`; `work_passes/checks.rs`).
    pub discard_guard_enabled: bool,
    pub discard: crate::work_passes::checks::DiscardConfig,
    pub discard_probe_timeout_s: u64,
    /// ANDON's bars (gen3 stack.andon.*; health_passes::andon), judged on each look and printed on `fleet q stack`.
    pub andon: AndonConfig,
    /// Trigger names skipped by the dead-trigger guard (`hub.dead_trigger_ignore`).
    pub dead_trigger_ignore: Vec<String>,
    /// Shared bounded read timeout for `systemctl --user` reads (`bones.units_read_timeout_s`).
    pub units_read_timeout: Duration,
}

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
            slice_cpu_weight: get("servicetier.slice_cpu_weight")?.as_u64().unwrap_or(100),
            resident_slice: get("stack.hub.resident_slice")?.as_str().unwrap_or_default().to_owned(),
            resident_units: words("stack.hub.resident_units")?.unwrap_or_default(),
            residents: ResidentSettings {
                read_window_s: num("stack.hub.resident_read_window_s")?,
                read_mbps: num("stack.hub.resident_read_mbps")?,
                read_warmup_s: num("stack.hub.hook_start_grace_s")?,
                write_mbps: num("stack.hub.resident_write_mbps")?,
                growth_window_s: num("stack.hub.resident_growth_window_s")?,
                growth_min_s: num("stack.hub.resident_growth_min_s")?,
                growth_floor_s: num("stack.hub.resident_growth_floor_s")?,
                growth_mb_h: num("stack.hub.resident_growth_mb_h")?,
                growth_warmup_s: crate::settings::timed_value(
                    values,
                    "stack.hub.resident_growth_warmup_s",
                    secs(SystemTime::now()),
                )?
                .as_f64()
                .expect("checked as a count"),
                call_cores_pct: num("stack.hub.call_cores_pct")?,
            },
            pane_slices: words("box_weight.pane_slices")?.unwrap_or_default(),
            weight: get("box_weight.weight")?.as_u64().unwrap_or_default(),
            pane_high: Some(get("box_weight.pane_memory_high_gb")?.as_u64().unwrap_or_default() << 30)
                .filter(|b| *b > 0),
            pane_watch: get("box_weight.pane_watch")?.as_bool().unwrap_or_default(),
            pane_pass_s: num("box_weight.pane_pass_s")?,
            tool_scopes: words("box_weight.tool_scopes")?.unwrap_or_default(),
            tool_memory_high_mb: get("box_weight.tool_memory_high_mb")?.as_u64().unwrap_or_default(),
            tool_io_weight: get("box_weight.tool_io_weight")?.as_u64().unwrap_or_default(),
            tool_watch: get("box_weight.tool_watch")?.as_bool().unwrap_or_default(),
            tool_pass_s: num("box_weight.tool_pass_s")?,
            bars: Bars::read(values)?,
            cost: CostSettings::read(values)?,
            births: BirthsSettings::read(values)?,
            accept_sockets: words("stack.hub.accept_sockets")?.unwrap_or_default(),
            accept_queue_floor: num("stack.hub.accept_queue_floor")?,
            accept_trend_s: num("stack.hub.accept_trend_s")?,
            accept_start_grace_s: num("stack.hub.accept_start_grace_s")?,
            attempt_age_max_s: num("front.attempt_age_max_s")?,
            deadline_window_s: num("stack.hub.deadline_window_s")?,
            deadline_share_pct: num("stack.hub.deadline_share_pct")?,
            deadline_min_count: num("stack.hub.deadline_min_count")?,
            store_open_steps_max_pct: num("stack.hub.store_open_steps_max_pct")?,
            store_pages_max_pct: num("stack.hub.store_pages_max_pct")?,
            hook_recent_window_s: num("stack.hook_recent_window_s")?,
            hook_recent_min_calls: get("stack.hook_recent_min_calls")?.as_u64().unwrap_or_default(),
            stall: super::stall::StallSettings::read(values)?,
            discard_guard_enabled: get("stack.hub.discard_guard_enabled")?.as_bool().unwrap_or(true),
            discard: crate::work_passes::checks::DiscardConfig {
                sustained_s: num("stack.hub.discard_sustained_s")?,
                psi_pct: num("stack.hub.discard_psi_pct")?,
                fstrim_sustained_s: num("stack.hub.fstrim_sustained_s")?,
            },
            discard_probe_timeout_s: get("stack.hub.discard_probe_timeout_s")?.as_u64().unwrap_or(3),
            andon: AndonConfig {
                enabled: get("stack.andon.enabled")?.as_bool().unwrap_or_default(),
                readings: get("stack.andon.readings")?.as_u64().unwrap_or_default() as usize,
                lift_s: num("stack.andon.lift_s")?,
                // ANDON judges on the hub look's own cadence (gen3 andon.py reads stack.look_s).
                look_s: num("stack.look_s")?,
                rooms: words("stack.andon.rooms")?.unwrap_or_default(),
                exempt_seats: words("stack.andon.exempt_seats")?.unwrap_or_default(),
                integrator_seat: get("seats.integrator_seat")?.as_str().unwrap_or_default().to_owned(),
            },
            dead_trigger_ignore: words(crate::dead_trigger::DEAD_TRIGGER_IGNORE_KEY)?.unwrap_or_default(),
            units_read_timeout: safe_duration_secs(num("bones.units_read_timeout_s")?),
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

    /// gen3 boxweight.py `pane_slices`' rules: (glob, weight) of each entry that names a slice directly under the user manager;
    /// an entry with no number takes `box_weight.weight`, one with a bad number or a weight outside 1..10000 is skipped.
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
            .then(|| self.pane_rules().into_iter().find(|(p, _)| fnmatch_case(p, slice)).map(|(_, w)| (w, self.pane_high)))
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

    /// Whether a unit name is a tool call's scope (`box_weight.tool_scopes` globs, rejecting path traversal or leading `-`).
    pub fn is_tool_scope(&self, name: &str) -> bool {
        name.ends_with(".scope")
            && !name.contains('/')
            && !name.starts_with('-')
            && self.tool_scopes.iter().any(|g| !g.is_empty() && fnmatch_case(g, name))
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

/// The user manager's cgroup directory from this process's own unified line (gen3 slicelimits.py `fleet_slice`'s parent):
/// the path up to agents.slice, else through the first `user@<uid>.service`. None: no such line or no manager on it.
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

/// (rchar, wchar) of one process from ONE read of its io file, each None where it does not read (gen3 residents.py `_io`).
fn io_counters(proc: &Path, pid: u32) -> (Option<u64>, Option<u64>) {
    let raw = text(&proc.join(pid.to_string()).join("io")).unwrap_or_default();
    let field = |key: &str| {
        raw.lines().find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| *k == key)
                .and_then(|(_, v)| v.trim().parse().ok())
        })
    };
    (field("rchar"), field("wchar"))
}

/// A `Key: N kB` line of /proc/<pid>/<leaf> (gen3 residents.py `_kb`).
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

/// Start ticks of one process from `/proc/<pid>/stat` field 22 (gen3 residents.py `_start_ticks`).
fn start_ticks_of(proc: &Path, pid: u32) -> Option<u64> {
    let raw = text(&proc.join(pid.to_string()).join("stat"))?;
    raw.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

/// Host uptime in seconds from `/proc/uptime` read once per look (gen3 dc326d1ec627).
pub(crate) fn sample_uptime(proc: &Path) -> Option<f64> {
    text(&proc.join("uptime"))?
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// PID plus start ticks: a reused numeric PID is a different population (gen3 residents.py `_identities`).
fn identities(proc: &Path, pids: &[u32]) -> Option<Vec<(u32, u64)>> {
    pids.iter()
        .map(|&pid| Some((pid, start_ticks_of(proc, pid)?)))
        .collect()
}

fn sum(parts: &[Option<u64>], stable: bool) -> Option<u64> {
    stable.then(|| parts.iter().copied().sum::<Option<u64>>()).flatten()
}

/// Each resident unit's direct processes: identity, rchar, wchar, and per-process RSS/IO read between two reads of each
/// process's own start ticks (gen3 residents.py `sample_residents`, bb7f085da633). None: the resident slice does not
/// list. A short-lived helper churning in the unit never drops or resets another stable process's memory or IO entry.
pub fn sample_residents(
    manager: &Path,
    proc: &Path,
    look: &LookSettings,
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
        .filter(|n| look.resident_units.iter().any(|p| fnmatch_case(p, n)))
    {
        let unit = slice.join(&name);
        let Some(ps) = pids(&unit) else {
            out.insert(
                name,
                ResidentUnitSample {
                    identity: None,
                    rchar: None,
                    rss_kb: None,
                    smaps_rss_kb: None,
                    wchar: None,
                    procs: Some(BTreeMap::new()),
                    proc_io: Some(BTreeMap::new()),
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
        let mut rchar = Vec::with_capacity(ps.len());
        let mut wchar = Vec::with_capacity(ps.len());
        let mut rss = Vec::with_capacity(ps.len());
        let mut smaps = Vec::with_capacity(ps.len());
        for &p in &ps {
            let before = start_ticks_of(proc, p);
            let (rc, wc) = io_counters(proc, p);
            let vmrss = kb(proc, p, "status", "VmRSS");
            let smaps_rss = kb(proc, p, "smaps_rollup", "Rss");
            rchar.push(rc);
            wchar.push(wc);
            rss.push(vmrss);
            smaps.push(smaps_rss);
            if let Some(start) = before {
                if start_ticks_of(proc, p) == Some(start) {
                    procs.insert((p, start), (vmrss, smaps_rss));
                    proc_io.insert((p, start), (rc, wc));
                }
            }
        }
        let stable = identity.is_some() && pids(&unit).as_ref() == Some(&ps) && identities(proc, &ps) == identity;
        out.insert(
            name,
            ResidentUnitSample {
                identity: identity.filter(|_| stable),
                rchar: sum(&rchar, stable),
                rss_kb: sum(&rss, stable),
                smaps_rss_kb: sum(&smaps, stable),
                wchar: sum(&wchar, stable),
                procs: Some(procs),
                proc_io: Some(proc_io),
            },
        );
    }
    Some(out)
}

/// Read `cpu.idle` and `cpu.weight` of the fleet service slice (`stack.hub.resident_slice`) under `manager`,
/// via the no-follow `text` reader (gen3 stack.py `fleet service slice class`). Unreadable files stay `None` with `why`.
pub fn sample_service_slice(manager: Option<&Path>, look: &LookSettings) -> ServiceSliceReading {
    let slice = look.resident_slice.clone();
    if !is_safe_rel_path(&slice) {
        return ServiceSliceReading {
            slice,
            cpu_idle: None,
            cpu_weight: None,
            why: Some("stack.hub.resident_slice is not a valid relative cgroup path".into()),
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

/// One slice's cpu.weight, io weight and memory.high as read now (gen3 boxweight.py `pane_line`): an io.weight that is not
/// there is `Absent` (no io controller delegated: nothing to judge); anything else that does not read is `Unread`.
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

/// Every slice directly under the user manager that a `box_weight.pane_slices` glob names, the first matching entry's
/// weight, and its line as read (gen3 stack.py `sample_pane_slices`). Empty: no such slice, or the manager does not list.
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
            let &(_, want) = rules.iter().find(|(p, _)| fnmatch_case(p, &name))?;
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

/// One tool call scope's memory.high and io weight as read now (gen3 boxweight.py `tool_line`): an absent `io.weight` is
/// `Absent` (no io controller delegated); anything else that does not read is `Unread`.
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

/// Every tool call scope under `<manager>/agents.slice` up to `TOOL_DEPTH` slices deep that a `box_weight.tool_scopes`
/// glob names, with its memory.high and io.weight as read (gen3 boxweight.py `tool_scopes`, stack.py `sample_tool_scopes`).
pub fn sample_tool_scopes(manager: &Path, look: &LookSettings) -> Vec<ToolScopeReading> {
    if look.tool_scopes.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut stack = vec![(manager.join("agents.slice"), 0usize)];
    while let Some((at, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else {
            continue;
        };
        for entry in entries.flatten() {
            // file_type() does not follow symlinks (gen3 `is_dir(follow_symlinks=False)`).
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.ends_with(".scope") && look.is_tool_scope(&name) {
                let p = entry.path();
                let (high, io) = tool_line(&p);
                out.push(ToolScopeReading {
                    name,
                    path: p.to_string_lossy().into_owned(),
                    high,
                    io,
                });
            } else if name.ends_with(".slice") && depth < TOOL_DEPTH {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    out
}

// -- The held reading -------------------------------------------------------------------------------------------------

/// One seat-bar run's acted-on marks (gen3 `holder.seat_births[unit]`): the run's `since` and whether its ask and stop
/// obligations already opened.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeatMark {
    pub since: f64,
    pub ask: bool,
    pub stop: bool,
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
    /// The tool call scopes and their lines as the latest look read them (gen3 `holder.tool_scopes`, 21c0fa5171).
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
    /// Why the stack wake's onsets did not read or persist (wake.rs), named on `fleet q stack` as gen3's query does.
    pub wake_error: Option<String>,
    /// The latest look's task births: the counter ring, its rates and the slice a look over the bar took (births.rs).
    pub births: Option<Births>,
    /// The births storm the look holds (gen3 stack.py `_storm`, run by the hub look itself so a storm no later pass sees
    /// is still held): its onset, last look and whether its one page went. The wake keeps it in the onset file.
    pub storm: Option<Storm>,
    /// What the look read at the held storm's first look: its onset, the births item and the slice that look took. The
    /// page carries these, whether or not the storm still blows when it is sent (gen3 `_storm` obligates with them).
    pub storm_read: Option<(i64, StackItem, Option<births::Slice>)>,
    /// The seat bar's acted-on runs (gen3 stack.py `holder.seat_births`): {seat cgroup: its run's since and which
    /// steps already opened}. In memory only, as gen3's holder is.
    pub seat_births: BTreeMap<String, SeatMark>,
    last: Option<BTreeMap<String, ResidentUnitSample>>,
    /// Each off slice's onset: one episode keeps one obligation (gen3 `weigh_onsets`).
    onsets: BTreeMap<String, i64>,
    /// One look's remedy writes share `box_weight.pane_pass_s`: (the look, when its budget ends).
    pass: Option<(f64, Instant)>,
    /// Each off tool scope's onset: one episode keeps one `tool-weigh` obligation.
    tool_onsets: BTreeMap<String, i64>,
    /// One look's `tool-weigh` writes share `box_weight.tool_pass_s`: (the look, when its budget ends).
    tool_pass: Option<(f64, Instant)>,
    /// Live reader for the front's oldest running write attempt, bound once the front starts.
    attempt_reader: Option<super::deadlines::AttemptRead>,
    /// The outside-in front reads (gen3 acceptq.py `accept_ring`/`accept` and deadlines.py
    /// `deadline_calls`/`deadline_cursor`/`deadline_start` held in the hub reading).
    pub accept: super::acceptq::AcceptState,
    pub deadlines: super::deadlines::DeadlineState,
    /// The layers above the hub as the layers look last read them (layers.rs, on `timer:kernel:tick:stack-fab`).
    pub layers: super::layers::LayerReads,
    /// Desktop-stall receipt reading (`timer-wake p99`, `keystroke echo`; stall.rs).
    pub(crate) stall: super::stall::StallReading,
    /// The front's store opening recorded at start (`store_items`, mod.rs).
    pub store_opening: Option<super::StoreOpening>,
    /// Sole native front's hook tail summary (`hook_bar`, hook_bar.rs).
    pub hook_tail: Option<super::NativeFronts>,
    /// The ANDON judge the look feeds each run and `fleet q stack` prints (health_passes::andon; gen3 andon.py).
    pub andon: Option<AndonHeld>,
}

pub type Held = Arc<Mutex<Hub>>;

/// The ANDON judge the look feeds each run and `fleet q stack` prints (health_passes::andon; gen3 andon.py).
pub type AndonHeld = Arc<Mutex<Andon>>;

/// Bind the live front's oldest-running-attempt reader so each hub look judges `running attempts`
/// against `front.attempt_age_max_s`.
pub fn bind_attempt_reader(hub: &Held, reader: super::deadlines::AttemptRead) {
    hold(hub).attempt_reader = Some(reader);
}

impl Hub {
    /// The hub items the look feeds, as of `now` (gen3 stack.py `hub_items`, residents.py `items` and stack.py
    /// `pane_slice_items`). A look older than four `stack.look_s` is no reading: the hub reading is broken.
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
                // Births over their bar read against the hub gauges beside them (gen3 32983a417bb1's effect gate).
                let born = births::items(&look.births, b, &items);
                items.extend(born);
            }
            items.extend(hub::clock_items(self.clock.as_ref(), &look.cost));
            items.push(hub::service_slice_item(look.slice_cpu_weight, &self.service_slice));
            items.push(hub::timed_passes_item(&look.bars, self.timed_passes.as_deref(), at));
            items.push(hub::phone_door_item(self.phone_door.as_ref()));
            items.push(hub::console_pages_item(&look.bars, self.console_pages.as_deref()));
            items.push(hub::skills_item(look.look_s, self.skills.as_ref(), now));
            items
        };
        out.extend(pane_slice_items(look.look_s, at, &self.panes, now));
        let (want_high, want_io) = look.tool_want();
        out.extend(tool_scope_items(look.look_s, at, want_high, want_io, &self.tools, now));
        out.extend(super::acceptq::items(&self.accept, look, at));
        out.extend(super::deadlines::items(&self.deadlines, look, at));
        out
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
        let changed = self.at.is_none()
            || self.last != snap.residents
            || self.panes != sample.panes
            || self.tools != sample.tools
            || self.manager != sample.manager
            || self.reading != sample.reading
            || self.service_slice != sample.service_slice
            || self.stall != sample.stall
            || snap.call_usec.is_some();
        self.residents.derive(&snap, &look.residents);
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

    /// The slices to open an obligation for: each off one with its onset, while the watch is on. An onset lasts while its
    /// slice is held and not OK (gen3 stack.py `_mount_weigh` predicate).
    fn offs(&mut self, now: i64, watch: bool) -> Vec<(PaneSliceReading, i64)> {
        let held: BTreeMap<String, PropJudge> = self
            .panes
            .iter()
            .map(|s| (s.name.clone(), boxweight_line_state(&judged(s))))
            .collect();
        self.onsets
            .retain(|n, _| held.get(n).is_some_and(|s| *s != PropJudge::Ok));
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
                let at = *self.onsets.entry(s.name.clone()).or_insert(now);
                (s, at)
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

    /// The tool scopes to open a `tool-weigh` obligation for: each off one with its onset, while `box_weight.tool_watch` is on.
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
}

/// One look over `roots` under `look`, the hook calls from `hook` (gen3 stack.py `hub_tick`'s reads).
pub fn sample(roots: &Roots, look: &LookSettings, hook: Option<&HookCalls>) -> Sample {
    sample_in(roots, look, hook, None, None, None)
}

fn sample_in(
    roots: &Roots,
    look: &LookSettings,
    hook: Option<&HookCalls>,
    release_root: Option<&Path>,
    global_dir: Option<&Path>,
    state_root: Option<&Path>,
) -> Sample {
    let manager = user_manager(roots);
    let residents = match (&manager, look.resident_units.is_empty()) {
        (Some(m), false) => sample_residents(m, &roots.proc, look),
        _ => None,
    };
    let panes = manager.as_deref().map(|m| sample_pane_slices(m, look)).unwrap_or_default();
    let tools = manager.as_deref().map(|m| sample_tool_scopes(m, look)).unwrap_or_default();
    let call_usec = manager.as_deref().filter(|_| look.bars.call_walk).and_then(hub::sample_calls);
    let service_slice = sample_service_slice(manager.as_deref(), look);
    let uptime_s = sample_uptime(&roots.proc);
    let stall = super::stall::sample(&look.stall, release_root, global_dir, state_root);
    Sample {
        reading: hub::sample_hub(roots, &look.bars, hook),
        service_slice,
        manager,
        residents,
        panes,
        tools,
        call_usec,
        uptime_s,
        stall,
    }
}

/// Callback returning the front's store opening once the identity store has opened.
pub type StoreOpeningRead = Arc<dyn Fn() -> Option<super::StoreOpening> + Send + Sync>;

/// Callback returning the sole native front's hook tail reading for `hook steady-state p99`.
pub type HookTailRead = Arc<dyn Fn() -> super::NativeFronts + Send + Sync>;

/// gen3 stack.py's `dict(steady, recent=recent_hook(setting, reading))` over this front's one hook ring
/// (health_passes::andon::HookReading): the since-start steady p99 the look already judged (`sample_hub`) against
/// `stack.hub.hook_p99_ms`, and the calls of the last `stack.andon.lift_s` for the lift, under the same start grace.
/// With no hook host bound both stay unmeasured (state None), so ANDON reads UNKNOWN, never ok.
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
        // No hook host bound: no short window at all, so ANDON's long-bar fallback judges (gen3 window_s None).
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

/// Reads the dead-trigger guard's verdicts for the hub layer: given the look's `hub.dead_trigger_ignore` list and
/// `bones.units_read_timeout_s`, returns `Ok(verdicts)` or `Err(why)` when the listing/show failed.
pub type DeadTriggersRead = Arc<
    dyn Fn(&[String], Duration) -> Result<Vec<crate::dead_trigger::TriggerVerdict>, String> + Send + Sync,
>;

/// The live user-manager dead-trigger reader, bound only on a live installed resident front.
pub fn live_dead_triggers() -> DeadTriggersRead {
    Arc::new(|ignore: &[String], timeout: Duration| crate::dead_trigger::read_live(ignore, timeout))
}

/// The outside-in front reads the look adds each look (gen3 stack.py `accept_read` and `deadline_folder` live bindings):
/// the front's state root (serve-phase.json and `run/` under it), the front recorder's folder, the listener table
/// source (the kernel's sock_diag dump live; a test's table in a tooth), and the dead-trigger guard reader (live
/// resident only; fixture in a tooth; None in pure/staged looks), plus optional store opening, hook tail,
/// and path roots for receipt resolution. None bound: no accept, deadline, store, or hook-steady rows.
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
    /// Names the seat a seat cgroup is (gen3 stack.mount's `seat_of`); None: every run reads UNKNOWN and nobody is
    /// asked (the hub item still names it).
    seat_of: Option<SeatOf>,
    /// The births attribution slice (gen3 stack.mount's `births_slice`); None: `births::attribute` over `roots.proc`.
    births_slice: Option<births::SliceFn>,
    /// Opens births obligations whether or not the pane-weigh runner is bound (gen3 `kernel.obligate`).
    opener: Opener,
    pending_rises: PendingRises,
    /// Bound only with a runner: without one no obligation opens (gen3 mounts the subscription with `weigh_run` only).
    open: Option<Opener>,
    front: Option<FrontRead>,
    /// ANDON, observed on each look and printed by `fleet q stack` (gen3 stack.py's `andon`).
    andon: AndonHeld,
}

impl Body for Look {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let look = match LookSettings::load(&self.state_root) {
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
        ctx.wake_in(safe_duration_secs(look.look_s));
        let at = secs(ctx.now);
        let release_root = self.front.as_ref().and_then(|f| f.release_root.as_deref());
        let global_dir = self.front.as_ref().and_then(|f| f.global_dir.as_deref());
        let mut got = sample_in(&self.roots, &look, self.hook.as_ref(), release_root, global_dir, Some(&self.state_root));
        if let Some(read) = self.front.as_ref().and_then(|f| f.dead_triggers.as_ref()) {
            got.reading.dead_triggers = Some(read(&look.dead_trigger_ignore, look.units_read_timeout));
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
            .map(|r| SkillsSnapshot { at, reading: r() });
        let timed_passes = self.passes.as_ref().map(|read| read());
        let clock = self.cost.as_ref().and_then(|read| read(at, look.cost.window_s));
        // A look over the births bar takes its slice here, up to `stack.hub.births_slice_s` on this job's thread, as
        // gen3's hub look did; the hub is not held meanwhile.
        let before = hold(&self.hub).births.clone();
        let mut born = match &self.births_slice {
            Some(slice) => {
                births::look_with(&self.roots.proc, at, before.as_ref(), &look.births, slice.as_ref())
            }
            None => births::look(&self.roots.proc, at, before.as_ref(), &look.births),
        };
        births::seat_runs(&mut born, before.as_ref(), &look.births, self.seat_of.as_ref());
        let births_s = look.births.clone();
        let watch = look.pane_watch;
        let tool_watch = look.tool_watch;
        let tool_want = look.tool_want();
        // The outside-in front reads (gen3 stack.py hub_tick): the accept queue from the kernel's sock_diag dump, never
        // the front, and the handler deadlines from the front recorder's hour files. Both run only where a front root is
        // bound; a test that binds none reads no rows.
        let mut front_reads = None;
        if let Some(front) = &self.front {
            let reader: &dyn Fn() -> io::Result<super::acceptq::ListenerTable> = match front.listeners.as_deref() {
                Some(f) => f,
                None => &super::acceptq::unix_listeners,
            };
            let sample = super::acceptq::sample(&look, &front.root, reader);
            let phase_pid = sample.as_ref().and_then(|s| s.phase.as_ref()).map(|p| p.pid);
            // The owner candidates of this look (gen3 acceptq._candidates): each resident unit's processes the same look
            // read (the pid half of its stable identity), then the pid serve-phase.json names.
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
        let attempt_reader = hold(&self.hub).attempt_reader.clone();
        let attempt_sample = attempt_reader.as_ref().map(|r| r.read());
        // ANDON judges this look's hook bar (gen3 stack.py `hub_tick`'s `andon.observe`): the steady p99 the look read
        // and the last stack.andon.lift_s of calls. Observed before publishing `hub` so `fleet q stack` reads matching
        // state without nesting the two locks.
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
            hub.deadlines.calls.clone(),
            hub.deadlines.start,
            hub.deadlines.attempt_bound,
            hub.deadlines.oldest_attempt.clone(),
        );
        if let (Some(front), Some((sample, phase_pid, candidates))) = (&self.front, front_reads) {
            super::acceptq::derive(&mut hub.accept, sample, at, &look, &candidates, &self.roots.proc);
            super::deadlines::derive(
                &mut hub.deadlines,
                at,
                &look,
                front.deadline_folder.as_deref(),
                &self.roots.proc,
                phase_pid,
            );
        }
        if let Some(sample) = attempt_sample {
            super::deadlines::derive_attempts(&mut hub.deadlines, sample);
        }
        // The front reads move the held reading when the sample or the window's calls do (the cursor's offsets alone
        // never do: an unchanged journal is no change).
        let health_changed = hub.accept.last != was_accept
            || hub.deadlines.seen != was_deadlines.0
            || hub.deadlines.calls != was_deadlines.1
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
        let changed = hub.absorb(at, look, got) || moved || health_changed;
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
        // The seat bar (gen3 stack.py `_seat_births`): a seat cgroup at or over its bar for the window gets ONE direct
        // ask naming its spawner; past the stop line, with the stop on, ONE stop of the spawner's tree. A run no seat
        // owns (UNKNOWN) asks nobody: the hub item names it and the hub's own bar and storm page as before.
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
        let manager = hub.manager.clone();
        drop(hub);
        for ob in seat_obs {
            let id = ob.id.clone();
            if let Err(e) = self.opener.obligate(ob) {
                hold(&self.hub).error = Some(format!("{id}: {e}"));
            }
        }
        if !self.pending_rises.0.is_empty() {
            let route = super::wake::WakeSettings::load(&self.state_root);
            if let Some(why) = self.pending_rises.open(route.seat(), ctx.now, |ob| self.opener.obligate(ob)) {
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

/// Confirmed gone ONLY on `NotFound`; any other stat error (`EACCES`/`EIO`/`ELOOP`) or non-dir is UNKNOWN.
fn slice_gone(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(format!("{} ({e})", path.display())),
        Ok(m) if m.is_dir() => Ok(false),
        Ok(_) => Err(format!("{} is not a directory", path.display())),
    }
}

/// `pane-weigh/<slice>/<onset>`, due at once: discharged ONLY by a look that reads the slice on its line or its directory
/// confirmed gone, never by a look that did not read it (gen3 stack.py `settled`).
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

/// `tool-weigh/<scope>/<onset>`, due at once: discharged ONLY by a look that reads the scope on its line or its
/// directory confirmed gone (gen3 stack.py `TOOL_WEIGH` / `settled`, 21c0fa5171).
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

/// The seat bar's obligations for this look (gen3 stack.py `_seat_births`): each run no seat owns is skipped (UNKNOWN
/// asks nobody); a named seat's run opens `stack/seat-births/ask/<unit>/<since>` once it has held
/// `stack.hub.births_seat_window_s`, and `stack/seat-births/stop/<unit>/<since>` once it has held
/// `stack.hub.births_seat_stop_s` with `stack.hub.births_seat_stop` on — each once per run, due at once, discharged by
/// its remedy alone (gen3's `lambda k, now: None`).
pub fn seat_births(hub: &mut Hub, born: &Births, s: &BirthsSettings) -> Vec<Obligation> {
    let runs = &born.seats;
    hub.seat_births.retain(|unit, _| runs.contains_key(unit));
    let mut obs = Vec::new();
    for (unit, run) in runs {
        let held = hub.seat_births.entry(unit.clone()).or_insert(SeatMark { since: run.since, ..SeatMark::default() });
        if held.since != run.since {
            *held = SeatMark { since: run.since, ..SeatMark::default() };
        }
        let Some(seat) = run.seat.clone() else { continue };
        let ran = run.seen - run.since;
        for (step, due, on) in [("ask", s.seat_window_s, true), ("stop", s.seat_stop_s, s.seat_stop)] {
            let done = if step == "ask" { held.ask } else { held.stop };
            if on && ran >= due && !done {
                if step == "ask" {
                    held.ask = true;
                } else {
                    held.stop = true;
                }
                let since = run.since as i64;
                obs.push(Obligation {
                    id: format!("stack/seat-births/{step}/{unit}/{since}"),
                    owner: seat.clone(),
                    deadline: crate::clock::safe_system_time(run.seen.max(0.0)),
                    remedy: WAKE_REMEDY.into(),
                    args: json!({"seat": seat, "seat_births": step, "run": run, "stop_on": s.seat_stop}),
                    why: format!(
                        "{unit} over the births seat bar since {}: {step}",
                        clock_hm(Some(run.since))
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
            let ob = Obligation {
                id: id.clone(),
                owner: seat.to_owned(),
                deadline: now,
                remedy: WAKE_REMEDY.into(),
                args: json!({"seat": seat, "births_rise": kind, "minute": minute, "text": page.text}),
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
        let original = RisePage { kind: RiseKind::Births, minute: 51, text: "original births reading".into() };
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        pending.remember(std::slice::from_ref(&original));

        let no_route = pending.open(None, now, |_| panic!("no recipient, so do not open"));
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
        let failed = pending.open(Some("lead-a"), now, |ob| {
            check(ob);
            Err("registry did not accept it".into())
        });
        assert_eq!(failed.as_deref(), Some("stack/births-rise/births/51: registry did not accept it"));
        pending.remember(&[RisePage { minute: 60, text: "a later rise".into(), ..original }]);
        assert_eq!(pending.0.len(), 1);

        let accepted = pending.open(Some("lead-a"), now, |ob| {
            check(ob);
            Ok(true)
        });
        assert!(accepted.is_none());
        assert_eq!(attempted, [id, id]);
        assert!(pending.open(Some("lead-a"), now, |_| panic!("accepted pages are not reopened")).is_none());
    }

    #[test]
    fn an_already_registered_rise_is_done_and_does_not_block_the_other_kind() {
        let mut pending = PendingRises::default();
        pending.remember(&[
            RisePage { kind: RiseKind::Births, minute: 11, text: "births".into() },
            RisePage { kind: RiseKind::ShortLivedCores, minute: 11, text: "CPU".into() },
        ]);
        let mut attempted = Vec::new();
        assert!(pending.open(Some("lead-a"), SystemTime::UNIX_EPOCH, |ob| {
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

/// gen3 boxweight.py `set_unit`: `systemctl --user set-property --runtime <unit> <Property=value>...`.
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

/// The pane-weigh remedy over the look's held reading, writing through `run` (gen3 stack.py `_mount_weigh` `weigh`): it
/// rechecks its own slice and sets only the properties that read off; a set that did not happen, or a slice still off
/// after it, answers Retry, so the onset's one obligation is tried again every look.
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
            return retry("box_weight.pane_watch is off".into());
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
                return Answer::Done(format!("box weight: pane slice {name} says CPUWeight={}", want.0))
            }
            WeighDecision::RetryUnknown(why) => return retry(why),
            WeighDecision::WriteOff(w) => w,
        };
        let budget = safe_duration_secs(look.pane_pass_s);
        let end = {
            let mut held = hold(&hub);
            let at = held.at.unwrap_or_default();
            match held.pass {
                Some((look_at, end)) if look_at == at => end,
                _ => held.pass.insert((at, add_instant(Instant::now(), budget))).1,
            }
        };
        let left = end.saturating_duration_since(Instant::now());
        if left <= PASS_FLOOR {
            return retry(format!(
                "this pass spent its box_weight.pane_pass_s {}s on other pane slices",
                super::fmt_g(look.pane_pass_s)
            ));
        }
        let share = left.min(budget / u32::try_from(offs.max(1)).unwrap_or(u32::MAX));
        if let Err(e) = run(&set_property_argv(&name, &writes), share) {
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
        Answer::Done(format!("box weight: pane slice {name} weighed {wrote}"))
    })
}

/// The tool-weigh remedy over the look's held reading, writing through `run` (gen3 stack.py `_mount_weigh` `TOOL_WEIGH`,
/// 21c0fa5171): it rechecks its own scope and sets only the properties that read off; a set that did not happen, or a
/// scope still off after it, answers Retry, so the onset's one obligation is tried again every look.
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
            return retry("box_weight.tool_watch is off".into());
        }
        if !look.is_tool_scope(&name) {
            return Answer::Done(format!(
                "box weight: {name} is no longer a tool scope the look reads (box_weight.tool_scopes) or has ended"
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
        let budget = safe_duration_secs(look.tool_pass_s);
        let end = {
            let mut held = hold(&hub);
            let at = held.at.unwrap_or_default();
            match held.tool_pass {
                Some((look_at, end)) if look_at == at => end,
                _ => held.tool_pass.insert((at, add_instant(Instant::now(), budget))).1,
            }
        };
        let left = end.saturating_duration_since(Instant::now());
        if left <= PASS_FLOOR {
            return retry(format!(
                "this pass spent its box_weight.tool_pass_s {}s on other tool scopes",
                super::fmt_g(look.tool_pass_s)
            ));
        }
        let share = left.min(budget / u32::try_from(offs.max(1)).unwrap_or(u32::MAX));
        if let Err(e) = run(&set_property_argv(&name, &writes), share) {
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

/// Mount the look on `bones`, reading `roots` and the hook host's ring `hook`; with `run`, the pane-weigh remedy that
/// writes through it; with `front`, the outside-in front reads (gen3 stack.py's `accept_read`/`deadline_folder`
/// bindings); and `fleet q stack` over its held reading (view.rs). The handle is the held reading.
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
    mount_seat(bones, roots, run, hook, cost, None, None, front)
}

/// The same with the seat bar's seat resolver bound (gen3 stack.mount's `seat_of`): who a seat cgroup is, or None —
/// every run then reads UNKNOWN and nobody is asked.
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
        pending_rises: PendingRises::default(),
        open,
        front,
        andon,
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
        let got = sample_residents(&manager, &dir.join("proc"), &look);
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
}
