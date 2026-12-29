//! The move is a person's command, `fleet shared-ff --apply --unlock` (duty 1, `fleetd-front/src/sharedff.rs`): the rule below
//! finds every git at work here that this box's process table shows. A writer that is no git and holds no handle, one in
//! another pid namespace's mount of the checkout or on another machine, and one that starts between the last look and the
//! rename it cannot. Duty 1's timer and `fleet doctor` read the same rule dry and name that command.
//!
//! `lock_holder` asks `/proc` whether any process holds the lock open, by inode, since a sandbox may mount the checkout under
//! another path. An open handle is not the whole proof: `git commit -a` writes the lock, closes it, and keeps it on disk while
//! its editor or a `pre-commit` hook runs, then renames it over the index. Moved in that window, the commit lands and the old
//! index stays, so the next commit undoes it. So a git process at work on this git folder holds it too.
//!
//! Non-dumpable processes (e.g. `(sd-pam)`, `ssh-agent`, sandboxed renderers) have their
//! `/proc/<pid>/fd` directory owned by another uid (root) so `read_dir` fails with `EACCES`.
//! Processes with elevated capabilities (e.g. `systemd --user` with `CAP_WAKE_ALARM`) allow listing
//! `/proc/<pid>/fd` while denying `stat`/`readlink` on individual fds. Git never drops dumpability,
//! never holds elevated capabilities, and opens its lock `O_CLOEXEC`, so those cannot hold a git `index.lock`.

use fleetd_infra::fs::read_no_follow;
use fleetd_infra::peer::effective_uid;
use fleetd_infra::time::UtcTimestamp;
use fleetd_seats::census::{is_pid_gone, read_stat};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds an unheld `.git/index.lock` must age before shared-ff names it dead.
pub const DEFAULT_STALE_LOCK_S: u64 = 300;
pub const ASIDE_DIR: &str = "fleet-stale-locks";
pub const RECORD_NAME: &str = "fleet-shared-ff.UNKNOWN.json";

/// Git state markers or sibling locks that indicate an operation is in flight in `.git/`. Not AUTO_MERGE: git leaves it behind
/// when the merge is over, and a merge still open has its MERGE_HEAD.
const IN_FLIGHT_MARKERS: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
    "sequencer",
    "gc.pid",
    "HEAD.lock",
    "packed-refs.lock",
    "shallow.lock",
    "config.lock",
];

/// Folders walked up from a process's own; the walk ends at its root long before.
const MAX_DIR_DEPTH: usize = 128;
/// The kernel caps argv plus environ at 6 MiB; a longer read is no proc file.
const PROC_READ_MAX_BYTES: u64 = 8 << 20;
/// A `.git` file or a worktree's `gitdir` holds one path.
const POINTER_MAX_BYTES: u64 = 64 << 10;

fn file_id(md: &fs::Metadata) -> (u64, u64) {
    (md.dev(), md.ino())
}

