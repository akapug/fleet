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

use fleetd_bones::clock::Spent;
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::peer::effective_uid;
use fleetd_infra::time::UtcTimestamp;
use fleetd_seats::census::{is_pid_gone, read_stat};
use std::collections::BTreeMap;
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
/// Git state markers that say an operation is in flight in `.git/`, whatever lock is being judged.
const OPERATION_MARKERS: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
    "sequencer",
    "gc.pid",
];

/// The locks beside an `index.lock` that say the same. `packed-refs.lock` is among them for an index lock, and is itself a
/// ref lock judged by [`RefLockWatch::look`], which therefore reads the operation markers only.
const IN_FLIGHT_MARKERS: &[&str] = &[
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
/// one of `tops` by path prefix or by walking ancestor `(dev, ino)` across bind mounts.
fn dir_inside_targets(link_path: &Path, link_target: &Path, tops: &[(PathBuf, (u64, u64))]) -> io::Result<bool> {
    if tops.iter().any(|(top, _)| link_target.starts_with(top)) {
        return Ok(true);
    }
    let mut probe = link_path.to_path_buf();
    let mut prev: Option<(u64, u64)> = None;
    for _ in 0..MAX_DIR_DEPTH {
        // A folder removed under its process still answers here, and so does what was above it.
        let cur = file_id(&fs::metadata(&probe)?);
        if tops.iter().any(|(_, id)| cur == *id) {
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

/// What a git's own words say: `.0` it names its git folder before its command, so where it stands says nothing of whose
/// refs and index it writes; `.1` its command only reads objects. fleetd stands in the Fleet checkout and keeps such gits
/// for hours. Words that do not read say neither.
fn git_words(dir: &Path) -> (bool, bool) {
    let Ok((raw, _)) = read_no_follow(&dir.join("cmdline"), PROC_READ_MAX_BYTES, false) else { return (false, false) };
    let mut words = raw.split(|b| *b == 0).skip(1);
    let mut names = false;
    while let Some(word) = words.next() {
        names |= word == b"--git-dir" || word.starts_with(b"--git-dir=");
        match word {
            b"-c" | b"-C" | b"--git-dir" | b"--work-tree" | b"--namespace" | b"--attr-source" | b"--config-env" => {
                words.next();
            }
            _ if word.starts_with(b"-") => {}
            command => return (names, command == b"cat-file"),
        }
    }
    (names, false)
}

/// Whether the git process under `dir` (its `/proc/<pid>`) works on one of the git folders `tops` from wherever it stands: the one
/// its environment or its words name, else the one git would find from its folder. By inode, through the process's own root,
/// since a sandbox may mount the checkout under another path. Err: a name that does not resolve, so nothing is ruled out.
fn works_on<'a>(dir: &Path, environ: &'a [u8], cmdline: &'a [u8], tops: &[(u64, u64)]) -> io::Result<bool> {
    let same = |path: &Path| fs::metadata(path).map(|at| tops.contains(&file_id(&at)));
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
        if dir_inside_targets(&cwd, &stands, &[(tree.to_path_buf(), id)])? {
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

/// What `pid`'s own `/proc` says of the holder test: whether it is a git of the lock's owner, its words, and the tick it
/// started at (`/proc/<pid>/stat` field 22), which tells one life of a pid from the next that took its number.
/// `Ok(None)`: not a git of this owner, one that only reads ([`git_words`]), or gone. `Err(why)`: what does not read, so nothing is ruled out.
fn git_worker(dir: &Path, owner_uid: u32, pid: &str) -> Result<Option<(String, u64)>, String> {
    let unread = |what: &str, e: &dyn std::fmt::Display| format!("pid {pid} runs as the lock's owner and its {what} does not read: {e}");
    match fs::metadata(dir) {
        Ok(md) if md.uid() == owner_uid => {}
        Err(e) if !is_pid_gone(&e) => return Err(unread("owner", &e)),
        _ => return Ok(None),
    }
    // fail-open-allow: a process that ended owns no lock; any other unread stat is carried out as a holder
    let stat = match fs::read(dir.join("stat")) {
        Ok(raw) => match read_stat(&raw) {
            Some(Some(stat)) => stat,
            Some(None) => return Ok(None),
            None => return Err(unread("stat", &"not a stat line")),
        },
        Err(e) if is_pid_gone(&e) => return Ok(None),
        Err(e) => return Err(unread("stat", &e)),
    };
    if !stat.comm.starts_with("git") || git_words(dir).1 {
        return Ok(None);
    }
    Ok(Some((stat.comm, stat.starttime)))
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
    let (comm, _) = match git_worker(dir.as_path(), lock_md.uid(), pid) {
        Err(why) => return Some(why),
        Ok(None) => return None,
        Ok(Some(found)) => found,
    };
    let at_work = || Some(format!("pid {pid} ({comm}) is at work in this checkout"));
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
    let tops = [(root, file_id(&top_md)), (gitdir.to_path_buf(), file_id(&gitdir_md))];
    match dir_inside_targets(&cwd, &cwd_target, &tops) {
        Ok(true) if !git_words(&dir).0 => return at_work(),
        Ok(_) => {}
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
    match works_on(&dir, &environ, &cmdline, &[file_id(&gitdir_md)]) {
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

/// Every pid the process table shows, sorted: the names that are all digits.
fn pid_names(proc: &Path) -> Result<Vec<String>, String> {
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
    Ok(pids)
}

fn read_lock_and_pids(path: &Path, proc: &Path) -> Result<(fs::Metadata, PathBuf, Vec<String>), String> {
    let lock_md = fs::symlink_metadata(path).map_err(|e| format!("the lock could not be read: {e}"))?;
    if lock_md.file_type().is_symlink() {
        return Err("the lock path is a symlink".to_string());
    }
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok((lock_md, real, pid_names(proc)?))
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
    let pids = match pid_names(proc) {
        Ok(pids) => pids,
        Err(why) => return Some(why),
    };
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
    for marker in OPERATION_MARKERS.iter().chain(IN_FLIGHT_MARKERS) {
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


// A ref lock is written by a git that creates it, CLOSES it, and renames it later, so "no process has it open" proves
// nothing here, and "no git at work in this checkout" never comes true in a busy shared folder: linked worktrees share
// these refs, so some git is always here. So a ref lock is judged by TWO LOOKS instead:
//
//   1. When it is first seen (key: path, inode, ctime) remember the gits at work on this repository then, each by its pid
//      and the tick it started at. A git that starts later cannot be its holder.
//   2. At a later look, [`REF_LOCK_MIN_AGE_S`] on: the same lock (same key) still stands and every remembered git has
//      ended (its pid gone, or another start tick) -> dead: rename it into `.git/fleet-stale-locks/` (never delete) and
//      say it once with its age. One remembered git alive -> it stays. Anything of `/proc` that does not read counts as
//      alive. The memory lives in the pass, so after a restart it begins anew.
//
// [`git_at_work`] looks at the main checkout only and is left as it is for `index.lock`; a ref lock is judged against the
// COMMON folder, so a git of a linked worktree ([`worktree_gitdirs`]) counts too.
// ---------------------------------------------------------------------------

/// Seconds a ref lock must have stood since it was first seen before the second look judges it dead.
pub const REF_LOCK_MIN_AGE_S: f64 = 60.0;
pub const REF_LOCK_BEAT_S: u64 = 90;
/// The depth of the walk under `refs/`: git's own refs are three deep at most (`refs/remotes/origin/main`).
const REF_WALK_DEPTH: usize = 16;

/// What stands for one ref lock: its path and the inode and ctime that say it is the same file, not another that took its
/// name while this one was moved.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RefLockKey {
    pub path: PathBuf,
    pub ino: u64,
    pub ctime: i64,
    pub ctime_nsec: u32,
}

impl RefLockKey {
    fn of(path: &Path, md: &fs::Metadata) -> Self {
        Self { path: path.to_path_buf(), ino: md.ino(), ctime: md.ctime(), ctime_nsec: md.ctime_nsec() as u32 }
    }

    fn same_file(&self, md: &fs::Metadata) -> bool {
        (self.ino, self.ctime, self.ctime_nsec) == (md.ino(), md.ctime(), md.ctime_nsec() as u32)
    }
}

/// A git at work on this repository when a ref lock was first seen, and the tick it started at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remembered {
    /// Its pid and the tick it started at: gone, or another tick, says it ended.
    Git { pid: String, start: u64 },
    /// Incomplete evidence: discard this observation and require two fresh looks.
    Unread(String),
}

impl Remembered {
    /// Whether this git has ended: its pid gone, or the tick it started at no longer its own. A zombie has given its
    /// handles back, so it holds nothing. What does not read counts as alive.
    fn ended(&self, proc: &Path) -> bool {
        match self {
            Remembered::Unread(_) => false,
            // fail-open-allow: a stat that does not read says nothing of the git that may still hold this lock
            Remembered::Git { pid, start } => match fs::read(proc.join(pid).join("stat")) {
                Ok(raw) => match read_stat(&raw) {
                    Some(Some(stat)) => stat.starttime != *start,
                    Some(None) => true,
                    None => false,
                },
                Err(e) if is_pid_gone(&e) => true,
                Err(_) => false,
            },
        }
    }
}

/// Check `packed-refs.lock` and every namespace under `refs/` on each look. Use directory entry types where available
/// so ordinary refs need neither a stat nor a full path. Only lock candidates need fresh metadata.
fn ref_locks(gitdir: &Path) -> Vec<(PathBuf, fs::Metadata)> {
    let mut out = Vec::new();
    let packed = gitdir.join("packed-refs.lock");
    if let Ok(md) = fs::symlink_metadata(&packed) {
        if md.file_type().is_file() {
            out.push((packed, md));
        }
    }
    let refs = gitdir.join("refs");
    if !fs::symlink_metadata(&refs).is_ok_and(|md| md.is_dir()) {
        return out;
    }
    let mut walk = vec![(refs, 0usize)];
    while let Some((dir, depth)) = walk.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if depth < REF_WALK_DEPTH {
                    walk.push((entry.path(), depth + 1));
                }
            } else if kind.is_file() && Path::new(&entry.file_name()).extension() == Some(OsStr::new("lock")) {
                // The name may have been replaced since read_dir. Recheck without following a link.
                let Ok(md) = entry.metadata() else { continue };
                if md.is_file() {
                    out.push((entry.path(), md));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The git folders that share this repository's refs: the common folder itself, and each linked worktree's own, whose
/// `.git` is a file naming `<common>/worktrees/<name>/gitdir`.
fn worktree_gitdirs(common: &Path) -> Vec<PathBuf> {
    let mut out = vec![common.to_path_buf()];
    let Ok(rd) = fs::read_dir(common.join("worktrees")) else { return out };
    for entry in rd.flatten() {
        let dir = entry.path();
        let Ok((raw, _)) = read_no_follow(&dir.join("gitdir"), POINTER_MAX_BYTES, false) else { continue };
        let text = String::from_utf8_lossy(&raw);
        let named = text.trim();
        if named.is_empty() {
            continue;
        }
        // The folder itself is what shares these refs and what a git names as its GIT_DIR; the pointer only says
        // whether this folder is a registered worktree, and can name a folder that is gone.
        out.push(dir);
    }
    out
}

/// The gits at work on this repository now, each by the tick it started at. `Err(why)` when the process table does not
/// read, so nothing can be ruled out and every remembered git stays alive.
fn gits_at_work(common: &Path, proc: &Path) -> Result<Vec<Remembered>, String> {
    let owner = fs::metadata(common).map_err(|e| format!("the git folder does not read, so nothing rules a git out: {e}"))?;
    let mut folders = Vec::new();
    let mut tops = Vec::new();
    for gitdir in worktree_gitdirs(common) {
        let Ok(md) = fs::metadata(&gitdir) else { continue };
        folders.push(file_id(&md));
        // The checkout may be gone while its administrative directory still serves GIT_DIR.
        if let Some(root) = checkout_root_for_gitdir(&gitdir) {
            if let Ok(md) = fs::metadata(&root) {
                tops.push((root, file_id(&md)));
            }
        }
        tops.push((gitdir, file_id(&md)));
    }
    let mut out = Vec::new();
    for pid in pid_names(proc)? {
        let dir = proc.join(&pid);
        // fail-open-allow: a process that ended owns no lock; any other unread stat is carried out as a holder
        let (comm, start) = match git_worker(&dir, owner.uid(), &pid) {
            Ok(Some(found)) => found,
            Ok(None) => continue,
            Err(why) => {
                out.push(Remembered::Unread(why));
                continue;
            }
        };
        // As [`git_at_work`], but against every folder that shares these refs: a git in a linked worktree writes here too.
        let cwd = match fs::read_link(dir.join("cwd")) {
            Ok(to) => to,
            Err(e) if is_pid_gone(&e) => continue,
            Err(e) => {
                out.push(Remembered::Unread(format!("pid {pid} runs as the owner and its working folder does not read: {e}")));
                continue;
            }
        };
        let read = |name: &str| read_no_follow(&dir.join(name), PROC_READ_MAX_BYTES, false).map(|(raw, _)| raw);
        let environ = match read("environ") {
            Ok(raw) => raw,
            Err(e) if is_pid_gone(&e) => continue,
            Err(_) => {
                out.push(Remembered::Unread(format!("pid {pid} ({comm}) runs as the owner and its environment does not read")));
                continue;
            }
        };
        let cmdline = match read("cmdline") {
            Ok(raw) => raw,
            Err(e) if is_pid_gone(&e) => continue,
            Err(_) => {
                out.push(Remembered::Unread(format!("pid {pid} ({comm}) runs as the owner and its words do not read")));
                continue;
            }
        };
        // As [`git_at_work`]: a git that is at work holds, and one whose folder does not read holds too.
        let inside = !git_words(&dir).0 && match dir_inside_targets(&dir.join("cwd"), &cwd, &tops) {
            Ok(inside) => inside,
            Err(e) if is_pid_gone(&e) => continue,
            // fail-open-allow: what does not read may be the git that is writing here, so it is carried out
            Err(e) => {
                out.push(Remembered::Unread(format!("pid {pid} ({comm}) runs as the owner and its working folder cannot be read: {e}")));
                continue;
            }
        };
        match if inside { Ok(true) } else { works_on(&dir, &environ, &cmdline, &folders) } {
            Ok(true) => out.push(Remembered::Git { pid, start }),
            Ok(false) => {}
            // fail-open-allow: what does not read may be the git that is writing here, so it is carried out
            Err(e) => out.push(Remembered::Unread(format!("pid {pid} ({comm}) runs as the owner and its git folder cannot be read: {e}"))),
        }
    }
    Ok(out)
}

/// One repository's ref locks and the memory the two looks stand on. The beat holds it, so a restart begins anew.
#[derive(Default)]
pub struct RefLockWatch {
    seen: BTreeMap<PathBuf, (RefLockKey, f64, Vec<Remembered>)>,
    spent: BTreeMap<&'static str, Spent>,
}

impl RefLockWatch {
    fn note(&mut self, part: &'static str, spent: Spent) {
        self.spent.entry(part).and_modify(|got| {
            got.cpu += spent.cpu;
            got.wall += spent.wall;
            got.read = got.read.map(|a| a + spent.read.unwrap_or(0)).or(spent.read);
        }).or_insert(spent);
    }

    /// What the looks booked since the last call, one `Spent` per part, added up. The beat hands these to the clock
    /// (`Ctx::note_part`), so `fleet q clock --passes` and `fleet q stack` name what a beat of many checkouts spent.
    pub fn take_spent(&mut self) -> Vec<(&'static str, Spent)> {
        std::mem::take(&mut self.spent).into_iter().collect()
    }
}

impl RefLockWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// One look over `root`'s ref locks. A lock first seen is remembered with the gits at work then and left; the same
    /// lock at a later look, [`REF_LOCK_MIN_AGE_S`] on, whose every remembered git has ended, is dead: moved into
    /// `.git/fleet-stale-locks/` and said once with its age. Nothing else is touched: another owner's file, a link, a
    /// folder with an operation in flight, and a lock a git of a later start could own. A lock that no longer stands is
    /// forgotten, so a git that concluded its write and a lock another git left later are each judged on their own.
    ///
    /// -> one `(line, key)` per moved lock, the key the same for one lock each pass, so it is told once.
    pub fn look(&mut self, root: &Path, now_s: f64, proc: &Path) -> Vec<(String, String)> {
        let gitdir = match fs::metadata(root.join(".git")) {
            Ok(md) if md.is_dir() => root.join(".git"),
            _ => return Vec::new(),
        };
        if fs::canonicalize(&gitdir).ok().as_deref() != Some(gitdir.as_path()) {
            return Vec::new();
        }
        let locks = Spent::of(|| ref_locks(&gitdir));
        self.note("refs_walk", locks.1);
        let locks = locks.0;
        // What stands in THIS repository now: the memory keeps only these of its, so a lock that is gone is forgotten.
        // One watch serves every checkout of the registry, so the locks of the others stay: a look over one forgets none.
        let standing: Vec<PathBuf> = locks.iter().map(|(path, _)| path.clone()).collect();
        self.seen.retain(|path, _| !path.starts_with(&gitdir) || standing.contains(path));
        if locks.is_empty() {
            return Vec::new();
        }
        let my_uid = effective_uid();
        let workers = Spent::of(|| gits_at_work(&gitdir, proc));
        self.note("proc_walk", workers.1);
        let workers = match workers.0 {
            Ok(gits) if !gits.iter().any(|git| matches!(git, Remembered::Unread(_))) => gits,
            // An incomplete look neither authorizes a move nor pins the lock forever.
            // Only this repository loses its observations; the next clean look is first.
            _ => {
                self.seen.retain(|path, _| !path.starts_with(&gitdir));
                return Vec::new();
            }
        };
        let judged = Spent::start();
        let out = self.judge(root, &gitdir, &locks, &workers, my_uid, now_s, proc);
        self.note("judge", Spent::finish(judged));
        out
    }

    /// One look's second half: every lock that has stood since its first look, whose remembered gits have all ended, and
    /// that no open descriptor vetoes, is moved into `.git/fleet-stale-locks/`.
    fn judge(&mut self, root: &Path, gitdir: &Path, locks: &[(PathBuf, fs::Metadata)], workers: &[Remembered], my_uid: u32, now_s: f64, proc: &Path) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (path, md) in locks.iter() {
            let key = RefLockKey::of(path, md);
            let stood = match self.seen.get(path) {
                Some((seen, first_s, gits)) if seen.same_file(md) => (now_s - first_s, gits.clone()),
                _ => {
                    // The first look: remember the gits at work on this repository then. A git that starts later cannot
                    // be its holder, so this is the only look that can say who holds it.
                    self.seen.insert(path.clone(), (key.clone(), now_s, workers.to_vec()));
                    continue;
                }
            };
            let (stood_s, gits) = stood;
            let age_s = now_s - (md.mtime() as f64 + (md.mtime_nsec() as f64 / 1e9));
            if stood_s < REF_LOCK_MIN_AGE_S {
                continue;
            }
            // A git remembered at the first look that is still here holds it; one that started after cannot.
            if gits.iter().any(|git| !git.ended(proc)) {
                continue;
            }
            if OPERATION_MARKERS.iter().any(|marker| fs::symlink_metadata(gitdir.join(marker)).is_ok()) {
                continue;
            }
            if md.uid() != my_uid || md.nlink() != 1 {
                continue;
            }
            // A closed descriptor proves nothing, but an open one vetoes the move even
            // for a non-git writer. Unread descriptors also require fresh evidence.
            if open_file_holder(path, proc).is_some() {
                self.seen.remove(path);
                continue;
            }
            let aside = gitdir.join(ASIDE_DIR);
            if fs::create_dir_all(&aside).is_err() {
                continue;
            }
            match fs::symlink_metadata(&aside) {
                Ok(found) if found.file_type().is_dir() => {}
                _ => continue,
            }
            let stamp = utc_stamp(now_s);
            let tail = path.strip_prefix(&gitdir).unwrap_or(path.as_path()).to_path_buf();
            // Flat: the ref it came from with its slashes made one word, the moment it was moved, the moment twice
            // over, so two locks of one ref left in the same second do not land on one name.
            let named = tail.display().to_string().replace('/', "-");
            let dest = aside.join(format!("{named}.{stamp}.{}", unix_nanos()));
            let fresh = match fs::symlink_metadata(path) {
                Ok(md) => md,
                Err(_) => continue,
            };
            if !key.same_file(&fresh) {
                continue;
            }
            if fs::rename(path, &dest).is_err() {
                continue;
            }
            out.push((
                format!(
                    "moved {}'s {} aside: {} min old, every git remembered at its first look has ended; kept at {}",
                    root.display(),
                    path.display(),
                    (age_s / 60.0).floor() as i64,
                    dest.display()
                ),
                format!("shared-ff-ref-lock:{}:{}:{}:{}.{}", root.display(), key.path.display(), key.ino, key.ctime, key.ctime_nsec),
            ));
        }
        out
    }
}
