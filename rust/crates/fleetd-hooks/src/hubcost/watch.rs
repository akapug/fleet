
use fleetd_infra::filecache::FileStamp;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt;
use fleetd_bones::stack_pass::toolcall::AT_LINE_PCT;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use fleetd_infra::fs::{open_no_follow, read_no_follow, regular_files};
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;

use super::setting;

const MAX_TRAP_BYTES: u64 = 8192;
const MAX_PEND_BYTES: u64 = 64 * 1024;
const MAX_CGROUP_STAT_BYTES: u64 = 64 * 1024;
const MAX_CGROUP_PROCS_BYTES: u64 = 256 * 1024;
const MAX_STOP_GRACE_S: f64 = 3600.0;
const DEFAULT_PENDING_MAX: usize = 4096;
const MIN_PENDING_MAX: usize = 16;

/// Default `/proc` root for quiet-spin I/O reads; tests pass a fake root via [`pass_with_state`].
pub const PROC_ROOT: &str = "/proc";

struct BoundedMap<K, V> {
    map: HashMap<K, (u64, V)>,
    order: VecDeque<(u64, K)>,
    seq: u64,
}

impl<K, V> Default for BoundedMap<K, V> {
    fn default() -> Self {
        Self { map: HashMap::new(), order: VecDeque::new(), seq: 0 }
    }
}

impl<K: Eq + Hash + Clone, V> BoundedMap<K, V> {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key).map(|(_, v)| v)
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.map.get_mut(key).map(|(_, v)| v)
    }

    fn insert(&mut self, key: K, val: V, max_entries: usize) {
        self.seq = self.seq.wrapping_add(1);
        let s = self.seq;
        self.map.insert(key.clone(), (s, val));
        self.order.push_back((s, key));
        self.trim(max_entries);
    }

    fn trim(&mut self, max_entries: usize) {
        while self.map.len() > max_entries {
            let Some((s, k)) = self.order.pop_front() else {
                self.map.clear();
                break;
            };
            if self.map.get(&k).is_some_and(|(cur, _)| *cur == s) {
                self.map.remove(&k);
            }
        }
        let compact_bar = max_entries.saturating_mul(4).max(64);
        if self.order.len() > compact_bar {
            let map = &self.map;
            self.order.retain(|(s, k)| map.get(k).is_some_and(|(cur, _)| *cur == *s));
        }
    }

    fn remove(&mut self, key: &K) {
        self.map.remove(key);
    }

    fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.map.retain(|k, _| keep(k));
        let map = &self.map;
        self.order.retain(|(s, k)| map.get(k).is_some_and(|(cur, _)| *cur == *s));
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

#[derive(Clone, Debug)]
struct CachedPending {
    command: String,
    recorded_at: Option<f64>,
    keys: Vec<Value>,
    /// The rule read the whole call as commands `hub_cost.hub_only` names: their bound is `hub_cost.hub_only_cpu_s`.
    hub_only: bool,
    /// The rule let a tree walk run whose size it could not prove: the call is stopped at `hub_cost.walk_cpu_s`, however long it runs.
    walk: bool,
}

fn parse_pending_row(row: &Value) -> CachedPending {
    let command = row.get("command").and_then(Value::as_str).unwrap_or("").to_owned();
    let recorded_at = row
        .get("recorded_at")
        .and_then(Value::as_str)
        .and_then(UtcTimestamp::parse_rfc3339)
        .map(UtcTimestamp::as_unix_f64);
    let keys = row
        .get("keys")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let hub_only = row.get("hub_only").and_then(Value::as_bool).unwrap_or(false);
    let walk = row.get("walk").and_then(Value::as_bool).unwrap_or(false);
    CachedPending { command, recorded_at, keys, hub_only, walk }
}

#[derive(Clone, Debug)]
struct QuietAnchor {
    t: f64,
    used: i64,
    io: Option<(Vec<i64>, u64, u64)>,
}

#[derive(Clone, Debug)]
struct OpenCall {
    born: f64,
    age_known: bool,
    samples: VecDeque<(f64, i64)>,
    quiet: Option<QuietAnchor>,
    stand: Option<f64>,
}

impl OpenCall {
    fn new(now: f64, recorded_at: Option<f64>, wall: Option<f64>) -> Self {
        let age = recorded_at
            .filter(|t| t.is_finite())
            .map(|stamp| now - stamp)
            .unwrap_or(-1.0);
        let age_known = age >= 0.0;
        let back = age.max(wall.filter(|w| w.is_finite()).unwrap_or(0.0)).max(0.0);
        Self {
            born: now - back,
            age_known,
            samples: VecDeque::new(),
            quiet: None,
            stand: None,
        }
    }
}

/// Thread-local bounded stat-keyed cache and per-call sample history owned by the `hub-cost-watch` loop:
/// pending `.json` rows are immutable once written and trap files only change when the shell exits,
/// so caching by `(dev, ino, size, mtime, ctime)` avoids re-reading hundreds of unchanged files every `hub_cost.watch_s`,
/// while `open` holds each live call's rate-window samples and quiet-spin I/O anchor. Bounded to `hub_cost.pending_max`.
#[derive(Default)]
pub struct WatchCache {
    pending: BoundedMap<PathBuf, (FileStamp, Option<CachedPending>)>,
    traps: BoundedMap<PathBuf, (FileStamp, Option<TrapSaid>)>,
    open: BoundedMap<String, OpenCall>,
    /// Rows no process stands behind (the shell never started, or was killed and left its files), by when each is looked at next.
    resting: BoundedMap<PathBuf, f64>,
}

impl WatchCache {
    fn trim(&mut self, max_entries: usize) {
        self.pending.trim(max_entries);
        self.traps.trim(max_entries);
        self.open.trim(max_entries);
        self.resting.trim(max_entries);
    }

    fn read_pending(&mut self, path: &Path, max_entries: usize) -> Option<CachedPending> {
        let stamp = FileStamp::of_file(path)?;
        if let Some((cached_stamp, cached)) = self.pending.get(&path.to_path_buf()) {
            if *cached_stamp == stamp {
                return cached.clone();
            }
        }
        let parsed = read_no_follow(path, MAX_PEND_BYTES, false)
            .ok()
            .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
            .map(|row| parse_pending_row(&row));
        if FileStamp::of_file(path) == Some(stamp) {
            self.pending.insert(path.to_path_buf(), (stamp, parsed.clone()), max_entries);
        }
        parsed
    }

    fn read_trap(&mut self, path: &Path, max_entries: usize) -> Option<TrapSaid> {
        let key = path.to_path_buf();
        let Some(stamp) = FileStamp::of_file(path) else {
            self.traps.remove(&key);
            return None;
        };
        if let Some((cached_stamp, cached)) = self.traps.get(&key) {
            if *cached_stamp == stamp {
                return cached.clone();
            }
        }
        let parsed = read_trap(path);
        if FileStamp::of_file(path) == Some(stamp) {
            self.traps.insert(key, (stamp, parsed.clone()), max_entries);
        }
        parsed
    }