/// Resolve the checkout root for `gitdir`: for a linked worktree (`<main>/.git/worktrees/<name>`),
/// read `<gitdir>/gitdir` to find `<wt>/.git` and take its parent; otherwise take `gitdir.parent()`.
fn checkout_root_for_gitdir(gitdir: &Path) -> Option<PathBuf> {
    let pointer = gitdir.join("gitdir");
    match read_no_follow(&pointer, POINTER_MAX_BYTES, false) {
        Ok((bytes, _)) => {
            let text = String::from_utf8_lossy(&bytes);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let dotgit = Path::new(trimmed);
            let abs = if dotgit.is_absolute() {
                dotgit.to_path_buf()
            } else {
                gitdir.join(dotgit)
            };
            let parent = abs.parent()?;
            Some(fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => gitdir.parent().map(Path::to_path_buf),
        Err(_) => None,
    }
}

/// Check whether directory `link_path` (e.g. `/proc/<pid>/cwd`, resolving to `link_target`) lies inside
/// `root` or `gitdir` by path prefix or by walking ancestor `(dev, ino)` across bind mounts.
fn dir_inside_targets(
    link_path: &Path,
    link_target: &Path,
    root: &Path,
    root_id: (u64, u64),
    gitdir: &Path,
    gitdir_id: (u64, u64),
) -> io::Result<bool> {
    if link_target.starts_with(root) || link_target.starts_with(gitdir) {
        return Ok(true);
    }
    let mut probe = link_path.to_path_buf();
    let mut prev: Option<(u64, u64)> = None;
    for _ in 0..MAX_DIR_DEPTH {
        // A folder removed under its process still answers here, and so does what was above it.
        let cur = file_id(&fs::metadata(&probe)?);
        if cur == root_id || cur == gitdir_id {
            return Ok(true);
        }
        if prev == Some(cur) {
            break;
        }
        prev = Some(cur);
        probe.push("..");
    }
    Ok(false)
}

/// Whether `named` is still the folder `held` stands for; one that no longer resolves is not.
fn same_folder(held: &Path, named: &Path) -> io::Result<bool> {
    let held = file_id(&fs::metadata(held)?);
    Ok(fs::metadata(named).is_ok_and(|md| file_id(&md) == held))
}

/// Whether the git process under `dir` (its `/proc/<pid>`) works on the git folder `gitdir` from wherever it stands: the one
/// its environment or its words name, else the one git would find from its folder. By inode, through the process's own root,
/// since a sandbox may mount the checkout under another path. Err: a name that does not resolve, so nothing is ruled out.
fn works_on<'a>(dir: &Path, environ: &'a [u8], cmdline: &'a [u8], gitdir: &Path) -> io::Result<bool> {
    let top = fs::metadata(gitdir)?;
    let same = |path: &Path| fs::metadata(path).map(|at| file_id(&at) == file_id(&top));
    let at = |name: &Path| match name.strip_prefix("/") {
        Ok(absolute) => dir.join("root").join(absolute),
        Err(_) => dir.join("cwd").join(name),
    };
    let words: Vec<&'a [u8]> = cmdline.split(|b| *b == 0).collect();
    let path = |raw: &'a [u8]| Path::new(OsStr::from_bytes(raw));
    let in_env = |key: &str| -> Vec<&'a Path> {
        environ.split(|b| *b == 0).filter_map(|kv| kv.strip_prefix(key.as_bytes())?.strip_prefix(b"=")).map(path).collect()
    };
    let in_words = |flag: &str| -> Vec<&'a Path> {
        let joined = words.iter().filter_map(|w| w.strip_prefix(flag.as_bytes())?.strip_prefix(b"="));
        joined.chain(words.windows(2).filter(|pair| pair[0] == flag.as_bytes()).map(|pair| pair[1])).map(path).collect()
    };
    // git moves to the work tree it is given, so a relative name may have meant another folder than it does from here.
    let trees = [in_env("GIT_WORK_TREE"), in_words("--work-tree")].concat();
    let moved = !trees.is_empty();
    let dirs = [in_env("GIT_DIR"), in_words("--git-dir")].concat();
    for name in &dirs {
        let there = at(name);
        if !fs::metadata(&there)?.is_dir() || same(&there)? || (moved && name.is_relative()) {
            return Ok(true);
        }
    }
    for name in in_env("GIT_INDEX_FILE") {
        if (moved && name.is_relative()) || same(at(name).parent().unwrap_or(dir))? {
            return Ok(true);
        }
    }
    if !dirs.is_empty() {
        return Ok(false);
    }
    // Given a work tree and no git folder, git finds one from where it starts and may then move to that work tree's top
    // (setup.c: setup_explicit_git_dir, setup_work_tree), even from outside it. Inside one named, nothing says where it
    // started; outside every one, it has not moved and its folder says as much as any other git's.
    let cwd = dir.join("cwd");
    let stands = fs::read_link(&cwd)?;
    // Its folder was removed, and another may stand under that name: it may have been the work tree git moved to.
    if moved && !same_folder(&cwd, &at(&stands))? {
        return Ok(true);
    }
    for tree in trees {
        if tree.is_relative() {
            return Ok(true);
        }
        let id = file_id(&fs::metadata(at(tree))?);
        if dir_inside_targets(&cwd, &stands, tree, id, tree, id)? {
            return Ok(true);
        }
    }
    for folder in stands.ancestors() {
        let dot = at(&folder.join(".git"));
        match fs::metadata(&dot) {
            Ok(md) if md.is_dir() => return same(&dot),
            // A linked worktree's .git is a file naming its own folder; another file may name this one.
            Ok(_) => {
                let (raw, _) = read_no_follow(&dot, POINTER_MAX_BYTES, false)?;
                let text = String::from_utf8_lossy(&raw).into_owned();
                return same(&at(&folder.join(text.trim().trim_start_matches("gitdir:").trim())));
            }
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(e) => return Err(e),
        }
    }
    // No git finds its folder from here. One given a work tree stands here because it moved: that tree was renamed since, or
    // the link that named it points elsewhere now.
    Ok(moved)
}

