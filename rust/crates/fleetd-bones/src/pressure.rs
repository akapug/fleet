//! The host's pinned cores and agents.slice's memory, recorded at rest by duty 5's clock: gen3 fleetd/bones/pressure.py
//! (8262f656f1, 368 lines), moved here line for line. It replaced gen 1's minute `fleet-pressure-watch` timer.
//!
//!   tick `pressure-cores`   every `pressurewatch.cores_sample_s`: one /proc/stat read stepped through gen 1's
//!                           `cores_step` on gen 1's record (`<fleet global>/.state/pressure-watch-cores.json`) under gen 1's
//!                           lock, taken without waiting. The capacity reader reads that record as the hub's busy share.
//!                           The clock never opens or closes an emergency.
//!   tick `pressure-memory`  every `bones.pressure.memory_sample_s`: agents.slice's memory.current, every counter of its
//!                           memory.events and the `bones.pressure.memory_top` biggest processes by RSS in the slice, one
//!                           row appended to `<fleet global>/.state/memory-ring.jsonl`, trimmed only past its cap.
//!
//! gen3's third arm (`pressure-stall`) started the retired `fleet-pressure-watch.service` and was removed with no
//! successor (gen3 c51563298d); machine pressure is judged by the stack board's hub layer (stack_pass/hub.rs).
//!
//! gen3's known defects, each a case of blackbox/05-bones-timers/pressure/cases.json or a test in tests/pressure.rs:
//!   642e1c61dd a torn record read as {} erased an open emergency: a record that does not read is UNKNOWN, nothing is
//!              written back. The record is kept as the object it read, so a key this port does not name (gen 1's
//!              `late`, an `episode`) is written back as it was.
//!   e67273fcd6 the ring was read and rewritten whole every tick (330 MB/h): a tick appends its one row.
//!   f7e9fb0396 a short write is completed, a failed one rolled back; the trim is one suffix copy.
//!   7a00e882a9 / 7917a32d86 / 168536a586 a torn ring tail is cut back to its last complete row, the scan proving each
//!              window it reads; a tail it cannot prove is refused, never cut.

use crate::clock::{Body, Ctx, Mount, Outcome};
use crate::settings::{file_values, value};
use crate::stack_pass::look::{user_manager, Roots};
use crate::Bones;
use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::dumps_value;
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

pub const CORES_TICK: &str = "timer:kernel:tick:pressure-cores";
pub const MEMORY_TICK: &str = "timer:kernel:tick:pressure-memory";
/// Gen 1's MAX_GAP_S: past three minutes between two reads nothing proves a run held.
pub const MAX_GAP_S: f64 = 180.0;
pub const CORES_STATE: &str = "pressure-watch-cores.json";
/// The memory ring: one JSONL row per sample, appended each tick and trimmed only past `bones.pressure.memory_ring_max_bytes`.
pub const MEMORY_RING: &str = "memory-ring.jsonl";
/// gen3 slicelimits.py `MEMORY_EVENTS`: every memory.events counter a row carries (an absent one is null, never 0).
pub const MEMORY_EVENTS: [&str; 7] = ["low", "high", "max", "oom", "oom_kill", "oom_group_kill", "sock_throttled"];
/// gen3 slicelimits.py `UNIT`.
const UNIT: &str = "agents.slice";
/// How far back a torn ring tail is scanned for its last newline before the whole file is given up as unusable.
const TAIL_SCAN: u64 = 1 << 16;
/// gen3 ledgerfile.py `LOCK_SUFFIX`; gen 1's record lock uses the same suffix.
const LOCK: &str = ".lock";
const STATE_MAX: u64 = 4 << 20;
const PROCS_MAX: u64 = 16 << 20;
const EVENTS_MAX: u64 = 64 << 10;

fn safe_duration_secs(secs: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

/// gen3 `_num`: a JSON number, never a bool.
fn num(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| v.is_number()).and_then(Value::as_f64)
}

/// The cores arm's knobs (gen3 `Pressure.knobs`).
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