    fn retain_active(
        &mut self,
        live_pending: &HashSet<PathBuf>,
        live_traps: &HashSet<PathBuf>,
        live_open: &HashSet<String>,
    ) {
        self.pending.retain(|p| live_pending.contains(p));
        self.resting.retain(|p| live_pending.contains(p));
        self.traps.retain(|p| live_traps.contains(p));
        self.open.retain(|id| live_open.contains(id));
    }
}

pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";

fn num(settings: &BTreeMap<String, Value>, key: &str, default: f64) -> f64 {
    setting(settings, key).and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(default)
}

fn flag(settings: &BTreeMap<String, Value>, key: &str, default: bool) -> bool {
    setting(settings, key).and_then(Value::as_bool).unwrap_or(default)
}

fn int_min(settings: &BTreeMap<String, Value>, key: &str, default: usize, min: usize) -> usize {
    setting(settings, key)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
        })
        .map(|n| (n as usize).max(min))
        .unwrap_or(default)
}

/// What one [`pass`] did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WatchReport {
    /// Pending rows examined.
    pub examined: usize,
    /// Calls stopped this pass (SIGTERM sent; the grace kill is armed).
    pub stopped: usize,
    /// Calls whose files were reclaimed this pass.
    pub reclaimed: usize,
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TrapSaid {
    pub(crate) cgroup: Option<String>,
    pub(crate) start: Option<i64>,
    pub(crate) end: Option<i64>,
    pub(crate) cpu: Option<f64>,
    pub(crate) wall: Option<f64>,
    pub(crate) done: bool,
}

fn seconds_token(tok: &str) -> Option<f64> {
    let body = tok.strip_suffix('s')?;
    let (minutes, seconds) = body.split_once('m')?;
    if minutes.is_empty() || !minutes.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if seconds.is_empty() || !seconds.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let minutes: f64 = minutes.parse().ok()?;
    let seconds: f64 = seconds.parse().ok()?;
    Some(minutes * 60.0 + seconds)
}

fn digits_u64(text: &str) -> Option<i64> {
    let t = text.trim();
    (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse().ok()).flatten()
}

pub(crate) fn read_trap(path: &Path) -> Option<TrapSaid> {
    let file = open_no_follow(path, OpenOptions::new().read(true), true).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_TRAP_BYTES).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut said = TrapSaid::default();
    let mut plain: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("c ") {
            said.cgroup = Some(rest.trim().to_string()).filter(|s| !s.is_empty());
        } else if let Some(rest) = line.strip_prefix("s ") {
            said.start = digits_u64(rest);
        } else if let Some(rest) = line.strip_prefix("u ") {
            said.end = digits_u64(rest);
        } else if !line.trim().is_empty() {
            plain.push(line.to_string());
        }
    }
    let mut spent = Vec::new();
    for line in plain.iter().take(2) {
        for tok in line.split_whitespace() {
            spent.push(seconds_token(tok));
        }
    }
    if spent.len() == 4 && spent.iter().all(Option::is_some) {
        said.cpu = Some((spent.iter().map(|t| t.unwrap_or(0.0)).sum::<f64>() * 1000.0).round() / 1000.0);
    }
    if let Some(last) = plain.get(2) {
        let mut parts = last.split_whitespace();
        if let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) {
            if let (Ok(a), Ok(b)) = (a.parse::<f64>(), b.parse::<f64>()) {
                said.wall = Some(((b - a) * 1000.0).round() / 1000.0);
                said.done = true;
            }
        }
    }
    if said.cgroup.as_deref().is_none_or(|c| !c.contains("/fleet-call-")) {
        said.start = None;
        said.end = None;
    }
    if let (Some(start), Some(end)) = (said.start, said.end) {
        if end >= start {
            said.cpu = Some(((end - start) as f64 / 1e6 * 1000.0).round() / 1000.0);
        }
    }
    Some(said)
}

/// The cgroup's path under `cgroup_root`: the trap's `c` line is `/proc/self/cgroup`'s path minus `0::`.
/// Rejects empty paths, NUL/backslash, and any non-normal component (`..`, `.`) so a crafted trap cannot escape `cgroup_root`.
fn cgroup_dir(cgroup_root: &Path, cgroup: &str) -> Option<PathBuf> {
    if cgroup.contains('\0') || cgroup.contains('\\') {
        return None;
    }
    let rel = cgroup.trim_start_matches('/');
    if rel.is_empty() || rel.split('/').any(|seg| seg == "." || seg == "..") {
        return None;
    }
    let mut out = cgroup_root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            _ => return None,
        }
    }
    Some(out)
}

fn write_no_follow(path: &Path, content: &str) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    let mut file = open_no_follow(path, &mut opts, false)?;
    file.write_all(content.as_bytes())
}

fn bounded_grace(grace_s: f64) -> Duration {
    let secs = if grace_s.is_finite() { grace_s.clamp(0.0, MAX_STOP_GRACE_S) } else { 3.0 };
    fleetd_infra::time::safe_duration_secs(secs)
}

fn usage(cgroup_root: &Path, cgroup: &str) -> Option<i64> {
    let dir = cgroup_dir(cgroup_root, cgroup)?;
    let (bytes, _) = read_no_follow(&dir.join("cpu.stat"), MAX_CGROUP_STAT_BYTES, false).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .find_map(|line| line.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())
}

