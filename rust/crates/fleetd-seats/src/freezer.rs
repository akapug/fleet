//! The seat freezer: gen3 `fleetd/seats/freezeverb.py` (the cgroup v2 writer the readers already parse), the
//! `fleet seat freeze` / `fleet seat thaw` verbs over it, and the sweep that releases a dated freeze.
//!
//! ONE WRITER. The wall front ([`crate::wallfront::NativeFreezer`]) and the verbs freeze and thaw through the same
//! functions here, so a record the front wrote is the record `fleet seat thaw` removes, and the reads
//! ([`crate::lifecycle::read_freeze`], duty 10's burn lines) judge the bytes both wrote.
//!
//! - **The record** `<global>/.state/<proxy.freeze_record_dir>/<seat>.json` (freezeverb.py:67-71): written under
//!   `<record>.lock` before any unit is frozen, removed after the kernel reads every unit thawed, with one `thawed`
//!   row appended to `thawed.jsonl` beside it (freezeverb.py:76-79, the only trace a thaw leaves).
//! - **What is frozen**: the leaf `.scope`/`.service` units of the seat's `agents-<fold>.slice` that hold processes and
//!   not this one (freezeverb.py:120-131). The slice itself is never frozen.
//! - **The kernel**: `1`/`0` into each unit's `cgroup.freeze`, read back through `cgroup.events` until it settles within
//!   `proxy.freeze_verify_s` (freezeverb.py:197-221). A failed freeze undoes itself; a failed thaw leaves the record.
//!
//! THE DEADMAN IS THE SWEEP. gen3 armed a detached shell per freeze that thawed at `until` plus
//! `proxy.freeze_deadman_grace_s`. Those processes died with the box (12-07: all four deadmen named by live records were
//! gone), and a freeze record outlived them. Here the release is [`sweep`], run by the wall front's process every
//! `proxy.freeze_reprobe_s`: a record past its horizon plus the grace is thawed, and a dated quota hold the wall front
//! wrote ([`WALL_HOLD_REASON`]) is thawed as soon as its pool reads headroom on a reading taken after the freeze, even when
//! no front holds it any more (12-07 01:30 PT: one worker seat stayed frozen until 12-10 after its front was gone, and
//! was thawed by hand). A freeze a hand made (`--because` words) is released only at its horizon or by `fleet seat thaw`.
//!
//! THE NOTE AND THE PANE (gen3 interrupts.py, freezeverb.py `_pid_targets`): [`freeze_noted`] leaves the frozen seat its line
//! ([`crate::notes`]), and [`Target::Pane`] freezes a pane-host seat's own per-pty `.scope`, proven by the pane handle every
//! process in it carries. NOT CARRIED: the signal to a gen3 deadman (a surviving one finds the record gone at its horizon
//! and removes nothing).

use crate::lifecycle::{freeze_path, read_freeze, FreezeRecord, FREEZE_RECORD_DIR};
use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// freezeverb.py `USAGE`.
pub const USAGE: &str = "usage: fleet seat freeze <seat> --until T --because \"TEXT\" [--json]\n       fleet seat thaw <seat> [--json]";
/// The reason the wall front writes on a dated quota hold (gen3 wallhold.py:234, gen5 wallfront.rs `hold`).
pub const WALL_HOLD_REASON: &str = "wall-front dated quota hold";
/// The `deadman` a verb's freeze records: no process, the sweep releases it at its horizon.
pub const SWEEP_DEADMAN: &str = "fleetd:freeze-sweep";
/// The `by` of a thaw the sweep made.
pub const SWEEP_BY: &str = "freeze-sweep";

/// The settings one freeze, thaw or sweep reads (gen3 defaults: defaults.d/seats.json, quota.json).
#[derive(Debug, Clone)]
pub struct Knobs {
    pub global: PathBuf,
    pub freeze_dir: String,
    pub cgroup_root: PathBuf,
    pub verify_s: f64,
    /// freezeverb.py `deadman_grace` (255-260): `max(1, min(deadman_grace_s, overdue_grace_s - verify_s - 1))`.
    pub grace_s: f64,
    /// freezeverb.py `_arm` (283) / `deadman_script` (261-273, task/7247, task/11868): `float` of
    /// `proxy.freeze_thaw_retry_s` — the seconds the deadman waits between thaw attempts when a thaw fails,
    /// retrying up to `proxy.freeze_deadman_tries` times while the freeze record still names it.
    pub thaw_retry_s: f64,
}