/// True when `/proc/<pid>/status` shows non-zero `CapPrm` (elevated capabilities, e.g. `systemd --user`
/// holding `CAP_WAKE_ALARM`, which causes `ptrace_may_access` to return `EACCES` on `/proc/<pid>/fd/N`
/// even for same-uid processes). `Ok(false)` when they are zero or the file names none.
fn has_elevated_caps(pid_dir: &Path) -> io::Result<bool> {
    let (raw, _) = read_no_follow(&pid_dir.join("status"), PROC_READ_MAX_BYTES, false)?;
    let text = String::from_utf8_lossy(&raw);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("CapPrm:") {
            if let Ok(caps) = u64::from_str_radix(rest.trim(), 16) {
                return Ok(caps != 0);
            }
        }
    }
    Ok(false)
}

/// Why process `pid` may be the git that owns `lock` with no handle on it, else `None`: a git process of the lock's owner,
/// its working folder in the checkout or its git folder this one ([`works_on`]; `-C` needs no reading, git has moved there).
/// What does not read is a holder. When it started is not asked: the clock it is told by may have been set since, and a lock
/// left standing costs only a wait.
fn git_at_work(lock: &Path, lock_md: &fs::Metadata, proc: &Path, pid: &str) -> Option<String> {
    let dir = proc.join(pid);
    let unread = |what: &str, e: &dyn std::fmt::Display| {
        Some(format!("pid {pid} runs as the lock's owner and its {what} does not read: {e}"))
    };
    match fs::metadata(&dir) {
        Ok(md) if md.uid() == lock_md.uid() => {}
        Err(e) if !is_pid_gone(&e) => return unread("owner", &e),
        _ => return None,
    }
    // fail-open-allow: a process that ended owns no lock; any other unread stat is carried out as a holder
    let stat = match fs::read(dir.join("stat")) {
        Ok(raw) => match read_stat(&raw) {
            Some(Some(stat)) => stat,
            Some(None) => return None,
            None => return unread("stat", &"not a stat line"),
        },
        Err(e) if is_pid_gone(&e) => return None,
        Err(e) => return unread("stat", &e),
    };
    if !stat.comm.starts_with("git") {
        return None;
    }
    let at_work = || Some(format!("pid {pid} ({}) is at work in this checkout", stat.comm));
    let Some(gitdir) = lock.parent() else {
        return unread("checkout", &"the lock has no parent");
    };
    let Some(root) = checkout_root_for_gitdir(gitdir) else {
        return unread("checkout", &"the lock is in none");
    };
    let top_md = match fs::metadata(&root) {
        Ok(md) => md,
        Err(e) => return unread("checkout", &e),
    };
    let gitdir_md = match fs::metadata(gitdir) {
        Ok(md) => md,
        Err(e) => return unread("git dir", &e),
    };
    let cwd = dir.join("cwd");
    let cwd_target = match fs::read_link(&cwd) {
        Ok(to) => to,
        Err(e) if is_pid_gone(&e) => return None,
        Err(e) => return unread("working folder", &e),
    };
    match dir_inside_targets(
        &cwd,
        &cwd_target,
        &root,
        file_id(&top_md),
        gitdir,
        file_id(&gitdir_md),
    ) {
        Ok(true) => return at_work(),
        Ok(false) => {}
        Err(e) if is_pid_gone(&e) => return None,
        Err(e) => return unread("working folder", &e),
    }

    let read = |name: &str| read_no_follow(&dir.join(name), PROC_READ_MAX_BYTES, false).map(|(raw, _)| raw);
    let read_proc_env_or_cmd = |name: &str| -> Result<Vec<u8>, Option<String>> {
        match read(name) {
            Ok(raw) => Ok(raw),
            Err(e) if is_pid_gone(&e) => Err(None),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                // An ending process has given its memory back, so its `environ` is root's (`uid != lock_md.uid()`), or it
                // turned into a zombie since the `stat` above. A live git that is non-dumpable or holds capabilities (an ambient one
                // is inherited) never gets here: the kernel denied its `cwd` above, and that is a holder.
                match fs::metadata(dir.join(name)) {
                    Ok(md) if md.uid() != lock_md.uid() => return Err(None),
                    Err(me) if is_pid_gone(&me) => return Err(None),
                    _ => {}
                }
                const ESRCH: i32 = 3;
                // fail-open-allow: a process that ended owns no lock; any other unread stat is carried out as a holder
                match read("stat") {
                    Ok(raw) if matches!(read_stat(&raw), Some(None)) => return Err(None),
                    Err(se) if se.raw_os_error() == Some(ESRCH) || fs::metadata(&dir).is_err_and(|de| is_pid_gone(&de)) => {
                        return Err(None);
                    }
                    _ => {}
                }
                Err(unread("environment", &e))
            }
            Err(e) => Err(unread("environment", &e)),
        }
    };
    let (environ, cmdline) = match read_proc_env_or_cmd("environ").and_then(|environ| Ok((environ, read_proc_env_or_cmd("cmdline")?))) {
        Ok(both) => both,
        Err(why) => return why,
    };
    match works_on(&dir, &environ, &cmdline, gitdir) {
        Ok(true) => at_work(),
        Ok(false) => None,
        Err(e) => unread("git folder", &e),
    }
}

