//! What file-write's shell half reads of the host where gen3 read it in Python (fleetd/hooks/rungs/file_write.py), so the
//! hosted rule decides natively what it once deferred (HARM-1 corpus fw-disk-dd and fw-git-lock):
//!
//! - `disk.held` (`_mounted_devices`): the block devices the host's mounted filesystems and swap stand on;
//! - `git.lock_held` (`_unheld`): why a 0-byte git lock may still be held, "" when nothing holds it.
//!
//! The decision is the rule's (rules/file_write.ts); these only say what the host holds.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use fleetd_infra::fs::read_regular;
use serde_json::Value;

use super::{realpath, LiveReader};

const PROC: &str = "/proc";
const SYS_BLOCK: &str = "/sys/class/block";
/// `REFUSED_RETRIES`/`REFUSED_RETRY_S`: a git inside its execve refuses its identity for a moment; ask again first.
const REFUSED_RETRIES: usize = 5;
const REFUSED_RETRY: Duration = Duration::from_millis(10);
/// `_GIT_VALUED`: git's global options that take their value as the next word.
const GIT_VALUED: &[&str] = &["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--config-env", "--attr-source"];
const ESRCH: i32 = 3;

/// `disk.held` and `git.lock_held`, by fact name ([`super::live_reader`]).
pub(crate) static READERS: &[(&str, LiveReader)] = &[
    ("disk.held", |_, _| Ok(mounted_devices(Path::new(PROC), Path::new(SYS_BLOCK)).map_or(Value::Null, |held| held.into_iter().map(Value::String).collect()))),
    ("git.lock_held", |_, args| {
        let arr = args.as_array().ok_or_else(|| "git.lock_held wants [path, common]".to_string())?;
        let (Some(path), Some(common)) = (arr.first().and_then(Value::as_str), arr.get(1).and_then(Value::as_str)) else {
            return Err("git.lock_held wants [path, common]".into());
        };
        Ok(Value::String(lock_held(Path::new(PROC), path, common)))
    }),
];

/// `os.path.realpath`, which never fails.
fn rp(p: &str) -> String { realpath(p).unwrap_or_else(|_| p.to_string()) }

/// `posixpath.join(a, b)`.
fn join(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() { b.to_string() } else if a.ends_with('/') { format!("{a}{b}") } else { format!("{a}/{b}") }
}

/// `posixpath.dirname`.
fn dirname(p: &str) -> String {
    let head = &p[..p.rfind('/').map_or(0, |i| i + 1)];
    if !head.is_empty() && head.bytes().any(|b| b != b'/') { head.trim_end_matches('/').to_string() } else { head.to_string() }
}

/// `posixpath.basename`.
fn basename(p: &str) -> &str { &p[p.rfind('/').map_or(0, |i| i + 1)..] }
/// FileNotFoundError or ProcessLookupError: the thing (or its process) is gone.
fn gone(e: &io::Error) -> bool { e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(ESRCH) }
fn denied(e: &io::Error) -> bool { e.kind() == ErrorKind::PermissionDenied }
fn text(path: &Path) -> io::Result<String> { read_regular(path).map(|b| String::from_utf8_lossy(&b).into_owned()) }
fn safe_sys_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// `_mounted_devices`: the resolved /dev path of every block device a mounted filesystem or swap stands on, and of each
/// disk or device under it; None when the mount table is unreadable or a mounted /dev source has no `/sys/class/block`
/// entry to follow (`/dev/root`), so its disk is unknown.
pub fn mounted_devices(proc: &Path, block: &Path) -> Option<Vec<String>> {
    let mounts = text(&proc.join("self/mounts")).ok()?;
    let mut sources: Vec<String> = mounts.lines().filter_map(|l| l.split_whitespace().next()).map(str::to_string).collect();
    // fail-open-allow: a swap table that does not read adds nothing, gen3's own `except OSError: pass`
    if let Ok(swaps) = text(&proc.join("swaps")) {
        sources.extend(swaps.lines().skip(1).filter_map(|l| l.split_whitespace().next()).map(str::to_string));
    }
    let mut held = BTreeSet::new();
    let mut queue: Vec<String> = sources.iter().filter(|s| s.starts_with("/dev/")).map(|s| rp(s)).collect();
    while let Some(device) = queue.pop() {
        if !held.insert(device.clone()) { continue; }
        let base = basename(&device);
        let entry = block.join(base);
        if !safe_sys_name(base) || !entry.exists() { return None; }
        let parent = basename(&dirname(&rp(&entry.to_string_lossy()))).to_string();
        if safe_sys_name(&parent) && block.join(&parent).exists() { queue.push(format!("/dev/{parent}")); }
        if let Ok(slaves) = fs::read_dir(entry.join("slaves")) {
            queue.extend(slaves.flatten().map(|e| format!("/dev/{}", e.file_name().to_string_lossy())));
        }
    }
    Some(held.into_iter().collect())
}