impl Knobs {
    /// Over one settings lookup (the file's value, else gen3's shipped default).
    pub fn of(global: &Path, get: &dyn Fn(&str) -> Option<Value>) -> Knobs {
        let num = |k: &str, d: f64| get(k).and_then(|v| v.as_f64()).filter(|v| v.is_finite()).unwrap_or(d);
        let text = |k: &str, d: &str| get(k).and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()).unwrap_or_else(|| d.to_owned());
        let verify_s = num("proxy.freeze_verify_s", 10.0).clamp(0.1, 86_400.0 * 365.0);
        let grace_s = num("proxy.freeze_deadman_grace_s", 120.0).min(num("seat_availability.overdue_grace_s", 300.0) - verify_s - 1.0).max(1.0);
        let thaw_retry_s = num("proxy.freeze_thaw_retry_s", 1.0);
        Knobs {
            global: global.to_path_buf(),
            freeze_dir: text("proxy.freeze_record_dir", FREEZE_RECORD_DIR),
            cgroup_root: PathBuf::from(text("seat_availability.cgroup_root", "/sys/fs/cgroup")),
            verify_s,
            grace_s,
            thaw_retry_s,
        }
    }

    /// Over `<global>/settings.json` (an unreadable file reads as the shipped defaults).
    pub fn read(global: &Path) -> Knobs {
        let map = crate::duty::read_settings_map(global).unwrap_or_default();
        Knobs::of(global, &|k| map.get(k).cloned())
    }

    fn root(&self) -> PathBuf { fs::canonicalize(&self.cgroup_root).unwrap_or_else(|_| self.cgroup_root.clone()) }
}

// ---- the kernel (freezeverb.py:105-221) -------------------------------------------------------------------------------

fn fold_seat(seat: &str) -> String {
    seat.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

/// freezeverb.py `slice_dir` (105-117): the seat's `agents.slice/agents-<fold>.slice`, under the user manager this process
/// runs in, else directly under the cgroup root.
fn find_slice_dir(root: &Path, seat: &str) -> Option<PathBuf> {
    let rel = Path::new("agents.slice").join(format!("agents-{}.slice", fold_seat(seat)));
    if let Ok(bytes) = read_regular(Path::new("/proc/self/cgroup")) {
        for line in String::from_utf8_lossy(&bytes).lines() {
            if let Some((_, cg_rel)) = line.split_once("::") {
                if let Some(at) = cg_rel.find(".service/") {
                    let cand = root.join(cg_rel[..at + 8].trim_start_matches('/')).join(&rel);
                    if cand.is_dir() { return Some(cand); }
                }
            }
        }
    }
    let direct = root.join(&rel);
    direct.is_dir().then_some(direct)
}

fn cgroup_procs(dir: &Path) -> BTreeSet<u32> {
    let (mut pids, mut stack) = (BTreeSet::new(), vec![dir.to_path_buf()]);
    while let Some(cur) = stack.pop() {
        if let Ok(bytes) = read_regular(&cur.join("cgroup.procs")) {
            pids.extend(String::from_utf8_lossy(&bytes).split_whitespace().filter_map(|t| t.parse::<u32>().ok()));
        }
        if let Ok(entries) = fs::read_dir(&cur) {
            for p in entries.flatten().map(|e| e.path()) {
                if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) { stack.push(p); }
            }
        }
    }
    pids
}

