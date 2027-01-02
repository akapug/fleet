//! Bounded background probes for `NodeRecord` and the `JobEngine` quarantine map.

use crate::engine::{JobEngine, OUTSIDE_FREE_KEY, OUTSIDE_MEM_KEY};
use crate::node_runner::{ssh_refused_at_handshake, NodeRunner, RUST_TARGET_SH, SshOutput};
use crate::requirements::{self, BROWSER, HOST_FACT, INSTALLED_TARGETS_LIMIT, JOB_ASK_KINDS, LEAN_TOOLCHAIN, PROBE, RUST_TARGET, RUST_TOOLCHAIN_TARGET};

/// Every `capabilities` key the node probe writes into a node record, in the order of the readings
/// `commit_outcome` zips with it. Tests that compare state across the async local probe strip exactly these.
pub const PROBE_CAPABILITIES: [&str; 11] = [RUST_TARGET, RUST_TOOLCHAIN_TARGET, BROWSER, PROBE, HOST_FACT, LEAN_TOOLCHAIN,
    JOB_ASK_KINDS[0], JOB_ASK_KINDS[1], JOB_ASK_KINDS[2], JOB_ASK_KINDS[3], JOB_ASK_KINDS[4]];
/// A node record's kinds of PROBE_CAPABILITIES whose last reading stands though a later probe did not read them: each with
/// the first such probe's time in ms. One missed answer never empties what a node was measured to hold.
pub const CAPABILITIES_UNREAD: &str = "capabilities_unread";
/// When a node's slow facts (PROBE_CAPABILITIES but its browser folder) were last asked and how that went (`ToolsRead`). Kept
/// with the readings over a restart of fabd (sqlite_store); gone, the next probe asks them.
pub(crate) const TOOLS_READ: &str = "tools_read";
/// How many probes those readings stand for before one asks them again: ten minutes at the shipped placement.probe_interval_ms.
const TOOLS_EVERY_PROBES: u64 = 120;
use crate::store::{FabStore, NodeRecord};
use crate::{now_ms, ErrorCode, FabConfig, FabError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Sensor paths & no-follow sensor readers
// ---------------------------------------------------------------------------

/// Read a `/proc` or cgroup sensor file as UTF-8 without following a final symlink or hanging on a FIFO.
fn read_sensor_text(path: &Path) -> std::io::Result<String> {
    let bytes = fleetd_infra::fs::read_regular(path)?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[derive(Debug, Clone)]
pub struct SensorPaths {
    pub proc_root: PathBuf,
    pub cgroup_root: PathBuf,
    /// Optional delegated `local_cgroup_root` whose `user-N.slice` ancestor is measured.
    pub local_cgroup_root: Option<PathBuf>,
}

impl Default for SensorPaths {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            local_cgroup_root: None,
        }
    }
}

impl SensorPaths {
    pub fn with_local_cgroup_root(mut self, root: Option<PathBuf>) -> Self {
        self.local_cgroup_root = root;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuStatSample {
    pub idle: u64,
    pub total: u64,
}

/// Read aggregate CPU jiffies from `<proc_root>/stat`. Returns `None` if unreadable or malformed.
pub fn read_cpu_stat(proc_root: &Path) -> Option<CpuStatSample> {
    let text = read_sensor_text(&proc_root.join("stat")).ok()?;
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let mut nums = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse::<u64>);
    let user = nums.next()?.ok()?;
    let nice = nums.next()?.ok()?;
    let system = nums.next()?.ok()?;
    let idle = nums.next()?.ok()?;
    let iowait = nums.next().and_then(Result::ok).unwrap_or(0);
    let irq = nums.next().and_then(Result::ok).unwrap_or(0);
    let softirq = nums.next().and_then(Result::ok).unwrap_or(0);
    let steal = nums.next().and_then(Result::ok).unwrap_or(0);
    let idle_all = idle.saturating_add(iowait);
    let total = user
        .saturating_add(nice)
        .saturating_add(system)
        .saturating_add(idle_all)
        .saturating_add(irq)
        .saturating_add(softirq)
        .saturating_add(steal);
    Some(CpuStatSample {
        idle: idle_all,
        total,
    })
}

/// Compute measured idle percentage `[0.0, 100.0]` from two `/proc/stat` samples.
pub fn cpu_idle_pct_delta(prev: CpuStatSample, cur: CpuStatSample) -> Option<f64> {
    let d_total = cur.total.saturating_sub(prev.total);
    if d_total == 0 {
        return None;
    }
    let d_idle = cur.idle.saturating_sub(prev.idle);
    Some(((d_idle as f64 / d_total as f64) * 100.0).clamp(0.0, 100.0))
}

/// Read `(load_1m, load_5m)` from `<proc_root>/loadavg`. Returns `None` if unreadable or malformed.
pub fn read_loadavg(proc_root: &Path) -> Option<(f64, f64)> {
    let text = read_sensor_text(&proc_root.join("loadavg")).ok()?;
    let mut parts = text.split_whitespace();
    let l1: f64 = parts.next()?.parse().ok()?;
    let l5: f64 = parts.next()?.parse().ok()?;
    if !l1.is_finite() || !l5.is_finite() || l1 < 0.0 || l5 < 0.0 {
        return None;
    }
    Some((l1, l5))
}

/// Read `some avg10` from `<proc_root>/pressure/cpu`. Returns `None` if unreadable or absent.
pub fn read_cpu_pressure_some_pct(proc_root: &Path) -> Option<f64> {
    let text = read_sensor_text(&proc_root.join("pressure").join("cpu")).ok()?;
    let line = text.lines().find(|l| l.starts_with("some "))?;
    for tok in line.split_whitespace().skip(1) {
        if let Some(val) = tok.strip_prefix("avg10=") {
            let parsed: f64 = val.parse().ok()?;
            if parsed.is_finite() && parsed >= 0.0 {
                return Some(parsed.clamp(0.0, 100.0));
            }
        }
    }
    None
}

fn read_psi_full_avg60(path: &Path) -> Option<f64> {
    let text = read_sensor_text(path).ok()?;
    let line = text.lines().find(|l| l.starts_with("full "))?;
    line.split_whitespace().skip(1).find_map(|tok| tok.strip_prefix("avg60=").and_then(|v| v.parse::<f64>().ok()).filter(|p| p.is_finite() && (0.0..=100.0).contains(p)))
}

pub fn read_io_pressure_full_pct(proc_root: &Path) -> Option<f64> { read_psi_full_avg60(&proc_root.join("pressure").join("io")) }
pub fn read_memory_pressure_full_pct(proc_root: &Path) -> Option<f64> { read_psi_full_avg60(&proc_root.join("pressure").join("memory")) }

/// The shipped placement.host_io_pressure_max_pct: 0, off, so a readable fab slice decides; above 0, the bar past
/// which the host's own I/O stall counts over it. PSI names no device, so a host-wide stall past a bar fenced fab
/// work off disks it never touches.
pub const DEFAULT_HOST_IO_BAR: f64 = 0.0;

pub fn read_stall_psi(paths: &SensorPaths, host_io_bar: f64) -> (Option<f64>, Option<f64>, Option<String>) {
    let host = (read_io_pressure_full_pct(&paths.proc_root), read_memory_pressure_full_pct(&paths.proc_root));
    if let Some(dir) = paths.local_cgroup_root.clone().or_else(|| detect_self_cgroup_path(paths)) {
        let (io, mem) = (read_psi_full_avg60(&dir.join("io.pressure")), read_psi_full_avg60(&dir.join("memory.pressure")));
        if io.is_some() || mem.is_some() {
            let own = (exclude_self_stall(io, &read_attempt_psi(&dir, "io.pressure"), host.0),
                exclude_self_stall(mem, &read_attempt_psi(&dir, "memory.pressure"), host.1));
            return scoped_stall(host_io_bar, own, host);
        }
    }
    (host.0, host.1, Some("node".to_owned()))
}

/// Fab's own figure (`own`, without an attempt stalling alone), unless the host's own I/O full avg60 is past
/// placement.host_io_pressure_max_pct: then the node reads stalled at the host's figure (source "host").
fn scoped_stall(host_io_bar: f64, own: (Option<f64>, Option<f64>), host: (Option<f64>, Option<f64>)) -> (Option<f64>, Option<f64>, Option<String>) {
    match host.0.filter(|h| host_io_bar > 0.0 && h.is_finite() && *h > host_io_bar && own.0.is_none_or(|o| *h > o)) {
        Some(h) => (Some(h), own.1, Some("host".to_owned())),
        // Without slice I/O, use node I/O even with the override off; keep slice memory.
        None if own.0.is_none() && host.0.is_some() => (host.0, own.1, Some("node".to_owned())),
        None => (own.0, own.1, Some("fab".to_owned())),
    }
}

/// Each running attempt's own full avg60 stall in fab's slice `dir` (its fab-att*.scope children and theirs one level
/// down), as the probe's `fab_att_*_psi_full_avg60` lines carry them from a remote node.
fn read_attempt_psi(dir: &Path, file: &str) -> Vec<f64> {
    let scopes = |d: &Path| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect::<Vec<_>>();
    let is_att = |p: &Path| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("fab-att") && n.ends_with(".scope"));
    let mut out = Vec::new();
    for child in scopes(dir) {
        if is_att(&child) { out.extend(read_psi_full_avg60(&child.join(file))); continue; }
        out.extend(scopes(&child).into_iter().filter(|p| is_att(p)).filter_map(|p| read_psi_full_avg60(&p.join(file))));
    }
    out
}

/// The stall a new job would feel in fab's slice, judged without the attempts stalling alone. An attempt whose own
/// full avg60 reads at or past its slice's is the stall (its own business: the yield round's, or its limits'); when
/// at least one sibling reads under it, the node is judged by its calmest view that still sees real pressure: the
/// busiest calm sibling, or the host-wide figure if higher, never more than the slice read. With no attempt
/// figures, none stalling, or every attempt stalling (a disk collapse), the slice's figure stands as before.
pub fn exclude_self_stall(slice: Option<f64>, attempts: &[f64], host: Option<f64>) -> Option<f64> {
    let s = slice?;
    let (stalling, calm): (Vec<f64>, Vec<f64>) = attempts.iter().copied().filter(|a| a.is_finite()).partition(|a| *a >= s);
    if s <= 0.0 || stalling.is_empty() || calm.is_empty() { return Some(s); }
    let siblings = calm.into_iter().fold(0.0, f64::max);
    Some(host.filter(|h| h.is_finite()).map_or(siblings, |h| siblings.max(h)).min(s))
}

fn next_job_stall(lines: &[&str]) -> Option<f64> {
    let slice = own_pct(lines, "fab_io_psi_full_avg60")?;
    let words = tagged(lines, "fab_att_io_psi_full_avg60").filter(|w| !w.is_empty())?;
    let mut read = words.into_iter().map(psi_pct).collect::<Option<Vec<f64>>>()?;
    read.sort_by(|a, b| b.total_cmp(a));
    Some(read.get(1).map_or(0.0, |second| second.min(slice)))
}

/// Count logical CPUs from `<proc_root>/stat` `cpuN` lines, falling back to `available_parallelism`
/// only when `<proc_root>/stat` is absent or lists no per-CPU lines. Symlinked, non-regular, or
/// non-UTF-8 `<proc_root>/stat` fails closed (`None`).
pub fn read_cpu_threads(proc_root: &Path) -> Option<u32> {
    match read_sensor_text(&proc_root.join("stat")) {
        Ok(text) => {
            let count = text
                .lines()
                .filter(|l| {
                    l.strip_prefix("cpu")
                        .and_then(|rest| rest.as_bytes().first())
                        .is_some_and(u8::is_ascii_digit)
                })
                .count();
            if count > 0 {
                return u32::try_from(count).ok();
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    thread::available_parallelism()
        .ok()
        .and_then(|n| u32::try_from(n.get()).ok())
}

/// Read local system hostname from `<proc_root>/sys/kernel/hostname` (no-follow, zero spawns).
pub fn read_system_hostname(proc_root: &Path) -> Option<String> {
    let raw = read_sensor_text(&proc_root.join("sys/kernel/hostname")).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Sibling user-*.slice cgroup v2 cpu.weight sensor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CgroupWeightStatus {
    Ok,
    Drift,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupWeightReading {
    pub status: CgroupWeightStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fab_slice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fab_weight: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sibling_slice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sibling_weight: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub siblings: BTreeMap<String, u32>,
    pub weight_drift: bool,
}

impl CgroupWeightReading {
    pub fn unknown(fab_slice: Option<String>) -> Self {
        Self {
            status: CgroupWeightStatus::Unknown,
            fab_slice,
            fab_weight: None,
            max_sibling_slice: None,
            max_sibling_weight: None,
            siblings: BTreeMap::new(),
            weight_drift: false,
        }
    }
}

fn read_weight_file(dir: &Path) -> Option<u32> {
    let text = read_sensor_text(&dir.join("cpu.weight")).ok()?;
    let val: u32 = text.trim().parse().ok()?;
    if val == 0 {
        None
    } else {
        Some(val)
    }
}

fn is_user_instance_slice(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix("user-")
        .and_then(|s| s.strip_suffix(".slice"))
    else {
        return false;
    };
    !middle.is_empty() && middle.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn detect_self_cgroup_path(paths: &SensorPaths) -> Option<PathBuf> {
    let text = read_sensor_text(&paths.proc_root.join("self").join("cgroup")).ok()?;
    for line in text.lines() {
        if let Some(rel) = line.strip_prefix("0::") {
            let trimmed = rel.trim().trim_start_matches('/');
            if !trimmed.is_empty() {
                return Some(paths.cgroup_root.join(trimmed));
            }
        }
    }
    None
}

/// Find the `user-N.slice` ancestor of `start` (under `user.slice`).
fn find_user_slice_ancestor(start: &Path) -> Option<PathBuf> {
    for ancestor in start.ancestors() {
        let Some(name) = ancestor.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_user_instance_slice(name) {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// Read the fab user slice's cgroup v2 `cpu.weight` from the `user-N.slice` ancestor of
/// `local_cgroup_root` (or `/proc/self/cgroup` when unset) and compare it against sibling
/// `user-*.slice` slices under `user.slice`.
///
/// Never compares a leaf `.service` cgroup against sibling services, and never fabricates
/// defaults when the cgroup tree or `cpu.weight` is unreadable.
pub fn read_cgroup_weight(paths: &SensorPaths) -> CgroupWeightReading {
    let start = paths
        .local_cgroup_root
        .clone()
        .or_else(|| detect_self_cgroup_path(paths));
    let Some(start) = start else {
        return CgroupWeightReading::unknown(None);
    };

    let Some(user_slice_dir) = find_user_slice_ancestor(&start) else {
        return CgroupWeightReading::unknown(None);
    };
    let fab_slice_name = user_slice_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned);

    let Some(fab_weight) = read_weight_file(&user_slice_dir) else {
        return CgroupWeightReading::unknown(fab_slice_name);
    };

    let mut siblings = BTreeMap::new();
    if let Some(user_parent) = user_slice_dir.parent() {
        if let Ok(entries) = fs::read_dir(user_parent) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path == user_slice_dir
                    || !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir())
                {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !is_user_instance_slice(&name) {
                    continue;
                }
                if let Some(weight) = read_weight_file(&path) {
                    siblings.insert(name, weight);
                }
            }
        }
    }

    let mut max_sibling_slice: Option<String> = None;
    let mut max_sibling_weight: Option<u32> = None;
    for (name, &weight) in &siblings {
        if max_sibling_weight.is_none_or(|cur| weight > cur) {
            max_sibling_weight = Some(weight);
            max_sibling_slice = Some(name.clone());
        }
    }

    let weight_drift = max_sibling_weight.is_some_and(|w| w > fab_weight);
    let status = if weight_drift {
        CgroupWeightStatus::Drift
    } else {
        CgroupWeightStatus::Ok
    };

    CgroupWeightReading {
        status,
        fab_slice: fab_slice_name,
        fab_weight: Some(fab_weight),
        max_sibling_slice,
        max_sibling_weight,
        siblings,
        weight_drift,
    }
}

// ---------------------------------------------------------------------------
// NodeProbeReading, ProbeOutcome & NodeProber trait
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeProbeReading {
    pub host: String, pub measured_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub measured_load_1m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub measured_load_5m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub measured_idle_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub cpu_pressure_some_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub threads: Option<u32>,
    pub cgroup_weight: CgroupWeightReading,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub io_pressure_full_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub memory_pressure_full_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub stall_source: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ProbeOutcome {
    Measured(NodeProbeReading),
    /// A remote node's PROBE_SH answer: proof it is up and its pressure, never a measured idle reading.
    Answered(RemoteAnswer),
    Unreachable { reason: String },
    TimedOut { elapsed_ms: u64, timeout_ms: u64 },
    /// The box was not heard for a cause that says nothing of it: an sshd that dropped the handshake, or an ssh that never
    /// started here. It reads NO_ANSWER, as a timeout does, and never fences placement by itself.
    NoAnswer { reason: String },
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RemoteAnswer {
    pub boot_id: String,
    /// `book_hold KEY LIST`: the CPUs the node holds for each booking of fixed cores (own_cores::BOOK_CORES_SH).
    pub book_holds: BTreeMap<String, String>,
    /// `outside_mem BYTES PATH`: what each cgroup outside fab's slices holds that the kernel cannot drop, from a GiB up.
    pub outside_mem: BTreeMap<String, u64>,
    pub load_1m: Option<f64>,
    /// `clock S`: how many seconds the node's clock stands outside the time this probe took on the hub's; `None` unread.
    pub clock_off_s: Option<i64>,
    pub mem_avail_bytes: Option<u64>,
    /// `mem_outside_kb`: what a program outside fab can take, free of the limit of fab's own slice that holds `mem_avail_kb`.
    pub mem_outside_bytes: Option<u64>,
    /// A probe tried to read usable memory and failed, unlike a legacy reply without the tag.
    pub memory_unread: bool,
    /// `hot_disk_kb`: the node's hot disk as (size, available) bytes, `None` unread.
    pub hot_disk_bytes: Option<(u64, u64)>,
    /// The mount point of that hot disk, the name its small synced writes are read by (engine one_jobs_stall).
    pub hot_disk_mount: Option<String>,
    /// `next_job_stall`: the I/O stall of the second-most stalled attempt, `None` unread.
    pub io_next_job_pct: Option<f64>,
    /// Scheduler time before issuing the remote df. Direct point samples use `at_ms`.
    pub disk_probe_started_ms: Option<u64>,
    /// `work_disk_kb SIZE AVAIL DEV`: the overflow work volume as (size, available) bytes with its device id, `None`
    /// when the node renders no work volume beside its hot tier or the path does not read.
    pub work_disk_bytes: Option<(u64, u64, u64)>,
    /// The work volume's mount point, the words after its device id on `work_disk_kb` (the name its disk health readings go
    /// by, engine overflow_health); None from a probe that printed none.
    pub work_disk_mount: Option<String>,
    /// `work_slot_idle_read` and `work_slot_idle <repo key>.<n> BYTES`: each unleased warm slot on the overflow volume
    /// (`<work volume>/fab-spill/.target`) as its last exit left it; None when the answer read no work volume. Never
    /// credited against the hot store's free space, whose slots go by the same names.
    pub work_slot_idle_bytes: Option<BTreeMap<String, u64>>,
    /// `ram_slot_idle`, the same of the warm slots kept in memory (ci.target_ram), summed; 0 where none are kept.
    pub ram_slots_idle_bytes: u64,
    /// `io_psi_full_avg60`: the node-wide I/O full stall, whatever is read for the node's own
    /// stall; the overflow volume's health bar reads it (engine overflow_health, OVERFLOW_MAX_IO_FULL_PCT).
    pub host_io_full_pct: Option<f64>,
    /// `slot_now_kb ATT KB`: each running attempt's leased warm slot as this answer read it, after its free space
    /// (SlotNow); an attempt whose du did not finish is absent.
    pub slot_now_bytes: BTreeMap<String, u64>,
    /// `slot_idle_read` and `slot_idle <repo key>.<n> BYTES`: each unleased warm slot as its last exit left it, read after
    /// its free space (SlotNow::idle); None when the answer read no slots.
    pub slot_idle_bytes: Option<BTreeMap<String, u64>>,
    /// `slot_base_read` and `slot_base <repo key>.<n> BYTES`: each shared folder (ci.shared_base), which jobs read and none leases.
    pub slot_base_bytes: Option<BTreeMap<String, u64>>,
    /// `slot_held <repo key>.<n> ATT`: the running attempt that leases each warm slot (SlotNow::held).
    pub slot_held: BTreeMap<String, String>,
    /// `hot_io`: the hot filesystem's block device, and the node's uptime.
    pub hot_io: Option<crate::write_rate::DeviceSample>,
    /// Explicit tmpfs observation, not inferred from a missing block sample.
    pub hot_io_memory: bool,
    /// `cpu_idle_pct`: the node's idle percent over the probe's one-second /proc/stat window, `None` unread.
    pub cpu_idle_pct: Option<f64>,
    /// `cpu_weight FAB OTHERS` (`CPU_WEIGHTS_KEY`), `None` unread.
    pub cpu_weights: Option<(u32, u32)>,
    pub at_ms: u64,
    pub cpu_pressure_some_pct: Option<f64>,
    pub io_pressure_full_pct: Option<f64>,
    pub memory_pressure_full_pct: Option<f64>,
    pub stall_source: Option<String>,
    /// `compute user|docker USAGE_USEC MEMORY_BYTES`: fab's own cumulative CPU and memory now, in the login's compute
    /// slice and the system docker slice, and their total (`compute_usage`); `None` when the answer carried neither line.
    pub compute_usage: Option<Value>,
    /// `browsers <engine>-<build>...` or `browsers -` (`[]`): Playwright browser builds in `node.browsers_dir`; `None` unread.
    pub browsers: Option<Vec<String>>,
    /// `probe NAME...` or `probe -` (`[]`): the `node.capability_probes` names that held for the login; `None` unread.
    pub probes: Option<Vec<String>>,
    /// `power_ac 1|0|-`: on mains power (or no battery), on battery, unread (crate::light_node::POWER_AC_KEY).
    pub power_ac: Option<bool>,
}

pub fn compute_usage(lines: &[&str]) -> Option<Value> {
    let rows: Vec<Vec<&str>> = lines.iter().map(|l| l.split_whitespace().collect::<Vec<_>>()).filter(|w| w.first() == Some(&"compute")).collect();
    if rows.is_empty() { return None; }
    let tree = |label: &str| -> (Option<u64>, Option<u64>) {
        let mine: Vec<&Vec<&str>> = rows.iter().filter(|w| w.get(1) == Some(&label)).collect();
        match mine.as_slice() {
            [w] if w.len() == 4 => (io_counter(w[2]), io_counter(w[3])),
            _ => (None, None),
        }
    };
    let (user, docker) = (tree("user"), tree("docker"));
    let sum = |a: Option<u64>, b: Option<u64>| a.zip(b).and_then(|(a, b)| a.checked_add(b));
    Some(json!({
        "user": { "cpu_usec": user.0, "memory_bytes": user.1 },
        "docker": { "cpu_usec": docker.0, "memory_bytes": docker.1 },
        "total": { "cpu_usec": sum(user.0, docker.0), "memory_bytes": sum(user.1, docker.1) },
    }))
}

/// The `slot_idle <repo key>.<n> BYTES` lines as bytes by slot name, None without the `slot_idle_read` line (the answer read
/// no slots); a malformed or repeated name is absent.
fn slot_idle_lines(lines: &[&str]) -> Option<BTreeMap<String, u64>> { idle_lines(lines, "slot_idle") }

/// The `<tag> <repo key>.<n> BYTES` lines as bytes by slot name, None without the `<tag>_read` line.
fn idle_lines(lines: &[&str], tag: &str) -> Option<BTreeMap<String, u64>> {
    if !lines.contains(&format!("{tag}_read").as_str()) { return None; }
    let (mut out, mut twice) = (BTreeMap::new(), BTreeSet::new());
    let prefix = format!("{tag} ");
    for words in lines.iter().filter_map(|l| l.strip_prefix(prefix.as_str())).map(|r| r.split_whitespace().collect::<Vec<_>>()) {
        let [name, bytes] = words.as_slice() else { continue };
        let Ok(bytes) = bytes.parse::<u64>() else { continue };
        if out.insert((*name).to_owned(), bytes).is_some() { twice.insert((*name).to_owned()); }
    }
    out.retain(|n, _| !twice.contains(n));
    Some(out)
}

/// The `slot_held <repo key>.<n> ATT` lines as the holder by slot name; a slot or an attempt named twice is absent.
fn slot_held_lines(lines: &[&str]) -> BTreeMap<String, String> {
    let rows: Vec<(&str, &str)> = lines.iter().filter_map(|l| l.strip_prefix("slot_held ")?.split_once(' ')).collect();
    rows.iter().filter(|(slot, att)| rows.iter().filter(|(s, a)| s == slot || a == att).count() == 1)
        .map(|(slot, att)| ((*slot).to_owned(), (*att).to_owned())).collect()
}

/// The `slot_now_kb ATT KB` lines as bytes by attempt; an unread (`-`), malformed or repeated attempt is absent.
fn slot_now_lines(lines: &[&str]) -> BTreeMap<String, u64> {
    let (mut out, mut seen, mut twice) = (BTreeMap::new(), BTreeSet::new(), BTreeSet::new());
    for words in lines.iter().filter_map(|l| l.strip_prefix("slot_now_kb ")).map(|r| r.split_whitespace().collect::<Vec<_>>()) {
        let Some(&att) = words.first() else { continue };
        if !seen.insert(att.to_owned()) { twice.insert(att.to_owned()); }
        let [_, kb] = words.as_slice() else { continue };
        if let Some(b) = kb.parse::<u64>().ok().and_then(|k| k.checked_mul(1024)) { out.insert(att.to_owned(), b); }
    }
    out.retain(|a, _| !twice.contains(a));
    out
}

fn tagged<'a>(lines: &[&'a str], tag: &str) -> Option<Vec<&'a str>> {
    let mut rows = lines.iter().filter_map(|l| l.strip_prefix(tag).and_then(|rest| rest.strip_prefix(' ')));
    let row = rows.next()?;
    if rows.next().is_some() { return None; }
    Some(row.split_whitespace().collect())
}

fn io_counter(word: &str) -> Option<u64> {
    if !word.bytes().all(|b| b.is_ascii_digit()) { return None; }
    word.parse().ok()
}

fn valid_counter_boot(boot: &str) -> bool {
    !boot.is_empty() && boot != "-" && !boot.contains(char::is_whitespace)
}

// A rate must be differenced against the same Linux major:minor, boot and node clock, not hub time.
fn io_stamp(device: &str, boot: &str, ms: &str) -> Option<(String, String, u64)> {
    let (major, minor) = device.split_once(':')?;
    if !(1..4096).contains(&io_counter(major)?) || io_counter(minor)? >= 1 << 20
        || !valid_counter_boot(boot) { return None; }
    Some((device.to_owned(), boot.to_owned(), io_counter(ms)?))
}

/// How far `clock S` lies outside the hub's own start and end of the probe that read it, in seconds: 0 within it.
fn clock_off(lines: &[&str], start_ms: u64, end_ms: u64) -> Option<i64> {
    let [clock] = tagged(lines, "clock")?[..] else { return None };
    let clock = clock.parse::<i64>().ok()?;
    let (start, end) = (i64::try_from(start_ms / 1000).ok()?, i64::try_from(end_ms / 1000).ok()?);
    Some(clock - clock.clamp(start.min(end), end))
}

fn hot_io(lines: &[&str], boot: &str) -> Option<crate::write_rate::DeviceSample> {
    let words = tagged(lines, "hot_io")?;
    let [dev, ms] = words.as_slice() else { return None; };
    let (device, boot, time_ms) = io_stamp(dev, boot, ms)?;
    Some(crate::write_rate::DeviceSample { device, boot, time_ms })
}

/// A separate optional line beside OBS; neither a legacy answer nor an absent io.stat row proves zero writes.
pub(crate) fn attempt_write_io(stdout: &str) -> Option<crate::write_rate::AttemptSample> {
    let words = tagged(&stdout.lines().collect::<Vec<_>>(), "write_io")?;
    let [dev, boot, ms, bytes] = words.as_slice() else { return None; };
    let (device, boot, time_ms) = io_stamp(dev, boot, ms)?;
    Some(crate::write_rate::AttemptSample { device, boot, time_ms, bytes: io_counter(bytes)? })
}

fn psi_pct(word: &str) -> Option<f64> { word.parse::<f64>().ok().filter(|p| p.is_finite() && (0.0..=100.0).contains(p)) }

/// One figure tagged alone on its line; "-", malformed or out of range is unknown.
fn tagged_pct(lines: &[&str], tag: &str) -> Option<f64> {
    match tagged(lines, tag)?.as_slice() { [w] => psi_pct(w), _ => None }
}

fn own_pct(lines: &[&str], tag: &str) -> Option<f64> {
    let read: Vec<&str> = tagged(lines, tag)?.into_iter().filter(|w| *w != "-").collect();
    if read.is_empty() { return None; }
    read.iter().map(|w| psi_pct(w)).collect::<Option<Vec<f64>>>()?.into_iter().reduce(f64::max)
}

/// A fab_att_*_psi line's per-attempt figures; "-" (unread) is skipped, a malformed figure leaves none (no attempt is
/// excluded on a reading fab cannot trust).
fn attempt_pcts(lines: &[&str], tag: &str) -> Vec<f64> {
    let Some(words) = tagged(lines, tag) else { return Vec::new() };
    words.into_iter().filter(|w| *w != "-").map(psi_pct).collect::<Option<Vec<f64>>>().unwrap_or_default()
}

pub fn remote_stall_psi(lines: &[&str], host_io_bar: f64) -> (Option<f64>, Option<f64>, Option<String>) {
    let (io, mem) = (tagged_pct(lines, "io_psi_full_avg60"), tagged_pct(lines, "mem_psi_full_avg60"));
    let (own_io, own_mem) = (own_pct(lines, "fab_io_psi_full_avg60"), own_pct(lines, "fab_mem_psi_full_avg60"));
    if own_io.is_some() || own_mem.is_some() {
        let own = (exclude_self_stall(own_io, &attempt_pcts(lines, "fab_att_io_psi_full_avg60"), io),
            exclude_self_stall(own_mem, &attempt_pcts(lines, "fab_att_mem_psi_full_avg60"), mem));
        return scoped_stall(host_io_bar, own, (io, mem));
    }
    let source = (io.is_some() || mem.is_some()).then(|| "node".to_owned());
    (io, mem, source)
}

fn valid_browser_build_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        && name.as_bytes().windows(2).any(|w| w[0] == b'-' && w[1].is_ascii_digit())
}

fn parse_browsers(lines: &[&str]) -> Option<Vec<String>> {
    let mut rows = lines.iter().filter(|l| **l == "browsers" || l.starts_with("browsers "));
    let row = *rows.next()?;
    if rows.next().is_some() { return None; }
    let words: Vec<&str> = row.split_whitespace().skip(1).collect();
    if words.is_empty() || words == ["-"] { return Some(Vec::new()); }
    let mut found = BTreeSet::new();
    for word in words {
        if valid_browser_build_name(word) { found.insert(word.to_owned()); }
    }
    Some(found.into_iter().collect())
}

/// Parse the probe's one `probe` line: `probe -` -> `Some(vec![])`, absent or duplicated -> `None` (unknown), else the
/// sorted literal names (requirements::capability_probes_sh).
fn parse_probes(lines: &[&str]) -> Option<Vec<String>> { parse_tag_list(lines, PROBE) }

/// The probe's one `host_fact` line (requirements::HOST_FACT), read as parse_probes reads its line: the host facts that
/// hold, `-` none, absent or duplicated unknown.
fn parse_host_facts(lines: &[&str]) -> Option<Vec<String>> { parse_tag_list(lines, HOST_FACT) }

/// The probe's one `lean_toolchain` line (requirements::LEAN_TOOLCHAIN), read as parse_probes reads its line.
fn parse_lean_toolchains(lines: &[&str]) -> Option<Vec<String>> { parse_tag_list(lines, LEAN_TOOLCHAIN) }

/// The probe's one line for each kind a job may ask of its login (requirements::JOB_ASK_KINDS), in their order.
fn parse_job_asks(lines: &[&str]) -> [Value; JOB_ASK_KINDS.len()] { JOB_ASK_KINDS.map(|kind| json!(parse_tag_list(lines, kind))) }

fn parse_tag_list(lines: &[&str], tag: &str) -> Option<Vec<String>> {
    let mut rows = lines.iter().filter(|l| **l == tag || l.strip_prefix(tag).is_some_and(|r| r.starts_with(' ')));
    let row = *rows.next()?;
    if rows.next().is_some() { return None; }
    let words: Vec<&str> = row.split_whitespace().skip(1).collect();
    if words == ["-"] { return Some(Vec::new()); }
    if words.is_empty() || !words.iter().all(|w| requirements::known_literal(w)) { return None; }
    let found: BTreeSet<String> = words.into_iter().map(str::to_owned).collect();
    Some(found.into_iter().collect())
}

fn resolve_local_browsers_dir(dir: &str) -> Option<PathBuf> {
    if !crate::node_runner::valid_browsers_dir(dir) { return None; }
    if dir.starts_with('/') { return Some(PathBuf::from(dir)); }
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(dir.trim_matches('/')))
}

fn scan_browsers_dir(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new(); };
    let mut found = BTreeSet::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue; };
        if !valid_browser_build_name(&name) { continue; }
        if fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) { found.insert(name); }
    }
    found.into_iter().collect()
}