/// `_unheld(lock, path, common)`: why the lock at `path` (repository git dir `common`) may still be held, or "" when
/// no process has it open and no git that may take it (`may_hold`) is running. A process table this caller cannot read
/// is no check at all; a process that refuses its identity is asked again (`REFUSED_RETRIES`) before it is believed.
pub fn lock_held(proc: &Path, path: &str, common: &str) -> String {
    let lock = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if gone(&e) => return String::new(), // gone since the rule's stat: nothing to hold
        Err(e) => return format!("the lock could not be inspected: {e}"),
    };
    let Ok(rd) = fs::read_dir(proc) else { return "the process table could not be read".into(); };
    let pids: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).collect();
    if fs::read_dir(proc.join("self/fd")).is_err() { return "the process table could not be read".into(); }
    if pids.is_empty() { return "the process table is empty".into(); }
    for pid in pids {
        let at = proc.join(&pid);
        let (mut why, mut refused) = held_by(&at, &pid, &lock, path, common);
        for _ in 0..REFUSED_RETRIES {
            if !refused { break; }
            std::thread::sleep(REFUSED_RETRY);
            (why, refused) = held_by(&at, &pid, &lock, path, common);
        }
        if !why.is_empty() { return why; }
    }
    String::new()
}

fn unheld() -> (String, bool) { (String::new(), false) }

/// `_held_by`: (why the process at `at` may hold the lock, or ""; whether that why is only a refused read).
fn held_by(at: &Path, pid: &str, lock: &Metadata, path: &str, common: &str) -> (String, bool) {
    let comm = match text(&at.join("comm")) {
        Ok(t) => t.trim().to_string(),
        Err(e) if gone(&e) => return unheld(),
        Err(e) => return (format!("process {pid} could not be read"), denied(&e)),
    };
    let git = comm == "git" || comm.starts_with("git-");
    if git {
        let cwd = match fs::read_link(at.join("cwd")) {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(e) if gone(&e) => return unheld(),
            Err(e) => return (format!("a git process (pid {pid}) could not be read"), denied(&e)),
        };
        match git_target(at, &cwd) {
            Ok((gitdir, index)) if may_hold(path, common, gitdir.as_deref(), index.as_deref()) => {
                return (format!("a git process (pid {pid}) is working in {cwd} on git dir {}", gitdir.as_deref().unwrap_or("None")), false);
            }
            Ok(_) => {}
            Err(Unread::Gone) if !at.exists() => return unheld(),
            Err(Unread::Gone) => return (format!("a git process (pid {pid}) works in {cwd}, whose git dir could not be read"), false),
            Err(Unread::Other(why, refused)) => return (format!("a git process (pid {pid}) works in {cwd}, whose git dir could not be told: {why}"), refused),
        }
    }
    let fds = match fs::read_dir(at.join("fd")) {
        Ok(rd) => rd,
        Err(e) if gone(&e) => return unheld(),
        Err(e) if denied(&e) => return if git { (format!("a git process (pid {pid}) hides its open files"), true) } else { unheld() },
        Err(_) => return (format!("process {pid}'s open files could not be read"), false),
    };
    let mut closed: Option<Option<bool>> = None;
    for fd in fds.flatten() {
        match fs::metadata(fd.path()) {
            Ok(opened) if (opened.dev(), opened.ino()) == (lock.dev(), lock.ino()) => return (format!("a process (pid {pid}) holds it open"), false),
            Ok(_) => {}
            Err(e) if gone(&e) => continue, // the descriptor or its process vanished mid-scan
            Err(e) => match *closed.get_or_insert_with(|| closed_to_caller(at)) {
                None => continue,
                Some(true) if !git => continue,
                _ => return (format!("a process (pid {pid}) may hold it open: its open files could not be read"), denied(&e)),
            },
        }
    }
    unheld()
}

/// `_closed`: whether the process's /proc identity is closed to this caller (its own cwd hidden); None when it is gone.
fn closed_to_caller(at: &Path) -> Option<bool> {
    match fs::read_link(at.join("cwd")) { Ok(_) => Some(false), Err(e) if gone(&e) => None, Err(_) => Some(true) }
}

/// Why a git's target could not be told: its process (or a file it names) is gone, or another error (and whether that
/// error was a refused read).
enum Unread { Gone, Other(String, bool) }

impl From<io::Error> for Unread {
    fn from(e: io::Error) -> Self { if gone(&e) { Unread::Gone } else { Unread::Other(e.to_string(), denied(&e)) } }
}

