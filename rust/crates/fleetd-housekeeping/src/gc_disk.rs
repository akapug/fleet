//! The disk step of the resident gc loop: declared classes with per-class retention, aged RAM scratch archived before it is freed, and the empty `agents-pid*.slice` units reaped.
//!
//! THE LAYOUT IS DECLARED, NEVER GUESSED, AND SHIPS EMPTY: each class names its roots (`disk.class.<name>.paths`) and its
//! idle age. What a class does is code: tool_caches deletes idle children of a cache root; idle_unowned moves to the cold
//! tier; ram_scratch, seat_scratch and job_scratch archive through the scratch eviction pair before they free; fleet_estate
//! renames into `disk.trash_path`. A path under or holding a fence, younger than its bound, held by a process, a link,
//! another user's, or unreadable is kept, and UNKNOWN frees nothing. Dry unless the verb or `disk.auto_apply` applies.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::settings::Settings;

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

fn proc_bytes(base: &Path, leaf: &str) -> Option<Vec<u8>> {
    fleetd_infra::fs::read_head(&base.join(leaf), 1 << 20).ok()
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

fn seat_excused(base: &Path) -> bool {
    let Some(status) = proc_bytes(base, "status") else { return false };
    let status = String::from_utf8_lossy(&status);
    match status.lines().find_map(|l| l.strip_prefix("State:")).and_then(|s| s.split_whitespace().next()) {
        Some("Z" | "X") => return true,
        Some(_) => {}
        None => return false,
    }
    let Some(comm) = proc_bytes(base, "comm") else { return false };
    let comm = String::from_utf8_lossy(&comm).trim().to_string();
    let versioned = {
        let mut parts = comm.split('.');
        let first = parts.next().unwrap_or("");
        !first.is_empty() && first.bytes().all(|c| c.is_ascii_digit())
            && comm.split('.').nth(1).is_some_and(|p| p.bytes().next().is_some_and(|c| c.is_ascii_digit()))
    };
    !(comm == "claude" || comm == "claude.exe" || versioned)
}

/// One pass over `proc` -> (tokens some live process of this user names, complete).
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
        if (argv.is_none() || env.is_none()) && !seat_excused(&base) {
            unread = true;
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

pub fn run_estate(settings: &Settings, rep: &mut Report, global_dir: Option<&Path>) {
    let class = &CLASSES[5];
    let entries = settings.words(class.paths);
    if entries.is_empty() {
        return;
    }
    let idle = settings.number(class.idle);
    let max_moves = settings.int("disk.class.fleet_estate.max_moves").clamp(0, 1_000_000);
    rep.note(format!(
        "disk class {}: rename to the trash, idle {} d (max_moves {})",
        class.name,
        crate::py_g(idle),
        max_moves
    ));
    if max_moves == 0 {
        rep.note(format!(
            "class {}: disk.class.fleet_estate.max_moves is 0; no estate entries moved this pass",
            class.name
        ));
        return;
    }
    let raw = settings.text("disk.trash_path");
    let trash = raw.trim();
    if trash.is_empty() {
        rep.unknown(format!("class {} has no trash declared (disk.trash_path)", class.name));
        return;
    }
    let trash = expand(trash);
    match fs::symlink_metadata(&trash) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            rep.unknown(format!("class {}: disk.trash_path {trash} is not a directory", class.name));
            return;
        }
        Err(e) => {
            rep.unknown(format!("class {}: {}", class.name, crate::py_os_error(&e, Some(&trash))));
            return;
        }
    }
    if global_dir.is_none() && settings.text("gc.moves_ledger").is_empty() {
        rep.unknown(format!("class {}: no moves ledger is known (gc.moves_ledger, or the fleet global dir)", class.name));
        return;
    }
    rep.unknown(format!("class {}: its custody checks (process naming, lane leases, git links) are not wired in fleet 0.1 yet", class.name));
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
    let mut rep = Report::default();
    run_classes(settings, apply, now, &mut rep, Path::new("/proc"), MOUNTS);
    run_estate(settings, &mut rep, Some(global_dir));
    run_slices(settings, apply, now, &mut rep, Path::new("/proc"));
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
            return matches!(fs::symlink_metadata(proc.join(&hop)), Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3));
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

/// One pass over `proc` -> (paths some process holds as cwd, root or an open fd; pids of this user unread). Err when the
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
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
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
        run_estate(&settings, &mut rep, Some(&dir));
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
        run_estate(&settings2, &mut rep2, Some(&dir));
        assert!(
            rep2.lines.iter().any(|n| n.contains("max_moves 12")),
            "max_moves=12 must report cap: {:?}",
            rep2.lines
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