fn members(cgroup_root: &Path, cgroup: &str) -> Vec<i64> {
    let Some(dir) = cgroup_dir(cgroup_root, cgroup) else { return Vec::new() };
    read_no_follow(&dir.join("cgroup.procs"), MAX_CGROUP_PROCS_BYTES, false)
        .map(|(bytes, _)| {
            String::from_utf8_lossy(&bytes)
                .split_whitespace()
                .filter_map(|w| w.parse::<i64>().ok())
                .filter(|&p| p > 0)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `cgroup` currently has any live pid in `cgroup.procs`.
pub(crate) fn cgroup_has_members(cgroup_root: &Path, cgroup: &str) -> bool {
    !members(cgroup_root, cgroup).is_empty()
}

fn forget(state_root: &Path, id: &str) {
    let traps = state_root.join(".state/hub-cost");
    for path in [
        traps.join(id),
        traps.join(format!("{id}.k")),
        traps.join(format!("{id}.stop")),
        traps.join("scripts").join(format!("{id}.sh")),
    ] {
        let _ = fs::remove_file(path);
    }
}

pub(crate) fn call_age(state_root: &Path, id: &str, pend: &Path, now: f64) -> f64 {
    age(state_root, id, pend, now)
}

fn age(state_root: &Path, id: &str, pend: &Path, now: f64) -> f64 {
    let traps = state_root.join(".state/hub-cost");
    let mut newest: Option<f64> = None;
    for path in [traps.join(id), traps.join(format!("{id}.stop"))] {
        if let Ok(m) = fs::metadata(&path).and_then(|m| m.modified()) {
            if let Ok(d) = m.duration_since(std::time::UNIX_EPOCH) {
                newest = Some(newest.map_or(d.as_secs_f64(), |n: f64| n.max(d.as_secs_f64())));
            }
        }
    }
    match newest {
        Some(t) => (now - t).max(0.0),
        None => fs::metadata(pend)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(f64::INFINITY, |d| (now - d.as_secs_f64()).max(0.0)),
    }
}

fn reclaim(state_root: &Path, id: &str, pend: &Path) {
    let _ = fs::remove_file(pend);
    forget(state_root, id);
}

fn stop_note(cpu: f64, key: &str, bound: f64) -> String {
    format!(
        "[fleet] stopped: this call spent {cpu:.0} s of CPU on the machine every seat shares, over {key} ({bound:.0}).\n"
    )
}

/// The stop of a call let run for a tree walk of unproven size: what was stopped, why, and the forms that need no stop.
fn walk_stop_note(cpu: f64, bound: f64) -> String {
    format!(
        "{} It walks a tree whose size could not be proven small, and ran under that stop instead of being refused. Name a smaller folder, or inside a repo use `git grep -n PATTERN -- PATH`, which reads the index; a heavy read runs on a node: `fab test --repo <path> -- <cmd>`.\n",
        stop_note(cpu, "hub_cost.walk_cpu_s", bound).trim_end()
    )
}

fn rate_stop_note(rate: f64, rate_window_s: f64, rate_cores: f64) -> String {
    format!(
        "[fleet] stopped: this call averaged {rate:.2} CPU cores over an observed window of at least {rate_window_s:.0} s, over hub_cost.rate_cores ({rate_cores:.2}).\n"
    )
}

fn stuck_stop_note(cores: f64, span: f64, head: &str, cpu: f64, runaway_cores: f64, runaway_quiet_s: f64) -> String {
    format!(
        "[fleet] stopped as stuck: this call ran {cores:.2} CPU cores for {span:.0} s while nothing in it read or wrote a byte or faulted a page ({head}, {cpu:.0} CPU s), at least hub_cost.runaway_cores ({runaway_cores:.2}) for hub_cost.runaway_quiet_s ({runaway_quiet_s:.0}). It used {cpu:.0} CPU s on the machine every seat shares without reading or writing: it may have been spinning, or it may have been computing. Over a minute of computing goes to a build machine, not to the hub: `fab run -- CMD`.\n"
    )
}

fn stall_stop_note(mb: u64, pct: f64, span: f64, head: &str) -> String {
    let gb = mb as f64 / 1024.0;
    format!(
        "[fleet] stopped: this call stood at its memory limit of {mb} MB for {:.0} minutes and was ended ({head}): its \
         processes hold {AT_LINE_PCT} percent or more of memory.high while memory.pressure full stands at {pct:.0} % of \
         the time, over box_weight.tool_stall_pct ({pct:.0}), for box_weight.tool_stall_stop_s. memory.high never kills \
         a call, so it only crawls. Read by lines (`head -c`, `sed -n`, a line range), or run it as a fab job: \
         `fab run --memory-gb {gb:.0} -- CMD`.\n",
        span / 60.0
    )
}

fn seat_stop_note(
    total_cores: f64,
    rate_window_s: f64,
    seat_rate_cores: f64,
    call_cores: f64,
    head: &str,
    cpu: f64,
) -> String {
    format!(
        "[fleet] stopped: this seat's calls together averaged {total_cores:.2} CPU cores over the last {rate_window_s:.0} s, over hub_cost.seat_rate_cores ({seat_rate_cores:.2}); this call was its heaviest at {call_cores:.2} ({head}, {cpu:.0} CPU s).\n"
    )
}

fn call_head(command: &str, pids: &[i64]) -> String {
    let first = command.trim().split('\n').next().unwrap_or("");
    let shown = if first.is_empty() {
        "?".to_string()
    } else if first.chars().count() <= 80 {
        first.to_string()
    } else {
        let cut: String = first.chars().take(77).collect();
        format!("{cut}...")
    };
    let pid_text = if pids.is_empty() {
        "?".to_string()
    } else {
        let parts: Vec<String> = pids.iter().take(6).map(i64::to_string).collect();
        let more = if pids.len() > 6 { " ..." } else { "" };
        format!("{}{more}", parts.join(", "))
    };
    format!("pid {pid_text}: `{shown}`")
}

/// Parent slice of a cgroup path, matching Python `os.path.dirname(cgroup)`.
fn parent_slice(cgroup: &str) -> &str {
    let trimmed = cgroup.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => "/",
        Some(idx) => &trimmed[..idx],
        None => "",
    }
}

fn update_rate(open: &mut OpenCall, used: i64, now: f64, rate_window_s: f64, watch_s: f64) -> (f64, Option<f64>) {
    if let Some(&(last_t, last_used)) = open.samples.back() {
        if now < last_t || used < last_used || (now - last_t) > rate_window_s.max(watch_s) {
            open.samples.clear();
        }
    }
    if open.samples.back().is_none_or(|&(last_t, _)| now - last_t >= watch_s) {
        open.samples.push_back((now, used));
    }
    let cutoff = now - rate_window_s;
    while open.samples.len() > 1 && open.samples[1].0 <= cutoff {
        open.samples.pop_front();
    }
    let elapsed = (now - open.born).max(0.0);
    let Some(&(first_t, first_used)) = open.samples.front() else {
        return (elapsed, None);
    };
    let span = now - first_t;
    let rate = if span >= rate_window_s && span > 0.0 {
        Some((used.saturating_sub(first_used).max(0) as f64) / 1e6 / span)
    } else {
        None
    };
    (elapsed, rate)
}

fn window_cpu(open: &OpenCall, start: i64, used: i64, now: f64, rate_window_s: f64) -> f64 {
    let Some(&(first_t, first_used)) = open.samples.front() else {
        return 0.0;
    };
    let spent = if open.age_known && open.born >= now - rate_window_s {
        used.saturating_sub(start).max(0)
    } else {
        used.saturating_sub(first_used).max(0)
    };
    let denom = rate_window_s.max(now - first_t);
    if denom <= 0.0 {
        return 0.0;
    }
    ((spent as f64) / 1e6 / denom).max(0.0)
}

fn proc_io_bytes(proc_root: &Path, pids: &[i64]) -> Option<(Vec<i64>, u64, u64)> {
    if pids.is_empty() {
        return None;
    }
    let mut total = 0u64;
    let mut faults = 0u64;
    for &pid in pids {
        if pid <= 0 {
            return None;
        }
        let path = proc_root.join(pid.to_string()).join("io");
        let (bytes, _) = read_no_follow(&path, MAX_CGROUP_STAT_BYTES, false).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("rchar:").or_else(|| line.strip_prefix("wchar:")) {
                let n: u64 = rest.split_whitespace().next()?.parse().ok()?;
                total = total.saturating_add(n);
            }
        }
        faults = faults.saturating_add(proc_faults(proc_root, pid));
    }
    let mut sorted = pids.to_vec();
    sorted.sort_unstable();
    Some((sorted, total, faults))
}

/// `minflt + majflt` of one pid from `<proc_root>/<pid>/stat`, fields 10 and 12. `comm` may hold spaces and a
/// parenthesis, so the fields are counted after the LAST `)` (the same reading `watchrenew`'s `proc_starttime` uses).
/// fail-open-allow: an unreadable or short `stat` reads as no faults, which is what the watch already saw before
/// item 149; a call is never stopped on a reading that did not come.
fn proc_faults(proc_root: &Path, pid: i64) -> u64 {
    let path = proc_root.join(pid.to_string()).join("stat");
    let Ok((bytes, _)) = read_no_follow(&path, MAX_CGROUP_STAT_BYTES, false) else {
        return 0;
    };
    let text = String::from_utf8_lossy(&bytes);
    let Some((_, rest)) = text.rsplit_once(')') else {
        return 0;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Field 3 (`state`) is the first after `)`, so field N sits at index N - 3.
    let field = |n: usize| fields.get(n).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    field(7).saturating_add(field(9))
}

fn check_stuck(
    open: &mut OpenCall,
    used: i64,
    pids: &[i64],
    now: f64,
    proc_root: &Path,
    runaway_cores: f64,
    runaway_quiet_s: f64,
) -> Option<(f64, f64)> {
    if runaway_cores <= 0.0 || runaway_quiet_s <= 0.0 {
        return None;
    }
    let io = proc_io_bytes(proc_root, pids);
    let reset = match (&io, &open.quiet) {
        (Some(cur_io), Some(q)) => q.io.as_ref() != Some(cur_io) || used < q.used || now < q.t,
        _ => true,
    };
    if reset {
        open.quiet = Some(QuietAnchor { t: now, used, io });
        return None;
    }
    let q = open.quiet.as_ref()?;
    let span = now - q.t;
    if span < runaway_quiet_s || span <= 0.0 {
        return None;
    }
    let cores = (used.saturating_sub(q.used).max(0) as f64) / 1e6 / span;
    if cores >= runaway_cores {
        return Some((cores, span));
    }
    open.quiet = Some(QuietAnchor { t: now, used, io });
    None
}

/// One file of a call's cgroup scope, as text; `None` when the scope is gone or the file does not read. A call is
/// never stopped on what did not read.
fn cgroup_text(cgroup_root: &Path, cgroup: &str, file: &str) -> Option<String> {
    let dir = cgroup_dir(cgroup_root, cgroup)?;
    let (bytes, _) = read_no_follow(&dir.join(file), MAX_CGROUP_STAT_BYTES, false).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn check_stall(
    cgroup_root: &Path,
    cgroup: &str,
    open: &mut OpenCall,
    now: f64,
    stall_pct: f64,
    stall_stop_s: f64,
) -> Option<(u64, f64, f64)> {
    if stall_stop_s <= 0.0 || stall_pct <= 0.0 {
        return None;
    }
    let high: u64 = cgroup_text(cgroup_root, cgroup, "memory.high")?.trim().parse().ok()?;
    let held: u64 = cgroup_text(cgroup_root, cgroup, "memory.current")?.trim().parse().ok()?;
    let pct = cgroup_text(cgroup_root, cgroup, "memory.pressure")
        .and_then(|psi| fleetd_bones::stack_pass::toolcall::full_pct(&psi))?;
    if high == 0 || held < high / 100 * AT_LINE_PCT || pct < stall_pct {
        open.stand = None;
        return None;
    }
    let span = now - *open.stand.get_or_insert(now);
    (span >= stall_stop_s).then_some((high >> 20, pct, span))
}

struct LiveSeatCall {
    id: String,
    cgroup: String,
    command: String,
    keys: Vec<Value>,
    pids: Vec<i64>,
    cpu: f64,
    elapsed: f64,
    last_rate: Option<f64>,
    cores: f64,
    stop_path: PathBuf,
}

fn host_note(cpu: f64, heavy_cpu_s: f64) -> String {
    format!(
        "[fleet] this call spent {:.0} s of CPU on the machine every seat shares, over hub_cost.heavy_cpu_s ({heavy_cpu_s:.0}), and was not stopped: it runs `fab` transport (hub_cost.transport_shapes); recursively sending that client through Fab would not move its payload.\n",
        cpu
    )
}

/// The anti-recursion exception's enforceable slice: the whole command is ONE simple `fab <transport shape>` invocation — no shell metacharacter, no quote the word-split would misread, first word `fab` (any path), and its verb chain opens one of `hub_cost.transport_shapes`.
fn is_fab_transport(command: &str, settings: &BTreeMap<String, Value>) -> bool {
    let text = command.trim();
    if text.is_empty()
        || text.contains(['\n', '|', '&', ';', '<', '>', '`', '$', '"', '\''])
        || text.contains("$(")
    {
        return false;
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let Some(program) = words.first().map(|w| w.rsplit('/').next().unwrap_or(w)) else { return false };
    if program != "fab" {
        return false;
    }
    let Some(shapes) = setting(settings, "hub_cost.transport_shapes").and_then(Value::as_array) else { return false };
    shapes.iter().filter_map(Value::as_str).any(|shape| {
        let shape_words: Vec<&str> = shape.split_whitespace().collect();
        shape_words.len() >= 2
            && words.len() >= shape_words.len()
            && words[..shape_words.len()] == shape_words[..]
    })
}

fn arm_stop(cgroup_root: &Path, cgroup: String, grace_s: f64) {
    if cgroup_dir(cgroup_root, &cgroup).is_none() {
        return;
    }
    let pids = members(cgroup_root, &cgroup);
    if !pids.is_empty() {
        let args: Vec<String> = ["-TERM".to_string(), "--".to_string()]
            .into_iter()
            .chain(pids.iter().map(|p| p.to_string()))
            .collect();
        let _ = std::process::Command::new("kill").args(&args).status();
    }
    let root = cgroup_root.to_path_buf();
    let grace = bounded_grace(grace_s);
    thread::Builder::new()
        .name("hub-cost-kill".into())
        .spawn(move || {
            fleetd_infra::dutyio::fold("hub-cost-kill", || {
                thread::sleep(grace);
                let Some(dir) = cgroup_dir(&root, &cgroup) else { return };
                if !members(&root, &cgroup).is_empty() {
                    let _ = write_no_follow(&dir.join("cgroup.kill"), "1");
                }
            });
        })
        .ok();
}

pub fn pass(
    state_root: &Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
    cgroup_root: &Path,
) -> WatchReport {
    pass_with_state(state_root, settings, now, cgroup_root, Path::new(PROC_ROOT), None)
}

pub(crate) fn pass_with_cache(
    state_root: &Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
    cgroup_root: &Path,
    cache: Option<&mut WatchCache>,
) -> WatchReport {
    pass_with_state(state_root, settings, now, cgroup_root, Path::new(PROC_ROOT), cache)
}

/// One watch pass with explicit `cgroup_root`, `proc_root`, and persistent [`WatchCache`] (for multi-tick
/// rate-window, quiet-spin, per-seat rate, and `hub_cost.pending_max` tests).
pub fn pass_with_state(
    state_root: &Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
    cgroup_root: &Path,
    proc_root: &Path,
    mut cache: Option<&mut WatchCache>,
) -> WatchReport {
    let mut report = WatchReport::default();
    let pending_max = int_min(settings, "hub_cost.pending_max", DEFAULT_PENDING_MAX, MIN_PENDING_MAX);
    if let Some(c) = cache.as_deref_mut() {
        c.trim(pending_max);
    }
    let pending_dir = state_root.join(".state/hubcost/pending");
    let Ok(mut files) = regular_files(&pending_dir) else {
        if let Some(c) = cache {
            c.pending.clear();
            c.traps.clear();
            c.open.clear();
        }
        return report;
    };
    if files.len() > pending_max {
        // Bound pending-file tracking to `hub_cost.pending_max`, dropping the oldest past the cap.
        let mut dated: Vec<((i64, i64), PathBuf)> = files
            .into_iter()
            .map(|p| {
                let m = fs::symlink_metadata(&p)
                    .ok()
                    .map_or((0, 0), |st| (st.mtime(), st.mtime_nsec()));
                (m, p)
            })
            .collect();
        dated.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let skip = dated.len() - pending_max;
        files = dated.into_iter().skip(skip).map(|(_, p)| p).collect();
    }
    let traps = state_root.join(".state/hub-cost");
    let cap = flag(settings, "hub_cost.cap", true);
    let heavy_cpu_s = num(settings, "hub_cost.heavy_cpu_s", 180.0);
    let hub_only_cpu_s = num(settings, "hub_cost.hub_only_cpu_s", 120.0);
    let walk_cpu_s = num(settings, "hub_cost.walk_cpu_s", 20.0);
    let background_wall_s = num(settings, "hub_cost.background_wall_s", 30.0);
    let rate_cores = num(settings, "hub_cost.rate_cores", 1.0).clamp(0.01, 1024.0);
    let rate_window_s = num(settings, "hub_cost.rate_window_s", 300.0).clamp(1.0, 86400.0);
    let seat_rate_cores = num(settings, "hub_cost.seat_rate_cores", 4.0).clamp(0.0, 1024.0);
    let runaway_cores = num(settings, "hub_cost.runaway_cores", 0.8).clamp(0.0, 1024.0);
    let runaway_quiet_s = num(settings, "hub_cost.runaway_quiet_s", 180.0).clamp(0.0, 86400.0);
    let watch_s = num(settings, "hub_cost.watch_s", 2.0).clamp(0.1, 3600.0);
    let stop_grace_s = num(settings, "hub_cost.stop_grace_s", 3.0);
    let stall_pct = num(settings, "box_weight.tool_stall_pct", 20.0).clamp(0.0, 100.0);
    let stall_stop_s = num(settings, "box_weight.tool_stall_stop_s", 900.0).clamp(0.0, 86_400.0);
    let call_file_age_s = num(settings, "hub_cost.call_file_age_s", 172800.0);
    let sweep_s = num(settings, "hub_cost.sweep_s", 30.0).clamp(1.0, 3600.0);
    let mut seen_pending: HashSet<PathBuf> = HashSet::new();
    let mut seen_traps: HashSet<PathBuf> = HashSet::new();
    let mut seen_open: HashSet<String> = HashSet::new();
    let mut live_for_seats: Vec<LiveSeatCall> = Vec::new();
    for pend in files {
        let Some(name) = pend.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(id) = name.strip_suffix(".json") else { continue };
        if !safe_id(id) {
            continue;
        }
        report.examined += 1;
        // A clock set back must not leave a row at rest past one `hub_cost.sweep_s`.
        if cache.as_deref().and_then(|c| c.resting.get(&pend)).is_some_and(|next| (0.0..=sweep_s).contains(&(next - now))) {
            seen_pending.insert(pend);
            continue;
        }
        let trap_path = traps.join(id);
        if cache.is_some() {
            seen_pending.insert(pend.clone());
            seen_traps.insert(trap_path.clone());
        }
        let Some(parsed_pend) = (match cache.as_deref_mut() {
            Some(c) => c.read_pending(&pend, pending_max),
            None => read_no_follow(&pend, MAX_PEND_BYTES, false)
                .ok()
                .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
                .map(|row| parse_pending_row(&row)),
        }) else {
            continue;
        };
        let command = parsed_pend.command.as_str();
        let recorded_at = parsed_pend.recorded_at;
        let said = match cache.as_deref_mut() {
            Some(c) => c.read_trap(&trap_path, pending_max),
            None => read_trap(&trap_path),
        };
        let stop_path = traps.join(format!("{id}.stop"));
        let scope = said.as_ref().and_then(|s| s.cgroup.clone());
        let pids = scope
            .as_deref()
            .filter(|c| c.contains("fleet-call-"))
            .map(|c| members(cgroup_root, c))
            .unwrap_or_default();
        let live = !pids.is_empty();
        let stopped_already = stop_path.exists();
        if stopped_already || said.as_ref().is_some_and(|s| s.done) {
            if !live {
                if !stopped_already {
                    if let Some(ref s) = said {
                        if s.done && !parsed_pend.keys.is_empty() && (s.cpu.is_some() || s.wall.is_some()) {
                            let _ = super::book::append_native_row(state_root, &parsed_pend.keys, s.cpu, s.wall, None, now);
                        }
                    }
                }
                reclaim(state_root, id, &pend);
                if let Some(c) = cache.as_deref_mut() {
                    c.pending.remove(&pend);
                    c.traps.remove(&trap_path);
                    c.open.remove(&id.to_string());
                }
                report.reclaimed += 1;
            }
            continue;
        }
        let idle_s = if live { 0.0 } else { age(state_root, id, &pend, now) };
        if !live && idle_s >= call_file_age_s {
            reclaim(state_root, id, &pend);
            if let Some(c) = cache.as_deref_mut() {
                c.pending.remove(&pend);
                c.traps.remove(&trap_path);
                c.open.remove(&id.to_string());
            }
            report.reclaimed += 1;
            continue;
        }
        // Past the wall of a short call nothing new is about to start behind this row: it rests until the next sweep.
        if let Some(c) = cache.as_deref_mut().filter(|_| !live && idle_s >= background_wall_s) {
            c.resting.insert(pend, now + sweep_s, pending_max);
            continue;
        }
        let (Some(cgroup), Some(start)) = (scope, said.as_ref().and_then(|s| s.start)) else { continue };
        if !cgroup.contains("fleet-call-") {
            continue;
        }
        let Some(used) = usage(cgroup_root, &cgroup) else { continue };
        let cpu = (used.saturating_sub(start).max(0) as f64) / 1e6;
        let id_string = id.to_string();
        let wall = said.as_ref().and_then(|s| s.wall);
        let mut ephemeral_open;
        let open = match cache.as_deref_mut() {
            Some(c) => {
                seen_open.insert(id_string.clone());
                if c.open.get(&id_string).is_none() {
                    c.open.insert(id_string.clone(), OpenCall::new(now, recorded_at, wall), pending_max);
                }
                c.open.get_mut(&id_string).expect("just inserted")
            }
            None => {
                ephemeral_open = OpenCall::new(now, recorded_at, wall);
                &mut ephemeral_open
            }
        };
        let (elapsed, rate) = update_rate(open, used, now, rate_window_s, watch_s);
        let short = open.age_known && elapsed < background_wall_s;
        // The bound a call is admitted under is the one it is stopped at: admission reads the same list and the same setting.
        let (bound_key, bound) = if parsed_pend.hub_only { ("hub_cost.hub_only_cpu_s", hub_only_cpu_s) } else { ("hub_cost.heavy_cpu_s", heavy_cpu_s) };
        let mut over = if short { cpu >= bound } else { rate.is_some_and(|r| r >= rate_cores) };
        let last_rate = if short { None } else { rate };
        let walked = parsed_pend.walk && cpu >= walk_cpu_s;
        over |= walked;
        let transport = !walked && is_fab_transport(command, settings);
        let mut stuck_info: Option<(f64, f64)> = None;
        let mut stall: Option<(u64, f64, f64)> = None;
        if !over && !transport {
            if let Some((cores, span)) = check_stuck(open, used, &pids, now, proc_root, runaway_cores, runaway_quiet_s) {
                over = true;
                stuck_info = Some((cores, span));
            } else if let Some(at) = check_stall(cgroup_root, &cgroup, open, now, stall_pct, stall_stop_s) {
                over = true;
                stall = Some(at);
            }
        }
        if !over {
            if live {
                let cores = window_cpu(open, start, used, now, rate_window_s);
                live_for_seats.push(LiveSeatCall {
                    id: id_string,
                    cgroup,
                    command: parsed_pend.command,
                    keys: parsed_pend.keys,
                    pids,
                    cpu,
                    elapsed,
                    last_rate,
                    cores,
                    stop_path,
                });
            }
            continue;
        }
        if !cap {
            continue;
        }
        if transport {
            if !stop_path.exists() {
                let _ = write_no_follow(&stop_path, &host_note(cpu, heavy_cpu_s));
            }
            continue;
        }
        let note = if walked {
            walk_stop_note(cpu, walk_cpu_s)
        } else if let Some((mb, pct, span)) = stall {
            stall_stop_note(mb, pct, span, &call_head(command, &pids))
        } else if let Some((cores, span)) = stuck_info {
            let head = call_head(command, &pids);
            stuck_stop_note(cores, span, &head, cpu, runaway_cores, runaway_quiet_s)
        } else if let Some(r) = last_rate {
            rate_stop_note(r, rate_window_s, rate_cores)
        } else {
            format!("{} Run it on a build machine: `fab test --repo DIR [--input FILE] -- COMMAND`; --input takes along what the job would lack.\n", stop_note(cpu, bound_key, bound).trim_end())
        };
        if write_no_follow(&stop_path, &note).is_err() {
            continue;
        }
        if walked {
            eprintln!("hub-cost: walk stopped: {id} spent {cpu:.0} s of CPU, over hub_cost.walk_cpu_s ({walk_cpu_s:.0})");
        }
        if !parsed_pend.keys.is_empty() {
            let _ = super::book::append_native_row(
                state_root,
                &parsed_pend.keys,
                Some(cpu),
                Some(elapsed),
                last_rate,
                now,
            );
        }
        arm_stop(cgroup_root, cgroup, stop_grace_s);
        report.stopped += 1;
    }
    if cap && seat_rate_cores > 0.0 && !live_for_seats.is_empty() {
        let mut by_slice: BTreeMap<String, Vec<LiveSeatCall>> = BTreeMap::new();
        for call in live_for_seats {
            by_slice.entry(parent_slice(&call.cgroup).to_owned()).or_default().push(call);
        }
        for mut rows in by_slice.into_values() {
            let total: f64 = rows.iter().map(|r| r.cores).sum();
            if total < seat_rate_cores {
                continue;
            }
            rows.sort_by(|a, b| b.cores.total_cmp(&a.cores).then_with(|| a.id.cmp(&b.id)));
            let mut rest = total;
            for call in rows {
                if rest < seat_rate_cores || call.cores <= 0.0 {
                    break;
                }
                if is_fab_transport(&call.command, settings) {
                    continue;
                }
                let head = call_head(&call.command, &call.pids);
                let note = seat_stop_note(total, rate_window_s, seat_rate_cores, call.cores, &head, call.cpu);
                if write_no_follow(&call.stop_path, &note).is_err() {
                    continue;
                }
                if !call.keys.is_empty() {
                    let _ = super::book::append_native_row(
                        state_root,
                        &call.keys,
                        Some(call.cpu),
                        Some(call.elapsed),
                        call.last_rate,
                        now,
                    );
                }
                arm_stop(cgroup_root, call.cgroup, stop_grace_s);
                report.stopped += 1;
                rest -= call.cores;
            }
        }
    }
    if let Some(c) = cache {
        c.retain_active(&seen_pending, &seen_traps, &seen_open);
        c.trim(pending_max);
    }
    report
}

/// The watch thread's stop flag; the snapshot clock signals it before draining.
pub struct Handle {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Handle {
    pub(crate) fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = &self.thread { thread.thread().unpark(); }
    }

    /// Whether the watch thread is still running (a close's journal names it while it is).
    pub(crate) fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Standalone callers wait for the current pass. The resident uses its own deadline.
    pub fn stop(mut self) {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.request_stop();
    }
}

pub fn spawn(state_root: PathBuf, settings: BTreeMap<String, Value>) -> Handle {
    spawn_tracked(state_root, settings, None)
}

pub(crate) fn spawn_tracked(
    state_root: PathBuf,
    settings: BTreeMap<String, Value>,
    active: Option<std::sync::mpsc::Sender<()>>,
) -> Handle {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let root = state_root.clone();
    let period = num(&settings, "hub_cost.watch_s", 2.0).clamp(0.1, 3600.0);
    let sweep_s = num(&settings, "hub_cost.sweep_s", 30.0).clamp(1.0, 3600.0);
    let cgroup_root = PathBuf::from(CGROUP_ROOT);
    let thread = thread::Builder::new()
        .name("hub-cost-watch".into())
        .spawn(move || {
            let _active = active;
            let mut cache = WatchCache::default();
            let mut last_prune = f64::NEG_INFINITY;
            while !flag.load(Ordering::Relaxed) {
                let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                let _ = fleetd_infra::dutyio::fold("hub-cost-watch", || pass_with_cache(&root, &settings, now, &cgroup_root, Some(&mut cache)));
                if now - last_prune >= sweep_s {
                    last_prune = now;
                    let _ = fleetd_infra::dutyio::fold("hub-cost-watch", || super::prune_scripts_with_settings(&root, &settings, now));
                }
                let next = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(period);
                while !flag.load(Ordering::Relaxed) {
                    let left = next.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() { break; }
                    thread::park_timeout(left);
                }
            }
        })
        .ok();
    Handle { stop, thread }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-watch-hardening-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// One live call scope standing at its memory line: `high` its `memory.high`, `held` its `memory.current`, and
    /// `pressure` its `memory.pressure` (`None`: the file does not read). Returns the root, the cgroup root and the
    /// scope dir, so a test can move the call off its line before its next pass.
    fn standing_call(tag: &str, command: &str, high: u64, held: u64, pressure: Option<&str>) -> (PathBuf, PathBuf, PathBuf) {
        let root = tmpdir(tag);
        let pending_dir = root.join(".state/hubcost/pending");
        let traps_dir = root.join(".state/hub-cost");
        let cgroup_root = root.join("cgroup");
        fs::create_dir_all(&pending_dir).unwrap();
        fs::create_dir_all(&traps_dir).unwrap();
        fs::create_dir_all(&cgroup_root).unwrap();
        let scope = "/user.slice/agents-cap.slice/fleet-call-stand.scope";
        fs::write(
            pending_dir.join("call-stand.json"),
            serde_json::json!({"command": command, "recorded_at": "2026-12-13T18:00:00Z"}).to_string(),
        )
        .unwrap();
        fs::write(traps_dir.join("call-stand"), format!("c {scope}\ns 0\n")).unwrap();
        let sdir = cgroup_root.join(scope.trim_start_matches('/'));
        fs::create_dir_all(&sdir).unwrap();
        fs::write(sdir.join("cpu.stat"), "usage_usec 1000000\n").unwrap();
        fs::write(sdir.join("cgroup.procs"), "2000000001\n").unwrap();
        fs::write(sdir.join("memory.high"), format!("{high}\n")).unwrap();
        fs::write(sdir.join("memory.current"), format!("{held}\n")).unwrap();
        if let Some(psi) = pressure {
            fs::write(sdir.join("memory.pressure"), psi).unwrap();
        }
        (root, cgroup_root, sdir)
    }

    #[test]
    fn a_call_that_stands_at_its_memory_line_is_ended_after_tool_stall_stop_s() {
        let settings = BTreeMap::from([
            ("box_weight.tool_stall_pct".into(), serde_json::json!(20)),
            ("box_weight.tool_stall_stop_s".into(), serde_json::json!(900)),
            ("hub_cost.transport_shapes".into(), serde_json::json!(["fab job"])),
        ]);
        let now = 1_797_200_100.0;
        // The stand anchor lives in the watch cache: one pass without it sees a call anew and never ages it.
        let mut cache = WatchCache::default();
        let stands = "some\nfull avg10=39.00 avg60=41.00 avg300=41.00 total=9000\n";

        // Stands 15 minutes at 2048 MB: ended, with the words saying why and which way on.
        let (root, cgroup_root, _) = standing_call("stand-15min", "python3 -", 2_147_483_648, 2_000_000_000, Some(stands));
        let stop_path = root.join(".state/hub-cost/call-stand.stop");
        assert_eq!(pass_with_state(&root, &settings, now, &cgroup_root, &root.join("proc"), Some(&mut cache)).stopped, 0);
        let rep = pass_with_state(&root, &settings, now + 900.0, &cgroup_root, &root.join("proc"), Some(&mut cache));
        assert_eq!(rep.stopped, 1, "a call standing 15 min at its line is ended");
        let note = fs::read_to_string(&stop_path).unwrap();
        assert!(note.contains("stood at its memory limit of 2048 MB for 15 minutes"), "{note}");
        assert!(note.contains("fab run --memory-gb 2 -- CMD"), "{note}");
        let _ = fs::remove_dir_all(&root);

        // Stands 5 minutes: lives, nothing written.
        let (root, cgroup_root, _) = standing_call("stand-5min", "python3 -", 2_147_483_648, 2_000_000_000, Some(stands));
        pass_with_state(&root, &settings, now, &cgroup_root, &root.join("proc"), Some(&mut cache));
        let rep = pass_with_state(&root, &settings, now + 300.0, &cgroup_root, &root.join("proc"), Some(&mut cache));
        assert_eq!(rep.stopped, 0, "5 min standing is not yet a stop");
        assert!(!root.join(".state/hub-cost/call-stand.stop").exists());
        let _ = fs::remove_dir_all(&root);

        // Stands 15 minutes with its memory.pressure unread: lives (nothing is stopped on what did not read).
        let (root, cgroup_root, _) = standing_call("stand-unread", "python3 -", 2_147_483_648, 2_000_000_000, None);
        pass_with_state(&root, &settings, now, &cgroup_root, &root.join("proc"), Some(&mut cache));
        let rep = pass_with_state(&root, &settings, now + 900.0, &cgroup_root, &root.join("proc"), Some(&mut cache));
        assert_eq!(rep.stopped, 0, "an unread memory.pressure stops nothing");
        assert!(!root.join(".state/hub-cost/call-stand.stop").exists());
        let _ = fs::remove_dir_all(&root);

        // Peaks at its line and goes on: lives.
        let (root, cgroup_root, sdir) = standing_call("stand-peak", "python3 -", 2_147_483_648, 2_000_000_000, Some(stands));
        pass_with_state(&root, &settings, now, &cgroup_root, &root.join("proc"), Some(&mut cache));
        fs::write(sdir.join("memory.current"), "400000000\n").unwrap();
        let rep = pass_with_state(&root, &settings, now + 900.0, &cgroup_root, &root.join("proc"), Some(&mut cache));
        assert_eq!(rep.stopped, 0, "a call that peaks and goes on is not stopped");
        let _ = fs::remove_dir_all(&root);

        // A fab transport stands 15 minutes: lives, as the anti-recursion exception has always let it.
        let (root, cgroup_root, _) =
            standing_call("stand-transport", "fab job list", 2_147_483_648, 2_000_000_000, Some(stands));
        pass_with_state(&root, &settings, now, &cgroup_root, &root.join("proc"), Some(&mut cache));
        let rep = pass_with_state(&root, &settings, now + 900.0, &cgroup_root, &root.join("proc"), Some(&mut cache));
        assert_eq!(rep.stopped, 0, "fab transport is noted, never stopped");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cgroup_dir_rejects_traversal_and_accepts_normal_scope() {
        let root = Path::new("/sys/fs/cgroup");
        assert_eq!(
            cgroup_dir(root, "/fleet-call-abc.scope"),
            Some(PathBuf::from("/sys/fs/cgroup/fleet-call-abc.scope"))
        );
        for bad in ["", "/", "/fleet-call-x/../../etc", "../escape", "a/./b", "a\\b", "a\0b"] {
            assert!(cgroup_dir(root, bad).is_none(), "must reject {bad:?}");
        }
    }

    #[test]
    fn members_filters_non_positive_pids_and_refuses_symlinks() {
        let root = tmpdir("members");
        let scope = root.join("fleet-call-1.scope");
        fs::create_dir_all(&scope).unwrap();
        fs::write(scope.join("cgroup.procs"), "-1 0 -9 42 100 bad\n").unwrap();
        assert_eq!(members(&root, "/fleet-call-1.scope"), vec![42, 100]);

        let decoy = root.join("decoy");
        fs::write(&decoy, "777\n").unwrap();
        let sym_scope = root.join("fleet-call-sym.scope");
        fs::create_dir_all(&sym_scope).unwrap();
        symlink(&decoy, sym_scope.join("cgroup.procs")).unwrap();
        assert!(members(&root, "/fleet-call-sym.scope").is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bounded_grace_never_panics_on_extreme_floats() {
        assert_eq!(bounded_grace(f64::NAN), Duration::from_secs(3));
        assert_eq!(bounded_grace(f64::INFINITY), Duration::from_secs(3));
        assert_eq!(bounded_grace(f64::NEG_INFINITY), Duration::from_secs(3));
        assert_eq!(bounded_grace(-10.0), Duration::from_secs(0));
        assert_eq!(bounded_grace(1e300), Duration::from_secs(3600));
        assert_eq!(bounded_grace(2.5), Duration::from_secs_f64(2.5));
    }

    #[test]
    fn write_no_follow_and_read_trap_refuse_symlinks() {
        let root = tmpdir("symlink");
        let target = root.join("victim.txt");
        fs::write(&target, "untouched").unwrap();
        let link = root.join("id.stop");
        symlink(&target, &link).unwrap();
        assert!(write_no_follow(&link, "overwritten").is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
        assert!(read_trap(&link).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testsupport/thread_io.rs"));

    /// Hub Phase 5 regression + A/B `/proc/thread-self/io` proof for `hub-cost-watch`:
    /// 100 pending calls re-scanned across 10 watch ticks with `WatchCache` must drop both `rchar`
    /// and `syscr` by >10x vs uncached `pass()`, and must immediately detect a trap file that finishes.
    #[test]
    fn p5_watch_cache_skips_rereading_unchanged_pending_and_traps() {
        let root = tmpdir("p5-cache");
        let pending_dir = root.join(".state/hubcost/pending");
        let traps_dir = root.join(".state/hub-cost");
        let cgroup_root = root.join("cgroup");
        fs::create_dir_all(&pending_dir).unwrap();
        fs::create_dir_all(&traps_dir).unwrap();
        fs::create_dir_all(&cgroup_root).unwrap();

        let now = 1_797_200_000.0;
        let pad = "c".repeat(2048);
        for i in 0..100usize {
            let id = format!("call-{i:04}");
            let pend = serde_json::json!({
                "command": format!("echo {pad}"),
                "recorded_at": "2026-12-13T18:00:00Z"
            });
            fs::write(pending_dir.join(format!("{id}.json")), pend.to_string()).unwrap();
            fs::write(traps_dir.join(&id), "c /other-scope\ns 1000\n").unwrap();
        }
        let settings = BTreeMap::new();

        // Arm A (uncached `pass` x 10 ticks).
        let (a0, as0) = thread_io();
        for k in 0..10 {
            let rep = pass(&root, &settings, now + k as f64, &cgroup_root);
            assert_eq!(rep.examined, 100);
        }
        let (a1, as1) = thread_io();
        let uncached_rchar = a1.saturating_sub(a0);
        let uncached_syscr = as1.saturating_sub(as0);

        // Arm B (cached `pass_with_cache`: 1 seed tick, then 10 warm ticks).
        let mut cache = WatchCache::default();
        assert_eq!(pass_with_cache(&root, &settings, now, &cgroup_root, Some(&mut cache)).examined, 100);
        let (b0, bs0) = thread_io();
        for k in 1..=10 {
            let rep = pass_with_cache(&root, &settings, now + k as f64, &cgroup_root, Some(&mut cache));
            assert_eq!(rep.examined, 100);
        }
        let (b1, bs1) = thread_io();
        let cached_rchar = b1.saturating_sub(b0);
        let cached_syscr = bs1.saturating_sub(bs0);
        eprintln!("AB_HUBCOST_WATCH: uncached_10x=({uncached_rchar} B, {uncached_syscr} syscr) cached_10x=({cached_rchar} B, {cached_syscr} syscr)");

        assert!(
            cached_rchar * 10 < uncached_rchar && cached_syscr * 10 < uncached_syscr,
            "WatchCache must cut rchar and syscr >10x: uncached=({uncached_rchar} B, {uncached_syscr} syscr) cached=({cached_rchar} B, {cached_syscr} syscr)"
        );

        // Invalidation tooth: mark call-0000's trap done -> next cached pass must detect and reclaim it.
        fs::write(
            traps_dir.join("call-0000"),
            "c /other-scope\ns 1000\nu 2000\n0m0.01s 0m0.00s\n0m0.01s 0m0.00s\n1797200000.0 1797200001.0\n",
        )
        .unwrap();
        let rep = pass_with_cache(&root, &settings, now + 12.0, &cgroup_root, Some(&mut cache));
        assert_eq!(rep.reclaimed, 1, "updated trap file must invalidate cache and reclaim");
        assert!(!pending_dir.join("call-0000.json").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn watch_cache_trims_pending_traps_and_open_maps_to_pending_max() {
        let root = tmpdir("pending-max-cache");
        let pending_dir = root.join(".state/hubcost/pending");
        let traps_dir = root.join(".state/hub-cost");
        let cgroup_root = root.join("cgroup");
        fs::create_dir_all(&pending_dir).unwrap();
        fs::create_dir_all(&traps_dir).unwrap();
        fs::create_dir_all(&cgroup_root).unwrap();

        let now = 1_797_200_100.0;
        for i in 0..24usize {
            let id = format!("call-{i:02}");
            let scope = format!("/user.slice/agents-cap.slice/fleet-call-{i:02}.scope");
            fs::write(
                pending_dir.join(format!("{id}.json")),
                serde_json::json!({"command": "python3 job.py", "recorded_at": "2026-12-13T18:00:00Z"}).to_string(),
            )
            .unwrap();
            fs::write(traps_dir.join(&id), format!("c {scope}\ns 0\n")).unwrap();
            let sdir = cgroup_root.join(scope.trim_start_matches('/'));
            fs::create_dir_all(&sdir).unwrap();
            fs::write(sdir.join("cpu.stat"), "usage_usec 1000000\n").unwrap();
            fs::write(sdir.join("cgroup.procs"), format!("{}\n", 2_000_000_001 + i)).unwrap();
        }

        let mut settings = BTreeMap::from([("hub_cost.pending_max".into(), serde_json::json!(16))]);
        let mut cache = WatchCache::default();
        let rep = pass_with_state(&root, &settings, now, &cgroup_root, &root.join("proc"), Some(&mut cache));
        assert_eq!(rep.examined, 16);
        assert!(cache.pending.len() <= 16 && cache.traps.len() <= 16 && cache.open.len() <= 16);

        settings.insert("hub_cost.pending_max".into(), serde_json::json!(20));
        let rep2 = pass_with_state(&root, &settings, now + 2.0, &cgroup_root, &root.join("proc"), Some(&mut cache));
        assert_eq!(rep2.examined, 20);
        assert!(cache.pending.len() <= 20 && cache.pending.len() > 16);

        settings.insert("hub_cost.pending_max".into(), serde_json::json!(16));
        let rep3 = pass_with_state(&root, &settings, now + 4.0, &cgroup_root, &root.join("proc"), Some(&mut cache));
        assert_eq!(rep3.examined, 16);
        assert!(cache.pending.len() <= 16 && cache.traps.len() <= 16 && cache.open.len() <= 16);

        let _ = fs::remove_dir_all(&root);
    }
}