/// Bounded backoff steps a process that is ending gets to clear `/proc` under heavy CPU load (750 ms total). One 50
/// ms shot was too short when 300+ parallel tests ran on a busy node.
const ENDING_STEPS: &[Duration] = &[
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
];

/// `ask`'s answer, re-checked across `steps` when it names a holder, stopping as soon as it clears. A process on
/// its way out still stands in `/proc` and denies its environment and handles, as one that must not be read does.
fn settled(
    ask: impl Fn() -> Option<String>,
    steps: &[Duration],
    mut pause: impl FnMut(Duration),
) -> Option<String> {
    let mut last = ask()?;
    for &wait in steps {
        pause(wait);
        last = ask()?;
    }
    Some(last)
}

enum FdHold {
    Open(String),
    Unread(String),
}

impl FdHold {
    fn into_string(self) -> String {
        match self {
            Self::Open(s) | Self::Unread(s) => s,
        }
    }
}

/// Why process `pid` may hold the file `lock_id` of `uid` open, else `None`.
fn holds_open(lock_id: (u64, u64), uid: u32, proc: &Path, pid: &str) -> Option<FdHold> {
    let pid_dir = proc.join(pid);
    let fds = pid_dir.join("fd");
    let rd = match fs::read_dir(&fds) {
        Ok(rd) => rd,
        Err(e) if is_pid_gone(&e) => return None,
        Err(_) => {
            let pid_md = match fs::metadata(&pid_dir) {
                Ok(md) => md,
                Err(e) if is_pid_gone(&e) => return None,
                Err(e) => return Some(FdHold::Unread(format!("pid {pid} cannot be inspected: {e}"))),
            };
            let fd_md = match fs::metadata(&fds) {
                Ok(md) => md,
                Err(e) if is_pid_gone(&e) => return None,
                Err(e) => return Some(FdHold::Unread(format!("pid {pid}'s fds cannot be inspected: {e}"))),
            };
            if pid_md.uid() == uid && fd_md.uid() == uid {
                return Some(FdHold::Unread(format!(
                    "pid {pid} runs as the lock's owner and its fds cannot be read"
                )));
            }
            return None;
        }
    };
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(e) if is_pid_gone(&e) => break,
            Err(e) => return Some(FdHold::Unread(format!("pid {pid}'s fds could not be listed: {e}"))),
        };
        let fd_path = entry.path();
        match fs::metadata(&fd_path) {
            Ok(md) if file_id(&md) == lock_id => {
                return Some(FdHold::Open(format!("pid {pid} holds it open")));
            }
            Ok(_) => {}
            Err(e) if is_pid_gone(&e) => continue,
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                match has_elevated_caps(&pid_dir) {
                    Ok(true) => break,
                    Err(se) if is_pid_gone(&se) => break,
                    _ => {
                        return Some(FdHold::Unread(format!(
                            "pid {pid}'s fd {} could not be read: {e}",
                            fd_path.display()
                        )));
                    }
                }
            }
            Err(e) => {
                return Some(FdHold::Unread(format!(
                    "pid {pid}'s fd {} could not be read: {e}",
                    fd_path.display()
                )));
            }
        }
    }
    None
}

