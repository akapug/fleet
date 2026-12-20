//! The disk step of the resident gc loop: declared classes with per-class retention, aged RAM scratch archived before it is freed, and the empty `agents-pid*.slice` units reaped.
//!
//! THE LAYOUT IS DECLARED, NEVER GUESSED, AND SHIPS EMPTY: each class names its roots (`disk.class.<name>.paths`) and its
//! idle age. What a class does is code: tool_caches deletes idle children of a cache root; idle_unowned moves to the cold
//! tier; ram_scratch, seat_scratch and job_scratch archive through the scratch eviction pair before they free; fleet_estate
//! renames into `disk.trash_path` (`fleet-disk/<UTC stamp>/<abs path>`, which trash-reap ages and deletes) only when no
//! process holds or names a match, no open lane lease names it, no git link ties it to a tree outside it and no repository
//! inside it holds work no remote has, one moves-ledger row per rename. A path under or holding a fence, younger than its bound, held by a process, a link,
//! another user's, or unreadable is kept, and UNKNOWN frees nothing. Dry unless the verb or `disk.auto_apply` applies.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::settings::Settings;
use fleetd_seats::census::is_pid_gone;

pub const DAY: f64 = 86400.0;
pub const VOLATILE_FS: [&str; 3] = ["tmpfs", "ramfs", "devtmpfs"];
pub const MOUNTS: &str = "/proc/mounts";
pub const TERMINAL_SUFFIXES: [&str; 2] = [".exit", ".orphaned"];
/// The refusal an archive or cold candidate reads while duty 3's eviction pair is not wired.
pub const EVICTION_PAIR_UNWIRED: &str = "the archive-then-evict pair is not wired in fleet 0.1 yet";

pub struct Class {
    pub name: &'static str,
    pub unit: &'static str,
    pub act: &'static str,
    pub ram: bool,
    pub seat: bool,
    pub records: Option<&'static str>,
    pub paths: &'static str,
    pub idle: &'static str,
    pub estate: bool,
}

pub const CLASSES: [Class; 6] = [
    Class { name: "tool_caches", unit: "child", act: "delete", ram: false, seat: false, records: None,
            paths: "disk.class.tool_caches.paths", idle: "disk.class.tool_caches.idle_days", estate: false },
    Class { name: "idle_unowned", unit: "match", act: "cold", ram: false, seat: false, records: None,
            paths: "disk.class.idle_unowned.paths", idle: "disk.class.idle_unowned.idle_days", estate: false },
    Class { name: "ram_scratch", unit: "match", act: "archive", ram: true, seat: false, records: None,
            paths: "disk.class.ram_scratch.paths", idle: "disk.class.ram_scratch.idle_days", estate: false },
    Class { name: "seat_scratch", unit: "match", act: "archive", ram: false, seat: true, records: Some("disk.class.seat_scratch.records"),
            paths: "disk.class.seat_scratch.paths", idle: "disk.class.seat_scratch.idle_days", estate: false },
    Class { name: "job_scratch", unit: "match", act: "archive", ram: false, seat: false, records: Some("disk.class.job_scratch.records"),
            paths: "disk.class.job_scratch.paths", idle: "disk.class.job_scratch.idle_days", estate: false },
    Class { name: "fleet_estate", unit: "match", act: "trash", ram: false, seat: false, records: None,
            paths: "disk.class.fleet_estate.paths", idle: "disk.class.fleet_estate.idle_days", estate: true },
];

