//! The disk step of the resident gc loop: declared classes with per-class retention, aged RAM scratch archived before it is freed, and the empty `agents-pid*.slice` units reaped.
//!
//! THE LAYOUT IS DECLARED, NEVER GUESSED, AND SHIPS EMPTY: each class names its roots (`disk.class.<name>.paths`) and its
//! idle age. What a class does is code: tool_caches renames idle children of a cache root into the trash, or deletes one no
//! rename can bring there; idle_unowned moves to the cold
//! tier; ram_scratch, seat_scratch and job_scratch archive through the scratch eviction pair before they free; fleet_estate
//! renames into `disk.trash_path` (`fleet-disk/<UTC stamp>-<n>/<abs path>`, a folder per entry, which trash-reap ages and deletes) only when no
//! process holds or names a match, no open lane lease names it and it holds no work: a match with git data or a patch or a
//! note in it is listed in the plan as kept, for a reader. One moves-ledger row per rename. What the trash holds of this
//! class stays `disk.class.fleet_estate.trash_days`. A place a setting names as a record is never taken (gc_keep.rs). A path under or holding a fence, younger than its bound, held by a process, a link,
//! another user's, or unreadable is kept, and UNKNOWN frees nothing.
//!
//! NOTHING GOES WITHOUT A PLAN. A dry pass writes what it would move or delete down (gc_plan.rs); `disk.auto_apply` lets a
//! scheduled pass act on the plan it just wrote, and an asked apply names a reviewed one. An entry the plan does not list,
//! or that changed since, stays; each move and each deletion is a row in the moves ledger before it happens and after.
//!
//! THE SLICES HAVE THEIR OWN SWITCH, `disk.slices.auto_apply`, on by default. Every start of an agent's program without a seat
//! name (its version asked, a one-line print run, a person's own session) gets `<prefix><pid>.slice` from the entry script
//! beside this program, so that each such start has a memory limit of its own: in one shared slice a person's session
//! would be killed for another's memory. systemd removes the scope when the program ends and keeps the slice, so somebody
//! has to stop it. Stopping an empty one loses no file, and `disk.auto_apply` guards files: off for two weeks, it left
//! 2,253 empty slices, and the user manager answered no new scope in time.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use crate::gc_keep::Records;
use crate::gc_plan::{Act, Kept, Plan, Row};
use crate::gc_trash::Ident;
use crate::settings::Settings;
use fleetd_seats::census::{is_pid_gone, ProcFs, RealProc};

pub const DAY: f64 = 86400.0;
pub const VOLATILE_FS: [&str; 3] = ["tmpfs", "ramfs", "devtmpfs"];
pub const MOUNTS: &str = "/proc/mounts";
pub const TERMINAL_SUFFIXES: [&str; 2] = [".exit", ".orphaned"];
/// The refusal an archive or cold candidate reads while duty 3's eviction pair is not wired.
pub const EVICTION_PAIR_UNWIRED: &str = "the archive-then-evict pair is not wired in fleet 0.1 yet";

const TOOL_CACHES_IDLE_DAYS: i64 = 1;
const IDLE_UNOWNED_IDLE_DAYS: i64 = 14;
const RAM_SCRATCH_IDLE_DAYS: i64 = 2;
const SEAT_SCRATCH_IDLE_DAYS: i64 = 2;
const JOB_SCRATCH_IDLE_DAYS: i64 = 2;
const MAX_MOVES_PER_RUN: i64 = 4;
const TOOL_CACHES_MAX_MOVES: i64 = 256;
const SLICES_BATCH: usize = 200;
const FLEET_ESTATE_WORK_FILES: &[&str] = &[".patch", ".diff", ".md", ".bundle"];

#[derive(Clone, Copy, Debug)]
pub enum IdleDays {
    Fixed(i64),
    Setting(&'static str),
}

impl IdleDays {
    fn days(self, settings: &Settings) -> f64 {
        match self {
            IdleDays::Fixed(d) => d as f64,
            IdleDays::Setting(k) => settings.number(k),
        }
    }

    fn display(self, settings: &Settings) -> String {
        match self {
            IdleDays::Fixed(d) => d.to_string(),
            IdleDays::Setting(k) => py_value(&settings.value(k)),
        }
    }
}

pub struct Class {
    pub name: &'static str,
    pub unit: &'static str,
    pub act: &'static str,
    pub ram: bool,
    pub seat: bool,
    pub records: Option<&'static str>,
    pub paths: &'static str,
    pub idle: IdleDays,
    pub estate: bool,
}

pub const CLASSES: [Class; 6] = [
    Class { name: "tool_caches", unit: "child", act: "delete", ram: false, seat: false, records: None,
            paths: "disk.class.tool_caches.paths", idle: IdleDays::Fixed(TOOL_CACHES_IDLE_DAYS), estate: false },
    Class { name: "idle_unowned", unit: "match", act: "cold", ram: false, seat: false, records: None,
            paths: "disk.class.idle_unowned.paths", idle: IdleDays::Fixed(IDLE_UNOWNED_IDLE_DAYS), estate: false },
    Class { name: "ram_scratch", unit: "match", act: "archive", ram: true, seat: false, records: None,
            paths: "disk.class.ram_scratch.paths", idle: IdleDays::Fixed(RAM_SCRATCH_IDLE_DAYS), estate: false },
    Class { name: "seat_scratch", unit: "match", act: "archive", ram: false, seat: true, records: Some("disk.class.seat_scratch.records"),
            paths: "disk.class.seat_scratch.paths", idle: IdleDays::Fixed(SEAT_SCRATCH_IDLE_DAYS), estate: false },
    Class { name: "job_scratch", unit: "match", act: "archive", ram: false, seat: false, records: Some("disk.class.job_scratch.records"),
            paths: "disk.class.job_scratch.paths", idle: IdleDays::Fixed(JOB_SCRATCH_IDLE_DAYS), estate: false },
    Class { name: "fleet_estate", unit: "match", act: "trash", ram: false, seat: false, records: None,
            paths: "disk.class.fleet_estate.paths", idle: IdleDays::Setting("disk.class.fleet_estate.idle_days"), estate: true },
];

#[derive(Default, Debug)]
pub struct Report {
    pub acts: Vec<Value>,
    pub would: Vec<Value>,
    pub lines: Vec<String>,
    pub errors: usize,
    /// (empty and rested, reaped) slice units; None when their root did not read.
    pub slices: Option<(usize, usize)>,
    /// What a dry pass would do, a row each, and the plan this pass wrote or was bound to.
    pub planned: Vec<Row>,
    /// What a dry pass keeps because it holds work, a row each in the same plan.
    pub held_work: Vec<Kept>,
    pub plan: Option<Value>,
}

/// What a pass does with the files: say what would go, act on the plan it wrote itself, or act on a reviewed one.
#[derive(Clone, Debug, PartialEq)]
pub enum Files {
    Report,
    Own,
    Reviewed(Plan),
}

/// What a pass may do beyond reporting: move and delete files, stop empty slices. A bool is both or neither.
#[derive(Clone, Debug, PartialEq)]
pub struct Live {
    pub files: Files,
    pub slices: bool,
}

impl From<bool> for Live {
    fn from(all: bool) -> Self {
        Live { files: if all { Files::Own } else { Files::Report }, slices: all }
    }
}

impl Report {
    fn note(&mut self, text: String) {
        self.lines.push(text);
    }

    fn unknown(&mut self, text: String) {
        self.lines.push(format!("  UNKNOWN {text}; nothing freed"));
    }

    fn act(&mut self, kind: &str, text: String, apply: bool) {
        self.lines.push(format!("  {} {text}", if apply { "" } else { "[DRY] would" }));
        if apply { self.acts.push(json!([kind, text])) } else { self.would.push(json!([kind, text])) }
    }
}

/// This process's real uid (Python's os.getuid).
fn getuid() -> u32 {
    fleetd_infra::fs::current_uid()
}

fn expand(text: &str) -> String {
    crate::gc_retain::expand_user(text).to_string_lossy().replace("{uid}", &getuid().to_string())
}

fn under(path: &str, base: &str) -> bool {
    path == base || path.starts_with(&format!("{}/", base.trim_end_matches('/')))
}

fn guarded(path: &str, fences: &[String]) -> bool {
    fences.iter().any(|f| under(path, f) || under(f, path))
}

fn real(p: &Path) -> String {
    crate::prune::lenient_realpath(p).to_string_lossy().into_owned()
}

/// Python glob.glob for `*` and `?` within a component: a wildcard never matches a leading dot.
pub fn glob(pattern: &str) -> Vec<PathBuf> {
    let absolute = pattern.starts_with('/');
    let mut paths = vec![PathBuf::from(if absolute { "/" } else { "." })];
    for part in pattern.split('/').filter(|p| !p.is_empty()) {
        let mut next = Vec::new();
        for base in &paths {
            if part.contains(['*', '?']) {
                let Ok(listing) = fs::read_dir(base) else { continue };
                for entry in listing.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !name.starts_with('.') && wild(part.as_bytes(), name.as_bytes()) {
                        next.push(base.join(name));
                    }
                }
            } else {
                let path = base.join(part);
                if fs::symlink_metadata(&path).is_ok() {
                    next.push(path);
                }
            }
        }
        paths = next;
    }
    if absolute { paths } else { paths.into_iter().map(|p| p.strip_prefix(".").map(Path::to_path_buf).unwrap_or(p)).collect() }
}

fn wild(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => wild(&p[1..], s) || (!s.is_empty() && wild(p, &s[1..])),
        (Some(b'?'), Some(_)) => wild(&p[1..], &s[1..]),
        (Some(a), Some(b)) if a == b => wild(&p[1..], &s[1..]),
        _ => false,
    }
}

fn sorted_glob(raw: &str) -> Vec<PathBuf> {
    let mut got = glob(&expand(raw));
    got.sort();
    got
}

/// Every fence: `disk.never`, `disk.kept_paths` (each glob's matches, else the path itself) and `gc.protected_paths`.
fn fences(settings: &Settings) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["disk.never", "disk.kept_paths"] {
        for raw in settings.words(key) {
            let got = glob(&expand(&raw));
            if got.is_empty() {
                out.push(expand(&raw));
            } else {
                out.extend(got.iter().map(|p| real(p)));
            }
        }
    }
    out.extend(crate::gc_retain::fences(settings).iter().map(|p| p.to_string_lossy().into_owned()));
    out
}

fn mtime_f(md: &fs::Metadata) -> f64 {
    md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9
}

fn exc(e: &io::Error) -> String {
    crate::py_exc_name(e)
}

/// The newest mtime in the tree, or the first one after `young_after`; Err on any unreadable entry. Never follows a link.
fn newest(path: &Path, young_after: f64) -> Result<f64, String> {
    let (mut newest, mut stack) = (0.0f64, vec![path.to_path_buf()]);
    while let Some(here) = stack.pop() {
        let md = fs::symlink_metadata(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
        newest = newest.max(mtime_f(&md));
        if newest > young_after {
            break;
        }
        if md.is_dir() {
            let rd = fs::read_dir(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
            stack.extend(rd.flatten().map(|e| e.path()));
        }
    }
    Ok(newest)
}

/// (holds no regular file, newest mtime, bytes); Err on any unreadable entry. It stops at a tree that has a file and a write
/// after `young_after`: kept, and in use, so its size decides nothing (a pass walked 1.7 million such nodes to print it).
fn emptiness(path: &Path, young_after: f64) -> Result<(bool, f64, u64), String> {
    let (mut empty, mut newest, mut size, mut stack) = (true, 0.0f64, 0u64, vec![path.to_path_buf()]);
    while let Some(here) = stack.pop() {
        let md = fs::symlink_metadata(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
        newest = newest.max(mtime_f(&md));
        if md.is_dir() {
            let rd = fs::read_dir(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
            stack.extend(rd.flatten().map(|e| e.path()));
        } else if md.is_file() {
            empty = false;
            size += md.size();
        }
        if !empty && newest > young_after {
            break;
        }
    }
    Ok((empty, newest, size))
}

/// [(mount point, fstype)] longest first; Err when unreadable.
pub fn mount_table(path: &str) -> Result<Vec<(String, String)>, String> {
    // On Linux, /proc/mounts is a kernel symlink to self/mounts; resolve only that well-known path so
    // arbitrary caller-supplied symlinks remain refused by read_regular.
    let target = if path == "/proc/mounts" { Path::new("/proc/self/mounts") } else { Path::new(path) };
    let bytes = fleetd_infra::fs::read_regular(target)
        .map_err(|e| format!("mount table unreadable ({})", exc(&e)))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| "mount table unreadable (UnicodeDecodeError)".to_string())?;
    let mut rows: Vec<(String, String)> = text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|r| r.len() >= 3).map(|r| (r[1].replace("\\040", " "), r[2].to_string())).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0.len()));
    Ok(rows)
}

fn fstype(path: &str, table: &[(String, String)]) -> Result<String, String> {
    table.iter().find(|(point, _)| under(path, point)).map(|(_, fs)| fs.clone()).ok_or_else(|| format!("no mount holds {path}"))
}

/// The candidate units of one declared path entry, and the roots that would not list.
fn units(class: &Class, root_glob: &str) -> (Vec<PathBuf>, Vec<String>) {
    let roots = sorted_glob(root_glob);
    if class.unit == "match" {
        return (roots, Vec::new());
    }
    let (mut out, mut bad) = (Vec::new(), Vec::new());
    for root in roots {
        match fs::read_dir(&root) {
            Ok(rd) => {
                let mut kids: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                kids.sort();
                out.extend(kids);
            }
            Err(e) => bad.push(format!("{} ({})", root.display(), exc(&e))),
        }
    }
    (out, bad)
}