fn read_lock_and_pids(path: &Path, proc: &Path) -> Result<(fs::Metadata, PathBuf, Vec<String>), String> {
    let lock_md = fs::symlink_metadata(path).map_err(|e| format!("the lock could not be read: {e}"))?;
    if lock_md.file_type().is_symlink() {
        return Err("the lock path is a symlink".to_string());
    }
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let entries = fs::read_dir(proc).map_err(|e| format!("the process table could not be read: {e}"))?;
    let mut pids: Vec<String> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) if is_pid_gone(&e) => continue,
            Err(e) => return Err(format!("the process table could not be read: {e}")),
        };
        if let Ok(name) = entry.file_name().into_string() {
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
                pids.push(name);
            }
        }
    }
    pids.sort();
    Ok((lock_md, real, pids))
}

/// Why a git process of this checkout's owner may be at work on it, else `None`: the process table's own proof
/// ([`git_at_work`]), which needs no file at all. An unreadable `/proc` entry of that owner is a worker, since what does
/// not read may be the git that is writing here. `proc` is the process table (`/proc`).
///
/// Unlike [`lock_holder`], nothing has to stand for a holder to be blamed: a lone left-over `MERGE_HEAD` and a clean
/// index still stop [`fleetd_front`]'s `shared-ff --restore` from leaving it, and a git that has not created
/// `index.lock` yet is a git that may. A process of another uid, or one whose owner folder is gone, is not this one's.
pub fn git_process_at_work(gitdir: &Path, proc: &Path) -> Option<String> {
    let owner = match fs::metadata(gitdir) {
        Ok(md) => md,
        Err(e) => return Some(format!("the git dir does not read, so nothing rules a git out: {e}")),
    };
    let entries = match fs::read_dir(proc) {
        Ok(rd) => rd,
        Err(e) => return Some(format!("the process table could not be read: {e}")),
    };
    let mut pids: Vec<String> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) if is_pid_gone(&e) => continue,
            Err(e) => return Some(format!("the process table could not be read: {e}")),
        };
        if let Ok(name) = entry.file_name().into_string() {
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
                pids.push(name);
            }
        }
    }
    pids.sort();
    let stand = gitdir.join("index.lock");
    pids.into_iter().find_map(|pid| {
        settled(
            || git_at_work(&stand, &owner, proc, &pid),
            ENDING_STEPS,
            std::thread::sleep,
        )
    })
}