/// freezeverb.py `targets` (120-131).
fn cgroup_targets(slice_dir: &Path) -> Vec<(String, PathBuf)> {
    let my_pid = std::process::id();
    let Ok(entries) = fs::read_dir(slice_dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if !(name.ends_with(".scope") || name.ends_with(".service")) || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let members = cgroup_procs(&path);
        if !members.is_empty() && !members.contains(&my_pid) { out.push((name, path)); }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// freezeverb.py `kernel_frozen` (197-212): `cgroup.events`, then `cgroup.freeze`; a gone cgroup reads thawed.
pub fn kernel_frozen(cg: &Path) -> Option<bool> {
    if let Ok(bytes) = read_regular(&cg.join("cgroup.events")) {
        for line in String::from_utf8_lossy(&bytes).lines() {
            if let Some(("frozen", v)) = line.split_once(' ') { return Some(v.trim() == "1"); }
        }
    }
    match read_regular(&cg.join("cgroup.freeze")) {
        Ok(b) => match String::from_utf8_lossy(&b).trim() { "1" => Some(true), "0" => Some(false), _ => None },
        Err(_) => (!cg.is_dir()).then_some(false),
    }
}

/// freezeverb.py `_set_frozen` (225-235): a thaw of a cgroup already gone is done.
fn set_cgroup_frozen(cg: &Path, on: bool) -> Result<(), String> {
    let path = cg.join("cgroup.freeze");
    let mut opts = OpenOptions::new();
    opts.write(true).truncate(true);
    match open_no_follow(&path, &mut opts, false) {
        Ok(mut f) => f.write_all(if on { b"1" } else { b"0" }).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if !on && e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// freezeverb.py `_settle` (215-222): the cgroups that never read `want` (thawed also counts gone) in `verify_s`.
fn settle_cgroups(cgs: &[PathBuf], want: bool, verify_s: f64) -> Vec<PathBuf> {
    let wait = if verify_s.is_nan() || verify_s <= 0.0 {
        Duration::ZERO
    } else {
        fleetd_infra::time::safe_duration_secs(verify_s.min(86_400.0 * 365.0))
    };
    let deadline = Instant::now().checked_add(wait).unwrap_or_else(Instant::now);
    loop {
        let left: Vec<PathBuf> = cgs.iter().filter(|cg| kernel_frozen(cg) != Some(want) && (want || cg.is_dir())).cloned().collect();
        if left.is_empty() || Instant::now() >= deadline { return left; }
        thread::sleep(Duration::from_millis(50));
    }
}

fn shown(cgs: &[PathBuf]) -> String { cgs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ") }

// ---- the record -------------------------------------------------------------------------------------------------------

fn lock_of(path: &Path) -> Result<LockGuard, String> {
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(5), Duration::from_millis(20)).map_err(|e| format!("freeze lock: {e}"))
}

fn write_record(path: &Path, rec: &FreezeRecord) -> Result<(), String> {
    if let Some(parent) = path.parent() { create_private_dirs(parent).map_err(|e| format!("the freeze record would not write ({e})"))?; }
    let _guard = lock_of(path)?;
    let mut bytes = serde_json::to_vec_pretty(rec).map_err(|e| format!("freeze encode: {e}"))?;
    bytes.push(b'\n');
    replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the freeze record would not write ({e})"))
}

/// Under the record's lock: one `thawed` row, then the record removed (freezeverb.py:432-444).
fn remove_record(k: &Knobs, seat: &str, by: Option<&str>, now: f64, rec: &FreezeRecord) -> Result<(), String> {
    let path = freeze_path(&k.global, &k.freeze_dir, seat);
    let _guard = lock_of(&path)?;
    // The row carries the record as it stood on disk (gen3 dumps the dict it read), never a re-typed copy.
    let frozen = read_regular(&path).ok().and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok()).unwrap_or_else(|| json!(rec));
    let row = json!({"kind": "thawed", "seat": seat, "by": by, "at": now, "frozen": frozen});
    let mut line = serde_json::to_vec(&row).map_err(|e| format!("thawed row: {e}"))?;
    line.push(b'\n');
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).append(true).mode(0o600);
    let history = path.with_file_name("thawed.jsonl");
    open_no_follow(&history, &mut opts, false).and_then(|mut f| f.write_all(&line))
        .map_err(|e| format!("the thawed row would not write ({e}); the record stays"))?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("the freeze record would not be removed ({e})")),
    }
}