fn seat_records(settings: &Settings) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for raw in settings.words("disk.class.seat_scratch.records") {
        for path in glob(&expand(&raw)) {
            let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if let Some(stem) = base.strip_suffix(".jsonl") {
                out.insert(stem.to_string());
            }
        }
    }
    out
}

fn record_dirs(settings: &Settings) -> Vec<PathBuf> {
    settings.words("disk.class.job_scratch.records").iter().flat_map(|raw| sorted_glob(raw)).collect()
}

/// 'live' | 'terminal' | 'absent' for the job record keyed `name`; Err when a record dir will not list.
fn record_state(dirs: &[PathBuf], name: &str) -> Result<&'static str, String> {
    let mut seen = false;
    for dir in dirs {
        let names: BTreeSet<String> = fs::read_dir(dir).map_err(|e| format!("job-record dir {} unreadable ({})", dir.display(), exc(&e)))?
            .flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        if !names.contains(&format!("{name}.spec")) {
            continue;
        }
        seen = true;
        if TERMINAL_SUFFIXES.iter().any(|s| names.contains(&format!("{name}{s}"))) {
            continue;
        }
        return Ok("live");
    }
    Ok(if seen { "terminal" } else { "absent" })
}

fn proc_bytes(base: &Path, leaf: &str) -> io::Result<Vec<u8>> {
    fleetd_infra::fs::read_head(&base.join(leaf), 1 << 20)
}

fn is_uuid(s: &[u8]) -> bool {
    s.len() == 36 && s.iter().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { *c == b'-' } else { c.is_ascii_hexdigit() })
}

/// The tokens a process's argv or environ names: split on NUL, whitespace and `=`, plus every uuid-shaped substring.
fn tokens(raw: &[u8]) -> BTreeSet<String> {
    let text = String::from_utf8_lossy(raw);
    let mut out: BTreeSet<String> = text.split(|c: char| c == '\0' || c == '=' || c.is_whitespace()).map(str::to_string).collect();
    let b = text.as_bytes();
    let mut i = 0;
    while i + 36 <= b.len() {
        if is_uuid(&b[i..i + 36]) {
            out.insert(text[i..i + 36].to_string());
            i += 36;
        } else {
            i += 1;
        }
    }
    out
}

fn seat_excused(base: &Path) -> io::Result<bool> {
    let status = proc_bytes(base, "status")?;
    let status = String::from_utf8_lossy(&status);
    match status.lines().find_map(|l| l.strip_prefix("State:")).and_then(|s| s.split_whitespace().next()) {
        Some("Z" | "X") => return Ok(true),
        Some(_) => {}
        None => return Ok(false),
    }
    let comm = proc_bytes(base, "comm")?;
    let comm = String::from_utf8_lossy(&comm).trim().to_string();
    let versioned = {
        let mut parts = comm.split('.');
        let first = parts.next().unwrap_or("");
        !first.is_empty() && first.bytes().all(|c| c.is_ascii_digit())
            && comm.split('.').nth(1).is_some_and(|p| p.bytes().next().is_some_and(|c| c.is_ascii_digit()))
    };
    Ok(!(comm == "claude" || comm == "claude.exe" || versioned))
}

const SEAT_CENSUS_CACHE_MAX_ENTRIES: usize = 4096;
const SEAT_CENSUS_CACHE_MAX_BYTES: usize = 16 << 20;

#[derive(Clone, Debug)]
struct SeatPidEntry {
    starttime: u64,
    exec_stamp: u64,
    comm: String,
    exe: Option<String>,
    token_ids: Vec<u32>,
}

/// Bounded, interned per-process token cache for [`seat_census`]: skips re-reading `/proc/<pid>/cmdline`
/// and `/proc/<pid>/environ` when an owned process's `(pid, starttime, exec_stamp, comm, exe)` is unchanged
/// since the prior pass (mirroring `fleetd_seats::census::WalkPidCache`). Failed/unread PIDs are never
/// cached, and exited PIDs are pruned on every pass when the compacted table replaces the prior snapshot.
#[derive(Default)]
struct SeatCensusCache {
    strings: Vec<String>,
    entries: BTreeMap<i32, SeatPidEntry>,
    approx_bytes: usize,
}

static SEAT_CENSUS_CACHE: OnceLock<Mutex<Arc<SeatCensusCache>>> = OnceLock::new();

fn seat_census_cache() -> &'static Mutex<Arc<SeatCensusCache>> {
    SEAT_CENSUS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "housekeeping.gc_disk.seat_census",
                "gc_disk.rs:SEAT_CENSUS_CACHE",
                "bounded interned (pid, starttime, exec_stamp, comm, exe) token cache for gc_disk::seat_census",
            )
            .bound(SEAT_CENSUS_CACHE_MAX_ENTRIES)
            .bound_bytes(SEAT_CENSUS_CACHE_MAX_BYTES as u64);
            let Some(lock) = SEAT_CENSUS_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(lock, |r, c| r.entries(c.entries.len()).bytes(c.approx_bytes as u64).estimate())])
        });
        Mutex::new(Arc::new(SeatCensusCache::default()))
    })
}

fn intern_token(
    strings: &mut Vec<String>,
    intern: &mut HashMap<String, u32>,
    approx_bytes: &mut usize,
    tok: &str,
) -> u32 {
    if let Some(&id) = intern.get(tok) {
        return id;
    }
    let id = strings.len() as u32;
    let owned = tok.to_owned();
    *approx_bytes = approx_bytes.saturating_add(owned.len() + 64);
    intern.insert(owned.clone(), id);
    strings.push(owned);
    id
}

/// One pass over `proc` -> (tokens some live process of this user names, complete). Keep every name already
/// observed, even if the next read loses the pid. Check status and comm after a failed read: a vanished task
/// does not block the pass, but a still-readable potential session makes it incomplete.
fn seat_census(proc: &Path) -> Result<(BTreeSet<String>, bool), String> {
    let real_proc = real(proc) == real(Path::new("/proc"));
    seat_census_with_cache(proc, real_proc, real_proc.then(seat_census_cache))
}

fn seat_census_with_cache(
    proc: &Path,
    real_proc: bool,
    cache: Option<&Mutex<Arc<SeatCensusCache>>>,
) -> Result<(BTreeSet<String>, bool), String> {
    let (me, self_pid) = (getuid(), real_proc.then(|| std::process::id().to_string()));
    let pids: Vec<String> = fs::read_dir(proc).map_err(|e| format!("the process table could not be listed ({})", exc(&e)))?
        .flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).collect();
    let (mut named, mut unread) = (BTreeSet::new(), false);
    let Some(cache_lock) = cache else {
        for pid in pids {
            if self_pid.as_deref() == Some(pid.as_str()) {
                continue;
            }
            let base = proc.join(&pid);
            match fs::metadata(&base) {
                Ok(m) if m.uid() == me => {}
                _ => continue,
            }
            let (argv, env) = (proc_bytes(&base, "cmdline"), proc_bytes(&base, "environ"));
            for raw in [&argv, &env].into_iter().flatten() {
                named.extend(tokens(raw));
            }
            if argv.is_err() || env.is_err() {
                match seat_excused(&base) {
                    Ok(true) => {}
                    Err(e) if is_pid_gone(&e) => continue,
                    _ => unread = true,
                }
            }
        }
        return Ok((named, !unread));
    };

    let prev = cache_lock
        .lock()
        .map(|g| Arc::clone(&*g))
        .unwrap_or_else(|e| Arc::clone(&*e.into_inner()));
    let proc_reader = RealProc { root: proc.to_path_buf() };
    let mut next_strings: Vec<String> = Vec::new();
    let mut intern: HashMap<String, u32> = HashMap::new();
    let mut next_entries: BTreeMap<i32, SeatPidEntry> = BTreeMap::new();
    let mut next_bytes: usize = 0;

    for pid in pids {
        if self_pid.as_deref() == Some(pid.as_str()) {
            continue;
        }
        let base = proc.join(&pid);
        match fs::metadata(&base) {
            Ok(m) if m.uid() == me => {}
            _ => continue,
        }
        if let Ok(pid_i32) = pid.parse::<i32>() {
            if let Ok(Some((stat, exec_stamp))) = proc_reader.stat_exec(pid_i32) {
                let exe = proc_reader.link(pid_i32, "exe").ok();
                if let Some(hit) = prev.entries.get(&pid_i32).filter(|e| {
                    e.starttime == stat.starttime
                        && e.exec_stamp == exec_stamp
                        && e.comm == stat.comm
                        && e.exe == exe
                }) {
                    let entry_overhead = 96 + stat.comm.len() + exe.as_ref().map_or(0, String::len) + hit.token_ids.len() * 4;
                    if next_entries.len() < SEAT_CENSUS_CACHE_MAX_ENTRIES
                        && next_bytes.saturating_add(entry_overhead) <= SEAT_CENSUS_CACHE_MAX_BYTES
                    {
                        let mut new_ids = Vec::with_capacity(hit.token_ids.len());
                        for &old_id in &hit.token_ids {
                            if let Some(tok) = prev.strings.get(old_id as usize) {
                                new_ids.push(intern_token(&mut next_strings, &mut intern, &mut next_bytes, tok));
                            }
                        }
                        next_bytes = next_bytes.saturating_add(entry_overhead);
                        next_entries.insert(pid_i32, SeatPidEntry {
                            starttime: stat.starttime,
                            exec_stamp,
                            comm: stat.comm,
                            exe,
                            token_ids: new_ids,
                        });
                    } else {
                        for &old_id in &hit.token_ids {
                            if let Some(tok) = prev.strings.get(old_id as usize) {
                                named.insert(tok.clone());
                            }
                        }
                    }
                    continue;
                }
                let (argv, env) = (proc_bytes(&base, "cmdline"), proc_bytes(&base, "environ"));
                let mut pid_tokens = BTreeSet::new();
                for raw in [&argv, &env].into_iter().flatten() {
                    pid_tokens.extend(tokens(raw));
                }
                if argv.is_ok() && env.is_ok() {
                    let entry_overhead = 96 + stat.comm.len() + exe.as_ref().map_or(0, String::len) + pid_tokens.len() * 4;
                    if next_entries.len() < SEAT_CENSUS_CACHE_MAX_ENTRIES
                        && next_bytes.saturating_add(entry_overhead) <= SEAT_CENSUS_CACHE_MAX_BYTES
                    {
                        let mut token_ids = Vec::with_capacity(pid_tokens.len());
                        for tok in &pid_tokens {
                            token_ids.push(intern_token(&mut next_strings, &mut intern, &mut next_bytes, tok));
                        }
                        next_bytes = next_bytes.saturating_add(entry_overhead);
                        next_entries.insert(pid_i32, SeatPidEntry {
                            starttime: stat.starttime,
                            exec_stamp,
                            comm: stat.comm,
                            exe,
                            token_ids,
                        });
                    } else {
                        named.extend(pid_tokens);
                    }
                    continue;
                }
                named.extend(pid_tokens);
                match seat_excused(&base) {
                    Ok(true) => {}
                    Err(e) if is_pid_gone(&e) => continue,
                    _ => unread = true,
                }
                continue;
            }
        }
        let (argv, env) = (proc_bytes(&base, "cmdline"), proc_bytes(&base, "environ"));
        for raw in [&argv, &env].into_iter().flatten() {
            named.extend(tokens(raw));
        }
        if argv.is_err() || env.is_err() {
            match seat_excused(&base) {
                Ok(true) => {}
                Err(e) if is_pid_gone(&e) => continue,
                _ => unread = true,
            }
        }
    }

    named.extend(next_strings.iter().cloned());
    let updated = Arc::new(SeatCensusCache {
        strings: next_strings,
        entries: next_entries,
        approx_bytes: next_bytes,
    });
    match cache_lock.lock() {
        Ok(mut g) => *g = updated,
        Err(e) => *e.into_inner() = updated,
    }
    Ok((named, !unread))
}

fn is_held(path: &str, held: &BTreeSet<String>) -> bool {
    held.iter().any(|h| under(h, path))
}

fn py_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(f)) => fleetd_infra::pyjson::float_repr(f),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

/// The trash the disk step renames into (`disk.trash_path`) and its filesystem; None when none is declared.
fn declared_trash(settings: &Settings) -> Result<Option<(String, u64)>, String> {
    let raw = settings.text("disk.trash_path");
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let trash = expand(raw.trim());
    match fs::symlink_metadata(&trash) {
        Ok(m) if m.is_dir() => Ok(Some((trash, m.dev()))),
        Ok(_) => Err(format!("disk.trash_path {trash} is not a directory")),
        Err(e) => Err(crate::py_os_error(&e, Some(&trash))),
    }
}

