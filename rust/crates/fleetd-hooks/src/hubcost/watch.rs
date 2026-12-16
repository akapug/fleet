//! The resident hub-cost watch (gen3 `fleetd/hooks/hubcost.py` `watch_pending`, `tick`, `_stop`, `stop_note`,
//! `_reclaim`, `_watch`), the slice gen5 can enforce today.
//!
//! WHAT IS PORTED. A pending call (`hubcost_pend`'s `<state_root>/.state/hubcost/pending/<id>.json`, written when an
//! allowed PreToolUse:Bash/Monitor answer leaves — gen3's `<id>.k` plus `watch_pending` registration, which gen5 does
//! unconditionally at the answer, hotfix 22f48ad2b9c8) whose trap half (`<state_root>/.state/hub-cost/<id>`, the same
//! `c`/`s`/`u`/times format gen3's `read_trap` parses) names a `fleet-call-` scope is read each pass: the scope's
//! `cpu.stat` `usage_usec` minus the trap's start gives the call's CPU seconds. While the call is still inside
//! `hub_cost.background_wall_s` of its pend (`hub_cost.watch_s`-paced passes bound the overshoot), `hub_cost.cap` on and
//! CPU at `hub_cost.heavy_cpu_s` stops it exactly as gen3's `_stop`: the `.stop` note first (the wrapper's EXIT trap
//! cats it to the seat), SIGTERM to every pid in the scope's `cgroup.procs`, then `cgroup.kill` after
//! `hub_cost.stop_grace_s`. A call that is only Fab transport (`hub_cost.transport_shapes`, the anti-recursion
//! exception) is noted, never stopped — gen3's `host_note`. A `.stop` file or an ended trap with an empty scope
//! reclaims the call's files, gen3's `_forget`; files no live scope can still read are reclaimed past
//! `hub_cost.call_file_age_s`, gen3's `_reclaim`.
//!
//! WHAT IS OWED (named, not faked). The long-call judgment — `hub_cost.rate_cores` over `hub_cost.rate_window_s`,
//! `_rate`'s sample deque, the quiet-spin `_stuck` I/O proof, `_seats`' per-seat sum and `_window_cpu` — so a call past
//! `background_wall_s` is only ever reclaimed here, never rate-stopped; `_host_of`'s full transport proof
//! (shellread + the shape grammar + `_proven_light` over the learned book) — the transport check here is the single
//! simple `fab <shape>` command only, everything else stops as gen3's empty book would; the stop note's placement
//! advice (`node_needs`/`whole_spelling`/`no_node_form`, the rung's fab spelling) — the note carries gen3's measured
//! sentence without the `how` clause. Stopped heavy short calls and un-stopped finished traps are credited into
//! `<state_root>/.state/hub-cost-native.jsonl` via [`super::book::append_native_row`] for the learned book.
//!
//! The driver is one `hub-cost-watch` thread per [`crate::facts::capacity_hubcost::SnapshotClock`] (one per opened
//! HooksDuty, the resident's look clock), sleeping `hub_cost.watch_s` between passes — gen3's `_watch` loop minus its
//! wake event and `maintain` (the book fold/publish/sweep stays the snapshot clock's and `warm`'s).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt;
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
const WATCH_CACHE_MAX: usize = 4096;

type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let st = fs::symlink_metadata(path).ok()?;
    st.file_type().is_file().then_some((
        st.dev(),
        st.ino(),
        st.size(),
        st.mtime(),
        st.mtime_nsec(),
        st.ctime(),
        st.ctime_nsec(),
    ))
}

#[derive(Clone, Debug)]
struct CachedPending {
    command: String,
    recorded_at: Option<f64>,
    keys: Vec<Value>,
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
    CachedPending { command, recorded_at, keys }
}

/// Thread-local bounded stat-keyed cache owned by the `hub-cost-watch` loop:
/// pending `.json` rows are immutable once written and trap files only change when the shell exits,
/// so caching by `(dev, ino, size, mtime, ctime)` avoids re-reading hundreds of unchanged files every `hub_cost.watch_s`.
#[derive(Default)]
pub(crate) struct WatchCache {
    pending: HashMap<PathBuf, (FileStamp, Option<CachedPending>)>,
    traps: HashMap<PathBuf, (FileStamp, Option<TrapSaid>)>,
}

