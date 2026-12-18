//! One bounded child process: the shared runner every crate's short external call (git, systemctl, cv, a probe) goes
//! through. The child is spawned without forking the caller (std's posix_spawn path, `clone(CLONE_VM|CLONE_VFORK)`) and
//! leads a process group of its own; its stdin is fed and its stdout and stderr drained on threads, and one deadline
//! covers both its exit and the close of its pipes. At the deadline the whole group is killed (so a grandchild
//! dies with it) and nothing it wrote is returned: an answer that missed its bound is not an answer.
//!
//! The leader is not reaped until its pipes are judged, so its pid still names the group when a lingering member
//! holding a pipe past the deadline is killed; a reaped leader's pid could name someone else's group.

use crate::time::Deadline;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::panic::Location;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5);
const ETXTBSY_RETRY_WAIT: Duration = Duration::from_millis(5);
const ETXTBSY_RETRY_BUDGET: Duration = Duration::from_millis(500);

type ReapTally = (u64, Option<u64>, Option<u64>);
static REAPED_CHILDREN: Mutex<Option<BTreeMap<(String, String), ReapTally>>> = Mutex::new(None);

thread_local! {
    /// One-shot fixed label for a self-exec worker. Git verbs come from Command::get_args instead.
    static PENDING_SUBCOMMAND: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Skip global options, including their operands (even a directory named `log` is not a verb).
/// Stop on an unfamiliar option rather than guessing where its arguments end.
fn git_subcommand_label(cmd: &Command) -> Option<&'static str> {
    const KNOWN: &[&str] = &[
        "for-each-ref", "rev-parse", "rev-list", "log", "status", "ls-files", "ls-remote", "ls-tree", "config",
        "branch", "worktree", "stash", "diff", "show", "cat-file", "fetch", "push", "pull", "commit", "merge",
        "checkout", "switch", "clean", "clone", "add", "rm", "mv", "tag", "remote", "submodule", "describe",
        "blame", "grep", "init", "restore", "rebase", "cherry-pick", "apply", "am", "format-patch", "send-email",
        "merge-base", "update-ref", "symbolic-ref", "show-ref", "check-ref-format", "reflog", "diff-tree", "diff-index",
        "hash-object", "commit-tree", "read-tree", "write-tree", "check-attr", "check-ignore", "archive", "bundle",
    ];
    let mut args = cmd.get_args();
    while let Some(arg) = args.next() {
        match arg.to_str()? {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => { args.next()?; }
            "--no-optional-locks" | "--no-replace-objects" | "--no-pager" | "-P" | "--bare" | "--literal-pathspecs" => {}
            a if ["--git-dir=", "--work-tree=", "--namespace=", "--config-env=", "-C", "-c"].iter().any(|p| a.starts_with(p)) => {}
            verb => return KNOWN.iter().copied().find(|k| *k == verb),
        }
    }
    None
}