// ---- freeze and thaw --------------------------------------------------------------------------------------------------

/// What a freeze came to.
#[derive(Debug)]
pub enum Froze {
    Froze(FreezeRecord),
    /// No live unit to freeze (no slice, or none holding a process): nothing was written.
    NoTarget(String),
}

/// freezeverb.py `freeze` (340-394) without the detached deadman: targets, record, freeze, kernel read; a failed step
/// undoes the ones before it, so a record never stands for a seat that is not frozen.
#[allow(clippy::too_many_arguments)]
pub fn freeze(k: &Knobs, seat: &str, until: f64, reason: &str, by: Option<&str>, deadman: &str, target: &Target<'_>, now: f64) -> Result<Froze, String> {
    if !crate::record::valid_name(seat) || matches!(seat, "." | "..") {
        return Err(format!("invalid seat name {seat:?}"));
    }
    if !until.is_finite() || until <= now {
        return Err(format!("--until must be a finite instant ahead of now, not {until}"));
    }
    let reason = reason.trim();
    if reason.is_empty() { return Err("a freeze records WHY: --because \"<the words>\" is required".into()); }
    let root = k.root();
    let targets = match target {
        Target::Slice => {
            let Some(slice) = find_slice_dir(&root, seat) else {
                return Ok(Froze::NoTarget(format!("no agents-{}.slice cgroup on this box (its home is not a seat home here, or the slice exited)", fold_seat(seat))));
            };
            let found = cgroup_targets(&slice);
            if found.is_empty() { return Ok(Froze::NoTarget(format!("no live unit in {} holds the seat's processes", slice.display()))); }
            found
        }
        Target::Pane { pids, handle, proc_root } => match pane_targets(&root, seat, pids, handle, proc_root) {
            Ok(found) => found,
            Err(why) => return Ok(Froze::NoTarget(why)),
        },
    };
    let old = match read_freeze(&k.global, &k.freeze_dir, seat) { (rec, None) => rec, (_, Some(why)) => return Err(why) };
    let units: Vec<String> = targets.iter().map(|(u, _)| u.clone()).collect();
    let cgs: Vec<PathBuf> = targets.iter().map(|(_, p)| p.clone()).collect();
    let rels: Vec<String> = cgs.iter().filter_map(|p| p.strip_prefix(&root).ok().map(|r| r.to_string_lossy().into_owned())).collect();
    let prior: Vec<Value> = old.as_ref().and_then(|o| o.rest.get("deadman")).filter(|d| d.as_str() != Some(deadman)).cloned().into_iter().collect();
    let mut rest = Map::new();
    rest.insert("by".into(), by.map_or(Value::Null, |b| json!(b)));
    rest.insert("unit".into(), json!(units[0]));
    rest.insert("units".into(), json!(units));
    rest.insert("cgroups".into(), json!(rels));
    rest.insert("deadman".into(), json!(deadman));
    rest.insert("superseded".into(), Value::Array(prior));
    let rec = FreezeRecord {
        seat: Some(seat.to_owned()), frozen_at: Some(now), until: Some(until),
        reason: Some(reason.chars().take(400).collect()), generation: Some(old.and_then(|r| r.generation).unwrap_or(0) + 1), rest,
    };
    let path = freeze_path(&k.global, &k.freeze_dir, seat);
    write_record(&path, &rec)?;
    let mut why = cgs.iter().find_map(|cg| set_cgroup_frozen(cg, true).err());
    if why.is_none() {
        let left = settle_cgroups(&cgs, true, k.verify_s);
        if !left.is_empty() { why = Some(format!("the kernel never read frozen for {}", shown(&left))); }
    }
    let Some(why) = why else { return Ok(Froze::Froze(rec)) };
    for cg in &cgs { let _ = set_cgroup_frozen(cg, false); }
    let left = settle_cgroups(&cgs, false, k.verify_s);
    if !left.is_empty() { return Err(format!("{why}; the undo did not read thawed for {}, so the record stays", shown(&left))); }
    let _ = lock_of(&path).map(|_g| fs::remove_file(&path));
    Err(why)
}