impl WatchCache {
    fn read_pending(&mut self, path: &Path) -> Option<CachedPending> {
        let stamp = file_stamp(path)?;
        if let Some((cached_stamp, cached)) = self.pending.get(path) {
            if *cached_stamp == stamp {
                return cached.clone();
            }
        }
        let parsed = read_no_follow(path, MAX_PEND_BYTES, false)
            .ok()
            .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
            .map(|row| parse_pending_row(&row));
        if file_stamp(path) == Some(stamp) {
            if self.pending.len() >= WATCH_CACHE_MAX && !self.pending.contains_key(path) {
                self.pending.clear();
            }
            self.pending.insert(path.to_path_buf(), (stamp, parsed.clone()));
        }
        parsed
    }

    fn read_trap(&mut self, path: &Path) -> Option<TrapSaid> {
        let Some(stamp) = file_stamp(path) else {
            self.traps.remove(path);
            return None;
        };
        if let Some((cached_stamp, cached)) = self.traps.get(path) {
            if *cached_stamp == stamp {
                return cached.clone();
            }
        }
        let parsed = read_trap(path);
        if file_stamp(path) == Some(stamp) {
            if self.traps.len() >= WATCH_CACHE_MAX && !self.traps.contains_key(path) {
                self.traps.clear();
            }
            self.traps.insert(path.to_path_buf(), (stamp, parsed.clone()));
        }
        parsed
    }

    fn retain_active(&mut self, live_pending: &HashSet<PathBuf>, live_traps: &HashSet<PathBuf>) {
        self.pending.retain(|p, _| live_pending.contains(p));
        self.traps.retain(|p, _| live_traps.contains(p));
    }
}

/// gen3 `hubcost.CGROUP`: where the call scopes' cgroups are read (module data in gen3 so a test points it at a fake
/// tree; here it is [`pass`]'s `cgroup_root` argument, [`spawn`] passes this).
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";

fn num(settings: &BTreeMap<String, Value>, key: &str, default: f64) -> f64 {
    setting(settings, key).and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(default)
}