#[derive(Default, Debug)]
pub struct Report {
    pub acts: Vec<Value>,
    pub would: Vec<Value>,
    pub lines: Vec<String>,
    pub errors: usize,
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

/// (newest mtime in the tree, bytes); Err on any unreadable entry. Never follows a link.
fn newest(path: &Path) -> Result<(f64, u64), String> {
    let (mut newest, mut size, mut stack) = (0.0f64, 0u64, vec![path.to_path_buf()]);
    while let Some(here) = stack.pop() {
        let md = fs::symlink_metadata(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
        newest = newest.max(mtime_f(&md));
        if md.is_dir() {
            let rd = fs::read_dir(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
            stack.extend(rd.flatten().map(|e| e.path()));
        } else if md.is_file() {
            size += md.size();
        }
    }
    Ok((newest, size))
}

/// (holds no regular file, newest mtime, bytes); Err on any unreadable entry.
fn emptiness(path: &Path) -> Result<(bool, f64, u64), String> {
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

/// One pass over `proc` -> (tokens some live process of this user names, complete). Keep every name already
/// observed, even if the next read loses the pid. Check status and comm after a failed read: a vanished task
/// does not block the pass, but a still-readable potential session makes it incomplete.
fn seat_census(proc: &Path) -> Result<(BTreeSet<String>, bool), String> {
    let real_proc = real(proc) == real(Path::new("/proc"));
    let (me, self_pid) = (getuid(), real_proc.then(|| std::process::id().to_string()));
    let pids: Vec<String> = fs::read_dir(proc).map_err(|e| format!("the process table could not be listed ({})", exc(&e)))?
        .flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).collect();
    let (mut named, mut unread) = (BTreeSet::new(), false);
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
    Ok((named, !unread))
}

fn is_held(path: &str, held: &BTreeSet<String>) -> bool {
    held.iter().any(|h| under(h, path))
}

/// Remove one unit of the delete class: a tree whole, a file by unlink.
fn remove(path: &Path, md: &fs::Metadata) -> io::Result<()> {
    if md.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }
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

pub fn run_classes(settings: &Settings, apply: bool, now: f64, rep: &mut Report, proc: &Path, mounts: &str) {
    let mut fences = fences(settings);
    let me = getuid();
    let moves_left = settings.int("disk.max_moves_per_run");
    let cold_path = settings.text("disk.cold_path");
    if !cold_path.is_empty() {
        fences.push(real(&Path::new(&expand(&cold_path)).join(settings.text("disk.cold_subdir"))));
    }
    let mut census: Option<(BTreeSet<String>, Vec<String>)> = None;
    let mut table: Option<Vec<(String, String)>> = None;
    for class in CLASSES.iter().filter(|c| !c.estate) {
        let name = class.name;
        rep.note(format!("disk class {name}: {}, idle {} d", class.act, py_value(&settings.value(class.idle))));
        let bound = settings.number(class.idle) * DAY;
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
                if class.act != "delete" && !md.is_dir() {
                    continue;
                }
                let leaf = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut label = None;
                if let (Some(named), Some(recs)) = (&seat_named, &seat_recs) {
                    if named.contains(&leaf) {
                        rep.note(format!("  LIVE {}: a live process names it; kept", path.display()));
                        continue;
                    }
                    if !recs.contains(&leaf) {
                        let (empty, newest_t, size) = match emptiness(&path) {
                            Ok(got) => got,
                            Err(e) => {
                                rep.unknown(format!("{name}: {e}"));
                                continue;
                            }
                        };
                        if !empty {
                            rep.note(format!("  UNNAMED {}: UNKNOWN, no session record names it; {} MB, idle {:.1} d; kept (has content — unknown is not dead; name it to reclaim)",
                                             path.display(), size >> 20, (now - newest_t) / DAY));
                            continue;
                        }
                        if now - newest_t < bound {
                            continue;
                        }
                        label = Some(format!("{name} {} (empty, idle {:.1} d)", path.display(), (now - newest_t) / DAY));
                    }
                }
                if label.is_none() {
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
                    let (newest_t, size) = match newest(&path) {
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
                    label = Some(format!("{name} {} ({} MB, idle {:.1} d)", path.display(), size >> 20, (now - newest_t) / DAY));
                }
                let label = label.unwrap_or_default();
                if class.act != "delete" {
                    if class.act == "cold" && cold_path.is_empty() {
                        rep.unknown(format!("{name}: class {name} has no cold tier declared (disk.cold_path)"));
                        continue;
                    }
                    if moves_left <= 0 {
                        rep.note(format!("  move budget (disk.max_moves_per_run) spent; {} waits", path.display()));
                        continue;
                    }
                    rep.unknown(format!("{name}: {EVICTION_PAIR_UNWIRED}"));
                    continue;
                }
                if census.is_none() {
                    match census_of(proc) {
                        Ok(c) => census = Some(c),
                        Err(e) => {
                            rep.unknown(format!("{name}: {e}"));
                            continue;
                        }
                    }
                }
                let (held, unread) = census.clone().unwrap_or_default();
                if !complete(&unread, proc, std::slice::from_ref(&rp)) {
                    rep.unknown(format!("{name}: the process census is incomplete"));
                    continue;
                }
                if is_held(&rp, &held) {
                    rep.note(format!("  HELD {}: a process holds it; kept", path.display()));
                    continue;
                }
                if !apply {
                    rep.act(name, label, false);
                    continue;
                }
                match remove(&path, &md) {
                    Ok(()) => rep.act(name, label, true),
                    Err(e) => {
                        rep.errors += 1;
                        rep.lines.push(format!("  FAILED {label}: {}", crate::py_os_error(&e, Some(&path.to_string_lossy()))));
                    }
                }
            }
        }
    }
}

/// fleet_estate's trash subdirectory: a move lands at `<disk.trash_path>/fleet-disk/<UTC stamp>/<its absolute path>`, the stamp
/// unit trash-reap ages by its name and deletes past `trash.retention_days`.
pub const ESTATE_SUBDIR: &str = "fleet-disk";
/// The moves ledger's file name under `<fleet global>/.state` when `gc.moves_ledger` names none.
pub const MOVES_LEDGER: &str = "gc-moves.jsonl";
/// How old the process census fleet_estate judges a match by may be: it is read again when older, so the custody a rename
/// acts on is never staler than this (a census per match would cost a /proc walk per rename).
pub const ESTATE_CENSUS_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(5);
/// The bound on each git question fleet_estate asks of a repository inside a match.
pub const ESTATE_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The moves ledger's path: `gc.moves_ledger`, else `<fleet global>/.state/gc-moves.jsonl`; None when neither is known.
pub fn moves_ledger(settings: &Settings, global_dir: Option<&Path>) -> Option<PathBuf> {
    let raw = settings.text("gc.moves_ledger");
    if !raw.trim().is_empty() {
        return Some(PathBuf::from(expand(raw.trim())));
    }
    global_dir.map(|g| g.join(".state").join(MOVES_LEDGER))
}

/// Open the moves ledger for append (created 0600, its folder made). A ledger that will not open moves nothing.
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
}

impl<'a> EstateCensus<'a> {
    fn new(proc: &'a Path) -> Self {
        EstateCensus { proc, read_at: None, held: Err(String::new()), named: Err(String::new()), paths: BTreeSet::new() }
    }