/// A remote probe's reply read as an outcome: `None` is a probe its deadline
/// ended unanswered.
pub fn remote_outcome(reply: Option<&Result<SshOutput, FabError>>, elapsed_ms: u64, timeout_ms: u64, host_io_bar: f64) -> ProbeOutcome {
    // Callers with only a duration round out the fractional millisecond. The live runner records the exact start.
    let start = now_ms().saturating_sub(elapsed_ms.saturating_add(1));
    match reply {
        None => ProbeOutcome::TimedOut { elapsed_ms, timeout_ms },
        Some(Err(err)) if err.message.contains("timed out") => ProbeOutcome::TimedOut { elapsed_ms, timeout_ms },
        // The call's own failure (ssh did not start here, its reply ran past the cap), not the box's; a host name ssh cannot
        // take is no box to reach.
        Some(Err(err)) if err.code != ErrorCode::BadRequest => ProbeOutcome::NoAnswer { reason: err.to_string().chars().take(200).collect() },
        Some(Err(err)) => ProbeOutcome::Unreachable { reason: err.to_string().chars().take(200).collect() },
        Some(Ok(out)) => {
            let mut lines = out.stdout.lines();
            let boot = lines.next().map(str::trim).unwrap_or("");
            if out.rc != 0 || boot.is_empty() {
                let why = if out.stderr.is_empty() { String::new() } else { format!(": {}", out.stderr) };
                let reason = format!("probe rc {}{why}", out.rc).chars().take(200).collect();
                // An sshd that drops a burst's surplus, or is too slow to greet, is running: that box is busy, not down.
                let busy = out.rc == 255 && (ssh_refused_at_handshake(&out.stderr) || out.stderr.contains("during banner exchange"));
                return if busy { ProbeOutcome::NoAnswer { reason } } else { ProbeOutcome::Unreachable { reason } };
            }
            let load_1m = lines
                .next()
                .and_then(|l| l.split_whitespace().next())
                .and_then(|w| w.parse::<f64>().ok())
                .filter(|l1| l1.is_finite() && *l1 >= 0.0);
            // The tagged lines end where the optional rust_target record begins.
            let tags: Vec<&str> = lines.take_while(|l| *l != "rust_target installed").collect();
            let memory = tagged(&tags, "mem_avail_kb");
            let mem_avail_bytes = memory.as_deref()
                .and_then(|w| match w { [v] => v.parse::<u64>().ok(), _ => None })
                .filter(|&kb| kb > 0)
                .and_then(|kb| kb.checked_mul(1024));
            let mem_outside_bytes = tagged(&tags, "mem_outside_kb")
                .and_then(|w| match w.as_slice() { [v] => v.parse::<u64>().ok()?.checked_mul(1024), _ => None });
            let hot_words = tagged(&tags, "hot_disk_kb");
            let hot_disk_bytes = hot_words.as_deref()
                .and_then(|w| match w { [s, a, ..] => Some((s.parse::<u64>().ok()?, a.parse::<u64>().ok()?)), _ => None })
                .filter(|&(s, a)| s > 0 && a <= s)
                .and_then(|(s, a)| Some((s.checked_mul(1024)?, a.checked_mul(1024)?)));
            let hot_disk_mount = hot_disk_bytes.and(hot_words.as_deref())
                .and_then(|w| w.get(2..)).map(|m| m.join(" ")).filter(|m| m.starts_with('/'));
            // The overflow work volume beside the hot disk: size and avail in KiB, then its device id and its mount point
            // (an older probe printed none). The probe already drops it when its device is hot's, so a reading here is a
            // volume of its own.
            let work_words = tagged(&tags, "work_disk_kb");
            let work_disk_bytes = work_words.as_deref()
                .and_then(|w| match w { [s, a, d, ..] => Some((s.parse::<u64>().ok()?, a.parse::<u64>().ok()?, d.parse::<u64>().ok()?)), _ => None })
                .filter(|&(s, a, _)| s > 0 && a <= s)
                .and_then(|(s, a, d)| Some((s.checked_mul(1024)?, a.checked_mul(1024)?, d)));
            let work_disk_mount = work_disk_bytes.and(work_words.as_deref())
                .and_then(|w| w.get(3..)).map(|m| m.join(" ")).filter(|m| m.starts_with('/'));
            let (io_pressure_full_pct, memory_pressure_full_pct, stall_source) = remote_stall_psi(&tags, host_io_bar);
            ProbeOutcome::Answered(RemoteAnswer {
                boot_id: boot.to_owned(), load_1m, clock_off_s: clock_off(&tags, start, now_ms()), mem_avail_bytes, mem_outside_bytes, memory_unread: memory.is_some() && mem_avail_bytes.is_none(),
                hot_disk_bytes, hot_disk_mount, io_next_job_pct: next_job_stall(&tags), work_disk_bytes, work_disk_mount, work_slot_idle_bytes: idle_lines(&tags, "work_slot_idle"),
                ram_slots_idle_bytes: idle_lines(&tags, "ram_slot_idle").map_or(0, |slots| slots.values().sum()),
                host_io_full_pct: tagged_pct(&tags, "io_psi_full_avg60"),
                book_holds: tags.iter().filter_map(|l| l.strip_prefix("book_hold ")?.split_once(' ')).map(|(k, c)| (k.to_owned(), c.to_owned())).collect(),
                outside_mem: tags.iter().filter_map(|l| l.strip_prefix("outside_mem ")?.split_once(' ')).filter_map(|(b, path)| Some((path.to_owned(), b.parse().ok()?))).collect(),
                slot_now_bytes: slot_now_lines(&tags), slot_idle_bytes: slot_idle_lines(&tags), slot_base_bytes: idle_lines(&tags, "slot_base"), slot_held: slot_held_lines(&tags), hot_io: hot_io(&tags, boot),
                hot_io_memory: matches!(tagged(&tags, "hot_io_memory").as_deref(), Some(["1"]))
                    && !tags.iter().any(|line| line.starts_with("hot_io ")),
                cpu_idle_pct: tagged_pct(&tags, "cpu_idle_pct"), at_ms: now_ms(),
                cpu_weights: tagged(&tags, "cpu_weight").and_then(|w| match w.as_slice() { [f, o] => Some((f.parse().ok()?, o.parse().ok()?)), _ => None }),
                disk_probe_started_ms: Some(start),
                cpu_pressure_some_pct: tagged_pct(&tags, "cpu_psi_some_avg10"),
                io_pressure_full_pct, memory_pressure_full_pct, stall_source,
                compute_usage: compute_usage(&tags),
                browsers: parse_browsers(&tags),
                probes: parse_probes(&tags),
                power_ac: match tagged(&tags, "power_ac").as_deref() { Some(["1"]) => Some(true), Some(["0"]) => Some(false), _ => None },
            })
        }
    }
}

#[derive(Default)]
pub struct RustTargetInventory {
    pub default_targets: serde_json::Value,
    pub toolchain_targets: serde_json::Value,
    pub browsers: serde_json::Value,
    pub probes: serde_json::Value,
    pub host_facts: serde_json::Value,
    pub lean_toolchains: serde_json::Value,
    pub job_asks: [serde_json::Value; JOB_ASK_KINDS.len()],
    /// Only `browsers` was read: the slow facts were not asked, and their last readings stand (`ToolsPace`).
    pub kept: bool,
    /// Every slow question was answered, a box without rustup included.
    pub whole: bool,
    /// `ToolsPace::asks` when it was asked.
    pub asks: String,
}

impl RustTargetInventory {
    /// Whether the job asks came whole, and rustup's records did or OUTPUT says there is no rustup.
    fn answered_whole(&self, output: &str) -> bool {
        self.job_asks.iter().all(|r| !r.is_null())
            && (output.lines().any(|l| l == "rustup absent") || !(self.default_targets.is_null() || self.toolchain_targets.is_null()))
    }

    fn parse(output: &str) -> Self {
        Self {
            default_targets: json!(target_record(output, RUST_TARGET, false)),
            toolchain_targets: json!(target_record(output, RUST_TOOLCHAIN_TARGET, true)),
            ..Self::default()
        }
    }

    /// Each reading, in PROBE_CAPABILITIES order.
    fn readings(self) -> [Value; PROBE_CAPABILITIES.len()] {
        let [sandbox, root, userns, os, docker] = self.job_asks;
        [self.default_targets, self.toolchain_targets, self.browsers, self.probes, self.host_facts, self.lean_toolchains,
            sandbox, root, userns, os, docker]
    }
}

pub trait NodeProber: Send + Sync {
    fn handles(&self, _host: &str) -> bool { true }
    fn probe(&self, host: &str, timeout: Duration) -> ProbeOutcome;
    /// `None` leaves independently registered inventory alone; a null field was not read, so its last reading stands, aged.
    fn rust_targets(&self, _host: &str, _timeout: Duration) -> Option<RustTargetInventory> { None }
    fn browsers(&self, _host: &str) -> Option<Vec<String>> { None }
    /// This computer's drive wear as engine::drive_wear asks it; `None` where the host is not this computer.
    fn drives(&self, _host: &str) -> Option<String> { None }
}

/// Local /proc and cgroup sensors plus the local rustup and Playwright browser inventory.
pub struct LocalHostProber {
    paths: SensorPaths, local_hosts: HashSet<String>,
    prev_stat: Mutex<HashMap<String, CpuStatSample>>,
    initial_delta_delay: Duration, host_io_bar: f64,
    browsers_dirs: Vec<PathBuf>,
    inventory_script: String,
}

impl LocalHostProber {
    pub fn for_config(cfg: &FabConfig) -> Self {
        let paths = SensorPaths::default().with_local_cgroup_root(cfg.local_cgroup_root.clone());
        let mut hosts: HashSet<String> = ["localhost", "127.0.0.1", "local"].into_iter().map(str::to_owned).collect();
        if let Some(h) = cfg.local_executor_host.as_deref().filter(|s| !s.is_empty()) { hosts.insert(h.to_owned()); }
        if let Some(h) = cfg.effective_scheduler_host().filter(|s| !s.is_empty()) { hosts.insert(h.to_owned()); }
        if let Some(sys_host) = read_system_hostname(&paths.proc_root) { hosts.insert(sys_host); }
        let browsers_dirs = crate::node_runner::configured_browsers_dir(cfg)
            .map(|d| Self::browsers_dir_list(&d, cfg!(target_os = "macos")))
            .unwrap_or_default();
        let caps = requirements::capability_probes_sh(cfg.extra.get(requirements::CAPABILITY_PROBES_SETTING), requirements::configured_userns_helper(&cfg.extra)).unwrap_or_default();
        Self { paths, local_hosts: hosts, prev_stat: Mutex::new(HashMap::new()), initial_delta_delay: Duration::from_millis(cfg.probe_initial_delta_ms), host_io_bar: cfg.host_io_pressure_max_pct, browsers_dirs,
            inventory_script: format!("{caps}\n{RUST_TARGET_SH}") }
    }

    pub fn with_paths(paths: SensorPaths, local_hosts: impl IntoIterator<Item = String>, initial_delta_delay: Duration) -> Self {
        let browsers_dirs = Self::browsers_dir_list(crate::node_runner::DEFAULT_BROWSERS_DIR, cfg!(target_os = "macos"));
        Self { paths, local_hosts: local_hosts.into_iter().collect(), prev_stat: Mutex::new(HashMap::new()), initial_delta_delay, host_io_bar: DEFAULT_HOST_IO_BAR, browsers_dirs,
            inventory_script: format!("{}\n{RUST_TARGET_SH}", requirements::capability_probes_sh(None, "").unwrap_or_default()) }
    }

    fn browsers_dir_list(dir: &str, darwin: bool) -> Vec<PathBuf> {
        crate::node_runner::browsers_dirs(dir, darwin).into_iter().filter_map(|d| resolve_local_browsers_dir(&d)).collect()
    }

    /// Take a single direct local sensor reading for `host`.
    pub fn sample_host(&self, host: &str, timeout: Duration) -> NodeProbeReading {
        let (load, psi, threads) = (read_loadavg(&self.paths.proc_root), read_cpu_pressure_some_pct(&self.paths.proc_root), read_cpu_threads(&self.paths.proc_root));
        let (cgroup_weight, measured_idle_pct) = (read_cgroup_weight(&self.paths), self.sample_idle_pct(host, timeout));
        let (io_pressure_full_pct, memory_pressure_full_pct, stall_source) = read_stall_psi(&self.paths, self.host_io_bar);
        NodeProbeReading {
            host: host.to_owned(), measured_at_ms: now_ms(),
            measured_load_1m: load.map(|(l1, _)| l1), measured_load_5m: load.map(|(_, l5)| l5),
            measured_idle_pct, cpu_pressure_some_pct: psi, threads, cgroup_weight,
            io_pressure_full_pct, memory_pressure_full_pct, stall_source,
        }
    }

    fn sample_idle_pct(&self, host: &str, timeout: Duration) -> Option<f64> {
        let prev = self.prev_stat.lock().ok().and_then(|g| g.get(host).copied());
        if let Some(prev_sample) = prev {
            let cur = read_cpu_stat(&self.paths.proc_root)?;
            if let Ok(mut guard) = self.prev_stat.lock() { guard.insert(host.to_owned(), cur); }
            return cpu_idle_pct_delta(prev_sample, cur);
        }
        let first = read_cpu_stat(&self.paths.proc_root)?;
        let delay = self.initial_delta_delay.min(timeout / 4);
        if !delay.is_zero() { thread::sleep(delay); }
        let second = read_cpu_stat(&self.paths.proc_root)?;
        if let Ok(mut guard) = self.prev_stat.lock() { guard.insert(host.to_owned(), second); }
        cpu_idle_pct_delta(first, second)
    }
}

impl NodeProber for LocalHostProber {
    fn handles(&self, host: &str) -> bool { self.local_hosts.contains(host) }
    fn probe(&self, host: &str, timeout: Duration) -> ProbeOutcome {
        if !self.handles(host) { return ProbeOutcome::Skipped; }
        ProbeOutcome::Measured(self.sample_host(host, timeout))
    }
    fn rust_targets(&self, host: &str, timeout: Duration) -> Option<RustTargetInventory> {
        if !self.handles(host) { return None; }
        let mut probe = std::process::Command::new("bash");
        // Same policy and single bounded child as the remote placement read. Only the first
        // line belongs to the capability probe; rustup output must never supply that reading.
        probe.args(["-c", &self.inventory_script, "placement-rustup", &(INSTALLED_TARGETS_LIMIT + 1).to_string()]);
        let limit = 2 * INSTALLED_TARGETS_LIMIT + 384 + requirements::PROBE_LINE_LIMIT + requirements::LEAN_LINE_LIMIT + requirements::JOB_ASK_LINES_LIMIT;
        Some(match fleetd_infra::child::capped(&mut probe, None, timeout, limit) {
            Ok(out) if out.finished() && out.code() == Some(0) => std::str::from_utf8(&out.out).ok().map(|text| {
                let mut inv = RustTargetInventory::parse(text);
                // The capability probe's lines (`probe`, `host_fact`, `lean_toolchain`, a job's asks) come before rustup's output.
                let head: Vec<&str> = text.lines().take(3 + JOB_ASK_KINDS.len()).collect();
                inv.probes = json!(parse_probes(&head));
                inv.host_facts = json!(parse_host_facts(&head));
                inv.lean_toolchains = json!(parse_lean_toolchains(&head));
                inv.job_asks = parse_job_asks(&head);
                inv.whole = inv.answered_whole(text);
                inv
            }).unwrap_or_default(),
            _ => RustTargetInventory::default(),
        })
    }
    fn browsers(&self, host: &str) -> Option<Vec<String>> {
        if !self.handles(host) || self.browsers_dirs.is_empty() { return None; }
        let mut found = BTreeSet::new();
        for dir in &self.browsers_dirs { found.extend(scan_browsers_dir(dir)); }
        Some(found.into_iter().collect())
    }
    fn drives(&self, host: &str) -> Option<String> {
        if !self.handles(host) { return None; }
        let mut ask = std::process::Command::new("sh");
        ask.args(["-c", crate::engine::drive_wear::ASK_SH]);
        // A failed asking is an answer without its end: asked again in an hour.
        Some(fleetd_infra::child::capped(&mut ask, None, Duration::from_secs(30), 64 << 10).map(|out| out.out_text()).unwrap_or_default())
    }
}

fn target_record<'a>(output: &'a str, kind: &str, qualified: bool) -> Option<Vec<&'a str>> {
    let start = format!("{kind} installed\n");
    let body = output.strip_prefix(&start).or_else(|| output.split_once(&format!("\n{start}")).map(|(_, tail)| tail))?;
    let (targets, _) = body.split_once(&format!("\n{kind} end\n"))?;
    requirements::installed_targets(targets.as_bytes(), qualified)
}

fn remote_target_inventory(reply: &SshOutput) -> RustTargetInventory {
    if reply.rc != 0 { return RustTargetInventory::default(); }
    let mut inv = reply.stdout.splitn(3, '\n').nth(2).map(RustTargetInventory::parse).unwrap_or_default();
    let lines: Vec<&str> = reply.stdout.lines().collect();
    inv.host_facts = json!(parse_host_facts(&lines));
    inv.lean_toolchains = json!(parse_lean_toolchains(&lines));
    inv.job_asks = parse_job_asks(&lines);
    inv.whole = inv.answered_whole(&reply.stdout);
    inv
}

/// Raw remote load average for node-list display, not the placement health sensor's `load`.
pub(crate) const REMOTE_PROBE_LOAD_KEY: &str = "remote_probe_load_1m";
/// A node record's fab CPU and memory counters as its last answered probe read them (`compute_usage`).
pub(crate) const COMPUTE_USAGE_KEY: &str = "compute_usage";
/// A node record whose last answered probe read no hot disk (`hot_disk_kb -`): placement refuses its disk (engine.rs).
pub(crate) const DISK_UNREAD_KEY: &str = "disk_unread";
pub(crate) const MEMORY_UNREAD_KEY: &str = "memory_unread";
/// A node record's overflow work volume as its last answered probe read it (`work_disk_kb SIZE AVAIL DEV`):
/// `{size_bytes, avail_bytes, dev}`, absent when the node renders none beside its hot tier (placement.disk_overflow).
pub(crate) const WORK_DISK_KEY: &str = "work_disk";
/// In the work volume's record: each unleased warm slot on it by name, as its last exit left it (`work_slot_idle`).
pub(crate) const WORK_SLOT_IDLE_KEY: &str = "slot_idle_bytes";
/// A node record's node-wide I/O full stall (avg60 %) as its last answered probe read it, `{pct, at_ms}`, the probe's
/// `io_psi_full_avg60` whatever is read for its own stall (engine overflow_health).
pub(crate) const HOST_IO_FULL_KEY: &str = "host_io_full";
/// A node record whose I/O stall was one job's while its hot disk wrote quickly (engine one_jobs_stall): `{io_pct, fsync_ms}`,
/// the stall as the slice read it and the small synced write's wait. Its `io_pressure_full_pct` is then the next job's.
pub(crate) const ONE_JOB_STALL_KEY: &str = "one_job_stall";
/// A node record's leased warm slots as its last answered probe read them, beside the hot disk it read (`SlotNow`).
pub(crate) const SLOT_NOW_KEY: &str = "slot_now";
/// The bytes of a node's warm slots in memory (ci.target_ram) that no job holds, as its last answered probe read them; absent at 0.
pub(crate) const RAM_SLOTS_IDLE_KEY: &str = "ram_slots_idle_bytes";
pub(crate) const BROWSERS_KEY: &str = "browsers";

/// Each running attempt's leased warm slot as one probe answer read it (`slot_now_kb`), in the same script and after
/// the free space it read (`hot_disk_kb`), with that free space's figures, so a claim credits a slot only against the
/// free space it was read beside (engine disk_claim_of).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotNow {
    pub total_bytes: u64, pub used_bytes: u64, pub at_ms: u64, pub slots: BTreeMap<String, u64>,
    /// Each unleased warm slot by name (`<repo key>.<n>`) as its last exit left it (`slot_idle`), read in the same answer
    /// after the free space: the node drops that reading before a lease or a gc removal touches the slot, so it holds
    /// across a fabd restart (engine scratch_by_host). None: the answer read no slots.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub idle: Option<BTreeMap<String, u64>>,
    /// Each shared folder by the same names (`slot_base`): in none of the other maps, for no job can lease it.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub base: Option<BTreeMap<String, u64>>,
    /// The running attempt that leases each warm slot, by the slot's name (`slot_held`), read in the same answer. A slot in
    /// neither map is not known to be leased: removed, changed since its reading, unread, or read before the probe said this.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] pub held: BTreeMap<String, String>,
}

impl SlotNow {
    /// The node's slot reading while its hot disk figures are still the ones that answer read beside it; None when any
    /// other path has written them since, or the answer read none.
    pub fn of(node: &NodeRecord) -> Option<Self> {
        let s: Self = serde_json::from_value(node.extra.get(SLOT_NOW_KEY)?.clone()).ok()?;
        (s.total_bytes == node.disk_total_bytes && s.used_bytes == node.disk_used_bytes).then_some(s)
    }
}

/// A node record whose measured idle is a remote probe's /proc/stat window (`cpu_idle_pct`), not the local sensors.
pub(crate) const IDLE_WINDOW_KEY: &str = "idle_window";
/// `[fab, others]`: the cpu.weight of the fab login's user slice and the sum of the other user slices' beside it, as the
/// node's probe read them; absent when either is unread.
pub(crate) const CPU_WEIGHTS_KEY: &str = "cpu_weights";
/// The hub time when the remote probe carrying `cpu_idle_pct` began, paired to `measured_at_ms` so a later update
/// cannot inherit a stale bound (`idle_window_covered_at_ms`).
pub(crate) const IDLE_WINDOW_START_MS_KEY: &str = "idle_window_start_ms";

/// Earliest hub timestamp guaranteed covered by `node`'s current CPU reading: for a remote probe whose `/proc/stat`
/// window began after the probe launched, that launch time (when paired to `node.measured_at_ms`), else `measured_at_ms`.
pub(crate) fn idle_window_covered_at_ms(node: &NodeRecord) -> Option<u64> {
    let at = node.measured_at_ms?;
    let start = node.extra.get(IDLE_WINDOW_START_MS_KEY)
        .filter(|v| v.get("at_ms").and_then(Value::as_u64) == Some(at))
        .and_then(|v| v.get("start_ms").and_then(Value::as_u64));
    Some(start.map_or(at, |s| s.min(at)))
}