fn flag(settings: &BTreeMap<String, Value>, key: &str, default: bool) -> bool {
    setting(settings, key).and_then(Value::as_bool).unwrap_or(default)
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

/// gen3 `_SAFE_PATH` minus the separators a tool_use_id may never carry (`watch_pending` refuses `/` and `..`).
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// gen3 `read_trap`: `{cgroup, start, end, cpu, wall, done}` from a trap file's text — CPU from the scope's usage
/// delta when both ends were read, else from `times`; `done` says the shell's exit wrote its part.
#[derive(Clone, Debug, Default)]
pub(crate) struct TrapSaid {
    pub(crate) cgroup: Option<String>,
    pub(crate) start: Option<i64>,
    pub(crate) end: Option<i64>,
    pub(crate) cpu: Option<f64>,
    pub(crate) wall: Option<f64>,
    pub(crate) done: bool,
}

/// gen3 `_seconds`: one `times` token, `NmNs` (minutes digits, seconds a float), else None.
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
    // fail-open-allow: gen3 `_read` answers None for an unreadable trap half; the call is simply not judged this pass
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

/// gen3 `_usage`: the scope's CPU microseconds so far, or None when it is gone or unreadable.
fn usage(cgroup_root: &Path, cgroup: &str) -> Option<i64> {
    let dir = cgroup_dir(cgroup_root, cgroup)?;
    // fail-open-allow: gen3 `_usage` answers None for a gone or unreadable cpu.stat; the call waits for the next pass
    let (bytes, _) = read_no_follow(&dir.join("cpu.stat"), MAX_CGROUP_STAT_BYTES, false).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .find_map(|line| line.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())
}

/// gen3 `_members`: the scope's pids from `cgroup.procs`, empty when it is gone or unreadable.
fn members(cgroup_root: &Path, cgroup: &str) -> Vec<i64> {
    let Some(dir) = cgroup_dir(cgroup_root, cgroup) else { return Vec::new() };
    // fail-open-allow: gen3 `_members` answers [] for a gone or unreadable cgroup.procs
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

/// gen3 `_forget`: remove a call's trap halves, its `.stop` note and its wrapper script.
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

/// gen3 `_age`: seconds since anything of this call's was written — its newest trap half or `.stop`, 0 when it has
/// none left (the pending row's own mtime stands in for a call no trap half ever named).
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

/// Remove the pending row and the call's trap files once nothing can still read them (gen3 `_reclaim`'s removal half;
/// the scope-alive and age gates are the caller's).
fn reclaim(state_root: &Path, id: &str, pend: &Path) {
    let _ = fs::remove_file(pend);
    forget(state_root, id);
}

/// gen3 `stop_note`'s measured sentence for a call stopped on its own CPU bound (`why`/`rate` are the owed
/// long-call paths; `how`, the rung's placement advice, is owed — see the module head).
fn stop_note(cpu: f64, heavy_cpu_s: f64) -> String {
    format!(
        "[fleet] stopped: this call spent {:.0} s of CPU on the machine every seat shares, over hub_cost.heavy_cpu_s ({heavy_cpu_s:.0}).\n",
        cpu
    )
}

/// gen3 `host_note`: a host-bound call's cost, and why it was not stopped.
fn host_note(cpu: f64, heavy_cpu_s: f64) -> String {
    format!(
        "[fleet] this call spent {:.0} s of CPU on the machine every seat shares, over hub_cost.heavy_cpu_s ({heavy_cpu_s:.0}), and was not stopped: it runs `fab` transport (hub_cost.transport_shapes); recursively sending that client through Fab would not move its payload.\n",
        cpu
    )
}

/// The anti-recursion exception's enforceable slice: the whole command is ONE simple `fab <transport shape>` invocation
/// — no shell metacharacter, no quote the word-split would misread, first word `fab` (any path), and its verb chain opens
/// one of `hub_cost.transport_shapes`. Everything else is not proven transport here and stops as gen3's empty book
/// would (gen3 `_host_of` needs `_proven_light` cells the book does not have yet).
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

/// gen3 `_stop`'s kill half: SIGTERM to everything in the scope now, `cgroup.kill` after `hub_cost.stop_grace_s` if
/// anything remains (gen3's daemon `pk.timer`; this thread is the same lifetime — it dies with the resident). The
/// crate denies `unsafe`, so the signal goes through `kill -TERM` — one process for the whole member list, errors
/// (already gone, not ours) ignored exactly as gen3's `except OSError: pass`.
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
            thread::sleep(grace);
            let Some(dir) = cgroup_dir(&root, &cgroup) else { return };
            if !members(&root, &cgroup).is_empty() {
                let _ = write_no_follow(&dir.join("cgroup.kill"), "1");
            }
        })
        .ok();
}

/// One watch pass over `<state_root>/.state/hubcost/pending` (gen3 `tick`'s enforceable slice plus `_reclaim`).
/// `now` is epoch seconds; `cgroup_root` is gen3's `CGROUP` (a fake tree in tests).
pub fn pass(
    state_root: &Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
    cgroup_root: &Path,
) -> WatchReport {
    pass_with_cache(state_root, settings, now, cgroup_root, None)
}