/// Why a process may own the git lock at `path`, else `None`: it holds the file open (matched by `(dev, ino)`
/// across mount namespaces and hard links), or it is a git command at work on the checkout ([`git_at_work`]).
///
/// A lock's writer creates it, so it runs as the file's owner:
/// - Any unreadable `/proc` entry, unreadable `pid`/`fd` metadata, or unreadable same-uid unprivileged `fd`
///   fails closed, keeping the lock where it is.
/// - A process of another uid, a non-dumpable process whose `/proc/<pid>/fd` dir the kernel handed to root,
///   or an elevated-capability service (e.g. `systemd --user`) cannot hold a stock git `index.lock` and is skipped.
pub fn lock_holder(path: &Path, proc: &Path) -> Option<String> {
    let (lock_md, real, pids) = match read_lock_and_pids(path, proc) {
        Ok(parts) => parts,
        Err(why) => return Some(why),
    };
    let lock_id = file_id(&lock_md);
    let uid = lock_md.uid();

    pids.into_iter().find_map(|pid| {
        settled(
            || git_at_work(&real, &lock_md, proc, &pid).or_else(|| holds_open(lock_id, uid, proc, &pid).map(FdHold::into_string)),
            ENDING_STEPS,
            std::thread::sleep,
        )
    })
}

/// Why a process holds the non-git file at `path` open, else `None`: matched by `(dev, ino)` across `/proc/<pid>/fd`
/// without `git_at_work` (a non-git lock's parent directory is not a `.git` dir, so an unrelated `git` under the
/// grandparent directory would otherwise be blamed). Prefers a confirmed open-fd holder over an unreadable-fd fallback.
pub fn open_file_holder(path: &Path, proc: &Path) -> Option<String> {
    let (lock_md, _real, pids) = match read_lock_and_pids(path, proc) {
        Ok(parts) => parts,
        Err(why) => return Some(why),
    };
    let lock_id = file_id(&lock_md);
    let uid = lock_md.uid();

    let mut fallback: Option<String> = None;
    for pid in pids {
        match holds_open(lock_id, uid, proc, &pid) {
            Some(FdHold::Open(msg)) => return Some(msg),
            Some(FdHold::Unread(mut msg)) if fallback.is_none() => {
                let mut cleared = false;
                for &wait in ENDING_STEPS {
                    std::thread::sleep(wait);
                    match holds_open(lock_id, uid, proc, &pid) {
                        Some(FdHold::Open(open)) => return Some(open),
                        Some(FdHold::Unread(again)) => msg = again,
                        None => {
                            cleared = true;
                            break;
                        }
                    }
                }
                if !cleared {
                    fallback = Some(msg);
                }
            }
            Some(FdHold::Unread(_)) | None => {}
        }
    }
    fallback
}

fn utc_stamp(now_s: f64) -> String {
    UtcTimestamp::from_unix_parts(now_s.floor() as i64, 0)
        .map(|ts| {
            let s = ts.format_utc_seconds(); // YYYY-MM-DDTHH:MM:SSZ
            s.replace(['-', ':'], "")
        })
        .unwrap_or_else(|| "19700101T000000Z".to_string())
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// What one look at a checkout's `index.lock` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// Under the recovery age: an ordinary git write may own it.
    Young,
    /// Past the age, or not provably a dead lock of this checkout, and left where it is.
    Kept,
    /// Dead by the rule, and not moved because the look was dry.
    Stale,
    /// Moved aside.
    Moved,
}