    fn fresh(&mut self) -> &mut Self {
        if self.read_at.is_none_or(|t| t.elapsed() > ESTATE_CENSUS_MAX_AGE) {
            self.held = census(self.proc);
            self.named = seat_census(self.proc);
            self.paths = self.named.as_ref().map(|(tokens, _)| named_paths(tokens)).unwrap_or_default();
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

/// Why a git link at `here` ties the match `unit` to a tree OUTSIDE it, else None. Two links do: a worktree's `.git`
/// FILE naming an admin dir elsewhere (it is a registered worktree of another repository), and an admin entry's `gitdir` file
/// (`.../worktrees/<name>/gitdir`) naming a worktree elsewhere (the match holds that worktree's repository). A link whose other
/// end is inside the match, or gone, ties nothing: the match moves whole and nothing outside it breaks.
fn git_tie(here: &Path, unit: &str) -> Result<Option<String>, String> {
    let raw = fleetd_infra::fs::read_head(here, 4096).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
    let text = String::from_utf8_lossy(&raw).trim().to_string();
    let (other, registered) = if here.file_name().is_some_and(|n| n == ".git") {
        let Some(rest) = text.strip_prefix("gitdir:") else { return Ok(None) };
        let rest = rest.trim();
        let dir = here.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        (if rest.starts_with('/') { rest.to_string() } else { normpath(&format!("{dir}/{rest}")) }, true)
    } else {
        let named = Path::new(&text);
        let other = if named.file_name().is_some_and(|n| n == ".git") {
            named.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            text.clone()
        };
        if !other.starts_with('/') {
            return Ok(None);
        }
        (other, false)
    };
    if other.contains('\0') {
        return Err(format!("{} names no path (a NUL byte in it)", here.display()));
    }
    let other = real(Path::new(&other));
    if !Path::new(&other).exists() || under(&other, unit) {
        return Ok(None);
    }
    Ok(Some(if registered {
        format!("a registered worktree of {other}; worktree-gc owns it")
    } else {
        format!("it holds the repository of the worktree {other}")
    }))
}

/// The unit st_blocks counts in (POSIX stat), whatever the filesystem's own block size.
const STAT_BLOCK_BYTES: u64 = 512;

/// One walk of a match: its newest write, allocated bytes, nodes, the first git tie, and the repositories inside it
/// (each a worktree root or a bare repository).
#[derive(Default)]
struct EstateWalk {
    newest: f64,
    size: u64,
    nodes: u64,
    tie: Option<String>,
    repos: Vec<(PathBuf, bool)>,
}

/// One walk that never follows a link. It stops at the first entry written after `young_after` (a live tree is never walked
/// whole: its newest write then reads young, and nothing else is needed). Err on any unreadable entry: unreadable is never
/// idle.
fn estate_walk(path: &Path, young_after: f64) -> Result<EstateWalk, String> {
    let unit = path.to_string_lossy().into_owned();
    let (mut w, mut stack) = (EstateWalk::default(), vec![path.to_path_buf()]);
    while let Some(here) = stack.pop() {
        let md = fs::symlink_metadata(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
        w.nodes += 1;
        w.newest = w.newest.max(mtime_f(&md));
        if w.newest > young_after {
            break;
        }
        let leaf = here.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let parent = here.parent().unwrap_or(Path::new("/"));
        if md.is_dir() {
            let rd = fs::read_dir(&here).map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?;
            for entry in rd {
                stack.push(entry.map_err(|e| format!("{} unreadable ({})", here.display(), exc(&e)))?.path());
            }
            if leaf == ".git" {
                w.repos.push((parent.to_path_buf(), false));
            }
        } else if md.is_file() {
            w.size += md.blocks() * STAT_BLOCK_BYTES;
            let grand = parent.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if leaf == ".git" {
                w.repos.push((parent.to_path_buf(), false));
            }
            if w.tie.is_none() && (leaf == ".git" || (leaf == "gitdir" && grand == "worktrees")) {
                w.tie = git_tie(&here, &unit)?;
            }
            let parent_leaf = parent.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if leaf == "HEAD" && parent_leaf != ".git" && grand != "worktrees"
                && parent.join("objects").is_dir() && parent.join("refs").is_dir() {
                w.repos.push((parent.to_path_buf(), true));
            }
        }
    }
    Ok(w)
}

/// Why a repository inside a match holds work no remote has, else None: uncommitted changes in a worktree, or a commit some
/// ref holds that no remote-tracking ref holds. Err when git cannot answer: unknown work is never lost work.
fn git_work(repo: &Path, bare: bool) -> Result<Option<String>, String> {
    let ask = |args: &[&str]| crate::proxyfork::live_git(repo, args, ESTATE_GIT_TIMEOUT)
        .map_err(|e| format!("git cannot read {} ({})", repo.display(), e.detail));
    if !bare {
        // A quiet status can hide tracked changes (retire::snapshot) or omit untracked files by config.
        let flags = ask(&["ls-files", "-v", "-z"])?;
        if !flags.is_empty() && !flags.ends_with('\0') {
            return Err(format!("truncated index flag inventory in {}", repo.display()));
        }
        if flags.split_terminator('\0').any(|entry| !entry.starts_with("H ")) {
            return Ok(Some(format!("unsupported index flag in {}", repo.display())));
        }
        if !ask(&["status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=none"])?.is_empty() {
            return Ok(Some(format!("uncommitted work in {}", repo.display())));
        }
    }
    match ask(&["rev-list", "--count", "--max-count=1", "--all", "--not", "--remotes"])?.trim() {
        "0" => Ok(None),
        "1" => Ok(Some(format!("commits no remote holds in {}", repo.display()))),
        other => Err(format!("git cannot read {} (rev-list said {other:?})", repo.display())),
    }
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

/// What a claim compares: dev, ino, mode (with its type), size and mtime in ns.
type Ident = (u64, u64, u32, u64, i128);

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

/// Settle the intent rows an earlier pass left without an outcome: a match found in the trash and gone from its path is
/// done, one still at its path and not in the trash was abandoned, anything else is named UNKNOWN for a hand. Dry only
/// names them. Err when the ledger will not read.
fn reconcile(ledger: &Path, apply: bool, now: f64, rep: &mut Report) -> Result<(), String> {
    let bytes = match fleetd_infra::fs::read_regular(ledger) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("the moves ledger {} is unreadable ({})", ledger.display(), exc(&e))),
    };
    let mover = format!("gc:disk:{}", CLASSES[5].name);
    let mut open: Vec<Value> = Vec::new();
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        return Err(format!("the moves ledger {} ends in an incomplete row", ledger.display()));
    }
    for line in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let row = serde_json::from_slice::<Value>(line).map_err(|e| format!("invalid moves ledger row ({e})"))?;
        if row["mover"] != mover.as_str() {
            continue;
        }
        match row["phase"].as_str() {
            Some("intent") => open.push(row),
            Some("done" | "abandoned") => open.retain(|r| r["id"] != row["id"]),
            _ => {}
        }
    }
    for row in open {
        let field = |key: &str| row[key].as_str().filter(|s| Path::new(s).is_absolute())
            .ok_or_else(|| format!("intent {} has no absolute {key}", row["id"]));
        let (path, held, dest) = (field("path")?, field("held")?, field("dest")?);
        let locate = |p: &str| match fs::symlink_metadata(p) {
            Ok(md) => Ok(Some((md.dev(), md.ino()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("intent {} cannot check {p} ({})", row["id"], exc(&e))),
        };
        if locate(held)?.is_some() {
            return Err(format!("intent {} still holds {path} at {held}; inspect it before moving anything else", row["id"]));
        }
        let expected = row["dev"].as_u64().zip(row["ino"].as_u64());
        let phase = match (locate(path)?, locate(dest)?) {
            (None, Some(id)) if expected == Some(id) => "done",
            (Some(id), None) if expected == Some(id) => "abandoned",
            _ => return Err(format!("intent {} ({path} via {held} to {dest}) has no unambiguous outcome", row["id"])),
        };
        if !apply {
            rep.note(format!("  [DRY] would settle intent row {} as {phase}", row["id"]));
            continue;
        }
        let settled = json!({"v": 2, "phase": phase, "id": row["id"], "at": now, "owner": "fleet", "mover": mover, "path": path,
            "dest": dest, "reconciled": true, "why": "the next pass found it there"});
        ledger_append(ledger, &settled).map_err(|e| format!("the moves ledger {} will not take a row ({})", ledger.display(), exc(&e)))?;
        rep.note(format!("  settled intent row {} as {phase}", row["id"]));
    }
    Ok(())
}

/// Why fleet_estate keeps one match (None when it may move), or "young": write age, a git link out, an open lease, a
/// process that holds or names it, a repository with work no remote has. Err is UNKNOWN: the match stays.
fn estate_refusal(real: &str, leaf: &str, bound: f64, now: f64, census: &mut EstateCensus, lanes: &BTreeSet<String>)
                  -> Result<(Option<String>, EstateWalk), String> {
    let walk = estate_walk(Path::new(real), now - bound)?;
    if now - walk.newest < bound {
        return Ok((Some("young".into()), walk));
    }
    if let Some(tie) = &walk.tie {
        return Ok((Some(tie.clone()), walk));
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
    for (repo, bare) in &walk.repos {
        if let Some(why) = git_work(repo, *bare)? {
            return Ok((Some(why), walk));
        }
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

#[allow(clippy::too_many_arguments)] // the settings, the act, the clock, the report, the three readings custody asks, the hooks
pub fn run_estate_with(settings: &Settings, apply: bool, now: f64, rep: &mut Report, proc: &Path, global_dir: Option<&Path>,
                       claims: &Result<PathBuf, String>, hooks: &EstateHooks) {
    let class = &CLASSES[5];
    let name = class.name;
    let entries = settings.words(class.paths);
    if entries.is_empty() {
        return;
    }
    let idle = settings.number(class.idle);
    let bound = idle * DAY;
    let max_moves = settings.int("disk.class.fleet_estate.max_moves").clamp(0, 1_000_000);
    rep.note(format!("disk class {name}: rename to the trash, idle {} d (max_moves {max_moves})", crate::py_g(idle)));
    if max_moves == 0 {
        rep.note(format!("class {name}: disk.class.fleet_estate.max_moves is 0; no estate entries moved this pass"));
        return;
    }
    let raw = settings.text("disk.trash_path");
    if raw.trim().is_empty() {
        rep.unknown(format!("class {name} has no trash declared (disk.trash_path)"));
        return;
    }
    let trash = expand(raw.trim());
    let trash_dev = match fs::symlink_metadata(&trash) {
        Ok(m) if m.is_dir() => m.dev(),
        Ok(_) => {
            rep.unknown(format!("class {name}: disk.trash_path {trash} is not a directory"));
            return;
        }
        Err(e) => {
            rep.unknown(format!("class {name}: {}", crate::py_os_error(&e, Some(&trash))));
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
    if apply {
        if let Err(e) = ledger_open(&ledger) {
            rep.unknown(format!("class {name}: the moves ledger {} will not open ({})", ledger.display(), exc(&e)));
            return;
        }
    }
    let mut fences = fences(settings);
    fences.push(real(Path::new(&trash)));
    fences.push(real(ledger.parent().unwrap_or(Path::new("/"))));
    let shelf = Path::new(&trash).join(ESTATE_SUBDIR).join(crate::gc_retain::stamp_of(now));
    if let Err(e) = reconcile(&ledger, apply, now, rep) {
        rep.unknown(format!("class {name}: {e}"));
        return;
    }
    let (mut census, me, mut seen) = (EstateCensus::new(proc), getuid(), BTreeSet::new());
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
            // A move claims the object judged, never a name: its identity and the scan mark are read before the walk.
            let scan = if apply {
                let mark = hooks.scan_mark_ns.unwrap_or_else(scan_mark);
                match scanned(&rp) {
                    Ok(id) => Some((id, mark)),
                    Err(e) => {
                        rep.unknown(format!("{name} {}: unreadable ({})", path.display(), exc(&e)));
                        continue;
                    }
                }
            } else {
                None
            };
            let (why, walk) = match estate_refusal(&rp, &leaf, bound, now, &mut census, &lanes) {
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
                rep.note(format!("  KEPT {label}: {why}"));
                kept += 1;
                continue;
            }
            if !apply {
                rep.act(name, label, false);
                would += 1;
                would_bytes += walk.size;
                continue;
            }
            let Some((judged, mark)) = scan else { continue };
            if let Some(hook) = hooks.judged {
                hook(Path::new(&rp));
            }
            let held = match prepare_claim(&rp) {
                Ok(held) => held,
                Err(e) => {
                    rep.unknown(format!("{name} {}: {e}", path.display()));
                    continue;
                }
            };
            let dest = shelf.join(rp.trim_start_matches('/'));
            let id = format!("{}-{mark}-{}", std::process::id(), CUSTODY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            let mover = format!("gc:disk:{name}");
            let intent = json!({"v": 2, "phase": "intent", "id": id, "at": now, "owner": "fleet", "mover": mover, "path": rp,
                "dest": dest.to_string_lossy(), "held": held.held_path.to_string_lossy(), "dev": judged.0, "ino": judged.1});
            if let Err(e) = ledger_append(&ledger, &intent) {
                rep.errors += 1;
                rep.lines.push(format!("  FAILED the moves ledger {}: its intent row did not write ({}); nothing more moves",
                                       ledger.display(), exc(&e)));
                let _ = held.parent.unlink_child(&held.custody_name, true);
                return;
            }
            let abandoned = |why: &str, rep: &mut Report| {
                let row = json!({"phase": "abandoned", "why": why, "v": 2, "id": id, "at": now, "owner": "fleet",
                    "mover": mover, "path": rp, "dest": dest.to_string_lossy()});
                if let Err(e) = ledger_append(&ledger, &row) {
                    rep.errors += 1;
                    rep.lines.push(format!("  FAILED to close intent {id} ({}); nothing more moves", exc(&e)));
                    return false;
                }
                true
            };
            if let Err(e) = held.parent.rename_child_noreplace(&held.leaf, &held.custody, &held.leaf) {
                let _ = held.parent.unlink_child(&held.custody_name, true);
                let why = if e.kind() == io::ErrorKind::NotFound { "gone since it was judged".to_owned() }
                          else { format!("its claim did not rename ({})", exc(&e)) };
                if !abandoned(&why, rep) { return; }
                rep.note(format!("  KEPT {label}: {why}"));
                kept += 1;
                continue;
            }
            if let Some(why) = verify(&held, judged, mark) {
                if !put_back(held, &label, rep) || !abandoned(&why, rep) {
                    return;
                }
                rep.note(format!("  KEPT {label}: {why}"));
                kept += 1;
                continue;
            }
            if let Some(hook) = hooks.claimed {
                hook(Path::new(&rp));
            }
            // Identity does not fence a lease: a grant may have arrived while the tree was walked or git was asked.
            match open_lanes(claims, now) {
                Ok(current) if current.contains(&leaf) => {
                    let why = "an open lane lease names it at the move";
                    if !put_back(held, &label, rep) || !abandoned(why, rep) {
                        return;
                    }
                    rep.note(format!("  KEPT {label}: {why}"));
                    kept += 1;
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    if put_back(held, &label, rep) {
                        abandoned(&e, rep);
                        rep.unknown(format!("class {name}: {e}"));
                    }
                    return;
                }
            }
            if let Err(e) = move_held(&held, &dest) {
                rep.errors += 1;
                rep.lines.push(format!("  FAILED {label}: {e}"));
                if !put_back(held, &label, rep) || !abandoned(&e, rep) {
                    return;
                }
                continue;
            }
            if let Err(e) = held.parent.unlink_child(&held.custody_name, true) {
                rep.lines.push(format!("  NOTE the empty custody dir {} stays ({})", held.held_path.parent().unwrap_or(Path::new("/")).display(), exc(&e)));
            }
            if let Some(hook) = hooks.moved {
                hook(&dest);
            }
            let row = json!({"v": 2, "phase": "done", "id": id, "at": now, "owner": "fleet", "mover": mover, "path": rp,
                "dest": dest.to_string_lossy(), "bytes": walk.size, "nodes": walk.nodes, "idle_days": format!("{idle_d:.2}").parse::<f64>().unwrap_or(idle_d),
                "why": format!("no write for {idle_d:.1} d (bound {} d); no process holds or names it; no open lane lease; no git \
                                link to a tree outside it; no repository in it holds work no remote has; claimed as judged", crate::py_g(idle))});
            if let Err(e) = ledger_append(&ledger, &row) {
                rep.errors += 1;
                rep.lines.push(format!("  FAILED the moves ledger {}: {}; {} is in the trash at {}, its intent row {id} stays for the next \
                                        pass to reconcile, and nothing more moves", ledger.display(), exc(&e), path.display(), dest.display()));
                return;
            }
            rep.act(name, label, true);
            moved += 1;
            moved_bytes += walk.size;
        }
    }
    let (n, bytes) = if apply { (moved, moved_bytes) } else { (would, would_bytes) };
    rep.note(format!("disk class {name}: {} {n} ({:.1} MB), kept {kept}; ledger {}", if apply { "moved" } else { "would move" },
                     bytes as f64 / (1u64 << 20) as f64, ledger.display()));
}

/// The empty `<prefix><pid>.slice` units under `disk.slices.root`, reaped through `disk.slices.stop_argv` in batches.
pub fn run_slices(settings: &Settings, apply: bool, now: f64, rep: &mut Report, proc: &Path) {
    let root = expand(&settings.text("disk.slices.root"));
    let prefix = settings.text("disk.slices.prefix");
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
    let idle = settings.number("disk.slices.idle_s");
    let mut empty = Vec::new();
    for name in names {
        let Some(pid) = name.strip_prefix(prefix.as_str()).and_then(|r| r.strip_suffix(".slice")) else { continue };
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
    if empty.is_empty() {
        return;
    }
    if !apply {
        rep.act("slices", format!("reap {} empty slice units ({} ... {})", empty.len(), empty[0], empty[empty.len() - 1]), false);
        return;
    }
    let size = settings.int("disk.slices.batch").max(1) as usize;
    let argv = settings.words("disk.slices.stop_argv");
    for batch in empty.chunks(size) {
        let (rc, err) = stop(&argv, batch);
        if rc == Some(0) {
            rep.act("slices", format!("reaped {} empty slice units ({} ... {})", batch.len(), batch[0], batch[batch.len() - 1]), true);
        } else {
            rep.errors += 1;
            rep.lines.push(format!("  FAILED stop of {} slice units exited {}: {err}", batch.len(),
                                   rc.map(|c| c.to_string()).unwrap_or_else(|| "None".into())));
        }
    }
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

pub fn run(settings: &Settings, apply: bool, now: f64, global_dir: &Path) -> Report {
    run_with(settings, apply, now, global_dir, Path::new("/proc"), &EstateHooks::default())
}

/// The same disk pass over the process table at `proc` (the resident: /proc), with the estate fixture's clock or writer
/// hooks; a test passes its own table so the pass never reads the host's processes.
pub fn run_with(settings: &Settings, apply: bool, now: f64, global_dir: &Path, proc: &Path, hooks: &EstateHooks) -> Report {
    let mut rep = Report::default();
    run_classes(settings, apply, now, &mut rep, proc, MOUNTS);
    run_estate_with(settings, apply, now, &mut rep, proc, Some(global_dir), &fleetd_infra::claimsbook::path(global_dir), hooks);
    run_slices(settings, apply, now, &mut rep, proc);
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
            for e in fs::read_dir(base.join("fd"))? {
                let e = e?;
                match fs::read_link(e.path()) {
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

fn census_of(proc: &Path) -> Result<(BTreeSet<String>, Vec<String>), String> {
    census(proc)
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

    #[test]
    fn run_estate_honours_disk_class_fleet_estate_max_moves() {
        let dir = std::env::temp_dir().join(format!("fleetd-gcdisk-estate-max-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let trash = dir.join("trash");
        fs::create_dir_all(&trash).unwrap();
        let cfg = serde_json::json!({
            "disk.class.fleet_estate.paths": [dir.join("work/*").display().to_string()],
            "disk.class.fleet_estate.idle_days": 7,
            "disk.class.fleet_estate.max_moves": 0,
            "disk.trash_path": trash.display().to_string()
        });
        fs::write(dir.join("settings.json"), cfg.to_string()).unwrap();
        let settings = Settings::load(&dir);
        let mut rep = Report::default();
        run_estate_with(&settings, false, 0.0, &mut rep, Path::new("/proc"), Some(&dir), &Ok(dir.join("claims.json")), &EstateHooks::default());
        assert!(
            rep.lines.iter().any(|n| n.contains("disk.class.fleet_estate.max_moves is 0")),
            "max_moves=0 must stop early with a note: {:?}",
            rep.lines
        );
        assert_eq!(rep.errors, 0, "max_moves=0 must not emit custody unknown: {:?}", rep.lines);

        let cfg2 = serde_json::json!({
            "disk.class.fleet_estate.paths": [dir.join("work/*").display().to_string()],
            "disk.class.fleet_estate.idle_days": 7,
            "disk.class.fleet_estate.max_moves": 12,
            "disk.trash_path": trash.display().to_string()
        });
        fs::write(dir.join("settings.json"), cfg2.to_string()).unwrap();
        let settings2 = Settings::load(&dir);
        let mut rep2 = Report::default();
        fs::write(dir.join("claims.json"), b"{}").unwrap();
        run_estate_with(&settings2, false, 0.0, &mut rep2, Path::new("/proc"), Some(&dir), &Ok(dir.join("claims.json")), &EstateHooks::default());
        assert!(
            rep2.lines.iter().any(|n| n.contains("max_moves 12")),
            "max_moves=12 must report cap: {:?}",
            rep2.lines
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