/// The tool_caches class: each idle child of a cache root nothing holds, renamed into the trash when that is on its
/// filesystem, else deleted. Dry it lists them; bound to `plan` it acts on that plan's entries alone.
#[allow(clippy::too_many_arguments)] // the settings, the plan, the clock, the report, the three readings custody asks, the hooks
fn run_caches(settings: &Settings, plan: Option<&Plan>, now: f64, rep: &mut Report, proc: &Path, global_dir: Option<&Path>,
              mut fences: Vec<String>, hooks: &EstateHooks) {
    let class = &CLASSES[0];
    let name = class.name;
    let entries = settings.words(class.paths);
    if entries.is_empty() {
        return;
    }
    let bound = class.idle.days(settings) * DAY;
    let max_moves = TOOL_CACHES_MAX_MOVES;
    let trash = match declared_trash(settings) {
        Ok(t) => t,
        Err(e) => {
            rep.unknown(format!("class {name}: {e}"));
            return;
        }
    };
    let shelf = trash.as_ref().map(|(t, _)| Path::new(t).join(CACHE_SUBDIR).join(crate::gc_retain::stamp_of(now)));
    fences.extend(trash.as_ref().map(|(t, _)| real(Path::new(t))));
    fences.extend(moves_ledger(settings, global_dir).and_then(|l| l.parent().map(real)));
    let mover = match plan {
        None => None,
        Some(plan) => match Mover::open(settings, global_dir, name, shelf, plan, now, hooks, rep) {
            Some(m) => Some((plan, m)),
            None => return,
        },
    };
    let records = match Records::read(settings, global_dir) {
        Ok(r) => r,
        Err(e) => {
            rep.unknown(format!("class {name}: {e}"));
            return;
        }
    };
    let tools = settings.words("disk.class.tool_caches.tools");
    let mut unknown_tool: std::collections::BTreeMap<PathBuf, usize> = std::collections::BTreeMap::new();
    let (mut census, me, mut seen, mut gone) = (EstateCensus::new(proc, false), getuid(), BTreeSet::new(), 0i64);
    for entry in entries {
        let (found, bad) = units(class, &entry);
        for why in bad {
            rep.unknown(format!("class {name} root {why}"));
        }
        for path in found {
            let rp = real(&path);
            let Ok(md) = fs::symlink_metadata(&path) else { continue };
            if md.file_type().is_symlink() || !(md.is_dir() || md.is_file()) || md.uid() != me || guarded(&rp, &fences) || !seen.insert(rp.clone()) {
                continue;
            }
            let planned = mover.as_ref().map(|(plan, _)| plan.entry(name, &rp));
            if planned == Some(None) {
                continue;
            }
            if let Some(key) = records.over(Path::new(&rp)) {
                rep.note(format!("  KEPT {name} {}: {key} names a record there", path.display()));
                continue;
            }
            if !crate::gc_keep::tool_cache(&tools, Path::new(&rp)) {
                *unknown_tool.entry(path.parent().unwrap_or(Path::new("/")).to_path_buf()).or_default() += 1;
                continue;
            }
            if gone >= max_moves {
                rep.note(format!("  move budget ({TOOL_CACHES_MAX_MOVES}) spent; {} waits", path.display()));
                return;
            }
            let ident = match scanned(&rp) {
                Ok(id) => id,
                Err(e) => {
                    rep.unknown(format!("{name} {}: unreadable ({})", path.display(), exc(&e)));
                    continue;
                }
            };
            let act = if trash.as_ref().is_some_and(|(_, dev)| *dev == md.dev()) { Act::Move } else { Act::Delete };
            if let Some(why) = planned.flatten().and_then(|row| not_as_planned(row, act, ident)) {
                rep.note(format!("  KEPT {name} {}: {why}", path.display()));
                continue;
            }
            let TreeWalk { newest: newest_t, size, record, .. } = match tree_walk(&path, now - bound, &records, None) {
                Ok(got) => got,
                Err(e) => {
                    rep.unknown(format!("{name}: {e}"));
                    continue;
                }
            };
            if now - newest_t < bound {
                continue;
            }
            if let Some(why) = record {
                rep.note(format!("  KEPT {name} {}: {why}", path.display()));
                continue;
            }
            let idle_d = (now - newest_t) / DAY;
            let label = format!("{name} {} ({} MB, idle {idle_d:.1} d){}", path.display(), size >> 20,
                                if act == Act::Move { ", into the trash" } else { ", deleted: no declared trash is on its filesystem" });
            let (held, unread) = match census.fresh().held.clone() {
                Ok(got) => got,
                Err(e) => {
                    rep.unknown(format!("{name}: {e}"));
                    continue;
                }
            };
            if !complete(&unread, proc, std::slice::from_ref(&rp)) {
                rep.unknown(format!("{name}: the process census is incomplete"));
                continue;
            }
            if is_held(&rp, &held) {
                rep.note(format!("  HELD {}: a process holds it; kept", path.display()));
                continue;
            }
            let Some((_, mover)) = &mover else {
                rep.act(name, label, false);
                rep.planned.push(Row { class: name.into(), path: rp, act, identity: ident, bytes: size });
                gone += 1;
                continue;
            };
            let judged = Judged { path: &path, real: &rp, label: &label, ident, size, idle_d,
                                  why: format!("no write for {idle_d:.1} d (bound {} d); no process holds it; as planned", crate::py_g(bound / DAY)) };
            let went = match act {
                Act::Move => mover.move_to_trash(&judged, &|| Ok(None), rep),
                Act::Delete => mover.delete(&judged, rep),
            };
            match went {
                Went::Gone => gone += 1,
                Went::Kept | Went::Skipped => {}
                Went::Stop => return,
            }
        }
    }
    for (root, n) in unknown_tool {
        rep.note(format!("  KEPT {name} {}: {n} entries no known tool made (disk.class.tool_caches.tools, or a CACHEDIR.TAG)", root.display()));
    }
}

/// Why a planned entry is no longer what its row says, or None.
fn not_as_planned(row: &Row, act: Act, ident: Ident) -> Option<String> {
    if row.act != act {
        return Some("the plan has it go another way than it would now".into());
    }
    (row.identity != ident).then(|| "changed since it was planned".into())
}

#[allow(clippy::too_many_arguments)] // the settings, the plan, the clock, the report, the three readings custody asks, the hooks
pub fn run_classes(settings: &Settings, plan: Option<&Plan>, now: f64, rep: &mut Report, proc: &Path, mounts: &str, global_dir: Option<&Path>, hooks: &EstateHooks) {
    let mut fences = fences(settings);
    let me = getuid();
    let moves_left = MAX_MOVES_PER_RUN;
    let cold_path = settings.text("disk.cold_path");
    if !cold_path.is_empty() {
        const COLD_SUBDIR: &str = "fab-disk";
        fences.push(real(&Path::new(&expand(&cold_path)).join(COLD_SUBDIR)));
    }
    if plan.is_some() {
        return run_caches(settings, plan, now, rep, proc, global_dir, fences, hooks);
    }
    let mut table: Option<Vec<(String, String)>> = None;
    for class in CLASSES.iter().filter(|c| !c.estate) {
        let name = class.name;
        rep.note(format!("disk class {name}: {}, idle {} d", class.act, class.idle.display(settings)));
        if class.act == "delete" {
            run_caches(settings, None, now, rep, proc, global_dir, fences.clone(), hooks);
            continue;
        }
        let bound = class.idle.days(settings) * DAY;
        let (mut seat_named, mut seat_recs) = (None, None);
        if class.seat {
            let recs = seat_records(settings);
            if recs.is_empty() {
                rep.unknown(format!("class {name} declares no session record ({})", class.records.unwrap_or("")));
                continue;
            }
            match seat_census(proc) {
                Err(e) => {
                    rep.unknown(format!("class {name}: {e}"));
                    continue;
                }
                Ok((_, false)) => {
                    rep.unknown(format!("class {name}: the process census is incomplete"));
                    continue;
                }
                Ok((named, true)) => seat_named = Some(named),
            }
            seat_recs = Some(recs);
        }
        let mut records = None;
        if class.records.is_some() && !class.seat {
            let dirs = record_dirs(settings);
            if dirs.is_empty() {
                rep.unknown(format!("class {name} declares no job-record dir ({})", class.records.unwrap_or("")));
                continue;
            }
            records = Some(dirs);
        }
        for entry in settings.words(class.paths) {
            let (found, bad) = units(class, &entry);
            for why in bad {
                rep.unknown(format!("class {name} root {why}"));
            }
            for path in found {
                let rp = real(&path);
                let Ok(md) = fs::symlink_metadata(&path) else { continue };
                if md.file_type().is_symlink() || !(md.is_dir() || md.is_file()) || md.uid() != me || guarded(&rp, &fences) {
                    continue;
                }
                if !md.is_dir() {
                    continue;
                }
                let leaf = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut idle = false;
                if let (Some(named), Some(recs)) = (&seat_named, &seat_recs) {
                    if named.contains(&leaf) {
                        rep.note(format!("  LIVE {}: a live process names it; kept", path.display()));
                        continue;
                    }
                    if !recs.contains(&leaf) {
                        let (empty, newest_t, size) = match emptiness(&path, now - bound) {
                            Ok(got) => got,
                            Err(e) => {
                                rep.unknown(format!("{name}: {e}"));
                                continue;
                            }
                        };
                        if !empty && now - newest_t < bound {
                            rep.note(format!("  UNNAMED {}: UNKNOWN, no session record names it; written in the last {} d; kept (has content — unknown is not dead; name it to reclaim)",
                                             path.display(), crate::py_g(bound / DAY)));
                            continue;
                        }
                        if !empty {
                            rep.note(format!("  UNNAMED {}: UNKNOWN, no session record names it; {} MB, idle {:.1} d; kept (has content — unknown is not dead; name it to reclaim)",
                                             path.display(), size >> 20, (now - newest_t) / DAY));
                            continue;
                        }
                        if now - newest_t < bound {
                            continue;
                        }
                        idle = true;
                    }
                }
                if !idle {
                    if let Some(dirs) = &records {
                        match record_state(dirs, &leaf) {
                            Err(e) => {
                                rep.unknown(format!("{name}: {e}"));
                                continue;
                            }
                            Ok("live") => {
                                rep.note(format!("  LIVE {}: a live job record names it; kept", path.display()));
                                continue;
                            }
                            Ok("absent") => {
                                rep.note(format!("  UNNAMED {}: no job record names it; kept (unknown is not dead)", path.display()));
                                continue;
                            }
                            Ok(_) => {}
                        }
                    }
                    let newest_t = match newest(&path, now - bound) {
                        Ok(got) => got,
                        Err(e) => {
                            rep.unknown(format!("{name}: {e}"));
                            continue;
                        }
                    };
                    if now - newest_t < bound {
                        continue;
                    }
                    if class.ram {
                        if table.is_none() {
                            match mount_table(mounts) {
                                Ok(t) => table = Some(t),
                                Err(e) => {
                                    rep.unknown(format!("{name}: {e}"));
                                    continue;
                                }
                            }
                        }
                        match fstype(&rp, table.as_deref().unwrap_or(&[])) {
                            Ok(fs) if VOLATILE_FS.contains(&fs.as_str()) => {}
                            Ok(_) => continue,
                            Err(e) => {
                                rep.unknown(format!("{name}: {e}"));
                                continue;
                            }
                        }
                    }
                }
                if class.act == "cold" && cold_path.is_empty() {
                    rep.unknown(format!("{name}: class {name} has no cold tier declared (disk.cold_path)"));
                    continue;
                }
                if moves_left <= 0 {
                    rep.note(format!("  move budget ({MAX_MOVES_PER_RUN}) spent; {} waits", path.display()));
                    continue;
                }
                rep.unknown(format!("{name}: {EVICTION_PAIR_UNWIRED}"));
            }
        }
    }
}

/// fleet_estate's trash subdirectory: a move lands at `<disk.trash_path>/fleet-disk/<UTC stamp>-<n>/<its absolute path>`, the stamp
/// unit trash-reap ages by its name and deletes past `trash.retention_days`.
/// Each entry has a stamp unit of its own, so one the trash reap must hold never holds the others its pass moved. The job outputs
/// only a released room held lie here too, for 30 days (fleetd-tasks trash_release).
pub const ESTATE_SUBDIR: &str = fleetd_tasks::trash_release::SHELF;
/// tool_caches' trash subdirectory, the same shape. The trash reap asks `cache_moved` about git metadata under it.
pub const CACHE_SUBDIR: &str = "fleet-cache";
/// The moves ledger's file name under `<fleet global>/.state` when `gc.moves_ledger` names none.
pub const MOVES_LEDGER: &str = "gc-moves.jsonl";
/// How old the process census fleet_estate judges a match by may be: it is read again when older, so the custody a rename
/// acts on is never staler than this (a census per match would cost a /proc walk per rename).
pub const ESTATE_CENSUS_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(5);

/// The moves ledger's path: `gc.moves_ledger`, else `<fleet global>/.state/gc-moves.jsonl`; None when neither is known.
pub fn moves_ledger(settings: &Settings, global_dir: Option<&Path>) -> Option<PathBuf> {
    let raw = settings.text("gc.moves_ledger");
    if !raw.trim().is_empty() {
        return Some(PathBuf::from(expand(raw.trim())));
    }
    global_dir.map(|g| g.join(".state").join(MOVES_LEDGER))
}

#[derive(Clone)]
struct CacheMove {
    dest: PathBuf,
    dev: u64,
    ino: u64,
    done_ns: i128,
}