// A sliding minute in one-second buckets. Sites and verbs have compile-time cardinality;
// even an unlimited stream of distinct object reads can keep only 256 digests per second.
type Site = (&'static str, u32, u32);
type Question = [u8; 32];
struct GitSecond {
    start: Instant,
    starts: BTreeMap<(Site, &'static str), u64>,
    verified: BTreeMap<(Site, Question), u64>,
}
static GIT_STARTS: Mutex<VecDeque<GitSecond>> = Mutex::new(VecDeque::new());

fn git_minute() -> std::sync::MutexGuard<'static, VecDeque<GitSecond>> {
    let mut minute = GIT_STARTS.lock().unwrap_or_else(|e| e.into_inner());
    while minute.front().is_some_and(|s| s.start.elapsed().as_secs() >= 60) { minute.pop_front(); }
    minute
}

#[track_caller]
fn git_started(verb: &'static str) -> (Site, Instant) {
    let caller = Location::caller();
    let file = caller.file();
    let suffix = file.strip_prefix("crates/").or_else(|| file.rsplit_once("/crates/").map(|(_, s)| s))
        .unwrap_or_else(|| file.rsplit('/').next().unwrap_or("unknown"));
    let site = (suffix, caller.line(), caller.column());
    let mut minute = git_minute();
    let now = Instant::now();
    if minute.back().is_none_or(|s| now.duration_since(s.start).as_secs() >= 1) {
        minute.push_back(GitSecond { start: now, starts: BTreeMap::new(), verified: BTreeMap::new() });
    }
    let second = minute.back_mut().expect("just opened a bucket");
    *second.starts.entry((site, verb)).or_default() += 1;
    (site, second.start)
}

fn note_batch((site, start): (Site, Instant), cmd: &Command, input: &[u8], answer: &Bounded) {
    let Some(question) = pinned_batch(cmd, input, answer) else { return; };
    // Credit the original start bucket, never resurrect a start that has aged out.
    let mut minute = git_minute();
    let Some(second) = minute.iter_mut().find(|s| s.start == start) else { return; };
    let key = (site, question);
    if second.verified.len() < 256 || second.verified.contains_key(&key) {
        *second.verified.entry(key).or_default() += 1;
    }
}

/// Only the pinned raw `source_git` batch shape. Require a full, resolved object id for every
/// input line: even a successful batch can report missing objects or resolve a short id or ref.
/// Nothing from argv, stdin, the repository path or the answer is kept except a question digest.
fn pinned_batch(cmd: &Command, input: &[u8], answer: &Bounded) -> Option<Question> {
    if !answer.ok() || !answer.err.is_empty() || input.is_empty() || !input.ends_with(b"\n") { return None; }
    let mut args = cmd.get_args();
    if !args.by_ref().take(QUIET_GIT.len()).eq(QUIET_GIT.iter().map(OsStr::new)) || args.next()? != "--git-dir" { return None; }
    let repo = args.next()?;
    if !Path::new(repo).is_absolute() || !args.eq([OsStr::new("cat-file"), OsStr::new("--batch")]) { return None; }
    if !cmd.get_envs().any(|(k, v)| k == "GIT_NO_REPLACE_OBJECTS" && v == Some(OsStr::new("1"))) { return None; }
    for key in ["GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"] {
        if !cmd.get_envs().any(|(k, v)| k == key && v.is_none()) { return None; }
    }
    let mut out = answer.out.as_slice();
    for oid in input[..input.len() - 1].split(|b| *b == b'\n') {
        if !matches!(oid.len(), 40 | 64) || !oid.iter().all(u8::is_ascii_hexdigit) { return None; }
        let frame = out.strip_prefix(oid)?.strip_prefix(b" ")?;
        let end = frame.iter().position(|b| *b == b'\n')?;
        let (_, size) = std::str::from_utf8(&frame[..end]).ok()?.split_once(' ')?;
        out = frame.get(end + 1..)?.get(size.parse::<usize>().ok()?..)?.strip_prefix(b"\n")?;
    }
    if !out.is_empty() { return None; }
    let mut hash = blake3::Hasher::new();
    hash.update(repo.as_encoded_bytes()).update(b"\0").update(input);
    Some(*hash.finalize().as_bytes())
}

/// One bounded Git call site in the last minute. Unknown includes in-flight and unverified questions.
#[derive(Default)]
pub struct GitCaller {
    pub verbs: BTreeMap<&'static str, u64>,
    pub verified: u64,
    pub identical: u64,
}

pub fn git_callers() -> BTreeMap<String, GitCaller> {
    let mut callers = BTreeMap::<Site, GitCaller>::new();
    let mut seen = BTreeSet::new();
    for second in git_minute().iter() {
        for (&(site, verb), count) in &second.starts {
            *callers.entry(site).or_default().verbs.entry(verb).or_default() += count;
        }
        for (&key, count) in &second.verified {
            let row = callers.entry(key.0).or_default();
            row.verified += count;
            row.identical += count - u64::from(seen.insert(key));
        }
    }
    callers.into_iter().map(|((file, line, column), row)| (format!("{file}:{line}:{column}"), row)).collect()
}

/// Label the next bounded child with a fixed caller-chosen name (a self-exec worker, say), shown beside the program
/// in the children table. The name is the caller's fixed label, never an argument the child was handed.
pub fn set_pending_subcommand(label: String) {
    PENDING_SUBCOMMAND.with(|cell| *cell.borrow_mut() = Some(label));
}

/// Take and clear the pending subcommand label (called by `capped` at entry).
fn take_pending_subcommand() -> Option<String> {
    PENDING_SUBCOMMAND.with(|cell| cell.borrow_mut().take())
}

fn note_reaped_child(program: &str, subcommand: Option<&str>, (read, write): (Option<u64>, Option<u64>)) {
    let mut guard = REAPED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(BTreeMap::new);
    let key = (program.to_string(), subcommand.unwrap_or("").to_string());
    let (count, reads, writes) = map.entry(key).or_insert((0, Some(0), Some(0)));
    *count += 1;
    *reads = reads.zip(read).and_then(|(a, b)| a.checked_add(b));
    *writes = writes.zip(write).and_then(|(a, b)| a.checked_add(b));
}

/// Program, fixed subcommand (empty if absent), reap count, rchar, wchar, in program/subcommand order.
pub type ReapedChild = (String, String, u64, Option<u64>, Option<u64>);

/// Cumulative bounded children, sorted by program and label.
pub fn reaped_children() -> Vec<ReapedChild> {
    match REAPED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(map) => map.iter().map(|((p, s), (n, r, w))| (p.clone(), s.clone(), *n, *r, *w)).collect(),
        None => Vec::new(),
    }
}