pub(crate) fn pass_with_cache(
    state_root: &Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
    cgroup_root: &Path,
    mut cache: Option<&mut WatchCache>,
) -> WatchReport {
    let mut report = WatchReport::default();
    let pending_dir = state_root.join(".state/hubcost/pending");
    let Ok(files) = regular_files(&pending_dir) else {
        if let Some(c) = cache {
            c.pending.clear();
            c.traps.clear();
        }
        return report;
    };
    let traps = state_root.join(".state/hub-cost");
    let cap = flag(settings, "hub_cost.cap", true);
    let heavy_cpu_s = num(settings, "hub_cost.heavy_cpu_s", 60.0);
    let background_wall_s = num(settings, "hub_cost.background_wall_s", 30.0);
    let stop_grace_s = num(settings, "hub_cost.stop_grace_s", 3.0);
    let call_file_age_s = num(settings, "hub_cost.call_file_age_s", 172800.0);
    let mut seen_pending: HashSet<PathBuf> = HashSet::new();
    let mut seen_traps: HashSet<PathBuf> = HashSet::new();
    for pend in files {
        let Some(name) = pend.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(id) = name.strip_suffix(".json") else { continue };
        if !safe_id(id) {
            continue;
        }
        report.examined += 1;
        let trap_path = traps.join(id);
        if cache.is_some() {
            seen_pending.insert(pend.clone());
            seen_traps.insert(trap_path.clone());
        }
        // fail-open-allow: gen3 reads an unreadable held row as absent; the call is skipped, never stopped blind
        let Some(parsed_pend) = (match cache.as_deref_mut() {
            Some(c) => c.read_pending(&pend),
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
            Some(c) => c.read_trap(&trap_path),
            None => read_trap(&trap_path),
        };
        let stop_path = traps.join(format!("{id}.stop"));
        let scope = said.as_ref().and_then(|s| s.cgroup.clone());
        let live = scope.as_deref().is_some_and(|c| c.contains("fleet-call-") && !members(cgroup_root, c).is_empty());
        // A stopped or noted call, or an ended shell whose scope still runs, keeps its files until the scope is empty
        // (gen3's `_OPEN` retention); an ended call with an empty scope is credited (when un-stopped) and reclaimed at once.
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
                }
                report.reclaimed += 1;
            }
            continue;
        }
        // gen3 `_reclaim`: files no live scope can still read go once they are `hub_cost.call_file_age_s` old.
        if !live && age(state_root, id, &pend, now) >= call_file_age_s {
            reclaim(state_root, id, &pend);
            if let Some(c) = cache.as_deref_mut() {
                c.pending.remove(&pend);
                c.traps.remove(&trap_path);
            }
            report.reclaimed += 1;
            continue;
        }
        let (Some(cgroup), Some(start)) = (scope, said.as_ref().and_then(|s| s.start)) else { continue };
        if !cgroup.contains("fleet-call-") {
            continue;
        }
        let Some(used) = usage(cgroup_root, &cgroup) else { continue };
        let cpu = used.saturating_sub(start) as f64 / 1e6;
        // Only the short-call bound is ported: gen3's `short` is `age_known && elapsed < background_wall_s`, its
        // elapsed born at the pend. Past the wall the rate-window judgment is owed, so nothing is enforced there.
        let Some(pended) = recorded_at else { continue };
        let elapsed = now - pended;
        if !(cap && elapsed >= 0.0 && elapsed < background_wall_s && cpu >= heavy_cpu_s) {
            continue;
        }
        if is_fab_transport(command, settings) {
            if !stop_path.exists() {
                let _ = write_no_follow(&stop_path, &host_note(cpu, heavy_cpu_s));
            }
            continue;
        }
        if write_no_follow(&stop_path, &stop_note(cpu, heavy_cpu_s)).is_err() {
            continue;
        }
        if !parsed_pend.keys.is_empty() {
            let _ = super::book::append_native_row(state_root, &parsed_pend.keys, Some(cpu), Some(elapsed), None, now);
        }
        arm_stop(cgroup_root, cgroup, stop_grace_s);
        report.stopped += 1;
    }
    if let Some(c) = cache {
        c.retain_active(&seen_pending, &seen_traps);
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

/// Spawn the resident's `hub-cost-watch` thread for `state_root` (gen3 `_watch`): a `hub_cost.watch_s` pass loop,
/// serving the state root it started under until the handle stops it.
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
                let _ = pass_with_cache(&root, &settings, now, &cgroup_root, Some(&mut cache));
                // gen3 `sweep(now)` -> `_prune_scripts`: the wrapper retention runs on the resident clock every
                // `hub_cost.sweep_s` (not only once at start), a bounded batch per pass (hubcost::prune_scripts).
                if now - last_prune >= sweep_s {
                    last_prune = now;
                    let _ = super::prune_scripts_with_settings(&root, &settings, now);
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

    fn thread_io() -> (u64, u64) {
        let text = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        let mut rchar = 0u64;
        let mut syscr = 0u64;
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("rchar:") {
                rchar = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("syscr:") {
                syscr = v.trim().parse().unwrap_or(0);
            }
        }
        (rchar, syscr)
    }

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
}
