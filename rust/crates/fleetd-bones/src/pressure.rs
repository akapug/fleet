
use crate::clock::{Body, Ctx, Mount, Outcome};
use crate::settings::{file_values, value};
use crate::stack_pass::look::{user_manager, Roots};
use crate::Bones;
use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_no_follow, replace_atomic, replace_unsynced, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::dumps_value;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

pub const CORES_TICK: &str = "timer:kernel:tick:pressure-cores";
pub const MEMORY_TICK: &str = "timer:kernel:tick:pressure-memory";
pub const MAX_GAP_S: f64 = 180.0;
pub const CORES_STATE: &str = "pressure-watch-cores.json";
/// The memory ring: one JSONL row per sample, appended each tick and trimmed only past `bones.pressure.memory_ring_max_bytes`.
pub const MEMORY_RING: &str = "memory-ring.jsonl";
pub const MEMORY_EVENTS: [&str; 7] = ["low", "high", "max", "oom", "oom_kill", "oom_group_kill", "sock_throttled"];
const UNIT: &str = "agents.slice";
/// How far back a torn ring tail is scanned for its last newline before the whole file is given up as unusable.
const TAIL_SCAN: u64 = 1 << 16;
const LOCK: &str = ".lock";
const STATE_MAX: u64 = 4 << 20;
const PROCS_MAX: u64 = 16 << 20;
const EVENTS_MAX: u64 = 64 << 10;

fn safe_duration_secs(secs: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| v.is_number()).and_then(Value::as_f64)
}

#[derive(Clone, Debug)]
pub struct Knobs {
    pub enabled: bool,
    pub busy: f64,
    pub sustain_s: f64,
    pub clear: f64,
    pub clear_s: f64,
}

/// The settings both ticks read, from the live settings file at each run.
#[derive(Clone, Debug)]
pub struct PressureSettings {
    pub enabled: bool,
    pub cores: Knobs,
    pub cores_sample_s: f64,
    pub memory_sample_s: f64,
    pub memory_top: usize,
    pub memory_ring_h: f64,
    pub memory_ring_max_bytes: u64,
    pub memory_ring_trim_to_pct: u64,
}

/// Whether CPU core-pressure watch is enabled.
const CORES_ENABLED: bool = true;
/// CPU utilization percent above which cores read busy.
const CORES_BUSY_PCT: f64 = 95.0;
/// Seconds CPU must stay busy before firing core-pressure alarm.
const CORES_SUSTAIN_S: f64 = 30.0;
/// CPU utilization percent below which core-pressure alarm clears.
const CORES_CLEAR_PCT: f64 = 80.0;
/// Seconds CPU must stay below clear threshold before clearing alarm.
const CORES_CLEAR_S: f64 = 30.0;
/// Hours of samples kept in the memory ring.
const MEMORY_RING_H: f64 = 6.0;
/// Maximum byte size of the memory ring JSONL file before trimming.
const MEMORY_RING_MAX_BYTES: u64 = 2_097_152;
/// Target percent of max bytes kept when trimming the memory ring.
const MEMORY_RING_TRIM_TO_PCT: u64 = 75;
/// Seconds between CPU core-pressure samples.
const CORES_SAMPLE_S: f64 = 5.0;
/// The oldest the cores record gets under a load that stays the same: its reader (planner lanes.rs) takes it for
/// [`MAX_GAP_S`], and a release's next front steps on from it.
const CORES_KEEP_S: f64 = 30.0;
/// Seconds between memory-ring samples.
const MEMORY_SAMPLE_S: f64 = 10.0;

const MEMORY_TOP: usize = 5;

impl PressureSettings {
    pub fn read(values: &Map<String, Value>) -> Result<PressureSettings, String> {
        let get = |key: &str| value(values, key);
        let flag = |key: &str| get(key).map(|v| v.as_bool().unwrap_or_default());
        let busy = CORES_BUSY_PCT;
        Ok(PressureSettings {
            enabled: flag("bones.pressure.enabled")?,
            cores: Knobs {
                enabled: CORES_ENABLED,
                busy,
                sustain_s: CORES_SUSTAIN_S,
                clear: CORES_CLEAR_PCT.min(busy),
                clear_s: CORES_CLEAR_S,
            },
            cores_sample_s: CORES_SAMPLE_S,
            memory_sample_s: MEMORY_SAMPLE_S,
            memory_top: MEMORY_TOP,
            memory_ring_h: MEMORY_RING_H,
            memory_ring_max_bytes: MEMORY_RING_MAX_BYTES,
            memory_ring_trim_to_pct: MEMORY_RING_TRIM_TO_PCT,
        })
    }

    pub fn load(state_root: &Path) -> Result<PressureSettings, String> {
        PressureSettings::read(&file_values(state_root))
    }
}

fn text(path: &Path, max: u64) -> Option<String> {
    read_no_follow(path, max, false).ok().map(|(b, _)| String::from_utf8_lossy(&b).into_owned())
}