/// The runner is the sole waiter. Open immediately after spawn: on Linux the zombie's io
/// file can become root-owned. The descriptor pins this proc entry, but read nothing until
/// WNOWAIT confirms exit, even if poll reported an error. A missed open stays unknown.
struct Reap {
    program: String,
    subcommand: Option<String>,
    #[cfg(target_os = "linux")]
    io: Option<std::fs::File>,
}

#[cfg(target_os = "linux")]
fn exited_io(child: &mut Child, file: Option<std::fs::File>) -> (Option<u64>, Option<u64>) {
    let Some(mut file) = file else { return (None, None); };
    if !matches!(exited_unreaped(child), Ok(true)) { return (None, None); }
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() { return (None, None); }
    (crate::proc::io_counter(&text, "rchar:"), crate::proc::io_counter(&text, "wchar:"))
}

impl Reap {
    fn wait_and_note(self, mut child: Child) -> io::Result<ExitStatus> {
        #[cfg(target_os = "linux")]
        let counters = exited_io(&mut child, self.io);
        #[cfg(not(target_os = "linux"))]
        let counters = (None, None);
        let status = child.wait()?;
        note_reaped_child(&self.program, self.subcommand.as_deref(), counters);
        Ok(status)
    }
}

fn is_etxtbsy(err: &io::Error) -> bool { err.kind() == io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(libc::ETXTBSY) }

fn spawn_retry_until(cmd: &mut Command, deadline: Deadline) -> io::Result<Child> {
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if is_etxtbsy(&err) && !deadline.is_expired() => std::thread::sleep(ETXTBSY_RETRY_WAIT.min(deadline.remaining())),
            Err(err) => return Err(err),
        }
    }
}

pub const QUIET_GIT: &[&str] = &["--no-optional-locks", "-c", "maintenance.auto=false", "-c", "gc.auto=0", "-c", "core.preloadIndex=false"];

/// A bounded call's answer. `status` is None when the child or its pipes missed the deadline; then both streams are
/// empty, never a partial answer.
#[derive(Clone, Debug)]
pub struct Bounded { pub status: Option<ExitStatus>, pub out: Vec<u8>, pub err: Vec<u8> }

impl Bounded {
    /// Whether the child exited and its pipes closed inside the deadline.
    pub fn finished(&self) -> bool { self.status.is_some() }
    /// The exit code; None when it missed the deadline or a signal ended it.
    pub fn code(&self) -> Option<i32> { self.status.and_then(|s| s.code()) }
    /// Exited zero inside the deadline.
    pub fn ok(&self) -> bool { self.status.is_some_and(|s| s.success()) }
    pub fn out_text(&self) -> String { String::from_utf8_lossy(&self.out).into_owned() }
    pub fn err_text(&self) -> String { String::from_utf8_lossy(&self.err).into_owned() }
}