fn cache_moved_ledger() -> &'static fleetd_infra::filecache::AppendLogCache<Vec<CacheMove>> {
    static CACHE: std::sync::OnceLock<fleetd_infra::filecache::AppendLogCache<Vec<CacheMove>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| fleetd_infra::filecache::AppendLogCache::new(4))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn fold_cache_moves(chunk: &[u8], mover: &str, out: &mut Vec<CacheMove>) {
    let needle = mover.as_bytes();
    for line in chunk.split(|&b| b == b'\n') {
        if line.is_empty() || (!contains_bytes(line, needle) && !contains_bytes(line, b"\\u")) {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<Value>(line) else { continue };
        let ours = row["mover"] == mover
            && row["phase"] == "done"
            && row["act"] == "move"
            && row["plan"].as_str().is_some_and(|p| !p.is_empty());
        if !ours {
            continue;
        }
        let (Some(dest), Some(dev), Some(ino), Some(done_ns)) = (
            row["dest"].as_str(),
            row["dev"].as_u64(),
            row["ino"].as_u64(),
            row["done_ns"].as_i64(),
        ) else {
            continue;
        };
        out.push(CacheMove { dest: PathBuf::from(dest), dev, ino, done_ns: i128::from(done_ns) });
    }
}

fn match_cache_move(rows: &[CacheMove], unit: &Path) -> Option<(PathBuf, i128)> {
    rows.iter().rev().find_map(|row| {
        if row.dest == unit || !row.dest.starts_with(unit) {
            return None;
        }
        let md = fs::symlink_metadata(&row.dest).ok()?;
        // A disk hands a freed inode number out again at once, so the entry must also have been there when the move ended.
        let born = md.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|t| t.as_nanos() as i128);
        (row.dev == md.dev() && row.ino == md.ino() && born.is_none_or(|b| b <= row.done_ns)).then_some(())?;
        Some((row.dest.clone(), row.done_ns))
    })
}

/// The entry the disk step moved from a declared cache root into the trash folder `unit`, and when (ns since the epoch): the
/// ledger's done row of that class, written for an entry its plan lists, still naming the object that lies there. A cache
/// can be fetched again whatever it holds. None proves nothing: no such row, another object, or a move only a later pass
/// settled (nobody saw when it ended).
pub(crate) fn cache_moved(settings: &Settings, global_dir: &Path, unit: &Path) -> Option<(PathBuf, i128)> {
    use std::io::{Read, Seek, SeekFrom};
    let path = moves_ledger(settings, Some(global_dir))?;
    let cache = cache_moved_ledger();
    if let Some(rows) = cache.settled_hit(&path) {
        return match_cache_move(&rows, unit);
    }
    // fail-open-allow: None fails closed in trash-reap (git metadata is kept, never deleted)
    let mut file = fleetd_infra::fs::open_no_follow(&path, fs::OpenOptions::new().read(true), false).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let post_stamp = fleetd_infra::filecache::FileStamp::from_meta(&meta);
    let (mut rows, start) = match cache.resume_or_hit(&path, &mut file, post_stamp) {
        Ok(rows) => return match_cache_move(&rows, unit),
        Err(state) => state,
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut tail = Vec::new();
    // fail-open-allow: None fails closed in trash-reap (git metadata is kept, never deleted)
    file.read_to_end(&mut tail).ok()?;
    let complete = tail.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mover = format!("gc:disk:{}", CLASSES[0].name);
    fold_cache_moves(&tail[..complete], &mover, &mut rows);
    let read_to = start + complete as u64;
    if read_to > start {
        cache.store(&path, &mut file, post_stamp, read_to, rows.clone());
    }
    if complete < tail.len() {
        fold_cache_moves(&tail[complete..], &mover, &mut rows);
    }
    match_cache_move(&rows, unit)
}

/// Open the moves ledger for append (created 0600, its folder made). A ledger that will not open moves nothing.
// writes: fleet's own
fn ledger_open(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // A link in the ledger's place is refused, never written through.
    fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().append(true).create(true).mode(0o600), false)
}

/// Append one JSON row to the moves ledger.
fn ledger_append(path: &Path, row: &Value) -> io::Result<()> {
    use std::io::Write;
    let mut line = row.to_string();
    line.push('\n');
    let mut file = ledger_open(path)?;
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    if row["phase"] == "intent" {
        fleetd_infra::fs::sync_dir(path.parent().unwrap_or(Path::new("/")))?;
    }
    Ok(())
}

/// Python's os.path.normpath for an absolute path: no empty or `.` parts, each `..` taken back.
fn normpath(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

/// Every absolute path the census tokens name, with each of its ancestors: a match is named when its path is in the set.
/// A token splits on what separates paths inside one argv or environ word (`PATH=/a:/b`, `cd '/x';`).
pub fn named_paths(tokens: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for token in tokens {
        for piece in token.split(|c: char| ":;'\"()<>|&,`".contains(c)) {
            if !piece.starts_with('/') {
                continue;
            }
            let mut here = normpath(piece);
            while here != "/" && !here.is_empty() {
                if !out.insert(here.clone()) {
                    break;
                }
                here = match here.rfind('/') {
                    Some(0) | None => "/".to_string(),
                    Some(i) => here[..i].to_string(),
                };
            }
        }
    }
    out
}

/// The length of a uuid in its text form (8-4-4-4-12 hex digits and four dashes).
const UUID_LEN: usize = 36;

/// Every uuid-shaped substring of a name.
fn uuids(name: &str) -> Vec<&str> {
    let b = name.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i + UUID_LEN <= b.len() {
        if is_uuid(&b[i..i + UUID_LEN]) {
            out.push(&name[i..i + UUID_LEN]);
            i += UUID_LEN;
        } else {
            i += 1;
        }
    }
    out
}

/// The process facts fleet_estate's custody reads, read again when older than ESTATE_CENSUS_MAX_AGE: the paths processes
/// hold (cwd, root, exe, fds) with the pids of this user that would not read, and the tokens and paths their argv and
/// environ name, with whether that read was complete.
struct EstateCensus<'a> {
    proc: &'a Path,
    read_at: Option<std::time::Instant>,
    held: Result<(BTreeSet<String>, Vec<String>), String>,
    named: Result<(BTreeSet<String>, bool), String>,
    paths: BTreeSet<String>,
    /// Whether anybody asks what the processes name (tool_caches asks only what they hold).
    names: bool,
}

impl<'a> EstateCensus<'a> {
    fn new(proc: &'a Path, names: bool) -> Self {
        EstateCensus { proc, names, read_at: None, held: Err(String::new()), named: Err(String::new()), paths: BTreeSet::new() }
    }

    fn fresh(&mut self) -> &mut Self {
        if self.read_at.is_none_or(|t| t.elapsed() > ESTATE_CENSUS_MAX_AGE) {
            self.held = census(self.proc);
            if self.names {
                self.named = seat_census(self.proc);
                self.paths = self.named.as_ref().map(|(tokens, _)| named_paths(tokens)).unwrap_or_default();
            }
            self.read_at = Some(std::time::Instant::now());
        }
        self
    }
}

/// {lane name} an open lane lease names, from the lease book (`worktree:<project>:<lane>` rows, the one book `fab work claim`
/// writes). A lease whose `exp_wall` has passed is not open; a row without one is held open, since this answer only keeps.
/// Only a readable book can establish the absence of a lease.
fn open_lanes(claims: &Result<PathBuf, String>, now: f64) -> Result<BTreeSet<String>, String> {
    let claims = claims.as_ref().map_err(|e| format!("the lane-lease book is not known ({e})"))?;
    let bytes = fleetd_infra::fs::read_regular(claims)
        .map_err(|e| format!("the lane-lease book {} is unreadable ({})", claims.display(), exc(&e)))?;
    let doc: Value = serde_json::from_slice(&bytes)
        .map_err(|_| format!("the lane-lease book {} is unreadable (ValueError)", claims.display()))?;
    let Some(rows) = doc.as_object() else {
        return Err(format!("the lane-lease book {} is not an object", claims.display()));
    };
    let mut lanes = BTreeSet::new();
    for (key, row) in rows {
        let Some(resource) = key.strip_prefix("worktree:") else { continue };
        let Some((_, lane)) = resource.split_once(':').filter(|(project, lane)| !project.is_empty() && !lane.is_empty() && row.is_object()) else {
            return Err(format!("the lane-lease book {} has a malformed worktree grant", claims.display()));
        };
        if row.get("exp_wall").and_then(Value::as_f64).is_some_and(|end| end <= now) {
            continue;
        }
        lanes.insert(lane.to_string());
    }
    Ok(lanes)
}

/// The unit st_blocks counts in (POSIX stat), whatever the filesystem's own block size.
const STAT_BLOCK_BYTES: u64 = 512;

/// One walk of a match: its newest write, allocated bytes, the record a setting names inside it, and its first work file.
#[derive(Default)]
struct TreeWalk {
    newest: f64,
    size: u64,
    record: Option<String>,
    work: Option<PathBuf>,
}

/// One walk that never follows a link. It stops at the first entry written after `young_after` (a live tree is never walked
/// whole: its newest write then reads young, and nothing else is needed). Err on any unreadable entry: unreadable is never
/// idle. `work_ends` are the names work files end in, for a class that asks (gc_keep::is_work).
fn tree_walk(path: &Path, young_after: f64, records: &Records, work_ends: Option<&[&str]>) -> Result<TreeWalk, String> {
    let (mut w, mut stack) = (TreeWalk::default(), vec![path.to_path_buf()]);
    while let Some(here) = stack.pop() {
        let md = fs::symlink_metadata(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
        w.newest = w.newest.max(mtime_f(&md));
        if w.newest > young_after {
            break;
        }
        if w.record.is_none() {
            w.record = records.at(&here).map(|key| format!("{key} names a record in it, {}", here.display()));
        }
        if w.work.is_none() && work_ends.is_some_and(|ends| crate::gc_keep::is_work(&here, md.is_dir(), ends)) {
            w.work = Some(here.clone());
        }
        if md.is_dir() {
            let rd = fs::read_dir(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
            for entry in rd {
                stack.push(entry.map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?.path());
            }
        } else if md.is_file() {
            w.size += md.blocks() * STAT_BLOCK_BYTES;
        }
    }
    Ok(w)
}

/// Convert the seconds field of a filesystem timestamp to the unit of its subsecond field.
const NS_PER_SECOND: i128 = 1_000_000_000;
/// ctime is stamped from the coarse realtime clock, which trails the fine one by up to a tick: the scan mark is taken this
/// far back, so a write just after the mark still reads at or past it.
const SCAN_MARK_SLACK_NS: i128 = NS_PER_SECOND;
/// The name of a custody dir a claim makes beside the match (a dot name, so no class glob ever matches it).
const CUSTODY_PREFIX: &str = ".fleet-estate-custody.";
static CUSTODY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scan_mark() -> i128 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0);
    t - SCAN_MARK_SLACK_NS
}

fn ident_of(st: &fleetd_infra::fs::EntryStat) -> Ident {
    (st.dev, st.ino, st.mode, st.size, st.mtime as i128 * NS_PER_SECOND + st.mtime_nsec as i128)
}

/// The identity of a match read through its held parent, never following a link.
fn scanned(real: &str) -> io::Result<Ident> {
    let (parent, leaf, _) = fleetd_infra::fs::HeldDirectory::open_parent_of(Path::new(real))?;
    parent.stat_child(&leaf).map(|st| ident_of(&st))
}

/// A match held in a fresh 0700 custody dir beside where it stood, renamed there from its parent's descriptor.
struct Claim {
    parent: fleetd_infra::fs::HeldDirectory,
    leaf: std::ffi::OsString,
    custody_name: std::ffi::OsString,
    custody: fleetd_infra::fs::HeldDirectory,
    held_path: PathBuf,
}