/// own-stamp: the lock heal compares the lock file's own metadata to its age
/// Inspect and optionally move a stale unheld `.git/index.lock` aside into `.git/fleet-stale-locks/`.
///
/// Returns `None` when no `index.lock` exists, or what was found and its evidence. Never treats an
/// unknown holder as absent.
pub fn heal_stale_lock(
    root: &Path,
    max_age_s: f64,
    now_s: f64,
    proc: &Path,
    apply: bool,
) -> Option<(Lock, String)> {
    let gitdir = root.join(".git");
    let path = gitdir.join("index.lock");
    let said = |lock: Lock, why: &str| Some((lock, format!("kept {}'s index.lock: {why}", root.display())));
    let kept = |why: &str| said(Lock::Kept, why);

    let st = match fs::symlink_metadata(&path) {
        Ok(md) => md,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return None;
        }
        Err(e) => return kept(&format!("could not read it: {e}")),
    };
    if !st.file_type().is_file() {
        return kept("not a regular file");
    }
    if st.nlink() != 1 {
        return kept("index.lock has multiple links");
    }
    let my_uid = effective_uid();
    if st.uid() != my_uid {
        return kept(&format!("index.lock belongs to uid {}, not {my_uid}", st.uid()));
    }
    let mtime_s = st.mtime() as f64 + (st.mtime_nsec() as f64 / 1e9);
    let age = now_s - mtime_s;
    if age < max_age_s {
        return said(Lock::Young, &format!("younger than the {} s recovery threshold", max_age_s as i64));
    }
    let gitdir_md = match fs::symlink_metadata(&gitdir) {
        Ok(md) if md.file_type().is_dir() => md,
        _ => return kept("not the checkout's physical .git directory"),
    };
    let _ = gitdir_md;
    if fs::canonicalize(&gitdir).ok().as_deref() != Some(gitdir.as_path())
        || !gitdir.join("HEAD").is_file()
    {
        return kept("not the checkout's physical .git directory");
    }
    if fs::symlink_metadata(gitdir.join(RECORD_NAME)).is_ok() {
        return kept("a previous shared-ff pass left an in-flight record");
    }
    for marker in IN_FLIGHT_MARKERS {
        if fs::symlink_metadata(gitdir.join(marker)).is_ok() {
            return kept(&format!("a git operation is in flight ({marker})"));
        }
    }
    if let Some(why) = lock_holder(&path, proc) {
        return kept(&why);
    }
    if !apply {
        return Some((
            Lock::Stale,
            format!(
                "would move {}'s index.lock aside: {} min old, {} bytes, no process held it open",
                root.display(),
                (age / 60.0).floor() as i64,
                st.len()
            ),
        ));
    }

    let aside = gitdir.join(ASIDE_DIR);
    if let Err(e) = fs::create_dir_all(&aside) {
        return kept(&format!("could not move it aside: {e}"));
    }
    match fs::symlink_metadata(&aside) {
        Ok(md) if md.file_type().is_dir() => {}
        _ => return kept("quarantine is not a physical directory"),
    }
    let stamp = utc_stamp(now_s);
    let dest = aside.join(format!("index.lock.{stamp}.{}", unix_nanos()));
    let fresh = match fs::symlink_metadata(&path) {
        Ok(md) => md,
        Err(e) => return kept(&format!("could not move it aside: {e}")),
    };
    if (fresh.dev(), fresh.ino(), fresh.ctime(), fresh.ctime_nsec())
        != (st.dev(), st.ino(), st.ctime(), st.ctime_nsec())
    {
        return kept("the lock changed during the holder check");
    }
    if let Err(e) = fs::rename(&path, &dest) {
        return kept(&format!("could not move it aside: {e}"));
    }
    Some((
        Lock::Moved,
        format!(
            "moved {}'s index.lock aside: {} min old, {} bytes, no process held it open; kept at {}",
            root.display(),
            (age / 60.0).floor() as i64,
            st.len(),
            dest.display()
        ),
    ))
}