/// `_git_target(where, at)`: the (git dir, index file) a git process works on, as git resolves them.
fn git_target(at: &Path, cwd: &str) -> Result<(Option<String>, Option<String>), Unread> {
    let (environ, cmdline) = (read_regular(&at.join("environ"))?, read_regular(&at.join("cmdline"))?);
    let env: HashMap<String, String> = environ.split(|&b| b == 0).filter_map(|item| {
        let i = item.iter().position(|&b| b == b'=')?;
        Some((String::from_utf8_lossy(&item[..i]).into_owned(), String::from_utf8_lossy(&item[i + 1..]).into_owned()))
    }).collect();
    let argv: Vec<String> = cmdline.split(|&b| b == 0).skip(1).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
    let (mut named, mut worktree, mut words) = (env.get("GIT_DIR").cloned(), env.contains_key("GIT_WORK_TREE"), argv.iter());
    while let Some(word) = words.next() {
        if !word.starts_with('-') { break; } // the subcommand: what follows is its own
        worktree = worktree || word.starts_with("--work-tree");
        if let Some(value) = word.strip_prefix("--git-dir=") { named = Some(value.to_string()); }
        else if GIT_VALUED.contains(&word.as_str()) {
            let value = words.next().cloned().unwrap_or_default();
            if word == "--git-dir" { named = Some(value); }
        }
    }
    let deleted = cwd.ends_with(" (deleted)");
    let named = named.filter(|n| !n.is_empty());
    if named.as_deref().is_some_and(|n| !n.starts_with('/')) && (worktree || deleted) {
        return Err(Unread::Other("it names a relative git dir its cwd no longer resolves".into(), false));
    }
    let gitdir = match named { Some(n) => Some(gitfile(&join(cwd, &n))?), None if deleted => None, None => discovered(cwd)? };
    let index = match env.get("GIT_INDEX_FILE").filter(|i| !i.is_empty()) {
        Some(i) => Some(rp(&join(cwd, i))),
        None => gitdir.as_ref().map(|g| join(g, "index")),
    };
    Ok((gitdir, index))
}

/// `_gitfile(path)`: itself when a directory, else the target of its `gitdir:` line, read relative to the file.
fn gitfile(path: &str) -> Result<String, Unread> {
    if Path::new(path).is_dir() { return Ok(rp(path)); }
    let body = text(Path::new(path))?;
    let target = body.lines().next().unwrap_or("").trim().strip_prefix("gitdir: ")
        .ok_or_else(|| Unread::Other(format!("{path} is no gitfile"), false))?;
    Ok(rp(&join(&dirname(path), target)))
}

/// `_discovered(at)`: the git dir git discovers from `at`, None outside any repository.
fn discovered(cwd: &str) -> Result<Option<String>, Unread> {
    let mut at = cwd.to_string();
    loop {
        let dotgit = join(&at, ".git");
        if fs::symlink_metadata(&dotgit).is_ok() { return gitfile(&dotgit).map(Some); }
        if Path::new(&join(&at, "HEAD")).is_file()
            && (Path::new(&join(&at, "commondir")).is_file() || Path::new(&join(&at, "objects")).is_dir())
        { return Ok(Some(rp(&at))); }
        let up = dirname(&at);
        if up == at { return Ok(None); }
        at = up;
    }
}

/// `_may_hold(path, common, gitdir, index)`: may a git on `gitdir` with index `index` take the lock at `path`? An index
/// lock belongs to one tree; every other lock under `common` may be taken by any git of the repository.
fn may_hold(path: &str, common: &str, gitdir: Option<&str>, index: Option<&str>) -> bool {
    if index.is_some_and(|i| format!("{i}.lock") == path) { return true; }
    let Some(gitdir) = gitdir else { return false };
    let own = dirname(path);
    if basename(path) == "index.lock" && (own == common || dirname(&own) == join(common, "worktrees")) { return gitdir == own; }
    gitdir == common || gitdir.starts_with(&format!("{common}/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_paths_and_the_index_lock_rule() {
        assert_eq!(dirname("/a/b/"), "/a/b");
        assert_eq!(dirname("/a"), "/");
        assert_eq!(dirname("/"), "/");
        assert_eq!(join("/a", "/b"), "/b");
        let c = "/r/.git";
        assert!(may_hold("/r/.git/index.lock", c, Some("/r/.git"), None));
        assert!(!may_hold("/r/.git/index.lock", c, Some("/r/.git/worktrees/w"), None), "a sibling tree has its own index");
        assert!(may_hold("/r/.git/worktrees/w/index.lock", c, Some("/r/.git/worktrees/w"), None));
        assert!(may_hold("/r/.git/refs/heads/main.lock", c, Some("/r/.git/worktrees/w"), None));
        assert!(may_hold("/r/.git/index.lock", c, None, Some("/r/.git/index")));
        assert!(!may_hold("/r/.git/HEAD.lock", c, Some("/other/.git"), None));
    }

    #[test]
    fn lock_held_fails_closed_on_non_notfound_stat_error() {
        let root = std::env::temp_dir().join(format!("fleet-fw-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let file = root.join("regular");
        fs::write(&file, "x").unwrap();
        let bad = file.join("index.lock");
        let why = lock_held(Path::new("/proc"), &bad.to_string_lossy(), "/r/.git");
        assert!(!why.is_empty(), "ENOTDIR on lock stat must fail closed, not return unheld");
        let missing = root.join("missing.lock");
        assert!(lock_held(Path::new("/proc"), &missing.to_string_lossy(), "/r/.git").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mounted_devices_rejects_traversal_device_names() {
        let root = std::env::temp_dir().join(format!("fleet-fw-mounts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("proc/self")).unwrap();
        fs::create_dir_all(root.join("block")).unwrap();
        fs::write(root.join("proc/self/mounts"), "/dev/.. / ext4 rw 0 0\n").unwrap();
        assert!(mounted_devices(&root.join("proc"), &root.join("block")).is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