/// Prepare the destination without moving anything: record both names before the first rename.
fn prepare_claim(real: &str) -> Result<Claim, String> {
    let (parent, leaf, parent_path) = fleetd_infra::fs::HeldDirectory::open_parent_of(Path::new(real))
        .map_err(|e| format!("its folder will not open ({})", exc(&e)))?;
    let custody_name = std::ffi::OsString::from(format!("{CUSTODY_PREFIX}{}.{}", std::process::id(),
                                                        CUSTODY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let custody = parent.create_fresh_dir_child(&custody_name, 0o700)
        .map_err(|e| format!("no custody dir could be made beside it ({})", exc(&e)))?;
    let held_path = parent_path.join(&custody_name).join(&leaf);
    Ok(Claim { parent, leaf, custody_name, custody, held_path })
}

/// Stay on held descriptors. A failed directory entry or an absent ctime is not evidence of an unchanged tree.
fn changed_below(held: &Claim, mark: i128) -> io::Result<bool> {
    let root = held.custody.open_dir_child(&held.leaf)?;
    let mut stack = vec![(root.list_names()?.into_iter(), root)];
    while let Some((names, dir)) = stack.last_mut() {
        let Some(name) = names.next() else { stack.pop(); continue };
        let st = dir.stat_child(&name)?;
        if st.ctime_ns().is_none_or(|ns| ns >= mark) {
            return Ok(true);
        }
        if st.kind() == "directory" {
            let child = dir.open_dir_child(&name)?;
            stack.push((child.list_names()?.into_iter(), child));
        }
    }
    Ok(false)
}

/// Why the held match is not the one judged, else None: another object at its name, its own entry changed, or anything
/// under it with a ctime at or past the scan mark (no writer can stamp a ctime back). Unreadable is a refusal.
fn verify(held: &Claim, judged: Ident, mark: i128) -> Option<String> {
    let current = match held.custody.stat_child(&held.leaf) {
        Ok(st) => st,
        Err(e) => return Some(format!("unreadable once claimed ({})", exc(&e))),
    };
    let now_id = ident_of(&current);
    if (now_id.0, now_id.1) != (judged.0, judged.1) {
        return Some("replaced since it was judged".into());
    }
    if now_id != judged {
        return Some("changed since it was judged".into());
    }
    if !current.is_dir() {
        return None;
    }
    match changed_below(held, mark) {
        Ok(false) => None,
        Ok(true) => Some("changed since it was judged".into()),
        Err(e) => Some(format!("unreadable once claimed ({})", exc(&e))),
    }
}

/// Put a held match back under its own name, never over a newcomer. False when it cannot go back: it then stays in its
/// custody dir for a hand, the FAILED line says where, and the pass stops.
fn put_back(held: Claim, label: &str, rep: &mut Report) -> bool {
    if let Err(e) = held.custody.rename_child_noreplace(&held.leaf, &held.parent, &held.leaf) {
        rep.errors += 1;
        rep.lines.push(format!("  FAILED {label}: it could not go back to its name ({}); it is held at {}; nothing more moves",
                               exc(&e), held.held_path.display()));
        return false;
    }
    if let Err(e) = held.parent.unlink_child(&held.custody_name, true) {
        rep.lines.push(format!("  NOTE the empty custody dir {} stays ({})", held.held_path.parent().unwrap_or(Path::new("/")).display(), exc(&e)));
    }
    true
}

/// Rename the held match from its custody dir to `dest` in the trash, never over an entry there.
fn move_held(held: &Claim, dest: &Path) -> Result<(), String> {
    let (dir, name) = (dest.parent().unwrap_or(Path::new("/")), dest.file_name().unwrap_or_default());
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{} ({})", dir.display(), exc(&e)))?;
    }
    let to = fleetd_infra::fs::HeldDirectory::open(dir).map_err(|e| format!("{} will not open ({})", dir.display(), exc(&e)))?;
    held.custody.rename_child_noreplace(&held.leaf, &to, name).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => format!("{} is already in the trash", dest.display()),
        _ => format!("the rename into the trash failed ({})", exc(&e)),
    })
}

/// One entry judged free to go: its path as declared, its real path, how the report names it, what it was when it was
/// read, and why it may go.
struct Judged<'a> {
    path: &'a Path,
    real: &'a str,
    label: &'a str,
    ident: Ident,
    size: u64,
    idle_d: f64,
    why: String,
}

/// How one entry ended: gone, kept with its reason said, not judged to its end (said), or the ledger or a claim failed and
/// nothing more may go.
enum Went {
    Gone,
    Kept,
    Skipped,
    Stop,
}

/// How a class's planned entries go: each act is a row in the moves ledger before it happens and after.
struct Mover<'a> {
    class: &'a str,
    ledger: PathBuf,
    shelf: Option<PathBuf>,
    /// The plan's sha256, and when its pass started reading: a node changed since is not what was planned.
    plan: &'a str,
    mark: i128,
    now: f64,
    hooks: &'a EstateHooks<'a>,
}

impl<'a> Mover<'a> {
    /// None (said in `rep`) when the ledger is unknown or will not open, or an earlier pass left a move nobody can settle.
    #[allow(clippy::too_many_arguments)]
    fn open(settings: &Settings, global_dir: Option<&Path>, class: &'a str, shelf: Option<PathBuf>, plan: &'a Plan, now: f64, hooks: &'a EstateHooks<'a>, rep: &mut Report) -> Option<Self> {
        let Some(ledger) = moves_ledger(settings, global_dir) else {
            rep.unknown(format!("class {class}: no moves ledger is known (gc.moves_ledger, or the fleet global dir)"));
            return None;
        };
        if let Err(e) = ledger_open(&ledger) {
            rep.unknown(format!("class {class}: the moves ledger {} will not open ({})", ledger.display(), exc(&e)));
            return None;
        }
        if let Err(e) = reconcile(&ledger, class, true, now, rep) {
            rep.unknown(format!("class {class}: {e}"));
            return None;
        }
        Some(Mover { class, ledger, shelf, plan: &plan.sha256, mark: plan.read_at_ns, now, hooks })
    }