/// Run `cmd` (its argv, environment and directory are the caller's; its stdio is set here) with `stdin` fed, killed with
/// its group at `timeout`. Err when it did not start, or the deadline is unrepresentable.
#[track_caller]
pub fn bounded(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration) -> io::Result<Bounded> { capped(cmd, stdin, timeout, usize::MAX) }

/// `bounded`, keeping at most `cap` bytes of each stream: past it the pipe is closed, as a reader that stops reading.
///
/// No pre-exec hook: one makes std fork the whole caller, copying its page tables per call. In the hub's front
/// (~0.7-0.9 GB RSS) that fork was 20-57 ms of every child's start, about 230 a minute, and 40 ms p50 of a git call
/// in the suite_c retire replay (fab job_9ddc8786cb669bab67a22ae1, forked, vs job_c7b462b818e50cef00abf63a). So the
/// child is not armed to die with the caller (`PR_SET_PDEATHSIG` is a pre-exec hook).
///
/// The contract is narrower than the hook's, not equivalent to it. Now a child is ended only by: - the deadline's
/// group kill, while the caller lives to enforce it; - a front's stop and its reload's exit tail
/// (`proc::end_children_except`, which walks process groups); - the unit's cgroup, which systemd kills whole when
/// the unit stops or its main process dies (`KillMode=control-group`; a spawned child stays in its caller's
/// cgroup).
///
/// So an ordinary child does NOT die promptly with its parent when the caller runs outside a managed unit (a `fleet` or
/// `fab` CLI killed mid-call leaves its child to run to its own end), or when a reload's exit tail runs out of time (a
/// child the tail did not reach, or one started after its walk, outlives the old front until it ends by itself or the
/// unit stops). A child that must not outlive its parent in those cases arms itself (`proc::die_with_parent`, as
/// `fleetd fold-child` does).
#[track_caller]
pub fn capped(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration, cap: usize) -> io::Result<Bounded> {
    let pending = take_pending_subcommand();
    let deadline = Deadline::after(timeout).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unrepresentable child deadline"))?;
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    { use std::os::unix::process::CommandExt; cmd.process_group(0); }
    let retry_deadline = Deadline::after(ETXTBSY_RETRY_BUDGET).map_or(deadline, |d| if d.instant() < deadline.instant() { d } else { deadline });
    let child = spawn_retry_until(cmd, retry_deadline)?;
    #[cfg(target_os = "linux")]
    let pidfd = open_pidfd(child.id()); // Readiness gets the last available fd before accounting.
    #[cfg(target_os = "linux")]
    let io = std::fs::File::open(format!("/proc/{}/io", child.id())).ok();
    let (program, subcommand, batch) = if Path::new(cmd.get_program()).file_name() == Some(OsStr::new("git")) {
        let verb = git_subcommand_label(cmd);
        let start = git_started(verb.unwrap_or("other"));
        ("git".to_owned(), verb.map(str::to_owned), (verb == Some("cat-file")).then_some(start))
    } else {
        (cmd.get_program().to_string_lossy().into_owned(), pending, None)
    };
    let reap = Reap {
        program,
        subcommand,
        #[cfg(target_os = "linux")]
        io,
    };
    let run = || {
        #[cfg(target_os = "linux")]
        if let Ok(pidfd) = pidfd {
            return capped_poll(child, pidfd, stdin, deadline, cap, reap);
        }
        capped_threads(child, stdin, deadline, cap, reap)
    };
    let answer = run()?;
    if let (Some(start), Some(input)) = (batch, stdin) { note_batch(start, cmd, input, &answer); }
    Ok(answer)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn open_pidfd(pid: u32) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let raw = libc::pid_t::try_from(pid).ok().filter(|&p| p > 0).ok_or_else(|| io::Error::other("child pid out of range"))?;
    // SAFETY: pidfd_open(2) takes a positive pid and flags (0 => CLOEXEC) and returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0 as libc::c_uint) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    // SAFETY: `fd` is a newly created valid descriptor owned solely by this caller.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as libc::c_int) })
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: `fd` is an open descriptor owned by this call; F_GETFL takes no pointer.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: `fd` is still open; F_SETFL takes the integer flags by value.
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Drain pipes, feed stdin, and wait for child exit in one poll(2) loop on Linux: zero helper threads,
/// zero 5 ms polling sleeps, while keeping the leader unreaped until its pipes close or the deadline hits.
#[cfg(target_os = "linux")]
fn capped_poll(mut child: Child, pidfd: std::os::fd::OwnedFd, stdin: Option<&[u8]>, deadline: Deadline, cap: usize, reap: Reap) -> io::Result<Bounded> {
    use std::os::fd::AsRawFd;
    let mut in_pipe = stdin.filter(|b| !b.is_empty()).and_then(|_| child.stdin.take());
    if in_pipe.is_none() { drop(child.stdin.take()); }
    let mut out_pipe = (cap > 0).then(|| child.stdout.take()).flatten();
    if out_pipe.is_none() { drop(child.stdout.take()); }
    let mut err_pipe = (cap > 0).then(|| child.stderr.take()).flatten();
    if err_pipe.is_none() { drop(child.stderr.take()); }
    for fd in [in_pipe.as_ref().map(|p| p.as_raw_fd()), out_pipe.as_ref().map(|p| p.as_raw_fd()), err_pipe.as_ref().map(|p| p.as_raw_fd())].into_iter().flatten() {
        if let Err(e) = set_nonblocking(fd) { stop(&mut child); return Err(e); }
    }
    let stdin_bytes = stdin.unwrap_or(&[]);
    let (mut written, mut out, mut err, mut exited) = (0usize, Vec::new(), Vec::new(), false);
    let mut buf = [0u8; 8192];
    while !exited || out_pipe.is_some() || err_pipe.is_some() || in_pipe.is_some() {
        let rem = deadline.remaining();
        if rem.is_zero() { break; }
        let mut pfds = [libc::pollfd { fd: -1, events: 0, revents: 0 }; 4];
        let (mut nfds, mut i_pid, mut i_in, mut i_out, mut i_err) = (0usize, None, None, None, None);
        if !exited {
            i_pid = Some(nfds);
            pfds[nfds] = libc::pollfd { fd: pidfd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            nfds += 1;
        }
        if let Some(ref p) = in_pipe {
            i_in = Some(nfds);
            pfds[nfds] = libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
            nfds += 1;
        }
        if let Some(ref p) = out_pipe {
            i_out = Some(nfds);
            pfds[nfds] = libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            nfds += 1;
        }
        if let Some(ref p) = err_pipe {
            i_err = Some(nfds);
            pfds[nfds] = libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            nfds += 1;
        }
        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: `pfds` holds `nfds` valid pollfd entries (nfds <= 4).
        #[allow(unsafe_code)]
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted { continue; }
            stop(&mut child);
            return Err(e);
        }
        if n == 0 { continue; }
        if let Some(i) = i_in.filter(|&i| pfds[i].revents != 0) {
            if pfds[i].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                in_pipe = None;
            } else if let Some(ref mut p) = in_pipe {
                loop {
                    match p.write(&stdin_bytes[written..]) {
                        Ok(0) => { in_pipe = None; break; }
                        Ok(k) => { written += k; if written >= stdin_bytes.len() { in_pipe = None; break; } }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => { in_pipe = None; break; }
                    }
                }
            }
        }
        if i_out.is_some_and(|i| pfds[i].revents != 0) {
            drain_nonblocking(&mut out_pipe, &mut out, cap, &mut buf);
        }
        if i_err.is_some_and(|i| pfds[i].revents != 0) {
            drain_nonblocking(&mut err_pipe, &mut err, cap, &mut buf);
        }
        if i_pid.is_some_and(|i| pfds[i].revents != 0) {
            exited = true;
        }
    }
    if !exited || out_pipe.is_some() || err_pipe.is_some() || in_pipe.is_some() {
        stop(&mut child);
        return Ok(Bounded { status: None, out: Vec::new(), err: Vec::new() });
    }
    let status = reap.wait_and_note(child)?;
    Ok(Bounded { status: Some(status), out, err })
}