/// Where a freeze looks for the seat's units (freezeverb.py `freeze`'s `pids` switch).
pub enum Target<'a> {
    /// The leaf units of the seat's own `agents-<fold>.slice`.
    Slice,
    /// A pane-host seat (a vendor CLI in an Orca pane) owns no slice: the pane host's per-pty `.scope` its live pids sit in,
    /// every process there carrying `handle` as its `ORCA_TERMINAL_HANDLE` (`proc_root` is `/proc` live).
    Pane { pids: &'a [i32], handle: &'a str, proc_root: &'a Path },
}

/// Whether the seat has its own `agents-<fold>.slice` here (the slice path of [`freeze`]).
pub fn has_slice(k: &Knobs, seat: &str) -> bool { find_slice_dir(&k.root(), seat).is_some() }

/// The environment name a pane host gives every process in a pane (gen3 procs.py `PANE_ENV`).
pub const PANE_ENV: &str = "ORCA_TERMINAL_HANDLE";

fn unit_name(name: &str) -> bool {
    (name.ends_with(".scope") || name.ends_with(".service"))
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'\\' | b'-'))
}

fn pane_of(pid: u32, proc_root: &Path) -> Option<String> {
    // fail-open-allow: an environ that will not read names no pane, so its process reads foreign and the freeze is refused.
    let bytes = fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    bytes.split(|b| *b == 0).find_map(|kv| kv.strip_prefix(format!("{PANE_ENV}=").as_bytes()).map(|v| String::from_utf8_lossy(v).into_owned()))
}

/// freezeverb.py `_pid_targets` (134-194): the `.scope`(s) the seat's pids sit in, never a `.slice` or `.service` ancestor
/// (which would hold sibling panes), and only a scope whose every process carries the pane's handle. An unread cgroup or
/// environ is UNKNOWN, never absence, so it refuses.
fn pane_targets(root: &Path, seat: &str, pids: &[i32], handle: &str, proc_root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    if !root.is_dir() { return Err(format!("the cgroup root {} is not here", root.display())); }
    if handle.is_empty() { return Err("no pane handle evidence, so a pid's cgroup cannot be proven this pane's alone".into()); }
    let mut wanted: Vec<i32> = pids.iter().copied().filter(|p| *p > 0).collect();
    wanted.sort_unstable();
    wanted.dedup();
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let real_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    for pid in wanted {
        // fail-open-allow: a cgroup file that will not read refuses the freeze (custody UNKNOWN) on the next line.
        let rel = fs::read_to_string(proc_root.join(pid.to_string()).join("cgroup")).ok()
            .and_then(|t| t.lines().find_map(|l| l.split_once("::").map(|(_, p)| p.to_owned())).filter(|p| p.starts_with('/')))
            .ok_or_else(|| format!("process {pid}'s cgroup did not read; pane custody is UNKNOWN"))?;
        let joined = real_root.join(rel.trim_start_matches('/'));
        let real = fs::canonicalize(&joined).unwrap_or(joined);
        let Some(inside) = real.strip_prefix(&real_root).ok().filter(|r| !r.as_os_str().is_empty()) else {
            return Err(format!("process {pid}'s cgroup {rel} is outside {}", root.display()));
        };
        let cg = root.join(inside);
        let base = cg.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !base.ends_with(".scope") || !unit_name(&base) {
            return Err(format!("process {pid} sits in {base}, which is not one pane's .scope; freezing it could hold processes that are not this seat's"));
        }
        if found.iter().any(|(_, p)| *p == cg) { continue; }
        let members = cgroup_procs(&cg);
        if members.is_empty() { return Err(format!("{} holds no process now; the seat moved before the freeze", cg.display())); }
        let foreign: Vec<String> = members.iter().filter(|m| pane_of(**m, proc_root).as_deref() != Some(handle)).take(8).map(u32::to_string).collect();
        if !foreign.is_empty() {
            return Err(format!("{} holds process{} {} without pane {handle}'s handle; refusing to freeze a scope that is not provably this pane's alone",
                cg.display(), if foreign.len() > 1 { "es" } else { "" }, foreign.join(", ")));
        }
        found.push((base, cg));
    }
    if found.is_empty() { return Err(format!("no live process of {seat} names a cgroup")); }
    Ok(found)
}