/// The boot a node's record is bound to, None while no answer has named one.
pub(crate) fn boot_id_of(node: &NodeRecord) -> Option<String> {
    node.extra.get("boot_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(crate) fn bind_boot(node: &mut NodeRecord, boot: &str) {
    let bound = boot_id_of(node);
    if boot.is_empty() { return; }
    let fence = node.extra.get("fence").and_then(Value::as_i64).filter(|f| *f > 0);
    if bound.as_deref() == Some(boot) {
        if fence.is_none() { node.extra.insert("fence".to_owned(), json!(1)); }
        return;
    }
    let fence = if bound.is_some() { fence.unwrap_or(1) + 1 } else { fence.unwrap_or(1) };
    node.extra.insert("boot_id".to_owned(), json!(boot));
    node.extra.insert("fence".to_owned(), json!(fence));
}

// Keep the remote answer's clock and generation beside, not inside, node.list's compute_usage.
const COMPUTE_STAMP_KEY: &str = "compute_stamp";

pub(crate) fn compute_cpu_sample(node: &NodeRecord) -> Option<Value> {
    let stamp = node.extra.get(COMPUTE_STAMP_KEY)?;
    let sampled_at_ms = stamp["at_ms"].as_u64().filter(|ms| *ms > 0)?;
    let fence = stamp["fence"].as_i64().filter(|f| *f > 0)?;
    if node.extra.get("fence")?.as_i64()? != fence || !valid_counter_boot(node.extra.get("boot_id")?.as_str()?) { return None; }
    let cpu_usec = node.extra.get(COMPUTE_USAGE_KEY)?["total"]["cpu_usec"].as_u64()?;
    Some(json!({"cpu_usec": cpu_usec, "sampled_at_ms": sampled_at_ms, "fence": fence}))
}

/// A node record's clock against the hub's, in seconds, as its last answered probe read it (node_drain::refuse_return).
pub(crate) const CLOCK_OFF_KEY: &str = "clock_off_s";

pub fn apply_probe_outcome(node: &mut NodeRecord, outcome: &ProbeOutcome) {
    if !matches!(outcome, ProbeOutcome::Skipped) {
        node.extra.remove(COMPUTE_STAMP_KEY);
        // Keep the latest observation truthful (NO_ANSWER), without treating a timeout as proof of recovery.
        if matches!(outcome, ProbeOutcome::TimedOut { .. } | ProbeOutcome::NoAnswer { .. }) && unreachable(node) {
            remember_unreachable(node);
        } else {
            node.extra.remove(PRIOR_UNREACHABLE);
        }
    }
    if matches!(outcome, ProbeOutcome::Answered(a) if a.hot_io_memory && a.hot_io.is_none()) {
        node.extra.insert("hot_io_memory".into(), json!(true));
    } else if !matches!(outcome, ProbeOutcome::Skipped) {
        node.extra.remove("hot_io_memory");
    }
    match outcome {
        ProbeOutcome::Answered(a) if a.ram_slots_idle_bytes > 0 => { node.extra.insert(RAM_SLOTS_IDLE_KEY.to_owned(), json!(a.ram_slots_idle_bytes)); }
        ProbeOutcome::Skipped => {}
        _ => { node.extra.remove(RAM_SLOTS_IDLE_KEY); }
    }
    match outcome {
        ProbeOutcome::Skipped => {}
        ProbeOutcome::Measured(reading) => {
            node.measured_at_ms = Some(reading.measured_at_ms);
            node.extra.remove(IDLE_WINDOW_START_MS_KEY);
            node.measured_load_1m = reading.measured_load_1m;
            node.measured_idle_pct = reading.measured_idle_pct;
            node.cpu_pressure_some_pct = reading.cpu_pressure_some_pct;
            node.io_pressure_full_pct = reading.io_pressure_full_pct;
            node.memory_pressure_full_pct = reading.memory_pressure_full_pct;
            node.stall_source = reading.stall_source.clone();
            node.fab_slice_cpu_weight = reading.cgroup_weight.fab_weight;
            node.sibling_max_cpu_weight = reading.cgroup_weight.max_sibling_weight;
            node.last_seen_ms = reading.measured_at_ms;
            for (k, v) in [("up", json!(true)), ("probe_state", json!("UP")), ("no_answer", json!(false)), ("probe_pending", json!(false)), ("sampled_at", json!(reading.measured_at_ms / 1000))] {
                node.extra.insert(k.to_owned(), v);
            }
            node.extra.remove("reason");
            match reading.measured_load_1m { Some(l1) => { node.extra.insert("load".to_owned(), json!(l1)); } None => { node.extra.remove("load"); } }
            match reading.threads { Some(t) => { node.extra.insert("threads".to_owned(), json!(t)); } None => { node.extra.remove("threads"); } }
        }
        ProbeOutcome::Answered(answer) => {
            bind_boot(node, &answer.boot_id);
            if answer.book_holds.is_empty() { node.extra.remove(crate::engine::BOOK_HOLDS_KEY); }
            else { node.extra.insert(crate::engine::BOOK_HOLDS_KEY.to_owned(), json!(answer.book_holds)); }
            for (k, v) in [("up", json!(true)), ("probe_state", json!("UP")), ("no_answer", json!(false)), ("probe_pending", json!(false)),
                ("sampled_at", json!(answer.at_ms / 1000))] {
                node.extra.insert(k.to_owned(), v);
            }
            node.extra.remove("reason");
            match answer.clock_off_s {
                Some(off) => { node.extra.insert(CLOCK_OFF_KEY.to_owned(), json!(off)); }
                None => { node.extra.remove(CLOCK_OFF_KEY); }
            }
            match answer.load_1m.filter(|l1| l1.is_finite() && *l1 >= 0.0) {
                Some(l1) => { node.extra.insert(REMOTE_PROBE_LOAD_KEY.to_owned(), json!(l1)); }
                None => { node.extra.remove(REMOTE_PROBE_LOAD_KEY); }
            }
            // Beside the free memory of the same answer, never an older one: a server that ended gave its part back there.
            if answer.outside_mem.is_empty() { node.extra.remove(OUTSIDE_MEM_KEY); }
            else { node.extra.insert(OUTSIDE_MEM_KEY.to_owned(), json!(answer.outside_mem)); }
            match answer.mem_outside_bytes {
                Some(mem) => { node.extra.insert(OUTSIDE_FREE_KEY.to_owned(), json!(mem)); }
                None => { node.extra.remove(OUTSIDE_FREE_KEY); }
            }
            if let Some(mem) = answer.mem_avail_bytes.filter(|&b| b > 0) {
                node.memory_available_bytes = mem;
                node.extra.remove(MEMORY_UNREAD_KEY);
                node.extra.insert(crate::light_node::MEMORY_READ_KEY.to_owned(), json!(answer.at_ms));
            } else {
                // An omitted tag on a legacy probe changes neither inventory nor a previous refusal.
                // An explicit failure invalidates the last reading until a fresh one arrives.
                node.extra.remove(crate::light_node::MEMORY_READ_KEY);
                if answer.memory_unread {
                    node.memory_available_bytes = 0;
                    node.extra.insert(MEMORY_UNREAD_KEY.to_owned(), json!(true));
                }
            }
            // A light node's ac_only reads this answer's power, never an older one (crate::light_node).
            match answer.power_ac {
                Some(ac) => { node.extra.insert(crate::light_node::POWER_AC_KEY.to_owned(), json!(ac)); }
                None => { node.extra.remove(crate::light_node::POWER_AC_KEY); }
            }
            // The overflow work volume beside the hot tier (placement.disk_overflow), as this answer read it: its size,
            // available and device, or unread when the node renders none or the path does not read.
            // Beside them its mount point (the name its disk health readings go by) and its idle warm slots' bytes.
            match answer.work_disk_bytes {
                Some((size, avail, dev)) => {
                    let mut doc = json!({"size_bytes": size, "avail_bytes": avail, "dev": dev});
                    if let Some(m) = &answer.work_disk_mount { doc["mount"] = json!(m); }
                    if let Some(idle) = &answer.work_slot_idle_bytes { doc[WORK_SLOT_IDLE_KEY] = json!(idle); }
                    node.extra.insert(crate::probe::WORK_DISK_KEY.to_owned(), doc);
                }
                None => { node.extra.remove(crate::probe::WORK_DISK_KEY); }
            }
            // The node-wide I/O full stall as this answer read it, stamped, for the overflow volume's health bar.
            match answer.host_io_full_pct {
                Some(p) => { node.extra.insert(HOST_IO_FULL_KEY.to_owned(), json!({"pct": p, "at_ms": answer.at_ms})); }
                None => { node.extra.remove(HOST_IO_FULL_KEY); }
            }
            // The hot disk as this probe measured it replaces the inventory's static disk_free_gb; an answer that read
            // none marks the figure unread, and placement refuses the node's disk rather than trust the static one.
            match answer.hot_disk_bytes {
                Some((size, avail)) => {
                    node.disk_total_bytes = size;
                    node.disk_used_bytes = size - avail;
                    node.extra.remove(DISK_UNREAD_KEY);
                    // df runs before the rest of the probe. Its reply time cannot order it after a concurrent room read.
                    let at_ms = answer.disk_probe_started_ms.unwrap_or(answer.at_ms).min(answer.at_ms);
                    let now = SlotNow { total_bytes: size, used_bytes: size - avail, at_ms, slots: answer.slot_now_bytes.clone(), idle: answer.slot_idle_bytes.clone(), base: answer.slot_base_bytes.clone(), held: answer.slot_held.clone() };
                    node.extra.insert(SLOT_NOW_KEY.to_owned(), json!(now));
                }
                None => { node.extra.insert(DISK_UNREAD_KEY.to_owned(), json!(true)); node.extra.remove(SLOT_NOW_KEY); }
            }
            // The probe's own CPU window is the node's measured idle, as the local sensors' is the hub's: claims stretch
            // on it and the measured bound caps them (engine claim_limit). Unread is no reading, never the last one.
            match answer.cpu_weights {
                Some(weights) => { node.extra.insert(CPU_WEIGHTS_KEY.to_owned(), json!(weights)); }
                None => { node.extra.remove(CPU_WEIGHTS_KEY); }
            }
            match answer.cpu_idle_pct {
                Some(idle) => {
                    // The probe's /proc/stat window runs during the SSH flight. Its reply time cannot order it after a start dispatched mid-flight.
                    let start_ms = answer.disk_probe_started_ms.unwrap_or(answer.at_ms).min(answer.at_ms);
                    node.measured_idle_pct = Some(idle);
                    node.measured_at_ms = Some(answer.at_ms);
                    node.extra.insert(IDLE_WINDOW_KEY.to_owned(), json!(true));
                    node.extra.insert(IDLE_WINDOW_START_MS_KEY.to_owned(), json!({"start_ms": start_ms, "at_ms": answer.at_ms}));
                }
                None => {
                    node.measured_idle_pct = None;
                    node.measured_at_ms = None;
                    node.extra.remove(IDLE_WINDOW_KEY);
                    node.extra.remove(IDLE_WINDOW_START_MS_KEY);
                }
            }
            // Each answer replaces the last: a figure this probe did not read is unknown, never the old one.
            node.cpu_pressure_some_pct = answer.cpu_pressure_some_pct;
            node.io_pressure_full_pct = answer.io_pressure_full_pct;
            node.memory_pressure_full_pct = answer.memory_pressure_full_pct;
            node.stall_source = answer.stall_source.clone();
            match &answer.compute_usage {
                Some(cu) => {
                    node.extra.insert(COMPUTE_USAGE_KEY.to_owned(), cu.clone());
                    if valid_counter_boot(&answer.boot_id) {
                        let stamp = json!({"at_ms": answer.at_ms, "fence": node.extra.get("fence")});
                        node.extra.insert(COMPUTE_STAMP_KEY.to_owned(), stamp);
                    }
                }
                None => { node.extra.remove(COMPUTE_USAGE_KEY); }
            }
            match &answer.browsers {
                Some(browsers) => {
                    node.extra.insert(BROWSERS_KEY.to_owned(), json!(browsers));
                    let caps = node.extra.entry("capabilities".to_owned()).or_insert_with(|| json!({}));
                    if !caps.is_object() { *caps = json!({}); }
                    caps[BROWSER] = json!(browsers);
                }
                None => { node.extra.remove(BROWSERS_KEY); }
            }
        }
        ProbeOutcome::TimedOut { .. } | ProbeOutcome::NoAnswer { .. } => {
            node.extra.remove(REMOTE_PROBE_LOAD_KEY);
            node.extra.remove(COMPUTE_USAGE_KEY);
            node.extra.remove(BROWSERS_KEY);
            forget_stall(node);
            let reason = match outcome {
                ProbeOutcome::TimedOut { elapsed_ms, timeout_ms } => format!("probe timed out after {elapsed_ms}ms (limit {timeout_ms}ms)"),
                ProbeOutcome::NoAnswer { reason } => reason.clone(),
                _ => unreachable!("this arm's outcomes"),
            };
            for (k, v) in [("up", json!(false)), ("probe_state", json!("NO_ANSWER")), ("no_answer", json!(true)), ("probe_pending", json!(true)), ("reason", json!(reason))] {
                node.extra.insert(k.to_owned(), v);
            }
        }
        ProbeOutcome::Unreachable { reason } => {
            node.extra.remove(REMOTE_PROBE_LOAD_KEY);
            node.extra.remove(COMPUTE_USAGE_KEY);
            node.extra.remove(BROWSERS_KEY);
            forget_stall(node);
            for (k, v) in [("up", json!(false)), ("probe_state", json!("UNREACHABLE")), ("no_answer", json!(false)), ("probe_pending", json!(false)), ("reason", json!(reason))] {
                node.extra.insert(k.to_owned(), v);
            }
        }
    }
}

/// What a node's probes have gone unanswered since this fabd first read it, held or not. Totals, so a reader that looks every
/// few minutes misses no silence in between; they start again with fabd.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct ProbeSilence {
    /// The last answer; None before the first.
    answered_at_ms: Option<u64>,
    /// The answer the silence now running began at (its first failed probe when none came before); None while it answers.
    silent_since_ms: Option<u64>,
    /// Silences begun, and the milliseconds of those that ended.
    silences: u64,
    silent_ms: u64,
    /// The silence now running: its first failed probe, which of the ways it went unanswered, and the load then.
    #[serde(default)]
    began_ms: u64,
    #[serde(default)]
    why: String,
    #[serde(default)]
    load: Option<f64>,
    /// Answers that came back after their probe's deadline and were thrown away, and how long the last of them took.
    #[serde(default)]
    late: u64,
    #[serde(default)]
    late_ms: u64,
}

fn silence_of(node: &NodeRecord) -> ProbeSilence {
    node.extra.get(PROBE_SILENCE_KEY).and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
}

/// Count an answer that came too late to be used. It says nothing itself: the silence's last line does.
fn count_late(node: &mut NodeRecord, took_ms: u64) {
    let mut s = silence_of(node);
    s.late = s.late.saturating_add(1);
    s.late_ms = took_ms;
    node.extra.insert(PROBE_SILENCE_KEY.to_owned(), json!(s));
}

fn note_thrown(store: &Mutex<Box<dyn FabStore>>, host: &str, took: Duration) {
    if let Ok(mut guard) = store.lock() {
        if let Some(node) = guard.snapshot_mut().nodes.get_mut(host) { count_late(node, took.as_millis() as u64); }
    }
}

pub(crate) const PROBE_SILENCE_KEY: &str = "probe_silence";

/// Count `outcome` into the node's silences, before apply_probe_outcome drops the load it had. The words for fabd's log when
/// a silence begins or ends; None on every probe between.
fn note_silence(node: &mut NodeRecord, outcome: &ProbeOutcome, now: u64) -> Option<String> {
    let (at, failed) = match outcome {
        ProbeOutcome::Skipped => return None,
        ProbeOutcome::Answered(a) => (a.at_ms, None),
        ProbeOutcome::Measured(r) => (r.measured_at_ms, None),
        ProbeOutcome::TimedOut { elapsed_ms, timeout_ms } => (now, Some(("no answer in time", format!("its probe timed out after {elapsed_ms} ms (limit {timeout_ms} ms)")))),
        ProbeOutcome::NoAnswer { reason } => (now, Some((if reason.starts_with("not asked") { "never asked" } else { "no answer in time" }, reason.clone()))),
        ProbeOutcome::Unreachable { reason } => (now, Some(("unreachable", reason.clone()))),
    };
    let mut s = silence_of(node);
    let (host, secs) = (&node.host, |ms: u64| ms as f64 / 1000.0);
    let load_said = |load: Option<f64>| load.map_or_else(|| "its load then unread".to_owned(), |l| format!("load {l:.1} on {} threads then", node.total_cores));
    let words = match (failed, s.silent_since_ms) {
        (Some((kind, why)), None) => {
            s.silent_since_ms = Some(s.answered_at_ms.unwrap_or(at));
            s.silences += 1;
            (s.began_ms, s.why) = (at, kind.to_owned());
            s.load = node.extra.get(REMOTE_PROBE_LOAD_KEY).and_then(Value::as_f64).or(node.measured_load_1m);
            let last = s.answered_at_ms.map_or_else(|| "no answer yet from it since fabd started".to_owned(), |t| format!("last answer {:.1} s ago", secs(at.saturating_sub(t))));
            Some(format!("fabd: node {host}: silent ({kind}): {why}; {last}, {}", load_said(s.load)))
        }
        (Some(_), Some(_)) => None,
        (None, since) => {
            let late = std::mem::take(&mut s.late);
            s.answered_at_ms = Some(at);
            s.silent_since_ms = None;
            since.map(|t| {
                let ms = at.saturating_sub(t);
                s.silent_ms = s.silent_ms.saturating_add(ms);
                let kind = if late == 0 { s.why.clone() } else { format!("answer thrown away: {late} came back too late, the last after {} ms", s.late_ms) };
                format!("fabd: node {host}: answers again after {:.1} s of silence ({kind}); it began {:.1} s ago, its last answer then {:.1} s old, {}",
                    secs(ms), secs(at.saturating_sub(s.began_ms)), secs(s.began_ms.saturating_sub(t)), load_said(s.load))
            })
        }
    };
    node.extra.insert(PROBE_SILENCE_KEY.to_owned(), json!(s));
    words
}

/// Why the free memory of a node whose last probe ran out of time (NO_ANSWER) is unknown: no probe ever read it, or the last
/// reading is older than placement.reading_max_age_ms (0: any age stands). A box short of memory answers late first, and an
/// unread figure must not fall back to the inventory's whole RAM there. One timeout after a fresh reading fences nothing.
pub(crate) fn memory_unanswered(node: &NodeRecord, now: u64, max_age_ms: u64) -> Option<String> {
    if node.memory_total_bytes == 0 || node.extra.get("probe_state").and_then(Value::as_str) != Some("NO_ANSWER") { return None; }
    if node.memory_available_bytes == 0 {
        return Some(format!("memory_unread: {}'s probe got no answer in time, and none has read its free memory yet", node.host));
    }
    let age = now.saturating_sub(node.extra.get(crate::light_node::MEMORY_READ_KEY).and_then(Value::as_u64)?);
    (max_age_ms > 0 && age > max_age_ms).then(|| format!(
        "memory_unread: {}'s probe gets no answer in time, and its last memory reading is {} s old, past placement.reading_max_age_ms {max_age_ms}", node.host, age / 1000))
}

pub(crate) const PRIOR_UNREACHABLE: &str = "prior_unreachable";

/// Carry the placement refusal without inventing a fresh probe or changing administrative status.
pub(crate) fn remember_unreachable(node: &mut NodeRecord) {
    node.extra.insert(PRIOR_UNREACHABLE.into(), json!(true));
}

/// Only a hard failure fences placement. Timeout, registration and restart prove neither outage nor recovery.
pub fn unreachable(node: &NodeRecord) -> bool {
    match node.extra.get("probe_state").and_then(Value::as_str) {
        Some("UNREACHABLE") => true,
        Some("UP") => false,
        _ => node.extra.get(PRIOR_UNREACHABLE).and_then(Value::as_bool) == Some(true),
    }
}

/// A probe that did not answer leaves no stall reading: a stale calm figure would let placement refuse a stalled
/// node "while another reads calm" when that other node is down.
fn forget_stall(node: &mut NodeRecord) {
    node.io_pressure_full_pct = None;
    node.memory_pressure_full_pct = None;
    node.stall_source = None;
    node.extra.remove(ONE_JOB_STALL_KEY);
}

// ---------------------------------------------------------------------------
// Bounded background probe runner (outside plan_placement / dispatch tick)
// ---------------------------------------------------------------------------

pub const DEFAULT_PROBE_POOL_WORKERS: usize = 32;

type ProbeTask = Box<dyn FnOnce() + Send + 'static>;

struct PoolInner {
    queue: VecDeque<ProbeTask>,
    closed: bool,
    workers: usize,
    idle: usize,
    max_workers: usize,
}

pub struct ProbePool {
    inner: Arc<(Mutex<PoolInner>, Condvar)>,
    handles: Mutex<Vec<JoinHandle<()>>>,
    prefix: String,
}

impl ProbePool {
    pub fn new(max_workers: usize, prefix: &str) -> Self {
        Self {
            inner: Arc::new((Mutex::new(PoolInner {
                queue: VecDeque::new(), closed: false, workers: 0, idle: 0, max_workers: max_workers.max(1),
            }), Condvar::new())),
            handles: Mutex::new(Vec::new()),
            prefix: prefix.to_owned(),
        }
    }

    /// Queue `task` for a worker. False when none will run it: the pool is closed, or no thread could be started and none runs.
    pub fn submit<F: FnOnce() + Send + 'static>(&self, task: F) -> bool {
        let (lock, cv) = &*self.inner;
        let Ok(mut g) = lock.lock() else { return false; };
        if g.closed { return false; }
        g.queue.push_back(Box::new(task));
        // A notified worker is still idle until it reacquires the lock. Don't
        // count it again for every host submitted in the same sweep.
        if g.queue.len() <= g.idle || g.workers >= g.max_workers { cv.notify_one(); return true; }
        // Started under the lock, so a start that fails takes back this task and no other.
        let inner = Arc::clone(&self.inner);
        let started = thread::Builder::new().name(format!("{}-{}", self.prefix, g.workers + 1)).spawn(move || {
            let (lock, cv) = &*inner;
            loop {
                let task = {
                    let Ok(mut g) = lock.lock() else { return; };
                    loop {
                        if let Some(t) = g.queue.pop_front() { break Some(t); }
                        if g.closed { break None; }
                        g.idle += 1;
                        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                        g.idle = g.idle.saturating_sub(1);
                    }
                };
                let Some(task) = task else { return };
                // A task that panics has said so on stderr; its worker stays for the next one.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
            }
        });
        match started {
            Ok(h) => {
                g.workers += 1;
                if let Ok(mut hs) = self.handles.lock() { hs.push(h); }
                true
            }
            Err(_) if g.workers > 0 => { cv.notify_one(); true }
            Err(_) => { g.queue.pop_back(); false }
        }
    }

    pub fn shutdown_nowait(&self) {
        let (lock, cv) = &*self.inner;
        if let Ok(mut g) = lock.lock() { g.closed = true; cv.notify_all(); }
    }

    pub fn shutdown_wait(&self) {
        self.shutdown_nowait();
        let handles: Vec<_> = self.handles.lock().map(|mut hs| hs.drain(..).collect()).unwrap_or_default();
        for h in handles { let _ = h.join(); }
    }
}

impl Drop for ProbePool {
    fn drop(&mut self) { self.shutdown_nowait(); }
}

#[test]
fn a_waking_probe_worker_covers_only_one_queued_host() {
    // Model one sleeper that cannot reacquire the lock until both submits finish.
    // No scheduling race: the first wake is still outstanding at the second submit.
    for limit in [1, 2] {
        let pool = ProbePool::new(limit, "probe-burst");
        {
            let mut state = pool.inner.0.lock().unwrap();
            state.workers = 1;
            state.idle = 1;
        }
        assert!(pool.submit(|| {}));
        assert_eq!(pool.inner.0.lock().unwrap().workers, 1, "reuse the sleeper");
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(pool.submit(move || { let _ = tx.send(()); }));
        pool.shutdown_wait();
        assert_eq!(pool.inner.0.lock().unwrap().workers, limit, "grow only up to the bound");
        assert_eq!(rx.try_recv().is_ok(), limit == 2, "a spare worker must drain the burst");
    }
}

/// One box's probe in flight. However its worker leaves, a panic included, the box is out of flight and the sweep goes on.
struct InFlight { host: String, slot: Arc<ProbeSlot>, in_flight: Arc<Mutex<HashMap<String, Arc<ProbeSlot>>>> }

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut inf) = self.in_flight.lock() { inf.remove(&self.host); }
        self.slot.with(|s| s.done = true);
    }
}

/// Who spoke first for one box in one sweep: its probe, or the sweep at the probe's deadline. The first decides, once, so
/// a box that answered in time is never written NO_ANSWER while its answer waits for the store or its inventory still runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict { Reported, Overdue }

#[derive(Default)]
struct ProbeState { asked_at: Option<Instant>, verdict: Option<Verdict>, published_at: Option<Instant>, done: bool }

#[derive(Default)]
struct ProbeSlot { state: Mutex<ProbeState>, cv: Condvar }