#[cfg(target_os = "linux")]
fn drain_nonblocking<R: Read>(pipe: &mut Option<R>, dst: &mut Vec<u8>, cap: usize, buf: &mut [u8]) {
    let Some(ref mut p) = pipe else { return; };
    loop {
        let want = cap.saturating_sub(dst.len());
        if want == 0 { *pipe = None; return; }
        let take = want.min(buf.len());
        match p.read(&mut buf[..take]) {
            Ok(0) => { *pipe = None; return; }
            Ok(k) => { dst.extend_from_slice(&buf[..k]); if dst.len() >= cap { *pipe = None; return; } }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
            Err(_) => { *pipe = None; return; }
        }
    }
}

fn capped_threads(mut child: Child, stdin: Option<&[u8]>, deadline: Deadline, cap: usize, reap: Reap) -> io::Result<Bounded> {
    // Written beside the reads, so input larger than the pipe never blocks the bound; dropped, it closes stdin.
    let feed = stdin.zip(child.stdin.take()).map(|(bytes, mut pipe)| {
        let bytes = bytes.to_vec();
        std::thread::spawn(move || { let _ = pipe.write_all(&bytes); })
    });
    let (out, err) = (drain(child.stdout.take(), cap), drain(child.stderr.take(), cap));
    let mut exited = false;
    while !deadline.is_expired() {
        match exited_unreaped(&mut child) {
            Ok(true) => { exited = true; break; }
            Ok(false) => std::thread::sleep(POLL.min(deadline.remaining())),
            Err(e) => { stop(&mut child); return Err(e); }
        }
    }
    // Reaping the child need not close its pipes: a member it left behind may hold them. Await them inside the deadline.
    while exited && (!out.is_finished() || !err.is_finished() || feed.as_ref().is_some_and(|f| !f.is_finished())) {
        if deadline.is_expired() { exited = false; break; }
        std::thread::sleep(POLL.min(deadline.remaining()));
    }
    if !exited { stop(&mut child); return Ok(Bounded { status: None, out: Vec::new(), err: Vec::new() }); }
    let status = reap.wait_and_note(child)?;
    if let Some(feed) = feed { let _ = feed.join(); }
    Ok(Bounded { status: Some(status), out: out.join().unwrap_or_default(), err: err.join().unwrap_or_default() })
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>, cap: usize) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe { let _ = pipe.take(u64::try_from(cap).unwrap_or(u64::MAX)).read_to_end(&mut bytes); }
        bytes
    })
}