impl PressureSettings {
    pub fn read(values: &Map<String, Value>) -> Result<PressureSettings, String> {
        let get = |key: &str| value(values, key);
        let num = |key: &str| get(key).map(|v| v.as_f64().unwrap_or_default());
        let flag = |key: &str| get(key).map(|v| v.as_bool().unwrap_or_default());
        let count = |key: &str| get(key).map(|v| v.as_u64().unwrap_or_default());
        let busy = num("pressurewatch.cores_busy_pct")?;
        Ok(PressureSettings {
            enabled: flag("bones.pressure.enabled")?,
            cores: Knobs {
                enabled: flag("pressurewatch.cores_enabled")?,
                busy,
                sustain_s: num("pressurewatch.cores_sustain_s")?,
                clear: num("pressurewatch.cores_clear_pct")?.min(busy),
                clear_s: num("pressurewatch.cores_clear_s")?,
            },
            cores_sample_s: num("pressurewatch.cores_sample_s")?,
            memory_sample_s: num("bones.pressure.memory_sample_s")?,
            memory_top: count("bones.pressure.memory_top")? as usize,
            memory_ring_h: num("bones.pressure.memory_ring_h")?,
            memory_ring_max_bytes: count("bones.pressure.memory_ring_max_bytes")?,
            memory_ring_trim_to_pct: count("bones.pressure.memory_ring_trim_to_pct")?,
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

/// (busy, total) jiffies since boot from /proc/stat's `cpu` line, or None (gen 1's host_cpu).
/// Reads only the first line so multi-core hosts whose whole `/proc/stat` exceeds 4 KiB still read.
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

/// gen3 `busy_pct`: the busy share between two (busy, total) readings, or None.
pub fn busy_pct(a: (f64, f64), b: Option<(u64, u64)>) -> Option<f64> {
    let (b0, b1) = b.map(|(x, y)| (x as f64, y as f64))?;
    if b1 <= a.1 || b0 < a.0 {
        return None;
    }
    Some((100.0 * (b0 - a.0) / (b1 - a.1)).min(100.0))
}

/// gen3 `_last_counters`: the last reading's (at, busy, total) and its `at` as written, when all three are numbers.
fn last_counters(state: &Map<String, Value>) -> Option<(Value, f64, f64, f64)> {
    let last = state.get("last")?.as_object()?;
    let (at, busy, total) = (num(last.get("at"))?, num(last.get("busy"))?, num(last.get("total"))?);
    Some((last["at"].clone(), at, busy, total))
}

/// Gen 1's `cores_step`, moved unchanged: move the hot run and the clear run by one sample -> "fire", "clear" or None.
/// `state` is the record as it read, so every key this step does not name is kept.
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

/// gen3 `_load`: gen 1's record, {} when it is not there, None when it is there and does not read as an object.
fn load(path: &Path) -> Option<Map<String, Value>> {
    match read_no_follow(path, STATE_MAX, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Map::new()),
        Err(_) => None,
        Ok((bytes, _)) => match fleetd_infra::json::decode::<Value>(&bytes) {
            Ok(Value::Object(doc)) => Some(doc),
            _ => None,
        },
    }
}

/// The page size /proc's statm counts in, from this process's auxiliary vector (AT_PAGESZ, gen3 `os.sysconf("SC_PAGE_SIZE")`).
fn page_size(proc: &Path) -> Option<u64> {
    const AT_PAGESZ: u64 = 6;
    let (raw, _) = read_no_follow(&proc.join("self").join("auxv"), 1 << 16, false).ok()?;
    raw.as_chunks::<16>().0.iter().find_map(|pair| {
        let key = u64::from_ne_bytes(pair[..8].try_into().ok()?);
        let val = u64::from_ne_bytes(pair[8..].try_into().ok()?);
        (key == AT_PAGESZ && val > 0).then_some(val)
    })
}

/// The at-rest owner of the cores arm and the memory ring (gen3 `Pressure`). `fleet` overrides agents.slice's dir.
pub struct Pressure {
    pub state_dir: PathBuf,
    pub roots: Roots,
    pub fleet: Option<PathBuf>,
    /// The ring's row count, known only from a trim's one read.
    ring_rows: Option<u64>,
    page: Option<u64>,
    /// What each arm last did (gen3 `report`): `cores` and `memory`, each a reading or the words for why not.
    pub report: Map<String, Value>,
}

impl Pressure {
    pub fn new(state_root: &Path, roots: Roots, fleet: Option<PathBuf>) -> Pressure {
        // The page size is this process's own (gen3 `os.sysconf`), whatever proc tree the readings come from.
        let page = page_size(Path::new("/proc"));
        Pressure { state_dir: state_root.join(".state"), roots, fleet, ring_rows: None, page, report: Map::new() }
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
        let Some(mut state) = load(&path) else {
            // A torn record is UNKNOWN, never calm: write nothing back (that would erase an open emergency) and say so, so
            // the next look reads it again.
            self.report.insert("cores".into(), json!("pressure record does not read; nothing written back this look"));
            return Ok(None);
        };
        let event = cores_step(&mut state, host_cpu(&self.roots.proc), now, &s.cores);
        let body = dumps_value(&Value::Object(state.clone()), None, true) + "\n";
        replace_atomic(&path, body.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| io::Error::other(e.to_string()))?;
        self.report.insert("cores".into(), json!({"pct": state.get("pct"), "event": event}));
        Ok(event)
    }

    // -- the memory ring ----------------------------------------------------------------------------------------------

    pub fn ring_path(&self) -> PathBuf {
        self.state_dir.join(MEMORY_RING)
    }

    /// gen3 slicelimits.py `fleet_slice`: agents.slice, found from this process's own unified cgroup line.
    fn fleet_slice(&self) -> Result<PathBuf, String> {
        if let Some(fleet) = &self.fleet {
            return Ok(fleet.clone());
        }
        user_manager(&self.roots).map(|m| m.join(UNIT)).ok_or_else(|| format!("no {UNIT} on this process's cgroup path"))
    }

    /// [(rss bytes, pid, comm)] of the `limit` biggest processes in the slice's cgroup tree, by RSS. A process that ends
    /// between the walk and the read is skipped, never a 0.
    pub fn top_procs(&self, fleet: &Path, limit: usize) -> Vec<(u64, u64, String)> {
        let mut out = Vec::new();
        let Some(page) = self.page else { return out };
        if limit == 0 {
            return out;
        }
        // Check root directory's nlink: on POSIX/kernfs/tmpfs/ext4, nlink == 2 means strictly zero subdirectories,
        // skipping `read_dir` (which on kernfs enumerates ~40 virtual files per leaf cgroup). Filesystems that do not
        // track subdir counts report nlink == 1, which still traverses `read_dir`.
        let root_has_subdirs = std::fs::symlink_metadata(fleet).is_ok_and(|m| m.nlink() != 2);
        let mut folders = vec![(fleet.to_path_buf(), root_has_subdirs)];
        let mut procs_buf = Vec::with_capacity(4096);
        let mut pids = Vec::new();
        while let Some((folder, may_have_subdirs)) = folders.pop() {
            if may_have_subdirs {
                if let Ok(entries) = std::fs::read_dir(&folder) {
                    for entry in entries.flatten() {
                        if entry.file_type().is_ok_and(|t| t.is_dir()) {
                            let sub_has_subdirs = entry.metadata().map(|m| m.nlink() != 2).unwrap_or(true);
                            folders.push((entry.path(), sub_has_subdirs));
                        }
                    }
                }
            }
            read_cgroup_pids(&folder.join("cgroup.procs"), &mut procs_buf, &mut pids);
        }
        let mut statm_buf = [0u8; 256];
        let mut candidates: Vec<(u64, u64)> = Vec::with_capacity(pids.len());
        let mut proc_path = self.roots.proc.clone();
        for pid in pids {
            proc_path.push(pid.to_string());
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
            proc_path.push(pid.to_string());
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
        // gen3 slicelimits.py `memory_events`: a file that does not read is {} (no counters at all); one that reads names
        // all seven, an absent counter null.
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

    /// The ring's one whole-file read: drop the rows older than `memory_ring_h` hours, then the oldest until the file is at or
    /// under `low` bytes, and write the rest back in one rename. -> (rows kept, bytes written), or None when it would not read.
    fn trim_ring(path: &Path, now: f64, low: u64, s: &PressureSettings) -> io::Result<Option<(u64, u64)>> {
        let cut = now - s.memory_ring_h * 3600.0;
        let ring_max = s.memory_ring_max_bytes.saturating_mul(2).clamp(1 << 20, 128 << 20);
        let Ok((raw, _)) = read_no_follow(path, ring_max, false) else { return Ok(None) };
        let lines: Vec<String> = String::from_utf8_lossy(&raw)
            .split_inclusive('\n')
            .filter_map(|line| fleetd_infra::json::decode::<Value>(line.trim_end_matches('\n').as_bytes()).ok())
            .filter(|row| row.is_object() && num(row.get("at")).is_some_and(|at| at >= cut))
            .map(|row| dumps_value(&row, None, true) + "\n")
            .collect();
        let mut total: u64 = lines.iter().map(|l| l.len() as u64).sum();
        let mut first = 0;
        while first < lines.len() && total > low {
            total -= lines[first].len() as u64;
            first += 1;
        }
        let kept = &lines[first..];
        replace_atomic(path, kept.concat().as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| io::Error::other(e.to_string()))?;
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
                Some((stamp, now - changed >= 2.0))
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
            Arm::Cores => (s.cores_sample_s, match p.cores_tick(now, &s) {
                Ok(_) if p.report.get("cores").is_some_and(Value::is_object) => Outcome::Changed,
                Ok(_) => Outcome::Unchanged,
                Err(e) => Outcome::Failed(format!("the cores record did not write: {e}")),
            }),
            Arm::Memory => (s.memory_sample_s, match p.memory_tick(now, &s) {
                Some(_) if p.report.get("memory").is_some_and(Value::is_object) => Outcome::Changed,
                _ => Outcome::Unchanged,
            }),
        };
        ctx.wake_in(safe_duration_secs(every));
        outcome
    }
}

/// Mount both ticks over the live /proc and cgroup tree, first due at their sample periods: gen3 `pressure.mount`.
pub fn mount(bones: &Bones, roots: Roots) -> Result<Held, String> {
    mount_with(bones, Pressure::new(bones.state_root(), roots, None))
}

/// Mount both ticks over `pressure` (a test hands its own roots and slice).
pub fn mount_with(bones: &Bones, pressure: Pressure) -> Result<Held, String> {
    let s = PressureSettings::load(bones.state_root())?;
    let held: Held = Arc::new(Mutex::new(pressure));
    for (id, arm, every, doc) in [
        (CORES_TICK, Arm::Cores, s.cores_sample_s, "the host's busy cores, stepped into .state/pressure-watch-cores.json"),
        (MEMORY_TICK, Arm::Memory, s.memory_sample_s, "agents.slice's memory, its events and its top processes, one row into .state/memory-ring.jsonl"),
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
}