/// gen3 `interrupts.freeze` (interrupts.py:266-296): [`freeze`] with the frozen seat's note around it. The note is PENDING
/// before the freezer runs and `typed` only when this call's record stands afterwards (else `failed`, and the seat reads
/// nothing). A note that will not write refuses a hand's freeze (`required`) and nothing is frozen; a meter's freeze runs
/// without it, since its fallback, a stopped pane, tells the seat less.
#[allow(clippy::too_many_arguments)]
pub fn freeze_noted(k: &Knobs, seat: &str, until: f64, reason: &str, by: Option<&str>, deadman: &str, target: &Target<'_>, ask: &crate::notes::Ask<'_>, required: bool, now: f64) -> Result<Froze, String> {
    let before = read_freeze(&k.global, &k.freeze_dir, seat).0.and_then(|r| r.generation);
    let note = match crate::notes::leave(&k.global, seat, ask, "pending", now) {
        Ok(rec) => rec.get("id").and_then(Value::as_str).map(str::to_owned),
        Err(why) if required => return Err(format!("the frozen seat's note would not write ({why}), so nothing was frozen")),
        Err(why) => { eprintln!("fleet: the freeze of {seat} runs with no note, which would not write: {why}"); None }
    };
    let got = freeze(k, seat, until, reason, by, deadman, target, now);
    if let Some(id) = note {
        let stands = matches!(got, Ok(Froze::Froze(_))) || read_freeze(&k.global, &k.freeze_dir, seat).0.and_then(|r| r.generation).is_some_and(|g| Some(g) != before);
        if let Err(why) = crate::notes::mark(&k.global, seat, &id, if stands { "typed" } else { "failed" }) {
            eprintln!("fleet: the freeze note of {seat} could not be settled: {why}");
        }
    }
    got
}

/// What a thaw came to (freezeverb.py `thaw`'s None / True / False).
#[derive(Debug, PartialEq)]
pub enum Thawed {
    NotFrozen,
    Thawed,
    /// Nothing proved thawed, so the record stays: the words say why.
    Unproven(String),
}

/// freezeverb.py `thaw` (402-445). `Err` is a record that will not read, or will not go after a proven thaw.
pub fn thaw(k: &Knobs, seat: &str, by: Option<&str>, now: f64) -> Result<Thawed, String> {
    if !crate::record::valid_name(seat) || matches!(seat, "." | "..") {
        return Err(format!("invalid seat name {seat:?}"));
    }
    let rec = match read_freeze(&k.global, &k.freeze_dir, seat) {
        (Some(rec), None) => rec,
        (None, None) => return Ok(Thawed::NotFrozen),
        (_, Some(why)) => return Err(why),
    };
    let root = k.root();
    let mut cgs = Vec::new();
    for rel in rec.rest.get("cgroups").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        let Some(rel) = rel.as_str().filter(|r| Path::new(r).components().all(|c| matches!(c, Component::Normal(_)))) else {
            return Ok(Thawed::Unproven(format!("the freeze record of {seat} names a cgroup outside the cgroup root; nothing is touched")));
        };
        let joined = root.join(rel);
        let resolved = fs::canonicalize(&joined).unwrap_or(joined);
        if !resolved.starts_with(&root) || resolved == root {
            return Ok(Thawed::Unproven(format!("the freeze record of {seat} names a cgroup outside the cgroup root; nothing is touched")));
        }
        cgs.push(resolved);
    }
    if cgs.is_empty() { return Ok(Thawed::Unproven(format!("the freeze record of {seat} names no cgroup; nothing is touched"))); }
    let mut failed: Vec<String> = cgs.iter().filter_map(|cg| set_cgroup_frozen(cg, false).err()).collect();
    let left = settle_cgroups(&cgs, false, k.verify_s);
    if !left.is_empty() { failed.push(format!("the kernel does not read thawed for {}", shown(&left))); }
    if !failed.is_empty() { return Ok(Thawed::Unproven(failed.join("; "))); }
    remove_record(k, seat, by, now, &rec)?;
    Ok(Thawed::Thawed)
}

