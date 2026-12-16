//! This process's own threads, read from procfs: a thread's id, its CPU time and the bytes it has read. Each answers
//! None where procfs does not say (off Linux, a kernel without schedstats): a cost the reader cannot take is UNKNOWN,
//! never zero.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::process::{Child, Command};
use std::ptr;
use std::time::Duration;

/// Live process and extra-thread counts of a process tree rooted at one PID, read from `/proc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessTreeBirths {
    /// Number of live processes in the tree (1 for the root alone, plus every live descendant).
    pub processes: u64,
    /// Number of extra OS threads across the tree (`num_threads - 1` per process).
    pub threads: u64,
    /// How many `stat` files this count opened. A hook pays this on every call (`HooksDuty::handle_policy`).
    pub stats_read: u64,
}

impl ProcessTreeBirths {
    /// Total task births represented by the live process tree (`processes + threads`).
    pub fn total(self) -> u64 {
        self.processes.saturating_add(self.threads)
    }
}

/// Measure live processes and extra OS threads in the process tree rooted at `root_pid`, reading `proc_root` (`/proc`;
/// a test names a tree of its own). Walks that process's own `task/*/children` lists. It does not read every other
/// process: a hook calls this on every PreToolUse, and a scan of the machine was the 84 ms against gen3's 10. It is I/O:
/// a caller holds no lock another call waits on while it runs (`HooksDuty::handle_policy`).
/// Fail-closed: returns `None` if `<proc_root>/<root_pid>/stat` cannot be read or parsed (never silently 0).
pub fn process_tree_births_in(proc_root: &Path, root_pid: u32) -> Option<ProcessTreeBirths> {
    let mut stats_read = 0u64;
    let root_stat = read_stat(proc_root, root_pid, &mut stats_read)?;
    let (parsed_pid, _, root_threads) = parse_proc_stat_births(&root_stat)?;
    if parsed_pid != root_pid {
        return None;
    }

    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    seen.insert(root_pid);
    queue.push_back((root_pid, root_threads));

    let mut processes = 0u64;
    let mut threads = 0u64;
    while let Some((pid, num_threads)) = queue.pop_front() {
        processes = processes.saturating_add(1);
        threads = threads.saturating_add(num_threads.saturating_sub(1));
        for kid in direct_children(proc_root, pid) {
            if !seen.insert(kid) {
                continue;
            }
            let Some(text) = read_stat(proc_root, kid, &mut stats_read) else {
                continue;
            };
            let Some((parsed, _, kid_threads)) = parse_proc_stat_births(&text) else {
                continue;
            };
            if parsed == kid {
                queue.push_back((kid, kid_threads));
            }
        }
    }
    Some(ProcessTreeBirths { processes, threads, stats_read })
}

/// Direct children the kernel still lists under this process (`/proc/<pid>/task/<tid>/children`).
fn direct_children(proc_root: &Path, pid: u32) -> Vec<u32> {
    let mut kids = Vec::new();
    let Ok(tasks) = std::fs::read_dir(proc_root.join(pid.to_string()).join("task")) else {
        return kids;
    };
    for task in tasks.flatten() {
        let Ok(text) = std::fs::read_to_string(task.path().join("children")) else {
            continue;
        };
        kids.extend(text.split_whitespace().filter_map(|word| word.parse::<u32>().ok()));
    }
    kids.sort_unstable();
    kids.dedup();
    kids
}

fn read_stat(proc_root: &Path, pid: u32, stats_read: &mut u64) -> Option<String> {
    let text = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    *stats_read += 1;
    Some(text)
}

/// Parse `(pid, ppid, num_threads)` from one `/proc/<pid>/stat` line.
fn parse_proc_stat_births(text: &str) -> Option<(u32, u32, u64)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid: u32 = text[..open].trim().parse().ok()?;
    let mut fields = text[close + 1..].split_whitespace();
    let _state = fields.next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    // After `)`: field 0 is state, 1 is ppid, ..., 17 is num_threads (16 more skips after ppid).
    let num_threads: u64 = fields.nth(15)?.parse().ok()?;
    Some((pid, ppid, num_threads.max(1)))
}