/// Read a small regular procfs/cgroupfs file without following symlinks into `buf`, avoiding heap allocations and
/// skipping a redundant EOF `read(2)` when the first line is already complete (for single-line files like `statm`).
fn read_proc_line(path: &Path, buf: &mut [u8; 256]) -> Option<usize> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: procfs race — a process that exits between the cgroup walk and /proc/<pid>/statm read is skipped
    let mut file = open_no_follow(path, &mut opts, true).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut len = 0;
    while len < buf.len() {
        match file.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => {
                let end = len + n;
                let has_nl = buf[len..end].contains(&b'\n');
                len = end;
                if has_nl {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(len)
}

/// Read `cgroup.procs` into a reusable buffer without following symlinks. Empty files finish in one `read(2)` with
/// zero heap allocations; non-empty files are bounded by `PROCS_MAX` and parsed directly into `pids`.
fn read_cgroup_pids(path: &Path, buf: &mut Vec<u8>, pids: &mut Vec<u64>) {
    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: cgroupfs race — a transient slice that disappears between walk and cgroup.procs read is skipped
    let Ok(mut file) = open_no_follow(path, &mut opts, true) else {
        return;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return;
    }
    buf.clear();
    let mut chunk = [0u8; 4096];
    let mut total = 0u64;
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n as u64);
                if total > PROCS_MAX {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
    if buf.is_empty() {
        return;
    }
    // Match `text(...).and_then(|t| t.split_whitespace().map(str::parse::<u64>).collect::<Result<Vec<_>, _>>().ok())`:
    // if any whitespace-delimited token is not a valid u64, skip this file's pids atomically.
    let start_len = pids.len();
    for tok in buf.split(|b| b.is_ascii_whitespace()).filter(|t| !t.is_empty()) {
        let Ok(s) = std::str::from_utf8(tok) else {
            pids.truncate(start_len);
            return;
        };
        let Ok(pid) = s.parse::<u64>() else {
            pids.truncate(start_len);
            return;
        };
        pids.push(pid);
    }
}

/// Parse the 2nd whitespace-delimited u64 field (RSS in pages) from `/proc/<pid>/statm` bytes.
fn parse_statm_rss(bytes: &[u8]) -> Option<u64> {
    let mut fields = bytes.split(|b| b.is_ascii_whitespace()).filter(|f| !f.is_empty());
    let _size = fields.next()?;
    let rss = fields.next()?;
    std::str::from_utf8(rss).ok()?.parse::<u64>().ok()
}

pub fn host_cpu(proc: &Path) -> Option<(u64, u64)> {
    let mut buf = [0u8; 256];
    let n = read_proc_line(&proc.join("stat"), &mut buf)?;
    let raw = String::from_utf8_lossy(&buf[..n]);
    let mut words = raw.split('\n').next().unwrap_or_default().split_whitespace();
    if words.next() != Some("cpu") {
        return None;
    }
    let vals: Vec<&str> = words.take(8).collect();
    if vals.len() < 8 || !vals.iter().all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let vals: Vec<u64> = vals.iter().map(|w| w.parse().ok()).collect::<Option<_>>()?;
    let total: u64 = vals.iter().try_fold(0u64, |acc, &v| acc.checked_add(v))?;
    Some((total.saturating_sub(vals[3]).saturating_sub(vals[4]), total))
}

pub fn busy_pct(a: (f64, f64), b: Option<(u64, u64)>) -> Option<f64> {
    let (b0, b1) = b.map(|(x, y)| (x as f64, y as f64))?;
    if b1 <= a.1 || b0 < a.0 {
        return None;
    }
    Some((100.0 * (b0 - a.0) / (b1 - a.1)).min(100.0))
}

fn last_counters(state: &Map<String, Value>) -> Option<(Value, f64, f64, f64)> {
    let last = state.get("last")?.as_object()?;
    let (at, busy, total) = (num(last.get("at"))?, num(last.get("busy"))?, num(last.get("total"))?);
    Some((last["at"].clone(), at, busy, total))
}

pub fn cores_step(state: &mut Map<String, Value>, counters: Option<(u64, u64)>, now: f64, k: &Knobs) -> Option<&'static str> {
    let last = last_counters(state);
    let gap = last.as_ref().map(|l| now - l.1);
    if gap == Some(0.0) && counters.is_some() {
        return None;
    }
    let pct = match (&last, gap) {
        (Some(l), Some(g)) if 0.0 < g && g <= MAX_GAP_S => busy_pct((l.2, l.3), counters),
        _ => None,
    };
    if let Some((busy, total)) = counters {
        state.insert("last".into(), json!({"at": now, "busy": busy, "total": total}));
    }
    let Some(pct) = pct else {
        for key in ["pct", "pct_window", "pct_at"] {
            state.remove(key);
        }
        state.insert("run_since".into(), Value::Null);
        state.insert("clear_since".into(), Value::Null);
        return None;
    };
    let last_at = last.map(|l| l.0).unwrap_or(Value::Null);
    state.insert("pct".into(), json!(pct));
    state.insert("pct_window".into(), json!(gap));
    state.insert("pct_at".into(), json!(now));
    for (key, on) in [("run_since", pct >= k.busy), ("clear_since", pct < k.clear)] {
        let was = state.get(key).cloned();
        let next = if !on {
            Value::Null
        } else if num(was.as_ref()).is_some() {
            was.unwrap_or(Value::Null)
        } else {
            last_at.clone()
        };
        state.insert(key.into(), next);
    }
    let since = |key: &str, state: &Map<String, Value>| num(state.get(key));
    if let Some(ep) = state.get_mut("episode").and_then(Value::as_object_mut) {
        // Python's max(pct, peak): the peak as written when it is the greater, else pct.
        let peak = match ep.get("peak") {
            Some(p) if num(Some(p)).is_some_and(|v| v > pct) => p.clone(),
            _ => json!(pct),
        };
        ep.insert("peak".into(), peak);
        return since("clear_since", state).filter(|c| now - c >= k.clear_s).map(|_| "clear");
    }
    since("run_since", state).filter(|r| now - r >= k.sustain_s).map(|_| "fire")
}

fn load(path: &Path) -> Option<Map<String, Value>> {
    match read_no_follow(path, STATE_MAX, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Map::new()),
        Err(_) => None,
        Ok((bytes, _)) if bytes.iter().all(|b| *b == 0) => Some(Map::new()),
        Ok((bytes, _)) => match fleetd_infra::json::decode::<Value>(&bytes) {
            Ok(Value::Object(doc)) => Some(doc),
            _ => None,
        },
    }
}