    fn id(&self) -> String {
        format!("{}-{}-{}", std::process::id(), self.mark, CUSTODY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    /// One ledger row of `phase` for `e`, with `more`'s fields; false (said) when it does not write.
    fn row(&self, phase: &str, id: &str, e: &Judged, more: Value, failed: &str, rep: &mut Report) -> bool {
        let mut row = json!({"v": 2, "phase": phase, "id": id, "at": self.now, "owner": "fleet", "mover": format!("gc:disk:{}", self.class), "path": e.real});
        if let (Some(row), Value::Object(more)) = (row.as_object_mut(), more) {
            row.extend(more);
        }
        if let Err(why) = ledger_append(&self.ledger, &row) {
            rep.errors += 1;
            rep.lines.push(format!("  FAILED the moves ledger {}: {failed} ({}); nothing more moves", self.ledger.display(), exc(&why)));
            return false;
        }
        true
    }

    fn done(&self, e: &Judged) -> Value {
        json!({"plan": self.plan, "dev": e.ident.0, "ino": e.ident.1, "done_ns": crate::gc_trash::wall_ns() as i64, "bytes": e.size, "idle_days": format!("{:.2}", e.idle_d).parse::<f64>().unwrap_or(e.idle_d), "why": e.why})
    }

    /// Rename one entry onto the shelf: claimed in a custody dir beside it, compared there with what was judged, asked
    /// `refuses` once more, then moved, or put back under its own name.
    fn move_to_trash(&self, e: &Judged, refuses: &dyn Fn() -> Result<Option<String>, String>, rep: &mut Report) -> Went {
        let (name, label) = (self.class, e.label);
        let Some(shelf) = &self.shelf else {
            rep.unknown(format!("class {name} has no trash declared (disk.trash_path)"));
            return Went::Stop;
        };
        if let Some(hook) = self.hooks.judged {
            hook(Path::new(e.real));
        }
        let held = match prepare_claim(e.real) {
            Ok(held) => held,
            Err(why) => {
                rep.unknown(format!("{name} {}: {why}", e.path.display()));
                return Went::Skipped;
            }
        };
        // Its own numbered stamp folder: the trash reap frees or holds this entry alone.
        let n = CUSTODY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (id, dest) = (self.id(), PathBuf::from(format!("{}-{n}", shelf.display())).join(e.real.trim_start_matches('/')));
        let to = |more: Value| {
            let mut row = json!({"act": "move", "dest": dest.to_string_lossy()});
            if let (Some(row), Value::Object(more)) = (row.as_object_mut(), more) {
                row.extend(more);
            }
            row
        };
        if !self.row("intent", &id, e, to(json!({"held": held.held_path.to_string_lossy(), "dev": e.ident.0, "ino": e.ident.1})), "its intent row did not write", rep) {
            let _ = held.parent.unlink_child(&held.custody_name, true);
            return Went::Stop;
        }
        let abandoned = |why: &str, rep: &mut Report| self.row("abandoned", &id, e, to(json!({"why": why})), &format!("intent {id} did not close"), rep);
        let kept = |why: String, rep: &mut Report| {
            rep.note(format!("  KEPT {label}: {why}"));
            Went::Kept
        };
        if let Err(err) = held.parent.rename_child_noreplace(&held.leaf, &held.custody, &held.leaf) {
            let _ = held.parent.unlink_child(&held.custody_name, true);
            let why = if err.kind() == io::ErrorKind::NotFound { "gone since it was judged".to_owned() } else { format!("its claim did not rename ({})", exc(&err)) };
            return if abandoned(&why, rep) { kept(why, rep) } else { Went::Stop };
        }
        if let Some(why) = verify(&held, e.ident, self.mark) {
            return if put_back(held, label, rep) && abandoned(&why, rep) { kept(why, rep) } else { Went::Stop };
        }
        if let Some(hook) = self.hooks.claimed {
            hook(Path::new(e.real));
        }
        match refuses() {
            Ok(None) => {}
            Ok(Some(why)) => return if put_back(held, label, rep) && abandoned(&why, rep) { kept(why, rep) } else { Went::Stop },
            Err(why) => {
                if put_back(held, label, rep) {
                    abandoned(&why, rep);
                    rep.unknown(format!("class {name}: {why}"));
                }
                return Went::Stop;
            }
        }
        if let Err(why) = move_held(&held, &dest) {
            rep.errors += 1;
            rep.lines.push(format!("  FAILED {label}: {why}"));
            return if put_back(held, label, rep) && abandoned(&why, rep) { Went::Skipped } else { Went::Stop };
        }
        if let Err(err) = held.parent.unlink_child(&held.custody_name, true) {
            rep.lines.push(format!("  NOTE the empty custody dir {} stays ({})", held.held_path.parent().unwrap_or(Path::new("/")).display(), exc(&err)));
        }
        if let Some(hook) = self.hooks.moved {
            hook(&dest);
        }
        let failed = format!("{} is in the trash at {}, its intent row {id} stays for the next pass to reconcile", e.path.display(), dest.display());
        if !self.row("done", &id, e, to(self.done(e)), &failed, rep) {
            return Went::Stop;
        }
        rep.act(name, label.to_owned(), true);
        Went::Gone
    }

    /// Delete one entry no rename brings into a trash: only when nothing in it changed since the plan's read, each node
    /// read again before it goes (the trash reap's own descent, gc_trash.rs).
    fn delete(&self, e: &Judged, rep: &mut Report) -> Went {
        let label = e.label;
        if let Some(hook) = self.hooks.judged {
            hook(Path::new(e.real));
        }
        let kept = |why: String, rep: &mut Report| {
            rep.note(format!("  KEPT {label}: {why}"));
            Went::Kept
        };
        let real = Path::new(e.real);
        let (Some(parent), Some(leaf)) = (real.parent(), real.file_name().map(|n| n.to_string_lossy().into_owned())) else {
            return kept("it has no folder".into(), rep);
        };
        let unit = match crate::gc_trash::unit(real.to_path_buf(), &leaf, parent, leaf.clone()) {
            Ok(u) if u.identity == e.ident => u,
            Ok(_) => return kept("changed since it was judged".into(), rep),
            Err(err) => return kept(format!("unreadable now ({})", exc(&err)), rep),
        };
        if let Err(why) = crate::gc_trash::unchanged_since(real, self.mark) {
            return kept(why, rep);
        }
        let id = self.id();
        if !self.row("intent", &id, e, json!({"act": "delete", "dev": e.ident.0, "ino": e.ident.1}), "its intent row did not write", rep) {
            return Went::Stop;
        }
        if let Err(why) = crate::gc_trash::delete_unchanged(&unit, &parent.to_string_lossy(), &[], Some(self.mark)) {
            rep.errors += 1;
            rep.lines.push(format!("  FAILED {label}: {why}"));
            return if self.row("abandoned", &id, e, json!({"act": "delete", "why": why.to_string()}), &format!("intent {id} did not close"), rep) { Went::Skipped } else { Went::Stop };
        }
        let mut more = self.done(e);
        more["act"] = json!("delete");
        if !self.row("done", &id, e, more, &format!("{} is deleted, its intent row {id} stays for the next pass to reconcile", e.path.display()), rep) {
            return Went::Stop;
        }
        rep.act(self.class, label.to_owned(), true);
        Went::Gone
    }
}

#[derive(Clone, Default)]
struct ReconcileLedgerState {
    open_by_mover: BTreeMap<String, Vec<Value>>,
}

fn reconcile_ledger() -> &'static fleetd_infra::filecache::AppendLogCache<ReconcileLedgerState> {
    static CACHE: OnceLock<fleetd_infra::filecache::AppendLogCache<ReconcileLedgerState>> = OnceLock::new();
    CACHE.get_or_init(|| fleetd_infra::filecache::AppendLogCache::new(4))
}

fn fold_reconcile_rows(chunk: &[u8], state: &mut ReconcileLedgerState) -> Result<(), String> {
    for line in chunk.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let row = serde_json::from_slice::<Value>(line).map_err(|e| format!("invalid moves ledger row ({e})"))?;
        let Some(mover) = row["mover"].as_str() else {
            continue;
        };
        match row["phase"].as_str() {
            Some("intent") => state.open_by_mover.entry(mover.to_owned()).or_default().push(row),
            Some("done" | "abandoned") => {
                if let Some(rows) = state.open_by_mover.get_mut(mover) {
                    rows.retain(|r| r["id"] != row["id"]);
                    if rows.is_empty() {
                        state.open_by_mover.remove(mover);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn open_intents_for(ledger: &Path, mover: &str) -> Result<Option<Vec<Value>>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let cache = reconcile_ledger();
    if let Some(state) = cache.settled_hit(ledger) {
        return Ok(Some(state.open_by_mover.get(mover).cloned().unwrap_or_default()));
    }
    let mut file = match fleetd_infra::fs::open_no_follow(ledger, fs::OpenOptions::new().read(true), false) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("the moves ledger {} is unreadable ({})", ledger.display(), exc(&e))),
    };
    let meta = file.metadata().map_err(|e| format!("the moves ledger {} is unreadable ({})", ledger.display(), exc(&e)))?;
    if !meta.is_file() {
        return Err(format!("the moves ledger {} is unreadable (InvalidInput)", ledger.display()));
    }
    let post_stamp = fleetd_infra::filecache::FileStamp::from_meta(&meta);
    if post_stamp.len == 0 {
        return Ok(Some(Vec::new()));
    }
    let (mut state, start) = match cache.resume_or_hit(ledger, &mut file, post_stamp) {
        Ok(state) => return Ok(Some(state.open_by_mover.get(mover).cloned().unwrap_or_default())),
        Err(resumed) => resumed,
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .map_err(|e| format!("the moves ledger {} is unreadable ({})", ledger.display(), exc(&e)))?;
    }
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)
        .map_err(|e| format!("the moves ledger {} is unreadable ({})", ledger.display(), exc(&e)))?;
    if !tail.is_empty() && !tail.ends_with(b"\n") {
        return Err(format!("the moves ledger {} ends in an incomplete row", ledger.display()));
    }
    fold_reconcile_rows(&tail, &mut state)?;
    let read_to = start + tail.len() as u64;
    if read_to > start {
        cache.store(ledger, &mut file, post_stamp, read_to, state.clone());
    }
    Ok(Some(state.open_by_mover.get(mover).cloned().unwrap_or_default()))
}

/// Settle the intent rows an earlier pass left without an outcome: a match found in the trash and gone from its path is
/// done, one still at its path and not in the trash was abandoned, anything else is named UNKNOWN for a hand. Dry only
/// names them. Err when the ledger will not read.
fn reconcile(ledger: &Path, class: &str, apply: bool, now: f64, rep: &mut Report) -> Result<(), String> {
    let mover = format!("gc:disk:{class}");
    let Some(open) = open_intents_for(ledger, &mover)? else {
        return Ok(());
    };
    for row in open {
        let field = |key: &str| row[key].as_str().filter(|s| Path::new(s).is_absolute())
            .ok_or_else(|| format!("intent {} has no absolute {key}", row["id"]));
        let path = field("path")?;
        let locate = |p: &str| match fs::symlink_metadata(p) {
            Ok(md) => Ok(Some((md.dev(), md.ino()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("intent {} cannot check {p} ({})", row["id"], exc(&e))),
        };
        let expected = row["dev"].as_u64().zip(row["ino"].as_u64());
        let phase = if row["act"] == "delete" {
            // A deletion cut short leaves the rest where it stood, for a later plan to list again.
            if locate(path)? == expected { "abandoned" } else { "done" }
        } else {
            let (held, dest) = (field("held")?, field("dest")?);
            if locate(held)?.is_some() {
                return Err(format!("intent {} still holds {path} at {held}; inspect it before moving anything else", row["id"]));
            }
            match (locate(path)?, locate(dest)?) {
                (None, Some(id)) if expected == Some(id) => "done",
                (Some(id), None) if expected == Some(id) => "abandoned",
                _ => return Err(format!("intent {} ({path} via {held} to {dest}) has no unambiguous outcome", row["id"])),
            }
        };
        if !apply {
            rep.note(format!("  [DRY] would settle intent row {} as {phase}", row["id"]));
            continue;
        }
        let settled = json!({"v": 2, "phase": phase, "id": row["id"], "at": now, "owner": "fleet", "mover": mover, "path": path,
            "act": row["act"], "dest": row["dest"], "reconciled": true, "why": "the next pass found it there"});
        ledger_append(ledger, &settled).map_err(|e| format!("the moves ledger {} will not take a row ({})", ledger.display(), exc(&e)))?;
        rep.note(format!("  settled intent row {} as {phase}", row["id"]));
    }
    Ok(())
}

/// Why fleet_estate keeps one match (None when it may move), or "young": write age, a record a setting names, work inside it, an open
/// lease, a process that holds or names it. Err is UNKNOWN: the match stays.
#[allow(clippy::too_many_arguments)] // the match, its age, and the four readings that may keep it
fn estate_refusal(real: &str, leaf: &str, bound: f64, now: f64, census: &mut EstateCensus, lanes: &BTreeSet<String>, records: &Records, work_ends: &[&str])
                  -> Result<(Option<String>, TreeWalk), String> {
    let walk = tree_walk(Path::new(real), now - bound, records, Some(work_ends))?;
    if now - walk.newest < bound {
        return Ok((Some("young".into()), walk));
    }
    if let Some(why) = records.over(Path::new(real)).map(|key| format!("{key} names a record there")).or_else(|| walk.record.clone()) {
        return Ok((Some(why), walk));
    }
    if let Some(at) = &walk.work {
        return Ok((Some(format!("holds work ({})", at.display())), walk));
    }
    if lanes.contains(leaf) {
        return Ok((Some("an open lane lease names it".into()), walk));
    }
    let census = census.fresh();
    let (held, unread) = census.held.clone()?;
    if !complete(&unread, census.proc, &[real.to_string()]) {
        return Err("the process census is incomplete".into());
    }
    if is_held(real, &held) {
        return Ok((Some("a process holds it".into()), walk));
    }
    let (tokens, whole) = census.named.clone()?;
    if !whole {
        return Err("the session census is incomplete".into());
    }
    if census.paths.contains(real) || uuids(leaf).iter().any(|u| tokens.contains(*u)) {
        return Ok((Some("a live process names it".into()), walk));
    }
    Ok((None, walk))
}

/// Where a test may act between the steps of one applied move, to stand in for a writer racing the pass. The resident
/// passes none.
#[derive(Default)]
pub struct EstateHooks<'a> {
    /// Simulated scan boundary for fixtures. The resident always samples its own clock for each match.
    pub scan_mark_ns: Option<i128>,
    /// After a match is judged free to move and before it is claimed (its path).
    pub judged: Option<&'a dyn Fn(&Path)>,
    /// After the claim's identity check and before the lease book is asked again (its path).
    pub claimed: Option<&'a dyn Fn(&Path)>,
    /// After the rename into the trash and before its done row (its trash path).
    pub moved: Option<&'a dyn Fn(&Path)>,
}

#[allow(clippy::too_many_arguments)] // the settings, the plan, the clock, the report, the three readings custody asks, the hooks
pub fn run_estate_with(settings: &Settings, plan: Option<&Plan>, now: f64, rep: &mut Report, proc: &Path, global_dir: Option<&Path>,
                       claims: &Result<PathBuf, String>, hooks: &EstateHooks) {
    let class = &CLASSES[5];
    let name = class.name;
    let entries = settings.words(class.paths);
    if entries.is_empty() {
        return;
    }
    let idle = class.idle.days(settings);
    let bound = idle * DAY;
    let max_moves = settings.int("disk.class.fleet_estate.max_moves").clamp(0, 1_000_000);
    rep.note(format!("disk class {name}: rename to the trash, idle {} d (max_moves {max_moves})", crate::py_g(idle)));
    if max_moves == 0 {
        rep.note(format!("class {name}: disk.class.fleet_estate.max_moves is 0; no estate entries moved this pass"));
        return;
    }
    let (trash, trash_dev) = match declared_trash(settings) {
        Ok(Some(t)) => t,
        Ok(None) => {
            rep.unknown(format!("class {name} has no trash declared (disk.trash_path)"));
            return;
        }
        Err(e) => {
            rep.unknown(format!("class {name}: {e}"));
            return;
        }
    };
    let Some(ledger) = moves_ledger(settings, global_dir) else {
        rep.unknown(format!("class {name}: no moves ledger is known (gc.moves_ledger, or the fleet global dir)"));
        return;
    };
    let lanes = match open_lanes(claims, now) {
        Ok(l) => l,
        Err(e) => {
            rep.unknown(format!("class {name}: {e}"));
            return;
        }
    };
    let records = match Records::read(settings, global_dir) {
        Ok(r) => r,
        Err(e) => {
            rep.unknown(format!("class {name}: {e}"));
            return;
        }
    };
    let work_ends = FLEET_ESTATE_WORK_FILES;
    let mut fences = fences(settings);
    fences.push(real(Path::new(&trash)));
    fences.push(real(ledger.parent().unwrap_or(Path::new("/"))));
    let shelf = Path::new(&trash).join(ESTATE_SUBDIR).join(crate::gc_retain::stamp_of(now));
    let mover = match plan {
        None => {
            if let Err(e) = reconcile(&ledger, name, false, now, rep) {
                rep.unknown(format!("class {name}: {e}"));
                return;
            }
            None
        }
        Some(plan) => match Mover::open(settings, global_dir, name, Some(shelf), plan, now, hooks, rep) {
            Some(m) => Some((plan, m)),
            None => return,
        },
    };
    let (mut census, me, mut seen) = (EstateCensus::new(proc, true), getuid(), BTreeSet::new());
    let (mut moved, mut would, mut kept, mut moved_bytes, mut would_bytes) = (0i64, 0i64, 0u64, 0u64, 0u64);
    for entry in entries {
        for path in sorted_glob(&entry) {
            let rp = real(&path);
            let Ok(md) = fs::symlink_metadata(&path) else { continue };
            if md.file_type().is_symlink() || !(md.is_dir() || md.is_file()) || md.uid() != me || guarded(&rp, &fences) {
                continue;
            }
            // Two globs naming one match judge it once; a link is skipped above, so it never hides the match it points to.
            if !seen.insert(rp.clone()) {
                continue;
            }
            let planned = mover.as_ref().map(|(plan, _)| plan.entry(name, &rp));
            if planned == Some(None) {
                continue;
            }
            if md.dev() != trash_dev {
                rep.note(format!("  KEPT {}: on another filesystem than the trash (a rename never copies)", path.display()));
                kept += 1;
                continue;
            }
            if moved + would >= max_moves {
                rep.note(format!("  move budget (disk.class.fleet_estate.max_moves) spent; {} waits", path.display()));
                break;
            }
            let leaf = Path::new(&rp).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            // A move claims the object judged, never a name: its identity is read before the walk.
            let ident = match scanned(&rp) {
                Ok(id) => id,
                Err(e) => {
                    rep.unknown(format!("{name} {}: unreadable ({})", path.display(), exc(&e)));
                    continue;
                }
            };
            if let Some(why) = planned.flatten().and_then(|row| not_as_planned(row, Act::Move, ident)) {
                rep.note(format!("  KEPT {name} {}: {why}", path.display()));
                kept += 1;
                continue;
            }
            let (why, walk) = match estate_refusal(&rp, &leaf, bound, now, &mut census, &lanes, &records, work_ends) {
                Ok(got) => got,
                Err(e) => {
                    rep.unknown(format!("{name} {}: {e}", path.display()));
                    continue;
                }
            };
            if why.as_deref() == Some("young") {
                continue;
            }
            let idle_d = (now - walk.newest) / DAY;
            let label = format!("{name} {} ({:.1} MB, idle {idle_d:.1} d)", path.display(), walk.size as f64 / (1u64 << 20) as f64);
            if let Some(why) = why {
                if let (None, Some(at)) = (plan, &walk.work) {
                    rep.held_work.push(Kept { class: name.into(), path: rp, holds: at.to_string_lossy().into_owned(), bytes: walk.size });
                }
                rep.note(format!("  KEPT {label}: {why}"));
                kept += 1;
                continue;
            }
            let Some((_, mover)) = &mover else {
                rep.act(name, label, false);
                rep.planned.push(Row { class: name.into(), path: rp, act: Act::Move, identity: ident, bytes: walk.size });
                would += 1;
                would_bytes += walk.size;
                continue;
            };
            let judged = Judged { path: &path, real: &rp, label: &label, ident, size: walk.size, idle_d,
                                  why: format!("no write for {idle_d:.1} d (bound {} d); no process holds or names it; no open lane lease; no work \
                                                in it; claimed as judged", crate::py_g(idle)) };
            // Identity does not fence a lease: a grant may have arrived while the tree was walked or git was asked.
            let leased = || open_lanes(claims, now).map(|lanes| lanes.contains(&leaf).then(|| "an open lane lease names it at the move".to_string()));
            match mover.move_to_trash(&judged, &leased, rep) {
                Went::Gone => {}
                Went::Kept => {
                    kept += 1;
                    continue;
                }
                Went::Skipped => continue,
                Went::Stop => return,
            }
            moved += 1;
            moved_bytes += walk.size;
        }
    }
    let (n, bytes) = if plan.is_some() { (moved, moved_bytes) } else { (would, would_bytes) };
    rep.note(format!("disk class {name}: {} {n} ({:.1} MB), kept {kept}; ledger {}", if plan.is_some() { "moved" } else { "would move" },
                     bytes as f64 / (1u64 << 20) as f64, ledger.display()));
}

/// The empty `<prefix><pid>.slice` units under `disk.slices.root`, reaped through `disk.slices.stop_argv` in batches.
pub fn run_slices(settings: &Settings, apply: bool, now: f64, rep: &mut Report, proc: &Path) {
    const SLICES_PREFIX: &str = "agents-pid";
    const SLICES_IDLE_S: f64 = 600.0;
    let root = expand(&settings.text("disk.slices.root"));
    let prefix = SLICES_PREFIX;
    rep.note(format!("disk slices: empty {prefix}*.slice under {root}"));
    let names = match fs::read_dir(&root) {
        Ok(rd) => {
            let mut n: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            n.sort();
            n
        }
        Err(e) => {
            rep.unknown(format!("slice root {root} ({})", exc(&e)));
            return;
        }
    };
    let idle = SLICES_IDLE_S;
    let mut empty = Vec::new();
    for name in names {
        let Some(pid) = name.strip_prefix(prefix).and_then(|r| r.strip_suffix(".slice")) else { continue };
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let here = Path::new(&root).join(&name);
        let read = fleetd_infra::fs::read_regular(&here.join("cgroup.events"))
            .map_err(|e| exc(&e))
            .and_then(|bytes| String::from_utf8(bytes).map_err(|_| "UnicodeDecodeError".to_string()))
            .and_then(|text| {
            let mut events = std::collections::BTreeMap::new();
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                let (k, v) = line.split_once(char::is_whitespace).ok_or_else(|| "ValueError".to_string())?;
                events.insert(k.to_string(), v.to_string());
            }
            let rested = now - fs::metadata(&here).map(|m| mtime_f(&m)).map_err(|e| exc(&e))?;
            Ok((events, rested))
        });
        let (events, rested) = match read {
            Ok(got) => got,
            Err(why) => {
                rep.unknown(format!("slice {name} ({why})"));
                continue;
            }
        };
        if events.get("populated").map(|v| v.trim()) != Some("0") || rested < idle || proc.join(pid).exists() {
            continue;
        }
        empty.push(name);
    }
    rep.slices = Some((empty.len(), 0));
    if empty.is_empty() {
        return;
    }
    if !apply {
        rep.act("slices", format!("reap {} empty slice units ({} ... {})", empty.len(), empty[0], empty[empty.len() - 1]), false);
        return;
    }
    let size = SLICES_BATCH;
    let argv = settings.words("disk.slices.stop_argv");
    let mut reaped = 0;
    for batch in empty.chunks(size) {
        let (rc, err) = stop(&argv, batch);
        if rc == Some(0) {
            reaped += batch.len();
            rep.act("slices", format!("reaped {} empty slice units ({} ... {})", batch.len(), batch[0], batch[batch.len() - 1]), true);
        } else {
            rep.errors += 1;
            rep.lines.push(format!("  FAILED stop of {} slice units exited {}: {err}", batch.len(),
                                   rc.map(|c| c.to_string()).unwrap_or_else(|| "None".into())));
        }
    }
    rep.slices = Some((empty.len(), reaped));
}

fn stop(argv: &[String], names: &[String]) -> (Option<i32>, String) {
    stop_with_timeout(argv, names, std::time::Duration::from_secs(30))
}

fn stop_with_timeout(argv: &[String], names: &[String], timeout: std::time::Duration) -> (Option<i32>, String) {
    const SLICE_STOP_MAX_BYTES: usize = 256 << 10;
    let Some((head, rest)) = argv.split_first() else { return (None, "no stop command".into()) };
    let mut cmd = std::process::Command::new(head);
    cmd.args(rest).args(names);
    match fleetd_infra::child::capped(&mut cmd, None, timeout, SLICE_STOP_MAX_BYTES) {
        Ok(out) if !out.finished() => (None, format!("stop timed out after {}s", timeout.as_secs())),
        Ok(out) => {
            let err = out.err_text().trim().to_string();
            let tail: String = err.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
            (out.code(), tail)
        }
        Err(e) => (None, e.to_string()),
    }
}

pub fn run(settings: &Settings, live: impl Into<Live>, now: f64, global_dir: &Path) -> Report {
    run_with(settings, live, now, global_dir, Path::new("/proc"), &EstateHooks::default())
}

/// The same disk pass over the process table at `proc` (the resident: /proc), with the estate fixture's clock or writer
/// hooks; a test passes its own table so the pass never reads the host's processes.
pub fn run_with(settings: &Settings, live: impl Into<Live>, now: f64, global_dir: &Path, proc: &Path, hooks: &EstateHooks) -> Report {
    let live = live.into();
    let mut rep = Report::default();
    let files = |plan: Option<&Plan>, rep: &mut Report| {
        run_classes(settings, plan, now, rep, proc, MOUNTS, Some(global_dir), hooks);
        run_estate_with(settings, plan, now, rep, proc, Some(global_dir), &fleetd_infra::claimsbook::path(global_dir), hooks);
    };
    if let Files::Reviewed(plan) = &live.files {
        rep.note(format!("disk: bound to the plan {} (sha256 {}; {} entries); only those that still qualify go", plan.path.display(), plan.sha256, plan.len()));
        rep.plan = Some(plan.json());
        files(Some(plan), &mut rep);
    } else {
        // The mark is read before any entry is: what changes from here on is not what the plan lists.
        let read_at_ns = hooks.scan_mark_ns.unwrap_or_else(scan_mark);
        files(None, &mut rep);
        let nothing = rep.planned.is_empty() && rep.held_work.is_empty();
        let plan = if nothing { Ok(Plan::empty(read_at_ns)) } else { Plan::record(settings, global_dir, now, read_at_ns, &rep.planned, &rep.held_work) };
        match plan {
            Err(why) => {
                rep.errors += 1;
                rep.lines.push(format!("  FAILED {why}; no file goes"));
            }
            Ok(plan) => {
                if !nothing {
                    rep.note(format!("disk plan: {} entries, {} kept for a reader, in {}\n  sha256 {}", plan.len(), plan.kept, plan.path.display(), plan.sha256));
                    rep.plan = Some(plan.json());
                }
                if live.files == Files::Own {
                    rep.would.clear();
                    rep.lines.retain(|l| !l.starts_with("  [DRY]"));
                    // The second pass reads the classes again: a line the first one said is not said twice.
                    let mut acted = Report::default();
                    files(Some(&plan), &mut acted);
                    acted.lines.retain(|l| !rep.lines.contains(l));
                    rep.lines.append(&mut acted.lines);
                    rep.acts.append(&mut acted.acts);
                    rep.errors += acted.errors;
                }
            }
        }
    }
    run_slices(settings, live.slices, now, &mut rep, proc);
    rep
}


fn proc_status(proc: &Path, pid: &str) -> Option<(String, BTreeSet<u32>, i64)> {
    let raw = fleetd_infra::fs::read_regular(&proc.join(pid).join("status")).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let field = |k: &str| text.lines().find_map(|l| l.split_once(':').filter(|(a, _)| *a == k).map(|(_, b)| b.to_string()));
    let state = field("State")?.split_whitespace().next()?.to_string();
    let uids = field("Uid")?.split_whitespace().map(|n| n.parse::<u32>().ok()).collect::<Option<BTreeSet<_>>>()?;
    let ppid = field("PPid")?.split_whitespace().next()?.parse().ok()?;
    Some((state, uids, ppid))
}

fn unreadable_cannot_occupy(pid: &str, proc: &Path, roots: &[String]) -> bool {
    let me = fleetd_infra::peer::effective_uid();
    let (mut hop, mut seen) = (pid.to_string(), BTreeSet::new());
    while seen.insert(hop.clone()) {
        let Some((state, uids, ppid)) = proc_status(proc, &hop) else {
            if hop != pid {
                return false;
            }
            return matches!(fs::symlink_metadata(proc.join(&hop)), Err(e) if is_pid_gone(&e));
        };
        if hop == pid && (state == "Z" || state == "X") {
            return true;
        }
        if !uids.contains(&me) {
            return true;
        }
        if hop != pid {
            if let Ok(cwd) = fs::read_link(proc.join(&hop).join("cwd")) {
                let cwd = crate::prune::lenient_realpath(&cwd).to_string_lossy().trim_end_matches('/').to_string();
                return !roots.iter().any(|r| cwd == *r || cwd.starts_with(&format!("{r}/")));
            }
        }
        if ppid <= 0 {
            return false;
        }
        hop = ppid.to_string();
    }
    false
}

/// One pass over `proc` -> (paths some process holds as cwd, root, exe or an open fd; pids of this user unread). Err when the
/// table cannot be listed. This process is not a holder on the real table.
pub fn census(proc: &Path) -> Result<(BTreeSet<String>, Vec<String>), String> {
    let real_proc = crate::prune::lenient_realpath(proc) == crate::prune::lenient_realpath(Path::new("/proc"));
    let me = fleetd_infra::peer::effective_uid();
    let self_pid = real_proc.then(|| std::process::id().to_string());
    let pids: Vec<String> = fs::read_dir(proc)
        .map_err(|e| format!("the process table could not be listed ({})", crate::py_exc_name(&e)))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    let (mut held, mut unread) = (BTreeSet::new(), Vec::new());
    for pid in pids {
        if self_pid.as_deref() == Some(pid.as_str()) {
            continue;
        }
        let base = proc.join(&pid);
        let Ok(md) = fs::metadata(&base) else { continue };
        let mine = md.uid() == me;
        let got = (|| -> io::Result<()> {
            for link in ["cwd", "root"] {
                held.insert(fs::read_link(base.join(link))?.to_string_lossy().into_owned());
            }
            // A kernel thread has no exe, and an exe that will not read still leaves the links above read.
            if let Ok(exe) = fs::read_link(base.join("exe")) {
                held.insert(exe.to_string_lossy().into_owned());
            }
            let ours = real_proc && fleetd_infra::proc::is_own_child(&pid);
            for e in fs::read_dir(base.join("fd"))? {
                let e = e?;
                match fs::read_link(e.path()) {
                    Ok(t) if ours && fleetd_infra::proc::is_own_copy(&pid, &e.path(), &t) => {}
                    Ok(t) => {
                        held.insert(t.to_string_lossy().into_owned());
                    }
                    Err(x) if x.kind() == io::ErrorKind::NotFound => {}
                    Err(x) => return Err(x),
                }
            }
            Ok(())
        })();
        match got {
            Ok(()) => {}
            Err(e) if is_pid_gone(&e) => continue,
            Err(_) if mine => unread.push(pid),
            Err(_) => {}
        }
    }
    Ok((held, unread))
}

fn complete(unread: &[String], proc: &Path, roots: &[String]) -> bool {
    unread.iter().all(|pid| unreadable_cannot_occupy(pid, proc, roots))
}

pub fn held_paths(proc: &Path, roots: &[String]) -> Result<(BTreeSet<String>, bool), String> {
    let (held, unread) = census(proc)?;
    Ok((held, complete(&unread, proc, roots)))
}

#[cfg(test)]
mod slice_stop_timeout_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn stop_with_timeout_bounds_stalling_systemctl() {
        let dir = std::env::temp_dir().join(format!("fleetd-gcdisk-stop-timeout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("stall-systemctl.sh");
        fs::write(&stub, "#!/bin/sh\nexec sleep 60\n").unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let argv = vec![stub.to_string_lossy().into_owned()];
        let names = vec!["fleet-test.slice".to_owned()];
        let (rc, err) = stop_with_timeout(&argv, &names, std::time::Duration::from_millis(250));
        let _ = fs::remove_dir_all(&dir);
        assert!(rc.is_none(), "timed-out stop must return None rc, got {rc:?}");
        assert!(err.contains("timed out"), "expected timeout detail, got {err:?}");
    }

    /// danger: lost-data: cache_moved re-reads the entire gc-moves.jsonl ledger per trashed cache unit (593 MB / 168 CPU-s per trash-reap pass); incremental cache must stay exact on append, overwrite, inode swap, and symlink refusal
    #[test]
    fn cache_moved_reads_moves_ledger_incrementally_across_units() {
        use std::io::Write;
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "fleetd-gcdisk-cache-moved-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let ledger = global.join(".state").join(MOVES_LEDGER);
        fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        let (u1, u2, u3) = (dir.join("trash/fleet-cache/u1"), dir.join("trash/fleet-cache/u2"), dir.join("trash/fleet-cache/u3"));
        for u in [&u1, &u2, &u3] {
            fs::create_dir_all(u).unwrap();
        }
        let (p1, p2, p3) = (u1.join("a"), u2.join("b"), u3.join("c"));
        fs::write(&p1, b"1").unwrap();
        fs::write(&p2, b"2").unwrap();
        fs::write(&p3, b"3").unwrap();
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
        let row = |mover: &str, dest: &Path, done_ns: i64| -> String {
            let md = fs::symlink_metadata(dest).unwrap();
            json!({
                "mover": mover, "phase": "done", "act": "move", "plan": "plan-1",
                "dest": dest.to_string_lossy(), "dev": md.dev(), "ino": md.ino(), "done_ns": done_ns
            }).to_string()
        };
        let pad = "x".repeat(420);
        let mut content = String::with_capacity(800_000);
        for i in 0..1500 {
            content.push_str(&json!({"mover": "gc:disk:fleet_estate", "phase": "done", "act": "move", "plan": "p", "dest": format!("/tmp/other-{i}-{pad}")}).to_string());
            content.push('\n');
        }
        content.push_str(&row("gc:disk:tool_caches", &p1, at));
        content.push('\n');
        content.push_str(&row("gc:disk:tool_caches", &p2, at + 1));
        content.push('\n');
        fs::write(&ledger, &content).unwrap();
        let settings = Settings::default();

        assert_eq!(cache_moved(&settings, &global, &u1), Some((p1.clone(), i128::from(at))));
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            assert_eq!(cache_moved(&settings, &global, &u1), Some((p1.clone(), i128::from(at))));
            assert_eq!(cache_moved(&settings, &global, &u2), Some((p2.clone(), i128::from(at + 1))));
            assert_eq!(cache_moved(&settings, &global, &u3), None);
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(delta < 32 * 1024, "30 repeat cache_moved lookups must reuse folded ledger (< 32 KiB, got {delta} B)");

        // Incremental append (including unterminated trailing line) reads only the appended delta.
        let mut f = fs::OpenOptions::new().append(true).open(&ledger).unwrap();
        write!(f, "{}", row("gc:disk:tool_caches", &p3, at + 2)).unwrap();
        drop(f);
        let mark_app = fleetd_infra::proc::thread_read_mark();
        assert_eq!(cache_moved(&settings, &global, &u3), Some((p3.clone(), i128::from(at + 2))));
        let app_delta = fleetd_infra::proc::thread_read_delta(mark_app).unwrap_or(0);
        assert!(app_delta < 32 * 1024, "append lookup must read only the delta (< 32 KiB, got {app_delta} B)");

        // Live dev/ino check still rejects a replaced destination entry.
        // A file's birth is stamped by a clock that ticks every few ms: replaced until that clock has passed the move.
        loop {
            fs::remove_file(&p1).unwrap();
            fs::write(&p1, b"replaced").unwrap();
            let born = fs::metadata(&p1).unwrap().created().map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64);
            if born.is_ok_and(|b| b <= at) { continue; }
            break;
        }
        assert_eq!(cache_moved(&settings, &global, &u1), None);

        // In-place overwrite invalidates removed entries.
        fs::write(&ledger, format!("{}\n", row("gc:disk:tool_caches", &p2, at + 1))).unwrap();
        assert_eq!(cache_moved(&settings, &global, &u3), None);
        assert_eq!(cache_moved(&settings, &global, &u2), Some((p2.clone(), i128::from(at + 1))));

        // Symlinked ledger fails closed.
        let real = dir.join("real-moves.jsonl");
        fs::rename(&ledger, &real).unwrap();
        symlink(&real, &ledger).unwrap();
        assert_eq!(cache_moved(&settings, &global, &u2), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_reuses_incremental_ledger_cache_and_preserves_errors() {
        use std::io::Write;
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "fleetd-gcdisk-reconcile-cache-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join(MOVES_LEDGER);
        let pad = "x".repeat(420);
        let mut content = String::with_capacity(800_000);
        for i in 0..1500 {
            content.push_str(&json!({
                "v": 2, "phase": "done", "id": format!("d-{i}"), "at": 1700000000.0,
                "owner": "fleet", "mover": "gc:disk:fleet_estate",
                "path": format!("/tmp/done-{i}-{pad}")
            }).to_string());
            content.push('\n');
        }
        fs::write(&ledger, &content).unwrap();

        let mut rep = Report::default();
        reconcile(&ledger, "fleet_estate", false, 1700000100.0, &mut rep).unwrap();
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            reconcile(&ledger, "fleet_estate", false, 1700000100.0, &mut rep).unwrap();
            reconcile(&ledger, "tool_caches", false, 1700000100.0, &mut rep).unwrap();
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(
            delta < 32 * 1024,
            "10 repeat reconcile calls over an unchanged 750+ KiB ledger must reuse incremental cache (< 32 KiB, got {delta} B)"
        );

        // Appending an open delete intent is detected by reading only the delta, and settling it clears it.
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"still-here").unwrap();
        let vmd = fs::symlink_metadata(&victim).unwrap();
        let intent = json!({
            "v": 2, "phase": "intent", "id": "open-1", "at": 1700000100.0,
            "owner": "fleet", "mover": "gc:disk:tool_caches", "act": "delete",
            "path": victim.to_string_lossy(), "dev": vmd.dev(), "ino": vmd.ino(), "dest": Value::Null
        });
        let mut f = fs::OpenOptions::new().append(true).open(&ledger).unwrap();
        writeln!(f, "{intent}").unwrap();
        drop(f);

        let mut dry_rep = Report::default();
        let mark_app = fleetd_infra::proc::thread_read_mark();
        reconcile(&ledger, "tool_caches", false, 1700000200.0, &mut dry_rep).unwrap();
        let app_delta = fleetd_infra::proc::thread_read_delta(mark_app).unwrap_or(0);
        assert!(
            app_delta < 32 * 1024,
            "append reconcile must read only the delta (< 32 KiB, got {app_delta} B)"
        );
        assert!(
            dry_rep.lines.iter().any(|l| l.contains("would settle intent row") && l.contains("open-1") && l.contains("abandoned")),
            "dry reconcile must surface appended open intent: {:?}", dry_rep.lines
        );

        let mut live_rep = Report::default();
        reconcile(&ledger, "tool_caches", true, 1700000201.0, &mut live_rep).unwrap();
        assert!(
            live_rep.lines.iter().any(|l| l.contains("settled intent row") && l.contains("open-1") && l.contains("abandoned")),
            "live reconcile must settle appended open intent: {:?}", live_rep.lines
        );
        let mut after_rep = Report::default();
        reconcile(&ledger, "tool_caches", false, 1700000202.0, &mut after_rep).unwrap();
        assert!(after_rep.lines.is_empty(), "settled intent must not re-fire: {:?}", after_rep.lines);

        // Appending an incomplete (no trailing newline) row fails closed.
        let partial = intent.to_string();
        let mut f = fs::OpenOptions::new().append(true).open(&ledger).unwrap();
        f.write_all(&partial.as_bytes()[..12]).unwrap();
        drop(f);
        let err = reconcile(&ledger, "tool_caches", false, 1700000203.0, &mut after_rep).unwrap_err();
        assert!(err.contains("incomplete row"), "expected incomplete row error, got: {err}");

        // Overwriting with malformed JSON fails closed (invalidates cached prefix).
        fs::write(&ledger, "not-json\n").unwrap();
        let err = reconcile(&ledger, "tool_caches", false, 1700000204.0, &mut after_rep).unwrap_err();
        assert!(err.contains("invalid moves ledger row"), "expected malformed row error, got: {err}");

        // Symlinked ledger fails closed.
        let real = dir.join("real-reconcile.jsonl");
        fs::write(&real, "").unwrap();
        fs::remove_file(&ledger).unwrap();
        symlink(&real, &ledger).unwrap();
        let err = reconcile(&ledger, "tool_caches", false, 1700000205.0, &mut after_rep).unwrap_err();
        assert!(err.contains("unreadable"), "symlinked ledger must fail closed, got: {err}");

        // Missing ledger succeeds with no lines.
        fs::remove_file(&ledger).unwrap();
        let mut missing_rep = Report::default();
        reconcile(&ledger, "tool_caches", false, 1700000206.0, &mut missing_rep).unwrap();
        assert!(missing_rep.lines.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn seat_census_real_proc_reuses_unchanged_pid_tokens_cache() {
        let proc = Path::new("/proc");
        let cold_mark = fleetd_infra::proc::thread_read_mark();
        let (cold_tokens, _) = seat_census(proc).expect("cold /proc seat_census");
        let cold_bytes = fleetd_infra::proc::thread_read_delta(cold_mark).unwrap_or(0);
        assert!(!cold_tokens.is_empty(), "real /proc must yield live tokens");

        // What the computer starts between two looks is new to each: the least of a few looks is what the unchanged ones cost.
        let warm_bytes = (0..5)
            .map(|_| {
                let warm_mark = fleetd_infra::proc::thread_read_mark();
                let (warm_tokens, _) = seat_census(proc).expect("warm /proc seat_census");
                assert!(!warm_tokens.is_empty());
                fleetd_infra::proc::thread_read_delta(warm_mark).unwrap_or(0)
            })
            .min()
            .unwrap_or(0);
        assert!(
            cold_bytes > 0 && warm_bytes * 2 < cold_bytes,
            "warm /proc seat_census must read < 50% of cold cmdline+environ bytes (cold={cold_bytes} B, warm={warm_bytes} B)"
        );
    }

    #[test]
    fn seat_census_with_cache_reuses_and_invalidates_on_exec_comm_exe_exit() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = std::env::temp_dir().join(format!(
            "fleetd-gcdisk-seat-census-cache-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        let proc = dir.join("proc");
        let bin_a = dir.join("bin-a");
        let bin_b = dir.join("bin-b");
        fs::create_dir_all(&proc).unwrap();
        fs::write(&bin_a, b"a").unwrap();
        fs::write(&bin_b, b"b").unwrap();

        let make_stat = |pid: i32, comm: &str, starttime: u64, env_start: u64| -> String {
            let mut fields = vec!["0".to_string(); 50];
            fields[0] = "S".into(); // state
            fields[1] = "1".into(); // ppid
            fields[3] = "1".into(); // session
            fields[19] = starttime.to_string(); // starttime (field 22)
            fields[47] = env_start.to_string(); // env_start (field 50 -> STAT_ENV_START = 47)
            format!("{pid} ({comm}) {}\n", fields.join(" "))
        };
        let pad = "p".repeat(32 * 1024);
        let write_pid = |pid: i32, comm: &str, exe: &Path, starttime: u64, env_start: u64, marker: &str| {
            let pdir = proc.join(pid.to_string());
            fs::create_dir_all(&pdir).unwrap();
            fs::write(pdir.join("stat"), make_stat(pid, comm, starttime, env_start)).unwrap();
            let exe_link = pdir.join("exe");
            let _ = fs::remove_file(&exe_link);
            symlink(exe, &exe_link).unwrap();
            fs::write(pdir.join("cmdline"), format!("ssh\0{marker}\0{pad}\0")).unwrap();
            fs::write(pdir.join("environ"), format!("ENV_{marker}=1\0PAD={pad}\0")).unwrap();
        };

        for i in 0..16 {
            write_pid(1000 + i, "ssh", &bin_a, 500 + i as u64, 9000 + i as u64, &format!("tok-{i}"));
        }

        let cache = Mutex::new(Arc::new(SeatCensusCache::default()));
        let cold_mark = fleetd_infra::proc::thread_read_mark();
        let (cold_toks, cold_ok) = seat_census_with_cache(&proc, false, Some(&cache)).unwrap();
        let cold_bytes = fleetd_infra::proc::thread_read_delta(cold_mark).unwrap_or(0);
        assert!(cold_ok);
        assert!(cold_toks.contains("tok-0") && cold_toks.contains("tok-15"));
        assert!(cold_bytes > 500 * 1024, "cold walk over 16 x 64 KiB pids must read > 500 KiB, got {cold_bytes} B");

        let warm_mark = fleetd_infra::proc::thread_read_mark();
        let (warm_toks, warm_ok) = seat_census_with_cache(&proc, false, Some(&cache)).unwrap();
        let warm_bytes = fleetd_infra::proc::thread_read_delta(warm_mark).unwrap_or(0);
        assert!(warm_ok);
        assert_eq!(warm_toks, cold_toks);
        assert!(
            warm_bytes < 32 * 1024,
            "warm walk over 16 unchanged pids must skip cmdline+environ (< 32 KiB, got {warm_bytes} B vs cold {cold_bytes} B)"
        );

        // 1. Same-binary execve updates env_start -> invalidates pid 1000.
        write_pid(1000, "ssh", &bin_a, 500, 99999, "exec-new");
        let (t1, ok1) = seat_census_with_cache(&proc, false, Some(&cache)).unwrap();
        assert!(ok1 && t1.contains("exec-new") && !t1.contains("tok-0"));

        // 2. PID reuse updates starttime -> invalidates pid 1001.
        write_pid(1001, "ssh", &bin_a, 777, 9001, "reused-new");
        let (t2, ok2) = seat_census_with_cache(&proc, false, Some(&cache)).unwrap();
        assert!(ok2 && t2.contains("reused-new") && !t2.contains("tok-1"));

        // 3. comm change -> invalidates pid 1002.
        write_pid(1002, "claude", &bin_a, 502, 9002, "comm-new");
        let (t3, ok3) = seat_census_with_cache(&proc, false, Some(&cache)).unwrap();
        assert!(ok3 && t3.contains("comm-new") && !t3.contains("tok-2"));

        // 4. exe symlink target change -> invalidates pid 1003.
        write_pid(1003, "ssh", &bin_b, 503, 9003, "exe-new");
        let (t4, ok4) = seat_census_with_cache(&proc, false, Some(&cache)).unwrap();
        assert!(ok4 && t4.contains("exe-new") && !t4.contains("tok-3"));

        // 5. Exited PID is pruned from tokens and cache entries.
        fs::remove_dir_all(proc.join("1004")).unwrap();
        let (t5, ok5) = seat_census_with_cache(&proc, false, Some(&cache)).unwrap();
        assert!(ok5 && !t5.contains("tok-4"));
        assert!(!cache.lock().unwrap().entries.contains_key(&1004));

        // 6. Unreadable environ on a claude-comm PID is never cached and fails closed (complete == false).
        let p_bad = proc.join("2000");
        fs::create_dir_all(&p_bad).unwrap();
        fs::write(p_bad.join("stat"), make_stat(2000, "claude", 800, 12345)).unwrap();
        symlink(&bin_a, p_bad.join("exe")).unwrap();
        fs::write(p_bad.join("cmdline"), b"claude\0--resume\0").unwrap();
        fs::write(p_bad.join("environ"), b"SECRET=1\0").unwrap();
        fs::write(p_bad.join("status"), b"Name:\tclaude\nState:\tS (sleeping)\n").unwrap();
        fs::write(p_bad.join("comm"), b"claude\n").unwrap();
        fs::set_permissions(p_bad.join("environ"), fs::Permissions::from_mode(0o000)).unwrap();
        let (t6, ok6) = seat_census_with_cache(&proc, false, Some(&cache)).unwrap();
        assert!(!ok6, "unreadable claude environ must mark census incomplete");
        assert!(t6.contains("--resume"), "readable cmdline tokens must still be preserved");
        assert!(!cache.lock().unwrap().entries.contains_key(&2000), "failed PID must never enter cache");
        let _ = fs::set_permissions(p_bad.join("environ"), fs::Permissions::from_mode(0o644));

        let _ = fs::remove_dir_all(&dir);
    }
}