/// The calling thread's kernel id (gettid), from the /proc/thread-self link.
pub fn thread_id() -> Option<u32> {
    std::fs::read_link("/proc/thread-self")
        .ok()?
        .file_name()?
        .to_str()?
        .parse()
        .ok()
}

/// CPU time the calling thread has run (its schedstat's first field, nanoseconds on a CPU).
pub fn thread_cpu() -> Option<Duration> {
    schedstat(Path::new("/proc/thread-self/schedstat"))
}

/// CPU time thread `tid` of this process has run.
pub fn task_cpu(tid: u32) -> Option<Duration> {
    schedstat(
        &Path::new("/proc/self/task")
            .join(tid.to_string())
            .join("schedstat"),
    )
}

/// Bytes the calling thread has read from files, pipes and sockets alike (its io record's rchar).
pub fn thread_read_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/thread-self/io").ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("rchar:"))?
        .trim()
        .parse()
        .ok()
}

/// The pids of the processes this one started and has not reaped, from the kernel's own list
/// (`/proc/self/task/<tid>/children`), sorted. Empty where procfs does not say (gen3 fleetd/stopbound.py `children`).
pub fn children() -> Vec<u32> {
    let mut found = Vec::new();
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return found;
    };
    for task in tasks.flatten() {
        if let Ok(text) = std::fs::read_to_string(task.path().join("children")) {
            found.extend(
                text.split_whitespace()
                    .filter_map(|w| w.parse::<u32>().ok()),
            );
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// SIGKILL every process this one started and has not reaped (`children`); the pids it signalled. A stop past its
/// budget ends them before it exits: a child started during the stop never got the service manager's SIGTERM and would
/// hold the unit's stop to TimeoutStopSec (gen3 fleetd/stopbound.py `StopWatch.over`, 12-05 16:14:16 PT: a cv and a git
/// child SIGKILLed by systemd at 90 s).
pub fn end_children() -> Vec<u32> {
    end_children_except(&[])
}

/// Parse `(pgrp, starttime)` from `/proc/<pid>/stat`: `Ok(None)` when the process is gone (no stat file, ESRCH) or
/// a zombie (`Z`) or its line does not parse; `Err` when the stat exists but will not read (EACCES, EIO, a dangling
/// link), which is UNKNOWN and must never read as a gone process.
fn process_stat_identity(pid: u32) -> io::Result<Option<(libc::pid_t, i64)>> {
    let raw = match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(parse_stat_identity(&raw))
}

fn parse_stat_identity(raw: &[u8]) -> Option<(libc::pid_t, i64)> {
    let end = raw.iter().rposition(|b| *b == b')')?;
    let mut fields = raw.get(end + 2..)?.split(|b| *b == b' ');
    if fields.next() == Some(b"Z".as_slice()) {
        return None;
    }
    let _ppid = fields.next()?;
    let pgrp: libc::pid_t = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    let starttime: i64 = std::str::from_utf8(fields.nth(16)?).ok()?.parse().ok()?;
    Some((pgrp, starttime))
}

/// The kernel start-time jiffies of `pid` from `/proc/<pid>/stat` (field 22; field 19 after `)`), or `None` when
/// missing, unreadable, or a zombie (`Z`). Used as a PID-reuse guard when matching persisted pane records.
pub fn process_starttime(pid: u32) -> Option<i64> {
    process_stat_identity(pid).ok().flatten().map(|(_, start)| start)
}

/// Outcome of signaling a verified process group through a held pidfd.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroupSignalOutcome {
    /// Identity matched (live pid, matching start time, group leader) and the signal was delivered via pidfd.
    Signaled,
    /// The process is absent, zombie, reaped, or carries a different start time; no signal was sent.
    Skipped,
    /// The live process matched start time, but is not its own process-group leader (`pgrp != pid`); refused.
    NotGroupLeader,
}

/// Deliver `SIGTERM` to `pid`'s process group ONLY while a held `pidfd` proves `pid` is still the live
/// group-leader incarnation that started at `starttime` (`process_starttime`).
///
/// Opens `pidfd` first, verifies `/proc/<pid>/stat` (`!zombie`, `starttime == recorded`, `pgrp == pid`),
/// confirms via `pidfd_send_signal(pidfd, 0, NULL, 0)` that the bound `struct pid` was never reaped during
/// the `/proc` read, and delivers `SIGTERM` via `pidfd_send_signal(..., PIDFD_SIGNAL_PROCESS_GROUP)` so no
/// numeric PID/PGID is ever signaled.
#[allow(unsafe_code)]
pub fn terminate_group_if_same(pid: u32, starttime: i64) -> io::Result<GroupSignalOutcome> {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "pid out of range"));
    };
    if raw_pid <= 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "pid must be greater than 1"));
    }
    // SAFETY: pidfd_open(2) takes a positive pid and flags (0) and returns a new descriptor or -1.
    let raw_fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0u32) };
    if raw_fd == -1 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(GroupSignalOutcome::Skipped);
        }
        return Err(err);
    }
    // SAFETY: the kernel just returned this owned pidfd descriptor to us.
    let pidfd = unsafe { OwnedFd::from_raw_fd(raw_fd as RawFd) };

    // An unreadable stat is an error, never Skipped: Skipped reads as "nothing of ours to stop" to every caller.
    let Some((pgrp, live_start)) = process_stat_identity(pid)? else {
        return Ok(GroupSignalOutcome::Skipped);
    };
    if live_start != starttime {
        return Ok(GroupSignalOutcome::Skipped);
    }
    if pgrp != raw_pid {
        return Ok(GroupSignalOutcome::NotGroupLeader);
    }

    // Prove pidfd's bound process was still alive after reading /proc/<pid>/stat (rules out reap+reuse).
    loop {
        // SAFETY: pidfd is held open; signal 0 with null siginfo probes liveness without sending a signal.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                0 as libc::c_int,
                ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(GroupSignalOutcome::Skipped);
        }
        return Err(err);
    }

    // Signal the process group bound to pidfd (Linux 6.9+ PIDFD_SIGNAL_PROCESS_GROUP).
    loop {
        // SAFETY: pidfd is held open and verified to match (pid, starttime, pgrp == pid); null siginfo
        // selects default kernel siginfo. No numeric PID/PGID is signaled.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                libc::SIGTERM,
                ptr::null::<libc::siginfo_t>(),
                libc::PIDFD_SIGNAL_PROCESS_GROUP,
            )
        };
        if rc == 0 {
            return Ok(GroupSignalOutcome::Signaled);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(GroupSignalOutcome::Skipped);
        }
        if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "kernel lacks pidfd process-group signaling (requires Linux 6.9+ or a backport)",
            ));
        }
        return Err(err);
    }
}