fn page_size(proc: &Path) -> Option<u64> {
    const AT_PAGESZ: u64 = 6;
    let (raw, _) = read_no_follow(&proc.join("self").join("auxv"), 1 << 16, false).ok()?;
    raw.as_chunks::<16>().0.iter().find_map(|pair| {
        let key = u64::from_ne_bytes(pair[..8].try_into().ok()?);
        let val = u64::from_ne_bytes(pair[8..].try_into().ok()?);
        (key == AT_PAGESZ && val > 0).then_some(val)
    })
}

/// Decode Linux `st_dev` into `(major, minor)` matching `<sys/sysmacros.h>` without `libc`.
pub fn dev_major_minor(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major, minor)
}

/// Whether `/proc/self/mountinfo` mounts `dev` as `cgroup2`.
fn mountinfo_is_cgroup2(mountinfo: &str, dev: u64) -> bool {
    let (major, minor) = dev_major_minor(dev);
    let want = format!("{major}:{minor}");
    mountinfo.lines().any(|line| {
        let Some((left, right)) = line.split_once(" - ") else {
            return false;
        };
        left.split_whitespace().nth(2) == Some(want.as_str())
            && right.split_whitespace().next() == Some("cgroup2")
    })
}

/// Whether `path` resides on a real Linux `cgroup2` mount, cached per `st_dev`. Fails closed (`false`) so non-cgroup2
/// trees (tmpfs/ext4 test fixtures) always read every directory's `cgroup.procs`.
fn path_is_cgroup2(path: &Path, cache: &mut Option<(u64, bool)>) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let dev = meta.dev();
    if let Some((cached_dev, is_cg2)) = *cache {
        if cached_dev == dev {
            return is_cg2;
        }
    }
    let is_cg2 = text(Path::new("/proc/self/mountinfo"), STATE_MAX)
        .is_some_and(|raw| mountinfo_is_cgroup2(&raw, dev));
    *cache = Some((dev, is_cg2));
    is_cg2
}

pub fn is_slice_dir_name(name: Option<&std::ffi::OsStr>) -> bool {
    name.and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".slice"))
}