impl ProbeSlot {
    fn with<R>(&self, f: impl FnOnce(&mut ProbeState) -> R) -> R {
        let out = f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
        self.cv.notify_all();
        out
    }
    /// Take the verdict; false when the other side already has it.
    fn take(&self, verdict: Verdict) -> bool { self.with(|s| s.verdict.is_none() && { s.verdict = Some(verdict); true }) }
    fn published_at(&self) -> Option<Instant> { self.with(|s| s.published_at) }
    /// A probe the next sweep finds still in flight is hung, unless its answer only waits for the store, or was published
    /// within the last `timeout` (its inventory still runs).
    fn hung(&self, timeout: Duration) -> bool {
        self.with(|s| s.verdict != Some(Verdict::Reported) || s.published_at.is_some_and(|at| at.elapsed() > timeout))
    }
    /// Until the probe is done, `stopped` is set or the box has had `timeout` since a worker asked it; one no worker has
    /// asked by `give_up` ends the wait too.
    fn wait(&self, timeout: Duration, give_up: Instant, stopped: &AtomicBool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !state.done && !stopped.load(Ordering::SeqCst) {
            let left = state.asked_at.map_or(give_up, |at| at + timeout).saturating_duration_since(Instant::now());
            if left.is_zero() { return; }
            state = self.cv.wait_timeout(state, left.min(Duration::from_millis(20))).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

fn timely_probe(started: Instant, answered_at: Instant, deadline: Duration) -> Option<Duration> {
    answered_at.checked_duration_since(started).filter(|&elapsed| elapsed <= deadline)
}

/// Tools, versions, kernel modules and what the login may do change with a person's act, so a probe does not ask them each
/// time: only on a new boot, after a silence, when placement or a failed job wants them (`ask_tools_again`), and every
/// TOOLS_EVERY_PROBES. An asking that brought no whole answer is repeated at the probe's own pace doubled each time.
#[derive(Clone)]
struct ToolsPace { every_ms: u64, interval_ms: u64, asks: String }

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ToolsRead {
    at_ms: u64,
    boot: String,
    /// Askings in a row that brought no whole answer; at least 1 after a silence.
    missed: u32,
    /// The questions as asked (`ToolsPace::asks`): another program or setting asks anew.
    asks: String,
}

fn tools_read(node: &NodeRecord) -> Option<ToolsRead> { serde_json::from_value(node.extra.get(TOOLS_READ)?.clone()).ok() }

impl ToolsPace {
    fn of(config: &FabConfig) -> Self {
        let asks = requirements::capability_probes_sh(config.extra.get(requirements::CAPABILITY_PROBES_SETTING), requirements::configured_userns_helper(&config.extra)).unwrap_or_default() + RUST_TARGET_SH;
        Self { every_ms: config.probe_interval_ms.saturating_mul(TOOLS_EVERY_PROBES), interval_ms: config.probe_interval_ms, asks: fleetd_infra::crypto::sha256_hex(asks.as_bytes())[..16].to_owned() }
    }

    /// The boot whose readings still stand on NODE, None when its next probe asks.
    fn held(&self, node: &NodeRecord, now: u64) -> Option<String> {
        let read = tools_read(node)?;
        let wait = if read.missed == 0 { self.every_ms } else { self.interval_ms.saturating_mul(1 << read.missed.min(16)).min(self.every_ms) };
        let age = now.checked_sub(read.at_ms)?;
        (age < wait && read.asks == self.asks && read.boot == boot_id_of(node).unwrap_or_default()).then_some(read.boot)
    }
}

/// Record that NODE's slow facts were asked (HEARD), or that it was silent, so its next answer brings them. Answers HEARD.
fn note_tools_asked(node: &mut NodeRecord, got: &RustTargetInventory, heard: bool) -> bool {
    let was = tools_read(node);
    let missed = was.as_ref().map_or(0, |r| r.missed);
    let read = if heard {
        ToolsRead { at_ms: now_ms(), boot: boot_id_of(node).unwrap_or_default(), missed: if got.whole { 0 } else { missed.saturating_add(1) }, asks: got.asks.clone() }
    } else if let Some(r) = was { ToolsRead { missed: missed.max(1), ..r } } else { return false };
    node.extra.insert(TOOLS_READ.to_owned(), json!(read));
    heard
}

/// The node's next probe asks its slow facts: a job was refused for one, or failed as on a box that lacks a tool.
pub(crate) fn ask_tools_again(node: &mut NodeRecord) { node.extra.remove(TOOLS_READ); }

/// The same once the last answer is `age_ms` old: somebody is expected to change one of them soon.
pub(crate) fn ask_tools_again_after(node: &mut NodeRecord, age_ms: u64) {
    if tools_read(node).is_some_and(|r| now_ms().saturating_sub(r.at_ms) >= age_ms) { ask_tools_again(node); }
}

/// What fabd keeps of a node's slow facts over its own restart, and puts back.
pub(crate) fn kept_tools(node: &NodeRecord) -> Value {
    let caps: serde_json::Map<String, Value> = node.extra.get("capabilities").and_then(Value::as_object).into_iter().flatten()
        .filter(|(kind, _)| PROBE_CAPABILITIES.contains(&kind.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    json!({TOOLS_READ: node.extra.get(TOOLS_READ), "capabilities": caps, CAPABILITIES_UNREAD: node.extra.get(CAPABILITIES_UNREAD)})
}
pub(crate) fn restore_tools(node: &mut NodeRecord, mut kept: Value) {
    if !kept[TOOLS_READ].is_object() { return; }
    for key in [TOOLS_READ, "capabilities", CAPABILITIES_UNREAD] {
        let value = kept[key].take();
        if value.is_object() { node.extra.insert(key.to_owned(), value); }
    }
}

pub struct NodeProbeRunner {
    store: Arc<Mutex<Box<dyn FabStore>>>,
    engine: Arc<JobEngine>,
    prober: Arc<dyn NodeProber>,
    remote: Option<Arc<NodeRunner>>,
    contact: Arc<crate::node_contact::NodeContact>,
    /// The computers a job only visits (crate::visit): never probed, never fenced for having no inventory row.
    visited: HashSet<String>,
    /// `placement.host_io_pressure_max_pct`, read over each remote answer's stall PSI (`remote_stall_psi`).
    host_io_bar: f64,
    probe_timeout_ms: u64,
    probe_interval_ms: u64,
    tools: ToolsPace,
    node_quarantine_ms: u64,
    in_flight: Arc<Mutex<HashMap<String, Arc<ProbeSlot>>>>,
    probe_pool: Mutex<Option<Arc<ProbePool>>>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    stopped: Arc<AtomicBool>,
    loop_handle: Mutex<Option<JoinHandle<()>>>,
    first_probe_deadline_ms: u64,
    loop_started: Mutex<Option<Instant>>,
    first_up: Mutex<HashSet<String>>,
    deadline_noted: AtomicBool,
}

impl NodeProbeRunner {
    pub fn new(store: Arc<Mutex<Box<dyn FabStore>>>, engine: Arc<JobEngine>, prober: Arc<dyn NodeProber>, config: &FabConfig) -> Self {
        Self {
            store, engine, prober, remote: None, contact: Arc::clone(&config.node_contact),
            visited: crate::visit::rows(config).0.into_keys().collect(),
            host_io_bar: config.host_io_pressure_max_pct,
            probe_timeout_ms: config.probe_timeout_ms,
            probe_interval_ms: config.probe_interval_ms,
            tools: ToolsPace::of(config),
            node_quarantine_ms: config.node_quarantine_ms,
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            probe_pool: Mutex::new(None),
            stop: Arc::new((Mutex::new(false), Condvar::new())),
            stopped: Arc::new(AtomicBool::new(false)),
            loop_handle: Mutex::new(None),
            first_probe_deadline_ms: config.first_probe_deadline_ms,
            loop_started: Mutex::new(None),
            first_up: Mutex::new(HashSet::new()),
            deadline_noted: AtomicBool::new(false),
        }
    }

    pub(crate) fn with_remote(mut self, runner: Arc<NodeRunner>) -> Self {
        self.remote = Some(runner);
        self
    }

    fn hosts(&self) -> Vec<(String, bool)> {
        let Ok(guard) = self.store.lock() else { return Vec::new(); };
        guard.snapshot().nodes.keys().filter_map(|host| {
            let local = self.prober.handles(host);
            (local || (self.remote.as_ref().is_some_and(|r| r.reaches(host)) && !self.visited.contains(host) && !self.contact.left(host))).then(|| (host.clone(), local))
        }).collect()
    }

    /// Fence the nodes the inventory no longer names (`NodeContact::left`): nothing probes them, so their record reads
    /// UNREACHABLE for that reason until the inventory names them again. Answers those not fenced before.
    pub(crate) fn fence_left(&self) -> Result<Vec<String>, crate::FabError> {
        let mut guard = self.store.lock().map_err(|_| crate::FabError::internal("store lock poisoned"))?;
        let left: Vec<String> = guard.snapshot().nodes.values()
            .filter(|n| n.host != "local" && !self.prober.handles(&n.host) && !self.visited.contains(&n.host) && self.contact.left(&n.host))
            .filter(|n| !unreachable(n) || n.extra.get("reason").and_then(Value::as_str) != Some(crate::node_contact::left_words(&n.host).as_str()))
            .map(|n| n.host.clone()).collect();
        for host in &left {
            if let Some(node) = guard.snapshot_mut().nodes.get_mut(host) {
                apply_probe_outcome(node, &ProbeOutcome::Unreachable { reason: crate::node_contact::left_words(host) });
            }
        }
        if !left.is_empty() { guard.commit()?; }
        drop(guard);
        if let Some(remote) = &self.remote { for host in &left { remote.drop_watch(host); } }
        Ok(left)
    }

    pub(crate) fn remote_hosts(&self) -> Vec<String> {
        self.hosts().into_iter().filter_map(|(host, local)| (!local).then_some(host)).collect()
    }

    /// Start the background probe loop and its shared bounded `ProbePool` (idempotent).
    pub fn start(self: &Arc<Self>) {
        let Ok(mut handle_guard) = self.loop_handle.lock() else { return; };
        if handle_guard.is_some() { return; }
        if let Ok(mut pool_guard) = self.probe_pool.lock() {
            if pool_guard.is_none() {
                *pool_guard = Some(Arc::new(ProbePool::new(DEFAULT_PROBE_POOL_WORKERS, "fabd-probe")));
            }
        }
        self.stopped.store(false, Ordering::SeqCst);
        if let Ok(mut stop_flag) = self.stop.0.lock() { *stop_flag = false; }
        if let Ok(mut at) = self.loop_started.lock() { at.get_or_insert_with(Instant::now); }
        let runner = Arc::clone(self);
        let interval = Duration::from_millis(self.probe_interval_ms.max(10));
        if let Ok(h) = thread::Builder::new().name("fabd-probe-loop".to_owned()).spawn(move || loop {
            if runner.is_stopped() { break; }
            runner.probe_once();
            if runner.wait_interval_or_stop(interval) { break; }
        }) {
            *handle_guard = Some(h);
        }
    }

    /// Signal the background probe loop to exit, retire its shared `ProbePool`, and join cleanly.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut stop_flag) = self.stop.0.lock() { *stop_flag = true; self.stop.1.notify_all(); }
        if let Some(pool) = self.probe_pool.lock().ok().and_then(|mut g| g.take()) {
            pool.shutdown_nowait();
        }
        if let Some(handle) = self.loop_handle.lock().ok().and_then(|mut g| g.take()) {
            let _ = handle.join();
        }
    }

    fn is_stopped(&self) -> bool { self.stopped.load(Ordering::SeqCst) }

    fn wait_interval_or_stop(&self, dur: Duration) -> bool {
        let Ok(guard) = self.stop.0.lock() else { return true; };
        if *guard || self.is_stopped() { return true; }
        let (guard, _) = self.stop.1.wait_timeout(guard, dur).unwrap_or_else(|e| e.into_inner());
        *guard || self.is_stopped()
    }

    /// Execute one bounded parallel probe sweep across all registered handled nodes, reusing the
    /// engine-owned `ProbePool` when running (or a scoped batch for standalone callers).
    pub fn probe_once(&self) {
        if self.is_stopped() { return; }
        let hosts = self.hosts();
        for host in &self.visited { self.engine.note_visited(host); }
        // This computer's drives are read also where it is no node: it holds Fleet and its agents all the same.
        if self.engine.drives_due_here() {
            // It may take half a minute, and must not keep the engine, and so fabd's lock, past its end.
            let (prober, engine) = (Arc::clone(&self.prober), Arc::downgrade(&self.engine));
            // Marked as asked first, so the next sweeps do not ask again beside it.
            self.engine.note_drives(crate::engine::drive_wear::HERE, "");
            let _ = thread::Builder::new().name("fabd-drives".to_owned()).spawn(move || {
                let answer = prober.drives(crate::engine::drive_wear::HERE);
                if let (Some(answer), Some(engine)) = (answer, engine.upgrade()) { engine.note_drives(crate::engine::drive_wear::HERE, &answer); }
            });
        }
        if hosts.is_empty() { return; }
        if let (Some(remote), Ok(guard)) = (&self.remote, self.store.lock()) {
            remote.follow_cache_credit(guard.snapshot().settings.get(crate::node_runner::CACHE_CREDIT_PRESSURE));
        }
        if let Some(remote) = &self.remote { remote.watch(&hosts.iter().filter(|(_, local)| !local).map(|(host, _)| host.clone()).collect::<Vec<_>>(), Arc::new(|| {})); }

        let timeout_ms = self.probe_timeout_ms.max(1);
        let timeout = Duration::from_millis(timeout_ms);
        let quarantine_ms = self.node_quarantine_ms.max(self.probe_interval_ms.saturating_mul(2));
        // Each box's deadline begins when a worker asks it: a full pool's queue is fabd's wait, not the box's silence. Every
        // round of workers ends within one timeout, unless a local probe hangs.
        let give_up = Instant::now() + timeout * (hosts.len().div_ceil(DEFAULT_PROBE_POOL_WORKERS) as u32 + 1);
        let shared = self.probe_pool.lock().ok().and_then(|g| g.clone());
        let scoped = if shared.is_none() {
            Some(Arc::new(ProbePool::new(hosts.len().min(DEFAULT_PROBE_POOL_WORKERS), "fabd-probe")))
        } else { None };
        let pool = shared.as_ref().or(scoped.as_ref()).expect("probe pool");

        let (mut launched, mut already_hung, mut unasked) = (Vec::new(), Vec::new(), Vec::new());
        for (host, local) in hosts {
            let slot = Arc::new(ProbeSlot::default());
            let earlier = {
                let Ok(mut inf) = self.in_flight.lock() else { return };
                let earlier = inf.get(&host).cloned();
                if earlier.is_none() { inf.insert(host.clone(), Arc::clone(&slot)); }
                earlier
            };
            if let Some(earlier) = earlier {
                if earlier.hung(timeout) { already_hung.push((host, local)); }
                continue;
            }
            let (slot_w, prober, store, engine, in_flight, stopped, host_w, host_io_bar) = (
                Arc::clone(&slot), Arc::clone(&self.prober), Arc::clone(&self.store),
                Arc::clone(&self.engine), InFlight { host: host.clone(), slot: Arc::clone(&slot), in_flight: Arc::clone(&self.in_flight) },
                Arc::clone(&self.stopped), host.clone(), self.host_io_bar,
            );
            let remote = if local { None } else { self.remote.clone() };
            let (contact, tools) = (Arc::clone(&self.contact), self.tools.clone());
            let submitted = pool.submit(move || {
                let _in_flight = in_flight;
                let stopped = || stopped.load(Ordering::SeqCst);
                if stopped() { return; }
                // Before the box's own clock begins: the wait for fabd's store is fabd's, not the box's silence.
                let (held, drives_due) = store.lock().ok().map_or((None, false), |g| g.snapshot().nodes.get(&host_w)
                    .map_or((None, false), |n| (tools.held(n, now_ms()), crate::engine::drive_wear::due(g.snapshot().drive_wear.get(&host_w), now_ms()))));
                let started = Instant::now();
                slot_w.with(|s| s.asked_at = Some(started));
                let remaining = || (started + timeout).saturating_duration_since(Instant::now());
                let publish = |outcome: &ProbeOutcome, targets| {
                    // An answer from a node the inventory dropped meanwhile must not read it UP again.
                    if stopped() || (!local && contact.left(&host_w)) { return; }
                    if !slot_w.take(Verdict::Reported) {
                        if matches!(outcome, ProbeOutcome::Answered(_) | ProbeOutcome::Measured(_)) { note_thrown(&store, &host_w, started.elapsed()); }
                        return;
                    }
                    let at = Self::commit_outcome(&store, &engine, &host_w, outcome, quarantine_ms, targets, local);
                    slot_w.with(|s| s.published_at = at);
                };
                if let Some(remote) = remote {
                    let held = held.unwrap_or_default();
                    let left = remaining();
                    let probe_start_ms = now_ms();
                    let mut replies = if left.is_zero() { BTreeMap::new() }
                        else { remote.place_probe(std::slice::from_ref(&host_w), &[], Some(left), &held, drives_due) };
                    let (late, got) = (remaining().is_zero(), replies.remove(&host_w));
                    if late && matches!(&got, Some(Ok(out)) if out.rc == 0) { note_thrown(&store, &host_w, started.elapsed()); }
                    let reply = if late { None } else { got };
                    let mut outcome = remote_outcome(reply.as_ref(), started.elapsed().as_millis() as u64, timeout_ms, host_io_bar);
                    let mut targets = reply.as_ref().and_then(|r| r.as_ref().ok()).map(remote_target_inventory).unwrap_or_default();
                    targets.asks = tools.asks;
                    if let ProbeOutcome::Answered(ref mut answer) = outcome {
                        targets.kept = !held.is_empty() && answer.boot_id == held;
                        answer.disk_probe_started_ms = Some(probe_start_ms);
                        targets.browsers = answer.browsers.as_ref().map_or(Value::Null, |b| json!(b));
                        targets.probes = answer.probes.as_ref().map_or(Value::Null, |p| json!(p));
                    }
                    publish(&outcome, Some(targets));
                    if matches!(outcome, ProbeOutcome::Answered(_)) {
                        engine.give_dead_holds(&host_w);
                        engine.settle_silent(&host_w);
                        if let Some(Ok(out)) = reply.as_ref().filter(|_| drives_due) { engine.note_drives(&host_w, &out.stdout); }
                    }
                } else {
                    let outcome = prober.probe(&host_w, timeout);
                    publish(&outcome, None);
                    // The inventory follows the reading it is no part of: rustup's time never makes the box silent.
                    if matches!(outcome, ProbeOutcome::Measured(_)) && slot_w.published_at().is_some() {
                        let inv = if held.is_some() { Some(RustTargetInventory { kept: true, ..Default::default() }) } else { prober.rust_targets(&host_w, remaining()) };
                        if let Some(mut inv) = inv {
                            inv.asks = tools.asks;
                            inv.browsers = prober.browsers(&host_w).map_or(Value::Null, |b| json!(b));
                            if !stopped() { Self::commit_outcome(&store, &engine, &host_w, &ProbeOutcome::Skipped, quarantine_ms, Some(inv), true); }
                        }
                        if drives_due && !stopped() {
                            if let Some(answer) = prober.drives(&host_w) { engine.note_drives(&host_w, &answer); }
                        }
                    }
                }
            });
            if submitted { launched.push((host, local, slot)); } else { unasked.push((host, local)); }
        }

        let note = |host: &str, local: bool, outcome: ProbeOutcome| {
            // The sweep has taken the box's verdict, so its late answer is dropped and the row reads NO_ANSWER.
            if !local && self.contact.left(host) { return; }
            let targets = (!local).then(RustTargetInventory::default);
            let _ = Self::commit_outcome(&self.store, &self.engine, host, &outcome, quarantine_ms, targets, local);
        };
        for (host, local) in already_hung {
            if self.is_stopped() { return; }
            note(&host, local, ProbeOutcome::TimedOut { elapsed_ms: timeout_ms, timeout_ms });
        }
        for (host, local) in unasked {
            if self.is_stopped() { return; }
            note(&host, local, ProbeOutcome::NoAnswer { reason: "not asked: no probe worker could start on the scheduler's host".to_owned() });
        }
        for (host, local, slot) in &launched {
            slot.wait(timeout, give_up, &self.stopped);
            if !self.is_stopped() && slot.take(Verdict::Overdue) {
                let (done, asked_at) = slot.with(|s| (s.done, s.asked_at));
                note(host, *local, match asked_at {
                    _ if done => ProbeOutcome::NoAnswer { reason: "its probe ended without a reading (fabd's log has the panic)".to_owned() },
                    None => ProbeOutcome::NoAnswer { reason: "not asked: every probe worker of the scheduler was busy".to_owned() },
                    Some(at) => ProbeOutcome::TimedOut { elapsed_ms: (at.elapsed().as_millis() as u64).max(timeout_ms), timeout_ms },
                });
            }
        }
        if let Some(p) = scoped { p.shutdown_nowait(); }
        self.note_first_probes(&launched);
    }

    /// Credit only answers published by this serve before the startup deadline. A slow sibling in the sweep
    /// can delay reporting, and a durable UP from an earlier serve can outlive its process: neither decides timing.
    fn note_first_probes(&self, launched: &[(String, bool, Arc<ProbeSlot>)]) {
        let Some(started) = self.loop_started.lock().ok().and_then(|g| *g) else { return; };
        let deadline = Duration::from_millis(self.first_probe_deadline_ms);
        let Ok(mut seen) = self.first_up.lock() else { return; };
        let mut late = HashSet::new();
        for (host, _, slot) in launched {
            let Some(at) = slot.published_at() else { continue; };
            if let Some(elapsed) = timely_probe(started, at, deadline) {
                if seen.insert(host.clone()) {
                    eprintln!("fabd: node {host}: first probe answered within {:.1} s of serve", elapsed.as_secs_f64());
                }
            } else if at >= started {
                late.insert(host.as_str());
            }
        }
        let elapsed = started.elapsed();
        if elapsed < deadline || self.deadline_noted.load(Ordering::SeqCst) { return; }
        let missing: Vec<_> = {
            let Ok(guard) = self.store.lock() else { return; };
            // A visited computer is never asked (crate::visit), so no probe of it is missing.
            guard.snapshot().nodes.values().filter(|n| !seen.contains(&n.host) && !self.visited.contains(&n.host)).map(|node| {
                let why = if late.contains(node.host.as_str()) { "first UP arrived after the deadline" }
                    else { node.extra.get("reason").and_then(serde_json::Value::as_str).unwrap_or("no timely UP observation") };
                (node.host.clone(), why.to_owned())
            }).collect()
        };
        self.deadline_noted.store(true, Ordering::SeqCst);
        drop(seen);
        for (host, why) in missing {
            eprintln!("fabd: node {host}: no completed probe by startup deadline (node.first_probe_deadline_s {}; reported at {:.1} s): {why}",
                deadline.as_secs(), elapsed.as_secs_f64());
        }
    }

    fn commit_outcome(store: &Arc<Mutex<Box<dyn FabStore>>>, engine: &Arc<JobEngine>, host: &str, outcome: &ProbeOutcome, quarantine_ms: u64, targets: Option<RustTargetInventory>, local: bool) -> Option<Instant> {
        // A remote probe observes; quarantine stays with the local sensor and the executor's own failures.
        let answered = matches!(outcome, ProbeOutcome::Answered(_) | ProbeOutcome::Measured(_));
        match outcome {
            ProbeOutcome::Skipped if targets.is_none() => return None,
            ProbeOutcome::Skipped | ProbeOutcome::Answered(_) => {},
            ProbeOutcome::Measured(_) => engine.unquarantine_node(host),
            ProbeOutcome::TimedOut { .. } | ProbeOutcome::NoAnswer { .. } | ProbeOutcome::Unreachable { .. } if !local => {},
            ProbeOutcome::TimedOut { .. } | ProbeOutcome::NoAnswer { .. } | ProbeOutcome::Unreachable { .. } => {
                let until = if quarantine_ms > 0 { now_ms().saturating_add(quarantine_ms) } else { u64::MAX };
                engine.quarantine_node(host, until);
            }
        }
        if let Ok(mut guard) = store.lock() {
            let one_job = match outcome { ProbeOutcome::Answered(a) => engine.one_jobs_stall(guard.snapshot(), host, a, now_ms()), _ => None };
            if let Some(node) = guard.snapshot_mut().nodes.get_mut(host) {
                let capabilities_only = matches!(outcome, ProbeOutcome::Skipped);
                let observed_before = (!local).then(|| node.clone());
                let prev_caps = node.extra.get("capabilities").cloned();
                let silence = note_silence(node, outcome, now_ms());
                apply_probe_outcome(node, outcome);
                if let ProbeOutcome::Answered(answer) = outcome {
                    crate::write_rate::device(node, answer.hot_io.as_ref());
                    node.extra.remove(ONE_JOB_STALL_KEY);
                    if let Some((next, fsync_ms)) = one_job {
                        node.extra.insert(ONE_JOB_STALL_KEY.to_owned(), json!({"io_pct": answer.io_pressure_full_pct, "fsync_ms": fsync_ms}));
                        node.io_pressure_full_pct = Some(next);
                    }
                }
                let (mut caps_changed, mut asked) = (false, false);
                if let Some(targets) = targets {
                    let kept = targets.kept;
                    if !kept { asked = note_tools_asked(node, &targets, answered || capabilities_only); }
                    if local {
                        if targets.browsers.is_array() {
                            node.extra.insert(BROWSERS_KEY.to_owned(), targets.browsers.clone());
                        } else {
                            node.extra.remove(BROWSERS_KEY);
                        }
                    }
                    let was_unread = node.extra.remove(CAPABILITIES_UNREAD);
                    let mut unread = was_unread.as_ref().and_then(Value::as_object).cloned().unwrap_or_default();
                    let caps = node.extra.entry("capabilities".to_owned()).or_insert_with(|| json!({}));
                    if !caps.is_object() { *caps = json!({}); }
                    for (kind, reading) in PROBE_CAPABILITIES.into_iter().zip(targets.readings()) {
                        if kept && kind != BROWSER { continue; }
                        if reading.is_null() && caps.get(kind).is_some_and(|had| !had.is_null()) {
                            unread.entry(kind).or_insert_with(|| json!(now_ms()));
                            continue;
                        }
                        unread.remove(kind);
                        if caps.get(kind) != Some(&reading) {
                            caps_changed = true;
                            caps[kind] = reading;
                        }
                    }
                    let unread = (!unread.is_empty()).then_some(Value::Object(unread));
                    caps_changed |= was_unread != unread;
                    if let Some(unread) = unread { node.extra.insert(CAPABILITIES_UNREAD.to_owned(), unread); }
                    if prev_caps.as_ref() != node.extra.get("capabilities") {
                        caps_changed = true;
                    }
                    if capabilities_only && !caps_changed && !asked { return None; }
                }
                // A PSI-only update within the same sampled second is still a new observation.
                if observed_before.as_ref().is_some_and(|before| before == node) {
                    return answered.then(Instant::now);
                }
                let placement_changed = observed_before.as_ref().is_some_and(|before| {
                    unreachable(before) != unreachable(node)
                        || before.cpu_pressure_some_pct != node.cpu_pressure_some_pct
                        || before.io_pressure_full_pct != node.io_pressure_full_pct
                        || before.memory_pressure_full_pct != node.memory_pressure_full_pct
                        || before.stall_source != node.stall_source
                });
                if guard.commit().is_ok() {
                    let published_at = answered.then(Instant::now);
                    if let Some(words) = silence { eprintln!("{words}"); }
                    if local || caps_changed || placement_changed { engine.ring_dispatch(); }
                    return published_at;
                } else if let (Some(before), Some(node)) = (observed_before, guard.snapshot_mut().nodes.get_mut(host)) {
                    // Do not let placement use a pressure reading that was never published.
                    *node = before;
                }
            }
        }
        None
    }
}

impl Drop for NodeProbeRunner {
    fn drop(&mut self) { self.stop(); }
}

#[cfg(test)]
mod failopen_read_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicU64;
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn scratch(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fo-fab-probe-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir tmp");
        dir
    }

    #[test]
    fn proc_sensor_readers_refuse_symlinks_and_accept_regular_files() {
        let dir = scratch("proc");
        let decoy = dir.join("decoy");
        fs::create_dir_all(&decoy).expect("mkdir decoy");

        let decoy_stat = decoy.join("stat");
        fs::write(
            &decoy_stat,
            "cpu  100 0 50 850 0 0 0 0 0 0\ncpu0 50 0 25 425 0 0 0 0 0 0\ncpu1 50 0 25 425 0 0 0 0 0 0\n",
        )
        .expect("write decoy stat");
        let decoy_load = decoy.join("loadavg");
        fs::write(&decoy_load, "1.50 0.75 0.50 1/200 12345\n").expect("write decoy loadavg");
        let decoy_psi = decoy.join("pressure_cpu");
        fs::write(
            &decoy_psi,
            "some avg10=4.25 avg60=2.00 avg300=1.00 total=100\n",
        )
        .expect("write decoy psi");
        let decoy_host = decoy.join("hostname");
        fs::write(&decoy_host, "spoofed-host\n").expect("write decoy hostname");

        // 1. Symlinked /proc sensor leaves must be refused, never followed.
        let link_proc = dir.join("link_proc");
        fs::create_dir_all(link_proc.join("pressure")).expect("mkdir link pressure");
        fs::create_dir_all(link_proc.join("sys/kernel")).expect("mkdir link sys/kernel");
        symlink(decoy_stat, link_proc.join("stat")).expect("symlink stat");
        symlink(decoy_load, link_proc.join("loadavg")).expect("symlink loadavg");
        symlink(decoy_psi, link_proc.join("pressure/cpu")).expect("symlink pressure/cpu");
        symlink(decoy_host, link_proc.join("sys/kernel/hostname")).expect("symlink hostname");

        assert!(
            read_cpu_stat(&link_proc).is_none(),
            "read_cpu_stat must refuse symlinked stat"
        );
        assert!(
            read_loadavg(&link_proc).is_none(),
            "read_loadavg must refuse symlinked loadavg"
        );
        assert!(
            read_cpu_pressure_some_pct(&link_proc).is_none(),
            "read_cpu_pressure_some_pct must refuse symlinked pressure/cpu"
        );
        assert!(
            read_cpu_threads(&link_proc).is_none(),
            "read_cpu_threads must refuse symlinked stat"
        );
        assert!(
            read_system_hostname(&link_proc).is_none(),
            "read_system_hostname must refuse symlinked hostname"
        );

        // 2. Non-regular, dangling-symlink, or non-UTF-8 <proc_root>/stat must fail closed
        // instead of fabricating host available_parallelism.
        let dir_proc = dir.join("dir_proc");
        fs::create_dir_all(dir_proc.join("stat")).expect("mkdir stat dir");
        assert!(
            read_cpu_threads(&dir_proc).is_none(),
            "read_cpu_threads must refuse directory stat"
        );

        let dangling_proc = dir.join("dangling_proc");
        fs::create_dir_all(&dangling_proc).expect("mkdir dangling_proc");
        symlink(dir.join("absent-stat"), dangling_proc.join("stat")).expect("symlink dangling stat");
        assert!(
            read_cpu_threads(&dangling_proc).is_none(),
            "read_cpu_threads must refuse dangling symlink stat"
        );

        let badutf8_proc = dir.join("badutf8_proc");
        fs::create_dir_all(&badutf8_proc).expect("mkdir badutf8_proc");
        fs::write(badutf8_proc.join("stat"), [0xff, 0xfe, b'\n']).expect("write badutf8 stat");
        assert!(
            read_cpu_threads(&badutf8_proc).is_none(),
            "read_cpu_threads must refuse non-UTF-8 stat"
        );

        // 3. Positive controls: regular files read cleanly; absent stat falls back.
        let good_proc = dir.join("good_proc");
        fs::create_dir_all(good_proc.join("pressure")).expect("mkdir good pressure");
        fs::create_dir_all(good_proc.join("sys/kernel")).expect("mkdir good sys/kernel");
        fs::write(
            good_proc.join("stat"),
            "cpu  100 0 50 850 0 0 0 0 0 0\ncpu0 50 0 25 425 0 0 0 0 0 0\ncpu1 50 0 25 425 0 0 0 0 0 0\n",
        )
        .expect("write good stat");
        fs::write(good_proc.join("loadavg"), "1.50 0.75 0.50 1/200 12345\n")
            .expect("write good loadavg");
        fs::write(
            good_proc.join("pressure/cpu"),
            "some avg10=4.25 avg60=2.00 avg300=1.00 total=100\n",
        )
        .expect("write good psi");
        fs::write(good_proc.join("sys/kernel/hostname"), "real-host\n")
            .expect("write good hostname");

        assert_eq!(
            read_cpu_stat(&good_proc),
            Some(CpuStatSample {
                idle: 850,
                total: 1000,
            })
        );
        let (l1, l5) = read_loadavg(&good_proc).expect("regular loadavg");
        assert!((l1 - 1.5).abs() < 1e-6 && (l5 - 0.75).abs() < 1e-6);
        let psi = read_cpu_pressure_some_pct(&good_proc).expect("regular pressure/cpu");
        assert!((psi - 4.25).abs() < 1e-6);
        assert_eq!(read_cpu_threads(&good_proc), Some(2));
        assert_eq!(
            read_system_hostname(&good_proc).as_deref(),
            Some("real-host")
        );

        let missing_proc = dir.join("missing_proc");
        fs::create_dir_all(&missing_proc).expect("mkdir missing_proc");
        assert!(
            read_cpu_threads(&missing_proc).is_some(),
            "absent stat should fall back to available_parallelism"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cgroup_weight_and_self_cgroup_refuse_symlinks() {
        let dir = scratch("cgroup");

        // 1. Symlinked <proc_root>/self/cgroup leaf must be refused, never followed.
        let decoy_cgroup = dir.join("decoy-cgroup");
        fs::write(&decoy_cgroup, "0::/user.slice/user-1000.slice/fab.slice\n")
            .expect("write decoy cgroup");
        let proc_link = dir.join("proc_link");
        fs::create_dir_all(proc_link.join("self")).expect("mkdir proc_link/self");
        symlink(decoy_cgroup, proc_link.join("self/cgroup")).expect("symlink self/cgroup");

        let cg_root = dir.join("cg_root");
        fs::create_dir_all(cg_root.join("user.slice/user-1000.slice/fab.slice"))
            .expect("mkdir cg_root");
        fs::write(cg_root.join("user.slice/user-1000.slice/cpu.weight"), "200\n")
            .expect("write cg_root weight");

        let link_paths = SensorPaths {
            proc_root: proc_link,
            cgroup_root: cg_root.clone(),
            local_cgroup_root: None,
        };
        assert!(
            detect_self_cgroup_path(&link_paths).is_none(),
            "detect_self_cgroup_path must refuse symlinked self/cgroup"
        );
        assert_eq!(
            read_cgroup_weight(&link_paths).status,
            CgroupWeightStatus::Unknown,
            "read_cgroup_weight must not follow symlinked self/cgroup"
        );

        // 2. Symlinked fab cpu.weight must be refused (Unknown, fab_weight=None).
        let decoy_weight = dir.join("decoy-weight");
        fs::write(&decoy_weight, "200\n").expect("write decoy weight");
        let cg_fab_link = dir.join("cg_fab_link");
        let fab_link_leaf = cg_fab_link.join("user.slice/user-1000.slice/fab.slice");
        fs::create_dir_all(&fab_link_leaf).expect("mkdir cg_fab_link");
        symlink(
            decoy_weight,
            cg_fab_link.join("user.slice/user-1000.slice/cpu.weight"),
        )
        .expect("symlink fab cpu.weight");

        let fab_link_paths = SensorPaths {
            proc_root: dir.join("no-proc"),
            cgroup_root: cg_fab_link,
            local_cgroup_root: Some(fab_link_leaf),
        };
        let fab_reading = read_cgroup_weight(&fab_link_paths);
        assert_eq!(
            fab_reading.status,
            CgroupWeightStatus::Unknown,
            "symlinked fab cpu.weight must yield Unknown"
        );
        assert!(fab_reading.fab_weight.is_none());

        // 3. Symlinked sibling user-*.slice dir and symlinked sibling cpu.weight must be ignored.
        let cg_sib = dir.join("cg_sib");
        let sib_fab_leaf = cg_sib.join("user.slice/user-1000.slice/fab.slice");
        fs::create_dir_all(&sib_fab_leaf).expect("mkdir sib fab");
        fs::create_dir_all(cg_sib.join("user.slice/user-1001.slice")).expect("mkdir sib 1001");
        fs::create_dir_all(cg_sib.join("user.slice/user-1002.slice")).expect("mkdir sib 1002");
        fs::write(cg_sib.join("user.slice/user-1000.slice/cpu.weight"), "200\n")
            .expect("write fab weight");
        fs::write(cg_sib.join("user.slice/user-1001.slice/cpu.weight"), "100\n")
            .expect("write legit sibling weight");

        let decoy_high = dir.join("decoy-high-weight");
        fs::write(&decoy_high, "900\n").expect("write decoy high weight");
        symlink(
            decoy_high,
            cg_sib.join("user.slice/user-1002.slice/cpu.weight"),
        )
        .expect("symlink sibling cpu.weight");

        let ext_slice = dir.join("ext-slice");
        fs::create_dir_all(&ext_slice).expect("mkdir ext-slice");
        fs::write(ext_slice.join("cpu.weight"), "950\n").expect("write ext weight");
        symlink(ext_slice, cg_sib.join("user.slice/user-1003.slice"))
            .expect("symlink sibling slice dir");

        let sib_paths = SensorPaths {
            proc_root: dir.join("no-proc"),
            cgroup_root: cg_sib,
            local_cgroup_root: Some(sib_fab_leaf),
        };
        let sib_reading = read_cgroup_weight(&sib_paths);
        assert_eq!(
            sib_reading.status,
            CgroupWeightStatus::Ok,
            "symlinked sibling slice or weight must not trigger drift"
        );
        assert_eq!(sib_reading.fab_weight, Some(200));
        assert_eq!(
            sib_reading.max_sibling_slice.as_deref(),
            Some("user-1001.slice")
        );
        assert_eq!(sib_reading.max_sibling_weight, Some(100));
        assert!(!sib_reading.siblings.contains_key("user-1002.slice"));
        assert!(!sib_reading.siblings.contains_key("user-1003.slice"));

        // 4. Positive control: intermediate symlink proc/self -> 4242 with regular 4242/cgroup
        // works just like Linux /proc/self/cgroup.
        let proc_good = dir.join("proc_good");
        fs::create_dir_all(proc_good.join("4242")).expect("mkdir proc_good/4242");
        fs::write(
            proc_good.join("4242/cgroup"),
            "0::/user.slice/user-1000.slice/fab.slice\n",
        )
        .expect("write regular cgroup");
        symlink("4242", proc_good.join("self")).expect("symlink self -> 4242");

        let expected_cg = cg_root.join("user.slice/user-1000.slice/fab.slice");
        let good_paths = SensorPaths {
            proc_root: proc_good,
            cgroup_root: cg_root,
            local_cgroup_root: None,
        };
        assert_eq!(detect_self_cgroup_path(&good_paths), Some(expected_cg));
        let ok_reading = read_cgroup_weight(&good_paths);
        assert_eq!(ok_reading.status, CgroupWeightStatus::Ok);
        assert_eq!(ok_reading.fab_weight, Some(200));

        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod remote_probe_tests {
    use super::*;

    /// A store in memory whose commits always land.
    struct MemStore(crate::store::StoreSnapshot);
    impl FabStore for MemStore {
        fn writer_epoch(&self) -> u64 { 1 }
        fn writer_instance(&self) -> &str { "probe-test" }
        fn snapshot(&self) -> &crate::store::StoreSnapshot { &self.0 }
        fn snapshot_mut(&mut self) -> &mut crate::store::StoreSnapshot { &mut self.0 }
        fn commit(&mut self) -> Result<(), FabError> { Ok(()) }
        fn append_audit(&mut self, _: &str, _: &str, _: &str) -> Result<crate::store::AuditEntry, FabError> { unreachable!() }
        fn verify_audit_chain(&self) -> Result<u64, FabError> { unreachable!() }
    }

    fn ssh_ok(stdout: &str) -> SshOutput {
        SshOutput { rc: 0, stdout: stdout.to_owned(), stderr: String::new(), via_watch: false }
    }

    #[test]
    fn hot_io_parsers_take_no_missing_or_ambiguous_sample() {
        let sample = |tags: &str| {
            let out = ssh_ok(&format!("boot-a\n0 0 0 1/1 1\nhot_disk_kb 10 2\n{tags}\n"));
            let ProbeOutcome::Answered(a) = remote_outcome(Some(&Ok(out)), 1, 1000, 0.0) else { panic!() };
            assert_eq!(a.hot_disk_bytes, Some((10240, 2048)));
            a.hot_io
        };
        let zero = "hot_io 8:0 1230";
        assert_eq!(sample(zero), Some(crate::write_rate::DeviceSample {
            device: "8:0".into(), boot: "boot-a".into(), time_ms: 1230,
        }));
        assert_eq!(sample(&format!("{zero}\n{zero}")), None);
        assert_eq!(sample(&format!("rust_target installed\n{zero}")), None);
        for bad in ["", "hot_io -", "hot_io 8:0", "hot_io 8:0 1 extra", "hot_io 8:0 18446744073709551616", "hot_io sda 1", "hot_io 8:0 -1"] {
            assert_eq!(sample(bad), None, "{bad}");
        }
        let row = "write_io 8:0 boot-a 1230 0";
        assert_eq!(attempt_write_io(&format!("OBS 0 7 - - - -\n{row}\n")), Some(crate::write_rate::AttemptSample {
            device: "8:0".into(), boot: "boot-a".into(), time_ms: 1230, bytes: 0,
        }));
        assert_eq!(attempt_write_io(&format!("{row}\n{row}")), None);
        for bad in ["OBS 0 7 - - - -", "write_io 8:0 boot-a 1230", "write_io 8:0 boot-a 1230 -",
                    "write_io 8:0 - 1230 0", "write_io 8:0 boot-a 1230 0 extra", "write_io 8:x boot-a 1230 0"] {
            assert_eq!(attempt_write_io(bad), None, "{bad}");
        }
    }

    #[test]
    fn remote_outcome_parses_boot_load_and_mem_avail_kb() {
        let with_mem = Ok(ssh_ok("boot-build-b\n2.35 1.80 1.20 2/300 42\nmem_avail_kb 67108864\n"));
        match remote_outcome(Some(&with_mem), 12, 5000, 0.0) {
            ProbeOutcome::Answered(ans) => {
                assert_eq!(ans.boot_id, "boot-build-b");
                assert_eq!(ans.load_1m, Some(2.35));
                assert_eq!(ans.mem_avail_bytes, Some(67_108_864u64 * 1024));
            }
            other => panic!("expected Answered, got {other:?}"),
        }

        // Legacy 2-line probe output (no mem_avail_kb) stays valid with mem_avail_bytes = None.
        let legacy = Ok(ssh_ok("boot-legacy\n0.50 0.40 0.30 1/100 1\n"));
        match remote_outcome(Some(&legacy), 10, 5000, 0.0) {
            ProbeOutcome::Answered(ans) => {
                assert_eq!(ans.boot_id, "boot-legacy");
                assert_eq!(ans.load_1m, Some(0.5));
                assert_eq!(ans.mem_avail_bytes, None);
            }
            other => panic!("expected Answered, got {other:?}"),
        }

        // Zero or malformed mem_avail_kb and non-finite load are ignored cleanly.
        let bad = Ok(ssh_ok("boot-bad\nNaN 0.0 0.0 1/1 1\nmem_avail_kb 0\n"));
        match remote_outcome(Some(&bad), 10, 5000, 0.0) {
            ProbeOutcome::Answered(ans) => {
                assert_eq!(ans.load_1m, None);
                assert_eq!(ans.mem_avail_bytes, None);
            }
            other => panic!("expected Answered, got {other:?}"),
        }
    }

    #[test]
    fn remote_stall_psi_reads_fab_slices_first_then_node_wide() {
        let lines = |s: &'static str| s.lines().collect::<Vec<&str>>();
        let both = lines("io_psi_full_avg60 1.00\nmem_psi_full_avg60 2.00\nfab_io_psi_full_avg60 93.79 0.00\nfab_mem_psi_full_avg60 0.00 -\n");
        assert_eq!(remote_stall_psi(&both, 0.0), (Some(93.79), Some(0.0), Some("fab".to_owned())), "the highest fab slice; '-' unread");
        let unread = lines("io_psi_full_avg60 30.00\nmem_psi_full_avg60 -\nfab_io_psi_full_avg60 -\nfab_mem_psi_full_avg60 -\n");
        assert_eq!(remote_stall_psi(&unread, 0.0), (Some(30.0), None, Some("node".to_owned())), "no fab figure read: node-wide");
        assert_eq!(remote_stall_psi(&lines("boot\n"), 0.0), (None, None, None), "an older probe says no source");
        let bad = lines("io_psi_full_avg60 7\nio_psi_full_avg60 8\nmem_psi_full_avg60 nan\nfab_io_psi_full_avg60 3 x\n");
        assert_eq!(remote_stall_psi(&bad, 0.0), (None, None, None), "duplicate, non-finite and malformed figures are unknown");
    }

    #[test]
    fn remote_outcome_reads_stall_psi_and_a_rust_target_record_after_it() {
        let reply = ssh_ok("boot-build-io\n91.0 80.0 60.0 9/900 1\nmem_avail_kb 1024\ncpu_psi_some_avg10 2.50\nio_psi_full_avg60 89.50\nmem_psi_full_avg60 0.00\nfab_io_psi_full_avg60 93.79 0.00\nfab_mem_psi_full_avg60 0.00 0.00\nrust_target installed\nx86_64-unknown-linux-gnu\nrust_target end\n");
        match remote_outcome(Some(&Ok(reply.clone())), 10, 5000, 0.0) {
            ProbeOutcome::Answered(ans) => {
                assert_eq!((ans.load_1m, ans.mem_avail_bytes, ans.cpu_pressure_some_pct), (Some(91.0), Some(1024 * 1024), Some(2.5)));
                assert_eq!((ans.io_pressure_full_pct, ans.memory_pressure_full_pct, ans.stall_source.as_deref()), (Some(93.79), Some(0.0), Some("fab")));
            }
            other => panic!("expected Answered, got {other:?}"),
        }
        assert_eq!(remote_target_inventory(&reply).default_targets, json!(["x86_64-unknown-linux-gnu"]));
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "build-io", "total_cores": 48, "status": "online",
            "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        apply_probe_outcome(&mut node, &remote_outcome(Some(&Ok(reply)), 10, 5000, 0.0));
        assert_eq!((node.io_pressure_full_pct, node.stall_source.as_deref()), (Some(93.79), Some("fab")));
        assert_eq!(node.measured_at_ms, None, "a remote answer is no measured idle reading");
        apply_probe_outcome(&mut node, &ProbeOutcome::Unreachable { reason: "ssh refused".into() });
        assert_eq!((node.io_pressure_full_pct, node.memory_pressure_full_pct, node.stall_source.as_deref()), (None, None, None),
            "a node that did not answer keeps no stall reading");
    }

    #[test]
    fn a_pressure_only_probe_persists_and_rolls_back_on_commit_failure() {
        use crate::store::{AuditEntry, StoreSnapshot};
        struct ProbeStore { snapshot: StoreSnapshot, writes: Arc<Mutex<(u32, bool)>> }
        impl FabStore for ProbeStore {
            fn writer_epoch(&self) -> u64 { 1 }
            fn writer_instance(&self) -> &str { "probe-test" }
            fn snapshot(&self) -> &StoreSnapshot { &self.snapshot }
            fn snapshot_mut(&mut self) -> &mut StoreSnapshot { &mut self.snapshot }
            fn commit(&mut self) -> Result<(), FabError> {
                let mut writes = self.writes.lock().unwrap();
                writes.0 += 1;
                if writes.1 { Err(FabError::internal("fixture refused write")) } else { Ok(()) }
            }
            fn append_audit(&mut self, _: &str, _: &str, _: &str) -> Result<AuditEntry, FabError> { unreachable!() }
            fn verify_audit_chain(&self) -> Result<u64, FabError> { unreachable!() }
        }
        let writes = Arc::new(Mutex::new((0, false)));
        let mut snapshot = StoreSnapshot::new("probe-test", 1, "probe-test".into());
        snapshot.nodes.insert("worker".into(), serde_json::from_value(json!({
            "host": "worker", "total_cores": 4, "status": "online", "labels": {},
            "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap());
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(ProbeStore { snapshot, writes: writes.clone() })));
        let engine = Arc::new(JobEngine::new(FabConfig::default(), store.clone(), Arc::new(
            crate::engine::LocalProcessExecutor::new(std::env::temp_dir(), 1),
        )));
        let publish = |io| NodeProbeRunner::commit_outcome(&store, &engine, "worker", &ProbeOutcome::Answered(RemoteAnswer {
            boot_id: "boot-worker".into(), at_ms: 1500, io_pressure_full_pct: Some(io), stall_source: Some("fab".into()),
            ..RemoteAnswer::default()
        }), 0, None, false);
        assert!(publish(1.0).is_some());
        assert!(publish(80.0).is_some());
        assert_eq!(writes.lock().unwrap().0, 2, "a pressure-only update in the same second must commit");
        assert!(publish(80.0).is_some());
        assert_eq!(writes.lock().unwrap().0, 2, "an identical reading still avoids an extra write");
        writes.lock().unwrap().1 = true;
        assert!(publish(0.0).is_none(), "a failed commit cannot publish a new pressure reading");
        assert_eq!(store.lock().unwrap().snapshot().nodes["worker"].io_pressure_full_pct, Some(80.0));
    }

    // danger: reached-people: jobs wait beside an idle node, or writers pile onto a disk that already answers slowly
    #[test]
    fn one_jobs_disk_stall_holds_nobody_back_while_small_writes_are_quick() {
        let dir = std::env::temp_dir().join(format!("fab-one-stall-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sync.json");
        let judged = |samples: Value, ago_s: u64, attempts: &str, set: Value| {
            fs::write(&file, json!({"worker:/hot disk": {"samples": samples, "at": now_ms() / 1000 - ago_s}}).to_string()).unwrap();
            let mut snap = crate::store::StoreSnapshot::new("one-stall-test", 1, "one-stall-test".into());
            snap.nodes.insert("worker".into(), serde_json::from_value(json!({
                "host": "worker", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 1000,
                "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
            })).unwrap());
            let mut cfg = FabConfig::for_dir(dir.join("state"));
            cfg.extra.insert(crate::engine::OVERFLOW_HEALTH_FILE.to_owned(), json!(file));
            cfg.extra.extend(set.as_object().unwrap().clone());
            let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore(snap))));
            let engine = Arc::new(JobEngine::new(cfg, store.clone(), Arc::new(crate::engine::LocalProcessExecutor::new(dir.join("results"), 1))));
            let reply = ssh_ok(&format!("boot-w\n8.0 8.0 8.0 9/900 1\nhot_disk_kb 1000 400 /hot disk\nio_psi_full_avg60 27.00\nmem_psi_full_avg60 0.00\nfab_io_psi_full_avg60 24.40\nfab_att_io_psi_full_avg60{attempts}\nfab_mem_psi_full_avg60 0.00\n"));
            let outcome = remote_outcome(Some(&Ok(reply)), 10, 5000, 0.0);
            NodeProbeRunner::commit_outcome(&store, &engine, "worker", &outcome, 0, None, false);
            let node = store.lock().unwrap().snapshot().nodes["worker"].clone();
            assert_eq!(node.extra.contains_key(ONE_JOB_STALL_KEY), node.io_pressure_full_pct != Some(24.4));
            (node.io_pressure_full_pct, crate::engine::node_stalls(&node, 20.0, 20.0).is_empty())
        };
        let (quick, one, on) = (json!([90.0, 15.9, 4.7, 21.5]), " 41.20 2.10 0.00 0.00", json!({}));
        assert_eq!(judged(quick.clone(), 60, one, on.clone()), (Some(2.1), true), "one writer among four");
        assert_eq!(judged(quick.clone(), 60, " 41.20", on.clone()), (Some(0.0), true), "the only job there");
        let held = (Some(24.4), false);
        assert_eq!(judged(quick.clone(), 60, " 41.20 38.00 0.00", on.clone()), held, "two of three stall");
        assert_eq!(judged(json!([4.0, 87.5, 367.2, 4.7, 574.6]), 60, one, on.clone()), held, "its small writes wait");
        assert_eq!(judged(quick.clone(), 3600, one, on.clone()), held, "a stale reading");
        assert_eq!(judged(quick.clone(), 60, " 41.20 -", on.clone()), held, "an attempt unread");
        assert_eq!(judged(quick.clone(), 60, "", on.clone()), held, "no attempt named");
        assert_eq!(judged(quick, 60, one, json!({"placement.overflow_health_file": ""})), held, "no readings file");
        let _ = fs::remove_dir_all(&dir);
    }

    /// PROBE_SH run by bash over a fixture tree: the fab slice of this login's uid and the system one, "0" when the
    /// slice is not there, "-" without a cgroup v2 tree; a bounded answer in the same shell.
    #[test]
    fn probe_sh_reads_the_logins_fab_slice_stall_psi() {
        let dir = std::env::temp_dir().join(format!("fleetd-probe-sh-{}-{}", std::process::id(), now_ms()));
        let (pp, cg) = (dir.join("pressure"), dir.join("cg"));
        let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
        let slice = cg.join(format!("user.slice/user-{0}.slice/user@{0}.service/fab.slice", uid.trim()));
        fs::create_dir_all(&pp).unwrap();
        fs::create_dir_all(&slice).unwrap();
        fs::create_dir_all(cg.join("fab.slice")).unwrap();
        let psi = |some: &str, full: &str| format!("some avg10={some} avg60={some} avg300=0.00 total=1\nfull avg10={full} avg60={full} avg300=0.00 total=1\n");
        fs::write(pp.join("cpu"), psi("2.50", "0.00")).unwrap();
        fs::write(pp.join("io"), psi("90.00", "89.50")).unwrap();
        fs::write(pp.join("memory"), psi("0.00", "0.00")).unwrap();
        fs::write(cg.join("cgroup.controllers"), "cpu io memory\n").unwrap();
        fs::write(slice.join("io.pressure"), psi("94.00", "93.79")).unwrap();
        fs::write(slice.join("memory.pressure"), psi("0.00", "0.00")).unwrap();
        fs::write(cg.join("fab.slice/io.pressure"), psi("0.00", "0.00")).unwrap();
        let run = |cs: &str| {
            let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS={cs}\n{}", crate::node_runner::PROBE_SH))
                .env("FABD_PRESSURE_ROOT", &pp).env("FABD_CGROUP_ROOT", &cg).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let out = run("fab.slice");
        let tags: Vec<&str> = out.lines().skip(2).collect();
        assert!(out.len() < 1024, "a bounded answer: {} bytes", out.len());
        for want in ["cpu_psi_some_avg10 2.50", "io_psi_full_avg60 89.50", "mem_psi_full_avg60 0.00", "fab_io_psi_full_avg60 93.79 0.00", "fab_mem_psi_full_avg60 0.00 -"] {
            assert!(tags.contains(&want), "{want:?} in {out}");
        }
        assert_eq!(remote_stall_psi(&tags, 0.0), (Some(93.79), Some(0.0), Some("fab".to_owned())));
        let nested = slice.join("fab-build.slice/fab-build-heavy.slice");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("io.pressure"), psi("84.00", "83.79")).unwrap();
        let nested_out = run("fab-build-heavy.slice");
        let tags: Vec<&str> = nested_out.lines().skip(2).collect();
        assert_eq!(remote_stall_psi(&tags, 0.0), (Some(83.79), None, Some("fab".to_owned())), "the shipped host bar is off: the slice decides");
        let bar25 = 25.0;
        assert_eq!(remote_stall_psi(&tags, bar25), (Some(89.5), None, Some("host".to_owned())), "the host's 89.5 is past a bar of 25 and above the slice");
        let invalid = run("../fab.slice");
        let tags: Vec<&str> = invalid.lines().skip(2).collect();
        assert_eq!(remote_stall_psi(&tags, 0.0), (Some(89.5), Some(0.0), Some("node".to_owned())));
        // No slice of that name: no fab job runs there to stall, 0; no cgroup v2 tree: unknown, node-wide.
        assert!(run("gone.slice").lines().any(|l| l == "fab_io_psi_full_avg60 0"), "an absent slice reads 0");
        fs::remove_file(cg.join("cgroup.controllers")).unwrap();
        let no_tree = run("fab.slice");
        let tags: Vec<&str> = no_tree.lines().skip(2).collect();
        assert!(tags.contains(&"fab_io_psi_full_avg60 -"), "{no_tree}");
        assert_eq!(remote_stall_psi(&tags, 0.0), (Some(89.5), Some(0.0), Some("node".to_owned())));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A node whose init makes no slices (no user.slice) or whose login has no user@$UID.service runs fab's jobs
    /// outside fab.slice. Fabricating fab_*_psi_full_avg60 0 there masks host-wide I/O and memory stalls and fails
    /// placement open; reporting unknown ("-") falls back to node-wide /proc/pressure.
    #[test]
    fn probe_sh_sliceless_or_unmanaged_login_falls_back_to_node_stall_psi() {
        let dir = std::env::temp_dir().join(format!("fleetd-probe-sliceless-psi-{}-{}", std::process::id(), now_ms()));
        let (pp, cg) = (dir.join("pressure"), dir.join("cg"));
        let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
        let user_mgr = cg.join(format!("user.slice/user-{0}.slice/user@{0}.service", uid.trim()));
        fs::create_dir_all(&pp).unwrap();
        fs::create_dir_all(&user_mgr).unwrap();
        let psi = |some: &str, full: &str| format!("some avg10={some} avg60={some} avg300=0.00 total=1\nfull avg10={full} avg60={full} avg300=0.00 total=1\n");
        fs::write(pp.join("cpu"), psi("2.50", "0.00")).unwrap();
        fs::write(pp.join("io"), psi("90.00", "89.50")).unwrap();
        fs::write(pp.join("memory"), psi("45.00", "42.00")).unwrap();
        fs::write(cg.join("cgroup.controllers"), "cpu io memory\n").unwrap();
        let run = || {
            let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\n{}", crate::node_runner::PROBE_SH))
                .env("FABD_PRESSURE_ROOT", &pp).env("FABD_CGROUP_ROOT", &cg).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        // Idle systemd login with user@$UID.service present, no fab.slice yet: fab ran nothing since boot -> 0.
        let idle = run();
        let tags: Vec<&str> = idle.lines().skip(2).collect();
        assert!(tags.contains(&"fab_io_psi_full_avg60 0"), "{idle}");
        assert!(tags.contains(&"fab_mem_psi_full_avg60 0"), "{idle}");
        assert_eq!(remote_stall_psi(&tags, 0.0), (Some(0.0), Some(0.0), Some("fab".to_owned())));
        // Systemd host whose login has no user@$UID.service (even if a system fab.slice exists): jobs run outside fab.slice -> unknown -> node-wide.
        fs::remove_dir_all(&user_mgr).unwrap();
        fs::create_dir_all(cg.join("fab.slice")).unwrap();
        fs::write(cg.join("fab.slice/io.pressure"), psi("0.00", "0.00")).unwrap();
        fs::write(cg.join("fab.slice/memory.pressure"), psi("0.00", "0.00")).unwrap();
        let unmanaged = run();
        let tags: Vec<&str> = unmanaged.lines().skip(2).collect();
        assert!(tags.contains(&"fab_io_psi_full_avg60 -"), "{unmanaged}");
        assert!(tags.contains(&"fab_mem_psi_full_avg60 -"), "{unmanaged}");
        assert_eq!(remote_stall_psi(&tags, 0.0), (Some(89.5), Some(42.0), Some("node".to_owned())));
        // Sliceless init (no user.slice, no fab.slice): unknown -> node-wide stall PSI, never false 0.
        fs::remove_dir_all(cg.join("user.slice")).unwrap();
        fs::remove_dir_all(cg.join("fab.slice")).unwrap();
        let sliceless = run();
        let tags: Vec<&str> = sliceless.lines().skip(2).collect();
        assert!(tags.contains(&"fab_io_psi_full_avg60 -"), "{sliceless}");
        assert!(tags.contains(&"fab_mem_psi_full_avg60 -"), "{sliceless}");
        assert_eq!(remote_stall_psi(&tags, 0.0), (Some(89.5), Some(42.0), Some("node".to_owned())));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Wave 3: one attempt at 53 % memory full stall, with no cgroup limit, raised fab's slice to 38 %, past
    /// placement.admit_io_pressure_max_pct 10, and fenced the whole node for 46 min while the host had 77 GB free.
    /// PROBE_SH now reads each fab-att scope's own figure beside its slice's, and the slice is judged without the
    /// attempt stalling alone: calm siblings and a calm host admit; real host-wide pressure, or every attempt stalling,
    /// still refuses.
    #[test]
    fn an_attempt_stalling_alone_does_not_fence_its_node() {
        let dir = std::env::temp_dir().join(format!("fleetd-probe-att-{}-{}", std::process::id(), now_ms()));
        let (pp, cg) = (dir.join("pressure"), dir.join("cg"));
        let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
        let slice = cg.join(format!("user.slice/user-{0}.slice/user@{0}.service/fab.slice", uid.trim()));
        let psi = |full: &str| format!("some avg10={full} avg60={full} avg300=0.00 total=1\nfull avg10={full} avg60={full} avg300=0.00 total=1\n");
        fs::create_dir_all(&pp).unwrap();
        fs::create_dir_all(&cg).unwrap();
        fs::write(cg.join("cgroup.controllers"), "cpu io memory\n").unwrap();
        fs::write(pp.join("cpu"), psi("0.00")).unwrap();
        fs::write(pp.join("io"), psi("0.20")).unwrap();
        fs::write(pp.join("memory"), psi("0.40")).unwrap();
        for (scope, mem) in [("", "38.00"), ("fab-att_stall.scope", "53.00"), ("fab-att_calm1.scope", "0.00"), ("fab-att_calm2.scope", "0.10")] {
            let d = slice.join(scope);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("io.pressure"), psi("0.00")).unwrap();
            fs::write(d.join("memory.pressure"), psi(mem)).unwrap();
        }
        let run = || {
            let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\n{}", crate::node_runner::PROBE_SH))
                .env("FABD_PRESSURE_ROOT", &pp).env("FABD_CGROUP_ROOT", &cg).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let bar = crate::FabConfig::default().admit_io_pressure_max_pct.max(10.0);
        let out = run();
        let tags: Vec<&str> = out.lines().skip(2).collect();
        assert!(tags.contains(&"fab_mem_psi_full_avg60 38.00"), "{out}");
        let atts = tags.iter().find(|l| l.starts_with("fab_att_mem_psi_full_avg60 ")).unwrap_or_else(|| panic!("{out}"));
        let mut got: Vec<&str> = atts.split_whitespace().skip(1).collect();
        got.sort_unstable();
        assert_eq!(got, ["0.00", "0.10", "53.00"], "{out}");
        let (_, mem, source) = remote_stall_psi(&tags, 0.0);
        assert_eq!((mem, source.as_deref()), (Some(0.4), Some("fab")), "the stalling attempt is excluded: the host's 0.40 over the calm siblings");
        assert!(mem.unwrap() <= bar, "a new job is admitted at bar {bar}");
        assert_eq!(read_stall_psi(&SensorPaths { proc_root: dir.clone(), local_cgroup_root: Some(slice.clone()), ..SensorPaths::default() }, 0.0).1,
            Some(0.4), "the local reading keeps the same rule");
        // Real host-wide pressure still refuses: the slice's 38 stands (never more than the slice read).
        fs::write(pp.join("memory"), psi("40.00")).unwrap();
        let out = run();
        let tags: Vec<&str> = out.lines().skip(2).collect();
        assert_eq!(remote_stall_psi(&tags, 0.0).1, Some(38.0), "{out}");
        // Every attempt stalling (a node-wide collapse in fab's slice): no sibling reads calm, the slice's figure stands.
        fs::write(pp.join("memory"), psi("0.40")).unwrap();
        for s in ["fab-att_calm1.scope", "fab-att_calm2.scope"] { fs::write(slice.join(s).join("memory.pressure"), psi("41.00")).unwrap(); }
        let out = run();
        let tags: Vec<&str> = out.lines().skip(2).collect();
        assert_eq!(remote_stall_psi(&tags, 0.0).1, Some(38.0), "{out}");
        // An older probe with no attempt lines reads the slice as before.
        let old: Vec<&str> = tags.iter().copied().filter(|l| !l.starts_with("fab_att_")).collect();
        assert_eq!(remote_stall_psi(&old, 0.0).1, Some(38.0));
        let _ = fs::remove_dir_all(&dir);
    }

    /// So the host's I/O counted only past placement.host_io_pressure_max_pct (25).
    #[test]
    fn a_host_io_stall_past_its_own_bar_counts_and_one_under_it_does_not() {
        let lines = |s: &'static str| s.lines().collect::<Vec<&str>>();
        assert_eq!(crate::FabConfig::default().host_io_pressure_max_pct, 0.0);
        let bar25 = 25.0;
        let stalled = lines("io_psi_full_avg60 27.00\nmem_psi_full_avg60 0.00\nfab_io_psi_full_avg60 3.00\nfab_mem_psi_full_avg60 0.00\n");
        assert_eq!(remote_stall_psi(&stalled, bar25), (Some(27.0), Some(0.0), Some("host".to_owned())), "host 27 past a bar of 25: stalled");
        let busy = lines("io_psi_full_avg60 15.00\nmem_psi_full_avg60 0.00\nfab_io_psi_full_avg60 3.00\nfab_mem_psi_full_avg60 0.00\n");
        assert_eq!(remote_stall_psi(&busy, bar25), (Some(3.0), Some(0.0), Some("fab".to_owned())), "host 15 under its bar: the slice's calm 3");
        assert_eq!(remote_stall_psi(&stalled, 0.0), (Some(3.0), Some(0.0), Some("fab".to_owned())), "the shipped bar 0: off, slice reading");
        // An attempt stalling alone is still excluded; the host bar never touches memory.
        let alone = lines("io_psi_full_avg60 0.40\nmem_psi_full_avg60 0.40\nfab_io_psi_full_avg60 0.00\nfab_mem_psi_full_avg60 38.00\nfab_att_mem_psi_full_avg60 53.00 0.00\n");
        assert_eq!(remote_stall_psi(&alone, 0.0).1, Some(0.4));
    }

    #[test]
    fn a_readable_fab_slice_decides_the_stall_not_a_host_stalled_on_a_disk_fab_never_touches() {
        let dir = std::env::temp_dir().join(format!("fleetd-probe-coldisk-{}-{}", std::process::id(), now_ms()));
        let (pp, cg) = (dir.join("pressure"), dir.join("cg"));
        let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
        let slice = cg.join(format!("user.slice/user-{0}.slice/user@{0}.service/fab.slice", uid.trim()));
        fs::create_dir_all(&pp).unwrap();
        fs::create_dir_all(&slice).unwrap();
        let psi = |some: &str, full: &str| format!("some avg10={some} avg60={some} avg300=0.00 total=1\nfull avg10={full} avg60={full} avg300=0.00 total=1\n");
        fs::write(pp.join("cpu"), psi("1.00", "0.00")).unwrap();
        fs::write(pp.join("io"), psi("88.00", "64.00")).unwrap();
        fs::write(pp.join("memory"), psi("0.00", "0.00")).unwrap();
        fs::write(cg.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(slice.join("memory.pressure"), psi("0.00", "0.00")).unwrap();
        let run = || {
            let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\n{}", crate::node_runner::PROBE_SH))
                .env("FABD_PRESSURE_ROOT", &pp).env("FABD_CGROUP_ROOT", &cg).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let shipped = crate::FabConfig::default().host_io_pressure_max_pct;
        // (a) the host at 64 from a disk fab never touches, fab's slice calm at 2.49: the slice's figure.
        fs::write(slice.join("io.pressure"), psi("2.62", "2.49")).unwrap();
        let out = run();
        let tags: Vec<&str> = out.lines().skip(2).collect();
        assert!(tags.contains(&"io_psi_full_avg60 64.00"), "{out}");
        assert_eq!(remote_stall_psi(&tags, shipped), (Some(2.49), Some(0.0), Some("fab".to_owned())), "{out}");
        // (b) fab's own slice stalled at 47: still stalled, by its own figure.
        fs::write(slice.join("io.pressure"), psi("48.00", "47.00")).unwrap();
        let out = run();
        let tags: Vec<&str> = out.lines().skip(2).collect();
        assert_eq!(remote_stall_psi(&tags, shipped), (Some(47.0), Some(0.0), Some("fab".to_owned())), "{out}");
        // (c) slice memory alone cannot stand in for missing slice I/O.
        fs::remove_file(slice.join("io.pressure")).unwrap();
        fs::write(slice.join("memory.pressure"), psi("3.00", "3.00")).unwrap();
        let out = run();
        let tags: Vec<&str> = out.lines().skip(2).collect();
        assert!(tags.contains(&"fab_io_psi_full_avg60 -"), "{out}");
        let paths = SensorPaths { proc_root: dir.clone(), local_cgroup_root: Some(slice.clone()), ..SensorPaths::default() };
        let fallback = (Some(64.0), Some(3.0), Some("node".to_owned()));
        assert_eq!(remote_stall_psi(&tags, shipped), fallback, "{out}");
        assert_eq!(read_stall_psi(&paths, shipped), fallback);
        let bar25 = 25.0;
        assert_eq!(remote_stall_psi(&tags, bar25), (Some(64.0), Some(3.0), Some("host".to_owned())));
        // (d) no slice figure readable (no cgroup v2 tree): node-wide, as before.
        fs::remove_file(cg.join("cgroup.controllers")).unwrap();
        let out = run();
        let tags: Vec<&str> = out.lines().skip(2).collect();
        assert!(tags.contains(&"fab_io_psi_full_avg60 -"), "{out}");
        assert_eq!(remote_stall_psi(&tags, shipped), (Some(64.0), Some(0.0), Some("node".to_owned())), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exclude_self_stall_lowers_the_slice_only_for_an_attempt_stalling_beside_calm_siblings() {
        assert_eq!(exclude_self_stall(Some(38.0), &[53.0, 0.0, 0.1], Some(0.4)), Some(0.4));
        assert_eq!(exclude_self_stall(Some(38.0), &[53.0, 0.0, 12.0], None), Some(12.0), "a sibling at 12 still reads past bar 10");
        assert_eq!(exclude_self_stall(Some(38.0), &[53.0, 0.0], Some(60.0)), Some(38.0), "never more than the slice read");
        assert_eq!(exclude_self_stall(Some(38.0), &[53.0], Some(0.4)), Some(38.0), "no calm sibling: the slice stands");
        assert_eq!(exclude_self_stall(Some(38.0), &[], Some(0.4)), Some(38.0), "no attempt figures: the slice stands");
        assert_eq!(exclude_self_stall(Some(0.0), &[0.0], Some(0.4)), Some(0.0));
        assert_eq!(exclude_self_stall(None, &[53.0, 0.0], Some(0.4)), None);
    }

    #[test]
    fn compute_cpu_sample_keeps_answer_milliseconds_and_restarts_at_a_new_fence() {
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "node-a", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        let parse = |boot: &str, cpu: u64, at_ms| {
            let out = ssh_ok(&format!("{boot}\n0\ncompute user {cpu} -\ncompute docker 0 -\n"));
            let ProbeOutcome::Answered(mut a) = remote_outcome(Some(&Ok(out)), 1, 1000, 0.0) else { panic!() };
            a.at_ms = at_ms;
            ProbeOutcome::Answered(a)
        };
        apply_probe_outcome(&mut node, &parse("boot-a", 42, 1234));
        let first = Some(json!({"cpu_usec":42, "sampled_at_ms":1234, "fence":1}));
        assert_eq!(compute_cpu_sample(&node), first);
        let mut node: NodeRecord = serde_json::from_value(json!(node)).unwrap();
        apply_probe_outcome(&mut node, &ProbeOutcome::Skipped);
        assert_eq!(compute_cpu_sample(&node), first);
        apply_probe_outcome(&mut node, &parse("boot-b", 0, 1987));
        assert_eq!(compute_cpu_sample(&node), Some(json!({"cpu_usec":0, "sampled_at_ms":1987, "fence":2})));
        node.extra.insert("fence".into(), json!(3));
        assert_eq!(compute_cpu_sample(&node), None);
        node.extra.remove(COMPUTE_STAMP_KEY);
        assert_eq!(compute_cpu_sample(&node), None, "legacy counter without a binding");
    }

    #[test]
    fn compute_cpu_sample_binds_initial_fence_when_boot_id_was_registered_without_one() {
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "node-a", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 1000,
            "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0, "boot_id": "boot-a"
        })).unwrap();
        let out = ssh_ok("boot-a\n0\ncompute user 42 -\ncompute docker 8 -\n");
        let ProbeOutcome::Answered(mut answer) = remote_outcome(Some(&Ok(out)), 1, 1000, 0.0) else { panic!() };
        answer.at_ms = 1234;
        apply_probe_outcome(&mut node, &ProbeOutcome::Answered(answer));
        assert_eq!(node.extra.get("fence"), Some(&json!(1)));
        assert_eq!(compute_cpu_sample(&node), Some(json!({"cpu_usec": 50, "sampled_at_ms": 1234, "fence": 1})));
    }

    #[test]
    fn compute_cpu_sample_rejects_missing_malformed_bootless_local_and_failed_readings() {
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "node-a", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        let parse = |s| remote_outcome(Some(&Ok(ssh_ok(s))), 1, 1000, 0.0);
        let good = parse("boot-a\n0\ncompute user 11 1\ncompute docker 12 2\n");
        let ProbeOutcome::Answered(mut bootless) = good.clone() else { panic!() };
        bootless.boot_id.clear();
        for outcome in [
            parse("boot-a\n0\n"), parse("boot-a\n0\ncompute user bad 1\ncompute docker 12 2\n"),
            ProbeOutcome::Answered(bootless), remote_outcome(None, 1000, 1000, 0.0), parse(""),
            ProbeOutcome::Measured(serde_json::from_value(json!({
                "host":"node-a", "measured_at_ms":9876, "cgroup_weight":CgroupWeightReading::unknown(None)
            })).unwrap()),
        ] {
            apply_probe_outcome(&mut node, &good);
            assert!(compute_cpu_sample(&node).is_some());
            apply_probe_outcome(&mut node, &outcome);
            assert_eq!(compute_cpu_sample(&node), None, "{outcome:?}");
        }
    }

    #[test]
    fn probe_sh_reads_fabs_own_cpu_counters_into_compute_usage() {
        let dir = std::env::temp_dir().join(format!("fleetd-probe-cu-{}-{}", std::process::id(), now_ms()));
        let cg = dir.join("cg");
        let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
        let user = cg.join(format!("user.slice/user-{0}.slice/user@{0}.service/fab.slice", uid.trim()));
        let docker = cg.join("fab.slice/fab-docker.slice");
        fs::create_dir_all(&user).unwrap();
        fs::create_dir_all(&docker).unwrap();
        fs::write(cg.join("cgroup.controllers"), "cpu io memory\n").unwrap();
        fs::write(user.join("cpu.stat"), "usage_usec 123456789\nuser_usec 100000000\nsystem_usec 23456789\n").unwrap();
        fs::write(user.join("memory.current"), "4096\n").unwrap();
        fs::write(docker.join("cpu.stat"), "usage_usec 1000\n").unwrap();
        fs::write(docker.join("memory.current"), "8192\n").unwrap();
        let run = |ds: &str| {
            let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\nDS={ds}\n{}", crate::node_runner::PROBE_SH))
                .env("FABD_CGROUP_ROOT", &cg).env("HOME", &dir).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let out = run("fab-docker.slice");
        assert!(out.lines().any(|l| l == "compute user 123456789 4096"), "{out}");
        assert!(out.lines().any(|l| l == "compute docker 1000 8192"), "{out}");
        let answered = match remote_outcome(Some(&Ok(ssh_ok(&out))), 1, 1000, 0.0) { ProbeOutcome::Answered(a) => a, other => panic!("{other:?}") };
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "node-a", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        apply_probe_outcome(&mut node, &ProbeOutcome::Answered(answered));
        let cu = &node.extra[COMPUTE_USAGE_KEY];
        assert_eq!(cu["total"]["cpu_usec"], json!(123_457_789u64), "{cu}");
        assert_eq!(cu["total"]["memory_bytes"], json!(12_288u64), "{cu}");
        assert_eq!(cu["user"]["cpu_usec"], json!(123_456_789u64), "{cu}");
        // No docker slice there: no docker job ran, 0, and the total still reads.
        let gone = compute_usage(&run("gone-docker.slice").lines().collect::<Vec<_>>()).unwrap();
        assert_eq!(gone["docker"]["cpu_usec"], json!(0), "{gone}");
        assert_eq!(gone["total"]["cpu_usec"], json!(123_456_789u64), "{gone}");
        // A login that ran no job since boot has no compute slice yet: 0. A login without user@$UID.service or a node
        // whose init makes no slices at all runs its jobs outside fab.slice, where nobody can tell fab's share: unknown, never 0.
        fs::remove_dir_all(&user).unwrap();
        let idle = compute_usage(&run("fab-docker.slice").lines().collect::<Vec<_>>()).unwrap();
        assert_eq!(idle["total"]["cpu_usec"], json!(1000), "{idle}");
        fs::remove_dir_all(cg.join(format!("user.slice/user-{0}.slice/user@{0}.service", uid.trim()))).unwrap();
        let unmanaged = compute_usage(&run("fab-docker.slice").lines().collect::<Vec<_>>()).unwrap();
        assert_eq!(unmanaged["user"]["cpu_usec"], Value::Null, "{unmanaged}");
        assert_eq!(unmanaged["user"]["memory_bytes"], Value::Null, "{unmanaged}");
        assert_eq!(unmanaged["docker"]["cpu_usec"], json!(1000), "{unmanaged}");
        assert_eq!(unmanaged["total"]["cpu_usec"], Value::Null, "{unmanaged}");
        fs::remove_dir_all(cg.join("user.slice")).unwrap();
        let sliceless = compute_usage(&run("gone-docker.slice").lines().collect::<Vec<_>>()).unwrap();
        assert_eq!(sliceless["user"]["cpu_usec"], Value::Null, "{sliceless}");
        assert_eq!(sliceless["docker"]["cpu_usec"], Value::Null, "{sliceless}");
        assert_eq!(sliceless["docker"]["memory_bytes"], Value::Null, "{sliceless}");
        assert_eq!(sliceless["total"]["cpu_usec"], Value::Null, "{sliceless}");
        // No cgroup v2 tree: unknown, never 0, and no total.
        fs::remove_file(cg.join("cgroup.controllers")).unwrap();
        let unread = compute_usage(&run("gone-docker.slice").lines().collect::<Vec<_>>()).unwrap();
        assert_eq!(unread["docker"]["cpu_usec"], Value::Null, "{unread}");
        assert_eq!(unread["total"]["cpu_usec"], Value::Null, "{unread}");
        // A repeated label is unknown; an answer with no compute line carries none (an older node script).
        let twice = compute_usage(&["compute user 1 2", "compute user 3 4", "compute docker 5 6"]).unwrap();
        assert_eq!(twice["user"]["cpu_usec"], Value::Null);
        assert!(compute_usage(&["hot_disk_kb 1 1"]).is_none());
        apply_probe_outcome(&mut node, &ProbeOutcome::Unreachable { reason: "gone".into() });
        assert!(!node.extra.contains_key(COMPUTE_USAGE_KEY), "a probe that did not reach the node keeps no stale counter");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A reading whose slot changed since, whose lease a live holder names, or that is not a number is no reading; an
    /// answer always says it read the slots.
    #[test]
    fn a_probe_reads_each_idle_slot_as_its_last_exit_left_it() {
        let dir = std::env::temp_dir().join(format!("fleetd-probe-idle-{}-{}", std::process::id(), now_ms()));
        let (r, home) = (dir.join("r"), dir.join("home"));
        let (lease, logs, target) = (r.join("hot/target/.lease"), home.join("fab/logs"), r.join("hot/target"));
        for d in [&lease, &logs] { fs::create_dir_all(d).unwrap(); }
        // Slot 0 is the repo key's own directory, slot n its key.n; each slot exists before its exit wrote its reading.
        for s in ["prj-rep", "prj-rep.1", "prj-rep.2", "prj-rep.3"] { fs::create_dir_all(target.join(s)).unwrap(); }
        for (name, bytes) in [("prj-rep.0", "5000"), ("prj-rep.1", "7000"), ("prj-rep.2", "9000"), ("prj-rep.3", "x1")] {
            fs::write(lease.join(format!("{name}.bytes")), format!("{bytes}
")).unwrap();
        }
        // Slot 1's lease names a live holder; slot 2 was built in after its reading; slot 4's directory is gone.
        fs::write(lease.join("prj-rep.1"), "att_live
").unwrap();
        fs::write(logs.join("att_live.lease"), "1 0
").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        fs::File::options().write(true).open(lease.join("prj-rep.2.bytes")).unwrap().set_modified(old).unwrap();
        fs::write(lease.join("prj-rep.4.bytes"), "11
").unwrap();
        // Slot 5 is a shared folder (ci.shared_base): read by many, leased by none.
        fs::create_dir_all(target.join("prj-rep.5")).unwrap();
        for (tail, text) in [("bytes", "13000\n"), ("base", "fab-base 1 n 1 c\n")] { fs::write(lease.join(format!("prj-rep.5.{tail}")), text).unwrap(); }
        let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\n{}", crate::node_runner::PROBE_SH))
            .env("R", &r).env("HOME", &home).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let out = String::from_utf8(out.stdout).unwrap();
        let tags: Vec<&str> = out.lines().collect();
        assert_eq!(slot_idle_lines(&tags), Some(BTreeMap::from([("prj-rep.0".to_owned(), 5000)])), "{out}");
        assert_eq!(idle_lines(&tags, "slot_base"), Some(BTreeMap::from([("prj-rep.5".to_owned(), 13000)])), "{out}");
        assert!(out.find("hot_disk_kb").unwrap() < out.find("slot_idle_read").unwrap(), "the free space first: {out}");
        let _ = fs::remove_dir_all(&dir);
        // An answer with no read line read no slots; a repeated name is absent.
        assert_eq!(slot_idle_lines(&["slot_idle a.0 1"]), None);
        assert_eq!(slot_idle_lines(&["slot_idle_read", "slot_idle a.0 1", "slot_idle a.0 2", "slot_idle a.1 3", "slot_idle a.2 -"]),
            Some(BTreeMap::from([("a.1".to_owned(), 3)])));
    }

    #[test]
    fn a_probe_reads_each_leased_slot_after_the_free_space_and_keeps_them_together() {
        let dir = std::env::temp_dir().join(format!("fleetd-probe-slots-{}-{}", std::process::id(), now_ms()));
        let (r, home) = (dir.join("r"), dir.join("home"));
        let (lease, logs, slot) = (r.join("hot/target/.lease"), home.join("fab/logs"), r.join("hot/target/prj-rep.1"));
        for d in [&lease, &logs, &slot] { fs::create_dir_all(d).unwrap(); }
        fs::write(slot.join("blob"), vec![1u8; 3 * 1024 * 1024]).unwrap();
        // att_live holds slot 1; att_done's lease has exited; a cached .bytes reading and a holder that is no id are skipped.
        fs::write(lease.join("prj-rep.1"), "att_live\n").unwrap();
        fs::write(lease.join("prj-rep.1.bytes"), "123\n").unwrap();
        fs::write(lease.join("prj-rep.2"), "att_done\n").unwrap();
        fs::write(lease.join("prj-rep.3"), "not an id\n").unwrap();
        for a in ["att_live", "att_done"] {
            fs::write(logs.join(format!("{a}.lease")), "1 0\n").unwrap();
            fs::write(logs.join(format!("{a}.target")), format!("{}\n", slot.display())).unwrap();
        }
        fs::write(logs.join("att_done.exit"), "0\n").unwrap();
        let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\n{}", crate::node_runner::PROBE_SH))
            .env("R", &r).env("HOME", &home).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let out = String::from_utf8(out.stdout).unwrap();
        let rows: Vec<&str> = out.lines().filter(|l| l.starts_with("slot_now_kb ")).collect();
        assert_eq!(rows.len(), 1, "only the running holder's slot: {out}");
        let kb: u64 = rows[0].strip_prefix("slot_now_kb att_live ").unwrap_or_else(|| panic!("{out}")).parse().unwrap();
        assert!(kb >= 3 * 1024, "the slot as it is now, not its cached reading: {out}");
        assert!(out.find("hot_disk_kb").unwrap() < out.find("slot_now_kb").unwrap(), "the free space first: {out}");
        // du can print a subtotal and still fail, e.g. if a subtree was unreadable.
        let failed = std::process::Command::new("bash").arg("-uc")
            .arg(format!("CS=fab.slice\ntimeout() {{ echo '123 partial'; return 1; }}\n{}", crate::node_runner::PROBE_SH))
            .env("R", &r).env("HOME", &home).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
        assert!(failed.status.success(), "{failed:?}");
        let failed = String::from_utf8(failed.stdout).unwrap();
        assert!(failed.lines().any(|l| l == "slot_now_kb att_live -"), "failed du must not credit partial output: {failed}");

        // An older runner could lease prj-rep.1 as slot zero of a second repo. Neither holder owns it exclusively.
        // A third attempt in its own directory keeps its credit, even if that slot is completely empty.
        let other = r.join("hot/target/prj-rep.4");
        fs::create_dir(&other).unwrap();
        for (key, att, n, target) in [("prj-rep.1.0", "att_alias", 0, &slot), ("prj-rep.4", "att_other", 4, &other)] {
            fs::write(lease.join(key), format!("{att}\n")).unwrap();
            fs::write(logs.join(format!("{att}.lease")), format!("{n} 0\n")).unwrap();
            fs::write(logs.join(format!("{att}.target")), format!("{}\n", target.display())).unwrap();
        }
        let shared = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\n{}", crate::node_runner::PROBE_SH))
            .env("R", &r).env("HOME", &home).env("FABD_PROBE_CPU_WINDOW_S", "0").output().unwrap();
        assert!(shared.status.success(), "{shared:?}");
        let shared = String::from_utf8(shared.stdout).unwrap();
        let slots = slot_now_lines(&shared.lines().collect::<Vec<_>>());
        assert_eq!(slots.keys().map(String::as_str).collect::<Vec<_>>(), ["att_other"], "{shared}");
        let _ = fs::remove_dir_all(&dir);

        let answered = |stdout: &str| match remote_outcome(Some(&Ok(ssh_ok(stdout))), 1, 1000, 0.0) { ProbeOutcome::Answered(a) => a, other => panic!("{other:?}") };
        let a = answered("boot-x\n1.0 1.0 1.0 1/1 1\nhot_disk_kb 1000 400\nslot_now_kb att_a 100\nslot_now_kb att_b -\nslot_now_kb att_c 5\nslot_now_kb att_c 6\nslot_now_kb att_d 7\nslot_now_kb att_d\n");
        assert_eq!(a.slot_now_bytes, BTreeMap::from([("att_a".to_owned(), 100 * 1024)]), "an unread or repeated attempt is absent");
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "test-node", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        apply_probe_outcome(&mut node, &ProbeOutcome::Answered(a));
        assert_eq!(SlotNow::of(&node).map(|s| s.slots), Some(BTreeMap::from([("att_a".to_owned(), 100 * 1024)])));
        node.disk_used_bytes -= 1024;
        assert_eq!(SlotNow::of(&node), None, "another free figure: the slot reading stands beside nothing");
        apply_probe_outcome(&mut node, &ProbeOutcome::Answered(RemoteAnswer { boot_id: "boot-x".into(), ..RemoteAnswer::default() }));
        assert!(!node.extra.contains_key(SLOT_NOW_KEY), "an answer that read no disk drops it");
    }

    #[test]
    fn remote_rust_targets_handles_optional_mem_avail_line() {
        let with_mem = ssh_ok(
            "boot-a\n0.50 0.40 0.30 1/100 1\nmem_avail_kb 33554432\nrust_target installed\nx86_64-unknown-linux-gnu\nrust_target end\n",
        );
        let old = remote_target_inventory(&with_mem);
        assert_eq!(old.default_targets, json!(["x86_64-unknown-linux-gnu"]));
        assert!(old.toolchain_targets.is_null());

        let without_mem = ssh_ok(
            "boot-a\n0.50 0.40 0.30 1/100 1\nrust_target installed\naarch64-unknown-linux-musl\nrust_target end\n\nrust_toolchain_target installed\n1.98.1+x86_64-unknown-linux-gnu\nrust_toolchain_target end\n",
        );
        let both = remote_target_inventory(&without_mem);
        assert_eq!(both.default_targets, json!(["aarch64-unknown-linux-musl"]));
        assert_eq!(both.toolchain_targets, json!(["1.98.1+x86_64-unknown-linux-gnu"]));
        let torn = ssh_ok(without_mem.stdout.strip_suffix("rust_toolchain_target end\n").unwrap());
        let unproved = remote_target_inventory(&torn);
        assert_eq!(unproved.default_targets, both.default_targets);
        assert!(unproved.toolchain_targets.is_null());

        let mem_only = ssh_ok("boot-a\n0.50 0.40 0.30 1/100 1\nmem_avail_kb 33554432\n");
        assert!(remote_target_inventory(&mem_only).default_targets.is_null());
    }

    #[test]
    fn a_probes_cpu_window_is_the_remote_nodes_measured_idle_and_an_unread_one_clears_it() {
        assert!(crate::node_runner::PROBE_SH.contains("cpu_idle_pct"));
        let answered = |stdout: &str| match remote_outcome(Some(&Ok(ssh_ok(stdout))), 1, 1000, 0.0) { ProbeOutcome::Answered(a) => a, other => panic!("{other:?}") };
        let read = answered("boot-build-b\n13.0 1.0 1.0 1/1 1\ncpu_idle_pct 64.50\n");
        assert_eq!(read.cpu_idle_pct, Some(64.5));
        assert_eq!(answered("boot-build-b\n1.0 1.0 1.0 1/1 1\ncpu_weight 100 1100\n").cpu_weights, Some((100, 1100)));
        assert_eq!(answered("boot-build-b\n1.0 1.0 1.0 1/1 1\ncpu_weight 100 -\n").cpu_weights, None);
        for bad in ["cpu_idle_pct -", "cpu_idle_pct 101", "cpu_idle_pct x", ""] {
            assert_eq!(answered(&format!("boot-build-b\n1.0 1.0 1.0 1/1 1\n{bad}\n")).cpu_idle_pct, None, "{bad}");
        }
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "build-b", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        apply_probe_outcome(&mut node, &ProbeOutcome::Answered(read.clone()));
        assert_eq!((node.measured_idle_pct, node.measured_at_ms), (Some(64.5), Some(read.at_ms)));
        assert_eq!(node.extra.get(IDLE_WINDOW_KEY), Some(&json!(true)));
        apply_probe_outcome(&mut node, &ProbeOutcome::Answered(RemoteAnswer { boot_id: "boot-build-b".into(), ..RemoteAnswer::default() }));
        assert_eq!((node.measured_idle_pct, node.measured_at_ms), (None, None), "an unread window is no reading");
        assert!(!node.extra.contains_key(IDLE_WINDOW_KEY));
    }

    #[test]
    fn an_answer_from_a_new_boot_rebinds_the_node_and_raises_its_fence() {
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "build-b", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0,
            "boot_id": "boot-before-the-sleep", "fence": 3
        })).unwrap();
        let answer = |boot: &str| ProbeOutcome::Answered(RemoteAnswer { boot_id: boot.into(), ..RemoteAnswer::default() });
        let bound = |n: &NodeRecord| (n.extra["boot_id"].clone(), n.extra["fence"].clone());
        apply_probe_outcome(&mut node, &answer("boot-before-the-sleep"));
        assert_eq!(bound(&node), (json!("boot-before-the-sleep"), json!(3)));
        apply_probe_outcome(&mut node, &answer("boot-after-the-wake"));
        assert_eq!(bound(&node), (json!("boot-after-the-wake"), json!(4)));
        apply_probe_outcome(&mut node, &answer("boot-after-the-wake"));
        apply_probe_outcome(&mut node, &answer(""));
        assert_eq!(bound(&node), (json!("boot-after-the-wake"), json!(4)));
        node.extra.remove("boot_id");
        node.extra.remove("fence");
        apply_probe_outcome(&mut node, &answer("boot-first"));
        assert_eq!(bound(&node), (json!("boot-first"), json!(1)));
    }

    /// The probe's measured hot disk is what placement reads; an answer that read none marks the disk unread (placement
    /// refuses it), and the parse takes `hot_disk_kb SIZE AVAIL` only whole.
    #[test]
    fn a_probes_measured_hot_disk_replaces_the_inventory_figure_and_an_unread_one_fails_closed() {
        assert!(crate::node_runner::PROBE_SH.contains("hot_disk_kb"));
        let gib = 1024u64 * 1024 * 1024;
        let answered = |stdout: &str| match remote_outcome(Some(&Ok(ssh_ok(stdout))), 1, 1000, 0.0) { ProbeOutcome::Answered(a) => a, other => panic!("{other:?}") };
        let a = answered(&format!("boot-build-b\n1.0 1.0 1.0 1/1 1\nhot_disk_kb {} {}\n", 890 * 1024 * 1024, 86 * 1024 * 1024));
        assert_eq!(a.hot_disk_bytes, Some((890 * gib, 86 * gib)));
        for bad in ["hot_disk_kb -", "hot_disk_kb 10", "hot_disk_kb 10 20", "hot_disk_kb 0 0"] {
            assert_eq!(answered(&format!("boot-x\n1.0 1.0 1.0 1/1 1\n{bad}\n")).hot_disk_bytes, None, "{bad}");
        }
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "build-b", "total_cores": 32, "status": "online",
            "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 609 * gib, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        apply_probe_outcome(&mut node, &ProbeOutcome::Answered(a));
        assert_eq!(node.disk_total_bytes - node.disk_used_bytes, 86 * gib, "free is the probe's 86 G, not the inventory's 609");
        assert!(!node.extra.contains_key(DISK_UNREAD_KEY));
        apply_probe_outcome(&mut node, &ProbeOutcome::Answered(RemoteAnswer { boot_id: "boot-build-b".into(), ..RemoteAnswer::default() }));
        assert_eq!(node.extra.get(DISK_UNREAD_KEY), Some(&json!(true)), "an unread disk is unknown, never the last or static figure");
    }

    #[test]
    fn hot_io_memory_is_a_positive_observation_not_an_absent_disk_sample() {
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "build-b", "total_cores": 32, "status": "online", "labels": {},
            "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        let probe = |tags: &str| remote_outcome(Some(&Ok(ssh_ok(&format!("boot-x\n1.0 1.0 1.0 1/1 1\n{tags}\n")))), 1, 1000, 0.0);
        let memory = probe("hot_io_memory 1");
        for other in [probe(""), probe("hot_io_memory 0"), probe("hot_io_memory 1 extra"),
                      probe("hot_io_memory 1\nhot_io_memory 1"), probe("hot_io_memory 1\nhot_io 8:0 1230"),
                      ProbeOutcome::TimedOut { elapsed_ms: 1001, timeout_ms: 1000 }] {
            apply_probe_outcome(&mut node, &memory);
            assert_eq!(serde_json::to_value(&node).unwrap()["hot_io_memory"], true);
            apply_probe_outcome(&mut node, &other);
            assert!(!node.extra.contains_key("hot_io_memory"), "stale memory label after {other:?}");
        }
    }

    #[test]
    fn power_requires_a_readable_supply_census_or_positive_mains() {
        let root = std::env::temp_dir().join(format!("fleetd-probe-power-{}-{}", std::process::id(), now_ms()));
        let supplies = root.join("class/power_supply");
        let probe = || {
            let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab.slice\n{}", crate::node_runner::PROBE_SH))
                .env("FABD_SYS_ROOT", &root).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let ProbeOutcome::Answered(a) = remote_outcome(Some(&Ok(ssh_ok(&String::from_utf8(out.stdout).unwrap()))), 1, 1000, 0.0) else { panic!() };
            a.power_ac
        };
        assert_eq!(probe(), None, "missing power class is not proof of mains");
        fs::create_dir_all(&supplies).unwrap();
        assert_eq!(probe(), Some(true), "readable empty class on a desktop");
        fs::create_dir(supplies.join("BAT0")).unwrap();
        assert_eq!(probe(), None, "unreadable battery type");
        fs::write(supplies.join("BAT0/type"), "Battery\n").unwrap();
        fs::create_dir(supplies.join("AC")).unwrap();
        fs::write(supplies.join("AC/type"), "Mains\n").unwrap();
        fs::write(supplies.join("AC/online"), "0\n").unwrap();
        assert_eq!(probe(), Some(false));
        fs::create_dir(supplies.join("USB")).unwrap();
        fs::write(supplies.join("USB/type"), "USB\n").unwrap();
        fs::write(supplies.join("USB/online"), "1\n").unwrap();
        assert_eq!(probe(), Some(true));
        fs::remove_dir_all(root).unwrap();
    }

    /// fab's jobs may use only nodes with CPUs there, so PROBE_SH run over its tree answers what those hold.
    #[test]
    fn a_cpuless_memory_nodes_free_memory_is_not_memory_a_job_may_use() {
        let root = std::env::temp_dir().join(format!("fleetd-probe-mem-nodes-{}-{}", std::process::id(), now_ms()));
        let (proc, nodes) = (root.join("proc"), root.join("sys/devices/system/node"));
        fs::create_dir_all(&proc).unwrap();
        let meminfo = |avail: u64| fs::write(proc.join("meminfo"), format!("MemTotal: 450210776 kB\nMemFree: 1 kB\nMemAvailable: {avail} kB\n")).unwrap();
        // One node's meminfo as the kernel prints it: free 253352500, file cache 2014576 + 2504412, reclaimable slab 12 kB.
        let node = |n: u32| {
            fs::create_dir_all(nodes.join(format!("node{n}"))).unwrap();
            fs::write(nodes.join(format!("node{n}/meminfo")), format!(
                "Node {n} MemTotal:       257949696 kB\nNode {n} MemFree:        253352500 kB\nNode {n} Active:          2100000 kB\n\
                 Node {n} Active(file):    2014576 kB\nNode {n} Inactive(file):  2504412 kB\nNode {n} FilePages:       4600000 kB\n\
                 Node {n} KReclaimable:         12 kB\nNode {n} SReclaimable:         12 kB\n")).unwrap();
        };
        let lists = |cpu: &str, memory: &str| {
            fs::write(nodes.join("has_cpu"), format!("{cpu}\n")).unwrap();
            fs::write(nodes.join("has_memory"), format!("{memory}\n")).unwrap();
        };
        let cg = root.join("cg");
        let outside = std::cell::Cell::new(None);
        let probe = || {
            let out = std::process::Command::new("bash").arg("-uc").arg(format!("CS=fab-build.slice\nDS=fab-docker.slice\n{}", crate::node_runner::PROBE_SH))
                .env("FABD_PROC_ROOT", &proc).env("FABD_SYS_ROOT", root.join("sys")).env("FABD_CGROUP_ROOT", &cg)
                .env("FABD_PRESSURE_ROOT", root.join("pressure")).env("HOME", &root).env("R", &root).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let ProbeOutcome::Answered(a) = remote_outcome(Some(&Ok(ssh_ok(&String::from_utf8(out.stdout).unwrap()))), 1, 1000, 0.0) else { panic!() };
            assert_eq!(a.memory_unread, a.mem_avail_bytes.is_none(), "the probe must explicitly report failed reads");
            outside.set(a.mem_outside_bytes.map(|b| b / 1024));
            a.mem_avail_bytes.map(|b| b / 1024)
        };
        let (avail, slow) = (361_165_128u64, 253_352_500 + 2_014_576 + 2_504_412 + 12);
        meminfo(avail);
        assert_eq!(probe(), Some(avail), "no NUMA tree: the whole box");
        for n in 0..4 { node(n); }
        for (cpu, memory) in [("0", "0"), ("0-1", "0-1"), ("0-2", "0-2"), ("0-3", "0,2"), ("", "0-2"), ("3", "0-2")] {
            lists(cpu, memory);
            assert_eq!(probe(), Some(avail), "CPUs on {cpu:?}, memory on {memory:?}: no node to leave out");
        }
        lists("0-1", "0-2");
        assert_eq!(probe(), Some(avail - slow), "node 2 has memory and no CPUs");
        lists("0,2", "0-2");
        assert_eq!(probe(), Some(avail - slow), "node 1 has memory and no CPUs");
        // The kernel's MemAvailable keeps reserves back, so full CPU nodes can put it under the other node's free figure. That
        // is no memory, and 0 reads as no answer (the node would keep its last figure), so the least is 1 kB.
        meminfo(slow - 100);
        assert_eq!(probe(), Some(1));
        meminfo(avail);
        lists("0-1", "0-2");
        // The login's ancestors already include the child's charges (including shmem). Only compare
        // headrooms, even before systemd has created the compute slice. Ignore system/docker siblings.
        let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
        let user = cg.join("user.slice");
        let parent = user.join(format!("user-{0}.slice/user@{0}.service/fab.slice", uid.trim()));
        let child = parent.join("fab-build.slice");
        let docker = cg.join("fab.slice/fab-docker.slice");
        fs::create_dir_all(&docker).unwrap();
        fs::write(docker.join("memory.max"), "0\n").unwrap();
        fs::write(docker.join("memory.current"), "0\n").unwrap();
        fs::create_dir_all(&user).unwrap();
        fs::write(cg.join("cgroup.controllers"), "cpu io memory\n").unwrap();
        fs::write(user.join("memory.max"), "max\n").unwrap();
        assert_eq!(probe(), Some(avail - slow), "unlimited, no current needed");
        fs::write(user.join("memory.max"), "171798691840\n").unwrap();
        fs::write(user.join("memory.current"), "0\n").unwrap();
        assert_eq!(probe(), Some(avail - slow), "NUMA is tighter");
        fs::write(user.join("memory.current"), "171798683648\n").unwrap();
        assert_eq!(probe(), Some(8), "user.slice alone, no login subtree yet");
        assert_eq!(outside.get(), Some(8), "a limit above fab's slices holds a program beside them too");
        // A quiet build node at its ancestor cap can still have many GiB of cold file pages.
        let stat = user.join("memory.stat");
        fs::write(&stat, "file 65536\nshmem 8192\ninactive_file 32768\nfile_dirty 4096\nfile_writeback 2048\n").unwrap();
        assert_eq!(probe(), Some(34), "credit only inactive pages less dirty and writeback");
        fs::write(&stat, "file 65536\nshmem 57344\ninactive_file 32768\nfile_dirty 0\nfile_writeback 0\n").unwrap();
        assert_eq!(probe(), Some(16), "never credit more than non-shmem file pages");
        for bad in ["", "file_writeback max\n", "file_writeback -1\n", "file_writeback 0\nfile_writeback 0\n",
                    "file_writeback 9223372036854775808\n", "file_writeback 32768\n"] {
            fs::write(&stat, format!("file 65536\nshmem 0\ninactive_file 32768\nfile_dirty 4096\n{bad}")).unwrap();
            assert_eq!(probe(), Some(8), "missing, invalid or fully busy cache: {bad:?}");
        }
        fs::write(&stat, "file 65536\nshmem 0\ninactive_file 32768\nfile_dirty 0\nfile_writeback 0\n").unwrap();
        fs::create_dir_all(&child).unwrap();
        fs::write(parent.join("memory.high"), "16384\n").unwrap();
        fs::write(parent.join("memory.current"), "12288\n").unwrap();
        fs::write(child.join("memory.max"), "16384\n").unwrap();
        fs::write(child.join("memory.current"), "8192\n").unwrap();
        fs::write(child.join("memory.stat"), "shmem 8192\n").unwrap();
        assert_eq!(probe(), Some(4), "intermediate high minus its own current");
        assert_eq!(outside.get(), Some(4), "a slice above fab's own holds a program beside it too");
        fs::write(child.join("memory.high"), "11264\n").unwrap();
        assert_eq!(probe(), Some(3), "child high, no second shmem charge");
        assert_eq!(outside.get(), Some(4), "fab's own slice holds no program outside it");
        fs::write(child.join("memory.max"), "8192\n").unwrap();
        assert_eq!(probe(), Some(1), "exhausted is a fresh reading");
        fs::write(child.join("memory.current"), "12288\n").unwrap();
        assert_eq!(probe(), Some(1), "over limit");
        fs::write(child.join("memory.current"), "bad\n").unwrap();
        assert_eq!(probe(), None, "malformed current under a finite cap");
        fs::remove_file(child.join("memory.current")).unwrap();
        assert_eq!(probe(), None, "missing current under a finite cap");
        fs::write(child.join("memory.current"), "0\n").unwrap();
        fs::write(child.join("memory.high"), "bad\n").unwrap();
        assert_eq!(probe(), None, "malformed limit");
        fs::remove_file(cg.join("cgroup.controllers")).unwrap();
        assert_eq!(probe(), Some(avail - slow), "no cgroup v2 tree");
        fs::remove_file(nodes.join("node2/meminfo")).unwrap();
        assert_eq!(probe(), None, "a CPU-less node that cannot be read leaves the figure unread, never the whole box");
        let _ = fs::remove_dir_all(&root);
    }

    /// Only the inactive half counted as room, so jobs were refused beside memory the kernel would hand over. The
    /// active half is room too while the capped cgroup's own memory.pressure is under the bar; refaults of a working
    /// set are what the kernel counts there. dirty, writeback and shmem pages are never room.
    #[test]
    fn active_page_cache_is_room_until_the_capped_cgroup_reads_memory_pressure() {
        let root = std::env::temp_dir().join(format!("fleetd-probe-active-cache-{}-{}", std::process::id(), now_ms()));
        let (proc, user) = (root.join("proc"), root.join("cg/user.slice"));
        fs::create_dir_all(&proc).unwrap();
        fs::create_dir_all(&user).unwrap();
        fs::write(proc.join("meminfo"), "MemAvailable: 222253912 kB\n").unwrap();
        fs::write(root.join("cg/cgroup.controllers"), "cpu io memory\n").unwrap();
        fs::write(user.join("memory.max"), "200789721088\n").unwrap();
        fs::write(user.join("memory.current"), "191035867136\n").unwrap();
        let stat = |shmem: u64, dirty: u64, writeback: u64, refaults: u64| fs::write(user.join("memory.stat"), format!(
            "anon 25939234816\nfile 158140690432\nshmem {shmem}\nfile_dirty {dirty}\nfile_writeback {writeback}\n\
             inactive_file 71673384960\nactive_file 84892753920\nworkingset_refault_file {refaults}\n")).unwrap();
        let pressure = |avg10: &str, avg60: &str| fs::write(user.join("memory.pressure"), format!(
            "some avg10={avg10} avg60={avg60} avg300=0.00 total=49049\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=42593\n")).unwrap();
        let probe_at = |policy: Value| {
            let mut cfg = crate::FabConfig::default();
            crate::daemon::apply_policy_map(&mut cfg, policy.as_object().unwrap());
            let script = crate::node_runner::probe_script(&crate::node_runner::NodeRunnerConfig::from_fab_config(&cfg));
            let out = std::process::Command::new("bash").arg("-uc").arg(script)
                .env("FABD_PROC_ROOT", &proc).env("FABD_SYS_ROOT", root.join("sys")).env("FABD_CGROUP_ROOT", root.join("cg"))
                .env("FABD_PRESSURE_ROOT", root.join("pressure")).env("FABD_PROBE_CPU_WINDOW_S", "0")
                .env("HOME", &root).env("R", &root).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let ProbeOutcome::Answered(a) = remote_outcome(Some(&Ok(ssh_ok(&String::from_utf8(out.stdout).unwrap()))), 1, 1000, 0.0) else { panic!() };
            a.mem_avail_bytes.map(|b| b / 1024)
        };
        let probe = || probe_at(json!({}));
        // cap - (current - reclaimable), in KiB; the first credits the clean inactive list alone.
        let (inactive_only, both) = (Some(79_311_864), Some(162_214_944));
        stat(1_574_543_360, 211_890_176, 0, 0);
        pressure("0.00", "0.00");
        assert_eq!(probe(), both, "calm: the clean active list is room too");
        // The same box while its working set comes back from disk: the refaults read as pressure, at once or sustained.
        stat(1_574_543_360, 211_890_176, 0, 14_290_680);
        pressure("0.27", "0.86");
        assert_eq!(probe(), both, "refaults that cost no job its time take nothing back");
        for (avg10, avg60) in [("7.00", "0.86"), ("0.00", "5.00"), ("100.00", "100.00")] {
            pressure(avg10, avg60);
            assert_eq!(probe(), inactive_only, "some avg10={avg10} avg60={avg60}: the active list is in use");
        }
        pressure("0.27", "0.86");
        assert_eq!(probe_at(json!({"placement.cache_credit_pressure_max_pct": 0.5})), inactive_only, "a lower bar");
        assert_eq!(probe_at(json!({"placement.cache_credit_pressure_max_pct": 0})), inactive_only, "0 never credits it");
        pressure("7.00", "7.00");
        assert_eq!(probe_at(json!({"placement.cache_credit_pressure_max_pct": 10})), both, "a higher bar");
        for bad in ["", "some avg10=0.00\n", "some avg10=nan avg60=0.00\n", "full avg10=0.00 avg60=0.00\n"] {
            fs::write(user.join("memory.pressure"), bad).unwrap();
            assert_eq!(probe(), inactive_only, "pressure unread: {bad:?}");
        }
        fs::remove_file(user.join("memory.pressure")).unwrap();
        assert_eq!(probe(), inactive_only, "no pressure file");
        // Pages no reclaim can take at once stay charged whatever the lists hold: 40 GB of tmpfs leaves 118140690432 of
        // file, less 1 GiB dirty and 2 GiB being written.
        pressure("0.00", "0.00");
        stat(40_000_000_000, 1 << 30, 2 << 30, 0);
        assert_eq!(probe(), Some((200_789_721_088u64 - 191_035_867_136 + 118_140_690_432 - (3 << 30)) / 1024));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remote_probe_sh_browsers_parse_and_satisfy_browser_requirement() {
        let dir = std::env::temp_dir().join(format!("fleetd-probe-browsers-{}-{}", std::process::id(), now_ms()));
        let login_home = dir.join("login");
        let pw_dir = login_home.join(".cache/ms-playwright");
        fs::create_dir_all(pw_dir.join("chromium_headless_shell-1217")).unwrap();
        fs::create_dir_all(pw_dir.join("firefox-1495")).unwrap();
        fs::create_dir_all(pw_dir.join("UPPER-123")).unwrap();
        fs::create_dir_all(pw_dir.join("no-digits")).unwrap();
        fs::write(pw_dir.join("chromium-9999"), b"file-not-dir").unwrap();

        let run_probe = |home: &Path, bd: &str| {
            let out = std::process::Command::new("bash")
                .arg("-uc")
                .arg(format!("CS=fab.slice\nDS=fab-docker.slice\nBD='{bd}'\n{}", crate::node_runner::PROBE_SH))
                .env("HOME", home)
                .env("FABD_LOGIN_HOME", home)
                .env("R", dir.join("node-root"))
                .env("FABD_PROBE_CPU_WINDOW_S", "0")
                .output()
                .expect("run PROBE_SH");
            assert!(out.status.success(), "PROBE_SH failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).expect("utf8 stdout")
        };

        // Present browsers_dir emits sorted valid <engine>-<build> dirs and ignores files/non-matching names.
        let stdout_present = run_probe(&login_home, ".cache/ms-playwright");
        let out_present = remote_outcome(Some(&Ok(ssh_ok(&stdout_present))), 10, 5000, 0.0);
        let ProbeOutcome::Answered(ref ans_present) = out_present else { panic!("expected Answered: {out_present:?}") };
        assert_eq!(ans_present.browsers, Some(vec!["chromium_headless_shell-1217".to_owned(), "firefox-1495".to_owned()]));

        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "worker-browser", "total_cores": 8, "status": "online",
            "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        apply_probe_outcome(&mut node, &out_present);
        assert_eq!(node.extra.get(BROWSERS_KEY), Some(&json!(["chromium_headless_shell-1217", "firefox-1495"])));
        assert_eq!(
            node.extra.get("capabilities").and_then(|c| c.get(BROWSER)),
            Some(&json!(["chromium_headless_shell-1217", "firefox-1495"]))
        );
        assert_eq!(requirements::evidence(&node, "browser=chromium_headless_shell-1217"), requirements::Evidence::Supported);
        assert_eq!(requirements::evidence(&node, "browser=chromium_headless_shell-9999"), requirements::Evidence::Unsupported);

        // Missing browsers_dir emits `browsers -` -> empty list, which refuses placement.
        let empty_home = dir.join("no-pw-home");
        fs::create_dir_all(&empty_home).unwrap();
        let stdout_missing = run_probe(&empty_home, ".cache/ms-playwright");
        assert!(stdout_missing.lines().any(|l| l == "browsers -"), "expected 'browsers -' in:\n{stdout_missing}");
        let out_missing = remote_outcome(Some(&Ok(ssh_ok(&stdout_missing))), 10, 5000, 0.0);
        let ProbeOutcome::Answered(ref ans_missing) = out_missing else { panic!("expected Answered: {out_missing:?}") };
        assert_eq!(ans_missing.browsers, Some(vec![]));
        apply_probe_outcome(&mut node, &out_missing);
        assert_eq!(node.extra.get(BROWSERS_KEY), Some(&json!([])));
        assert_eq!(node.extra.get("capabilities").and_then(|c| c.get(BROWSER)), Some(&json!([])));
        assert_eq!(requirements::evidence(&node, "browser=chromium_headless_shell-1217"), requirements::Evidence::Unsupported);

        // Absent browsers tag -> None (unread).
        let stdout_absent = run_probe(&login_home, "");
        let out_absent = remote_outcome(Some(&Ok(ssh_ok(&stdout_absent))), 10, 5000, 0.0);
        let ProbeOutcome::Answered(ref ans_absent) = out_absent else { panic!("expected Answered: {out_absent:?}") };
        assert_eq!(ans_absent.browsers, None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// host_fact (requirements::HOST_FACT): the probe reads the host facts real-host tests need on every pass, whatever
    /// node.capability_probes names, so such a test places only where they were measured: user.slice delegating cpu (a
    /// systemd host; a node with no systemd has no user.slice) and the kernel's unix sock_diag (its unix_diag module loaded,
    /// built in or installed). A reply without the line, or with two, is unknown. The local probe of this host agrees with
    /// an independent read of each: the cgroup file, and a live sock_diag dump.
    #[test]
    fn the_probe_measures_the_host_facts_real_host_tests_need_and_an_unread_one_is_unknown() {
        let dir = std::env::temp_dir().join(format!("fleetd-hostfact-{}-{}", std::process::id(), now_ms()));
        let home = dir.join("login");
        fs::create_dir_all(&home).unwrap();
        let cfg = FabConfig::for_dir(dir.join("state"));
        let script = crate::node_runner::probe_script(&crate::node_runner::NodeRunnerConfig::from_fab_config(&cfg));
        let read = |root: &Path| {
            let out = std::process::Command::new("bash").arg("-uc").arg(&script)
                .env("HOME", &home).env("FABD_LOGIN_HOME", &home).env("R", dir.join("node-root"))
                .env("FABD_PROBE_CPU_WINDOW_S", "0").env("PATH", "/usr/bin:/bin").env("FAB_PROBE_ROOT", root)
                .output().expect("run the probe");
            assert!(out.status.success(), "probe failed: {}", String::from_utf8_lossy(&out.stderr));
            let mut read = remote_target_inventory(&ssh_ok(&String::from_utf8(out.stdout).unwrap())).host_facts;
            // fab_account is the login's name, which no root stands in for: on a node that runs jobs as fab, it is read.
            if let Some(facts) = read.as_array_mut() { facts.retain(|f| f != "fab_account"); }
            read
        };
        let kernel = String::from_utf8(std::process::Command::new("uname").arg("-r").output().unwrap().stdout).unwrap();
        let modules = |root: &Path| root.join("lib/modules").join(kernel.trim());
        // A systemd host whose kernel loaded unix_diag; one that builds it in; one that installs it for autoload.
        let systemd = dir.join("root-systemd");
        fs::create_dir_all(systemd.join("sys/fs/cgroup/user.slice")).unwrap();
        fs::write(systemd.join("sys/fs/cgroup/user.slice/cgroup.subtree_control"), "memory cpu pids\n").unwrap();
        fs::create_dir_all(systemd.join("sys/module/unix_diag")).unwrap();
        let builtin = dir.join("root-builtin");
        fs::create_dir_all(modules(&builtin)).unwrap();
        fs::write(modules(&builtin).join("modules.builtin"), "kernel/net/unix/unix_diag.ko\n").unwrap();
        let installed = dir.join("root-installed");
        let module = modules(&installed).join("kernel/net/unix/unix_diag.ko.zst");
        fs::create_dir_all(module.parent().unwrap()).unwrap();
        fs::write(modules(&installed).join("modules.dep"), "kernel/net/unix/unix_diag.ko.zst:\n").unwrap();
        let netboot = dir.join("root-netboot");
        fs::create_dir_all(modules(&netboot)).unwrap();
        fs::write(modules(&netboot).join("modules.builtin"), "kernel/not_unix_diag.ko\n").unwrap();
        fs::write(modules(&netboot).join("modules.dep"), "other.ko: unix_diag.ko\nunix_diag.ko.old:\n").unwrap();
        fs::write(modules(&netboot).join("unix_diag.ko"), b"fixture").unwrap();
        fs::write(modules(&netboot).join("unix_diag.ko.old"), b"fixture").unwrap();

        let empty = read(&systemd);
        let slice = systemd.join("sys/fs/cgroup/user.slice");
        fs::create_dir_all(slice.join("user-1000.slice")).unwrap();
        fs::write(slice.join("user-1000.slice/cpu.weight"), "100x\n").unwrap();
        let malformed = read(&systemd);
        fs::create_dir_all(slice.join("user-1001.slice")).unwrap();
        fs::write(slice.join("user-1001.slice/cpu.weight"), "100\n").unwrap();
        fs::write(slice.join("cgroup.subtree_control"), "memory pids\n").unwrap();
        assert_eq!(read(&systemd), json!(["unix_sock_diag"]), "weight without delegation");
        fs::write(slice.join("cgroup.subtree_control"), "memory cpu pids\n").unwrap();
        let stale = read(&installed);
        fs::write(module, b"fixture").unwrap();
        assert_eq!(read(&installed), json!(["unix_sock_diag"]));
        fs::create_dir_all(installed.join("proc/sys/kernel")).unwrap();
        fs::write(installed.join("proc/sys/kernel/modules_disabled"), "1\n").unwrap();
        assert_eq!(
            [empty, malformed, stale, read(&installed), read(&netboot)],
            [json!(["unix_sock_diag"]), json!(["unix_sock_diag"]), json!([]), json!([]), json!([])],
            "empty delegated slice, malformed weight, stale index, disabled loading, unrelated entries"
        );
        assert_eq!(read(&systemd), json!(["unix_sock_diag", "user_slice_cpu"]));
        assert_eq!(read(&builtin), json!(["unix_sock_diag"]));

        let node = |caps: Value| {
            let mut n: NodeRecord = serde_json::from_value(json!({
                "host": "box", "total_cores": 8, "status": "online", "labels": {}, "last_seen_ms": 0,
                "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0,
            })).unwrap();
            n.extra.insert("capabilities".into(), caps);
            n
        };
        let need = "host_fact=user_slice_cpu";
        assert_eq!(requirements::evidence(&node(json!({"host_fact": read(&systemd)})), need), requirements::Evidence::Supported);
        assert_eq!(requirements::evidence(&node(json!({"host_fact": read(&netboot)})), need), requirements::Evidence::Unsupported);
        assert_eq!(requirements::evidence(&node(json!({"host_fact": read(&builtin)})), need), requirements::Evidence::Unsupported);
        assert_eq!(requirements::evidence(&node(json!({"probe": []})), need), requirements::Evidence::Unknown, "never read: unknown");
        for rows in [vec!["host_fact user_slice_cpu", "host_fact -"], vec!["probe -"], vec!["host_fact user_slice_cpu UnKnOwN"]] {
            assert_eq!(parse_host_facts(&rows), None, "{rows:?}");
        }
        assert!(remote_target_inventory(&SshOutput { rc: 1, ..ssh_ok("boot\nhost_fact user_slice_cpu\n") }).host_facts.is_null());

        let local = LocalHostProber::for_config(&cfg).rust_targets("local", Duration::from_secs(10)).unwrap().host_facts;
        let facts: Vec<String> = serde_json::from_value(local.clone()).unwrap_or_else(|_| panic!("the local probe read its line: {local}"));
        let slice = Path::new("/sys/fs/cgroup/user.slice");
        let cpu = fs::read_to_string(slice.join("cgroup.subtree_control")).is_ok_and(|s| s.split_whitespace().any(|c| c == "cpu"))
            && fs::read_dir(slice).is_ok_and(|mut entries| entries.any(|entry| {
                let Ok(entry) = entry else { return false };
                entry.file_name().to_str().is_some_and(|n| n.starts_with("user-") && n.ends_with(".slice"))
                    && fs::read_to_string(entry.path().join("cpu.weight")).is_ok_and(|s| s.trim().parse::<u32>().is_ok())
            }));
        assert_eq!(facts.iter().any(|f| f == "user_slice_cpu"), cpu, "{facts:?}");
        let dump = fleetd_infra::sockdiag::unix_listeners();
        assert_eq!(facts.iter().any(|f| f == "unix_sock_diag"), dump.is_ok(), "{facts:?} against a live dump: {dump:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Each is measured now, one line a kind; a box without it reads none, and a line that did not come is unknown.
    #[test]
    fn the_probe_measures_what_a_job_may_ask_of_its_login() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleetd-asks-{}-{}", std::process::id(), now_ms()));
        let program = |path: PathBuf, body: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let cfg = FabConfig::for_dir(dir.join("state"));
        let script = crate::node_runner::probe_script(&crate::node_runner::NodeRunnerConfig::from_fab_config(&cfg));
        let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
        let reply = |box_: &Path| {
            let home = box_.join("login");
            fs::create_dir_all(&home).unwrap();
            let out = std::process::Command::new("bash").arg("-uc").arg(&script)
                .env("HOME", &home).env("FABD_LOGIN_HOME", &home).env("R", dir.join("node-root"))
                .env("FABD_PROBE_CPU_WINDOW_S", "0").env("PATH", "/usr/bin:/bin").env("FAB_PROBE_ROOT", box_)
                .output().expect("run the probe");
            assert!(out.status.success(), "probe failed: {}", String::from_utf8_lossy(&out.stderr));
            ssh_ok(&String::from_utf8(out.stdout).unwrap())
        };
        let evidence = |reply: &SshOutput, need: &str| {
            let mut n: NodeRecord = serde_json::from_value(json!({
                "host": "box", "total_cores": 8, "status": "online", "labels": {}, "last_seen_ms": 0,
                "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0,
            })).unwrap();
            n.extra.insert("capabilities".into(), Value::Object(PROBE_CAPABILITIES.into_iter().map(str::to_owned).zip(remote_target_inventory(reply).readings()).collect()));
            requirements::evidence(&n, need)
        };
        let asks = ["sandbox=bwrap", "root=uid0", "userns=1", "docker=socket"];
        // The box's own programs, as its login finds them; its socket stands where the login's manager keeps it.
        let (able, bare, old) = (dir.join("able"), dir.join("bare"), dir.join("old"));
        program(able.join("login/.local/bin/bwrap"), "exit 0");
        program(able.join("login/.local/bin/stat"), "echo 0");
        program(able.join("usr/local/libexec/fab-userns"), "exit 0");
        program(able.join("login/.local/bin/docker"), "exit 0");
        fs::create_dir_all(able.join("var/run")).unwrap();
        let run = able.join("run/user").join(uid.trim());
        fs::create_dir_all(run.join("systemd")).unwrap();
        // A socket's path holds 108 bytes, which a test's scratch may pass: bound at a short one, then moved here.
        for (name, at) in [("bus", run.join("bus")), ("private", run.join("systemd/private")), ("docker", able.join("var/run/docker.sock"))] {
            let short = std::env::temp_dir().join(format!("ask-{}-{}", std::process::id(), name.len()));
            let _ = fs::remove_file(&short);
            let _kept = std::os::unix::net::UnixListener::bind(&short).unwrap();
            fs::rename(&short, at).unwrap();
        }
        program(bare.join("login/.local/bin/bwrap"), "echo 'bwrap: No permissions to create a new namespace' >&2; exit 1");
        program(bare.join("login/.local/bin/stat"), "echo 65534");
        // A bwrap older than 0.10 starts a sandbox and knows no overlay.
        program(old.join("login/.local/bin/bwrap"), "case \" $* \" in *' --overlay-src '*) exit 1;; esac");
        let (able, bare, old) = (reply(&able), reply(&bare), reply(&old));
        for ask in asks {
            assert_eq!(evidence(&able, ask), requirements::Evidence::Supported, "{ask}: {}", able.stdout);
            assert_eq!(evidence(&bare, ask), requirements::Evidence::Unsupported, "{ask}: {}", bare.stdout);
            let kind = requirements::kind(ask);
            let silent: String = able.stdout.lines().filter(|l| !l.starts_with(&format!("{kind} "))).map(|l| format!("{l}\n")).collect();
            assert_eq!(evidence(&ssh_ok(&silent), ask), requirements::Evidence::Unknown, "{ask}: an unread line is unknown");
        }
        assert_eq!(evidence(&old, "sandbox=bwrap"), requirements::Evidence::Unsupported);
        assert_eq!(evidence(&able, "userns=sandboxed"), requirements::Evidence::Supported);
        assert_eq!(evidence(&bare, "userns=sandboxed"), requirements::Evidence::Unsupported);
        for not in ["sandbox=other", "userns=other", "os=plan9"] {
            assert_eq!(evidence(&able, not), requirements::Evidence::Unsupported, "{not}");
        }
        for reply in [&able, &bare, &old] { assert_eq!(evidence(reply, "os=linux"), requirements::Evidence::Supported, "{}", reply.stdout); }

        let local = LocalHostProber::for_config(&cfg).rust_targets("local", Duration::from_secs(10)).unwrap().readings();
        for (kind, reading) in PROBE_CAPABILITIES.into_iter().zip(local) {
            assert!(kind == BROWSER || kind.starts_with("rust_") || reading.is_array(), "the local probe reads its {kind} line: {reading}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: refusal: a node without nested userns inside bwrap is advertised for userns=sandboxed, or a bad node.userns_helper path passes policy load.
    #[test]
    fn a_node_holds_userns_sandboxed_only_where_its_helper_gave_a_user_namespace() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleetd-userns-{}-{}", std::process::id(), now_ms()));
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let helper = dir.join("helper");
        let exe = |p: &Path, body: &str| { fs::write(p, body).unwrap(); fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap(); };
        exe(&bin.join("bwrap"), &format!("#!/bin/sh\n[ -z \"$BOXED\" ] || [ -e '{}' ] || exit 1\nwhile [ \"$1\" != -- ]; do shift; done; shift\nBOXED=1 exec \"$@\"\n", dir.join("nested").display()));
        let node = || serde_json::from_value::<NodeRecord>(json!({"host":"box","total_cores":8,"status":"online","labels":{},"last_seen_ms":0,"disk_total_bytes":0,"disk_used_bytes":0,"gc_runs":0})).unwrap();
        let read = |set: &str| {
            let mut cfg = FabConfig::for_dir(dir.join("state"));
            cfg.extra.insert("node.userns_helper".to_owned(), json!(set));
            let script = crate::node_runner::probe_script(&crate::node_runner::NodeRunnerConfig::from_fab_config(&cfg));
            let out = std::process::Command::new("bash").arg("-uc").arg(&script)
                .env("HOME", &dir).env("FABD_LOGIN_HOME", &dir).env("R", dir.join("node-root")).env("FABD_PROBE_CPU_WINDOW_S", "0")
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display())).env_remove("FAB_PROBE_ROOT")
                .output().expect("run probe");
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let mut n = node();
            n.extra.insert("capabilities".into(), json!({ "host_fact": remote_target_inventory(&ssh_ok(&String::from_utf8(out.stdout).unwrap())).host_facts }));
            requirements::evidence(&n, "userns=sandboxed")
        };
        let set = helper.to_str().unwrap();
        assert_eq!(read(set), requirements::Evidence::Unsupported, "not installed");
        exe(&helper, "#!/bin/sh\n[ \"$1\" != -Ur ] || shift\nexec \"$@\"\n");
        assert_eq!(read(set), requirements::Evidence::Unsupported, "helper alone");
        fs::write(dir.join("nested"), "").unwrap();
        assert_eq!(read(set), requirements::Evidence::Supported);
        exe(&helper, "#!/bin/sh\nexit 1\n");
        assert_eq!(read(set), requirements::Evidence::Unsupported, "helper refused");
        assert_eq!(read(""), requirements::Evidence::Unsupported, "empty turns it off");
        assert_eq!(requirements::evidence(&node(), "userns=sandboxed"), requirements::Evidence::Unknown);
        for bad in [json!("../x"), json!("relative/helper"), json!("/a,b"), json!(3)] {
            fs::create_dir_all(dir.join("cfg")).unwrap();
            fs::write(dir.join("cfg/fabd.json"), json!({ "schema": 2, "domain_name": "userns-bad", "policy": { "node.userns_helper": bad } }).to_string()).unwrap();
            assert!(crate::daemon::load_fab_config(&dir.join("cfg"), None, None).unwrap_err().to_string().contains("node.userns_helper"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// One line as a silence begins and one as it ends, none for the probes between, and totals a slower reader can difference.
    #[test]
    fn a_silence_is_said_as_it_begins_and_as_it_ends_and_counted_whole() {
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "box", "total_cores": 32, "status": "online", "labels": {}, "last_seen_ms": 0,
            "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0,
        })).unwrap();
        let answer = |at_ms, load| ProbeOutcome::Answered(RemoteAnswer { boot_id: "boot-a".into(), at_ms, load_1m: Some(load), ..Default::default() });
        let late = ProbeOutcome::TimedOut { elapsed_ms: 5000, timeout_ms: 5000 };
        let gone = ProbeOutcome::Unreachable { reason: "probe rc 255: no route".into() };
        let mut see = |outcome: &ProbeOutcome, now| {
            let words = note_silence(&mut node, outcome, now);
            apply_probe_outcome(&mut node, outcome);
            (words, node.extra[PROBE_SILENCE_KEY].clone())
        };
        let (words, count) = see(&late, 1_000);
        assert_eq!(words.as_deref(), Some("fabd: node box: silent (no answer in time): its probe timed out after 5000 ms (limit 5000 ms); no answer yet from it since fabd started, its load then unread"));
        assert_eq!((&count["silent_since_ms"], &count["silences"], &count["why"]), (&json!(1_000), &json!(1), &json!("no answer in time")));
        assert_eq!(see(&answer(4_000, 480.25), 4_100).0.as_deref(), Some("fabd: node box: answers again after 3.0 s of silence (no answer in time); it began 3.0 s ago, its last answer then 0.0 s old, its load then unread"));
        assert_eq!(see(&answer(9_000, 481.0), 9_100).0, None, "an answer after an answer");
        let (words, count) = see(&late, 15_500);
        assert_eq!(words.as_deref(), Some("fabd: node box: silent (no answer in time): its probe timed out after 5000 ms (limit 5000 ms); last answer 6.5 s ago, load 481.0 on 32 threads then"));
        assert_eq!((&count["silent_since_ms"], &count["silences"], &count["silent_ms"]), (&json!(9_000), &json!(2), &json!(3_000)));
        assert_eq!((see(&late, 20_500).0, see(&gone, 25_500).0, see(&ProbeOutcome::Skipped, 26_000).0), (None, None, None), "one silence, one line");
        let (words, count) = see(&answer(72_000, 12.0), 72_100);
        assert_eq!(words.as_deref(), Some("fabd: node box: answers again after 63.0 s of silence (no answer in time); it began 56.5 s ago, its last answer then 6.5 s old, load 481.0 on 32 threads then"));
        assert_eq!((&count["answered_at_ms"], &count["silent_since_ms"], &count["silent_ms"]), (&json!(72_000), &json!(null), &json!(66_000)));
        assert!(see(&gone, 80_000).0.is_some_and(|w| w.contains("silent (unreachable): probe rc 255: no route; last answer 8.0 s ago, load 12.0")));
        // An answer that came back after its probe's deadline is what the silence's last line says it was.
        count_late(&mut node, 6_200);
        let said = note_silence(&mut node, &answer(90_000, 3.0), 90_100);
        assert!(said.as_deref().is_some_and(|w| w.contains("(answer thrown away: 1 came back too late, the last after 6200 ms)")), "{said:?}");
        let never = ProbeOutcome::NoAnswer { reason: "not asked: every probe worker of the scheduler was busy".into() };
        assert!(note_silence(&mut node, &never, 95_000).is_some_and(|w| w.contains("silent (never asked): ")));
    }

    /// lean_toolchain=VERSION (requirements::LEAN_TOOLCHAIN): the probe reads the login's Elan home on every pass, so a job
    /// that runs lake or lean places only on a node that can run that toolchain. A toolchain counts when its lean and lake
    /// are there and so is the lake that a job's PATH finds; a node with no Elan holds none; a reply without the line is
    /// unknown. A gate of a Lean repo once ran an hour on a node whose new disk had no Elan before it failed.
    #[test]
    fn the_probe_measures_the_logins_lean_toolchains_for_require() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleetd-lean-{}-{}", std::process::id(), now_ms()));
        let program = |path: PathBuf| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let toolchain = |home: &Path, name: &str, programs: &[&str]| {
            for p in programs { program(home.join(".elan/toolchains").join(name).join("bin").join(p)); }
        };
        let cfg = FabConfig::for_dir(dir.join("state"));
        let script = crate::node_runner::probe_script(&crate::node_runner::NodeRunnerConfig::from_fab_config(&cfg));
        let reply = |home: &Path| {
            fs::create_dir_all(home).unwrap();
            ssh_ok(&run_login_probe(&script, &dir, home))
        };
        let node = |reply: &SshOutput| {
            let inv = remote_target_inventory(reply);
            let mut n: NodeRecord = serde_json::from_value(json!({
                "host": "box", "total_cores": 8, "status": "online", "labels": {}, "last_seen_ms": 0,
                "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0,
            })).unwrap();
            n.extra.insert("capabilities".into(), Value::Object(PROBE_CAPABILITIES.into_iter().map(str::to_owned).zip(inv.readings()).collect()));
            n
        };
        let (held, need) = (dir.join("held"), "lean_toolchain=v4.30.0");
        for shim in ["lake", "lean"] { program(held.join(".elan/bin").join(shim)); }
        toolchain(&held, "leanprover--lean4---v4.30.0", &["lean", "lake"]);
        toolchain(&held, "leanprover--lean4---v4.35.0-rc1", &["lean", "lake"]);
        toolchain(&held, "leanprover--lean4---v4.31.0", &["lean"]); // cut short: no lake
        toolchain(&held, "local-build", &["lean", "lake"]); // a linked name, not a release
        toolchain(&held, "leanprover--lean4---v4 bad", &["lean", "lake"]);
        let got = node(&reply(&held));
        assert_eq!(requirements::held(&got, "lean_toolchain"), vec!["v4.30.0", "v4.35.0-rc1"]);
        assert_eq!(requirements::evidence(&got, need), requirements::Evidence::Supported);
        assert_eq!(requirements::evidence(&got, "lean_toolchain=v4.31.0"), requirements::Evidence::Unsupported);

        let bare = reply(&dir.join("bare"));
        assert_eq!(requirements::evidence(&node(&bare), need), requirements::Evidence::Unsupported, "no Elan: none held");
        let unshimmed = dir.join("unshimmed");
        toolchain(&unshimmed, "leanprover--lean4---v4.30.0", &["lean", "lake"]);
        assert_eq!(requirements::evidence(&node(&reply(&unshimmed)), need), requirements::Evidence::Unsupported, "no lake on the job PATH");

        let silent: String = bare.stdout.lines().filter(|l| !l.starts_with("lean_toolchain")).map(|l| format!("{l}\n")).collect();
        assert_eq!(requirements::evidence(&node(&ssh_ok(&silent)), need), requirements::Evidence::Unknown, "an unread line is unknown");

        let local = LocalHostProber::for_config(&cfg).rust_targets("local", Duration::from_secs(10)).unwrap();
        assert!(local.readings()[PROBE_CAPABILITIES.iter().position(|k| *k == "lean_toolchain").unwrap()].is_array(), "the local probe reads its line");
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: reached-people: a box that lost its tools with its last boot still reads as holding them.
    /// A box fabd holds the tool readings of says none of them again, and says them all once it runs another boot.
    #[test]
    fn a_box_says_its_tools_again_only_on_another_boot() {
        let dir = std::env::temp_dir().join(format!("fleetd-held-{}-{}", std::process::id(), now_ms()));
        let cfg = crate::node_runner::NodeRunnerConfig::from_fab_config(&FabConfig::for_dir(dir.join("state")));
        let says = |held: &str| {
            let out = run_login_probe(&crate::node_runner::placement_probe_script(&cfg, 0.0, Duration::from_secs(20), held, false).0, &dir, &dir);
            assert!(out.contains("\nclock 1") && out.contains("\nhot_disk_kb ") && out.contains("\nbrowsers -"), "{out}");
            (out.contains("\nos linux\n"), out.contains("\nrust") || out.contains("\nprobe "))
        };
        fs::create_dir_all(&dir).unwrap();
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        assert_eq!([says(boot.trim()), says("another-boot"), says("")], [(false, false), (true, true), (true, true)]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// --require probe=NAME (requirements::PROBE): the periodic probe, run as the job login, measures each
    /// node.capability_probes name and commits the ones that hold, so a job that needs a device and a program places on
    /// every node that has them now, never on one an inventory line or a --host pin remembers.
    #[test]
    fn capability_probes_commit_what_the_login_holds_for_require_probe() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleetd-capprobe-{}-{}", std::process::id(), now_ms()));
        let home = dir.join("login");
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let dev = dir.join("dev-node");
        fs::write(&dev, b"").unwrap();
        let prog = home.join(".local/bin/fake-vmm");
        fs::write(&prog, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o755)).unwrap();
        let setting = json!({
            "vm": {"rw": [dev.to_string_lossy()], "programs": ["fake-vmm", "sh"]},
            "vm-gone": {"rw": [dir.join("no-dev").to_string_lossy()], "programs": ["fake-vmm"]},
            "init": {"present": [dir.join("run-systemd-system").to_string_lossy()]},
            "tool": {"programs": ["no-such-program-capprobe"]},
        });
        let answer = |setting: Option<Value>| {
            let mut cfg = FabConfig::for_dir(dir.join("state"));
            if let Some(s) = setting { cfg.extra.insert(requirements::CAPABILITY_PROBES_SETTING.to_owned(), s); }
            login_probe_answer(&dir, &home, &cfg)
        };
        let held = answer(Some(setting.clone()));
        assert_eq!(held.probes, Some(vec!["vm".to_owned()]), "only vm holds: its path is read-write and its programs are on the job PATH");

        let mut snap = crate::store::StoreSnapshot::new("capprobe-test", 1, "capprobe-test".into());
        snap.nodes.insert("box".into(), serde_json::from_value(json!({
            "host": "box", "total_cores": 4, "status": "online",
            "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap());
        let cfg = FabConfig::for_dir(dir.join("state"));
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore(snap))));
        let engine = Arc::new(JobEngine::new(cfg, store.clone(), Arc::new(crate::engine::LocalProcessExecutor::new(dir.join("results"), 1))));
        let commit = |outcome: ProbeOutcome, probes: Value| {
            let inv = RustTargetInventory { probes, ..RustTargetInventory::default() };
            NodeProbeRunner::commit_outcome(&store, &engine, "box", &outcome, 0, Some(inv), false);
            let guard = store.lock().unwrap();
            let node = guard.snapshot().nodes["box"].clone();
            node
        };
        let probes = json!(held.probes.clone().unwrap());
        let node = commit(ProbeOutcome::Answered(held), probes);
        assert_eq!(requirements::evidence(&node, "probe=vm"), requirements::Evidence::Supported);
        for absent in ["probe=vm-gone", "probe=init", "probe=tool", "probe=never-configured"] {
            assert_eq!(requirements::evidence(&node, absent), requirements::Evidence::Unsupported, "{absent}");
        }

        // No setting: the line still answers `probe -`, so a name no node probes reads absent and refuses at submit.
        let none = answer(None);
        assert_eq!(none.probes, Some(vec![]));
        let node = commit(ProbeOutcome::Answered(none), json!([]));
        assert_eq!(requirements::evidence(&node, "probe=vm"), requirements::Evidence::Unsupported);

        // An unanswered probe keeps the last reading, and since when it has not been read; the next answer replaces it.
        let missed = || commit(ProbeOutcome::TimedOut { elapsed_ms: 5000, timeout_ms: 5000 }, Value::Null);
        commit(ProbeOutcome::TimedOut { elapsed_ms: 1, timeout_ms: 1 }, json!(["vm"]));
        let node = missed();
        let since = node.extra["capabilities_unread"]["probe"].as_u64().expect("since when the kind is unread");
        assert_eq!(missed().extra["capabilities_unread"]["probe"], since, "the age counts from the first miss");
        assert_eq!(requirements::evidence(&node, "probe=vm"), requirements::Evidence::Supported);
        assert!(node.extra["capabilities_unread"].get("host_fact").is_none(), "a kind never read has no last reading to keep");
        let node = commit(ProbeOutcome::TimedOut { elapsed_ms: 1, timeout_ms: 1 }, json!([]));
        assert_eq!(requirements::evidence(&node, "probe=vm"), requirements::Evidence::Unsupported);
        assert!(node.extra.get("capabilities_unread").and_then(|u| u.get("probe")).is_none());

        // The setting is judged at load: a path in programs, a relative path, an unknown key or an empty probe refuses.
        for bad in [json!({"x": {"programs": ["/usr/bin/qemu"]}}), json!({"x": {"rw": ["dev/kvm"]}}),
                    json!({"x": {"rw": ["/dev/kvm'"]}}), json!({"x": {"devices": ["/dev/kvm"]}}), json!({"x": {}}), json!({"bad name": {"present": ["/x"]}})] {
            assert!(requirements::capability_probes_sh(Some(&bad), "").is_err(), "{bad}");
            let state = dir.join(format!("bad-{}", now_ms()));
            fs::create_dir_all(&state).unwrap();
            fs::write(state.join("fabd.json"), json!({"schema": 2, "domain_name": "cp-bad", "policy": {"node.capability_probes": bad}}).to_string()).unwrap();
            let err = crate::daemon::load_fab_config(&state, None, None).unwrap_err();
            assert!(err.to_string().contains("node.capability_probes"), "{err}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The rendered probe run as the login of `home`, its stdout as a node's reply would send it.
    fn run_login_probe(script: &str, dir: &Path, home: &Path) -> String {
        let out = std::process::Command::new("bash").arg("-uc").arg(script)
            .env("HOME", dir.join("node-root/home")).env("FABD_LOGIN_HOME", home).env("R", dir.join("node-root"))
            .env("FABD_PROBE_CPU_WINDOW_S", "0").env("PATH", "/usr/bin:/bin").env_remove("RUSTUP_HOME")
            .output().expect("run the probe");
        assert!(out.status.success(), "probe failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).expect("the probe replies in utf-8")
    }

    /// The probe as a node answers it: the rendered script run as the login, its stdout read as one outcome.
    fn login_probe_answer(dir: &Path, home: &Path, cfg: &FabConfig) -> RemoteAnswer {
        let script = crate::node_runner::probe_script(&crate::node_runner::NodeRunnerConfig::from_fab_config(cfg));
        let stdout = run_login_probe(&script, dir, home);
        match remote_outcome(Some(&Ok(ssh_ok(&stdout))), 10, 5000, 0.0) {
            ProbeOutcome::Answered(a) => a,
            other => panic!("expected Answered: {other:?}\n{stdout}"),
        }
    }

    #[test]
    fn capability_probes_a_slow_tool_costs_its_name_never_the_box() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleetd-capprobe-slow-{}-{}", std::process::id(), now_ms()));
        let home = dir.join("login");
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        let program = |name: &str, body: &str| {
            let p = bin.join(name);
            fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let asked = dir.join("asked-version");
        program("fakevm", &format!("[ \"$1\" = --version ] && {{ echo 'fakevm 2.0.0-3'; exit 0; }}\n: >'{}'\nsleep 30\n", asked.display()));
        program("fakehung", "sleep 30\n");
        let mut cfg = FabConfig::for_dir(dir.join("state"));
        cfg.extra.insert(requirements::CAPABILITY_PROBES_SETTING.to_owned(), json!({
            "vm": {"versions": ["fakevm@2.0.0-2", "fakevm@2.0.0-3"]},
            "hung": {"versions": ["fakehung@1.0"]},
        }));
        let (script, _) = crate::node_runner::placement_probe_script(&crate::node_runner::NodeRunnerConfig::from_fab_config(&cfg), 0.0, Duration::from_secs(5), "", false);
        let stdout = run_login_probe(&script, &dir, &home);
        let held = match remote_outcome(Some(&Ok(ssh_ok(&stdout))), 10, 5000, 0.0) {
            ProbeOutcome::Answered(a) => a.probes,
            other => panic!("expected Answered: {other:?}\n{stdout}"),
        };
        assert_eq!(held, Some(vec!["slow_tool.fakehung".to_owned(), "vm".to_owned()]), "{stdout}");
        assert!(!asked.exists(), "a program that printed a version for --version is not asked `version`");
        let _ = fs::remove_dir_all(&dir);
    }

    /// node.capability_probes `versions` (requirements::CAPABILITY_PROBES_SETTING): a name holds only where every listed
    /// program reports the exact version, so a release package job places on a box that has the compilers scripts/
    /// package-release builds with, never on one that merely has a program of that name.
    #[test]
    fn capability_probes_versions_judge_the_version_not_the_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleetd-capprobe-ver-{}-{}", std::process::id(), now_ms()));
        let home = dir.join("login");
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        let program = |name: &str, body: &str| {
            let p = bin.join(name);
            fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        // A compiler that answers --version, and one that answers only its `version` subcommand (zig).
        program("fakecc", "printf 'fakecc (test) 1.2.3\\n'\n");
        program("fakezig", "[ \"$1\" = version ] && printf '0.14.1\\n'\nexit 2\n");
        // One that finds its toolchain through RUSTUP_HOME, else its HOME, as rustup's rustc does.
        fs::create_dir_all(home.join(".rustup")).unwrap();
        fs::write(home.join(".rustup/settings.toml"), "").unwrap();
        program("fakerustc", "[ -e \"${RUSTUP_HOME:-$HOME/.rustup}/settings.toml\" ] && printf 'fakerustc 1.100.0\\n' || printf 'error: no default is configured\\n'\n");
        let setting = json!({
            "release-pack": {"versions": ["fakecc@1.2.3", "fakezig@0.14.1", "fakerustc@1.100.0"]},
            "release-pack-near": {"versions": ["fakecc@1.2.30"]},
            "release-pack-absent": {"versions": ["no-such-compiler-capprobe@1.0.0"]},
            "two-either": {"versions": ["fakecc@1.2.2", "fakecc@1.2.3"]},
            "two-neither": {"versions": ["fakecc@1.2.1", "fakecc@1.2.2"]},
            "two-and-absent": {"versions": ["fakecc@1.2.2", "fakecc@1.2.3", "fakezig@9.9.9"]},
        });
        let mut cfg = FabConfig::for_dir(dir.join("state"));
        cfg.extra.insert(requirements::CAPABILITY_PROBES_SETTING.to_owned(), setting);
        let held = login_probe_answer(&dir, &home, &cfg);
        // Positive control: release-pack holds, so the reading is real and not an empty probe.
        assert_eq!(held.probes, Some(vec!["release-pack".to_owned(), "two-either".to_owned()]), "only the exact versions hold");

        // The setting is judged at load: a path or a program with no version refuses.
        for bad in [json!({"x": {"versions": ["/usr/bin/fakecc@1.2.3"]}}), json!({"x": {"versions": ["fakecc"]}}),
                    json!({"x": {"versions": ["fakecc@"]}}), json!({"x": {"versions": ["fakecc@1.2']"]}})] {
            assert!(requirements::capability_probes_sh(Some(&bad), "").is_err(), "{bad}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capability_probe_local_inventory_reports_presence_absence_and_no_policy() {
        let mut cfg = FabConfig::for_dir(std::env::temp_dir());
        let read = |cfg: &FabConfig| LocalHostProber::for_config(cfg).rust_targets("local", Duration::from_secs(5)).unwrap().probes;
        assert_eq!(read(&cfg), json!([]));
        cfg.extra.insert(requirements::CAPABILITY_PROBES_SETTING.into(), json!({
            "root": {"present": ["/"], "programs": ["sh"]}, "missing": {"present": ["/dev/null/absent"]}
        }));
        assert_eq!(read(&cfg), json!(["root"]));
    }

    #[test]
    fn capability_probe_bad_readings_are_unknown_not_partial_evidence() {
        for rows in [vec!["probe vm", "probe -"], vec!["probe"], vec!["probe vm -"], vec!["probe vm UnKnOwN"], vec!["probe vm invalid!"]] {
            assert_eq!(parse_probes(&rows), None, "{rows:?}");
        }
    }

    #[test]
    fn capability_probe_policy_rejects_reserved_names_empty_unknown_fields_and_oversize_scripts() {
        let mut oversized = json!({});
        for n in 0..16 {
            oversized[format!("disk{n}")] = json!({"rw": vec![format!("/{}", "a".repeat(200)); 16]});
        }
        for invalid in [json!({"UnKnOwN": {"present": ["/"]}}), json!({"vm": {"present": ["/"], "typo": []}}), oversized] {
            assert!(requirements::capability_probes_sh(Some(&invalid), "").is_err(), "{invalid}");
        }
    }

    #[test]
    fn local_host_prober_scans_browsers_dir_and_commits_browser_capability() {
        let dir = std::env::temp_dir().join(format!("fleetd-local-browsers-{}-{}", std::process::id(), now_ms()));
        let pw_dir = dir.join("ms-playwright");
        fs::create_dir_all(pw_dir.join("chromium_headless_shell-1228")).unwrap();
        fs::create_dir_all(pw_dir.join("chromium_headless_shell-1217")).unwrap();
        fs::create_dir_all(pw_dir.join("BadCase-1217")).unwrap();
        fs::create_dir_all(pw_dir.join(".hidden-1217")).unwrap();
        fs::create_dir_all(pw_dir.join("notabuild")).unwrap();
        fs::write(pw_dir.join("webkit-2215"), b"regular-file").unwrap();

        let mut cfg = FabConfig::for_dir(dir.join("state"));
        cfg.extra.insert("node.browsers_dir".to_owned(), json!(pw_dir.to_string_lossy()));
        let prober = LocalHostProber::for_config(&cfg);
        assert_eq!(
            prober.browsers("local"),
            Some(vec!["chromium_headless_shell-1217".to_owned(), "chromium_headless_shell-1228".to_owned()])
        );
        assert_eq!(prober.browsers("unhandled-remote"), None);

        // Commit through NodeProbeRunner::commit_outcome and verify both node.extra["browsers"]
        // and node.extra["capabilities"]["browser"] plus requirements::evidence.
        let mut snap = crate::store::StoreSnapshot::new("local-browser-test", 1, "local-browser-test".into());
        snap.nodes.insert("local".into(), serde_json::from_value(json!({
            "host": "local", "total_cores": 4, "status": "online",
            "labels": {}, "last_seen_ms": 1000, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap());
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore(snap))));
        let engine = Arc::new(JobEngine::new(cfg.clone(), store.clone(), Arc::new(
            crate::engine::LocalProcessExecutor::new(dir.join("results"), 1),
        )));
        let inv = RustTargetInventory {
            default_targets: json!(["x86_64-unknown-linux-gnu"]),
            toolchain_targets: json!([]),
            browsers: json!(prober.browsers("local").unwrap()),
            ..Default::default()
        };
        let reading = prober.sample_host("local", Duration::from_millis(50));
        assert!(NodeProbeRunner::commit_outcome(
            &store, &engine, "local", &ProbeOutcome::Measured(reading), 0, Some(inv), true
        ).is_some());

        let guard = store.lock().unwrap();
        let node = &guard.snapshot().nodes["local"];
        assert_eq!(node.extra.get(BROWSERS_KEY), Some(&json!(["chromium_headless_shell-1217", "chromium_headless_shell-1228"])));
        assert_eq!(
            node.extra.get("capabilities").and_then(|c| c.get(BROWSER)),
            Some(&json!(["chromium_headless_shell-1217", "chromium_headless_shell-1228"]))
        );
        assert_eq!(requirements::evidence(node, "browser=chromium_headless_shell-1217"), requirements::Evidence::Supported);
        assert_eq!(requirements::evidence(node, "browser=firefox-1495"), requirements::Evidence::Unsupported);
        drop(guard);

        // Policy rejects traversal or shell metacharacters in node.browsers_dir.
        let bad_dir = dir.join("bad-policy");
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join("fabd.json"), json!({
            "schema": 2, "domain_name": "pw-bad", "policy": { "node.browsers_dir": "../escape" }
        }).to_string()).unwrap();
        let err = crate::daemon::load_fab_config(&bad_dir, None, None).unwrap_err();
        assert!(err.to_string().contains("node.browsers_dir"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_host_prober_scans_each_browsers_dir_the_host_names() {
        let dir = std::env::temp_dir().join(format!("fleetd-local-browsers-dirs-{}-{}", std::process::id(), now_ms()));
        let first = dir.join("one/ms-playwright");
        let second = dir.join("two/ms-playwright");
        fs::create_dir_all(first.join("chromium_headless_shell-1217")).unwrap();
        fs::create_dir_all(second.join("firefox-1495")).unwrap();
        fs::create_dir_all(second.join("firefox-1495/nested")).unwrap();

        // The Mac answer names both folders; each is scanned and the builds union, sorted and deduplicated.
        let mut prober = LocalHostProber::with_paths(SensorPaths::default(), ["local".to_owned()], Duration::ZERO);
        prober.browsers_dirs = vec![first.clone(), second.clone(), first.clone()];
        assert_eq!(
            prober.browsers("local"),
            Some(vec!["chromium_headless_shell-1217".to_owned(), "firefox-1495".to_owned()])
        );

        // And the folders for_config names on a Mac: node.browsers_dir resolved under the home, the Library sibling
        // beside it — a relative dir and an absolute one both keep their answer, and a Linux host names one folder.
        let home = std::env::var_os("HOME").unwrap();
        let mac = PathBuf::from(&home).join("Library/Caches/ms-playwright");
        assert_eq!(
            LocalHostProber::browsers_dir_list(".cache/ms-playwright", true),
            vec![PathBuf::from(&home).join(".cache/ms-playwright"), mac.clone()]
        );
        assert_eq!(
            LocalHostProber::browsers_dir_list("/srv/pw", true),
            vec![PathBuf::from("/srv/pw"), mac.clone()]
        );
        assert_eq!(
            LocalHostProber::browsers_dir_list("Library/Caches/ms-playwright", true),
            vec![mac.clone()]
        );
        assert_eq!(
            LocalHostProber::browsers_dir_list(".cache/ms-playwright", false),
            vec![PathBuf::from(&home).join(".cache/ms-playwright")]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