/// SIGKILL `pid` only while it is still the process that started at `starttime` (`process_starttime`): a pid reused since
/// is left alone. -> whether it was signalled.
#[allow(unsafe_code)]
pub fn kill_if_same(pid: u32, starttime: i64) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else { return false };
    if raw <= 1 || process_starttime(pid) != Some(starttime) {
        return false;
    }
    // SAFETY: kill(2) with a pid > 1 whose start time was just matched, and a valid signal.
    unsafe { libc::kill(raw, libc::SIGKILL) == 0 }
}

/// `end_children`, sparing `keep`: walks `/proc/<pid>/task/*/children` descendants of every non-kept child and sends
/// `SIGKILL` to `-pgid` when a descendant is its own process-group leader (`setsid()` / `setpgid(0, 0)`, sparing our
/// own process group and any kept PID's process group) as well as to each descendant PID directly.
#[allow(unsafe_code)]
pub fn end_children_except(keep: &[u32]) -> Vec<u32> {
    let keep_set: HashSet<u32> = keep.iter().copied().collect();
    let mut keep_pgids: HashSet<libc::pid_t> = HashSet::new();
    // SAFETY: getpgid(0) is a read-only kernel query for this process's own process group id.
    let own_pgid = unsafe { libc::getpgid(0) };
    if own_pgid > 0 {
        keep_pgids.insert(own_pgid);
    }
    for &k in &keep_set {
        if let Some(raw) = libc::pid_t::try_from(k).ok().filter(|&p| p > 0) {
            // SAFETY: getpgid(pid) is a read-only kernel query for a positive pid.
            let pg = unsafe { libc::getpgid(raw) };
            if pg > 0 {
                keep_pgids.insert(pg);
            }
        }
    }
    let proc_root = Path::new("/proc");
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    let mut targets = Vec::new();
    for pid in children() {
        if !keep_set.contains(&pid) && seen.insert(pid) {
            queue.push_back(pid);
        }
    }
    while let Some(pid) = queue.pop_front() {
        targets.push(pid);
        for kid in direct_children(proc_root, pid) {
            if !keep_set.contains(&kid) && seen.insert(kid) {
                queue.push_back(kid);
            }
        }
    }
    targets.sort_unstable();
    for &pid in &targets {
        if let Some(raw) = libc::pid_t::try_from(pid).ok().filter(|&p| p > 1) {
            // SAFETY: getpgid(raw) is read-only; kill(2) signals only non-kept descendant pids (> 1) and their own groups.
            unsafe {
                let pg = libc::getpgid(raw);
                if pg == raw && !keep_pgids.contains(&pg) {
                    libc::kill(-pg, libc::SIGKILL);
                }
                libc::kill(raw, libc::SIGKILL);
            }
        }
    }
    targets
}