/// Kill the child's whole group, then reap the leader.
fn stop(child: &mut Child) { kill_group(child); let _ = child.kill(); let _ = child.wait(); }

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn kill_group(child: &Child) { let _ = crate::isolation::kill_process_group(child.id()); }
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn kill_group(_child: &Child) {}

/// Whether the child has exited, leaving it unreaped (waitid WNOWAIT), so its pid still names its group.
/// The caller must be the sole waiter for this child.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(unsafe_code)]
pub fn exited_unreaped(child: &mut Child) -> io::Result<bool> {
    let pid = libc::id_t::try_from(child.id()).map_err(|_| io::Error::other("child pid out of range"))?;
    // SAFETY: siginfo_t is plain old data for which all-zero bytes are a valid value.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid, writable siginfo_t for the whole call; WNOWAIT leaves the child waitable for std.
    if unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "linux")]
    // SAFETY: waitid filled `info` (or left it zeroed under WNOHANG); si_pid reads the field it set for SIGCHLD.
    let reported_pid = unsafe { info.si_pid() };
    #[cfg(target_os = "macos")]
    let reported_pid = info.si_pid;
    Ok(reported_pid != 0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn exited_unreaped(child: &mut Child) -> io::Result<bool> { child.try_wait().map(|s| s.is_some()) }

/// Take at most one buffer of diagnostic bytes from a child-owned stderr pipe without waiting for EOF.
/// Consumes the read end; an empty pipe is a successful read of zero bytes even if a writer is still open.
#[cfg(unix)]
pub fn take_available_stderr(mut pipe: std::process::ChildStderr, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::fd::{AsFd, AsRawFd};
    set_nonblocking(pipe.as_fd().as_raw_fd())?;
    match pipe.read(buf) { Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(0), result => result }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("infra-child-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    #[test]
    fn running_child_has_no_sample_and_missing_totals_stay_unknown() {
        let mut child = sh("read line").stdin(Stdio::piped()).spawn().unwrap();
        let file = std::fs::File::open(format!("/proc/{}/io", child.id())).unwrap();
        let running = exited_io(&mut child, Some(file));
        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(running, (None, None));
        let label = "test-incomplete-io";
        for sample in [(Some(3), Some(0)), (None, Some(4)), (Some(7), Some(5))] {
            note_reaped_child(label, None, sample);
        }
        let row = reaped_children().into_iter().find(|r| r.0 == label).unwrap();
        assert_eq!((row.2, row.3, row.4), (3, None, Some(9)));
    }

    #[test]
    fn threaded_fallback_samples_after_exit_before_wait() {
        let child = sh("read line; printf %s \"$line\"")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let label = "test-threaded-io";
        let reap = Reap {
            program: label.into(), subcommand: None,
            io: std::fs::File::open(format!("/proc/{}/io", child.id())).ok(),
        };
        let deadline = Deadline::after(Duration::from_secs(10)).unwrap();
        let got = capped_threads(child, Some(b"hello\n"), deadline, 32, reap).unwrap();
        assert_eq!(got.out, b"hello");
        let row = reaped_children().into_iter().find(|r| r.0 == label).unwrap();
        assert!(row.3.is_some_and(|r| r >= 6));
        assert_eq!(row.4, Some(5));
    }

    /// The pid a test child wrote to `file`, waited for briefly (the child writes it as it starts).
    fn pid_in(file: &Path) -> i32 {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = std::fs::read_to_string(file).ok().and_then(|t| t.trim().parse().ok()) {
                return pid;
            }
            assert!(Instant::now() < until, "no pid in {}", file.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Gone or a zombie awaiting its new parent's reap: either way no longer running.
    fn dead(pid: i32) -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_never_ending_child_and_its_grandchild_die_at_the_deadline() {
        let dir = scratch("hang");
        let pids = dir.join("grandchild");
        let script = format!("sleep 600 & echo $! > {}; echo partial; wait", pids.display());
        let started = Instant::now();
        let got = bounded(&mut sh(&script), None, Duration::from_millis(250)).unwrap();
        let took = started.elapsed();
        assert!(!got.finished() && got.code().is_none(), "{got:?}");
        assert!(got.out.is_empty() && got.err.is_empty(), "nothing written before the deadline is returned: {got:?}");
        assert!(took < Duration::from_secs(3), "returned at the deadline, not at the child's end: {took:?}");
        let grandchild = pid_in(&pids);
        let alive = !dead(grandchild);
        if alive {
            // A red run leaves no sleeper behind.
            let _ = std::process::Command::new("kill").arg("-9").arg(grandchild.to_string()).status();
        }
        assert!(!alive, "the grandchild {grandchild} outlived the deadline");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn output_held_past_the_deadline_by_a_lingering_grandchild_is_not_an_answer() {
        let dir = scratch("late");
        let pids = dir.join("grandchild");
        // The child exits at once; a grandchild keeps its stdout and writes after the deadline.
        let script = format!("(sleep 1; echo late) & echo $! > {}; echo early", pids.display());
        let started = Instant::now();
        let got = bounded(&mut sh(&script), None, Duration::from_millis(250)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(got.status.is_none() && got.out.is_empty(), "early output is not returned as the answer: {got:?}");
        let grandchild = pid_in(&pids);
        let alive = !dead(grandchild);
        if alive {
            let _ = std::process::Command::new("kill").arg("-9").arg(grandchild.to_string()).status();
        }
        assert!(!alive, "the grandchild {grandchild} holding the pipe outlived the deadline");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_child_inside_its_bound_answers_with_its_code_streams_and_input() {
        let got = bounded(&mut sh("cat; echo oops >&2; exit 3"), Some(b"fed"), Duration::from_secs(10)).unwrap();
        assert_eq!((got.code(), got.out_text().as_str(), got.err_text().as_str()), (Some(3), "fed", "oops\n"));
        // Input larger than a pipe buffer neither blocks the bound nor loses bytes.
        let big = vec![b'x'; 1 << 20];
        let got = bounded(&mut sh("wc -c"), Some(&big), Duration::from_secs(10)).unwrap();
        assert!(got.ok() && got.out_text().trim() == "1048576", "{got:?}");
        // Output larger than a pipe buffer is drained while the child runs.
        let got = bounded(&mut sh("head -c 1000000 /dev/zero"), None, Duration::from_secs(10)).unwrap();
        assert_eq!(got.out.len(), 1_000_000);
        let got = capped(&mut sh("head -c 1000000 /dev/zero"), None, Duration::from_secs(10), 10).unwrap();
        assert!(got.finished() && got.out.len() == 10, "{:?}", got.status);
        assert!(bounded(&mut Command::new("/nonexistent/program"), None, Duration::from_secs(1)).is_err());
        // Edge cases of nonblocking poll(2) loop: empty stdin, cap=0, and child exiting without reading large stdin.
        let got = bounded(&mut sh("cat"), Some(b""), Duration::from_secs(10)).unwrap();
        assert!(got.ok() && got.out.is_empty(), "{got:?}");
        let got = capped(&mut sh("echo ignored"), None, Duration::from_secs(10), 0).unwrap();
        assert!(got.finished() && got.out.is_empty(), "{:?}", got.status);
        let got = bounded(&mut sh("exit 0"), Some(&big), Duration::from_secs(10)).unwrap();
        assert!(got.ok(), "{got:?}");
    }

    thread_local! {
        static FORKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    extern "C" fn count_fork() {
        FORKS.with(|n| n.set(n.get() + 1));
    }

    /// The forks this thread has made: a pthread_atfork prepare hook runs in the thread that forks, and glibc's
    /// posix_spawn (clone with CLONE_VFORK) runs none.
    #[allow(unsafe_code)]
    fn forks_on_this_thread() -> u64 {
        static ARMED: std::sync::Once = std::sync::Once::new();
        // SAFETY: registers a prepare handler that touches only the forking thread's own counter.
        ARMED.call_once(|| assert_eq!(unsafe { libc::pthread_atfork(Some(count_fork), None, None) }, 0));
        FORKS.with(std::cell::Cell::get)
    }

    /// A bounded child is spawned without a fork, answers whole, leads its own process group, and stays in its caller's
    /// cgroup, so a unit's stop still ends it.
    #[test]
    #[allow(unsafe_code)]
    fn a_bounded_child_never_forks_its_caller_and_stays_in_its_cgroup() {
        let before = forks_on_this_thread();
        let mut hooked = sh("exit 0");
        // SAFETY: an empty hook, only to make std take its fork path: the census must see a fork, or it proves nothing.
        unsafe { std::os::unix::process::CommandExt::pre_exec(&mut hooked, || Ok(())) };
        assert!(hooked.status().unwrap().success());
        assert!(forks_on_this_thread() > before, "the fork census must see a hooked spawn's fork");
        let before = forks_on_this_thread();
        let got = bounded(&mut sh("cat; echo oops >&2; exit 3"), Some(b"fed"), Duration::from_secs(10)).unwrap();
        assert_eq!((got.code(), got.out_text().as_str(), got.err_text().as_str()), (Some(3), "fed", "oops\n"));
        let got = capped(&mut sh("cat /proc/$$/stat; cat /proc/$$/cgroup"), None, Duration::from_secs(10), 1 << 16).unwrap();
        assert_eq!(forks_on_this_thread(), before, "a bounded child forked its caller");
        let text = got.out_text();
        let (stat, cgroup) = text.split_once('\n').unwrap();
        let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
        assert_eq!(fields[2], stat.split(' ').next().unwrap(), "the child leads its own process group: {stat}");
        assert_eq!(cgroup.trim_end(), std::fs::read_to_string("/proc/self/cgroup").unwrap().trim_end(), "the child left its caller's cgroup");
    }
}