/// What a cores record says apart from its numbers: a busy share known, a run over the bar, a run under it, the event.
type CoresSaid = (bool, bool, bool, Option<&'static str>);

struct CoresHeld {
    state: Map<String, Value>,
    wrote_at: f64,
    said: CoresSaid,
}

pub struct Pressure {
    pub state_dir: PathBuf,
    pub roots: Roots,
    pub fleet: Option<PathBuf>,
    pub cores_sample_s: Option<f64>,
    pub memory_sample_s: Option<f64>,
    /// The cores arm's step as this process holds it, and what the record on the disk says of it.
    cores: Option<CoresHeld>,
    /// The ring's row count, known only from a trim's one read.
    ring_rows: Option<u64>,
    page: Option<u64>,
    /// Cached `(st_dev, is_cgroup2)` for `fleet_slice`, avoiding `/proc/self/mountinfo` reads on every tick.
    cgroup2_cache: Option<(u64, bool)>,
    pub report: Map<String, Value>,
}

impl Pressure {
    pub fn new(state_root: &Path, roots: Roots, fleet: Option<PathBuf>) -> Pressure {
        let page = page_size(Path::new("/proc"));
        Pressure { state_dir: state_root.join(".state"), roots, fleet, cores_sample_s: None, memory_sample_s: None, cores: None, ring_rows: None, page, cgroup2_cache: None, report: Map::new() }
    }

    // -- the cores arm ------------------------------------------------------------------------------------------------

    pub fn cores_tick(&mut self, now: f64, s: &PressureSettings) -> io::Result<Option<&'static str>> {
        if !s.enabled || !s.cores.enabled {
            return Ok(None);
        }
        let path = self.state_dir.join(CORES_STATE);
        std::fs::create_dir_all(&self.state_dir)?;
        let _held = match LockGuard::try_exclusive(&self.state_dir.join(format!("{CORES_STATE}{LOCK}"))) {
            Ok(held) => held,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.report.insert("cores".into(), json!("another pressure pass holds the record (sampling)"));
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let (held, wrote) = match self.cores.take() {
            Some(c) => (Some(c.state), Some((c.wrote_at, c.said))),
            None => (load(&path), None),
        };
        let Some(mut state) = held else {
            // A torn record is UNKNOWN, never calm: write nothing back (that would erase an open emergency) and say so, so
            // the next look reads it again.
            self.report.insert("cores".into(), json!("pressure record does not read; nothing written back this look"));
            return Ok(None);
        };
        let event = cores_step(&mut state, host_cpu(&self.roots.proc), now, &s.cores);
        let known = |key: &str| num(state.get(key)).is_some();
        let said = (known("pct"), known("run_since"), known("clear_since"), event);
        let wrote_at = match wrote {
            Some((at, was)) if was == said && (0.0..CORES_KEEP_S).contains(&(now - at)) => at,
            _ => {
                let body = dumps_value(&Value::Object(state.clone()), None, true) + "\n";
                replace_unsynced(&path, body.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| io::Error::other(e.to_string()))?;
                now
            }
        };
        self.report.insert("cores".into(), json!({"pct": state.get("pct"), "event": event}));
        self.cores = Some(CoresHeld { state, wrote_at, said });
        Ok(event)
    }

    // -- the memory ring ----------------------------------------------------------------------------------------------

    pub fn ring_path(&self) -> PathBuf {
        self.state_dir.join(MEMORY_RING)
    }

    fn fleet_slice(&self) -> Result<PathBuf, String> {
        if let Some(fleet) = &self.fleet {
            return Ok(fleet.clone());
        }
        user_manager(&self.roots).map(|m| m.join(UNIT)).ok_or_else(|| format!("no {UNIT} on this process's cgroup path"))
    }

    /// [(rss bytes, pid, comm)] of the `limit` biggest processes in the slice's cgroup tree, by RSS. A process that ends
    /// between the walk and the read is skipped, never a 0.
    pub fn top_procs(&mut self, fleet: &Path, limit: usize) -> Vec<(u64, u64, String)> {
        let cgroup2 = path_is_cgroup2(fleet, &mut self.cgroup2_cache);
        self.top_procs_with_cgroup2(fleet, limit, cgroup2)
    }

    fn top_procs_with_cgroup2(&self, fleet: &Path, limit: usize, cgroup2: bool) -> Vec<(u64, u64, String)> {
        let mut out = Vec::new();
        let Some(page) = self.page else { return out };
        if limit == 0 {
            return out;
        }
        // Check root directory's nlink: on POSIX/kernfs/tmpfs/ext4, nlink == 2 means strictly zero subdirectories,
        // skipping `read_dir` (which on kernfs enumerates ~40 virtual files per leaf cgroup). Filesystems that do not
        // track subdir counts report nlink == 1, which still traverses `read_dir`.
        // On a real Linux cgroup2 mount, systemd `.slice` units are interior containers (`systemd.slice(5)`) that hold
        // child `.scope`/`.service` units rather than processes directly, so empty `*.slice` leaves (`nlink == 2`) skip
        // both `PathBuf` allocation and `cgroup.procs` open/fstat/read/close while `.service`/`.scope` leaves are always read.
        let root_has_subdirs = std::fs::symlink_metadata(fleet).is_ok_and(|m| m.nlink() != 2);
        let root_is_slice = cgroup2 && is_slice_dir_name(fleet.file_name());
        let mut folders = vec![(fleet.to_path_buf(), root_has_subdirs, root_is_slice)];
        let mut procs_buf = Vec::with_capacity(4096);
        let mut pids = Vec::new();
        while let Some((folder, may_have_subdirs, is_slice)) = folders.pop() {
            if may_have_subdirs {
                if let Ok(entries) = std::fs::read_dir(&folder) {
                    for entry in entries.flatten() {
                        if entry.file_type().is_ok_and(|t| t.is_dir()) {
                            let sub_has_subdirs = entry.metadata().map(|m| m.nlink() != 2).unwrap_or(true);
                            let sub_is_slice = cgroup2 && is_slice_dir_name(Some(entry.file_name().as_os_str()));
                            if !sub_has_subdirs && sub_is_slice {
                                continue;
                            }
                            folders.push((entry.path(), sub_has_subdirs, sub_is_slice));
                        }
                    }
                }
            }
            if !is_slice {
                read_cgroup_pids(&folder.join("cgroup.procs"), &mut procs_buf, &mut pids);
            }
        }
        let mut statm_buf = [0u8; 256];
        let mut candidates: Vec<(u64, u64)> = Vec::with_capacity(pids.len());
        let mut proc_path = self.roots.proc.clone();
        let mut pid_str = String::with_capacity(20);
        for pid in pids {
            pid_str.clear();
            let _ = write!(&mut pid_str, "{pid}");
            proc_path.push(&pid_str);
            proc_path.push("statm");
            if let Some(n) = read_proc_line(&proc_path, &mut statm_buf) {
                if let Some(rss) = parse_statm_rss(&statm_buf[..n]) {
                    candidates.push((rss.saturating_mul(page), pid));
                }
            }
            proc_path.pop();
            proc_path.pop();
        }
        // `(rss_bytes, pid)` descending matches `(rss_bytes, pid, comm)` descending because every distinct process has a
        // unique `pid`. Reading `/proc/<pid>/comm` only for the top `limit` skips ~95% of procfs opens on busy slices.
        candidates.sort_unstable_by(|a, b| b.cmp(a));
        out.reserve(limit.min(candidates.len()));
        for (rss_bytes, pid) in candidates {
            if out.len() >= limit {
                break;
            }
            pid_str.clear();
            let _ = write!(&mut pid_str, "{pid}");
            proc_path.push(&pid_str);
            proc_path.push("comm");
            if let Some(comm) = text(&proc_path, 4096).map(|t| t.trim().to_owned()) {
                out.push((rss_bytes, pid, comm));
            }
            proc_path.pop();
            proc_path.pop();
        }
        out
    }

    /// One ring row: {at, slice, current, events {all seven}, top [{rss, pid, comm}]}, or None when the slice is not there.
    /// The events are the kernel's cumulative counters, so a reader differences two rows to see what grew.
    pub fn memory_row(&mut self, now: f64, s: &PressureSettings) -> Option<Value> {
        let fleet = match self.fleet_slice() {
            Ok(fleet) => fleet,
            Err(why) => {
                self.report.insert("memory".into(), json!(why));
                return None;
            }
        };
        let current = text(&fleet.join("memory.current"), 4096)
            .and_then(|t| t.trim().parse::<u64>().ok());
        let events = text(&fleet.join("memory.events"), EVENTS_MAX);
        let got: Map<String, Value> = events
            .as_deref()
            .unwrap_or_default()
            .lines()
            .filter_map(|line| match line.split_whitespace().collect::<Vec<_>>()[..] {
                [name, n] if n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty() => n.parse::<u64>().ok().map(|n| (name.to_owned(), json!(n))),
                _ => None,
            })
            .collect();
        let events: Map<String, Value> = match events {
            None => Map::new(),
            Some(_) => MEMORY_EVENTS.iter().map(|k| ((*k).to_owned(), got.get(*k).cloned().unwrap_or(Value::Null))).collect(),
        };
        let top: Vec<Value> = self.top_procs(&fleet, s.memory_top).into_iter().map(|(rss, pid, comm)| json!({"rss": rss, "pid": pid, "comm": comm})).collect();
        Some(json!({"at": (now * 1000.0).round() / 1000.0, "slice": fleet.display().to_string(), "current": current,
                    "events": events, "top": top}))
    }

    /// Cut a torn half-row off the tail -> the new size, or None when the last complete row's end cannot be proved. Every
    /// window is read whole; one that will not come back whole stops the scan. A file that reads whole and holds no
    /// newline holds no complete row, so it is cut to empty.
    fn repair_tail(file: &std::fs::File, size: u64) -> io::Result<Option<u64>> {
        let mut at = size;
        while at > 0 {
            let step = TAIL_SCAN.min(at);
            let start = at - step;
            let mut chunk = vec![0u8; step as usize];
            let mut got = 0usize;
            while got < chunk.len() {
                match file.read_at(&mut chunk[got..], start + got as u64) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            if got < chunk.len() {
                return Ok(None);
            }
            if let Some(cut) = chunk.iter().rposition(|b| *b == b'\n') {
                let end = start + cut as u64 + 1;
                file.set_len(end)?;
                return Ok(Some(end));
            }
            at = start;
        }
        file.set_len(0)?;
        Ok(Some(0))
    }

    /// Append under the ring lock; complete short writes or roll back a failed row. A tail that does not end in a newline is
    /// cut back to its last complete row first, never appended onto. -> (the file's size after it, the torn bytes dropped).
    fn append_row(path: &Path, row: &Value) -> io::Result<(u64, u64)> {
        let line = dumps_value(row, None, true) + "\n";
        let mut opts = OpenOptions::new();
        opts.read(true).append(true).create(true).mode(0o644);
        let mut file = open_no_follow(path, &mut opts, true)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        let mut start = meta.len();
        let mut repaired = 0;
        if start > 0 {
            let mut last = [0u8; 1];
            file.read_exact_at(&mut last, start - 1)?;
            if last[0] != b'\n' {
                let keep = Self::repair_tail(&file, start)?.ok_or_else(|| {
                    io::Error::other("the ring ends with an incomplete row and its last complete row would not read; sample not recorded")
                })?;
                repaired = start - keep;
                start = keep;
            }
        }
        if let Err(e) = file.write_all(line.as_bytes()) {
            file.set_len(start)?;
            return Err(e);
        }
        Ok((file.metadata()?.len(), repaired))
    }

    /// Stream the ring line by line: drop rows older than `memory_ring_h` hours, then drop the oldest until the kept
    /// window is at or under `low` bytes, and write the rest back in one rename. -> (rows kept, bytes written), or None
    /// when the ring cannot be opened as a regular file.
    fn trim_ring(path: &Path, now: f64, low: u64, s: &PressureSettings) -> io::Result<Option<(u64, u64)>> {
        let cut = now - s.memory_ring_h * 3600.0;
        let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let Ok(meta) = file.metadata() else { return Ok(None) };
        if !meta.is_file() {
            return Ok(None);
        }
        let mut kept: VecDeque<String> = VecDeque::new();
        let mut total: u64 = 0;
        let read = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
            if line.over_long {
                return;
            }
            let raw = line.bytes().strip_suffix(b"\r").unwrap_or(line.bytes());
            let Ok(row) = fleetd_infra::json::decode::<Value>(raw) else { return };
            if !(row.is_object() && num(row.get("at")).is_some_and(|at| at >= cut)) {
                return;
            }
            let encoded = dumps_value(&row, None, true) + "\n";
            total = total.saturating_add(encoded.len() as u64);
            kept.push_back(encoded);
            while total > low {
                let Some(dropped) = kept.pop_front() else { break };
                total = total.saturating_sub(dropped.len() as u64);
            }
        });
        if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
            fleetd_infra::fs::fadvise_dontneed(&file);
        }
        if read.is_err() {
            return Ok(None);
        }
        let mut body = Vec::with_capacity(usize::try_from(total).unwrap_or(0));
        for line in &kept {
            body.extend_from_slice(line.as_bytes());
        }
        replace_atomic(path, &body, ReplaceOptions { mode: 0o644 }).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Some((kept.len() as u64, total)))
    }

    /// Append one row to the ring, and trim it only when the append leaves it past its cap. -> the row, or None. A busy
    /// lock drops this sample, said and neither queued nor retried.
    pub fn memory_tick(&mut self, now: f64, s: &PressureSettings) -> Option<Value> {
        if !s.enabled {
            return None;
        }
        let row = self.memory_row(now, s)?;
        let path = self.ring_path();
        let cap = s.memory_ring_max_bytes;
        let low = ((u128::from(cap) * u128::from(s.memory_ring_trim_to_pct.min(100))) / 100) as u64;
        let lock = PathBuf::from(format!("{}{LOCK}", path.display()));
        let held = create_private_dirs(&self.state_dir).and_then(|()| LockGuard::try_exclusive(&lock));
        let Ok(_held) = held else {
            self.report.insert("memory".into(), json!("sample not recorded: the ring lock is busy or unavailable"));
            return Some(row);
        };
        let (size, repaired) = match Self::append_row(&path, &row) {
            Ok(got) => got,
            Err(e) => {
                let why = if e.to_string().is_empty() { format!("{:?}", e.kind()) } else { e.to_string() };
                self.report.insert("memory".into(), json!(format!("the ring would not write: {why}")));
                return Some(row);
            }
        };
        self.ring_rows = self.ring_rows.map(|n| n.saturating_add(1));
        let (mut trimmed, mut written) = (None, size);
        if size > cap {
            match Self::trim_ring(&path, now, low, s) {
                Err(e) => {
                    self.report.insert("memory".into(), json!(format!("the ring would not trim: {:?}", e.kind())));
                    return Some(row);
                }
                Ok(Some((rows, bytes))) => {
                    (trimmed, written) = (Some(rows), bytes);
                    self.ring_rows = Some(rows);
                }
                Ok(None) => {}
            }
        }
        self.report.insert("memory".into(), json!({"at": row["at"], "current": row["current"], "rows": self.ring_rows,
            "bytes": size, "trimmed": trimmed, "written": written, "repaired": repaired}));
        Some(row)
    }
}