// ---- the sweep (the deadman, and the dated hold's re-probe) -----------------------------------------------------------

/// Whether one seat's pool has headroom on a reading taken after `since` (the wall front's meter read).
pub type Headroom<'a> = &'a dyn Fn(&str, f64) -> crate::wallfront::HeadroomStatus;

/// What one sweep did: the lines of the thaws it made, and the records it could not judge or thaw.
#[derive(Debug, Default, PartialEq)]
pub struct Swept {
    pub thawed: Vec<String>,
    pub failed: Vec<String>,
}

/// Why a record is due for release now, or None. The horizon is every record's (gen3's deadman, `until + grace`); a
/// pool's headroom releases only a dated quota hold the wall front wrote, on a reading taken after the freeze.
pub fn due(k: &Knobs, seat: &str, rec: &FreezeRecord, now: f64, headroom: Headroom<'_>) -> Option<String> {
    let until = rec.until.filter(|u| u.is_finite())?;
    if now >= until + k.grace_s {
        return Some(format!("its planned thaw {} passed", crate::lifecycle::epoch_ts(until).unwrap_or_default()));
    }
    let since = rec.frozen_at.filter(|t| t.is_finite())?;
    (rec.reason.as_deref() == Some(WALL_HOLD_REASON) && headroom(seat, since) == crate::wallfront::HeadroomStatus::Available)
        .then(|| "its pool reads headroom again".to_owned())
}

/// Every freeze record under `k` that is [`due`], thawed inside the seat's custody fence. `skip` names seats a live
/// wall front holds itself (its own gate and probe release them). An unreadable record is reported, never thawed on a guess.
pub fn sweep(k: &Knobs, chat_dir: &Path, now: f64, skip: &BTreeSet<String>, headroom: Headroom<'_>) -> Swept {
    let mut out = Swept::default();
    let dir = k.global.join(".state").join(&k.freeze_dir);
    let Ok(entries) = fs::read_dir(&dir) else { return out };
    let mut seats: Vec<String> = entries.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_owned)).collect();
    seats.sort();
    for seat in seats.into_iter().filter(|s| !skip.contains(s)) {
        let rec = match read_freeze(&k.global, &k.freeze_dir, &seat) {
            (Some(rec), None) => rec,
            (None, None) => continue,
            (_, Some(why)) => { out.failed.push(format!("{seat}: {why}")); continue; }
        };
        let Some(why) = due(k, &seat, &rec, now, headroom) else { continue };
        let _fence = match crate::record::enter_custody(chat_dir, &seat) {
            Ok(f) => f,
            Err(e) => { out.failed.push(format!("{seat}: {e}")); continue; }
        };
        if !matches!(read_freeze(&k.global, &k.freeze_dir, &seat), (Some(ref again), None) if again.generation == rec.generation) { continue; }
        match thaw(k, &seat, Some(SWEEP_BY), now) {
            Ok(Thawed::Thawed) => out.thawed.push(format!("{seat} THAWED: {why}")),
            Ok(Thawed::NotFrozen) => {}
            Ok(Thawed::Unproven(w)) | Err(w) => out.failed.push(format!("{seat}: {why}, but {w}")),
        }
    }
    out
}

/// The one answer a freeze prints (freezeverb.py `lines`, 448-452).
pub fn froze_line(seat: &str, rec: &FreezeRecord) -> String {
    format!(
        "fleet seat freeze: {seat} is FROZEN until {} ({}); its process tree takes no keystroke and no new work until \
         `fleet seat thaw {seat}` or the deadman at the horizon",
        rec.until.and_then(crate::lifecycle::epoch_ts).unwrap_or_default(),
        rec.reason.as_deref().unwrap_or("None"),
    )
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn settle_cgroups_guards_non_finite_negative_and_huge_verify_s() {
        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30] {
            let left = settle_cgroups(&[], true, bad);
            assert!(left.is_empty(), "expected empty result for verify_s={bad}");
        }
    }
}