fn schedstat(path: &Path) -> Option<Duration> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(Duration::from_nanos(
        text.split_whitespace().next()?.parse().ok()?,
    ))
}

/// Spawn `cmd` in a new session (`setsid(2)`), matching Python's `start_new_session=True`.
#[allow(unsafe_code)]
pub fn spawn_new_session(cmd: &mut Command) -> io::Result<Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `libc::setsid()` is async-signal-safe and takes no pointers or shared state.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn()
}

/// Arrange for Linux to deliver `SIGTERM` to the spawned child when its spawning thread exits
/// (including `SIGKILL` of the parent process), checking `getppid()` to close the fork race.
#[allow(unsafe_code)]
pub fn configure_pdeathsig_term(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `getpid(2)` is async-signal-safe and takes no pointers.
        let parent_pid = unsafe { libc::getpid() };
        // SAFETY: `prctl(PR_SET_PDEATHSIG)`, `getppid`, and `raise` are async-signal-safe on stack scalars.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent_pid {
                    let _ = libc::raise(libc::SIGTERM);
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

/// Arm this process to be SIGKILLed when its parent thread ends (`PR_SET_PDEATHSIG`), then prove the parent is still
/// `parent`: a parent that died before the arm left this process with another one, and that is an error, never a quiet
/// orphan. A child the shared runner spawned (fleetd_infra::child, no pre-exec hook, so not armed) calls this first when it
/// must not outlive its parent past the runner's deadline, a stop and the unit's cgroup (`fleetd fold-child`).
#[allow(unsafe_code)]
pub fn die_with_parent(parent: u32) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl(PR_SET_PDEATHSIG) takes the signal by value; getppid takes nothing.
        if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: getppid(2) is a read-only query.
        let now = unsafe { libc::getppid() };
        if u32::try_from(now).ok() != Some(parent) {
            return Err(io::Error::other(format!("the parent {parent} is gone (this process's parent is now {now})")));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = parent;
    Ok(())
}

/// Bound this process's own data (RLIMIT_DATA, soft and hard) to `bytes`: since Linux 4.7 it counts the heap and every
/// private writable mapping, so an allocation past it fails in this process (Rust aborts it, by name) instead of the
/// kernel's OOM killer choosing a victim in the cgroup. A fold child sets it before it reads (fleetd-seats foldprocess).
#[allow(unsafe_code)]
pub fn limit_own_data(bytes: u64) -> io::Result<()> {
    let limit = libc::rlimit { rlim_cur: bytes as libc::rlim_t, rlim_max: bytes as libc::rlim_t };
    // SAFETY: setrlimit reads one rlimit struct we own for the duration of the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_DATA, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Lower this process's own CPU priority by `increment` (nice(2)); a process may always lower its own.
#[allow(unsafe_code)]
pub fn lower_own_priority(increment: i32) {
    // SAFETY: nice(2) takes an increment and touches no memory of ours; its result is a priority, not a pointer.
    let _ = unsafe { libc::nice(increment) };
}

/// SIGABRT, the signal a Rust process ends by when an allocation fails (under [`limit_own_data`]'s bound).
pub const SIGABRT: i32 = libc::SIGABRT;


/// SIGTERM, SIGKILL and SIGINT as this platform numbers them, for callers that signal through [`signal_pid`] and
/// [`signal_group`] (bin/fab-gate-mint stops its suite's leftovers as gen3 fabd/gatereceipt.py `contain` did).
pub const SIGTERM: i32 = libc::SIGTERM;
pub const SIGKILL: i32 = libc::SIGKILL;
pub const SIGINT: i32 = libc::SIGINT;

/// kill(2): `sig` to the one process `pid` (0 probes it). -> whether the kernel took it. A pid of 0 or below names a
/// group or every process, never one process, and is refused.
#[allow(unsafe_code)]
pub fn signal_pid(pid: i32, sig: i32) -> bool {
    // SAFETY: kill(2) takes plain integers; pid is a single positive process.
    pid > 0 && unsafe { libc::kill(pid, sig) } == 0
}

/// SIGTERM `pid` (kill(2)): gen3 `proxy.stop`'s `kill(pid, signal.SIGTERM)`. -> whether the kernel took it.
pub fn term_pid(pid: i32) -> bool {
    signal_pid(pid, libc::SIGTERM)
}

/// killpg(3): `sig` to the process group `pgid` (0 probes whether any member is left). -> whether the kernel took it.
/// A group of 1 or below (init's, or this process's own by 0) is refused.
#[allow(unsafe_code)]
pub fn signal_group(pgid: i32, sig: i32) -> bool {
    // SAFETY: killpg(3) takes plain integers; pgid names one group other than init's and this caller's by 0.
    pgid > 1 && unsafe { libc::killpg(pgid, sig) } == 0
}

/// The kernel's clock ticks a second (sysconf _SC_CLK_TCK), the unit of /proc/<pid>/stat's CPU times; None when unknown.
#[allow(unsafe_code)]
pub fn clock_ticks() -> Option<u64> {
    // SAFETY: sysconf(3) takes a constant and returns a number.
    let n = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(n).ok().filter(|n| *n > 0)
}

/// uname(2): this machine's (node name, system name, release); None when the call fails.
#[allow(unsafe_code)]
pub fn uname() -> Option<(String, String, String)> {
    // SAFETY: utsname is plain C data and zero-initializable; uname(2) writes into the live struct we own.
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } != 0 {
        return None;
    }
    let field = |f: &[libc::c_char]| {
        let bytes: Vec<u8> = f.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Some((field(&uts.nodename), field(&uts.sysname), field(&uts.release)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child that must not outlive its parent arms itself, and a parent already gone is an error, never an orphan.
    #[test]
    #[allow(unsafe_code)]
    fn die_with_parent_arms_sigkill_and_refuses_a_parent_already_gone() {
        // SAFETY: getppid(2) is a read-only query.
        let parent = u32::try_from(unsafe { libc::getppid() }).unwrap();
        assert!(die_with_parent(parent.wrapping_add(1)).is_err(), "a parent other than the one named is gone");
        die_with_parent(parent).unwrap();
        let mut armed: libc::c_int = 0;
        // SAFETY: PR_GET_PDEATHSIG writes one c_int through the pointer, which is live for the call.
        assert_eq!(unsafe { libc::prctl(libc::PR_GET_PDEATHSIG, &mut armed as *mut libc::c_int, 0, 0, 0) }, 0);
        // SAFETY: as above; disarm so the test process is left as it was.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, 0 as libc::c_ulong, 0, 0, 0) };
        assert_eq!(armed, libc::SIGKILL);
    }

    #[test]
    fn a_thread_reads_its_own_id_cpu_and_bytes() {
        let tid = thread_id().expect("procfs names this thread");
        let target = Duration::from_millis(5);
        let started = std::time::Instant::now();
        let mut own = thread_cpu().expect("schedstat");
        let mut spin = 0u64;
        while own < target && started.elapsed() < Duration::from_secs(5) {
            for _ in 0..10_000 {
                spin = std::hint::black_box(spin).wrapping_add(1);
            }
            let next = thread_cpu().expect("schedstat");
            assert!(next >= own, "thread_cpu regressed: {next:?} < {own:?}");
            own = next;
        }
        let _ = std::hint::black_box(spin);
        assert!(own >= target, "{own:?}");
        assert!(task_cpu(tid).expect("the same thread by id") >= own);
        let before = thread_read_bytes().expect("rchar");
        let _ = std::fs::read("/proc/self/status").unwrap();
        assert!(thread_read_bytes().unwrap() > before);
    }

    #[test]
    fn process_tree_births_reads_self_and_fails_closed_on_missing_pid() {
        let proc = Path::new("/proc");
        let tree = process_tree_births_in(proc, std::process::id()).expect("self tree reads");
        assert!(tree.processes >= 1);
        assert!(tree.total() >= tree.processes);
        assert_eq!(process_tree_births_in(proc, 999_999_999), None);
        assert!(process_starttime(std::process::id()).is_some());
        assert_eq!(process_starttime(999_999_999), None);
    }

    /// PreToolUse p50 is 84 ms against gen3's 10 (local-ai job_30b9f2f4). `handle_policy` counts the
    /// client's births before the rules run, and that count opened every process's stat. A two-process
    /// tree beside two thousand others must open two stat files, not the machine.
    #[test]
    fn a_hook_birth_count_reads_the_clients_tree_not_every_process() {
        let root = std::env::temp_dir().join(format!("g5proc-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&root);
        let stat = |pid: u32, ppid: u32, threads: u64| {
            let mut fields = vec!["S".to_string(), ppid.to_string()];
            fields.extend(std::iter::repeat_n("0".to_string(), 15));
            fields.push(threads.to_string());
            format!("{pid} (name) {}", fields.join(" "))
        };
        let put = |pid: u32, ppid: u32, threads: u64, children: &str| {
            let dir = root.join(pid.to_string());
            std::fs::create_dir_all(dir.join("task").join(pid.to_string())).unwrap();
            std::fs::write(dir.join("stat"), stat(pid, ppid, threads)).unwrap();
            std::fs::write(dir.join("task").join(pid.to_string()).join("children"), children).unwrap();
        };
        put(10, 1, 4, "11\n");
        put(11, 10, 2, "");
        for n in 0..2_000 {
            put(1_000 + n, 1, 1, "");
        }
        let tree = process_tree_births_in(&root, 10).expect("the client tree reads");
        assert_eq!(tree.processes, 2, "the client and its one child");
        assert_eq!(tree.threads, 4, "three extra threads on the client, one on the child");
        assert!(
            tree.stats_read <= tree.processes,
            "a birth count reads the tree, not every process: opened {} stat files for {} processes",
            tree.stats_read, tree.processes
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("g5proc-hard-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn process_tree_births_saturates_thread_sum_and_kill_refuses_pid_le_1() {
        let root = Scratch::new();
        let write_proc = |pid: u32, ppid: u32, threads: u64, kids: &str| {
            let dir = root.0.join(pid.to_string());
            std::fs::create_dir_all(dir.join("task").join(pid.to_string())).unwrap();
            let mut fields = vec!["S".to_string(), ppid.to_string()];
            fields.extend(std::iter::repeat_n("0".to_string(), 15));
            fields.push(threads.to_string());
            std::fs::write(dir.join("stat"), format!("{pid} (p) {}", fields.join(" "))).unwrap();
            std::fs::write(dir.join("task").join(pid.to_string()).join("children"), kids).unwrap();
        };
        write_proc(10, 1, u64::MAX, "11\n");
        write_proc(11, 10, u64::MAX, "");

        let tree = process_tree_births_in(&root.0, 10).expect("overflowing thread sum saturates");
        assert_eq!(tree.processes, 2);
        assert_eq!(tree.threads, u64::MAX);
        assert_eq!(tree.total(), u64::MAX);

        assert!(!kill_if_same(0, 0));
        if let Some(init_start) = process_starttime(1) {
            assert!(!kill_if_same(1, init_start));
        }
    }
}