pub type Held = Arc<Mutex<Pressure>>;

#[derive(Clone, Copy)]
enum Arm {
    Cores,
    Memory,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsStamp {
    Absent,
    File(u64, u64, u64, i64, i64, i64, i64),
}

struct Tick {
    arm: Arm,
    held: Held,
    state_root: PathBuf,
    /// Last racy-clean `settings.json` stat key and parsed `PressureSettings`, avoiding re-reading ~50 KB on every 10s tick.
    cached: Option<(SettingsStamp, PressureSettings)>,
}

impl Tick {
    fn load_settings(&mut self, now: f64) -> Result<PressureSettings, String> {
        let path = self.state_root.join("settings.json");
        let stat = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => {
                let stamp = SettingsStamp::File(
                    m.dev(),
                    m.ino(),
                    m.size(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                );
                let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
                    .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
                Some((stamp, now - changed >= fleetd_infra::filecache::RACY_S))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some((SettingsStamp::Absent, true)),
            _ => None,
        };
        if let Some((stamp, true)) = stat {
            if let Some((held_stamp, s)) = &self.cached {
                if *held_stamp == stamp {
                    return Ok(s.clone());
                }
            }
        }
        let s = PressureSettings::load(&self.state_root)?;
        if let Some((stamp, true)) = stat {
            self.cached = Some((stamp, s.clone()));
        } else {
            self.cached = None;
        }
        Ok(s)
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let s = match self.load_settings(now) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        let mut p = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let (every, outcome) = match self.arm {
            Arm::Cores => (p.cores_sample_s.unwrap_or(s.cores_sample_s), match p.cores_tick(now, &s) {
                Ok(_) if p.report.get("cores").is_some_and(Value::is_object) => Outcome::Changed,
                Ok(_) => Outcome::Unchanged,
                Err(e) => Outcome::Failed(format!("the cores record did not write: {e}")),
            }),
            Arm::Memory => (p.memory_sample_s.unwrap_or(s.memory_sample_s), match p.memory_tick(now, &s) {
                Some(_) if p.report.get("memory").is_some_and(Value::is_object) => Outcome::Changed,
                _ => Outcome::Unchanged,
            }),
        };
        ctx.wake_in(safe_duration_secs(every));
        outcome
    }
}

pub fn mount(bones: &Bones, roots: Roots) -> Result<Held, String> {
    mount_with(bones, Pressure::new(bones.state_root(), roots, None))
}

/// Mount both ticks over `pressure` (a test hands its own roots and slice).
pub fn mount_with(bones: &Bones, pressure: Pressure) -> Result<Held, String> {
    let s = PressureSettings::load(bones.state_root())?;
    let cores_every = pressure.cores_sample_s.unwrap_or(s.cores_sample_s);
    let mem_every = pressure.memory_sample_s.unwrap_or(s.memory_sample_s);
    let held: Held = Arc::new(Mutex::new(pressure));
    for (id, arm, every, doc) in [
        (CORES_TICK, Arm::Cores, cores_every, "the host's busy cores, stepped into .state/pressure-watch-cores.json"),
        (MEMORY_TICK, Arm::Memory, mem_every, "agents.slice's memory, its events and its top processes, one row into .state/memory-ring.jsonl"),
    ] {
        let body = Tick { arm, held: Arc::clone(&held), state_root: bones.state_root().to_path_buf(), cached: None };
        bones.mount(id, Mount { inputs: Vec::new(), due_in: Some(safe_duration_secs(every)), at_start: false, doc: doc.into(), body: Box::new(body) })?;
    }
    Ok(held)
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn host_cpu_does_not_panic_on_u64_sum_overflow() {
        let dir = std::env::temp_dir().join(format!("g5-pressure-cpu-ovf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stat"), format!("cpu {} 1 0 0 0 0 0 0\n", u64::MAX)).unwrap();
        let got = host_cpu(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, None);
    }

    #[test]
    fn top_procs_does_not_panic_on_rss_mul_overflow() {
        let dir = std::env::temp_dir().join(format!("g5-pressure-rss-ovf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proc = dir.join("proc");
        let fleet = dir.join("agents.slice");
        std::fs::create_dir_all(proc.join("42")).unwrap();
        std::fs::create_dir_all(&fleet).unwrap();
        std::fs::write(fleet.join("cgroup.procs"), "42\n").unwrap();
        std::fs::write(proc.join("42").join("statm"), format!("0 {} 0 0 0 0 0\n", u64::MAX)).unwrap();
        std::fs::write(proc.join("42").join("comm"), "bigproc\n").unwrap();
        let mut p = Pressure::new(&dir, Roots { proc, sys: dir.join("sys") }, Some(fleet.clone()));
        p.page = Some(4096);
        let top = p.top_procs(&fleet, 5);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].0, u64::MAX);
    }

    #[test]
    fn memory_tick_does_not_panic_on_cap_mul_overflow() {
        let dir = std::env::temp_dir().join(format!("g5-pressure-cap-ovf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fleet = dir.join("agents.slice");
        std::fs::create_dir_all(&fleet).unwrap();
        std::fs::write(fleet.join("memory.current"), "1024\n").unwrap();
        std::fs::write(fleet.join("memory.events"), "low 0\nhigh 0\n").unwrap();
        let mut p = Pressure::new(&dir, Roots { proc: dir.join("proc"), sys: dir.join("sys") }, Some(fleet));
        let s = PressureSettings {
            enabled: true,
            cores: Knobs { enabled: false, busy: 80.0, sustain_s: 60.0, clear: 50.0, clear_s: 60.0 },
            cores_sample_s: 5.0,
            memory_sample_s: 10.0,
            memory_top: 5,
            memory_ring_h: 24.0,
            memory_ring_max_bytes: u64::MAX,
            memory_ring_trim_to_pct: 50,
        };
        let row = p.memory_tick(1_700_000_000.0, &s);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(row.is_some());
    }

    #[test]
    fn host_cpu_reads_first_line_when_proc_stat_exceeds_4kib() {
        let dir = std::env::temp_dir().join(format!("g5-pressure-big-stat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proc = dir.join("proc");
        std::fs::create_dir_all(&proc).unwrap();
        let mut body = String::from("cpu  100 20 30 400 50 0 0 0 0 0\n");
        for i in 0..128 {
            body.push_str(&format!("cpu{i} 10000 2000 3000 40000 5000 0 100 0 0 0\n"));
        }
        body.push_str("intr 0 0 0 0 0 0 0 0\n");
        assert!(body.len() > 4096, "fixture must exceed 4 KiB: {}", body.len());
        std::fs::write(proc.join("stat"), &body).unwrap();
        assert_eq!(host_cpu(&proc), Some((150, 600)));

        let mut p = Pressure::new(&dir, Roots { proc: proc.clone(), sys: dir.join("sys") }, None);
        let s = PressureSettings {
            enabled: true,
            cores: Knobs { enabled: true, busy: 80.0, sustain_s: 60.0, clear: 50.0, clear_s: 60.0 },
            cores_sample_s: 5.0,
            memory_sample_s: 10.0,
            memory_top: 5,
            memory_ring_h: 24.0,
            memory_ring_max_bytes: 1 << 20,
            memory_ring_trim_to_pct: 50,
        };
        assert_eq!(p.cores_tick(1_700_000_000.0, &s).unwrap(), None);
        body = body.replacen("cpu  100 20 30 400 50 0 0 0 0 0\n", "cpu  125 20 30 475 50 0 0 0 0 0\n", 1);
        std::fs::write(proc.join("stat"), &body).unwrap();
        assert_eq!(p.cores_tick(1_700_000_005.0, &s).unwrap(), None);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".state").join(CORES_STATE)).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(saved["pct"], json!(25.0));
        assert_eq!(saved["pct_at"], json!(1_700_000_005.0));
    }

    fn cores_only() -> PressureSettings {
        PressureSettings {
            enabled: true,
            cores: Knobs { enabled: true, busy: 80.0, sustain_s: 60.0, clear: 50.0, clear_s: 60.0 },
            cores_sample_s: 5.0,
            memory_sample_s: 10.0,
            memory_top: 5,
            memory_ring_h: 24.0,
            memory_ring_max_bytes: 1 << 20,
            memory_ring_trim_to_pct: 50,
        }
    }

    #[test]
    fn an_empty_record_is_not_known_and_starts_anew_while_a_torn_one_is_left() {
        let dir = std::env::temp_dir().join(format!("g5-cores-empty-{}", std::process::id()));
        for (left, anew) in [("", true), ("\0\0\0\0", true), ("{\"last\": {\"at\"", false)] {
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join(".state").join(CORES_STATE);
            std::fs::create_dir_all(dir.join("proc")).unwrap();
            std::fs::create_dir_all(dir.join(".state")).unwrap();
            std::fs::write(dir.join("proc/stat"), "cpu  100 0 0 900 0 0 0 0 0 0\n").unwrap();
            std::fs::write(&path, left).unwrap();
            let mut p = Pressure::new(&dir, Roots { proc: dir.join("proc"), sys: dir.join("sys") }, None);
            assert_eq!(p.cores_tick(1_700_000_000.0, &cores_only()).unwrap(), None);
            let now = std::fs::read_to_string(&path).unwrap();
            let doc: Option<Value> = serde_json::from_str(&now).ok();
            assert_eq!(doc.is_some_and(|d| d["last"]["busy"] == json!(100) && d.get("pct").is_none()), anew, "left {left:?}, then {now:?}");
            assert!(anew || now == left, "a torn record is never written over: {now:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_steady_load_writes_the_record_a_few_times_a_minute_and_a_change_at_once() {
        let dir = std::env::temp_dir().join(format!("g5-cores-steady-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proc")).unwrap();
        let path = dir.join(".state").join(CORES_STATE);
        let mut p = Pressure::new(&dir, Roots { proc: dir.join("proc"), sys: dir.join("sys") }, None);
        let (mut busy, mut idle, mut writes, mut was) = (0u64, 0u64, 0, None);
        let mut look = |p: &mut Pressure, n: u64, share: u64| {
            busy += share;
            idle += 100 - share;
            std::fs::write(dir.join("proc/stat"), format!("cpu  {busy} 0 0 {idle} 0 0 0 0 0 0\n")).unwrap();
            let at = 1_700_000_000.0 + 5.0 * n as f64;
            p.cores_tick(at, &cores_only()).unwrap();
            let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let stamp = doc["last"]["at"].as_f64();
            let wrote = was != stamp;
            writes += usize::from(wrote);
            was = stamp;
            assert!(at - stamp.unwrap() <= 30.0, "the record is {} s old", at - stamp.unwrap());
            (wrote, writes, doc)
        };
        for n in 0..25 {
            look(&mut p, n, 10 + n % 3);
        }
        let (_, steady, _) = look(&mut p, 25, 10);
        assert!(steady <= 7, "{steady} writes in 26 looks of a steady load");
        let (wrote, _, doc) = look(&mut p, 26, 95);
        assert!(wrote && doc["pct"] == json!(95.0), "a load over the bar is written at once: {doc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trim_ring_streams_and_trims_ring_over_ring_max() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let dir = std::env::temp_dir().join(format!("g5-pressure-ring-overcap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("memory-ring.jsonl");
        let s = PressureSettings {
            enabled: true,
            cores: Knobs { enabled: false, busy: 80.0, sustain_s: 60.0, clear: 50.0, clear_s: 60.0 },
            cores_sample_s: 5.0,
            memory_sample_s: 10.0,
            memory_top: 5,
            memory_ring_h: 24.0,
            memory_ring_max_bytes: 1 << 20,
            memory_ring_trim_to_pct: 50,
        };
        let mut f = std::fs::File::create(&path).unwrap();
        f.set_len((2 << 20) + 1).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        writeln!(f, "\n{}", json!({"at": 1_700_000_000, "rss_mb": 128})).unwrap();
        drop(f);
        let got = Pressure::trim_ring(&path, 1_700_000_005.0, 512 << 10, &s).unwrap();
        let trimmed_len = std::fs::metadata(&path).unwrap().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_some(), "trim_ring over 2*memory_ring_max_bytes must stream and trim, never return Ok(None)");
        assert_eq!(got.unwrap().0, 1);
        assert!(trimmed_len < 1024, "ring was not trimmed: {trimmed_len}");
    }

    #[test]
    fn mountinfo_detects_cgroup2_and_rejects_tmpfs_and_ext4() {
        let sample = "\
29 24 0:30 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:4 - cgroup2 cgroup2 rw,nsdelegate,memory_recursiveprot\n\
31 24 0:65 / /tmp rw,nosuid,nodev shared:7 - tmpfs tmpfs rw,inode64\n\
35 1 259:4 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p4 rw\n\
malformed line without separator\n";
        assert!(mountinfo_is_cgroup2(sample, 30));
        assert!(!mountinfo_is_cgroup2(sample, 65));
        assert!(!mountinfo_is_cgroup2(sample, 66308));
        assert!(!mountinfo_is_cgroup2(sample, 999999));
    }

    #[test]
    fn cgroup2_skips_empty_leaf_slices_while_reading_services_and_active_scopes() {
        let dir = std::env::temp_dir().join(format!("g5-pressure-cg2-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proc = dir.join("proc");
        let fleet = dir.join("agents.slice");
        std::fs::create_dir_all(&proc).unwrap();
        std::fs::create_dir_all(&fleet).unwrap();

        // Leaf .service directly under agents.slice (nlink == 2) MUST be read in both modes.
        let svc = fleet.join("helper.service");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(svc.join("cgroup.procs"), "101\n").unwrap();
        // Active .slice (nlink > 2) with child .scope MUST descend and read .scope/cgroup.procs.
        let scope = fleet.join("agents-seat.slice").join("fleet-call-1.scope");
        std::fs::create_dir_all(&scope).unwrap();
        std::fs::write(scope.join("cgroup.procs"), "202\n").unwrap();
        // Empty leaf agents-pid*.slice (nlink == 2) with synthetic pid: read when cgroup2=false, pruned when cgroup2=true.
        let leaf_slice = fleet.join("agents-pid999.slice");
        std::fs::create_dir_all(&leaf_slice).unwrap();
        std::fs::write(leaf_slice.join("cgroup.procs"), "303\n").unwrap();

        for (pid, pages, name) in [(101u64, 500u64, "svc"), (202, 800, "scope"), (303, 900, "leafslice")] {
            let pdir = proc.join(pid.to_string());
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(pdir.join("statm"), format!("{} {} 0 0 0 0 0\n", pages * 2, pages)).unwrap();
            std::fs::write(pdir.join("comm"), format!("{name}\n")).unwrap();
        }

        let mut p = Pressure::new(&dir, Roots { proc, sys: dir.join("sys") }, Some(fleet.clone()));
        p.page = Some(4096);

        // Non-cgroup2 (tmpfs/ext4 fixtures): reads all 3 pids including leaf .slice.
        let non_cg2: Vec<u64> = p.top_procs_with_cgroup2(&fleet, 5, false).into_iter().map(|(_, pid, _)| pid).collect();
        assert_eq!(non_cg2, vec![303, 202, 101]);

        // Real cgroup2: skips *.slice cgroup.procs (pruning empty leaf slices) while reading .service and .scope.
        let cg2: Vec<u64> = p.top_procs_with_cgroup2(&fleet, 5, true).into_iter().map(|(_, pid, _)| pid).collect();
        assert_eq!(cg2, vec![202, 101]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
